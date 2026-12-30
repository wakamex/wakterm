use crate::domain::DomainId;
use crate::pane::PaneId;
use crate::tab::TabId;
use crate::window::WindowId;
use anyhow::Context;
use chrono::{DateTime, Duration, TimeZone, Utc};
use portable_pty::CommandBuilder;
use procinfo::LocalProcessInfo;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use url::Url;
use wakterm_term::Progress;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentMetadata {
    pub agent_id: String,
    pub name: String,
    pub launch_cmd: String,
    pub declared_cwd: String,
    #[serde(default)]
    pub adopted_pid: Option<u32>,
    #[serde(default)]
    pub adopted_start_time: Option<u64>,
    pub created_at: DateTime<Utc>,
    pub repo_root: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub managed_checkout: bool,
    #[serde(default)]
    pub codex_app_server: Option<CodexAppServerSession>,
    /// The foreground launcher enclosing an observed TUI. Its isolation cannot
    /// be reconstructed from the inner harness argv during native restoration.
    #[serde(default)]
    pub launch_supervisor: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexAppServerSession {
    pub thread_id: String,
    pub session_id: String,
    pub executable: String,
    pub version: String,
    pub tui_args: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteCodexTui {
    pub pid: u32,
    pub start_time: u64,
    pub endpoint: String,
    pub thread_id: String,
    pub tui_args: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum AgentHarness {
    #[default]
    Unknown,
    Agy,
    Claude,
    Codex,
    Gemini,
    Opencode,
    /// Z.ai's ZCode CLI, which stores sessions in OpenCode's schema.
    Zcode,
    /// Cognition's Devin CLI.
    Devin,
    /// Meta's Muse Code CLI.
    Muse,
    /// endchat, a chat that never ends, kept as a profile directory.
    Endchat,
    /// xAI's Grok Build CLI, from version 2.0.
    Grok,
    /// Alibaba's Qwen Code CLI.
    Qwen,
    /// Earendil's Pi coding agent.
    Pi,
}

/// How an agent of a harness is restored after a mux restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessRestore {
    /// By running the harness with its own option to resume a session.
    NativeResume,
    /// Through Codex's app-server, falling back to its native resume.
    CodexAppServer,
    /// Not restored.
    None,
}

/// What Wakterm knows about a harness as data, so that code needing one of
/// these facts reads it here instead of keeping its own list of harnesses.
#[derive(Debug)]
pub struct HarnessSpec {
    /// The harness's name in commands, logs, agent names and settings.
    pub name: &'static str,
    /// The command that starts it.
    pub launch_cmd: &'static str,
    /// The file names of the programs it runs as, lowercase. No two
    /// harnesses share one, so the order harnesses are tried in does not
    /// change which one a program belongs to.
    pub programs: &'static [&'static str],
    /// Whether any word of a command naming one of its programs makes the
    /// command this harness's, rather than only the program it runs.
    pub any_command_word: bool,
    /// Whether it is a script, whose foreground process may show the name of
    /// the runtime it runs under, such as Node.js, instead of its own.
    pub is_script: bool,
    /// Prefixes of the pane titles it sets.
    pub title_prefixes: &'static [&'static str],
    pub restore: HarnessRestore,
    /// Whether its turns run in a process of its own that a mux restart
    /// leaves running, so a restart interrupts none of them.
    pub turns_survive_mux_restart: bool,
}

impl HarnessSpec {
    const fn new(name: &'static str, programs: &'static [&'static str]) -> Self {
        Self {
            name,
            launch_cmd: name,
            programs,
            any_command_word: false,
            is_script: false,
            title_prefixes: &[],
            restore: HarnessRestore::NativeResume,
            turns_survive_mux_restart: false,
        }
    }
}

const AGY: HarnessSpec = HarnessSpec {
    any_command_word: true,
    ..HarnessSpec::new("agy", &["agy", "agy.exe"])
};
const CLAUDE: HarnessSpec = HarnessSpec::new(
    "claude",
    &[
        "claude",
        "claude.exe",
        "claude.cmd",
        "claude.bat",
        "claude.js",
    ],
);
const CODEX: HarnessSpec = HarnessSpec {
    restore: HarnessRestore::CodexAppServer,
    ..HarnessSpec::new(
        "codex",
        &["codex", "codex.exe", "codex.cmd", "codex.bat", "codex.js"],
    )
};
const GEMINI: HarnessSpec = HarnessSpec {
    is_script: true,
    title_prefixes: &["\u{25c7} ", "\u{25c6} "],
    ..HarnessSpec::new("gemini", &["gemini", "gemini.exe", "gemini.js"])
};
const OPENCODE: HarnessSpec = HarnessSpec {
    title_prefixes: &["oc |"],
    ..HarnessSpec::new("opencode", &["opencode", "opencode.exe"])
};
const ZCODE: HarnessSpec = HarnessSpec::new("zcode", &["zcode", "zcode.cjs"]);
const DEVIN: HarnessSpec = HarnessSpec::new("devin", &["devin"]);
const MUSE: HarnessSpec = HarnessSpec::new("muse", &["muse"]);
const GROK: HarnessSpec = HarnessSpec::new("grok", &["grok", "grok.exe"]);
const QWEN: HarnessSpec = HarnessSpec {
    is_script: true,
    title_prefixes: &["qwen - "],
    ..HarnessSpec::new("qwen", &["qwen", "qwen.exe", "qwen.cmd"])
};
const PI: HarnessSpec = HarnessSpec {
    is_script: true,
    title_prefixes: &["\u{3c0} - "],
    ..HarnessSpec::new("pi", &["pi", "pi.exe", "pi.cmd"])
};
const ENDCHAT: HarnessSpec = HarnessSpec {
    turns_survive_mux_restart: true,
    ..HarnessSpec::new("endchat", &["endchat"])
};

impl AgentHarness {
    /// Every harness Wakterm supports.
    pub const KNOWN: [AgentHarness; 12] = [
        AgentHarness::Agy,
        AgentHarness::Claude,
        AgentHarness::Codex,
        AgentHarness::Gemini,
        AgentHarness::Opencode,
        AgentHarness::Zcode,
        AgentHarness::Devin,
        AgentHarness::Muse,
        AgentHarness::Endchat,
        AgentHarness::Grok,
        AgentHarness::Qwen,
        AgentHarness::Pi,
    ];

    /// This harness's facts, or None for an unknown program.
    pub fn spec(&self) -> Option<&'static HarnessSpec> {
        Some(match self {
            AgentHarness::Unknown => return None,
            AgentHarness::Agy => &AGY,
            AgentHarness::Claude => &CLAUDE,
            AgentHarness::Codex => &CODEX,
            AgentHarness::Gemini => &GEMINI,
            AgentHarness::Opencode => &OPENCODE,
            AgentHarness::Zcode => &ZCODE,
            AgentHarness::Devin => &DEVIN,
            AgentHarness::Muse => &MUSE,
            AgentHarness::Endchat => &ENDCHAT,
            AgentHarness::Grok => &GROK,
            AgentHarness::Qwen => &QWEN,
            AgentHarness::Pi => &PI,
        })
    }

    /// This harness's name, or "unknown".
    pub fn name(&self) -> &'static str {
        self.spec().map_or("unknown", |spec| spec.name)
    }

    /// Whether an agent of this harness can be restored after a mux restart.
    pub fn restorable(&self) -> bool {
        self.spec()
            .is_some_and(|spec| spec.restore != HarnessRestore::None)
    }

    /// Whether this harness's turns survive a mux restart.
    pub fn turns_survive_mux_restart(&self) -> bool {
        self.spec()
            .is_some_and(|spec| spec.turns_survive_mux_restart)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum AgentTransport {
    PlainPty,
    ObservedPty,
    CodexAppServerTui,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum AgentStatus {
    Starting,
    Busy,
    Idle,
    Errored,
    Exited,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum AgentTurnState {
    Unknown,
    WaitingOnAgent,
    WaitingOnUser,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentObservedTurnOutcome {
    Running,
    Completed,
    Aborted,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentObservedTurn {
    pub provider_turn_id: String,
    pub outcome: AgentObservedTurnOutcome,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub started_cursor: Option<u64>,
    pub latest_cursor: Option<u64>,
    pub primary_user_message_sha256: Option<String>,
    pub user_message_count: u32,
    pub final_message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentOrigin {
    #[default]
    Adopted,
    Detected,
    Managed,
}

impl AgentOrigin {
    pub fn is_registered(&self) -> bool {
        matches!(self, Self::Adopted | Self::Managed)
    }

    pub fn for_registered_transport(transport: &AgentTransport) -> Self {
        match transport {
            AgentTransport::CodexAppServerTui => Self::Managed,
            AgentTransport::PlainPty | AgentTransport::ObservedPty => Self::Adopted,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTabBadgeState {
    pub waiting_on_user: bool,
    pub needs_attention: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentRuntimeSnapshot {
    pub harness: AgentHarness,
    pub transport: AgentTransport,
    pub status: AgentStatus,
    pub turn_state: AgentTurnState,
    pub alive: bool,
    pub foreground_process_name: Option<String>,
    pub tty_name: Option<String>,
    pub last_input_at: Option<DateTime<Utc>>,
    pub last_output_at: Option<DateTime<Utc>>,
    pub last_progress_at: Option<DateTime<Utc>>,
    pub last_turn_completed_at: Option<DateTime<Utc>>,
    /// When the provider recorded the latest message sent to the agent, by
    /// its user or by another agent.
    #[serde(default)]
    pub last_message_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub observed_turn: Option<AgentObservedTurn>,
    pub observed_at: DateTime<Utc>,
    pub session_path: Option<String>,
    pub progress_summary: Option<String>,
    #[serde(default)]
    pub harness_mode: Option<String>,
    #[serde(default)]
    pub turn_phase: Option<String>,
    #[serde(default)]
    pub attention_reason: Option<String>,
    pub terminal_progress: Progress,
    pub observer_error: Option<String>,
    /// Set while the pane shows a Claude background job that is running
    /// outside it.
    #[serde(default)]
    pub background_job: Option<AgentBackgroundJob>,
    #[serde(skip, default)]
    pub observer_started_at: Option<DateTime<Utc>>,
    #[serde(skip, default)]
    pub last_harness_refresh_at: Option<DateTime<Utc>>,
    /// What the pane's program reported of itself, as of this snapshot.
    #[serde(skip, default)]
    pub pane_reports: PaneReports,
}

/// What a pane's program reports of itself with escape sequences.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneReports {
    /// Its state, reported with OSC 7501.
    pub status: Option<wakterm_term::program_status::ProgramStatus>,
    /// The session it shows, from the agent's own process, reported with
    /// OSC 7577.
    pub resume: Option<crate::terminal_resume::ResumeReport>,
}

impl PaneReports {
    /// Whether the program says it runs no turn.
    pub(crate) fn shows_idle(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| matches!(status.state.as_str(), "idle" | "done" | "error"))
    }
}

/// A Claude conversation that a pane shows while Claude's daemon runs it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentBackgroundJob {
    pub job_id: String,
    pub session_id: String,
    /// How to move the conversation back into the pane.
    pub hint: String,
}

impl AgentRuntimeSnapshot {
    pub fn new(metadata: &AgentMetadata) -> Self {
        let now = Utc::now();
        let harness = infer_harness(&metadata.launch_cmd, None);
        Self {
            harness,
            transport: AgentTransport::PlainPty,
            status: AgentStatus::Starting,
            turn_state: AgentTurnState::Unknown,
            alive: true,
            foreground_process_name: None,
            tty_name: None,
            last_input_at: None,
            last_output_at: None,
            last_progress_at: None,
            last_turn_completed_at: None,
            last_message_at: None,
            observed_turn: None,
            observed_at: now,
            session_path: None,
            progress_summary: None,
            harness_mode: None,
            turn_phase: None,
            attention_reason: None,
            terminal_progress: Progress::None,
            observer_error: None,
            background_job: None,
            observer_started_at: None,
            last_harness_refresh_at: None,
            pane_reports: PaneReports::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentSnapshot {
    pub metadata: AgentMetadata,
    pub runtime: AgentRuntimeSnapshot,
    pub pane_id: PaneId,
    pub tab_id: TabId,
    pub window_id: WindowId,
    pub workspace: String,
    pub domain_id: DomainId,
    #[serde(default)]
    pub origin: AgentOrigin,
    #[serde(default)]
    pub detection_source: Option<String>,
    #[serde(default)]
    pub needs_attention: bool,
}

#[derive(Clone, Debug)]
pub struct AgentProcessMatch<'a> {
    pub harness: AgentHarness,
    pub launch_cmd: String,
    pub process: Option<&'a LocalProcessInfo>,
    pub launch_supervisor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedAgentSession {
    pub harness: AgentHarness,
    pub session_id: String,
}

pub fn prime_runtime_for_new_agent(
    runtime: &mut AgentRuntimeSnapshot,
    metadata: &AgentMetadata,
    foreground_process_name: Option<&str>,
) {
    if metadata.codex_app_server.is_some() {
        runtime.harness = AgentHarness::Codex;
        runtime.transport = AgentTransport::CodexAppServerTui;
        runtime.harness_mode = Some("app-server-tui".to_string());
        runtime.observer_started_at = None;
        runtime.observer_error = None;
        return;
    }
    let configured_harness = infer_harness(&metadata.launch_cmd, None);
    let process_harness = infer_harness("", foreground_process_name);

    if matches!(configured_harness, AgentHarness::Unknown)
        && matches!(process_harness, AgentHarness::Unknown)
    {
        runtime.observer_started_at = None;
        return;
    }

    let preserve_existing_observer_window = runtime.last_input_at.is_some()
        || runtime.last_output_at.is_some()
        || runtime.last_progress_at.is_some();

    runtime.observer_started_at = if preserve_existing_observer_window {
        None
    } else {
        Some(metadata.created_at)
    };
    runtime.last_harness_refresh_at = None;
    runtime.session_path = None;
    runtime.progress_summary = None;
    runtime.harness_mode = None;
    runtime.turn_phase = None;
    runtime.attention_reason = None;
    runtime.turn_state = AgentTurnState::Unknown;
    runtime.last_turn_completed_at = None;
    runtime.observed_turn = None;
    runtime.transport = AgentTransport::PlainPty;
}

pub fn infer_harness(launch_cmd: &str, foreground_process_name: Option<&str>) -> AgentHarness {
    let mut candidates = vec![launch_cmd.to_ascii_lowercase()];
    if let Some(name) = foreground_process_name {
        candidates.push(name.to_ascii_lowercase());
    }
    for candidate in &candidates {
        if let Some(harness) = AgentHarness::KNOWN.iter().find(|harness| {
            harness.spec().is_some_and(|spec| spec.any_command_word)
                && candidate.split_whitespace().any(|part| {
                    Path::new(part)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| is_harness_tui_program(harness, name))
                })
        }) {
            return harness.clone();
        }
        // The program decides, not its arguments, which can name another
        // harness's model, directory or file.
        if let Some(program) = launched_program(candidate) {
            if let Some(harness) = AgentHarness::KNOWN
                .iter()
                .find(|harness| is_harness_tui_program(harness, program))
            {
                return harness.clone();
            }
        }
        // Pane titles these harnesses set.
        if let Some(harness) = AgentHarness::KNOWN.iter().find(|harness| {
            harness.spec().is_some_and(|spec| {
                spec.title_prefixes
                    .iter()
                    .any(|prefix| candidate.starts_with(prefix))
            })
        }) {
            return harness.clone();
        }
    }
    AgentHarness::Unknown
}

/// The file name of the program a command runs, past an `env VAR=value`
/// prefix, and for a script run by node, bun or deno, the script's.
fn launched_program(command: &str) -> Option<&str> {
    fn file_name(word: &str) -> &str {
        word.rsplit(['/', '\\']).next().unwrap_or(word)
    }
    let mut words = command
        .split_whitespace()
        .skip_while(|word| file_name(word) == "env" || word.contains('='));
    let program = file_name(words.next()?);
    if is_script_runtime(program) {
        return words.find(|word| !word.starts_with('-')).map(file_name);
    }
    Some(program)
}

pub fn default_launch_cmd_for_harness(harness: &AgentHarness) -> Option<&'static str> {
    harness.spec().map(|spec| spec.launch_cmd)
}

fn infer_harness_from_process_info(process: &LocalProcessInfo) -> AgentHarness {
    AgentHarness::KNOWN
        .iter()
        .cloned()
        .find(|harness| is_harness_tui_process(harness, process))
        .unwrap_or(AgentHarness::Unknown)
}

fn format_process_command(process: &LocalProcessInfo) -> Option<String> {
    // A program that renames its process, as Pi does, leaves empty words
    // where its arguments were.
    let renamed = process.argv.len() > 1 && process.argv[1..].iter().all(String::is_empty);
    if renamed && !process.argv[0].is_empty() {
        return Some(shell_words::quote(&process.argv[0]).to_string());
    }
    if !process.argv.is_empty() {
        return Some(
            process
                .argv
                .iter()
                .map(|arg| shell_words::quote(arg))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }

    let executable = process.executable.to_string_lossy();
    if executable.is_empty() {
        None
    } else {
        Some(shell_words::quote(&executable).to_string())
    }
}

fn same_terminal_job(root: &LocalProcessInfo, child: &LocalProcessInfo) -> bool {
    #[cfg(unix)]
    {
        root.process_group != 0
            && root.process_group == child.process_group
            && root.controlling_tty.is_some()
            && root.controlling_tty == child.controlling_tty
    }
    #[cfg(windows)]
    {
        root.console != 0 && root.console == child.console
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Select the unique outermost harness in this foreground job. A harness is a
/// boundary: its tools and nested agents can never replace its pane identity.
fn foreground_harness_process(process: &LocalProcessInfo) -> Option<&LocalProcessInfo> {
    fn visit<'a>(
        root: &LocalProcessInfo,
        process: &'a LocalProcessInfo,
        matches: &mut Vec<&'a LocalProcessInfo>,
    ) {
        if matches!(
            process.status,
            procinfo::LocalProcessStatus::Zombie | procinfo::LocalProcessStatus::Dead
        ) {
            return;
        }
        if infer_harness_from_process_info(process) != AgentHarness::Unknown {
            matches.push(process);
            return;
        }
        for child in process
            .children
            .values()
            .filter(|child| same_terminal_job(root, child))
        {
            visit(root, child, matches);
        }
    }
    let mut matches = Vec::new();
    visit(process, process, &mut matches);
    (matches.len() == 1).then(|| matches[0])
}

/// Whether `executable` is Wakterm's own CLI, which runs a harness it
/// launches, such as `wakterm agent launch codex`, as its child without
/// isolating it. It is not a launch supervisor: restoring such an agent
/// needs no recipe beyond the harness's own resume.
pub(crate) fn is_wakterm_cli(executable: &str) -> bool {
    matches!(
        Path::new(executable)
            .file_name()
            .and_then(|name| name.to_str()),
        Some("wakterm" | "wakterm.exe")
    )
}

/// The launch supervisor of `harness`, a process in the job that `root`
/// starts: the executable of `root` when it is another process. Neither
/// Wakterm's CLI nor a launcher script the harness is started by name as,
/// such as a `muse` on PATH that runs Muse in a sandbox and execs it under
/// its own path, is a supervisor: running the harness's own command again
/// runs it the same way.
pub(crate) fn launch_supervisor(
    root: &LocalProcessInfo,
    harness: &LocalProcessInfo,
) -> Option<String> {
    let executable = root.executable.to_string_lossy().into_owned();
    let script = root.argv.iter().skip(1).find(|arg| !arg.starts_with('-'));
    let launcher = script.is_some_and(|script| {
        Path::new(script).is_absolute() && Some(script) == harness.argv.first()
    });
    (root.pid != harness.pid && !is_wakterm_cli(&executable) && !launcher).then_some(executable)
}

pub fn detect_harness_process<'a>(
    process: Option<&'a LocalProcessInfo>,
    foreground_process_name: Option<&str>,
) -> Option<AgentProcessMatch<'a>> {
    if let Some(process) = process {
        let selected = foreground_harness_process(process)?;
        return Some(AgentProcessMatch {
            harness: infer_harness_from_process_info(selected),
            launch_cmd: format_process_command(selected)?,
            process: Some(selected),
            launch_supervisor: launch_supervisor(process, selected),
        });
    }

    let harness = infer_harness("", foreground_process_name);
    let launch_cmd = default_launch_cmd_for_harness(&harness)?;
    Some(AgentProcessMatch {
        harness,
        launch_cmd: launch_cmd.to_string(),
        process: None,
        launch_supervisor: None,
    })
}

/// Whether a program runs the script its first argument names. Some systems,
/// such as Fedora, name Node.js with its version, as in `node-22`.
fn is_script_runtime(program: &str) -> bool {
    matches!(program, "node" | "node.exe" | "bun" | "bun.exe" | "deno")
        || program
            .strip_prefix("node-")
            .is_some_and(|version| version.bytes().all(|byte| byte.is_ascii_digit()))
}

pub(crate) fn is_harness_tui_program(harness: &AgentHarness, value: &str) -> bool {
    let Some(spec) = harness.spec() else {
        return false;
    };
    Path::new(value)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| spec.programs.contains(&name.to_ascii_lowercase().as_str()))
}

pub(crate) fn is_harness_tui_process(harness: &AgentHarness, process: &LocalProcessInfo) -> bool {
    is_harness_tui_program(harness, &process.name)
        || is_harness_tui_program(harness, process.executable.to_string_lossy().as_ref())
        || process
            .argv
            .first()
            .is_some_and(|arg| is_harness_tui_program(harness, arg))
        || (process
            .executable
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_script_runtime)
            && process
                .argv
                .get(1)
                .is_some_and(|arg| is_harness_tui_program(harness, arg)))
}

fn harness_tui_process<'a>(
    harness: &AgentHarness,
    process: &'a LocalProcessInfo,
) -> Option<&'a LocalProcessInfo> {
    if is_harness_tui_process(harness, process) {
        return Some(process);
    }
    process
        .children
        .values()
        .find_map(|child| harness_tui_process(harness, child))
}

pub fn remote_codex_tui(process: &LocalProcessInfo) -> Option<RemoteCodexTui> {
    let process = harness_tui_process(&AgentHarness::Codex, process)?;
    let mut args = process.argv.iter().skip(1).peekable();
    if args
        .peek()
        .is_some_and(|arg| is_harness_tui_program(&AgentHarness::Codex, arg))
    {
        args.next();
    }
    let mut endpoint = None;
    let mut thread_id = None;
    let mut resumed = false;
    let mut positional_only = false;
    let mut settings: [Vec<(&str, Vec<String>)>; 2] = Default::default();
    while let Some(arg) = args.next() {
        if arg == "--" && !positional_only {
            positional_only = true;
            continue;
        }
        if !positional_only && arg.starts_with('-') {
            let (name, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(name, value)| (name, Some(value)));
            // Normalize attached short values as well as long --option=value forms.
            let (name, inline) =
                if !name.starts_with("--") && name.len() > 2 && name.as_bytes()[1].is_ascii() {
                    (
                        &arg[..2],
                        Some(arg[2..].strip_prefix('=').unwrap_or(&arg[2..])),
                    )
                } else {
                    (name, inline)
                };
            let (name, takes_value) = match name {
                "--remote" => ("--remote", true),
                "-C" | "--cd" => ("--cd", true),
                "-a" | "--ask-for-approval" => ("-a", true),
                "-s" | "--sandbox" => ("-s", true),
                "-m" | "--model" => ("-m", true),
                "-c" | "--config" => ("-c", true),
                "-i" | "--image" => ("-i", true),
                "--local-provider" | "--add-dir" => (name, true),
                "--yolo" | "--dangerously-bypass-approvals-and-sandbox" => {
                    ("--dangerously-bypass-approvals-and-sandbox", false)
                }
                "--not-so-yolo" | "--approve-for-me" => ("--approve-for-me", false),
                "--strict-config"
                | "--oss"
                | "--dangerously-bypass-hook-trust"
                | "--search"
                | "--no-alt-screen"
                | "--include-non-interactive"
                | "--all" => (name, false),
                // Unknown arity or process-wide overrides cannot be captured faithfully.
                _ => return None,
            };
            let mut values = Vec::new();
            if takes_value {
                let value = inline.or_else(|| args.next().map(String::as_str))?;
                if value.is_empty() || value.starts_with('-') {
                    return None;
                }
                if name == "-c" && codex_reasoning_effort_override(value).is_none() {
                    return None;
                }
                values.push(value.to_string());
                if name == "-i" && inline.is_none() {
                    while args.peek().is_some_and(|value| !value.starts_with('-')) {
                        values.push(args.next()?.clone());
                    }
                }
            } else if inline.is_some() {
                return None;
            }
            match name {
                "--remote" => endpoint = values.pop(),
                "--cd" | "--all" => {}
                _ => settings[usize::from(resumed)].push((name, values)),
            }
        } else if !resumed && !positional_only && arg == "resume" {
            resumed = true;
        } else if resumed && thread_id.is_none() {
            let parsed = uuid::Uuid::parse_str(arg).ok()?.to_string();
            if &parsed != arg {
                return None;
            }
            thread_id = Some(parsed);
        } else {
            // Never find an identity inside an option value or replay an initial prompt.
            return None;
        }
    }
    let endpoint = endpoint.filter(|value| value.starts_with("unix://"))?;
    let thread_id = thread_id?;
    let [mut root, resume] = settings;
    // Codex merges resume-scoped settings over root settings before starting the TUI.
    let sandbox_setting = |name: &str| {
        matches!(
            name,
            "-s" | "--approve-for-me" | "--dangerously-bypass-approvals-and-sandbox"
        )
    };
    if resume.iter().any(|(name, _)| sandbox_setting(name)) {
        root.retain(|(name, _)| !sandbox_setting(name));
    }
    if resume.iter().any(|(name, _)| *name == "--approve-for-me") {
        root.retain(|(name, _)| *name != "-a");
    }
    root.retain(|(name, _)| *name == "--add-dir" || !resume.iter().any(|(other, _)| name == other));
    root.extend(resume);
    // These mixed-scope combinations need config overrides to reproduce Codex's
    // merge. Managed launch does not support those overrides.
    if root.iter().any(|(name, _)| *name == "-a")
        && root.iter().any(|(name, _)| {
            matches!(
                *name,
                "--approve-for-me" | "--dangerously-bypass-approvals-and-sandbox"
            )
        })
    {
        return None;
    }
    let tui_args = root
        .into_iter()
        .flat_map(|(name, values)| {
            if values.is_empty() {
                vec![name.to_string()]
            } else {
                values
                    .into_iter()
                    .flat_map(|value| [name.to_string(), value])
                    .collect()
            }
        })
        .collect();
    Some(RemoteCodexTui {
        pid: process.pid,
        start_time: process.start_time,
        endpoint,
        thread_id,
        tui_args,
    })
}

pub(crate) fn codex_reasoning_effort_override(value: &str) -> Option<String> {
    let (key, value) = value.split_once('=')?;
    if key != "model_reasoning_effort" {
        return None;
    }
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<String>(value) {
        return (!value.is_empty()).then_some(value);
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        let value = &value[1..value.len() - 1];
        return (!value.is_empty()).then(|| value.to_string());
    }
    Some(value.to_string())
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ClaudeOptionValues {
    None,
    One,
    Many,
    Optional,
}

fn claude_option_values(option: &str) -> ClaudeOptionValues {
    match option {
        "--add-dir" | "--allowedTools" | "--allowed-tools" | "--betas" | "--disallowedTools"
        | "--disallowed-tools" | "--file" | "--mcp-config" | "--plugin-dir" | "--tools" => {
            ClaudeOptionValues::Many
        }
        "--agent"
        | "--agents"
        | "--append-system-prompt"
        | "--append-system-prompt-file"
        | "--autocompact"
        | "--debug-file"
        | "--effort"
        | "--environment"
        | "--fallback-model"
        | "--input-format"
        | "--json-schema"
        | "--max-budget-usd"
        | "--model"
        | "-n"
        | "--name"
        | "--output-format"
        | "--permission-mode"
        | "--permission-prompts"
        | "--plugin-url"
        | "--remote-control-name"
        | "--remote-control-session-name-prefix"
        | "--setting-sources"
        | "--settings"
        | "--system-prompt"
        | "--system-prompt-file"
        | "--system-prompt-snapshot" => ClaudeOptionValues::One,
        "--cloud"
        | "-d"
        | "--debug"
        | "--from-pr"
        | "--prompt-suggestions"
        | "--remote-control"
        | "-w"
        | "--worktree" => ClaudeOptionValues::Optional,
        _ => ClaudeOptionValues::None,
    }
}

fn normalize_claude_argv(argv: &mut Vec<String>) {
    let original = std::mem::take(argv);
    let Some(program) = original.first() else {
        return;
    };
    argv.push(program.clone());
    let mut index = 1;
    if original
        .get(index)
        .is_some_and(|value| is_harness_tui_program(&AgentHarness::Claude, value))
    {
        argv.push(original[index].clone());
        index += 1;
    }
    while index < original.len() {
        let argument = &original[index];
        if matches!(argument.as_str(), "-c" | "--continue" | "--fork-session") {
            index += 1;
            continue;
        }
        // Wakterm's hook settings are passed again at each restore.
        if argument == "--settings"
            && original
                .get(index + 1)
                .is_some_and(|value| crate::claude_hooks::is_settings_path(value))
        {
            index += 2;
            continue;
        }
        if argument
            .strip_prefix("--settings=")
            .is_some_and(crate::claude_hooks::is_settings_path)
        {
            index += 1;
            continue;
        }
        if matches!(
            argument.as_str(),
            "-r" | "--resume" | "--session-id" | "--teleport"
        ) {
            index += 1;
            if original
                .get(index)
                .is_some_and(|value| !value.starts_with('-'))
            {
                index += 1;
            }
            continue;
        }
        if argument.starts_with("--resume=")
            || argument.starts_with("--session-id=")
            || argument.starts_with("--teleport=")
        {
            index += 1;
            continue;
        }
        if !argument.starts_with('-') {
            // A bare Claude argument is an initial prompt or command. Replaying
            // it after an exact resume could start an unintended turn.
            index += 1;
            continue;
        }

        argv.push(argument.clone());
        let values = claude_option_values(argument.split_once('=').map_or(argument, |pair| pair.0));
        if argument.contains('=') || values == ClaudeOptionValues::None {
            index += 1;
            continue;
        }
        index += 1;
        match values {
            ClaudeOptionValues::One => {
                if let Some(value) = original.get(index) {
                    argv.push(value.clone());
                    index += 1;
                }
            }
            ClaudeOptionValues::Many => {
                while let Some(value) = original.get(index).filter(|value| !value.starts_with('-'))
                {
                    argv.push(value.clone());
                    index += 1;
                }
            }
            ClaudeOptionValues::Optional => {
                if let Some(value) = original.get(index).filter(|value| !value.starts_with('-')) {
                    argv.push(value.clone());
                    index += 1;
                }
            }
            ClaudeOptionValues::None => {}
        }
    }
}

/// The session a zcode process was started with through `--resume`.
/// The session an OpenCode or zcode command names: OpenCode's `--session`
/// or `-s`, zcode's `--resume`.
fn opencode_resumed_session(harness: &AgentHarness, launch_cmd: &str) -> Option<String> {
    let (options, is_session_id): (&[&str], fn(&str) -> bool) = match harness {
        AgentHarness::Opencode => (&["--session", "-s"], is_opencode_session_id),
        AgentHarness::Zcode => (&["--resume"], is_zcode_session_id),
        _ => return None,
    };
    let argv = shell_words::split(launch_cmd).ok()?;
    argv.iter()
        .enumerate()
        .find_map(|(index, arg)| {
            options.iter().find_map(|option| {
                match arg
                    .strip_prefix(option)
                    .and_then(|rest| rest.strip_prefix('='))
                {
                    Some(session_id) => Some(session_id.to_string()),
                    None if arg == option => argv.get(index + 1).cloned(),
                    None => None,
                }
            })
        })
        .filter(|session_id| is_session_id(session_id))
}

fn is_zcode_session_id(value: &str) -> bool {
    value.strip_prefix("sess_").is_some_and(is_uuid)
}

/// Keep a zcode command's options and drop its session selectors and
/// one-shot prompt options, which would start a new turn on restore.
fn normalize_zcode_argv(argv: &mut Vec<String>) {
    let original = std::mem::take(argv);
    let mut args = original.into_iter();
    argv.extend(args.next());
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--continue" | "--target-replace" => {}
            "--resume" | "-p" | "--prompt" | "--target" | "--attach" => {
                args.next();
            }
            _ if ["--resume=", "--prompt=", "--target=", "--attach="]
                .iter()
                .any(|prefix| arg.starts_with(prefix)) => {}
            _ => argv.push(arg),
        }
    }
}

/// An OpenCode session ID: `ses_` followed by letters and digits.
fn is_opencode_session_id(value: &str) -> bool {
    value
        .strip_prefix("ses_")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// Keep an OpenCode command's options and project directory and drop its
/// session selectors and prompt, which would pick another session or start
/// a turn on restore. False for its other commands, such as `run` or
/// `serve`, which are not its interactive interface.
fn normalize_opencode_argv(argv: &mut Vec<String>) -> bool {
    const VALUE_OPTIONS: &[&str] = &[
        "-m",
        "--model",
        "--agent",
        "--port",
        "--hostname",
        "--log-level",
        "--mdns-domain",
        "--cors",
        "--replay-limit",
    ];
    const SUBCOMMANDS: &[&str] = &[
        "completion",
        "acp",
        "mcp",
        "attach",
        "run",
        "debug",
        "providers",
        "auth",
        "agent",
        "upgrade",
        "uninstall",
        "serve",
        "web",
        "models",
        "stats",
        "export",
        "import",
        "github",
        "pr",
        "session",
        "plugin",
        "plug",
        "db",
    ];
    let original = std::mem::take(argv);
    let mut args = original.into_iter();
    argv.extend(args.next());
    let mut seen_positional = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--continue" | "--fork" => {}
            "-s" | "--session" | "--prompt" => {
                args.next();
            }
            _ if ["--session=", "--prompt="]
                .iter()
                .any(|prefix| arg.starts_with(prefix)) => {}
            _ if VALUE_OPTIONS.contains(&arg.as_str()) => {
                argv.push(arg);
                argv.extend(args.next());
            }
            _ if !arg.starts_with('-') && !seen_positional => {
                if SUBCOMMANDS.contains(&arg.as_str()) {
                    return false;
                }
                seen_positional = true;
                argv.push(arg);
            }
            _ => argv.push(arg),
        }
    }
    true
}

/// A Devin session ID: lowercase words joined by hyphens, such as
/// `almondine-continent`.
fn is_devin_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.split('-').all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

/// Keep a muse command's options and drop its session selectors and any
/// subcommand, which would start a new turn or another mode on restore.
fn normalize_muse_argv(argv: &mut Vec<String>) {
    let original = std::mem::take(argv);
    let mut args = original.into_iter();
    argv.extend(args.next());
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "resume" | "exec" | "--" => break,
            "--session-id" | "--prompt-file" | "--prompt" | "-p" => {
                args.next();
            }
            _ if arg.starts_with("--session-id=") || arg.starts_with("--prompt") => {}
            _ => argv.push(arg),
        }
    }
}

/// Keep a grok command's options and drop its session selectors, its
/// initial prompt and the worktree it asks for, which would pick another
/// session, start a turn or make a new worktree on restore. A bare word is
/// the prompt unless it follows an option that takes a value.
fn normalize_grok_argv(argv: &mut Vec<String>) {
    const VALUE_OPTIONS: &[&str] = &[
        "--add-dir",
        "--agent",
        "--agents",
        "--allow",
        "--allowedTools",
        "--allowed-tools",
        "--cwd",
        "--debug-file",
        "--deny",
        "--disallowedTools",
        "--disallowed-tools",
        "--effort",
        "--leader-socket",
        "--max-turns",
        "--model",
        "-m",
        "--permission-mode",
        "--reasoning-effort",
        "--rules",
        "--sandbox",
        "--system-prompt",
        "--system-prompt-file",
        "--system-prompt-override",
        "--tools",
    ];
    /// Options dropped with their value, which is optional for some.
    const DROPPED: &[&str] = &[
        "--resume",
        "-r",
        "--fork",
        "--session-id",
        "-s",
        "--single",
        "-p",
        "--worktree",
        "-w",
        "--worktree-ref",
        "--ref",
        "--prompt-file",
        "--prompt-json",
        "--output-format",
        "--json-schema",
    ];
    let original = std::mem::take(argv);
    let mut args = original.into_iter().peekable();
    argv.extend(args.next());
    while let Some(arg) = args.next() {
        let name = arg.split('=').next().unwrap_or_default();
        if arg == "--" {
            break;
        } else if DROPPED.contains(&name) {
            if !arg.contains('=') {
                args.next_if(|value| !value.starts_with('-'));
            }
        } else if matches!(name, "--continue" | "-c" | "--fork-session") || !arg.starts_with('-') {
            continue;
        } else if VALUE_OPTIONS.contains(&arg.as_str()) {
            argv.push(arg);
            argv.extend(args.next());
        } else {
            argv.push(arg);
        }
    }
}

/// Keep a gemini command's options and drop its session selectors and the
/// options that run a prompt, which would pick another session or start a
/// turn on restore. Gemini runs under node, so a command read from its
/// process starts with node and the path of Gemini's script, both kept.
fn normalize_gemini_argv(argv: &mut Vec<String>) {
    const VALUE_OPTIONS: &[&str] = &[
        "-r",
        "--resume",
        "--session-file",
        "--session-id",
        "--delete-session",
        "-p",
        "--prompt",
        "-i",
        "--prompt-interactive",
    ];
    let original = std::mem::take(argv);
    let mut args = original.into_iter().peekable();
    argv.extend(args.next());
    if argv
        .first()
        .is_some_and(|program| !is_harness_tui_program(&AgentHarness::Gemini, program))
    {
        argv.extend(args.next());
    }
    while let Some(arg) = args.next() {
        if VALUE_OPTIONS.contains(&arg.as_str()) {
            args.next();
        } else if arg == "--list-sessions"
            || VALUE_OPTIONS
                .iter()
                .any(|option| arg.starts_with(&format!("{option}=")))
        {
        } else {
            argv.push(arg);
        }
    }
}

/// Keep a devin command's options and drop its session selectors, one-shot
/// prompt options and prompt, which would start a new turn on restore.
fn normalize_devin_argv(argv: &mut Vec<String>) {
    let original = std::mem::take(argv);
    let mut args = original.into_iter().peekable();
    argv.extend(args.next());
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // A prompt follows, which would start a turn.
            "--" => break,
            "-c" | "--continue" | "-p" | "--print" => {}
            // The session ID is optional; without it Devin asks for one.
            "-r" | "--resume" => {
                if args.peek().is_some_and(|next| !next.starts_with('-')) {
                    args.next();
                }
            }
            "--prompt-file" => {
                args.next();
            }
            _ if arg.starts_with("--resume=") || arg.starts_with("--prompt-file=") => {}
            _ => argv.push(arg),
        }
    }
}

fn normalize_agy_argv(argv: &mut Vec<String>) {
    let original = std::mem::take(argv);
    let Some(program) = original.first() else {
        return;
    };
    argv.push(program.clone());
    let mut index = 1;
    while index < original.len() {
        let argument = &original[index];
        if matches!(
            argument.as_str(),
            "-c" | "--continue"
                | "--new-project"
                | "-i"
                | "--prompt-interactive"
                | "-p"
                | "--print"
                | "--prompt"
        ) {
            index += 1;
            continue;
        }
        if argument == "--conversation" {
            index += 1;
            if original
                .get(index)
                .is_some_and(|value| !value.starts_with('-'))
            {
                index += 1;
            }
            continue;
        }
        if argument.starts_with("--conversation=") {
            index += 1;
            continue;
        }
        if !argument.starts_with('-') {
            // A bare Agy argument can select a subcommand or supply input.
            // Replaying it during exact restoration is not safe.
            index += 1;
            continue;
        }

        argv.push(argument.clone());
        index += 1;
        let takes_value = matches!(
            argument
                .split_once('=')
                .map_or(argument.as_str(), |pair| pair.0),
            "--add-dir"
                | "--agent"
                | "--effort"
                | "--input-format"
                | "--json-schema"
                | "--log-file"
                | "--mode"
                | "--model"
                | "--output-format"
                | "--print-timeout"
                | "--project"
        );
        if !argument.contains('=') && takes_value {
            if let Some(value) = original.get(index) {
                argv.push(value.clone());
                index += 1;
            }
        }
    }
}

pub(crate) fn remove_native_resume_selector(
    harness: &AgentHarness,
    argv: &mut Vec<String>,
) -> bool {
    match harness {
        AgentHarness::Agy => normalize_agy_argv(argv),
        AgentHarness::Claude => normalize_claude_argv(argv),
        AgentHarness::Codex => {
            if let Some(resume) = argv.iter().position(|arg| arg == "resume") {
                argv.truncate(resume);
            }
            drop_wakterm_codex_proxy(argv);
        }
        AgentHarness::Zcode => normalize_zcode_argv(argv),
        AgentHarness::Opencode => return normalize_opencode_argv(argv),
        AgentHarness::Devin => normalize_devin_argv(argv),
        AgentHarness::Muse => normalize_muse_argv(argv),
        AgentHarness::Grok => normalize_grok_argv(argv),
        AgentHarness::Qwen => crate::harness::qwen::normalize_argv(argv),
        AgentHarness::Pi => crate::harness::pi::normalize_argv(argv),
        AgentHarness::Gemini => normalize_gemini_argv(argv),
        AgentHarness::Endchat | AgentHarness::Unknown => return false,
    }
    true
}

/// Removes `--remote` naming the socket through which a Wakterm server let a
/// Codex TUI reach its app-server. The socket goes with the server, so a
/// command that still names it cannot start.
fn drop_wakterm_codex_proxy(argv: &mut Vec<String>) {
    let is_proxy = |endpoint: &str| {
        endpoint.strip_prefix("unix://").is_some_and(|path| {
            let path = Path::new(path);
            path.parent() == Some(config::RUNTIME_DIR.as_path())
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("codex-tui-") && name.ends_with(".sock"))
        })
    };
    let mut index = 1;
    while index < argv.len() {
        if let Some(endpoint) = argv[index].strip_prefix("--remote=") {
            if is_proxy(endpoint) {
                argv.remove(index);
                continue;
            }
        } else if argv[index] == "--remote" && argv.get(index + 1).is_some_and(|e| is_proxy(e)) {
            argv.drain(index..index + 2);
            continue;
        }
        index += 1;
    }
}

pub fn native_restore_launch_command(
    harness: &AgentHarness,
    process: &LocalProcessInfo,
) -> Option<String> {
    let process = harness_tui_process(harness, process)?;
    // An argument list read while a process execs, or one a program blanked,
    // can be empty or hold one empty program name.
    let mut argv = if process
        .argv
        .first()
        .map_or(true, |program| program.is_empty())
    {
        vec![process.executable.to_string_lossy().into_owned()]
    } else {
        process.argv.clone()
    };
    if !remove_native_resume_selector(harness, &mut argv) {
        return None;
    }
    if argv.first().map_or(true, |program| program.is_empty()) {
        return None;
    }
    let command = argv
        .iter()
        .map(|arg| shell_words::quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    // A command that does not run the harness could not restore it.
    (infer_harness(&command, None) == *harness).then_some(command)
}

fn harness_process_is_compatible(
    configured_harness: &AgentHarness,
    process_harness: &AgentHarness,
    foreground_process_name: Option<&str>,
) -> bool {
    if matches!(configured_harness, AgentHarness::Unknown) {
        return !matches!(process_harness, AgentHarness::Unknown);
    }

    if configured_harness == process_harness {
        return true;
    }

    configured_harness.spec().is_some_and(|spec| spec.is_script)
        && foreground_process_name
            .and_then(|name| Path::new(name).file_name().and_then(|name| name.to_str()))
            .is_some_and(|name| is_script_runtime(&name.to_ascii_lowercase()))
}

pub(crate) fn registered_harness_process<'a>(
    harness: &AgentHarness,
    process: &'a LocalProcessInfo,
) -> Option<&'a LocalProcessInfo> {
    if matches!(harness, AgentHarness::Unknown) {
        return Some(process);
    }
    let selected = foreground_harness_process(process)?;
    (infer_harness_from_process_info(selected) == *harness).then_some(selected)
}

pub(crate) fn exact_harness_process<'a>(
    metadata: &AgentMetadata,
    process: &'a LocalProcessInfo,
) -> Option<&'a LocalProcessInfo> {
    if metadata.adopted_pid == Some(process.pid)
        && metadata.adopted_start_time == Some(process.start_time)
    {
        return registered_harness_process(&infer_harness(&metadata.launch_cmd, None), process)
            .filter(|selected| selected.pid == process.pid);
    }
    process
        .children
        .values()
        .find_map(|child| exact_harness_process(metadata, child))
}

pub(crate) fn observed_foreground_process_name(
    metadata: &AgentMetadata,
    process: Option<&LocalProcessInfo>,
    fallback: Option<String>,
) -> Option<String> {
    process
        .and_then(|root| {
            registered_harness_process(&infer_harness(&metadata.launch_cmd, None), root)
        })
        .filter(|selected| {
            metadata.adopted_pid == Some(selected.pid)
                && metadata.adopted_start_time == Some(selected.start_time)
        })
        .and_then(|selected| {
            default_launch_cmd_for_harness(&infer_harness_from_process_info(selected))
                .map(str::to_string)
        })
        .or(fallback)
}

pub fn agent_metadata_matches_process_info(
    metadata: &AgentMetadata,
    process: Option<&LocalProcessInfo>,
) -> bool {
    if metadata.codex_app_server.is_some() {
        let Some(process) = process else {
            return true;
        };
        let Some(remote_tui) = remote_codex_tui(process) else {
            if metadata.adopted_pid.is_some() {
                return false;
            }
            // Another harness, or a plain Codex TUI, replaced the managed
            // frontend before it was confirmed, for example after the
            // restored TUI exited to its shell.
            if [
                AgentHarness::Agy,
                AgentHarness::Claude,
                AgentHarness::Codex,
                AgentHarness::Gemini,
                AgentHarness::Opencode,
                AgentHarness::Zcode,
            ]
            .iter()
            .any(|harness| harness_tui_process(harness, process).is_some())
            {
                return false;
            }
            // A restored pane starts as a login shell before execing the
            // remote TUI. There is no contradictory process identity yet.
            return true;
        };
        return match (metadata.adopted_pid, metadata.adopted_start_time) {
            (Some(pid), Some(start_time)) => {
                remote_tui.pid == pid && remote_tui.start_time == start_time
            }
            (None, None) => true,
            _ => false,
        };
    }

    let Some(adopted_pid) = metadata.adopted_pid else {
        return true;
    };
    let Some(adopted_start_time) = metadata.adopted_start_time else {
        return true;
    };
    let Some(process) = process else {
        return true;
    };
    if process.pid == adopted_pid && process.start_time == adopted_start_time {
        // Older registrations may name a persistent launcher shell. Its PID
        // alone cannot keep a harness registered after the child has exited.
        return registered_harness_process(&infer_harness(&metadata.launch_cmd, None), process)
            .is_some();
    }
    // A suspended harness remains a child of the foreground shell.
    process
        .children
        .values()
        .any(|child| agent_metadata_matches_process_info(metadata, Some(child)))
}

pub fn derive_runtime_status(runtime: &AgentRuntimeSnapshot) -> AgentStatus {
    if !runtime.alive {
        return AgentStatus::Exited;
    }

    if runtime.observer_error.is_some()
        || matches!(runtime.terminal_progress, Progress::Error(_))
        || matches!(
            runtime.turn_phase.as_deref(),
            Some("failed" | "systemError")
        )
    {
        return AgentStatus::Errored;
    }

    if matches!(
        runtime.attention_reason.as_deref(),
        Some("approval-requested")
    ) {
        return AgentStatus::Busy;
    }

    match runtime.turn_state {
        AgentTurnState::WaitingOnAgent => return AgentStatus::Busy,
        AgentTurnState::WaitingOnUser => return AgentStatus::Idle,
        AgentTurnState::Unknown => {}
    }

    if matches!(
        runtime.terminal_progress,
        Progress::Percentage(_) | Progress::Indeterminate
    ) {
        return AgentStatus::Busy;
    }

    let activity_times = [
        runtime.last_input_at,
        runtime.last_output_at,
        runtime.last_progress_at,
    ];
    let last_activity = activity_times.iter().flatten().copied().max();

    match last_activity {
        None => AgentStatus::Starting,
        Some(ts) if Utc::now() - ts <= Duration::seconds(30) => AgentStatus::Busy,
        Some(_) => AgentStatus::Idle,
    }
}

pub(crate) const CLAUDE_WAITING_PHASE_PREFIX: &str = "waiting for ";

/// The phase of a Claude with no record of its session yet, which it
/// writes once its startup prompts are answered.
pub(crate) const CLAUDE_STARTING_PHASE: &str =
    "waiting for Claude to finish starting; a startup prompt may have the keyboard";

/// Why typed input would not reach the harness's prompt: a dialog or
/// question has the keyboard.
pub fn input_blocked_reason(runtime: &AgentRuntimeSnapshot) -> Option<String> {
    if let Some(waiting_for) = runtime
        .turn_phase
        .as_deref()
        .and_then(|phase| phase.strip_prefix(CLAUDE_WAITING_PHASE_PREFIX))
    {
        return Some(format!("the target is waiting for {waiting_for}"));
    }
    // A managed Codex reports an approval or question it waits on. Its
    // overlay discards pasted text and takes Enter as its highlighted choice.
    (matches!(runtime.harness, AgentHarness::Codex)
        && runtime.attention_reason.as_deref() == Some("approval-requested"))
    .then(|| "the target is waiting for an approval".to_string())
}

/// The word after the key in the hint a harness shows while a turn runs, such
/// as "esc to interrupt", or None for a harness not known to show one.
pub(crate) fn stop_hint(harness: &AgentHarness) -> Option<&'static str> {
    match harness {
        AgentHarness::Claude
        | AgentHarness::Codex
        | AgentHarness::Devin
        | AgentHarness::Muse
        | AgentHarness::Opencode
        | AgentHarness::Pi => Some("interrupt"),
        AgentHarness::Agy | AgentHarness::Gemini | AgentHarness::Grok | AgentHarness::Qwen => {
            Some("cancel")
        }
        _ => None,
    }
}

/// Whether the harness is known to show the key that stops its turn.
pub fn can_stop_turn(harness: &AgentHarness) -> bool {
    stop_hint(harness).is_some()
}

/// The key that stops a harness's running turn, as its screen names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopKey {
    pub bytes: Vec<u8>,
    /// The hint asks for two presses, as Devin's "esc twice to interrupt".
    pub twice: bool,
    /// The hint asks for one more press, as OpenCode's does after the first.
    pub again: bool,
}

/// How many of the lowest lines that are not blank can hold the stop hint.
const STOP_HINT_LINES: usize = 14;

/// Reads the key that stops the running turn from the hint on the harness's
/// screen, so that a key the user rebound is the one pressed. The lowest hint
/// counts, since the conversation above can quote one.
pub fn stop_key(harness: &AgentHarness, lines: &[wakterm_term::Line]) -> Option<StopKey> {
    let action = stop_hint(harness)?;
    lines
        .iter()
        .rev()
        .map(|line| line.as_str().to_lowercase())
        .filter(|line| !line.trim().is_empty())
        .take(STOP_HINT_LINES)
        .find_map(|line| {
            let words = line
                .split(|c: char| c.is_whitespace() || "()\u{b7}\u{2022},:".contains(c))
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>();
            (1..words.len()).rev().find_map(|at| {
                if words[at] != action {
                    return None;
                }
                let mut before = words[..at].iter().rev().copied().peekable();
                before.next_if_eq(&"to");
                let twice = before.next_if_eq(&"twice").is_some();
                let again = before.next_if_eq(&"again").is_some();
                Some(StopKey {
                    bytes: hinted_key_bytes(before.next()?)?,
                    twice,
                    again,
                })
            })
        })
}

/// The bytes that press a key as a harness's hint spells it.
pub(crate) fn hinted_key_bytes(key: &str) -> Option<Vec<u8>> {
    match key {
        "esc" | "escape" => Some(vec![0x1b]),
        key => claude_key_bytes(&claude_key_name(key)),
    }
}

/// What Claude's transcript says about a prompt sent to it during a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeQueuedPrompt {
    /// Claude has not recorded queuing it.
    NotRecorded,
    /// Claude holds it for after its current step or for its next turn.
    Held,
    /// Claude has taken it out of its queue.
    Taken,
}

/// Looks for `prompt`, queued since `since`, in the transcript's records
/// from byte `from` on.
pub fn claude_queued_prompt(
    transcript: &Path,
    from: u64,
    prompt: &str,
    since: DateTime<Utc>,
) -> anyhow::Result<ClaudeQueuedPrompt> {
    let end = fs::metadata(transcript)?.len();
    let queue = read_claude_queue(transcript, from, end, since)?;
    let prompt = comparable_message(prompt);
    let named = |queued: &String| comparable_message(unwrap_claude_paste(queued)) == prompt;
    Ok(if queue.unread.iter().any(named) {
        ClaudeQueuedPrompt::Held
    } else if queue.queued.iter().any(named) {
        ClaudeQueuedPrompt::Taken
    } else {
        ClaudeQueuedPrompt::NotRecorded
    })
}

/// Why a message written to the harness's pane would not arrive in an empty
/// input box, judged from the pane's visible lines.
pub fn input_box_blocked(
    harness: &AgentHarness,
    lines: &[wakterm_term::Line],
) -> Option<&'static str> {
    match harness {
        // A box not found on screen is not known to hold anything.
        AgentHarness::Opencode => crate::harness::opencode::input_box(lines)
            .filter(|text| !text.is_empty())
            .map(|_| "the input box holds text the user is typing"),
        AgentHarness::Claude => claude_draft(lines)
            .is_some()
            .then_some("the input box holds text the user is typing"),
        AgentHarness::Codex => (!codex_input_box_empty(lines))
            .then_some("Codex's input box is not empty or not on screen"),
        AgentHarness::Agy => match crate::harness::agy::input_box(lines) {
            None if crate::harness::agy::feedback_survey(lines) => {
                Some("agy's feedback survey has the keyboard and would take the message as answers")
            }
            None => Some("agy's input box is not on screen"),
            Some(state) if !state.text.is_empty() => {
                Some("the input box holds text the user is typing")
            }
            // agy holds a message submitted during a turn and sends it on its
            // own as the next turn once the running one ends, joined with any
            // other message held until then. Its footer shows which of these
            // states it is in; a blank or other hint, as right after Enter
            // or after Esc put held messages back in the box, says neither.
            Some(state) if !(state.idle || state.working || state.queued) => Some(
                "agy's footer shows neither a turn running, messages it holds for its next turn, \
                 nor it waiting for input",
            ),
            Some(_) => None,
        },
        AgentHarness::Devin => match crate::harness::devin::input_box(lines) {
            None => Some("Devin's input box is not on screen"),
            Some(state) if !state.text.is_empty() => {
                Some("the input box holds text the user is typing")
            }
            Some(_) => None,
        },
        // endchat queues a message sent during a turn and hands it to the
        // turn between tool calls, or starts the next turn with it.
        AgentHarness::Endchat => match crate::endchat::input_box(lines) {
            None => Some("endchat's prompt is not on screen"),
            Some(text) if !text.is_empty() => Some("the input box holds text the user is typing"),
            Some(_) => None,
        },
        // Muse queues a message sent during a turn and hands it to the turn.
        AgentHarness::Muse => match crate::harness::muse::input_box(lines) {
            None => Some("Muse's input box is not on screen"),
            Some(text) if !text.is_empty() => Some("the input box holds text the user is typing"),
            Some(_) => None,
        },
        AgentHarness::Qwen => match crate::harness::qwen::input_box(lines) {
            None => Some("Qwen Code's input box is not on screen or not in its usual mode"),
            Some(text) if !text.is_empty() => Some("the input box holds text the user is typing"),
            Some(_) => None,
        },
        AgentHarness::Pi => match crate::harness::pi::input_box(lines) {
            None => Some("Pi's input box is not on screen"),
            Some(text) if !text.is_empty() => Some("the input box holds text the user is typing"),
            Some(_) => None,
        },
        AgentHarness::Grok => match crate::harness::grok::input_box(lines) {
            None => Some("Grok's input box is not on screen or not in its usual mode"),
            Some(state) if !state.text.is_empty() => {
                Some("the input box holds text the user is typing")
            }
            Some(_) => None,
        },
        _ => None,
    }
}

/// Whether the pane's visible lines show Codex's input box, enabled and
/// with nothing typed in it. The box is the lowest line that starts with
/// Codex's prompt, `\u{203a}` or at its highest effort level `\u{bb}`. Codex
/// draws the prompt dimmed while the box takes no input, its placeholder
/// dimmed, and typed text at normal intensity. An approval, question or
/// other view that takes the keyboard replaces the box, and the lowest
/// prompt line is then a choice's cursor or an earlier message, which hold
/// text.
pub fn codex_input_box_empty(lines: &[wakterm_term::Line]) -> bool {
    let dimmed =
        |cell: &wakterm_term::CellRef| cell.attrs().intensity() == wakterm_term::Intensity::Half;
    let Some(prompt) = lines
        .iter()
        .rev()
        .find(|line| line.as_str().starts_with(['\u{203a}', '\u{bb}']))
    else {
        return false;
    };
    let mut cells = prompt.visible_cells();
    cells.next().is_some_and(|glyph| !dimmed(&glyph))
        && cells.all(|cell| cell.str().trim().is_empty() || dimmed(&cell))
}

/// Whether the pane's visible lines show Codex's input box enabled and
/// holding typed text, as opposed to empty, showing its placeholder, or
/// replaced by another view.
pub fn codex_input_box_holds_text(lines: &[wakterm_term::Line]) -> bool {
    let dimmed =
        |cell: &wakterm_term::CellRef| cell.attrs().intensity() == wakterm_term::Intensity::Half;
    let Some(prompt) = lines
        .iter()
        .rev()
        .find(|line| line.as_str().starts_with(['\u{203a}', '\u{bb}']))
    else {
        return false;
    };
    let mut cells = prompt.visible_cells();
    cells.next().is_some_and(|glyph| !dimmed(&glyph))
        && cells.any(|cell| !cell.str().trim().is_empty() && !dimmed(&cell))
}

/// What an agent's pane shows that its harness's records do not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentScreen {
    /// The screen shows the harness waiting for input while its records
    /// show a turn running.
    pub turn_stopped: bool,
    /// The harness has no session yet and its screen shows it waiting for
    /// input.
    pub waiting_for_first_input: bool,
    /// The screen shows Claude's input box, which it draws only past its
    /// startup prompts.
    pub claude_input_box: bool,
    /// What a harness whose records do not show it waits on the user for
    /// before its running turn goes on, such as a permission.
    pub waiting_for: Option<&'static str>,
}

impl AgentScreen {
    /// Applies what the screen shows to an observation, given the turn the
    /// agent's previous observation showed.
    pub fn apply(self, runtime: &mut AgentRuntimeSnapshot, previous: Option<&AgentObservedTurn>) {
        if self.turn_stopped {
            end_turn_stopped_on_screen(runtime, previous, Utc::now());
        }
        if self.waiting_for_first_input {
            mark_waiting_for_first_input(runtime);
        }
        if let Some(waiting_for) = self.waiting_for.filter(|_| turn_running(runtime)) {
            runtime.turn_state = AgentTurnState::WaitingOnUser;
            runtime.turn_phase = Some(format!("{CLAUDE_WAITING_PHASE_PREFIX}{waiting_for}"));
        }
        // A Claude past its startup prompts with no record of its session
        // never writes one: it lost it, as when its disk was full as it
        // started. Wakterm can neither follow nor restore its conversation.
        if self.claude_input_box && runtime.turn_phase.as_deref() == Some(CLAUDE_STARTING_PHASE) {
            runtime.turn_phase = None;
            runtime.turn_state = AgentTurnState::Unknown;
            runtime.observer_error = Some(
                "Claude has no record of this process's session, as when its disk was full as \
                 it started, so Wakterm cannot follow or restore its conversation; restart it \
                 to have one"
                    .to_string(),
            );
        }
    }
}

/// Whether a live agent among `registered` already follows the session of
/// `runtime`.
pub fn session_followed_by_another(
    registered: &[AgentRuntimeSnapshot],
    runtime: &AgentRuntimeSnapshot,
) -> bool {
    runtime.session_path.as_ref().is_some_and(|session| {
        registered
            .iter()
            .any(|other| other.alive && other.session_path.as_ref() == Some(session))
    })
}

/// Whether an observation shows a turn running: its observed turn, or, from
/// an observer that names no turn, such as OpenCode's, its turn state.
pub fn turn_running(runtime: &AgentRuntimeSnapshot) -> bool {
    runtime.observed_turn.as_ref().map_or(
        runtime.turn_state == AgentTurnState::WaitingOnAgent,
        |turn| turn.outcome == AgentObservedTurnOutcome::Running,
    )
}

/// Ends the observed turn as aborted when the harness's screen shows it is no
/// longer running, though its transcript recorded no end. The turn keeps the
/// stop time it was first seen with, so later refreshes of the same stopped
/// turn do not move it. Without an observed turn, only the turn state ends.
pub fn end_turn_stopped_on_screen(
    runtime: &mut AgentRuntimeSnapshot,
    previous: Option<&AgentObservedTurn>,
    now: DateTime<Utc>,
) {
    if !turn_running(runtime) {
        return;
    }
    let Some(turn) = runtime.observed_turn.as_mut() else {
        runtime.turn_state = AgentTurnState::WaitingOnUser;
        runtime.turn_phase = Some("aborted".to_string());
        return;
    };
    let stopped_at = previous
        .filter(|previous| {
            previous.provider_turn_id == turn.provider_turn_id
                && previous.outcome == AgentObservedTurnOutcome::Aborted
        })
        .and_then(|previous| previous.completed_at)
        .unwrap_or(now);
    turn.outcome = AgentObservedTurnOutcome::Aborted;
    turn.completed_at = Some(stopped_at);
    runtime.turn_state = AgentTurnState::WaitingOnUser;
    runtime.turn_phase = Some("aborted".to_string());
    runtime.last_turn_completed_at = Some(stopped_at);
}

/// Whether input Wakterm recorded at `input_at` came after the end of the
/// latest turn, so it still waits for an answer. A harness that records
/// times to the whole second, as agy does, gives a turn it ended within a
/// second of its input an end that reads earlier than the input, so such
/// an end is compared to the second.
fn input_after_turn_end(input_at: DateTime<Utc>, completed_at: DateTime<Utc>) -> bool {
    if completed_at.timestamp_subsec_nanos() == 0 {
        input_at.timestamp() > completed_at.timestamp()
    } else {
        input_at > completed_at
    }
}

fn derive_effective_turn_state(runtime: &AgentRuntimeSnapshot) -> AgentTurnState {
    if !runtime.alive {
        return AgentTurnState::Unknown;
    }

    if matches!(runtime.turn_state, AgentTurnState::WaitingOnAgent) {
        return AgentTurnState::WaitingOnAgent;
    }

    if matches!(runtime.turn_state, AgentTurnState::WaitingOnUser)
        && (matches!(
            runtime.turn_phase.as_deref(),
            Some("aborted" | "interrupted" | "cancelled" | "idle")
        ) || input_blocked_reason(runtime).is_some())
    {
        return AgentTurnState::WaitingOnUser;
    }

    if let Some(completed_at) = runtime.last_turn_completed_at {
        if runtime
            .last_input_at
            .is_some_and(|input_at| input_after_turn_end(input_at, completed_at))
        {
            return AgentTurnState::WaitingOnAgent;
        }
        return AgentTurnState::WaitingOnUser;
    }

    if runtime.last_input_at.is_some() && !matches!(runtime.harness, AgentHarness::Unknown) {
        return AgentTurnState::WaitingOnAgent;
    }

    runtime.turn_state.clone()
}

fn derive_attention_reason(runtime: &AgentRuntimeSnapshot) -> Option<String> {
    if runtime.observer_error.is_some() {
        return Some("observer-error".to_string());
    }

    if matches!(runtime.turn_phase.as_deref(), Some("failed")) {
        return Some("turn-failed".to_string());
    }

    if matches!(runtime.turn_phase.as_deref(), Some("systemError")) {
        return Some("system-error".to_string());
    }

    if matches!(
        runtime.turn_phase.as_deref(),
        Some("aborted" | "interrupted" | "cancelled")
    ) {
        return Some("turn-aborted".to_string());
    }

    if (matches!(
        runtime.attention_reason.as_deref(),
        Some("approval-requested")
    ) || runtime
        .turn_phase
        .as_deref()
        .is_some_and(|phase| phase.starts_with(CLAUDE_WAITING_PHASE_PREFIX)))
        && matches!(runtime.turn_state, AgentTurnState::WaitingOnUser)
    {
        return Some("approval-requested".to_string());
    }

    if matches!(runtime.terminal_progress, Progress::Error(_)) {
        return Some("terminal-error".to_string());
    }

    if !runtime.alive && !matches!(runtime.harness, AgentHarness::Unknown) {
        return Some("exited".to_string());
    }

    None
}

pub fn refresh_runtime_from_harness(runtime: &mut AgentRuntimeSnapshot, metadata: &AgentMetadata) {
    refresh_runtime_from_harness_with_expected_session(runtime, metadata, None);
}

pub(crate) fn refresh_runtime_from_harness_with_expected_session(
    runtime: &mut AgentRuntimeSnapshot,
    metadata: &AgentMetadata,
    expected_session: Option<&ExpectedAgentSession>,
) {
    runtime.background_job = None;
    if metadata.codex_app_server.is_some() {
        runtime.harness = AgentHarness::Codex;
        runtime.transport = AgentTransport::CodexAppServerTui;
        runtime.harness_mode = Some("app-server-tui".to_string());
        runtime.last_harness_refresh_at = Some(Utc::now());
        finalize_runtime_snapshot(runtime);
        return;
    }
    let now = Utc::now();
    runtime.last_harness_refresh_at = Some(now);
    let normalized_cwd = normalize_declared_cwd(&metadata.declared_cwd);
    let cwd = normalized_cwd.trim();
    if cwd.is_empty() {
        runtime.observed_at = now;
        runtime.turn_state = AgentTurnState::Unknown;
        runtime.last_turn_completed_at = None;
        runtime.observed_turn = None;
        finalize_runtime_snapshot(runtime);
        return;
    }

    runtime.observer_error = None;
    runtime.observed_at = now;
    let configured_harness = infer_harness(&metadata.launch_cmd, None);
    let process_harness = infer_harness("", runtime.foreground_process_name.as_deref());
    runtime.harness = match configured_harness {
        AgentHarness::Unknown => process_harness.clone(),
        _ => configured_harness.clone(),
    };

    let observing_harness = if harness_process_is_compatible(
        &configured_harness,
        &process_harness,
        runtime.foreground_process_name.as_deref(),
    ) {
        match configured_harness {
            AgentHarness::Unknown => process_harness.clone(),
            _ => configured_harness.clone(),
        }
    } else {
        runtime.session_path = None;
        runtime.progress_summary = None;
        runtime.harness_mode = None;
        runtime.turn_phase = None;
        runtime.attention_reason = None;
        runtime.turn_state = AgentTurnState::Unknown;
        runtime.last_turn_completed_at = None;
        runtime.observed_turn = None;
        runtime.transport = AgentTransport::PlainPty;
        finalize_runtime_snapshot(runtime);
        return;
    };

    let observed = match observing_harness {
        AgentHarness::Agy => crate::harness::agy::observe(
            cwd,
            runtime.session_path.as_deref(),
            runtime.observer_started_at,
            metadata.adopted_pid,
            metadata.adopted_start_time,
            expected_session
                .filter(|expected| expected.harness == AgentHarness::Agy)
                .map(|expected| expected.session_id.as_str()),
        ),
        AgentHarness::Claude => observe_claude_process(cwd, metadata, runtime, expected_session)
            .map(|(observation, background_job)| {
                runtime.background_job = background_job;
                observation
            }),
        AgentHarness::Codex => observe_codex(
            cwd,
            runtime.session_path.as_deref(),
            runtime.observer_started_at,
            metadata.adopted_pid,
            metadata.adopted_start_time,
            expected_session
                .filter(|expected| expected.harness == AgentHarness::Codex)
                .map(|expected| expected.session_id.as_str()),
        ),
        AgentHarness::Gemini => crate::harness::gemini::observe(
            cwd,
            metadata.adopted_pid,
            runtime.session_path.as_deref(),
            runtime.observer_started_at,
        ),
        AgentHarness::Muse => crate::harness::muse::observe(
            cwd,
            metadata.adopted_pid,
            runtime.session_path.as_deref(),
            runtime.observer_started_at,
            expected_session
                .filter(|expected| expected.harness == AgentHarness::Muse)
                .map(|expected| expected.session_id.clone())
                .or_else(|| crate::harness::muse::resumed_session(&metadata.launch_cmd))
                .as_deref(),
        ),
        AgentHarness::Grok => crate::harness::grok::observe(
            cwd,
            metadata.adopted_pid,
            metadata.adopted_start_time,
            runtime.session_path.as_deref(),
            expected_session
                .filter(|expected| expected.harness == AgentHarness::Grok)
                .map(|expected| expected.session_id.clone())
                .or_else(|| crate::harness::grok::named_session(&metadata.launch_cmd))
                .as_deref(),
        ),
        AgentHarness::Qwen | AgentHarness::Pi => {
            let observe = match observing_harness {
                AgentHarness::Qwen => crate::harness::qwen::observe,
                _ => crate::harness::pi::observe,
            };
            observe(
                cwd,
                metadata.adopted_pid,
                metadata.adopted_start_time,
                &metadata.launch_cmd,
                runtime.session_path.as_deref(),
                expected_session
                    .filter(|expected| expected.harness == observing_harness)
                    .map(|expected| expected.session_id.as_str()),
                &runtime.pane_reports,
            )
        }
        AgentHarness::Devin => crate::harness::devin::observe(
            cwd,
            runtime.session_path.as_deref(),
            runtime.observer_started_at,
            metadata.adopted_pid,
            metadata.adopted_start_time,
            expected_session
                .filter(|expected| expected.harness == AgentHarness::Devin)
                .map(|expected| expected.session_id.as_str()),
        ),
        AgentHarness::Opencode | AgentHarness::Zcode => crate::harness::opencode::observe(
            &observing_harness,
            metadata.adopted_pid,
            cwd,
            runtime.session_path.as_deref(),
            runtime.observer_started_at,
            expected_session
                .filter(|expected| expected.harness == observing_harness)
                .map(|expected| expected.session_id.clone())
                .or_else(|| opencode_resumed_session(&observing_harness, &metadata.launch_cmd))
                .as_deref(),
        ),
        AgentHarness::Endchat => observe_endchat(cwd, metadata),
        AgentHarness::Unknown => Ok(None),
    };

    match observed {
        Ok(Some(snapshot)) => {
            runtime.session_path = snapshot.session_path;
            runtime.progress_summary = snapshot.progress_summary;
            runtime.harness_mode = snapshot.harness_mode;
            // Derived again from this observation's phase.
            runtime.attention_reason = None;
            runtime.turn_phase = snapshot.turn_phase;
            runtime.turn_state = snapshot.turn_state;
            runtime.last_turn_completed_at = snapshot.last_turn_completed_at;
            runtime.observed_turn = snapshot.observed_turn;
            runtime.observer_started_at = None;
            if let Some(ts) = snapshot.updated_at {
                runtime.last_progress_at = Some(
                    runtime
                        .last_progress_at
                        .map(|existing| existing.max(ts))
                        .unwrap_or(ts),
                );
            }
        }
        Ok(None) => {
            if !matches!(runtime.harness, AgentHarness::Unknown) {
                runtime.session_path = None;
                runtime.progress_summary = None;
                runtime.harness_mode = None;
                runtime.turn_phase = None;
                runtime.attention_reason = None;
                runtime.turn_state = AgentTurnState::Unknown;
                runtime.last_turn_completed_at = None;
                runtime.observed_turn = None;
            }
        }
        Err(err) => {
            runtime.observer_error = Some(err.to_string());
            runtime.harness_mode = None;
            runtime.turn_phase = None;
            runtime.attention_reason = None;
        }
    }

    // Claude writes its session record only once startup prompts, such as
    // folder trust, are answered. Until then a prompt may have the keyboard,
    // and typed input could answer it: Enter on the trust prompt quits.
    // Only platforms where Wakterm reads the record can tell.
    if cfg!(any(target_os = "linux", windows))
        && runtime.alive
        && matches!(observing_harness, AgentHarness::Claude)
        && metadata.adopted_pid.is_some()
        && claude_session_record_missing(metadata)
    {
        runtime.turn_state = AgentTurnState::WaitingOnUser;
        runtime.turn_phase = Some(CLAUDE_STARTING_PHASE.to_string());
    }

    if matches!(runtime.harness, AgentHarness::Unknown) {
        runtime.harness_mode = None;
        runtime.turn_phase = None;
        runtime.attention_reason = None;
        runtime.turn_state = AgentTurnState::Unknown;
        runtime.last_turn_completed_at = None;
        runtime.observed_turn = None;
    }

    runtime.transport = if runtime.session_path.is_some() {
        AgentTransport::ObservedPty
    } else {
        AgentTransport::PlainPty
    };
    finalize_runtime_snapshot(runtime);
}

/// Records an agent that has no transcript yet as idle, waiting for its
/// first input, as its screen shows.
pub(crate) fn mark_waiting_for_first_input(runtime: &mut AgentRuntimeSnapshot) {
    runtime.turn_state = AgentTurnState::WaitingOnUser;
    runtime.turn_phase = Some("idle".to_string());
}

pub fn finalize_runtime_snapshot(runtime: &mut AgentRuntimeSnapshot) {
    runtime.turn_state = derive_effective_turn_state(runtime);
    runtime.status = derive_runtime_status(runtime);
    runtime.attention_reason = derive_attention_reason(runtime);
}

pub fn pending_observer_detail(
    metadata: &AgentMetadata,
    runtime: &AgentRuntimeSnapshot,
) -> Option<String> {
    if runtime.session_path.is_some()
        || runtime.observer_error.is_some()
        || runtime.attention_reason.is_some()
        || !runtime.alive
    {
        return None;
    }

    let should_describe = runtime.observer_started_at.is_some()
        || runtime.last_input_at.is_some()
        || runtime.last_output_at.is_some()
        || runtime.last_progress_at.is_some();
    if !should_describe {
        return None;
    }

    let cwd = normalize_declared_cwd(&metadata.declared_cwd);
    let cwd = cwd.trim();
    if cwd.is_empty() {
        return None;
    }

    let updated_after = runtime.observer_started_at;
    if metadata.launch_supervisor.is_some() && runtime.harness == AgentHarness::Claude {
        return Some("waiting for Claude's exact process and namespace session record".to_string());
    }
    match runtime.harness {
        AgentHarness::Agy => crate::harness::agy::describe_pending(cwd, updated_after)
            .ok()
            .flatten(),
        AgentHarness::Claude => {
            describe_pending_claude_observer(cwd, metadata.adopted_pid, updated_after)
                .ok()
                .flatten()
        }
        AgentHarness::Codex => {
            describe_pending_codex_observer(cwd, metadata.adopted_pid, updated_after)
                .ok()
                .flatten()
        }
        AgentHarness::Gemini => {
            crate::harness::gemini::describe_pending(cwd, metadata.adopted_pid, updated_after)
                .ok()
                .flatten()
        }
        AgentHarness::Opencode | AgentHarness::Zcode => crate::harness::opencode::describe_pending(
            &runtime.harness,
            metadata.adopted_pid,
            cwd,
            updated_after,
        )
        .ok()
        .flatten(),
        AgentHarness::Devin => Some("devin session has not appeared yet".to_string()),
        AgentHarness::Muse => Some("muse session has not appeared yet".to_string()),
        AgentHarness::Endchat => Some("the endchat profile has no state yet".to_string()),
        AgentHarness::Grok => Some("grok session has not appeared yet".to_string()),
        AgentHarness::Qwen => Some("qwen session has not appeared yet".to_string()),
        AgentHarness::Pi => Some("pi session has not appeared yet".to_string()),
        AgentHarness::Unknown => None,
    }
}

/// What one read of a harness's session found, which the observer applies to
/// the agent's runtime state.
#[derive(Debug)]
pub(crate) struct HarnessObservation {
    pub session_path: Option<String>,
    pub progress_summary: Option<String>,
    pub harness_mode: Option<String>,
    pub turn_phase: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub turn_state: AgentTurnState,
    pub last_turn_completed_at: Option<DateTime<Utc>>,
    pub observed_turn: Option<AgentObservedTurn>,
}

impl HarnessObservation {
    /// An agent that has no turn yet and waits for its first input.
    pub(crate) fn waiting_for_input() -> Self {
        Self {
            session_path: None,
            progress_summary: None,
            harness_mode: None,
            turn_phase: Some("idle".to_string()),
            updated_at: None,
            turn_state: AgentTurnState::WaitingOnUser,
            last_turn_completed_at: None,
            observed_turn: None,
        }
    }

    /// Falls back to the session file's modification time when the reader
    /// found no more specific progress time.
    pub(crate) fn from_details(
        session_path: &Path,
        details: HarnessObservationDetails,
        modified_at: DateTime<Utc>,
    ) -> Self {
        Self {
            session_path: Some(session_path.to_string_lossy().to_string()),
            progress_summary: details.progress_summary,
            harness_mode: details.harness_mode,
            turn_phase: details.turn_phase,
            updated_at: details.updated_at.or(Some(modified_at)),
            turn_state: details.turn_state,
            last_turn_completed_at: details.last_turn_completed_at,
            observed_turn: details.observed_turn,
        }
    }
}

/// What a provider transcript says about its agent, built by applying the
/// provider's record rules in file order.
#[derive(Debug, Default, PartialEq, Eq)]
struct TranscriptView {
    progress_summary: Option<String>,
    /// Whether the summary is a plan awaiting the user's approval.
    plan_proposed: bool,
    /// The latest input, including a tool call that keeps the turn running.
    last_input_at: Option<DateTime<Utc>>,
    last_reply_at: Option<DateTime<Utc>>,
}

impl TranscriptView {
    fn into_details(self) -> HarnessObservationDetails {
        let (turn_state, last_turn_completed_at) =
            derive_turn_state(self.last_input_at, self.last_reply_at);
        HarnessObservationDetails {
            progress_summary: self.progress_summary,
            harness_mode: self.plan_proposed.then(|| "plan".to_string()),
            turn_phase: None,
            updated_at: None,
            turn_state,
            last_turn_completed_at,
            observed_turn: None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct HarnessObservationDetails {
    pub progress_summary: Option<String>,
    pub harness_mode: Option<String>,
    pub turn_phase: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub turn_state: AgentTurnState,
    pub last_turn_completed_at: Option<DateTime<Utc>>,
    pub observed_turn: Option<AgentObservedTurn>,
}

/// Observes an endchat chat through its profile directory, which the
/// launch command names: whether a turn runs, and when the latest one ended.
/// Each turn is numbered by how many turns ended before it.
fn observe_endchat(
    cwd: &str,
    metadata: &AgentMetadata,
) -> anyhow::Result<Option<HarnessObservation>> {
    let Some(dir) = crate::endchat::profile_dir_of(&metadata.launch_cmd, cwd) else {
        return Ok(None);
    };
    let Some(state) = crate::endchat::read_state(&dir)? else {
        return Ok(None);
    };
    let ended = crate::endchat::last_ended_turn(&dir)?;
    let modified = |name: &str| {
        fs::metadata(dir.join(name))
            .and_then(|metadata| metadata.modified())
            .ok()
            .map(DateTime::<Utc>::from)
    };
    let updated_at = modified("state.json").max(modified("turns.jsonl"));
    let turn = |index: usize| format!("endchat:{}:{index}", dir.display());
    let observed_turn = if state.busy {
        Some(AgentObservedTurn {
            provider_turn_id: turn(ended.as_ref().map_or(0, |ended| ended.index + 1)),
            outcome: AgentObservedTurnOutcome::Running,
            started_at: state.since,
            completed_at: None,
            started_cursor: None,
            latest_cursor: None,
            primary_user_message_sha256: None,
            user_message_count: 0,
            final_message: None,
        })
    } else {
        ended.as_ref().map(|ended| AgentObservedTurn {
            provider_turn_id: turn(ended.index),
            outcome: if ended.ok {
                AgentObservedTurnOutcome::Completed
            } else {
                AgentObservedTurnOutcome::Aborted
            },
            started_at: None,
            completed_at: Some(ended.ended_at),
            started_cursor: None,
            latest_cursor: None,
            primary_user_message_sha256: None,
            user_message_count: 0,
            final_message: None,
        })
    };
    Ok(Some(HarnessObservation {
        session_path: Some(dir.to_string_lossy().into_owned()),
        progress_summary: state.doing.clone(),
        harness_mode: None,
        turn_phase: Some(if state.busy {
            state.doing.unwrap_or_else(|| "working".to_string())
        } else {
            "idle".to_string()
        }),
        updated_at,
        turn_state: if state.busy {
            AgentTurnState::WaitingOnAgent
        } else {
            AgentTurnState::WaitingOnUser
        },
        last_turn_completed_at: ended.map(|ended| ended.ended_at),
        observed_turn,
    }))
}

pub(crate) fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn settle_codex_turn_interrupted_by_process_restart(
    details: &mut HarnessObservationDetails,
    session_modified_at: std::time::SystemTime,
    process_started_at: Option<std::time::SystemTime>,
) {
    let Some(process_started_at) = process_started_at else {
        return;
    };
    let Some(turn) = details.observed_turn.as_mut() else {
        return;
    };
    if !matches!(turn.outcome, AgentObservedTurnOutcome::Running)
        || session_modified_at >= process_started_at
    {
        return;
    }

    details.turn_state = AgentTurnState::WaitingOnUser;
    details.turn_phase = Some("interrupted".to_string());
    turn.outcome = AgentObservedTurnOutcome::Aborted;
    turn.completed_at = Some(DateTime::<Utc>::from(process_started_at));
}

fn observe_claude_process(
    cwd: &str,
    metadata: &AgentMetadata,
    runtime: &AgentRuntimeSnapshot,
    expected: Option<&ExpectedAgentSession>,
) -> anyhow::Result<(Option<HarnessObservation>, Option<AgentBackgroundJob>)> {
    let expected_id = expected
        .filter(|expected| expected.harness == AgentHarness::Claude)
        .map(|expected| expected.session_id.as_str());
    let owned = match claude_session_owned_by_process(
        cwd,
        metadata.adopted_pid,
        metadata.adopted_start_time,
        &metadata.launch_cmd,
    )? {
        ClaudeOwnership::Owned(owned) => Some(owned),
        // Guessing from transcript timestamps would bind an unrelated session.
        ClaudeOwnership::UnresolvedJob { job_id, session_id } => {
            anyhow::bail!(
                "{}",
                dead_claude_job_message(&metadata.launch_cmd, &job_id, session_id.as_deref())
            )
        }
        ClaudeOwnership::Unknown => None,
    };
    if metadata.launch_supervisor.is_some() && owned.is_none() {
        // A sandbox may run several PID 2 processes or a different session in
        // the same project. Do not confirm it by transcript timestamps.
        return Ok((None, None));
    }
    if owned.is_none() && expected_id.is_none() && claude_process_unrecorded(metadata) {
        // Claude records each process's session, so a known process with no
        // record shows no session: a record lost, as when its disk was full,
        // leaves its own transcript empty, and the newest transcript in the
        // project is another Claude's.
        return Ok((None, None));
    }
    if let Some(owned) = owned.as_ref() {
        if expected_id.is_some_and(|expected| expected != owned.launched_id) {
            return Ok((None, None));
        }
    }
    let background_job = owned
        .as_ref()
        .and_then(|owned| Some((owned.job_id.clone()?, owned.current_id.clone())))
        .map(|(job_id, session_id)| AgentBackgroundJob {
            hint: running_claude_job_message(&metadata.launch_cmd, &job_id, &session_id),
            job_id,
            session_id,
        });
    let mut observation = match owned.as_ref() {
        // Until a new session's transcript exists, Claude's own report
        // below is all there is to observe, and the transcript is where the
        // session's input will be recorded.
        Some(owned) if !owned.transcript_written => claude_sessions_root_for(metadata.adopted_pid)
            .map(|root| HarnessObservation {
                session_path: Some(
                    root.join(claude_project_dir_name(cwd))
                        .join(format!("{}.jsonl", owned.current_id))
                        .to_string_lossy()
                        .into_owned(),
                ),
                progress_summary: None,
                harness_mode: None,
                turn_phase: None,
                updated_at: None,
                turn_state: AgentTurnState::Unknown,
                last_turn_completed_at: None,
                observed_turn: None,
            }),
        _ => observe_claude(
            cwd,
            metadata.adopted_pid,
            runtime.session_path.as_deref(),
            runtime.observer_started_at,
            owned
                .as_ref()
                .map(|owned| owned.current_id.as_str())
                .or(expected_id),
        )?,
    };
    // Claude's own report outranks inference from the transcript, which
    // cannot tell a running turn from input Claude showed without answering.
    if let (Some(observation), Some(reported)) = (
        observation.as_mut(),
        owned.as_ref().and_then(|owned| owned.status.as_ref()),
    ) {
        match reported.status.as_str() {
            "busy" => {
                observation.turn_state = AgentTurnState::WaitingOnAgent;
                observation.turn_phase = None;
                // Starting work acknowledges the input that started it.
                observation.updated_at = observation.updated_at.max(reported.changed_at);
            }
            // `shell` is idle at the prompt while a background shell task
            // runs, so the prompt takes input as it does when idle.
            "idle" | "shell" => {
                // A turn Wakterm saw running ended when Claude went idle,
                // including a turn that ended without a reply. An idle report
                // alone may date from the process start.
                if matches!(runtime.turn_state, AgentTurnState::WaitingOnAgent) {
                    observation.last_turn_completed_at =
                        observation.last_turn_completed_at.max(reported.changed_at);
                }
                observation.turn_state = AgentTurnState::WaitingOnUser;
                observation.turn_phase = Some("idle".to_string());
            }
            "waiting" => {
                observation.turn_state = AgentTurnState::WaitingOnUser;
                observation.turn_phase = Some(format!(
                    "{CLAUDE_WAITING_PHASE_PREFIX}{}",
                    reported.waiting_for.as_deref().unwrap_or("input")
                ));
            }
            _ => {}
        }
    }
    Ok((observation, background_job))
}

/// Whether the agent is Claude and its exact process has not yet written a
/// session record. Claude writes one only after startup prompts, such as
/// folder trust, are answered.
pub fn claude_session_record_missing(metadata: &AgentMetadata) -> bool {
    infer_harness(&metadata.launch_cmd, None) == AgentHarness::Claude
        && !matches!(
            claude_session_owned_by_process(
                &normalize_declared_cwd(&metadata.declared_cwd),
                metadata.adopted_pid,
                metadata.adopted_start_time,
                &metadata.launch_cmd,
            ),
            Ok(ClaudeOwnership::Owned(_))
        )
}

/// Whether Claude recorded a status change for the agent's exact process
/// after `since`. None when the agent has no confirmed Claude session record.
pub fn claude_status_changed_since(
    metadata: &AgentMetadata,
    since: std::time::SystemTime,
) -> Option<bool> {
    Some(claude_status_changed_at(metadata)? > DateTime::<Utc>::from(since))
}

/// When Claude last recorded a status change for the agent's exact
/// process. None when the agent has no confirmed Claude session record or
/// the record has no change time.
pub(crate) fn claude_status_changed_at(metadata: &AgentMetadata) -> Option<DateTime<Utc>> {
    claude_reported_status(metadata)?.changed_at
}

fn claude_reported_status(metadata: &AgentMetadata) -> Option<ClaudeReportedStatus> {
    if infer_harness(&metadata.launch_cmd, None) != AgentHarness::Claude {
        return None;
    }
    let ClaudeOwnership::Owned(owned) = claude_session_owned_by_process(
        &normalize_declared_cwd(&metadata.declared_cwd),
        metadata.adopted_pid,
        metadata.adopted_start_time,
        &metadata.launch_cmd,
    )
    .ok()?
    else {
        return None;
    };
    owned.status
}

/// Whether the harness records each input with its hash in the event stream,
/// as `input_accepted`.
pub fn records_input_events(harness: &AgentHarness) -> bool {
    matches!(
        harness,
        AgentHarness::Claude
            | AgentHarness::Codex
            | AgentHarness::Agy
            | AgentHarness::Devin
            | AgentHarness::Muse
            | AgentHarness::Grok
            | AgentHarness::Qwen
            | AgentHarness::Pi
    )
}

/// Whether a folder is a git repository's root, as git reads it: its `.git`
/// is a worktree's pointer file, or a folder with a `HEAD`. A stray empty
/// `.git` folder makes no repository.
fn is_git_root(dir: &Path) -> bool {
    let git = dir.join(".git");
    git.is_file() || git.join("HEAD").is_file()
}

/// The folders a Claude launch command adds with `--add-dir`, a relative
/// one resolved against `cwd`. Claude asks before using an added folder that
/// has no saved trust, so a restored agent would stop at that question.
pub fn claude_added_dirs(launch_cmd: &str, cwd: &str) -> Vec<String> {
    let Ok(argv) = shell_words::split(launch_cmd) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    let mut args = argv.iter();
    while let Some(arg) = args.next() {
        let dir = match arg.strip_prefix("--add-dir=") {
            Some(dir) => Some(dir.to_string()),
            None if arg == "--add-dir" => args.next().cloned(),
            None => None,
        };
        if let Some(dir) = dir {
            dirs.push(Path::new(cwd).join(dir).to_string_lossy().into_owned());
        }
    }
    dirs
}

/// Records in Claude's config that the folders of Claude agents are trusted,
/// so that Claude resumes there without its folder trust prompt. Claude
/// keys trust by the folder's git root, or the folder outside a repository,
/// and a trusted parent does not cover a folder that is its own git root.
/// Running with permissions bypassed never records trust, so an agent that
/// ran in a folder for days can stop at the prompt when it is resumed.
///
/// The config file is shared with running Claude processes, so the change
/// follows Claude's own protocol: hold the `.claude.json.lock` directory,
/// read the file again, change only this flag, and replace the file. All of
/// `cwds` are recorded in one read and at most one write, since Claude
/// processes starting at the same time take the same lock. Returns the
/// folders whose trust had to be recorded.
pub fn trust_claude_folders<'a>(
    cwds: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<Vec<String>> {
    let config = claude_sessions_root()
        .and_then(|root| Some(root.parent()?.parent()?.join(".claude.json")))
        .context("Claude's config file has no known location")?;
    let mut cwds = cwds
        .into_iter()
        .filter(|cwd| !cwd.is_empty())
        .collect::<Vec<_>>();
    cwds.sort_unstable();
    cwds.dedup();
    let mut keys = cwds
        .into_iter()
        .map(|cwd| {
            let folder = PathBuf::from(normalize_declared_cwd(cwd));
            folder
                .ancestors()
                .find(|dir| is_git_root(dir))
                .unwrap_or(&folder)
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    keys.sort();
    keys.dedup();

    // Claude replaces the file whole, so reading it unlocked sees a complete
    // version; when every folder is trusted already, the lock is not taken.
    let untrusted = |settings: &Value| {
        keys.iter()
            .filter(|key| {
                settings.pointer(&format!(
                    "/projects/{}/hasTrustDialogAccepted",
                    key.replace('~', "~0").replace('/', "~1")
                )) != Some(&Value::Bool(true))
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let read = || -> anyhow::Result<Value> {
        serde_json::from_slice(&fs::read(&config)?)
            .with_context(|| format!("parsing {}", config.display()))
    };
    if untrusted(&read()?).is_empty() {
        return Ok(Vec::new());
    }

    let _blocking = crate::main_thread_blocking::blocking("recording Claude folder trust");
    let lock = config.with_file_name(".claude.json.lock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while let Err(err) = fs::create_dir(&lock) {
        // Windows refuses to create a folder whose removal by the lock's
        // holder is still pending with access denied, not that it exists.
        let held = err.kind() == std::io::ErrorKind::AlreadyExists
            || (cfg!(windows) && err.kind() == std::io::ErrorKind::PermissionDenied);
        if !held || std::time::Instant::now() > deadline {
            return Err(err).with_context(|| format!("locking {}", config.display()));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let staged = config.with_file_name(format!(".claude.json.wakterm-{}", std::process::id()));
    let result = (|| {
        let mut settings = read()?;
        let missing = untrusted(&settings);
        let mut trusted = Vec::new();
        let projects = settings
            .as_object_mut()
            .context("Claude's config is not a JSON object")?
            .entry("projects")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .context("Claude's projects are not a JSON object")?;
        for key in missing {
            // A project entry Claude would not read is left alone, and the
            // other folders are still trusted.
            match projects
                .entry(key.clone())
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
            {
                Some(project) => {
                    project.insert("hasTrustDialogAccepted".to_string(), Value::Bool(true));
                    trusted.push(key);
                }
                None => log::warn!("Claude's project {key} is not a JSON object"),
            }
        }
        if trusted.is_empty() {
            return Ok(trusted);
        }
        let mut file = fs::File::create(&staged)?;
        std::io::Write::write_all(&mut file, &serde_json::to_vec_pretty(&settings)?)?;
        file.sync_all()?;
        drop(file);
        fs::set_permissions(&staged, fs::metadata(&config)?.permissions())?;
        fs::rename(&staged, &config)?;
        Ok(trusted)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    let _ = fs::remove_dir(&lock);
    result
}

/// Why the agent's exact Claude process must keep running while idle, or
/// None when it can be frozen. Freezing is safe only when every wakeup
/// reaches Claude as input through Wakterm: Claude reports itself idle with
/// no background task, no Remote Control session, no socket for messages
/// from other Claude sessions, and its own timers turned off in its
/// settings.
pub fn claude_freeze_blocker(metadata: &AgentMetadata) -> Option<&'static str> {
    let Some(status) = claude_reported_status(metadata) else {
        return Some("Claude reports no status for the process");
    };
    if status.status != "idle" {
        return Some("Claude is not idle");
    }
    if status.remote_control {
        return Some("a Remote Control session is connected");
    }
    if status.peer_messaging {
        return Some("Claude accepts messages from other Claude sessions");
    }
    if !claude_timers_disabled(Path::new(&normalize_declared_cwd(&metadata.declared_cwd))) {
        return Some("Claude's own timers are not turned off in its settings");
    }
    None
}

/// Whether Claude's settings turn off its scheduled tasks, with
/// CLAUDE_CODE_DISABLE_CRON=1 in their env, and deny ScheduleWakeup, for a
/// session in `cwd`. Project settings override user settings for the env
/// variable; a deny rule in any of them applies.
fn claude_timers_disabled(cwd: &Path) -> bool {
    let Some(config_dir) =
        claude_sessions_root().and_then(|root| root.parent().map(Path::to_path_buf))
    else {
        return false;
    };
    let settings = [
        config_dir.join("settings.json"),
        cwd.join(".claude").join("settings.json"),
        cwd.join(".claude").join("settings.local.json"),
    ]
    .into_iter()
    .filter_map(|path| serde_json::from_slice::<Value>(&fs::read(path).ok()?).ok())
    .collect::<Vec<_>>();
    let cron_disabled = settings
        .iter()
        .filter_map(|settings| settings.pointer("/env/CLAUDE_CODE_DISABLE_CRON"))
        .last()
        .is_some_and(|value| matches!(value.as_str(), Some("1" | "true")));
    let wakeup_denied = settings.iter().any(|settings| {
        settings
            .pointer("/permissions/deny")
            .and_then(Value::as_array)
            .is_some_and(|rules| {
                rules
                    .iter()
                    .any(|rule| rule.as_str() == Some("ScheduleWakeup"))
            })
    });
    cron_disabled && wakeup_denied
}

/// Whether Claude reports the agent's exact process idle at its prompt.
pub fn claude_reports_idle(metadata: &AgentMetadata) -> bool {
    claude_reported_status(metadata)
        .is_some_and(|status| matches!(status.status.as_str(), "idle" | "shell"))
}

/// Whether Claude still reports the agent's exact process idle, with no
/// status change since `since`. After a submitted prompt, this means Claude
/// neither started on it nor opened a dialog, so the prompt is still in its
/// input box and pressing Enter again submits it.
pub fn claude_idle_since(metadata: &AgentMetadata, since: std::time::SystemTime) -> bool {
    claude_reported_status(metadata).is_some_and(|status| {
        matches!(status.status.as_str(), "idle" | "shell")
            && status
                .changed_at
                .is_some_and(|changed_at| changed_at <= DateTime::<Utc>::from(since))
    })
}

/// Whether the observed Claude reports one of its dialogs open.
pub fn claude_dialog_open(runtime: &AgentRuntimeSnapshot) -> bool {
    runtime
        .turn_phase
        .as_deref()
        .and_then(|phase| phase.strip_prefix(CLAUDE_WAITING_PHASE_PREFIX))
        == Some("dialog open")
}

/// Whether the observed Claude reports it is waiting for the user's answer
/// to a question, which it labels `input needed`.
pub fn claude_waiting_for_input(runtime: &AgentRuntimeSnapshot) -> bool {
    runtime
        .turn_phase
        .as_deref()
        .and_then(|phase| phase.strip_prefix(CLAUDE_WAITING_PHASE_PREFIX))
        == Some("input needed")
}

/// Whether Claude reports the agent's exact process waiting for the user's
/// answer to a question, the only dialog it labels `input needed` that a
/// model turn can open.
pub(crate) fn claude_waiting_for_answer(metadata: &AgentMetadata) -> bool {
    claude_reported_status(metadata).is_some_and(|status| {
        status.status == "waiting" && status.waiting_for.as_deref() == Some("input needed")
    })
}

/// Whether the user's Claude keybindings change the keys of the question
/// dialog: its lists, question tabs, or confirmation.
pub(crate) fn claude_dialog_keys_rebound(pid: Option<u32>) -> bool {
    let Some(path) = claude_sessions_root_for(pid)
        .and_then(|projects| projects.parent().map(|root| root.join("keybindings.json")))
    else {
        return false;
    };
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    ["\"Select\"", "\"Tabs\"", "\"Confirmation\""]
        .iter()
        .any(|context| text.contains(context))
}

/// The action Claude's stash key runs, and the key it has by default.
const CLAUDE_STASH_ACTION: &str = "chat:stash";
const CLAUDE_STASH_DEFAULT_KEY: &str = "ctrl+s";

/// The bytes that press the key Claude's stash action is bound to, read
/// on each use from the `keybindings.json` of the config directory that the
/// Claude process `pid` runs with. The error says why no
/// key can be pressed: the action has none, or its key is not one that can
/// be sent as input.
pub(crate) fn claude_stash_key(pid: Option<u32>) -> Result<Vec<u8>, String> {
    let config = claude_sessions_root_for(pid)
        .and_then(|projects| projects.parent().map(|root| root.join("keybindings.json")))
        .and_then(|path| fs::read_to_string(path).ok());
    claude_stash_key_from(config.as_deref())
}

fn claude_stash_key_from(config: Option<&str>) -> Result<Vec<u8>, String> {
    // Claude appends the user's bindings to its defaults, and the last
    // binding of a key wins. A file it cannot use leaves the defaults.
    let mut bindings: Vec<(String, Option<String>)> = vec![(
        CLAUDE_STASH_DEFAULT_KEY.to_string(),
        Some(CLAUDE_STASH_ACTION.to_string()),
    )];
    let user_blocks = config
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|config| config.get("bindings").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    for block in &user_blocks {
        // Only bindings of the contexts active at the prompt apply.
        if !matches!(
            block.get("context").and_then(Value::as_str),
            Some("Chat" | "Global")
        ) {
            continue;
        }
        let Some(block_bindings) = block.get("bindings").and_then(Value::as_object) else {
            continue;
        };
        for (key, action) in block_bindings {
            let key = claude_key_name(key);
            bindings.retain(|(bound, _)| *bound != key);
            bindings.push((key, action.as_str().map(str::to_string)));
        }
    }
    let mut unsendable = None;
    for (key, action) in bindings.iter().rev() {
        if action.as_deref() != Some(CLAUDE_STASH_ACTION) {
            continue;
        }
        match claude_key_bytes(key) {
            Some(bytes) => return Ok(bytes),
            None => unsendable = unsendable.or(Some(key)),
        }
    }
    Err(match unsendable {
        Some(key) => format!(
            "Claude's stash action is bound to {key}, which Wakterm cannot send as key input"
        ),
        None => "Claude's stash action has no key in keybindings.json".to_string(),
    })
}

/// A key or chord from Claude's keybindings in one spelling: lowercase,
/// modifiers under one name each and in a fixed order.
fn claude_key_name(key: &str) -> String {
    key.split_whitespace()
        .map(|stroke| {
            let mut modifiers = Vec::new();
            let mut name = String::new();
            for part in stroke.split('+') {
                match part.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => modifiers.push("ctrl"),
                    "alt" | "opt" | "option" => modifiers.push("alt"),
                    "shift" => modifiers.push("shift"),
                    "meta" => modifiers.push("meta"),
                    "cmd" | "command" | "super" | "win" => modifiers.push("super"),
                    other => name = other.to_string(),
                }
            }
            modifiers.sort_unstable();
            modifiers.dedup();
            modifiers.push(&name);
            modifiers.join("+")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The bytes a terminal sends for a key or chord named by
/// `claude_key_name`, or None for one with no plain byte form: Ctrl with a
/// letter, or Alt or Meta with a letter or digit, optionally with Ctrl.
/// Ctrl+H, I, J and M are left out, since their bytes are Backspace, Tab
/// and Enter.
fn claude_key_bytes(key: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    for stroke in key.split(' ') {
        let mut parts = stroke.split('+').collect::<Vec<_>>();
        let name = parts.pop()?;
        let &[letter] = name.as_bytes() else {
            return None;
        };
        let ctrl = parts.contains(&"ctrl");
        let escape = parts.contains(&"alt") || parts.contains(&"meta");
        if parts
            .iter()
            .any(|part| !matches!(*part, "ctrl" | "alt" | "meta"))
            || !(ctrl || escape)
        {
            return None;
        }
        if escape {
            bytes.push(0x1b);
        }
        match (ctrl, letter) {
            (true, b'h' | b'i' | b'j' | b'm') => return None,
            (true, b'a'..=b'z') => bytes.push(letter & 0x1f),
            (false, b'a'..=b'z' | b'0'..=b'9') => bytes.push(letter),
            _ => return None,
        }
    }
    (!bytes.is_empty()).then_some(bytes)
}

/// Resume a Claude session in the pane with the pane's own launch flags.
/// An attach client has none, so it gets a plain command.
fn claude_pane_resume_command(launch_cmd: &str, session_id: &str) -> (String, bool) {
    let attached = claude_attach_job_id(launch_cmd).is_some();
    let command = native_resume_command(&AgentHarness::Claude, launch_cmd, session_id)
        .map(|command| {
            command
                .get_argv()
                .iter()
                .map(|arg| shell_words::quote(&arg.to_string_lossy()).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_else(|_| format!("claude --resume {session_id}"));
    (command, attached)
}

fn running_claude_job_message(launch_cmd: &str, job_id: &str, session_id: &str) -> String {
    let (resume, attached) = claude_pane_resume_command(launch_cmd, session_id);
    format!(
        "This conversation runs as Claude background job {job_id}, outside this pane, \
         and a mux restart will stop it. To move it into this pane, exit Claude, then run \
         `claude stop {job_id}` and `{resume}`{}.",
        if attached {
            " with your usual flags"
        } else {
            ""
        }
    )
}

fn dead_claude_job_message(launch_cmd: &str, job_id: &str, session_id: Option<&str>) -> String {
    let Some(session_id) = session_id else {
        return format!(
            "Claude background job {job_id} is not running, and its session could not be found."
        );
    };
    let (resume, attached) = claude_pane_resume_command(launch_cmd, session_id);
    format!(
        "Claude background job {job_id} is not running. To continue the conversation in \
         this pane, run `{resume}`{}.",
        if attached {
            " with your usual flags"
        } else {
            ""
        }
    )
}

enum ClaudeOwnership {
    Owned(OwnedClaudeSession),
    /// The process shows a background job, but no live worker runs it.
    /// The session comes from the job's saved state when it is known.
    UnresolvedJob {
        job_id: String,
        session_id: Option<String>,
    },
    Unknown,
}

/// The Claude session a live process shows. A TUI that moves its session to
/// the background keeps the registry's `sessionId` at the launched session
/// and records `parkedJobId`; `claude attach <job>` has no registry record.
/// Either way the conversation belongs to the background worker whose
/// registry record has that `jobId`.
struct OwnedClaudeSession {
    launched_id: String,
    current_id: String,
    /// Whether the current session has a transcript. A new session gets
    /// one only with its first input.
    transcript_written: bool,
    job_id: Option<String>,
    /// Claude's own report of the process.
    status: Option<ClaudeReportedStatus>,
}

/// The status Claude records for a process: `busy`, `idle`, `waiting` while
/// a dialog or question has the keyboard, or `shell` when idle while a
/// background shell task runs.
struct ClaudeReportedStatus {
    status: String,
    /// What a `waiting` process waits for, such as "dialog open".
    waiting_for: Option<String>,
    /// When the status last changed.
    changed_at: Option<DateTime<Utc>>,
    /// Whether a Remote Control session is connected.
    remote_control: bool,
    /// Whether the process accepts messages from other Claude sessions on
    /// its own socket.
    peer_messaging: bool,
}

/// The session a stopped or dead background job was running.
fn claude_job_saved_session(jobs_dir: &Path, job_id: &str) -> Option<String> {
    let bytes = fs::read(jobs_dir.join(job_id).join("state.json")).ok()?;
    let state: Value = serde_json::from_slice(&bytes).ok()?;
    state
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| is_uuid(id))
        .map(str::to_string)
}

fn claude_attach_job_id(launch_cmd: &str) -> Option<String> {
    let argv = shell_words::split(launch_cmd).ok()?;
    match argv.as_slice() {
        [_, command, job_id] if command == "attach" => Some(job_id.clone()),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn claude_background_session(
    sessions_dir: &Path,
    job_id: &str,
    cwd: &str,
) -> anyhow::Result<Option<(String, Option<ClaudeReportedStatus>)>> {
    let entries = match fs::read_dir(sessions_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&fs::read(&path)?) else {
            continue;
        };
        if record.get("kind").and_then(Value::as_str) != Some("bg")
            || record.get("jobId").and_then(Value::as_str) != Some(job_id)
            || record.get("cwd").and_then(Value::as_str) != Some(cwd)
        {
            continue;
        }
        let pid = record
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| <u32 as std::convert::TryFrom<u64>>::try_from(pid).ok());
        let start = record
            .get("procStart")
            .and_then(Value::as_str)
            .and_then(|start| start.parse::<u64>().ok());
        if linux_process_started_at(pid, start).is_none() {
            continue;
        }
        if let Some(session_id) = record
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| is_uuid(id))
        {
            return Ok(Some((
                session_id.to_string(),
                claude_record_status(&record),
            )));
        }
    }
    Ok(None)
}

/// The status a Claude session record reports.
fn claude_record_status(record: &Value) -> Option<ClaudeReportedStatus> {
    let status = record.get("status").and_then(Value::as_str)?;
    Some(ClaudeReportedStatus {
        status: status.to_string(),
        waiting_for: record
            .get("waitingFor")
            .and_then(Value::as_str)
            .map(str::to_string),
        changed_at: record
            .get("statusUpdatedAt")
            .and_then(Value::as_i64)
            .and_then(DateTime::<Utc>::from_timestamp_millis),
        remote_control: record
            .get("bridgeSessionId")
            .is_some_and(|id| !id.is_null()),
        peer_messaging: record
            .get("messagingSocketPath")
            .is_some_and(|path| !path.is_null()),
    })
}

#[cfg(any(target_os = "linux", windows))]
/// Reads the Claude session record at `registry` for a session in `cwd`,
/// when `identifies_process` confirms that the record names the exact
/// process, and resolves the session it is running.
fn claude_ownership_from_registry(
    root: &Path,
    sessions_dir: &Path,
    registry: &Path,
    cwd: &str,
    launch_cmd: &str,
    identifies_process: impl Fn(&Value) -> anyhow::Result<bool>,
) -> anyhow::Result<ClaudeOwnership> {
    let (launched_id, job_id, status) = match fs::read(registry) {
        Ok(bytes) => {
            let record: Value = serde_json::from_slice(&bytes)?;
            if !identifies_process(&record)?
                || record.get("kind").and_then(Value::as_str) != Some("interactive")
                || record.get("cwd").and_then(Value::as_str) != Some(cwd)
            {
                return Ok(ClaudeOwnership::Unknown);
            }
            let Some(session_id) = record
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| is_uuid(id))
            else {
                return Ok(ClaudeOwnership::Unknown);
            };
            let parked = record
                .get("parkedJobId")
                .and_then(Value::as_str)
                .map(str::to_string);
            (
                Some(session_id.to_string()),
                parked,
                claude_record_status(&record),
            )
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Some(job_id) = claude_attach_job_id(launch_cmd) else {
                return Ok(ClaudeOwnership::Unknown);
            };
            (None, Some(job_id), None)
        }
        Err(error) => return Err(error.into()),
    };
    let mut status = status;
    let mut parked = job_id;
    let current_id = match parked.clone().as_deref() {
        Some(job_id) => match claude_background_session(sessions_dir, job_id, cwd)? {
            Some((session_id, job_status)) => {
                // A window that moved its conversation to a background job
                // keeps the status it had then; the job reports the
                // conversation's own. The window's messaging and Remote
                // Control state stay its own.
                if let Some(job_status) = job_status {
                    status = Some(match status {
                        Some(window) => ClaudeReportedStatus {
                            remote_control: window.remote_control,
                            peer_messaging: window.peer_messaging,
                            ..job_status
                        },
                        None => job_status,
                    });
                }
                session_id
            }
            None => {
                let jobs_dir = sessions_dir.with_file_name("jobs");
                let job_session = claude_job_saved_session(&jobs_dir, job_id);
                // A window can keep a parked job's ID after the job has
                // finished and the window has gone on with its own
                // conversation. Its own session written since the job's
                // is where the conversation is.
                let modified = |id: &str| {
                    fs::metadata(
                        root.join(claude_project_dir_name(cwd))
                            .join(format!("{id}.jsonl")),
                    )
                    .and_then(|metadata| metadata.modified())
                    .ok()
                };
                let window_is_current = launched_id
                    .as_deref()
                    .and_then(modified)
                    .zip(job_session.as_deref().and_then(modified))
                    .is_some_and(|(window, job)| window > job);
                if !window_is_current {
                    return Ok(ClaudeOwnership::UnresolvedJob {
                        job_id: job_id.to_string(),
                        session_id: job_session,
                    });
                }
                parked = None;
                launched_id.clone().expect("checked above")
            }
        },
        None => launched_id.clone().expect("registry session without a job"),
    };
    let path = root
        .join(claude_project_dir_name(cwd))
        .join(format!("{current_id}.jsonl"));
    let transcript_written = path.is_file();
    // A session Claude started in this window has no transcript until its
    // first input; the window's own record already shows it started.
    let new_window_session = !transcript_written
        && parked.is_none()
        && launched_id.as_deref() == Some(current_id.as_str());
    if !new_window_session
        && (!transcript_written
            || claude_session_id(&path)?.as_deref() != Some(current_id.as_str())
            || !claude_session_is_interactive(&path)?)
    {
        return Ok(ClaudeOwnership::Unknown);
    }
    Ok(ClaudeOwnership::Owned(OwnedClaudeSession {
        launched_id: launched_id.unwrap_or_else(|| current_id.clone()),
        current_id,
        transcript_written,
        job_id: parked,
        status,
    }))
}

#[cfg(target_os = "linux")]
fn claude_session_owned_by_process(
    cwd: &str,
    pid: Option<u32>,
    start_time: Option<u64>,
    launch_cmd: &str,
) -> anyhow::Result<ClaudeOwnership> {
    let (Some(pid), Some(start_time)) = (pid, start_time) else {
        return Ok(ClaudeOwnership::Unknown);
    };
    if linux_process_started_at(Some(pid), Some(start_time)).is_none() {
        return Ok(ClaudeOwnership::Unknown);
    }
    let Some(root) = claude_sessions_root() else {
        return Ok(ClaudeOwnership::Unknown);
    };
    let status = match fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(status) => status,
        Err(_) => return Ok(ClaudeOwnership::Unknown),
    };
    let Some(namespace_pid) = status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .and_then(|ids| ids.split_whitespace().last())
        .and_then(|pid| pid.parse::<u32>().ok())
    else {
        return Ok(ClaudeOwnership::Unknown);
    };
    let sessions_dir = root
        .parent()
        .context("Claude projects root has no parent")?
        .join("sessions");
    let registry = sessions_dir.join(format!("{namespace_pid}.json"));
    claude_ownership_from_registry(&root, &sessions_dir, &registry, cwd, launch_cmd, |record| {
        let machine_id = fs::read_to_string(format!("/proc/{pid}/root/etc/machine-id"))?;
        let namespace = fs::read_link(format!("/proc/{pid}/ns/pid"))?;
        let domain = format!(
            "linux:{}:{}",
            machine_id.trim(),
            namespace.to_string_lossy()
        );
        let start = start_time.to_string();
        Ok(
            record.get("pid").and_then(Value::as_u64) == Some(u64::from(namespace_pid))
                && record.get("procStart").and_then(Value::as_str) == Some(start.as_str())
                && record.get("pidDomain").and_then(Value::as_str) == Some(domain.as_str())
                && linux_process_started_at(Some(pid), Some(start_time)).is_some(),
        )
    })
}

/// Wakterm resolves the session of a Claude background job only on Linux.
#[cfg(windows)]
fn claude_background_session(
    _sessions_dir: &Path,
    _job_id: &str,
    _cwd: &str,
) -> anyhow::Result<Option<(String, Option<ClaudeReportedStatus>)>> {
    Ok(None)
}

/// On Windows Claude records its process creation time as a FILETIME, in
/// `procStartFt`, and its domain as `win32:` with the lowercased host name.
/// A record that has only `procStart`, from Claude's PowerShell fallback,
/// cannot be matched exactly and is not trusted.
#[cfg(windows)]
fn claude_session_owned_by_process(
    cwd: &str,
    pid: Option<u32>,
    start_time: Option<u64>,
    launch_cmd: &str,
) -> anyhow::Result<ClaudeOwnership> {
    let (Some(pid), Some(start_time)) = (pid, start_time) else {
        return Ok(ClaudeOwnership::Unknown);
    };
    let Some(root) = claude_sessions_root_for(Some(pid)) else {
        return Ok(ClaudeOwnership::Unknown);
    };
    let sessions_dir = root
        .parent()
        .context("Claude projects root has no parent")?
        .join("sessions");
    let registry = sessions_dir.join(format!("{pid}.json"));
    claude_ownership_from_registry(&root, &sessions_dir, &registry, cwd, launch_cmd, |record| {
        let domain = format!(
            "win32:{}",
            hostname::get()?.to_string_lossy().to_lowercase()
        );
        let start = start_time.to_string();
        let _blocking =
            crate::main_thread_blocking::blocking("checking whether a process still runs");
        let still_running = procinfo::LocalProcessInfo::with_root_pid(pid)
            .map(|process| process.start_time)
            == Some(start_time);
        Ok(
            record.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
                && record.get("procStartFt").and_then(Value::as_str) == Some(start.as_str())
                && record.get("pidDomain").and_then(Value::as_str) == Some(domain.as_str())
                && still_running,
        )
    })
}

#[cfg(not(any(target_os = "linux", windows)))]
fn claude_session_owned_by_process(
    _cwd: &str,
    _pid: Option<u32>,
    _start_time: Option<u64>,
    _launch_cmd: &str,
) -> anyhow::Result<ClaudeOwnership> {
    Ok(ClaudeOwnership::Unknown)
}

/// Whether the agent's Claude process is known, outside a sandbox, and
/// this Claude keeps a record of each process's session, where the caller
/// found none valid for the process: missing, or left empty or cut off, as
/// when its disk was full.
fn claude_process_unrecorded(metadata: &AgentMetadata) -> bool {
    let (Some(pid), Some(_)) = (metadata.adopted_pid, metadata.adopted_start_time) else {
        return false;
    };
    if !cfg!(any(target_os = "linux", windows)) || metadata.launch_supervisor.is_some() {
        return false;
    }
    claude_sessions_root_for(Some(pid))
        .and_then(|root| root.parent().map(|home| home.join("sessions")))
        .is_some_and(|sessions| sessions.is_dir())
}

fn observe_claude(
    cwd: &str,
    pid: Option<u32>,
    preferred_session: Option<&str>,
    updated_after: Option<DateTime<Utc>>,
    expected_session_id: Option<&str>,
) -> anyhow::Result<Option<HarnessObservation>> {
    let Some(root) = claude_sessions_root_for(pid) else {
        return Ok(None);
    };
    let project_dir = root.join(claude_project_dir_name(cwd));
    if !project_dir.is_dir() {
        return Ok(None);
    }

    if let Some(expected_session_id) = expected_session_id {
        let expected_path = project_dir.join(format!("{expected_session_id}.jsonl"));
        if !expected_path.is_file()
            || claude_session_id(&expected_path)?.as_deref() != Some(expected_session_id)
        {
            return Ok(None);
        }
        let modified_at = DateTime::<Utc>::from(fs::metadata(&expected_path)?.modified()?);
        let details = read_last_claude_observation(&expected_path)?;
        return Ok(Some(HarnessObservation::from_details(
            &expected_path,
            details,
            modified_at,
        )));
    }

    if let Some(preferred_session) = preferred_session {
        let preferred_path = Path::new(preferred_session);
        if preferred_path.is_file() {
            let modified_at = DateTime::<Utc>::from(fs::metadata(preferred_path)?.modified()?);
            if updated_after
                .map(|cutoff| modified_at >= cutoff)
                .unwrap_or(true)
            {
                let details = read_last_claude_observation(preferred_path)?;
                return Ok(Some(HarnessObservation::from_details(
                    preferred_path,
                    details,
                    modified_at,
                )));
            }
        }
    }

    let prefer_earliest = updated_after.is_some();
    let mut selected: Option<(PathBuf, DateTime<Utc>)> = None;
    for entry in fs::read_dir(&project_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        if !claude_session_is_interactive(&path)? {
            continue;
        }
        let modified_at = DateTime::<Utc>::from(entry.metadata()?.modified()?);
        if updated_after
            .map(|cutoff| modified_at < cutoff)
            .unwrap_or(false)
        {
            continue;
        }
        match &selected {
            Some((_, existing_modified))
                if (prefer_earliest && *existing_modified <= modified_at)
                    || (!prefer_earliest && *existing_modified >= modified_at) => {}
            _ => selected = Some((path, modified_at)),
        }
    }

    let Some((session, modified_at)) = selected else {
        return Ok(None);
    };
    let details = read_last_claude_observation(&session)?;
    Ok(Some(HarnessObservation::from_details(
        &session,
        details,
        modified_at,
    )))
}

fn observe_codex(
    cwd: &str,
    preferred_session: Option<&str>,
    updated_after: Option<DateTime<Utc>>,
    process_id: Option<u32>,
    process_start_time: Option<u64>,
    expected_session_id: Option<&str>,
) -> anyhow::Result<Option<HarnessObservation>> {
    let process_session = match codex_session_owned_by_process(
        cwd,
        process_id,
        process_start_time,
        preferred_session,
        expected_session_id,
    )? {
        Some(path) => Some((path, true)),
        None => {
            match remote_codex_tui_session(process_id, process_start_time, expected_session_id)? {
                Some(remote) => remote.map(|path| (path, false)),
                // A Codex that holds no rollout open, such as a client of its
                // app-server daemon, is followed by the thread it reports it
                // shows, or the one Wakterm resumed in it.
                None if process_id.is_some() => match expected_session_id {
                    Some(thread_id) => {
                        codex_rollout_for_thread(process_id, thread_id)?.map(|path| (path, false))
                    }
                    None => None,
                },
                None => None,
            }
        }
    };
    if let Some((process_session, owned_by_process)) = process_session {
        let modified = fs::metadata(&process_session)?.modified()?;
        let modified_at = DateTime::<Utc>::from(modified);
        let mut details = read_last_codex_observation(&process_session)?;
        // A remote TUI's turn runs in its app-server, which outlives the TUI.
        #[cfg(target_os = "linux")]
        if owned_by_process {
            settle_codex_turn_interrupted_by_process_restart(
                &mut details,
                modified,
                linux_process_started_at(process_id, process_start_time),
            );
        }
        return Ok(Some(HarnessObservation::from_details(
            &process_session,
            details,
            modified_at,
        )));
    }

    let Some(root) = codex_sessions_root_for(process_id) else {
        return Ok(None);
    };

    #[cfg(target_os = "linux")]
    if process_id.is_some() || process_start_time.is_some() {
        // A known process's session is only what the process itself shows:
        // its remote resume command, its report or the session resumed in
        // it, or the rollout it holds open. A rollout from its folder could
        // be another process's, and a scan that ran only while no session
        // was known made a Codex holding no rollout open, such as a client
        // of its app-server daemon, alternate between a session and none.
        return Ok(None);
    }

    if let Some(preferred_session) = preferred_session {
        let preferred_path = Path::new(preferred_session);
        if preferred_path.is_file() && codex_session_matches_cwd(preferred_path, cwd)? {
            let modified_at = DateTime::<Utc>::from(fs::metadata(preferred_path)?.modified()?);
            if updated_after
                .map(|cutoff| modified_at >= cutoff)
                .unwrap_or(true)
            {
                let details = read_last_codex_observation(preferred_path)?;
                return Ok(Some(HarnessObservation::from_details(
                    preferred_path,
                    details,
                    modified_at,
                )));
            }
        }
    }

    let prefer_earliest = updated_after.is_some();
    let mut selected: Option<(PathBuf, DateTime<Utc>)> = None;
    let mut candidates = Vec::new();
    collect_codex_rollout_sessions(&root, &mut candidates)?;
    for path in candidates {
        if !codex_session_matches_cwd(&path, cwd)? {
            continue;
        }
        let modified_at = DateTime::<Utc>::from(fs::metadata(&path)?.modified()?);
        if updated_after
            .map(|cutoff| modified_at < cutoff)
            .unwrap_or(false)
        {
            continue;
        }
        match &selected {
            Some((_, existing_modified))
                if (prefer_earliest && *existing_modified <= modified_at)
                    || (!prefer_earliest && *existing_modified >= modified_at) => {}
            _ => selected = Some((path, modified_at)),
        }
    }

    let Some((session, modified_at)) = selected else {
        return Ok(None);
    };
    let details = read_last_codex_observation(&session)?;
    Ok(Some(HarnessObservation::from_details(
        &session,
        details,
        modified_at,
    )))
}

/// Claude names a project's transcript directory after its working
/// directory, with every character other than an ASCII letter or digit
/// replaced by `-`.
fn claude_project_dir_name(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn describe_pending_claude_observer(
    cwd: &str,
    pid: Option<u32>,
    updated_after: Option<DateTime<Utc>>,
) -> anyhow::Result<Option<String>> {
    let Some(root) = claude_sessions_root_for(pid) else {
        return Ok(None);
    };
    let project_dir = root.join(claude_project_dir_name(cwd));
    if !project_dir.is_dir() {
        return Ok(Some(
            "claude project directory has not appeared yet".to_string(),
        ));
    }

    let mut has_interactive = false;
    let mut has_recent_interactive = false;
    for entry in fs::read_dir(&project_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        if !claude_session_is_interactive(&path)? {
            continue;
        }
        has_interactive = true;
        let modified_at = DateTime::<Utc>::from(entry.metadata()?.modified()?);
        if updated_after
            .map(|cutoff| modified_at >= cutoff)
            .unwrap_or(true)
        {
            has_recent_interactive = true;
            break;
        }
    }

    Ok(Some(if has_recent_interactive {
        "claude session file exists but observer has not attached yet".to_string()
    } else if has_interactive {
        "claude project directory exists but no new interactive session file appeared yet"
            .to_string()
    } else {
        "claude project directory exists but no interactive session file appeared yet".to_string()
    }))
}

fn describe_pending_codex_observer(
    cwd: &str,
    pid: Option<u32>,
    updated_after: Option<DateTime<Utc>>,
) -> anyhow::Result<Option<String>> {
    let Some(root) = codex_sessions_root_for(pid) else {
        return Ok(None);
    };
    if !root.is_dir() {
        return Ok(Some(
            "codex session directory has not appeared yet".to_string(),
        ));
    }

    let mut has_matching_session = false;
    let mut has_recent_matching_session = false;
    let mut candidates = Vec::new();
    collect_codex_rollout_sessions(&root, &mut candidates)?;
    for path in candidates {
        if !codex_session_matches_cwd(&path, cwd)? {
            continue;
        }
        has_matching_session = true;
        let modified_at = DateTime::<Utc>::from(fs::metadata(&path)?.modified()?);
        if updated_after
            .map(|cutoff| modified_at >= cutoff)
            .unwrap_or(true)
        {
            has_recent_matching_session = true;
            break;
        }
    }

    Ok(Some(if has_recent_matching_session {
        // A rollout appeared but the pane's process does not hold it. Codex's
        // daemon_auto_start feature runs a plain TUI's conversation in a
        // background daemon, which no pane process identifies.
        if updated_after.is_some_and(|started| Utc::now() - started > Duration::seconds(10)) {
            "codex rollout session file exists but this pane's process does not hold it; if \
             Codex runs the conversation in its background daemon (the daemon_auto_start \
             feature), Wakterm cannot follow it: start Codex with \
             `codex -c features.daemon_auto_start=false` or `wakterm agent launch codex`"
                .to_string()
        } else {
            "codex rollout session file exists but observer has not attached yet".to_string()
        }
    } else if has_matching_session {
        "codex session history exists but no new rollout session file appeared yet".to_string()
    } else {
        "codex rollout session file has not appeared yet".to_string()
    }))
}

fn claude_sessions_root() -> Option<PathBuf> {
    claude_sessions_root_for(None)
}

/// Where the Claude Code process `pid` keeps its transcripts: the
/// `projects` directory of the config directory its environment's
/// CLAUDE_CONFIG_DIR names, `~/.claude` by default. A second account runs
/// with its own config directory, so this can differ between panes.
fn claude_sessions_root_for(pid: Option<u32>) -> Option<PathBuf> {
    std::env::var_os("WAKTERM_AGENT_CLAUDE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            harness_dir(
                pid,
                "CLAUDE_CONFIG_DIR",
                home_dir().map(|home| home.join(".claude")),
            )
            .map(|home| home.join("projects"))
        })
}

/// The directory a harness process's environment names in `variable`,
/// else `default`. Without the process's environment, such as for no
/// process or on a platform where it cannot be read, Wakterm's own
/// environment decides.
pub(crate) fn harness_dir(
    pid: Option<u32>,
    variable: &str,
    default: Option<PathBuf>,
) -> Option<PathBuf> {
    process_environment_value(pid, variable)
        .unwrap_or_else(|| std::env::var_os(variable))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or(default)
}

/// `variable` in the environment process `pid` started with: `Some(None)`
/// when the environment was read and lacks it, `None` when it could not be
/// read.
fn process_environment_value(pid: Option<u32>, variable: &str) -> Option<Option<OsString>> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let environ = fs::read(format!("/proc/{}/environ", pid?)).ok()?;
        let prefix = format!("{variable}=");
        Some(
            environ
                .split(|byte| *byte == 0)
                .find_map(|entry| entry.strip_prefix(prefix.as_bytes()))
                .map(|value| std::ffi::OsStr::from_bytes(value).to_os_string()),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, variable);
        None
    }
}

fn codex_sessions_root() -> Option<PathBuf> {
    codex_sessions_root_for(None)
}

/// Where the Codex process `pid` keeps its rollouts: the `sessions`
/// directory of the home its environment's CODEX_HOME names, `~/.codex` by
/// default.
fn codex_sessions_root_for(pid: Option<u32>) -> Option<PathBuf> {
    std::env::var_os("WAKTERM_AGENT_CODEX_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            harness_dir(
                pid,
                "CODEX_HOME",
                home_dir().map(|home| home.join(".codex")),
            )
            .map(|home| home.join("sessions"))
        })
}

pub(crate) fn zcode_db_path() -> Option<PathBuf> {
    std::env::var_os("WAKTERM_AGENT_ZCODE_DB")
        .map(PathBuf::from)
        .or_else(|| {
            home_dir().map(|home| home.join(".zcode").join("cli").join("db").join("db.sqlite"))
        })
}

pub fn native_resume_command(
    harness: &AgentHarness,
    launch_cmd: &str,
    session_id: &str,
) -> anyhow::Result<CommandBuilder> {
    anyhow::ensure!(
        !session_id.trim().is_empty(),
        "agent session ID must not be empty"
    );
    // An endchat profile is the whole conversation, so the same command
    // resumes it.
    if harness == &AgentHarness::Endchat {
        anyhow::ensure!(
            crate::endchat::profile_name(launch_cmd).is_some(),
            "endchat restore requires a chat command"
        );
        let argv = shell_words::split(launch_cmd).context("parsing agent launch command")?;
        return Ok(CommandBuilder::from_argv(
            argv.into_iter().map(OsString::from).collect(),
        ));
    }
    if matches!(
        harness,
        AgentHarness::Agy
            | AgentHarness::Claude
            | AgentHarness::Gemini
            | AgentHarness::Muse
            | AgentHarness::Grok
            | AgentHarness::Qwen
    ) {
        anyhow::ensure!(
            is_uuid(session_id.trim()),
            "{:?} restore requires an exact session UUID",
            harness
        );
    }
    if harness == &AgentHarness::Zcode {
        anyhow::ensure!(
            is_zcode_session_id(session_id.trim()),
            "zcode restore requires an exact sess_ session ID"
        );
    }
    if harness == &AgentHarness::Opencode {
        anyhow::ensure!(
            is_opencode_session_id(session_id.trim()),
            "opencode restore requires an exact ses_ session ID"
        );
    }
    if harness == &AgentHarness::Devin {
        anyhow::ensure!(
            is_devin_session_id(session_id.trim()),
            "devin restore requires an exact session ID"
        );
    }
    if harness == &AgentHarness::Pi {
        anyhow::ensure!(
            crate::harness::pi::is_session_id(session_id.trim()),
            "pi restore requires an exact session ID"
        );
    }
    let mut argv = shell_words::split(launch_cmd).context("parsing agent launch command")?;
    anyhow::ensure!(!argv.is_empty(), "agent launch command must not be empty");
    anyhow::ensure!(
        infer_harness(launch_cmd, None) == *harness,
        "restore requires a launch command for {:?}",
        harness
    );
    anyhow::ensure!(
        remove_native_resume_selector(harness, &mut argv),
        "automatic restore is not implemented for {:?}",
        harness
    );
    argv.push(
        match harness {
            AgentHarness::Agy => "--conversation",
            AgentHarness::Opencode | AgentHarness::Pi => "--session",
            AgentHarness::Claude
            | AgentHarness::Gemini
            | AgentHarness::Zcode
            | AgentHarness::Devin
            | AgentHarness::Grok
            | AgentHarness::Qwen => "--resume",
            AgentHarness::Codex | AgentHarness::Muse => "resume",
            _ => unreachable!(),
        }
        .to_string(),
    );
    argv.push(session_id.trim().to_string());
    if harness == &AgentHarness::Claude {
        if let Some(settings) = crate::claude_hooks::installed_settings() {
            argv.push("--settings".to_string());
            argv.push(settings.to_string_lossy().into_owned());
        }
    }
    let mut command = CommandBuilder::from_argv(argv.into_iter().map(OsString::from).collect());
    if harness == &AgentHarness::Claude {
        command.env_remove("CLAUDECODE");
    }
    Ok(command)
}

pub(crate) fn agent_observer_watch_roots(harness: &AgentHarness, cwd: &str) -> Vec<PathBuf> {
    let paths = match harness {
        AgentHarness::Agy => {
            crate::harness::agy::root().map(|root| vec![root.join("presence"), root.join("brain")])
        }
        AgentHarness::Claude => claude_sessions_root().map(|root| {
            let project = root.join(claude_project_dir_name(cwd));
            let mut paths = if project.is_dir() {
                vec![project]
            } else {
                vec![root.clone()]
            };
            if let Some(parent) = root.parent() {
                paths.push(parent.join("sessions"));
            }
            paths
        }),
        AgentHarness::Codex => Some(
            codex_sessions_root()
                .into_iter()
                .chain(
                    codex_homes(cwd)
                        .filter(|home| home.join("thread-writer-locks").is_dir())
                        .map(|home| home.join("sessions")),
                )
                .collect(),
        ),
        AgentHarness::Gemini => crate::harness::gemini::root().map(|root| {
            let project_dirs = crate::harness::gemini::project_dirs(&root, cwd).unwrap_or_default();
            if project_dirs.is_empty() {
                vec![root]
            } else {
                project_dirs
            }
        }),
        AgentHarness::Opencode | AgentHarness::Zcode => {
            crate::harness::opencode::schema_db_path(harness, None)
                .and_then(|path| path.parent().map(|path| vec![path.to_path_buf()]))
        }
        AgentHarness::Devin => crate::harness::devin::db_path()
            .and_then(|path| path.parent().map(|path| vec![path.to_path_buf()])),
        AgentHarness::Muse => {
            crate::harness::muse::data_dir_for(None).map(|data| vec![data.join("sessions")])
        }
        AgentHarness::Grok => crate::harness::grok::home_for(None)
            .map(|home| vec![crate::harness::grok::sessions_dir(&home)]),
        AgentHarness::Qwen => crate::harness::qwen::home_for(None)
            .map(|home| vec![home.join("projects"), home.join("sessions")]),
        AgentHarness::Pi => {
            crate::harness::pi::agent_dir_for(None).map(|dir| vec![dir.join("sessions")])
        }
        // Profiles named with a `/` live elsewhere and are read when the
        // observer polls.
        AgentHarness::Endchat => home_dir().map(|home| vec![home.join(".endchat")]),
        AgentHarness::Unknown => None,
    };

    paths
        .unwrap_or_default()
        .into_iter()
        .filter(|path| path.is_dir())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(crate) fn agent_observer_artifact_paths(
    harness: &AgentHarness,
    session_path: &str,
) -> Vec<PathBuf> {
    /// A SQLite database and the files it writes beside it.
    fn sqlite_files(database: &Path) -> Vec<PathBuf> {
        let path = database.to_string_lossy();
        ["", "-wal", "-shm", "-journal"]
            .iter()
            .map(|suffix| PathBuf::from(format!("{path}{suffix}")))
            .collect()
    }
    match harness {
        AgentHarness::Opencode | AgentHarness::Zcode => {
            crate::harness::opencode::parse_session_path(session_path)
                .map(|(path, _)| sqlite_files(&path))
                .unwrap_or_default()
        }
        AgentHarness::Devin => crate::harness::devin::parse_session_url(session_path)
            .map(|(path, _)| sqlite_files(&path))
            .unwrap_or_default(),
        AgentHarness::Grok => sqlite_files(Path::new(session_path)),
        AgentHarness::Endchat => ["state.json", "turns.jsonl"]
            .iter()
            .map(|name| Path::new(session_path).join(name))
            .collect(),
        AgentHarness::Agy
        | AgentHarness::Claude
        | AgentHarness::Codex
        | AgentHarness::Gemini
        | AgentHarness::Muse
        | AgentHarness::Qwen
        | AgentHarness::Pi => vec![PathBuf::from(session_path)],
        AgentHarness::Unknown => vec![],
    }
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn claude_session_is_interactive(path: &Path) -> anyhow::Result<bool> {
    let Some(first_line) = BufReader::new(fs::File::open(path)?)
        .lines()
        .next()
        .transpose()?
    else {
        return Ok(true);
    };
    let record: Value = serde_json::from_str(&first_line)?;
    Ok(record.get("type").and_then(Value::as_str) != Some("queue-operation"))
}

pub fn claude_session_id(path: &Path) -> anyhow::Result<Option<String>> {
    const MAX_SESSION_HEADER_RECORDS: usize = 64;
    let reader = BufReader::new(fs::File::open(path)?);
    for line in reader.lines().take(MAX_SESSION_HEADER_RECORDS) {
        let line = line?;
        let record: Value = serde_json::from_str(&line)
            .with_context(|| format!("parsing Claude session header {}", path.display()))?;
        if let Some(id) = record
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            anyhow::ensure!(is_uuid(id), "Claude session ID is not a UUID");
            return Ok(Some(id.to_string()));
        }
    }
    Ok(None)
}

fn codex_session_matches_cwd(path: &Path, cwd: &str) -> anyhow::Result<bool> {
    let Some(first_line) = BufReader::new(fs::File::open(path)?)
        .lines()
        .next()
        .transpose()?
    else {
        return Ok(false);
    };
    let record: Value = serde_json::from_str(&first_line)?;
    Ok(codex_session_record_is_user_visible(&record)
        && record
            .get("payload")
            .unwrap_or(&record)
            .get("cwd")
            .and_then(Value::as_str)
            == Some(cwd))
}

fn codex_session_record_is_user_visible(record: &Value) -> bool {
    let payload = record.get("payload").unwrap_or(&record);
    match payload.get("thread_source").and_then(Value::as_str) {
        Some("user") | None => !payload.get("source").is_some_and(|source| {
            source.as_object().is_some_and(|source| {
                source.contains_key("subagent") || source.contains_key("internal")
            })
        }),
        Some(_) => false,
    }
}

pub fn codex_session_id(path: &Path) -> anyhow::Result<Option<String>> {
    let Some(first_line) = BufReader::new(fs::File::open(path)?)
        .lines()
        .next()
        .transpose()?
    else {
        return Ok(None);
    };
    let record: Value = serde_json::from_str(&first_line)
        .with_context(|| format!("parsing Codex session header {}", path.display()))?;
    let id = record
        .get("session_id")
        .or_else(|| record.get("id"))
        .or_else(|| {
            record
                .get("payload")
                .and_then(|payload| payload.get("session_id"))
        })
        .or_else(|| record.get("payload").and_then(|payload| payload.get("id")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned);
    Ok(id)
}

pub fn restorable_session_id(
    harness: &AgentHarness,
    path: &Path,
) -> anyhow::Result<Option<String>> {
    match harness {
        AgentHarness::Agy => Ok(path
            .ancestors()
            .nth(3)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .filter(|conversation_id| is_uuid(conversation_id))
            .map(ToOwned::to_owned)),
        AgentHarness::Claude => claude_session_id(path),
        AgentHarness::Codex => codex_session_id(path),
        AgentHarness::Zcode => Ok(path
            .to_str()
            .and_then(crate::harness::opencode::parse_session_path)
            .map(|(_, session_id)| session_id)
            .filter(|session_id| is_zcode_session_id(session_id))),
        AgentHarness::Opencode => Ok(path
            .to_str()
            .and_then(crate::harness::opencode::parse_session_path)
            .map(|(_, session_id)| session_id)
            .filter(|session_id| is_opencode_session_id(session_id))),
        AgentHarness::Muse => Ok(crate::harness::muse::session_id_of(path)),
        AgentHarness::Grok => Ok(crate::harness::grok::session_id_of(path)),
        AgentHarness::Qwen => Ok(crate::harness::qwen::session_id_of(path)),
        AgentHarness::Pi => Ok(crate::harness::pi::session_id_of(path)),
        AgentHarness::Gemini => {
            Ok(crate::harness::gemini::session_id_of(path).filter(|id| is_uuid(id)))
        }
        AgentHarness::Endchat => Ok(path.is_dir().then(|| path.to_string_lossy().into_owned())),
        AgentHarness::Devin => Ok(path
            .to_str()
            .and_then(crate::harness::devin::parse_session_url)
            .map(|(_, session_id)| session_id)
            .filter(|session_id| is_devin_session_id(session_id))),
        _ => Ok(None),
    }
}

/// When the process `process_id`, whose start time is
/// `expected_start_time`, started, where Wakterm can tell.
pub(crate) fn process_started_at(
    process_id: Option<u32>,
    expected_start_time: Option<u64>,
) -> Option<DateTime<Utc>> {
    #[cfg(target_os = "linux")]
    return linux_process_started_at(process_id, expected_start_time).map(DateTime::from);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (process_id, expected_start_time);
        None
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn linux_process_started_at(
    process_id: Option<u32>,
    expected_start_time: Option<u64>,
) -> Option<std::time::SystemTime> {
    let (Some(process_id), Some(expected_start_time)) = (process_id, expected_start_time) else {
        return None;
    };
    let stat = fs::read_to_string(format!("/proc/{process_id}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    let actual_start_time = fields.split_whitespace().nth(19)?.parse::<u64>().ok()?;
    if actual_start_time != expected_start_time {
        return None;
    }

    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks_per_second <= 0 {
        return None;
    }
    // Read before the time since boot, so that a pause between the two makes
    // the start early rather than late: what the process writes right after
    // it starts must not seem older than it. /proc/uptime is cut to 10 ms,
    // which would make every start late.
    let now = std::time::SystemTime::now();
    let mut since_boot = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut since_boot) } != 0 {
        return None;
    }
    let booted_at = now.checked_sub(std::time::Duration::new(
        since_boot.tv_sec as u64,
        since_boot.tv_nsec as u32,
    ))?;
    booted_at.checked_add(std::time::Duration::from_secs_f64(
        actual_start_time as f64 / ticks_per_second as f64,
    ))
}

#[cfg(target_os = "linux")]
fn codex_session_owned_by_process(
    cwd: &str,
    process_id: Option<u32>,
    process_start_time: Option<u64>,
    preferred_session: Option<&str>,
    expected_session_id: Option<&str>,
) -> anyhow::Result<Option<PathBuf>> {
    let (Some(process_id), Some(process_start_time)) = (process_id, process_start_time) else {
        return Ok(None);
    };
    if linux_process_started_at(Some(process_id), Some(process_start_time)).is_none() {
        return Ok(None);
    }

    // Each thread lists only the children it spawned. The Codex launcher
    // spawns the process that writes the rollout from a secondary thread.
    fn collect_pids(pid: u32, pids: &mut Vec<u32>) {
        pids.push(pid);
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            return;
        };
        for task in tasks.flatten() {
            let Ok(children) = fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in children
                .split_whitespace()
                .filter_map(|child| child.parse().ok())
            {
                collect_pids(child, pids);
            }
        }
    }

    let canonical_preferred = preferred_session
        .map(Path::new)
        .map(|path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
    let mut pids = Vec::new();
    collect_pids(process_id, &mut pids);
    let mut selected: Option<(PathBuf, std::time::SystemTime)> = None;
    let mut preferred_match = None;
    let mut expected_match = None;

    for pid in pids {
        let paths = match fs::read_dir(format!("/proc/{pid}/fd")) {
            Ok(entries) => entries
                .flatten()
                .filter_map(|entry| fs::read_link(entry.path()).ok())
                .collect(),
            // Codex marks itself as not dumpable, which hides its open files.
            Err(_) => codex_rollouts_locked_by(pid, cwd, canonical_preferred.as_deref())?,
        };
        for path in paths {
            let canonical_path = path.canonicalize().unwrap_or(path);
            if !canonical_path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
                .unwrap_or(false)
                || !codex_session_matches_cwd(&canonical_path, cwd)?
            {
                continue;
            }
            if expected_session_id.is_some_and(|expected| {
                codex_session_id(&canonical_path).ok().flatten().as_deref() == Some(expected)
            }) {
                expected_match = Some(canonical_path.clone());
            }
            if canonical_preferred.as_ref() == Some(&canonical_path) {
                preferred_match = Some(canonical_path.clone());
            }
            let modified = fs::metadata(&canonical_path)?.modified()?;
            if selected
                .as_ref()
                .map(|(_, current)| *current >= modified)
                .unwrap_or(false)
            {
                continue;
            }
            selected = Some((canonical_path, modified));
        }
    }

    Ok(expected_match
        .or_else(|| selected.map(|(path, _)| path))
        .or(preferred_match))
}

/// The rollouts of the threads the Codex process `pid` writes. Codex locks
/// `thread-writer-locks/THREAD.lock` in its home for each of them for as long
/// as it writes the thread, and the kernel lists who holds a lock to everyone.
/// Its environment, which can name another home than the default one, is as
/// hidden as its open files, so the first home where it holds a lock is its.
#[cfg(target_os = "linux")]
fn codex_rollouts_locked_by(
    pid: u32,
    cwd: &str,
    preferred: Option<&Path>,
) -> anyhow::Result<Vec<PathBuf>> {
    use std::os::unix::fs::MetadataExt;
    let held = write_locked_inodes(&fs::read_to_string("/proc/locks")?, pid);
    // ~/.codex/sessions/2026/12/28/rollout-....jsonl
    let known_home = preferred
        .and_then(|rollout| rollout.ancestors().nth(5))
        .map(Path::to_path_buf);
    for home in known_home.into_iter().chain(codex_homes(cwd)) {
        let Ok(locks) = fs::read_dir(home.join("thread-writer-locks")) else {
            continue;
        };
        let threads = locks
            .flatten()
            .filter(|lock| lock.metadata().is_ok_and(|lock| held.contains(&lock.ino())))
            .filter_map(|lock| {
                let name = lock.file_name().into_string().ok()?;
                let thread_id = name.strip_suffix(".lock")?;
                is_uuid(thread_id).then(|| thread_id.to_string())
            })
            .collect::<Vec<_>>();
        if threads.is_empty() {
            continue;
        }
        let mut rollouts = Vec::new();
        for thread_id in threads {
            let suffix = format!("-{thread_id}.jsonl");
            let known = preferred.filter(|path| {
                path.is_file() && path.to_str().is_some_and(|path| path.ends_with(&suffix))
            });
            rollouts.extend(match known {
                Some(path) => Some(path.to_path_buf()),
                None => codex_rollout_in(&home.join("sessions"), &thread_id)?,
            });
        }
        return Ok(rollouts);
    }
    Ok(Vec::new())
}

/// The homes a Codex working in `cwd` may use: the default one, then `cwd`
/// itself and every `.codex*` folder in it and in the user's home.
fn codex_homes(cwd: &str) -> impl Iterator<Item = PathBuf> {
    let default = codex_sessions_root().and_then(|root| root.parent().map(Path::to_path_buf));
    let cwd = PathBuf::from(cwd);
    default.into_iter().chain(Some(cwd.clone())).chain(
        vec![Some(cwd), home_dir()]
            .into_iter()
            .flatten()
            .flat_map(|folder| {
                fs::read_dir(folder)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(".codex"))
                    .map(|entry| entry.path())
                    .collect::<Vec<_>>()
            }),
    )
}

/// The home that holds the Codex thread `thread_id` of an agent in `cwd`,
/// when it is another than the default one. A copy of a home, such as a
/// backup, holds the thread too, as it was then, so the home whose rollout of
/// it was written last is the one in use.
pub(crate) fn other_codex_home_of_thread(cwd: &str, thread_id: &str) -> Option<PathBuf> {
    let default = codex_sessions_root()?;
    codex_homes(cwd)
        .filter_map(|home| {
            let rollout = codex_rollout_in(&home.join("sessions"), thread_id).ok()??;
            let written = fs::metadata(rollout)
                .and_then(|meta| meta.modified())
                .ok()?;
            Some((written, home))
        })
        .max_by_key(|(written, _)| *written)
        .map(|(_, home)| home)
        .filter(|home| home.join("sessions") != default)
}

/// The inodes `pid` holds an exclusive `flock` on, from the text of
/// `/proc/locks`, whose lines read
/// `98: FLOCK  ADVISORY  WRITE 3394810 103:04:53780692 0 EOF`. A line for a
/// waiting process has `->` after its number. The device is not compared,
/// since Btrfs shows another one here than for the file.
#[cfg(target_os = "linux")]
fn write_locked_inodes(locks: &str, pid: u32) -> std::collections::HashSet<u64> {
    let pid = pid.to_string();
    locks
        .lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().skip(1).collect::<Vec<_>>();
            match fields.as_slice() {
                ["FLOCK", _, "WRITE", holder, file, ..] if *holder == pid => {
                    file.rsplit(':').next()?.parse().ok()
                }
                _ => None,
            }
        })
        .collect()
}

/// A remote Codex TUI's rollout is held open by its app-server, not by the
/// TUI, so the confirmed process's own `resume <thread>` names its session.
/// None when the process is no remote TUI; Some with no rollout when it is
/// one whose thread is not the expected one or has no rollout.
#[cfg(target_os = "linux")]
fn remote_codex_tui_session(
    process_id: Option<u32>,
    process_start_time: Option<u64>,
    expected_session_id: Option<&str>,
) -> anyhow::Result<Option<Option<PathBuf>>> {
    let (Some(process_id), Some(process_start_time)) = (process_id, process_start_time) else {
        return Ok(None);
    };
    let _blocking = crate::main_thread_blocking::blocking("reading a Codex process tree");
    let Some(remote) = LocalProcessInfo::with_root_pid(process_id)
        .as_ref()
        .and_then(remote_codex_tui)
        .filter(|remote| remote.pid == process_id && remote.start_time == process_start_time)
    else {
        return Ok(None);
    };
    if expected_session_id.is_some_and(|expected| expected != remote.thread_id) {
        return Ok(Some(None));
    }
    codex_rollout_for_thread(Some(process_id), &remote.thread_id).map(Some)
}

/// The rollout of the Codex thread `thread_id`, under the sessions folder of
/// the Codex process `process_id`.
fn codex_rollout_for_thread(
    process_id: Option<u32>,
    thread_id: &str,
) -> anyhow::Result<Option<PathBuf>> {
    match codex_sessions_root_for(process_id) {
        Some(root) => codex_rollout_in(&root, thread_id),
        None => Ok(None),
    }
}

/// The rollout of the Codex thread `thread_id` under the sessions folder
/// `root`.
fn codex_rollout_in(root: &Path, thread_id: &str) -> anyhow::Result<Option<PathBuf>> {
    let suffix = format!("-{thread_id}.jsonl");
    let mut candidates = Vec::new();
    collect_codex_rollout_sessions(root, &mut candidates)?;
    for path in candidates {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(&suffix))
            && codex_session_id(&path)?.as_deref() == Some(thread_id)
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

#[cfg(not(target_os = "linux"))]
fn remote_codex_tui_session(
    _process_id: Option<u32>,
    _process_start_time: Option<u64>,
    _expected_session_id: Option<&str>,
) -> anyhow::Result<Option<Option<PathBuf>>> {
    Ok(None)
}

#[cfg(not(target_os = "linux"))]
fn codex_session_owned_by_process(
    _cwd: &str,
    _process_id: Option<u32>,
    _process_start_time: Option<u64>,
    _preferred_session: Option<&str>,
    _expected_session_id: Option<&str>,
) -> anyhow::Result<Option<PathBuf>> {
    Ok(None)
}

/// The plain rollouts under `root`. Codex compresses a rollout untouched
/// for a week into `rollout-*.jsonl.zst`, and decompresses it back to its
/// plain path before a resumed session writes to it, so a session Wakterm
/// follows is always a plain `.jsonl`.
fn collect_codex_rollout_sessions(root: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    if !root.is_dir() {
        return Ok(());
    }

    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_codex_rollout_sessions(&path, out)?;
            continue;
        }

        if path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
            .unwrap_or(false)
        {
            out.push(path);
        }
    }

    Ok(())
}

fn derive_turn_state(
    last_user_at: Option<DateTime<Utc>>,
    last_assistant_at: Option<DateTime<Utc>>,
) -> (AgentTurnState, Option<DateTime<Utc>>) {
    match (last_user_at, last_assistant_at) {
        (Some(user_at), Some(assistant_at)) if assistant_at >= user_at => {
            (AgentTurnState::WaitingOnUser, Some(assistant_at))
        }
        (Some(_), Some(assistant_at)) => (AgentTurnState::WaitingOnAgent, Some(assistant_at)),
        (Some(_), None) => (AgentTurnState::WaitingOnAgent, None),
        (None, Some(assistant_at)) => (AgentTurnState::WaitingOnUser, Some(assistant_at)),
        (None, None) => (AgentTurnState::Unknown, None),
    }
}

fn parse_record_timestamp(record: &Value) -> Option<DateTime<Utc>> {
    record
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_timestamp)
}

pub(crate) fn parse_rfc3339_timestamp(ts: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

pub(crate) fn parse_unix_millis(millis: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_millis_opt(millis).single()
}

pub(crate) fn cwd_lookup_variants(cwd: &str) -> Vec<String> {
    let mut candidates = vec![cwd.to_string()];
    if cwd != "/" {
        let trimmed = cwd.trim_end_matches('/');
        if !trimmed.is_empty() && trimmed != cwd {
            candidates.push(trimmed.to_string());
        }
    }
    candidates
}

pub(crate) fn extract_message_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        let text = text.trim();
        if !text.is_empty() {
            return Some(text.to_string());
        }
        return None;
    }

    let Some(blocks) = content.as_array() else {
        return None;
    };
    let mut parts = vec![];
    for block in blocks {
        if let Some(text) = block.get("text").and_then(Value::as_str) {
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// The text of a Claude user record, or None for a record that carries only
/// tool results.
/// How much of a Claude transcript before its end is read for the messages
/// Claude had queued: more than any turn's queue records.
const CLAUDE_QUEUE_TAIL_BYTES: u64 = 8 * 1024 * 1024;

/// Each restored Claude agent's transcript, its length when the restore was
/// prepared, before the resumed process could write to it, and when the
/// process the restart stopped had started.
static CLAUDE_TRANSCRIPT_ENDS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, (PathBuf, u64, DateTime<Utc>)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Notes a Claude agent's transcript, `<session_id>.jsonl` in its project's
/// folder, and its current length, as the restore that resumes the session
/// is prepared, with when the stopped process started, from its start time
/// in clock ticks since boot. Nothing is noted when that time is unknown.
pub fn note_claude_transcript_at_restore(
    agent_id: &str,
    cwd: &str,
    session_id: &str,
    stopped_process_start_ticks: Option<u64>,
) {
    let (Some(root), Some(started)) = (
        claude_sessions_root(),
        stopped_process_start_ticks.and_then(started_at_from_boot_ticks),
    ) else {
        return;
    };
    let path = root
        .join(claude_project_dir_name(&normalize_declared_cwd(cwd)))
        .join(format!("{session_id}.jsonl"));
    if let Ok(meta) = fs::metadata(&path) {
        CLAUDE_TRANSCRIPT_ENDS
            .lock()
            .unwrap()
            .insert(agent_id.to_string(), (path, meta.len(), started));
    }
}

/// Resumes a Claude at the effort level its session last used. By itself,
/// Claude resumes at the level saved for the session's model, and keeps one
/// chosen for a single session, or carried over to a fallback model, only
/// for one process. The level is given for that model alone, in Wakterm's
/// settings file, except `max`, which only `--effort` accepts. A level chosen
/// later with `/effort` still wins over either.
pub(crate) fn keep_claude_effort(command: &mut CommandBuilder, cwd: &str, session_id: &str) {
    let Some(root) = claude_sessions_root() else {
        return;
    };
    let path = root
        .join(claude_project_dir_name(cwd))
        .join(format!("{session_id}.jsonl"));
    let used = match claude_effort_used(&path) {
        Ok(Some(used)) => used,
        Ok(None) => return,
        Err(err) => {
            log::warn!(
                "could not read the effort level of {}: {err:#}",
                path.display()
            );
            return;
        }
    };
    let argv = command.get_argv_mut();
    match (used.level.as_str(), &used.model) {
        ("max", _) => {
            drop_effort_option(argv);
            argv.extend(["--effort".into(), "max".into()]);
        }
        ("low" | "medium" | "high" | "xhigh", Some(model)) => {
            let Some(settings) = argv.iter_mut().find(|arg| {
                arg.to_str()
                    .is_some_and(crate::claude_hooks::is_settings_path)
            }) else {
                return;
            };
            match crate::claude_hooks::settings_with_effort(
                Path::new(&*settings),
                model,
                &used.level,
            ) {
                Ok(path) => {
                    *settings = path.into();
                    // The launch option would win over the settings.
                    drop_effort_option(argv);
                }
                Err(err) => log::warn!(
                    "session {session_id} resumes at the effort level saved for {model}, not \
                     {}: {err:#}",
                    used.level
                ),
            }
        }
        _ => {}
    }
}

fn drop_effort_option(argv: &mut Vec<OsString>) {
    if let Some(launched) = argv.iter().position(|arg| arg == "--effort") {
        argv.drain(launched..(launched + 2).min(argv.len()));
    }
    argv.retain(|arg| !arg.to_string_lossy().starts_with("--effort="));
}

/// The effort level a Claude session last used.
#[derive(Debug, PartialEq, Eq)]
struct ClaudeEffort {
    level: String,
    /// The model it was used with, unless that changed since the last reply,
    /// which names the only model ID the transcript holds.
    model: Option<String>,
}

/// The effort of a Claude transcript's session: the one its last reply used,
/// or the one `/effort` set since. One set during a turn is recorded only
/// with the next turn's replies.
fn claude_effort_used(path: &Path) -> anyhow::Result<Option<ClaudeEffort>> {
    const SET_EFFORT: &str = "<local-command-stdout>Set effort level to ";
    const SET_MODEL: &str = "<local-command-stdout>Set model to ";
    let mut set: Option<String> = None;
    let mut used = None;
    visit_lines_reverse(path, |line| {
        if !["\"effort\"", SET_EFFORT, SET_MODEL]
            .iter()
            .any(|part| line.contains(part))
        {
            return Ok(false);
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return Ok(false);
        };
        if record["isSidechain"] == true {
            return Ok(false);
        }
        match record["type"].as_str() {
            Some("assistant") => {
                let Some(level) = record["effort"].as_str() else {
                    return Ok(false);
                };
                used = Some(ClaudeEffort {
                    level: set.take().unwrap_or_else(|| level.to_string()),
                    model: record["message"]["model"].as_str().map(str::to_string),
                });
            }
            Some("user") => {
                let text = record["message"]["content"].as_str().unwrap_or_default();
                if let Some(rest) = text.strip_prefix(SET_EFFORT) {
                    set.get_or_insert_with(|| {
                        rest.chars()
                            .take_while(|c| c.is_ascii_alphanumeric())
                            .collect()
                    });
                } else if text.starts_with(SET_MODEL) {
                    // The level was set for a model no reply names yet.
                    used = set.take().map(|level| ClaudeEffort { level, model: None });
                }
            }
            _ => {}
        }
        Ok(used.is_some())
    })?;
    Ok(used.or_else(|| set.map(|level| ClaudeEffort { level, model: None })))
}

/// When a process started, from its start time in clock ticks since boot,
/// as `/proc/<pid>/stat` gives it; Linux only.
fn started_at_from_boot_ticks(ticks: u64) -> Option<DateTime<Utc>> {
    #[cfg(target_os = "linux")]
    {
        let uptime = fs::read_to_string("/proc/uptime")
            .ok()?
            .split_whitespace()
            .next()?
            .parse::<f64>()
            .ok()?;
        let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks_per_second <= 0 {
            return None;
        }
        let booted_at = Utc::now() - chrono::Duration::milliseconds((uptime * 1000.0) as i64);
        Some(
            booted_at
                + chrono::Duration::milliseconds((ticks * 1000 / ticks_per_second as u64) as i64),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = ticks;
        None
    }
}

/// The transcript a restored Claude agent's resumed process continues, its
/// length before that process started, and when the stopped one started.
pub fn claude_transcript_at_restore(agent_id: &str) -> Option<(PathBuf, u64, DateTime<Utc>)> {
    CLAUDE_TRANSCRIPT_ENDS
        .lock()
        .unwrap()
        .get(agent_id)
        .cloned()
}

/// The messages a Claude process had queued but not used when it stopped,
/// in the order they arrived: input sent while a turn ran, which Claude
/// holds in memory, so a process that stops drops it. Reads the transcript
/// up to `end`, its length before the resumed process could write to it,
/// taking only messages queued once the stopped process had started: a
/// message lost at an earlier restart was never used either.
///
/// Claude records each message's arrival (`queue-operation` `enqueue`, with
/// its text) and its leaving the queue, by a `remove` carrying its text,
/// whatever the reason, by a `dequeue` followed by the user record that
/// starts the next turn with it, or with it and other queued messages
/// merged, by a `queued_command` attachment when it
/// is taken into the running turn, or by `popAll` or `popOne` when it is
/// pulled back into the input box. A message is retired only when such a
/// record names its text, so a record of a message queued before the part
/// read changes nothing. Background task notices are left out, since the
/// restart that stopped the process stopped their tasks too.
pub fn claude_unread_queued_input(
    transcript: &Path,
    end: u64,
    stopped_process_started: DateTime<Utc>,
) -> anyhow::Result<Vec<String>> {
    let start = end.saturating_sub(CLAUDE_QUEUE_TAIL_BYTES);
    Ok(
        read_claude_queue(transcript, start, end, stopped_process_started)?
            .unread
            .into_iter()
            .filter(|content| !content.starts_with("<task-notification>"))
            .collect(),
    )
}

/// The messages Claude queued in a part of its transcript.
struct ClaudeQueue {
    /// Every one, oldest first.
    queued: Vec<String>,
    /// Those it had not taken out of its queue by the end of the part.
    unread: std::collections::VecDeque<String>,
}

/// Reads the messages queued since `since` from the lines of the transcript
/// that start between bytes `start` and `end`.
fn read_claude_queue(
    transcript: &Path,
    start: u64,
    end: u64,
    since: DateTime<Utc>,
) -> anyhow::Result<ClaudeQueue> {
    let mut file = fs::File::open(transcript)?;
    // From the byte before, so that only a line cut off at `start` is
    // skipped, not one that starts there.
    let from = start.saturating_sub(1);
    file.seek(SeekFrom::Start(from))?;
    let mut reader = BufReader::new(file.take(end.saturating_sub(from)));
    if start > 0 {
        reader.read_until(b'\n', &mut Vec::new())?;
    }
    let mut queued = Vec::new();
    let mut queue: std::collections::VecDeque<String> = Default::default();
    let retire = |queue: &mut std::collections::VecDeque<String>, text: &str| {
        let text = text.trim();
        if let Some(position) = queue.iter().position(|queued| queued.trim() == text) {
            queue.remove(position);
        }
    };
    let mut dequeued = false;
    for line in reader.lines() {
        let Ok(record) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        match record.get("type").and_then(Value::as_str) {
            Some("queue-operation") => {
                let content = record.get("content").and_then(Value::as_str);
                match (record.get("operation").and_then(Value::as_str), content) {
                    (Some("enqueue"), Some(content))
                        if parse_record_timestamp(&record).is_some_and(|at| at >= since) =>
                    {
                        queued.push(content.to_string());
                        queue.push_back(content.to_string());
                    }
                    (Some("remove"), Some(content)) => retire(&mut queue, content),
                    (Some("dequeue"), _) => dequeued = true,
                    (Some("popOne"), _) => {
                        queue.pop_back();
                    }
                    (Some("popAll"), _) => queue.clear(),
                    _ => {}
                }
            }
            Some("attachment") => {
                let attachment = record.get("attachment");
                if attachment
                    .and_then(|a| a.get("type"))
                    .and_then(Value::as_str)
                    == Some("queued_command")
                {
                    if let Some(prompt) = attachment
                        .and_then(|a| a.get("prompt"))
                        .and_then(Value::as_str)
                    {
                        retire(&mut queue, prompt);
                    }
                }
            }
            Some("user") => {
                let queued = record.get("promptSource").and_then(Value::as_str) == Some("queued");
                if dequeued || queued {
                    if let Some(text) = claude_user_text(&record) {
                        // Claude can send several queued messages as one
                        // record, which names the others and holds their
                        // text together.
                        if record.get("mergedSendUuids").is_some() {
                            queue.retain(|queued| !text.contains(queued.trim()));
                        } else {
                            retire(&mut queue, &text);
                        }
                    }
                }
                dequeued = false;
            }
            _ => {}
        }
    }
    Ok(ClaudeQueue {
        queued,
        unread: queue,
    })
}

/// The questions of the AskUserQuestion calls a Claude process left
/// unanswered when it stopped, in the order asked: calls in its transcript
/// up to `end` with no tool result after them. Claude records the answer to
/// a question as the call's tool result, as it does when the user declines
/// it, and a resumed process records the result of a call its stopped
/// process left open, after `end`.
pub fn claude_unanswered_questions(transcript: &Path, end: u64) -> anyhow::Result<Vec<String>> {
    let mut file = fs::File::open(transcript)?;
    let start = end.saturating_sub(CLAUDE_QUEUE_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file.take(end - start));
    if start > 0 {
        // The first line read is cut off.
        reader.read_until(b'\n', &mut Vec::new())?;
    }
    let mut open: Vec<(String, Vec<String>)> = Vec::new();
    for line in reader.lines() {
        let Ok(record) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        let Some(content) = record.pointer("/message/content").and_then(Value::as_array) else {
            continue;
        };
        for item in content {
            match item.get("type").and_then(Value::as_str) {
                Some("tool_use")
                    if item.get("name").and_then(Value::as_str) == Some("AskUserQuestion") =>
                {
                    let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
                    let questions = item
                        .pointer("/input/questions")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|question| question.get("question")?.as_str())
                        .map(str::to_string)
                        .collect();
                    open.push((id.to_string(), questions));
                }
                Some("tool_result") => {
                    let id = item.get("tool_use_id").and_then(Value::as_str);
                    open.retain(|(asked, _)| Some(asked.as_str()) != id);
                }
                _ => {}
            }
        }
    }
    Ok(open
        .into_iter()
        .flat_map(|(_, questions)| questions)
        .collect())
}

pub(crate) fn claude_user_text(record: &Value) -> Option<String> {
    match record.get("message")?.get("content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let texts = blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

/// The text the user has typed into Claude's input box, read from the
/// pane's visible lines, or None when the box is empty or not on screen.
/// The box is the prompt line, `❯` and a space right after a horizontal
/// rule, and the lines below it up to the next rule. Claude draws a prompt
/// suggestion in the empty box dimmed; typed text is drawn at normal
/// intensity.
pub fn claude_draft(lines: &[wakterm_term::Line]) -> Option<String> {
    let is_rule = |line: &wakterm_term::Line| line.as_str().trim_start().starts_with('─');
    let prompt = claude_prompt_row(lines)?;
    let mut draft = String::new();
    for (offset, line) in lines[prompt..].iter().enumerate() {
        if offset > 0 && is_rule(line) {
            break;
        }
        let typed: String = line
            .visible_cells()
            .skip_while(|cell| offset == 0 && cell.str() != "❯")
            .skip(usize::from(offset == 0))
            .filter(|cell| cell.attrs().intensity() != wakterm_term::Intensity::Half)
            .map(|cell| cell.str().to_string())
            .collect();
        let typed = typed.trim().trim_matches('\u{a0}');
        if !typed.is_empty() {
            if !draft.is_empty() {
                draft.push('\n');
            }
            draft.push_str(typed);
        }
    }
    (!draft.is_empty()).then_some(draft)
}

/// The index of the line that starts Claude's input box: `❯` and a space
/// right after a horizontal rule.
pub(crate) fn claude_prompt_row(lines: &[wakterm_term::Line]) -> Option<usize> {
    let is_rule = |line: &wakterm_term::Line| line.as_str().trim_start().starts_with('─');
    (1..lines.len()).rev().find(|&index| {
        is_rule(&lines[index - 1])
            && lines[index]
                .as_str()
                .trim_start()
                .strip_prefix('❯')
                .is_some_and(|rest| rest.starts_with(['\u{a0}', ' ']))
    })
}

/// The text Claude's input box shows, when all of it is on the box's first
/// row.
pub fn claude_draft_on_prompt_row(lines: &[wakterm_term::Line]) -> Option<String> {
    let prompt = claude_prompt_row(lines)?;
    let draft = claude_draft(lines)?;
    (claude_draft(&lines[prompt - 1..=prompt]).as_ref() == Some(&draft)).then_some(draft)
}

/// Whether the cursor, at `column` of line `row` of the pane's visible
/// lines, is where Claude's input box starts. Claude keeps the terminal
/// cursor at its input caret, so what the box shows after a caret there is
/// either text the caret was moved back over or cells left from an earlier
/// drawing, which the screen alone cannot tell apart.
pub fn claude_caret_at_box_start(lines: &[wakterm_term::Line], row: usize, column: usize) -> bool {
    let Some(prompt) = claude_prompt_row(lines) else {
        return false;
    };
    row == prompt
        && lines[prompt]
            .visible_cells()
            .find(|cell| cell.str() == "❯")
            .is_some_and(|marker| column == marker.cell_index() + 2)
}

/// The slash command a Claude user record holds, as the command and its
/// arguments, such as `/model opus`. Claude records a slash command as
/// `<command-name>`, `<command-message>` and `<command-args>` tags, and
/// under the command's own name when an alias was typed: `/new` is recorded
/// as `/clear`.
pub(crate) fn claude_command_text(text: &str) -> Option<String> {
    let tagged = |tag: &str| {
        let (_, rest) = text.split_once(&format!("<{tag}>"))?;
        Some(rest.split_once(&format!("</{tag}>"))?.0.trim())
    };
    if !text.trim_start().starts_with("<command-name>") {
        return None;
    }
    let name = tagged("command-name")?;
    Some(match tagged("command-args") {
        Some(args) if !args.is_empty() => format!("{name} {args}"),
        _ => name.to_string(),
    })
}

/// Whether the harness records a slash command it runs in a way that does
/// not name the text sent: Claude under the command's own name when an
/// alias was typed, and agy as the conversation switch a command such as
/// `/new` makes.
pub fn confirms_commands(harness: &AgentHarness) -> bool {
    matches!(harness, AgentHarness::Claude | AgentHarness::Agy)
}

/// Whether text sent to Claude is a slash command.
pub fn is_claude_command(text: &str) -> bool {
    let text = text.trim();
    text.starts_with('/') && !text.contains('\n')
}

/// Claude stores pasted input inside a `<pasted_content id="N">` wrapper.
/// Returns the pasted text when the message is exactly one such paste.
pub(crate) fn unwrap_claude_paste(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("<pasted_content id=\"") else {
        return trimmed;
    };
    let Some((id, body)) = rest.split_once("\">") else {
        return trimmed;
    };
    body.strip_suffix(&format!("</pasted_content id=\"{id}\">"))
        .map(str::trim)
        .unwrap_or(trimmed)
}

/// How long both a Claude transcript and Claude's idle report must be
/// unchanged before the report ends a turn that has no reply. Claude
/// reports idle before it finishes writing the turn's final records, so a
/// reply can reach the transcript after the idle report.
const CLAUDE_IDLE_SETTLE: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether the transcript and the idle report, reported at `idle_since`,
/// have both been unchanged for the settle period. An idle report without
/// a time is judged by the transcript alone.
pub(crate) fn claude_idle_settled(path: &Path, idle_since: Option<DateTime<Utc>>) -> bool {
    let settled = |at: std::time::SystemTime| {
        at.elapsed()
            .is_ok_and(|elapsed| elapsed >= CLAUDE_IDLE_SETTLE)
    };
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(settled)
        && idle_since.is_none_or(|at| settled(at.into()))
}

fn read_last_claude_observation(path: &Path) -> anyhow::Result<HarnessObservationDetails> {
    Ok(read_transcript_view(path, apply_claude_record)?.into_details())
}

/// Updates `view` with one Claude transcript record, read in file order.
fn apply_claude_record(view: &mut TranscriptView, record: &Value) {
    let at = parse_record_timestamp(record);
    match record.get("type").and_then(Value::as_str) {
        Some("user") => {
            view.last_input_at = at.or(view.last_input_at);
        }
        Some("assistant") => {
            let Some(content) = record
                .get("message")
                .and_then(|message| message.get("content"))
                .and_then(Value::as_array)
            else {
                view.last_reply_at = at.or(view.last_reply_at);
                return;
            };
            // A tool call keeps the turn running until Claude replies to its
            // result, except for tools that wait on the user's answer.
            if content.iter().any(|block| {
                block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && !matches!(
                        block.get("name").and_then(Value::as_str),
                        Some("ExitPlanMode" | "AskUserQuestion")
                    )
            }) {
                view.last_input_at = at.or(view.last_input_at);
            } else {
                view.last_reply_at = at.or(view.last_reply_at);
            }

            let mut parts = vec![];
            let mut proposes_plan = false;
            for block in content {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            let text = text.trim();
                            if !text.is_empty() {
                                parts.push(text.to_string());
                            }
                        }
                    }
                    Some("tool_use")
                        if block.get("name").and_then(Value::as_str) == Some("ExitPlanMode") =>
                    {
                        if let Some(plan) = block
                            .get("input")
                            .and_then(|input| input.get("plan"))
                            .and_then(Value::as_str)
                        {
                            let plan = plan.trim();
                            if !plan.is_empty() {
                                proposes_plan = true;
                                parts.push(format!("PLAN: {plan}"));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !parts.is_empty() {
                view.progress_summary = Some(truncate_summary(&parts.join("\n")));
                view.plan_proposed = proposes_plan;
            }
        }
        _ => {}
    }
}

/// The view of a whole transcript under a provider's record rules. It reads
/// backwards from the end only until the latest summary, input, and reply
/// are found, then applies those records in file order, so the cost follows
/// the current turn rather than the transcript's length.
fn read_transcript_view(
    path: &Path,
    apply: fn(&mut TranscriptView, &Value),
) -> anyhow::Result<TranscriptView> {
    let mut tail = vec![];
    let mut found = TranscriptView::default();
    visit_lines_reverse(path, |line| {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return Ok(false);
        };
        let mut single = TranscriptView::default();
        apply(&mut single, &record);
        found.progress_summary = found.progress_summary.take().or(single.progress_summary);
        found.last_input_at = found.last_input_at.or(single.last_input_at);
        found.last_reply_at = found.last_reply_at.or(single.last_reply_at);
        tail.push(record);
        Ok(found.progress_summary.is_some()
            && found.last_input_at.is_some()
            && found.last_reply_at.is_some())
    })?;
    let mut view = TranscriptView::default();
    for record in tail.iter().rev() {
        apply(&mut view, record);
    }
    Ok(view)
}

pub(crate) fn visit_lines_reverse(
    path: &Path,
    mut visitor: impl FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    const CHUNK_SIZE: usize = 64 * 1024;

    let mut file = fs::File::open(path)?;
    let mut pos = file.seek(SeekFrom::End(0))?;
    let mut tail = Vec::new();

    while pos > 0 {
        let read_len = CHUNK_SIZE.min(pos as usize);
        pos -= read_len as u64;
        file.seek(SeekFrom::Start(pos))?;

        let mut chunk = vec![0u8; read_len];
        file.read_exact(&mut chunk)?;
        chunk.extend_from_slice(&tail);

        let mut end = chunk.len();
        while let Some(idx) = chunk[..end].iter().rposition(|&byte| byte == b'\n') {
            let mut line = &chunk[idx + 1..end];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            if !line.is_empty() {
                if let Ok(line) = std::str::from_utf8(line) {
                    if visitor(line)? {
                        return Ok(());
                    }
                }
            }
            end = idx;
        }

        tail.clear();
        tail.extend_from_slice(&chunk[..end]);
    }

    if tail.last() == Some(&b'\r') {
        tail.pop();
    }
    if !tail.is_empty() {
        if let Ok(line) = std::str::from_utf8(&tail) {
            visitor(line)?;
        }
    }

    Ok(())
}

fn codex_record_turn_id(record: &Value) -> Option<&str> {
    let payload = record.get("payload")?;
    payload.get("turn_id").and_then(Value::as_str).or_else(|| {
        payload
            .get("internal_chat_message_metadata_passthrough")
            .and_then(|metadata| metadata.get("turn_id"))
            .and_then(Value::as_str)
    })
}

fn codex_record_cursor(record: &Value) -> Option<u64> {
    record.get("ordinal").and_then(Value::as_u64)
}

pub(crate) fn codex_response_message_text(payload: &Value) -> Option<String> {
    let content = payload.get("content")?.as_array()?;
    let parts = content
        .iter()
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

pub(crate) fn codex_response_message_is_synthetic_context(payload: &Value) -> bool {
    payload
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|content| {
            content.iter().any(|block| {
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|text| {
                        text.starts_with("<environment_context>")
                            && text.ends_with("</environment_context>")
                    })
            })
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexOutputMessage {
    pub start_offset: u64,
    pub end_offset: u64,
    pub record_sha256: String,
    pub turn_id: Option<String>,
    pub timestamp: Option<DateTime<Utc>>,
    pub text: String,
}

const MAX_CODEX_OUTPUT_RECORDS_PER_READ: usize = 1024;
const MAX_CODEX_OUTPUT_BYTES_PER_READ: u64 = 1024 * 1024;

fn codex_assistant_output_text(record: &Value) -> Option<String> {
    if record.get("type").and_then(Value::as_str) != Some("response_item") {
        return None;
    }
    let payload = record.get("payload")?;
    if payload.get("type").and_then(Value::as_str) != Some("message")
        || payload.get("role").and_then(Value::as_str) != Some("assistant")
    {
        return None;
    }
    let parts = payload
        .get("content")?
        .as_array()?
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("output_text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

#[cfg(test)]
pub(crate) fn codex_complete_tail_offset(path: &Path) -> anyhow::Result<u64> {
    let mut file = fs::File::open(path)?;
    codex_complete_tail_offset_from_file(&mut file)
}

pub(crate) fn codex_complete_tail_offset_from_file(file: &mut fs::File) -> anyhow::Result<u64> {
    const CHUNK_SIZE: usize = 64 * 1024;

    let len = file.seek(SeekFrom::End(0))?;
    if len == 0 {
        return Ok(0);
    }

    let mut pos = len;
    while pos > 0 {
        let read_len = CHUNK_SIZE.min(pos as usize);
        pos -= read_len as u64;
        file.seek(SeekFrom::Start(pos))?;
        let mut chunk = vec![0; read_len];
        file.read_exact(&mut chunk)?;
        if let Some(index) = chunk.iter().rposition(|byte| *byte == b'\n') {
            return Ok(pos + index as u64 + 1);
        }
    }
    Ok(0)
}

#[cfg(test)]
pub(crate) fn read_codex_output_messages(
    path: &Path,
    offset: u64,
    limit: usize,
) -> anyhow::Result<(Vec<CodexOutputMessage>, u64, bool)> {
    let mut file = fs::File::open(path)?;
    read_codex_output_messages_from_file(&mut file, offset, limit)
}

pub(crate) fn read_codex_output_messages_from_file(
    file: &mut fs::File,
    offset: u64,
    limit: usize,
) -> anyhow::Result<(Vec<CodexOutputMessage>, u64, bool)> {
    let complete_tail = codex_complete_tail_offset_from_file(file)?;
    anyhow::ensure!(
        offset <= complete_tail,
        "cursor offset {offset} is past the complete Codex session tail {complete_tail}"
    );

    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file.take(complete_tail - offset));
    let mut messages = Vec::new();
    let mut next_offset = offset;
    let limit = limit.max(1);
    let mut records_read = 0;

    loop {
        if records_read >= MAX_CODEX_OUTPUT_RECORDS_PER_READ
            || (records_read > 0
                && next_offset.saturating_sub(offset) >= MAX_CODEX_OUTPUT_BYTES_PER_READ)
        {
            break;
        }
        let start_offset = next_offset;
        let remaining_bytes =
            MAX_CODEX_OUTPUT_BYTES_PER_READ.saturating_sub(next_offset.saturating_sub(offset));
        let mut line = Vec::new();
        let read = reader
            .by_ref()
            .take(remaining_bytes + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if read as u64 > remaining_bytes || line.last() != Some(&b'\n') {
            if records_read > 0 {
                break;
            }
            anyhow::bail!(
                "Codex output record at offset {start_offset} exceeds the {} byte read bound",
                MAX_CODEX_OUTPUT_BYTES_PER_READ
            );
        }
        records_read += 1;
        next_offset += read as u64;
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            // Match Panetone's existing behavior for a malformed complete
            // record: skip it and advance. Incomplete records are excluded by
            // complete_tail and are retried on the next read.
            continue;
        };
        let Some(text) = codex_assistant_output_text(&record) else {
            continue;
        };
        messages.push(CodexOutputMessage {
            start_offset,
            end_offset: next_offset,
            record_sha256: format!("{:x}", Sha256::digest(&line)),
            turn_id: codex_record_turn_id(&record).map(str::to_string),
            timestamp: parse_record_timestamp(&record),
            text,
        });
        if messages.len() >= limit {
            break;
        }
    }

    Ok((messages, next_offset, next_offset < complete_tail))
}

/// The hash that identifies input in Agent API events, such as
/// `input_accepted` and `turn_started`: the SHA-256 of the trimmed text with
/// each tab as four spaces. Claude records a pasted tab as four spaces, and
/// puts a backslash into a `<pasted_content` or `</pasted_content` tag inside
/// a paste, which is left out, so the text sent and the text recorded hash
/// alike.
pub fn message_sha256(message: &str) -> String {
    format!("{:x}", Sha256::digest(comparable_message(message)))
}

/// A message without the differences agents record it with.
pub(crate) fn comparable_message(message: &str) -> String {
    lazy_static::lazy_static! {
        static ref ESCAPED_TAG: regex::Regex =
            regex::Regex::new(r"<\\+(/?pasted_content)").expect("a valid pattern");
    }
    let message = message.trim().replace('\t', "    ");
    ESCAPED_TAG.replace_all(&message, "<$1").into_owned()
}

fn read_last_codex_observation(path: &Path) -> anyhow::Result<HarnessObservationDetails> {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CodexTaskLifecycle {
        Running,
        Completed,
        Aborted,
    }

    let mut summary = None;
    let mut summary_fallback = None;
    let mut harness_mode = None;
    let mut turn_phase = None;
    let mut saw_task_started = false;
    let mut saw_task_complete = false;
    let mut last_user_at = None;
    let mut last_assistant_at = None;
    let mut last_lifecycle = None;
    let mut last_lifecycle_at = None;
    let mut previous_turn_completed_at = None;
    let mut current_turn_id = None;
    let mut current_turn_latest_cursor = None;
    let mut current_turn_started_cursor = None;
    let mut current_turn_started_at = None;
    let mut current_turn_completed_at = None;
    let mut current_turn_primary_user_sha256 = None;
    let mut current_turn_user_message_count = 0_u32;
    let mut current_turn_last_assistant_message = None;
    let mut saw_current_turn_start = false;
    visit_lines_reverse(path, |line| {
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            return Ok(false);
        };
        let record_turn_id = codex_record_turn_id(&record);
        if current_turn_id.is_none() {
            current_turn_id = record_turn_id.map(str::to_string);
            current_turn_latest_cursor = codex_record_cursor(&record);
        }
        let belongs_to_current_turn = match (current_turn_id.as_deref(), record_turn_id) {
            (Some(current), Some(record)) => current == record,
            (None, _) => true,
            _ => false,
        };
        match record.get("type").and_then(Value::as_str) {
            Some("turn_context") => {
                if harness_mode.is_none() {
                    if let Some(mode) = record
                        .get("payload")
                        .and_then(|payload| payload.get("collaboration_mode"))
                        .and_then(|mode| mode.get("mode"))
                        .and_then(Value::as_str)
                    {
                        let mode = mode.trim();
                        if !mode.is_empty() {
                            harness_mode = Some(mode.to_string());
                        }
                    }
                }
            }
            Some("response_item") => {
                let Some(payload) = record.get("payload") else {
                    return Ok(false);
                };
                if payload.get("type").and_then(Value::as_str) != Some("message") {
                    return Ok(false);
                }
                match payload.get("role").and_then(Value::as_str) {
                    Some("assistant") => {
                        if last_assistant_at.is_none() {
                            last_assistant_at = parse_record_timestamp(&record);
                        }
                        if belongs_to_current_turn && current_turn_last_assistant_message.is_none()
                        {
                            current_turn_last_assistant_message =
                                codex_response_message_text(payload);
                        }
                        if summary.is_none() {
                            let Some(content) = payload.get("content").and_then(Value::as_array)
                            else {
                                return Ok(false);
                            };
                            let mut parts = vec![];
                            for block in content {
                                if block.get("type").and_then(Value::as_str) == Some("output_text")
                                {
                                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                                        let text = text.trim();
                                        if !text.is_empty() {
                                            parts.push(text.to_string());
                                        }
                                    }
                                }
                            }
                            if !parts.is_empty() {
                                summary = Some(truncate_summary(&parts.join("\n")));
                            }
                        }
                    }
                    Some("user") => {
                        if codex_response_message_is_synthetic_context(payload) {
                            return Ok(false);
                        }
                        if last_user_at.is_none() {
                            last_user_at = parse_record_timestamp(&record);
                        }
                        if belongs_to_current_turn {
                            if let Some(message) = codex_response_message_text(payload) {
                                if current_turn_primary_user_sha256.is_none() {
                                    current_turn_primary_user_sha256 =
                                        Some(message_sha256(&message));
                                }
                                current_turn_user_message_count += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Some("event_msg") => {
                let Some(payload) = record.get("payload") else {
                    return Ok(false);
                };
                match payload.get("type").and_then(Value::as_str) {
                    Some("user_message") => {
                        if last_user_at.is_none() {
                            last_user_at = parse_record_timestamp(&record);
                        }
                    }
                    Some("task_started") => {
                        if !belongs_to_current_turn {
                            return Ok(false);
                        }
                        saw_task_started = true;
                        saw_current_turn_start = current_turn_id.is_some();
                        current_turn_started_cursor = codex_record_cursor(&record);
                        current_turn_started_at = parse_record_timestamp(&record);
                        if last_lifecycle.is_none() {
                            last_lifecycle = Some(CodexTaskLifecycle::Running);
                        }
                        if last_lifecycle_at.is_none() {
                            last_lifecycle_at = parse_record_timestamp(&record);
                        }
                        if harness_mode.is_none() {
                            if let Some(mode) = payload
                                .get("collaboration_mode_kind")
                                .and_then(Value::as_str)
                            {
                                let mode = mode.trim();
                                if !mode.is_empty() {
                                    harness_mode = Some(mode.to_string());
                                }
                            }
                        }
                    }
                    Some("agent_message") => {
                        if last_assistant_at.is_none() {
                            last_assistant_at = parse_record_timestamp(&record);
                        }
                        if turn_phase.is_none() {
                            if let Some(phase) = payload.get("phase").and_then(Value::as_str) {
                                let phase = phase.trim();
                                if !phase.is_empty() {
                                    turn_phase = Some(phase.to_string());
                                }
                            }
                        }
                    }
                    Some("task_complete") => {
                        if !belongs_to_current_turn {
                            previous_turn_completed_at = parse_record_timestamp(&record);
                            return Ok(false);
                        }
                        if current_turn_id.is_none()
                            && saw_task_started
                            && matches!(last_lifecycle, Some(CodexTaskLifecycle::Running))
                        {
                            previous_turn_completed_at = parse_record_timestamp(&record);
                            return Ok(false);
                        }
                        saw_task_complete = true;
                        current_turn_completed_at = parse_record_timestamp(&record);
                        if last_lifecycle.is_none() {
                            last_lifecycle = Some(CodexTaskLifecycle::Completed);
                        }
                        if last_lifecycle_at.is_none() {
                            last_lifecycle_at = parse_record_timestamp(&record);
                        }
                        if last_assistant_at.is_none() {
                            last_assistant_at = parse_record_timestamp(&record);
                        }
                        if summary.is_none() && summary_fallback.is_none() {
                            if let Some(last_message) =
                                payload.get("last_agent_message").and_then(Value::as_str)
                            {
                                let last_message = last_message.trim();
                                if !last_message.is_empty() {
                                    summary_fallback = Some(truncate_summary(last_message));
                                }
                            }
                        }
                    }
                    Some("turn_aborted") => {
                        if !belongs_to_current_turn {
                            previous_turn_completed_at = parse_record_timestamp(&record);
                            return Ok(false);
                        }
                        if current_turn_id.is_none()
                            && saw_task_started
                            && matches!(last_lifecycle, Some(CodexTaskLifecycle::Running))
                        {
                            previous_turn_completed_at = parse_record_timestamp(&record);
                            return Ok(false);
                        }
                        current_turn_completed_at = parse_record_timestamp(&record);
                        if last_lifecycle.is_none() {
                            last_lifecycle = Some(CodexTaskLifecycle::Aborted);
                        }
                        if last_lifecycle_at.is_none() {
                            last_lifecycle_at = parse_record_timestamp(&record);
                        }
                        if turn_phase.is_none() {
                            turn_phase = Some("aborted".to_string());
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }

        let phase_settled = turn_phase.is_some() || saw_task_started;
        let summary_settled = summary.is_some();
        let harness_mode_settled = harness_mode.is_some();
        let turn_settled = match last_lifecycle {
            Some(CodexTaskLifecycle::Running) => previous_turn_completed_at.is_some(),
            Some(CodexTaskLifecycle::Completed) | Some(CodexTaskLifecycle::Aborted) => {
                last_lifecycle_at.is_some()
            }
            None => false,
        };
        Ok(if current_turn_id.is_some() {
            saw_current_turn_start && turn_settled
        } else {
            summary_settled && harness_mode_settled && phase_settled && turn_settled
        })
    })?;

    if summary.is_none() {
        summary = summary_fallback;
    }
    if turn_phase.is_none() {
        if saw_task_started {
            turn_phase = Some("started".to_string());
        } else if saw_task_complete {
            turn_phase = Some("complete".to_string());
        }
    }

    let (mut turn_state, mut last_turn_completed_at) =
        derive_turn_state(last_user_at, last_assistant_at);
    match last_lifecycle {
        Some(CodexTaskLifecycle::Running) => {
            turn_state = AgentTurnState::WaitingOnAgent;
            last_turn_completed_at = previous_turn_completed_at;
        }
        Some(CodexTaskLifecycle::Completed) | Some(CodexTaskLifecycle::Aborted) => {
            turn_state = AgentTurnState::WaitingOnUser;
            last_turn_completed_at = last_lifecycle_at.or(last_turn_completed_at);
        }
        None => {}
    }
    let observed_turn = current_turn_id.map(|provider_turn_id| AgentObservedTurn {
        provider_turn_id,
        outcome: match last_lifecycle {
            Some(CodexTaskLifecycle::Completed) => AgentObservedTurnOutcome::Completed,
            Some(CodexTaskLifecycle::Aborted) => AgentObservedTurnOutcome::Aborted,
            Some(CodexTaskLifecycle::Running) | None => AgentObservedTurnOutcome::Running,
        },
        started_at: current_turn_started_at,
        completed_at: current_turn_completed_at,
        started_cursor: current_turn_started_cursor,
        latest_cursor: current_turn_latest_cursor,
        primary_user_message_sha256: current_turn_primary_user_sha256,
        user_message_count: current_turn_user_message_count,
        final_message: matches!(last_lifecycle, Some(CodexTaskLifecycle::Completed))
            .then_some(current_turn_last_assistant_message)
            .flatten(),
    });
    Ok(HarnessObservationDetails {
        progress_summary: summary,
        harness_mode,
        turn_phase,
        updated_at: None,
        turn_state,
        last_turn_completed_at,
        observed_turn,
    })
}

pub(crate) fn truncate_summary(summary: &str) -> String {
    const MAX_CHARS: usize = 240;
    if summary.chars().count() <= MAX_CHARS {
        return summary.to_string();
    }
    let truncated = summary.chars().take(MAX_CHARS).collect::<String>();
    format!("{truncated}...")
}

/// Harnesses record their working directory without a trailing slash, and
/// observers compare it exactly.
fn normalize_declared_cwd(cwd: &str) -> String {
    let mut cwd = cwd.trim().to_string();
    if cwd.starts_with("file://") {
        if let Ok(path) = Url::parse(&cwd).map(|url| url.to_file_path()) {
            if let Ok(path) = path {
                cwd = path.to_string_lossy().to_string();
            }
        }
    }
    while cwd.len() > 1 && cwd.ends_with('/') {
        cwd.pop();
    }
    cwd
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test::env_lock;
    use chrono::{Datelike, TimeZone};
    use rusqlite::{params, Connection};
    use std::collections::HashMap;
    use std::io::Write;
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[test]
    fn messages_claude_queued_and_never_used_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let line = |value: serde_json::Value| format!("{value}\n");
        let queue = |operation: &str, content: Option<&str>| {
            let mut value = serde_json::json!({"type": "queue-operation", "operation": operation,
                "timestamp": "2026-11-27T17:45:00Z"});
            if let Some(content) = content {
                value["content"] = content.into();
            }
            line(value)
        };
        let user = |text: &str, extra: serde_json::Value| {
            let mut value = serde_json::json!({"type": "user", "message": {"content": text}});
            for (key, item) in extra.as_object().unwrap() {
                value[key] = item.clone();
            }
            line(value)
        };
        let before = [
            // A message lost at an earlier restart, before the stopped
            // process started, is not sent again.
            line(
                serde_json::json!({"type": "queue-operation", "operation": "enqueue",
                "content": "lost at an earlier restart", "timestamp": "2026-11-25T10:00:00Z"}),
            ),
            // A message queued before the part read leaves the queue; nothing
            // in the part read is retired by it.
            queue("remove", Some("from long ago")),
            queue("enqueue", Some("absorbed")),
            queue("remove", Some("absorbed")),
            queue("enqueue", Some("steer")),
            line(serde_json::json!({"type": "attachment",
                "attachment": {"type": "queued_command", "prompt": "steer"}})),
            queue("enqueue", Some("next turn")),
            line(serde_json::json!({"type": "system", "subtype": "turn_duration"})),
            queue("dequeue", None),
            user("next turn", serde_json::json!({"promptSource": "typed"})),
            queue("enqueue", Some("merged one")),
            queue("enqueue", Some("merged two")),
            queue("dequeue", None),
            user(
                "merged one\nmerged two",
                serde_json::json!({"mergedSendUuids": ["a"]}),
            ),
            queue("enqueue", Some("pulled back")),
            queue("popOne", None),
            queue("enqueue", Some("<task-notification> done")),
            queue("enqueue", Some("the revng reply")),
        ]
        .concat();
        std::fs::write(&path, &before).unwrap();
        // The resumed process writes after the length noted at restore.
        let end = before.len() as u64;
        let after = queue("enqueue", Some("after the restart"));
        std::fs::write(&path, before + &after).unwrap();
        let started = chrono::DateTime::parse_from_rfc3339("2026-11-27T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            claude_unread_queued_input(&path, end, started).unwrap(),
            ["the revng reply"]
        );
    }

    #[test]
    fn questions_claude_left_unanswered_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let ask = |id: &str, question: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type": "assistant", "message": {"content": [
                    {"type": "tool_use", "name": "AskUserQuestion", "id": id,
                     "input": {"questions": [{"question": question, "options": []}]}}]}})
            )
        };
        let result = |id: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type": "user", "message": {"content": [
                    {"type": "tool_result", "tool_use_id": id, "content": "Apple"}]}})
            )
        };
        let before = [
            ask("a", "Which fruit?"),
            result("a"),
            ask("b", "How should I log in?"),
        ]
        .concat();
        std::fs::write(&path, &before).unwrap();
        // The resumed process records the open call's result after `end`.
        let end = before.len() as u64;
        std::fs::write(&path, before.clone() + &result("b")).unwrap();
        assert_eq!(
            claude_unanswered_questions(&path, end).unwrap(),
            ["How should I log in?"]
        );
        assert!(
            claude_unanswered_questions(&path, end + result("b").len() as u64)
                .unwrap()
                .is_empty()
        );
    }

    // The proxy is a Unix socket; a Windows path would also need quoting in
    // the launch command, which the splitter reads as escapes.
    #[cfg(unix)]
    #[test]
    fn a_codex_restore_drops_the_proxy_socket_of_the_server_that_launched_it() {
        let proxy = config::RUNTIME_DIR.join("codex-tui-2098241-2.sock");
        let launch = format!(
            "codex -a never --remote unix://{} resume 01a265ab-b8cd-7fd0-a757-a9635b29a8b7 --cd /code/switcher",
            proxy.display()
        );
        let command = native_resume_command(
            &AgentHarness::Codex,
            &launch,
            "01a265ab-b8cd-7fd0-a757-a9635b29a8b7",
        )
        .unwrap();
        let argv = command
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(!argv.iter().any(|arg| arg.starts_with("--remote")));
        assert_eq!(
            argv[argv.len() - 2..],
            ["resume", "01a265ab-b8cd-7fd0-a757-a9635b29a8b7"]
        );
        // A remote endpoint of the user's own is kept.
        let mut own = vec![
            "codex".to_string(),
            "--remote".to_string(),
            "unix:///tmp/my.sock".to_string(),
        ];
        drop_wakterm_codex_proxy(&mut own);
        assert_eq!(own.len(), 3);
    }

    #[test]
    fn the_folders_a_claude_launch_adds_are_read_from_its_command() {
        assert_eq!(
            claude_added_dirs(
                "claude --dangerously-skip-permissions --add-dir /home/mihai --add-dir=/code \\
                 --add-dir .git --model opus",
                "/code/wakterm"
            ),
            [
                "/home/mihai".to_string(),
                "/code".to_string(),
                Path::new("/code/wakterm")
                    .join(".git")
                    .to_string_lossy()
                    .into_owned()
            ]
        );
        assert!(claude_added_dirs("claude --resume abc", "/code").is_empty());
    }

    #[test]
    fn the_harness_table_lists_each_harness_once_with_its_own_programs() {
        // A new harness fails to compile here until it has a place in KNOWN.
        let position = |harness: &AgentHarness| match harness {
            AgentHarness::Agy => 0,
            AgentHarness::Claude => 1,
            AgentHarness::Codex => 2,
            AgentHarness::Gemini => 3,
            AgentHarness::Opencode => 4,
            AgentHarness::Zcode => 5,
            AgentHarness::Devin => 6,
            AgentHarness::Muse => 7,
            AgentHarness::Endchat => 8,
            AgentHarness::Grok => 9,
            AgentHarness::Qwen => 10,
            AgentHarness::Pi => 11,
            AgentHarness::Unknown => unreachable!(),
        };
        let mut names = std::collections::HashSet::new();
        let mut programs = std::collections::HashMap::new();
        for (index, harness) in AgentHarness::KNOWN.iter().enumerate() {
            assert_eq!(position(harness), index);
            let spec = harness.spec().unwrap();
            assert!(names.insert(spec.name), "{} is listed twice", spec.name);
            assert_eq!(harness.name(), spec.name);
            // No two harnesses share a program, so detection does not
            // depend on the order harnesses are tried in.
            for program in spec.programs {
                assert_eq!(*program, program.to_ascii_lowercase());
                if let Some(other) = programs.insert(*program, spec.name) {
                    panic!("{} and {} both run as {}", other, spec.name, program);
                }
            }
            assert_eq!(infer_harness(spec.launch_cmd, None), *harness);
        }
        assert_eq!(AgentHarness::Unknown.spec().map(|spec| spec.name), None);
        assert_eq!(AgentHarness::Unknown.name(), "unknown");
        assert!(AgentHarness::Gemini.restorable());
        assert!(AgentHarness::Endchat.turns_survive_mux_restart());
    }

    /// The view of a whole Claude transcript, checked to match the view
    /// built by applying every record from the start of the file.
    fn claude_view(session: &Path) -> TranscriptView {
        let tail = read_transcript_view(session, apply_claude_record).unwrap();
        let mut forward = TranscriptView::default();
        for line in fs::read_to_string(session).unwrap().lines() {
            apply_claude_record(&mut forward, &serde_json::from_str(line).unwrap());
        }
        assert_eq!(tail, forward);
        tail
    }

    #[test]
    fn claude_input_queued_into_a_running_turn_leaves_it_running() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("session.jsonl");
        let lines = [
            serde_json::json!({"type":"user","timestamp":"2026-10-04T18:07:00.000Z",
                "message":{"role":"user","content":"work"}}),
            serde_json::json!({"type":"assistant","timestamp":"2026-10-04T18:07:01.000Z",
                "message":{"role":"assistant","stop_reason":"tool_use",
                "content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}]}}),
            serde_json::json!({"type":"queue-operation","operation":"enqueue",
                "timestamp":"2026-10-04T18:07:05.000Z","sessionId":"s",
                "content":"concord agent tried to send a message"}),
        ]
        .map(|line| line.to_string());
        fs::write(&session, lines.join("\n") + "\n").unwrap();
        let observed = read_last_claude_observation(&session).unwrap();
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnAgent);
        assert_eq!(observed.last_turn_completed_at, None);
    }

    #[test]
    fn claude_view_describes_only_the_latest_turn() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("session.jsonl");
        let at = |second: u32| format!("2026-10-04T19:00:{second:02}.000Z");
        let user = |second: u32| {
            serde_json::json!({"type":"user","timestamp": at(second),
                "message":{"role":"user","content":"go"}})
            .to_string()
        };
        let assistant = |second: u32, content: serde_json::Value| {
            serde_json::json!({"type":"assistant","timestamp": at(second),
                "message":{"role":"assistant","content": content}})
            .to_string()
        };
        let lines = [
            user(0),
            assistant(
                1,
                serde_json::json!([{"type":"tool_use","name":"ExitPlanMode",
                    "input":{"plan":"old plan"}}]),
            ),
            user(3),
            assistant(4, serde_json::json!([{"type":"text","text":"done"}])),
        ];
        fs::write(&session, lines.join("\n") + "\n").unwrap();

        let view = claude_view(&session);
        assert_eq!(view.progress_summary.as_deref(), Some("done"));
        // A plan proposed and answered earlier no longer describes the session.
        assert!(!view.plan_proposed);
        let observed = view.into_details();
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            observed.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 10, 4, 19, 0, 4).unwrap())
        );

        fs::write(&session, lines[..2].join("\n") + "\n").unwrap();
        let observed = claude_view(&session).into_details();
        assert_eq!(observed.progress_summary.as_deref(), Some("PLAN: old plan"));
        assert_eq!(observed.harness_mode.as_deref(), Some("plan"));
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
    }

    #[test]
    fn claude_idle_settles_after_both_the_transcript_and_the_report() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("session.jsonl");
        fs::write(&session, "{}\n").unwrap();
        let age = |seconds: u64| {
            fs::File::options()
                .write(true)
                .open(&session)
                .unwrap()
                .set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(seconds),
                )
                .unwrap();
        };
        let ago = |seconds: i64| Some(Utc::now() - Duration::seconds(seconds));

        age(60);
        assert!(claude_idle_settled(&session, ago(10)));
        assert!(claude_idle_settled(&session, None));
        // Claude reports idle before it writes the turn's final records, so
        // a quiet transcript alone does not settle a fresh idle report.
        assert!(!claude_idle_settled(&session, ago(1)));
        age(1);
        assert!(!claude_idle_settled(&session, ago(10)));
    }

    #[test]
    fn claude_project_dir_name_matches_claude_code() {
        assert_eq!(
            claude_project_dir_name("/code/llama.cpp"),
            "-code-llama-cpp"
        );
        assert_eq!(
            claude_project_dir_name("/code/agentic_ethereum_2025"),
            "-code-agentic-ethereum-2025"
        );
        assert_eq!(
            claude_project_dir_name("/code/hyperliquid-participant-feed-re"),
            "-code-hyperliquid-participant-feed-re"
        );
        assert_eq!(
            claude_project_dir_name("/home/mihai/my notes"),
            "-home-mihai-my-notes"
        );
    }

    #[test]
    fn claude_turn_stays_open_while_a_tool_runs() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("session.jsonl");
        let record = |kind: &str, second: u32, content: serde_json::Value, stop: Option<&str>| {
            serde_json::json!({"type": kind, "timestamp": format!("2026-10-04T16:17:{second:02}.000Z"),
                "message": {"role": kind, "content": content, "stop_reason": stop}})
            .to_string()
        };
        let tool = |name: &str| {
            serde_json::json!([{"type":"text","text":"checking"},
                {"type":"tool_use","id":"toolu_1","name":name,"input":{}}])
        };
        let write = |lines: &[String]| fs::write(&session, lines.join("\n") + "\n").unwrap();
        let mut lines = vec![
            record("user", 0, serde_json::json!("run the tests"), None),
            record("assistant", 5, tool("Bash"), Some("tool_use")),
        ];

        // Claude is running the tool, so the turn is still open.
        write(&lines);
        let running = read_last_claude_observation(&session).unwrap();
        assert_eq!(running.turn_state, AgentTurnState::WaitingOnAgent);
        assert_eq!(running.last_turn_completed_at, None);

        lines.push(record(
            "user",
            9,
            serde_json::json!([{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]),
            None,
        ));
        lines.push(record(
            "assistant",
            12,
            serde_json::json!([{"type":"text","text":"tests pass"}]),
            Some("end_turn"),
        ));
        write(&lines);
        let finished = read_last_claude_observation(&session).unwrap();
        assert_eq!(finished.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            finished.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 10, 4, 16, 17, 12).unwrap())
        );

        // Tools that ask the user something leave the turn waiting on them.
        for name in ["ExitPlanMode", "AskUserQuestion"] {
            write(&[
                record("user", 0, serde_json::json!("plan it"), None),
                record("assistant", 5, tool(name), Some("tool_use")),
            ]);
            assert_eq!(
                read_last_claude_observation(&session).unwrap().turn_state,
                AgentTurnState::WaitingOnUser,
                "{name}"
            );
        }
    }

    #[test]
    fn a_claude_past_its_startup_prompts_without_a_record_is_shown_degraded() {
        let metadata = AgentMetadata {
            agent_id: "claude-degraded".to_string(),
            name: "claude".to_string(),
            launch_cmd: "claude".to_string(),
            declared_cwd: "/tmp".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let starting = || {
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.turn_state = AgentTurnState::WaitingOnUser;
            runtime.turn_phase = Some(CLAUDE_STARTING_PHASE.to_string());
            runtime
        };
        let screen = |claude_input_box| AgentScreen {
            turn_stopped: false,
            waiting_for_first_input: false,
            claude_input_box,
            waiting_for: None,
        };

        // A startup prompt on screen: still starting, input held.
        let mut runtime = starting();
        screen(false).apply(&mut runtime, None);
        assert!(input_blocked_reason(&runtime).is_some());
        assert_eq!(runtime.observer_error, None);

        // Its input box on screen: it will never write a record.
        let mut runtime = starting();
        screen(true).apply(&mut runtime, None);
        assert_eq!(runtime.turn_phase, None);
        assert!(runtime
            .observer_error
            .as_deref()
            .is_some_and(|error| error.contains("no record")));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_claude_with_no_session_record_is_not_given_another_claudes_session() {
        use std::os::unix::process::CommandExt;
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let cwd = "/tmp/claude-unrecorded";
        let projects = temp.path().join("projects");
        let project = projects.join("-tmp-claude-unrecorded");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(temp.path().join("sessions")).unwrap();
        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", &projects);
        let mut child = std::process::Command::new("sleep")
            .arg0("claude")
            .arg("60")
            .spawn()
            .unwrap();
        let process = LocalProcessInfo::with_root_pid(child.id()).unwrap();
        let metadata = AgentMetadata {
            agent_id: "claude-unrecorded".to_string(),
            name: "claude".to_string(),
            launch_cmd: "claude".to_string(),
            declared_cwd: cwd.to_string(),
            adopted_pid: Some(process.pid),
            adopted_start_time: Some(process.start_time),
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.alive = true;
        runtime.foreground_process_name = Some("claude".to_string());
        runtime.observer_started_at = Some(Utc::now() - chrono::Duration::seconds(60));
        // Another Claude in the same project writes its transcript while
        // this one, which has no record of its session, is followed.
        let other = "e93ed7a7-25e2-4013-9c1e-9b4151aa5ed4";
        fs::write(
            project.join(format!("{other}.jsonl")),
            serde_json::json!({"type":"user","uuid":"u","sessionId":other,"cwd":cwd,
                "timestamp": Utc::now(),"message":{"role":"user","content":"hi"}})
            .to_string()
                + "\n",
        )
        .unwrap();
        refresh_runtime_from_harness(&mut runtime, &metadata);
        let _ = child.kill();
        let _ = child.wait();
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");

        assert_eq!(runtime.session_path, None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn starting_claude_blocks_input_until_its_session_record_exists() {
        use std::os::unix::process::CommandExt;
        let _env_lock = env_lock();
        let Ok(machine_id) = std::fs::read_to_string("/etc/machine-id") else {
            return;
        };
        let temp = TempDir::new().unwrap();
        let cwd = "/tmp/claude-starting";
        let projects = temp.path().join("projects");
        let project = projects.join("-tmp-claude-starting");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(temp.path().join("sessions")).unwrap();
        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", &projects);
        let mut child = std::process::Command::new("sleep")
            .arg0("claude")
            .arg("60")
            .spawn()
            .unwrap();
        let process = LocalProcessInfo::with_root_pid(child.id()).unwrap();
        let metadata = AgentMetadata {
            agent_id: "claude-starting".to_string(),
            name: "claude".to_string(),
            launch_cmd: "claude".to_string(),
            declared_cwd: cwd.to_string(),
            adopted_pid: Some(process.pid),
            adopted_start_time: Some(process.start_time),
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let observe = || {
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.alive = true;
            runtime.foreground_process_name = Some("claude".to_string());
            refresh_runtime_from_harness(&mut runtime, &metadata);
            runtime
        };

        // A trust prompt is up: no session record yet.
        let starting = observe();
        assert!(
            input_blocked_reason(&starting)
                .is_some_and(|reason| reason.contains("finish starting")),
            "{:?}",
            starting.turn_phase
        );

        // The prompt was answered and Claude recorded its session.
        let sid = "4c0a7e4e-8a6b-4a39-9d55-0f7c2f7ad0aa";
        fs::write(
            project.join(format!("{sid}.jsonl")),
            serde_json::json!({"type":"user","uuid":"u","sessionId":sid,"cwd":cwd,
                "timestamp": Utc::now(),"message":{"role":"user","content":"hi"}})
            .to_string()
                + "\n",
        )
        .unwrap();
        let namespace = fs::read_link(format!("/proc/{}/ns/pid", process.pid)).unwrap();
        fs::write(
            temp.path()
                .join("sessions")
                .join(format!("{}.json", process.pid)),
            serde_json::json!({"pid": process.pid, "procStart": process.start_time.to_string(),
                "pidDomain": format!("linux:{}:{}", machine_id.trim(), namespace.to_string_lossy()),
                "sessionId": sid, "cwd": cwd, "kind": "interactive", "status": "idle",
                "statusUpdatedAt": Utc::now().timestamp_millis()})
            .to_string(),
        )
        .unwrap();
        let ready = observe();
        assert_eq!(input_blocked_reason(&ready), None, "{:?}", ready.turn_phase);

        child.kill().unwrap();
        child.wait().unwrap();
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn claude_return_request_follows_the_turn_its_prompt_started() {
        use crate::agent_request::{AgentRequest, AgentRequestState};
        use std::os::unix::process::CommandExt;

        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let cwd = "/tmp/claude-return";
        let projects = temp.path().join("projects");
        let project = projects.join("-tmp-claude-return");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(temp.path().join("sessions")).unwrap();
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = Child(
            std::process::Command::new("sleep")
                .arg0("claude")
                .arg("60")
                .spawn()
                .unwrap(),
        );
        let process = LocalProcessInfo::with_root_pid(child.0.id()).unwrap();
        let sid = "4c0a7e4e-8a6b-4a39-9d55-0f7c2f7ad001";
        let session = project.join(format!("{sid}.jsonl"));
        let registry = temp
            .path()
            .join("sessions")
            .join(format!("{}.json", process.pid));
        let namespace = fs::read_link(format!("/proc/{}/ns/pid", process.pid)).unwrap();
        // Claude identifies a process by its machine; a build sandbox has none.
        let Ok(machine_id) = std::fs::read_to_string("/etc/machine-id") else {
            return;
        };
        let set_status = |status: &str, changed: DateTime<Utc>| {
            fs::write(
                &registry,
                serde_json::json!({"pid": process.pid, "procStart": process.start_time.to_string(),
                    "pidDomain": format!("linux:{}:{}", machine_id.trim(), namespace.to_string_lossy()),
                    "sessionId": sid, "cwd": cwd, "kind": "interactive",
                    "status": status, "statusUpdatedAt": changed.timestamp_millis()})
                .to_string(),
            )
            .unwrap();
        };
        let at = |second: i64| {
            Utc::now() - chrono::Duration::minutes(10) + chrono::Duration::seconds(second)
        };
        let user = |uuid: &str, second: i64, content: &str| {
            serde_json::json!({"type":"user","uuid":uuid,"sessionId":sid,"cwd":cwd,
                "timestamp": at(second),"message":{"role":"user","content":content}})
            .to_string()
        };
        let reply = |uuid: &str, second: i64, text: &str| {
            serde_json::json!({"type":"assistant","uuid":uuid,"sessionId":sid,"cwd":cwd,
                "timestamp": at(second),"message":{"role":"assistant","stop_reason":"end_turn",
                "content":[{"type":"text","text":text}]}})
            .to_string()
        };
        let append = |lines: &[String]| {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&session)
                .unwrap();
            for line in lines {
                writeln!(file, "{line}").unwrap();
            }
        };
        let age_transcript = || {
            fs::File::options()
                .write(true)
                .open(&session)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
                .unwrap();
        };
        append(&[user("turn-0", 0, "hello"), reply("reply-0", 1, "hi")]);
        set_status("idle", at(1));
        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", &projects);
        let metadata = AgentMetadata {
            agent_id: "claude-return".to_string(),
            name: "claude".to_string(),
            launch_cmd: "claude".to_string(),
            declared_cwd: cwd.to_string(),
            adopted_pid: Some(process.pid),
            adopted_start_time: Some(process.start_time),
            created_at: at(0),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        // Another Enter is pressed for a written prompt only while Claude
        // reports the process idle with no status change since the write.
        let written = std::time::SystemTime::from(at(2));
        assert!(claude_idle_since(&metadata, written));
        for (status, second) in [("idle", 3), ("busy", 1), ("waiting", 1)] {
            set_status(status, at(second));
            assert!(
                !claude_idle_since(&metadata, written),
                "{status} at {second}"
            );
        }
        set_status("idle", at(1));
        let refreshed = |runtime: &mut AgentRuntimeSnapshot| {
            runtime.foreground_process_name = Some("claude".to_string());
            refresh_runtime_from_harness(runtime, &metadata);
        };
        let store = crate::agent_event::AgentEventStore::new(temp.path().join("events.sqlite3"));
        store.start_runtime_epoch().unwrap();
        let mut writer = store.writer().unwrap();
        let incarnation = crate::agent_admission::incarnation_id(&metadata).unwrap();
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        refreshed(&mut runtime);
        writer.observe_agent(&metadata, &runtime, None).unwrap();
        let prompt = "[Panetone cross-agent message]\nsummarize the logs";
        let request = |runtime: &AgentRuntimeSnapshot| {
            let mut request = AgentRequest::new(
                "request".to_string(),
                &metadata,
                1,
                runtime,
                incarnation.clone(),
                store.latest_sequence(),
                true,
                prompt,
                true,
                0,
                None,
            )
            .unwrap();
            request.mark_submitted();
            request
        };
        // One mux observation pass, then one request reconcile pass.
        let mut observe = |runtime: &mut AgentRuntimeSnapshot, request: &mut AgentRequest| {
            refreshed(runtime);
            writer.observe_agent(&metadata, runtime, None).unwrap();
            request.reconcile(Some(&metadata), Some(runtime), Utc::now());
            let page = store
                .read_page(request.reconciled_event_sequence, 256)
                .unwrap();
            request.reconcile_event_page(&page, Utc::now());
        };
        let queued = |second: i64, content: &str| {
            [
                serde_json::json!({"type":"queue-operation","operation":"enqueue",
                    "timestamp": at(second),"sessionId":sid,"content":content})
                .to_string(),
                serde_json::json!({"type":"attachment","uuid":format!("queued-{second}"),
                    "timestamp": at(second),"sessionId":sid,
                    "attachment":{"type":"queued_command","prompt":content}})
                .to_string(),
            ]
        };

        // The prompt, stored as a paste, starts a turn; a queued steer joins
        // it; the turn's reply completes the request.
        let mut completed = request(&runtime);
        append(&[user(
            "turn-1",
            10,
            &format!("\n\n<pasted_content id=\"0551\">\n{prompt}\n</pasted_content id=\"0551\">\n"),
        )]);
        append(&queued(12, "also check stderr"));
        set_status("busy", at(10));
        observe(&mut runtime, &mut completed);
        assert_eq!(completed.state, AgentRequestState::Bound);
        append(&[reply("reply-1", 20, "the logs show two timeouts")]);
        set_status("idle", at(20));
        observe(&mut runtime, &mut completed);
        assert_eq!(completed.state, AgentRequestState::Completed);
        assert_eq!(
            completed.final_message.as_deref(),
            Some("the logs show two timeouts")
        );

        // A different input that starts the next turn first cannot be bound.
        let mut raced = request(&runtime);
        append(&[user(
            "turn-2",
            30,
            "<task-notification>done</task-notification>",
        )]);
        observe(&mut runtime, &mut raced);
        assert_eq!(raced.state, AgentRequestState::Indeterminate);
        append(&[reply("reply-2", 31, "noted")]);
        observe(&mut runtime, &mut raced);

        // A prompt Claude records but never answers ends once Claude is idle
        // and the transcript is quiet.
        let mut unanswered = request(&runtime);
        append(&[user("turn-3", 40, prompt)]);
        set_status("idle", at(41));
        observe(&mut runtime, &mut unanswered);
        assert_eq!(unanswered.state, AgentRequestState::Bound);
        age_transcript();
        observe(&mut runtime, &mut unanswered);
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");
        assert_eq!(unanswered.state, AgentRequestState::Aborted);
    }

    #[test]
    fn declared_cwd_normalization_drops_trailing_slashes() {
        assert_eq!(
            normalize_declared_cwd("/code/inquisition/"),
            "/code/inquisition"
        );
        assert_eq!(
            normalize_declared_cwd("/code/inquisition//"),
            "/code/inquisition"
        );
        assert_eq!(
            normalize_declared_cwd("/code/inquisition"),
            "/code/inquisition"
        );
        assert_eq!(normalize_declared_cwd("/"), "/");
        // A file URL without a drive letter names a path only on Unix.
        #[cfg(unix)]
        assert_eq!(
            normalize_declared_cwd("file:///code/inquisition/"),
            "/code/inquisition"
        );
        assert_eq!(normalize_declared_cwd(""), "");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn claude_registry_binds_a_session_declared_with_a_trailing_slash() {
        use std::os::unix::process::CommandExt;

        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let cwd = "/tmp/claude.slash";
        let projects = temp.path().join("projects");
        // Claude Code's own directory name for this working directory.
        let project = projects.join("-tmp-claude-slash");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(temp.path().join("sessions")).unwrap();
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = Child(
            std::process::Command::new("sleep")
                .arg0("claude")
                .arg("60")
                .spawn()
                .unwrap(),
        );
        let process = LocalProcessInfo::with_root_pid(child.0.id()).unwrap();
        let sid = "30e773ff-f0a3-4ae7-9502-594f32d21c0b";
        let session = project.join(format!("{sid}.jsonl"));
        let now = Utc::now();
        fs::write(
            &session,
            format!(
                "{}\n{}\n",
                serde_json::json!({"type":"user","uuid":"turn","sessionId":sid,"cwd":cwd,
                    "timestamp":now - chrono::Duration::seconds(2),
                    "message":{"role":"user","content":"work"}}),
                serde_json::json!({"type":"assistant","uuid":"turn-assistant","sessionId":sid,"cwd":cwd,
                    "timestamp":now - chrono::Duration::seconds(1),"parentUuid":"turn",
                    "message":{"id":"msg-turn","role":"assistant","model":"claude","stop_reason":"end_turn",
                    "content":[{"type":"text","text":"done"}]}}),
            ),
        )
        .unwrap();
        let namespace = fs::read_link(format!("/proc/{}/ns/pid", process.pid)).unwrap();
        // Claude identifies a process by its machine; a build sandbox has none.
        let Ok(machine_id) = std::fs::read_to_string("/etc/machine-id") else {
            return;
        };
        // Claude records its working directory without a trailing slash.
        fs::write(
            temp.path()
                .join("sessions")
                .join(format!("{}.json", process.pid)),
            serde_json::json!({"pid": process.pid, "procStart": process.start_time.to_string(),
                "pidDomain": format!("linux:{}:{}", machine_id.trim(), namespace.to_string_lossy()),
                "sessionId": sid, "cwd": cwd, "kind": "interactive"})
            .to_string(),
        )
        .unwrap();
        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", &projects);

        let metadata = AgentMetadata {
            agent_id: "inquisition-claude3".to_string(),
            name: "inquisition_claude3".to_string(),
            launch_cmd: format!("claude --dangerously-skip-permissions --resume {sid}"),
            declared_cwd: format!("{cwd}/"),
            adopted_pid: Some(process.pid),
            adopted_start_time: Some(process.start_time),
            created_at: now - chrono::Duration::minutes(1),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        // Claude writes its session record only after startup prompts such
        // as folder trust are answered.
        let registry = temp
            .path()
            .join("sessions")
            .join(format!("{}.json", process.pid));
        let parked = temp.path().join("registry-before-startup.json");
        fs::rename(&registry, &parked).unwrap();
        assert!(claude_session_record_missing(&metadata));
        fs::rename(&parked, &registry).unwrap();
        assert!(!claude_session_record_missing(&metadata));
        let mut codex = metadata.clone();
        codex.launch_cmd = "codex".to_string();
        assert!(!claude_session_record_missing(&codex));

        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        prime_runtime_for_new_agent(&mut runtime, &metadata, Some("claude"));
        runtime.foreground_process_name = Some("claude".to_string());
        refresh_runtime_from_harness(&mut runtime, &metadata);
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");

        assert_eq!(runtime.session_path.as_deref(), session.to_str());
        assert_eq!(runtime.transport, AgentTransport::ObservedPty);
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnUser);

        // Input Claude showed without starting a turn leaves the transcript
        // ending in a user record. Claude's own status decides the state.
        let mut file = fs::OpenOptions::new().append(true).open(&session).unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({"type":"user","sessionId":sid,"cwd":cwd,"timestamp":now,
                "message":{"role":"user","content":"<task-notification>done</task-notification>"}})
        )
        .unwrap();
        drop(file);
        let registry_path = temp
            .path()
            .join("sessions")
            .join(format!("{}.json", process.pid));
        let set_status = |status: &str| {
            let mut record: serde_json::Value =
                serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
            record["status"] = serde_json::json!(status);
            fs::write(&registry_path, record.to_string()).unwrap();
        };
        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", &projects);
        set_status("idle");
        // Typing a draft after the last turn does not make an idle Claude busy.
        runtime.last_input_at = Some(Utc::now());
        refresh_runtime_from_harness(&mut runtime, &metadata);
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(runtime.status, AgentStatus::Idle);
        // Starting work counts as progress, which acknowledges a send.
        let started_at = Utc
            .timestamp_millis_opt(Utc::now().timestamp_millis() + 1000)
            .unwrap();
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
        record["status"] = serde_json::json!("busy");
        record["statusUpdatedAt"] = serde_json::json!(started_at.timestamp_millis());
        fs::write(&registry_path, record.to_string()).unwrap();
        refresh_runtime_from_harness(&mut runtime, &metadata);
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnAgent);
        assert_eq!(runtime.status, AgentStatus::Busy);
        assert_eq!(runtime.last_progress_at, Some(started_at));
        assert_eq!(input_blocked_reason(&runtime), None);

        // Going idle after Wakterm saw the turn running ends that turn, even
        // though the transcript has no reply for it.
        let transcript_end = runtime.last_turn_completed_at;
        let idle_at = started_at + chrono::Duration::seconds(3);
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
        record["status"] = serde_json::json!("idle");
        record["statusUpdatedAt"] = serde_json::json!(idle_at.timestamp_millis());
        fs::write(&registry_path, record.to_string()).unwrap();
        refresh_runtime_from_harness(&mut runtime, &metadata);
        assert!(transcript_end < Some(idle_at));
        assert_eq!(runtime.last_turn_completed_at, Some(idle_at));
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnUser);

        // Admission confirms a Claude prompt only by a status change after
        // the write.
        let before = std::time::SystemTime::from(idle_at - chrono::Duration::seconds(1));
        let after = std::time::SystemTime::from(idle_at + chrono::Duration::seconds(1));
        assert_eq!(claude_status_changed_since(&metadata, before), Some(true));
        assert_eq!(claude_status_changed_since(&metadata, after), Some(false));
        let mut codex = metadata.clone();
        codex.launch_cmd = "codex".to_string();
        assert_eq!(claude_status_changed_since(&codex, before), None);

        // A dialog with the keyboard needs the user, and typed input would
        // go to the dialog.
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
        record["status"] = serde_json::json!("waiting");
        record["waitingFor"] = serde_json::json!("dialog open");
        fs::write(&registry_path, record.to_string()).unwrap();
        refresh_runtime_from_harness(&mut runtime, &metadata);
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            runtime.attention_reason.as_deref(),
            Some("approval-requested")
        );
        assert_eq!(
            input_blocked_reason(&runtime).as_deref(),
            Some("the target is waiting for dialog open")
        );

        // Claude reports `shell` when idle with a background shell task
        // running; its prompt still takes input.
        set_status("shell");
        refresh_runtime_from_harness(&mut runtime, &metadata);
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(runtime.status, AgentStatus::Idle);
        assert_eq!(input_blocked_reason(&runtime), None);
    }

    #[test]
    fn registered_origin_tracks_transport_ownership() {
        assert_eq!(
            AgentOrigin::for_registered_transport(&AgentTransport::PlainPty),
            AgentOrigin::Adopted
        );
        assert_eq!(
            AgentOrigin::for_registered_transport(&AgentTransport::ObservedPty),
            AgentOrigin::Adopted
        );
        assert_eq!(
            AgentOrigin::for_registered_transport(&AgentTransport::CodexAppServerTui),
            AgentOrigin::Managed
        );
        assert!(AgentOrigin::Adopted.is_registered());
        assert!(AgentOrigin::Managed.is_registered());
        assert!(!AgentOrigin::Detected.is_registered());
        assert_eq!(
            serde_json::to_string(&AgentOrigin::Managed).unwrap(),
            r#""managed""#
        );
    }

    #[test]
    fn a_caret_at_the_box_start_is_found_before_the_text() {
        use wakterm_term::{CellAttributes, Line};
        let line = |text: &str| Line::from_text(text, &CellAttributes::default(), 0, None);
        let lines = vec![
            line("● done"),
            line("────────────────────"),
            line("❯ abc"),
            line("────────────────────"),
        ];
        // The box shows text with Claude's caret before it.
        assert_eq!(claude_draft_on_prompt_row(&lines).as_deref(), Some("abc"));
        // Text continuing on the next row is typed: nothing else draws there.
        let wrapped = vec![
            line("────────────────────"),
            line("❯ abc"),
            line("  def"),
            line("────────────────────"),
        ];
        assert_eq!(claude_draft(&wrapped).as_deref(), Some("abc\ndef"));
        assert_eq!(claude_draft_on_prompt_row(&wrapped), None);
        assert!(claude_caret_at_box_start(&lines, 2, 2));
        // A caret after the text, or on another line, is where typed text
        // ends.
        assert!(!claude_caret_at_box_start(&lines, 2, 5));
        assert!(!claude_caret_at_box_start(&lines, 3, 2));
        // An indented box starts after its own marker.
        let indented = vec![line("────"), line("  ❯ abc")];
        assert!(claude_caret_at_box_start(&indented, 1, 4));
        assert!(!claude_caret_at_box_start(&indented, 1, 2));
    }

    #[test]
    fn claude_draft_is_typed_text_in_the_input_box_not_a_suggestion() {
        use wakterm_term::{CellAttributes, Intensity, Line};
        let normal = CellAttributes::default();
        let mut dim = CellAttributes::default();
        dim.set_intensity(Intensity::Half);
        // A line of text segments, each normal or dimmed.
        let line = |parts: &[(&str, bool)]| {
            let mut cells = Vec::new();
            for (text, dimmed) in parts {
                let attrs = if *dimmed { &dim } else { &normal };
                cells.extend(
                    Line::from_text(text, attrs, 0, None)
                        .visible_cells()
                        .map(|cell| cell.as_cell()),
                );
            }
            Line::from_cells(cells, 0)
        };
        let rule = || line(&[("────────────────────", false)]);
        let screen = |prompt: Line, below: Vec<Line>| {
            let mut lines = vec![
                line(&[("✻ Crunched for 14s · done 3:46 p.m.", true)]),
                line(&[("", false)]),
                rule(),
                prompt,
            ];
            lines.extend(below);
            lines.push(rule());
            lines.push(line(&[("  /code/bsky [Sonnet 5.5]", true)]));
            lines
        };

        // Empty box, and a dimmed prompt suggestion.
        assert_eq!(
            claude_draft(&screen(line(&[("❯\u{a0}", false)]), vec![])),
            None
        );
        assert_eq!(
            claude_draft(&screen(
                line(&[("❯\u{a0}", false), ("run one search now to confirm", true)]),
                vec![]
            )),
            None
        );
        // Typed text, including a draft that continues on another line.
        assert_eq!(
            claude_draft(&screen(
                line(&[("❯\u{a0}", false), ("lol earheart agent just r", false)]),
                vec![]
            )),
            Some("lol earheart agent just r".to_string())
        );
        assert_eq!(
            claude_draft(&screen(
                line(&[("❯\u{a0}", false), ("first line", false)]),
                vec![line(&[("  second line", false)])]
            )),
            Some("first line\nsecond line".to_string())
        );
        // A dialog's cursor row is not the input box.
        assert_eq!(
            claude_draft(&[
                line(&[("Session paused", false)]),
                line(&[("❯ 1. Switch to Opus 4.8", false)])
            ]),
            None
        );
    }

    #[test]
    fn codex_input_box_is_empty_only_with_its_placeholder_or_nothing_typed() {
        use wakterm_term::{CellAttributes, Intensity, Line};
        let normal = CellAttributes::default();
        let mut dim = CellAttributes::default();
        dim.set_intensity(Intensity::Half);
        let line = |parts: &[(&str, bool)]| {
            let mut cells = Vec::new();
            for (text, dimmed) in parts {
                let attrs = if *dimmed { &dim } else { &normal };
                cells.extend(
                    Line::from_text(text, attrs, 0, None)
                        .visible_cells()
                        .map(|cell| cell.as_cell()),
                );
            }
            Line::from_cells(cells, 0)
        };
        let footer = || line(&[("  GPT-6-Astra medium \u{b7} /code/codex", false)]);
        let history = || line(&[("\u{203a} an earlier message", false)]);
        let screen = |bottom: Vec<Line>| {
            let mut lines = vec![history(), line(&[("  Worked for 2m 4s", true)])];
            lines.extend(bottom);
            lines
        };

        // The placeholder, or nothing at all, while idle or mid-turn.
        let placeholder = line(&[("\u{203a} ", false), ("Ask Codex to do anything", true)]);
        assert!(codex_input_box_empty(&screen(vec![placeholder, footer()])));
        assert!(codex_input_box_empty(&screen(vec![
            line(&[("\u{203a} ", false)]),
            footer()
        ])));
        // A draft.
        assert!(!codex_input_box_empty(&screen(vec![
            line(&[("\u{203a} ", false), ("half a thou", false)]),
            footer()
        ])));
        // The prompt of the highest effort level, and a box that takes no
        // input, whose prompt is dimmed.
        assert!(codex_input_box_empty(&screen(vec![
            line(&[("\u{bb} ", false), ("Ask Codex to do anything", true)]),
            footer()
        ])));
        assert!(!codex_input_box_empty(&screen(vec![
            line(&[("\u{203a} ", true), ("Ask Codex to do anything", true)]),
            footer()
        ])));
        // An approval overlay in place of the box: the lowest prompt line is
        // its cursor row, or with another cursor glyph, the earlier message.
        assert!(!codex_input_box_empty(&screen(vec![
            line(&[("  Would you like to run the following command?", false)]),
            line(&[("\u{203a} 1. Yes, proceed (y)", false)]),
            line(&[(
                "  2. No, and tell Codex what to do differently (esc)",
                false
            )]),
        ])));
        assert!(!codex_input_box_empty(&screen(vec![
            line(&[("  Would you like to run the following command?", false)]),
            line(&[("  > 1. Yes, proceed (y)", false)]),
        ])));
        // No input box on screen at all.
        assert!(!codex_input_box_empty(&[line(&[(
            "/ T R A N S C R I P T",
            false
        )])]));
        assert!(!codex_input_box_empty(&[]));

        assert_eq!(
            input_box_blocked(&AgentHarness::Codex, &screen(vec![footer()])),
            Some("Codex's input box is not empty or not on screen")
        );
        assert_eq!(input_box_blocked(&AgentHarness::Gemini, &[]), None);
    }

    #[test]
    fn input_hash_is_the_same_for_tabs_and_the_spaces_claude_records() {
        let sent = "webpage capture\n\tSaved from\t\nno other snapshots\n";
        let recorded = "webpage capture\n    Saved from    \nno other snapshots";
        assert_eq!(message_sha256(sent), message_sha256(recorded));
        assert_ne!(message_sha256(sent), message_sha256("webpage capture"));
        // Text without tabs keeps the plain SHA-256 of its trimmed form.
        assert_eq!(
            message_sha256(" hi \n"),
            format!("{:x}", Sha256::digest(b"hi"))
        );
    }

    #[test]
    fn the_stop_key_is_the_one_the_harness_names_while_it_works() {
        let key = |harness: AgentHarness, rows: &[&str]| {
            let lines = rows
                .iter()
                .map(|row| wakterm_term::Line::from_text(row, &Default::default(), 0, None))
                .collect::<Vec<_>>();
            stop_key(&harness, &lines)
        };
        let once = |bytes: &[u8]| {
            Some(StopKey {
                bytes: bytes.to_vec(),
                twice: false,
                again: false,
            })
        };
        // Rows as claude 2.1.355, codex 0.178, agy 1.6.2, devin 3000.17,
        // opencode 1.19.3 and gemini 0.71 drew them.
        assert_eq!(
            key(
                AgentHarness::Claude,
                &["  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle) \u{b7} esc to interrupt", ""]
            ),
            once(b"\x1b")
        );
        assert_eq!(
            key(
                AgentHarness::Codex,
                &[
                    "\u{2022} Working (29s \u{2022} esc to interrupt) \u{b7} 1 background terminal running \u{b7} /stop to close",
                    "\u{203a} Ask Codex to do anything",
                ]
            ),
            once(b"\x1b")
        );
        assert_eq!(
            key(
                AgentHarness::Agy,
                &["esc to cancel          auto \u{b7} Gemini Helium"]
            ),
            once(b"\x1b")
        );
        assert_eq!(
            key(
                AgentHarness::Devin,
                &["\u{2809} Running tools \u{b7} 9s (esc twice to interrupt)"]
            ),
            Some(StopKey {
                bytes: vec![0x1b],
                twice: true,
                again: false
            })
        );
        assert_eq!(
            key(
                AgentHarness::Opencode,
                &["   \u{2b1d}\u{25a0}  esc interrupt     14.4K (1%)"]
            ),
            once(b"\x1b")
        );
        assert_eq!(
            key(
                AgentHarness::Gemini,
                &[" \u{283c} Thinking... (esc to cancel, 5s)   ? for shortcuts"]
            ),
            once(b"\x1b")
        );
        // A rebound key is the one named, and one that cannot be sent is not
        // replaced by a guess.
        assert_eq!(
            key(AgentHarness::Claude, &["ctrl+x to interrupt"]),
            once(b"\x18")
        );
        assert_eq!(key(AgentHarness::Claude, &["f5 to interrupt"]), None);
        // An idle harness names none, nor does another harness's word count.
        assert_eq!(key(AgentHarness::Claude, &["? for shortcuts"]), None);
        assert_eq!(key(AgentHarness::Claude, &["Esc to cancel"]), None);
        assert_eq!(key(AgentHarness::Zcode, &["esc to interrupt"]), None);
    }

    #[test]
    fn claude_holds_a_message_until_its_transcript_shows_it_read() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("session.jsonl");
        let since = Utc::now();
        let at = (since + chrono::Duration::seconds(1)).to_rfc3339();
        let queued = serde_json::json!({"type": "queue-operation", "operation": "enqueue",
            "timestamp": at, "content": "stop that"});
        let taken = serde_json::json!({"type": "queue-operation", "operation": "remove",
            "timestamp": at, "content": "stop that", "reason": "absorbed_mid_turn"});
        let earlier = format!("{queued}\n");
        let from = earlier.len() as u64;
        let state = |from, prompt: &str| claude_queued_prompt(&path, from, prompt, since).unwrap();
        use ClaudeQueuedPrompt::{Held, NotRecorded, Taken};

        fs::write(&path, &earlier).unwrap();
        assert_eq!(state(0, "stop that\n"), Held);
        assert_eq!(state(0, "another"), NotRecorded);
        // The same text queued before the part read is another message.
        assert_eq!(state(from, "stop that"), NotRecorded);
        assert_eq!(state(from - 5, "stop that"), NotRecorded);
        fs::write(&path, format!("{earlier}{queued}\n")).unwrap();
        assert_eq!(state(from, "stop that"), Held);
        assert_eq!(state(from - 5, "stop that"), Held);
        fs::write(&path, format!("{earlier}{queued}\n{taken}\n")).unwrap();
        assert_eq!(state(from, "stop that"), Taken);
    }

    #[test]
    fn claude_stash_key_follows_the_users_keybindings() {
        let key = |config: &str| claude_stash_key_from(Some(config));
        let chat = |bindings: &str| {
            format!(r#"{{"bindings":[{{"context":"Chat","bindings":{bindings}}}]}}"#)
        };

        // The default, with no file, an unusable file, or unrelated bindings.
        assert_eq!(claude_stash_key_from(None), Ok(vec![0x13]));
        assert_eq!(key("not json"), Ok(vec![0x13]));
        assert_eq!(key(&chat(r#"{"ctrl+l":"chat:submit"}"#)), Ok(vec![0x13]));
        // Ctrl+S bound in a context that is not active at the prompt.
        assert_eq!(
            key(r#"{"bindings":[{"context":"Autocomplete","bindings":{"ctrl+s":null}}]}"#),
            Ok(vec![0x13])
        );

        // Remapped: the new key is pressed, whatever became of Ctrl+S.
        assert_eq!(key(&chat(r#"{"ctrl+k":"chat:stash"}"#)), Ok(vec![0x0b]));
        assert_eq!(
            key(&chat(r#"{"Control+S":"chat:submit","alt+s":"chat:stash"}"#)),
            Ok(vec![0x1b, b's'])
        );
        assert_eq!(
            key(&chat(r#"{"ctrl+s":null,"ctrl+x ctrl+t":"chat:stash"}"#)),
            Ok(vec![0x18, 0x14])
        );
        // A key that cannot be sent is skipped while another is bound.
        assert_eq!(key(&chat(r#"{"cmd+s":"chat:stash"}"#)), Ok(vec![0x13]));

        // Ctrl+S taken by another action, or unbound, with no other key.
        for bindings in [r#"{"ctrl+s":"chat:submit"}"#, r#"{"ctrl+s":null}"#] {
            assert_eq!(
                key(&chat(bindings)),
                Err("Claude's stash action has no key in keybindings.json".to_string())
            );
        }
        // Only a key with no byte form.
        assert_eq!(
            key(&chat(r#"{"ctrl+s":null,"Cmd+Shift+S":"chat:stash"}"#)),
            Err(
                "Claude's stash action is bound to shift+super+s, which Wakterm cannot send \
                 as key input"
                    .to_string()
            )
        );
        assert_eq!(claude_key_bytes("ctrl+m"), None);
        assert_eq!(claude_key_bytes("s"), None);
    }

    #[test]
    fn a_steered_devin_turn_stays_one_turn_for_the_observer_and_the_projector() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("sessions.db");
        let mut fixture = crate::harness::devin::fixture::Fixture::create(
            &db,
            "almondine-continent",
            "/code/concord",
        );
        set_env_path("WAKTERM_AGENT_DEVIN_DB", &db);
        let observe = || {
            crate::harness::devin::observe("/code/concord", None, None, None, None, None)
                .unwrap()
                .unwrap()
        };
        let session = crate::harness::devin::session_url(&db, "almondine-continent");
        let projected_turns =
            |cursor| crate::agent_event::devin_turn_ids_for_test(&session, cursor);

        let first = "Count the files";
        fixture.user("u1", first);
        fixture.tool_step("a1");
        let (_, cursor) = projected_turns(None);
        let started = observe().observed_turn.unwrap();
        // The turn is named by its message's ID, which Devin keeps when it
        // copies the message into a rebuilt chain, not by its node.
        assert_eq!(started.provider_turn_id, "almondine-continent:u1");

        // The user steers the running turn: it is still the same turn, now
        // with two user messages, to the observer and to the projector.
        fixture.user("u2", "Only count Rust files");
        fixture.tool_step("a2");
        let steered = observe();
        assert_eq!(steered.turn_state, AgentTurnState::WaitingOnAgent);
        let turn = steered.observed_turn.unwrap();
        assert_eq!(turn.provider_turn_id, started.provider_turn_id);
        assert_eq!(turn.user_message_count, 2);
        assert_eq!(
            turn.primary_user_message_sha256,
            Some(message_sha256(first))
        );
        let (projected, cursor) = projected_turns(Some(cursor));
        assert!(!projected.is_empty());
        assert!(projected.iter().all(|id| *id == turn.provider_turn_id));

        // Its reply ends that turn, and a later message starts another.
        fixture.reply("r1", "12");
        let done = observe().observed_turn.unwrap();
        assert_eq!(done.provider_turn_id, started.provider_turn_id);
        assert_eq!(done.outcome, AgentObservedTurnOutcome::Completed);
        assert_eq!(done.final_message.as_deref(), Some("12"));
        fixture.user("u3", "Thanks");
        let next = observe().observed_turn.unwrap();
        assert_ne!(next.provider_turn_id, started.provider_turn_id);
        assert_eq!(next.user_message_count, 1);
        let (projected, _) = projected_turns(Some(cursor));
        assert_eq!(projected.last(), Some(&next.provider_turn_id));
        remove_env_var("WAKTERM_AGENT_DEVIN_DB");
    }

    #[test]
    fn observes_a_devin_turn_running_until_its_reply_stops_without_tools() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("sessions.db");
        let mut fixture = crate::harness::devin::fixture::Fixture::create(
            &db,
            "almondine-continent",
            "/code/concord",
        );
        set_env_path("WAKTERM_AGENT_DEVIN_DB", &db);
        let observe = || {
            crate::harness::devin::observe("/code/concord", None, None, None, None, None)
                .unwrap()
                .unwrap()
        };

        // A session with no messages waits for the user.
        let empty = observe();
        assert_eq!(empty.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            empty.session_path.as_deref(),
            Some(crate::harness::devin::session_url(&db, "almondine-continent").as_str())
        );

        let input = "Run `sleep 15; echo done` and reply done";
        fixture.user("u1", input);
        fixture.tool_step("a1");
        let running = observe();
        assert_eq!(running.turn_state, AgentTurnState::WaitingOnAgent);
        let turn = running.observed_turn.unwrap();
        assert_eq!(turn.outcome, AgentObservedTurnOutcome::Running);
        assert_eq!(
            turn.primary_user_message_sha256,
            Some(message_sha256(input))
        );

        fixture.reply("a2", "done");
        let done = observe();
        remove_env_var("WAKTERM_AGENT_DEVIN_DB");
        assert_eq!(done.turn_state, AgentTurnState::WaitingOnUser);
        let turn = done.observed_turn.unwrap();
        assert_eq!(turn.outcome, AgentObservedTurnOutcome::Completed);
        assert_eq!(turn.final_message.as_deref(), Some("done"));
        assert_eq!(infer_harness("devin", None), AgentHarness::Devin);
        assert_eq!(infer_harness("", Some("devin")), AgentHarness::Devin);

        // An interrupted tool call ends the next turn without a reply.
        set_env_path("WAKTERM_AGENT_DEVIN_DB", &db);
        fixture.user("u2", "Run `sleep 60; echo done` and reply done");
        fixture.tool_step("a3");
        // While it runs, the latest completed turn is still the one before.
        let running = observe();
        assert_eq!(running.turn_state, AgentTurnState::WaitingOnAgent);
        assert!(done.last_turn_completed_at.is_some());
        assert_eq!(running.last_turn_completed_at, done.last_turn_completed_at);
        fixture.interrupt("i1");
        let interrupted =
            crate::harness::devin::observe("/code/concord", None, None, None, None, None)
                .unwrap()
                .unwrap();
        remove_env_var("WAKTERM_AGENT_DEVIN_DB");
        assert_eq!(interrupted.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(interrupted.turn_phase.as_deref(), Some("aborted"));
        let turn = interrupted.observed_turn.unwrap();
        assert_eq!(turn.outcome, AgentObservedTurnOutcome::Aborted);
        assert_eq!(turn.final_message, None);

        // A restore observes the session it expects over a newer one in the
        // same directory.
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "insert into sessions (id, working_directory, created_at, last_activity_at) \
                 values ('scarce-plow', '/code/concord', 1792789400, 1792799999)",
                [],
            )
            .unwrap();
        set_env_path("WAKTERM_AGENT_DEVIN_DB", &db);
        let newest = crate::harness::devin::observe("/code/concord", None, None, None, None, None)
            .unwrap()
            .unwrap();
        let expected = crate::harness::devin::observe(
            "/code/concord",
            None,
            None,
            None,
            None,
            Some("almondine-continent"),
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_DEVIN_DB");
        assert_eq!(
            newest.session_path,
            Some(crate::harness::devin::session_url(&db, "scarce-plow"))
        );
        assert_eq!(
            expected.session_path,
            Some(crate::harness::devin::session_url(
                &db,
                "almondine-continent"
            ))
        );
    }

    #[test]
    fn an_endchat_chat_is_observed_through_its_profile() {
        let dir = tempfile::tempdir().unwrap();
        // endchat reads a profile name containing `/` as a path, so name it
        // with forward slashes, which Windows accepts too.
        let profile = PathBuf::from(
            dir.path()
                .join("w3end")
                .to_string_lossy()
                .replace('\\', "/"),
        );
        fs::create_dir(&profile).unwrap();
        let metadata = AgentMetadata {
            agent_id: "w3end".to_string(),
            name: "w3end".to_string(),
            launch_cmd: format!("endchat chat {} -v", profile.display()),
            declared_cwd: "/code/w3sim".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        assert_eq!(
            infer_harness(&metadata.launch_cmd, None),
            AgentHarness::Endchat
        );
        // No state written yet: nothing to observe.
        assert!(observe_endchat("/code/w3sim", &metadata).unwrap().is_none());

        fs::write(
            profile.join("turns.jsonl"),
            "{\"date\":\"2026-11-16T11:30:07Z\",\"end\":3340,\"ok\":true}\n",
        )
        .unwrap();
        fs::write(
            profile.join("state.json"),
            r#"{"busy":true,"since":"2026-11-16T11:31:00Z","doing":"Bash","queued":0}"#,
        )
        .unwrap();
        let busy = observe_endchat("/code/w3sim", &metadata).unwrap().unwrap();
        assert_eq!(busy.turn_state, AgentTurnState::WaitingOnAgent);
        let running = busy.observed_turn.unwrap();
        assert_eq!(running.outcome, AgentObservedTurnOutcome::Running);
        assert!(running.provider_turn_id.ends_with(":1"));
        assert_eq!(
            busy.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 11, 16, 11, 30, 7).unwrap())
        );
        assert_eq!(
            busy.session_path.as_deref(),
            Some(profile.to_string_lossy().as_ref())
        );

        // The turn ended, and is the same turn by number.
        fs::write(profile.join("state.json"), r#"{"busy":false,"queued":0}"#).unwrap();
        let mut turns = fs::read_to_string(profile.join("turns.jsonl")).unwrap();
        turns.push_str("{\"date\":\"2026-11-16T11:33:09Z\",\"end\":3352,\"ok\":true}\n");
        fs::write(profile.join("turns.jsonl"), turns).unwrap();
        let idle = observe_endchat("/code/w3sim", &metadata).unwrap().unwrap();
        assert_eq!(idle.turn_state, AgentTurnState::WaitingOnUser);
        let ended = idle.observed_turn.unwrap();
        assert_eq!(ended.outcome, AgentObservedTurnOutcome::Completed);
        assert_eq!(ended.provider_turn_id, running.provider_turn_id);
        assert_eq!(
            idle.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 11, 16, 11, 33, 9).unwrap())
        );

        // The profile is the session, and the same command resumes it.
        assert_eq!(
            restorable_session_id(&AgentHarness::Endchat, &profile).unwrap(),
            Some(profile.to_string_lossy().into_owned())
        );
        let resume = native_resume_command(
            &AgentHarness::Endchat,
            &metadata.launch_cmd,
            &profile.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(
            resume
                .get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            shell_words::split(&metadata.launch_cmd).unwrap()
        );
        assert!(native_resume_command(&AgentHarness::Endchat, "endchat serve main", "x").is_err());
    }

    #[test]
    fn a_claude_resumes_at_the_effort_its_session_last_used() {
        let _env = env_lock();
        let home = tempfile::tempdir().unwrap();
        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", home.path());
        let session = "4f9a1c2e-0d3b-4c5a-9e8f-7a6b5c4d3e2f";
        let project = home.path().join(claude_project_dir_name("/code/sch"));
        fs::create_dir_all(&project).unwrap();
        let transcript = project.join(format!("{session}.jsonl"));
        let reply = |model: &str, effort: &str, sidechain: bool| {
            serde_json::json!({"type": "assistant", "effort": effort, "isSidechain": sidechain,
                "message": {"role": "assistant", "model": model, "content": []}})
        };
        let set = |text: &str| {
            serde_json::json!({"type": "user", "message": {"role": "user", "content":
                format!("<local-command-stdout>Set {text}</local-command-stdout>")}})
        };
        let max = "effort level to max (this session only): Maximum capability";
        let high = "effort level to high (saved as your default for new sessions): More";
        let model = "model to `Opus 5.6` and saved as your default for new sessions";
        let quoted = serde_json::json!({"type": "user", "message": {"role": "user", "content":
            format!("it said <local-command-stdout>Set {max}")}});
        let used = |records: &[Value]| {
            let text: String = records.iter().map(|record| format!("{record}\n")).collect();
            fs::write(&transcript, text).unwrap();
            claude_effort_used(&transcript)
                .unwrap()
                .map(|used| (used.level, used.model.unwrap_or_default()))
        };
        let some = |level: &str, model: &str| Some((level.to_string(), model.to_string()));

        // The last reply's level and model.
        let replies = [reply("sonnet", "low", false), reply("opus", "high", false)];
        assert_eq!(used(&replies), some("high", "opus"));
        // The level set last since then, for the model of the last reply.
        let low = reply("opus", "low", false);
        assert_eq!(
            used(&[low.clone(), set(max), set(high)]),
            some("high", "opus")
        );
        assert_eq!(
            used(&[low.clone(), set(high), set(max)]),
            some("max", "opus")
        );
        // Set for a model that has not replied, whose ID is not known.
        assert_eq!(
            used(&[low.clone(), set(model), set(high)]),
            some("high", "")
        );
        assert_eq!(used(&[low.clone(), set(model)]), some("low", "opus"));
        assert_eq!(used(&[set(max)]), some("max", ""));
        // A subagent's level and a quoted message are not the session's.
        assert_eq!(
            used(&[low, reply("opus", "max", true), quoted]),
            some("low", "opus")
        );
        assert_eq!(used(&[]), None);

        let resumed = |level: &str, settings: Option<&Path>| {
            fs::write(&transcript, format!("{}\n", reply("opus", level, false))).unwrap();
            let mut command =
                native_resume_command(&AgentHarness::Claude, "claude --effort low", session)
                    .unwrap();
            if let Some(settings) = settings {
                command
                    .get_argv_mut()
                    .extend(["--settings".into(), settings.into()]);
            }
            keep_claude_effort(&mut command, "/code/sch", session);
            command
                .get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(
            resumed("max", None),
            format!("claude --resume {session} --effort max")
        );
        // Without Wakterm's settings file, or with a user's own, the launch
        // options stay as they are.
        let plain = format!("claude --effort low --resume {session}");
        assert_eq!(resumed("high", None), plain);
        let mine = home.path().join("mine.json");
        assert_eq!(
            resumed("high", Some(&mine)),
            format!("{plain} --settings {}", mine.display())
        );
        // As do they when the file with the level cannot be written.
        let ours = crate::claude_hooks::journal_dir().join("settings-missing.json");
        assert!(!ours.exists());
        assert_eq!(
            resumed("high", Some(&ours)),
            format!("{plain} --settings {}", ours.display())
        );
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");
    }

    #[test]
    fn a_claude_restore_drops_wakterms_hook_settings_and_keeps_the_users() {
        // The path can hold spaces or backslashes, as on macOS and Windows,
        // which a saved launch command quotes.
        let ours = crate::claude_hooks::settings_path()
            .to_string_lossy()
            .into_owned();
        let launch_cmd = format!(
            "claude --dangerously-skip-permissions --settings {} --settings mine.json \
             --resume 2ca1579e-76d6-4407-9642-a5619bead1b3 {}",
            shell_words::quote(&ours),
            shell_words::quote(&format!("--settings={ours}"))
        );
        let command = native_resume_command(
            &AgentHarness::Claude,
            &launch_cmd,
            "4f9a1c2e-0d3b-4c5a-9e8f-7a6b5c4d3e2f",
        )
        .unwrap();
        let argv = command
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        // This process installed no settings, so a restore passes none of
        // Wakterm's; the user's own settings stay.
        assert_eq!(
            argv,
            [
                "claude",
                "--dangerously-skip-permissions",
                "--settings",
                "mine.json",
                "--resume",
                "4f9a1c2e-0d3b-4c5a-9e8f-7a6b5c4d3e2f"
            ]
        );
    }

    #[test]
    fn agy_input_box_is_read_with_its_text_and_whether_a_turn_runs() {
        let screen = |rows: &[&str]| {
            rows.iter()
                .map(|row| wakterm_term::Line::from_text(row, &Default::default(), 0, None))
                .collect::<Vec<_>>()
        };
        let rule = "\u{2500}".repeat(20);
        let idle = screen(&["  earlier reply", &rule, ">", &rule, "? for shortcuts"]);
        let state = crate::harness::agy::input_box(&idle).unwrap();
        assert_eq!(
            (state.text.as_str(), state.working, state.idle),
            ("", false, true)
        );
        assert_eq!(input_box_blocked(&AgentHarness::Agy, &idle), None);

        // agy holds a message typed during a turn and sends it on its own
        // once the turn ends, so a working agy takes a message.
        let working = screen(&["  Running command...", &rule, ">", &rule, "esc to cancel"]);
        let state = crate::harness::agy::input_box(&working).unwrap();
        assert!(state.working && !state.idle);
        assert_eq!(input_box_blocked(&AgentHarness::Agy, &working), None);
        // As agy 1.5.7 draws messages it holds for its next turn.
        let queued = screen(&[
            "\u{28fe}  Generating...",
            "\u{25b8} Reply with exactly the word PINEAPPLE.",
            "\u{25b8} Also reply with MANGO. (alt+m to send immediately)",
            &rule,
            ">",
            &rule,
            "  Press up to edit queued messages          auto \u{00b7} Gemini 4 Argon",
        ]);
        let state = crate::harness::agy::input_box(&queued).unwrap();
        assert!(state.queued && !state.working && !state.idle);
        assert_eq!(state.send_now_key.as_deref(), Some("alt+m"));
        assert_eq!(hinted_key_bytes("alt+m"), Some(b"\x1bm".to_vec()));
        // As agy 1.6.2 draws one once its send-now key was pressed.
        let sending = crate::harness::agy::input_box(&screen(&[
            "\u{25b8} Also reply with MANGO.",
            "  \u{23bf}  Sending to agent...",
            &rule,
            ">",
            &rule,
            "  Press up to edit queued messages          auto \u{00b7} Gemini Helium",
        ]))
        .unwrap();
        assert_eq!(sending.queued_inputs, ["Also reply with MANGO."]);
        assert_eq!(sending.send_now_key, None);
        assert_eq!(
            state.queued_inputs,
            [
                "Reply with exactly the word PINEAPPLE.",
                "Also reply with MANGO."
            ]
        );
        assert_eq!(input_box_blocked(&AgentHarness::Agy, &queued), None);
        // Other hints, or none, say neither that a turn runs nor that agy
        // waits for input.
        for hint in ["press ctrl+b again to send command to background", ""] {
            let unclear = screen(&["  Running command...", &rule, ">", &rule, hint]);
            let state = crate::harness::agy::input_box(&unclear).unwrap();
            assert!(!state.working && !state.idle && !state.queued, "{hint}");
            assert!(
                input_box_blocked(&AgentHarness::Agy, &unclear).is_some(),
                "{hint}"
            );
        }

        let draft = screen(&[
            &rule,
            "> if the breakdown is by model",
            "  family",
            "",
            &rule,
            "",
        ]);
        let state = crate::harness::agy::input_box(&draft).unwrap();
        assert_eq!(state.text, "if the breakdown is by model\nfamily");
        assert_eq!(state.rows, 2);
        assert_eq!(
            input_box_blocked(&AgentHarness::Agy, &draft),
            Some("the input box holds text the user is typing")
        );
        // agy 1.5's grey placeholder, as a fresh 1.5.7 tab draws it, with its
        // rules and idle hint in the same grey, is an empty box.
        let mut grey = wakterm_term::CellAttributes::default();
        grey.set_foreground(wakterm_term::color::ColorAttribute::PaletteIndex(8));
        let grey_line = |text: &str| wakterm_term::Line::from_text(text, &grey, 0, None);
        let mut prompt = wakterm_term::Line::from_text("> ", &Default::default(), 0, None);
        prompt.append_line(
            grey_line("Auto mode: edits & safe commands auto-approved (shift+tab to cycle)"),
            0,
        );
        let placeholder = vec![
            grey_line("  Introducing Gemini 4 Carbon \u{00b7} esc to dismiss"),
            grey_line(&rule),
            prompt,
            grey_line(&rule),
            grey_line("? for shortcuts"),
        ];
        let state = crate::harness::agy::input_box(&placeholder).unwrap();
        assert_eq!(
            (state.text.as_str(), state.working, state.idle),
            ("", false, true)
        );
        assert_eq!(input_box_blocked(&AgentHarness::Agy, &placeholder), None);

        // agy 1.5.7 lists a running command in a panel between the box and
        // its bottom line, which still says whether a turn runs.
        let panel = screen(&[
            &rule,
            ">",
            &rule,
            "  \u{25cf} [00:29:43] cargo test running",
            &rule,
            "esc to cancel                                    auto \u{00b7} Gemini 4 Carbon",
        ]);
        let state = crate::harness::agy::input_box(&panel).unwrap();
        assert!(state.working && !state.idle);
        let idle_panel = screen(&[
            &rule,
            ">",
            &rule,
            "  \u{25cf} [00:29:43] dev server running",
            &rule,
            "? for shortcuts",
        ]);
        assert!(crate::harness::agy::input_box(&idle_panel).unwrap().idle);

        // A quoted line in the transcript is not the box.
        assert_eq!(
            crate::harness::agy::input_box(&screen(&["> quoted", "text"])),
            None
        );
        assert_eq!(
            input_box_blocked(&AgentHarness::Agy, &[]),
            Some("agy's input box is not on screen")
        );
        let survey = screen(&[
            "\u{26a0} Individual quota reached. Resets in 17h8m17s.",
            " How's the CLI experience so far? Help us improve:",
            " [1] Good  [2] Fine  [3] Bad  [0] Skip",
            "",
            "? for shortcuts",
        ]);
        assert!(crate::harness::agy::feedback_survey(&survey));
        assert!(input_box_blocked(&AgentHarness::Agy, &survey)
            .is_some_and(|reason| reason.contains("feedback survey")));
        // An earlier survey scrolled above a later input box is not shown.
        let answered = screen(&[
            " How's the CLI experience so far? Help us improve:",
            " [1] Good  [2] Fine  [3] Bad  [0] Skip",
            &rule,
            ">",
            &rule,
            "? for shortcuts",
        ]);
        assert!(!crate::harness::agy::feedback_survey(&answered));
    }

    #[test]
    fn codex_input_box_holds_typed_text_only() {
        use wakterm_term::{CellAttributes, Intensity, Line};
        let normal = CellAttributes::default();
        let mut dim = CellAttributes::default();
        dim.set_intensity(Intensity::Half);
        let line = |parts: &[(&str, bool)]| {
            let mut cells = Vec::new();
            for (text, dimmed) in parts {
                let attrs = if *dimmed { &dim } else { &normal };
                cells.extend(
                    Line::from_text(text, attrs, 0, None)
                        .visible_cells()
                        .map(|cell| cell.as_cell()),
                );
            }
            Line::from_cells(cells, 0)
        };
        assert!(codex_input_box_holds_text(&[line(&[(
            "\u{203a} source locally any newfound literature",
            false
        )])]));
        assert!(!codex_input_box_holds_text(&[line(&[
            ("\u{203a} ", false),
            ("Ask Codex to do anything", true)
        ])]));
        assert!(!codex_input_box_holds_text(&[line(&[(
            "\u{203a} ",
            false
        )])]));
        // A box that takes no input, and no box.
        assert!(!codex_input_box_holds_text(&[line(&[(
            "\u{203a} queued",
            true
        )])]));
        assert!(!codex_input_box_holds_text(&[]));
    }

    #[test]
    fn managed_codex_waiting_on_an_approval_blocks_input() {
        let metadata = AgentMetadata {
            agent_id: "codex-approval".to_string(),
            name: "codex".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/tmp".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.alive = true;
        runtime.harness = AgentHarness::Codex;
        runtime.turn_state = AgentTurnState::WaitingOnUser;
        assert_eq!(input_blocked_reason(&runtime), None);
        runtime.attention_reason = Some("approval-requested".to_string());
        assert_eq!(
            input_blocked_reason(&runtime).as_deref(),
            Some("the target is waiting for an approval")
        );
    }

    #[test]
    fn claude_folder_trust_is_recorded_for_the_git_root_under_claudes_lock() {
        let _env = env_lock();
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("code").join("endchat");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        // An empty `.git` folder, like a stray one in /tmp, makes no repository.
        let stray = home.path().join("stray");
        fs::create_dir_all(stray.join(".git")).unwrap();
        assert!(!is_git_root(&stray));
        assert!(is_git_root(&repo));
        fs::create_dir_all(repo.join("src")).unwrap();
        let config = home.path().join(".claude.json");
        fs::write(
            &config,
            serde_json::json!({"numStartups": 7, "projects": {
                repo.to_str().unwrap(): {"hasTrustDialogAccepted": false, "allowedTools": ["x"]},
                "/elsewhere": {"hasTrustDialogAccepted": true}}})
            .to_string(),
        )
        .unwrap();
        set_env_path(
            "WAKTERM_AGENT_CLAUDE_DIR",
            &home.path().join(".claude").join("projects"),
        );

        // Another writer holds Claude's lock briefly.
        let lock = home.path().join(".claude.json.lock");
        fs::create_dir(&lock).unwrap();
        let release = {
            let lock = lock.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                fs::remove_dir(lock).unwrap();
            })
        };
        // A folder inside the repository is trusted through its git root.
        assert_eq!(
            trust_claude_folders([repo.join("src").to_str().unwrap(), "/elsewhere"]).unwrap(),
            [repo.to_string_lossy().into_owned()]
        );
        release.join().unwrap();
        assert!(!lock.exists());

        let saved: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        let project = &saved["projects"][repo.to_str().unwrap()];
        assert_eq!(project["hasTrustDialogAccepted"], true);
        assert_eq!(project["allowedTools"], serde_json::json!(["x"]));
        assert_eq!(saved["numStartups"], 7);
        assert_eq!(
            saved["projects"]["/elsewhere"]["hasTrustDialogAccepted"],
            true
        );

        // Already trusted: nothing to write, and Claude's lock is not
        // waited for.
        let written = fs::metadata(&config).unwrap().modified().unwrap();
        fs::create_dir(&lock).unwrap();
        let started = std::time::Instant::now();
        assert!(trust_claude_folders([repo.to_str().unwrap()])
            .unwrap()
            .is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        fs::remove_dir(&lock).unwrap();
        assert_eq!(fs::metadata(&config).unwrap().modified().unwrap(), written);

        // A project entry Claude could not read does not keep the other
        // folders from being trusted.
        let other = home.path().join("other");
        fs::create_dir_all(&other).unwrap();
        let mut saved: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        saved["projects"]["/broken"] = serde_json::json!(5);
        fs::write(&config, saved.to_string()).unwrap();
        assert_eq!(
            trust_claude_folders(["/broken", other.to_str().unwrap()]).unwrap(),
            [other.to_string_lossy().into_owned()]
        );
        let saved: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(saved["projects"]["/broken"], 5);
        assert!(!home.path().read_dir().unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".claude.json.wakterm")));
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");
    }

    #[test]
    fn claude_timers_count_as_off_only_with_cron_disabled_and_wakeups_denied() {
        let _env = env_lock();
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", &home.path().join("projects"));
        let write = |path: PathBuf, value: serde_json::Value| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, value.to_string()).unwrap();
        };
        let user = home.path().join("settings.json");
        let local = project.path().join(".claude").join("settings.local.json");
        let disabled = || claude_timers_disabled(project.path());

        assert!(!disabled());
        write(
            user.clone(),
            serde_json::json!({"env": {"CLAUDE_CODE_DISABLE_CRON": "1"}}),
        );
        assert!(!disabled(), "ScheduleWakeup is still allowed");
        write(
            user.clone(),
            serde_json::json!({"env": {"CLAUDE_CODE_DISABLE_CRON": "1"},
                "permissions": {"deny": ["Bash(rm:*)", "ScheduleWakeup"]}}),
        );
        assert!(disabled());
        // Project settings override the user's env variable.
        write(
            local.clone(),
            serde_json::json!({"env": {"CLAUDE_CODE_DISABLE_CRON": "0"}}),
        );
        assert!(!disabled());
        write(
            local,
            serde_json::json!({"permissions": {"allow": ["ScheduleWakeup"]}}),
        );
        assert!(disabled(), "a deny rule wins over an allow rule");
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");
    }

    fn set_env_path(key: &str, path: &Path) {
        unsafe {
            std::env::set_var(key, path);
        }
    }

    fn remove_env_var(key: &str) {
        unsafe {
            std::env::remove_var(key);
        }
    }

    fn proc_info(
        name: &str,
        executable: &str,
        argv: &[&str],
        start_time: u64,
        children: Vec<LocalProcessInfo>,
    ) -> LocalProcessInfo {
        LocalProcessInfo {
            pid: start_time as u32,
            ppid: 0,
            #[cfg(unix)]
            process_group: 1,
            #[cfg(unix)]
            controlling_tty: Some(1),
            name: name.to_string(),
            executable: PathBuf::from(executable),
            argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
            cwd: PathBuf::from("/tmp"),
            status: procinfo::LocalProcessStatus::Run,
            start_time,
            #[cfg(windows)]
            console: 1,
            children: children
                .into_iter()
                .map(|child| (child.pid, child))
                .collect::<HashMap<_, _>>(),
        }
    }

    fn create_opencode_test_db(path: &Path) -> Connection {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "
                CREATE TABLE session (
                    id TEXT PRIMARY KEY,
                    directory TEXT NOT NULL,
                    time_updated INTEGER NOT NULL
                );
                CREATE TABLE message (
                    id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    data TEXT NOT NULL
                );
                CREATE TABLE part (
                    id TEXT PRIMARY KEY,
                    message_id TEXT NOT NULL,
                    session_id TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    data TEXT NOT NULL
                );
                ",
            )
            .unwrap();
        connection
    }

    // A launcher script names its harness by an absolute Unix path.
    #[cfg(unix)]
    #[test]
    fn a_launcher_script_the_harness_runs_under_is_not_a_supervisor() {
        let muse = |argv0: &str| proc_info("muse", "/opt/muse/muse", &[argv0, "resume"], 4, vec![]);
        // `muse` on PATH is a script that runs Muse in a sandbox under the
        // script's own path, so running that path again restores it.
        let job = |argv0: &str| {
            proc_info(
                "bash",
                "/usr/bin/bash",
                &["bash", "/home/u/.local/bin/muse", "resume"],
                2,
                vec![proc_info(
                    "bwrap",
                    "/usr/bin/bwrap",
                    &["bwrap", "--unshare-all"],
                    3,
                    vec![muse(argv0)],
                )],
            )
        };
        let supervisor = |root: &LocalProcessInfo| {
            detect_harness_process(Some(root), None)
                .unwrap()
                .launch_supervisor
        };
        assert_eq!(supervisor(&job("/home/u/.local/bin/muse")), None);
        assert_eq!(
            supervisor(&job("/opt/muse/muse")).as_deref(),
            Some("/usr/bin/bash")
        );
        let direct = muse("/home/u/.local/bin/muse");
        assert_eq!(launch_supervisor(&direct, &direct), None);
    }

    /// `harnesses.toml` from [agent-spec-sheet](https://github.com/wakamex/agent-spec-sheet)
    /// at commit 78d4ff3, byte for byte. Replace it with a newer commit's copy when the
    /// spec changes; this test then fails until Wakterm's path resolvers agree.
    #[cfg(target_os = "linux")]
    const HARNESS_SPEC: &str = include_str!("../tests/harnesses.toml");

    // Wakterm reads a harness process's home from its environment only on
    // Linux, through /proc; elsewhere the resolvers use its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn path_resolvers_give_the_agent_spec_sheet_locations() {
        let _env = env_lock();
        let spec: toml::Table = HARNESS_SPEC.parse().unwrap();
        // Each harness Wakterm reads, under its key in the spec, and the
        // location Wakterm reads for a harness process.
        let resolvers: [(&str, fn(Option<u32>) -> Option<PathBuf>); 12] = [
            ("agy", |_| crate::harness::agy::root()),
            ("claude", claude_sessions_root_for),
            ("codex", codex_sessions_root_for),
            ("devin", crate::harness::devin::db_path_for),
            ("endchat", |_| {
                crate::endchat::profile_dir("main", "/")
                    .and_then(|main| main.parent().map(Path::to_path_buf))
            }),
            ("gemini", crate::harness::gemini::root_for),
            ("grok", crate::harness::grok::home_for),
            ("muse", crate::harness::muse::data_dir_for),
            ("opencode", crate::harness::opencode::db_path),
            ("pi", crate::harness::pi::agent_dir_for),
            ("qwen", crate::harness::qwen::home_for),
            ("zcode", |_| zcode_db_path()),
        ];
        let read_by_wakterm: std::collections::BTreeSet<&str> = spec
            .iter()
            .filter(|(_, entry)| {
                entry["readers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|reader| reader.as_str() == Some("wakterm"))
            })
            .map(|(key, _)| key.as_str())
            .collect();
        assert_eq!(
            read_by_wakterm,
            resolvers.iter().map(|(key, _)| *key).collect(),
            "the harnesses that list wakterm as a reader"
        );
        // Every harness Wakterm supports has a resolver.
        for harness in AgentHarness::KNOWN {
            assert!(read_by_wakterm.contains(harness.name()));
        }

        let home = home_dir().unwrap();
        let expand = |path: &str| match path.strip_prefix('~') {
            Some(rest) => PathBuf::from(format!("{}{rest}", home.display())),
            None => PathBuf::from(path),
        };
        let temp = tempfile::TempDir::new().unwrap();
        for (key, resolve) in resolvers {
            let entry = &spec[key];
            let home_spec = entry["home"].as_str().unwrap();
            // `${VAR:-default}rest`, or a fixed path.
            let (variable, default, rest) = match home_spec
                .strip_prefix("${")
                .and_then(|spec| spec.split_once('}'))
            {
                Some((inner, rest)) => {
                    let (variable, default) = inner.split_once(":-").unwrap();
                    (Some(variable), default, rest)
                }
                None => (None, home_spec, ""),
            };
            // The fixed leading part of each session location.
            let sessions: Vec<PathBuf> = entry["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|location| {
                    location
                        .as_str()
                        .unwrap()
                        .split('/')
                        .take_while(|part| !part.contains(['<', '*']) && !part.starts_with("YYYY"))
                        .collect()
                })
                .collect();
            let set = temp.path().join(key);
            let cases = std::iter::once((None, expand(&format!("{default}{rest}")))).chain(
                variable.map(|variable| {
                    (
                        Some((variable, set.clone())),
                        PathBuf::from(format!("{}{rest}", set.display())),
                    )
                }),
            );
            for (value, expected_home) in cases {
                let mut process = std::process::Command::new("sleep");
                process.arg("30").env("WAKTERM_SPEC_TEST", "1");
                match (&value, variable) {
                    (Some((variable, value)), _) => {
                        process.env(variable, value);
                    }
                    (None, Some(variable)) => {
                        process.env_remove(variable);
                    }
                    (None, None) => {}
                }
                let mut process = process.spawn().unwrap();
                let pid = Some(process.id());
                // Spawning can return before the exec.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while process_environment_value(pid, "WAKTERM_SPEC_TEST")
                    .flatten()
                    .is_none()
                {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let resolved = resolve(pid);
                process.kill().unwrap();
                process.wait().unwrap();
                let resolved = resolved.unwrap();
                let shown = |variable: Option<&(&str, PathBuf)>| match variable {
                    Some((variable, _)) => format!("with {variable} set"),
                    None => "with its home variable unset".to_string(),
                };
                assert!(
                    resolved == expected_home
                        || sessions
                            .iter()
                            .any(|session| expected_home.join(session) == resolved),
                    "{key} {}: Wakterm reads {}, which is not {} or a session location under it",
                    shown(value.as_ref()),
                    resolved.display(),
                    expected_home.display()
                );
            }
        }
    }

    #[test]
    fn infers_harness_from_launch_command_or_foreground_process() {
        assert_eq!(infer_harness("agy", None), AgentHarness::Agy);
        assert_eq!(
            infer_harness("agy --dangerously-skip-permissions", None),
            AgentHarness::Agy
        );
        assert_eq!(infer_harness("strategy", None), AgentHarness::Unknown);
        assert_eq!(
            infer_harness("codex --model gpt-5", None),
            AgentHarness::Codex
        );
        assert_eq!(infer_harness("gemini --yolo", None), AgentHarness::Gemini);
        assert_eq!(
            infer_harness("◇  Ready (wakterm)", None),
            AgentHarness::Gemini
        );
        assert_eq!(
            infer_harness("opencode serve", None),
            AgentHarness::Opencode
        );
        assert_eq!(
            infer_harness("OC | Casual greeting", None),
            AgentHarness::Opencode
        );
        assert_eq!(
            infer_harness("python agent.py", Some("claude")),
            AgentHarness::Claude
        );
        assert_eq!(
            infer_harness("python agent.py", None),
            AgentHarness::Unknown
        );
    }

    fn write_agy_transcript(root: &Path, conversation_id: &str, records: &[Value]) -> PathBuf {
        let transcript = root
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let body = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&transcript, format!("{body}\n")).unwrap();
        transcript
    }

    #[test]
    fn an_agy_turn_survives_errors_and_a_system_notice_starts_another() {
        let temp = TempDir::new().unwrap();
        let step = |index: u64, kind: &str, status: &str, extra: serde_json::Value| {
            let mut record = serde_json::json!({
                "step_index": index,
                "type": kind,
                "status": status,
                "created_at": format!("2026-08-22T16:00:{index:02}Z"),
            });
            record
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            record
        };
        let input = step(
            1,
            "USER_INPUT",
            "DONE",
            serde_json::json!({"content": "<USER_REQUEST>\nScan the dates\n</USER_REQUEST>"}),
        );
        let tool_step = step(
            2,
            "PLANNER_RESPONSE",
            "DONE",
            serde_json::json!({"tool_calls": [{"name": "Run"}]}),
        );
        // A step that errors does not end the turn: agy goes on after it.
        let error = step(
            3,
            "GENERIC",
            "ERROR",
            serde_json::json!({"content": "failed"}),
        );
        let mut steps = vec![input, tool_step, error];
        let observe = |steps: &[serde_json::Value]| {
            let transcript = write_agy_transcript(temp.path(), "conversation-2", steps);
            crate::harness::agy::read_last_observation(&transcript).unwrap()
        };
        assert_eq!(observe(&steps).turn_state, AgentTurnState::WaitingOnAgent);

        // A response without tool calls, recorded as empty text, ends it.
        steps.push(step(
            4,
            "PLANNER_RESPONSE",
            "DONE",
            serde_json::json!({"content": "Launched the scan.", "tool_calls": ""}),
        ));
        let answered = observe(&steps);
        assert_eq!(answered.turn_state, AgentTurnState::WaitingOnUser);
        let turn = answered.observed_turn.unwrap();
        assert_eq!(turn.provider_turn_id, "conversation-2:1");
        assert_eq!(turn.final_message.as_deref(), Some("Launched the scan."));
        assert_eq!(
            turn.primary_user_message_sha256.as_deref(),
            Some(message_sha256("Scan the dates").as_str())
        );

        // A system notice, such as the scan finishing, wakes agy: a turn of
        // its own, with no user input, until a response ends it.
        steps.push(step(
            5,
            "SYSTEM_MESSAGE",
            "DONE",
            serde_json::json!({"content": "The scan finished."}),
        ));
        steps.push(step(
            6,
            "PLANNER_RESPONSE",
            "DONE",
            serde_json::json!({"tool_calls": [{"name": "ViewFile"}]}),
        ));
        let woken = observe(&steps);
        assert_eq!(woken.turn_state, AgentTurnState::WaitingOnAgent);
        let turn = woken.observed_turn.unwrap();
        assert_eq!(turn.provider_turn_id, "conversation-2:5");
        assert_eq!(turn.user_message_count, 0);
        assert_eq!(turn.primary_user_message_sha256, None);
        steps.push(step(
            7,
            "PLANNER_RESPONSE",
            "DONE",
            serde_json::json!({"content": "Found 12 dates."}),
        ));
        let done = observe(&steps);
        assert_eq!(done.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            done.observed_turn.unwrap().final_message.as_deref(),
            Some("Found 12 dates.")
        );
    }

    #[test]
    fn input_answered_in_the_second_a_whole_second_turn_end_records_is_answered() {
        let at = |text: &str| {
            DateTime::parse_from_rfc3339(text)
                .unwrap()
                .with_timezone(&Utc)
        };
        // agy recorded the turn's end to the second, in the second Wakterm
        // sent the input that started it.
        assert!(!input_after_turn_end(
            at("2026-11-24T07:13:29.145216485Z"),
            at("2026-11-24T07:13:29Z")
        ));
        assert!(input_after_turn_end(
            at("2026-11-24T07:13:30.001Z"),
            at("2026-11-24T07:13:29Z")
        ));
        // Ends recorded with finer precision are compared exactly.
        assert!(input_after_turn_end(
            at("2026-11-24T07:13:29.145Z"),
            at("2026-11-24T07:13:29.100Z")
        ));
        assert!(!input_after_turn_end(
            at("2026-11-24T07:13:29.145Z"),
            at("2026-11-24T07:13:29.200Z")
        ));
    }

    #[test]
    fn a_session_another_live_agent_follows_is_not_free() {
        let metadata = AgentMetadata {
            agent_id: "agent-agy".to_string(),
            name: "agy".to_string(),
            launch_cmd: "agy".to_string(),
            declared_cwd: "/tmp".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let with_session = |session: Option<&str>, alive: bool| {
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.session_path = session.map(str::to_string);
            runtime.alive = alive;
            runtime
        };
        let candidate = with_session(Some("/brain/d26d1785/transcript.jsonl"), true);
        assert!(session_followed_by_another(
            &[
                with_session(Some("/brain/other/transcript.jsonl"), true),
                with_session(Some("/brain/d26d1785/transcript.jsonl"), true),
            ],
            &candidate
        ));
        // One that exited, or follows another session, leaves it free.
        assert!(!session_followed_by_another(
            &[
                with_session(Some("/brain/d26d1785/transcript.jsonl"), false),
                with_session(Some("/brain/other/transcript.jsonl"), true),
                with_session(None, true),
            ],
            &candidate
        ));
        assert!(!session_followed_by_another(
            &[with_session(None, true)],
            &with_session(None, true)
        ));
    }

    #[test]
    fn a_screen_stops_a_turn_an_observer_reports_without_naming_it() {
        let metadata = AgentMetadata {
            agent_id: "agent-opencode".to_string(),
            name: "opencode".to_string(),
            launch_cmd: "opencode".to_string(),
            declared_cwd: "/tmp".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.turn_state = AgentTurnState::WaitingOnAgent;
        assert!(turn_running(&runtime));
        end_turn_stopped_on_screen(&mut runtime, None, Utc::now());
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(runtime.turn_phase.as_deref(), Some("aborted"));
        assert!(!turn_running(&runtime));
    }

    #[test]
    fn an_agy_turn_waits_for_its_background_task_unless_the_wait_runs_out() {
        let temp = TempDir::new().unwrap();
        let step = |index: u64, kind: &str, status: &str, at: &str, extra: serde_json::Value| {
            let mut record = serde_json::json!({
                "step_index": index, "type": kind, "status": status, "created_at": at,
            });
            record
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            record
        };
        let observe = |steps: &[serde_json::Value]| {
            let transcript = write_agy_transcript(temp.path(), "conversation-4", steps);
            crate::harness::agy::read_last_observation(&transcript).unwrap()
        };
        // Recent steps: agy runs a command as a background task, answers
        // while it runs, and goes on when its notice arrives.
        let now = Utc::now();
        let at = |seconds: i64| (now - chrono::Duration::seconds(60 - seconds)).to_rfc3339();
        let mut steps = vec![
            step(
                0,
                "USER_INPUT",
                "DONE",
                &at(0),
                serde_json::json!({"content": "<USER_REQUEST>\nrun it\n</USER_REQUEST>"}),
            ),
            step(
                1,
                "PLANNER_RESPONSE",
                "DONE",
                &at(1),
                serde_json::json!({"tool_calls": [{"name": "run_command"}]}),
            ),
            step(
                2,
                "GENERIC",
                "RUNNING",
                &at(2),
                serde_json::json!({"content": "Tool is running as a background task"}),
            ),
            step(
                3,
                "PLANNER_RESPONSE",
                "DONE",
                &at(3),
                serde_json::json!({"content": "Waiting for the command to finish."}),
            ),
        ];
        let waiting = observe(&steps);
        assert_eq!(waiting.turn_state, AgentTurnState::WaitingOnAgent);
        // Its phase tells the mux that agy's idle prompt meanwhile does not
        // mean the turn stopped.
        assert_eq!(
            waiting.turn_phase.as_deref(),
            Some(crate::harness::agy::BACKGROUND_TASK_PHASE)
        );
        assert_eq!(observe(&steps[..3]).turn_phase.as_deref(), Some("working"));
        assert_eq!(waiting.observed_turn.unwrap().final_message, None);
        // A command agy runs in the background is waited for the same way.
        let mut command = steps.clone();
        command[2]["type"] = "RUN_COMMAND".into();
        assert_eq!(observe(&command).turn_state, AgentTurnState::WaitingOnAgent);
        steps.push(step(
            4,
            "SYSTEM_MESSAGE",
            "DONE",
            &at(4),
            serde_json::json!({"content": "The command finished."}),
        ));
        steps.push(step(
            5,
            "PLANNER_RESPONSE",
            "DONE",
            &at(5),
            serde_json::json!({"content": "finished"}),
        ));
        let done = observe(&steps);
        assert_eq!(done.turn_state, AgentTurnState::WaitingOnUser);
        let turn = done.observed_turn.unwrap();
        assert_eq!(turn.provider_turn_id, "conversation-4:0");
        assert_eq!(turn.final_message.as_deref(), Some("finished"));

        // An interim answer whose task's notice has not come within the
        // wait limit ends the turn with that answer.
        let old = |minutes: i64| (now - chrono::Duration::minutes(40 - minutes)).to_rfc3339();
        let stale = [
            step(
                0,
                "USER_INPUT",
                "DONE",
                &old(0),
                serde_json::json!({"content": "<USER_REQUEST>\nrun it\n</USER_REQUEST>"}),
            ),
            step(
                1,
                "GENERIC",
                "RUNNING",
                &old(0),
                serde_json::json!({"content": "Tool is running as a background task"}),
            ),
            step(
                2,
                "PLANNER_RESPONSE",
                "DONE",
                &old(1),
                serde_json::json!({"content": "Started it."}),
            ),
        ];
        let expired = observe(&stale);
        assert_eq!(expired.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            expired.observed_turn.unwrap().final_message.as_deref(),
            Some("Started it.")
        );

        // A notice that comes after the limit starts a turn of its own, as
        // it does for the event projector, rather than continuing the turn
        // that ran out, however late the steps are read.
        let mut late = stale.to_vec();
        late.push(step(
            3,
            "SYSTEM_MESSAGE",
            "DONE",
            &old(36),
            serde_json::json!({"content": "The command finished."}),
        ));
        late.push(step(
            4,
            "PLANNER_RESPONSE",
            "DONE",
            &old(37),
            serde_json::json!({"content": "It finished."}),
        ));
        let woken = observe(&late);
        assert_eq!(woken.turn_state, AgentTurnState::WaitingOnUser);
        let turn = woken.observed_turn.unwrap();
        assert_eq!(turn.provider_turn_id, "conversation-4:3");
        assert_eq!(turn.final_message.as_deref(), Some("It finished."));
    }

    #[test]
    fn observes_agy_running_and_completed_turns_from_transcript() {
        let temp = TempDir::new().unwrap();
        let transcript = write_agy_transcript(
            temp.path(),
            "conversation-1",
            &[
                serde_json::json!({
                    "step_index": 10,
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "source": "USER_EXPLICIT",
                    "created_at": "2026-08-22T16:00:00Z",
                    "content": "<USER_REQUEST>\nFix the lifecycle\n</USER_REQUEST>\n<ADDITIONAL_METADATA>cwd</ADDITIONAL_METADATA>"
                }),
                serde_json::json!({
                    "step_index": 11,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "source": "MODEL",
                    "created_at": "2026-08-22T16:00:01Z",
                    "tool_calls": [{"name": "ViewFile"}]
                }),
                serde_json::json!({
                    "step_index": 12,
                    "type": "GENERIC",
                    "status": "RUNNING",
                    "source": "MODEL",
                    "created_at": "2026-08-22T16:00:02Z",
                    "content": "tool output"
                }),
            ],
        );

        let running = crate::harness::agy::read_last_observation(&transcript).unwrap();
        assert_eq!(running.turn_state, AgentTurnState::WaitingOnAgent);
        assert_eq!(running.turn_phase.as_deref(), Some("working"));
        let turn = running.observed_turn.unwrap();
        assert_eq!(turn.provider_turn_id, "conversation-1:10");
        assert_eq!(turn.outcome, AgentObservedTurnOutcome::Running);
        assert_eq!(turn.started_cursor, Some(10));
        assert_eq!(turn.latest_cursor, Some(12));
        let expected_user_hash = message_sha256("Fix the lifecycle");
        assert_eq!(
            turn.primary_user_message_sha256.as_deref(),
            Some(expected_user_hash.as_str())
        );

        let mut transcript_file = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            transcript_file,
            "{}",
            serde_json::json!({
                "step_index": 13,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "source": "MODEL",
                "created_at": "2026-08-22T16:00:03Z",
                "content": "Lifecycle fixed.",
                "tool_calls": []
            })
        )
        .unwrap();

        let completed = crate::harness::agy::read_last_observation(&transcript).unwrap();
        assert_eq!(completed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(completed.turn_phase.as_deref(), Some("final_answer"));
        assert_eq!(
            completed.progress_summary.as_deref(),
            Some("Lifecycle fixed.")
        );
        let turn = completed.observed_turn.unwrap();
        assert_eq!(turn.outcome, AgentObservedTurnOutcome::Completed);
        assert_eq!(turn.latest_cursor, Some(13));
        assert_eq!(turn.final_message.as_deref(), Some("Lifecycle fixed."));
        assert_eq!(
            turn.completed_at,
            Some(Utc.with_ymd_and_hms(2026, 8, 22, 16, 0, 3).unwrap())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observes_agy_session_owned_by_exact_process_incarnation() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let conversation_id = "b572d5a0-c9e0-4770-933a-083af5c453b4";
        let transcript = write_agy_transcript(
            temp.path(),
            conversation_id,
            &[
                serde_json::json!({
                    "step_index": 0,
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "source": "USER_EXPLICIT",
                    "created_at": "2026-08-22T16:00:00Z",
                    "content": "Inspect this"
                }),
                serde_json::json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "source": "MODEL",
                    "created_at": "2026-08-22T16:00:01Z",
                    "content": "Done",
                    "tool_calls": []
                }),
            ],
        );
        let presence_dir = temp.path().join("presence");
        std::fs::create_dir_all(&presence_dir).unwrap();
        let _presence_lock =
            std::fs::File::create(presence_dir.join(format!("{conversation_id}.lock"))).unwrap();
        let _malformed_transcript = write_agy_transcript(temp.path(), "not-a-uuid", &[]);
        let _malformed_lock = std::fs::File::create(presence_dir.join("not-a-uuid.lock")).unwrap();
        let process = LocalProcessInfo::with_root_pid(std::process::id()).unwrap();

        let observed = crate::harness::agy::session_owned_by_process(
            temp.path(),
            Some(process.pid),
            Some(process.start_time),
            None,
            None,
        )
        .unwrap();
        assert_eq!(observed.as_deref(), Some(transcript.as_path()));
        assert!(crate::harness::agy::session_owned_by_process(
            temp.path(),
            Some(process.pid),
            Some(process.start_time + 1),
            None,
            None,
        )
        .unwrap()
        .is_none());

        let second_conversation_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let _second_transcript = write_agy_transcript(temp.path(), second_conversation_id, &[]);
        let second_lock =
            std::fs::File::create(presence_dir.join(format!("{second_conversation_id}.lock")))
                .unwrap();
        assert!(crate::harness::agy::session_owned_by_process(
            temp.path(),
            Some(process.pid),
            Some(process.start_time),
            None,
            None,
        )
        .unwrap()
        .is_none());
        assert_eq!(
            crate::harness::agy::session_owned_by_process(
                temp.path(),
                Some(process.pid),
                Some(process.start_time),
                None,
                Some(conversation_id),
            )
            .unwrap()
            .as_deref(),
            Some(transcript.as_path())
        );
        assert!(crate::harness::agy::session_owned_by_process(
            temp.path(),
            Some(process.pid),
            Some(process.start_time),
            None,
            Some("cccccccc-dddd-4eee-8fff-000000000000"),
        )
        .unwrap()
        .is_none());
        assert_eq!(
            crate::harness::agy::session_owned_by_process(
                temp.path(),
                Some(process.pid),
                Some(process.start_time),
                transcript.to_str(),
                None,
            )
            .unwrap()
            .as_deref(),
            Some(transcript.as_path())
        );
        drop(second_lock);
        std::fs::remove_file(presence_dir.join(format!("{second_conversation_id}.lock"))).unwrap();

        set_env_path("WAKTERM_AGENT_AGY_DIR", temp.path());
        let metadata = AgentMetadata {
            agent_id: "agy-observer".to_string(),
            name: "agy-observer".to_string(),
            launch_cmd: "agy --dangerously-skip-permissions".to_string(),
            declared_cwd: "/code/wakterm".to_string(),
            adopted_pid: Some(process.pid),
            adopted_start_time: Some(process.start_time),
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.foreground_process_name = Some("/home/test/.local/bin/agy".to_string());
        refresh_runtime_from_harness(&mut runtime, &metadata);
        remove_env_var("WAKTERM_AGENT_AGY_DIR");

        let transcript_string = transcript.to_string_lossy().to_string();
        assert_eq!(runtime.harness, AgentHarness::Agy);
        assert_eq!(runtime.transport, AgentTransport::ObservedPty);
        assert_eq!(
            runtime.session_path.as_deref(),
            Some(transcript_string.as_str())
        );
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(runtime.progress_summary.as_deref(), Some("Done"));
    }

    #[test]
    fn detects_harness_process_from_process_tree() {
        let process = proc_info(
            "zsh",
            "/usr/bin/zsh",
            &["zsh"],
            1,
            vec![proc_info(
                "codex",
                "/usr/bin/codex",
                &["codex", "-a", "never"],
                2,
                vec![],
            )],
        );

        let matched = detect_harness_process(Some(&process), Some("/usr/bin/zsh")).unwrap();
        assert_eq!(matched.harness, AgentHarness::Codex);
        assert_eq!(matched.launch_cmd, "codex -a never");
    }

    #[test]
    fn supervised_harness_binds_the_tui_instead_of_its_launcher_or_worker() {
        let process = proc_info(
            "supervisor",
            "/usr/bin/supervisor",
            &["supervisor", "--", "claude"],
            1,
            vec![proc_info(
                "claude",
                "/opt/claude",
                &["claude"],
                2,
                vec![proc_info(
                    "codex",
                    "/opt/codex",
                    &["codex", "exec"],
                    3,
                    vec![],
                )],
            )],
        );
        let matched = detect_harness_process(Some(&process), Some("/usr/bin/supervisor"))
            .expect("interactive harness behind supervisor");
        assert_eq!(matched.harness, AgentHarness::Claude);
        assert_eq!(matched.launch_cmd, "claude");
        assert_eq!(
            registered_harness_process(&AgentHarness::Claude, &process)
                .unwrap()
                .pid,
            2
        );
    }

    #[test]
    #[cfg(unix)]
    fn supervised_harness_requires_one_foreground_job_member() {
        let child = proc_info("claude", "/opt/claude", &["claude"], 2, vec![]);
        let mut root = proc_info(
            "supervisor",
            "/usr/bin/supervisor",
            &["supervisor", "claude"],
            1,
            vec![],
        );
        assert!(
            detect_harness_process(Some(&root), None).is_none(),
            "an argument is not a harness"
        );
        root.children.insert(2, child.clone());
        assert_eq!(
            detect_harness_process(Some(&root), None)
                .unwrap()
                .process
                .unwrap()
                .pid,
            2
        );
        root.children.get_mut(&2).unwrap().process_group = 9;
        assert!(
            detect_harness_process(Some(&root), None).is_none(),
            "background job"
        );
        root.children.insert(2, child.clone());
        root.children.get_mut(&2).unwrap().controlling_tty = Some(9);
        assert!(
            detect_harness_process(Some(&root), None).is_none(),
            "another terminal"
        );
        root.children.insert(2, child.clone());
        root.children
            .insert(3, proc_info("codex", "/opt/codex", &["codex"], 3, vec![]));
        assert!(
            detect_harness_process(Some(&root), None).is_none(),
            "ambiguous foreground harnesses"
        );
        assert!(registered_harness_process(&AgentHarness::Claude, &root).is_none());
        root.children.remove(&3);
        root.children.get_mut(&2).unwrap().status = procinfo::LocalProcessStatus::Zombie;
        assert!(
            detect_harness_process(Some(&root), None).is_none(),
            "exited child"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "requires WAKTERM_TEST_CLAUDE, Python 3 and bubblewrap"]
    fn real_sandboxed_claude_process_and_session_are_observed() {
        use std::process::{Command, Stdio};
        let _env_lock = env_lock();
        let temp = tempfile::Builder::new()
            .prefix("wakterm-sandbox-")
            .tempdir_in("/tmp")
            .unwrap();
        let binary = std::env::var_os("WAKTERM_TEST_CLAUDE").expect("WAKTERM_TEST_CLAUDE");
        let mut child = Command::new("python3")
            .arg("-c")
            .arg(include_str!("../test-data/supervised_claude_pty.py"))
            .arg(temp.path())
            .arg(binary)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let result = (|| -> anyhow::Result<()> {
            let ready: Value =
                serde_json::from_str(&ready).context("native Claude sandbox startup")?;
            let root =
                LocalProcessInfo::with_root_pid(ready["supervisor_pid"].as_u64().unwrap() as u32)
                    .context("sandbox supervisor")?;
            let matched = detect_harness_process(Some(&root), root.executable.to_str())
                .context("sandbox TUI selection")?;
            let process = matched.process.context("exact child")?;
            anyhow::ensure!(matched.harness == AgentHarness::Claude && process.pid != root.pid);
            anyhow::ensure!(
                process.process_group == root.process_group
                    && process.controlling_tty == root.controlling_tty
            );
            for ns in ["mnt", "pid", "ipc", "uts"] {
                anyhow::ensure!(
                    fs::read_link(format!("/proc/{}/ns/{ns}", process.pid))?
                        != fs::read_link(format!("/proc/self/ns/{ns}"))?
                );
            }
            for path in [
                "run/user/1000/wakterm/sock",
                "run/user/1000/panetone/control.sock",
                "home/mihai/.local/bin/wakterm",
                "home/mihai/.local/bin/panetone",
            ] {
                anyhow::ensure!(
                    !PathBuf::from(format!("/proc/{}/root/{path}", process.pid)).exists()
                );
            }
            set_env_path(
                "WAKTERM_AGENT_CLAUDE_DIR",
                Path::new(ready["projects"].as_str().unwrap()),
            );
            let metadata = AgentMetadata {
                agent_id: "offline-sandbox-test".into(),
                name: "sandbox-test".into(),
                launch_cmd: matched.launch_cmd,
                launch_supervisor: matched.launch_supervisor,
                declared_cwd: ready["cwd"].as_str().unwrap().into(),
                adopted_pid: Some(process.pid),
                adopted_start_time: Some(process.start_time),
                created_at: Utc::now(),
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                codex_app_server: None,
            };
            let mut runtime = AgentRuntimeSnapshot::new(&metadata);
            runtime.alive = true;
            runtime.foreground_process_name = observed_foreground_process_name(
                &metadata,
                Some(&root),
                root.executable.to_str().map(str::to_string),
            );
            refresh_runtime_from_harness(&mut runtime, &metadata);
            anyhow::ensure!(
                runtime.transport == AgentTransport::ObservedPty,
                "{:?}",
                runtime
            );
            anyhow::ensure!(runtime.turn_state == AgentTurnState::WaitingOnUser);
            anyhow::ensure!(
                claude_session_id(Path::new(runtime.session_path.as_deref().unwrap()))?.as_deref()
                    == ready["session_id"].as_str()
            );
            eprintln!("native Claude sandbox: host PID {}, supervisor {}, namespace/session identity verified; mount/PID/IPC/UTS isolated; host sockets absent", process.pid, root.pid);
            Ok(())
        })();
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");
        drop(child.stdin.take());
        let status = child.wait().unwrap();
        result.unwrap();
        assert!(status.success());
    }

    #[test]
    fn falls_back_to_foreground_process_name_for_detection() {
        let matched = detect_harness_process(None, Some("/usr/bin/claude")).unwrap();
        assert_eq!(matched.harness, AgentHarness::Claude);
        assert_eq!(matched.launch_cmd, "claude");
    }

    #[test]
    fn codex_restore_recipe_uses_expanded_process_argv_and_removes_resume() {
        let process = proc_info(
            "zsh",
            "/usr/bin/zsh",
            &["zsh"],
            1,
            vec![proc_info(
                "codex",
                "/usr/local/bin/codex",
                &[
                    "/usr/local/bin/codex",
                    "-a",
                    "never",
                    "-s",
                    "danger-full-access",
                    "resume",
                    "00000000-0000-4000-8000-000000000001",
                ],
                2,
                vec![proc_info(
                    "codex-code-mod",
                    "/usr/local/bin/codex-code-mode-host",
                    &["/usr/local/bin/codex-code-mode-host"],
                    3,
                    vec![],
                )],
            )],
        );

        assert_eq!(
            native_restore_launch_command(&AgentHarness::Codex, &process).as_deref(),
            Some("/usr/local/bin/codex -a never -s danger-full-access")
        );
    }

    #[test]
    fn identifies_exact_remote_codex_tui_in_process_tree() {
        let thread_id = "01a02767-c120-77b2-88a1-4e17c93a7549";
        let process = proc_info(
            "zsh",
            "/usr/bin/zsh",
            &["zsh"],
            1,
            vec![proc_info(
                "codex",
                "/usr/local/bin/codex",
                &[
                    "/usr/local/bin/codex",
                    "resume",
                    "--remote",
                    "unix:///run/user/1000/wakterm/codex-app-server.sock",
                    "-C",
                    "/code/wakterm",
                    thread_id,
                    "--dangerously-bypass-approvals-and-sandbox",
                ],
                2,
                vec![],
            )],
        );

        assert_eq!(
            remote_codex_tui(&process),
            Some(RemoteCodexTui {
                pid: 2,
                start_time: 2,
                endpoint: "unix:///run/user/1000/wakterm/codex-app-server.sock".to_string(),
                thread_id: thread_id.to_string(),
                tui_args: vec!["--dangerously-bypass-approvals-and-sandbox".to_string()],
            })
        );
    }

    fn remote_codex_tui_argument_cases() -> Vec<(&'static str, Vec<&'static str>)> {
        vec![
            ("codex --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549", vec![]),
            ("codex -a never -s danger-full-access --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549", vec!["-a", "never", "-s", "danger-full-access"]),
            ("codex resume -a never --remote=unix:///tmp/codex.sock -s danger-full-access 01a02767-c120-77b2-88a1-4e17c93a7549 -C /code/zola", vec!["-a", "never", "-s", "danger-full-access"]),
            ("codex resume 01a02767-c120-77b2-88a1-4e17c93a7549 --remote unix:///tmp/codex.sock --cd=/code/zola --ask-for-approval=never --sandbox=danger-full-access", vec!["-a", "never", "-s", "danger-full-access"]),
            ("codex -anever --remote unix:///tmp/codex.sock resume -sdanger-full-access -C/code/zola 01a02767-c120-77b2-88a1-4e17c93a7549", vec!["-a", "never", "-s", "danger-full-access"]),
            ("codex -m resume --remote unix:///tmp/codex.sock resume -a never 01a02767-c120-77b2-88a1-4e17c93a7549", vec!["-m", "resume", "-a", "never"]),
            ("codex resume --remote unix:///tmp/codex.sock -C /code/aipocalypse-public 01a02767-c120-77b2-88a1-4e17c93a7549 -a never -s danger-full-access -m gpt-daybreak-blue-latest -c 'model_reasoning_effort=\"xhigh\"'", vec!["-a", "never", "-s", "danger-full-access", "-m", "gpt-daybreak-blue-latest", "-c", "model_reasoning_effort=\"xhigh\""]),
            ("codex --remote unix:///tmp/codex.sock -C 00000000-0000-4000-8000-000000000001 resume --no-alt-screen -- 01a02767-c120-77b2-88a1-4e17c93a7549", vec!["--no-alt-screen"]),
            ("codex -a on-request -s workspace-write --remote unix:///tmp/codex.sock resume --ask-for-approval never 01a02767-c120-77b2-88a1-4e17c93a7549 --sandbox danger-full-access", vec!["-a", "never", "-s", "danger-full-access"]),
            ("codex --yolo --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549 -s read-only -a on-request", vec!["-s", "read-only", "-a", "on-request"]),
            ("codex -a never --remote unix:///tmp/codex.sock resume --approve-for-me 01a02767-c120-77b2-88a1-4e17c93a7549", vec!["--approve-for-me"]),
            ("codex --add-dir '/tmp/root dir' --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549 --add-dir '/tmp/another dir' --no-alt-screen", vec!["--add-dir", "/tmp/root dir", "--add-dir", "/tmp/another dir", "--no-alt-screen"]),
            ("codex --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549 --image a.png b.png --no-alt-screen", vec!["-i", "a.png", "-i", "b.png", "--no-alt-screen"]),
        ]
    }

    #[test]
    fn remote_codex_tui_captures_settings_across_argument_positions() {
        for (command, expected) in remote_codex_tui_argument_cases() {
            let argv = shell_words::split(command).unwrap();
            let argv: Vec<_> = argv.iter().map(String::as_str).collect();
            let process = proc_info("codex", "/usr/bin/codex", &argv, 2, vec![]);
            let parsed =
                remote_codex_tui(&process).unwrap_or_else(|| panic!("rejected {}", command));
            assert_eq!(
                parsed.thread_id, "01a02767-c120-77b2-88a1-4e17c93a7549",
                "{}",
                command
            );
            assert_eq!(parsed.endpoint, "unix:///tmp/codex.sock", "{}", command);
            assert_eq!(parsed.tui_args, expected, "{}", command);
        }
    }

    #[test]
    fn remote_codex_tui_rejects_ambiguous_identity_and_unsupported_settings() {
        for command in [
            "codex --remote unix:///tmp/codex.sock -m resume 01a02767-c120-77b2-88a1-4e17c93a7549",
            "codex --remote unix:///tmp/codex.sock resume -m 01a02767-c120-77b2-88a1-4e17c93a7549",
            "codex --remote unix:///tmp/codex.sock resume named-session --add-dir 01a02767-c120-77b2-88a1-4e17c93a7549",
            "codex --remote unix:///tmp/codex.sock resume --last 01a02767-c120-77b2-88a1-4e17c93a7549",
            "codex --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549 'do some work'",
            "codex --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549 --unknown value",
            "codex --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549 -a",
            "codex --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549 -é",
            "codex --remote unix:///tmp/codex.sock resume 01A02767-C120-77B2-88A1-4E17C93A7549",
            "codex --remote unix:///tmp/codex.sock -p custom resume 01a02767-c120-77b2-88a1-4e17c93a7549",
            "codex --approve-for-me --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549 -a never",
            "codex --remote unix:///tmp/codex.sock resume 01a02767-c120-77b2-88a1-4e17c93a7549 -c model_provider=other",
        ] {
            let argv = shell_words::split(command).unwrap();
            let argv: Vec<_> = argv.iter().map(String::as_str).collect();
            let process = proc_info("codex", "/usr/bin/codex", &argv, 2, vec![]);
            assert_eq!(remote_codex_tui(&process), None, "accepted {}", command);
        }
    }

    #[test]
    #[ignore = "requires the real Codex CLI on PATH; --help exits before connecting"]
    fn remote_codex_tui_argument_forms_match_real_codex_parser() {
        for (command, _) in remote_codex_tui_argument_cases() {
            let argv = shell_words::split(command).unwrap();
            let process = proc_info(
                "codex",
                "/usr/bin/codex",
                &argv.iter().map(String::as_str).collect::<Vec<_>>(),
                2,
                vec![],
            );
            let parsed = remote_codex_tui(&process).unwrap();
            let mut original: Vec<_> = argv.into_iter().skip(1).collect();
            // Insert help before the positional-only delimiter, if any.
            let help_index = original
                .iter()
                .position(|arg| arg == "--")
                .unwrap_or(original.len());
            original.insert(help_index, "--help".into());
            let mut replay = vec![
                "resume".into(),
                "--remote".into(),
                parsed.endpoint,
                parsed.thread_id,
            ];
            replay.extend(parsed.tui_args);
            replay.push("--help".into());
            for args in [original, replay] {
                let output = std::process::Command::new("codex")
                    .args(&args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}: {:?}: {}",
                    command,
                    args,
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(String::from_utf8_lossy(&output.stdout).contains("Usage:"));
            }
        }
    }

    #[test]
    fn remote_codex_tui_requires_managed_resume_shape_and_canonical_thread() {
        for argv in [
            vec!["codex", "resume", "01a02767-c120-77b2-88a1-4e17c93a7549"],
            vec![
                "codex",
                "resume",
                "--remote",
                "unix:///tmp/other.sock",
                "not-a-thread",
            ],
            vec![
                "codex",
                "resume",
                "--remote",
                "https://example.test/rpc",
                "01a02767-c120-77b2-88a1-4e17c93a7549",
            ],
        ] {
            let process = proc_info("codex", "/usr/bin/codex", &argv, 2, vec![]);
            assert_eq!(remote_codex_tui(&process), None, "accepted {argv:?}");
        }
    }

    #[test]
    fn codex_restore_recipe_quotes_process_arguments_without_evaluating_shell_text() {
        let process = proc_info(
            "codex",
            "/usr/local/bin/codex",
            &[
                "/usr/local/bin/codex",
                "--add-dir",
                "/tmp/a; $(touch /tmp/never-run)",
            ],
            1,
            vec![],
        );
        let command = native_restore_launch_command(&AgentHarness::Codex, &process).unwrap();

        assert_eq!(
            shell_words::split(&command).unwrap(),
            process.argv,
            "the normalized command must round-trip as data"
        );
    }

    #[test]
    fn codex_restore_recipe_rejects_auxiliary_code_mode_host() {
        let process = proc_info(
            "codex-code-mod",
            "/usr/local/bin/codex-code-mode-host",
            &["/usr/local/bin/codex-code-mode-host"],
            1,
            vec![],
        );

        assert_eq!(
            native_restore_launch_command(&AgentHarness::Codex, &process),
            None
        );
    }

    #[test]
    fn claude_restore_recipe_uses_expanded_process_argv_and_removes_session_selectors() {
        let process = proc_info(
            "zsh",
            "/usr/bin/zsh",
            &["zsh"],
            1,
            vec![proc_info(
                "claude",
                "/home/mihai/.local/bin/claude",
                &[
                    "/home/mihai/.local/bin/claude",
                    "--dangerously-skip-permissions",
                    "--add-dir",
                    "/home/mihai",
                    "--add-dir",
                    "/code",
                    "--add-dir",
                    ".git",
                    "--resume",
                    "00000000-0000-4000-8000-000000000002",
                    "--fork-session",
                ],
                2,
                vec![],
            )],
        );

        assert_eq!(
            native_restore_launch_command(&AgentHarness::Claude, &process).as_deref(),
            Some(
                "/home/mihai/.local/bin/claude --dangerously-skip-permissions --add-dir /home/mihai --add-dir /code --add-dir .git"
            )
        );
    }

    #[test]
    fn a_blank_argument_list_is_not_saved_as_a_launch_command() {
        // A Claude whose argument list read as one empty program name.
        let blank = proc_info("claude", "/home/mihai/.local/bin/claude", &[""], 2, vec![]);
        assert_eq!(
            native_restore_launch_command(&AgentHarness::Claude, &blank).as_deref(),
            Some("/home/mihai/.local/bin/claude")
        );
        // With no executable either, there is nothing to save.
        let unknown = proc_info("claude", "", &[""], 2, vec![]);
        assert_eq!(
            native_restore_launch_command(&AgentHarness::Claude, &unknown),
            None
        );
    }

    #[test]
    fn claude_restore_recipe_keeps_system_prompt_option_values() {
        let process = proc_info(
            "claude",
            "/home/mihai/.local/bin/claude",
            &[
                "claude",
                "--append-system-prompt-file",
                "/code/inquisition/prompt.md",
                "--system-prompt-snapshot",
                "on",
                "--resume",
                "00000000-0000-4000-8000-000000000002",
            ],
            2,
            vec![],
        );

        assert_eq!(
            native_restore_launch_command(&AgentHarness::Claude, &process).as_deref(),
            Some(
                "claude --append-system-prompt-file /code/inquisition/prompt.md --system-prompt-snapshot on"
            )
        );
    }

    #[test]
    fn agy_restore_recipe_uses_expanded_process_argv_and_removes_session_selectors() {
        let process = proc_info(
            "zsh",
            "/usr/bin/zsh",
            &["zsh"],
            1,
            vec![proc_info(
                "agy",
                "/home/mihai/.local/bin/agy",
                &[
                    "/home/mihai/.local/bin/agy",
                    "--dangerously-skip-permissions",
                    "--add-dir",
                    "/code",
                    "--continue",
                    "--conversation",
                    "00000000-0000-4000-8000-000000000001",
                    "--new-project",
                    "initial input",
                ],
                2,
                vec![],
            )],
        );

        assert_eq!(
            native_restore_launch_command(&AgentHarness::Agy, &process).as_deref(),
            Some("/home/mihai/.local/bin/agy --dangerously-skip-permissions --add-dir /code")
        );
    }

    #[test]
    fn treats_gemini_node_wrapper_as_compatible_foreground_process() {
        assert!(harness_process_is_compatible(
            &AgentHarness::Gemini,
            &AgentHarness::Unknown,
            Some("/home/mihai/.nvm/versions/node/v22.14.0/bin/node"),
        ));
        assert!(!harness_process_is_compatible(
            &AgentHarness::Codex,
            &AgentHarness::Unknown,
            Some("/home/mihai/.nvm/versions/node/v22.14.0/bin/node"),
        ));
    }

    #[test]
    fn derives_runtime_status_from_authoritative_turn_state_then_fallback_signals() {
        let metadata = AgentMetadata {
            agent_id: "id".to_string(),
            name: "alpha".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/tmp/alpha".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Starting);

        runtime.last_output_at = Some(Utc::now());
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Busy);

        runtime.last_output_at = Some(Utc::now() - Duration::minutes(5));
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Idle);

        runtime.turn_state = AgentTurnState::WaitingOnAgent;
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Busy);

        runtime.turn_state = AgentTurnState::WaitingOnUser;
        runtime.last_output_at = Some(Utc::now());
        runtime.terminal_progress = Progress::Indeterminate;
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Idle);

        runtime.turn_phase = Some("interrupted".to_string());
        runtime.last_turn_completed_at = Some(Utc::now() - Duration::minutes(5));
        runtime.last_input_at = Some(Utc::now());
        assert_eq!(
            derive_effective_turn_state(&runtime),
            AgentTurnState::WaitingOnUser
        );
        runtime.turn_phase = None;
        runtime.last_turn_completed_at = None;
        runtime.last_input_at = None;

        runtime.attention_reason = Some("approval-requested".to_string());
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Busy);
        runtime.attention_reason = None;

        runtime.terminal_progress = Progress::Error(1);
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Errored);

        runtime.terminal_progress = Progress::None;
        runtime.observer_error = Some("observer failed".to_string());
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Errored);

        runtime.observer_error = None;
        runtime.turn_phase = Some("failed".to_string());
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Errored);

        runtime.alive = false;
        assert_eq!(derive_runtime_status(&runtime), AgentStatus::Exited);
    }

    #[test]
    fn derives_attention_reason_from_runtime_state() {
        let metadata = AgentMetadata {
            agent_id: "id".to_string(),
            name: "alpha".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/tmp/alpha".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Codex;
        runtime.turn_phase = Some("aborted".to_string());
        assert_eq!(
            derive_attention_reason(&runtime).as_deref(),
            Some("turn-aborted")
        );

        runtime.turn_phase = None;
        runtime.observer_error = Some("bad parse".to_string());
        assert_eq!(
            derive_attention_reason(&runtime).as_deref(),
            Some("observer-error")
        );

        runtime.observer_error = None;
        runtime.terminal_progress = Progress::Error(1);
        assert_eq!(
            derive_attention_reason(&runtime).as_deref(),
            Some("terminal-error")
        );

        runtime.terminal_progress = Progress::None;
        runtime.alive = false;
        assert_eq!(derive_attention_reason(&runtime).as_deref(), Some("exited"));
    }

    #[test]
    fn pending_observer_detail_reports_gemini_project_without_chat_session() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let project_dir = temp.path().join("tmp").join("project-m");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(project_dir.join(".project_root"), "/tmp/project-m\n").unwrap();

        set_env_path("WAKTERM_AGENT_GEMINI_DIR", temp.path());
        let metadata = AgentMetadata {
            agent_id: "id".to_string(),
            name: "gemini".to_string(),
            launch_cmd: "gemini".to_string(),
            declared_cwd: "/tmp/project-m".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.harness = AgentHarness::Gemini;
        runtime.status = AgentStatus::Starting;
        runtime.observer_started_at = Some(Utc::now());

        let detail = pending_observer_detail(&metadata, &runtime);
        remove_env_var("WAKTERM_AGENT_GEMINI_DIR");

        assert_eq!(
            detail.as_deref(),
            Some("gemini project directory exists but no chat session file appeared yet")
        );
    }

    #[test]
    fn pending_observer_detail_stays_quiet_for_idle_plain_pty_agents() {
        let metadata = AgentMetadata {
            agent_id: "id".to_string(),
            name: "alpha".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/tmp/project-n".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let runtime = AgentRuntimeSnapshot::new(&metadata);

        assert_eq!(pending_observer_detail(&metadata, &runtime), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_sessions_under_the_home_a_harness_process_was_started_with() {
        let _env_lock = env_lock();
        for override_variable in [
            "WAKTERM_AGENT_CLAUDE_DIR",
            "WAKTERM_AGENT_CODEX_DIR",
            "WAKTERM_AGENT_GEMINI_DIR",
            "WAKTERM_AGENT_OPENCODE_DB",
            "WAKTERM_AGENT_DEVIN_DB",
        ] {
            remove_env_var(override_variable);
        }
        let temp = tempfile::tempdir().unwrap();
        let claude_home = temp.path().join("claude-b");
        let codex_home = temp.path().join("codex-b");
        let gemini_home = temp.path().join("gemini-b");
        let data_home = temp.path().join("data-b");
        // A second account's Claude Code wrote its transcript under its own
        // config directory.
        let cwd = "/tmp/project-second-account";
        let project_dir = claude_home.join("projects").join(cwd.replace('/', "-"));
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join("session.jsonl"),
            concat!(
                "{\"type\":\"user\",\"timestamp\":\"2026-03-17T12:00:00Z\"}\n",
                "{\"type\":\"assistant\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n"
            ),
        )
        .unwrap();
        let mut harness = std::process::Command::new("sleep")
            .arg("30")
            .env("CLAUDE_CONFIG_DIR", &claude_home)
            .env("CODEX_HOME", &codex_home)
            .env("GEMINI_CLI_HOME", &gemini_home)
            .env("XDG_DATA_HOME", &data_home)
            .spawn()
            .unwrap();
        let pid = Some(harness.id());
        // Spawning can return before the exec, while the process still has
        // this test's environment.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process_environment_value(pid, "CLAUDE_CONFIG_DIR")
            .flatten()
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the harness never showed its environment"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        let observed = observe_claude(cwd, pid, None, None, None).unwrap();
        let claude_root = claude_sessions_root_for(pid);
        let codex_root = codex_sessions_root_for(pid);
        let gemini = crate::harness::gemini::root_for(pid);
        let opencode = crate::harness::opencode::db_path(pid);
        let devin = crate::harness::devin::db_path_for(pid);
        harness.kill().unwrap();
        harness.wait().unwrap();

        assert_eq!(observed.unwrap().progress_summary.as_deref(), Some("done"));
        assert_eq!(claude_root, Some(claude_home.join("projects")));
        assert_eq!(codex_root, Some(codex_home.join("sessions")));
        // GEMINI_CLI_HOME stands in for the home that holds .gemini.
        assert_eq!(gemini, Some(gemini_home.join(".gemini")));
        assert_eq!(
            opencode,
            Some(data_home.join("opencode").join("opencode.db"))
        );
        // Devin keeps its data under XDG_DATA_HOME too.
        assert_eq!(
            devin,
            Some(data_home.join("devin").join("cli").join("sessions.db"))
        );
        // DEVIN_SESSIONS_DIR moves Devin's database; Devin ignores a
        // CHISEL_SESSION_DB set for itself.
        let devin_db_with = |variables: &[(&str, &Path)]| {
            let mut process = std::process::Command::new("sleep");
            process.arg("30");
            for (variable, value) in variables {
                process.env(variable, value);
            }
            let mut process = process.spawn().unwrap();
            let pid = Some(process.id());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while process_environment_value(pid, variables[0].0)
                .flatten()
                .is_none()
            {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let db = crate::harness::devin::db_path_for(pid);
            process.kill().unwrap();
            process.wait().unwrap();
            db
        };
        let sessions = temp.path().join("devin-sessions");
        let file = temp.path().join("chisel.db");
        assert_eq!(
            devin_db_with(&[
                ("DEVIN_SESSIONS_DIR", &sessions),
                ("XDG_DATA_HOME", &data_home)
            ]),
            Some(sessions.join("cli").join("sessions.db"))
        );
        assert_eq!(
            devin_db_with(&[
                ("CHISEL_SESSION_DB", &file),
                ("DEVIN_SESSIONS_DIR", &sessions)
            ]),
            Some(sessions.join("cli").join("sessions.db"))
        );
        // The database Devin's acp worker was started with is the one in use.
        let mut devin = std::process::Command::new("sh")
            .arg("-c")
            .arg(r#"CHISEL_SESSION_DB="$0" sh -c 'sleep 30; true' acp & wait"#)
            .arg(&file)
            .spawn()
            .unwrap();
        let pid = Some(devin.id());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut found = None;
        while std::time::Instant::now() < deadline {
            found = crate::harness::devin::db_path_for(pid);
            if found.as_deref() == Some(file.as_path()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = std::process::Command::new("pkill")
            .args(["-P", &devin.id().to_string()])
            .status();
        devin.kill().unwrap();
        devin.wait().unwrap();
        assert_eq!(found, Some(file));
        // A process without the variables uses the default homes.
        let own = Some(std::process::id());
        if std::env::var_os("CLAUDE_CONFIG_DIR").is_none() {
            assert_eq!(
                claude_sessions_root_for(own),
                home_dir().map(|home| home.join(".claude").join("projects"))
            );
        }
    }

    #[test]
    fn observes_latest_claude_session_summary() {
        let _env_lock = env_lock();
        let temp = tempfile::tempdir().unwrap();
        let cwd = "/tmp/project-a";
        let project_dir = temp.path().join(cwd.replace('/', "-"));
        fs::create_dir_all(&project_dir).unwrap();
        let session = project_dir.join("session.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"type\":\"user\",\"timestamp\":\"2026-03-17T12:00:00Z\"}\n",
                "{\"type\":\"assistant\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", temp.path());
        let observed = observe_claude(cwd, None, None, None, None)
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");

        assert_eq!(observed.progress_summary.as_deref(), Some("done"));
        assert_eq!(observed.harness_mode, None);
        assert_eq!(observed.turn_phase, None);
        assert_eq!(
            observed.session_path.as_deref(),
            Some(session.to_string_lossy().as_ref())
        );
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            observed.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 2).unwrap())
        );
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn a_new_window_session_without_a_transcript_is_owned() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("projects");
        let sessions = temp.path().join("sessions");
        let cwd = "/code/personal";
        let session = "24679b6a-bdbc-4fbe-90cf-dbee14c2ac5d";
        fs::create_dir_all(root.join(claude_project_dir_name(cwd))).unwrap();
        fs::create_dir_all(&sessions).unwrap();
        // Claude started a new session in this window and is idle at its
        // prompt; nothing has been sent to it, so it has no transcript.
        let window = sessions.join("100.json");
        fs::write(
            &window,
            serde_json::json!({"pid":100,"sessionId":session,"cwd":cwd,
                "kind":"interactive","status":"idle","statusUpdatedAt":1})
            .to_string(),
        )
        .unwrap();
        let ownership = || {
            claude_ownership_from_registry(&root, &sessions, &window, cwd, "claude", |_| Ok(true))
                .unwrap()
        };
        match ownership() {
            ClaudeOwnership::Owned(owned) => {
                assert_eq!(owned.current_id, session);
                assert!(!owned.transcript_written);
                assert_eq!(owned.status.unwrap().status, "idle");
            }
            _ => panic!("a started session without a transcript is not owned"),
        }
        // Once its first input is recorded, the transcript is read as usual.
        fs::write(
            root.join(claude_project_dir_name(cwd))
                .join(format!("{session}.jsonl")),
            format!("{{\"type\":\"user\",\"sessionId\":\"{session}\",\"entrypoint\":\"cli\"}}\n"),
        )
        .unwrap();
        assert!(matches!(ownership(), ClaudeOwnership::Owned(owned) if owned.transcript_written));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_window_that_parked_its_conversation_reports_the_jobs_status() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("projects");
        let sessions = temp.path().join("sessions");
        let cwd = "/code/transcribe";
        let job_session = "e92c11db-5f86-474e-82d5-5875abf8c83c";
        fs::create_dir_all(root.join(claude_project_dir_name(cwd))).unwrap();
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            root.join(claude_project_dir_name(cwd))
                .join(format!("{job_session}.jsonl")),
            format!("{{\"type\":\"mode\",\"sessionId\":\"{job_session}\"}}\n"),
        )
        .unwrap();
        // The window's record stays busy from the moment it parked the job.
        let window = sessions.join("100.json");
        fs::write(
            &window,
            serde_json::json!({"pid":100,"sessionId":"f80805a2-082a-42c3-8941-6ede6aaf651f",
                "cwd":cwd,"kind":"interactive","status":"busy","statusUpdatedAt":1,
                "messagingSocketPath":"/run/peer.sock","parkedJobId":"e92c11db"})
            .to_string(),
        )
        .unwrap();
        // The job runs in a live process: this one.
        let process = procinfo::LocalProcessInfo::with_root_pid(std::process::id()).unwrap();
        let write_job = |status: &str| {
            fs::write(
                sessions.join("200.json"),
                serde_json::json!({"pid":std::process::id(),"procStart":process.start_time.to_string(),
                    "sessionId":job_session,"cwd":cwd,"kind":"bg","jobId":"e92c11db",
                    "status":status,"statusUpdatedAt":2})
                .to_string(),
            )
            .unwrap();
        };
        let owned = || match claude_ownership_from_registry(
            &root,
            &sessions,
            &window,
            cwd,
            "claude",
            |_| Ok(true),
        )
        .unwrap()
        {
            ClaudeOwnership::Owned(owned) => owned,
            _ => panic!("the parked job's session is not resolved"),
        };

        write_job("idle");
        let session = owned();
        assert_eq!(session.current_id, job_session);
        let status = session.status.unwrap();
        assert_eq!(status.status, "idle");
        // The window's own messaging socket is still the window's.
        assert!(status.peer_messaging);
        write_job("busy");
        assert_eq!(owned().status.unwrap().status, "busy");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_finished_parked_job_does_not_hide_the_windows_newer_conversation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("projects");
        let sessions = temp.path().join("sessions");
        let cwd = "/code/polymarket";
        let window_session = "d5c7bba9-e9d3-4ee0-92ae-670fe32b2e1d";
        let job_session = "4351419c-15cf-4765-a342-ab4e7560c37d";
        let project = root.join(claude_project_dir_name(cwd));
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(temp.path().join("jobs").join("4351419c")).unwrap();
        fs::write(
            temp.path().join("jobs").join("4351419c").join("state.json"),
            serde_json::json!({"state":"done","sessionId":job_session}).to_string(),
        )
        .unwrap();
        let write_session = |id: &str, seconds: u64| {
            let path = project.join(format!("{id}.jsonl"));
            fs::write(
                &path,
                format!("{{\"type\":\"mode\",\"sessionId\":\"{id}\"}}\n"),
            )
            .unwrap();
            fs::File::open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
                .unwrap();
        };
        // The window still names the finished job, and no job process runs.
        let window = sessions.join("100.json");
        fs::write(
            &window,
            serde_json::json!({"pid":100,"sessionId":window_session,"cwd":cwd,
                "kind":"interactive","status":"idle","parkedJobId":"4351419c"})
            .to_string(),
        )
        .unwrap();
        let ownership = || {
            claude_ownership_from_registry(&root, &sessions, &window, cwd, "claude", |_| Ok(true))
                .unwrap()
        };

        write_session(job_session, 1_000);
        write_session(window_session, 2_000);
        match ownership() {
            ClaudeOwnership::Owned(owned) => {
                assert_eq!(owned.current_id, window_session);
                assert_eq!(owned.job_id, None);
                assert_eq!(owned.status.unwrap().status, "idle");
            }
            _ => panic!("the window's own conversation is not resolved"),
        }
        // A job whose session was written last may still hold the
        // conversation; it is reported unresolved as before.
        write_session(job_session, 3_000);
        assert!(matches!(ownership(), ClaudeOwnership::UnresolvedJob { .. }));
    }

    #[test]
    fn running_agy_turn_keeps_the_previous_turns_completion_time() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("transcript.jsonl");
        let step = |index: u64, kind: &str, at: &str, extra: serde_json::Value| {
            let mut record = serde_json::json!({"step_index":index,"type":kind,
                "status":"DONE","created_at":at});
            record
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            record.to_string() + "\n"
        };
        let finished = [
            step(
                1,
                "USER_INPUT",
                "2026-10-17T12:00:00Z",
                serde_json::json!({"content":"first"}),
            ),
            step(
                2,
                "PLANNER_RESPONSE",
                "2026-10-17T12:01:00Z",
                serde_json::json!({"content":"done"}),
            ),
        ]
        .concat();
        fs::write(&path, &finished).unwrap();
        let first_end = Utc.with_ymd_and_hms(2026, 10, 17, 12, 1, 0).unwrap();
        let done = crate::harness::agy::read_last_observation(&path).unwrap();
        assert!(matches!(done.turn_state, AgentTurnState::WaitingOnUser));
        assert_eq!(done.last_turn_completed_at, Some(first_end));

        // A new turn starts, after a system message, and is still running.
        fs::write(
            &path,
            finished
                + &step(
                    3,
                    "SYSTEM_MESSAGE",
                    "2026-10-17T12:02:00Z",
                    serde_json::json!({}),
                )
                + &step(
                    4,
                    "USER_INPUT",
                    "2026-10-17T12:03:00Z",
                    serde_json::json!({"content":"second"}),
                )
                + &step(5, "GENERIC", "2026-10-17T12:03:10Z", serde_json::json!({})),
        )
        .unwrap();
        let running = crate::harness::agy::read_last_observation(&path).unwrap();
        assert!(matches!(running.turn_state, AgentTurnState::WaitingOnAgent));
        assert_eq!(running.last_turn_completed_at, Some(first_end));
        assert_eq!(running.observed_turn.unwrap().completed_at, None);
    }

    #[test]
    fn claude_background_job_messages_reuse_the_pane_launch_flags() {
        let session = "bfe3a8cc-8d63-4b2e-b3a5-ec7a2593defa";
        assert_eq!(
            running_claude_job_message(
                "claude --dangerously-skip-permissions --add-dir /code \
                 --resume d7eba7e2-cc02-4819-b357-27b1140c6238",
                "bfe3a8cc",
                session,
            ),
            "This conversation runs as Claude background job bfe3a8cc, outside this pane, and \
             a mux restart will stop it. To move it into this pane, exit Claude, then run \
             `claude stop bfe3a8cc` and `claude --dangerously-skip-permissions --add-dir /code \
             --resume bfe3a8cc-8d63-4b2e-b3a5-ec7a2593defa`."
        );
        assert_eq!(
            dead_claude_job_message("claude attach bfe3a8cc", "bfe3a8cc", Some(session)),
            "Claude background job bfe3a8cc is not running. To continue the conversation in this \
             pane, run `claude --resume bfe3a8cc-8d63-4b2e-b3a5-ec7a2593defa` with your usual flags."
        );
    }

    #[test]
    fn restored_claude_observer_uses_the_exact_expected_session() {
        let _env_lock = env_lock();
        let temp = tempfile::tempdir().unwrap();
        let cwd = "/tmp/claude-restore";
        let project_dir = temp.path().join(cwd.replace('/', "-"));
        fs::create_dir_all(&project_dir).unwrap();
        let expected_id = "00000000-0000-4000-8000-000000000006";
        let other_id = "00000000-0000-4000-8000-000000000007";
        let expected = project_dir.join(format!("{expected_id}.jsonl"));
        let other = project_dir.join(format!("{other_id}.jsonl"));
        fs::write(
            &expected,
            format!(
                "{{\"type\":\"assistant\",\"sessionId\":\"{expected_id}\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"expected\"}}]}}}}\n"
            ),
        )
        .unwrap();
        fs::write(
            &other,
            format!(
                "{{\"type\":\"assistant\",\"sessionId\":\"{other_id}\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"newer\"}}]}}}}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", temp.path());
        let observed = observe_claude(cwd, None, None, Some(Utc::now()), Some(expected_id))
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");

        assert_eq!(
            observed.session_path.as_deref(),
            Some(expected.to_string_lossy().as_ref())
        );
        assert_eq!(observed.progress_summary.as_deref(), Some("expected"));
    }

    #[test]
    fn observes_latest_codex_session_summary() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-test.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/project-b\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"turn_context\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"collaboration_mode\":{\"mode\":\"plan\"}}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"final_answer\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"all good\"}]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:04Z\",\"payload\":{\"type\":\"task_complete\",\"last_agent_message\":\"all good\"}}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex("/tmp/project-b", None, None, None, None, None)
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(observed.progress_summary.as_deref(), Some("all good"));
        assert_eq!(observed.harness_mode.as_deref(), Some("plan"));
        assert_eq!(observed.turn_phase.as_deref(), Some("final_answer"));
        assert_eq!(
            observed.session_path.as_deref(),
            Some(session.to_string_lossy().as_ref())
        );
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            observed.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 4).unwrap())
        );
    }

    #[test]
    fn observes_stable_codex_turn_identity_and_full_final_message() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-turn.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"ordinal\":10,\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-2\"}}\n",
                "{\"ordinal\":11,\"type\":\"turn_context\",\"payload\":{\"turn_id\":\"turn-2\",\"collaboration_mode\":{\"mode\":\"default\"}}}\n",
                "{\"ordinal\":12,\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:01Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"do the work\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-2\"}}}\n",
                "{\"ordinal\":13,\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"working\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-2\"}}}\n",
                "{\"ordinal\":14,\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"complete final response\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-2\"}}}\n",
                "{\"ordinal\":15,\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:04Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-2\",\"last_agent_message\":\"complete final response\"}}\n"
            ),
        )
        .unwrap();

        let details = read_last_codex_observation(&session).unwrap();
        let turn = details.observed_turn.unwrap();

        assert_eq!(turn.provider_turn_id, "turn-2");
        assert_eq!(turn.outcome, AgentObservedTurnOutcome::Completed);
        assert_eq!(turn.started_cursor, Some(10));
        assert_eq!(turn.latest_cursor, Some(15));
        assert_eq!(
            turn.primary_user_message_sha256.as_deref(),
            Some(message_sha256("do the work").as_str())
        );
        assert_eq!(turn.user_message_count, 1);
        assert_eq!(
            turn.final_message.as_deref(),
            Some("complete final response")
        );
    }

    #[test]
    fn codex_turn_identity_ignores_injected_environment_context() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-context-injection.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"ordinal\":10,\"type\":\"event_msg\",\"timestamp\":\"2026-08-25T16:35:07.000Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-panetone\"}}\n",
                "{\"ordinal\":11,\"type\":\"response_item\",\"timestamp\":\"2026-08-25T16:35:07.067Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"<environment_context>\\n  <current_date>2026-08-25</current_date>\\n</environment_context>\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-panetone\"}}}\n",
                "{\"ordinal\":12,\"type\":\"response_item\",\"timestamp\":\"2026-08-25T16:35:07.103Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"[Panetone cross-agent message]\\nFix bznz\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-panetone\"}}}\n",
                "{\"ordinal\":13,\"type\":\"response_item\",\"timestamp\":\"2026-08-25T16:35:08Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"working\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-panetone\"}}}\n",
                "{\"ordinal\":14,\"type\":\"event_msg\",\"timestamp\":\"2026-08-25T16:35:09Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-panetone\",\"last_agent_message\":\"done\"}}\n"
            ),
        )
        .unwrap();

        let details = read_last_codex_observation(&session).unwrap();
        let turn = details.observed_turn.unwrap();

        assert_eq!(turn.provider_turn_id, "turn-panetone");
        assert_eq!(
            turn.primary_user_message_sha256.as_deref(),
            Some(message_sha256("[Panetone cross-agent message]\nFix bznz").as_str())
        );
        assert_eq!(turn.user_message_count, 1);
    }

    #[test]
    fn reads_codex_output_from_an_opaque_position_without_partial_records() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-output.jsonl");
        let baseline = "{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/tmp/output\"}}\n";
        let first = "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\" first \"},{\"type\":\"output_text\",\"text\":\"line two\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-1\"}}}\n";
        let partial = "{\"type\":\"response_item\",\"payload\":{";
        fs::write(&session, format!("{baseline}{first}{partial}")).unwrap();

        let baseline_offset = baseline.len() as u64;
        let (messages, next_offset, has_more) =
            read_codex_output_messages(&session, baseline_offset, 100).unwrap();

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, "first\nline two");
        assert_eq!(messages[0].turn_id.as_deref(), Some("turn-1"));
        assert_eq!(messages[0].start_offset, baseline_offset);
        assert_eq!(messages[0].end_offset, next_offset);
        assert_eq!(next_offset, (baseline.len() + first.len()) as u64);
        assert!(!has_more);
        assert_eq!(codex_complete_tail_offset(&session).unwrap(), next_offset);
    }

    #[test]
    fn limits_codex_output_without_changing_event_positions() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-output-limit.jsonl");
        let message = |text: &str| {
            format!(
                "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n"
            )
        };
        let first = message("one");
        let second = message("two");
        fs::write(&session, format!("{first}{second}")).unwrap();

        let (first_page, cursor, has_more) = read_codex_output_messages(&session, 0, 1).unwrap();
        let (second_page, final_cursor, final_has_more) =
            read_codex_output_messages(&session, cursor, 1).unwrap();

        assert_eq!(first_page[0].text, "one");
        assert_eq!(second_page[0].text, "two");
        assert_eq!(first_page[0].start_offset, 0);
        assert_eq!(second_page[0].start_offset, cursor);
        assert!(has_more);
        assert!(!final_has_more);
        assert_eq!(final_cursor, (first.len() + second.len()) as u64);
    }

    #[test]
    fn bounds_tool_only_codex_output_scans_before_the_next_assistant_message() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-output-tool-gap.jsonl");
        let tool = "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\"}}\n";
        let assistant = "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}}\n";
        fs::write(
            &session,
            format!(
                "{}{}",
                tool.repeat(MAX_CODEX_OUTPUT_RECORDS_PER_READ + 1),
                assistant
            ),
        )
        .unwrap();

        let (first_page, cursor, has_more) = read_codex_output_messages(&session, 0, 1).unwrap();
        let (second_page, _, _) = read_codex_output_messages(&session, cursor, 1).unwrap();

        assert!(first_page.is_empty());
        assert!(has_more);
        assert_eq!(
            cursor,
            (tool.len() * MAX_CODEX_OUTPUT_RECORDS_PER_READ) as u64
        );
        assert_eq!(second_page[0].text, "done");
    }

    #[test]
    fn rejects_a_codex_output_record_larger_than_the_byte_bound() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-output-oversized.jsonl");
        let oversized = format!(
            "{{\"value\":\"{}\"}}\n",
            "x".repeat(MAX_CODEX_OUTPUT_BYTES_PER_READ as usize)
        );
        fs::write(&session, oversized).unwrap();

        let error = read_codex_output_messages(&session, 0, 1).unwrap_err();

        assert!(error
            .to_string()
            .contains("exceeds the 1048576 byte read bound"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observe_codex_prefers_session_open_by_matching_process() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let configured_root = temp.path().join("standard-sessions");
        let alternate_root = temp.path().join("alternate-home").join("sessions");
        fs::create_dir_all(&configured_root).unwrap();
        fs::create_dir_all(&alternate_root).unwrap();
        let old = configured_root.join("rollout-old.jsonl");
        let live = alternate_root
            .join("rollout-2026-09-05T00-26-42-01a06fd1-992d-7c73-acdc-cbbcff7c3b7d.jsonl");
        fs::write(
            &old,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/process-owned\"}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"stale\"}]}}\n"
            ),
        )
        .unwrap();
        fs::write(
            &live,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"01a06fd1-992d-7c73-acdc-cbbcff7c3b7d\",\"cwd\":\"/tmp/process-owned\"}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"live\"}]}}\n"
            ),
        )
        .unwrap();
        let _open_live_session = fs::File::open(&live).unwrap();
        let process_id = std::process::id();
        let process = LocalProcessInfo::with_root_pid(process_id).unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", &configured_root);
        let observed = observe_codex(
            "/tmp/process-owned",
            Some(old.to_string_lossy().as_ref()),
            None,
            Some(process_id),
            Some(process.start_time),
            None,
        )
        .unwrap()
        .unwrap();
        let mismatched_incarnation = observe_codex(
            "/tmp/process-owned",
            Some(old.to_string_lossy().as_ref()),
            None,
            Some(process_id),
            Some(process.start_time + 1),
            None,
        )
        .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(
            observed.session_path.as_deref(),
            Some(live.to_string_lossy().as_ref())
        );
        assert_eq!(observed.progress_summary.as_deref(), Some("live"));
        assert!(mismatched_incarnation.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observe_codex_follows_the_thread_a_process_holding_no_rollout_reports() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("sessions");
        fs::create_dir_all(root.join("2026/12/13")).unwrap();
        let thread_id = "01a27244-7044-7823-86ef-6b09929cf664";
        let other = root.join(
            "2026/12/13/rollout-2026-12-13T20-50-00-01a27244-0000-7000-8000-000000000001.jsonl",
        );
        let reported = root.join(format!(
            "2026/12/13/rollout-2026-12-13T20-56-57-{thread_id}.jsonl"
        ));
        let rollout = |id: &str, text: &str| {
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/tmp/daemon-client\"}}}}\n\
                 {{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n"
            )
        };
        fs::write(&reported, rollout(thread_id, "reported")).unwrap();
        // A newer rollout in the same folder, which a folder scan would take.
        fs::write(
            &other,
            rollout("01a27244-0000-7000-8000-000000000001", "other"),
        )
        .unwrap();
        set_env_path("WAKTERM_AGENT_CODEX_DIR", &root);
        // This process holds neither rollout open, as a daemon's client.
        let process_id = std::process::id();
        let process = LocalProcessInfo::with_root_pid(process_id).unwrap();
        let observe = |expected: Option<&str>| {
            observe_codex(
                "/tmp/daemon-client",
                Some(other.to_string_lossy().as_ref()),
                None,
                Some(process_id),
                Some(process.start_time),
                expected,
            )
            .unwrap()
        };
        let followed = observe(Some(thread_id)).unwrap();
        let unreported = observe(None);
        let missing = observe(Some("01a27244-ffff-7000-8000-00000000ffff"));
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(
            followed.session_path.as_deref(),
            Some(reported.to_string_lossy().as_ref())
        );
        assert_eq!(followed.progress_summary.as_deref(), Some("reported"));
        // With no report, a confirmed process is never given a session from
        // its folder.
        assert!(unreported.is_none());
        assert!(missing.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observe_codex_binds_remote_tui_to_its_resumed_thread() {
        use std::os::unix::fs::PermissionsExt;

        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("sessions");
        fs::create_dir_all(root.join("2026/09/03")).unwrap();
        fs::create_dir_all(root.join("2026/09/30")).unwrap();
        let thread_id = "01a0695c-adf5-7210-b90e-20b194cb78e6";
        // The app-server holds this rollout open; the TUI process does not.
        let resumed = root.join(format!(
            "2026/09/03/rollout-2026-09-03T18-21-16-{thread_id}.jsonl"
        ));
        fs::write(
            &resumed,
            format!(
                concat!(
                    "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/tmp/remote-tui\"}}}}\n",
                    "{{\"timestamp\":\"2026-10-01T02:27:00.000Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"turn_id\":\"turn-1\"}}}}\n"
                ),
                thread_id
            ),
        )
        .unwrap();
        // A newer rollout in the same directory must not be chosen by recency.
        let other = root.join(
            "2026/09/30/rollout-2026-09-30T22-00-00-01a0f000-0000-7000-8000-000000000000.jsonl",
        );
        fs::write(
            &other,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"01a0f000-0000-7000-8000-000000000000\",\"cwd\":\"/tmp/remote-tui\"}}\n",
        )
        .unwrap();

        let tui = temp.path().join("codex");
        // A command after `sleep` keeps the shell from replacing itself with
        // `sleep`, which would drop the Codex arguments this test observes.
        fs::write(&tui, "#!/bin/sh\nsleep 60\nexit 0\n").unwrap();
        fs::set_permissions(&tui, fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = std::process::Command::new(&tui)
            .args([
                "--remote",
                "unix:///run/user/1000/wakterm/codex-tui-1-11.sock",
                "resume",
                thread_id,
                "--cd",
                "/tmp/remote-tui",
            ])
            .spawn()
            .unwrap();
        let pid = child.id();
        // Spawning can return while the kernel is still finishing the exec,
        // when the process already has its new name but no arguments yet.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !LocalProcessInfo::with_root_pid(pid)
            .is_some_and(|process| process.argv.iter().any(|arg| arg == thread_id))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the fake Codex TUI never showed its arguments"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let start_time = LocalProcessInfo::with_root_pid(pid).unwrap().start_time;
        // What the observer sees of the process, for a failure message.
        let seen_process = || {
            LocalProcessInfo::with_root_pid(pid).map(|process| {
                (
                    process.name.clone(),
                    process.argv.clone(),
                    process.start_time,
                    process
                        .children
                        .values()
                        .map(|child| (child.name.clone(), child.argv.clone()))
                        .collect::<Vec<_>>(),
                    remote_codex_tui(&process).map(|remote| remote.thread_id),
                )
            })
        };

        set_env_path("WAKTERM_AGENT_CODEX_DIR", &root);
        // Adoption primes the observer with the creation time as its cutoff,
        // and confirms the TUI process identity.
        let metadata = AgentMetadata {
            agent_id: "remote-codex".to_string(),
            name: "codex".to_string(),
            launch_cmd: format!(
                "codex --remote unix:///run/user/1000/wakterm/codex-tui-1-11.sock resume {thread_id} --cd /tmp/remote-tui"
            ),
            declared_cwd: "/tmp/remote-tui".to_string(),
            adopted_pid: Some(pid),
            adopted_start_time: Some(start_time),
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        prime_runtime_for_new_agent(&mut runtime, &metadata, Some("codex"));
        runtime.foreground_process_name = Some("codex".to_string());
        refresh_runtime_from_harness(&mut runtime, &metadata);
        let process_after_refresh = seen_process();
        let cutoff = runtime.observer_started_at.or(Some(metadata.created_at));
        let observed = observe_codex(
            "/tmp/remote-tui",
            None,
            cutoff,
            Some(pid),
            Some(start_time),
            None,
        );
        let other_expected = observe_codex(
            "/tmp/remote-tui",
            None,
            cutoff,
            Some(pid),
            Some(start_time),
            Some("01a0f000-0000-7000-8000-000000000000"),
        );
        let other_incarnation = observe_codex(
            "/tmp/remote-tui",
            None,
            cutoff,
            Some(pid),
            Some(start_time + 1),
            None,
        );
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");
        child.kill().unwrap();
        child.wait().unwrap();

        // Admission reports a running turn as busy rather than unavailable.
        assert_eq!(
            runtime.session_path.as_deref(),
            Some(resumed.to_string_lossy().as_ref()),
            "adopted start time {}; the process after the refresh: {:?}; observer error: {:?}",
            start_time,
            process_after_refresh,
            runtime.observer_error,
        );
        assert_eq!(runtime.transport, AgentTransport::ObservedPty);
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnAgent);
        assert_eq!(runtime.status, AgentStatus::Busy);

        let observed = observed.unwrap().unwrap();
        assert_eq!(
            observed.session_path.as_deref(),
            Some(resumed.to_string_lossy().as_ref())
        );
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnAgent);
        assert!(other_expected.unwrap().is_none());
        assert!(other_incarnation.unwrap().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observe_codex_prefers_expected_session_when_process_owns_multiple() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let expected = temp.path().join("rollout-expected.jsonl");
        let newer = temp.path().join("rollout-newer.jsonl");
        fs::write(
            &expected,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-expected\",\"cwd\":\"/tmp/process-owned\"}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"expected\"}]}}\n"
            ),
        )
        .unwrap();
        fs::write(
            &newer,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-other\",\"cwd\":\"/tmp/process-owned\"}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"other\"}]}}\n"
            ),
        )
        .unwrap();
        fs::File::open(&expected)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        fs::File::open(&newer)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(2))
            .unwrap();
        let _open_expected = fs::File::open(&expected).unwrap();
        let _open_newer = fs::File::open(&newer).unwrap();
        let process_id = std::process::id();
        let process = LocalProcessInfo::with_root_pid(process_id).unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex(
            "/tmp/process-owned",
            None,
            None,
            Some(process_id),
            Some(process.start_time),
            Some("session-expected"),
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(
            observed.session_path.as_deref(),
            Some(expected.to_string_lossy().as_ref())
        );
        assert_eq!(observed.progress_summary.as_deref(), Some("expected"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observe_codex_ignores_internal_auto_review_session_owned_by_process() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let primary = temp.path().join("rollout-primary.jsonl");
        let auto_review = temp.path().join("rollout-auto-review.jsonl");
        fs::write(
            &primary,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"session-primary\",\"id\":\"session-primary\",\"cwd\":\"/tmp/process-owned\",\"source\":\"cli\",\"thread_source\":\"user\"}}\n",
                "{\"ordinal\":1,\"type\":\"event_msg\",\"timestamp\":\"2026-09-02T17:46:30Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-primary\"}}\n",
                "{\"ordinal\":2,\"type\":\"response_item\",\"timestamp\":\"2026-09-02T17:46:35Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"visible progress\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-primary\"}}}\n"
            ),
        )
        .unwrap();
        fs::write(
            &auto_review,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"session-primary\",\"id\":\"session-review\",\"parent_thread_id\":\"session-primary\",\"cwd\":\"/tmp/process-owned\",\"source\":{\"subagent\":{\"other\":\"guardian\"}},\"thread_source\":\"guardian_review\"}}\n",
                "{\"ordinal\":1,\"type\":\"event_msg\",\"timestamp\":\"2026-09-02T17:46:37Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-review\"}}\n",
                "{\"ordinal\":2,\"type\":\"response_item\",\"timestamp\":\"2026-09-02T17:46:40Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"phase\":\"final_answer\",\"content\":[{\"type\":\"output_text\",\"text\":\"{\\\"outcome\\\":\\\"allow\\\"}\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-review\",\"content_item_kinds\":[\"unknown\"]}}}\n",
                "{\"ordinal\":3,\"type\":\"event_msg\",\"timestamp\":\"2026-09-02T17:46:40Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-review\",\"last_agent_message\":\"{\\\"outcome\\\":\\\"allow\\\"}\"}}\n"
            ),
        )
        .unwrap();
        fs::File::open(&primary)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        fs::File::open(&auto_review)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(2))
            .unwrap();
        let _open_primary = fs::File::open(&primary).unwrap();
        let _open_auto_review = fs::File::open(&auto_review).unwrap();
        let process_id = std::process::id();
        let process = LocalProcessInfo::with_root_pid(process_id).unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex(
            "/tmp/process-owned",
            Some(auto_review.to_string_lossy().as_ref()),
            None,
            Some(process_id),
            Some(process.start_time),
            Some("session-primary"),
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(
            observed.session_path.as_deref(),
            Some(primary.to_string_lossy().as_ref())
        );
        assert_eq!(
            observed.progress_summary.as_deref(),
            Some("visible progress")
        );
        assert_eq!(
            observed
                .observed_turn
                .as_ref()
                .map(|turn| turn.provider_turn_id.as_str()),
            Some("turn-primary")
        );
    }

    /// A process that locks a file as Codex locks a thread's writer lock and
    /// hides its open files as Codex does.
    #[cfg(target_os = "linux")]
    fn hidden_lock_holder(lock: &Path) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let file = fs::File::create(lock).unwrap();
        let mut command = std::process::Command::new("python3");
        command
            .args([
                "-c",
                "import ctypes, fcntl, sys, time\n\
                 fcntl.flock(0, fcntl.LOCK_EX)\n\
                 assert ctypes.CDLL(None).prctl(4, 0, 0, 0, 0) == 0\n\
                 print('ready', flush=True)\n\
                 time.sleep(60)",
            ])
            .stdin(file)
            .stdout(std::process::Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        child
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observe_codex_finds_the_session_of_a_process_that_hides_its_open_files() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let sessions = temp.path().join("sessions");
        let day = sessions.join("2026/12/28");
        let locks = temp.path().join("thread-writer-locks");
        fs::create_dir_all(&day).unwrap();
        fs::create_dir_all(&locks).unwrap();
        let rollout = |id: &str, text: &str| {
            let path = day.join(format!("rollout-2026-12-28T13-34-51-{id}.jsonl"));
            fs::write(
                &path,
                format!(
                    "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/tmp/hidden\"}}}}\n\
                     {{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n"
                ),
            )
            .unwrap();
            path
        };
        let own = "01a2bdef-1364-7150-af25-80c14930f667";
        let other = "01a2be12-7911-7723-9c45-c241d3467ec7";
        let own_rollout = rollout(own, "own");
        // A newer session of another Codex in the same folder, whose lock
        // file is there but held by another process.
        rollout(other, "other");
        let mut holder = hidden_lock_holder(&locks.join(format!("{own}.lock")));
        let mut other_holder = hidden_lock_holder(&locks.join(format!("{other}.lock")));
        set_env_path("WAKTERM_AGENT_CODEX_DIR", &sessions);
        let start_time = LocalProcessInfo::with_root_pid(holder.id())
            .unwrap()
            .start_time;
        let hidden = fs::read_dir(format!("/proc/{}/fd", holder.id())).is_err();
        let observe = |preferred: Option<&Path>, cwd: &str| {
            observe_codex(
                cwd,
                preferred.and_then(Path::to_str),
                None,
                Some(holder.id()),
                Some(start_time),
                None,
            )
            .unwrap()
            .and_then(|observed| observed.session_path)
        };
        let own_path = Some(own_rollout.to_string_lossy().into_owned());
        let found = observe(None, "/tmp/hidden");
        let kept = observe(Some(&own_rollout), "/tmp/hidden");
        let elsewhere = observe(None, "/tmp/elsewhere");
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");
        for child in [&mut holder, &mut other_holder] {
            child.kill().unwrap();
            child.wait().unwrap();
        }

        // Root may list any process's files, so nothing is hidden from it.
        if !hidden {
            return;
        }
        assert_eq!(found, own_path);
        assert_eq!(kept, own_path);
        assert_eq!(elsewhere, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_codex_with_its_own_home_is_found_there() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let default = temp.path().join("default/sessions");
        fs::create_dir_all(&default).unwrap();
        set_env_path("WAKTERM_AGENT_CODEX_DIR", &default);
        let thread = "01a2be67-0b71-7180-b5ba-64637b91588a";
        let mut found = vec![];
        // The working folder as the home, as `CODEX_HOME=/code/x codex` in
        // /code/x has it, and a home inside the working folder.
        for home in ["project", "other/.codex-local"] {
            let home = temp.path().join(home);
            let cwd = temp.path().join(if home.ends_with("project") {
                "project"
            } else {
                "other"
            });
            let cwd = cwd.to_str().unwrap().to_string();
            let day = home.join("sessions/2026/12/28");
            fs::create_dir_all(&day).unwrap();
            fs::create_dir_all(home.join("thread-writer-locks")).unwrap();
            let rollout = day.join(format!("rollout-2026-12-28T15-45-53-{thread}.jsonl"));
            fs::write(
                &rollout,
                format!(
                    "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{thread}\",\"cwd\":\"{cwd}\"}}}}\n"
                ),
            )
            .unwrap();
            let lock = home.join(format!("thread-writer-locks/{thread}.lock"));
            let mut holder = hidden_lock_holder(&lock);
            let pid = holder.id();
            let by_lock = |preferred| codex_rollouts_locked_by(pid, &cwd, preferred);
            let first = by_lock(None).unwrap();
            let again = by_lock(Some(rollout.as_path())).unwrap();
            holder.kill().unwrap();
            holder.wait().unwrap();
            let after = by_lock(None).unwrap();
            let kept = other_codex_home_of_thread(&cwd, thread);
            let watched = agent_observer_watch_roots(&AgentHarness::Codex, &cwd);
            assert!(watched.contains(&home.join("sessions")), "{watched:?}");
            found.push((first, again, after, kept, rollout, home));
        }
        let elsewhere = other_codex_home_of_thread("/", thread);
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");
        for (first, again, after, kept, rollout, home) in found {
            assert_eq!(first, [rollout.clone()]);
            assert_eq!(again, [rollout]);
            assert!(after.is_empty());
            assert_eq!(kept, Some(home));
        }
        assert_eq!(elsewhere, None);
    }

    #[test]
    fn a_message_holding_pastes_compares_equal_as_claude_records_it() {
        // As Claude Code 2.1.358 recorded a paste that held another.
        let sent = "Wakterm's mux server restarted.\n\n<pasted_content id=\"28f4\">\n\
                    [Panetone]\thi\n</pasted_content id=\"28f4\">";
        let recorded = "<pasted_content id=\"28f4\">\nWakterm's mux server restarted.\n\n\
                        <\\pasted_content id=\"28f4\">\n[Panetone]    hi\n\
                        <\\/pasted_content id=\"28f4\">\n</pasted_content id=\"28f4\">";
        assert_eq!(
            message_sha256(unwrap_claude_paste(recorded)),
            message_sha256(sent)
        );
        assert_ne!(
            message_sha256("<pasted_content"),
            message_sha256("pasted_content")
        );
        assert_eq!(comparable_message(r"<\b> C:\dir"), r"<\b> C:\dir");
    }

    #[test]
    fn a_backup_of_a_codex_home_is_not_resumed() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let default = temp.path().join("default/sessions");
        set_env_path("WAKTERM_AGENT_CODEX_DIR", &default);
        let thread = "01a2be67-0b71-7180-b5ba-64637b91588a";
        let now = std::time::SystemTime::now();
        let mut kept = vec![];
        // Whichever of them the folder lists first.
        for (cwd, used, backup) in [
            ("one", ".codex-home", ".codex-home.backup"),
            ("two", ".codex-home.backup", ".codex-home"),
        ] {
            let cwd = temp.path().join(cwd);
            for (home, age) in [(backup, 7200), (used, 0)] {
                let day = cwd.join(home).join("sessions/2026/12/28");
                fs::create_dir_all(&day).unwrap();
                let rollout = day.join(format!("rollout-2026-12-28T15-45-53-{thread}.jsonl"));
                fs::write(
                    &rollout,
                    format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{thread}\"}}}}\n"),
                )
                .unwrap();
                fs::File::options()
                    .write(true)
                    .open(&rollout)
                    .unwrap()
                    .set_modified(now - std::time::Duration::from_secs(age))
                    .unwrap();
            }
            kept.push((
                other_codex_home_of_thread(cwd.to_str().unwrap(), thread),
                cwd.join(used),
            ));
        }
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");
        for (found, used) in kept {
            assert_eq!(found, Some(used));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_locks_a_process_holds_for_writing_count() {
        let locks = "95: POSIX  ADVISORY  READ 3394810 103:04:53488906 128 128\n\
                     97: FLOCK  ADVISORY  WRITE 3394810 103:04:76818502 0 EOF\n\
                     98: FLOCK  ADVISORY  READ 3394810 103:04:11 0 EOF\n\
                     326: FLOCK  ADVISORY  WRITE 339481 103:04:12 0 EOF\n\
                     326: -> FLOCK  ADVISORY  WRITE 3394810 103:04:12 0 EOF\n";
        let held = write_locked_inodes(locks, 3394810);
        assert_eq!(held.into_iter().collect::<Vec<_>>(), [76818502]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observe_codex_finds_rollout_held_by_a_child_spawned_from_another_thread() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let rollout = temp.path().join("rollout-threaded.jsonl");
        fs::write(
            &rollout,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"session-threaded\",\"id\":\"session-threaded\",\"cwd\":\"/tmp/threaded-launcher\",\"source\":\"cli\",\"thread_source\":\"user\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-12T02:22:48Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-threaded\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-12T02:22:50Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-threaded\",\"last_agent_message\":\"Hi\"}}\n"
            ),
        )
        .unwrap();
        // Only the child holds the rollout open, and a thread other than
        // this process's main thread spawned it. The thread stays alive, as
        // the launcher's does; an exiting thread's children move to another.
        let held = fs::File::open(&rollout).unwrap();
        let (spawned_tx, spawned_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let spawner = std::thread::spawn(move || {
            let child = std::process::Command::new("sleep")
                .arg("60")
                .stdin(held)
                .spawn()
                .unwrap();
            spawned_tx.send(child).unwrap();
            let _ = done_rx.recv();
        });
        let mut child = spawned_rx.recv().unwrap();
        let process_id = std::process::id();
        let process = LocalProcessInfo::with_root_pid(process_id).unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex(
            "/tmp/threaded-launcher",
            Some(rollout.to_string_lossy().as_ref()),
            None,
            Some(process_id),
            Some(process.start_time),
            None,
        );
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");
        child.kill().unwrap();
        child.wait().unwrap();
        done_tx.send(()).unwrap();
        spawner.join().unwrap();

        let observed = observed.unwrap().unwrap();
        assert_eq!(
            observed.session_path.as_deref(),
            Some(rollout.to_string_lossy().as_ref())
        );
        assert!(matches!(observed.turn_state, AgentTurnState::WaitingOnUser));
    }

    #[test]
    fn codex_session_visibility_uses_provider_thread_provenance() {
        for thread_source in [
            "subagent",
            "guardian_review",
            "memory_consolidation",
            "ambient_memory",
        ] {
            assert!(!codex_session_record_is_user_visible(&serde_json::json!({
                "type": "session_meta",
                "payload": {
                    "source": "cli",
                    "thread_source": thread_source,
                }
            })));
        }
        assert!(!codex_session_record_is_user_visible(&serde_json::json!({
            "type": "session_meta",
            "payload": {"source": {"subagent": {"other": "grader"}}}
        })));
        assert!(codex_session_record_is_user_visible(&serde_json::json!({
            "type": "session_meta",
            "payload": {"source": "cli", "thread_source": "user"}
        })));
        assert!(codex_session_record_is_user_visible(&serde_json::json!({
            "type": "session_meta",
            "payload": {"source": "cli"}
        })));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observe_codex_follows_new_continuation_after_restore_handshake() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let restored = temp.path().join("rollout-restored.jsonl");
        let continuation = temp.path().join("rollout-continuation.jsonl");
        fs::write(
            &restored,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-restored\",\"cwd\":\"/tmp/process-owned\"}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"stale\"}]}}\n"
            ),
        )
        .unwrap();
        fs::write(
            &continuation,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-continuation\",\"cwd\":\"/tmp/process-owned\"}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"okay\"}]}}\n"
            ),
        )
        .unwrap();
        fs::File::open(&restored)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        fs::File::open(&continuation)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(2))
            .unwrap();
        let _open_restored_session = fs::File::open(&restored).unwrap();
        let _open_continuation_session = fs::File::open(&continuation).unwrap();
        let process_id = std::process::id();
        let process = LocalProcessInfo::with_root_pid(process_id).unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex(
            "/tmp/process-owned",
            Some(restored.to_string_lossy().as_ref()),
            None,
            Some(process_id),
            Some(process.start_time),
            None,
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(
            observed.session_path.as_deref(),
            Some(continuation.to_string_lossy().as_ref())
        );
        assert_eq!(observed.progress_summary.as_deref(), Some("okay"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observe_codex_settles_running_turn_left_behind_by_restart() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-interrupted-by-restart.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-restored\",\"cwd\":\"/tmp/process-owned\"}}\n",
                "{\"ordinal\":1,\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-1\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"ordinal\":2,\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:01Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"previous answer\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-1\"}}}\n",
                "{\"ordinal\":3,\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-1\",\"last_agent_message\":\"previous answer\"}}\n",
                "{\"ordinal\":4,\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:05:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-2\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"ordinal\":5,\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:05:01Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"interrupted request\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-2\"}}}\n"
            ),
        )
        .unwrap();
        fs::File::open(&session)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        let _open_session = fs::File::open(&session).unwrap();
        let process_id = std::process::id();
        let process = LocalProcessInfo::with_root_pid(process_id).unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex(
            "/tmp/process-owned",
            None,
            None,
            Some(process_id),
            Some(process.start_time),
            Some("session-restored"),
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(observed.turn_phase.as_deref(), Some("interrupted"));
        assert_eq!(
            observed.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 2).unwrap())
        );
        let turn = observed.observed_turn.unwrap();
        assert_eq!(turn.provider_turn_id, "turn-2");
        assert_eq!(turn.outcome, AgentObservedTurnOutcome::Aborted);
        assert!(turn.completed_at.is_some());
    }

    #[test]
    fn codex_restore_command_uses_the_persisted_session_id() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-resume.jsonl");
        fs::write(
            &session,
            "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"session-resume\",\"cwd\":\"/tmp/project\"}}\n",
        )
        .unwrap();

        assert_eq!(
            codex_session_id(&session).unwrap().as_deref(),
            Some("session-resume")
        );

        let command = native_resume_command(
            &AgentHarness::Codex,
            "codex -a never -s danger-full-access",
            "session-resume",
        )
        .unwrap();
        let argv = command
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            argv,
            vec![
                "codex",
                "-a",
                "never",
                "-s",
                "danger-full-access",
                "resume",
                "session-resume",
            ]
        );
    }

    #[test]
    fn claude_restore_command_uses_the_persisted_session_id() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("session.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"type\":\"file-history-snapshot\"}\n",
                "{\"type\":\"user\",\"sessionId\":\"00000000-0000-4000-8000-000000000003\"}\n"
            ),
        )
        .unwrap();

        assert_eq!(
            claude_session_id(&session).unwrap().as_deref(),
            Some("00000000-0000-4000-8000-000000000003")
        );

        let command = native_resume_command(
            &AgentHarness::Claude,
            "claude --dangerously-skip-permissions 'original prompt' --resume old --fork-session",
            "00000000-0000-4000-8000-000000000003",
        )
        .unwrap();
        let argv = command
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            argv,
            vec![
                "claude",
                "--dangerously-skip-permissions",
                "--resume",
                "00000000-0000-4000-8000-000000000003",
            ]
        );
    }

    #[test]
    fn agy_restore_command_uses_the_confirmed_conversation_id() {
        let conversation_id = "00000000-0000-4000-8000-000000000004";
        let transcript = Path::new("/tmp/antigravity-cli")
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");

        assert_eq!(
            restorable_session_id(&AgentHarness::Agy, &transcript)
                .unwrap()
                .as_deref(),
            Some(conversation_id)
        );

        let command = native_resume_command(
            &AgentHarness::Agy,
            "agy --dangerously-skip-permissions --conversation old --continue 'old input'",
            conversation_id,
        )
        .unwrap();
        let argv = command
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            argv,
            vec![
                "agy",
                "--dangerously-skip-permissions",
                "--conversation",
                conversation_id,
            ]
        );
    }

    #[test]
    fn observe_codex_finds_live_session_in_older_dated_directory() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now() - Duration::days(7);
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-live-old-dir.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"timestamp\":\"2026-03-20T14:04:41.302Z\",\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/tmp/project-live\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-27T12:00:03Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"still live\"}]}}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex("/tmp/project-live", None, None, None, None, None)
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(observed.progress_summary.as_deref(), Some("still live"));
        assert_eq!(
            observed.session_path.as_deref(),
            Some(session.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn describe_pending_codex_observer_checks_older_dated_live_session() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now() - Duration::days(7);
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-live-pending.jsonl");
        fs::write(
            &session,
            "{\"timestamp\":\"2026-03-20T14:04:41.302Z\",\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/tmp/project-live-pending\"}}\n",
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let detail = describe_pending_codex_observer("/tmp/project-live-pending", None, None)
            .unwrap()
            .unwrap();
        // An observer still waiting well after its process started points at
        // Codex's background daemon.
        let waited = describe_pending_codex_observer(
            "/tmp/project-live-pending",
            None,
            Some(Utc::now() - Duration::seconds(30)),
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(
            detail,
            "codex rollout session file exists but observer has not attached yet"
        );
        assert!(
            waited.contains("codex -c features.daemon_auto_start=false"),
            "{}",
            waited
        );
    }

    #[test]
    fn observe_codex_keeps_waiting_on_agent_during_commentary() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-commentary.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/project-f\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"turn_context\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"collaboration_mode\":{\"mode\":\"plan\"}}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"user_message\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"agent_message\",\"phase\":\"commentary\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"thinking\"}]}}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex("/tmp/project-f", None, None, None, None, None)
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(observed.progress_summary.as_deref(), Some("thinking"));
        assert_eq!(observed.harness_mode.as_deref(), Some("plan"));
        assert_eq!(observed.turn_phase.as_deref(), Some("commentary"));
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnAgent);
        assert_eq!(observed.last_turn_completed_at, None);
    }

    #[test]
    fn running_codex_turn_keeps_previous_completed_turn_timestamp() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-running-after-complete.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"ordinal\":1,\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-1\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"ordinal\":2,\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:01Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"first answer\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-1\"}}}\n",
                "{\"ordinal\":3,\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-1\",\"last_agent_message\":\"first answer\"}}\n",
                "{\"ordinal\":4,\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:05:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-2\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"ordinal\":5,\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:05:01Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"second request\"}],\"internal_chat_message_metadata_passthrough\":{\"turn_id\":\"turn-2\"}}}\n",
                "{\"ordinal\":6,\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:05:02Z\",\"payload\":{\"type\":\"agent_message\",\"turn_id\":\"turn-2\",\"phase\":\"commentary\"}}\n"
            ),
        )
        .unwrap();

        let observed = read_last_codex_observation(&session).unwrap();

        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnAgent);
        assert_eq!(
            observed.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 2).unwrap())
        );
        let turn = observed.observed_turn.unwrap();
        assert_eq!(turn.provider_turn_id, "turn-2");
        assert_eq!(turn.outcome, AgentObservedTurnOutcome::Running);
        assert_eq!(turn.completed_at, None);
    }

    #[test]
    fn waiting_on_agent_keeps_the_previous_assistant_completion_timestamp() {
        let previous_assistant = Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap();
        let current_user = Utc.with_ymd_and_hms(2026, 3, 17, 12, 5, 0).unwrap();

        assert_eq!(
            derive_turn_state(Some(current_user), Some(previous_assistant)),
            (AgentTurnState::WaitingOnAgent, Some(previous_assistant))
        );
    }

    #[test]
    fn observe_codex_marks_aborted_turn_as_waiting_on_user() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-aborted.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/project-g\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:01Z\",\"payload\":{\"type\":\"user_message\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"payload\":{\"type\":\"turn_aborted\"}}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex("/tmp/project-g", None, None, None, None, None)
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(observed.harness_mode.as_deref(), Some("default"));
        assert_eq!(observed.turn_phase.as_deref(), Some("aborted"));
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            observed.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 3).unwrap())
        );
    }

    #[test]
    fn read_last_codex_observation_preserves_forward_fallback_semantics() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("rollout-fallbacks.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/project-semantic\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:01Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"assistant summary wins\"}]}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"payload\":{\"type\":\"task_complete\",\"last_agent_message\":\"task-complete fallback loses\"}}\n"
            ),
        )
        .unwrap();

        let observed = read_last_codex_observation(&session).unwrap();

        assert_eq!(
            observed.progress_summary.as_deref(),
            Some("assistant summary wins")
        );
        assert_eq!(observed.harness_mode.as_deref(), Some("default"));
        assert_eq!(observed.turn_phase.as_deref(), Some("started"));
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            observed.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 3).unwrap())
        );
    }

    #[test]
    fn a_gemini_turn_runs_through_tool_calls_until_a_reply_without_them() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let cwd = "/tmp/project-g";
        let chats_dir = temp.path().join("tmp").join("project-g").join("chats");
        fs::create_dir_all(&chats_dir).unwrap();
        fs::write(
            temp.path().join("projects.json"),
            r#"{"projects":{"/tmp/project-g":"project-g"}}"#,
        )
        .unwrap();
        let session = chats_dir.join("session-2026-03-18.json");
        let write = |messages: &[&str]| {
            fs::write(
                &session,
                format!(
                    "{{\"lastUpdated\":\"2026-03-18T12:00:09Z\",\"messages\":[{}]}}",
                    messages.join(",")
                ),
            )
            .unwrap();
        };
        let observe = || {
            set_env_path("WAKTERM_AGENT_GEMINI_DIR", temp.path());
            let observed = crate::harness::gemini::observe(cwd, None, None, None)
                .unwrap()
                .unwrap();
            remove_env_var("WAKTERM_AGENT_GEMINI_DIR");
            observed
        };
        // The context Gemini injects when a session opens is not input.
        let context = r#"{"type":"user","timestamp":"2026-03-18T11:59:58Z","content":[{"text":"<session_context>\nThis is the Gemini CLI."}]}"#;
        write(&[context]);
        assert_ne!(observe().turn_state, AgentTurnState::WaitingOnAgent);
        let user = r#"{"type":"user","timestamp":"2026-03-18T12:00:00Z","content":[{"text":"run the tests"}]}"#;
        // A reply that calls a tool is a step: the turn goes on.
        let step = r#"{"type":"gemini","timestamp":"2026-03-18T12:00:03Z","content":"Running them","toolCalls":[{"name":"run_shell_command"}]}"#;
        write(&[context, user, step]);
        assert_eq!(observe().turn_state, AgentTurnState::WaitingOnAgent);
        // The tool's result, a user message of function responses, does not
        // start a turn of its own.
        let result = r#"{"type":"user","timestamp":"2026-03-18T12:00:07Z","content":[{"functionResponse":{"id":"run_shell_command"}}]}"#;
        write(&[context, user, step, result]);
        assert_eq!(observe().turn_state, AgentTurnState::WaitingOnAgent);

        // A reply without tool calls ends it.
        let reply =
            r#"{"type":"gemini","timestamp":"2026-03-18T12:00:09Z","content":"All tests pass"}"#;
        write(&[context, user, step, result, reply]);
        let done = observe();
        assert_eq!(done.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            done.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 18, 12, 0, 9).unwrap())
        );
        assert_eq!(done.progress_summary.as_deref(), Some("All tests pass"));
    }

    #[test]
    fn observes_latest_gemini_session_summary() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let cwd = "/tmp/project-i";
        let chats_dir = temp.path().join("tmp").join("project-i").join("chats");
        fs::create_dir_all(&chats_dir).unwrap();
        fs::write(
            temp.path().join("projects.json"),
            r#"{"projects":{"/tmp/project-i":"project-i"}}"#,
        )
        .unwrap();
        let session = chats_dir.join("session-2026-03-17.json");
        fs::write(
            &session,
            concat!(
                "{\"lastUpdated\":\"2026-03-17T12:00:03Z\",\"messages\":[",
                "{\"type\":\"user\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"content\":[{\"text\":\"hello\"}]},",
                "{\"type\":\"gemini\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"content\":\"all good\"}",
                "]}"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_GEMINI_DIR", temp.path());
        let observed = crate::harness::gemini::observe(cwd, None, None, None)
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_GEMINI_DIR");

        assert_eq!(observed.progress_summary.as_deref(), Some("all good"));
        assert_eq!(
            observed.session_path.as_deref(),
            Some(session.to_string_lossy().as_ref())
        );
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            observed.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 3).unwrap())
        );
        assert_eq!(
            observed.updated_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 3).unwrap())
        );
    }

    #[test]
    fn observes_current_gemini_jsonl_session_and_ignores_incomplete_tail() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let cwd = "/tmp/project-jsonl";
        let chats_dir = temp.path().join("tmp").join("project-jsonl").join("chats");
        fs::create_dir_all(&chats_dir).unwrap();
        fs::write(
            temp.path().join("projects.json"),
            r#"{"projects":{"/tmp/project-jsonl":"project-jsonl"}}"#,
        )
        .unwrap();
        let session = chats_dir.join("session-2026-08-17-current.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"sessionId\":\"current-session\",\"projectHash\":\"hash\",\"startTime\":\"2026-08-17T12:00:00Z\",\"lastUpdated\":\"2026-08-17T12:00:00Z\"}\n",
                "{\"id\":\"turn-1\",\"timestamp\":\"2026-08-17T12:00:01Z\",\"type\":\"user\",\"content\":[{\"text\":\"hello\"}]}\n",
                "{\"id\":\"response-1\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"type\":\"gemini\",\"content\":\"first value\"}\n",
                "{\"id\":\"response-1\",\"timestamp\":\"2026-08-17T12:00:02Z\",\"type\":\"gemini\",\"content\":\"current value ✓\",\"tokens\":{\"total\":10}}\n",
                "{\"$set\":{\"lastUpdated\":\"2026-08-17T12:00:03Z\"}}\n",
                "{\"id\":\"partial"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_GEMINI_DIR", temp.path());
        let observed = crate::harness::gemini::observe(cwd, None, None, None)
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_GEMINI_DIR");

        assert_eq!(
            observed.progress_summary.as_deref(),
            Some("current value ✓")
        );
        assert_eq!(
            observed.session_path.as_deref(),
            Some(session.to_string_lossy().as_ref())
        );
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            observed.updated_at,
            Some(Utc.with_ymd_and_hms(2026, 8, 17, 12, 0, 3).unwrap())
        );
    }

    #[test]
    fn preferred_legacy_gemini_session_follows_jsonl_migration() {
        let temp = TempDir::new().unwrap();
        let legacy = temp.path().join("session-migrated.json");
        let migrated = temp.path().join("session-migrated.jsonl");
        fs::write(&legacy, r#"{"sessionId":"migrated","messages":[]}"#).unwrap();
        fs::write(
            &migrated,
            concat!(
                "{\"sessionId\":\"migrated\",\"lastUpdated\":\"2026-08-17T12:00:00Z\"}\n",
                "{\"id\":\"turn\",\"timestamp\":\"2026-08-17T12:00:01Z\",\"type\":\"user\",\"content\":\"hello\"}\n"
            ),
        )
        .unwrap();

        assert_eq!(
            crate::harness::gemini::preferred_session_path(&legacy),
            migrated
        );
    }

    #[test]
    fn current_gemini_jsonl_rejects_an_oversized_complete_record() {
        let temp = TempDir::new().unwrap();
        let session = temp.path().join("session-oversized.jsonl");
        fs::write(
            &session,
            format!(
                "{{\"sessionId\":\"oversized\",\"padding\":\"{}\"}}\n",
                "x".repeat(4 * 1024 * 1024)
            ),
        )
        .unwrap();

        let error = crate::harness::gemini::read_conversation(&session).unwrap_err();
        assert!(error.to_string().contains("exceeds the 4194304-byte bound"));
    }

    #[test]
    fn observes_gemini_session_via_project_root_file_without_projects_registry() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let project_dir = temp.path().join("tmp").join("fallback-project");
        let chats_dir = project_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();
        fs::write(project_dir.join(".project_root"), "/tmp/project-e\n").unwrap();
        let session = chats_dir.join("session-2026-03-17.json");
        fs::write(
            &session,
            concat!(
                "{\"lastUpdated\":\"2026-03-17T12:00:03Z\",\"messages\":[",
                "{\"type\":\"user\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"content\":[{\"text\":\"hello\"}]},",
                "{\"type\":\"gemini\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"content\":\"fallback\"}",
                "]}"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_GEMINI_DIR", temp.path());
        let observed = crate::harness::gemini::observe("/tmp/project-e", None, None, None)
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_GEMINI_DIR");

        assert_eq!(observed.progress_summary.as_deref(), Some("fallback"));
        assert_eq!(
            observed.session_path.as_deref(),
            Some(session.to_string_lossy().as_ref())
        );
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
    }

    #[test]
    fn an_opencode_turn_runs_through_tool_steps_until_its_reply_stops() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("opencode.db");
        let connection = create_opencode_test_db(&db_path);
        connection
            .execute(
                "INSERT INTO session (id, directory, time_updated) VALUES (?1, ?2, ?3)",
                params!["session-1", "/tmp/project-k", 1_773_711_609_000_i64],
            )
            .unwrap();
        let message = |id: &str, at: i64, data: &str| {
            connection
                .execute(
                    "INSERT INTO message (id, session_id, time_created, data) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id, "session-1", at, data],
                )
                .unwrap();
        };
        set_env_path("WAKTERM_AGENT_OPENCODE_DB", &db_path);
        let observe = || {
            crate::harness::opencode::observe(
                &AgentHarness::Opencode,
                None,
                "/tmp/project-k",
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap()
        };

        message("u1", 1_773_711_600_000, r#"{"role":"user"}"#);
        // A tool step, and a reply still streaming, are newer than the input
        // but end nothing: the agent is still working.
        message(
            "a1",
            1_773_711_601_000,
            r#"{"role":"assistant","finish":"tool-calls","parentID":"u1"}"#,
        );
        message(
            "a2",
            1_773_711_602_000,
            r#"{"role":"assistant","parentID":"u1"}"#,
        );
        assert_eq!(observe().turn_state, AgentTurnState::WaitingOnAgent);

        // Its reply stopping ends the turn.
        connection
            .execute(
                "UPDATE message SET data = ?1 WHERE id = 'a2'",
                params![r#"{"role":"assistant","finish":"stop","parentID":"u1"}"#],
            )
            .unwrap();
        let done = observe();
        assert_eq!(done.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(done.turn_phase, None);

        // A provider failure ends the next turn without an answer.
        // While it runs, the latest completed turn is still the one before.
        message("u2", 1_773_711_603_000, r#"{"role":"user"}"#);
        let running = observe();
        assert_eq!(running.turn_state, AgentTurnState::WaitingOnAgent);
        assert!(done.last_turn_completed_at.is_some());
        assert_eq!(running.last_turn_completed_at, done.last_turn_completed_at);
        message(
            "a3",
            1_773_711_604_000,
            r#"{"role":"assistant","error":{"name":"APIError"},"parentID":"u2"}"#,
        );
        let failed = observe();
        assert_eq!(failed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(failed.turn_phase.as_deref(), Some("failed"));
        remove_env_var("WAKTERM_AGENT_OPENCODE_DB");
    }

    #[test]
    fn observes_latest_opencode_session_summary() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("opencode.db");
        let connection = create_opencode_test_db(&db_path);
        connection
            .execute(
                "INSERT INTO session (id, directory, time_updated) VALUES (?1, ?2, ?3)",
                params!["session-1", "/tmp/project-j", 1_773_711_603_000_i64],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
                params![
                    "message-user",
                    "session-1",
                    1_773_711_600_000_i64,
                    r#"{"role":"user"}"#
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    "part-user",
                    "message-user",
                    "session-1",
                    1_773_711_600_000_i64,
                    r#"{"type":"text","text":"hello"}"#
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
                params![
                    "message-assistant",
                    "session-1",
                    1_773_711_603_000_i64,
                    r#"{"role":"assistant","finish":"stop","parentID":"message-user"}"#
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    "part-assistant",
                    "message-assistant",
                    "session-1",
                    1_773_711_603_000_i64,
                    r#"{"type":"text","text":"all good"}"#
                ],
            )
            .unwrap();
        drop(connection);

        set_env_path("WAKTERM_AGENT_OPENCODE_DB", &db_path);
        let observed = crate::harness::opencode::observe(
            &AgentHarness::Opencode,
            None,
            "/tmp/project-j",
            None,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_OPENCODE_DB");

        assert_eq!(observed.progress_summary.as_deref(), Some("all good"));
        assert_eq!(observed.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(
            observed.last_turn_completed_at,
            Some(
                Utc.timestamp_millis_opt(1_773_711_603_000_i64)
                    .single()
                    .unwrap()
            )
        );
        let (session_db_path, session_id) =
            crate::harness::opencode::parse_session_path(observed.session_path.as_deref().unwrap())
                .unwrap();
        assert_eq!(session_db_path, db_path);
        assert_eq!(session_id, "session-1");
    }

    #[test]
    fn infers_the_harness_from_the_program_not_its_arguments() {
        for (command, harness) in [
            (
                "opencode -m anthropic/claude-opus-4",
                AgentHarness::Opencode,
            ),
            ("opencode -m openai/gpt-5-codex", AgentHarness::Opencode),
            (
                "opencode --model google/gemini-3-pro",
                AgentHarness::Opencode,
            ),
            ("codex --cd /code/claude-tools", AgentHarness::Codex),
            ("vim /code/claude-tools/notes", AgentHarness::Unknown),
            ("python codex_report.py", AgentHarness::Unknown),
            ("/home/u/.local/bin/claude --resume x", AgentHarness::Claude),
            ("env CLAUDE_CONFIG_DIR=/tmp/c claude", AgentHarness::Claude),
            ("FOO=1 codex", AgentHarness::Codex),
            (
                "node /usr/lib/node_modules/.bin/gemini --yolo",
                AgentHarness::Gemini,
            ),
            ("bun /home/u/.bun/bin/codex.js", AgentHarness::Codex),
            (r"C:\Users\u\.local\bin\claude.exe", AgentHarness::Claude),
        ] {
            assert_eq!(infer_harness(command, None), harness, "{command}");
        }
        assert_eq!(
            infer_harness("", Some("/usr/local/bin/opencode")),
            AgentHarness::Opencode
        );
        assert_eq!(infer_harness("", Some("node")), AgentHarness::Unknown);
    }

    #[test]
    fn detects_zcode_by_program_name_only() {
        assert_eq!(infer_harness("zcode", None), AgentHarness::Zcode);
        assert_eq!(
            infer_harness(
                "/home/u/.local/share/zcode-cli/versions/v/zcode.cjs --resume sess_x",
                None
            ),
            AgentHarness::Zcode
        );
        assert_eq!(infer_harness("", Some("zcode")), AgentHarness::Zcode);
        assert_eq!(
            infer_harness("codex --cd /code/zcode", None),
            AgentHarness::Codex
        );
        assert_eq!(
            infer_harness("vim /code/zcode/notes", None),
            AgentHarness::Unknown
        );
    }

    #[test]
    fn zcode_restore_resumes_the_exact_session_with_the_panes_options() {
        let session = "sess_64d771f3-373b-4147-9529-0f35c720bfc8";
        let command = native_resume_command(
            &AgentHarness::Zcode,
            "zcode --mode yolo --resume sess_00000000-0000-4000-8000-000000000001 -p 'do it' -c",
            session,
        )
        .unwrap();
        assert_eq!(
            command
                .get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["zcode", "--mode", "yolo", "--resume", session]
        );
        assert!(native_resume_command(&AgentHarness::Zcode, "zcode", "not-a-session").is_err());
        assert_eq!(
            opencode_resumed_session(&AgentHarness::Zcode, &format!("zcode --resume={session}")),
            Some(session.to_string())
        );
        assert_eq!(
            opencode_resumed_session(&AgentHarness::Zcode, "zcode"),
            None
        );
        let url = format!("opencode://session?db=/tmp/db.sqlite&id={session}");
        assert_eq!(
            restorable_session_id(&AgentHarness::Zcode, Path::new(&url)).unwrap(),
            Some(session.to_string())
        );
    }

    #[test]
    fn opencode_restore_resumes_the_exact_session_with_the_panes_options() {
        let session = "ses_e1594fef9ffeZYe9PCacTsyWBo";
        let argv = |launch_cmd: &str| {
            native_resume_command(&AgentHarness::Opencode, launch_cmd, session).map(|command| {
                command
                    .get_argv()
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            argv("opencode").unwrap(),
            ["opencode", "--session", session]
        );
        assert_eq!(
            argv(
                "opencode /code/sebastien -m openai/gpt-5 --agent build -c --fork \
                 -s ses_old --prompt 'do it' --auto"
            )
            .unwrap(),
            [
                "opencode",
                "/code/sebastien",
                "-m",
                "openai/gpt-5",
                "--agent",
                "build",
                "--auto",
                "--session",
                session
            ]
        );
        // An option's value is not its project, and a project named like a
        // command is still a project once one is given.
        assert_eq!(
            argv("opencode --agent run").unwrap(),
            ["opencode", "--agent", "run", "--session", session]
        );
        assert_eq!(
            argv("opencode . run").unwrap(),
            ["opencode", ".", "run", "--session", session]
        );
        // Its other commands are not its interactive interface.
        assert!(argv("opencode run hello").is_err());
        assert!(argv("opencode serve --port 4096").is_err());
        assert!(native_resume_command(&AgentHarness::Opencode, "opencode", "sess_x").is_err());

        assert_eq!(
            opencode_resumed_session(&AgentHarness::Opencode, &format!("opencode -s {session}")),
            Some(session.to_string())
        );
        assert_eq!(
            opencode_resumed_session(
                &AgentHarness::Opencode,
                &format!("opencode --session={session}")
            ),
            Some(session.to_string())
        );
        assert_eq!(
            opencode_resumed_session(&AgentHarness::Opencode, "opencode"),
            None
        );
        let url = format!("opencode://session?db=/tmp/opencode.db&id={session}");
        assert_eq!(
            restorable_session_id(&AgentHarness::Opencode, Path::new(&url)).unwrap(),
            Some(session.to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn qwen_and_pi_are_detected_as_they_run() {
        let node = |argv: &[&str], name: &str| LocalProcessInfo {
            pid: 7,
            ppid: 1,
            name: name.to_string(),
            executable: PathBuf::from("/usr/bin/node-22"),
            argv: argv.iter().map(|arg| arg.to_string()).collect(),
            cwd: PathBuf::from("/tmp"),
            status: procinfo::LocalProcessStatus::Run,
            start_time: 1,
            process_group: 7,
            controlling_tty: Some(1),
            children: Default::default(),
        };
        let detected = |process: &LocalProcessInfo| {
            let matched = detect_harness_process(Some(process), Some("node")).unwrap();
            (matched.harness, matched.launch_cmd)
        };
        let qwen = node(
            &["node", "/home/me/.local/bin/qwen", "--yolo"],
            "node-MainThread",
        );
        assert_eq!(
            detected(&qwen),
            (
                AgentHarness::Qwen,
                "node /home/me/.local/bin/qwen --yolo".to_string()
            )
        );
        // Under the shell that starts a restored agent.
        let shell = LocalProcessInfo {
            pid: 1,
            name: "wsh".to_string(),
            executable: PathBuf::from("/usr/bin/wsh"),
            argv: vec!["wsh".to_string()],
            children: [(7, qwen.clone())].into(),
            ..qwen.clone()
        };
        assert_eq!(detected(&shell).0, AgentHarness::Qwen);
        // Pi names its process, which blanks the rest of its command line.
        assert_eq!(
            detected(&node(&["pi", "", "", ""], "pi")),
            (AgentHarness::Pi, "pi".to_string())
        );
        assert_eq!(infer_harness("Qwen - wakterm", None), AgentHarness::Qwen);
        assert_eq!(infer_harness("\u{3c0} - wakterm", None), AgentHarness::Pi);
        assert_eq!(infer_harness("pip install pi", None), AgentHarness::Unknown);
    }

    #[test]
    fn grok_is_detected_and_resumed_by_exact_session() {
        assert_eq!(infer_harness("grok", None), AgentHarness::Grok);
        assert_eq!(infer_harness("", Some("grok")), AgentHarness::Grok);
        let session = "adaa129a-fc13-4d05-9e7c-69de4c12adb6";
        for launch_cmd in [
            "grok --model grok-4.7 --always-approve",
            "grok --model grok-4.7 -r a-title --always-approve 'fix the bug'",
            "grok --continue --model grok-4.7 -w --always-approve",
            "grok --model grok-4.7 --resume=other --always-approve -- fix it",
        ] {
            let command = native_resume_command(&AgentHarness::Grok, launch_cmd, session).unwrap();
            assert_eq!(
                command
                    .get_argv()
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                [
                    "grok",
                    "--model",
                    "grok-4.7",
                    "--always-approve",
                    "--resume",
                    session
                ],
                "{launch_cmd}"
            );
        }
        assert!(native_resume_command(&AgentHarness::Grok, "grok", "a title").is_err());
        let path = format!("/home/u/.grok/agent-host/sessions/{session}/session.sqlite");
        assert_eq!(
            restorable_session_id(&AgentHarness::Grok, Path::new(&path)).unwrap(),
            Some(session.to_string())
        );
    }

    #[test]
    fn observes_a_muse_turn_through_a_permission_wait_to_its_end() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let session = "01a1738a-c72f-7c81-909d-36e0e636494d";
        let dir = temp.path().join("sessions/2026/10/25").join(session);
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("session.jsonl");
        let index = rusqlite::Connection::open(temp.path().join("session-index.db")).unwrap();
        index
            .execute_batch(
                "create table sessions (session_id text primary key, session_log_path text, \
                 workspace_root text, created_at_us integer, updated_at_us integer)",
            )
            .unwrap();
        index
            .execute(
                "insert into sessions values (?1, ?2, '/code/demo', 1, 2)",
                rusqlite::params![session, log_path.to_string_lossy()],
            )
            .unwrap();
        set_env_path("WAKTERM_AGENT_MUSE_DIR", temp.path());
        let mut log = crate::harness::muse::fixture::Log {
            path: &log_path,
            at: 1_792_939_838_000_000,
        };
        log.input("r1", "Run the tests");
        let observe = || {
            crate::harness::muse::observe("/code/demo", None, None, None, None)
                .unwrap()
                .unwrap()
        };
        let running = observe();
        assert_eq!(running.turn_state, AgentTurnState::WaitingOnAgent);
        assert_eq!(
            running.session_path.as_deref(),
            Some(log_path.to_string_lossy().as_ref())
        );
        assert_eq!(
            running.observed_turn.unwrap().primary_user_message_sha256,
            Some(message_sha256("Run the tests"))
        );

        // A permission request blocks input until it is decided.
        log.approval("r1", "a1", false);
        let waiting = observe();
        assert_eq!(waiting.turn_state, AgentTurnState::WaitingOnUser);
        let mut runtime = AgentRuntimeSnapshot::new(&AgentMetadata {
            agent_id: "muse".to_string(),
            name: "muse".to_string(),
            launch_cmd: "muse".to_string(),
            declared_cwd: "/code/demo".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        });
        runtime.harness = AgentHarness::Muse;
        runtime.turn_state = waiting.turn_state.clone();
        runtime.turn_phase = waiting.turn_phase.clone();
        assert!(input_blocked_reason(&runtime).is_some());

        log.approval("r1", "a1", true);
        log.reply("r1", "All 12 pass.");
        log.end("r1", "completed");
        let done = observe();
        let exact = crate::harness::muse::observe("/elsewhere", None, None, None, Some(session))
            .unwrap()
            .unwrap();
        remove_env_var("WAKTERM_AGENT_MUSE_DIR");
        assert_eq!(done.turn_state, AgentTurnState::WaitingOnUser);
        let turn = done.observed_turn.unwrap();
        assert_eq!(turn.outcome, AgentObservedTurnOutcome::Completed);
        assert_eq!(turn.final_message.as_deref(), Some("All 12 pass."));
        // A session named by restore or `muse resume` is observed exactly.
        assert_eq!(exact.session_path, done.session_path);
        assert_eq!(infer_harness("muse", None), AgentHarness::Muse);
        assert_eq!(infer_harness("", Some("muse")), AgentHarness::Muse);
    }

    #[test]
    fn muse_restore_resumes_the_exact_session_with_the_panes_options() {
        let session = "01a1738a-c72f-7c81-909d-36e0e636494d";
        let argv = native_resume_command(
            &AgentHarness::Muse,
            "muse --model muse-spark-1.3 resume 01a1739f-bb34-77f0-9b2e-da90bb50ef93",
            session,
        )
        .unwrap()
        .get_argv()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
        assert_eq!(
            argv,
            ["muse", "--model", "muse-spark-1.3", "resume", session]
        );
        assert!(native_resume_command(&AgentHarness::Muse, "muse", "not-a-uuid").is_err());
        let path = format!("/x/sessions/2026/10/25/{session}/session.jsonl");
        assert_eq!(
            restorable_session_id(&AgentHarness::Muse, Path::new(&path)).unwrap(),
            Some(session.to_string())
        );
    }

    #[test]
    fn devin_restore_resumes_the_exact_session_with_the_panes_options() {
        let session = "almondine-continent";
        let argv = |launch_cmd: &str| {
            native_resume_command(&AgentHarness::Devin, launch_cmd, session)
                .unwrap()
                .get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            argv("devin --permission-mode smart -r scarce-plow --model opus --prompt-file x -- do it"),
            ["devin", "--permission-mode", "smart", "--model", "opus", "--resume", session]
        );
        // -r without an ID asks for a session; -c continues the newest.
        assert_eq!(
            argv("devin -c -r --sandbox"),
            ["devin", "--sandbox", "--resume", session]
        );
        assert!(native_resume_command(&AgentHarness::Devin, "devin", "Not A Session").is_err());
        let url = crate::harness::devin::session_url(Path::new("/tmp/sessions.db"), session);
        assert_eq!(
            restorable_session_id(&AgentHarness::Devin, Path::new(&url)).unwrap(),
            Some(session.to_string())
        );
    }

    #[test]
    fn gemini_restore_resumes_the_exact_session_with_the_panes_options() {
        let session = "7e93cfe3-8b06-44bd-a186-4dce833c7d15";
        let argv = |launch_cmd: &str| {
            native_resume_command(&AgentHarness::Gemini, launch_cmd, session)
                .unwrap()
                .get_argv()
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            argv("gemini --yolo -r latest -m gemini-3-pro -i 'fix it' --list-sessions"),
            [
                "gemini",
                "--yolo",
                "-m",
                "gemini-3-pro",
                "--resume",
                session
            ]
        );
        // Read from its process, Gemini runs under node.
        assert_eq!(
            argv("node /home/u/.local/bin/gemini --resume=3 --session-id=x --approval-mode auto_edit"),
            [
                "node",
                "/home/u/.local/bin/gemini",
                "--approval-mode",
                "auto_edit",
                "--resume",
                session
            ]
        );
        assert!(native_resume_command(&AgentHarness::Gemini, "gemini", "latest").is_err());

        let temp = tempfile::TempDir::new().unwrap();
        let jsonl = temp.path().join("session-2026-11-22T17-37-7e93cfe3.jsonl");
        fs::write(
            &jsonl,
            format!(
                "{}\n{}\n",
                serde_json::json!({"sessionId": session, "projectHash": "abc", "kind": "main"}),
                serde_json::json!({"id": "m", "type": "user", "content": "hi"})
            ),
        )
        .unwrap();
        let json = temp.path().join("session-2025-11-27T19-50-7e93cfe3.json");
        fs::write(
            &json,
            format!("{{\n  \"sessionId\": \"{session}\",\n  \"messages\": []\n}}"),
        )
        .unwrap();
        for path in [&jsonl, &json] {
            assert_eq!(
                restorable_session_id(&AgentHarness::Gemini, path).unwrap(),
                Some(session.to_string())
            );
        }
        let other = temp.path().join("notes.json");
        fs::write(&other, "{\"sessionId\": \"not-a-uuid\"}").unwrap();
        assert_eq!(
            restorable_session_id(&AgentHarness::Gemini, &other).unwrap(),
            None
        );
    }

    #[test]
    fn zcode_observes_the_resumed_session_over_a_newer_one() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("db.sqlite");
        let connection = create_opencode_test_db(&db_path);
        for (session, updated, text) in [
            (
                "sess_00000000-0000-4000-8000-00000000000a",
                1_000_i64,
                "resumed",
            ),
            (
                "sess_00000000-0000-4000-8000-00000000000b",
                2_000_i64,
                "newer",
            ),
        ] {
            connection
                .execute(
                    "INSERT INTO session (id, directory, time_updated) VALUES (?1, ?2, ?3)",
                    params![session, "/tmp/zcode-project", updated],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
                    params![format!("m-{session}"), session, updated, r#"{"role":"assistant"}"#],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        format!("p-{session}"),
                        format!("m-{session}"),
                        session,
                        updated,
                        format!(r#"{{"type":"text","text":"{text}"}}"#)
                    ],
                )
                .unwrap();
        }
        drop(connection);

        set_env_path("WAKTERM_AGENT_ZCODE_DB", &db_path);
        let by_directory = crate::harness::opencode::observe(
            &AgentHarness::Zcode,
            None,
            "/tmp/zcode-project",
            None,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let resumed = crate::harness::opencode::observe(
            &AgentHarness::Zcode,
            None,
            "/tmp/zcode-project",
            None,
            None,
            Some("sess_00000000-0000-4000-8000-00000000000a"),
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_ZCODE_DB");

        assert_eq!(by_directory.progress_summary.as_deref(), Some("newer"));
        assert_eq!(resumed.progress_summary.as_deref(), Some("resumed"));
        let (session_db, session_id) =
            crate::harness::opencode::parse_session_path(resumed.session_path.as_deref().unwrap())
                .unwrap();
        assert_eq!(session_db, db_path);
        assert_eq!(session_id, "sess_00000000-0000-4000-8000-00000000000a");
    }

    /// Runs against a copy of a real ZCode database, whose schema belongs to
    /// ZCode: WAKTERM_TEST_ZCODE_DB=~/.zcode/cli/db/db.sqlite.
    #[test]
    #[ignore = "requires WAKTERM_TEST_ZCODE_DB pointing to a real ZCode database"]
    fn zcode_real_database_observation() {
        let _env_lock = env_lock();
        let source = PathBuf::from(std::env::var_os("WAKTERM_TEST_ZCODE_DB").unwrap());
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("db.sqlite");
        // VACUUM INTO takes a consistent copy that includes the WAL.
        Connection::open_with_flags(&source, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .execute("VACUUM INTO ?1", params![db_path.to_string_lossy()])
            .unwrap();
        let (session, directory): (String, String) = Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT id, directory FROM session ORDER BY time_updated DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();

        set_env_path("WAKTERM_AGENT_ZCODE_DB", &db_path);
        let observed = crate::harness::opencode::observe(
            &AgentHarness::Zcode,
            None,
            &directory,
            None,
            None,
            Some(&session),
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_ZCODE_DB");

        let session_path = observed.session_path.unwrap();
        assert_eq!(
            restorable_session_id(&AgentHarness::Zcode, Path::new(&session_path)).unwrap(),
            Some(session.clone())
        );
        eprintln!(
            "session {session} in {directory}: {:?}, summary {:?}",
            observed.turn_state,
            observed
                .progress_summary
                .map(|text| text.chars().take(80).collect::<String>())
        );
    }

    #[test]
    fn refresh_runtime_observes_gemini_and_opencode_sessions() {
        let _env_lock = env_lock();

        let gemini_temp = TempDir::new().unwrap();
        let gemini_cwd = "/tmp/project-k";
        let gemini_chats = gemini_temp
            .path()
            .join("tmp")
            .join("project-k")
            .join("chats");
        fs::create_dir_all(&gemini_chats).unwrap();
        fs::write(
            gemini_temp.path().join("projects.json"),
            r#"{"projects":{"/tmp/project-k":"project-k"}}"#,
        )
        .unwrap();
        fs::write(
            gemini_chats.join("session-2026-03-17.json"),
            concat!(
                "{\"messages\":[",
                "{\"type\":\"user\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"content\":[{\"text\":\"hello\"}]},",
                "{\"type\":\"gemini\",\"timestamp\":\"2026-03-17T12:00:02Z\",\"content\":\"reply\"}",
                "]}"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_GEMINI_DIR", gemini_temp.path());
        let gemini_metadata = AgentMetadata {
            agent_id: "id-gemini".to_string(),
            name: "gemini".to_string(),
            launch_cmd: "gemini".to_string(),
            declared_cwd: gemini_cwd.to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut gemini_runtime = AgentRuntimeSnapshot::new(&gemini_metadata);
        gemini_runtime.foreground_process_name =
            Some("/home/mihai/.nvm/versions/node/v22.14.0/bin/node".to_string());
        refresh_runtime_from_harness(&mut gemini_runtime, &gemini_metadata);
        remove_env_var("WAKTERM_AGENT_GEMINI_DIR");

        assert_eq!(gemini_runtime.transport, AgentTransport::ObservedPty);
        assert_eq!(gemini_runtime.harness, AgentHarness::Gemini);
        assert_eq!(gemini_runtime.turn_state, AgentTurnState::WaitingOnUser);

        let opencode_temp = TempDir::new().unwrap();
        let opencode_db = opencode_temp.path().join("opencode.db");
        let connection = create_opencode_test_db(&opencode_db);
        connection
            .execute(
                "INSERT INTO session (id, directory, time_updated) VALUES (?1, ?2, ?3)",
                params!["session-2", "/tmp/project-l", 1_773_711_605_000_i64],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
                params![
                    "message-user-2",
                    "session-2",
                    1_773_711_600_000_i64,
                    r#"{"role":"user"}"#
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
                params![
                    "message-assistant-2",
                    "session-2",
                    1_773_711_605_000_i64,
                    r#"{"role":"assistant","finish":"stop","parentID":"message-user-2"}"#
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    "part-assistant-2",
                    "message-assistant-2",
                    "session-2",
                    1_773_711_605_000_i64,
                    r#"{"type":"text","text":"reply"}"#
                ],
            )
            .unwrap();
        drop(connection);

        set_env_path("WAKTERM_AGENT_OPENCODE_DB", &opencode_db);
        let opencode_metadata = AgentMetadata {
            agent_id: "id-opencode".to_string(),
            name: "opencode".to_string(),
            launch_cmd: "opencode".to_string(),
            declared_cwd: "/tmp/project-l".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut opencode_runtime = AgentRuntimeSnapshot::new(&opencode_metadata);
        opencode_runtime.foreground_process_name = Some("opencode".to_string());
        refresh_runtime_from_harness(&mut opencode_runtime, &opencode_metadata);
        remove_env_var("WAKTERM_AGENT_OPENCODE_DB");

        assert_eq!(opencode_runtime.transport, AgentTransport::ObservedPty);
        assert_eq!(opencode_runtime.harness, AgentHarness::Opencode);
        assert_eq!(opencode_runtime.turn_state, AgentTurnState::WaitingOnUser);
    }

    #[test]
    fn refresh_runtime_marks_waiting_on_agent_and_keeps_previous_turn_end() {
        let _env_lock = env_lock();
        let temp = tempfile::tempdir().unwrap();
        let cwd = "/tmp/project-c";
        let project_dir = temp.path().join(cwd.replace('/', "-"));
        fs::create_dir_all(&project_dir).unwrap();
        let session = project_dir.join("session.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"type\":\"assistant\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"first\"}]}}\n",
                "{\"type\":\"user\",\"timestamp\":\"2026-03-17T12:00:05Z\"}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CLAUDE_DIR", temp.path());
        let metadata = AgentMetadata {
            agent_id: "id".to_string(),
            name: "alpha".to_string(),
            launch_cmd: "claude".to_string(),
            declared_cwd: cwd.to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.foreground_process_name = Some("claude".to_string());
        refresh_runtime_from_harness(&mut runtime, &metadata);
        remove_env_var("WAKTERM_AGENT_CLAUDE_DIR");

        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnAgent);
        assert_eq!(
            runtime.last_turn_completed_at,
            Some(Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap())
        );
        assert_eq!(runtime.attention_reason, None);
        assert_eq!(runtime.transport, AgentTransport::ObservedPty);
    }

    #[test]
    fn refresh_runtime_does_not_bind_harness_session_before_process_matches() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-test.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/project-d\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"old\"}]}}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let metadata = AgentMetadata {
            agent_id: "id".to_string(),
            name: "delta".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/tmp/project-d".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.foreground_process_name = Some("zsh".to_string());
        runtime.observer_started_at = Some(Utc::now() - Duration::minutes(1));
        refresh_runtime_from_harness(&mut runtime, &metadata);
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(runtime.harness, AgentHarness::Codex);
        assert_eq!(runtime.transport, AgentTransport::PlainPty);
        assert_eq!(runtime.session_path, None);
        assert_eq!(runtime.harness_mode, None);
        assert_eq!(runtime.turn_phase, None);
        assert_eq!(runtime.attention_reason, None);
        assert_eq!(runtime.turn_state, AgentTurnState::Unknown);
    }

    #[test]
    fn prime_runtime_for_new_agent_gates_stale_sessions_for_matching_harnesses() {
        let metadata = AgentMetadata {
            agent_id: "id".to_string(),
            name: "delta".to_string(),
            launch_cmd: "claude".to_string(),
            declared_cwd: "/tmp/project-d".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.foreground_process_name = Some("claude".to_string());
        runtime.session_path = Some("/tmp/stale.jsonl".to_string());
        runtime.progress_summary = Some("stale".to_string());

        prime_runtime_for_new_agent(&mut runtime, &metadata, Some("claude"));

        assert_eq!(runtime.observer_started_at, Some(metadata.created_at));
        assert_eq!(runtime.session_path, None);
        assert_eq!(runtime.progress_summary, None);
        assert_eq!(runtime.turn_state, AgentTurnState::Unknown);
    }

    #[test]
    fn prime_runtime_for_new_agent_preserves_existing_activity_for_adopted_panes() {
        let metadata = AgentMetadata {
            agent_id: "id".to_string(),
            name: "delta".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/tmp/project-d".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc.with_ymd_and_hms(2026, 3, 17, 12, 0, 0).unwrap(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.foreground_process_name = Some("codex".to_string());
        runtime.last_output_at = Some(Utc.with_ymd_and_hms(2026, 3, 17, 11, 55, 0).unwrap());

        prime_runtime_for_new_agent(&mut runtime, &metadata, Some("codex"));

        assert_eq!(runtime.observer_started_at, None);
        assert_eq!(runtime.session_path, None);
        assert_eq!(runtime.progress_summary, None);
        assert_eq!(runtime.turn_state, AgentTurnState::Unknown);
    }

    #[test]
    fn refresh_runtime_marks_aborted_codex_turn_as_attention() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("rollout-aborted-runtime.jsonl");
        fs::write(
            &session,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/project-h\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:00Z\",\"payload\":{\"type\":\"task_started\",\"collaboration_mode_kind\":\"default\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:01Z\",\"payload\":{\"type\":\"user_message\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"payload\":{\"type\":\"turn_aborted\"}}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let metadata = AgentMetadata {
            agent_id: "id".to_string(),
            name: "hotel".to_string(),
            launch_cmd: "codex".to_string(),
            declared_cwd: "/tmp/project-h".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: Utc::now(),
            repo_root: None,
            worktree: None,
            branch: None,
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };
        let mut runtime = AgentRuntimeSnapshot::new(&metadata);
        runtime.foreground_process_name = Some("codex".to_string());
        runtime.last_output_at = Some(Utc::now());
        runtime.terminal_progress = Progress::Indeterminate;
        refresh_runtime_from_harness(&mut runtime, &metadata);
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(runtime.turn_phase.as_deref(), Some("aborted"));
        assert_eq!(runtime.turn_state, AgentTurnState::WaitingOnUser);
        assert_eq!(runtime.status, AgentStatus::Idle);
        assert_eq!(runtime.attention_reason.as_deref(), Some("turn-aborted"));
    }

    #[test]
    fn observe_codex_prefers_bound_session_over_newer_same_cwd_session() {
        let _env_lock = env_lock();
        let temp = TempDir::new().unwrap();
        let day = Utc::now();
        let dir = temp
            .path()
            .join(format!("{:04}", day.year_ce().1))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        fs::create_dir_all(&dir).unwrap();
        let older = dir.join("rollout-older.jsonl");
        fs::write(
            &older,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/project-e\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:03Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"older\"}]}}\n"
            ),
        )
        .unwrap();
        let newer = dir.join("rollout-newer.jsonl");
        fs::write(
            &newer,
            concat!(
                "{\"payload\":{\"cwd\":\"/tmp/project-e\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-03-17T12:00:04Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"newer\"}]}}\n"
            ),
        )
        .unwrap();

        set_env_path("WAKTERM_AGENT_CODEX_DIR", temp.path());
        let observed = observe_codex(
            "/tmp/project-e",
            Some(older.to_string_lossy().as_ref()),
            None,
            None,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        remove_env_var("WAKTERM_AGENT_CODEX_DIR");

        assert_eq!(observed.progress_summary.as_deref(), Some("older"));
        assert_eq!(observed.harness_mode, None);
        assert_eq!(observed.turn_phase, None);
        assert_eq!(
            observed.session_path.as_deref(),
            Some(older.to_string_lossy().as_ref())
        );
    }
}
