use super::*;

/// Writes a session store shaped as Grok 2.0.25 writes one.
pub(crate) struct Session {
    pub database: PathBuf,
    connection: Connection,
    turns: Vec<Vec<u8>>,
}

fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
    bytes
}

fn number(field: u64, value: u64) -> Vec<u8> {
    [varint(field << 3), varint(value)].concat()
}

fn bytes(field: u64, value: &[u8]) -> Vec<u8> {
    [
        varint(field << 3 | 2),
        varint(value.len() as u64),
        value.to_vec(),
    ]
    .concat()
}

const START: u64 = 1_798_322_000_000_000;

fn at(second: u64) -> DateTime<Utc> {
    Utc.timestamp_micros((START + second * 1_000_000) as i64)
        .unwrap()
}

const SESSION: &str = "adaa129a-fc13-4d05-9e7c-69de4c12adb6";

impl Session {
    pub fn new(home: &Path) -> Self {
        let database = session_database(home, SESSION);
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        let connection = Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "create table ItemTable (key text unique on conflict replace, value blob);
                 create table cursorDiskKV (key text unique on conflict replace, value blob);",
            )
            .unwrap();
        Self {
            database,
            connection,
            turns: Vec::new(),
        }
    }

    fn put(&self, value: &[u8]) -> Vec<u8> {
        use sha2::Digest;
        let hash = sha2::Sha256::digest(value).to_vec();
        self.connection
            .execute(
                "insert into cursorDiskKV values (?1, ?2)",
                rusqlite::params![Store::key(&hash), value],
            )
            .unwrap();
        hash
    }

    /// Starts a turn with `text` at `second`, with extra user fields.
    pub fn user(&mut self, id: &str, text: &str, second: u64, extra: &[u8]) {
        let user = [
            bytes(1, text.as_bytes()),
            bytes(2, id.as_bytes()),
            number(1003, START + second * 1_000_000),
            extra.to_vec(),
        ]
        .concat();
        let user = self.put(&user);
        self.turns.push(bytes(1, &user));
        self.save();
    }

    fn step(&mut self, step: &[u8]) {
        let step = self.put(step);
        self.turns.last_mut().unwrap().extend(bytes(2, &step));
        self.save();
    }

    pub fn reply(&mut self, text: &str, second: u64) {
        let reply = [
            bytes(1, text.as_bytes()),
            number(1001, START + second * 1_000_000),
        ]
        .concat();
        self.step(&bytes(1, &reply));
    }

    fn tool(&mut self) {
        self.step(&bytes(2, b"\xff not read"));
    }

    pub fn end(&mut self, outcome: u64, detail: &str, second: u64) {
        let settled = [
            bytes(1, b"turn"),
            number(2, outcome),
            bytes(3, detail.as_bytes()),
            number(9, START / 1000 + second * 1000),
        ]
        .concat();
        let record = bytes(5, &settled);
        self.turns.last_mut().unwrap().extend(bytes(1000, &record));
        self.save();
    }

    /// Records that the turn's run ended, as Grok does before it asks the
    /// Stop hooks and records the turn's end.
    fn run_end(&mut self, status: u64, second: u64) {
        let run = [
            bytes(1, b"run"),
            number(2, status),
            number(4, START / 1000 + second * 1000),
        ]
        .concat();
        self.turns.last_mut().unwrap().extend(bytes(17, &run));
        self.save();
    }

    fn save(&self) {
        let root: Vec<u8> = self
            .turns
            .iter()
            .flat_map(|turn| bytes(8, &self.put(&bytes(1, turn))))
            .collect();
        let root = Store::key(&self.put(&root));
        let root = root.strip_prefix("agentKv:blob:").unwrap();
        self.connection
            .execute(
                "insert into ItemTable values ('agentHost:sessionManifest', ?1)",
                [serde_json::json!({ "latestRootBlobIdHex": root }).to_string()],
            )
            .unwrap();
    }

    fn project(&self, cursor: Option<Cursor>) -> (Cursor, Vec<String>) {
        self.project_since(cursor, None, None)
    }

    fn project_since(
        &self,
        cursor: Option<Cursor>,
        entered_at: Option<DateTime<Utc>>,
        process_started: Option<DateTime<Utc>>,
    ) -> (Cursor, Vec<String>) {
        let (cursor, events) = project(
            self.database.to_str().unwrap(),
            cursor,
            entered_at,
            process_started,
        )
        .unwrap();
        let events = events
            .into_iter()
            .map(|event| {
                let detail = event
                    .outcome
                    .into_iter()
                    .chain(event.turn_state)
                    .chain(event.text)
                    .chain(event.input_role.map(|role| format!("{role:?}")))
                    .chain(event.reason)
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{:?} {detail}", event.kind).trim().to_string()
            })
            .collect();
        (cursor, events)
    }
}

