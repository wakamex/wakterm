use crate::agent::{
    refresh_runtime_from_harness, AgentHarness, AgentMetadata, AgentRuntimeSnapshot, AgentSnapshot,
    AgentStatus, AgentTransport, AgentTurnState,
};
use crate::agent_request::{AgentRequest, AgentRequestState, AgentRequestStore};
use crate::pane::PaneId;
use crate::Mux;
use anyhow::Context;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub const AGENT_API_SCHEMA: &str = "wakterm.agent-api.v1";
pub const AGENT_API_MAJOR: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentApiCapabilities {
    pub schema: String,
    pub api_major: u32,
    pub capabilities: Vec<String>,
}

impl AgentApiCapabilities {
    pub fn current() -> Self {
        Self {
            schema: AGENT_API_SCHEMA.to_string(),
            api_major: AGENT_API_MAJOR,
            capabilities: vec![
                "catalog.v1".to_string(),
                "prompt_admission.v1".to_string(),
                "agent_send_modes.v1".to_string(),
                "return_request_terminal_stream.v1".to_string(),
                "event_stream.v1".to_string(),
                "approval_control.v1".to_string(),
                "question_form_answers.v1".to_string(),
                "input_accepted_events.v1".to_string(),
                "input_request_ids.v1".to_string(),
                "claude_refusal_menu.v1".to_string(),
                "claude_refusal_menu.discard_draft.v1".to_string(),
                "claude_menu.v1".to_string(),
                "devin_permission.v1".to_string(),
                "muse_permission.v1".to_string(),
                "codex_output_shadow.experimental.v1".to_string(),
            ],
        }
    }

    pub fn runtime(event_stream_live: bool) -> Self {
        let mut capabilities = Self::current();
        if !event_stream_live {
            capabilities
                .capabilities
                .retain(|capability| capability != "event_stream.v1");
        }
        capabilities
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentCatalogEntry {
    pub agent_id: String,
    pub incarnation_id: Option<String>,
    /// Ephemeral mux pane locator for joining a current live route. This is
    /// not a durable agent or process identity.
    pub pane_id: u64,
    pub name: String,
    pub harness: String,
    pub status: String,
    pub turn_state: String,
    pub alive: bool,
    pub observed_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentCatalog {
    pub schema: String,
    pub as_of_event_sequence: u64,
    pub agents: Vec<AgentCatalogEntry>,
}

/// When a message reaches an agent whose turn is running. For an agent
/// waiting for input, every mode starts a turn with the message.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentPromptMode {
    /// The running turn reads the message after its current step.
    #[default]
    Steer,
    /// The message is refused as `busy` while a turn runs.
    Idle,
    /// The running turn is stopped, and the message is read at once.
    Now,
}

impl AgentPromptMode {
    /// Admissions stored before requests had a mode were all idle ones.
    fn before_modes() -> Self {
        Self::Idle
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentPromptAdmissionRequest {
    pub request_id: String,
    pub agent_id: String,
    pub incarnation_id: String,
    pub prompt: String,
    pub paste: bool,
    pub return_final: bool,
    pub timeout_ms: u64,
    pub mode: AgentPromptMode,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentAdmissionStatus {
    Accepted,
    /// A turn is running, or a prompt is being written to the agent.
    Busy,
    /// Something other than a turn keeps the message from the prompt: a
    /// dialog, a question, a startup prompt or text in the input box.
    Blocked,
    /// The agent's harness cannot take the message this way.
    Unsupported,
    Unavailable,
    StaleIncarnation,
    Invalid,
    ObserverFailure,
    InternalFailure,
    Indeterminate,
}

/// An admitted prompt that was refused before any of it was written, with
/// the refusal to report.
#[derive(Debug)]
pub struct PromptNotWritten(pub AgentAdmissionReceipt);

impl std::fmt::Display for PromptNotWritten {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the prompt was not written: {:?}: {}",
            self.0.status,
            self.0.detail.as_deref().unwrap_or("")
        )
    }
}

impl std::error::Error for PromptNotWritten {}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentAdmissionReceipt {
    pub schema: String,
    pub request_id: String,
    pub status: AgentAdmissionStatus,
    pub definitive: bool,
    pub prompt_written: Option<bool>,
    pub agent_id: Option<String>,
    pub incarnation_id: Option<String>,
    pub return_final: bool,
    pub request: Option<AgentRequest>,
    pub detail: Option<String>,
    #[serde(default = "AgentPromptMode::before_modes")]
    pub mode: AgentPromptMode,
    /// Whether a running turn was stopped for the message, which can be
    /// true even when the message was then refused.
    #[serde(default)]
    pub interrupted: bool,
}

impl AgentAdmissionReceipt {
    pub fn accepted(
        request: &AgentPromptAdmissionRequest,
        nested_request: Option<AgentRequest>,
    ) -> Self {
        Self {
            schema: AGENT_API_SCHEMA.to_string(),
            request_id: request.request_id.clone(),
            status: AgentAdmissionStatus::Accepted,
            definitive: true,
            prompt_written: Some(true),
            agent_id: Some(request.agent_id.clone()),
            incarnation_id: Some(request.incarnation_id.clone()),
            return_final: request.return_final,
            request: nested_request,
            detail: None,
            mode: request.mode,
            interrupted: false,
        }
    }

    pub fn rejected(
        request: &AgentPromptAdmissionRequest,
        status: AgentAdmissionStatus,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            schema: AGENT_API_SCHEMA.to_string(),
            request_id: request.request_id.clone(),
            status,
            definitive: true,
            prompt_written: Some(false),
            agent_id: Some(request.agent_id.clone()),
            incarnation_id: Some(request.incarnation_id.clone()),
            return_final: request.return_final,
            request: None,
            detail: Some(detail.into()),
            mode: request.mode,
            interrupted: false,
        }
    }

    pub fn indeterminate(
        request: &AgentPromptAdmissionRequest,
        nested_request: Option<AgentRequest>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            schema: AGENT_API_SCHEMA.to_string(),
            request_id: request.request_id.clone(),
            status: AgentAdmissionStatus::Indeterminate,
            definitive: false,
            prompt_written: None,
            agent_id: Some(request.agent_id.clone()),
            incarnation_id: Some(request.incarnation_id.clone()),
            return_final: request.return_final,
            request: nested_request,
            detail: Some(detail.into()),
            mode: request.mode,
            interrupted: false,
        }
    }
}

/// The outcome of stopping an agent's running turn.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentInterruptStatus {
    /// The turn that was running has ended.
    Interrupted,
    /// No turn was running, and no key was pressed.
    AlreadyIdle,
    /// A dialog has the keyboard, or the agent's screen names no key that
    /// stops the turn. No key was pressed.
    Blocked,
    Unsupported,
    Unavailable,
    StaleIncarnation,
    /// The key was pressed, but the turn was not seen to end.
    Unconfirmed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentInterruptReceipt {
    pub schema: String,
    pub status: AgentInterruptStatus,
    pub agent_id: String,
    pub incarnation_id: String,
    pub detail: Option<String>,
}

#[derive(Clone)]
pub struct AgentAdmissionCandidate {
    pub request: AgentPromptAdmissionRequest,
    pub pane_id: PaneId,
    pub metadata: AgentMetadata,
    pub runtime: AgentRuntimeSnapshot,
    pub input_generation: u64,
    pub event_sequence: u64,
    pub event_stream_live: bool,
}

impl AgentAdmissionCandidate {
    /// Whether the agent was working when it was last observed.
    pub fn working(&self) -> bool {
        working(&self.runtime)
    }

    /// The running turn's id, where the harness gives turns one.
    pub fn turn_id(&self) -> Option<&str> {
        self.runtime
            .observed_turn
            .as_ref()
            .map(|turn| turn.provider_turn_id.as_str())
    }

    pub fn refresh(mut self) -> Self {
        if self.metadata.codex_app_server.is_some() {
            return self;
        }
        let process_matches = self
            .metadata
            .adopted_pid
            .and_then(procinfo::LocalProcessInfo::with_root_pid)
            .is_some_and(|process| {
                crate::agent::exact_harness_process(&self.metadata, &process).is_some()
            });
        if !process_matches {
            self.runtime.alive = false;
            self.runtime.status = AgentStatus::Exited;
            return self;
        }
        let previous = self.runtime.observed_turn.clone();
        self.runtime.pane_reports =
            crate::Mux::get().pane_reports(self.pane_id, self.metadata.adopted_pid);
        refresh_runtime_from_harness(&mut self.runtime, &self.metadata);
        let screen = crate::Mux::get().agent_screen(self.pane_id, &self.runtime);
        if screen != crate::agent::AgentScreen::default() {
            screen.apply(&mut self.runtime, previous.as_ref());
            crate::agent::finalize_runtime_snapshot(&mut self.runtime);
        }
        self
    }

