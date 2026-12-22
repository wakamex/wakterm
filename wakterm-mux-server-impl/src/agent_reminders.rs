//! Delivers due agent reminders by typing them into the agent's pane.

use crate::sessionhandler::admit_agent_prompt;
use mux::agent_admission::{
    incarnation_id, AgentAdmissionStatus, AgentPromptAdmissionRequest, AgentPromptMode,
};
use mux::agent_reminder::AgentReminder;
use mux::Mux;
use promise::spawn::spawn_into_main_thread;
use std::time::Duration;

/// How often the mux looks for due reminders.
const REMINDER_TICK: Duration = Duration::from_secs(5);

/// Starts delivering due reminders for as long as the mux runs.
pub fn start() {
    spawn_into_main_thread(async move {
        loop {
            smol::Timer::after(REMINDER_TICK).await;
            if let Err(err) = deliver_due_reminders().await {
                log::warn!("delivering agent reminders failed: {err:#}");
            }
        }
    })
    .detach();
}

async fn deliver_due_reminders() -> anyhow::Result<()> {
    let due = Mux::get()
        .agent_service()
        .reminder_store()
        .due(chrono::Utc::now())?;
    // Side by side, since an agent can take minutes to take its message.
    for result in futures::future::join_all(due.iter().map(deliver_due_reminder)).await {
        result?;
    }
    Ok(())
}

async fn deliver_due_reminder(reminder: &AgentReminder) -> anyhow::Result<()> {
    let store = Mux::get().agent_service().reminder_store();
    match deliver(reminder).await {
        // The agent's pane belongs to another mux on this host, such as
        // a GUI's own mux, which shares this store and delivers it.
        Ok(false) => {}
        Ok(true) => match reminder.after_delivery(chrono::Utc::now()) {
            Some(next) => {
                store.update(&next)?;
            }
            None => {
                store.cancel(&reminder.id)?;
            }
        },
        // An agent that is busy with a dialog, or not running, gets the
        // reminder on a later attempt.
        Err(err) => {
            let error = format!("{err:#}");
            if reminder.last_error.as_deref() != Some(error.as_str()) {
                log::info!("agent reminder {} not delivered yet: {error}", reminder.id);
                store.update(&AgentReminder {
                    last_error: Some(error),
                    ..reminder.clone()
                })?;
            }
        }
    }
    Ok(())
}

/// Sends the reminder as `wakterm agent send` does. Returns false when the
/// agent has no pane in this mux.
async fn deliver(reminder: &AgentReminder) -> anyhow::Result<bool> {
    let mux = Mux::get();
    let Some(agent) = mux
        .agent_service()
        .list_agents_cached()
        .into_iter()
        .find(|agent| agent.metadata.agent_id == reminder.agent_id)
    else {
        return Ok(false);
    };
    let pane = mux
        .get_pane(agent.pane_id)
        .ok_or_else(|| anyhow::anyhow!("the agent's pane is gone"))?;
    // A GUI mirrors a mux server's panes; the server delivers to those.
    if pane.downcast_ref::<mux::localpane::LocalPane>().is_none() {
        return Ok(false);
    }
    let incarnation_id = incarnation_id(&agent.metadata)
        .ok_or_else(|| anyhow::anyhow!("the agent is not running"))?;
    let receipt = admit_agent_prompt(AgentPromptAdmissionRequest {
        // One request per due time, so that a repeat types nothing twice.
        request_id: format!("reminder {} {}", reminder.id, reminder.due_at.to_rfc3339()),
        agent_id: reminder.agent_id.clone(),
        incarnation_id,
        prompt: reminder.message.clone(),
        paste: true,
        return_final: false,
        timeout_ms: 0,
        mode: AgentPromptMode::Steer,
    })
    .await?;
    match receipt.status {
        AgentAdmissionStatus::Accepted => Ok(true),
        // It may have been typed, so it is not sent again.
        AgentAdmissionStatus::Indeterminate => {
            log::warn!(
                "agent reminder {} may not have arrived: {}",
                reminder.id,
                receipt.detail.unwrap_or_default()
            );
            Ok(true)
        }
        status => anyhow::bail!(receipt.detail.unwrap_or_else(|| format!("{status:?}"))),
    }
}