#[test]
fn a_turn_is_reported_from_its_input_to_its_end() {
    let home = tempfile::tempdir().unwrap();
    let mut session = Session::new(home.path());
    // Opened, with no turn yet.
    let (cursor, events) = session.project(None);
    assert_eq!(events, Vec::<String>::new());
    session.user("one", "do it", 1, &[]);
    session.reply("On it.", 2);
    session.tool();
    let (cursor, events) = session.project(Some(cursor));
    assert_eq!(
        events,
        [
            "TurnStarted",
            "InputAccepted Start",
            "TurnStateChanged waiting_on_agent",
            "AssistantMessage On it.",
        ]
    );
    // Read again with nothing new.
    assert_eq!(session.project(Some(cursor.clone())).1.len(), 0);
    session.reply("Done.", 5);
    session.end(1, "", 6);
    let (cursor, events) = session.project(Some(cursor));
    assert_eq!(
        events,
        [
            "AssistantMessage Done.",
            "TurnFinal completed Done.",
            "TurnStateChanged waiting_on_user",
        ]
    );
    assert_eq!(session.project(Some(cursor.clone())).1.len(), 0);

    // An error ends a turn, and a cancelled one has no final message.
    session.user("two", "again", 10, &[]);
    session.end(3, "out of credits", 11);
    session.user("three", "more", 20, &[]);
    session.reply("Looking.", 21);
    session.end(2, "", 22);
    let (_, events) = session.project(Some(cursor));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("TurnFinal"))
            .collect::<Vec<_>>(),
        ["TurnFinal aborted provider_error", "TurnFinal aborted"]
    );
    let turns = read_turns(&session.database, Utc::now(), None, Utc::now()).unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(
        turns[0].ended,
        Some((at(11), End::Failed("out of credits".to_string())))
    );
}

#[test]
fn a_steer_joins_its_turn_and_a_task_notice_is_not_input() {
    let home = tempfile::tempdir().unwrap();
    let mut session = Session::new(home.path());
    let (cursor, _) = session.project(None);
    session.user("one", "do it", 1, &[]);
    session.reply("On it.", 2);
    session.user("steer", "and this", 3, &number(24, 1));
    session.reply("Both done.", 4);
    session.end(1, "", 5);
    session.user("notice", "task finished", 6, &number(5, 1));
    session.reply("Seen.", 7);
    let turns = read_turns(&session.database, at(0), None, Utc::now()).unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].steers, [(at(3), "and this".to_string())]);
    assert_eq!(turns[0].final_message().as_deref(), Some("Both done."));
    assert_eq!(turns[1].input, None);
    let (_, events) = session.project(Some(cursor));
    assert_eq!(
        events,
        [
            "TurnStarted",
            "InputAccepted Start",
            "TurnStateChanged waiting_on_agent",
            "InputAccepted Steer",
            "AssistantMessage On it.",
            "AssistantMessage Both done.",
            "TurnFinal completed Both done.",
            "TurnStateChanged waiting_on_user",
            "TurnStarted",
            "TurnStateChanged waiting_on_agent",
            "AssistantMessage Seen.",
        ]
    );
}

#[test]
fn a_turn_a_finished_task_started_ends_with_its_run() {
    let home = tempfile::tempdir().unwrap();
    let mut session = Session::new(home.path());
    let (cursor, _) = session.project(None);
    session.user("notice", "task finished", 1, &number(5, 1));
    session.reply("Handled.", 2);
    let (cursor, _) = session.project(Some(cursor));
    assert!(cursor.turn_open);
    session.run_end(2, 3);
    let turns = read_turns(&session.database, at(0), None, at(3)).unwrap();
    assert_eq!(turns[0].ended, Some((at(3), End::Completed)));
    assert_eq!(
        session.project(Some(cursor)).1,
        [
            "TurnFinal completed Handled.",
            "TurnStateChanged waiting_on_user"
        ]
    );
}

