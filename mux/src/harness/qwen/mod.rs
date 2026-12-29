//! Qwen Code, Alibaba's coding agent, which keeps each session as a JSONL
//! file.
//!
//! `<home>/sessions/<pid>.json`, with `~/.qwen` or QWEN_HOME as the home,
//! names the session each running Qwen Code shows, and is rewritten when it
//! moves to another one, as with `/clear`. The session is in
//! `<output folder>/projects/<folder>/chats/<session uuid>.jsonl`, where the
//! output folder is the home unless QWEN_RUNTIME_DIR or the setting
//! `advanced.runtimeOutputDir` names another. Records are appended in the
//! order they happened: the user's input, each response of the model, and
//! what its tools returned. A turn is over once the model responds without
//! calling a tool.
//!
//! Qwen Code records nothing when the user cancels a turn or a request
//! fails, but says so in the state it reports with OSC 7501.

use crate::agent::{HarnessObservation, PaneReports};
use crate::agent_event::PendingEvent;
pub(crate) use crate::harness::turns::Cursor;
use crate::harness::turns::{
    begun_by_process, expand_home, observation, read_log, time, End, Entry, Turn,
};
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The home of the Qwen Code process `pid`: its environment's QWEN_HOME, or
/// `~/.qwen`.
pub(crate) fn home_for(pid: Option<u32>) -> Option<PathBuf> {
    std::env::var_os("WAKTERM_AGENT_QWEN_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            crate::agent::harness_dir(
                pid,
                "QWEN_HOME",
                crate::agent::home_dir().map(|home| home.join(".qwen")),
            )
            .map(expand_home)
        })
}

/// The folders the process `pid`, working in `cwd`, can keep its sessions
/// under, the likeliest first.
fn output_folders(home: &Path, pid: Option<u32>, cwd: &str) -> Vec<PathBuf> {
    let set = std::fs::read(home.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|settings| {
            settings
                .pointer("/advanced/runtimeOutputDir")
                .and_then(Value::as_str)
                .filter(|folder| !folder.is_empty())
                .map(PathBuf::from)
        });
    crate::agent::harness_dir(pid, "QWEN_RUNTIME_DIR", None)
        .into_iter()
        .chain(set)
        .map(|folder| Path::new(cwd).join(expand_home(folder)))
        .chain([home.to_path_buf()])
        .collect()
}

/// The name Qwen Code gives a project's folder: its path with a hyphen for
/// each UTF-16 unit that is no ASCII letter or digit.
fn project_folder_name(project: &str) -> String {
    let project = if cfg!(windows) {
        project.to_lowercase()
    } else {
        project.to_string()
    };
    project
        .encode_utf16()
        .map(|unit| {
            char::from_u32(unit.into())
                .filter(char::is_ascii_alphanumeric)
                .unwrap_or('-')
        })
        .collect()
}

/// The entry of a running Qwen Code in its home's `sessions` folder.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunningSession {
    session_id: String,
    cwd: String,
    /// The folder its sessions are kept under, when it is not `cwd`.
    #[serde(default)]
    project_root: Option<String>,
    /// On Linux, the boot's ID and, after a colon, the process's start time
    /// in clock ticks since boot.
    #[serde(default)]
    proc_start: Option<String>,
}

fn running_session(home: &Path, pid: u32, start_time: Option<u64>) -> Option<RunningSession> {
    let entry = std::fs::read(home.join("sessions").join(format!("{pid}.json"))).ok()?;
    let entry: RunningSession = serde_json::from_slice(&entry).ok()?;
    // An entry whose process was killed stays behind for the next process
    // with its ID.
    let listed = entry
        .proc_start
        .as_deref()
        .and_then(|start| start.rsplit(':').next()?.parse::<u64>().ok());
    let same = listed.zip(start_time).is_none_or(|(a, b)| a == b);
    (same && crate::agent::is_uuid(&entry.session_id)).then_some(entry)
}

