# Agent Harness Lifecycle and Supervised Backend Direction

## Status

Wakterm supports agent harnesses as terminal processes running in PTY panes. It detects supported harnesses (Agy, Claude, Codex, Devin, endchat, Gemini, Grok, Muse, OpenCode, Pi, Qwen Code, ZCode), observes provider session state, and automatically adopts confirmed sessions into its persistent agent registry.

Restorable Claude and Codex sessions are restored automatically across
multiplexer restart and system reboot in their declared working directory,
resuming the exact confirmed provider session. On Linux, confirmed Agy
conversations have the same restoration guarantee. Agy and Claude resume
through their native TUIs. Codex first resumes through the current shared
app-server and uses an exact native fallback if that fails. If a restart
interrupts an active turn, Wakterm restores the session but does not guarantee
that the in-flight turn continues.

Agent API v1 provides versioned capability negotiation, catalog queries, authoritative prompt admission, durable event streams, and return request tracking. Structured supervisor backends that preserve the provider native TUI remain the long-term direction. Wakterm-rendered agent presentation is not the normal product direction. This document defines the lifecycle boundaries and guarantees.

## Lifecycle states

The lifecycle uses distinct states because each one has stronger evidence and
stronger guarantees than the previous one.

| State | Meaning | Durable |
| --- | --- | --- |
| Detected | Runtime evidence suggests that a supported harness is running in a pane | No |
| Confirmed | The process is matched to a concrete provider session reference | No |
| Adopted | Wakterm persistently associates an agent identity with the pane and confirmed harness | Yes |
| Restorable | Wakterm has a verified recipe for starting the harness and resuming that exact provider session | Yes |
| App-server TUI | The mux owns a structured provider connection while the pane renders the provider's native TUI | Yes |
| Wakterm-rendered | Wakterm owns a headless backend connection and renders its own agent presentation | Yes, but not a normal launch target |

These states are not aliases:

- Detection does not authorize persistence.
- Adoption does not prove that a session can be resumed.
- Restoration of a native TUI does not make the session structurally supervised.
- An app-server TUI is supervised without making Wakterm responsible for the
  provider's presentation or approval UI.
- A Wakterm-rendered backend is not a substitute for a provider's native TUI.

The public `origin` reports `detected` for unregistered discovery, `adopted` for
a registered PTY owned by its native process, and `managed` when the mux owns
the structured transport. `Restorable` remains a lifecycle capability rather
than an origin. `App-server TUI` is represented by the `CodexAppServerTui`
transport and therefore reports the `managed` origin.

## Codex app-server TUI transport

`wakterm agent launch codex` starts or resumes an exact Codex thread through one
mux-owned app-server on a private Unix socket. The mux keeps one initialized
protocol connection, routes lifecycle events by exact thread ID, and persists
the distinct Codex thread ID and session ID. Each pane runs `codex resume`
against that socket, so input, rendering, approvals, and native interaction
remain Codex TUI responsibilities.

When a managed TUI uses `/resume`, `/fork`, or another provider operation that replaces its active thread, Wakterm follows the successful transition from that exact TUI connection and rebinds the same pane and stable agent ID to the returned thread and session. Passive assistant output therefore continues under the pane's current effective-title route. The provider thread and derived incarnation remain exact provenance and change at the transition, so admission and return-final callers must use a fresh catalog incarnation.

Ephemeral provider threads used for hidden work such as title generation do not replace the pane's active thread, restoration identity, lifecycle state, or passive output source.

Turn-scoped notifications update live state only for the current running provider turn. Late items, including subagent completion attributed to a finished parent turn, remain eligible for durable event recording without reopening that turn or changing a newer turn's state. A `turn/started` notification for a different provider turn starts live work normally.

The native TUI receives the pane's declared working directory explicitly. Its session picker therefore starts with the same working-directory filter as a normal Codex TUI, even though multiple panes share one app-server.

When invoked inside a Wakterm pane, the command runs the native TUI in that
current pane and returns to its shell when Codex exits. `--new-tab` explicitly
creates a separate tab instead. Invocations outside Wakterm must use
`--new-tab`, because there is no current Wakterm PTY to own the TUI.

This transport intentionally keeps the native provider UI. A Codex TUI already connected to the mux-owned app-server can be promoted explicitly with `wakterm agent promote-codex`. Promotion requires an adopted pane and an exact thread UUID, verifies that the live process uses that thread and the current mux-owned socket, attaches the mux protocol client to the same thread, then verifies that the process did not change before persisting managed metadata. Other manually launched Codex processes remain on the observed-PTY path while they are live. A manually launched remote TUI is observed through the rollout of the thread named by its `resume` argument, because its app-server, not the TUI process, holds that rollout open. The shared process has one executable, version, `CODEX_HOME`, authentication identity, environment policy, feature set, and remote Code Mode host. Launches that need a different process-wide configuration must use a different mux or the observed-PTY path.

Wakterm binds managed metadata to the native remote TUI frontend after it starts. Suspending that process with `Ctrl-Z` preserves the binding and `fg` resumes the same frontend. Disconnecting or exiting the frontend and returning to the shell removes the managed binding. If a normal Codex TUI is then launched in the same pane, Wakterm detects and adopts its provider session through the observed-PTY path. Renaming the tab does not affect this lifecycle.

