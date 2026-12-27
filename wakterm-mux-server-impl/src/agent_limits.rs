//! Asks an agent whose turn stopped at a usage limit to continue it once the
//! limit has reset. The agents' durable events say which turns stopped and
//! what input followed, so a wait outlives a restart of the mux.

use crate::sessionhandler::admit_agent_prompt;
use chrono::{DateTime, Duration, Utc};
use mux::agent::AgentHarness;
use mux::agent_admission::{
    incarnation_id, AgentAdmissionStatus, AgentPromptAdmissionRequest, AgentPromptMode,
};
use mux::agent_event::{AgentEvent, AgentEventKind, AgentEventStatus};
use mux::Mux;
use promise::spawn::spawn_into_main_thread;
use std::collections::HashMap;

const CONTINUE_PROMPT: &str = "Your previous turn stopped at a usage limit, which has now reset. \
                               Continue the task from where you stopped.";
/// How often the mux looks for limits that have reset.
const TICK: std::time::Duration = std::time::Duration::from_secs(5);
/// How long after the named reset an agent is asked to continue, in seconds.
const MARGIN: i64 = 30;
/// How long an agent that cannot take the prompt, as while its input box
/// holds a draft, is tried again, in seconds.
const EXPIRY: i64 = 3600;
/// How many times in a row an agent is asked to continue without completing
/// a turn or taking other input.
const MAX_CONTINUES: u32 = 10;

/// A turn that a usage limit stopped, with no input since.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stop {
    event_id: String,
    turn_id: String,
    due_at: DateTime<Utc>,
}

#[derive(Debug, Default)]
struct Agent {
    stop: Option<Stop>,
    /// How many times in a row it was asked to continue.
    continues: u32,
}

/// What the events read so far say about each agent.
#[derive(Default)]
struct Limits {
    agents: HashMap<String, Agent>,
    /// The last event read.
    cursor: u64,
}

impl Limits {
    fn event(&mut self, event: &AgentEvent) {
        match event.kind {
            AgentEventKind::InputAccepted => {
                let agent = self.agents.entry(event.agent_id.clone()).or_default();
                agent.stop = None;
                let ours = mux::agent::message_sha256(CONTINUE_PROMPT);
                if event.input_sha256.as_deref() == Some(ours.as_str()) {
                    agent.continues += 1;
                } else {
                    agent.continues = 0;
                }
            }
            AgentEventKind::TurnStarted => {
                if let Some(agent) = self.agents.get_mut(&event.agent_id) {
                    agent.stop = None;
                }
            }
            AgentEventKind::TurnFinal => {
                let agent = self.agents.entry(event.agent_id.clone()).or_default();
                agent.stop = stop(event);
                if agent.stop.is_none() {
                    agent.continues = 0;
                }
            }
            _ => {}
        }
    }

    /// Reads the events recorded since the last call.
    async fn read(&mut self) -> anyhow::Result<()> {
        let store = Mux::get().agent_service().event_store();
        while store.latest_sequence() > self.cursor {
            let page = store.read_page_async(self.cursor, 500).await?;
            if page.status == AgentEventStatus::CursorTooOld {
                self.cursor = page.oldest_available_sequence.saturating_sub(1);
                continue;
            }
            let Some(last) = page.events.last() else {
                break;
            };
            self.cursor = last.sequence;
            for event in &page.events {
                self.event(event);
            }
        }
        Ok(())
    }

    /// The agents due to continue at `now`. A stop whose time has passed or
    /// that would be continued too often is dropped.
    fn due(&mut self, now: DateTime<Utc>) -> Vec<(String, Stop)> {
        let mut due = Vec::new();
        for (agent_id, agent) in &mut self.agents {
            let Some(stop) = agent.stop.clone().filter(|stop| stop.due_at <= now) else {
                continue;
            };
            let expired = now > stop.due_at + Duration::seconds(EXPIRY);
            if expired || agent.continues >= MAX_CONTINUES {
                agent.stop = None;
                if !expired {
                    log::warn!(
                        "did not continue agent {agent_id} after its usage limit: it stopped at \
                         one again after each of {MAX_CONTINUES} continues in a row"
                    );
                }
                continue;
            }
            due.push((agent_id.clone(), stop));
        }
        due
    }
}

