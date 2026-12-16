use crate::client::Client;
use crate::pane::ClientPane;
use anyhow::{anyhow, bail, ensure};
use async_trait::async_trait;
use codec::{
    ListPanesResponse, ResizeTab, SetParkedTabs, SetTabOrder, SetWindowSize, SpawnV2, SplitPane,
};
use config::keyassignment::SpawnTabDomain;
use config::{configuration, SshDomain, TlsDomainClient, UnixDomain};
use mux::agent::{AgentMetadata, AgentTabBadgeState};
use mux::client::ClientId;
use mux::connui::{ConnectionUI, ConnectionUIParams};
use mux::domain::{alloc_domain_id, Domain, DomainId, DomainState, SplitSource};
use mux::pane::{Pane, PaneId};
use mux::tab::{SplitRequest, Tab, TabId};
use mux::window::WindowId;
use mux::{Mux, MuxNotification};
use portable_pty::CommandBuilder;
use promise::spawn::spawn_into_new_thread;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use wakterm_term::TerminalSize;

pub struct ClientInner {
    pub client: Client,
    pub local_domain_id: DomainId,
    pub local_echo_threshold_ms: Option<u64>,
    pub overlay_lag_indicator: bool,
    remote_to_local_window: Mutex<HashMap<WindowId, WindowId>>,
    remote_to_local_tab: Mutex<HashMap<TabId, TabId>>,
    remote_tab_to_window: Mutex<HashMap<TabId, WindowId>>,
    remote_to_local_pane: Mutex<HashMap<PaneId, PaneId>>,
    tab_order_outbox: Mutex<TabOrderOutbox>,
    resize_tab_outbox: Mutex<ResizeTabOutbox>,
    window_size_outbox: Mutex<WindowSizeOutbox>,
    parked_tabs_outbox: Mutex<ParkedTabsOutbox>,
    active_tab_outbox: Mutex<ActiveTabOutbox>,
    pub focused_remote_pane_id: Mutex<Option<PaneId>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveTabIntent {
    generation: u64,
    tab_id: TabId,
    pane_id: PaneId,
    acknowledged: bool,
    /// The number of pane list snapshots requested when the server
    /// acknowledged the intent; any requested later reflect it.
    acknowledged_after_snapshot: u64,
}

#[derive(Default)]
struct ActiveTabSendState {
    in_flight: bool,
    pending: Option<ActiveTabIntent>,
    desired: Option<ActiveTabIntent>,
}

#[derive(Default)]
struct ActiveTabOutbox {
    generation: u64,
    /// Pane list snapshots requested from the server so far.
    snapshots: u64,
    windows: HashMap<WindowId, ActiveTabSendState>,
}

impl ActiveTabOutbox {
    // ListPanes snapshots can race with active-tab RPCs. Keep the newest local
    // intent until the server acknowledges it and a snapshot requested after
    // the acknowledgement arrives, or an earlier one shows the same tab and
    // pane; a switch needs no snapshot of its own.
    fn queue(&mut self, window_id: WindowId, tab_id: TabId, pane_id: PaneId) -> bool {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let state = self.windows.entry(window_id).or_default();
        let intent = ActiveTabIntent {
            generation,
            tab_id,
            pane_id,
            acknowledged: false,
            acknowledged_after_snapshot: 0,
        };
        state.pending = Some(intent);
        state.desired = Some(intent);
        if state.in_flight {
            false
        } else {
            state.in_flight = true;
            true
        }
    }

    fn take_next_or_finish(&mut self, window_id: WindowId) -> Option<ActiveTabIntent> {
        let state = self.windows.get_mut(&window_id)?;
        if let Some(intent) = state.pending.take() {
            return Some(intent);
        }
        state.in_flight = false;
        if state.desired.is_none() {
            self.windows.remove(&window_id);
        }
        None
    }

    fn acknowledge(&mut self, window_id: WindowId, generation: u64) -> bool {
        let Some(state) = self.windows.get_mut(&window_id) else {
            return false;
        };
        let Some(desired) = state.desired.as_mut() else {
            return false;
        };
        if desired.generation != generation {
            return false;
        }
        desired.acknowledged = true;
        desired.acknowledged_after_snapshot = self.snapshots;
        true
    }

    /// Numbers a pane list snapshot as it is requested.
    fn snapshot_requested(&mut self) -> u64 {
        self.snapshots += 1;
        self.snapshots
    }

    /// The active tab and pane to apply from `snapshot`, the number of the
    /// pane list snapshot that observed them.
    fn reconcile(
        &mut self,
        window_id: WindowId,
        observed_tab_id: TabId,
        observed_pane_id: Option<PaneId>,
        snapshot: u64,
    ) -> (TabId, Option<PaneId>) {
        let Some(state) = self.windows.get_mut(&window_id) else {
            return (observed_tab_id, observed_pane_id);
        };
        let Some(desired) = state.desired else {
            return (observed_tab_id, observed_pane_id);
        };

        let current = snapshot > desired.acknowledged_after_snapshot;
        if desired.acknowledged
            && (current
                || (desired.tab_id == observed_tab_id && observed_pane_id == Some(desired.pane_id)))
        {
            state.desired = None;
            if !state.in_flight && state.pending.is_none() {
                self.windows.remove(&window_id);
            }
            (observed_tab_id, observed_pane_id)
        } else {
            (desired.tab_id, Some(desired.pane_id))
        }
    }

    fn abort(&mut self, window_id: WindowId) -> Option<ActiveTabIntent> {
        self.windows
            .remove(&window_id)
            .and_then(|state| state.desired)
    }
}

#[derive(Default)]
struct TabOrderSendState {
    in_flight: bool,
    pending: Option<Vec<TabId>>,
}

/// The newest size of each remote window not yet sent, one request in
/// flight per window. While a window is dragged only the latest size
/// matters, and a report that the window is in use is kept until sent.
#[derive(Default)]
struct WindowSizeOutbox {
    windows: HashMap<WindowId, WindowSizeSendState>,
}

#[derive(Default)]
struct WindowSizeSendState {
    in_flight: bool,
    /// The size to send, and whether to say the window is in use.
    pending: Option<(TerminalSize, bool)>,
    /// The last size sent or being sent.
    sent: Option<TerminalSize>,
}

impl WindowSizeOutbox {
    /// Records the newest size, returning whether a sender must start. A
    /// report of the size last sent that does not say the window is in use
    /// tells the server nothing new, and is dropped.
    fn queue(&mut self, window_id: WindowId, size: TerminalSize, in_use: bool) -> bool {
        let state = self.windows.entry(window_id).or_default();
        let in_use = in_use || state.pending.is_some_and(|(_, in_use)| in_use);
        if !in_use && state.pending.is_none() && state.sent == Some(size) {
            return false;
        }
        state.pending = Some((size, in_use));
        !std::mem::replace(&mut state.in_flight, true)
    }

    /// Keeps only the windows `keep` accepts.
    fn retain(&mut self, keep: impl Fn(WindowId) -> bool) {
        self.windows.retain(|window_id, _| keep(*window_id));
    }

    /// A size that did not reach the server is not one it has.
    fn send_failed(&mut self, window_id: WindowId, size: TerminalSize) {
        if let Some(state) = self.windows.get_mut(&window_id) {
            if state.sent == Some(size) {
                state.sent = None;
            }
        }
    }

    fn forget_sent(&mut self) {
        for state in self.windows.values_mut() {
            state.sent = None;
        }
    }

    fn take_next_or_finish(&mut self, window_id: WindowId) -> Option<(TerminalSize, bool)> {
        let state = self.windows.get_mut(&window_id)?;
        let next = state.pending.take();
        state.in_flight = next.is_some();
        if let Some((size, _)) = next {
            state.sent = Some(size);
        }
        next
    }
}

#[derive(Default)]
struct TabOrderOutbox {
    windows: HashMap<WindowId, TabOrderSendState>,
}

#[derive(Clone)]
struct ParkedTabsIntent {
    tab_ids: Vec<TabId>,
    parked_tab_ids: Vec<TabId>,
}

#[derive(Default)]
struct ParkedTabsSendState {
    in_flight: bool,
    pending: Option<ParkedTabsIntent>,
}

#[derive(Default)]
struct ParkedTabsOutbox {
    windows: HashMap<WindowId, ParkedTabsSendState>,
}

impl ParkedTabsOutbox {
    fn queue(&mut self, window_id: WindowId, intent: ParkedTabsIntent) -> bool {
        let state = self.windows.entry(window_id).or_default();
        state.pending = Some(intent);
        if state.in_flight {
            false
        } else {
            state.in_flight = true;
            true
        }
    }

    fn take_next_or_finish(&mut self, window_id: WindowId) -> Option<ParkedTabsIntent> {
        let state = self.windows.get_mut(&window_id)?;
        if let Some(intent) = state.pending.take() {
            return Some(intent);
        }
        self.windows.remove(&window_id);
        None
    }

    fn abort(&mut self, window_id: WindowId) {
        self.windows.remove(&window_id);
    }
}

#[derive(Default)]
struct ResizeTabSendState {
    in_flight: bool,
    pending: Option<Vec<(PaneId, TerminalSize)>>,
    /// The local mirror of the remote tab.
    local_tab_id: TabId,
}

/// The newest pane sizes of each remote tab not yet sent, one request in
/// flight per tab. Resizes arrive faster than the server applies them while
/// a window is dragged; only the latest sizes matter.
#[derive(Default)]
struct ResizeTabOutbox {
    tabs: HashMap<TabId, ResizeTabSendState>,
    /// Remote tabs resized again after a refusal, and not accepted since.
    retried: HashSet<TabId>,
}

impl ResizeTabOutbox {
    fn queue(
        &mut self,
        tab_id: TabId,
        local_tab_id: TabId,
        pane_sizes: Vec<(PaneId, TerminalSize)>,
    ) -> bool {
        let state = self.tabs.entry(tab_id).or_default();
        state.pending = Some(pane_sizes);
        state.local_tab_id = local_tab_id;
        if state.in_flight {
            false
        } else {
            state.in_flight = true;
            true
        }
    }

    fn take_next_or_finish(&mut self, tab_id: TabId) -> Option<Vec<(PaneId, TerminalSize)>> {
        let state = self.tabs.get_mut(&tab_id)?;
        if let Some(pane_sizes) = state.pending.take() {
            return Some(pane_sizes);
        }
        self.tabs.remove(&tab_id);
        None
    }

    fn abort(&mut self, tab_id: TabId) {
        self.tabs.remove(&tab_id);
    }
}

impl TabOrderOutbox {
    fn queue(&mut self, window_id: WindowId, tab_ids: Vec<TabId>) -> bool {
        let state = self.windows.entry(window_id).or_default();
        state.pending = Some(tab_ids);
        if state.in_flight {
            false
        } else {
            state.in_flight = true;
            true
        }
    }

    fn take_next_or_finish(&mut self, window_id: WindowId) -> Option<Vec<TabId>> {
        let state = self.windows.get_mut(&window_id)?;
        if let Some(tab_ids) = state.pending.take() {
            return Some(tab_ids);
        }
        self.windows.remove(&window_id);
        None
    }

    fn abort(&mut self, window_id: WindowId) {
        self.windows.remove(&window_id);
    }
}

impl ClientInner {
    fn remote_to_local_window(&self, remote_window_id: WindowId) -> Option<WindowId> {
        let map = self.remote_to_local_window.lock().unwrap();
        map.get(&remote_window_id).cloned()
    }

    pub(crate) fn expire_stale_mappings(&self) {
        let mux = Mux::get();

        self.remote_to_local_pane
            .lock()
            .unwrap()
            .retain(|_remote_pane_id, local_pane_id| mux.get_pane(*local_pane_id).is_some());

        self.remote_to_local_tab
            .lock()
            .unwrap()
            .retain(
                |remote_tab_id, local_tab_id| match mux.get_tab(*local_tab_id) {
                    Some(tab) => {
                        for pos in tab.iter_panes_ignoring_zoom() {
                            if pos.pane.domain_id() == self.local_domain_id {
                                return true;
                            }
                        }
                        log::trace!(
                            "expire_stale_mappings: domain: {}. will remove \
                            {remote_tab_id} -> {local_tab_id} tab mapping \
                            because tab contains no panes from this domain",
                            self.local_domain_id,
                        );
                        false
                    }
                    None => false,
                },
            );

        let known_remote_tabs = self
            .remote_to_local_tab
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect::<HashSet<_>>();
        self.remote_tab_to_window
            .lock()
            .unwrap()
            .retain(|remote_tab_id, _| known_remote_tabs.contains(remote_tab_id));

        self.remote_to_local_window
            .lock()
            .unwrap()
            .retain(
                |_remote_window_id, local_window_id| match mux.get_window(*local_window_id) {
                    Some(w) => {
                        for tab in w.iter() {
                            for pos in tab.iter_panes_ignoring_zoom() {
                                if pos.pane.domain_id() == self.local_domain_id {
                                    return true;
                                }
                            }
                        }
                        false
                    }
                    None => false,
                },
            );
    }

    fn record_remote_to_local_window_mapping(
        &self,
        remote_window_id: WindowId,
        local_window_id: WindowId,
    ) {
        let mut map = self.remote_to_local_window.lock().unwrap();
        map.insert(remote_window_id, local_window_id);
        log::trace!(
            "record_remote_to_local_window_mapping: {} -> {}",
            remote_window_id,
            local_window_id
        );
    }

    fn local_to_remote_tab(&self, local_tab_id: TabId) -> Option<TabId> {
        let map = self.remote_to_local_tab.lock().unwrap();
        for (remote, local) in map.iter() {
            if *local == local_tab_id {
                return Some(*remote);
            }
        }
        None
    }

    fn local_to_remote_window(&self, local_window_id: WindowId) -> Option<WindowId> {
        let map = self.remote_to_local_window.lock().unwrap();
        for (remote, local) in map.iter() {
            if *local == local_window_id {
                return Some(*remote);
            }
        }
        None
    }

    pub fn remote_to_local_pane_id(&self, remote_pane_id: PaneId) -> Option<TabId> {
        let mut pane_map = self.remote_to_local_pane.lock().unwrap();

        if let Some(id) = pane_map.get(&remote_pane_id) {
            return Some(*id);
        }

        let mux = Mux::get();

        for pane in mux.iter_panes() {
            if pane.domain_id() != self.local_domain_id {
                continue;
            }
            if let Some(pane) = pane.downcast_ref::<ClientPane>() {
                if pane.remote_pane_id() == remote_pane_id {
                    let local_pane_id = pane.pane_id();
                    pane_map.insert(remote_pane_id, local_pane_id);
                    return Some(local_pane_id);
                }
            }
        }
        None
    }
    pub fn remove_old_pane_mapping(&self, remote_pane_id: PaneId) {
        let mut pane_map = self.remote_to_local_pane.lock().unwrap();
        pane_map.remove(&remote_pane_id);
    }

    pub fn remove_old_tab_mapping(&self, remote_tab_id: TabId) {
        let mut tab_map = self.remote_to_local_tab.lock().unwrap();
        let old = tab_map.remove(&remote_tab_id);
        self.remote_tab_to_window
            .lock()
            .unwrap()
            .remove(&remote_tab_id);
        log::trace!("remove_old_tab_mapping: {remote_tab_id} -> {old:?}");
    }

    fn record_remote_to_local_tab_mapping(&self, remote_tab_id: TabId, local_tab_id: TabId) {
        let mut map = self.remote_to_local_tab.lock().unwrap();
        let prior = map.insert(remote_tab_id, local_tab_id);
        log::trace!(
            "record_remote_to_local_tab_mapping: {} -> {} \
             (prior={prior:?}, domain={})",
            remote_tab_id,
            local_tab_id,
            self.local_domain_id,
        );
    }

    fn record_remote_tab_window(&self, remote_tab_id: TabId, remote_window_id: WindowId) {
        self.remote_tab_to_window
            .lock()
            .unwrap()
            .insert(remote_tab_id, remote_window_id);
    }

    pub fn remote_to_local_tab_id(&self, remote_tab_id: TabId) -> Option<TabId> {
        let map = self.remote_to_local_tab.lock().unwrap();
        map.get(&remote_tab_id).copied()
    }

    fn translate_local_tab_order(
        &self,
        local_window_id: WindowId,
        local_tab_ids: &[TabId],
    ) -> anyhow::Result<Option<SetTabOrder>> {
        let Some(remote_window_id) = self.local_to_remote_window(local_window_id) else {
            return Ok(None);
        };
        let tab_map = self.remote_to_local_tab.lock().unwrap();
        let tab_windows = self.remote_tab_to_window.lock().unwrap();
        let local_to_remote = tab_map
            .iter()
            .map(|(remote, local)| (*local, *remote))
            .collect::<HashMap<_, _>>();
        let expected = tab_windows
            .iter()
            .filter_map(|(tab_id, window_id)| (*window_id == remote_window_id).then_some(*tab_id))
            .collect::<HashSet<_>>();
        if expected.is_empty() {
            bail!(
                "remote window {} has no known tabs while translating local window {}",
                remote_window_id,
                local_window_id
            );
        }

        let mut tab_ids = Vec::with_capacity(expected.len());
        for local_tab_id in local_tab_ids {
            let Some(remote_tab_id) = local_to_remote.get(local_tab_id).copied() else {
                continue;
            };
            match tab_windows.get(&remote_tab_id) {
                Some(window_id) if *window_id == remote_window_id => tab_ids.push(remote_tab_id),
                Some(_) => {}
                None => bail!(
                    "remote tab {} has no known window while translating local window {}",
                    remote_tab_id,
                    local_window_id
                ),
            }
        }
        let actual = tab_ids.iter().copied().collect::<HashSet<_>>();
        ensure!(
            tab_ids.len() == expected.len() && actual == expected,
            "translated order for remote window {} does not contain its exact tab set",
            remote_window_id
        );

        Ok(Some(SetTabOrder {
            window_id: remote_window_id,
            tab_ids,
        }))
    }