    pub fn proposed_return_request(&self) -> Result<Option<AgentRequest>, AgentAdmissionReceipt> {
        if !self.request.return_final {
            return Ok(None);
        }
        let deadline_at = (self.request.timeout_ms != 0)
            .then(|| Utc::now() + chrono::Duration::milliseconds(self.request.timeout_ms as i64));
        let request = if matches!(self.runtime.transport, AgentTransport::CodexAppServerTui) {
            AgentRequest::new_managed_codex(
                self.request.request_id.clone(),
                &self.metadata,
                self.pane_id,
                &self.runtime,
                self.request.incarnation_id.clone(),
                self.event_sequence,
                self.event_stream_live,
                &self.request.prompt,
                self.request.paste,
                self.request.timeout_ms,
                deadline_at,
            )
        } else {
            AgentRequest::new(
                self.request.request_id.clone(),
                &self.metadata,
                self.pane_id,
                &self.runtime,
                self.request.incarnation_id.clone(),
                self.event_sequence,
                self.event_stream_live,
                &self.request.prompt,
                self.request.paste,
                self.request.timeout_ms,
                deadline_at,
            )
        };
        request.map(Some).map_err(|err| {
            AgentAdmissionReceipt::rejected(
                &self.request,
                AgentAdmissionStatus::ObserverFailure,
                format!("observer could not prepare return-final admission: {err:#}"),
            )
        })
    }
}

pub enum AgentAdmissionCapture {
    Candidate(AgentAdmissionCandidate),
    Rejected(AgentAdmissionReceipt),
}

enum AgentAdmissionTarget {
    Exact(AgentSnapshot),
    Missing,
    Unconfirmed,
    StaleIncarnation,
}

fn resolve_agent_admission_target(
    agents: impl IntoIterator<Item = AgentSnapshot>,
    agent_id: &str,
    requested_incarnation: &str,
) -> AgentAdmissionTarget {
    let mut saw_agent = false;
    let mut saw_confirmed_incarnation = false;

    for agent in agents {
        if !agent.origin.is_registered() || agent.metadata.agent_id != agent_id {
            continue;
        }
        saw_agent = true;
        let Some(current_incarnation) = incarnation_id(&agent.metadata) else {
            continue;
        };
        saw_confirmed_incarnation = true;
        if current_incarnation == requested_incarnation {
            return AgentAdmissionTarget::Exact(agent);
        }
    }

    if saw_confirmed_incarnation {
        AgentAdmissionTarget::StaleIncarnation
    } else if saw_agent {
        AgentAdmissionTarget::Unconfirmed
    } else {
        AgentAdmissionTarget::Missing
    }
}

pub fn incarnation_id(metadata: &AgentMetadata) -> Option<String> {
    if let Some(session) = metadata.codex_app_server.as_ref() {
        return Some(format!(
            "{:x}",
            Sha256::digest(
                format!(
                    "{}\0codex-app-server\0{}\0{}",
                    metadata.agent_id, session.thread_id, session.session_id
                )
                .as_bytes()
            )
        ));
    }
    Some(incarnation_id_from_parts(
        &metadata.agent_id,
        metadata.adopted_pid?,
        metadata.adopted_start_time?,
    ))
}

fn incarnation_id_from_parts(agent_id: &str, pid: u32, process_start_time: u64) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("{agent_id}\0{pid}\0{process_start_time}").as_bytes())
    )
}

pub fn request_matches_admission(
    stored: &AgentRequest,
    request: &AgentPromptAdmissionRequest,
) -> bool {
    stored.matches_submission(
        &request.agent_id,
        &request.prompt,
        request.paste,
        request.timeout_ms,
    ) && if stored.target_incarnation_id.is_empty() {
        incarnation_id_from_parts(
            &stored.target_agent_id,
            stored.target_pid,
            stored.target_process_start_time,
        ) == request.incarnation_id
    } else {
        stored.target_incarnation_id == request.incarnation_id
    }
}

impl Mux {
    pub(crate) fn agent_api_capabilities(&self) -> AgentApiCapabilities {
        AgentApiCapabilities::runtime(self.agent_event_store.is_live())
    }

    pub(crate) fn agent_api_catalog(&self) -> AgentCatalog {
        // This lower-bound cursor is sampled before the live mux snapshot. If
        // an observation commits concurrently, a consumer may replay an
        // already reflected lifecycle change, but it cannot miss that change.
        let as_of_event_sequence = self.agent_event_store.latest_sequence();
        let agents = self
            .list_agents_cached()
            .into_iter()
            .filter(|agent| agent.origin.is_registered())
            .map(catalog_entry)
            .collect();
        AgentCatalog {
            schema: AGENT_API_SCHEMA.to_string(),
            as_of_event_sequence,
            agents,
        }
    }