/// The session the Qwen Code process `pid` shows. Under Bun and on Windows
/// that process only starts another, which shows it.
fn shown_session(home: &Path, pid: u32, start_time: Option<u64>) -> Option<RunningSession> {
    fn in_children(
        home: &Path,
        process: &procinfo::LocalProcessInfo,
        depth: u32,
    ) -> Option<RunningSession> {
        process.children.values().find_map(|child| {
            running_session(home, child.pid, Some(child.start_time)).or_else(|| {
                (depth > 0)
                    .then(|| in_children(home, child, depth - 1))
                    .flatten()
            })
        })
    }
    running_session(home, pid, start_time)
        .or_else(|| in_children(home, &procinfo::LocalProcessInfo::with_root_pid(pid)?, 1))
}

/// The session a launch command names: `--resume UUID`, `-r UUID`, or a new
/// one with `--session-id UUID`.
fn named_session(launch_cmd: &str) -> Option<String> {
    let argv = shell_words::split(launch_cmd).ok()?;
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        let named = match arg.as_str() {
            "--resume" | "-r" | "--session-id" => args.next().map(String::as_str),
            _ => arg
                .strip_prefix("--resume=")
                .or_else(|| arg.strip_prefix("--session-id=")),
        };
        if let Some(id) = named {
            return crate::agent::is_uuid(id).then(|| id.to_string());
        }
    }
    None
}

/// The session a file holds: its name.
pub(crate) fn session_id_of(session: &Path) -> Option<String> {
    session
        .file_name()?
        .to_str()?
        .strip_suffix(".jsonl")
        .filter(|id| crate::agent::is_uuid(id))
        .map(str::to_string)
}

/// Keep a Qwen Code command's options and drop what picks a session, starts
/// a turn or makes a worktree. A word that is no option's value is the
/// prompt.
pub(crate) fn normalize_argv(argv: &mut Vec<String>) {
    const VALUE_OPTIONS: &[&str] = &[
        "--advisor",
        "--append-system-prompt",
        "--approval-mode",
        "--auth-type",
        "--channel",
        "--input-file",
        "--json-fd",
        "--json-file",
        "--max-session-turns",
        "--max-subagent-depth",
        "--max-tool-calls",
        "--max-wall-time",
        "--mcp-config",
        "--model",
        "-m",
        "--openai-api-key",
        "--openai-base-url",
        "--openai-logging-dir",
        "--output-style",
        "--proxy",
        // Its value is optional.
        "--sandbox",
        "-s",
        "--sandbox-image",
        "--system-prompt",
        "--telemetry-otlp-endpoint",
        "--telemetry-otlp-protocol",
        "--telemetry-outfile",
        "--telemetry-target",
        "--workflow-mode",
    ];
    /// Options that take every word up to the next option.
    const LIST_OPTIONS: &[&str] = &[
        "--add-dir",
        "--allowed-mcp-server-names",
        "--allowed-tools",
        "--core-tools",
        "--disable-mcp-server",
        "--disabled-slash-commands",
        "--exclude-tools",
        "--extensions",
        "-e",
        "--fallback-model",
        "--include-directories",
    ];
    const DROPPED: &[&str] = &[
        "--continue",
        "-c",
        "--fork-session",
        "--input-format",
        "--json-schema",
        "--output-format",
        "-o",
        "--prompt",
        "-p",
        "--prompt-interactive",
        "-i",
        "--resume",
        "-r",
        "--session-id",
        "--worktree",
    ];
    let is_value = |word: &String| !word.starts_with('-');
    let original = std::mem::take(argv);
    let mut args = original.into_iter().peekable();
    argv.extend(args.next());
    // Under node, whose first word is Qwen Code's script.
    if argv.first().is_some_and(|program| {
        !crate::agent::is_harness_tui_program(&crate::agent::AgentHarness::Qwen, program)
    }) {
        argv.extend(args.next());
    }
    while let Some(arg) = args.next() {
        let name = arg.split('=').next().unwrap_or_default();
        if arg == "--" {
            break;
        } else if DROPPED.contains(&name) || is_value(&arg) {
            // A dropped option's value is dropped as a word of its own.
            continue;
        }
        let (value, list) = (VALUE_OPTIONS.contains(&name), LIST_OPTIONS.contains(&name));
        let holds_value = arg.contains('=');
        argv.push(arg);
        if value && !holds_value {
            argv.extend(args.next_if(is_value));
        }
        while list {
            let Some(word) = args.next_if(is_value) else {
                break;
            };
            argv.push(word);
        }
    }
}

