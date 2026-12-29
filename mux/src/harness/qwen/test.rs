use super::*;
use crate::agent::{AgentHarness, AgentTurnState};
use crate::agent_event::AgentEventKind;
use wakterm_term::program_status::ProgramStatus;

/// A session written by Qwen Code 0.34.0's own recorder: a turn with a tool
/// call and a message sent during it, one that handled a finished background
/// task, and one the user cancelled, which leaves nothing after its input.
const SESSION: &str = include_str!("fixtures/qwen-0.34.0-session.jsonl");
/// The input box Qwen Code 0.34.0 draws.
const BOXES: &str = include_str!("fixtures/qwen-0.34.0-input-boxes.json");

const ID: &str = "6f1c0c52-9f0e-4d8e-8a53-0f4a3c1d2e5b";

fn at(millisecond: i64) -> DateTime<Utc> {
    time(Some(&Value::from("2026-12-29T15:41:29.000Z"))).unwrap()
        + chrono::Duration::milliseconds(millisecond)
}

fn reports(state: &str, since: DateTime<Utc>) -> PaneReports {
    PaneReports {
        status: Some(ProgramStatus {
            state: state.to_string(),
            since: Some(since.into()),
            ..Default::default()
        }),
        resume: None,
    }
}

#[test]
fn a_session_reads_as_its_turns() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(format!("{ID}.jsonl"));
    std::fs::write(&file, SESSION).unwrap();
    let read = |reports: &PaneReports| read_turns(&file, at(0), None, reports, at(9000)).unwrap();
    let turns = read(&reports("idle", at(3000)));
    assert_eq!(
        turns
            .iter()
            .map(|turn| turn.input.as_deref())
            .collect::<Vec<_>>(),
        [Some("Look at @a.txt"), None, Some("Never mind")]
    );
    assert_eq!(turns[0].steers[0].1, "also b.txt");
    assert_eq!(turns[0].replies[0].text, "Looking.");
    assert_eq!(turns[0].final_message().as_deref(), Some("Both done."));
    assert_eq!(turns[1].final_message().as_deref(), Some("It finished."));
    // The cancelled turn ended when Qwen Code reported it did.
    assert_eq!(turns[2].ended, Some((at(3000), End::Interrupted)));

    // The same turn while it runs, and after its request failed.
    assert_eq!(read(&reports("working", at(1130)))[2].ended, None);
    assert_eq!(read(&PaneReports::default())[2].ended, None);
    assert!(matches!(
        read(&reports("error", at(3000)))[2].ended,
        Some((_, End::Failed(_)))
    ));
    // A turn just reported done whose reply is still to be written.
    let just_done = read(&reports("done", at(8900)));
    assert_eq!(just_done[2].ended, None);
}

#[test]
fn a_session_its_process_began_is_reported_from_its_start() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir
        .path()
        .join("6f1c0c52-9f0e-4d8e-8a53-0f4a3c1d2e5b.jsonl");
    let read = |record: &str, process_started: &str| {
        std::fs::write(&file, format!("{record}\n")).unwrap();
        let started = time(Some(&Value::from(process_started)));
        let path = file.to_str().unwrap();
        let (_, events) = project(path, None, None, started, &PaneReports::default()).unwrap();
        events.first().map(|event| event.kind.clone())
    };
    let first = SESSION.lines().next().unwrap();
    let before = "2026-12-29T15:41:00Z";
    assert_eq!(read(first, before), Some(AgentEventKind::TurnStarted));
    assert_eq!(read(first, "2026-12-29T15:42:00Z"), None);
    // A session branched from another holds that one's records.
    let copied = first.replacen('{', r#"{"forkedFrom":{"sessionId":"x"},"#, 1);
    assert_eq!(read(&copied, before), None);
}

