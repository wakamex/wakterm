//! The prompt Wakterm last typed into each agent's input box, until the
//! agent takes it.
//!
//! An agent can leave a typed prompt in its box: it drops the Enter, or it
//! draws the text long after it was written, as when its memory is being
//! paged back in. Such a prompt is recognized by its text, so that it is
//! submitted or taken back out, while text a person typed is neither.

use crate::agent::AgentHarness;
use crate::pane::PaneId;
use crate::Mux;
use anyhow::Context;
use std::time::{Duration, Instant};

/// How long an agent has to redraw its box after keys that clear it.
const CLEAR_LIMIT: Duration = Duration::from_secs(5);
/// How long the box must then stay empty.
const CLEAR_SETTLE: Duration = Duration::from_millis(300);
const CLEAR_ROUNDS: usize = 3;
/// How long an agent has to give its box the keyboard.
const FOCUS_LIMIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);

pub(crate) struct TypedPrompt {
    request_id: String,
    text: String,
    /// The box's text once it showed the prompt, which can differ from it: a
    /// long paste is shown as a placeholder.
    shown: Option<String>,
    /// The pane's input generation after the prompt was written, so that a
    /// higher one means somebody else's input.
    inputs: u64,
    /// The draft set aside to make room for the prompt, which Claude puts
    /// back once it takes the prompt.
    set_aside: Option<String>,
}

fn squeezed(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Whether a box's text is `prompt`, wrapped at any width.
fn shows_text(shown: &str, prompt: &str) -> bool {
    squeezed(shown) == squeezed(prompt)
}

/// Whether a box's text is the harness's placeholder for a paste as long as
/// `prompt`.
fn shows_paste_of(shown: &str, prompt: &str) -> bool {
    shows_claude_paste_of(shown, prompt)
        || shows_grok_paste_of(shown, prompt)
        || crate::harness::qwen::shows_paste_of(shown, prompt)
        || crate::harness::pi::shows_paste_of(shown, prompt)
}

/// Grok's placeholder: `[Pasted: 11 lines]`, or `[Pasted: 11 KB]` for a large
/// paste. How it rounds is not known, so either way counts.
fn shows_grok_paste_of(shown: &str, prompt: &str) -> bool {
    let Some((count, unit)) = shown
        .trim()
        .strip_prefix("[Pasted: ")
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|rest| rest.split_once(' '))
    else {
        return false;
    };
    let Ok(count) = count.parse::<usize>() else {
        return false;
    };
    match unit {
        "line" | "lines" => count == prompt.lines().count(),
        "KB" => (prompt.len() / 1024..=prompt.len().div_ceil(1000)).contains(&count),
        _ => false,
    }
}

/// Claude's placeholder, such as `[Pasted text #1 +12 lines]`, which counts
/// line breaks.
fn shows_claude_paste_of(shown: &str, prompt: &str) -> bool {
    let Some(rest) = shown
        .trim()
        .strip_prefix("[Pasted text #")
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return false;
    };
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let breaks = prompt.matches('\n').count();
    if rest.is_empty() {
        return breaks == 0;
    }
    rest.strip_prefix(" +")
        .and_then(|rest| rest.split_once(" line"))
        .is_some_and(|(count, plural)| {
            matches!(plural, "" | "s") && count.parse::<usize>().ok() == Some(breaks)
        })
}

