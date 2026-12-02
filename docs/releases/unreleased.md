# Unreleased

Messages and `/stop` in a subagent's conversation are in the [v0.5.30 release notes](v0.5.30.md).

## Terminal console

- Press `Ctrl+T` to switch between the conversation and the console. Press `Ctrl+O` in a command panel to expand it into a console page. The layout adjusts as the terminal changes size.
- Search saved conversations by project in Threads. Select one to preview it, and press `Enter` to switch when available. Other-project and saved agent conversations open as read-only previews.
- Use Details to read working-tree diffs, find the latest plan, and see usage for completed foreground turns.

## Alarms

- Ask Orca to check something later and the main agent can set an alarm for itself, from 1 minute to 7 days ahead. A due alarm wakes the conversation with an `Alarm due` row, or reaches the running turn at its next step. Alarms fire only while the conversation is open in the terminal UI; an overdue one fires when the conversation is resumed.
- A turn that is waiting for a background agent does not hold a due alarm back: the alarm reaches it on time, and the agent's reply says which alarm fired before acting on it.
- The `alarm` tool's row says what was asked (`in 5 min · <note>`, `cancel a3`, `list`), and the tool can be called in plan mode.
- The tasks dock shows the next alarm. Use `/schedule` to list and search pending alarms, and `Ctrl+D` to cancel one.
- After 20 alarm wakes in a row without a message from you, alarms are held until you send a message or press `Enter` in `/schedule`.

## Compatibility

- In the terminal UI, the built-in `alarm` tool replaces any configured external tool named `alarm`.
- Orca 0.5.25 through 0.5.30 open a conversation saved with alarms and ignore them. Older versions refuse to open it.