#[test]
fn a_stop_hook_continues_its_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut session = Session::new(home.path());
    session.user("one", "do it", 1, &[]);
    session.reply("Done?", 2);
    session.run_end(2, 3);
    let read = |session: &Session, now| read_turns(&session.database, at(0), None, now).unwrap();
    // The Stop hooks may still run, but not for ever.
    assert_eq!(read(&session, at(60))[0].ended, None);
    assert_eq!(
        read(&session, at(93))[0].ended,
        Some((at(3), End::Completed))
    );

    session.user("stop-followup-1", "Stop hook feedback: go on", 5, &[]);
    session.reply("Done now.", 6);
    let turns = read(&session, at(200));
    assert_eq!((turns.len(), &turns[0].ended), (1, &None));
    session.run_end(2, 7);
    session.end(1, "", 8);
    let turns = read(&session, at(9));
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].input.as_deref(), Some("do it"));
    assert_eq!(turns[0].steers, []);
    assert_eq!(turns[0].final_message().as_deref(), Some("Done now."));
    assert_eq!(turns[0].ended, Some((at(8), End::Completed)));

    // One that comes after the turn counted as ended starts another.
    session.user("two", "again", 10, &[]);
    session.run_end(2, 11);
    session.user("stop-followup-2", "Stop hook feedback: go on", 150, &[]);
    let turns = read(&session, at(151));
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[1].ended, Some((at(11), End::Completed)));
    assert_eq!((&turns[2].input, &turns[2].ended), (&None, &None));
}

#[test]
fn a_turn_its_process_left_open_has_ended() {
    let home = tempfile::tempdir().unwrap();
    let mut session = Session::new(home.path());
    let (cursor, _) = session.project(None);
    session.user("one", "do it", 1, &[]);
    session.reply("On it.", 5);
    // The process that runs it started before it.
    let running = read_turns(&session.database, at(0), Some(at(0)), Utc::now()).unwrap();
    assert_eq!(running[0].ended, None);
    let (_, events) = session.project_since(Some(cursor), None, Some(at(60)));
    assert_eq!(
        events[4..],
        [
            "TurnFinal aborted provider_error",
            "TurnStateChanged waiting_on_user"
        ]
    );
    // A turn with no end of its own ended when the next one started.
    session.user("two", "again", 70, &[]);
    let turns = read_turns(&session.database, at(0), Some(at(60)), Utc::now()).unwrap();
    assert_eq!(turns[0].ended, Some((at(70), End::Interrupted)));
    assert_eq!(turns[1].ended, None);
}

#[test]
fn a_session_entered_later_is_reported_from_then() {
    let home = tempfile::tempdir().unwrap();
    let mut session = Session::new(home.path());
    session.user("old", "history", 1, &[]);
    session.end(1, "", 2);
    session.user("new", "first after /new", 10, &[]);
    let (mut previous, events) = session.project(None);
    assert_eq!(events.len(), 0);
    previous.source_id = "another session".to_string();
    let (cursor, events) = session.project_since(Some(previous), Some(at(9)), None);
    assert_eq!(
        events,
        [
            "ObserverFailure",
            "TurnStarted",
            "InputAccepted Start",
            "TurnStateChanged waiting_on_agent",
        ]
    );
    assert_eq!(cursor.current_turn_id.as_deref(), Some("new"));
}

#[test]
fn the_listed_session_of_the_exact_process_is_observed() {
    let home = tempfile::tempdir().unwrap();
    let other = "e200d07b-4552-4ade-97e0-16af8a3396e7";
    std::fs::write(
        home.path().join("active_sessions.json"),
        serde_json::json!([
            { "session_id": SESSION, "pid": 7, "pid_start": 100, "cwd": "/code/a",
              "opened_at": "2026-12-26T21:52:41.754336816Z" },
            { "session_id": other, "pid": 7, "pid_start": 200, "cwd": "/code/b",
              "opened_at": "2026-12-26T21:53:42.660239096Z" },
        ])
        .to_string(),
    )
    .unwrap();
    let active = |pid, start, cwd| active_session(home.path(), pid, start, cwd);
    assert_eq!(active(Some(7), Some(100), "/").as_deref(), Some(SESSION));
    assert_eq!(active(Some(7), Some(200), "/").as_deref(), Some(other));
    assert_eq!(active(Some(7), Some(300), "/"), None);
    assert_eq!(active(Some(8), None, "/code/a"), None);
    assert_eq!(active(None, None, "/code/a").as_deref(), Some(SESSION));
    assert_eq!(
        named_session(&format!("grok --model x --resume {other}")).as_deref(),
        Some(other)
    );
    assert_eq!(named_session("grok --resume 'a title'"), None);
}

