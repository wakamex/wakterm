//! The Devin CLI's sessions, which it keeps in one SQLite database.
//!
//! Each session's messages form a tree in `message_nodes`. The session's
//! conversation is the chain from `sessions.main_chain_id` back through
//! `parent_node_id`. Devin writes each node as the turn runs: the user's
//! input (`role` user, `is_user_input` true), assistant steps that call tools
//! (`finish_reason` "tool_calls"), tool results, and the assistant's reply
//! that ends the turn (`finish_reason` "stop", no tool calls). One message
//! can be written to several rows, all but one off the main chain, and
//! compaction later copies earlier messages, with their `message_id`, into a
//! new chain.
//!
//! A running session holds `session_locks/<session id>.lock` next to the
//! database, which names the process id of its `devin acp` worker, a child of
//! the `devin` process in the pane. With `--process-model daemon` it names a
//! daemon that runs the sessions of every pane instead, so that only the
//! `--resume` option of the pane's `devin` names its session.
//!
//! A turn that fails, as at a rate limit, leaves nothing in the database.
//! The worker logs it, in `logs/devin_<start>_<worker pid>.log` next to the
//! database: the error, then the refused `session/prompt` request it ends.

pub mod prompt;

use crate::agent_event::{input_accepted, AgentEventKind, AgentInputRole, PendingEvent};
use anyhow::Context;
use chrono::{DateTime, Datelike, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use url::Url;

pub(crate) fn db_path() -> Option<PathBuf> {
    db_path_for(None)
}

/// The session database the Devin process `pid` uses. Devin works it out
/// at startup and passes it to its `devin acp` worker as
/// CHISEL_SESSION_DB, ignoring a value set for itself, so the worker's
/// environment names it exactly. Before the worker starts, it follows from
/// Devin's environment: DEVIN_SESSIONS_DIR names a directory holding
/// cli/sessions.db, and otherwise it is devin/cli/sessions.db under
/// XDG_DATA_HOME, `~/.local/share` by default.
pub(crate) fn db_path_for(pid: Option<u32>) -> Option<PathBuf> {
    use crate::agent::harness_dir;
    std::env::var_os("WAKTERM_AGENT_DEVIN_DB")
        .map(PathBuf::from)
        .or_else(|| {
            worker_of(pid?).and_then(|worker| harness_dir(Some(worker), "CHISEL_SESSION_DB", None))
        })
        .or_else(|| {
            harness_dir(pid, "DEVIN_SESSIONS_DIR", None)
                .map(|sessions| sessions.join("cli").join("sessions.db"))
        })
        .or_else(|| {
            let home = std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(PathBuf::from);
            harness_dir(
                pid,
                "XDG_DATA_HOME",
                home.map(|home| home.join(".local").join("share")),
            )
            .map(|data| data.join("devin").join("cli").join("sessions.db"))
        })
}

/// The `devin acp` worker that the Devin process `pid` started.
#[cfg(target_os = "linux")]
fn worker_of(pid: u32) -> Option<u32> {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
        .flat_map(|children| {
            children
                .split_whitespace()
                .filter_map(|child| child.parse().ok())
                .collect::<Vec<u32>>()
        })
        .find(|child| arguments(*child).iter().any(|arg| arg == "acp"))
}

#[cfg(not(target_os = "linux"))]
fn worker_of(_pid: u32) -> Option<u32> {
    None
}

/// The arguments the process `pid` was started with, after its name. Empty
/// where they cannot be read.
fn arguments(pid: u32) -> Vec<String> {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|cmdline| {
            cmdline
                .split(|byte| *byte == 0)
                .skip(1)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the Devin process `pid` has its session run by the shared daemon.
/// Its `devin acp` child, which then only connects to the daemon, names the
/// model in use, also when a setting chose it.
fn runs_in_daemon(pid: u32) -> bool {
    worker_of(pid).is_some_and(|worker| {
        arguments(worker)
            .iter()
            .any(|arg| arg == "--process-model=daemon")
    })
}

/// The session the Devin process `pid` was started to resume.
fn resumed_session(pid: u32) -> Option<String> {
    let arguments = arguments(pid);
    arguments.iter().enumerate().find_map(|(index, arg)| {
        let session = match arg.as_str() {
            "-r" | "--resume" => arguments.get(index + 1)?.as_str(),
            _ => arg.strip_prefix("--resume=")?,
        };
        (!session.starts_with('-')).then(|| session.to_string())
    })
}

pub(crate) fn open(db_path: &Path) -> anyhow::Result<Connection> {
    let connection =
        Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(std::time::Duration::from_secs(2))?;
    Ok(connection)
}

/// Names a session as `devin://session?db=PATH&id=ID`.
pub(crate) fn session_url(db_path: &Path, session_id: &str) -> String {
    let mut url = Url::parse("devin://session").expect("static devin url is valid");
    url.query_pairs_mut()
        .append_pair("db", &db_path.to_string_lossy())
        .append_pair("id", session_id);
    url.to_string()
}

pub(crate) fn parse_session_url(value: &str) -> Option<(PathBuf, String)> {
    let url = Url::parse(value).ok()?;
    if url.scheme() != "devin" {
        return None;
    }
    let mut db_path = None;
    let mut session_id = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "db" => db_path = Some(PathBuf::from(value.into_owned())),
            "id" => session_id = Some(value.into_owned()),
            _ => {}
        }
    }
    Some((db_path?, session_id?))
}

/// The session whose lock names `pid` or a process descending from it, such
/// as the `devin acp` worker of the `devin` process in a pane. Locks of
/// sessions that have exited stay behind with stale process ids, so only a
/// live descendant counts. Devin's shared daemon descends from the process
/// that started it but also holds the sessions of others, so its locks tell
/// nothing.
pub(crate) fn session_of_process(db_path: &Path, pid: u32) -> Option<String> {
    let locks = db_path.parent()?.join("session_locks");
    std::fs::read_dir(locks).ok()?.flatten().find_map(|entry| {
        let path = entry.path();
        let session_id = path
            .file_name()?
            .to_str()?
            .strip_suffix(".lock")?
            .to_string();
        let holder: u32 = std::fs::read_to_string(&path).ok()?.trim().parse().ok()?;
        (descends_from(holder, pid) && !arguments(holder).iter().any(|arg| arg == "daemon"))
            .then_some(session_id)
    })
}

#[cfg(target_os = "linux")]
fn descends_from(mut pid: u32, ancestor: u32) -> bool {
    for _ in 0..8 {
        if pid == ancestor {
            return true;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        // The parent follows the parenthesized command name, which may
        // itself contain spaces or parentheses.
        let Some(parent) = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|parent| parent.parse().ok())
        else {
            return false;
        };
        if parent == 0 {
            return false;
        }
        pid = parent;
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn descends_from(pid: u32, ancestor: u32) -> bool {
    pid == ancestor
}

/// What ended the running turn without a reply and without a record in the
/// database: a prompt Devin gave up on, or the exit of its process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromptFailure {
    pub at: DateTime<Utc>,
    /// The error Devin showed.
    pub detail: String,
}

/// What has been read of a worker's log, which grows to megabytes, so that
/// each observation reads only what was added.
#[derive(Default)]
struct LogReader {
    offset: u64,
    error: Option<String>,
    failures: Vec<PromptFailure>,
}

impl LogReader {
    fn read(&mut self, path: &Path) -> std::io::Result<()> {
        let mut file = std::fs::File::open(path)?;
        if file.metadata()?.len() < self.offset {
            *self = Self::default();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)?;
            if line.last() != Some(&b'\n') {
                return Ok(());
            }
            self.offset += read as u64;
            self.line(&String::from_utf8_lossy(&line));
        }
    }

    fn line(&mut self, line: &str) {
        let Some((at, record)) = line.trim_end().split_once(' ') else {
            return;
        };
        let record = record.trim_start();
        if let Some(error) = record.strip_prefix("WARN chisel_core::translator: ACP: agent error (")
        {
            self.error = error
                .split_once("): ")
                .map(|(_, message)| message.to_string());
        } else if record
            .strip_prefix(
                "WARN agent_client_protocol::jsonrpc::outgoing_actor: Sending error response ",
            )
            .is_some_and(|response| response.contains(" method=session/prompt "))
        {
            if let Ok(at) = DateTime::parse_from_rfc3339(at) {
                self.failures.push(PromptFailure {
                    at: at.with_timezone(&Utc),
                    detail: self
                        .error
                        .take()
                        .unwrap_or_else(|| "Devin stopped the turn with an error.".to_string()),
                });
            }
        }
    }
}

/// What ended turns of the Devin process `pid`, which started at
/// `start_time`, oldest first. A turn from before the process started ended
/// with the process that ran it, so input to this one starts a turn.
pub(crate) fn turn_failures(
    db_path: &Path,
    pid: Option<u32>,
    start_time: Option<u64>,
) -> Vec<PromptFailure> {
    #[cfg(target_os = "linux")]
    let started = crate::agent::linux_process_started_at(pid, start_time);
    #[cfg(not(target_os = "linux"))]
    let started = {
        let _ = start_time;
        None::<std::time::SystemTime>
    };
    started
        .map(|started| PromptFailure {
            at: started.into(),
            detail: "The Devin process running the turn exited.".to_string(),
        })
        .into_iter()
        .chain(prompt_failures(db_path, pid))
        .collect()
}

/// When the usage limit that ended a turn at `at` resets, from the error
/// Devin showed, such as "Your limit will reset in 6 minutes (at 21:55 UTC)."
/// or, further off, "(at Nov 6 00:01 UTC)". Devin rounds the clock time up to
/// a minute, so the limit has reset by then.
pub fn limit_reset(detail: &str, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let (_, reset) = detail.rsplit_once("limit will reset in ")?;
    let clock = reset
        .split_once("(at ")
        .and_then(|(_, clock)| clock.split_once(" UTC)"))
        .map(|(clock, _)| clock);
    let Some(clock) = clock else {
        let mut words = reset.split_whitespace();
        let amount: i64 = words.next()?.parse().ok()?;
        let unit = match words.next()?.trim_end_matches(&['.', 's'][..]) {
            "second" => 1,
            "minute" => 60,
            "hour" => 3600,
            _ => return None,
        };
        // The time left is rounded down to its unit.
        let seconds = amount.checked_add(1)?.checked_mul(unit)?;
        return at.checked_add_signed(chrono::Duration::try_seconds(seconds)?);
    };
    // A clock time without a date or a year means the next one.
    let earliest = at - chrono::Duration::minutes(1);
    let parse = |text: String, format: &str| {
        chrono::NaiveDateTime::parse_from_str(&text, format)
            .ok()
            .map(|time| Utc.from_utc_datetime(&time))
            .filter(|time| *time >= earliest)
    };
    let days = (0..2).map(|days| at.date_naive() + chrono::Duration::days(days));
    let years = (0..2).map(|years| at.year() + years);
    days.filter_map(|day| parse(format!("{day} {clock}"), "%Y-%m-%d %H:%M"))
        .next()
        .or_else(|| {
            years
                .filter_map(|year| parse(format!("{year} {clock}"), "%Y %b %d %H:%M"))
                .next()
        })
}

/// The prompts the worker of the Devin process `pid` gave up on, oldest
/// first. None can be read without a live worker or its log.
fn prompt_failures(db_path: &Path, pid: Option<u32>) -> Vec<PromptFailure> {
    static READERS: Mutex<BTreeMap<PathBuf, LogReader>> = Mutex::new(BTreeMap::new());
    let Some(log) = pid
        .and_then(worker_of)
        .and_then(|worker| log_of_worker(db_path, worker))
    else {
        return Vec::new();
    };
    let mut readers = READERS.lock().unwrap();
    let reader = readers.entry(log.clone()).or_default();
    if let Err(err) = reader.read(&log) {
        log::debug!("reading Devin's log {}: {err}", log.display());
    }
    reader.failures.clone()
}

/// The newest log named for `worker`. Names start with the start time.
fn log_of_worker(db_path: &Path, worker: u32) -> Option<PathBuf> {
    let suffix = format!("_{worker}.log");
    std::fs::read_dir(db_path.parent()?.join("logs"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&suffix))
        })
        .max()
}

