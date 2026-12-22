//! Asks the agents whose turns a mux restart interrupted to continue them,
//! and the Claude and agy agents whose question to the user it closed
//! unanswered to ask again, once each is restored and waiting for input.

use crate::sessionhandler::admit_agent_prompt;
use mux::agent_admission::{AgentAdmissionStatus, AgentPromptAdmissionRequest, AgentPromptMode};
use mux::agent_event::AgentEventKind;
use mux::session_persistence::RestoredAgent;
use mux::Mux;
use promise::spawn::spawn_into_main_thread;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

const RESUME_PROMPT: &str = "Wakterm's mux server restarted, which interrupted your turn. \
                             Continue where you left off.";
const QUESTION_PROMPT: &str = "Wakterm's mux server restarted while you waited for the user's \
                               answer to your question, which closed it unanswered. Ask it \
                               again.";
/// How long a restored agent has to become ready for the prompt.
const RESUME_DEADLINE: Duration = Duration::from_secs(600);
/// How long to wait between attempts, and before the first, so that a
/// resumed harness has drawn its input box.
const RESUME_RETRY: Duration = Duration::from_secs(10);

/// What a restored agent is asked to do.
enum Resume {
    /// Continue its interrupted turn, and read the messages it had queued
    /// and not read.
    Turn { unread: Vec<String> },
    /// Ask again the questions the restart closed unanswered.
    Question,
}

impl Resume {
    fn prompt(&self) -> String {
        match self {
            Self::Turn { unread } => resume_prompt(unread),
            Self::Question => QUESTION_PROMPT.to_string(),
        }
    }

    /// What the prompt resumes, for the log.
    fn what(&self) -> &'static str {
        match self {
            Self::Turn { .. } => "the interrupted turn",
            Self::Question => "the unanswered question",
        }
    }
}

