//! A session as a list of turns, for the harnesses whose adapter reads its
//! records into one: Grok, Pi and Qwen Code. The observer, which says what the
//! agent does now, and the event projector, which reports what happened since
//! it last looked, both work from that list.

use crate::agent::{
    AgentObservedTurn, AgentObservedTurnOutcome, AgentTurnState, HarnessObservation, PaneReports,
};
use crate::agent_event::{
    input_accepted, observer_failure, AgentEventKind, AgentInputRole, PendingEvent,
};
use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum End {
    Completed,
    Interrupted,
    /// Ended by an error, with what the harness said about it.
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
    /// What the user sent, or None for a turn the harness started itself,
    /// such as one that handles a finished background task.
    pub input: Option<String>,
    /// Input that joined the turn while it ran, with its time.
    pub steers: Vec<(DateTime<Utc>, String)>,
    pub replies: Vec<Reply>,
    pub ended: Option<(DateTime<Utc>, End)>,
}

impl Turn {
    /// The reply the turn ended with.
    pub(crate) fn final_message(&self) -> Option<String> {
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

/// What a session's turns say of the agent now.
pub(crate) fn observation(session: &Path, turns: &[Turn]) -> HarnessObservation {
    let mut observation = HarnessObservation {
        session_path: Some(session.to_string_lossy().into_owned()),
        ..HarnessObservation::waiting_for_input()
    };
    let Some((turn, earlier)) = turns.split_last() else {
        return observation;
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
    observation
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
/// not reported again. With `entered_at`, when the agent entered or began it,
/// it is reported from then.
///
/// `read_turns` gives the session's turns from the latest one started at or
/// before a time, and always at least the latest two. `harness` names the
/// harness in event keys, and `title` in text.
pub(crate) fn project(
    harness: &str,
    title: &str,
    source_id: String,
    cursor: Option<Cursor>,
    entered_at: Option<DateTime<Utc>>,
    read_turns: impl FnOnce(DateTime<Utc>) -> anyhow::Result<Vec<Turn>>,
) -> anyhow::Result<(Cursor, Vec<PendingEvent>)> {
    let same = cursor
        .as_ref()
        .is_some_and(|cursor| cursor.source_id == source_id);
    let since = match (&cursor, entered_at) {
        (Some(cursor), _) if same => Utc
            .timestamp_micros(cursor.turn_started_at)
            .single()
            .unwrap_or(DateTime::<Utc>::MIN_UTC),
        (_, Some(entered_at)) => entered_at,
        _ => Utc::now(),
    };
    let turns = read_turns(since)?;
    let mut events = Vec::new();
    let mut cursor = match cursor {
        Some(cursor) if same => cursor,
        Some(_) => {
            let before = entered_at.unwrap_or(DateTime::<Utc>::MAX_UTC);
            events.push(observer_failure(
                format!("{harness}:{source_id}:baseline-reset"),
                Utc::now(),
                None,
                &format!(
                    "confirmed {title} provider session changed; the new session is reported \
                     from when the pane entered it"
                ),
            ));
            Cursor::past(source_id, &turns, before)
        }
        None => Cursor::past(
            source_id,
            &turns,
            entered_at.unwrap_or(DateTime::<Utc>::MAX_UTC),
        ),
    };
    for turn in &turns {
        project_turn(harness, turn, &mut cursor, &mut events);
    }
    Ok((cursor, events))
}

fn project_turn(harness: &str, turn: &Turn, cursor: &mut Cursor, events: &mut Vec<PendingEvent>) {
    let key = format!("{harness}:{}:{}", cursor.source_id, turn.id);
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
        let mut started = event("started", AgentEventKind::TurnStarted, turn.started_at);
        started.input_sha256 = turn.input.as_deref().map(crate::agent::message_sha256);
        events.push(started);
        if let Some(input) = &turn.input {
            events.push(input_accepted(
                format!("{key}:input"),
                turn.started_at,
                Some(turn.id.clone()),
                input,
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
                text,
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

/// What a line of a session log adds to its turns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// Input that starts a turn, also while one is open: the harness runs one
    /// at a time and logs input sent into a running turn as `Steer`.
    Start { id: String, text: String },
    /// Input that joins the open turn, or starts one when none is open.
    Steer { id: String, text: String },
    /// Something other than the user's input, such as a finished background
    /// task's notice, that the harness may answer with a turn of its own.
    Notice { id: String },
    /// The model said something, and may go on.
    Reply(String),
    /// The model, or a tool it called, did something else.
    Work,
    /// The turn ended.
    End(End),
}

/// How much of a log's end is read first. The read grows until it holds the
/// turns asked for.
const FIRST_WINDOW: u64 = 1024 * 1024;

/// The turns a session log holds and the time of its latest work.
#[derive(Debug, Default)]
struct Log {
    turns: Vec<Turn>,
    active_at: Option<DateTime<Utc>>,
    notice: Option<(String, DateTime<Utc>)>,
    /// Whether the entries so far tell where a turn starts. A log read from
    /// its middle does only past the end of a turn.
    synced: bool,
}

impl Log {
    fn add(&mut self, at: DateTime<Utc>, entry: Entry, process_started: Option<DateTime<Utc>>) {
        if !self.synced {
            self.synced = matches!(entry, Entry::End(_));
            return;
        }
        // The process that ran an open turn is gone, and its turn with it,
        // when the one running now starts between two entries.
        if let (Some(started), Some(active_at)) = (process_started, self.active_at) {
            if active_at < started && started <= at {
                self.end_open(started, End::Interrupted);
            }
        }
        if !matches!(entry, Entry::Notice { .. }) {
            self.active_at = self.active_at.max(Some(at));
        }
        let open = self.turns.last().is_some_and(|turn| turn.ended.is_none());
        match entry {
            Entry::Steer { text, .. } if open => {
                if let Some(turn) = self.turns.last_mut() {
                    turn.steers.push((at, text));
                }
            }
            Entry::Start { id, text } | Entry::Steer { id, text } => {
                self.end_open(at, End::Interrupted);
                self.start(id, at, Some(text));
            }
            Entry::Notice { id } => self.notice = Some((id, at)),
            Entry::Reply(_) | Entry::Work | Entry::End(_) => {
                if let Some((id, noticed_at)) = self.notice.take().filter(|_| !open) {
                    self.start(id, noticed_at, None);
                }
                let Some(turn) = self.turns.last_mut() else {
                    return;
                };
                // Work after an end, such as a retry of a failed request,
                // continues the turn.
                turn.ended = None;
                match entry {
                    Entry::Reply(text) if !text.trim().is_empty() => turn.replies.push(Reply {
                        at,
                        text: text.trim().to_string(),
                    }),
                    Entry::End(end) => turn.ended = Some((at, end)),
                    _ => {}
                }
            }
        }
    }

    fn start(&mut self, id: String, at: DateTime<Utc>, input: Option<String>) {
        self.notice = None;
        self.turns.push(Turn {
            id,
            started_at: at,
            input,
            steers: Vec::new(),
            replies: Vec::new(),
            ended: None,
        });
    }

    fn end_open(&mut self, at: DateTime<Utc>, end: End) {
        if let Some(turn) = self.turns.last_mut().filter(|turn| turn.ended.is_none()) {
            turn.ended = Some((at, end));
        }
    }

    /// Settles whether the latest turn is over by what the program reports
    /// of itself with OSC 7501, where its log does not say: a turn the user
    /// cancelled can leave no record, and one whose last request failed can
    /// still be tried again.
    fn settle(&mut self, reports: &PaneReports, now: DateTime<Utc>) {
        let (Some(turn), Some(status), Some(active_at)) =
            (self.turns.last_mut(), &reports.status, self.active_at)
        else {
            return;
        };
        let since = status.since.map(DateTime::<Utc>::from);
        let Some(since) = since else { return };
        match status.state.as_str() {
            "working" | "blocked" => {
                if turn.ended.as_ref().is_some_and(|(at, _)| since <= *at) {
                    turn.ended = None;
                }
            }
            "idle" | "done" | "error" if turn.ended.is_none() && since > active_at => {
                let end = match status.state.as_str() {
                    "idle" => End::Interrupted,
                    "error" => End::Failed(
                        status
                            .message
                            .clone()
                            .unwrap_or_else(|| "The turn ended with an error.".to_string()),
                    ),
                    // The log can still be waiting to be written.
                    _ if now - since < LOG_WRITE_PATIENCE => return,
                    _ => End::Completed,
                };
                turn.ended = Some((since, end));
            }
            _ => {}
        }
    }
}

/// How long after a program reports a turn done its log may still lack the
/// turn's last reply.
const LOG_WRITE_PATIENCE: chrono::Duration = chrono::Duration::seconds(2);

/// The turns of a session log of one JSON record a line, from the latest one
/// started at or before `since`, oldest first, and always at least the
/// latest two. `parse` gives what a record adds and when it was written.
/// `process_started` is when the process that has the session open started,
/// and `reports` what it reports of itself.
pub(crate) fn read_log(
    path: &Path,
    since: DateTime<Utc>,
    process_started: Option<DateTime<Utc>>,
    reports: &PaneReports,
    now: DateTime<Utc>,
    parse: impl Fn(&Value) -> Option<(DateTime<Utc>, Vec<Entry>)>,
) -> anyhow::Result<Vec<Turn>> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut window = FIRST_WINDOW;
    let mut log = loop {
        let start = len.saturating_sub(window);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        (&mut file).take(len - start).read_to_end(&mut bytes)?;
        let mut log = Log {
            synced: start == 0,
            ..Log::default()
        };
        // The first line of a window is cut short, and the last one can be
        // half written.
        for line in bytes
            .split(|byte| *byte == b'\n')
            .skip(usize::from(start > 0))
        {
            let Ok(record) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if let Some((at, entries)) = parse(&record) {
                for entry in entries {
                    log.add(at, entry, process_started);
                }
            }
        }
        let enough = log.turns.len() >= 2 && log.turns[0].started_at <= since;
        if start == 0 || enough {
            break log;
        }
        window = window.saturating_mul(8);
    };
    if let (Some(started), Some(active_at)) = (process_started, log.active_at) {
        if active_at < started {
            log.end_open(
                started,
                End::Failed("The process running the turn exited.".to_string()),
            );
        }
    }
    log.settle(reports, now);
    let first = log
        .turns
        .iter()
        .rposition(|turn| turn.started_at <= since)
        .unwrap_or(0)
        .min(log.turns.len().saturating_sub(2));
    Ok(log.turns.split_off(first))
}

/// When a session of one JSON record a line began, if the process that
/// started at `process_started` began it: then all of it is that process's
/// doing. `began` gives the time from the session's first record.
pub(crate) fn begun_by_process(
    session: &Path,
    process_started: Option<DateTime<Utc>>,
    began: impl Fn(&Value) -> Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let process_started = process_started?;
    let mut first = String::new();
    std::io::BufReader::new(std::fs::File::open(session).ok()?)
        .read_line(&mut first)
        .ok()?;
    began(&serde_json::from_str(&first).ok()?).filter(|began| *began >= process_started)
}

/// A folder from a harness's environment or settings, where `~` is the home
/// folder.
pub(crate) fn expand_home(path: PathBuf) -> PathBuf {
    match (path.strip_prefix("~"), crate::agent::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path,
    }
}

/// The time a record gives as ISO 8601 text.
pub(crate) fn time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?.as_str()?)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// What a program waits on the user for, from the status it reports with OSC
/// 7501.
pub(crate) fn waiting_for(
    status: &wakterm_term::program_status::ProgramStatus,
) -> Option<&'static str> {
    status.blocked().then(|| match status.kind.as_deref() {
        Some("question") => "an answer to its question",
        Some("auth") => "a sign-in",
        _ => "a permission decision",
    })
}