Automatic restoration is a new-process boundary. Wakterm optimistically
resumes every restorable Codex thread through the current shared app-server,
even when the previous process was adopted from an observed PTY or used an
older Codex version. The returned thread identity must exactly match the saved
thread. Saved approval and sandbox arguments are applied when the app-server
first starts or resumes the thread, before the native TUI attaches. If managed
resume fails, Wakterm uses the exact native resume recipe; neither path may
create a replacement session.

Managed Codex restoration also recovers the newest completed-turn timestamp in the resume exchange, so the agent list's `LAST TURN` column remains available after restart. A thread with no completed turn reports `-`.

## Detection and confirmed adoption

Detection may use process trees, foreground process information, terminal
titles, and provider-specific observer data. Process names and terminal titles
are useful discovery evidence but are too weak to persist by themselves.

Confirmed adoption requires a provider session reference discovered by the
observer. Depending on the provider, that reference may currently be a session
file, a database plus session ID, or another provider-owned record.

An agy creates its conversation, and the presence lock that confirms it, only with its first input, so an agy started by hand has no session reference while it waits for that input. With automatic adoption on, a pane whose agy process has run for 10 seconds with agy's empty, idle input box on screen is adopted with no session, as a restored agent that never started one is: it records no session identity, a restore starts it again with its launch command, and its conversation is confirmed through its lock once the first input creates it. A Qwen Code or Pi, which writes its session's file with its first message, is adopted the same way after 10 seconds with its input box empty, once it reports to the terminal that it is idle. Claude records each process's session in its `sessions` folder once its startup prompts are answered. A known Claude process without such a record is given no session, never the project's newest transcript, which may belong to another Claude in the same folder; one that lost its record, as when its disk was full as it started, is adopted the same way after 10 seconds with Claude's empty input box on screen. Such a Claude, past its startup prompts with no record, never writes one, so its agent carries an observer error saying Wakterm cannot follow or restore its conversation: messages to it are refused with that reason, and a restore shows it as not restored instead of starting it again with its launch command, which would replace its conversation without saying so.

A provider session is followed by one agent. A registered agent whose process shows a session another live registered agent already follows, as a second process resuming it or a manual adoption matched to it, keeps no session and carries an observer error naming that agent, which keeps it. A save keeps one restore intent per session, the one whose own process was seen holding it, and a restore that reads one session named by two agents, from a file written before saves did, restores neither and shows each pane that its agent was not restored. A session that the agent's own process created after it started is read from its first record when first followed, so that input's `input_accepted` is recorded and a prompt admitted to a fresh agy is confirmed.

On Linux, direct Codex confirmation accepts a user-visible rollout held open by the exact foreground process incarnation or one of its descendants after verifying that the rollout declares the pane working directory. This process-owned path works across nonstandard `CODEX_HOME` locations without scanning those locations. Codex builds that mark themselves as not dumpable hide their open files, and their environment, from other processes. For such a process the rollout is that of the thread whose lock file in `thread-writer-locks`, in the Codex home, the process holds according to `/proc/locks`; the Codex home is the first in which it holds such a lock: the default one, the pane's working directory, or a `.codex*` folder in that directory or in the user's home. Wakterm cannot follow such a process with a home elsewhere. A restore resumes a thread from a home other than the default with `CODEX_HOME` set to it, outside the shared app-server. Directory scanning remains a fallback within the configured Codex sessions root when exact process evidence is unavailable.

With Codex's `daemon_auto_start` feature, a plain Codex TUI runs its conversation in Codex's background daemon, so no process in the pane holds the rollout and Wakterm cannot confirm the session. When the observer is still waiting 10 seconds after the process started while a matching rollout exists, the agent's pending observer detail names this cause. Start such a TUI with `codex -c features.daemon_auto_start=false`, or use `wakterm agent launch codex`, which runs Codex through Wakterm's own app-server.

On Linux, Agy confirmation matches the exact process incarnation to its open
per-conversation presence lock, then observes that conversation's persistent
transcript. Wakterm does not select an Agy conversation by modification time or
working directory alone.

Agy takes a conversation's lock when it opens it, but not when another Agy holds that lock, and not after that Agy exits, so an Agy that resumes a conversation another one has open holds no lock. For such a process, the conversation is the one its own CLI log, the file under `log/` that it alone holds open, names as open: agy logs `Streaming conversation <id>` when it opens a conversation, `... user message to conversation <id>` when it sends one a message, and `Stream goroutine exited for <id>` when it stops following one. Only those messages count, right after the log line's header. The conversation is confirmed for the process only while no other process holds its lock, as `/proc/locks` lists, and while no other Agy holds the same log. Until the lock's holder exits, the second Agy stays unconfirmed; then it is confirmed and adopted like any other. Automatic adoption also leaves a pane detected while another live registered agent follows the session it confirms, so one session is never followed as two agents.

