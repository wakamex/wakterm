//! Runs the Claude turn reader beside the current one, without acting on it:
//! every few seconds it reads what each Claude agent's transcript and hook
//! journal gained, and logs the turn events the reader reports to
//! `claude-shadow/<agent ID>.jsonl` in Wakterm's data folder, to be compared
//! with the events the current reader records before the reader replaces it.
//! A turn is matched across the two by its transcript and the `uuid` of the
//! record that opened it, which the current reader uses as the turn's ID.

use super::{TurnEvent, TurnReader};
use crate::agent::AgentHarness;
use crate::Mux;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(2);
/// How far back from a transcript's end its last opening record is looked
/// for when a session is first followed.
const SEED_BYTES: u64 = 8 * 1024 * 1024;
/// A log larger than this moves aside to `<agent ID>.jsonl.1`.
const LOG_LIMIT_BYTES: u64 = 16 * 1024 * 1024;

struct AgentShadow {
    transcript: PathBuf,
    transcript_offset: u64,
    journal: Option<PathBuf>,
    journal_offset: u64,
    /// Whether the journal holds `SessionStart` for this transcript's
    /// session, which shows its hooks run.
    journal_proven: bool,
    version: Option<String>,
    reader: TurnReader,
}

/// Starts the shadow reader on a thread of its own, for as long as the
/// process runs.
pub fn start() {
    let _ = std::thread::Builder::new()
        .name("claude-shadow".to_string())
        .spawn(|| {
            let mut agents = HashMap::new();
            loop {
                std::thread::sleep(INTERVAL);
                if let Some(mux) = Mux::try_get() {
                    follow(&mux, &mut agents);
                }
            }
        });
}

fn follow(mux: &Mux, agents: &mut HashMap<String, AgentShadow>) {
    let dir = config::DATA_DIR.join("claude-shadow");
    let mut seen = Vec::new();
    for agent in mux.list_agents_cached() {
        let (AgentHarness::Claude, Some(path)) = (
            &agent.runtime.harness,
            agent.runtime.session_path.as_deref(),
        ) else {
            continue;
        };
        let agent_id = agent.metadata.agent_id.clone();
        seen.push(agent_id.clone());
        let journal = mux
            .pane_token(agent.pane_id)
            .map(|token| crate::claude_hooks::journal_dir().join(format!("{token}.jsonl")));
        let path = PathBuf::from(path);
        let state = match agents.get_mut(&agent_id) {
            Some(state) if state.transcript == path => state,
            // A session that moved to a new file, as after /clear, is read
            // from that file's start.
            Some(_) => {
                agents.insert(agent_id.clone(), AgentShadow::new(&path, journal, 0));
                agents.get_mut(&agent_id).unwrap()
            }
            // A session followed for the first time is read from its last
            // opening record, so a running turn is seen whole.
            None => {
                let start = last_opening_offset(&path);
                agents.insert(agent_id.clone(), AgentShadow::new(&path, journal, start));
                agents.get_mut(&agent_id).unwrap()
            }
        };
        let mut logged = Vec::new();
        // The journal first, so that a Stop is in before the transcript's
        // next turn can end its turn without one.
        if let Some(journal) = state.journal.clone() {
            let session = session_id(&path);
            for line in new_lines(&journal, &mut state.journal_offset) {
                let Ok(event) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if is_session_start(&event, &session) {
                    state.journal_proven = true;
                }
                logged.extend(
                    state.reader.journal(&event).into_iter().map(|event| {
                        (event, state.reader.last_at().map(str::to_string), "journal")
                    }),
                );
            }
        }
        for line in new_lines(&state.transcript, &mut state.transcript_offset) {
            let Ok(record) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(version) = record.get("version").and_then(Value::as_str) {
                state.version = Some(version.to_string());
            }
            logged.extend(state.reader.record(&record).into_iter().map(|event| {
                (
                    event,
                    state.reader.last_at().map(str::to_string),
                    "transcript",
                )
            }));
        }
        if !logged.is_empty() {
            log(&dir, &agent_id, state, &logged);
        }
    }
    agents.retain(|agent_id, _| seen.contains(agent_id));
}

impl AgentShadow {
    fn new(transcript: &Path, journal: Option<PathBuf>, start: u64) -> Self {
        // Claude records its session's start in the journal as it starts,
        // which can be before the reader first follows the session.
        let journal_proven = journal
            .as_deref()
            .is_some_and(|journal| journal_has_session_start(journal, &session_id(transcript)));
        Self {
            transcript: transcript.to_path_buf(),
            transcript_offset: start,
            journal_offset: journal.as_deref().map_or(0, |path| {
                std::fs::metadata(path).map_or(0, |meta| meta.len())
            }),
            journal,
            journal_proven,
            version: None,
            reader: TurnReader::default(),
        }
    }
}

/// A transcript's session ID: its file name, `<session ID>.jsonl`.
fn session_id(transcript: &Path) -> String {
    transcript
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_string()
}

fn is_session_start(event: &Value, session: &str) -> bool {
    event.get("hook_event_name").and_then(Value::as_str) == Some("SessionStart")
        && event.get("session_id").and_then(Value::as_str) == Some(session)
}

/// Whether the journal holds `SessionStart` for the session.
fn journal_has_session_start(journal: &Path, session: &str) -> bool {
    std::fs::read_to_string(journal).is_ok_and(|text| {
        text.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|event| is_session_start(&event, session))
        })
    })
}

