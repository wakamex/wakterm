//! Grok Build, from version 2.0, which keeps each session in a SQLite
//! database of its own.
//!
//! `<home>/active_sessions.json`, with `~/.grok` or GROK_HOME as the home,
//! lists each running Grok's process, that process's start time, folder and
//! session. The session is in
//! `<home>/agent-host/sessions/<session uuid>/session.sqlite`, as a tree of
//! protocol buffer messages, each stored in `cursorDiskKV` under the hash
//! that names it. `ItemTable`'s `agentHost:sessionManifest` names the root,
//! an `agent.v1.ConversationStateStructure`, whose `turns` hold the user's
//! message, the steps taken since, and, once the turn is over, a record of
//! how and when it ended. The field numbers below come from the message
//! definitions in Grok 2.0.25's own program.
//!
//! While a turn runs, Grok replaces the root with each step, so a reader
//! goes by the turns' own times and IDs and not by their place in the store.

use crate::agent::{
    AgentObservedTurn, AgentObservedTurnOutcome, AgentTurnState, HarnessObservation,
};
use crate::agent_event::{
    input_accepted, observer_failure, AgentEventKind, AgentInputRole, PendingEvent,
};
use anyhow::Context;
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::convert::TryFrom;
use std::path::{Path, PathBuf};

/// The home of the Grok process `pid`: its environment's GROK_HOME, or
/// `~/.grok`.
pub(crate) fn home_for(pid: Option<u32>) -> Option<PathBuf> {
    std::env::var_os("WAKTERM_AGENT_GROK_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            crate::agent::harness_dir(
                pid,
                "GROK_HOME",
                crate::agent::home_dir().map(|home| home.join(".grok")),
            )
        })
}

pub(crate) fn sessions_dir(home: &Path) -> PathBuf {
    home.join("agent-host").join("sessions")
}

fn session_database(home: &Path, session_id: &str) -> PathBuf {
    sessions_dir(home).join(session_id).join("session.sqlite")
}

/// The session a database belongs to: the name of its directory.
pub(crate) fn session_id_of(database: &Path) -> Option<String> {
    database
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|name| crate::agent::is_uuid(name))
        .map(str::to_string)
}

#[derive(Deserialize)]
struct ActiveSession {
    session_id: String,
    pid: u32,
    /// The process's start time in clock ticks since boot, on Linux.
    #[serde(default)]
    pid_start: Option<u64>,
    #[serde(default)]
    cwd: String,
    opened_at: DateTime<Utc>,
}

/// The session the Grok process `pid` runs, or, for an unknown process, the
/// one opened last in `cwd`. Entries of processes that died stay behind, so
/// one whose start time differs from `start_time` is another process's.
fn active_session(
    home: &Path,
    pid: Option<u32>,
    start_time: Option<u64>,
    cwd: &str,
) -> Option<String> {
    let list = std::fs::read(home.join("active_sessions.json")).ok()?;
    let sessions: Vec<ActiveSession> = serde_json::from_slice(&list).ok()?;
    sessions
        .into_iter()
        .filter(|session| match pid {
            Some(pid) => {
                session.pid == pid
                    && start_time
                        .zip(session.pid_start)
                        .is_none_or(|(expected, listed)| expected == listed)
            }
            None => session.cwd == cwd,
        })
        .filter(|session| crate::agent::is_uuid(&session.session_id))
        .max_by_key(|session| session.opened_at)
        .map(|session| session.session_id)
}

/// The session a launch command names: `--resume UUID`, `-r UUID`, or a new
/// one with `--session-id UUID` or `-s UUID`.
pub(crate) fn named_session(launch_cmd: &str) -> Option<String> {
    let argv = shell_words::split(launch_cmd).ok()?;
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        let named = match arg.as_str() {
            "--resume" | "-r" | "--session-id" | "-s" => args.next().map(String::as_str),
            _ => arg
                .strip_prefix("--resume=")
                .or_else(|| arg.strip_prefix("--session-id=")),
        };
        if let Some(id) = named {
            return crate::agent::is_uuid(id).then(|| id.to_string());
        }
    }
    None
}

/// One field of a protocol buffer message. Fixed-width fields, which none of
/// the fields read here are, are skipped.
enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