/// The newest session started in `cwd` that was active at or after
/// `active_after`.
pub(crate) fn newest_session_in(
    connection: &Connection,
    cwd: &str,
    active_after: Option<DateTime<Utc>>,
) -> anyhow::Result<Option<String>> {
    Ok(connection
        .query_row(
            "select id from sessions where working_directory = ?1 and hidden = 0 \
             and last_activity_at >= ?2 order by last_activity_at desc limit 1",
            rusqlite::params![
                cwd,
                active_after.map(|at| at.timestamp()).unwrap_or(i64::MIN)
            ],
            |row| row.get(0),
        )
        .optional()?)
}

/// A user or assistant message of a session's conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Message {
    pub row_id: i64,
    pub node_id: i64,
    pub message_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub role: String,
    pub content: String,
    /// A message the user sent, rather than one Devin injected.
    pub user_input: bool,
    /// Devin's note that a stop hook refused the end of the turn, after
    /// which it works on without the user.
    pub stop_refused: bool,
    /// An assistant message that ends its turn: it stopped and calls no
    /// tools.
    pub ends_turn: bool,
    /// The result Devin records for a tool call the user interrupted or
    /// rejected at its permission prompt, either of which ends the turn
    /// without a reply.
    pub interrupted: bool,
}

/// The session's conversation, oldest first, without system messages and
/// tool results other than an interrupted tool call's. Empty for a session that has no messages yet.
pub(crate) fn conversation(
    connection: &Connection,
    session_id: &str,
) -> anyhow::Result<Vec<Message>> {
    let Some(mut node) = connection
        .query_row(
            "select main_chain_id from sessions where id = ?1",
            [session_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten()
    else {
        return Ok(Vec::new());
    };
    let mut statement = connection.prepare_cached(
        "select row_id, parent_node_id, created_at, chat_message from message_nodes \
         where session_id = ?1 and node_id = ?2",
    )?;
    let mut messages = Vec::new();
    // A chain longer than the table would be a cycle.
    for _ in 0..1_000_000 {
        let Some((row_id, parent, created_at, chat_message)) = statement
            .query_row(rusqlite::params![session_id, node], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .optional()?
        else {
            break;
        };
        if let Some(message) = parse_message(row_id, node, created_at, &chat_message) {
            messages.push(message);
        }
        match parent {
            Some(parent) => node = parent,
            None => break,
        }
    }
    messages.reverse();
    Ok(messages)
}

fn parse_message(
    row_id: i64,
    node_id: i64,
    created_at: i64,
    chat_message: &str,
) -> Option<Message> {
    let message: Value = serde_json::from_str(chat_message).ok()?;
    let role = message.get("role")?.as_str()?;
    let content = message.get("content").and_then(Value::as_str).unwrap_or("");
    let interrupted = role == "tool"
        && (content.starts_with("Canceled due to user interrupt")
            || content.starts_with("Tool execution was rejected by the user"));
    if !matches!(role, "user" | "assistant") && !interrupted {
        return None;
    }
    let metadata = message.get("metadata");
    let created_at = metadata
        .and_then(|metadata| metadata.get("created_at"))
        .and_then(Value::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
        .or_else(|| Utc.timestamp_opt(created_at, 0).single())
        .unwrap_or_else(Utc::now);
    let calls_tools = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    let finish_reason = metadata
        .and_then(|metadata| metadata.get("finish_reason"))
        .and_then(Value::as_str);
    Some(Message {
        row_id,
        node_id,
        message_id: message
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        created_at,
        role: role.to_string(),
        content: content.to_string(),
        user_input: role == "user"
            && metadata
                .and_then(|metadata| metadata.get("is_user_input"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        stop_refused: role == "user"
            && metadata
                .and_then(|metadata| metadata.pointer("/telemetry/operation"))
                .and_then(Value::as_str)
                == Some("stop_prevention"),
        ends_turn: role == "assistant" && finish_reason == Some("stop") && !calls_tools,
        interrupted,
    })
}

/// The first row of each message ID in a session, read up to a row.
#[derive(Default)]
struct FirstRows {
    through: i64,
    rows: HashMap<String, i64>,
}

/// Whether the message was already in the session at row `seen_through`,
/// which makes this row a copy that compaction made of it. Rows Devin wrote
/// for the message since then are the same write.
///
/// The message ID is inside each row's JSON, which a long session has
/// hundreds of megabytes of, and compaction or a resume copies hundreds of
/// messages at once. So each row is read for its ID only once.
pub(crate) fn seen_before(
    connection: &Connection,
    db_path: &Path,
    session_id: &str,
    message: &Message,
    seen_through: i64,
) -> anyhow::Result<bool> {
    static SESSIONS: Mutex<BTreeMap<(PathBuf, String), FirstRows>> = Mutex::new(BTreeMap::new());
    let Some(message_id) = message.message_id.as_deref() else {
        return Ok(false);
    };
    let mut sessions = SESSIONS.lock().unwrap();
    let first_rows = sessions
        .entry((db_path.to_path_buf(), session_id.to_string()))
        .or_default();
    first_rows.read(connection, session_id, seen_through)?;
    Ok(first_rows
        .rows
        .get(message_id)
        .is_some_and(|first| *first <= seen_through))
}

impl FirstRows {
    /// Reads the rows up to `through` that have not been read yet.
    fn read(
        &mut self,
        connection: &Connection,
        session_id: &str,
        through: i64,
    ) -> anyhow::Result<()> {
        if through <= self.through {
            return Ok(());
        }
        let mut statement = connection.prepare_cached(
            "select row_id, json_extract(chat_message, '$.message_id') from message_nodes \
             where session_id = ?1 and row_id > ?2 and row_id <= ?3 order by row_id",
        )?;
        let mut rows = statement.query(rusqlite::params![session_id, self.through, through])?;
        while let Some(row) = rows.next()? {
            if let Ok(message_id) = row.get_ref(1)?.as_str() {
                let first = row.get(0)?;
                self.rows.entry(message_id.to_string()).or_insert(first);
            }
        }
        self.through = through;
        Ok(())
    }
}

/// Devin's input box as its pane shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputBox {
    /// The text typed into the box, empty when it shows its placeholder.
    pub text: String,
    /// Whether the placeholder says a turn is running.
    pub working: bool,
}

const IDLE_PLACEHOLDER: &str = "Ask Devin to build features, fix bugs, or work on your code";
const WORKING_PLACEHOLDER: &str = "Guide Devin while it works";

/// Reads Devin's input box from the pane's visible lines: the lowest line
/// that starts with `❭` between two rules. Devin shows a placeholder in an
/// empty box, one while it waits for the user and another while a turn runs.
/// A permission prompt or other menu replaces the box, and its `❭` line has
/// no rules around it.
pub fn input_box(lines: &[wakterm_term::Line]) -> Option<InputBox> {
    let lines: Vec<String> = lines
        .iter()
        .map(|line| line.as_str().trim_end().to_string())
        .collect();
    let is_rule = |line: &str| line.trim_start().starts_with('\u{2500}');
    let prompt = (1..lines.len().saturating_sub(1)).rev().find(|&i| {
        is_rule(&lines[i - 1]) && lines[i].starts_with('\u{276d}') && is_rule(&lines[i + 1])
    })?;
    let text = lines[prompt]['\u{276d}'.len_utf8()..].trim();
    Some(match text {
        IDLE_PLACEHOLDER => InputBox {
            text: String::new(),
            working: false,
        },
        WORKING_PLACEHOLDER => InputBox {
            text: String::new(),
            working: true,
        },
        text => InputBox {
            text: text.to_string(),
            working: false,
        },
    })
}

/// A Devin database for tests, with the tables and message shapes Devin
/// writes.
/// Where the Devin projection stopped: the session's highest message row it
/// has read, and the turn its latest user input started. Stored with the
/// agent's events, so its fields keep their names.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Cursor {
    pub source_id: String,
    pub last_row_id: i64,
    pub current_turn_id: Option<String>,
    pub turn_open: bool,
    /// When the turn last took input, which a failure that ends it follows.
    #[serde(default)]
    pub turn_input_at: Option<DateTime<Utc>>,
}

/// Observes a Devin session: the one whose lock the pane's Devin process
/// holds, else the session a restore expects, else the session named by
/// `preferred_session`, else the newest session started in `cwd` since
/// `updated_after`. A session Devin has locked but written nothing to yet is
/// observed as waiting for the user, so that events can be read from its
/// first message. A session in Devin's shared daemon is only observed when a
/// restore expects it or the pane's process was started to resume it.
pub(crate) fn observe(
    cwd: &str,
    preferred_session: Option<&str>,
    updated_after: Option<DateTime<Utc>>,
    adopted_pid: Option<u32>,
    adopted_start_time: Option<u64>,
    expected_session: Option<&str>,
) -> anyhow::Result<Option<crate::agent::HarnessObservation>> {
    let Some(db_path) = db_path_for(adopted_pid) else {
        return Ok(None);
    };
    if !db_path.is_file() {
        return Ok(None);
    }
    let connection = open(&db_path)?;
    let session_id = match adopted_pid
        .and_then(|pid| session_of_process(&db_path, pid))
        .or_else(|| expected_session.map(str::to_string))
    {
        Some(session_id) => session_id,
        None if adopted_pid.is_some_and(runs_in_daemon) => {
            adopted_pid.and_then(resumed_session).context(
                "Devin runs this pane's session in its shared daemon, which does not say which \
                 session the pane shows; start it with --process-model in-process or --resume",
            )?
        }
        None => match preferred_session
            .and_then(parse_session_url)
            .filter(|(path, _)| *path == db_path)
        {
            Some((_, session_id)) => session_id,
            None => match newest_session_in(&connection, cwd, updated_after)? {
                Some(session_id) => session_id,
                None => return Ok(None),
            },
        },
    };
    let messages = conversation(&connection, &session_id)?;
    let session_path = Some(session_url(&db_path, &session_id));
    let failures = turn_failures(&db_path, adopted_pid, adopted_start_time);
    let Some(turn) = latest_turn(&messages, &failures) else {
        return Ok(Some(crate::agent::HarnessObservation {
            session_path,
            progress_summary: None,
            harness_mode: None,
            turn_phase: None,
            updated_at: messages.last().map(|message| message.created_at),
            turn_state: crate::agent::AgentTurnState::WaitingOnUser,
            last_turn_completed_at: None,
            observed_turn: None,
        }));
    };
    let user = &messages[turn.start];
    let reply = match turn.end {
        Some(TurnEnd::Message(end)) => Some(&messages[end]),
        _ => None,
    };
    let latest = messages.last().unwrap_or(user);
    let final_message = reply
        .filter(|reply| reply.ends_turn)
        .map(|reply| reply.content.trim().to_string())
        .filter(|text| !text.is_empty());
    let (outcome, turn_state, completed_at, turn_phase) = match reply {
        None if matches!(turn.end, Some(TurnEnd::Failed(_))) => (
            crate::agent::AgentObservedTurnOutcome::Aborted,
            crate::agent::AgentTurnState::WaitingOnUser,
            turn.end.and_then(|end| match end {
                TurnEnd::Failed(at) => Some(at),
                TurnEnd::Message(_) => None,
            }),
            "aborted",
        ),
        Some(reply) if reply.interrupted => (
            crate::agent::AgentObservedTurnOutcome::Aborted,
            crate::agent::AgentTurnState::WaitingOnUser,
            Some(reply.created_at),
            "aborted",
        ),
        Some(reply) => (
            crate::agent::AgentObservedTurnOutcome::Completed,
            crate::agent::AgentTurnState::WaitingOnUser,
            Some(reply.created_at),
            "final_answer",
        ),
        None => (
            crate::agent::AgentObservedTurnOutcome::Running,
            crate::agent::AgentTurnState::WaitingOnAgent,
            None,
            "working",
        ),
    };
    Ok(Some(crate::agent::HarnessObservation {
        session_path,
        progress_summary: final_message.as_deref().map(crate::agent::truncate_summary),
        harness_mode: None,
        turn_phase: Some(turn_phase.to_string()),
        updated_at: Some(latest.created_at),
        turn_state,
        last_turn_completed_at: completed_at.or(turn.previous_end_at),
        observed_turn: Some(crate::agent::AgentObservedTurn {
            provider_turn_id: turn_id(&session_id, user),
            outcome,
            started_at: Some(user.created_at),
            completed_at,
            started_cursor: Some(user.row_id.max(0) as u64),
            latest_cursor: Some(latest.row_id.max(0) as u64),
            primary_user_message_sha256: user
                .user_input
                .then(|| crate::agent::message_sha256(&user.content)),
            user_message_count: turn.user_messages,
            final_message,
        }),
    }))
}

/// Projects a Devin session's conversation. Each user input starts a turn,
/// or, while one runs, steers it; the reply that stops without tool calls
/// ends it, as one of `failures` does without a reply. A refused stop starts
/// a turn without user input. Messages compaction copied from earlier rows
/// are skipped.
/// The events in a Devin session since `cursor`, and where they end. A
/// session read for the first time, or another session than the cursor's,
/// starts from what it holds now, so its history is not reported again.
pub(crate) fn project(
    session_path: &str,
    cursor: Option<Cursor>,
    failures: &[PromptFailure],
) -> anyhow::Result<(Cursor, Vec<PendingEvent>)> {
    let (db_path, source_id) = parse_session_url(session_path)
        .with_context(|| format!("{session_path} does not name a Devin session"))?;
    let connection = open(&db_path)?;
    let messages = conversation(&connection, &source_id)?;
    let mut cursor = match cursor {
        Some(cursor) if cursor.source_id == source_id => cursor,
        // A session observed for the first time starts from what it holds
        // now, so its history is not reported again. A session with no
        // messages yet is read from its first one.
        _ => {
            let turn = latest_turn(&messages, failures);
            return Ok((
                Cursor {
                    source_id: source_id.clone(),
                    last_row_id: messages
                        .iter()
                        .map(|message| message.row_id)
                        .max()
                        .unwrap_or(0),
                    current_turn_id: turn.map(|turn| turn_id(&source_id, &messages[turn.start])),
                    turn_open: turn.is_some_and(|turn| turn.end.is_none()),
                    turn_input_at: turn.map(|turn| turn.input_at),
                },
                Vec::new(),
            ));
        }
    };
    let seen_through = cursor.last_row_id;
    let mut events = Vec::new();
    // A cursor stored before it kept the time takes it from the session.
    if cursor.turn_input_at.is_none() {
        cursor.turn_input_at = messages
            .iter()
            .filter(|message| message.row_id <= seen_through && message.user_input)
            .map(|message| message.created_at)
            .last();
    }
    for entry in timeline(&messages, failures) {
        let message = match entry {
            Entry::Message(_, message) => message,
            Entry::Failure(failure) => {
                let mut tracker = TurnTracker {
                    open: cursor.turn_open,
                    input_at: cursor.turn_input_at,
                };
                let ended = tracker.fail(failure.at);
                cursor.turn_open = tracker.open;
                if let Some(turn_id) = cursor.current_turn_id.clone().filter(|_| ended) {
                    let key = format!("devin:{turn_id}:failed:{}", failure.at.timestamp_micros());
                    let mut final_event = PendingEvent::new(
                        format!("{key}:final"),
                        AgentEventKind::TurnFinal,
                        failure.at,
                    );
                    final_event.turn_id = Some(turn_id.clone());
                    final_event.outcome = Some("aborted".to_string());
                    final_event.reason = Some("provider_error".to_string());
                    final_event.detail = Some(failure.detail.clone());
                    let mut state = PendingEvent::new(
                        format!("{key}:state"),
                        AgentEventKind::TurnStateChanged,
                        failure.at,
                    );
                    state.turn_id = Some(turn_id);
                    state.turn_state = Some("waiting_on_user".to_string());
                    events.extend([final_event, state]);
                }
                continue;
            }
        };
        if message.row_id <= seen_through {
            continue;
        }
        cursor.last_row_id = cursor.last_row_id.max(message.row_id);
        if seen_before(&connection, &db_path, &source_id, message, seen_through)? {
            continue;
        }
        let record_key = format!("devin:{source_id}:{}", message.node_id);
        let timestamp = message.created_at;
        let text = message.content.trim();
        let mut tracker = TurnTracker {
            open: cursor.turn_open,
            input_at: cursor.turn_input_at,
        };
        let step = tracker.step(message);
        cursor.turn_open = tracker.open;
        cursor.turn_input_at = tracker.input_at;
        match (step, cursor.current_turn_id.clone()) {
            (TurnStep::Steered, Some(turn_id)) => {
                let sha256 = crate::agent::message_sha256(&message.content);
                events.push(input_accepted(
                    format!("{record_key}:input"),
                    timestamp,
                    Some(turn_id),
                    sha256,
                    AgentInputRole::Steer,
                ));
            }
            (TurnStep::Started | TurnStep::Steered, _) => {
                // A refused stop is not input the user sent.
                let sha256 = message
                    .user_input
                    .then(|| crate::agent::message_sha256(&message.content));
                let turn_id = turn_id(&source_id, message);
                cursor.current_turn_id = Some(turn_id.clone());
                let mut started = PendingEvent::new(
                    format!("{record_key}:started"),
                    AgentEventKind::TurnStarted,
                    timestamp,
                );
                started.turn_id = Some(turn_id.clone());
                started.input_sha256 = sha256.clone();
                let accepted = sha256.map(|sha256| {
                    input_accepted(
                        format!("{record_key}:input"),
                        timestamp,
                        Some(turn_id.clone()),
                        sha256,
                        AgentInputRole::Start,
                    )
                });
                let mut state = PendingEvent::new(
                    format!("{record_key}:state"),
                    AgentEventKind::TurnStateChanged,
                    timestamp,
                );
                state.turn_id = Some(turn_id);
                state.turn_state = Some("waiting_on_agent".to_string());
                events.push(started);
                events.extend(accepted);
                events.push(state);
            }
            (_, None) => {}
            (step, Some(turn_id)) => {
                let ended = step == TurnStep::Ended;
                // Only Devin's own messages are its replies: an interruption
                // ends the turn without one, and a user message that is not
                // the user's input is a note Devin injected.
                if message.role == "assistant" && !text.is_empty() {
                    let mut assistant = PendingEvent::new(
                        format!("{record_key}:message"),
                        AgentEventKind::AssistantMessage,
                        timestamp,
                    );
                    assistant.turn_id = Some(turn_id.clone());
                    assistant.text = Some(text.to_string());
                    events.push(assistant);
                }
                if ended {
                    let completed = !message.interrupted;
                    let mut final_event = PendingEvent::new(
                        format!("{record_key}:final"),
                        AgentEventKind::TurnFinal,
                        timestamp,
                    );
                    final_event.turn_id = Some(turn_id.clone());
                    final_event.outcome =
                        Some(if completed { "completed" } else { "aborted" }.to_string());
                    final_event.text = (completed && !text.is_empty()).then(|| text.to_string());
                    let mut state = PendingEvent::new(
                        format!("{record_key}:final-state"),
                        AgentEventKind::TurnStateChanged,
                        timestamp,
                    );
                    state.turn_id = Some(turn_id);
                    state.turn_state = Some("waiting_on_user".to_string());
                    events.extend([final_event, state]);
                }
            }
        }
    }
    Ok((cursor, events))
}

/// The ID of the turn a user message starts. Devin can rebuild a session's
/// chain with copies of earlier messages at new nodes, keeping their
/// message IDs, so the message ID names the turn the same way before and
/// after; a message without one is named by its node.
pub(crate) fn turn_id(session_id: &str, message: &Message) -> String {
    match &message.message_id {
        Some(message_id) => format!("{session_id}:{message_id}"),
        None => format!("{session_id}:{}", message.node_id),
    }
}

/// What a message does to the turn it arrives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnStep {
    /// A user message with no turn running starts one, as does a refused
    /// stop.
    Started,
    /// A user message while a turn runs steers it.
    Steered,
    /// A reply that ends the turn, or an interruption, ends the running turn.
    Ended,
    /// Anything else belongs to whatever turn runs.
    Content,
}

/// Whether a Devin turn runs, by the one rule both of Wakterm's readers of
/// a session follow, the observer from the start of the conversation and
/// the event projector from where its cursor left off.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TurnTracker {
    pub open: bool,
    /// When the turn last took input.
    pub input_at: Option<DateTime<Utc>>,
}

impl TurnTracker {
    pub(crate) fn step(&mut self, message: &Message) -> TurnStep {
        if message.user_input || (message.stop_refused && !self.open) {
            self.input_at = Some(message.created_at);
            if self.open {
                TurnStep::Steered
            } else {
                self.open = true;
                TurnStep::Started
            }
        } else if self.open && (message.ends_turn || message.interrupted) {
            self.open = false;
            TurnStep::Ended
        } else {
            TurnStep::Content
        }
    }

    /// Whether a prompt Devin gave up on at `at` ends the running turn: one
    /// from before the turn's latest input ended an earlier turn.
    pub(crate) fn fail(&mut self, at: DateTime<Utc>) -> bool {
        let ends = self.open && self.input_at.is_some_and(|input_at| at > input_at);
        self.open &= !ends;
        ends
    }
}

/// A message, with its index, or a failure, in the order they happened.
enum Entry<'a> {
    Message(usize, &'a Message),
    Failure(&'a PromptFailure),
}

/// The conversation with each failure placed before the first message
/// written after it.
fn timeline<'a>(messages: &'a [Message], failures: &'a [PromptFailure]) -> Vec<Entry<'a>> {
    let mut failures = failures.iter().peekable();
    let mut entries = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        while let Some(failure) = failures.next_if(|failure| failure.at < message.created_at) {
            entries.push(Entry::Failure(failure));
        }
        entries.push(Entry::Message(index, message));
    }
    entries.extend(failures.map(Entry::Failure));
    entries
}

/// The latest turn in a conversation: the index of the message that started
/// it, how many user messages it took, steers included, when it last took
/// input, what ended it, if anything has, and when the turn before it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LatestTurn {
    pub start: usize,
    pub user_messages: u32,
    pub input_at: DateTime<Utc>,
    pub end: Option<TurnEnd>,
    pub previous_end_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnEnd {
    /// The message at this index.
    Message(usize),
    /// A prompt Devin gave up on at this time.
    Failed(DateTime<Utc>),
}

pub(crate) fn latest_turn(messages: &[Message], failures: &[PromptFailure]) -> Option<LatestTurn> {
    let mut tracker = TurnTracker::default();
    let mut latest: Option<LatestTurn> = None;
    for entry in timeline(messages, failures) {
        let (index, message) = match entry {
            Entry::Message(index, message) => (index, message),
            Entry::Failure(failure) => {
                if let (true, Some(turn)) = (tracker.fail(failure.at), latest.as_mut()) {
                    turn.end = Some(TurnEnd::Failed(failure.at));
                }
                continue;
            }
        };
        match (tracker.step(message), latest.as_mut()) {
            (TurnStep::Started, _) => {
                latest = Some(LatestTurn {
                    start: index,
                    user_messages: u32::from(message.user_input),
                    input_at: message.created_at,
                    end: None,
                    previous_end_at: latest.and_then(|turn| match turn.end? {
                        TurnEnd::Message(end) => Some(messages[end].created_at),
                        TurnEnd::Failed(at) => Some(at),
                    }),
                })
            }
            (TurnStep::Steered, Some(turn)) => {
                turn.user_messages += 1;
                turn.input_at = message.created_at;
            }
            (TurnStep::Ended, Some(turn)) => turn.end = Some(TurnEnd::Message(index)),
            _ => {}
        }
    }
    latest
}

#[cfg(test)]
pub(crate) mod fixture {
    use rusqlite::Connection;
    use serde_json::json;
    use std::path::Path;

    pub(crate) struct Fixture {
        connection: Connection,
        session_id: String,
        next_node: i64,
        tip: Option<i64>,
    }

    impl Fixture {
        pub(crate) fn create(db_path: &Path, session_id: &str, cwd: &str) -> Self {
            let connection = Connection::open(db_path).unwrap();
            connection
                .execute_batch(
                    "create table sessions (id text primary key, working_directory text not null, \
                     created_at integer not null, last_activity_at integer not null, \
                     main_chain_id integer, hidden integer not null default 0);
                     create table message_nodes (row_id integer primary key autoincrement, \
                     session_id text not null, node_id integer not null, parent_node_id integer, \
                     chat_message text not null, created_at integer not null, metadata text, \
                     unique(session_id, node_id));",
                )
                .unwrap();
            connection
                .execute(
                    "insert into sessions (id, working_directory, created_at, last_activity_at) \
                     values (?1, ?2, 1792789390, 1792789390)",
                    rusqlite::params![session_id, cwd],
                )
                .unwrap();
            let mut fixture = Self {
                connection,
                session_id: session_id.to_string(),
                next_node: 0,
                tip: None,
            };
            fixture.push(
                json!({"message_id": "system", "role": "system", "content": "You are Devin"}),
            );
            fixture
        }

        /// Appends a message to the main chain, as Devin does while a turn
        /// runs, and returns its node id. Like Devin, it first writes the
        /// message to a row off the chain.
        pub(crate) fn push(&mut self, message: serde_json::Value) -> i64 {
            self.insert(&message);
            let node = self.insert(&message);
            self.tip = Some(node);
            self.connection
                .execute(
                    "update sessions set main_chain_id = ?1, last_activity_at = 1792789393 where id = ?2",
                    rusqlite::params![node, self.session_id],
                )
                .unwrap();
            node
        }

        fn insert(&mut self, message: &serde_json::Value) -> i64 {
            let node = self.next_node;
            self.next_node += 1;
            self.connection
                .execute(
                    "insert into message_nodes (session_id, node_id, parent_node_id, chat_message, \
                     created_at) values (?1, ?2, ?3, ?4, 1792789393)",
                    rusqlite::params![self.session_id, node, self.tip, message.to_string()],
                )
                .unwrap();
            node
        }

        pub(crate) fn user(&mut self, id: &str, text: &str) -> i64 {
            self.push(json!({
                "message_id": id, "role": "user", "content": text,
                "metadata": {"is_user_input": true, "created_at": "2026-10-23T20:36:33.000Z"}
            }))
        }

        pub(crate) fn tool_step(&mut self, id: &str) -> i64 {
            self.push(json!({
                "message_id": id, "role": "assistant", "content": "",
                "tool_calls": [{"id": "call", "name": "exec"}],
                "metadata": {"finish_reason": "tool_calls", "created_at": "2026-10-23T20:37:18.000Z"}
            }));
            self.push(json!({
                "message_id": format!("{id}-result"), "role": "tool", "content": "done",
                "tool_call_id": "call"
            }))
        }

        /// The result Devin records when the user interrupts a running tool.
        pub(crate) fn interrupt(&mut self, id: &str) -> i64 {
            self.push(json!({
                "message_id": id, "role": "tool", "content": "Canceled due to user interrupt",
                "tool_call_id": "call"
            }))
        }

        /// The result Devin records when the user denies a permission.
        pub(crate) fn reject(&mut self, id: &str) -> i64 {
            self.push(json!({
                "message_id": id, "role": "tool",
                "content": "Tool execution was rejected by the user", "tool_call_id": "call"
            }))
        }

        pub(crate) fn reply(&mut self, id: &str, text: &str) -> i64 {
            self.push(json!({
                "message_id": id, "role": "assistant", "content": text, "tool_calls": [],
                "metadata": {"finish_reason": "stop", "created_at": "2026-10-23T20:37:24.000Z"}
            }))
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn lines(text: &[&str]) -> Vec<wakterm_term::Line> {
        text.iter()
            .map(|line| wakterm_term::Line::from_text(line, &Default::default(), 0, None))
            .collect()
    }

    #[test]
    fn input_box_is_read_with_its_text_and_whether_a_turn_runs() {
        let rule = "\u{2500}".repeat(20);
        let screen = |prompt: &str| {
            lines(&[
                " \u{23fa} /code/concord",
                &rule,
                prompt,
                &rule,
                "SWE-2 High",
            ])
        };
        assert_eq!(
            input_box(&screen(&format!("\u{276d} {IDLE_PLACEHOLDER}"))),
            Some(InputBox {
                text: String::new(),
                working: false
            })
        );
        assert_eq!(
            input_box(&screen(&format!("\u{276d} {WORKING_PLACEHOLDER}"))),
            Some(InputBox {
                text: String::new(),
                working: true
            })
        );
        assert_eq!(
            input_box(&screen("\u{276d} half a thought")).map(|state| state.text),
            Some("half a thought".to_string())
        );
        // A permission prompt replaces the box.
        let approval = lines(&[
            " \u{2514} $ sleep 15; echo done",
            "\u{276d} Allow       \u{2190} \u{25fc}\u{25fc}\u{25fc}\u{25fc} \u{2192} Once",
            "  Bypass mode",
            "  Deny",
            "\u{2191}\u{2193} select \u{b7} \u{2190}\u{2192} scope \u{b7} e edit \u{b7} \u{21b5} confirm \u{b7} esc cancel",
        ]);
        assert_eq!(input_box(&approval), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_shared_daemon_does_not_tell_which_session_a_pane_shows() {
        /// Stands in for Devin: a process with a child started as `child`,
        /// whose first argument after the script follows `sh -c`.
        fn devin(child: &str, options: &[&str]) -> (std::process::Child, u32) {
            let script = format!("sh -c 'sleep 30; true' {child} & echo $!; wait");
            let mut process = std::process::Command::new("sh")
                .args(["-c", &script, "devin"])
                .args(options)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            BufReader::new(process.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let child = line.trim().parse().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            // The child has this script's arguments until it starts sh, and
            // none for an instant while it does.
            while !matches!(
                arguments(child).as_slice(),
                [flag, script, _, ..] if flag == "-c" && !script.contains("wait")
            ) {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            (process, child)
        }
        fn stop((mut process, child): (std::process::Child, u32)) {
            let _ = std::process::Command::new("pkill")
                .args(["-P", &child.to_string()])
                .status();
            let _ = process.kill();
            let _ = process.wait();
        }
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("sessions.db");
        let locks = temp.path().join("session_locks");
        std::fs::create_dir(&locks).unwrap();
        let hold =
            |holder: u32| std::fs::write(locks.join("dirt-walk.lock"), holder.to_string()).unwrap();

        let own = devin("acp --process-model=in-process", &[]);
        hold(own.1);
        assert_eq!(
            session_of_process(&db, own.0.id()).as_deref(),
            Some("dirt-walk")
        );
        assert!(!runs_in_daemon(own.0.id()));
        stop(own);

        // The first pane's process started the daemon, which holds a session
        // that another pane may show.
        let first = devin("daemon run --for-client", &[]);
        hold(first.1);
        assert!(descends_from(first.1, first.0.id()));
        assert_eq!(session_of_process(&db, first.0.id()), None);
        stop(first);

        let client = devin(
            "acp --process-model=daemon",
            &["--resume", "almondine-continent"],
        );
        assert!(runs_in_daemon(client.0.id()));
        assert_eq!(
            resumed_session(client.0.id()).as_deref(),
            Some("almondine-continent")
        );
        stop(client);
    }

    #[test]
    fn a_limits_reset_is_the_next_time_its_error_names() {
        let reset = |at: &str, text: &str| {
            limit_reset(
                &format!("Reached free model rate limit. Your limit will reset in {text}"),
                at.parse().unwrap(),
            )
            .map(|reset| reset.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        };
        for (at, text, expected) in [
            (
                "2026-12-26T21:47:30.983701Z",
                "6 minutes (at 21:55 UTC).",
                "2026-12-26T21:55:00Z",
            ),
            (
                "2026-12-26T23:58:10Z",
                "4 minutes (at 00:03 UTC).",
                "2026-12-27T00:03:00Z",
            ),
            (
                "2026-11-05T20:00:00Z",
                "4 hours (at Nov 6 00:01 UTC).",
                "2026-11-06T00:01:00Z",
            ),
            (
                "2026-12-31T20:00:00Z",
                "28 hours (at Jan 2 00:01 UTC).",
                "2027-01-02T00:01:00Z",
            ),
            ("2026-12-26T21:47:00Z", "2 minutes.", "2026-12-26T21:50:00Z"),
        ] {
            assert_eq!(reset(at, text).as_deref(), Some(expected), "{text}");
        }
        assert_eq!(reset("2026-12-26T21:47:00Z", "a while."), None);
        assert_eq!(reset("2026-12-26T21:47:00Z", "1 hour (at noon UTC)."), None);
        assert_eq!(limit_reset("Overloaded.", Utc::now()), None);
    }

    #[test]
    fn a_worker_log_gives_each_refused_prompt_with_its_error_once() {
        let temp = tempfile::TempDir::new().unwrap();
        let logs = temp.path().join("logs");
        std::fs::create_dir(&logs).unwrap();
        let log = logs.join("devin_20261219-064736_2878483.log");
        std::fs::write(logs.join("devin_20261219-064734_2878102.log"), "").unwrap();
        // Devin retries before it gives up; only the refused prompt ends a turn.
        let first = "\
2026-12-19T17:46:58.307662Z  WARN affogato::agent::control_loop: attempt=1 max=3 error=Inference(ServerError(message=Reached free model rate limit.)) Transient inference error; retrying on next iteration
2026-12-19T17:46:58.697515Z  WARN chisel_core::translator: ACP: agent error (Unavailable): Reached free model rate limit. Your limit will reset in 3 minutes (at 17:51 UTC).
2026-12-19T17:46:58.946627Z  WARN chisel_core::translator: ACP: agent error (Unavailable): Reached free model rate limit. Your limit will reset in 3 minutes (at 17:51 UTC).
2026-12-19T17:46:58.946703Z  WARN agent_client_protocol::jsonrpc::outgoing_actor: Sending error response id=Str(\"48261073\") method=session/prompt error=Error { code: -32010, reason: \"Protocol or application error\" }
";
        let second = "2026-12-19T17:49:26.400384Z  WARN agent_client_protocol::jsonrpc::outgoing_actor: Sending error response id=Str(\"29a3c16b\") method=session/prompt error=Error { code: -32010, reason: \"Protocol or application error\" }\n";
        let (written, rest) = second.split_at(60);
        std::fs::write(&log, format!("{first}{written}")).unwrap();
        assert_eq!(
            log_of_worker(&temp.path().join("sessions.db"), 2878483).as_ref(),
            Some(&log)
        );

        let mut reader = LogReader::default();
        reader.read(&log).unwrap();
        let failure = PromptFailure {
            at: "2026-12-19T17:46:58.946703Z".parse().unwrap(),
            detail:
                "Reached free model rate limit. Your limit will reset in 3 minutes (at 17:51 UTC)."
                    .to_string(),
        };
        // The line still being written is read once it is whole.
        assert_eq!(reader.failures, [failure.clone()]);
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(rest.as_bytes())
            .unwrap();
        reader.read(&log).unwrap();
        assert_eq!(reader.failures.len(), 2);
        assert_eq!(reader.failures[0], failure);
        assert_eq!(
            reader.failures[1].detail,
            "Devin stopped the turn with an error."
        );
    }

    #[test]
    fn a_rows_message_id_is_read_once() {
        let temp = tempfile::TempDir::new().unwrap();
        let db = temp.path().join("sessions.db");
        let mut fixture = fixture::Fixture::create(&db, "dirt-walk", "/code/ghost");
        fixture.user("u1", "hello");
        let connection = open(&db).unwrap();
        let last_row = || -> i64 {
            connection
                .query_row("select max(row_id) from message_nodes", [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        let mut first_rows = FirstRows::default();
        let through = last_row();
        first_rows.read(&connection, "dirt-walk", through).unwrap();
        let first = first_rows.rows["u1"];

        // Rows read before are not parsed again, which would fail here.
        Connection::open(&db)
            .unwrap()
            .execute("update message_nodes set chat_message = 'not json'", [])
            .unwrap();
        fixture.user("u1", "hello");
        fixture.user("u2", "more");
        first_rows
            .read(&connection, "dirt-walk", last_row())
            .unwrap();
        assert_eq!(first_rows.rows["u1"], first);
        assert!(first_rows.rows["u2"] > through);
    }

    #[test]
    fn conversation_follows_the_main_chain_and_marks_the_reply_that_ends_a_turn() {
        let temp = tempfile::TempDir::new().unwrap();
        let db = temp.path().join("sessions.db");
        let mut fixture = fixture::Fixture::create(&db, "almondine-continent", "/code/concord");
        fixture.user("u1", "Run `sleep 15; echo done` and reply done");
        fixture.tool_step("a1");
        fixture.reply("a2", "done");

        let connection = open(&db).unwrap();
        let messages = conversation(&connection, "almondine-continent").unwrap();
        let summary: Vec<_> = messages
            .iter()
            .map(|message| (message.role.as_str(), message.user_input, message.ends_turn))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("user", true, false),
                ("assistant", false, false),
                ("assistant", false, true)
            ]
        );
        assert_eq!(messages[2].content, "done");
        assert_eq!(
            parse_session_url(&session_url(&db, "almondine-continent")),
            Some((db, "almondine-continent".to_string()))
        );
    }
}
