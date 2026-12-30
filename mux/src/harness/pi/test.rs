use super::*;
use crate::agent::{AgentHarness, AgentObservedTurnOutcome, AgentTurnState};
use crate::agent_event::{AgentEventKind, AgentInputRole};
use wakterm_term::program_status::ProgramStatus;

/// A session written by Pi 1.12.0's own session code with a scripted model:
/// a turn with a tool call and a message sent during it, one whose request
/// failed once and was retried, one stopped with Escape, one an extension
/// started, and one that failed.
const SESSION: &str = include_str!("fixtures/pi-1.12.0-session.jsonl");
/// The states the same run reported.
const STATUS: &str = include_str!("fixtures/pi-1.12.0-status.json");
/// The input box Pi 1.12.0's editor draws.
const BOXES: &str = include_str!("fixtures/pi-1.12.0-input-boxes.json");

const ID: &str = "01a2c274-b086-74d7-859a-d23f1df6de9b";
const FILE: &str = "2026-12-29T15-39-17-000Z_01a2c274-b086-74d7-859a-d23f1df6de9b.jsonl";

fn at(millisecond: i64) -> DateTime<Utc> {
    time(Some(&Value::from("2026-12-29T15:39:17.000Z"))).unwrap()
        + chrono::Duration::milliseconds(millisecond)
}

/// The reports as of `now`.
fn reports(now: DateTime<Utc>) -> PaneReports {
    let states: Vec<Value> = serde_json::from_str(STATUS).unwrap();
    PaneReports {
        status: states
            .iter()
            .map(|state| (time(state.get("at")).unwrap(), state))
            .take_while(|(at, _)| *at <= now)
            .last()
            .map(|(at, state)| ProgramStatus {
                state: state["state"].as_str().unwrap().to_string(),
                message: state
                    .get("message")
                    .map(|message| message.as_str().unwrap().to_string()),
                since: Some(at.into()),
                ..Default::default()
            }),
        resume: None,
    }
}

/// The session's file as it was at `now`.
fn write_as_of(file: &Path, now: DateTime<Utc>) {
    let lines = SESSION
        .lines()
        .filter(|line| {
            let record: Value = serde_json::from_str(line).unwrap();
            time(record.get("timestamp")).unwrap() <= now
        })
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    std::fs::write(file, lines).unwrap();
}