    pub(crate) fn capture_agent_admission(
        &self,
        request: AgentPromptAdmissionRequest,
    ) -> AgentAdmissionCapture {
        if request.request_id.trim().is_empty() || request.prompt.trim().is_empty() {
            return AgentAdmissionCapture::Rejected(AgentAdmissionReceipt::rejected(
                &request,
                AgentAdmissionStatus::Invalid,
                "request_id and prompt must be non-empty",
            ));
        }
        let target = match resolve_agent_admission_target(
            self.list_agents_cached(),
            &request.agent_id,
            &request.incarnation_id,
        ) {
            AgentAdmissionTarget::Exact(target) => target,
            AgentAdmissionTarget::Missing => {
                return AgentAdmissionCapture::Rejected(AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::Unavailable,
                    "the target agent is not available",
                ));
            }
            AgentAdmissionTarget::Unconfirmed => {
                return AgentAdmissionCapture::Rejected(AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::Unavailable,
                    "the target incarnation is not confirmed",
                ));
            }
            AgentAdmissionTarget::StaleIncarnation => {
                return AgentAdmissionCapture::Rejected(AgentAdmissionReceipt::rejected(
                    &request,
                    AgentAdmissionStatus::StaleIncarnation,
                    "the target incarnation changed",
                ));
            }
        };
        AgentAdmissionCapture::Candidate(AgentAdmissionCandidate {
            request,
            pane_id: target.pane_id,
            metadata: target.metadata.clone(),
            runtime: target.runtime,
            input_generation: self.agent_input_generation(target.pane_id),
            event_sequence: self.agent_event_store.latest_sequence(),
            event_stream_live: self.agent_event_store.is_live(),
        })
    }

    pub(crate) fn validate_agent_admission(
        &self,
        candidate: &AgentAdmissionCandidate,
    ) -> Option<AgentAdmissionReceipt> {
        let request = &candidate.request;
        let Some(metadata) = self.get_agent_metadata_for_pane(candidate.pane_id) else {
            return Some(AgentAdmissionReceipt::rejected(
                request,
                AgentAdmissionStatus::Unavailable,
                "the target agent is no longer available",
            ));
        };
        if metadata.agent_id != request.agent_id
            || incarnation_id(&metadata).as_deref() != Some(request.incarnation_id.as_str())
        {
            return Some(AgentAdmissionReceipt::rejected(
                request,
                AgentAdmissionStatus::StaleIncarnation,
                "the target incarnation changed",
            ));
        }
        if self.agent_input_generation(candidate.pane_id) != candidate.input_generation {
            return Some(AgentAdmissionReceipt::rejected(
                request,
                AgentAdmissionStatus::Blocked,
                format!(
                    "the target received {} input while admission was being observed",
                    self.agent_last_input_kind(candidate.pane_id)
                ),
            ));
        }
        if let Some(receipt) = classify_runtime(request, &candidate.runtime) {
            return Some(receipt);
        }
        let Some(pane) = self.get_pane(candidate.pane_id) else {
            return Some(AgentAdmissionReceipt::rejected(
                request,
                AgentAdmissionStatus::Unavailable,
                "the target pane disappeared",
            ));
        };
        if pane.is_dead() {
            return Some(AgentAdmissionReceipt::rejected(
                request,
                AgentAdmissionStatus::Unavailable,
                "the target pane exited",
            ));
        }
        if metadata.codex_app_server.is_none() {
            let process =
                pane.get_foreground_process_info(crate::pane::CachePolicy::FetchImmediate);
            let foreground = process.as_ref().and_then(|root| {
                crate::agent::registered_harness_process(&candidate.runtime.harness, root)
            });
            if !foreground.is_some_and(|process| {
                metadata.adopted_pid == Some(process.pid)
                    && metadata.adopted_start_time == Some(process.start_time)
                    && !matches!(
                        process.status,
                        procinfo::LocalProcessStatus::Stop
                            | procinfo::LocalProcessStatus::Zombie
                            | procinfo::LocalProcessStatus::Dead
                    )
            }) {
                return Some(AgentAdmissionReceipt::rejected(
                    request,
                    AgentAdmissionStatus::StaleIncarnation,
                    "the exact harness is no longer the pane's foreground input target",
                ));
            }
        }
        if crate::agent::claude_session_record_missing(&metadata) {
            return Some(AgentAdmissionReceipt::rejected(
                request,
                AgentAdmissionStatus::Blocked,
                "Claude has not finished starting, so a startup prompt may have the keyboard",
            ));
        }
        // A draft in the input box would be submitted with the prompt, and
        // a view over the box would take the prompt's Enter as its answer.
        // A draft nobody is typing is set aside before the prompt is written.
        if let crate::AgentInputBox::Blocked(reason) = self.agent_input_box(candidate.pane_id) {
            return Some(AgentAdmissionReceipt::rejected(
                request,
                AgentAdmissionStatus::Blocked,
                reason,
            ));
        }
        if !pane.supports_atomic_prompt_submission() {
            return Some(AgentAdmissionReceipt::rejected(
                request,
                AgentAdmissionStatus::Unsupported,
                "the target pane does not support atomic prompt submission",
            ));
        }
        None
    }

    /// Writes an admitted prompt into its pane after checking the admission
    /// again. A check that fails returns `PromptNotWritten`, since nothing
    /// has been written then; any other error may follow a partial write.
    pub(crate) fn write_admitted_prompt(
        &self,
        candidate: &AgentAdmissionCandidate,
    ) -> anyhow::Result<()> {
        let not_written = |status, detail: String| {
            anyhow::Error::new(PromptNotWritten(AgentAdmissionReceipt::rejected(
                &candidate.request,
                status,
                detail,
            )))
        };
        if let Some(receipt) = self.validate_agent_admission(candidate) {
            return Err(anyhow::Error::new(PromptNotWritten(receipt)));
        }
        if self.agent_input_box(candidate.pane_id) != crate::AgentInputBox::Ready {
            return Err(not_written(
                AgentAdmissionStatus::Blocked,
                "the input box holds a draft that was not set aside".to_string(),
            ));
        }
        let Some(pane) = self.get_pane(candidate.pane_id) else {
            return Err(not_written(
                AgentAdmissionStatus::Unavailable,
                format!("target pane {} disappeared", candidate.pane_id),
            ));
        };
        self.record_agent_input_generation(candidate.pane_id, "prompt");
        // Gemini leaves a bracketed paste unsubmitted.
        let paste = candidate.request.paste && candidate.runtime.harness != AgentHarness::Gemini;
        let written = pane.send_prompt(&candidate.request.prompt, paste);
        // Even a write that failed may have typed part of it.
        self.note_typed_prompt(
            candidate.pane_id,
            &candidate.request.request_id,
            &candidate.request.prompt,
        );
        written
    }

    /// Presses Enter for an admitted prompt that was typed, while the
    /// admitted process is still the target, and records the prompt as the
    /// agent's latest input. A prompt typed and then taken back out of the
    /// input box was never submitted, so the agent stays waiting for input.
    pub(crate) fn submit_admitted_prompt(
        &self,
        candidate: &AgentAdmissionCandidate,
    ) -> anyhow::Result<()> {
        let metadata = self
            .get_agent_metadata_for_pane(candidate.pane_id)
            .context("the target agent is no longer available")?;
        if metadata.agent_id != candidate.request.agent_id
            || incarnation_id(&metadata).as_deref()
                != Some(candidate.request.incarnation_id.as_str())
        {
            anyhow::bail!("the target incarnation changed before the prompt was submitted");
        }
        // A permission prompt that opened since the text was written would
        // take Enter as the user's approval.
        if candidate.runtime.harness == AgentHarness::Devin
            && self
                .get_pane(candidate.pane_id)
                .is_some_and(|pane| self.devin_menu_open(&pane))
        {
            anyhow::bail!(
                "Devin opened a prompt before the message was submitted, so Enter was not pressed"
            );
        }
        if matches!(
            candidate.runtime.harness,
            AgentHarness::Qwen | AgentHarness::Pi
        ) && self
            .get_pane(candidate.pane_id)
            .and_then(|pane| pane.program_status())
            .is_some_and(|status| status.blocked())
        {
            anyhow::bail!(
                "the agent opened a prompt before the message was submitted, so Enter was not \
                 pressed"
            );
        }
        self.note_codex_steer(candidate.pane_id);
        self.note_opencode_send(candidate.pane_id, &candidate.request.prompt);
        self.note_typed_prompt_drawn(candidate.pane_id);
        self.press_own_keys(candidate.pane_id, b"\r")?;
        self.mark_agent_prompt_submitted(candidate.pane_id);
        Ok(())
    }

    /// Presses Enter again for an admitted prompt that the agent left in its
    /// input box. Claude can drop the Enter that follows typed input, for
    /// example while it is still starting, and ignores Enter while it
    /// compacts its conversation, which it does without reporting itself
    /// busy. Returns whether Enter was sent: only while the admitted process
    /// is still the target, nobody else has written to the pane since
    /// `inputs_seen`, its input generation, the agent is idle, and its input
    /// box holds the prompt and nothing else. A draft that was set aside is
    /// back in the box once Claude takes the prompt, and Enter would submit
    /// it. While Grok works, Enter in a box it has just emptied stops the
    /// turn.
    ///
    /// Claude is idle when it reports so. Another agent is when it was idle
    /// as the prompt was written; the caller stops once it records input.
    pub(crate) fn resubmit_admitted_prompt(
        &self,
        candidate: &AgentAdmissionCandidate,
        inputs_seen: u64,
    ) -> anyhow::Result<bool> {
        let Some(metadata) = self.get_agent_metadata_for_pane(candidate.pane_id) else {
            return Ok(false);
        };
        if metadata.agent_id != candidate.request.agent_id
            || incarnation_id(&metadata).as_deref()
                != Some(candidate.request.incarnation_id.as_str())
            || self.agent_input_generation(candidate.pane_id) != inputs_seen
        {
            return Ok(false);
        }
        let idle = if candidate.runtime.harness == AgentHarness::Claude {
            crate::agent::claude_reports_idle(&metadata)
        } else {
            !candidate.working()
        };
        if !idle || !self.typed_prompt_in_box(candidate.pane_id) {
            return Ok(false);
        }
        self.press_own_keys(candidate.pane_id, b"\r")?;
        Ok(true)
    }

    /// Records that an admitted prompt was left in the input box, where it
    /// may still be submitted. An agent that was idle still is.
    pub(crate) fn admitted_prompt_left_unsubmitted(&self, candidate: &AgentAdmissionCandidate) {
        if !candidate.working() {
            self.unmark_agent_prompt_submitted(candidate.pane_id, &candidate.runtime);
        }
    }

    /// Records that an admitted prompt was taken back out of the input box
    /// before the agent took it, which leaves the agent as it was.
    pub(crate) fn admitted_prompt_taken_back(&self, candidate: &AgentAdmissionCandidate) {
        if let Err(err) = self
            .agent_event_store
            .forget_pending_input(&candidate.request.request_id)
        {
            log::warn!(
                "forgetting the input of prompt {}: {err:#}",
                candidate.request.request_id
            );
        }
        self.unmark_agent_prompt_submitted(candidate.pane_id, &candidate.runtime);
    }

    pub(crate) fn agent_request_store(&self) -> AgentRequestStore {
        self.agent_request_store.clone()
    }

    pub(crate) fn agent_admission_store(&self) -> AgentAdmissionStore {
        self.agent_admission_store.clone()
    }
}

fn working(runtime: &AgentRuntimeSnapshot) -> bool {
    matches!(runtime.turn_state, AgentTurnState::WaitingOnAgent)
        || (matches!(runtime.turn_state, AgentTurnState::Unknown)
            && matches!(runtime.status, AgentStatus::Busy))
}