Agy reports its state with an OSC 7501 escape sequence once the terminal answers its startup query, which Wakterm's terminal does: working, blocked with what blocks it, such as a permission ("Approve") or a question, or idle. Wakterm keeps each pane's latest report. While agy reports itself blocked, a message is not written into its pane, since the dialog drawn where the input box was would take it, and the refusal names what agy waits for. A report that has not changed for 2 seconds no longer holds messages back while agy's empty input box is on screen with its `? for shortcuts` hint, which agy shows only while no turn runs: agy can report a permission and still take input. While agy reports a permission, its tool confirmation prompt, such as "Run this command?" with numbered rows, is an `agy_permission` approval request with the choices Allow once and Deny, the rows that allow or deny it this once; the rows that always allow or deny, or switch agy to auto mode, are left to the pane. The rows exist only on agy's screen, which is read while agy reports the prompt, and the approval is answered with the digit its row shows, which agy takes as choosing and confirming that row, once the screen still shows the same prompt.

When Agy runs out of quota it ends the turn with a warning in its pane, such as "You've reached your Google AI Ultra quota limit. Resets 4:51 PM.", which its transcript does not record, and can open a menu whose preselected item buys credits. Wakterm reads both from the pane. The turn ends with an aborted `turn_final`, reason `usage_limit`, whose detail is the warning with the date the quota resets, worked out from the conversation's last step. Until then a message to that agent is refused as busy, naming the quota and its reset, and the menu is left open for the user. Afterwards, or when the warning does not tell when the quota resets, the next message closes the menu with Esc first. The refusal ends early once Agy shows anything after the warning, as when the user sends it a message.

Claude answers a local slash command, such as `/model` or `/effort`, with output instead of a reply. The command is a turn of its own, whose `turn_final` comes when Claude records the output, with outcome `completed`, reason `command` and the output in `text` as plain text; a command that printed nothing, such as `/clear`, has no `text`. A command run while Claude works on a turn ends the same way and leaves that turn open. A command Claude works on, such as a skill, ends with Claude's reply like any other turn.

A command that switches Agy to another conversation, such as `/new`, records no input of its own, so the switch is recorded instead: an `input_accepted` with reason `command` and no `input_sha256`, which confirms a slash command sent to the agent as a recorded Claude command does. agy writes the new conversation's transcript only with its first message, so on Linux a sent `/new` or `/clear` is confirmed earlier, once the agent's own process holds the presence lock of a conversation created after the command was written.

A restorable Agy pane persists the conversation UUID confirmed by its lock or its log.
Restoration invokes the current Agy launcher with `--conversation <uuid>` and
rebinds the Wakterm agent identity only after the new process incarnation owns
the presence lock for the same UUID.

Process IDs are incarnation identifiers only. When a PID is recorded, its
start time must also match so PID reuse cannot attach stale metadata to an
unrelated process. Neither value is a durable session identity.

A managed Codex app-server pane derives its incarnation from the stable
Wakterm agent ID and exact app-server thread and session IDs. This identity is
available while a restored native TUI is starting and does not depend on a
temporary process ID.

Automatic adoption may promote a detected pane only after a confirmed session
match. If the harness exits back to a shell, stale automatically adopted state
must be cleared instead of making the shell look like a live agent.

An agent launched in an existing pane binds its process identity after the harness starts. Suspending that process preserves the registration. Exiting the harness clears its metadata and icon even when the launcher shell remains alive.

On Linux, an interactive harness may run behind a foreground supervisor. Discovery selects one outermost harness descendant in the same process group and controlling terminal; ambiguous candidates and other jobs cannot be adopted. The registration follows the harness PID and start time. Prompt admission rechecks that exact foreground target immediately before writing input. A supervisor remaining alive cannot retain a departed or replaced harness's registration.

Supervised Claude observation requires its process-owned session record and transcript to be readable by the host mux. Wakterm matches the record's PID in Claude's namespace, process start time, machine and PID namespace identity, working directory, interactive mode, and session UUID. A missing or mismatched record leaves observation pending. The existing Agent API, native TUI input, and durable output stream use the confirmed child session. Observing a sandboxed process does not grant that process host mux control authority or require access to host runtime sockets.

A Claude resumes at the effort level its session last used: the one of its last reply, or the one `/effort` set since, as its transcript records them. By itself Claude would resume at the level saved for the model, and lose a level chosen for that session only, saved differently since by another session, or carried over to a fallback model. Wakterm gives the level in the settings file it passes with `--settings`, for the model of the last reply alone, so the levels saved for other models still apply when the session changes model. `max` is not accepted there, so it is passed as `--effort max`. A level set later in the session wins over both. Claude records a level set while a turn runs only with the next turn, so a restart before then resumes at the earlier one. After a change of model without a reply since, a level other than `max` is left to Claude.

An agent list or other lookup made while an agent is still being restored completes that restore. It never adopts the pane as a new agent, so the agent keeps its ID and its interrupted turn is resumed.

