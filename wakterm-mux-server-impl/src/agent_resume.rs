//! Asks the agents whose turns a mux restart interrupted to continue them,
//! and the Claude and agy agents whose question to the user it closed
//! unanswered to ask again, once each is restored and waiting for input.
//! Messages the stopped process had queued and not read are sent again with
//! that prompt, or on their own when other input reaches the agent first.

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
const RESTARTED: &str = "Wakterm's mux server restarted.";
const UNREAD_INTRO: &str = "These messages were sent to you before the restart, and you had not \
                            read them when it stopped you, in the order they arrived:";
/// How long a restored agent has to become ready for the prompt.
const RESUME_DEADLINE: Duration = Duration::from_secs(600);
/// How long to wait between attempts, and before the first, so that a
/// resumed harness has drawn its input box.
const RESUME_RETRY: Duration = Duration::from_secs(10);

/// What a restored agent is asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Task {
    /// Continue its interrupted turn.
    Turn,
    /// Ask again the questions the restart closed unanswered.
    Question,
    /// Only read the messages it had not read, since other input has
    /// already started a turn.
    Unread,
}

/// What a restored agent is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Resume {
    task: Task,
    /// The messages it had queued and not read, oldest first.
    unread: Vec<String>,
}

impl Resume {
    fn prompt(&self) -> String {
        let request = match self.task {
            Task::Turn => RESUME_PROMPT,
            Task::Question => QUESTION_PROMPT,
            Task::Unread => RESTARTED,
        };
        if self.unread.is_empty() {
            return request.to_string();
        }
        let mut prompt = format!("{request}\n\n{UNREAD_INTRO}");
        for message in &self.unread {
            prompt.push_str("\n\n");
            // The prompt is pasted, so no message may end the paste early.
            prompt.push_str(&message.replace("\x1b[201~", "").replace('\x1b', ""));
        }
        prompt
    }

    /// What the prompt resumes, for the log.
    fn what(&self) -> &'static str {
        match self.task {
            Task::Turn => "the interrupted turn",
            Task::Question => "the unanswered question",
            Task::Unread => "the unread messages",
        }
    }

    /// The unread messages join a turn that runs; the other prompts are for
    /// an agent that has nothing to do.
    fn mode(&self) -> AgentPromptMode {
        match self.task {
            Task::Turn | Task::Question => AgentPromptMode::Idle,
            Task::Unread => AgentPromptMode::Steer,
        }
    }

    /// What is left to send once other input has reached the agent. That
    /// input starts the turn its interrupted one would have been, so asking
    /// it to continue would be out of place, but it still has not seen the
    /// messages.
    fn after_other_input(self) -> Option<Self> {
        (!self.unread.is_empty()).then_some(Self {
            task: Task::Unread,
            ..self
        })
    }
}

/// Sends each restored agent whose turn the restart interrupted the prompt
/// to continue it, and each whose question it closed unanswered the prompt
/// to ask again, retrying while the agent is not ready. The messages it had
/// queued and not read go with either prompt.
pub fn start(agents: Vec<RestoredAgent>) {
    let since = Mux::get().agent_service().event_store().latest_sequence();
    // Every restored agent's transcript is gone through, which takes seconds
    // for many agents, and the main thread serves clients meanwhile.
    let resumes = promise::spawn::spawn_into_new_thread(move || Ok(interrupted_work(agents)));
    spawn_into_main_thread(async move {
        let resumes = match resumes.await {
            Ok(resumes) => resumes,
            Err(err) => return log::error!("could not look for interrupted turns: {err:#}"),
        };
        for (agent, resume_with) in resumes {
            spawn_into_main_thread(async move {
                resume(agent.agent_id, agent.name, since, resume_with).await
            })
            .detach();
        }
    })
    .detach();
}

/// What each agent whose work the restart interrupted is asked to resume.
fn interrupted_work(agents: Vec<RestoredAgent>) -> Vec<(RestoredAgent, Resume)> {
    let mut resumes = Vec::new();
    for agent in agents {
        // A question open at the restart is named whether or not the agent
        // counted as working: agy's turn runs while its question waits.
        let questions = unanswered_questions(&agent.agent_id);
        let task = if !questions.is_empty() {
            log::info!(
                "the restart closed {}'s question to the user unanswered: {}",
                agent.name,
                questions.join(" / ")
            );
            Task::Question
        } else if agent.turn_interrupted {
            Task::Turn
        } else {
            continue;
        };
        let unread = unread_queued_input(&agent.agent_id);
        if !unread.is_empty() {
            log::info!(
                "{} had {} queued message(s) it had not read when the restart stopped it; \
                 they are sent again",
                agent.name,
                unread.len()
            );
        }
        resumes.push((agent, Resume { task, unread }));
    }
    if !resumes.is_empty() {
        log::info!(
            "resuming {}",
            resumes
                .iter()
                .map(|(agent, resume)| format!("{} of {}", resume.what(), agent.name))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    resumes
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

/// Whether the agent took input recorded after event `*cursor`, which then
/// moves past the events read.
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

async fn resume(agent_id: String, name: String, mut cursor: u64, mut resume_with: Resume) {
    let deadline = Instant::now() + RESUME_DEADLINE;
    let mut last = String::new();
    while Instant::now() < deadline {
        smol::Timer::after(RESUME_RETRY).await;
        // The unread messages are owed whatever else the agent was sent.
        if resume_with.task != Task::Unread {
            match took_input_since(&agent_id, &mut cursor).await {
                Ok(true) => {
                    log::info!(
                        "did not resume {} of {name}: it took other input since its restore",
                        resume_with.what()
                    );
                    match resume_with.after_other_input() {
                        Some(unread) => resume_with = unread,
                        None => return,
                    }
                }
                Ok(false) => {}
                Err(err) => {
                    last = format!("could not read the agent's events: {err:#}");
                    continue;
                }
            }
        }
        let what = resume_with.what();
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
            paste: !resume_with.unread.is_empty(),
            return_final: false,
            timeout_ms: 0,
            mode: resume_with.mode(),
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
        "gave up resuming {} of {name} after {} s: {last}",
        resume_with.what(),
        RESUME_DEADLINE.as_secs()
    );
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn unread_messages_follow_the_prompt_in_order() {
        let resume = |task, unread: &[&str]| Resume {
            task,
            unread: unread.iter().map(|text| text.to_string()).collect(),
        };
        assert_eq!(resume(Task::Turn, &[]).prompt(), RESUME_PROMPT);
        assert_eq!(resume(Task::Question, &[]).prompt(), QUESTION_PROMPT);
        for (task, request) in [
            (Task::Turn, RESUME_PROMPT),
            (Task::Question, QUESTION_PROMPT),
            (Task::Unread, RESTARTED),
        ] {
            let prompt = resume(task, &["first\nline", "second\x1b[201~"]).prompt();
            assert!(prompt.starts_with(request));
            assert!(prompt.ends_with("in the order they arrived:\n\nfirst\nline\n\nsecond"));
        }
    }

    #[test]
    fn unread_messages_are_still_sent_after_other_input() {
        for task in [Task::Turn, Task::Question] {
            let none = Resume {
                task,
                unread: Vec::new(),
            };
            assert_eq!(none.mode(), AgentPromptMode::Idle);
            assert_eq!(none.after_other_input(), None);
            let some = Resume {
                task,
                unread: vec!["mine".to_string()],
            };
            let left = some.after_other_input().unwrap();
            assert_eq!((left.task, left.unread.len()), (Task::Unread, 1));
            // It joins the turn that the other input started.
            assert_eq!(left.mode(), AgentPromptMode::Steer);
        }
    }
}
