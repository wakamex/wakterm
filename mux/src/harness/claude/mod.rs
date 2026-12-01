//! Claude Code's turns, read from the records Claude Code writes itself and
//! the hook journal Wakterm passes it: which turn each input joins and how
//! each turn ends, with no inference from timing, stop reasons or the
//! screen. docs/claude-turn-records.md lists the records and the rules
//! behind them.
//!
//! A turn is the `promptId` of the user record that opens it. Every user
//! record of a turn carries its `promptId`; other records are attributed to a
//! turn through `parentUuid`. From Claude Code 2.1.330 the opening record
//! also carries `turnOrigin`, which names what started the turn; for earlier
//! releases the first prompt of a new `promptId` opens it, and the turn is
//! marked degraded.

use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};

/// What started a turn: Claude Code's `turnOrigin`, such as `human`,
/// `task_notification`, `peer` or `scheduled`, or `unrecorded` for releases
/// that do not write it.
pub type Origin = String;

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    /// Claude finished it.
    Completed,
    /// A stop hook ended it, preventing Claude from continuing.
    StoppedByHook,
    /// The user interrupted it.
    Interrupted,
    /// An API error ended it.
    ProviderError(String),
    /// A prompt typed again before Claude replied replaced its prompt.
    Superseded,
    /// Its Claude process ended, as at a mux restart.
    EndedWithAgent,
    /// Claude opened another turn while this one had no recorded end.
    CauseUnrecorded,
}

