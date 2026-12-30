use crate::agent::{
    AgentHarness, AgentMetadata, AgentObservedTurnOutcome, AgentRuntimeSnapshot, AgentTurnState,
};
use crate::agent_admission::incarnation_id;
use crate::agent_approval::AgentApprovalRequest;
use anyhow::{anyhow, bail, Context};
use chrono::{DateTime, Utc};
use event_listener::Event;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, thread};

pub const AGENT_EVENT_SCHEMA: &str = "wakterm.agent-events.v1";
pub const DEFAULT_EVENT_RETENTION: usize = 100_000;
const MAX_PROVIDER_RECORD_BYTES: u64 = 4 * 1024 * 1024;
const CHECKPOINT_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentEventStatus {
    Ok,
    CursorTooOld,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentEventKind {
    AgentLifecycle,
    TurnStarted,
    TurnStateChanged,
    Plan,
    AssistantMessage,
    ObserverFailure,
    TurnFinal,
    ApprovalRequested,
    /// The provider recorded input: the input that started a turn, or input
    /// queued into or steering the running one. `input_sha256` identifies it.
    InputAccepted,
}

/// What an input did to the agent's turn.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentInputRole {
    /// It started the turn.
    Start,
    /// It joined the running turn.
    Steer,
    /// The provider queued it during the running turn.
    Queued,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentEvent {
    pub sequence: u64,
    pub event_id: String,
    pub kind: AgentEventKind,
    pub agent_id: String,
    pub incarnation_id: String,
    pub observed_at: DateTime<Utc>,
    pub turn_id: Option<String>,
    pub lifecycle: Option<String>,
    pub reason: Option<String>,
    pub turn_state: Option<String>,
    pub text: Option<String>,
    pub outcome: Option<String>,
    pub recoverable: Option<bool>,
    pub detail: Option<String>,
    #[serde(default)]
    pub approval: Option<AgentApprovalRequest>,
    /// On `turn_started`, the SHA-256 of the input that started the turn,
    /// trimmed, when the provider records it.
    #[serde(default)]
    pub input_sha256: Option<String>,
    /// On `input_accepted`, the request that sent the input through
    /// Wakterm, when exactly one pending request matches it.
    #[serde(default)]
    pub request_id: Option<String>,
    /// On `input_accepted`, what the input did to the turn.
    #[serde(default)]
    pub input_role: Option<AgentInputRole>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentEventRecovery {
    pub kind: String,
    pub catalog_as_of_sequence: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentEventPage {
    pub schema: String,
    pub status: AgentEventStatus,
    pub requested_after_sequence: u64,
    pub oldest_available_sequence: u64,
    pub latest_sequence: u64,
    pub next_after_sequence: Option<u64>,
    #[serde(default)]
    pub events: Vec<AgentEvent>,
    pub recovery: Option<AgentEventRecovery>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ProjectionState {
    incarnation_id: String,
    lifecycle: Option<String>,
    #[serde(default)]
    lifecycle_generation: u64,
    observer_error: Option<String>,
    cursor: Option<ProviderCursor>,
    /// When the provider recorded the agent's latest input and its latest
    /// turn's end, which outlive the incarnation.
    #[serde(default)]
    last_message_at: Option<DateTime<Utc>>,
    #[serde(default)]
    last_turn_ended_at: Option<DateTime<Utc>>,
}

impl ProjectionState {
    fn note_times(&mut self, events: &[PendingEvent]) {
        for event in events {
            let latest = match event.kind {
                AgentEventKind::InputAccepted => &mut self.last_message_at,
                AgentEventKind::TurnFinal => &mut self.last_turn_ended_at,
                _ => continue,
            };
            *latest = (*latest).max(Some(event.observed_at));
        }
    }

    fn observation(&self, update: Option<AgentEventRuntimeUpdate>) -> AgentEventObservation {
        AgentEventObservation {
            update,
            last_message_at: self.last_message_at,
            last_turn_ended_at: self.last_turn_ended_at,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "provider", rename_all = "snake_case")]
enum ProviderCursor {
    Codex(JsonlCursor),
    Claude(JsonlCursor),
    Agy(JsonlCursor),
    Gemini(crate::harness::gemini::Cursor),
    Opencode(crate::harness::opencode::Cursor),
    Devin(crate::harness::devin::Cursor),
    Muse(JsonlCursor),
    Grok(crate::harness::grok::Cursor),
    Qwen(crate::harness::qwen::Cursor),
    Pi(crate::harness::pi::Cursor),
}

impl ProviderCursor {
    /// The session the cursor follows.
    fn source_id(&self) -> &str {
        match self {
            Self::Codex(cursor) | Self::Claude(cursor) | Self::Agy(cursor) | Self::Muse(cursor) => {
                &cursor.source_id
            }
            Self::Gemini(cursor) => &cursor.source_id,
            Self::Opencode(cursor) => &cursor.source_id,
            Self::Devin(cursor) => &cursor.source_id,
            Self::Grok(cursor) | Self::Qwen(cursor) | Self::Pi(cursor) => &cursor.source_id,
        }
    }

    /// The turn running where the cursor stands, for the harnesses whose
    /// cursor records whether one runs.
    fn open_turn(&self) -> Option<&str> {
        let (turn, open) = match self {
            Self::Agy(cursor) => (&cursor.current_turn_id, cursor.turn_open),
            Self::Devin(cursor) => (&cursor.current_turn_id, cursor.turn_open),
            Self::Grok(cursor) | Self::Qwen(cursor) | Self::Pi(cursor) => {
                (&cursor.current_turn_id, cursor.turn_open)
            }
            _ => return None,
        };
        turn.as_deref().filter(|_| open)
    }
}

/// The state of an open Claude turn while a slash command run in it is the
/// current one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ClaudeOpenTurn {
    turn_id: String,
    prompt_id: Option<String>,
    last_assistant_text: Option<String>,
    error: Option<String>,
    refused: bool,
    asked_questions: Vec<String>,
    owes_reply: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JsonlCursor {
    pub source_id: String,
    offset: u64,
    checkpoint_sha256: String,
    pub current_turn_id: Option<String>,
    pub last_assistant_text: Option<String>,
    /// Whether the current Claude turn has started without a final reply.
    #[serde(default)]
    pub turn_open: bool,
    /// Whether the current Claude turn is a slash command that has had no
    /// reply so far. A local one, such as `/model`, ends with its output.
    #[serde(default)]
    turn_command: bool,
    /// The turn a slash command was run in, which goes on once the command
    /// has printed its output.
    #[serde(default)]
    turn_around_command: Option<ClaudeOpenTurn>,
    /// The record with the last local command's output, which a note about
    /// the command can follow.
    #[serde(default)]
    command_output_id: Option<String>,
    /// Whether Claude's safety classifier stopped a response in the current
    /// turn, which Claude continues on another model or leaves to the user.
    #[serde(default)]
    turn_refused: bool,
    /// A Codex turn whose start waits for its first user input, so that
    /// `turn_started` can carry the input's hash.
    #[serde(default)]
    pending_turn_start: Option<PendingTurnStart>,
    /// Claude's `promptId` for the current turn, which Claude repeats on the
    /// turn's tool results.
    #[serde(default)]
    current_prompt_id: Option<String>,
    /// The turn that was current when a record was skipped. A Claude tool
    /// result with that turn's `promptId` shows the turn continued past the
    /// skipped record and restores it.
    #[serde(default)]
    turn_before_gap: Option<String>,
    /// The latest provider error Claude reported in the open turn, such as
    /// an expired login, which ends the turn when Claude goes idle without
    /// replying.
    #[serde(default)]
    turn_error: Option<String>,
    /// For a cursor that replaced the agent's previous session file, the
    /// newest record time that file had reported. A provider can write into
    /// the new file history it already recorded in the previous one, as
    /// Claude does when it copies a conversation into a new session file,
    /// and keeps the records' original times. Records timestamped at or
    /// before this time still update the cursor's turn state, but report no
    /// events.
    #[serde(default)]
    armed_at: Option<DateTime<Utc>>,
    /// The newest time of a record this cursor has read.
    #[serde(default)]
    last_record_at: Option<DateTime<Utc>>,
    /// Muse runs answering input sent during the open turn, and the queued
    /// items of such input not yet handed to a run.
    #[serde(default)]
    pub steer_runs: Vec<String>,
    #[serde(default)]
    pub queued_steers: Vec<String>,
    /// The keys of the questions Claude asked in the open turn, reported
    /// from its transcript or its screen, so that each is requested once.
    #[serde(default)]
    asked_questions: Vec<String>,
    /// Whether the open Claude turn's latest record is a tool call or its
    /// result, after which Claude still owes the model's reply.
    #[serde(default)]
    owes_reply: bool,
    /// agy's background tasks in the open turn whose notice has not arrived.
    #[serde(default)]
    pub background_pending: u32,
    /// When the open agy turn's interim answer was given, while it waits
    /// for a background task's notice.
    #[serde(default)]
    pub background_waiting_since: Option<DateTime<Utc>>,
}

impl JsonlCursor {
    fn suspend_turn_at_gap(&mut self) {
        if let Some(turn_id) = self.current_turn_id.take() {
            self.turn_before_gap = Some(turn_id);
        }
        self.last_assistant_text = None;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct PendingTurnStart {
    record_key: String,
    turn_id: String,
    observed_at: DateTime<Utc>,
}

impl PendingTurnStart {
    /// The start and state events for this turn, with the input's hash when
    /// the turn has recorded input.
    fn events(self, input_sha256: Option<String>) -> [PendingEvent; 2] {
        let mut started = PendingEvent::new(
            format!("{}:started", self.record_key),
            AgentEventKind::TurnStarted,
            self.observed_at,
        );
        started.turn_id = Some(self.turn_id.clone());
        started.input_sha256 = input_sha256;
        let mut state = PendingEvent::new(
            format!("{}:state", self.record_key),
            AgentEventKind::TurnStateChanged,
            self.observed_at,
        );
        state.turn_id = Some(self.turn_id);
        state.turn_state = Some("waiting_on_agent".to_string());
        [started, state]
    }
}

/// An event a harness's projector found, before it is stored.
#[derive(Clone, Debug)]
pub(crate) struct PendingEvent {
    pub source_key: String,
    pub kind: AgentEventKind,
    pub observed_at: DateTime<Utc>,
    pub turn_id: Option<String>,
    pub lifecycle: Option<String>,
    pub reason: Option<String>,
    pub turn_state: Option<String>,
    pub text: Option<String>,
    pub outcome: Option<String>,
    pub recoverable: Option<bool>,
    pub detail: Option<String>,
    pub approval: Option<AgentApprovalRequest>,
    pub input_sha256: Option<String>,
    /// The input `input_sha256` is the hash of, which is not stored.
    pub input_text: Option<String>,
    pub input_role: Option<AgentInputRole>,
}

/// What the agent's events say of its state after an observation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AgentEventObservation {
    /// The turn change this observation found, if any.
    pub update: Option<AgentEventRuntimeUpdate>,
    pub last_message_at: Option<DateTime<Utc>>,
    pub last_turn_ended_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentEventRuntimeUpdate {
    pub turn_id: String,
    pub turn_state: AgentTurnState,
    pub observed_at: DateTime<Utc>,
    pub outcome: AgentObservedTurnOutcome,
    pub final_message: Option<String>,
}

impl PendingEvent {
    pub(crate) fn new(
        source_key: impl Into<String>,
        kind: AgentEventKind,
        observed_at: DateTime<Utc>,
    ) -> Self {
        Self {
            source_key: source_key.into(),
            kind,
            observed_at,
            turn_id: None,
            lifecycle: None,
            reason: None,
            turn_state: None,
            text: None,
            outcome: None,
            recoverable: None,
            detail: None,
            approval: None,
            input_sha256: None,
            input_text: None,
            input_role: None,
        }
    }
}

#[derive(Clone)]
pub struct AgentEventStore {
    path: PathBuf,
    retention_limit: usize,
    latest_sequence: Arc<AtomicU64>,
    live: Arc<AtomicBool>,
    changed: Arc<Event>,
    reader: AgentEventReader,
}

pub(crate) struct AgentEventWriter {
    store: AgentEventStore,
    conn: Connection,
}

#[derive(Clone)]
struct AgentEventReader {
    tx: Sender<AgentEventReaderCommand>,
}

struct AgentEventReaderCommand {
    after_sequence: u64,
    limit: usize,
    completion: promise::Promise<AgentEventPage>,
}

impl AgentEventReader {
    fn spawn(path: PathBuf, latest_sequence: Arc<AtomicU64>, live: Arc<AtomicBool>) -> Self {
        let (tx, rx) = mpsc::channel::<AgentEventReaderCommand>();
        thread::spawn(move || {
            let mut conn = None;
            while let Ok(mut command) = rx.recv() {
                let result = (|| {
                    if conn.is_none() {
                        conn =
                            Some(connect_reader(&path).with_context(|| {
                                format!("opening agent event reader {:?}", path)
                            })?);
                    }
                    read_page_from_connection(
                        conn.as_ref().expect("reader connection was initialized"),
                        &latest_sequence,
                        command.after_sequence,
                        command.limit,
                    )
                })();
                live.store(result.is_ok(), Ordering::Release);
                if result.is_err() {
                    conn = None;
                }
                command.completion.result(result);
            }
        });
        Self { tx }
    }

    fn read_page(&self, after_sequence: u64, limit: usize) -> promise::Future<AgentEventPage> {
        let mut completion = promise::Promise::new();
        let future = completion
            .get_future()
            .expect("new agent event reader promise has a future");
        let command = AgentEventReaderCommand {
            after_sequence,
            limit,
            completion,
        };
        if let Err(err) = self.tx.send(command) {
            let mut command = err.0;
            command
                .completion
                .err(anyhow!("agent event reader stopped"));
        }
        future
    }
}

impl AgentEventStore {
    pub fn new(path: PathBuf) -> Self {
        Self::with_retention_limit(path, DEFAULT_EVENT_RETENTION)
    }

    pub fn with_retention_limit(path: PathBuf, retention_limit: usize) -> Self {
        let latest_sequence = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicBool::new(false));
        Self {
            reader: AgentEventReader::spawn(
                path.clone(),
                Arc::clone(&latest_sequence),
                Arc::clone(&live),
            ),
            path,
            retention_limit: retention_limit.max(1),
            latest_sequence,
            live,
            changed: Arc::new(Event::new()),
        }
    }

    pub fn start_runtime_epoch(&self) -> anyhow::Result<()> {
        let result = self.start_runtime_epoch_inner();
        match result {
            Ok(latest) => {
                self.publish_latest_sequence(latest);
                self.live.store(true, Ordering::Release);
                Ok(())
            }
            Err(err) => {
                self.live.store(false, Ordering::Release);
                Err(err)
            }
        }
    }

    fn start_runtime_epoch_inner(&self) -> anyhow::Result<u64> {
        let mut conn = self.connect()?;
        let previous_latest = latest_sequence(&conn)?;
        let tx = conn.transaction()?;
        let projections = {
            let mut stmt =
                tx.prepare("SELECT agent_id, record_json FROM agent_event_projection_v1")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (agent_id, json) in projections {
            let mut state: ProjectionState = serde_json::from_str(&json)?;
            if state.lifecycle.as_deref() != Some("available") || state.incarnation_id.is_empty() {
                continue;
            }
            state.lifecycle_generation += 1;
            let mut event = PendingEvent::new(
                format!(
                    "lifecycle:{}:{}:unavailable:mux-restarted-after-{previous_latest}",
                    state.incarnation_id, state.lifecycle_generation
                ),
                AgentEventKind::AgentLifecycle,
                Utc::now(),
            );
            event.lifecycle = Some("unavailable".to_string());
            event.reason = Some("mux_restarted".to_string());
            insert_event(&tx, &agent_id, &state.incarnation_id, event)?;
            state.lifecycle = Some("unavailable".to_string());
            save_projection(&tx, &agent_id, &state)?;
        }
        apply_retention(&tx, self.retention_limit)?;
        tx.commit()?;
        latest_sequence(&conn)
    }

    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub fn latest_sequence(&self) -> u64 {
        self.latest_sequence.load(Ordering::Acquire)
    }

    fn publish_latest_sequence(&self, latest: u64) {
        self.latest_sequence.store(latest, Ordering::Release);
        // Notify after every writer transaction. A concurrent reader may have
        // already published the same latest sequence, but passive waiters must
        // still be woken to reread the durable store.
        self.changed.notify(usize::MAX);
    }

    fn connect(&self) -> anyhow::Result<Connection> {
        connect_event_store(&self.path)
    }

    pub(crate) fn writer(&self) -> anyhow::Result<AgentEventWriter> {
        Ok(AgentEventWriter {
            store: self.clone(),
            conn: self.connect()?,
        })
    }

    pub fn observe_agent(
        &self,
        metadata: &AgentMetadata,
        runtime: &AgentRuntimeSnapshot,
    ) -> anyhow::Result<()> {
        let result = (|| {
            let mut writer = self.writer()?;
            writer.observe_agent(metadata, runtime, None).map(|_| ())
        })();
        self.live.store(result.is_ok(), Ordering::Release);
        result
    }

    fn observe_agent_inner(
        &self,
        conn: &mut Connection,
        metadata: &AgentMetadata,
        runtime: &AgentRuntimeSnapshot,
        entered_session_at: Option<DateTime<Utc>>,
    ) -> anyhow::Result<AgentEventObservation> {
        let Some(current_incarnation) = incarnation_id(metadata) else {
            return Ok(AgentEventObservation::default());
        };
        let loaded_state = load_projection(&conn, &metadata.agent_id)?.unwrap_or_default();
        let mut state = loaded_state.clone();
        let mut pending = Vec::<(String, PendingEvent)>::new();

        if !state.incarnation_id.is_empty() && state.incarnation_id != current_incarnation {
            state.lifecycle_generation += 1;
            let mut event = PendingEvent::new(
                format!(
                    "lifecycle:{}:{}:unavailable:replaced",
                    state.incarnation_id, state.lifecycle_generation
                ),
                AgentEventKind::AgentLifecycle,
                runtime.observed_at,
            );
            event.lifecycle = Some("unavailable".to_string());
            event.reason = Some("incarnation_replaced".to_string());
            pending.push((state.incarnation_id.clone(), event));
            // A resumed process continues the same provider session, so keep
            // reading where the previous incarnation stopped. Input written
            // before this observation would otherwise fall behind the new
            // tail baseline. The projector rebaselines a different session.
            // The previous incarnation's turn ended with it, so input to the
            // new process starts a turn rather than steering that one.
            let mut cursor = state.cursor.take();
            match cursor.as_mut() {
                Some(ProviderCursor::Claude(cursor)) => {
                    cursor.turn_open = false;
                    cursor.turn_error = None;
                    cursor.turn_command = false;
                    cursor.turn_around_command = None;
                    cursor.turn_refused = false;
                }
                Some(ProviderCursor::Devin(cursor)) => cursor.turn_open = false,
                _ => {}
            }
            state = ProjectionState {
                cursor,
                last_message_at: state.last_message_at,
                last_turn_ended_at: state.last_turn_ended_at,
                ..ProjectionState::default()
            };
        }
        state.incarnation_id = current_incarnation.clone();

        let lifecycle = if runtime.alive {
            "available"
        } else {
            "unavailable"
        };
        let mut exited = None;
        if state.lifecycle.as_deref() != Some(lifecycle) {
            state.lifecycle_generation += 1;
            let mut event = PendingEvent::new(
                format!(
                    "lifecycle:{current_incarnation}:{}:{lifecycle}",
                    state.lifecycle_generation
                ),
                AgentEventKind::AgentLifecycle,
                runtime.observed_at,
            );
            event.lifecycle = Some(lifecycle.to_string());
            if runtime.alive {
                pending.push((current_incarnation.clone(), event));
            } else {
                event.reason = Some("process_exited".to_string());
                exited = Some(event);
            }
            state.lifecycle = Some(lifecycle.to_string());
        }

        let mut runtime_update = None;
        // A process that just exited is read once more, so a turn end it
        // wrote before exiting is reported ahead of the exit.
        if runtime.alive || exited.is_some() {
            // endchat's turns are followed through its profile's state,
            // without a projection of its message log yet.
            if let (Some(session_path), false) = (
                runtime.session_path.as_deref(),
                matches!(
                    runtime.harness,
                    AgentHarness::Unknown | AgentHarness::Endchat
                ),
            ) {
                let followed = state
                    .cursor
                    .as_ref()
                    .map(|cursor| cursor.source_id().to_string());
                match project_provider_events(
                    &runtime.harness,
                    session_path,
                    state.cursor.clone(),
                    metadata,
                    entered_session_at,
                    &runtime.pane_reports,
                ) {
                    Ok(mut projected) => {
                        // A session followed for the first time is read from
                        // where it stands, so a turn already running there,
                        // such as the one whose first input created the
                        // session and the agent's adoption, starts here.
                        if followed.as_deref() != Some(projected.cursor.source_id()) {
                            // Unless the read began before the turn did, as
                            // for a session its own process created.
                            if let Some(turn_id) = projected.cursor.open_turn().filter(|turn_id| {
                                !projected.events.iter().any(|event| {
                                    event.kind == AgentEventKind::TurnStarted
                                        && event.turn_id.as_deref() == Some(*turn_id)
                                })
                            }) {
                                let key = format!(
                                    "{}:{}:{turn_id}:running-when-followed",
                                    runtime.harness.name(),
                                    projected.cursor.source_id()
                                );
                                let mut started = PendingEvent::new(
                                    format!("{key}:started"),
                                    AgentEventKind::TurnStarted,
                                    runtime.observed_at,
                                );
                                started.turn_id = Some(turn_id.to_string());
                                let mut state_event = PendingEvent::new(
                                    format!("{key}:state"),
                                    AgentEventKind::TurnStateChanged,
                                    runtime.observed_at,
                                );
                                state_event.turn_id = Some(turn_id.to_string());
                                state_event.turn_state = Some("waiting_on_agent".to_string());
                                projected.events.splice(0..0, [started, state_event]);
                            }
                        }
                        if let Some(closed) = close_unanswered_claude_turn(
                            &mut projected.cursor,
                            metadata,
                            runtime,
                            Path::new(session_path),
                        ) {
                            projected.events.extend(closed);
                        }
                        runtime_update = provider_runtime_update(&projected.events);
                        state.note_times(&projected.events);
                        pending.extend(
                            projected
                                .events
                                .into_iter()
                                .map(|event| (current_incarnation.clone(), event)),
                        );
                        state.cursor = Some(projected.cursor);
                        state.observer_error = None;
                    }
                    Err(err) => {
                        let detail = format!("provider event observation failed: {err:#}");
                        if state.observer_error.as_deref() != Some(detail.as_str()) {
                            pending.push((
                                current_incarnation.clone(),
                                observer_failure(
                                    format!("provider-error:{}", digest(detail.as_bytes())),
                                    runtime.observed_at,
                                    None,
                                    &detail,
                                ),
                            ));
                        }
                        state.observer_error = Some(detail);
                    }
                }
            }
        }
        if let Some(exited) = exited {
            runtime_update = None;
            pending.push((current_incarnation.clone(), exited));
        }

        if let Some(detail) = runtime.observer_error.as_deref() {
            if state.observer_error.as_deref() != Some(detail) {
                pending.push((
                    current_incarnation.clone(),
                    observer_failure(
                        format!("runtime-error:{}", digest(detail.as_bytes())),
                        runtime.observed_at,
                        runtime
                            .observed_turn
                            .as_ref()
                            .map(|turn| turn.provider_turn_id.clone()),
                        detail,
                    ),
                ));
            }
            state.observer_error = Some(detail.to_string());
        } else if state
            .observer_error
            .as_deref()
            .is_some_and(|error| !error.starts_with("provider event observation failed:"))
        {
            state.observer_error = None;
        }

        if state == loaded_state && pending.is_empty() {
            return Ok(state.observation(runtime_update));
        }

        let tx = conn.transaction()?;
        anyhow::ensure!(
            load_projection(&tx, &metadata.agent_id)?.unwrap_or_default() == loaded_state,
            "agent event projection changed while provider observation was being parsed"
        );
        for (incarnation, event) in pending {
            insert_event(&tx, &metadata.agent_id, &incarnation, event)?;
        }
        save_projection(&tx, &metadata.agent_id, &state)?;
        apply_retention(&tx, self.retention_limit)?;
        tx.commit()?;
        let latest = latest_sequence(&conn)?;
        self.publish_latest_sequence(latest);
        Ok(state.observation(runtime_update))
    }

    /// Records that the input with `input_sha256` is about to be written to
    /// the agent incarnation for `request_id`, so that the `input_accepted`
    /// its provider records for it names the request. Call it before writing
    /// the input, and `forget_pending_input` if writing it fails.
    pub fn register_pending_input(
        &self,
        request_id: &str,
        agent_id: &str,
        incarnation_id: &str,
        input: &str,
    ) -> anyhow::Result<()> {
        let mut texts = PENDING_TEXTS.lock();
        texts
            .retain(|_, (at, _)| at.elapsed().as_secs() < PENDING_INPUT_LIMIT.num_seconds() as u64);
        texts.insert(request_id.to_string(), (Instant::now(), input.to_string()));
        drop(texts);
        self.connect()?.execute(
            "INSERT OR REPLACE INTO agent_pending_input_v1
             (request_id, agent_id, incarnation_id, input_sha256, registered_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                request_id,
                agent_id,
                incarnation_id,
                crate::agent::message_sha256(input),
                Utc::now().timestamp()
            ],
        )?;
        Ok(())
    }

    /// Forgets a pending input that was never written.
    pub fn forget_pending_input(&self, request_id: &str) -> anyhow::Result<()> {
        PENDING_TEXTS.lock().remove(request_id);
        self.connect()?.execute(
            "DELETE FROM agent_pending_input_v1 WHERE request_id = ?1",
            params![request_id],
        )?;
        Ok(())
    }

    pub fn record_unavailable(
        &self,
        metadata: &AgentMetadata,
        observed_at: DateTime<Utc>,
        reason: &str,
    ) -> anyhow::Result<()> {
        let result = (|| {
            let mut writer = self.writer()?;
            writer.record_unavailable(metadata, observed_at, reason)
        })();
        self.live.store(result.is_ok(), Ordering::Release);
        result
    }

    fn record_unavailable_inner(
        &self,
        conn: &mut Connection,
        metadata: &AgentMetadata,
        observed_at: DateTime<Utc>,
        reason: &str,
    ) -> anyhow::Result<()> {
        let tx = conn.transaction()?;
        let mut state = load_projection(&tx, &metadata.agent_id)?.unwrap_or_default();
        // The incarnation the store last observed, which may predate one the
        // metadata names but that was never observed.
        let incarnation = state.incarnation_id.clone();
        if !incarnation.is_empty() && state.lifecycle.as_deref() != Some("unavailable") {
            state.lifecycle_generation += 1;
            let mut event = PendingEvent::new(
                format!(
                    "lifecycle:{incarnation}:{}:unavailable:{reason}",
                    state.lifecycle_generation
                ),
                AgentEventKind::AgentLifecycle,
                observed_at,
            );
            event.lifecycle = Some("unavailable".to_string());
            event.reason = Some(reason.to_string());
            insert_event(&tx, &metadata.agent_id, &incarnation, event)?;
            state.lifecycle = Some("unavailable".to_string());
            save_projection(&tx, &metadata.agent_id, &state)?;
            apply_retention(&tx, self.retention_limit)?;
        }
        tx.commit()?;
        let latest = latest_sequence(&conn)?;
        self.publish_latest_sequence(latest);
        Ok(())
    }

    pub fn read_page(&self, after_sequence: u64, limit: usize) -> anyhow::Result<AgentEventPage> {
        promise::spawn::block_on(self.read_page_async(after_sequence, limit))
    }

    pub(crate) fn find_approval(
        &self,
        request_id: &str,
    ) -> anyhow::Result<Option<AgentApprovalRequest>> {
        let connection = self.connect()?;
        let record = connection
            .query_row(
                "SELECT record_json FROM agent_event_v1
                 WHERE json_extract(record_json, '$.approval.request_id') = ?1
                 ORDER BY sequence DESC LIMIT 1",
                [request_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(record) = record else {
            return Ok(None);
        };
        let event: AgentEvent = serde_json::from_str(&record)?;
        Ok(event.approval)
    }

    pub fn read_page_async(
        &self,
        after_sequence: u64,
        limit: usize,
    ) -> promise::Future<AgentEventPage> {
        self.reader.read_page(after_sequence, limit)
    }

    pub async fn read_page_wait_async(
        &self,
        after_sequence: u64,
        limit: usize,
        wait: Duration,
    ) -> anyhow::Result<AgentEventPage> {
        let deadline = Instant::now() + wait;
        loop {
            // Register before reading SQLite so a commit between the read and
            // the await cannot be missed.
            let changed = self.changed.listen();
            let page = self.read_page_async(after_sequence, limit).await?;
            if wait.is_zero()
                || page.status != AgentEventStatus::Ok
                || !page.events.is_empty()
                || after_sequence < page.latest_sequence
            {
                return Ok(page);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(page);
            }
            let timed_out = smol::future::or(
                async {
                    changed.await;
                    false
                },
                async {
                    smol::Timer::after(remaining).await;
                    true
                },
            )
            .await;
            if timed_out {
                return Ok(page);
            }
        }
    }
}

impl AgentEventStore {
    /// Waits up to `wait` for a turn of exactly this agent incarnation to start
    /// after `after_sequence`.
    /// Waits up to `wait` after `after_sequence` for the agent incarnation to
    /// record input. With `input_sha256`, only input with that hash counts,
    /// from `input_accepted` or `turn_started`; without it, any turn start
    /// counts. With `command`, a recorded slash command also counts under
    /// any hash, since a harness can record a command under another name
    /// than the alias that was typed. Input recorded for `request_id` with
    /// something typed beside it is reported as such.
    #[allow(clippy::too_many_arguments)]
    pub async fn wait_for_input(
        &self,
        request_id: &str,
        agent_id: &str,
        incarnation_id: &str,
        input_sha256: Option<&str>,
        command: bool,
        mut after_sequence: u64,
        wait: Duration,
    ) -> anyhow::Result<InputWait> {
        let deadline = Instant::now() + wait;
        let mut other_input = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let page = self
                .read_page_wait_async(after_sequence, 256, remaining)
                .await?;
            if page.status != AgentEventStatus::Ok {
                return Ok(InputWait::Unobservable);
            }
            for event in &page.events {
                if event.agent_id != agent_id
                    || event.incarnation_id != incarnation_id
                    || !matches!(
                        event.kind,
                        AgentEventKind::TurnStarted | AgentEventKind::InputAccepted
                    )
                {
                    continue;
                }
                if command
                    && event.kind == AgentEventKind::InputAccepted
                    && event.reason.as_deref() == Some("command")
                {
                    return Ok(InputWait::Recorded);
                }
                match input_sha256 {
                    None if event.kind == AgentEventKind::TurnStarted => {
                        return Ok(InputWait::Recorded)
                    }
                    None => {}
                    Some(sha256) if event.input_sha256.as_deref() == Some(sha256) => {
                        return Ok(InputWait::Recorded)
                    }
                    Some(_) if event.request_id.as_deref() == Some(request_id) => {
                        return Ok(InputWait::RecordedWithMore)
                    }
                    Some(_) => other_input = true,
                }
            }
            after_sequence = page.next_after_sequence.unwrap_or(page.latest_sequence);
            if remaining.is_zero() {
                return Ok(InputWait::Pending {
                    after_sequence,
                    other_input,
                });
            }
        }
    }
}

/// The outcome of waiting for an agent to record input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputWait {
    Recorded,
    /// Recorded whole, with a few characters typed beside it.
    RecordedWithMore,
    /// Not recorded yet. `other_input` says whether the agent recorded
    /// different input meanwhile, and the wait can continue after
    /// `after_sequence`.
    Pending {
        after_sequence: u64,
        other_input: bool,
    },
    /// The event stream cannot confirm input.
    Unobservable,
}

fn connect_reader(path: &Path) -> anyhow::Result<Connection> {
    let conn = connect_event_store(path)?;
    conn.pragma_update(None, "query_only", true)?;
    Ok(conn)
}

fn connect_event_store(path: &Path) -> anyhow::Result<Connection> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(2))?;
    // SQLite refuses some lock upgrades at once rather than waiting out the
    // busy timeout, such as switching a new database to WAL while another
    // connection does the same, so the setup is retried while it is busy.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match setup_event_store(&conn) {
            Err(err)
                if Instant::now() < deadline
                    && matches!(
                        err.sqlite_error_code(),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        )
                    ) =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            result => {
                result?;
                return Ok(conn);
            }
        }
    }
}

fn setup_event_store(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_event_v1 (
             sequence INTEGER PRIMARY KEY AUTOINCREMENT,
             event_key TEXT NOT NULL UNIQUE,
             record_json TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS agent_event_projection_v1 (
             agent_id TEXT PRIMARY KEY,
             record_json TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS agent_event_meta_v1 (
             key TEXT PRIMARY KEY,
             value INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS agent_turn_v1 (
             agent_id TEXT NOT NULL,
             turn_id TEXT NOT NULL,
             incarnation_id TEXT NOT NULL,
             closed_sequence INTEGER,
             PRIMARY KEY (agent_id, turn_id)
         );
         CREATE TABLE IF NOT EXISTS agent_pending_input_v1 (
             request_id TEXT PRIMARY KEY,
             agent_id TEXT NOT NULL,
             incarnation_id TEXT NOT NULL,
             input_sha256 TEXT NOT NULL,
             registered_at INTEGER NOT NULL
         );",
    )
}

fn read_page_from_connection(
    conn: &Connection,
    latest_sequence_cache: &AtomicU64,
    after_sequence: u64,
    limit: usize,
) -> anyhow::Result<AgentEventPage> {
    let tx = conn.unchecked_transaction()?;
    let page = read_page_from_snapshot(&tx, latest_sequence_cache, after_sequence, limit)?;
    tx.commit()?;
    Ok(page)
}

fn read_page_from_snapshot(
    conn: &Connection,
    latest_sequence_cache: &AtomicU64,
    after_sequence: u64,
    limit: usize,
) -> anyhow::Result<AgentEventPage> {
    let latest = latest_sequence(conn)?;
    let pruned_through = meta_value(conn, "pruned_through_sequence")?.unwrap_or(0);
    let oldest = conn
        .query_row("SELECT MIN(sequence) FROM agent_event_v1", [], |row| {
            row.get::<_, Option<u64>>(0)
        })?
        .unwrap_or_else(|| latest.saturating_add(1));
    latest_sequence_cache.store(latest, Ordering::Release);
    if after_sequence < pruned_through {
        return Ok(AgentEventPage {
            schema: AGENT_EVENT_SCHEMA.to_string(),
            status: AgentEventStatus::CursorTooOld,
            requested_after_sequence: after_sequence,
            oldest_available_sequence: oldest,
            latest_sequence: latest,
            next_after_sequence: None,
            events: Vec::new(),
            recovery: Some(AgentEventRecovery {
                kind: "catalog_snapshot".to_string(),
                catalog_as_of_sequence: latest,
            }),
        });
    }
    let mut stmt = conn.prepare(
        "SELECT record_json FROM agent_event_v1
         WHERE sequence > ?1 ORDER BY sequence LIMIT ?2",
    )?;
    let events = stmt
        .query_map(
            params![after_sequence, limit.clamp(1, 1000) as u64],
            |row| row.get::<_, String>(0),
        )?
        .map(|json| Ok(serde_json::from_str::<AgentEvent>(&json?)?))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let next = events
        .last()
        .map(|event| event.sequence)
        .unwrap_or(after_sequence);
    Ok(AgentEventPage {
        schema: AGENT_EVENT_SCHEMA.to_string(),
        status: AgentEventStatus::Ok,
        requested_after_sequence: after_sequence,
        oldest_available_sequence: oldest,
        latest_sequence: latest,
        next_after_sequence: Some(next),
        events,
        recovery: None,
    })
}

impl AgentEventWriter {
    /// Records what the agent's session gained since the last observation.
    /// `entered_session_at` is when the agent switched to the session, where
    /// that is known apart from the session's records, as for OpenCode.
    pub(crate) fn observe_agent(
        &mut self,
        metadata: &AgentMetadata,
        runtime: &AgentRuntimeSnapshot,
        entered_session_at: Option<DateTime<Utc>>,
    ) -> anyhow::Result<AgentEventObservation> {
        let _blocking = crate::main_thread_blocking::blocking("writing agent events");
        let result =
            self.store
                .observe_agent_inner(&mut self.conn, metadata, runtime, entered_session_at);
        self.store.live.store(result.is_ok(), Ordering::Release);
        result
    }

    pub(crate) fn record_unavailable(
        &mut self,
        metadata: &AgentMetadata,
        observed_at: DateTime<Utc>,
        reason: &str,
    ) -> anyhow::Result<()> {
        let _blocking = crate::main_thread_blocking::blocking("writing agent events");
        let result =
            self.store
                .record_unavailable_inner(&mut self.conn, metadata, observed_at, reason);
        self.store.live.store(result.is_ok(), Ordering::Release);
        result
    }

    pub(crate) fn observe_codex_app_server_notification(
        &mut self,
        metadata: &AgentMetadata,
        runtime: &AgentRuntimeSnapshot,
        message: &Value,
    ) -> anyhow::Result<()> {
        let _blocking = crate::main_thread_blocking::blocking("writing agent events");
        let result = (|| {
            self.store
                .observe_agent_inner(&mut self.conn, metadata, runtime, None)?;
            self.store.record_codex_app_server_notification_inner(
                &mut self.conn,
                metadata,
                runtime.observed_at,
                message,
            )
        })();
        self.store.live.store(result.is_ok(), Ordering::Release);
        result
    }
}

impl AgentEventWriter {
    /// Records a Claude confirmation menu, read from the agent's pane, as
    /// an approval request in the agent's current turn. The same menu read
    /// again is the same event.
    pub(crate) fn record_claude_menu(
        &mut self,
        metadata: &AgentMetadata,
        shown_at: DateTime<Utc>,
        menu: &crate::claude_menu::ClaudeMenu,
    ) -> anyhow::Result<()> {
        let _blocking = crate::main_thread_blocking::blocking("writing agent events");
        let Some(incarnation) = incarnation_id(metadata) else {
            return Ok(());
        };
        let turn_id =
            match load_projection(&self.conn, &metadata.agent_id)?.and_then(|state| state.cursor) {
                Some(ProviderCursor::Claude(cursor)) => cursor.current_turn_id,
                _ => None,
            };
        let Some(approval) = crate::claude_menu::approval_request(
            menu,
            metadata,
            turn_id.as_deref().unwrap_or_default(),
            shown_at,
        ) else {
            return Ok(());
        };
        let mut event = PendingEvent::new(
            format!("claude-menu:{}", approval.request_id),
            AgentEventKind::ApprovalRequested,
            shown_at,
        );
        event.turn_id = turn_id;
        event.approval = Some(approval);
        let tx = self.conn.transaction()?;
        insert_event(&tx, &metadata.agent_id, &incarnation, event)?;
        tx.commit()?;
        let latest = latest_sequence(&self.conn)?;
        self.store.publish_latest_sequence(latest);
        Ok(())
    }
}

impl AgentEventWriter {
    /// Records a Claude question read from the agent's pane as an approval
    /// request in the agent's open turn, unless that turn already asked it,
    /// from the transcript or an earlier read of the screen.
    pub(crate) fn record_claude_screen_question(
        &mut self,
        metadata: &AgentMetadata,
        shown_at: DateTime<Utc>,
        question: &crate::claude_question_screen::ScreenQuestion,
    ) -> anyhow::Result<()> {
        let _blocking = crate::main_thread_blocking::blocking("writing agent events");
        let Some(incarnation) = incarnation_id(metadata) else {
            return Ok(());
        };
        let Some(mut state) = load_projection(&self.conn, &metadata.agent_id)? else {
            return Ok(());
        };
        let Some(ProviderCursor::Claude(cursor)) = state.cursor.as_mut() else {
            return Ok(());
        };
        let Some(turn_id) = cursor.current_turn_id.clone().filter(|_| cursor.turn_open) else {
            return Ok(());
        };
        let key = crate::claude_question_screen::question_key(&question.question);
        if cursor.asked_questions.contains(&key) {
            return Ok(());
        }
        let Some(approval) =
            crate::claude_question_screen::approval_request(question, metadata, &turn_id, shown_at)
        else {
            return Ok(());
        };
        cursor.asked_questions.push(key);
        let mut event = PendingEvent::new(
            format!("claude-screen-question:{}", approval.request_id),
            AgentEventKind::ApprovalRequested,
            shown_at,
        );
        event.turn_id = Some(turn_id);
        event.approval = Some(approval);
        let tx = self.conn.transaction()?;
        insert_event(&tx, &metadata.agent_id, &incarnation, event)?;
        save_projection(&tx, &metadata.agent_id, &state)?;
        tx.commit()?;
        let latest = latest_sequence(&self.conn)?;
        self.store.publish_latest_sequence(latest);
        Ok(())
    }
}

impl AgentEventWriter {
    /// Records Devin's permission prompt, read from the agent's pane, as an
    /// approval request in the agent's current turn. The same prompt read
    /// again is the same event.
    pub(crate) fn record_devin_prompt(
        &mut self,
        metadata: &AgentMetadata,
        shown_at: DateTime<Utc>,
        prompt: &crate::harness::devin::prompt::DevinPrompt,
    ) -> anyhow::Result<()> {
        let _blocking = crate::main_thread_blocking::blocking("writing agent events");
        let Some(incarnation) = incarnation_id(metadata) else {
            return Ok(());
        };
        let turn_id =
            match load_projection(&self.conn, &metadata.agent_id)?.and_then(|state| state.cursor) {
                Some(ProviderCursor::Devin(cursor)) => cursor.current_turn_id,
                _ => None,
            };
        let Some(approval) = crate::harness::devin::prompt::approval_request(
            prompt,
            metadata,
            turn_id.as_deref().unwrap_or_default(),
            shown_at,
        ) else {
            return Ok(());
        };
        let mut event = PendingEvent::new(
            format!("devin-permission:{}", approval.request_id),
            AgentEventKind::ApprovalRequested,
            shown_at,
        );
        event.turn_id = turn_id;
        event.approval = Some(approval);
        let tx = self.conn.transaction()?;
        insert_event(&tx, &metadata.agent_id, &incarnation, event)?;
        tx.commit()?;
        let latest = latest_sequence(&self.conn)?;
        self.store.publish_latest_sequence(latest);
        Ok(())
    }

    /// Records agy's tool confirmation prompt, read from the agent's pane,
    /// as an approval request in the agent's current turn. The same prompt
    /// read again is the same event.
    pub(crate) fn record_agy_prompt(
        &mut self,
        metadata: &AgentMetadata,
        shown_at: DateTime<Utc>,
        prompt: &crate::harness::agy::prompt::AgyPrompt,
        message: Option<&str>,
    ) -> anyhow::Result<()> {
        let _blocking = crate::main_thread_blocking::blocking("writing agent events");
        let Some(incarnation) = incarnation_id(metadata) else {
            return Ok(());
        };
        let turn_id =
            match load_projection(&self.conn, &metadata.agent_id)?.and_then(|state| state.cursor) {
                Some(ProviderCursor::Agy(cursor)) => cursor.current_turn_id,
                _ => None,
            };
        let Some(approval) = crate::harness::agy::prompt::approval_request(
            prompt,
            message,
            metadata,
            turn_id.as_deref().unwrap_or_default(),
            shown_at,
        ) else {
            return Ok(());
        };
        let mut event = PendingEvent::new(
            format!("agy-permission:{}", approval.request_id),
            AgentEventKind::ApprovalRequested,
            shown_at,
        );
        event.turn_id = turn_id;
        event.approval = Some(approval);
        let tx = self.conn.transaction()?;
        insert_event(&tx, &metadata.agent_id, &incarnation, event)?;
        tx.commit()?;
        let latest = latest_sequence(&self.conn)?;
        self.store.publish_latest_sequence(latest);
        Ok(())
    }
}

impl AgentEventWriter {
    /// Ends the agy turn that ran out of quota, which agy's transcript never
    /// ends: the running turn, if the step that failed came after it started.
    /// A turn already ended, or started since, is left alone.
    pub(crate) fn record_agy_quota(
        &mut self,
        metadata: &AgentMetadata,
        seen_at: DateTime<Utc>,
        failed_step: u64,
        detail: &str,
    ) -> anyhow::Result<()> {
        let _blocking = crate::main_thread_blocking::blocking("writing agent events");
        let (Some(incarnation), Some(mut state)) = (
            incarnation_id(metadata),
            load_projection(&self.conn, &metadata.agent_id)?,
        ) else {
            return Ok(());
        };
        if state.incarnation_id != incarnation {
            return Ok(());
        }
        let Some(ProviderCursor::Agy(cursor)) = state.cursor.as_mut() else {
            return Ok(());
        };
        let Some(turn_id) = cursor.current_turn_id.clone().filter(|turn_id| {
            cursor.turn_open
                && turn_id
                    .rsplit_once(':')
                    .and_then(|(_, step)| step.parse::<u64>().ok())
                    .is_some_and(|started| started < failed_step)
        }) else {
            return Ok(());
        };
        cursor.turn_open = false;
        cursor.background_pending = 0;
        cursor.background_waiting_since = None;
        let key = format!("agy:{turn_id}:quota:{failed_step}");
        let mut final_event =
            PendingEvent::new(format!("{key}:final"), AgentEventKind::TurnFinal, seen_at);
        final_event.turn_id = Some(turn_id.clone());
        final_event.outcome = Some("aborted".to_string());
        final_event.reason = Some("usage_limit".to_string());
        final_event.detail = Some(detail.to_string());
        let mut waiting = PendingEvent::new(
            format!("{key}:state"),
            AgentEventKind::TurnStateChanged,
            seen_at,
        );
        waiting.turn_id = Some(turn_id);
        waiting.turn_state = Some("waiting_on_user".to_string());
        let tx = self.conn.transaction()?;
        for event in [final_event, waiting] {
            insert_event(&tx, &metadata.agent_id, &incarnation, event)?;
        }
        save_projection(&tx, &metadata.agent_id, &state)?;
        tx.commit()?;
        let latest = latest_sequence(&self.conn)?;
        self.store.publish_latest_sequence(latest);
        Ok(())
    }
}

fn provider_runtime_update(events: &[PendingEvent]) -> Option<AgentEventRuntimeUpdate> {
    let mut update = None;
    for event in events {
        let Some(turn_id) = event.turn_id.as_deref() else {
            continue;
        };
        match event.kind {
            AgentEventKind::TurnStarted => {
                update = Some(AgentEventRuntimeUpdate {
                    turn_id: turn_id.to_string(),
                    turn_state: AgentTurnState::WaitingOnAgent,
                    observed_at: event.observed_at,
                    outcome: AgentObservedTurnOutcome::Running,
                    final_message: None,
                });
            }
            AgentEventKind::TurnFinal => {
                update = Some(AgentEventRuntimeUpdate {
                    turn_id: turn_id.to_string(),
                    turn_state: AgentTurnState::WaitingOnUser,
                    observed_at: event.observed_at,
                    outcome: if event.outcome.as_deref() == Some("completed") {
                        AgentObservedTurnOutcome::Completed
                    } else {
                        AgentObservedTurnOutcome::Aborted
                    },
                    final_message: event.text.clone(),
                });
            }
            _ => {}
        }
    }
    update
}

impl AgentEventStore {
    fn record_codex_app_server_notification_inner(
        &self,
        conn: &mut Connection,
        metadata: &AgentMetadata,
        observed_at: DateTime<Utc>,
        message: &Value,
    ) -> anyhow::Result<()> {
        let Some(incarnation) = incarnation_id(metadata) else {
            return Ok(());
        };
        let Some(session) = metadata.codex_app_server.as_ref() else {
            return Ok(());
        };
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return Ok(());
        };
        let params = message.get("params").unwrap_or(&Value::Null);
        if params.get("threadId").and_then(Value::as_str) != Some(session.thread_id.as_str()) {
            return Ok(());
        }

        let mut pending = Vec::new();
        match method {
            "turn/started" => {
                let Some(turn_id) = params.pointer("/turn/id").and_then(Value::as_str) else {
                    return Ok(());
                };
                let timestamp = params
                    .pointer("/turn/startedAt")
                    .and_then(Value::as_i64)
                    .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
                    .unwrap_or(observed_at);
                let key = format!("codex-app-server:{}:{turn_id}", session.thread_id);
                let mut started = PendingEvent::new(
                    format!("{key}:started"),
                    AgentEventKind::TurnStarted,
                    timestamp,
                );
                started.turn_id = Some(turn_id.to_string());
                pending.push(started);
                let mut state = PendingEvent::new(
                    format!("{key}:started-state"),
                    AgentEventKind::TurnStateChanged,
                    timestamp,
                );
                state.turn_id = Some(turn_id.to_string());
                state.turn_state = Some("waiting_on_agent".to_string());
                pending.push(state);
            }
            "item/started" => {
                let item = params.get("item").unwrap_or(&Value::Null);
                if item.get("type").and_then(Value::as_str) != Some("userMessage") {
                    return Ok(());
                }
                let (Some(item_id), Some(content)) = (
                    item.get("id").and_then(Value::as_str),
                    item.get("content").and_then(Value::as_array),
                ) else {
                    return Ok(());
                };
                let text = content
                    .iter()
                    .filter(|input| input.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|input| input.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                if text.trim().is_empty() {
                    return Ok(());
                }
                let turn_id = params
                    .get("turnId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                // The turn's first input started it; Codex records it after
                // the turn's start, and any later one steers it.
                let role = match turn_id.as_deref() {
                    Some(turn_id) if turn_has_input(conn, &metadata.agent_id, turn_id)? => {
                        AgentInputRole::Steer
                    }
                    _ => AgentInputRole::Start,
                };
                pending.push(input_accepted(
                    format!("codex-app-server:{}:{item_id}:input", session.thread_id),
                    observed_at,
                    turn_id,
                    &text,
                    role,
                ));
            }
            "item/completed" => {
                let Some(turn_id) = params.get("turnId").and_then(Value::as_str) else {
                    return Ok(());
                };
                let item = params.get("item").unwrap_or(&Value::Null);
                if item.get("type").and_then(Value::as_str) != Some("agentMessage") {
                    return Ok(());
                }
                let Some(item_id) = item.get("id").and_then(Value::as_str) else {
                    return Ok(());
                };
                let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                else {
                    return Ok(());
                };
                let timestamp = params
                    .get("completedAtMs")
                    .and_then(Value::as_i64)
                    .and_then(DateTime::from_timestamp_millis)
                    .unwrap_or(observed_at);
                let mut event = PendingEvent::new(
                    format!(
                        "codex-app-server:{}:{turn_id}:item:{item_id}:message",
                        session.thread_id
                    ),
                    AgentEventKind::AssistantMessage,
                    timestamp,
                );
                event.turn_id = Some(turn_id.to_string());
                event.text = Some(text.to_string());
                pending.push(event);
            }
            "turn/completed" => {
                let Some(turn_id) = params.pointer("/turn/id").and_then(Value::as_str) else {
                    return Ok(());
                };
                let status = params
                    .pointer("/turn/status")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                let timestamp = params
                    .pointer("/turn/completedAt")
                    .and_then(Value::as_i64)
                    .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
                    .unwrap_or(observed_at);
                let text = params
                    .pointer("/turn/items")
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        items.iter().rev().find(|item| {
                            item.get("type").and_then(Value::as_str) == Some("agentMessage")
                        })
                    })
                    .and_then(|item| item.get("text"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string);
                let key = format!("codex-app-server:{}:{turn_id}", session.thread_id);
                let mut final_event =
                    PendingEvent::new(format!("{key}:final"), AgentEventKind::TurnFinal, timestamp);
                final_event.turn_id = Some(turn_id.to_string());
                final_event.outcome = Some(
                    if status == "completed" {
                        "completed"
                    } else {
                        "aborted"
                    }
                    .to_string(),
                );
                final_event.text = text;
                if status == "failed" {
                    let (reason, detail) = codex_terminal_failure(params.pointer("/turn/error"));
                    final_event.reason = Some(reason.to_string());
                    final_event.detail = Some(detail.to_string());
                }
                pending.push(final_event);
                let mut state = PendingEvent::new(
                    format!("{key}:completed-state"),
                    AgentEventKind::TurnStateChanged,
                    timestamp,
                );
                state.turn_id = Some(turn_id.to_string());
                state.turn_state = Some("waiting_on_user".to_string());
                pending.push(state);
            }
            "item/commandExecution/requestApproval" | "item/tool/requestUserInput" => {
                let Some(approval) = crate::agent_approval::approval_from_event(message, metadata)
                else {
                    return Ok(());
                };
                let mut event = PendingEvent::new(
                    format!(
                        "codex-app-server:{}:approval:{}",
                        session.thread_id, approval.request_id
                    ),
                    AgentEventKind::ApprovalRequested,
                    approval.observed_at,
                );
                event.turn_id = Some(approval.turn_id.clone());
                event.approval = Some(approval);
                pending.push(event);
            }
            _ => return Ok(()),
        }

        let tx = conn.transaction()?;
        for event in pending {
            insert_event(&tx, &metadata.agent_id, &incarnation, event)?;
        }
        apply_retention(&tx, self.retention_limit)?;
        tx.commit()?;
        self.publish_latest_sequence(latest_sequence(conn)?);
        Ok(())
    }
}

fn latest_sequence(conn: &Connection) -> anyhow::Result<u64> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM agent_event_v1",
        [],
        |row| row.get(0),
    )?)
}

fn meta_value(conn: &Connection, key: &str) -> anyhow::Result<Option<u64>> {
    Ok(conn
        .query_row(
            "SELECT value FROM agent_event_meta_v1 WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

fn load_projection(conn: &Connection, agent_id: &str) -> anyhow::Result<Option<ProjectionState>> {
    conn.query_row(
        "SELECT record_json FROM agent_event_projection_v1 WHERE agent_id = ?1",
        params![agent_id],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|json| serde_json::from_str(&json).map_err(anyhow::Error::from))
    .transpose()
}

fn save_projection(
    tx: &Transaction<'_>,
    agent_id: &str,
    state: &ProjectionState,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO agent_event_projection_v1(agent_id, record_json) VALUES (?1, ?2)
         ON CONFLICT(agent_id) DO UPDATE SET record_json = excluded.record_json",
        params![agent_id, serde_json::to_string(state)?],
    )?;
    Ok(())
}

/// How long a request's input may take to be recorded before it can no
/// longer be told from later input.
const PENDING_INPUT_LIMIT: chrono::Duration = chrono::Duration::hours(1);

/// The request whose input the agent incarnation just recorded: the one
/// pending request with this input's hash. Several pending requests with
/// equal input cannot be told apart, so none is named and all are retired;
/// naming the oldest could send one chat's reply to another. Pending input
/// of another incarnation of the agent, or older than `PENDING_INPUT_LIMIT`,
/// is dropped first: it can no longer be this input.
///
/// Without an equal one, it is the one whose whole input this input holds
/// with a few characters more, which somebody typed beside it.
fn bind_pending_input(
    tx: &Transaction<'_>,
    agent_id: &str,
    incarnation_id: &str,
    input_sha256: &str,
    input: Option<&str>,
) -> anyhow::Result<Option<String>> {
    tx.execute(
        "DELETE FROM agent_pending_input_v1
         WHERE agent_id = ?1 AND (incarnation_id != ?2 OR registered_at < ?3)",
        params![
            agent_id,
            incarnation_id,
            (Utc::now() - PENDING_INPUT_LIMIT).timestamp()
        ],
    )?;
    let matching = tx
        .prepare(
            "SELECT request_id FROM agent_pending_input_v1
             WHERE agent_id = ?1 AND incarnation_id = ?2 AND input_sha256 = ?3",
        )?
        .query_map(params![agent_id, incarnation_id, input_sha256], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    tx.execute(
        "DELETE FROM agent_pending_input_v1
         WHERE agent_id = ?1 AND incarnation_id = ?2 AND input_sha256 = ?3",
        params![agent_id, incarnation_id, input_sha256],
    )?;
    let mut texts = PENDING_TEXTS.lock();
    for request_id in &matching {
        texts.remove(request_id);
    }
    if let (true, Some(input)) = (matching.is_empty(), input) {
        let pending = tx
            .prepare(
                "SELECT request_id FROM agent_pending_input_v1
                 WHERE agent_id = ?1 AND incarnation_id = ?2",
            )?
            .query_map(params![agent_id, incarnation_id], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut held = pending.iter().filter(|request_id| {
            texts
                .get(*request_id)
                .is_some_and(|(_, text)| holds_with_little_more(input, text))
        });
        let (Some(request_id), None) = (held.next(), held.next()) else {
            return Ok(None);
        };
        tx.execute(
            "DELETE FROM agent_pending_input_v1 WHERE request_id = ?1",
            params![request_id],
        )?;
        texts.remove(request_id);
        return Ok(Some(request_id.clone()));
    }
    Ok(match matching.as_slice() {
        [request_id] => Some(request_id.clone()),
        _ => None,
    })
}

/// The inputs of the requests pending in this process. Without its text, as
/// after a restart, a request is only matched by its hash.
static PENDING_TEXTS: parking_lot::Mutex<BTreeMap<String, (Instant, String)>> =
    parking_lot::Mutex::new(BTreeMap::new());

/// How many characters somebody can have typed beside a message, and how
/// many times as long the message must be: a short one can be part of input
/// that has nothing to do with it.
const MOST_TYPED_BESIDE: usize = 32;
const MESSAGE_PER_TYPED: usize = 4;

/// Whether `input` is all of `message` with a few characters more.
fn holds_with_little_more(input: &str, message: &str) -> bool {
    let input = crate::agent::comparable_message(input);
    let message = crate::agent::comparable_message(message);
    let length = message.chars().count();
    let more = input.chars().count().saturating_sub(length);
    more > 0
        && more <= MOST_TYPED_BESIDE
        && more * MESSAGE_PER_TYPED <= length
        && input.contains(&message)
}

/// Whether an input was already recorded for the agent's turn, among its
/// recent events.
fn turn_has_input(conn: &Connection, agent_id: &str, turn_id: &str) -> anyhow::Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_event_v1
         WHERE sequence > (SELECT COALESCE(MAX(sequence), 0) - 5000 FROM agent_event_v1)
           AND json_extract(record_json, '$.kind') = 'input_accepted'
           AND json_extract(record_json, '$.agent_id') = ?1
           AND json_extract(record_json, '$.turn_id') = ?2)",
        params![agent_id, turn_id],
        |row| row.get(0),
    )?)
}

/// Inserts an event, keeping every turn to exactly one end: a turn still
/// open when its agent incarnation becomes unavailable ends there, and a
/// later start or end for a turn that has ended is dropped.
fn insert_event(
    tx: &Transaction<'_>,
    agent_id: &str,
    incarnation_id: &str,
    pending: PendingEvent,
) -> anyhow::Result<()> {
    let turn_id = pending.turn_id.clone();
    match (&pending.kind, turn_id.as_deref()) {
        (AgentEventKind::AgentLifecycle, _)
            if pending.lifecycle.as_deref() == Some("unavailable") =>
        {
            end_open_turns(tx, agent_id, incarnation_id, &pending)?;
        }
        // A provider can report a turn's end twice, and a later process that
        // follows the same session can report a turn cut off with its
        // predecessor as open again or as ended.
        (AgentEventKind::TurnStarted | AgentEventKind::TurnFinal, Some(turn_id)) => {
            if turn_closed(tx, agent_id, turn_id)? {
                return Ok(());
            }
        }
        _ => {}
    }
    let kind = pending.kind.clone();
    let Some(sequence) = write_event(tx, agent_id, incarnation_id, pending)? else {
        return Ok(());
    };
    match (kind, turn_id) {
        (AgentEventKind::TurnStarted, Some(turn_id)) => {
            tx.execute(
                "INSERT OR IGNORE INTO agent_turn_v1 (agent_id, turn_id, incarnation_id)
                 VALUES (?1, ?2, ?3)",
                params![agent_id, turn_id, incarnation_id],
            )?;
        }
        (AgentEventKind::TurnFinal, Some(turn_id)) => {
            close_turn(tx, agent_id, incarnation_id, &turn_id, sequence)?;
        }
        _ => {}
    }
    Ok(())
}

/// How many ended turns are remembered per agent, to drop a repeated end.
const ENDED_TURNS_KEPT: usize = 100;

/// Records that the turn ended with the event at `sequence`, forgetting the agent's oldest
/// ended turns beyond `ENDED_TURNS_KEPT`. Open turns are kept until they end.
fn close_turn(
    tx: &Transaction<'_>,
    agent_id: &str,
    incarnation_id: &str,
    turn_id: &str,
    sequence: u64,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO agent_turn_v1 (agent_id, turn_id, incarnation_id, closed_sequence)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (agent_id, turn_id) DO UPDATE SET closed_sequence = ?4",
        params![agent_id, turn_id, incarnation_id, sequence],
    )?;
    tx.execute(
        "DELETE FROM agent_turn_v1 WHERE agent_id = ?1 AND closed_sequence < (
             SELECT closed_sequence FROM agent_turn_v1
             WHERE agent_id = ?1 AND closed_sequence IS NOT NULL
             ORDER BY closed_sequence DESC LIMIT 1 OFFSET ?2)",
        params![agent_id, ENDED_TURNS_KEPT - 1],
    )?;
    Ok(())
}