/// The fields of a protocol buffer message in the order they were written,
/// or None when the bytes are not one.
fn fields(mut bytes: &[u8]) -> Option<Vec<(u64, Field<'_>)>> {
    fn varint(bytes: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (byte, rest) = bytes.split_first()?;
            *bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = bytes.split_at_checked(len)?;
        *bytes = rest;
        Some(taken)
    }
    let mut found = Vec::new();
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        let field = match tag & 7 {
            0 => Field::Number(varint(&mut bytes)?),
            1 => {
                take(&mut bytes, 8)?;
                continue;
            }
            2 => {
                let len = usize::try_from(varint(&mut bytes)?).ok()?;
                Field::Bytes(take(&mut bytes, len)?)
            }
            5 => {
                take(&mut bytes, 4)?;
                continue;
            }
            _ => return None,
        };
        found.push((tag >> 3, field));
    }
    Some(found)
}

/// A parsed message, for reading fields by number.
struct Message<'a>(Vec<(u64, Field<'a>)>);

impl<'a> Message<'a> {
    fn parse(bytes: &'a [u8]) -> anyhow::Result<Self> {
        fields(bytes)
            .map(Self)
            .context("Grok's session holds a message Wakterm cannot parse")
    }

    fn all(&self, number: u64) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.0.iter().filter_map(move |(found, field)| match field {
            Field::Bytes(bytes) if *found == number => Some(*bytes),
            _ => None,
        })
    }

    fn bytes(&self, number: u64) -> Option<&'a [u8]> {
        self.all(number).last()
    }

    fn text(&self, number: u64) -> Option<String> {
        self.bytes(number)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }

    fn number(&self, number: u64) -> Option<u64> {
        self.0.iter().rev().find_map(|(found, field)| match field {
            Field::Number(value) if *found == number => Some(*value),
            _ => None,
        })
    }

    /// A time kept in microseconds, or in an older field in milliseconds.
    fn time(&self, micros: u64, millis: u64) -> Option<DateTime<Utc>> {
        let micros = self
            .number(micros)
            .or_else(|| self.number(millis)?.checked_mul(1000))?;
        Utc.timestamp_micros(i64::try_from(micros).ok()?).single()
    }
}

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum End {
    Completed,
    Interrupted,
    /// Ended by an error, with what Grok said about it.
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub at: DateTime<Utc>,
    pub text: String,
}

/// A turn of a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Turn {
    /// The ID of the message that started it.
    pub id: String,
    pub started_at: DateTime<Utc>,
    /// What the user sent, or None for a turn Grok started itself, such as
    /// one that handles a finished background task. A message by which a
    /// Stop hook kept Grok working continues its turn and is no input.
    pub input: Option<String>,
    /// Input that joined the turn while it ran, with its time.
    pub steers: Vec<(DateTime<Utc>, String)>,
    pub replies: Vec<Reply>,
    pub ended: Option<(DateTime<Utc>, End)>,
}

impl Turn {
    /// The reply the turn ended with.
    fn final_message(&self) -> Option<String> {
        matches!(self.ended, Some((_, End::Completed)))
            .then(|| self.replies.last().map(|reply| reply.text.clone()))
            .flatten()
    }

    fn latest_activity(&self) -> DateTime<Utc> {
        self.steers
            .iter()
            .map(|(at, _)| *at)
            .chain(self.replies.iter().map(|reply| reply.at))
            .fold(self.started_at, DateTime::max)
    }
}

/// How the ID of a message a Stop hook sent Grok begins.
const STOP_HOOK_MESSAGE_ID_PREFIX: &str = "stop-followup-";

/// How long after a turn's run ended its end can still be recorded, or a
/// Stop hook continue it. Hooks may take 60 s by default, and Grok gives up
/// saving the record after 5 s.
const END_RECORD_PATIENCE: chrono::Duration = chrono::Duration::seconds(90);

/// An entry of the root's `turns`: a user message with the steps after it.
struct Entry {
    turn: Turn,
    /// Whether the message was sent into a running turn.
    steer: bool,
    /// Whether a Stop hook sent the message to keep Grok working.
    stop_hook: bool,
    /// When and how its run ended. Grok then asks the Stop hooks, and
    /// records the turn's end once none of them continues it.
    run_ended: Option<(DateTime<Utc>, End)>,
    /// The latest time any step of it carries.
    active_at: DateTime<Utc>,
}

