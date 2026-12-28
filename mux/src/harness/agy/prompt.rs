//! agy's tool confirmation prompt, which asks before running a command,
//! editing or creating a file, or reaching a URL: a rule, a preview of what
//! it would do, a title such as "Run this command?", then numbered rows such
//! as "1. Yes, run command" and "4. No, cancel", and a row of key hints.
//!
//! agy reports the prompt with OSC 7501 (`state=blocked`, `kind=permission`
//! and a message such as "Approve Bash: ls -la"), and records nothing about
//! it in its transcript until the tool finishes; the rows exist only on its
//! screen. A prompt is therefore read from the screen while agy reports it,
//! and answered with the digit its row shows, which agy takes as choosing
//! and confirming that row at once.

use crate::agent::AgentMetadata;
use crate::agent_admission::incarnation_id;
use crate::agent_approval::{
    AgentApprovalChoice, AgentApprovalRequest, AgentApprovalResolution, AGENT_APPROVAL_SCHEMA,
};
use crate::pane::Pane;
use anyhow::Context;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wakterm_term::{KeyCode, KeyModifiers};

/// The approval kind of a tool confirmation prompt.
pub const PROMPT_KIND: &str = "agy_permission";
/// Its choices: allow this one call, or refuse it. Rows that always allow
/// or deny, or switch agy to auto mode, change agy's permissions beyond this
/// request, so they are left to the pane.
pub const ALLOW_ONCE: &str = "allow_once";
pub const DENY: &str = "deny";

/// The titles agy 1.5.20 draws above a prompt's rows.
const TITLES: &[&str] = &[
    "Run this command?",
    "Accept this file edit?",
    "Allow creation of this file?",
    "Allow access to this file?",
    "Allow access to this URL?",
    "Allow calling this tool?",
    "Grant requested permission?",
    "Allow administrator elevation?",
    "Do you want to proceed?",
    "Allow sandbox bypass for command execution?",
];

/// A prompt as the screen shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyPrompt {
    pub title: String,
    /// The preview of what agy would do, such as the command, as shown.
    pub preview: Vec<String>,
    /// Each row's digit and label.
    pub rows: Vec<(char, String)>,
}

impl AgyPrompt {
    /// The digit of the row that answers with `choice_id`: the one-time Yes
    /// or the plain No.
    pub fn digit(&self, choice_id: &str) -> Option<char> {
        let once = |label: &str| !label.contains("always") && !label.contains("Auto mode");
        self.rows
            .iter()
            .find(|(_, label)| match choice_id {
                ALLOW_ONCE => label.starts_with("Yes,") && once(label),
                DENY => label.starts_with("No,") && once(label),
                _ => false,
            })
            .map(|(digit, _)| *digit)
    }
}

/// A row's digit and label: "N. label", after two spaces, or after "> " on
/// the selected row.
fn row(line: &str) -> Option<(char, String)> {
    let text = line.trim();
    let text = text.strip_prefix("> ").unwrap_or(text);
    let mut chars = text.chars();
    let digit = chars.next().filter(char::is_ascii_digit)?;
    let label = chars.as_str().strip_prefix(". ")?.trim();
    (!label.is_empty()).then(|| (digit, label.to_string()))
}

/// Reads the prompt from a pane's visible lines: the lowest line that is one
/// of agy's prompt titles, the numbered rows under it, and the preview
/// between the rule above it and the title. A row too long for the pane
/// wraps onto lines that continue its label.
pub fn parse(lines: &[String]) -> Option<AgyPrompt> {
    let title_index = lines
        .iter()
        .rposition(|line| TITLES.iter().any(|title| line.trim().ends_with(title)))?;
    let title = lines[title_index].trim().to_string();
    let mut rows: Vec<(char, String)> = Vec::new();
    for line in &lines[title_index + 1..] {
        if let Some((digit, label)) = row(line) {
            let expected = char::from_digit(rows.len() as u32 + 1, 10);
            if Some(digit) != expected {
                break;
            }
            rows.push((digit, label));
        } else if line.trim().is_empty() || line.contains(" \u{b7} ") || rows.is_empty() {
            break;
        } else {
            let (_, label) = rows.last_mut()?;
            label.push(' ');
            label.push_str(line.trim());
        }
    }
    let rule = lines[..title_index]
        .iter()
        .rposition(|line| line.trim_start().starts_with('\u{2500}'))?;
    let preview = lines[rule + 1..title_index]
        .iter()
        .map(|line| line.trim().to_string())
        // agy labels a command's preview with this line.
        .filter(|line| !line.is_empty() && line != "Requesting permission for:")
        .collect();
    (rows.len() >= 2).then_some(AgyPrompt {
        title,
        preview,
        rows,
    })
}