#[test]
fn a_report_or_title_shows_what_grok_waits_for() {
    use wakterm_term::program_status::ProgramStatus;
    let status = |state: &str, kind: Option<&str>| ProgramStatus {
        state: state.to_string(),
        kind: kind.map(str::to_string),
        ..ProgramStatus::default()
    };
    let title = "\u{26a0} Action required - Run it - grok";
    assert_eq!(
        waiting_for(Some(&status("blocked", Some("permission"))), ""),
        Some("a permission decision")
    );
    assert_eq!(waiting_for(Some(&status("working", None)), title), None);
    assert_eq!(waiting_for(None, title), Some("a decision"));
    assert_eq!(waiting_for(None, "Run it - grok"), None);
}

fn screen(rows: &[&str]) -> Vec<wakterm_term::Line> {
    rows.iter()
        .map(|row| wakterm_term::Line::from_text(row, &Default::default(), 0, None))
        .collect()
}

/// Rows of Grok 2.0.25's screen while a turn runs and its transcript has the
/// keyboard.
const TRANSCRIPT_FOCUSED: &[&str] = &[
    "   ⠸ Run full unittest suite… 1m51s      15m28s ⇣162k [↓][stop]  ",
    "                                                                ",
    "  ╭──────────────────────────────────────────────────────────╮  ",
    "  │ ❯ Build anything                                         │  ",
    "  ╰─────────────────────── Grok 4.7 (high) · always-approve ─╯  ",
    "                                                                ",
    "  Ctrl+e:expand thinking  │  Space:prompt  │  Ctrl+c:cancel     ",
];

#[test]
fn the_input_box_is_read_with_its_text_and_focus() {
    let read = |rows: &[&str]| input_box(&screen(rows));
    let shown = |text: &str, transcript_focused| {
        Some(InputBox {
            text: text.to_string(),
            transcript_focused,
        })
    };
    assert_eq!(read(TRANSCRIPT_FOCUSED), shown("", true));
    let mut rows = TRANSCRIPT_FOCUSED.to_vec();
    rows[3] = "  │ ❯                                                        │  ";
    rows[6] = "  Shift+Tab:mode  │  Ctrl+c:cancel  │  Ctrl+x:shortcuts          ";
    assert_eq!(read(&rows), shown("", false));
    // A draft of two lines, with the sidebar left of the box.
    assert_eq!(
        read(&[
            " sessions │  ╭──────────────────────╮ ",
            " one      │  │ ❯ fix the bug        │ ",
            "          │  │   and the test       │ ",
            "          │  ╰─────────── Grok 4.7 ─╯ ",
        ]),
        shown("fix the bug\nand the test", false)
    );
    // Another mode's box, vim's Normal mode, and a permission prompt.
    let mut shell = rows.clone();
    shell[3] = "  │ ! ls                                                     │  ";
    assert_eq!(read(&shell), None);
    let mut vim = rows.clone();
    vim[4] = "  ╰────────────────────────────── NORMAL · Grok 4.7 (high) ─╯  ";
    assert_eq!(read(&vim), None);
    assert_eq!(
        read(&[
            "  ┃  2 (●) Yes, proceed",
            "  ┃  3 (○) No, reject (type to add feedback)",
            "",
            "  2/3:select  │  Tab:next option  │  Ctrl+c:cancel  │  Esc:scrollback",
        ]),
        None
    );
}

#[test]
fn the_stop_key_is_read_from_the_footer() {
    assert_eq!(
        crate::agent::stop_key(
            &crate::agent::AgentHarness::Grok,
            &screen(TRANSCRIPT_FOCUSED)
        )
        .map(|key| (key.bytes, key.twice)),
        Some((vec![3], false))
    );
}

/// Reads a copy of a real session's database, whose path
/// WAKTERM_TEST_GROK_SESSION holds, and prints its turns.
#[test]
#[ignore]
fn reads_a_real_session() {
    let database = std::env::var_os("WAKTERM_TEST_GROK_SESSION").unwrap();
    for turn in read_turns(
        Path::new(&database),
        DateTime::<Utc>::MIN_UTC,
        None,
        Utc::now(),
    )
    .unwrap()
    {
        println!(
            "{} {} input {:?}, {} replies, last {:?}, ended {:?}",
            turn.id,
            turn.started_at,
            turn.input,
            turn.replies.len(),
            turn.replies.last(),
            turn.ended
        );
    }
}