struct Store<'a> {
    connection: &'a Connection,
}

impl Store<'_> {
    fn key(hash: &[u8]) -> String {
        let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("agentKv:blob:{hex}")
    }

    fn message(&self, hash: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.connection
            .prepare_cached("select value from cursorDiskKV where key = ?1")?
            .query_row([Self::key(hash)], |row| row.get(0))
            .context("Grok's session lacks a message its tree names")
    }

    /// The step under `hash` when it is a reply or thinking. A tool call,
    /// which can hold megabytes of output, is told apart by its first byte,
    /// the tag of the step's only field, and left unread.
    fn spoken_step(&self, hash: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self
            .connection
            .prepare_cached(
                "select value from cursorDiskKV where key = ?1 \
                 and substr(value, 1, 1) in (x'0a', x'1a')",
            )?
            .query_row([Self::key(hash)], |row| row.get(0))
            .optional()?)
    }

    fn root(&self) -> anyhow::Result<Option<Vec<u8>>> {
        let manifest: Option<String> = self
            .connection
            .query_row(
                "select value from ItemTable where key = 'agentHost:sessionManifest'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(manifest) = manifest else {
            return Ok(None);
        };
        let manifest: Value = serde_json::from_str(&manifest)?;
        let Some(root) = manifest
            .get("latestRootBlobIdHex")
            .and_then(Value::as_str)
            .filter(|root| !root.is_empty())
        else {
            return Ok(None);
        };
        Ok(self
            .connection
            .query_row(
                "select value from cursorDiskKV where key = ?1",
                [format!("agentKv:blob:{root}")],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The turn entry under `hash`, or None for a shell command the user
    /// ran, which Grok keeps among the turns.
    fn entry(&self, hash: &[u8]) -> anyhow::Result<Option<Entry>> {
        let entry = self.message(hash)?;
        let Some(turn) = Message::parse(&entry)?.bytes(1) else {
            return Ok(None);
        };
        let turn = Message::parse(turn)?;
        let user = self.message(turn.bytes(1).context("a Grok turn names no user message")?)?;
        let user = Message::parse(&user)?;
        let started_at = user
            .time(1003, 25)
            .context("a Grok user message has no time")?;
        // Long text is stored on its own, under the hash in field 18.
        let text = match user.bytes(18).filter(|hash| hash.len() == 32) {
            Some(hash) => String::from_utf8_lossy(&self.message(hash)?).into_owned(),
            None => user.text(1).unwrap_or_default(),
        };
        let id = user.text(2).context("a Grok user message has no ID")?;
        let stop_hook = id.starts_with(STOP_HOOK_MESSAGE_ID_PREFIX);
        let simulated = user.number(5) == Some(1);
        let mut active_at = started_at;
        let mut replies = Vec::new();
        for step in turn.all(2) {
            let Some(step) = self.spoken_step(step)? else {
                continue;
            };
            let step = Message::parse(&step)?;
            if let Some(reply) = step.bytes(1) {
                let reply = Message::parse(reply)?;
                // Without an end time Grok is still writing it.
                let Some(at) = reply.time(1001, 3) else {
                    continue;
                };
                active_at = active_at.max(at);
                let text = reply.text(1).unwrap_or_default().trim().to_string();
                if !text.is_empty() {
                    replies.push(Reply { at, text });
                }
            } else if let Some(thinking) = step.bytes(3) {
                if let Some(at) = Message::parse(thinking)?.time(1001, 4) {
                    active_at = active_at.max(at);
                }
            }
        }
        let run_ended = match turn.bytes(17).map(Message::parse).transpose()? {
            Some(run) => run.time(1001, 4).map(|at| {
                let end = match run.number(2) {
                    Some(2) => End::Completed,
                    Some(4) => End::Interrupted,
                    _ => End::Failed("Grok stopped the turn with an error.".to_string()),
                };
                (at, end)
            }),
            None => None,
        };
        let ended = match turn.bytes(1000) {
            Some(record) => Message::parse(record)?
                .bytes(5)
                .map(|settled| -> anyhow::Result<_> {
                    let settled = Message::parse(settled)?;
                    let end = match settled.number(2) {
                        Some(1) => End::Completed,
                        Some(3) => End::Failed(
                            settled
                                .text(3)
                                .filter(|detail| !detail.trim().is_empty())
                                .unwrap_or_else(|| {
                                    "Grok stopped the turn with an error.".to_string()
                                }),
                        ),
                        _ => End::Interrupted,
                    };
                    let at = settled
                        .number(9)
                        .and_then(|millis| i64::try_from(millis).ok())
                        .and_then(|millis| Utc.timestamp_millis_opt(millis).single())
                        .unwrap_or(active_at);
                    Ok((at, end))
                })
                .transpose()?,
            None => None,
        };
        Ok(Some(Entry {
            steer: user.number(24) == Some(1),
            stop_hook,
            // Grok records no end for a turn it started itself.
            run_ended: run_ended.clone().filter(|_| !simulated),
            active_at,
            turn: Turn {
                id,
                started_at,
                input: (!simulated && !stop_hook).then_some(text),
                steers: Vec::new(),
                replies,
                ended: ended.or(run_ended.filter(|_| simulated)),
            },
        }))
    }
}

/// The turns of a session from the latest one started at or before `since`,
/// oldest first, and always at least the latest two. `process_started` is
/// when the Grok process that has the session open started: a turn left
/// open from before then ended with the process that ran it. `now` tells
/// how long ago a run ended whose turn has no recorded end.
///
/// Both of Wakterm's readers of a session, the observer and the event
/// projector, take their turns from here.
pub(crate) fn read_turns(
    database: &Path,
    since: DateTime<Utc>,
    process_started: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<Turn>> {
    let connection =
        Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(std::time::Duration::from_secs(2))?;
    // One view of the store, so that Grok cannot remove a message of the
    // tree being read.
    let transaction = connection.unchecked_transaction()?;
    let store = Store {
        connection: &transaction,
    };
    let Some(root) = store.root()? else {
        return Ok(Vec::new());
    };
    let hashes: Vec<&[u8]> = Message::parse(&root)?.all(8).collect();
    let mut entries = Vec::new();
    let mut started = 0;
    for hash in hashes.into_iter().rev() {
        let Some(entry) = store.entry(hash)? else {
            continue;
        };
        let done = !entry.steer && !entry.stop_hook && {
            started += 1;
            started >= 2 && entry.turn.started_at <= since
        };
        entries.push(entry);
        if done {
            break;
        }
    }

    let mut turns: Vec<Turn> = Vec::new();
    let mut active_at = DateTime::<Utc>::MIN_UTC;
    // How the run of the last turn, which has no recorded end, ended.
    let mut run_ended: Option<(DateTime<Utc>, End)> = None;
    let recorded_by = |run_ended: &Option<(DateTime<Utc>, End)>, at: DateTime<Utc>| {
        run_ended
            .as_ref()
            .is_none_or(|(ended, _)| at - *ended < END_RECORD_PATIENCE)
    };
    for entry in entries.into_iter().rev() {
        let turn = entry.turn;
        active_at = active_at.max(entry.active_at);
        let joins = entry.steer || (entry.stop_hook && recorded_by(&run_ended, turn.started_at));
        match turns.last_mut() {
            Some(running) if joins && running.ended.is_none() => {
                let at = turn.started_at;
                running.steers.extend(turn.input.map(|input| (at, input)));
                running.replies.extend(turn.replies);
                running.ended = turn.ended;
            }
            previous => {
                // Grok runs one turn at a time, so the next one's start
                // ends a turn that has no record of its end.
                if let Some(previous) = previous.filter(|previous| previous.ended.is_none()) {
                    previous.ended = run_ended
                        .take()
                        .or(Some((turn.started_at, End::Interrupted)));
                }
                turns.push(turn);
            }
        }
        run_ended = entry.run_ended;
    }
    if let Some(latest) = turns.last_mut().filter(|latest| latest.ended.is_none()) {
        if !recorded_by(&run_ended, now) {
            latest.ended = run_ended;
        }
    }
    if let (Some(latest), Some(process_started)) = (turns.last_mut(), process_started) {
        if latest.ended.is_none() && active_at < process_started {
            latest.ended = Some((
                process_started,
                End::Failed("The Grok process running the turn exited.".to_string()),
            ));
        }
    }
    Ok(turns)
}

/// Observes a Grok session: the one Grok lists for the pane's process, else
/// the one a restore or the launch command names, else the one already
/// observed. None until Grok has created the session's database.
pub(crate) fn observe(
    cwd: &str,
    pid: Option<u32>,
    start_time: Option<u64>,
    preferred_session: Option<&str>,
    exact_session: Option<&str>,
) -> anyhow::Result<Option<HarnessObservation>> {
    let Some(home) = home_for(pid) else {
        return Ok(None);
    };
    let database = active_session(&home, pid, start_time, cwd)
        .or_else(|| exact_session.map(str::to_string))
        .map(|session| session_database(&home, &session))
        .or_else(|| preferred_session.map(PathBuf::from))
        .filter(|database| database.is_file());
    let Some(database) = database else {
        return Ok(None);
    };
    let process_started = crate::agent::process_started_at(pid, start_time);
    let now = Utc::now();
    let turns = read_turns(&database, now, process_started, now)?;
    let mut observation = HarnessObservation {
        session_path: Some(database.to_string_lossy().into_owned()),
        progress_summary: None,
        harness_mode: None,
        turn_phase: Some("idle".to_string()),
        updated_at: None,
        turn_state: AgentTurnState::WaitingOnUser,
        last_turn_completed_at: None,
        observed_turn: None,
    };
    let Some((turn, earlier)) = turns.split_last() else {
        return Ok(Some(observation));
    };
    let final_message = turn.final_message();
    let (outcome, phase) = match &turn.ended {
        Some((_, End::Completed)) => (AgentObservedTurnOutcome::Completed, "final_answer"),
        Some((_, End::Interrupted)) => (AgentObservedTurnOutcome::Aborted, "aborted"),
        Some((_, End::Failed(_))) => (AgentObservedTurnOutcome::Aborted, "failed"),
        None => {
            observation.turn_state = AgentTurnState::WaitingOnAgent;
            (AgentObservedTurnOutcome::Running, "working")
        }
    };
    let ended_at = turn.ended.as_ref().map(|(at, _)| *at);
    observation.progress_summary = final_message.as_deref().map(crate::agent::truncate_summary);
    observation.turn_phase = Some(phase.to_string());
    observation.updated_at = Some(ended_at.unwrap_or_else(|| turn.latest_activity()));
    observation.last_turn_completed_at =
        ended_at.or_else(|| earlier.last()?.ended.as_ref().map(|(at, _)| *at));
    observation.observed_turn = Some(AgentObservedTurn {
        provider_turn_id: turn.id.clone(),
        outcome,
        started_at: Some(turn.started_at),
        completed_at: ended_at,
        started_cursor: None,
        latest_cursor: None,
        primary_user_message_sha256: turn.input.as_deref().map(crate::agent::message_sha256),
        user_message_count: turn.input.iter().count() as u32 + turn.steers.len() as u32,
        final_message,
    });
    Ok(Some(observation))
}

/// Where the projection of a session's events stopped: the latest turn
/// reported, and what of it was. Stored with the agent's events, so its
/// fields keep their names.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Cursor {
    pub source_id: String,
    pub current_turn_id: Option<String>,
    pub turn_open: bool,
    /// When that turn started, in microseconds.
    pub turn_started_at: i64,
    /// The time of the latest input to it and of its latest reply reported.
    pub last_input_at: i64,
    pub last_reply_at: i64,
}

impl Cursor {
    /// A cursor past everything the session's turns hold before `before`.
    fn past(source_id: String, turns: &[Turn], before: DateTime<Utc>) -> Self {
        let mut cursor = Self {
            source_id,
            current_turn_id: None,
            turn_open: false,
            turn_started_at: i64::MIN,
            last_input_at: i64::MIN,
            last_reply_at: i64::MIN,
        };
        if let Some(turn) = turns.iter().rfind(|turn| turn.started_at < before) {
            cursor.enter(turn);
            cursor.turn_open = turn.ended.is_none();
            for (at, _) in &turn.steers {
                cursor.last_input_at = cursor.last_input_at.max(at.timestamp_micros());
            }
            for reply in &turn.replies {
                cursor.last_reply_at = cursor.last_reply_at.max(reply.at.timestamp_micros());
            }
        }
        cursor
    }

    fn enter(&mut self, turn: &Turn) {
        self.current_turn_id = Some(turn.id.clone());
        self.turn_open = true;
        self.turn_started_at = turn.started_at.timestamp_micros();
        self.last_input_at = self.turn_started_at;
        self.last_reply_at = i64::MIN;
    }
}

/// The events in a session since `cursor`, and where they end. A session
/// read for the first time starts from what it holds now, so its history is
/// not reported again. One the agent switched to, as with `/new`, is
/// reported from `entered_at`, when it did.
pub(crate) fn project(
    session_path: &str,
    cursor: Option<Cursor>,
    entered_at: Option<DateTime<Utc>>,
    process_started: Option<DateTime<Utc>>,
) -> anyhow::Result<(Cursor, Vec<PendingEvent>)> {
    let database = Path::new(session_path);
    let source_id =
        session_id_of(database).context("Grok session database is outside a session directory")?;
    let same = cursor
        .as_ref()
        .is_some_and(|cursor| cursor.source_id == source_id);
    let since = match (&cursor, entered_at) {
        (Some(cursor), _) if same => Utc
            .timestamp_micros(cursor.turn_started_at)
            .single()
            .unwrap_or(DateTime::<Utc>::MIN_UTC),
        (Some(_), Some(entered_at)) => entered_at,
        _ => Utc::now(),
    };
    let turns = read_turns(database, since, process_started, Utc::now())?;
    let mut events = Vec::new();
    let mut cursor = match cursor {
        Some(cursor) if same => cursor,
        Some(_) => {
            let before = entered_at.unwrap_or(DateTime::<Utc>::MAX_UTC);
            events.push(observer_failure(
                format!("grok:{source_id}:baseline-reset"),
                Utc::now(),
                None,
                "confirmed Grok provider session changed; the new session is reported from when \
                 the pane entered it",
            ));
            Cursor::past(source_id, &turns, before)
        }
        None => {
            return Ok((
                Cursor::past(source_id, &turns, DateTime::<Utc>::MAX_UTC),
                events,
            ))
        }
    };
    for turn in &turns {
        project_turn(turn, &mut cursor, &mut events);
    }
    Ok((cursor, events))
}

fn project_turn(turn: &Turn, cursor: &mut Cursor, events: &mut Vec<PendingEvent>) {
    let key = format!("grok:{}:{}", cursor.source_id, turn.id);
    let event = |suffix: &str, kind, at| {
        let mut event = PendingEvent::new(format!("{key}:{suffix}"), kind, at);
        event.turn_id = Some(turn.id.clone());
        event
    };
    if cursor.current_turn_id.as_ref() != Some(&turn.id) {
        if turn.started_at.timestamp_micros() <= cursor.turn_started_at {
            return;
        }
        cursor.enter(turn);
        let sha256 = turn.input.as_deref().map(crate::agent::message_sha256);
        let mut started = event("started", AgentEventKind::TurnStarted, turn.started_at);
        started.input_sha256 = sha256.clone();
        events.push(started);
        if let Some(sha256) = sha256 {
            events.push(input_accepted(
                format!("{key}:input"),
                turn.started_at,
                Some(turn.id.clone()),
                sha256,
                AgentInputRole::Start,
            ));
        }
        let mut state = event("state", AgentEventKind::TurnStateChanged, turn.started_at);
        state.turn_state = Some("waiting_on_agent".to_string());
        events.push(state);
    }
    if !cursor.turn_open {
        return;
    }
    for (at, text) in &turn.steers {
        let micros = at.timestamp_micros();
        if micros > cursor.last_input_at {
            cursor.last_input_at = micros;
            events.push(input_accepted(
                format!("{key}:input:{micros}"),
                *at,
                Some(turn.id.clone()),
                crate::agent::message_sha256(text),
                AgentInputRole::Steer,
            ));
        }
    }
    for reply in &turn.replies {
        let micros = reply.at.timestamp_micros();
        if micros > cursor.last_reply_at {
            cursor.last_reply_at = micros;
            let mut message = event(
                &format!("message:{micros}"),
                AgentEventKind::AssistantMessage,
                reply.at,
            );
            message.text = Some(reply.text.clone());
            events.push(message);
        }
    }
    if let Some((at, end)) = &turn.ended {
        cursor.turn_open = false;
        let mut ended = event("final", AgentEventKind::TurnFinal, *at);
        ended.outcome = Some(
            match end {
                End::Completed => "completed",
                End::Interrupted | End::Failed(_) => "aborted",
            }
            .to_string(),
        );
        ended.text = turn.final_message();
        if let End::Failed(detail) = end {
            ended.reason = Some("provider_error".to_string());
            ended.detail = Some(detail.clone());
        }
        events.push(ended);
        let mut state = event("final-state", AgentEventKind::TurnStateChanged, *at);
        state.turn_state = Some("waiting_on_user".to_string());
        events.push(state);
    }
}

/// What Grok waits on the user for, from the status it reports with OSC
/// 7501, or, when that is turned off, from the "Action required" it puts at
/// the start of its title.
pub(crate) fn waiting_for(
    status: Option<&wakterm_term::program_status::ProgramStatus>,
    title: &str,
) -> Option<&'static str> {
    match status {
        Some(status) if status.blocked() => Some(match status.kind.as_deref() {
            Some("question") => "an answer to its question",
            Some("auth") => "a sign-in",
            _ => "a permission decision",
        }),
        Some(_) => None,
        None => title
            .starts_with("\u{26a0} Action required")
            .then_some("a decision"),
    }
}

/// Grok's input box, read from the pane's visible lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputBox {
    /// The text in the box, empty when it shows only its placeholder.
    pub text: String,
    /// The transcript has the keyboard, not the box: the footer then names
    /// the key that moves it to the box, as "Space:prompt".
    pub transcript_focused: bool,
}