impl Mux {
    /// The text in the agent's input box, empty for an empty box, or None
    /// when the box is not on screen or the harness's box text is not read.
    fn input_box_text(&self, pane_id: PaneId) -> Option<String> {
        let harness = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)?
            .harness
            .clone();
        let lines = Self::visible_lines(&self.get_pane(pane_id)?);
        match harness {
            AgentHarness::Claude => {
                crate::agent::claude_prompt_row(&lines)?;
                Some(crate::agent::claude_draft(&lines).unwrap_or_default())
            }
            AgentHarness::Agy => crate::harness::agy::input_box(&lines).map(|state| state.text),
            AgentHarness::Devin => crate::harness::devin::input_box(&lines).map(|state| state.text),
            AgentHarness::Opencode => crate::harness::opencode::input_box(&lines),
            AgentHarness::Muse => crate::harness::muse::input_box(&lines),
            AgentHarness::Grok => crate::harness::grok::input_box(&lines).map(|state| state.text),
            AgentHarness::Qwen => crate::harness::qwen::input_box(&lines),
            AgentHarness::Pi => crate::harness::pi::input_box(&lines),
            AgentHarness::Endchat => crate::endchat::input_box(&lines),
            _ => None,
        }
    }

    /// Remembers the draft about to be set aside for the next prompt.
    pub(crate) fn note_draft_set_aside(&self, pane_id: PaneId) {
        if let Some(text) = self.input_box_text(pane_id) {
            self.set_aside_drafts.lock().insert(pane_id, text);
        }
    }

    /// Remembers a prompt just written to the agent's box.
    pub(crate) fn note_typed_prompt(&self, pane_id: PaneId, request_id: &str, text: &str) {
        let set_aside = self.set_aside_drafts.lock().remove(&pane_id);
        self.typed_prompts.lock().insert(
            pane_id,
            TypedPrompt {
                request_id: request_id.to_string(),
                text: text.to_string(),
                shown: None,
                inputs: self.agent_input_generation(pane_id),
                set_aside,
            },
        );
    }

    /// Remembers how the box shows the typed prompt. Call it before Enter is
    /// first pressed, while nothing else can be in the box unless somebody
    /// typed since.
    pub fn note_typed_prompt_drawn(&self, pane_id: PaneId) {
        let Some(shown) = self
            .input_box_text(pane_id)
            .filter(|text| !text.is_empty())
            .filter(|text| self.claude_stale_box_text.read().get(&pane_id) != Some(text))
        else {
            return;
        };
        let inputs = self.agent_input_generation(pane_id);
        if let Some(typed) = self.typed_prompts.lock().get_mut(&pane_id) {
            if typed.inputs == inputs {
                typed.shown = Some(shown);
            }
        }
    }

    /// Forgets the typed prompt, once the agent has taken it.
    pub fn forget_typed_prompt(&self, pane_id: PaneId) {
        self.typed_prompts.lock().remove(&pane_id);
    }

    /// Whether the agent's box is on screen and has not shown the prompt
    /// typed into it.
    pub fn typed_prompt_undrawn(&self, pane_id: PaneId) -> bool {
        self.input_box_text(pane_id).is_some()
            && self
                .typed_prompts
                .lock()
                .get(&pane_id)
                .is_some_and(|typed| typed.shown.is_none())
    }

    /// Whether the agent's input box is on screen, rather than a dialog in
    /// its place. True for an agent whose box is not read.
    pub(crate) fn input_box_on_screen(&self, pane_id: PaneId) -> bool {
        let harness = self
            .agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .map(|runtime| runtime.harness.clone());
        match harness {
            // A box with several lines is not recognized.
            Some(AgentHarness::Devin) => self
                .get_pane(pane_id)
                .is_some_and(|pane| !self.devin_menu_open(&pane)),
            Some(
                AgentHarness::Claude
                | AgentHarness::Agy
                | AgentHarness::Opencode
                | AgentHarness::Muse
                | AgentHarness::Grok
                | AgentHarness::Qwen
                | AgentHarness::Pi
                | AgentHarness::Endchat,
            ) => self.input_box_text(pane_id).is_some(),
            _ => true,
        }
    }

    /// Whether the box showed the typed prompt and now shows something else.
    pub(crate) fn typed_prompt_left_box(&self, pane_id: PaneId) -> bool {
        let shown = self
            .typed_prompts
            .lock()
            .get(&pane_id)
            .and_then(|typed| typed.shown.clone());
        shown.is_some_and(|shown| {
            self.input_box_text(pane_id)
                .is_some_and(|text| text != shown)
        })
    }

    /// Whether the agent's box is on screen and empty.
    pub fn input_box_empty(&self, pane_id: PaneId) -> bool {
        self.input_box_text(pane_id).as_deref() == Some("")
    }

    /// Whether the agent's input box holds a prompt Wakterm typed, and
    /// nothing else.
    pub fn typed_prompt_in_box(&self, pane_id: PaneId) -> bool {
        if !self.typed_prompts.lock().contains_key(&pane_id) {
            return false;
        }
        let Some(text) = self.input_box_text(pane_id).filter(|text| !text.is_empty()) else {
            return false;
        };
        let inputs = self.agent_input_generation(pane_id);
        let mut typed_prompts = self.typed_prompts.lock();
        let Some(typed) = typed_prompts.get_mut(&pane_id) else {
            return false;
        };
        if typed.shown.as_ref() == Some(&text) || shows_text(&text, &typed.text) {
            typed.shown = Some(text);
            return true;
        }
        // A placeholder does not say whose paste it stands for, so it counts
        // only while nobody else could have pasted it.
        if typed.shown.is_none()
            && typed.inputs == inputs
            && typed.set_aside.as_ref() != Some(&text)
            && shows_paste_of(&text, &typed.text)
        {
            typed.shown = Some(text);
            return true;
        }
        false
    }

    /// Whether the pane's Grok has its input box on screen while its
    /// transcript has the keyboard, as after a click there.
    fn grok_transcript_focused(&self, pane_id: PaneId) -> bool {
        self.agent_runtime_by_pane
            .read()
            .get(&pane_id)
            .is_some_and(|runtime| runtime.harness == AgentHarness::Grok)
            && self
                .get_pane(pane_id)
                .and_then(|pane| crate::harness::grok::input_box(&Self::visible_lines(&pane)))
                .is_some_and(|state| state.transcript_focused)
    }

    /// Writes keys of Wakterm's own to an agent's pane. They do not count as
    /// input, which means somebody else's to those who check for it.
    pub(crate) fn press_own_keys(&self, pane_id: PaneId, keys: &[u8]) -> anyhow::Result<()> {
        let pane = self
            .get_pane(pane_id)
            .with_context(|| format!("pane {pane_id} disappeared"))?;
        let before = self
            .agent_input_by_pane
            .read()
            .get(&pane_id)
            .map(|input| (input.generation, input.last_kind, input.at))
            .unwrap_or_default();
        let written = pane.writer().write_all(keys);
        if let Some(input) = self.agent_input_by_pane.write().get_mut(&pane_id) {
            if input.generation == before.0 + 1 {
                (input.generation, input.last_kind, input.at) = before;
            }
        }
        Ok(written?)
    }
}