/// What a record adds to the session's turns.
fn parse(record: &Value) -> Option<(DateTime<Utc>, Vec<Entry>)> {
    // A subagent's records.
    if record.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let at = time(record.get("timestamp"))?;
    let id = || record.get("uuid")?.as_str().map(str::to_string);
    let payload = record.get("systemPayload");
    let of_payload = |name: &str| payload?.get(name)?.as_str();
    // What the user typed, where the message has more, such as the contents
    // of a file it names.
    let typed = || {
        let message = text(record);
        match of_payload("displayText").filter(|text| !text.is_empty()) {
            Some(shown) => with_pastes(shown, &message),
            None => with_pastes(&message, &message),
        }
    };
    let subtype = record.get("subtype").and_then(Value::as_str);
    let entries = match (record.get("type")?.as_str()?, subtype) {
        ("user", None) => {
            // An extension's own prompt.
            let by_mod = payload.is_some_and(|payload| {
                payload.get("mod").is_some()
                    && payload.get("asUser").and_then(Value::as_bool) != Some(true)
            });
            vec![if by_mod {
                Entry::Notice { id: id()? }
            } else {
                Entry::Start {
                    id: id()?,
                    text: typed(),
                }
            }]
        }
        ("user", Some("mid_turn_user_message")) => vec![Entry::Steer {
            id: id()?,
            text: typed(),
        }],
        ("user", Some("cron" | "notification" | "goal_runtime")) => {
            vec![Entry::Notice { id: id()? }]
        }
        ("assistant", _) => {
            let calls_tool = parts(record).any(|part| part.get("functionCall").is_some());
            vec![
                Entry::Reply(text(record)),
                // A record with only the request's token counts ends nothing.
                if calls_tool || record.get("message").is_none() {
                    Entry::Work
                } else {
                    Entry::End(End::Completed)
                },
            ]
        }
        ("tool_result", _) => vec![Entry::Work],
        // How a turn ended, which Qwen Code records only when a program
        // drives it.
        ("system", Some("turn_result")) => vec![Entry::End(match of_payload("state")? {
            "completed" => End::Completed,
            "cancelled" => End::Interrupted,
            _ => End::Failed(
                payload?
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Qwen Code stopped the turn with an error.")
                    .to_string(),
            ),
        })],
        _ => return None,
    };
    Some((at, entries))
}

