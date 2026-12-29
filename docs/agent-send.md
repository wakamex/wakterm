# Agent prompt submission and final responses

`wakterm agent send TARGET MESSAGE` sends a message to an agent and prints a JSON receipt. `--mode` says when an agent whose turn is running reads it:

| Mode | Turn running | Agent waiting for input |
| --- | --- | --- |
| `steer` (default) | The running turn reads the message after its current step. | The message starts a turn. |
| `idle` | Nothing is written, and the receipt says `busy`. | The message starts a turn. |
| `now` | The running turn is stopped, and the message is read at once. | The message starts a turn. |

A mode means the same for every harness. When a harness cannot do what the mode says, nothing is written and the receipt's status is `unsupported`; no other mode is used in its place.

| Harness | `steer` | `now` |
| --- | --- | --- |
| Claude Code, Codex, agy, Devin, OpenCode | yes | yes |
| Qwen Code, Pi | yes | yes |
| Muse Code | yes | yes, with its stop key not yet tried in a live session |
| Gemini CLI | `unsupported`: it holds a message until the turn ends | yes |
| Grok Build | `unsupported`: it holds a message until the turn ends, unless its user has set it to steer | yes |
| Others | `unsupported` while a turn runs | `unsupported` while a turn runs |

`now` stops the turn, which ends the command it is running, except in Codex, which stops waiting for a running command but can leave it running in a background terminal.

## Receipts

The command exits successfully whenever it has a receipt, so read `status`:

- `accepted`: the agent took the message. `interrupted` is true when a running turn was stopped for it. When a few characters were typed beside the message and submitted with it, `detail` says so.
- `busy`: a turn is running, or another message is being written to the agent.
- `blocked`: something else keeps the message from the prompt, such as a dialog, a question, a startup prompt or a draft in the input box, or the agent left the message in its input box and Wakterm took it back out. With the mode `now`, it can also mean that the agent's screen names no key that stops its turn.
- `unsupported`: the harness cannot take a message this way.
- `unavailable`, `stale_incarnation`, `observer_failure`, `invalid`, `internal_failure`: the agent is gone, is another process than the one named, cannot be observed, the request is not valid, or Wakterm failed.
- `indeterminate`: the message may have been written. `prompt_written` is true when it was, and `detail` says what is not known. Do not send it again under another request ID.

Every status but `accepted` and `indeterminate` has `prompt_written: false`, so the message can be sent again. A `now` message can stop a turn and then be refused, for example when the harness puts text back into its input box; `interrupted` is then true.

`--request-id` names a send. Repeating it with the same message, mode and target returns the first receipt instead of sending again. `--incarnation` refuses the send unless the agent is still that process. Without it, the message goes to the process the target name resolves to when the command runs.

## How a message is delivered

Wakterm types the message, waits until the pane has drawn it, and presses Enter in its own write, because a harness can drop an Enter that arrives while it is still taking a paste: Claude discards it when a pasted line ends like an image path, such as a link to a `.png` file. One message is written to an agent at a time. Reminders and the prompts that resume interrupted turns are delivered the same way.

A Claude, Codex, Devin, Grok, Muse, Pi or Qwen Code message is `accepted` once the agent records an input with the message's hash, whether it starts a turn or joins one. A Claude slash command is accepted when Claude records a command, since Claude records an alias such as `/new` under the command's own name, `/clear`. An agy message is accepted the same way when it starts a turn, and when it joins one, once agy shows that it is sending it. OpenCode, Pi and Qwen Code record no input until their turn reads it, so a message sent during a turn is accepted once it has left the input box.