/// Ends the turns still open in an agent incarnation that is becoming
/// unavailable, whether its process exited, another process replaced it,
/// the mux restarted, or it stopped being registered: an aborted
/// `turn_final` with reason `ended_with_agent` and a detail saying why.
fn end_open_turns(
    tx: &Transaction<'_>,
    agent_id: &str,
    incarnation_id: &str,
    unavailable: &PendingEvent,
) -> anyhow::Result<()> {
    let open = tx
        .prepare(
            "SELECT turn_id FROM agent_turn_v1
             WHERE agent_id = ?1 AND incarnation_id = ?2 AND closed_sequence IS NULL",
        )?
        .query_map(params![agent_id, incarnation_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for turn_id in open {
        let mut event = PendingEvent::new(
            format!("turn:{turn_id}:ended-with-agent"),
            AgentEventKind::TurnFinal,
            unavailable.observed_at,
        );
        event.turn_id = Some(turn_id.clone());
        event.outcome = Some("aborted".to_string());
        event.reason = Some("ended_with_agent".to_string());
        event.detail = Some(
            match unavailable.reason.as_deref() {
                Some("mux_restarted") => "Wakterm's mux server restarted.",
                Some("process_exited") => "The agent's process exited.",
                Some("incarnation_replaced") => "Another process took over the agent.",
                Some("metadata_cleared") => "The agent stopped being registered.",
                _ => "The agent became unavailable.",
            }
            .to_string(),
        );
        let sequence = write_event(tx, agent_id, incarnation_id, event)?.unwrap_or_default();
        close_turn(tx, agent_id, incarnation_id, &turn_id, sequence)?;
    }
    Ok(())
}

/// Whether the agent's turn has ended.
fn turn_closed(tx: &Transaction<'_>, agent_id: &str, turn_id: &str) -> anyhow::Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_turn_v1
         WHERE agent_id = ?1 AND turn_id = ?2 AND closed_sequence IS NOT NULL)",
        params![agent_id, turn_id],
        |row| row.get(0),
    )?)
}

/// Writes an event unless one with its key was written before, returning
/// its sequence when it was written.
fn write_event(
    tx: &Transaction<'_>,
    agent_id: &str,
    incarnation_id: &str,
    pending: PendingEvent,
) -> anyhow::Result<Option<u64>> {
    let event_key = format!("{agent_id}\0{incarnation_id}\0{}", pending.source_key);
    let event_id = format!("{:x}", Sha256::digest(event_key.as_bytes()));
    let mut event = AgentEvent {
        sequence: 0,
        event_id,
        kind: pending.kind,
        agent_id: agent_id.to_string(),
        incarnation_id: incarnation_id.to_string(),
        observed_at: pending.observed_at,
        turn_id: pending.turn_id,
        lifecycle: pending.lifecycle,
        reason: pending.reason,
        turn_state: pending.turn_state,
        text: pending.text,
        outcome: pending.outcome,
        recoverable: pending.recoverable,
        detail: pending.detail,
        approval: pending.approval,
        input_sha256: pending.input_sha256,
        request_id: None,
        input_role: pending.input_role,
    };
    let input_text = pending.input_text;
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO agent_event_v1(event_key, record_json) VALUES (?1, ?2)",
        params![event_key, serde_json::to_string(&event)?],
    )?;
    if inserted == 1 {
        event.sequence = tx.last_insert_rowid() as u64;
        if event.kind == AgentEventKind::InputAccepted {
            if let Some(sha256) = event.input_sha256.as_deref() {
                event.request_id = bind_pending_input(
                    tx,
                    agent_id,
                    incarnation_id,
                    sha256,
                    input_text.as_deref(),
                )?;
            }
        }
        tx.execute(
            "UPDATE agent_event_v1 SET record_json = ?2 WHERE sequence = ?1",
            params![event.sequence, serde_json::to_string(&event)?],
        )?;
    }
    Ok((inserted == 1).then_some(event.sequence))
}

/// Deletes events more than `retention_limit` sequences behind the newest.
/// Sequences can have gaps, so this can keep fewer events than the limit.
/// Counting them instead would read the whole index at every write.
fn apply_retention(tx: &Transaction<'_>, retention_limit: usize) -> anyhow::Result<()> {
    let cutoff = latest_sequence(tx)?.saturating_sub(retention_limit as u64);
    let removed = tx.execute(
        "DELETE FROM agent_event_v1 WHERE sequence <= ?1",
        params![cutoff],
    )?;
    if removed == 0 {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO agent_event_meta_v1(key, value)
         VALUES ('pruned_through_sequence', ?1)
         ON CONFLICT(key) DO UPDATE SET value = MAX(value, excluded.value)",
        params![cutoff],
    )?;
    Ok(())
}

fn codex_terminal_failure(error: Option<&Value>) -> (&'static str, &'static str) {
    let info = error.and_then(|error| error.get("codexErrorInfo"));
    // Structured variants with fields serialize as a one-key object. Only
    // classify known codes; never forward raw messages or diagnostic payloads.
    let code = info.and_then(|info| {
        info.as_str().or_else(|| {
            info.as_object()
                .filter(|object| object.len() == 1)
                .and_then(|object| object.keys().next().map(String::as_str))
        })
    });
    match code {
        Some("cyberPolicy" | "misalignmentPolicyViolation") => (
            "policy_blocked",
            "Codex could not complete this turn because the provider blocked the response under its content policy.",
        ),
        Some("contextWindowExceeded") => (
            "context_limit",
            "Codex could not complete this turn because the conversation exceeded the context limit.",
        ),
        Some("sessionBudgetExceeded" | "usageLimitExceeded") => (
            "usage_limit",
            "Codex could not complete this turn because a session budget or usage limit was reached.",
        ),
        Some("rateLimitExceeded") => (
            "rate_limited",
            "Codex could not complete this turn because the provider rate limit was reached.",
        ),
        Some("serverOverloaded") => (
            "model_at_capacity",
            "Selected model is at capacity. Please try a different model.",
        ),
        Some("httpConnectionFailed" | "responseStreamConnectionFailed"
            | "internalServerError" | "responseStreamDisconnected" | "responseTooManyFailedAttempts") => (
            "provider_unavailable",
            "Codex could not complete this turn because the provider service or connection failed.",
        ),
        Some("unauthorized") => (
            "authentication_failed",
            "Codex could not complete this turn because the provider rejected authentication.",
        ),
        Some("badRequest") => (
            "invalid_request",
            "Codex could not complete this turn because the provider rejected the request.",
        ),
        Some("sandboxError") => (
            "sandbox_error",
            "Codex could not complete this turn because its execution sandbox failed.",
        ),
        _ => (
            "provider_error",
            "Codex could not complete this turn because of a provider error.",
        ),
    }
}

/// An `input_accepted` event for input the provider recorded. `queued`
/// marks input waiting in the provider's queue for the running turn.
pub(crate) fn input_accepted(
    source_key: String,
    observed_at: DateTime<Utc>,
    turn_id: Option<String>,
    input: &str,
    role: AgentInputRole,
) -> PendingEvent {
    let mut event = PendingEvent::new(source_key, AgentEventKind::InputAccepted, observed_at);
    event.turn_id = turn_id;
    event.input_sha256 = Some(crate::agent::message_sha256(input));
    event.input_text = Some(input.to_string());
    event.reason = (role == AgentInputRole::Queued).then(|| "queued".to_string());
    event.input_role = Some(role);
    event
}

