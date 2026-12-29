//! Pi, Earendil's coding agent, which keeps each session as a JSONL file.
//!
//! A session is at
//! `<agent dir>/sessions/--<folder>--/<time>_<session ID>.jsonl`, with
//! `~/.pi/agent` or PI_CODING_AGENT_DIR as the agent directory, or directly
//! in the folder Pi was given with `--session-dir`. Pi creates it with the
//! session's first message. Its records are entries of a tree, appended in
//! the order they happened; the ones a turn consists of have the type
//! `message` and hold a user's, the model's or a tool's message. The model's
//! has a `stopReason`, which says whether the turn goes on.
//!
//! Pi names its process `pi`, which overwrites its command line, so the
//! session it shows and the options to start it again with are read from the
//! signed OSC 7577 report it writes whenever either changes. OSC 7501 says
//! whether it works, waits on the user, or is done.

use crate::agent::{HarnessObservation, PaneReports};
use crate::agent_event::PendingEvent;
pub(crate) use crate::harness::turns::Cursor;
use crate::harness::turns::{begun_by_process, observation, read_log, time, End, Entry, Turn};
use crate::terminal_resume::ResumeReport;
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The agent directory of the Pi process `pid`: its environment's
/// PI_CODING_AGENT_DIR, or `~/.pi/agent`.
pub(crate) fn agent_dir_for(pid: Option<u32>) -> Option<PathBuf> {
    std::env::var_os("WAKTERM_AGENT_PI_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            crate::agent::harness_dir(
                pid,
                "PI_CODING_AGENT_DIR",
                crate::agent::home_dir().map(|home| home.join(".pi").join("agent")),
            )
            .map(crate::harness::turns::expand_home)
        })
}

/// The value of `option` in a Pi command line.
fn option<'a>(argv: &'a [String], option: &str) -> Option<&'a str> {
    argv.iter()
        .position(|arg| arg == option)
        .and_then(|at| argv.get(at + 1))
        .map(String::as_str)
}

fn is_path(session: &str) -> bool {
    session.contains(['/', '\\']) || session.ends_with(".jsonl")
}

/// Whether Pi would take `id` as a session's ID: letters, digits, `-`, `_`
/// and `.`, the first and last a letter or digit.
pub(crate) fn is_session_id(id: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    edge(id.chars().next())
        && edge(id.chars().last())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// The session a file holds, from its name, `<time>_<session ID>.jsonl`.
pub(crate) fn session_id_of(session: &Path) -> Option<String> {
    let (_, id) = session
        .file_name()?
        .to_str()?
        .strip_suffix(".jsonl")?
        .split_once('_')?;
    is_session_id(id).then(|| id.to_string())
}

/// The name Pi gives the folder with a working folder's sessions.
fn sessions_folder_name(cwd: &str) -> String {
    let folder = cwd.strip_prefix(['/', '\\']).unwrap_or(cwd);
    format!("--{}--", folder.replace(['/', '\\', ':'], "-"))
}

/// The file of the session a Pi command line names, looked for in the folder
/// it names or the agent directory `agent_dir`.
fn session_file(argv: &[String], cwd: &str, agent_dir: Option<&Path>) -> Option<PathBuf> {
    let session = option(argv, "--session")?;
    if is_path(session) {
        return Some(Path::new(cwd).join(session));
    }
    let suffix = format!("_{session}.jsonl");
    let in_folder = |folder: &Path| {
        std::fs::read_dir(folder)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(&suffix))
            })
    };
    if let Some(folder) = option(argv, "--session-dir") {
        return in_folder(&Path::new(cwd).join(folder));
    }
    let sessions = option(argv, "--agent-dir")
        .map(PathBuf::from)
        .or_else(|| agent_dir.map(Path::to_path_buf))?
        .join("sessions");
    in_folder(&sessions.join(sessions_folder_name(cwd))).or_else(|| {
        // The folder's name can come from another spelling of the path.
        std::fs::read_dir(&sessions)
            .ok()?
            .flatten()
            .find_map(|folder| in_folder(&folder.path()))
    })
}

/// The command that starts Pi again with the options that restrict or extend
/// it, such as `--tools`, from the command it reports for its session, which
/// keeps the others, such as the model. One opened from outside the folder Pi
/// keeps sessions in is named by its path there, and is found again by its ID
/// with that folder.
pub(crate) fn launch_command(report: &ResumeReport) -> Option<String> {
    let mut argv = report.argv.clone();
    let at = argv.iter().position(|arg| arg == "--session")?;
    let session = argv.get(at + 1)?.clone();
    argv.drain(at..at + 2);
    if is_path(&session) {
        let folder = Path::new(&session).parent()?.to_str()?.to_string();
        if let Some(at) = argv.iter().position(|arg| arg == "--session-dir") {
            argv.drain(at..(at + 2).min(argv.len()));
        }
        argv.splice(1..1, ["--session-dir".to_string(), folder]);
    }
    Some(shell_words::join(&argv))
}