    fn queue_tab_order(self: &Arc<Self>, request: SetTabOrder) {
        let remote_window_id = request.window_id;
        let should_start = self
            .tab_order_outbox
            .lock()
            .unwrap()
            .queue(remote_window_id, request.tab_ids);
        if !should_start {
            return;
        }

        let inner = Arc::clone(self);
        promise::spawn::spawn(async move {
            inner.flush_tab_order(remote_window_id).await;
        })
        .detach();
    }

    fn translate_local_parked_tabs(
        &self,
        local_window_id: WindowId,
        local_tab_ids: &[TabId],
        local_parked_tab_ids: &[TabId],
    ) -> anyhow::Result<Option<SetParkedTabs>> {
        let Some(remote_window_id) = self.local_to_remote_window(local_window_id) else {
            return Ok(None);
        };
        let tab_map = self.remote_to_local_tab.lock().unwrap();
        let tab_windows = self.remote_tab_to_window.lock().unwrap();
        let local_to_remote = tab_map
            .iter()
            .map(|(remote, local)| (*local, *remote))
            .collect::<HashMap<_, _>>();
        let expected = tab_windows
            .iter()
            .filter_map(|(tab_id, window_id)| (*window_id == remote_window_id).then_some(*tab_id))
            .collect::<HashSet<_>>();
        if expected.is_empty() {
            bail!(
                "remote window {} has no known tabs while translating parked state",
                remote_window_id
            );
        }

        let tab_ids = local_tab_ids
            .iter()
            .filter_map(|local_tab_id| local_to_remote.get(local_tab_id).copied())
            .filter(|remote_tab_id| tab_windows.get(remote_tab_id) == Some(&remote_window_id))
            .collect::<Vec<_>>();
        let actual = tab_ids.iter().copied().collect::<HashSet<_>>();
        ensure!(
            tab_ids.len() == expected.len() && actual == expected,
            "translated parked state for remote window {} does not contain its exact tab set",
            remote_window_id
        );

        let parked_tab_ids = local_parked_tab_ids
            .iter()
            .filter_map(|local_tab_id| local_to_remote.get(local_tab_id).copied())
            .filter(|remote_tab_id| expected.contains(remote_tab_id))
            .collect::<Vec<_>>();
        ensure!(
            parked_tab_ids.iter().copied().collect::<HashSet<_>>().len() == parked_tab_ids.len(),
            "translated parked state for remote window {} contains duplicates",
            remote_window_id
        );

        Ok(Some(SetParkedTabs {
            window_id: remote_window_id,
            tab_ids,
            parked_tab_ids,
        }))
    }

    fn queue_parked_tabs(self: &Arc<Self>, request: SetParkedTabs) {
        let remote_window_id = request.window_id;
        let intent = ParkedTabsIntent {
            tab_ids: request.tab_ids,
            parked_tab_ids: request.parked_tab_ids,
        };
        let should_start = self
            .parked_tabs_outbox
            .lock()
            .unwrap()
            .queue(remote_window_id, intent);
        if !should_start {
            return;
        }
        let inner = Arc::clone(self);
        promise::spawn::spawn(async move {
            inner.flush_parked_tabs(remote_window_id).await;
        })
        .detach();
    }

    async fn flush_parked_tabs(self: &Arc<Self>, remote_window_id: WindowId) {
        loop {
            let Some(intent) = self
                .parked_tabs_outbox
                .lock()
                .unwrap()
                .take_next_or_finish(remote_window_id)
            else {
                return;
            };
            let request = SetParkedTabs {
                window_id: remote_window_id,
                tab_ids: intent.tab_ids,
                parked_tab_ids: intent.parked_tab_ids,
            };
            if let Err(err) = self.client.set_parked_tabs(request).await {
                log::error!(
                    "failed to update parked tabs for remote window {}: {:#}",
                    remote_window_id,
                    err
                );
                self.parked_tabs_outbox
                    .lock()
                    .unwrap()
                    .abort(remote_window_id);
                let local_domain_id = self.local_domain_id;
                promise::spawn::spawn_into_main_thread(async move {
                    let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                    let domain = mux
                        .get_domain(local_domain_id)
                        .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                    let domain = domain.downcast_ref::<ClientDomain>().ok_or_else(|| {
                        anyhow!("domain {} is not a ClientDomain", local_domain_id)
                    })?;
                    domain
                        .resync_coalesced("the server refused the parked tabs")
                        .await
                })
                .detach();
                return;
            }
        }
    }

    async fn flush_tab_order(self: &Arc<Self>, remote_window_id: WindowId) {
        loop {
            let Some(tab_ids) = self
                .tab_order_outbox
                .lock()
                .unwrap()
                .take_next_or_finish(remote_window_id)
            else {
                return;
            };
            let request = SetTabOrder {
                window_id: remote_window_id,
                tab_ids,
            };
            if let Err(err) = self.client.set_tab_order(request).await {
                log::error!(
                    "failed to update tab order for remote window {}: {:#}",
                    remote_window_id,
                    err
                );
                self.tab_order_outbox
                    .lock()
                    .unwrap()
                    .abort(remote_window_id);
                let local_domain_id = self.local_domain_id;
                promise::spawn::spawn_into_main_thread(async move {
                    let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                    let domain = mux
                        .get_domain(local_domain_id)
                        .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                    let domain = domain.downcast_ref::<ClientDomain>().ok_or_else(|| {
                        anyhow!("domain {} is not a ClientDomain", local_domain_id)
                    })?;
                    domain
                        .resync_coalesced("the server refused the tab order")
                        .await
                })
                .detach();
                return;
            }
        }
    }

    /// Tells the server the outer size of the window showing a remote
    /// window, keeping only the newest size while one is in flight.
    /// Reports the known size of each local window that shows one of the
    /// server's windows, without saying it is in use. A size the server
    /// already has is not sent again.
    fn report_known_window_sizes(self: &Arc<Self>) {
        let mapped = self.remote_to_local_window.lock().unwrap().clone();
        self.window_size_outbox
            .lock()
            .unwrap()
            .retain(|window_id| mapped.contains_key(&window_id));
        let mux = Mux::get();
        for (remote_window_id, local_window_id) in mapped {
            let shown = mux
                .get_window(local_window_id)
                .and_then(|window| window.shown_size());
            if let Some((size, focused)) = shown {
                self.queue_window_size(remote_window_id, size, focused);
            }
        }
    }

    fn queue_window_size(self: &Arc<Self>, window_id: WindowId, size: TerminalSize, in_use: bool) {
        if !self
            .window_size_outbox
            .lock()
            .unwrap()
            .queue(window_id, size, in_use)
        {
            return;
        }
        let inner = Arc::clone(self);
        promise::spawn::spawn(async move {
            loop {
                let Some((size, in_use)) = inner
                    .window_size_outbox
                    .lock()
                    .unwrap()
                    .take_next_or_finish(window_id)
                else {
                    return;
                };
                if let Err(err) = inner
                    .client
                    .set_window_size(SetWindowSize {
                        window_id,
                        size,
                        in_use,
                    })
                    .await
                {
                    log::error!("failed to report the size of remote window {window_id}: {err:#}");
                    inner
                        .window_size_outbox
                        .lock()
                        .unwrap()
                        .send_failed(window_id, size);
                }
            }
        })
        .detach();
    }

    /// Sends a remote tab's pane sizes, keeping only the newest sizes while
    /// a resize of that tab is in flight.
    pub(crate) fn queue_resize_tab(
        self: &Arc<Self>,
        remote_tab_id: TabId,
        local_tab_id: TabId,
        pane_sizes: Vec<(PaneId, TerminalSize)>,
    ) {
        let should_start =
            self.resize_tab_outbox
                .lock()
                .unwrap()
                .queue(remote_tab_id, local_tab_id, pane_sizes);
        if !should_start {
            return;
        }
        let inner = Arc::clone(self);
        promise::spawn::spawn(async move {
            inner.flush_resize_tab(remote_tab_id).await;
        })
        .detach();
    }

    async fn flush_resize_tab(self: &Arc<Self>, remote_tab_id: TabId) {
        loop {
            let Some(pane_sizes) = self
                .resize_tab_outbox
                .lock()
                .unwrap()
                .take_next_or_finish(remote_tab_id)
            else {
                return;
            };
            let request = ResizeTab {
                tab_id: remote_tab_id,
                pane_sizes,
            };
            if let Err(err) = self.client.resize_tab(request).await {
                log::error!("failed to resize remote tab {remote_tab_id}: {err:#}");
                let local_tab_id = {
                    let mut outbox = self.resize_tab_outbox.lock().unwrap();
                    let local_tab_id = outbox.tabs.get(&remote_tab_id).map(|s| s.local_tab_id);
                    outbox.abort(remote_tab_id);
                    local_tab_id
                };
                match local_tab_id {
                    Some(local_tab_id) => self.resync_then_refit(remote_tab_id, local_tab_id),
                    None => self.request_resync("the server refused a tab resize"),
                }
                return;
            }
            self.resize_tab_outbox
                .lock()
                .unwrap()
                .retried
                .remove(&remote_tab_id);
        }
    }

    /// For a tab whose sizes the server refused, or whose panes had no
    /// remote mapping: reconciles from the server, then sizes the tab once
    /// more as this client wanted it, on the fresh layout. Otherwise the tab
    /// keeps the server's old size until the window changes size again.
    /// One retry until the server accepts the tab's sizes again, so a tab
    /// it keeps refusing is left as it is rather than retried forever.
    pub(crate) fn resync_then_refit(self: &Arc<Self>, remote_tab_id: TabId, local_tab_id: TabId) {
        let retry = self
            .resize_tab_outbox
            .lock()
            .unwrap()
            .retried
            .insert(remote_tab_id);
        let local_domain_id = self.local_domain_id;
        promise::spawn::spawn_into_main_thread(async move {
            let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
            // The refused request changed nothing, so the mirror still has
            // the newest size this client asked for, until the resync.
            let wanted = mux.get_tab(local_tab_id).map(|tab| tab.get_size());
            let domain = mux
                .get_domain(local_domain_id)
                .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
            let domain = domain
                .downcast_ref::<ClientDomain>()
                .ok_or_else(|| anyhow!("domain {} is not a ClientDomain", local_domain_id))?;
            domain.resync().await?;
            if !retry {
                log::warn!(
                    "remote tab {remote_tab_id} was refused again after a resync; \
                     leaving it at the server's size"
                );
                return Ok(());
            }
            if let (Some(tab), Some(wanted)) = (mux.get_tab(local_tab_id), wanted) {
                if tab.get_size() != wanted {
                    tab.resize(wanted);
                }
            }
            anyhow::Ok(())
        })
        .detach();
    }

    /// Reconciles this domain's mirror from the server.
    pub(crate) fn request_resync(&self, reason: &'static str) {
        let local_domain_id = self.local_domain_id;
        promise::spawn::spawn_into_main_thread(async move {
            let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
            let domain = mux
                .get_domain(local_domain_id)
                .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
            let domain = domain
                .downcast_ref::<ClientDomain>()
                .ok_or_else(|| anyhow!("domain {} is not a ClientDomain", local_domain_id))?;
            domain.resync_coalesced(reason).await
        })
        .detach();
    }

    pub(crate) fn queue_active_tab(self: &Arc<Self>, remote_tab_id: TabId, remote_pane_id: PaneId) {
        let remote_window_id = {
            let tab_windows = self.remote_tab_to_window.lock().unwrap();
            tab_windows.get(&remote_tab_id).copied()
        };
        let Some(remote_window_id) = remote_window_id else {
            log::warn!(
                "cannot advise active tab {} because its window is unknown",
                remote_tab_id
            );
            return;
        };

        let should_start = self.active_tab_outbox.lock().unwrap().queue(
            remote_window_id,
            remote_tab_id,
            remote_pane_id,
        );
        if !should_start {
            return;
        }

        let inner = Arc::clone(self);
        promise::spawn::spawn(async move {
            inner.flush_active_tab(remote_window_id).await;
        })
        .detach();
    }

    async fn flush_active_tab(self: &Arc<Self>, remote_window_id: WindowId) {
        loop {
            let Some(intent) = self
                .active_tab_outbox
                .lock()
                .unwrap()
                .take_next_or_finish(remote_window_id)
            else {
                return;
            };

            let update = async {
                self.client
                    .set_client_active_tab(codec::SetClientActiveTab {
                        window_id: remote_window_id,
                        tab_id: intent.tab_id,
                    })
                    .await?;
                self.client
                    .set_focused_pane_id(codec::SetFocusedPane {
                        pane_id: intent.pane_id,
                    })
                    .await?;
                anyhow::Result::<()>::Ok(())
            }
            .await;
            if let Err(err) = update {
                log::error!(
                    "failed to update active tab and pane for remote window {} tab {} pane {}: {:#}",
                    remote_window_id,
                    intent.tab_id,
                    intent.pane_id,
                    err
                );
                self.abort_active_tab_intent(remote_window_id);
                self.schedule_resync("the server refused an active tab");
                return;
            }

            self.active_tab_outbox
                .lock()
                .unwrap()
                .acknowledge(remote_window_id, intent.generation);
        }
    }

    fn abort_active_tab_intent(&self, remote_window_id: WindowId) {
        let aborted = self
            .active_tab_outbox
            .lock()
            .unwrap()
            .abort(remote_window_id);
        let mut focused_pane = self.focused_remote_pane_id.lock().unwrap();
        if aborted.is_some_and(|desired| *focused_pane == Some(desired.pane_id)) {
            *focused_pane = None;
        }
    }

    fn schedule_resync(&self, reason: &'static str) {
        let local_domain_id = self.local_domain_id;
        promise::spawn::spawn_into_main_thread(async move {
            let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
            let domain = mux
                .get_domain(local_domain_id)
                .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
            let domain = domain
                .downcast_ref::<ClientDomain>()
                .ok_or_else(|| anyhow!("domain {} is not a ClientDomain", local_domain_id))?;
            domain.resync_coalesced(reason).await
        })
        .detach();
    }

    pub fn is_local(&self) -> bool {
        self.client.is_local
    }

    fn decorate_tab_title(raw_title: &str, badge: &AgentTabBadgeState) -> String {
        let raw_title = Mux::sanitize_tab_title_text(raw_title);
        let config = configuration();
        let should_badge = match config.agent_tab_badge_mode.as_str() {
            "off" => false,
            "turn" => badge.waiting_on_user,
            "attention" => badge.needs_attention,
            _ => badge.needs_attention,
        };
        if should_badge && !config.agent_tab_badge.is_empty() {
            format!("{}{}", config.agent_tab_badge, raw_title)
        } else {
            raw_title
        }
    }

