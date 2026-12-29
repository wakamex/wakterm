//! Save and restore mux session state (tab layouts, CWDs, titles).
//!
//! On shutdown (or periodically), saves the current tab layout to a durable
//! JSON file. On startup, checks for the file and restores it.
//!
//! This is similar to tmux-resurrect: it saves the structure but not
//! terminal content. Processes must be relaunched.

use crate::agent::{infer_harness, native_resume_command, AgentHarness, AgentMetadata};
use crate::codex_app_server::{PrepareCodexLaunch, PreparedCodexLaunch};
use crate::pane::PaneId;
use crate::tab::PaneNode;
use crate::Mux;
use anyhow::{anyhow, Context};
use portable_pty::CommandBuilder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Saved state for one tab.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedTab {
    pub title: String,
    pub tree: PaneNode,
    #[serde(default)]
    pub parked: bool,
}

/// Saved state for one window (a window contains multiple tabs).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedWindow {
    pub workspace: String,
    pub tabs: Vec<SavedTab>,
}

/// A provider session that can be resumed after the mux process restarts.
///
/// The pane metadata is kept separately from the layout tree because restored
/// panes get new IDs. The old pane ID is only the key used while walking the
/// saved tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedAgentRestoreIntent {
    pub pane_id: PaneId,
    #[serde(default)]
    pub harness: AgentHarness,
    pub metadata: AgentMetadata,
    pub session_id: String,
    #[serde(default)]
    pub attention_seen_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Whether the agent was working on a turn when the session was saved,
    /// so that the restart interrupted it.
    #[serde(default)]
    pub turn_interrupted: bool,
    /// Whether the agent had not started a session yet, so that a restore
    /// starts it again with its launch command; `session_id` is then empty.
    #[serde(default)]
    pub fresh_launch: bool,
}

impl SavedAgentRestoreIntent {
    fn harness(&self) -> AgentHarness {
        match self.harness {
            AgentHarness::Unknown => infer_harness(&self.metadata.launch_cmd, None),
            ref harness => harness.clone(),
        }
    }
}

struct PreparedAgentRestore {
    command: CommandBuilder,
    intent: SavedAgentRestoreIntent,
}

/// Saved state for the entire mux session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    pub version: u32,
    pub windows: Vec<SavedWindow>,
    #[serde(default)]
    pub agent_restore_intents: Vec<SavedAgentRestoreIntent>,
    /// Durable pane tokens keyed by the saved pane ID.
    #[serde(default)]
    pub pane_tokens: HashMap<PaneId, String>,
}

const SESSION_VERSION: u32 = 5;
/// How long the mux must go without a saved-state change before an event
/// save. A save reads the whole mux, so during a burst of changes, such as a
/// window resize resizing many tabs, it waits for the burst to end; the
/// periodic save still runs during a burst that outlasts its interval.
const AUTO_SAVE_DEBOUNCE: Duration = Duration::from_secs(3);
const AUTO_SAVE_INTERVAL: Duration = Duration::from_secs(60);

static AUTO_SAVE_TX: OnceLock<SyncSender<()>> = OnceLock::new();
static SAVE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static LAST_COMMITTED_SESSION: LazyLock<Mutex<Option<Vec<u8>>>> =
    LazyLock::new(|| Mutex::new(None));
static SHUTDOWN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

pub fn begin_shutdown() {
    SHUTDOWN_IN_PROGRESS.store(true, Ordering::Release);
}

pub fn shutdown_in_progress() -> bool {
    SHUTDOWN_IN_PROGRESS.load(Ordering::Acquire)
}

#[cfg(test)]
fn end_shutdown_for_test() {
    SHUTDOWN_IN_PROGRESS.store(false, Ordering::Release);
}

struct AutoSaveSchedule {
    debounce: Duration,
    interval: Duration,
    dirty_deadline: Option<Instant>,
    periodic_deadline: Instant,
}

impl AutoSaveSchedule {
    fn new(now: Instant, debounce: Duration, interval: Duration) -> Self {
        Self {
            debounce,
            interval,
            dirty_deadline: None,
            periodic_deadline: now + interval,
        }
    }

    fn mark_dirty(&mut self, now: Instant) {
        self.dirty_deadline = Some(now + self.debounce);
    }

    fn next_deadline(&self) -> Instant {
        self.dirty_deadline
            .map(|deadline| deadline.min(self.periodic_deadline))
            .unwrap_or(self.periodic_deadline)
    }

    fn take_save_due(&mut self, now: Instant) -> bool {
        if now >= self.periodic_deadline {
            while self.periodic_deadline <= now {
                self.periodic_deadline += self.interval;
            }
            self.dirty_deadline = None;
            return true;
        }

        if self.dirty_deadline.is_some_and(|deadline| now >= deadline) {
            self.dirty_deadline = None;
            return true;
        }

        false
    }
}

/// Mark recovery-relevant mux state dirty. Calls before auto-save starts are
/// intentionally ignored so startup restoration cannot overwrite its source.
pub fn request_session_save() {
    if let Some(tx) = AUTO_SAVE_TX.get() {
        let _ = tx.try_send(());
    }
}

/// Save the fully restored startup state, then start one coalescing owner for
/// event-driven saves and the periodic reconciliation save.
pub fn start_auto_save() {
    if AUTO_SAVE_TX.get().is_some() {
        return;
    }

    if let Err(err) = save_session() {
        log::warn!("initial session auto-save: {err:#}");
    }

    let (tx, rx) = sync_channel(1);
    if AUTO_SAVE_TX.set(tx).is_err() {
        return;
    }

    thread::Builder::new()
        .name("session-auto-save".to_string())
        .spawn(move || run_auto_save(rx))
        .expect("failed to spawn session auto-save thread");
}

