//! Claude Code's turns, read from the records Claude Code writes itself:
//! which turn each input joins and how each turn ends, with no inference from
//! timing, stop reasons or the screen. docs/claude-turn-records.md lists the
//! records and the rules behind them.
//!
//! A turn is the `promptId` of the user record that opens it. Every user
//! record of a turn carries its `promptId`; other records are attributed to a
//! turn through `parentUuid`. From Claude Code 2.1.330 the opening record
//! also carries `turnOrigin`, which names what started the turn; for earlier
//! releases the first prompt of a new `promptId` opens it, and the turn is
//! marked degraded.

use serde_json::Value;
use std::collections::HashMap;

/// What started a turn: Claude Code's `turnOrigin`, such as `human`,
/// `task_notification`, `peer` or `scheduled`, or `unrecorded` for releases
/// that do not write it.
pub type Origin = String;

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    /// Claude finished it: `turn_duration`, or a `Stop` hook event.
    Completed,
    /// The user interrupted it.
    Interrupted,
    /// An API error ended it.
    ProviderError(String),
    /// A prompt typed again before Claude replied replaced its prompt.
    Superseded,
    /// Claude opened another turn while this one had no recorded end, as
    /// when a failure other than an API error stopped it or its
    /// `turn_duration` was deferred.
    CauseUnrecorded,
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
        end: TurnEnd,
        /// The turn's latest assistant text.
        text: Option<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Turn {
    prompt_id: String,
    /// The `parentUuid` of the opening record, which a sibling prompt shares.
    parent: Option<String>,
    last_text: Option<String>,
}

/// Follows one Claude Code transcript forward, record by record.
#[derive(Clone, Debug, Default)]
pub struct TurnReader {
    open: Option<Turn>,
    /// The turn each record belongs to, by `uuid`, for records attributed
    /// through `parentUuid`.
    turn_of: HashMap<String, String>,
    /// Turns that ended, so that a deferred `turn_duration` corroborates
    /// rather than ends one twice.
    ended: std::collections::HashSet<String>,
    /// Turns this reader saw open.
    started: std::collections::HashSet<String>,
    /// A `promptId` opened by a slash command, which is a turn only if
    /// Claude goes on to query the model for it rather than print a local
    /// command's output.
    pending_command: Option<(String, Option<String>, Origin)>,
    /// Absorbed input whose `queued_command` attachment comes next.
    absorbed: usize,
}

impl TurnReader {
    /// The open turn's `promptId`.
    pub fn open_turn(&self) -> Option<&str> {
        self.open.as_ref().map(|turn| turn.prompt_id.as_str())
    }

    /// Applies one transcript record, returning the turn events it causes.
    pub fn record(&mut self, record: &Value) -> Vec<TurnEvent> {
        if record.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return Vec::new();
        }
        let prompt_id = self.attribute(record);
        let mut events = Vec::new();
        match record.get("type").and_then(Value::as_str) {
            Some("user") => self.user(record, prompt_id, &mut events),
            Some("assistant") => {
                let Some(prompt_id) = prompt_id else {
                    return events;
                };
                self.resolve_command(&prompt_id, &mut events);
                let text = crate::agent_event::extract_text(record.pointer("/message/content"))
                    .filter(|text| !text.trim().is_empty());
                if record.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) {
                    let detail = text.unwrap_or_else(|| "Claude API error".to_string());
                    self.end(&prompt_id, TurnEnd::ProviderError(detail), &mut events);
                    return events;
                }
                if let (Some(turn), Some(text)) = (self.open.as_mut(), text) {
                    if turn.prompt_id == prompt_id {
                        turn.last_text = Some(text);
                    }
                }
            }
            Some("system") => {
                if record.get("subtype").and_then(Value::as_str) == Some("turn_duration") {
                    if let Some(prompt_id) = prompt_id {
                        self.end(&prompt_id, TurnEnd::Completed, &mut events);
                    }
                }
            }
            Some("queue-operation") => {
                if record.get("operation").and_then(Value::as_str) == Some("remove")
                    && record.get("reason").and_then(Value::as_str) == Some("absorbed_mid_turn")
                {
                    self.absorbed += 1;
                }
            }
            Some("attachment") => {
                let attachment = record.get("attachment");
                if self.absorbed > 0
                    && attachment
                        .and_then(|a| a.get("type"))
                        .and_then(Value::as_str)
                        == Some("queued_command")
                {
                    self.absorbed -= 1;
                    let text = attachment
                        .and_then(|a| a.get("prompt"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(prompt_id) =
                        prompt_id.or_else(|| self.open_turn().map(str::to_string))
                    {
                        events.push(TurnEvent::InputAccepted {
                            prompt_id,
                            role: InputRole::Steer,
                            text,
                        });
                    }
                }
            }
            _ => {}
        }
        events
    }