/// Gives the agent's input box the keyboard when another part of the agent's
/// screen has it, which would take the keys meant for the box. Returns
/// whether the box then has it.
pub async fn focus_input_box(pane_id: PaneId) -> anyhow::Result<bool> {
    if !Mux::get().grok_transcript_focused(pane_id) {
        return Ok(true);
    }
    Mux::get().focus_grok_input_box(pane_id)?;
    let deadline = Instant::now() + FOCUS_LIMIT;
    while Mux::get().grok_transcript_focused(pane_id) {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        smol::Timer::after(POLL).await;
    }
    Ok(true)
}

/// Takes a prompt Wakterm typed back out of the agent's input box, when the
/// box holds it and nothing else, one line at a time: Ctrl+U clears a line
/// and Backspace joins it to the one above. Returns whether the box is then
/// empty.
pub async fn take_back(pane_id: PaneId) -> anyhow::Result<bool> {
    if !Mux::get().typed_prompt_in_box(pane_id) {
        return Ok(false);
    }
    crate::agent_typing::hold_until_delivered(pane_id);
    let inputs = Mux::get().agent_input_generation(pane_id);
    if !focus_input_box(pane_id).await? || !Mux::get().typed_prompt_in_box(pane_id) {
        return Ok(false);
    }
    for _ in 0..CLEAR_ROUNDS {
        let mux = Mux::get();
        // What is left after a round is still the prompt's only while nobody
        // else has typed.
        if mux.agent_input_generation(pane_id) != inputs {
            break;
        }
        let Some(text) = mux.input_box_text(pane_id) else {
            break;
        };
        let mut keys = b"\x15\x7f".repeat(text.lines().count());
        keys.push(0x15);
        mux.press_own_keys(pane_id, &keys)?;
        if stays_empty(pane_id).await {
            let mux = Mux::get();
            if let Some(typed) = mux.typed_prompts.lock().remove(&pane_id) {
                log::info!(
                    "took prompt {} back out of the input box in pane {pane_id}",
                    typed.request_id
                );
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// Waits for the box to become empty and stay so.
async fn stays_empty(pane_id: PaneId) -> bool {
    let empty = || Mux::get().input_box_text(pane_id).as_deref() == Some("");
    let deadline = Instant::now() + CLEAR_LIMIT;
    let mut since = None;
    while Instant::now() < deadline {
        if !empty() {
            since = None;
        } else if since.get_or_insert_with(Instant::now).elapsed() >= CLEAR_SETTLE {
            return true;
        }
        smol::Timer::after(POLL).await;
    }
    false
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn a_prompt_is_recognized_wrapped_or_as_a_placeholder() {
        let prompt = "first line that wraps\nsecond\n\nfourth";
        assert!(shows_text("first line\nthat wraps\nsecond\nfourth", prompt));
        assert!(!shows_text(
            "first line that wraps second fourth and more",
            prompt
        ));
        assert!(shows_paste_of("[Pasted text #7 +3 lines]", prompt));
        assert!(shows_paste_of("[Pasted text #1 +1 line]", "a\nb"));
        assert!(shows_paste_of("[Pasted text #2]", "one long line"));
        assert!(shows_paste_of("[Pasted: 4 lines]", prompt));
        assert!(shows_paste_of("[Pasted: 1 line]", "one long line"));
        let large = "x".repeat(11_574);
        assert!(shows_paste_of("[Pasted: 11 KB]", &large));
        assert!(!shows_paste_of("[Pasted: 10 KB]", &large));
        assert!(!shows_paste_of("[Pasted: 13 KB]", &large));
        for other in [
            "[Pasted text #7 +4 lines]",
            "[Pasted text #7]",
            "[Pasted text #7 +3 lines] and do it now",
            "[Pasted text #7 +3 lines] [Pasted text #8 +3 lines]",
            "[Pasted: 5 lines]",
            "[Pasted: 4 lines] and do it now",
            "[Image #1]",
            "",
        ] {
            assert!(!shows_paste_of(other, prompt), "{other}");
        }
    }
}
