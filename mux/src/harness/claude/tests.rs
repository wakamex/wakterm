use super::*;
use serde_json::json;

fn read(records: &[Value]) -> Vec<TurnEvent> {
    let mut reader = TurnReader::default();
    records
        .iter()
        .flat_map(|record| reader.record(record))
        .collect()
}

fn prompt(uuid: &str, prompt_id: &str, parent: &str, text: &str) -> Value {
    json!({"type": "user", "uuid": uuid, "parentUuid": parent, "promptId": prompt_id,
        "turnOrigin": "human", "message": {"content": text}})
}

fn reply(uuid: &str, parent: &str, text: &str) -> Value {
    json!({"type": "assistant", "uuid": uuid, "parentUuid": parent,
        "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": text}]}})
}

fn duration(uuid: &str, parent: &str) -> Value {
    json!({"type": "system", "subtype": "turn_duration", "uuid": uuid, "parentUuid": parent})
}

fn summary(uuid: &str, parent: &str, prevented: bool) -> Value {
    json!({"type": "system", "subtype": "stop_hook_summary", "uuid": uuid, "parentUuid": parent,
        "preventedContinuation": prevented})
}

fn ends(events: &[TurnEvent]) -> Vec<(String, TurnEnd)> {
    events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::Ended { prompt_id, end, .. } => Some((prompt_id.clone(), end.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn a_turn_ends_at_its_own_turn_duration_with_its_reply() {
    let events = read(&[
        prompt("u1", "p1", "root", "hello"),
        reply("a1", "u1", "hi"),
        duration("d1", "a1"),
    ]);
    assert_eq!(
        events.last(),
        Some(&TurnEvent::Ended {
            prompt_id: "p1".into(),
            opening_uuid: "u1".into(),
            end: TurnEnd::Completed,
            source: EndSource::TurnDuration,
            text: Some("hi".into())
        })
    );
}

#[test]
fn input_claude_absorbs_mid_turn_steers_it_and_input_it_holds_starts_the_next() {
    let events = read(&[
        prompt("u1", "p1", "root", "look at the logs"),
        json!({"type": "queue-operation", "operation": "enqueue", "content": "the mux ones"}),
        json!({"type": "user", "uuid": "t1", "parentUuid": "u1", "promptId": "p1",
            "message": {"content": [{"type": "tool_result", "content": "ok"}]}}),
        json!({"type": "queue-operation", "operation": "remove", "reason": "absorbed_mid_turn",
            "content": "the mux ones"}),
        json!({"type": "attachment", "uuid": "q1", "parentUuid": "t1",
            "attachment": {"type": "queued_command", "prompt": "the mux ones"}}),
        reply("a1", "q1", "done"),
        json!({"type": "queue-operation", "operation": "enqueue", "content": "and next"}),
        duration("d1", "a1"),
        json!({"type": "queue-operation", "operation": "dequeue"}),
        prompt("u2", "p2", "d1", "and next"),
    ]);
    assert!(events.contains(&TurnEvent::InputAccepted {
        prompt_id: "p1".into(),
        role: InputRole::Steer,
        text: "the mux ones".into()
    }));
    assert_eq!(ends(&events), [("p1".to_string(), TurnEnd::Completed)]);
    assert!(events.contains(&TurnEvent::Started {
        prompt_id: "p2".into(),
        opening_uuid: "u2".into(),
        origin: "human".into(),
        degraded: false
    }));
}

#[test]
fn an_interruption_an_api_error_and_a_replaced_prompt_each_end_their_turn() {
    let events = read(&[
        prompt("u1", "p1", "root", "wait"),
        json!({"type": "user", "uuid": "i1", "parentUuid": "u1", "promptId": "p1",
            "message": {"content": [{"type": "text", "text": "[Request interrupted by user]"}]}}),
        prompt("u2", "p2", "i1", "check the deploy"),
        json!({"type": "assistant", "uuid": "e1", "parentUuid": "u2", "isApiErrorMessage": true,
            "message": {"content": [{"type": "text", "text": "Login expired"}]}}),
        prompt("u3", "p3", "e1", "yes"),
        // Typed again before Claude replied: a sibling of the first.
        prompt("u4", "p4", "e1", "yes but do it yourself"),
    ]);
    assert_eq!(
        ends(&events),
        [
            ("p1".to_string(), TurnEnd::Interrupted),
            (
                "p2".to_string(),
                TurnEnd::ProviderError("Login expired".into())
            ),
            ("p3".to_string(), TurnEnd::Superseded),
        ]
    );
}

#[test]
fn a_local_command_is_no_turn_and_a_late_turn_duration_ends_nothing_twice() {
    let events = read(&[
        json!({"type": "user", "uuid": "c1", "parentUuid": "root", "promptId": "pc",
            "message": {"content": "<command-name>/model</command-name>"}}),
        json!({"type": "user", "uuid": "c2", "parentUuid": "c1", "promptId": "pc",
            "message": {"content": "<local-command-stdout>Set model</local-command-stdout>"}}),
        prompt("u1", "p1", "c2", "hello"),
        reply("a1", "u1", "hi"),
        prompt("u2", "p2", "a1", "again"),
        // p1's turn_duration, deferred past the next prompt.
        duration("d1", "a1"),
    ]);
    assert!(!events
        .iter()
        .any(|event| matches!(event, TurnEvent::Started { prompt_id, .. } if prompt_id == "pc")));
    assert_eq!(
        ends(&events),
        [("p1".to_string(), TurnEnd::CauseUnrecorded)]
    );
}

/// Replays every interactive Claude transcript on this machine changed in
/// the last six days through the reader, and reports how turns end, by
/// cause and Claude Code version, and whether a reader seeded from the last
/// record that opens a turn agrees with one that read the whole file. Run by
/// hand: `cargo test -p mux --lib replay_claude_transcripts -- --ignored
/// --nocapture`.
#[test]
#[ignore]
fn replay_claude_transcripts() {
    use std::collections::BTreeMap;
    let root = crate::agent::home_dir().unwrap().join(".claude/projects");
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(6 * 86400);
    let mut ends: BTreeMap<(String, String), usize> = BTreeMap::new();
    let (mut files, mut turns, mut open_at_end, mut checkpoints, mut seed_disagreements) =
        (0, 0, 0, 0, 0);
    for project in std::fs::read_dir(&root).unwrap().flatten() {
        let Ok(entries) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl")
                || entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .map_or(true, |m| m < cutoff)
            {
                continue;
            }
            let records: Vec<Value> = std::fs::read_to_string(&path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            if !records
                .iter()
                .take(50)
                .any(|r| r.get("entrypoint").and_then(Value::as_str) == Some("cli"))
            {
                continue;
            }
            files += 1;
            let mut reader = TurnReader::default();
            let mut version = String::new();
            let mut last_opening = 0;
            for (index, record) in records.iter().enumerate() {
                if let Some(v) = record.get("version").and_then(Value::as_str) {
                    version = if v >= "2.1.330" {
                        "2.1.330 on".into()
                    } else {
                        "older".into()
                    };
                }
                if record.get("turnOrigin").is_some_and(|o| !o.is_null()) {
                    last_opening = index;
                }
                for event in reader.record(record) {
                    match event {
                        TurnEvent::Started { .. } => turns += 1,
                        TurnEvent::Ended { end, .. } => {
                            let cause = match end {
                                TurnEnd::ProviderError(_) => "ProviderError".to_string(),
                                other => format!("{other:?}"),
                            };
                            *ends.entry((version.clone(), cause)).or_default() += 1;
                        }
                        _ => {}
                    }
                }
                // Every 400 records, a reader seeded at the last opening
                // record must see the same open turn.
                if index % 400 == 399 && last_opening > 0 {
                    checkpoints += 1;
                    let mut seeded = TurnReader::default();
                    for record in &records[last_opening..=index] {
                        seeded.record(record);
                    }
                    if seeded.open_turn() != reader.open_turn() {
                        seed_disagreements += 1;
                        println!(
                            "  seed disagreement in {} at record {index}: full {:?}, seeded {:?}",
                            path.display(),
                            reader.open_turn(),
                            seeded.open_turn()
                        );
                    }
                }
            }
            if reader.open_turn().is_some() {
                open_at_end += 1;
            }
        }
    }
    println!("files {files}, turns started {turns}, open at the file's end {open_at_end}");
    for ((version, cause), count) in &ends {
        println!("  ended {cause} ({version}): {count}");
    }
    println!("seed checkpoints {checkpoints}, disagreements {seed_disagreements}");
}

#[test]
fn the_journal_ends_a_turn_with_its_stop_reply_or_api_error() {
    let mut reader = TurnReader::default();
    reader.record(&prompt("u1", "p1", "root", "hello"));
    // A Stop stands once its run's stop_hook_summary shows no block.
    assert!(reader
        .journal(&json!({"hook_event_name": "Stop", "prompt_id": "p1",
            "last_assistant_message": "hi there"}))
        .is_empty());
    let events = reader.record(&summary("s1", "u1", false));
    assert_eq!(
        events,
        [TurnEvent::Ended {
            prompt_id: "p1".into(),
            opening_uuid: "u1".into(),
            end: TurnEnd::Completed,
            source: EndSource::StopHook,
            text: Some("hi there".into())
        }]
    );
    // Its turn_duration then changes nothing.
    assert!(reader.record(&duration("d1", "s1")).is_empty());
    reader.record(&prompt("u2", "p2", "d1", "again"));
    let events = reader.journal(&json!({"hook_event_name": "StopFailure", "prompt_id": "p2",
        "error": "rate_limit"}));
    assert_eq!(
        ends(&events),
        [(
            "p2".to_string(),
            TurnEnd::ProviderError("rate_limit".into())
        )]
    );
    // A journal event for a turn the transcript has not shown is left alone.
    assert!(reader
        .journal(&json!({"hook_event_name": "Stop", "prompt_id": "p9"}))
        .is_empty());
}

#[test]
fn a_blocked_stop_continues_the_turn_and_a_prevented_one_ends_it() {
    let mut reader = TurnReader::default();
    reader.record(&prompt("u1", "p1", "root", "work"));
    let stop = |reply: &str| {
        json!({"hook_event_name": "Stop", "prompt_id": "p1",
        "last_assistant_message": reply})
    };
    // A stop hook blocks the first stop: Claude writes its feedback, and the
    // run's summary ends nothing.
    assert!(reader.journal(&stop("first")).is_empty());
    let feedback = json!({"type": "user", "uuid": "f1", "parentUuid": "u1", "promptId": "p1",
        "isMeta": true, "hookText": true,
        "message": {"content": [{"type": "text", "text": "Stop hook feedback: keep going"}]}});
    assert!(reader.record(&feedback).is_empty());
    assert!(reader.record(&summary("s1", "f1", false)).is_empty());
    assert_eq!(reader.open_turn(), Some("p1"));
    // The continued turn's stop stands.
    reader.journal(&stop("second"));
    let events = reader.record(&summary("s2", "s1", false));
    assert!(
        matches!(&events[..], [TurnEvent::Ended { end: TurnEnd::Completed, text: Some(text), .. }]
        if text == "second")
    );
    // A hook that prevents continuation ends the turn.
    reader.record(&prompt("u2", "p2", "s2", "more"));
    let events = reader.record(&summary("s3", "u2", true));
    assert_eq!(ends(&events), [("p2".to_string(), TurnEnd::StoppedByHook)]);
}

#[test]
fn a_stop_before_its_turn_is_on_record_waits_and_a_pending_stop_ends_its_turn() {
    let mut reader = TurnReader::default();
    // The journal can run ahead of the transcript.
    assert!(reader
        .journal(
            &json!({"hook_event_name": "StopFailure", "prompt_id": "p1", "error": "rate_limit"})
        )
        .is_empty());
    let events = reader.record(&prompt("u1", "p1", "root", "hello"));
    assert_eq!(
        ends(&events),
        [(
            "p1".to_string(),
            TurnEnd::ProviderError("rate_limit".into())
        )]
    );
    // Claude can open the next turn before its stop's records: a turn whose
    // Stop is in ends as completed.
    reader.record(&prompt("u2", "p2", "u1", "again"));
    reader.journal(&json!({"hook_event_name": "Stop", "prompt_id": "p2"}));
    let events = reader.record(&prompt("u3", "p3", "u2", "next"));
    assert!(matches!(
        &events[..],
        [
            TurnEvent::Ended {
                end: TurnEnd::Completed,
                source: EndSource::StopHook,
                ..
            },
            ..
        ]
    ));
}

#[test]
fn compact_is_no_turn() {
    let events = read(&[
        json!({"type": "user", "uuid": "c1", "parentUuid": "root", "promptId": "pc",
            "message": {"content": "<command-name>/compact</command-name>"}}),
        json!({"type": "user", "uuid": "c2", "parentUuid": "c1", "promptId": "pc",
            "isCompactSummary": true, "message": {"content": "This session is being continued"}}),
        json!({"type": "user", "uuid": "c3", "parentUuid": "c2", "promptId": "pc",
            "message": {"content": "<local-command-stdout>Compacted</local-command-stdout>"}}),
    ]);
    assert!(events.is_empty());
}

#[test]
fn versions_compare_by_their_numbers() {
    assert!(version_at_least("2.1.330", "2.1.330"));
    assert!(version_at_least("2.1.332", "2.1.330"));
    assert!(!version_at_least("2.1.33", "2.1.330"));
    assert!(!version_at_least("2.1.29", "2.1.330"));
}
