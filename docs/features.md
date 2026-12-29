---
hide:
  - toc
---

## wakterm Focus

wakterm keeps the core WezTerm terminal foundation, with extra focus on multiplexer reliability, persistent layouts, and agent-driven workflows.

- Persistent layouts: auto-save and restore tabs, split trees, working directories, titles, and active-tab selection across mux server restarts and reboot
- Manual layout snapshots via `wakterm cli save-layout` and `wakterm cli restore-layout`
- [Pane-local shell history](shell-integration.md#pane-local-history) that survives mux restarts, with shell integration loaded automatically into bash, zsh, fish, and Wsh
- First-class [agent harness panes](agent-lifecycle.md) for Agy, Claude, Codex, Devin, endchat, Gemini, Grok, Muse, OpenCode, Pi, Qwen Code, and ZCode
- Automatic agent detection and cached session adoption
- Exact-session restoration for Agy, Claude, Codex, Devin, endchat, Gemini, Grok, Muse, OpenCode, Pi, Qwen Code, and ZCode across mux restarts and system reboot, with [optional resumption of the turns a restart interrupted](reference/config/resume_interrupted_agent_turns.md)
- Supervised Codex app-server TUI via `wakterm agent launch codex`
- [Measured idle overhead](headless-mux-benchmark.md): 34.44 MiB PSS to restore and hold 20 workspace tabs and 7 shell splits, with 0.0016% of one core
- [Shared Codex app-server benchmark](codex-app-server-benchmark.md): 46.4% less PSS and 89.2% less idle CPU across 20 Codex TUIs
- Versioned [Agent API v1](agent-api/v1/index.md) with capability negotiation, catalog, caller resolution, authoritative prompt admission, approval and question-form resolution, and durable event streams
- [Idle agent freezing](reference/config/agent_idle_freeze.md) on Linux and Windows to swap out inactive Claude sessions, paired with mux-delivered [agent reminders](cli/reference/agent.md#wakterm-agent-remind) (`wakterm agent remind`)
- [Hidden tabs and dedicated tab navigator](reference/lua/keyassignment/ShowTabNavigator.md) (`Alt-E` or `Ctrl-Shift-E` / `Cmd-E`, `Ctrl-Shift-S` / `Cmd-Shift-S`, and `Ctrl-H` in the navigator)
- Live [activity-order tab sorting](reference/lua/keyassignment/ToggleTabActivityOrder.md) (`Ctrl-Shift-B`), [unparking hidden tabs when their agent's turn ends](reference/lua/keyassignment/ToggleUnparkOnTurnEnd.md) (`Ctrl-Shift-Alt-B`), [shrinking overflowing tab titles](reference/config/tab_titles_shrink_to_fit.md) down to their harness icon, and `Alt-1..9` tab switching
- Attention queue navigation with [ActivateNextTabNeedingAttention](reference/lua/keyassignment/ActivateNextTabNeedingAttention.md), newest first and skipping hidden tabs, and [ActivateOldestTabNeedingAttention](reference/lua/keyassignment/ActivateOldestTabNeedingAttention.md) from the queue's other end
- Agent attention indicators with subtle icon pulse, working-tab activity marker, optional dimming of working or already-reviewed agent tabs, and shared turn review acknowledgement across clients
- Automatic tab naming from active agent directories with collision disambiguation
- Native harness icons and generated per-tab background colors in the tab bar
- Live agent progress with `wakterm agent watch` and `wakterm agent list -f`
- Prompt submission and interrupt flows that keep the real harness UI in the pane, set aside idle Claude drafts, and refuse to type over active user input
- Multi-client multiplexer synchronization with server authority, explicit resize origin tracking, and reconnect tab order reconciliation
- Reliable split and spawn sizing so panes agree on the same layout across clients
- User-set tab titles are preserved instead of being overwritten by terminal escape sequences

## Core Terminal Features

- Runs on Linux, macOS, and Windows
- [Multiplex terminal panes, tabs and windows on local and remote hosts, with native mouse and scrollback](multiplexing.md)
- Tabs, panes, and multiple windows, with keyboard-driven navigation
- [SSH client with native tabs](ssh.md)
- [Connect to serial ports for embedded and Arduino work](serial.md)
- Connect to a local multiplexer server over unix domain sockets
- Connect to a remote multiplexer using SSH or TLS over TCP/IP
- [Searchable Scrollback](scrollback.md) with keyboard navigation and search mode
- Hyperlinks, shell integration, and dynamic status areas
- Ligatures, Color Emoji, font fallback, and true color with [dynamic color schemes](guides/configuration/appearance.md)
- Configuration via a [configuration file](guides/configuration/files.md) with hot reloading
- iTerm2-compatible image protocol support and built-in [imgcat command](imgcat.md)
- Kitty graphics support
- Sixel graphics support

<video width="80%" controls src="screenshots/wakterm-tabs.mp4" loop></video>
