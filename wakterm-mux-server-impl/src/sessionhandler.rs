use crate::PKI;
use anyhow::{anyhow, Context};
use codec::*;
use config::TermConfig;
use mux::client::{ClientId, ClientViewId};
use mux::domain::SplitSource;
use mux::pane::{CachePolicy, Pane, PaneId};
use mux::renderable::{RenderableDimensions, StableCursorPosition};
use mux::tab::{NotifyMux, TabId};
use mux::{Mux, MuxNotification};
use promise::spawn::spawn_into_main_thread;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termwiz::surface::SequenceNo;
use url::Url;
use wakterm_term::terminal::Alert;
use wakterm_term::StableRowIndex;

const MAX_PENDING_PANE_ALERTS: usize = 256;
const MAX_AGENT_EVENT_WAIT: Duration = Duration::from_secs(30);

/// Authority established by the transport, before accepting client-supplied
/// identity metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionAuthority {
    Host,
    RestrictedLocal { peer_pid: u32 },
}

impl ConnectionAuthority {
    fn permits(&self, pdu: &Pdu) -> bool {
        if matches!(self, Self::Host) {
            return true;
        }

        // Keep this as an explicit metadata-only allowlist. New protocol operations
        // are denied to restricted local clients until their authority is
        // reviewed, rather than accidentally becoming another confused deputy.
        matches!(
            pdu,
            Pdu::Ping(_)
                | Pdu::SetClientId(_)
                | Pdu::GetClientList(_)
                | Pdu::ListAgents(_)
                | Pdu::ListAgentsCached(_)
                | Pdu::GetAgentApiCapabilities(_)
                | Pdu::ListAgentApiCatalog(_)
                | Pdu::ListPanes(_)
                | Pdu::GetPaneStatus(_)
                | Pdu::GetPaneDirection(_)
                | Pdu::GetPaneRenderableDimensions(_)
                | Pdu::GetCodecVersion(_)
        )
    }

    fn denial(&self) -> Option<anyhow::Error> {
        match self {
            Self::Host => None,
            Self::RestrictedLocal { peer_pid } => Some(anyhow!(
                "local client PID {peer_pid} is confined by a different OS sandbox; mux control operations are denied"
            )),
        }
    }
}

fn redact_agent_content(agents: &mut [mux::agent::AgentSnapshot]) {
    for agent in agents {
        if let Some(turn) = &mut agent.runtime.observed_turn {
            turn.primary_user_message_sha256 = None;
            turn.final_message = None;
        }
        agent.runtime.progress_summary = None;
        agent.runtime.observer_error = None;
    }
}

#[derive(Clone)]
pub struct PduSender {
    func: Arc<dyn Fn(QueuedPdu) -> anyhow::Result<()> + Send + Sync>,
}

impl PduSender {
    pub fn send(&self, pdu: DecodedPdu) -> anyhow::Result<()> {
        (self.func)(QueuedPdu {
            decoded: pdu,
            queued_at: Instant::now(),
        })
    }

    pub fn new<T>(f: T) -> Self
    where
        T: Fn(QueuedPdu) -> anyhow::Result<()> + Send + Sync + 'static,
    {
        Self { func: Arc::new(f) }
    }
}

pub struct QueuedPdu {
    pub decoded: DecodedPdu,
    pub queued_at: Instant,
}

/// One pane refresh on its way to the client. It must not hold its
/// connection's `RenderScheduler`: that owns the sender of the channel the
/// batch waits in, so a batch still queued when the client disconnects
/// would keep the channel, and itself, in memory for good.
pub struct RenderBatch {
    pub pdus: Vec<DecodedPdu>,
    pub queued_at: Instant,
}

#[derive(Clone)]
pub struct RenderBatchSender {
    func: Arc<dyn Fn(RenderBatch) -> anyhow::Result<()> + Send + Sync>,
}

impl RenderBatchSender {
    pub fn new<T>(f: T) -> Self
    where
        T: Fn(RenderBatch) -> anyhow::Result<()> + Send + Sync + 'static,
    {
        Self { func: Arc::new(f) }
    }

    fn send(&self, batch: RenderBatch) -> anyhow::Result<()> {
        (self.func)(batch)
    }
}

struct PendingPaneRefresh {
    pane_id: PaneId,
    per_pane: Arc<Mutex<PerPane>>,
}

#[derive(Default)]
struct RenderSchedulerState {
    active: bool,
    dirty: VecDeque<PendingPaneRefresh>,
    dirty_ids: HashSet<PaneId>,
}

#[derive(Clone)]
pub struct RenderScheduler {
    state: Arc<Mutex<RenderSchedulerState>>,
    sender: RenderBatchSender,
}

impl RenderScheduler {
    pub fn new(sender: RenderBatchSender) -> Self {
        Self {
            state: Arc::new(Mutex::new(RenderSchedulerState::default())),
            sender,
        }
    }

    fn schedule(
        &self,
        pane_id: PaneId,
        per_pane: Arc<Mutex<PerPane>>,
        input_serial: Option<InputSerial>,
    ) {
        if let Some(input_serial) = input_serial {
            let mut pane_state = per_pane.lock().unwrap();
            pane_state.pending_input_serial = Some(
                pane_state
                    .pending_input_serial
                    .map_or(input_serial, |prior| prior.max(input_serial)),
            );
        }

        let next = {
            let mut state = self.state.lock().unwrap();
            if state.dirty_ids.insert(pane_id) {
                state
                    .dirty
                    .push_back(PendingPaneRefresh { pane_id, per_pane });
                metrics::counter!("mux_server.render_refresh.queued").increment(1);
            } else {
                metrics::counter!("mux_server.render_refresh.coalesced").increment(1);
            }
            metrics::gauge!("mux_server.render_refresh.dirty_panes").set(state.dirty.len() as f64);

            if state.active {
                None
            } else {
                state.active = true;
                pop_next_refresh(&mut state)
            }
        };

        if let Some(next) = next {
            self.spawn_compute(next);
        }
    }

    fn spawn_compute(&self, refresh: PendingPaneRefresh) {
        let scheduler = self.clone();
        let sender = self.sender.clone();
        let pane_id = refresh.pane_id;
        let per_pane = refresh.per_pane;
        spawn_into_main_thread(async move {
            let start = Instant::now();
            let result = (|| {
                let mux = Mux::get();
                let pane = mux
                    .get_pane(pane_id)
                    .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                collect_pane_changes(&pane, per_pane)
            })();
            metrics::histogram!("mux_server.render_refresh.compute_latency")
                .record(start.elapsed());

            match result {
                Ok(pdus) if pdus.is_empty() => scheduler.complete_one(),
                Ok(pdus) => {
                    let batch = RenderBatch {
                        pdus,
                        queued_at: Instant::now(),
                    };
                    if let Err(err) = sender.send(batch) {
                        log::debug!("render connection closed while queueing refresh: {err:#}");
                        scheduler.complete_one();
                    }
                }
                Err(err) => {
                    log::debug!("unable to compute pane {pane_id} refresh: {err:#}");
                    scheduler.complete_one();
                }
            }

            Ok::<(), anyhow::Error>(())
        })
        .detach();
    }

    fn complete_one(&self) {
        let next = {
            let mut state = self.state.lock().unwrap();
            let next = pop_next_refresh(&mut state);
            if next.is_none() {
                state.active = false;
            }
            metrics::gauge!("mux_server.render_refresh.dirty_panes").set(state.dirty.len() as f64);
            next
        };

        if let Some(next) = next {
            self.spawn_compute(next);
        }
    }
}

fn pop_next_refresh(state: &mut RenderSchedulerState) -> Option<PendingPaneRefresh> {
    let next = state.dirty.pop_front()?;
    state.dirty_ids.remove(&next.pane_id);
    Some(next)
}

#[derive(Default, Debug)]
pub(crate) struct PerPane {
    cursor_position: StableCursorPosition,
    title: String,
    working_dir: Option<Url>,
    dimensions: RenderableDimensions,
    mouse_grabbed: bool,
    alt_screen_active: bool,
    sent_initial_palette: bool,
    seqno: SequenceNo,
    pending_input_serial: Option<InputSerial>,
    config_generation: usize,
    pub(crate) notifications: Vec<Alert>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AlertStateKey<'a> {
    CurrentWorkingDirectory,
    IconTitle,
    WindowTitle,
    TabTitle,
    Palette,
    UserVar(&'a str),
    OutputSinceFocusLost,
    Progress,
}

fn alert_state_key(alert: &Alert) -> Option<AlertStateKey<'_>> {
    match alert {
        Alert::Bell | Alert::ToastNotification { .. } => None,
        Alert::CurrentWorkingDirectoryChanged => Some(AlertStateKey::CurrentWorkingDirectory),
        Alert::IconTitleChanged(_) => Some(AlertStateKey::IconTitle),
        Alert::WindowTitleChanged(_) => Some(AlertStateKey::WindowTitle),
        Alert::TabTitleChanged(_) => Some(AlertStateKey::TabTitle),
        Alert::PaletteChanged => Some(AlertStateKey::Palette),
        Alert::SetUserVar { name, .. } => Some(AlertStateKey::UserVar(name)),
        Alert::OutputSinceFocusLost => Some(AlertStateKey::OutputSinceFocusLost),
        Alert::Progress(_) => Some(AlertStateKey::Progress),
    }
}

impl PerPane {
    pub(crate) fn push_notification(&mut self, alert: Alert) {
        if let Some(key) = alert_state_key(&alert) {
            if let Some(existing) = self
                .notifications
                .iter_mut()
                .find(|existing| alert_state_key(existing) == Some(key))
            {
                *existing = alert;
                metrics::counter!("mux_server.render_alert.coalesced").increment(1);
                return;
            }
        }

        if self.notifications.len() >= MAX_PENDING_PANE_ALERTS {
            metrics::counter!("mux_server.render_alert.dropped_at_limit").increment(1);
            return;
        }
        self.notifications.push(alert);
    }