Each Claude that Wakterm restores, and each one the Wakterm tab launcher starts, gets `--settings` naming `~/.local/share/wakterm/claude-hooks/settings.json`, which the mux server writes at startup, or a copy of it beside it, such as `settings-claude-opus-5-high.json`, that also holds a session's effort level. It registers hooks for a turn's end (`Stop` and `StopFailure`), a wait on the user (`PermissionRequest`) and a session's start and end, each running `wakterm record-claude-hook`. The recorder appends the event to the journal of the pane it runs in, `<pane token>.jsonl` in that directory, readable only by its owner and moved aside to `.jsonl.1` past 4 MB. It prints nothing, so no hook output reaches Claude, and it succeeds even when it cannot record, so a journal that cannot be written changes nothing Claude does; each hook also times out after 5 seconds. A restore passes the settings again rather than saving them with the launch command, and keeps any `--settings` of the user's own. The journal is recorded for Wakterm's Claude turn reader; docs/claude-turn-records.md lists what each event records.

Claude can move a conversation to a background job run by its daemon, and a pane may then show that job: either the window that sent it there or `claude attach <job>`. Wakterm observes such a pane through the job's live worker and its session, and the pane keeps its agent identity. While the job runs, the pane's runtime reports `background_job` with a hint for moving the conversation back into the pane, because the worker runs outside the pane and a mux restart stops it. When the worker is gone, observation reports an error naming the job's saved session and the command that resumes it in the pane, rather than choosing a session from transcript timestamps.

OpenCode creates its session only with the first message, so a fresh OpenCode pane with no session counts as waiting for input while its input box holds only its placeholder, and a prompt can be admitted to it; text typed into the box blocks admission. An OpenCode pane started with `--session ses_...`, as every restoration is, is observed as exactly that session until its user goes to another one. OpenCode titles its terminal after the session it shows, so Wakterm follows the pane to the session of its project whose title it shows, provided only one session has that title; subagent sessions do not count. When the title names none, as with titles turned off or before OpenCode has named a new session, or names several, the pane is in the session that recorded the text Wakterm just submitted to it, unless another pane was sent the same text. While neither names one session, Wakterm stays with the session it followed: with titles turned off, a switch is followed only once Wakterm submits a message to the pane. Wakterm never moves a pane to a session that another live agent follows. The followed session is the one a restart resumes. A restored OpenCode pane keeps its project directory and other options and drops `--continue`, `--fork`, `--session` and `--prompt`; a pane running another OpenCode command, such as `opencode run` or `opencode serve`, is not restored. ZCode stores sessions in OpenCode's database schema in its own database. A ZCode pane started with `--resume sess_...`, as every restoration is, is observed as exactly that session. Otherwise, for either harness, the observer selects the most recently updated session in the pane's working directory, so two sessions of one harness in one directory can be confused until one is resumed explicitly.

