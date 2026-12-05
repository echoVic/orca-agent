# Unreleased

## Changes

### Recurring tasks

- **Ask Orca to do something on a timetable.** The main agent proposes a recurring task with its `schedule` tool: every so many minutes, hours or days, or at a time of day on chosen weekdays. You confirm each new task and each proposed update on a card that shows the name, the timetable, the next three runs, the mode and the prompt. The card opens in every approval mode, and Orca saves the proposal only when you confirm it.
- **Each run is a new agent.** A run starts with the task's prompt and knows nothing of the conversation. It cannot ask you anything: an operation that would need your approval ends the run as failed. Its report appears as a note in the conversation and does not start a turn; the agent reads it with its next request.
- **Two modes.** `auto-edit` runs edit files in the project, and their shell commands have no network. `full-auto` runs have full access; the card says so in a line of its own.
- **`/schedule` lists alarms and recurring tasks together.** For the selected task, `Ctrl+S` pauses or resumes it, `Ctrl+R` runs it now and `Ctrl+D` deletes it; its history is kept. The dock shows the next alarm or run and how many more are waiting.
- **A run under way is one of the agents.** It stands in `/agents`, in the dock and in the console's Overview as `<task name> · scheduled`. Open it to read along or send it a message, and stop it as you stop an agent; a stopped run is recorded as interrupted, not as failed.
- **A task pauses itself after failed runs.** By default, after three failed runs in a row; the dock says so, and `/schedule` resumes it. By default a run is stopped after 30 minutes.
- **New runs start only while their conversation is open in the terminal UI.** When you reopen the conversation, each active task makes up at most one missed run. Leaving the conversation, by `/new`, `/fork`, opening another one or quitting, stops its runs under way.

## Fixes

- **`/compact` works again.** In Orca 0.5.25 through 0.5.32, compaction failed when it kept a tool result. After a successful compaction, subsequent messages failed when the provider updated the token count. You can now continue the conversation after compaction.
- **Open a compressed archived conversation with `--resume <id>`.** You can also reopen the same archived conversation more than once.

## Compatibility

- **`orca exec`, the app server, ACP and the daemon have no recurring tasks.** In the terminal UI, the built-in `schedule` tool replaces any configured external tool named `schedule`.
- **Orca 0.5.25 through 0.5.32 open a conversation saved with recurring tasks and ignore them.** Its tasks do not run there, and they are still there when a newer version opens it again. Older versions refuse to open it.
- **`orca storage` keeps the conversations of runs**, even when their task's conversation has been deleted.

Threads search and the Review actions are in the [v0.5.33 release notes](v0.5.33.md).