    fn compute_changes(
        &mut self,
        pane: &Arc<dyn Pane>,
        force_with_input_serial: Option<InputSerial>,
    ) -> Option<GetPaneRenderChangesResponse> {
        let mut changed = false;
        let mouse_grabbed = pane.is_mouse_grabbed();
        if mouse_grabbed != self.mouse_grabbed {
            changed = true;
        }
        let alt_screen_active = pane.is_alt_screen_active();
        if alt_screen_active != self.alt_screen_active {
            changed = true;
        }

        let dims = pane.get_dimensions();
        if dims != self.dimensions {
            changed = true;
        }

        let cursor_position = pane.get_cursor_position();
        if cursor_position != self.cursor_position {
            changed = true;
        }

        let title = pane.get_title();
        if title != self.title {
            changed = true;
        }

        let working_dir = pane.get_current_working_dir(CachePolicy::AllowStale);
        if working_dir != self.working_dir {
            changed = true;
        }

        let old_seqno = self.seqno;
        self.seqno = pane.get_current_seqno();
        let mut all_dirty_lines = pane.get_changed_since(
            0..dims.physical_top + dims.viewport_rows as StableRowIndex,
            old_seqno,
        );
        if !all_dirty_lines.is_empty() {
            changed = true;
        }

        if !changed && !force_with_input_serial.is_some() {
            return None;
        }

        // Figure out what we're going to send as dirty lines vs bonus lines
        let viewport_range =
            dims.physical_top..dims.physical_top + dims.viewport_rows as StableRowIndex;

        let (first_line, lines) = pane.get_lines(viewport_range);
        let mut bonus_lines = lines
            .into_iter()
            .enumerate()
            .filter_map(|(idx, mut line)| {
                let stable_row = first_line + idx as StableRowIndex;
                if all_dirty_lines.contains(stable_row) {
                    all_dirty_lines.remove(stable_row);
                    line.compress_for_scrollback();
                    Some((stable_row, line))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        // Always send the cursor's row, as that tends to the busiest and we don't
        // have a sequencing concept for our idea of the remote state.
        let (cursor_line_idx, mut lines) = pane.get_lines(cursor_position.y..cursor_position.y + 1);
        let mut cursor_line = lines.remove(0);
        cursor_line.compress_for_scrollback();
        bonus_lines.push((cursor_line_idx, cursor_line));

        self.cursor_position = cursor_position;
        self.title = title.clone();
        self.working_dir = working_dir.clone();
        self.dimensions = dims;
        self.mouse_grabbed = mouse_grabbed;
        self.alt_screen_active = alt_screen_active;

        let bonus_lines = bonus_lines.into();
        Some(GetPaneRenderChangesResponse {
            pane_id: pane.pane_id(),
            mouse_grabbed,
            alt_screen_active,
            dirty_lines: all_dirty_lines.iter().cloned().collect(),
            dimensions: dims,
            cursor_position,
            title,
            bonus_lines,
            working_dir: working_dir.map(Into::into),
            input_serial: force_with_input_serial,
            seqno: self.seqno,
        })
    }
}

fn collect_pane_changes(
    pane: &Arc<dyn Pane>,
    per_pane: Arc<Mutex<PerPane>>,
) -> anyhow::Result<Vec<DecodedPdu>> {
    let mut per_pane = per_pane.lock().unwrap();
    let mut pdus = vec![];
    let input_serial = per_pane.pending_input_serial.take();
    if let Some(resp) = per_pane.compute_changes(pane, input_serial) {
        pdus.push(DecodedPdu {
            pdu: Pdu::GetPaneRenderChangesResponse(resp),
            serial: 0,
        });
    }

    let config = config::configuration();
    if per_pane.config_generation != config.generation() {
        per_pane.config_generation = config.generation();
        // If the config changed, it may have changed colors
        // in the palette that we need to push down, so we
        // synthesize a palette change notification to let
        // the client know
        per_pane.push_notification(Alert::PaletteChanged);
        per_pane.sent_initial_palette = true;
    }

    if !per_pane.sent_initial_palette {
        per_pane.push_notification(Alert::PaletteChanged);
        per_pane.sent_initial_palette = true;
    }
    for alert in per_pane.notifications.drain(..) {
        match alert {
            Alert::PaletteChanged => {
                pdus.push(DecodedPdu {
                    pdu: Pdu::SetPalette(SetPalette {
                        pane_id: pane.pane_id(),
                        palette: pane.palette(),
                    }),
                    serial: 0,
                });
            }
            alert => {
                pdus.push(DecodedPdu {
                    pdu: Pdu::NotifyAlert(NotifyAlert {
                        pane_id: pane.pane_id(),
                        alert,
                    }),
                    serial: 0,
                });
            }
        }
    }
    Ok(pdus)
}

pub struct SessionHandler {
    to_write_tx: PduSender,
    render_scheduler: RenderScheduler,
    per_pane: HashMap<TabId, Arc<Mutex<PerPane>>>,
    client_id: Option<Arc<ClientId>>,
    proxy_client_id: Option<ClientId>,
    authority: ConnectionAuthority,
}

impl Drop for SessionHandler {
    fn drop(&mut self) {
        if let Some(client_id) = self.client_id.take() {
            let mux = Mux::get();
            mux.unregister_client(&client_id);
        }
    }
}

impl SessionHandler {
    pub fn new_with_authority(
        to_write_tx: PduSender,
        render_tx: RenderBatchSender,
        authority: ConnectionAuthority,
    ) -> Self {
        Self {
            to_write_tx,
            render_scheduler: RenderScheduler::new(render_tx),
            per_pane: HashMap::new(),
            client_id: None,
            proxy_client_id: None,
            authority,
        }
    }

    pub fn notification_originates_here(&self, origin: Option<&Arc<ClientId>>) -> bool {
        origin
            .zip(self.client_id.as_ref())
            .is_some_and(|(origin, client_id)| origin == client_id)
    }

    pub fn tab_title_for_client(&self, tab_id: TabId) -> codec::TabTitleChanged {
        let mux = Mux::get();
        let _identity = mux.with_identity(self.client_id.clone());
        codec::TabTitleChanged {
            tab_id,
            title: mux.raw_tab_title(tab_id),
            badge: mux.tab_badge_state_for_current_identity(tab_id),
        }
    }

    pub(crate) fn per_pane(&mut self, pane_id: PaneId) -> Arc<Mutex<PerPane>> {
        Arc::clone(
            self.per_pane
                .entry(pane_id)
                .or_insert_with(|| Arc::new(Mutex::new(PerPane::default()))),
        )
    }

    pub fn schedule_pane_push(&mut self, pane_id: PaneId) {
        let per_pane = self.per_pane(pane_id);
        self.render_scheduler.schedule(pane_id, per_pane, None);
    }

    pub fn process_one(&mut self, decoded: DecodedPdu) {
        let start = Instant::now();
        let sender = self.to_write_tx.clone();
        let serial = decoded.serial;

        if !self.authority.permits(&decoded.pdu) {
            let reason = self
                .authority
                .denial()
                .expect("non-host authority must provide a denial reason");
            log::warn!("Rejected unauthorized mux control request: {reason:#}");
            if let Err(err) = sender.send(DecodedPdu {
                pdu: Pdu::ErrorResponse(ErrorResponse {
                    reason: format!("Error: {reason:#}"),
                }),
                serial,
            }) {
                log::debug!("connection closed before denial {serial} could be queued: {err:#}");
            }
            return;
        }

        if let Some(client_id) = &self.client_id {
            if decoded.pdu.is_user_input() {
                Mux::get().client_had_input(client_id);
            }
        }

        let request = decoded.pdu.pdu_name();
        let send_response = move |result: anyhow::Result<Pdu>| {
            let elapsed = start.elapsed();
            if elapsed >= SLOW_RESPONSE && !WAITING_REQUESTS.contains(&request) {
                log::warn!(
                    "answered {request} {} ms after it arrived",
                    elapsed.as_millis()
                );
            }
            let pdu = match result {
                Ok(pdu) => pdu,
                Err(err) => Pdu::ErrorResponse(ErrorResponse {
                    reason: format!("Error: {err:#}"),
                }),
            };
            log::trace!("{} processing time {:?}", serial, start.elapsed());
            if let Err(err) = sender.send(DecodedPdu { pdu, serial }) {
                log::debug!("connection closed before response {serial} could be queued: {err:#}");
            }
        };

        #[track_caller]
        fn catch<F, SND>(f: F, send_response: SND)
        where
            F: FnOnce() -> anyhow::Result<Pdu>,
            SND: Fn(anyhow::Result<Pdu>),
        {
            let handler = std::panic::Location::caller();
            let started = Instant::now();
            let result = f();
            let ran = started.elapsed();
            if ran >= SLOW_HANDLER {
                log::warn!(
                    "the request handler at line {} ran {} ms",
                    handler.line(),
                    ran.as_millis()
                );
            }
            send_response(result);
        }

        match decoded.pdu {
            Pdu::Ping(Ping {}) => send_response(Ok(Pdu::Pong(Pong {}))),
            Pdu::SetWindowWorkspace(SetWindowWorkspace {
                window_id,
                workspace,
            }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let mut window = mux
                                .get_window_mut(window_id)
                                .ok_or_else(|| anyhow!("window {} is invalid", window_id))?;
                            window.set_workspace(&workspace);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::SetClientId(SetClientId {
                mut client_id,
                mut view_id,
                mut is_proxy,
                client_version_string,
                shows_tabs,
            }) => {
                if let ConnectionAuthority::RestrictedLocal { peer_pid } = self.authority {
                    let mut server_identity = ClientId::new();
                    server_identity.hostname = "restricted-local".to_string();
                    server_identity.username = "restricted".to_string();
                    server_identity.pid = peer_pid;
                    server_identity.ssh_auth_sock = None;
                    view_id = ClientViewId(format!(
                        "restricted-local-{peer_pid}-{}-{}",
                        server_identity.epoch, server_identity.id
                    ));
                    client_id = server_identity;
                    is_proxy = false;
                }
                if is_proxy {
                    if self.proxy_client_id.is_none() {
                        // Copy proxy identity, but don't assign it to the mux;
                        // we'll use it to annotate the actual clients own
                        // identity when they send it
                        self.proxy_client_id.replace(client_id);
                    }
                } else {
                    // If this session is a proxy, override the incoming id with
                    // the proxy information so that it is clear what is going
                    // on from the `wakterm cli list-clients` information
                    if let Some(proxy_id) = &self.proxy_client_id {
                        client_id.ssh_auth_sock = proxy_id.ssh_auth_sock.clone();
                        // Note that this `via proxy pid` string is coupled
                        // with the logic in mux/src/ssh_agent
                        client_id.hostname =
                            format!("{} (via proxy pid {})", client_id.hostname, proxy_id.pid);
                    }

                    if let Some(client_version_string) = client_version_string {
                        log::info!(
                            "Client connected: {} from {} (pid {}, version {})",
                            client_id.hostname,
                            client_id.username,
                            client_id.pid,
                            client_version_string,
                        );
                    } else {
                        log::info!(
                            "Client connected: {} from {} (pid {})",
                            client_id.hostname,
                            client_id.username,
                            client_id.pid,
                        );
                    }
                    let client_id = Arc::new(client_id);
                    let view_id = Arc::new(view_id);
                    self.client_id.replace(client_id.clone());
                    let send_response = send_response.clone();
                    log::info!(
                        "SetClientId scheduling register_client for {} (pid {}, view {:?})",
                        client_id.hostname,
                        client_id.pid,
                        view_id.as_ref(),
                    );
                    spawn_into_main_thread(async move {
                        log::info!(
                            "SetClientId main-thread start for {} (pid {}, view {:?})",
                            client_id.hostname,
                            client_id.pid,
                            view_id.as_ref(),
                        );
                        let mux = Mux::get();
                        log::info!(
                            "SetClientId before register_client for {} (pid {}, view {:?})",
                            client_id.hostname,
                            client_id.pid,
                            view_id.as_ref(),
                        );
                        mux.register_client(client_id.clone(), view_id);
                        mux.set_client_shows_tabs(&client_id, shows_tabs);
                        log::info!("SetClientId after register_client");
                        log::info!("SetClientId sending UnitResponse");
                        send_response(Ok(Pdu::UnitResponse(UnitResponse {})));
                        log::info!("SetClientId sent UnitResponse");
                    })
                    .detach();
                    return;
                }
                send_response(Ok(Pdu::UnitResponse(UnitResponse {})))
            }
            Pdu::SetClientActiveTab(SetClientActiveTab { window_id, tab_id }) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let _identity = mux.with_identity(client_id);
                            if mux
                                .get_window(window_id)
                                .is_some_and(|window| window.is_tab_parked(tab_id))
                            {
                                mux.set_tab_parked(window_id, tab_id, false)?;
                            }
                            mux.set_active_tab_for_current_identity(window_id, tab_id)?;
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::SetFocusedPane(SetFocusedPane { pane_id }) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let client_id = client_id.ok_or_else(|| {
                                anyhow::anyhow!("SetFocusedPane before SetClientId")
                            })?;
                            mux.set_focused_pane_for_client(client_id.as_ref(), pane_id)?;

                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::GetClientList(GetClientList) => {
                let restricted =
                    matches!(self.authority, ConnectionAuthority::RestrictedLocal { .. });
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let mut clients = mux.iter_clients();
                            if restricted {
                                for client in &mut clients {
                                    Arc::make_mut(&mut client.client_id).ssh_auth_sock = None;
                                }
                            }
                            Ok(Pdu::GetClientListResponse(GetClientListResponse {
                                clients,
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::ListAgents(ListAgents {}) => {
                let restricted =
                    matches!(self.authority, ConnectionAuthority::RestrictedLocal { .. });
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let mut agents = mux.agent_service().list_agents();
                            if restricted {
                                redact_agent_content(&mut agents);
                            }
                            Ok(Pdu::ListAgentsResponse(ListAgentsResponse { agents }))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::ListAgentsCached(ListAgentsCached {}) => {
                let restricted =
                    matches!(self.authority, ConnectionAuthority::RestrictedLocal { .. });
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let mut agents = mux.agent_service().list_agents_cached();
                            if restricted {
                                redact_agent_content(&mut agents);
                            }
                            Ok(Pdu::ListAgentsCachedResponse(ListAgentsCachedResponse {
                                agents,
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::GetAgentApiCapabilities(GetAgentApiCapabilities {}) => {
                spawn_into_main_thread(async move {
                    let mux = Mux::get();
                    send_response(Ok(Pdu::GetAgentApiCapabilitiesResponse(
                        GetAgentApiCapabilitiesResponse {
                            capabilities: mux.agent_service().capabilities(),
                        },
                    )));
                })
                .detach();
            }
            Pdu::ListAgentApiCatalog(ListAgentApiCatalog {}) => {
                spawn_into_main_thread(async move {
                    let mux = Mux::get();
                    send_response(Ok(Pdu::ListAgentApiCatalogResponse(
                        ListAgentApiCatalogResponse {
                            catalog: mux.agent_service().catalog(),
                        },
                    )));
                })
                .detach();
            }
            Pdu::CreateAgentReminder(CreateAgentReminder { reminder }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            mux.agent_service().reminder_store().save(&reminder)?;
                            Ok(Pdu::AgentReminderResponse(AgentReminderResponse {
                                reminder,
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::ListAgentReminders(ListAgentReminders {}) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let reminders = Mux::get().agent_service().reminder_store().list()?;
                            Ok(Pdu::ListAgentRemindersResponse(
                                ListAgentRemindersResponse { reminders },
                            ))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::CancelAgentReminder(CancelAgentReminder { id }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let cancelled =
                                Mux::get().agent_service().reminder_store().cancel(&id)?;
                            Ok(Pdu::CancelAgentReminderResponse(
                                CancelAgentReminderResponse { cancelled },
                            ))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::AdmitAgentPrompt(AdmitAgentPrompt { request }) => {
                schedule_agent_prompt_admission(request, move |result| {
                    send_response(result.map(|receipt| {
                        Pdu::AdmitAgentPromptResponse(AdmitAgentPromptResponse { receipt })
                    }))
                });
            }
            Pdu::ResolveAgentApproval(ResolveAgentApproval { resolution }) => {
                spawn_into_main_thread(async move {
                    let respond = move |result: anyhow::Result<_>| {
                        send_response(result.map(|resolution| {
                            Pdu::ResolveAgentApprovalResponse(ResolveAgentApprovalResponse {
                                resolution,
                            })
                        }))
                    };
                    match Mux::get().resolve_agent_approval(resolution) {
                        // Pressing keys in a Claude dialog waits on its
                        // screen, so it runs away from the main thread.
                        Ok(work) if work.waits_on_screen() => {
                            std::thread::spawn(move || respond(work.complete()));
                        }
                        Ok(work) => respond(work.complete()),
                        Err(err) => respond(Err(err)),
                    }
                })
                .detach();
            }
            Pdu::InterruptAgent(InterruptAgent {
                agent_id,
                incarnation_id,
            }) => {
                spawn_into_main_thread(async move {
                    let result = interrupt_agent(agent_id, incarnation_id).await;
                    send_response(result.map(|receipt| {
                        Pdu::InterruptAgentResponse(InterruptAgentResponse { receipt })
                    }));
                })
                .detach();
            }
            Pdu::GetAgentRequest(GetAgentRequest { request_id }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            Ok(Pdu::GetAgentRequestResponse(GetAgentRequestResponse {
                                request: mux.agent_service().get_request(&request_id)?,
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::ListAgentRequestEvents(ListAgentRequestEvents {
                after_sequence,
                limit,
            }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            Ok(Pdu::ListAgentRequestEventsResponse(
                                ListAgentRequestEventsResponse {
                                    requests: mux
                                        .agent_service()
                                        .list_request_events(after_sequence, limit.min(1000))?,
                                },
                            ))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::CancelAgentRequest(CancelAgentRequest { request_id }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            Ok(Pdu::CancelAgentRequestResponse(
                                CancelAgentRequestResponse {
                                    request: mux.agent_service().cancel_request(&request_id)?,
                                },
                            ))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::ReadAgentOutput(ReadAgentOutput {
                agent_id,
                cursor,
                limit,
            }) => {
                spawn_into_main_thread(async move {
                    let prepared = (|| {
                        let mux = Mux::get();
                        mux.agent_service().prepare_output(&agent_id)
                    })();
                    let result = match prepared {
                        Ok(mux::agent_service::PreparedAgentOutput::Immediate(page)) => {
                            Ok(Pdu::ReadAgentOutputResponse(ReadAgentOutputResponse {
                                page,
                            }))
                        }
                        Ok(mux::agent_service::PreparedAgentOutput::Codex(source)) => Mux::get()
                            .agent_service()
                            .read_output_async(source, cursor, limit as usize)
                            .await
                            .map(|page| {
                                Pdu::ReadAgentOutputResponse(ReadAgentOutputResponse { page })
                            }),
                        Err(err) => Err(err),
                    };
                    send_response(result);
                })
                .detach();
            }
            Pdu::ReadAgentEvents(ReadAgentEvents {
                after_sequence,
                limit,
                wait_ms,
            }) => {
                spawn_into_main_thread(async move {
                    let store = Mux::get().agent_service().event_store();
                    let wait = Duration::from_millis(wait_ms.into()).min(MAX_AGENT_EVENT_WAIT);
                    let result = store
                        .read_page_wait_async(after_sequence, limit as usize, wait)
                        .await
                        .map(|page| Pdu::ReadAgentEventsResponse(ReadAgentEventsResponse { page }));
                    send_response(result);
                })
                .detach();
            }
            Pdu::PrepareCodexLaunch(request) => {
                spawn_into_main_thread(async move {
                    let result = promise::spawn::spawn_into_new_thread(move || {
                        Mux::get().prepare_codex_app_server_launch(request)
                    })
                    .await
                    .map(Pdu::PreparedCodexLaunch);
                    send_response(result);
                })
                .detach();
            }
            Pdu::ListPanes(ListPanes {}) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let _identity = mux.with_identity(client_id);
                            let mut view_state =
                                mux.client_window_view_state_for_current_identity();
                            let mut tabs = vec![];
                            let mut tab_titles = vec![];
                            let mut effective_tab_titles = vec![];
                            let mut tab_badges = vec![];
                            let mut parked_tab_ids = vec![];
                            let mut window_titles = HashMap::new();
                            for window_id in mux.iter_windows().into_iter() {
                                let effective_titles =
                                    mux.effective_tab_titles_for_window(window_id);
                                let window = mux.get_window(window_id).unwrap();
                                parked_tab_ids.extend(window.parked_tab_ids());
                                window_titles.insert(window_id, window.get_title().to_string());
                                let window_state = view_state.entry(window_id).or_default();
                                if window_state.active_tab_id.is_none() {
                                    window_state.active_tab_id =
                                        window.iter_visible().next().map(|tab| tab.tab_id());
                                }
                                for tab in window.iter() {
                                    let tab_state =
                                        window_state.tabs.entry(tab.tab_id()).or_default();
                                    // The client applies this as the pane it
                                    // is in, which a zoom does not change.
                                    let active_pane_id = mux
                                        .get_unzoomed_active_pane_for_tab_for_current_identity(
                                            window_id,
                                            tab.tab_id(),
                                        )
                                        .map(|pane| pane.pane_id());
                                    tab_state.active_pane_id = active_pane_id;
                                    let mut tree =
                                        tab.codec_pane_tree_with_active_pane_id(active_pane_id);
                                    mux.annotate_pane_tree_with_agent_metadata(&mut tree);
                                    tabs.push(tree);
                                    tab_titles.push(mux.raw_tab_title(tab.tab_id()));
                                    effective_tab_titles.push(
                                        effective_titles
                                            .get(&tab.tab_id())
                                            .cloned()
                                            .unwrap_or_default(),
                                    );
                                    tab_badges.push(
                                        mux.tab_badge_state_for_current_identity(tab.tab_id()),
                                    );
                                }
                            }
                            log::trace!("ListPanes {tabs:#?} {tab_badges:?}");
                            Ok(Pdu::ListPanesResponse(ListPanesResponse {
                                tabs,
                                tab_titles,
                                effective_tab_titles,
                                tab_badges,
                                agents: Vec::new(),
                                tab_rss_bytes: HashMap::new(),
                                parked_tab_ids,
                                window_titles,
                                client_window_view_state: view_state,
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::GetPaneStatus(GetPaneStatus {}) => {
                let restricted =
                    matches!(self.authority, ConnectionAuthority::RestrictedLocal { .. });
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let status = mux.tab_resource_status();
                            let mut agents = mux.list_agents_cached();
                            if restricted {
                                redact_agent_content(&mut agents);
                            }
                            Ok(Pdu::GetPaneStatusResponse(GetPaneStatusResponse {
                                sampled_at_ms: status.sampled_at_ms,
                                agents,
                                tab_rss_bytes: status.tab_rss_bytes,
                                codex_process_memory: mux.codex_process_memory(),
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::SetAgentMetadata(SetAgentMetadata { pane_id, metadata }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            mux.set_agent_metadata(pane_id, metadata)?;
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::ClearAgentMetadata(ClearAgentMetadata { pane_id }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            mux.get_pane(pane_id)
                                .ok_or_else(|| anyhow!("pane {} is invalid", pane_id))?;
                            mux.clear_agent_metadata(pane_id);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::PromoteCodexAppServer(PromoteCodexAppServer { pane_id, thread_id }) => {
                spawn_into_main_thread(async move {
                    let result = promise::spawn::spawn_into_new_thread(move || {
                        Mux::get().promote_connected_codex_app_server(pane_id, &thread_id)?;
                        Ok(Pdu::UnitResponse(UnitResponse {}))
                    })
                    .await;
                    send_response(result);
                })
                .detach();
            }

            Pdu::RenameWorkspace(RenameWorkspace {
                old_workspace,
                new_workspace,
            }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            mux.rename_workspace(&old_workspace, &new_workspace);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    );
                })
                .detach();
            }

            Pdu::WriteToPane(WriteToPane { pane_id, data }) => {
                let render_scheduler = self.render_scheduler.clone();
                let per_pane = self.per_pane(pane_id);
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            mux::agent_typing::write(&pane, &data)?;
                            render_scheduler.schedule(pane_id, per_pane, None);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    );
                })
                .detach();
            }
            Pdu::EraseScrollbackRequest(EraseScrollbackRequest {
                pane_id,
                erase_mode,
            }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            pane.erase_scrollback(erase_mode);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    );
                })
                .detach();
            }
            Pdu::KillPane(KillPane { pane_id }) => {
                let render_scheduler = self.render_scheduler.clone();
                let per_pane = self.per_pane(pane_id);
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            pane.kill();
                            mux.remove_pane(pane_id);
                            render_scheduler.schedule(pane_id, per_pane, None);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    );
                })
                .detach();
            }
            Pdu::SendPaste(SendPaste { pane_id, data }) => {
                let render_scheduler = self.render_scheduler.clone();
                let per_pane = self.per_pane(pane_id);
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            pane.send_paste(&data)?;
                            render_scheduler.schedule(pane_id, per_pane, None);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::SearchScrollbackRequest(SearchScrollbackRequest {
                pane_id,
                pattern,
                range,
                limit,
            }) => {
                use mux::pane::Pattern;

                async fn do_search(
                    pane_id: TabId,
                    pattern: Pattern,
                    range: std::ops::Range<StableRowIndex>,
                    limit: Option<u32>,
                ) -> anyhow::Result<Pdu> {
                    let mux = Mux::get();
                    let pane = mux
                        .get_pane(pane_id)
                        .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;

                    pane.search(pattern, range, limit).await.map(|results| {
                        Pdu::SearchScrollbackResponse(SearchScrollbackResponse { results })
                    })
                }

                spawn_into_main_thread(async move {
                    promise::spawn::spawn(async move {
                        let result = do_search(pane_id, pattern, range, limit).await;
                        send_response(result);
                    })
                    .detach();
                })
                .detach();
            }

            Pdu::SetPaneZoomed(SetPaneZoomed {
                containing_tab_id,
                pane_id,
                zoomed,
            }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            let tab = mux
                                .get_tab(containing_tab_id)
                                .ok_or_else(|| anyhow!("no such tab {}", containing_tab_id))?;
                            match tab.get_zoomed_pane() {
                                Some(p) => {
                                    let is_zoomed = p.pane_id() == pane_id;
                                    if is_zoomed != zoomed {
                                        tab.set_zoomed(false);
                                        if zoomed {
                                            tab.set_active_pane(&pane, NotifyMux::Yes);
                                            tab.set_zoomed(zoomed);
                                        }
                                    }
                                }
                                None => {
                                    if zoomed {
                                        tab.set_active_pane(&pane, NotifyMux::Yes);
                                        tab.set_zoomed(zoomed);
                                    }
                                }
                            }
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::GetPaneDirection(GetPaneDirection { pane_id, direction }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let (_domain_id, _window_id, tab_id) = mux
                                .resolve_pane_id(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            let tab = mux
                                .get_tab(tab_id)
                                .ok_or_else(|| anyhow!("no such tab {}", tab_id))?;
                            let panes = tab.iter_panes_ignoring_zoom();
                            let pane_id = tab
                                .get_pane_direction(direction, true)
                                .map(|pane_index| panes[pane_index].pane.pane_id());

                            Ok(Pdu::GetPaneDirectionResponse(GetPaneDirectionResponse {
                                pane_id,
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::ActivatePaneDirection(ActivatePaneDirection { pane_id, direction }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let (_domain_id, _window_id, tab_id) = mux
                                .resolve_pane_id(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            let tab = mux
                                .get_tab(tab_id)
                                .ok_or_else(|| anyhow!("no such tab {}", tab_id))?;
                            tab.activate_pane_direction(direction);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::Resize(Resize {
                containing_tab_id,
                pane_id,
                size,
            }) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let _identity = mux.with_identity(client_id);
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            pane.resize(size)?;
                            let tab = mux
                                .get_tab(containing_tab_id)
                                .ok_or_else(|| anyhow!("no such tab {}", containing_tab_id))?;
                            tab.rebuild_splits_sizes_from_contained_panes();
                            mux.notify_tab_resized(containing_tab_id);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::SetWindowSize(SetWindowSize {
                window_id, size, ..
            }) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let _identity = mux.with_identity(client_id);
                            mux.set_client_window_size(window_id, size)?;
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::ResizeTab(ResizeTab { tab_id, pane_sizes }) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            // A refused resize leaves the tab at its old size until
                            // the client sends another, so say which and why.
                            let sender = client_id.as_ref().map_or_else(
                                || "an unidentified client".to_string(),
                                |id| format!("{} pid {}", id.hostname, id.pid),
                            );
                            let pane_ids = pane_sizes.iter().map(|(id, _)| *id).collect::<Vec<_>>();
                            let result = (move || -> anyhow::Result<Pdu> {
                                let mux = Mux::get();
                                let _identity = mux.with_identity(client_id);
                                // The client reconciles from the server when the
                                // resize is refused.
                                mux.resize_tab_for_client(tab_id, pane_sizes)?;
                                Ok(Pdu::UnitResponse(UnitResponse {}))
                            })();
                            if let Err(err) = &result {
                                log::warn!(
                                    "refused to resize tab {tab_id} for {sender}, \
                                     sizing panes {pane_ids:?}: {err:#}"
                                );
                            }
                            result
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::SendKeyDown(SendKeyDown {
                pane_id,
                event,
                input_serial,
            }) => {
                let render_scheduler = self.render_scheduler.clone();
                let per_pane = self.per_pane(pane_id);
                let input_received_at = start;
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            pane.key_down(event.key, event.modifiers)?;
                            metrics::histogram!("mux_server.input.dispatch_to_pty_latency")
                                .record(input_received_at.elapsed());

                            // Preserve only the newest prediction serial while a
                            // prior render batch is still being written. The next
                            // coalesced delta will include the current cursor.
                            render_scheduler.schedule(pane_id, per_pane, Some(input_serial));
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::SendMouseEvent(SendMouseEvent { pane_id, event }) => {
                let render_scheduler = self.render_scheduler.clone();
                let per_pane = self.per_pane(pane_id);
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            pane.mouse_event(event)?;
                            render_scheduler.schedule(pane_id, per_pane, None);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::SpawnV2(spawn) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    schedule_domain_spawn_v2(spawn, send_response, client_id);
                })
                .detach();
            }

            Pdu::SplitPane(split) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    schedule_split_pane(split, send_response, client_id);
                })
                .detach();
            }

            Pdu::MovePaneToNewTab(request) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    schedule_move_pane(request, send_response, client_id);
                })
                .detach();
            }

            Pdu::GetPaneRenderableDimensions(GetPaneRenderableDimensions { pane_id }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            let cursor_position = pane.get_cursor_position();
                            let dimensions = pane.get_dimensions();
                            Ok(Pdu::GetPaneRenderableDimensionsResponse(
                                GetPaneRenderableDimensionsResponse {
                                    pane_id,
                                    cursor_position,
                                    dimensions,
                                },
                            ))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::GetPaneRenderChanges(GetPaneRenderChanges { pane_id, .. }) => {
                let render_scheduler = self.render_scheduler.clone();
                let per_pane = self.per_pane(pane_id);
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let is_alive = match mux.get_pane(pane_id) {
                                Some(_) => {
                                    render_scheduler.schedule(pane_id, per_pane, None);
                                    true
                                }
                                None => false,
                            };
                            Ok(Pdu::LivenessResponse(LivenessResponse {
                                pane_id,
                                is_alive,
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::GetLines(GetLines { pane_id, lines }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;
                            let mut lines_and_indices = vec![];

                            for range in lines {
                                let (first_row, lines) = pane.get_lines(range);
                                for (idx, mut line) in lines.into_iter().enumerate() {
                                    let stable_row = first_row + idx as StableRowIndex;
                                    line.compress_for_scrollback();
                                    lines_and_indices.push((stable_row, line));
                                }
                            }
                            Ok(Pdu::GetLinesResponse(GetLinesResponse {
                                pane_id,
                                lines: lines_and_indices.into(),
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::GetImageCell(GetImageCell {
                pane_id,
                line_idx,
                cell_idx,
                data_hash,
            }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let mut data = None;

                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;

                            let (_, lines) = pane.get_lines(line_idx..line_idx + 1);
                            'found_data: for line in lines {
                                if let Some(cell) = line.get_cell(cell_idx) {
                                    if let Some(images) = cell.attrs().images() {
                                        for im in images {
                                            if im.image_data().hash() == data_hash {
                                                data.replace(im.image_data().clone());
                                                break 'found_data;
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(Pdu::GetImageCellResponse(GetImageCellResponse {
                                pane_id,
                                data,
                            }))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::GetCodecVersion(_) => {
                log::info!(
                    "Client requested codec version; server is {} (codec {})",
                    config::wakterm_version(),
                    CODEC_VERSION,
                );
                match std::env::current_exe().context("resolving current_exe") {
                    Err(err) => send_response(Err(err)),
                    Ok(executable_path) => {
                        send_response(Ok(Pdu::GetCodecVersionResponse(GetCodecVersionResponse {
                            codec_vers: CODEC_VERSION,
                            version_string: config::wakterm_version().to_owned(),
                            executable_path,
                            config_file_path: std::env::var_os("WAKTERM_CONFIG_FILE")
                                .map(Into::into),
                        })))
                    }
                }
            }

            Pdu::GetTlsCreds(_) => {
                catch(
                    move || {
                        let client_cert_pem = PKI.generate_client_cert()?;
                        let ca_cert_pem = PKI.ca_pem_string()?;
                        Ok(Pdu::GetTlsCredsResponse(GetTlsCredsResponse {
                            client_cert_pem,
                            ca_cert_pem,
                        }))
                    },
                    send_response,
                );
            }
            Pdu::WindowTitleChanged(WindowTitleChanged { window_id, title }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let mut window = mux
                                .get_window_mut(window_id)
                                .ok_or_else(|| anyhow!("no such window {window_id}"))?;

                            window.set_title(&title);

                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::TabTitleChanged(TabTitleChanged { tab_id, title, .. }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let tab = mux
                                .get_tab(tab_id)
                                .ok_or_else(|| anyhow!("no such tab {tab_id}"))?;

                            tab.set_title(&title);

                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }
            Pdu::SetPalette(SetPalette { pane_id, palette }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let pane = mux
                                .get_pane(pane_id)
                                .ok_or_else(|| anyhow!("no such pane {}", pane_id))?;

                            match pane.get_config() {
                                Some(config) => match config.downcast_ref::<TermConfig>() {
                                    Some(tc) => tc.set_client_palette(palette),
                                    None => {
                                        log::error!(
                                            "pane {pane_id} doesn't \
                                            have TermConfig as its config! \
                                            Ignoring client palette update"
                                        );
                                    }
                                },
                                None => {
                                    let config = TermConfig::new();
                                    config.set_client_palette(palette);
                                    pane.set_config(Arc::new(config));
                                }
                            }

                            mux.notify(MuxNotification::Alert {
                                pane_id,
                                alert: Alert::PaletteChanged,
                            });

                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::AdjustPaneSize(AdjustPaneSize {
                pane_id,
                direction,
                amount,
            }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let (_pane_domain_id, _window_id, tab_id) = mux
                                .resolve_pane_id(pane_id)
                                .ok_or_else(|| anyhow!("pane_id {} invalid", pane_id))?;

                            let tab = match mux.get_tab(tab_id) {
                                Some(tab) => tab,
                                None => {
                                    return Err(anyhow!(
                                        "Failed to retrieve tab with ID {}",
                                        tab_id
                                    ));
                                }
                            };

                            tab.adjust_pane_size(direction, amount);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::RotatePanes(RotatePanes { tab_id, clockwise }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let tab = mux
                                .get_tab(tab_id)
                                .ok_or_else(|| anyhow!("no such tab {}", tab_id))?;
                            if clockwise {
                                tab.rotate_clockwise();
                            } else {
                                tab.rotate_counter_clockwise();
                            }
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::SetTabOrder(SetTabOrder { window_id, tab_ids }) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let _identity = mux.with_identity(client_id);
                            let changed = mux
                                .get_window_mut(window_id)
                                .ok_or_else(|| anyhow!("no such window {}", window_id))?
                                .apply_tab_order(&tab_ids)?;
                            if changed {
                                mux.notify(MuxNotification::WindowInvalidated(window_id));
                                mux.notify_tab_order_changed(window_id, tab_ids);
                            }
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::SetParkedTabs(SetParkedTabs {
                window_id,
                tab_ids,
                parked_tab_ids,
            }) => {
                let client_id = self.client_id.clone();
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            let _identity = mux.with_identity(client_id);
                            let changed = mux
                                .get_window_mut(window_id)
                                .ok_or_else(|| anyhow!("no such window {}", window_id))?
                                .apply_parked_tabs(&tab_ids, &parked_tab_ids)?;
                            if changed {
                                mux.repair_client_views_after_parked_change(window_id);
                                mux.notify(MuxNotification::WindowInvalidated(window_id));
                                mux.notify_parked_tabs_changed(window_id, tab_ids, parked_tab_ids);
                            }
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::AcknowledgeAgentAttention(AcknowledgeAgentAttention { pane_id }) => {
                spawn_into_main_thread(async move {
                    catch(
                        move || {
                            let mux = Mux::get();
                            anyhow::ensure!(
                                mux.get_pane(pane_id).is_some(),
                                "no such pane {pane_id}"
                            );
                            mux.acknowledge_agent_attention(pane_id);
                            Ok(Pdu::UnitResponse(UnitResponse {}))
                        },
                        send_response,
                    )
                })
                .detach();
            }

            Pdu::Invalid { .. } => send_response(Err(anyhow!("invalid PDU {:?}", decoded.pdu))),
            Pdu::Pong { .. }
            | Pdu::ListPanesResponse { .. }
            | Pdu::GetPaneStatusResponse { .. }
            | Pdu::ListAgentsResponse { .. }
            | Pdu::ListAgentsCachedResponse { .. }
            | Pdu::GetAgentRequestResponse { .. }
            | Pdu::ListAgentRequestEventsResponse { .. }
            | Pdu::CancelAgentRequestResponse { .. }
            | Pdu::ReadAgentOutputResponse { .. }
            | Pdu::ReadAgentEventsResponse { .. }
            | Pdu::GetAgentApiCapabilitiesResponse { .. }
            | Pdu::ListAgentApiCatalogResponse { .. }
            | Pdu::AdmitAgentPromptResponse { .. }
            | Pdu::ResolveAgentApprovalResponse { .. }
            | Pdu::AgentReminderResponse { .. }
            | Pdu::ListAgentRemindersResponse { .. }
            | Pdu::CancelAgentReminderResponse { .. }
            | Pdu::InterruptAgentResponse { .. }
            | Pdu::PreparedCodexLaunch { .. }
            | Pdu::SetClipboard { .. }
            | Pdu::NotifyAlert { .. }
            | Pdu::SpawnResponse { .. }
            | Pdu::GetPaneRenderChangesResponse { .. }
            | Pdu::UnitResponse { .. }
            | Pdu::LivenessResponse { .. }
            | Pdu::GetPaneDirectionResponse { .. }
            | Pdu::SearchScrollbackResponse { .. }
            | Pdu::GetLinesResponse { .. }
            | Pdu::GetCodecVersionResponse { .. }
            | Pdu::WindowWorkspaceChanged { .. }
            | Pdu::GetTlsCredsResponse { .. }
            | Pdu::GetClientListResponse { .. }
            | Pdu::PaneRemoved { .. }
            | Pdu::PaneFocused { .. }
            | Pdu::TabResized { .. }
            | Pdu::TabOrderChanged { .. }
            | Pdu::ParkedTabsChanged { .. }
            | Pdu::AgentMetadataChanged { .. }
            | Pdu::GetImageCellResponse { .. }
            | Pdu::MovePaneToNewTabResponse { .. }
            | Pdu::TabAddedToWindow { .. }
            | Pdu::GetPaneRenderableDimensionsResponse { .. }
            | Pdu::ErrorResponse { .. } => {
                send_response(Err(anyhow!("expected a request, got {:?}", decoded.pdu)))
            }
        }
    }

    /// Lets the next pane refresh be computed, once the queued one is written.
    pub fn render_batch_written(&self) {
        self.render_scheduler.complete_one();
    }

    pub fn wants_mux_notifications(&self) -> bool {
        self.client_id.is_some()
    }
}

fn schedule_agent_prompt_admission<SND>(
    request: mux::agent_admission::AgentPromptAdmissionRequest,
    send_response: SND,
) where
    SND: FnOnce(anyhow::Result<mux::agent_admission::AgentAdmissionReceipt>) + Send + 'static,
{
    // One line when an admission starts and one when it answers, so that a
    // call a client gave up on shows whether it reached the server and how
    // it ended.
    let (request_id, agent_id) = (request.request_id.clone(), request.agent_id.clone());
    log::info!("admission {request_id} to {agent_id} started");
    let started = std::time::Instant::now();
    spawn_into_main_thread(async move {
        let result = admit_agent_prompt(request).await;
        match &result {
            Ok(receipt) => log::info!(
                "admission {request_id} to {agent_id} answered {:?} after {:.1}s{}",
                receipt.status,
                started.elapsed().as_secs_f64(),
                receipt
                    .detail
                    .as_deref()
                    .map(|detail| format!(": {detail}"))
                    .unwrap_or_default()
            ),
            Err(err) => log::warn!(
                "admission {request_id} to {agent_id} failed after {:.1}s: {err:#}",
                started.elapsed().as_secs_f64()
            ),
        }
        send_response(result);
    })
    .detach();
}

/// How long admission waits for an observation of an agent whose turn state
/// is not known yet.
const UNKNOWN_STATE_OBSERVATION: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a one-way admission waits for the agent to record the written
/// prompt.
const ADMISSION_TURN_CONFIRMATION: std::time::Duration = std::time::Duration::from_secs(15);

/// How long an agent may leave the prompt in its input box while a person's
/// keys wait for it to be gone.
const PERSON_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);
/// How long an admission waits for the agent to take the prompt before
/// pressing Enter again. It does so until the confirmation window ends.
const RESUBMIT_AFTER: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a Claude admission keeps pressing Enter, less often after the
/// confirmation window, while the prompt is still in Claude's input box.
/// Claude ignores Enter while it compacts its conversation, which can take
/// a minute and which nothing outside Claude can see, not even its screen.
const CLAUDE_SUBMIT_PATIENCE: std::time::Duration = std::time::Duration::from_secs(180);
const CLAUDE_RESUBMIT_LATER: std::time::Duration = std::time::Duration::from_secs(5);
/// How long the agent has to record a prompt that left its input box as
/// Wakterm was taking it out.
const TAKEN_BACK_CHECK: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a thawed agent runs before a prompt is typed into it. A frozen
/// Claude can drop an Enter that arrives the moment it is thawed.
const AGENT_THAW_SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a Claude admission waits after its turn starts for Claude's own
/// status to record the change.
const CLAUDE_STATUS_CONFIRMATION: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a repeated admission waits for the attempt with its request_id
/// that is still running before answering that it is. It stays well below a
/// client's deadline, so that a repeat answers even when the first attempt
/// is stuck, and the client can repeat it again later.
const ADMISSION_IN_FLIGHT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Delivers a message to an agent, once per `request_id`. Every sender uses
/// this: `wakterm agent send`, reminders and the resuming of turns.
pub(crate) async fn admit_agent_prompt(
    request: mux::agent_admission::AgentPromptAdmissionRequest,
) -> anyhow::Result<mux::agent_admission::AgentAdmissionReceipt> {
    let interrupted = AtomicBool::new(false);
    let mut receipt = deliver_agent_prompt(request, &interrupted).await?;
    receipt.interrupted |= interrupted.load(Ordering::Relaxed);
    Ok(receipt)
}

/// Sets `interrupted` once it has stopped a running turn.
async fn deliver_agent_prompt(
    request: mux::agent_admission::AgentPromptAdmissionRequest,
    interrupted: &AtomicBool,
) -> anyhow::Result<mux::agent_admission::AgentAdmissionReceipt> {
    use mux::agent_admission::{
        request_matches_admission, AgentAdmissionCapture, AgentAdmissionReceipt,
        AgentAdmissionStatus, AgentPromptMode, OneWayAdmissionClaim,
    };
    use mux::agent_request::AgentRequestState;

    // A client that gave up waiting, such as while the host pages, retries
    // with the same request_id. That retry waits here for the attempt still
    // running and then finds its outcome below, so the prompt is written at
    // most once and an unfinished claim is never taken for a lost one.
    let started = std::time::Instant::now();
    let _in_flight = loop {
        if let Some(in_flight) = mux::agent_admission::AdmissionInFlight::enter(&request.request_id)
        {
            break in_flight;
        }
        if started.elapsed() >= ADMISSION_IN_FLIGHT_WAIT {
            return Ok(AgentAdmissionReceipt::indeterminate(
                &request,
                None,
                "an earlier admission with this request_id is still running; retry with the same request_id",
            ));
        }
        smol::Timer::after(std::time::Duration::from_millis(100)).await;
    };

    let (request_store, admission_store) = {
        let mux = Mux::get();
        let service = mux.agent_service();
        (service.request_store(), service.admission_store())
    };

    if request.return_final && request.mode != AgentPromptMode::Idle {
        return Ok(AgentAdmissionReceipt::rejected(
            &request,
            AgentAdmissionStatus::Invalid,
            "return_final needs the mode idle, since it returns the end of the prompt's own turn",
        ));
    }
    // Nothing was written, so the request_id can be used again.
    let refuse = |receipt: AgentAdmissionReceipt| {
        let release =
            release_unwritten_claim(&request, request_store.clone(), admission_store.clone());
        async {
            match release.await {
                Ok(()) => receipt,
                Err(err) => AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::InternalFailure,
                    format!(
                        "prompt was not written, but its admission claim could not be \
                         released: {err:#}"
                    ),
                ),
            }
        }
    };

    if request.return_final {
        let store = request_store.clone();
        let request_id = request.request_id.clone();
        let existing =
            match promise::spawn::spawn_into_new_thread(move || store.get(&request_id)).await {
                Ok(existing) => existing,
                Err(err) => {
                    return Ok(AgentAdmissionReceipt::rejected(
                        &request,
                        AgentAdmissionStatus::InternalFailure,
                        format!("could not read durable admission state: {err:#}"),
                    ));
                }
            };
        if let Some(existing) = existing {
            if !request_matches_admission(&existing, &request) {
                return Ok(AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::Invalid,
                    "request_id was already used for different input",
                ));
            }
            return Ok(
                if matches!(
                    existing.state,
                    AgentRequestState::Registered
                        | AgentRequestState::DeliveryFailed
                        | AgentRequestState::Indeterminate
                ) {
                    AgentAdmissionReceipt::indeterminate(
                        &request,
                        Some(existing),
                        "the prior return-final admission has indeterminate delivery",
                    )
                } else {
                    AgentAdmissionReceipt::accepted(&request, Some(existing))
                },
            );
        }
    } else {
        let store = admission_store.clone();
        let claim_request = request.clone();
        let claim = match promise::spawn::spawn_into_new_thread(move || store.claim(&claim_request))
            .await
        {
            Ok(claim) => claim,
            Err(err) => {
                return Ok(AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::InternalFailure,
                    format!("could not durably claim prompt admission: {err:#}"),
                ));
            }
        };
        match claim {
            OneWayAdmissionClaim::New => {}
            OneWayAdmissionClaim::Existing(receipt) => return Ok(receipt),
            OneWayAdmissionClaim::Conflict => {
                return Ok(AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::Invalid,
                    "request_id was already used for different input",
                ));
            }
        }
    }

    // A quiet agent may not have been observed since it was adopted, so its
    // turn state is unknown and admission would refuse it. Observe it now.
    if let Some(pane_id) = Mux::get().agent_with_unknown_turn_state(&request.agent_id) {
        Mux::get().observe_agent_now(pane_id);
        let deadline = std::time::Instant::now() + UNKNOWN_STATE_OBSERVATION;
        while std::time::Instant::now() < deadline
            && Mux::get()
                .agent_with_unknown_turn_state(&request.agent_id)
                .is_some()
        {
            smol::Timer::after(std::time::Duration::from_millis(50)).await;
        }
    }

    let candidate = match Mux::get()
        .agent_service()
        .capture_admission(request.clone())
    {
        AgentAdmissionCapture::Candidate(candidate) => candidate,
        AgentAdmissionCapture::Rejected(receipt) => {
            return Ok(refuse(receipt).await);
        }
    };
    let candidate =
        match promise::spawn::spawn_into_new_thread(move || Ok(candidate.refresh())).await {
            Ok(candidate) => candidate,
            Err(err) => {
                return Ok(refuse(AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::InternalFailure,
                    format!("could not refresh target observation: {err:#}"),
                ))
                .await);
            }
        };

    if let Some(receipt) = Mux::get().agent_service().validate_admission(&candidate) {
        return Ok(refuse(receipt).await);
    }

    // The input box is this admission's until the prompt is recorded, so
    // no other sender's text joins it. Then a draft nobody is typing is set
    // aside.
    let (_input_box, blocked) = match mux::agent_input_lease::hold(candidate.pane_id).await {
        Err(blocked) => (None, Some(blocked)),
        Ok(held) => match prepare_agent_input_box(candidate.pane_id).await {
            Ok(blocked) => (Some(held), blocked),
            Err(err) => (
                Some(held),
                Some(format!("the input box could not be prepared: {err:#}")),
            ),
        },
    };
    if let Some(reason) = blocked {
        return Ok(refuse(AgentAdmissionReceipt::rejected(
            &request,
            AgentAdmissionStatus::Blocked,
            reason,
        ))
        .await);
    }

    // Claude sends the messages it holds as soon as its turn is stopped, so
    // there the message goes in first. The others are stopped first.
    let claude = matches!(candidate.runtime.harness, mux::agent::AgentHarness::Claude);
    let mut candidate = candidate;
    if request.mode == AgentPromptMode::Now && candidate.working() {
        if let Some(reason) = why_turn_cannot_be_stopped(candidate.pane_id) {
            return Ok(refuse(AgentAdmissionReceipt::rejected(
                &request,
                AgentAdmissionStatus::Blocked,
                reason,
            ))
            .await);
        }
        if !claude {
            let refusal = match stop_turn(&candidate).await {
                Ok(Some(stopped)) => {
                    interrupted.store(true, Ordering::Relaxed);
                    candidate = stopped;
                    // Messages the harness held can have started a turn.
                    (candidate.working()
                        && !mux::agent_admission::steers_running_turn(&candidate.runtime.harness))
                    .then(|| "messages the agent held started another turn".to_string())
                }
                Ok(None) => Some(format!(
                    "the key that stops the turn was pressed, but the turn did not end within {} s",
                    TURN_STOP_LIMIT.as_secs()
                )),
                Err(err) => Some(format!("the turn could not be stopped: {err:#}")),
            };
            if let Some(detail) = refusal {
                return Ok(refuse(AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::Busy,
                    detail,
                ))
                .await);
            }
        }
    }

    let mut return_request = match candidate.proposed_return_request() {
        Ok(request) => request,
        Err(receipt) => {
            return Ok(refuse(receipt).await);
        }
    };
    if let Some(proposed) = return_request.as_ref() {
        let store = request_store.clone();
        let proposed = proposed.clone();
        let (stored, created) =
            match promise::spawn::spawn_into_new_thread(move || store.create(&proposed)).await {
                Ok(result) => result,
                Err(err) => {
                    return Ok(AgentAdmissionReceipt::rejected(
                        &request,
                        AgentAdmissionStatus::InternalFailure,
                        format!("could not durably prepare return-final admission: {err:#}"),
                    ));
                }
            };
        if !created {
            return Ok(if request_matches_admission(&stored, &request) {
                AgentAdmissionReceipt::accepted(&request, Some(stored))
            } else {
                AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::Invalid,
                    "request_id was already used for different input",
                )
            });
        }
        return_request = Some(stored);
    }

    // A working Claude is stopped once it holds the message.
    let claude_held = if claude && request.mode == AgentPromptMode::Now && candidate.working() {
        Some(ClaudeHeldPrompt::new(&candidate).await)
    } else {
        None
    };

    // agy records a turn's end before its screen stops showing the turn; a
    // prompt typed meanwhile would be taken back at Enter, and no later idle
    // event would tell the sender to try again. So the screen is given time
    // to catch up before anything is written.
    let refusal = if !candidate.working()
        && wait_while_agy_screen_shows_turn(candidate.pane_id).await
        && request.mode == AgentPromptMode::Idle
    {
        Some(AgentAdmissionReceipt::rejected(
            &request,
            AgentAdmissionStatus::Busy,
            "agy's screen still shows a turn running; nothing was written",
        ))
    } else {
        Mux::get().agent_service().validate_admission(&candidate)
    };
    if let Some(receipt) = refusal {
        return Ok(refuse(receipt).await);
    }

    if Mux::get().thaw_agent_pane(candidate.pane_id) {
        smol::Timer::after(AGENT_THAW_SETTLE).await;
    }
    // From here until the message has left the input box, what a person types
    // waits, so that it neither joins the message nor submits it early.
    let keys_held = match mux::agent_typing::hold(candidate.pane_id).await {
        Ok(held) => held,
        Err(reason) => {
            return Ok(refuse(AgentAdmissionReceipt::rejected(
                &request,
                AgentAdmissionStatus::Blocked,
                reason,
            ))
            .await);
        }
    };
    let event_store = Mux::get().agent_service().event_store();
    let events_before_write = event_store.latest_sequence();
    let written_at = std::time::SystemTime::now();
    // Enter goes in its own write once the agent has drawn the prompt. An
    // Enter that arrives while a program is still taking a paste can be
    // dropped: Claude discards it when a pasted line ends like an image path.
    let delivery = match Mux::get().agent_service().write_admitted_prompt(&candidate) {
        Ok(()) => {
            wait_for_redraw(candidate.pane_id).await;
            let withdrawn = if request.mode == AgentPromptMode::Idle {
                Mux::get().withdraw_typed_input_if_agent_working(candidate.pane_id)
            } else {
                Ok(false)
            };
            match withdrawn {
                Ok(true) => {
                    wait_for_redraw(candidate.pane_id).await;
                    if Mux::get().agy_input_box_empty(candidate.pane_id) {
                        return Ok(refuse(AgentAdmissionReceipt::rejected(
                            &request,
                            AgentAdmissionStatus::Busy,
                            "agy started a turn before the prompt was submitted; the prompt \
                             was taken back out of its input box",
                        ))
                        .await);
                    }
                    Err(anyhow!(
                        "agy started a turn before the prompt was submitted, and the prompt \
                         could not be taken back out of its input box"
                    ))
                }
                Ok(false) => {
                    // A click may have taken the keyboard from the box; the
                    // confirmation tries again if it does not come back.
                    mux::typed_prompt::focus_input_box(candidate.pane_id)
                        .await
                        .and_then(|_| {
                            Mux::get()
                                .agent_service()
                                .submit_admitted_prompt(&candidate)
                        })
                }
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    };
    match delivery {
        Ok(()) => {
            keys_held.submitted();
            if let Some(mut nested) = return_request {
                keys_held.until_taken();
                nested.mark_submitted();
                let store = request_store;
                let save_result = promise::spawn::spawn_into_new_thread(move || {
                    store.save(&mut nested)?;
                    Ok(nested)
                })
                .await;
                match save_result {
                    Ok(saved) => Ok(AgentAdmissionReceipt::accepted(&request, Some(saved))),
                    Err(err) => Ok(AgentAdmissionReceipt::indeterminate(
                        &request,
                        None,
                        format!(
                            "prompt was written but its receipt could not be persisted: {err:#}"
                        ),
                    )),
                }
            } else {
                // Written bytes are not delivery: a harness can drop input, for
                // example while one of its own dialogs holds keyboard focus.
                let taken = if request.mode == AgentPromptMode::Idle {
                    None
                } else {
                    taken_into_running_turn(&candidate).await
                };
                let confirmed = match taken {
                    Some(taken) => Ok(taken),
                    None => {
                        let confirmed = confirm_admitted_input(
                            &candidate,
                            &event_store,
                            events_before_write,
                            written_at,
                        );
                        match &claude_held {
                            // Events can lag while the turn to stop runs on.
                            Some(Ok(held)) => {
                                smol::future::or(confirmed, async {
                                    held.recorded(written_at).await;
                                    Ok(AdmittedInput::Recorded)
                                })
                                .await
                            }
                            _ => confirmed.await,
                        }
                    }
                };
                drop(keys_held);
                let (confirmed, with_more) = match confirmed {
                    Ok(AdmittedInput::RecordedWithMore) => (Ok(AdmittedInput::Recorded), true),
                    confirmed => (confirmed, false),
                };
                if matches!(
                    confirmed,
                    Ok(AdmittedInput::Recorded | AdmittedInput::Held(_))
                ) {
                    Mux::get().forget_typed_prompt(candidate.pane_id);
                }
                let not_stopped = if claude_held.is_some() {
                    ". Its turn was not stopped"
                } else {
                    ""
                };
                if matches!(confirmed, Ok(AdmittedInput::TakenBack)) {
                    return Ok(refuse(AgentAdmissionReceipt::rejected(
                        &request,
                        AgentAdmissionStatus::Blocked,
                        format!(
                            "the agent did not take the prompt from its input box, so it was \
                             taken back out unsubmitted{not_stopped}"
                        ),
                    ))
                    .await);
                }
                let mut receipt = match confirmed {
                    Ok(AdmittedInput::TakenBack | AdmittedInput::RecordedWithMore) => {
                        unreachable!("handled above")
                    }
                    Ok(AdmittedInput::Held(detail)) => {
                        let mut receipt =
                            AgentAdmissionReceipt::indeterminate(&request, None, detail);
                        receipt.prompt_written = Some(true);
                        receipt
                    }
                    Ok(AdmittedInput::Recorded) if claude_held.is_some() => {
                        let stopped = match claude_held.expect("checked above") {
                            Ok(held) => held.stop_turn(candidate.pane_id, written_at).await,
                            Err(err) => Err(err),
                        };
                        match stopped {
                            Ok(stopped) => {
                                interrupted.store(stopped, Ordering::Relaxed);
                                AgentAdmissionReceipt::accepted(&request, None)
                            }
                            Err(err) => {
                                let mut receipt = AgentAdmissionReceipt::indeterminate(
                                    &request,
                                    None,
                                    format!(
                                        "Claude holds the message for after its current step, \
                                         since its turn could not be stopped: {err:#}"
                                    ),
                                );
                                receipt.prompt_written = Some(true);
                                receipt
                            }
                        }
                    }
                    // Claude was already working, so its status says nothing
                    // about this message.
                    Ok(AdmittedInput::Recorded) if candidate.working() => {
                        AgentAdmissionReceipt::accepted(&request, None)
                    }
                    // A slash command is done once Claude records it; many
                    // never start work or change Claude's status.
                    Ok(AdmittedInput::Recorded)
                        if mux::agent::is_claude_command(&request.prompt) =>
                    {
                        AgentAdmissionReceipt::accepted(&request, None)
                    }
                    Ok(AdmittedInput::Recorded) => {
                        // Claude can record a prompt without working on it.
                        // Its own status must have changed since the write.
                        let metadata = candidate.metadata.clone();
                        let deadline = std::time::Instant::now() + CLAUDE_STATUS_CONFIRMATION;
                        let mut changed;
                        loop {
                            let metadata = metadata.clone();
                            changed = promise::spawn::spawn_into_new_thread(move || {
                                Ok(mux::agent::claude_status_changed_since(
                                    &metadata, written_at,
                                ))
                            })
                            .await
                            .unwrap_or(None);
                            if changed != Some(false) || std::time::Instant::now() >= deadline {
                                break;
                            }
                            smol::Timer::after(std::time::Duration::from_millis(200)).await;
                        }
                        if changed == Some(false) {
                            let mut receipt = AgentAdmissionReceipt::indeterminate(
                                &request,
                                None,
                                "prompt was written and recorded, but Claude did not start working on it",
                            );
                            receipt.prompt_written = Some(true);
                            receipt
                        } else {
                            AgentAdmissionReceipt::accepted(&request, None)
                        }
                    }
                    Ok(AdmittedInput::NotRecorded { other_input }) => {
                        let mux = Mux::get();
                        let pane_id = candidate.pane_id;
                        if !other_input
                            && (mux.typed_prompt_in_box(pane_id)
                                || mux.typed_prompt_undrawn(pane_id))
                        {
                            mux.agent_service()
                                .admitted_prompt_left_unsubmitted(&candidate);
                        }
                        let detail = if other_input {
                            "prompt was written, but the agent recorded different input instead, \
                             which may combine this prompt with text already in its input box"
                                .to_string()
                        } else if Mux::get().typed_prompt_in_box(candidate.pane_id) {
                            "prompt was written but is still in the agent's input box: the agent did \
                             not take it, and it could not be taken back out"
                                .to_string()
                        } else if Mux::get().typed_prompt_undrawn(candidate.pane_id) {
                            "prompt was written, but the agent neither recorded it nor showed it in \
                             its input box, where it may still appear"
                                .to_string()
                        } else {
                            format!(
                                "prompt was written, but the agent did not record it within {} s",
                                ADMISSION_TURN_CONFIRMATION.as_secs()
                            )
                        };
                        let mut receipt = AgentAdmissionReceipt::indeterminate(
                            &request,
                            None,
                            detail + not_stopped,
                        );
                        receipt.prompt_written = Some(true);
                        receipt
                    }
                    Err(err) => {
                        let mut receipt = AgentAdmissionReceipt::indeterminate(
                            &request,
                            None,
                            format!(
                                "prompt was written, but its turn could not be observed: \
                                 {err:#}{not_stopped}"
                            ),
                        );
                        receipt.prompt_written = Some(true);
                        receipt
                    }
                };
                if with_more && receipt.status == AgentAdmissionStatus::Accepted {
                    receipt.detail = Some(
                        "the agent recorded the whole message with a few characters more, which \
                         were typed into its input box beside it"
                            .to_string(),
                    );
                }
                receipt.interrupted = interrupted.load(Ordering::Relaxed);
                let store = admission_store;
                let stored_receipt = receipt.clone();
                match promise::spawn::spawn_into_new_thread(move || store.finish(&stored_receipt))
                    .await
                {
                    Ok(()) => Ok(receipt),
                    Err(err) => Ok(AgentAdmissionReceipt::indeterminate(
                        &request,
                        None,
                        format!(
                            "prompt was written but its receipt could not be persisted: {err:#}"
                        ),
                    )),
                }
            }
        }
        Err(err) if err.is::<mux::agent_admission::PromptNotWritten>() => {
            // A check just before writing found the pane changed, such as
            // input that arrived while a frozen agent woke: nothing was
            // written, so the sender may deliver the prompt again.
            let receipt = err
                .downcast::<mux::agent_admission::PromptNotWritten>()
                .expect("checked above")
                .0;
            Ok(refuse(receipt).await)
        }
        Err(err) => {
            let detail = format!("prompt delivery may have been partial: {err:#}");
            if let Some(nested) = return_request {
                let mut nested =
                    mux::agent_admission::reconcile_written_request_after_failure(nested, &detail);
                let store = request_store;
                let nested_for_receipt = nested.clone();
                let _ =
                    promise::spawn::spawn_into_new_thread(move || store.save(&mut nested)).await;
                Ok(AgentAdmissionReceipt::indeterminate(
                    &request,
                    Some(nested_for_receipt),
                    detail,
                ))
            } else {
                let receipt = AgentAdmissionReceipt::indeterminate(&request, None, detail);
                let store = admission_store;
                let stored_receipt = receipt.clone();
                let _ =
                    promise::spawn::spawn_into_new_thread(move || store.finish(&stored_receipt))
                        .await;
                Ok(receipt)
            }
        }
    }
}

/// How long a stopped turn has to end.
const TURN_STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
/// The time between two presses of a key that a harness wants pressed twice.
const STOP_KEY_GAP: std::time::Duration = std::time::Duration::from_millis(400);

/// Why no key that would stop the pane's running turn can be pressed.
fn why_turn_cannot_be_stopped(pane_id: mux::pane::PaneId) -> Option<String> {
    let mux = Mux::get();
    if mux
        .agy_input_box(pane_id)
        .is_some_and(|state| state.queued || !state.queued_inputs.is_empty())
    {
        return Some(
            "agy holds messages, which stopping its turn would put back into its input box"
                .to_string(),
        );
    }
    mux.agent_stop_key(pane_id)
        .is_none()
        .then(|| "the agent's screen names no key that stops its turn".to_string())
}

/// Presses the key that stops the running turn, as often as the screen asks.
async fn press_stop_key(pane_id: mux::pane::PaneId) -> anyhow::Result<()> {
    let key = Mux::get()
        .agent_stop_key(pane_id)
        .context("the agent's screen names no key that stops its turn")?;
    Mux::get().press_agent_key(pane_id, &key.bytes)?;
    smol::Timer::after(STOP_KEY_GAP).await;
    let again = Mux::get()
        .agent_stop_key(pane_id)
        .is_some_and(|shown| shown.again);
    if key.twice || again {
        Mux::get().press_agent_key(pane_id, &key.bytes)?;
    }
    Ok(())
}

/// Stops the turn running in the candidate's agent and returns the agent as
/// observed once that turn has ended, or None when it did not end in time.
async fn stop_turn(
    candidate: &mux::agent_admission::AgentAdmissionCandidate,
) -> anyhow::Result<Option<mux::agent_admission::AgentAdmissionCandidate>> {
    use mux::agent_admission::AgentAdmissionCapture;
    press_stop_key(candidate.pane_id).await?;
    let deadline = std::time::Instant::now() + TURN_STOP_LIMIT;
    loop {
        let current = match Mux::get()
            .agent_service()
            .capture_admission(candidate.request.clone())
        {
            AgentAdmissionCapture::Candidate(current) => current,
            AgentAdmissionCapture::Rejected(receipt) => {
                anyhow::bail!(receipt.detail.unwrap_or_default())
            }
        };
        let current = promise::spawn::spawn_into_new_thread(move || Ok(current.refresh())).await?;
        if !current.working() || current.turn_id() != candidate.turn_id() {
            return Ok(Some(current));
        }
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        smol::Timer::after(std::time::Duration::from_millis(200)).await;
    }
}

/// Follows a prompt sent to a working Claude in Claude's transcript, which
/// says whether Claude still holds it sooner than the agent's events can.
struct ClaudeHeldPrompt {
    transcript: std::path::PathBuf,
    /// The transcript's length before the prompt was written.
    from: u64,
    prompt: String,
}

impl ClaudeHeldPrompt {
    /// Call it before the prompt is written.
    async fn new(
        candidate: &mux::agent_admission::AgentAdmissionCandidate,
    ) -> anyhow::Result<Self> {
        let transcript = std::path::PathBuf::from(
            candidate
                .runtime
                .session_path
                .as_ref()
                .context("Claude's transcript is not known")?,
        );
        let path = transcript.clone();
        let from =
            promise::spawn::spawn_into_new_thread(move || Ok(std::fs::metadata(path)?.len()))
                .await
                .context("Claude's transcript could not be read")?;
        Ok(Self {
            transcript,
            from,
            prompt: candidate.request.prompt.clone(),
        })
    }

    async fn state(
        &self,
        written_at: std::time::SystemTime,
    ) -> anyhow::Result<mux::agent::ClaudeQueuedPrompt> {
        let (transcript, from, prompt) = (self.transcript.clone(), self.from, self.prompt.clone());
        promise::spawn::spawn_into_new_thread(move || {
            mux::agent::claude_queued_prompt(&transcript, from, &prompt, written_at.into())
        })
        .await
    }

    /// Returns once Claude has recorded queuing the prompt.
    async fn recorded(&self, written_at: std::time::SystemTime) {
        loop {
            match self.state(written_at).await {
                Ok(mux::agent::ClaudeQueuedPrompt::NotRecorded) => {}
                Ok(_) => return,
                Err(err) => log::debug!("reading {}: {err:#}", self.transcript.display()),
            }
            smol::Timer::after(std::time::Duration::from_millis(200)).await;
        }
    }

    /// Stops Claude if it holds the prompt, which it then sends at once.
    /// Returns whether it had to be stopped: a prompt that its turn has
    /// already read, or that started a turn, is left alone.
    async fn stop_turn(
        &self,
        pane_id: mux::pane::PaneId,
        written_at: std::time::SystemTime,
    ) -> anyhow::Result<bool> {
        use mux::agent::ClaudeQueuedPrompt::Held;
        if self.state(written_at).await? != Held {
            return Ok(false);
        }
        press_stop_key(pane_id).await?;
        let deadline = std::time::Instant::now() + TURN_STOP_LIMIT;
        while self.state(written_at).await? == Held {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "Claude still holds it {} s after the key was pressed",
                TURN_STOP_LIMIT.as_secs()
            );
            smol::Timer::after(std::time::Duration::from_millis(100)).await;
        }
        Ok(true)
    }
}

/// How long agy has to show a message submitted during a turn as held, and
/// then as being sent.
const AGY_HELD_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Whether a harness that records no input until its turn reads it took a
/// message submitted during a turn, as its screen shows; None when the
/// harness's records are to be read instead. agy holds the message until its
/// send-now key is pressed.
async fn taken_into_running_turn(
    candidate: &mux::agent_admission::AgentAdmissionCandidate,
) -> Option<AdmittedInput> {
    let pane_id = candidate.pane_id;
    match candidate.runtime.harness {
        mux::agent::AgentHarness::Agy => {}
        mux::agent::AgentHarness::Opencode
        | mux::agent::AgentHarness::Qwen
        | mux::agent::AgentHarness::Pi
            if candidate.working() =>
        {
            wait_for_redraw(pane_id).await;
            return (Mux::get().agent_input_box(pane_id) == mux::AgentInputBox::Ready)
                .then_some(AdmittedInput::Recorded);
        }
        _ => return None,
    }
    let deadline = std::time::Instant::now() + AGY_HELD_LIMIT;
    let mut pressed = false;
    loop {
        smol::Timer::after(std::time::Duration::from_millis(100)).await;
        let state = Mux::get().agy_input_box(pane_id)?;
        let held = !state.queued_inputs.is_empty();
        if pressed && state.send_now_key.is_none() {
            return Some(AdmittedInput::Recorded);
        }
        if !pressed && state.send_now_key.is_some() {
            if let Err(err) = Mux::get().send_held_agy_messages(pane_id) {
                return Some(AdmittedInput::Held(format!(
                    "agy holds the message until its turn ends: {err:#}"
                )));
            }
            pressed = true;
        }
        if std::time::Instant::now() >= deadline {
            return held.then(|| {
                AdmittedInput::Held("agy holds the message until its turn ends".to_string())
            });
        }
        // An idle agy starts a turn with the message and holds nothing.
        if !pressed && !held && !candidate.working() && !state.queued && state.text.is_empty() {
            return None;
        }
    }
}

/// Stops the turn running in an agent without sending it anything.
async fn interrupt_agent(
    agent_id: String,
    incarnation_id: String,
) -> anyhow::Result<mux::agent_admission::AgentInterruptReceipt> {
    use mux::agent_admission::{
        AgentAdmissionCapture, AgentAdmissionStatus, AgentInterruptReceipt, AgentInterruptStatus,
        AgentPromptAdmissionRequest, AgentPromptMode,
    };
    let receipt = |status, detail: Option<String>| AgentInterruptReceipt {
        schema: mux::agent_admission::AGENT_API_SCHEMA.to_string(),
        status,
        agent_id: agent_id.clone(),
        incarnation_id: incarnation_id.clone(),
        detail,
    };
    let target = AgentPromptAdmissionRequest {
        request_id: "interrupt".to_string(),
        agent_id: agent_id.clone(),
        incarnation_id: incarnation_id.clone(),
        prompt: "interrupt".to_string(),
        paste: false,
        return_final: false,
        timeout_ms: 0,
        mode: AgentPromptMode::Now,
    };
    let candidate = match Mux::get().agent_service().capture_admission(target) {
        AgentAdmissionCapture::Candidate(candidate) => candidate,
        AgentAdmissionCapture::Rejected(rejected) => {
            let status = match rejected.status {
                AgentAdmissionStatus::StaleIncarnation => AgentInterruptStatus::StaleIncarnation,
                _ => AgentInterruptStatus::Unavailable,
            };
            return Ok(receipt(status, rejected.detail));
        }
    };
    let _input_box = match mux::agent_input_lease::hold(candidate.pane_id).await {
        Ok(held) => held,
        Err(reason) => return Ok(receipt(AgentInterruptStatus::Blocked, Some(reason))),
    };
    let candidate = promise::spawn::spawn_into_new_thread(move || Ok(candidate.refresh())).await?;
    if !candidate.runtime.alive {
        return Ok(receipt(
            AgentInterruptStatus::Unavailable,
            Some("the target agent is not alive".to_string()),
        ));
    }
    if let Some(reason) = mux::agent::input_blocked_reason(&candidate.runtime) {
        return Ok(receipt(AgentInterruptStatus::Blocked, Some(reason)));
    }
    if !candidate.working() {
        return Ok(receipt(AgentInterruptStatus::AlreadyIdle, None));
    }
    if !mux::agent::can_stop_turn(&candidate.runtime.harness) {
        return Ok(receipt(
            AgentInterruptStatus::Unsupported,
            Some(format!(
                "{} has no known way to stop a turn",
                candidate.runtime.harness.name()
            )),
        ));
    }
    if let Some(reason) = why_turn_cannot_be_stopped(candidate.pane_id) {
        return Ok(receipt(AgentInterruptStatus::Blocked, Some(reason)));
    }
    Ok(match stop_turn(&candidate).await {
        Ok(Some(_)) => receipt(AgentInterruptStatus::Interrupted, None),
        Ok(None) => receipt(
            AgentInterruptStatus::Unconfirmed,
            Some(format!(
                "the key was pressed, but the turn did not end within {} s",
                TURN_STOP_LIMIT.as_secs()
            )),
        ),
        Err(err) => receipt(AgentInterruptStatus::Unconfirmed, Some(format!("{err:#}"))),
    })
}

/// Makes an agent's input box ready for a message: reports why nothing may
/// be written, sets aside a draft in Claude's box that nobody is typing, or
/// closes agy's quota menu, skips its feedback survey or gives Grok's box the
/// keyboard, and confirms on the screen that the box is then empty.
async fn prepare_agent_input_box(pane_id: mux::pane::PaneId) -> anyhow::Result<Option<String>> {
    use mux::AgentInputBox;
    let mut input_box = Mux::get().agent_input_box(pane_id);
    if let AgentInputBox::ClaudeTextAfterCaret(text) = input_box {
        input_box = claude_box_after_pressing_end(pane_id, text).await?;
    }
    match input_box {
        AgentInputBox::Ready => Ok(None),
        AgentInputBox::Blocked(reason) => Ok(Some(reason)),
        AgentInputBox::ClaudeTextAfterCaret(_) => Ok(Some(
            "the input box changed while it was being read".to_string(),
        )),
        AgentInputBox::UnsentPrompt => {
            Ok((!mux::typed_prompt::take_back(pane_id).await?).then(|| {
                "the input box holds an earlier prompt from Wakterm, which could not be taken \
                 back out"
                    .to_string()
            }))
        }
        AgentInputBox::IdleClaudeDraft => {
            Mux::get().stash_claude_draft(pane_id)?;
            // Waits for the box itself, since a Claude that just woke also
            // redraws before it takes the key.
            let holds_draft = wait_while(
                || Mux::get().agent_input_box(pane_id) != AgentInputBox::Ready,
                REDRAW_UNRESPONSIVE_LIMIT,
            )
            .await;
            Ok(holds_draft
                .then(|| "the input box holds a draft that Claude did not set aside".to_string()))
        }
        AgentInputBox::AgyQuotaMenu => {
            Mux::get().close_agy_quota_menu(pane_id)?;
            wait_for_redraw(pane_id).await;
            Ok(match Mux::get().agent_input_box(pane_id) {
                AgentInputBox::Ready => None,
                _ => Some("agy's quota menu did not close with Esc".to_string()),
            })
        }
        AgentInputBox::AgySurvey => {
            Mux::get().skip_agy_feedback_survey(pane_id)?;
            wait_for_redraw(pane_id).await;
            Ok(match Mux::get().agent_input_box(pane_id) {
                AgentInputBox::Ready => None,
                _ => Some("agy's feedback survey did not close when skipped".to_string()),
            })
        }
        AgentInputBox::GrokTranscriptFocused => {
            let focused = mux::typed_prompt::focus_input_box(pane_id).await?
                && Mux::get().agent_input_box(pane_id) == AgentInputBox::Ready;
            Ok((!focused).then(|| "Grok did not give its input box the keyboard".to_string()))
        }
    }
}

/// Presses End in a Claude box showing `text` after a caret at its start.
/// A caret that moves shows a draft, which is then read like any other; one
/// that stays shows the box is empty and `text` was left on the screen.
async fn claude_box_after_pressing_end(
    pane_id: mux::pane::PaneId,
    text: String,
) -> anyhow::Result<mux::AgentInputBox> {
    use mux::AgentInputBox;
    let thawed = Mux::get().press_end_in_claude_box(pane_id)?;
    let patience = if thawed {
        REDRAW_UNRESPONSIVE_LIMIT
    } else {
        CLAUDE_END_KEY_PATIENCE
    };
    let deadline = std::time::Instant::now() + patience;
    loop {
        smol::Timer::after(std::time::Duration::from_millis(50)).await;
        match Mux::get().agent_input_box(pane_id) {
            AgentInputBox::ClaudeTextAfterCaret(shown) if shown == text => {
                if std::time::Instant::now() >= deadline {
                    Mux::get().note_claude_stale_box_text(pane_id, text);
                    return Ok(Mux::get().agent_input_box(pane_id));
                }
            }
            other => return Ok(other),
        }
    }
}

/// How long agy's screen has to stop showing a turn its records show ended.
const AGY_SCREEN_CATCH_UP: std::time::Duration = std::time::Duration::from_secs(5);

/// Waits while the pane's agy shows a turn on its screen, up to
/// `AGY_SCREEN_CATCH_UP`, returning whether it still does.
async fn wait_while_agy_screen_shows_turn(pane_id: mux::pane::PaneId) -> bool {
    wait_while(
        || Mux::get().agy_screen_shows_turn(pane_id),
        AGY_SCREEN_CATCH_UP,
    )
    .await
}

/// Checks `holds` every 50 ms while it holds, up to `limit`, returning
/// whether it still holds.
async fn wait_while(mut holds: impl FnMut() -> bool, limit: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while holds() {
        if std::time::Instant::now() >= deadline {
            return true;
        }
        smol::Timer::after(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// How long Claude has to move its caret when End is pressed.
const CLAUDE_END_KEY_PATIENCE: std::time::Duration = std::time::Duration::from_secs(2);

/// Checks that a ResizeTab request sizes each of the tab's panes exactly
/// once, with no empty size, so that it can be refused before any pane
/// changes.
/// A request handler that holds its thread this long is logged with its
/// line, since most run on the main thread, which then waits for it.
const SLOW_HANDLER: Duration = Duration::from_millis(200);
/// A request answered this long after it arrived is logged by its type.
const SLOW_RESPONSE: Duration = Duration::from_secs(1);
/// Requests whose answer waits on an agent or for events by design.
const WAITING_REQUESTS: &[&str] = &[
    "AdmitAgentPrompt",
    "InterruptAgent",
    "ReadAgentEvents",
    "ListAgentRequestEvents",
    "ReadAgentOutput",
    "ResolveAgentApproval",
];

const REDRAW_SETTLE: std::time::Duration = std::time::Duration::from_millis(150);
const REDRAW_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
/// How long to wait for a program that has drawn nothing since the write.
/// It has not read the input yet, as when it was frozen and its memory is
/// being paged back in, and an Enter written now would arrive with the text.
const REDRAW_UNRESPONSIVE_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Waits until the pane has drawn what was just typed into it: its output
/// changed and then stayed unchanged for `REDRAW_SETTLE`, or `REDRAW_LIMIT`
/// passed since it first changed, or it drew nothing for
/// `REDRAW_UNRESPONSIVE_LIMIT`.
pub(crate) async fn wait_for_redraw(pane_id: mux::pane::PaneId) {
    wait_until_output_settles(
        || {
            Mux::get()
                .get_pane(pane_id)
                .map(|pane| pane.get_current_seqno())
        },
        REDRAW_SETTLE,
        REDRAW_LIMIT,
        REDRAW_UNRESPONSIVE_LIMIT,
    )
    .await;
}

/// Waits until `seqno`, a pane's output sequence number, has changed and
/// then stayed unchanged for `settle`. Gives up `limit` after the first
/// change, or after `unresponsive_limit` without any. Returns at once when
/// the pane is gone.
async fn wait_until_output_settles(
    seqno: impl Fn() -> Option<usize>,
    settle: std::time::Duration,
    limit: std::time::Duration,
    unresponsive_limit: std::time::Duration,
) {
    let started = std::time::Instant::now();
    let mut last = seqno();
    let mut first_change = None;
    let mut changed_at = None;
    while match first_change {
        Some(first) => std::time::Instant::now() < first + limit,
        None => started.elapsed() < unresponsive_limit,
    } {
        smol::Timer::after(std::time::Duration::from_millis(10)).await;
        let current = seqno();
        if current.is_none() {
            return;
        }
        if current != last {
            last = current;
            let now = std::time::Instant::now();
            first_change.get_or_insert(now);
            changed_at = Some(now);
        } else if changed_at.is_some_and(|at: std::time::Instant| at.elapsed() >= settle) {
            return;
        }
    }
}

enum AdmittedInput {
    Recorded,
    /// Recorded whole, with a few characters typed beside it.
    RecordedWithMore,
    NotRecorded {
        other_input: bool,
    },
    /// The harness holds the prompt until its turn ends, for this reason.
    Held(String),
    /// The agent left the prompt in its input box, and Wakterm took it out.
    TakenBack,
}

/// Waits for the agent to record an admitted prompt. Harnesses that record
/// input hashes must record this exact prompt; for the others, a new turn
/// confirms it. An agent can leave a prompt in its input box: Claude drops
/// the Enter that followed it or ignores it while it compacts, and a click
/// in Grok's transcript takes the keyboard from its box. So while the agent
/// is idle and shows the prompt in its input box, Enter is pressed again.
/// For Claude that goes on for up to `CLAUDE_SUBMIT_PATIENCE` while the
/// prompt stays in the box or Claude has yet to draw it there. Anyone else's
/// input to the pane stops it. A prompt still in the box at the end is taken
/// back out.
async fn confirm_admitted_input(
    candidate: &mux::agent_admission::AgentAdmissionCandidate,
    event_store: &mux::agent_event::AgentEventStore,
    mut after_sequence: u64,
    written_at: std::time::SystemTime,
) -> anyhow::Result<AdmittedInput> {
    use mux::agent_event::InputWait;
    let request = &candidate.request;
    let harness = &candidate.runtime.harness;
    let input_sha256 = mux::agent::records_input_events(harness)
        .then(|| mux::agent::message_sha256(&request.prompt));
    let claude = matches!(harness, mux::agent::AgentHarness::Claude);
    let command =
        mux::agent::confirms_commands(harness) && mux::agent::is_claude_command(&request.prompt);
    let started = std::time::Instant::now();
    let mut deadline = started + ADMISSION_TURN_CONFIRMATION;
    let mut other_input = false;
    let mut inputs_seen = Mux::get()
        .agent_service()
        .agent_input_generation(candidate.pane_id);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let window = if std::time::Instant::now() < started + ADMISSION_TURN_CONFIRMATION {
            remaining.min(RESUBMIT_AFTER)
        } else {
            remaining.min(CLAUDE_RESUBMIT_LATER)
        };
        let recorded = event_store.wait_for_input(
            &request.request_id,
            &request.agent_id,
            &request.incarnation_id,
            input_sha256.as_deref(),
            command,
            after_sequence,
            window,
        );
        let started_over = async {
            if !command || !matches!(harness, mux::agent::AgentHarness::Agy) {
                return smol::future::pending().await;
            }
            agy_starts_new_conversation(&candidate.metadata, written_at).await;
            Ok(InputWait::Recorded)
        };
        match smol::future::or(recorded, started_over).await? {
            InputWait::Recorded => return Ok(AdmittedInput::Recorded),
            InputWait::RecordedWithMore => return Ok(AdmittedInput::RecordedWithMore),
            InputWait::Unobservable => return Ok(AdmittedInput::NotRecorded { other_input }),
            InputWait::Pending {
                after_sequence: next,
                other_input: other,
            } => {
                after_sequence = next;
                other_input |= other;
            }
        }
        // A person whose keys wait is not kept waiting for an agent that
        // leaves the prompt in its box.
        let person_waits = started.elapsed() >= PERSON_PATIENCE
            && mux::agent_typing::person_waits(candidate.pane_id)
            && Mux::get().typed_prompt_in_box(candidate.pane_id);
        if person_waits || std::time::Instant::now() >= deadline {
            // A prompt still in Claude's input box, or not drawn by a
            // Claude that did nothing since, has not been taken yet, unless
            // somebody else typed.
            let mux = Mux::get();
            let pane_id = candidate.pane_id;
            let waiting = claude
                && !person_waits
                && !other_input
                && deadline < started + CLAUDE_SUBMIT_PATIENCE
                && mux.agent_service().agent_input_generation(pane_id) == inputs_seen
                && (mux.typed_prompt_in_box(pane_id)
                    || (mux.typed_prompt_undrawn(pane_id)
                        && mux::agent::claude_idle_since(&candidate.metadata, written_at)));
            if !waiting {
                // Grok queues a message for after the turn it is running,
                // which it can start by itself as the message arrives. The
                // box was empty before the message, and nobody typed since.
                if matches!(harness, mux::agent::AgentHarness::Grok)
                    && (other_input || candidate.working())
                    && mux.agent_service().agent_input_generation(pane_id) == inputs_seen
                    && mux.input_box_empty(pane_id)
                {
                    return Ok(AdmittedInput::Held(
                        "Grok was running another turn when the message arrived, and holds the \
                         message until that turn ends"
                            .to_string(),
                    ));
                }
                if other_input || !mux::typed_prompt::take_back(pane_id).await? {
                    return Ok(AdmittedInput::NotRecorded { other_input });
                }
                break;
            }
            deadline = started + CLAUDE_SUBMIT_PATIENCE;
        }
        if !other_input {
            let mux = Mux::get();
            // Enter would do something else where the box lacks the keyboard.
            if mux.typed_prompt_in_box(candidate.pane_id)
                && !mux::typed_prompt::focus_input_box(candidate.pane_id).await?
            {
                continue;
            }
            let service = mux.agent_service();
            if service.resubmit_admitted_prompt(candidate, inputs_seen)? {
                inputs_seen = service.agent_input_generation(candidate.pane_id);
            }
        }
    }
    // The box also empties when the agent takes the prompt at an Enter that
    // was still waiting for it.
    let recorded = event_store
        .wait_for_input(
            &request.request_id,
            &request.agent_id,
            &request.incarnation_id,
            input_sha256.as_deref(),
            command,
            after_sequence,
            TAKEN_BACK_CHECK,
        )
        .await?;
    match recorded {
        InputWait::Recorded => return Ok(AdmittedInput::Recorded),
        InputWait::RecordedWithMore => return Ok(AdmittedInput::RecordedWithMore),
        InputWait::Pending {
            other_input: false, ..
        } if !claude
            || candidate.working()
            || mux::agent::claude_reports_idle(&candidate.metadata) => {}
        _ => {
            return Ok(AdmittedInput::NotRecorded { other_input: false });
        }
    }
    Mux::get()
        .agent_service()
        .admitted_prompt_taken_back(candidate);
    Ok(AdmittedInput::TakenBack)
}

/// Returns once an agy agent's process has moved to a conversation created
/// since `written_at`, which is all agy shows for a command such as `/new`.
async fn agy_starts_new_conversation(
    metadata: &mux::agent::AgentMetadata,
    written_at: std::time::SystemTime,
) {
    loop {
        let metadata = metadata.clone();
        let moved = promise::spawn::spawn_into_new_thread(move || {
            Ok(mux::harness::agy::moved_to_new_conversation(
                &metadata, written_at,
            ))
        })
        .await;
        if matches!(moved, Ok(true)) {
            return;
        }
        smol::Timer::after(std::time::Duration::from_millis(200)).await;
    }
}

async fn release_unwritten_claim(
    request: &mux::agent_admission::AgentPromptAdmissionRequest,
    request_store: mux::agent_request::AgentRequestStore,
    admission_store: mux::agent_admission::AgentAdmissionStore,
) -> anyhow::Result<()> {
    if request.return_final {
        let request_id = request.request_id.clone();
        promise::spawn::spawn_into_new_thread(move || request_store.delete_registered(&request_id))
            .await
    } else {
        let request_id = request.request_id.clone();
        promise::spawn::spawn_into_new_thread(move || {
            admission_store.release_unwritten(&request_id)
        })
        .await
    }
}

// Dancing around a little bit here; we can't directly spawn_into_main_thread the domain_spawn
// function below because the compiler thinks that all of its locals then need to be Send.
// We need to shimmy through this helper to break that aspect of the compiler flow
// analysis and allow things to compile.
fn schedule_domain_spawn_v2<SND>(
    spawn: SpawnV2,
    send_response: SND,
    client_id: Option<Arc<ClientId>>,
) where
    SND: Fn(anyhow::Result<Pdu>) + 'static,
{
    promise::spawn::spawn(async move { send_response(domain_spawn_v2(spawn, client_id).await) })
        .detach();
}

fn schedule_split_pane<SND>(split: SplitPane, send_response: SND, client_id: Option<Arc<ClientId>>)
where
    SND: Fn(anyhow::Result<Pdu>) + 'static,
{
    promise::spawn::spawn(async move { send_response(split_pane(split, client_id).await) })
        .detach();
}

async fn split_pane(split: SplitPane, client_id: Option<Arc<ClientId>>) -> anyhow::Result<Pdu> {
    let mux = Mux::get();
    let _identity = mux.with_identity(client_id);

    let (_pane_domain_id, window_id, tab_id) = mux
        .resolve_pane_id(split.pane_id)
        .ok_or_else(|| anyhow!("pane_id {} invalid", split.pane_id))?;

    // If the client provided its tab size, resize the tab first so the
    // split uses the client's actual dimensions rather than the server's
    // potentially stale size. This fixes the race where split-pane runs
    // before the client's resize PDU has been processed.
    if let Some(tab_size) = split.tab_size {
        if let Some(tab) = mux.get_tab(tab_id) {
            tab.resize(tab_size);
        }
    }

    let source = if let Some(move_pane_id) = split.move_pane_id {
        SplitSource::MovePane(move_pane_id)
    } else {
        SplitSource::Spawn {
            command: in_server_environment(split.command),
            command_dir: split.command_dir,
        }
    };

    let (pane, size) = mux
        .split_pane(split.pane_id, split.split_request, source, split.domain)
        .await?;

    Ok::<Pdu, anyhow::Error>(Pdu::SpawnResponse(SpawnResponse {
        pane_id: pane.pane_id(),
        tab_id,
        window_id,
        size,
    }))
}

/// A client's command that carries none of the client's own environment,
/// only variables set on purpose, runs in the server's environment, as a
/// default shell does. One that carries the client's environment, as older
/// clients and `--inherit-env` send, keeps it.
fn in_server_environment(
    command: Option<portable_pty::CommandBuilder>,
) -> Option<portable_pty::CommandBuilder> {
    command.map(|mut command| {
        if command.has_no_base_env() {
            command.rebase_env();
        }
        command
    })
}

async fn domain_spawn_v2(spawn: SpawnV2, client_id: Option<Arc<ClientId>>) -> anyhow::Result<Pdu> {
    let mux = Mux::get();
    let _identity = mux.with_identity(client_id);

    let (tab, pane, window_id) = mux
        .spawn_tab_or_window(
            spawn.window_id,
            spawn.domain,
            in_server_environment(spawn.command),
            spawn.command_dir,
            spawn.size,
            spawn.current_pane_id,
            spawn.workspace,
            None, // optional gui window position
        )
        .await?;

    Ok::<Pdu, anyhow::Error>(Pdu::SpawnResponse(SpawnResponse {
        pane_id: pane.pane_id(),
        tab_id: tab.tab_id(),
        window_id,
        size: tab.get_size(),
    }))
}

fn schedule_move_pane<SND>(
    request: MovePaneToNewTab,
    send_response: SND,
    client_id: Option<Arc<ClientId>>,
) where
    SND: Fn(anyhow::Result<Pdu>) + 'static,
{
    promise::spawn::spawn(async move { send_response(move_pane(request, client_id).await) })
        .detach();
}

async fn move_pane(
    request: MovePaneToNewTab,
    client_id: Option<Arc<ClientId>>,
) -> anyhow::Result<Pdu> {
    let mux = Mux::get();
    let _identity = mux.with_identity(client_id);

    let (tab, window_id) = mux
        .move_pane_to_new_tab(
            request.pane_id,
            request.window_id,
            request.workspace_for_new_window,
        )
        .await?;

    Ok::<Pdu, anyhow::Error>(Pdu::MovePaneToNewTabResponse(MovePaneToNewTabResponse {
        tab_id: tab.tab_id(),
        window_id,
    }))
}

#[cfg(test)]
mod test {
    #[test]
    fn a_resize_must_size_each_pane_of_the_tab_once() {
        let size = |cols, rows| wakterm_term::TerminalSize {
            cols,
            rows,
            pixel_width: cols * 10,
            pixel_height: rows * 20,
            dpi: 96,
        };
        let tab: HashSet<mux::pane::PaneId> = [1, 2].iter().copied().collect();
        assert!(mux::validate_resize_tab(7, &tab, &[(1, size(80, 24)), (2, size(40, 24))]).is_ok());
        // A missing, repeated, unknown or empty-sized pane is refused.
        assert!(mux::validate_resize_tab(7, &tab, &[(1, size(80, 24))]).is_err());
        assert!(
            mux::validate_resize_tab(7, &tab, &[(1, size(80, 24)), (1, size(40, 24))]).is_err()
        );
        assert!(
            mux::validate_resize_tab(7, &tab, &[(1, size(80, 24)), (3, size(40, 24))]).is_err()
        );
        assert!(mux::validate_resize_tab(7, &tab, &[(1, size(80, 24)), (2, size(0, 24))]).is_err());
        // So is one too large for a terminal's 16-bit size fields.
        assert!(
            mux::validate_resize_tab(7, &tab, &[(1, size(80, 24)), (2, size(70_000, 24))]).is_err()
        );
        assert!(
            mux::validate_resize_tab(7, &tab, &[(1, size(80, 24)), (2, size(7_000, 24))]).is_err()
        );
    }

    use super::*;

    #[test]
    fn a_client_command_without_its_environment_runs_in_the_servers() {
        use portable_pty::CommandBuilder;
        // The server's own base environment, which on Windows takes PATH
        // from the registry rather than from this process.
        let server = CommandBuilder::from_argv(vec!["true".into()]);

        let mut bare = CommandBuilder::from_argv_without_env(vec!["true".into()]);
        bare.env("EXPLICIT", "1");
        let bare = in_server_environment(Some(bare)).unwrap();
        assert_eq!(bare.get_env("PATH"), server.get_env("PATH"));
        assert_eq!(bare.get_env("EXPLICIT"), Some(std::ffi::OsStr::new("1")));

        // A command carrying its client's environment, as older clients and
        // --inherit-env send, keeps it.
        let mut inherited = CommandBuilder::from_argv(vec!["true".into()]);
        inherited.env("PATH", "/client/bin");
        let inherited = in_server_environment(Some(inherited)).unwrap();
        assert_eq!(
            inherited.get_env("PATH"),
            Some(std::ffi::OsStr::new("/client/bin"))
        );

        assert!(in_server_environment(None).is_none());
    }

    #[test]
    fn output_settles_after_the_last_change_or_at_the_limit() {
        use std::cell::Cell;
        use std::time::{Duration, Instant};
        let settle = Duration::from_millis(60);
        let limit = Duration::from_millis(600);
        let unresponsive = Duration::from_millis(1500);

        // Output changes for about 100 ms, then stays still.
        let started = Instant::now();
        let seqno = || Some((started.elapsed().as_millis().min(100) / 25) as usize);
        smol::block_on(wait_until_output_settles(
            seqno,
            settle,
            limit,
            unresponsive,
        ));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(160), "{waited:?}");
        assert!(waited < limit, "{waited:?}");

        // Output that keeps changing stops at the limit after its first
        // change.
        let started = Instant::now();
        let busy = || Some((started.elapsed().as_millis() / 10) as usize);
        smol::block_on(wait_until_output_settles(busy, settle, limit, unresponsive));
        let waited = started.elapsed();
        assert!(waited >= limit && waited < unresponsive, "{waited:?}");

        // A program that draws nothing is waited for longer, and one that
        // wakes up late is still caught before Enter.
        let started = Instant::now();
        smol::block_on(wait_until_output_settles(
            || Some(1),
            settle,
            limit,
            unresponsive,
        ));
        assert!(started.elapsed() >= unresponsive);
        let started = Instant::now();
        let late = || Some(usize::from(started.elapsed() >= limit + limit / 2));
        smol::block_on(wait_until_output_settles(late, settle, limit, unresponsive));
        let waited = started.elapsed();
        assert!(
            waited >= limit + limit / 2 && waited < unresponsive,
            "{waited:?}"
        );

        // A pane that is gone returns at once.
        let calls = Cell::new(0);
        let started = Instant::now();
        smol::block_on(wait_until_output_settles(
            || {
                calls.set(calls.get() + 1);
                (calls.get() == 1).then_some(1)
            },
            settle,
            limit,
            unresponsive,
        ));
        assert!(started.elapsed() < settle);
    }
    use chrono::{TimeZone, Utc};
    use mux::agent::AgentMetadata;
    use mux::client::{ClientTabViewState, ClientViewId};
    use mux::pane::{alloc_pane_id, CachePolicy, LogicalLine, Pane};
    use mux::renderable::RenderableDimensions;
    use mux::tab::{SplitDirection, SplitRequest, SplitSize, Tab};
    use mux::window::WindowId;
    use promise::spawn::SimpleExecutor;
    use rangeset::RangeSet;
    use std::io::Write;
    use std::ops::Range;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use termwiz::surface::{CursorShape, CursorVisibility, Line, SequenceNo};
    use url::Url;
    use wakterm_term::color::ColorPalette;
    use wakterm_term::{KeyCode, KeyModifiers, MouseEvent, StableRowIndex, TerminalSize};

    static TEST_AGENT_DB_ID: AtomicUsize = AtomicUsize::new(0);

    fn test_mux() -> Arc<Mux> {
        Arc::new(Mux::new_with_agent_state_path(
            None,
            std::env::temp_dir().join(format!(
                "wakterm-sessionhandler-test-{}-{}.sqlite3",
                std::process::id(),
                TEST_AGENT_DB_ID.fetch_add(1, Ordering::Relaxed)
            )),
        ))
    }

    struct TestPane {
        id: PaneId,
        size: Mutex<TerminalSize>,
        title: String,
        foreground_process_name: Option<String>,
        panic_on_process_name: bool,
        panic_on_working_dir: bool,
        panic_on_focus_changed: bool,
        key_down_count: Option<Arc<AtomicUsize>>,
    }

    impl TestPane {
        fn new(id: PaneId, size: TerminalSize, title: &str) -> Arc<dyn Pane> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                title: title.to_string(),
                foreground_process_name: None,
                panic_on_process_name: false,
                panic_on_working_dir: false,
                panic_on_focus_changed: false,
                key_down_count: None,
            })
        }

        fn new_with_process(
            id: PaneId,
            size: TerminalSize,
            title: &str,
            foreground_process_name: &str,
        ) -> Arc<dyn Pane> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                title: title.to_string(),
                foreground_process_name: Some(foreground_process_name.to_string()),
                panic_on_process_name: false,
                panic_on_working_dir: false,
                panic_on_focus_changed: false,
                key_down_count: None,
            })
        }

        fn new_for_listing_regression(
            id: PaneId,
            size: TerminalSize,
            title: &str,
            foreground_process_name: &str,
        ) -> Arc<dyn Pane> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                title: title.to_string(),
                foreground_process_name: Some(foreground_process_name.to_string()),
                panic_on_process_name: true,
                panic_on_working_dir: true,
                panic_on_focus_changed: false,
                key_down_count: None,
            })
        }

        fn new_for_focus_regression(id: PaneId, size: TerminalSize, title: &str) -> Arc<dyn Pane> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                title: title.to_string(),
                foreground_process_name: None,
                panic_on_process_name: false,
                panic_on_working_dir: false,
                panic_on_focus_changed: true,
                key_down_count: None,
            })
        }

        fn new_for_input_latency(
            id: PaneId,
            size: TerminalSize,
            title: &str,
        ) -> (Arc<dyn Pane>, Arc<AtomicUsize>) {
            let key_down_count = Arc::new(AtomicUsize::new(0));
            (
                Arc::new(Self {
                    id,
                    size: Mutex::new(size),
                    title: title.to_string(),
                    foreground_process_name: None,
                    panic_on_process_name: false,
                    panic_on_working_dir: false,
                    panic_on_focus_changed: false,
                    key_down_count: Some(Arc::clone(&key_down_count)),
                }),
                key_down_count,
            )
        }
    }

    impl Pane for TestPane {
        fn pane_id(&self) -> PaneId {
            self.id
        }

        fn get_cursor_position(&self) -> StableCursorPosition {
            StableCursorPosition {
                x: 0,
                y: 0,
                shape: CursorShape::Default,
                visibility: CursorVisibility::Visible,
            }
        }

        fn get_current_seqno(&self) -> SequenceNo {
            0
        }

        fn get_changed_since(
            &self,
            _lines: Range<StableRowIndex>,
            _seqno: SequenceNo,
        ) -> RangeSet<StableRowIndex> {
            RangeSet::new()
        }

        fn with_lines_mut(
            &self,
            _stable_range: Range<StableRowIndex>,
            _with_lines: &mut dyn mux::pane::WithPaneLines,
        ) {
            unimplemented!()
        }

        fn for_each_logical_line_in_stable_range_mut(
            &self,
            _lines: Range<StableRowIndex>,
            _for_line: &mut dyn mux::pane::ForEachPaneLogicalLine,
        ) {
            unimplemented!()
        }

        fn get_lines(&self, lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
            let width = self.size.lock().unwrap().cols;
            let first = lines.start;
            let count = lines.end.saturating_sub(lines.start) as usize;
            (
                first,
                (0..count).map(|_| Line::with_width(width, 0)).collect(),
            )
        }

        fn get_logical_lines(&self, _lines: Range<StableRowIndex>) -> Vec<LogicalLine> {
            vec![]
        }

        fn get_dimensions(&self) -> RenderableDimensions {
            let size = self.size.lock().unwrap();
            RenderableDimensions {
                cols: size.cols,
                viewport_rows: size.rows,
                scrollback_rows: size.rows,
                physical_top: 0,
                scrollback_top: 0,
                dpi: size.dpi,
                pixel_width: size.pixel_width,
                pixel_height: size.pixel_height,
                reverse_video: false,
            }
        }

        fn get_title(&self) -> String {
            self.title.clone()
        }

        fn send_paste(&self, _text: &str) -> anyhow::Result<()> {
            Ok(())
        }

        fn reader(&self) -> anyhow::Result<Option<Box<dyn std::io::Read + Send>>> {
            Ok(None)
        }

        fn writer(&self) -> parking_lot::MappedMutexGuard<'_, dyn Write> {
            unimplemented!()
        }

        fn resize(&self, size: TerminalSize) -> anyhow::Result<()> {
            *self.size.lock().unwrap() = size;
            Ok(())
        }

        fn key_down(&self, _key: KeyCode, _mods: KeyModifiers) -> anyhow::Result<()> {
            if let Some(count) = &self.key_down_count {
                count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }

        fn key_up(&self, _key: KeyCode, _mods: KeyModifiers) -> anyhow::Result<()> {
            Ok(())
        }

        fn mouse_event(&self, _event: MouseEvent) -> anyhow::Result<()> {
            Ok(())
        }

        fn is_dead(&self) -> bool {
            false
        }

        fn palette(&self) -> ColorPalette {
            ColorPalette::default()
        }

        fn domain_id(&self) -> mux::domain::DomainId {
            0
        }

        fn is_mouse_grabbed(&self) -> bool {
            false
        }

        fn is_alt_screen_active(&self) -> bool {
            false
        }

        fn get_current_working_dir(&self, _policy: CachePolicy) -> Option<Url> {
            assert!(
                !self.panic_on_working_dir,
                "ListPanes should not synchronously inspect pane working directory"
            );
            None
        }

        fn get_working_dir_for_listing(&self) -> Option<Url> {
            None
        }

        fn get_foreground_process_name(&self, _policy: CachePolicy) -> Option<String> {
            assert!(
                !self.panic_on_process_name,
                "ListPanes should not synchronously inspect foreground process name"
            );
            self.foreground_process_name.clone()
        }

        fn focus_changed(&self, _focused: bool) {
            assert!(
                !self.panic_on_focus_changed,
                "SetFocusedPane should not synthesize pane focus changes"
            );
        }
    }

    struct MuxGuard;

    impl Drop for MuxGuard {
        fn drop(&mut self) {
            Mux::shutdown();
        }
    }

    lazy_static::lazy_static! {
        static ref TEST_MUX_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    }

    struct HandlerHarness {
        handler: SessionHandler,
        responses: smol::channel::Receiver<DecodedPdu>,
        render_batches: smol::channel::Receiver<RenderBatch>,
    }

    impl HandlerHarness {
        fn new(client_id: Arc<ClientId>) -> Self {
            let (tx, rx) = smol::channel::unbounded();
            let sender = PduSender::new(move |queued| {
                tx.try_send(queued.decoded).unwrap();
                Ok(())
            });
            let (render_tx, render_rx) = smol::channel::bounded(1);
            let render_sender = RenderBatchSender::new(move |batch| {
                render_tx.try_send(batch).unwrap();
                Ok(())
            });
            let mut handler = SessionHandler::new_with_authority(
                sender,
                render_sender,
                ConnectionAuthority::Host,
            );
            handler.client_id = Some(client_id);
            Self {
                handler,
                responses: rx,
                render_batches: render_rx,
            }
        }

        fn new_unregistered() -> Self {
            Self::new_unregistered_with_authority(ConnectionAuthority::Host)
        }

        fn new_unregistered_with_authority(authority: ConnectionAuthority) -> Self {
            let (tx, rx) = smol::channel::unbounded();
            let sender = PduSender::new(move |queued| {
                tx.try_send(queued.decoded).unwrap();
                Ok(())
            });
            let (render_tx, render_rx) = smol::channel::bounded(1);
            let render_sender = RenderBatchSender::new(move |batch| {
                render_tx.try_send(batch).unwrap();
                Ok(())
            });
            Self {
                handler: SessionHandler::new_with_authority(sender, render_sender, authority),
                responses: rx,
                render_batches: render_rx,
            }
        }

        fn request(&mut self, executor: &SimpleExecutor, pdu: Pdu) -> Pdu {
            self.handler.process_one(DecodedPdu { pdu, serial: 1 });
            loop {
                if let Ok(decoded) = self.responses.try_recv() {
                    return decoded.pdu;
                }
                executor.tick().unwrap();
            }
        }
    }

    #[test]
    fn a_closed_connection_frees_the_render_batch_still_queued() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let layout = build_test_layout(&mux);

        let (render_tx, render_rx) = smol::channel::bounded(1);
        let connection = Arc::new(());
        let freed = Arc::downgrade(&connection);
        let mut handler = SessionHandler::new_with_authority(
            PduSender::new(|_| Ok(())),
            RenderBatchSender::new(move |batch| {
                let _held_by_the_sender = &connection;
                render_tx.try_send(batch).unwrap();
                Ok(())
            }),
            ConnectionAuthority::Host,
        );
        handler.schedule_pane_push(layout.left_pane_id);
        while render_rx.is_empty() {
            executor.tick().unwrap();
        }

        drop(handler);
        drop(render_rx);
        assert!(freed.upgrade().is_none());
    }

    #[test]
    fn restricted_local_connection_is_metadata_only() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let layout = build_test_layout(&mux);
        let mut harness =
            HandlerHarness::new_unregistered_with_authority(ConnectionAuthority::RestrictedLocal {
                peer_pid: 4242,
            });

        assert!(matches!(
            harness.request(&executor, Pdu::ListPanes(ListPanes {})),
            Pdu::ListPanesResponse(_)
        ));

        for request in [
            Pdu::WriteToPane(WriteToPane {
                pane_id: layout.left_pane_id,
                data: b"systemctl --user start example.service\n".to_vec(),
            }),
            Pdu::SetAgentMetadata(SetAgentMetadata {
                pane_id: layout.left_pane_id,
                metadata: sample_agent_metadata("unauthorized"),
            }),
            Pdu::GetTlsCreds(GetTlsCreds {}),
            Pdu::GetAgentRequest(GetAgentRequest {
                request_id: "secret-request".to_string(),
            }),
            Pdu::ListAgentRequestEvents(ListAgentRequestEvents {
                after_sequence: 0,
                limit: 10,
            }),
            Pdu::ReadAgentOutput(ReadAgentOutput {
                agent_id: "secret-agent".to_string(),
                cursor: None,
                limit: 10,
            }),
            Pdu::ReadAgentEvents(ReadAgentEvents {
                after_sequence: 0,
                limit: 10,
                wait_ms: 0,
            }),
            Pdu::ResolveAgentApproval(ResolveAgentApproval {
                resolution: mux::agent_approval::AgentApprovalResolutionRequest {
                    request_id: "secret-approval".to_string(),
                    agent_id: "secret-agent".to_string(),
                    incarnation_id: "secret-incarnation".to_string(),
                    choice_id: "allow_once".to_string(),
                    answers: vec![],
                },
            }),
            Pdu::SearchScrollbackRequest(SearchScrollbackRequest {
                pane_id: layout.left_pane_id,
                pattern: mux::pane::Pattern::default(),
                range: 0..1,
                limit: Some(10),
            }),
            Pdu::GetPaneRenderChanges(GetPaneRenderChanges {
                pane_id: layout.left_pane_id,
            }),
            Pdu::GetLines(GetLines {
                pane_id: layout.left_pane_id,
                lines: vec![0..1],
            }),
            Pdu::GetImageCell(GetImageCell {
                pane_id: layout.left_pane_id,
                line_idx: 0,
                cell_idx: 0,
                data_hash: [0; 32],
            }),
        ] {
            match harness.request(&executor, request) {
                Pdu::ErrorResponse(ErrorResponse { reason }) => {
                    assert!(
                        reason.contains("mux control operations are denied"),
                        "{}",
                        reason
                    );
                }
                other => panic!("expected authority denial, got {:?}", other),
            }
        }
        assert!(mux.list_agents().is_empty());
    }

    #[test]
    fn restricted_agent_metadata_redacts_output_derived_content() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let layout = build_test_layout(&mux);
        mux.set_agent_metadata(layout.left_pane_id, sample_agent_metadata("secret"))
            .unwrap();
        let mut agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        agents[0].runtime.observed_turn = Some(mux::agent::AgentObservedTurn {
            provider_turn_id: "turn-secret".to_string(),
            outcome: mux::agent::AgentObservedTurnOutcome::Completed,
            started_at: None,
            completed_at: None,
            started_cursor: None,
            latest_cursor: None,
            primary_user_message_sha256: Some("prompt-hash".to_string()),
            user_message_count: 1,
            final_message: Some("private final".to_string()),
        });
        agents[0].runtime.progress_summary = Some("private progress".to_string());
        agents[0].runtime.observer_error = Some("private observer detail".to_string());

        redact_agent_content(&mut agents);

        let runtime = &agents[0].runtime;
        let turn = runtime.observed_turn.as_ref().unwrap();
        assert_eq!(turn.primary_user_message_sha256, None);
        assert_eq!(turn.final_message, None);
        assert_eq!(runtime.progress_summary, None);
        assert_eq!(runtime.observer_error, None);
        assert_eq!(turn.provider_turn_id, "turn-secret");
        assert_eq!(turn.user_message_count, 1);
    }

    #[test]
    fn restricted_local_registration_discards_client_supplied_identity() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let mut claimed = ClientId::new();
        claimed.hostname = "trusted-host".to_string();
        claimed.username = "trusted-user".to_string();
        claimed.pid = 7;
        claimed.ssh_auth_sock = Some("/run/user/1000/ssh-agent.sock".to_string());
        let claimed_view = ClientViewId("trusted-persistent-view".to_string());
        let mut harness =
            HandlerHarness::new_unregistered_with_authority(ConnectionAuthority::RestrictedLocal {
                peer_pid: 4242,
            });

        assert!(matches!(
            harness.request(
                &executor,
                Pdu::SetClientId(SetClientId {
                    client_id: claimed,
                    view_id: claimed_view.clone(),
                    is_proxy: true,
                    client_version_string: None,
                    shows_tabs: false,
                })
            ),
            Pdu::UnitResponse(_)
        ));

        let clients = mux.iter_clients();
        assert_eq!(clients.len(), 1);
        let registered = &clients[0];
        assert_eq!(registered.client_id.hostname, "restricted-local");
        assert_eq!(registered.client_id.username, "restricted");
        assert_eq!(registered.client_id.pid, 4242);
        assert_eq!(registered.client_id.ssh_auth_sock, None);
        assert_ne!(registered.view_id.as_ref(), &claimed_view);
    }

    #[test]
    fn restricted_local_client_list_hides_ssh_agent_sockets() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let mut host_id = ClientId::new();
        host_id.ssh_auth_sock = Some("/run/user/1000/ssh-agent.sock".to_string());
        mux.register_client(
            Arc::new(host_id),
            Arc::new(ClientViewId("host-view".to_string())),
        );
        let mut harness =
            HandlerHarness::new_unregistered_with_authority(ConnectionAuthority::RestrictedLocal {
                peer_pid: 4242,
            });

        let response = match harness.request(&executor, Pdu::GetClientList(GetClientList)) {
            Pdu::GetClientListResponse(response) => response,
            other => panic!("expected GetClientListResponse, got {:?}", other),
        };
        assert!(response
            .clients
            .iter()
            .all(|client| client.client_id.ssh_auth_sock.is_none()));
    }

    #[test]
    fn resize_notifications_are_suppressed_only_for_the_originating_client() {
        let client_a = Arc::new(ClientId::new());
        let client_b = Arc::new(ClientId::new());
        let mut handler_a = HandlerHarness::new(client_a.clone());
        let mut handler_b = HandlerHarness::new(client_b.clone());
        let unregistered = HandlerHarness::new_unregistered();

        assert!(handler_a
            .handler
            .notification_originates_here(Some(&client_a)));
        assert!(!handler_b
            .handler
            .notification_originates_here(Some(&client_a)));
        assert!(!unregistered
            .handler
            .notification_originates_here(Some(&client_a)));
        assert!(!handler_a.handler.notification_originates_here(None));

        handler_a.handler.client_id.take();
        handler_b.handler.client_id.take();
    }

    #[test]
    fn tab_order_requests_are_atomic_strict_and_last_accepted_wins() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let layout = build_test_layout(&mux);
        let (client_a, view_a, mut handler_a) = register_test_client(&mux, "tab-order-a");
        let (client_b, _view_b, mut handler_b) = register_test_client(&mux, "tab-order-b");
        mux.set_active_tab_for_client_view(view_a.as_ref(), layout.window_id, layout.right_tab_id)
            .unwrap();

        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_subscription = observed.clone();
        mux.subscribe(move |notification| {
            if let MuxNotification::TabOrderChanged {
                window_id,
                tab_ids,
                origin,
            } = notification
            {
                observed_for_subscription
                    .lock()
                    .unwrap()
                    .push((window_id, tab_ids, origin));
            }
            true
        });

        let cba = vec![layout.split_tab_id, layout.right_tab_id, layout.left_tab_id];
        assert!(matches!(
            handler_a.request(
                &executor,
                Pdu::SetTabOrder(SetTabOrder {
                    window_id: layout.window_id,
                    tab_ids: cba.clone(),
                })
            ),
            Pdu::UnitResponse(_)
        ));
        assert_eq!(
            mux.get_window(layout.window_id)
                .unwrap()
                .iter()
                .map(|tab| tab.tab_id())
                .collect::<Vec<_>>(),
            cba
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_a.as_ref(), layout.window_id)
                .map(|tab| tab.tab_id()),
            Some(layout.right_tab_id)
        );

        let listed = match handler_b.request(&executor, Pdu::ListPanes(ListPanes {})) {
            Pdu::ListPanesResponse(response) => response,
            other => panic!("expected ListPanesResponse, got {:?}", other),
        };
        assert_eq!(
            listed
                .tabs
                .iter()
                .filter_map(|tab| tab.window_and_tab_ids().map(|(_, tab_id)| tab_id))
                .collect::<Vec<_>>(),
            cba
        );

        for invalid in [
            vec![layout.left_tab_id, layout.left_tab_id, layout.split_tab_id],
            vec![layout.left_tab_id, layout.right_tab_id],
        ] {
            assert!(matches!(
                handler_a.request(
                    &executor,
                    Pdu::SetTabOrder(SetTabOrder {
                        window_id: layout.window_id,
                        tab_ids: invalid,
                    })
                ),
                Pdu::ErrorResponse(_)
            ));
            assert_eq!(
                mux.get_window(layout.window_id)
                    .unwrap()
                    .iter()
                    .map(|tab| tab.tab_id())
                    .collect::<Vec<_>>(),
                cba
            );
        }

        let abc = vec![layout.left_tab_id, layout.right_tab_id, layout.split_tab_id];
        assert!(matches!(
            handler_b.request(
                &executor,
                Pdu::SetTabOrder(SetTabOrder {
                    window_id: layout.window_id,
                    tab_ids: abc.clone(),
                })
            ),
            Pdu::UnitResponse(_)
        ));
        assert_eq!(
            mux.get_window(layout.window_id)
                .unwrap()
                .iter()
                .map(|tab| tab.tab_id())
                .collect::<Vec<_>>(),
            abc
        );

        let observed = observed.lock().unwrap();
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].0, layout.window_id);
        assert_eq!(observed[0].1, cba);
        assert_eq!(observed[0].2.as_ref(), Some(&client_a));
        assert_eq!(observed[1].1, abc);
        assert_eq!(observed[1].2.as_ref(), Some(&client_b));
    }

    #[test]
    fn parked_tab_requests_are_atomic_shared_and_repair_every_client_view() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let layout = build_test_layout(&mux);
        let (client_a, view_a, mut handler_a) = register_test_client(&mux, "parked-a");
        let (client_b, view_b, mut handler_b) = register_test_client(&mux, "parked-b");
        for view in [&view_a, &view_b] {
            mux.set_active_tab_for_client_view(
                view.as_ref(),
                layout.window_id,
                layout.right_tab_id,
            )
            .unwrap();
        }
        mux.set_focused_pane_for_client(client_a.as_ref(), layout.right_pane_id)
            .unwrap();
        mux.set_focused_pane_for_client(client_b.as_ref(), layout.right_pane_id)
            .unwrap();

        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_subscription = observed.clone();
        mux.subscribe(move |notification| {
            if let MuxNotification::ParkedTabsChanged {
                window_id,
                tab_ids,
                parked_tab_ids,
                origin,
            } = notification
            {
                observed_for_subscription.lock().unwrap().push((
                    window_id,
                    tab_ids,
                    parked_tab_ids,
                    origin,
                ));
            }
            true
        });

        let tab_ids = vec![layout.left_tab_id, layout.right_tab_id, layout.split_tab_id];
        assert!(matches!(
            handler_a.request(
                &executor,
                Pdu::SetParkedTabs(SetParkedTabs {
                    window_id: layout.window_id,
                    tab_ids: tab_ids.clone(),
                    parked_tab_ids: vec![layout.right_tab_id],
                })
            ),
            Pdu::UnitResponse(_)
        ));

        let window = mux.get_window(layout.window_id).unwrap();
        assert_eq!(window.parked_tab_ids(), vec![layout.right_tab_id]);
        assert_eq!(
            window
                .iter_visible()
                .map(|tab| tab.tab_id())
                .collect::<Vec<_>>(),
            vec![layout.left_tab_id, layout.split_tab_id]
        );
        drop(window);
        for view in [&view_a, &view_b] {
            assert_eq!(
                mux.get_active_tab_for_window_for_client(view.as_ref(), layout.window_id)
                    .map(|tab| tab.tab_id()),
                Some(layout.split_tab_id)
            );
        }
        for client in [&client_a, &client_b] {
            assert_eq!(
                mux.resolve_focused_pane(client.as_ref())
                    .map(|(_, _, tab_id, _)| tab_id),
                Some(layout.split_tab_id)
            );
        }

        let listed = match handler_b.request(&executor, Pdu::ListPanes(ListPanes {})) {
            Pdu::ListPanesResponse(response) => response,
            other => panic!("expected ListPanesResponse, got {:?}", other),
        };
        assert_eq!(listed.parked_tab_ids, vec![layout.right_tab_id]);

        for parked_tab_ids in [
            vec![layout.right_tab_id, layout.right_tab_id],
            tab_ids.clone(),
        ] {
            assert!(matches!(
                handler_a.request(
                    &executor,
                    Pdu::SetParkedTabs(SetParkedTabs {
                        window_id: layout.window_id,
                        tab_ids: tab_ids.clone(),
                        parked_tab_ids,
                    })
                ),
                Pdu::ErrorResponse(_)
            ));
            assert_eq!(
                mux.get_window(layout.window_id).unwrap().parked_tab_ids(),
                vec![layout.right_tab_id]
            );
        }

        assert!(matches!(
            handler_b.request(
                &executor,
                Pdu::SetClientActiveTab(SetClientActiveTab {
                    window_id: layout.window_id,
                    tab_id: layout.right_tab_id,
                })
            ),
            Pdu::UnitResponse(_)
        ));
        assert!(!mux
            .get_window(layout.window_id)
            .unwrap()
            .is_tab_parked(layout.right_tab_id));
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_b.as_ref(), layout.window_id)
                .map(|tab| tab.tab_id()),
            Some(layout.right_tab_id)
        );

        let observed = observed.lock().unwrap();
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].0, layout.window_id);
        assert_eq!(observed[0].1, tab_ids);
        assert_eq!(observed[0].2, vec![layout.right_tab_id]);
        assert_eq!(observed[0].3.as_ref(), Some(&client_a));
        assert!(observed[1].2.is_empty());
        assert_eq!(observed[1].3.as_ref(), Some(&client_b));
    }

    #[test]
    fn a_condition_is_waited_out_or_reported_still_holding_at_the_limit() {
        // agy's screen catching up three checks after its records.
        let mut checks = 0;
        let caught_up = smol::block_on(wait_while(
            || {
                checks += 1;
                checks <= 3
            },
            Duration::from_secs(5),
        ));
        assert!(!caught_up);
        assert_eq!(checks, 4);
        // A screen that keeps showing a turn is reported at the limit.
        let started = Instant::now();
        assert!(smol::block_on(wait_while(
            || true,
            Duration::from_millis(120)
        )));
        assert!(started.elapsed() >= Duration::from_millis(120));
    }

    #[test]
    fn each_tab_takes_the_size_of_the_client_showing_it_or_the_one_in_use() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let layout = build_test_layout(&mux);
        // Every pane is the mux's, so that pruning keeps them.
        for pos in mux
            .get_tab(layout.split_tab_id)
            .unwrap()
            .iter_panes_ignoring_zoom()
        {
            if mux.get_pane(pos.pane.pane_id()).is_none() {
                mux.add_pane(&pos.pane).unwrap();
            }
        }
        let (desktop, desktop_view, _desktop_handler) = register_test_client(&mux, "desktop");
        let (laptop, laptop_view, _laptop_handler) = register_test_client(&mux, "laptop");
        // A CLI client draws no tabs, so the tab its view shows is not shown.
        let (_cli, cli_view, _cli_handler) = register_test_client(&mux, "cli");
        for client in [&desktop, &laptop] {
            mux.set_client_shows_tabs(client, true);
        }
        let show = |view: &Arc<ClientViewId>, tab_id| {
            mux.set_active_tab_for_client_view(view.as_ref(), layout.window_id, tab_id)
                .unwrap()
        };
        show(&desktop_view, layout.left_tab_id);
        show(&laptop_view, layout.right_tab_id);
        show(&cli_view, layout.split_tab_id);
        let resized = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&resized);
        mux.subscribe(move |notification| {
            if let MuxNotification::TabResized {
                tab_id,
                origin,
                size,
            } = notification
            {
                seen.lock().unwrap().push((tab_id, origin, size));
            }
            true
        });
        let all_tabs = [layout.left_tab_id, layout.right_tab_id, layout.split_tab_id];
        let pane_cols = |pane_id| {
            all_tabs
                .iter()
                .filter_map(|tab_id| mux.get_tab(*tab_id))
                .flat_map(|tab| tab.iter_panes_ignoring_zoom())
                .find(|pos| pos.pane.pane_id() == pane_id)
                .unwrap()
                .pane
                .get_dimensions()
                .cols
        };
        let split_cols =
            || pane_cols(layout.split_left_pane_id) + 1 + pane_cols(layout.split_right_pane_id);
        let window_size = |client: &Arc<ClientId>, cols| {
            let _identity = mux.with_identity(Some(client.clone()));
            mux.set_client_window_size(layout.window_id, size(cols, 40))
        };
        let input = |client: &Arc<ClientId>| {
            // Input times must differ to order the clients.
            std::thread::sleep(Duration::from_millis(5));
            mux.client_had_input(client);
        };
        let drain = || {
            for _ in 0..20 {
                let _ = executor.tick_timeout(Duration::from_millis(5));
            }
        };

        // Each tab a client shows takes that client's size at once; the
        // hidden tab takes the size of the client in use, in the background.
        input(&desktop);
        window_size(&desktop, 100).unwrap();
        input(&laptop);
        window_size(&laptop, 80).unwrap();
        assert_eq!(pane_cols(layout.left_pane_id), 100);
        assert_eq!(pane_cols(layout.right_pane_id), 80);
        assert_eq!(split_cols(), 120);
        drain();
        assert_eq!(split_cols(), 80);
        // Every client is told the new size, the one it fits included.
        assert!(resized
            .lock()
            .unwrap()
            .iter()
            .all(|(_, origin, size)| origin.is_none() && size.is_some()));

        // Both show one tab: it takes the size of the client in use, and
        // the other takes it back when the user turns to it.
        show(&laptop_view, layout.left_tab_id);
        assert_eq!(pane_cols(layout.left_pane_id), 80);
        input(&desktop);
        drain();
        assert_eq!(pane_cols(layout.left_pane_id), 100);
        // The tab no client shows now follows the client in use.
        assert_eq!(split_cols(), 100);
        assert_eq!(pane_cols(layout.right_pane_id), 100);

        // Once the desktop leaves, the laptop's tabs take its size.
        mux.unregister_client(&desktop);
        drain();
        assert_eq!(pane_cols(layout.left_pane_id), 80);
        assert_eq!(split_cols(), 80);

        // A size a terminal cannot take, or for an unknown window, is
        // refused and changes nothing.
        assert!(window_size(&laptop, 0).is_err());
        {
            let _identity = mux.with_identity(Some(laptop.clone()));
            assert!(mux.set_client_window_size(9999, size(70, 40)).is_err());
        }
        drain();
        assert_eq!(pane_cols(layout.left_pane_id), 80);

        // A divider drag sets pane sizes at once, and tells clients to read
        // the layout back.
        resized.lock().unwrap().clear();
        mux.resize_tab_for_client(
            layout.split_tab_id,
            vec![
                (layout.split_left_pane_id, size(30, 40)),
                (layout.split_right_pane_id, size(49, 40)),
            ],
        )
        .unwrap();
        assert_eq!(pane_cols(layout.split_left_pane_id), 30);
        assert!(resized
            .lock()
            .unwrap()
            .iter()
            .all(|(tab_id, _, size)| *tab_id == layout.split_tab_id && size.is_none()));
    }

    struct TestLayout {
        window_id: WindowId,
        left_tab_id: TabId,
        left_pane_id: PaneId,
        right_tab_id: TabId,
        right_pane_id: PaneId,
        split_tab_id: TabId,
        split_left_pane_id: PaneId,
        split_right_pane_id: PaneId,
    }

    fn size(cols: usize, rows: usize) -> TerminalSize {
        TerminalSize {
            cols,
            rows,
            pixel_width: cols * 8,
            pixel_height: rows * 18,
            dpi: 96,
        }
    }

    fn build_test_layout(mux: &Arc<Mux>) -> TestLayout {
        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);

        let left_tab = Arc::new(Tab::new(&tab_size));
        let left_pane = TestPane::new(alloc_pane_id(), tab_size, "left");
        let left_pane_id = left_pane.pane_id();
        left_tab.assign_pane(&left_pane);
        mux.add_tab_and_active_pane(&left_tab).unwrap();
        mux.add_tab_to_window(&left_tab, window_id).unwrap();

        let right_tab = Arc::new(Tab::new(&tab_size));
        let right_pane = TestPane::new(alloc_pane_id(), tab_size, "right");
        let right_pane_id = right_pane.pane_id();
        right_tab.assign_pane(&right_pane);
        mux.add_tab_and_active_pane(&right_tab).unwrap();
        mux.add_tab_to_window(&right_tab, window_id).unwrap();

        let split_tab = Arc::new(Tab::new(&tab_size));
        let split_left = TestPane::new(alloc_pane_id(), tab_size, "split-left");
        let split_left_pane_id = split_left.pane_id();
        split_tab.assign_pane(&split_left);
        let split_right = TestPane::new(alloc_pane_id(), tab_size, "split-right");
        let split_right_pane_id = split_right.pane_id();
        split_tab
            .split_and_insert(
                0,
                SplitRequest {
                    direction: SplitDirection::Horizontal,
                    target_is_second: true,
                    top_level: false,
                    size: SplitSize::Percent(50),
                },
                split_right,
            )
            .unwrap();
        // Adds only the tab's active pane, which is the right one.
        mux.add_tab_and_active_pane(&split_tab).unwrap();
        mux.add_pane(&split_left).unwrap();
        mux.add_tab_to_window(&split_tab, window_id).unwrap();

        TestLayout {
            window_id,
            left_tab_id: left_tab.tab_id(),
            left_pane_id,
            right_tab_id: right_tab.tab_id(),
            right_pane_id,
            split_tab_id: split_tab.tab_id(),
            split_left_pane_id,
            split_right_pane_id,
        }
    }

    fn register_test_client(
        mux: &Arc<Mux>,
        view_name: &str,
    ) -> (Arc<ClientId>, Arc<ClientViewId>, HandlerHarness) {
        let client_id = Arc::new(ClientId::new());
        let view_id = Arc::new(ClientViewId(view_name.to_string()));
        mux.register_client(client_id.clone(), view_id.clone());
        let harness = HandlerHarness::new(client_id.clone());
        (client_id, view_id, harness)
    }

    fn build_focus_regression_layout(mux: &Arc<Mux>) -> (WindowId, TabId, PaneId, PaneId) {
        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);

        let tab = Arc::new(Tab::new(&tab_size));
        let left = TestPane::new(alloc_pane_id(), tab_size, "left");
        let left_pane_id = left.pane_id();
        tab.assign_pane(&left);
        let right = TestPane::new_for_focus_regression(alloc_pane_id(), tab_size, "right");
        let right_pane_id = right.pane_id();
        tab.split_and_insert(
            0,
            SplitRequest {
                direction: SplitDirection::Horizontal,
                target_is_second: true,
                top_level: false,
                size: SplitSize::Percent(50),
            },
            right,
        )
        .unwrap();
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        (window_id, tab.tab_id(), left_pane_id, right_pane_id)
    }

    #[test]
    fn set_client_id_waits_for_client_registration_before_replying() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let _layout = build_test_layout(&mux);
        let client_id = Arc::new(ClientId::new());
        let view_id = Arc::new(ClientViewId("view-a".to_string()));
        let mut harness = HandlerHarness::new_unregistered();

        harness.handler.process_one(DecodedPdu {
            pdu: Pdu::SetClientId(SetClientId {
                client_id: client_id.as_ref().clone(),
                view_id: view_id.as_ref().clone(),
                is_proxy: false,
                client_version_string: None,
                shows_tabs: false,
            }),
            serial: 1,
        });

        assert!(
            harness.responses.try_recv().is_err(),
            "SetClientId should not reply before register_client runs"
        );
        assert!(
            mux.iter_clients()
                .into_iter()
                .all(|info| info.client_id.as_ref() != client_id.as_ref()),
            "client should not be visible until the main-thread registration task runs"
        );

        let mut saw_registered = false;
        let response = loop {
            if mux
                .iter_clients()
                .into_iter()
                .any(|info| info.client_id.as_ref() == client_id.as_ref())
            {
                saw_registered = true;
            }
            if let Ok(decoded) = harness.responses.try_recv() {
                break decoded;
            }
            executor.tick().unwrap();
        };

        assert!(
            saw_registered
                || mux
                    .iter_clients()
                    .into_iter()
                    .any(|info| info.client_id.as_ref() == client_id.as_ref()),
            "client should be registered before SetClientId replies"
        );

        match response {
            DecodedPdu {
                pdu: Pdu::UnitResponse(_),
                ..
            } => {}
            other => panic!("expected UnitResponse after registration, got {:?}", other),
        }
    }

    fn sample_agent_metadata(name: &str) -> AgentMetadata {
        AgentMetadata {
            agent_id: format!("agent-{name}"),
            name: name.to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: format!("file:///tmp/{name}"),
            created_at: Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
            adopted_pid: None,
            adopted_start_time: None,
        }
    }

    #[test]
    fn render_scheduler_coalesces_until_prior_batch_is_written() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let layout = build_test_layout(&mux);
        let mut harness = HandlerHarness::new_unregistered();
        harness.handler.schedule_pane_push(layout.left_pane_id);
        while harness.render_batches.is_empty() {
            executor.tick().unwrap();
        }
        assert_eq!(harness.render_batches.len(), 1);

        let per_pane = harness.handler.per_pane(layout.left_pane_id);
        for _ in 0..10_000 {
            harness.handler.render_scheduler.schedule(
                layout.left_pane_id,
                Arc::clone(&per_pane),
                Some(InputSerial::now()),
            );
        }
        {
            let state = harness.handler.render_scheduler.state.lock().unwrap();
            assert!(state.active);
            assert_eq!(state.dirty.len(), 1);
            assert_eq!(state.dirty_ids.len(), 1);
        }
        assert_eq!(harness.render_batches.len(), 1);

        let first = harness.render_batches.try_recv().unwrap();
        drop(first);
        harness.handler.render_batch_written();
        while harness.render_batches.is_empty() {
            executor.tick().unwrap();
        }
        assert_eq!(harness.render_batches.len(), 1);

        let second = harness.render_batches.try_recv().unwrap();
        assert!(second.pdus.iter().any(|decoded| matches!(
            &decoded.pdu,
            Pdu::GetPaneRenderChangesResponse(response) if response.input_serial.is_some()
        )));
        harness.handler.render_batch_written();
        let state = harness.handler.render_scheduler.state.lock().unwrap();
        assert!(!state.active);
        assert!(state.dirty.is_empty());
    }

    #[test]
    fn pane_alert_backlog_keeps_latest_state_and_caps_events() {
        let mut pane = PerPane::default();
        for percent in 0..100 {
            pane.push_notification(Alert::Progress(
                wakterm_term::terminal::Progress::Percentage(percent),
            ));
        }
        assert_eq!(
            pane.notifications,
            vec![Alert::Progress(
                wakterm_term::terminal::Progress::Percentage(99)
            )]
        );

        for _ in 0..(MAX_PENDING_PANE_ALERTS * 2) {
            pane.push_notification(Alert::Bell);
        }
        assert_eq!(pane.notifications.len(), MAX_PENDING_PANE_ALERTS);
    }

    #[test]
    fn ctrl_c_reaches_the_pty_while_render_output_is_stalled() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let (pane, key_down_count) =
            TestPane::new_for_input_latency(alloc_pane_id(), tab_size, "input-latency");
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut harness = HandlerHarness::new_unregistered();
        harness.handler.schedule_pane_push(pane_id);
        while harness.render_batches.is_empty() {
            executor.tick().unwrap();
        }

        // Keep the first render batch unacknowledged, as if the client socket
        // were stalled, and saturate the pane with redundant output notices.
        let per_pane = harness.handler.per_pane(pane_id);
        for _ in 0..100_000 {
            harness
                .handler
                .render_scheduler
                .schedule(pane_id, Arc::clone(&per_pane), None);
        }

        let started = Instant::now();
        harness.handler.process_one(DecodedPdu {
            pdu: Pdu::SendKeyDown(SendKeyDown {
                pane_id,
                event: termwiz::input::KeyEvent {
                    key: KeyCode::Char('c'),
                    modifiers: KeyModifiers::CTRL,
                },
                input_serial: InputSerial::now(),
            }),
            serial: 77,
        });
        while key_down_count.load(Ordering::SeqCst) == 0 {
            executor.tick().unwrap();
        }

        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "Ctrl+C took {:?} to reach the pane",
            started.elapsed()
        );
        let response = harness.responses.try_recv().unwrap();
        assert_eq!(response.serial, 77);
        assert!(matches!(response.pdu, Pdu::UnitResponse(_)));

        let state = harness.handler.render_scheduler.state.lock().unwrap();
        assert!(state.active);
        assert_eq!(state.dirty.len(), 1);
        assert_eq!(harness.render_batches.len(), 1);
    }

    #[test]
    fn codex_resume_selector_enter_is_not_prompt_submission() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane =
            TestPane::new_with_process(alloc_pane_id(), tab_size, "codex", "/usr/local/bin/codex");
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("resume-selector"))
            .unwrap();

        let mut harness = HandlerHarness::new_unregistered();
        assert!(matches!(
            harness.request(
                &executor,
                Pdu::SendKeyDown(SendKeyDown {
                    pane_id,
                    event: termwiz::input::KeyEvent {
                        key: KeyCode::Enter,
                        modifiers: KeyModifiers::NONE,
                    },
                    input_serial: InputSerial::now(),
                })
            ),
            Pdu::UnitResponse(_)
        ));

        let runtime = mux
            .list_agents()
            .into_iter()
            .find(|agent| agent.pane_id == pane_id)
            .expect("agent runtime")
            .runtime;
        assert_eq!(runtime.last_input_at, None);
    }