/// The stop a turn's end records, if a usage limit whose reset is known
/// ended it. Only Devin's errors are recognized.
fn stop(event: &AgentEvent) -> Option<Stop> {
    if event.reason.as_deref() != Some("provider_error") {
        return None;
    }
    let reset = mux::harness::devin::limit_reset(event.detail.as_deref()?, event.observed_at)?;
    Some(Stop {
        event_id: event.event_id.clone(),
        turn_id: event.turn_id.clone()?,
        due_at: reset + Duration::seconds(MARGIN),
    })
}

/// Starts continuing stopped turns for as long as the mux runs.
pub fn start() {
    spawn_into_main_thread(async move {
        let mut limits = Limits::default();
        let mut last_error = String::new();
        loop {
            smol::Timer::after(TICK).await;
            if let Err(err) = limits.read().await {
                log::warn!("reading agent events for usage limits failed: {err:#}");
                continue;
            }
            if !config::configuration().continue_agent_turns_after_limit {
                continue;
            }
            for (agent_id, stop) in limits.due(Utc::now()) {
                match continue_turn(&agent_id, &stop).await {
                    Ok(false) => {}
                    Ok(true) => {
                        if let Some(agent) = limits.agents.get_mut(&agent_id) {
                            agent.stop = None;
                        }
                    }
                    Err(err) => {
                        let error = format!("agent {agent_id} not continued yet: {err:#}");
                        if error != last_error {
                            log::info!("{error}");
                            last_error = error;
                        }
                    }
                }
            }
        }
    })
    .detach();
}

