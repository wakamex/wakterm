# `continue_agent_turns_after_limit = true`

When a usage limit stops an agent's turn and its error says when the limit resets, the mux server sends the agent the prompt "Your previous turn stopped at a usage limit, which has now reset. Continue the task from where you stopped." 30 seconds after the reset. This works for [Devin](https://cli.devin.ai/docs) with its agent running in the pane's own process, Devin's default, on Linux. It covers Devin's free model limit and its request rate limit.

The continued turn spends quota without anyone at the terminal. Set this to `false` to leave a stopped agent waiting for you:

```lua
config.continue_agent_turns_after_limit = false
```

The prompt is sent only if the turn the limit stopped is still the latest one in the pane's session, so any input the agent took since cancels it. It goes through prompt admission, so it is typed only into an agent that is idle with an empty input box. The server retries for an hour after the reset while the agent is not ready, as while its input box holds a draft. A stop is remembered across a restart of the mux server.

An agent that stops at a limit again waits for the next reset. After 10 such prompts in a row without a completed turn or other input, the server stops asking. Its log records each agent it asked to continue.