/// Keep a Pi command's options and drop what picks a session or starts a
/// turn. Pi's process name leaves empty words where its command line was.
pub(crate) fn normalize_argv(argv: &mut Vec<String>) {
    const VALUE_OPTIONS: &[&str] = &[
        "--agent-dir",
        "--api-key",
        "--append-system-prompt",
        "--exclude-tools",
        "--extension",
        "--model",
        "--models",
        "--prompt-template",
        "--provider",
        "--session-dir",
        "--skill",
        "--system-prompt",
        "--theme",
        "--thinking",
        "--tools",
        "--tui-mode",
        "--use-theme",
        "-e",
        "-t",
        "-xt",
    ];
    const DROPPED_WITH_VALUE: &[&str] = &[
        "--session",
        "--session-id",
        "--fork",
        "--name",
        "-n",
        "--export",
        "--mode",
    ];
    const DROPPED: &[&str] = &[
        "--continue",
        "-c",
        "--resume",
        "-r",
        "--print",
        "-p",
        "--no-session",
    ];
    const SWITCHES: &[&str] = &[
        "--approve",
        "-a",
        "--no-approve",
        "-na",
        "--no-builtin-tools",
        "-nbt",
        "--no-context-files",
        "-nc",
        "--no-extensions",
        "-ne",
        "--no-mcp",
        "--no-prompt-templates",
        "-np",
        "--no-skills",
        "-ns",
        "--no-themes",
        "--no-tools",
        "-nt",
        "--offline",
        "--verbose",
    ];
    let original = std::mem::take(argv);
    let mut args = original
        .into_iter()
        .filter(|arg| !arg.is_empty())
        .peekable();
    argv.extend(args.next());
    // Under node, as until Pi renames its process, whose first word is Pi's
    // script.
    if argv.first().is_some_and(|program| {
        !crate::agent::is_harness_tui_program(&crate::agent::AgentHarness::Pi, program)
    }) {
        argv.extend(args.next());
    }
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        } else if VALUE_OPTIONS.contains(&arg.as_str()) {
            argv.push(arg);
            argv.extend(args.next());
        } else if DROPPED_WITH_VALUE.contains(&arg.as_str()) {
            args.next();
        } else if arg.starts_with('-') && !DROPPED.contains(&arg.as_str()) {
            // An option Pi does not know is an extension's, and takes the
            // next word as its value unless that is an option or a file.
            let takes_value = !SWITCHES.contains(&arg.as_str()) && !arg.contains('=');
            argv.push(arg);
            if takes_value {
                argv.extend(args.next_if(|value| !value.starts_with(['-', '@'])));
            }
        }
    }
}

/// What a record adds to the session's turns.
fn parse(record: &Value) -> Option<(DateTime<Utc>, Vec<Entry>)> {
    let at = time(record.get("timestamp"))?;
    let id = || record.get("id")?.as_str().map(str::to_string);
    let entries = match record.get("type")?.as_str()? {
        // Something an extension put before the model, with which it can
        // start a turn.
        "custom_message" => vec![Entry::Notice { id: id()? }],
        "message" => {
            let message = record.get("message")?;
            match message.get("role")?.as_str()? {
                // Pi hands the model a message sent during a turn after the
                // tools it is running, and records it then.
                "user" => vec![Entry::Steer {
                    id: id()?,
                    text: text(message.get("content")?),
                }],
                "toolResult" => vec![Entry::Work],
                "assistant" => {
                    let content = message.get("content")?;
                    let calls_tool = content.as_array().is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            block.get("type").and_then(Value::as_str) == Some("toolCall")
                        })
                    });
                    let after = match message.get("stopReason").and_then(Value::as_str) {
                        Some("aborted") => Entry::End(End::Interrupted),
                        Some("error") => Entry::End(End::Failed(
                            message
                                .get("errorMessage")
                                .and_then(Value::as_str)
                                .unwrap_or("Pi's request to the model failed.")
                                .to_string(),
                        )),
                        Some("stop" | "length") if !calls_tool => Entry::End(End::Completed),
                        _ => Entry::Work,
                    };
                    vec![Entry::Reply(text(content)), after]
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((at, entries))
}

/// The text of a message's content, a string or a list of blocks.
fn text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        content => content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text")?.as_str())
            .collect(),
    }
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

