# `wakterm agent`

The `agent` subcommand starts, observes, and interacts with AI coding agents and harness panes.

Supported harnesses include Agy, Claude, Codex, Devin, Gemini, Grok, Muse, OpenCode, Pi, Qwen Code, and ZCode.

## Overview of agent subcommands

- `wakterm agent start`: start an agent harness in the current pane, a split, a new tab, or a new window
- `wakterm agent launch codex`: launch Codex through a mux-supervised app-server transport
- `wakterm agent adopt`: adopt an existing pane as an agent with explicit metadata
- `wakterm agent adopt-detected`: promote a detected harness pane into persistent agent metadata
- `wakterm agent promote-codex`: promote an adopted remote Codex TUI into managed app-server metadata
- `wakterm agent list`: list adopted and detected agent panes
- `wakterm agent watch`: stream latest observer-backed harness messages
- `wakterm agent inspect`: inspect a single adopted or detected agent
- `wakterm agent output`: read experimental normalized agent output for shadow comparison
- `wakterm agent events`: read durable normalized Agent API v1 events
- `wakterm agent turns`: list finished agent turns since a time or since a named reader last looked
- `wakterm agent capabilities`: print versioned Wakterm Agent API capabilities
- `wakterm agent catalog`: print the narrow Agent API catalog
- `wakterm agent caller`: print the catalog entry of the agent this command runs for, and the tab its pane is in
- `wakterm agent approval`: resolve an exact pending agent approval or question form
- `wakterm agent send`: send a prompt to an agent pane with optional return correlation
- `wakterm agent request`: inspect, stream, or cancel durable agent return requests
- `wakterm agent remind`: schedule messages that the mux sends to an agent later or on a repeat
- `wakterm agent interrupt`: stop the turn an agent is running
- `wakterm agent set`: attach agent metadata to a pane
- `wakterm agent clear`: remove agent metadata from a pane

See also:

- [Agent Harness Lifecycle](../../agent-lifecycle.md)
- [Agent Prompt Submission and Final Responses](../../agent-send.md)
- [Agent API v1 Contract](../../agent-api/v1/index.md)
- [Experimental Agent Output Shadow Page](../../agent-output.md)

## `wakterm agent start`

Starts a supported harness in the current pane, a new split, a new tab, or a new window.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-start--help.txt" %}
```

Examples:

```sh
# Start Codex in a new tab
wakterm agent start codex --new-tab

# Start Claude in a split pane to the right
wakterm agent start claude --right --percent 50

# Start Gemini in a specific working directory
wakterm agent start gemini --cwd /code/project
```

## `wakterm agent launch codex`

Launches Codex as a mux-supervised app-server TUI. The mux manages the app-server connection over a private Unix socket while the pane runs the native Codex TUI.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-launch-codex--help.txt" %}
```

When run inside a Wakterm pane, the command runs the native TUI in the current pane and returns to the shell when Codex exits. Use `--new-tab` when running outside Wakterm or when a separate tab is desired.

A new-tab launch returns only after the mux confirms that the native Codex frontend is attached. Wakterm preflights fresh-thread attachment before creating the pane, removes the pane if frontend startup does not complete, and reports the originating app-server or frontend error.

Examples:

```sh
# Launch in current pane
wakterm agent launch codex

# Launch in a new tab
wakterm agent launch codex --new-tab

# Resume an exact Codex thread UUID
wakterm agent launch codex --resume 12345678-1234-1234-1234-123456789abc

# Override the model and reasoning effort
wakterm agent launch codex -- --model gpt-6-astra -c 'model_reasoning_effort="high"'
```

Managed launches accept the `model_reasoning_effort` config key because Wakterm applies it to both the app-server thread and native TUI. Other `-c` or `--config` overrides remain rejected because process-wide and thread settings could otherwise disagree.

## `wakterm agent list`