pub(crate) fn observer_failure(
    source_key: String,
    observed_at: DateTime<Utc>,
    turn_id: Option<String>,
    detail: &str,
) -> PendingEvent {
    let mut event = PendingEvent::new(source_key, AgentEventKind::ObserverFailure, observed_at);
    event.turn_id = turn_id;
    event.recoverable = Some(true);
    event.detail = Some(detail.to_string());
    event
}

struct ProjectedEvents {
    cursor: ProviderCursor,
    events: Vec<PendingEvent>,
}

fn project_provider_events(
    harness: &AgentHarness,
    session_path: &str,
    cursor: Option<ProviderCursor>,
    metadata: &AgentMetadata,
    entered_session_at: Option<DateTime<Utc>>,
    reports: &crate::agent::PaneReports,
) -> anyhow::Result<ProjectedEvents> {
    match harness {
        AgentHarness::Agy => {
            #[cfg(target_os = "linux")]
            let started = crate::agent::linux_process_started_at(
                metadata.adopted_pid,
                metadata.adopted_start_time,
            );
            #[cfg(not(target_os = "linux"))]
            let started = None;
            project_agy(Path::new(session_path), cursor, started)
        }
        AgentHarness::Codex => project_codex(Path::new(session_path), cursor),
        AgentHarness::Claude => project_claude(Path::new(session_path), cursor, metadata),
        AgentHarness::Gemini => project_gemini(Path::new(session_path), cursor),
        AgentHarness::Opencode | AgentHarness::Zcode => {
            project_opencode(session_path, cursor, entered_session_at)
        }
        AgentHarness::Devin => {
            let failures = crate::harness::devin::parse_session_url(session_path)
                .map(|(db_path, _)| {
                    crate::harness::devin::turn_failures(
                        &db_path,
                        metadata.adopted_pid,
                        metadata.adopted_start_time,
                    )
                })
                .unwrap_or_default();
            project_devin(session_path, cursor, &failures)
        }
        AgentHarness::Muse => project_muse(Path::new(session_path), cursor, metadata),
        AgentHarness::Grok => {
            let cursor = match cursor {
                Some(ProviderCursor::Grok(cursor)) => Some(cursor),
                _ => None,
            };
            let started =
                crate::agent::process_started_at(metadata.adopted_pid, metadata.adopted_start_time);
            let (cursor, events) =
                crate::harness::grok::project(session_path, cursor, entered_session_at, started)?;
            Ok(ProjectedEvents {
                cursor: ProviderCursor::Grok(cursor),
                events,
            })
        }
        AgentHarness::Qwen => {
            let cursor = match cursor {
                Some(ProviderCursor::Qwen(cursor)) => Some(cursor),
                _ => None,
            };
            let started =
                crate::agent::process_started_at(metadata.adopted_pid, metadata.adopted_start_time);
            let (cursor, events) = crate::harness::qwen::project(
                session_path,
                cursor,
                entered_session_at,
                started,
                reports,
            )?;
            Ok(ProjectedEvents {
                cursor: ProviderCursor::Qwen(cursor),
                events,
            })
        }
        AgentHarness::Pi => {
            let cursor = match cursor {
                Some(ProviderCursor::Pi(cursor)) => Some(cursor),
                _ => None,
            };
            let started =
                crate::agent::process_started_at(metadata.adopted_pid, metadata.adopted_start_time);
            let (cursor, events) = crate::harness::pi::project(
                session_path,
                cursor,
                entered_session_at,
                started,
                reports,
            )?;
            Ok(ProjectedEvents {
                cursor: ProviderCursor::Pi(cursor),
                events,
            })
        }
        AgentHarness::Endchat => bail!("endchat has no provider event projection yet"),
        AgentHarness::Unknown => bail!("unknown harness has no provider event projection"),
    }
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn checkpoint_sha256(path: &Path, offset: u64) -> anyhow::Result<String> {
    let mut file = fs::File::open(path)?;
    let start = offset.saturating_sub(CHECKPOINT_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; (offset - start) as usize];
    file.read_exact(&mut bytes)?;
    Ok(digest(&bytes))
}

fn jsonl_source_id(path: &Path, provider: &str) -> anyhow::Result<String> {
    let reader = BufReader::new(fs::File::open(path)?);
    for line in reader.lines().take(32) {
        let record: Value = match serde_json::from_str(&line?) {
            Ok(record) => record,
            Err(_) => continue,
        };
        let id = match provider {
            "codex" => record
                .get("payload")
                .and_then(|payload| payload.get("id").or_else(|| payload.get("session_id")))
                .and_then(Value::as_str),
            "claude" => record.get("sessionId").and_then(Value::as_str),
            _ => None,
        };
        if let Some(id) = id.filter(|id| !id.is_empty()) {
            return Ok(id.to_string());
        }
    }
    bail!("{provider} session lacks an exact provider session id")
}

/// Closes an open Claude turn that Claude reports idle without a reply,
/// such as input it displayed without working on it.
fn close_unanswered_claude_turn(
    cursor: &mut ProviderCursor,
    metadata: &AgentMetadata,
    runtime: &AgentRuntimeSnapshot,
    path: &Path,
) -> Option<Vec<PendingEvent>> {
    let ProviderCursor::Claude(cursor) = cursor else {
        return None;
    };
    if !cursor.turn_open || runtime.turn_phase.as_deref() != Some("idle") {
        return None;
    }
    if !crate::agent::claude_idle_settled(path, crate::agent::claude_status_changed_at(metadata)) {
        return None;
    }
    // Claude can report idle before its transcript has the turn's reply,
    // which it may write many minutes later. A turn whose transcript ends
    // at a tool call or its result is still owed that reply, unless Claude
    // recorded a provider error that stopped it.
    if cursor.owes_reply && cursor.turn_error.is_none() && !cursor.turn_refused {
        return None;
    }
    let turn_id = cursor.current_turn_id.clone()?;
    let key = format!("claude:{}:{turn_id}:no-reply", cursor.source_id);
    Some(end_claude_turn(
        cursor,
        &key,
        runtime.observed_at,
        false,
        "Claude went idle without replying.",
    ))
}

/// A cursor before a session's first record, with no turn running.
fn start_of_jsonl_cursor(path: &Path, source_id: String) -> anyhow::Result<JsonlCursor> {
    Ok(JsonlCursor {
        source_id,
        offset: 0,
        checkpoint_sha256: checkpoint_sha256(path, 0)?,
        current_turn_id: None,
        last_assistant_text: None,
        turn_open: false,
        pending_turn_start: None,
        current_prompt_id: None,
        turn_before_gap: None,
        turn_error: None,
        turn_command: false,
        turn_around_command: None,
        command_output_id: None,
        turn_refused: false,
        armed_at: None,
        last_record_at: None,
        steer_runs: Vec::new(),
        queued_steers: Vec::new(),
        asked_questions: Vec::new(),
        owes_reply: false,
        background_pending: 0,
        background_waiting_since: None,
    })
}

fn initial_jsonl_cursor(
    path: &Path,
    provider: &str,
    source_id: String,
) -> anyhow::Result<JsonlCursor> {
    let offset = complete_jsonl_tail(path)?;
    let (current_turn_id, current_prompt_id, agy) = latest_jsonl_turn(path, provider, &source_id)?;
    let turn_open = agy.open;
    Ok(JsonlCursor {
        source_id,
        offset,
        checkpoint_sha256: checkpoint_sha256(path, offset)?,
        current_turn_id,
        last_assistant_text: None,
        turn_open,
        pending_turn_start: None,
        current_prompt_id,
        turn_before_gap: None,
        turn_error: None,
        turn_command: false,
        turn_around_command: None,
        command_output_id: None,
        turn_refused: false,
        armed_at: None,
        last_record_at: None,
        steer_runs: Vec::new(),
        queued_steers: Vec::new(),
        asked_questions: Vec::new(),
        owes_reply: false,
        background_pending: agy.pending,
        background_waiting_since: agy.waiting_since,
    })
}

fn complete_jsonl_tail(path: &Path) -> anyhow::Result<u64> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(0);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut byte = [0];
    file.read_exact(&mut byte)?;
    if byte[0] == b'\n' {
        Ok(len)
    } else {
        let mut reader = BufReader::new(fs::File::open(path)?);
        let mut offset = 0;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)?;
            if read == 0 || !line.ends_with(b"\n") {
                return Ok(offset);
            }
            offset += read as u64;
        }
    }
}

/// The latest turn ID in a provider session, with Claude's `promptId` for it,
/// and for agy the state of that turn: whether it is still open and waits
/// on background tasks.
fn latest_jsonl_turn(
    path: &Path,
    provider: &str,
    source_id: &str,
) -> anyhow::Result<(
    Option<String>,
    Option<String>,
    crate::harness::agy::TurnTracker,
)> {
    let reader = BufReader::new(fs::File::open(path)?);
    let mut current = None;
    let mut prompt_id = None;
    let mut claude_open = false;
    let mut agy = crate::harness::agy::TurnTracker::default();
    for line in reader.lines() {
        let record: Value = match serde_json::from_str(&line?) {
            Ok(record) => record,
            Err(_) => continue,
        };
        match provider {
            "codex" => {
                if let Some(turn_id) = codex_turn_id(&record) {
                    current = Some(turn_id.to_string());
                }
            }
            "claude" => match claude_user_record(&record, claude_open) {
                ClaudeUserRecord::StartsTurn => {
                    claude_open = true;
                    current = record
                        .get("uuid")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    prompt_id = record
                        .get("promptId")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                ClaudeUserRecord::Interrupts => claude_open = false,
                ClaudeUserRecord::Continues => {
                    if claude_reply_ends_turn(&record) {
                        claude_open = false;
                    }
                }
            },
            "agy" => match agy.step(&record) {
                crate::harness::agy::TurnStep::StartedByUser
                | crate::harness::agy::TurnStep::StartedBySystem => {
                    current = crate::harness::agy::turn_id(source_id, &record);
                }
                _ => {}
            },
            _ => {}
        }
    }
    // A wait for a background task's notice that has run out has ended.
    agy.expire(crate::harness::agy::now());
    Ok((current, prompt_id, agy))
}

/// When a new session file is armed at its end because the previous file
/// reported no record time, how long before that moment a record in it may
/// be timestamped and still count as new: a provider stamps a record before
/// it writes it.
const COPIED_HISTORY_SLACK: chrono::Duration = chrono::Duration::seconds(2);

fn read_new_jsonl(
    path: &Path,
    cursor: &mut JsonlCursor,
    mut visit: impl FnMut(u64, &Value, &mut JsonlCursor) -> anyhow::Result<Vec<PendingEvent>>,
) -> anyhow::Result<Vec<PendingEvent>> {
    let len = fs::metadata(path)?.len();
    if cursor.offset > len || checkpoint_sha256(path, cursor.offset)? != cursor.checkpoint_sha256 {
        bail!("provider session was truncated or rewritten at the durable cursor")
    }
    let mut reader = BufReader::new(fs::File::open(path)?);
    reader.seek(SeekFrom::Start(cursor.offset))?;
    let mut events = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let start = cursor.offset;
        let read = reader
            .by_ref()
            .take(MAX_PROVIDER_RECORD_BYTES + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if read as u64 > MAX_PROVIDER_RECORD_BYTES {
            let mut consumed = read as u64;
            let mut complete = line.ends_with(b"\n");
            // Drain the rest without accumulating an unbounded provider record.
            // An incomplete tail remains at `start` until its newline arrives.
            while !complete {
                line.clear();
                let read = reader
                    .by_ref()
                    .take(64 * 1024)
                    .read_until(b'\n', &mut line)?;
                if read == 0 {
                    break;
                }
                consumed += read as u64;
                complete = line.ends_with(b"\n");
            }
            if !complete {
                break;
            }
            cursor.offset += consumed;
            // The skipped record might contain a new turn or an assistant
            // message. Require fresh identity instead of reusing stale context.
            cursor.suspend_turn_at_gap();
            events.push(observer_failure(
                format!("{}:{start}:oversized-record", cursor.source_id),
                Utc::now(),
                None,
                &format!("provider record at byte {start} exceeds the {MAX_PROVIDER_RECORD_BYTES}-byte bound; skipped {consumed} bytes and resumed at the next record; turn attribution was cleared"),
            ));
            continue;
        }
        if !line.ends_with(b"\n") {
            break;
        }
        cursor.offset += read as u64;
        let record: Value = match serde_json::from_slice(&line) {
            Ok(record) => record,
            Err(err) => {
                // A complete line never becomes valid later, for example when
                // a write cut short by a full disk ran into the next record.
                // Skip it like an oversized record rather than retrying it on
                // every observation.
                cursor.suspend_turn_at_gap();
                events.push(observer_failure(
                    format!("{}:{start}:invalid-record", cursor.source_id),
                    Utc::now(),
                    None,
                    &format!("provider record at byte {start} is not valid JSON ({err}); skipped {read} bytes and resumed at the next record; turn attribution was cleared"),
                ));
                continue;
            }
        };
        let visited = visit(start, &record, cursor)?;
        let at = record_time(&record);
        let recorded_earlier = cursor
            .armed_at
            .zip(at)
            .is_some_and(|(armed_at, at)| at <= armed_at);
        if !recorded_earlier {
            events.extend(visited);
        }
        if let Some(at) = at {
            cursor.last_record_at = Some(cursor.last_record_at.map_or(at, |last| last.max(at)));
        }
    }
    cursor.checkpoint_sha256 = checkpoint_sha256(path, cursor.offset)?;
    Ok(events)
}

pub(crate) fn event_time(record: &Value) -> DateTime<Utc> {
    record_time(record).unwrap_or_else(Utc::now)
}

/// The time a provider record says it was written, if it says.
fn record_time(record: &Value) -> Option<DateTime<Utc>> {
    record
        .get("timestamp")
        .or_else(|| record.get("created_at"))
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

fn codex_turn_id(record: &Value) -> Option<&str> {
    let payload = record.get("payload")?;
    payload
        .get("turn_id")
        .or_else(|| {
            payload
                .get("internal_chat_message_metadata_passthrough")
                .and_then(|metadata| metadata.get("turn_id"))
        })
        .and_then(Value::as_str)
}

fn codex_message_text(payload: &Value) -> Option<String> {
    let parts = payload
        .get("content")?
        .as_array()?
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("output_text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn project_codex(path: &Path, cursor: Option<ProviderCursor>) -> anyhow::Result<ProjectedEvents> {
    let source_id = jsonl_source_id(path, "codex")?;
    let mut cursor = match cursor {
        Some(ProviderCursor::Codex(cursor)) if cursor.source_id == source_id => cursor,
        Some(previous) => {
            return continue_after_reset(
                reset_jsonl_projection(path, "codex", source_id, jsonl_cursor(&previous))?,
                |cursor| project_codex(path, Some(cursor)),
            );
        }
        None => {
            return Ok(ProjectedEvents {
                cursor: ProviderCursor::Codex(initial_jsonl_cursor(path, "codex", source_id)?),
                events: Vec::new(),
            })
        }
    };
    let events = match read_new_jsonl(path, &mut cursor, |offset, record, cursor| {
        let mut events = Vec::new();
        let timestamp = event_time(record);
        let record_key = record
            .get("ordinal")
            .and_then(Value::as_u64)
            .map(|ordinal| format!("codex:{}:{ordinal}", cursor.source_id))
            .unwrap_or_else(|| {
                format!(
                    "codex:{}:{offset}:{}",
                    cursor.source_id,
                    digest(record.to_string().as_bytes())
                )
            });
        let turn_id = codex_turn_id(record).map(str::to_string);
        if let Some(turn_id) = turn_id.as_ref() {
            cursor.current_turn_id = Some(turn_id.clone());
        }
        match record.get("type").and_then(Value::as_str) {
            Some("event_msg") => {
                let payload = record.get("payload").unwrap_or(&Value::Null);
                match payload.get("type").and_then(Value::as_str) {
                    Some("task_started") => {
                        let Some(turn_id) = turn_id else {
                            return Ok(vec![observer_failure(
                                format!("{record_key}:missing-turn"),
                                timestamp,
                                None,
                                "Codex task_started lacks an exact provider turn id",
                            )]);
                        };
                        cursor.last_assistant_text = None;
                        // A previous turn that never recorded input starts now.
                        if let Some(pending) = cursor.pending_turn_start.take() {
                            events.extend(pending.events(None));
                        }
                        cursor.pending_turn_start = Some(PendingTurnStart {
                            record_key: record_key.clone(),
                            turn_id,
                            observed_at: timestamp,
                        });
                    }
                    Some("task_complete") | Some("turn_aborted") => {
                        let Some(turn_id) = turn_id.or_else(|| cursor.current_turn_id.clone())
                        else {
                            return Ok(vec![observer_failure(
                                format!("{record_key}:missing-turn"),
                                timestamp,
                                None,
                                "Codex terminal event lacks an exact provider turn id",
                            )]);
                        };
                        if let Some(pending) = cursor
                            .pending_turn_start
                            .take_if(|pending| pending.turn_id == turn_id)
                        {
                            events.extend(pending.events(None));
                        }
                        let completed =
                            payload.get("type").and_then(Value::as_str) == Some("task_complete");
                        let text = payload
                            .get("last_agent_message")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .map(str::to_string)
                            .or_else(|| cursor.last_assistant_text.clone());
                        let mut final_event = PendingEvent::new(
                            format!("{record_key}:final"),
                            AgentEventKind::TurnFinal,
                            timestamp,
                        );
                        final_event.turn_id = Some(turn_id.clone());
                        final_event.outcome =
                            Some(if completed { "completed" } else { "aborted" }.to_string());
                        final_event.text = text;
                        events.push(final_event);
                        let mut state = PendingEvent::new(
                            format!("{record_key}:state"),
                            AgentEventKind::TurnStateChanged,
                            timestamp,
                        );
                        state.turn_id = Some(turn_id);
                        state.turn_state = Some("waiting_on_user".to_string());
                        events.push(state);
                    }
                    _ => {}
                }
            }
            Some("response_item") => {
                let payload = record.get("payload").unwrap_or(&Value::Null);
                if payload.get("type").and_then(Value::as_str) == Some("message")
                    && payload.get("role").and_then(Value::as_str) == Some("user")
                    && !crate::agent::codex_response_message_is_synthetic_context(payload)
                {
                    if let Some(message) = crate::agent::codex_response_message_text(payload) {
                        let sha256 = crate::agent::message_sha256(&message);
                        // The turn's first input starts it; later input steers it.
                        let (input_turn, role) = match cursor.pending_turn_start.take() {
                            Some(pending) => {
                                let turn_id = pending.turn_id.clone();
                                events.extend(pending.events(Some(sha256)));
                                (Some(turn_id), AgentInputRole::Start)
                            }
                            None => (
                                turn_id.clone().or_else(|| cursor.current_turn_id.clone()),
                                AgentInputRole::Steer,
                            ),
                        };
                        events.push(input_accepted(
                            format!("{record_key}:input"),
                            timestamp,
                            input_turn,
                            &message,
                            role,
                        ));
                    }
                }
                if payload.get("type").and_then(Value::as_str) == Some("message")
                    && payload.get("role").and_then(Value::as_str) == Some("assistant")
                {
                    if let Some(text) = codex_message_text(payload) {
                        let Some(turn_id) = turn_id.or_else(|| cursor.current_turn_id.clone())
                        else {
                            return Ok(vec![observer_failure(
                                format!("{record_key}:missing-turn"),
                                timestamp,
                                None,
                                "Codex assistant message lacks an exact provider turn id",
                            )]);
                        };
                        if let Some(pending) = cursor
                            .pending_turn_start
                            .take_if(|pending| pending.turn_id == turn_id)
                        {
                            events.extend(pending.events(None));
                        }
                        cursor.last_assistant_text = Some(text.clone());
                        let mut message = PendingEvent::new(
                            format!("{record_key}:message"),
                            AgentEventKind::AssistantMessage,
                            timestamp,
                        );
                        message.turn_id = Some(turn_id);
                        message.text = Some(text);
                        events.push(message);
                    }
                }
            }
            _ => {}
        }
        Ok(events)
    }) {
        Ok(events) => events,
        Err(err) if err.to_string().contains("truncated or rewritten") => {
            return reset_jsonl_projection(path, "codex", source_id, None);
        }
        Err(err) => return Err(err),
    };
    Ok(ProjectedEvents {
        cursor: ProviderCursor::Codex(cursor),
        events,
    })
}

fn claude_human_user(record: &Value) -> bool {
    if record.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    // Claude records the summary that replaces a compacted conversation as
    // a user message. It continues the running turn, under its prompt id.
    if record.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let Some(content) = record
        .get("message")
        .and_then(|message| message.get("content"))
    else {
        return true;
    };
    !content.as_array().is_some_and(|blocks| {
        !blocks.is_empty()
            && blocks
                .iter()
                .all(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
    })
}

/// What a Claude user record does to the turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClaudeUserRecord {
    StartsTurn,
    /// The user interrupted the running turn.
    Interrupts,
    /// A tool result, a local command's output, or a note Claude adds to
    /// the running turn.
    Continues,
}

/// The text of a record that holds a slash command or its output, which
/// Claude writes as a user record or as a `local_command` one.
fn claude_command_record_text(record: &Value) -> Option<String> {
    match record.get("type").and_then(Value::as_str)? {
        "system" if is_claude_local_command(record) => {
            Some(record.get("content")?.as_str()?.to_string())
        }
        "user" => crate::agent::claude_user_text(record),
        _ => None,
    }
}

/// Whether a record is one of those Claude keeps out of the conversation for
/// a local command, some of which can run during a turn.
fn is_claude_local_command(record: &Value) -> bool {
    record.get("type").and_then(Value::as_str) == Some("system")
        && record.get("subtype").and_then(Value::as_str) == Some("local_command")
}

/// The output a record holds of a local command, which Claude records
/// instead of replying: without its tags and terminal escape sequences, and
/// empty for a command that printed nothing.
fn claude_local_command_output(record: &Value) -> Option<String> {
    let text = claude_command_record_text(record)?;
    let mut rest = text.as_str();
    let mut output = Vec::new();
    while let Some((tag, after)) = ["local-command-stdout", "local-command-stderr"]
        .iter()
        .find_map(|tag| Some((tag, rest.strip_prefix(&format!("<{tag}>"))?)))
    {
        let (printed, after) = after
            .split_once(&format!("</{tag}>"))
            .unwrap_or((after, ""));
        output.push(without_escape_sequences(printed).trim().to_string());
        rest = after.trim_start();
    }
    if output.is_empty() {
        return None;
    }
    output.retain(|printed| !printed.is_empty());
    Some(output.join("\n"))
}

/// Terminal output as plain text.
fn without_escape_sequences(output: &str) -> String {
    use termwiz::escape::{Action, ControlCode};
    let mut text = String::new();
    termwiz::escape::parser::Parser::new().parse(output.as_bytes(), |action| match action {
        Action::Print(c) => text.push(c),
        Action::PrintString(printed) => text.push_str(&printed),
        Action::Control(ControlCode::LineFeed) => text.push('\n'),
        Action::Control(ControlCode::HorizontalTab) => text.push('\t'),
        _ => {}
    });
    text
}

/// The turn rule for a Claude user record, given whether a turn is open.
/// Input starts a turn. Claude adds notes of its own as user records marked `isMeta`, such as a
/// skill's instructions or a note about an image a tool read; these belong
/// to the running turn. With no turn running, a note that wakes Claude, such
/// as another session's message or a scheduled task, starts one, except the
/// caveat Claude records with a local command, which the command follows.
fn claude_user_record(record: &Value, turn_open: bool) -> ClaudeUserRecord {
    if is_claude_local_command(record) {
        let command = claude_command_record_text(record)
            .is_some_and(|text| crate::agent::claude_command_text(&text).is_some());
        return if command {
            ClaudeUserRecord::StartsTurn
        } else {
            ClaudeUserRecord::Continues
        };
    }
    if !claude_human_user(record) || claude_local_command_output(record).is_some() {
        return ClaudeUserRecord::Continues;
    }
    let text = crate::agent::claude_user_text(record).unwrap_or_default();
    if record.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return if turn_open || text.starts_with("<local-command-caveat>") {
            ClaudeUserRecord::Continues
        } else {
            ClaudeUserRecord::StartsTurn
        };
    }
    if text.starts_with("[Request interrupted by user") {
        return ClaudeUserRecord::Interrupts;
    }
    ClaudeUserRecord::StartsTurn
}

/// The `input_accepted` event for input a Claude user record holds. Claude's
/// own notes, such as the caveat it records with a local command, are not
/// input. A slash command is input as its command and arguments, not as the
/// tags Claude wraps it in.
fn claude_input_accepted(
    record: &Value,
    record_key: &str,
    at: DateTime<Utc>,
    turn_id: &str,
    role: AgentInputRole,
) -> Option<PendingEvent> {
    let text = claude_command_record_text(record)
        .filter(|_| record.get("isMeta").and_then(Value::as_bool) != Some(true))?;
    let command = crate::agent::claude_command_text(&text);
    let mut accepted = input_accepted(
        format!("{record_key}:input"),
        at,
        Some(turn_id.to_string()),
        command
            .as_deref()
            .unwrap_or_else(|| crate::agent::unwrap_claude_paste(&text)),
        role,
    );
    if command.is_some() {
        accepted.reason = Some("command".to_string());
    }
    Some(accepted)
}

/// The note to the user that a Claude thinking block holds, if it holds one.
/// Claude writes what it tells the user between tool calls as a thinking
/// block whose signature labels it "narration", in place of the "thinking"
/// that labels its reasoning. The label is a length-prefixed string near the
/// signature's start. Any other block is taken for reasoning, which is never
/// reported, even if it holds text.
fn claude_visible_note(block: &Value) -> Option<&str> {
    use base64::Engine;
    const LABEL: &[u8] = b"\x42\x09narration";
    let signature = block.get("signature")?.as_str()?;
    let start = base64::engine::general_purpose::STANDARD
        .decode(signature.get(..64)?)
        .ok()?;
    if !start.windows(LABEL.len()).any(|bytes| bytes == LABEL) {
        return None;
    }
    block
        .get("thinking")?
        .as_str()
        .map(str::trim)
        .filter(|note| !note.is_empty())
}

/// Whether a Claude assistant record is a reply that ends its turn.
fn claude_reply_ends_turn(record: &Value) -> bool {
    record.get("type").and_then(Value::as_str) == Some("assistant")
        && record
            .pointer("/message/stop_reason")
            .and_then(Value::as_str)
            == Some("end_turn")
        && record.pointer("/message/model").and_then(Value::as_str) != Some("<synthetic>")
        && extract_text(record.pointer("/message/content"))
            .is_some_and(|text| !text.trim().is_empty())
}

/// Ends the open Claude turn as aborted: an interruption, or a turn Claude
/// left without a reply, for the provider error or safety classifier that
/// stopped it when there was one.
fn end_claude_turn(
    cursor: &mut JsonlCursor,
    key: &str,
    at: DateTime<Utc>,
    interrupted: bool,
    unanswered_detail: &str,
) -> Vec<PendingEvent> {
    let Some(turn_id) = cursor.current_turn_id.clone().filter(|_| cursor.turn_open) else {
        return Vec::new();
    };
    cursor.turn_open = false;
    cursor.turn_command = false;
    cursor.turn_around_command = None;
    let refused = std::mem::take(&mut cursor.turn_refused);
    let mut final_event = PendingEvent::new(format!("{key}:final"), AgentEventKind::TurnFinal, at);
    final_event.turn_id = Some(turn_id.clone());
    final_event.outcome = Some("aborted".to_string());
    match (interrupted, cursor.turn_error.take()) {
        (true, _) => {
            final_event.reason = Some("interrupted".to_string());
            final_event.text = cursor.last_assistant_text.clone();
        }
        (false, None) if refused => {
            final_event.reason = Some("policy_blocked".to_string());
            final_event.detail =
                Some("Claude's safety classifier stopped the response.".to_string());
        }
        (false, Some(error)) => {
            final_event.reason = Some("provider_error".to_string());
            final_event.detail = Some(error);
        }
        (false, None) => {
            final_event.reason = Some("no_reply".to_string());
            final_event.detail = Some(unanswered_detail.to_string());
        }
    }
    let mut state = PendingEvent::new(format!("{key}:state"), AgentEventKind::TurnStateChanged, at);
    state.turn_id = Some(turn_id);
    state.turn_state = Some("waiting_on_user".to_string());
    vec![final_event, state]
}

/// Ends the current Claude turn, a local command, with the output it
/// printed, and goes back to the turn it was run in, if there is one.
fn end_claude_command(
    cursor: &mut JsonlCursor,
    key: &str,
    at: DateTime<Utc>,
    output: String,
) -> Vec<PendingEvent> {
    let turn_id = cursor.current_turn_id.clone();
    cursor.turn_command = false;
    let mut final_event = PendingEvent::new(format!("{key}:final"), AgentEventKind::TurnFinal, at);
    final_event.turn_id = turn_id.clone();
    final_event.outcome = Some("completed".to_string());
    final_event.reason = Some("command".to_string());
    final_event.text = Some(output).filter(|output| !output.is_empty());
    let mut state = PendingEvent::new(format!("{key}:state"), AgentEventKind::TurnStateChanged, at);
    if let Some(turn) = cursor.turn_around_command.take() {
        state.turn_id = Some(turn.turn_id.clone());
        state.turn_state = Some("waiting_on_agent".to_string());
        cursor.current_turn_id = Some(turn.turn_id);
        cursor.current_prompt_id = turn.prompt_id;
        cursor.last_assistant_text = turn.last_assistant_text;
        cursor.turn_error = turn.error;
        cursor.turn_refused = turn.refused;
        cursor.asked_questions = turn.asked_questions;
        cursor.owes_reply = turn.owes_reply;
    } else {
        cursor.turn_open = false;
        state.turn_id = turn_id;
        state.turn_state = Some("waiting_on_user".to_string());
    }
    vec![final_event, state]
}

fn project_claude(
    path: &Path,
    cursor: Option<ProviderCursor>,
    metadata: &AgentMetadata,
) -> anyhow::Result<ProjectedEvents> {
    let source_id = jsonl_source_id(path, "claude")?;
    let mut cursor = match cursor {
        Some(ProviderCursor::Claude(cursor)) if cursor.source_id == source_id => cursor,
        Some(previous) => {
            return continue_after_reset(
                reset_jsonl_projection(path, "claude", source_id, jsonl_cursor(&previous))?,
                |cursor| project_claude(path, Some(cursor), metadata),
            );
        }
        None => {
            return Ok(ProjectedEvents {
                cursor: ProviderCursor::Claude(initial_jsonl_cursor(path, "claude", source_id)?),
                events: Vec::new(),
            })
        }
    };
    // The tool calls this read shows answered. Claude can write a question
    // only together with its answer, which needs no approval.
    let mut answered = std::collections::HashSet::<String>::new();
    let events = match read_new_jsonl(path, &mut cursor, |offset, record, cursor| {
        // A subagent's records are not part of the agent's own conversation.
        if record.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return Ok(Vec::new());
        }
        let timestamp = event_time(record);
        let uuid = record
            .get("uuid")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("offset-{offset}"));
        let record_key = format!("claude:{}:{uuid}", cursor.source_id);
        if let Some(output) = claude_local_command_output(record) {
            cursor.command_output_id = Some(uuid);
            // Without its command, as at the start of a cursor, the output
            // says nothing about the open turn.
            return Ok(if cursor.turn_open && cursor.turn_command {
                end_claude_command(cursor, &record_key, timestamp, output)
            } else {
                Vec::new()
            });
        }
        // A note to Claude about a local command, such as the name `/rename`
        // gave the session, wakes nothing.
        if record.get("isMeta").and_then(Value::as_bool) == Some(true)
            && cursor.command_output_id.is_some()
            && record.get("parentUuid").and_then(Value::as_str)
                == cursor.command_output_id.as_deref()
        {
            return Ok(Vec::new());
        }
        let user_record = claude_user_record(record, cursor.turn_open);
        if user_record == ClaudeUserRecord::Interrupts {
            return Ok(end_claude_turn(cursor, &record_key, timestamp, true, ""));
        }
        if user_record == ClaudeUserRecord::StartsTurn {
            // An open turn that stopped without a reply, after a provider
            // error such as an expired login or a refusal, ends here, unless
            // the input is a local command, after which Claude can go on
            // with it, as it does after `/login`. Input while a turn runs otherwise starts a turn of
            // its own, since the transcript records no boundary that tells a
            // steer into the running turn from the next turn's input.
            let stopped = !is_claude_local_command(record)
                && (cursor.turn_error.is_some() || cursor.turn_refused);
            let ended = if stopped {
                end_claude_turn(
                    cursor,
                    &record_key,
                    timestamp,
                    false,
                    "Claude did not reply before the next input.",
                )
            } else {
                Vec::new()
            };
            let Some(turn_id) = record
                .get("uuid")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                return Ok(vec![observer_failure(
                    format!("{record_key}:missing-turn"),
                    timestamp,
                    None,
                    "Claude user message lacks an exact provider turn id",
                )]);
            };
            let is_command = claude_command_record_text(record)
                .is_some_and(|text| crate::agent::claude_command_text(&text).is_some());
            cursor.turn_around_command = match cursor.current_turn_id.take() {
                _ if !is_command || !cursor.turn_open => None,
                // A command that printed nothing yet is not gone back to.
                _ if cursor.turn_command => cursor.turn_around_command.take(),
                Some(open) => Some(ClaudeOpenTurn {
                    turn_id: open,
                    prompt_id: cursor.current_prompt_id.take(),
                    last_assistant_text: cursor.last_assistant_text.take(),
                    error: cursor.turn_error.take(),
                    refused: cursor.turn_refused,
                    asked_questions: std::mem::take(&mut cursor.asked_questions),
                    owes_reply: cursor.owes_reply,
                }),
                None => None,
            };
            cursor.turn_command = is_command;
            cursor.current_turn_id = Some(turn_id.clone());
            cursor.current_prompt_id = record
                .get("promptId")
                .and_then(Value::as_str)
                .map(str::to_string);
            cursor.turn_before_gap = None;
            cursor.turn_error = None;
            cursor.turn_refused = false;
            cursor.last_assistant_text = None;
            cursor.asked_questions.clear();
            cursor.owes_reply = false;
            cursor.turn_open = true;
            let mut started = PendingEvent::new(
                format!("{record_key}:started"),
                AgentEventKind::TurnStarted,
                timestamp,
            );
            started.turn_id = Some(turn_id.clone());
            let accepted = claude_input_accepted(
                record,
                &record_key,
                timestamp,
                &turn_id,
                AgentInputRole::Start,
            );
            started.input_sha256 = accepted
                .as_ref()
                .and_then(|accepted| accepted.input_sha256.clone());
            let mut state = PendingEvent::new(
                format!("{record_key}:state"),
                AgentEventKind::TurnStateChanged,
                timestamp,
            );
            state.turn_id = Some(turn_id);
            state.turn_state = Some("waiting_on_agent".to_string());
            let mut events = ended;
            events.push(started);
            events.extend(accepted);
            events.push(state);
            return Ok(events);
        }
        // After a skipped record, the first tool result that names a prompt
        // shows whether the earlier turn continued or a new one started.
        if let Some(prompt_id) = record
            .get("promptId")
            .and_then(Value::as_str)
            .filter(|_| record.get("type").and_then(Value::as_str) == Some("user"))
        {
            if let Some(turn_id) = cursor.turn_before_gap.take() {
                if cursor.current_prompt_id.as_deref() == Some(prompt_id) {
                    cursor.current_turn_id = Some(turn_id);
                }
            }
        }
        // Input typed while a turn runs is queued into it, and recorded the
        // moment Claude shows it queued. Background task notifications are
        // queued the same way but are not input.
        if record.get("type").and_then(Value::as_str) == Some("queue-operation")
            && record.get("operation").and_then(Value::as_str) == Some("enqueue")
        {
            let Some(content) = record
                .get("content")
                .and_then(Value::as_str)
                .filter(|content| !content.starts_with("<task-notification>"))
            else {
                return Ok(Vec::new());
            };
            return Ok(vec![input_accepted(
                format!("{record_key}:input"),
                timestamp,
                cursor.current_turn_id.clone().filter(|_| cursor.turn_open),
                crate::agent::unwrap_claude_paste(content),
                AgentInputRole::Queued,
            )]);
        }
        if record.get("type").and_then(Value::as_str) == Some("system")
            && record.get("subtype").and_then(Value::as_str) == Some("api_error")
        {
            let detail = record
                .pointer("/error/error/error/message")
                .and_then(Value::as_str)
                .or_else(|| {
                    record
                        .pointer("/error/error/message")
                        .and_then(Value::as_str)
                })
                .or_else(|| record.get("error").and_then(Value::as_str))
                .unwrap_or("Claude provider API error");
            cursor.turn_error = Some(detail.to_string());
            return Ok(vec![observer_failure(
                format!("{record_key}:api-error"),
                timestamp,
                cursor.current_turn_id.clone(),
                detail,
            )]);
        }
        let blocks_of = |kind: &str| {
            record
                .pointer("/message/content")
                .and_then(Value::as_array)
                .is_some_and(|content| {
                    content
                        .iter()
                        .any(|block| block.get("type").and_then(Value::as_str) == Some(kind))
                })
        };
        match record.get("type").and_then(Value::as_str) {
            Some("user") if blocks_of("tool_result") => cursor.owes_reply = true,
            Some("assistant") if blocks_of("tool_use") => cursor.owes_reply = true,
            Some("assistant") if blocks_of("text") => cursor.owes_reply = false,
            _ => {}
        }
        if record.get("type").and_then(Value::as_str) == Some("user") {
            answered.extend(
                record
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|block| {
                        block.get("type").and_then(Value::as_str) == Some("tool_result")
                    })
                    .filter_map(|block| block.get("tool_use_id").and_then(Value::as_str))
                    .map(str::to_string),
            );
        }
        if record.get("type").and_then(Value::as_str) != Some("assistant") {
            return Ok(Vec::new());
        }
        // A command Claude works on, such as a skill, ends with the reply.
        cursor.turn_command = false;
        cursor.turn_around_command = None;
        if record
            .pointer("/message/stop_reason")
            .and_then(Value::as_str)
            == Some("refusal")
        {
            cursor.turn_refused = true;
        }
        if record
            .get("message")
            .and_then(|message| message.get("model"))
            .and_then(Value::as_str)
            == Some("<synthetic>")
        {
            let detail = record
                .get("message")
                .and_then(|message| extract_text(message.get("content")))
                .or_else(|| {
                    record
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "Claude emitted a synthetic provider failure".to_string());
            cursor.turn_error = Some(detail.clone());
            return Ok(vec![observer_failure(
                format!("{record_key}:synthetic-failure"),
                timestamp,
                cursor.current_turn_id.clone(),
                &detail,
            )]);
        }
        let Some(turn_id) = cursor.current_turn_id.clone() else {
            return Ok(vec![observer_failure(
                format!("{record_key}:missing-turn"),
                timestamp,
                None,
                "Claude assistant message lacks an exact provider turn id",
            )]);
        };
        let mut events = Vec::new();
        let content = record
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array);
        let mut text_parts = Vec::new();
        if let Some(content) = content {
            for (index, block) in content.iter().enumerate() {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block
                            .get("text")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                        {
                            text_parts.push(text.to_string());
                        }
                    }
                    Some("thinking") => {
                        if let Some(note) = claude_visible_note(block) {
                            let mut event = PendingEvent::new(
                                format!("{record_key}:note:{index}"),
                                AgentEventKind::AssistantMessage,
                                timestamp,
                            );
                            event.turn_id = Some(turn_id.clone());
                            event.text = Some(note.to_string());
                            events.push(event);
                        }
                    }
                    Some("tool_use")
                        if block.get("name").and_then(Value::as_str) == Some("ExitPlanMode") =>
                    {
                        if let Some(plan) = block
                            .get("input")
                            .and_then(|input| input.get("plan"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                        {
                            let mut event = PendingEvent::new(
                                format!("{record_key}:plan:{index}"),
                                AgentEventKind::Plan,
                                timestamp,
                            );
                            event.turn_id = Some(turn_id.clone());
                            event.text = Some(plan.to_string());
                            events.push(event);
                        }
                    }
                    Some("tool_use")
                        if block.get("name").and_then(Value::as_str) == Some("AskUserQuestion") =>
                    {
                        // A question already reported from the screen is
                        // not requested again.
                        let key = block
                            .pointer("/input/questions/0/question")
                            .and_then(Value::as_str)
                            .map(crate::claude_question_screen::question_key);
                        if let Some(key) = &key {
                            if cursor.asked_questions.contains(key) {
                                continue;
                            }
                            cursor.asked_questions.push(key.clone());
                        }
                        if let Some(approval) = crate::agent_approval::claude_question_from_block(
                            block, metadata, &turn_id, timestamp,
                        ) {
                            let mut event = PendingEvent::new(
                                format!("{record_key}:question:{index}"),
                                AgentEventKind::ApprovalRequested,
                                timestamp,
                            );
                            event.turn_id = Some(turn_id.clone());
                            event.approval = Some(approval);
                            events.push(event);
                        }
                    }
                    _ => {}
                }
            }
        }
        let text = if text_parts.is_empty() {
            None
        } else {
            let text = text_parts.join("\n");
            cursor.last_assistant_text = Some(text.clone());
            let mut message = PendingEvent::new(
                format!("{record_key}:message"),
                AgentEventKind::AssistantMessage,
                timestamp,
            );
            message.turn_id = Some(turn_id.clone());
            message.text = Some(text.clone());
            events.push(message);
            Some(text)
        };
        if text.is_some()
            && record
                .get("message")
                .and_then(|message| message.get("stop_reason"))
                .and_then(Value::as_str)
                == Some("end_turn")
        {
            let mut final_event = PendingEvent::new(
                format!("{record_key}:final"),
                AgentEventKind::TurnFinal,
                timestamp,
            );
            final_event.turn_id = Some(turn_id.clone());
            final_event.outcome = Some("completed".to_string());
            final_event.text = text;
            events.push(final_event);
            let mut state = PendingEvent::new(
                format!("{record_key}:state"),
                AgentEventKind::TurnStateChanged,
                timestamp,
            );
            state.turn_id = Some(turn_id);
            state.turn_state = Some("waiting_on_user".to_string());
            events.push(state);
            cursor.turn_open = false;
        }
        Ok(events)
    }) {
        Ok(events) => events,
        Err(err) if err.to_string().contains("truncated or rewritten") => {
            return reset_jsonl_projection(path, "claude", source_id, None);
        }
        Err(err) => return Err(err),
    };
    let mut events = events;
    events.retain(|event| {
        !event
            .approval
            .as_ref()
            .is_some_and(|approval| answered.contains(&approval.item_id))
    });
    Ok(ProjectedEvents {
        cursor: ProviderCursor::Claude(cursor),
        events,
    })
}

