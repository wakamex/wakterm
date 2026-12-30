use crate::agent::{
    agent_metadata_matches_process_info, agent_observer_artifact_paths, agent_observer_watch_roots,
    default_launch_cmd_for_harness, derive_runtime_status, detect_harness_process,
    finalize_runtime_snapshot, infer_harness, native_restore_launch_command,
    prime_runtime_for_new_agent, refresh_runtime_from_harness_with_expected_session,
    remote_codex_tui, restorable_session_id, AgentHarness, AgentMetadata, AgentObservedTurn,
    AgentObservedTurnOutcome, AgentOrigin, AgentRuntimeSnapshot, AgentSnapshot, AgentTabBadgeState,
    AgentTransport, AgentTurnState, ExpectedAgentSession,
};
use crate::agent_event::{AgentEventObservation, AgentEventRuntimeUpdate, AgentEventStore};
use crate::agent_request::{AgentRequest, AgentRequestState, AgentRequestStore};
use crate::client::{ClientId, ClientInfo, ClientViewId, ClientViewState, ClientWindowViewState};
use crate::pane::{CachePolicy, Pane, PaneId};
use crate::ssh_agent::AgentProxy;
use crate::tab::{NotifyMux, SplitRequest, Tab, TabId};
use crate::window::{Window, WindowId};
use anyhow::{anyhow, ensure, Context, Error};
use chrono::{DateTime, Utc};
use config::keyassignment::SpawnTabDomain;
use config::{configuration, ExitBehavior, GuiPosition};
use domain::{Domain, DomainId, DomainState, SplitSource};
use filedescriptor::{poll, pollfd, socketpair, AsRawSocketDescriptor, FileDescriptor, POLLIN};
#[cfg(unix)]
use libc::{c_int, SOL_SOCKET, SO_RCVBUF, SO_SNDBUF};
use log::error;
use metrics::{counter, histogram};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::{
    MappedRwLockReadGuard, MappedRwLockWriteGuard, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use percent_encoding::percent_decode_str;
use portable_pty::{CommandBuilder, ExitStatus, PtySize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::convert::TryInto;
use std::io::{Read, Write};
#[cfg(windows)]
use std::os::raw::c_int;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};
use termwiz::escape::csi::{DecPrivateMode, DecPrivateModeCode, Device, Mode};
use termwiz::escape::{Action, CSI};
use thiserror::*;
use url::Url;
use wakterm_term::{Clipboard, ClipboardSelection, DownloadHandler, TerminalSize};
#[cfg(windows)]
use winapi::um::winsock2::{SOL_SOCKET, SO_RCVBUF, SO_SNDBUF};

pub mod activity;
pub mod agent;
pub mod agent_admission;
pub mod agent_approval;
pub mod agent_event;
pub mod agent_freeze;
pub mod agent_input_lease;
pub mod agent_reminder;
pub mod agent_request;
pub mod agent_service;
pub mod agent_start_gate;
pub mod agent_typing;
pub mod claude_hooks;
pub mod claude_menu;
pub mod claude_question_keys;
pub mod claude_question_screen;
pub mod client;
pub mod codex_app_server;
pub mod codex_process_memory;
pub mod connui;
pub mod domain;
pub mod endchat;
pub mod harness;
pub mod localpane;
pub mod main_thread_blocking;
pub mod memory_protection;
pub mod memory_report;
mod notification_rate;
pub mod pane;
pub mod renderable;
pub mod session_persistence;
pub mod shell_integration;
pub mod spawn_cost;
pub mod ssh;
pub mod ssh_agent;
pub mod startup_output;
pub mod tab;
pub mod terminal_resume;
pub mod termwiztermtab;
pub mod tmux;
pub mod tmux_commands;
mod tmux_pty;
pub mod typed_prompt;
pub mod window;

use crate::activity::Activity;

pub const DEFAULT_WORKSPACE: &str = "default";
/// Environment variable carrying a pane's durable logical identity.
pub const PANE_TOKEN_ENV: &str = "WAKTERM_PANE_TOKEN";
/// Private spawn input that restores a saved pane token.
pub(crate) const RESTORED_PANE_TOKEN_ENV: &str = "WAKTERM_RESTORED_PANE_TOKEN";
const TAB_RESOURCE_STATUS_TTL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TabResourceStatusSnapshot {
    pub sampled_at_ms: u64,
    pub tab_rss_bytes: HashMap<TabId, u64>,
}

#[derive(Default)]
struct TabResourceStatusCache {
    sampled_at: Option<Instant>,
    snapshot: TabResourceStatusSnapshot,
}

#[derive(Clone, Debug)]
pub enum MuxNotification {
    PaneOutput(PaneId),
    PaneAdded(PaneId),
    PaneRemoved(PaneId),
    WindowCreated(WindowId),
    WindowRemoved(WindowId),
    WindowInvalidated(WindowId),
    WindowWorkspaceChanged(WindowId),
    ActiveWorkspaceChanged(Arc<ClientId>),
    Alert {
        pane_id: PaneId,
        alert: wakterm_term::Alert,
    },
    Empty,
    AssignClipboard {
        pane_id: PaneId,
        selection: ClipboardSelection,
        clipboard: Option<String>,
    },
    SaveToDownloads {
        name: Option<String>,
        data: Arc<Vec<u8>>,
    },
    TabAddedToWindow {
        tab_id: TabId,
        window_id: WindowId,
    },
    PaneFocused(PaneId),
    TabResized {
        tab_id: TabId,
        origin: Option<Arc<ClientId>>,
        /// The tab's new outer size when its panes were laid out from their
        /// splits for it; None when the layout itself changed.
        size: Option<TerminalSize>,
    },
    TabOrderChanged {
        window_id: WindowId,
        tab_ids: Vec<TabId>,
        origin: Option<Arc<ClientId>>,
    },
    ParkedTabsChanged {
        window_id: WindowId,
        tab_ids: Vec<TabId>,
        parked_tab_ids: Vec<TabId>,
        origin: Option<Arc<ClientId>>,
    },
    AgentMetadataChanged {
        pane_id: PaneId,
        metadata: Option<AgentMetadata>,
    },
    TabTitleChanged {
        tab_id: TabId,
        title: String,
    },
    WindowTitleChanged {
        window_id: WindowId,
        title: String,
    },
    WorkspaceRenamed {
        old_workspace: String,
        new_workspace: String,
    },
}

fn notification_changes_saved_session(notification: &MuxNotification) -> bool {
    matches!(
        notification,
        MuxNotification::PaneAdded(_)
            | MuxNotification::PaneRemoved(_)
            | MuxNotification::WindowCreated(_)
            | MuxNotification::WindowRemoved(_)
            | MuxNotification::WindowWorkspaceChanged(_)
            | MuxNotification::TabAddedToWindow { .. }
            | MuxNotification::TabResized { .. }
            | MuxNotification::TabOrderChanged { .. }
            | MuxNotification::ParkedTabsChanged { .. }
            | MuxNotification::Alert {
                alert: wakterm_term::Alert::CurrentWorkingDirectoryChanged,
                ..
            }
    )
}

static SUB_ID: AtomicUsize = AtomicUsize::new(0);
static MUX_INSTANCE_ID: AtomicUsize = AtomicUsize::new(1);

/// Per-pane action buffer byte sizes, updated by parse_buffered_data reader threads.
/// Tracks cumulative bytes parsed since last flush — grows unbounded when
/// SynchronizedOutput is held open.
/// Used by memory_report to detect unbounded growth.
static ACTION_BUFFER_SIZES: std::sync::LazyLock<RwLock<HashMap<PaneId, Arc<AtomicUsize>>>> =
    std::sync::LazyLock::new(|| RwLock::new(HashMap::new()));

pub struct Mux {
    instance_id: usize,
    tabs: RwLock<HashMap<TabId, Arc<Tab>>>,
    panes: RwLock<HashMap<PaneId, Arc<dyn Pane>>>,
    mirrored_agent_harness_by_pane: RwLock<HashMap<PaneId, crate::agent::AgentHarness>>,
    mirrored_agent_cwd_by_pane: RwLock<HashMap<PaneId, String>>,
    mirrored_agent_snapshot_by_pane: RwLock<HashMap<PaneId, AgentSnapshot>>,
    mirrored_agent_badge_by_tab: RwLock<HashMap<TabId, AgentTabBadgeState>>,
    mirrored_tab_rss_bytes: RwLock<HashMap<TabId, u64>>,
    tab_resource_status_cache: Mutex<TabResourceStatusCache>,
    codex_process_memory_cache: codex_process_memory::CodexProcessMemoryCache,
    mirrored_codex_process_memory:
        RwLock<HashMap<DomainId, codex_process_memory::CodexProcessMemory>>,
    agent_panes_by_name: RwLock<HashMap<String, PaneId>>,
    agent_metadata_by_pane: RwLock<HashMap<PaneId, Arc<AgentMetadata>>>,
    detected_agent_panes: RwLock<HashSet<PaneId>>,
    agent_adoption_candidates: RwLock<HashMap<PaneId, AgentAdoptionCandidate>>,
    pending_agent_restores: RwLock<HashMap<PaneId, PendingAgentRestore>>,
    failed_agent_restores: RwLock<HashMap<PaneId, FailedAgentRestore>>,
    agent_artifact_watcher: Mutex<AgentArtifactWatcherState>,
    last_detected_agent_full_scan: Mutex<Option<Instant>>,
    agent_runtime_by_pane: RwLock<HashMap<PaneId, AgentRuntimeSnapshot>>,
    agent_observer_state_by_pane: RwLock<HashMap<PaneId, AgentObserverState>>,
    agent_observer_generation_by_pane: RwLock<HashMap<PaneId, u64>>,
    agent_request_store: AgentRequestStore,
    agent_admission_store: agent_admission::AgentAdmissionStore,
    agent_reminder_store: agent_reminder::AgentReminderStore,
    agent_event_store: AgentEventStore,
    pending_agent_approvals: RwLock<HashMap<String, agent_approval::PendingAgentApproval>>,
    agent_output_reader: agent_service::AgentOutputReader,
    agent_input_by_pane: RwLock<HashMap<PaneId, AgentPaneInput>>,
    /// Text a Claude pane's screen shows in an input box found to be empty.
    claude_stale_box_text: RwLock<HashMap<PaneId, String>>,
    /// The prompt Wakterm last typed into each agent's input box, until the
    /// agent takes it.
    typed_prompts: Mutex<HashMap<PaneId, typed_prompt::TypedPrompt>>,
    /// The draft set aside in each agent pane for the prompt typed next.
    set_aside_drafts: Mutex<HashMap<PaneId, String>>,
    /// The process of each frozen agent pane.
    frozen_agents: Mutex<HashMap<PaneId, u32>>,
    /// When each pane's agent was last thawed, which restarts its idle time.
    agent_thawed_at: Mutex<HashMap<PaneId, Instant>>,
    /// Steers typed into a running managed Codex turn, by pane, kept until
    /// that turn ends.
    codex_steers: Mutex<HashMap<PaneId, CodexSteer>>,
    /// The Claude menu each pane shows, and when it appeared.
    claude_menus: Mutex<HashMap<PaneId, (claude_menu::ClaudeMenu, DateTime<Utc>)>>,
    devin_prompts:
        Mutex<HashMap<PaneId, (crate::harness::devin::prompt::DevinPrompt, DateTime<Utc>)>>,
    /// The agy tool confirmation prompt each pane shows, and when it appeared.
    agy_prompts: Mutex<HashMap<PaneId, (crate::harness::agy::prompt::AgyPrompt, DateTime<Utc>)>>,
    /// The quota warning each agy pane was last seen showing.
    agy_quotas: Mutex<HashMap<PaneId, AgyQuotaShown>>,
    /// The Claude question each pane last showed, reported once.
    claude_screen_questions: Mutex<HashMap<PaneId, claude_question_screen::ScreenQuestion>>,
    /// When the mux started freezing idle agents, which counts as their
    /// latest input until they get some.
    agent_freeze_started: Mutex<Option<Instant>>,
    agent_attention_seen_at: RwLock<HashMap<PaneId, DateTime<Utc>>>,
    opencode_panes: Mutex<HashMap<PaneId, OpencodePane>>,
    windows: RwLock<HashMap<WindowId, Window>>,
    default_domain: RwLock<Option<Arc<dyn Domain>>>,
    domains: RwLock<HashMap<DomainId, Arc<dyn Domain>>>,
    domains_by_name: RwLock<HashMap<String, Arc<dyn Domain>>>,
    subscribers: RwLock<HashMap<usize, Box<dyn Fn(MuxNotification) -> bool + Send + Sync>>>,
    notification_rate: Mutex<notification_rate::NotificationRate>,
    pending_pane_output_notifications: Mutex<HashSet<PaneId>>,
    banner: RwLock<Option<String>>,
    clients: RwLock<HashMap<ClientId, ClientInfo>>,
    client_views: RwLock<HashMap<ClientViewId, ClientViewState>>,
    /// Tabs to size to their window in the background, with the newest
    /// size asked for each.
    tab_sizes_to_apply: Mutex<TabSizeQueue>,
    /// The outer size of each client's window, by the server's window it
    /// shows.
    client_window_sizes: RwLock<HashMap<ClientId, HashMap<WindowId, TerminalSize>>>,
    /// Panes whose agy was running a turn when a sender prepared its input
    /// box, until the sender submits.
    identity: RwLock<Option<Arc<ClientId>>>,
    num_panes_by_workspace: RwLock<HashMap<String, usize>>,
    main_thread_id: std::thread::ThreadId,
    agent_observer_tx: Sender<AgentObserverCommand>,
    agent_observer_timer_tx: Sender<PaneId>,
    /// Keeps `spawn_agent_artifact_poll`'s thread running.
    _agent_artifact_poll: Sender<()>,
    codex_app_server: codex_app_server::CodexAppServer,
    /// Durable logical pane identity exported as `WAKTERM_PANE_TOKEN`.
    /// Unlike the numeric pane ID, it survives session restore.
    pane_tokens: RwLock<HashMap<PaneId, String>>,
    /// The OSC 7577 token each pane's process was started with, a secret
    /// that signs the session a program there reports it shows.
    resume_tokens: RwLock<HashMap<PaneId, String>>,
    agent: Option<AgentProxy>,
}

const BUFSIZE: usize = 1024 * 1024;
const AGENT_HARNESS_REFRESH_THROTTLE: Duration = Duration::from_millis(250);
/// How long one agent's observation can take before it is logged. One thread
/// observes every agent, so the others wait for it.
const AGENT_OBSERVATION_SLOW: Duration = Duration::from_secs(3);
const AGENT_ARTIFACT_HINT_DEBOUNCE: Duration = Duration::from_millis(25);
/// How often agents' session files are checked for writes their observer
/// has not read. Unit tests drive refreshes themselves and check their
/// order, so the poll never fires in them.
#[cfg(not(test))]
const AGENT_ARTIFACT_POLL_INTERVAL: Duration = Duration::from_secs(2);
#[cfg(test)]
const AGENT_ARTIFACT_POLL_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const AGENT_ARTIFACT_DIRTY_PATH_LIMIT: usize = 1024;
const AGENT_DETECTED_FULL_SCAN_THROTTLE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentTabBadgeMode {
    Identity,
    Attention,
    Turn,
    Off,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentRefreshPolicy {
    Throttled,
    Immediate,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AgentTitleFingerprint {
    harness: crate::agent::AgentHarness,
    transport: crate::agent::AgentTransport,
    has_session_path: bool,
    turn_state: crate::agent::AgentTurnState,
    last_turn_completed_at: Option<DateTime<Utc>>,
    last_message_at: Option<DateTime<Utc>>,
    attention_reason: Option<String>,
}

struct DetectedAgentState {
    pane_id: PaneId,
    tab_id: TabId,
    window_id: WindowId,
    workspace: String,
    domain_id: DomainId,
    launch_cmd: String,
    declared_cwd: String,
    adopted_pid: Option<u32>,
    adopted_start_time: Option<u64>,
    launch_supervisor: Option<String>,
    runtime: AgentRuntimeSnapshot,
    detection_source: String,
}

#[derive(Clone)]
struct AgentAdoptionCandidate {
    pane_id: PaneId,
    harness: crate::agent::AgentHarness,
    declared_cwd: String,
    launch_cmd: String,
    foreground_pid: Option<u32>,
    process_start_time: Option<u64>,
    launch_supervisor: Option<String>,
    created_at: DateTime<Utc>,
    tab_id: TabId,
    window_id: WindowId,
    workspace: String,
    domain_id: DomainId,
    detection_source: String,
}

/// A quota warning an agy pane shows.
#[derive(Clone, Debug)]
struct AgyQuotaShown {
    quota: crate::harness::agy::quota::Quota,
    seen_at: DateTime<Utc>,
    /// When the quota resets, when the warning tells.
    resets_at: Option<DateTime<Utc>>,
}

#[derive(Clone)]
struct PendingAgentRestore {
    harness: AgentHarness,
    metadata: AgentMetadata,
    session_id: String,
}

#[derive(Clone, Copy)]
struct FailedAgentRestore {
    foreground_pid: Option<u32>,
    process_start_time: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentRestoreOutcome {
    Pending,
    Completed,
    Failed,
}

#[derive(Default)]
struct PendingAgentArtifactEvents {
    paths: HashSet<PathBuf>,
    refresh_all: bool,
}

impl PendingAgentArtifactEvents {
    fn record(&mut self, paths: Vec<PathBuf>) {
        if self.refresh_all {
            return;
        }
        for path in paths {
            if self.paths.len() >= AGENT_ARTIFACT_DIRTY_PATH_LIMIT && !self.paths.contains(&path) {
                self.rescan();
                return;
            }
            self.paths.insert(path);
        }
    }

    /// Changes may have been lost, as when the kernel's event queue
    /// overflowed, so every watched pane is refreshed.
    fn rescan(&mut self) {
        self.paths.clear();
        self.refresh_all = true;
    }

    fn take(&mut self) -> (Vec<PathBuf>, bool) {
        let paths = std::mem::take(&mut self.paths).into_iter().collect();
        let refresh_all = std::mem::take(&mut self.refresh_all);
        (paths, refresh_all)
    }
}

/// A session file's size and modification time, or None when it cannot be
/// read.
type ArtifactStamp = Option<(u64, std::time::SystemTime)>;

/// The stamps of `paths`, in order.
fn artifact_stamps(paths: Vec<PathBuf>) -> Vec<(PathBuf, ArtifactStamp)> {
    paths
        .into_iter()
        .map(|path| {
            let stamp = std::fs::metadata(&path)
                .ok()
                .and_then(|metadata| Some((metadata.len(), metadata.modified().ok()?)));
            (path, stamp)
        })
        .collect()
}

/// Whether an agent's session files hold something its observer has not
/// read: their stamps differ from those taken before its last successful
/// observation, or it has had none.
fn artifacts_unread(
    observed: Option<&[(PathBuf, ArtifactStamp)]>,
    current: &[(PathBuf, ArtifactStamp)],
) -> bool {
    observed.map_or(true, |observed| observed != current)
}

/// A request to an OS watcher's thread.
enum ArtifactWatchOp {
    Watch(PathBuf, RecursiveMode),
    Unwatch(PathBuf),
    #[cfg(test)]
    Flush(mpsc::Sender<()>),
}

/// An OS file watcher, driven from a thread of its own. Watching a root
/// recursively walks its whole tree, such as years of agy conversations,
/// and the watcher answers each request only after its own thread has
/// handled it; the main thread that asks must not wait for it. Requests
/// are applied in the order they are sent.
struct ArtifactWatches {
    ops: mpsc::Sender<ArtifactWatchOp>,
}

impl ArtifactWatches {
    fn spawn(mut watcher: RecommendedWatcher, name: &str) -> Self {
        let (ops, requests) = mpsc::channel::<ArtifactWatchOp>();
        thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                while let Ok(op) = requests.recv() {
                    match op {
                        ArtifactWatchOp::Watch(root, mode) => {
                            if let Err(err) = watcher.watch(&root, mode) {
                                log::debug!("unable to watch agent artifact path {root:?}: {err}");
                            }
                        }
                        ArtifactWatchOp::Unwatch(root) => {
                            if let Err(err) = watcher.unwatch(&root) {
                                log::debug!(
                                    "unable to unwatch agent artifact path {root:?}: {err}"
                                );
                            }
                        }
                        #[cfg(test)]
                        ArtifactWatchOp::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .expect("failed to start the agent artifact watch thread");
        Self { ops }
    }

    fn watch(&self, root: &Path, mode: RecursiveMode) {
        let _ = self
            .ops
            .send(ArtifactWatchOp::Watch(root.to_path_buf(), mode));
    }

    fn unwatch(&self, root: &Path) {
        let _ = self.ops.send(ArtifactWatchOp::Unwatch(root.to_path_buf()));
    }

    /// Waits until every request sent so far has been applied.
    #[cfg(test)]
    fn flush(&self) {
        let (done, wait) = mpsc::channel();
        if self.ops.send(ArtifactWatchOp::Flush(done)).is_ok() {
            let _ = wait.recv();
        }
    }
}

/// Watches agents' session files for changes, which hint that a pane's
/// observer should read them. An agent whose session is confirmed has the
/// directory of each of its session files watched, alone, by a watcher of
/// its own; an agent still to be confirmed has its harness's roots watched
/// recursively to discover its session. The two use separate kernel
/// queues, so the many writes under the discovery roots, such as all of
/// agy's conversations, can neither delay nor overflow the reports for
/// confirmed sessions, and a discovery root is watched only while a pane
/// needs it.
struct AgentArtifactWatcherState {
    /// Recursive watches of the discovery roots.
    discovery: Option<ArtifactWatches>,
    /// Watches of the directories holding confirmed session files.
    confirmed: Option<ArtifactWatches>,
    roots_by_pane: HashMap<PaneId, Vec<PathBuf>>,
    /// The panes still to be confirmed under each root; a root is watched
    /// while it has any.
    discovery_panes_by_root: HashMap<PathBuf, HashSet<PaneId>>,
    artifact_paths_by_pane: HashMap<PaneId, Vec<PathBuf>>,
    panes_by_artifact_path: HashMap<PathBuf, HashSet<PaneId>>,
    /// The panes with a confirmed session file in each directory; a
    /// directory is watched while it has any.
    panes_by_artifact_dir: HashMap<PathBuf, HashSet<PaneId>>,
}

fn normalize_agent_artifact_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        path.parent()
            .and_then(|parent| std::fs::canonicalize(parent).ok())
            .and_then(|parent| path.file_name().map(|name| parent.join(name)))
            .unwrap_or_else(|| path.to_path_buf())
    })
}

impl AgentArtifactWatcherState {
    /// Waits until every watch requested so far is in place.
    #[cfg(test)]
    fn flush(&self) {
        for watches in self.discovery.iter().chain(&self.confirmed) {
            watches.flush();
        }
    }

    fn new() -> Self {
        let pending_events = Arc::new(Mutex::new(PendingAgentArtifactEvents::default()));
        let worker_pending_events = Arc::clone(&pending_events);
        let (event_tx, event_rx) = mpsc::sync_channel::<()>(1);
        thread::spawn(move || {
            while event_rx.recv().is_ok() {
                thread::sleep(AGENT_ARTIFACT_HINT_DEBOUNCE);
                while event_rx.try_recv().is_ok() {}
                let (paths, refresh_all) = worker_pending_events.lock().take();
                if paths.is_empty() && !refresh_all {
                    continue;
                }
                promise::spawn::spawn_into_main_thread(async move {
                    if let Some(mux) = Mux::try_get() {
                        mux.handle_agent_artifact_batch(paths, refresh_all);
                    }
                })
                .detach();
            }
        });

        let start = |name: &str| {
            let pending_events = Arc::clone(&pending_events);
            let event_tx = event_tx.clone();
            let watcher =
                notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                    match result {
                        Ok(event) if event.need_rescan() => {
                            log::warn!(
                                "the agent artifact watcher lost changes, as when the kernel's \
                                 event queue overflows; refreshing every watched agent"
                            );
                            pending_events.lock().rescan();
                        }
                        Ok(event) => match event.kind {
                            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                                if !event.paths.is_empty() =>
                            {
                                pending_events.lock().record(event.paths)
                            }
                            _ => return,
                        },
                        Err(err) => {
                            log::warn!("agent artifact watcher error: {err}");
                            pending_events.lock().rescan();
                        }
                    }
                    let _ = event_tx.try_send(());
                });
            match watcher {
                Ok(watcher) => Some(ArtifactWatches::spawn(watcher, name)),
                Err(err) => {
                    log::warn!("unable to start agent artifact watcher: {err}");
                    None
                }
            }
        };

        Self {
            discovery: start("agent-artifact-discovery"),
            confirmed: start("agent-artifact-sessions"),
            roots_by_pane: HashMap::new(),
            discovery_panes_by_root: HashMap::new(),
            artifact_paths_by_pane: HashMap::new(),
            panes_by_artifact_path: HashMap::new(),
            panes_by_artifact_dir: HashMap::new(),
        }
    }

    fn watch_pane(
        &mut self,
        pane_id: PaneId,
        harness: &AgentHarness,
        cwd: &str,
        session_path: Option<&str>,
    ) {
        let roots = agent_observer_watch_roots(harness, cwd)
            .into_iter()
            .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
            .collect::<Vec<_>>();
        if self.roots_by_pane.get(&pane_id) != Some(&roots) {
            self.leave_discovery(pane_id);
            self.roots_by_pane.insert(pane_id, roots);
        }
        self.set_confirmed_artifact(pane_id, harness, session_path);
    }

    fn set_confirmed_artifact(
        &mut self,
        pane_id: PaneId,
        harness: &AgentHarness,
        session_path: Option<&str>,
    ) {
        let paths = session_path
            .map(|session_path| {
                agent_observer_artifact_paths(harness, session_path)
                    .into_iter()
                    .map(|path| normalize_agent_artifact_path(&path))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if self.artifact_paths_by_pane.get(&pane_id) == Some(&paths) {
            return;
        }
        self.remove_confirmed_artifact(pane_id);
        if paths.is_empty() {
            self.enter_discovery(pane_id);
            return;
        }
        for path in &paths {
            self.panes_by_artifact_path
                .entry(path.clone())
                .or_default()
                .insert(pane_id);
            if let Some(dir) = path.parent() {
                let panes = self
                    .panes_by_artifact_dir
                    .entry(dir.to_path_buf())
                    .or_default();
                if panes.is_empty() {
                    if let Some(watcher) = self.confirmed.as_ref() {
                        watcher.watch(dir, RecursiveMode::NonRecursive);
                    }
                }
                panes.insert(pane_id);
            }
        }
        self.artifact_paths_by_pane.insert(pane_id, paths);
        self.leave_discovery(pane_id);
    }

    fn remove_confirmed_artifact(&mut self, pane_id: PaneId) {
        let Some(paths) = self.artifact_paths_by_pane.remove(&pane_id) else {
            return;
        };
        for path in paths {
            if let Some(panes) = self.panes_by_artifact_path.get_mut(&path) {
                panes.remove(&pane_id);
                if panes.is_empty() {
                    self.panes_by_artifact_path.remove(&path);
                }
            }
            let Some(dir) = path.parent() else {
                continue;
            };
            let now_unwatched = self
                .panes_by_artifact_dir
                .get_mut(dir)
                .is_some_and(|panes| {
                    panes.remove(&pane_id);
                    panes.is_empty()
                });
            if now_unwatched {
                self.panes_by_artifact_dir.remove(dir);
                if let Some(watcher) = self.confirmed.as_ref() {
                    watcher.unwatch(dir);
                }
            }
        }
    }

    /// Watches the pane's roots to discover its session.
    fn enter_discovery(&mut self, pane_id: PaneId) {
        for root in self
            .roots_by_pane
            .get(&pane_id)
            .cloned()
            .unwrap_or_default()
        {
            let panes = self
                .discovery_panes_by_root
                .entry(root.clone())
                .or_default();
            if panes.is_empty() {
                if let Some(watcher) = self.discovery.as_ref() {
                    watcher.watch(&root, RecursiveMode::Recursive);
                }
            }
            panes.insert(pane_id);
        }
    }

    /// Stops watching the pane's roots for its sake.
    fn leave_discovery(&mut self, pane_id: PaneId) {
        for root in self
            .roots_by_pane
            .get(&pane_id)
            .cloned()
            .unwrap_or_default()
        {
            let now_unwatched = self
                .discovery_panes_by_root
                .get_mut(&root)
                .is_some_and(|panes| panes.remove(&pane_id) && panes.is_empty());
            if !now_unwatched {
                continue;
            }
            self.discovery_panes_by_root.remove(&root);
            if let Some(watcher) = self.discovery.as_ref() {
                watcher.unwatch(&root);
                // The OS keeps one watch per directory, so removing a
                // recursive root also removes the watches of every root
                // nested with it, such as a Claude project directory inside
                // the projects directory. Register those again.
                for other in self.discovery_panes_by_root.keys() {
                    if other.starts_with(&root) || root.starts_with(other) {
                        watcher.watch(other, RecursiveMode::Recursive);
                    }
                }
            }
        }
    }

    fn unwatch_pane(&mut self, pane_id: PaneId) {
        self.remove_confirmed_artifact(pane_id);
        self.leave_discovery(pane_id);
        self.roots_by_pane.remove(&pane_id);
    }

    fn matching_panes(&self, event_paths: &[PathBuf]) -> Vec<PaneId> {
        let mut matched = HashSet::new();
        for event_path in event_paths {
            if let Some(panes) = self.panes_by_artifact_path.get(event_path) {
                matched.extend(panes.iter().copied());
            } else {
                for (artifact_path, panes) in &self.panes_by_artifact_path {
                    if event_path.starts_with(artifact_path)
                        || artifact_path.starts_with(event_path)
                    {
                        matched.extend(panes.iter().copied());
                    }
                }
            }
            for (root, panes) in &self.discovery_panes_by_root {
                if event_path.starts_with(root) || root.starts_with(&event_path) {
                    matched.extend(panes.iter().copied());
                }
            }
        }

        let mut panes = matched.into_iter().collect::<Vec<_>>();
        panes.sort_unstable();
        panes
    }

    fn all_watched_panes(&self) -> Vec<PaneId> {
        let mut panes = self
            .roots_by_pane
            .keys()
            .chain(self.artifact_paths_by_pane.keys())
            .copied()
            .collect::<Vec<_>>();
        panes.sort_unstable();
        panes.dedup();
        panes
    }
}

#[derive(Default)]
struct AgentPaneInput {
    generation: u64,
    last_kind: &'static str,
    /// When the latest input was counted.
    at: Option<Instant>,
}

/// Whether an agent may be frozen as far as its turn goes: a live Claude
/// whose transcript shows its turn ended. Claude can report itself idle
/// before it writes the turn's last records, and a frozen Claude writes
/// nothing, so its reported status alone would hold back the turn's end.
fn may_freeze_after_turn(runtime: &AgentRuntimeSnapshot) -> bool {
    runtime.alive
        && runtime.harness == AgentHarness::Claude
        && runtime.turn_state == AgentTurnState::WaitingOnUser
}

/// How long an idle agent must go without input before it is frozen.
const AGENT_FREEZE_AFTER: Duration = Duration::from_secs(30);

/// Signs of the session an OpenCode pane shows, kept until an observation
/// finds that session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OpencodePane {
    /// When the pane's title first changed since it last named the followed
    /// session.
    left_at: Option<DateTime<Utc>>,
    /// The hash of the text Wakterm last submitted, and when.
    sent: Option<(String, DateTime<Utc>)>,
    /// The same, kept after it was used, to tell panes sent one text apart.
    last_sent: Option<(String, DateTime<Utc>)>,
}

/// How far apart two panes can be sent the same text for either's record of
/// it to be taken for the other's.
const SAME_TEXT_SENT_WITHIN: Duration = Duration::from_secs(60);

type OpencodeView = crate::harness::opencode::PaneView;

#[derive(Clone)]
struct AgentObserverRequest {
    pane_id: PaneId,
    generation: u64,
    requested_at: Instant,
    metadata: AgentMetadata,
    runtime: AgentRuntimeSnapshot,
    expected_session: Option<ExpectedAgentSession>,
    opencode_view: Option<OpencodeView>,
    adopted: bool,
    schedule_trailing_refresh: bool,
}

enum AgentObserverCommand {
    Refresh(AgentObserverRequest),
    PrimeAdoption {
        metadata: AgentMetadata,
        runtime: AgentRuntimeSnapshot,
        result_tx: Sender<anyhow::Result<()>>,
    },
    CodexAppServerNotification {
        metadata: AgentMetadata,
        runtime: AgentRuntimeSnapshot,
        message: serde_json::Value,
    },
    ClaudeMenu {
        metadata: AgentMetadata,
        shown_at: DateTime<Utc>,
        menu: claude_menu::ClaudeMenu,
    },
    DevinPrompt {
        metadata: AgentMetadata,
        shown_at: DateTime<Utc>,
        prompt: crate::harness::devin::prompt::DevinPrompt,
    },
    AgyQuota {
        metadata: AgentMetadata,
        seen_at: DateTime<Utc>,
        failed_step: u64,
        detail: String,
    },
    AgyPrompt {
        metadata: AgentMetadata,
        shown_at: DateTime<Utc>,
        prompt: crate::harness::agy::prompt::AgyPrompt,
        message: Option<String>,
    },
    ClaudeScreenQuestion {
        metadata: AgentMetadata,
        shown_at: DateTime<Utc>,
        question: claude_question_screen::ScreenQuestion,
    },
    Unavailable {
        metadata: AgentMetadata,
        observed_at: DateTime<Utc>,
        reason: String,
    },
}

struct AgentObserverUpdate {
    pane_id: PaneId,
    generation: u64,
    /// The process the observation was made for, as a PID and start time.
    process: Option<(u32, u64)>,
    runtime: AgentRuntimeSnapshot,
    queue_delay: Duration,
    refresh_elapsed: Duration,
    schedule_trailing_refresh: bool,
    /// The stamps of the session files the observation read, taken before
    /// it read them; None when its session changed during it, or its events
    /// could not be saved, so what it read does not count as read.
    observed_stamps: Option<Vec<(PathBuf, ArtifactStamp)>>,
    /// The signs that found an OpenCode pane's session, now used up.
    opencode_settled: Option<OpencodePane>,
}

#[derive(Default)]
struct AgentObserverState {
    latest_generation: u64,
    inflight_generation: Option<u64>,
    pending_request: Option<AgentObserverRequest>,
    last_requested_at: Option<DateTime<Utc>>,
    trailing_refresh_scheduled: bool,
    /// The stamps of the pane's session files as its last successful
    /// observation read them; see `spawn_agent_artifact_poll`.
    observed_stamps: Option<Vec<(PathBuf, ArtifactStamp)>>,
}

/// This function applies parsed actions to the pane and notifies any
/// mux subscribers about the output event
/// How many bytes of a pane's output have been read from its pty and how
/// many applied to its terminal. A resize applies to the terminal only after
/// the output read before it, which the program wrote for the old size.
pub(crate) struct PaneOutputProgress {
    read: AtomicU64,
    applied: AtomicU64,
}

impl PaneOutputProgress {
    pub(crate) fn read(&self) -> u64 {
        self.read.load(Ordering::Acquire)
    }

    pub(crate) fn applied(&self) -> u64 {
        self.applied.load(Ordering::Acquire)
    }
}

static PANE_OUTPUT_PROGRESS: std::sync::LazyLock<RwLock<HashMap<PaneId, Arc<PaneOutputProgress>>>> =
    std::sync::LazyLock::new(Default::default);

pub(crate) fn pane_output_progress(pane_id: PaneId) -> Option<Arc<PaneOutputProgress>> {
    PANE_OUTPUT_PROGRESS.read().get(&pane_id).cloned()
}

fn send_actions_to_mux(pane: &Weak<dyn Pane>, dead: &Arc<AtomicBool>, actions: Vec<Action>) {
    let start = Instant::now();
    match pane.upgrade() {
        Some(pane) => {
            pane.perform_actions(actions);
            histogram!("send_actions_to_mux.perform_actions.latency").record(start.elapsed());
            Mux::notify_from_any_thread(MuxNotification::PaneOutput(pane.pane_id()));
        }
        None => {
            // Something else removed the pane from
            // the mux, so signal that we should stop
            // trying to process it in read_from_pane_pty.
            dead.store(true, Ordering::Relaxed);
        }
    }
    histogram!("send_actions_to_mux.rate").record(1.);
}

fn parse_buffered_data(
    pane: Weak<dyn Pane>,
    dead: &Arc<AtomicBool>,
    mut rx: FileDescriptor,
    progress: Arc<PaneOutputProgress>,
) {
    let mut parsed: u64 = 0;
    let mut buf = vec![0; configuration().mux_output_parser_buffer_size];
    let mut parser = termwiz::escape::parser::Parser::new();
    let mut actions = vec![];
    let mut hold = false;
    let mut action_size = 0;
    let mut delay = Duration::from_millis(configuration().mux_output_parser_coalesce_delay_ms);
    let mut deadline = None;

    // Register an atomic counter so the memory report can observe our action buffer size.
    let pane_id = pane.upgrade().map(|p| p.pane_id());
    let action_buf_gauge = Arc::new(AtomicUsize::new(0));
    if let Some(id) = pane_id {
        ACTION_BUFFER_SIZES
            .write()
            .insert(id, Arc::clone(&action_buf_gauge));
    }

    loop {
        match rx.read(&mut buf) {
            Ok(size) if size == 0 => {
                dead.store(true, Ordering::Relaxed);
                break;
            }
            Err(_) => {
                dead.store(true, Ordering::Relaxed);
                break;
            }
            Ok(size) => {
                parser.parse(&buf[0..size], |action| {
                    let mut flush = false;
                    match &action {
                        Action::CSI(CSI::Mode(Mode::SetDecPrivateMode(DecPrivateMode::Code(
                            DecPrivateModeCode::SynchronizedOutput,
                        )))) => {
                            hold = true;

                            // Flush prior actions
                            if !actions.is_empty() {
                                send_actions_to_mux(&pane, &dead, std::mem::take(&mut actions));
                                action_size = 0;
                            }
                        }
                        Action::CSI(CSI::Mode(Mode::ResetDecPrivateMode(
                            DecPrivateMode::Code(DecPrivateModeCode::SynchronizedOutput),
                        ))) => {
                            hold = false;
                            flush = true;
                        }
                        Action::CSI(CSI::Device(dev)) if matches!(**dev, Device::SoftReset) => {
                            hold = false;
                            flush = true;
                        }
                        _ => {}
                    };
                    action.append_to(&mut actions);

                    if flush && !actions.is_empty() {
                        send_actions_to_mux(&pane, &dead, std::mem::take(&mut actions));
                        action_size = 0;
                    }
                });
                action_size += size;
                parsed += size as u64;
                action_buf_gauge.store(action_size, Ordering::Relaxed);

                // Safety valve: if SynchronizedOutput is held open and the
                // buffer has grown past 4MB, flush anyway to prevent OOM.
                // This may cause a partial frame to render, but that's better
                // than unbounded memory growth from a stuck or crashed app.
                const SYNC_OUTPUT_MAX_BYTES: usize = 4 * 1024 * 1024;
                if hold && action_size > SYNC_OUTPUT_MAX_BYTES {
                    log::warn!(
                        "SynchronizedOutput held with {}MB buffered, forcing flush",
                        action_size / (1024 * 1024)
                    );
                    send_actions_to_mux(&pane, &dead, std::mem::take(&mut actions));
                    action_size = 0;
                    action_buf_gauge.store(0, Ordering::Relaxed);
                }

                if !actions.is_empty() && !hold {
                    // If we haven't accumulated too much data,
                    // pause for a short while to increase the chances
                    // that we coalesce a full "frame" from an unoptimized
                    // TUI program
                    if action_size < buf.len() {
                        let poll_delay = match deadline {
                            None => {
                                deadline.replace(Instant::now() + delay);
                                Some(delay)
                            }
                            Some(target) => target.checked_duration_since(Instant::now()),
                        };
                        if poll_delay.is_some() {
                            let mut pfd = [pollfd {
                                fd: rx.as_socket_descriptor(),
                                events: POLLIN,
                                revents: 0,
                            }];
                            if let Ok(1) = poll(&mut pfd, poll_delay) {
                                // We can read now without blocking, so accumulate
                                // more data into actions
                                continue;
                            }

                            // Not readable in time: let the data we have flow into
                            // the terminal model
                        }
                    }

                    send_actions_to_mux(&pane, &dead, std::mem::take(&mut actions));
                    deadline = None;
                    action_size = 0;
                }

                if actions.is_empty() {
                    progress.applied.store(parsed, Ordering::Release);
                    if let Some(pane) = pane.upgrade() {
                        pane.apply_pending_resize();
                    }
                }

                let config = configuration();
                buf.resize(config.mux_output_parser_buffer_size, 0);
                delay = Duration::from_millis(config.mux_output_parser_coalesce_delay_ms);
            }
        }
    }

    // Don't forget to send anything that we might have buffered
    // to be displayed before we return from here; this is important
    // for very short lived commands so that we don't forget to
    // display what they displayed.
    if !actions.is_empty() {
        send_actions_to_mux(&pane, &dead, std::mem::take(&mut actions));
    }

    // Clean up gauge
    if let Some(id) = pane_id {
        ACTION_BUFFER_SIZES.write().remove(&id);
        PANE_OUTPUT_PROGRESS.write().remove(&id);
    }
}

fn set_socket_buffer(fd: &mut FileDescriptor, option: i32, size: usize) -> anyhow::Result<()> {
    let size = size as c_int;
    let socklen = std::mem::size_of_val(&size);
    unsafe {
        let res = libc::setsockopt(
            fd.as_socket_descriptor(),
            SOL_SOCKET,
            option,
            &size as *const c_int as *const _,
            socklen as _,
        );
        if res == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()).context("setsockopt")
        }
    }
}

fn allocate_socketpair() -> anyhow::Result<(FileDescriptor, FileDescriptor)> {
    let (mut tx, mut rx) = socketpair().context("socketpair")?;
    set_socket_buffer(&mut tx, SO_SNDBUF, BUFSIZE)
        .context("SO_SNDBUF")
        .ok();
    set_socket_buffer(&mut rx, SO_RCVBUF, BUFSIZE)
        .context("SO_RCVBUF")
        .ok();
    Ok((tx, rx))
}

/// This function is run in a separate thread; its purpose is to perform
/// blocking reads from the pty (non-blocking reads are not portable to
/// all platforms and pty/tty types), parse the escape sequences and
/// relay the actions to the mux thread to apply them to the pane.
fn read_from_pane_pty(
    pane: Weak<dyn Pane>,
    banner: Option<String>,
    mut reader: Box<dyn std::io::Read>,
) {
    let mut buf = vec![0; BUFSIZE];

    // This is used to signal that an error occurred either in this thread,
    // or in the main mux thread.  If `true`, this thread will terminate.
    let dead = Arc::new(AtomicBool::new(false));

    let (pane_id, exit_behavior) = match pane.upgrade() {
        Some(pane) => (pane.pane_id(), pane.exit_behavior()),
        None => return,
    };

    let (mut tx, rx) = match allocate_socketpair() {
        Ok(pair) => pair,
        Err(err) => {
            log::error!("read_from_pane_pty: Unable to allocate a socketpair: {err:#}");
            localpane::emit_output_for_pane(
                pane_id,
                &format!(
                    "⚠️  wakterm: read_from_pane_pty: \
                    Unable to allocate a socketpair: {err:#}"
                ),
            );
            return;
        }
    };

    let progress = Arc::new(PaneOutputProgress {
        read: AtomicU64::new(0),
        applied: AtomicU64::new(0),
    });
    PANE_OUTPUT_PROGRESS
        .write()
        .insert(pane_id, Arc::clone(&progress));

    std::thread::spawn({
        let dead = Arc::clone(&dead);
        let progress = Arc::clone(&progress);
        move || parse_buffered_data(pane, &dead, rx, progress)
    });

    if let Some(banner) = banner {
        if tx.write_all(banner.as_bytes()).is_ok() {
            progress
                .read
                .fetch_add(banner.len() as u64, Ordering::Release);
        }
    }

    // When this pane printed its first output, and whether it has drawn a
    // first screen, for timing panes a startup restore starts.
    let started = Instant::now();
    let mut first_output = None;
    let mut output_bytes = 0u64;
    let mut screen_recorded = false;
    while !dead.load(Ordering::Relaxed) {
        match reader.read(&mut buf) {
            Ok(size) if size == 0 => {
                log::trace!("read_pty EOF: pane_id {}", pane_id);
                break;
            }
            Err(err) => {
                error!("read_pty failed: pane {} {:?}", pane_id, err);
                break;
            }
            Ok(size) => {
                histogram!("read_from_pane_pty.bytes.rate").record(size as f64);
                log::trace!("read_pty pane {pane_id} read {size} bytes");
                if let Err(err) = tx.write_all(&buf[..size]) {
                    error!(
                        "read_pty failed to write to parser: pane {} {:?}",
                        pane_id, err
                    );
                    break;
                }
                progress.read.fetch_add(size as u64, Ordering::Release);
                let first = *first_output.get_or_insert_with(|| started.elapsed());
                output_bytes += size as u64;
                if !screen_recorded && output_bytes >= crate::startup_output::SCREEN_BYTES {
                    screen_recorded = true;
                    crate::startup_output::record(pane_id, first, started.elapsed());
                }
            }
        }
    }

    match exit_behavior.unwrap_or_else(|| configuration().exit_behavior) {
        ExitBehavior::Hold | ExitBehavior::CloseOnCleanExit => {
            // We don't know if we can unilaterally close
            // this pane right now, so don't!
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::get();
                mux.record_agent_pane_exit(pane_id);
                if crate::session_persistence::shutdown_in_progress() {
                    return;
                }
                log::trace!("checking for dead windows after EOF on pane {}", pane_id);
                mux.prune_dead_windows();
            })
            .detach();
        }
        ExitBehavior::Close => {
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::get();
                mux.record_agent_pane_exit(pane_id);
                if crate::session_persistence::shutdown_in_progress() {
                    return;
                }
                mux.remove_pane(pane_id);
            })
            .detach();
        }
    }

    dead.store(true, Ordering::Relaxed);
}

fn spawn_agent_observer_worker(event_store: AgentEventStore) -> Sender<AgentObserverCommand> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || run_agent_observer_worker(rx, event_store));
    tx
}

/// Checks every `AGENT_ARTIFACT_POLL_INTERVAL` whether an agent's session
/// files hold something its observer has not read, and refreshes the agent
/// if so. The OS watchers' reports are hints: a report can be lost, as when
/// a kernel event queue overflows; a refresh can read a file just before
/// its harness writes the records that end a turn; and an observation
/// whose events could not be saved has read nothing. Each of these leaves
/// the files' stamps different from those its last successful observation
/// took, so the poll bounds how long such records wait, and refreshes no
/// agent whose files were read as they are. It stats the files off the
/// main thread, and runs until the returned sender is dropped with the mux.
fn spawn_agent_artifact_poll(mux_instance_id: usize) -> Sender<()> {
    let (stop, stopped) = mpsc::channel::<()>();
    let spawned = thread::Builder::new()
        .name("agent-artifact-poll".to_string())
        .spawn(move || {
            while let Err(RecvTimeoutError::Timeout) =
                stopped.recv_timeout(AGENT_ARTIFACT_POLL_INTERVAL)
            {
                let Some(followed) = Mux::try_get()
                    .filter(|mux| mux.instance_id == mux_instance_id)
                    .map(|mux| mux.followed_agent_artifacts())
                else {
                    continue;
                };
                let unread = followed
                    .into_iter()
                    .filter(|(_, paths, observed)| {
                        artifacts_unread(observed.as_deref(), &artifact_stamps(paths.clone()))
                    })
                    .map(|(pane_id, _, _)| pane_id)
                    .collect::<Vec<_>>();
                if unread.is_empty() {
                    continue;
                }
                promise::spawn::spawn_into_main_thread(async move {
                    let Some(mux) = Mux::try_get() else {
                        return;
                    };
                    if mux.instance_id != mux_instance_id {
                        return;
                    }
                    for pane_id in unread {
                        mux.refresh_agent_pane_for_artifacts(pane_id);
                    }
                })
                .detach();
            }
        });
    if let Err(err) = spawned {
        log::warn!("unable to start the agent artifact poll: {err}");
    }
    stop
}

fn spawn_agent_observer_timer(mux_instance_id: usize) -> Sender<PaneId> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut deadlines = HashMap::<PaneId, Instant>::new();
        loop {
            let received = match deadlines.values().min().copied() {
                Some(deadline) => {
                    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                }
                None => match rx.recv() {
                    Ok(pane_id) => {
                        deadlines.insert(pane_id, Instant::now() + AGENT_HARNESS_REFRESH_THROTTLE);
                        continue;
                    }
                    Err(_) => break,
                },
            };
            match received {
                Ok(pane_id) => {
                    deadlines.insert(pane_id, Instant::now() + AGENT_HARNESS_REFRESH_THROTTLE);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }

            let now = Instant::now();
            let due = deadlines
                .iter()
                .filter_map(|(pane_id, deadline)| (*deadline <= now).then_some(*pane_id))
                .collect::<Vec<_>>();
            for pane_id in &due {
                deadlines.remove(pane_id);
            }
            if due.is_empty() {
                continue;
            }
            promise::spawn::spawn_into_main_thread(async move {
                let Some(mux) = Mux::try_get() else {
                    return;
                };
                if mux.instance_id != mux_instance_id {
                    return;
                }
                for pane_id in due {
                    let should_refresh = {
                        let mut states = mux.agent_observer_state_by_pane.write();
                        let Some(state) = states.get_mut(&pane_id) else {
                            continue;
                        };
                        if !state.trailing_refresh_scheduled {
                            continue;
                        }
                        state.trailing_refresh_scheduled = false;
                        true
                    };
                    if should_refresh {
                        // This is the reconciliation owed by a coalesced hint.
                        // A newer refresh may have run before the hint arrived;
                        // throttling again would discard the only remaining pass.
                        // The scheduler still coalesces with any in-flight work.
                        mux.refresh_agent_runtime_for_pane_with_update_inner(
                            pane_id,
                            false,
                            AgentRefreshPolicy::Immediate,
                            false,
                            |_| {},
                        );
                    }
                }
            })
            .detach();
        }
    });
    tx
}

/// The pane a focused window shows, as passed to
/// `Mux::acknowledge_shown_agent_reply`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShownAgentPane {
    pub tab_id: TabId,
    pub pane_id: PaneId,
    /// Whether the pane mirrors one owned by a server.
    pub mirrored: bool,
}

/// Which shown reply a window checks after a notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShownReplyCheck {
    /// The reply in the window's active tab.
    ActiveTab,
    /// The reply in this tab, only while it is the window's active tab.
    Tab(TabId),
}

impl ShownReplyCheck {
    /// Whether the check applies to a window whose active tab is `active_tab`.
    pub fn covers(self, active_tab: TabId) -> bool {
        match self {
            ShownReplyCheck::ActiveTab => true,
            ShownReplyCheck::Tab(tab_id) => tab_id == active_tab,
        }
    }
}

impl MuxNotification {
    /// Whether this notification may have changed whether the agent a
    /// window shows has an unseen reply, so that the window should check
    /// it with `Mux::acknowledge_shown_agent_reply`.
    pub fn shown_reply_check(&self) -> Option<ShownReplyCheck> {
        match self {
            MuxNotification::WindowInvalidated(_) => Some(ShownReplyCheck::ActiveTab),
            MuxNotification::TabTitleChanged { tab_id, .. } => Some(ShownReplyCheck::Tab(*tab_id)),
            _ => None,
        }
    }
}

/// Which end of the queue of unseen agent responses to visit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttentionQueueEnd {
    Newest,
    Oldest,
}

/// A message typed into a running managed Codex turn and submitted with
/// Enter: the pane's input count right after it and the event store's
/// latest sequence then.
#[derive(Clone, Copy, Debug)]
struct CodexSteer {
    input_generation: u64,
    event_sequence: u64,
    at: Instant,
}

/// How long after a turn completes Codex has to draw a steer it put back in
/// its composer, and how long a steer is followed at most.
const CODEX_STEER_REDRAW: Duration = Duration::from_millis(1500);
const CODEX_STEER_LIFETIME: Duration = Duration::from_secs(600);

/// How long after the last input to a pane a draft in Claude's input box
/// still counts as text the user is typing.
const CLAUDE_DRAFT_IDLE: Duration = Duration::from_secs(60);

/// What a message written to an agent's pane would meet in its input box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentInputBox {
    /// An empty box, or a harness whose box is not read.
    Ready,
    /// A prompt Wakterm typed earlier, which the agent did not take, and
    /// nothing else. `typed_prompt::take_back` clears it.
    UnsentPrompt,
    /// The message would not arrive alone in the box, for this reason.
    Blocked(String),
    /// A draft in Claude's box that nobody has typed into for a while.
    /// Claude can stash it and restore it after the message is submitted.
    IdleClaudeDraft,
    /// Text in Claude's box after a caret at its start, with no recent input
    /// to the pane: a draft the caret was moved back over, or cells left
    /// from an earlier drawing. Pressing End tells them apart, since only a
    /// draft gives the caret somewhere to go.
    ClaudeTextAfterCaret(String),
    /// agy's menu about running out of quota, once the quota has reset or
    /// when it does not tell when that is. Esc closes it.
    AgyQuotaMenu,
    /// agy's feedback survey in place of its input box, which shows that no
    /// turn runs. Its Skip choice closes it and brings the box back.
    AgySurvey,
    /// Grok's empty box while its transcript has the keyboard. Space moves
    /// it to the box.
    GrokTranscriptFocused,
}

fn run_agent_observer_worker(rx: Receiver<AgentObserverCommand>, event_store: AgentEventStore) {
    let mut event_writer = None;
    while let Ok(command) = rx.recv() {
        if event_writer.is_none() {
            match event_store.writer() {
                Ok(writer) => event_writer = Some(writer),
                Err(err) => log::error!("failed to open agent event writer: {err:#}"),
            }
        }
        let mut writer_failed = false;
        match command {
            AgentObserverCommand::Refresh(request) => {
                counter!("mux.agent_observer.refresh.rate").increment(1);
                let started = Instant::now();
                let mut runtime = request.runtime;
                // Stamped before reading, so a write during the read shows as
                // unread afterwards.
                let session_before = runtime.session_path.clone();
                let stamps_before = session_before.as_deref().map(|session| {
                    artifact_stamps(agent_observer_artifact_paths(&runtime.harness, session))
                });
                let mut expected_session = request.expected_session;
                let mut entered_session_at = None;
                let mut opencode_settled = None;
                if let (None, Some(view)) = (&expected_session, &request.opencode_view) {
                    match crate::harness::opencode::shown_session(
                        crate::harness::opencode::db_path(request.metadata.adopted_pid),
                        &request.metadata.declared_cwd,
                        runtime.session_path.as_deref(),
                        view,
                    ) {
                        Ok(Some(session)) => {
                            entered_session_at = session.entered_at;
                            opencode_settled = session.shown.then(|| OpencodePane {
                                left_at: view.left_at,
                                sent: view.sent.clone(),
                                last_sent: None,
                            });
                            expected_session = Some(ExpectedAgentSession {
                                harness: AgentHarness::Opencode,
                                session_id: session.session_id,
                            });
                        }
                        Ok(None) => {}
                        Err(err) => log::debug!(
                            "finding the session agent {} shows: {err:#}",
                            request.metadata.name
                        ),
                    }
                }
                refresh_runtime_from_harness_with_expected_session(
                    &mut runtime,
                    &request.metadata,
                    expected_session.as_ref(),
                );
                if request.adopted {
                    if let Some(writer) = event_writer.as_mut() {
                        match writer.observe_agent(&request.metadata, &runtime, entered_session_at)
                        {
                            Ok(observed) => apply_agent_event_observation(&mut runtime, observed),
                            Err(err) => {
                                log::error!("failed to persist agent observation events: {err:#}");
                                writer_failed = true;
                            }
                        }
                    }
                }
                let refresh_elapsed = started.elapsed();
                if refresh_elapsed >= AGENT_OBSERVATION_SLOW {
                    log::warn!(
                        "observing agent {} took {:.1} s, which delayed every other agent's events",
                        request.metadata.name,
                        refresh_elapsed.as_secs_f64()
                    );
                }
                let queue_delay = started.saturating_duration_since(request.requested_at);
                histogram!("mux.agent_observer.refresh.latency").record(refresh_elapsed);
                histogram!("mux.agent_observer.refresh.queue_delay").record(queue_delay);

                let observed_stamps = stamps_before
                    .filter(|_| !writer_failed && runtime.session_path == session_before);
                let update = AgentObserverUpdate {
                    pane_id: request.pane_id,
                    generation: request.generation,
                    process: request
                        .metadata
                        .adopted_pid
                        .zip(request.metadata.adopted_start_time),
                    runtime,
                    queue_delay,
                    refresh_elapsed,
                    schedule_trailing_refresh: request.schedule_trailing_refresh,
                    observed_stamps,
                    opencode_settled,
                };

                promise::spawn::spawn_into_main_thread(async move {
                    if let Some(mux) = Mux::try_get() {
                        mux.apply_agent_observer_update(update);
                    }
                })
                .detach();
            }
            AgentObserverCommand::PrimeAdoption {
                metadata,
                runtime,
                result_tx,
            } => {
                let result = event_writer
                    .as_mut()
                    .context("agent event writer is unavailable")
                    .and_then(|writer| writer.observe_agent(&metadata, &runtime, None).map(|_| ()));
                writer_failed = result.is_err();
                let _ = result_tx.send(result);
            }
            AgentObserverCommand::Unavailable {
                metadata,
                observed_at,
                reason,
            } => {
                if let Some(writer) = event_writer.as_mut() {
                    if let Err(err) = writer.record_unavailable(&metadata, observed_at, &reason) {
                        log::error!("failed to persist unavailable agent event: {err:#}");
                        writer_failed = true;
                    }
                }
            }
            AgentObserverCommand::ClaudeMenu {
                metadata,
                shown_at,
                menu,
            } => {
                if let Some(writer) = event_writer.as_mut() {
                    if let Err(err) = writer.record_claude_menu(&metadata, shown_at, &menu) {
                        log::error!("failed to persist Claude's menu: {err:#}");
                        writer_failed = true;
                    }
                }
            }
            AgentObserverCommand::ClaudeScreenQuestion {
                metadata,
                shown_at,
                question,
            } => {
                if let Some(writer) = event_writer.as_mut() {
                    if let Err(err) =
                        writer.record_claude_screen_question(&metadata, shown_at, &question)
                    {
                        log::error!("failed to persist Claude's question: {err:#}");
                        writer_failed = true;
                    }
                }
            }
            AgentObserverCommand::DevinPrompt {
                metadata,
                shown_at,
                prompt,
            } => {
                if let Some(writer) = event_writer.as_mut() {
                    if let Err(err) = writer.record_devin_prompt(&metadata, shown_at, &prompt) {
                        log::error!("failed to persist Devin's permission prompt: {err:#}");
                        writer_failed = true;
                    }
                }
            }
            AgentObserverCommand::AgyQuota {
                metadata,
                seen_at,
                failed_step,
                detail,
            } => {
                if let Some(writer) = event_writer.as_mut() {
                    if let Err(err) =
                        writer.record_agy_quota(&metadata, seen_at, failed_step, &detail)
                    {
                        log::error!("failed to persist agy's quota limit: {err:#}");
                        writer_failed = true;
                    }
                }
            }
            AgentObserverCommand::AgyPrompt {
                metadata,
                shown_at,
                prompt,
                message,
            } => {
                if let Some(writer) = event_writer.as_mut() {
                    if let Err(err) =
                        writer.record_agy_prompt(&metadata, shown_at, &prompt, message.as_deref())
                    {
                        log::error!("failed to persist agy's permission prompt: {err:#}");
                        writer_failed = true;
                    }
                }
            }
            AgentObserverCommand::CodexAppServerNotification {
                metadata,
                runtime,
                message,
            } => {
                if let Some(writer) = event_writer.as_mut() {
                    if let Err(err) =
                        writer.observe_codex_app_server_notification(&metadata, &runtime, &message)
                    {
                        log::error!("failed to persist Codex app-server agent events: {err:#}");
                        writer_failed = true;
                    }
                }
            }
        }
        if writer_failed {
            event_writer = None;
        }
    }
}

/// When the agent last got a message or completed a turn.
fn last_activity_at(runtime: &AgentRuntimeSnapshot) -> Option<DateTime<Utc>> {
    runtime.last_turn_completed_at.max(runtime.last_message_at)
}

fn apply_agent_event_observation(
    runtime: &mut AgentRuntimeSnapshot,
    observed: AgentEventObservation,
) {
    runtime.last_message_at = runtime.last_message_at.max(observed.last_message_at);
    // Claude's transcript is read only as far back as its latest text, which
    // during a turn is a note between tool calls and not the turn's end.
    if runtime.harness == AgentHarness::Claude
        && (runtime.turn_state == crate::agent::AgentTurnState::WaitingOnAgent
            || runtime
                .turn_phase
                .as_deref()
                .is_some_and(|phase| phase.starts_with(crate::agent::CLAUDE_WAITING_PHASE_PREFIX)))
    {
        runtime.last_turn_completed_at = observed.last_turn_ended_at;
    }
    if let Some(update) = observed.update {
        apply_agent_event_runtime_update(runtime, update);
    }
}

fn apply_agent_event_runtime_update(
    runtime: &mut AgentRuntimeSnapshot,
    update: AgentEventRuntimeUpdate,
) {
    if runtime
        .observed_turn
        .as_ref()
        .is_some_and(|turn| turn.provider_turn_id != update.turn_id)
    {
        return;
    }

    runtime.observed_at = runtime.observed_at.max(update.observed_at);
    runtime.turn_state = update.turn_state;
    let completed = !matches!(&update.outcome, AgentObservedTurnOutcome::Running);
    if completed {
        runtime.last_turn_completed_at = Some(update.observed_at);
        runtime.turn_phase = Some(
            if matches!(&update.outcome, AgentObservedTurnOutcome::Completed) {
                "complete"
            } else {
                "aborted"
            }
            .to_string(),
        );
    }

    if let Some(turn) = runtime.observed_turn.as_mut() {
        turn.outcome = update.outcome;
        turn.completed_at = completed.then_some(update.observed_at);
        if update.final_message.is_some() {
            turn.final_message = update.final_message;
        }
    } else {
        runtime.observed_turn = Some(AgentObservedTurn {
            provider_turn_id: update.turn_id,
            outcome: update.outcome,
            started_at: None,
            completed_at: completed.then_some(update.observed_at),
            started_cursor: None,
            latest_cursor: None,
            primary_user_message_sha256: None,
            user_message_count: 0,
            final_message: update.final_message,
        });
    }
    finalize_runtime_snapshot(runtime);
}

lazy_static::lazy_static! {
    static ref MUX: Mutex<Option<Arc<Mux>>> = Mutex::new(None);
}

#[cfg(test)]
lazy_static::lazy_static! {
    pub(crate) static ref TEST_MUX_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
}

#[cfg(test)]
pub(crate) struct TestMuxGuard;

#[cfg(test)]
impl Drop for TestMuxGuard {
    fn drop(&mut self) {
        Mux::shutdown();
    }
}

pub struct MuxWindowBuilder {
    window_id: WindowId,
    activity: Option<Activity>,
    notified: bool,
}

impl MuxWindowBuilder {
    fn notify(&mut self) {
        if self.notified {
            return;
        }
        self.notified = true;
        let activity = self.activity.take().unwrap();
        let window_id = self.window_id;
        let mux = Mux::get();
        if mux.is_main_thread() {
            // If we're already on the mux thread, just send the notification
            // immediately.
            // This is super important for Wayland; if we push it to the
            // spawn queue below then the extra milliseconds of delay
            // causes it to get confused and shutdown the connection!?
            mux.notify(MuxNotification::WindowCreated(window_id));
        } else {
            promise::spawn::spawn_into_main_thread(async move {
                if let Some(mux) = Mux::try_get() {
                    mux.notify(MuxNotification::WindowCreated(window_id));
                    drop(activity);
                }
            })
            .detach();
        }
    }
}

impl Drop for MuxWindowBuilder {
    fn drop(&mut self) {
        self.notify();
    }
}

impl std::ops::Deref for MuxWindowBuilder {
    type Target = WindowId;

    fn deref(&self) -> &WindowId {
        &self.window_id
    }
}

impl Mux {
    pub fn new(default_domain: Option<Arc<dyn Domain>>) -> Self {
        #[cfg(test)]
        let agent_state_path = std::env::temp_dir().join(format!(
            "wakterm-agent-test-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        #[cfg(not(test))]
        let agent_state_path = config::DATA_DIR.join("agent-requests.sqlite3");
        Self::new_with_agent_state_path(default_domain, agent_state_path)
    }

    #[doc(hidden)]
    pub fn new_with_agent_state_path(
        default_domain: Option<Arc<dyn Domain>>,
        agent_state_path: std::path::PathBuf,
    ) -> Self {
        let mut domains = HashMap::new();
        let mut domains_by_name = HashMap::new();
        if let Some(default_domain) = default_domain.as_ref() {
            domains.insert(default_domain.domain_id(), Arc::clone(default_domain));

            domains_by_name.insert(
                default_domain.domain_name().to_string(),
                Arc::clone(default_domain),
            );
        }

        let agent = if config::configuration().mux_enable_ssh_agent {
            Some(AgentProxy::new())
        } else {
            None
        };
        let agent_event_store = AgentEventStore::new(agent_state_path.clone());
        let agent_observer_tx = spawn_agent_observer_worker(agent_event_store.clone());
        let agent_output_reader = agent_service::AgentOutputReader::new();

        let instance_id = MUX_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let agent_observer_timer_tx = spawn_agent_observer_timer(instance_id);
        let _agent_artifact_poll = spawn_agent_artifact_poll(instance_id);
        Self {
            instance_id,
            tabs: RwLock::new(HashMap::new()),
            panes: RwLock::new(HashMap::new()),
            mirrored_agent_harness_by_pane: RwLock::new(HashMap::new()),
            mirrored_agent_cwd_by_pane: RwLock::new(HashMap::new()),
            mirrored_agent_snapshot_by_pane: RwLock::new(HashMap::new()),
            mirrored_agent_badge_by_tab: RwLock::new(HashMap::new()),
            mirrored_tab_rss_bytes: RwLock::new(HashMap::new()),
            tab_resource_status_cache: Mutex::new(TabResourceStatusCache::default()),
            codex_process_memory_cache: codex_process_memory::CodexProcessMemoryCache::default(),
            mirrored_codex_process_memory: RwLock::new(HashMap::new()),
            agent_panes_by_name: RwLock::new(HashMap::new()),
            agent_metadata_by_pane: RwLock::new(HashMap::new()),
            detected_agent_panes: RwLock::new(HashSet::new()),
            agent_adoption_candidates: RwLock::new(HashMap::new()),
            pending_agent_restores: RwLock::new(HashMap::new()),
            failed_agent_restores: RwLock::new(HashMap::new()),
            agent_artifact_watcher: Mutex::new(AgentArtifactWatcherState::new()),
            last_detected_agent_full_scan: Mutex::new(None),
            agent_runtime_by_pane: RwLock::new(HashMap::new()),
            agent_observer_state_by_pane: RwLock::new(HashMap::new()),
            agent_observer_generation_by_pane: RwLock::new(HashMap::new()),
            agent_request_store: AgentRequestStore::new(agent_state_path.clone()),
            agent_admission_store: agent_admission::AgentAdmissionStore::new(
                agent_state_path.clone(),
            ),
            agent_reminder_store: agent_reminder::AgentReminderStore::new(agent_state_path),
            agent_event_store,
            pending_agent_approvals: RwLock::new(HashMap::new()),
            agent_output_reader,
            agent_input_by_pane: RwLock::new(HashMap::new()),
            claude_stale_box_text: RwLock::new(HashMap::new()),
            typed_prompts: Mutex::new(HashMap::new()),
            set_aside_drafts: Mutex::new(HashMap::new()),
            frozen_agents: Mutex::new(HashMap::new()),
            agent_thawed_at: Mutex::new(HashMap::new()),
            claude_menus: Mutex::new(HashMap::new()),
            devin_prompts: Mutex::new(HashMap::new()),
            agy_prompts: Mutex::new(HashMap::new()),
            agy_quotas: Mutex::new(HashMap::new()),
            claude_screen_questions: Mutex::new(HashMap::new()),
            codex_steers: Mutex::new(HashMap::new()),
            agent_freeze_started: Mutex::new(None),
            agent_attention_seen_at: RwLock::new(HashMap::new()),
            opencode_panes: Mutex::new(HashMap::new()),
            windows: RwLock::new(HashMap::new()),
            default_domain: RwLock::new(default_domain),
            domains_by_name: RwLock::new(domains_by_name),
            domains: RwLock::new(domains),
            subscribers: RwLock::new(HashMap::new()),
            notification_rate: Mutex::new(Default::default()),
            pending_pane_output_notifications: Mutex::new(HashSet::new()),
            banner: RwLock::new(None),
            clients: RwLock::new(HashMap::new()),
            client_views: RwLock::new(HashMap::new()),
            tab_sizes_to_apply: Mutex::new(TabSizeQueue::default()),
            client_window_sizes: RwLock::new(HashMap::new()),
            identity: RwLock::new(None),
            num_panes_by_workspace: RwLock::new(HashMap::new()),
            main_thread_id: std::thread::current().id(),
            agent_observer_tx,
            agent_observer_timer_tx,
            _agent_artifact_poll,
            codex_app_server: codex_app_server::CodexAppServer::new(instance_id),
            pane_tokens: RwLock::new(HashMap::new()),
            resume_tokens: RwLock::new(HashMap::new()),
            agent,
        }
    }

    pub fn pane_token(&self, pane_id: PaneId) -> Option<String> {
        self.pane_tokens.read().get(&pane_id).cloned()
    }

    /// Choose the pane's durable token for a new pane process. A restored
    /// pane passes its saved token through `RESTORED_PANE_TOKEN_ENV`, which
    /// is removed so the shell and its children never see or inherit it.
    pub(crate) fn assign_pane_token(&self, pane_id: PaneId, cmd: &mut CommandBuilder) {
        let restored = cmd
            .get_env(RESTORED_PANE_TOKEN_ENV)
            .and_then(|token| token.to_str())
            .and_then(|token| uuid::Uuid::parse_str(token).ok());
        cmd.env_remove(RESTORED_PANE_TOKEN_ENV);
        // A pane spawned from inside another pane must not inherit that
        // pane's history owner, which would disable its own pane history.
        cmd.env_remove("WAKTERM_PANE_HISTORY_OWNER");
        let token = self
            .pane_tokens
            .write()
            .entry(pane_id)
            .or_insert_with(|| restored.unwrap_or_else(uuid::Uuid::new_v4).to_string())
            .clone();
        cmd.env(PANE_TOKEN_ENV, token);
        // A secret for this process only, unlike the durable pane token,
        // which hooks and children read.
        let resume_token = terminal_resume::new_token();
        cmd.env(terminal_resume::TOKEN_ENV, &resume_token);
        self.resume_tokens.write().insert(pane_id, resume_token);
    }

    /// The thread the pane's program `pid` reports it shows with OSC 7577,
    /// when the report verifies with the pane's token and came from `pid`.
    pub fn reported_thread(&self, pane_id: PaneId, pid: u32) -> Option<String> {
        self.reported_resume(pane_id, pid)?
            .thread()
            .map(str::to_string)
    }

    /// The pane's OSC 7577 report, when it verifies with the pane's token
    /// and came from its program `pid`.
    fn reported_resume(&self, pane_id: PaneId, pid: u32) -> Option<terminal_resume::ResumeReport> {
        let token = self.resume_tokens.read().get(&pane_id).cloned()?;
        let payload = self.get_pane(pane_id)?.resume_report()?;
        terminal_resume::verify(&payload, &token).filter(|report| report.pid == pid)
    }

    /// What the pane's program reports of itself, with the session its
    /// process `pid` shows.
    pub(crate) fn pane_reports(&self, pane_id: PaneId, pid: Option<u32>) -> agent::PaneReports {
        agent::PaneReports {
            status: self
                .get_pane(pane_id)
                .and_then(|pane| pane.program_status()),
            resume: pid.and_then(|pid| self.reported_resume(pane_id, pid)),
        }
    }

    /// The command that starts the Pi in the pane again. Pi's own report has
    /// it, since its process does not show its arguments.
    fn reported_pi_command(&self, pane_id: PaneId, pid: Option<u32>) -> Option<String> {
        harness::pi::launch_command(&self.reported_resume(pane_id, pid?)?)
    }

    pub fn prepare_codex_app_server_launch(
        &self,
        request: codex_app_server::PrepareCodexLaunch,
    ) -> anyhow::Result<codex_app_server::PreparedCodexLaunch> {
        self.codex_app_server.prepare(request)
    }

    pub fn promote_connected_codex_app_server(
        &self,
        pane_id: PaneId,
        expected_thread_id: &str,
    ) -> anyhow::Result<AgentMetadata> {
        let existing = self
            .get_agent_metadata_for_pane(pane_id)
            .with_context(|| format!("pane {pane_id} must be adopted before managed promotion"))?;
        let existing_origin = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .map(|runtime| AgentOrigin::for_registered_transport(&runtime.transport))
            .context("adopted agent runtime is missing")?;
        anyhow::ensure!(
            existing_origin == AgentOrigin::Adopted,
            "agent {} must be adopted before managed promotion",
            existing.name
        );
        anyhow::ensure!(
            existing.codex_app_server.is_none(),
            "agent {} is already managed by the Codex app-server",
            existing.name
        );
        let pane = self
            .get_pane(pane_id)
            .with_context(|| format!("pane {pane_id} is invalid"))?;
        anyhow::ensure!(!pane.is_dead(), "pane {pane_id} is not live");
        let before = pane
            .get_foreground_process_info(CachePolicy::FetchImmediate)
            .as_ref()
            .and_then(remote_codex_tui)
            .context("live pane is not an exact remote Codex resume TUI")?;
        anyhow::ensure!(
            before.thread_id == expected_thread_id,
            "live Codex TUI is attached to thread {}, not {}",
            before.thread_id,
            expected_thread_id
        );

        let prepared = self.codex_app_server.attach_existing(
            codex_app_server::PrepareCodexLaunch {
                name: existing.name.clone(),
                cwd: existing.declared_cwd.clone(),
                resume_thread_id: Some(expected_thread_id.to_string()),
                tui_args: before.tui_args.clone(),
            },
            &before.endpoint,
        )?;

        let after = pane
            .get_foreground_process_info(CachePolicy::FetchImmediate)
            .as_ref()
            .and_then(remote_codex_tui)
            .context("remote Codex TUI exited while promotion was being verified")?;
        anyhow::ensure!(
            after == before,
            "remote Codex TUI changed while promotion was being verified"
        );

        let mut metadata = (*existing).clone();
        metadata.launch_cmd = prepared.session.executable.clone();
        metadata.adopted_pid = None;
        metadata.adopted_start_time = None;
        metadata.codex_app_server = Some(prepared.session);
        self.set_managed_codex_metadata_with_initial_refresh(pane_id, metadata.clone())?;
        Ok(metadata)
    }

    pub(crate) fn apply_codex_app_server_notification(&self, message: &serde_json::Value) {
        self.codex_app_server.record_notification(message);
        self.capture_agent_approval(message);
        self.expire_agent_approval(message);
        codex_app_server::apply_notification_to_runtime(self, message);
    }

    pub(crate) fn rebind_codex_app_server_pane(
        &self,
        old_thread_id: &str,
        new_thread_id: &str,
        new_session_id: &str,
        bootstrap: &serde_json::Value,
    ) -> anyhow::Result<PaneId> {
        anyhow::ensure!(
            old_thread_id != new_thread_id,
            "Codex TUI thread did not change"
        );
        let (pane_id, mut metadata) = {
            let metadata_by_pane = self.agent_metadata_by_pane.read();
            let mut matches = metadata_by_pane
                .iter()
                .filter(|(_, metadata)| {
                    metadata
                        .codex_app_server
                        .as_ref()
                        .is_some_and(|session| session.thread_id == old_thread_id)
                })
                .map(|(pane_id, metadata)| (*pane_id, (**metadata).clone()));
            let matched = matches.next().with_context(|| {
                format!("no managed pane is bound to Codex thread {old_thread_id}")
            })?;
            anyhow::ensure!(
                matches.next().is_none(),
                "multiple managed panes are bound to Codex thread {old_thread_id}"
            );
            matched
        };
        anyhow::ensure!(
            !self
                .agent_metadata_by_pane
                .read()
                .iter()
                .any(|(other_pane_id, other)| {
                    *other_pane_id != pane_id
                        && other
                            .codex_app_server
                            .as_ref()
                            .is_some_and(|session| session.thread_id == new_thread_id)
                }),
            "Codex thread {new_thread_id} is already bound to another pane"
        );

        let session = metadata
            .codex_app_server
            .as_mut()
            .expect("matched metadata has a Codex app-server session");
        session.thread_id = new_thread_id.to_string();
        session.session_id = new_session_id.to_string();
        self.codex_app_server.record_thread_bootstrap(bootstrap);
        self.agent_metadata_by_pane
            .write()
            .insert(pane_id, Arc::new(metadata));

        if let Some(runtime) = self.agent_runtime_by_pane.write().get_mut(&pane_id) {
            runtime.transport = AgentTransport::CodexAppServerTui;
            runtime.harness = AgentHarness::Codex;
            runtime.harness_mode = Some("app-server-tui".to_string());
            runtime.session_path = None;
            runtime.turn_state = AgentTurnState::Unknown;
            runtime.turn_phase = None;
            runtime.attention_reason = None;
            runtime.progress_summary = None;
            runtime.observed_turn = None;
            // Kept when the new thread has no completed turn yet.
            let last_turn = runtime.last_turn_completed_at.take();
            runtime.observer_error = None;
            runtime.observed_at = Utc::now();
            self.codex_app_server.prime_runtime(new_thread_id, runtime);
            runtime.last_turn_completed_at = runtime.last_turn_completed_at.or(last_turn);
            finalize_runtime_snapshot(runtime);
            runtime.status = derive_runtime_status(runtime);
        }

        self.codex_app_server.unsubscribe(old_thread_id);
        crate::session_persistence::request_session_save();
        self.notify(MuxNotification::AgentMetadataChanged {
            pane_id,
            metadata: self
                .get_agent_metadata_for_pane(pane_id)
                .map(|metadata| (*metadata).clone()),
        });
        if let Some((_, _, tab_id)) = self.resolve_pane_id(pane_id) {
            self.notify_tab_title_changed(tab_id);
        }
        Ok(pane_id)
    }

    pub(crate) fn apply_codex_tui_notification(
        &self,
        thread_id: &str,
        message: &serde_json::Value,
    ) {
        if codex_app_server::notification_thread_id(message) != Some(thread_id) {
            return;
        }
        if !self.agent_metadata_by_pane.read().values().any(|metadata| {
            metadata
                .codex_app_server
                .as_ref()
                .is_some_and(|session| session.thread_id == thread_id)
        }) {
            return;
        }
        self.apply_codex_app_server_notification(message);
    }

    pub(crate) fn persist_codex_app_server_notification(
        &self,
        metadata: AgentMetadata,
        runtime: AgentRuntimeSnapshot,
        message: serde_json::Value,
    ) {
        if let Err(err) =
            self.agent_observer_tx
                .send(AgentObserverCommand::CodexAppServerNotification {
                    metadata,
                    runtime,
                    message,
                })
        {
            log::error!("failed to queue Codex app-server agent events: {err}");
        }
    }

    pub(crate) fn codex_app_server_disconnected(&self) {
        self.codex_app_server.mark_disconnected();
        let managed: Vec<_> = self
            .agent_metadata_by_pane
            .read()
            .iter()
            .filter_map(|(pane_id, metadata)| {
                metadata.codex_app_server.as_ref().map(|session| {
                    (
                        *pane_id,
                        codex_app_server::RecoveryThread {
                            name: metadata.name.clone(),
                            cwd: metadata.declared_cwd.clone(),
                            session: session.clone(),
                        },
                    )
                })
            })
            .collect();
        let recovery = self.codex_app_server.recover(
            &managed
                .iter()
                .map(|(_, thread)| thread.clone())
                .collect::<Vec<_>>(),
        );
        let mut runtimes = self.agent_runtime_by_pane.write();
        for (pane_id, thread) in &managed {
            if let Some(runtime) = runtimes.get_mut(pane_id) {
                let error = match recovery.as_ref() {
                    Err(err) => Some(format!("{err:#}")),
                    Ok(failures) => failures.get(&thread.session.thread_id).cloned(),
                };
                if let Some(error) = error {
                    runtime.status = crate::agent::AgentStatus::Errored;
                    runtime.observer_error =
                        Some(format!("shared Codex app-server recovery failed: {error}"));
                } else {
                    runtime.observer_error = None;
                    self.codex_app_server
                        .prime_runtime(&thread.session.thread_id, runtime);
                }
                runtime.observed_at = Utc::now();
            }
        }
        drop(runtimes);
        let pane_ids: Vec<_> = self
            .agent_metadata_by_pane
            .read()
            .iter()
            .filter_map(|(pane_id, metadata)| metadata.codex_app_server.as_ref().map(|_| *pane_id))
            .collect();
        for pane_id in pane_ids {
            if let Some((_, _, tab_id)) = self.resolve_pane_id(pane_id) {
                self.notify_tab_title_changed(tab_id);
            }
        }
    }

    /// Recover unfinished registrations and begin one authoritative mux runtime
    /// epoch for durable agent lifecycle projection. Call this once for a mux
    /// that will serve Agent API clients, before accepting requests.
    pub fn start_agent_event_runtime_epoch(&self) -> anyhow::Result<()> {
        self.agent_request_store.recover_registered()?;
        self.agent_event_store.start_runtime_epoch()
    }

    fn get_default_workspace(&self) -> String {
        let config = configuration();
        config
            .default_workspace
            .as_deref()
            .unwrap_or(DEFAULT_WORKSPACE)
            .to_string()
    }

    pub fn is_main_thread(&self) -> bool {
        std::thread::current().id() == self.main_thread_id
    }

    fn recompute_pane_count(&self) {
        let mut count = HashMap::new();
        for window in self.windows.read().values() {
            let workspace = window.get_workspace();
            for tab in window.iter() {
                *count.entry(workspace.to_string()).or_insert(0) += match tab.count_panes() {
                    Some(n) => n,
                    None => {
                        // Busy: abort this and we'll retry later
                        return;
                    }
                };
            }
        }
        *self.num_panes_by_workspace.write() = count;
    }

    pub fn client_had_input(&self, client_id: &ClientId) {
        let became_newest = {
            let mut clients = self.clients.write();
            let newest = clients
                .values()
                .filter(|client| client.shows_tabs)
                .max_by_key(|client| client.last_input)
                .map(|client| client.client_id.clone());
            clients.get_mut(client_id).is_some_and(|info| {
                info.update_last_input();
                info.shows_tabs && newest.as_deref() != Some(client_id)
            })
        };
        // The client in use wins the tabs it shares with another client.
        if became_newest && self.client_window_sizes.read().contains_key(client_id) {
            promise::spawn::spawn_into_main_thread(async {
                if let Some(mux) = Mux::try_get() {
                    mux.resolve_tab_sizes();
                }
            })
            .detach();
        }
        if let Some(agent) = &self.agent {
            agent.update_target();
        }
    }

    pub fn record_input_for_current_identity(&self) {
        if let Some(ident) = self.identity.read().as_ref() {
            self.client_had_input(ident);
        }
    }

    pub fn active_view_id(&self) -> Option<Arc<ClientViewId>> {
        let ident = self.identity.read().clone()?;
        self.active_view_id_for_client(ident.as_ref())
    }

    pub fn active_view_id_for_client(&self, client_id: &ClientId) -> Option<Arc<ClientViewId>> {
        self.clients
            .read()
            .get(client_id)
            .map(|info| info.view_id.clone())
    }

    pub fn client_window_view_state_for_view(
        &self,
        view_id: &ClientViewId,
    ) -> HashMap<WindowId, ClientWindowViewState> {
        self.client_views
            .read()
            .get(view_id)
            .map(|state| state.windows.clone())
            .unwrap_or_default()
    }

    pub fn client_window_view_state_for_current_identity(
        &self,
    ) -> HashMap<WindowId, ClientWindowViewState> {
        self.active_view_id()
            .map(|view_id| self.client_window_view_state_for_view(view_id.as_ref()))
            .unwrap_or_default()
    }

    pub fn set_agent_metadata(
        &self,
        pane_id: PaneId,
        metadata: AgentMetadata,
    ) -> anyhow::Result<()> {
        self.set_agent_metadata_with_initial_refresh(pane_id, metadata)
    }

    pub fn restore_agent_metadata(
        &self,
        pane_id: PaneId,
        metadata: AgentMetadata,
    ) -> anyhow::Result<()> {
        if metadata.codex_app_server.is_some() {
            self.set_managed_codex_metadata_with_initial_refresh(pane_id, metadata)
        } else {
            self.set_agent_metadata_with_initial_refresh(pane_id, metadata)
        }
    }

    pub fn register_agent_restore_intent(
        &self,
        pane_id: PaneId,
        harness: AgentHarness,
        metadata: AgentMetadata,
        session_id: String,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.get_pane(pane_id).is_some(),
            "pane {} is invalid",
            pane_id
        );
        anyhow::ensure!(
            harness.restorable(),
            "automatic restore is not implemented for {:?}",
            harness
        );
        anyhow::ensure!(
            infer_harness(&metadata.launch_cmd, None) == harness,
            "restore requires a launch command for {:?}",
            harness
        );
        anyhow::ensure!(
            !session_id.trim().is_empty(),
            "agent session ID must not be empty"
        );
        self.pending_agent_restores.write().insert(
            pane_id,
            PendingAgentRestore {
                harness,
                metadata,
                session_id,
            },
        );
        crate::session_persistence::request_session_save();
        Ok(())
    }

    /// Looks for the process of an agent whose pane was restored but which is
    /// not adopted yet. Otherwise that waits until the pane draws something
    /// or a client lists the agents. Returns whether there is such a pane.
    pub fn look_for_restored_agent(&self, agent_id: &str) -> bool {
        let pane_id = self
            .pending_agent_restores
            .read()
            .iter()
            .find(|(_, restore)| restore.metadata.agent_id == agent_id)
            .map(|(pane_id, _)| *pane_id);
        if let Some(pane_id) = pane_id {
            self.record_agent_output(pane_id);
        }
        pane_id.is_some()
    }

    pub(crate) fn agent_restore_intent_for_pane(
        &self,
        pane_id: PaneId,
    ) -> Option<(AgentHarness, AgentMetadata, String)> {
        if let Some(pending) = self.pending_agent_restores.read().get(&pane_id).cloned() {
            return Some((pending.harness, pending.metadata, pending.session_id));
        }
        let metadata = self.get_agent_metadata_for_pane(pane_id)?;
        if let Some(session) = metadata.codex_app_server.as_ref() {
            return Some((
                AgentHarness::Codex,
                (*metadata).clone(),
                session.session_id.clone(),
            ));
        }
        let runtime = self.agent_runtime_by_pane.read().get(&pane_id).cloned()?;
        let harness = runtime.harness;
        if !harness.restorable() {
            return None;
        }
        let session_path = runtime.session_path.as_deref()?;
        let session_id = restorable_session_id(&harness, Path::new(session_path))
            .ok()
            .flatten()?;
        let mut restored_metadata = (*metadata).clone();
        if harness == AgentHarness::Pi {
            // Pi resumes a session only in the folder it belongs to, which
            // is another than the pane's for one opened by its path.
            if let Some(report) = metadata
                .adopted_pid
                .and_then(|pid| self.reported_resume(pane_id, pid))
            {
                if let Some(launch_cmd) = harness::pi::launch_command(&report) {
                    restored_metadata.launch_cmd = launch_cmd;
                }
                if let Some(cwd) = report.cwd {
                    restored_metadata.declared_cwd = cwd;
                }
            }
        } else if let Some(launch_cmd) = self
            .get_pane(pane_id)
            .and_then(|pane| pane.get_foreground_process_info(CachePolicy::AllowStale))
            .as_ref()
            .and_then(|process| native_restore_launch_command(&harness, process))
        {
            restored_metadata.launch_cmd = launch_cmd;
        } else if infer_harness(&restored_metadata.launch_cmd, None) != harness {
            restored_metadata.launch_cmd = default_launch_cmd_for_harness(&harness)?.to_string();
        }
        Some((harness, restored_metadata, session_id))
    }

    pub(crate) fn pane_has_cached_agent_restore_intent(&self, pane_id: PaneId) -> bool {
        if self.pending_agent_restores.read().contains_key(&pane_id) {
            return true;
        }
        if self
            .get_agent_metadata_for_pane(pane_id)
            .is_some_and(|metadata| metadata.codex_app_server.is_some())
        {
            return true;
        }
        self.agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| {
                matches!(runtime.harness, AgentHarness::Claude | AgentHarness::Codex)
                    && runtime.session_path.is_some()
            })
    }

    pub(crate) fn tab_has_cached_agent_restore_intent(&self, tab: &Tab) -> bool {
        tab.iter_panes_ignoring_zoom()
            .iter()
            .any(|position| self.pane_has_cached_agent_restore_intent(position.pane.pane_id()))
    }

    pub fn set_mirrored_agent_metadata(&self, pane_id: PaneId, metadata: Option<&AgentMetadata>) {
        let harness = metadata.and_then(|metadata| {
            let harness = infer_harness(&metadata.launch_cmd, None);
            if matches!(harness, crate::agent::AgentHarness::Unknown) {
                None
            } else {
                Some(harness)
            }
        });
        match harness {
            Some(harness) => {
                self.mirrored_agent_harness_by_pane
                    .write()
                    .insert(pane_id, harness);
            }
            None => {
                self.mirrored_agent_harness_by_pane.write().remove(&pane_id);
            }
        }
        match metadata {
            Some(metadata) => {
                self.mirrored_agent_cwd_by_pane
                    .write()
                    .insert(pane_id, metadata.declared_cwd.clone());
            }
            None => {
                self.mirrored_agent_cwd_by_pane.write().remove(&pane_id);
            }
        }
    }

    pub fn set_mirrored_agent_badge(&self, tab_id: TabId, badge: AgentTabBadgeState) {
        if badge == AgentTabBadgeState::default() {
            self.mirrored_agent_badge_by_tab.write().remove(&tab_id);
        } else {
            self.mirrored_agent_badge_by_tab
                .write()
                .insert(tab_id, badge);
        }
    }

    pub fn set_mirrored_tab_rss(&self, tab_id: TabId, rss_bytes: Option<u64>) {
        match rss_bytes {
            Some(rss_bytes) => {
                self.mirrored_tab_rss_bytes
                    .write()
                    .insert(tab_id, rss_bytes);
            }
            None => {
                self.mirrored_tab_rss_bytes.write().remove(&tab_id);
            }
        }
        self.invalidate_tab_resource_status();
    }

    pub fn set_mirrored_agent_snapshot(&self, pane_id: PaneId, snapshot: Option<AgentSnapshot>) {
        match snapshot {
            Some(snapshot) => {
                self.mirrored_agent_snapshot_by_pane
                    .write()
                    .insert(pane_id, snapshot);
            }
            None => {
                self.mirrored_agent_snapshot_by_pane
                    .write()
                    .remove(&pane_id);
            }
        }
    }

    /// Atomically replace one remote domain's agent status snapshot.
    /// Readers see either the complete old snapshot or the complete new one.
    pub fn replace_mirrored_agent_snapshots_for_domain(
        &self,
        domain_id: DomainId,
        snapshots: Vec<AgentSnapshot>,
    ) {
        debug_assert!(
            snapshots
                .iter()
                .all(|snapshot| snapshot.domain_id == domain_id),
            "mirrored agent snapshot belongs to a different domain"
        );

        let changed_windows = {
            let mut current = self.mirrored_agent_snapshot_by_pane.write();
            let before = Self::latest_by_tab(
                current
                    .values()
                    .filter(|snapshot| snapshot.domain_id == domain_id),
                last_activity_at,
            );
            current.retain(|_, snapshot| snapshot.domain_id != domain_id);
            current.extend(
                snapshots
                    .into_iter()
                    .map(|snapshot| (snapshot.pane_id, snapshot)),
            );
            let after = Self::latest_by_tab(
                current
                    .values()
                    .filter(|snapshot| snapshot.domain_id == domain_id),
                last_activity_at,
            );
            before
                .keys()
                .chain(after.keys())
                .filter(|key| before.get(key) != after.get(key))
                .map(|(window_id, _tab_id)| *window_id)
                .collect::<BTreeSet<_>>()
        };
        // Tab bars read these times to order tabs by activity.
        for window_id in changed_windows {
            self.notify(MuxNotification::WindowInvalidated(window_id));
        }
    }

    /// The newest time `time_of` gives for the agents in each tab.
    fn latest_by_tab<'a>(
        snapshots: impl Iterator<Item = &'a AgentSnapshot>,
        time_of: fn(&AgentRuntimeSnapshot) -> Option<DateTime<Utc>>,
    ) -> HashMap<(WindowId, TabId), DateTime<Utc>> {
        let mut latest = HashMap::new();
        for snapshot in snapshots {
            if let Some(at) = time_of(&snapshot.runtime) {
                latest
                    .entry((snapshot.window_id, snapshot.tab_id))
                    .and_modify(|latest: &mut DateTime<Utc>| *latest = (*latest).max(at))
                    .or_insert(at);
            }
        }
        latest
    }

    /// A window's visible tabs ordered by when an agent in them last got a
    /// message or completed a turn, newest first. A tab whose agents have
    /// done neither sorts by when the newest of them started its turn, or
    /// was adopted, so a new agent sorts among the recently active ones.
    /// Tabs without an agent follow in tab order.
    pub fn visible_tab_ids_by_activity(&self, window_id: WindowId) -> Vec<TabId> {
        let Some(mut tab_ids) = self.get_window(window_id).map(|window| {
            window
                .iter_visible()
                .map(|tab| tab.tab_id())
                .collect::<Vec<_>>()
        }) else {
            return vec![];
        };
        let activity = self.latest_agent_time_by_tab(window_id, last_activity_at);
        let starts = self.first_turn_started_at_by_tab(window_id);
        // The stable sort keeps tab order among equal times and among tabs
        // without a time, which sort after every tab with one.
        tab_ids.sort_by_key(|tab_id| {
            std::cmp::Reverse(activity.get(tab_id).or(starts.get(tab_id)).copied())
        });
        tab_ids
    }

    /// For each tab of a window with an agent that has not completed a turn
    /// or been seen to get a message, when the newest such agent started its turn, or was adopted
    /// when it has not started one: from local agents and mirrored ones.
    fn first_turn_started_at_by_tab(&self, window_id: WindowId) -> HashMap<TabId, DateTime<Utc>> {
        fn started(
            metadata: &AgentMetadata,
            runtime: &AgentRuntimeSnapshot,
        ) -> Option<DateTime<Utc>> {
            if last_activity_at(runtime).is_some() {
                return None;
            }
            Some(
                runtime
                    .observed_turn
                    .as_ref()
                    .and_then(|turn| turn.started_at)
                    .unwrap_or(metadata.created_at),
            )
        }
        let mut latest = HashMap::<TabId, DateTime<Utc>>::new();
        let mut record = |tab_id: TabId, at: DateTime<Utc>| {
            let entry = latest.entry(tab_id).or_insert(at);
            *entry = (*entry).max(at);
        };
        let Some(tabs) = self
            .get_window(window_id)
            .map(|window| window.iter().cloned().collect::<Vec<_>>())
        else {
            return latest;
        };
        // Metadata before runtimes, the order every reader of both takes.
        let metadata = self.agent_metadata_by_pane.read();
        let runtimes = self.agent_runtime_by_pane.read();
        for tab in &tabs {
            for pos in tab.iter_panes_ignoring_zoom() {
                let pane_id = pos.pane.pane_id();
                if let (Some(metadata), Some(runtime)) =
                    (metadata.get(&pane_id), runtimes.get(&pane_id))
                {
                    if let Some(at) = started(metadata, runtime) {
                        record(tab.tab_id(), at);
                    }
                }
            }
        }
        drop((runtimes, metadata));
        for snapshot in self.mirrored_agent_snapshot_by_pane.read().values() {
            if snapshot.window_id == window_id {
                if let Some(at) = started(&snapshot.metadata, &snapshot.runtime) {
                    record(snapshot.tab_id, at);
                }
            }
        }
        latest
    }

    /// The most recent completed agent turn in each tab of a window, from
    /// local agent runtimes and mirrored remote agent snapshots.
    pub fn last_turn_completed_at_by_tab(
        &self,
        window_id: WindowId,
    ) -> HashMap<TabId, DateTime<Utc>> {
        self.latest_agent_time_by_tab(window_id, |runtime| runtime.last_turn_completed_at)
    }

    fn latest_agent_time_by_tab(
        &self,
        window_id: WindowId,
        time_of: fn(&AgentRuntimeSnapshot) -> Option<DateTime<Utc>>,
    ) -> HashMap<TabId, DateTime<Utc>> {
        let Some(tabs) = self
            .get_window(window_id)
            .map(|window| window.iter().cloned().collect::<Vec<_>>())
        else {
            return HashMap::new();
        };
        let mut latest = HashMap::new();
        let mut record = |tab_id: TabId, at: DateTime<Utc>| {
            latest
                .entry(tab_id)
                .and_modify(|latest: &mut DateTime<Utc>| *latest = (*latest).max(at))
                .or_insert(at);
        };
        for tab in &tabs {
            let pane_ids = tab
                .iter_panes_ignoring_zoom()
                .into_iter()
                .map(|pos| pos.pane.pane_id())
                .collect::<Vec<_>>();
            let runtimes = self.agent_runtime_by_pane.read();
            for pane_id in pane_ids {
                if let Some(at) = runtimes.get(&pane_id).and_then(time_of) {
                    record(tab.tab_id(), at);
                }
            }
        }
        for ((snapshot_window_id, tab_id), at) in Self::latest_by_tab(
            self.mirrored_agent_snapshot_by_pane.read().values(),
            time_of,
        ) {
            if snapshot_window_id == window_id {
                record(tab_id, at);
            }
        }
        latest
    }

    /// Marks a remote agent's latest reply seen in this client's mirror, as
    /// soon as this client tells the server it was seen. The server's next
    /// snapshots would say the same, but until they arrive the mirror would
    /// still offer that reply, and "review next agent response" would pick
    /// the tab already shown.
    /// Notifies a tab title change only when marking the pane seen changed
    /// its tab's attention state: the GUI answers that notification by
    /// acknowledging the visible pane again.
    pub fn mark_mirrored_agent_attention_seen(&self, pane_id: PaneId) {
        let (tab_id, pane_changed, others) = {
            let mut snapshots = self.mirrored_agent_snapshot_by_pane.write();
            let Some(snapshot) = snapshots.get_mut(&pane_id) else {
                return;
            };
            let pane_changed = std::mem::replace(&mut snapshot.needs_attention, false);
            let tab_id = snapshot.tab_id;
            let others = snapshots
                .values()
                .any(|snapshot| snapshot.tab_id == tab_id && snapshot.needs_attention);
            (tab_id, pane_changed, others)
        };
        let badge_changed = self
            .mirrored_agent_badge_by_tab
            .write()
            .get_mut(&tab_id)
            .is_some_and(|badge| std::mem::replace(&mut badge.needs_attention, others) != others);
        if pane_changed || badge_changed {
            self.notify_tab_title_changed(tab_id);
        }
    }

    /// Sets a window's title as the user or a script asked, and passes it to
    /// every domain, so that each one mirroring the window from a server
    /// sends it there.
    pub fn set_window_title_by_user(&self, window_id: WindowId, title: &str) -> anyhow::Result<()> {
        self.get_window_mut(window_id)
            .ok_or_else(|| anyhow!("no such window {window_id}"))?
            .set_title(title);
        for domain in self.iter_domains() {
            domain.window_title_set_by_user(window_id, title);
        }
        Ok(())
    }

    /// Moves a window to `workspace` as the user or a script asked, and
    /// passes the change to every domain, so that each one mirroring the
    /// window from a server sends it there.
    pub fn set_window_workspace_by_user(
        &self,
        window_id: WindowId,
        workspace: &str,
    ) -> anyhow::Result<()> {
        self.get_window_mut(window_id)
            .ok_or_else(|| anyhow!("no such window {window_id}"))?
            .set_workspace(workspace);
        for domain in self.iter_domains() {
            domain.window_workspace_set_by_user(window_id, workspace);
        }
        Ok(())
    }

    /// Renames a workspace as the user or a script asked, and, when a
    /// window was in it, passes the rename to every domain, so that each
    /// one mirroring a server sends it there.
    pub fn rename_workspace_by_user(&self, old_workspace: &str, new_workspace: &str) {
        let existed = self
            .iter_workspaces()
            .iter()
            .any(|workspace| workspace == old_workspace);
        self.rename_workspace(old_workspace, new_workspace);
        if existed && old_workspace != new_workspace {
            for domain in self.iter_domains() {
                domain.workspace_renamed_by_user(old_workspace, new_workspace);
            }
        }
    }

    /// Sets a tab's title as the user or a script asked, and passes it to
    /// the tab's domain, which sends it to the server when the tab mirrors
    /// one there.
    pub fn set_tab_title_by_user(&self, tab_id: TabId, title: &str) -> anyhow::Result<()> {
        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("no such tab {tab_id}"))?;
        tab.set_title(title);
        let domain = tab
            .get_active_pane()
            .and_then(|pane| self.get_domain(pane.domain_id()));
        if let Some(domain) = domain {
            domain.tab_title_set_by_user(tab_id, title);
        }
        Ok(())
    }

    /// Whether this pane's own agent has a reply the user has not seen, or
    /// `None` when the mux holds no attention state for the pane.
    pub fn pane_needs_attention(&self, pane_id: PaneId) -> Option<bool> {
        if self.agent_metadata_by_pane.read().contains_key(&pane_id)
            || self.detected_agent_panes.read().contains(&pane_id)
        {
            if let Some(runtime) = self.agent_runtime_by_pane.read().get(&pane_id) {
                return Some(self.agent_turn_needs_attention(pane_id, runtime));
            }
        }
        self.mirrored_agent_snapshot_by_pane
            .read()
            .get(&pane_id)
            .map(|snapshot| snapshot.needs_attention)
    }

    /// Marks the reply of the agent a focused window shows as seen, if it
    /// has one. Returns true when the pane is mirrored and the caller must
    /// also send the acknowledgement to the server that owns it.
    ///
    /// A window calls this when `shown_reply_check` says a notification
    /// may have changed what it shows. The tab's badge also covers the
    /// tab's other panes, which this does not acknowledge, so it decides
    /// only for a pane the mux holds no attention state for.
    pub fn acknowledge_shown_agent_reply(&self, shown: ShownAgentPane) -> bool {
        let needs_attention = self.pane_needs_attention(shown.pane_id).unwrap_or_else(|| {
            self.tab_badge_state_for_current_identity(shown.tab_id)
                .needs_attention
        });
        if !needs_attention {
            return false;
        }
        if shown.mirrored {
            self.mark_mirrored_agent_attention_seen(shown.pane_id);
        } else {
            self.acknowledge_agent_attention(shown.pane_id);
        }
        shown.mirrored
    }

    pub fn mirrored_agent_snapshots_for_window(&self, window_id: WindowId) -> Vec<AgentSnapshot> {
        self.mirrored_agent_snapshot_by_pane
            .read()
            .values()
            .filter(|snapshot| snapshot.window_id == window_id)
            .cloned()
            .collect()
    }

    fn install_agent_metadata_runtime(
        &self,
        pane_id: PaneId,
        metadata: AgentMetadata,
        runtime: AgentRuntimeSnapshot,
    ) -> anyhow::Result<()> {
        let foreground_process_info = self
            .get_pane(pane_id)
            .and_then(|pane| pane.get_foreground_process_info(CachePolicy::AllowStale));
        self.install_agent_metadata_runtime_with_process_info(
            pane_id,
            metadata,
            runtime,
            foreground_process_info.as_ref(),
        )
    }

    fn install_agent_metadata_runtime_without_process_identity(
        &self,
        pane_id: PaneId,
        metadata: AgentMetadata,
        runtime: AgentRuntimeSnapshot,
    ) -> anyhow::Result<()> {
        self.install_agent_metadata_runtime_with_process_info(pane_id, metadata, runtime, None)
    }

    fn install_agent_metadata_runtime_with_process_info(
        &self,
        pane_id: PaneId,
        mut metadata: AgentMetadata,
        runtime: AgentRuntimeSnapshot,
        foreground_process_info: Option<&procinfo::LocalProcessInfo>,
    ) -> anyhow::Result<()> {
        self.detected_agent_panes.write().remove(&pane_id);
        self.agent_adoption_candidates.write().remove(&pane_id);
        self.pending_agent_restores.write().remove(&pane_id);
        self.failed_agent_restores.write().remove(&pane_id);
        self.agent_artifact_watcher.lock().unwatch_pane(pane_id);
        let pane = self
            .get_pane(pane_id)
            .ok_or_else(|| anyhow!("pane {} is invalid", pane_id))?;
        let foreground_process_name = pane.get_foreground_process_name(CachePolicy::AllowStale);
        let tty_name = pane.tty_name();
        let terminal_progress = pane.get_progress();
        let alive = !pane.is_dead();
        if foreground_process_info.is_some() {
            Self::stamp_adopted_process_identity(&mut metadata, foreground_process_info);
        }

        let mut names = self.agent_panes_by_name.write();
        let mut metadata_by_pane = self.agent_metadata_by_pane.write();

        if metadata_by_pane.iter().any(|(existing_pane_id, existing)| {
            *existing_pane_id != pane_id && existing.agent_id == metadata.agent_id
        }) {
            let duplicate = metadata.agent_id.clone();
            loop {
                metadata.agent_id = uuid::Uuid::new_v4().to_string();
                if !metadata_by_pane
                    .values()
                    .any(|existing| existing.agent_id == metadata.agent_id)
                {
                    break;
                }
            }
            log::warn!(
                "replaced duplicate agent id {} on pane {} with {}",
                duplicate,
                pane_id,
                metadata.agent_id
            );
        }

        if let Some(existing_pane_id) = names.get(&metadata.name).copied() {
            anyhow::ensure!(
                existing_pane_id == pane_id,
                "agent name {} is already assigned to pane {}",
                metadata.name,
                existing_pane_id
            );
        }

        if let Some(existing) = metadata_by_pane.get(&pane_id) {
            if existing.name != metadata.name {
                names.remove(&existing.name);
            }
        }

        names.insert(metadata.name.clone(), pane_id);
        let mut runtime = runtime;
        self.agent_attention_seen_at.write().remove(&pane_id);
        runtime.alive = alive;
        runtime.foreground_process_name = crate::agent::observed_foreground_process_name(
            &metadata,
            foreground_process_info,
            foreground_process_name.clone(),
        );
        runtime.tty_name = tty_name;
        runtime.terminal_progress = terminal_progress;
        runtime.harness = infer_harness(&metadata.launch_cmd, foreground_process_name.as_deref());
        let observer_harness = runtime.harness.clone();
        let observer_cwd = metadata.declared_cwd.clone();
        let observer_session_path = runtime.session_path.clone();
        self.agent_runtime_by_pane.write().insert(pane_id, runtime);
        metadata_by_pane.insert(pane_id, Arc::new(metadata));
        drop(metadata_by_pane);
        drop(names);
        self.agent_artifact_watcher.lock().watch_pane(
            pane_id,
            &observer_harness,
            &observer_cwd,
            observer_session_path.as_deref(),
        );
        crate::session_persistence::request_session_save();
        Ok(())
    }

    fn set_agent_metadata_with_initial_refresh(
        &self,
        pane_id: PaneId,
        metadata: AgentMetadata,
    ) -> anyhow::Result<()> {
        let tab_id = self.resolve_pane_id(pane_id).map(|(_, _, tab_id)| tab_id);
        let foreground_process_name = self
            .get_pane(pane_id)
            .and_then(|pane| pane.get_foreground_process_name(CachePolicy::AllowStale));
        let mut runtime = self
            .agent_runtime_by_pane
            .write()
            .remove(&pane_id)
            .unwrap_or_else(|| AgentRuntimeSnapshot::new(&metadata));
        prime_runtime_for_new_agent(&mut runtime, &metadata, foreground_process_name.as_deref());
        if let Some(session) = metadata.codex_app_server.as_ref() {
            self.codex_app_server
                .prime_runtime(&session.thread_id, &mut runtime);
        }
        self.install_agent_metadata_runtime(pane_id, metadata, runtime)?;

        self.refresh_agent_runtime_for_pane_with_update(
            pane_id,
            false,
            AgentRefreshPolicy::Throttled,
            |_| {},
        );
        self.notify(MuxNotification::AgentMetadataChanged {
            pane_id,
            metadata: self
                .get_agent_metadata_for_pane(pane_id)
                .map(|metadata| (*metadata).clone()),
        });
        if let Some(tab_id) = tab_id {
            self.notify_tab_title_changed(tab_id);
        }
        Ok(())
    }

    fn set_managed_codex_metadata_with_initial_refresh(
        &self,
        pane_id: PaneId,
        metadata: AgentMetadata,
    ) -> anyhow::Result<()> {
        debug_assert!(metadata.codex_app_server.is_some());
        let tab_id = self.resolve_pane_id(pane_id).map(|(_, _, tab_id)| tab_id);
        let foreground_process_name = self
            .get_pane(pane_id)
            .and_then(|pane| pane.get_foreground_process_name(CachePolicy::AllowStale));
        let mut runtime = self
            .agent_runtime_by_pane
            .write()
            .remove(&pane_id)
            .unwrap_or_else(|| AgentRuntimeSnapshot::new(&metadata));
        prime_runtime_for_new_agent(&mut runtime, &metadata, foreground_process_name.as_deref());
        if let Some(session) = metadata.codex_app_server.as_ref() {
            self.codex_app_server
                .prime_runtime(&session.thread_id, &mut runtime);
        }
        self.install_agent_metadata_runtime_without_process_identity(pane_id, metadata, runtime)?;
        self.refresh_agent_runtime_for_pane_with_update(
            pane_id,
            false,
            AgentRefreshPolicy::Throttled,
            |_| {},
        );
        self.notify(MuxNotification::AgentMetadataChanged {
            pane_id,
            metadata: self
                .get_agent_metadata_for_pane(pane_id)
                .map(|metadata| (*metadata).clone()),
        });
        if let Some(tab_id) = tab_id {
            self.notify_tab_title_changed(tab_id);
        }
        Ok(())
    }

    pub fn clear_agent_metadata(&self, pane_id: PaneId) -> Option<Arc<AgentMetadata>> {
        self.mirrored_agent_harness_by_pane.write().remove(&pane_id);
        self.mirrored_agent_cwd_by_pane.write().remove(&pane_id);
        let tab_id = self.resolve_pane_id(pane_id).map(|(_, _, tab_id)| tab_id);
        let metadata = {
            let mut metadata_by_pane = self.agent_metadata_by_pane.write();
            metadata_by_pane.remove(&pane_id)
        };
        let removed_pending = self
            .pending_agent_restores
            .write()
            .remove(&pane_id)
            .is_some();
        self.failed_agent_restores.write().remove(&pane_id);
        let Some(metadata) = metadata else {
            if removed_pending {
                crate::session_persistence::request_session_save();
            }
            return None;
        };
        if let Some(session) = metadata.codex_app_server.as_ref() {
            self.codex_app_server.unsubscribe(&session.thread_id);
        }
        let _ = self
            .agent_observer_tx
            .send(AgentObserverCommand::Unavailable {
                metadata: (*metadata).clone(),
                observed_at: Utc::now(),
                reason: "metadata_cleared".to_string(),
            });
        self.agent_panes_by_name.write().remove(&metadata.name);
        self.agent_runtime_by_pane.write().remove(&pane_id);
        self.agent_adoption_candidates.write().remove(&pane_id);
        self.agent_artifact_watcher.lock().unwatch_pane(pane_id);
        self.agent_observer_state_by_pane.write().remove(&pane_id);
        self.agent_input_by_pane.write().remove(&pane_id);
        self.opencode_panes.lock().remove(&pane_id);
        self.claude_stale_box_text.write().remove(&pane_id);
        self.typed_prompts.lock().remove(&pane_id);
        self.set_aside_drafts.lock().remove(&pane_id);
        self.agent_attention_seen_at.write().remove(&pane_id);
        crate::session_persistence::request_session_save();
        self.notify(MuxNotification::AgentMetadataChanged {
            pane_id,
            metadata: None,
        });
        if let Some(tab_id) = tab_id {
            self.notify_tab_title_changed(tab_id);
        }
        Some(metadata)
    }

    pub fn get_agent_metadata_for_pane(&self, pane_id: PaneId) -> Option<Arc<AgentMetadata>> {
        self.agent_metadata_by_pane.read().get(&pane_id).cloned()
    }

    pub fn cached_agent_harness_for_pane(
        &self,
        pane_id: PaneId,
    ) -> Option<crate::agent::AgentHarness> {
        if let Some(harness) = self.mirrored_agent_harness_by_pane.read().get(&pane_id) {
            return Some(harness.clone());
        }

        if let Some(snapshot) = self.mirrored_agent_snapshot_by_pane.read().get(&pane_id) {
            if !matches!(
                snapshot.runtime.harness,
                crate::agent::AgentHarness::Unknown
            ) {
                return Some(snapshot.runtime.harness.clone());
            }
            let harness = infer_harness(&snapshot.metadata.launch_cmd, None);
            if !matches!(harness, crate::agent::AgentHarness::Unknown) {
                return Some(harness);
            }
        }

        if let Some(runtime) = self.agent_runtime_by_pane.read().get(&pane_id) {
            if !matches!(runtime.harness, crate::agent::AgentHarness::Unknown) {
                return Some(runtime.harness.clone());
            }
        }

        let metadata = self.get_agent_metadata_for_pane(pane_id)?;
        let harness = infer_harness(&metadata.launch_cmd, None);
        if matches!(harness, crate::agent::AgentHarness::Unknown) {
            None
        } else {
            Some(harness)
        }
    }

    fn agent_auto_adopt_on_confirmed_session_match() -> bool {
        configuration().agent_auto_adopt_on_confirmed_session_match
    }

    fn harness_slug(harness: &crate::agent::AgentHarness) -> &'static str {
        harness.spec().map_or("agent", |spec| spec.name)
    }

    fn slugify_agent_name_piece(value: &str) -> String {
        let mut slug = String::new();
        let mut last_was_underscore = false;
        for ch in value.chars() {
            let lower = ch.to_ascii_lowercase();
            if lower.is_ascii_alphanumeric() {
                slug.push(lower);
                last_was_underscore = false;
            } else if !last_was_underscore {
                slug.push('_');
                last_was_underscore = true;
            }
        }
        slug.trim_matches('_').to_string()
    }

    fn cwd_leaf_for_agent_name(declared_cwd: &str) -> Option<String> {
        let normalized = if declared_cwd.starts_with("file://") {
            Url::parse(declared_cwd)
                .ok()
                .map(|url| {
                    url.to_file_path()
                        .ok()
                        .map(|path| path.to_string_lossy().to_string())
                        .unwrap_or_else(|| url.path().to_string())
                })
                .unwrap_or_else(|| declared_cwd.to_string())
        } else {
            declared_cwd.to_string()
        };
        std::path::Path::new(&normalized)
            .file_name()
            .and_then(|name| name.to_str())
            .map(Self::slugify_agent_name_piece)
            .filter(|leaf| !leaf.is_empty())
    }

    /// A detected agent is named for what it works on and its harness: the
    /// directory it runs in, or for endchat the profile it chats with, which
    /// is the same conversation from any directory.
    fn detected_agent_name_base(
        harness: &crate::agent::AgentHarness,
        declared_cwd: &str,
        launch_cmd: Option<&str>,
    ) -> String {
        let profile_leaf = match harness {
            crate::agent::AgentHarness::Endchat => launch_cmd
                .and_then(crate::endchat::profile_name)
                .and_then(|name| {
                    std::path::Path::new(&name)
                        .file_name()
                        .and_then(|leaf| leaf.to_str())
                        .map(Self::slugify_agent_name_piece)
                })
                .filter(|leaf| !leaf.is_empty()),
            _ => None,
        };
        let harness = Self::harness_slug(harness);
        match profile_leaf.or_else(|| Self::cwd_leaf_for_agent_name(declared_cwd)) {
            Some(leaf) if leaf != harness => format!("{leaf}_{harness}"),
            _ => harness.to_string(),
        }
    }

    fn next_available_agent_name(taken_names: &HashSet<String>, base_name: &str) -> String {
        if !taken_names.contains(base_name) {
            return base_name.to_string();
        }

        for suffix in 2usize.. {
            let candidate = format!("{base_name}{suffix}");
            if !taken_names.contains(&candidate) {
                return candidate;
            }
        }

        unreachable!("unbounded numeric suffix loop should always find a free agent name")
    }

    fn detected_agent_created_at(runtime: &AgentRuntimeSnapshot) -> DateTime<Utc> {
        runtime
            .last_progress_at
            .or(runtime.last_turn_completed_at)
            .unwrap_or(runtime.observed_at)
    }

    fn pane_declared_cwd(
        pane: &Arc<dyn Pane>,
        process_info: Option<&procinfo::LocalProcessInfo>,
    ) -> Option<String> {
        if let Some(url) = pane.get_current_working_dir(CachePolicy::AllowStale) {
            if url.scheme() == "file" {
                if url.host_str().is_some() {
                    return Some(url.path().to_string());
                }
                return url
                    .to_file_path()
                    .ok()
                    .map(|path| path.to_string_lossy().to_string())
                    .or_else(|| Some(url.path().to_string()));
            }
            return Some(url.to_string());
        }

        let process = process_info?;
        if !process.cwd.as_os_str().is_empty() {
            return Some(process.cwd.to_string_lossy().to_string());
        }
        // Codex hides its folder from other processes. It was started in the
        // folder of its shell, which waits for it there.
        (process.ppid != std::process::id())
            .then(|| procinfo::LocalProcessInfo::current_working_dir(process.ppid))
            .flatten()
            .map(|cwd| cwd.to_string_lossy().into_owned())
    }

    fn clear_detected_agent_info(&self, pane_id: PaneId) {
        self.mirrored_agent_harness_by_pane.write().remove(&pane_id);
        self.mirrored_agent_cwd_by_pane.write().remove(&pane_id);
        self.detected_agent_panes.write().remove(&pane_id);
        self.agent_adoption_candidates.write().remove(&pane_id);
        self.agent_artifact_watcher.lock().unwatch_pane(pane_id);
        if self.get_agent_metadata_for_pane(pane_id).is_none() {
            self.agent_runtime_by_pane.write().remove(&pane_id);
            self.agent_observer_state_by_pane.write().remove(&pane_id);
        }
    }

    fn failed_agent_restore_blocks_pane(&self, pane_id: PaneId, pane: &Arc<dyn Pane>) -> bool {
        let Some(failure) = self.failed_agent_restores.read().get(&pane_id).copied() else {
            return false;
        };
        if pane.is_dead() {
            self.failed_agent_restores.write().remove(&pane_id);
            return false;
        }
        let Some(process) = pane.get_foreground_process_info(CachePolicy::AllowStale) else {
            return true;
        };
        if failure.foreground_pid == Some(process.pid)
            && failure.process_start_time == Some(process.start_time)
        {
            true
        } else {
            self.failed_agent_restores.write().remove(&pane_id);
            false
        }
    }

    fn stamp_adopted_process_identity(
        metadata: &mut AgentMetadata,
        process_info: Option<&procinfo::LocalProcessInfo>,
    ) {
        let selected = if metadata.codex_app_server.is_none() {
            let harness = infer_harness(&metadata.launch_cmd, None);
            process_info
                .and_then(|process| crate::agent::registered_harness_process(&harness, process))
        } else {
            process_info
        };
        metadata.adopted_pid = selected.map(|process| process.pid);
        metadata.adopted_start_time = selected.map(|process| process.start_time);
        metadata.launch_supervisor = process_info
            .zip(selected)
            .and_then(|(root, child)| crate::agent::launch_supervisor(root, child));
    }

    fn detect_agent_state_for_pane(&self, pane_id: PaneId) -> Option<DetectedAgentState> {
        if self.get_agent_metadata_for_pane(pane_id).is_some() {
            self.detected_agent_panes.write().remove(&pane_id);
            self.agent_adoption_candidates.write().remove(&pane_id);
            return None;
        }

        if let Some(candidate) = self.agent_adoption_candidates.read().get(&pane_id).cloned() {
            let observer_pending = self
                .agent_observer_state_by_pane
                .read()
                .get(&pane_id)
                .map(|state| state.inflight_generation.is_some() || state.pending_request.is_some())
                .unwrap_or(false);
            if observer_pending {
                return self.detected_agent_state_from_candidate(candidate);
            }
        }

        let Some(pane) = self.get_pane(pane_id) else {
            self.pending_agent_restores.write().remove(&pane_id);
            self.clear_detected_agent_info(pane_id);
            return None;
        };
        if pane.is_dead() {
            self.pending_agent_restores.write().remove(&pane_id);
            self.clear_detected_agent_info(pane_id);
            return None;
        }
        if self.failed_agent_restore_blocks_pane(pane_id, &pane) {
            return None;
        }
        let Some((_domain_id, window_id, tab_id)) = self.resolve_pane_id(pane_id) else {
            self.pending_agent_restores.write().remove(&pane_id);
            self.clear_detected_agent_info(pane_id);
            return None;
        };
        let Some(window) = self.get_window(window_id) else {
            self.clear_detected_agent_info(pane_id);
            return None;
        };
        let title = pane.get_title();
        let title_harness = infer_harness(&title, None);
        let foreground_process_name = pane.get_foreground_process_name(CachePolicy::AllowStale);
        let foreground_process_info = pane.get_foreground_process_info(CachePolicy::AllowStale);
        let process_match = detect_harness_process(
            foreground_process_info.as_ref(),
            foreground_process_name.as_deref(),
        );
        let process_harness = process_match
            .as_ref()
            .map(|matched| matched.harness.clone())
            .unwrap_or(crate::agent::AgentHarness::Unknown);
        let harness = if !matches!(process_harness, crate::agent::AgentHarness::Unknown) {
            process_harness.clone()
        } else {
            title_harness.clone()
        };
        if matches!(harness, crate::agent::AgentHarness::Unknown) {
            self.clear_detected_agent_info(pane_id);
            return None;
        }

        let selected_process = process_match.as_ref().and_then(|matched| matched.process);
        let selected_cwd = process_match
            .as_ref()
            .filter(|matched| matched.launch_supervisor.is_some())
            .and_then(|_| selected_process)
            .filter(|process| !process.cwd.as_os_str().is_empty())
            .map(|process| process.cwd.to_string_lossy().into_owned());
        let Some(declared_cwd) =
            selected_cwd.or_else(|| Self::pane_declared_cwd(&pane, selected_process))
        else {
            self.clear_detected_agent_info(pane_id);
            return None;
        };

        let reported_command = (harness == AgentHarness::Pi)
            .then(|| self.reported_pi_command(pane_id, selected_process.map(|p| p.pid)))
            .flatten();
        let Some(launch_cmd) = reported_command
            .or_else(|| {
                process_match
                    .as_ref()
                    .map(|matched| matched.launch_cmd.clone())
            })
            .or_else(|| default_launch_cmd_for_harness(&harness).map(str::to_string))
        else {
            self.clear_detected_agent_info(pane_id);
            return None;
        };
        let metadata = AgentMetadata {
            agent_id: format!("detected-pane-{pane_id}"),
            name: format!("detected-{pane_id}"),
            launch_cmd,
            declared_cwd,
            adopted_pid: selected_process.map(|process| process.pid),
            adopted_start_time: selected_process.map(|process| process.start_time),
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: process_match
                .as_ref()
                .and_then(|matched| matched.launch_supervisor.clone()),
            codex_app_server: None,
        };
        let existing_candidate = self.agent_adoption_candidates.read().get(&pane_id).cloned();
        let same_process_incarnation = existing_candidate
            .as_ref()
            .map(|candidate| {
                candidate.foreground_pid == metadata.adopted_pid
                    && candidate.process_start_time == metadata.adopted_start_time
            })
            .unwrap_or(true);
        let mut runtime = if same_process_incarnation {
            self.agent_runtime_by_pane
                .read()
                .get(&pane_id)
                .cloned()
                .unwrap_or_else(|| AgentRuntimeSnapshot::new(&metadata))
        } else {
            AgentRuntimeSnapshot::new(&metadata)
        };
        runtime.alive = !pane.is_dead();
        runtime.foreground_process_name = crate::agent::observed_foreground_process_name(
            &metadata,
            foreground_process_info.as_ref(),
            foreground_process_name,
        );
        runtime.tty_name = pane.tty_name();
        runtime.terminal_progress = pane.get_progress();
        runtime.harness = harness.clone();

        let mut source = vec![];
        if !matches!(process_harness, crate::agent::AgentHarness::Unknown) {
            source.push("proc");
        }
        if runtime.session_path.is_some() {
            source.push("session");
        }
        if !matches!(title_harness, crate::agent::AgentHarness::Unknown) {
            source.push("title");
        }
        if source.is_empty()
            || (matches!(process_harness, crate::agent::AgentHarness::Unknown)
                && matches!(title_harness, crate::agent::AgentHarness::Unknown))
        {
            self.clear_detected_agent_info(pane_id);
            return None;
        }

        let detection_source = source.join("+");
        finalize_runtime_snapshot(&mut runtime);
        runtime.status = derive_runtime_status(&runtime);
        self.agent_runtime_by_pane
            .write()
            .insert(pane_id, runtime.clone());
        self.detected_agent_panes.write().insert(pane_id);

        let candidate = AgentAdoptionCandidate {
            pane_id,
            harness,
            declared_cwd: metadata.declared_cwd.clone(),
            launch_cmd: metadata.launch_cmd.clone(),
            foreground_pid: metadata.adopted_pid,
            process_start_time: metadata.adopted_start_time,
            launch_supervisor: metadata.launch_supervisor.clone(),
            created_at: metadata.created_at,
            tab_id,
            window_id,
            workspace: window.get_workspace().to_string(),
            domain_id: pane.domain_id(),
            detection_source: detection_source.clone(),
        };
        self.agent_adoption_candidates
            .write()
            .insert(pane_id, candidate.clone());
        self.agent_artifact_watcher.lock().watch_pane(
            pane_id,
            &candidate.harness,
            &candidate.declared_cwd,
            runtime.session_path.as_deref(),
        );
        let observer_metadata = self.observer_metadata_for_candidate(&candidate);
        self.schedule_agent_observer_refresh(
            pane_id,
            &observer_metadata,
            &runtime,
            AgentRefreshPolicy::Throttled,
            false,
        );

        Some(DetectedAgentState {
            pane_id,
            tab_id,
            window_id,
            workspace: window.get_workspace().to_string(),
            domain_id: pane.domain_id(),
            launch_cmd: metadata.launch_cmd,
            declared_cwd: metadata.declared_cwd,
            adopted_pid: metadata.adopted_pid,
            adopted_start_time: metadata.adopted_start_time,
            launch_supervisor: metadata.launch_supervisor,
            runtime,
            detection_source,
        })
    }

    fn detected_agent_state_from_candidate(
        &self,
        candidate: AgentAdoptionCandidate,
    ) -> Option<DetectedAgentState> {
        let runtime = self
            .agent_runtime_by_pane
            .read()
            .get(&candidate.pane_id)
            .cloned()?;
        Some(DetectedAgentState {
            pane_id: candidate.pane_id,
            tab_id: candidate.tab_id,
            window_id: candidate.window_id,
            workspace: candidate.workspace,
            domain_id: candidate.domain_id,
            launch_cmd: candidate.launch_cmd,
            declared_cwd: candidate.declared_cwd,
            adopted_pid: candidate.foreground_pid,
            adopted_start_time: candidate.process_start_time,
            launch_supervisor: candidate.launch_supervisor,
            runtime,
            detection_source: candidate.detection_source,
        })
    }

    fn metadata_from_adoption_candidate(candidate: &AgentAdoptionCandidate) -> AgentMetadata {
        AgentMetadata {
            agent_id: format!("detected-pane-{}", candidate.pane_id),
            name: format!("detected-{}", candidate.pane_id),
            launch_cmd: candidate.launch_cmd.clone(),
            declared_cwd: candidate.declared_cwd.clone(),
            adopted_pid: candidate.foreground_pid,
            adopted_start_time: candidate.process_start_time,
            created_at: candidate.created_at,
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: candidate.launch_supervisor.clone(),
            codex_app_server: None,
        }
    }

    fn observer_metadata_for_candidate(&self, candidate: &AgentAdoptionCandidate) -> AgentMetadata {
        if let Some(pending) = self
            .pending_agent_restores
            .read()
            .get(&candidate.pane_id)
            .cloned()
        {
            let mut metadata = pending.metadata;
            metadata.adopted_pid = candidate.foreground_pid;
            metadata.adopted_start_time = candidate.process_start_time;
            return metadata;
        }

        Self::metadata_from_adoption_candidate(candidate)
    }

    fn refresh_detected_agent_runtime_for_pane(&self, pane_id: PaneId) {
        let Some(candidate) = self.agent_adoption_candidates.read().get(&pane_id).cloned() else {
            return;
        };
        let Some(runtime) = self.agent_runtime_by_pane.read().get(&pane_id).cloned() else {
            return;
        };
        let metadata = self.observer_metadata_for_candidate(&candidate);
        self.schedule_agent_observer_refresh(
            pane_id,
            &metadata,
            &runtime,
            AgentRefreshPolicy::Immediate,
            false,
        );
    }

    /// Gives up on restoring the agent expected in `pane_id`, and tells the
    /// user why, since the pane now runs without the agent's identity.
    fn fail_pending_agent_restore(
        &self,
        pane_id: PaneId,
        candidate: &AgentAdoptionCandidate,
        reason: String,
    ) {
        let pending = self.pending_agent_restores.write().remove(&pane_id);
        let removed = pending.is_some();
        if let Some(pending) = pending {
            log::warn!(
                "{:?} restore of {} in pane {pane_id} failed: {reason}",
                pending.harness,
                pending.metadata.name
            );
            self.notify(MuxNotification::Alert {
                pane_id,
                alert: wakterm_term::Alert::ToastNotification {
                    title: Some(format!("Could not restore {}", pending.metadata.name)),
                    body: format!(
                        "Wakterm could not resume {:?} session {}. {reason} \
                         The pane no longer runs as that agent.",
                        pending.harness, pending.session_id
                    ),
                    focus: true,
                },
            });
        }
        self.failed_agent_restores.write().insert(
            pane_id,
            FailedAgentRestore {
                foreground_pid: candidate.foreground_pid,
                process_start_time: candidate.process_start_time,
            },
        );
        self.clear_detected_agent_info(pane_id);
        if removed {
            crate::session_persistence::request_session_save();
        }
    }

    fn complete_pending_agent_restore(
        &self,
        pane_id: PaneId,
        candidate: AgentAdoptionCandidate,
        runtime: AgentRuntimeSnapshot,
    ) -> AgentRestoreOutcome {
        let Some(pending) = self.pending_agent_restores.read().get(&pane_id).cloned() else {
            return AgentRestoreOutcome::Pending;
        };

        // The candidate can describe a process the pane no longer runs, such
        // as one detected from cached process information before the
        // restored harness replaced it. The next detection describes the
        // current process, and the harness and session checks below decide
        // whether it is the expected agent.
        if !self.candidate_matches_current_process(&candidate) {
            return AgentRestoreOutcome::Pending;
        }

        if candidate.harness != pending.harness || runtime.harness != pending.harness {
            self.fail_pending_agent_restore(
                pane_id,
                &candidate,
                format!("The pane started {:?} instead.", candidate.harness),
            );
            return AgentRestoreOutcome::Failed;
        }

        let Some(session_path) = runtime.session_path.as_deref() else {
            return AgentRestoreOutcome::Pending;
        };
        let actual_session_id =
            match restorable_session_id(&pending.harness, Path::new(session_path)) {
                Ok(Some(session_id)) => session_id,
                Ok(None) => {
                    self.fail_pending_agent_restore(
                        pane_id,
                        &candidate,
                        format!("Its session file {session_path} has no provider session ID."),
                    );
                    return AgentRestoreOutcome::Failed;
                }
                Err(err) => {
                    self.fail_pending_agent_restore(
                        pane_id,
                        &candidate,
                        format!("Its session file {session_path} could not be read: {err:#}."),
                    );
                    return AgentRestoreOutcome::Failed;
                }
            };

        if actual_session_id != pending.session_id {
            self.fail_pending_agent_restore(
                pane_id,
                &candidate,
                format!("The resumed process opened session {actual_session_id} instead."),
            );
            return AgentRestoreOutcome::Failed;
        }

        let mut metadata = pending.metadata;
        metadata.adopted_pid = candidate.foreground_pid;
        metadata.adopted_start_time = candidate.process_start_time;
        // Installing the agent forgets the pane's seen reply, but the
        // resumed agent is the one whose reply the user saw before the
        // restart.
        let seen_at = self.agent_attention_seen_at(pane_id);
        if let Err(err) =
            self.install_agent_metadata_runtime_without_process_identity(pane_id, metadata, runtime)
        {
            self.fail_pending_agent_restore(
                pane_id,
                &candidate,
                format!("Wakterm could not bind the agent: {err:#}."),
            );
            return AgentRestoreOutcome::Failed;
        }
        if let Some(seen_at) = seen_at {
            self.restore_agent_attention_seen_at(pane_id, seen_at);
        }

        self.refresh_agent_runtime_for_pane_with_update(
            pane_id,
            false,
            AgentRefreshPolicy::Throttled,
            |_| {},
        );
        if let Some((_domain_id, _window_id, tab_id)) = self.resolve_pane_id(pane_id) {
            self.notify_tab_title_changed(tab_id);
        }
        AgentRestoreOutcome::Completed
    }

    fn handle_agent_artifact_batch(&self, paths: Vec<PathBuf>, refresh_all: bool) {
        let pane_ids = {
            let watcher = self.agent_artifact_watcher.lock();
            if refresh_all {
                watcher.all_watched_panes()
            } else {
                watcher.matching_panes(&paths)
            }
        };
        for pane_id in pane_ids {
            self.refresh_agent_pane_for_artifacts(pane_id);
        }
    }

    /// Refreshes an agent pane whose session files changed.
    fn refresh_agent_pane_for_artifacts(&self, pane_id: PaneId) {
        if self.get_agent_metadata_for_pane(pane_id).is_some() {
            self.refresh_agent_runtime_for_pane_with_update(
                pane_id,
                false,
                AgentRefreshPolicy::Throttled,
                |_| {},
            );
        } else {
            self.refresh_detected_agent_runtime_for_pane(pane_id);
        }
    }

    /// Each live agent pane with a session, its session files, and their
    /// stamps as its last successful observation read them. Managed Codex
    /// panes are left out: their events come from Codex's app-server. So
    /// is a pane with an observation already running, queued or scheduled,
    /// which will read its files anyway; asking again would only add work,
    /// as for every agent at once while a restart's observations are still
    /// queued. A pane without stamps is read again whatever its files are.
    fn followed_agent_artifacts(
        &self,
    ) -> Vec<(PaneId, Vec<PathBuf>, Option<Vec<(PathBuf, ArtifactStamp)>>)> {
        let sessions = self
            .agent_runtime_by_pane
            .read()
            .iter()
            .filter(|(_, runtime)| runtime.alive)
            .filter_map(|(pane_id, runtime)| {
                let session = runtime.session_path.as_deref()?;
                Some((
                    *pane_id,
                    agent_observer_artifact_paths(&runtime.harness, session),
                    matches!(runtime.harness, AgentHarness::Qwen | AgentHarness::Pi)
                        && agent::turn_running(runtime),
                ))
            })
            .filter(|(_, paths, _)| !paths.is_empty())
            .collect::<Vec<_>>();
        let sessions = sessions
            .into_iter()
            .map(|(pane_id, paths, running)| {
                let ended = running && self.program_just_stopped(pane_id);
                (pane_id, paths, ended)
            })
            .filter(|(pane_id, _, _)| {
                !self
                    .get_agent_metadata_for_pane(*pane_id)
                    .is_some_and(|metadata| metadata.codex_app_server.is_some())
            })
            .collect::<Vec<_>>();
        let states = self.agent_observer_state_by_pane.read();
        sessions
            .into_iter()
            .filter_map(|(pane_id, paths, ended)| {
                let state = states.get(&pane_id);
                if state.is_some_and(|state| {
                    state.inflight_generation.is_some()
                        || state.pending_request.is_some()
                        || state.trailing_refresh_scheduled
                }) {
                    return None;
                }
                let observed = state
                    .filter(|_| !ended)
                    .and_then(|state| state.observed_stamps.clone());
                Some((pane_id, paths, observed))
            })
            .collect()
    }

    /// Whether the pane's program reported within the last seconds that it
    /// stopped working. A turn observed as running then has ended without
    /// its session file changing, and its end is there to be observed.
    fn program_just_stopped(&self, pane_id: PaneId) -> bool {
        const RECENT: Duration = Duration::from_secs(10);
        self.get_pane(pane_id)
            .and_then(|pane| pane.program_status())
            .filter(|status| matches!(status.state.as_str(), "idle" | "done" | "error"))
            .and_then(|status| status.since?.elapsed().ok())
            .is_some_and(|age| age < RECENT)
    }

    fn record_detected_agent_output(&self, pane_id: PaneId) {
        let Some(candidate) = self.agent_adoption_candidates.read().get(&pane_id).cloned() else {
            return;
        };
        let Some(mut runtime) = self.agent_runtime_by_pane.read().get(&pane_id).cloned() else {
            return;
        };
        let now = Utc::now();
        runtime.last_output_at = Some(now);
        runtime.observed_at = now;
        finalize_runtime_snapshot(&mut runtime);
        runtime.status = derive_runtime_status(&runtime);
        self.agent_runtime_by_pane
            .write()
            .insert(pane_id, runtime.clone());

        let metadata = self.observer_metadata_for_candidate(&candidate);
        self.schedule_agent_observer_refresh(
            pane_id,
            &metadata,
            &runtime,
            AgentRefreshPolicy::Throttled,
            false,
        );
    }

    fn detected_agent_snapshot_from_state(
        &self,
        state: DetectedAgentState,
        name: String,
    ) -> AgentSnapshot {
        let created_at = Self::detected_agent_created_at(&state.runtime);
        let needs_attention = self.agent_turn_needs_attention(state.pane_id, &state.runtime);
        AgentSnapshot {
            metadata: AgentMetadata {
                agent_id: format!("detected-pane-{}", state.pane_id),
                name,
                launch_cmd: state.launch_cmd,
                declared_cwd: state.declared_cwd,
                adopted_pid: state.adopted_pid,
                adopted_start_time: state.adopted_start_time,
                created_at,
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                launch_supervisor: state.launch_supervisor,
                codex_app_server: None,
            },
            runtime: state.runtime,
            pane_id: state.pane_id,
            tab_id: state.tab_id,
            window_id: state.window_id,
            workspace: state.workspace,
            domain_id: state.domain_id,
            origin: AgentOrigin::Detected,
            detection_source: Some(state.detection_source),
            needs_attention,
        }
    }

    fn maybe_auto_adopt_detected_agent(&self, pane_id: PaneId) {
        if !Self::agent_auto_adopt_on_confirmed_session_match()
            || self.get_agent_metadata_for_pane(pane_id).is_some()
        {
            return;
        }

        let Some(candidate) = self.agent_adoption_candidates.read().get(&pane_id).cloned() else {
            return;
        };
        if self
            .agent_observer_state_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|state| {
                state.inflight_generation.is_some() || state.pending_request.is_some()
            })
        {
            return;
        }
        let Some(runtime) = self.agent_runtime_by_pane.read().get(&pane_id).cloned() else {
            return;
        };
        if !self.candidate_matches_current_process(&candidate) {
            self.clear_detected_agent_info(pane_id);
            return;
        }
        let _ = self.auto_adopt_candidate(candidate, runtime);
    }

    /// Whether a detected agent with no session is adopted without one, as
    /// a restored agent that never started one is: its process has run for
    /// `SESSION_WAIT` and shows its harness's empty input box.
    ///
    /// - agy creates its conversation, and the lock that confirms it, only
    ///   with the first message, so an agy waiting for it, idle, has none
    ///   until then, and is confirmed once the conversation appears.
    /// - Qwen Code and Pi likewise write a session's file with its first
    ///   message, and report to the terminal that they are idle until then.
    /// - Claude records each process's session as it starts, so one with no
    ///   record by then, as when its disk was full, shows no session of its
    ///   own, and is followed as an agent without one.
    fn agent_adoptable_without_session(
        &self,
        pane_id: PaneId,
        runtime: &AgentRuntimeSnapshot,
        pid: Option<u32>,
        start_time: Option<u64>,
    ) -> bool {
        const SESSION_WAIT: Duration = Duration::from_secs(10);
        if !matches!(
            runtime.harness,
            AgentHarness::Agy | AgentHarness::Claude | AgentHarness::Qwen | AgentHarness::Pi
        ) || runtime.session_path.is_some()
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        let started = crate::agent::linux_process_started_at(pid, start_time);
        #[cfg(not(target_os = "linux"))]
        let started: Option<std::time::SystemTime> = {
            let _ = (pid, start_time);
            None
        };
        if !started
            .and_then(|started| started.elapsed().ok())
            .is_some_and(|age| age >= SESSION_WAIT)
        {
            return false;
        }
        let Some(pane) = self.get_pane(pane_id) else {
            return false;
        };
        let dims = pane.get_dimensions();
        let top = dims.physical_top;
        let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
        match runtime.harness {
            AgentHarness::Claude => {
                crate::agent::claude_prompt_row(&lines).is_some()
                    && crate::agent::claude_draft(&lines).is_none()
            }
            AgentHarness::Qwen | AgentHarness::Pi => {
                let box_text = match runtime.harness {
                    AgentHarness::Pi => harness::pi::input_box(&lines),
                    _ => harness::qwen::input_box(&lines),
                };
                box_text.is_some_and(|text| text.is_empty())
                    && self.pane_reports(pane_id, pid).shows_idle()
            }
            _ => crate::harness::agy::input_box(&lines)
                .is_some_and(|state| state.idle && !state.working && state.text.is_empty()),
        }
    }

    fn auto_adopt_state(&self, state: &DetectedAgentState) -> Option<Arc<AgentMetadata>> {
        let candidate = self
            .agent_adoption_candidates
            .read()
            .get(&state.pane_id)
            .cloned()?;
        if candidate.foreground_pid != state.adopted_pid
            || candidate.process_start_time != state.adopted_start_time
        {
            return None;
        }

        self.auto_adopt_candidate(candidate, state.runtime.clone())
    }

    fn auto_adopt_candidate(
        &self,
        candidate: AgentAdoptionCandidate,
        runtime: AgentRuntimeSnapshot,
    ) -> Option<Arc<AgentMetadata>> {
        if runtime.harness != candidate.harness
            || candidate.foreground_pid.is_none()
            || candidate.process_start_time.is_none()
            || (runtime.session_path.is_none()
                && !self.agent_adoptable_without_session(
                    candidate.pane_id,
                    &runtime,
                    candidate.foreground_pid,
                    candidate.process_start_time,
                ))
        {
            return None;
        }
        // A pane whose agent is being restored takes that agent back, or
        // stays pending or fails; adopting it here would give it a new
        // identity and drop the turn, reminders and requests of the old one.
        if self
            .pending_agent_restores
            .read()
            .contains_key(&candidate.pane_id)
        {
            let pane_id = candidate.pane_id;
            self.complete_pending_agent_restore(pane_id, candidate, runtime);
            return self.get_agent_metadata_for_pane(pane_id);
        }
        // A session belongs to one agent: a second process with the session
        // a live registered agent follows is left detected until that agent
        // ends, rather than projecting one session as two agents.
        let registered = self
            .agent_runtime_by_pane
            .read()
            .iter()
            .filter(|(pane_id, _)| **pane_id != candidate.pane_id)
            .map(|(pane_id, runtime)| (*pane_id, runtime.clone()))
            .collect::<Vec<_>>()
            .into_iter()
            .filter(|(pane_id, _)| self.get_agent_metadata_for_pane(*pane_id).is_some())
            .map(|(_, runtime)| runtime)
            .collect::<Vec<_>>();
        if agent::session_followed_by_another(&registered, &runtime) {
            return None;
        }

        let tab_id = self
            .resolve_pane_id(candidate.pane_id)
            .map(|(_, _, tab_id)| tab_id);
        let taken_names = self
            .agent_panes_by_name
            .read()
            .keys()
            .cloned()
            .collect::<HashSet<_>>();
        let base_name = Self::detected_agent_name_base(
            &candidate.harness,
            &candidate.declared_cwd,
            Some(&candidate.launch_cmd),
        );
        let name = Self::next_available_agent_name(&taken_names, &base_name);
        let created_at = candidate.created_at;
        let pane_id = candidate.pane_id;
        let metadata = AgentMetadata {
            agent_id: uuid::Uuid::new_v4().to_string(),
            name,
            launch_cmd: candidate.launch_cmd,
            declared_cwd: candidate.declared_cwd,
            adopted_pid: candidate.foreground_pid,
            adopted_start_time: candidate.process_start_time,
            created_at,
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: candidate.launch_supervisor.clone(),
            codex_app_server: None,
        };
        let (result_tx, result_rx) = mpsc::channel();
        if self
            .agent_observer_tx
            .send(AgentObserverCommand::PrimeAdoption {
                metadata: metadata.clone(),
                runtime: runtime.clone(),
                result_tx,
            })
            .is_err()
        {
            log::error!("agent observer worker is no longer available");
            return None;
        }
        match result_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                log::warn!("could not prime durable events for adopted pane {pane_id}: {err:#}");
                return None;
            }
            Err(err) => {
                log::error!("agent observer worker dropped adoption result: {err}");
                return None;
            }
        }
        if self
            .install_agent_metadata_runtime_without_process_identity(pane_id, metadata, runtime)
            .is_ok()
        {
            self.refresh_agent_runtime_for_pane_with_update(
                pane_id,
                false,
                AgentRefreshPolicy::Throttled,
                |_| {},
            );
            if let Some(tab_id) = tab_id {
                self.notify_tab_title_changed(tab_id);
            }
            return self.get_agent_metadata_for_pane(pane_id);
        }
        None
    }

    fn candidate_matches_current_process(&self, candidate: &AgentAdoptionCandidate) -> bool {
        if candidate.foreground_pid.is_none() || candidate.process_start_time.is_none() {
            return false;
        }
        let Some(pane) = self.get_pane(candidate.pane_id) else {
            return false;
        };
        if pane.is_dead() {
            return false;
        }
        let Some(process) = pane.get_foreground_process_info(CachePolicy::FetchImmediate) else {
            return false;
        };
        crate::agent::registered_harness_process(&candidate.harness, &process).is_some_and(
            |process| {
                candidate.foreground_pid == Some(process.pid)
                    && candidate.process_start_time == Some(process.start_time)
            },
        )
    }

    fn should_refresh_harness_runtime(
        observer_state: &AgentObserverState,
        policy: AgentRefreshPolicy,
        now: DateTime<Utc>,
    ) -> bool {
        match policy {
            AgentRefreshPolicy::Immediate => true,
            AgentRefreshPolicy::Throttled => observer_state
                .last_requested_at
                .map(|last| {
                    (now - last)
                        .to_std()
                        .map(|elapsed| elapsed >= AGENT_HARNESS_REFRESH_THROTTLE)
                        .unwrap_or(true)
                })
                .unwrap_or(true),
        }
    }

    fn dispatch_agent_observer_request(&self, request: AgentObserverRequest) {
        if self
            .agent_observer_tx
            .send(AgentObserverCommand::Refresh(request))
            .is_err()
        {
            log::error!("agent observer worker is no longer available");
        }
    }

    fn schedule_agent_observer_refresh(
        &self,
        pane_id: PaneId,
        metadata: &AgentMetadata,
        runtime: &AgentRuntimeSnapshot,
        refresh_policy: AgentRefreshPolicy,
        schedule_trailing_refresh: bool,
    ) {
        if metadata.codex_app_server.is_some() {
            return;
        }

        let now = Utc::now();
        let adopted = !self.detected_agent_panes.read().contains(&pane_id);
        let requires_lossless_observation = adopted
            && metadata.adopted_pid.is_some()
            && metadata.adopted_start_time.is_some()
            && runtime.session_path.is_some();
        let prior_generation = self
            .agent_observer_generation_by_pane
            .read()
            .get(&pane_id)
            .copied()
            .unwrap_or_default();
        let opencode_view = (runtime.harness == AgentHarness::Opencode)
            .then(|| self.opencode_view(pane_id))
            .flatten();
        let pane_reports = self.pane_reports(pane_id, metadata.adopted_pid);
        let mut schedule_rate_limited_trailing_refresh = false;
        let request = {
            let mut observer_state_by_pane = self.agent_observer_state_by_pane.write();
            let observer_state = observer_state_by_pane.entry(pane_id).or_default();
            observer_state.latest_generation =
                observer_state.latest_generation.max(prior_generation);
            if !Self::should_refresh_harness_runtime(observer_state, refresh_policy, now) {
                counter!("mux.agent_observer.refresh.skipped.rate").increment(1);
                schedule_rate_limited_trailing_refresh =
                    schedule_trailing_refresh && requires_lossless_observation;
                None
            } else {
                observer_state.latest_generation += 1;
                self.agent_observer_generation_by_pane
                    .write()
                    .insert(pane_id, observer_state.latest_generation);
                observer_state.last_requested_at = Some(now);
                let request = AgentObserverRequest {
                    pane_id,
                    generation: observer_state.latest_generation,
                    requested_at: Instant::now(),
                    metadata: metadata.clone(),
                    runtime: AgentRuntimeSnapshot {
                        pane_reports: pane_reports.clone(),
                        ..runtime.clone()
                    },
                    expected_session: self
                        .pending_agent_restores
                        .read()
                        .get(&pane_id)
                        .map(|pending| ExpectedAgentSession {
                            harness: pending.harness.clone(),
                            session_id: pending.session_id.clone(),
                        })
                        // A Codex reports the thread it shows with OSC 7577.
                        .or_else(|| {
                            let pid = metadata.adopted_pid?;
                            (runtime.harness == AgentHarness::Codex)
                                .then(|| self.reported_thread(pane_id, pid))
                                .flatten()
                                .map(|session_id| ExpectedAgentSession {
                                    harness: AgentHarness::Codex,
                                    session_id,
                                })
                        }),
                    opencode_view,
                    adopted,
                    schedule_trailing_refresh: schedule_trailing_refresh
                        && requires_lossless_observation,
                };

                if observer_state.inflight_generation.is_some() {
                    if observer_state.pending_request.replace(request).is_some() {
                        counter!("mux.agent_observer.refresh.replaced_pending.rate").increment(1);
                    } else {
                        counter!("mux.agent_observer.refresh.coalesced.rate").increment(1);
                    }
                    None
                } else {
                    observer_state.inflight_generation = Some(request.generation);
                    Some(request)
                }
            }
        };

        if schedule_rate_limited_trailing_refresh {
            self.schedule_trailing_agent_observer_refresh(pane_id);
        }

        let Some(request) = request else {
            return;
        };

        counter!("mux.agent_observer.refresh.scheduled.rate").increment(1);
        self.dispatch_agent_observer_request(request);
    }

    /// What the pane's OpenCode shows of its session, for an observation.
    fn opencode_view(&self, pane_id: PaneId) -> Option<OpencodeView> {
        let title = self.get_pane(pane_id)?.get_title();
        let followed_by_others = self
            .agent_runtime_by_pane
            .read()
            .iter()
            .filter(|(other, runtime)| {
                **other != pane_id && runtime.alive && runtime.harness == AgentHarness::Opencode
            })
            .filter_map(|(_, runtime)| runtime.session_path.clone())
            .collect();
        let panes = self.opencode_panes.lock();
        let pane = panes.get(&pane_id).cloned().unwrap_or_default();
        // A text also sent to another pane does not tell the two apart.
        let sent = pane.sent.filter(|(sha256, at)| {
            !panes.iter().any(|(other, other_pane)| {
                *other != pane_id
                    && other_pane
                        .last_sent
                        .as_ref()
                        .is_some_and(|(other_sha256, other_at)| {
                            other_sha256 == sha256
                                && (*other_at - *at).abs().to_std().unwrap_or_default()
                                    < SAME_TEXT_SENT_WITHIN
                        })
            })
        });
        Some(OpencodeView {
            title,
            left_at: pane.left_at,
            sent,
            followed_by_others,
        })
    }

    fn is_opencode_pane(&self, pane_id: PaneId) -> bool {
        self.agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| runtime.harness == AgentHarness::Opencode)
    }

    /// Notes that the pane's title changed, which OpenCode does when its
    /// user goes to another session, and observes the pane now.
    pub(crate) fn note_opencode_title_change(&self, pane_id: PaneId) {
        if !self.is_opencode_pane(pane_id) {
            return;
        }
        self.opencode_panes
            .lock()
            .entry(pane_id)
            .or_default()
            .left_at
            .get_or_insert_with(Utc::now);
        self.observe_agent_now(pane_id);
    }

    /// Notes a text about to be submitted to the pane, which shows up in the
    /// session its OpenCode shows.
    pub(crate) fn note_opencode_send(&self, pane_id: PaneId, text: &str) {
        if self.is_opencode_pane(pane_id) {
            let sent = Some((crate::agent::message_sha256(text), Utc::now()));
            let mut panes = self.opencode_panes.lock();
            let pane = panes.entry(pane_id).or_default();
            pane.sent = sent.clone();
            pane.last_sent = sent;
        }
    }

    /// Drops the signs an observation used, but not newer ones.
    fn settle_opencode_pane(&self, pane_id: PaneId, used: &OpencodePane) {
        if let Some(pane) = self.opencode_panes.lock().get_mut(&pane_id) {
            if pane.left_at == used.left_at {
                pane.left_at = None;
            }
            if pane.sent == used.sent {
                pane.sent = None;
            }
        }
    }

    /// The process an observation of the pane must have been made for: the
    /// registered agent's, or the detected candidate's.
    fn observed_process(&self, pane_id: PaneId) -> Option<(u32, u64)> {
        match self.get_agent_metadata_for_pane(pane_id) {
            Some(metadata) => metadata.adopted_pid.zip(metadata.adopted_start_time),
            None => self
                .agent_adoption_candidates
                .read()
                .get(&pane_id)
                .and_then(|candidate| candidate.foreground_pid.zip(candidate.process_start_time)),
        }
    }

    fn apply_agent_observer_update(&self, update: AgentObserverUpdate) {
        if self
            .get_agent_metadata_for_pane(update.pane_id)
            .is_some_and(|metadata| metadata.codex_app_server.is_some())
        {
            self.agent_observer_state_by_pane
                .write()
                .remove(&update.pane_id);
            counter!("mux.agent_observer.refresh.dropped_app_server.rate").increment(1);
            return;
        }

        let schedule_trailing_refresh = update.schedule_trailing_refresh;
        let current_process = self.observed_process(update.pane_id);
        let next_request = {
            let mut observer_state_by_pane = self.agent_observer_state_by_pane.write();
            let Some(observer_state) = observer_state_by_pane.get_mut(&update.pane_id) else {
                counter!("mux.agent_observer.refresh.dropped_no_state.rate").increment(1);
                return;
            };

            if observer_state.inflight_generation == Some(update.generation) {
                observer_state.inflight_generation = None;
            }
            if update.process == current_process && update.observed_stamps.is_some() {
                observer_state.observed_stamps = update.observed_stamps.clone();
            }

            // Observations of a pane complete in request order, so the newest
            // completed one is applied even while a newer one is queued.
            // Waiting for no queued request would starve an agent that keeps
            // producing output. An observation of a replaced process is
            // stale.
            let is_stale = update.process != current_process;
            let next_request = observer_state.pending_request.take().map(|request| {
                observer_state.inflight_generation = Some(request.generation);
                request
            });

            if is_stale {
                counter!("mux.agent_observer.refresh.stale.rate").increment(1);
            }

            (is_stale, next_request)
        };

        if let Some(request) = next_request.1 {
            self.dispatch_agent_observer_request(request);
        }

        if next_request.0 {
            return;
        }

        let Some((_domain_id, _window_id, tab_id)) = self.resolve_pane_id(update.pane_id) else {
            counter!("mux.agent_observer.refresh.dropped_missing_pane.rate").increment(1);
            return;
        };
        if self.get_agent_metadata_for_pane(update.pane_id).is_none()
            && !self.detected_agent_panes.read().contains(&update.pane_id)
        {
            counter!("mux.agent_observer.refresh.dropped_missing_target.rate").increment(1);
            return;
        }

        if let Some(used) = &update.opencode_settled {
            self.settle_opencode_pane(update.pane_id, used);
        }

        // Read before locking runtimes, which reading the pane must not nest
        // inside.
        let screen = self.agent_screen(update.pane_id, &update.runtime);
        // Agent names by pane, read before runtimes, the order installing an
        // agent takes their locks in.
        let registered = self
            .agent_metadata_by_pane
            .read()
            .iter()
            .map(|(pane_id, metadata)| (*pane_id, metadata.name.clone()))
            .collect::<HashMap<_, _>>();

        let (before_title, after_title, session_identity_changed) = {
            let mut runtime_by_pane = self.agent_runtime_by_pane.write();
            // A session belongs to one agent: a registered agent is not given
            // a session another live registered agent already follows, as a
            // second process resuming it, or one matched to it for want of
            // its own, would show.
            let pane_id = update.pane_id;
            let mut session_path = update.runtime.session_path;
            let mut observer_error = update.runtime.observer_error;
            if registered.contains_key(&pane_id) {
                let holder = session_path.as_ref().and_then(|session| {
                    runtime_by_pane.iter().find_map(|(other_pane, other)| {
                        (*other_pane != pane_id
                            && other.alive
                            && other.session_path.as_ref() == Some(session))
                        .then(|| {
                            registered
                                .get(other_pane)
                                .map(|name| (*other_pane, name.clone()))
                        })
                        .flatten()
                    })
                });
                if let Some((holder_pane, holder_name)) = holder {
                    observer_error = Some(format!(
                        "this agent's process shows the session agent {holder_name} in pane \
                         {holder_pane} already follows, {}; one session is followed by one agent",
                        session_path.take().unwrap_or_default()
                    ));
                }
            }
            let Some(runtime) = runtime_by_pane.get_mut(&update.pane_id) else {
                counter!("mux.agent_observer.refresh.dropped_missing_runtime.rate").increment(1);
                return;
            };

            let before_title = Self::title_fingerprint(runtime);
            let before_session_path = runtime.session_path.clone();
            let previous_turn = runtime.observed_turn.clone();
            runtime.harness = update.runtime.harness;
            runtime.transport = update.runtime.transport;
            runtime.observed_at = update.runtime.observed_at;
            runtime.session_path = session_path;
            runtime.progress_summary = update.runtime.progress_summary;
            runtime.harness_mode = update.runtime.harness_mode;
            runtime.turn_phase = update.runtime.turn_phase;
            runtime.turn_state = update.runtime.turn_state;
            // A session the agent switched to, as with `/clear` or `/new`,
            // has no completed turn yet; the agent's latest is still the one
            // from before.
            runtime.last_turn_completed_at = update
                .runtime
                .last_turn_completed_at
                .or(runtime.last_turn_completed_at);
            runtime.last_message_at = runtime.last_message_at.max(update.runtime.last_message_at);
            runtime.observed_turn = update.runtime.observed_turn;
            runtime.observer_error = observer_error;
            // Derived from this observation, so that a dialog that closed
            // no longer marks the agent as waiting for an approval.
            runtime.attention_reason = update.runtime.attention_reason;
            runtime.background_job = update.runtime.background_job;
            runtime.observer_started_at = update.runtime.observer_started_at;
            runtime.last_harness_refresh_at = update.runtime.last_harness_refresh_at;
            // Observed progress, such as input a harness queued into its turn,
            // acknowledges sends. Keep the newest of observed and recorded
            // progress.
            runtime.last_progress_at = runtime
                .last_progress_at
                .max(update.runtime.last_progress_at);
            screen.apply(runtime, previous_turn.as_ref());
            finalize_runtime_snapshot(runtime);
            runtime.status = derive_runtime_status(runtime);
            (
                before_title,
                Self::title_fingerprint(runtime),
                before_session_path != runtime.session_path,
            )
        };

        histogram!("mux.agent_observer.refresh.apply.queue_delay").record(update.queue_delay);
        histogram!("mux.agent_observer.refresh.apply.latency").record(update.refresh_elapsed);
        counter!("mux.agent_observer.refresh.applied.rate").increment(1);

        self.report_claude_menu(update.pane_id);
        self.report_claude_screen_question(update.pane_id);
        self.report_devin_prompt(update.pane_id);
        self.report_agy_prompt(update.pane_id);
        self.report_agy_quota(update.pane_id);

        if schedule_trailing_refresh {
            self.schedule_trailing_agent_observer_refresh(update.pane_id);
        }

        let mut adopted = false;
        if self.get_agent_metadata_for_pane(update.pane_id).is_none()
            && self.detected_agent_panes.read().contains(&update.pane_id)
        {
            let pending_restore = self
                .pending_agent_restores
                .read()
                .contains_key(&update.pane_id);
            let candidate = self
                .agent_adoption_candidates
                .read()
                .get(&update.pane_id)
                .cloned();
            let runtime = self
                .agent_runtime_by_pane
                .read()
                .get(&update.pane_id)
                .cloned();
            match (candidate, runtime) {
                (Some(candidate), Some(runtime)) => {
                    if pending_restore {
                        if matches!(
                            self.complete_pending_agent_restore(
                                update.pane_id,
                                candidate,
                                runtime,
                            ),
                            AgentRestoreOutcome::Completed
                        ) {
                            adopted = true;
                        }
                    } else if !self.candidate_matches_current_process(&candidate) {
                        self.clear_detected_agent_info(update.pane_id);
                    } else if Self::agent_auto_adopt_on_confirmed_session_match()
                        && runtime.harness == candidate.harness
                        && runtime.session_path.is_some()
                    {
                        adopted = self.auto_adopt_candidate(candidate, runtime).is_some();
                    }
                }
                _ => {}
            }
        }

        if !adopted && before_title != after_title {
            self.notify_tab_title_changed(tab_id);
        }
        if session_identity_changed {
            if let (Some(metadata), Some(runtime)) = (
                self.get_agent_metadata_for_pane(update.pane_id),
                self.agent_runtime_by_pane
                    .read()
                    .get(&update.pane_id)
                    .cloned(),
            ) {
                self.agent_artifact_watcher.lock().watch_pane(
                    update.pane_id,
                    &runtime.harness,
                    &metadata.declared_cwd,
                    runtime.session_path.as_deref(),
                );
                crate::session_persistence::request_session_save();
            } else if let Some(runtime) = self
                .agent_runtime_by_pane
                .read()
                .get(&update.pane_id)
                .cloned()
            {
                self.agent_artifact_watcher.lock().set_confirmed_artifact(
                    update.pane_id,
                    &runtime.harness,
                    runtime.session_path.as_deref(),
                );
            }
        }
    }

    fn schedule_trailing_agent_observer_refresh(&self, pane_id: PaneId) {
        let should_schedule = {
            let mut states = self.agent_observer_state_by_pane.write();
            let Some(state) = states.get_mut(&pane_id) else {
                return;
            };
            if state.trailing_refresh_scheduled {
                false
            } else {
                state.trailing_refresh_scheduled = true;
                true
            }
        };
        if !should_schedule {
            return;
        }
        if self.agent_observer_timer_tx.send(pane_id).is_err() {
            if let Some(state) = self.agent_observer_state_by_pane.write().get_mut(&pane_id) {
                state.trailing_refresh_scheduled = false;
            }
        }
    }

    fn title_fingerprint(runtime: &AgentRuntimeSnapshot) -> AgentTitleFingerprint {
        AgentTitleFingerprint {
            harness: runtime.harness.clone(),
            transport: runtime.transport.clone(),
            has_session_path: runtime.session_path.is_some(),
            turn_state: runtime.turn_state.clone(),
            last_turn_completed_at: runtime.last_turn_completed_at,
            last_message_at: runtime.last_message_at,
            attention_reason: runtime.attention_reason.clone(),
        }
    }

    /// Record a prompt that Wakterm atomically submitted to the provider.
    ///
    /// Raw PTY input is not sufficient evidence: Enter can launch a provider,
    /// choose a resume target, or navigate the TUI without starting a turn.
    pub fn record_agent_prompt_submission(&self, pane_id: PaneId) {
        self.record_agent_input_generation(pane_id, "prompt");
        self.mark_agent_prompt_submitted(pane_id);
    }

    /// Records a submitted prompt as the agent's latest input, which shows it
    /// working until its provider records the turn's end.
    pub(crate) fn mark_agent_prompt_submitted(&self, pane_id: PaneId) {
        self.refresh_agent_runtime_for_pane_with_update(
            pane_id,
            true,
            AgentRefreshPolicy::Throttled,
            |runtime| {
                let now = chrono::Utc::now();
                runtime.last_input_at = Some(now);
                runtime.observed_at = now;
            },
        );
    }

    /// Undoes `mark_agent_prompt_submitted` for a prompt that was taken back
    /// out of the input box, so that the agent does not show as working.
    pub(crate) fn unmark_agent_prompt_submitted(
        &self,
        pane_id: PaneId,
        before: &AgentRuntimeSnapshot,
    ) {
        let (last_input_at, turn_state) = (before.last_input_at, before.turn_state.clone());
        self.refresh_agent_runtime_for_pane_with_update(
            pane_id,
            true,
            AgentRefreshPolicy::Immediate,
            |runtime| {
                runtime.last_input_at = last_input_at;
                runtime.turn_state = turn_state.clone();
            },
        );
    }

    /// Counts input that reached an agent pane's program, naming its kind,
    /// such as "keyboard" or "mouse", for diagnostics.
    /// Counts mouse input that reaches an agent's program as input that
    /// interrupts a prompt being delivered, unless it cannot change what the
    /// prompt submits: moving the pointer with no button held changes no
    /// program's input, and no mouse input changes Claude's or Grok's. Both
    /// scroll their conversation with the wheel and move the cursor or the
    /// keyboard's focus on a click, while a prompt is written whole into the
    /// empty input box and Enter submits the box wherever the cursor is,
    /// once Wakterm has moved Grok's focus back. A frozen agent is woken
    /// either way, since the event reaches its program.
    pub(crate) fn record_agent_mouse_input(
        &self,
        pane_id: PaneId,
        event: &wakterm_term::input::MouseEvent,
    ) {
        use wakterm_term::input::{MouseButton, MouseEventKind};
        let hover = event.kind == MouseEventKind::Move && event.button == MouseButton::None;
        let scrolls = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| {
                matches!(runtime.harness, AgentHarness::Claude | AgentHarness::Grok)
            });
        if hover || scrolls {
            if self.get_agent_metadata_for_pane(pane_id).is_some() {
                self.thaw_agent_pane(pane_id);
            }
            return;
        }
        // Named in the refusal of an interrupted delivery.
        let kind = match (event.kind, event.button) {
            (_, MouseButton::WheelUp(_))
            | (_, MouseButton::WheelDown(_))
            | (_, MouseButton::WheelLeft(_))
            | (_, MouseButton::WheelRight(_)) => "mouse wheel",
            (MouseEventKind::Move, _) => "mouse drag",
            _ => "mouse click",
        };
        self.record_agent_input_generation(pane_id, kind);
    }

    pub(crate) fn record_agent_input_generation(&self, pane_id: PaneId, kind: &'static str) {
        if self.get_agent_metadata_for_pane(pane_id).is_none() {
            return;
        }
        // Input reaches the program right after this, so a frozen agent
        // must be running again first.
        self.thaw_agent_pane(pane_id);
        let mut inputs = self.agent_input_by_pane.write();
        let input = inputs.entry(pane_id).or_default();
        input.generation += 1;
        input.last_kind = kind;
        input.at = Some(Instant::now());
    }

    /// Reports Devin's permission prompt as an approval request when the
    /// agent in the pane is a Devin in a running turn and its screen shows
    /// the prompt. Devin records nothing about the prompt while it is up.
    /// Reports agy's tool confirmation prompt as an approval request while
    /// agy reports itself blocked on a permission, reading the prompt's rows
    /// from its screen, the only place agy shows them.
    fn report_agy_prompt(&self, pane_id: PaneId) {
        let is_agy = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| runtime.harness == AgentHarness::Agy);
        let (true, Some(metadata), Some(pane)) = (
            is_agy,
            self.get_agent_metadata_for_pane(pane_id),
            self.get_pane(pane_id),
        ) else {
            self.agy_prompts.lock().remove(&pane_id);
            return;
        };
        let Some(status) = pane
            .program_status()
            .filter(|status| status.blocked() && status.kind.as_deref() == Some("permission"))
        else {
            self.agy_prompts.lock().remove(&pane_id);
            return;
        };
        let Some(prompt) =
            crate::harness::agy::prompt::parse(&crate::harness::agy::prompt::screen(&pane))
        else {
            return;
        };
        let shown_at = {
            let mut prompts = self.agy_prompts.lock();
            match prompts.get(&pane_id) {
                Some((shown, shown_at)) if *shown == prompt => *shown_at,
                _ => {
                    let now = Utc::now();
                    prompts.insert(pane_id, (prompt.clone(), now));
                    now
                }
            }
        };
        let _ = self
            .agent_observer_tx
            .send(AgentObserverCommand::AgyPrompt {
                metadata: (*metadata).clone(),
                shown_at,
                prompt,
                message: status.message,
            });
    }

    /// The quota warning the agy in the pane shows as the last thing above
    /// its input box, and when the quota resets, worked out when the warning
    /// is first seen. A warning redrawn after a restart is dated, as any
    /// other, from the last step of the conversation.
    fn agy_quota_shown(&self, pane_id: PaneId) -> Option<AgyQuotaShown> {
        /// How far above the visible lines a warning is looked for: in a
        /// short pane the menu pushes it out of view.
        const ROWS_ABOVE: isize = 40;
        let session = {
            let runtimes = self.agent_runtime_by_pane.read();
            let runtime = runtimes.get(&pane_id)?;
            if runtime.harness != AgentHarness::Agy {
                return None;
            }
            runtime.session_path.clone()
        };
        let pane = self.get_pane(pane_id)?;
        let dims = pane.get_dimensions();
        let top = (dims.physical_top - ROWS_ABOVE).max(dims.scrollback_top);
        let (_, lines) = pane.get_lines(top..dims.physical_top + dims.viewport_rows as isize);
        let Some(quota) = crate::harness::agy::quota::warning(&lines) else {
            self.agy_quotas.lock().remove(&pane_id);
            return None;
        };
        if let Some(shown) = self.agy_quotas.lock().get(&pane_id) {
            if shown.quota == quota {
                return Some(shown.clone());
            }
        }
        let resets_at = session
            .and_then(|session| crate::harness::agy::last_step_at(std::path::Path::new(&session)))
            .and_then(|failed_at| quota.resets_at(&failed_at.with_timezone(&chrono::Local)));
        let shown = AgyQuotaShown {
            quota,
            seen_at: Utc::now(),
            resets_at,
        };
        self.agy_quotas.lock().insert(pane_id, shown.clone());
        Some(shown)
    }

    /// Reports that the turn of the agy in the pane ended because agy ran
    /// out of quota, while the pane shows so.
    fn report_agy_quota(&self, pane_id: PaneId) {
        let Some(metadata) = self.get_agent_metadata_for_pane(pane_id) else {
            return;
        };
        let Some(shown) = self.agy_quota_shown(pane_id) else {
            return;
        };
        let Some(failed_step) = shown.quota.failed_step else {
            return;
        };
        let _ = self.agent_observer_tx.send(AgentObserverCommand::AgyQuota {
            metadata: (*metadata).clone(),
            seen_at: shown.seen_at,
            failed_step,
            detail: shown.quota.describe(shown.resets_at),
        });
    }

    /// The agy prompt the pane was last reported showing, and when it
    /// appeared.
    pub(crate) fn agy_prompt_shown(
        &self,
        pane_id: PaneId,
    ) -> Option<(crate::harness::agy::prompt::AgyPrompt, DateTime<Utc>)> {
        self.agy_prompts.lock().get(&pane_id).cloned()
    }

    fn report_devin_prompt(&self, pane_id: PaneId) {
        let running = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| {
                runtime.harness == AgentHarness::Devin
                    && runtime.turn_state == crate::agent::AgentTurnState::WaitingOnAgent
            });
        let (true, Some(metadata), Some(pane)) = (
            running,
            self.get_agent_metadata_for_pane(pane_id),
            self.get_pane(pane_id),
        ) else {
            self.devin_prompts.lock().remove(&pane_id);
            return;
        };
        let Some(prompt) =
            crate::harness::devin::prompt::parse(&crate::harness::devin::prompt::screen(&pane))
        else {
            self.devin_prompts.lock().remove(&pane_id);
            return;
        };
        let shown_at = {
            let mut prompts = self.devin_prompts.lock();
            match prompts.get(&pane_id) {
                Some((shown, shown_at)) if shown.same_prompt(&prompt) => *shown_at,
                _ => {
                    let now = Utc::now();
                    prompts.insert(pane_id, (prompt.clone(), now));
                    now
                }
            }
        };
        let _ = self
            .agent_observer_tx
            .send(AgentObserverCommand::DevinPrompt {
                metadata: (*metadata).clone(),
                shown_at,
                prompt,
            });
    }

    /// Reports the question Claude's screen shows while Claude reports it is
    /// waiting for the user's answer. The writer requests it unless the
    /// turn's transcript already asked it, which the writer reads first.
    fn report_claude_screen_question(&self, pane_id: PaneId) {
        let waiting = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| {
                runtime.harness == AgentHarness::Claude && agent::claude_waiting_for_input(runtime)
            });
        if !waiting {
            self.claude_screen_questions.lock().remove(&pane_id);
            return;
        }
        let (Some(metadata), Some(pane)) = (
            self.get_agent_metadata_for_pane(pane_id),
            self.get_pane(pane_id),
        ) else {
            return;
        };
        let Some(question) = claude_question_screen::parse(&claude_menu::screen(&pane)) else {
            return;
        };
        if self
            .claude_screen_questions
            .lock()
            .insert(pane_id, question.clone())
            .is_some_and(|shown| shown == question)
        {
            return;
        }
        let _ = self
            .agent_observer_tx
            .send(AgentObserverCommand::ClaudeScreenQuestion {
                metadata: (*metadata).clone(),
                shown_at: Utc::now(),
                question,
            });
    }

    /// Reports a Claude confirmation menu as an approval request when the
    /// agent in the pane is a Claude that reports a dialog open and its
    /// screen shows a menu. Claude records nothing else about the menu.
    fn report_claude_menu(&self, pane_id: PaneId) {
        let dialog_open = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| {
                runtime.harness == AgentHarness::Claude && agent::claude_dialog_open(runtime)
            });
        if !dialog_open {
            self.claude_menus.lock().remove(&pane_id);
            return;
        }
        let (Some(metadata), Some(pane)) = (
            self.get_agent_metadata_for_pane(pane_id),
            self.get_pane(pane_id),
        ) else {
            return;
        };
        // A screen read mid-redraw may show no menu; the dialog closing is
        // what ends one.
        let Some(menu) = claude_menu::parse(&claude_menu::screen(&pane)) else {
            return;
        };
        let shown_at = {
            let mut menus = self.claude_menus.lock();
            match menus.get(&pane_id) {
                Some((shown, shown_at)) if shown.same_menu(&menu) => *shown_at,
                _ => {
                    let now = Utc::now();
                    menus.insert(pane_id, (menu.clone(), now));
                    now
                }
            }
        };
        let _ = self
            .agent_observer_tx
            .send(AgentObserverCommand::ClaudeMenu {
                metadata: (*metadata).clone(),
                shown_at,
                menu,
            });
    }

    /// Whether a message written to the agent's pane now would arrive in an
    /// empty input box, judged from the pane's screen.
    pub fn agent_input_box(&self, pane_id: PaneId) -> AgentInputBox {
        let Some(harness) = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .map(|runtime| runtime.harness.clone())
        else {
            return AgentInputBox::Ready;
        };
        let Some(pane) = self.get_pane(pane_id) else {
            return AgentInputBox::Ready;
        };
        let dims = pane.get_dimensions();
        let top = dims.physical_top;
        let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
        if harness == AgentHarness::Agy && crate::harness::agy::feedback_survey(&lines) {
            return AgentInputBox::AgySurvey;
        }
        // A message to an agy out of quota would only fail, so it waits. The
        // menu is left for the user meanwhile, who may buy credits or switch
        // model in it; either way agy then shows more than the warning once
        // it is used again.
        if harness == AgentHarness::Agy {
            if let Some(shown) = self.agy_quota_shown(pane_id) {
                if shown.resets_at.is_some_and(|at| at > Utc::now()) {
                    return AgentInputBox::Blocked(format!(
                        "agy is out of quota: {}",
                        shown.quota.describe(shown.resets_at)
                    ));
                }
            }
            if crate::harness::agy::quota::menu_open(&lines) {
                return AgentInputBox::AgyQuotaMenu;
            }
        }
        if let Some(dialog) = self.reported_dialog(pane_id) {
            return AgentInputBox::Blocked(dialog);
        }
        if self.typed_prompt_in_box(pane_id) {
            return AgentInputBox::UnsentPrompt;
        }
        let Some(reason) = agent::input_box_blocked(&harness, &lines) else {
            if harness == AgentHarness::Grok
                && crate::harness::grok::input_box(&lines)
                    .is_some_and(|state| state.transcript_focused)
            {
                return AgentInputBox::GrokTranscriptFocused;
            }
            return AgentInputBox::Ready;
        };
        if harness != AgentHarness::Claude {
            return AgentInputBox::Blocked(reason.to_string());
        }
        let recent_input = self
            .agent_input_by_pane
            .read()
            .get(&pane_id)
            .and_then(|input| Some((input.last_kind, input.at?.elapsed())))
            .filter(|(_, age)| *age < CLAUDE_DRAFT_IDLE);
        let cursor = pane.get_cursor_position();
        let row = <usize as std::convert::TryFrom<_>>::try_from(cursor.y - top).ok();
        if recent_input.is_none()
            && cursor.visibility == termwiz::surface::CursorVisibility::Visible
            && row.is_some_and(|row| agent::claude_caret_at_box_start(&lines, row, cursor.x))
        {
            if let Some(text) = agent::claude_draft_on_prompt_row(&lines) {
                if self.claude_stale_box_text.read().get(&pane_id) == Some(&text) {
                    return AgentInputBox::Ready;
                }
                return AgentInputBox::ClaudeTextAfterCaret(text);
            }
        }
        // Names the input that makes the draft look typed, since nothing
        // else records which input that was.
        if let Some((kind, age)) = recent_input {
            return AgentInputBox::Blocked(format!(
                "{reason}: the pane received {kind} input {} s ago",
                age.as_secs()
            ));
        }
        match agent::claude_stash_key(self.agent_pid(pane_id)) {
            Ok(_) => AgentInputBox::IdleClaudeDraft,
            Err(why) => AgentInputBox::Blocked(format!("the input box holds a draft, and {why}")),
        }
    }

    /// What the agent in the pane waits on the user for, when it reports a
    /// dialog that has the keyboard, such as a permission prompt, which its
    /// screen draws where the input box was.
    pub(crate) fn reported_dialog(&self, pane_id: PaneId) -> Option<String> {
        let harness = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)?
            .harness
            .clone();
        let name = match harness {
            AgentHarness::Agy => "agy",
            AgentHarness::Qwen => "Qwen Code",
            AgentHarness::Pi => "Pi",
            _ => return None,
        };
        let pane = self.get_pane(pane_id)?;
        let status = pane.program_status().filter(|status| status.blocked())?;
        if harness == AgentHarness::Agy {
            let own_text = self.typed_prompt_in_box(pane_id);
            let lines = Self::visible_lines(&pane);
            if !harness::agy::dialog_may_be_open(&status, &lines, own_text) {
                return None;
            }
        }
        Some(format!(
            "{name} is waiting for the user: {}",
            status
                .title
                .or(status.message)
                .or(status.kind)
                .unwrap_or_else(|| "a dialog".to_string())
        ))
    }

    /// Whether a permission prompt or another menu has the keyboard in the
    /// pane's Devin.
    pub(crate) fn devin_menu_open(&self, pane: &Arc<dyn Pane>) -> bool {
        crate::harness::devin::prompt::menu_open(&Self::visible_lines(pane))
    }

    /// Presses Space in a Grok whose transcript has the keyboard, which moves
    /// it to the input box.
    pub(crate) fn focus_grok_input_box(&self, pane_id: PaneId) -> anyhow::Result<()> {
        self.press_own_keys(pane_id, b" ")
    }

    /// Whether the pane's agy shows a turn running on its screen, by the
    /// "esc to cancel" hint under its input box. agy records a turn's end
    /// before it redraws that hint, so for a moment after a turn its records
    /// show it idle while its screen still shows the turn.
    pub fn agy_screen_shows_turn(&self, pane_id: PaneId) -> bool {
        self.agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| runtime.harness == AgentHarness::Agy)
            && self.get_pane(pane_id).is_some_and(|pane| {
                let dims = pane.get_dimensions();
                let top = dims.physical_top;
                let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
                crate::harness::agy::input_box(&lines).is_some_and(|state| state.working)
            })
    }

    /// Takes a message written into agy's input box back out before Enter
    /// when agy is running a turn, for a message that must start its own turn:
    /// agy would hold it and later send it joined with whatever else it holds
    /// then, such as the user's next question. The text is removed one line
    /// at a time: Ctrl+U clears a line and Backspace joins it to the one
    /// above. Returns whether it was removed; an error when it could not be.
    pub fn withdraw_typed_input_if_agent_working(&self, pane_id: PaneId) -> anyhow::Result<bool> {
        let is_agy = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| runtime.harness == AgentHarness::Agy);
        if !is_agy {
            return Ok(false);
        }
        let pane = self
            .get_pane(pane_id)
            .with_context(|| format!("pane {pane_id} disappeared"))?;
        let screen = |pane: &Arc<dyn Pane>| {
            let dims = pane.get_dimensions();
            let top = dims.physical_top;
            let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
            crate::harness::agy::input_box(&lines)
        };
        let Some(state) = screen(&pane).filter(|state| state.working) else {
            return Ok(false);
        };
        let mut keys = b"\x15\x7f".repeat(state.rows);
        keys.push(0x15);
        pane.writer().write_all(&keys)?;
        Ok(true)
    }

    /// Whether the pane shows that no turn runs. agy shows its input box
    /// with its idle hint, or the feedback survey it shows after a turn
    /// ends; Devin shows its empty input box with the placeholder it uses
    /// between turns. Other harnesses are not read.
    /// What the agent's pane shows that its harness's records do not, for
    /// an observation of those records. The observer and prompt admission
    /// both apply it, so that they judge an agent alike.
    pub(crate) fn agent_screen(
        &self,
        pane_id: PaneId,
        runtime: &AgentRuntimeSnapshot,
    ) -> agent::AgentScreen {
        // A harness can stop a turn without recording its end: agy on an
        // error it only shows in the pane, such as a quota or safety-filter
        // block, or a turn a restart interrupted, and Devin when the user
        // interrupts it while it generates, and OpenCode, Devin and Gemini
        // when a restart interrupts them. Its
        // screen then shows it waiting for input, as agy's also does while a
        // turn waits for a background task, which does not stop it.
        let turn_stopped = agent::turn_running(runtime)
            && runtime.turn_phase.as_deref() != Some(crate::harness::agy::BACKGROUND_TASK_PHASE)
            && self.harness_idle_on_screen(&runtime.harness, pane_id);
        // Read only for a Claude with no record of its session, which the
        // screen tells apart: still starting, or past its startup prompts.
        let claude_input_box = runtime.turn_phase.as_deref() == Some(agent::CLAUDE_STARTING_PHASE)
            && self.get_pane(pane_id).is_some_and(|pane| {
                let dims = pane.get_dimensions();
                let top = dims.physical_top;
                let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
                agent::claude_prompt_row(&lines).is_some()
            });
        agent::AgentScreen {
            turn_stopped,
            waiting_for_first_input: self.waiting_for_first_input(pane_id, runtime),
            claude_input_box,
            // These record a tool call they wait for the user to allow like
            // one that runs.
            waiting_for: match runtime.harness {
                AgentHarness::Grok => self.get_pane(pane_id).and_then(|pane| {
                    crate::harness::grok::waiting_for(
                        pane.program_status().as_ref(),
                        &pane.get_title(),
                    )
                }),
                AgentHarness::Qwen | AgentHarness::Pi => self
                    .get_pane(pane_id)
                    .and_then(|pane| pane.program_status())
                    .and_then(|status| crate::harness::turns::waiting_for(&status)),
                _ => None,
            },
        }
    }

    fn harness_idle_on_screen(&self, harness: &AgentHarness, pane_id: PaneId) -> bool {
        if !matches!(
            harness,
            AgentHarness::Agy | AgentHarness::Devin | AgentHarness::Gemini | AgentHarness::Opencode
        ) {
            return false;
        }
        self.get_pane(pane_id).is_some_and(|pane| {
            let dims = pane.get_dimensions();
            let top = dims.physical_top;
            let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
            match harness {
                AgentHarness::Agy => {
                    crate::harness::agy::input_box(&lines).is_some_and(|state| state.idle)
                        || crate::harness::agy::feedback_survey(&lines)
                        || crate::harness::agy::quota::menu_open(&lines)
                }
                AgentHarness::Gemini => crate::harness::gemini::idle_on_screen(&lines),
                AgentHarness::Opencode => {
                    crate::harness::opencode::input_box(&lines).is_some_and(|text| text.is_empty())
                        && crate::harness::opencode::working(&lines) == Some(false)
                }
                _ => crate::harness::devin::input_box(&lines)
                    .is_some_and(|state| state.text.is_empty() && !state.working),
            }
        })
    }

    /// Whether the agent in the pane has no session yet and its screen shows
    /// it waiting for input. agy and OpenCode start their session, and the
    /// records Wakterm observes, only with their first input, so until then
    /// an empty input box is the only record of their state: agy's with its
    /// idle hint, OpenCode's holding nothing but its placeholder.
    pub(crate) fn waiting_for_first_input(
        &self,
        pane_id: PaneId,
        runtime: &AgentRuntimeSnapshot,
    ) -> bool {
        if !matches!(runtime.harness, AgentHarness::Agy | AgentHarness::Opencode)
            || !runtime.alive
            || runtime.session_path.is_some()
        {
            return false;
        }
        self.get_pane(pane_id).is_some_and(|pane| {
            let dims = pane.get_dimensions();
            let top = dims.physical_top;
            let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
            match runtime.harness {
                AgentHarness::Agy => crate::harness::agy::input_box(&lines)
                    .is_some_and(|state| state.idle && !state.working && state.text.is_empty()),
                _ => {
                    crate::harness::opencode::input_box(&lines).is_some_and(|text| text.is_empty())
                }
            }
        })
    }

    /// The adopted process of the agent in the pane.
    fn agent_pid(&self, pane_id: PaneId) -> Option<u32> {
        self.get_agent_metadata_for_pane(pane_id)
            .and_then(|metadata| metadata.adopted_pid)
    }

    /// The incarnation of the agent in the pane.
    pub(crate) fn incarnation_in(&self, pane_id: PaneId) -> Option<String> {
        self.get_agent_metadata_for_pane(pane_id)
            .and_then(|metadata| agent_admission::incarnation_id(&metadata))
    }

    /// Whether input reached the pane's agent within the last `window`.
    pub(crate) fn agent_input_within(&self, pane_id: PaneId, window: Duration) -> bool {
        self.agent_input_by_pane
            .read()
            .get(&pane_id)
            .and_then(|input| input.at)
            .is_some_and(|at| at.elapsed() < window)
    }

    fn visible_lines(pane: &Arc<dyn Pane>) -> Vec<wakterm_term::Line> {
        let dims = pane.get_dimensions();
        let top = dims.physical_top;
        pane.get_lines(top..top + dims.viewport_rows as isize).1
    }

    /// The key that stops the turn running in the agent's pane, as its
    /// screen names it, or for Pi, which does not name it there, as its
    /// settings do.
    pub fn agent_stop_key(&self, pane_id: PaneId) -> Option<agent::StopKey> {
        let harness = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)?
            .harness
            .clone();
        let pane = self.get_pane(pane_id)?;
        let working = || {
            pane.program_status()
                .is_some_and(|status| status.state == "working")
        };
        if harness == AgentHarness::Pi {
            let pid = self.agent_pid(pane_id);
            return working()
                .then(|| harness::pi::stop_key(pid, &self.pane_reports(pane_id, pid)))
                .flatten()
                .map(|bytes| agent::StopKey {
                    bytes,
                    twice: false,
                    again: false,
                });
        }
        agent::stop_key(&harness, &Self::visible_lines(&pane))
    }

    /// agy's input box as its pane shows it, or None for another harness.
    pub fn agy_input_box(&self, pane_id: PaneId) -> Option<harness::agy::InputBox> {
        let is_agy = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| runtime.harness == AgentHarness::Agy);
        if !is_agy {
            return None;
        }
        harness::agy::input_box(&Self::visible_lines(&self.get_pane(pane_id)?))
    }

    /// Presses the key that sends the messages agy holds into its running
    /// turn, as agy names it beside them. Returns whether it named one.
    pub fn send_held_agy_messages(&self, pane_id: PaneId) -> anyhow::Result<bool> {
        let Some(key) = self
            .agy_input_box(pane_id)
            .and_then(|state| state.send_now_key)
        else {
            return Ok(false);
        };
        let bytes = agent::hinted_key_bytes(&key)
            .with_context(|| format!("agy's send-now key is {key}, which cannot be sent"))?;
        self.press_agent_key(pane_id, &bytes)?;
        Ok(true)
    }

    /// Writes a key to an agent's pane as input of its own.
    pub fn press_agent_key(&self, pane_id: PaneId, bytes: &[u8]) -> anyhow::Result<()> {
        let pane = self
            .get_pane(pane_id)
            .with_context(|| format!("pane {pane_id} disappeared"))?;
        pane.writer().write_all(bytes)?;
        Ok(())
    }

    /// Whether the agy pane's input box is empty.
    pub fn agy_input_box_empty(&self, pane_id: PaneId) -> bool {
        self.get_pane(pane_id).is_some_and(|pane| {
            let dims = pane.get_dimensions();
            let top = dims.physical_top;
            let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
            crate::harness::agy::input_box(&lines).is_some_and(|state| state.text.is_empty())
        })
    }

    /// Answers agy's feedback survey with its Skip choice, `0`, which closes
    /// it without rating anything.
    pub fn skip_agy_feedback_survey(&self, pane_id: PaneId) -> anyhow::Result<()> {
        let pane = self
            .get_pane(pane_id)
            .with_context(|| format!("pane {pane_id} disappeared"))?;
        self.thaw_agent_pane(pane_id);
        pane.writer().write_all(b"0")?;
        Ok(())
    }

    /// Closes agy's quota menu with Esc, which takes none of its items, if
    /// the pane still shows it.
    pub fn close_agy_quota_menu(&self, pane_id: PaneId) -> anyhow::Result<()> {
        let pane = self
            .get_pane(pane_id)
            .with_context(|| format!("pane {pane_id} disappeared"))?;
        self.thaw_agent_pane(pane_id);
        let dims = pane.get_dimensions();
        let top = dims.physical_top;
        let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
        if crate::harness::agy::quota::menu_open(&lines) {
            pane.writer().write_all(b"\x1b")?;
        }
        Ok(())
    }

    /// Presses the key of Claude's stash action in the pane, Ctrl+S unless
    /// the user rebound it, which moves the draft out of
    /// the input box. Claude puts it back after the next prompt is
    /// submitted. The key toggles, so this is only for a box that holds a
    /// draft.
    pub fn stash_claude_draft(&self, pane_id: PaneId) -> anyhow::Result<()> {
        let key = agent::claude_stash_key(self.agent_pid(pane_id)).map_err(|why| anyhow!(why))?;
        self.note_draft_set_aside(pane_id);
        self.press_own_keys(pane_id, &key)
    }

    /// Presses End in Claude's input box, which moves the caret only past
    /// text the box really holds. Returns whether the pane had to be thawed.
    pub fn press_end_in_claude_box(&self, pane_id: PaneId) -> anyhow::Result<bool> {
        let thawed = self.thaw_agent_pane(pane_id);
        self.press_own_keys(pane_id, b"\x1b[F")?;
        Ok(thawed)
    }

    /// Records that the text a Claude pane's screen shows in its input box
    /// is not in the box.
    pub fn note_claude_stale_box_text(&self, pane_id: PaneId, text: String) {
        self.claude_stale_box_text.write().insert(pane_id, text);
    }

    /// Notes that Enter is about to submit typed input to the pane, so that
    /// a steer into a running managed Codex turn can be followed: Codex can
    /// end the turn without using it and put the text back in its composer.
    pub fn note_codex_steer(&self, pane_id: PaneId) {
        let steering = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| {
                runtime.harness == AgentHarness::Codex
                    && runtime.transport == AgentTransport::CodexAppServerTui
                    && runtime.turn_state == AgentTurnState::WaitingOnAgent
            });
        if steering {
            self.codex_steers.lock().insert(
                pane_id,
                CodexSteer {
                    input_generation: self.agent_input_generation(pane_id),
                    event_sequence: self.agent_event_store.latest_sequence(),
                    at: Instant::now(),
                },
            );
        }
    }

    /// After a managed Codex turn in the pane completes, submits a steer
    /// that Codex left unused in its composer as the next turn.
    pub(crate) fn codex_turn_completed(&self, pane_id: PaneId) {
        if !self.codex_steers.lock().contains_key(&pane_id) {
            return;
        }
        promise::spawn::spawn_into_main_thread(async move {
            smol::Timer::after(CODEX_STEER_REDRAW).await;
            if let Some(mux) = Mux::try_get() {
                mux.submit_codex_steer_left_in_composer(pane_id);
            }
        })
        .detach();
    }

    /// Presses Enter for the steer noted for the pane when it is still
    /// waiting in Codex's composer: Codex recorded no input since, nobody
    /// has typed into the pane since, the agent waits for the user, and the
    /// composer holds text.
    fn submit_codex_steer_left_in_composer(&self, pane_id: PaneId) {
        let Some(steer) = self.codex_steers.lock().remove(&pane_id) else {
            return;
        };
        if steer.at.elapsed() > CODEX_STEER_LIFETIME
            || self.agent_input_generation(pane_id) != steer.input_generation
        {
            return;
        }
        let Some(metadata) = self.get_agent_metadata_for_pane(pane_id) else {
            return;
        };
        let idle = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| runtime.turn_state == AgentTurnState::WaitingOnUser);
        let recorded_input = self
            .agent_event_store
            .read_page(steer.event_sequence, 1000)
            .map(|page| {
                page.events.iter().any(|event| {
                    event.agent_id == metadata.agent_id
                        && matches!(
                            event.kind,
                            crate::agent_event::AgentEventKind::InputAccepted
                                | crate::agent_event::AgentEventKind::TurnStarted
                        )
                })
            })
            .unwrap_or_else(|err| {
                log::warn!(
                    "leaving a steer in Codex's composer in pane {pane_id}, since whether \
                     Codex took it cannot be read: {err:#}"
                );
                true
            });
        let Some(pane) = self.get_pane(pane_id) else {
            return;
        };
        let dims = pane.get_dimensions();
        let top = dims.physical_top;
        let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
        if !idle || recorded_input || !agent::codex_input_box_holds_text(&lines) {
            return;
        }
        log::info!("submitting a steer that Codex left in its composer in pane {pane_id}");
        let written = pane.writer().write_all(b"\r");
        if let Err(err) = written {
            log::warn!("submitting the steer left in pane {pane_id}: {err:#}");
        }
    }

    /// Thaws the agent in the pane if it is frozen, and returns whether it
    /// was. A thawed agent is not frozen again for `AGENT_FREEZE_AFTER`.
    pub fn thaw_agent_pane(&self, pane_id: PaneId) -> bool {
        let Some(pid) = self.frozen_agents.lock().remove(&pane_id) else {
            return false;
        };
        self.agent_thawed_at.lock().insert(pane_id, Instant::now());
        match agent_freeze::thaw(pid) {
            Ok(()) => log::debug!("thawed agent process {pid} in pane {pane_id}"),
            Err(err) => log::warn!("thawing agent process {pid} in pane {pane_id}: {err:#}"),
        }
        true
    }

    /// Freezes the idle Claude agents that are safe to freeze and had no
    /// input for `AGENT_FREEZE_AFTER`, when `agent_idle_freeze` is on.
    pub fn freeze_idle_agents(&self) {
        if !config::configuration().agent_idle_freeze || !agent_freeze::supported() {
            return;
        }
        let started = *self.agent_freeze_started.lock().get_or_insert_with(|| {
            if let Err(err) = agent_freeze::thaw_leftovers() {
                log::warn!("thawing agents frozen by an earlier mux: {err:#}");
            }
            Instant::now()
        });
        let claude_panes: Vec<PaneId> = self
            .agent_runtime_by_pane
            .read()
            .iter()
            .filter(|(_, runtime)| may_freeze_after_turn(runtime))
            .map(|(pane_id, _)| *pane_id)
            .collect();
        for pane_id in claude_panes {
            if self.frozen_agents.lock().contains_key(&pane_id) {
                continue;
            }
            let last_input = self
                .agent_input_by_pane
                .read()
                .get(&pane_id)
                .and_then(|input| input.at)
                .unwrap_or(started);
            let thawed = self.agent_thawed_at.lock().get(&pane_id).copied();
            if last_input.max(thawed.unwrap_or(started)).elapsed() < AGENT_FREEZE_AFTER {
                continue;
            }
            // Text in the input box, such as a prompt Claude did not submit,
            // waits for an Enter that a frozen Claude would not take.
            let draft = self.get_pane(pane_id).is_some_and(|pane| {
                let dims = pane.get_dimensions();
                let top = dims.physical_top;
                let (_, lines) = pane.get_lines(top..top + dims.viewport_rows as isize);
                agent::claude_draft(&lines).is_some()
            });
            // A prompt being delivered may not have been drawn yet.
            if draft || agent_input_lease::is_held(pane_id) {
                continue;
            }
            let Some(metadata) = self.get_agent_metadata_for_pane(pane_id) else {
                continue;
            };
            let Some(pid) = metadata.adopted_pid else {
                continue;
            };
            if crate::agent::claude_freeze_blocker(&metadata).is_some() {
                continue;
            }
            match agent_freeze::freeze(pid) {
                Ok(()) => {
                    self.frozen_agents.lock().insert(pane_id, pid);
                    log::debug!("froze idle agent process {pid} in pane {pane_id}");
                }
                Err(err) => log::warn!("freezing agent process {pid} in pane {pane_id}: {err:#}"),
            }
        }
    }

    pub(crate) fn agent_input_generation(&self, pane_id: PaneId) -> u64 {
        self.agent_input_by_pane
            .read()
            .get(&pane_id)
            .map(|input| input.generation)
            .unwrap_or(0)
    }

    /// The kind of the latest input counted for an agent pane.
    pub(crate) fn agent_last_input_kind(&self, pane_id: PaneId) -> &'static str {
        self.agent_input_by_pane
            .read()
            .get(&pane_id)
            .map(|input| input.last_kind)
            .unwrap_or("unknown")
    }

    fn reconcile_agent_requests(&self) -> anyhow::Result<()> {
        let now = Utc::now();
        for mut request in self.agent_request_store.active()? {
            if matches!(request.state, AgentRequestState::Registered) {
                continue;
            }
            let before = request.clone();
            let metadata = self.get_agent_metadata_for_pane(request.target_pane_id);
            let runtime = self
                .agent_runtime_by_pane
                .read()
                .get(&request.target_pane_id)
                .cloned();
            request.reconcile(metadata.as_deref(), runtime.as_ref(), now);
            if request.correlates_from_events() && !request.state.is_terminal() {
                loop {
                    let cursor = request.reconciled_event_sequence;
                    let page = self.agent_event_store.read_page(cursor, 256)?;
                    request.reconcile_event_page(&page, now);
                    if request.state.is_terminal()
                        || request.reconciled_event_sequence <= cursor
                        || request.reconciled_event_sequence >= page.latest_sequence
                    {
                        break;
                    }
                }
            }
            if request != before {
                self.agent_request_store.save(&mut request)?;
            }
        }
        Ok(())
    }

    pub fn list_agent_request_events(
        &self,
        after_sequence: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<AgentRequest>> {
        self.reconcile_agent_requests()?;
        self.agent_request_store.events_after(after_sequence, limit)
    }

    pub fn get_agent_request(&self, request_id: &str) -> anyhow::Result<Option<AgentRequest>> {
        self.reconcile_agent_requests()?;
        self.agent_request_store.get(request_id)
    }

    pub fn cancel_agent_request(&self, request_id: &str) -> anyhow::Result<AgentRequest> {
        self.reconcile_agent_requests()?;
        let mut request = self
            .agent_request_store
            .get(request_id)?
            .ok_or_else(|| anyhow!("no agent request with id {request_id}"))?;
        if !request.state.is_terminal() {
            request.finish(
                AgentRequestState::Cancelled,
                Utc::now(),
                "request was cancelled",
            );
            self.agent_request_store.save(&mut request)?;
        }
        Ok(request)
    }

    pub fn record_agent_output(&self, pane_id: PaneId) {
        if let (Some(metadata), Some(pane)) = (
            self.get_agent_metadata_for_pane(pane_id),
            self.get_pane(pane_id),
        ) {
            let process = pane.get_foreground_process_info(CachePolicy::AllowStale);
            if !agent_metadata_matches_process_info(metadata.as_ref(), process.as_ref()) {
                self.clear_agent_metadata(pane_id);
            } else if metadata.codex_app_server.is_some() && metadata.adopted_pid.is_none() {
                if let Some(remote_tui) = process.as_ref().and_then(remote_codex_tui) {
                    self.confirm_agent_frontend(
                        pane_id,
                        remote_tui.pid,
                        remote_tui.start_time,
                        None,
                    );
                }
            } else if metadata.adopted_pid.is_none() {
                let harness = infer_harness(&metadata.launch_cmd, None);
                if let Some(selected) = process
                    .as_ref()
                    .and_then(|process| crate::agent::registered_harness_process(&harness, process))
                {
                    let supervisor = process
                        .as_ref()
                        .filter(|root| root.pid != selected.pid)
                        .map(|root| root.executable.to_string_lossy().into_owned());
                    self.confirm_agent_frontend(
                        pane_id,
                        selected.pid,
                        selected.start_time,
                        supervisor,
                    );
                }
            }
        }

        if self.get_agent_metadata_for_pane(pane_id).is_none() {
            if self
                .mirrored_agent_harness_by_pane
                .read()
                .contains_key(&pane_id)
            {
                return;
            }
            let before_detected = self.detected_agent_panes.read().contains(&pane_id);
            let detected = self.detect_agent_state_for_pane(pane_id);
            if let Some(state) = detected {
                if !before_detected {
                    self.notify_tab_title_changed(state.tab_id);
                } else {
                    self.record_detected_agent_output(pane_id);
                }
            }
            return;
        }
        self.refresh_agent_runtime_for_pane_with_update(
            pane_id,
            true,
            AgentRefreshPolicy::Throttled,
            |runtime| {
                let now = chrono::Utc::now();
                runtime.last_output_at = Some(now);
                runtime.observed_at = now;
            },
        );
    }

    fn confirm_agent_frontend(
        &self,
        pane_id: PaneId,
        pid: u32,
        start_time: u64,
        supervisor: Option<String>,
    ) {
        let metadata = {
            let mut metadata_by_pane = self.agent_metadata_by_pane.write();
            let Some(current) = metadata_by_pane.get(&pane_id) else {
                return;
            };
            if current.adopted_pid.is_some() {
                return;
            }
            let mut metadata = (**current).clone();
            metadata.adopted_pid = Some(pid);
            metadata.adopted_start_time = Some(start_time);
            metadata.launch_supervisor = supervisor;
            let metadata = Arc::new(metadata);
            metadata_by_pane.insert(pane_id, Arc::clone(&metadata));
            metadata
        };
        self.notify(MuxNotification::AgentMetadataChanged {
            pane_id,
            metadata: Some((*metadata).clone()),
        });
        crate::session_persistence::request_session_save();
    }

    pub fn record_agent_terminal_progress(
        &self,
        pane_id: PaneId,
        progress: wakterm_term::Progress,
    ) {
        self.refresh_agent_runtime_for_pane_with_update(
            pane_id,
            true,
            AgentRefreshPolicy::Throttled,
            |runtime| {
                let now = chrono::Utc::now();
                runtime.terminal_progress = progress;
                runtime.last_progress_at = Some(now);
                runtime.observed_at = now;
            },
        );
    }

    fn record_agent_pane_exit(&self, pane_id: PaneId) {
        let Some(metadata) = self.get_agent_metadata_for_pane(pane_id) else {
            return;
        };
        let tab_id = self.resolve_pane_id(pane_id).map(|(_, _, tab_id)| tab_id);
        let observed_at = Utc::now();
        let mut runtimes = self.agent_runtime_by_pane.write();
        let mut runtime = runtimes
            .remove(&pane_id)
            .unwrap_or_else(|| AgentRuntimeSnapshot::new(metadata.as_ref()));
        let before_title = Self::title_fingerprint(&runtime);
        runtime.alive = false;
        runtime.observed_at = observed_at;
        runtime.foreground_process_name = None;
        finalize_runtime_snapshot(&mut runtime);
        runtime.status = derive_runtime_status(&runtime);
        let after_title = Self::title_fingerprint(&runtime);
        runtimes.insert(pane_id, runtime);
        drop(runtimes);
        let _ = self
            .agent_observer_tx
            .send(AgentObserverCommand::Unavailable {
                metadata: (*metadata).clone(),
                observed_at,
                reason: "pane_exited".to_string(),
            });
        if before_title != after_title {
            if let Some(tab_id) = tab_id {
                self.notify_tab_title_changed(tab_id);
            }
        }
    }

    fn refresh_agent_runtime_for_pane_with_update<F>(
        &self,
        pane_id: PaneId,
        notify_title: bool,
        refresh_policy: AgentRefreshPolicy,
        update: F,
    ) where
        F: FnOnce(&mut AgentRuntimeSnapshot),
    {
        self.refresh_agent_runtime_for_pane_with_update_inner(
            pane_id,
            notify_title,
            refresh_policy,
            true,
            update,
        );
    }

    fn refresh_agent_runtime_for_pane_with_update_inner<F>(
        &self,
        pane_id: PaneId,
        notify_title: bool,
        refresh_policy: AgentRefreshPolicy,
        schedule_trailing_refresh: bool,
        update: F,
    ) where
        F: FnOnce(&mut AgentRuntimeSnapshot),
    {
        let Some(metadata) = self.get_agent_metadata_for_pane(pane_id) else {
            return;
        };
        let Some(pane) = self.get_pane(pane_id) else {
            return;
        };
        let Some((_, _, tab_id)) = self.resolve_pane_id(pane_id) else {
            return;
        };
        let process = pane.get_foreground_process_info(CachePolicy::AllowStale);
        if !agent_metadata_matches_process_info(&metadata, process.as_ref()) {
            self.clear_agent_metadata(pane_id);
            return;
        }
        let mut runtime = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .unwrap_or_else(|| AgentRuntimeSnapshot::new(metadata.as_ref()));
        let before_title = notify_title.then(|| Self::title_fingerprint(&runtime));
        update(&mut runtime);
        runtime.alive = !pane.is_dead();
        runtime.foreground_process_name = crate::agent::observed_foreground_process_name(
            &metadata,
            process.as_ref(),
            pane.get_foreground_process_name(CachePolicy::AllowStale),
        );
        runtime.tty_name = pane.tty_name();
        runtime.terminal_progress = pane.get_progress();
        runtime.harness = infer_harness(
            &metadata.launch_cmd,
            runtime.foreground_process_name.as_deref(),
        );
        self.schedule_agent_observer_refresh(
            pane_id,
            metadata.as_ref(),
            &runtime,
            refresh_policy,
            schedule_trailing_refresh,
        );
        finalize_runtime_snapshot(&mut runtime);
        runtime.status = derive_runtime_status(&runtime);
        let after_title = notify_title.then(|| Self::title_fingerprint(&runtime));
        self.agent_runtime_by_pane.write().insert(pane_id, runtime);

        if notify_title && before_title != after_title {
            self.notify_tab_title_changed(tab_id);
        }
    }

    /// The pane of a live registered agent whose turn state is not known yet,
    /// such as one that went quiet before any observation of it completed.
    pub fn agent_with_unknown_turn_state(&self, agent_id: &str) -> Option<PaneId> {
        let pane_id = self
            .agent_metadata_by_pane
            .read()
            .iter()
            .find(|(_, metadata)| metadata.agent_id == agent_id)
            .map(|(pane_id, _)| *pane_id)?;
        self.agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| {
                runtime.alive && matches!(runtime.turn_state, crate::agent::AgentTurnState::Unknown)
            })
            .then_some(pane_id)
    }

    /// Requests an observation of the agent in the pane now. It completes in
    /// the background.
    pub fn observe_agent_now(&self, pane_id: PaneId) {
        self.refresh_agent_runtime_for_pane_with_update(
            pane_id,
            false,
            AgentRefreshPolicy::Immediate,
            |_| {},
        );
    }

    pub fn refresh_agent_runtime_for_tab(&self, tab_id: TabId) {
        let Some(tab) = self.get_tab(tab_id) else {
            return;
        };
        let pane_ids = tab
            .iter_panes_ignoring_zoom()
            .into_iter()
            .map(|p| p.pane.pane_id())
            .collect::<Vec<_>>();
        for pane_id in pane_ids {
            if self.get_agent_metadata_for_pane(pane_id).is_some() {
                self.refresh_agent_runtime_for_pane_with_update(
                    pane_id,
                    false,
                    AgentRefreshPolicy::Throttled,
                    |_| {},
                );
            } else {
                let _ = self.detect_agent_state_for_pane(pane_id);
                self.maybe_auto_adopt_detected_agent(pane_id);
            }
        }
    }

    #[track_caller]
    fn notify_tab_title_changed(&self, tab_id: TabId) {
        self.notify(MuxNotification::TabTitleChanged {
            tab_id,
            title: self.raw_tab_title(tab_id),
        });
    }

    pub fn agent_attention_seen_at(&self, pane_id: PaneId) -> Option<DateTime<Utc>> {
        self.agent_attention_seen_at.read().get(&pane_id).copied()
    }

    pub fn restore_agent_attention_seen_at(&self, pane_id: PaneId, seen_at: DateTime<Utc>) {
        self.agent_attention_seen_at
            .write()
            .insert(pane_id, seen_at);
    }

    pub fn acknowledge_agent_attention(&self, pane_id: PaneId) {
        let Some((_domain_id, _window_id, tab_id)) = self.resolve_pane_id(pane_id) else {
            return;
        };
        let completed_at = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.last_turn_completed_at);
        let completed_at = completed_at.or_else(|| {
            self.detect_agent_state_for_pane(pane_id)
                .and_then(|state| state.runtime.last_turn_completed_at)
        });
        let Some(completed_at) = completed_at else {
            return;
        };

        let mut seen = self.agent_attention_seen_at.write();
        if seen
            .get(&pane_id)
            .is_some_and(|seen_at| *seen_at >= completed_at)
        {
            return;
        }
        seen.insert(pane_id, completed_at);
        drop(seen);
        crate::session_persistence::request_session_save();
        self.notify_tab_title_changed(tab_id);
    }

    fn agent_turn_needs_attention(&self, pane_id: PaneId, runtime: &AgentRuntimeSnapshot) -> bool {
        if !matches!(
            runtime.turn_state,
            crate::agent::AgentTurnState::WaitingOnUser
        ) {
            return false;
        }

        let Some(completed_at) = runtime.last_turn_completed_at else {
            return false;
        };

        self.agent_attention_seen_at(pane_id)
            .map(|seen_at| seen_at < completed_at)
            .unwrap_or(true)
    }

    fn agent_waiting_on_user(runtime: &AgentRuntimeSnapshot) -> bool {
        matches!(
            runtime.turn_state,
            crate::agent::AgentTurnState::WaitingOnUser
        )
    }

    fn agent_tab_badge_mode() -> AgentTabBadgeMode {
        match configuration().agent_tab_badge_mode.as_str() {
            "off" => AgentTabBadgeMode::Off,
            "turn" => AgentTabBadgeMode::Turn,
            "attention" => AgentTabBadgeMode::Attention,
            "identity" => AgentTabBadgeMode::Identity,
            _ => AgentTabBadgeMode::Identity,
        }
    }

    fn agent_tab_badge_text() -> Option<String> {
        let badge = configuration().agent_tab_badge.clone();
        if badge.is_empty() {
            None
        } else {
            Some(badge)
        }
    }

    pub fn sanitize_tab_title_text(title: &str) -> String {
        let mut stripped = title;
        loop {
            let mut changed = false;
            for badge in IntoIterator::into_iter([
                Some(configuration().agent_tab_badge.clone()),
                Some("🤖 ".to_string()),
            ])
            .flatten()
            .filter(|badge| !badge.is_empty())
            {
                if let Some(rest) = stripped.strip_prefix(badge.as_str()) {
                    stripped = rest;
                    changed = true;
                    break;
                }
            }
            if !changed {
                break;
            }
        }
        stripped.to_string()
    }

    pub fn raw_tab_title(&self, tab_id: TabId) -> String {
        self.get_tab(tab_id)
            .and_then(|tab| tab.get_explicit_title())
            .map(|title| Self::sanitize_tab_title_text(&title))
            .unwrap_or_default()
    }

    fn cwd_leaf_for_tab_title(cwd: &str) -> Option<String> {
        let path = if cwd.starts_with("file://") {
            Url::parse(cwd)
                .ok()
                .and_then(|url| url.to_file_path().ok())
                .unwrap_or_else(|| PathBuf::from(cwd))
        } else {
            PathBuf::from(cwd)
        };
        path.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .filter(|name| !name.is_empty())
    }

    pub fn agent_folder_title_for_pane(&self, pane_id: PaneId) -> Option<String> {
        let cwd = if let Some(metadata) = self.get_agent_metadata_for_pane(pane_id) {
            metadata.declared_cwd.clone()
        } else if let Some(cwd) = self.mirrored_agent_cwd_by_pane.read().get(&pane_id) {
            cwd.clone()
        } else if let Some(snapshot) = self.mirrored_agent_snapshot_by_pane.read().get(&pane_id) {
            snapshot.metadata.declared_cwd.clone()
        } else if let Some(candidate) = self.agent_adoption_candidates.read().get(&pane_id) {
            candidate.declared_cwd.clone()
        } else {
            return None;
        };
        Self::cwd_leaf_for_tab_title(&cwd)
    }

    fn aggregate_agent_folder_title_for_tab(&self, tab: &Tab) -> Option<String> {
        let mut seen = HashSet::new();
        let mut titles = Vec::new();
        for positioned in tab.iter_panes_ignoring_zoom() {
            let Some(title) = self.agent_folder_title_for_pane(positioned.pane.pane_id()) else {
                continue;
            };
            if seen.insert(title.clone()) {
                titles.push(title);
            }
        }

        match titles.len() {
            0 => None,
            1 => titles.pop(),
            2 => Some(titles.join("+")),
            count => Some(format!("{}+{}", titles[0], count - 1)),
        }
    }

    pub fn effective_tab_titles_for_window(&self, window_id: WindowId) -> HashMap<TabId, String> {
        let Some(window) = self.get_window(window_id) else {
            return HashMap::new();
        };
        let mut rows = Vec::with_capacity(window.len());
        for tab in window.iter() {
            let explicit = self.raw_tab_title(tab.tab_id());
            let pane = self.get_active_pane_for_tab_for_current_identity(window_id, tab.tab_id());
            let automatic = self
                .aggregate_agent_folder_title_for_tab(tab)
                .or_else(|| {
                    pane.as_ref().and_then(|pane| {
                        let title = pane.get_title();
                        (!title.is_empty()).then_some(title)
                    })
                })
                .or_else(|| {
                    pane.as_ref().and_then(|pane| {
                        pane.get_current_working_dir(CachePolicy::AllowStale)
                            .and_then(|cwd| Self::cwd_leaf_for_tab_title(cwd.as_str()))
                    })
                });
            rows.push((tab.tab_id(), explicit, automatic.unwrap_or_default()));
        }
        drop(window);

        let mut used = rows
            .iter()
            .filter_map(|(_, explicit, _)| (!explicit.is_empty()).then_some(explicit.clone()))
            .collect::<HashSet<_>>();
        let mut result = HashMap::with_capacity(rows.len());
        for (tab_id, explicit, automatic) in rows {
            let title = if !explicit.is_empty() {
                explicit
            } else if automatic.is_empty() || !used.contains(&automatic) {
                used.insert(automatic.clone());
                automatic
            } else {
                let mut ordinal = 2usize;
                loop {
                    let candidate = format!("{automatic}{ordinal}");
                    if used.insert(candidate.clone()) {
                        break candidate;
                    }
                    ordinal += 1;
                }
            };
            result.insert(tab_id, title);
        }
        result
    }

    pub fn display_tab_titles_for_window(&self, window_id: WindowId) -> HashMap<TabId, String> {
        let view_id = self.active_view_id();
        let mut titles = self.effective_tab_titles_for_window(window_id);
        for (tab_id, title) in &mut titles {
            if self.should_badge_tab_for_agents(*tab_id, view_id.as_deref())
                && !self.tab_has_known_harness(*tab_id)
            {
                if let Some(badge) = Self::agent_tab_badge_text() {
                    title.insert_str(0, &badge);
                }
            }
        }
        titles
    }

    fn compute_tab_process_rss(&self, tab_id: TabId) -> Option<u64> {
        fn collect(
            process: &procinfo::LocalProcessInfo,
            seen: &mut HashSet<u32>,
            total: &mut u64,
            measured: &mut bool,
        ) {
            if seen.insert(process.pid) {
                if let Some(bytes) = procinfo::LocalProcessInfo::resident_set_bytes(process.pid) {
                    *total = total.saturating_add(bytes);
                    *measured = true;
                }
            }
            for child in process.children.values() {
                collect(child, seen, total, measured);
            }
        }

        let tab = self.get_tab(tab_id)?;
        let mut seen = HashSet::new();
        let mut total = 0u64;
        let mut measured = false;
        for pane in tab.iter_panes_ignoring_zoom() {
            if let Some(process) = pane
                .pane
                .get_foreground_process_info(CachePolicy::AllowStale)
            {
                collect(&process, &mut seen, &mut total, &mut measured);
            }
        }
        measured
            .then_some(total)
            .or_else(|| self.mirrored_tab_rss_bytes.read().get(&tab_id).copied())
    }

    pub fn tab_resource_status(&self) -> TabResourceStatusSnapshot {
        let mut cache = self.tab_resource_status_cache.lock();
        if cache
            .sampled_at
            .is_some_and(|sampled_at| sampled_at.elapsed() <= TAB_RESOURCE_STATUS_TTL)
        {
            return cache.snapshot.clone();
        }

        let mut tab_rss_bytes = HashMap::new();
        for tab_id in self.tabs.read().keys().copied().collect::<Vec<_>>() {
            if let Some(rss_bytes) = self.compute_tab_process_rss(tab_id) {
                tab_rss_bytes.insert(tab_id, rss_bytes);
            }
        }
        let snapshot = TabResourceStatusSnapshot {
            sampled_at_ms: Utc::now().timestamp_millis().max(0) as u64,
            tab_rss_bytes,
        };
        cache.sampled_at = Some(Instant::now());
        cache.snapshot = snapshot.clone();
        snapshot
    }

    pub fn approximate_tab_process_rss(&self, tab_id: TabId) -> Option<u64> {
        self.tab_resource_status()
            .tab_rss_bytes
            .get(&tab_id)
            .copied()
    }

    pub fn codex_process_memory(
        self: &Arc<Self>,
    ) -> Option<codex_process_memory::CodexProcessMemory> {
        self.codex_process_memory_cache.get(Arc::downgrade(self))
    }

    pub fn set_mirrored_codex_process_memory(
        &self,
        domain_id: DomainId,
        snapshot: Option<codex_process_memory::CodexProcessMemory>,
    ) {
        let mut snapshots = self.mirrored_codex_process_memory.write();
        if let Some(snapshot) = snapshot {
            snapshots.insert(domain_id, snapshot);
        } else {
            snapshots.remove(&domain_id);
        }
    }

    pub fn mirrored_codex_process_memory(
        &self,
        domain_id: DomainId,
    ) -> Option<codex_process_memory::CodexProcessMemory> {
        self.mirrored_codex_process_memory
            .read()
            .get(&domain_id)
            .cloned()
    }

    fn invalidate_tab_resource_status(&self) {
        self.tab_resource_status_cache.lock().sampled_at = None;
    }

    fn cached_tab_badge_state_for_agents(
        &self,
        tab_id: TabId,
        _view_id: Option<&ClientViewId>,
    ) -> AgentTabBadgeState {
        let Some(tab) = self.get_tab(tab_id) else {
            return AgentTabBadgeState::default();
        };
        // Lock agent metadata before runtimes, the order installing an agent
        // takes them in, so that a badge read cannot deadlock against it.
        let metadata_by_pane = self.agent_metadata_by_pane.read();
        let runtime_by_pane = self.agent_runtime_by_pane.read();
        let detected_agent_panes = self.detected_agent_panes.read();
        let mut badge = AgentTabBadgeState::default();
        for positioned in tab.iter_panes_ignoring_zoom() {
            let pane_id = positioned.pane.pane_id();
            let runtime = if metadata_by_pane.contains_key(&pane_id)
                || detected_agent_panes.contains(&pane_id)
            {
                runtime_by_pane.get(&pane_id)
            } else {
                None
            };
            if let Some(runtime) = runtime {
                if Self::agent_waiting_on_user(runtime) {
                    badge.waiting_on_user = true;
                }
                let needs_attention = self.agent_turn_needs_attention(pane_id, runtime);
                if needs_attention {
                    badge.needs_attention = true;
                }
                if badge.waiting_on_user && badge.needs_attention {
                    break;
                }
            }
        }
        if let Some(mirrored) = self.mirrored_agent_badge_by_tab.read().get(&tab_id) {
            badge.waiting_on_user |= mirrored.waiting_on_user;
            badge.needs_attention |= mirrored.needs_attention;
        }
        badge
    }

    pub fn tab_badge_state_for_view(
        &self,
        view_id: &ClientViewId,
        tab_id: TabId,
    ) -> AgentTabBadgeState {
        self.cached_tab_badge_state_for_agents(tab_id, Some(view_id))
    }

    /// Whether the tab's agents are all working: at least one agent in the
    /// tab is waiting on its own turn, and none waits for the user. Tabs
    /// without agents, and agents in an unknown state, are not working.
    pub fn tab_agents_working(&self, tab_id: TabId) -> bool {
        use crate::agent::AgentTurnState;
        let Some(tab) = self.get_tab(tab_id) else {
            return false;
        };
        // Metadata before runtimes, as in cached_tab_badge_state_for_agents.
        let metadata_by_pane = self.agent_metadata_by_pane.read();
        let runtimes = self.agent_runtime_by_pane.read();
        let mirrored = self.mirrored_agent_snapshot_by_pane.read();
        let mut working = false;
        for positioned in tab.iter_panes_ignoring_zoom() {
            let pane_id = positioned.pane.pane_id();
            let turn_state = if metadata_by_pane.contains_key(&pane_id) {
                runtimes.get(&pane_id).map(|runtime| &runtime.turn_state)
            } else {
                mirrored
                    .get(&pane_id)
                    .map(|agent| &agent.runtime.turn_state)
            };
            match turn_state {
                Some(AgentTurnState::WaitingOnUser) => return false,
                Some(AgentTurnState::WaitingOnAgent) => working = true,
                _ => {}
            }
        }
        working
    }

    pub fn tab_badge_state_for_current_identity(&self, tab_id: TabId) -> AgentTabBadgeState {
        match self.active_view_id() {
            Some(view_id) => self.tab_badge_state_for_view(view_id.as_ref(), tab_id),
            None => self.cached_tab_badge_state_for_agents(tab_id, None),
        }
    }

    pub fn activate_next_agent_needing_attention(
        &self,
        window_id: WindowId,
    ) -> anyhow::Result<Option<(TabId, PaneId)>> {
        self.activate_agent_needing_attention(window_id, AttentionQueueEnd::Newest)
    }

    /// Activates the agent in a visible tab of the window whose unseen
    /// completed turn is at `end` of the queue of such turns, ordered by
    /// completion time. Agents without a completion time come last from
    /// either end.
    pub fn activate_agent_needing_attention(
        &self,
        window_id: WindowId,
        end: AttentionQueueEnd,
    ) -> anyhow::Result<Option<(TabId, PaneId)>> {
        let Some(window) = self.get_window(window_id) else {
            return Ok(None);
        };
        let parked_tab_ids = window
            .iter()
            .map(|tab| tab.tab_id())
            .filter(|tab_id| window.is_tab_parked(*tab_id))
            .collect::<HashSet<_>>();
        drop(window);

        let mut agents = self.list_agents_cached();
        agents.extend(self.mirrored_agent_snapshots_for_window(window_id));
        let mut targets = agents
            .into_iter()
            .filter(|agent| {
                agent.window_id == window_id
                    && agent.needs_attention
                    && !parked_tab_ids.contains(&agent.tab_id)
            })
            .map(|agent| {
                (
                    agent.runtime.last_turn_completed_at,
                    agent.tab_id,
                    agent.pane_id,
                )
            })
            .collect::<Vec<_>>();
        targets.sort_by(|left, right| match (left.0, right.0) {
            (Some(left), Some(right)) => match end {
                AttentionQueueEnd::Newest => right.cmp(&left),
                AttentionQueueEnd::Oldest => left.cmp(&right),
            },
            (left, right) => right.is_some().cmp(&left.is_some()),
        });
        let Some((_completed_at, tab_id, pane_id)) = targets.first().copied() else {
            return Ok(None);
        };
        self.set_focused_pane_for_current_identity_lightweight(pane_id)?;
        Ok(Some((tab_id, pane_id)))
    }

    fn should_badge_tab_for_agents(&self, tab_id: TabId, view_id: Option<&ClientViewId>) -> bool {
        let badge_mode = Self::agent_tab_badge_mode();
        match badge_mode {
            AgentTabBadgeMode::Off => false,
            AgentTabBadgeMode::Identity => self.tab_has_any_agent(tab_id),
            AgentTabBadgeMode::Turn => {
                self.cached_tab_badge_state_for_agents(tab_id, view_id)
                    .waiting_on_user
            }
            AgentTabBadgeMode::Attention => {
                self.cached_tab_badge_state_for_agents(tab_id, view_id)
                    .needs_attention
            }
        }
    }

    fn tab_has_any_agent(&self, tab_id: TabId) -> bool {
        let Some(tab) = self.get_tab(tab_id) else {
            return false;
        };
        for pos in tab.iter_panes_ignoring_zoom() {
            let pane_id = pos.pane.pane_id();
            if self.get_agent_metadata_for_pane(pane_id).is_some()
                || self.detected_agent_panes.read().contains(&pane_id)
                || self
                    .mirrored_agent_harness_by_pane
                    .read()
                    .contains_key(&pane_id)
                || self
                    .mirrored_agent_snapshot_by_pane
                    .read()
                    .contains_key(&pane_id)
            {
                return true;
            }
        }
        false
    }

    fn tab_has_known_harness(&self, tab_id: TabId) -> bool {
        let Some(tab) = self.get_tab(tab_id) else {
            return false;
        };
        for pos in tab.iter_panes_ignoring_zoom() {
            if let Some(harness) = self.cached_agent_harness_for_pane(pos.pane.pane_id()) {
                if !matches!(harness, crate::agent::AgentHarness::Unknown) {
                    return true;
                }
            }
        }
        false
    }

    /// Returns the list of agent harness icons that should be visible for a tab,
    /// filtered by the current `agent_tab_badge_mode`. Deduplicates by harness type.
    pub fn visible_harness_icons_for_tab(
        &self,
        tab_id: TabId,
        view_id: Option<&ClientViewId>,
    ) -> Vec<crate::agent::AgentHarness> {
        use crate::agent::AgentHarness;

        let badge_mode = Self::agent_tab_badge_mode();
        if matches!(badge_mode, AgentTabBadgeMode::Off) {
            return vec![];
        }

        let Some(tab) = self.get_tab(tab_id) else {
            return vec![];
        };

        let runtime_by_pane = self.agent_runtime_by_pane.read();
        let mirrored_badge = self
            .mirrored_agent_badge_by_tab
            .read()
            .get(&tab_id)
            .cloned()
            .unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        let mut icons = Vec::new();

        for pos in tab.iter_panes_ignoring_zoom() {
            let pane_id = pos.pane.pane_id();

            // cached_agent_harness_for_pane checks mirrored (remote), runtime,
            // and metadata sources — a known harness means it's an agent pane.
            let Some(harness) = self.cached_agent_harness_for_pane(pane_id) else {
                continue;
            };
            if matches!(harness, AgentHarness::Unknown) {
                continue;
            }

            let visible = match badge_mode {
                AgentTabBadgeMode::Identity => true,
                AgentTabBadgeMode::Turn => runtime_by_pane
                    .get(&pane_id)
                    .map_or(mirrored_badge.waiting_on_user, |rt| {
                        Self::agent_waiting_on_user(rt)
                    }),
                AgentTabBadgeMode::Attention => runtime_by_pane
                    .get(&pane_id)
                    .map_or(mirrored_badge.needs_attention, |rt| {
                        self.agent_turn_needs_attention(pane_id, rt)
                    }),
                AgentTabBadgeMode::Off => false,
            };

            if visible {
                let key = std::mem::discriminant(&harness);
                if seen.insert(key) {
                    icons.push(harness);
                }
            }
        }

        log::trace!(
            "visible_harness_icons_for_tab tab_id={} view_id={:?} badge_mode={:?} icons={:?}",
            tab_id,
            view_id.map(|v| &v.0),
            badge_mode,
            icons
        );

        icons
    }

    pub fn effective_tab_title_for_view(&self, view_id: &ClientViewId, tab_id: TabId) -> String {
        let base_title = self.raw_tab_title(tab_id);
        // Only prepend text badge for agents with Unknown harness (no icon available).
        // When a known harness icon is present, the icon IS the badge.
        if self.should_badge_tab_for_agents(tab_id, Some(view_id))
            && !self.tab_has_known_harness(tab_id)
        {
            if let Some(badge) = Self::agent_tab_badge_text() {
                return format!("{badge}{base_title}");
            }
        }
        base_title
    }

    pub fn effective_tab_title(&self, tab_id: TabId) -> String {
        match self.active_view_id() {
            Some(view_id) => self.effective_tab_title_for_view(view_id.as_ref(), tab_id),
            None => {
                let base_title = self.raw_tab_title(tab_id);
                if self.should_badge_tab_for_agents(tab_id, None)
                    && !self.tab_has_known_harness(tab_id)
                {
                    if let Some(badge) = Self::agent_tab_badge_text() {
                        return format!("{badge}{base_title}");
                    }
                }
                base_title
            }
        }
    }

    fn runtime_snapshot_for_agent(
        &self,
        pane_id: PaneId,
        metadata: &AgentMetadata,
        pane: &Arc<dyn Pane>,
    ) -> AgentRuntimeSnapshot {
        self.refresh_agent_runtime_for_pane_with_update(
            pane_id,
            false,
            AgentRefreshPolicy::Throttled,
            |_| {},
        );
        self.agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .unwrap_or_else(|| {
                let mut runtime = AgentRuntimeSnapshot::new(metadata);
                runtime.alive = !pane.is_dead();
                runtime.foreground_process_name =
                    pane.get_foreground_process_name(CachePolicy::AllowStale);
                runtime.tty_name = pane.tty_name();
                runtime.terminal_progress = pane.get_progress();
                runtime.harness = infer_harness(
                    &metadata.launch_cmd,
                    runtime.foreground_process_name.as_deref(),
                );
                finalize_runtime_snapshot(&mut runtime);
                runtime
            })
    }

    fn cached_runtime_snapshot_for_agent(
        &self,
        pane_id: PaneId,
        metadata: &AgentMetadata,
        pane: &Arc<dyn Pane>,
    ) -> AgentRuntimeSnapshot {
        let mut runtime = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .unwrap_or_else(|| AgentRuntimeSnapshot::new(metadata));
        runtime.alive = !pane.is_dead();
        runtime.tty_name = runtime.tty_name.or_else(|| pane.tty_name());
        runtime.terminal_progress = pane.get_progress();
        finalize_runtime_snapshot(&mut runtime);
        runtime.status = derive_runtime_status(&runtime);
        runtime
    }

    fn snapshot_with_runtime(
        &self,
        pane_id: PaneId,
        metadata: AgentMetadata,
        runtime: AgentRuntimeSnapshot,
        origin: AgentOrigin,
        detection_source: Option<String>,
    ) -> Option<AgentSnapshot> {
        let pane = self.get_pane(pane_id)?;
        let (_domain_id, window_id, tab_id) = self.resolve_pane_id(pane_id)?;
        let window = self.get_window(window_id)?;
        let needs_attention = self.agent_turn_needs_attention(pane_id, &runtime);
        Some(AgentSnapshot {
            metadata,
            runtime,
            pane_id,
            tab_id,
            window_id,
            workspace: window.get_workspace().to_string(),
            domain_id: pane.domain_id(),
            origin,
            detection_source,
            needs_attention,
        })
    }

    fn build_agent_snapshot(
        &self,
        pane_id: PaneId,
        metadata: Arc<AgentMetadata>,
    ) -> Option<AgentSnapshot> {
        let pane = self.get_pane(pane_id)?;
        let runtime = self.runtime_snapshot_for_agent(pane_id, metadata.as_ref(), &pane);
        let foreground_process_info = pane.get_foreground_process_info(CachePolicy::AllowStale);
        if !agent_metadata_matches_process_info(metadata.as_ref(), foreground_process_info.as_ref())
            && runtime.session_path.is_none()
        {
            self.clear_agent_metadata(pane_id);
            return None;
        }
        let origin = AgentOrigin::for_registered_transport(&runtime.transport);
        self.snapshot_with_runtime(pane_id, (*metadata).clone(), runtime, origin, None)
    }

    fn build_cached_agent_snapshot(
        &self,
        pane_id: PaneId,
        metadata: Arc<AgentMetadata>,
    ) -> Option<AgentSnapshot> {
        let pane = self.get_pane(pane_id)?;
        let runtime = self.cached_runtime_snapshot_for_agent(pane_id, metadata.as_ref(), &pane);
        let origin = AgentOrigin::for_registered_transport(&runtime.transport);
        self.snapshot_with_runtime(pane_id, (*metadata).clone(), runtime, origin, None)
    }

    fn build_cached_detected_agent_snapshot(
        &self,
        pane_id: PaneId,
        taken_names: &mut HashSet<String>,
    ) -> Option<AgentSnapshot> {
        if self.get_agent_metadata_for_pane(pane_id).is_some() {
            return None;
        }

        let runtime = self.agent_runtime_by_pane.read().get(&pane_id).cloned()?;
        if matches!(runtime.harness, crate::agent::AgentHarness::Unknown) {
            return None;
        }

        if let Some(candidate) = self.agent_adoption_candidates.read().get(&pane_id).cloned() {
            let base_name = Self::detected_agent_name_base(
                &candidate.harness,
                &candidate.declared_cwd,
                Some(&candidate.launch_cmd),
            );
            let name = Self::next_available_agent_name(taken_names, &base_name);
            taken_names.insert(name.clone());
            return self.snapshot_with_runtime(
                pane_id,
                AgentMetadata {
                    agent_id: format!("detected-pane-{pane_id}"),
                    name,
                    launch_cmd: candidate.launch_cmd,
                    declared_cwd: candidate.declared_cwd,
                    adopted_pid: candidate.foreground_pid,
                    adopted_start_time: candidate.process_start_time,
                    created_at: candidate.created_at,
                    repo_root: None,
                    worktree: None,
                    branch: None,
                    managed_checkout: false,
                    launch_supervisor: candidate.launch_supervisor,
                    codex_app_server: None,
                },
                runtime,
                AgentOrigin::Detected,
                Some("cached".to_string()),
            );
        }

        let pane = self.get_pane(pane_id)?;

        let declared_cwd = Self::pane_declared_cwd(&pane, None).unwrap_or_default();
        let base_name = Self::detected_agent_name_base(&runtime.harness, &declared_cwd, None);
        let name = Self::next_available_agent_name(taken_names, &base_name);
        taken_names.insert(name.clone());
        let launch_cmd = default_launch_cmd_for_harness(&runtime.harness)?.to_string();
        let created_at = Self::detected_agent_created_at(&runtime);

        self.snapshot_with_runtime(
            pane_id,
            AgentMetadata {
                agent_id: format!("detected-pane-{pane_id}"),
                name,
                launch_cmd,
                declared_cwd,
                adopted_pid: None,
                adopted_start_time: None,
                created_at,
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                launch_supervisor: None,
                codex_app_server: None,
            },
            runtime,
            AgentOrigin::Detected,
            Some("cached".to_string()),
        )
    }

    pub fn list_agents(&self) -> Vec<AgentSnapshot> {
        let metadata_by_pane = self.agent_metadata_by_pane.read().clone();
        let mut agents = metadata_by_pane
            .into_iter()
            .filter_map(|(pane_id, metadata)| self.build_agent_snapshot(pane_id, metadata))
            .collect::<Vec<_>>();
        let mut taken_names = agents
            .iter()
            .map(|agent| agent.metadata.name.clone())
            .collect::<HashSet<_>>();
        let now = Instant::now();
        let full_detected_scan = {
            let mut last_scan = self.last_detected_agent_full_scan.lock();
            let should_scan = last_scan
                .map(|last_scan| now.duration_since(last_scan) >= AGENT_DETECTED_FULL_SCAN_THROTTLE)
                .unwrap_or(true);
            if should_scan {
                *last_scan = Some(now);
            }
            should_scan
        };
        let mut pane_ids = if full_detected_scan {
            self.panes.read().keys().copied().collect::<Vec<_>>()
        } else {
            self.detected_agent_panes
                .read()
                .iter()
                .copied()
                .collect::<Vec<_>>()
        };
        pane_ids.sort_unstable();
        for pane_id in pane_ids {
            if self.get_agent_metadata_for_pane(pane_id).is_some() {
                continue;
            }
            let Some(state) = self.detect_agent_state_for_pane(pane_id) else {
                continue;
            };
            if Self::agent_auto_adopt_on_confirmed_session_match()
                && (state.runtime.session_path.is_some()
                    || self.agent_adoptable_without_session(
                        pane_id,
                        &state.runtime,
                        state.adopted_pid,
                        state.adopted_start_time,
                    ))
            {
                if let Some(metadata) = self.auto_adopt_state(&state) {
                    if let Some(snapshot) = self.build_agent_snapshot(pane_id, metadata) {
                        taken_names.insert(snapshot.metadata.name.clone());
                        agents.push(snapshot);
                    }
                    continue;
                }
            }
            let base_name = Self::detected_agent_name_base(
                &state.runtime.harness,
                &state.declared_cwd,
                Some(&state.launch_cmd),
            );
            let name = Self::next_available_agent_name(&taken_names, &base_name);
            taken_names.insert(name.clone());
            agents.push(self.detected_agent_snapshot_from_state(state, name));
        }
        agents.sort_by(|a, b| {
            a.metadata
                .name
                .cmp(&b.metadata.name)
                .then_with(|| a.pane_id.cmp(&b.pane_id))
        });
        agents
    }

    pub fn list_agents_cached(&self) -> Vec<AgentSnapshot> {
        let metadata_by_pane = self.agent_metadata_by_pane.read().clone();
        let mut agents = metadata_by_pane
            .into_iter()
            .filter_map(|(pane_id, metadata)| self.build_cached_agent_snapshot(pane_id, metadata))
            .collect::<Vec<_>>();
        let mut taken_names = agents
            .iter()
            .map(|agent| agent.metadata.name.clone())
            .collect::<HashSet<_>>();
        let mut pane_ids = self
            .detected_agent_panes
            .read()
            .iter()
            .copied()
            .collect::<Vec<_>>();
        pane_ids.sort_unstable();
        for pane_id in pane_ids {
            if let Some(agent) =
                self.build_cached_detected_agent_snapshot(pane_id, &mut taken_names)
            {
                agents.push(agent);
            }
        }
        agents.sort_by(|a, b| {
            a.metadata
                .name
                .cmp(&b.metadata.name)
                .then_with(|| a.pane_id.cmp(&b.pane_id))
        });
        agents
    }

    pub fn annotate_pane_tree_with_agent_metadata(&self, node: &mut crate::tab::PaneNode) {
        match node {
            crate::tab::PaneNode::Empty => {}
            crate::tab::PaneNode::Leaf(entry) => {
                entry.agent_metadata = self
                    .get_agent_metadata_for_pane(entry.pane_id)
                    .map(|metadata| (*metadata).clone());
            }
            crate::tab::PaneNode::Split { left, right, .. } => {
                self.annotate_pane_tree_with_agent_metadata(left);
                self.annotate_pane_tree_with_agent_metadata(right);
            }
        }
    }

    pub fn get_active_tab_id_for_window_for_client(
        &self,
        view_id: &ClientViewId,
        window_id: WindowId,
    ) -> Option<TabId> {
        self.client_views
            .read()
            .get(view_id)?
            .windows
            .get(&window_id)?
            .active_tab_id
    }

    pub fn get_last_active_tab_id_for_window_for_client(
        &self,
        view_id: &ClientViewId,
        window_id: WindowId,
    ) -> Option<TabId> {
        self.client_views
            .read()
            .get(view_id)?
            .windows
            .get(&window_id)?
            .last_active_tab_id
    }

    pub fn get_active_tab_for_window_for_client(
        &self,
        view_id: &ClientViewId,
        window_id: WindowId,
    ) -> Option<Arc<Tab>> {
        let tab_id = self.get_active_tab_id_for_window_for_client(view_id, window_id)?;
        self.get_tab(tab_id)
    }

    pub fn get_active_tab_for_window_for_current_identity(
        &self,
        window_id: WindowId,
    ) -> Option<Arc<Tab>> {
        let view_id = self.active_view_id()?;
        self.get_active_tab_for_window_for_client(view_id.as_ref(), window_id)
    }

    pub fn get_active_tab_idx_for_window_for_current_identity(
        &self,
        window_id: WindowId,
    ) -> Option<usize> {
        let tab_id = self
            .get_active_tab_for_window_for_current_identity(window_id)?
            .tab_id();
        let window = self.get_window(window_id)?;
        window.visible_idx_by_id(tab_id)
    }

    pub fn get_last_active_tab_idx_for_window_for_current_identity(
        &self,
        window_id: WindowId,
    ) -> Option<usize> {
        let view_id = self.active_view_id()?;
        let tab_id =
            self.get_last_active_tab_id_for_window_for_client(view_id.as_ref(), window_id)?;
        let window = self.get_window(window_id)?;
        window.visible_idx_by_id(tab_id)
    }

    pub fn get_active_pane_id_for_tab_for_client(
        &self,
        view_id: &ClientViewId,
        window_id: WindowId,
        tab_id: TabId,
    ) -> Option<PaneId> {
        self.get_active_pane_for_tab_for_client(view_id, window_id, tab_id)
            .map(|pane| pane.pane_id())
    }

    /// The tab's active pane for the client view, or for no client in
    /// particular. The client's own pane is only a preference: it can have
    /// closed or moved to another tab since. Every reader of a client's
    /// active pane goes through here, so none can be given a pane that is
    /// not live in the tab, and None means the tab has no live pane.
    fn resolve_active_pane(
        &self,
        view_id: Option<&ClientViewId>,
        window_id: WindowId,
        tab_id: TabId,
        ignore_zoom: bool,
    ) -> Option<Arc<dyn Pane>> {
        let preferred = view_id.and_then(|view_id| {
            self.client_views
                .read()
                .get(view_id)?
                .windows
                .get(&window_id)?
                .tabs
                .get(&tab_id)?
                .active_pane_id
        });
        let candidates = self
            .get_tab(tab_id)?
            .active_pane_candidates(preferred, ignore_zoom);
        let panes = self.panes.read();
        candidates
            .into_iter()
            .find(|pane| panes.contains_key(&pane.pane_id()))
    }

    pub fn get_active_pane_for_tab_for_current_identity(
        &self,
        window_id: WindowId,
        tab_id: TabId,
    ) -> Option<Arc<dyn Pane>> {
        let view_id = self.active_view_id();
        self.resolve_active_pane(view_id.as_deref(), window_id, tab_id, false)
    }

    /// The pane the current client is in once nothing in the tab is zoomed.
    pub fn get_unzoomed_active_pane_for_tab_for_current_identity(
        &self,
        window_id: WindowId,
        tab_id: TabId,
    ) -> Option<Arc<dyn Pane>> {
        let view_id = self.active_view_id();
        self.resolve_active_pane(view_id.as_deref(), window_id, tab_id, true)
    }

    pub fn get_active_pane_for_tab_for_client(
        &self,
        view_id: &ClientViewId,
        window_id: WindowId,
        tab_id: TabId,
    ) -> Option<Arc<dyn Pane>> {
        self.resolve_active_pane(Some(view_id), window_id, tab_id, false)
    }

    pub fn get_active_pane_for_window_for_current_identity(
        &self,
        window_id: WindowId,
    ) -> Option<Arc<dyn Pane>> {
        let view_id = self.active_view_id()?;
        let tab_id = self.get_active_tab_id_for_window_for_client(view_id.as_ref(), window_id)?;
        self.get_active_pane_for_tab_for_client(view_id.as_ref(), window_id, tab_id)
    }

    pub fn resolve_focused_pane(
        &self,
        client_id: &ClientId,
    ) -> Option<(DomainId, WindowId, TabId, PaneId)> {
        let pane_id = self.clients.read().get(client_id)?.focused_pane_id?;
        let (domain, window, tab) = self.resolve_pane_id(pane_id)?;
        Some((domain, window, tab, pane_id))
    }

    /// Heavy per-client focus path.
    /// Updates current focus bookkeeping, clears per-view attention,
    /// and synthesizes pane focus callbacks.
    pub fn record_focus_for_client(&self, client_id: &ClientId, pane_id: PaneId) {
        let mut prior = None;
        let mut view_id = None;
        if let Some(info) = self.clients.write().get_mut(client_id) {
            prior = info.focused_pane_id;
            view_id = Some(info.view_id.clone());
            info.update_focused_pane(pane_id);
        }

        if let (Some(view_id), Some((_domain_id, window_id, tab_id))) =
            (view_id, self.resolve_pane_id(pane_id))
        {
            let _ =
                self.set_active_pane_for_client_view(view_id.as_ref(), window_id, tab_id, pane_id);
            self.acknowledge_agent_attention(pane_id);
        }

        if prior == Some(pane_id) {
            return;
        }
        // Synthesize focus events
        if let Some(prior_id) = prior {
            if let Some(pane) = self.get_pane(prior_id) {
                pane.focus_changed(false);
            }
        }
        if let Some(pane) = self.get_pane(pane_id) {
            pane.focus_changed(true);
        }
    }

    /// Updates client focus bookkeeping and per-view active pane state
    /// without synthesizing pane focus callbacks.
    pub fn set_focused_pane_for_client(
        &self,
        client_id: &ClientId,
        pane_id: PaneId,
    ) -> anyhow::Result<()> {
        let (_domain_id, window_id, tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow!("pane {pane_id} not found"))?;
        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("tab {tab_id} not found"))?;

        let view_id = {
            let mut clients = self.clients.write();
            let info = clients
                .get_mut(client_id)
                .ok_or_else(|| anyhow!("client {:?} not found", client_id))?;
            let view_id = info.view_id.clone();
            info.update_focused_pane(pane_id);
            view_id
        };

        let mut client_views = self.client_views.write();
        let view_state = client_views.entry((*view_id).clone()).or_default();
        let window_state = view_state.windows.entry(window_id).or_default();
        window_state.set_active_pane(tab_id, pane_id);
        Self::seed_view_state_for_tab(window_state, &tab);
        drop(client_views);
        self.acknowledge_agent_attention(pane_id);

        Ok(())
    }

    fn set_focused_pane_for_current_identity_lightweight(
        &self,
        pane_id: PaneId,
    ) -> anyhow::Result<()> {
        let Some(client_id) = self.active_identity() else {
            return Ok(());
        };
        self.set_focused_pane_for_client(client_id.as_ref(), pane_id)
    }

    /// Called by PaneFocused event handlers to reconcile a remote
    /// pane focus event and apply its effects locally
    pub fn focus_pane_and_containing_tab(&self, pane_id: PaneId) -> anyhow::Result<()> {
        let pane = self
            .get_pane(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {pane_id} not found"))?;

        let (_domain, window_id, tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow::anyhow!("can't find {pane_id} in the mux"))?;

        log::debug!(
            "focus_pane_and_containing_tab start pane_id={pane_id} window_id={window_id} tab_id={tab_id}"
        );

        self.reconcile_focused_pane_for_current_identity(pane_id)?;

        // Focus/activate the pane locally
        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow::anyhow!("tab {tab_id} not found"))?;

        tab.set_active_pane(&pane, NotifyMux::No);

        log::debug!(
            "focus_pane_and_containing_tab complete pane_id={pane_id} window_id={window_id} tab_id={tab_id}"
        );

        Ok(())
    }

    pub fn reconcile_focused_pane_for_current_identity(
        &self,
        pane_id: PaneId,
    ) -> anyhow::Result<()> {
        let (_domain_id, window_id, tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow::anyhow!("can't find {pane_id} in the mux"))?;
        self.set_active_pane_for_current_identity(window_id, tab_id, pane_id)?;
        self.acknowledge_agent_attention(pane_id);
        Ok(())
    }

    fn seed_view_state_for_tab(window_state: &mut ClientWindowViewState, tab: &Arc<Tab>) {
        let tab_id = tab.tab_id();
        window_state.tabs.entry(tab_id).or_default();
        if window_state.active_tab_id.is_none() {
            window_state.active_tab_id = Some(tab_id);
        }
        let tab_state = window_state.tabs.entry(tab_id).or_default();
        if tab_state.active_pane_id.is_none() {
            if let Some(pane) = tab.get_active_pane() {
                tab_state.active_pane_id = Some(pane.pane_id());
            }
        }
    }

    fn default_workspace_for_new_client(&self) -> String {
        let default_workspace = self.get_default_workspace();
        if !self.is_workspace_empty(&default_workspace) {
            return default_workspace;
        }

        self.iter_workspaces()
            .into_iter()
            .find(|workspace| !self.is_workspace_empty(workspace))
            .unwrap_or(default_workspace)
    }

    fn build_bootstrap_view_state_for_workspace(
        &self,
        workspace: &str,
    ) -> (ClientViewState, Option<PaneId>) {
        let mut view_state = ClientViewState::default();
        let mut focused_pane_id = None;

        for window_id in self.iter_windows_in_workspace(workspace) {
            let Some(window) = self.get_window(window_id) else {
                continue;
            };
            let window_state = view_state.windows.entry(window_id).or_default();
            for tab in window.iter_visible() {
                Self::seed_view_state_for_tab(window_state, tab);
            }
            for tab in window
                .iter()
                .filter(|tab| window.is_tab_parked(tab.tab_id()))
            {
                Self::seed_view_state_for_tab(window_state, &tab);
            }
            if focused_pane_id.is_none() {
                focused_pane_id = window_state.active_pane_id();
            }
        }

        (view_state, focused_pane_id)
    }

    fn preferred_focused_pane_for_view_in_workspace(
        &self,
        view_id: &ClientViewId,
        workspace: &str,
    ) -> Option<PaneId> {
        let window_ids = self.iter_windows_in_workspace(workspace);
        let client_views = self.client_views.read();
        let view_state = client_views.get(view_id)?;
        for window_id in window_ids {
            if let Some(pane_id) = view_state
                .windows
                .get(&window_id)
                .and_then(|window_state| window_state.active_pane_id())
            {
                if self.resolve_pane_id(pane_id).is_some() {
                    return Some(pane_id);
                }
            }
        }
        None
    }

    fn merge_bootstrap_view_state(target: &mut ClientViewState, mut bootstrap: ClientViewState) {
        for (window_id, mut bootstrap_window_state) in bootstrap.windows.drain() {
            let window_state = target.windows.entry(window_id).or_default();
            if window_state.active_tab_id.is_none() {
                window_state.active_tab_id = bootstrap_window_state.active_tab_id.take();
            }
            if window_state.last_active_tab_id.is_none() {
                window_state.last_active_tab_id = bootstrap_window_state.last_active_tab_id.take();
            }
            for (tab_id, bootstrap_tab_state) in bootstrap_window_state.tabs.drain() {
                let tab_state = window_state.tabs.entry(tab_id).or_default();
                if tab_state.active_pane_id.is_none() {
                    tab_state.active_pane_id = bootstrap_tab_state.active_pane_id;
                }
            }
        }
    }

    pub fn set_active_tab_for_client_view(
        &self,
        view_id: &ClientViewId,
        window_id: WindowId,
        tab_id: TabId,
    ) -> anyhow::Result<()> {
        self.set_active_tab_for_client_view_impl(view_id, window_id, tab_id, true)
    }

    fn set_active_tab_for_client_view_impl(
        &self,
        view_id: &ClientViewId,
        window_id: WindowId,
        tab_id: TabId,
        notify: bool,
    ) -> anyhow::Result<()> {
        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("tab {tab_id} not found"))?;
        let window = self
            .get_window(window_id)
            .ok_or_else(|| anyhow!("window {window_id} not found"))?;
        if window.idx_by_id(tab_id).is_none() {
            anyhow::bail!("tab {tab_id} is not in window {window_id}");
        }
        if window.is_tab_parked(tab_id) {
            anyhow::bail!("tab {tab_id} is parked in window {window_id}");
        }
        drop(window);

        let mut client_views = self.client_views.write();
        let view_state = client_views.entry(view_id.clone()).or_default();
        let window_state = view_state.windows.entry(window_id).or_default();
        window_state.set_active_tab(tab_id);
        Self::seed_view_state_for_tab(window_state, &tab);
        drop(client_views);
        self.resolve_tab_sizes();

        if notify {
            self.notify(MuxNotification::WindowInvalidated(window_id));
        }
        Ok(())
    }

    pub fn set_active_tab_for_current_identity(
        &self,
        window_id: WindowId,
        tab_id: TabId,
    ) -> anyhow::Result<()> {
        let view_id = self
            .active_view_id()
            .ok_or_else(|| anyhow!("no current client identity"))?;
        self.set_active_tab_for_client_view(view_id.as_ref(), window_id, tab_id)
    }

    /// Updates current client view state without invalidating the window.
    /// This is intended for attach-time reconciliation where the caller is
    /// already synchronizing the pane tree and wants to avoid re-entrant GUI
    /// notifications while wiring up local state.
    pub fn seed_active_tab_for_current_identity(
        &self,
        window_id: WindowId,
        tab_id: TabId,
    ) -> anyhow::Result<()> {
        let view_id = self
            .active_view_id()
            .ok_or_else(|| anyhow!("no current client identity"))?;
        self.set_active_tab_for_client_view_impl(view_id.as_ref(), window_id, tab_id, false)
    }

    pub fn set_active_pane_for_client_view(
        &self,
        view_id: &ClientViewId,
        window_id: WindowId,
        tab_id: TabId,
        pane_id: PaneId,
    ) -> anyhow::Result<()> {
        self.set_active_pane_for_client_view_impl(view_id, window_id, tab_id, pane_id, true)
    }

    fn set_active_pane_for_client_view_impl(
        &self,
        view_id: &ClientViewId,
        window_id: WindowId,
        tab_id: TabId,
        pane_id: PaneId,
        notify: bool,
    ) -> anyhow::Result<()> {
        let (_domain_id, pane_window_id, pane_tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow!("pane {pane_id} not found"))?;
        if pane_window_id != window_id || pane_tab_id != tab_id {
            anyhow::bail!(
                "pane {pane_id} is in window/tab {pane_window_id}/{pane_tab_id}, not {window_id}/{tab_id}"
            );
        }

        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("tab {tab_id} not found"))?;
        let mut client_views = self.client_views.write();
        let view_state = client_views.entry(view_id.clone()).or_default();
        let window_state = view_state.windows.entry(window_id).or_default();
        window_state.set_active_pane(tab_id, pane_id);
        Self::seed_view_state_for_tab(window_state, &tab);
        drop(client_views);
        self.resolve_tab_sizes();

        if notify {
            self.notify(MuxNotification::WindowInvalidated(window_id));
        }
        Ok(())
    }

    pub fn set_active_pane_for_current_identity(
        &self,
        window_id: WindowId,
        tab_id: TabId,
        pane_id: PaneId,
    ) -> anyhow::Result<()> {
        let view_id = self
            .active_view_id()
            .ok_or_else(|| anyhow!("no current client identity"))?;
        self.set_active_pane_for_client_view(view_id.as_ref(), window_id, tab_id, pane_id)
    }

    /// Updates current client view state without invalidating the window.
    /// This is intended for attach-time reconciliation where the caller is
    /// already synchronizing the pane tree and wants to avoid re-entrant GUI
    /// notifications while wiring up local state.
    pub fn seed_active_pane_for_current_identity(
        &self,
        window_id: WindowId,
        tab_id: TabId,
        pane_id: PaneId,
    ) -> anyhow::Result<()> {
        let view_id = self
            .active_view_id()
            .ok_or_else(|| anyhow!("no current client identity"))?;
        self.set_active_pane_for_client_view_impl(
            view_id.as_ref(),
            window_id,
            tab_id,
            pane_id,
            false,
        )
    }

    pub fn register_client(&self, client_id: Arc<ClientId>, view_id: Arc<ClientViewId>) {
        let workspace = self.default_workspace_for_new_client();
        let (bootstrap_view_state, bootstrap_focused_pane_id) =
            self.build_bootstrap_view_state_for_workspace(&workspace);

        {
            let mut client_views = self.client_views.write();
            let view_state = client_views.entry((*view_id).clone()).or_default();
            Self::merge_bootstrap_view_state(view_state, bootstrap_view_state);
        }

        let focused_pane_id = self
            .preferred_focused_pane_for_view_in_workspace(view_id.as_ref(), &workspace)
            .or(bootstrap_focused_pane_id);

        let client_key = (*client_id).clone();
        let mut info = ClientInfo::new(client_id, view_id);
        info.active_workspace.replace(workspace);
        info.focused_pane_id = focused_pane_id;
        self.clients.write().insert(client_key, info);
        self.resolve_tab_sizes();
    }

    pub fn iter_clients(&self) -> Vec<ClientInfo> {
        self.clients
            .read()
            .values()
            .map(|info| info.clone())
            .collect()
    }

    /// Returns a list of the unique workspace names known to the mux.
    /// This is taken from all known windows.
    pub fn iter_workspaces(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .windows
            .read()
            .values()
            .map(|w| w.get_workspace().to_string())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Generate a new unique workspace name
    pub fn generate_workspace_name(&self) -> String {
        let used = self.iter_workspaces();
        for candidate in names::Generator::default() {
            if !used.contains(&candidate) {
                return candidate;
            }
        }
        unreachable!();
    }

    /// Returns the effective active workspace name
    pub fn active_workspace(&self) -> String {
        self.identity
            .read()
            .as_ref()
            .and_then(|ident| {
                self.clients
                    .read()
                    .get(&ident)
                    .and_then(|info| info.active_workspace.clone())
            })
            .unwrap_or_else(|| self.get_default_workspace())
    }

    /// Returns the effective active workspace name for a given client
    pub fn active_workspace_for_client(&self, ident: &Arc<ClientId>) -> String {
        self.clients
            .read()
            .get(&ident)
            .and_then(|info| info.active_workspace.clone())
            .unwrap_or_else(|| self.get_default_workspace())
    }

    pub fn set_active_workspace_for_client(&self, ident: &Arc<ClientId>, workspace: &str) {
        let mut clients = self.clients.write();
        if let Some(info) = clients.get_mut(&ident) {
            info.active_workspace.replace(workspace.to_string());
            self.notify(MuxNotification::ActiveWorkspaceChanged(ident.clone()));
        }
    }

    /// Assigns the active workspace name for the current identity
    pub fn set_active_workspace(&self, workspace: &str) {
        if let Some(ident) = self.identity.read().clone() {
            self.set_active_workspace_for_client(&ident, workspace);
        }
    }

    pub fn rename_workspace(&self, old_workspace: &str, new_workspace: &str) {
        if old_workspace == new_workspace {
            return;
        }
        self.notify(MuxNotification::WorkspaceRenamed {
            old_workspace: old_workspace.to_string(),
            new_workspace: new_workspace.to_string(),
        });

        for window in self.windows.write().values_mut() {
            if window.get_workspace() == old_workspace {
                window.set_workspace(new_workspace);
            }
        }
        self.recompute_pane_count();
        for client in self.clients.write().values_mut() {
            if client.active_workspace.as_deref() == Some(old_workspace) {
                client.active_workspace.replace(new_workspace.to_string());
                self.notify(MuxNotification::ActiveWorkspaceChanged(
                    client.client_id.clone(),
                ));
            }
        }
    }

    /// Overrides the current client identity.
    /// Returns `IdentityHolder` which will restore the prior identity
    /// when it is dropped.
    /// This can be used to change the identity for the duration of a block.
    pub fn with_identity(&self, id: Option<Arc<ClientId>>) -> IdentityHolder {
        let prior = self.replace_identity(id);
        IdentityHolder { prior }
    }

    /// Replace the identity, returning the prior identity
    pub fn replace_identity(&self, id: Option<Arc<ClientId>>) -> Option<Arc<ClientId>> {
        std::mem::replace(&mut *self.identity.write(), id)
    }

    /// Returns the active identity
    pub fn active_identity(&self) -> Option<Arc<ClientId>> {
        self.identity.read().clone()
    }

    pub fn unregister_client(&self, client_id: &ClientId) {
        self.clients.write().remove(client_id);
        // A client still showing a tab it fitted to another takes it back.
        if self.client_window_sizes.write().remove(client_id).is_some() {
            self.resolve_tab_sizes();
        }
    }

    pub fn subscribe<F>(&self, subscriber: F)
    where
        F: Fn(MuxNotification) -> bool + 'static + Send + Sync,
    {
        let sub_id = SUB_ID.fetch_add(1, Ordering::Relaxed);
        self.subscribers
            .write()
            .insert(sub_id, Box::new(subscriber));
    }

    fn should_skip_queued_notification(&self, notification: &MuxNotification) -> bool {
        match notification {
            MuxNotification::PaneOutput(pane_id) => !self
                .pending_pane_output_notifications
                .lock()
                .insert(*pane_id),
            _ => false,
        }
    }

    fn clear_pending_notification(&self, notification: &MuxNotification) {
        if let MuxNotification::PaneOutput(pane_id) = notification {
            self.pending_pane_output_notifications
                .lock()
                .remove(pane_id);
        }
    }

    /// Delivers a notification to every subscriber. A notification about
    /// one window, tab, or pane that keeps firing is reported as a likely
    /// feedback loop: a panic in tests, where the `notification-loop-panic`
    /// feature also applies, and otherwise an error in the log.
    #[track_caller]
    pub fn notify(&self, notification: MuxNotification) {
        let loop_report = self.notification_rate.lock().record(
            &notification,
            std::panic::Location::caller(),
            Instant::now(),
        );
        if let Some(report) = loop_report {
            if cfg!(any(test, feature = "notification-loop-panic")) {
                panic!("{}", report);
            }
            log::error!("{}", report);
        }
        self.clear_pending_notification(&notification);
        if notification_changes_saved_session(&notification) {
            crate::session_persistence::request_session_save();
        }
        match &notification {
            MuxNotification::PaneOutput(pane_id) => self.record_agent_output(*pane_id),
            MuxNotification::Alert {
                pane_id,
                alert: wakterm_term::Alert::Progress(progress),
            } => self.record_agent_terminal_progress(*pane_id, progress.clone()),
            _ => {}
        }
        let mut subscribers = self.subscribers.write();
        subscribers.retain(|_, notify| notify(notification.clone()));
    }

    /// Tells clients a tab's layout changed, as by a split, a zoom or a
    /// divider drag, which they read back from the server.
    #[track_caller]
    pub fn notify_tab_resized(&self, tab_id: TabId) {
        self.notify(MuxNotification::TabResized {
            tab_id,
            origin: self.active_identity(),
            size: None,
        });
    }

    /// Tells clients a tab was laid out from its splits for a new outer
    /// size, which they can apply to their copy the same way.
    pub fn notify_tab_sized(&self, tab_id: TabId, size: TerminalSize) {
        self.notify(MuxNotification::TabResized {
            tab_id,
            origin: self.active_identity(),
            size: Some(size),
        });
    }

    pub fn notify_tab_order_changed(&self, window_id: WindowId, tab_ids: Vec<TabId>) {
        self.notify(MuxNotification::TabOrderChanged {
            window_id,
            tab_ids,
            origin: self.active_identity(),
        });
    }

    pub fn notify_parked_tabs_changed(
        &self,
        window_id: WindowId,
        tab_ids: Vec<TabId>,
        parked_tab_ids: Vec<TabId>,
    ) {
        self.notify(MuxNotification::ParkedTabsChanged {
            window_id,
            tab_ids,
            parked_tab_ids,
            origin: self.active_identity(),
        });
    }

    pub fn set_tab_parked(
        &self,
        window_id: WindowId,
        tab_id: TabId,
        parked: bool,
    ) -> anyhow::Result<bool> {
        let (tab_ids, parked_tab_ids, changed) = {
            let mut window = self
                .get_window_mut(window_id)
                .ok_or_else(|| anyhow!("no such window {}", window_id))?;
            let tab_ids = window.iter().map(|tab| tab.tab_id()).collect::<Vec<_>>();
            ensure!(
                tab_ids.contains(&tab_id),
                "tab {} does not belong to window {}",
                tab_id,
                window_id
            );
            let mut parked_tab_ids = window.parked_tab_ids();
            if parked {
                if !parked_tab_ids.contains(&tab_id) {
                    parked_tab_ids.push(tab_id);
                }
            } else {
                parked_tab_ids.retain(|candidate| *candidate != tab_id);
            }
            parked_tab_ids.sort_by_key(|candidate| {
                tab_ids
                    .iter()
                    .position(|tab_id| tab_id == candidate)
                    .unwrap_or(usize::MAX)
            });
            let changed = window.apply_parked_tabs(&tab_ids, &parked_tab_ids)?;
            (tab_ids, parked_tab_ids, changed)
        };
        if changed {
            self.repair_client_views_after_parked_change(window_id);
            self.notify(MuxNotification::WindowInvalidated(window_id));
            self.notify_parked_tabs_changed(window_id, tab_ids, parked_tab_ids);
        }
        Ok(changed)
    }

    pub fn repair_client_views_after_parked_change(&self, window_id: WindowId) {
        let Some(window) = self.get_window(window_id) else {
            return;
        };
        let tab_ids = window.iter().map(|tab| tab.tab_id()).collect::<Vec<_>>();
        let visible_tab_ids = window
            .iter_visible()
            .map(|tab| tab.tab_id())
            .collect::<Vec<_>>();
        let parked_tab_ids = window.parked_tab_ids().into_iter().collect::<HashSet<_>>();
        drop(window);
        if visible_tab_ids.is_empty() {
            return;
        }

        let replacement_for = |tab_id: TabId| {
            let old_idx = tab_ids.iter().position(|candidate| *candidate == tab_id)?;
            visible_tab_ids
                .iter()
                .copied()
                .find(|candidate| {
                    tab_ids
                        .iter()
                        .position(|tab_id| tab_id == candidate)
                        .is_some_and(|idx| idx >= old_idx)
                })
                .or_else(|| visible_tab_ids.last().copied())
        };

        let mut client_views = self.client_views.write();
        for view in client_views.values_mut() {
            let Some(window_state) = view.windows.get_mut(&window_id) else {
                continue;
            };
            if let Some(active_tab_id) = window_state.active_tab_id {
                if parked_tab_ids.contains(&active_tab_id) {
                    if let Some(replacement) = replacement_for(active_tab_id) {
                        window_state.active_tab_id = Some(replacement);
                    }
                }
            } else {
                window_state.active_tab_id = visible_tab_ids.first().copied();
            }
            if window_state
                .last_active_tab_id
                .is_some_and(|tab_id| parked_tab_ids.contains(&tab_id))
            {
                window_state.last_active_tab_id = None;
            }
        }
        let active_pane_by_view = client_views
            .iter()
            .filter_map(|(view_id, view)| {
                view.windows
                    .get(&window_id)
                    .and_then(ClientWindowViewState::active_pane_id)
                    .map(|pane_id| (view_id.clone(), pane_id))
            })
            .collect::<HashMap<_, _>>();
        drop(client_views);

        for client in self.clients.write().values_mut() {
            let focused_is_parked_in_window = client
                .focused_pane_id
                .and_then(|pane_id| self.resolve_pane_id(pane_id))
                .is_some_and(|(_, pane_window_id, tab_id)| {
                    pane_window_id == window_id && parked_tab_ids.contains(&tab_id)
                });
            if focused_is_parked_in_window {
                client.focused_pane_id = active_pane_by_view.get(client.view_id.as_ref()).copied();
            }
        }
    }

    pub fn notify_from_any_thread(notification: MuxNotification) {
        if let Some(mux) = Mux::try_get() {
            if mux.is_main_thread() {
                mux.notify(notification);
                return;
            }
            if mux.should_skip_queued_notification(&notification) {
                return;
            }
        }
        promise::spawn::spawn_into_main_thread(async {
            if let Some(mux) = Mux::try_get() {
                mux.notify(notification);
            }
        })
        .detach();
    }

    pub fn default_domain(&self) -> Arc<dyn Domain> {
        self.default_domain.read().as_ref().map(Arc::clone).unwrap()
    }

    pub fn set_default_domain(&self, domain: &Arc<dyn Domain>) {
        *self.default_domain.write() = Some(Arc::clone(domain));
    }

    pub fn get_domain(&self, id: DomainId) -> Option<Arc<dyn Domain>> {
        self.domains.read().get(&id).cloned()
    }

    pub fn get_domain_by_name(&self, name: &str) -> Option<Arc<dyn Domain>> {
        self.domains_by_name.read().get(name).cloned()
    }

    pub fn add_domain(&self, domain: &Arc<dyn Domain>) {
        if self.default_domain.read().is_none() {
            *self.default_domain.write() = Some(Arc::clone(domain));
        }
        self.domains
            .write()
            .insert(domain.domain_id(), Arc::clone(domain));
        self.domains_by_name
            .write()
            .insert(domain.domain_name().to_string(), Arc::clone(domain));
    }

    pub fn set_mux(mux: &Arc<Mux>) {
        MUX.lock().replace(Arc::clone(mux));
    }

    pub fn shutdown() {
        MUX.lock().take();
    }

    pub fn get() -> Arc<Mux> {
        Self::try_get().unwrap()
    }

    pub fn agent_service(&self) -> agent_service::AgentService<'_> {
        agent_service::AgentService::new(self)
    }

    pub fn try_get() -> Option<Arc<Mux>> {
        MUX.lock().as_ref().map(Arc::clone)
    }

    pub fn get_pane(&self, pane_id: PaneId) -> Option<Arc<dyn Pane>> {
        self.panes.read().get(&pane_id).map(Arc::clone)
    }

    pub fn get_tab(&self, tab_id: TabId) -> Option<Arc<Tab>> {
        self.tabs.read().get(&tab_id).map(Arc::clone)
    }

    pub fn add_pane(&self, pane: &Arc<dyn Pane>) -> Result<(), Error> {
        if self.panes.read().contains_key(&pane.pane_id()) {
            return Ok(());
        }

        let clipboard: Arc<dyn Clipboard> = Arc::new(MuxClipboard {
            pane_id: pane.pane_id(),
        });
        pane.set_clipboard(&clipboard);

        let downloader: Arc<dyn DownloadHandler> = Arc::new(MuxDownloader {});
        pane.set_download_handler(&downloader);

        self.panes.write().insert(pane.pane_id(), Arc::clone(pane));
        self.invalidate_tab_resource_status();
        let pane_id = pane.pane_id();
        if let Some(reader) = pane.reader()? {
            let banner = self.banner.read().clone();
            let pane = Arc::downgrade(pane);
            thread::spawn(move || read_from_pane_pty(pane, banner, reader));
        }
        self.recompute_pane_count();
        self.notify(MuxNotification::PaneAdded(pane_id));
        Ok(())
    }

    pub fn add_tab_no_panes(&self, tab: &Arc<Tab>) {
        self.tabs.write().insert(tab.tab_id(), Arc::clone(tab));
        self.invalidate_tab_resource_status();
        self.recompute_pane_count();
    }

    pub fn add_tab_and_active_pane(&self, tab: &Arc<Tab>) -> Result<(), Error> {
        self.tabs.write().insert(tab.tab_id(), Arc::clone(tab));
        let pane = tab
            .get_active_pane()
            .ok_or_else(|| anyhow!("tab MUST have an active pane"))?;
        self.add_pane(&pane)
    }

    fn remove_pane_internal(&self, pane_id: PaneId) {
        log::debug!("removing pane {}", pane_id);
        self.pane_tokens.write().remove(&pane_id);
        self.resume_tokens.write().remove(&pane_id);
        let mut changed = false;
        self.invalidate_tab_resource_status();
        self.clear_agent_metadata(pane_id);
        self.clear_detected_agent_info(pane_id);
        self.agent_artifact_watcher.lock().unwatch_pane(pane_id);
        self.agent_observer_state_by_pane.write().remove(&pane_id);
        self.mirrored_agent_harness_by_pane.write().remove(&pane_id);
        self.mirrored_agent_cwd_by_pane.write().remove(&pane_id);
        self.mirrored_agent_snapshot_by_pane
            .write()
            .remove(&pane_id);
        // Before anyone hears of the removal. A tab that dropped the pane
        // already has moved its clients.
        let tabs = self.tabs.read().values().cloned().collect::<Vec<_>>();
        if let Some(neighbors) = tabs
            .iter()
            .map(|tab| tab.neighbors_of_pane(pane_id))
            .find(|neighbors| !neighbors.is_empty())
        {
            self.move_clients_off_pane(pane_id, &neighbors);
        }
        // Unlocked before the notification, whose subscribers look up panes.
        let removed = self.panes.write().remove(&pane_id);
        if let Some(pane) = removed {
            log::debug!("killing pane {}", pane_id);
            pane.kill();
            self.notify(MuxNotification::PaneRemoved(pane_id));
            changed = true;
        }

        if changed {
            self.recompute_pane_count();
        }
    }

    /// Moves every client whose active pane is `pane_id`, which is leaving
    /// its tab, to the first live pane of `neighbors`.
    pub(crate) fn move_clients_off_pane(&self, pane_id: PaneId, neighbors: &[PaneId]) {
        let neighbor = {
            let panes = self.panes.read();
            neighbors
                .iter()
                .copied()
                .find(|neighbor| panes.contains_key(neighbor))
        };
        for view in self.client_views.write().values_mut() {
            for window in view.windows.values_mut() {
                for tab in window.tabs.values_mut() {
                    if tab.active_pane_id == Some(pane_id) {
                        tab.active_pane_id = neighbor;
                    }
                }
            }
        }
    }

    fn remove_tab_internal(&self, tab_id: TabId) -> Option<Arc<Tab>> {
        log::debug!("remove_tab_internal tab {}", tab_id);

        let tab = self.tabs.write().remove(&tab_id)?;
        self.invalidate_tab_resource_status();
        self.mirrored_agent_badge_by_tab.write().remove(&tab_id);
        self.mirrored_tab_rss_bytes.write().remove(&tab_id);

        let mut removed_from_windows = vec![];
        if let Some(mut windows) = self.windows.try_write() {
            for w in windows.values_mut() {
                if let Some(idx) = w.idx_by_id(tab_id) {
                    w.remove_by_id(tab_id);
                    removed_from_windows.push((
                        w.window_id(),
                        idx,
                        w.iter().map(|tab| tab.tab_id()).collect::<Vec<_>>(),
                    ));
                }
            }
        }
        for (window_id, removed_idx, remaining_tab_ids) in removed_from_windows {
            self.repair_client_view_state_after_tab_removed(
                window_id,
                tab_id,
                removed_idx,
                &remaining_tab_ids,
            );
        }

        let mut pane_ids = vec![];
        for pos in tab.iter_panes_ignoring_zoom() {
            pane_ids.push(pos.pane.pane_id());
        }
        log::debug!("panes to remove: {pane_ids:?}");
        for pane_id in pane_ids {
            self.remove_pane_internal(pane_id);
        }
        self.recompute_pane_count();

        Some(tab)
    }

    fn remove_window_internal(&self, window_id: WindowId) {
        log::debug!("remove_window_internal {}", window_id);

        let window = self.windows.write().remove(&window_id);
        if let Some(window) = window {
            for view_state in self.client_views.write().values_mut() {
                view_state.windows.remove(&window_id);
            }
            // Gather all the domains referenced by this window
            let mut domains_of_window = HashSet::new();
            for tab in window.iter() {
                for pane in tab.iter_panes_ignoring_zoom() {
                    domains_of_window.insert(pane.pane.domain_id());
                }
            }

            for domain_id in domains_of_window {
                if let Some(domain) = self.get_domain(domain_id) {
                    if domain.detachable() {
                        log::info!("detaching domain");
                        if let Err(err) = domain.detach() {
                            log::error!(
                                "while detaching domain {domain_id} {}: {err:#}",
                                domain.domain_name()
                            );
                        }
                    }
                }
            }

            for tab in window.iter() {
                self.remove_tab_internal(tab.tab_id());
            }
            self.notify(MuxNotification::WindowRemoved(window_id));
        }
        self.recompute_pane_count();
    }

    pub fn remove_pane(&self, pane_id: PaneId) {
        self.remove_pane_internal(pane_id);
        self.prune_dead_windows();
    }

    pub fn remove_tab(&self, tab_id: TabId) -> Option<Arc<Tab>> {
        let tab = self.remove_tab_internal(tab_id);
        self.prune_dead_windows();
        tab
    }

    /// Runs `prune_dead_windows` again shortly on the main thread, once,
    /// however many prunes were skipped meanwhile.
    fn retry_prune_dead_windows() {
        static SCHEDULED: AtomicBool = AtomicBool::new(false);
        if SCHEDULED.swap(true, Ordering::SeqCst) {
            return;
        }
        promise::spawn::spawn_into_main_thread(async {
            smol::Timer::after(Duration::from_millis(20)).await;
            SCHEDULED.store(false, Ordering::SeqCst);
            if let Some(mux) = Mux::try_get() {
                mux.prune_dead_windows();
            }
        })
        .detach();
    }

    pub fn prune_dead_windows(&self) {
        if crate::session_persistence::shutdown_in_progress() {
            log::trace!("prune_dead_windows: shutdown in progress");
            return;
        }
        if Activity::count() > 0 {
            log::trace!("prune_dead_windows: Activity::count={}", Activity::count());
            return;
        }
        let live_tab_ids: Vec<TabId> = self.tabs.read().keys().cloned().collect();
        let mut dead_windows = vec![];
        let dead_tab_ids: Vec<TabId>;

        {
            let mut windows = match self.windows.try_write() {
                Some(w) => w,
                None => {
                    // The caller, or another thread, holds the windows; a
                    // dead pane must not stay in its tab's layout, so the
                    // prune runs again once they are free.
                    log::trace!("prune_dead_windows: self.windows already borrowed");
                    Self::retry_prune_dead_windows();
                    return;
                }
            };
            for (window_id, win) in windows.iter_mut() {
                win.prune_dead_tabs(&live_tab_ids);
                if win.is_empty() {
                    log::trace!("prune_dead_windows: window is now empty");
                    dead_windows.push(*window_id);
                }
            }

            dead_tab_ids = self
                .tabs
                .read()
                .iter()
                .filter_map(|(&id, tab)| {
                    if tab.is_dead() && !self.tab_has_cached_agent_restore_intent(tab) {
                        Some(id)
                    } else {
                        None
                    }
                })
                .collect();
        }

        for tab_id in dead_tab_ids {
            log::trace!("tab {} is dead", tab_id);
            self.remove_tab_internal(tab_id);
        }

        for window_id in dead_windows {
            log::trace!("window {} is dead", window_id);
            self.remove_window_internal(window_id);
        }

        if self.is_empty() {
            log::trace!("prune_dead_windows: is_empty, send MuxNotification::Empty");
            self.notify(MuxNotification::Empty);
        } else {
            log::trace!("prune_dead_windows: not empty");
        }
    }

    pub fn kill_window(&self, window_id: WindowId) {
        self.remove_window_internal(window_id);
        self.prune_dead_windows();
    }

    pub fn get_window(&self, window_id: WindowId) -> Option<MappedRwLockReadGuard<'_, Window>> {
        if !self.windows.read().contains_key(&window_id) {
            return None;
        }
        Some(RwLockReadGuard::map(self.windows.read(), |windows| {
            windows.get(&window_id).unwrap()
        }))
    }

    pub fn get_window_mut(
        &self,
        window_id: WindowId,
    ) -> Option<MappedRwLockWriteGuard<'_, Window>> {
        if !self.windows.read().contains_key(&window_id) {
            return None;
        }
        Some(RwLockWriteGuard::map(self.windows.write(), |windows| {
            windows.get_mut(&window_id).unwrap()
        }))
    }

    pub fn new_empty_window(
        &self,
        workspace: Option<String>,
        position: Option<GuiPosition>,
    ) -> MuxWindowBuilder {
        let window = Window::new(workspace, position);
        let window_id = window.window_id();
        self.windows.write().insert(window_id, window);
        MuxWindowBuilder {
            window_id,
            activity: Some(Activity::new()),
            notified: false,
        }
    }

    pub fn add_tab_to_window(&self, tab: &Arc<Tab>, window_id: WindowId) -> anyhow::Result<()> {
        let tab_id = tab.tab_id();
        {
            let mut window = self
                .get_window_mut(window_id)
                .ok_or_else(|| anyhow!("add_tab_to_window: no such window_id {}", window_id))?;
            window.push(tab);
        }
        if let Some(view_id) = self.active_view_id() {
            let mut client_views = self.client_views.write();
            let view_state = client_views.entry((*view_id).clone()).or_default();
            let window_state = view_state.windows.entry(window_id).or_default();
            Self::seed_view_state_for_tab(window_state, tab);
        }
        self.recompute_pane_count();
        self.notify(MuxNotification::TabAddedToWindow { tab_id, window_id });
        Ok(())
    }

    fn repair_client_view_state_after_tab_removed(
        &self,
        window_id: WindowId,
        removed_tab_id: TabId,
        removed_tab_idx: usize,
        remaining_tab_ids: &[TabId],
    ) {
        let replacement_idx = removed_tab_idx.min(remaining_tab_ids.len().saturating_sub(1));
        let replacement_tab_id = remaining_tab_ids.get(replacement_idx).copied();
        let replacement_from_last = |state: &ClientWindowViewState| {
            state
                .last_active_tab_id
                .filter(|tab_id| remaining_tab_ids.contains(tab_id))
        };

        let mut client_views = self.client_views.write();
        for view_state in client_views.values_mut() {
            let mut remove_window_state = false;
            if let Some(window_state) = view_state.windows.get_mut(&window_id) {
                let removed_was_active = window_state.active_tab_id == Some(removed_tab_id);
                window_state.clear_removed_tab(removed_tab_id);

                if remaining_tab_ids.is_empty() {
                    remove_window_state = true;
                } else if removed_was_active {
                    let replacement = replacement_from_last(window_state).or(replacement_tab_id);
                    if let Some(tab_id) = replacement {
                        window_state.set_active_tab(tab_id);
                    }
                } else if let Some(active_tab_id) = window_state.active_tab_id {
                    if !remaining_tab_ids.contains(&active_tab_id) {
                        if let Some(tab_id) =
                            replacement_from_last(window_state).or(replacement_tab_id)
                        {
                            window_state.set_active_tab(tab_id);
                        }
                    }
                }
            }
            if remove_window_state {
                view_state.windows.remove(&window_id);
            }
        }
        drop(client_views);

        if let Some(tab_id) = replacement_tab_id {
            if let Some(tab) = self.get_tab(tab_id) {
                let mut client_views = self.client_views.write();
                for view_state in client_views.values_mut() {
                    if let Some(window_state) = view_state.windows.get_mut(&window_id) {
                        Self::seed_view_state_for_tab(window_state, &tab);
                    }
                }
            }
        }
        self.tab_sizes_to_apply.lock().sizes.remove(&removed_tab_id);
        self.resolve_tab_sizes();
    }

    /// Resizes a tab's panes to the sizes a client asked for, each pane of
    /// the tab once, or, for a zoomed tab, its zoomed pane alone, as after a
    /// divider drag. A size queued for the tab is dropped, since this one is
    /// newer.
    pub fn resize_tab_for_client(
        &self,
        tab_id: TabId,
        pane_sizes: Vec<(PaneId, TerminalSize)>,
    ) -> anyhow::Result<()> {
        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("no such tab {}", tab_id))?;
        validate_tab_resize(&tab, &pane_sizes)?;
        self.tab_sizes_to_apply.lock().sizes.remove(&tab_id);
        self.apply_tab_resize(&tab, &pane_sizes, self.active_identity())
    }

    /// Records the outer size of the current client's window that shows
    /// the server's window `window_id`, then sizes that window's tabs by
    /// `resolve_tab_sizes`.
    pub fn set_client_window_size(
        &self,
        window_id: WindowId,
        size: TerminalSize,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            size.rows > 0
                && size.cols > 0
                && size.rows <= u16::MAX as usize
                && size.cols <= u16::MAX as usize,
            "a terminal cannot be {}x{}",
            size.cols,
            size.rows
        );
        anyhow::ensure!(
            self.get_window(window_id).is_some(),
            "no such window {window_id}"
        );
        let client = self
            .active_identity()
            .context("a window size needs an identified client")?;
        self.client_window_sizes
            .write()
            .entry((*client).clone())
            .or_default()
            .insert(window_id, size);
        self.resolve_tab_sizes();
        Ok(())
    }

    /// Sizes every tab to the window of the client it should fit, among
    /// the clients that draw tabs and reported a size for its window: the
    /// one that shows it, or, when several do, the one that most recently
    /// had input. A tab no such client shows takes the size of the one that
    /// most recently had input; it is sized in the background, one tab per
    /// pass of the main thread with other work between them, so rewrapping
    /// its scrollback never holds up a client, and at once if a client shows
    /// it first. Runs again whenever a size, the most recent client, a shown
    /// tab or the set of clients changes.
    fn resolve_tab_sizes(&self) {
        let sizes = self.client_window_sizes.read().clone();
        if sizes.is_empty() {
            return;
        }
        let mut clients = self
            .clients
            .read()
            .values()
            .filter(|client| client.shows_tabs && sizes.contains_key(&client.client_id))
            .map(|client| {
                (
                    client.client_id.clone(),
                    client.view_id.clone(),
                    client.last_input,
                )
            })
            .collect::<Vec<_>>();
        // Most recent input first.
        clients.sort_by(|a, b| b.2.cmp(&a.2));
        let windows = self
            .windows
            .read()
            .iter()
            .map(|(window_id, window)| (*window_id, window.iter().cloned().collect::<Vec<_>>()))
            .collect::<Vec<_>>();
        let mut shown_now = Vec::new();
        {
            let views = self.client_views.read();
            let mut queue = self.tab_sizes_to_apply.lock();
            for (window_id, tabs) in windows {
                let candidates = clients
                    .iter()
                    .filter_map(|(client, view, _)| {
                        let size = *sizes.get(client.as_ref())?.get(&window_id)?;
                        let shown = views
                            .get(view.as_ref())
                            .and_then(|view| view.windows.get(&window_id))
                            .and_then(|window| window.active_tab_id);
                        Some((size, shown))
                    })
                    .collect::<Vec<_>>();
                let Some((newest, _)) = candidates.first() else {
                    continue;
                };
                for tab in tabs {
                    let viewer = candidates
                        .iter()
                        .find(|(_, shown)| *shown == Some(tab.tab_id()));
                    let size = viewer.map_or(*newest, |(size, _)| *size);
                    if tab.get_size() == size {
                        queue.sizes.remove(&tab.tab_id());
                    } else if viewer.is_some() {
                        queue.sizes.remove(&tab.tab_id());
                        shown_now.push((tab, size));
                    } else {
                        queue.sizes.insert(tab.tab_id(), size);
                    }
                }
            }
        }
        for (tab, size) in shown_now {
            self.apply_tab_size(&tab, size);
        }
        self.drain_tab_sizes();
    }

    /// Lays a tab out for `size` from its splits. Every client is told the
    /// size, including the one it fits, which applies it to its copy.
    fn apply_tab_size(&self, tab: &Tab, size: TerminalSize) {
        if tab.get_size() == size {
            return;
        }
        let _identity = self.with_identity(None);
        tab.resize(size);
    }

    /// Sizes the queued tabs on the main thread, one per pass, yielding to
    /// other work between them; a single drain runs at a time.
    fn drain_tab_sizes(&self) {
        {
            let mut queue = self.tab_sizes_to_apply.lock();
            if queue.draining || queue.sizes.is_empty() {
                return;
            }
            queue.draining = true;
            queue.drain_started = Some((Instant::now(), 0));
        }
        promise::spawn::spawn_into_main_thread(async {
            loop {
                let Some(mux) = Mux::try_get() else {
                    return;
                };
                let next = {
                    let mut queue = mux.tab_sizes_to_apply.lock();
                    let next = queue.sizes.pop_first();
                    queue.draining = next.is_some();
                    match (&next, queue.drain_started.as_mut()) {
                        (Some(_), Some((_, sized))) => *sized += 1,
                        (None, _) => {
                            if let Some((started, sized)) = queue.drain_started.take() {
                                log::info!(
                                    "sized {sized} tabs in the background in {} ms",
                                    started.elapsed().as_millis()
                                );
                            }
                        }
                        _ => {}
                    }
                    next
                };
                let Some((tab_id, size)) = next else {
                    return;
                };
                if let Some(tab) = mux.get_tab(tab_id) {
                    mux.apply_tab_size(&tab, size);
                }
                drop(mux);
                smol::future::yield_now().await;
            }
        })
        .detach();
    }

    /// Records whether a connected client draws the tabs it mirrors.
    pub fn set_client_shows_tabs(&self, client_id: &ClientId, shows_tabs: bool) {
        if let Some(info) = self.clients.write().get_mut(client_id) {
            info.shows_tabs = shows_tabs;
        }
        self.resolve_tab_sizes();
    }

    fn apply_tab_resize(
        &self,
        tab: &Arc<Tab>,
        pane_sizes: &[(PaneId, TerminalSize)],
        origin: Option<Arc<ClientId>>,
    ) -> anyhow::Result<()> {
        // Applied as the client that asked for it, which already has the
        // size, so that the notifications skip only that client.
        let _identity = self.with_identity(origin.clone());
        let cells = |size: &TerminalSize| {
            (
                size.cols,
                size.rows,
                size.pixel_width,
                size.pixel_height,
                size.dpi,
            )
        };
        let dims_cells = |pane: &Arc<dyn Pane>| {
            let dims = pane.get_dimensions();
            (
                dims.cols,
                dims.viewport_rows,
                dims.pixel_width,
                dims.pixel_height,
                dims.dpi,
            )
        };
        // A client resizes a zoomed tab by its zoomed pane alone, and the tab
        // sizes that pane and keeps the others' layout for when it unzooms.
        if let (Some(zoomed), [(pane_id, size)]) = (tab.get_zoomed_pane(), pane_sizes) {
            if zoomed.pane_id() == *pane_id {
                let changed = dims_cells(&zoomed) != cells(size);
                tab.resize(*size);
                if changed {
                    self.notify(MuxNotification::TabResized {
                        tab_id: tab.tab_id(),
                        origin,
                        size: None,
                    });
                }
                return Ok(());
            }
        }
        let panes = pane_sizes
            .iter()
            .map(|(pane_id, size)| {
                self.get_pane(*pane_id)
                    .map(|pane| (pane, *size))
                    .ok_or_else(|| anyhow!("pane {pane_id} is gone"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        // Apply all pane sizes, then rebuild once. A request that changes no
        // pane's size changes nothing to tell the other clients about.
        let changed = panes
            .iter()
            .any(|(pane, size)| dims_cells(pane) != cells(size));
        for (pane, size) in panes {
            pane.resize(size)?;
        }
        if changed {
            tab.rebuild_splits_sizes_from_contained_panes();
            tab.log_runtime_invariant_errors("server.resize_tab");
            self.notify(MuxNotification::TabResized {
                tab_id: tab.tab_id(),
                origin,
                size: None,
            });
        }
        Ok(())
    }

    pub fn window_containing_tab(&self, tab_id: TabId) -> Option<WindowId> {
        for w in self.windows.read().values() {
            for t in w.iter() {
                if t.tab_id() == tab_id {
                    return Some(w.window_id());
                }
            }
        }
        None
    }

    pub fn is_empty(&self) -> bool {
        self.panes.read().is_empty()
    }

    pub fn is_workspace_empty(&self, workspace: &str) -> bool {
        *self
            .num_panes_by_workspace
            .read()
            .get(workspace)
            .unwrap_or(&0)
            == 0
    }

    pub fn is_active_workspace_empty(&self) -> bool {
        let workspace = self.active_workspace();
        self.is_workspace_empty(&workspace)
    }

    pub fn iter_panes(&self) -> Vec<Arc<dyn Pane>> {
        self.panes
            .read()
            .iter()
            .map(|(_, v)| Arc::clone(v))
            .collect()
    }

    pub fn iter_windows_in_workspace(&self, workspace: &str) -> Vec<WindowId> {
        let mut windows: Vec<WindowId> = self
            .windows
            .read()
            .iter()
            .filter_map(|(k, w)| {
                if w.get_workspace() == workspace {
                    Some(k)
                } else {
                    None
                }
            })
            .cloned()
            .collect();
        windows.sort();
        windows
    }

    pub fn iter_windows(&self) -> Vec<WindowId> {
        self.windows.read().keys().cloned().collect()
    }

    pub fn iter_domains(&self) -> Vec<Arc<dyn Domain>> {
        self.domains.read().values().cloned().collect()
    }

    pub fn resolve_pane_id(&self, pane_id: PaneId) -> Option<(DomainId, WindowId, TabId)> {
        let mut ids = None;
        for tab in self.tabs.read().values() {
            for p in tab.iter_panes_ignoring_zoom() {
                if p.pane.pane_id() == pane_id {
                    ids = Some((tab.tab_id(), p.pane.domain_id()));
                    break;
                }
            }
        }
        let (tab_id, domain_id) = ids?;
        let window_id = self.window_containing_tab(tab_id)?;
        Some((domain_id, window_id, tab_id))
    }

    pub fn domain_was_detached(&self, domain: DomainId) {
        self.set_mirrored_codex_process_memory(domain, None);
        let mut dead_panes = vec![];
        for pane in self.panes.read().values() {
            if pane.domain_id() == domain {
                dead_panes.push(pane.pane_id());
            }
        }

        // Collect tabs while holding the windows lock, then release it
        // before calling into tabs. This avoids a lock-ordering deadlock
        // where windows.write() → tab.inner.lock() conflicts with the
        // GUI render path that may hold tab.inner while waiting for
        // windows or panes. (#7661)
        let tabs: Vec<_> = {
            let windows = self.windows.read();
            windows
                .values()
                .flat_map(|win| win.iter().cloned())
                .collect()
        };
        for tab in &tabs {
            tab.kill_panes_in_domain(domain);
        }

        log::info!("domain detached panes: {:?}", dead_panes);
        for pane_id in dead_panes {
            self.remove_pane_internal(pane_id);
        }

        self.prune_dead_windows();
    }

    pub fn set_banner(&self, banner: Option<String>) {
        *self.banner.write() = banner;
    }

    pub fn resolve_spawn_tab_domain(
        &self,
        // TODO: disambiguate with TabId
        pane_id: Option<PaneId>,
        domain: &config::keyassignment::SpawnTabDomain,
    ) -> anyhow::Result<Arc<dyn Domain>> {
        let domain = match domain {
            SpawnTabDomain::DefaultDomain => self.default_domain(),
            SpawnTabDomain::CurrentPaneDomain => match pane_id {
                Some(pane_id) => {
                    let (pane_domain_id, _window_id, _tab_id) = self
                        .resolve_pane_id(pane_id)
                        .ok_or_else(|| anyhow!("pane_id {} invalid", pane_id))?;
                    self.get_domain(pane_domain_id)
                        .expect("resolve_pane_id to give valid domain_id")
                }
                None => self.default_domain(),
            },
            SpawnTabDomain::DomainId(domain_id) => self
                .get_domain(*domain_id)
                .ok_or_else(|| anyhow!("domain id {} is invalid", domain_id))?,
            SpawnTabDomain::DomainName(name) => {
                self.get_domain_by_name(&name).ok_or_else(|| {
                    let names: Vec<String> = self
                        .domains_by_name
                        .read()
                        .keys()
                        .map(|name| format!("\"{name}\""))
                        .collect();
                    anyhow!(
                        "domain name \"{name}\" is invalid. Possible names are {}.",
                        names.join(", ")
                    )
                })?
            }
        };
        Ok(domain)
    }

    fn resolve_cwd(
        &self,
        command_dir: Option<String>,
        pane: Option<Arc<dyn Pane>>,
        target_domain: DomainId,
        policy: CachePolicy,
    ) -> Option<String> {
        command_dir.or_else(|| {
            match pane {
                Some(pane) if pane.domain_id() == target_domain => pane
                    .get_current_working_dir(policy)
                    .and_then(|url| {
                        percent_decode_str(url.path())
                            .decode_utf8()
                            .ok()
                            .map(|path| path.into_owned())
                    })
                    .map(|path| {
                        // On Windows the file URI can produce a path like:
                        // `/C:\Users` which is valid in a file URI, but the leading slash
                        // is not liked by the windows file APIs, so we strip it off here.
                        let bytes = path.as_bytes();
                        if bytes.len() > 2 && bytes[0] == b'/' && bytes[2] == b':' {
                            path[1..].to_owned()
                        } else {
                            path
                        }
                    }),
                _ => None,
            }
        })
    }

    pub async fn split_pane(
        &self,
        // TODO: disambiguate with TabId
        pane_id: PaneId,
        request: SplitRequest,
        source: SplitSource,
        domain: config::keyassignment::SpawnTabDomain,
    ) -> anyhow::Result<(Arc<dyn Pane>, TerminalSize)> {
        let (_pane_domain_id, window_id, tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} invalid", pane_id))?;

        let domain = self
            .resolve_spawn_tab_domain(Some(pane_id), &domain)
            .context("resolve_spawn_tab_domain")?;

        if domain.state() == DomainState::Detached {
            domain.attach(Some(window_id)).await?;
        }

        let current_pane = self
            .get_pane(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} is invalid", pane_id))?;
        let term_config = current_pane.get_config();

        let source = match source {
            SplitSource::Spawn {
                command,
                command_dir,
            } => SplitSource::Spawn {
                command,
                command_dir: self.resolve_cwd(
                    command_dir,
                    Some(Arc::clone(&current_pane)),
                    domain.domain_id(),
                    CachePolicy::FetchImmediate,
                ),
            },
            other => other,
        };

        let pane = domain.split_pane(source, tab_id, pane_id, request).await?;
        if let Some(config) = term_config {
            pane.set_config(config);
        }

        // Force all panes to match the tree allocation. The split may
        // have changed the tree structure but individual pane PTYs might
        // not have been resized if the resize was suppressed or batched.
        if let Some(tab) = self.get_tab(tab_id) {
            let tab_size = tab.get_size();
            tab.resize(tab_size);
            tab.log_runtime_invariant_errors("mux.split_pane");
        }

        self.set_focused_pane_for_current_identity_lightweight(pane.pane_id())
            .ok();

        // FIXME: clipboard

        let dims = pane.get_dimensions();

        let size = TerminalSize {
            cols: dims.cols,
            rows: dims.viewport_rows,
            pixel_height: 0, // FIXME: split pane pixel dimensions
            pixel_width: 0,
            dpi: dims.dpi,
        };

        Ok((pane, size))
    }

    pub async fn move_pane_to_new_tab(
        &self,
        pane_id: PaneId,
        window_id: Option<WindowId>,
        workspace_for_new_window: Option<String>,
    ) -> anyhow::Result<(Arc<Tab>, WindowId)> {
        let (domain_id, _src_window, src_tab) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {} not found", pane_id))?;

        let domain = self
            .get_domain(domain_id)
            .ok_or_else(|| anyhow::anyhow!("domain {domain_id} of pane {pane_id} not found"))?;

        if let Some((tab, window_id)) = domain
            .move_pane_to_new_tab(pane_id, window_id, workspace_for_new_window.clone())
            .await?
        {
            return Ok((tab, window_id));
        }

        let src_tab = match self.get_tab(src_tab) {
            Some(t) => t,
            None => anyhow::bail!("Invalid tab id {}", src_tab),
        };

        let window_builder;
        let (window_id, size) = if let Some(window_id) = window_id {
            let _window = self
                .get_window(window_id)
                .ok_or_else(|| anyhow!("window_id {} not found on this server", window_id))?;
            let tab = self
                .get_active_tab_for_window_for_current_identity(window_id)
                .ok_or_else(|| anyhow!("window {} has no active tab for this client", window_id))?;
            let size = tab.get_size();

            (window_id, size)
        } else {
            window_builder = self.new_empty_window(workspace_for_new_window, None);
            (*window_builder, src_tab.get_size())
        };

        let pane = src_tab
            .remove_pane(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {} wasn't in its containing tab!?", pane_id))?;

        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        pane.resize(size)?;
        self.add_tab_and_active_pane(&tab)?;
        self.add_tab_to_window(&tab, window_id)?;
        self.set_focused_pane_for_current_identity_lightweight(pane_id)
            .ok();

        if src_tab.is_dead() {
            self.remove_tab(src_tab.tab_id());
        }

        Ok((tab, window_id))
    }

    pub async fn spawn_tab_or_window(
        &self,
        window_id: Option<WindowId>,
        domain: SpawnTabDomain,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
        size: TerminalSize,
        current_pane_id: Option<PaneId>,
        workspace_for_new_window: String,
        window_position: Option<GuiPosition>,
    ) -> anyhow::Result<(Arc<Tab>, Arc<dyn Pane>, WindowId)> {
        let domain = self
            .resolve_spawn_tab_domain(current_pane_id, &domain)
            .context("resolve_spawn_tab_domain")?;

        let window_builder;
        let term_config;

        let (window_id, size) = if let Some(window_id) = window_id {
            let _window = self
                .get_window(window_id)
                .ok_or_else(|| anyhow!("window_id {} not found on this server", window_id))?;
            let pane_id = current_pane_id.ok_or_else(|| {
                anyhow!(
                    "existing-window spawn for window {} requires current_pane_id",
                    window_id
                )
            })?;
            let (_, pane_window_id, tab_id) = self
                .resolve_pane_id(pane_id)
                .ok_or_else(|| anyhow!("current_pane_id {} is invalid", pane_id))?;
            anyhow::ensure!(
                pane_window_id == window_id,
                "current_pane_id {} is in window {}, not requested window {}",
                pane_id,
                pane_window_id,
                window_id
            );
            let tab = self
                .get_tab(tab_id)
                .ok_or_else(|| anyhow!("tab {} not found for pane {}", tab_id, pane_id))?;
            let pane = self
                .get_pane(pane_id)
                .ok_or_else(|| anyhow!("pane {} not found", pane_id))?;
            term_config = pane.get_config();

            // Trust the caller's size for existing-window spawns so the new
            // tab inherits the live client dimensions rather than a stale
            // server-side tab size.
            if tab.get_size() != size {
                tab.resize(size);
            }

            (window_id, size)
        } else {
            term_config = None;
            window_builder = self.new_empty_window(Some(workspace_for_new_window), window_position);
            (*window_builder, size)
        };

        if domain.state() == DomainState::Detached {
            domain.attach(Some(window_id)).await?;
        }

        let cwd = self.resolve_cwd(
            command_dir,
            match current_pane_id {
                Some(id) => {
                    // Only use the cwd from the current pane if the domain
                    // is the same as the one we are spawning into
                    let (current_domain_id, _, _) = self
                        .resolve_pane_id(id)
                        .ok_or_else(|| anyhow!("pane_id {} invalid", id))?;
                    if current_domain_id == domain.domain_id() {
                        self.get_pane(id)
                    } else {
                        None
                    }
                }
                None => None,
            },
            domain.domain_id(),
            CachePolicy::FetchImmediate,
        );

        let tab = domain
            .spawn(size, command.clone(), cwd.clone(), window_id)
            .await
            .with_context(|| {
                format!(
                    "Spawning in domain `{}`: {size:?} command={command:?} cwd={cwd:?}",
                    domain.domain_name()
                )
            })?;

        let pane = tab
            .get_active_pane()
            .ok_or_else(|| anyhow!("missing active pane on tab!?"))?;

        if let Some(config) = term_config {
            pane.set_config(config);
        }

        // FIXME: clipboard?

        self.set_active_tab_for_current_identity(window_id, tab.tab_id())
            .ok();

        Ok((tab, pane, window_id))
    }
}

pub struct IdentityHolder {
    prior: Option<Arc<ClientId>>,
}

impl Drop for IdentityHolder {
    fn drop(&mut self) {
        if let Some(mux) = Mux::try_get() {
            mux.replace_identity(self.prior.take());
        }
    }
}

#[derive(Debug, Error)]
#[allow(dead_code)]
pub enum SessionTerminated {
    #[error("Process exited: {:?}", status)]
    ProcessStatus { status: ExitStatus },
    #[error("Error: {:?}", err)]
    Error { err: Error },
    #[error("Window Closed")]
    WindowClosed,
}

pub(crate) fn terminal_size_to_pty_size(size: TerminalSize) -> anyhow::Result<PtySize> {
    Ok(PtySize {
        rows: size.rows.try_into()?,
        cols: size.cols.try_into()?,
        pixel_height: size.pixel_height.try_into()?,
        pixel_width: size.pixel_width.try_into()?,
    })
}

struct MuxClipboard {
    pane_id: PaneId,
}

impl Clipboard for MuxClipboard {
    fn set_contents(
        &self,
        selection: ClipboardSelection,
        clipboard: Option<String>,
    ) -> anyhow::Result<()> {
        let mux =
            Mux::try_get().ok_or_else(|| anyhow::anyhow!("MuxClipboard::set_contents: no Mux?"))?;
        mux.notify(MuxNotification::AssignClipboard {
            pane_id: self.pane_id,
            selection,
            clipboard,
        });
        Ok(())
    }
}

struct MuxDownloader {}

impl wakterm_term::DownloadHandler for MuxDownloader {
    fn save_to_downloads(&self, name: Option<String>, data: Vec<u8>) {
        if let Some(mux) = Mux::try_get() {
            mux.notify(MuxNotification::SaveToDownloads {
                name,
                data: Arc::new(data),
            });
        }
    }
}

/// The tabs to size in the background, with the newest size for each.
#[derive(Default)]
struct TabSizeQueue {
    sizes: BTreeMap<TabId, TerminalSize>,
    /// Whether a drain is running.
    draining: bool,
    /// When the running drain started, and how many tabs it has sized.
    drain_started: Option<(Instant, usize)>,
}

/// Checks a resize of `tab` before any pane changes; see
/// `validate_resize_tab`. A zoomed tab may be sized by its zoomed pane alone.
fn validate_tab_resize(tab: &Tab, pane_sizes: &[(PaneId, TerminalSize)]) -> anyhow::Result<()> {
    let zoomed = tab.get_zoomed_pane().map(|pane| pane.pane_id());
    let tab_pane_ids = match (zoomed, pane_sizes) {
        (Some(zoomed), [(pane_id, _)]) if zoomed == *pane_id => std::iter::once(zoomed).collect(),
        _ => tab
            .iter_panes_ignoring_zoom()
            .iter()
            .map(|pane| pane.pane.pane_id())
            .collect::<HashSet<_>>(),
    };
    validate_resize_tab(tab.tab_id(), &tab_pane_ids, pane_sizes)
}

/// Checks that a resize sizes exactly the panes `tab_pane_ids`, each once,
/// each to a size a terminal can take.
pub fn validate_resize_tab(
    tab_id: TabId,
    tab_pane_ids: &HashSet<PaneId>,
    pane_sizes: &[(PaneId, TerminalSize)],
) -> anyhow::Result<()> {
    let requested = pane_sizes
        .iter()
        .map(|(pane_id, _)| *pane_id)
        .collect::<HashSet<_>>();
    if requested.len() != pane_sizes.len() || &requested != tab_pane_ids {
        anyhow::bail!(
            "resize_tab must size each pane of tab {tab_id} once: got {:?}, tab has {:?}",
            pane_sizes.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            tab_pane_ids
        );
    }
    let fits = |value: usize| (1..=usize::from(u16::MAX)).contains(&value);
    if let Some((pane_id, size)) = pane_sizes.iter().find(|(_, size)| {
        !fits(size.rows)
            || !fits(size.cols)
            || size.pixel_width > usize::from(u16::MAX)
            || size.pixel_height > usize::from(u16::MAX)
    }) {
        anyhow::bail!("resize_tab gave pane {pane_id} a size a terminal cannot take: {size:?}");
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::agent::AgentMetadata;
    use crate::client::{ClientId, ClientViewId};
    use crate::domain::{alloc_domain_id, Domain, DomainId, DomainState};
    use crate::pane::{alloc_pane_id, CachePolicy, ForEachPaneLogicalLine, Pane, WithPaneLines};
    use crate::renderable::{RenderableDimensions, StableCursorPosition};
    use anyhow::Error;
    use async_trait::async_trait;
    use chrono::{Datelike, TimeZone, Utc};
    use parking_lot::{MappedMutexGuard, Mutex};
    use procinfo::{LocalProcessInfo, LocalProcessStatus};
    use rangeset::RangeSet;
    use std::collections::HashMap;
    use std::ops::Range;
    use std::path::PathBuf;
    use tempfile::TempDir;
    use termwiz::surface::SequenceNo;
    use url::Url;
    use wakterm_term::color::ColorPalette;
    use wakterm_term::{KeyCode, KeyModifiers, Line, MouseEvent, StableRowIndex};

    /// Tests that change the environment hold this one lock, in every file of
    /// the crate, since they all run in one process. A test that fails while
    /// holding it must not fail every later one.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn a_detected_endchat_is_named_for_its_profile() {
        use crate::agent::AgentHarness;
        let name = |harness, cwd, cmd| Mux::detected_agent_name_base(&harness, cwd, cmd);
        assert_eq!(
            name(AgentHarness::Endchat, "/home/u", Some("endchat chat w3end")),
            "w3end_endchat"
        );
        assert_eq!(
            name(AgentHarness::Endchat, "/home/u", Some("endchat")),
            "main_endchat"
        );
        assert_eq!(
            name(
                AgentHarness::Endchat,
                "/code/w3sim",
                Some("endchat chat work/my-chat")
            ),
            "my_chat_endchat"
        );
        // Without its command, an endchat is named for its directory.
        assert_eq!(
            name(AgentHarness::Endchat, "/code/w3sim", None),
            "w3sim_endchat"
        );
        assert_eq!(
            name(
                AgentHarness::Claude,
                "/code/w3sim",
                Some("endchat chat w3end")
            ),
            "w3sim_claude"
        );
    }

    #[test]
    #[ignore]
    #[cfg(target_os = "linux")]
    fn bench_agent_infra_repeated_process_lookups() {
        let pid = std::process::id();
        let started = Instant::now();
        for _ in 0..200 {
            std::hint::black_box(
                procinfo::LocalProcessInfo::with_root_pid_cached(pid, Duration::from_secs(3600))
                    .unwrap(),
            );
        }
        eprintln!("BENCH_PROC_NS={}", started.elapsed().as_nanos());
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[ignore]
    fn bench_tab_resource_status_24_tabs() {
        const TAB_COUNT: usize = 24;
        const WARM_SAMPLES: usize = 100;
        const NAVIGATOR_REFRESHES: usize = 10_000;

        fn process_usage() -> (i64, i64, i64, i64, i64) {
            let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
            assert_eq!(
                unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
                0
            );
            let usage = unsafe { usage.assume_init() };
            let cpu_us = (usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) * 1_000_000
                + usage.ru_utime.tv_usec
                + usage.ru_stime.tv_usec;
            (
                cpu_us,
                usage.ru_nvcsw,
                usage.ru_nivcsw,
                usage.ru_minflt,
                usage.ru_majflt,
            )
        }

        fn process_rss_kib() -> u64 {
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            let pages = statm
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u64>()
                .unwrap();
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            pages * page_size as u64 / 1024
        }

        let size = TerminalSize {
            rows: 73,
            cols: 253,
            pixel_width: 2024,
            pixel_height: 1314,
            dpi: 96,
        };
        let mux = Mux::new(None);
        let domain_id = alloc_domain_id();
        let mut children = Vec::with_capacity(TAB_COUNT);
        let mut tab_ids = Vec::with_capacity(TAB_COUNT);
        for index in 0..TAB_COUNT {
            let child = std::process::Command::new("/usr/bin/sleep")
                .arg("infinity")
                .spawn()
                .unwrap();
            let tab = Arc::new(Tab::new(&size));
            let pane = FakePane::new_with_process_root(
                alloc_pane_id(),
                size,
                domain_id,
                &format!("harness-{}", index + 1),
                child.id(),
            );
            let pane: Arc<dyn Pane> = pane;
            tab.assign_pane(&pane);
            tab_ids.push(tab.tab_id());
            mux.add_tab_and_active_pane(&tab).unwrap();
            children.push(child);
        }

        thread::sleep(Duration::from_millis(310));
        mux.invalidate_tab_resource_status();
        let cold_rss_before = process_rss_kib();
        eprintln!("BENCH_TAB_RESOURCE_COLD_BEGIN");
        let cold_usage_before = process_usage();
        let started = Instant::now();
        let cold = mux.tab_resource_status();
        let cold_ns = started.elapsed().as_nanos();
        let cold_usage_after = process_usage();
        eprintln!("BENCH_TAB_RESOURCE_COLD_END");
        let cold_rss_after = process_rss_kib();
        assert_eq!(cold.tab_rss_bytes.len(), TAB_COUNT);

        eprintln!("BENCH_TAB_RESOURCE_WARM_BEGIN");
        let warm_usage_before = process_usage();
        let started = Instant::now();
        for _ in 0..WARM_SAMPLES {
            mux.invalidate_tab_resource_status();
            std::hint::black_box(mux.tab_resource_status());
        }
        let warm_ns = started.elapsed().as_nanos();
        let warm_usage_after = process_usage();
        eprintln!("BENCH_TAB_RESOURCE_WARM_END");

        eprintln!("BENCH_TAB_RESOURCE_PER_ROW_BEGIN");
        let started = Instant::now();
        for _ in 0..NAVIGATOR_REFRESHES {
            let rss = tab_ids
                .iter()
                .map(|tab_id| mux.approximate_tab_process_rss(*tab_id))
                .collect::<Vec<_>>();
            std::hint::black_box(rss);
        }
        let per_row_ns = started.elapsed().as_nanos();
        eprintln!("BENCH_TAB_RESOURCE_PER_ROW_END");

        eprintln!("BENCH_TAB_RESOURCE_ONE_SNAPSHOT_BEGIN");
        let started = Instant::now();
        for _ in 0..NAVIGATOR_REFRESHES {
            let snapshot = mux.tab_resource_status();
            let rss = tab_ids
                .iter()
                .map(|tab_id| snapshot.tab_rss_bytes.get(tab_id).copied())
                .collect::<Vec<_>>();
            std::hint::black_box(rss);
        }
        let one_snapshot_ns = started.elapsed().as_nanos();
        eprintln!("BENCH_TAB_RESOURCE_ONE_SNAPSHOT_END");

        for child in &mut children {
            let _ = child.kill();
            let _ = child.wait();
        }
        eprintln!(
            "BENCH_TAB_RESOURCE_COLD_NS={cold_ns} WARM_NS={warm_ns} WARM_SAMPLES={WARM_SAMPLES} \
             PER_ROW_NS={per_row_ns} ONE_SNAPSHOT_NS={one_snapshot_ns} \
             NAVIGATOR_REFRESHES={NAVIGATOR_REFRESHES} TABS={TAB_COUNT} \
             COLD_CPU_US={} COLD_VOL_CTX={} COLD_INVOL_CTX={} COLD_MINOR={} COLD_MAJOR={} \
             COLD_RSS_DELTA_KIB={} WARM_CPU_US={} WARM_VOL_CTX={} WARM_INVOL_CTX={} \
             WARM_MINOR={} WARM_MAJOR={} ",
            cold_usage_after.0 - cold_usage_before.0,
            cold_usage_after.1 - cold_usage_before.1,
            cold_usage_after.2 - cold_usage_before.2,
            cold_usage_after.3 - cold_usage_before.3,
            cold_usage_after.4 - cold_usage_before.4,
            cold_rss_after.saturating_sub(cold_rss_before),
            warm_usage_after.0 - warm_usage_before.0,
            warm_usage_after.1 - warm_usage_before.1,
            warm_usage_after.2 - warm_usage_before.2,
            warm_usage_after.3 - warm_usage_before.3,
            warm_usage_after.4 - warm_usage_before.4,
        );
    }

    #[test]
    #[ignore]
    fn bench_agent_infra_duplicate_artifact_bursts() {
        let path = PathBuf::from("/tmp/wakterm-artifact-burst/session.jsonl");
        let started = Instant::now();
        let mut retained = 0usize;
        for _ in 0..100 {
            let pending = Arc::new(Mutex::new(PendingAgentArtifactEvents::default()));
            let (tx, rx) = mpsc::sync_channel::<()>(1);
            for _ in 0..10_000 {
                pending.lock().record(vec![path.clone()]);
                let _ = tx.try_send(());
            }
            rx.recv().unwrap();
            let (paths, refresh_all) = pending.lock().take();
            assert!(!refresh_all);
            retained += paths.len();
        }
        eprintln!(
            "BENCH_BURST_NS={} RETAINED={}",
            started.elapsed().as_nanos(),
            retained
        );
    }

    #[test]
    #[ignore]
    fn bench_agent_infra_confirmed_artifact_routing() {
        let root = Path::new("/tmp/wakterm-artifact-routing");
        let pane_ids = (0..24).map(|_| alloc_pane_id()).collect::<Vec<_>>();
        let mut watcher = artifact_watcher_for_routing_test(root, &pane_ids);
        for (index, pane_id) in pane_ids.iter().enumerate() {
            let session = root.join(format!("session-{index}.jsonl"));
            watcher.set_confirmed_artifact(*pane_id, &AgentHarness::Codex, session.to_str());
        }
        let event = vec![root.join("session-7.jsonl")];
        let started = Instant::now();
        let mut candidates = 0usize;
        for _ in 0..100_000 {
            candidates += watcher.matching_panes(&event).len();
        }
        eprintln!(
            "BENCH_ROUTE_NS={} CANDIDATES={}",
            started.elapsed().as_nanos(),
            candidates
        );
    }

    #[test]
    fn artifact_event_burst_coalesces_duplicate_paths() {
        let path = PathBuf::from("/tmp/wakterm-artifact-burst/session.jsonl");
        let mut pending = PendingAgentArtifactEvents::default();
        for _ in 0..10_000 {
            pending.record(vec![path.clone()]);
        }

        assert_eq!(pending.paths.len(), 1);
        assert!(!pending.refresh_all);
        let (paths, refresh_all) = pending.take();
        assert_eq!(paths, vec![path]);
        assert!(!refresh_all);
        assert!(pending.paths.is_empty());
    }

    #[test]
    fn artifact_event_distinct_path_overflow_is_bounded_and_refreshes_all() {
        let mut pending = PendingAgentArtifactEvents::default();
        pending.record(
            (0..=AGENT_ARTIFACT_DIRTY_PATH_LIMIT)
                .map(|index| PathBuf::from(format!("/tmp/wakterm-artifact-burst/{index}")))
                .collect(),
        );

        assert!(pending.paths.is_empty());
        assert!(pending.refresh_all);
        pending.record(vec![PathBuf::from("/tmp/ignored-after-overflow")]);
        assert!(pending.paths.is_empty());
        let (paths, refresh_all) = pending.take();
        assert!(paths.is_empty());
        assert!(refresh_all);
    }

    fn artifact_watcher_for_routing_test(
        root: &Path,
        pane_ids: &[PaneId],
    ) -> AgentArtifactWatcherState {
        AgentArtifactWatcherState {
            discovery: None,
            confirmed: None,
            roots_by_pane: pane_ids
                .iter()
                .map(|pane_id| (*pane_id, vec![root.to_path_buf()]))
                .collect(),
            discovery_panes_by_root: HashMap::from([(
                root.to_path_buf(),
                pane_ids.iter().copied().collect(),
            )]),
            artifact_paths_by_pane: HashMap::new(),
            panes_by_artifact_path: HashMap::new(),
            panes_by_artifact_dir: HashMap::new(),
        }
    }

    #[test]
    fn confirmed_artifact_path_routes_one_of_many_panes() {
        let root = Path::new("/tmp/wakterm-artifact-routing");
        let pane_ids = (0..24).map(|_| alloc_pane_id()).collect::<Vec<_>>();
        let mut watcher = artifact_watcher_for_routing_test(root, &pane_ids);
        for (index, pane_id) in pane_ids.iter().enumerate() {
            let session = root.join(format!("session-{index}.jsonl"));
            watcher.set_confirmed_artifact(*pane_id, &AgentHarness::Codex, session.to_str());
        }

        assert_eq!(
            watcher.matching_panes(&[root.join("session-7.jsonl")]),
            vec![pane_ids[7]],
        );
    }

    #[test]
    fn unconfirmed_artifacts_use_broad_discovery_routing() {
        let root = Path::new("/tmp/wakterm-artifact-discovery-routing");
        let confirmed = alloc_pane_id();
        let unconfirmed = alloc_pane_id();
        let mut watcher = artifact_watcher_for_routing_test(root, &[confirmed, unconfirmed]);
        watcher.set_confirmed_artifact(
            confirmed,
            &AgentHarness::Claude,
            root.join("confirmed.jsonl").to_str(),
        );

        assert_eq!(
            watcher.matching_panes(&[root.join("new-session.jsonl")]),
            vec![unconfirmed],
        );

        watcher.set_confirmed_artifact(confirmed, &AgentHarness::Claude, None);
        assert_eq!(
            watcher.matching_panes(&[root.join("new-session.jsonl")]),
            vec![confirmed, unconfirmed],
        );
    }

    #[test]
    fn consecutive_artifact_batches_retain_the_confirmed_pane() {
        let root = Path::new("/tmp/wakterm-artifact-consecutive-routing");
        let pane_id = alloc_pane_id();
        let session = root.join("session.jsonl");
        let mut watcher = artifact_watcher_for_routing_test(root, &[pane_id]);
        watcher.set_confirmed_artifact(pane_id, &AgentHarness::Codex, session.to_str());

        assert_eq!(
            watcher.matching_panes(std::slice::from_ref(&session)),
            vec![pane_id]
        );
        assert_eq!(
            watcher.matching_panes(std::slice::from_ref(&session)),
            vec![pane_id]
        );
    }

    #[test]
    fn artifact_directory_event_preserves_prefix_routing() {
        let root = Path::new("/tmp/wakterm-artifact-prefix-routing");
        let confirmed = alloc_pane_id();
        let unconfirmed = alloc_pane_id();
        let mut watcher = artifact_watcher_for_routing_test(root, &[confirmed, unconfirmed]);
        watcher.set_confirmed_artifact(
            confirmed,
            &AgentHarness::Codex,
            root.join("confirmed.jsonl").to_str(),
        );

        assert_eq!(
            watcher.matching_panes(&[root.to_path_buf()]),
            vec![confirmed, unconfirmed],
        );
    }

    /// An artifact watcher whose OS watchers report to `tx`, or None where
    /// the platform has none.
    fn artifact_watcher_reporting_to(
        tx: mpsc::Sender<notify::Result<notify::Event>>,
    ) -> Option<AgentArtifactWatcherState> {
        let start = || {
            let tx = tx.clone();
            notify::recommended_watcher(move |event| {
                let _ = tx.send(event);
            })
            .ok()
            .map(|watcher| ArtifactWatches::spawn(watcher, "test"))
        };
        let mut watcher = AgentArtifactWatcherState::new();
        watcher.discovery = Some(start()?);
        watcher.confirmed = Some(start()?);
        Some(watcher)
    }

    #[test]
    fn removing_a_root_keeps_nested_roots_watched() {
        let temp = TempDir::new().unwrap();
        let outer = temp.path().canonicalize().unwrap();
        let inner = outer.join("project");
        std::fs::create_dir_all(&inner).unwrap();
        let (tx, rx) = mpsc::channel();
        let Some(mut watcher) = artifact_watcher_reporting_to(tx) else {
            return;
        };
        fn watch(watcher: &mut AgentArtifactWatcherState, pane_id: PaneId, root: &Path) {
            watcher
                .roots_by_pane
                .insert(pane_id, vec![root.to_path_buf()]);
            watcher.enter_discovery(pane_id);
            watcher.discovery.as_ref().unwrap().flush();
        }
        let (pane_inner, pane_outer) = (alloc_pane_id(), alloc_pane_id());
        watch(&mut watcher, pane_inner, &inner);
        watch(&mut watcher, pane_outer, &outer);
        let sees_write = |watcher: &AgentArtifactWatcherState, dir: &Path| {
            watcher.discovery.as_ref().unwrap().flush();
            while rx.try_recv().is_ok() {}
            std::fs::write(dir.join("session.jsonl"), "{}\n").unwrap();
            rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok()
        };

        // Removing the outer root keeps the inner root's events.
        watcher.unwatch_pane(pane_outer);
        assert!(sees_write(&watcher, &inner));

        // Removing a nested root keeps the outer root's events inside it.
        watch(&mut watcher, pane_outer, &outer);
        watcher.unwatch_pane(pane_inner);
        assert!(sees_write(&watcher, &inner));
    }

    #[test]
    fn final_pane_removes_shared_artifact_watch() {
        let root = PathBuf::from("/tmp/wakterm-artifact-shared-root");
        let pane_a = alloc_pane_id();
        let pane_b = alloc_pane_id();
        let mut watcher = artifact_watcher_for_routing_test(&root, &[]);
        watcher.discovery_panes_by_root.clear();
        for pane_id in [pane_a, pane_b] {
            watcher.roots_by_pane.insert(pane_id, vec![root.clone()]);
            watcher.enter_discovery(pane_id);
        }

        watcher.unwatch_pane(pane_a);
        assert_eq!(
            watcher.discovery_panes_by_root.get(&root),
            Some(&HashSet::from([pane_b]))
        );

        watcher.unwatch_pane(pane_b);
        assert!(watcher.discovery_panes_by_root.is_empty());
        assert!(watcher.roots_by_pane.is_empty());
    }

    #[test]
    fn a_confirmed_session_is_watched_alone_and_leaves_discovery() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let sessions = root.join("project");
        let elsewhere = root.join("other-project");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let session = sessions.join("session.jsonl");
        std::fs::write(&session, "").unwrap();
        let (tx, rx) = mpsc::channel();
        let Some(mut watcher) = artifact_watcher_reporting_to(tx) else {
            return;
        };
        let pane_id = alloc_pane_id();
        watcher.roots_by_pane.insert(pane_id, vec![root.clone()]);
        watcher.enter_discovery(pane_id);
        assert!(watcher.discovery_panes_by_root.contains_key(&root));

        // Once its session is confirmed, the pane needs no discovery, so
        // the root is no longer watched, and the session's directory is.
        watcher.set_confirmed_artifact(pane_id, &AgentHarness::Claude, session.to_str());
        assert!(watcher.discovery_panes_by_root.is_empty());
        assert_eq!(
            watcher.panes_by_artifact_dir.get(&sessions),
            Some(&HashSet::from([pane_id]))
        );
        // Whether a write to `path` is reported within `wait`. Watchers can
        // batch events and report other paths first, as macOS's does, so
        // every event in the window is looked at.
        let reports = |path: &Path, wait: std::time::Duration| {
            watcher.discovery.as_ref().unwrap().flush();
            watcher.confirmed.as_ref().unwrap().flush();
            while rx.try_recv().is_ok() {}
            std::fs::write(path, "{}\n").unwrap();
            let reported = |event: &notify::Event| {
                event.paths.iter().any(|reported| {
                    reported == path
                        || reported.canonicalize().ok().as_deref()
                            == path.canonicalize().ok().as_deref()
                })
            };
            let deadline = std::time::Instant::now() + wait;
            while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
                match rx.recv_timeout(left) {
                    Ok(Ok(event)) if reported(&event) => return true,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            false
        };
        assert!(reports(&session, std::time::Duration::from_secs(5)));
        assert!(!reports(
            &elsewhere.join("session.jsonl"),
            std::time::Duration::from_millis(1500)
        ));

        // A session no longer confirmed sends the pane back to discovery.
        watcher.set_confirmed_artifact(pane_id, &AgentHarness::Claude, None);
        assert!(watcher.panes_by_artifact_dir.is_empty());
        assert!(watcher.discovery_panes_by_root.contains_key(&root));
    }

    #[test]
    fn shared_database_artifact_routes_every_confirmed_session() {
        let root = Path::new("/tmp/wakterm-artifact-shared-routing");
        let db_path = root.join("opencode.db");
        let pane_a = alloc_pane_id();
        let pane_b = alloc_pane_id();
        let mut watcher = artifact_watcher_for_routing_test(root, &[pane_a, pane_b]);
        for (pane_id, session_id) in [(pane_a, "session-a"), (pane_b, "session-b")] {
            watcher.set_confirmed_artifact(
                pane_id,
                &AgentHarness::Opencode,
                Some(
                    format!(
                        "opencode://session?db={}&id={session_id}",
                        db_path.display()
                    )
                    .as_str(),
                ),
            );
        }

        assert_eq!(
            watcher.matching_panes(&[PathBuf::from(format!("{}-wal", db_path.display()))]),
            vec![pane_a, pane_b]
        );
    }

    #[test]
    fn tab_resource_status_reuses_one_sample_until_invalidated() {
        let mux = Mux::new(None);
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 640,
            pixel_height: 480,
            dpi: 96,
        };
        let tab = Arc::new(Tab::new(&size));
        let (pane, calls) = FakePane::new_detected_counted(
            alloc_pane_id(),
            size,
            alloc_domain_id(),
            "status-cache",
            "/tmp/status-cache",
            "codex",
            &["codex"],
        );
        let pane: Arc<dyn Pane> = pane;
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();

        let first = mux.tab_resource_status();
        let second = mux.tab_resource_status();
        assert_eq!(first, second);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        mux.invalidate_tab_resource_status();
        let third = mux.tab_resource_status();
        assert!(third.sampled_at_ms >= second.sampled_at_ms);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// The title of a fake pane whose screen shows a Claude draft.
    const CLAUDE_DRAFT_TITLE: &str = "claude draft";
    const CLAUDE_EMPTY_BOX_TITLE: &str = "claude empty box";
    /// A Claude pane whose input box shows the same text with the caret
    /// before it, so that nothing is typed there.
    const CLAUDE_STALE_BOX_TITLE: &str = "claude stale box";
    /// A Claude pane whose input box shows `FAKE_BOX_TEXT` until Ctrl+U is
    /// the last key written.
    const CLAUDE_LIVE_BOX_TITLE: &str = "claude live box";
    /// A Grok pane whose input box does the same, and whose transcript has
    /// the keyboard until Space is written.
    const GROK_LIVE_BOX_TITLE: &str = "grok live box";
    static FAKE_BOX_TEXT: Mutex<String> = parking_lot::const_mutex(String::new());
    /// The title of a fake pane whose screen shows text in Codex's composer.
    const CODEX_COMPOSER_TITLE: &str = "codex composer";
    /// Fake pane titles that show agy's empty input box, with and without
    /// the footer of a running turn.
    const AGY_IDLE_TITLE: &str = "agy idle";
    const AGY_QUOTA_TITLE: &str = "agy out of quota";
    const AGY_WORKING_TITLE: &str = "agy working";
    /// A running turn with a message queued into it, whose hint replaces
    /// "esc to cancel".
    const AGY_QUEUED_TITLE: &str = "agy queued";
    /// agy's feedback survey after a quota error ended the turn.
    const AGY_SURVEY_TITLE: &str = "agy survey";
    /// A fresh OpenCode tab showing its placeholder, and one with text
    /// typed into its box.
    const OPENCODE_FRESH_TITLE: &str = "opencode fresh";
    const OPENCODE_TYPED_TITLE: &str = "opencode typed";
    /// Devin's empty input box with its placeholder between turns and
    /// during one.
    const DEVIN_IDLE_TITLE: &str = "devin idle";
    /// A pane with this title shows FAKE_BOX_TEXT as its whole screen.
    const DEVIN_SCREEN_TITLE: &str = "devin screen";
    const DEVIN_WORKING_TITLE: &str = "devin working";
    /// Grok during a turn: waiting for a permission, and with its empty box
    /// on screen while its transcript has the keyboard.
    const GROK_BLOCKED_TITLE: &str = "\u{26a0} Action required - Run it - grok";
    const GROK_WORKING_TITLE: &str = "\u{2834} - Run it - grok";
    /// What fake panes were written, in order, for tests that hold the mux
    /// test lock.
    static FAKE_PANE_WRITES: Mutex<Vec<u8>> = parking_lot::const_mutex(Vec::new());
    /// What a fake pane's program reports of itself with OSC 7501.
    static FAKE_PANE_STATUS: Mutex<Option<(PaneId, wakterm_term::program_status::ProgramStatus)>> =
        Mutex::new(None);

    struct FakePane {
        id: PaneId,
        size: Mutex<TerminalSize>,
        domain_id: DomainId,
        title: String,
        cwd: Option<Url>,
        foreground_process_name: Option<String>,
        foreground_process_info: Option<LocalProcessInfo>,
        #[cfg(target_os = "linux")]
        foreground_process_root_pid: Option<u32>,
        foreground_process_info_calls: Option<Arc<AtomicUsize>>,
        submitted_prompts: Option<Mutex<Vec<(String, bool)>>>,
    }

    impl FakePane {
        fn test_file_url(path: &str) -> Url {
            Url::parse(&format!("file://test-host{path}")).unwrap()
        }

        fn new(id: PaneId, size: TerminalSize, domain_id: DomainId) -> Arc<dyn Pane> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                domain_id,
                title: String::new(),
                cwd: None,
                foreground_process_name: None,
                foreground_process_info: None,
                #[cfg(target_os = "linux")]
                foreground_process_root_pid: None,
                foreground_process_info_calls: None,
                submitted_prompts: None,
            })
        }

        fn new_detected(
            id: PaneId,
            size: TerminalSize,
            domain_id: DomainId,
            title: &str,
            cwd: &str,
            foreground_process_name: &str,
            argv: &[&str],
        ) -> Arc<dyn Pane> {
            Self::new_detected_as(
                id,
                size,
                domain_id,
                title,
                cwd,
                foreground_process_name,
                argv,
                (1, 1),
            )
        }

        /// A detected pane whose program is this test process, which can
        /// hold a session file open as the program would.
        fn new_detected_in_this_process(
            id: PaneId,
            size: TerminalSize,
            domain_id: DomainId,
            title: &str,
            cwd: &str,
            foreground_process_name: &str,
            argv: &[&str],
        ) -> Arc<dyn Pane> {
            Self::new_detected_as(
                id,
                size,
                domain_id,
                title,
                cwd,
                foreground_process_name,
                argv,
                this_process(),
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn new_detected_as(
            id: PaneId,
            size: TerminalSize,
            domain_id: DomainId,
            title: &str,
            cwd: &str,
            foreground_process_name: &str,
            argv: &[&str],
            (pid, start_time): (u32, u64),
        ) -> Arc<dyn Pane> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                domain_id,
                title: title.to_string(),
                cwd: Some(Self::test_file_url(cwd)),
                foreground_process_name: Some(foreground_process_name.to_string()),
                foreground_process_info: Some(LocalProcessInfo {
                    pid,
                    ppid: 0,
                    #[cfg(unix)]
                    process_group: 1,
                    #[cfg(unix)]
                    controlling_tty: Some(1),
                    name: PathBuf::from(foreground_process_name)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(foreground_process_name)
                        .to_string(),
                    executable: PathBuf::from(foreground_process_name),
                    argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
                    cwd: PathBuf::from(cwd),
                    status: LocalProcessStatus::Run,
                    start_time,
                    #[cfg(windows)]
                    console: 1,
                    children: HashMap::new(),
                }),
                #[cfg(target_os = "linux")]
                foreground_process_root_pid: None,
                foreground_process_info_calls: None,
                submitted_prompts: None,
            })
        }

        fn new_detected_counted(
            id: PaneId,
            size: TerminalSize,
            domain_id: DomainId,
            title: &str,
            cwd: &str,
            foreground_process_name: &str,
            argv: &[&str],
        ) -> (Arc<Self>, Arc<AtomicUsize>) {
            let foreground_process_info_calls = Arc::new(AtomicUsize::new(0));
            let pane = Arc::new(Self {
                id,
                size: Mutex::new(size),
                domain_id,
                title: title.to_string(),
                cwd: Some(Self::test_file_url(cwd)),
                foreground_process_name: Some(foreground_process_name.to_string()),
                foreground_process_info: Some(LocalProcessInfo {
                    pid: 1,
                    ppid: 0,
                    #[cfg(unix)]
                    process_group: 1,
                    #[cfg(unix)]
                    controlling_tty: Some(1),
                    name: PathBuf::from(foreground_process_name)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(foreground_process_name)
                        .to_string(),
                    executable: PathBuf::from(foreground_process_name),
                    argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
                    cwd: PathBuf::from(cwd),
                    status: LocalProcessStatus::Run,
                    start_time: 1,
                    #[cfg(windows)]
                    console: 1,
                    children: HashMap::new(),
                }),
                #[cfg(target_os = "linux")]
                foreground_process_root_pid: None,
                foreground_process_info_calls: Some(foreground_process_info_calls.clone()),
                submitted_prompts: None,
            });
            (pane, foreground_process_info_calls)
        }

        fn new_title_only(
            id: PaneId,
            size: TerminalSize,
            domain_id: DomainId,
            title: &str,
            cwd: &str,
        ) -> Arc<Self> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                domain_id,
                title: title.to_string(),
                cwd: Some(Self::test_file_url(cwd)),
                foreground_process_name: None,
                foreground_process_info: None,
                #[cfg(target_os = "linux")]
                foreground_process_root_pid: None,
                foreground_process_info_calls: None,
                submitted_prompts: None,
            })
        }

        fn new_detected_with_url(
            id: PaneId,
            size: TerminalSize,
            domain_id: DomainId,
            title: &str,
            cwd_url: &str,
            foreground_process_name: &str,
            argv: &[&str],
        ) -> Arc<dyn Pane> {
            let cwd_path = Url::parse(cwd_url)
                .ok()
                .map(|url| url.path().to_string())
                .unwrap_or_default();
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                domain_id,
                title: title.to_string(),
                cwd: Some(Url::parse(cwd_url).unwrap()),
                foreground_process_name: Some(foreground_process_name.to_string()),
                foreground_process_info: Some(LocalProcessInfo {
                    pid: 1,
                    ppid: 0,
                    #[cfg(unix)]
                    process_group: 1,
                    #[cfg(unix)]
                    controlling_tty: Some(1),
                    name: PathBuf::from(foreground_process_name)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(foreground_process_name)
                        .to_string(),
                    executable: PathBuf::from(foreground_process_name),
                    argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
                    cwd: PathBuf::from(cwd_path),
                    status: LocalProcessStatus::Run,
                    start_time: 1,
                    #[cfg(windows)]
                    console: 1,
                    children: HashMap::new(),
                }),
                #[cfg(target_os = "linux")]
                foreground_process_root_pid: None,
                foreground_process_info_calls: None,
                submitted_prompts: None,
            })
        }

        #[cfg(target_os = "linux")]
        fn new_with_process_root(
            id: PaneId,
            size: TerminalSize,
            domain_id: DomainId,
            title: &str,
            root_pid: u32,
        ) -> Arc<Self> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                domain_id,
                title: title.to_string(),
                cwd: None,
                foreground_process_name: Some("sleep".to_string()),
                foreground_process_info: None,
                foreground_process_root_pid: Some(root_pid),
                foreground_process_info_calls: None,
                submitted_prompts: None,
            })
        }
    }

    impl Pane for FakePane {
        fn pane_id(&self) -> PaneId {
            self.id
        }

        fn program_status(&self) -> Option<wakterm_term::program_status::ProgramStatus> {
            FAKE_PANE_STATUS
                .lock()
                .as_ref()
                .filter(|(pane_id, _)| *pane_id == self.id)
                .map(|(_, status)| status.clone())
        }

        fn get_cursor_position(&self) -> StableCursorPosition {
            // Claude's caret is after the typed draft, or at the start of a
            // box with nothing typed.
            let x = match self.title.as_str() {
                CLAUDE_DRAFT_TITLE => 16,
                CLAUDE_STALE_BOX_TITLE => 2,
                _ => 0,
            };
            StableCursorPosition {
                x,
                y: 1,
                ..Default::default()
            }
        }

        fn get_current_seqno(&self) -> SequenceNo {
            unimplemented!();
        }

        fn get_changed_since(
            &self,
            _lines: Range<StableRowIndex>,
            _seqno: SequenceNo,
        ) -> RangeSet<StableRowIndex> {
            unimplemented!();
        }

        fn get_lines(&self, lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
            let line = |text: &str| Line::from_text(text, &Default::default(), 0, None);
            // A pane with this title shows a draft in Claude's input box.
            if self.title == CLAUDE_DRAFT_TITLE || self.title == CLAUDE_STALE_BOX_TITLE {
                let rule = "\u{2500}".repeat(8);
                return (
                    lines.start,
                    vec![
                        line(&rule),
                        line("\u{276f}\u{a0}half a thought"),
                        line(&rule),
                    ],
                );
            }
            if self.title == AGY_QUOTA_TITLE {
                let menu = include_str!("harness/agy/fixtures/agy-1.6.1-quota-menu.txt");
                return (lines.start, menu.lines().map(line).collect());
            }
            if self.title == CLAUDE_LIVE_BOX_TITLE {
                let rule = "\u{2500}".repeat(8);
                let cleared = FAKE_PANE_WRITES.lock().last() == Some(&0x15);
                let text = FAKE_BOX_TEXT.lock().clone();
                let text = if cleared { "" } else { text.as_str() };
                let mut shown = vec![line(&rule)];
                shown.extend(format!("\u{276f}\u{a0}{text}").lines().map(line));
                shown.push(line(&rule));
                return (lines.start, shown);
            }
            if self.title == GROK_LIVE_BOX_TITLE {
                let writes = FAKE_PANE_WRITES.lock().clone();
                let text = FAKE_BOX_TEXT.lock().clone();
                let cleared = writes.last() == Some(&0x15);
                let text = if cleared { "" } else { text.as_str() };
                let rule = "\u{2500}".repeat(40);
                let mut shown = vec![line(&format!("\u{256d}{rule}\u{256e}"))];
                for (row, text) in text.split('\n').enumerate() {
                    let mark = if row == 0 { '\u{276f}' } else { ' ' };
                    shown.push(line(&format!("\u{2502} {mark} {text:<37}\u{2502}")));
                }
                shown.push(line(&format!("\u{2570}{rule}\u{256f}")));
                shown.push(line(if writes.contains(&b' ') {
                    "Shift+Tab:mode"
                } else {
                    "Space:prompt"
                }));
                return (lines.start, shown);
            }
            if self.title == CLAUDE_EMPTY_BOX_TITLE {
                let rule = "\u{2500}".repeat(8);
                return (
                    lines.start,
                    vec![line(&rule), line("\u{276f}\u{a0}"), line(&rule)],
                );
            }
            if self.title == DEVIN_SCREEN_TITLE {
                let text = FAKE_BOX_TEXT.lock().clone();
                return (lines.start, text.lines().map(line).collect());
            }
            if self.title == DEVIN_IDLE_TITLE || self.title == DEVIN_WORKING_TITLE {
                let rule = "\u{2500}".repeat(8);
                let placeholder = if self.title == DEVIN_WORKING_TITLE {
                    "\u{276d} Guide Devin while it works"
                } else {
                    "\u{276d} Ask Devin to build features, fix bugs, or work on your code"
                };
                return (
                    lines.start,
                    vec![
                        line(" \u{2731} Canceled. What should Devin do?"),
                        line(&rule),
                        line(placeholder),
                        line(&rule),
                        line("SWE-2 High"),
                    ],
                );
            }
            if self.title == GROK_BLOCKED_TITLE {
                return (
                    lines.start,
                    vec![
                        line("  \u{2503}  2 (\u{25cf}) Yes, proceed"),
                        line("  \u{2503}  3 (\u{25cb}) No, reject (type to add feedback)"),
                        line("  2/3:select  \u{2502}  Ctrl+c:cancel  \u{2502}  Esc:scrollback"),
                    ],
                );
            }
            if self.title == GROK_WORKING_TITLE {
                return (
                    lines.start,
                    vec![
                        line(" \u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}"),
                        line(" \u{2502} \u{276f} Build anything \u{2502}"),
                        line(" \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} Grok 4.7 \u{256f}"),
                        line(" Space:prompt  \u{2502}  Ctrl+c:cancel"),
                    ],
                );
            }
            if self.title == AGY_SURVEY_TITLE {
                return (
                    lines.start,
                    vec![
                        line("\u{26a0} Individual quota reached. Resets in 17h8m17s."),
                        line(" How's the CLI experience so far? Help us improve:"),
                        line(" [1] Good  [2] Fine  [3] Bad  [0] Skip"),
                        line(""),
                        line("? for shortcuts"),
                    ],
                );
            }
            if [AGY_IDLE_TITLE, AGY_WORKING_TITLE, AGY_QUEUED_TITLE].contains(&self.title.as_str())
            {
                let rule = "\u{2500}".repeat(8);
                let footer = match self.title.as_str() {
                    AGY_WORKING_TITLE => "esc to cancel",
                    AGY_QUEUED_TITLE => "  Press \u{2191} to edit queued messages",
                    _ => "? for shortcuts",
                };
                return (
                    lines.start,
                    vec![
                        line("\u{26a0} Individual quota reached. Resets in 26m22s."),
                        line(&rule),
                        line(">"),
                        line(&rule),
                        line(footer),
                    ],
                );
            }
            if self.title == OPENCODE_FRESH_TITLE || self.title == OPENCODE_TYPED_TITLE {
                let typed = if self.title == OPENCODE_TYPED_TITLE {
                    "  \u{2503}  half a thought"
                } else {
                    "  \u{2503}  Ask anything\u{2026} \"Fix a TODO in the codebase\""
                };
                return (
                    lines.start,
                    vec![
                        line("  \u{2503}"),
                        line(typed),
                        line("  \u{2503}  Build auto DeepSeek V4.1 Flash"),
                        line("  \u{2579}\u{2580}\u{2580}\u{2580}"),
                        line("   /code/gta6"),
                    ],
                );
            }
            if self.title == CODEX_COMPOSER_TITLE {
                return (
                    lines.start,
                    vec![line("\u{203a} source locally any newfound literature")],
                );
            }
            // An empty Codex input box, which admission requires of a Codex
            // pane, and no Claude input box.
            (lines.start, vec![line("\u{203a} ")])
        }

        fn with_lines_mut(
            &self,
            _lines: Range<StableRowIndex>,
            _with_lines: &mut dyn WithPaneLines,
        ) {
            unimplemented!();
        }

        fn for_each_logical_line_in_stable_range_mut(
            &self,
            _lines: Range<StableRowIndex>,
            _for_line: &mut dyn ForEachPaneLogicalLine,
        ) {
            unimplemented!();
        }

        fn get_logical_lines(
            &self,
            _lines: Range<StableRowIndex>,
        ) -> Vec<crate::pane::LogicalLine> {
            unimplemented!();
        }

        fn get_dimensions(&self) -> RenderableDimensions {
            let size = self.size.lock();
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

        fn supports_atomic_prompt_submission(&self) -> bool {
            self.submitted_prompts.is_some()
        }

        fn send_text_and_submit(&self, text: &str, paste: bool) -> anyhow::Result<()> {
            self.send_prompt(text, paste)
        }

        fn send_prompt(&self, text: &str, paste: bool) -> anyhow::Result<()> {
            self.submitted_prompts
                .as_ref()
                .context("test pane does not support atomic submission")?
                .lock()
                .push((text.to_string(), paste));
            Ok(())
        }

        fn reader(&self) -> anyhow::Result<Option<Box<dyn std::io::Read + Send>>> {
            Ok(None)
        }

        fn writer(&self) -> MappedMutexGuard<'_, dyn std::io::Write> {
            parking_lot::MutexGuard::map(FAKE_PANE_WRITES.lock(), |written| {
                written as &mut dyn std::io::Write
            })
        }

        fn resize(&self, size: TerminalSize) -> anyhow::Result<()> {
            *self.size.lock() = size;
            Ok(())
        }

        fn key_down(&self, _key: KeyCode, _mods: KeyModifiers) -> anyhow::Result<()> {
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
            unimplemented!()
        }

        fn domain_id(&self) -> DomainId {
            self.domain_id
        }

        fn is_mouse_grabbed(&self) -> bool {
            false
        }

        fn is_alt_screen_active(&self) -> bool {
            false
        }

        fn get_current_working_dir(&self, _policy: CachePolicy) -> Option<Url> {
            self.cwd.clone()
        }

        fn get_foreground_process_name(&self, _policy: CachePolicy) -> Option<String> {
            self.foreground_process_name.clone()
        }

        fn get_foreground_process_info(&self, _policy: CachePolicy) -> Option<LocalProcessInfo> {
            if let Some(calls) = &self.foreground_process_info_calls {
                calls.fetch_add(1, Ordering::SeqCst);
            }
            #[cfg(target_os = "linux")]
            if let Some(pid) = self.foreground_process_root_pid {
                return LocalProcessInfo::with_root_pid_cached(pid, Duration::from_millis(300));
            }
            self.foreground_process_info.clone()
        }
    }

    struct FakeDomain {
        id: DomainId,
        last_spawn_size: Mutex<Option<TerminalSize>>,
    }

    impl FakeDomain {
        fn new() -> Self {
            Self {
                id: alloc_domain_id(),
                last_spawn_size: Mutex::new(None),
            }
        }
    }

    #[async_trait(?Send)]
    impl Domain for FakeDomain {
        async fn spawn_pane(
            &self,
            size: TerminalSize,
            _command: Option<CommandBuilder>,
            _command_dir: Option<String>,
        ) -> anyhow::Result<Arc<dyn Pane>> {
            self.last_spawn_size.lock().replace(size);
            Ok(FakePane::new(alloc_pane_id(), size, self.id))
        }

        fn detachable(&self) -> bool {
            false
        }

        fn domain_id(&self) -> DomainId {
            self.id
        }

        fn domain_name(&self) -> &str {
            "fake"
        }

        async fn attach(&self, _window_id: Option<WindowId>) -> anyhow::Result<()> {
            Ok(())
        }

        fn detach(&self) -> Result<(), Error> {
            Ok(())
        }

        fn state(&self) -> DomainState {
            DomainState::Attached
        }
    }

    fn register_test_client(mux: &Arc<Mux>, view_name: &str) -> (Arc<ClientId>, Arc<ClientViewId>) {
        let client_id = Arc::new(ClientId::new());
        let view_id = Arc::new(ClientViewId(view_name.to_string()));
        mux.register_client(client_id.clone(), view_id.clone());
        (client_id, view_id)
    }

    #[test]
    fn notification_subscriber_is_removed_after_first_false_result() {
        let mux = Mux::new(None);
        let calls = Arc::new(AtomicUsize::new(0));
        let subscriber_calls = Arc::clone(&calls);
        mux.subscribe(move |_| {
            subscriber_calls.fetch_add(1, Ordering::SeqCst);
            false
        });

        mux.notify(MuxNotification::Empty);
        mux.notify(MuxNotification::Empty);

        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn register_client_bootstraps_existing_session_view_state() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 40,
            cols: 120,
            pixel_width: 1200,
            pixel_height: 800,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);

        let tab_a = Arc::new(Tab::new(&size));
        let pane_a = FakePane::new(10, size, domain.id);
        tab_a.assign_pane(&pane_a);
        mux.add_tab_and_active_pane(&tab_a).unwrap();
        mux.add_tab_to_window(&tab_a, window_id).unwrap();

        let tab_b = Arc::new(Tab::new(&size));
        let pane_b = FakePane::new(11, size, domain.id);
        tab_b.assign_pane(&pane_b);
        mux.add_tab_and_active_pane(&tab_b).unwrap();
        mux.add_tab_to_window(&tab_b, window_id).unwrap();

        let (client_id, view_id) = register_test_client(&mux, "bootstrap-view");

        assert_eq!(
            mux.active_workspace_for_client(&client_id),
            DEFAULT_WORKSPACE.to_string()
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_id.as_ref(), window_id)
                .map(|tab| tab.tab_id()),
            Some(tab_a.tab_id())
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(view_id.as_ref(), window_id, tab_a.tab_id()),
            Some(pane_a.pane_id())
        );
        assert_eq!(
            mux.iter_clients()
                .into_iter()
                .find(|info| info.client_id.as_ref() == client_id.as_ref())
                .and_then(|info| info.focused_pane_id),
            Some(pane_a.pane_id())
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(view_id.as_ref(), window_id, tab_b.tab_id()),
            Some(pane_b.pane_id())
        );
    }

    #[test]
    fn register_client_uses_first_non_empty_workspace_when_default_is_empty() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some("alt".to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(20, size, domain.id);
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let (client_id, view_id) = register_test_client(&mux, "non-empty-workspace");

        assert_eq!(
            mux.active_workspace_for_client(&client_id),
            "alt".to_string()
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_id.as_ref(), window_id)
                .map(|tab| tab.tab_id()),
            Some(tab.tab_id())
        );
        assert_eq!(
            mux.iter_clients()
                .into_iter()
                .find(|info| info.client_id.as_ref() == client_id.as_ref())
                .and_then(|info| info.focused_pane_id),
            Some(pane.pane_id())
        );
    }

    #[test]
    fn reconnecting_persistent_view_preserves_existing_choices_and_bootstraps_new_windows() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 30,
            cols: 100,
            pixel_width: 1000,
            pixel_height: 600,
            dpi: 96,
        };

        let window_a = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab_a = Arc::new(Tab::new(&size));
        let pane_a = FakePane::new(30, size, domain.id);
        tab_a.assign_pane(&pane_a);
        mux.add_tab_and_active_pane(&tab_a).unwrap();
        mux.add_tab_to_window(&tab_a, window_a).unwrap();

        let tab_b = Arc::new(Tab::new(&size));
        let pane_b = FakePane::new(31, size, domain.id);
        tab_b.assign_pane(&pane_b);
        mux.add_tab_and_active_pane(&tab_b).unwrap();
        mux.add_tab_to_window(&tab_b, window_a).unwrap();

        let client_a = Arc::new(ClientId::new());
        let view_id = Arc::new(ClientViewId("persistent-view".to_string()));
        mux.register_client(client_a.clone(), view_id.clone());
        mux.set_active_tab_for_client_view(view_id.as_ref(), window_a, tab_b.tab_id())
            .unwrap();
        mux.set_active_pane_for_client_view(
            view_id.as_ref(),
            window_a,
            tab_b.tab_id(),
            pane_b.pane_id(),
        )
        .unwrap();
        mux.set_focused_pane_for_client(client_a.as_ref(), pane_b.pane_id())
            .unwrap();
        mux.unregister_client(client_a.as_ref());

        let window_b = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab_c = Arc::new(Tab::new(&size));
        let pane_c = FakePane::new(32, size, domain.id);
        tab_c.assign_pane(&pane_c);
        mux.add_tab_and_active_pane(&tab_c).unwrap();
        mux.add_tab_to_window(&tab_c, window_b).unwrap();

        let client_b = Arc::new(ClientId::new());
        mux.register_client(client_b.clone(), view_id.clone());

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_id.as_ref(), window_a)
                .map(|tab| tab.tab_id()),
            Some(tab_b.tab_id())
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(view_id.as_ref(), window_a, tab_b.tab_id()),
            Some(pane_b.pane_id())
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_id.as_ref(), window_b)
                .map(|tab| tab.tab_id()),
            Some(tab_c.tab_id())
        );
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(view_id.as_ref(), window_b, tab_c.tab_id()),
            Some(pane_c.pane_id())
        );
        assert_eq!(
            mux.iter_clients()
                .into_iter()
                .find(|info| info.client_id.as_ref() == client_b.as_ref())
                .and_then(|info| info.focused_pane_id),
            Some(pane_b.pane_id())
        );
    }

    fn sample_agent_metadata(name: &str) -> AgentMetadata {
        AgentMetadata {
            agent_id: format!("agent-{name}"),
            name: name.to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: format!("file:///tmp/{name}"),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        }
    }

    #[test]
    fn managed_codex_promotion_rejects_thread_and_endpoint_mismatches_without_mutation() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let thread_id = "01a02767-c120-77b2-88a1-4e17c93a7549";
        let pane = FakePane::new_detected(
            501,
            size,
            domain.id,
            "codex",
            "/code/wakterm",
            "/usr/local/bin/codex",
            &[
                "/usr/local/bin/codex",
                "resume",
                "--remote",
                "unix:///tmp/not-the-mux-app-server.sock",
                thread_id,
            ],
        );
        let pane_id = pane.pane_id();
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("remote-codex"))
            .unwrap();

        let wrong_thread = mux
            .promote_connected_codex_app_server(pane_id, "01a02767-c120-77b2-88a1-4e17c93a7550")
            .unwrap_err();
        assert!(wrong_thread.to_string().contains("attached to thread"));
        assert!(mux
            .get_agent_metadata_for_pane(pane_id)
            .unwrap()
            .codex_app_server
            .is_none());

        let wrong_endpoint = mux
            .promote_connected_codex_app_server(pane_id, thread_id)
            .unwrap_err();
        assert!(wrong_endpoint
            .to_string()
            .contains("different app-server endpoint"));
        assert!(mux
            .get_agent_metadata_for_pane(pane_id)
            .unwrap()
            .codex_app_server
            .is_none());
    }

    #[test]
    fn managed_codex_promotion_persists_exact_restore_identity() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let pane = FakePane::new_detected(
            502,
            size,
            domain.id,
            "codex",
            "/code/wakterm",
            "/usr/local/bin/codex",
            &[
                "/usr/local/bin/codex",
                "resume",
                "--remote",
                "unix:///run/user/1000/wakterm/codex-app-server.sock",
                "01a02767-c120-77b2-88a1-4e17c93a7549",
            ],
        );
        let pane_id = pane.pane_id();
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("remote-codex");
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "01a02767-c120-77b2-88a1-4e17c93a7549".to_string(),
            session_id: "01a02767-c120-77b2-88a1-4e17c93a7549".to_string(),
            executable: "/usr/local/bin/codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec!["--dangerously-bypass-approvals-and-sandbox".to_string()],
        });

        mux.set_managed_codex_metadata_with_initial_refresh(pane_id, metadata.clone())
            .unwrap();
        mux.record_agent_output(pane_id);

        let agent = mux
            .list_agents()
            .into_iter()
            .find(|agent| agent.pane_id == pane_id)
            .unwrap();
        assert_eq!(agent.origin, AgentOrigin::Managed);
        assert_eq!(agent.metadata.codex_app_server, metadata.codex_app_server);
        assert_eq!(agent.metadata.adopted_pid, Some(1));
        assert_eq!(agent.metadata.adopted_start_time, Some(1));
        let (harness, restored, session_id) = mux.agent_restore_intent_for_pane(pane_id).unwrap();
        assert_eq!(harness, AgentHarness::Codex);
        assert_eq!(restored, agent.metadata);
        assert_eq!(session_id, "01a02767-c120-77b2-88a1-4e17c93a7549");
    }

    /// This test process's pid and start time.
    fn this_process() -> (u32, u64) {
        let pid = std::process::id();
        let process = LocalProcessInfo::with_root_pid(pid).expect("this test process");
        (pid, process.start_time)
    }

    struct TestConfigGuard;

    impl TestConfigGuard {
        fn new(mode: &str, badge: &str) -> Self {
            Self::new_with_auto_adopt(mode, badge, false)
        }

        fn new_with_auto_adopt(mode: &str, badge: &str, auto_adopt: bool) -> Self {
            let mut config = config::Config::default();
            config.agent_tab_badge_mode = mode.to_string();
            config.agent_tab_badge = badge.to_string();
            config.agent_auto_adopt_on_confirmed_session_match = auto_adopt;
            config::use_this_configuration(config);
            Self
        }
    }

    impl Drop for TestConfigGuard {
        fn drop(&mut self) {
            config::use_test_configuration();
        }
    }

    fn wait_for_main_thread_work<F>(
        executor: &promise::spawn::SimpleExecutor,
        mut ready: F,
        context: &str,
    ) where
        F: FnMut() -> bool,
    {
        // Generous, since a wait that succeeds returns as soon as it holds:
        // macOS delivers file watcher events late on a loaded machine.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready() {
            let now = std::time::Instant::now();
            assert!(now < deadline, "timed out waiting for {}", context);
            // A condition another thread sets runs no main-thread task, so
            // each tick is short enough to see it soon.
            executor
                .tick_timeout((deadline - now).min(Duration::from_millis(50)))
                .expect("run queued main-thread work");
        }
    }

    #[test]
    fn a_prune_that_finds_the_windows_held_runs_again_once_they_are_free() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        // An empty window is dead, as a tab is once its panes are.
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        {
            let _reading = mux.windows.read();
            mux.prune_dead_windows();
            // Prunes already queued, such as one the window's creation
            // queues, run while the windows are held, and skip too.
            for _ in 0..10 {
                let _ = executor.tick_timeout(Duration::from_millis(5));
            }
        }
        assert!(mux.get_window(window_id).is_some());
        wait_for_main_thread_work(
            &executor,
            || mux.get_window(window_id).is_none(),
            "the skipped prune to run again",
        );
    }

    #[test]
    fn the_poll_leaves_out_panes_whose_observation_is_already_coming() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let metadata = sample_agent_metadata("polled");
        let (idle, observing) = (alloc_pane_id(), alloc_pane_id());
        for pane_id in [idle, observing] {
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.harness = AgentHarness::Claude;
            runtime.alive = true;
            runtime.session_path = Some(format!("/sessions/{pane_id}.jsonl"));
            mux.agent_runtime_by_pane.write().insert(pane_id, runtime);
        }
        mux.agent_observer_state_by_pane.write().insert(
            observing,
            AgentObserverState {
                inflight_generation: Some(1),
                ..AgentObserverState::default()
            },
        );

        let followed = mux.followed_agent_artifacts();
        assert_eq!(
            followed
                .iter()
                .map(|(pane_id, _, observed)| (*pane_id, observed.is_none()))
                .collect::<Vec<_>>(),
            [(idle, true)]
        );
    }

    #[test]
    fn session_files_are_unread_until_an_observation_stamped_them_as_they_are() {
        let at = |seconds: u64| std::time::UNIX_EPOCH + Duration::from_secs(seconds);
        let path = PathBuf::from("/sessions/a.jsonl");
        let stamped = vec![(path.clone(), Some((10, at(1))))];
        // An agent never observed has not read them.
        assert!(artifacts_unread(None, &stamped));
        // Observed as they are, nothing is unread.
        assert!(!artifacts_unread(Some(&stamped), &stamped));
        // A write since, or a file that cannot be read now, is unread.
        assert!(artifacts_unread(
            Some(&stamped),
            &[(path.clone(), Some((15, at(2))))]
        ));
        assert!(artifacts_unread(Some(&stamped), &[(path, None)]));
    }

    #[test]
    fn a_tab_is_not_locked_while_it_waits_for_the_window_table() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&FakePane::new(41, size, domain.id));
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        // Pruning dead tabs holds the window table while it locks each tab.
        // A session save building a tab's pane tree meanwhile must wait for
        // the table without holding that tab's lock, or the two deadlock.
        let windows = mux.windows.write();
        let saving = {
            let tab = Arc::clone(&tab);
            std::thread::spawn(move || tab.codec_pane_tree())
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            tab.count_panes().is_some(),
            "the tab stayed locked while waiting for the window table"
        );
        drop(windows);
        assert!(!matches!(
            saving.join().unwrap(),
            crate::tab::PaneNode::Empty
        ));
    }

    #[test]
    fn agent_metadata_is_listed_and_cleared_when_pane_is_removed() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(40, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        mux.set_agent_metadata(pane_id, sample_agent_metadata("alpha"))
            .unwrap();

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].metadata.name, "alpha");
        assert_eq!(agents[0].pane_id, pane_id);
        assert_eq!(agents[0].tab_id, tab.tab_id());
        assert_eq!(agents[0].window_id, window_id);
        assert_eq!(agents[0].workspace, DEFAULT_WORKSPACE);

        mux.remove_pane(pane_id);
        assert!(mux.list_agents().is_empty());
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
    }

    #[test]
    fn adopted_agent_is_cleared_when_harness_exits_back_to_shell() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            41,
            size,
            domain.id,
            "claude",
            "/tmp/claude-exit",
            "/usr/bin/claude",
            &["claude"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(
            pane_id,
            AgentMetadata {
                launch_cmd: "claude".to_string(),
                declared_cwd: "/tmp/claude-exit".to_string(),
                ..sample_agent_metadata("claude-exit")
            },
        )
        .unwrap();

        assert_eq!(mux.list_agents().len(), 1);

        let shell_pane: Arc<dyn Pane> = Arc::new(FakePane {
            id: pane_id,
            size: Mutex::new(size),
            domain_id: domain.id,
            title: "zsh".to_string(),
            cwd: Some(FakePane::test_file_url("/tmp/claude-exit")),
            foreground_process_name: Some("/usr/bin/zsh".to_string()),
            foreground_process_info: Some(LocalProcessInfo {
                pid: 2,
                ppid: 0,
                #[cfg(unix)]
                process_group: 1,
                #[cfg(unix)]
                controlling_tty: Some(1),
                name: "zsh".to_string(),
                executable: PathBuf::from("/usr/bin/zsh"),
                argv: vec!["zsh".to_string()],
                cwd: PathBuf::from("/tmp/claude-exit"),
                status: LocalProcessStatus::Run,
                start_time: 1,
                #[cfg(windows)]
                console: 1,
                children: HashMap::new(),
            }),
            #[cfg(target_os = "linux")]
            foreground_process_root_pid: None,
            foreground_process_info_calls: None,
            submitted_prompts: None,
        });
        mux.panes.write().insert(pane_id, shell_pane);

        assert!(mux.list_agents().is_empty());
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
    }

    #[test]
    fn in_place_agent_binds_to_harness_and_clears_when_it_exits() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let _config = TestConfigGuard::new("identity", "agent ");
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let pane_id = 42;
        let shell_pane = |child: Option<LocalProcessInfo>| -> Arc<dyn Pane> {
            let (mut pane, _) = FakePane::new_detected_counted(
                pane_id,
                size,
                domain.id,
                "zsh",
                "/tmp/opencode-exit",
                "/usr/bin/zsh",
                &["zsh"],
            );
            if let Some(child) = child {
                Arc::get_mut(&mut pane)
                    .unwrap()
                    .foreground_process_info
                    .as_mut()
                    .unwrap()
                    .children
                    .insert(child.pid, child);
            }
            pane
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&shell_pane(None));
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        // The in-place launcher registers before submitting the shell command.
        mux.set_agent_metadata(
            pane_id,
            AgentMetadata {
                launch_cmd: "opencode".to_string(),
                declared_cwd: "/tmp/opencode-exit".to_string(),
                ..sample_agent_metadata("opencode-exit")
            },
        )
        .unwrap();
        assert_eq!(
            mux.get_agent_metadata_for_pane(pane_id)
                .unwrap()
                .adopted_pid,
            None,
            "the launcher shell is not the harness"
        );

        let mut harness = LocalProcessInfo {
            pid: 2,
            ppid: 1,
            #[cfg(unix)]
            process_group: 1,
            #[cfg(unix)]
            controlling_tty: Some(1),
            name: "opencode".to_string(),
            executable: PathBuf::from("/usr/bin/opencode"),
            argv: vec!["opencode".to_string()],
            cwd: PathBuf::from("/tmp/opencode-exit"),
            status: LocalProcessStatus::Run,
            start_time: 2,
            #[cfg(windows)]
            console: 1,
            children: HashMap::new(),
        };
        mux.panes
            .write()
            .insert(pane_id, shell_pane(Some(harness.clone())));
        mux.record_agent_output(pane_id);
        let metadata = mux.get_agent_metadata_for_pane(pane_id).unwrap();
        assert_eq!(metadata.adopted_pid, Some(2));
        assert_eq!(metadata.adopted_start_time, Some(2));
        assert_eq!(
            mux.visible_harness_icons_for_tab(tab.tab_id(), None),
            vec![AgentHarness::Opencode]
        );

        harness.status = LocalProcessStatus::Stop;
        mux.panes.write().insert(pane_id, shell_pane(Some(harness)));
        mux.record_agent_output(pane_id);
        assert_eq!(
            mux.get_agent_metadata_for_pane(pane_id).as_deref(),
            Some(metadata.as_ref())
        );

        let mut legacy_metadata = (*metadata).clone();
        legacy_metadata.adopted_pid = Some(1);
        legacy_metadata.adopted_start_time = Some(1);
        assert!(agent_metadata_matches_process_info(
            &legacy_metadata,
            mux.get_pane(pane_id)
                .unwrap()
                .get_foreground_process_info(CachePolicy::AllowStale)
                .as_ref()
        ));

        // The same shell PID survives after the harness child exits.
        mux.panes.write().insert(pane_id, shell_pane(None));
        assert!(!agent_metadata_matches_process_info(
            &legacy_metadata,
            mux.get_pane(pane_id)
                .unwrap()
                .get_foreground_process_info(CachePolicy::AllowStale)
                .as_ref()
        ));
        mux.record_agent_output(pane_id);
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
        assert!(mux
            .visible_harness_icons_for_tab(tab.tab_id(), None)
            .is_empty());
        assert!(mux.list_agents().is_empty());
    }

    #[test]
    fn pane_output_replaces_stale_agent_folder_title_after_harness_restart() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let personal_pane = FakePane::new(42, size, domain.id);
        let transcribe_pane = FakePane::new_detected(
            43,
            size,
            domain.id,
            "codex",
            "/code/transcribe",
            "/usr/bin/codex",
            &["codex"],
        );
        let replaced_pane_id = transcribe_pane.pane_id();
        tab.assign_pane(&personal_pane);
        tab.split_and_insert(
            0,
            SplitRequest {
                direction: crate::tab::SplitDirection::Horizontal,
                target_is_second: true,
                size: crate::tab::SplitSize::Percent(50),
                top_level: false,
            },
            transcribe_pane.clone(),
        )
        .unwrap();
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_pane(&transcribe_pane).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut personal = sample_agent_metadata("personal_codex");
        personal.declared_cwd = "/code/personal".to_string();
        mux.set_mirrored_agent_metadata(personal_pane.pane_id(), Some(&personal));
        let mut transcribe = sample_agent_metadata("transcribe_codex");
        transcribe.declared_cwd = "/code/transcribe".to_string();
        mux.set_agent_metadata(replaced_pane_id, transcribe)
            .unwrap();

        assert_eq!(
            mux.effective_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("personal+transcribe")
        );

        let (mut replacement, _) = FakePane::new_detected_counted(
            replaced_pane_id,
            size,
            domain.id,
            "codex",
            "/code/personal",
            "/usr/bin/codex",
            &["codex"],
        );
        let process = Arc::get_mut(&mut replacement)
            .expect("replacement pane is uniquely owned")
            .foreground_process_info
            .as_mut()
            .expect("replacement process info");
        process.pid = 2;
        process.start_time = 2;
        mux.panes
            .write()
            .insert(replaced_pane_id, replacement as Arc<dyn Pane>);

        mux.record_agent_output(replaced_pane_id);

        assert!(mux.get_agent_metadata_for_pane(replaced_pane_id).is_none());
        assert!(mux.detected_agent_panes.read().contains(&replaced_pane_id));
        assert_eq!(
            mux.effective_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("personal")
        );
    }

    #[test]
    fn agent_metadata_changes_notify_titles_and_exact_metadata() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(40, size, domain.id);
        let pane_id = pane.pane_id();
        let tab_id = tab.tab_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let title_changes = std::sync::Arc::new(Mutex::new(0usize));
        let title_changes_for_sub = std::sync::Arc::clone(&title_changes);
        let metadata_changes = std::sync::Arc::new(Mutex::new(Vec::new()));
        let metadata_changes_for_sub = std::sync::Arc::clone(&metadata_changes);
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::TabTitleChanged { tab_id: changed, .. } if changed == tab_id) {
                *title_changes_for_sub.lock() += 1;
            }
            if let MuxNotification::AgentMetadataChanged {
                pane_id: changed,
                metadata,
            } = notification
            {
                if changed == pane_id {
                    metadata_changes_for_sub.lock().push(metadata.clone());
                }
            }
            true
        });

        mux.set_agent_metadata(pane_id, sample_agent_metadata("alpha"))
            .unwrap();
        mux.clear_agent_metadata(pane_id);

        assert_eq!(*title_changes.lock(), 2);
        let metadata_changes = metadata_changes.lock();
        assert_eq!(metadata_changes.len(), 2);
        assert_eq!(
            metadata_changes[0]
                .as_ref()
                .map(|metadata| metadata.name.as_str()),
            Some("alpha")
        );
        assert!(metadata_changes[1].is_none());
    }

    #[test]
    fn detects_opencode_from_title_with_hosted_file_cwd() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mut config = config::Config::default();
        config.agent_auto_adopt_on_confirmed_session_match = true;
        config::use_this_configuration(config);

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected_with_url(
            40,
            size,
            domain.id,
            "OC | Casual Greeting",
            "file://fedora/home/mihai",
            "opencode",
            &["opencode"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        assert!(matches!(agents[0].origin, AgentOrigin::Detected));
        assert_eq!(agents[0].pane_id, pane_id);
        assert_eq!(
            agents[0].runtime.harness,
            crate::agent::AgentHarness::Opencode
        );
        assert_eq!(agents[0].metadata.declared_cwd, "/home/mihai");
        assert_eq!(agents[0].detection_source.as_deref(), Some("proc+title"));
    }

    #[test]
    fn detects_agy_from_process_and_title() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected_with_url(
            41,
            size,
            domain.id,
            "agy",
            "file://fedora/code/wakterm",
            "agy",
            &["agy", "--dangerously-skip-permissions"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        assert!(matches!(agents[0].origin, AgentOrigin::Detected));
        assert_eq!(agents[0].pane_id, pane_id);
        assert_eq!(agents[0].runtime.harness, AgentHarness::Agy);
        assert_eq!(agents[0].metadata.declared_cwd, "/code/wakterm");
        assert_eq!(
            agents[0].metadata.launch_cmd,
            "agy --dangerously-skip-permissions"
        );
        assert_eq!(agents[0].detection_source.as_deref(), Some("proc+title"));
    }

    #[test]
    fn detected_agent_is_cleared_when_pane_is_removed() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            150,
            size,
            domain.id,
            "codex",
            "/tmp/detected-remove",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        assert!(matches!(agents[0].origin, AgentOrigin::Detected));
        assert!(mux.detected_agent_panes.read().contains(&pane_id));

        mux.remove_pane(pane_id);

        assert!(mux.list_agents().is_empty());
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
        assert!(mux.agent_runtime_by_pane.read().get(&pane_id).is_none());
        assert!(mux.detected_agent_panes.read().get(&pane_id).is_none());
        assert!(mux
            .agent_observer_state_by_pane
            .read()
            .get(&pane_id)
            .is_none());
    }

    #[test]
    fn auto_adopted_agent_is_cleared_when_pane_is_removed() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mut config = config::Config::default();
        config.agent_auto_adopt_on_confirmed_session_match = true;
        config::use_this_configuration(config);

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            151,
            size,
            domain.id,
            "codex",
            "/tmp/adopted-remove",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        mux.detected_agent_panes.write().insert(pane_id);
        mux.agent_runtime_by_pane.write().insert(
            pane_id,
            AgentRuntimeSnapshot {
                harness: crate::agent::AgentHarness::Codex,
                transport: crate::agent::AgentTransport::ObservedPty,
                status: crate::agent::AgentStatus::Starting,
                turn_state: crate::agent::AgentTurnState::WaitingOnUser,
                alive: true,
                foreground_process_name: Some("/usr/bin/codex".to_string()),
                tty_name: Some("/dev/pts/1".to_string()),
                last_input_at: None,
                last_output_at: None,
                last_progress_at: None,
                last_turn_completed_at: Some(Utc.with_ymd_and_hms(2026, 3, 29, 18, 39, 0).unwrap()),
                last_message_at: None,
                observed_turn: None,
                observed_at: Utc.with_ymd_and_hms(2026, 3, 29, 18, 39, 8).unwrap(),
                session_path: Some("/tmp/codex-session.jsonl".to_string()),
                progress_summary: Some("done".to_string()),
                harness_mode: Some("default".to_string()),
                turn_phase: Some("final_answer".to_string()),
                attention_reason: None,
                terminal_progress: wakterm_term::Progress::None,
                observer_error: None,
                background_job: None,
                observer_started_at: None,
                last_harness_refresh_at: None,
                pane_reports: Default::default(),
            },
        );

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        assert!(matches!(agents[0].origin, AgentOrigin::Adopted));
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_some());

        mux.remove_pane(pane_id);

        assert!(mux.list_agents().is_empty());
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
        assert!(mux.agent_runtime_by_pane.read().get(&pane_id).is_none());
        assert!(mux.detected_agent_panes.read().get(&pane_id).is_none());
        assert!(mux
            .agent_observer_state_by_pane
            .read()
            .get(&pane_id)
            .is_none());
    }

    #[test]
    fn mouse_input_interrupts_a_delivery_only_where_it_can_change_the_input() {
        use wakterm_term::input::{MouseButton, MouseEvent, MouseEventKind};
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(41, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("tracker"))
            .unwrap();
        mux.notify(MuxNotification::PaneOutput(pane_id));
        let event = |kind, button| MouseEvent {
            kind,
            x: 3,
            y: 2,
            x_pixel_offset: 0,
            y_pixel_offset: 0,
            button,
            modifiers: KeyModifiers::NONE,
        };
        let hover = event(MouseEventKind::Move, MouseButton::None);
        let click = event(MouseEventKind::Press, MouseButton::Left);
        let wheel = event(MouseEventKind::Press, MouseButton::WheelUp(1));
        let generation = || mux.agent_input_generation(pane_id);

        // Moving the pointer changes no program's input.
        mux.record_agent_mouse_input(pane_id, &hover);
        assert_eq!(generation(), 0);
        // A click or the wheel may change another program's input.
        mux.record_agent_mouse_input(pane_id, &click);
        assert_eq!(mux.agent_last_input_kind(pane_id), "mouse click");
        mux.record_agent_mouse_input(pane_id, &wheel);
        assert_eq!(mux.agent_last_input_kind(pane_id), "mouse wheel");
        assert_eq!(generation(), 2);
        // No mouse input changes what a prompt submits to Claude or Grok.
        use crate::agent::AgentHarness::{Claude, Grok};
        for harness in [Claude, Grok] {
            mux.agent_runtime_by_pane
                .write()
                .get_mut(&pane_id)
                .unwrap()
                .harness = harness;
            for event in [&hover, &click, &wheel] {
                mux.record_agent_mouse_input(pane_id, event);
            }
        }
        assert_eq!(generation(), 2);
    }

    #[test]
    fn agent_runtime_tracks_prompt_submission_and_output_activity() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(41, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("tracker"))
            .unwrap();

        assert_eq!(mux.agent_input_generation(pane_id), 0);
        mux.record_agent_prompt_submission(pane_id);
        assert_eq!(mux.agent_input_generation(pane_id), 1);
        mux.notify(MuxNotification::PaneOutput(pane_id));

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        let runtime = &agents[0].runtime;
        assert_eq!(runtime.harness, crate::agent::AgentHarness::Codex);
        assert_eq!(runtime.status, crate::agent::AgentStatus::Busy);
        assert!(runtime.alive);
        assert!(runtime.last_input_at.is_some());
        assert!(runtime.last_output_at.is_some());
        assert_eq!(runtime.foreground_process_name, None);
    }

    #[test]
    fn repeated_output_without_badge_change_does_not_emit_tab_title_change() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(142, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("quiet"))
            .unwrap();

        let title_changes = std::sync::Arc::new(Mutex::new(0usize));
        let title_changes_for_sub = std::sync::Arc::clone(&title_changes);
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::TabTitleChanged { .. }) {
                *title_changes_for_sub.lock() += 1;
            }
            true
        });

        mux.notify(MuxNotification::PaneOutput(pane_id));

        assert_eq!(*title_changes.lock(), 0);
    }

    #[test]
    fn pane_output_detects_agent_without_list_command() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            144,
            size,
            domain.id,
            "codex",
            "/tmp/pane-output-detect",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        let tab_id = tab.tab_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let title_changes = std::sync::Arc::new(Mutex::new(0usize));
        let title_changes_for_sub = std::sync::Arc::clone(&title_changes);
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::TabTitleChanged { tab_id: changed, .. } if changed == tab_id)
            {
                *title_changes_for_sub.lock() += 1;
            }
            true
        });

        mux.notify(MuxNotification::PaneOutput(pane_id));

        assert!(mux.detected_agent_panes.read().contains(&pane_id));
        assert!(mux.agent_runtime_by_pane.read().get(&pane_id).is_some());
        assert_eq!(*title_changes.lock(), 1);
    }

    #[test]
    fn agent_with_unknown_turn_state_is_found_until_it_is_observed() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(145, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let metadata = sample_agent_metadata("quiet");
        mux.set_agent_metadata(pane_id, metadata.clone()).unwrap();

        let set_turn_state = |turn_state| {
            let mut runtimes = mux.agent_runtime_by_pane.write();
            let runtime = runtimes.get_mut(&pane_id).unwrap();
            runtime.alive = true;
            runtime.turn_state = turn_state;
        };
        set_turn_state(crate::agent::AgentTurnState::Unknown);
        assert_eq!(
            mux.agent_with_unknown_turn_state(&metadata.agent_id),
            Some(pane_id)
        );
        set_turn_state(crate::agent::AgentTurnState::WaitingOnUser);
        assert_eq!(mux.agent_with_unknown_turn_state(&metadata.agent_id), None);
        assert_eq!(mux.agent_with_unknown_turn_state("another-agent"), None);
    }

    #[test]
    fn a_tab_is_working_only_while_no_agent_in_it_waits_for_the_user() {
        use crate::agent::AgentTurnState;
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let first = FakePane::new(150, size, domain.id);
        tab.assign_pane(&first);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let second = FakePane::new(151, size, domain.id);
        tab.split_and_insert(
            0,
            SplitRequest {
                direction: crate::tab::SplitDirection::Horizontal,
                target_is_second: true,
                top_level: false,
                size: crate::tab::SplitSize::Percent(50),
            },
            Arc::clone(&second),
        )
        .unwrap();
        mux.add_pane(&second).unwrap();
        let set_turn = |pane: &Arc<dyn Pane>, name: &str, turn_state| {
            if mux.get_agent_metadata_for_pane(pane.pane_id()).is_none() {
                mux.set_agent_metadata(pane.pane_id(), sample_agent_metadata(name))
                    .unwrap();
            }
            mux.agent_runtime_by_pane
                .write()
                .get_mut(&pane.pane_id())
                .unwrap()
                .turn_state = turn_state;
        };

        // A tab without agents is not working.
        assert!(!mux.tab_agents_working(tab.tab_id()));
        set_turn(&first, "first", AgentTurnState::WaitingOnAgent);
        assert!(mux.tab_agents_working(tab.tab_id()));
        // An agent waiting for the user, or one in an unknown state beside a
        // working one, decides as follows.
        set_turn(&second, "second", AgentTurnState::WaitingOnUser);
        assert!(!mux.tab_agents_working(tab.tab_id()));
        set_turn(&second, "second", AgentTurnState::Unknown);
        assert!(mux.tab_agents_working(tab.tab_id()));
        set_turn(&first, "first", AgentTurnState::Unknown);
        assert!(!mux.tab_agents_working(tab.tab_id()));
    }

    #[test]
    fn reading_tab_badges_while_an_agent_is_installed_does_not_deadlock() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(152, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let metadata = sample_agent_metadata("installed");
        mux.set_agent_metadata(pane_id, metadata.clone()).unwrap();

        // Installing an agent, as restoring one after a restart does, while
        // clients read the tab's badge.
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let mux = Arc::clone(&mux);
            let stop = Arc::clone(&stop);
            let tab_id = tab.tab_id();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    mux.cached_tab_badge_state_for_agents(tab_id, None);
                    mux.tab_agents_working(tab_id);
                }
            })
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let installer = {
            let mux = Arc::clone(&mux);
            let runtime = AgentRuntimeSnapshot::new(&metadata);
            std::thread::spawn(move || {
                for _ in 0..500 {
                    mux.install_agent_metadata_runtime_with_process_info(
                        pane_id,
                        metadata.clone(),
                        runtime.clone(),
                        None,
                    )
                    .unwrap();
                }
                done_tx.send(()).unwrap();
            })
        };
        let finished = done_rx.recv_timeout(Duration::from_secs(30)).is_ok();
        stop.store(true, Ordering::Relaxed);
        assert!(
            finished,
            "installing the agent deadlocked with a badge read"
        );
        installer.join().unwrap();
        reader.join().unwrap();
    }

    #[test]
    fn a_fresh_opencode_tab_waits_for_its_first_input() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut runtimes = Vec::new();
        for (id, title) in [(171, OPENCODE_FRESH_TITLE), (172, OPENCODE_TYPED_TITLE)] {
            let pane = FakePane::new_detected(
                id,
                size,
                domain.id,
                title,
                "/code/gta6",
                "opencode",
                &["opencode"],
            );
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let mut metadata = sample_agent_metadata(title);
            metadata.launch_cmd = "opencode --auto".to_string();
            mux.set_agent_metadata(pane.pane_id(), metadata).unwrap();
            let mut runtime = mux.agent_runtime_by_pane.read()[&pane.pane_id()].clone();
            runtime.harness = crate::agent::AgentHarness::Opencode;
            runtime.alive = true;
            runtime.session_path = None;
            runtimes.push((pane.pane_id(), runtime));
        }
        let (fresh, typed) = (&runtimes[0], &runtimes[1]);
        // OpenCode starts its session with its first message, so an empty
        // box is the only sign that a fresh tab waits for input.
        assert!(mux.waiting_for_first_input(fresh.0, &fresh.1));
        assert!(!mux.waiting_for_first_input(typed.0, &typed.1));
        let mut with_session = fresh.1.clone();
        with_session.session_path =
            Some("opencode://session?db=/tmp/opencode.db&id=ses_x".to_string());
        assert!(!mux.waiting_for_first_input(fresh.0, &with_session));
        // Text typed into the box keeps a prompt from being written into it.
        assert_eq!(
            mux.agent_input_box(typed.0),
            AgentInputBox::Blocked("the input box holds text the user is typing".to_string())
        );
        assert_eq!(mux.agent_input_box(fresh.0), AgentInputBox::Ready);
    }

    #[test]
    fn a_message_is_taken_back_only_from_an_agy_that_works() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut panes = Vec::new();
        for (id, title) in [(171, AGY_IDLE_TITLE), (172, AGY_WORKING_TITLE)] {
            let pane =
                FakePane::new_detected(id, size, domain.id, title, "/tmp/agy", "agy", &["agy"]);
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let mut metadata = sample_agent_metadata(title);
            metadata.launch_cmd = "agy".to_string();
            mux.set_agent_metadata(pane.pane_id(), metadata).unwrap();
            mux.notify(MuxNotification::PaneOutput(pane.pane_id()));
            mux.agent_runtime_by_pane
                .write()
                .get_mut(&pane.pane_id())
                .unwrap()
                .harness = crate::agent::AgentHarness::Agy;
            panes.push(pane.pane_id());
        }
        let (idle, working) = (panes[0], panes[1]);
        assert!(mux.agy_screen_shows_turn(working));
        assert!(!mux.agy_screen_shows_turn(idle));
        assert!(!mux.withdraw_typed_input_if_agent_working(idle).unwrap());
        assert!(mux.withdraw_typed_input_if_agent_working(working).unwrap());
    }

    #[test]
    fn a_dialog_agy_reports_blocks_messages_until_its_box_shows_otherwise() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize::default();
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let idle = 171;
        let pane = FakePane::new_detected(
            idle,
            size,
            domain.id,
            AGY_IDLE_TITLE,
            "/tmp/agy",
            "agy",
            &["agy"],
        );
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("agy");
        metadata.launch_cmd = "agy".to_string();
        mux.set_agent_metadata(idle, metadata).unwrap();
        // agy reports a dialog. It has the keyboard until agy had the time
        // to draw it and still shows its box waiting for input.
        for (seconds_ago, open) in [(0, true), (60, false)] {
            let at = std::time::SystemTime::now().checked_sub(Duration::from_secs(seconds_ago));
            let status = wakterm_term::program_status::ProgramStatus {
                state: "blocked".to_string(),
                kind: Some("permission".to_string()),
                changed_at: at,
                ..Default::default()
            };
            *FAKE_PANE_STATUS.lock() = Some((idle, status));
            let expected = if open {
                AgentInputBox::Blocked("agy is waiting for the user: permission".to_string())
            } else {
                AgentInputBox::Ready
            };
            assert_eq!(mux.agent_input_box(idle), expected);
        }
        *FAKE_PANE_STATUS.lock() = None;
    }

    #[test]
    fn an_agent_keeps_its_latest_completed_turn_in_a_new_session() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize::default();
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let pane = FakePane::new_detected(
            165,
            size,
            domain.id,
            "claude",
            "/tmp",
            "claude",
            &["claude"],
        );
        let pane_id = pane.pane_id();
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("cleared");
        metadata.launch_cmd = "claude".to_string();
        mux.set_agent_metadata(pane_id, metadata).unwrap();

        let observe = |session: Option<&str>, completed: Option<DateTime<Utc>>| {
            let mut runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
            runtime.session_path = session.map(str::to_string);
            runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
            runtime.last_turn_completed_at = completed;
            mux.agent_observer_state_by_pane
                .write()
                .entry(pane_id)
                .or_default();
            mux.apply_agent_observer_update(AgentObserverUpdate {
                pane_id,
                generation: 1,
                process: mux.observed_process(pane_id),
                runtime,
                queue_delay: Duration::ZERO,
                refresh_elapsed: Duration::ZERO,
                schedule_trailing_refresh: false,
                observed_stamps: None,
                opencode_settled: None,
            });
            let runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
            (runtime.session_path, runtime.last_turn_completed_at)
        };
        let first = Utc::now() - chrono::Duration::hours(1);
        let second = Utc::now();
        observe(Some("/tmp/one.jsonl"), Some(first));
        // Between sessions, and in the new one, until it completes a turn.
        assert_eq!(observe(None, None), (None, Some(first)));
        let two = Some("/tmp/two.jsonl".to_string());
        assert_eq!(observe(two.as_deref(), None), (two.clone(), Some(first)));
        assert_eq!(observe(two.as_deref(), Some(second)), (two, Some(second)));

        // A managed Codex that switches to a thread without a turn.
        let mut metadata = (*mux.get_agent_metadata_for_pane(pane_id).unwrap()).clone();
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "one".to_string(),
            session_id: "one".to_string(),
            executable: "codex".to_string(),
            version: "test".to_string(),
            tui_args: vec![],
        });
        mux.agent_metadata_by_pane
            .write()
            .insert(pane_id, Arc::new(metadata));
        mux.rebind_codex_app_server_pane("one", "two", "two", &serde_json::json!({}))
            .unwrap();
        assert_eq!(
            mux.agent_runtime_by_pane.read()[&pane_id].last_turn_completed_at,
            Some(second)
        );
    }

    /// A mux with one window and two clients' views, for tests of which pane
    /// each client is in.
    fn mux_with_two_views() -> (Arc<Mux>, Arc<FakeDomain>, WindowId, [ClientViewId; 2]) {
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let view = |name: &str| {
            let view = ClientViewId(name.to_string());
            mux.register_client(Arc::new(ClientId::new()), Arc::new(view.clone()));
            view
        };
        let views = [view("one"), view("two")];
        (mux, domain, window_id, views)
    }

    const PANE_TEST_SIZE: TerminalSize = TerminalSize {
        rows: 24,
        cols: 80,
        pixel_width: 800,
        pixel_height: 480,
        dpi: 96,
    };

    /// Adds a tab of three panes, `first` and the two after it.
    fn add_three_panes(
        mux: &Arc<Mux>,
        domain: &FakeDomain,
        window_id: WindowId,
        first: PaneId,
    ) -> Arc<Tab> {
        let tab = Arc::new(Tab::new(&PANE_TEST_SIZE));
        let pane = FakePane::new(first, PANE_TEST_SIZE, domain.id);
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        for index in 0..2 {
            let pane = FakePane::new(first + index + 1, PANE_TEST_SIZE, domain.id);
            mux.add_pane(&pane).unwrap();
            tab.split_and_insert(index, SplitRequest::default(), pane)
                .unwrap();
        }
        tab
    }

    #[test]
    fn a_closed_pane_leaves_each_client_in_its_own_neighbor() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let (mux, domain, window_id, [one, two]) = mux_with_two_views();
        let _guard = TestMuxGuard;
        let mut first = 1001;
        // The mux closes a pane its tab still holds, as for the close key, or
        // the tab drops it first, as when its shell exits.
        for tab_drops_it in [false, true] {
            // The closed pane, its neighbor, and where the other client is.
            for (closed, neighbor, elsewhere) in [(0, 1, 2), (1, 0, 2), (2, 1, 0)] {
                let tab = add_three_panes(&mux, &domain, window_id, first);
                let active = |view: &ClientViewId| {
                    mux.get_active_pane_id_for_tab_for_client(view, window_id, tab.tab_id())
                };
                let enter = |view: &ClientViewId, index: usize| {
                    mux.set_active_pane_for_client_view(
                        view,
                        window_id,
                        tab.tab_id(),
                        first + index,
                    )
                    .unwrap()
                };
                enter(&one, closed);
                enter(&two, elsewhere);
                // The tab's own active pane is where the other client is.
                tab.set_active_idx_no_notify(elsewhere);
                if tab_drops_it {
                    assert!(tab.kill_pane(first + closed));
                    // The mux still has the pane, but it left the tab.
                    assert_ne!(active(&one), Some(first + closed));
                    assert!(active(&one).is_some());
                    while mux.get_pane(first + closed).is_some() {
                        executor.tick().unwrap();
                    }
                } else {
                    mux.remove_pane(first + closed);
                }
                assert_eq!(active(&one), Some(first + neighbor));
                assert_eq!(active(&two), Some(first + elsewhere));
                first += 10;
            }
        }
    }

    #[test]
    fn no_client_is_given_a_pane_that_is_gone_or_elsewhere() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let (mux, domain, window_id, [one, two]) = mux_with_two_views();
        let _guard = TestMuxGuard;
        let active = |view: &ClientViewId, tab: &Arc<Tab>| {
            mux.get_active_pane_id_for_tab_for_client(view, window_id, tab.tab_id())
        };
        let enter = |view: &ClientViewId, tab: &Arc<Tab>, pane_id: PaneId| {
            mux.set_active_pane_for_client_view(view, window_id, tab.tab_id(), pane_id)
                .unwrap()
        };

        // Two panes close before the tab drops either.
        let tab = add_three_panes(&mux, &domain, window_id, 1101);
        enter(&one, &tab, 1101);
        {
            let _pruning_waits = crate::activity::Activity::new();
            mux.remove_pane(1101);
            assert_eq!(active(&one, &tab), Some(1102));
            mux.remove_pane(1102);
            assert!(tab.contains_pane(1101) && tab.contains_pane(1102));
            assert_eq!(active(&one, &tab), Some(1103));
        }

        // A pane that hears of a close already finds the replacement.
        let tab = add_three_panes(&mux, &domain, window_id, 1111);
        enter(&one, &tab, 1112);
        let seen = Arc::new(Mutex::new(None));
        {
            let (seen, one, tab_id) = (Arc::clone(&seen), one.clone(), tab.tab_id());
            mux.subscribe(move |notification| {
                if let MuxNotification::PaneRemoved(1112) = notification {
                    *seen.lock() =
                        Mux::get().get_active_pane_id_for_tab_for_client(&one, window_id, tab_id);
                }
                true
            });
        }
        mux.remove_pane(1112);
        assert_eq!(*seen.lock(), Some(1111));

        // A pane moved to another tab lives on there.
        let tab = add_three_panes(&mux, &domain, window_id, 1121);
        enter(&one, &tab, 1122);
        let moved = tab.remove_pane(1122).unwrap();
        assert!(mux.get_pane(1122).is_some());
        assert_eq!(active(&one, &tab), Some(1121));
        let other = Arc::new(Tab::new(&PANE_TEST_SIZE));
        other.assign_pane(&moved);
        mux.add_tab_and_active_pane(&other).unwrap();
        mux.add_tab_to_window(&other, window_id).unwrap();
        assert_eq!(active(&two, &other), Some(1122));

        // A zoomed pane is every client's until the zoom ends.
        let tab = add_three_panes(&mux, &domain, window_id, 1131);
        enter(&one, &tab, 1131);
        enter(&two, &tab, 1133);
        tab.set_active_idx_no_notify(0);
        tab.set_zoomed(true);
        assert_eq!(active(&one, &tab), Some(1131));
        assert_eq!(active(&two, &tab), Some(1131));
        assert_eq!(
            mux.resolve_active_pane(Some(&two), window_id, tab.tab_id(), true)
                .map(|pane| pane.pane_id()),
            Some(1133)
        );
        tab.set_zoomed(false);
        assert_eq!(active(&two, &tab), Some(1133));
    }

    #[test]
    fn signs_of_an_opencode_panes_session_last_until_an_observation_uses_them() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize::default();
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let add = |id: PaneId, name: &str| {
            let pane =
                FakePane::new_detected(id, size, domain.id, "OC | One", "/tmp", name, &[name]);
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let mut metadata = sample_agent_metadata(&format!("agent-{id}"));
            metadata.launch_cmd = name.to_string();
            mux.set_agent_metadata(id, metadata).unwrap();
            id
        };
        let (one, two, claude) = (
            add(191, "opencode"),
            add(192, "opencode"),
            add(193, "claude"),
        );

        mux.note_opencode_title_change(one);
        let left_at = mux.opencode_view(one).unwrap().left_at;
        assert!(left_at.is_some());
        // The first change is when the pane left its session.
        mux.note_opencode_title_change(one);
        assert_eq!(mux.opencode_view(one).unwrap().left_at, left_at);
        mux.note_opencode_send(one, "hello");
        let view = mux.opencode_view(one).unwrap();
        assert_eq!(view.title, "OC | One");
        assert_eq!(
            view.sent.as_ref().unwrap().0,
            crate::agent::message_sha256("hello")
        );

        // A newer send outlives an observation that used the older one.
        let used = mux.opencode_panes.lock()[&one].clone();
        mux.note_opencode_send(one, "again");
        mux.settle_opencode_pane(one, &used);
        let view = mux.opencode_view(one).unwrap();
        assert_eq!(view.left_at, None);
        assert_eq!(
            view.sent.as_ref().unwrap().0,
            crate::agent::message_sha256("again")
        );

        // The same text sent to both, even once used, tells neither apart.
        mux.note_opencode_send(two, "again");
        let used = mux.opencode_panes.lock()[&two].clone();
        mux.settle_opencode_pane(two, &used);
        assert_eq!(mux.opencode_view(one).unwrap().sent, None);

        mux.note_opencode_title_change(claude);
        mux.note_opencode_send(claude, "hello");
        assert!(!mux.opencode_panes.lock().contains_key(&claude));
    }

    #[test]
    fn a_grok_that_asks_for_a_permission_waits_on_the_user() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let observed = |id: PaneId, title: &str| {
            let pane =
                FakePane::new_detected(id, size, domain.id, title, "/tmp/grok", "grok", &["grok"]);
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let mut metadata = sample_agent_metadata(&format!("grok_{id}"));
            metadata.launch_cmd = "grok".to_string();
            mux.set_agent_metadata(id, metadata).unwrap();
            // The session records a tool call that waits like one that runs.
            let mut runtime = mux.agent_runtime_by_pane.read()[&id].clone();
            runtime.harness = crate::agent::AgentHarness::Grok;
            runtime.turn_state = crate::agent::AgentTurnState::WaitingOnAgent;
            mux.agent_screen(id, &runtime).apply(&mut runtime, None);
            mux.agent_runtime_by_pane
                .write()
                .insert(id, runtime.clone());
            runtime
        };

        let waiting = observed(171, GROK_BLOCKED_TITLE);
        assert_eq!(
            (waiting.turn_state.clone(), waiting.turn_phase.as_deref()),
            (
                crate::agent::AgentTurnState::WaitingOnUser,
                Some("waiting for a decision")
            )
        );
        assert!(crate::agent::input_blocked_reason(&waiting).is_some());
        assert!(matches!(
            mux.agent_input_box(171),
            AgentInputBox::Blocked(_)
        ));

        let working = observed(172, GROK_WORKING_TITLE);
        assert_eq!(
            working.turn_state,
            crate::agent::AgentTurnState::WaitingOnAgent
        );
        assert_eq!(
            mux.agent_input_box(172),
            AgentInputBox::GrokTranscriptFocused
        );
        FAKE_PANE_WRITES.lock().clear();
        mux.focus_grok_input_box(172).unwrap();
        assert_eq!(*FAKE_PANE_WRITES.lock(), b" ");
    }

    #[test]
    fn an_agy_turn_its_screen_shows_stopped_is_waiting_on_the_user() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut pane_ids = Vec::new();
        for (id, title) in [
            (161, AGY_IDLE_TITLE),
            (162, AGY_WORKING_TITLE),
            (163, AGY_QUEUED_TITLE),
            (164, AGY_SURVEY_TITLE),
        ] {
            let pane =
                FakePane::new_detected(id, size, domain.id, title, "/tmp/agy", "agy", &["agy"]);
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let mut metadata = sample_agent_metadata(title);
            metadata.launch_cmd = "agy".to_string();
            mux.set_agent_metadata(pane.pane_id(), metadata).unwrap();
            pane_ids.push(pane.pane_id());
        }
        // The transcript's last record is the user's input, with no end.
        let observe = |pane_id: PaneId, generation: u64| {
            let mut runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
            runtime.harness = crate::agent::AgentHarness::Agy;
            runtime.turn_state = crate::agent::AgentTurnState::WaitingOnAgent;
            runtime.turn_phase = Some("working".to_string());
            runtime.last_turn_completed_at = None;
            runtime.observed_turn = Some(crate::agent::AgentObservedTurn {
                provider_turn_id: "conversation:5263".to_string(),
                outcome: AgentObservedTurnOutcome::Running,
                started_at: Some(Utc::now()),
                completed_at: None,
                started_cursor: Some(5263),
                latest_cursor: Some(5263),
                primary_user_message_sha256: None,
                user_message_count: 1,
                final_message: None,
            });
            mux.agent_observer_state_by_pane
                .write()
                .entry(pane_id)
                .or_default();
            mux.apply_agent_observer_update(AgentObserverUpdate {
                pane_id,
                generation,
                process: mux.observed_process(pane_id),
                runtime,
                queue_delay: Duration::ZERO,
                refresh_elapsed: Duration::ZERO,
                schedule_trailing_refresh: false,
                observed_stamps: None,
                opencode_settled: None,
            });
            mux.agent_runtime_by_pane.read()[&pane_id].clone()
        };

        let stopped = observe(pane_ids[0], 1);
        assert_eq!(stopped.status, crate::agent::AgentStatus::Idle);
        assert_eq!(
            stopped.turn_state,
            crate::agent::AgentTurnState::WaitingOnUser
        );
        let stopped_at = stopped.last_turn_completed_at.unwrap();
        // A later refresh of the same stopped turn keeps when it stopped.
        let again = observe(pane_ids[0], 2);
        assert_eq!(again.last_turn_completed_at, Some(stopped_at));
        assert_eq!(again.observed_turn.unwrap().completed_at, Some(stopped_at));

        let working = observe(pane_ids[1], 1);
        assert_eq!(working.status, crate::agent::AgentStatus::Busy);
        assert_eq!(
            working.turn_state,
            crate::agent::AgentTurnState::WaitingOnAgent
        );
        // A hint that replaces "esc to cancel" mid-turn does not end it.
        let queued = observe(pane_ids[2], 1);
        assert_eq!(queued.status, crate::agent::AgentStatus::Busy);
        // agy's feedback survey replaces the input box after a turn ends.
        let survey = observe(pane_ids[3], 1);
        assert_eq!(survey.status, crate::agent::AgentStatus::Idle);
        assert_eq!(
            survey.turn_state,
            crate::agent::AgentTurnState::WaitingOnUser
        );
        // A send skips the survey first.
        assert_eq!(mux.agent_input_box(pane_ids[3]), AgentInputBox::AgySurvey);
        FAKE_PANE_WRITES.lock().clear();
        mux.skip_agy_feedback_survey(pane_ids[3]).unwrap();
        assert_eq!(std::mem::take(&mut *FAKE_PANE_WRITES.lock()), b"0");
        assert_eq!(mux.agent_input_box(pane_ids[0]), AgentInputBox::Ready);
    }

    #[test]
    fn an_agy_out_of_quota_holds_messages_until_it_resets_then_closes_its_menu() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let temp = TempDir::new().unwrap();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut add_agent = |id: PaneId, title: &str, last_step: DateTime<Utc>| {
            let pane =
                FakePane::new_detected(id, size, domain.id, title, "/tmp/agy", "agy", &["agy"]);
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let mut metadata = sample_agent_metadata(&id.to_string());
            metadata.launch_cmd = "agy".to_string();
            mux.set_agent_metadata(pane.pane_id(), metadata).unwrap();
            let transcript = temp.path().join(format!("{id}.jsonl"));
            std::fs::write(
                &transcript,
                serde_json::json!({"step_index": 12085, "type": "USER_INPUT",
                    "created_at": last_step.to_rfc3339()})
                .to_string()
                    + "\n",
            )
            .unwrap();
            let mut runtimes = mux.agent_runtime_by_pane.write();
            let runtime = runtimes.get_mut(&pane.pane_id()).unwrap();
            runtime.alive = true;
            runtime.harness = AgentHarness::Agy;
            runtime.turn_state = AgentTurnState::WaitingOnAgent;
            runtime.session_path = Some(transcript.to_string_lossy().into());
            pane.pane_id()
        };
        // The warning says 4:51 PM, which is ahead for a turn that failed
        // now and long past for one that failed days ago.
        let out = add_agent(171, AGY_QUOTA_TITLE, Utc::now());
        let reset = add_agent(172, AGY_QUOTA_TITLE, Utc::now() - chrono::Duration::days(3));
        let idle = add_agent(173, AGY_IDLE_TITLE, Utc::now());

        // agy drew the menu because the turn ended.
        let runtime = mux.agent_runtime_by_pane.read()[&out].clone();
        assert!(mux.agent_screen(out, &runtime).turn_stopped);

        match mux.agent_input_box(out) {
            AgentInputBox::Blocked(reason) => {
                assert!(
                    reason.starts_with(
                        "agy is out of quota: You've reached your Google AI Ultra quota limit. \
                         Resets "
                    ) && reason.ends_with(" at 4:52 PM."),
                    "{reason}"
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(mux.agent_input_box(reset), AgentInputBox::AgyQuotaMenu);

        // Esc, and only where the menu is open.
        FAKE_PANE_WRITES.lock().clear();
        mux.close_agy_quota_menu(idle).unwrap();
        assert_eq!(std::mem::take(&mut *FAKE_PANE_WRITES.lock()), b"");
        mux.close_agy_quota_menu(reset).unwrap();
        assert_eq!(std::mem::take(&mut *FAKE_PANE_WRITES.lock()), b"\x1b");
    }

    #[test]
    fn a_devin_turn_its_screen_shows_stopped_is_waiting_on_the_user() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut pane_ids = Vec::new();
        for (id, title) in [(171, DEVIN_IDLE_TITLE), (172, DEVIN_WORKING_TITLE)] {
            let pane = FakePane::new_detected(
                id,
                size,
                domain.id,
                title,
                "/tmp/devin",
                "devin",
                &["devin"],
            );
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let mut metadata = sample_agent_metadata(title);
            metadata.launch_cmd = "devin".to_string();
            mux.set_agent_metadata(pane.pane_id(), metadata).unwrap();
            pane_ids.push(pane.pane_id());
        }
        // The session's last message is the user's input: Devin wrote no end
        // for a turn interrupted while it generated.
        let observe = |pane_id: PaneId| {
            let mut runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
            runtime.harness = crate::agent::AgentHarness::Devin;
            runtime.turn_state = crate::agent::AgentTurnState::WaitingOnAgent;
            runtime.turn_phase = Some("working".to_string());
            runtime.last_turn_completed_at = None;
            runtime.observed_turn = Some(crate::agent::AgentObservedTurn {
                provider_turn_id: "almondine-continent:129".to_string(),
                outcome: AgentObservedTurnOutcome::Running,
                started_at: Some(Utc::now()),
                completed_at: None,
                started_cursor: Some(203),
                latest_cursor: Some(203),
                primary_user_message_sha256: None,
                user_message_count: 1,
                final_message: None,
            });
            mux.agent_observer_state_by_pane
                .write()
                .entry(pane_id)
                .or_default();
            mux.apply_agent_observer_update(AgentObserverUpdate {
                pane_id,
                generation: 1,
                process: mux.observed_process(pane_id),
                runtime,
                queue_delay: Duration::ZERO,
                refresh_elapsed: Duration::ZERO,
                schedule_trailing_refresh: false,
                observed_stamps: None,
                opencode_settled: None,
            });
            mux.agent_runtime_by_pane.read()[&pane_id].clone()
        };
        let idle = observe(pane_ids[0]);
        assert_eq!(idle.status, crate::agent::AgentStatus::Idle);
        assert_eq!(idle.turn_state, crate::agent::AgentTurnState::WaitingOnUser);
        let working = observe(pane_ids[1]);
        assert_eq!(working.status, crate::agent::AgentStatus::Busy);
    }

    #[test]
    fn a_steer_codex_left_in_its_composer_is_submitted_after_the_turn() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        // Open the event store before the observer also writes to it: a read
        // that times out while a slow disk creates it counts as input.
        mux.agent_event_store.read_page(0, 1).unwrap();
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let pane = FakePane::new_detected(
            160,
            size,
            domain.id,
            CODEX_COMPOSER_TITLE,
            "/tmp/codex-steer",
            "codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("steered"))
            .unwrap();
        let set_turn = |turn_state| {
            let mut runtimes = mux.agent_runtime_by_pane.write();
            let runtime = runtimes.get_mut(&pane_id).unwrap();
            runtime.alive = true;
            runtime.harness = AgentHarness::Codex;
            runtime.transport = AgentTransport::CodexAppServerTui;
            runtime.turn_state = turn_state;
        };
        let steer_then_finish = |typed_meanwhile: bool| {
            FAKE_PANE_WRITES.lock().clear();
            set_turn(AgentTurnState::WaitingOnAgent);
            mux.note_codex_steer(pane_id);
            if typed_meanwhile {
                mux.record_agent_input_generation(pane_id, "keyboard");
            }
            set_turn(AgentTurnState::WaitingOnUser);
            mux.submit_codex_steer_left_in_composer(pane_id);
            std::mem::take(&mut *FAKE_PANE_WRITES.lock())
        };

        // The turn ended without the steer, which waits in the composer.
        assert_eq!(steer_then_finish(false), b"\r");
        // Someone typed into the pane since, so the text may be theirs.
        assert_eq!(steer_then_finish(true), b"");
        // An idle agent is not being steered, so nothing is followed.
        FAKE_PANE_WRITES.lock().clear();
        set_turn(AgentTurnState::WaitingOnUser);
        mux.note_codex_steer(pane_id);
        mux.submit_codex_steer_left_in_composer(pane_id);
        assert!(FAKE_PANE_WRITES.lock().is_empty());
    }

    #[test]
    fn a_claude_is_frozen_only_once_its_transcript_shows_the_turn_ended() {
        let mut runtime = AgentRuntimeSnapshot::new(&sample_agent_metadata("freeze"));
        runtime.alive = true;
        runtime.harness = AgentHarness::Claude;
        runtime.turn_state = AgentTurnState::WaitingOnAgent;
        // Claude may already report itself idle, but the transcript has not
        // recorded the turn's end.
        assert!(!may_freeze_after_turn(&runtime));
        runtime.turn_state = AgentTurnState::WaitingOnUser;
        assert!(may_freeze_after_turn(&runtime));
        runtime.harness = AgentHarness::Codex;
        assert!(!may_freeze_after_turn(&runtime));
    }

    #[test]
    fn claude_draft_blocks_input_only_while_someone_is_typing_it() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let add_agent = |pane: Arc<dyn Pane>, name: &str| {
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let mut metadata = sample_agent_metadata(name);
            metadata.launch_cmd = "claude".to_string();
            mux.set_agent_metadata(pane.pane_id(), metadata).unwrap();
            let mut runtimes = mux.agent_runtime_by_pane.write();
            let runtime = runtimes.get_mut(&pane.pane_id()).unwrap();
            runtime.alive = true;
            runtime.harness = AgentHarness::Claude;
            pane.pane_id()
        };
        let drafting = add_agent(
            FakePane::new_detected(
                146,
                size,
                domain.id,
                CLAUDE_DRAFT_TITLE,
                "/tmp/drafting",
                "claude",
                &["claude"],
            ),
            "drafting",
        );
        let empty = add_agent(FakePane::new(147, size, domain.id), "empty");
        let stale = add_agent(
            FakePane::new_detected(
                148,
                size,
                domain.id,
                CLAUDE_STALE_BOX_TITLE,
                "/tmp/stale",
                "claude",
                &["claude"],
            ),
            "stale",
        );

        assert_eq!(mux.agent_input_box(empty), AgentInputBox::Ready);
        // Text after a caret at the start of the box may be a draft, and
        // is one while someone is at the pane.
        let shown = "half a thought".to_string();
        assert_eq!(
            mux.agent_input_box(stale),
            AgentInputBox::ClaudeTextAfterCaret(shown.clone())
        );
        mux.record_agent_input_generation(stale, "mouse");
        assert_eq!(
            mux.agent_input_box(stale),
            AgentInputBox::Blocked(
                "the input box holds text the user is typing: the pane received mouse input \
                 0 s ago"
                    .to_string()
            )
        );
        mux.agent_input_by_pane.write().get_mut(&stale).unwrap().at =
            Instant::now().checked_sub(CLAUDE_DRAFT_IDLE);
        // Found to be left from an earlier drawing, that text is an empty
        // box; any other text is looked at again.
        mux.note_claude_stale_box_text(stale, shown);
        assert_eq!(mux.agent_input_box(stale), AgentInputBox::Ready);
        mux.note_claude_stale_box_text(stale, "other text".to_string());
        assert!(matches!(
            mux.agent_input_box(stale),
            AgentInputBox::ClaudeTextAfterCaret(_)
        ));
        // No input has reached the pane, so nobody is typing the draft.
        assert_eq!(
            mux.agent_input_box(drafting),
            AgentInputBox::IdleClaudeDraft
        );
        mux.record_agent_input_generation(drafting, "keyboard");
        assert_eq!(
            mux.agent_input_box(drafting),
            AgentInputBox::Blocked(
                "the input box holds text the user is typing: the pane received keyboard \
                 input 0 s ago"
                    .to_string()
            )
        );
        // The draft counts as left there once the pane has had no input for
        // a while.
        mux.agent_input_by_pane
            .write()
            .get_mut(&drafting)
            .unwrap()
            .at = Instant::now().checked_sub(CLAUDE_DRAFT_IDLE);
        assert_eq!(
            mux.agent_input_box(drafting),
            AgentInputBox::IdleClaudeDraft
        );
    }

    #[test]
    fn a_prompt_left_in_claudes_box_is_told_from_a_persons_text() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        FAKE_PANE_WRITES.lock().clear();
        let pane_id = 149;
        let pane = FakePane::new_detected(
            pane_id,
            size,
            domain.id,
            CLAUDE_LIVE_BOX_TITLE,
            "/tmp/live",
            "claude",
            &["claude"],
        );
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("live");
        metadata.launch_cmd = "claude".to_string();
        mux.set_agent_metadata(pane_id, metadata).unwrap();
        {
            let mut runtimes = mux.agent_runtime_by_pane.write();
            let runtime = runtimes.get_mut(&pane_id).unwrap();
            runtime.alive = true;
            runtime.harness = AgentHarness::Claude;
        }
        let show = |text: &str| *FAKE_BOX_TEXT.lock() = text.to_string();
        let ours = || mux.agent_input_box(pane_id) == AgentInputBox::UnsentPrompt;
        let prompt = "one\ntwo\nthree\nfour";
        let typed = || mux.note_typed_prompt(pane_id, "request", prompt);

        // Without a prompt of Wakterm's, any text is a person's.
        show(prompt);
        assert!(!ours());
        typed();
        assert!(ours());
        for text in ["one\ntwo\nthree\nfour, but wait", "half a thought"] {
            show(text);
            assert!(!ours(), "{text}");
        }

        // Drawn before Enter as a placeholder, only that one is ours.
        show("[Pasted text #2 +3 lines]");
        typed();
        mux.note_typed_prompt_drawn(pane_id);
        assert!(ours());
        show("[Pasted text #1 +3 lines]");
        assert!(!ours());

        // Drawn later, a placeholder counts until somebody else writes to
        // the pane, and unless it is the draft that was set aside.
        typed();
        assert!(mux.typed_prompt_undrawn(pane_id));
        mux.record_agent_input_generation(pane_id, "pasted");
        assert!(!ours());
        mux.note_draft_set_aside(pane_id);
        typed();
        assert!(!ours());
        typed();
        assert!(ours());
        assert!(!mux.typed_prompt_undrawn(pane_id));

        // Taking it out does not count as somebody typing.
        let inputs = mux.agent_input_generation(pane_id);
        assert!(smol::block_on(typed_prompt::take_back(pane_id)).unwrap());
        assert_eq!(FAKE_PANE_WRITES.lock().as_slice(), b"\x15\x7f\x15");
        assert_eq!(mux.agent_input_generation(pane_id), inputs);
        assert_eq!(mux.agent_input_box(pane_id), AgentInputBox::Ready);

        // A person's text is left alone.
        FAKE_PANE_WRITES.lock().clear();
        show("half a thought");
        typed();
        assert!(!smol::block_on(typed_prompt::take_back(pane_id)).unwrap());
        assert!(FAKE_PANE_WRITES.lock().is_empty());
    }

    #[test]
    fn a_prompt_in_groks_box_stays_ours_after_a_click_in_its_transcript() {
        use wakterm_term::input::{MouseButton, MouseEvent, MouseEventKind};
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        FAKE_PANE_WRITES.lock().clear();
        let pane_id = 173;
        let pane = FakePane::new_detected(
            pane_id,
            size,
            domain.id,
            GROK_LIVE_BOX_TITLE,
            "/tmp/grok",
            "grok",
            &["grok"],
        );
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("live_grok");
        metadata.launch_cmd = "grok".to_string();
        mux.set_agent_metadata(pane_id, metadata).unwrap();
        {
            let mut runtimes = mux.agent_runtime_by_pane.write();
            let runtime = runtimes.get_mut(&pane_id).unwrap();
            runtime.alive = true;
            runtime.harness = crate::agent::AgentHarness::Grok;
        }
        let click = MouseEvent {
            kind: MouseEventKind::Press,
            x: 3,
            y: 2,
            x_pixel_offset: 0,
            y_pixel_offset: 0,
            button: MouseButton::Left,
            modifiers: KeyModifiers::NONE,
        };

        // The box still shows nothing when Enter is due, and a click in the
        // transcript has the keyboard by the time the paste appears.
        FAKE_BOX_TEXT.lock().clear();
        mux.note_typed_prompt(pane_id, "request", "one\ntwo\nthree\nfour");
        mux.note_typed_prompt_drawn(pane_id);
        assert!(mux.typed_prompt_undrawn(pane_id));
        mux.record_agent_mouse_input(pane_id, &click);
        *FAKE_BOX_TEXT.lock() = "[Pasted: 4 lines]".to_string();
        assert_eq!(mux.agent_input_box(pane_id), AgentInputBox::UnsentPrompt);

        // The box gets the keyboard once, before the keys that clear it.
        assert!(smol::block_on(typed_prompt::focus_input_box(pane_id)).unwrap());
        assert!(smol::block_on(typed_prompt::focus_input_box(pane_id)).unwrap());
        assert_eq!(FAKE_PANE_WRITES.lock().as_slice(), b" ");
        FAKE_PANE_WRITES.lock().clear();
        assert!(smol::block_on(typed_prompt::take_back(pane_id)).unwrap());
        assert_eq!(FAKE_PANE_WRITES.lock().as_slice(), b" \x15\x7f\x15");
        assert!(mux.input_box_empty(pane_id));
    }

    #[test]
    fn enter_is_not_pressed_on_a_prompt_devin_opened_over_a_typed_message() {
        use crate::agent_admission::{AgentAdmissionCandidate, AgentPromptAdmissionRequest};
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let pane_id = 174;
        let pane = FakePane::new_detected(
            pane_id,
            size,
            domain.id,
            DEVIN_SCREEN_TITLE,
            "/tmp/devin",
            "devin",
            &["devin"],
        );
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("asking_devin");
        metadata.launch_cmd = "devin".to_string();
        metadata.adopted_pid = Some(4242);
        metadata.adopted_start_time = Some(1);
        mux.set_agent_metadata(pane_id, metadata).unwrap();
        let metadata = (*mux.get_agent_metadata_for_pane(pane_id).unwrap()).clone();
        let mut runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
        runtime.harness = crate::agent::AgentHarness::Devin;
        let candidate = AgentAdmissionCandidate {
            request: AgentPromptAdmissionRequest {
                request_id: "asked".into(),
                agent_id: metadata.agent_id.clone(),
                incarnation_id: crate::agent_admission::incarnation_id(&metadata).unwrap(),
                prompt: "work".into(),
                paste: true,
                return_final: false,
                timeout_ms: 0,
                mode: crate::agent_admission::AgentPromptMode::Steer,
            },
            pane_id,
            metadata,
            runtime,
            input_generation: 0,
            event_sequence: 0,
            event_stream_live: true,
        };

        FAKE_PANE_WRITES.lock().clear();
        *FAKE_BOX_TEXT.lock() = " \u{2514} $ mkdir d1\n\n\u{2503} Allow        \u{2190} \u{25fc} \
             \u{2192} Once     Exec(mkdir)\n  Bypass mode\n  Deny\n\n\u{2191}\u{2193} select \
             \u{b7} \u{21b5} confirm \u{b7} esc cancel"
            .to_string();
        assert!(mux.submit_admitted_prompt(&candidate).is_err());
        assert!(FAKE_PANE_WRITES.lock().is_empty());

        // A message of several lines, whose box the reader does not make
        // out, is submitted.
        let rule = "\u{2500}".repeat(8);
        *FAKE_BOX_TEXT.lock() = format!("{rule}\n\u{276d} work\n  more\n{rule}\nSWE-2 High");
        mux.submit_admitted_prompt(&candidate).unwrap();
        assert_eq!(FAKE_PANE_WRITES.lock().as_slice(), b"\r");
    }

    #[test]
    fn keys_typed_during_a_message_reach_the_box_after_it_in_order() {
        use agent_typing::{keep, start, step, write, Typed};
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let pane_id = 175;
        let pane = FakePane::new_detected(
            pane_id,
            size,
            domain.id,
            DEVIN_SCREEN_TITLE,
            "/tmp/devin",
            "devin",
            &["devin"],
        );
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("typed_devin");
        metadata.launch_cmd = "devin".to_string();
        mux.set_agent_metadata(pane_id, metadata).unwrap();
        {
            let mut runtimes = mux.agent_runtime_by_pane.write();
            runtimes.get_mut(&pane_id).unwrap().harness = crate::agent::AgentHarness::Devin;
        }
        let rule = "\u{2500}".repeat(8);
        let show = |text: &str| {
            *FAKE_BOX_TEXT.lock() = format!("{rule}\n\u{276d} {text}\n{rule}\nSWE-2 High");
        };
        let idle = "Ask Devin to build features, fix bugs, or work on your code";
        let dialog = "\u{2503} Allow\n  Deny\n\n\u{21b5} confirm \u{b7} esc cancel";
        let written = || String::from_utf8(std::mem::take(&mut *FAKE_PANE_WRITES.lock())).unwrap();
        // The steps of a hold's own task, without its pauses.
        let steps = |count: usize| {
            for _ in 0..count {
                if let Some(pause) = step(pane_id, id_of(pane_id)) {
                    std::thread::sleep(pause.min(Duration::from_millis(210)));
                }
            }
        };
        fn id_of(pane_id: PaneId) -> u64 {
            agent_typing::held_id(pane_id).unwrap_or_default()
        }
        written();

        // Nothing is kept without a message, or from Wakterm itself.
        show(idle);
        write(&pane, b"a").unwrap();
        assert_eq!(written(), "a");
        let held = start(pane_id, mux.incarnation_in(pane_id)).unwrap();
        assert!(start(pane_id, None).is_none());
        assert!(agent_typing::own(|| keep(pane_id, Typed::Paste("b".into()))).is_some());

        // While the message is typed and in the box, keys wait, but Ctrl-C
        // does not.
        for key in ["i", "s", "\r", "n"] {
            write(&pane, key.as_bytes()).unwrap();
        }
        write(&pane, b"\x03").unwrap();
        assert_eq!(written(), "\u{3}");
        mux.note_typed_prompt(pane_id, "request", "work");
        show("work");
        mux.note_typed_prompt_drawn(pane_id);
        held.submitted();
        steps(3);
        assert_eq!(written(), "");
        assert!(agent_typing::person_waits(pane_id));

        // A dialog in place of the box takes new keys but not the kept ones.
        *FAKE_BOX_TEXT.lock() = dialog.to_string();
        steps(3);
        write(&pane, b"1").unwrap();
        assert_eq!(written(), "1");

        // Once the box shows something else, they follow, Enter on its own.
        show(idle);
        steps(1);
        assert_eq!(written(), "is");
        write(&pane, b"o").unwrap();
        assert_eq!(written(), "");
        steps(4);
        assert_eq!(written(), "\rno");
        steps(2);
        assert_eq!(agent_typing::held_id(pane_id), None);
        write(&pane, b"z").unwrap();
        assert_eq!(written(), "z");
        // The hold is over, so its end changes nothing.
        let next = start(pane_id, mux.incarnation_in(pane_id)).unwrap();
        drop(held);
        write(&pane, b"x").unwrap();
        assert_eq!(written(), "");

        // A delivery that fails lets the keys through.
        drop(next);
        steps(2);
        assert_eq!(written(), "x");
        steps(1);

        // Keys for an agent that is gone do not reach what follows it.
        let last = start(pane_id, Some("gone".to_string())).unwrap();
        write(&pane, b"rm\r").unwrap();
        drop(last);
        steps(1);
        assert_eq!(written(), "");
        assert_eq!(agent_typing::held_id(pane_id), None);
    }

    #[test]
    fn closed_claude_dialog_no_longer_marks_the_agent_busy() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(144, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("dialog"))
            .unwrap();

        let observe = |generation: u64, phase: &str| {
            let mut runtime = AgentRuntimeSnapshot::new(&sample_agent_metadata("dialog"));
            runtime.harness = crate::agent::AgentHarness::Claude;
            runtime.transport = crate::agent::AgentTransport::ObservedPty;
            runtime.alive = true;
            runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
            runtime.turn_phase = Some(phase.to_string());
            runtime.session_path = Some("/tmp/claude-dialog.jsonl".to_string());
            crate::agent::finalize_runtime_snapshot(&mut runtime);
            mux.apply_agent_observer_update(AgentObserverUpdate {
                pane_id,
                generation,
                process: mux.observed_process(pane_id),
                runtime,
                queue_delay: Duration::ZERO,
                refresh_elapsed: Duration::ZERO,
                schedule_trailing_refresh: false,
                observed_stamps: None,
                opencode_settled: None,
            });
            mux.agent_runtime_by_pane.read()[&pane_id].clone()
        };

        let waiting = observe(1, "waiting for dialog open");
        assert_eq!(
            waiting.attention_reason.as_deref(),
            Some("approval-requested")
        );
        assert_eq!(waiting.status, crate::agent::AgentStatus::Busy);

        let idle = observe(2, "idle");
        assert_eq!(idle.attention_reason, None);
        assert_eq!(idle.status, crate::agent::AgentStatus::Idle);
    }

    #[test]
    fn a_registered_agent_is_not_given_a_session_another_agent_follows() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut panes = Vec::new();
        for (id, name) in [(144, "first"), (145, "second")] {
            let tab = Arc::new(Tab::new(&size));
            let pane = FakePane::new(id, size, domain.id);
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            mux.set_agent_metadata(pane.pane_id(), sample_agent_metadata(name))
                .unwrap();
            panes.push(pane.pane_id());
        }
        let session = "/tmp/shared-claude-session.jsonl";
        let observe = |pane_id| {
            mux.apply_agent_observer_update(AgentObserverUpdate {
                pane_id,
                generation: 1,
                process: mux.observed_process(pane_id),
                runtime: AgentRuntimeSnapshot {
                    harness: crate::agent::AgentHarness::Claude,
                    transport: crate::agent::AgentTransport::ObservedPty,
                    status: crate::agent::AgentStatus::Idle,
                    turn_state: crate::agent::AgentTurnState::WaitingOnUser,
                    alive: true,
                    foreground_process_name: Some("claude".to_string()),
                    tty_name: None,
                    last_input_at: None,
                    last_output_at: None,
                    last_progress_at: None,
                    last_turn_completed_at: None,
                    last_message_at: None,
                    observed_turn: None,
                    observed_at: Utc::now(),
                    session_path: Some(session.to_string()),
                    progress_summary: None,
                    harness_mode: None,
                    turn_phase: None,
                    attention_reason: None,
                    terminal_progress: wakterm_term::Progress::None,
                    observer_error: None,
                    background_job: None,
                    observer_started_at: None,
                    last_harness_refresh_at: None,
                    pane_reports: Default::default(),
                },
                queue_delay: Duration::ZERO,
                refresh_elapsed: Duration::ZERO,
                schedule_trailing_refresh: false,
                observed_stamps: None,
                opencode_settled: None,
            });
            mux.agent_runtime_by_pane
                .read()
                .get(&pane_id)
                .cloned()
                .unwrap()
        };

        let first = observe(panes[0]);
        assert_eq!(first.session_path.as_deref(), Some(session));
        assert_eq!(first.observer_error, None);
        // A second agent shown the same session keeps none, and says whose
        // it is; the first keeps it.
        let second = observe(panes[1]);
        assert_eq!(second.session_path, None);
        assert!(
            second
                .observer_error
                .as_deref()
                .is_some_and(|error| error.contains("agent first")),
            "{:?}",
            second.observer_error
        );
        assert_eq!(observe(panes[0]).session_path.as_deref(), Some(session));
    }

    #[test]
    fn observer_refresh_notifies_tab_title_changed_when_session_attach_changes_icon_state() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(143, size, domain.id);
        let pane_id = pane.pane_id();
        let tab_id = tab.tab_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("refresh"))
            .unwrap();

        let title_changes = std::sync::Arc::new(Mutex::new(0usize));
        let title_changes_for_sub = std::sync::Arc::clone(&title_changes);
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::TabTitleChanged { tab_id: changed, .. } if changed == tab_id)
            {
                *title_changes_for_sub.lock() += 1;
            }
            true
        });

        *title_changes.lock() = 0;

        mux.apply_agent_observer_update(AgentObserverUpdate {
            pane_id,
            generation: 1,
            process: mux.observed_process(pane_id),
            runtime: AgentRuntimeSnapshot {
                harness: crate::agent::AgentHarness::Codex,
                transport: crate::agent::AgentTransport::ObservedPty,
                status: crate::agent::AgentStatus::Starting,
                turn_state: crate::agent::AgentTurnState::WaitingOnUser,
                alive: true,
                foreground_process_name: Some("/usr/bin/codex".to_string()),
                tty_name: Some("/dev/pts/1".to_string()),
                last_input_at: None,
                last_output_at: None,
                last_progress_at: None,
                last_turn_completed_at: None,
                last_message_at: None,
                observed_turn: None,
                observed_at: Utc.with_ymd_and_hms(2026, 3, 29, 15, 24, 39).unwrap(),
                session_path: Some("/tmp/codex-session.jsonl".to_string()),
                progress_summary: Some("done".to_string()),
                harness_mode: Some("default".to_string()),
                turn_phase: Some("final_answer".to_string()),
                attention_reason: None,
                terminal_progress: wakterm_term::Progress::None,
                observer_error: None,
                background_job: None,
                observer_started_at: None,
                last_harness_refresh_at: None,
                pane_reports: Default::default(),
            },
            queue_delay: Duration::ZERO,
            refresh_elapsed: Duration::ZERO,
            schedule_trailing_refresh: false,
            observed_stamps: None,
            opencode_settled: None,
        });

        assert_eq!(*title_changes.lock(), 1);
    }

    #[test]
    fn repeated_output_throttles_harness_refresh() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-throttle.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/throttle-project\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"commentary\"}}\n"
            ),
        )
        .unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            147,
            size,
            domain.id,
            "codex",
            "/tmp/throttle-project",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(
            pane_id,
            AgentMetadata {
                agent_id: "agent-throttle".to_string(),
                name: "throttle".to_string(),
                launch_cmd: "codex".to_string(),
                declared_cwd: "/tmp/throttle-project".to_string(),
                adopted_pid: None,
                adopted_start_time: None,
                created_at: Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap(),
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                launch_supervisor: None,
                codex_app_server: None,
            },
        )
        .unwrap();

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.last_harness_refresh_at)
                    .is_some()
            },
            "initial harness refresh",
        );

        let first_refresh = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.last_harness_refresh_at)
            .expect("initial harness refresh");

        mux.record_agent_output(pane_id);
        let throttled_refresh = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.last_harness_refresh_at)
            .expect("throttled harness refresh timestamp");
        assert_eq!(throttled_refresh, first_refresh);

        std::thread::sleep(AGENT_HARNESS_REFRESH_THROTTLE + Duration::from_millis(50));
        mux.record_agent_output(pane_id);
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.last_harness_refresh_at)
                    .map(|refreshed_at| refreshed_at > first_refresh)
                    .unwrap_or(false)
            },
            "throttled harness refresh",
        );
        let refreshed_again = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.last_harness_refresh_at)
            .expect("refresh after throttle window");
        assert!(refreshed_again > first_refresh);

        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
    }

    #[test]
    fn confirmed_observer_burst_is_throttled_with_one_trailing_refresh() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let pane_id = 9_001;
        let mut metadata = sample_agent_metadata("lossless-observer");
        metadata.adopted_pid = Some(std::process::id());
        metadata.adopted_start_time = Some(1);
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = crate::agent::AgentHarness::Codex;
        runtime.session_path = Some("/tmp/nonexistent-lossless-session.jsonl".to_string());

        mux.schedule_agent_observer_refresh(
            pane_id,
            &metadata,
            &runtime,
            AgentRefreshPolicy::Throttled,
            true,
        );
        mux.schedule_agent_observer_refresh(
            pane_id,
            &metadata,
            &runtime,
            AgentRefreshPolicy::Throttled,
            true,
        );

        let states = mux.agent_observer_state_by_pane.read();
        let state = states.get(&pane_id).unwrap();
        assert_eq!(state.latest_generation, 1);
        assert_eq!(state.inflight_generation, Some(1));
        assert!(state.pending_request.is_none());
        assert!(state.trailing_refresh_scheduled);
    }

    #[test]
    fn shared_timer_dispatches_trailing_refresh() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let pane_id = 10_000;
        mux.agent_observer_state_by_pane.write().insert(
            pane_id,
            AgentObserverState {
                trailing_refresh_scheduled: true,
                ..AgentObserverState::default()
            },
        );
        mux.agent_observer_timer_tx.send(pane_id).unwrap();

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_observer_state_by_pane
                    .read()
                    .get(&pane_id)
                    .is_some_and(|state| !state.trailing_refresh_scheduled)
            },
            "shared trailing refresh timer",
        );
    }

    // Binding a Codex session to its exact process reads /proc.
    #[cfg(target_os = "linux")]
    #[test]
    fn trailing_refresh_publishes_final_despite_recent_refresh_without_reads() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-trailing.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-trailing\",\"cwd\":\"/tmp/trailing\"}}\n",
                "{\"ordinal\":1,\"type\":\"event_msg\",\"timestamp\":\"2026-09-18T01:52:16Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-trailing\"}}\n"
            ),
        ).unwrap();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        // Isolate the outstanding timer: no later filesystem hint may rescue it.
        {
            let mut watcher = mux.agent_artifact_watcher.lock();
            watcher.discovery.take();
            watcher.confirmed.take();
        }
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let process = LocalProcessInfo::with_root_pid(std::process::id()).unwrap();
        let (mut pane, _) = FakePane::new_detected_counted(
            159,
            size,
            domain.id,
            "codex",
            "/tmp/trailing",
            "/usr/bin/codex",
            &["codex"],
        );
        let info = Arc::get_mut(&mut pane)
            .unwrap()
            .foreground_process_info
            .as_mut()
            .unwrap();
        info.pid = process.pid;
        info.start_time = process.start_time;
        let pane: Arc<dyn Pane> = pane;
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("trailing-final");
        metadata.launch_cmd = "codex".to_string();
        metadata.declared_cwd = "/tmp/trailing".to_string();
        metadata.adopted_pid = Some(std::process::id());
        metadata.adopted_start_time = Some(process.start_time);
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.session_path = Some(session.to_string_lossy().into_owned());
        runtime.alive = true;
        runtime.turn_state = crate::agent::AgentTurnState::WaitingOnAgent;
        mux.install_agent_metadata_runtime_without_process_identity(
            pane_id,
            metadata.clone(),
            runtime.clone(),
        )
        .unwrap();
        mux.agent_event_store
            .writer()
            .unwrap()
            .observe_agent(&metadata, &runtime, None)
            .unwrap();
        let baseline = mux.agent_event_store.latest_sequence();
        mux.agent_observer_state_by_pane
            .write()
            .insert(pane_id, AgentObserverState::default());
        mux.schedule_trailing_agent_observer_refresh(pane_id);
        // Let the timer become due without executing its main-thread callback.
        std::thread::sleep(AGENT_HARNESS_REFRESH_THROTTLE + Duration::from_millis(50));
        // A refresh just ran while this timer was already scheduled. The final
        // arrived afterward, so this outstanding pass must still read it.
        mux.agent_observer_state_by_pane
            .write()
            .get_mut(&pane_id)
            .unwrap()
            .last_requested_at = Some(Utc::now());
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&session)
            .unwrap();
        file.write_all(b"{\"ordinal\":2,\"type\":\"event_msg\",\"timestamp\":\"2026-09-18T01:53:26.676Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-trailing\",\"last_agent_message\":\"done\"}}\n").unwrap();
        file.sync_data().unwrap();
        // Only pump callbacks and read the in-memory result, never inspect/list.
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .is_some_and(|runtime| {
                        runtime.turn_state == crate::agent::AgentTurnState::WaitingOnUser
                    })
            },
            "trailing final without incidental reads",
        );
        let events = mux
            .agent_event_store
            .read_page(baseline, 100)
            .unwrap()
            .events;
        assert!(events.iter().any(|event| {
            event.kind == crate::agent_event::AgentEventKind::TurnFinal
                && event.turn_id.as_deref() == Some("turn-trailing")
                && event.text.as_deref() == Some("done")
        }));
        assert!(events.iter().any(|event| {
            event.kind == crate::agent_event::AgentEventKind::TurnStateChanged
                && event.turn_state.as_deref() == Some("waiting_on_user")
        }));
    }

    #[test]
    fn record_agent_output_preserves_mirrored_harness_for_remote_pane() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(148, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let metadata = AgentMetadata {
            agent_id: "remote-claude".to_string(),
            name: "remote_claude".to_string(),
            launch_cmd:
                "claude --dangerously-skip-permissions --add-dir /home/mihai --add-dir /code"
                    .to_string(),
            declared_cwd: "/code/application".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc.with_ymd_and_hms(2026, 4, 3, 16, 27, 0).unwrap(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        mux.set_mirrored_agent_metadata(pane_id, Some(&metadata));

        assert!(matches!(
            mux.cached_agent_harness_for_pane(pane_id),
            Some(crate::agent::AgentHarness::Claude)
        ));

        mux.record_agent_output(pane_id);

        assert!(matches!(
            mux.cached_agent_harness_for_pane(pane_id),
            Some(crate::agent::AgentHarness::Claude)
        ));
    }

    #[test]
    fn restore_agent_metadata_queues_initial_harness_refresh() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-restore-agent.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/restore-agent-project\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"commentary\"}}\n"
            ),
        )
        .unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            150,
            size,
            domain.id,
            "codex",
            "/tmp/restore-agent-project",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        mux.restore_agent_metadata(
            pane_id,
            AgentMetadata {
                agent_id: "agent-restore".to_string(),
                name: "restore".to_string(),
                launch_cmd: "codex".to_string(),
                declared_cwd: "/tmp/restore-agent-project".to_string(),
                adopted_pid: None,
                adopted_start_time: None,
                created_at: Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap(),
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                launch_supervisor: None,
                codex_app_server: None,
            },
        )
        .unwrap();

        let initial_refresh = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.last_harness_refresh_at);
        assert_eq!(initial_refresh, None);

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.last_harness_refresh_at)
                    .is_some()
            },
            "async restored agent refresh",
        );

        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
    }

    #[test]
    fn list_agents_does_not_refresh_adopted_observer_synchronously() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-list-agents.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/list-agents-project\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"commentary\"}}\n"
            ),
        )
        .unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            148,
            size,
            domain.id,
            "codex",
            "/tmp/list-agents-project",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(
            pane_id,
            AgentMetadata {
                agent_id: "agent-list-agents".to_string(),
                name: "list-agents".to_string(),
                launch_cmd: "codex".to_string(),
                declared_cwd: "/tmp/list-agents-project".to_string(),
                adopted_pid: None,
                adopted_start_time: None,
                created_at: Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap(),
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                launch_supervisor: None,
                codex_app_server: None,
            },
        )
        .unwrap();

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.last_harness_refresh_at)
                    .is_some()
            },
            "initial list_agents harness refresh",
        );

        let first_refresh = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.last_harness_refresh_at)
            .expect("initial harness refresh");

        std::thread::sleep(AGENT_HARNESS_REFRESH_THROTTLE + Duration::from_millis(50));

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        assert_eq!(
            agents[0].runtime.last_harness_refresh_at,
            Some(first_refresh)
        );

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.last_harness_refresh_at)
                    .map(|refreshed_at| refreshed_at > first_refresh)
                    .unwrap_or(false)
            },
            "async list_agents observer refresh",
        );

        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
    }

    #[test]
    fn list_agents_cached_does_not_refresh_adopted_observer() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-list-agents-cached.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/list-agents-cached-project\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"commentary\"}}\n"
            ),
        )
        .unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            149,
            size,
            domain.id,
            "codex",
            "/tmp/list-agents-cached-project",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(
            pane_id,
            AgentMetadata {
                agent_id: "agent-list-agents-cached".to_string(),
                name: "list-agents-cached".to_string(),
                launch_cmd: "codex".to_string(),
                declared_cwd: "/tmp/list-agents-cached-project".to_string(),
                adopted_pid: None,
                adopted_start_time: None,
                created_at: Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap(),
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                launch_supervisor: None,
                codex_app_server: None,
            },
        )
        .unwrap();

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.last_harness_refresh_at)
                    .is_some()
            },
            "initial cached list harness refresh",
        );

        let first_refresh = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.last_harness_refresh_at)
            .expect("initial harness refresh");

        std::thread::sleep(AGENT_HARNESS_REFRESH_THROTTLE + Duration::from_millis(50));

        let agents = mux.list_agents_cached();
        assert_eq!(agents.len(), 1);
        assert_eq!(
            agents[0].runtime.last_harness_refresh_at,
            Some(first_refresh)
        );
        assert_eq!(
            mux.agent_runtime_by_pane
                .read()
                .get(&pane_id)
                .and_then(|runtime| runtime.last_harness_refresh_at),
            Some(first_refresh)
        );

        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
    }

    #[test]
    fn refresh_agent_runtime_for_tab_queues_observer_refresh() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-refresh-tab.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/refresh-tab-project\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"commentary\"}}\n"
            ),
        )
        .unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            149,
            size,
            domain.id,
            "codex",
            "/tmp/refresh-tab-project",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(
            pane_id,
            AgentMetadata {
                agent_id: "agent-refresh-tab".to_string(),
                name: "refresh-tab".to_string(),
                launch_cmd: "codex".to_string(),
                declared_cwd: "/tmp/refresh-tab-project".to_string(),
                adopted_pid: None,
                adopted_start_time: None,
                created_at: Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap(),
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                launch_supervisor: None,
                codex_app_server: None,
            },
        )
        .unwrap();

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.last_harness_refresh_at)
                    .is_some()
            },
            "initial tab harness refresh",
        );

        let first_refresh = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.last_harness_refresh_at)
            .expect("initial harness refresh");

        std::thread::sleep(AGENT_HARNESS_REFRESH_THROTTLE + Duration::from_millis(50));

        mux.refresh_agent_runtime_for_tab(tab.tab_id());
        let queued_refresh = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.last_harness_refresh_at)
            .expect("queued harness refresh timestamp");
        assert_eq!(queued_refresh, first_refresh);

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.last_harness_refresh_at)
                    .map(|refreshed_at| refreshed_at > first_refresh)
                    .unwrap_or(false)
            },
            "async tab observer refresh",
        );

        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
    }

    #[test]
    fn detected_harness_panes_are_listed_without_adoption() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            145,
            size,
            domain.id,
            "codex",
            "/tmp/wakterm",
            "/usr/bin/codex",
            &["codex", "-a", "never"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        let agent = &agents[0];
        assert!(matches!(agent.origin, AgentOrigin::Detected));
        assert_eq!(agent.metadata.name, "wakterm_codex");
        assert_eq!(agent.metadata.launch_cmd, "codex -a never");
        assert_eq!(agent.metadata.declared_cwd, "/tmp/wakterm");
        assert_eq!(agent.pane_id, pane_id);
        assert_eq!(agent.workspace, DEFAULT_WORKSPACE);
        assert_eq!(agent.detection_source.as_deref(), Some("proc+title"));
        assert_eq!(agent.runtime.harness, crate::agent::AgentHarness::Codex);
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
    }

    #[test]
    fn pending_auto_adoption_reuses_process_evidence_across_output_and_listing() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let (pane, process_info_calls) = FakePane::new_detected_counted(
            152,
            size,
            domain.id,
            "codex",
            "/tmp/pending-candidate",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        let pane_for_tab: Arc<dyn Pane> = pane;
        tab.assign_pane(&pane_for_tab);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        mux.record_agent_output(pane_id);
        for _ in 0..4 {
            mux.record_agent_output(pane_id);
            let _ = mux.list_agents();
            let _ = mux.list_agents_cached();
        }

        assert_eq!(process_info_calls.load(Ordering::SeqCst), 1);
        assert!(mux.agent_adoption_candidates.read().contains_key(&pane_id));
        assert!(mux
            .agent_observer_state_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|state| state.inflight_generation.is_some()));
    }

    #[test]
    fn observer_confirmation_adopts_once_from_cached_candidate() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let (pane, process_info_calls) = FakePane::new_detected_counted(
            153,
            size,
            domain.id,
            "codex",
            "/tmp/confirm-once",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        let pane_for_tab: Arc<dyn Pane> = pane;
        let tab_id = tab.tab_id();
        tab.assign_pane(&pane_for_tab);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let title_changes = Arc::new(Mutex::new(0usize));
        let title_changes_for_sub = Arc::clone(&title_changes);
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::TabTitleChanged { tab_id: changed, .. } if changed == tab_id) {
                *title_changes_for_sub.lock() += 1;
            }
            true
        });

        mux.record_agent_output(pane_id);
        *title_changes.lock() = 0;
        let mut runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("cached candidate runtime");
        runtime.session_path = Some("/tmp/confirmed-session.jsonl".to_string());
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        let update = AgentObserverUpdate {
            pane_id,
            generation: 1,
            process: mux.observed_process(pane_id),
            runtime,
            queue_delay: Duration::ZERO,
            refresh_elapsed: Duration::ZERO,
            schedule_trailing_refresh: false,
            observed_stamps: None,
            opencode_settled: None,
        };

        mux.apply_agent_observer_update(update);
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_some());
        assert_eq!(*title_changes.lock(), 1);
        let process_calls_after_adoption = process_info_calls.load(Ordering::SeqCst);

        let adopted_runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("adopted runtime");
        mux.apply_agent_observer_update(AgentObserverUpdate {
            pane_id,
            generation: 1,
            process: mux.observed_process(pane_id),
            runtime: adopted_runtime,
            queue_delay: Duration::ZERO,
            refresh_elapsed: Duration::ZERO,
            schedule_trailing_refresh: false,
            observed_stamps: None,
            opencode_settled: None,
        });

        assert!(mux.get_agent_metadata_for_pane(pane_id).is_some());
        assert_eq!(*title_changes.lock(), 1);
        assert_eq!(
            process_info_calls.load(Ordering::SeqCst),
            process_calls_after_adoption
        );
    }

    #[test]
    fn observer_confirmation_discards_replaced_process_incarnation() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let (pane, _) = FakePane::new_detected_counted(
            154,
            size,
            domain.id,
            "codex",
            "/tmp/replaced-incarnation",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        let pane_for_tab: Arc<dyn Pane> = pane;
        tab.assign_pane(&pane_for_tab);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.record_agent_output(pane_id);

        let (mut replacement, _) = FakePane::new_detected_counted(
            pane_id,
            size,
            domain.id,
            "codex",
            "/tmp/replaced-incarnation",
            "/usr/bin/codex",
            &["codex"],
        );
        Arc::get_mut(&mut replacement)
            .expect("replacement pane is uniquely owned")
            .foreground_process_info
            .as_mut()
            .expect("replacement process info")
            .pid = 2;
        Arc::get_mut(&mut replacement)
            .expect("replacement pane is uniquely owned")
            .foreground_process_info
            .as_mut()
            .expect("replacement process info")
            .start_time = 2;
        mux.panes
            .write()
            .insert(pane_id, replacement as Arc<dyn Pane>);

        let mut runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("cached candidate runtime");
        runtime.session_path = Some("/tmp/stale-session.jsonl".to_string());
        mux.apply_agent_observer_update(AgentObserverUpdate {
            pane_id,
            generation: 1,
            // Made for the replaced process.
            process: Some((1, 1)),
            runtime,
            queue_delay: Duration::ZERO,
            refresh_elapsed: Duration::ZERO,
            schedule_trailing_refresh: false,
            observed_stamps: None,
            opencode_settled: None,
        });

        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
        assert!(!mux.detected_agent_panes.read().contains(&pane_id));
        assert!(!mux.agent_adoption_candidates.read().contains_key(&pane_id));
    }

    #[test]
    fn title_only_evidence_never_adopts_a_session() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_title_only(155, size, domain.id, "codex", "/tmp/title-only");
        let pane_id = pane.pane_id();
        let pane_for_tab: Arc<dyn Pane> = pane;
        tab.assign_pane(&pane_for_tab);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        assert!(matches!(agents[0].origin, AgentOrigin::Detected));
        let mut runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("title candidate runtime");
        runtime.session_path = Some("/tmp/title-only-session.jsonl".to_string());
        mux.apply_agent_observer_update(AgentObserverUpdate {
            pane_id,
            generation: 1,
            process: mux.observed_process(pane_id),
            runtime,
            queue_delay: Duration::ZERO,
            refresh_elapsed: Duration::ZERO,
            schedule_trailing_refresh: false,
            observed_stamps: None,
            opencode_settled: None,
        });

        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
        assert!(!mux.detected_agent_panes.read().contains(&pane_id));
    }

    #[test]
    fn codex_restore_intent_uses_confirmed_runtime_and_concrete_process_command() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let session_id = "00000000-0000-4000-8000-000000000004";
        let pane = FakePane::new_detected(
            209,
            size,
            domain.id,
            "codex",
            "/code/alias",
            "/usr/local/bin/codex",
            &["/usr/local/bin/codex", "-a", "never", "resume", session_id],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let session_dir = tempfile::tempdir().unwrap();
        let session_path = session_dir.path().join("rollout.jsonl");
        std::fs::write(
            &session_path,
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{session_id}\"}}}}\n"),
        )
        .unwrap();
        let mut metadata = sample_agent_metadata("alias");
        metadata.launch_cmd = "co".to_string();
        mux.set_agent_metadata(pane_id, metadata.clone()).unwrap();
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.alive = true;
        runtime.session_path = Some(session_path.to_string_lossy().into_owned());
        mux.agent_runtime_by_pane.write().insert(pane_id, runtime);

        let (harness, restored, restored_session_id) =
            mux.agent_restore_intent_for_pane(pane_id).unwrap();
        assert_eq!(harness, AgentHarness::Codex);
        assert_eq!(restored_session_id, session_id);
        assert_eq!(restored.launch_cmd, "/usr/local/bin/codex -a never");
        assert_eq!(restored.agent_id, metadata.agent_id);
    }

    #[test]
    fn claude_restore_intent_uses_confirmed_runtime_and_concrete_process_command() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let session_id = "00000000-0000-4000-8000-000000000005";
        let pane = FakePane::new_detected(
            213,
            size,
            domain.id,
            "claude",
            "/code/alias",
            "/home/mihai/.local/bin/claude",
            &[
                "/home/mihai/.local/bin/claude",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/home/mihai",
                "--resume",
                session_id,
            ],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let session_dir = tempfile::tempdir().unwrap();
        let session_path = session_dir.path().join(format!("{session_id}.jsonl"));
        std::fs::write(
            &session_path,
            format!("{{\"type\":\"user\",\"sessionId\":\"{session_id}\"}}\n"),
        )
        .unwrap();
        let mut metadata = sample_agent_metadata("alias");
        metadata.launch_cmd = "cl".to_string();
        mux.set_agent_metadata(pane_id, metadata.clone()).unwrap();
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Claude;
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.alive = true;
        runtime.session_path = Some(session_path.to_string_lossy().into_owned());
        mux.agent_runtime_by_pane.write().insert(pane_id, runtime);

        let (harness, restored, restored_session_id) =
            mux.agent_restore_intent_for_pane(pane_id).unwrap();
        assert_eq!(harness, AgentHarness::Claude);
        assert_eq!(restored_session_id, session_id);
        assert_eq!(
            restored.launch_cmd,
            "/home/mihai/.local/bin/claude --dangerously-skip-permissions --add-dir /home/mihai"
        );
        assert_eq!(restored.agent_id, metadata.agent_id);
    }

    #[test]
    fn codex_restore_handshake_binds_only_the_expected_provider_session() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let matching_session = tempfile::tempdir().unwrap();
        let matching_path = matching_session.path().join("rollout.jsonl");
        std::fs::write(
            &matching_path,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-match\"}}\n",
        )
        .unwrap();

        let matching_window = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let matching_tab = Arc::new(Tab::new(&size));
        let matching_pane = FakePane::new_detected(
            210,
            size,
            domain.id,
            "codex",
            "/tmp/codex-restore-match",
            "/usr/bin/codex",
            &["codex"],
        );
        let matching_pane_id = matching_pane.pane_id();
        let matching_tab_id = matching_tab.tab_id();
        matching_tab.assign_pane(&matching_pane);
        mux.add_tab_and_active_pane(&matching_tab).unwrap();
        mux.add_tab_to_window(&matching_tab, matching_window)
            .unwrap();

        let matching_metadata = sample_agent_metadata("restore-match");
        mux.register_agent_restore_intent(
            matching_pane_id,
            AgentHarness::Codex,
            matching_metadata.clone(),
            "session-match".to_string(),
        )
        .unwrap();
        // The reply the user had seen before the restart stays seen.
        let seen_at = Utc::now();
        mux.restore_agent_attention_seen_at(matching_pane_id, seen_at);
        mux.detected_agent_panes.write().insert(matching_pane_id);
        let mut matching_runtime = AgentRuntimeSnapshot::new(&matching_metadata);
        matching_runtime.transport = crate::agent::AgentTransport::ObservedPty;
        matching_runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
        matching_runtime.session_path = Some(matching_path.to_string_lossy().into_owned());
        mux.agent_runtime_by_pane
            .write()
            .insert(matching_pane_id, matching_runtime.clone());
        let matching_candidate = AgentAdoptionCandidate {
            pane_id: matching_pane_id,
            harness: crate::agent::AgentHarness::Codex,
            declared_cwd: matching_metadata.declared_cwd.clone(),
            launch_cmd: matching_metadata.launch_cmd.clone(),
            foreground_pid: Some(1),
            process_start_time: Some(1),
            launch_supervisor: None,
            created_at: matching_metadata.created_at,
            tab_id: matching_tab_id,
            window_id: matching_window,
            workspace: DEFAULT_WORKSPACE.to_string(),
            domain_id: domain.id,
            detection_source: "restore-test".to_string(),
        };
        mux.agent_adoption_candidates
            .write()
            .insert(matching_pane_id, matching_candidate.clone());

        // A candidate detected from a process the pane no longer runs keeps
        // the restore pending for the next detection.
        let stale_candidate = AgentAdoptionCandidate {
            foreground_pid: Some(2),
            ..matching_candidate.clone()
        };
        assert_eq!(
            mux.complete_pending_agent_restore(
                matching_pane_id,
                stale_candidate,
                matching_runtime.clone(),
            ),
            AgentRestoreOutcome::Pending
        );
        assert!(mux
            .pending_agent_restores
            .read()
            .contains_key(&matching_pane_id));

        assert_eq!(
            mux.complete_pending_agent_restore(
                matching_pane_id,
                matching_candidate,
                matching_runtime,
            ),
            AgentRestoreOutcome::Completed
        );
        assert_eq!(
            mux.get_agent_metadata_for_pane(matching_pane_id)
                .as_deref()
                .map(|metadata| metadata.name.as_str()),
            Some("restore-match")
        );
        assert!(!mux
            .pending_agent_restores
            .read()
            .contains_key(&matching_pane_id));
        assert_eq!(mux.agent_attention_seen_at(matching_pane_id), Some(seen_at));

        let mismatching_session = tempfile::tempdir().unwrap();
        let mismatching_path = mismatching_session.path().join("rollout.jsonl");
        std::fs::write(
            &mismatching_path,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-other\"}}\n",
        )
        .unwrap();

        let mismatching_window = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mismatching_tab = Arc::new(Tab::new(&size));
        let mismatching_pane = FakePane::new_detected(
            211,
            size,
            domain.id,
            "codex",
            "/tmp/codex-restore-mismatch",
            "/usr/bin/codex",
            &["codex"],
        );
        let mismatching_pane_id = mismatching_pane.pane_id();
        let mismatching_tab_id = mismatching_tab.tab_id();
        mismatching_tab.assign_pane(&mismatching_pane);
        mux.add_tab_and_active_pane(&mismatching_tab).unwrap();
        mux.add_tab_to_window(&mismatching_tab, mismatching_window)
            .unwrap();

        let mismatching_metadata = sample_agent_metadata("restore-mismatch");
        mux.register_agent_restore_intent(
            mismatching_pane_id,
            AgentHarness::Codex,
            mismatching_metadata.clone(),
            "session-expected".to_string(),
        )
        .unwrap();
        mux.detected_agent_panes.write().insert(mismatching_pane_id);
        let mut mismatching_runtime = AgentRuntimeSnapshot::new(&mismatching_metadata);
        mismatching_runtime.transport = crate::agent::AgentTransport::ObservedPty;
        mismatching_runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
        mismatching_runtime.session_path = Some(mismatching_path.to_string_lossy().into_owned());
        mux.agent_runtime_by_pane
            .write()
            .insert(mismatching_pane_id, mismatching_runtime.clone());
        let mismatching_candidate = AgentAdoptionCandidate {
            pane_id: mismatching_pane_id,
            harness: crate::agent::AgentHarness::Codex,
            declared_cwd: mismatching_metadata.declared_cwd.clone(),
            launch_cmd: mismatching_metadata.launch_cmd.clone(),
            foreground_pid: Some(1),
            process_start_time: Some(1),
            launch_supervisor: None,
            created_at: mismatching_metadata.created_at,
            tab_id: mismatching_tab_id,
            window_id: mismatching_window,
            workspace: DEFAULT_WORKSPACE.to_string(),
            domain_id: domain.id,
            detection_source: "restore-test".to_string(),
        };
        mux.agent_adoption_candidates
            .write()
            .insert(mismatching_pane_id, mismatching_candidate.clone());
        let toasts = Arc::new(Mutex::new(Vec::new()));
        let toasts_for_sub = Arc::clone(&toasts);
        mux.subscribe(move |notification| {
            if let MuxNotification::Alert {
                pane_id,
                alert: wakterm_term::Alert::ToastNotification { title, body, .. },
            } = notification
            {
                toasts_for_sub.lock().push((pane_id, title, body));
            }
            true
        });

        assert_eq!(
            mux.complete_pending_agent_restore(
                mismatching_pane_id,
                mismatching_candidate,
                mismatching_runtime,
            ),
            AgentRestoreOutcome::Failed
        );
        // Resuming into a different session is reported, never silent.
        let toasts = toasts.lock();
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].0, mismatching_pane_id);
        assert_eq!(
            toasts[0].1.as_deref(),
            Some(format!("Could not restore {}", mismatching_metadata.name).as_str())
        );
        assert!(toasts[0].2.contains("opened session"), "{}", toasts[0].2);
        assert!(mux
            .get_agent_metadata_for_pane(mismatching_pane_id)
            .is_none());
        assert!(!mux
            .pending_agent_restores
            .read()
            .contains_key(&mismatching_pane_id));
        assert!(!mux
            .detected_agent_panes
            .read()
            .contains(&mismatching_pane_id));
        assert!(mux
            .list_agents()
            .iter()
            .all(|agent| agent.pane_id != mismatching_pane_id));
    }

    #[test]
    fn claude_restore_handshake_binds_the_exact_provider_session() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let _config = TestConfigGuard::new_with_auto_adopt("identity", "", true);
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let session_id = "00000000-0000-4000-8000-000000000009";
        let session_dir = tempfile::tempdir().unwrap();
        let session_path = session_dir.path().join(format!("{session_id}.jsonl"));
        std::fs::write(
            &session_path,
            format!("{{\"type\":\"mode\",\"sessionId\":\"{session_id}\"}}\n"),
        )
        .unwrap();

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            214,
            size,
            domain.id,
            "claude",
            "/tmp/claude-restore-match",
            "/home/mihai/.local/bin/claude",
            &["claude", "--resume", session_id],
        );
        let pane_id = pane.pane_id();
        let tab_id = tab.tab_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut metadata = sample_agent_metadata("claude-restore-match");
        metadata.launch_cmd = "claude --dangerously-skip-permissions".to_string();
        mux.register_agent_restore_intent(
            pane_id,
            AgentHarness::Claude,
            metadata.clone(),
            session_id.to_string(),
        )
        .unwrap();
        mux.detected_agent_panes.write().insert(pane_id);
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Claude;
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.session_path = Some(session_path.to_string_lossy().into_owned());
        mux.agent_runtime_by_pane.write().insert(pane_id, runtime);
        let candidate = AgentAdoptionCandidate {
            pane_id,
            harness: AgentHarness::Claude,
            declared_cwd: metadata.declared_cwd.clone(),
            launch_cmd: metadata.launch_cmd.clone(),
            foreground_pid: Some(1),
            process_start_time: Some(1),
            launch_supervisor: None,
            created_at: metadata.created_at,
            tab_id,
            window_id,
            workspace: DEFAULT_WORKSPACE.to_string(),
            domain_id: domain.id,
            detection_source: "restore-test".to_string(),
        };
        mux.agent_adoption_candidates
            .write()
            .insert(pane_id, candidate);

        // Listing the agents before the restore completes finds the same
        // session, and completes the restore rather than adopting the pane as
        // a new agent, which would drop the restored one.
        let listed = mux.list_agents();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].metadata.agent_id, metadata.agent_id);
        assert_eq!(
            mux.get_agent_metadata_for_pane(pane_id)
                .as_deref()
                .map(|metadata| metadata.name.as_str()),
            Some("claude-restore-match")
        );
        assert!(!mux.pending_agent_restores.read().contains_key(&pane_id));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pending_codex_restore_observes_with_persisted_cwd() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-pending-restore.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"pending-session\",\"cwd\":\"/tmp/pending-restore\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_complete\"}}\n"
            ),
        )
        .unwrap();
        let other_session = temp.path().join("rollout-other.jsonl");
        std::fs::write(
            &other_session,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"other-session\",\"cwd\":\"/tmp/pending-restore\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:01Z\",\"payload\":{\"type\":\"task_complete\"}}\n"
            ),
        )
        .unwrap();
        std::fs::File::open(&session)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        std::fs::File::open(&other_session)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(2))
            .unwrap();
        let _open_session = std::fs::File::open(&session).unwrap();
        let _open_other_session = std::fs::File::open(&other_session).unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let mut process = LocalProcessInfo::with_root_pid(std::process::id()).unwrap();
        process.name = "codex".to_string();
        process.executable = PathBuf::from("/usr/bin/codex");
        process.argv = vec![
            "codex".to_string(),
            "resume".to_string(),
            "pending-session".to_string(),
        ];
        process.cwd = PathBuf::from("/tmp/pending-restore");
        let pane: Arc<dyn Pane> = Arc::new(FakePane {
            id: 212,
            size: Mutex::new(size),
            domain_id: domain.id,
            title: "codex".to_string(),
            cwd: Some(FakePane::test_file_url("/tmp/pending-restore/")),
            foreground_process_name: Some("/usr/bin/codex".to_string()),
            foreground_process_info: Some(process),
            #[cfg(target_os = "linux")]
            foreground_process_root_pid: None,
            foreground_process_info_calls: None,
            submitted_prompts: None,
        });
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut metadata = sample_agent_metadata("pending-restore");
        metadata.declared_cwd = "/tmp/pending-restore".to_string();
        mux.register_agent_restore_intent(
            pane_id,
            AgentHarness::Codex,
            metadata.clone(),
            "pending-session".to_string(),
        )
        .unwrap();

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        assert!(matches!(agents[0].origin, AgentOrigin::Detected));
        assert_eq!(agents[0].metadata.declared_cwd, "/tmp/pending-restore/");

        wait_for_main_thread_work(
            &executor,
            || mux.get_agent_metadata_for_pane(pane_id).is_some(),
            "pending Codex restore confirmation",
        );
        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }

        let restored = mux.get_agent_metadata_for_pane(pane_id).unwrap();
        assert_eq!(restored.name, metadata.name);
        assert_eq!(restored.declared_cwd, metadata.declared_cwd);
        assert!(!mux.pending_agent_restores.read().contains_key(&pane_id));
        assert_eq!(
            mux.agent_runtime_by_pane
                .read()
                .get(&pane_id)
                .and_then(|runtime| runtime.session_path.as_deref())
                .map(Path::new),
            Some(session.as_path())
        );
    }

    #[test]
    fn confirmed_harnesses_keep_provider_identity_during_auto_adoption() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let cases = [
            (155, "agy", "/usr/bin/agy", crate::agent::AgentHarness::Agy),
            (
                156,
                "claude",
                "/usr/bin/claude",
                crate::agent::AgentHarness::Claude,
            ),
            (
                157,
                "codex",
                "/usr/bin/codex",
                crate::agent::AgentHarness::Codex,
            ),
            (
                158,
                "gemini",
                "/usr/bin/gemini",
                crate::agent::AgentHarness::Gemini,
            ),
            (
                159,
                "opencode",
                "/usr/bin/opencode",
                crate::agent::AgentHarness::Opencode,
            ),
        ];

        for (pane_id, title, process_name, harness) in cases {
            let tab = Arc::new(Tab::new(&size));
            let pane = FakePane::new_detected(
                pane_id,
                size,
                domain.id,
                title,
                &format!("/tmp/confirmed-{title}"),
                process_name,
                &[title],
            );
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            mux.record_agent_output(pane_id);

            let mut runtime = mux
                .agent_runtime_by_pane
                .read()
                .get(&pane_id)
                .cloned()
                .expect("provider candidate runtime");
            runtime.harness = harness.clone();
            runtime.session_path = Some(format!("/tmp/{title}-session"));
            runtime.transport = crate::agent::AgentTransport::ObservedPty;
            mux.apply_agent_observer_update(AgentObserverUpdate {
                pane_id,
                generation: 1,
                process: mux.observed_process(pane_id),
                runtime,
                queue_delay: Duration::ZERO,
                refresh_elapsed: Duration::ZERO,
                schedule_trailing_refresh: false,
                observed_stamps: None,
                opencode_settled: None,
            });

            let metadata = mux
                .get_agent_metadata_for_pane(pane_id)
                .expect("confirmed harness metadata");
            assert_eq!(infer_harness(&metadata.launch_cmd, None), harness);
            assert_eq!(metadata.adopted_pid, Some(1));
            assert_eq!(metadata.adopted_start_time, Some(1));
        }
    }

    #[test]
    fn filesystem_artifact_event_triggers_detected_agent_adoption() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected_in_this_process(
            157,
            size,
            domain.id,
            "codex",
            "/tmp/filesystem-watcher-project",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let session_dir = temp.path().join("2026").join("03").join("21");
        std::fs::create_dir_all(&session_dir).unwrap();
        let session = session_dir.join("rollout-filesystem-watcher.jsonl");
        mux.record_agent_output(pane_id);
        assert!(mux.agent_adoption_candidates.read().contains_key(&pane_id));
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.last_harness_refresh_at)
                    .is_some()
            },
            "initial observer refresh before filesystem event",
        );
        // The watch is set up on the watcher's own thread, and a write made
        // before it is in place is never reported, as on macOS.
        {
            let watcher = mux.agent_artifact_watcher.lock();
            assert!(watcher
                .discovery_panes_by_root
                .values()
                .any(|panes| panes.contains(&pane_id)));
            watcher.flush();
        }

        std::fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/filesystem-watcher-project\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-21T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-21T12:00:01Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"commentary\"}}\n"
            ),
        )
        .unwrap();
        // A Codex holds the rollout it writes open.
        let _open_session = std::fs::File::open(&session).unwrap();

        wait_for_main_thread_work(
            &executor,
            || mux.get_agent_metadata_for_pane(pane_id).is_some(),
            "filesystem watcher detected agent adoption",
        );

        assert_eq!(
            mux.get_agent_metadata_for_pane(pane_id)
                .and_then(|metadata| metadata.adopted_pid),
            Some(this_process().0)
        );
        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn claude_background_job_rebinds_parked_window_and_attach_client() {
        use crate::agent_event::AgentEventKind;
        use std::os::unix::process::CommandExt;
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let _config = TestConfigGuard::new_with_auto_adopt("identity", "", true);
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("projects");
        let cwd = "/tmp/continued-claude";
        let project = root.join(cwd.replace('/', "-"));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(temp.path().join("sessions")).unwrap();
        struct Cleanup(std::process::Child);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
                unsafe {
                    std::env::remove_var("WAKTERM_AGENT_CLAUDE_DIR");
                }
            }
        }
        let spawn_claude = || {
            Cleanup(
                std::process::Command::new("sleep")
                    .arg0("claude")
                    .arg("60")
                    .spawn()
                    .unwrap(),
            )
        };
        let child = spawn_claude();
        let worker = spawn_claude();
        let mut worker = (
            LocalProcessInfo::with_root_pid(worker.0.id()).unwrap(),
            worker,
        );
        let mut harness = LocalProcessInfo::with_root_pid(child.0.id()).unwrap();
        harness.cwd = PathBuf::from(cwd);
        harness.process_group = 1;
        harness.controlling_tty = Some(1);
        let namespace = std::fs::read_link(format!("/proc/{}/ns/pid", harness.pid)).unwrap();
        // Claude identifies a process by its machine; a build sandbox has none.
        let Ok(machine_id) = std::fs::read_to_string("/etc/machine-id") else {
            return;
        };
        let session_a = "00000000-0000-4000-8000-0000000000a1";
        let session_b = "00000000-0000-4000-8000-0000000000b2";
        let path_a = project.join(format!("{session_a}.jsonl"));
        let path_b = project.join(format!("{session_b}.jsonl"));
        let job_id = "b2job";
        let registry = serde_json::json!({"pid": harness.pid, "procStart": harness.start_time.to_string(),
            "pidDomain": format!("linux:{}:{}", machine_id.trim(), namespace.to_string_lossy()), "sessionId": session_a,
            "cwd": cwd, "kind": "interactive"});
        let write_registry = |pid: u32, record: &serde_json::Value| {
            std::fs::write(
                temp.path().join("sessions").join(format!("{pid}.json")),
                serde_json::to_vec(record).unwrap(),
            )
            .unwrap();
        };
        write_registry(harness.pid, &registry);
        let user_record = |sid: &str, turn: &str, time: DateTime<Utc>| {
            serde_json::json!({"type":"user", "uuid":turn,
            "sessionId":sid, "cwd":cwd, "timestamp":time, "message":{"role":"user","content":"work"}})
        };
        let final_record = |sid: &str, turn: &str, text: &str, time: DateTime<Utc>| {
            serde_json::json!({"type":"assistant", "uuid":format!("{turn}-assistant"),
            "sessionId":sid, "cwd":cwd, "timestamp":time, "parentUuid":turn,
            "message":{"id":format!("msg-{turn}"),"role":"assistant","model":"claude", "stop_reason":"end_turn",
            "content":[{"type":"text","text":text}]}})
        };
        let append = |path: &Path, record: serde_json::Value| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            writeln!(file, "{record}").unwrap();
            file.sync_data().unwrap();
        };
        append(
            &path_a,
            user_record(
                session_a,
                "a-turn",
                Utc::now() - chrono::Duration::seconds(2),
            ),
        );
        append(
            &path_a,
            final_record(
                session_a,
                "a-turn",
                "from a",
                Utc::now() - chrono::Duration::seconds(1),
            ),
        );
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CLAUDE_DIR", &root);
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        mux.start_agent_event_runtime_epoch().unwrap();
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let pane_id = 16902;
        let (mut pane, _) = FakePane::new_detected_counted(
            pane_id,
            size,
            domain.id,
            "project",
            "/tmp/launcher",
            "/usr/bin/supervisor",
            &["supervisor", "--", "claude"],
        );
        Arc::get_mut(&mut pane)
            .unwrap()
            .foreground_process_info
            .as_mut()
            .unwrap()
            .children
            .insert(harness.pid, harness.clone());
        let pane: Arc<dyn Pane> = pane;
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        let window = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        mux.add_tab_to_window(&tab, window).unwrap();
        mux.record_agent_output(pane_id);
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.session_path.clone())
                    .as_deref()
                    == path_a.to_str()
            },
            "Claude bound to session A",
        );
        let metadata = mux.get_agent_metadata_for_pane(pane_id).unwrap();
        let incarnation = crate::agent_admission::incarnation_id(&metadata).unwrap();

        // Move the session to a background job forked as B, which starts
        // with a copy of A's history. The window keeps A as its sessionId.
        append(
            &path_b,
            user_record(
                session_b,
                "a-turn",
                Utc::now() - chrono::Duration::seconds(2),
            ),
        );
        append(
            &path_b,
            final_record(
                session_b,
                "a-turn",
                "from a",
                Utc::now() - chrono::Duration::seconds(1),
            ),
        );
        write_registry(
            worker.0.pid,
            &serde_json::json!({"pid": worker.0.pid, "procStart": worker.0.start_time.to_string(),
                "sessionId": session_b, "cwd": cwd, "kind": "bg", "jobId": job_id}),
        );
        let mut parked = registry.clone();
        parked["parkedJobId"] = serde_json::json!(job_id);
        write_registry(harness.pid, &parked);
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane.read()[&pane_id]
                    .session_path
                    .as_deref()
                    == path_b.to_str()
            },
            "parked window rebound to job session B",
        );
        // A write before the new session's watch is in place is seen only by
        // the slower poll, which tests do not run.
        mux.agent_artifact_watcher.lock().flush();
        let baseline = mux.agent_event_store.latest_sequence();
        append(
            &path_a,
            final_record(session_a, "late-a", "late a", Utc::now()),
        );
        append(&path_b, user_record(session_b, "b-turn", Utc::now()));
        append(
            &path_b,
            final_record(session_b, "b-turn", "from b", Utc::now()),
        );
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_event_store
                    .read_page(baseline, 100)
                    .unwrap()
                    .events
                    .iter()
                    .any(|event| {
                        event.kind == AgentEventKind::TurnFinal
                            && event.turn_id.as_deref() == Some("b-turn")
                    })
            },
            "Claude final from session B",
        );

        let metadata_after = mux.get_agent_metadata_for_pane(pane_id).unwrap();
        assert_eq!(metadata_after.agent_id, metadata.agent_id);
        let job = mux.agent_runtime_by_pane.read()[&pane_id]
            .background_job
            .clone()
            .expect("parked window reports its background job");
        assert_eq!(
            (job.job_id.as_str(), job.session_id.as_str()),
            (job_id, session_b)
        );
        assert!(job.hint.contains("`claude stop b2job`"), "{}", job.hint);
        assert!(
            job.hint.contains(&format!("--resume {session_b}`.")),
            "{}",
            job.hint
        );
        let events = mux
            .agent_event_store
            .read_page(baseline, 100)
            .unwrap()
            .events;
        for kind in [AgentEventKind::AssistantMessage, AgentEventKind::TurnFinal] {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.kind == kind
                        && event.text.as_deref() == Some("from b")
                        && event.incarnation_id == incarnation)
                    .count(),
                1
            );
        }
        assert!(!events
            .iter()
            .any(|event| matches!(event.text.as_deref(), Some("from a" | "late a"))));

        // `claude attach <job>` writes no registry record of its own.
        let attach = spawn_claude();
        let mut attach_process = LocalProcessInfo::with_root_pid(attach.0.id()).unwrap();
        attach_process.cwd = PathBuf::from(cwd);
        attach_process.process_group = 1;
        attach_process.controlling_tty = Some(1);
        attach_process.argv = vec!["claude".into(), "attach".into(), job_id.into()];
        let (mut pane, _) = FakePane::new_detected_counted(
            pane_id,
            size,
            domain.id,
            "project",
            "/tmp/launcher",
            "/usr/bin/supervisor",
            &["supervisor", "--", "claude"],
        );
        Arc::get_mut(&mut pane)
            .unwrap()
            .foreground_process_info
            .as_mut()
            .unwrap()
            .children
            .insert(attach_process.pid, attach_process.clone());
        mux.panes.write().insert(pane_id, pane);
        mux.record_agent_output(pane_id);
        mux.record_agent_output(pane_id);
        wait_for_main_thread_work(
            &executor,
            || {
                mux.get_agent_metadata_for_pane(pane_id)
                    .is_some_and(|metadata| metadata.adopted_pid == Some(attach_process.pid))
                    && mux.agent_runtime_by_pane.read()[&pane_id]
                        .session_path
                        .as_deref()
                        == path_b.to_str()
            },
            "attach client bound to job session B",
        );
        let attached = mux.get_agent_metadata_for_pane(pane_id).unwrap();
        let attached_incarnation = crate::agent_admission::incarnation_id(&attached).unwrap();
        let baseline = mux.agent_event_store.latest_sequence();
        append(&path_b, user_record(session_b, "c-turn", Utc::now()));
        append(
            &path_b,
            final_record(session_b, "c-turn", "from attach", Utc::now()),
        );
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_event_store
                    .read_page(baseline, 100)
                    .unwrap()
                    .events
                    .iter()
                    .any(|event| {
                        event.kind == AgentEventKind::TurnFinal
                            && event.text.as_deref() == Some("from attach")
                            && event.incarnation_id == attached_incarnation
                    })
            },
            "Claude final through the attach client",
        );
        let job = mux.agent_runtime_by_pane.read()[&pane_id]
            .background_job
            .clone()
            .expect("attach client reports its background job");
        assert!(
            job.hint.contains(&format!(
                "`claude --resume {session_b}` with your usual flags"
            )),
            "{}",
            job.hint
        );

        // Once the worker dies, the pane reports how to recover instead of
        // guessing a session.
        let jobs = temp.path().join("jobs").join(job_id);
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(
            jobs.join("state.json"),
            serde_json::to_vec(&serde_json::json!({"sessionId": session_b})).unwrap(),
        )
        .unwrap();
        worker.1 .0.kill().unwrap();
        worker.1 .0.wait().unwrap();
        wait_for_main_thread_work(
            &executor,
            || {
                mux.record_agent_output(pane_id);
                let runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
                runtime.background_job.is_none()
                    && runtime.observer_error.as_deref()
                        == Some(
                            format!(
                                "Claude background job {job_id} is not running. To continue the \
                                 conversation in this pane, run `claude --resume {session_b}` \
                                 with your usual flags."
                            )
                            .as_str(),
                        )
            },
            "dead background job recovery message",
        );
        assert_eq!(
            mux.agent_runtime_by_pane.read()[&pane_id].status,
            crate::agent::AgentStatus::Errored
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn supervised_claude_observation_admission_events_and_replacement() {
        use crate::agent_admission::{
            AgentAdmissionCapture, AgentAdmissionStatus, AgentPromptAdmissionRequest,
        };
        use crate::agent_event::AgentEventKind;
        use std::os::unix::process::CommandExt;
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let _config = TestConfigGuard::new_with_auto_adopt("identity", "", true);
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("projects");
        let cwd = "/tmp/supervised-claude";
        let project = root.join(cwd.replace('/', "-"));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(temp.path().join("sessions")).unwrap();
        struct Cleanup(std::process::Child);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
                unsafe {
                    std::env::remove_var("WAKTERM_AGENT_CLAUDE_DIR");
                }
            }
        }
        // A real process incarnation, with provider records supplied by the fixture.
        let child = Cleanup(
            std::process::Command::new("sleep")
                .arg0("claude")
                .arg("60")
                .spawn()
                .unwrap(),
        );
        let mut harness = LocalProcessInfo::with_root_pid(child.0.id()).unwrap();
        harness.cwd = PathBuf::from(cwd);
        harness.process_group = 1;
        harness.controlling_tty = Some(1);
        let namespace = std::fs::read_link(format!("/proc/{}/ns/pid", harness.pid)).unwrap();
        // Claude identifies a process by its machine; a build sandbox has none.
        let Ok(machine_id) = std::fs::read_to_string("/etc/machine-id") else {
            return;
        };
        let sid = "00000000-0000-4000-8000-000000000091";
        let session = project.join(format!("{sid}.jsonl"));
        let registry_path = temp
            .path()
            .join("sessions")
            .join(format!("{}.json", harness.pid));
        let registry = serde_json::json!({"pid": harness.pid, "procStart": harness.start_time.to_string(),
            "pidDomain": format!("linux:{}:{}", machine_id.trim(), namespace.to_string_lossy()), "sessionId": sid,
            "cwd": cwd, "kind": "interactive"});
        std::fs::write(&registry_path, serde_json::to_vec(&registry).unwrap()).unwrap();
        let user_record = |turn: &str, time: DateTime<Utc>| {
            serde_json::json!({"type":"user", "uuid":turn,
            "sessionId":sid, "cwd":cwd, "timestamp":time, "message":{"role":"user","content":"work"}})
        };
        let final_record = |turn: &str, time: DateTime<Utc>| {
            serde_json::json!({"type":"assistant", "uuid":format!("{turn}-assistant"),
            "sessionId":sid, "cwd":cwd, "timestamp":time, "parentUuid":turn,
            "message":{"id":format!("msg-{turn}"),"role":"assistant","model":"claude", "stop_reason":"end_turn",
            "content":[{"type":"text","text":"done"}]}})
        };
        let append = |record: serde_json::Value| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&session)
                .unwrap();
            writeln!(file, "{record}").unwrap();
            file.sync_data().unwrap();
        };
        append(user_record(
            "before",
            Utc::now() - chrono::Duration::seconds(2),
        ));
        append(final_record(
            "before",
            Utc::now() - chrono::Duration::seconds(1),
        ));
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CLAUDE_DIR", &root);
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        mux.start_agent_event_runtime_epoch().unwrap();
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let pane_id = 16901;
        let make_pane = |child: Option<LocalProcessInfo>| -> Arc<dyn Pane> {
            let (mut pane, _) = FakePane::new_detected_counted(
                pane_id,
                size,
                domain.id,
                "project",
                "/tmp/launcher",
                "/usr/bin/supervisor",
                &["supervisor", "--", "claude"],
            );
            let inner = Arc::get_mut(&mut pane).unwrap();
            if let Some(child) = child {
                inner
                    .foreground_process_info
                    .as_mut()
                    .unwrap()
                    .children
                    .insert(child.pid, child);
            }
            inner.submitted_prompts = Some(Mutex::new(Vec::new()));
            pane
        };
        let pane = make_pane(Some(harness.clone()));
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        let window = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        mux.add_tab_to_window(&tab, window).unwrap();
        mux.record_agent_output(pane_id);
        wait_for_main_thread_work(
            &executor,
            || mux.get_agent_metadata_for_pane(pane_id).is_some(),
            "supervised Claude adoption",
        );
        let metadata = mux.get_agent_metadata_for_pane(pane_id).unwrap();
        assert_eq!(metadata.adopted_pid, Some(harness.pid));
        assert_eq!(metadata.adopted_start_time, Some(harness.start_time));
        assert_eq!(
            metadata.launch_supervisor.as_deref(),
            Some("/usr/bin/supervisor")
        );
        assert_eq!(metadata.declared_cwd, cwd);
        let runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
        assert_eq!(runtime.transport, crate::agent::AgentTransport::ObservedPty);
        assert_eq!(runtime.status, crate::agent::AgentStatus::Idle);
        assert_eq!(runtime.session_path.as_deref(), session.to_str());
        let incarnation = crate::agent_admission::incarnation_id(&metadata).unwrap();
        assert_eq!(
            mux.agent_api_catalog().agents[0].incarnation_id.as_deref(),
            Some(incarnation.as_str())
        );

        // Explicit adoption uses the same process selection as automatic adoption.
        let mut explicit = (*metadata).clone();
        Mux::stamp_adopted_process_identity(
            &mut explicit,
            pane.get_foreground_process_info(CachePolicy::FetchImmediate)
                .as_ref(),
        );
        assert_eq!(explicit, *metadata);
        // Neither an old process record nor a namespace peer can confirm this pane.
        for (key, bad) in [
            ("procStart", serde_json::json!("0")),
            ("pidDomain", serde_json::json!("linux:other:pid:[1]")),
            ("cwd", serde_json::json!("/tmp/other")),
        ] {
            let mut invalid = registry.clone();
            invalid[key] = bad;
            std::fs::write(&registry_path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            let mut observed = runtime.clone();
            crate::agent::refresh_runtime_from_harness(&mut observed, &metadata);
            assert_eq!(
                observed.session_path, None,
                "{key} must not fall back to a cwd match"
            );
        }
        std::fs::write(&registry_path, serde_json::to_vec(&registry).unwrap()).unwrap();
        let request = AgentPromptAdmissionRequest {
            request_id: "supervised-prompt".into(),
            agent_id: metadata.agent_id.clone(),
            incarnation_id: incarnation.clone(),
            prompt: "work".into(),
            paste: true,
            return_final: false,
            timeout_ms: 0,
            mode: crate::agent_admission::AgentPromptMode::Idle,
        };
        let candidate = match mux.capture_agent_admission(request.clone()) {
            AgentAdmissionCapture::Candidate(candidate) => candidate.refresh(),
            AgentAdmissionCapture::Rejected(receipt) => panic!("{:?}", receipt),
        };
        assert!(mux.validate_agent_admission(&candidate).is_none());
        mux.write_admitted_prompt(&candidate).unwrap();
        // Typed is not submitted: a prompt taken back out of the box before
        // Enter leaves the agent waiting for input.
        assert!(mux.agent_runtime_by_pane.read()[&pane_id]
            .last_input_at
            .is_none());
        mux.submit_admitted_prompt(&candidate).unwrap();
        assert!(mux.agent_runtime_by_pane.read()[&pane_id]
            .last_input_at
            .is_some());
        let baseline = mux.agent_event_store.latest_sequence();
        append(user_record("after", Utc::now()));
        wait_for_main_thread_work(
            &executor,
            || mux.agent_runtime_by_pane.read()[&pane_id].status == crate::agent::AgentStatus::Busy,
            "Claude busy state",
        );
        let busy = match mux.capture_agent_admission(request.clone()) {
            AgentAdmissionCapture::Candidate(candidate) => candidate.refresh(),
            AgentAdmissionCapture::Rejected(receipt) => panic!("{:?}", receipt),
        };
        assert_eq!(
            mux.validate_agent_admission(&busy).unwrap().status,
            AgentAdmissionStatus::Busy
        );
        append(final_record("after", Utc::now()));
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_event_store
                    .read_page(baseline, 100)
                    .unwrap()
                    .events
                    .iter()
                    .any(|event| {
                        event.kind == AgentEventKind::TurnFinal
                            && event.turn_id.as_deref() == Some("after")
                    })
            },
            "durable Claude final",
        );
        wait_for_main_thread_work(
            &executor,
            || mux.agent_runtime_by_pane.read()[&pane_id].status == crate::agent::AgentStatus::Idle,
            "Claude idle state",
        );
        let events = mux
            .agent_event_store
            .read_page(baseline, 100)
            .unwrap()
            .events;
        for kind in [AgentEventKind::AssistantMessage, AgentEventKind::TurnFinal] {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.kind == kind
                        && event.text.as_deref() == Some("done")
                        && event.agent_id == metadata.agent_id
                        && event.incarnation_id == incarnation)
                    .count(),
                1
            );
        }
        // Capture at idle, then replace the child while leaving the supervisor alive.
        let capture = |request: crate::agent_admission::AgentPromptAdmissionRequest| match mux
            .capture_agent_admission(request)
        {
            AgentAdmissionCapture::Candidate(candidate) => candidate.refresh(),
            AgentAdmissionCapture::Rejected(receipt) => panic!("{:?}", receipt),
        };
        let interrupted = capture(request.clone());
        let candidate = match mux.capture_agent_admission(request) {
            AgentAdmissionCapture::Candidate(candidate) => candidate.refresh(),
            AgentAdmissionCapture::Rejected(receipt) => panic!("{:?}", receipt),
        };
        let refusal = |candidate: &crate::agent_admission::AgentAdmissionCandidate| {
            let err = mux.write_admitted_prompt(candidate).unwrap_err();
            err.downcast_ref::<crate::agent_admission::PromptNotWritten>()
                .unwrap_or_else(|| panic!("a refusal that may follow a write: {err:#}"))
                .0
                .status
                .clone()
        };
        // Input that reaches the agent after admission was captured, such
        // as mouse input while a frozen agent wakes, refuses the prompt
        // before any of it is written.
        mux.record_agent_input_generation(pane_id, "mouse");
        assert_eq!(refusal(&interrupted), AgentAdmissionStatus::Blocked);
        let candidate = capture(candidate.request.clone());
        harness.start_time += 1;
        mux.panes.write().insert(pane_id, make_pane(Some(harness)));
        assert_eq!(
            mux.validate_agent_admission(&candidate).unwrap().status,
            AgentAdmissionStatus::StaleIncarnation
        );
        assert_eq!(refusal(&candidate), AgentAdmissionStatus::StaleIncarnation);
        mux.record_agent_output(pane_id);
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
        assert!(!mux
            .agent_api_catalog()
            .agents
            .iter()
            .any(|agent| agent.agent_id == metadata.agent_id));
        mux.panes.write().insert(pane_id, make_pane(None));
        mux.record_agent_output(pane_id);
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_event_store
                    .read_page(baseline, 100)
                    .unwrap()
                    .events
                    .iter()
                    .any(|event| {
                        event.agent_id == metadata.agent_id
                            && event.lifecycle.as_deref() == Some("unavailable")
                    })
            },
            "old child unavailable",
        );
        // Re-detecting the supervisor without a harness child is queued work.
        wait_for_main_thread_work(
            &executor,
            || {
                mux.visible_harness_icons_for_tab(tab.tab_id(), None)
                    .is_empty()
            },
            "supervisor without a harness child is no longer detected",
        );
        assert_eq!(
            pane.downcast_ref::<FakePane>()
                .unwrap()
                .submitted_prompts
                .as_ref()
                .unwrap()
                .lock()
                .as_slice(),
            &[("work".to_string(), true)]
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn unconfirmed_managed_codex_binding_yields_to_another_harness() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        // An unrelated failing test must not fail this one through a poisoned lock.
        let _env_lock = env_lock();
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "", true);
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        // The restored Codex TUI exited to its login shell, where the user
        // started Claude.
        let mut process = LocalProcessInfo::with_root_pid(std::process::id()).unwrap();
        process.name = "claude".to_string();
        process.executable = PathBuf::from("/usr/bin/claude");
        process.argv = vec!["claude".to_string()];
        process.cwd = PathBuf::from("/tmp/llama-project");
        let pane: Arc<dyn Pane> = Arc::new(FakePane {
            id: 158,
            size: Mutex::new(size),
            domain_id: domain.id,
            title: "claude".to_string(),
            cwd: Some(FakePane::test_file_url("/tmp/llama-project")),
            foreground_process_name: Some("/usr/bin/claude".to_string()),
            foreground_process_info: Some(process),
            foreground_process_root_pid: None,
            foreground_process_info_calls: None,
            submitted_prompts: None,
        });
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut managed = sample_agent_metadata("llama-codex");
        managed.declared_cwd = "/tmp/llama-project".to_string();
        managed.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "01a072c6-98d6-7cc2-a748-7cff46ae95f3".to_string(),
            session_id: "01a072c6-98d6-7cc2-a748-7cff46ae95f3".to_string(),
            executable: "/usr/bin/codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec![],
        });
        mux.restore_agent_metadata(pane_id, managed).unwrap();

        mux.record_agent_output(pane_id);

        assert!(
            mux.get_agent_metadata_for_pane(pane_id)
                .map_or(true, |metadata| metadata.codex_app_server.is_none()),
            "the Codex binding outlived its frontend"
        );
        assert_eq!(
            mux.agent_adoption_candidates
                .read()
                .get(&pane_id)
                .map(|candidate| candidate.harness.clone()),
            Some(AgentHarness::Claude)
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn alternate_codex_home_session_is_auto_adopted_and_publishes_later_final() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let configured_root = temp.path().join("standard-sessions");
        std::fs::create_dir_all(&configured_root).unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", &configured_root);
        }
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);

        let session_id = "01a06fd1-992d-7c73-acdc-cbbcff7c3b7d";
        let session_dir = temp
            .path()
            .join("alternate-codex-home")
            .join("sessions")
            .join("2026")
            .join("09")
            .join("05");
        std::fs::create_dir_all(&session_dir).unwrap();
        let session = session_dir.join(format!("rollout-2026-09-05T00-26-42-{session_id}.jsonl"));
        let session_header = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{session_id}\",\"cwd\":\"/tmp/filesystem-watcher-project\"}}}}\n"
        );
        std::fs::write(
            &session,
            [
                session_header.as_str(),
                "{\"ordinal\":1,\"type\":\"event_msg\",\"timestamp\":\"2026-03-21T11:59:58Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-before-adoption\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"ordinal\":2,\"type\":\"event_msg\",\"timestamp\":\"2026-03-21T11:59:59Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-before-adoption\",\"last_agent_message\":\"ready\"}}\n",
            ]
            .concat(),
        )
        .unwrap();
        let _owned_session = std::fs::File::open(&session).unwrap();

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        mux.start_agent_event_runtime_epoch().unwrap();

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let mut process = LocalProcessInfo::with_root_pid(std::process::id()).unwrap();
        process.name = "codex".to_string();
        process.executable = PathBuf::from("/usr/bin/codex");
        process.argv = vec!["codex".to_string()];
        process.cwd = PathBuf::from("/tmp/filesystem-watcher-project");
        let pane: Arc<dyn Pane> = Arc::new(FakePane {
            id: 157,
            size: Mutex::new(size),
            domain_id: domain.id,
            title: "codex".to_string(),
            cwd: Some(FakePane::test_file_url("/tmp/filesystem-watcher-project")),
            foreground_process_name: Some("/usr/bin/codex".to_string()),
            foreground_process_info: Some(process),
            foreground_process_root_pid: None,
            foreground_process_info_calls: None,
            submitted_prompts: None,
        });
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut stale_managed = sample_agent_metadata("stale-managed");
        stale_managed.declared_cwd = "/tmp/filesystem-watcher-project".to_string();
        stale_managed.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "01a0607f-56c6-75e3-a910-462c5afee4cd".to_string(),
            session_id: "01a0607f-56c6-75e3-a910-462c5afee4cd".to_string(),
            executable: "/usr/bin/codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec!["-a".to_string(), "never".to_string()],
        });
        let stale_agent_id = stale_managed.agent_id.clone();
        mux.restore_agent_metadata(pane_id, stale_managed).unwrap();
        tab.set_title("re-gpt");

        mux.record_agent_output(pane_id);
        assert!(mux.agent_adoption_candidates.read().contains_key(&pane_id));

        wait_for_main_thread_work(
            &executor,
            || mux.get_agent_metadata_for_pane(pane_id).is_some(),
            "direct Codex session adoption",
        );

        let adopted = mux.get_agent_metadata_for_pane(pane_id).unwrap();
        assert_eq!(adopted.adopted_pid, Some(std::process::id()));
        assert_ne!(adopted.agent_id, stale_agent_id);
        assert_eq!(adopted.codex_app_server, None);
        assert_eq!(tab.get_title(), "re-gpt");
        let adopted_agent_id = adopted.agent_id.clone();
        let after_adoption = mux.agent_event_store.latest_sequence();

        let mut session_file = std::fs::OpenOptions::new()
            .append(true)
            .open(&session)
            .unwrap();
        session_file
            .write_all(
                concat!(
                    "{\"ordinal\":3,\"type\":\"event_msg\",\"timestamp\":\"2026-03-21T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-direct-adopted\",\"collaboration_mode_kind\":\"default\"}}\n",
                    "{\"ordinal\":4,\"type\":\"event_msg\",\"timestamp\":\"2026-03-21T12:00:01Z\",\"payload\":{\"type\":\"user_message\",\"message\":\"repeat your last message before I sent .\"}}\n",
                    "{\"ordinal\":5,\"type\":\"response_item\",\"timestamp\":\"2026-03-21T12:00:02Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done without another prompt\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-direct-adopted\"}}}\n",
                    "{\"ordinal\":6,\"type\":\"event_msg\",\"timestamp\":\"2026-03-21T12:00:03Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-direct-adopted\",\"last_agent_message\":\"done without another prompt\"}}\n"
                )
                .as_bytes(),
            )
            .unwrap();
        session_file.sync_data().unwrap();

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_event_store
                    .read_page(after_adoption, 100)
                    .unwrap()
                    .events
                    .iter()
                    .any(|event| {
                        event.kind == crate::agent_event::AgentEventKind::TurnFinal
                            && event.agent_id == adopted_agent_id
                            && event.turn_id.as_deref() == Some("turn-direct-adopted")
                    })
            },
            "adopted Codex final from filesystem watcher",
        );
        let events = mux
            .agent_event_store
            .read_page(after_adoption, 100)
            .unwrap()
            .events;
        assert!(events.iter().any(|event| {
            event.agent_id == adopted_agent_id
                && event.kind == crate::agent_event::AgentEventKind::TurnStarted
                && event.turn_id.as_deref() == Some("turn-direct-adopted")
        }));
        assert!(events.iter().any(|event| {
            event.agent_id == adopted_agent_id
                && event.kind == crate::agent_event::AgentEventKind::AssistantMessage
                && event.text.as_deref() == Some("done without another prompt")
        }));
        assert!(events.iter().any(|event| {
            event.agent_id == adopted_agent_id
                && event.kind == crate::agent_event::AgentEventKind::TurnStateChanged
                && event.turn_state.as_deref() == Some("waiting_on_user")
        }));
        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
    }

    #[test]
    fn observer_result_applies_while_a_newer_observation_is_queued() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(16_101, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("busy_claude");
        metadata.adopted_pid = Some(4242);
        metadata.adopted_start_time = Some(17);
        mux.agent_metadata_by_pane
            .write()
            .insert(pane_id, Arc::new(metadata.clone()));
        mux.agent_runtime_by_pane
            .write()
            .insert(pane_id, AgentRuntimeSnapshot::new(&metadata));
        let queued_behind = || AgentObserverState {
            // Observation 2 is running and output already queued 3.
            latest_generation: 3,
            inflight_generation: Some(2),
            ..AgentObserverState::default()
        };
        let observed = |session: &str| {
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.session_path = Some(session.to_string());
            runtime.transport = crate::agent::AgentTransport::ObservedPty;
            runtime
        };

        // An agent that keeps producing output always has a newer observation
        // queued; its completed observations must still apply.
        mux.agent_observer_state_by_pane
            .write()
            .insert(pane_id, queued_behind());
        mux.apply_agent_observer_update(AgentObserverUpdate {
            pane_id,
            generation: 2,
            process: Some((4242, 17)),
            runtime: observed("/tmp/busy.jsonl"),
            queue_delay: Duration::ZERO,
            refresh_elapsed: Duration::ZERO,
            schedule_trailing_refresh: false,
            observed_stamps: None,
            opencode_settled: None,
        });
        assert_eq!(
            mux.agent_runtime_by_pane.read()[&pane_id]
                .session_path
                .as_deref(),
            Some("/tmp/busy.jsonl")
        );

        // Observed progress reaches the stored runtime, which acknowledges
        // sends, and an older observation never moves it back.
        let progress_at = Utc::now();
        for observed_progress in [
            Some(progress_at),
            Some(progress_at - chrono::Duration::minutes(5)),
            None,
        ] {
            mux.agent_observer_state_by_pane
                .write()
                .insert(pane_id, queued_behind());
            let mut runtime = observed("/tmp/busy.jsonl");
            runtime.last_progress_at = observed_progress;
            mux.apply_agent_observer_update(AgentObserverUpdate {
                pane_id,
                generation: 2,
                process: Some((4242, 17)),
                runtime,
                queue_delay: Duration::ZERO,
                refresh_elapsed: Duration::ZERO,
                schedule_trailing_refresh: false,
                observed_stamps: None,
                opencode_settled: None,
            });
            assert_eq!(
                mux.agent_runtime_by_pane.read()[&pane_id].last_progress_at,
                Some(progress_at)
            );
        }

        // An observation of a replaced process never applies.
        mux.agent_observer_state_by_pane
            .write()
            .insert(pane_id, queued_behind());
        mux.apply_agent_observer_update(AgentObserverUpdate {
            pane_id,
            generation: 2,
            process: Some((4242, 16)),
            runtime: observed("/tmp/old-process.jsonl"),
            queue_delay: Duration::ZERO,
            refresh_elapsed: Duration::ZERO,
            schedule_trailing_refresh: false,
            observed_stamps: None,
            opencode_settled: None,
        });
        assert_eq!(
            mux.agent_runtime_by_pane.read()[&pane_id]
                .session_path
                .as_deref(),
            Some("/tmp/busy.jsonl")
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn durable_final_reconciles_the_same_running_catalog_snapshot() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-observer-split-read.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-split-read\",\"cwd\":\"/tmp/observer-split-read\"}}\n",
                "{\"ordinal\":1,\"type\":\"event_msg\",\"timestamp\":\"2026-08-28T16:32:29Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-split-read\",\"collaboration_mode_kind\":\"default\"}}\n"
            ),
        )
        .unwrap();
        let mut session_file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&session)
            .unwrap();

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        mux.start_agent_event_runtime_epoch().unwrap();

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let process = LocalProcessInfo::with_root_pid(std::process::id()).unwrap();
        let pane: Arc<dyn Pane> = Arc::new(FakePane {
            id: 16_001,
            size: Mutex::new(size),
            domain_id: domain.id,
            title: "codex".to_string(),
            cwd: Some(FakePane::test_file_url("/tmp/observer-split-read")),
            foreground_process_name: Some("/usr/bin/codex".to_string()),
            foreground_process_info: Some(process.clone()),
            foreground_process_root_pid: None,
            foreground_process_info_calls: None,
            submitted_prompts: None,
        });
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let metadata = AgentMetadata {
            agent_id: "agent-observer-split-read".to_string(),
            name: "observer_split_read".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/tmp/observer-split-read".to_string(),
            adopted_pid: Some(std::process::id()),
            adopted_start_time: Some(process.start_time),
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut running = AgentRuntimeSnapshot::new(&metadata);
        running.harness = AgentHarness::Codex;
        running.transport = crate::agent::AgentTransport::ObservedPty;
        running.foreground_process_name = Some("/usr/bin/codex".to_string());
        running.alive = true;
        running.session_path = Some(session.to_string_lossy().into_owned());
        running.turn_state = crate::agent::AgentTurnState::WaitingOnAgent;
        running.status = crate::agent::AgentStatus::Busy;
        running.observed_turn = Some(AgentObservedTurn {
            provider_turn_id: "turn-split-read".to_string(),
            outcome: AgentObservedTurnOutcome::Running,
            started_at: Some(Utc.with_ymd_and_hms(2026, 8, 28, 16, 32, 29).unwrap()),
            completed_at: None,
            started_cursor: Some(1),
            latest_cursor: Some(1),
            primary_user_message_sha256: None,
            user_message_count: 1,
            final_message: None,
        });
        mux.install_agent_metadata_runtime_without_process_identity(
            pane_id,
            metadata.clone(),
            running.clone(),
        )
        .unwrap();

        let mut writer = mux.agent_event_store.writer().unwrap();
        writer.observe_agent(&metadata, &running, None).unwrap();
        let baseline = mux.agent_event_store.latest_sequence();

        session_file
            .write_all(
                concat!(
                    "{\"ordinal\":2,\"type\":\"response_item\",\"timestamp\":\"2026-08-28T16:33:14.312Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"completed during the split read\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-split-read\"}}}\n",
                    "{\"ordinal\":3,\"type\":\"event_msg\",\"timestamp\":\"2026-08-28T16:33:14.340Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-split-read\",\"last_agent_message\":\"completed during the split read\"}}\n"
                )
                .as_bytes(),
            )
            .unwrap();
        session_file.sync_data().unwrap();

        let update = writer
            .observe_agent(&metadata, &running, None)
            .unwrap()
            .update
            .expect("durable provider transition");
        assert!(mux
            .agent_event_store
            .read_page(baseline, 100)
            .unwrap()
            .events
            .iter()
            .any(|event| event.kind == crate::agent_event::AgentEventKind::TurnFinal));

        apply_agent_event_runtime_update(&mut running, update);
        mux.agent_observer_state_by_pane.write().insert(
            pane_id,
            AgentObserverState {
                latest_generation: 1,
                inflight_generation: Some(1),
                ..AgentObserverState::default()
            },
        );
        mux.apply_agent_observer_update(AgentObserverUpdate {
            pane_id,
            generation: 1,
            process: mux.observed_process(pane_id),
            runtime: running,
            queue_delay: Duration::ZERO,
            refresh_elapsed: Duration::ZERO,
            schedule_trailing_refresh: false,
            observed_stamps: None,
            opencode_settled: None,
        });

        let catalog_agent = mux
            .agent_api_catalog()
            .agents
            .into_iter()
            .find(|agent| agent.agent_id == metadata.agent_id)
            .expect("catalog agent");
        assert_eq!(catalog_agent.status, "idle");
        assert_eq!(catalog_agent.turn_state, "waiting_on_user");

        let request = crate::agent_admission::AgentPromptAdmissionRequest {
            request_id: "observer-split-read-request".to_string(),
            agent_id: metadata.agent_id.clone(),
            incarnation_id: crate::agent_admission::incarnation_id(&metadata).unwrap(),
            prompt: "continue".to_string(),
            paste: false,
            return_final: false,
            timeout_ms: 0,
            mode: crate::agent_admission::AgentPromptMode::Idle,
        };
        let crate::agent_admission::AgentAdmissionCapture::Candidate(candidate) =
            mux.capture_agent_admission(request)
        else {
            panic!("durably completed agent should be an admission candidate");
        };
        assert_eq!(
            candidate.runtime.turn_state,
            crate::agent::AgentTurnState::WaitingOnUser
        );
    }

    // Binding a Codex session to its exact process reads /proc.
    #[cfg(target_os = "linux")]
    #[test]
    fn filesystem_artifact_event_refreshes_adopted_agent() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }

        let session_dir = temp.path().join("2026").join("08").join("24");
        std::fs::create_dir_all(&session_dir).unwrap();
        let session = session_dir.join("rollout-adopted-event-stream.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-adopted-stream\",\"cwd\":\"/tmp/adopted-event-stream\"}}\n",
                "{\"ordinal\":2,\"type\":\"event_msg\",\"timestamp\":\"2026-08-24T00:40:20Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-live\"}}\n",
                "{\"ordinal\":3,\"type\":\"response_item\",\"timestamp\":\"2026-08-24T00:40:24Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done live\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-live\"}}}\n",
                "{\"ordinal\":4,\"type\":\"event_msg\",\"timestamp\":\"2026-08-24T00:40:24Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-live\",\"last_agent_message\":\"done live\"}}\n"
            ),
        )
        .unwrap();
        // A Codex holds the rollout it writes open.
        let _open_session = std::fs::File::open(&session).unwrap();

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected_in_this_process(
            158,
            size,
            domain.id,
            "codex",
            "/tmp/adopted-event-stream",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let metadata = AgentMetadata {
            agent_id: "agent-adopted-event-stream".to_string(),
            name: "adopted_event_stream".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/tmp/adopted-event-stream".to_string(),
            adopted_pid: Some(this_process().0),
            adopted_start_time: Some(this_process().1),
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = crate::agent::AgentHarness::Codex;
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.session_path = Some(session.to_string_lossy().into_owned());
        runtime.alive = true;
        mux.install_agent_metadata_runtime_without_process_identity(pane_id, metadata, runtime)
            .unwrap();
        mux.handle_agent_artifact_batch(vec![session.clone()], false);

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.observed_turn.as_ref())
                    .is_some_and(|turn| turn.provider_turn_id == "turn-live")
            },
            "adopted artifact watcher observation",
        );
        let runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("adopted runtime after artifact hint");
        let observed_turn = runtime.observed_turn.expect("completed observed turn");
        assert_eq!(observed_turn.provider_turn_id, "turn-live");
        assert_eq!(
            observed_turn.outcome,
            crate::agent::AgentObservedTurnOutcome::Completed
        );
        assert_eq!(observed_turn.final_message.as_deref(), Some("done live"));

        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
    }

    #[test]
    fn confirmed_detected_sessions_can_auto_adopt() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-auto-adopt.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/auto-adopt-project\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"final_answer\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:04Z\",\"payload\":{\"type\":\"task_complete\",\"last_agent_message\":\"done\"}}\n"
            ),
        )
        .unwrap();
        // A Codex holds the rollout it writes open.
        let _open_session = std::fs::File::open(&session).unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected_in_this_process(
            146,
            size,
            domain.id,
            "codex",
            "/tmp/auto-adopt-project",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let initial_agents = mux.list_agents();
        assert_eq!(initial_agents.len(), 1);
        assert!(matches!(initial_agents[0].origin, AgentOrigin::Detected));
        assert_eq!(
            mux.effective_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("auto-adopt-project")
        );
        wait_for_main_thread_work(
            &executor,
            || mux.get_agent_metadata_for_pane(pane_id).is_some(),
            "detected agent auto-adoption",
        );
        let agents = mux.list_agents();
        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
        let session_path = session.to_string_lossy().to_string();

        assert_eq!(agents.len(), 1);
        let agent = &agents[0];
        assert!(matches!(agent.origin, AgentOrigin::Adopted));
        assert_eq!(agent.metadata.name, "auto_adopt_project_codex");
        assert_eq!(
            agent.runtime.session_path.as_deref(),
            Some(session_path.as_str())
        );
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_with_no_session_record_is_adopted_without_another_claudes_session() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        // Claude keeps a record of each process's session, but this process
        // has none, as when its disk was full as it started; the project's
        // newest transcript belongs to another Claude.
        let projects = temp.path().join("projects");
        let project = projects.join("-tmp-unrecorded-claude");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(temp.path().join("sessions")).unwrap();
        std::fs::write(
            project.join("e93ed7a7-25e2-4013-9c1e-9b4151aa5ed4.jsonl"),
            "{\"type\":\"user\",\"sessionId\":\"e93ed7a7-25e2-4013-9c1e-9b4151aa5ed4\"}\n",
        )
        .unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CLAUDE_DIR", &projects);
        }
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let old = (
            1,
            LocalProcessInfo::with_root_pid(1)
                .expect("pid 1")
                .start_time,
        );
        let pane = FakePane::new_detected_as(
            183,
            size,
            domain.id,
            CLAUDE_EMPTY_BOX_TITLE,
            "/tmp/unrecorded-claude",
            "claude",
            &["claude"],
            old,
        );
        let tab = Arc::new(Tab::new(&size));
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let agents = mux.list_agents();
        let agent = agents
            .iter()
            .find(|agent| agent.pane_id == pane.pane_id())
            .expect("the Claude pane is listed");
        assert!(matches!(agent.origin, AgentOrigin::Adopted));
        assert_eq!(agent.runtime.session_path, None);

        // The other Claude goes on writing its transcript while this one is
        // followed; it is still not taken for this one's session.
        std::thread::sleep(Duration::from_millis(20));
        let mut other = std::fs::OpenOptions::new()
            .append(true)
            .open(project.join("e93ed7a7-25e2-4013-9c1e-9b4151aa5ed4.jsonl"))
            .unwrap();
        std::io::Write::write_all(
            &mut other,
            b"{\"type\":\"assistant\",\"sessionId\":\"e93ed7a7-25e2-4013-9c1e-9b4151aa5ed4\"}\n",
        )
        .unwrap();
        drop(other);
        mux.refresh_agent_runtime_for_pane_with_update(
            pane.pane_id(),
            false,
            AgentRefreshPolicy::Immediate,
            |_| {},
        );
        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CLAUDE_DIR");
        }
        let runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane.pane_id())
            .cloned()
            .expect("the agent has a runtime");
        assert_eq!(runtime.session_path, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_agy_waiting_for_its_first_message_is_adopted_without_a_session() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        // agy creates no conversation, and no lock, before its first message.
        unsafe {
            std::env::set_var("WAKTERM_AGENT_AGY_DIR", temp.path());
        }
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", true);
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        // A process that started long ago, as an agy left waiting does.
        let old = (
            1,
            LocalProcessInfo::with_root_pid(1)
                .expect("pid 1")
                .start_time,
        );
        let mut panes = Vec::new();
        for (id, title) in [(181, AGY_IDLE_TITLE), (182, AGY_WORKING_TITLE)] {
            let pane = FakePane::new_detected_as(
                id,
                size,
                domain.id,
                title,
                "/tmp/first-message",
                "agy",
                &["agy"],
                old,
            );
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            panes.push(pane.pane_id());
        }

        let agents = mux.list_agents();
        unsafe {
            std::env::remove_var("WAKTERM_AGENT_AGY_DIR");
        }
        let origin = |pane_id| {
            agents
                .iter()
                .find(|agent| agent.pane_id == pane_id)
                .map(|agent| agent.origin.clone())
        };
        // The idle agy is registered, with no session yet; the one showing
        // a turn is left detected.
        assert!(matches!(origin(panes[0]), Some(AgentOrigin::Adopted)));
        assert!(mux.get_agent_metadata_for_pane(panes[0]).is_some());
        assert!(matches!(origin(panes[1]), Some(AgentOrigin::Detected)));
        assert!(mux.get_agent_metadata_for_pane(panes[1]).is_none());
    }

    #[test]
    fn auto_adopt_preserves_confirmed_runtime_until_async_refresh() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-auto-adopt-preserve.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/auto-adopt-preserve-project\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"final_answer\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:04Z\",\"payload\":{\"type\":\"task_complete\",\"last_agent_message\":\"done\"}}\n"
            ),
        )
        .unwrap();
        // A Codex holds the rollout it writes open.
        let _open_session = std::fs::File::open(&session).unwrap();
        unsafe {
            std::env::set_var("WAKTERM_AGENT_CODEX_DIR", temp.path());
        }

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let _config = TestConfigGuard::new_with_auto_adopt("attention", "🤖 ", false);

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected_in_this_process(
            147,
            size,
            domain.id,
            "codex",
            "/tmp/auto-adopt-preserve-project",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let initial_agents = mux.list_agents();
        assert_eq!(initial_agents.len(), 1);
        assert!(matches!(initial_agents[0].origin, AgentOrigin::Detected));

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_runtime_by_pane
                    .read()
                    .get(&pane_id)
                    .and_then(|runtime| runtime.session_path.as_deref())
                    .is_some()
                    && mux.get_agent_metadata_for_pane(pane_id).is_none()
            },
            "confirmed detected session",
        );
        // Adoption waits for an observation of the pane still running or
        // queued; let those the setup's writes started finish first.
        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_observer_state_by_pane
                    .read()
                    .get(&pane_id)
                    .is_none_or(|state| {
                        state.inflight_generation.is_none()
                            && state.pending_request.is_none()
                            && !state.trailing_refresh_scheduled
                    })
            },
            "observations of the confirmed session",
        );

        let preserved_session = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .and_then(|runtime| runtime.session_path.clone())
            .expect("confirmed detected session path");
        std::fs::remove_file(&session).unwrap();

        let mut config = config::Config::default();
        config.agent_tab_badge_mode = "attention".to_string();
        config.agent_tab_badge = "🤖 ".to_string();
        config.agent_auto_adopt_on_confirmed_session_match = true;
        config::use_this_configuration(config);

        mux.maybe_auto_adopt_detected_agent(pane_id);

        assert!(mux.get_agent_metadata_for_pane(pane_id).is_some());
        let runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("adopted runtime");
        assert_eq!(
            runtime.session_path.as_deref(),
            Some(preserved_session.as_str())
        );
        assert_eq!(runtime.transport, crate::agent::AgentTransport::ObservedPty);

        unsafe {
            std::env::remove_var("WAKTERM_AGENT_CODEX_DIR");
        }
    }

    #[test]
    fn list_agents_promotes_confirmed_detected_agent_to_adopted() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mut config = config::Config::default();
        config.agent_auto_adopt_on_confirmed_session_match = true;
        config::use_this_configuration(config);

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            148,
            size,
            domain.id,
            "codex",
            "/tmp/list-agents-inline-adopt",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        mux.detected_agent_panes.write().insert(pane_id);
        mux.agent_runtime_by_pane.write().insert(
            pane_id,
            AgentRuntimeSnapshot {
                harness: crate::agent::AgentHarness::Codex,
                transport: crate::agent::AgentTransport::ObservedPty,
                status: crate::agent::AgentStatus::Starting,
                turn_state: crate::agent::AgentTurnState::WaitingOnUser,
                alive: true,
                foreground_process_name: Some("/usr/bin/codex".to_string()),
                tty_name: Some("/dev/pts/1".to_string()),
                last_input_at: None,
                last_output_at: None,
                last_progress_at: None,
                last_turn_completed_at: Some(Utc.with_ymd_and_hms(2026, 3, 29, 18, 39, 0).unwrap()),
                last_message_at: None,
                observed_turn: None,
                observed_at: Utc.with_ymd_and_hms(2026, 3, 29, 18, 39, 8).unwrap(),
                session_path: Some("/tmp/codex-session.jsonl".to_string()),
                progress_summary: Some("done".to_string()),
                harness_mode: Some("default".to_string()),
                turn_phase: Some("final_answer".to_string()),
                attention_reason: None,
                terminal_progress: wakterm_term::Progress::None,
                observer_error: None,
                background_job: None,
                observer_started_at: None,
                last_harness_refresh_at: None,
                pane_reports: Default::default(),
            },
        );

        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        let agent = &agents[0];
        assert!(matches!(agent.origin, AgentOrigin::Adopted));
        assert_eq!(agent.pane_id, pane_id);
        assert_eq!(agent.metadata.name, "list_agents_inline_adopt_codex");
        assert_eq!(agent.metadata.declared_cwd, "/tmp/list-agents-inline-adopt");
        assert_eq!(
            agent.runtime.session_path.as_deref(),
            Some("/tmp/codex-session.jsonl")
        );
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_some());
    }

    #[test]
    fn auto_adopt_notifies_tab_title_changed() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mut config = config::Config::default();
        config.agent_auto_adopt_on_confirmed_session_match = true;
        config::use_this_configuration(config);

        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new_detected(
            149,
            size,
            domain.id,
            "codex",
            "/tmp/auto-adopt-notify",
            "/usr/bin/codex",
            &["codex"],
        );
        let pane_id = pane.pane_id();
        let tab_id = tab.tab_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let title_changes = std::sync::Arc::new(Mutex::new(0usize));
        let title_changes_for_sub = std::sync::Arc::clone(&title_changes);
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::TabTitleChanged { tab_id: changed, .. } if changed == tab_id) {
                *title_changes_for_sub.lock() += 1;
            }
            true
        });

        mux.agent_runtime_by_pane.write().insert(
            pane_id,
            AgentRuntimeSnapshot {
                harness: crate::agent::AgentHarness::Codex,
                transport: crate::agent::AgentTransport::ObservedPty,
                status: crate::agent::AgentStatus::Starting,
                turn_state: crate::agent::AgentTurnState::WaitingOnUser,
                alive: true,
                foreground_process_name: Some("/usr/bin/codex".to_string()),
                tty_name: Some("/dev/pts/1".to_string()),
                last_input_at: None,
                last_output_at: None,
                last_progress_at: None,
                last_turn_completed_at: Some(Utc.with_ymd_and_hms(2026, 3, 29, 18, 39, 0).unwrap()),
                last_message_at: None,
                observed_turn: None,
                observed_at: Utc.with_ymd_and_hms(2026, 3, 29, 18, 39, 8).unwrap(),
                session_path: Some("/tmp/codex-session.jsonl".to_string()),
                progress_summary: Some("done".to_string()),
                harness_mode: Some("default".to_string()),
                turn_phase: Some("final_answer".to_string()),
                attention_reason: None,
                terminal_progress: wakterm_term::Progress::None,
                observer_error: None,
                background_job: None,
                observer_started_at: None,
                last_harness_refresh_at: None,
                pane_reports: Default::default(),
            },
        );

        mux.list_agents();

        assert!(mux.get_agent_metadata_for_pane(pane_id).is_some());
        assert_eq!(*title_changes.lock(), 1);
    }

    #[test]
    fn agent_folder_title_does_not_set_an_explicit_tab_name() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(243, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        tab.set_title_from_terminal("code");
        assert_eq!(tab.get_title(), "code");
        assert_eq!(tab.get_explicit_title(), None);
        assert_eq!(mux.raw_tab_title(tab.tab_id()), "");

        let mut metadata = sample_agent_metadata("codex");
        metadata.declared_cwd = "file:///code/testytest".to_string();
        mux.set_agent_metadata(pane_id, metadata).unwrap();
        assert_eq!(
            mux.agent_folder_title_for_pane(pane_id).as_deref(),
            Some("testytest")
        );
        assert_eq!(mux.effective_tab_title(tab.tab_id()), "");

        tab.set_title("review");
        assert_eq!(tab.get_explicit_title().as_deref(), Some("review"));
        assert_eq!(mux.raw_tab_title(tab.tab_id()), "review");
        assert_eq!(mux.effective_tab_title(tab.tab_id()), "review");

        tab.set_title("");
        assert_eq!(tab.get_explicit_title(), None);
        assert_eq!(mux.effective_tab_title(tab.tab_id()), "");
    }

    #[test]
    fn mirrored_agent_identity_is_available_from_metadata_or_snapshot() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(244, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut metadata = sample_agent_metadata("remote_codex");
        metadata.declared_cwd = "file:///code/testytest".to_string();
        mux.set_mirrored_agent_metadata(pane_id, Some(&metadata));
        assert_eq!(
            mux.agent_folder_title_for_pane(pane_id).as_deref(),
            Some("testytest")
        );
        assert_eq!(mux.raw_tab_title(tab.tab_id()), "");

        mux.set_mirrored_agent_badge(
            tab.tab_id(),
            AgentTabBadgeState {
                waiting_on_user: true,
                needs_attention: true,
            },
        );
        let _config = TestConfigGuard::new("attention", "🤖 ");
        assert!(
            mux.tab_badge_state_for_current_identity(tab.tab_id())
                .needs_attention
        );
        assert_eq!(
            mux.visible_harness_icons_for_tab(tab.tab_id(), None).len(),
            1
        );

        mux.set_mirrored_agent_metadata(pane_id, None);
        assert_eq!(mux.agent_folder_title_for_pane(pane_id), None);

        let runtime = AgentRuntimeSnapshot::new(&metadata);
        mux.set_mirrored_agent_snapshot(
            pane_id,
            Some(AgentSnapshot {
                metadata,
                runtime,
                pane_id,
                tab_id: tab.tab_id(),
                window_id,
                workspace: DEFAULT_WORKSPACE.to_string(),
                domain_id: domain.id,
                origin: AgentOrigin::Adopted,
                detection_source: None,
                needs_attention: true,
            }),
        );
        assert_eq!(
            mux.agent_folder_title_for_pane(pane_id).as_deref(),
            Some("testytest")
        );
        assert_eq!(
            mux.visible_harness_icons_for_tab(tab.tab_id(), None).len(),
            1
        );
    }

    #[test]
    fn last_turn_completed_at_by_tab_combines_local_and_mirrored_agents() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let other_window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut tabs = vec![];
        for (pane_id, target_window) in [
            (251, window_id),
            (252, window_id),
            (253, window_id),
            (254, other_window_id),
        ] {
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&FakePane::new(pane_id, size, domain.id));
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, target_window).unwrap();
            tabs.push(tab);
        }
        let at = |minute| Utc.with_ymd_and_hms(2026, 9, 30, 12, minute, 0).unwrap();
        let metadata = sample_agent_metadata("activity");

        let mut local = AgentRuntimeSnapshot::new(&metadata);
        local.last_turn_completed_at = Some(at(5));
        mux.agent_runtime_by_pane.write().insert(251, local);
        let mut idle = AgentRuntimeSnapshot::new(&metadata);
        idle.last_turn_completed_at = None;
        mux.agent_runtime_by_pane.write().insert(253, idle);

        let invalidated = Arc::new(Mutex::new(Vec::new()));
        let invalidated_for_sub = Arc::clone(&invalidated);
        mux.subscribe(move |notification| {
            if let MuxNotification::WindowInvalidated(id) = notification {
                invalidated_for_sub.lock().push(id);
            }
            true
        });

        let snapshot = |tab: &Arc<Tab>, pane_id, target_window, minute: Option<u32>| {
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.last_turn_completed_at = minute.map(at);
            AgentSnapshot {
                metadata: metadata.clone(),
                runtime,
                pane_id,
                tab_id: tab.tab_id(),
                window_id: target_window,
                workspace: DEFAULT_WORKSPACE.to_string(),
                domain_id: domain.id,
                origin: AgentOrigin::Adopted,
                detection_source: None,
                needs_attention: false,
            }
        };
        mux.replace_mirrored_agent_snapshots_for_domain(
            domain.id,
            vec![
                // A mirrored agent in the same tab as a local one keeps the newest time.
                snapshot(&tabs[0], 1251, window_id, Some(3)),
                snapshot(&tabs[1], 252, window_id, Some(9)),
                snapshot(&tabs[3], 254, other_window_id, Some(20)),
            ],
        );
        assert_eq!(
            mux.last_turn_completed_at_by_tab(window_id),
            HashMap::from([(tabs[0].tab_id(), at(5)), (tabs[1].tab_id(), at(9))])
        );
        assert_eq!(
            mux.last_turn_completed_at_by_tab(other_window_id),
            HashMap::from([(tabs[3].tab_id(), at(20))])
        );
        assert_eq!(*invalidated.lock(), vec![window_id, other_window_id]);

        // An unchanged snapshot does not redraw; a new turn redraws only its window.
        invalidated.lock().clear();
        mux.replace_mirrored_agent_snapshots_for_domain(
            domain.id,
            vec![
                snapshot(&tabs[0], 1251, window_id, Some(3)),
                snapshot(&tabs[1], 252, window_id, Some(9)),
                snapshot(&tabs[3], 254, other_window_id, Some(20)),
            ],
        );
        assert!(invalidated.lock().is_empty());
        mux.replace_mirrored_agent_snapshots_for_domain(
            domain.id,
            vec![
                snapshot(&tabs[0], 1251, window_id, Some(3)),
                snapshot(&tabs[1], 252, window_id, Some(9)),
                snapshot(&tabs[3], 254, other_window_id, Some(30)),
            ],
        );
        assert_eq!(*invalidated.lock(), vec![other_window_id]);
        assert_eq!(
            mux.last_turn_completed_at_by_tab(other_window_id),
            HashMap::from([(tabs[3].tab_id(), at(30))])
        );
    }

    #[test]
    fn visible_tab_ids_by_activity_orders_newest_first_without_moving_tabs() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut tab_ids = vec![];
        for pane_id in 261..=266 {
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&FakePane::new(pane_id, size, domain.id));
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            tab_ids.push(tab.tab_id());
        }
        let at = |minute| Utc.with_ymd_and_hms(2026, 9, 30, 12, minute, 0).unwrap();
        let metadata = sample_agent_metadata("activity");
        let set_turn = |pane_id, minute: u32| {
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.last_turn_completed_at = Some(at(minute));
            mux.agent_runtime_by_pane.write().insert(pane_id, runtime);
        };
        let server_order = || {
            mux.get_window(window_id)
                .unwrap()
                .iter()
                .map(|tab| tab.tab_id())
                .collect::<Vec<_>>()
        };

        // Without any completed turn the order is the tab order.
        assert_eq!(mux.visible_tab_ids_by_activity(window_id), tab_ids);

        let order = |indices: &[usize]| indices.iter().map(|&i| tab_ids[i]).collect::<Vec<_>>();

        // Tabs 1 and 4 tie and keep tab order; tabs 0, 2 and 5 have no turn
        // and follow in tab order.
        set_turn(262, 10);
        set_turn(265, 10);
        set_turn(264, 20);
        assert_eq!(
            mux.visible_tab_ids_by_activity(window_id),
            order(&[3, 1, 4, 0, 2, 5])
        );

        // A newer turn moves its tab to the front.
        set_turn(261, 30);
        assert_eq!(
            mux.visible_tab_ids_by_activity(window_id),
            order(&[0, 3, 1, 4, 2, 5])
        );

        // A parked tab is left out even when it is the newest, and returns
        // in activity position when it is unparked.
        mux.set_tab_parked(window_id, tab_ids[0], true).unwrap();
        assert_eq!(
            mux.visible_tab_ids_by_activity(window_id),
            order(&[3, 1, 4, 2, 5])
        );
        mux.set_tab_parked(window_id, tab_ids[0], false).unwrap();
        assert_eq!(
            mux.visible_tab_ids_by_activity(window_id),
            order(&[0, 3, 1, 4, 2, 5])
        );

        // An agent that has not completed a turn sorts by when its turn
        // started, and one that has not started a turn by when it was
        // adopted; a tab without an agent stays at the end.
        let new_agent = |pane_id, adopted: u32, started: Option<u32>| {
            let mut metadata = sample_agent_metadata("new");
            metadata.created_at = at(adopted);
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.observed_turn = started.map(|minute| AgentObservedTurn {
                provider_turn_id: "turn".to_string(),
                outcome: AgentObservedTurnOutcome::Running,
                started_at: Some(at(minute)),
                completed_at: None,
                started_cursor: None,
                latest_cursor: None,
                primary_user_message_sha256: None,
                user_message_count: 1,
                final_message: None,
            });
            mux.agent_metadata_by_pane
                .write()
                .insert(pane_id, Arc::new(metadata));
            mux.agent_runtime_by_pane.write().insert(pane_id, runtime);
        };
        new_agent(263, 1, Some(40));
        new_agent(266, 25, None);
        assert_eq!(
            mux.visible_tab_ids_by_activity(window_id),
            order(&[2, 0, 5, 3, 1, 4])
        );

        // A message moves its tab ahead while the turn it is for runs, and
        // an earlier one does not move a tab back.
        let message = |pane_id, minute| {
            mux.agent_runtime_by_pane
                .write()
                .get_mut(&pane_id)
                .unwrap()
                .last_message_at = Some(at(minute));
        };
        message(262, 50);
        message(261, 5);
        assert_eq!(
            mux.visible_tab_ids_by_activity(window_id),
            order(&[1, 2, 0, 5, 3, 4])
        );
        assert_eq!(
            mux.last_turn_completed_at_by_tab(window_id)[&tab_ids[1]],
            at(10)
        );

        // Ordering by activity never changes the shared tab order.
        assert_eq!(server_order(), tab_ids);
        assert_eq!(
            mux.visible_tab_ids_by_activity(window_id + 1000),
            Vec::<TabId>::new()
        );
    }

    #[test]
    fn activate_next_agent_needing_attention_skips_parked_tabs() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut tab_ids = vec![];
        for pane_id in [271, 272, 273] {
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&FakePane::new(pane_id, size, domain.id));
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let metadata = sample_agent_metadata(&format!("agent-{pane_id}"));
            mux.set_agent_metadata(pane_id, metadata).unwrap();
            tab_ids.push(tab.tab_id());
        }

        let (client_id, view_id) = register_test_client(&mux, "attention-skip-parked");
        mux.set_active_tab_for_client_view(view_id.as_ref(), window_id, tab_ids[0])
            .unwrap();
        let _identity = mux.with_identity(Some(client_id));

        let at = |minute| Utc.with_ymd_and_hms(2026, 9, 30, 12, minute, 0).unwrap();
        for (pane_id, minute) in [(272, 10), (273, 20)] {
            let metadata = mux.get_agent_metadata_for_pane(pane_id).unwrap();
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.turn_state = AgentTurnState::WaitingOnUser;
            runtime.last_turn_completed_at = Some(at(minute));
            mux.agent_runtime_by_pane.write().insert(pane_id, runtime);
        }

        // Park the newer unread tab; ActivateNextTabNeedingAttention should skip it
        // and activate the visible unread tab instead without unparking the hidden one.
        mux.set_tab_parked(window_id, tab_ids[2], true).unwrap();
        assert_eq!(
            mux.activate_next_agent_needing_attention(window_id)
                .unwrap(),
            Some((tab_ids[1], 272))
        );
        assert!(mux.get_window(window_id).unwrap().is_tab_parked(tab_ids[2]));
        assert_eq!(
            mux.get_active_tab_for_window_for_current_identity(window_id)
                .map(|tab| tab.tab_id()),
            Some(tab_ids[1])
        );
    }

    #[test]
    fn a_remote_reply_marked_seen_leaves_the_queue_at_once() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut tabs = vec![];
        for pane_id in [281, 282] {
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&FakePane::new(pane_id, size, domain.id));
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            tabs.push(tab);
        }
        let (client_id, _view_id) = register_test_client(&mux, "attention-mirror");
        let _identity = mux.with_identity(Some(client_id));

        // Two agents mirrored from a server, each with an unseen reply.
        let at = |minute| Utc.with_ymd_and_hms(2026, 10, 29, 12, minute, 0).unwrap();
        let metadata = sample_agent_metadata("mirrored");
        let snapshot = |tab: &Arc<Tab>, pane_id, minute| {
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.turn_state = AgentTurnState::WaitingOnUser;
            runtime.last_turn_completed_at = Some(at(minute));
            AgentSnapshot {
                metadata: metadata.clone(),
                runtime,
                pane_id,
                tab_id: tab.tab_id(),
                window_id,
                workspace: DEFAULT_WORKSPACE.to_string(),
                domain_id: domain.id,
                origin: AgentOrigin::Adopted,
                detection_source: None,
                needs_attention: true,
            }
        };
        mux.replace_mirrored_agent_snapshots_for_domain(
            domain.id,
            vec![snapshot(&tabs[0], 281, 10), snapshot(&tabs[1], 282, 20)],
        );
        for tab in &tabs {
            mux.set_mirrored_agent_badge(
                tab.tab_id(),
                AgentTabBadgeState {
                    waiting_on_user: true,
                    needs_attention: true,
                },
            );
        }
        let oldest = || {
            mux.activate_agent_needing_attention(window_id, AttentionQueueEnd::Oldest)
                .unwrap()
        };
        assert_eq!(oldest(), Some((tabs[0].tab_id(), 281)));

        // Once the reply shown is marked seen, before the server's next
        // snapshot, the next press moves on, and the tab's badge clears.
        mux.mark_mirrored_agent_attention_seen(281);
        assert_eq!(oldest(), Some((tabs[1].tab_id(), 282)));
        assert!(
            !mux.tab_badge_state_for_current_identity(tabs[0].tab_id())
                .needs_attention
        );
        assert!(
            mux.tab_badge_state_for_current_identity(tabs[1].tab_id())
                .needs_attention
        );
    }

    fn attention_test_size() -> TerminalSize {
        TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        }
    }

    /// Adds a window holding one tab mirrored from a server, with an agent
    /// pane for each entry and the first pane active. An entry's flag says
    /// whether that agent has an unseen reply, or `None` for a pane whose
    /// snapshot has not arrived. The tab's badge is what the server sends:
    /// it needs attention when any of its agents does.
    fn mirrored_agent_tab(
        mux: &Arc<Mux>,
        domain: &Arc<FakeDomain>,
        panes: &[(PaneId, Option<bool>)],
    ) -> (WindowId, TabId) {
        let size = attention_test_size();
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let fake_panes = panes
            .iter()
            .map(|(pane_id, _)| FakePane::new(*pane_id, size, domain.id))
            .collect::<Vec<_>>();
        tab.assign_pane(&fake_panes[0]);
        for pane in &fake_panes[1..] {
            tab.split_and_insert(
                0,
                SplitRequest {
                    direction: crate::tab::SplitDirection::Horizontal,
                    target_is_second: true,
                    size: crate::tab::SplitSize::Percent(50),
                    top_level: false,
                },
                pane.clone(),
            )
            .unwrap();
        }
        tab.set_active_idx(0);
        mux.add_tab_and_active_pane(&tab).unwrap();
        for pane in &fake_panes[1..] {
            mux.add_pane(pane).unwrap();
        }
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let tab_id = tab.tab_id();

        let metadata = sample_agent_metadata("mirrored");
        let snapshots = panes
            .iter()
            .filter_map(|(pane_id, needs_attention)| {
                let needs_attention = (*needs_attention)?;
                let mut runtime = AgentRuntimeSnapshot::new(&metadata);
                runtime.turn_state = AgentTurnState::WaitingOnUser;
                runtime.last_turn_completed_at =
                    Some(Utc.with_ymd_and_hms(2026, 11, 17, 16, 50, 0).unwrap());
                Some(AgentSnapshot {
                    metadata: metadata.clone(),
                    runtime,
                    pane_id: *pane_id,
                    tab_id,
                    window_id,
                    workspace: DEFAULT_WORKSPACE.to_string(),
                    domain_id: domain.id,
                    origin: AgentOrigin::Adopted,
                    detection_source: None,
                    needs_attention,
                })
            })
            .collect();
        mux.replace_mirrored_agent_snapshots_for_domain(domain.id, snapshots);
        mux.set_mirrored_agent_badge(
            tab_id,
            AgentTabBadgeState {
                waiting_on_user: true,
                needs_attention: panes.iter().any(|(_, needs)| *needs == Some(true)),
            },
        );
        (window_id, tab_id)
    }

    /// Handles notifications the way a focused window showing `shown` does,
    /// starting with `first` and then every notification that handling
    /// causes, and returns how many it handled and how many
    /// acknowledgements it sent to the server.
    fn run_shown_reply_cycle(
        mux: &Arc<Mux>,
        shown: ShownAgentPane,
        first: MuxNotification,
    ) -> (usize, usize) {
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from([first])));
        let queue_for_sub = Arc::clone(&queue);
        mux.subscribe(move |notification| {
            queue_for_sub.lock().push_back(notification);
            true
        });
        let (mut handled, mut sent) = (0, 0);
        loop {
            let Some(notification) = queue.lock().pop_front() else {
                break;
            };
            handled += 1;
            // Past the limit at which the mux reports a loop with its senders.
            assert!(handled <= 1_000, "notifications did not stop");
            let covered = notification
                .shown_reply_check()
                .is_some_and(|check| check.covers(shown.tab_id));
            if covered && mux.acknowledge_shown_agent_reply(shown) {
                sent += 1;
            }
        }
        (handled, sent)
    }

    #[test]
    fn a_shown_pane_is_not_acknowledged_for_the_reply_beside_it() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        // The shown agent has no unseen reply; the one beside it has.
        let (_window_id, tab_id) =
            mirrored_agent_tab(&mux, &domain, &[(291, Some(false)), (292, Some(true))]);
        let shown = ShownAgentPane {
            tab_id,
            pane_id: 291,
            mirrored: true,
        };
        let first = MuxNotification::TabTitleChanged {
            tab_id,
            title: String::new(),
        };

        assert_eq!(run_shown_reply_cycle(&mux, shown, first), (1, 0));
        assert_eq!(mux.pane_needs_attention(292), Some(true));
        assert!(
            mux.tab_badge_state_for_current_identity(tab_id)
                .needs_attention
        );
    }

    #[test]
    fn a_shown_reply_is_acknowledged_once() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let (window_id, tab_id) =
            mirrored_agent_tab(&mux, &domain, &[(291, Some(true)), (292, Some(true))]);
        let shown = ShownAgentPane {
            tab_id,
            pane_id: 291,
            mirrored: true,
        };

        // Marking the shown reply seen changes the pane, so its tab title
        // change is handled once more and finds nothing left to mark.
        let first = MuxNotification::WindowInvalidated(window_id);
        assert_eq!(run_shown_reply_cycle(&mux, shown, first), (2, 1));
        assert_eq!(mux.pane_needs_attention(291), Some(false));
        assert_eq!(mux.pane_needs_attention(292), Some(true));
        assert!(
            mux.tab_badge_state_for_current_identity(tab_id)
                .needs_attention
        );

        // A title change in another tab leaves the shown tab alone.
        let elsewhere = MuxNotification::TabTitleChanged {
            tab_id: tab_id + 1,
            title: String::new(),
        };
        assert_eq!(run_shown_reply_cycle(&mux, shown, elsewhere), (1, 0));
    }

    #[test]
    fn a_shown_pane_without_a_snapshot_is_acknowledged_by_its_tab_badge() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let (_window_id, tab_id) =
            mirrored_agent_tab(&mux, &domain, &[(291, None), (292, Some(true))]);
        let shown = ShownAgentPane {
            tab_id,
            pane_id: 291,
            mirrored: true,
        };
        let first = MuxNotification::TabTitleChanged {
            tab_id,
            title: String::new(),
        };

        // Until its snapshot arrives the shown pane goes by the tab's badge,
        // and the server ignores an acknowledgement for a reply already seen.
        assert_eq!(mux.pane_needs_attention(291), None);
        assert_eq!(run_shown_reply_cycle(&mux, shown, first), (1, 1));
    }

    #[test]
    fn marking_a_seen_pane_seen_again_does_not_notify_its_tab() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let (_window_id, tab_id) =
            mirrored_agent_tab(&mux, &domain, &[(291, Some(false)), (292, Some(true))]);
        let title_changes = Arc::new(Mutex::new(0usize));
        let title_changes_for_sub = Arc::clone(&title_changes);
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::TabTitleChanged { tab_id: changed, .. } if changed == tab_id) {
                *title_changes_for_sub.lock() += 1;
            }
            true
        });

        mux.mark_mirrored_agent_attention_seen(291);
        assert_eq!(*title_changes.lock(), 0);
        assert!(
            mux.tab_badge_state_for_current_identity(tab_id)
                .needs_attention
        );

        mux.mark_mirrored_agent_attention_seen(292);
        assert_eq!(*title_changes.lock(), 1);
        assert!(
            !mux.tab_badge_state_for_current_identity(tab_id)
                .needs_attention
        );

        mux.mark_mirrored_agent_attention_seen(292);
        assert_eq!(*title_changes.lock(), 1);
    }

    #[test]
    fn agent_needing_attention_is_taken_from_either_end_of_the_queue() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut tab_ids = vec![];
        for pane_id in [281, 282, 283] {
            let tab = Arc::new(Tab::new(&size));
            tab.assign_pane(&FakePane::new(pane_id, size, domain.id));
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let metadata = sample_agent_metadata(&format!("agent-{pane_id}"));
            mux.set_agent_metadata(pane_id, metadata).unwrap();
            tab_ids.push(tab.tab_id());
        }
        let (client_id, view_id) = register_test_client(&mux, "attention-queue-ends");
        mux.set_active_tab_for_client_view(view_id.as_ref(), window_id, tab_ids[0])
            .unwrap();
        let _identity = mux.with_identity(Some(client_id));

        // Unread replies finished in the order 282, 283, 281.
        let at = |minute| Utc.with_ymd_and_hms(2026, 10, 18, 12, minute, 0).unwrap();
        for (pane_id, minute) in [(281, 30), (282, 10), (283, 20)] {
            let metadata = mux.get_agent_metadata_for_pane(pane_id).unwrap();
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.turn_state = AgentTurnState::WaitingOnUser;
            runtime.last_turn_completed_at = Some(at(minute));
            mux.agent_runtime_by_pane.write().insert(pane_id, runtime);
        }

        assert_eq!(
            mux.activate_agent_needing_attention(window_id, AttentionQueueEnd::Oldest)
                .unwrap(),
            Some((tab_ids[1], 282))
        );
        assert_eq!(
            mux.activate_agent_needing_attention(window_id, AttentionQueueEnd::Newest)
                .unwrap(),
            Some((tab_ids[0], 281))
        );
        // The oldest of the rest, once the oldest is hidden.
        mux.set_tab_parked(window_id, tab_ids[1], true).unwrap();
        assert_eq!(
            mux.activate_agent_needing_attention(window_id, AttentionQueueEnd::Oldest)
                .unwrap(),
            Some((tab_ids[2], 283))
        );
    }

    #[test]
    fn automatic_tab_title_aggregates_harness_projects_independent_of_active_pane() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let first_pane = FakePane::new(245, size, domain.id);
        let second_pane = FakePane::new(246, size, domain.id);
        tab.assign_pane(&first_pane);
        let second_index = tab
            .split_and_insert(
                0,
                SplitRequest {
                    direction: crate::tab::SplitDirection::Horizontal,
                    target_is_second: true,
                    size: crate::tab::SplitSize::Percent(50),
                    top_level: false,
                },
                second_pane.clone(),
            )
            .unwrap();
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_pane(&second_pane).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut first = sample_agent_metadata("planner");
        first.declared_cwd = "file:///code/frontend".to_string();
        let mut second = sample_agent_metadata("reviewer");
        second.declared_cwd = "file:///code/backend".to_string();
        mux.set_mirrored_agent_metadata(first_pane.pane_id(), Some(&first));

        assert_eq!(
            mux.agent_folder_title_for_pane(first_pane.pane_id())
                .as_deref(),
            Some("frontend")
        );
        tab.set_active_idx_no_notify(second_index);
        assert_eq!(
            mux.effective_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("frontend")
        );

        let mut same_project = second.clone();
        same_project.declared_cwd = first.declared_cwd.clone();
        mux.set_mirrored_agent_metadata(second_pane.pane_id(), Some(&same_project));
        assert_eq!(
            mux.effective_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("frontend")
        );

        mux.set_mirrored_agent_metadata(second_pane.pane_id(), Some(&second));
        assert_eq!(
            mux.agent_folder_title_for_pane(second_pane.pane_id())
                .as_deref(),
            Some("backend")
        );
        assert_eq!(
            mux.effective_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("frontend+backend")
        );

        let third_pane = FakePane::new(247, size, domain.id);
        tab.split_and_insert(
            second_index,
            SplitRequest {
                direction: crate::tab::SplitDirection::Vertical,
                target_is_second: true,
                size: crate::tab::SplitSize::Percent(50),
                top_level: false,
            },
            third_pane.clone(),
        )
        .unwrap();
        mux.add_pane(&third_pane).unwrap();
        let mut third = sample_agent_metadata("database");
        third.declared_cwd = "file:///code/database".to_string();
        mux.set_mirrored_agent_metadata(third_pane.pane_id(), Some(&third));
        assert_eq!(
            mux.display_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("frontend+2")
        );
    }

    #[test]
    fn automatic_agent_folder_titles_use_compact_collision_suffixes() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let mut tab_ids = Vec::new();
        for ordinal in 1..=3 {
            let tab = Arc::new(Tab::new(&size));
            let pane = FakePane::new(alloc_pane_id(), size, domain.id);
            let pane_id = pane.pane_id();
            tab.assign_pane(&pane);
            mux.add_tab_and_active_pane(&tab).unwrap();
            mux.add_tab_to_window(&tab, window_id).unwrap();
            let mut metadata = sample_agent_metadata(&format!("wakterm-{ordinal}"));
            metadata.declared_cwd = "file:///code/wakterm".to_string();
            mux.set_agent_metadata(pane_id, metadata).unwrap();
            tab_ids.push(tab.tab_id());
        }

        let titles = mux.effective_tab_titles_for_window(window_id);
        assert_eq!(titles.get(&tab_ids[0]).map(String::as_str), Some("wakterm"));
        assert_eq!(
            titles.get(&tab_ids[1]).map(String::as_str),
            Some("wakterm2")
        );
        assert_eq!(
            titles.get(&tab_ids[2]).map(String::as_str),
            Some("wakterm3")
        );

        mux.get_tab(tab_ids[2]).unwrap().set_title("wakterm2");
        let titles = mux.effective_tab_titles_for_window(window_id);
        assert_eq!(titles.get(&tab_ids[0]).map(String::as_str), Some("wakterm"));
        assert_eq!(
            titles.get(&tab_ids[1]).map(String::as_str),
            Some("wakterm3")
        );
        assert_eq!(
            titles.get(&tab_ids[2]).map(String::as_str),
            Some("wakterm2")
        );
    }

    #[test]
    fn automatic_tab_title_uses_cwd_when_nested_shell_clears_pane_title() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane: Arc<dyn Pane> = FakePane::new_title_only(
            248,
            size,
            domain.id,
            "",
            "/code/hyperliquid-participant-feed-re",
        );
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        assert_eq!(
            mux.effective_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("hyperliquid-participant-feed-re")
        );
    }

    #[test]
    fn effective_tab_title_badges_tabs_waiting_on_user() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        tab.set_title("🤖 🤖 scrape");
        let pane = FakePane::new(43, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("scraper"))
            .unwrap();

        {
            let mut runtime_by_pane = mux.agent_runtime_by_pane.write();
            let runtime = runtime_by_pane.get_mut(&pane_id).unwrap();
            runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
            runtime.last_turn_completed_at =
                Some(Utc.with_ymd_and_hms(2026, 3, 18, 12, 0, 0).unwrap());
        }

        let _config = TestConfigGuard::new("turn", "🤖 ");
        // Known harness (Codex) → text badge suppressed, icon takes over
        assert_eq!(mux.effective_tab_title(tab.tab_id()), "scrape");
        // But the icon should be visible
        let icons = mux.visible_harness_icons_for_tab(tab.tab_id(), None);
        assert_eq!(icons.len(), 1);
        assert!(matches!(icons[0], crate::agent::AgentHarness::Codex));
    }

    #[test]
    fn effective_tab_title_uses_text_badge_for_unknown_harness() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        tab.set_title("scrape");
        let pane = FakePane::new(143, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        // Use an unknown harness so the text badge is the only indicator
        let mut metadata = sample_agent_metadata("scraper");
        metadata.launch_cmd = "unknown-tool".to_string();
        mux.set_agent_metadata(pane_id, metadata).unwrap();

        {
            let mut runtime_by_pane = mux.agent_runtime_by_pane.write();
            let runtime = runtime_by_pane.get_mut(&pane_id).unwrap();
            runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
            runtime.last_turn_completed_at =
                Some(Utc.with_ymd_and_hms(2026, 3, 18, 12, 0, 0).unwrap());
        }

        // Unknown harness → text badge is used as fallback
        let _config = TestConfigGuard::new("turn", "🤖 ");
        assert_eq!(mux.effective_tab_title(tab.tab_id()), "🤖 scrape");
        assert_eq!(
            mux.effective_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("scrape")
        );
        assert_eq!(
            mux.display_tab_titles_for_window(window_id)
                .get(&tab.tab_id())
                .map(String::as_str),
            Some("🤖 scrape")
        );
        // No harness icon available
        assert!(mux
            .visible_harness_icons_for_tab(tab.tab_id(), None)
            .is_empty());

        // With empty badge text → no badge at all
        let _config2 = TestConfigGuard::new("turn", "");
        assert_eq!(mux.effective_tab_title(tab.tab_id()), "scrape");
    }

    #[test]
    fn attention_badge_clears_globally_when_any_client_focuses_agent() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let _config = TestConfigGuard::new("attention", "🤖 ");

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        tab.set_title("scrape");
        let pane = FakePane::new(44, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("scraper"))
            .unwrap();

        {
            let mut runtime_by_pane = mux.agent_runtime_by_pane.write();
            let runtime = runtime_by_pane.get_mut(&pane_id).unwrap();
            runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
            runtime.last_turn_completed_at =
                Some(Utc.with_ymd_and_hms(2026, 3, 18, 12, 30, 0).unwrap());
        }

        let client_a = Arc::new(ClientId::new());
        let view_a = Arc::new(ClientViewId("view-a".to_string()));
        mux.register_client(client_a.clone(), view_a.clone());
        mux.set_active_tab_for_client_view(view_a.as_ref(), window_id, tab.tab_id())
            .unwrap();

        let client_b = Arc::new(ClientId::new());
        let view_b = Arc::new(ClientViewId("view-b".to_string()));
        mux.register_client(client_b.clone(), view_b.clone());
        mux.set_active_tab_for_client_view(view_b.as_ref(), window_id, tab.tab_id())
            .unwrap();

        // Known harness → text badge suppressed, but icons reflect attention state
        assert_eq!(
            mux.effective_tab_title_for_view(view_a.as_ref(), tab.tab_id()),
            "scrape"
        );
        assert_eq!(
            mux.effective_tab_title_for_view(view_b.as_ref(), tab.tab_id()),
            "scrape"
        );
        // Both views see the icon (attention mode, neither has acknowledged)
        assert_eq!(
            mux.visible_harness_icons_for_tab(tab.tab_id(), Some(view_a.as_ref()))
                .len(),
            1
        );
        assert_eq!(
            mux.visible_harness_icons_for_tab(tab.tab_id(), Some(view_b.as_ref()))
                .len(),
            1
        );

        mux.set_focused_pane_for_client(client_a.as_ref(), pane_id)
            .unwrap();
        mux.acknowledge_agent_attention(pane_id);

        // Review acknowledgement is shared across clients.
        assert_eq!(
            mux.visible_harness_icons_for_tab(tab.tab_id(), Some(view_a.as_ref()))
                .len(),
            0
        );
        assert_eq!(
            mux.visible_harness_icons_for_tab(tab.tab_id(), Some(view_b.as_ref()))
                .len(),
            0
        );
    }

    #[test]
    fn attention_badge_clears_for_current_identity_focus_path() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        config::use_test_configuration();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let _config = TestConfigGuard::new("attention", "🤖 ");

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        tab.set_title("scrape");
        let pane = FakePane::new(144, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("scraper"))
            .unwrap();

        {
            let mut runtime_by_pane = mux.agent_runtime_by_pane.write();
            let runtime = runtime_by_pane.get_mut(&pane_id).unwrap();
            runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
            runtime.last_turn_completed_at =
                Some(Utc.with_ymd_and_hms(2026, 3, 18, 13, 0, 0).unwrap());
        }

        let (client_id, view_id) = register_test_client(&mux, "focus-view");
        mux.set_active_tab_for_client_view(view_id.as_ref(), window_id, tab.tab_id())
            .unwrap();

        // Known harness → text badge suppressed, icon shows attention
        assert_eq!(
            mux.effective_tab_title_for_view(view_id.as_ref(), tab.tab_id()),
            "scrape"
        );
        assert_eq!(
            mux.visible_harness_icons_for_tab(tab.tab_id(), Some(view_id.as_ref()))
                .len(),
            1
        );

        let _identity = mux.with_identity(Some(client_id));
        mux.focus_pane_and_containing_tab(pane_id).unwrap();

        // After focusing, attention is acknowledged → icon hidden
        assert_eq!(
            mux.visible_harness_icons_for_tab(tab.tab_id(), Some(view_id.as_ref()))
                .len(),
            0
        );
    }

    #[test]
    fn agent_names_are_unique_across_panes_but_replaceable_on_same_pane() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);

        let tab_a = Arc::new(Tab::new(&size));
        let pane_a = FakePane::new(41, size, domain.id);
        tab_a.assign_pane(&pane_a);
        mux.add_tab_and_active_pane(&tab_a).unwrap();
        mux.add_tab_to_window(&tab_a, window_id).unwrap();

        let tab_b = Arc::new(Tab::new(&size));
        let pane_b = FakePane::new(42, size, domain.id);
        tab_b.assign_pane(&pane_b);
        mux.add_tab_and_active_pane(&tab_b).unwrap();
        mux.add_tab_to_window(&tab_b, window_id).unwrap();

        mux.set_agent_metadata(pane_a.pane_id(), sample_agent_metadata("alpha"))
            .unwrap();

        let err = mux
            .set_agent_metadata(pane_b.pane_id(), sample_agent_metadata("alpha"))
            .unwrap_err();
        assert!(err.to_string().contains("already assigned"));

        mux.set_agent_metadata(pane_a.pane_id(), sample_agent_metadata("beta"))
            .unwrap();
        let agents = mux.list_agents();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].metadata.name, "beta");
        assert_eq!(agents[0].pane_id, pane_a.pane_id());
    }

    #[test]
    fn duplicate_restored_agent_ids_are_reminted_once() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab_a = Arc::new(Tab::new(&size));
        let pane_a = FakePane::new(51, size, domain.id);
        tab_a.assign_pane(&pane_a);
        mux.add_tab_and_active_pane(&tab_a).unwrap();
        mux.add_tab_to_window(&tab_a, window_id).unwrap();
        let tab_b = Arc::new(Tab::new(&size));
        let pane_b = FakePane::new(52, size, domain.id);
        tab_b.assign_pane(&pane_b);
        mux.add_tab_and_active_pane(&tab_b).unwrap();
        mux.add_tab_to_window(&tab_b, window_id).unwrap();

        let mut first = sample_agent_metadata("first");
        first.agent_id = "detected-pane-25".to_string();
        let mut second = sample_agent_metadata("second");
        second.agent_id = first.agent_id.clone();
        mux.restore_agent_metadata(pane_a.pane_id(), first).unwrap();
        mux.restore_agent_metadata(pane_b.pane_id(), second)
            .unwrap();

        let first = mux.get_agent_metadata_for_pane(pane_a.pane_id()).unwrap();
        let second = mux.get_agent_metadata_for_pane(pane_b.pane_id()).unwrap();
        assert_eq!(first.agent_id, "detected-pane-25");
        assert_ne!(second.agent_id, first.agent_id);
        assert!(uuid::Uuid::parse_str(&second.agent_id).is_ok());
        assert_eq!(
            mux.agent_api_catalog()
                .agents
                .into_iter()
                .map(|agent| agent.agent_id)
                .collect::<HashSet<_>>()
                .len(),
            2
        );
    }

    #[test]
    fn restored_app_server_idle_status_allows_immediate_admission() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(53, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        mux.codex_app_server
            .record_thread_bootstrap(&serde_json::json!({
                "thread": {
                    "id": "thread-restored-idle",
                    "status": {"type": "idle"}
                },
                "initialTurnsPage": {
                    "data": [
                        {"id": "running", "completedAt": null},
                        {"id": "previous", "completedAt": 1_777_000_002}
                    ]
                }
            }));

        let mut metadata = sample_agent_metadata("restored-idle");
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-restored-idle".to_string(),
            session_id: "session-restored-idle".to_string(),
            executable: "codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec![],
        });
        mux.restore_agent_metadata(pane_id, metadata.clone())
            .unwrap();

        let runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
        assert_eq!(
            runtime.turn_state,
            crate::agent::AgentTurnState::WaitingOnUser
        );
        assert_eq!(runtime.status, crate::agent::AgentStatus::Idle);
        assert_eq!(
            runtime.last_turn_completed_at,
            Utc.timestamp_opt(1_777_000_002, 0).single()
        );

        let request = crate::agent_admission::AgentPromptAdmissionRequest {
            request_id: "restored-idle-request".to_string(),
            agent_id: metadata.agent_id.clone(),
            incarnation_id: crate::agent_admission::incarnation_id(&metadata).unwrap(),
            prompt: "continue".to_string(),
            paste: false,
            return_final: false,
            timeout_ms: 0,
            mode: crate::agent_admission::AgentPromptMode::Idle,
        };
        let crate::agent_admission::AgentAdmissionCapture::Candidate(candidate) =
            mux.capture_agent_admission(request)
        else {
            panic!("restored idle app-server agent should be an admission candidate");
        };
        assert_eq!(
            candidate.runtime.turn_state,
            crate::agent::AgentTurnState::WaitingOnUser
        );
        let receipt = mux
            .validate_agent_admission(&candidate)
            .expect("fake pane should fail only at its unsupported atomic-write boundary");
        assert_eq!(
            receipt.status,
            crate::agent_admission::AgentAdmissionStatus::Unsupported
        );
    }

    #[test]
    fn restored_managed_codex_tracks_shell_to_tui_to_shell_transition() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let (initial_shell, _) = FakePane::new_detected_counted(
            55,
            size,
            domain.id,
            "zsh",
            "/code/restored-managed",
            "/usr/bin/zsh",
            &["zsh", "-l", "-i", "-c", "codex resume --remote ..."],
        );
        let pane_id = initial_shell.pane_id();
        let initial_shell: Arc<dyn Pane> = initial_shell;
        tab.assign_pane(&initial_shell);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut metadata = sample_agent_metadata("restored_managed");
        metadata.declared_cwd = "/code/restored-managed".to_string();
        metadata.adopted_pid = None;
        metadata.adopted_start_time = None;
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "01a02767-c120-77b2-88a1-4e17c93a7549".to_string(),
            session_id: "01a02767-c120-77b2-88a1-4e17c93a7549".to_string(),
            executable: "/usr/local/bin/codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec!["-a".to_string(), "never".to_string()],
        });
        mux.restore_agent_metadata(pane_id, metadata.clone())
            .unwrap();

        let restored = mux.get_agent_metadata_for_pane(pane_id).unwrap();
        assert_eq!(restored.adopted_pid, None);
        assert_eq!(restored.adopted_start_time, None);

        let (mut remote_tui, _) = FakePane::new_detected_counted(
            pane_id,
            size,
            domain.id,
            "codex",
            "/code/restored-managed",
            "/usr/local/bin/codex",
            &[
                "codex",
                "resume",
                "--remote",
                "unix:///run/user/1000/wakterm/codex-app-server.sock",
                "01a02767-c120-77b2-88a1-4e17c93a7549",
            ],
        );
        let process = Arc::get_mut(&mut remote_tui)
            .expect("remote TUI pane is uniquely owned")
            .foreground_process_info
            .as_mut()
            .expect("remote TUI process info");
        process.pid = 2;
        process.start_time = 2;
        mux.panes
            .write()
            .insert(pane_id, remote_tui as Arc<dyn Pane>);

        mux.record_agent_output(pane_id);

        let agent = mux
            .list_agents()
            .into_iter()
            .find(|agent| agent.pane_id == pane_id)
            .expect("managed agent remains registered after the TUI starts");
        assert_eq!(agent.origin, AgentOrigin::Managed);
        assert_eq!(agent.metadata.agent_id, metadata.agent_id);
        assert_eq!(
            agent
                .metadata
                .codex_app_server
                .as_ref()
                .map(|session| session.thread_id.as_str()),
            Some("01a02767-c120-77b2-88a1-4e17c93a7549")
        );
        assert_eq!(agent.metadata.adopted_pid, Some(2));
        assert_eq!(agent.metadata.adopted_start_time, Some(2));

        let (mut stopped_tui, _) = FakePane::new_detected_counted(
            pane_id,
            size,
            domain.id,
            "codex",
            "/code/restored-managed",
            "/usr/local/bin/codex",
            &[
                "codex",
                "resume",
                "--remote",
                "unix:///run/user/1000/wakterm/codex-app-server.sock",
                "01a02767-c120-77b2-88a1-4e17c93a7549",
            ],
        );
        let process = Arc::get_mut(&mut stopped_tui)
            .expect("stopped TUI pane is uniquely owned")
            .foreground_process_info
            .as_mut()
            .expect("stopped TUI process info");
        process.pid = 2;
        process.start_time = 2;
        process.status = LocalProcessStatus::Stop;
        mux.panes
            .write()
            .insert(pane_id, stopped_tui as Arc<dyn Pane>);
        mux.record_agent_output(pane_id);
        assert!(mux.get_agent_metadata_for_pane(pane_id).is_some());

        let (returned_shell, _) = FakePane::new_detected_counted(
            pane_id,
            size,
            domain.id,
            "zsh",
            "/code/restored-managed",
            "/usr/bin/zsh",
            &["zsh", "-l"],
        );
        mux.panes
            .write()
            .insert(pane_id, returned_shell as Arc<dyn Pane>);
        mux.record_agent_output(pane_id);

        assert!(mux.get_agent_metadata_for_pane(pane_id).is_none());
    }

    #[test]
    fn registered_requests_recover_only_at_authoritative_mux_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-requests.sqlite3");
        let metadata = sample_agent_metadata("recovery");
        let mut metadata = metadata;
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "recovery-thread".to_string(),
            session_id: "recovery-session".to_string(),
            executable: "codex".to_string(),
            version: "test".to_string(),
            tui_args: vec![],
        });
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.transport = crate::agent::AgentTransport::CodexAppServerTui;
        runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
        let request = AgentRequest::new_managed_codex(
            "pending-before-restart".to_string(),
            &metadata,
            7,
            &runtime,
            crate::agent_admission::incarnation_id(&metadata).unwrap(),
            0,
            true,
            "do work",
            false,
            0,
            None,
        )
        .unwrap();
        let first = Mux::new_with_agent_state_path(None, path.clone());
        first.start_agent_event_runtime_epoch().unwrap();
        first.agent_request_store.create(&request).unwrap();
        let mut submitted = request.clone();
        submitted.request_id = "submitted-before-restart".to_string();
        first.agent_request_store.create(&submitted).unwrap();
        submitted.mark_submitted();
        first.agent_request_store.save(&mut submitted).unwrap();
        assert!(first.list_agent_request_events(0, 10).unwrap().is_empty());
        drop(first);

        let recovered = Mux::new_with_agent_state_path(None, path.clone());
        // Reading durable state alone is not a recovery boundary.
        assert!(recovered
            .list_agent_request_events(0, 10)
            .unwrap()
            .is_empty());
        recovered.start_agent_event_runtime_epoch().unwrap();
        let events = recovered.list_agent_request_events(0, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].request_id, request.request_id);
        assert_eq!(events[0].state, AgentRequestState::Indeterminate);
        assert_eq!(
            events[0].detail.as_deref(),
            Some("mux restarted before prompt submission was durably confirmed")
        );
        assert_eq!(
            recovered
                .agent_request_store
                .get(&submitted.request_id)
                .unwrap(),
            Some(submitted)
        );
        let mut current = request.clone();
        current.request_id = "pending-in-current-runtime".to_string();
        recovered.agent_request_store.create(&current).unwrap();
        assert_eq!(recovered.list_agent_request_events(0, 10).unwrap(), events);
        recovered
            .agent_request_store
            .delete_registered(&current.request_id)
            .unwrap();
        drop(recovered);
        let next = Mux::new_with_agent_state_path(None, path);
        next.start_agent_event_runtime_epoch().unwrap();
        assert_eq!(next.list_agent_request_events(0, 10).unwrap(), events);
    }

    #[test]
    fn app_server_notifications_change_a_runtime_only_on_the_main_thread() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane: Arc<dyn Pane> = FakePane::new_title_only(57, size, domain.id, "managed", "/tmp");
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("managed");
        metadata.adopted_pid = None;
        metadata.adopted_start_time = None;
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-managed".to_string(),
            session_id: "session-managed".to_string(),
            executable: "codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec![],
        });
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.transport = crate::agent::AgentTransport::CodexAppServerTui;
        runtime.alive = true;
        mux.install_agent_metadata_runtime_without_process_identity(pane_id, metadata, runtime)
            .unwrap();
        mux.apply_codex_app_server_notification(&serde_json::json!({
            "method": "turn/started",
            "params": {"threadId": "thread-managed", "turn": {"id": "turn-managed"}}
        }));
        let turn_state = || {
            mux.agent_runtime_by_pane.read()[&pane_id]
                .turn_state
                .clone()
        };
        assert_eq!(turn_state(), crate::agent::AgentTurnState::WaitingOnAgent);

        // The connection reads on a thread of its own.
        std::thread::spawn(|| {
            crate::codex_app_server::apply_notification_on_main_thread(serde_json::json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "thread-managed",
                    "turn": {"id": "turn-managed", "status": "completed", "items": []}
                }
            }));
        })
        .join()
        .unwrap();
        // Nothing changed off the main thread, where a refresh could have
        // written over it.
        assert_eq!(turn_state(), crate::agent::AgentTurnState::WaitingOnAgent);
        wait_for_main_thread_work(
            &executor,
            || turn_state() == crate::agent::AgentTurnState::WaitingOnUser,
            "the turn's completion",
        );
    }

    #[test]
    fn concurrent_return_final_admission_and_watch_preserve_submission_and_correlation() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        mux.start_agent_event_runtime_epoch().unwrap();

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let mut pane = FakePane::new_title_only(56, size, domain.id, "managed-return", "/tmp");
        Arc::get_mut(&mut pane).unwrap().submitted_prompts = Some(Mutex::new(Vec::new()));
        let pane: Arc<dyn Pane> = pane;
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut metadata = sample_agent_metadata("managed-return");
        metadata.adopted_pid = None;
        metadata.adopted_start_time = None;
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-managed-return".to_string(),
            session_id: "session-managed-return".to_string(),
            executable: "codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec![],
        });
        let incarnation = crate::agent_admission::incarnation_id(&metadata).unwrap();
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.transport = crate::agent::AgentTransport::CodexAppServerTui;
        runtime.turn_state = crate::agent::AgentTurnState::WaitingOnUser;
        runtime.status = crate::agent::AgentStatus::Idle;
        runtime.alive = true;
        mux.install_agent_metadata_runtime_without_process_identity(
            pane_id,
            metadata.clone(),
            runtime.clone(),
        )
        .unwrap();

        let baseline = mux.agent_event_store.latest_sequence();
        let admission = crate::agent_admission::AgentPromptAdmissionRequest {
            request_id: "managed-return-request".to_string(),
            agent_id: metadata.agent_id.clone(),
            incarnation_id: incarnation,
            prompt: "do work".to_string(),
            paste: false,
            return_final: true,
            timeout_ms: 0,
            mode: crate::agent_admission::AgentPromptMode::Idle,
        };
        let service = mux.agent_service();
        let candidate = match service.capture_admission(admission.clone()) {
            crate::agent_admission::AgentAdmissionCapture::Candidate(candidate) => {
                candidate.refresh()
            }
            crate::agent_admission::AgentAdmissionCapture::Rejected(receipt) => {
                panic!("{:?}", receipt)
            }
        };
        assert!(service.validate_admission(&candidate).is_none());
        let proposed = candidate.proposed_return_request().unwrap().unwrap();
        let store = service.request_store();
        let writer_store = store.clone();
        let proposed_for_writer = proposed.clone();
        let (registered_tx, registered_rx) = std::sync::mpsc::channel();
        let (submit_tx, submit_rx) = std::sync::mpsc::channel();
        // Admission uses background database jobs. Hold that job at its durable
        // Registered boundary while the main thread serves terminal observers.
        let admission_writer = std::thread::spawn(move || {
            let (mut request, created) = writer_store.create(&proposed_for_writer).unwrap();
            assert!(created);
            registered_tx.send(()).unwrap();
            // Longer than the main thread's waits for observers can take
            // together on a loaded machine.
            submit_rx.recv_timeout(Duration::from_secs(120)).unwrap();
            request.mark_submitted();
            writer_store.save(&mut request).unwrap();
            request
        });
        registered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(service.list_request_events(0, 100).unwrap().is_empty());
        assert_eq!(
            mux.get_agent_request(&admission.request_id).unwrap(),
            Some(proposed.clone())
        );
        assert!(service.validate_admission(&candidate).is_none());
        service.write_admitted_prompt(&candidate).unwrap();

        mux.apply_codex_app_server_notification(&serde_json::json!({
            "method": "turn/started",
            "params": {
                "threadId": "thread-managed-return",
                "turn": {"id": "turn-managed-return", "startedAt": 1_777_000_000}
            }
        }));
        mux.apply_codex_app_server_notification(&serde_json::json!({
            "method": "turn/completed",
            "params": {
                "threadId": "thread-managed-return",
                "turn": {
                    "id": "turn-managed-return",
                    "status": "completed",
                    "completedAt": 1_777_000_002,
                    "items": [{
                        "id": "message-managed-return",
                        "type": "agentMessage",
                        "text": "managed exact final"
                    }]
                }
            }
        }));

        wait_for_main_thread_work(
            &executor,
            || {
                mux.agent_event_store
                    .read_page(baseline, 100)
                    .is_ok_and(|page| {
                        page.events.iter().any(|event| {
                            event.kind == crate::agent_event::AgentEventKind::TurnFinal
                                && event.turn_id.as_deref() == Some("turn-managed-return")
                        })
                    })
            },
            "managed return-final durable events",
        );

        // Even provider events arriving before Submitted is durable must not
        // advance a Registered snapshot or leave an orphan terminal sequence.
        assert!(service.list_request_events(0, 100).unwrap().is_empty());
        assert_eq!(
            store.get(&admission.request_id).unwrap(),
            Some(proposed.clone())
        );
        submit_tx.send(()).unwrap();
        let submitted = admission_writer.join().unwrap();
        let receipt =
            crate::agent_admission::AgentAdmissionReceipt::accepted(&admission, Some(submitted));
        assert!(receipt.definitive);
        assert_eq!(receipt.request_id, admission.request_id);

        let completed = mux
            .get_agent_request("managed-return-request")
            .unwrap()
            .expect("managed return request");
        assert_eq!(completed.state, AgentRequestState::Completed);
        assert_eq!(
            completed.provider_turn_id.as_deref(),
            Some("turn-managed-return")
        );
        assert_eq!(
            completed.final_message.as_deref(),
            Some("managed exact final")
        );
        assert!(crate::agent_admission::request_matches_admission(
            &completed, &admission
        ));
        let events = service.list_request_events(0, 100).unwrap();
        assert_eq!(events, vec![completed.clone()]);
        let sequence = completed.terminal_event_sequence.unwrap();
        assert!(service
            .list_request_events(sequence, 100)
            .unwrap()
            .is_empty());
        // Repeating the admission's durable claim returns its correlated result.
        let (replayed, created) = store.create(&proposed).unwrap();
        assert!(!created);
        assert_eq!(replayed, completed);
        assert_eq!(
            pane.downcast_ref::<FakePane>()
                .unwrap()
                .submitted_prompts
                .as_ref()
                .unwrap()
                .lock()
                .as_slice(),
            &[("do work".to_string(), false)]
        );
        assert_eq!(mux.agent_input_generation(pane_id), 1);
    }

    #[test]
    fn stale_observer_update_cannot_reopen_completed_app_server_turn() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        mux.start_agent_event_runtime_epoch().unwrap();

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(54, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut metadata = sample_agent_metadata("observer-race");
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-observer-race".to_string(),
            session_id: "session-observer-race".to_string(),
            executable: "codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec![],
        });
        mux.restore_agent_metadata(pane_id, metadata.clone())
            .unwrap();
        assert!(mux
            .agent_observer_state_by_pane
            .read()
            .get(&pane_id)
            .is_none());

        mux.apply_codex_app_server_notification(&serde_json::json!({
            "method": "turn/started",
            "params": {
                "threadId": "thread-observer-race",
                "turn": {"id": "turn-observer-race"}
            }
        }));
        let stale_running_runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
        assert_eq!(
            stale_running_runtime.turn_state,
            crate::agent::AgentTurnState::WaitingOnAgent
        );
        mux.agent_observer_state_by_pane.write().insert(
            pane_id,
            AgentObserverState {
                latest_generation: 1,
                inflight_generation: Some(1),
                ..AgentObserverState::default()
            },
        );

        mux.apply_codex_app_server_notification(&serde_json::json!({
            "method": "turn/completed",
            "params": {
                "threadId": "thread-observer-race",
                "turn": {
                    "id": "turn-observer-race",
                    "status": "completed",
                    "items": [{
                        "id": "message-observer-race",
                        "type": "agentMessage",
                        "text": "done"
                    }]
                }
            }
        }));

        let final_sequence = (0..100)
            .find_map(|_| {
                let page = mux.agent_event_store.read_page(0, 100).unwrap();
                page.events
                    .iter()
                    .find(|event| {
                        event.kind == crate::agent_event::AgentEventKind::TurnFinal
                            && event.turn_id.as_deref() == Some("turn-observer-race")
                    })
                    .map(|event| event.sequence)
                    .or_else(|| {
                        std::thread::sleep(Duration::from_millis(10));
                        None
                    })
            })
            .expect("app-server final was not persisted");
        assert!(final_sequence > 0);

        mux.apply_agent_observer_update(AgentObserverUpdate {
            pane_id,
            generation: 1,
            process: mux.observed_process(pane_id),
            runtime: stale_running_runtime,
            queue_delay: Duration::ZERO,
            refresh_elapsed: Duration::ZERO,
            schedule_trailing_refresh: false,
            observed_stamps: None,
            opencode_settled: None,
        });

        let runtime = mux.agent_runtime_by_pane.read()[&pane_id].clone();
        assert_eq!(runtime.status, crate::agent::AgentStatus::Idle);
        assert_eq!(
            runtime.turn_state,
            crate::agent::AgentTurnState::WaitingOnUser
        );
        assert_eq!(
            runtime.observed_turn.as_ref().map(|turn| &turn.outcome),
            Some(&crate::agent::AgentObservedTurnOutcome::Completed)
        );
        assert!(mux
            .agent_observer_state_by_pane
            .read()
            .get(&pane_id)
            .is_none());

        let catalog_agent = mux
            .agent_api_catalog()
            .agents
            .into_iter()
            .find(|agent| agent.agent_id == metadata.agent_id)
            .expect("catalog agent");
        assert_eq!(catalog_agent.status, "idle");
        assert_eq!(catalog_agent.turn_state, "waiting_on_user");

        let request = crate::agent_admission::AgentPromptAdmissionRequest {
            request_id: "observer-race-request".to_string(),
            agent_id: metadata.agent_id.clone(),
            incarnation_id: crate::agent_admission::incarnation_id(&metadata).unwrap(),
            prompt: "continue".to_string(),
            paste: false,
            return_final: true,
            timeout_ms: 0,
            mode: crate::agent_admission::AgentPromptMode::Idle,
        };
        let crate::agent_admission::AgentAdmissionCapture::Candidate(candidate) =
            mux.capture_agent_admission(request)
        else {
            panic!("completed app-server agent should be an admission candidate");
        };
        assert_eq!(candidate.runtime.status, crate::agent::AgentStatus::Idle);
        assert_eq!(
            candidate.runtime.turn_state,
            crate::agent::AgentTurnState::WaitingOnUser
        );
    }

    #[test]
    fn spawn_tab_in_existing_window_uses_provided_size() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;
        let (client_id, _view_id) = register_test_client(&mux, "spawn-test");
        let _identity = mux.with_identity(Some(client_id));

        smol::block_on(async move {
            let window_builder = mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
            let window_id = *window_builder;

            let stale = TerminalSize {
                rows: 1,
                cols: 1,
                pixel_width: 8,
                pixel_height: 16,
                dpi: 96,
            };
            let stale_tab = Arc::new(Tab::new(&stale));
            stale_tab.assign_pane(&FakePane::new(1, stale, domain.id));
            mux.add_tab_and_active_pane(&stale_tab).unwrap();
            mux.add_tab_to_window(&stale_tab, window_id).unwrap();

            let desired = TerminalSize {
                rows: 40,
                cols: 120,
                pixel_width: 1200,
                pixel_height: 800,
                dpi: 96,
            };

            let (spawned_tab, _pane, spawned_window_id) = mux
                .spawn_tab_or_window(
                    Some(window_id),
                    config::keyassignment::SpawnTabDomain::DefaultDomain,
                    None,
                    None,
                    desired,
                    Some(1),
                    DEFAULT_WORKSPACE.to_string(),
                    None,
                )
                .await
                .unwrap();

            assert_eq!(spawned_window_id, window_id);
            assert_eq!(*domain.last_spawn_size.lock(), Some(desired));
            assert_eq!(stale_tab.get_size(), desired);
            assert_eq!(spawned_tab.get_size(), desired);
        });
    }

    #[test]
    fn spawn_tab_in_existing_window_uses_explicit_current_pane_without_client_view() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        smol::block_on(async move {
            let window_builder = mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
            let window_id = *window_builder;

            let stale = TerminalSize {
                rows: 1,
                cols: 1,
                pixel_width: 8,
                pixel_height: 16,
                dpi: 96,
            };
            let stale_tab = Arc::new(Tab::new(&stale));
            let source_pane = FakePane::new(1, stale, domain.id);
            stale_tab.assign_pane(&source_pane);
            mux.add_tab_and_active_pane(&stale_tab).unwrap();
            mux.add_tab_to_window(&stale_tab, window_id).unwrap();

            let desired = TerminalSize {
                rows: 40,
                cols: 120,
                pixel_width: 1200,
                pixel_height: 800,
                dpi: 96,
            };

            let (spawned_tab, _pane, spawned_window_id) = mux
                .spawn_tab_or_window(
                    Some(window_id),
                    config::keyassignment::SpawnTabDomain::DefaultDomain,
                    None,
                    None,
                    desired,
                    Some(1),
                    DEFAULT_WORKSPACE.to_string(),
                    None,
                )
                .await
                .unwrap();

            assert_eq!(spawned_window_id, window_id);
            assert_eq!(*domain.last_spawn_size.lock(), Some(desired));
            assert_eq!(stale_tab.get_size(), desired);
            assert_eq!(spawned_tab.get_size(), desired);
        });
    }

    #[test]
    fn spawn_tab_in_existing_window_requires_explicit_current_pane() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        smol::block_on(async move {
            let window_builder = mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
            let window_id = *window_builder;

            let stale = TerminalSize {
                rows: 1,
                cols: 1,
                pixel_width: 8,
                pixel_height: 16,
                dpi: 96,
            };
            let stale_tab = Arc::new(Tab::new(&stale));
            stale_tab.assign_pane(&FakePane::new(1, stale, domain.id));
            mux.add_tab_and_active_pane(&stale_tab).unwrap();
            mux.add_tab_to_window(&stale_tab, window_id).unwrap();

            let err = match mux
                .spawn_tab_or_window(
                    Some(window_id),
                    config::keyassignment::SpawnTabDomain::DefaultDomain,
                    None,
                    None,
                    stale,
                    None,
                    DEFAULT_WORKSPACE.to_string(),
                    None,
                )
                .await
            {
                Ok(_) => panic!("spawn_tab_or_window should require current_pane_id"),
                Err(err) => err,
            };

            assert!(err.to_string().contains("requires current_pane_id"));
        });
    }

    #[test]
    fn adopting_spawned_pane_does_not_consume_next_pane_id() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        smol::block_on(async move {
            let window_builder = mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);
            let window_id = *window_builder;

            let stale = TerminalSize {
                rows: 1,
                cols: 1,
                pixel_width: 8,
                pixel_height: 16,
                dpi: 96,
            };
            let stale_tab = Arc::new(Tab::new(&stale));
            let source_pane = FakePane::new(1, stale, domain.id);
            stale_tab.assign_pane(&source_pane);
            mux.add_tab_and_active_pane(&stale_tab).unwrap();
            mux.add_tab_to_window(&stale_tab, window_id).unwrap();

            let desired = TerminalSize {
                rows: 40,
                cols: 120,
                pixel_width: 1200,
                pixel_height: 800,
                dpi: 96,
            };

            // Pane IDs come from a process-wide counter, so a test running
            // alongside can take one between the two spawns. Adoption taking
            // an ID would skip one every time; one consecutive pair in a few
            // tries shows it takes none.
            let mut source_pane_id = source_pane.pane_id();
            let mut pairs = Vec::new();
            for attempt in 0..5 {
                let (_first_tab, first_pane, _) = mux
                    .spawn_tab_or_window(
                        Some(window_id),
                        config::keyassignment::SpawnTabDomain::DefaultDomain,
                        None,
                        None,
                        desired,
                        Some(source_pane_id),
                        DEFAULT_WORKSPACE.to_string(),
                        None,
                    )
                    .await
                    .unwrap();

                let first_pane_id = first_pane.pane_id();
                mux.set_agent_metadata(
                    first_pane_id,
                    sample_agent_metadata(&format!("adopted-{attempt}")),
                )
                .unwrap();

                let (_second_tab, second_pane, _) = mux
                    .spawn_tab_or_window(
                        Some(window_id),
                        config::keyassignment::SpawnTabDomain::DefaultDomain,
                        None,
                        None,
                        desired,
                        Some(first_pane_id),
                        DEFAULT_WORKSPACE.to_string(),
                        None,
                    )
                    .await
                    .unwrap();

                pairs.push((first_pane_id, second_pane.pane_id()));
                if second_pane.pane_id() == first_pane_id + 1 {
                    return;
                }
                source_pane_id = second_pane.pane_id();
            }
            panic!("adopting a pane took a pane ID in every try: {:?}", pairs);
        });
    }

    #[test]
    fn client_views_keep_independent_active_tabs_in_same_window() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let (client_a, view_a) = register_test_client(&mux, "view-a");
        let (_client_b, view_b) = register_test_client(&mux, "view-b");

        let size = TerminalSize {
            rows: 40,
            cols: 120,
            pixel_width: 1200,
            pixel_height: 800,
            dpi: 96,
        };

        let _identity = mux.with_identity(Some(client_a));
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);

        let tab_a = Arc::new(Tab::new(&size));
        tab_a.assign_pane(&FakePane::new(10, size, domain.id));
        mux.add_tab_and_active_pane(&tab_a).unwrap();
        mux.add_tab_to_window(&tab_a, window_id).unwrap();

        let tab_b = Arc::new(Tab::new(&size));
        tab_b.assign_pane(&FakePane::new(11, size, domain.id));
        mux.add_tab_and_active_pane(&tab_b).unwrap();
        mux.add_tab_to_window(&tab_b, window_id).unwrap();

        mux.set_active_tab_for_client_view(view_b.as_ref(), window_id, tab_b.tab_id())
            .unwrap();

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_a.as_ref(), window_id)
                .map(|tab| tab.tab_id()),
            Some(tab_a.tab_id())
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_b.as_ref(), window_id)
                .map(|tab| tab.tab_id()),
            Some(tab_b.tab_id())
        );

        mux.set_active_tab_for_client_view(view_a.as_ref(), window_id, tab_b.tab_id())
            .unwrap();

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_a.as_ref(), window_id)
                .map(|tab| tab.tab_id()),
            Some(tab_b.tab_id())
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_b.as_ref(), window_id)
                .map(|tab| tab.tab_id()),
            Some(tab_b.tab_id())
        );
    }

    #[test]
    fn removing_active_tab_reassigns_only_affected_view() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let (client_a, view_a) = register_test_client(&mux, "view-a");
        let (_client_b, view_b) = register_test_client(&mux, "view-b");

        let size = TerminalSize {
            rows: 30,
            cols: 100,
            pixel_width: 1000,
            pixel_height: 600,
            dpi: 96,
        };

        let _identity = mux.with_identity(Some(client_a));
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);

        let tab_a = Arc::new(Tab::new(&size));
        tab_a.assign_pane(&FakePane::new(20, size, domain.id));
        mux.add_tab_and_active_pane(&tab_a).unwrap();
        mux.add_tab_to_window(&tab_a, window_id).unwrap();

        let tab_b = Arc::new(Tab::new(&size));
        tab_b.assign_pane(&FakePane::new(21, size, domain.id));
        mux.add_tab_and_active_pane(&tab_b).unwrap();
        mux.add_tab_to_window(&tab_b, window_id).unwrap();

        let tab_c = Arc::new(Tab::new(&size));
        tab_c.assign_pane(&FakePane::new(22, size, domain.id));
        mux.add_tab_and_active_pane(&tab_c).unwrap();
        mux.add_tab_to_window(&tab_c, window_id).unwrap();

        mux.set_active_tab_for_client_view(view_a.as_ref(), window_id, tab_b.tab_id())
            .unwrap();
        mux.set_active_tab_for_client_view(view_b.as_ref(), window_id, tab_c.tab_id())
            .unwrap();

        mux.remove_tab(tab_b.tab_id());

        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_a.as_ref(), window_id)
                .map(|tab| tab.tab_id()),
            Some(tab_a.tab_id())
        );
        assert_eq!(
            mux.get_active_tab_for_window_for_client(view_b.as_ref(), window_id)
                .map(|tab| tab.tab_id()),
            Some(tab_c.tab_id())
        );
    }

    #[test]
    fn lightweight_focus_bookkeeping_moves_focus_only_for_current_identity() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let (client_a, view_a) = register_test_client(&mux, "split-view-a");
        let (_client_b, view_b) = register_test_client(&mux, "split-view-b");

        let _identity = mux.with_identity(Some(client_a.clone()));
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);

        let tab_a = Arc::new(Tab::new(&size));
        let pane_a = FakePane::new(50, size, domain.id);
        let pane_a_id = pane_a.pane_id();
        tab_a.assign_pane(&pane_a);
        mux.add_tab_and_active_pane(&tab_a).unwrap();
        mux.add_tab_to_window(&tab_a, window_id).unwrap();

        let tab_b = Arc::new(Tab::new(&size));
        let pane_b = FakePane::new(51, size, domain.id);
        let pane_b_id = pane_b.pane_id();
        tab_b.assign_pane(&pane_b);
        mux.add_tab_and_active_pane(&tab_b).unwrap();
        mux.add_tab_to_window(&tab_b, window_id).unwrap();

        mux.set_active_tab_for_client_view(view_a.as_ref(), window_id, tab_a.tab_id())
            .unwrap();
        mux.set_active_pane_for_client_view(view_a.as_ref(), window_id, tab_a.tab_id(), pane_a_id)
            .unwrap();
        mux.set_active_tab_for_client_view(view_b.as_ref(), window_id, tab_a.tab_id())
            .unwrap();
        mux.set_active_pane_for_client_view(view_b.as_ref(), window_id, tab_a.tab_id(), pane_a_id)
            .unwrap();

        mux.set_focused_pane_for_current_identity_lightweight(pane_b_id)
            .unwrap();

        let view_a_state = mux.client_window_view_state_for_view(view_a.as_ref());
        let view_b_state = mux.client_window_view_state_for_view(view_b.as_ref());
        assert_eq!(
            view_a_state
                .get(&window_id)
                .and_then(|window| window.tabs.get(&tab_b.tab_id()))
                .and_then(|tab| tab.active_pane_id),
            Some(pane_b_id)
        );
        assert_eq!(
            mux.resolve_focused_pane(client_a.as_ref())
                .map(|(_, _, _, pane_id)| pane_id),
            Some(pane_b_id)
        );
        assert_eq!(
            view_b_state
                .get(&window_id)
                .and_then(|window| window.tabs.get(&tab_a.tab_id()))
                .and_then(|tab| tab.active_pane_id),
            Some(pane_a_id)
        );
    }

    #[test]
    fn seed_active_focus_for_current_identity_does_not_invalidate_window() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };

        let (client_a, _view_a) = register_test_client(&mux, "seed-focus-view");
        let _identity = mux.with_identity(Some(client_a));
        let window_id = *mux.new_empty_window(Some(DEFAULT_WORKSPACE.to_string()), None);

        let tab = Arc::new(Tab::new(&size));
        let pane = FakePane::new(61, size, domain.id);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let invalidations = Arc::new(Mutex::new(0usize));
        let invalidations_for_sub = Arc::clone(&invalidations);
        mux.subscribe(move |notification| {
            if matches!(notification, MuxNotification::WindowInvalidated(id) if id == window_id) {
                *invalidations_for_sub.lock() += 1;
            }
            true
        });

        mux.seed_active_tab_for_current_identity(window_id, tab.tab_id())
            .unwrap();
        mux.seed_active_pane_for_current_identity(window_id, tab.tab_id(), pane_id)
            .unwrap();

        assert_eq!(*invalidations.lock(), 0);
    }

    #[test]
    fn session_save_notifications_exclude_ordinary_agent_activity() {
        assert!(notification_changes_saved_session(
            &MuxNotification::TabResized {
                tab_id: 1,
                origin: None,
                size: None,
            }
        ));
        assert!(notification_changes_saved_session(
            &MuxNotification::Alert {
                pane_id: 1,
                alert: wakterm_term::Alert::CurrentWorkingDirectoryChanged,
            }
        ));
        assert!(!notification_changes_saved_session(
            &MuxNotification::PaneOutput(1)
        ));
        assert!(!notification_changes_saved_session(
            &MuxNotification::Alert {
                pane_id: 1,
                alert: wakterm_term::Alert::Progress(wakterm_term::Progress::None),
            }
        ));
        assert!(!notification_changes_saved_session(
            &MuxNotification::WindowInvalidated(1)
        ));
        assert!(!notification_changes_saved_session(
            &MuxNotification::TabTitleChanged {
                tab_id: 1,
                title: "generated title".to_string(),
            }
        ));
    }

    #[test]
    fn pane_output_notifications_coalesce_while_pending() {
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let domain = Arc::new(FakeDomain::new());
        let mux = Arc::new(Mux::new(Some(Arc::clone(&domain) as Arc<dyn Domain>)));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        assert!(!mux.should_skip_queued_notification(&MuxNotification::PaneOutput(1)));
        assert!(mux.should_skip_queued_notification(&MuxNotification::PaneOutput(1)));
        assert!(!mux.should_skip_queued_notification(&MuxNotification::PaneOutput(2)));

        mux.clear_pending_notification(&MuxNotification::PaneOutput(1));

        assert!(!mux.should_skip_queued_notification(&MuxNotification::PaneOutput(1)));
        assert!(mux.should_skip_queued_notification(&MuxNotification::PaneOutput(1)));
    }

    /// Helper: spawn parse_buffered_data on a FakePane, return the write end
    /// and the pane_id so the caller can feed data and observe ACTION_BUFFER_SIZES.
    fn spawn_parser_thread(pane_id: PaneId) -> (FileDescriptor, Arc<dyn Pane>) {
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 480,
            dpi: 96,
        };
        let pane = FakePane::new(pane_id, size, 0);
        let weak = Arc::downgrade(&pane);
        let (tx, rx) = filedescriptor::socketpair().expect("socketpair");
        let dead = Arc::new(AtomicBool::new(false));

        let progress = Arc::new(PaneOutputProgress {
            read: AtomicU64::new(0),
            applied: AtomicU64::new(0),
        });
        std::thread::spawn(move || {
            parse_buffered_data(weak, &dead, rx, progress);
        });

        (tx, pane)
    }

    #[test]
    fn synchronized_output_accumulates_unbounded_actions() {
        // Reproduce: send CSI?2026h (enable SynchronizedOutput) then stream
        // output without ever sending CSI?2026l (disable). The action buffer
        // should grow without bound — this is the suspected OOM cause.
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let pane_id: PaneId = 9900;
        let (mut tx, _pane) = spawn_parser_thread(pane_id);

        // Enable SynchronizedOutput
        tx.write_all(b"\x1b[?2026h").unwrap();
        // Give the parser thread a moment to process
        std::thread::sleep(Duration::from_millis(50));

        // Verify the parser thread registered
        let registered = ACTION_BUFFER_SIZES.read().contains_key(&pane_id);
        assert!(
            registered,
            "parser thread did not register pane {} in ACTION_BUFFER_SIZES",
            pane_id
        );

        // Stream output while in synchronized mode — 100 rounds of 10KB each
        for _ in 0..100 {
            let data = vec![b'A'; 10_000];
            tx.write_all(&data).unwrap();
        }
        // Let the parser thread consume everything
        std::thread::sleep(Duration::from_millis(200));

        let buf_bytes = ACTION_BUFFER_SIZES
            .read()
            .get(&pane_id)
            .map(|a| a.load(Ordering::Relaxed))
            .unwrap_or(0);

        // We sent 1MB of data while SynchronizedOutput was held open.
        // The action_size counter tracks raw bytes parsed since last flush,
        // so it should reflect most of the 1MB.
        assert!(
            buf_bytes > 500_000,
            "expected >500KB buffered during SynchronizedOutput hold, got {} bytes",
            buf_bytes
        );

        // Now disable synchronized output and let it flush
        tx.write_all(b"\x1b[?2026l").unwrap();
        std::thread::sleep(Duration::from_millis(200));

        let buf_bytes_after = ACTION_BUFFER_SIZES
            .read()
            .get(&pane_id)
            .map(|a| a.load(Ordering::Relaxed))
            .unwrap_or(0);

        assert!(
            buf_bytes_after < 1_000,
            "expected buffer flushed after SynchronizedOutput reset, got {} bytes",
            buf_bytes_after
        );

        // Clean up
        drop(tx);
    }

    #[test]
    fn synchronized_output_capped_at_4mb() {
        // Verify the safety valve: even with SynchronizedOutput held open,
        // the buffer is force-flushed at 4MB to prevent OOM.
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let pane_id: PaneId = 9902;
        let (mut tx, _pane) = spawn_parser_thread(pane_id);

        // Enable SynchronizedOutput
        tx.write_all(b"\x1b[?2026h").unwrap();
        std::thread::sleep(Duration::from_millis(50));

        // Stream 8MB of data — well over the 4MB cap
        for _ in 0..80 {
            let data = vec![b'C'; 100_000];
            tx.write_all(&data).unwrap();
        }
        std::thread::sleep(Duration::from_millis(500));

        let buf_bytes = ACTION_BUFFER_SIZES
            .read()
            .get(&pane_id)
            .map(|a| a.load(Ordering::Relaxed))
            .unwrap_or(0);

        // The buffer should have been force-flushed and be well under 8MB.
        // It could be up to 4MB + one read chunk, but not the full 8MB.
        assert!(
            buf_bytes < 5 * 1024 * 1024,
            "expected buffer capped under 5MB, got {} bytes",
            buf_bytes
        );

        drop(tx);
    }

    #[test]
    fn normal_output_flushes_actions_promptly() {
        // Control test: without SynchronizedOutput, actions should be flushed
        // after each read cycle, so the buffer never grows large.
        let _test_lock = TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = TestMuxGuard;

        let pane_id = 9901;
        let (mut tx, _pane) = spawn_parser_thread(pane_id);

        // Stream 1MB of output in normal mode
        for _ in 0..100 {
            let data = vec![b'B'; 10_000];
            tx.write_all(&data).unwrap();
            // Small delay so the parser can flush between writes
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(200));

        let buf_bytes = ACTION_BUFFER_SIZES
            .read()
            .get(&pane_id)
            .map(|a| a.load(Ordering::Relaxed))
            .unwrap_or(0);

        // In normal mode, action_size resets to 0 after each flush,
        // so the buffer should be small (whatever's in-flight from the last read)
        assert!(
            buf_bytes < 100_000,
            "expected small action buffer in normal mode, got {} bytes",
            buf_bytes
        );

        drop(tx);
    }
}