    /// Applies one event from the hook journal Wakterm passes Claude, as
    /// docs/claude-turn-records.md describes: `Stop` ends its turn as
    /// completed with the final reply it carries, and `StopFailure` ends it
    /// with the API error. A turn the transcript has not shown open yet is
    /// left to the transcript's records.
    pub fn journal(&mut self, event: &Value) -> Vec<TurnEvent> {
        let mut events = Vec::new();
        let Some(prompt_id) = event.get("prompt_id").and_then(Value::as_str) else {
            return events;
        };
        let reply = event
            .get("last_assistant_message")
            .and_then(Value::as_str)
            .map(str::to_string);
        match event.get("hook_event_name").and_then(Value::as_str) {
            Some("Stop") => {
                if let (Some(turn), Some(reply)) = (self.open.as_mut(), reply) {
                    if turn.prompt_id == prompt_id {
                        turn.last_text = Some(reply);
                    }
                }
                self.end(prompt_id, TurnEnd::Completed, &mut events);
            }
            Some("StopFailure") => {
                let detail = event
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or(reply)
                    .unwrap_or_else(|| "Claude API error".to_string());
                self.end(prompt_id, TurnEnd::ProviderError(detail), &mut events);
            }
            _ => {}
        }
        events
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
        if kind == UserKind::Interruption {
            self.end(&prompt_id, TurnEnd::Interrupted, events);
            return;
        }
        if kind == UserKind::LocalCommandOutput {
            if self
                .pending_command
                .as_ref()
                .is_some_and(|(pending, _, _)| *pending == prompt_id)
            {
                self.pending_command = None;
            }
            return;
        }
        let opens = self.open_turn() != Some(prompt_id.as_str())
            && !self.ended.contains(&prompt_id)
            && self
                .pending_command
                .as_ref()
                .map_or(true, |(pending, _, _)| *pending != prompt_id);
        if !opens {
            self.resolve_command(&prompt_id, events);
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
        let origin = recorded_origin.unwrap_or_else(|| "unrecorded".to_string());
        if kind == UserKind::Command {
            self.pending_command = Some((prompt_id, parent, origin));
            return;
        }
        let text = crate::agent::claude_user_text(record).unwrap_or_default();
        self.open_turn_now(prompt_id, parent, origin, !marked, text, events);
    }

    /// Decides a slash command's `promptId`: a turn, once Claude queries the
    /// model for it or adds a note to it, such as a skill's instructions.
    fn resolve_command(&mut self, prompt_id: &str, events: &mut Vec<TurnEvent>) {
        let Some((pending, parent, origin)) = self.pending_command.take() else {
            return;
        };
        if pending != prompt_id {
            self.pending_command = Some((pending, parent, origin));
            return;
        }
        let degraded = origin == "unrecorded";
        self.open_turn_now(pending, parent, origin, degraded, String::new(), events);
    }

    fn open_turn_now(
        &mut self,
        prompt_id: String,
        parent: Option<String>,
        origin: Origin,
        degraded: bool,
        text: String,
        events: &mut Vec<TurnEvent>,
    ) {
        if let Some(open) = self.open.clone() {
            let end = if parent.is_some() && open.parent == parent {
                TurnEnd::Superseded
            } else {
                TurnEnd::CauseUnrecorded
            };
            self.end(&open.prompt_id, end, events);
        }
        self.started.insert(prompt_id.clone());
        events.push(TurnEvent::Started {
            prompt_id: prompt_id.clone(),
            origin,
            degraded,
        });
        events.push(TurnEvent::InputAccepted {
            prompt_id: prompt_id.clone(),
            role: InputRole::Start,
            text,
        });
        self.open = Some(Turn {
            prompt_id,
            parent,
            last_text: None,
        });
    }

    fn end(&mut self, prompt_id: &str, end: TurnEnd, events: &mut Vec<TurnEvent>) {
        // Only a turn this reader saw open ends here: a turn that opened
        // before the part read, as when a reader is seeded, has no start to
        // pair an end with.
        if !self.started.contains(prompt_id) || !self.ended.insert(prompt_id.to_string()) {
            return;
        }
        let text = match self.open.take() {
            Some(turn) if turn.prompt_id == prompt_id => turn.last_text,
            other => {
                self.open = other;
                None
            }
        };
        events.push(TurnEvent::Ended {
            prompt_id: prompt_id.to_string(),
            end,
            text,
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UserKind {
    Prompt,
    Command,
    LocalCommandOutput,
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

pub mod shadow;

#[cfg(test)]
mod tests;