Lists adopted and detected agent panes.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-list--help.txt" %}
```

By default, `agent list` prints a compact table. Use `-v` for verbose details including turn state and launch command, `-f` to follow updates, or `--format json` for JSON output.

```sh
# Compact table
wakterm agent list

# Verbose table
wakterm agent list -v

# Stream live updates
wakterm agent list -f

# JSON output
wakterm agent list --format json
```

## `wakterm agent watch`

Streams latest observer-backed harness messages across adopted and detected panes.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-watch--help.txt" %}
```

Output formats:

```sh
# Tab-separated streaming output
wakterm agent watch

# JSON lines output
wakterm agent watch --format json
```

## `wakterm agent inspect`

Inspects detailed runtime and metadata state for a single agent.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-inspect--help.txt" %}
```

```sh
wakterm agent inspect zola
```

## `wakterm agent adopt` and `adopt-detected`

Adopts an existing pane or promotes a detected harness pane into persistent agent metadata.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-adopt--help.txt" %}
```

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-adopt-detected--help.txt" %}
```

## `wakterm agent promote-codex`

Promotes an adopted Codex TUI that is already connected to the current mux-owned app-server. The command requires the exact live thread UUID and fails without changing metadata if the pane process, thread, or socket does not match.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-promote-codex--help.txt" %}
```

```sh
wakterm agent promote-codex wakterm_codex --thread 01a02767-c120-77b2-88a1-4e17c93a7549
```

## `wakterm agent turns`

Lists the agent turns that finished since a time, since a named reader last looked, or both, grouped by agent with the newest activity first. Each agent shows its number of turns, their outcomes, and the opening lines of its latest final message.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-turns--help.txt" %}
```

`--since` takes a duration ago (`90s`, `30m`, `2h`, `1d`), a clock time at its most recent occurrence (`5am`, `5:30pm`, `17:00`), or an RFC 3339 timestamp, and lists the turns whose final event was observed since then.

`--reader NAME` lists the turns after that reader's saved position in the event log and then saves the position it reached, so each look shows only what is new to that reader, and readers with different names never move each other's position. With `--peek`, the position is not saved. A reader's first look covers the last 24 hours unless `--since` is given; with both, a turn must be after the position and since the time. Positions are saved per reader in Wakterm's data directory on the machine that runs the command. If the event log no longer keeps some events after a reader's position, the output says that turns may be missing.

`--full` shows every turn's full final message, and `--format json` prints the same report as JSON, with `after_sequence` and `through_sequence` giving the range of the event log it read.

```sh
# Turns since 5am today, or since yesterday's 5am if it is not yet 5am
wakterm agent turns --since 5am

# What is new since this reader last looked
wakterm agent turns --reader voice

# The same, as JSON with every final message in full, without saving the position
wakterm agent turns --reader voice --peek --full --format json

# One agent's turns in the last two hours
wakterm agent turns --since 2h --agent concord_claude
```

## `wakterm agent send`

Sends a message to an agent and prints a JSON receipt. `--mode` says when an agent whose turn is running reads it: after its current step (`steer`, the default), not until the turn ends (`idle`, which answers `busy` meanwhile), or at once, by stopping the turn (`now`). [Agent prompt submission](../../agent-send.md) describes the modes, the receipt and what each harness supports.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-send--help.txt" %}
```

For idle Agy, Claude, and Codex agents, `--mode idle --return-final` enables durable asynchronous return correlation.

```sh
# Send prompt to an agent pane
wakterm agent send zola "Run test suite"

# Asynchronous prompt with durable return correlation
wakterm agent send zola --mode idle --return-final "Refactor module"

# Stop what the agent is doing and have it read this at once
wakterm agent send zola --mode now "Stop: that command targets the wrong host"

# From an orchestrator: this exact process, at most once
wakterm agent send zola --mode idle \
  --incarnation INCARNATION_ID \
  --request-id REQUEST_UUID \
  "Complete task"
```

## `wakterm agent request`

Manages durable agent return requests created with `--return-final`.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-request--help.txt" %}
```

### `wakterm agent request get`

Views details for a specific return request by ID.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-request-get--help.txt" %}
```