/// Whether a message submitted during a turn of this harness is read by that
/// turn after its current step, as each of these did when tested live, or for
/// Qwen Code and Pi, as their sources say. agy
/// does once its send-now key is pressed for the message it holds. Gemini
/// CLI holds the message until the turn ends, Grok does unless its user set it
/// to steer, and the others are untested.
pub fn steers_running_turn(harness: &AgentHarness) -> bool {
    matches!(
        harness,
        AgentHarness::Claude
            | AgentHarness::Codex
            | AgentHarness::Agy
            | AgentHarness::Devin
            | AgentHarness::Muse
            | AgentHarness::Opencode
            | AgentHarness::Qwen
            | AgentHarness::Pi
    )
}

fn classify_runtime(
    request: &AgentPromptAdmissionRequest,
    runtime: &AgentRuntimeSnapshot,
) -> Option<AgentAdmissionReceipt> {
    if !runtime.alive || matches!(runtime.status, AgentStatus::Exited) {
        return Some(AgentAdmissionReceipt::rejected(
            request,
            AgentAdmissionStatus::Unavailable,
            "the target agent is not alive",
        ));
    }
    // A managed active-turn boundary is sufficient to reject idle admission
    // as busy, even when an observer error makes the derived status Errored.
    // Callers may then use their explicit steering path; no prompt is written.
    if request.mode == AgentPromptMode::Idle
        && matches!(runtime.harness, AgentHarness::Codex)
        && matches!(runtime.transport, AgentTransport::CodexAppServerTui)
        && matches!(runtime.turn_state, AgentTurnState::WaitingOnAgent)
    {
        return Some(AgentAdmissionReceipt::rejected(
            request,
            AgentAdmissionStatus::Busy,
            "the target has an active managed Codex turn",
        ));
    }
    if let Some(error) = runtime.observer_error.as_deref() {
        return Some(AgentAdmissionReceipt::rejected(
            request,
            AgentAdmissionStatus::ObserverFailure,
            format!("the target observer failed: {error}"),
        ));
    }
    // Typed input would go to a dialog or shell rather than the prompt.
    if let Some(reason) = crate::agent::input_blocked_reason(runtime) {
        return Some(AgentAdmissionReceipt::rejected(
            request,
            AgentAdmissionStatus::Blocked,
            reason,
        ));
    }
    if working(runtime) && request.mode != AgentPromptMode::Idle {
        let refusal = match request.mode {
            AgentPromptMode::Steer if !steers_running_turn(&runtime.harness) => {
                "holds a message sent during a turn until the turn ends, or is untested; \
                 use the mode idle or now"
            }
            AgentPromptMode::Now if crate::agent::stop_hint(&runtime.harness).is_none() => {
                "has no known way to stop a turn; use the mode idle"
            }
            _ => return None,
        };
        return Some(AgentAdmissionReceipt::rejected(
            request,
            AgentAdmissionStatus::Unsupported,
            format!("{} {refusal}", runtime.harness.name()),
        ));
    }
    if !matches!(runtime.turn_state, AgentTurnState::WaitingOnUser) {
        return Some(AgentAdmissionReceipt::rejected(
            request,
            if matches!(runtime.turn_state, AgentTurnState::WaitingOnAgent)
                || matches!(runtime.status, AgentStatus::Busy)
            {
                AgentAdmissionStatus::Busy
            } else {
                AgentAdmissionStatus::Unavailable
            },
            "the target is not authoritatively idle",
        ));
    }
    if request.return_final
        && !matches!(
            runtime.harness,
            AgentHarness::Codex | AgentHarness::Claude | AgentHarness::Agy
        )
    {
        return Some(AgentAdmissionReceipt::rejected(
            request,
            AgentAdmissionStatus::Unsupported,
            "return-final admission currently supports only Codex, Claude, and agy",
        ));
    }
    None
}

/// The environment value that identified a calling agent.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentCallerSource {
    /// `WAKTERM_PANE`, inherited by a pane's shell and PTY harness tools.
    WaktermPane,
    /// `CODEX_THREAD_ID`, set for tool commands of a managed Codex thread,
    /// which run in the shared app-server rather than in the pane.
    CodexThread,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentCaller {
    pub schema: String,
    pub resolved_by: AgentCallerSource,
    pub agent: AgentCatalogEntry,
    /// The tab the agent's pane is in, or null when the pane is in no tab.
    pub tab: Option<AgentCallerTab>,
}

/// The tab a calling agent's pane is in. The tab keeps its id and title
/// when its agent is replaced, so it outlives the agent that read it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentCallerTab {
    pub tab_id: u64,
    pub window_id: u64,
    /// The tab's effective title, which `wakterm cli list` reports as
    /// `effective_title`: its explicit title, else one derived from its
    /// agents' folder.
    pub title: String,
}

/// Identifies the live registered agent a command runs for, from the
/// command's `WAKTERM_PANE` and `CODEX_THREAD_ID`. A Codex thread decides:
/// Codex runs a tool's commands in its app-server, which other Codex
/// windows can share, so their `WAKTERM_PANE` is the pane that started that
/// server, whichever window's thread they run for. The thread names the
/// agent whose session it is, managed or followed through its rollout, and
/// one no live agent shows, or several do, is refused rather than credited
/// to the pane. Without a thread, the pane names the agent.
pub fn resolve_agent_caller(
    agents: Vec<AgentSnapshot>,
    wakterm_pane: Option<PaneId>,
    codex_thread_id: Option<&str>,
) -> anyhow::Result<AgentCaller> {
    let agents = agents
        .into_iter()
        .filter(|agent| agent.origin.is_registered() && agent.runtime.alive)
        .collect::<Vec<_>>();
    let (agent, resolved_by) = match (codex_thread_id, wakterm_pane) {
        (Some(thread_id), _) => {
            let thread_agents = agents
                .iter()
                .filter(|agent| codex_thread_of(agent).as_deref() == Some(thread_id))
                .collect::<Vec<_>>();
            match thread_agents.as_slice() {
                [agent] => (*agent, AgentCallerSource::CodexThread),
                [] => anyhow::bail!("Codex thread {thread_id} is not the session of a live agent"),
                _ => anyhow::bail!(
                    "Codex thread {thread_id} is the session of {} live agents",
                    thread_agents.len()
                ),
            }
        }
        (None, Some(pane_id)) => (
            agents
                .iter()
                .find(|agent| agent.pane_id == pane_id)
                .with_context(|| format!("pane {pane_id} has no live registered agent"))?,
            AgentCallerSource::WaktermPane,
        ),
        (None, None) => {
            anyhow::bail!("neither WAKTERM_PANE nor CODEX_THREAD_ID identifies the caller")
        }
    };
    Ok(AgentCaller {
        schema: AGENT_API_SCHEMA.to_string(),
        resolved_by,
        agent: catalog_entry(agent.clone()),
        tab: None,
    })
}

/// The Codex thread an agent's session is: its managed thread, else the
/// thread its followed rollout, `rollout-<time>-<thread>.jsonl`, records.
fn codex_thread_of(agent: &AgentSnapshot) -> Option<String> {
    if let Some(session) = agent.metadata.codex_app_server.as_ref() {
        return Some(session.thread_id.clone());
    }
    if agent.runtime.harness != crate::agent::AgentHarness::Codex {
        return None;
    }
    let stem = std::path::Path::new(agent.runtime.session_path.as_deref()?)
        .file_stem()?
        .to_str()?;
    let thread = stem.get(stem.len().checked_sub(36)?..)?;
    uuid::Uuid::parse_str(thread).ok()?;
    Some(thread.to_string())
}

fn catalog_entry(agent: AgentSnapshot) -> AgentCatalogEntry {
    AgentCatalogEntry {
        agent_id: agent.metadata.agent_id.clone(),
        incarnation_id: incarnation_id(&agent.metadata),
        pane_id: agent.pane_id as u64,
        name: agent.metadata.name.clone(),
        harness: harness_name(&agent.runtime.harness).to_string(),
        status: status_name(&agent.runtime.status).to_string(),
        turn_state: turn_state_name(&agent.runtime.turn_state).to_string(),
        alive: agent.runtime.alive,
        observed_at: agent.runtime.observed_at,
    }
}

fn harness_name(harness: &AgentHarness) -> &'static str {
    harness.name()
}