When the agent has not recorded the message after 15 s and its input box still holds it, Wakterm takes the message back out and the receipt is `blocked` with `prompt_written: false`. Until then it presses Enter again every 2 s, but only while the agent is idle, the box holds the message and nothing else, and nobody has typed into the pane. For Claude, which ignores Enter while it compacts its conversation and can take a while to show the message when the host is short of memory, it goes on for up to 3 minutes. If the message can be neither confirmed nor taken out, the receipt is `indeterminate` and its `detail` says whether the message is still in the box or was never shown there. An agent that was idle stays idle meanwhile, and the next send takes such a message out first if it is in the box by then. Codex's input box is not covered: a message left in it stays there.

The key that stops a turn is the one the harness names on its screen while it works, such as "esc to interrupt", so a key the user has rebound is the one pressed. Pi does not name its key while it works, so Wakterm takes the one the action `app.interrupt` has in the `keybindings.json` of Pi's agent directory, Escape by default. Devin and OpenCode ask for two presses. Claude sends the messages it holds as soon as its turn is stopped, so with `now` Wakterm sends the message first and then stops the turn. It presses the key only while Claude's transcript shows the message still waiting, so a turn that has already read the message runs on. If the transcript does not show the message within 15 s, the turn is not stopped, and the receipt is `indeterminate` with a `detail` that says so. The other harnesses are stopped first, and the message is written once the turn is seen to have ended. `now` is `blocked` while agy holds messages, because stopping its turn would put them back into its input box. Pi and Qwen Code do the same with messages their turn has not read yet, and the new message is then `blocked` with `interrupted: true`.

agy holds a message sent during a turn until the turn ends, in a `▸` row above its input box that names a key, such as "(alt+m to send immediately)". Wakterm presses that key, which sends the message into the running turn. If agy names no key it can send, the receipt is `indeterminate` and says that agy holds the message.

`wakterm agent interrupt TARGET` stops a running turn without sending anything. Its `status` is `interrupted`, `already_idle`, `blocked`, `unsupported`, `unavailable`, `stale_incarnation`, or `unconfirmed` when the key was pressed but the turn was not seen to end within 10 seconds.

## Keys typed while a message is delivered

Keys and pastes that reach the pane while Wakterm writes and submits a message wait until the message has left the input box, and then follow in the order they were typed. So they neither join the message nor submit it early. They also follow when the message is refused or not confirmed. If the agent leaves the message in its input box while keys wait, Wakterm takes the message back out after 5 s, instead of 15 s or longer, and the receipt is `blocked`. For a harness whose input box Wakterm does not recognize, such as Codex or Gemini CLI, keys wait until the agent records the message, for 5 s at most.

Ctrl-C and Escape are not held back, since they stop the agent. Neither are keys typed while a dialog has replaced the input box, which go to the dialog; keys typed before it opened wait until it closes. Keys still waiting when the agent exits are dropped, so that they do not run in a shell, and the server log says how many.

If the agent still records the message with other text beside it, the receipt is `accepted` when the recorded input holds the whole message and at most 32 characters more, which must not exceed a quarter of the message's length. With any part of the message missing, the receipt is `indeterminate`.

## When the input box is not free

A message is typed only into an empty input box that has the keyboard. A dimmed prompt suggestion or tip in an empty box is not text in it.