    #[test]
    fn set_client_active_tab_updates_only_requesting_view() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let layout = build_test_layout(&mux);
        let (_client_a, view_a, mut handler_a) = register_test_client(&mux, "view-a");
        let (_client_b, view_b, _handler_b) = register_test_client(&mux, "view-b");

        mux.set_active_tab_for_client_view(view_a.as_ref(), layout.window_id, layout.left_tab_id)
            .unwrap();
        mux.set_active_tab_for_client_view(view_b.as_ref(), layout.window_id, layout.left_tab_id)
            .unwrap();

        assert!(matches!(
            handler_a.request(
                &executor,
                Pdu::SetClientActiveTab(SetClientActiveTab {
                    window_id: layout.window_id,
                    tab_id: layout.right_tab_id,
                })
            ),
            Pdu::UnitResponse(_)
        ));

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_a.as_ref(), layout.window_id)
                .map(|tab| tab.tab_id()),
            Some(layout.right_tab_id)
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_b.as_ref(), layout.window_id)
                .map(|tab| tab.tab_id()),
            Some(layout.left_tab_id)
        );
    }

    #[test]
    fn set_focused_pane_updates_only_requesting_view() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let layout = build_test_layout(&mux);
        let (_client_a, view_a, mut handler_a) = register_test_client(&mux, "view-a");
        let (_client_b, view_b, _handler_b) = register_test_client(&mux, "view-b");

        mux.set_active_tab_for_client_view(view_a.as_ref(), layout.window_id, layout.split_tab_id)
            .unwrap();
        mux.set_active_tab_for_client_view(view_b.as_ref(), layout.window_id, layout.split_tab_id)
            .unwrap();
        mux.set_active_pane_for_client_view(
            view_a.as_ref(),
            layout.window_id,
            layout.split_tab_id,
            layout.split_left_pane_id,
        )
        .unwrap();
        mux.set_active_pane_for_client_view(
            view_b.as_ref(),
            layout.window_id,
            layout.split_tab_id,
            layout.split_left_pane_id,
        )
        .unwrap();

        assert!(matches!(
            handler_a.request(
                &executor,
                Pdu::SetFocusedPane(SetFocusedPane {
                    pane_id: layout.split_right_pane_id,
                })
            ),
            Pdu::UnitResponse(_)
        ));

        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(
                view_a.as_ref(),
                layout.window_id,
                layout.split_tab_id,
            ),
            Some(layout.split_right_pane_id)
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(
                view_b.as_ref(),
                layout.window_id,
                layout.split_tab_id,
            ),
            Some(layout.split_left_pane_id)
        );

        assert!(matches!(
            handler_a.request(&executor, Pdu::GetClientList(GetClientList)),
            Pdu::GetClientListResponse(_)
        ));
    }

    #[test]
    fn set_focused_pane_does_not_synthesize_server_pane_focus() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (window_id, tab_id, left_pane_id, right_pane_id) = build_focus_regression_layout(&mux);
        let (_client, view_id, mut handler) = register_test_client(&mux, "focus-regression");

        mux.set_active_tab_for_client_view(view_id.as_ref(), window_id, tab_id)
            .unwrap();
        mux.set_active_pane_for_client_view(view_id.as_ref(), window_id, tab_id, left_pane_id)
            .unwrap();

        assert!(matches!(
            handler.request(
                &executor,
                Pdu::SetFocusedPane(SetFocusedPane {
                    pane_id: right_pane_id,
                })
            ),
            Pdu::UnitResponse(_)
        ));
        assert!(matches!(
            handler.request(&executor, Pdu::GetClientList(GetClientList)),
            Pdu::GetClientListResponse(_)
        ));
    }

    #[test]
    fn codex_memory_status_agrees_for_two_clients_and_server() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (_, _, mut handler_a) = register_test_client(&mux, "memory-a");
        let (_, _, mut handler_b) = register_test_client(&mux, "memory-b");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let sample_a = loop {
            let status = match handler_a.request(&executor, Pdu::GetPaneStatus(GetPaneStatus {})) {
                Pdu::GetPaneStatusResponse(status) => status,
                other => panic!("expected GetPaneStatusResponse, got {:?}", other),
            };
            if let Some(sample) = status.codex_process_memory {
                break sample;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "memory sampler did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let sample_b = match handler_b.request(&executor, Pdu::GetPaneStatus(GetPaneStatus {})) {
            Pdu::GetPaneStatusResponse(status) => status.codex_process_memory.unwrap(),
            other => panic!("expected GetPaneStatusResponse, got {:?}", other),
        };
        assert_eq!(sample_a, sample_b);
        assert_eq!(mux.codex_process_memory().unwrap(), sample_a);
        assert_eq!(sample_a.process_count, 0);
        assert!(sample_a.sampled_at_ms > 0);
    }

    #[test]
    fn list_panes_returns_requesting_clients_window_view_state() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let layout = build_test_layout(&mux);
        let (_client_a, view_a, mut handler_a) = register_test_client(&mux, "view-a");
        let (_client_b, view_b, mut handler_b) = register_test_client(&mux, "view-b");

        mux.set_active_tab_for_client_view(view_a.as_ref(), layout.window_id, layout.right_tab_id)
            .unwrap();
        mux.set_active_tab_for_client_view(view_b.as_ref(), layout.window_id, layout.split_tab_id)
            .unwrap();
        mux.set_active_pane_for_client_view(
            view_b.as_ref(),
            layout.window_id,
            layout.split_tab_id,
            layout.split_right_pane_id,
        )
        .unwrap();

        let response_a = match handler_a.request(&executor, Pdu::ListPanes(ListPanes {})) {
            Pdu::ListPanesResponse(response) => response,
            other => panic!("expected ListPanesResponse, got {:?}", other),
        };
        let response_b = match handler_b.request(&executor, Pdu::ListPanes(ListPanes {})) {
            Pdu::ListPanesResponse(response) => response,
            other => panic!("expected ListPanesResponse, got {:?}", other),
        };

        assert!(response_a.agents.is_empty());
        assert!(response_a.tab_rss_bytes.is_empty());
        let status = match handler_a.request(&executor, Pdu::GetPaneStatus(GetPaneStatus {})) {
            Pdu::GetPaneStatusResponse(response) => response,
            other => panic!("expected GetPaneStatusResponse, got {:?}", other),
        };
        assert!(status.sampled_at_ms > 0);

        let state_a = response_a
            .client_window_view_state
            .get(&layout.window_id)
            .expect("client A to have view state");
        assert_eq!(state_a.active_tab_id, Some(layout.right_tab_id));
        assert_eq!(state_a.last_active_tab_id, Some(layout.left_tab_id));
        assert_eq!(
            state_a.tabs.get(&layout.left_tab_id),
            Some(&ClientTabViewState {
                active_pane_id: Some(layout.left_pane_id),
            })
        );
        assert_eq!(
            state_a.tabs.get(&layout.right_tab_id),
            Some(&ClientTabViewState {
                active_pane_id: Some(layout.right_pane_id),
            })
        );
        assert_eq!(
            state_a.tabs.get(&layout.split_tab_id),
            Some(&ClientTabViewState {
                active_pane_id: Some(layout.split_right_pane_id),
            })
        );

        let state_b = response_b
            .client_window_view_state
            .get(&layout.window_id)
            .expect("client B to have view state");
        assert_eq!(state_b.active_tab_id, Some(layout.split_tab_id));
        assert_eq!(state_b.last_active_tab_id, Some(layout.left_tab_id));
        assert_eq!(
            state_b.tabs.get(&layout.left_tab_id),
            Some(&ClientTabViewState {
                active_pane_id: Some(layout.left_pane_id),
            })
        );
        assert_eq!(
            state_b.tabs.get(&layout.right_tab_id),
            Some(&ClientTabViewState {
                active_pane_id: Some(layout.right_pane_id),
            })
        );
        assert_eq!(
            state_b.tabs.get(&layout.split_tab_id),
            Some(&ClientTabViewState {
                active_pane_id: Some(layout.split_right_pane_id),
            })
        );
    }

    #[test]
    #[ignore]
    fn bench_agent_infra_list_panes_cached_snapshot() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let _layout = build_test_layout(&mux);
        let (_client, _view, mut handler) = register_test_client(&mux, "bench-list");
        let started = std::time::Instant::now();
        for _ in 0..20_000 {
            std::hint::black_box(handler.request(&executor, Pdu::ListPanes(ListPanes {})));
        }
        eprintln!("BENCH_LIST_NS={}", started.elapsed().as_nanos());
    }

    #[test]
    fn list_panes_decorates_titles_for_tabs_waiting_on_user() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let temp = tempfile::tempdir().unwrap();
        let cwd = "/tmp/title-badge";
        let project_dir = temp.path().join(cwd.replace('/', "-"));
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("session.jsonl"),
            concat!(
                "{\"type\":\"user\",\"timestamp\":\"2026-03-17T12:00:00Z\"}\n",
                "{\"type\":\"assistant\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n"
            ),
        )
        .unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CLAUDE_DIR", temp.path());
        }

        let tab_size = TerminalSize {
            cols: 120,
            rows: 40,
            pixel_width: 960,
            pixel_height: 720,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new_with_process(alloc_pane_id(), tab_size, "scrape-pane", "claude");
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        tab.set_title("scrape");
        let mut metadata = sample_agent_metadata("scrape");
        metadata.launch_cmd = "claude".to_string();
        metadata.declared_cwd = cwd.to_string();
        mux.set_agent_metadata(pane_id, metadata).unwrap();

        let refresh_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while mux
            .agent_service()
            .list_agents_cached()
            .into_iter()
            .find(|agent| agent.pane_id == pane_id)
            .and_then(|agent| agent.runtime.last_harness_refresh_at)
            .is_none()
        {
            executor.tick().unwrap();
            assert!(
                std::time::Instant::now() < refresh_deadline,
                "timed out waiting for async agent observer refresh"
            );
            std::thread::yield_now();
        }

        let (_client, _view, mut handler) = register_test_client(&mux, "view-a");
        let response = match handler.request(&executor, Pdu::ListPanes(ListPanes {})) {
            Pdu::ListPanesResponse(response) => response,
            other => panic!("expected ListPanesResponse, got {:?}", other),
        };

        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CLAUDE_DIR");
        }

        assert!(response.tab_titles.iter().any(|title| title == "scrape"));
        assert!(response
            .effective_tab_titles
            .iter()
            .any(|title| title == "scrape"));
        assert!(response
            .tab_badges
            .iter()
            .any(|badge| badge.waiting_on_user && badge.needs_attention));
        let status = match handler.request(&executor, Pdu::GetPaneStatus(GetPaneStatus {})) {
            Pdu::GetPaneStatusResponse(response) => response,
            other => panic!("expected GetPaneStatusResponse, got {:?}", other),
        };
        assert!(status
            .agents
            .iter()
            .any(|agent| agent.pane_id == pane_id && agent.needs_attention));

        assert!(matches!(
            handler.request(
                &executor,
                Pdu::AcknowledgeAgentAttention(AcknowledgeAgentAttention { pane_id })
            ),
            Pdu::UnitResponse(_)
        ));
        let response = match handler.request(&executor, Pdu::ListPanes(ListPanes {})) {
            Pdu::ListPanesResponse(response) => response,
            other => panic!("expected ListPanesResponse, got {:?}", other),
        };
        assert!(response
            .tab_badges
            .iter()
            .all(|badge| !badge.needs_attention));
        let status = match handler.request(&executor, Pdu::GetPaneStatus(GetPaneStatus {})) {
            Pdu::GetPaneStatusResponse(response) => response,
            other => panic!("expected GetPaneStatusResponse, got {:?}", other),
        };
        assert!(status.agents.iter().all(|agent| !agent.needs_attention));
    }

    #[test]
    fn list_panes_does_not_detect_agents_synchronously() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let tab_size = TerminalSize {
            cols: 120,
            rows: 40,
            pixel_width: 960,
            pixel_height: 720,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane =
            TestPane::new_for_listing_regression(alloc_pane_id(), tab_size, "wakterm", "codex");
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let (_client, _view, mut handler) = register_test_client(&mux, "view-a");
        let response = match handler.request(&executor, Pdu::ListPanes(ListPanes {})) {
            Pdu::ListPanesResponse(response) => response,
            other => panic!("expected ListPanesResponse, got {:?}", other),
        };

        assert_eq!(response.tabs.len(), 1);
        match &response.tabs[0] {
            mux::tab::PaneNode::Leaf(entry) => assert_eq!(entry.pane_id, pane_id),
            other => panic!("expected leaf pane node, got {:?}", other),
        }
        assert!(response
            .tab_badges
            .iter()
            .all(|badge| !badge.waiting_on_user));
    }

    #[test]
    fn set_client_active_tab_rejects_invalid_targets_cleanly() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let layout = build_test_layout(&mux);
        let (_client_a, view_a, mut handler_a) = register_test_client(&mux, "view-a");
        mux.set_active_tab_for_client_view(view_a.as_ref(), layout.window_id, layout.left_tab_id)
            .unwrap();

        let invalid_window = handler_a.request(
            &executor,
            Pdu::SetClientActiveTab(SetClientActiveTab {
                window_id: layout.window_id + 999,
                tab_id: layout.left_tab_id,
            }),
        );
        let invalid_tab = handler_a.request(
            &executor,
            Pdu::SetClientActiveTab(SetClientActiveTab {
                window_id: layout.window_id,
                tab_id: layout.right_tab_id + 999,
            }),
        );

        match invalid_window {
            Pdu::ErrorResponse(ErrorResponse { reason }) => {
                assert!(reason.contains("window"), "{}", reason);
            }
            other => panic!("expected ErrorResponse, got {:?}", other),
        }
        match invalid_tab {
            Pdu::ErrorResponse(ErrorResponse { reason }) => {
                assert!(reason.contains("tab"), "{}", reason);
            }
            other => panic!("expected ErrorResponse, got {:?}", other),
        }

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_a.as_ref(), layout.window_id)
                .map(|tab| tab.tab_id()),
            Some(layout.left_tab_id)
        );
    }

    #[test]
    fn get_client_list_reports_bootstrapped_workspace_and_focus() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let layout = build_test_layout(&mux);
        let (client_id, _view_id, mut handler) = register_test_client(&mux, "client-list");

        let response = match handler.request(&executor, Pdu::GetClientList(GetClientList)) {
            Pdu::GetClientListResponse(response) => response,
            other => panic!("expected GetClientListResponse, got {:?}", other),
        };

        let client = response
            .clients
            .into_iter()
            .find(|info| info.client_id.as_ref() == client_id.as_ref())
            .expect("client to be listed");

        assert_eq!(client.active_workspace.as_deref(), Some("default"));
        assert_eq!(client.focused_pane_id, Some(layout.left_pane_id));
    }

    #[test]
    fn set_list_and_clear_agent_metadata_round_trip() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let layout = build_test_layout(&mux);
        let (_client_id, _view_id, mut handler) = register_test_client(&mux, "agents");

        assert!(matches!(
            handler.request(
                &executor,
                Pdu::SetAgentMetadata(SetAgentMetadata {
                    pane_id: layout.left_pane_id,
                    metadata: sample_agent_metadata("alpha"),
                }),
            ),
            Pdu::UnitResponse(_)
        ));

        let listed = match handler.request(&executor, Pdu::ListAgents(ListAgents {})) {
            Pdu::ListAgentsResponse(response) => response,
            other => panic!("expected ListAgentsResponse, got {:?}", other),
        };
        assert_eq!(listed.agents.len(), 1);
        assert_eq!(listed.agents[0].metadata.name, "alpha");
        assert_eq!(listed.agents[0].pane_id, layout.left_pane_id);
        assert_eq!(listed.agents[0].tab_id, layout.left_tab_id);
        assert_eq!(listed.agents[0].window_id, layout.window_id);

        let capabilities = match handler.request(
            &executor,
            Pdu::GetAgentApiCapabilities(GetAgentApiCapabilities {}),
        ) {
            Pdu::GetAgentApiCapabilitiesResponse(response) => response.capabilities,
            other => panic!("expected GetAgentApiCapabilitiesResponse, got {:?}", other),
        };
        assert_eq!(capabilities.schema, mux::agent_admission::AGENT_API_SCHEMA);
        assert!(capabilities
            .capabilities
            .contains(&"prompt_admission.v1".to_string()));

        let catalog =
            match handler.request(&executor, Pdu::ListAgentApiCatalog(ListAgentApiCatalog {})) {
                Pdu::ListAgentApiCatalogResponse(response) => response.catalog,
                other => panic!("expected ListAgentApiCatalogResponse, got {:?}", other),
            };
        assert_eq!(catalog.schema, mux::agent_admission::AGENT_API_SCHEMA);
        assert_eq!(catalog.agents.len(), 1);
        assert_eq!(catalog.agents[0].agent_id, "agent-alpha");
        assert_eq!(catalog.agents[0].pane_id, layout.left_pane_id as u64);
        assert_eq!(catalog.agents[0].incarnation_id, None);

        let events = match handler.request(
            &executor,
            Pdu::ReadAgentEvents(ReadAgentEvents {
                after_sequence: catalog.as_of_event_sequence,
                limit: 100,
                wait_ms: 0,
            }),
        ) {
            Pdu::ReadAgentEventsResponse(response) => response.page,
            other => panic!("expected ReadAgentEventsResponse, got {:?}", other),
        };
        assert_eq!(events.schema, mux::agent_event::AGENT_EVENT_SCHEMA);
        assert_eq!(events.status, mux::agent_event::AgentEventStatus::Ok);

        let output = match handler.request(
            &executor,
            Pdu::ReadAgentOutput(ReadAgentOutput {
                agent_id: "agent-alpha".to_string(),
                cursor: None,
                limit: 100,
            }),
        ) {
            Pdu::ReadAgentOutputResponse(response) => response.page,
            other => panic!("expected ReadAgentOutputResponse, got {:?}", other),
        };
        assert_eq!(
            output.status,
            mux::agent_service::AgentOutputStatus::ObserverUnavailable
        );
        assert_eq!(output.agent_id, "agent-alpha");

        let panes = match handler.request(&executor, Pdu::ListPanes(ListPanes {})) {
            Pdu::ListPanesResponse(response) => response,
            other => panic!("expected ListPanesResponse, got {:?}", other),
        };
        let mut found = None;
        for tab in panes.tabs {
            let mut cursor = tab.into_tree().cursor();
            loop {
                if let Some(entry) = cursor.leaf_mut() {
                    if entry.pane_id == layout.left_pane_id {
                        found = entry.agent_metadata.clone();
                        break;
                    }
                }
                match cursor.preorder_next() {
                    Ok(next) => cursor = next,
                    Err(_) => break,
                }
            }
        }
        assert_eq!(
            found.as_ref().map(|metadata| metadata.name.as_str()),
            Some("alpha")
        );

        assert!(matches!(
            handler.request(
                &executor,
                Pdu::ClearAgentMetadata(ClearAgentMetadata {
                    pane_id: layout.left_pane_id,
                }),
            ),
            Pdu::UnitResponse(_)
        ));

        let listed = match handler.request(&executor, Pdu::ListAgents(ListAgents {})) {
            Pdu::ListAgentsResponse(response) => response,
            other => panic!("expected ListAgentsResponse, got {:?}", other),
        };
        assert!(listed.agents.is_empty());
    }

    #[test]
    fn agent_admission_from_connection_thread_returns_durable_receipt() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let request = mux::agent_admission::AgentPromptAdmissionRequest {
            request_id: "connection-thread-admission".to_string(),
            agent_id: "agent-alpha".to_string(),
            incarnation_id: "incarnation-alpha".to_string(),
            prompt: "keep this prompt at most once".to_string(),
            paste: true,
            return_final: false,
            timeout_ms: 0,
            mode: mux::agent_admission::AgentPromptMode::Idle,
        };
        let store = mux.agent_service().admission_store();
        assert!(matches!(
            store.claim(&request).unwrap(),
            mux::agent_admission::OneWayAdmissionClaim::New
        ));

        let HandlerHarness {
            mut handler,
            responses,
            render_batches: _,
        } = HandlerHarness::new_unregistered();
        let request_for_handler = request.clone();
        std::thread::spawn(move || {
            handler.process_one(DecodedPdu {
                pdu: Pdu::AdmitAgentPrompt(AdmitAgentPrompt {
                    request: request_for_handler,
                }),
                serial: 1,
            });
        })
        .join()
        .unwrap();

        let response = loop {
            if let Ok(decoded) = responses.try_recv() {
                break decoded.pdu;
            }
            executor.tick().unwrap();
        };
        let receipt = match response {
            Pdu::AdmitAgentPromptResponse(response) => response.receipt,
            other => panic!("expected AdmitAgentPromptResponse, got {:?}", other),
        };
        assert_eq!(receipt.request_id, request.request_id);
        assert_eq!(
            receipt.status,
            mux::agent_admission::AgentAdmissionStatus::Indeterminate
        );
        assert!(!receipt.definitive);

        match store.claim(&request).unwrap() {
            mux::agent_admission::OneWayAdmissionClaim::Existing(stored) => {
                assert_eq!(stored, receipt);
            }
            _ => panic!("expected the durable admission receipt to remain at most once"),
        }
    }

    #[test]
    fn set_agent_metadata_rejects_invalid_pane() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = SimpleExecutor::new();
        let mux = test_mux();
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_client_id, _view_id, mut handler) = register_test_client(&mux, "agents");

        match handler.request(
            &executor,
            Pdu::SetAgentMetadata(SetAgentMetadata {
                pane_id: 999_999,
                metadata: sample_agent_metadata("alpha"),
            }),
        ) {
            Pdu::ErrorResponse(ErrorResponse { reason }) => {
                assert!(reason.contains("pane"), "{}", reason);
            }
            other => panic!("expected ErrorResponse, got {:?}", other),
        }
    }
}
