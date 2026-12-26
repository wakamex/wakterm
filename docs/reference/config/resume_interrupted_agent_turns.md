# `resume_interrupted_agent_turns = false`

When the mux server restarts, as after a reboot or an update, it restores each agent's session, but an agent that was working on a turn comes back waiting for input with that turn unfinished. Set this to `true` to have the restarted server send each such agent the prompt "Wakterm's mux server restarted, which interrupted your turn. Continue where you left off." once the agent is restored and ready for input.

The prompt goes through prompt admission, so it is typed only into an agent that is idle with an empty input box. The server retries for up to 10 minutes while the agent is not ready, then gives up and logs why. The server's log records each agent it resumed.

Messages a Claude agent had queued during that turn and not read are sent with the prompt. If other input reaches the agent first, it already has a turn to work on, so it is not asked to continue the old one, and the unread messages are sent on their own, into the running turn if there is one.

An agent counts as interrupted when the last session save before the restart saw it working on a turn. A turn that ended before that save is not resumed.

A Claude or agy agent that was waiting for the user to answer a question it asked, with Claude's AskUserQuestion tool or agy's `ask_question`, comes back with the question closed. With this setting, it is sent "Wakterm's mux server restarted while you waited for the user's answer to your question, which closed it unanswered. Ask it again." the same way.

```lua
config.resume_interrupted_agent_turns = true
```