- Claude: text blocks a message for 60 seconds after the last input to the pane. After that, Wakterm presses Claude's stash key, Ctrl+S by default, which moves the draft out of the box, and sends the message; Claude puts the draft back afterwards and shows "Draft restored". The key is the one the action `chat:stash` has in the `keybindings.json` of the config directory that the agent's own process uses, `~/.claude` unless its `CLAUDE_CONFIG_DIR` names another. The draft blocks the message when the action has no key, or one Wakterm cannot send as input: Ctrl with a letter and Alt or Meta with a letter or digit can be sent, alone or in a chord.
- Codex: the message is written only while the pane shows Codex's input box enabled and empty and Codex reports no pending approval or question, because Codex would otherwise discard the text and take the Enter that follows as an answer. A message sent into a running managed Codex turn can be left unused when the turn ends first, and Codex puts it back in its input box. When the turn completes, Wakterm presses Enter once for it, submitting it as the next turn, if Codex recorded no input since, nobody has typed into the pane, Codex is idle and its box holds text.
- agy: when agy shows its feedback survey ("How's the CLI experience so far?") in place of the box, Wakterm presses its Skip choice, `0`, and sends the message once the empty box is back. Starting agy with `IS_DEMO=1` turns the survey off. With the mode `idle`, if agy starts a turn after the text is written but before Enter, for example when one of its background tasks finishes, Wakterm removes the text again and answers `busy`. If the text cannot be removed, the receipt is `indeterminate`.
- Devin and Muse: a permission prompt in place of the box, or text in it, blocks the message. If Devin opens a prompt after the message is typed but before Enter, Wakterm does not press Enter, which would approve the prompt, and the receipt is `indeterminate`.
- Qwen Code: a permission prompt, a question, text in the box, and its shell mode and history searches block the message.
- Pi: an extension's dialog, a sign-in, a menu in place of the box, or text in it blocks the message.
- Grok: a permission prompt, a question, text in the box, Grok's shell and note modes, and vim's Normal and Visual modes block the message. When the transcript has the keyboard, as after a click there, Wakterm presses Space first, which moves it to the box, also before it presses Enter or takes a message back out. Grok can start a turn by itself just as a message arrives, for example when one of its background tasks finishes. It then holds the message until that turn ends, and the receipt is `indeterminate` and says so.

## Final responses

For an idle Codex agent with an exact observer-backed PTY session or managed app-server session, or an idle Claude agent with an exact observer-backed PTY session, `--mode idle --return-final` creates a durable asynchronous return request:

```sh
wakterm agent send zola --mode idle --return-final "Complete phases 2 and 3"
```

The command registers the exact correlation boundary, submits the prompt, and exits. Its JSON receipt contains `reply_pending: true`, the request ID, target incarnation, correlation source, baseline provider turn when available, and armed cursor. Observer-backed PTYs use the provider-file cursor. Managed app-server sessions use the durable Agent API event sequence. The command does not keep a CLI process or RPC socket open for the delegated turn.

Use a caller-generated UUID when another durable system owns the request:

```sh
wakterm agent send zola \
  --mode idle \
  --return-final \
  --request-id fe57dc90-994e-4e73-b09c-fac483d9f05b \
  --final-timeout-ms 3600000 \
  "Complete phases 2 and 3"
```

Repeating the same request ID and input returns its existing receipt without
submitting the prompt again. Reusing the ID with different input is rejected.
The timeout is an asynchronous request deadline. Zero, the default, disables
the deadline.

## Sending from an orchestrator

An orchestrator names the exact process and the request, so that a repeat after a lost answer cannot send twice or reach another process. `agent_send_modes.v1` in `wakterm agent capabilities` shows that `--mode` is available:

```sh
wakterm agent capabilities
wakterm agent catalog
wakterm agent send zola \
  --mode idle \
  --incarnation PROCESS_INCARNATION \
  --request-id REQUEST_ID \
  --return-final \
  --final-timeout-ms 3600000 \
  "Complete phases 2 and 3"
```

An orchestrator retrying a persisted identity that may no longer appear in the
current catalog uses `--exact-agent-id`. This bypasses display-name and catalog
resolution so the server can return a structured `unavailable` or
`stale_incarnation` receipt:

```sh
wakterm agent send PERSISTED_AGENT_ID \
  --exact-agent-id \
  --incarnation PERSISTED_INCARNATION \
  --request-id REQUEST_ID \
  "Complete phases 2 and 3"
```

The catalog supplies the stable agent ID and opaque process incarnation. The server refreshes its observation of the agent away from the mux reactor and checks the same incarnation and state again immediately before it writes. Any write error is `indeterminate`, because a PTY write may have been partial.