/// Sends each restored agent whose turn the restart interrupted the prompt
/// to continue it, and each whose question it closed unanswered the prompt
/// to ask again, retrying while the agent is not ready.
pub fn start(agents: Vec<RestoredAgent>) {
    let mut resumes = Vec::new();
    for agent in agents {
        // A question open at the restart is named whether or not the agent
        // counted as working: agy's turn runs while its question waits.
        let questions = unanswered_questions(&agent.agent_id);
        if !questions.is_empty() {
            log::info!(
                "the restart closed {}'s question to the user unanswered: {}",
                agent.name,
                questions.join(" / ")
            );
            resumes.push((agent, Resume::Question));
        } else if agent.turn_interrupted {
            let unread = unread_queued_input(&agent.agent_id);
            if !unread.is_empty() {
                log::info!(
                    "{} had {} queued message(s) it had not read when the restart stopped it; \
                     they are sent again with the prompt to resume",
                    agent.name,
                    unread.len()
                );
            }
            resumes.push((agent, Resume::Turn { unread }));
        }
    }
    if resumes.is_empty() {
        return;
    }
    log::info!(
        "resuming {}",
        resumes
            .iter()
            .map(|(agent, resume)| format!("{} of {}", resume.what(), agent.name))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let since = Mux::get().agent_service().event_store().latest_sequence();
    for (agent, resume_with) in resumes {
        spawn_into_main_thread(async move {
            resume(agent.agent_id, agent.name, since, resume_with).await
        })
        .detach();
    }
}

/// The questions a restored Claude or agy agent's stopped process had
/// asked the user and not had answered, read from its transcript as it
/// stood when its restore was prepared.
fn unanswered_questions(agent_id: &str) -> Vec<String> {
    let questions = match mux::agent::claude_transcript_at_restore(agent_id) {
        Some((path, end, _)) => mux::agent::claude_unanswered_questions(&path, end),
        None => mux::harness::agy::unanswered_questions_at_restore(agent_id),
    };
    questions.unwrap_or_else(|err| {
        log::warn!("could not read the questions {agent_id} had asked: {err:#}");
        Vec::new()
    })
}

/// Messages sent to a Claude agent while its turn ran that the stopped
/// process had queued and never used, in the order they arrived, read from
/// its transcript as it stood when its restore was prepared.
fn unread_queued_input(agent_id: &str) -> Vec<String> {
    let Some((path, end, started)) = mux::agent::claude_transcript_at_restore(agent_id) else {
        return Vec::new();
    };
    mux::agent::claude_unread_queued_input(&path, end, started).unwrap_or_else(|err| {
        log::warn!("could not read the messages {agent_id} had queued: {err:#}");
        Vec::new()
    })
}

/// The prompt that resumes a turn, followed by the messages the stopped
/// process never read.
fn resume_prompt(unread: &[String]) -> String {
    if unread.is_empty() {
        return RESUME_PROMPT.to_string();
    }
    let mut prompt = format!(
        "{RESUME_PROMPT}\n\nThese messages were sent to you while that turn ran, and you had not \
         read them when the restart stopped you, in the order they arrived:"
    );
    for message in unread {
        prompt.push_str("\n\n");
        // The prompt is pasted, so no message may end the paste early.
        prompt.push_str(&message.replace("\x1b[201~", "").replace('\x1b', ""));
    }
    prompt
}

/// Whether the agent took input recorded after event `*cursor`, which then
/// moves past the events read. Input that reached the agent since its
/// restore, such as another message, starts the turn that its interrupted
/// one would have been, so prompting it to continue would be out of place.
async fn took_input_since(agent_id: &str, cursor: &mut u64) -> anyhow::Result<bool> {
    let store = Mux::get().agent_service().event_store();
    loop {
        let page = store.read_page_async(*cursor, 500).await?;
        let took_input = page
            .events
            .iter()
            .any(|event| event.agent_id == agent_id && event.kind == AgentEventKind::InputAccepted);
        if let Some(last) = page.events.last() {
            *cursor = last.sequence;
        }
        if took_input {
            return Ok(true);
        }
        if page.events.is_empty() || page.next_after_sequence.is_none() {
            return Ok(false);
        }
    }
}

async fn resume(agent_id: String, name: String, mut cursor: u64, resume_with: Resume) {
    let what = resume_with.what();
    let deadline = Instant::now() + RESUME_DEADLINE;
    let mut last = String::new();
    while Instant::now() < deadline {
        smol::Timer::after(RESUME_RETRY).await;
        match took_input_since(&agent_id, &mut cursor).await {
            Ok(true) => {
                log::info!(
                    "did not resume {what} of {name}: it took other input since its restore"
                );
                if let Resume::Turn { unread } = &resume_with {
                    if !unread.is_empty() {
                        log::warn!(
                            "{name} did not receive {} message(s) it had queued and not read \
                             before the restart",
                            unread.len()
                        );
                    }
                }
                return;
            }
            Ok(false) => {}
            Err(err) => {
                last = format!("could not read the agent's events: {err:#}");
                continue;
            }
        }
        let incarnation = Mux::get()
            .agent_service()
            .catalog()
            .agents
            .into_iter()
            .find(|agent| agent.agent_id == agent_id && agent.alive)
            .and_then(|agent| agent.incarnation_id);
        let Some(incarnation_id) = incarnation else {
            last = "the agent is not restored yet".to_string();
            continue;
        };
        // One request per incarnation, so that a retry after an unclear
        // answer cannot write the prompt twice.
        let request_id = format!(
            "{:x}",
            Sha256::digest(format!("resume {what}\0{agent_id}\0{incarnation_id}"))
        )[..32]
            .to_string();
        let receipt = match admit_agent_prompt(AgentPromptAdmissionRequest {
            request_id,
            agent_id: agent_id.clone(),
            incarnation_id,
            prompt: resume_with.prompt(),
            // Messages span lines, which typed would submit early.
            paste: matches!(&resume_with, Resume::Turn { unread } if !unread.is_empty()),
            return_final: false,
            timeout_ms: 0,
            mode: AgentPromptMode::Idle,
        })
        .await
        {
            Ok(receipt) => receipt,
            Err(err) => {
                last = format!("{err:#}");
                continue;
            }
        };
        match receipt.status {
            AgentAdmissionStatus::Accepted => {
                log::info!("resumed {what} of {name}");
                return;
            }
            _ if receipt.prompt_written == Some(true) => {
                log::warn!(
                    "sent {name} the prompt to resume {what}, but its delivery is unclear: {}",
                    receipt.detail.unwrap_or_default()
                );
                return;
            }
            AgentAdmissionStatus::Invalid | AgentAdmissionStatus::Unsupported => {
                log::warn!(
                    "could not resume {what} of {name}: {}",
                    receipt.detail.unwrap_or_default()
                );
                return;
            }
            status => last = receipt.detail.unwrap_or_else(|| format!("{status:?}")),
        }
    }
    log::warn!(
        "gave up resuming {what} of {name} after {} s: {last}",
        RESUME_DEADLINE.as_secs()
    );
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn unread_messages_follow_the_resume_prompt_in_order() {
        assert_eq!(resume_prompt(&[]), RESUME_PROMPT);
        let prompt = resume_prompt(&["first\nline".to_string(), "second".to_string()]);
        assert!(prompt.starts_with(RESUME_PROMPT));
        assert!(prompt.ends_with("in the order they arrived:\n\nfirst\nline\n\nsecond"));
    }
}