    fn apply_remote_tab_title(
        &self,
        remote_tab_id: TabId,
        raw_title: &str,
        badge: &AgentTabBadgeState,
    ) {
        if let Some(local_tab_id) = self.remote_to_local_tab_id(remote_tab_id) {
            Mux::get().set_mirrored_agent_badge(local_tab_id, badge.clone());
            if let Some(tab) = Mux::get().get_tab(local_tab_id) {
                tab.set_title_from_remote(&Self::decorate_tab_title(raw_title, badge));
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum ClientDomainConfig {
    Unix(UnixDomain),
    Tls(TlsDomainClient),
    Ssh(SshDomain),
}

impl ClientDomainConfig {
    pub fn name(&self) -> &str {
        match self {
            ClientDomainConfig::Unix(unix) => &unix.name,
            ClientDomainConfig::Tls(tls) => &tls.name,
            ClientDomainConfig::Ssh(ssh) => &ssh.name,
        }
    }

    pub fn local_echo_threshold_ms(&self) -> Option<u64> {
        match self {
            ClientDomainConfig::Unix(unix) => unix.local_echo_threshold_ms,
            ClientDomainConfig::Tls(tls) => tls.local_echo_threshold_ms,
            ClientDomainConfig::Ssh(ssh) => ssh.local_echo_threshold_ms,
        }
    }

    pub fn overlay_lag_indicator(&self) -> bool {
        match self {
            ClientDomainConfig::Unix(unix) => unix.overlay_lag_indicator,
            ClientDomainConfig::Tls(tls) => tls.overlay_lag_indicator,
            ClientDomainConfig::Ssh(ssh) => ssh.overlay_lag_indicator,
        }
    }

    pub fn label(&self) -> String {
        match self {
            ClientDomainConfig::Unix(unix) => format!("unix mux {}", unix.socket_path().display()),
            ClientDomainConfig::Tls(tls) => format!("TLS mux {}", tls.remote_address),
            ClientDomainConfig::Ssh(ssh) => {
                if let Some(user) = &ssh.username {
                    format!("SSH mux {}@{}", user, ssh.remote_address)
                } else {
                    format!("SSH mux {}", ssh.remote_address)
                }
            }
        }
    }

    pub fn connect_automatically(&self) -> bool {
        match self {
            ClientDomainConfig::Unix(unix) => unix.connect_automatically,
            ClientDomainConfig::Tls(tls) => tls.connect_automatically,
            ClientDomainConfig::Ssh(ssh) => ssh.connect_automatically,
        }
    }
}

impl ClientInner {
    pub fn new(
        local_domain_id: DomainId,
        client: Client,
        local_echo_threshold_ms: Option<u64>,
        overlay_lag_indicator: bool,
    ) -> Self {
        Self {
            client,
            local_domain_id,
            local_echo_threshold_ms,
            overlay_lag_indicator,
            remote_to_local_window: Mutex::new(HashMap::new()),
            remote_to_local_tab: Mutex::new(HashMap::new()),
            remote_tab_to_window: Mutex::new(HashMap::new()),
            remote_to_local_pane: Mutex::new(HashMap::new()),
            tab_order_outbox: Mutex::new(TabOrderOutbox::default()),
            resize_tab_outbox: Mutex::new(ResizeTabOutbox::default()),
            window_size_outbox: Mutex::new(WindowSizeOutbox::default()),
            parked_tabs_outbox: Mutex::new(ParkedTabsOutbox::default()),
            active_tab_outbox: Mutex::new(ActiveTabOutbox::default()),
            focused_remote_pane_id: Mutex::new(None),
        }
    }
}

pub struct ClientDomain {
    config: ClientDomainConfig,
    label: String,
    inner: Mutex<Option<Arc<ClientInner>>>,
    resync_in_progress: AtomicBool,
    resync_pending: AtomicBool,
    status_refresh: Mutex<StatusRefreshState>,
    local_domain_id: DomainId,
}

#[derive(Default)]
struct StatusRefreshState {
    in_progress: bool,
    pending: bool,
}

fn mux_notify_client_domain(local_domain_id: DomainId, notif: MuxNotification) -> bool {
    let mux = Mux::get();
    let domain = match mux.get_domain(local_domain_id) {
        Some(domain) => domain,
        None => return false,
    };
    let client_domain = match domain.downcast_ref::<ClientDomain>() {
        Some(c) => c,
        None => return false,
    };

    match notif {
        MuxNotification::ActiveWorkspaceChanged(_client_id) => {
            // TODO: advice remote host of interesting workspaces
        }
        MuxNotification::TabOrderChanged {
            window_id, tab_ids, ..
        } => {
            if let Some(inner) = client_domain.inner() {
                match inner.translate_local_tab_order(window_id, &tab_ids) {
                    Ok(Some(request)) => inner.queue_tab_order(request),
                    Ok(None) => {}
                    Err(err) => {
                        log::warn!(
                            "cannot translate tab order for local window {}: {:#}; resyncing",
                            window_id,
                            err
                        );
                        promise::spawn::spawn_into_main_thread(async move {
                            let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                            let domain = mux
                                .get_domain(local_domain_id)
                                .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                            let domain =
                                domain.downcast_ref::<ClientDomain>().ok_or_else(|| {
                                    anyhow!("domain {} is not a ClientDomain", local_domain_id)
                                })?;
                            domain
                                .resync_coalesced("a tab order this client could not translate")
                                .await
                        })
                        .detach();
                    }
                }
            }
        }
        MuxNotification::ParkedTabsChanged {
            window_id,
            tab_ids,
            parked_tab_ids,
            ..
        } => {
            if let Some(inner) = client_domain.inner() {
                match inner.translate_local_parked_tabs(window_id, &tab_ids, &parked_tab_ids) {
                    Ok(Some(request)) => inner.queue_parked_tabs(request),
                    Ok(None) => {}
                    Err(err) => {
                        log::warn!(
                            "cannot translate parked tabs for local window {}: {:#}; resyncing",
                            window_id,
                            err
                        );
                        promise::spawn::spawn_into_main_thread(async move {
                            let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                            let domain = mux
                                .get_domain(local_domain_id)
                                .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                            let domain =
                                domain.downcast_ref::<ClientDomain>().ok_or_else(|| {
                                    anyhow!("domain {} is not a ClientDomain", local_domain_id)
                                })?;
                            domain
                                .resync_coalesced("parked tabs this client could not translate")
                                .await
                        })
                        .detach();
                    }
                }
            }
        }
        _ => {}
    }
    true
}

impl ClientDomain {
    pub fn new(config: ClientDomainConfig) -> Self {
        let local_domain_id = alloc_domain_id();
        let label = config.label();
        Mux::get().subscribe(move |notif| mux_notify_client_domain(local_domain_id, notif));
        Self {
            config,
            label,
            inner: Mutex::new(None),
            resync_in_progress: AtomicBool::new(false),
            resync_pending: AtomicBool::new(false),
            status_refresh: Mutex::new(StatusRefreshState::default()),
            local_domain_id,
        }
    }

    fn inner(&self) -> Option<Arc<ClientInner>> {
        self.inner.lock().unwrap().as_ref().map(Arc::clone)
    }

    pub fn connect_automatically(&self) -> bool {
        self.config.connect_automatically()
    }

    pub fn perform_detach(&self) {
        log::info!("detached domain {}", self.local_domain_id);
        self.inner.lock().unwrap().take();
        let mux = Mux::get();
        mux.domain_was_detached(self.local_domain_id);
    }

    pub fn remote_to_local_pane_id(&self, remote_pane_id: TabId) -> Option<TabId> {
        let inner = self.inner()?;
        inner.remote_to_local_pane_id(remote_pane_id)
    }

    pub fn remote_to_local_window_id(&self, remote_window_id: WindowId) -> Option<WindowId> {
        let inner = self.inner()?;
        inner.remote_to_local_window(remote_window_id)
    }

    pub fn local_to_remote_window_id(&self, local_window_id: WindowId) -> Option<WindowId> {
        let inner = self.inner()?;
        inner.local_to_remote_window(local_window_id)
    }

    pub fn local_to_remote_tab_id(&self, local_tab_id: TabId) -> Option<TabId> {
        let inner = self.inner()?;
        inner.local_to_remote_tab(local_tab_id)
    }

    /// Tells the server the outer size of the local window that shows the
    /// remote window it mirrors. The server decides each tab's size and
    /// sends it back, so the local copies are not laid out here. `in_use`
    /// says the window is the one the user is using, as when it gains focus
    /// or the user resizes it, which makes its size the one the server
    /// prefers; a window reporting its size only because it now shows the
    /// server's tabs leaves that choice alone.
    pub fn set_window_size(&self, local_window_id: WindowId, size: TerminalSize, in_use: bool) {
        let Some(inner) = self.inner() else {
            return;
        };
        if let Some(window_id) = inner.local_to_remote_window(local_window_id) {
            inner.queue_window_size(window_id, size, in_use);
        }
    }

    /// Lays out the local copy of a remote tab for the outer size the server
    /// laid the tab out for, as the server did. Returns false when this
    /// client has no copy of the tab.
    pub fn apply_remote_tab_size(&self, remote_tab_id: TabId, size: TerminalSize) -> bool {
        let Some(tab) = self
            .inner()
            .and_then(|inner| inner.remote_to_local_tab_id(remote_tab_id))
            .and_then(|tab_id| Mux::get().get_tab(tab_id))
        else {
            return false;
        };
        tab.resize_without_request(size);
        true
    }

    fn spawn_target_for_window(
        mux: &Mux,
        inner: &ClientInner,
        window: WindowId,
    ) -> (Option<WindowId>, Option<PaneId>) {
        let remote_window_id = inner.local_to_remote_window(window);
        let remote_pane_id = mux
            .get_active_pane_for_window_for_current_identity(window)
            .and_then(|pane| {
                pane.downcast_ref::<ClientPane>()
                    .map(|pane| pane.remote_pane_id())
            });

        match (remote_window_id, remote_pane_id) {
            (Some(remote_window_id), Some(remote_pane_id)) => {
                (Some(remote_window_id), Some(remote_pane_id))
            }
            _ => (None, None),
        }
    }

    pub fn get_client_inner_for_domain(domain_id: DomainId) -> anyhow::Result<Arc<ClientInner>> {
        let mux = Mux::get();
        let domain = mux
            .get_domain(domain_id)
            .ok_or_else(|| anyhow!("invalid domain id {}", domain_id))?;
        let domain = domain
            .downcast_ref::<Self>()
            .ok_or_else(|| anyhow!("domain {} is not a ClientDomain", domain_id))?;

        if let Some(inner) = domain.inner() {
            Ok(inner)
        } else {
            bail!("domain has no assigned client");
        }
    }

    /// The reader in the mux may have decided to give up on one or
    /// more tabs at the time that a disconnect was detected, and
    /// it's also possible that another client connected and adjusted
    /// the set of tabs since we were connected, so we need to re-sync.
    pub async fn reattach(domain_id: DomainId, ui: ConnectionUI) -> anyhow::Result<()> {
        let inner = Self::get_client_inner_for_domain(domain_id)?;
        // A server reached again, perhaps restarted, has none of the sizes
        // sent before.
        inner.window_size_outbox.lock().unwrap().forget_sent();

        let snapshot = inner.active_tab_outbox.lock().unwrap().snapshot_requested();
        let panes = inner.client.list_panes().await?;
        Self::process_pane_list(Arc::clone(&inner), panes, snapshot, None)?;
        let status = inner.client.get_pane_status().await?;
        Self::process_remote_status(inner.as_ref(), status);

        ui.close();
        Ok(())
    }

    pub async fn resync(&self) -> anyhow::Result<()> {
        if let Some(inner) = self.inner() {
            let snapshot = inner.active_tab_outbox.lock().unwrap().snapshot_requested();
            let panes = inner.client.list_panes().await?;
            Self::process_pane_list(Arc::clone(&inner), panes, snapshot, None)?;
            let status = inner.client.get_pane_status().await?;
            Self::process_remote_status(inner.as_ref(), status);
        }
        Ok(())
    }

    /// Refresh the cached agent and process-usage data used by read-only UI
    /// surfaces without reconciling topology or client view state.
    pub async fn refresh_cached_remote_status(&self) -> anyhow::Result<()> {
        {
            let mut refresh = self.status_refresh.lock().unwrap();
            if refresh.in_progress {
                refresh.pending = true;
                return Ok(());
            }
            refresh.in_progress = true;
        }

        loop {
            if let Some(inner) = self.inner() {
                let status = match inner.client.get_pane_status().await {
                    Ok(status) => status,
                    Err(err) => {
                        if self
                            .inner()
                            .is_some_and(|current| Arc::ptr_eq(&current, &inner))
                        {
                            Mux::get()
                                .set_mirrored_codex_process_memory(self.local_domain_id, None);
                        }
                        let mut refresh = self.status_refresh.lock().unwrap();
                        refresh.in_progress = false;
                        refresh.pending = false;
                        return Err(err);
                    }
                };
                Self::process_remote_status(inner.as_ref(), status);
            }

            let mut refresh = self.status_refresh.lock().unwrap();
            if refresh.pending {
                refresh.pending = false;
                continue;
            }
            refresh.in_progress = false;
            return Ok(());
        }
    }

    fn process_remote_status(inner: &ClientInner, status: codec::GetPaneStatusResponse) {
        let mux = Mux::get();
        let current = mux
            .get_domain(inner.local_domain_id)
            .and_then(|domain| domain.downcast_ref::<Self>().and_then(Self::inner));
        if !current.is_some_and(|current| std::ptr::eq(current.as_ref(), inner)) {
            return;
        }
        mux.set_mirrored_codex_process_memory(inner.local_domain_id, status.codex_process_memory);
        Self::process_remote_status_snapshot(inner, status.agents, status.tab_rss_bytes);
    }

    fn process_remote_status_snapshot(
        inner: &ClientInner,
        remote_agents: Vec<mux::agent::AgentSnapshot>,
        remote_tab_rss_bytes: HashMap<TabId, u64>,
    ) {
        let mux = Mux::get();
        let tab_mappings = inner.remote_to_local_tab.lock().unwrap().clone();
        for (remote_tab_id, local_tab_id) in tab_mappings {
            mux.set_mirrored_tab_rss(
                local_tab_id,
                remote_tab_rss_bytes.get(&remote_tab_id).copied(),
            );
        }

        let mut translated_agents = Vec::with_capacity(remote_agents.len());
        for mut agent in remote_agents {
            let Some(local_pane_id) = inner.remote_to_local_pane_id(agent.pane_id) else {
                continue;
            };
            let Some(local_tab_id) = inner.remote_to_local_tab_id(agent.tab_id) else {
                continue;
            };
            let Some(local_window_id) = inner.remote_to_local_window(agent.window_id) else {
                continue;
            };
            agent.pane_id = local_pane_id;
            agent.tab_id = local_tab_id;
            agent.window_id = local_window_id;
            agent.domain_id = inner.local_domain_id;
            translated_agents.push(agent);
        }

        mux.replace_mirrored_agent_snapshots_for_domain(inner.local_domain_id, translated_agents);
    }

    /// Debounce bursts of resync requests. If a resync is already in
    /// progress, mark a pending flag instead of dropping the request.
    /// When the current resync finishes, it checks the flag and runs
    /// one more to pick up any changes that arrived during the first.
    /// Reconciles the mirror from the server's pane list, `reason` saying
    /// what made it necessary. A resync asked for while one runs runs once
    /// after it.
    pub async fn resync_coalesced(&self, reason: &str) -> anyhow::Result<()> {
        if self.resync_in_progress.swap(true, Ordering::AcqRel) {
            // A resync is running — mark that another is needed when it finishes
            self.resync_pending.store(true, Ordering::Release);
            log::trace!(
                "domain {} resync already in progress, marked pending",
                self.local_domain_id
            );
            return Ok(());
        }

        log::info!(
            "domain {} resyncing from the server: {reason}",
            self.local_domain_id
        );
        loop {
            self.resync_pending.store(false, Ordering::Release);
            let result = self.resync().await;
            if let Err(err) = &result {
                self.resync_in_progress.store(false, Ordering::Release);
                return Err(anyhow::anyhow!("{:#}", err));
            }

            // If no more pending requests arrived during this resync, we're done
            if !self.resync_pending.swap(false, Ordering::AcqRel) {
                break;
            }
            log::trace!("domain {} running pending resync", self.local_domain_id);
        }

        self.resync_in_progress.store(false, Ordering::Release);
        Ok(())
    }

    pub fn process_remote_window_title_change(&self, remote_window_id: WindowId, title: String) {
        if let Some(inner) = self.inner() {
            if let Some(local_window_id) = inner.remote_to_local_window(remote_window_id) {
                if let Some(mut window) = Mux::get().get_window_mut(local_window_id) {
                    window.set_title_from_remote(&title);
                }
            }
        }
    }

    pub fn process_remote_tab_title_change(
        &self,
        remote_tab_id: TabId,
        title: String,
        badge: AgentTabBadgeState,
    ) {
        if let Some(inner) = self.inner() {
            inner.apply_remote_tab_title(remote_tab_id, &title, &badge);
            if let Some(local_tab_id) = inner.remote_to_local_tab_id(remote_tab_id) {
                if let Some(window_id) = Mux::get().window_containing_tab(local_tab_id) {
                    Mux::get().notify(MuxNotification::WindowInvalidated(window_id));
                }
            }
        }
    }

    pub fn process_remote_agent_metadata_change(
        &self,
        remote_pane_id: PaneId,
        metadata: Option<&AgentMetadata>,
    ) -> bool {
        let Some(inner) = self.inner() else {
            return false;
        };
        let Some(local_pane_id) = inner.remote_to_local_pane_id(remote_pane_id) else {
            return false;
        };

        let mux = Mux::get();
        mux.set_mirrored_agent_metadata(local_pane_id, metadata);
        if let Some((_domain_id, window_id, _tab_id)) = mux.resolve_pane_id(local_pane_id) {
            mux.notify(MuxNotification::WindowInvalidated(window_id));
        }
        true
    }

    pub fn process_remote_tab_order(
        &self,
        remote_window_id: WindowId,
        remote_tab_ids: &[TabId],
    ) -> anyhow::Result<bool> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;
        let local_window_id = inner
            .remote_to_local_window(remote_window_id)
            .ok_or_else(|| anyhow!("remote window {} is not mapped", remote_window_id))?;
        let expected_remote_tab_ids = inner
            .remote_tab_to_window
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(tab_id, window_id)| (*window_id == remote_window_id).then_some(*tab_id))
            .collect::<HashSet<_>>();
        let actual_remote_tab_ids = remote_tab_ids.iter().copied().collect::<HashSet<_>>();
        ensure!(
            remote_tab_ids.len() == expected_remote_tab_ids.len()
                && actual_remote_tab_ids == expected_remote_tab_ids,
            "remote tab order for window {} does not contain its exact known tab set",
            remote_window_id
        );
        let local_tab_ids = remote_tab_ids
            .iter()
            .map(|remote_tab_id| {
                inner.remote_to_local_tab_id(*remote_tab_id).ok_or_else(|| {
                    anyhow!(
                        "remote tab {} in window {} is not mapped",
                        remote_tab_id,
                        remote_window_id
                    )
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        ensure!(
            local_tab_ids.len() == remote_tab_ids.len(),
            "remote tab order contains unmapped tabs"
        );

        let mux = Mux::get();
        let changed = mux
            .get_window_mut(local_window_id)
            .ok_or_else(|| anyhow!("local window {} is not present", local_window_id))?
            .apply_tab_order_subset(&local_tab_ids)?;
        if changed {
            mux.notify(MuxNotification::WindowInvalidated(local_window_id));
        }
        Ok(changed)
    }

    pub fn process_remote_parked_tabs(
        &self,
        remote_window_id: WindowId,
        remote_tab_ids: &[TabId],
        remote_parked_tab_ids: &[TabId],
    ) -> anyhow::Result<bool> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;
        let local_window_id = inner
            .remote_to_local_window(remote_window_id)
            .ok_or_else(|| anyhow!("remote window {} is not mapped", remote_window_id))?;
        let expected = inner
            .remote_tab_to_window
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(tab_id, window_id)| (*window_id == remote_window_id).then_some(*tab_id))
            .collect::<HashSet<_>>();
        let actual = remote_tab_ids.iter().copied().collect::<HashSet<_>>();
        ensure!(
            remote_tab_ids.len() == expected.len() && actual == expected,
            "remote parked state for window {} does not contain its exact known tab set",
            remote_window_id
        );
        let parked = remote_parked_tab_ids
            .iter()
            .copied()
            .collect::<HashSet<_>>();
        ensure!(
            parked.len() == remote_parked_tab_ids.len() && parked.is_subset(&expected),
            "remote parked state for window {} contains invalid tab ids",
            remote_window_id
        );
        let local_tab_ids = remote_tab_ids
            .iter()
            .map(|tab_id| {
                inner.remote_to_local_tab_id(*tab_id).ok_or_else(|| {
                    anyhow!(
                        "remote tab {} in window {} is not mapped",
                        tab_id,
                        remote_window_id
                    )
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let local_parked_tab_ids = remote_parked_tab_ids
            .iter()
            .map(|tab_id| {
                inner.remote_to_local_tab_id(*tab_id).ok_or_else(|| {
                    anyhow!(
                        "remote parked tab {} in window {} is not mapped",
                        tab_id,
                        remote_window_id
                    )
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let mux = Mux::get();
        let changed = mux
            .get_window_mut(local_window_id)
            .ok_or_else(|| anyhow!("local window {} is not present", local_window_id))?
            .apply_parked_tabs_subset(&local_tab_ids, &local_parked_tab_ids)?;
        if changed {
            mux.repair_client_views_after_parked_change(local_window_id);
            mux.notify(MuxNotification::WindowInvalidated(local_window_id));
        }
        Ok(changed)
    }

    fn reconcile_client_identity(
        mux: &Arc<Mux>,
        desired_view_id: &mux::client::ClientViewId,
    ) -> Option<Arc<ClientId>> {
        if let Some(client_id) = mux.active_identity() {
            if mux
                .active_view_id_for_client(client_id.as_ref())
                .is_some_and(|view_id| view_id.as_ref() == desired_view_id)
            {
                return Some(client_id);
            }
        }

        let clients = mux.iter_clients();
        let mut matching_clients = clients
            .iter()
            .filter(|info| info.view_id.as_ref() == desired_view_id)
            .map(|info| info.client_id.clone());

        let matching_client = matching_clients.next();
        if let Some(client_id) = matching_client {
            if matching_clients.next().is_none() {
                log::debug!(
                    "process_pane_list using registered client identity {:?} for view {:?}",
                    client_id,
                    desired_view_id
                );
                return Some(client_id);
            }
        }

        if clients.len() == 1 {
            let client_id = clients[0].client_id.clone();
            log::debug!(
                "process_pane_list using sole registered client identity {:?}",
                client_id
            );
            return Some(client_id);
        }

        None
    }

    /// Applies a pane list snapshot, numbered by
    /// `ActiveTabOutbox::snapshot_requested` as it was requested.
    fn process_pane_list(
        inner: Arc<ClientInner>,
        panes: ListPanesResponse,
        snapshot: u64,
        mut primary_window_id: Option<WindowId>,
    ) -> anyhow::Result<()> {
        let mux = Mux::get();
        let reconcile_client_id = Self::reconcile_client_identity(&mux, &inner.client.view_id);
        let _identity = reconcile_client_id
            .as_ref()
            .map(|client_id| mux.with_identity(Some(client_id.clone())));
        log::debug!(
            "process_pane_list start: domain={} tabs={} window_titles={} view_windows={}",
            inner.local_domain_id,
            panes.tabs.len(),
            panes.window_titles.len(),
            panes.client_window_view_state.len()
        );
        log::debug!(
            "domain {}: ListPanes result {:#?}",
            inner.local_domain_id,
            panes
        );

        // "Mark" the current set of known remote ids, so that we can "Sweep"
        // any unreferenced ids at the bottom, garbage collection style
        let mut remote_windows_to_forget: HashSet<WindowId> = inner
            .remote_to_local_window
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();
        let mut remote_tabs_to_forget: HashSet<WindowId> = inner
            .remote_to_local_tab
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();
        let mut remote_panes_to_forget: HashSet<WindowId> = inner
            .remote_to_local_pane
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();

        let client_window_view_state = panes.client_window_view_state.clone();
        let remote_parked_tab_ids = panes.parked_tab_ids.clone();
        let mut fallback_window_view_state: HashMap<WindowId, (WindowId, TabId, PaneId)> =
            HashMap::new();
        let mut remote_tab_order_by_window: HashMap<WindowId, Vec<TabId>> = HashMap::new();
        let has_usable_window_view_state = |remote_window_id: WindowId| {
            client_window_view_state
                .get(&remote_window_id)
                .and_then(|window_state| {
                    let tab_id = window_state.active_tab_id?;
                    let pane_id = window_state
                        .tabs
                        .get(&tab_id)
                        .and_then(|tab_state| tab_state.active_pane_id)?;
                    Some((tab_id, pane_id))
                })
                .is_some()
        };

        for ((tabroot, tab_title), tab_badge) in panes
            .tabs
            .into_iter()
            .zip(panes.tab_titles.iter())
            .zip(panes.tab_badges.iter())
        {
            let root_size = match tabroot.root_size() {
                Some(size) => size,
                None => continue,
            };

            if let Some((remote_window_id, remote_tab_id)) = tabroot.window_and_tab_ids() {
                log::debug!(
                    "process_pane_list syncing remote window {} tab {} for domain {}",
                    remote_window_id,
                    remote_tab_id,
                    inner.local_domain_id
                );
                let tab;

                remote_windows_to_forget.remove(&remote_window_id);
                remote_tabs_to_forget.remove(&remote_tab_id);
                remote_tab_order_by_window
                    .entry(remote_window_id)
                    .or_default()
                    .push(remote_tab_id);

                if let Some(tab_id) = inner.remote_to_local_tab_id(remote_tab_id) {
                    match mux.get_tab(tab_id) {
                        Some(t) => tab = t,
                        None => {
                            // We likely decided that we hit EOF on the tab and
                            // removed it from the mux.  Let's add it back, but
                            // with a new id.
                            log::trace!(
                                "we had remote_to_local_tab_id mapping of \
                                 {remote_tab_id} -> {tab_id}, but the local \
                                 tab is not in the mux, make a new tab"
                            );
                            inner.remove_old_tab_mapping(remote_tab_id);
                            tab = Arc::new(Tab::new(&root_size));
                            inner.record_remote_to_local_tab_mapping(remote_tab_id, tab.tab_id());
                            mux.add_tab_no_panes(&tab);
                        }
                    };
                } else {
                    tab = Arc::new(Tab::new(&root_size));
                    mux.add_tab_no_panes(&tab);
                    inner.record_remote_to_local_tab_mapping(remote_tab_id, tab.tab_id());
                }
                inner.record_remote_tab_window(remote_tab_id, remote_window_id);
                inner.apply_remote_tab_title(remote_tab_id, tab_title, tab_badge);

                log::debug!("domain: {} tree: {:#?}", inner.local_domain_id, tabroot);
                let mut workspace = None;
                let mut pending_agent_metadata = vec![];
                log::debug!(
                    "process_pane_list syncing pane tree for remote tab {}",
                    remote_tab_id
                );
                tab.sync_with_pane_tree(root_size, tabroot, |entry| {
                    workspace.replace(entry.workspace.clone());
                    remote_panes_to_forget.remove(&entry.pane_id);
                    let pane: Arc<dyn Pane> =
                        if let Some(pane_id) = inner.remote_to_local_pane_id(entry.pane_id) {
                            match mux.get_pane(pane_id) {
                                Some(pane) => pane,
                                None => {
                                    // We likely decided that we hit EOF on the tab and
                                    // removed it from the mux.  Let's add it back, but
                                    // with a new id.
                                    inner.remove_old_pane_mapping(entry.pane_id);
                                    let pane: Arc<dyn Pane> = Arc::new(ClientPane::new(
                                        &inner,
                                        entry.tab_id,
                                        entry.pane_id,
                                        entry.size,
                                        &entry.title,
                                    ));
                                    mux.add_pane(&pane).expect("failed to add pane to mux");
                                    pane
                                }
                            }
                        } else {
                            let pane: Arc<dyn Pane> = Arc::new(ClientPane::new(
                                &inner,
                                entry.tab_id,
                                entry.pane_id,
                                entry.size,
                                &entry.title,
                            ));
                            log::debug!(
                                "domain: {} attaching to remote pane {:?} -> local pane_id {}",
                                inner.local_domain_id,
                                entry,
                                pane.pane_id()
                            );
                            mux.add_pane(&pane).expect("failed to add pane to mux");
                            pane
                        };

                    pending_agent_metadata.push((pane.pane_id(), entry.agent_metadata.clone()));

                    pane
                });
                for (pane_id, metadata) in pending_agent_metadata {
                    log::debug!(
                        "process_pane_list mirroring pane_id={} metadata_present={} launch_cmd={:?}",
                        pane_id,
                        metadata.is_some(),
                        metadata.as_ref().map(|m| m.launch_cmd.as_str())
                    );
                    mux.set_mirrored_agent_metadata(pane_id, metadata.as_ref());
                }

                if let Some(local_window_id) = inner.remote_to_local_window(remote_window_id) {
                    let mut window = mux
                        .get_window_mut(local_window_id)
                        .expect("no such window!?");
                    log::debug!(
                        "domain: {} adding tab to existing local window {}",
                        inner.local_domain_id,
                        local_window_id
                    );
                    if window.idx_by_id(tab.tab_id()).is_none() {
                        window.push(&tab);
                    }
                    if !has_usable_window_view_state(remote_window_id) {
                        if let Some(active_pane) = tab.get_active_pane() {
                            fallback_window_view_state
                                .entry(remote_window_id)
                                .or_insert((local_window_id, tab.tab_id(), active_pane.pane_id()));
                        }
                    }
                    log::debug!(
                        "process_pane_list synced remote tab {} into existing local window {}",
                        remote_tab_id,
                        local_window_id
                    );
                    continue;
                }

                if let Some(local_window_id) = primary_window_id {
                    // Verify that the workspace is consistent between the local and remote
                    // windows
                    if Some(
                        mux.get_window(local_window_id)
                            .expect("primary window to be valid")
                            .get_workspace(),
                    ) == workspace.as_deref()
                    {
                        // Yes! We can use this window
                        log::debug!(
                            "adding remote window {} as tab to local window {}",
                            remote_window_id,
                            local_window_id
                        );
                        inner.record_remote_to_local_window_mapping(
                            remote_window_id,
                            local_window_id,
                        );
                        mux.add_tab_to_window(&tab, local_window_id)?;
                        if !has_usable_window_view_state(remote_window_id) {
                            if let Some(active_pane) = tab.get_active_pane() {
                                fallback_window_view_state
                                    .entry(remote_window_id)
                                    .or_insert((
                                        local_window_id,
                                        tab.tab_id(),
                                        active_pane.pane_id(),
                                    ));
                            }
                        }
                        log::debug!(
                            "process_pane_list attached remote tab {} to primary local window {}",
                            remote_tab_id,
                            local_window_id
                        );
                        primary_window_id.take();
                        continue;
                    }
                }
                log::debug!(
                    "making new local window for remote {} in workspace {:?}",
                    remote_window_id,
                    workspace
                );
                let position = None;
                let local_window_id = mux.new_empty_window(workspace.take(), position);
                inner.record_remote_to_local_window_mapping(remote_window_id, *local_window_id);
                mux.add_tab_to_window(&tab, *local_window_id)?;
                if !has_usable_window_view_state(remote_window_id) {
                    if let Some(active_pane) = tab.get_active_pane() {
                        fallback_window_view_state
                            .entry(remote_window_id)
                            .or_insert((*local_window_id, tab.tab_id(), active_pane.pane_id()));
                    }
                }
                log::debug!(
                    "process_pane_list created local window {} for remote window {} tab {}",
                    *local_window_id,
                    remote_window_id,
                    remote_tab_id
                );
            }
        }

        let remote_tab_sets = remote_tab_order_by_window.clone();
        let local_windows_to_invalidate = remote_tab_sets
            .keys()
            .filter_map(|window_id| inner.remote_to_local_window(*window_id))
            .collect::<HashSet<_>>();
        Self::reconcile_remote_tab_order(&mux, &inner, remote_tab_order_by_window);
        Self::reconcile_remote_parked_tabs(&mux, &inner, &remote_tab_sets, &remote_parked_tab_ids);

        for (remote_window_id, window_title) in panes.window_titles {
            if let Some(local_window_id) = inner.remote_to_local_window(remote_window_id) {
                let mut window = mux
                    .get_window_mut(local_window_id)
                    .expect("no such window!?");
                window.set_title_from_remote(&window_title);
            }
        }

        for (remote_window_id, window_view_state) in client_window_view_state {
            log::debug!(
                "process_pane_list applying view state for remote window {}",
                remote_window_id
            );
            let Some(observed_tab_id) = window_view_state.active_tab_id else {
                continue;
            };
            let observed_pane_id = window_view_state
                .tabs
                .get(&observed_tab_id)
                .and_then(|tab_state| tab_state.active_pane_id);
            let (mut remote_tab_id, mut remote_active_pane_id) =
                inner.active_tab_outbox.lock().unwrap().reconcile(
                    remote_window_id,
                    observed_tab_id,
                    observed_pane_id,
                    snapshot,
                );
            if remote_tabs_to_forget.contains(&remote_tab_id)
                || remote_active_pane_id
                    .is_some_and(|pane_id| remote_panes_to_forget.contains(&pane_id))
            {
                log::debug!(
                    "discarding active tab intent for removed remote tab/pane in window {}",
                    remote_window_id
                );
                inner.abort_active_tab_intent(remote_window_id);
                remote_tab_id = observed_tab_id;
                remote_active_pane_id = observed_pane_id;
            }
            let Some(local_window_id) = inner.remote_to_local_window(remote_window_id) else {
                continue;
            };
            let Some(local_tab_id) = inner.remote_to_local_tab_id(remote_tab_id) else {
                continue;
            };
            log::debug!(
                "process_pane_list setting active tab local_window={} local_tab={}",
                local_window_id,
                local_tab_id
            );
            if mux
                .seed_active_tab_for_current_identity(local_window_id, local_tab_id)
                .is_err()
            {
                continue;
            }
            log::debug!(
                "process_pane_list set active tab local_window={} local_tab={}",
                local_window_id,
                local_tab_id
            );

            if let Some(remote_active_pane_id) = remote_active_pane_id {
                if let Some(local_active_pane_id) =
                    inner.remote_to_local_pane_id(remote_active_pane_id)
                {
                    log::debug!(
                        "process_pane_list setting active pane local_window={} local_tab={} local_pane={}",
                        local_window_id,
                        local_tab_id,
                        local_active_pane_id
                    );
                    let _ = mux.seed_active_pane_for_current_identity(
                        local_window_id,
                        local_tab_id,
                        local_active_pane_id,
                    );
                    log::debug!(
                        "process_pane_list set active pane local_window={} local_tab={} local_pane={}",
                        local_window_id,
                        local_tab_id,
                        local_active_pane_id
                    );
                    if let Some(tab) = mux.get_tab(local_tab_id) {
                        if let Some(pane) = mux.get_pane(local_active_pane_id) {
                            if let Some(client_pane) = pane.downcast_ref::<ClientPane>() {
                                client_pane.with_suppressed_focus_advise(|| {
                                    tab.set_active_pane(&pane, mux::tab::NotifyMux::No);
                                });
                            } else {
                                tab.set_active_pane(&pane, mux::tab::NotifyMux::No);
                            }
                        }
                    }
                }
            }
        }

        for (remote_window_id, (local_window_id, local_tab_id, local_pane_id)) in
            fallback_window_view_state
        {
            log::debug!(
                "process_pane_list seeding fallback view state for remote window {}",
                remote_window_id
            );
            if mux
                .seed_active_tab_for_current_identity(local_window_id, local_tab_id)
                .is_ok()
            {
                let _ = mux.seed_active_pane_for_current_identity(
                    local_window_id,
                    local_tab_id,
                    local_pane_id,
                );
                if let Some(tab) = mux.get_tab(local_tab_id) {
                    if let Some(pane) = mux.get_pane(local_pane_id) {
                        if let Some(client_pane) = pane.downcast_ref::<ClientPane>() {
                            client_pane.with_suppressed_focus_advise(|| {
                                tab.set_active_pane(&pane, mux::tab::NotifyMux::No);
                            });
                        } else {
                            tab.set_active_pane(&pane, mux::tab::NotifyMux::No);
                        }
                    }
                }
            }
        }

        // "Sweep" away our mapping for ids that are no longer present in the
        // latest sync
        log::debug!(
            "after sync, remote_windows_to_forget={remote_windows_to_forget:?}, \
                    remote_tabs_to_forget={remote_tabs_to_forget:?}, \
                    remote_panes_to_forget={remote_panes_to_forget:?}"
        );
        if !remote_windows_to_forget.is_empty() {
            let mut windows = inner.remote_to_local_window.lock().unwrap();
            for w in remote_windows_to_forget {
                windows.remove(&w);
            }
        }
        if !remote_tabs_to_forget.is_empty() {
            let mut tabs = inner.remote_to_local_tab.lock().unwrap();
            let mut tab_windows = inner.remote_tab_to_window.lock().unwrap();
            for t in remote_tabs_to_forget {
                tabs.remove(&t);
                tab_windows.remove(&t);
            }
        }
        if !remote_panes_to_forget.is_empty() {
            let mut panes = inner.remote_to_local_pane.lock().unwrap();
            for p in remote_panes_to_forget {
                panes.remove(&p);
            }
        }

        for window_id in local_windows_to_invalidate {
            mux.notify(MuxNotification::WindowInvalidated(window_id));
        }

        // A server window newly shown here, or a server reached again, has
        // not had the size of the local window showing it.
        inner.report_known_window_sizes();

        log::debug!(
            "process_pane_list complete for domain {}",
            inner.local_domain_id
        );
        Ok(())
    }

    fn reconcile_remote_tab_order(
        mux: &Arc<Mux>,
        inner: &Arc<ClientInner>,
        remote_tab_order_by_window: HashMap<WindowId, Vec<TabId>>,
    ) {
        for (remote_window_id, remote_tab_ids) in remote_tab_order_by_window {
            let Some(local_window_id) = inner.remote_to_local_window(remote_window_id) else {
                continue;
            };
            let desired_local_tab_ids = remote_tab_ids
                .into_iter()
                .filter_map(|remote_tab_id| inner.remote_to_local_tab_id(remote_tab_id))
                .collect::<Vec<_>>();
            if desired_local_tab_ids.len() < 2 {
                continue;
            }

            let changed = mux
                .get_window_mut(local_window_id)
                .and_then(|mut window| {
                    window
                        .apply_tab_order_subset(&desired_local_tab_ids)
                        .map_err(|err| {
                            log::warn!(
                                "cannot reconcile tab order for local window {}: {:#}",
                                local_window_id,
                                err
                            );
                        })
                        .ok()
                })
                .unwrap_or(false);
            if changed {
                mux.notify(MuxNotification::WindowInvalidated(local_window_id));
            }
        }
    }

    fn reconcile_remote_parked_tabs(
        mux: &Arc<Mux>,
        inner: &Arc<ClientInner>,
        remote_tab_ids_by_window: &HashMap<WindowId, Vec<TabId>>,
        remote_parked_tab_ids: &[TabId],
    ) {
        let parked = remote_parked_tab_ids
            .iter()
            .copied()
            .collect::<HashSet<_>>();
        for (remote_window_id, remote_tab_ids) in remote_tab_ids_by_window {
            let Some(local_window_id) = inner.remote_to_local_window(*remote_window_id) else {
                continue;
            };
            let local_tab_ids = remote_tab_ids
                .iter()
                .filter_map(|tab_id| inner.remote_to_local_tab_id(*tab_id))
                .collect::<Vec<_>>();
            if local_tab_ids.len() != remote_tab_ids.len() {
                continue;
            }
            let local_parked_tab_ids = remote_tab_ids
                .iter()
                .filter(|tab_id| parked.contains(tab_id))
                .filter_map(|tab_id| inner.remote_to_local_tab_id(*tab_id))
                .collect::<Vec<_>>();
            let changed = mux
                .get_window_mut(local_window_id)
                .and_then(|mut window| {
                    window
                        .apply_parked_tabs_subset(&local_tab_ids, &local_parked_tab_ids)
                        .map_err(|err| {
                            log::warn!(
                                "cannot reconcile parked tabs for local window {}: {:#}",
                                local_window_id,
                                err
                            );
                        })
                        .ok()
                })
                .unwrap_or(false);
            if changed {
                mux.repair_client_views_after_parked_change(local_window_id);
                mux.notify(MuxNotification::WindowInvalidated(local_window_id));
            }
        }
    }

    async fn finish_attach(
        domain_id: DomainId,
        client: Client,
        panes: ListPanesResponse,
        primary_window_id: Option<WindowId>,
    ) -> anyhow::Result<()> {
        log::debug!(
            "finish_attach start for domain {} primary_window_id={:?}",
            domain_id,
            primary_window_id
        );
        let mux = Mux::get();
        let domain = mux
            .get_domain(domain_id)
            .ok_or_else(|| anyhow!("invalid domain id {}", domain_id))?;
        let domain = domain
            .downcast_ref::<Self>()
            .ok_or_else(|| anyhow!("domain {} is not a ClientDomain", domain_id))?;
        let threshold = domain.config.local_echo_threshold_ms();
        let overlay_lag_indicator = domain.config.overlay_lag_indicator();

        let inner = Arc::new(ClientInner::new(
            domain_id,
            client,
            threshold,
            overlay_lag_indicator,
        ));
        *domain.inner.lock().unwrap() = Some(Arc::clone(&inner));

        log::debug!(
            "finish_attach processing pane list for domain {}",
            domain_id
        );
        // A new connection has no active tab intent for a snapshot to settle.
        Self::process_pane_list(Arc::clone(&inner), panes, 0, primary_window_id)?;
        let status = inner.client.get_pane_status().await?;
        Self::process_remote_status(inner.as_ref(), status);
        log::debug!("finish_attach complete for domain {}", domain_id);

        Ok(())
    }
}

#[async_trait(?Send)]
impl Domain for ClientDomain {
    fn window_workspace_set_by_user(&self, window_id: WindowId, workspace: &str) {
        let Some(remote_window_id) = self.local_to_remote_window_id(window_id) else {
            return;
        };
        let Some(inner) = self.inner() else {
            return;
        };
        let request = codec::SetWindowWorkspace {
            window_id: remote_window_id,
            workspace: workspace.to_string(),
        };
        promise::spawn::spawn(async move {
            if let Err(err) = inner.client.set_window_workspace(request).await {
                log::warn!("sending the workspace of remote window {remote_window_id}: {err:#}");
            }
        })
        .detach();
    }

    fn workspace_renamed_by_user(&self, old_workspace: &str, new_workspace: &str) {
        let Some(inner) = self.inner() else {
            return;
        };
        let request = codec::RenameWorkspace {
            old_workspace: old_workspace.to_string(),
            new_workspace: new_workspace.to_string(),
        };
        promise::spawn::spawn(async move {
            if let Err(err) = inner.client.rename_workspace(request).await {
                log::warn!("sending a workspace rename: {err:#}");
            }
        })
        .detach();
    }

    fn window_title_set_by_user(&self, window_id: WindowId, title: &str) {
        let Some(remote_window_id) = self.local_to_remote_window_id(window_id) else {
            return;
        };
        let Some(inner) = self.inner() else {
            return;
        };
        let request = codec::WindowTitleChanged {
            window_id: remote_window_id,
            title: title.to_string(),
        };
        promise::spawn::spawn(async move {
            if let Err(err) = inner.client.set_window_title(request).await {
                log::warn!("sending the title of remote window {remote_window_id}: {err:#}");
            }
        })
        .detach();
    }

    fn tab_title_set_by_user(&self, tab_id: TabId, title: &str) {
        let Some(remote_tab_id) = self.local_to_remote_tab_id(tab_id) else {
            log::warn!("tab {tab_id} has no remote tab; its new title stays local");
            return;
        };
        let Some(inner) = self.inner() else {
            return;
        };
        let request = codec::TabTitleChanged {
            tab_id: remote_tab_id,
            title: title.to_string(),
            badge: AgentTabBadgeState::default(),
        };
        promise::spawn::spawn(async move {
            if let Err(err) = inner.client.set_tab_title(request).await {
                log::warn!("sending the title of remote tab {remote_tab_id}: {err:#}");
            }
        })
        .detach();
    }

    fn domain_id(&self) -> DomainId {
        self.local_domain_id
    }

    fn domain_name(&self) -> &str {
        self.config.name()
    }

    async fn domain_label(&self) -> String {
        self.label.to_string()
    }

    async fn spawn_pane(
        &self,
        _size: TerminalSize,
        _command: Option<CommandBuilder>,
        _command_dir: Option<String>,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        anyhow::bail!("spawn_pane not implemented for ClientDomain")
    }

    /// Forward the request to the remote; we need to translate the local ids
    /// to those that match the remote for the request, resync the changed
    /// structure, and then translate the results back to local
    async fn move_pane_to_new_tab(
        &self,
        pane_id: PaneId,
        window_id: Option<WindowId>,
        workspace_for_new_window: Option<String>,
    ) -> anyhow::Result<Option<(Arc<Tab>, WindowId)>> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;

        let local_pane = Mux::get()
            .get_pane(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} is invalid", pane_id))?;
        let pane = local_pane
            .downcast_ref::<ClientPane>()
            .ok_or_else(|| anyhow!("pane_id {} is not a ClientPane", pane_id))?;

        let remote_window_id =
            window_id.and_then(|local_window| self.local_to_remote_window_id(local_window));

        let result = inner
            .client
            .move_pane_to_new_tab(codec::MovePaneToNewTab {
                pane_id: pane.remote_pane_id,
                window_id: remote_window_id,
                workspace_for_new_window,
            })
            .await?;

        self.resync().await?;

        let local_tab_id = inner
            .remote_to_local_tab_id(result.tab_id)
            .ok_or_else(|| anyhow!("remote tab {} didn't resolve after resync", result.tab_id))?;

        let local_win_id = self
            .remote_to_local_window_id(result.window_id)
            .ok_or_else(|| {
                anyhow!(
                    "remote window {} didn't resolve after resync",
                    result.window_id
                )
            })?;

        let tab = Mux::get()
            .get_tab(local_tab_id)
            .ok_or_else(|| anyhow!("local tab {local_tab_id} is invalid"))?;

        Ok(Some((tab, local_win_id)))
    }

    async fn spawn(
        &self,
        size: TerminalSize,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
        window: WindowId,
    ) -> anyhow::Result<Arc<Tab>> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;

        let mux = Mux::get();
        let workspace = mux.active_workspace();
        let (remote_window_id, remote_current_pane_id) =
            Self::spawn_target_for_window(&mux, inner.as_ref(), window);
        if remote_current_pane_id.is_none() {
            log::info!(
                "domain {} spawn in local window {} has no active ClientPane; creating a new remote window",
                self.local_domain_id,
                window
            );
        }
        let result = inner
            .client
            .spawn_v2(SpawnV2 {
                domain: SpawnTabDomain::DefaultDomain,
                window_id: remote_window_id,
                current_pane_id: remote_current_pane_id,
                size,
                command,
                command_dir,
                workspace,
            })
            .await?;

        inner.record_remote_to_local_window_mapping(result.window_id, window);

        let pane: Arc<dyn Pane> = Arc::new(ClientPane::new(
            &inner,
            result.tab_id,
            result.pane_id,
            size,
            "wakterm",
        ));
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        inner.remove_old_tab_mapping(result.tab_id);
        inner.record_remote_to_local_tab_mapping(result.tab_id, tab.tab_id());
        inner.record_remote_tab_window(result.tab_id, result.window_id);

        let mux = Mux::get();
        mux.add_tab_and_active_pane(&tab)?;
        mux.add_tab_to_window(&tab, window)?;

        Ok(tab)
    }

    async fn split_pane(
        &self,
        source: SplitSource,
        tab_id: TabId,
        pane_id: PaneId,
        split_request: SplitRequest,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;

        let mux = Mux::get();

        let tab = mux
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("tab_id {} is invalid", tab_id))?;
        let local_pane = mux
            .get_pane(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} is invalid", pane_id))?;
        let pane = local_pane
            .downcast_ref::<ClientPane>()
            .ok_or_else(|| anyhow!("pane_id {} is not a ClientPane", pane_id))?;

        let (command, command_dir, move_pane_id) = match source {
            SplitSource::Spawn {
                command,
                command_dir,
            } => (command, command_dir, None),
            SplitSource::MovePane(move_pane_id) => (None, None, Some(move_pane_id)),
        };

        let result = inner
            .client
            .split_pane(SplitPane {
                domain: SpawnTabDomain::CurrentPaneDomain,
                pane_id: pane.remote_pane_id,
                split_request,
                command,
                command_dir,
                move_pane_id,
                // The GUI client always has up-to-date sizes (it controls
                // the window), so tab_size isn't needed here — the server
                // already has the correct size from the client's resizes.
                tab_size: None,
            })
            .await?;

        let pane: Arc<dyn Pane> = Arc::new(ClientPane::new(
            &inner,
            result.tab_id,
            result.pane_id,
            result.size,
            "wakterm",
        ));

        let pane_index = match tab
            .iter_panes()
            .iter()
            .find(|p| p.pane.pane_id() == pane_id)
        {
            Some(p) => p.index,
            None => anyhow::bail!("invalid pane id {}", pane_id),
        };

        tab.split_and_insert(pane_index, split_request, Arc::clone(&pane))
            .ok();

        mux.add_pane(&pane)?;

        Ok(pane)
    }

    async fn attach(&self, window_id: Option<WindowId>) -> anyhow::Result<()> {
        if self.state() == DomainState::Attached {
            // Already attached
            return Ok(());
        }

        let domain_id = self.local_domain_id;
        let config = self.config.clone();

        let activity = mux::activity::Activity::new();
        let ui = ConnectionUI::with_params(ConnectionUIParams {
            window_id,
            ..Default::default()
        });
        ui.title("wakterm: Connecting...");

        ui.async_run_and_log_error({
            let ui = ui.clone();
            async move {
                let ui_for_connect = ui.clone();
                #[cfg(target_os = "macos")]
                let (client, panes) = {
                    let (tx, rx) = std::sync::mpsc::sync_channel(1);
                    std::thread::spawn(move || {
                        let mut cloned_ui = ui_for_connect.clone();
                        let result = (|| -> anyhow::Result<(Client, ListPanesResponse)> {
                            let client = match &config {
                                ClientDomainConfig::Unix(unix) => {
                                    let initial = true;
                                    let no_auto_start = false;
                                    Client::new_unix_domain(
                                        Some(domain_id),
                                        unix,
                                        initial,
                                        &mut cloned_ui,
                                        no_auto_start,
                                    )?
                                }
                                ClientDomainConfig::Tls(tls) => {
                                    Client::new_tls(domain_id, tls, &mut cloned_ui)?
                                }
                                ClientDomainConfig::Ssh(ssh) => {
                                    Client::new_ssh(domain_id, ssh, &mut cloned_ui)?
                                }
                            };

                            smol::block_on(async move {
                                cloned_ui.output_str("Checking server version\n");
                                client.verify_version_compat(&cloned_ui).await?;

                                cloned_ui
                                    .output_str("Version check OK!  Requesting pane list...\n");
                                let panes = client.list_panes().await?;
                                cloned_ui.output_str(&format!(
                                    "Server has {} tabs.  Attaching to local UI...\n",
                                    panes.tabs.len()
                                ));
                                Ok::<_, anyhow::Error>((client, panes))
                            })
                        })();
                        let _ = tx.send(result);
                    });
                    smol::unblock(move || rx.recv())
                        .await
                        .map_err(|err| anyhow!("attach worker failed: {}", err))??
                };

                #[cfg(not(target_os = "macos"))]
                let (client, panes) = spawn_into_new_thread(move || {
                    let mut cloned_ui = ui_for_connect.clone();
                    let client = match &config {
                        ClientDomainConfig::Unix(unix) => {
                            let initial = true;
                            let no_auto_start = false;
                            Client::new_unix_domain(
                                Some(domain_id),
                                unix,
                                initial,
                                &mut cloned_ui,
                                no_auto_start,
                            )?
                        }
                        ClientDomainConfig::Tls(tls) => {
                            Client::new_tls(domain_id, tls, &mut cloned_ui)?
                        }
                        ClientDomainConfig::Ssh(ssh) => {
                            Client::new_ssh(domain_id, ssh, &mut cloned_ui)?
                        }
                    };

                    smol::block_on(async move {
                        cloned_ui.output_str("Checking server version\n");
                        client.verify_version_compat(&cloned_ui).await?;

                        cloned_ui.output_str("Version check OK!  Requesting pane list...\n");
                        let panes = client.list_panes().await?;
                        cloned_ui.output_str(&format!(
                            "Server has {} tabs.  Attaching to local UI...\n",
                            panes.tabs.len()
                        ));
                        Ok::<_, anyhow::Error>((client, panes))
                    })
                })
                .await?;

                log::debug!(
                    "attach handshake complete for domain {}; entering finish_attach",
                    domain_id
                );
                ClientDomain::finish_attach(domain_id, client, panes, window_id).await
            }
        })
        .await
        .map_err(|e| {
            ui.output_str(&format!("Error during attach: {:#}\n", e));
            e
        })?;

        ui.output_str("Attached!\n");
        drop(activity);
        ui.close();
        Ok(())
    }

    fn detachable(&self) -> bool {
        true
    }

    fn detach(&self) -> anyhow::Result<()> {
        self.perform_detach();
        Ok(())
    }

    fn state(&self) -> DomainState {
        if self.inner.lock().unwrap().is_some() {
            DomainState::Attached
        } else {
            DomainState::Detached
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use mux::agent::{
        AgentHarness, AgentMetadata, AgentOrigin, AgentRuntimeSnapshot, AgentSnapshot,
        AgentTurnState,
    };
    use mux::client::{ClientId, ClientTabViewState, ClientViewId, ClientWindowViewState};
    use mux::renderable::StableCursorPosition;
    use mux::tab::{PaneEntry, PaneNode, SerdeUrl};
    use mux::window::WindowId;
    use mux::Mux;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Once};
    use termwiz::surface::{CursorShape, CursorVisibility};
    use wakterm_term::TerminalSize;

    struct MuxGuard;

    impl Drop for MuxGuard {
        fn drop(&mut self) {
            Mux::shutdown();
        }
    }

    lazy_static::lazy_static! {
        static ref TEST_MUX_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    }

    fn ensure_test_executor() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let _ = Box::leak(Box::new(promise::spawn::SimpleExecutor::new()));
        });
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

    fn test_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(name)
    }

    fn leaf(
        window_id: WindowId,
        tab_id: TabId,
        pane_id: PaneId,
        pane_size: TerminalSize,
        is_active_pane: bool,
    ) -> PaneNode {
        PaneNode::Leaf(PaneEntry {
            window_id,
            tab_id,
            pane_id,
            agent_metadata: None,
            title: format!("pane-{pane_id}"),
            size: pane_size,
            working_dir: Some(SerdeUrl {
                url: url::Url::from_file_path(test_path("domain-pane")).unwrap(),
            }),
            is_active_pane,
            is_zoomed_pane: false,
            workspace: "default".to_string(),
            cursor_pos: StableCursorPosition {
                x: 0,
                y: 0,
                shape: CursorShape::Default,
                visibility: CursorVisibility::Visible,
            },
            physical_top: 0,
            top_row: 0,
            left_col: 0,
            tty_name: None,
        })
    }

    fn panes_response(
        tabs: Vec<PaneNode>,
        active_tab_id: TabId,
        active_pane_id: PaneId,
    ) -> ListPanesResponse {
        ListPanesResponse {
            tab_titles: tabs
                .iter()
                .map(|node| match node {
                    PaneNode::Leaf(entry) => format!("tab-{}", entry.tab_id),
                    _ => "tab".to_string(),
                })
                .collect(),
            effective_tab_titles: tabs
                .iter()
                .map(|node| match node {
                    PaneNode::Leaf(entry) => format!("tab-{}", entry.tab_id),
                    _ => "tab".to_string(),
                })
                .collect(),
            tab_badges: tabs.iter().map(|_| AgentTabBadgeState::default()).collect(),
            agents: vec![],
            tab_rss_bytes: HashMap::new(),
            parked_tab_ids: vec![],
            tabs,
            window_titles: HashMap::from([(1, "remote-window".to_string())]),
            client_window_view_state: HashMap::from([(
                1,
                ClientWindowViewState {
                    active_tab_id: Some(active_tab_id),
                    last_active_tab_id: None,
                    tabs: HashMap::from([(
                        active_tab_id,
                        ClientTabViewState {
                            active_pane_id: Some(active_pane_id),
                        },
                    )]),
                },
            )]),
        }
    }

    fn panes_response_without_view_state(tabs: Vec<PaneNode>) -> ListPanesResponse {
        ListPanesResponse {
            tab_titles: tabs
                .iter()
                .map(|node| match node {
                    PaneNode::Leaf(entry) => format!("tab-{}", entry.tab_id),
                    _ => "tab".to_string(),
                })
                .collect(),
            effective_tab_titles: tabs
                .iter()
                .map(|node| match node {
                    PaneNode::Leaf(entry) => format!("tab-{}", entry.tab_id),
                    _ => "tab".to_string(),
                })
                .collect(),
            tab_badges: tabs.iter().map(|_| AgentTabBadgeState::default()).collect(),
            agents: vec![],
            tab_rss_bytes: HashMap::new(),
            parked_tab_ids: vec![],
            tabs,
            window_titles: HashMap::from([(1, "remote-window".to_string())]),
            client_window_view_state: HashMap::new(),
        }
    }

    fn make_dummy_client(
        local_domain_id: DomainId,
        view_name: &str,
    ) -> (Arc<ClientId>, Arc<ClientViewId>, Client) {
        let client_id = Arc::new(ClientId::new());
        let view_id = Arc::new(ClientViewId(view_name.to_string()));
        (
            client_id.clone(),
            view_id.clone(),
            Client::new_for_test(
                local_domain_id,
                client_id.as_ref().clone(),
                view_id.as_ref().clone(),
            ),
        )
    }

    fn install_client_domain(
        mux: &Arc<Mux>,
        view_name: &str,
    ) -> (
        Arc<ClientDomain>,
        Arc<ClientInner>,
        Arc<ClientId>,
        Arc<ClientViewId>,
    ) {
        let domain = Arc::new(ClientDomain::new(ClientDomainConfig::Unix(
            UnixDomain::default(),
        )));
        mux.add_domain(&(domain.clone() as Arc<dyn Domain>));
        let (client_id, view_id, client) = make_dummy_client(domain.local_domain_id, view_name);
        mux.register_client(client_id.clone(), view_id.clone());
        let inner = Arc::new(ClientInner::new(
            domain.local_domain_id,
            client,
            None,
            false,
        ));
        *domain.inner.lock().unwrap() = Some(inner.clone());
        (domain, inner, client_id, view_id)
    }

    fn apply_panes(
        mux: &Arc<Mux>,
        inner: Arc<ClientInner>,
        client_id: Arc<ClientId>,
        panes: ListPanesResponse,
    ) {
        let _identity = mux.with_identity(Some(client_id));
        ClientDomain::process_pane_list(inner, panes, 0, None).unwrap();
    }

    fn apply_panes_without_identity(
        mux: &Arc<Mux>,
        inner: Arc<ClientInner>,
        panes: ListPanesResponse,
    ) {
        let _ = mux;
        ClientDomain::process_pane_list(inner, panes, 0, None).unwrap();
    }

    #[test]
    fn remote_agent_metadata_removal_clears_the_exact_mirrored_pane() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (domain, inner, client_id, _view_id) =
            install_client_domain(&mux, "agent-metadata-change");

        apply_panes(
            &mux,
            inner.clone(),
            client_id,
            panes_response(vec![leaf(1, 101, 1001, size(120, 40), true)], 101, 1001),
        );
        let local_pane_id = inner.remote_to_local_pane_id(1001).unwrap();
        let metadata = AgentMetadata {
            agent_id: "remote-claude".to_string(),
            name: "wakterm_claude".to_string(),
            launch_cmd: "claude".to_string(),
            declared_cwd: "/code/wakterm".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: "2026-08-21T00:00:00Z".parse().unwrap(),
            repo_root: Some("/code/wakterm".to_string()),
            worktree: None,
            branch: Some("main".to_string()),
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };

        assert!(domain.process_remote_agent_metadata_change(1001, Some(&metadata)));
        assert_eq!(
            mux.agent_folder_title_for_pane(local_pane_id).as_deref(),
            Some("wakterm")
        );

        assert!(domain.process_remote_agent_metadata_change(1001, None));
        assert_eq!(mux.agent_folder_title_for_pane(local_pane_id), None);
    }

    #[test]
    fn mirrored_domains_keep_active_tabs_divergent_across_reconcile_lifecycle() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain_a, inner_a, client_a, view_a) = install_client_domain(&mux, "view-a");
        let (_domain_b, inner_b, client_b, view_b) = install_client_domain(&mux, "view-b");

        let tab_a = leaf(1, 101, 1001, size(120, 40), true);
        let tab_b = leaf(1, 102, 1002, size(120, 40), true);

        apply_panes(
            &mux,
            inner_a.clone(),
            client_a.clone(),
            panes_response(vec![tab_a.clone(), tab_b.clone()], 101, 1001),
        );
        apply_panes(
            &mux,
            inner_b.clone(),
            client_b.clone(),
            panes_response(vec![tab_a.clone(), tab_b.clone()], 102, 1002),
        );

        let local_window_a = inner_a.remote_to_local_window(1).unwrap();
        let local_window_b = inner_b.remote_to_local_window(1).unwrap();
        let local_tab_a_101 = inner_a.remote_to_local_tab_id(101).unwrap();
        let local_tab_a_102 = inner_a.remote_to_local_tab_id(102).unwrap();
        let local_tab_b_101 = inner_b.remote_to_local_tab_id(101).unwrap();
        let local_tab_b_102 = inner_b.remote_to_local_tab_id(102).unwrap();

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_a.as_ref(), local_window_a)
                .map(|tab| tab.tab_id()),
            Some(local_tab_a_101)
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(
                view_a.as_ref(),
                local_window_a,
                local_tab_a_101,
            ),
            inner_a.remote_to_local_pane_id(1001)
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_b.as_ref(), local_window_b)
                .map(|tab| tab.tab_id()),
            Some(local_tab_b_102)
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(
                view_b.as_ref(),
                local_window_b,
                local_tab_b_102,
            ),
            inner_b.remote_to_local_pane_id(1002)
        );

        apply_panes(
            &mux,
            inner_a.clone(),
            client_a.clone(),
            panes_response(vec![tab_a.clone(), tab_b.clone()], 101, 1001),
        );
        apply_panes(
            &mux,
            inner_b.clone(),
            client_b.clone(),
            panes_response(vec![tab_a.clone(), tab_b.clone()], 102, 1002),
        );

        assert_eq!(inner_a.remote_to_local_tab_id(101), Some(local_tab_a_101));
        assert_eq!(inner_a.remote_to_local_tab_id(102), Some(local_tab_a_102));
        assert_eq!(inner_b.remote_to_local_tab_id(101), Some(local_tab_b_101));
        assert_eq!(inner_b.remote_to_local_tab_id(102), Some(local_tab_b_102));

        let tab_c = leaf(1, 103, 1003, size(120, 40), true);
        apply_panes(
            &mux,
            inner_a.clone(),
            client_a.clone(),
            panes_response(vec![tab_a.clone(), tab_b.clone(), tab_c.clone()], 103, 1003),
        );
        apply_panes(
            &mux,
            inner_b.clone(),
            client_b.clone(),
            panes_response(vec![tab_a.clone(), tab_b.clone(), tab_c.clone()], 102, 1002),
        );

        let local_tab_a_103 = inner_a.remote_to_local_tab_id(103).unwrap();
        let local_tab_b_103 = inner_b.remote_to_local_tab_id(103).unwrap();
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_a.as_ref(), local_window_a)
                .map(|tab| tab.tab_id()),
            Some(local_tab_a_103)
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_b.as_ref(), local_window_b)
                .map(|tab| tab.tab_id()),
            Some(local_tab_b_102)
        );
        assert_eq!(mux.get_tab(local_tab_a_103).is_some(), true);
        assert_eq!(mux.get_tab(local_tab_b_103).is_some(), true);