/// The offset of the last record with `turnOrigin` in the transcript's last
/// `SEED_BYTES`, or the transcript's end when there is none.
fn last_opening_offset(path: &Path) -> u64 {
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0;
    };
    let len = file.metadata().map_or(0, |meta| meta.len());
    let start = len.saturating_sub(SEED_BYTES);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return len;
    }
    let mut offset = start;
    let mut last = None;
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        if line.ends_with(b"\n")
            && serde_json::from_slice::<Value>(line)
                .ok()
                .and_then(|record| record.get("turnOrigin").cloned())
                .is_some_and(|origin| !origin.is_null())
        {
            last = Some(offset);
        }
        offset += line.len() as u64;
    }
    last.unwrap_or(len)
}

/// The complete lines a file gained after `offset`, which moves past them.
/// A file that shrank, such as a journal moved aside, is read from its
/// start.
fn new_lines(path: &Path, offset: &mut u64) -> Vec<String> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map_or(0, |meta| meta.len());
    if len < *offset {
        *offset = 0;
    }
    if file.seek(SeekFrom::Start(*offset)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.take(len - *offset).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let Some(complete) = bytes.iter().rposition(|&byte| byte == b'\n') else {
        return Vec::new();
    };
    *offset += complete as u64 + 1;
    String::from_utf8_lossy(&bytes[..complete])
        .lines()
        .map(str::to_string)
        .collect()
}

/// A text's length and hash, so that logs hold no message or reply.
fn digest(text: &str) -> Value {
    json!({"len": text.len(), "sha256": format!("{:x}", Sha256::digest(text.as_bytes()))})
}

fn entry(event: &TurnEvent) -> Value {
    match event {
        TurnEvent::Started {
            prompt_id,
            opening_uuid,
            origin,
            degraded,
        } => json!({"kind": "started", "prompt_id": prompt_id, "opening_uuid": opening_uuid,
            "origin": origin, "degraded": degraded}),
        TurnEvent::InputAccepted {
            prompt_id,
            role,
            text,
        } => json!({"kind": "input", "prompt_id": prompt_id, "role": format!("{role:?}"),
            "text": digest(text)}),
        TurnEvent::Ended {
            prompt_id,
            opening_uuid,
            end,
            source,
            text,
        } => {
            let (end, detail) = match end {
                super::TurnEnd::ProviderError(detail) => {
                    ("ProviderError".to_string(), Some(detail))
                }
                other => (format!("{other:?}"), None),
            };
            json!({"kind": "ended", "prompt_id": prompt_id, "opening_uuid": opening_uuid,
                "end": end, "detail": detail, "source": format!("{source:?}"),
                "text": text.as_deref().map(digest)})
        }
    }
}

fn log(
    dir: &Path,
    agent_id: &str,
    state: &AgentShadow,
    events: &[(TurnEvent, Option<String>, &str)],
) {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    if builder.create(dir).is_err() {
        return;
    }
    let path = dir.join(format!("{agent_id}.jsonl"));
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > LOG_LIMIT_BYTES) {
        let _ = std::fs::rename(&path, path.with_extension("jsonl.1"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let Ok(mut file) = options.open(&path) else {
        return;
    };
    let logged_at = chrono::Utc::now().to_rfc3339();
    let lines: String = events
        .iter()
        .map(|(event, written_at, channel)| {
            let mut line = entry(event);
            line["agent_id"] = agent_id.into();
            line["transcript"] = state.transcript.to_string_lossy().into_owned().into();
            line["version"] = state.version.clone().into();
            line["journal_proven"] = state.journal_proven.into();
            line["read_from"] = (*channel).into();
            line["written_at"] = written_at.clone().into();
            line["logged_at"] = logged_at.clone().into();
            format!("{line}\n")
        })
        .collect();
    let _ = file.write_all(lines.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_new_lines_are_read_and_a_shrunk_file_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "one\ntw").unwrap();
        let mut offset = 0;
        assert_eq!(new_lines(&path, &mut offset), ["one"]);
        std::fs::write(&path, "one\ntwo\n").unwrap();
        assert_eq!(new_lines(&path, &mut offset), ["two"]);
        assert!(new_lines(&path, &mut offset).is_empty());
        std::fs::write(&path, "new\n").unwrap();
        assert_eq!(new_lines(&path, &mut offset), ["new"]);
    }

    #[test]
    fn a_journal_with_the_sessions_start_proves_it() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("pane.jsonl");
        std::fs::write(
            &journal,
            "{\"hook_event_name\":\"SessionStart\",\"session_id\":\"s1\"}\n\
             {\"hook_event_name\":\"Stop\",\"session_id\":\"s2\"}\n",
        )
        .unwrap();
        let transcript = |session: &str| dir.path().join(format!("{session}.jsonl"));
        assert!(AgentShadow::new(&transcript("s1"), Some(journal.clone()), 0).journal_proven);
        assert!(!AgentShadow::new(&transcript("s2"), Some(journal), 0).journal_proven);
        assert!(!AgentShadow::new(&transcript("s1"), None, 0).journal_proven);
    }

    #[test]
    fn a_session_is_first_read_from_its_last_opening_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let first = "{\"turnOrigin\":\"human\",\"n\":1}\n";
        let tool = "{\"turnOrigin\":null,\"n\":2}\n";
        let second = "{\"turnOrigin\":\"human\",\"n\":3}\n";
        std::fs::write(&path, format!("{first}{tool}{second}{tool}")).unwrap();
        assert_eq!(
            last_opening_offset(&path),
            (first.len() + tool.len()) as u64
        );
        let empty = dir.path().join("empty.jsonl");
        std::fs::write(&empty, tool).unwrap();
        assert_eq!(last_opening_offset(&empty), tool.len() as u64);
    }
}