[Gemini CLI](https://github.com/google-gemini/gemini-cli) keeps each chat as a file under `~/.gemini/tmp/<project>/chats/`, JSON in older versions and JSONL in newer ones, and both begin with the chat's session UUID. A Gemini pane is restored after a mux restart with `gemini --resume <session UUID>`, which Gemini resolves in the pane's project. The restored command keeps the pane's other options, including the node command and script path that Gemini runs under, and drops `--resume`, `--session-file`, `--session-id`, `--list-sessions`, `--delete-session`, `--prompt` and `--prompt-interactive`. A new chat holds only the context Gemini injects when it opens, and counts as waiting for input.

[Grok Build](https://x.ai/cli), xAI's coding CLI, is supported from version 2.0, which keeps each session as a SQLite database, `agent-host/sessions/<session>/session.sqlite` under `GROK_HOME`, by default `~/.grok`. Grok lists its running processes in `active_sessions.json` there, each with its process ID, start time and session, so a Grok pane is observed as exactly the session its own process has open, also after `/new` or `/resume`. Where the process is not known, a pane started with `grok --resume <session>`, as every restoration is, is observed as that session, and otherwise the observer selects the newest listed session of the pane's working directory. The database gives each turn's input, the messages Grok writes and, once the turn ends, whether it completed, was cancelled or failed. A turn that Grok starts itself, as when a background task finishes, ends with its run, and a message by which a Stop hook keeps Grok working continues the turn it follows. A turn whose end Grok has not recorded 90 seconds after its run ended counts as ended then. A turn that its process left unfinished ends with that process. While Grok waits for a permission, an answer or a sign-in, which it tells the terminal by its status or its title, the agent is waiting for that decision and `agent send` writes nothing. A restored Grok keeps its options and drops its session selectors, its initial prompt and `--worktree`.

[Qwen Code](https://github.com/QwenLM/qwen-code) keeps each session as a JSONL transcript, `projects/<folder>/chats/<session>.jsonl`, under `QWEN_HOME`, by default `~/.qwen`, or under the folder `QWEN_RUNTIME_DIR` or the setting `advanced.runtimeOutputDir` names. It lists each running process with its session in `sessions/<pid>.json` in its home, so a Qwen pane is observed as exactly the session its own process shows, also after `/clear` or `/resume`. The transcript gives each turn's input, messages sent during it, and the replies. Qwen Code records nothing when a turn is cancelled or its request fails, so the state it reports to the terminal with OSC 7501 says when the latest turn ended and how. A turn that Qwen Code starts itself, as when a background task finishes, counts as a turn without input. While Qwen Code reports that it waits for a permission, an answer or a sign-in, the agent is waiting for that decision and `agent send` writes nothing. A restored Qwen Code keeps its options and drops its session selectors, its initial prompt and `--worktree`.

[Pi](https://github.com/earendil-works/pi) keeps each session as a JSONL transcript, `sessions/<folder>/<time>_<session>.jsonl`, under `PI_CODING_AGENT_DIR`, by default `~/.pi/agent`, or in the folder given with `--session-dir`. Pi tells the terminal which session it shows, in a report signed with a secret that Wakterm gives each pane, and a Pi pane is observed as that session, also after `/new` or `/resume`. The report also holds the options that restrict or extend that Pi, such as `--tools` and `--extension`, which its process no longer shows, and a restored Pi gets them back; its model and thinking level come back with the session. The transcript gives each turn's input, messages sent during it, the replies, and whether the model's last response completed, failed or was stopped. A failed request that Pi tries again does not end the turn: Pi's OSC 7501 state says whether it still works. A Pi whose session has no message yet waits for input. Pi reports its options only for a session that can be resumed, so a restart does not bring such a Pi back, which could then have more access than its options gave it; its pane says so and has a shell. While an extension's dialog or a sign-in waits on the user, `agent send` writes nothing.

Muse Code, Meta's coding CLI, keeps each session as an event log, `sessions/YYYY/MM/DD/<session>/session.jsonl` under `muse` in `XDG_DATA_HOME`, and lists every session with its workspace root in `session-index.db` there. A Muse process holds its session directory's `.session.lock` open while it runs the session, so on Linux a Muse pane is observed as exactly the session whose lock its process holds. Muse adds a new session to its index only some seconds after starting it. Without the lock, a pane started with `muse resume <session>`, as every restoration is, is observed as that session, and otherwise the observer selects the most recently updated session whose workspace root is the pane's working directory. A turn starts with the user's input, which the log records with its text, and ends with its run's terminal record, completed or aborted. Input sent while a turn runs is input to that turn: Muse queues it and hands it to the running run or, when that run ends first, to a new run that answers it, and the turn then ends with that run. While Muse waits on a permission request it has recorded and not yet decided, the agent is waiting for a permission decision and `agent send` writes nothing. `agent send` reads Muse's input box from the screen and writes only while it is empty.

[endchat](https://github.com/wakamex/endchat), a command-line chat that never ends, keeps each chat as a profile directory, `~/.endchat/NAME`, or the named directory when the name contains a `/`; `endchat` alone chats with the profile `main` and `endchat chat NAME` with NAME. Wakterm follows the chat through the profile: `state.json` says whether a turn runs, since when and its latest step, and `turns.jsonl` gains a line as each turn ends, which gives the agent its turn state and the time of its latest completed turn. endchat takes a message sent during a turn into that turn between tool calls, or starts the next turn with it, so a send needs only an empty prompt. The profile is the whole conversation, so restoration runs the same command again, and a detected endchat is named for its profile, such as `w3end_endchat`, wherever it was started. Its messages are not yet projected into the Agent API event stream, so sends are acknowledged by observed progress.

[Devin](https://cli.devin.ai/docs), Cognition's coding CLI, keeps every session in one SQLite database, `~/.local/share/devin/cli/sessions.db`. Devin works out that path at startup and passes it to its `devin acp` worker as `CHISEL_SESSION_DB`, so Wakterm reads it from the worker's environment. Before the worker starts, it follows from the Devin process's environment: `DEVIN_SESSIONS_DIR` names a directory holding `cli/sessions.db`, and otherwise it is `devin/cli/sessions.db` under `XDG_DATA_HOME`. A running Devin holds a lock file named after its session, which records the process ID of its worker, so a Devin pane is observed as exactly the session its own process holds. With `--process-model daemon`, or the setting `process_model`, one daemon runs and locks the sessions of every pane, so the lock does not tell which one a pane shows. Such a pane is observed only when it was started with `--resume <session>`, as every restoration is, and as that session, also after a switch to another one inside Devin; otherwise it shows an observer error. Devin writes each message as the turn runs: a turn starts with the user's input and ends with an assistant reply that calls no tools. A message sent while a turn runs steers that turn, as Devin's input box invites. A turn that fails, as at a rate limit, leaves nothing in the database, so on Linux Wakterm reads it from the worker's own log, `logs/devin_<start>_<worker pid>.log` beside the database: a refused `session/prompt` request ends the running turn as aborted with reason `provider_error`, and the error Devin logged before it is the detail. When that error says when a usage limit resets, Wakterm [asks Devin to continue the turn](reference/config/continue_agent_turns_after_limit.md) after the reset. A turn also ends with the process that ran it, so the first message to a resumed Devin starts a turn. Devin also stores notes it gives itself as user messages. Wakterm reports none of them as Devin's reply, and the note that a stop hook refused the end of a turn starts a turn without user input, since Devin works on. A permission prompt or other menu that replaces the input box, or text in the box, blocks `agent send`. A Devin pane is restored after a mux restart with `devin --resume <session>`, keeping the pane's other options and dropping session selectors and one-shot prompt options, and is observed as exactly that session until its process holds the session's lock.

Wakterm records the presence of a launch supervisor separately from the inner harness command. A process that runs the harness as its child, such as a sandbox launcher, is recorded as its supervisor; Wakterm's own CLI, which runs Codex as its child for `wakterm agent launch codex`, is not, and such an agent is restored by its harness's own resume. Nor is a launcher script that the harness runs under: when the job's root process runs a script by its absolute path and the harness's command line starts with that same path, as when `~/.local/bin/muse` is a script that runs Muse in a sandbox under the script's path, rerunning the harness's command reruns the script, and the agent is restored by its harness's own resume. Automatic restoration currently retains that session intent and displays a diagnostic pane requesting an explicit supervised resume recipe. It does not execute the inner command without its supervisor. Run the offline native-TUI regression with `WAKTERM_TEST_CLAUDE=/path/to/claude cargo test --locked -p mux real_sandboxed_claude_process_and_session_are_observed --lib -- --ignored --nocapture`. It requires Python 3 and bubblewrap, uses private provider storage, resumes a local fixture without a model request, and checks mount, PID, IPC and UTS isolation plus absence of host control sockets.

Provider artifact observation continues after adoption. Filesystem changes are
hints to refresh the exact pane and confirmed provider session through the
observer worker. This keeps durable agent events current even when no client is
listing agents or submitting prompts. Event reads remain side-effect free.

An agent whose session is confirmed has the directories of its session files watched, each alone, by a watcher with its own kernel event queue; the recursive watches of a harness's roots, such as all of agy's conversations, exist only while some pane there still has its session to discover, so their many writes cannot delay or overflow the reports for confirmed sessions. A watcher that reports lost changes, as on a queue overflow, refreshes every watched agent. Every two seconds Wakterm also compares each agent's session files with the size and modification time they had when its last successful observation read them, and refreshes an agent whose files have changed since. That covers a lost report, a refresh that read a file just before the harness wrote the records ending a turn, and an observation whose events could not be saved, so a turn's end reaches the events within seconds of being written.

Unnamed tabs whose active pane contains an adopted or app-server agent use that
agent's leaf folder name as an automatic display title. The title follows the
active pane because one tab may contain multiple agent panes with different
working directories. An explicit user title always wins and is the only title
persisted as layout identity. Terminal and folder-derived titles remain
automatic. The rename-tab prompt preloads only an explicit title, so an empty
prompt also indicates that the visible title is automatic. Submitting an empty
title clears the explicit name and returns the tab to automatic naming.

## Restoration contract

Automatic restoration must resume the intended provider session or report a
visible failure. It must never silently replace an expected harness with a
fresh shell or silently start a new provider session.

An agent that had not started a provider session, such as an agy, an OpenCode or a Claude that starts one only with its first input, has no session to resume and nothing to lose. Restoration starts it again with its launch command in its folder and keeps its agent ID and name, binding them to the new process once it starts. An agent Wakterm saw take a turn or write a transcript is never started this way; it resumes its session or reports the failure. An agent behind a launch supervisor, such as a sandbox, is not started again either, since starting it needs its own recipe.

An exited restorable pane remains in the recoverable layout until the pane or
tab is explicitly closed. Process exit updates live agent status but does not
discard its restore intent.

### Durable restore intent

A restorable agent needs enough persisted intent to reconstruct an exact
resume operation:

- stable Wakterm agent ID
- harness or provider kind
- stable provider session ID or an equally authoritative provider reference
- declared working directory
- launch executable and arguments
- provider-specific resume recipe version
- required workspace roots or checkout information
- safe configuration needed to recreate the session

Do not persist process IDs as recovery handles. Do not persist access tokens,
temporary authentication material, or inherited environment secrets in layout
or session files.

Shell aliases are not durable restore recipes. Wakterm does not invoke an
interactive shell or evaluate startup files to expand them. For a supported
observed harness, it derives the native restore recipe from the concrete live
process argv, removes any existing provider-owned session selector, and
inserts the confirmed session ID during restoration. Confirmed runtime and
provider identity determine restore eligibility; the spelling of the original
launch command does not.

Native restoration has one shared provider boundary: identify a restorable
harness, extract its stable session ID, normalize its concrete process argv,
construct its exact resume invocation, and confirm the session after launch.
Agy, Claude, Codex, Devin, Grok, Muse, OpenCode, Pi, Qwen Code, and ZCode implement that boundary. Provider-specific managed
transports remain optional preparation paths layered on the same persisted
restore intent.

The provider session identity is authoritative for recovery. File names,
timestamps, titles, and command lines are supporting evidence unless a
provider explicitly defines one of them as its stable identity.

### Restore sequence

For each expected harness pane, restoration should:

1. Load and validate the persisted restore intent.
2. Verify that the provider executable and referenced session are available.
3. Construct the provider's exact resume invocation.
4. Spawn the TUI in the restored pane and declared working directory.
5. Observe the new process incarnation.
6. Confirm that it opened the expected provider session.
7. Bind the existing Wakterm agent ID to the new pane only after confirmation.

On Unix, the restored TUI runs as a foreground job of the user's interactive
login shell. The harness remains the foreground process while it runs, and
exiting it returns the pane to that login shell instead of closing it.

When `SHELL` names the native Wsh system-package path `/usr/bin/wsh` or `/bin/wsh`, restored harnesses use `wsh --run --login -- PROGRAM ARG...`, Wsh's exact-argument foreground interface. Wsh owns suspension and resumption and returns to the same interactive shell after the harness exits. Per-user Wsh launcher paths keep the generic shell restore path. The two system paths are reserved for the native Wsh package; manually copied legacy launchers must be migrated before using them there.

Run the real-parser and PTY regression with `WAKTERM_TEST_WSH=/path/to/native/wsh cargo test -p mux restored_harness_real_wsh_preserves_argv_and_job_control --lib -- --ignored --nocapture`. It uses the production restore arguments and substitutes only the executable location, checking argument bytes, Ctrl-C, Ctrl-Z, `fg`, foreground ownership, application exit status, and return to the shell prompt. The test needs Python 3 and an available native Wsh build.

If any step fails, keep the layout recoverable, surface the failure, and retain
enough intent for an explicit retry. A failure pane or equivalent diagnostic
surface is preferable to a convincing but incorrect fresh shell.

When confirmation fails, Wakterm stops treating the pane as the expected agent and sends connected GUI clients a toast notification for that pane. It names the agent, the expected provider session, and the reason, such as the resumed process opening a different session, and the server log records the same reason. The GUI shows it according to its `notification_handling` setting.

Restoration must be idempotent. Repeated reconciliation must not launch a
second harness after the first one has started but before observation has
finished. Persisted intent, launch attempts, and confirmed runtime bindings
must remain distinguishable.

Mid-turn recovery is provider-dependent and is not guaranteed by restoring a
session. The first target is confident idle-session resume after a mux-server
restart.

## Native TUI product boundary

Wakterm must preserve the provider's native TUI for interactive agent panes.
The provider TUI owns input, rendering, questions, approvals, and other native
interaction. Wakterm may add lifecycle supervision only when a structured
connection can attach to the same exact provider session without taking over
those responsibilities.

The supported paths are:

```text
existing shell or TUI
  -> detect
  -> confirm
  -> optionally adopt
  -> restore as a native TUI

Wakterm supervised start
  -> mux owns a structured supervisor when the provider supports one
  -> pane runs the provider's native TUI against the same exact session
  -> provider TUI remains the interactive authority
```

An ACP agent normally expects the ACP client to render the conversation and
approval UI. That topology does not qualify merely because its lifecycle
events are structured. A provider protocol qualifies for a normal Wakterm
launch only when the native TUI and mux supervisor can attach concurrently to
the same session. Otherwise retain the observed and restorable PTY path and be
honest about its weaker lifecycle evidence.

Do not automatically promote a live detected or adopted PTY into a supervised
transport. Automatic restoration may select a supervised transport because it
starts a new process, but it must resume the verified session and declare
success only after the structured connection and native TUI confirm the same
provider identity. Any future attachment to a live process must remain
explicit.

## Supervised backend protocol policy

Wakterm should expose one internal supervision interface and normalized
lifecycle model only when at least one additional provider passes the required
same-session native-TUI tests. Protocol implementations sit behind that
boundary.

The selection policy is native-TUI-first:

1. Preserve the provider's native TUI as the interactive surface.
2. Prefer a structured provider protocol only when it can supervise the exact
   session used by that TUI.
3. Reject adapters that require Wakterm to render the agent interaction.
4. Keep provider-specific information available behind typed extensions rather
   than forcing every feature into a lowest-common-denominator model.

ACP provides protocol-version negotiation, advertised optional capabilities,
one reusable client implementation, and one reusable fake-agent test surface.
Those properties reduce code and compatibility logic owned by Wakterm.

ACP does not guarantee whole-system robustness. An adapter adds another
process, version relationship, translation state machine, and logging layer.
It may also omit or approximate provider-native concepts. Wakterm must record
the backend and protocol versions it actually loaded, negotiate capabilities,
and fail explicitly when a required capability is absent. Provider-specific
ACP metadata must not become a silent protocol contract without versioned
tests.

The provider stance is:

| Provider | Starting preference | Reason |
| --- | --- | --- |
| Agy | Native observed and restorable PTY; investigate structured supervision | The interactive TUI exposes exact conversation presence and a persistent transcript; stream JSON and state callbacks apply to managed launches rather than attachment to an existing TUI |
| Gemini | Native observed and restorable PTY; investigate same-session supervision | `--resume <session UUID>` reopens an exact session; direct ACP makes the client the UI unless Gemini supports concurrent native-TUI attachment |
| OpenCode | Native observed and restorable PTY; investigate same-session supervision | `--session` reopens an exact session; direct ACP is not sufficient if it replaces the provider TUI |
| Grok | Native observed and restorable PTY; investigate its agent mode | Its session database records each input, message and turn end, its list of running processes ties a process to its session, and `--resume` reopens an exact session; `grok agent` also speaks ACP, whose attachment to the TUI is untested |
| Qwen Code | Native observed and restorable PTY; investigate its ACP mode | Its transcript records each input and reply, its list of running processes ties a process to its session, and `--resume` reopens an exact session; Qwen Code also speaks ACP, whose attachment to the TUI is untested |
| Pi | Native observed and restorable PTY | Its transcript records each input, reply and how each request ended, it signs a report of the session it shows, and `--session` reopens an exact session |
| Muse | Native observed and restorable PTY | Its session log records each input, reply and run end with exact IDs, and `muse resume` reopens an exact session |
| endchat | Native observed and restorable PTY | Its profile records whether a turn runs and when each turn ends, and the same command reopens the profile |
| Devin | Native observed and restorable PTY; investigate its ACP worker | Its session database records each message as the turn runs, and a lock file ties the running process to its session; Devin also runs an ACP worker whose attachment to its TUI is untested |
| ZCode | Native observed and restorable PTY; investigate its app-server | Sessions use OpenCode's database schema, and `--resume` reopens an exact session; ZCode also ships a stdio app server whose attachment to the native TUI is untested |
| Claude | Native observed and restorable PTY | Remote Control preserves the TUI but exposes no supported local observer; reverse-engineered `--sdk-url`, SDK, and ACP paths are headless, cloud-constrained, or infer state from a PTY |
| Codex | Native app-server TUI | The mux and native TUI attach to the same exact app-server thread |

This table is a starting policy, not evidence that every provider already
supports structured supervision. Attribute each lifecycle fact to the
protocol, adapter, provider, or Wakterm layer before changing a transport.

Useful upstream references:

- [Agy title generation](https://antigravity.google/docs/cli/title)
- [Agy hooks](https://antigravity.google/docs/hooks)
- [Agy headless and stream JSON mode](https://antigravity.google/docs/cli/headless/)
- [Agy exact conversation resume](https://antigravity.google/docs/cli/commands/resume)
- [Agent Client Protocol](https://agentclientprotocol.com/)
- [Claude ACP adapter Rust evaluation](claude-acp-rust-evaluation.md)
- [Gemini CLI ACP mode](https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/acp-mode.md)
- [OpenCode CLI ACP mode](https://opencode.ai/docs/cli/)
- [Claude Agent ACP adapter](https://github.com/agentclientprotocol/claude-agent-acp)
- [Codex ACP adapter](https://github.com/agentclientprotocol/codex-acp)
- [Codex app-server](https://developers.openai.com/codex/app-server)

## Supervised runtime authority

A provider protocol is a transport, not Wakterm's persistence authority. A
supervised pane needs a durable Wakterm record containing at least:

- stable Wakterm agent ID
- provider and backend kind
- provider session ID
- working directory and workspace roots
- backend executable and validated version
- negotiated capabilities
- current provider turn or request identity when available
- outstanding approval identities
- last authoritative persisted checkpoint
- recovery result after the latest backend restart

Transient notifications update this state, but the last notification alone
must not define recovery behavior. Preview or delta events are display aids;
provider-confirmed terminal events and persisted session state are the
authoritative checkpoints.

## Validation gates

### PTY adoption and restoration

Before claiming reliable automatic restoration, cover:

- false-positive process and title detection
- PID reuse and stale process metadata
- provider session matching with multiple candidate sessions
- harness exit back to a shell
- mux restart followed by exact session resume
- missing, corrupt, and incompatible session references
- partial restore of a multi-pane layout
- repeated reconciliation without duplicate launches
- a failure that proves no fresh shell or fresh agent session was substituted

Provider-specific resume behavior needs real harness smoke tests where a small
fixture cannot establish correctness. Deterministic discovery, persistence,
and reconciliation logic should remain covered by unit or integration tests.

### Supervised native-TUI backends

When supervision work begins, one reusable fake backend should test the
normalized state machine. Each real provider then needs a smaller compatibility
suite covering:

- initialize and capability negotiation
- native TUI and supervisor attachment to the same exact session
- native ownership of input, rendering, questions, and approvals
- new session and exact-session resume
- streamed turns, commands, edits, and terminal activity
- observation of permission requests and user questions without taking ownership
- cancellation and immediate subsequent input
- supervisor disconnection while the native TUI continues
- supervisor death, restart, and same-session reattachment
- session close and resource cleanup
- mux restart and GUI reconnect
- two GUI clients observing one mux-owned supervisor

Codex app-server TUI additionally needs coverage for active-turn steering,
subagent completion, nested or concurrent approvals, and provider upgrade
compatibility. For another provider, a headless ACP mode is not a fallback when
same-session native-TUI attachment fails.

## Implementation order

The current priority order is:

1. Make detection falsifiable and observable.
2. Make confirmed automatic adoption reliable.
3. Persist authoritative provider session identity and explicit restore intent.
4. Restore native harnesses by resuming the exact session.
5. Make automatic layout restoration report partial and failed recovery
   honestly.
6. Revisit structured supervision only when a provider can preserve its native
   TUI and pass the same-session attachment gate.

The supervised architecture informs today's identity and persistence choices,
but it must not expand the current restoration work into premature backend
implementation or a Wakterm-rendered agent UI.