### `wakterm agent request watch`

Streams terminal return request events.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-request-watch--help.txt" %}
```

### `wakterm agent request cancel`

Cancels an in-flight return request.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-request-cancel--help.txt" %}
```

## `wakterm agent remind`

Schedules messages that the mux sends to an agent at a time, after a delay, or on a repeat. Agents use reminders for their timed wakeups instead of timers inside the harness, such as Claude's `/loop` or ScheduleWakeup. A reminder arrives as input through Wakterm, like `wakterm agent send`, so it reaches an agent even while the agent is idle and frozen.

Reminders are stored by the mux and survive mux restarts. A reminder that came due while the mux was not running is sent once when it starts, and a repeating reminder then continues one interval later instead of sending every missed repeat. A reminder waits while its agent is not running or has a dialog open, and its `last_error` says why.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-remind--help.txt" %}
```

### `wakterm agent remind add`

Schedules a message. Give the first time with `--at`, as an RFC 3339 time, or with `--in`, as a delay such as `10m`. `--every` repeats the message at that interval until it is cancelled, and alone it starts one interval from now.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-remind-add--help.txt" %}
```

```sh
# Check the build in 20 minutes
wakterm agent remind add reviewer "Check whether the CI run finished." --in 20m

# Every hour, starting now plus one hour
wakterm agent remind add monitor "Check the queue and report anything stuck." --every 1h
```

### `wakterm agent remind list`

Prints the scheduled reminders as JSON, soonest first.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-remind-list--help.txt" %}
```

### `wakterm agent remind cancel`

Cancels a reminder by the `id` that `add` and `list` print.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-remind-cancel--help.txt" %}
```

## `wakterm agent events`

Reads durable normalized Agent API v1 events.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-events--help.txt" %}
```

```sh
wakterm agent events --after 0 --limit 100
wakterm agent events --after 0 --limit 100 --follow
```

`--follow` keeps one mux connection open and writes each page as one JSON line.
It drains retained pages without delay and holds one bounded request at the
stream head until a durable commit or `--wait-ms` timeout. It exits after a
`cursor_too_old` page so the consumer can take a fresh catalog snapshot.

## `wakterm agent capabilities` and `catalog`

Prints Agent API capabilities and the current narrow agent catalog.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-capabilities--help.txt" %}
```

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-catalog--help.txt" %}
```

## `wakterm agent approval`

Resolves one advertised choice for an exact pending approval: a managed Codex command approval or question, or a Claude question with a single choice (`user_question`). The request ID, agent ID, incarnation, and choice come from the corresponding `approval_requested` Agent API event. Replayed or replaced requests fail instead of sending terminal input.

A Claude question form with several questions or multi-select answers is reported as a `user_question_form` event, which advertises no choices. Every Claude question event carries its `questions`, and any Claude question can be resolved with `--choice submit` and `--answers`, or with `--choice chat` or `--choice cancel`; the [Agent API](../../agent-api/v1/index.md) describes the answer format and the checks Wakterm makes while entering it.

```sh
wakterm agent approval --request-id REQUEST_ID --agent-id AGENT_ID --incarnation INCARNATION_ID --choice CHOICE_ID
wakterm agent approval --request-id REQUEST_ID --agent-id AGENT_ID --incarnation INCARNATION_ID \
  --choice submit --answers '[{"question":0,"choices":["option_2"]}]'
```

## `wakterm agent interrupt`

Stops the turn an agent is running, on every harness whose screen names the key that does it, and prints a JSON receipt whose `status` says whether the turn ended.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-interrupt--help.txt" %}
```

```sh
wakterm agent interrupt zola
```

## `wakterm agent set` and `clear`

Attaches or removes agent metadata for a pane.

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-set--help.txt" %}
```

```console
{% include "../../generated/cli-help/cmd-synopsis-wakterm-agent-clear--help.txt" %}
```