#[test]
fn a_session_reads_as_its_turns() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(FILE);
    std::fs::write(&file, SESSION).unwrap();
    let now = at(5000);
    let turns = read_turns(&file, at(0), None, &reports(now), now).unwrap();
    let summary = turns
        .iter()
        .map(|turn| {
            (
                turn.input.as_deref(),
                turn.steers.len(),
                turn.replies
                    .iter()
                    .map(|reply| reply.text.as_str())
                    .collect::<Vec<_>>(),
                turn.ended.clone().unwrap().1,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        summary,
        [
            (
                Some("Look at both files"),
                1,
                vec!["Looking.", "Both done."],
                End::Completed
            ),
            (
                Some("Try this"),
                0,
                vec!["Answered at the second try."],
                End::Completed
            ),
            (Some("Wait for it"), 0, vec![], End::Interrupted),
            (None, 0, vec![], End::Failed("invalid x-api-key".into())),
            (
                Some("Now fail"),
                0,
                vec![],
                End::Failed("No more faux responses queued".into())
            ),
        ]
    );
}

#[test]
fn events_follow_the_session_as_it_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(FILE);
    let path = file.to_str().unwrap();
    write_as_of(&file, at(0));
    let (mut cursor, events) = project(path, None, None, None, &reports(at(0))).unwrap();
    assert!(events.is_empty());
    // One its own process began is reported from its start.
    let started = |millis| Some(at(0) + chrono::Duration::milliseconds(millis));
    write_as_of(&file, at(100));
    let read = |process_started| {
        let (_, events) = project(path, None, None, process_started, &reports(at(100))).unwrap();
        events.first().map(|event| event.kind.clone())
    };
    assert_eq!(read(started(-5000)), Some(AgentEventKind::TurnStarted));
    assert_eq!(read(started(60_000)), None);
    let mut seen = Vec::new();
    for now in (0..=400).map(at) {
        write_as_of(&file, now);
        let (next, events) = project(path, Some(cursor), None, None, &reports(now)).unwrap();
        cursor = next;
        seen.extend(events);
    }
    let said = seen
        .iter()
        .filter_map(|event| match event.kind {
            AgentEventKind::InputAccepted => Some(match event.input_role.as_ref().unwrap() {
                AgentInputRole::Start => format!("> {}", event.input_text.as_ref().unwrap()),
                _ => format!(">> {}", event.input_text.as_ref().unwrap()),
            }),
            AgentEventKind::AssistantMessage => event.text.clone(),
            AgentEventKind::TurnFinal => Some(format!(
                "= {}{}",
                event.outcome.as_ref().unwrap(),
                event
                    .detail
                    .as_ref()
                    .map(|detail| format!(": {detail}"))
                    .unwrap_or_default()
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    // The request that failed and was retried ended nothing.
    assert_eq!(
        said,
        [
            "> Look at both files",
            "Looking.",
            ">> also the third",
            "Both done.",
            "= completed",
            "> Try this",
            "Answered at the second try.",
            "= completed",
            "> Wait for it",
            "= aborted",
            "= aborted: invalid x-api-key",
            "> Now fail",
            "= aborted: No more faux responses queued",
        ]
    );
}

#[test]
fn a_working_pi_shows_a_running_turn_until_it_reports_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(FILE);
    let observed = |now| {
        write_as_of(&file, now);
        let turns = read_turns(&file, now, None, &reports(now), now).unwrap();
        observation(&file, &turns)
    };
    let running = observed(at(100));
    assert_eq!(running.turn_state, AgentTurnState::WaitingOnAgent);
    // The failed request is tried again.
    assert_eq!(
        observed(at(180)).observed_turn.unwrap().outcome,
        AgentObservedTurnOutcome::Running
    );
    let done = observed(at(230));
    assert_eq!(done.turn_state, AgentTurnState::WaitingOnUser);
    let turn = done.observed_turn.unwrap();
    assert_eq!(turn.outcome, AgentObservedTurnOutcome::Completed);
    assert_eq!(
        turn.final_message.as_deref(),
        Some("Answered at the second try.")
    );
    assert_eq!(observed(at(330)).turn_phase.as_deref(), Some("failed"));
}

fn report(argv: &[&str]) -> PaneReports {
    PaneReports {
        resume: Some(ResumeReport {
            pid: 7,
            resumable_thread: None,
            shown_thread: None,
            argv: argv.iter().map(|arg| arg.to_string()).collect(),
            cwd: Some("/work/demo".to_string()),
        }),
        ..reports(at(5000))
    }
}

#[test]
fn the_session_pi_reports_is_the_one_observed() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().to_str().unwrap();
    let folder = dir.path().join("sessions").join("--work-demo--");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join(FILE);
    std::fs::write(&file, SESSION).unwrap();
    // Another session in the same folder, written later.
    std::fs::write(folder.join("2027-01-01T00-00-00-000Z_other.jsonl"), "").unwrap();
    let find = |reports: &PaneReports| {
        observe("/elsewhere", None, None, "pi", None, None, reports).unwrap()
    };
    let shown = find(&report(&["pi", "--agent-dir", agent_dir, "--session", ID])).unwrap();
    assert_eq!(shown.session_path.as_deref(), file.to_str());
    let by_path = find(&report(&["pi", "--session", file.to_str().unwrap()])).unwrap();
    assert_eq!(by_path.session_path.as_deref(), file.to_str());
    // A new session, which has no file yet, waits for its first message.
    let blank = find(&report(&[])).unwrap();
    assert_eq!(blank.session_path, None);
    assert_eq!(blank.turn_state, AgentTurnState::WaitingOnUser);
    // A restored Pi is looked for by its ID until it reports.
    let launch = format!(
        "pi --agent-dir {} --model opus",
        shell_words::quote(agent_dir)
    );
    let restored = observe(
        "/work/demo",
        None,
        None,
        &launch,
        None,
        Some(ID),
        &PaneReports::default(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(restored.session_path.as_deref(), file.to_str());
    // Nothing says which session a Pi without a report shows.
    let unknown = observe(
        "/work/demo",
        None,
        None,
        "pi",
        None,
        None,
        &PaneReports::default(),
    );
    assert!(unknown.unwrap().is_none());
}

#[test]
fn pi_is_started_again_as_it_was_started() {
    let command = |argv: &[&str]| launch_command(report(argv).resume.as_ref().unwrap());
    let resumed = |launch_cmd: &str| {
        crate::agent::native_resume_command(&AgentHarness::Pi, launch_cmd, ID)
            .map(|command| {
                command
                    .get_argv()
                    .iter()
                    .map(|arg| arg.to_str().unwrap().to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap()
    };
    let launch = command(&["pi", "--session", ID, "--tools", "read,grep", "--no-mcp"]).unwrap();
    assert_eq!(launch, "pi --tools read,grep --no-mcp");
    assert_eq!(
        resumed(&launch),
        format!("pi --tools read,grep --no-mcp --session {ID}")
    );
    // A session opened by its path from elsewhere is found in its folder.
    assert_eq!(
        command(&["pi", "--session", &format!("/other/{FILE}")]).unwrap(),
        "pi --session-dir /other"
    );
    assert_eq!(
        command(&["pi", "--session-dir", "/x", "--session", "/other/s.jsonl"]).unwrap(),
        "pi --session-dir /other"
    );
    assert_eq!(command(&[]), None);
    assert_eq!(
        resumed("node /home/me/bin/pi -c --model opus --plan-file p.md -n demo 'fix it' @a.txt"),
        format!("node /home/me/bin/pi --model opus --plan-file p.md --session {ID}")
    );
    assert_eq!(resumed("pi '' '' ''"), format!("pi --session {ID}"));
    assert!(crate::agent::native_resume_command(&AgentHarness::Pi, "pi", "../x").is_err());
    assert_eq!(session_id_of(Path::new(FILE)).as_deref(), Some(ID));
    assert_eq!(sessions_folder_name("/work/my.demo"), "--work-my.demo--");
}

#[test]
fn the_input_box_is_read_between_its_rules() {
    let frames: Value = serde_json::from_str(BOXES).unwrap();
    let read = |name: &str| {
        let frame = frames[name]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            // The marks Pi turns into the cursor as it writes the screen.
            .replace("\x1b_pi:c\x07", "")
            .replace("\x1b_pi:fc\x07", "\x1b[7m")
            .replace("\x1b_pi:/fc\x07", "\x1b[27m");
        input_box(&crate::harness::testing::screen_after(&format!(
            " A reply.\n\n{frame}\n~/demo (main)\n 0.0%/200k  opus"
        )))
        .unwrap()
    };
    assert_eq!(read("empty"), "");
    assert_eq!(read("typed"), "fix the login");
    assert_eq!(read("lines"), "first\nsecond");
    assert_eq!(read("working"), "next");
    // Taller than the box may grow, with a second paste at its end.
    assert_eq!(
        read("scrolled"),
        "line 4\nline 5\nline 6\nline 7\nline 8\nline 9\nline 10[paste #1 +11 lines]"
    );
    let lines = |count| {
        (1..=count)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(shows_paste_of(&read("paste"), &lines(12)));
    assert!(!shows_paste_of(&read("paste"), &lines(11)));
    assert!(shows_paste_of(&read("chars"), &"x".repeat(1200)));
    assert!(!shows_paste_of("[paste of mine]", "x"));
}

#[test]
fn the_stop_key_is_the_one_the_user_bound() {
    let dir = tempfile::tempdir().unwrap();
    let reports = report(&["pi", "--agent-dir", dir.path().to_str().unwrap()]);
    let key = |bindings: &str| {
        std::fs::write(dir.path().join("keybindings.json"), bindings).unwrap();
        stop_key(None, &reports)
    };
    assert_eq!(stop_key(None, &reports), Some(vec![0x1b]));
    assert_eq!(key(r#"{"app.clear": "ctrl+x"}"#), Some(vec![0x1b]));
    assert_eq!(key(r#"{"app.interrupt": "ctrl+x"}"#), Some(vec![0x18]));
    assert_eq!(
        key(r#"{"app.interrupt": ["ctrl+x", "escape"]}"#),
        Some(vec![0x18])
    );
    assert_eq!(key(r#"{"app.interrupt": []}"#), None);
}