/// `shown` with the pastes in it as the user pasted them. A paste over 1000
/// characters or 10 lines is shown as `[Pasted Content 1234 chars]`, and
/// `message`, which the model gets, holds it between `<clipboard-paste>`
/// markers with its backslashes doubled and any marker in it escaped, and
/// ends in a note on what the markers mean.
fn with_pastes(shown: &str, message: &str) -> String {
    const OPEN: &str = "<clipboard-paste>\n";
    const CLOSE: &str = "\n</clipboard-paste>";
    const NOTE: &str = "\nEach block delimited by <clipboard-paste> markers in this message ";
    let Some((message, _)) = message.rsplit_once(NOTE) else {
        return shown.to_string();
    };
    let mut pastes = message.split(OPEN).skip(1).filter_map(|block| {
        let (paste, _) = block.split_once(CLOSE)?;
        Some(
            paste
                .replace("<\\clipboard-paste>", "<clipboard-paste>")
                .replace("<\\/clipboard-paste>", "</clipboard-paste>")
                .replace("\\\\", "\\"),
        )
    });
    let mut text = String::new();
    // The message itself, where nothing says what was shown for it.
    if let Some((mut rest, _)) = shown.rsplit_once(NOTE) {
        while let Some((before, block)) = rest.split_once(OPEN) {
            let Some((_, after)) = block.split_once(CLOSE) else {
                break;
            };
            text += before;
            text += &pastes.next().unwrap_or_default();
            rest = after;
        }
        return text + rest;
    }
    let mut rest = shown;
    while let Some(at) = rest.find("[Pasted Content ") {
        let Some(end) = rest[at..].find(" chars]").map(|end| at + end + 7) else {
            break;
        };
        // A second paste as long as another has a number after it.
        let number = rest[end..].strip_prefix(" #").map_or(0, |id| {
            2 + id.bytes().take_while(u8::is_ascii_digit).count()
        });
        let Some(paste) = pastes.next() else { break };
        text += &rest[..at];
        text += &paste;
        rest = &rest[end + number..];
    }
    text + rest
}