fn status_name(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Starting => "starting",
        AgentStatus::Busy => "busy",
        AgentStatus::Idle => "idle",
        AgentStatus::Errored => "errored",
        AgentStatus::Exited => "exited",
    }
}

fn turn_state_name(state: &AgentTurnState) -> &'static str {
    match state {
        AgentTurnState::Unknown => "unknown",
        AgentTurnState::WaitingOnAgent => "waiting_on_agent",
        AgentTurnState::WaitingOnUser => "waiting_on_user",
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredOneWayAdmission {
    fingerprint: String,
    state: StoredAdmissionState,
    receipt: AgentAdmissionReceipt,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum StoredAdmissionState {
    Prepared,
    Accepted,
    Indeterminate,
}

pub enum OneWayAdmissionClaim {
    New,
    Existing(AgentAdmissionReceipt),
    Conflict,
}

#[derive(Clone)]
pub struct AgentAdmissionStore {
    path: PathBuf,
}

impl AgentAdmissionStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    #[track_caller]
    fn connect(&self) -> anyhow::Result<crate::main_thread_blocking::Timed<Connection>> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&self.path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS agent_prompt_admission (
                 request_id TEXT PRIMARY KEY,
                 fingerprint TEXT NOT NULL,
                 record_json TEXT NOT NULL
             );",
        )?;
        Ok(crate::main_thread_blocking::timed(
            "using the agent admission database",
            conn,
        ))
    }

    pub fn claim(
        &self,
        request: &AgentPromptAdmissionRequest,
    ) -> anyhow::Result<OneWayAdmissionClaim> {
        let conn = self.connect()?;
        let fingerprint = admission_fingerprint(request);
        let stored = StoredOneWayAdmission {
            fingerprint: fingerprint.clone(),
            state: StoredAdmissionState::Prepared,
            receipt: AgentAdmissionReceipt::indeterminate(
                request,
                None,
                "prompt admission is prepared but not complete",
            ),
        };
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO agent_prompt_admission(request_id, fingerprint, record_json)
             VALUES (?1, ?2, ?3)",
            params![
                request.request_id,
                fingerprint,
                serde_json::to_string(&stored)?
            ],
        )?;
        if inserted == 1 {
            return Ok(OneWayAdmissionClaim::New);
        }
        let existing = conn
            .query_row(
                "SELECT fingerprint, record_json FROM agent_prompt_admission WHERE request_id = ?1",
                params![request.request_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((stored_fingerprint, json)) = existing {
            if stored_fingerprint != fingerprint {
                return Ok(OneWayAdmissionClaim::Conflict);
            }
            let mut stored: StoredOneWayAdmission = serde_json::from_str(&json)?;
            if matches!(stored.state, StoredAdmissionState::Prepared) {
                stored.state = StoredAdmissionState::Indeterminate;
                stored.receipt = AgentAdmissionReceipt::indeterminate(
                    request,
                    None,
                    "a prior admission attempt did not durably record whether prompt delivery occurred",
                );
                conn.execute(
                    "UPDATE agent_prompt_admission SET record_json = ?2 WHERE request_id = ?1",
                    params![request.request_id, serde_json::to_string(&stored)?],
                )?;
            }
            return Ok(OneWayAdmissionClaim::Existing(stored.receipt));
        }
        anyhow::bail!(
            "admission request id {} disappeared during registration",
            request.request_id
        )
    }

    pub fn finish(&self, receipt: &AgentAdmissionReceipt) -> anyhow::Result<()> {
        let conn = self.connect()?;
        let state = if matches!(receipt.status, AgentAdmissionStatus::Accepted) {
            StoredAdmissionState::Accepted
        } else {
            StoredAdmissionState::Indeterminate
        };
        let fingerprint: String = conn.query_row(
            "SELECT fingerprint FROM agent_prompt_admission WHERE request_id = ?1",
            params![receipt.request_id],
            |row| row.get(0),
        )?;
        let stored = StoredOneWayAdmission {
            fingerprint,
            state,
            receipt: receipt.clone(),
        };
        conn.execute(
            "UPDATE agent_prompt_admission SET record_json = ?2 WHERE request_id = ?1",
            params![receipt.request_id, serde_json::to_string(&stored)?],
        )?;
        Ok(())
    }

    pub fn release_unwritten(&self, request_id: &str) -> anyhow::Result<()> {
        let conn = self.connect()?;
        let record = conn
            .query_row(
                "SELECT record_json FROM agent_prompt_admission WHERE request_id = ?1",
                params![request_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(record) = record {
            let stored: StoredOneWayAdmission = serde_json::from_str(&record)?;
            if matches!(stored.state, StoredAdmissionState::Prepared) {
                conn.execute(
                    "DELETE FROM agent_prompt_admission WHERE request_id = ?1 AND record_json = ?2",
                    params![request_id, record],
                )?;
            }
        }
        Ok(())
    }
}

fn admission_fingerprint(request: &AgentPromptAdmissionRequest) -> String {
    let mut digest = Sha256::new();
    digest.update(AGENT_API_SCHEMA.as_bytes());
    digest.update([0]);
    digest.update(request.agent_id.as_bytes());
    digest.update([0]);
    digest.update(request.incarnation_id.as_bytes());
    digest.update([0]);
    digest.update(request.prompt.as_bytes());
    digest.update([request.paste as u8, request.return_final as u8]);
    digest.update(request.timeout_ms.to_le_bytes());
    // An idle request keeps the fingerprint requests had before modes.
    match request.mode {
        AgentPromptMode::Idle => {}
        AgentPromptMode::Steer => digest.update(b"steer"),
        AgentPromptMode::Now => digest.update(b"now"),
    }
    format!("{:x}", digest.finalize())
}

/// The request IDs this server process is admitting. A repeated admission
/// of an ID still being admitted, such as a client's retry after its own
/// deadline passed, waits for the first attempt instead of finding its claim
/// unfinished and calling the outcome indeterminate. A claim left unfinished
/// by an earlier server process has no entry here.
static IN_FLIGHT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// The admission of one request ID in this process, held until dropped.
pub struct AdmissionInFlight(String);

impl AdmissionInFlight {
    /// Starts admitting `request_id`, or None while another admission of it
    /// runs in this process.
    pub fn enter(request_id: &str) -> Option<Self> {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(request_id.to_string())
            .then(|| Self(request_id.to_string()))
    }
}

impl Drop for AdmissionInFlight {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.0);
    }
}