        apply_panes(
            &mux,
            inner_a.clone(),
            client_a.clone(),
            panes_response(vec![tab_a.clone(), tab_c.clone()], 103, 1003),
        );
        apply_panes(
            &mux,
            inner_b.clone(),
            client_b.clone(),
            panes_response(vec![tab_a, tab_c], 101, 1001),
        );

        assert_eq!(inner_a.remote_to_local_tab_id(102), None);
        assert_eq!(inner_b.remote_to_local_tab_id(102), None);
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_a.as_ref(), local_window_a)
                .map(|tab| tab.tab_id()),
            Some(local_tab_a_103)
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_b.as_ref(), local_window_b)
                .map(|tab| tab.tab_id()),
            Some(local_tab_b_101)
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(
                view_a.as_ref(),
                local_window_a,
                local_tab_a_103,
            ),
            inner_a.remote_to_local_pane_id(1003)
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(
                view_b.as_ref(),
                local_window_b,
                local_tab_b_101,
            ),
            inner_b.remote_to_local_pane_id(1001)
        );
    }

    #[test]
    fn stale_reconcile_does_not_revert_new_local_tab_intent() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, view_id) = install_client_domain(&mux, "stale-tab-intent");
        let tab_a = leaf(1, 101, 1001, size(120, 40), true);
        let tab_b = leaf(1, 102, 1002, size(120, 40), true);
        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response(vec![tab_a.clone(), tab_b.clone()], 101, 1001),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_b = inner.remote_to_local_tab_id(102).unwrap();
        {
            let _identity = mux.with_identity(Some(client_id.clone()));
            mux.set_active_tab_for_current_identity(local_window_id, local_tab_b)
                .unwrap();
        }
        assert!(inner.active_tab_outbox.lock().unwrap().queue(1, 102, 1002));

        apply_panes(
            &mux,
            inner,
            client_id,
            panes_response(vec![tab_a, tab_b], 101, 1001),
        );

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_id.as_ref(), local_window_id)
                .map(|tab| tab.tab_id()),
            Some(local_tab_b)
        );
    }

    #[test]
    fn remote_status_refresh_does_not_reconcile_active_tab() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, view_id) =
            install_client_domain(&mux, "navigator-status-refresh");
        let tab_a = leaf(1, 101, 1001, size(120, 40), true);
        let tab_b = leaf(1, 102, 1002, size(120, 40), true);
        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response(vec![tab_a.clone(), tab_b.clone()], 101, 1001),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_b = inner.remote_to_local_tab_id(102).unwrap();
        {
            let _identity = mux.with_identity(Some(client_id));
            mux.set_active_tab_for_current_identity(local_window_id, local_tab_b)
                .unwrap();
        }

        let mut stale_status = panes_response(vec![tab_a, tab_b], 101, 1001);
        stale_status.tab_rss_bytes.insert(102, 42_000_000);
        ClientDomain::process_remote_status_snapshot(
            inner.as_ref(),
            stale_status.agents,
            stale_status.tab_rss_bytes,
        );

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_id.as_ref(), local_window_id)
                .map(|tab| tab.tab_id()),
            Some(local_tab_b)
        );
        assert_eq!(
            mux.approximate_tab_process_rss(local_tab_b),
            Some(42_000_000)
        );
    }

    #[test]
    fn codex_memory_totals_are_scoped_to_each_connection_and_replaced_on_reconnect() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (domain_a, inner_a, _, _) = install_client_domain(&mux, "memory-a");
        let (domain_b, inner_b, _, _) = install_client_domain(&mux, "memory-b");
        let snapshot = mux::codex_process_memory::CodexProcessMemory {
            sampled_at_ms: 1_777_000_000_000,
            process_count: 50,
            pss_bytes: Some(800_000_000),
        };
        let status = |memory| codec::GetPaneStatusResponse {
            sampled_at_ms: 1_777_000_000_000,
            agents: Vec::new(),
            tab_rss_bytes: HashMap::new(),
            codex_process_memory: memory,
        };
        ClientDomain::process_remote_status(&inner_a, status(Some(snapshot.clone())));
        ClientDomain::process_remote_status(&inner_b, status(Some(snapshot.clone())));
        assert_eq!(
            mux.mirrored_codex_process_memory(domain_a.local_domain_id),
            Some(snapshot.clone())
        );
        assert_eq!(
            mux.mirrored_codex_process_memory(domain_b.local_domain_id),
            Some(snapshot.clone())
        );

        domain_a.perform_detach();
        ClientDomain::process_remote_status(&inner_a, status(Some(snapshot.clone())));
        assert_eq!(
            mux.mirrored_codex_process_memory(domain_a.local_domain_id),
            None
        );
        assert_eq!(
            mux.mirrored_codex_process_memory(domain_b.local_domain_id),
            Some(snapshot.clone())
        );

        let (_, _, client) = make_dummy_client(domain_a.local_domain_id, "memory-reconnected");
        let reconnected = Arc::new(ClientInner::new(
            domain_a.local_domain_id,
            client,
            None,
            false,
        ));
        *domain_a.inner.lock().unwrap() = Some(reconnected.clone());
        let latest = mux::codex_process_memory::CodexProcessMemory {
            process_count: 51,
            ..snapshot.clone()
        };
        ClientDomain::process_remote_status(&reconnected, status(Some(latest.clone())));
        ClientDomain::process_remote_status(&inner_a, status(Some(snapshot)));
        assert_eq!(
            mux.mirrored_codex_process_memory(domain_a.local_domain_id),
            Some(latest)
        );
        ClientDomain::process_remote_status(&reconnected, status(None));
        assert_eq!(
            mux.mirrored_codex_process_memory(domain_a.local_domain_id),
            None
        );
    }

    #[test]
    fn remote_status_snapshot_survives_reconcile_and_replaces_only_its_domain() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, _view_id) =
            install_client_domain(&mux, "atomic-status-refresh");
        let tab = leaf(1, 101, 1001, size(120, 40), true);
        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response(vec![tab], 101, 1001),
        );

        let metadata = AgentMetadata {
            agent_id: "detected-pane-1001".to_string(),
            name: "project_codex".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/code/project".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: "2026-08-27T12:00:00Z".parse().unwrap(),
            repo_root: Some("/code/project".to_string()),
            worktree: None,
            branch: Some("main".to_string()),
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        let remote_agent = AgentSnapshot {
            metadata,
            runtime,
            pane_id: 1001,
            tab_id: 101,
            window_id: 1,
            workspace: "default".to_string(),
            domain_id: 99,
            origin: AgentOrigin::Detected,
            detection_source: None,
            needs_attention: false,
        };

        ClientDomain::process_remote_status_snapshot(
            inner.as_ref(),
            vec![remote_agent.clone()],
            HashMap::new(),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_id = inner.remote_to_local_tab_id(101).unwrap();
        let local_pane_id = inner.remote_to_local_pane_id(1001).unwrap();
        assert!(mux.get_agent_metadata_for_pane(local_pane_id).is_none());
        assert_eq!(
            mux.visible_harness_icons_for_tab(local_tab_id, None),
            vec![AgentHarness::Codex]
        );

        apply_panes(
            &mux,
            inner.clone(),
            client_id,
            panes_response(vec![leaf(1, 101, 1001, size(120, 40), true)], 101, 1001),
        );
        assert_eq!(
            mux.visible_harness_icons_for_tab(local_tab_id, None),
            vec![AgentHarness::Codex]
        );

        let mut other_domain_agent = mux
            .mirrored_agent_snapshots_for_window(local_window_id)
            .into_iter()
            .next()
            .unwrap();
        other_domain_agent.pane_id = local_pane_id + 10_000;
        other_domain_agent.domain_id = inner.local_domain_id + 10_000;
        mux.set_mirrored_agent_snapshot(
            other_domain_agent.pane_id,
            Some(other_domain_agent.clone()),
        );

        ClientDomain::process_remote_status_snapshot(
            inner.as_ref(),
            vec![remote_agent],
            HashMap::new(),
        );

        let mirrored = mux.mirrored_agent_snapshots_for_window(local_window_id);
        assert_eq!(mirrored.len(), 2);
        assert!(mirrored.iter().any(|agent| agent.pane_id == local_pane_id));
        assert!(mirrored
            .iter()
            .any(|agent| agent.pane_id == other_domain_agent.pane_id));
        assert_eq!(
            mux.visible_harness_icons_for_tab(local_tab_id, None),
            vec![AgentHarness::Codex]
        );

        ClientDomain::process_remote_status_snapshot(inner.as_ref(), Vec::new(), HashMap::new());
        let mirrored = mux.mirrored_agent_snapshots_for_window(local_window_id);
        assert_eq!(mirrored, vec![other_domain_agent]);
    }

    #[test]
    fn reconcile_discards_intent_for_a_removed_remote_tab() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, view_id) =
            install_client_domain(&mux, "removed-tab-intent");
        let tab_a = leaf(1, 101, 1001, size(120, 40), true);
        let tab_b = leaf(1, 102, 1002, size(120, 40), true);
        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response(vec![tab_a.clone(), tab_b], 101, 1001),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_b = inner.remote_to_local_tab_id(102).unwrap();
        {
            let _identity = mux.with_identity(Some(client_id.clone()));
            mux.set_active_tab_for_current_identity(local_window_id, local_tab_b)
                .unwrap();
        }
        assert!(inner.active_tab_outbox.lock().unwrap().queue(1, 102, 1002));

        apply_panes(
            &mux,
            inner.clone(),
            client_id,
            panes_response(vec![tab_a], 101, 1001),
        );

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_id.as_ref(), local_window_id)
                .and_then(|tab| inner.local_to_remote_tab(tab.tab_id())),
            Some(101)
        );
        assert!(!inner
            .active_tab_outbox
            .lock()
            .unwrap()
            .windows
            .contains_key(&1));
    }

    #[test]
    fn first_reconcile_seeds_usable_active_pane_for_current_identity() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, _view_id) = install_client_domain(&mux, "focus-view");

        let tab_a = leaf(1, 101, 1001, size(120, 40), true);
        let tab_b = leaf(1, 102, 1002, size(120, 40), true);

        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response(vec![tab_a, tab_b], 102, 1002),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_id = inner.remote_to_local_tab_id(102).unwrap();
        let local_pane_id = inner.remote_to_local_pane_id(1002).unwrap();

        let _identity = mux.with_identity(Some(client_id));
        assert_eq!(
            mux.get_active_tab_for_window_for_current_identity(local_window_id)
                .map(|tab| tab.tab_id()),
            Some(local_tab_id)
        );
        assert_eq!(
            mux.get_active_pane_for_window_for_current_identity(local_window_id)
                .map(|pane| pane.pane_id()),
            Some(local_pane_id)
        );
    }

    #[test]
    fn no_op_reconcile_does_not_suppress_next_user_focus_advice() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, _view_id) = install_client_domain(&mux, "no-op-focus-seed");
        let tab = leaf(1, 101, 1001, size(120, 40), true);

        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response(vec![tab.clone()], 101, 1001),
        );
        apply_panes(
            &mux,
            inner.clone(),
            client_id,
            panes_response(vec![tab], 101, 1001),
        );

        assert_eq!(*inner.focused_remote_pane_id.lock().unwrap(), None);
        let local_pane_id = inner.remote_to_local_pane_id(1001).unwrap();
        mux.get_pane(local_pane_id).unwrap().focus_changed(true);
        assert_eq!(*inner.focused_remote_pane_id.lock().unwrap(), Some(1001));
    }

    #[test]
    fn first_reconcile_without_view_state_seeds_fallback_active_pane() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, _view_id) = install_client_domain(&mux, "fallback-view");

        let tab_a = leaf(1, 101, 1001, size(120, 40), false);
        let tab_b = leaf(1, 102, 1002, size(120, 40), false);

        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response_without_view_state(vec![tab_a, tab_b]),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_id = inner.remote_to_local_tab_id(101).unwrap();
        let local_pane_id = inner.remote_to_local_pane_id(1001).unwrap();

        let _identity = mux.with_identity(Some(client_id));
        assert_eq!(
            mux.get_active_tab_for_window_for_current_identity(local_window_id)
                .map(|tab| tab.tab_id()),
            Some(local_tab_id)
        );
        assert_eq!(
            mux.get_active_pane_for_window_for_current_identity(local_window_id)
                .map(|pane| pane.pane_id()),
            Some(local_pane_id)
        );
    }

    #[test]
    fn first_reconcile_without_active_identity_uses_registered_client_focus() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, _view_id) =
            install_client_domain(&mux, "implicit-focus-view");

        let tab = leaf(1, 101, 1001, size(120, 40), false);
        apply_panes_without_identity(
            &mux,
            inner.clone(),
            panes_response_without_view_state(vec![tab]),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_id = inner.remote_to_local_tab_id(101).unwrap();
        let local_pane_id = inner.remote_to_local_pane_id(1001).unwrap();

        let _identity = mux.with_identity(Some(client_id.clone()));
        assert_eq!(
            mux.get_active_tab_for_window_for_current_identity(local_window_id)
                .map(|tab| tab.tab_id()),
            Some(local_tab_id)
        );
        assert_eq!(
            mux.get_active_pane_for_window_for_current_identity(local_window_id)
                .map(|pane| pane.pane_id()),
            Some(local_pane_id)
        );
    }

    #[test]
    fn first_reconcile_without_active_identity_prefers_matching_view_identity() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, _client_id, view_id) =
            install_client_domain(&mux, "matching-view-focus");
        let (other_client_id, other_view_id, _other_client) =
            make_dummy_client(inner.local_domain_id, "other-view-focus");
        mux.register_client(other_client_id, other_view_id.clone());

        let tab_a = leaf(1, 101, 1001, size(120, 40), true);
        let tab_b = leaf(1, 102, 1002, size(120, 40), true);
        apply_panes_without_identity(
            &mux,
            inner.clone(),
            panes_response(vec![tab_a, tab_b], 102, 1002),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_id = inner.remote_to_local_tab_id(102).unwrap();
        let local_pane_id = inner.remote_to_local_pane_id(1002).unwrap();

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_id.as_ref(), local_window_id)
                .map(|tab| tab.tab_id()),
            Some(local_tab_id)
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(
                view_id.as_ref(),
                local_window_id,
                local_tab_id,
            ),
            Some(local_pane_id)
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(other_view_id.as_ref(), local_window_id)
                .map(|tab| tab.tab_id()),
            None
        );
    }

    #[test]
    fn reconnect_reorders_tabs_to_match_remote_window_order() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, _view_id) = install_client_domain(&mux, "order-view");

        let tab_a = leaf(1, 101, 1001, size(120, 40), false);
        let tab_b = leaf(1, 102, 1002, size(120, 40), false);
        let tab_c = leaf(1, 103, 1003, size(120, 40), false);

        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response_without_view_state(vec![tab_a.clone(), tab_b.clone(), tab_c.clone()]),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_a = inner.remote_to_local_tab_id(101).unwrap();
        let local_tab_b = inner.remote_to_local_tab_id(102).unwrap();
        let local_tab_c = inner.remote_to_local_tab_id(103).unwrap();

        assert_eq!(
            mux.get_window(local_window_id)
                .unwrap()
                .iter()
                .map(|tab| tab.tab_id())
                .collect::<Vec<_>>(),
            vec![local_tab_a, local_tab_b, local_tab_c]
        );

        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response_without_view_state(vec![tab_c, tab_a, tab_b]),
        );

        assert_eq!(
            mux.get_window(local_window_id)
                .unwrap()
                .iter()
                .map(|tab| tab.tab_id())
                .collect::<Vec<_>>(),
            vec![local_tab_c, local_tab_a, local_tab_b]
        );
    }

    #[test]
    fn tab_order_translation_filters_other_tabs_and_remote_apply_does_not_echo() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (domain, inner, client_id, _view_id) =
            install_client_domain(&mux, "tab-order-translation");
        let tab_a = leaf(1, 101, 1001, size(120, 40), false);
        let tab_b = leaf(1, 102, 1002, size(120, 40), false);
        apply_panes(
            &mux,
            inner.clone(),
            client_id,
            panes_response_without_view_state(vec![tab_a, tab_b]),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_a = inner.remote_to_local_tab_id(101).unwrap();
        let local_tab_b = inner.remote_to_local_tab_id(102).unwrap();
        let unrelated = Arc::new(Tab::new(&size(120, 40)));
        mux.add_tab_no_panes(&unrelated);
        mux.get_window_mut(local_window_id)
            .unwrap()
            .insert(1, &unrelated);

        let translated = inner
            .translate_local_tab_order(
                local_window_id,
                &[unrelated.tab_id(), local_tab_b, local_tab_a],
            )
            .unwrap()
            .unwrap();
        assert_eq!(translated.window_id, 1);
        assert_eq!(translated.tab_ids, vec![102, 101]);
        assert!(inner
            .translate_local_tab_order(local_window_id, &[unrelated.tab_id(), local_tab_a])
            .is_err());

        let echoes = Arc::new(AtomicUsize::new(0));
        let echoes_for_subscription = echoes.clone();
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::TabOrderChanged { .. }) {
                echoes_for_subscription.fetch_add(1, Ordering::Relaxed);
            }
            true
        });

        assert!(domain.process_remote_tab_order(1, &[102, 101]).unwrap());
        assert_eq!(
            mux.get_window(local_window_id)
                .unwrap()
                .iter()
                .map(|tab| tab.tab_id())
                .collect::<Vec<_>>(),
            vec![local_tab_b, unrelated.tab_id(), local_tab_a]
        );
        assert_eq!(echoes.load(Ordering::Relaxed), 0);
        assert!(domain.process_remote_tab_order(1, &[101]).is_err());
    }

    /// Answers the test client's requests as a server would whose only
    /// tab is 120x40, refusing the first `refusals` tab resizes, and
    /// returns the sizes each resize asked for.
    fn serve_resizes(
        executor: &promise::spawn::SimpleExecutor,
        requests: &smol::channel::Receiver<crate::client::ReaderMessage>,
        refusals: &mut usize,
    ) -> Vec<Vec<(PaneId, TerminalSize)>> {
        let mut resizes = Vec::new();
        loop {
            while executor.tick_timeout(std::time::Duration::ZERO).unwrap() {}
            let Ok(message) = requests.try_recv() else {
                return resizes;
            };
            let crate::client::ReaderMessage::SendPdu { pdu, promise } = message else {
                continue;
            };
            let reply = match pdu {
                codec::Pdu::ResizeTab(request) => {
                    resizes.push(request.pane_sizes);
                    if *refusals > 0 {
                        *refusals -= 1;
                        Err(anyhow!("resize_tab must size each pane once"))
                    } else {
                        Ok(codec::Pdu::UnitResponse(codec::UnitResponse {}))
                    }
                }
                codec::Pdu::ListPanes(_) => Ok(codec::Pdu::ListPanesResponse(panes_response(
                    vec![leaf(1, 101, 1001, size(120, 40), true)],
                    101,
                    1001,
                ))),
                codec::Pdu::GetPaneStatus(_) => Ok(codec::Pdu::GetPaneStatusResponse(
                    codec::GetPaneStatusResponse {
                        sampled_at_ms: 0,
                        agents: Vec::new(),
                        tab_rss_bytes: HashMap::new(),
                        codex_process_memory: None,
                    },
                )),
                _ => Err(anyhow!("not served by this test")),
            };
            promise.try_send(reply).ok();
        }
    }

    #[test]
    fn a_refused_tab_resize_is_sent_once_more_after_a_resync() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (_window_id, tab_id, requests) = mirrored_window_with_requests(&mux);
        let cells = |sizes: &[Vec<(PaneId, TerminalSize)>]| {
            sizes
                .iter()
                .map(|panes| {
                    panes
                        .iter()
                        .map(|(_, s)| (s.cols, s.rows))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        serve_resizes(&executor, &requests, &mut 0);

        // Refused once: the client resyncs, which puts the server's 120x40
        // back in the mirror, then asks for its own size again.
        mux.get_tab(tab_id).unwrap().resize(size(100, 30));
        let sent = serve_resizes(&executor, &requests, &mut 1);
        assert_eq!(cells(&sent), [vec![(100, 30)], vec![(100, 30)]]);
        assert_eq!(mux.get_tab(tab_id).unwrap().get_size().cols, 100);

        // Refused again after its retry: it stops at the server's size
        // rather than asking forever.
        mux.get_tab(tab_id).unwrap().resize(size(90, 30));
        let sent = serve_resizes(&executor, &requests, &mut 2);
        assert_eq!(cells(&sent), [vec![(90, 30)], vec![(90, 30)]]);
        assert_eq!(mux.get_tab(tab_id).unwrap().get_size().cols, 120);

        // An accepted resize makes the next refusal worth a retry again.
        mux.get_tab(tab_id).unwrap().resize(size(80, 30));
        let sent = serve_resizes(&executor, &requests, &mut 0);
        assert_eq!(cells(&sent), [vec![(80, 30)]]);
        mux.get_tab(tab_id).unwrap().resize(size(70, 30));
        let sent = serve_resizes(&executor, &requests, &mut 1);
        assert_eq!(cells(&sent), [vec![(70, 30)], vec![(70, 30)]]);
    }

    #[test]
    fn window_size_outbox_keeps_only_the_newest_size_while_one_is_in_flight() {
        let size = |cols: usize| TerminalSize {
            rows: 40,
            cols,
            pixel_width: cols * 8,
            pixel_height: 720,
            dpi: 96,
        };
        let mut outbox = WindowSizeOutbox::default();
        assert!(outbox.queue(1, size(80), false));
        assert_eq!(outbox.take_next_or_finish(1), Some((size(80), false)));
        // While that size is in flight, only the newest is kept, per window.
        assert!(!outbox.queue(1, size(90), false));
        assert!(!outbox.queue(1, size(100), false));
        assert!(outbox.queue(2, size(70), false));
        assert_eq!(outbox.take_next_or_finish(1), Some((size(100), false)));
        assert_eq!(outbox.take_next_or_finish(1), None);
        // Once nothing is in flight, the next size starts a sender.
        assert!(outbox.queue(1, size(110), false));
        assert_eq!(outbox.take_next_or_finish(1), Some((size(110), false)));
        assert_eq!(outbox.take_next_or_finish(1), None);
    }

    #[test]
    fn window_size_outbox_keeps_in_use_and_drops_a_size_the_server_has() {
        let size = |cols: usize| TerminalSize {
            rows: 40,
            cols,
            pixel_width: cols * 8,
            pixel_height: 720,
            dpi: 96,
        };
        let mut outbox = WindowSizeOutbox::default();
        assert!(outbox.queue(1, size(80), false));
        assert_eq!(outbox.take_next_or_finish(1), Some((size(80), false)));
        assert_eq!(outbox.take_next_or_finish(1), None);
        // The size the server has, reported again without use, as for each
        // tab that arrives, is not sent.
        assert!(!outbox.queue(1, size(80), false));
        assert_eq!(outbox.take_next_or_finish(1), None);
        // Use is always sent, and a later report merged into it keeps it.
        assert!(outbox.queue(1, size(80), true));
        assert!(!outbox.queue(1, size(90), false));
        assert_eq!(outbox.take_next_or_finish(1), Some((size(90), true)));
        assert_eq!(outbox.take_next_or_finish(1), None);
        // A server reached again has none of the sizes sent before.
        outbox.forget_sent();
        assert!(outbox.queue(1, size(90), false));
        assert_eq!(outbox.take_next_or_finish(1), Some((size(90), false)));
        // A size that failed to send is sent again.
        outbox.send_failed(1, size(90));
        assert_eq!(outbox.take_next_or_finish(1), None);
        assert!(outbox.queue(1, size(90), false));
        assert_eq!(outbox.take_next_or_finish(1), Some((size(90), false)));
        // A window no longer shown is forgotten.
        outbox.retain(|window_id| window_id != 1);
        assert!(outbox.windows.is_empty());
    }

    #[test]
    fn resize_tab_outbox_keeps_only_the_newest_sizes_while_one_is_in_flight() {
        let mut outbox = ResizeTabOutbox::default();
        assert!(outbox.queue(7, 17, vec![(70, size(80, 24))]));
        assert_eq!(
            outbox.take_next_or_finish(7),
            Some(vec![(70, size(80, 24))])
        );

        // A drag queues many sizes while the first is in flight; the next
        // request carries the last of them, and tabs do not wait on each
        // other.
        for cols in 81..=120 {
            assert!(!outbox.queue(7, 17, vec![(70, size(cols, 24))]));
        }
        assert!(outbox.queue(8, 18, vec![(80, size(100, 30))]));
        assert_eq!(
            outbox.take_next_or_finish(7),
            Some(vec![(70, size(120, 24))])
        );
        assert_eq!(outbox.take_next_or_finish(7), None);
        assert!(outbox.queue(7, 17, vec![(70, size(90, 24))]));

        // A failed send leaves nothing in flight.
        outbox.abort(8);
        assert!(outbox.queue(8, 18, vec![(80, size(90, 30))]));
    }

    #[test]
    fn tab_order_outbox_keeps_latest_state_while_a_request_is_in_flight() {
        let mut outbox = TabOrderOutbox::default();
        assert!(outbox.queue(7, vec![1, 2, 3]));
        assert_eq!(outbox.take_next_or_finish(7), Some(vec![1, 2, 3]));

        assert!(!outbox.queue(7, vec![3, 2, 1]));
        assert!(!outbox.queue(7, vec![2, 3, 1]));
        assert_eq!(outbox.take_next_or_finish(7), Some(vec![2, 3, 1]));
        assert_eq!(outbox.take_next_or_finish(7), None);

        assert!(outbox.queue(7, vec![3, 1, 2]));
    }

    #[test]
    fn parked_tab_translation_filters_other_domains_and_remote_apply_does_not_echo() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (domain, inner, client_id, _view_id) =
            install_client_domain(&mux, "parked-tab-translation");
        let tab_a = leaf(1, 101, 1001, size(120, 40), false);
        let tab_b = leaf(1, 102, 1002, size(120, 40), false);
        apply_panes(
            &mux,
            inner.clone(),
            client_id,
            panes_response_without_view_state(vec![tab_a, tab_b]),
        );
        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_a = inner.remote_to_local_tab_id(101).unwrap();
        let local_tab_b = inner.remote_to_local_tab_id(102).unwrap();
        let unrelated = Arc::new(Tab::new(&size(120, 40)));
        mux.add_tab_no_panes(&unrelated);
        mux.get_window_mut(local_window_id)
            .unwrap()
            .insert(1, &unrelated);

        let translated = inner
            .translate_local_parked_tabs(
                local_window_id,
                &[local_tab_a, unrelated.tab_id(), local_tab_b],
                &[local_tab_b],
            )
            .unwrap()
            .unwrap();
        assert_eq!(translated.tab_ids, vec![101, 102]);
        assert_eq!(translated.parked_tab_ids, vec![102]);

        let echoes = Arc::new(AtomicUsize::new(0));
        let echoes_for_subscription = echoes.clone();
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::ParkedTabsChanged { .. }) {
                echoes_for_subscription.fetch_add(1, Ordering::Relaxed);
            }
            true
        });
        assert!(domain
            .process_remote_parked_tabs(1, &[101, 102], &[102])
            .unwrap());
        let window = mux.get_window(local_window_id).unwrap();
        assert!(window.is_tab_parked(local_tab_b));
        assert!(!window.is_tab_parked(local_tab_a));
        assert!(!window.is_tab_parked(unrelated.tab_id()));
        assert_eq!(echoes.load(Ordering::Relaxed), 0);
        assert!(domain.process_remote_parked_tabs(1, &[101], &[]).is_err());
    }

    #[test]
    fn parked_tab_outbox_keeps_latest_state_while_a_request_is_in_flight() {
        let mut outbox = ParkedTabsOutbox::default();
        let intent = |parked_tab_ids| ParkedTabsIntent {
            tab_ids: vec![1, 2, 3],
            parked_tab_ids,
        };
        assert!(outbox.queue(7, intent(vec![2])));
        assert_eq!(
            outbox.take_next_or_finish(7).unwrap().parked_tab_ids,
            vec![2]
        );
        assert!(!outbox.queue(7, intent(vec![2, 3])));
        assert!(!outbox.queue(7, intent(vec![3])));
        assert_eq!(
            outbox.take_next_or_finish(7).unwrap().parked_tab_ids,
            vec![3]
        );
        assert!(outbox.take_next_or_finish(7).is_none());
    }

    #[test]
    fn mirrored_agent_snapshot_skips_parked_tabs_until_unparked_for_attention_navigation() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (_domain, inner, client_id, _view_id) =
            install_client_domain(&mux, "mirrored-attention");

        let metadata = AgentMetadata {
            agent_id: "remote-codex".to_string(),
            name: "reviewer".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/code/reviewer".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: "2026-08-20T12:00:00Z".parse().unwrap(),
            repo_root: Some("/code/reviewer".to_string()),
            worktree: None,
            branch: Some("main".to_string()),
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.turn_state = AgentTurnState::WaitingOnUser;
        runtime.last_turn_completed_at = Some("2026-08-20T12:01:00Z".parse().unwrap());

        let tab_a = leaf(1, 101, 1001, size(120, 40), true);
        let tab_b = leaf(1, 102, 1002, size(120, 40), true);
        let mut response = panes_response(vec![tab_a, tab_b], 101, 1001);
        response.parked_tab_ids = vec![102];
        response.tab_badges[1] = AgentTabBadgeState {
            waiting_on_user: true,
            needs_attention: true,
        };
        let agent = AgentSnapshot {
            metadata,
            runtime,
            pane_id: 1002,
            tab_id: 102,
            window_id: 1,
            workspace: "default".to_string(),
            domain_id: 9,
            origin: AgentOrigin::Adopted,
            detection_source: None,
            needs_attention: true,
        };
        apply_panes(&mux, inner.clone(), client_id.clone(), response);
        ClientDomain::process_remote_status_snapshot(
            inner.as_ref(),
            vec![agent],
            HashMap::from([(102, 1_234_567)]),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_id = inner.remote_to_local_tab_id(102).unwrap();
        let local_pane_id = inner.remote_to_local_pane_id(1002).unwrap();
        let mirrored = mux.mirrored_agent_snapshots_for_window(local_window_id);
        assert_eq!(mirrored.len(), 1);
        assert_eq!(mirrored[0].pane_id, local_pane_id);
        assert_eq!(mirrored[0].tab_id, local_tab_id);
        assert!(mirrored[0].needs_attention);
        assert_eq!(
            mux.visible_harness_icons_for_tab(local_tab_id, None),
            vec![AgentHarness::Codex]
        );
        assert_eq!(
            mux.agent_folder_title_for_pane(local_pane_id).as_deref(),
            Some("reviewer")
        );
        assert_eq!(
            mux.approximate_tab_process_rss(local_tab_id),
            Some(1_234_567)
        );
        assert!(mux
            .get_window(local_window_id)
            .unwrap()
            .is_tab_parked(local_tab_id));

        let _identity = mux.with_identity(Some(client_id));
        assert_eq!(
            mux.activate_next_agent_needing_attention(local_window_id)
                .unwrap(),
            None
        );
        assert!(mux
            .get_window(local_window_id)
            .unwrap()
            .is_tab_parked(local_tab_id));

        mux.set_tab_parked(local_window_id, local_tab_id, false)
            .unwrap();
        assert_eq!(
            mux.activate_next_agent_needing_attention(local_window_id)
                .unwrap(),
            Some((local_tab_id, local_pane_id))
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_current_identity(local_window_id)
                .map(|tab| tab.tab_id()),
            Some(local_tab_id)
        );
    }

    #[test]
    fn a_snapshot_requested_after_the_acknowledgement_settles_the_active_tab() {
        let mut outbox = ActiveTabOutbox::default();
        let before = outbox.snapshot_requested();
        assert!(outbox.queue(7, 102, 1002));
        let intent = outbox.take_next_or_finish(7).unwrap();
        assert!(outbox.acknowledge(7, intent.generation));
        assert_eq!(outbox.take_next_or_finish(7), None);
        // An older snapshot still shows the tab before the switch.
        assert_eq!(
            outbox.reconcile(7, 101, Some(1001), before),
            (102, Some(1002))
        );
        // A later one reflects the switch, and anything since, such as a
        // tab another client of this view activated.
        let after = outbox.snapshot_requested();
        assert_eq!(
            outbox.reconcile(7, 103, Some(1003), after),
            (103, Some(1003))
        );
        assert_eq!(
            outbox.reconcile(7, 101, Some(1001), before),
            (101, Some(1001))
        );
    }

    #[test]
    fn active_tab_outbox_keeps_latest_intent_until_fresh_snapshot_confirms_it() {
        let mut outbox = ActiveTabOutbox::default();
        assert!(outbox.queue(7, 101, 1001));
        let first = outbox.take_next_or_finish(7).unwrap();

        assert!(!outbox.queue(7, 102, 1002));
        assert!(!outbox.acknowledge(7, first.generation));
        let latest = outbox.take_next_or_finish(7).unwrap();
        assert_eq!((latest.tab_id, latest.pane_id), (102, 1002));
        assert!(outbox.acknowledge(7, latest.generation));
        assert_eq!(outbox.take_next_or_finish(7), None);

        // A snapshot requested before the acknowledgement may predate the
        // switch; the one that shows it settles the intent.
        assert_eq!(outbox.reconcile(7, 101, Some(1001), 0), (102, Some(1002)));
        assert_eq!(outbox.reconcile(7, 102, Some(1002), 0), (102, Some(1002)));
        assert!(outbox.queue(7, 103, 1003));
        let aborted = outbox.abort(7).unwrap();
        assert_eq!((aborted.tab_id, aborted.pane_id), (103, 1003));
        assert!(outbox.queue(7, 104, 1004));
        assert!(!outbox.acknowledge(7, aborted.generation));
    }

    #[test]
    fn first_reconcile_ignores_non_matching_active_identity() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, view_id) = install_client_domain(&mux, "target-view-focus");
        let (other_client_id, other_view_id, _other_client) =
            make_dummy_client(inner.local_domain_id, "other-active-view");
        mux.register_client(other_client_id.clone(), other_view_id.clone());

        let _identity = mux.with_identity(Some(other_client_id));
        let tab_a = leaf(1, 101, 1001, size(120, 40), true);
        let tab_b = leaf(1, 102, 1002, size(120, 40), true);
        ClientDomain::process_pane_list(
            inner.clone(),
            panes_response(vec![tab_a, tab_b], 102, 1002),
            0,
            None,
        )
        .unwrap();

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let local_tab_id = inner.remote_to_local_tab_id(102).unwrap();
        let local_pane_id = inner.remote_to_local_pane_id(1002).unwrap();

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_id.as_ref(), local_window_id)
                .map(|tab| tab.tab_id()),
            Some(local_tab_id)
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(
                view_id.as_ref(),
                local_window_id,
                local_tab_id,
            ),
            Some(local_pane_id)
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(other_view_id.as_ref(), local_window_id)
                .map(|tab| tab.tab_id()),
            None
        );

        let _identity = mux.with_identity(Some(client_id));
        assert_eq!(
            mux.get_active_tab_for_window_for_current_identity(local_window_id)
                .map(|tab| tab.tab_id()),
            Some(local_tab_id)
        );
    }

    #[test]
    fn spawn_target_for_window_uses_active_client_pane_when_present() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, _view_id) = install_client_domain(&mux, "spawn-source");

        let tab = leaf(1, 101, 1001, size(120, 40), true);
        apply_panes(
            &mux,
            inner.clone(),
            client_id.clone(),
            panes_response(vec![tab], 101, 1001),
        );

        let local_window_id = inner.remote_to_local_window(1).unwrap();
        let _identity = mux.with_identity(Some(client_id));
        let target = ClientDomain::spawn_target_for_window(&mux, inner.as_ref(), local_window_id);

        assert_eq!(target, (Some(1), Some(1001)));
    }

    #[test]
    fn spawn_target_for_window_falls_back_to_new_remote_window_without_client_pane() {
        let _test_lock = TEST_MUX_LOCK.lock();
        ensure_test_executor();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;

        let (_domain, inner, client_id, _view_id) = install_client_domain(&mux, "spawn-empty");
        let local_window_id = *mux.new_empty_window(Some("default".to_string()), None);

        let _identity = mux.with_identity(Some(client_id));
        let target = ClientDomain::spawn_target_for_window(&mux, inner.as_ref(), local_window_id);

        assert_eq!(target, (None, None));
    }

    /// Installs a client domain mirroring remote window 1, whose tab 101
    /// holds pane 1001, and returns the local window and tab and the
    /// receiver of every request the client sends.
    fn mirrored_window_with_requests(
        mux: &Arc<Mux>,
    ) -> (
        WindowId,
        TabId,
        smol::channel::Receiver<crate::client::ReaderMessage>,
    ) {
        let domain = Arc::new(ClientDomain::new(ClientDomainConfig::Unix(
            UnixDomain::default(),
        )));
        mux.add_domain(&(domain.clone() as Arc<dyn Domain>));
        let client_id = Arc::new(ClientId::new());
        let view_id = Arc::new(ClientViewId("titles".to_string()));
        let (client, requests) = Client::new_for_test_with_requests(
            domain.local_domain_id,
            client_id.as_ref().clone(),
            view_id.as_ref().clone(),
        );
        mux.register_client(client_id.clone(), view_id);
        let inner = Arc::new(ClientInner::new(
            domain.local_domain_id,
            client,
            None,
            false,
        ));
        *domain.inner.lock().unwrap() = Some(inner.clone());
        apply_panes(
            mux,
            inner.clone(),
            client_id,
            panes_response(vec![leaf(1, 101, 1001, size(120, 40), true)], 101, 1001),
        );
        (
            inner.remote_to_local_window(1).unwrap(),
            inner.remote_to_local_tab_id(101).unwrap(),
            requests,
        )
    }

    /// Runs the spawned work and returns the title and workspace requests
    /// the client sent since the last call.
    fn sent_title_requests(
        executor: &promise::spawn::SimpleExecutor,
        requests: &smol::channel::Receiver<crate::client::ReaderMessage>,
    ) -> Vec<codec::Pdu> {
        let run_until_idle = || while executor.tick_timeout(std::time::Duration::ZERO).unwrap() {};
        run_until_idle();
        let sent = std::iter::from_fn(|| requests.try_recv().ok())
            .filter_map(|message| message.into_request())
            .filter(|pdu| {
                matches!(
                    pdu,
                    codec::Pdu::TabTitleChanged(_)
                        | codec::Pdu::WindowTitleChanged(_)
                        | codec::Pdu::SetWindowWorkspace(_)
                        | codec::Pdu::RenameWorkspace(_)
                )
            })
            .collect();
        run_until_idle();
        sent
    }

    #[test]
    fn title_notifications_send_nothing_to_the_server() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (window_id, tab_id, requests) = mirrored_window_with_requests(&mux);
        sent_title_requests(&executor, &requests);

        // Badge changes and titles the server sent, as the mux reports them.
        mux.notify(MuxNotification::TabTitleChanged {
            tab_id,
            title: "review".to_string(),
        });
        mux.notify(MuxNotification::WindowTitleChanged {
            window_id,
            title: "work".to_string(),
        });
        mux.get_tab(tab_id).unwrap().set_title_from_remote("review");
        mux.get_window_mut(window_id)
            .unwrap()
            .set_title_from_remote("work");

        // Long enough for a send held back to coalesce renames to go out.
        while executor
            .tick_timeout(std::time::Duration::from_millis(1500))
            .unwrap()
        {}
        assert_eq!(sent_title_requests(&executor, &requests), vec![]);
    }

    #[test]
    fn a_user_rename_of_a_mirrored_tab_reaches_the_server_once() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (_window_id, tab_id, requests) = mirrored_window_with_requests(&mux);
        sent_title_requests(&executor, &requests);

        mux.set_tab_title_by_user(tab_id, "review").unwrap();

        assert_eq!(
            sent_title_requests(&executor, &requests),
            vec![codec::Pdu::TabTitleChanged(codec::TabTitleChanged {
                tab_id: 101,
                title: "review".to_string(),
                badge: AgentTabBadgeState::default(),
            })]
        );
        assert_eq!(mux.get_tab(tab_id).unwrap().get_title(), "review");
    }

    #[test]
    fn a_user_rename_of_a_mirrored_window_reaches_the_server_once() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (window_id, _tab_id, requests) = mirrored_window_with_requests(&mux);
        sent_title_requests(&executor, &requests);

        // Renamed twice in quick succession, each title is sent once and in
        // order, so the server ends with the latest.
        mux.set_window_title_by_user(window_id, "first").unwrap();
        mux.set_window_title_by_user(window_id, "work").unwrap();

        let sent = |title: &str| {
            codec::Pdu::WindowTitleChanged(codec::WindowTitleChanged {
                window_id: 1,
                title: title.to_string(),
            })
        };
        assert_eq!(
            sent_title_requests(&executor, &requests),
            vec![sent("first"), sent("work")]
        );
        assert_eq!(mux.get_window(window_id).unwrap().get_title(), "work");
    }

    #[test]
    fn workspace_changes_from_the_server_send_nothing_back() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (window_id, _tab_id, requests) = mirrored_window_with_requests(&mux);
        sent_title_requests(&executor, &requests);

        // As the client applies the server's WindowWorkspaceChanged and
        // RenameWorkspace.
        mux.get_window_mut(window_id)
            .unwrap()
            .set_workspace("remote");
        mux.rename_workspace("remote", "renamed");

        assert_eq!(sent_title_requests(&executor, &requests), vec![]);
        assert_eq!(
            mux.get_window(window_id).unwrap().get_workspace(),
            "renamed"
        );
    }

    #[test]
    fn a_user_workspace_change_reaches_the_server_once() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = MuxGuard;
        let (window_id, _tab_id, requests) = mirrored_window_with_requests(&mux);
        sent_title_requests(&executor, &requests);

        mux.set_window_workspace_by_user(window_id, "work").unwrap();
        assert_eq!(
            sent_title_requests(&executor, &requests),
            vec![codec::Pdu::SetWindowWorkspace(codec::SetWindowWorkspace {
                window_id: 1,
                workspace: "work".to_string(),
            })]
        );

        // The rename goes out once, without a move for each of its windows.
        mux.rename_workspace_by_user("work", "review");
        assert_eq!(
            sent_title_requests(&executor, &requests),
            vec![codec::Pdu::RenameWorkspace(codec::RenameWorkspace {
                old_workspace: "work".to_string(),
                new_workspace: "review".to_string(),
            })]
        );
        assert_eq!(mux.get_window(window_id).unwrap().get_workspace(), "review");

        // A workspace no window is in has nothing to rename.
        mux.rename_workspace_by_user("work", "other");
        assert_eq!(sent_title_requests(&executor, &requests), vec![]);
    }
}