fn parts(record: &Value) -> impl Iterator<Item = &Value> {
    record
        .pointer("/message/parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The text of a record's message, without the model's thinking.
fn text(record: &Value) -> String {
    parts(record)
        .filter(|part| part.get("thought").and_then(Value::as_bool) != Some(true))
        .filter_map(|part| part.get("text")?.as_str())
        .collect()
}

/// The turns of a session file, as [`read_log`] gives them.
pub(crate) fn read_turns(
    session: &Path,
    since: DateTime<Utc>,
    process_started: Option<DateTime<Utc>>,
    reports: &PaneReports,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<Turn>> {
    read_log(session, since, process_started, reports, now, parse)
}

/// Observes a Qwen Code session: the one it lists for the pane's process,
/// else the one a restore or the launch command names, else the one already
/// observed. None while nothing says which session the process shows.
pub(crate) fn observe(
    cwd: &str,
    pid: Option<u32>,
    start_time: Option<u64>,
    launch_cmd: &str,
    preferred_session: Option<&str>,
    exact_session: Option<&str>,
    reports: &PaneReports,
) -> anyhow::Result<Option<HarnessObservation>> {
    let Some(home) = home_for(pid) else {
        return Ok(None);
    };
    let shown = pid.and_then(|pid| shown_session(&home, pid, start_time));
    let listed = shown.is_some();
    let (session_id, project) = match shown {
        Some(entry) => (
            Some(entry.session_id),
            entry.project_root.unwrap_or(entry.cwd),
        ),
        None => (
            exact_session
                .map(str::to_string)
                .or_else(|| named_session(launch_cmd)),
            cwd.to_string(),
        ),
    };
    let session = match session_id {
        Some(session_id) => output_folders(&home, pid, cwd)
            .into_iter()
            .map(|folder| {
                folder
                    .join("projects")
                    .join(project_folder_name(&project))
                    .join("chats")
                    .join(format!("{session_id}.jsonl"))
            })
            .find(|session| session.is_file()),
        None => preferred_session
            .map(PathBuf::from)
            .filter(|session| session.is_file()),
    };
    let Some(session) = session else {
        // Qwen Code writes a session's file with its first message.
        return Ok((listed && reports.shows_idle()).then(HarnessObservation::waiting_for_input));
    };
    let now = Utc::now();
    let process_started = crate::agent::process_started_at(pid, start_time);
    let turns = read_turns(&session, now, process_started, reports, now)?;
    Ok(Some(observation(&session, &turns)))
}

/// The events in a session since `cursor`, and where they end.
pub(crate) fn project(
    session_path: &str,
    cursor: Option<Cursor>,
    entered_at: Option<DateTime<Utc>>,
    process_started: Option<DateTime<Utc>>,
    reports: &PaneReports,
) -> anyhow::Result<(Cursor, Vec<PendingEvent>)> {
    let session = Path::new(session_path);
    let source_id =
        session_id_of(session).context("Qwen Code session file is not named by a session ID")?;
    let entered_at = entered_at.or_else(|| {
        begun_by_process(session, process_started, |first| {
            // A session branched from another starts with its records.
            (first.get("forkedFrom").is_none())
                .then(|| time(first.get("timestamp")))
                .flatten()
        })
    });
    crate::harness::turns::project(
        "qwen",
        "Qwen Code",
        source_id,
        cursor,
        entered_at,
        |since| read_turns(session, since, process_started, reports, Utc::now()),
    )
}

/// The text in Qwen Code's input box, read from the pane's visible lines:
/// the lines between the two lowest rules, the first starting with `>`, or
/// with `*` when Qwen Code runs every tool without asking. Its shell mode
/// and searches start the box with something else, and a permission prompt,
/// question or dialog replaces it. An empty box shows a placeholder or a
/// suggested prompt.
pub fn input_box(lines: &[wakterm_term::Line]) -> Option<String> {
    let is_rule = |line: &wakterm_term::Line| line.as_str().trim_start().starts_with('\u{2500}');
    let bottom = lines.iter().rposition(is_rule)?;
    let top = lines[..bottom].iter().rposition(is_rule)?;
    let rows = &lines[top + 1..bottom];
    // Qwen Code ends the row with the cursor in a zero-width space.
    let text_of = |line: &wakterm_term::Line| line.as_str().replace('\u{200b}', "");
    let first = text_of(rows.first()?).trim_start().to_string();
    let typed = first.strip_prefix(['>', '*'])?;
    if !(typed.is_empty() || typed.starts_with(' ')) {
        return None;
    }
    if is_placeholder(rows.first()?, typed.trim(), &lines[bottom + 1..]) {
        return Some(String::new());
    }
    Some(
        std::iter::once(typed.trim().to_string())
            .chain(
                rows[1..]
                    .iter()
                    .map(|line| text_of(line).trim().to_string()),
            )
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string(),
    )
}

/// Whether the text in a box's first row is a placeholder: past the first
/// character, which the cursor covers, it is drawn in the theme's color for
/// secondary text, as the hints under the box are. Typed text never is. The
/// placeholder Qwen Code has unless told another is known by its words too,
/// for a screen without colors or hints.
fn is_placeholder(row: &wakterm_term::Line, text: &str, below: &[wakterm_term::Line]) -> bool {
    use wakterm_term::color::ColorAttribute;
    if matches!(
        text,
        "Type your message or @path/to/file" | "Type your request, or /usage"
    ) {
        return true;
    }
    let mut colors = row
        .visible_cells()
        .filter(|cell| !cell.str().trim().is_empty())
        // The box's prompt character and the one under the cursor.
        .skip(2)
        .map(|cell| cell.attrs().foreground());
    let Some(color) = colors.next() else {
        return false;
    };
    color != ColorAttribute::Default
        && colors.all(|other| other == color)
        && below.iter().any(|line| {
            line.visible_cells()
                .any(|cell| !cell.str().trim().is_empty() && cell.attrs().foreground() == color)
        })
}

/// Whether a box's text is Qwen Code's placeholder for a paste of `prompt`:
/// `[Pasted Content 1234 chars]`, with ` #2` after it for a second one of
/// that length.
pub(crate) fn shows_paste_of(shown: &str, prompt: &str) -> bool {
    shown
        .trim()
        .strip_prefix("[Pasted Content ")
        .and_then(|rest| rest.split_once(" chars]"))
        .and_then(|(count, _)| count.parse().ok())
        == Some(prompt.chars().count())
}

#[cfg(test)]
mod test;