#[test]
fn a_turn_with_only_token_counts_after_it_goes_on() {
    let record = serde_json::json!({
        "type": "assistant", "uuid": "a", "timestamp": "2026-12-29T15:41:31.000Z",
        "usageMetadata": {},
    });
    assert_eq!(
        parse(&record).unwrap().1,
        [Entry::Reply(String::new()), Entry::Work]
    );
    let subagent = serde_json::json!({
        "type": "user", "uuid": "a", "timestamp": "2026-12-29T15:41:31.000Z",
        "isSidechain": true, "message": {"parts": [{"text": "x"}]},
    });
    assert!(parse(&subagent).is_none());
}

/// What Qwen Code 0.34.0's own code makes of a prompt with a long paste.
const PASTE: &str = include_str!("fixtures/qwen-0.34.0-collapsed-paste.json");

#[test]
fn a_long_paste_is_read_as_it_was_pasted() {
    let sample: Value = serde_json::from_str(PASTE).unwrap();
    let field = |name: &str| sample[name].as_str().unwrap();
    let (paste, shown, message) = (field("paste"), field("display"), field("message"));
    let sent = format!("Do this: {paste} thanks");
    assert_eq!(with_pastes(shown, message), sent);
    // Where Qwen Code records only the message, each paste is on lines of
    // its own.
    assert_eq!(
        with_pastes(message, message),
        format!("Do this:\n{paste}\nthanks")
    );
    // A message from another agent is one whole paste.
    let alone = message
        .replace("Do this:\n", "")
        .replace("</clipboard-paste>\nthanks", "</clipboard-paste>");
    let record = |display: Option<&str>| {
        parse(&serde_json::json!({
            "type": "user", "uuid": "a", "timestamp": "2026-12-29T15:41:31.000Z",
            "message": {"parts": [{"text": alone}]},
            "systemPayload": display.map(|text| serde_json::json!({"displayText": text})),
        }))
        .unwrap()
        .1
    };
    let input = [Entry::Start {
        id: "a".to_string(),
        text: paste.to_string(),
    }];
    let marker = format!("[Pasted Content {} chars] #2", paste.chars().count());
    assert_eq!(record(Some(&marker)), input);
    assert_eq!(record(None), input);
    // Text that only looks like a paste's marker stays as typed.
    assert_eq!(
        with_pastes(
            "see [Pasted Content 9 chars]",
            "see [Pasted Content 9 chars]"
        ),
        "see [Pasted Content 9 chars]"
    );
}

/// The entry Qwen Code 0.34.0 wrote for a session, for this process.
fn register(home: &Path, start: &str) {
    let entry = serde_json::json!({
        "schemaVersion": 1, "pid": std::process::id(), "procStart": start,
        "pidNs": 4026531836u64, "sessionId": ID, "cwd": "/work/my demo",
        "name": "demo-aa", "startedAt": 1798558863967u64,
        "qwenVersion": "0.34.0", "kind": "tui",
    });
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join(format!("{}.json", std::process::id())),
        entry.to_string(),
    )
    .unwrap();
}

#[test]
fn a_process_shows_the_session_its_entry_names() {
    let home = tempfile::tempdir().unwrap();
    let pid = std::process::id();
    register(home.path(), "0bfc205b-8e03-44f6-a2bd-dab7bec926fd:42");
    let shown = shown_session(home.path(), pid, Some(42)).unwrap();
    assert_eq!(shown.session_id, ID);
    assert_eq!(shown.cwd, "/work/my demo");
    // The entry of an earlier process with the same ID.
    assert!(running_session(home.path(), pid, Some(43)).is_none());
    assert_eq!(project_folder_name("/work/my demo"), "-work-my-demo");
    assert_eq!(project_folder_name("/w/é😀"), "-w----");

    std::fs::write(
        home.path().join("settings.json"),
        r#"{"advanced": {"runtimeOutputDir": "out"}}"#,
    )
    .unwrap();
    assert_eq!(
        output_folders(home.path(), None, "/work"),
        [PathBuf::from("/work/out"), home.path().to_path_buf()]
    );
}