/// Observes a Pi session: the one the process reports, else the one a
/// restore or the launch command names, else the one already observed. None
/// while nothing says which session the process shows.
pub(crate) fn observe(
    cwd: &str,
    pid: Option<u32>,
    start_time: Option<u64>,
    launch_cmd: &str,
    preferred_session: Option<&str>,
    exact_session: Option<&str>,
    reports: &PaneReports,
) -> anyhow::Result<Option<HarnessObservation>> {
    let agent_dir = agent_dir_for(pid);
    let named = |argv: &[String], cwd: &str| session_file(argv, cwd, agent_dir.as_deref());
    let session = match &reports.resume {
        Some(report) => named(&report.argv, report.cwd.as_deref().unwrap_or(cwd)),
        None => {
            let launched = shell_words::split(launch_cmd).unwrap_or_default();
            exact_session
                .and_then(|id| {
                    let mut argv = launched.clone();
                    normalize_argv(&mut argv);
                    argv.extend(["--session".to_string(), id.to_string()]);
                    named(&argv, cwd)
                })
                .or_else(|| named(&launched, cwd))
                .or_else(|| preferred_session.map(PathBuf::from))
        }
    };
    let Some(session) = session.filter(|session| session.is_file()) else {
        // Pi reports that a session with no message yet cannot be resumed,
        // and has no file for it.
        return Ok(reports
            .shows_idle()
            .then(HarnessObservation::waiting_for_input));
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
    let source_id = session_id_of(session).context("Pi session file has no session ID")?;
    // The first record is the session's own, also where it was forked from
    // another and holds its messages.
    let entered_at = entered_at.or_else(|| {
        begun_by_process(session, process_started, |first| {
            time(first.get("timestamp"))
        })
    });
    crate::harness::turns::project("pi", "Pi", source_id, cursor, entered_at, |since| {
        read_turns(session, since, process_started, reports, Utc::now())
    })
}

/// The key that stops the Pi process `pid`'s turn, which Pi does not name on
/// its screen while it works: the first one `app.interrupt` has in the
/// `keybindings.json` of its agent directory, Escape unless set there. None
/// when the user took the key away or Wakterm cannot press it.
pub(crate) fn stop_key(pid: Option<u32>, reports: &PaneReports) -> Option<Vec<u8>> {
    let agent_dir = reports
        .resume
        .as_ref()
        .and_then(|report| option(&report.argv, "--agent-dir"))
        .map(PathBuf::from)
        .or_else(|| agent_dir_for(pid))?;
    let bindings = std::fs::read(agent_dir.join("keybindings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let bound = bindings.as_ref().and_then(|bindings| {
        bindings
            .get("app.interrupt")
            // An earlier name, which Pi still takes.
            .or_else(|| bindings.get("interrupt"))
    });
    let key = match bound {
        None => "escape",
        Some(Value::Array(keys)) => keys.first()?.as_str()?,
        Some(key) => key.as_str()?,
    };
    crate::agent::hinted_key_bytes(&key.to_lowercase())
}

/// The text in Pi's input box, read from the pane's visible lines: the lines
/// between the two lowest rules. The upper one can hold Pi's working
/// indicator, and either one a count of lines scrolled out of view. A menu
/// or dialog that replaces the box is drawn between rules too, so its text
/// is returned as the box's.
pub fn input_box(lines: &[wakterm_term::Line]) -> Option<String> {
    let is_rule = |line: &wakterm_term::Line| line.as_str().starts_with('\u{2500}');
    let bottom = lines.iter().rposition(is_rule)?;
    let top = lines[..bottom].iter().rposition(is_rule)?;
    Some(
        lines[top + 1..bottom]
            .iter()
            .map(|line| line.as_str().trim().to_string())
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string(),
    )
}

/// Whether a box's text is Pi's marker for a paste of `prompt`:
/// `[paste #1 +12 lines]`, or `[paste #1 1234 chars]` for a long paste of
/// few lines.
pub(crate) fn shows_paste_of(shown: &str, prompt: &str) -> bool {
    let Some((_, size)) = shown
        .trim()
        .strip_prefix("[paste #")
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|rest| rest.split_once(' '))
    else {
        return false;
    };
    match size.split_once(' ') {
        Some((count, "lines")) => {
            count.strip_prefix('+').and_then(|count| count.parse().ok())
                == Some(prompt.split('\n').count())
        }
        // Pi counts UTF-16 units.
        Some((count, "chars")) => count.parse().ok() == Some(prompt.encode_utf16().count()),
        _ => false,
    }
}

#[cfg(test)]
mod test;