/// Projects agy's step log. The observer binds the trimmed transcript,
/// whose long fields can be truncated, so events come from its full
/// sibling when agy writes one.
/// `process_started` is when the agent's process started: a transcript it
/// created is all its own, and is read from its first step when first
/// followed, as agy creates a conversation with its first input.
fn project_agy(
    path: &Path,
    cursor: Option<ProviderCursor>,
    process_started: Option<std::time::SystemTime>,
) -> anyhow::Result<ProjectedEvents> {
    let full = path.with_file_name("transcript_full.jsonl");
    let path = if full.is_file() { full.as_path() } else { path };
    // The transcript lives at brain/<conversation>/.system_generated/logs.
    let source_id = path
        .ancestors()
        .nth(3)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .context("agy transcript is outside a conversation directory")?
        .to_string();
    let mut cursor = match cursor {
        Some(ProviderCursor::Agy(cursor)) if cursor.source_id == source_id => cursor,
        Some(previous) => {
            let mut reset =
                reset_jsonl_projection(path, "agy", source_id.clone(), jsonl_cursor(&previous))?;
            // agy records no input for a command that switches the
            // conversation, such as `/new`; the switch is its record, as a
            // command, under no hash.
            let mut switched = PendingEvent::new(
                format!("agy:{source_id}:switched-to"),
                AgentEventKind::InputAccepted,
                Utc::now(),
            );
            switched.reason = Some("command".to_string());
            reset.events.push(switched);
            return continue_after_reset(reset, |cursor| {
                project_agy(path, Some(cursor), process_started)
            });
        }
        None => {
            let created_by_process = process_started.is_some_and(|started| {
                fs::metadata(path)
                    .and_then(|meta| meta.created())
                    .is_ok_and(|created| created >= started)
            });
            if created_by_process {
                let start = start_of_jsonl_cursor(path, source_id)?;
                return project_agy(path, Some(ProviderCursor::Agy(start)), process_started);
            }
            return Ok(ProjectedEvents {
                cursor: ProviderCursor::Agy(initial_jsonl_cursor(path, "agy", source_id)?),
                events: Vec::new(),
            });
        }
    };
    let events = match read_new_jsonl(path, &mut cursor, |offset, record, cursor| {
        crate::harness::agy::project_record(offset, record, cursor)
    }) {
        Ok(mut events) => {
            events.extend(crate::harness::agy::expire_background_wait(
                &mut cursor,
                crate::harness::agy::now(),
            ));
            events
        }
        Err(err) if err.to_string().contains("truncated or rewritten") => {
            return reset_jsonl_projection(path, "agy", source_id, None);
        }
        Err(err) => return Err(err),
    };
    Ok(ProjectedEvents {
        cursor: ProviderCursor::Agy(cursor),
        events,
    })
}

/// Projects a Muse session's event log. Each user input starts a turn, or,
/// while one runs, is input to it; a committed reply is an assistant
/// message, and the run's terminal record ends the turn, completed with its
/// last reply or aborted.
fn project_muse(
    path: &Path,
    cursor: Option<ProviderCursor>,
    metadata: &AgentMetadata,
) -> anyhow::Result<ProjectedEvents> {
    let source_id = crate::harness::muse::session_id_of(path)
        .context("Muse session log is outside a session directory")?;
    let mut cursor = match cursor {
        Some(ProviderCursor::Muse(cursor)) if cursor.source_id == source_id => cursor,
        Some(previous) => {
            return continue_after_reset(
                reset_jsonl_projection(path, "muse", source_id, jsonl_cursor(&previous))?,
                |cursor| project_muse(path, Some(cursor), metadata),
            )
        }
        None => {
            return Ok(ProjectedEvents {
                cursor: ProviderCursor::Muse(initial_jsonl_cursor(path, "muse", source_id)?),
                events: Vec::new(),
            })
        }
    };
    let events = match read_new_jsonl(path, &mut cursor, |offset, record, cursor| {
        let timestamp = crate::harness::muse::recorded_at(record).unwrap_or_else(Utc::now);
        let id = record
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("offset-{offset}"));
        let record_key = format!("muse:{}:{id}", cursor.source_id);
        crate::harness::muse::project_record(record, &record_key, timestamp, cursor, metadata)
    }) {
        Ok(events) => events,
        Err(err) if err.to_string().contains("truncated or rewritten") => {
            return reset_jsonl_projection(path, "muse", source_id, None);
        }
        Err(err) => return Err(err),
    };
    Ok(ProjectedEvents {
        cursor: ProviderCursor::Muse(cursor),
        events,
    })
}

fn project_gemini(path: &Path, cursor: Option<ProviderCursor>) -> anyhow::Result<ProjectedEvents> {
    let cursor = match cursor {
        Some(ProviderCursor::Gemini(cursor)) => Some(cursor),
        _ => None,
    };
    let (cursor, events) = crate::harness::gemini::project(path, cursor)?;
    Ok(ProjectedEvents {
        cursor: ProviderCursor::Gemini(cursor),
        events,
    })
}

fn project_opencode(
    session_path: &str,
    cursor: Option<ProviderCursor>,
    entered_at: Option<DateTime<Utc>>,
) -> anyhow::Result<ProjectedEvents> {
    let cursor = match cursor {
        Some(ProviderCursor::Opencode(cursor)) => Some(cursor),
        _ => None,
    };
    let (cursor, events) = crate::harness::opencode::project(session_path, cursor, entered_at)?;
    Ok(ProjectedEvents {
        cursor: ProviderCursor::Opencode(cursor),
        events,
    })
}

fn project_devin(
    session_path: &str,
    cursor: Option<ProviderCursor>,
    failures: &[crate::harness::devin::PromptFailure],
) -> anyhow::Result<ProjectedEvents> {
    let cursor = match cursor {
        Some(ProviderCursor::Devin(cursor)) => Some(cursor),
        _ => None,
    };
    let (cursor, events) = crate::harness::devin::project(session_path, cursor, failures)?;
    Ok(ProjectedEvents {
        cursor: ProviderCursor::Devin(cursor),
        events,
    })
}

/// A Devin projection cursor, opaque to tests elsewhere in the crate.
#[cfg(test)]
pub(crate) struct DevinTestCursor(ProviderCursor);

/// The turn of each event the projector reports for a Devin session from
/// `cursor`, and the cursor after them, for tests elsewhere in the crate.
#[cfg(test)]
pub(crate) fn devin_turn_ids_for_test(
    session_path: &str,
    cursor: Option<DevinTestCursor>,
) -> (Vec<String>, DevinTestCursor) {
    let projected = project_devin(session_path, cursor.map(|cursor| cursor.0), &[]).unwrap();
    let turns = projected
        .events
        .iter()
        .filter_map(|event| event.turn_id.clone())
        .collect();
    (turns, DevinTestCursor(projected.cursor))
}

/// Reads on from where a reset armed the cursor, so that a replacing
/// session file's records are reported in the same observation.
fn continue_after_reset(
    reset: ProjectedEvents,
    project: impl FnOnce(ProviderCursor) -> anyhow::Result<ProjectedEvents>,
) -> anyhow::Result<ProjectedEvents> {
    let mut events = reset.events;
    let next = project(reset.cursor)?;
    events.extend(next.events);
    Ok(ProjectedEvents {
        cursor: next.cursor,
        events,
    })
}

/// The JSONL cursor inside a provider cursor, if it has one.
fn jsonl_cursor(cursor: &ProviderCursor) -> Option<&JsonlCursor> {
    match cursor {
        ProviderCursor::Codex(cursor)
        | ProviderCursor::Claude(cursor)
        | ProviderCursor::Agy(cursor)
        | ProviderCursor::Muse(cursor) => Some(cursor),
        _ => None,
    }
}

/// Arms a cursor for a session file that replaced the agent's previous one,
/// whose cursor is `previous`, or that was rewritten, when `previous` is
/// None. A replacing file is read from its start and reports only records
/// newer than the previous file's newest: the provider may have written the
/// change's own records, such as Claude's `/clear`, before the switch was
/// seen, and copied older history. Without a previous record time, and for
/// a rewritten file, the cursor starts at the file's end.
fn reset_jsonl_projection(
    path: &Path,
    provider: &str,
    source_id: String,
    previous: Option<&JsonlCursor>,
) -> anyhow::Result<ProjectedEvents> {
    let session_changed = previous.is_some();
    let reported_through = previous.and_then(|previous| previous.last_record_at);
    let detail = match (session_changed, reported_through) {
        (true, Some(_)) => format!(
            "confirmed {provider} provider session changed; the new session is read from its \
             start, reporting records newer than the previous session's"
        ),
        (true, None) => {
            format!("confirmed {provider} provider session changed; a new tail baseline was armed")
        }
        (false, _) => {
            format!("{provider} provider session was rewritten; a new tail baseline was armed")
        }
    };
    let mut cursor = initial_jsonl_cursor(path, provider, source_id)?;
    if session_changed {
        match reported_through {
            Some(at) => {
                cursor.offset = 0;
                cursor.checkpoint_sha256 = checkpoint_sha256(path, 0)?;
                cursor.current_turn_id = None;
                cursor.current_prompt_id = None;
                cursor.armed_at = Some(at);
            }
            None => cursor.armed_at = Some(Utc::now() - COPIED_HISTORY_SLACK),
        }
    }
    let event = observer_failure(
        format!(
            "{provider}:{}:baseline-reset:{}:{}",
            cursor.source_id, cursor.offset, cursor.checkpoint_sha256
        ),
        Utc::now(),
        None,
        &detail,
    );
    Ok(ProjectedEvents {
        cursor: match provider {
            "codex" => ProviderCursor::Codex(cursor),
            "claude" => ProviderCursor::Claude(cursor),
            "agy" => ProviderCursor::Agy(cursor),
            "muse" => ProviderCursor::Muse(cursor),
            _ => unreachable!(),
        },
        events: vec![event],
    })
}

pub(crate) fn extract_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(text.to_string());
    }
    let parts = content
        .as_array()?
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// A user-role message the harness injected itself, such as ZCode's task
/// notifications and reminders; it continues the current turn.

#[cfg(test)]
#[path = "agent_event_replay.rs"]
mod replay;

#[cfg(test)]
mod tests {
    use super::*;

    /// Projects the complete message history of the newest session in a
    /// copy of a real ZCode database, whose schema belongs to ZCode:
    /// WAKTERM_TEST_ZCODE_DB=~/.zcode/cli/db/db.sqlite.
    #[test]
    fn devin_projection_ends_an_interrupted_turn_as_aborted() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("sessions.db");
        let session = crate::harness::devin::session_url(&db, "almondine-continent");
        let mut fixture = crate::harness::devin::fixture::Fixture::create(
            &db,
            "almondine-continent",
            "/code/concord",
        );
        let cursor = project_devin(&session, None, &[]).unwrap().cursor;
        fixture.user("u1", "Run `sleep 60; echo done` and reply done");
        fixture.tool_step("a1");
        fixture.interrupt("i1");
        let turn = Some("almondine-continent:u1".to_string());
        let events = project_devin(&session, Some(cursor), &[]).unwrap().events;
        let finals: Vec<_> = events
            .iter()
            .filter(|event| event.kind == AgentEventKind::TurnFinal)
            .map(|event| {
                (
                    event.turn_id.clone(),
                    event.outcome.clone(),
                    event.text.clone(),
                )
            })
            .collect();
        assert_eq!(finals, vec![(turn, Some("aborted".to_string()), None)]);