#[test]
fn a_launch_command_keeps_its_options_and_resumes_the_session() {
    let resumed = |launch_cmd: &str| {
        crate::agent::native_resume_command(&AgentHarness::Qwen, launch_cmd, ID)
            .unwrap()
            .get_argv()
            .iter()
            .map(|arg| arg.to_str().unwrap().to_string())
            .collect::<Vec<_>>()
            .join(" ")
    };
    for (launch, kept) in [
        ("qwen", "qwen"),
        ("qwen --model qwen3 -c", "qwen --model qwen3"),
        ("qwen -r 6f1c -y 'fix it'", "qwen -y"),
        (
            "qwen --allowed-tools a b --approval-mode=yolo -i 'go on'",
            "qwen --allowed-tools a b --approval-mode=yolo",
        ),
        (
            "node /home/me/bin/qwen --sandbox --worktree x --add-dir ../a ../b",
            "node /home/me/bin/qwen --sandbox --add-dir ../a ../b",
        ),
        ("qwen --debug --session-id=x -- text", "qwen --debug"),
    ] {
        assert_eq!(resumed(launch), format!("{kept} --resume {ID}"), "{launch}");
    }
    assert_eq!(
        named_session(&format!("qwen -m x --resume {ID}")).as_deref(),
        Some(ID)
    );
    assert_eq!(named_session("qwen --resume a-title"), None);
    assert_eq!(
        session_id_of(Path::new(&format!("/c/{ID}.jsonl"))).as_deref(),
        Some(ID)
    );
    assert_eq!(session_id_of(Path::new("/c/notes.jsonl")), None);
}

#[test]
fn a_turn_qwen_reports_over_waits_on_the_user() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(format!("{ID}.jsonl"));
    std::fs::write(&file, SESSION).unwrap();
    let state = |reports: &PaneReports| {
        let turns = read_turns(&file, at(9000), None, reports, at(9000)).unwrap();
        observation(&file, &turns).turn_state
    };
    assert_eq!(
        state(&reports("working", at(1130))),
        AgentTurnState::WaitingOnAgent
    );
    assert_eq!(
        state(&reports("idle", at(3000))),
        AgentTurnState::WaitingOnUser
    );
}

#[test]
fn the_input_box_is_read_without_its_placeholder() {
    let frames: Value = serde_json::from_str(BOXES).unwrap();
    let frame = |name: &str| frames[name].as_str().unwrap().to_string();
    let hint = "\n  \x1b[38;2;146;146;155m? for shortcuts\x1b[39m";
    let read = |frame: &str| {
        input_box(&crate::harness::testing::screen_after(&format!(
            "A reply.\n\n{frame}{hint}"
        )))
    };
    assert_eq!(read(&frame("empty")).as_deref(), Some(""));
    assert_eq!(read(&frame("yolo")).as_deref(), Some(""));
    assert_eq!(read(&frame("edits")).as_deref(), Some(""));
    assert_eq!(read(&frame("typed")).as_deref(), Some("fix the login"));
    // Shell mode would run a message as a command.
    assert_eq!(read(&frame("shell")), None);
    // A suggested prompt is drawn as the placeholder is, a typed one with the
    // cursor on its first character is not.
    let suggested = frame("empty").replace("Type your message or @path/to/file", "Run the tests");
    assert_eq!(read(&suggested).as_deref(), Some(""));
    let typed = suggested.replace("\x1b[38;2;146;146;155m", "\x1b[38;2;225;225;225m");
    assert_eq!(read(&typed).as_deref(), Some("Run the tests"));

    let prompt = "é".repeat(1200);
    assert!(shows_paste_of("[Pasted Content 1200 chars]", &prompt));
    assert!(shows_paste_of("[Pasted Content 1200 chars] #2", &prompt));
    assert!(!shows_paste_of("[Pasted Content 1201 chars]", &prompt));
}

#[test]
fn a_permission_prompt_names_what_qwen_waits_for() {
    let mut status = reports("blocked", at(0)).status.unwrap();
    status.kind = Some("permission".to_string());
    assert_eq!(
        crate::harness::turns::waiting_for(&status),
        Some("a permission decision")
    );
}