/// The record or hook event that ended a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndSource {
    /// The journal's `Stop`, with the run's `stop_hook_summary`.
    StopHook,
    StopFailureHook,
    StopHookSummary,
    TurnDuration,
    InterruptMarker,
    ApiErrorRecord,
    SiblingPrompt,
    NextTurn,
    AgentEnded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputRole {
    /// The input that opened the turn.
    Start,
    /// Input Claude took into the running turn.
    Steer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEvent {
    Started {
        prompt_id: String,
        /// The `uuid` of the record that opened the turn.
        opening_uuid: String,
        origin: Origin,
        degraded: bool,
    },
    InputAccepted {
        prompt_id: String,
        role: InputRole,
        text: String,
    },
    Ended {
        prompt_id: String,
        opening_uuid: String,
        end: TurnEnd,
        source: EndSource,
        /// The turn's final reply: `Stop`'s, or its latest assistant text.
        text: Option<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Turn {
    prompt_id: String,
    opening_uuid: String,
    /// The `parentUuid` of the opening record, which a sibling prompt shares.
    parent: Option<String>,
    last_text: Option<String>,
    /// The reply of the journal's latest `Stop` for this turn, waiting for
    /// its run's `stop_hook_summary`.
    stop: Option<Option<String>>,
    /// Whether that run's `stop_hook_summary` arrived, not blocked.
    summary: bool,
    /// Whether a stop hook blocked the latest stop: Claude wrote "Stop hook
    /// feedback" and continues the turn.
    blocked: bool,
}

/// A slash command's turn, waiting for Claude to query the model for it:
/// a local command never does.
#[derive(Clone, Debug)]
struct PendingCommand {
    prompt_id: String,
    opening_uuid: String,
    parent: Option<String>,
    origin: Origin,
    text: String,
}

/// How many ended turns are remembered, to drop a late record for one.
const ENDED_KEPT: usize = 256;

/// Follows one Claude Code transcript forward, record by record, together
/// with its hook journal.
#[derive(Clone, Debug, Default)]
pub struct TurnReader {
    open: Option<Turn>,
    /// The turn each record belongs to, by `uuid`, for records attributed
    /// through `parentUuid`.
    turn_of: HashMap<String, String>,
    /// Turns this reader saw open.
    started: HashSet<String>,
    /// Turns that ended, oldest first, so that a deferred `turn_duration`
    /// or a late journal event changes nothing.
    ended: VecDeque<String>,
    pending_command: Option<PendingCommand>,
    /// The text of input Claude absorbed mid-turn, whose `queued_command`
    /// attachment comes next.
    absorbed: VecDeque<String>,
    /// Journal events for turns the transcript has not shown open yet,
    /// applied when it does.
    early_journal: VecDeque<Value>,
    /// When the latest record or journal event read was written.
    last_at: Option<String>,
}

impl TurnReader {
    /// The open turn's `promptId`.
    pub fn open_turn(&self) -> Option<&str> {
        self.open.as_ref().map(|turn| turn.prompt_id.as_str())
    }

    /// When the latest record or journal event read was written.
    pub fn last_at(&self) -> Option<&str> {
        self.last_at.as_deref()
    }

    /// Ends the open turn because its Claude process ended.
    pub fn agent_ended(&mut self) -> Vec<TurnEvent> {
        let mut events = Vec::new();
        if let Some(prompt_id) = self.open_turn().map(str::to_string) {
            self.end(
                &prompt_id,
                TurnEnd::EndedWithAgent,
                EndSource::AgentEnded,
                &mut events,
            );
        }
        events
    }

    /// Applies one transcript record, returning the turn events it causes.
    pub fn record(&mut self, record: &Value) -> Vec<TurnEvent> {
        if record.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return Vec::new();
        }
        if let Some(at) = record.get("timestamp").and_then(Value::as_str) {
            self.last_at = Some(at.to_string());
        }
        let prompt_id = self.attribute(record);
        let mut events = Vec::new();
        match record.get("type").and_then(Value::as_str) {
            Some("user") => self.user(record, prompt_id, &mut events),
            Some("assistant") => {
                let Some(prompt_id) = prompt_id else {
                    return events;
                };
                // Claude queried the model, so a slash command is a turn.
                self.resolve_command(&prompt_id, &mut events);
                let text = crate::agent_event::extract_text(record.pointer("/message/content"))
                    .filter(|text| !text.trim().is_empty());
                if record.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) {
                    let detail = text.unwrap_or_else(|| "Claude API error".to_string());
                    self.end(
                        &prompt_id,
                        TurnEnd::ProviderError(detail),
                        EndSource::ApiErrorRecord,
                        &mut events,
                    );
                    return events;
                }
                if let (Some(turn), Some(text)) = (self.open.as_mut(), text) {
                    if turn.prompt_id == prompt_id {
                        turn.last_text = Some(text);
                    }
                }
            }
            Some("system") => {
                let Some(prompt_id) = prompt_id else {
                    return events;
                };
                match record.get("subtype").and_then(Value::as_str) {
                    Some("turn_duration") => {
                        self.end(
                            &prompt_id,
                            TurnEnd::Completed,
                            EndSource::TurnDuration,
                            &mut events,
                        );
                    }
                    Some("stop_hook_summary") => {
                        let prevented =
                            record.get("preventedContinuation").and_then(Value::as_bool)
                                == Some(true);
                        self.stop_summary(&prompt_id, prevented, &mut events);
                    }
                    _ => {}
                }
            }
            Some("queue-operation") => {
                if record.get("operation").and_then(Value::as_str) == Some("remove")
                    && record.get("reason").and_then(Value::as_str) == Some("absorbed_mid_turn")
                {
                    if let Some(content) = record.get("content").and_then(Value::as_str) {
                        self.absorbed.push_back(content.to_string());
                        if self.absorbed.len() > 32 {
                            self.absorbed.pop_front();
                        }
                    }
                }
            }
            Some("attachment") => {
                let attachment = record.get("attachment");
                if attachment
                    .and_then(|a| a.get("type"))
                    .and_then(Value::as_str)
                    != Some("queued_command")
                {
                    return events;
                }
                let text = attachment
                    .and_then(|a| a.get("prompt"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let Some(position) = self.absorbed.iter().position(|absorbed| absorbed == text)
                else {
                    return events;
                };
                self.absorbed.remove(position);
                if let Some(prompt_id) = prompt_id.filter(|id| self.is_open(id)) {
                    events.push(TurnEvent::InputAccepted {
                        prompt_id,
                        role: InputRole::Steer,
                        text: text.to_string(),
                    });
                }
            }
            _ => {}
        }
        events
    }

    /// Applies one event from the hook journal Wakterm passes Claude, as
    /// docs/claude-turn-records.md describes: `Stop` ends its turn once the
    /// run's `stop_hook_summary` shows no hook blocked it, and `StopFailure`
    /// ends it with the API error. An event for a turn the transcript has not
    /// shown open yet waits for it.
    pub fn journal(&mut self, event: &Value) -> Vec<TurnEvent> {
        let mut events = Vec::new();
        let Some(prompt_id) = event.get("prompt_id").and_then(Value::as_str) else {
            return events;
        };
        if let Some(at) = event.get("received_at").and_then(Value::as_str) {
            self.last_at = Some(at.to_string());
        }
        if self.has_ended(prompt_id) {
            return events;
        }
        if !self.started.contains(prompt_id) {
            if matches!(
                event.get("hook_event_name").and_then(Value::as_str),
                Some("Stop" | "StopFailure")
            ) {
                self.early_journal.push_back(event.clone());
                if self.early_journal.len() > 16 {
                    self.early_journal.pop_front();
                }
            }
            return events;
        }
        let reply = event
            .get("last_assistant_message")
            .and_then(Value::as_str)
            .map(str::to_string);
        match event.get("hook_event_name").and_then(Value::as_str) {
            Some("Stop") => {
                if let Some(turn) = self
                    .open
                    .as_mut()
                    .filter(|turn| turn.prompt_id == prompt_id)
                {
                    turn.stop = Some(reply);
                }
                self.resolve_stop(prompt_id, &mut events);
            }
            Some("StopFailure") => {
                let detail = event
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or(reply)
                    .unwrap_or_else(|| "Claude API error".to_string());
                self.end(
                    prompt_id,
                    TurnEnd::ProviderError(detail),
                    EndSource::StopFailureHook,
                    &mut events,
                );
            }
            _ => {}
        }
        events
    }

    /// A run of stop hooks finished for the turn: a hook prevented Claude
    /// from continuing, or, unless a hook blocked the stop, the turn's stop
    /// stands once the journal's `Stop` is in.
    fn stop_summary(&mut self, prompt_id: &str, prevented: bool, events: &mut Vec<TurnEvent>) {
        if prevented {
            self.end(
                prompt_id,
                TurnEnd::StoppedByHook,
                EndSource::StopHookSummary,
                events,
            );
            return;
        }
        if let Some(turn) = self
            .open
            .as_mut()
            .filter(|turn| turn.prompt_id == prompt_id)
        {
            if turn.blocked {
                // That run blocked the stop: Claude continues the turn, and
                // a later stop decides it.
                turn.blocked = false;
                turn.stop = None;
                turn.summary = false;
                return;
            }
            turn.summary = true;
        }
        self.resolve_stop(prompt_id, events);
    }

    fn resolve_stop(&mut self, prompt_id: &str, events: &mut Vec<TurnEvent>) {
        let ready = self.open.as_ref().is_some_and(|turn| {
            turn.prompt_id == prompt_id && turn.stop.is_some() && turn.summary && !turn.blocked
        });
        if ready {
            self.end(prompt_id, TurnEnd::Completed, EndSource::StopHook, events);
        }
    }

    /// The turn a record belongs to: its own `promptId`, or its parent's.
    fn attribute(&mut self, record: &Value) -> Option<String> {
        let own = record
            .get("promptId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let prompt_id = own.or_else(|| {
            ["parentUuid", "logicalParentUuid"]
                .iter()
                .filter_map(|key| record.get(*key).and_then(Value::as_str))
                .find_map(|parent| self.turn_of.get(parent).cloned())
        });
        if let (Some(uuid), Some(prompt_id)) =
            (record.get("uuid").and_then(Value::as_str), &prompt_id)
        {
            self.turn_of.insert(uuid.to_string(), prompt_id.clone());
        }
        prompt_id
    }

    fn user(&mut self, record: &Value, prompt_id: Option<String>, events: &mut Vec<TurnEvent>) {
        let Some(prompt_id) = prompt_id else {
            return;
        };
        let kind = UserKind::of(record);
        match kind {
            UserKind::Interruption => {
                self.end(
                    &prompt_id,
                    TurnEnd::Interrupted,
                    EndSource::InterruptMarker,
                    events,
                );
                return;
            }
            UserKind::LocalCommandOutput => {
                if self
                    .pending_command
                    .as_ref()
                    .is_some_and(|pending| pending.prompt_id == prompt_id)
                {
                    self.pending_command = None;
                }
                return;
            }
            UserKind::StopHookFeedback => {
                if let Some(turn) = self
                    .open
                    .as_mut()
                    .filter(|turn| turn.prompt_id == prompt_id)
                {
                    turn.blocked = true;
                }
                return;
            }
            _ => {}
        }
        let known = self.started.contains(&prompt_id)
            || self
                .pending_command
                .as_ref()
                .is_some_and(|pending| pending.prompt_id == prompt_id);
        if known {
            return;
        }
        let recorded_origin = record
            .get("turnOrigin")
            .and_then(Value::as_str)
            .map(str::to_string);
        let marked = recorded_origin.is_some() || record.get("turnPromptId").is_some();
        if !marked && !matches!(kind, UserKind::Prompt | UserKind::Command) {
            // A tool result written after a resume, a compaction summary or
            // a note belongs to a turn whose opening record is not here.
            return;
        }
        let parent = record
            .get("parentUuid")
            .and_then(Value::as_str)
            .map(str::to_string);
        let opening_uuid = record
            .get("uuid")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let origin = recorded_origin.unwrap_or_else(|| "unrecorded".to_string());
        let text = crate::agent::claude_user_text(record).unwrap_or_default();
        if kind == UserKind::Command {
            self.pending_command = Some(PendingCommand {
                prompt_id,
                opening_uuid,
                parent,
                origin,
                text,
            });
            return;
        }
        self.open_turn_now(
            prompt_id,
            opening_uuid,
            parent,
            origin,
            !marked,
            text,
            events,
        );
    }

    fn resolve_command(&mut self, prompt_id: &str, events: &mut Vec<TurnEvent>) {
        let Some(pending) = self
            .pending_command
            .take_if(|pending| pending.prompt_id == prompt_id)
        else {
            return;
        };
        let degraded = pending.origin == "unrecorded";
        self.open_turn_now(
            pending.prompt_id,
            pending.opening_uuid,
            pending.parent,
            pending.origin,
            degraded,
            pending.text,
            events,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn open_turn_now(
        &mut self,
        prompt_id: String,
        opening_uuid: String,
        parent: Option<String>,
        origin: Origin,
        degraded: bool,
        text: String,
        events: &mut Vec<TurnEvent>,
    ) {
        if let Some(open) = self.open.clone() {
            // A turn whose stop is in ended when it stopped; Claude can open
            // the next turn before writing the stop's records.
            let (end, source) = if parent.is_some() && open.parent == parent {
                (TurnEnd::Superseded, EndSource::SiblingPrompt)
            } else if open.stop.is_some() && !open.blocked {
                (TurnEnd::Completed, EndSource::StopHook)
            } else {
                (TurnEnd::CauseUnrecorded, EndSource::NextTurn)
            };
            self.end(&open.prompt_id, end, source, events);
        }
        self.started.insert(prompt_id.clone());
        events.push(TurnEvent::Started {
            prompt_id: prompt_id.clone(),
            opening_uuid: opening_uuid.clone(),
            origin,
            degraded,
        });
        events.push(TurnEvent::InputAccepted {
            prompt_id: prompt_id.clone(),
            role: InputRole::Start,
            text,
        });
        self.open = Some(Turn {
            prompt_id: prompt_id.clone(),
            opening_uuid,
            parent,
            ..Turn::default()
        });
        // Journal events that came before the transcript showed the turn.
        let early = std::mem::take(&mut self.early_journal);
        for event in early {
            if event.get("prompt_id").and_then(Value::as_str) == Some(prompt_id.as_str()) {
                events.extend(self.journal(&event));
            } else {
                self.early_journal.push_back(event);
            }
        }
    }

    fn is_open(&self, prompt_id: &str) -> bool {
        self.open_turn() == Some(prompt_id)
    }

    fn has_ended(&self, prompt_id: &str) -> bool {
        self.ended.iter().any(|ended| ended == prompt_id)
    }

    fn end(
        &mut self,
        prompt_id: &str,
        end: TurnEnd,
        source: EndSource,
        events: &mut Vec<TurnEvent>,
    ) {
        // Only a turn this reader saw open ends here, and only once: a turn
        // that opened before the part read, as when a reader is seeded, has
        // no start to pair an end with.
        if !self.started.contains(prompt_id) || self.has_ended(prompt_id) {
            return;
        }
        self.ended.push_back(prompt_id.to_string());
        if self.ended.len() > ENDED_KEPT {
            if let Some(forgotten) = self.ended.pop_front() {
                self.started.remove(&forgotten);
                self.turn_of.retain(|_, turn| *turn != forgotten);
            }
        }
        let (opening_uuid, text) = match self.open.take() {
            Some(turn) if turn.prompt_id == prompt_id => {
                (turn.opening_uuid, turn.stop.flatten().or(turn.last_text))
            }
            other => {
                self.open = other;
                (String::new(), None)
            }
        };
        events.push(TurnEvent::Ended {
            prompt_id: prompt_id.to_string(),
            opening_uuid,
            end,
            source,
            text,
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UserKind {
    Prompt,
    Command,
    LocalCommandOutput,
    StopHookFeedback,
    Note,
    ToolResult,
    Interruption,
}

impl UserKind {
    fn of(record: &Value) -> Self {
        let content = record.pointer("/message/content");
        if content.and_then(Value::as_array).is_some_and(|blocks| {
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        }) {
            return Self::ToolResult;
        }
        let text = crate::agent::claude_user_text(record).unwrap_or_default();
        if text.starts_with("[Request interrupted by user") {
            return Self::Interruption;
        }
        if text.starts_with("<local-command-stdout>") || text.starts_with("<local-command-stderr>")
        {
            return Self::LocalCommandOutput;
        }
        if record.get("isMeta").and_then(Value::as_bool) == Some(true)
            && record.get("hookText").and_then(Value::as_bool) == Some(true)
            && text.trim_start().starts_with("Stop hook feedback")
        {
            return Self::StopHookFeedback;
        }
        if record.get("isMeta").and_then(Value::as_bool) == Some(true)
            || record.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        {
            return Self::Note;
        }
        if text.starts_with("<command-name>") {
            return Self::Command;
        }
        Self::Prompt
    }
}

/// Compares two Claude Code versions, such as `2.1.33` and `2.1.330`, by
/// their numbered parts.
pub fn version_at_least(version: &str, minimum: &str) -> bool {
    let parts = |text: &str| {
        text.split(|c: char| !c.is_ascii_digit())
            .filter(|part| !part.is_empty())
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    parts(version) >= parts(minimum)
}

pub mod shadow;

#[cfg(test)]
mod tests;