An idle observer-backed target whose observer has not produced a cursor for its completed baseline turn is a definitive `observer_failure` with `prompt_written: false`. A managed target receives the same classification when the durable Agent API event stream is unavailable. It is not `busy`, because no active target turn was observed, and it is not a delivery failure, because Wakterm did not attempt the pane write. A caller may choose an explicit one-way admission while return-final correlation is unavailable.

The caller owns the request ID. Repeating the same ID, process incarnation,
prompt bytes, delivery mode, paste mode, return mode, and timeout cannot write the prompt a
second time. Reusing an ID with different input is rejected. One-way
admissions and return-final admissions both persist their idempotency state.
Return-final admissions continue to complete on the existing durable terminal
request stream described below.

## Results and subscriptions

Inspect or cancel one request:

```sh
wakterm agent request get REQUEST_ID
wakterm agent request cancel REQUEST_ID
```

Terminal results are appended to a durable ordered event stream. A consumer
keeps the last processed `terminal_event_sequence` and resumes after it:

```sh
wakterm agent request watch --after 42
```

The command emits one JSON object per terminal request and remains attached as
a single subscription. `--once` drains currently available events and exits.
Terminal states are `completed`, `aborted`, `timed_out`, `cancelled`,
`delivery_failed`, and `indeterminate`. Only `completed` contains
`final_message`.

The request database lives in Wakterm's data directory, uses SQLite WAL with
full synchronous commits, and survives mux and consumer restarts. Terminal
event sequence numbers are stable, so consumers can make their own delivery
idempotent without reading provider session files.

## Correlation safety

Every return request requires the same exact target incarnation, authoritative idle state immediately before the atomic prompt write, and one stable provider turn through completion.

Observer-backed Codex PTYs additionally require:

- the same adopted process ID and process start time remain attached
- the same exact observer session remains attached
- the target was idle at submission with a completed baseline turn
- the provider starts a new turn after the armed observer cursor
- the first user message hash matches the submitted prompt
- the bound provider turn ID remains stable through completion

Managed Codex app-server sessions instead require:

- the same exact app-server thread ID and session ID remain attached
- the durable Agent API event stream is live at admission
- the first new provider turn starts after the armed durable event sequence
- the same provider turn ID supplies the durable final

A mismatch becomes `indeterminate`. Wakterm never substitutes a later final message. During live admission, a request remains `registered` until prompt submission is durably confirmed; terminal watchers leave that registration unchanged. At authoritative mux startup, registrations left unfinished by the previous runtime become `indeterminate`, preventing a post-restart prompt from satisfying them accidentally.

Steering messages within the same bound provider turn preserve correlation. They do not replace the matched initial prompt or authorize a final from a different provider turn.

Codex session discovery first checks rollout files actually held open by the
adopted process tree and verifies the adopted process start time and declared
working directory. A reused pane can no longer remain attached to an older
rollout merely because that file was the previous preferred observer session.

An observer-backed return request correlates from the agent's durable Agent API events. Admission records the current event sequence, and the request binds the first new `turn_started` from the exact agent incarnation whose `input_sha256` matches the prompt, then completes or aborts with that turn's `turn_final`. A new turn started by different input, or by input the provider does not record, ends the request indeterminate rather than binding it. Input queued into the bound turn while it runs does not start a new turn. Codex, Claude, and agy projections record the input hash, so they support return mode; another harness gains it once its projection records the hash and its sessions bind to the exact process. agy records the sent text between `<USER_REQUEST>` tags ahead of metadata it appends, and the hash covers only that text. OpenCode's projection records the hash too, but Wakterm chooses an OpenCode session by its working directory and recency rather than by the process that owns it, so OpenCode does not support return mode.

One PTY limitation remains: byte delivery and the durable submitted marker
cannot be a single transaction. Wakterm resolves a crash in that narrow window
as indeterminate instead of risking duplicate or unrelated completion. The
actual pane write still runs through the existing mux input path, but it is one
bounded write rather than observer work, database work, or a timed wait.
