//! Runs the Claude turn reader beside the current one, without acting on it:
//! every few seconds it reads what each Claude agent's transcript and hook
//! journal gained, and logs the turn events the reader reports to
//! `claude-shadow/<agent ID>.jsonl` in Wakterm's data folder, to be compared
//! with the events the current reader records before the reader replaces it.

use super::{TurnEvent, TurnReader};
use crate::agent::AgentHarness;
use crate::Mux;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(2);

struct AgentShadow {
    transcript: PathBuf,
    transcript_offset: u64,
    journal: Option<PathBuf>,
    journal_offset: u64,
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
    for agent in mux.list_agents_cached() {
        let (AgentHarness::Claude, Some(path)) = (
            &agent.runtime.harness,
            agent.runtime.session_path.as_deref(),
        ) else {
            continue;
        };
        let agent_id = agent.metadata.agent_id.clone();
        let journal = mux
            .pane_token(agent.pane_id)
            .map(|token| crate::claude_hooks::journal_dir().join(format!("{token}.jsonl")));
        let path = PathBuf::from(path);
        // A session followed for the first time, or moved to a new file, is
        // read from where it stands.
        let state = agents
            .entry(agent_id.clone())
            .and_modify(|state| {
                if state.transcript != path {
                    *state = AgentShadow::at_end(&path, journal.clone());
                }
            })
            .or_insert_with(|| AgentShadow::at_end(&path, journal.clone()));
        let mut events = Vec::new();
        for line in new_lines(&state.transcript, &mut state.transcript_offset) {
            if let Ok(record) = serde_json::from_str::<Value>(&line) {
                events.extend(state.reader.record(&record));
            }
        }
        if let Some(journal) = state.journal.clone() {
            for line in new_lines(&journal, &mut state.journal_offset) {
                if let Ok(event) = serde_json::from_str::<Value>(&line) {
                    events.extend(state.reader.journal(&event));
                }
            }
        }
        if !events.is_empty() {
            log(&dir, &agent_id, &events);
        }
    }
}

impl AgentShadow {
    fn at_end(transcript: &Path, journal: Option<PathBuf>) -> Self {
        let len = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
        Self {
            transcript: transcript.to_path_buf(),
            transcript_offset: len(transcript),
            journal_offset: journal.as_deref().map_or(0, len),
            journal,
            reader: TurnReader::default(),
        }
    }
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

fn log(dir: &Path, agent_id: &str, events: &[TurnEvent]) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{agent_id}.jsonl")))
    else {
        return;
    };
    let at = chrono::Utc::now().to_rfc3339();
    let lines: String = events
        .iter()
        .map(|event| {
            format!(
                "{}\n",
                serde_json::json!({"at": at, "agent_id": agent_id, "event": format!("{event:?}")})
            )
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
}