pub fn reconcile_written_request_after_failure(
    mut request: AgentRequest,
    detail: &str,
) -> AgentRequest {
    request.finish(AgentRequestState::Indeterminate, Utc::now(), detail);
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::HashSet;
    use tempfile::tempdir;

    fn request(id: &str, prompt: &str) -> AgentPromptAdmissionRequest {
        AgentPromptAdmissionRequest {
            request_id: id.to_string(),
            agent_id: "agent-1".to_string(),
            incarnation_id: "incarnation-1".to_string(),
            prompt: prompt.to_string(),
            paste: true,
            return_final: false,
            timeout_ms: 0,
            mode: AgentPromptMode::Idle,
        }
    }

    fn metadata() -> AgentMetadata {
        AgentMetadata {
            agent_id: "agent-1".to_string(),
            name: "target".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/code/target".to_string(),
            adopted_pid: Some(10),
            adopted_start_time: Some(20),
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        }
    }

    fn runtime() -> AgentRuntimeSnapshot {
        let metadata = metadata();
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.alive = true;
        runtime.status = AgentStatus::Idle;
        runtime.turn_state = AgentTurnState::WaitingOnUser;
        runtime
    }

    fn snapshot(metadata: AgentMetadata, pane_id: PaneId) -> AgentSnapshot {
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.alive = true;
        AgentSnapshot {
            metadata,
            runtime,
            pane_id,
            tab_id: pane_id,
            window_id: 1,
            workspace: "default".to_string(),
            domain_id: 0,
            origin: crate::agent::AgentOrigin::Adopted,
            detection_source: None,
            needs_attention: false,
        }
    }

    fn managed_codex(
        agent_id: &str,
        name: &str,
        thread_id: &str,
        pane_id: PaneId,
    ) -> AgentSnapshot {
        let mut metadata = metadata();
        metadata.agent_id = agent_id.to_string();
        metadata.name = name.to_string();
        metadata.adopted_pid = None;
        metadata.adopted_start_time = None;
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: thread_id.to_string(),
            session_id: thread_id.to_string(),
            executable: "codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec![],
        });
        let mut agent = snapshot(metadata, pane_id);
        agent.origin = crate::agent::AgentOrigin::Managed;
        agent.runtime.transport = crate::agent::AgentTransport::CodexAppServerTui;
        agent
    }

    fn observed(agent_id: &str, name: &str, pane_id: PaneId) -> AgentSnapshot {
        let mut metadata = metadata();
        metadata.agent_id = agent_id.to_string();
        metadata.name = name.to_string();
        snapshot(metadata, pane_id)
    }

    #[test]
    fn a_request_id_is_admitted_by_one_attempt_at_a_time() {
        let first = AdmissionInFlight::enter("req-in-flight").unwrap();
        assert!(AdmissionInFlight::enter("req-in-flight").is_none());
        assert!(AdmissionInFlight::enter("req-other").is_some());
        drop(first);
        assert!(AdmissionInFlight::enter("req-in-flight").is_some());
    }

    #[test]
    fn a_claim_released_without_writing_is_claimed_anew() {
        let temp = tempfile::TempDir::new().unwrap();
        let store = AgentAdmissionStore::new(temp.path().join("admission.sqlite3"));
        let request = AgentPromptAdmissionRequest {
            request_id: "req-released".to_string(),
            agent_id: "agent".to_string(),
            incarnation_id: "incarnation".to_string(),
            prompt: "hello".to_string(),
            paste: false,
            return_final: false,
            timeout_ms: 0,
            mode: AgentPromptMode::Idle,
        };
        assert!(matches!(
            store.claim(&request).unwrap(),
            OneWayAdmissionClaim::New
        ));
        store.release_unwritten(&request.request_id).unwrap();
        assert!(matches!(
            store.claim(&request).unwrap(),
            OneWayAdmissionClaim::New
        ));
        let accepted = AgentAdmissionReceipt::accepted(&request, None);
        store.finish(&accepted).unwrap();
        match store.claim(&request).unwrap() {
            OneWayAdmissionClaim::Existing(receipt) => assert_eq!(receipt, accepted),
            _ => panic!("a finished admission is returned, not claimed again"),
        }
    }

    #[test]
    fn admission_does_not_type_into_a_blocked_prompt() {
        for (phase, detail) in [(
            "waiting for dialog open",
            "the target is waiting for dialog open",
        )] {
            let mut runtime = runtime();
            runtime.turn_phase = Some(phase.to_string());
            let receipt = classify_runtime(&request("blocked", "work"), &runtime).unwrap();
            assert_eq!(receipt.status, AgentAdmissionStatus::Blocked);
            assert_eq!(receipt.prompt_written, Some(false));
            assert_eq!(receipt.detail.as_deref(), Some(detail));
        }
        assert!(classify_runtime(&request("idle", "work"), &runtime()).is_none());
    }

    #[test]
    fn a_mode_means_the_same_on_every_harness_or_is_refused() {
        let status = |harness: AgentHarness, turn_state: AgentTurnState, mode| {
            let mut runtime = runtime();
            runtime.harness = harness;
            runtime.turn_state = turn_state;
            let mut request = request("mode", "work");
            request.mode = mode;
            classify_runtime(&request, &runtime).map(|receipt| {
                assert_eq!(receipt.prompt_written, Some(false));
                receipt.status
            })
        };
        use AgentPromptMode::{Idle, Now, Steer};
        for harness in [
            AgentHarness::Claude,
            AgentHarness::Codex,
            AgentHarness::Agy,
            AgentHarness::Devin,
            AgentHarness::Muse,
            AgentHarness::Opencode,
            AgentHarness::Gemini,
            AgentHarness::Grok,
            AgentHarness::Qwen,
            AgentHarness::Pi,
            AgentHarness::Zcode,
        ] {
            for mode in [Steer, Idle, Now] {
                let idle = status(harness.clone(), AgentTurnState::WaitingOnUser, mode);
                assert_eq!(idle, None, "{harness:?} {mode:?}");
            }
            assert_eq!(
                status(harness.clone(), AgentTurnState::WaitingOnAgent, Idle),
                Some(AgentAdmissionStatus::Busy)
            );
            let working = |mode| status(harness.clone(), AgentTurnState::WaitingOnAgent, mode);
            let unsupported = Some(AgentAdmissionStatus::Unsupported);
            let (steer, now) = match harness {
                AgentHarness::Gemini | AgentHarness::Grok => (unsupported, None),
                AgentHarness::Zcode => (unsupported.clone(), unsupported),
                _ => (None, None),
            };
            assert_eq!(working(Steer), steer, "{harness:?}");
            assert_eq!(working(Now), now, "{harness:?}");
        }
    }

    #[test]
    fn a_request_id_names_one_mode_and_old_receipts_still_read() {
        let mut steer = request("same", "work");
        let idle = admission_fingerprint(&steer);
        steer.mode = AgentPromptMode::Steer;
        assert_ne!(admission_fingerprint(&steer), idle);
        let mut stored =
            serde_json::to_value(AgentAdmissionReceipt::accepted(&steer, None)).unwrap();
        let fields = stored.as_object_mut().unwrap();
        fields.remove("mode");
        fields.remove("interrupted");
        let read: AgentAdmissionReceipt = serde_json::from_value(stored).unwrap();
        assert_eq!(read.mode, AgentPromptMode::Idle);
        assert!(!read.interrupted);
    }

    #[test]
    fn caller_resolution_finds_a_managed_codex_thread_among_shared_app_server_threads() {
        // Many managed threads share one app-server, whose tool commands carry
        // only CODEX_THREAD_ID.
        let agents = vec![
            managed_codex("panetone", "panetone_codex", "thread-17", 17),
            managed_codex("wakterm", "wakterm_codex", "thread-8", 8),
            observed("claude", "pacman_claude", 39),
        ];

        let caller = resolve_agent_caller(agents.clone(), None, Some("thread-17")).unwrap();
        assert_eq!(caller.schema, AGENT_API_SCHEMA);
        assert_eq!(caller.resolved_by, AgentCallerSource::CodexThread);
        assert_eq!(caller.agent.agent_id, "panetone");
        assert_eq!(caller.agent.pane_id, 17);
        assert_eq!(
            caller.agent.incarnation_id,
            incarnation_id(&agents[0].metadata)
        );

        let caller = resolve_agent_caller(agents.clone(), None, Some("thread-8")).unwrap();
        assert_eq!(caller.agent.agent_id, "wakterm");

        let error = resolve_agent_caller(agents, None, Some("thread-unknown")).unwrap_err();
        assert!(error
            .to_string()
            .contains("not the session of a live agent"));
    }

    #[test]
    fn a_codex_thread_names_its_agent_whatever_pane_its_app_server_started_in() {
        // Two Codex windows share the app-server the first one started, so
        // every tool command carries the first window's pane.
        let followed = |agent_id: &str, name: &str, thread: &str, pane_id: PaneId| {
            let mut agent = observed(agent_id, name, pane_id);
            agent.runtime.harness = crate::agent::AgentHarness::Codex;
            agent.runtime.session_path = Some(format!(
                "/home/u/.codex/sessions/2026/12/13/rollout-2026-12-13T20-56-57-{thread}.jsonl"
            ));
            agent
        };
        let hegic = "01a26f00-0000-7000-8000-000000000148";
        let qmath = "01a27244-7044-7823-86ef-6b09929cf664";
        let agents = vec![
            followed("hegic", "hegic_incident_codex", hegic, 148),
            followed("qmath", "qmath_codex", qmath, 156),
        ];
        let caller = resolve_agent_caller(agents.clone(), Some(148), Some(qmath)).unwrap();
        assert_eq!(caller.resolved_by, AgentCallerSource::CodexThread);
        assert_eq!(caller.agent.agent_id, "qmath");
        let caller = resolve_agent_caller(agents.clone(), Some(148), Some(hegic)).unwrap();
        assert_eq!(caller.agent.agent_id, "hegic");
        // A thread no agent's session is, such as a new chat Wakterm has not
        // seen saved, is refused rather than credited to the pane.
        let error = resolve_agent_caller(
            agents,
            Some(148),
            Some("01a27244-ffff-7000-8000-00000000ffff"),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("not the session of a live agent"));
    }

    #[test]
    fn caller_resolution_uses_the_pane_for_pty_harness_tools() {
        let agents = vec![
            managed_codex("panetone", "panetone_codex", "thread-17", 17),
            observed("claude", "pacman_claude", 39),
        ];

        let caller = resolve_agent_caller(agents.clone(), Some(39), None).unwrap();
        assert_eq!(caller.resolved_by, AgentCallerSource::WaktermPane);
        assert_eq!(caller.agent.agent_id, "claude");

        let caller = resolve_agent_caller(agents.clone(), Some(17), Some("thread-17")).unwrap();
        assert_eq!(caller.resolved_by, AgentCallerSource::CodexThread);
        assert_eq!(caller.agent.agent_id, "panetone");

        let error = resolve_agent_caller(agents, Some(5), None).unwrap_err();
        assert!(error
            .to_string()
            .contains("pane 5 has no live registered agent"));
    }

    #[test]
    fn caller_resolution_fails_rather_than_guess() {
        let agents = vec![
            managed_codex("panetone", "panetone_codex", "thread-17", 17),
            managed_codex("copy", "copy_codex", "thread-17", 18),
            observed("claude", "pacman_claude", 39),
        ];

        let error = resolve_agent_caller(agents.clone(), None, Some("thread-17")).unwrap_err();
        assert!(error.to_string().contains("session of 2 live agents"));

        let error = resolve_agent_caller(agents.clone(), Some(39), Some("thread-17")).unwrap_err();
        assert!(error.to_string().contains("session of 2 live agents"));

        let error = resolve_agent_caller(agents, None, None).unwrap_err();
        assert!(error
            .to_string()
            .contains("neither WAKTERM_PANE nor CODEX_THREAD_ID"));

        // Exited and merely detected agents are not callers.
        let mut exited = managed_codex("exited", "exited_codex", "thread-dead", 21);
        exited.runtime.alive = false;
        let mut detected = observed("detected-pane-22", "detected", 22);
        detected.origin = crate::agent::AgentOrigin::Detected;
        assert!(resolve_agent_caller(vec![exited], None, Some("thread-dead")).is_err());
        assert!(resolve_agent_caller(vec![detected], Some(22), None).is_err());
    }

    #[test]
    fn managed_codex_incarnation_uses_provider_identity_without_a_pid() {
        let mut metadata = metadata();
        metadata.adopted_pid = None;
        metadata.adopted_start_time = None;
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-managed".to_string(),
            session_id: "session-managed".to_string(),
            executable: "codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec![],
        });
        let incarnation = incarnation_id(&metadata).expect("managed provider incarnation");

        metadata.adopted_pid = Some(42);
        metadata.adopted_start_time = Some(84);
        assert_eq!(
            incarnation_id(&metadata).as_deref(),
            Some(incarnation.as_str())
        );
        metadata.adopted_pid = None;
        metadata.adopted_start_time = None;

        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.transport = crate::agent::AgentTransport::CodexAppServerTui;
        runtime.alive = true;
        let candidate = AgentAdmissionCandidate {
            request: request("request-managed", "work"),
            pane_id: 7,
            metadata,
            runtime,
            input_generation: 0,
            event_sequence: 0,
            event_stream_live: true,
        }
        .refresh();
        assert!(candidate.runtime.alive);
    }

    #[test]
    fn managed_codex_can_prepare_return_final_from_durable_event_head() {
        let mut metadata = metadata();
        metadata.adopted_pid = None;
        metadata.adopted_start_time = None;
        metadata.codex_app_server = Some(crate::agent::CodexAppServerSession {
            thread_id: "thread-managed".to_string(),
            session_id: "session-managed".to_string(),
            executable: "codex".to_string(),
            version: "codex-cli test".to_string(),
            tui_args: vec![],
        });
        let incarnation = incarnation_id(&metadata).unwrap();
        let mut request = request("request-managed-return", "work");
        request.incarnation_id = incarnation.clone();
        request.return_final = true;
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.transport = AgentTransport::CodexAppServerTui;
        runtime.status = AgentStatus::Idle;
        runtime.turn_state = AgentTurnState::WaitingOnUser;
        runtime.alive = true;
        let candidate = AgentAdmissionCandidate {
            request,
            pane_id: 7,
            metadata,
            runtime,
            input_generation: 0,
            event_sequence: 42,
            event_stream_live: true,
        };

        let nested = candidate
            .proposed_return_request()
            .expect("managed return-final baseline")
            .expect("return-final request");
        assert_eq!(
            nested.correlation,
            crate::agent_request::AgentRequestCorrelation::CodexAppServerEvents
        );
        assert_eq!(nested.target_incarnation_id, incarnation);
        assert_eq!(nested.baseline_cursor, 42);
        assert_eq!(nested.reconciled_event_sequence, 42);
        assert!(request_matches_admission(&nested, &candidate.request));
    }

    #[test]
    fn active_managed_codex_observer_error_is_busy_without_prompt_write() {
        let request = request("request-steer", "work");
        let mut runtime = runtime();
        runtime.harness = AgentHarness::Codex;
        runtime.transport = AgentTransport::CodexAppServerTui;
        runtime.turn_state = AgentTurnState::WaitingOnAgent;
        runtime.status = AgentStatus::Errored;
        runtime.observer_error = Some("Codex app-server error".to_string());
        let receipt = classify_runtime(&request, &runtime).unwrap();
        assert_eq!(receipt.status, AgentAdmissionStatus::Busy);
        assert!(receipt.definitive);
        assert_eq!(receipt.prompt_written, Some(false));

        runtime.turn_state = AgentTurnState::WaitingOnUser;
        assert_eq!(
            classify_runtime(&request, &runtime).unwrap().status,
            AgentAdmissionStatus::ObserverFailure
        );
        runtime.turn_state = AgentTurnState::Unknown;
        runtime.status = AgentStatus::Busy;
        assert_eq!(
            classify_runtime(&request, &runtime).unwrap().status,
            AgentAdmissionStatus::ObserverFailure
        );
        runtime.turn_state = AgentTurnState::WaitingOnAgent;
        runtime.transport = AgentTransport::ObservedPty;
        assert_eq!(
            classify_runtime(&request, &runtime).unwrap().status,
            AgentAdmissionStatus::ObserverFailure
        );
        runtime.transport = AgentTransport::CodexAppServerTui;
        runtime.alive = false;
        assert_eq!(
            classify_runtime(&request, &runtime).unwrap().status,
            AgentAdmissionStatus::Unavailable
        );
        runtime.alive = true;
        runtime.status = AgentStatus::Exited;
        assert_eq!(
            classify_runtime(&request, &runtime).unwrap().status,
            AgentAdmissionStatus::Unavailable
        );
    }

    #[test]
    fn busy_is_definitive_only_before_prompt_write() {
        let request = request("request-1", "work");
        let mut runtime = runtime();
        runtime.status = AgentStatus::Busy;
        runtime.turn_state = AgentTurnState::WaitingOnAgent;
        let receipt = classify_runtime(&request, &runtime).unwrap();
        assert!(receipt.definitive);
        assert_eq!(receipt.prompt_written, Some(false));
        assert_eq!(receipt.status, AgentAdmissionStatus::Busy);
    }

    #[test]
    fn missing_exact_agent_is_definitively_unavailable_without_prompt_write() {
        let mux = Mux::new(None);
        let request = request("request-missing", "work");
        let AgentAdmissionCapture::Rejected(receipt) = mux.capture_agent_admission(request) else {
            panic!("expected unavailable admission receipt");
        };
        assert_eq!(receipt.status, AgentAdmissionStatus::Unavailable);
        assert!(receipt.definitive);
        assert_eq!(receipt.prompt_written, Some(false));
    }

    #[test]
    fn duplicate_agent_ids_resolve_the_exact_advertised_incarnation() {
        let mut first = metadata();
        first.adopted_pid = Some(10);
        first.adopted_start_time = Some(20);
        let mut second = metadata();
        second.name = "second".to_string();
        second.adopted_pid = Some(30);
        second.adopted_start_time = Some(40);
        let requested_incarnation = incarnation_id(&second).unwrap();

        let target = resolve_agent_admission_target(
            vec![snapshot(first, 21), snapshot(second, 24)],
            "agent-1",
            &requested_incarnation,
        );

        let AgentAdmissionTarget::Exact(target) = target else {
            panic!("expected exact duplicate-id incarnation match");
        };
        assert_eq!(target.pane_id, 24);
    }

    #[test]
    fn return_final_without_the_event_stream_is_definitive_observer_failure_without_prompt_write() {
        let mut request = request("request-no-events", "work");
        request.return_final = true;
        let mut runtime = runtime();
        runtime.transport = crate::agent::AgentTransport::ObservedPty;
        runtime.session_path = Some("/tmp/codex-session.jsonl".to_string());
        let candidate = AgentAdmissionCandidate {
            request,
            pane_id: 7,
            metadata: metadata(),
            runtime,
            input_generation: 0,
            event_sequence: 0,
            event_stream_live: false,
        };

        let Err(receipt) = candidate.proposed_return_request() else {
            panic!("expected observer failure receipt");
        };
        assert_eq!(receipt.status, AgentAdmissionStatus::ObserverFailure);
        assert!(receipt.definitive);
        assert_eq!(receipt.prompt_written, Some(false));
        assert!(receipt
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("durable agent event stream")));
    }

    #[test]
    fn capability_probe_claims_the_implemented_durable_event_stream() {
        let capabilities = AgentApiCapabilities::current();
        assert!(capabilities
            .capabilities
            .contains(&"prompt_admission.v1".to_string()));
        assert!(capabilities
            .capabilities
            .iter()
            .any(|capability| capability == "event_stream.v1"));
        assert!(!AgentApiCapabilities::runtime(false)
            .capabilities
            .iter()
            .any(|capability| capability == "event_stream.v1"));
    }

    #[test]
    fn one_way_store_is_idempotent_and_detects_conflicts() {
        let dir = tempdir().unwrap();
        let store = AgentAdmissionStore::new(dir.path().join("agent.sqlite3"));
        let request = request("request-1", "work");
        assert!(matches!(
            store.claim(&request).unwrap(),
            OneWayAdmissionClaim::New
        ));
        let accepted = AgentAdmissionReceipt::accepted(&request, None);
        store.finish(&accepted).unwrap();
        assert!(matches!(
            store.claim(&request).unwrap(),
            OneWayAdmissionClaim::Existing(receipt) if receipt == accepted
        ));
        assert!(matches!(
            store
                .claim(&self::request("request-1", "different"))
                .unwrap(),
            OneWayAdmissionClaim::Conflict
        ));
    }

    #[test]
    fn unfinished_one_way_claim_becomes_indeterminate_on_replay() {
        let dir = tempdir().unwrap();
        let store = AgentAdmissionStore::new(dir.path().join("agent.sqlite3"));
        let request = request("request-1", "work");
        assert!(matches!(
            store.claim(&request).unwrap(),
            OneWayAdmissionClaim::New
        ));

        let OneWayAdmissionClaim::Existing(receipt) = store.claim(&request).unwrap() else {
            panic!("expected existing receipt");
        };
        assert_eq!(receipt.status, AgentAdmissionStatus::Indeterminate);
        assert!(!receipt.definitive);
        assert_eq!(receipt.prompt_written, None);
    }

    #[test]
    fn wakterm_agent_api_golden_contract_is_self_consistent() {
        let fixtures: Value =
            serde_json::from_str(include_str!("../../docs/agent-api/v1/golden-fixtures.json"))
                .unwrap();
        assert_eq!(fixtures["fixture_schema"], "wakterm.agent-api-golden.v1");

        let current: AgentApiCapabilities =
            serde_json::from_value(fixtures["current_capabilities"].clone()).unwrap();
        assert_eq!(current, AgentApiCapabilities::current());
        assert!(current
            .capabilities
            .iter()
            .any(|capability| capability == "event_stream.v1"));
        assert_eq!(
            fixtures["event_stream_capabilities"]["availability"],
            "live"
        );
        assert!(fixtures["event_stream_capabilities"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|capability| capability == "event_stream.v1"));

        let catalog: AgentCatalog = serde_json::from_value(fixtures["catalog"].clone()).unwrap();
        assert_eq!(catalog.as_of_event_sequence, 100);
        assert_eq!(catalog.agents.len(), 2);
        assert_eq!(catalog.agents[0].pane_id, 9);
        assert_eq!(catalog.agents[1].pane_id, 12);
        assert_ne!(catalog.agents[0].agent_id, catalog.agents[1].agent_id);
        assert_ne!(
            catalog.agents[0].incarnation_id,
            catalog.agents[1].incarnation_id
        );

        let receipts = fixtures["admission_receipts"].as_object().unwrap();
        for (name, fixture) in receipts {
            let receipt: AgentAdmissionReceipt = serde_json::from_value(fixture.clone()).unwrap();
            match name.as_str() {
                "accepted" => {
                    assert_eq!(receipt.status, AgentAdmissionStatus::Accepted);
                    assert_eq!(receipt.prompt_written, Some(true));
                }
                "busy" => {
                    assert_eq!(receipt.status, AgentAdmissionStatus::Busy);
                    assert!(receipt.definitive);
                    assert_eq!(receipt.prompt_written, Some(false));
                }
                "blocked" => {
                    assert_eq!(receipt.status, AgentAdmissionStatus::Blocked);
                    assert_eq!(receipt.prompt_written, Some(false));
                }
                "unsupported" => {
                    assert_eq!(receipt.status, AgentAdmissionStatus::Unsupported);
                    assert_eq!(receipt.prompt_written, Some(false));
                }
                "accepted_after_interrupt" => {
                    assert_eq!(receipt.status, AgentAdmissionStatus::Accepted);
                    assert_eq!(receipt.mode, AgentPromptMode::Now);
                    assert!(receipt.interrupted);
                }
                "unavailable" => {
                    assert_eq!(receipt.status, AgentAdmissionStatus::Unavailable);
                    assert!(receipt.definitive);
                    assert_eq!(receipt.prompt_written, Some(false));
                }
                "observer_failure" => {
                    assert_eq!(receipt.status, AgentAdmissionStatus::ObserverFailure);
                    assert!(receipt.definitive);
                    assert_eq!(receipt.prompt_written, Some(false));
                }
                "indeterminate" => {
                    assert_eq!(receipt.status, AgentAdmissionStatus::Indeterminate);
                    assert!(!receipt.definitive);
                    assert_eq!(receipt.prompt_written, None);
                }
                other => panic!("unexpected receipt fixture {}", other),
            }
        }

        let page = &fixtures["event_page"];
        assert_eq!(page["availability"], "live_example");
        let events = page["events"].as_array().unwrap();
        let sequences = events
            .iter()
            .map(|event| event["sequence"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(sequences
            .iter()
            .all(|sequence| *sequence > page["requested_after_sequence"].as_u64().unwrap()));
        assert_eq!(
            sequences.last().copied(),
            page["next_after_sequence"].as_u64()
        );
        let kinds = events
            .iter()
            .map(|event| event["kind"].as_str().unwrap())
            .collect::<HashSet<_>>();
        for required in [
            "agent_lifecycle",
            "turn_started",
            "turn_state_changed",
            "plan",
            "assistant_message",
            "observer_failure",
            "turn_final",
        ] {
            assert!(kinds.contains(required), "missing event kind {}", required);
        }
        for event in events {
            assert!(event["agent_id"].is_string());
            assert!(event["incarnation_id"].is_string());
            if event["kind"] != "agent_lifecycle" {
                assert!(event["turn_id"].is_string());
            }
        }

        let catalog_sequence = fixtures["catalog"]["as_of_event_sequence"]
            .as_u64()
            .unwrap();
        assert!(catalog_sequence < sequences[0]);
        let lifecycle = &fixtures["lifecycle_page"];
        assert_eq!(lifecycle["events"][0]["kind"], "agent_lifecycle");
        assert_eq!(
            lifecycle["events"][0]["sequence"],
            lifecycle["next_after_sequence"]
        );

        let gap = &fixtures["cursor_too_old"];
        assert!(
            gap["requested_after_sequence"].as_u64().unwrap()
                < gap["oldest_available_sequence"].as_u64().unwrap()
        );
        assert_eq!(gap["recovery"]["kind"], "catalog_snapshot");
        assert_eq!(fixtures["retention"]["gap_behavior"], "cursor_too_old");
        assert_eq!(
            fixtures["retention"]["durable_consumer_cursor_protection"],
            "not_advertised"
        );

        let error_codes = fixtures["classified_errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|error| error["code"].as_str().unwrap())
            .collect::<HashSet<_>>();
        for required in [
            "unsupported",
            "unavailable",
            "stale_incarnation",
            "busy",
            "invalid",
            "observer_failure",
            "internal_failure",
            "indeterminate",
            "cursor_too_old",
            "incompatible_major",
        ] {
            assert!(
                error_codes.contains(required),
                "missing error class {}",
                required
            );
        }
    }
}