/// The pane's visible lines.
pub fn screen(pane: &Arc<dyn Pane>) -> Vec<String> {
    crate::claude_menu::screen(pane)
}

/// The approval request for a prompt that appeared at `shown_at` in the
/// given turn, with `message`, agy's own report of what it asks, such as
/// "Approve Bash: ls -la". Its ID covers the prompt's text and when it
/// appeared, so the same prompt read again is the same request.
pub fn approval_request(
    prompt: &AgyPrompt,
    message: Option<&str>,
    metadata: &AgentMetadata,
    turn_id: &str,
    shown_at: DateTime<Utc>,
) -> Option<AgentApprovalRequest> {
    let incarnation = incarnation_id(metadata)?;
    prompt.digit(ALLOW_ONCE)?;
    prompt.digit(DENY)?;
    let labels = prompt
        .rows
        .iter()
        .map(|(_, label)| label.as_str())
        .collect::<Vec<_>>();
    let request_key = format!(
        "agy-permission\0{}\0{incarnation}\0{turn_id}\0{}\0{}\0{}",
        metadata.agent_id,
        shown_at.timestamp_micros(),
        prompt.preview.join("\n"),
        labels.join("\0")
    );
    let request_id = format!("{:x}", Sha256::digest(request_key.as_bytes()))[..24].to_string();
    let choice = |id: &str, label: &str| AgentApprovalChoice {
        id: id.to_string(),
        label: label.to_string(),
        description: None,
    };
    let command = (prompt.title == "Run this command?")
        .then(|| prompt.preview.join("\n"))
        .filter(|command| !command.is_empty());
    Some(AgentApprovalRequest {
        schema: AGENT_APPROVAL_SCHEMA.to_string(),
        kind: PROMPT_KIND.to_string(),
        item_id: request_id.clone(),
        request_id,
        agent_id: metadata.agent_id.clone(),
        incarnation_id: incarnation,
        turn_id: turn_id.to_string(),
        observed_at: shown_at,
        prompt: Some(match (message, prompt.preview.is_empty()) {
            (Some(message), _) => format!("agy asks: {message}"),
            (None, false) => format!("agy asks: {}\n{}", prompt.title, prompt.preview.join("\n")),
            (None, true) => format!("agy asks: {}", prompt.title),
        }),
        reason: None,
        command,
        cwd: Some(metadata.declared_cwd.clone()),
        choices: vec![choice(ALLOW_ONCE, "Allow once"), choice(DENY, "Deny")],
        questions: Vec::new(),
    })
}

/// The key that answers the prompt in a pane, checked against its screen,
/// then a wait for the prompt to close. It takes up to seconds, so it runs
/// away from the main thread.
pub struct PromptKeys {
    pub(crate) pane: Arc<dyn Pane>,
    pub(crate) prompt: AgyPrompt,
    pub(crate) request: AgentApprovalRequest,
    pub(crate) choice_id: String,
}

#[cfg(not(test))]
const CLOSE_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(test)]
const CLOSE_TIMEOUT: Duration = Duration::from_millis(600);
const REDRAW_PAUSE: Duration = Duration::from_millis(100);

impl PromptKeys {
    pub fn run(self) -> anyhow::Result<AgentApprovalResolution> {
        answer(
            &self.prompt,
            &self.choice_id,
            || screen(&self.pane),
            |key| crate::agent_typing::own(|| self.pane.key_down(key, KeyModifiers::NONE)),
        )?;
        Ok(AgentApprovalResolution {
            schema: AGENT_APPROVAL_SCHEMA.to_string(),
            request_id: self.request.request_id.clone(),
            agent_id: self.request.agent_id.clone(),
            incarnation_id: self.request.incarnation_id.clone(),
            choice_id: self.choice_id.clone(),
            resolved: true,
        })
    }
}