fn run_auto_save(rx: Receiver<()>) {
    let mut schedule =
        AutoSaveSchedule::new(Instant::now(), AUTO_SAVE_DEBOUNCE, AUTO_SAVE_INTERVAL);

    loop {
        let now = Instant::now();
        let timeout = schedule.next_deadline().saturating_duration_since(now);
        match rx.recv_timeout(timeout) {
            Ok(()) => schedule.mark_dirty(Instant::now()),
            Err(RecvTimeoutError::Timeout) => {
                if schedule.take_save_due(Instant::now()) {
                    if let Err(err) = save_session() {
                        log::debug!("auto-save session: {err:#}");
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn session_path() -> PathBuf {
    config::DATA_DIR.join("session.json")
}

fn previous_session_path() -> PathBuf {
    config::DATA_DIR.join("session.json.prev")
}

/// A file whose presence asks the next mux server to resume the turns its
/// restart interrupted, whatever `resume_interrupted_agent_turns` says.
fn resume_request_path() -> PathBuf {
    config::DATA_DIR.join("resume-interrupted-turns")
}

/// Whether the agent turns this server's restart interrupted should be
/// resumed: when the config says so, or once when the restart asked for it.
pub fn take_resume_request(configured: bool) -> bool {
    let requested = std::fs::remove_file(resume_request_path()).is_ok();
    configured || requested
}

/// An agent restored by this server, whose harness's turns end with the
/// mux.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredAgent {
    pub agent_id: String,
    pub name: String,
    /// Whether the restart interrupted a turn it was working on.
    pub turn_interrupted: bool,
}

/// The agents restored, until taken.
static RESTORED_AGENTS: Mutex<Vec<RestoredAgent>> = Mutex::new(Vec::new());

/// Takes the agents restored.
pub fn take_restored_agents() -> Vec<RestoredAgent> {
    std::mem::take(&mut *RESTORED_AGENTS.lock().unwrap())
}

fn legacy_session_path() -> PathBuf {
    config::RUNTIME_DIR.join("session.json")
}

fn build_saved_session(mux: &Mux) -> SavedSession {
    let mut windows = Vec::new();
    let mut agent_restore_intents = Vec::new();
    let mut pane_tokens = HashMap::new();
    let mut unrestorable_agents = BTreeSet::new();
    let mut window_ids = mux.iter_windows();
    window_ids.sort();

    // Collect workspace names and tab Arcs while holding the windows read
    // lock, then release it before locking tab.inner. This avoids a
    // lock-ordering deadlock: if a main-thread future holds tab.inner and
    // tries windows.write(), it would block on our windows.read(), while
    // we block on its tab.inner. (#7661 pattern)
    let window_data: Vec<(String, Vec<_>)> = window_ids
        .iter()
        .filter_map(|&window_id| {
            let window = mux.get_window(window_id)?;
            let workspace = window.get_workspace().to_string();
            let tabs: Vec<_> = window
                .iter()
                .map(|tab| (Arc::clone(tab), window.is_tab_parked(tab.tab_id())))
                .collect();
            Some((workspace, tabs))
        })
        .collect();

    for (workspace, tabs) in window_data {
        let mut saved_tabs = Vec::new();
        for (tab, parked) in tabs {
            let title = mux.raw_tab_title(tab.tab_id());
            let mut tree = tab.codec_pane_tree_with_active_pane_id(None);
            mux.annotate_pane_tree_with_agent_metadata(&mut tree);
            collect_agent_restore_intents(
                mux,
                &tree,
                &mut agent_restore_intents,
                &mut unrestorable_agents,
            );
            collect_pane_tokens(mux, &tree, &mut pane_tokens);
            // Fix any degenerate splits (< 3 cols/rows on one side)
            // before saving, so the restore produces a usable layout
            heal_tree(&mut tree);
            saved_tabs.push(SavedTab {
                title,
                tree,
                parked,
            });
        }
        if !saved_tabs.is_empty() {
            windows.push(SavedWindow {
                workspace,
                tabs: saved_tabs,
            });
        }
    }

    drop_duplicate_sessions(
        &mut agent_restore_intents,
        &mut unrestorable_agents,
        |pane_id| !mux.pending_agent_restores.read().contains_key(&pane_id),
    );
    log_unrestorable_agents(unrestorable_agents);

    SavedSession {
        version: SESSION_VERSION,
        windows,
        agent_restore_intents,
        pane_tokens,
    }
}

/// A name for a saved tab in the log: its title, or else its first pane's
/// agent or working directory, since most tabs take their title from what
/// runs in them.
fn saved_tab_name(saved_tab: &SavedTab) -> String {
    if !saved_tab.title.is_empty() {
        return saved_tab.title.clone();
    }
    let Some(entry) = first_leaf_entry(&saved_tab.tree) else {
        return "an empty tab".to_string();
    };
    entry
        .agent_metadata
        .as_ref()
        .map(|metadata| metadata.name.clone())
        .or_else(|| {
            entry.working_dir.as_ref().and_then(|dir| {
                dir.url
                    .path()
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .map(str::to_string)
            })
        })
        .unwrap_or_else(|| format!("pane {}", entry.pane_id))
}

fn collect_pane_ids(node: &PaneNode, pane_ids: &mut Vec<PaneId>) {
    match node {
        PaneNode::Empty => {}
        PaneNode::Leaf(entry) => pane_ids.push(entry.pane_id),
        PaneNode::Split { left, right, .. } => {
            collect_pane_ids(left, pane_ids);
            collect_pane_ids(right, pane_ids);
        }
    }
}

fn collect_pane_tokens(mux: &Mux, node: &PaneNode, tokens: &mut HashMap<PaneId, String>) {
    match node {
        PaneNode::Empty => {}
        PaneNode::Leaf(entry) => {
            if let Some(token) = mux.pane_token(entry.pane_id) {
                tokens.insert(entry.pane_id, token);
            }
        }
        PaneNode::Split { left, right, .. } => {
            collect_pane_tokens(mux, left, tokens);
            collect_pane_tokens(mux, right, tokens);
        }
    }
}

/// Collects the panes' restore intents, and the panes whose agent would be
/// resumed but has no intent to resume it with.
/// Keeps one agent per provider session. Where several restore intents name
/// one session, the one `confirmed` says the agent's own process was seen
/// to hold is kept; when not exactly one was, none is, so that no restore
/// starts one session as two agents. Dropped agents are listed as
/// unrestorable.
fn drop_duplicate_sessions(
    intents: &mut Vec<SavedAgentRestoreIntent>,
    unrestorable: &mut BTreeSet<String>,
    confirmed: impl Fn(PaneId) -> bool,
) {
    let key = |intent: &SavedAgentRestoreIntent| {
        (
            intent.harness().name().to_string(),
            intent.session_id.clone(),
        )
    };
    let mut by_session: HashMap<(String, String), Vec<PaneId>> = HashMap::new();
    for intent in intents.iter().filter(|intent| !intent.fresh_launch) {
        by_session
            .entry(key(intent))
            .or_default()
            .push(intent.pane_id);
    }
    let mut dropped = BTreeSet::new();
    for ((harness, session_id), panes) in by_session {
        if panes.len() < 2 {
            continue;
        }
        let holders = panes
            .iter()
            .copied()
            .filter(|pane| confirmed(*pane))
            .collect::<Vec<_>>();
        for pane in panes {
            if holders.len() != 1 || holders[0] != pane {
                log::warn!(
                    "not restoring the agent in pane {pane} from its {harness} session \
                     {session_id}: another agent names the same session"
                );
                dropped.insert(pane);
            }
        }
    }
    intents.retain(|intent| {
        let keep = !dropped.contains(&intent.pane_id);
        if !keep {
            unrestorable.insert(format!(
                "{} (pane {}, {:?}, a session another agent names)",
                intent.metadata.name,
                intent.pane_id,
                intent.harness()
            ));
        }
        keep
    });
}

fn collect_agent_restore_intents(
    mux: &Mux,
    node: &PaneNode,
    intents: &mut Vec<SavedAgentRestoreIntent>,
    unrestorable: &mut BTreeSet<String>,
) {
    match node {
        PaneNode::Empty => {}
        PaneNode::Leaf(entry) => {
            if let Some((harness, metadata, session_id)) =
                mux.agent_restore_intent_for_pane(entry.pane_id)
            {
                let turn_interrupted = !harness.turns_survive_mux_restart()
                    && turn_interrupted(mux, entry.pane_id, &metadata.agent_id);
                intents.push(SavedAgentRestoreIntent {
                    pane_id: entry.pane_id,
                    harness,
                    metadata,
                    session_id,
                    attention_seen_at: mux.agent_attention_seen_at(entry.pane_id),
                    turn_interrupted,
                    fresh_launch: false,
                });
            } else if let Some((metadata, harness)) = resumable_agent(entry) {
                if started_no_session(mux, entry.pane_id, metadata) {
                    intents.push(SavedAgentRestoreIntent {
                        pane_id: entry.pane_id,
                        harness,
                        metadata: metadata.clone(),
                        session_id: String::new(),
                        attention_seen_at: None,
                        turn_interrupted: false,
                        fresh_launch: true,
                    });
                } else {
                    unrestorable.insert(format!(
                        "{} (pane {}, {:?})",
                        metadata.name, entry.pane_id, harness
                    ));
                }
            }
        }
        PaneNode::Split { left, right, .. } => {
            collect_agent_restore_intents(mux, left, intents, unrestorable);
            collect_agent_restore_intents(mux, right, intents, unrestorable);
        }
    }
}

/// Whether the agent in the pane has not started a session: Wakterm saw no
/// turn and no transcript for it, as with a harness that starts its session
/// only with its first input, or after `/clear`, when its latest completed
/// turn is from the session before. Starting it again loses nothing. A launch
/// supervisor, such as a sandbox, needs its own recipe to start again. So
/// does Pi: its process does not show its options, which it reports only for
/// a session that can be resumed, and without them, such as `--tools`, it
/// could come back with more access than the user gave it.
fn started_no_session(mux: &Mux, pane_id: PaneId, metadata: &AgentMetadata) -> bool {
    if crate::agent::infer_harness(&metadata.launch_cmd, None) == AgentHarness::Pi {
        return false;
    }
    if metadata
        .launch_supervisor
        .as_ref()
        .is_some_and(|supervisor| !crate::agent::is_wakterm_cli(supervisor))
    {
        return false;
    }
    mux.agent_runtime_by_pane
        .read()
        .get(&pane_id)
        .is_some_and(|runtime| {
            // An agent whose session Wakterm cannot follow, as a Claude with
            // no record of it, may have a conversation; starting it again
            // with its launch command would replace that silently.
            runtime.observer_error.is_none()
                && runtime.observed_turn.is_none()
                && runtime
                    .session_path
                    .as_deref()
                    .map_or(true, |path| !std::path::Path::new(path).exists())
        })
}

/// Whether the agent in the pane is working on a turn. Its harness is
/// stopped with the server, which can end what the last save saw as a
/// running turn, so a save during shutdown keeps the turns that were
/// running at the save before it.
fn turn_interrupted(mux: &Mux, pane_id: PaneId, agent_id: &str) -> bool {
    static WORKING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let working = mux
        .agent_runtime_by_pane
        .read()
        .get(&pane_id)
        .is_some_and(|runtime| runtime.turn_state == crate::agent::AgentTurnState::WaitingOnAgent);
    let mut seen = WORKING.lock().unwrap();
    if shutdown_in_progress() {
        return working || seen.contains(agent_id);
    }
    if working {
        seen.insert(agent_id.to_string());
    } else {
        seen.remove(agent_id);
    }
    working
}

/// Logs the agents that a restore could not resume whenever that set
/// changes. Sessions are saved every few seconds, so logging each save
/// would bury the moment an agent stops being restorable.
fn log_unrestorable_agents(unrestorable: BTreeSet<String>) {
    static LAST: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut last = LAST.lock().unwrap();
    if *last == unrestorable {
        return;
    }
    if unrestorable.is_empty() {
        log::info!("every saved agent now has a session to resume");
    } else {
        log::warn!(
            "saved agents without a session to resume, which a restore would leave as shells: {}",
            unrestorable.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    *last = unrestorable;
}

/// Fix degenerate split sizes in a PaneNode tree before saving.
/// If a split has one side < 3 cols or rows, rebalance to 50/50.
/// This prevents broken layouts from being persisted and restored.
fn heal_tree(node: &mut PaneNode) {
    if let PaneNode::Split {
        left,
        right,
        node: split_data,
    } = node
    {
        let min_dim = 3;
        match split_data.direction {
            crate::tab::SplitDirection::Horizontal => {
                if split_data.first.cols < min_dim || split_data.second.cols < min_dim {
                    let total = split_data.first.cols + 1 + split_data.second.cols;
                    let half = total.saturating_sub(1) / 2;
                    split_data.first.cols = half;
                    split_data.second.cols = total.saturating_sub(1 + half);
                    log::debug!(
                        "Healed H-split: {}+1+{} = {}",
                        half,
                        total.saturating_sub(1 + half),
                        total
                    );
                }
            }
            crate::tab::SplitDirection::Vertical => {
                if split_data.first.rows < min_dim || split_data.second.rows < min_dim {
                    let total = split_data.first.rows + 1 + split_data.second.rows;
                    let half = total.saturating_sub(1) / 2;
                    split_data.first.rows = half;
                    split_data.second.rows = total.saturating_sub(1 + half);
                    log::debug!(
                        "Healed V-split: {}+1+{} = {}",
                        half,
                        total.saturating_sub(1 + half),
                        total
                    );
                }
            }
        }
        heal_tree(left);
        heal_tree(right);
    }
}

/// Save the current mux session to disk.
pub fn save_session() -> anyhow::Result<PathBuf> {
    let _save_guard = SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mux = Mux::try_get().context("no mux instance")?;
    let started = std::time::Instant::now();
    let session = build_saved_session(&mux);
    let built = started.elapsed();

    let path = session_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating session directory {}", parent.display()))?;
    }
    let json = serde_json::to_vec_pretty(&session).context("serializing session")?;
    let serialized = started.elapsed();
    let mut last_committed = LAST_COMMITTED_SESSION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let committed =
        commit_serialized_session(&path, &previous_session_path(), &json, &mut last_committed)?;
    let total = started.elapsed();
    if total >= std::time::Duration::from_millis(200) {
        log::warn!(
            "saving the session took {} ms: {} ms reading the mux, {} ms serializing, {} ms \
             writing",
            total.as_millis(),
            built.as_millis(),
            (serialized - built).as_millis(),
            (total - serialized).as_millis()
        );
    }
    if !committed {
        log::debug!("Session unchanged: {}", path.display());
        return Ok(path);
    }

    let total_tabs: usize = session.windows.iter().map(|w| w.tabs.len()).sum();
    log::info!(
        "Saved session: {} windows, {} tabs to {}",
        session.windows.len(),
        total_tabs,
        path.display(),
    );

    Ok(path)
}

fn commit_serialized_session(
    path: &std::path::Path,
    previous_path: &std::path::Path,
    bytes: &[u8],
    last_committed: &mut Option<Vec<u8>>,
) -> anyhow::Result<bool> {
    if last_committed.is_none() {
        *last_committed = read_valid_session_bytes(path)?;
    }
    if last_committed.as_deref() == Some(bytes) {
        return Ok(false);
    }
    if let Some(previous) = last_committed.as_deref() {
        write_atomic_file(previous_path, previous)?;
    }
    write_atomic_file(path, bytes)?;
    sync_parent_directory(path)?;
    *last_committed = Some(bytes.to_vec());
    Ok(true)
}

fn read_valid_session_bytes(path: &std::path::Path) -> anyhow::Result<Option<Vec<u8>>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let session: SavedSession = match serde_json::from_slice(&bytes) {
        Ok(session) => session,
        Err(_) => return Ok(None),
    };
    Ok((session.version == SESSION_VERSION).then_some(bytes))
}

fn write_atomic_file(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("creating temporary file in {}", parent.display()))?;
    temp.write_all(bytes)
        .with_context(|| format!("writing temporary session for {}", path.display()))?;
    temp.as_file_mut()
        .sync_all()
        .with_context(|| format!("syncing temporary session for {}", path.display()))?;
    temp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(unix)]
fn sync_parent_directory(path: &std::path::Path) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("syncing session directory {}", parent.display()))
}

#[cfg(not(unix))]
fn sync_parent_directory(_path: &std::path::Path) -> anyhow::Result<()> {
    Ok(())
}

/// Load a saved session from disk (if it exists).
pub fn load_session() -> anyhow::Result<Option<SavedSession>> {
    let Some((path, session)) = load_first_valid_session([
        session_path(),
        previous_session_path(),
        legacy_session_path(),
    ])?
    else {
        return Ok(None);
    };

    let total_tabs: usize = session.windows.iter().map(|w| w.tabs.len()).sum();
    log::info!(
        "Loaded session: {} windows, {} tabs from {}",
        session.windows.len(),
        total_tabs,
        path.display(),
    );

    Ok(Some(session))
}

fn load_first_valid_session(
    paths: impl IntoIterator<Item = PathBuf>,
) -> anyhow::Result<Option<(PathBuf, SavedSession)>> {
    let mut failures = Vec::new();
    for path in paths {
        if !path.exists() {
            continue;
        }
        match std::fs::read(&path)
            .with_context(|| format!("reading session from {}", path.display()))
            .and_then(|json| {
                serde_json::from_slice::<SavedSession>(&json)
                    .with_context(|| format!("parsing session from {}", path.display()))
            }) {
            Ok(session) if session.version == SESSION_VERSION => {
                return Ok(Some((path, session)));
            }
            Ok(session) => failures.push(anyhow!(
                "session file {} has version {}, expected {}",
                path.display(),
                session.version,
                SESSION_VERSION
            )),
            Err(err) => failures.push(err),
        }
    }
    if let Some(err) = failures.pop() {
        return Err(err.context("no valid saved session fallback"));
    }
    Ok(None)
}

/// Remove the saved session file (after successful restore or on clean exit).
pub fn clear_session() -> anyhow::Result<()> {
    for path in [
        session_path(),
        previous_session_path(),
        legacy_session_path(),
    ] {
        if path.exists() {
            std::fs::remove_file(&path)
                .with_context(|| format!("removing session file {}", path.display()))?;
        }
    }
    *LAST_COMMITTED_SESSION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    Ok(())
}

/// Restore a saved session by spawning new panes with the saved CWDs
/// and recreating the split tree structure.
///
/// Returns the number of tabs restored.
pub async fn restore_session(domain: &Arc<dyn crate::domain::Domain>) -> anyhow::Result<usize> {
    let session = match load_session()? {
        Some(s) => s,
        None => return Ok(0),
    };

    let mux = Mux::get();
    let config = config::configuration();
    let default_size = config.initial_size(0, None);
    // A saved file can name one session for two agents, as one written
    // before saves kept one agent per session; neither is started from it,
    // and each pane shows that its agent was not restored.
    let mut saved_intents = session.agent_restore_intents.clone();
    drop_duplicate_sessions(&mut saved_intents, &mut BTreeSet::new(), |_| false);
    let restore_intents: HashMap<PaneId, SavedAgentRestoreIntent> = saved_intents
        .into_iter()
        .map(|intent| (intent.pane_id, intent))
        .collect();
    let mut total_tabs = 0;

    // Each Claude agent was running in its folder, so Claude must not stop
    // at its folder trust prompt when it resumes there. Recorded for all of
    // them before any starts, since each running Claude takes the same lock.
    // It runs on another thread, since the main thread serves clients that
    // connect meanwhile.
    let mut restored_panes = Vec::new();
    for saved_window in &session.windows {
        for saved_tab in &saved_window.tabs {
            collect_pane_ids(&saved_tab.tree, &mut restored_panes);
        }
    }
    let claude_folders = restored_panes
        .iter()
        .filter_map(|pane_id| restore_intents.get(pane_id))
        .filter(|intent| intent.harness() == AgentHarness::Claude)
        // Its own folder and the folders its launch adds, which Claude would
        // otherwise ask about as it resumes.
        .flat_map(|intent| {
            let cwd = &intent.metadata.declared_cwd;
            std::iter::once(cwd.clone()).chain(crate::agent::claude_added_dirs(
                &intent.metadata.launch_cmd,
                cwd,
            ))
        })
        .collect::<Vec<_>>();
    let restore_started = Instant::now();
    crate::spawn_cost::take();
    crate::startup_output::begin();
    // Agents start a few at a time: those whose turn was interrupted, then
    // those in tabs that were showing, then those in parked tabs.
    let mut ranks = HashMap::new();
    for saved_window in &session.windows {
        for saved_tab in &saved_window.tabs {
            let mut panes = Vec::new();
            collect_pane_ids(&saved_tab.tree, &mut panes);
            for pane_id in panes {
                if let Some(intent) = restore_intents.get(&pane_id) {
                    let class = if intent.turn_interrupted {
                        0
                    } else if !saved_tab.parked {
                        1
                    } else {
                        2
                    };
                    let order = ranks.len();
                    ranks.insert(pane_id, (class, order));
                }
            }
        }
    }
    crate::agent_start_gate::begin(ranks);
    let trust = promise::spawn::spawn_into_new_thread(move || {
        crate::agent::trust_claude_folders(claude_folders.iter().map(String::as_str))
    })
    .await;
    let trust_took = restore_started.elapsed();
    // How long each tab took, to name the slowest when the restore is done.
    let mut tab_times = Vec::new();
    match trust {
        Ok(trusted) if !trusted.is_empty() => {
            log::info!("recorded Claude folder trust for {}", trusted.join(", "))
        }
        Ok(_) => {}
        Err(err) => log::warn!("could not record Claude folder trust: {err:#}"),
    }

    for saved_window in &session.windows {
        let workspace = Some(saved_window.workspace.clone());
        let position = None;
        let window_id = mux.new_empty_window(workspace, position);
        let mut restored_tab_ids = Vec::new();
        let mut restored_parked_tab_ids = Vec::new();

        for saved_tab in &saved_window.tabs {
            let tab_started = Instant::now();
            let restored = restore_tab(
                domain,
                &saved_tab,
                default_size,
                *window_id,
                &restore_intents,
                &session.pane_tokens,
            )
            .await;
            tab_times.push((tab_started.elapsed(), saved_tab_name(saved_tab)));
            match restored {
                Ok(tab_id) => {
                    total_tabs += 1;
                    restored_tab_ids.push(tab_id);
                    if saved_tab.parked {
                        restored_parked_tab_ids.push(tab_id);
                    }
                }
                Err(err) => {
                    log::error!("Failed to restore tab '{}': {:#}", saved_tab.title, err);
                }
            }
        }
        if !restored_parked_tab_ids.is_empty() {
            let result = mux
                .get_window_mut(*window_id)
                .context("restored window disappeared")?
                .apply_parked_tabs(&restored_tab_ids, &restored_parked_tab_ids);
            if let Err(err) = result {
                log::warn!(
                    "Could not restore parked tabs for window {}: {:#}",
                    *window_id,
                    err
                );
            }
        }
    }

    let agents = restored_panes
        .iter()
        .filter(|pane_id| restore_intents.contains_key(pane_id))
        .count();
    crate::startup_output::expect(restored_panes.len());
    crate::agent_start_gate::seal();
    let (spawns, spawn_time, spawn_faults) = crate::spawn_cost::take();
    tab_times.sort_by(|a, b| b.0.cmp(&a.0));
    let slowest = tab_times
        .iter()
        .take(3)
        .map(|(took, title)| format!("{title} {} ms", took.as_millis()))
        .collect::<Vec<_>>()
        .join(", ");
    log::info!(
        "startup: restored {total_tabs} tabs with {} panes, {agents} of them agents, in {:.1} s: \
         {} ms recording Claude folder trust, {:.1} s starting tabs, of which {:.1} s spawning \
         {spawns} processes ({:.0} ms and {} minor page faults each); slowest {slowest}",
        restored_panes.len(),
        restore_started.elapsed().as_secs_f64(),
        trust_took.as_millis(),
        tab_times
            .iter()
            .map(|(took, _)| *took)
            .sum::<Duration>()
            .as_secs_f64(),
        spawn_time.as_secs_f64(),
        spawn_time.as_secs_f64() * 1000.0 / spawns.max(1) as f64,
        spawn_faults / spawns.max(1),
    );

    // Clear the session file after successful restore
    if total_tabs > 0 {
        if let Err(err) = clear_session() {
            log::warn!("Failed to clear session file after restore: {:#}", err);
        }
    }

    Ok(total_tabs)
}

/// Restore a single tab by recursively walking the PaneNode tree.
///
/// Strategy: spawn the first leaf as the initial pane (creates the tab),
/// then recursively split panes to match the tree structure. At each
/// Split node, the left subtree already exists as the current pane,
/// and the right subtree is created by splitting it.
async fn restore_tab(
    domain: &Arc<dyn crate::domain::Domain>,
    saved_tab: &SavedTab,
    default_size: wakterm_term::TerminalSize,
    window_id: crate::WindowId,
    restore_intents: &HashMap<PaneId, SavedAgentRestoreIntent>,
    pane_tokens: &HashMap<PaneId, String>,
) -> anyhow::Result<crate::tab::TabId> {
    let first_entry = first_leaf_entry(&saved_tab.tree);
    let first_cwd = first_entry.and_then(|entry| restore_cwd_for_entry(entry, restore_intents));
    let (first_command, first_intent) = match first_entry {
        Some(entry) => restore_command_for_entry(entry, restore_intents, pane_tokens)?,
        None => (None, None),
    };

    // Use a generous size for spawning so split percentages produce
    // usable pane sizes. The client will resize all tabs to its actual
    // window size on connect. We can't know the client's window size
    // at restore time (the server starts before any client connects).
    let restore_size = {
        let saved = saved_tab.tree.root_size().unwrap_or(default_size);
        // Use the larger of saved size and a minimum (200x60) to ensure
        // splits have room to work
        wakterm_term::TerminalSize {
            rows: saved.rows.max(60),
            cols: saved.cols.max(200),
            pixel_width: saved.pixel_width.max(200 * 10),
            pixel_height: saved.pixel_height.max(60 * 20),
            dpi: saved.dpi,
        }
    };

    let tab = domain
        .spawn(restore_size, first_command, first_cwd, window_id)
        .await
        .context("spawning first pane for tab")?;

    if let Some(intent) = first_intent.as_ref() {
        let pane_id = tab
            .iter_panes_ignoring_zoom()
            .first()
            .map(|positioned| positioned.pane.pane_id())
            .context("restored tab has no first pane")?;
        restore_agent_intent(pane_id, intent)
            .context("registering agent restore intent for first pane")?;
    }

    tab.set_title(&Mux::sanitize_tab_title_text(&saved_tab.title));

    // The first leaf is pane index 0. Now recursively split to create
    // the rest of the tree. leaf_index tracks which pane index in the
    // tab's pane list corresponds to the "current" left-side pane.
    let mut leaf_index = 0;
    restore_node(
        domain,
        &tab,
        &saved_tab.tree,
        &mut leaf_index,
        restore_intents,
        pane_tokens,
    )
    .await?;

    // Force a resize to reconcile the tree — the splits were created
    // at intermediate sizes and may have accumulated inconsistencies
    // (e.g., column heights not matching across an H-split).
    tab.resize(restore_size);
    // Each split activated its new pane; start the restored tab on its first.
    tab.set_active_idx(0);

    Ok(tab.tab_id())
}

/// Recursively restore a PaneNode subtree, whose panes start at pane index
/// `leaf_index`, which is so far a single pane standing for the whole
/// subtree.
///
/// For Leaf nodes: nothing to do (already exists as pane at `leaf_index`).
/// For Split nodes: split that pane in two, one for each side, then recurse
///   into both. Splitting before recursing splits the whole subtree's area,
///   where splitting after the left side is restored would split only its
///   last pane.
fn restore_node<'a>(
    domain: &'a Arc<dyn crate::domain::Domain>,
    tab: &'a crate::tab::Tab,
    node: &'a PaneNode,
    leaf_index: &'a mut usize,
    restore_intents: &'a HashMap<PaneId, SavedAgentRestoreIntent>,
    pane_tokens: &'a HashMap<PaneId, String>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + 'a>> {
    Box::pin(async move {
        match node {
            PaneNode::Empty => {}
            PaneNode::Leaf(_entry) => {
                // This leaf already exists — advance the index
                *leaf_index += 1;
            }
            PaneNode::Split {
                left,
                right,
                node: split_data,
            } => {
                let split_pane_index = *leaf_index;

                // Spawn a new pane for the right side
                let right_entry = first_leaf_entry(right);
                let cwd =
                    right_entry.and_then(|entry| restore_cwd_for_entry(entry, restore_intents));
                let (right_command, right_intent) = match right_entry {
                    Some(entry) => restore_command_for_entry(entry, restore_intents, pane_tokens)?,
                    None => (None, None),
                };
                let pane = domain
                    .spawn_pane(split_data.second, right_command, cwd)
                    .await
                    .context("spawning pane for split")?;

                Mux::get().add_pane(&pane)?;

                if let Some(intent) = right_intent.as_ref() {
                    restore_agent_intent(pane.pane_id(), intent)
                        .context("registering agent restore intent for split pane")?;
                }

                // Use percentage-based splits so the proportions adapt
                // to the actual tab size at restore time (which may differ
                // from the saved size if the window is a different size).
                let pct = match split_data.direction {
                    crate::tab::SplitDirection::Horizontal => {
                        let total = split_data.first.cols + 1 + split_data.second.cols;
                        if total > 0 {
                            ((split_data.second.cols as u64 * 100) / total as u64) as u8
                        } else {
                            50
                        }
                    }
                    crate::tab::SplitDirection::Vertical => {
                        let total = split_data.first.rows + 1 + split_data.second.rows;
                        if total > 0 {
                            ((split_data.second.rows as u64 * 100) / total as u64) as u8
                        } else {
                            50
                        }
                    }
                };

                let request = crate::tab::SplitRequest {
                    direction: split_data.direction,
                    target_is_second: true,
                    top_level: false,
                    // Clamp to 10-90% to prevent degenerate splits where
                    // one side gets 1-2 cols/rows
                    size: crate::tab::SplitSize::Percent(pct.max(10).min(90)),
                };

                if let Err(err) = tab.split_and_insert(split_pane_index, request, pane) {
                    log::warn!(
                        "Failed to split pane {} ({:?}): {:#}",
                        split_pane_index,
                        split_data.direction,
                        err
                    );
                }

                restore_node(domain, tab, left, leaf_index, restore_intents, pane_tokens).await?;
                restore_node(domain, tab, right, leaf_index, restore_intents, pane_tokens).await?;
            }
        }
        Ok(())
    })
}

fn restore_cwd_for_entry(
    entry: &crate::tab::PaneEntry,
    restore_intents: &HashMap<PaneId, SavedAgentRestoreIntent>,
) -> Option<String> {
    if let Some(intent) = restore_intents.get(&entry.pane_id) {
        let cwd = intent.metadata.declared_cwd.trim();
        if !cwd.is_empty() {
            if cwd.starts_with("file://") {
                if let Ok(url) = url::Url::parse(cwd) {
                    return Some(
                        url.to_file_path()
                            .unwrap_or_else(|_| PathBuf::from(url.path()))
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
            return Some(cwd.to_string());
        }
    }

    entry
        .working_dir
        .as_ref()
        .map(|url| url.url.path().to_string())
}

fn first_leaf_entry(node: &PaneNode) -> Option<&crate::tab::PaneEntry> {
    match node {
        PaneNode::Empty => None,
        PaneNode::Leaf(entry) => Some(entry),
        PaneNode::Split { left, right, .. } => {
            first_leaf_entry(left).or_else(|| first_leaf_entry(right))
        }
    }
}

fn restore_agent_intent(pane_id: PaneId, intent: &SavedAgentRestoreIntent) -> anyhow::Result<()> {
    let mux = Mux::get();
    crate::agent_start_gate::bind(intent.pane_id, pane_id);
    // Such a harness's turns outlive the mux, whatever an earlier build saved.
    if !intent.harness().turns_survive_mux_restart() {
        RESTORED_AGENTS.lock().unwrap().push(RestoredAgent {
            agent_id: intent.metadata.agent_id.clone(),
            name: intent.metadata.name.clone(),
            turn_interrupted: intent.turn_interrupted,
        });
    }
    let harness = intent.harness();
    let result = if intent.fresh_launch {
        // The same agent, bound to the new process once it starts.
        mux.restore_agent_metadata(
            pane_id,
            AgentMetadata {
                adopted_pid: None,
                adopted_start_time: None,
                ..intent.metadata.clone()
            },
        )
    } else if harness == AgentHarness::Codex && intent.metadata.codex_app_server.is_some() {
        mux.restore_agent_metadata(pane_id, intent.metadata.clone())
    } else {
        mux.register_agent_restore_intent(
            pane_id,
            harness,
            intent.metadata.clone(),
            intent.session_id.clone(),
        )
    };
    if result.is_ok() {
        if let Some(seen_at) = intent.attention_seen_at {
            mux.restore_agent_attention_seen_at(pane_id, seen_at);
        }
    }
    result
}

/// The spawn command for a restored pane: its agent restore command, if
/// any, carrying the pane's saved token for `Mux::assign_pane_token`.
fn restore_command_for_entry(
    entry: &crate::tab::PaneEntry,
    restore_intents: &HashMap<PaneId, SavedAgentRestoreIntent>,
    pane_tokens: &HashMap<PaneId, String>,
) -> anyhow::Result<(Option<CommandBuilder>, Option<SavedAgentRestoreIntent>)> {
    let (mut command, intent) = match prepare_restore_for_entry(entry, restore_intents)? {
        Some(prepared) => {
            if prepared.intent.fresh_launch {
                log::info!(
                    "starting agent {} in pane {} again with its launch command, since it had \
                     not started a session",
                    prepared.intent.metadata.name,
                    entry.pane_id
                );
            } else {
                log::info!(
                    "restoring agent {} in pane {} from its {:?} session {}",
                    prepared.intent.metadata.name,
                    entry.pane_id,
                    prepared.intent.harness(),
                    prepared.intent.session_id
                );
            }
            (Some(prepared.command), Some(prepared.intent))
        }
        None => (unrestorable_agent_notice(entry)?, None),
    };
    if let Some(token) = pane_tokens.get(&entry.pane_id) {
        command
            .get_or_insert_with(CommandBuilder::new_default_prog)
            .env(crate::RESTORED_PANE_TOKEN_ENV, token);
    }
    Ok((command, intent))
}

/// The agent recorded on a saved pane, and its harness, when the harness is
/// one Wakterm resumes on restore.
fn resumable_agent(entry: &crate::tab::PaneEntry) -> Option<(&AgentMetadata, AgentHarness)> {
    let metadata = entry.agent_metadata.as_ref()?;
    let harness = crate::agent::infer_harness(&metadata.launch_cmd, None);
    harness.restorable().then_some((metadata, harness))
}

/// For a pane saved with a harness agent but no restore intent, which names
/// the session to resume, a command that says so in the pane before its
/// shell starts: the agent is not restored, and a plain shell alone would
/// hide that.
fn unrestorable_agent_notice(
    entry: &crate::tab::PaneEntry,
) -> anyhow::Result<Option<CommandBuilder>> {
    let Some((metadata, harness)) = resumable_agent(entry) else {
        return Ok(None);
    };
    log::warn!(
        "not restoring agent {} in pane {}: its {:?} session was saved without a session to resume",
        metadata.name,
        entry.pane_id,
        harness
    );
    let message = format!(
        "Wakterm could not restore agent {} ({}) in {}: the saved session did not record which {:?} session to resume. Resume it by hand in this shell.",
        metadata.name, metadata.launch_cmd, metadata.declared_cwd, harness
    );
    restored_harness_then_shell(CommandBuilder::from_argv(vec![
        "printf".into(),
        "%s\\n".into(),
        message.into(),
    ]))
    .map(Some)
}

fn prepare_restore_for_entry(
    entry: &crate::tab::PaneEntry,
    restore_intents: &HashMap<PaneId, SavedAgentRestoreIntent>,
) -> anyhow::Result<Option<PreparedAgentRestore>> {
    let Some(intent) = restore_intents.get(&entry.pane_id) else {
        return Ok(None);
    };
    let mut prepared = prepare_agent_restore(intent, |request| {
        Mux::get().prepare_codex_app_server_launch(request)
    })?;
    prepared.command = restored_harness_then_shell(crate::agent_start_gate::gate(
        entry.pane_id,
        &intent.metadata.name,
        prepared.command,
    ))?;
    Ok(Some(prepared))
}

#[cfg(unix)]
fn restored_harness_then_shell(command: CommandBuilder) -> anyhow::Result<CommandBuilder> {
    let shell = command
        .get_env("SHELL")
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| std::ffi::OsStr::new("/bin/sh"))
        .to_owned();
    // These paths belong to the native Wsh system package. Per-user legacy
    // launchers retain the generic shell invocation below.
    if shell == "/usr/bin/wsh" || shell == "/bin/wsh" {
        let mut argv = vec![shell, "--run".into(), "--login".into(), "--".into()];
        argv.extend(command.get_argv().iter().cloned());
        return Ok(CommandBuilder::from_argv(argv));
    }
    let invocation = command
        .get_argv()
        .iter()
        .map(|arg| {
            arg.to_str()
                .context("restored harness argument is not valid UTF-8")
                .map(shell_words::quote)
        })
        .collect::<anyhow::Result<Vec<_>>>()?
        .join(" ");
    Ok(CommandBuilder::from_argv(vec![
        shell.clone(),
        "-l".into(),
        "-i".into(),
        "-c".into(),
        // Injected shell integration defines __wakterm_reexec to keep the
        // login shell that follows the agent integrated.
        format!("{invocation}; eval \"${{__wakterm_reexec:-exec \\\"\\$0\\\" -l}}\"").into(),
        shell,
    ]))
}

#[cfg(windows)]
fn restored_harness_then_shell(command: CommandBuilder) -> anyhow::Result<CommandBuilder> {
    Ok(command)
}

fn prepare_agent_restore(
    intent: &SavedAgentRestoreIntent,
    prepare_managed: impl FnOnce(PrepareCodexLaunch) -> anyhow::Result<PreparedCodexLaunch>,
) -> anyhow::Result<PreparedAgentRestore> {
    // A saved launch command that does not run the agent's harness, such
    // as an empty one read from a process mid-exec, would fail the whole
    // tab; the harness's own program resumes the session instead.
    let harness = intent.harness();
    let repaired;
    let intent = if crate::agent::infer_harness(&intent.metadata.launch_cmd, None) != harness {
        match crate::agent::default_launch_cmd_for_harness(&harness) {
            Some(default) => {
                log::warn!(
                    "{} was saved with launch command {:?}, which does not run {harness:?}; \
                     restoring it with {default:?}",
                    intent.metadata.name,
                    intent.metadata.launch_cmd
                );
                let mut fixed = intent.clone();
                fixed.metadata.launch_cmd = default.to_string();
                repaired = fixed;
                &repaired
            }
            None => intent,
        }
    } else {
        intent
    };
    if intent.fresh_launch {
        let argv = shell_words::split(&intent.metadata.launch_cmd)
            .context("parsing agent launch command")?;
        anyhow::ensure!(!argv.is_empty(), "agent launch command must not be empty");
        return Ok(PreparedAgentRestore {
            command: CommandBuilder::from_argv(argv.into_iter().map(Into::into).collect()),
            intent: intent.clone(),
        });
    }
    // Records saved before Wakterm's own CLI stopped counting as a
    // supervisor still name it; it adds nothing to restore.
    if let Some(supervisor) = intent
        .metadata
        .launch_supervisor
        .as_ref()
        .filter(|supervisor| !crate::agent::is_wakterm_cli(supervisor))
    {
        #[cfg(unix)]
        return Ok(PreparedAgentRestore {
            command: CommandBuilder::from_argv(vec![
                "/bin/sh".into(), "-c".into(),
                "printf '%s\\n' \"$1\"; while :; do sleep 3600; done".into(),
                "wakterm-restore-error".into(),
                format!("Wakterm could not restore this agent: its launch supervisor ({supervisor}) needs an explicit restore recipe.\nRelaunch it with the same isolation and resume session {}.\nThe saved session has been retained.", intent.session_id).into(),
            ]),
            intent: intent.clone(),
        });
        #[cfg(not(unix))]
        anyhow::bail!("automatic restore cannot reconstruct launch supervisor {supervisor}");
    }
    let harness = intent.harness();
    if harness
        .spec()
        .is_some_and(|spec| spec.restore == crate::agent::HarnessRestore::NativeResume)
    {
        // Messages the stopped Claude had queued, and a question it had
        // open, are read from its transcript up to here, before the resumed
        // process writes to it.
        if harness == crate::agent::AgentHarness::Claude {
            crate::agent::note_claude_transcript_at_restore(
                &intent.metadata.agent_id,
                &intent.metadata.declared_cwd,
                &intent.session_id,
                intent.metadata.adopted_start_time,
            );
        }
        // As is a question an agy process had open.
        if harness == crate::agent::AgentHarness::Agy {
            crate::harness::agy::note_transcript_at_restore(
                &intent.metadata.agent_id,
                &intent.session_id,
            );
        }
        let mut command =
            native_resume_command(&harness, &intent.metadata.launch_cmd, &intent.session_id)
                .with_context(|| {
                    format!(
                        "building {:?} native restore for session {}",
                        harness, intent.session_id
                    )
                })?;
        if harness == crate::agent::AgentHarness::Claude {
            crate::agent::keep_claude_effort(
                &mut command,
                &intent.metadata.declared_cwd,
                &intent.session_id,
            );
        }
        return Ok(PreparedAgentRestore {
            command,
            intent: intent.clone(),
        });
    }
    anyhow::ensure!(
        harness == AgentHarness::Codex,
        "automatic restore is not implemented for {:?}",
        harness
    );
    let persisted_managed = intent.metadata.codex_app_server.as_ref();
    // The shared app-server serves the default Codex home only.
    #[cfg(unix)]
    if persisted_managed.is_none() {
        if let Some(home) = crate::agent::other_codex_home_of_thread(
            &intent.metadata.declared_cwd,
            &intent.session_id,
        ) {
            let mut command =
                native_resume_command(&harness, &intent.metadata.launch_cmd, &intent.session_id)?;
            let mut variable = std::ffi::OsString::from("CODEX_HOME=");
            variable.push(home);
            // Set for Codex alone, so that the shell that follows it in the
            // pane is as it was.
            command
                .get_argv_mut()
                .splice(0..0, ["env".into(), variable]);
            return Ok(PreparedAgentRestore {
                command,
                intent: intent.clone(),
            });
        }
    }
    let resume_thread_id = persisted_managed
        .map(|session| session.thread_id.as_str())
        .unwrap_or(intent.session_id.as_str());
    let tui_args = persisted_managed
        .map(|session| session.tui_args.clone())
        .map(Ok)
        .unwrap_or_else(|| {
            let mut argv = shell_words::split(&intent.metadata.launch_cmd)
                .context("parsing adopted Codex launch command")?;
            anyhow::ensure!(!argv.is_empty(), "Codex launch command must not be empty");
            // Without the thread it resumed and the proxy of the server that
            // launched it; the restore names the thread itself.
            crate::agent::remove_native_resume_selector(&AgentHarness::Codex, &mut argv);
            argv.remove(0);
            Ok::<_, anyhow::Error>(argv)
        })?;
    let request = PrepareCodexLaunch {
        name: intent.metadata.name.clone(),
        cwd: intent.metadata.declared_cwd.clone(),
        resume_thread_id: Some(resume_thread_id.to_string()),
        tui_args,
    };

    match prepare_managed(request) {
        Ok(prepared) => {
            anyhow::ensure!(
                prepared.session.thread_id == resume_thread_id,
                "Codex restored thread {}, expected {}",
                prepared.session.thread_id,
                resume_thread_id
            );
            if let Some(previous) = persisted_managed {
                anyhow::ensure!(
                    prepared.session.session_id == previous.session_id,
                    "Codex restored session {}, expected {}",
                    prepared.session.session_id,
                    previous.session_id
                );
            }
            let mut restored = intent.clone();
            restored.metadata.launch_cmd = prepared.session.executable.clone();
            restored.metadata.adopted_pid = None;
            restored.metadata.adopted_start_time = None;
            restored.session_id = prepared.session.session_id.clone();
            restored.metadata.codex_app_server = Some(prepared.session);
            Ok(PreparedAgentRestore {
                command: CommandBuilder::from_argv(
                    prepared.argv.into_iter().map(Into::into).collect(),
                ),
                intent: restored,
            })
        }
        Err(managed_error) => {
            log::warn!(
                "Could not restore Codex thread {} through the shared app-server; using exact native resume: {:#}",
                resume_thread_id,
                managed_error
            );
            let mut restored = intent.clone();
            restored.metadata.codex_app_server = None;
            restored.session_id = resume_thread_id.to_string();
            let mut command = native_resume_command(
                &AgentHarness::Codex,
                &restored.metadata.launch_cmd,
                resume_thread_id,
            )
            .with_context(|| {
                format!(
                    "building Codex native fallback for restored thread {}",
                    resume_thread_id
                )
            })?;
            if let Some(session) = persisted_managed {
                command
                    .get_argv_mut()
                    .extend(session.tui_args.iter().cloned().map(Into::into));
            }
            Ok(PreparedAgentRestore {
                command,
                intent: restored,
            })
        }
    }
}

#[cfg(test)]
mod test {
    #[test]
    fn two_agents_saved_with_one_session_are_not_both_restored() {
        let intent = |pane_id, name: &str, session_id: &str| SavedAgentRestoreIntent {
            pane_id,
            harness: AgentHarness::Claude,
            metadata: AgentMetadata {
                agent_id: name.to_string(),
                name: name.to_string(),
                launch_cmd: "claude".to_string(),
                declared_cwd: "/tmp".to_string(),
                adopted_pid: None,
                adopted_start_time: None,
                created_at: chrono::Utc::now(),
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                launch_supervisor: None,
                codex_app_server: None,
            },
            session_id: session_id.to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };
        let saved = || {
            vec![
                intent(1, "owner", "e93ed7a7-25e2-4013-9c1e-9b4151aa5ed4"),
                intent(2, "copy", "e93ed7a7-25e2-4013-9c1e-9b4151aa5ed4"),
                intent(3, "other", "c1f18a94-2cb9-4cf5-a34f-3911c493164e"),
            ]
        };
        let panes = |intents: &[SavedAgentRestoreIntent]| {
            intents
                .iter()
                .map(|intent| intent.pane_id)
                .collect::<Vec<_>>()
        };

        // When saving, the agent whose own process holds the session keeps it.
        let mut intents = saved();
        let mut unrestorable = BTreeSet::new();
        drop_duplicate_sessions(&mut intents, &mut unrestorable, |pane| pane == 1);
        assert_eq!(panes(&intents), [1, 3]);
        assert_eq!(unrestorable.len(), 1);

        // From a saved file, which cannot say whose the session is, neither.
        let mut intents = saved();
        let mut unrestorable = BTreeSet::new();
        drop_duplicate_sessions(&mut intents, &mut unrestorable, |_| false);
        assert_eq!(panes(&intents), [3]);
        assert_eq!(unrestorable.len(), 2);
    }

    use super::*;
    use crate::agent::{AgentMetadata, CodexAppServerSession};
    use crate::client::{ClientId, ClientViewId};
    use crate::domain::{Domain, DomainState};
    use crate::pane::{alloc_pane_id, CachePolicy, LogicalLine, Pane};
    use crate::renderable::RenderableDimensions;
    use crate::tab::{SplitDirection, SplitRequest, SplitSize, Tab};
    use crate::Mux;
    use async_trait::async_trait;
    use chrono::{TimeZone, Utc};
    use rangeset::RangeSet;
    use std::io::Write;
    use std::ops::Range;
    use std::sync::{Arc, Mutex};
    use termwiz::surface::{CursorShape, CursorVisibility, Line, SequenceNo};
    use url::Url;
    use wakterm_term::color::ColorPalette;
    use wakterm_term::{KeyCode, KeyModifiers, MouseEvent, StableRowIndex, TerminalSize};

    fn expected_restored_spawn(argv: Vec<String>) -> Vec<Vec<String>> {
        #[cfg(unix)]
        {
            // The restored command's environment supplies SHELL, filled from
            // the password database when the process has none.
            let shell = CommandBuilder::new("harness")
                .get_env("SHELL")
                .and_then(|shell| shell.to_str())
                .filter(|shell| !shell.is_empty())
                .unwrap_or("/bin/sh")
                .to_string();
            if shell == "/usr/bin/wsh" || shell == "/bin/wsh" {
                let mut command = vec![
                    shell,
                    "--run".to_string(),
                    "--login".to_string(),
                    "--".to_string(),
                ];
                command.extend(argv);
                return vec![command];
            }
            let invocation = argv
                .iter()
                .map(|arg| shell_words::quote(arg))
                .collect::<Vec<_>>()
                .join(" ");
            vec![vec![
                shell.clone(),
                "-l".to_string(),
                "-i".to_string(),
                "-c".to_string(),
                format!("{invocation}; eval \"${{__wakterm_reexec:-exec \\\"\\$0\\\" -l}}\""),
                shell,
            ]]
        }
        #[cfg(windows)]
        {
            vec![argv]
        }
    }

    #[test]
    fn automatic_session_uses_durable_data_directory() {
        assert_eq!(session_path(), config::DATA_DIR.join("session.json"));
        assert_eq!(
            previous_session_path(),
            config::DATA_DIR.join("session.json.prev")
        );
        assert_eq!(
            legacy_session_path(),
            config::RUNTIME_DIR.join("session.json")
        );
    }

    #[cfg(unix)]
    #[test]
    fn restored_harness_runs_as_a_shell_child() {
        let mut command =
            CommandBuilder::from_argv(vec!["codex".into(), "argument with spaces".into()]);
        command.env("SHELL", "/usr/bin/zsh");
        let wrapped = restored_harness_then_shell(command).unwrap();
        let argv = wrapped
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(&argv[..4], &["/usr/bin/zsh", "-l", "-i", "-c"]);
        assert_eq!(
            argv[4],
            "codex 'argument with spaces'; eval \"${__wakterm_reexec:-exec \\\"\\$0\\\" -l}\""
        );
        // Without injected integration the wrapper still becomes a plain
        // login shell.
        let output = std::process::Command::new("sh")
            .args([
                "-c",
                &argv[4].replace("codex 'argument with spaces'", "true"),
                "echo",
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "-l\n");
        assert_eq!(argv[5], "/usr/bin/zsh");
    }

    #[cfg(unix)]
    #[test]
    fn restored_harness_uses_native_wsh_job_control_with_exact_argument_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let original = vec![
            "codex".into(),
            "argument with spaces".into(),
            "$(false); quote'".into(),
            std::ffi::OsString::from_vec(vec![0xff, b'x']),
        ];
        for shell in ["/usr/bin/wsh", "/bin/wsh"] {
            let mut command = CommandBuilder::from_argv(original.clone());
            command.env("SHELL", shell);
            let wrapped = restored_harness_then_shell(command).unwrap();
            let argv = wrapped.get_argv();
            assert_eq!(argv[0], shell);
            assert_eq!(argv[1], "--run");
            assert_eq!(argv[2], "--login");
            assert_eq!(argv[3], "--");
            assert_eq!(&argv[4..], original.as_slice());
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires WAKTERM_TEST_WSH pointing to a native Wsh build and python3"]
    fn restored_harness_real_wsh_preserves_argv_and_job_control() {
        use std::os::unix::ffi::OsStringExt;
        let wsh = std::env::var_os("WAKTERM_TEST_WSH")
            .expect("set WAKTERM_TEST_WSH to the native Wsh executable");
        let probe =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("test-data/wsh_restore_pty.py");
        for mode in ["exit", "interrupt"] {
            let mut command = CommandBuilder::from_argv(vec![
                "/usr/bin/python3".into(),
                probe.as_os_str().to_owned(),
                "--application".into(),
                mode.into(),
                "".into(),
                "argument with spaces".into(),
                "$(false); quote'\"".into(),
                "line\nbreak".into(),
                "--literal-option".into(),
                std::ffi::OsString::from_vec(vec![0xff, b'x']),
            ]);
            command.env("SHELL", "/usr/bin/wsh");
            let wrapped = restored_harness_then_shell(command).unwrap();
            // Substitute only the executable location, preserving every
            // argument generated by the production restore caller.
            let output = std::process::Command::new("python3")
                .arg(&probe)
                .arg(&wsh)
                .args(&wrapped.get_argv()[1..])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "mode={mode}\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            println!("{}", String::from_utf8_lossy(&output.stdout));
        }
    }

    #[cfg(unix)]
    #[test]
    fn restored_harness_keeps_legacy_wsh_on_the_generic_shell_path() {
        let mut command = CommandBuilder::from_argv(vec!["codex".into()]);
        command.env("SHELL", "/home/test/.local/bin/wsh");
        let wrapped = restored_harness_then_shell(command).unwrap();
        assert_eq!(wrapped.get_argv()[1], "-l");
        assert_eq!(wrapped.get_argv()[2], "-i");
        assert_eq!(wrapped.get_argv()[3], "-c");
    }

    #[test]
    fn auto_save_debounce_tracks_the_latest_dirty_event() {
        let start = Instant::now();
        let mut schedule =
            AutoSaveSchedule::new(start, Duration::from_millis(500), Duration::from_secs(60));

        schedule.mark_dirty(start);
        schedule.mark_dirty(start + Duration::from_millis(100));

        assert!(!schedule.take_save_due(start + Duration::from_millis(500)));
        assert!(schedule.take_save_due(start + Duration::from_millis(600)));
        assert!(!schedule.take_save_due(start + Duration::from_millis(601)));
    }

    #[test]
    fn periodic_auto_save_reconciles_and_clears_pending_dirty_state() {
        let start = Instant::now();
        let mut schedule =
            AutoSaveSchedule::new(start, Duration::from_secs(5), Duration::from_secs(60));

        schedule.mark_dirty(start + Duration::from_secs(59));

        assert!(schedule.take_save_due(start + Duration::from_secs(60)));
        assert!(!schedule.take_save_due(start + Duration::from_secs(64)));
        assert!(schedule.take_save_due(start + Duration::from_secs(120)));
    }

    #[test]
    fn atomic_session_commit_skips_unchanged_bytes_and_keeps_previous_generation() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("session.json");
        let previous = dir.path().join("session.json.prev");
        let first = serde_json::to_vec(&SavedSession {
            version: SESSION_VERSION,
            windows: Vec::new(),
            agent_restore_intents: Vec::new(),
            pane_tokens: HashMap::new(),
        })
        .unwrap();
        let second = serde_json::to_vec(&SavedSession {
            version: SESSION_VERSION,
            windows: vec![SavedWindow {
                workspace: "default".to_string(),
                tabs: Vec::new(),
            }],
            agent_restore_intents: Vec::new(),
            pane_tokens: HashMap::new(),
        })
        .unwrap();
        let mut committed = None;

        assert!(commit_serialized_session(&current, &previous, &first, &mut committed).unwrap());
        assert!(!previous.exists());
        assert!(!commit_serialized_session(&current, &previous, &first, &mut committed).unwrap());
        assert!(commit_serialized_session(&current, &previous, &second, &mut committed).unwrap());
        assert_eq!(std::fs::read(&current).unwrap(), second);
        assert_eq!(std::fs::read(&previous).unwrap(), first);
    }

    #[test]
    fn session_load_falls_back_to_previous_valid_generation() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("session.json");
        let previous = dir.path().join("session.json.prev");
        std::fs::write(&current, b"incomplete").unwrap();
        let expected = SavedSession {
            version: SESSION_VERSION,
            windows: Vec::new(),
            agent_restore_intents: Vec::new(),
            pane_tokens: HashMap::new(),
        };
        std::fs::write(&previous, serde_json::to_vec(&expected).unwrap()).unwrap();

        let (loaded_path, loaded) = load_first_valid_session([current, previous.clone()])
            .unwrap()
            .unwrap();
        assert_eq!(loaded_path, previous);
        assert_eq!(loaded.version, SESSION_VERSION);
    }

    #[test]
    #[ignore]
    fn session_commit_performance_workload() {
        let dir = match std::env::var_os("WAKTERM_SESSION_BENCH_DIR") {
            Some(path) => tempfile::tempdir_in(path).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let current = dir.path().join("session.json");
        let previous = dir.path().join("session.json.prev");
        let mut bytes = vec![b'x'; 63 * 1024];
        let mut committed = Some(bytes.clone());

        let unchanged_iterations = 10_000;
        let unchanged_started = Instant::now();
        for _ in 0..unchanged_iterations {
            assert!(
                !commit_serialized_session(&current, &previous, &bytes, &mut committed,).unwrap()
            );
        }
        let unchanged_elapsed = unchanged_started.elapsed();

        let changed_iterations = 100;
        let changed_started = Instant::now();
        for iteration in 0..changed_iterations {
            bytes[0] = iteration as u8;
            assert!(
                commit_serialized_session(&current, &previous, &bytes, &mut committed,).unwrap()
            );
        }
        let changed_elapsed = changed_started.elapsed();

        eprintln!(
            "session_commit_workload bytes={} unchanged_iterations={} unchanged_ns={} changed_iterations={} changed_ns={}",
            bytes.len(),
            unchanged_iterations,
            unchanged_elapsed.as_nanos(),
            changed_iterations,
            changed_elapsed.as_nanos(),
        );
    }

    struct TestPane {
        id: crate::pane::PaneId,
        size: Mutex<TerminalSize>,
        dead: bool,
    }

    impl TestPane {
        fn new(id: crate::pane::PaneId, size: TerminalSize) -> Arc<dyn Pane> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                dead: false,
            })
        }

        fn new_dead(id: crate::pane::PaneId, size: TerminalSize) -> Arc<dyn Pane> {
            Arc::new(Self {
                id,
                size: Mutex::new(size),
                dead: true,
            })
        }
    }

    struct TestDomain {
        commands: Arc<Mutex<Vec<Vec<String>>>>,
        command_dirs: Arc<Mutex<Vec<Option<String>>>>,
        /// The pane token environment each spawned process would see, as
        /// (pane ID, WAKTERM_PANE_TOKEN, restore marker still present).
        spawned_tokens: Arc<Mutex<Vec<(PaneId, Option<String>, bool)>>>,
    }

    impl TestDomain {
        fn new() -> Self {
            Self {
                commands: Arc::new(Mutex::new(Vec::new())),
                command_dirs: Arc::new(Mutex::new(Vec::new())),
                spawned_tokens: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait(?Send)]
    impl Domain for TestDomain {
        async fn spawn_pane(
            &self,
            size: TerminalSize,
            command: Option<CommandBuilder>,
            command_dir: Option<String>,
        ) -> anyhow::Result<Arc<dyn Pane>> {
            self.command_dirs.lock().unwrap().push(command_dir);
            if let Some(command) = command.as_ref() {
                self.commands.lock().unwrap().push(
                    command
                        .get_argv()
                        .iter()
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect(),
                );
            }
            // Mirror LocalDomain::build_command.
            let pane_id = alloc_pane_id();
            let mut spawned = command.unwrap_or_else(CommandBuilder::new_default_prog);
            Mux::get().assign_pane_token(pane_id, &mut spawned);
            self.spawned_tokens.lock().unwrap().push((
                pane_id,
                spawned
                    .get_env(crate::PANE_TOKEN_ENV)
                    .map(|token| token.to_string_lossy().into_owned()),
                spawned.get_env(crate::RESTORED_PANE_TOKEN_ENV).is_some(),
            ));
            Ok(TestPane::new(pane_id, size))
        }

        fn detachable(&self) -> bool {
            false
        }

        fn domain_id(&self) -> crate::domain::DomainId {
            0
        }

        fn domain_name(&self) -> &str {
            "test"
        }

        async fn attach(&self, _window_id: Option<crate::window::WindowId>) -> anyhow::Result<()> {
            Ok(())
        }

        fn detach(&self) -> anyhow::Result<()> {
            Ok(())
        }

        fn state(&self) -> DomainState {
            DomainState::Attached
        }
    }

    impl Pane for TestPane {
        fn pane_id(&self) -> crate::pane::PaneId {
            self.id
        }

        fn get_cursor_position(&self) -> crate::renderable::StableCursorPosition {
            crate::renderable::StableCursorPosition {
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
            _with_lines: &mut dyn crate::pane::WithPaneLines,
        ) {
            unimplemented!()
        }

        fn for_each_logical_line_in_stable_range_mut(
            &self,
            _lines: Range<StableRowIndex>,
            _for_line: &mut dyn crate::pane::ForEachPaneLogicalLine,
        ) {
            unimplemented!()
        }

        fn get_lines(&self, _lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
            (0, vec![])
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
            String::new()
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
            Ok(())
        }

        fn key_up(&self, _key: KeyCode, _mods: KeyModifiers) -> anyhow::Result<()> {
            Ok(())
        }

        fn mouse_event(&self, _event: MouseEvent) -> anyhow::Result<()> {
            Ok(())
        }

        fn is_dead(&self) -> bool {
            self.dead
        }

        fn palette(&self) -> ColorPalette {
            ColorPalette::default()
        }

        fn domain_id(&self) -> crate::domain::DomainId {
            0
        }

        fn is_mouse_grabbed(&self) -> bool {
            false
        }

        fn is_alt_screen_active(&self) -> bool {
            false
        }

        fn get_current_working_dir(&self, _policy: CachePolicy) -> Option<Url> {
            None
        }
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

    struct ShutdownStateGuard;

    impl Drop for ShutdownStateGuard {
        fn drop(&mut self) {
            end_shutdown_for_test();
        }
    }

    #[test]
    fn shutdown_keeps_dead_panes_in_recoverable_layout_until_explicit_close() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _mux_guard = crate::TestMuxGuard;
        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new_dead(alloc_pane_id(), tab_size);
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        begin_shutdown();
        let _shutdown_guard = ShutdownStateGuard;
        mux.prune_dead_windows();

        assert!(mux.get_tab(tab.tab_id()).is_some());
        assert_eq!(mux.get_window(window_id).unwrap().len(), 1);

        mux.remove_tab(tab.tab_id());
        assert!(mux.get_tab(tab.tab_id()).is_none());
    }

    #[test]
    fn restorable_pane_exit_keeps_layout_until_explicit_close() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _mux_guard = crate::TestMuxGuard;
        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);

        let restorable_tab = Arc::new(Tab::new(&tab_size));
        let restorable_pane = TestPane::new_dead(alloc_pane_id(), tab_size);
        let restorable_pane_id = restorable_pane.pane_id();
        restorable_tab.assign_pane(&restorable_pane);
        mux.add_tab_and_active_pane(&restorable_tab).unwrap();
        mux.add_tab_to_window(&restorable_tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("restorable");
        metadata.codex_app_server = Some(CodexAppServerSession {
            thread_id: "exact-thread".to_string(),
            session_id: "exact-session".to_string(),
            executable: "codex".to_string(),
            version: "codex-cli current".to_string(),
            tui_args: Vec::new(),
        });
        mux.set_agent_metadata(restorable_pane_id, metadata)
            .unwrap();

        let disposable_tab = Arc::new(Tab::new(&tab_size));
        let disposable_pane = TestPane::new_dead(alloc_pane_id(), tab_size);
        disposable_tab.assign_pane(&disposable_pane);
        mux.add_tab_and_active_pane(&disposable_tab).unwrap();
        mux.add_tab_to_window(&disposable_tab, window_id).unwrap();

        mux.record_agent_pane_exit(restorable_pane_id);
        mux.prune_dead_windows();

        assert!(mux.get_tab(restorable_tab.tab_id()).is_some());
        assert!(mux.get_tab(disposable_tab.tab_id()).is_none());
        let runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&restorable_pane_id)
            .cloned()
            .unwrap();
        assert!(!runtime.alive);
        assert_eq!(runtime.status, crate::agent::AgentStatus::Exited);

        mux.remove_tab(restorable_tab.tab_id());
        assert!(mux.get_tab(restorable_tab.tab_id()).is_none());
    }

    fn sample_agent_metadata(name: &str) -> AgentMetadata {
        AgentMetadata {
            agent_id: format!("agent-{name}"),
            name: name.to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: format!("/tmp/{name}"),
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
    fn an_agent_launched_by_the_wakterm_cli_is_restored_by_its_own_resume() {
        // A managed Codex run by `wakterm agent launch codex` as a pane's
        // root process was saved with Wakterm's CLI as its supervisor.
        let thread_id = "01a16633-8975-7241-9222-e5eb11a3fe8f";
        let mut metadata = sample_agent_metadata("con-sol");
        metadata.launch_cmd = "/usr/local/sbin/codex".to_string();
        metadata.launch_supervisor = Some("/home/mihai/.local/bin/wakterm".to_string());
        let intent = SavedAgentRestoreIntent {
            pane_id: 73,
            harness: AgentHarness::Codex,
            metadata,
            session_id: thread_id.to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };
        let mut requested = None;
        let restored = prepare_agent_restore(&intent, |request| {
            requested = request.resume_thread_id.clone();
            Ok(PreparedCodexLaunch {
                argv: vec!["codex".into(), "resume".into(), thread_id.into()],
                session: CodexAppServerSession {
                    thread_id: thread_id.to_string(),
                    session_id: thread_id.to_string(),
                    executable: "codex".to_string(),
                    version: "codex-cli latest".to_string(),
                    tui_args: vec![],
                },
            })
        })
        .unwrap();
        assert_eq!(requested.as_deref(), Some(thread_id));
        assert_eq!(restored.command.get_argv()[0], "codex");
        assert!(crate::agent::is_wakterm_cli(
            "/home/mihai/.local/bin/wakterm"
        ));
        assert!(!crate::agent::is_wakterm_cli("/usr/bin/bwrap"));
    }

    #[test]
    #[cfg(unix)]
    fn supervised_restore_retains_identity_and_displays_a_failure_without_launching_the_inner_tui()
    {
        let mut metadata = sample_agent_metadata("sandboxed");
        metadata.launch_cmd = "claude --restricted".to_string();
        metadata.launch_supervisor = Some("/usr/bin/supervisor".to_string());
        let intent = SavedAgentRestoreIntent {
            pane_id: 1,
            harness: AgentHarness::Claude,
            metadata,
            session_id: "00000000-0000-4000-8000-000000000091".to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };
        let saved: SavedAgentRestoreIntent =
            serde_json::from_slice(&serde_json::to_vec(&intent).unwrap()).unwrap();
        let restored =
            prepare_agent_restore(&saved, |_| panic!("must not start a managed backend")).unwrap();
        assert_eq!(restored.intent.metadata, intent.metadata);
        assert_eq!(restored.intent.session_id, intent.session_id);
        let argv = restored.command.get_argv();
        assert_eq!(argv[0], "/bin/sh");
        assert_eq!(
            argv[2],
            "printf '%s\\n' \"$1\"; while :; do sleep 3600; done"
        );
        assert!(argv[4].to_string_lossy().contains(&intent.session_id));
        assert!(argv[4].to_string_lossy().contains("launch supervisor"));
    }

    #[test]
    fn a_saved_launch_command_that_is_not_the_harness_restores_with_its_program() {
        // Read from a Claude process while it exec'd, its command was saved
        // as one empty argument.
        let mut metadata = sample_agent_metadata("blanked");
        metadata.launch_cmd = "''".to_string();
        let intent = SavedAgentRestoreIntent {
            pane_id: 1,
            harness: AgentHarness::Claude,
            metadata,
            session_id: "00000000-0000-4000-8000-000000000092".to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };
        let restored =
            prepare_agent_restore(&intent, |_| panic!("must not start a managed backend")).unwrap();
        let argv = restored
            .command
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(argv, ["claude", "--resume", &intent.session_id]);
        assert_eq!(restored.intent.metadata.launch_cmd, "claude");
    }

    #[test]
    fn saved_session_omits_per_client_active_state() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = crate::TestMuxGuard;

        let client_id = Arc::new(ClientId::new());
        let view_id = Arc::new(ClientViewId("save-test".to_string()));
        mux.register_client(client_id.clone(), view_id.clone());
        let _identity = mux.with_identity(Some(client_id));

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);

        let tab = Arc::new(Tab::new(&tab_size));
        let left = TestPane::new(alloc_pane_id(), tab_size);
        let left_pane_id = left.pane_id();
        tab.assign_pane(&left);
        let right = TestPane::new(alloc_pane_id(), tab_size);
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
        mux.set_active_tab_for_client_view(view_id.as_ref(), window_id, tab.tab_id())
            .unwrap();
        mux.set_active_pane_for_client_view(
            view_id.as_ref(),
            window_id,
            tab.tab_id(),
            right_pane_id,
        )
        .unwrap();

        let session = build_saved_session(&mux);
        let json = serde_json::to_string(&session).unwrap();

        assert_eq!(session.version, SESSION_VERSION);
        assert_eq!(session.windows.len(), 1);
        assert!(!json.contains("active_tab_index"));
        assert!(!json.contains("\"is_active_pane\":true"));

        let saved_tree = &session.windows[0].tabs[0].tree;
        let mut leaves = vec![];
        fn collect_leaves<'a>(node: &'a PaneNode, leaves: &mut Vec<&'a crate::tab::PaneEntry>) {
            match node {
                PaneNode::Empty => {}
                PaneNode::Leaf(entry) => leaves.push(entry),
                PaneNode::Split { left, right, .. } => {
                    collect_leaves(left, leaves);
                    collect_leaves(right, leaves);
                }
            }
        }
        collect_leaves(saved_tree, &mut leaves);
        assert_eq!(leaves.len(), 2);
        assert!(leaves.iter().all(|entry| !entry.is_active_pane));
        assert_eq!(
            mux.get_active_pane_id_for_tab_for_client(view_id.as_ref(), window_id, tab.tab_id()),
            Some(right_pane_id)
        );
        assert_ne!(Some(left_pane_id), Some(right_pane_id));
    }

    #[test]
    fn saved_session_includes_agent_metadata_on_leaf_nodes() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = crate::TestMuxGuard;

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);

        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();
        mux.set_agent_metadata(pane_id, sample_agent_metadata("reviewer"))
            .unwrap();

        let session = build_saved_session(&mux);
        let saved_tree = &session.windows[0].tabs[0].tree;

        match saved_tree {
            PaneNode::Leaf(entry) => {
                assert_eq!(
                    entry
                        .agent_metadata
                        .as_ref()
                        .map(|metadata| metadata.name.as_str()),
                    Some("reviewer")
                );
            }
            other => panic!("expected single leaf, got {:?}", other),
        }
    }

    #[test]
    fn saved_session_includes_busy_codex_restore_intent() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = crate::TestMuxGuard;

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let metadata = sample_agent_metadata("resume");
        mux.set_agent_metadata(pane_id, metadata.clone()).unwrap();
        let session_dir = tempfile::tempdir().unwrap();
        let session_path = session_dir.path().join("rollout.jsonl");
        std::fs::write(
            &session_path,
            "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"saved-session\"}}\n",
        )
        .unwrap();
        let mut runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("agent runtime");
        runtime.turn_state = crate::agent::AgentTurnState::WaitingOnAgent;
        runtime.session_path = Some(session_path.to_string_lossy().into_owned());
        mux.agent_runtime_by_pane.write().insert(pane_id, runtime);
        let attention_seen_at = chrono::Utc::now();
        mux.restore_agent_attention_seen_at(pane_id, attention_seen_at);

        let session = build_saved_session(&mux);
        assert_eq!(session.agent_restore_intents.len(), 1);
        assert_eq!(session.agent_restore_intents[0].pane_id, pane_id);
        assert_eq!(session.agent_restore_intents[0].metadata.name, "resume");
        assert_eq!(session.agent_restore_intents[0].session_id, "saved-session");
        // The agent was working, so a restart interrupts its turn.
        assert!(session.agent_restore_intents[0].turn_interrupted);
        assert_eq!(
            session.agent_restore_intents[0].attention_seen_at,
            Some(attention_seen_at)
        );

        // Stopping the server can end the turn before its last save, which
        // still counts the turn as interrupted; outside shutdown, a turn
        // that ended is not.
        let set_turn_state = |state| {
            let mut runtimes = mux.agent_runtime_by_pane.write();
            runtimes.get_mut(&pane_id).unwrap().turn_state = state;
        };
        set_turn_state(crate::agent::AgentTurnState::WaitingOnUser);
        {
            begin_shutdown();
            let _shutdown_guard = ShutdownStateGuard;
            assert!(build_saved_session(&mux).agent_restore_intents[0].turn_interrupted);
        }
        assert!(!build_saved_session(&mux).agent_restore_intents[0].turn_interrupted);
    }

    #[test]
    fn a_busy_endchat_turn_is_not_interrupted_by_a_restart() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = crate::TestMuxGuard;

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let profile = tempfile::tempdir().unwrap();
        let metadata = AgentMetadata {
            launch_cmd: format!("endchat chat {}", profile.path().display()),
            ..sample_agent_metadata("chat")
        };
        mux.set_agent_metadata(pane_id, metadata).unwrap();
        let mut runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("agent runtime");
        runtime.harness = AgentHarness::Endchat;
        runtime.turn_state = crate::agent::AgentTurnState::WaitingOnAgent;
        runtime.session_path = Some(profile.path().to_string_lossy().into_owned());
        mux.agent_runtime_by_pane.write().insert(pane_id, runtime);

        // endchat's own server runs the turn, so it outlives the mux.
        let session = build_saved_session(&mux);
        assert_eq!(session.agent_restore_intents.len(), 1);
        assert_eq!(
            session.agent_restore_intents[0].harness,
            AgentHarness::Endchat
        );
        assert!(!session.agent_restore_intents[0].turn_interrupted);
    }

    #[test]
    fn saved_session_includes_confirmed_claude_restore_intent() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = crate::TestMuxGuard;

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut metadata = sample_agent_metadata("claude-resume");
        metadata.launch_cmd = "cl".to_string();
        mux.set_agent_metadata(pane_id, metadata).unwrap();
        let session_dir = tempfile::tempdir().unwrap();
        let session_id = "00000000-0000-4000-8000-000000000008";
        let session_path = session_dir.path().join(format!("{session_id}.jsonl"));
        std::fs::write(
            &session_path,
            format!("{{\"type\":\"user\",\"sessionId\":\"{session_id}\"}}\n"),
        )
        .unwrap();
        let mut runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("agent runtime");
        runtime.harness = AgentHarness::Claude;
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.session_path = Some(session_path.to_string_lossy().into_owned());
        mux.agent_runtime_by_pane.write().insert(pane_id, runtime);

        let session = build_saved_session(&mux);

        assert_eq!(session.agent_restore_intents.len(), 1);
        let intent = &session.agent_restore_intents[0];
        assert_eq!(intent.harness, AgentHarness::Claude);
        assert_eq!(intent.session_id, session_id);
        assert_eq!(intent.metadata.launch_cmd, "claude");
        assert_eq!(intent.metadata.name, "claude-resume");
    }

    #[test]
    fn saved_session_includes_confirmed_agy_restore_intent() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = crate::TestMuxGuard;

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let conversation_id = "00000000-0000-4000-8000-000000000009";
        let mut metadata = sample_agent_metadata("agy-resume");
        metadata.launch_cmd = "agy --dangerously-skip-permissions".to_string();
        mux.set_agent_metadata(pane_id, metadata).unwrap();
        let transcript = PathBuf::from("/tmp/antigravity-cli")
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let mut runtime = mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("agent runtime");
        runtime.harness = AgentHarness::Agy;
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.session_path = Some(transcript.to_string_lossy().into_owned());
        mux.agent_runtime_by_pane.write().insert(pane_id, runtime);

        let session = build_saved_session(&mux);

        assert_eq!(session.agent_restore_intents.len(), 1);
        let intent = &session.agent_restore_intents[0];
        assert_eq!(intent.harness, AgentHarness::Agy);
        assert_eq!(intent.session_id, conversation_id);
        assert_eq!(
            intent.metadata.launch_cmd,
            "agy --dangerously-skip-permissions"
        );
        assert_eq!(intent.metadata.name, "agy-resume");
    }

    #[test]
    fn saved_session_preserves_pending_codex_restore_intent() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = crate::TestMuxGuard;

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        mux.register_agent_restore_intent(
            pane_id,
            AgentHarness::Codex,
            sample_agent_metadata("pending-resume"),
            "pending-session".to_string(),
        )
        .unwrap();

        let session = build_saved_session(&mux);

        assert_eq!(session.agent_restore_intents.len(), 1);
        assert_eq!(session.agent_restore_intents[0].pane_id, pane_id);
        assert_eq!(
            session.agent_restore_intents[0].metadata.name,
            "pending-resume"
        );
        assert_eq!(
            session.agent_restore_intents[0].session_id,
            "pending-session"
        );
    }

    #[test]
    fn restore_intent_without_harness_field_retains_codex_session_compatibility() {
        let intent = SavedAgentRestoreIntent {
            pane_id: 7,
            harness: AgentHarness::Codex,
            metadata: sample_agent_metadata("legacy"),
            session_id: "legacy-session".to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };
        let mut value = serde_json::to_value(intent).unwrap();
        value.as_object_mut().unwrap().remove("harness");

        let restored: SavedAgentRestoreIntent = serde_json::from_value(value).unwrap();

        assert_eq!(restored.harness(), AgentHarness::Codex);
        assert_eq!(restored.session_id, "legacy-session");
    }

    #[test]
    fn adopted_codex_restore_optimistically_promotes_to_current_app_server() {
        let thread_id = "00000000-0000-4000-8000-000000000001";
        let mut metadata = sample_agent_metadata("adopted");
        metadata.launch_cmd = "codex -a never -s danger-full-access".to_string();
        metadata.adopted_pid = Some(42);
        metadata.adopted_start_time = Some(99);
        let intent = SavedAgentRestoreIntent {
            pane_id: 7,
            harness: AgentHarness::Codex,
            metadata,
            session_id: thread_id.to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };

        let restored = prepare_agent_restore(&intent, |request| {
            assert_eq!(request.resume_thread_id.as_deref(), Some(thread_id));
            assert_eq!(
                request.tui_args,
                vec!["-a", "never", "-s", "danger-full-access"]
            );
            Ok(PreparedCodexLaunch {
                argv: vec!["latest-codex".into(), "resume".into(), thread_id.into()],
                session: CodexAppServerSession {
                    thread_id: thread_id.to_string(),
                    session_id: "current-session".to_string(),
                    executable: "latest-codex".to_string(),
                    version: "codex-cli latest".to_string(),
                    tui_args: vec![
                        "-a".to_string(),
                        "never".to_string(),
                        "-s".to_string(),
                        "danger-full-access".to_string(),
                    ],
                },
            })
        })
        .unwrap();

        assert_eq!(
            restored
                .command
                .get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec!["latest-codex", "resume", thread_id]
        );
        assert_eq!(restored.intent.metadata.launch_cmd, "latest-codex");
        assert!(crate::agent_admission::incarnation_id(&restored.intent.metadata).is_some());
        assert_eq!(restored.intent.metadata.adopted_pid, None);
        assert_eq!(restored.intent.metadata.adopted_start_time, None);
        assert_eq!(
            restored
                .intent
                .metadata
                .codex_app_server
                .as_ref()
                .map(|session| session.version.as_str()),
            Some("codex-cli latest")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_codex_with_its_own_home_is_resumed_in_that_home() {
        let thread_id = "01a2be67-0b71-7180-b5ba-64637b91588a";
        let home = tempfile::tempdir().unwrap();
        let day = home.path().join("sessions/2026/12/28");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join(format!("rollout-2026-12-28T15-45-53-{thread_id}.jsonl")),
            format!("{{\"payload\":{{\"id\":\"{thread_id}\"}}}}\n"),
        )
        .unwrap();
        let mut metadata = sample_agent_metadata("own-home");
        metadata.launch_cmd = "codex -a never".to_string();
        metadata.declared_cwd = home.path().to_string_lossy().into_owned();
        let intent = SavedAgentRestoreIntent {
            pane_id: 11,
            harness: AgentHarness::Codex,
            metadata,
            session_id: thread_id.to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };

        let restored = prepare_agent_restore(&intent, |_| {
            panic!("the shared app-server does not serve this home")
        })
        .unwrap();

        let home = format!("CODEX_HOME={}", home.path().display());
        assert_eq!(
            restored.command.get_argv(),
            &["env", &home, "codex", "-a", "never", "resume", thread_id]
        );
    }

    #[test]
    fn adopted_claude_restore_uses_exact_native_session_without_codex_preparation() {
        let session_id = "00000000-0000-4000-8000-000000000004";
        let mut metadata = sample_agent_metadata("claude");
        metadata.launch_cmd =
            "claude --dangerously-skip-permissions --add-dir /home/mihai --add-dir /code"
                .to_string();
        let intent = SavedAgentRestoreIntent {
            pane_id: 10,
            harness: AgentHarness::Claude,
            metadata,
            session_id: session_id.to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };

        let restored = prepare_agent_restore(&intent, |_| {
            panic!("Claude native restore must not start the Codex app-server")
        })
        .unwrap();

        assert_eq!(
            restored
                .command
                .get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec![
                "claude",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/home/mihai",
                "--add-dir",
                "/code",
                "--resume",
                session_id,
            ]
        );
        assert_eq!(restored.intent.harness, AgentHarness::Claude);
        assert_eq!(restored.intent.metadata.name, "claude");
    }

    #[test]
    fn adopted_agy_restore_uses_exact_native_conversation_without_codex_preparation() {
        let conversation_id = "00000000-0000-4000-8000-000000000010";
        let mut metadata = sample_agent_metadata("agy");
        metadata.launch_cmd =
            "agy --dangerously-skip-permissions --conversation old --continue".to_string();
        let intent = SavedAgentRestoreIntent {
            pane_id: 11,
            harness: AgentHarness::Agy,
            metadata,
            session_id: conversation_id.to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };

        let restored = prepare_agent_restore(&intent, |_| {
            panic!("Agy native restore must not start the Codex app-server")
        })
        .unwrap();

        assert_eq!(
            restored
                .command
                .get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec![
                "agy",
                "--dangerously-skip-permissions",
                "--conversation",
                conversation_id,
            ]
        );
        assert_eq!(restored.intent.harness, AgentHarness::Agy);
        assert_eq!(restored.intent.metadata.name, "agy");
    }

    #[test]
    fn managed_codex_restore_accepts_latest_version_and_preserves_identity() {
        let thread_id = "00000000-0000-4000-8000-000000000002";
        let mut metadata = sample_agent_metadata("managed");
        metadata.codex_app_server = Some(CodexAppServerSession {
            thread_id: thread_id.to_string(),
            session_id: "provider-session".to_string(),
            executable: "old-codex".to_string(),
            version: "codex-cli old".to_string(),
            tui_args: vec!["--no-alt-screen".to_string()],
        });
        let intent = SavedAgentRestoreIntent {
            pane_id: 8,
            harness: AgentHarness::Codex,
            metadata,
            session_id: "provider-session".to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };

        let restored = prepare_agent_restore(&intent, |request| {
            assert_eq!(request.resume_thread_id.as_deref(), Some(thread_id));
            assert_eq!(request.tui_args, vec!["--no-alt-screen"]);
            Ok(PreparedCodexLaunch {
                argv: vec!["latest-codex".into(), "resume".into(), thread_id.into()],
                session: CodexAppServerSession {
                    thread_id: thread_id.to_string(),
                    session_id: "provider-session".to_string(),
                    executable: "latest-codex".to_string(),
                    version: "codex-cli latest".to_string(),
                    tui_args: vec!["--no-alt-screen".to_string()],
                },
            })
        })
        .unwrap();

        let session = restored.intent.metadata.codex_app_server.unwrap();
        assert_eq!(session.thread_id, thread_id);
        assert_eq!(session.session_id, "provider-session");
        assert_eq!(session.executable, "latest-codex");
        assert_eq!(session.version, "codex-cli latest");
    }

    #[test]
    fn failed_managed_restore_falls_back_to_exact_native_thread() {
        let thread_id = "00000000-0000-4000-8000-000000000003";
        let mut metadata = sample_agent_metadata("fallback");
        metadata.codex_app_server = Some(CodexAppServerSession {
            thread_id: thread_id.to_string(),
            session_id: "provider-session".to_string(),
            executable: "old-codex".to_string(),
            version: "codex-cli old".to_string(),
            tui_args: vec!["--no-alt-screen".to_string()],
        });
        let intent = SavedAgentRestoreIntent {
            pane_id: 9,
            harness: AgentHarness::Codex,
            metadata,
            session_id: "provider-session".to_string(),
            attention_seen_at: None,
            turn_interrupted: false,
            fresh_launch: false,
        };

        let restored =
            prepare_agent_restore(&intent, |_| anyhow::bail!("thread unavailable")).unwrap();

        assert_eq!(
            restored
                .command
                .get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec!["codex", "resume", thread_id, "--no-alt-screen"]
        );
        assert_eq!(restored.intent.session_id, thread_id);
        assert!(restored.intent.metadata.codex_app_server.is_none());
    }

    /// A split layout's shape: its splits' directions and nesting.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Shape {
        Leaf,
        Split(SplitDirection, Box<Shape>, Box<Shape>),
    }

    impl Shape {
        fn leaves(&self) -> usize {
            match self {
                Shape::Leaf => 1,
                Shape::Split(_, left, right) => left.leaves() + right.leaves(),
            }
        }

        fn of(node: &PaneNode) -> Shape {
            match node {
                PaneNode::Split { left, right, node } => Shape::Split(
                    node.direction,
                    Box::new(Shape::of(left)),
                    Box::new(Shape::of(right)),
                ),
                PaneNode::Leaf(_) => Shape::Leaf,
                PaneNode::Empty => panic!("empty pane tree"),
            }
        }

        /// Every shape with exactly `leaves` panes.
        fn all(leaves: usize) -> Vec<Shape> {
            if leaves == 1 {
                return vec![Shape::Leaf];
            }
            let mut shapes = Vec::new();
            for left_leaves in 1..leaves {
                for left in Shape::all(left_leaves) {
                    for right in Shape::all(leaves - left_leaves) {
                        for direction in [SplitDirection::Horizontal, SplitDirection::Vertical] {
                            shapes.push(Shape::Split(
                                direction,
                                Box::new(left.clone()),
                                Box::new(right.clone()),
                            ));
                        }
                    }
                }
            }
            shapes
        }

        /// Splits the pane at `index`, which stands for this whole shape,
        /// into the shape's panes.
        fn build(&self, tab: &Tab, index: usize, size: TerminalSize) {
            if let Shape::Split(direction, left, right) = self {
                let request = SplitRequest {
                    direction: *direction,
                    target_is_second: true,
                    top_level: false,
                    size: SplitSize::Percent(50),
                };
                tab.split_and_insert(index, request, TestPane::new(alloc_pane_id(), size))
                    .unwrap();
                left.build(tab, index, size);
                right.build(tab, index + left.leaves(), size);
            }
        }
    }

    #[test]
    fn restored_tabs_keep_every_split_shape_up_to_five_panes() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let tab_size = size(800, 400);
        let mut wrong = Vec::new();
        let mut checked = 0;
        for leaves in 1..=5 {
            for shape in Shape::all(leaves) {
                let source = Arc::new(Mux::new(None));
                Mux::set_mux(&source);
                let window = *source.new_empty_window(Some("default".to_string()), None);
                let tab = Arc::new(Tab::new(&tab_size));
                tab.assign_pane(&TestPane::new(alloc_pane_id(), tab_size));
                source.add_tab_and_active_pane(&tab).unwrap();
                source.add_tab_to_window(&tab, window).unwrap();
                shape.build(&tab, 0, tab_size);
                let saved = SavedTab {
                    title: String::new(),
                    tree: tab.codec_pane_tree_with_active_pane_id(None),
                    parked: false,
                };
                assert_eq!(Shape::of(&saved.tree), shape, "source tab");

                let mux = Arc::new(Mux::new(None));
                Mux::set_mux(&mux);
                let window = *mux.new_empty_window(Some("default".to_string()), None);
                let domain: Arc<dyn Domain> = Arc::new(TestDomain::new());
                let tab_id = smol::block_on(restore_tab(
                    &domain,
                    &saved,
                    tab_size,
                    window,
                    &HashMap::new(),
                    &HashMap::new(),
                ))
                .unwrap();
                let restored = mux.get_tab(tab_id).unwrap();
                let restored = Shape::of(&restored.codec_pane_tree_with_active_pane_id(None));
                if restored != shape {
                    wrong.push(format!("{shape:?}\n  restored as {restored:?}"));
                }
                checked += 1;
            }
        }
        let _guard = crate::TestMuxGuard;
        assert!(
            wrong.is_empty(),
            "{} of {checked} shapes restored differently, such as:\n{}",
            wrong.len(),
            wrong[..wrong.len().min(3)].join("\n")
        );
    }

    #[test]
    fn an_agent_that_started_no_session_starts_again_with_its_launch_command() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        // agy and OpenCode both start their session only with the first
        // input, so a fresh tab of either has seen no turn and no transcript.
        fresh_tab_starts_again(&["agy", "--model", "gemini-4-carbon-medium"], false);
        fresh_tab_starts_again(
            &[
                "opencode",
                "--auto",
                "--model",
                "opencode-go/deepseek-v4.1-flash",
            ],
            false,
        );
        // After `/clear`, Claude names a session it has written nothing to.
        fresh_tab_starts_again(&["claude"], true);
    }

    fn fresh_tab_starts_again(argv: &[&str], cleared: bool) {
        let source_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&source_mux);

        let window_id = *source_mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        source_mux.add_tab_and_active_pane(&tab).unwrap();
        source_mux.add_tab_to_window(&tab, window_id).unwrap();
        let mut metadata = sample_agent_metadata("fresh");
        metadata.launch_cmd = argv.join(" ");
        metadata.adopted_pid = Some(4242);
        metadata.adopted_start_time = Some(7);
        source_mux
            .set_agent_metadata(pane_id, metadata.clone())
            .unwrap();
        if cleared {
            let mut runtimes = source_mux.agent_runtime_by_pane.write();
            let runtime = runtimes.get_mut(&pane_id).unwrap();
            runtime.session_path = Some("/nonexistent/cleared.jsonl".to_string());
            runtime.last_turn_completed_at = Some(chrono::Utc::now());
        }

        let saved_session = build_saved_session(&source_mux);
        assert_eq!(saved_session.agent_restore_intents.len(), 1);
        let intent = &saved_session.agent_restore_intents[0];
        assert!(intent.fresh_launch);
        assert!(intent.session_id.is_empty());
        let saved_tab = saved_session.windows[0].tabs[0].clone();
        let intents = saved_session
            .agent_restore_intents
            .into_iter()
            .map(|intent| (intent.pane_id, intent))
            .collect::<HashMap<_, _>>();

        let restored_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&restored_mux);
        let _guard = crate::TestMuxGuard;
        let restored_window = *restored_mux.new_empty_window(Some("default".to_string()), None);
        let recording_domain = Arc::new(TestDomain::new());
        let commands = Arc::clone(&recording_domain.commands);
        let command_dirs = Arc::clone(&recording_domain.command_dirs);
        let domain: Arc<dyn Domain> = recording_domain;
        let tab_id = smol::block_on(restore_tab(
            &domain,
            &saved_tab,
            tab_size,
            restored_window,
            &intents,
            &HashMap::new(),
        ))
        .expect("restore tab");

        // The same command in the agent's folder, and the same agent, to be
        // bound to the new process once it starts.
        assert_eq!(
            commands.lock().unwrap().as_slice(),
            expected_restored_spawn(argv.iter().map(|arg| arg.to_string()).collect())
        );
        assert_eq!(
            command_dirs.lock().unwrap().as_slice(),
            &[Some(metadata.declared_cwd.clone())]
        );
        let restored_pane = restored_mux.get_tab(tab_id).unwrap().iter_panes()[0]
            .pane
            .pane_id();
        let restored = restored_mux
            .get_agent_metadata_for_pane(restored_pane)
            .expect("agent metadata");
        assert_eq!(restored.agent_id, metadata.agent_id);
        assert_eq!(restored.name, "fresh");
        assert_eq!(restored.adopted_pid, None);
        assert!(restored_mux.pending_agent_restores.read().is_empty());
    }

    #[test]
    fn restore_tab_resumes_exact_busy_codex_session_and_registers_pending_intent() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let source_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&source_mux);

        let window_id = *source_mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        source_mux.add_tab_and_active_pane(&tab).unwrap();
        source_mux.add_tab_to_window(&tab, window_id).unwrap();

        let metadata = sample_agent_metadata("resume");
        source_mux
            .set_agent_metadata(pane_id, metadata.clone())
            .unwrap();
        let session_dir = tempfile::tempdir().unwrap();
        let session_path = session_dir.path().join("rollout.jsonl");
        std::fs::write(
            &session_path,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"resume-session\"}}\n",
        )
        .unwrap();
        let mut runtime = source_mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("agent runtime");
        runtime.turn_state = crate::agent::AgentTurnState::WaitingOnAgent;
        runtime.session_path = Some(session_path.to_string_lossy().into_owned());
        source_mux
            .agent_runtime_by_pane
            .write()
            .insert(pane_id, runtime);

        let saved_session = build_saved_session(&source_mux);
        let saved_tab = saved_session.windows[0].tabs[0].clone();
        let intents = saved_session
            .agent_restore_intents
            .into_iter()
            .map(|intent| (intent.pane_id, intent))
            .collect::<HashMap<_, _>>();

        let restored_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&restored_mux);
        let _guard = crate::TestMuxGuard;
        let restored_window = *restored_mux.new_empty_window(Some("default".to_string()), None);
        let recording_domain = Arc::new(TestDomain::new());
        let commands = Arc::clone(&recording_domain.commands);
        let command_dirs = Arc::clone(&recording_domain.command_dirs);
        let domain: Arc<dyn Domain> = recording_domain;

        smol::block_on(async {
            restore_tab(
                &domain,
                &saved_tab,
                tab_size,
                restored_window,
                &intents,
                &HashMap::new(),
            )
            .await
            .expect("restore tab");
        });

        assert_eq!(
            commands.lock().unwrap().as_slice(),
            expected_restored_spawn(vec![
                "codex".to_string(),
                "resume".to_string(),
                "resume-session".to_string(),
            ])
        );
        assert_eq!(
            command_dirs.lock().unwrap().as_slice(),
            &[Some(metadata.declared_cwd.clone())]
        );
        assert_eq!(restored_mux.pending_agent_restores.read().len(), 1);
        // The busy agent is restored with its interrupted turn to resume.
        assert!(take_restored_agents()
            .iter()
            .any(|agent| agent.agent_id == metadata.agent_id && agent.turn_interrupted));
    }

    #[test]
    fn restore_tab_resumes_exact_claude_session_and_registers_pending_intent() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let source_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&source_mux);

        let window_id = *source_mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        source_mux.add_tab_and_active_pane(&tab).unwrap();
        source_mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut metadata = sample_agent_metadata("claude-resume");
        metadata.launch_cmd = "claude --dangerously-skip-permissions".to_string();
        source_mux
            .set_agent_metadata(pane_id, metadata.clone())
            .unwrap();
        let session_dir = tempfile::tempdir().unwrap();
        let session_id = "00000000-0000-4000-8000-000000000010";
        let session_path = session_dir.path().join(format!("{session_id}.jsonl"));
        std::fs::write(
            &session_path,
            format!("{{\"type\":\"mode\",\"sessionId\":\"{session_id}\"}}\n"),
        )
        .unwrap();
        let mut runtime = source_mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("agent runtime");
        runtime.harness = AgentHarness::Claude;
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.session_path = Some(session_path.to_string_lossy().into_owned());
        source_mux
            .agent_runtime_by_pane
            .write()
            .insert(pane_id, runtime);

        let saved_session = build_saved_session(&source_mux);
        let saved_tab = saved_session.windows[0].tabs[0].clone();
        let intents = saved_session
            .agent_restore_intents
            .into_iter()
            .map(|intent| (intent.pane_id, intent))
            .collect::<HashMap<_, _>>();

        let restored_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&restored_mux);
        let _guard = crate::TestMuxGuard;
        let restored_window = *restored_mux.new_empty_window(Some("default".to_string()), None);
        let recording_domain = Arc::new(TestDomain::new());
        let commands = Arc::clone(&recording_domain.commands);
        let command_dirs = Arc::clone(&recording_domain.command_dirs);
        let domain: Arc<dyn Domain> = recording_domain;

        smol::block_on(async {
            restore_tab(
                &domain,
                &saved_tab,
                tab_size,
                restored_window,
                &intents,
                &HashMap::new(),
            )
            .await
            .expect("restore tab");
        });

        assert_eq!(
            commands.lock().unwrap().as_slice(),
            expected_restored_spawn(vec![
                "claude".to_string(),
                "--dangerously-skip-permissions".to_string(),
                "--resume".to_string(),
                session_id.to_string(),
            ])
        );
        assert_eq!(
            command_dirs.lock().unwrap().as_slice(),
            &[Some(metadata.declared_cwd)]
        );
        let pending = restored_mux.pending_agent_restores.read();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending.values().next().map(|intent| &intent.harness),
            Some(&AgentHarness::Claude)
        );
    }

    #[test]
    fn restore_tab_resumes_exact_agy_conversation_and_registers_pending_intent() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let source_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&source_mux);

        let window_id = *source_mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        source_mux.add_tab_and_active_pane(&tab).unwrap();
        source_mux.add_tab_to_window(&tab, window_id).unwrap();

        let mut metadata = sample_agent_metadata("agy-resume");
        metadata.launch_cmd = "agy --dangerously-skip-permissions".to_string();
        source_mux
            .set_agent_metadata(pane_id, metadata.clone())
            .unwrap();
        let conversation_id = "00000000-0000-4000-8000-000000000011";
        let session_dir = tempfile::tempdir().unwrap();
        let session_path = session_dir
            .path()
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        std::fs::write(&session_path, "{}\n").unwrap();
        let mut runtime = source_mux
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .cloned()
            .expect("agent runtime");
        runtime.harness = AgentHarness::Agy;
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.session_path = Some(session_path.to_string_lossy().into_owned());
        source_mux
            .agent_runtime_by_pane
            .write()
            .insert(pane_id, runtime);

        let saved_session = build_saved_session(&source_mux);
        let saved_tab = saved_session.windows[0].tabs[0].clone();
        let intents = saved_session
            .agent_restore_intents
            .into_iter()
            .map(|intent| (intent.pane_id, intent))
            .collect::<HashMap<_, _>>();

        let restored_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&restored_mux);
        let _guard = crate::TestMuxGuard;
        let restored_window = *restored_mux.new_empty_window(Some("default".to_string()), None);
        let recording_domain = Arc::new(TestDomain::new());
        let commands = Arc::clone(&recording_domain.commands);
        let command_dirs = Arc::clone(&recording_domain.command_dirs);
        let domain: Arc<dyn Domain> = recording_domain;

        smol::block_on(async {
            restore_tab(
                &domain,
                &saved_tab,
                tab_size,
                restored_window,
                &intents,
                &HashMap::new(),
            )
            .await
            .expect("restore tab");
        });

        assert_eq!(
            commands.lock().unwrap().as_slice(),
            expected_restored_spawn(vec![
                "agy".to_string(),
                "--dangerously-skip-permissions".to_string(),
                "--conversation".to_string(),
                conversation_id.to_string(),
            ])
        );
        assert_eq!(
            command_dirs.lock().unwrap().as_slice(),
            &[Some(metadata.declared_cwd)]
        );
        let pending = restored_mux.pending_agent_restores.read();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending.values().next().map(|intent| &intent.harness),
            Some(&AgentHarness::Agy)
        );
    }

    #[test]
    fn restored_session_does_not_reapply_agent_metadata_to_shell_panes() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let source_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&source_mux);
        let _guard = crate::TestMuxGuard;

        let window_id = *source_mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);

        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        let pane_id = pane.pane_id();
        tab.assign_pane(&pane);
        source_mux.add_tab_and_active_pane(&tab).unwrap();
        source_mux.add_tab_to_window(&tab, window_id).unwrap();
        source_mux
            .set_agent_metadata(pane_id, sample_agent_metadata("reviewer"))
            .unwrap();

        let saved_tab = build_saved_session(&source_mux).windows[0].tabs[0].clone();

        let restored_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&restored_mux);
        let restored_window = *restored_mux.new_empty_window(Some("default".to_string()), None);
        let test_domain = Arc::new(TestDomain::new());
        let domain: Arc<dyn Domain> = test_domain.clone();

        smol::block_on(async {
            restore_tab(
                &domain,
                &saved_tab,
                tab_size,
                restored_window,
                &HashMap::new(),
                &HashMap::new(),
            )
            .await
            .expect("restore tab");
        });

        assert!(restored_mux.list_agents().is_empty());
        // The pane says that its agent was not restored instead of opening
        // a shell that looks like nothing was lost.
        let commands = test_domain.commands.lock().unwrap().clone();
        assert_eq!(commands.len(), 1);
        let shown = commands[0].join(" ");
        assert!(
            shown.contains("could not restore agent reviewer (codex)"),
            "{shown}"
        );
    }

    #[test]
    fn restored_panes_keep_their_pane_tokens() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let source_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&source_mux);
        let _guard = crate::TestMuxGuard;

        let window_id = *source_mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);
        let tab = Arc::new(Tab::new(&tab_size));
        let left = TestPane::new(alloc_pane_id(), tab_size);
        tab.assign_pane(&left);
        source_mux.add_tab_and_active_pane(&tab).unwrap();
        source_mux.add_tab_to_window(&tab, window_id).unwrap();
        let right = TestPane::new(alloc_pane_id(), size(60, 40));
        source_mux.add_pane(&right).unwrap();
        tab.split_and_insert(
            0,
            crate::tab::SplitRequest {
                direction: crate::tab::SplitDirection::Horizontal,
                target_is_second: true,
                top_level: false,
                size: crate::tab::SplitSize::Percent(50),
            },
            Arc::clone(&right),
        )
        .unwrap();
        // A process inside a pane inherits its token and history owner; a
        // new pane must not.
        let mut inherited = CommandBuilder::new_default_prog();
        source_mux.assign_pane_token(left.pane_id(), &mut inherited);
        inherited.env("WAKTERM_PANE_HISTORY_OWNER", "4242");
        let mut spawned_from_left = inherited.clone();
        source_mux.assign_pane_token(right.pane_id(), &mut spawned_from_left);
        assert_eq!(
            spawned_from_left.get_env("WAKTERM_PANE_HISTORY_OWNER"),
            None
        );
        let left_token = source_mux.pane_token(left.pane_id()).unwrap();
        let right_token = source_mux.pane_token(right.pane_id()).unwrap();
        assert_ne!(left_token, right_token);

        let session = build_saved_session(&source_mux);
        assert_eq!(
            session.pane_tokens,
            HashMap::from([
                (left.pane_id(), left_token.clone()),
                (right.pane_id(), right_token.clone()),
            ])
        );
        let session: SavedSession =
            serde_json::from_slice(&serde_json::to_vec(&session).unwrap()).unwrap();

        let restored_mux = Arc::new(Mux::new(None));
        Mux::set_mux(&restored_mux);
        let restored_window = *restored_mux.new_empty_window(Some("default".to_string()), None);
        let domain = TestDomain::new();
        let spawned_tokens = Arc::clone(&domain.spawned_tokens);
        let domain: Arc<dyn Domain> = Arc::new(domain);
        smol::block_on(async {
            restore_tab(
                &domain,
                &session.windows[0].tabs[0],
                tab_size,
                restored_window,
                &HashMap::new(),
                &session.pane_tokens,
            )
            .await
            .expect("restore tab");
        });

        let restored_tab = restored_mux
            .get_window(restored_window)
            .unwrap()
            .iter()
            .next()
            .cloned()
            .unwrap();
        assert_eq!(restored_tab.count_panes(), Some(2));
        assert_eq!(restored_tab.get_active_idx(), 0);

        let spawned = spawned_tokens.lock().unwrap().clone();
        assert_eq!(
            spawned
                .iter()
                .map(|(_, token, marker)| (token.clone(), *marker))
                .collect::<Vec<_>>(),
            vec![(Some(left_token), false), (Some(right_token), false)]
        );
        for (pane_id, token, _) in spawned {
            assert_eq!(restored_mux.pane_token(pane_id), token);
        }
    }

    #[test]
    fn saved_session_sanitizes_badged_tab_titles() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = crate::TestMuxGuard;

        let window_id = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);

        let tab = Arc::new(Tab::new(&tab_size));
        let pane = TestPane::new(alloc_pane_id(), tab_size);
        tab.assign_pane(&pane);
        tab.set_title("🤖 🤖 scrape");
        mux.add_tab_and_active_pane(&tab).unwrap();
        mux.add_tab_to_window(&tab, window_id).unwrap();

        let session = build_saved_session(&mux);
        assert_eq!(session.windows[0].tabs[0].title, "scrape");
    }

    #[test]
    fn saved_session_preserves_window_and_tab_order() {
        let _test_lock = crate::TEST_MUX_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let mux = Arc::new(Mux::new(None));
        Mux::set_mux(&mux);
        let _guard = crate::TestMuxGuard;

        let window_a = *mux.new_empty_window(Some("default".to_string()), None);
        let tab_size = size(120, 40);

        let first = Arc::new(Tab::new(&tab_size));
        first.assign_pane(&TestPane::new(alloc_pane_id(), tab_size));
        first.set_title("first");
        mux.add_tab_and_active_pane(&first).unwrap();
        mux.add_tab_to_window(&first, window_a).unwrap();

        let second = Arc::new(Tab::new(&tab_size));
        second.assign_pane(&TestPane::new(alloc_pane_id(), tab_size));
        second.set_title("second");
        mux.add_tab_and_active_pane(&second).unwrap();
        mux.add_tab_to_window(&second, window_a).unwrap();

        mux.get_window_mut(window_a)
            .unwrap()
            .apply_tab_order(&[second.tab_id(), first.tab_id()])
            .unwrap();
        mux.get_window_mut(window_a)
            .unwrap()
            .apply_parked_tabs(&[second.tab_id(), first.tab_id()], &[first.tab_id()])
            .unwrap();

        let window_b = *mux.new_empty_window(Some("default".to_string()), None);
        let third = Arc::new(Tab::new(&tab_size));
        third.assign_pane(&TestPane::new(alloc_pane_id(), tab_size));
        third.set_title("third");
        mux.add_tab_and_active_pane(&third).unwrap();
        mux.add_tab_to_window(&third, window_b).unwrap();

        let session = build_saved_session(&mux);

        assert_eq!(session.windows.len(), 2);
        assert_eq!(
            session.windows[0]
                .tabs
                .iter()
                .map(|tab| tab.title.as_str())
                .collect::<Vec<_>>(),
            vec!["second", "first"]
        );
        assert_eq!(
            session.windows[0]
                .tabs
                .iter()
                .map(|tab| tab.parked)
                .collect::<Vec<_>>(),
            vec![false, true]
        );
        assert_eq!(
            session.windows[1]
                .tabs
                .iter()
                .map(|tab| tab.title.as_str())
                .collect::<Vec<_>>(),
            vec!["third"]
        );
    }
}