/// Asks the agent to continue the turn that stopped. Returns whether that is
/// settled: false when the agent has no pane in this mux, and an error when
/// the agent cannot take the prompt yet.
async fn continue_turn(agent_id: &str, stop: &Stop) -> anyhow::Result<bool> {
    let mux = Mux::get();
    let Some(agent) = mux
        .agent_service()
        .list_agents_cached()
        .into_iter()
        .find(|agent| agent.metadata.agent_id == agent_id)
    else {
        anyhow::ensure!(
            !mux.look_for_restored_agent(agent_id),
            "it is not restored yet"
        );
        return Ok(false);
    };
    // A GUI mirrors a mux server's panes; the server continues those.
    let local = mux
        .get_pane(agent.pane_id)
        .is_some_and(|pane| pane.downcast_ref::<mux::localpane::LocalPane>().is_some());
    if !local || agent.runtime.harness != AgentHarness::Devin {
        return Ok(false);
    }
    // Another session, or a turn since, has another latest turn.
    let latest = agent.runtime.observed_turn.as_ref();
    anyhow::ensure!(
        latest.is_some_and(|turn| turn.provider_turn_id == stop.turn_id),
        "its latest turn is not the one the limit stopped"
    );
    let incarnation_id = incarnation_id(&agent.metadata)
        .ok_or_else(|| anyhow::anyhow!("the agent is not running"))?;
    let name = &agent.metadata.name;
    let receipt = admit_agent_prompt(AgentPromptAdmissionRequest {
        // One request per stop, so that a repeat types nothing twice.
        request_id: format!("usage-limit {}", stop.event_id),
        agent_id: agent_id.to_string(),
        incarnation_id,
        prompt: CONTINUE_PROMPT.to_string(),
        paste: true,
        return_final: false,
        timeout_ms: 0,
        mode: AgentPromptMode::Idle,
    })
    .await?;
    let detail = receipt.detail.clone().unwrap_or_default();
    match receipt.status {
        AgentAdmissionStatus::Accepted => {
            log::info!("asked {name} to continue the turn its usage limit stopped");
            Ok(true)
        }
        _ if receipt.prompt_written == Some(true) => {
            log::warn!("asked {name} to continue, but its delivery is unclear: {detail}");
            Ok(true)
        }
        status => anyhow::bail!("{status:?}: {detail}"),
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const LIMIT: &str = "Reached free model rate limit. Upgrade to Max for higher limits, or \
                         switch to a different model. Your limit will reset in 6 minutes (at \
                         21:55 UTC).";

    fn event(kind: &str, turn: &str, fields: serde_json::Value) -> AgentEvent {
        let mut event = serde_json::json!({
            "sequence": 1,
            "event_id": format!("{kind}-{turn}"),
            "kind": kind,
            "agent_id": "devin",
            "incarnation_id": "one",
            "observed_at": "2026-12-26T21:47:30Z",
            "turn_id": turn,
        });
        for (key, value) in fields.as_object().unwrap() {
            event[key] = value.clone();
        }
        serde_json::from_value(event).unwrap()
    }

    fn limited(turn: &str) -> AgentEvent {
        event(
            "turn_final",
            turn,
            serde_json::json!({
                "outcome": "aborted", "reason": "provider_error", "detail": LIMIT,
            }),
        )
    }

    fn input(turn: &str, text: &str) -> AgentEvent {
        let sha256 = mux::agent::message_sha256(text);
        event(
            "input_accepted",
            turn,
            serde_json::json!({ "input_sha256": sha256 }),
        )
    }

    fn at(time: &str) -> DateTime<Utc> {
        format!("2026-12-26T{time}Z").parse().unwrap()
    }

    #[test]
    fn a_stopped_turn_is_due_after_the_reset_until_other_input() {
        let mut limits = Limits::default();
        limits.event(&input("s:u1", "work"));
        limits.event(&limited("s:u1"));
        assert_eq!(limits.due(at("21:55:29")), []);
        let due = limits.due(at("21:55:30"));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].1.turn_id, "s:u1");
        // It is tried again until it is settled.
        assert_eq!(limits.due(at("22:30:00")), due);

        limits.event(&input("s:u2", "something else"));
        assert_eq!(limits.due(at("21:56:00")), []);

        // A turn that ended otherwise, and one stopped long ago.
        for fields in [
            serde_json::json!({ "outcome": "completed" }),
            serde_json::json!({ "outcome": "aborted" }),
            serde_json::json!({
                "outcome": "aborted", "reason": "provider_error", "detail": "Overloaded.",
            }),
        ] {
            limits.event(&event("turn_final", "s:u2", fields));
            assert_eq!(limits.due(at("21:56:00")), []);
        }
        limits.event(&limited("s:u3"));
        assert_eq!(limits.due(at("22:55:31")), []);
        assert_eq!(limits.due(at("21:56:00")), []);
    }

    #[test]
    fn continues_in_a_row_are_capped() {
        let mut limits = Limits::default();
        limits.event(&input("s:u", "work"));
        limits.event(&limited("s:u"));
        let retry = |limits: &mut Limits, count: u32| {
            for index in 0..count {
                assert_eq!(limits.due(at("21:56:00")).len(), 1, "{index}");
                limits.event(&input("s:c", CONTINUE_PROMPT));
                assert_eq!(limits.due(at("21:56:00")), []);
                limits.event(&limited("s:c"));
            }
        };
        retry(&mut limits, MAX_CONTINUES);
        assert_eq!(limits.due(at("21:56:00")), []);

        // Other input, or a completed turn, starts a new count.
        limits.event(&input("s:u2", "go on"));
        limits.event(&limited("s:u2"));
        retry(&mut limits, 3);
        limits.event(&event(
            "turn_final",
            "s:c",
            serde_json::json!({ "outcome": "completed" }),
        ));
        limits.event(&limited("s:u3"));
        retry(&mut limits, MAX_CONTINUES);
        assert_eq!(limits.due(at("21:56:00")), []);
    }
}