/// Presses the digit of the chosen row while the screen still shows
/// `prompt`, then waits for the prompt to close.
fn answer(
    prompt: &AgyPrompt,
    choice_id: &str,
    read_screen: impl Fn() -> Vec<String>,
    mut press: impl FnMut(KeyCode) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let shown = parse(&read_screen()).context("the pane no longer shows the prompt")?;
    anyhow::ensure!(
        shown.title == prompt.title && shown.preview == prompt.preview && shown.rows == prompt.rows,
        "the pane shows another prompt"
    );
    let digit = shown
        .digit(choice_id)
        .with_context(|| format!("the prompt has no row for {choice_id}"))?;
    press(KeyCode::Char(digit))?;
    let deadline = Instant::now() + CLOSE_TIMEOUT;
    while parse(&read_screen()).as_ref() == Some(&shown) {
        anyhow::ensure!(
            Instant::now() < deadline,
            "the prompt is still open after its answer"
        );
        std::thread::sleep(REDRAW_PAUSE);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A prompt agy 1.5.20 drew, from its title's line on.
    const LIVE: &str = include_str!("fixtures/agy-1.5.20-run-command-prompt.txt");

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    #[test]
    fn a_prompt_agy_drew_is_read() {
        let prompt = parse(&lines(LIVE)).unwrap();
        assert_eq!(prompt.title, "Run this command?");
        assert_eq!(prompt.preview, ["mkdir probe-dir"]);
        assert_eq!(prompt.rows.len(), 4);
        assert_eq!(prompt.rows[0], ('1', "Yes, run command".to_string()));
        assert_eq!(prompt.digit(ALLOW_ONCE), Some('1'));
        assert_eq!(prompt.digit(DENY), Some('4'));
        // Moving the selection changes nothing read.
        let moved = LIVE
            .replace("> 1. Yes", "  1. Yes")
            .replace("  4. No", "> 4. No");
        assert_eq!(parse(&lines(&moved)), Some(prompt));
    }

    /// A prompt in a narrow pane, whose long rows wrap.
    fn screen() -> Vec<String> {
        [
            "● Ran (ls)",
            "────────────────────────────────────────",
            "/home/mihai/.local/bin/panetone send --to trading3 \"done\"",
            "Run this command?",
            "> 1. Yes, run command",
            "  2. Yes, and always allow in this conversation for commands that start",
            "     with '/home/mihai/.local/bin/panetone'",
            "  3. Yes, and always allow for commands that start with",
            "     '/home/mihai/.local/bin/panetone' (Persist to settings.json)",
            "  4. No, cancel",
            "↑/↓ Navigate · enter Submit · tab Amend · ctrl+g edit command",
        ]
        .iter()
        .map(|line| line.to_string())
        .collect()
    }

    #[test]
    fn a_command_prompt_is_read_with_its_wrapped_rows() {
        let prompt = parse(&screen()).unwrap();
        assert_eq!(prompt.title, "Run this command?");
        assert_eq!(
            prompt.preview,
            ["/home/mihai/.local/bin/panetone send --to trading3 \"done\""]
        );
        assert_eq!(prompt.rows.len(), 4);
        assert!(prompt.rows[1]
            .1
            .ends_with("with '/home/mihai/.local/bin/panetone'"));
        assert_eq!(prompt.digit(ALLOW_ONCE), Some('1'));
        assert_eq!(prompt.digit(DENY), Some('4'));
        assert!(parse(&screen()[..4]).is_none());
    }

    #[test]
    fn the_answer_presses_the_rows_digit_and_waits_for_the_prompt_to_close() {
        let prompt = parse(&screen()).unwrap();
        let pressed = RefCell::new(Vec::new());
        let shown = RefCell::new(screen());
        answer(
            &prompt,
            DENY,
            || shown.borrow().clone(),
            |key| {
                pressed.borrow_mut().push(key);
                shown.borrow_mut().truncate(1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*pressed.borrow(), [KeyCode::Char('4')]);
        // Another prompt on screen is not answered.
        let mut other = screen();
        other[2] = "rm -rf /tmp/x".to_string();
        let result = answer(&prompt, ALLOW_ONCE, || other.clone(), |_| unreachable!());
        assert!(result.is_err());
    }
}