/// What Grok shows in an empty box. A suggested prompt in its place is not
/// told apart from typed text.
const PLACEHOLDER: &str = "Build anything";

/// Reads the lowest box whose first row starts with `❯`. A permission prompt
/// or question replaces the box, and Grok's shell and note modes start it
/// with another character. None too when vim's Normal or Visual mode would
/// take a message as commands.
pub fn input_box(lines: &[wakterm_term::Line]) -> Option<InputBox> {
    let rows: Vec<String> = lines.iter().map(|line| line.as_str().to_string()).collect();
    // The sidebar can stand left of the box, so the box's edges are found in
    // its bottom rule.
    let (bottom, left, right) = rows.iter().enumerate().rev().find_map(|(row, text)| {
        let left = text.chars().position(|c| c == '\u{2570}')?;
        let right = text.chars().position(|c| c == '\u{256f}')?;
        (left < right).then_some((row, left, right))
    })?;
    let inside = |row: &str| {
        let mut edges = row.chars().skip(left);
        (edges.next() == Some('\u{2502}')).then(|| {
            row.chars()
                .skip(left + 1)
                .take(right - left - 1)
                .collect::<String>()
        })
    };
    let top = rows[..bottom]
        .iter()
        .rposition(|row| row.chars().nth(left) == Some('\u{256d}'))?;
    let mode = &rows[bottom];
    if ["NORMAL", "VISUAL"].iter().any(|name| mode.contains(name)) {
        return None;
    }
    let mut text = rows[top + 1..bottom]
        .iter()
        .map(|row| inside(row))
        .collect::<Option<Vec<_>>>()?;
    let first = text.first_mut()?;
    *first = first.trim_start().strip_prefix('\u{276f}')?.to_string();
    let text = text
        .iter()
        .map(|row| row.trim())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    Some(InputBox {
        text: if text == PLACEHOLDER {
            String::new()
        } else {
            text
        },
        transcript_focused: rows[bottom..]
            .iter()
            .any(|row| row.contains("Space:prompt") || row.contains("i:prompt")),
    })
}

#[cfg(test)]
mod test;