        // Denying a permission ends the turn the same way.
        let cursor = project_devin(&session, None, &[]).unwrap().cursor;
        fixture.user("u2", "Run `mkdir d1`");
        fixture.tool_step("a2");
        fixture.reject("r1");
        let events = project_devin(&session, Some(cursor), &[]).unwrap().events;
        assert!(events
            .iter()
            .any(|event| event.kind == AgentEventKind::TurnFinal
                && event.turn_id.as_deref() == Some("almondine-continent:u2")
                && event.outcome.as_deref() == Some("aborted")));
    }

    /// Projects a copy of a real Devin database from its start:
    /// WAKTERM_TEST_DEVIN_DB names it and WAKTERM_TEST_DEVIN_SESSION a
    /// session whose last turn ended. Each user input and final reply is
    /// reported once, though Devin writes each message to several rows.
    #[test]
    fn devin_projection_reads_a_real_session_once() {
        let (Some(db), Some(session)) = (
            std::env::var_os("WAKTERM_TEST_DEVIN_DB"),
            std::env::var("WAKTERM_TEST_DEVIN_SESSION").ok(),
        ) else {
            return;
        };
        let url = crate::harness::devin::session_url(Path::new(&db), &session);
        let start = ProviderCursor::Devin(crate::harness::devin::Cursor {
            source_id: session.clone(),
            last_row_id: 0,
            current_turn_id: None,
            turn_open: false,
            turn_input_at: None,
        });
        let events = project_devin(&url, Some(start), &[]).unwrap().events;
        let count = |kind: AgentEventKind| events.iter().filter(|event| event.kind == kind).count();
        let inputs = count(AgentEventKind::TurnStarted);
        assert!(inputs > 0);
        assert_eq!(count(AgentEventKind::TurnFinal), inputs);
        let hashes: std::collections::HashSet<_> = events
            .iter()
            .filter(|event| event.kind == AgentEventKind::InputAccepted)
            .map(|event| event.input_sha256.clone())
            .collect();
        assert_eq!(hashes.len(), count(AgentEventKind::InputAccepted));
    }

    #[test]
    fn muse_observer_and_projector_agree_on_a_turn_with_a_blank_reply() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("01a1738a-c72f-7c81-909d-36e0e636494d");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        fs::write(&path, "").unwrap();
        let cursor = project_muse(&path, None, &metadata("muse")).unwrap().cursor;
        let mut log = crate::harness::muse::fixture::Log {
            path: &path,
            at: 1_792_939_838_000_000,
        };
        log.input("r1", "Summarize the diff");
        log.reply("r1", "Two files changed");
        // A blank reply does not replace the turn's text for either reader.
        log.reply("r1", "  ");
        log.end("r1", "completed");
        let view = crate::harness::muse::read_turn(&path).unwrap();
        let events = project_muse(&path, Some(cursor), &metadata("muse"))
            .unwrap()
            .events;
        let final_event = events
            .iter()
            .find(|event| event.kind == AgentEventKind::TurnFinal)
            .unwrap();
        assert_eq!(view.reply.as_deref(), Some("Two files changed"));
        assert_eq!(final_event.text.as_deref(), view.reply.as_deref());
        assert_eq!(final_event.turn_id, view.turn_id);
        assert_eq!(view.ended, Some(true));
    }

    #[test]
    fn muse_projection_reports_input_further_input_and_the_final_reply() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("01a1738a-c72f-7c81-909d-36e0e636494d");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        fs::write(&path, "").unwrap();
        let mut cursor = Some(project_muse(&path, None, &metadata("muse")).unwrap().cursor);
        let mut project = |cursor: &mut Option<ProviderCursor>| {
            let projected = project_muse(&path, cursor.take(), &metadata("muse")).unwrap();
            *cursor = Some(projected.cursor);
            projected
                .events
                .into_iter()
                .map(|event| (event.kind, event.turn_id, event.input_sha256, event.text))
                .collect::<Vec<_>>()
        };
        let mut log = crate::harness::muse::fixture::Log {
            path: &path,
            at: 1_792_939_838_000_000,
        };
        log.input("r1", "Run the tests");
        let turn = Some("r1".to_string());
        let sha = Some(crate::agent::message_sha256("Run the tests"));
        assert_eq!(
            project(&mut cursor),
            vec![
                (AgentEventKind::TurnStarted, turn.clone(), sha.clone(), None),
                (AgentEventKind::InputAccepted, turn.clone(), sha, None),
                (AgentEventKind::TurnStateChanged, turn.clone(), None, None),
            ]
        );
        log.input("steer", "also lint");
        log.reply("r1", "All pass.");
        log.end("r1", "completed");
        assert_eq!(
            project(&mut cursor),
            vec![
                (
                    AgentEventKind::InputAccepted,
                    turn.clone(),
                    Some(crate::agent::message_sha256("also lint")),
                    None
                ),
                (
                    AgentEventKind::AssistantMessage,
                    turn.clone(),
                    None,
                    Some("All pass.".into())
                ),
                (
                    AgentEventKind::TurnFinal,
                    turn.clone(),
                    None,
                    Some("All pass.".into())
                ),
                (AgentEventKind::TurnStateChanged, turn, None, None),
            ]
        );

        // Input the working run did not take before it ended is answered by
        // a run of its own, and the turn ends with that run.
        log.input("r2", "first");
        log.input("r3", "second");
        log.steer("r2", "q1");
        log.reply("r2", "one");
        log.end("r2", "completed");
        let turn = Some("r2".to_string());
        let kinds = |events: Vec<(
            AgentEventKind,
            Option<String>,
            Option<String>,
            Option<String>,
        )>| {
            events
                .into_iter()
                .map(|(kind, turn_id, _, text)| (kind, turn_id, text))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(project(&mut cursor)),
            vec![
                (AgentEventKind::TurnStarted, turn.clone(), None),
                (AgentEventKind::InputAccepted, turn.clone(), None),
                (AgentEventKind::TurnStateChanged, turn.clone(), None),
                (AgentEventKind::InputAccepted, turn.clone(), None),
                (
                    AgentEventKind::AssistantMessage,
                    turn.clone(),
                    Some("one".into())
                ),
            ]
        );
        log.drain("r3", "q1");
        log.reply("r3", "two");
        log.end("r3", "completed");
        assert_eq!(
            kinds(project(&mut cursor)),
            vec![
                (
                    AgentEventKind::AssistantMessage,
                    turn.clone(),
                    Some("two".into())
                ),
                (AgentEventKind::TurnFinal, turn.clone(), Some("two".into())),
                (AgentEventKind::TurnStateChanged, turn, None),
            ]
        );
    }

    #[test]
    fn muse_permission_request_is_an_approval_in_its_turn() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("01a1738a-c72f-7c81-909d-36e0e636494d");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        fs::write(&path, "").unwrap();
        let metadata = metadata("muse");
        let cursor = project_muse(&path, None, &metadata).unwrap().cursor;
        let mut log = crate::harness::muse::fixture::Log {
            path: &path,
            at: 1_792_939_838_000_000,
        };
        log.input("r1", "List the files");
        log.approval("r1", "01a17523-2b2f-7991-bbd7-b9cc04e06d7a", false);
        let events = project_muse(&path, Some(cursor), &metadata).unwrap().events;
        let approval = events
            .iter()
            .find(|event| event.kind == AgentEventKind::ApprovalRequested)
            .and_then(|event| event.approval.clone())
            .unwrap();
        assert_eq!(approval.kind, crate::harness::muse::prompt::PROMPT_KIND);
        assert_eq!(approval.request_id, "01a17523-2b2f-7991-bbd7-b9cc04e06d7a");
        assert_eq!(approval.turn_id, "r1");
        assert_eq!(approval.command.as_deref(), Some("ls"));
        assert_eq!(approval.prompt.as_deref(), Some("Muse asks to run: ls"));
        assert_eq!(
            approval
                .choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["allow_once", "deny"]
        );
    }

    /// Projects a real Muse session log from its start:
    /// WAKTERM_TEST_MUSE_LOG names it. Every turn started ends.
    #[test]
    fn muse_projection_reads_a_real_session() {
        let Some(path) = std::env::var_os("WAKTERM_TEST_MUSE_LOG") else {
            return;
        };
        let path = PathBuf::from(path);
        let start = ProviderCursor::Muse(JsonlCursor {
            offset: 0,
            checkpoint_sha256: checkpoint_sha256(&path, 0).unwrap(),
            ..initial_jsonl_cursor(
                &path,
                "muse",
                crate::harness::muse::session_id_of(&path).unwrap(),
            )
            .unwrap()
        });
        let events = project_muse(&path, Some(start), &metadata("muse"))
            .unwrap()
            .events;
        let count = |kind: AgentEventKind| events.iter().filter(|event| event.kind == kind).count();
        assert!(count(AgentEventKind::TurnStarted) > 0);
        eprintln!(
            "turns {} finals {} replies {} approvals {}",
            count(AgentEventKind::TurnStarted),
            count(AgentEventKind::TurnFinal),
            count(AgentEventKind::AssistantMessage),
            count(AgentEventKind::ApprovalRequested)
        );
    }

    #[test]
    fn devin_failures_end_turns_and_injected_notes_are_not_its_replies() {
        use crate::harness::devin::{conversation, latest_turn, open, PromptFailure, TurnEnd};
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("sessions.db");
        let session = crate::harness::devin::session_url(&db, "dirt-walk");
        let mut fixture =
            crate::harness::devin::fixture::Fixture::create(&db, "dirt-walk", "/code/ghost");
        let at = |time: &str| format!("2026-12-19T{time}Z");
        let user = |id: &str, time: &str| {
            serde_json::json!({"message_id": id, "role": "user", "content": id,
                "metadata": {"is_user_input": true, "created_at": at(time)}})
        };
        let reply = |id: &str, time: &str| {
            serde_json::json!({"message_id": id, "role": "assistant", "content": id,
                "tool_calls": [],
                "metadata": {"finish_reason": "stop", "created_at": at(time)}})
        };
        let failure = |time: &str, detail: &str| PromptFailure {
            at: at(time).parse().unwrap(),
            detail: detail.to_string(),
        };
        let mut cursor = Some(project_devin(&session, None, &[]).unwrap().cursor);
        let mut project = |failures: &[PromptFailure]| {
            let projected = project_devin(&session, cursor.take(), failures).unwrap();
            cursor = Some(projected.cursor);
            projected
                .events
                .into_iter()
                .filter(|event| event.kind != AgentEventKind::TurnStateChanged)
                .map(|event| {
                    let turn = event.turn_id.unwrap();
                    (
                        event.kind,
                        turn.strip_prefix("dirt-walk:").unwrap().to_string(),
                        event.reason.or(event.outcome),
                        event.detail.or(event.text),
                    )
                })
                .collect::<Vec<_>>()
        };
        let event = |kind, turn: &str, reason: Option<&str>, text: Option<&str>| {
            (
                kind,
                turn.to_string(),
                reason.map(str::to_string),
                text.map(str::to_string),
            )
        };
        use AgentEventKind::{AssistantMessage, InputAccepted, TurnFinal, TurnStarted};

        // A failure the database does not record ends the turn, once.
        fixture.push(user("u1", "17:46:48.397"));
        project(&[]);
        let mut failures = vec![failure("17:46:58.946", "limit 1")];
        assert_eq!(
            project(&failures),
            [event(
                TurnFinal,
                "u1",
                Some("provider_error"),
                Some("limit 1")
            )]
        );
        assert_eq!(project(&failures), []);
        let latest = |failures: &[PromptFailure]| {
            let messages = conversation(&open(&db).unwrap(), "dirt-walk").unwrap();
            latest_turn(&messages, failures).unwrap()
        };
        assert_eq!(latest(&failures).end, Some(TurnEnd::Failed(failures[0].at)));

        // The next message starts a turn, which the earlier failure leaves
        // running and its own ends.
        fixture.push(user("u2", "17:49:24.481"));
        let started = project(&failures);
        assert_eq!(started[0].0, TurnStarted);
        assert_eq!(started[0].1, "u2");
        assert_eq!(started.len(), 2);
        assert_eq!(latest(&failures).end, None);
        failures.push(failure("17:49:26.400", "limit 2"));
        assert_eq!(
            project(&failures),
            [event(
                TurnFinal,
                "u2",
                Some("provider_error"),
                Some("limit 2")
            )]
        );

        // A stop hook's refusal is not Devin speaking. Devin works on, in a
        // turn without user input, whose reply ends it.
        fixture.push(user("u3", "17:51:42.354"));
        fixture.push(reply("a3", "17:51:56.102"));
        fixture.push(serde_json::json!({"message_id": "note", "role": "user",
            "content": "nothing will start your next turn",
            "metadata": {"is_user_input": null, "created_at": at("17:51:56.387"),
                "telemetry": {"source": "system_note", "operation": "stop_prevention"}}}));
        assert_eq!(
            project(&failures),
            [
                event(TurnStarted, "u3", None, None),
                event(InputAccepted, "u3", None, None),
                event(AssistantMessage, "u3", None, Some("a3")),
                event(TurnFinal, "u3", Some("completed"), Some("a3")),
                event(TurnStarted, "note", None, None),
            ]
        );
        let continued = latest(&failures);
        assert_eq!((continued.user_messages, continued.end), (0, None));
        // Any other note injected while the turn runs is not reported.
        fixture.push(serde_json::json!({"message_id": "other", "role": "user",
            "content": "continue", "metadata": {"created_at": at("17:52:00.000"),
                "telemetry": {"source": "cache_keepalive", "operation": "continue_prompt"}}}));
        fixture.push(reply("a4", "17:52:05.171"));
        assert_eq!(
            project(&failures),
            [
                event(AssistantMessage, "note", None, Some("a4")),
                event(TurnFinal, "note", Some("completed"), Some("a4")),
            ]
        );
    }

    #[test]
    fn devin_projection_reports_input_steers_and_the_final_reply() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("sessions.db");
        let session = crate::harness::devin::session_url(&db, "almondine-continent");
        let mut fixture = crate::harness::devin::fixture::Fixture::create(
            &db,
            "almondine-continent",
            "/code/concord",
        );
        // A session observed before its first message is read from it.
        let mut cursor = Some(project_devin(&session, None, &[]).unwrap().cursor);
        let mut project = |cursor: &mut Option<ProviderCursor>| {
            let projected = project_devin(&session, cursor.take(), &[]).unwrap();
            *cursor = Some(projected.cursor);
            projected
                .events
                .into_iter()
                .map(|event| (event.kind, event.turn_id, event.input_sha256, event.text))
                .collect::<Vec<_>>()
        };

        let input = "Run `sleep 15; echo done` and reply done";
        fixture.user("u1", input);
        let turn = Some("almondine-continent:u1".to_string());
        let sha = Some(crate::agent::message_sha256(input));
        assert_eq!(
            project(&mut cursor),
            vec![
                (AgentEventKind::TurnStarted, turn.clone(), sha.clone(), None),
                (
                    AgentEventKind::InputAccepted,
                    turn.clone(),
                    sha.clone(),
                    None
                ),
                (AgentEventKind::TurnStateChanged, turn.clone(), None, None),
            ]
        );

        // Input sent while the turn runs steers it.
        fixture.tool_step("a1");
        fixture.user("u2", "also say three");
        assert_eq!(
            project(&mut cursor),
            vec![(
                AgentEventKind::InputAccepted,
                turn.clone(),
                Some(crate::agent::message_sha256("also say three")),
                None
            )]
        );

        fixture.reply("a2", "done three");
        // Compaction copies an earlier message into the chain again.
        fixture.user("u1", input);
        assert_eq!(
            project(&mut cursor),
            vec![
                (
                    AgentEventKind::AssistantMessage,
                    turn.clone(),
                    None,
                    Some("done three".to_string())
                ),
                (
                    AgentEventKind::TurnFinal,
                    turn.clone(),
                    None,
                    Some("done three".to_string())
                ),
                (AgentEventKind::TurnStateChanged, turn, None, None),
            ]
        );
    }

    #[test]
    #[ignore = "requires WAKTERM_TEST_ZCODE_DB pointing to a real ZCode database"]
    fn zcode_real_database_events() {
        let source = std::path::PathBuf::from(std::env::var_os("WAKTERM_TEST_ZCODE_DB").unwrap());
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("db.sqlite");
        Connection::open_with_flags(&source, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .execute("VACUUM INTO ?1", [db_path.to_string_lossy()])
            .unwrap();
        let session: String = Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT id FROM session ORDER BY time_updated DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let session_path = format!("opencode://session?db={}&id={session}", db_path.display());
        let from_start = ProviderCursor::Opencode(crate::harness::opencode::Cursor {
            source_id: session.clone(),
            last_message_rowid: 0,
            last_message_id: None,
            last_part_rowid: 0,
            last_part_id: None,
            last_final_message_rowid: 0,
        });
        let projected = project_opencode(&session_path, Some(from_start), None).unwrap();
        let count = |kind| {
            projected
                .events
                .iter()
                .filter(|event| event.kind == kind)
                .count()
        };
        let prompts: i64 = Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM message WHERE session_id = ?1
                   AND json_extract(data, '$.role') = 'user'
                   AND json_extract(data, '$.semantics.origin') = 'real_user'",
                [&session],
                |row| row.get(0),
            )
            .unwrap();
        eprintln!(
            "{session}: {} events, {} turns started for {prompts} real prompts, {} assistant messages, {} finals, {} failures",
            projected.events.len(),
            count(AgentEventKind::TurnStarted),
            count(AgentEventKind::AssistantMessage),
            count(AgentEventKind::TurnFinal),
            count(AgentEventKind::ObserverFailure)
        );
        // Injected notifications and reminders do not start turns.
        assert_eq!(count(AgentEventKind::TurnStarted) as i64, prompts);
    }
    use crate::agent::{AgentStatus, AgentTransport, AgentTurnState};
    use std::fs::OpenOptions;
    use std::io::Write;
    use tempfile::TempDir;

    pub(super) fn metadata(harness: &str) -> AgentMetadata {
        AgentMetadata {
            agent_id: format!("agent-{harness}"),
            name: harness.to_string(),
            launch_cmd: harness.to_string(),
            declared_cwd: format!("/tmp/{harness}"),
            adopted_pid: Some(42),
            adopted_start_time: Some(99),
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        }
    }

    fn runtime(
        metadata: &AgentMetadata,
        harness: AgentHarness,
        session_path: String,
    ) -> AgentRuntimeSnapshot {
        let mut runtime = AgentRuntimeSnapshot::new(metadata);
        runtime.harness = harness;
        runtime.transport = AgentTransport::ObservedPty;
        runtime.status = AgentStatus::Idle;
        runtime.turn_state = AgentTurnState::WaitingOnUser;
        runtime.session_path = Some(session_path);
        runtime.alive = true;
        runtime
    }

    fn append(path: &Path, value: &str) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(value.as_bytes()).unwrap();
    }

    fn event_kinds(page: &AgentEventPage) -> Vec<AgentEventKind> {
        page.events.iter().map(|event| event.kind.clone()).collect()
    }

    #[test]
    fn managed_command_approval_is_a_durable_exact_identity_event() {
        let directory = TempDir::new().unwrap();
        let store = AgentEventStore::new(directory.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        let mut metadata = metadata("codex");
        metadata.adopted_pid = None;
        metadata.adopted_start_time = None;
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-approval".into(),
            session_id: "session-approval".into(),
            executable: "codex".into(),
            version: "test".into(),
            tui_args: vec![],
        });
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.transport = AgentTransport::CodexAppServerTui;
        runtime.alive = true;
        let message = serde_json::json!({
            "id": 41,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "thread-approval",
                "turnId": "turn-approval",
                "itemId": "item-approval",
                "command": "scp result host:/tmp/",
                "availableDecisions": ["accept", "cancel"]
            }
        });
        let mut writer = store.writer().unwrap();
        writer
            .observe_codex_app_server_notification(&metadata, &runtime, &message)
            .unwrap();
        let page = store.read_page(0, 100).unwrap();
        let event = page
            .events
            .iter()
            .find(|event| event.kind == AgentEventKind::ApprovalRequested)
            .unwrap();
        let approval = event.approval.as_ref().unwrap();
        assert_eq!(approval.agent_id, metadata.agent_id);
        assert_eq!(approval.incarnation_id, incarnation_id(&metadata).unwrap());
        assert_eq!(approval.command.as_deref(), Some("scp result host:/tmp/"));
        assert_eq!(approval.choices[0].id, "allow_once");
    }

    #[test]
    fn event_stream_is_not_live_until_runtime_start_succeeds() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("events.sqlite3");
        let store = AgentEventStore::new(path.clone());

        assert!(!store.is_live());
        assert!(!path.exists());

        store.start_runtime_epoch().unwrap();
        assert!(store.is_live());
        assert!(path.exists());
    }

    #[test]
    fn persistent_writer_keeps_wal_open_and_skips_unchanged_projection_writes() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("events.sqlite3");
        let wal = PathBuf::from(format!("{}-wal", db.display()));
        let store = AgentEventStore::new(db);
        let metadata = metadata("unknown");
        let runtime = runtime(
            &metadata,
            AgentHarness::Unknown,
            "/tmp/unused-session".to_string(),
        );
        let mut writer = store.writer().unwrap();

        writer.observe_agent(&metadata, &runtime, None).unwrap();
        let changes_after_first_observation = writer.conn.total_changes();
        assert!(wal.exists());

        writer.observe_agent(&metadata, &runtime, None).unwrap();
        assert_eq!(writer.conn.total_changes(), changes_after_first_observation);
        assert!(wal.exists());
    }

    #[test]
    fn persistent_reader_observes_later_writer_commits() {
        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        let metadata = metadata("unknown");
        let runtime = runtime(
            &metadata,
            AgentHarness::Unknown,
            "/tmp/unused-session".to_string(),
        );
        let mut writer = store.writer().unwrap();
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        let first = store.read_page(0, 100).unwrap();
        let after = first.next_after_sequence.unwrap();

        writer
            .record_unavailable(&metadata, Utc::now(), "test_unavailable")
            .unwrap();
        let second = store.read_page(after, 100).unwrap();

        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].lifecycle.as_deref(), Some("unavailable"));
        assert_eq!(second.events[0].reason.as_deref(), Some("test_unavailable"));
    }

    #[test]
    fn event_page_uses_one_snapshot_across_concurrent_retention() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("events.sqlite3");
        let store = AgentEventStore::with_retention_limit(path.clone(), 1);
        store.start_runtime_epoch().unwrap();
        let metadata = metadata("unknown");
        let runtime = runtime(
            &metadata,
            AgentHarness::Unknown,
            "/tmp/unused-session".to_string(),
        );
        let mut writer = store.writer().unwrap();
        writer.observe_agent(&metadata, &runtime, None).unwrap();

        let reader = connect_reader(&path).unwrap();
        let tx = reader.unchecked_transaction().unwrap();
        let snapshot_latest = latest_sequence(&tx).unwrap();
        writer
            .record_unavailable(&metadata, Utc::now(), "test_unavailable")
            .unwrap();

        let cached_latest = AtomicU64::new(0);
        let page = read_page_from_snapshot(&tx, &cached_latest, 0, 100).unwrap();
        assert_eq!(page.status, AgentEventStatus::Ok);
        assert_eq!(page.latest_sequence, snapshot_latest);
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].sequence, snapshot_latest);
        tx.commit().unwrap();

        let current = store.read_page(0, 100).unwrap();
        assert_eq!(current.status, AgentEventStatus::CursorTooOld);
        assert!(current.latest_sequence > snapshot_latest);
    }

    #[test]
    fn blocking_reader_wakes_all_consumers_after_commit() {
        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        let metadata = metadata("unknown");
        let runtime = runtime(
            &metadata,
            AgentHarness::Unknown,
            "/tmp/unused-session".to_string(),
        );
        let mut writer = store.writer().unwrap();
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        let after = store.latest_sequence();
        let ready = Arc::new(std::sync::Barrier::new(5));
        let readers = (0..4)
            .map(|_| {
                let store = store.clone();
                let ready = Arc::clone(&ready);
                thread::spawn(move || {
                    ready.wait();
                    promise::spawn::block_on(store.read_page_wait_async(
                        after,
                        100,
                        Duration::from_secs(1),
                    ))
                    .unwrap()
                })
            })
            .collect::<Vec<_>>();
        ready.wait();
        thread::sleep(Duration::from_millis(20));
        writer
            .record_unavailable(&metadata, Utc::now(), "test_unavailable")
            .unwrap();

        for reader in readers {
            let page = reader.join().unwrap();
            assert_eq!(page.events.len(), 1);
            assert_eq!(page.events[0].reason.as_deref(), Some("test_unavailable"));
        }
    }

    #[test]
    fn codex_records_input_that_starts_or_steers_a_turn() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("codex.jsonl");
        fs::write(
            &session,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-codex\"}}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("codex");
        let runtime = runtime(
            &metadata,
            AgentHarness::Codex,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            concat!(
                "{\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-1\"}}\n",
                "{\"ordinal\":2,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"<environment_context>cwd</environment_context>\"}]}}\n",
                "{\"ordinal\":3,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"fix the build\"}]}}\n",
                "{\"ordinal\":4,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"also run the tests\"}]}}\n"
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();

        let accepted = store
            .read_page(after, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == AgentEventKind::InputAccepted)
            .map(|event| (event.input_sha256.unwrap(), event.turn_id))
            .collect::<Vec<_>>();
        // Injected context is not input; the first message starts the turn
        // and the second steers it.
        assert_eq!(
            accepted,
            vec![
                (
                    crate::agent::message_sha256("fix the build"),
                    Some("turn-1".to_string())
                ),
                (
                    crate::agent::message_sha256("also run the tests"),
                    Some("turn-1".to_string())
                ),
            ]
        );
    }

    #[test]
    fn turn_confirmation_requires_a_new_turn_of_the_exact_incarnation() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("codex.jsonl");
        fs::write(
            &session,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-codex\"}}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        let metadata = metadata("codex");
        let runtime = runtime(
            &metadata,
            AgentHarness::Codex,
            session.to_string_lossy().into(),
        );
        let incarnation = crate::agent_admission::incarnation_id(&metadata).unwrap();
        let mut writer = store.writer().unwrap();
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        let work = crate::agent::message_sha256("work");
        let wait_for = |after: u64, agent_id: &str, incarnation_id: &str, sha256: &str| {
            promise::spawn::block_on(store.wait_for_input(
                "request",
                agent_id,
                incarnation_id,
                Some(sha256),
                false,
                after,
                Duration::from_millis(50),
            ))
            .unwrap()
        };
        let wait = |after: u64, agent_id: &str, incarnation_id: &str, _: Duration| {
            wait_for(after, agent_id, incarnation_id, &work) == InputWait::Recorded
        };
        let short = Duration::from_millis(50);

        // Written input that never starts a turn is not confirmed.
        let before_write = store.latest_sequence();
        assert!(!wait(before_write, &metadata.agent_id, &incarnation, short));

        append(
            &session,
            concat!(
                "{\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-1\"}}\n",
                "{\"ordinal\":2,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"work\"}]}}\n"
            ),
        );
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        assert!(wait(before_write, &metadata.agent_id, &incarnation, short));
        assert!(!wait(
            before_write,
            &metadata.agent_id,
            "other-incarnation",
            short
        ));
        assert!(!wait(before_write, "other-agent", &incarnation, short));
        // Recorded input with another hash, such as earlier text left in the
        // input box submitted together with this input, does not confirm it.
        assert!(matches!(
            wait_for(
                before_write,
                &metadata.agent_id,
                &incarnation,
                &crate::agent::message_sha256("other")
            ),
            InputWait::Pending {
                other_input: true,
                ..
            }
        ));
        // A turn that started before the write does not confirm it.
        assert!(!wait(
            store.latest_sequence(),
            &metadata.agent_id,
            &incarnation,
            short
        ));

        // A turn that starts while admission is waiting confirms it.
        let before_second_write = store.latest_sequence();
        let waiter = {
            let store = store.clone();
            let agent_id = metadata.agent_id.clone();
            let incarnation = incarnation.clone();
            thread::spawn(move || {
                promise::spawn::block_on(store.wait_for_input(
                    "request",
                    &agent_id,
                    &incarnation,
                    Some(&crate::agent::message_sha256("more")),
                    false,
                    before_second_write,
                    Duration::from_secs(5),
                ))
                .unwrap()
                    == InputWait::Recorded
            })
        };
        thread::sleep(Duration::from_millis(50));
        append(
            &session,
            concat!(
                "{\"ordinal\":3,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-1\"}}\n",
                "{\"ordinal\":4,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-2\"}}\n",
                "{\"ordinal\":5,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"more\"}]}}\n"
            ),
        );
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn writer_notification_survives_reader_publishing_sequence_first() {
        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let changed = store.changed.listen();
        store.latest_sequence.store(42, Ordering::Release);

        store.publish_latest_sequence(42);

        promise::spawn::block_on(changed);
    }

    #[test]
    fn persistent_reader_serializes_concurrent_clients() {
        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        let threads = (0..8)
            .map(|_| {
                let store = store.clone();
                thread::spawn(move || {
                    for _ in 0..25 {
                        assert_eq!(
                            store.read_page(0, 100).unwrap().status,
                            AgentEventStatus::Ok
                        );
                    }
                })
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().unwrap();
        }
    }

    #[test]
    fn persistent_reader_initializes_a_missing_store() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("events.sqlite3");
        let store = AgentEventStore::new(path.clone());

        assert_eq!(
            store.read_page(0, 100).unwrap().status,
            AgentEventStatus::Ok
        );
        assert!(path.exists());
    }

    #[test]
    fn codex_events_are_exact_durable_and_restart_resumable() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("codex.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-codex\"}}\n",
                "{\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-baseline\"}}\n"
            ),
        )
        .unwrap();
        let db = temp.path().join("events.sqlite3");
        let store = AgentEventStore::new(db.clone());
        let metadata = metadata("codex");
        let runtime = runtime(
            &metadata,
            AgentHarness::Codex,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let baseline_sequence = store.latest_sequence();

        append(
            &session,
            concat!(
                "{\"ordinal\":2,\"type\":\"event_msg\",\"timestamp\":\"2026-08-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-α\"}}\n",
                "{\"ordinal\":3,\"type\":\"response_item\",\"timestamp\":\"2026-08-17T12:00:01Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"café ✓\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-α\"}}}\n",
                "{\"ordinal\":4,\"type\":\"event_msg\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-α\",\"last_agent_message\":\"café ✓\"}}\n"
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(baseline_sequence, 100).unwrap();
        assert_eq!(page.status, AgentEventStatus::Ok);
        assert_eq!(
            event_kinds(&page),
            vec![
                AgentEventKind::TurnStarted,
                AgentEventKind::TurnStateChanged,
                AgentEventKind::AssistantMessage,
                AgentEventKind::TurnFinal,
                AgentEventKind::TurnStateChanged,
            ]
        );
        assert!(page
            .events
            .iter()
            .all(|event| event.turn_id.as_deref() == Some("turn-α")));
        assert_eq!(
            page.events
                .iter()
                .find(|event| event.kind == AgentEventKind::TurnFinal)
                .and_then(|event| event.text.as_deref()),
            Some("café ✓")
        );
        let last = page.next_after_sequence.unwrap();
        drop(store);

        let reopened = AgentEventStore::new(db);
        reopened.start_runtime_epoch().unwrap();
        assert!(reopened.latest_sequence() > last);
        let restart = reopened.read_page(last, 100).unwrap();
        assert_eq!(restart.events.len(), 1);
        assert_eq!(restart.events[0].kind, AgentEventKind::AgentLifecycle);
        assert_eq!(restart.events[0].lifecycle.as_deref(), Some("unavailable"));
        assert_eq!(restart.events[0].reason.as_deref(), Some("mux_restarted"));
        reopened.observe_agent(&metadata, &runtime).unwrap();
        let resumed = reopened
            .read_page(restart.next_after_sequence.unwrap(), 100)
            .unwrap();
        assert_eq!(resumed.events.len(), 1);
        assert_eq!(resumed.events[0].lifecycle.as_deref(), Some("available"));
    }

    #[test]
    fn rewritten_codex_source_reports_a_gap_and_rebaselines_without_replay() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("codex.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-rewrite\"}}\n",
                "{\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"old-turn\"}}\n"
            ),
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("codex-rewrite");
        let runtime = runtime(
            &metadata,
            AgentHarness::Codex,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        fs::write(
            &session,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-rewrite\"}}\n",
                "{\"ordinal\":9,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"must not replay\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"unrelated-turn\"}}}\n"
            ),
        )
        .unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        assert_eq!(event_kinds(&page), vec![AgentEventKind::ObserverFailure]);
        assert!(page.events[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("new tail baseline")));
    }

    #[test]
    fn oversized_provider_record_reports_gap_and_publishes_later_final() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("codex-oversized.jsonl");
        fs::write(
            &session,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-oversized\"}}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("codex-oversized");
        let runtime = runtime(
            &metadata,
            AgentHarness::Codex,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            concat!(
                "{\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-before-gap\"}}\n",
                "{\"ordinal\":2,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"stale text\"}]}}\n"
            ),
        );
        // Same envelope as the incident's 5,169,128-byte Codex tool output.
        append(&session, &format!("{{\"ordinal\":3,\"type\":\"response_item\",\"payload\":{{\"type\":\"custom_tool_call_output\",\"output\":\"{}\"}}}}\n", "x".repeat(5_169_128)));
        append(&session, concat!(
            "{\"ordinal\":4,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"must not inherit stale turn\"}]}}\n",
            "{\"ordinal\":5,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-after-gap\",\"last_agent_message\":\"exact final\"}}\n"
        ));

        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        assert_eq!(
            event_kinds(&page),
            vec![
                AgentEventKind::TurnStarted,
                AgentEventKind::TurnStateChanged,
                AgentEventKind::AssistantMessage,
                AgentEventKind::ObserverFailure,
                AgentEventKind::ObserverFailure,
                AgentEventKind::TurnFinal,
                AgentEventKind::TurnStateChanged,
            ]
        );
        assert!(page.events[3]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("exceeds the 4194304-byte bound")
                && detail.contains("resumed at the next record")));
        assert_eq!(page.events[5].turn_id.as_deref(), Some("turn-after-gap"));
        assert_eq!(page.events[5].text.as_deref(), Some("exact final"));
        assert_eq!(
            page.events[6].turn_state.as_deref(),
            Some("waiting_on_user")
        );
        let last = page.latest_sequence;
        let reopened = AgentEventStore::new(temp.path().join("events.sqlite3"));
        reopened.observe_agent(&metadata, &runtime).unwrap();
        assert!(reopened.read_page(last, 100).unwrap().events.is_empty());
    }

    #[test]
    #[ignore = "requires WAKTERM_TEST_CODEX_ROLLOUT pointing to the reported provider rollout"]
    fn real_codex_rollout_projects_final_after_oversized_tool_output() {
        let path =
            PathBuf::from(std::env::var_os("WAKTERM_TEST_CODEX_ROLLOUT").expect("rollout path"));
        let initial = project_codex(&path, None).unwrap();
        let ProviderCursor::Codex(mut cursor) = initial.cursor else {
            panic!("Codex cursor")
        };
        cursor.offset = 0;
        cursor.checkpoint_sha256 = checkpoint_sha256(&path, 0).unwrap();
        cursor.current_turn_id = None;
        cursor.last_assistant_text = None;
        let projected = project_codex(&path, Some(ProviderCursor::Codex(cursor))).unwrap();
        assert!(projected.events.iter().any(|event| {
            event.kind == AgentEventKind::ObserverFailure
                && event
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("resumed at the next record"))
        }));
        let terminal = projected
            .events
            .iter()
            .find(|event| {
                event.kind == AgentEventKind::TurnFinal
                    && event.turn_id.as_deref() == Some("01a0b363-569f-7b40-833d-62e7c68ed841")
            })
            .expect("reported turn's completion survives the earlier oversized record");
        assert_eq!(terminal.outcome.as_deref(), Some("completed"));
        assert!(terminal
            .text
            .as_deref()
            .is_some_and(|text| text.starts_with("This is the earlier `b04c73cc` direction")));
    }

    #[test]
    fn oversized_partial_record_waits_for_newline_and_clears_cached_text() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("partial.jsonl");
        fs::write(
            &session,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"partial\"}}\n",
        )
        .unwrap();
        let initial = project_codex(&session, None).unwrap();
        let ProviderCursor::Codex(mut cursor) = initial.cursor else {
            panic!("Codex cursor")
        };
        cursor.current_turn_id = Some("stale-turn".to_string());
        cursor.last_assistant_text = Some("stale reply".to_string());
        let baseline = cursor.offset;
        append(
            &session,
            &format!(
                "{{\"padding\":\"{}\"}}",
                "x".repeat(MAX_PROVIDER_RECORD_BYTES as usize)
            ),
        );
        let partial = project_codex(&session, Some(ProviderCursor::Codex(cursor))).unwrap();
        assert!(partial.events.is_empty());
        let ProviderCursor::Codex(cursor) = &partial.cursor else {
            panic!("Codex cursor")
        };
        assert_eq!(cursor.offset, baseline);
        append(&session, "\n{\"ordinal\":2,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"exact-turn\"}}\n");
        let complete = project_codex(&session, Some(partial.cursor)).unwrap();
        assert_eq!(complete.events.len(), 3);
        assert_eq!(complete.events[0].kind, AgentEventKind::ObserverFailure);
        assert_eq!(complete.events[1].kind, AgentEventKind::TurnFinal);
        assert_eq!(complete.events[1].turn_id.as_deref(), Some("exact-turn"));
        assert!(complete.events[1].text.is_none());
        let ProviderCursor::Codex(cursor) = complete.cursor else {
            panic!("Codex cursor")
        };
        assert_eq!(cursor.offset, fs::metadata(&session).unwrap().len());
    }

    #[test]
    fn claude_projects_plans_messages_and_finals() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            concat!(
                "{\"type\":\"user\",\"uuid\":\"claude-turn-1\",\"sessionId\":\"session-claude\",\"timestamp\":\"2026-08-17T12:00:00Z\",\"message\":{\"content\":\"work\"}}\n",
                "{\"type\":\"assistant\",\"uuid\":\"claude-plan\",\"sessionId\":\"session-claude\",\"timestamp\":\"2026-08-17T12:00:01Z\",\"message\":{\"id\":\"msg-plan\",\"model\":\"claude\",\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\",\"name\":\"ExitPlanMode\",\"input\":{\"plan\":\"Inspect then test.\"}}]}}\n",
                "{\"type\":\"user\",\"uuid\":\"claude-tool-result\",\"sessionId\":\"session-claude\",\"timestamp\":\"2026-08-17T12:00:01Z\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"tool-1\",\"content\":\"done\"}]}}\n",
                "{\"type\":\"assistant\",\"uuid\":\"claude-final-thinking\",\"sessionId\":\"session-claude\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"message\":{\"id\":\"msg-final\",\"model\":\"claude-haiku-4-5\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"\"}]}}\n",
                "{\"type\":\"assistant\",\"uuid\":\"claude-final-text\",\"parentUuid\":\"claude-final-thinking\",\"sessionId\":\"session-claude\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"message\":{\"id\":\"msg-final\",\"model\":\"claude-haiku-4-5\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"done ✓\"}]}}\n"
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        assert!(event_kinds(&page).contains(&AgentEventKind::Plan));
        assert!(event_kinds(&page).contains(&AgentEventKind::AssistantMessage));
        assert!(event_kinds(&page).contains(&AgentEventKind::TurnFinal));
        assert_eq!(
            page.events
                .iter()
                .filter(|event| event.kind == AgentEventKind::TurnStarted)
                .count(),
            1
        );
        assert_eq!(
            page.events
                .iter()
                .filter(|event| event.kind == AgentEventKind::TurnFinal)
                .count(),
            1
        );
        assert_eq!(
            page.events
                .iter()
                .find(|event| event.kind == AgentEventKind::TurnFinal)
                .and_then(|event| event.text.as_deref()),
            Some("done ✓")
        );
        assert!(page
            .events
            .iter()
            .all(|event| event.turn_id.as_deref() == Some("claude-turn-1")));
    }

    #[test]
    fn turn_started_carries_the_hash_of_the_input_that_started_it() {
        let started = |page: &AgentEventPage| {
            page.events
                .iter()
                .filter(|event| event.kind == AgentEventKind::TurnStarted)
                .map(|event| (event.turn_id.clone().unwrap(), event.input_sha256.clone()))
                .collect::<Vec<_>>()
        };
        let hash = |text: &str| Some(crate::agent::message_sha256(text));

        // Claude stores a paste inside a wrapper; the hash covers its text.
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(&session, "{\"type\":\"mode\",\"sessionId\":\"s\"}\n").unwrap();
        let store = AgentEventStore::new(temp.path().join("claude.sqlite3"));
        let claude = metadata("claude");
        let claude_runtime = runtime(
            &claude,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&claude, &claude_runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            &format!(
                "{}\n",
                serde_json::json!({"type":"user","uuid":"claude-turn","sessionId":"s",
                    "timestamp":"2026-10-04T12:00:00Z","message":{"content":
                    "\n\n<pasted_content id=\"0551\">\nsummarize\n</pasted_content id=\"0551\">\n"}})
            ),
        );
        store.observe_agent(&claude, &claude_runtime).unwrap();
        assert_eq!(
            started(&store.read_page(after, 100).unwrap()),
            vec![("claude-turn".to_string(), hash("summarize"))]
        );

        // Codex records input after task_started; the start waits for the
        // first input that is not injected context.
        let session = temp.path().join("codex.jsonl");
        fs::write(
            &session,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s\"}}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("codex.sqlite3"));
        let codex = metadata("codex");
        let codex_runtime = runtime(
            &codex,
            AgentHarness::Codex,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&codex, &codex_runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            "{\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-1\"}}\n",
        );
        store.observe_agent(&codex, &codex_runtime).unwrap();
        assert!(started(&store.read_page(after, 100).unwrap()).is_empty());
        append(
            &session,
            concat!(
                "{\"ordinal\":2,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"<environment_context>cwd</environment_context>\"}]}}\n",
                "{\"ordinal\":3,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"fix the build\"}]}}\n",
                "{\"ordinal\":4,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-1\",\"last_agent_message\":\"done\"}}\n",
                // A turn that records no input still starts before its final.
                "{\"ordinal\":5,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-2\"}}\n",
                "{\"ordinal\":6,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-2\",\"last_agent_message\":\"compacted\"}}\n"
            ),
        );
        store.observe_agent(&codex, &codex_runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        assert_eq!(
            started(&page),
            vec![
                ("turn-1".to_string(), hash("fix the build")),
                ("turn-2".to_string(), None)
            ]
        );
        let kinds = event_kinds(&page);
        let first_start = kinds
            .iter()
            .position(|kind| *kind == AgentEventKind::TurnStarted);
        let first_final = kinds
            .iter()
            .position(|kind| *kind == AgentEventKind::TurnFinal);
        assert!(first_start < first_final);
    }

    #[test]
    fn agy_projects_a_turn_a_system_notice_starts_and_an_empty_final() {
        let temp = TempDir::new().unwrap();
        let logs = temp
            .path()
            .join("brain")
            .join("conversation-3")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let record = |step: u64, kind: &str, status: &str, fields: serde_json::Value| {
            let mut record = serde_json::json!({"step_index": step, "type": kind,
                "status": status, "created_at": "2026-10-05T06:00:00Z"});
            record
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            record.to_string() + "\n"
        };
        let session = logs.join("transcript.jsonl");
        fs::write(&session, "").unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("agy-notice");
        let runtime = runtime(
            &metadata,
            AgentHarness::Agy,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            &(record(
                1,
                "USER_INPUT",
                "DONE",
                serde_json::json!({"content": "<USER_REQUEST>\nscan\n</USER_REQUEST>"}),
            ) + &record(
                2,
                "GENERIC",
                "ERROR",
                serde_json::json!({"content": "failed"}),
            ) + &record(
                3,
                "PLANNER_RESPONSE",
                "DONE",
                serde_json::json!({"content": "Launched."}),
            ) + &record(
                4,
                "SYSTEM_MESSAGE",
                "DONE",
                serde_json::json!({"content": "The scan finished."}),
            ) + &record(
                5,
                "PLANNER_RESPONSE",
                "DONE",
                serde_json::json!({"content": ""}),
            )),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        let of_kind = |kind: AgentEventKind| {
            page.events
                .iter()
                .filter(|event| event.kind == kind)
                .collect::<Vec<_>>()
        };
        // The error step ends nothing; the response without tool calls ends
        // the user's turn, and the notice starts one that its empty
        // response ends without a final answer.
        let started = of_kind(AgentEventKind::TurnStarted);
        let finals = of_kind(AgentEventKind::TurnFinal);
        assert_eq!(
            started
                .iter()
                .map(|event| event.turn_id.as_deref())
                .collect::<Vec<_>>(),
            [Some("conversation-3:1"), Some("conversation-3:4")]
        );
        assert!(started[0].input_sha256.is_some());
        assert_eq!(started[1].input_sha256, None);
        assert_eq!(
            finals
                .iter()
                .map(|event| (event.turn_id.as_deref(), event.text.as_deref()))
                .collect::<Vec<_>>(),
            [
                (Some("conversation-3:1"), Some("Launched.")),
                (Some("conversation-3:4"), None)
            ]
        );
    }

    #[test]
    fn an_input_names_the_one_pending_request_it_matches() {
        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("bound");
        let incarnation = incarnation_id(&metadata).unwrap();
        let mut writer = store.writer().unwrap();
        let record = |writer: &mut AgentEventWriter, key: &str, text: &str| {
            let tx = writer.conn.transaction().unwrap();
            insert_event(
                &tx,
                &metadata.agent_id,
                &incarnation,
                input_accepted(
                    key.to_string(),
                    Utc::now(),
                    Some("turn".to_string()),
                    text,
                    AgentInputRole::Start,
                ),
            )
            .unwrap();
            tx.commit().unwrap();
        };
        store
            .register_pending_input("request-a", &metadata.agent_id, &incarnation, "alpha")
            .unwrap();
        store
            .register_pending_input("request-b", &metadata.agent_id, &incarnation, "beta")
            .unwrap();
        // A request of an earlier incarnation can no longer be this input.
        store
            .register_pending_input("request-old", &metadata.agent_id, "earlier", "gamma")
            .unwrap();
        // Two requests with equal input cannot be told apart.
        store
            .register_pending_input("request-c1", &metadata.agent_id, &incarnation, "same")
            .unwrap();
        store
            .register_pending_input("request-c2", &metadata.agent_id, &incarnation, "same")
            .unwrap();
        record(&mut writer, "input-beta", "beta");
        record(&mut writer, "input-gamma", "gamma");
        record(&mut writer, "input-same", "same");
        record(&mut writer, "input-alpha", "alpha");
        // Input typed by hand that matches nothing names nothing, and a
        // request is named once.
        record(&mut writer, "input-alpha-again", "alpha");

        let named = store
            .read_page(0, 100)
            .unwrap()
            .events
            .into_iter()
            .map(|event| (event.input_role, event.request_id))
            .collect::<Vec<_>>();
        let start = Some(AgentInputRole::Start);
        assert_eq!(
            named,
            [
                (start, Some("request-b".to_string())),
                (start, None),
                (start, None),
                (start, Some("request-a".to_string())),
                (start, None),
            ]
        );
    }

    #[test]
    fn a_message_with_a_few_characters_typed_beside_it_is_still_that_message() {
        let message = "Should the reset be a separate button? you decide";
        for (input, whole) in [
            (format!("{message}is"), true),
            (format!("ok {message}\n"), true),
            (message.to_string(), false),
            // Part of it is missing.
            (
                "Should the reset be a separate button? y".to_string(),
                false,
            ),
            (format!("{}xxis", &message[..message.len() - 2]), false),
            // Too much for keys that slipped in.
            (format!("{message} and also change the colour"), false),
        ] {
            assert_eq!(holds_with_little_more(&input, message), whole, "{input}");
        }
        // Somebody's own "ok thanks" is not the message "ok".
        assert!(!holds_with_little_more("ok thanks", "ok"));

        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("beside");
        let incarnation = incarnation_id(&metadata).unwrap();
        let wait = |input: &str, request: &str, message: &str| {
            store
                .register_pending_input(request, &metadata.agent_id, &incarnation, message)
                .unwrap();
            let after = store.read_page(0, 100).unwrap().latest_sequence;
            let mut writer = store.writer().unwrap();
            let tx = writer.conn.transaction().unwrap();
            let event = input_accepted(
                format!("{request}:input"),
                Utc::now(),
                Some("turn".to_string()),
                input,
                AgentInputRole::Start,
            );
            insert_event(&tx, &metadata.agent_id, &incarnation, event).unwrap();
            let latest = latest_sequence(&tx).unwrap();
            tx.commit().unwrap();
            store.publish_latest_sequence(latest);
            promise::spawn::block_on(store.wait_for_input(
                request,
                &metadata.agent_id,
                &incarnation,
                Some(&crate::agent::message_sha256(message)),
                false,
                after,
                Duration::from_millis(200),
            ))
            .unwrap()
        };
        assert_eq!(
            wait(&format!("{message}is"), "beside-a", message),
            InputWait::RecordedWithMore
        );
        assert_eq!(wait(message, "beside-b", message), InputWait::Recorded);
        assert!(matches!(
            wait(
                "Should the reset be a separate button? y",
                "beside-c",
                message
            ),
            InputWait::Pending {
                other_input: true,
                ..
            }
        ));
    }

    #[test]
    fn a_turn_running_when_a_session_is_first_followed_starts_there() {
        let temp = TempDir::new().unwrap();
        let logs = temp
            .path()
            .join("brain")
            .join("conversation-7")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let record = |step: u64, kind: &str, fields: serde_json::Value| {
            let mut record = serde_json::json!({"step_index": step, "type": kind,
                "status": "DONE", "created_at": Utc::now().to_rfc3339()});
            record
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            record.to_string() + "\n"
        };
        // agy creates its session with the first input, which then leads to
        // the agent's adoption, so the input is already there when the store
        // first follows the session.
        let session = logs.join("transcript.jsonl");
        fs::write(
            &session,
            record(
                0,
                "USER_INPUT",
                serde_json::json!({"content": "<USER_REQUEST>\nhello\n</USER_REQUEST>"}),
            ),
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("agy-first");
        let runtime = runtime(
            &metadata,
            AgentHarness::Agy,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        append(
            &session,
            &record(
                1,
                "PLANNER_RESPONSE",
                serde_json::json!({"content": "hello"}),
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        // Following it again does not start the turn twice.
        store.observe_agent(&metadata, &runtime).unwrap();

        let turn_events = store
            .read_page(0, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.turn_id.is_some())
            .map(|event| (event.kind, event.turn_id.unwrap()))
            .collect::<Vec<_>>();
        let turn = "conversation-7:0".to_string();
        assert_eq!(
            turn_events,
            [
                (AgentEventKind::TurnStarted, turn.clone()),
                (AgentEventKind::TurnStateChanged, turn.clone()),
                (AgentEventKind::AssistantMessage, turn.clone()),
                (AgentEventKind::TurnFinal, turn.clone()),
                (AgentEventKind::TurnStateChanged, turn),
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_agy_session_its_process_created_is_read_from_its_first_input() {
        let temp = TempDir::new().unwrap();
        let logs = temp
            .path()
            .join("brain")
            .join("conversation-8")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        // The agent's process is this one, which started before agy created
        // the session with the first input, as a prompt admitted to a fresh
        // agy does.
        let mut metadata = metadata("agy-fresh");
        let pid = std::process::id();
        metadata.adopted_pid = Some(pid);
        metadata.adopted_start_time = Some(
            procinfo::LocalProcessInfo::with_root_pid(pid)
                .unwrap()
                .start_time,
        );
        let session = logs.join("transcript.jsonl");
        fs::write(
            &session,
            serde_json::json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE",
                "created_at": Utc::now().to_rfc3339(),
                "content": "<USER_REQUEST>\nhi\n</USER_REQUEST>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection`.\n</USER_SETTINGS_CHANGE>"})
            .to_string()
                + "\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let runtime = runtime(
            &metadata,
            AgentHarness::Agy,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();

        let turn = "conversation-8:0".to_string();
        let events = store
            .read_page(0, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.turn_id.as_deref() == Some(turn.as_str()))
            .map(|event| (event.kind, event.input_sha256))
            .collect::<Vec<_>>();
        // The turn starts once, with the input that admission waits for.
        assert_eq!(
            events,
            [
                (
                    AgentEventKind::TurnStarted,
                    Some(crate::agent::message_sha256("hi"))
                ),
                (
                    AgentEventKind::InputAccepted,
                    Some(crate::agent::message_sha256("hi"))
                ),
                (AgentEventKind::TurnStateChanged, None),
            ]
        );
    }

    #[test]
    fn agy_projects_one_turn_through_a_background_task_and_ends_a_stale_wait() {
        let temp = TempDir::new().unwrap();
        let logs = temp
            .path()
            .join("brain")
            .join("conversation-5")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let now = Utc::now();
        let record = |step: u64,
                      kind: &str,
                      status: &str,
                      minutes_ago: i64,
                      fields: serde_json::Value| {
            let mut record = serde_json::json!({"step_index": step, "type": kind,
                "status": status, "created_at": (now - chrono::Duration::minutes(minutes_ago)).to_rfc3339()});
            record
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            record.to_string() + "\n"
        };
        let session = logs.join("transcript.jsonl");
        fs::write(&session, "").unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("agy-background");
        let runtime = runtime(
            &metadata,
            AgentHarness::Agy,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        // A background task the turn waits for, then its notice and the
        // final answer: one turn, ended by the final answer.
        append(
            &session,
            &(record(
                1,
                "USER_INPUT",
                "DONE",
                1,
                serde_json::json!({"content": "<USER_REQUEST>\nrun it\n</USER_REQUEST>"}),
            ) + &record(
                2,
                "GENERIC",
                "RUNNING",
                1,
                serde_json::json!({"content": "background"}),
            ) + &record(
                3,
                "PLANNER_RESPONSE",
                "DONE",
                1,
                serde_json::json!({"content": "Waiting."}),
            ) + &record(
                4,
                "SYSTEM_MESSAGE",
                "DONE",
                0,
                serde_json::json!({"content": "done"}),
            ) + &record(
                5,
                "PLANNER_RESPONSE",
                "DONE",
                0,
                serde_json::json!({"content": "finished"}),
            )),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        let finals = page
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::TurnFinal)
            .map(|event| (event.turn_id.as_deref(), event.text.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(finals, [(Some("conversation-5:1"), Some("finished"))]);

        // A wait whose notice does not come within the limit ends the turn
        // with its interim answer.
        let after = store.latest_sequence();
        append(
            &session,
            &(record(
                6,
                "USER_INPUT",
                "DONE",
                45,
                serde_json::json!({"content": "<USER_REQUEST>\nagain\n</USER_REQUEST>"}),
            ) + &record(
                7,
                "GENERIC",
                "RUNNING",
                45,
                serde_json::json!({"content": "background"}),
            ) + &record(
                8,
                "PLANNER_RESPONSE",
                "DONE",
                44,
                serde_json::json!({"content": "Started it."}),
            )),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        let finals = page
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::TurnFinal)
            .map(|event| (event.turn_id.as_deref(), event.text.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(finals, [(Some("conversation-5:6"), Some("Started it."))]);

        // Read in one pass, a notice after the limit still finds the turn
        // ended at the limit, and starts one of its own.
        let after = store.latest_sequence();
        append(
            &session,
            &(record(
                9,
                "USER_INPUT",
                "DONE",
                31,
                serde_json::json!({"content": "<USER_REQUEST>\nonce more\n</USER_REQUEST>"}),
            ) + &record(
                10,
                "GENERIC",
                "RUNNING",
                31,
                serde_json::json!({"content": "background"}),
            ) + &record(
                11,
                "PLANNER_RESPONSE",
                "DONE",
                31,
                serde_json::json!({"content": "Running it."}),
            ) + &record(
                12,
                "SYSTEM_MESSAGE",
                "DONE",
                0,
                serde_json::json!({"content": "done"}),
            ) + &record(
                13,
                "PLANNER_RESPONSE",
                "DONE",
                0,
                serde_json::json!({"content": "It finished."}),
            )),
        );
        // Not read since the 30 minutes ran out: the steps carry the time.
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        let finals = page
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::TurnFinal)
            .map(|event| (event.turn_id.as_deref(), event.text.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            finals,
            [
                (Some("conversation-5:9"), Some("Running it.")),
                (Some("conversation-5:12"), Some("It finished."))
            ]
        );

        // A command run in the background is waited for too, and a turn
        // whose wait runs out after an interim answer without text ends
        // without a final answer, though an earlier response had text.
        let after = store.latest_sequence();
        append(
            &session,
            &(record(
                14,
                "USER_INPUT",
                "DONE",
                0,
                serde_json::json!({"content": "<USER_REQUEST>\nbuild it\n</USER_REQUEST>"}),
            ) + &record(
                15,
                "PLANNER_RESPONSE",
                "DONE",
                0,
                serde_json::json!({"content": "Building it.", "tool_calls": [{"name": "run_command"}]}),
            ) + &record(
                16,
                "RUN_COMMAND",
                "RUNNING",
                0,
                serde_json::json!({"content": "Tool is running as a background task"}),
            ) + &record(17, "PLANNER_RESPONSE", "DONE", 0, serde_json::json!({}))),
        );
        let finals = |store: &AgentEventStore| {
            store
                .read_page(after, 100)
                .unwrap()
                .events
                .into_iter()
                .filter(|event| event.kind == AgentEventKind::TurnFinal)
                .map(|event| (event.turn_id, event.text))
                .collect::<Vec<_>>()
        };
        store.observe_agent(&metadata, &runtime).unwrap();
        assert!(finals(&store).is_empty());
        crate::harness::agy::TEST_NOW
            .with(|clock| clock.set(Some(now + chrono::Duration::minutes(31))));
        store.observe_agent(&metadata, &runtime).unwrap();
        crate::harness::agy::TEST_NOW.with(|clock| clock.set(None));
        assert_eq!(
            finals(&store),
            [(Some("conversation-5:14".to_string()), None)]
        );
    }

    #[test]
    fn agy_projects_turns_from_the_full_step_log() {
        let temp = TempDir::new().unwrap();
        let logs = temp
            .path()
            .join("brain")
            .join("conversation-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let record = |step: u64, kind: &str, fields: serde_json::Value| {
            let mut record = serde_json::json!({"step_index": step, "source": "MODEL",
                "type": kind, "status": "DONE", "created_at": "2026-10-05T06:00:00Z"});
            record
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            record.to_string() + "\n"
        };
        let reply = "The logs show two timeouts.";
        // The bound transcript truncates long fields; its full sibling does not.
        let session = logs.join("transcript.jsonl");
        let full = logs.join("transcript_full.jsonl");
        let earlier = record(
            0,
            "USER_INPUT",
            serde_json::json!({"content": "<USER_REQUEST>\nhi\n</USER_REQUEST>"}),
        ) + &record(
            1,
            "PLANNER_RESPONSE",
            serde_json::json!({"content": "hello"}),
        );
        fs::write(&session, &earlier).unwrap();
        fs::write(&full, &earlier).unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("agy");
        let runtime = runtime(
            &metadata,
            AgentHarness::Agy,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();

        append(
            &full,
            &(record(
                10,
                "USER_INPUT",
                serde_json::json!({"content": "<USER_REQUEST>\nsummarize the logs\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"}),
            ) + &record(
                11,
                "PLANNER_RESPONSE",
                serde_json::json!({"content": "Reading them.", "tool_calls": [{"name": "view_file"}]}),
            ) + &record(12, "VIEW_FILE", serde_json::json!({"content": "log text"}))
                + &record(
                    13,
                    "FINISH",
                    serde_json::json!({"content": "Task is complete."}),
                )
                + &record(
                    14,
                    "PLANNER_RESPONSE",
                    serde_json::json!({"content": reply}),
                )),
        );
        append(
            &session,
            &record(
                14,
                "PLANNER_RESPONSE",
                serde_json::json!({"content": "The logs", "truncated_fields": ["content"]}),
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();

        let events = store.read_page(after, 100).unwrap().events;
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.clone())
                .collect::<Vec<_>>(),
            vec![
                AgentEventKind::TurnStarted,
                AgentEventKind::InputAccepted,
                AgentEventKind::TurnStateChanged,
                AgentEventKind::AssistantMessage,
                AgentEventKind::AssistantMessage,
                AgentEventKind::TurnFinal,
                AgentEventKind::TurnStateChanged,
            ]
        );
        assert!(events
            .iter()
            .all(|event| event.turn_id.as_deref() == Some("conversation-1:10")));
        let sha256 = crate::agent::message_sha256("summarize the logs");
        assert_eq!(events[0].input_sha256.as_deref(), Some(sha256.as_str()));
        assert_eq!(events[1].input_sha256.as_deref(), Some(sha256.as_str()));
        assert_eq!(events[5].outcome.as_deref(), Some("completed"));
        assert_eq!(events[5].text.as_deref(), Some(reply));
    }

    #[test]
    fn claude_records_input_that_starts_a_turn_or_is_queued_into_one() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        let line = |value: serde_json::Value| value.to_string() + "\n";
        append(
            &session,
            &[
                line(serde_json::json!({"type":"user","uuid":"turn-1","sessionId":"session-claude",
                    "timestamp":"2026-10-07T10:00:00Z","message":{"content":"<pasted_content id=\"1\">\nwork\n</pasted_content id=\"1\">"}})),
                line(serde_json::json!({"type":"queue-operation","operation":"enqueue",
                    "timestamp":"2026-10-07T10:00:02Z","sessionId":"session-claude",
                    "content":"<task-notification>done</task-notification>"})),
                line(serde_json::json!({"type":"queue-operation","operation":"enqueue",
                    "timestamp":"2026-10-07T10:00:03Z","sessionId":"session-claude",
                    "content":"<pasted_content id=\"2\">\nalso check stderr\n</pasted_content id=\"2\">"})),
            ]
            .concat(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();

        let accepted = store
            .read_page(after, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == AgentEventKind::InputAccepted)
            .map(|event| (event.input_sha256.unwrap(), event.turn_id, event.reason))
            .collect::<Vec<_>>();
        // The notification is not input; the steer joins the running turn.
        assert_eq!(
            accepted,
            vec![
                (
                    crate::agent::message_sha256("work"),
                    Some("turn-1".to_string()),
                    None
                ),
                (
                    crate::agent::message_sha256("also check stderr"),
                    Some("turn-1".to_string()),
                    Some("queued".to_string())
                ),
            ]
        );
    }

    #[test]
    fn invalid_complete_provider_line_is_reported_once_and_skipped() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        // A write cut short by a full disk, with the next record appended to
        // the same line.
        append(
            &session,
            concat!(
                "{\"parentUuid\":\"a\",\"command\":\"cat runs-{\"parentUuid\":\"b\",\"type\":\"system\"}\n",
                "{\"type\":\"user\",\"uuid\":\"turn-after\",\"sessionId\":\"session-claude\",",
                "\"timestamp\":\"2026-10-08T02:51:00Z\",\"message\":{\"content\":\"after the gap\"}}\n"
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();

        let page = store.read_page(after, 100).unwrap();
        let failures = page
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::ObserverFailure)
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 1);
        assert!(failures[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("not valid JSON")
                && detail.contains("resumed at the next record")));
        assert!(page
            .events
            .iter()
            .any(|event| event.kind == AgentEventKind::InputAccepted
                && event.input_sha256.as_deref()
                    == Some(crate::agent::message_sha256("after the gap").as_str())));

        let last = page.latest_sequence;
        store.observe_agent(&metadata, &runtime).unwrap();
        assert!(store.read_page(last, 100).unwrap().events.is_empty());
    }

    #[test]
    fn history_copied_into_a_new_claude_session_file_is_not_reported_again() {
        let temp = TempDir::new().unwrap();
        let first = temp.path().join("first.jsonl");
        let second = temp.path().join("second.jsonl");
        let line = |value: serde_json::Value| value.to_string() + "\n";
        let user = |session: &str, uuid: &str, at: &str, text: &str| {
            line(
                serde_json::json!({"type":"user","uuid":uuid,"promptId":uuid,
                "sessionId":session,"timestamp":at,"message":{"content":text}}),
            )
        };
        let reply = |session: &str, uuid: &str, at: &str| {
            line(
                serde_json::json!({"type":"assistant","uuid":uuid,"sessionId":session,
                "timestamp":at,"message":{"id":uuid,"model":"claude","stop_reason":"end_turn",
                "content":[{"type":"text","text":"done"}]}}),
            )
        };
        fs::write(&first, "{\"type\":\"mode\",\"sessionId\":\"first\"}\n").unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let observe = |path: &Path| {
            store
                .observe_agent(
                    &metadata,
                    &runtime(
                        &metadata,
                        AgentHarness::Claude,
                        path.to_string_lossy().into(),
                    ),
                )
                .unwrap()
        };
        observe(&first);
        let old = (Utc::now() - chrono::Duration::days(3)).to_rfc3339();
        append(
            &first,
            &[
                user("first", "turn-old", &old, "old work"),
                reply("first", "reply-old", &old),
            ]
            .concat(),
        );
        observe(&first);
        let after_switch = store.latest_sequence();

        // Claude moves the session to a new file, which it then fills with
        // the conversation so far before the next turn.
        fs::write(&second, "{\"type\":\"mode\",\"sessionId\":\"second\"}\n").unwrap();
        observe(&second);
        let now = Utc::now().to_rfc3339();
        append(
            &second,
            &[
                user("second", "turn-old", &old, "old work"),
                reply("second", "reply-old", &old),
                user("second", "turn-new", &now, "new work"),
                reply("second", "reply-new", &now),
            ]
            .concat(),
        );
        observe(&second);

        let turns = store
            .read_page(after_switch, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    AgentEventKind::TurnStarted | AgentEventKind::TurnFinal
                )
            })
            .map(|event| (event.kind, event.turn_id.unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            turns,
            [
                (AgentEventKind::TurnStarted, "turn-new".to_string()),
                (AgentEventKind::TurnFinal, "turn-new".to_string()),
            ]
        );
    }

    #[test]
    fn a_clear_recorded_in_the_new_session_file_is_reported_as_input() {
        let temp = TempDir::new().unwrap();
        let first = temp.path().join("first.jsonl");
        let second = temp.path().join("second.jsonl");
        let line = |value: serde_json::Value| value.to_string() + "\n";
        let before = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        fs::write(
            &first,
            [
                line(serde_json::json!({"type":"mode","sessionId":"first"})),
                line(
                    serde_json::json!({"type":"user","uuid":"turn-1","sessionId":"first",
                    "timestamp":before,"message":{"content":"work"}}),
                ),
                line(
                    serde_json::json!({"type":"assistant","uuid":"reply-1","sessionId":"first",
                    "timestamp":before,"message":{"id":"reply-1","model":"claude",
                    "stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}),
                ),
            ]
            .concat(),
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let observe = |path: &Path| {
            store
                .observe_agent(
                    &metadata,
                    &runtime(
                        &metadata,
                        AgentHarness::Claude,
                        path.to_string_lossy().into(),
                    ),
                )
                .unwrap()
        };
        observe(&first);
        append(
            &first,
            &line(
                serde_json::json!({"type":"user","uuid":"turn-2","sessionId":"first",
                "timestamp":Utc::now().to_rfc3339(),"message":{"content":"more"}}),
            ),
        );
        observe(&first);
        let after = store.latest_sequence();

        // /clear starts a new session file and records the command in it
        // before the observer sees the switch.
        fs::write(
            &second,
            [
                line(serde_json::json!({"type":"mode","sessionId":"second"})),
                line(serde_json::json!({"type":"user","uuid":"clear","sessionId":"second",
                    "timestamp":(Utc::now() + chrono::Duration::seconds(1)).to_rfc3339(),
                    "message":{"content":"<command-name>/clear</command-name>\n<command-message>clear</command-message>\n<command-args></command-args>"}})),
            ]
            .concat(),
        )
        .unwrap();
        observe(&second);

        let accepted = store
            .read_page(after, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == AgentEventKind::InputAccepted)
            .map(|event| (event.input_sha256.unwrap(), event.reason))
            .collect::<Vec<_>>();
        assert_eq!(
            accepted,
            [(
                crate::agent::message_sha256("/clear"),
                Some("command".to_string())
            )]
        );
    }

    #[test]
    fn claude_compaction_summary_continues_the_running_turn() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        let line = |value: serde_json::Value| value.to_string() + "\n";
        append(
            &session,
            &[
                line(serde_json::json!({"type":"user","uuid":"turn-1","promptId":"prompt-1",
                    "sessionId":"session-claude","timestamp":"2026-10-12T02:33:21Z",
                    "message":{"content":"investigate"}})),
                line(serde_json::json!({"type":"system","subtype":"compact_boundary",
                    "sessionId":"session-claude","timestamp":"2026-10-12T02:35:11Z",
                    "compactMetadata":{"trigger":"auto"}})),
                line(serde_json::json!({"type":"user","uuid":"summary","promptId":"prompt-1",
                    "isCompactSummary":true,"isVisibleInTranscriptOnly":true,
                    "sessionId":"session-claude","timestamp":"2026-10-12T02:35:11Z",
                    "message":{"content":"This session is being continued from a previous conversation."}})),
                line(serde_json::json!({"type":"assistant","uuid":"final","sessionId":"session-claude",
                    "timestamp":"2026-10-12T02:40:00Z","message":{"id":"final","model":"claude",
                    "stop_reason":"end_turn","content":[{"type":"text","text":"found it"}]}})),
            ]
            .concat(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();

        let events = store.read_page(after, 100).unwrap().events;
        let turns = |kind: AgentEventKind| {
            events
                .iter()
                .filter(|event| event.kind == kind)
                .map(|event| event.turn_id.as_deref())
                .collect::<Vec<_>>()
        };
        assert_eq!(turns(AgentEventKind::TurnStarted), [Some("turn-1")]);
        assert_eq!(turns(AgentEventKind::TurnFinal), [Some("turn-1")]);
    }

    #[test]
    fn claude_turn_resumes_after_a_skipped_line_when_its_prompt_continues() {
        // (prompt of the tool result after the gap, turn expected for the final)
        for (tool_prompt, expected_turn) in [("prompt-1", Some("turn-1")), ("prompt-2", None)] {
            let temp = TempDir::new().unwrap();
            let session = temp.path().join("claude.jsonl");
            fs::write(
                &session,
                "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
            )
            .unwrap();
            let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
            let metadata = metadata("claude");
            let runtime = runtime(
                &metadata,
                AgentHarness::Claude,
                session.to_string_lossy().into(),
            );
            store.observe_agent(&metadata, &runtime).unwrap();
            let after = store.latest_sequence();
            let line = |value: serde_json::Value| value.to_string() + "\n";
            let assistant = |uuid: &str, stop: &str, text: &str| {
                line(
                    serde_json::json!({"type":"assistant","uuid":uuid,"sessionId":"session-claude",
                    "timestamp":"2026-10-07T21:30:00Z","message":{"id":uuid,"model":"claude",
                    "stop_reason":stop,"content":[{"type":"text","text":text}]}}),
                )
            };
            append(
                &session,
                &[
                    line(serde_json::json!({"type":"user","uuid":"turn-1","promptId":"prompt-1",
                        "sessionId":"session-claude","timestamp":"2026-10-07T21:29:00Z",
                        "message":{"content":"work"}})),
                    assistant("before-gap", "tool_use", "checking"),
                    "{\"parentUuid\":\"a\",\"command\":\"cat runs-{\"parentUuid\":\"b\"}\n".to_string(),
                    assistant("after-gap", "tool_use", "still checking"),
                    line(serde_json::json!({"type":"user","uuid":"tool-result","promptId":tool_prompt,
                        "sessionId":"session-claude","timestamp":"2026-10-07T21:31:00Z",
                        "message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}})),
                    assistant("final", "end_turn", "done"),
                ]
                .concat(),
            );
            store.observe_agent(&metadata, &runtime).unwrap();

            let events = store.read_page(after, 100).unwrap().events;
            let missing_turn = |event: &AgentEvent| {
                event.kind == AgentEventKind::ObserverFailure
                    && event
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.contains("lacks an exact provider turn id"))
            };
            // The reply between the gap and the tool result has no known turn.
            assert!(events.iter().any(missing_turn), "{tool_prompt}");
            let final_turn = events
                .iter()
                .find(|event| event.kind == AgentEventKind::TurnFinal)
                .and_then(|event| event.turn_id.as_deref());
            assert_eq!(final_turn, expected_turn, "{tool_prompt}");
            if expected_turn.is_none() {
                assert_eq!(events.iter().filter(|event| missing_turn(event)).count(), 2);
            }
        }
    }

    #[test]
    fn resumed_claude_process_reports_input_written_before_it_was_observed() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let mut metadata = metadata("claude");
        let runtime_for = |metadata: &AgentMetadata| {
            runtime(
                metadata,
                AgentHarness::Claude,
                session.to_string_lossy().into(),
            )
        };
        store
            .observe_agent(&metadata, &runtime_for(&metadata))
            .unwrap();
        let after = store.latest_sequence();

        // The process is replaced, and the resumed one records input before
        // the observer sees it.
        metadata.adopted_pid = Some(43);
        append(
            &session,
            &(serde_json::json!({"type":"user","uuid":"turn-1","sessionId":"session-claude",
                "timestamp":"2026-10-07T17:22:54Z","message":{"content":"still there?"}})
            .to_string()
                + "\n"),
        );
        store
            .observe_agent(&metadata, &runtime_for(&metadata))
            .unwrap();

        let page = store.read_page(after, 100).unwrap();
        assert!(page
            .events
            .iter()
            .any(|event| event.kind == AgentEventKind::AgentLifecycle
                && event.reason.as_deref() == Some("incarnation_replaced")));
        let accepted = page
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::InputAccepted)
            .map(|event| event.input_sha256.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(accepted, vec![crate::agent::message_sha256("still there?")]);
        assert!(page
            .events
            .iter()
            .any(|event| event.kind == AgentEventKind::TurnStarted));
    }

    #[test]
    fn input_to_a_resumed_devin_process_starts_a_turn_that_ends_with_its_reply() {
        use crate::harness::devin::{conversation, latest_turn, open, PromptFailure, TurnEnd};
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("sessions.db");
        let mut fixture =
            crate::harness::devin::fixture::Fixture::create(&db, "dirt-walk", "/code/ghost");
        let message = |id: &str, role: &str, time: &str| {
            serde_json::json!({"message_id": id, "role": role, "content": id, "tool_calls": [],
                "metadata": {"is_user_input": role == "user", "finish_reason": "stop",
                    "created_at": format!("2026-12-19T{time}Z")}})
        };
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let mut metadata = metadata("devin");
        let observe = |metadata: &AgentMetadata| {
            let session = crate::harness::devin::session_url(&db, "dirt-walk");
            store
                .observe_agent(metadata, &runtime(metadata, AgentHarness::Devin, session))
                .unwrap();
        };
        observe(&metadata);
        fixture.push(message("interrupted", "user", "18:51:08"));
        observe(&metadata);

        // The process is replaced while the turn runs, and the resumed one
        // is asked to continue.
        let restarted = PromptFailure {
            at: "2026-12-19T18:53:14Z".parse().unwrap(),
            detail: String::new(),
        };
        let latest = || {
            let messages = conversation(&open(&db).unwrap(), "dirt-walk").unwrap();
            let turn = latest_turn(&messages, std::slice::from_ref(&restarted)).unwrap();
            (messages[turn.start].message_id.clone().unwrap(), turn.end)
        };
        assert_eq!(
            latest(),
            (
                "interrupted".to_string(),
                Some(TurnEnd::Failed(restarted.at))
            )
        );
        metadata.adopted_pid = Some(43);
        fixture.push(message("continue", "user", "18:53:33"));
        observe(&metadata);
        assert_eq!(latest(), ("continue".to_string(), None));
        fixture.push(message("done", "assistant", "18:54:49"));
        observe(&metadata);

        let turns = store
            .read_page(0, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    AgentEventKind::TurnStarted | AgentEventKind::TurnFinal
                )
            })
            .map(|event| {
                let turn = event.turn_id.unwrap();
                let turn = turn.strip_prefix("dirt-walk:").unwrap().to_string();
                (event.kind, turn, event.outcome)
            })
            .collect::<Vec<_>>();
        use AgentEventKind::{TurnFinal, TurnStarted};
        let outcome = |outcome: &str| Some(outcome.to_string());
        assert_eq!(
            turns,
            [
                (TurnStarted, "interrupted".to_string(), None),
                (TurnFinal, "interrupted".to_string(), outcome("aborted")),
                (TurnStarted, "continue".to_string(), None),
                (TurnFinal, "continue".to_string(), outcome("completed")),
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_devin_process_starting_ends_the_turns_before_it() {
        let temp = TempDir::new().unwrap();
        let pid = std::process::id();
        let start = procinfo::LocalProcessInfo::with_root_pid(pid)
            .unwrap()
            .start_time;
        let ends = crate::harness::devin::turn_failures(
            &temp.path().join("sessions.db"),
            Some(pid),
            Some(start),
        );
        assert_eq!(ends.len(), 1);
        let started: DateTime<Utc> = crate::agent::linux_process_started_at(Some(pid), Some(start))
            .unwrap()
            .into();
        assert!((ends[0].at - started).num_milliseconds().abs() < 5);
        assert!(ends[0].at <= Utc::now());
    }

    #[test]
    fn an_agy_turn_that_ran_out_of_quota_ends_once_with_the_reason() {
        let temp = TempDir::new().unwrap();
        let logs = temp
            .path()
            .join("brain")
            .join("conversation-9")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let session = logs.join("transcript.jsonl");
        let input = |step: u64| {
            serde_json::json!({"step_index": step, "type": "USER_INPUT", "status": "DONE",
                "created_at": "2026-12-19T18:53:23Z",
                "content": format!("<USER_REQUEST>\nmessage {step}\n</USER_REQUEST>")})
            .to_string()
                + "\n"
        };
        fs::write(&session, "").unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("agy-quota");
        let runtime = runtime(
            &metadata,
            AgentHarness::Agy,
            session.to_string_lossy().into(),
        );
        let observe = || store.observe_agent(&metadata, &runtime).unwrap();
        let ran_out = |failed_step| {
            store
                .writer()
                .unwrap()
                .record_agy_quota(&metadata, Utc::now(), failed_step, "quota limit")
                .unwrap()
        };
        observe();
        append(&session, &input(14984));
        observe();
        // The warning stays on screen, so it is reported over and over.
        ran_out(14986);
        ran_out(14986);
        // Still shown as the next message starts a turn, it does not end it.
        append(&session, &input(14987));
        observe();
        ran_out(14986);
        ran_out(14988);

        let events = store
            .read_page(0, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    AgentEventKind::TurnStarted | AgentEventKind::TurnFinal
                )
            })
            .map(|event| {
                (
                    event.kind,
                    event.turn_id.unwrap(),
                    event.outcome,
                    event.reason,
                    event.detail,
                )
            })
            .collect::<Vec<_>>();
        let some = |text: &str| Some(text.to_string());
        let started = |turn: &str| {
            (
                AgentEventKind::TurnStarted,
                turn.to_string(),
                None,
                None,
                None,
            )
        };
        let ended = |turn: &str| {
            (
                AgentEventKind::TurnFinal,
                turn.to_string(),
                some("aborted"),
                some("usage_limit"),
                some("quota limit"),
            )
        };
        assert_eq!(
            events,
            [
                started("conversation-9:14984"),
                ended("conversation-9:14984"),
                started("conversation-9:14987"),
                ended("conversation-9:14987"),
            ]
        );
    }

    #[test]
    fn claude_slash_command_is_input_as_its_command_text() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        let incarnation = crate::agent_admission::incarnation_id(&metadata).unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        let line = |value: serde_json::Value| value.to_string() + "\n";
        // What Claude records for `/new`, an alias of `/clear`, and for a
        // command with arguments.
        append(
            &session,
            &[
                line(serde_json::json!({"type":"user","uuid":"caveat","isMeta":true,
                    "sessionId":"session-claude","timestamp":"2026-10-11T04:23:55Z",
                    "message":{"content":"<local-command-caveat>The command below was run directly in Claude Code.</local-command-caveat>"}})),
                line(serde_json::json!({"type":"user","uuid":"clear","sessionId":"session-claude",
                    "timestamp":"2026-10-11T04:23:54Z","message":{"content":
                    "<command-name>/clear</command-name>\n            <command-message>clear</command-message>\n            <command-args></command-args>"}})),
                line(serde_json::json!({"type":"user","uuid":"model","sessionId":"session-claude",
                    "timestamp":"2026-10-11T04:24:00Z","message":{"content":
                    "<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args>opus</command-args>"}})),
            ]
            .concat(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();

        let accepted = store
            .read_page(after, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == AgentEventKind::InputAccepted)
            .map(|event| (event.input_sha256.unwrap(), event.reason))
            .collect::<Vec<_>>();
        let command = |text: &str| {
            (
                crate::agent::message_sha256(text),
                Some("command".to_string()),
            )
        };
        // Claude's caveat note is not input.
        assert_eq!(accepted, vec![command("/clear"), command("/model opus")]);

        let wait = |sha256: &str, command: bool| {
            promise::spawn::block_on(store.wait_for_input(
                "request",
                &metadata.agent_id,
                &incarnation,
                Some(sha256),
                command,
                after,
                Duration::from_millis(50),
            ))
            .unwrap()
        };
        // The command as recorded confirms by its hash.
        let clear = crate::agent::message_sha256("/clear");
        assert_eq!(wait(&clear, false), InputWait::Recorded);
        // The alias that was typed confirms as a command, not by hash.
        let alias = crate::agent::message_sha256("/new");
        assert_eq!(wait(&alias, true), InputWait::Recorded);
        assert!(matches!(
            wait(&alias, false),
            InputWait::Pending {
                other_input: true,
                ..
            }
        ));
    }

    #[test]
    fn an_agy_switching_conversation_confirms_a_command_sent_to_it() {
        let temp = TempDir::new().unwrap();
        let transcript = |conversation: &str| {
            let logs = temp
                .path()
                .join("brain")
                .join(conversation)
                .join(".system_generated")
                .join("logs");
            fs::create_dir_all(&logs).unwrap();
            let path = logs.join("transcript.jsonl");
            fs::write(
                &path,
                serde_json::json!({"step_index": 0, "type": "USER_INPUT", "status": "DONE",
                    "created_at": "2026-12-21T16:00:00Z",
                    "content": "<USER_REQUEST>\nhello\n</USER_REQUEST>"})
                .to_string()
                    + "\n",
            )
            .unwrap();
            path.to_string_lossy().to_string()
        };
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("agy-new");
        let incarnation = incarnation_id(&metadata).unwrap();
        store
            .observe_agent(
                &metadata,
                &runtime(&metadata, AgentHarness::Agy, transcript("conversation-a")),
            )
            .unwrap();
        let after = store.latest_sequence();
        // `/new` opens another conversation, recording nothing of its own.
        store
            .observe_agent(
                &metadata,
                &runtime(&metadata, AgentHarness::Agy, transcript("conversation-b")),
            )
            .unwrap();
        let wait = |command| {
            promise::spawn::block_on(store.wait_for_input(
                "request",
                &metadata.agent_id,
                &incarnation,
                Some(&crate::agent::message_sha256("/new")),
                command,
                after,
                Duration::from_millis(50),
            ))
            .unwrap()
        };
        assert_eq!(wait(true), InputWait::Recorded);
        // A message that is not a command is not confirmed by the switch.
        assert!(matches!(wait(false), InputWait::Pending { .. }));
    }

    #[test]
    fn claude_refusal_menu_is_one_approval_request_in_the_current_turn() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        let mut writer = store.writer().unwrap();
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        append(
            &session,
            "{\"type\":\"user\",\"uuid\":\"turn-paused\",\"sessionId\":\"session-claude\",\"timestamp\":\"2026-10-11T04:05:00Z\",\"message\":{\"content\":\"work\"}}\n",
        );
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        let after = store.latest_sequence();

        let menu = crate::claude_menu::ClaudeMenu {
            title: "Session paused".to_string(),
            body: "Opus 5.5's safeguards flagged this session. Details: [cyber]".to_string(),
            labels: vec![
                "Switch to Opus 4.8".to_string(),
                "Edit prompt and retry with Opus 5.5".to_string(),
            ],
            focused: 0,
        };
        // The screen is read on every observation while the menu is up.
        let shown_at = Utc::now();
        for _ in 0..3 {
            writer
                .record_claude_menu(&metadata, shown_at, &menu)
                .unwrap();
        }

        let events = store.read_page(after, 100).unwrap().events;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::ApprovalRequested);
        assert_eq!(events[0].turn_id.as_deref(), Some("turn-paused"));
        let approval = events[0].approval.clone().unwrap();
        assert_eq!(approval.kind, crate::claude_menu::REFUSAL_MENU_KIND);
        assert_eq!(approval.turn_id, "turn-paused");
        assert_eq!(
            approval
                .choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["retry_fallback", "edit_prompt"]
        );
        // A resolution finds the request by its ID.
        assert_eq!(
            store.find_approval(&approval.request_id).unwrap(),
            Some(approval)
        );
    }

    #[test]
    fn devin_permission_prompt_is_one_approval_request_in_the_current_turn() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("sessions.db");
        let mut fixture = crate::harness::devin::fixture::Fixture::create(
            &db,
            "almondine-continent",
            "/code/concord",
        );
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("devin");
        let runtime = runtime(
            &metadata,
            AgentHarness::Devin,
            crate::harness::devin::session_url(&db, "almondine-continent"),
        );
        let mut writer = store.writer().unwrap();
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        fixture.user("u1", "Run `mkdir d1`");
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        let after = store.latest_sequence();

        let prompt = crate::harness::devin::prompt::DevinPrompt {
            command: Some("mkdir d1".to_string()),
            labels: vec!["Allow".into(), "Bypass mode".into(), "Deny".into()],
            focused: 0,
            scope: Some("Once".into()),
        };
        // The screen is read on every observation while the prompt is up.
        let shown_at = Utc::now();
        for _ in 0..3 {
            writer
                .record_devin_prompt(&metadata, shown_at, &prompt)
                .unwrap();
        }

        let events = store.read_page(after, 100).unwrap().events;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::ApprovalRequested);
        let turn = "almondine-continent:u1".to_string();
        assert_eq!(events[0].turn_id.as_deref(), Some(turn.as_str()));
        let approval = events[0].approval.clone().unwrap();
        assert_eq!(approval.kind, crate::harness::devin::prompt::PROMPT_KIND);
        assert_eq!(approval.command.as_deref(), Some("mkdir d1"));
        assert_eq!(
            approval
                .choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["allow_once", "deny"]
        );
        assert_eq!(
            store.find_approval(&approval.request_id).unwrap(),
            Some(approval)
        );
    }

    #[test]
    fn claude_turn_ended_by_a_provider_error_reports_that_error() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let mut runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        let line = |value: serde_json::Value| value.to_string() + "\n";
        let prompt = |uuid: &str| {
            line(
                serde_json::json!({"type":"user","uuid":uuid,"sessionId":"session-claude",
                "timestamp":"2026-10-10T03:32:13Z","message":{"content":"check now"}}),
            )
        };
        let close_idle_turn = |runtime: &mut AgentRuntimeSnapshot| {
            store.observe_agent(&metadata, runtime).unwrap();
            runtime.turn_phase = Some("idle".to_string());
            fs::File::options()
                .write(true)
                .open(&session)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
                .unwrap();
            store.observe_agent(&metadata, runtime).unwrap();
            runtime.turn_phase = None;
        };

        // Claude answers a prompt with its expired-login notice and stops.
        append(
            &session,
            &[
                prompt("turn-login"),
                line(serde_json::json!({"type":"assistant","uuid":"login-notice",
                    "sessionId":"session-claude","timestamp":"2026-10-10T03:32:14Z",
                    "message":{"id":"msg-1","model":"<synthetic>","stop_reason":"stop_sequence",
                        "content":[{"type":"text","text":"Login expired · Please run /login"}]}})),
            ]
            .concat(),
        );
        close_idle_turn(&mut runtime);
        // A later turn that ends without a reply keeps the plain reason.
        append(&session, &prompt("turn-quiet"));
        close_idle_turn(&mut runtime);

        let finals = store
            .read_page(after, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == AgentEventKind::TurnFinal)
            .map(|event| (event.turn_id, event.outcome, event.reason, event.detail))
            .collect::<Vec<_>>();
        let some = |text: &str| Some(text.to_string());
        assert_eq!(
            finals,
            vec![
                (
                    some("turn-login"),
                    some("aborted"),
                    some("provider_error"),
                    some("Login expired · Please run /login")
                ),
                (
                    some("turn-quiet"),
                    some("aborted"),
                    some("no_reply"),
                    some("Claude went idle without replying.")
                ),
            ]
        );
    }

    #[test]
    fn claude_turn_owed_a_reply_stays_open_until_the_reply_is_written() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let mut runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        let set_age = |seconds: u64| {
            fs::File::options()
                .write(true)
                .open(&session)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(seconds))
                .unwrap();
        };
        let finals = || {
            store
                .read_page(after, 100)
                .unwrap()
                .events
                .into_iter()
                .filter(|event| event.kind == AgentEventKind::TurnFinal)
                .map(|event| (event.outcome, event.text))
                .collect::<Vec<_>>()
        };
        // The transcript stops at a tool's result while Claude, which has
        // replied on screen, already reports idle.
        append(
            &session,
            &format!(
                "{}\n{}\n{}\n",
                serde_json::json!({"type": "user", "uuid": "turn-1", "message": {"content": "work"}}),
                serde_json::json!({"type": "assistant", "uuid": "a1", "message": {
                    "model": "claude", "stop_reason": "tool_use",
                    "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}]}}),
                serde_json::json!({"type": "user", "uuid": "r1", "message": {"content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}}),
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        runtime.turn_phase = Some("idle".to_string());
        set_age(60);
        store.observe_agent(&metadata, &runtime).unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        assert!(finals().is_empty());

        // The reply written late is the turn's only final.
        append(
            &session,
            &format!(
                "{}\n",
                serde_json::json!({"type": "assistant", "uuid": "a2", "message": {
                    "model": "claude", "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "The run has started."}]}})
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        set_age(60);
        store.observe_agent(&metadata, &runtime).unwrap();
        assert_eq!(
            finals(),
            [(
                Some("completed".to_string()),
                Some("The run has started.".to_string())
            )]
        );
    }

    #[test]
    fn claude_idle_report_closes_a_turn_left_without_a_reply() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let mut runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        // Claude displays a notice as input but never works on it.
        append(
            &session,
            "{\"type\":\"user\",\"uuid\":\"claude-notice\",\"sessionId\":\"session-claude\",\"timestamp\":\"2026-10-04T14:50:06Z\",\"message\":{\"content\":\"<task-notification>done</task-notification>\"}}\n",
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let set_age = |seconds: u64| {
            fs::File::options()
                .write(true)
                .open(&session)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(seconds))
                .unwrap();
        };
        let finals = || {
            store
                .read_page(after, 100)
                .unwrap()
                .events
                .into_iter()
                .filter(|event| event.kind == AgentEventKind::TurnFinal)
                .collect::<Vec<_>>()
        };

        // Without Claude's idle report the turn stays open.
        set_age(60);
        store.observe_agent(&metadata, &runtime).unwrap();
        assert!(finals().is_empty());

        // An idle report right after a write may precede the final reply.
        runtime.turn_phase = Some("idle".to_string());
        set_age(0);
        store.observe_agent(&metadata, &runtime).unwrap();
        assert!(finals().is_empty());

        set_age(60);
        store.observe_agent(&metadata, &runtime).unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        let finals = finals();
        assert_eq!(finals.len(), 1);
        assert_eq!(finals[0].turn_id.as_deref(), Some("claude-notice"));
        assert_eq!(finals[0].outcome.as_deref(), Some("aborted"));
        assert_eq!(finals[0].reason.as_deref(), Some("no_reply"));
        let page = store.read_page(after, 100).unwrap();
        assert_eq!(
            page.events
                .last()
                .and_then(|event| event.turn_state.as_deref()),
            Some("waiting_on_user")
        );

        // A turn that ends with a reply is not closed again.
        let after_close = store.latest_sequence();
        append(
            &session,
            concat!(
                "{\"type\":\"user\",\"uuid\":\"claude-turn-2\",\"sessionId\":\"session-claude\",\"timestamp\":\"2026-10-04T15:00:00Z\",\"message\":{\"content\":\"work\"}}\n",
                "{\"type\":\"assistant\",\"uuid\":\"claude-reply\",\"sessionId\":\"session-claude\",\"timestamp\":\"2026-10-04T15:00:02Z\",\"message\":{\"id\":\"msg-2\",\"model\":\"claude\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n"
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        set_age(60);
        store.observe_agent(&metadata, &runtime).unwrap();
        let outcomes = store
            .read_page(after_close, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == AgentEventKind::TurnFinal)
            .map(|event| event.outcome)
            .collect::<Vec<_>>();
        assert_eq!(outcomes, vec![Some("completed".to_string())]);
    }

    #[test]
    fn claude_projects_single_choice_questions() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude-question.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude-question");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            &format!(
                "{}\n{}\n",
                serde_json::json!({
                    "type": "user",
                    "uuid": "claude-turn-question",
                    "message": {"content": "work"}
                }),
                serde_json::json!({
                    "type": "assistant",
                    "uuid": "claude-question",
                    "message": {
                        "model": "claude",
                        "stop_reason": "tool_use",
                        "content": [{
                            "type": "tool_use",
                            "id": "tool-question",
                            "name": "AskUserQuestion",
                            "input": {"questions": [{
                                "header": "Promotion scope",
                                "question": "How should I promote the build?",
                                "multiSelect": false,
                                "options": [
                                    {"label": "Build and activate", "description": "Replace the shared runtime."},
                                    {"label": "Hold off", "description": "Keep the current runtime."}
                                ]
                            }]}
                        }]
                    }
                })
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        let event = page
            .events
            .iter()
            .find(|event| event.kind == AgentEventKind::ApprovalRequested)
            .unwrap();
        let approval = event.approval.as_ref().unwrap();
        assert_eq!(approval.kind, "user_question");
        assert_eq!(
            approval.prompt.as_deref(),
            Some("How should I promote the build?")
        );
        assert_eq!(approval.choices[1].label, "Hold off");
        assert_eq!(
            store.find_approval(&approval.request_id).unwrap().unwrap(),
            *approval
        );
    }

    #[test]
    fn claude_question_is_requested_once_from_the_screen_or_the_transcript() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude-question.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude-question");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let user = |uuid: &str| serde_json::json!({"type": "user", "uuid": uuid, "message": {"content": "work"}});
        let question = |uuid: &str, tool: &str| {
            serde_json::json!({
                "type": "assistant",
                "uuid": uuid,
                "message": {"model": "claude", "stop_reason": "tool_use", "content": [{
                    "type": "tool_use", "id": tool, "name": "AskUserQuestion",
                    "input": {"questions": [{
                        "header": "Promotion",
                        "question": "How should I promote the `build`?",
                        "multiSelect": false,
                        "options": [{"label": "Build and activate"}, {"label": "Hold off"}]
                    }]}
                }]}
            })
        };
        let answer = |uuid: &str, tool: &str| {
            serde_json::json!({"type": "user", "uuid": uuid, "message": {"content": [
                {"type": "tool_result", "tool_use_id": tool, "content": "Build and activate"}
            ]}})
        };
        let approvals = |after: u64| {
            store
                .read_page(after, 100)
                .unwrap()
                .events
                .into_iter()
                .filter_map(|event| event.approval)
                .collect::<Vec<_>>()
        };
        append(&session, &format!("{}\n", user("turn-1")));
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();

        // Claude shows the question before writing it, so the screen asks it,
        // once however often the screen is read.
        let shown = crate::claude_question_screen::ScreenQuestion {
            header: Some("Promotion".to_string()),
            question: "How should I promote the build?".to_string(),
            options: vec![
                ("Build and activate".to_string(), None),
                ("Hold off".to_string(), None),
            ],
        };
        let mut writer = store.writer().unwrap();
        for _ in 0..2 {
            writer
                .record_claude_screen_question(&metadata, Utc::now(), &shown)
                .unwrap();
        }
        let requested = approvals(after);
        assert_eq!(requested.len(), 1);
        assert_eq!(requested[0].kind, "user_question");
        assert_eq!(requested[0].turn_id, "turn-1");
        assert!(requested[0]
            .item_id
            .starts_with(crate::claude_question_screen::SCREEN_ITEM_PREFIX));
        assert_eq!(requested[0].choices[1].label, "Hold off");

        // The transcript's copy of the same question is not asked again.
        append(&session, &format!("{}\n", question("ask-1", "tool-1")));
        store.observe_agent(&metadata, &runtime).unwrap();
        assert_eq!(approvals(after).len(), 1);

        // A question Claude writes only together with its answer is not
        // asked at all.
        append(
            &session,
            &format!(
                "{}\n{}\n{}\n",
                user("turn-2"),
                question("ask-2", "tool-2"),
                answer("answer-2", "tool-2")
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        assert_eq!(approvals(after).len(), 1);
    }

    #[test]
    fn claude_synthetic_provider_error_is_an_observer_failure_not_a_final() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude-error.jsonl");
        fs::write(
            &session,
            "{\"type\":\"queue-operation\",\"sessionId\":\"session-claude-error\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude-error");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            concat!(
                "{\"type\":\"user\",\"uuid\":\"claude-error-turn\",\"sessionId\":\"session-claude-error\",\"message\":{\"content\":\"work\"}}\n",
                "{\"type\":\"assistant\",\"uuid\":\"claude-synthetic-error\",\"sessionId\":\"session-claude-error\",\"error\":\"authentication_failed\",\"message\":{\"model\":\"<synthetic>\",\"stop_reason\":\"stop_sequence\",\"content\":[{\"type\":\"text\",\"text\":\"Failed to authenticate\"}]}}\n"
            ),
        );

        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        assert!(event_kinds(&page).contains(&AgentEventKind::ObserverFailure));
        assert!(!event_kinds(&page).contains(&AgentEventKind::TurnFinal));
        assert!(page
            .events
            .iter()
            .all(|event| { event.turn_id.as_deref() == Some("claude-error-turn") }));
    }

    #[test]
    fn claude_retryable_api_error_is_an_observer_failure_not_a_final() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude-api-error.jsonl");
        fs::write(
            &session,
            "{\"type\":\"queue-operation\",\"sessionId\":\"session-claude-api-error\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude-api-error");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            concat!(
                "{\"type\":\"user\",\"uuid\":\"claude-api-error-turn\",\"sessionId\":\"session-claude-api-error\",\"message\":{\"content\":\"work\"}}\n",
                "{\"type\":\"system\",\"subtype\":\"api_error\",\"uuid\":\"claude-api-error\",\"sessionId\":\"session-claude-api-error\",\"error\":{\"status\":529,\"error\":{\"error\":{\"message\":\"Overloaded\"}}},\"retryAttempt\":1,\"maxRetries\":10}\n"
            ),
        );

        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        let failure = page
            .events
            .iter()
            .find(|event| event.kind == AgentEventKind::ObserverFailure)
            .unwrap();
        assert_eq!(failure.turn_id.as_deref(), Some("claude-api-error-turn"));
        assert_eq!(failure.detail.as_deref(), Some("Overloaded"));
        assert!(!event_kinds(&page).contains(&AgentEventKind::TurnFinal));
    }

    #[test]
    fn gemini_projects_completed_response_with_user_turn_identity() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("gemini.json");
        fs::write(&session, r#"{"sessionId":"session-gemini","messages":[]}"#).unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("gemini");
        let runtime = runtime(
            &metadata,
            AgentHarness::Gemini,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        fs::write(
            &session,
            r#"{"sessionId":"session-gemini","messages":[{"id":"gemini-turn-1","type":"user","timestamp":"2026-08-17T12:00:00Z","content":[{"text":"work"}]},{"id":"gemini-response-1","type":"gemini","timestamp":"2026-08-17T12:00:01Z","content":"done café ✓"}]}"#,
        )
        .unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        assert!(event_kinds(&page).contains(&AgentEventKind::TurnFinal));
        assert!(page
            .events
            .iter()
            .all(|event| event.turn_id.as_deref() == Some("gemini-turn-1")));
    }

    #[test]
    fn a_gemini_tool_result_continues_the_turn_its_prompt_started() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("gemini-tools.json");
        fs::write(&session, r#"{"sessionId":"session-tools","messages":[]}"#).unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("gemini-tools");
        let runtime = runtime(
            &metadata,
            AgentHarness::Gemini,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        // The session's injected context, the prompt, a step that calls a
        // tool, the tool's result, which Gemini records as a user message,
        // and the final reply: one turn, the prompt's.
        fs::write(
            &session,
            concat!(
                r#"{"sessionId":"session-tools","messages":["#,
                r#"{"id":"context","type":"user","timestamp":"2026-11-22T04:39:04Z","content":[{"text":"<session_context>\nThis is the Gemini CLI."}]},"#,
                r#"{"id":"prompt","type":"user","timestamp":"2026-11-22T04:39:19Z","content":[{"text":"run sleep"}]},"#,
                r#"{"id":"step","type":"gemini","timestamp":"2026-11-22T04:39:24Z","content":"","toolCalls":[{"name":"run_shell_command"}]},"#,
                r#"{"id":"result","type":"user","timestamp":"2026-11-22T04:39:46Z","content":[{"functionResponse":{"id":"run_shell_command"}}]},"#,
                r#"{"id":"reply","type":"gemini","timestamp":"2026-11-22T04:39:48Z","content":"finished"}"#,
                "]}"
            ),
        )
        .unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        let started = page
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::TurnStarted)
            .count();
        assert_eq!(started, 1);
        assert!(event_kinds(&page).contains(&AgentEventKind::TurnFinal));
        assert!(page
            .events
            .iter()
            .filter(|event| event.turn_id.is_some())
            .all(|event| event.turn_id.as_deref() == Some("prompt")));
        // The prompt is the turn's one input: not the injected context, and
        // not the tool's result.
        let inputs = page
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::InputAccepted)
            .map(|event| (event.input_role, event.input_sha256.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            inputs,
            [(
                Some(AgentInputRole::Start),
                Some(crate::agent::message_sha256("run sleep"))
            )]
        );
    }

    #[test]
    fn gemini_provider_error_is_observed_without_guessing_a_final() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("gemini-error.json");
        fs::write(
            &session,
            r#"{"sessionId":"session-gemini-error","messages":[]}"#,
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("gemini-error");
        let runtime = runtime(
            &metadata,
            AgentHarness::Gemini,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        fs::write(
            &session,
            r#"{"sessionId":"session-gemini-error","messages":[{"id":"gemini-error-turn","type":"user","content":"work"},{"id":"gemini-error-record","type":"error","content":"provider unavailable"}]}"#,
        )
        .unwrap();

        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        assert!(event_kinds(&page).contains(&AgentEventKind::ObserverFailure));
        assert!(!event_kinds(&page).contains(&AgentEventKind::TurnFinal));
        assert!(page
            .events
            .iter()
            .all(|event| { event.turn_id.as_deref() == Some("gemini-error-turn") }));
    }

    #[test]
    fn gemini_jsonl_projects_current_append_only_session_format() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("session-2026-08-17-current.jsonl");
        fs::write(
            &session,
            "{\"sessionId\":\"session-gemini-jsonl\",\"projectHash\":\"hash\",\"startTime\":\"2026-08-17T12:00:00Z\",\"lastUpdated\":\"2026-08-17T12:00:00Z\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("gemini-jsonl");
        let runtime = runtime(
            &metadata,
            AgentHarness::Gemini,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        append(
            &session,
            concat!(
                "{\"id\":\"gemini-jsonl-turn\",\"timestamp\":\"2026-08-17T12:00:01Z\",\"type\":\"user\",\"content\":[{\"text\":\"work\"}]}\n",
                "{\"$set\":{\"lastUpdated\":\"2026-08-17T12:00:01Z\"}}\n",
                "{\"id\":\"gemini-jsonl-tool\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"type\":\"gemini\",\"content\":\"I will inspect first.\",\"toolCalls\":[{\"id\":\"call-1\",\"name\":\"read_file\"}]}\n",
                "{\"id\":\"gemini-jsonl-response\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"type\":\"gemini\",\"content\":\"current café ✓\",\"model\":\"gemini-3-flash\"}\n",
                "{\"id\":\"gemini-jsonl-response\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"type\":\"gemini\",\"content\":\"current café ✓\",\"model\":\"gemini-3-flash\",\"tokens\":{\"total\":10}}\n",
                "{\"$set\":{\"lastUpdated\":\"2026-08-17T12:00:02Z\"}}\n"
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        assert_eq!(
            page.events
                .iter()
                .filter(|event| event.kind == AgentEventKind::AssistantMessage)
                .count(),
            2
        );
        assert_eq!(
            page.events
                .iter()
                .filter(|event| event.kind == AgentEventKind::TurnFinal)
                .count(),
            1
        );
        assert!(page
            .events
            .iter()
            .all(|event| event.turn_id.as_deref() == Some("gemini-jsonl-turn")));

        let after_first_gap = store.latest_sequence();
        append(
            &session,
            "{\"id\":\"gemini-jsonl-response\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"type\":\"gemini\",\"content\":\"rewritten once\"}\n",
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let first_gap = store.read_page(after_first_gap, 100).unwrap();
        assert_eq!(
            event_kinds(&first_gap),
            vec![AgentEventKind::ObserverFailure]
        );

        let after_second_gap = store.latest_sequence();
        append(
            &session,
            "{\"id\":\"gemini-jsonl-response\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"type\":\"gemini\",\"content\":\"rewritten twice\"}\n",
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let second_gap = store.read_page(after_second_gap, 100).unwrap();
        assert_eq!(
            event_kinds(&second_gap),
            vec![AgentEventKind::ObserverFailure]
        );
        assert_ne!(first_gap.events[0].event_id, second_gap.events[0].event_id);
    }

    fn create_opencode_db(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE message (
                 id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                 time_created INTEGER NOT NULL, data TEXT NOT NULL
             );
             CREATE TABLE part (
                 id TEXT PRIMARY KEY, message_id TEXT NOT NULL,
                 session_id TEXT NOT NULL, time_created INTEGER NOT NULL,
                 data TEXT NOT NULL
             );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn zcode_skips_injected_prompts_and_ends_a_turn_once_on_a_provider_failure() {
        let temp = TempDir::new().unwrap();
        let provider_db = temp.path().join("db.sqlite");
        let conn = create_opencode_db(&provider_db);
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("zcode");
        let session = "sess_00000000-0000-4000-8000-0000000000aa";
        let session_path = format!(
            "opencode://session?db={}&id={session}",
            url::form_urlencoded::byte_serialize(provider_db.to_string_lossy().as_bytes())
                .collect::<String>()
        );
        let runtime = runtime(&metadata, AgentHarness::Zcode, session_path);
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        let insert = |id: &str, at: i64, data: &str| {
            conn.execute(
                "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
                params![id, session, at, data],
            )
            .unwrap();
        };
        insert(
            "z-prompt",
            1_776_700_000_000,
            r#"{"role":"user","semantics":{"origin":"real_user","kind":"user_prompt"}}"#,
        );
        insert(
            "z-reminder",
            1_776_700_000_100,
            r#"{"role":"user","synthetic":true,"semantics":{"origin":"agent_runtime","kind":"todo_reminder"}}"#,
        );
        insert(
            "z-step",
            1_776_700_000_200,
            r#"{"role":"assistant","parentID":"z-prompt"}"#,
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        // ZCode records the failure on the step after first writing it.
        conn.execute(
            "UPDATE message SET data = ?1 WHERE id = 'z-step'",
            params![r#"{"role":"assistant","parentID":"z-prompt","time":{"completed":1776700001000},"error":{"name":"AiSdkModelAdapterError","data":{"message":"Usage limit reached for 5 hour","code":"model_rate_limit"}}}"#],
        )
        .unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();

        let page = store.read_page(after, 100).unwrap();
        let of_kind = |kind| {
            page.events
                .iter()
                .filter(|event| event.kind == kind)
                .collect::<Vec<_>>()
        };
        let started = of_kind(AgentEventKind::TurnStarted);
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].turn_id.as_deref(), Some("z-prompt"));
        let failures = of_kind(AgentEventKind::ObserverFailure);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].turn_id.as_deref(), Some("z-prompt"));
        assert_eq!(
            failures[0].detail.as_deref(),
            Some("Usage limit reached for 5 hour")
        );
        // The turn ends there, as the status observer says, without passing
        // the provider's message on.
        let finals = of_kind(AgentEventKind::TurnFinal);
        assert_eq!(finals.len(), 1);
        assert_eq!(finals[0].turn_id.as_deref(), Some("z-prompt"));
        assert_eq!(finals[0].outcome.as_deref(), Some("aborted"));
        assert_eq!(finals[0].reason.as_deref(), Some("provider_failure"));
        assert!(!finals[0].detail.as_deref().unwrap().contains("Usage limit"));
        assert_eq!(finals[0].text, None);
        let states = of_kind(AgentEventKind::TurnStateChanged);
        assert_eq!(
            states.last().unwrap().turn_state.as_deref(),
            Some("waiting_on_user")
        );
    }

    #[test]
    fn opencode_turn_start_waits_for_and_hashes_the_user_text() {
        let temp = TempDir::new().unwrap();
        let provider_db = temp.path().join("opencode.sqlite3");
        let conn = create_opencode_db(&provider_db);
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("opencode");
        let session_path = format!(
            "opencode://session?db={}&id=session-hash",
            url::form_urlencoded::byte_serialize(provider_db.to_string_lossy().as_bytes())
                .collect::<String>()
        );
        let runtime = runtime(&metadata, AgentHarness::Opencode, session_path);
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        let started = || {
            store
                .read_page(after, 100)
                .unwrap()
                .events
                .into_iter()
                .filter(|event| event.kind == AgentEventKind::TurnStarted)
                .collect::<Vec<_>>()
        };
        let part = |id: &str, data: &str| {
            conn.execute(
                "INSERT INTO part VALUES (?1, 'turn-hash', 'session-hash', 1776600000100, ?2)",
                params![id, data],
            )
            .unwrap();
        };
        conn.execute(
            "INSERT INTO message VALUES ('turn-hash', 'session-hash', 1776600000000, ?1)",
            params![r#"{"role":"user"}"#],
        )
        .unwrap();

        // OpenCode writes the message before its text.
        store.observe_agent(&metadata, &runtime).unwrap();
        assert!(started().is_empty());

        part(
            "part-file",
            r#"{"type":"text","text":"file contents","synthetic":true}"#,
        );
        part(
            "part-text",
            r#"{"type":"text","text":"summarize the logs"}"#,
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let started = started();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].turn_id.as_deref(), Some("turn-hash"));
        assert_eq!(
            started[0].input_sha256.as_deref(),
            Some(crate::agent::message_sha256("summarize the logs").as_str())
        );
        let inputs = store
            .read_page(after, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == AgentEventKind::InputAccepted)
            .map(|event| (event.turn_id, event.input_role, event.input_sha256))
            .collect::<Vec<_>>();
        assert_eq!(
            inputs,
            [(
                Some("turn-hash".to_string()),
                Some(AgentInputRole::Start),
                Some(crate::agent::message_sha256("summarize the logs"))
            )]
        );
    }

    #[test]
    fn opencode_reply_read_while_streaming_is_reported_once_finished() {
        let temp = TempDir::new().unwrap();
        let provider_db = temp.path().join("opencode.sqlite3");
        let conn = create_opencode_db(&provider_db);
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("opencode");
        let session_path = format!(
            "opencode://session?db={}&id=session-open",
            url::form_urlencoded::byte_serialize(provider_db.to_string_lossy().as_bytes())
                .collect::<String>()
        );
        let runtime = runtime(&metadata, AgentHarness::Opencode, session_path);
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        conn.execute(
            "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
            params![
                "stream-turn",
                "session-open",
                1_776_600_000_000_i64,
                r#"{"role":"user"}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
            params![
                "stream-answer",
                "session-open",
                1_776_600_001_000_i64,
                r#"{"role":"assistant","parentID":"stream-turn"}"#
            ],
        )
        .unwrap();
        // The reply's text part exists before its text does.
        conn.execute(
            "INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "stream-part",
                "stream-answer",
                "session-open",
                1_776_600_001_000_i64,
                r#"{"type":"text","text":"","time":{"start":1776600001000}}"#
            ],
        )
        .unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        assert!(!event_kinds(&store.read_page(after, 100).unwrap())
            .contains(&AgentEventKind::AssistantMessage));

        conn.execute(
            "UPDATE part SET data = ?1 WHERE id = 'stream-part'",
            params![r#"{"type":"text","text":"the whole answer","time":{"start":1776600001000,"end":1776600002000}}"#],
        )
        .unwrap();
        conn.execute(
            "UPDATE message SET data = ?1 WHERE id = 'stream-answer'",
            params![r#"{"role":"assistant","parentID":"stream-turn","finish":"stop","time":{"created":1776600001000,"completed":1776600002100}}"#],
        )
        .unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        let messages = page
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::AssistantMessage)
            .map(|event| event.text.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(messages, ["the whole answer"]);
        assert!(event_kinds(&page).contains(&AgentEventKind::TurnFinal));
    }

    #[test]
    fn opencode_projects_parts_and_finished_messages() {
        let temp = TempDir::new().unwrap();
        let provider_db = temp.path().join("opencode.sqlite3");
        let conn = create_opencode_db(&provider_db);
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("opencode");
        let session_path = format!(
            "opencode://session?db={}&id=session-open",
            url::form_urlencoded::byte_serialize(provider_db.to_string_lossy().as_bytes())
                .collect::<String>()
        );
        let runtime = runtime(&metadata, AgentHarness::Opencode, session_path);
        store.observe_agent(&metadata, &runtime).unwrap();
        let after = store.latest_sequence();
        conn.execute(
            "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
            params![
                "open-turn-1",
                "session-open",
                1_776_600_000_000_i64,
                r#"{"role":"user"}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
            params![
                "open-tool-1",
                "session-open",
                1_776_600_000_500_i64,
                r#"{"role":"assistant","parentID":"open-turn-1","finish":"tool-calls"}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "open-tool-part-1",
                "open-tool-1",
                "session-open",
                1_776_600_000_500_i64,
                r#"{"type":"text","text":"working","time":{"start":1776600000500,"end":1776600000600}}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
            params![
                "open-answer-1",
                "session-open",
                1_776_600_001_000_i64,
                r#"{"role":"assistant","parentID":"open-turn-1","finish":"stop","time":{"created":1776600001000,"completed":1776600002000}}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "open-part-1",
                "open-answer-1",
                "session-open",
                1_776_600_001_000_i64,
                r#"{"type":"text","text":"finished ✓","time":{"start":1776600001000,"end":1776600001900}}"#
            ],
        )
        .unwrap();
        store.observe_agent(&metadata, &runtime).unwrap();
        let page = store.read_page(after, 100).unwrap();
        assert!(event_kinds(&page).contains(&AgentEventKind::AssistantMessage));
        assert_eq!(
            page.events
                .iter()
                .filter(|event| event.kind == AgentEventKind::TurnFinal)
                .count(),
            1
        );
        assert!(page
            .events
            .iter()
            .all(|event| event.turn_id.as_deref() == Some("open-turn-1")));
        assert_eq!(
            page.events
                .iter()
                .find(|event| event.kind == AgentEventKind::TurnFinal)
                .map(|event| event.observed_at),
            DateTime::from_timestamp_millis(1_776_600_002_000_i64)
        );
    }

    #[test]
    fn retention_returns_explicit_cursor_gap_and_lifecycle_is_durable() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("codex.jsonl");
        fs::write(
            &session,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-retention\"}}\n",
        )
        .unwrap();
        let store = AgentEventStore::with_retention_limit(temp.path().join("events.sqlite3"), 3);
        let metadata = metadata("codex");
        let runtime = runtime(
            &metadata,
            AgentHarness::Codex,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        append(
            &session,
            concat!(
                "{\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-retained\"}}\n",
                "{\"ordinal\":2,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-retained\"}}}\n",
                "{\"ordinal\":3,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-retained\",\"last_agent_message\":\"done\"}}\n"
            ),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let gap = store.read_page(0, 100).unwrap();
        assert_eq!(gap.status, AgentEventStatus::CursorTooOld);
        assert_eq!(gap.recovery.unwrap().kind, "catalog_snapshot");

        store
            .record_unavailable(&metadata, Utc::now(), "metadata_cleared")
            .unwrap();
        let page = store
            .read_page(store.latest_sequence().saturating_sub(1), 100)
            .unwrap();
        assert_eq!(page.events[0].kind, AgentEventKind::AgentLifecycle);
        assert_eq!(page.events[0].lifecycle.as_deref(), Some("unavailable"));
        assert_eq!(page.events[0].reason.as_deref(), Some("metadata_cleared"));
    }

    fn managed_codex_agent(thread: &str) -> (AgentMetadata, AgentRuntimeSnapshot) {
        let mut metadata = metadata("codex");
        metadata.agent_id = format!("agent-{thread}");
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: thread.to_string(),
            session_id: format!("session-{thread}"),
            executable: "codex".to_string(),
            version: "test".to_string(),
            tui_args: vec![],
        });
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.alive = true;
        runtime.harness = AgentHarness::Codex;
        runtime.transport = AgentTransport::CodexAppServerTui;
        (metadata, runtime)
    }

    fn codex_turn(method: &str, thread: &str, turn: &str) -> serde_json::Value {
        serde_json::json!({"method": method, "params": {
            "threadId": thread,
            "turn": {"id": turn, "status": "completed", "items": [
                {"type": "agentMessage", "id": "answer", "text": "done"}]}}})
    }

    fn turn_ends(store: &AgentEventStore) -> Vec<(String, String, Option<String>, Option<String>)> {
        store
            .read_page(0, 1000)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == AgentEventKind::TurnFinal)
            .map(|event| {
                (
                    event.turn_id.unwrap(),
                    event.outcome.unwrap(),
                    event.reason,
                    event.detail,
                )
            })
            .collect()
    }

    #[test]
    fn a_turn_cut_off_by_a_mux_restart_ends_once() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("events.sqlite3");
        let store = AgentEventStore::new(path.clone());
        store.start_runtime_epoch().unwrap();
        let (metadata, runtime) = managed_codex_agent("thread-cut");
        let mut writer = store.writer().unwrap();
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        for message in [
            codex_turn("turn/started", "thread-cut", "turn-done"),
            codex_turn("turn/completed", "thread-cut", "turn-done"),
            codex_turn("turn/started", "thread-cut", "turn-cut"),
        ] {
            writer
                .observe_codex_app_server_notification(&metadata, &runtime, &message)
                .unwrap();
        }
        drop(writer);

        let restarted = AgentEventStore::new(path);
        restarted.start_runtime_epoch().unwrap();
        let ended = vec![
            ("turn-done".to_string(), "completed".to_string(), None, None),
            (
                "turn-cut".to_string(),
                "aborted".to_string(),
                Some("ended_with_agent".to_string()),
                Some("Wakterm's mux server restarted.".to_string()),
            ),
        ];
        assert_eq!(turn_ends(&restarted), ended);
        // The end comes just before the lifecycle event that caused it.
        let page = restarted.read_page(0, 1000).unwrap();
        let last = &page.events[page.events.len() - 2..];
        assert_eq!(last[0].turn_id.as_deref(), Some("turn-cut"));
        assert_eq!(last[1].reason.as_deref(), Some("mux_restarted"));

        // A new process following the same session reports the turn open
        // again and then its end; neither reaches consumers.
        let mut resumed = metadata.clone();
        resumed.codex_app_server.as_mut().unwrap().session_id = "session-resumed".into();
        assert_ne!(incarnation_id(&resumed), incarnation_id(&metadata));
        let mut writer = restarted.writer().unwrap();
        writer.observe_agent(&resumed, &runtime, None).unwrap();
        for message in [
            codex_turn("turn/started", "thread-cut", "turn-cut"),
            codex_turn("turn/completed", "thread-cut", "turn-cut"),
        ] {
            writer
                .observe_codex_app_server_notification(&resumed, &runtime, &message)
                .unwrap();
        }
        assert_eq!(turn_ends(&restarted), ended);
        let starts = restarted
            .read_page(0, 1000)
            .unwrap()
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::TurnStarted)
            .count();
        assert_eq!(starts, 2);
    }

    /// Projects Claude transcript records, returning each turn's start and
    /// end as `(turn, "started")` or `(turn, outcome:reason)`.
    fn claude_turns(records: &[serde_json::Value]) -> Vec<(String, String)> {
        claude_events(records)
            .into_iter()
            .filter_map(|event| {
                let turn = event.turn_id.clone()?;
                match event.kind {
                    AgentEventKind::TurnStarted => Some((turn, "started".to_string())),
                    AgentEventKind::TurnFinal => Some((
                        turn,
                        format!(
                            "{}:{}",
                            event.outcome.unwrap(),
                            event.reason.unwrap_or_default()
                        ),
                    )),
                    _ => None,
                }
            })
            .collect()
    }

    /// The events Claude transcript records project to, observed one by one.
    fn claude_events(records: &[serde_json::Value]) -> Vec<AgentEvent> {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        for record in records {
            append(&session, &format!("{record}\n"));
            store.observe_agent(&metadata, &runtime).unwrap();
        }
        store.read_page(0, 1000).unwrap().events
    }

    fn claude_user(uuid: &str, content: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"type": "user", "uuid": uuid, "sessionId": "session-claude",
            "timestamp": "2026-11-24T10:00:00Z", "message": {"role": "user", "content": content}})
    }

    fn claude_note(uuid: &str, text: &str) -> serde_json::Value {
        let mut record = claude_user(uuid, serde_json::json!([{"type": "text", "text": text}]));
        record["isMeta"] = true.into();
        record
    }

    fn claude_reply(
        uuid: &str,
        stop_reason: &str,
        content: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({"type": "assistant", "uuid": uuid, "sessionId": "session-claude",
            "timestamp": "2026-11-24T10:00:01Z", "message": {"role": "assistant",
            "model": "claude-test", "stop_reason": stop_reason, "content": content}})
    }

    fn claude_tool_call(uuid: &str) -> serde_json::Value {
        claude_reply(
            uuid,
            "tool_use",
            serde_json::json!([{"type": "tool_use", "id": format!("tool-{uuid}"), "name": "Skill", "input": {}}]),
        )
    }

    fn claude_tool_result(uuid: &str, call: &str) -> serde_json::Value {
        claude_user(
            uuid,
            serde_json::json!([{"type": "tool_result", "tool_use_id": format!("tool-{call}"), "content": "ok"}]),
        )
    }

    fn claude_answer(uuid: &str) -> serde_json::Value {
        claude_reply(
            uuid,
            "end_turn",
            serde_json::json!([{"type": "text", "text": "done"}]),
        )
    }

    fn turn(id: &str, what: &str) -> (String, String) {
        (id.to_string(), what.to_string())
    }

    /// A thinking block whose signature labels it `label`, as Claude 2.1.357
    /// writes it.
    fn claude_thinking(label: &str, text: &str) -> serde_json::Value {
        use base64::Engine;
        let mut header = b"\x08\x24\x18\x02\x38\x01\x42".to_vec();
        header.push(label.len() as u8);
        header.extend(label.bytes());
        let mut signature = b"\x08\x04\x12\xe0\x07\n".to_vec();
        signature.push(header.len() as u8);
        signature.extend(header);
        signature.extend([0x12, 0x0c]);
        signature.extend([0xa5; 200]);
        serde_json::json!({"type": "thinking", "thinking": text,
            "signature": base64::engine::general_purpose::STANDARD.encode(signature)})
    }

    #[test]
    fn a_working_claude_keeps_its_last_turn_end_and_notes_new_messages() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("session-claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let path = temp.path().join("events.sqlite3");
        let store = AgentEventStore::new(path.clone());
        let mut metadata = metadata("claude");
        let mut runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        let mut writer = store.writer().unwrap();
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        let at = |second: u32| format!("2026-11-24T10:00:{second:02}Z");
        let time = |second| Some(at(second).parse::<DateTime<Utc>>().unwrap());
        let mut step = |mut record: serde_json::Value, second| {
            record["timestamp"] = at(second).into();
            append(&session, &format!("{record}\n"));
            let observed = writer.observe_agent(&metadata, &runtime, None).unwrap();
            // The transcript's latest text, as its reader takes it.
            runtime.turn_state = AgentTurnState::WaitingOnAgent;
            runtime.last_turn_completed_at = time(second);
            crate::apply_agent_event_observation(&mut runtime, observed);
            (runtime.last_message_at, runtime.last_turn_completed_at)
        };
        let note = serde_json::json!([{"type": "text", "text": "looking"}]);

        assert_eq!(step(claude_user("u1", "one".into()), 1), (time(1), None));
        assert_eq!(step(claude_answer("a1"), 5), (time(1), time(5)));
        assert_eq!(
            step(claude_user("u2", "two".into()), 10),
            (time(10), time(5))
        );
        // Text, tool calls and their results during the turn are neither.
        for (record, second) in [
            (claude_reply("n2", "tool_use", note), 12),
            (claude_tool_call("t2"), 13),
            (claude_tool_result("r2", "t2"), 14),
        ] {
            assert_eq!(step(record, second), (time(10), time(5)));
        }
        let steer = serde_json::json!({"type": "queue-operation", "operation": "enqueue",
            "sessionId": "session-claude", "content": "also this"});
        assert_eq!(step(steer, 20), (time(20), time(5)));
        assert_eq!(step(claude_answer("a2"), 30), (time(20), time(30)));

        // Both outlive the process and the server.
        drop(writer);
        metadata.adopted_pid = Some(43);
        let mut writer = AgentEventStore::new(path).writer().unwrap();
        let observed = writer.observe_agent(&metadata, &runtime, None).unwrap();
        assert_eq!(
            (observed.last_message_at, observed.last_turn_ended_at),
            (time(20), time(30))
        );
    }

    #[test]
    fn claude_notes_shown_to_the_user_are_messages_and_its_reasoning_is_not() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        let step = |uuid: &str, stop: &str, block: serde_json::Value| {
            format!("{}\n", claude_reply(uuid, stop, serde_json::json!([block])))
        };
        // Notes from before the session is followed are not reported.
        fs::write(
            &session,
            step("old", "tool_use", claude_thinking("narration", "old note")),
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("claude");
        let runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();

        let mut unlabeled = claude_thinking("narration", "private");
        unlabeled["signature"] = "".into();
        let mut sidechain = claude_reply(
            "side",
            "tool_use",
            serde_json::json!([claude_thinking("narration", "subagent note")]),
        );
        sidechain["isSidechain"] = true.into();
        let text = serde_json::json!({"type": "text", "text": "Checking."});
        for lines in [
            format!(
                "{}\n",
                claude_user("ask", serde_json::json!("which Claude"))
            ),
            step(
                "n1",
                "tool_use",
                claude_thinking("narration", "I'm Opus.\n\n"),
            ),
            format!("{}\n", claude_tool_call("call")),
            format!("{}\n", claude_tool_result("result", "call")),
            step("t1", "tool_use", text),
            step("r1", "tool_use", claude_thinking("thinking", "private")),
            step(
                "r2",
                "tool_use",
                claude_thinking("other", "narration private"),
            ),
            step("r3", "tool_use", unlabeled),
            step("n2", "tool_use", claude_thinking("narration", "  ")),
            format!("{sidechain}\n"),
            // A note does not end the turn; the reply after it does.
            step("n3", "end_turn", claude_thinking("narration", "Last step.")),
            format!("{}\n", claude_answer("answer")),
        ] {
            append(&session, &lines);
            store.observe_agent(&metadata, &runtime).unwrap();
        }
        store.observe_agent(&metadata, &runtime).unwrap();

        let events = store.read_page(0, 100).unwrap().events;
        let texts = |kind: AgentEventKind| {
            events
                .iter()
                .filter(|event| event.kind == kind)
                .map(|event| (event.turn_id.clone().unwrap(), event.text.clone().unwrap()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts(AgentEventKind::AssistantMessage),
            [
                turn("ask", "I'm Opus."),
                turn("ask", "Checking."),
                turn("ask", "Last step."),
                turn("ask", "done"),
            ]
        );
        assert_eq!(texts(AgentEventKind::TurnFinal), [turn("ask", "done")]);
    }

    #[test]
    fn a_note_claude_adds_to_a_running_turn_continues_it() {
        // What Claude records when a turn loads a skill through a tool.
        let turns = claude_turns(&[
            claude_user("ask", serde_json::json!("review this")),
            claude_tool_call("call"),
            claude_tool_result("result", "call"),
            claude_note("skill", "Base directory for this skill: /skills/review"),
            claude_tool_call("call-2"),
            claude_tool_result("result-2", "call-2"),
            claude_answer("answer"),
        ]);
        assert_eq!(
            turns,
            vec![turn("ask", "started"), turn("ask", "completed:")]
        );
    }

    #[test]
    fn a_note_that_wakes_claude_between_turns_starts_one() {
        let turns = claude_turns(&[
            claude_user("ask", serde_json::json!("hello")),
            claude_answer("answer"),
            claude_note("message", "Another Claude session sent a message: hi"),
            claude_answer("answer-2"),
            claude_note(
                "caveat",
                "<local-command-caveat>The command below was run directly in Claude Code.</local-command-caveat>",
            ),
            claude_user(
                "clear",
                serde_json::json!("<command-name>/clear</command-name>\n<command-message>clear</command-message>\n<command-args></command-args>"),
            ),
        ]);
        assert_eq!(
            turns,
            vec![
                turn("ask", "started"),
                turn("ask", "completed:"),
                turn("message", "started"),
                turn("message", "completed:"),
                turn("clear", "started"),
            ]
        );
    }

    #[test]
    fn an_interruption_ends_the_claude_turn_it_stops() {
        let turns = claude_turns(&[
            claude_user("ask", serde_json::json!("wait three minutes")),
            claude_tool_call("call"),
            claude_tool_result("result", "call"),
            claude_user(
                "stop",
                serde_json::json!([{"type": "text", "text": "[Request interrupted by user]"}]),
            ),
            claude_user("next", serde_json::json!("never mind")),
            claude_answer("answer"),
        ]);
        assert_eq!(
            turns,
            vec![
                turn("ask", "started"),
                turn("ask", "aborted:interrupted"),
                turn("next", "started"),
                turn("next", "completed:"),
            ]
        );
    }

    #[test]
    fn input_right_after_a_claude_provider_error_ends_the_stopped_turn() {
        let mut expired = claude_reply(
            "expired",
            "stop_sequence",
            serde_json::json!([{"type": "text", "text": "Login expired · Please run /login"}]),
        );
        expired["message"]["model"] = "<synthetic>".into();
        expired["isApiErrorMessage"] = true.into();
        let turns = claude_turns(&[
            claude_user("ask", serde_json::json!("check the deploy")),
            expired,
            claude_user("again", serde_json::json!("check the deploy")),
        ]);
        assert_eq!(
            turns,
            vec![
                turn("ask", "started"),
                turn("ask", "aborted:provider_error"),
                turn("again", "started"),
            ]
        );
    }

    #[test]
    fn input_while_a_claude_turn_runs_starts_a_turn_without_ending_the_first() {
        // The transcript does not say whether Claude takes such input into
        // the running turn, so neither a steer nor an end is guessed.
        let turns = claude_turns(&[
            claude_user("ask", serde_json::json!("look at the logs")),
            claude_tool_call("call"),
            claude_tool_result("result", "call"),
            claude_user("more", serde_json::json!("the mux ones")),
            claude_answer("answer"),
        ]);
        assert_eq!(
            turns,
            vec![
                turn("ask", "started"),
                turn("more", "started"),
                turn("more", "completed:")
            ]
        );
    }

    #[test]
    fn a_local_command_completes_with_the_output_claude_records() {
        let command = |uuid: &str, name: &str| {
            claude_user(
                uuid,
                serde_json::json!(format!(
                    "<command-name>/{name}</command-name>\n<command-message>{name}</command-message>\n<command-args></command-args>"
                )),
            )
        };
        let printed = |uuid: &str, text: &str| claude_user(uuid, serde_json::json!(text));
        // Commands Claude keeps out of the conversation, as `/rename` and,
        // while a turn runs, `/login`.
        let system = |mut record: serde_json::Value| {
            record["type"] = "system".into();
            record["subtype"] = "local_command".into();
            record["content"] = record["message"]["content"].take();
            record
        };
        let note_after = |parent: &str, mut note: serde_json::Value| {
            note["parentUuid"] = parent.into();
            note
        };
        let finals = |records: &[serde_json::Value]| {
            claude_events(records)
                .into_iter()
                .filter(|event| event.kind == AgentEventKind::TurnFinal)
                .map(|event| {
                    format!(
                        "{} {} {}: {}",
                        event.turn_id.unwrap(),
                        event.outcome.unwrap(),
                        event.reason.unwrap_or_default(),
                        event.text.unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
        };
        let effort = "<local-command-stdout>Set effort level to high</local-command-stdout>";
        assert_eq!(
            finals(&[
                command("effort", "effort"),
                printed("e", effort),
                command("clear", "clear"),
                system(printed("c", "<local-command-stdout></local-command-stdout>")),
                command("compact", "compact"),
                printed(
                    "o",
                    "<local-command-stdout>\u{1b}[2mCompacted (ctrl+o)\u{1b}[22m</local-command-stdout>"
                ),
                command("bad", "model"),
                printed("b", "<local-command-stderr>No such\nmodel</local-command-stderr>"),
                system(command("rename", "rename")),
                system(printed("r", "<local-command-stdout>Renamed</local-command-stdout>")),
                note_after("r", claude_note("named", "The user named this session")),
                claude_user("ask", serde_json::json!("hello")),
                claude_answer("answer"),
            ]),
            [
                "effort completed command: Set effort level to high",
                "clear completed command: ",
                "compact completed command: Compacted (ctrl+o)",
                "bad completed command: No such\nmodel",
                "rename completed command: Renamed",
                "ask completed : done",
            ]
        );
        // The note Claude adds about `/rename` starts nothing.
        assert_eq!(
            claude_turns(&[
                system(command("rename", "rename")),
                system(printed(
                    "r",
                    "<local-command-stdout>Renamed</local-command-stdout>"
                )),
                note_after("r", claude_note("named", "The user named this session")),
            ]),
            [
                turn("rename", "started"),
                turn("rename", "completed:command")
            ]
        );
        // One run while Claude works leaves the running turn to its reply.
        for (login, output) in [
            (command("login", "login"), printed("l", effort)),
            (
                system(command("login", "login")),
                system(printed("l", effort)),
            ),
        ] {
            assert_eq!(
                finals(&[
                    claude_user("ask", serde_json::json!("look at the logs")),
                    claude_tool_call("call"),
                    login,
                    output,
                    claude_tool_result("result", "call"),
                    claude_answer("answer"),
                ]),
                [
                    "login completed command: Set effort level to high",
                    "ask completed : done",
                ]
            );
        }
        // A skill ends with Claude's reply, and output without its command
        // ends nothing.
        assert_eq!(
            finals(&[
                command("skill", "review"),
                claude_note("body", "Review the change."),
                claude_tool_call("call"),
                system(printed("s", effort)),
                claude_tool_result("result", "call"),
                claude_answer("answer"),
            ]),
            ["skill completed : done"]
        );
    }

    #[test]
    fn input_to_a_resumed_claude_process_starts_a_turn() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        fs::write(
            &session,
            "{\"type\":\"mode\",\"sessionId\":\"session-claude\"}\n",
        )
        .unwrap();
        let path = temp.path().join("events.sqlite3");
        let store = AgentEventStore::new(path.clone());
        store.start_runtime_epoch().unwrap();
        let metadata = metadata("claude");
        let first_runtime = runtime(
            &metadata,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &first_runtime).unwrap();
        append(
            &session,
            &format!("{}\n", claude_user("ask", serde_json::json!("work"))),
        );
        store.observe_agent(&metadata, &first_runtime).unwrap();

        let restarted = AgentEventStore::new(path);
        restarted.start_runtime_epoch().unwrap();
        let mut resumed = metadata.clone();
        resumed.adopted_pid = Some(43);
        let resumed_runtime = runtime(
            &resumed,
            AgentHarness::Claude,
            session.to_string_lossy().into(),
        );
        restarted.observe_agent(&resumed, &resumed_runtime).unwrap();
        append(
            &session,
            &[
                claude_user("resume", serde_json::json!("Continue where you left off.")),
                claude_answer("answer"),
            ]
            .map(|record| format!("{record}\n"))
            .concat(),
        );
        restarted.observe_agent(&resumed, &resumed_runtime).unwrap();

        let turns = restarted
            .read_page(0, 1000)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    AgentEventKind::TurnStarted | AgentEventKind::TurnFinal
                )
            })
            .map(|event| (event.turn_id.unwrap(), event.outcome, event.reason))
            .collect::<Vec<_>>();
        assert_eq!(
            turns,
            vec![
                ("ask".to_string(), None, None),
                (
                    "ask".to_string(),
                    Some("aborted".to_string()),
                    Some("ended_with_agent".to_string())
                ),
                ("resume".to_string(), None, None),
                ("resume".to_string(), Some("completed".to_string()), None),
            ]
        );
    }

    #[test]
    fn input_after_a_refusal_ends_the_refused_turn() {
        let refused = || {
            claude_reply(
                "refused",
                "refusal",
                serde_json::json!([{"type": "thinking", "thinking": ""}]),
            )
        };
        let note = claude_note(
            "note",
            "Your response above was stopped by a safety classifier.",
        );
        // Claude leaves the turn to the user, who writes again.
        let left = claude_turns(&[
            claude_user("ask", serde_json::json!("summarize the thread")),
            refused(),
            note.clone(),
            claude_user("again", serde_json::json!("what model are you?")),
        ]);
        assert_eq!(
            left,
            vec![
                turn("ask", "started"),
                turn("ask", "aborted:policy_blocked"),
                turn("again", "started"),
            ]
        );
        // Claude continues the turn on another model.
        let continued = claude_turns(&[
            claude_user("ask", serde_json::json!("summarize the thread")),
            refused(),
            note,
            claude_answer("answer"),
        ]);
        assert_eq!(
            continued,
            vec![turn("ask", "started"), turn("ask", "completed:")]
        );
    }

    #[test]
    fn a_claude_session_followed_mid_turn_names_the_turn_its_prompt_started() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("claude.jsonl");
        let records = [
            claude_user("ask", serde_json::json!("review this")),
            claude_tool_call("call"),
            claude_tool_result("result", "call"),
            claude_note("skill", "Base directory for this skill: /skills/review"),
        ];
        fs::write(
            &session,
            records
                .iter()
                .map(|record| format!("{record}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let (current, _, _) = latest_jsonl_turn(&session, "claude", "source").unwrap();
        assert_eq!(current.as_deref(), Some("ask"));
    }

    #[test]
    fn a_turn_end_written_before_the_process_exits_is_its_only_end() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("codex.jsonl");
        fs::write(
            &session,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-codex\"}}\n",
        )
        .unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        let metadata = metadata("codex");
        let mut runtime = runtime(
            &metadata,
            AgentHarness::Codex,
            session.to_string_lossy().into(),
        );
        store.observe_agent(&metadata, &runtime).unwrap();
        let started = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-1\"}}\n";
        let complete = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-1\",\"last_agent_message\":\"done\"}}\n";
        append(&session, started);
        store.observe_agent(&metadata, &runtime).unwrap();
        append(&session, complete);
        runtime.alive = false;
        store.observe_agent(&metadata, &runtime).unwrap();
        // The provider reporting the end again adds nothing.
        append(&session, complete);
        runtime.alive = true;
        store.observe_agent(&metadata, &runtime).unwrap();

        assert_eq!(
            turn_ends(&store),
            vec![("turn-1".to_string(), "completed".to_string(), None, None)]
        );
        let page = store.read_page(0, 100).unwrap();
        let exit = page
            .events
            .iter()
            .position(|event| event.reason.as_deref() == Some("process_exited"))
            .unwrap();
        let end = page
            .events
            .iter()
            .position(|event| event.kind == AgentEventKind::TurnFinal)
            .unwrap();
        assert!(end < exit);
    }

    #[test]
    fn a_turn_ends_when_its_process_exits_or_its_pane_closes() {
        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        let (metadata, mut runtime) = managed_codex_agent("thread-exit");
        let (closed, closed_runtime) = managed_codex_agent("thread-closed");
        let mut writer = store.writer().unwrap();
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        writer
            .observe_agent(&closed, &closed_runtime, None)
            .unwrap();
        writer
            .observe_codex_app_server_notification(
                &metadata,
                &runtime,
                &codex_turn("turn/started", "thread-exit", "turn-exit"),
            )
            .unwrap();
        writer
            .observe_codex_app_server_notification(
                &closed,
                &closed_runtime,
                &codex_turn("turn/started", "thread-closed", "turn-closed"),
            )
            .unwrap();

        runtime.alive = false;
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        writer
            .record_unavailable(&closed, Utc::now(), "metadata_cleared")
            .unwrap();
        // Observing the dead process again adds nothing.
        writer.observe_agent(&metadata, &runtime, None).unwrap();

        let reason = Some("ended_with_agent".to_string());
        assert_eq!(
            turn_ends(&store),
            vec![
                (
                    "turn-exit".to_string(),
                    "aborted".to_string(),
                    reason.clone(),
                    Some("The agent's process exited.".to_string())
                ),
                (
                    "turn-closed".to_string(),
                    "aborted".to_string(),
                    reason,
                    Some("The agent stopped being registered.".to_string())
                ),
            ]
        );
    }

    #[test]
    fn managed_codex_records_each_user_message_as_input() {
        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        let mut metadata = metadata("codex");
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-input".to_string(),
            session_id: "session-input".to_string(),
            executable: "codex".to_string(),
            version: "test".to_string(),
            tui_args: vec![],
        });
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.alive = true;
        runtime.harness = AgentHarness::Codex;
        runtime.transport = AgentTransport::CodexAppServerTui;
        let user_message = |id: &str, text: &str| {
            serde_json::json!({"method": "item/started", "params": {
                "threadId": "thread-input", "turnId": "turn-1",
                "item": {"type": "userMessage", "id": id,
                    "content": [{"type": "text", "text": text, "text_elements": []}]}}})
        };
        // An admission sent the first message.
        store
            .register_pending_input(
                "request-fix",
                &metadata.agent_id,
                &incarnation_id(&metadata).unwrap(),
                "fix the build",
            )
            .unwrap();
        let mut writer = store.writer().unwrap();
        for message in [
            user_message("item-1", "fix the build"),
            user_message("item-2", "also run the tests"),
            // Duplicate delivery records one event.
            user_message("item-2", "also run the tests"),
            serde_json::json!({"method": "item/started", "params": {
                "threadId": "thread-input", "turnId": "turn-1",
                "item": {"type": "agentMessage", "id": "item-3", "text": ""}}}),
        ] {
            writer
                .observe_codex_app_server_notification(&metadata, &runtime, &message)
                .unwrap();
        }
        let accepted = store
            .read_page(0, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|event| event.kind == AgentEventKind::InputAccepted)
            .map(|event| {
                (
                    event.input_sha256.unwrap(),
                    event.turn_id,
                    event.input_role,
                    event.request_id,
                )
            })
            .collect::<Vec<_>>();
        // The turn's first message started it; the next one steered it.
        assert_eq!(
            accepted,
            vec![
                (
                    crate::agent::message_sha256("fix the build"),
                    Some("turn-1".to_string()),
                    Some(AgentInputRole::Start),
                    Some("request-fix".to_string())
                ),
                (
                    crate::agent::message_sha256("also run the tests"),
                    Some("turn-1".to_string()),
                    Some(AgentInputRole::Steer),
                    None
                ),
            ]
        );
    }

    #[test]
    fn codex_policy_failure_without_assistant_text_has_safe_terminal_detail() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("events.sqlite3");
        let store = AgentEventStore::new(path.clone());
        store.start_runtime_epoch().unwrap();
        let mut metadata = metadata("codex");
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-policy".to_string(),
            session_id: "session-policy".to_string(),
            executable: "codex".to_string(),
            version: "test".to_string(),
            tui_args: vec![],
        });
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.alive = true;
        runtime.harness = AgentHarness::Codex;
        runtime.transport = AgentTransport::CodexAppServerTui;
        let notifications: Vec<Value> =
            serde_json::from_str(include_str!("../test-data/codex-policy-failed-turn.json"))
                .unwrap();
        let mut writer = store.writer().unwrap();
        for notification in &notifications[..2] {
            writer
                .observe_codex_app_server_notification(&metadata, &runtime, notification)
                .unwrap();
        }
        assert!(!store
            .read_page(0, 100)
            .unwrap()
            .events
            .iter()
            .any(|event| event.kind == AgentEventKind::TurnFinal));
        // The terminal payload is sufficient even if its preceding error
        // notification was missed. Duplicate delivery preserves one final.
        for _ in 0..2 {
            writer
                .observe_codex_app_server_notification(&metadata, &runtime, &notifications[2])
                .unwrap();
        }
        drop(writer);
        drop(store);
        let reopened = AgentEventStore::new(path);
        let page = reopened.read_page(0, 100).unwrap();
        let finals: Vec<_> = page
            .events
            .iter()
            .filter(|event| event.kind == AgentEventKind::TurnFinal)
            .collect();
        assert_eq!(finals.len(), 1);
        let event = finals[0];
        assert_eq!(event.turn_id.as_deref(), Some("turn-policy"));
        assert_eq!(event.outcome.as_deref(), Some("aborted"));
        assert_eq!(event.reason.as_deref(), Some("policy_blocked"));
        assert_eq!(event.detail.as_deref(), Some("Codex could not complete this turn because the provider blocked the response under its content policy."));
        assert_eq!(event.text, None);
        assert_eq!(event.recoverable, None);
        assert!(!page
            .events
            .iter()
            .any(|event| event.kind == AgentEventKind::AssistantMessage));
        assert!(page
            .events
            .iter()
            .any(|event| event.sequence > finals[0].sequence
                && event.turn_state.as_deref() == Some("waiting_on_user")));
        let serialized = serde_json::to_string(&page).unwrap();
        assert!(!serialized.contains("RAW_PROVIDER_DIAGNOSTIC"));
        assert!(!serialized.contains("PRIVATE_DIAGNOSTIC_PAYLOAD"));

        let fixtures: Value =
            serde_json::from_str(include_str!("../../docs/agent-api/v1/golden-fixtures.json"))
                .unwrap();
        let golden: AgentEvent =
            serde_json::from_value(fixtures["policy_aborted_turn_final"].clone()).unwrap();
        assert_eq!(event.reason, golden.reason);
        assert_eq!(event.detail, golden.detail);
        assert_eq!(event.outcome, golden.outcome);
        assert_eq!(event.text, golden.text);

        let mut writer = reopened.writer().unwrap();
        for status in ["completed", "interrupted"] {
            let mut completion = notifications[2].clone();
            completion["params"]["turn"]["id"] = serde_json::json!(status);
            completion["params"]["turn"]["status"] = serde_json::json!(status);
            completion["params"]["turn"]["error"] = Value::Null;
            writer
                .observe_codex_app_server_notification(&metadata, &runtime, &completion)
                .unwrap();
        }
        let page = reopened.read_page(0, 100).unwrap();
        for status in ["completed", "interrupted"] {
            let event = page
                .events
                .iter()
                .find(|event| {
                    event.kind == AgentEventKind::TurnFinal
                        && event.turn_id.as_deref() == Some(status)
                })
                .unwrap();
            assert_eq!(event.reason, None);
            assert_eq!(event.detail, None);
        }
    }

    #[test]
    fn codex_capacity_failure_matches_terminal_contract() {
        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        let mut metadata = metadata("codex");
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-policy".to_string(),
            session_id: "session-capacity".to_string(),
            executable: "codex".to_string(),
            version: "test".to_string(),
            tui_args: vec![],
        });
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.alive = true;
        runtime.transport = AgentTransport::CodexAppServerTui;
        let mut notifications: Vec<Value> =
            serde_json::from_str(include_str!("../test-data/codex-policy-failed-turn.json"))
                .unwrap();
        notifications[2]["params"]["turn"]["error"]["codexErrorInfo"] =
            serde_json::json!("serverOverloaded");
        store
            .writer()
            .unwrap()
            .observe_codex_app_server_notification(&metadata, &runtime, &notifications[2])
            .unwrap();
        let page = store.read_page(0, 100).unwrap();
        let event = page
            .events
            .iter()
            .find(|event| event.kind == AgentEventKind::TurnFinal)
            .unwrap();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../docs/agent-api/v1/golden-fixtures.json"))
                .unwrap();
        let golden: AgentEvent =
            serde_json::from_value(fixtures["capacity_aborted_turn_final"].clone()).unwrap();
        assert_eq!(event.reason, golden.reason);
        assert_eq!(event.detail, golden.detail);
        assert_eq!(event.outcome, golden.outcome);
        assert_eq!(event.text, None);
        assert_eq!(event.recoverable, None);
        let serialized = serde_json::to_string(event).unwrap();
        assert!(!serialized.contains("RAW_PROVIDER_DIAGNOSTIC"));
        assert!(!serialized.contains("PRIVATE_DIAGNOSTIC_PAYLOAD"));
    }

    #[test]
    fn codex_terminal_failure_classifies_codes_without_exposing_payloads() {
        for (info, reason) in [
            (
                serde_json::json!("misalignmentPolicyViolation"),
                "policy_blocked",
            ),
            (serde_json::json!("contextWindowExceeded"), "context_limit"),
            (serde_json::json!("sessionBudgetExceeded"), "usage_limit"),
            (serde_json::json!("usageLimitExceeded"), "usage_limit"),
            (serde_json::json!("rateLimitExceeded"), "rate_limited"),
            (
                serde_json::json!({"httpConnectionFailed": {"httpStatusCode": 503}}),
                "provider_unavailable",
            ),
            (serde_json::json!("serverOverloaded"), "model_at_capacity"),
            (
                serde_json::json!({"responseStreamDisconnected": {"httpStatusCode": 503}}),
                "provider_unavailable",
            ),
            (
                serde_json::json!({"responseStreamConnectionFailed": {"httpStatusCode": 503}}),
                "provider_unavailable",
            ),
            (serde_json::json!("unauthorized"), "authentication_failed"),
            (serde_json::json!("badRequest"), "invalid_request"),
            (serde_json::json!("sandboxError"), "sandbox_error"),
            (serde_json::json!("futureProviderCode"), "provider_error"),
            (Value::Null, "provider_error"),
        ] {
            let error = serde_json::json!({"codexErrorInfo": info, "message": "PRIVATE", "additionalDetails": "PRIVATE"});
            let (actual, detail) = codex_terminal_failure(Some(&error));
            assert_eq!(actual, reason);
            assert!(!detail.contains("PRIVATE"));
        }
        assert_eq!(codex_terminal_failure(None).0, "provider_error");
    }

    #[test]
    fn live_event_dtos_match_the_v1_golden_pages() {
        let fixtures: Value =
            serde_json::from_str(include_str!("../../docs/agent-api/v1/golden-fixtures.json"))
                .unwrap();
        let page: AgentEventPage = serde_json::from_value(fixtures["event_page"].clone()).unwrap();
        assert_eq!(page.schema, AGENT_EVENT_SCHEMA);
        assert_eq!(page.status, AgentEventStatus::Ok);
        assert_eq!(page.events[0].kind, AgentEventKind::AgentLifecycle);
        assert_eq!(page.events[6].kind, AgentEventKind::TurnFinal);

        let gap: AgentEventPage =
            serde_json::from_value(fixtures["cursor_too_old"].clone()).unwrap();
        assert_eq!(gap.status, AgentEventStatus::CursorTooOld);
        assert_eq!(
            gap.recovery.as_ref().map(|recovery| recovery.kind.as_str()),
            Some("catalog_snapshot")
        );
    }

    #[test]
    #[ignore]
    fn bench_agent_infra_idle_event_reads() {
        let temp = TempDir::new().unwrap();
        let store = AgentEventStore::new(temp.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        for _ in 0..100 {
            store.read_page(0, 100).unwrap();
        }
        let started = std::time::Instant::now();
        for _ in 0..20_000 {
            std::hint::black_box(store.read_page(0, 100).unwrap());
        }
        eprintln!("BENCH_EVENT_READ_NS={}", started.elapsed().as_nanos());
    }
}
