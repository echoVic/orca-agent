# Alarms and Recurring Tasks Design

- Date: 2026-12-01
- Status: every section approved in conversation with the owner on
  2026-12-01, and the written document approved the same day. Amended the
  same day after the stage 1 research: see "Amendments after the stage 1
  research", which wins over the earlier text where they differ. A13 was
  added on 2026-12-02 after the console merged, and A14 the same day after
  stage 1's probes
- Baseline: `main` at `38cfcd2e` (v0.5.30)
- Depends on: PR #208 (the console) for stage 3's edit form only
- Evidence: two read-only readings of the code at the baseline (what exists
  for a personal agent to build on; which mechanisms a scheduler can reuse),
  and readings of the scheduling documentation of OpenClaw, Hermes Agent,
  Grok Bot, OpenAI Dots and Claude Code on 2026-12-01. Nothing here has been
  run. The section "Facts the plan must confirm first" lists what the code
  readings claim and this design relies on.

## Where this sits

The owner wants a personal agent mode for Orca: named, long-lived agents on
the person's own machine that keep working when the terminal is closed, with
the TUI as the window onto them. The agreed route is not to build that in
one step. Orca gains, one at a time, the abilities that mode needs, and each
ships as something useful in today's Orca:

1. **alarms and recurring tasks** (this document);
2. memory of an agent's own;
3. permissions granted per agent;
4. an inbox of requests that wait for the person, with notifications;
5. named agents that outlive a turn;
6. the daemon as the home of all of it.

Decisions already taken for the later steps that shape this one: agents will
be a roster of peers with a default one that receives what is not addressed
to anyone; conversations will carry who said what to whom, so that several
agents and the person can later share one; the first channels are the TUI and
desktop notifications, behind an interface other channels can join.

## Purpose

An agent can leave work and come back to it at a set time without polling,
and a person can have something done on a timetable without asking each
time.

- An **alarm** is set by the agent for itself: "in 20 minutes, look at CI run
  123". When it is due, the conversation that set it takes a turn with the
  context it had.
- A **recurring task** is asked for by the person and created by the agent:
  "every weekday at 9:00, summarise yesterday's commits". Each time it is
  due, a fresh agent does the work and reports only when there is something
  to say.

Both belong to the conversation that created them, are saved with it, and
run while that conversation is open in a TUI. Closing the TUI pauses them.
That limit goes away, with no change of format, when the daemon becomes the
home of conversations.

## Decisions taken with the owner

| Question | Decision |
| --- | --- |
| Scope | Alarms and recurring tasks, on one scheduler. Checks that run a command without the model are left out until use shows they are missed. |
| Where the work runs | An alarm wakes its own conversation. A recurring task starts an independent agent for each run. |
| Who owns them | The conversation. Saved with it, restored on resume. |
| Missed while closed | An overdue alarm fires at once on resume and says how late it is. A recurring task that missed runs makes up one. |
| Who may create | The agent sets alarms freely within limits. Creating or changing a recurring task needs the person's confirmation. A recurring task's agent cannot create either. |
| Mode of a recurring task | `auto-edit` or `full-auto`, never `plan`. `auto-edit` unless the person chooses `full-auto`. Fixed by the confirmation; it does not follow the main conversation's mode. |
| What needs asking | Refused in a recurring task's run, and reported. Nothing waits for an answer and nothing is allowed by timeout. |
| Run records | Kept for good. The system deletes none. |
| Editing | The confirmation card has no editing. The person edits a task, its prompt and mode included, in the `/schedule` page's form. |
| Implementation | The scheduler lives in the runtime. A recurring task's agent is started by the runtime, not through a turn of the main model. |

## What the person sees

**An alarm.** The agent says it will look again in 20 minutes and ends its
turn. The tasks dock gains a row, `⏰ 14:32 · look at CI run 123 · 2 more`.
At 14:32 a system note appears in the conversation (`Alarm: look at CI run
123 · set 14:22`) and the agent takes a turn. It may set another.

**A recurring task.** The person asks for a daily summary. The agent calls
the tool and a confirmation card opens: the name, the timetable in plain
words, the next three run times, what each run does, the mode and the model.
Confirm or refuse; to change something, refuse and say what. After that, at
each due time an agent appears in the Agents panel, labelled with the task's
name. If it has a report, the report appears in the main conversation as a
message marked with its source (`Recurring task "Daily commit summary" ·
09:00`), from which that run's conversation can be opened. If it has
nothing, only the task's history gains a line.

**`/schedule`.** A command page that lists the conversation's alarms and
recurring tasks with the next time and the last result. A task can be
paused, resumed, run now and deleted; its notes and its history can be
opened, and any run's conversation from there. In stage 3 the page gains a
form that edits a task.

**Notifications.** When the TUI is not in front, a desktop notification is
sent for a report, for a task paused after repeated failures, and for
alarms held after the limit on unattended wakes.

## Alarms

### Setting

The main conversation's model has a tool, `alarm`, with the actions `set`,
`cancel` and `list`. `set` takes a delay or a local time, and a note: one or
two sentences the agent writes for itself, saying what to do when woken. The
note matters because the context may have been compacted by then.

Only the main conversation has the tool. Subagents and side conversations do
not: a subagent ends with its turn and has no later to be woken in. Agents
that outlive a turn are a later step.

### Firing

- **The conversation is idle.** The runtime starts a turn, as it does when a
  subagent's result wakes its parent. The turn opens with a system message:
  the alarm's id, its note, when it was set, when it was due, and how late
  it is if it is late.
- **A turn is running.** No turn is started. The notice reaches the running
  agent at its next settled tool boundary, by the path a subagent's result
  takes.
- **It waits** while a prompt of the person's is queued, while an approval
  or a question waits for the person, while a goal blocks, and while no TUI
  is attached to the conversation. It fires when the last of these clears.
- **The person is typing.** That is not waiting. The alarm fires, the draft
  stays, and Enter queues or steers as it does today. The runtime does not
  see the composer, and a subagent's result behaves the same way.
- **Several are due together**, or an alarm and a subagent's result: one
  turn carries all the notices, alarms in the order they were due.

A delivered alarm is removed from the list. The conversation holds its
notice.

### The limit on unattended wakes

A turn woken by an alarm may set another alarm. That is the intended way to
look again later, and it is also a loop that spends money with nobody
watching. The runtime counts alarm-started turns since the person's last
message in the conversation. After 20, the next due alarm does not fire: it
is held, the dock and `/schedule` say so, and a notification is sent. Any
message from the person, or "continue" in `/schedule`, resets the count and
releases what is held.

### Resume, fork, leaving

On resume, once a TUI is attached, every overdue alarm is delivered in one
turn, each saying how late it is. A machine that slept is treated the same
way on waking. `/fork` copies no alarms and no recurring tasks. `/rewind`
changes neither. Leaving a conversation that has any pending shows one line
saying they pause until it is resumed.

## Recurring tasks

### Creating and changing

The main conversation's model has a tool, `schedule`, with the actions
`create`, `update`, `pause`, `resume`, `run_now`, `delete` and `list`.

- `create` and `update` open the confirmation card and take effect only when
  the person confirms. The card shows the whole task as it would be after
  the change.
- `pause`, `resume`, `run_now` and `delete` need no confirmation: none of
  them adds standing work that was not confirmed before.
- A change made by the person in the `/schedule` form takes effect when
  saved, with no card: the person is the one who confirms. Choosing
  `full-auto` there shows the same warning line the card does.
- A change applies from the next run. A run under way is not affected.

A task has: a name; a timetable; a prompt; a mode; optionally a pinned
model; a time limit for one run; its state (active, paused, deleted); a
field reserved for the fine-grained grants of a later step.

### Timetables

Two forms, in the machine's local time zone:

- **every** N minutes, hours or days, N minutes being at least 5. The next
  run is counted from the start of the last.
- **at** a time of day, on every day, on weekdays, or on named days of the
  week. A time that does not exist on a day the clocks change moves to the
  next minute that does; a time that occurs twice runs once.

There are no cron expressions. The two forms cover what people say, and the
rest of cron costs more in parsing and testing than it returns. When the
system time or zone changes, the next run is computed again from the rule.

### A run

When a task is due, the runtime starts an agent directly. No turn of the
main model is spent. The agent starts with a fresh context and is given:

- the task's prompt;
- the task's notes;
- this run's due time, and whether it makes up a missed run;
- the last run's time and outcome;
- standing instructions: do the work; keep the notes current; report only
  what the person would want to read, and say so when there is nothing.

It runs in this process like any subagent the TUI starts, appears in the
Agents panel, and has a conversation the person can open, message and stop.

**Notes.** One text of at most 8 KiB per task. The run reads it at the start
and replaces it with the tool `schedule_notes_write`. A tool of its own,
because an ordinary file write would meet the edit policy with nobody to
ask. The person can open and edit the notes in `/schedule`.

**How a run ends.**

| Outcome | When | What the person sees |
| --- | --- | --- |
| report | The agent ends with a final message. | The message, in the main conversation, marked with its source. A notification if the TUI is not in front. |
| nothing | The agent calls `schedule_nothing_to_report` before it ends. | A line in the task's history. |
| failed | An error, the time limit, or an operation that needed asking. | A report saying where it stopped and why. |
| skipped | The previous run of the same task was still under way, or no agent slot was free. | A line in the task's history. |
| interrupted | The TUI quit during the run. | A line in the task's history, on resume. |

Silence has to be asked for. An agent that says nothing either way has
reported, so a result is never dropped by omission.

**A report does not wake the main agent.** It is written into the main
conversation's history as a system delivery, marked as a recurring task's
report and not an instruction from the person, and shown as an item of its
own. The main model reads it at its next turn, or at the next tool boundary
of a turn already running. The person who wants the main agent to act on it
says so.

**Limits on a run.** One run may take 30 minutes, after which it is stopped
and counts as failed. After 3 failed runs in a row the task pauses itself
and a notification is sent. `skipped` and `interrupted` are not failures.
Both numbers can be set per task.

**The main conversation being busy does not delay a run.** A run needs no
turn of the main model. Runs pause only while no TUI is attached.

### Missed runs

On resume, or on waking from sleep, a task whose due time has passed runs
once, marked as making up a missed run, and then follows its timetable.
However many runs were missed, one is made up.

### Records

Nothing the system does deletes a run record.

- Each run appends one line to the task's history: run id, due time, start,
  end, outcome, reason, duration, tokens and cost, the run's conversation,
  and whether it made up a missed run. The file is append-only.
- Each run's conversation is kept and can be opened. Older ones are
  compressed by the existing archive of sessions.
- `/schedule` shows the 20 latest runs and pages back to the first. It also
  shows how much disk a task's records take.
- Deleting a task marks it deleted. Its history stays and is listed under a
  filter. "Clear history" is a separate action on a task, with a
  confirmation, and is the only thing that removes records.
- `orca storage` does not select the conversations of recurring tasks' runs
  for deletion unless it is given `--include-scheduled-runs`.

Not in this version: pausing a task because the person has ignored it for
long. Tasks run only while the person has the TUI open. That rule belongs
with the daemon.

## Permissions

An alarm-woken turn is a turn of the main conversation. It has the main
conversation's mode at that moment, and an operation that needs approval
waits for the person as it does today. Nothing new applies to it.

A recurring task's run has nobody to ask.

1. **A task carries a mode: `auto-edit` or `full-auto`.** `plan` is not
   offered, and neither is `suggest`, which works by asking. `auto-edit` is
   the default. The mode is on the confirmation card; changing it is a
   change to the task. Choosing `full-auto` shows: `Unattended, with full
   access: this task can push code, use the network and run commands outside
   the sandbox.`
2. **The mode is the task's own.** It comes from the person's confirmation
   and does not follow the main conversation. Entering `plan` in the main
   conversation does not stop or narrow the tasks.
3. **What needs asking is refused.** A rule that says `prompt`, a request to
   extend the sandbox, an MCP tool with no saved allowance: each is refused
   at once, and the run ends `failed` with the operation named. Nothing is
   queued and nothing is allowed by timeout. Configured `deny` rules apply
   as everywhere.
4. **Tools a run does not have:** `alarm`, `schedule`, the `subagent` tool,
   and computer use.
5. **The model is the person's choice.** A run uses the main conversation's
   model at the time of the run unless the task pins one. The pin is on the
   card and in the form. The agent can propose a pin in `create` or
   `update`, which the person confirms; it cannot change one otherwise.

Why `auto-edit` by default when the TUI itself starts in `full-auto`: a
recurring task reads outside content (issues, web pages, review comments)
with nobody watching. If that content carries instructions, a person at the
terminal can see the agent go wrong and stop it. Unattended, nobody does. In
the sandbox the worst outcome stays inside the project directory, where git
shows and undoes it.

Left for later steps, and accepted for this version: no grant finer than the
two modes (such as "may push to `fix/*` and open a pull request, may not
merge"), and no queue of refused operations waiting for the person.

## Storage

- The list of alarms and recurring tasks is saved in the conversation's own
  record file as a snapshot record, the latest winning, the way the prompt
  queue is saved. It carries a version.
- The snapshot is written as a record that older versions may skip, so an
  Orca from 0.5.25 on that does not know it still opens the conversation,
  without its alarms and tasks.
- Each recurring task has a directory beside the conversation's task
  records, `task-sessions/<session>/schedules/<task-id>/`, with `notes.md`
  and `runs.jsonl`.
- Due times are stored as instants together with the rule they came from.
- Only the process that holds the conversation fires anything, by the
  ownership that exists today. The same conversation open in two TUIs runs
  nothing twice.
- Every record names its owner, today always the conversation. A later step
  puts an agent there.

## Interface

- **`/schedule`**: a command surface of the family of `/workflows`. In the
  console of PR #208 it is a page of the centre column, with a task's
  details, and in stage 3 its form, in the right column.
- **Tasks dock**: one row when anything is pending, the nearest first and a
  count of the rest. A held alarm and a paused task say so.
- **Confirmation card**: the existing tool-approval interaction with a
  preview. Confirm or refuse.
- **Report item**: an item of the main conversation with an origin of its
  own, in the live display and in the one rebuilt after a resume.
- **Agents panel**: a run is an agent, labelled with the task's name and
  `scheduled`.
- **Notifications**: the existing desktop notification on macOS and Linux.
  Windows has none today and gets the terminal's own notice.

`orca exec`, the app server, ACP and a TUI attached to a daemon do not offer
the tools and fire nothing. A conversation with alarms or tasks that is
opened there keeps them saved.

## How it sits in the runtime

This section follows the code readings. File names are where the readings
found each mechanism.

- **The clock.** A scheduler value owned by the conversation's actor holds
  the next due instant. The actor's idle `select!` gains an arm that sleeps
  until it, like the arm for reservation expiry (`runtime_host.rs`,
  `wait_for_surface_transition_retry`). All reads of the time go through a
  clock that tests can set. The actor has no such clock today.
- **Alarm wake.** A third idle hook beside the wake for finished children
  and the drain of the prompt queue (`try_wake_for_finished_child_results`,
  `try_drain_prompt_queue`), under the same gates, calling
  `start_runtime_turn_on_surface` with `RuntimeStartedTurn`. The notice is a
  system delivery (`append_system_delivery_once`), which removes duplicates
  by exact content, so the text includes the alarm's id.
- **A wake with its own origin.** Today's runtime-started wake is recorded
  as a user turn that the TUI recognises by matching a string. Alarms and
  reports get origins of their own in `SurfaceItemOrigin` rather than a
  second string to match.
- **Starting an agent with no turn.** The new piece. A subagent's launch
  today needs the fence of the turn that asked for it and an activity
  ingress bound to that fence; without them the launch is refused and no row
  appears. This design adds an owner for a run started by the scheduler,
  beside `Generation` and `DetachedTask` in `SurfaceSubagentOwner`, and an
  ingress that is not bound to a turn. `AgentController::launch` already
  needs only the host, the thread ids and the registry. This is also what an
  agent that outlives a turn will need.
- **A run's mode.** A child inherits its parent's mode and rules today. A
  run is started with the task's mode, and with the handler that refuses
  what would need asking, which kept children already have
  (`RefusingApprovalHandler`).
- **Tools.** The tools are registered as built-ins and run in the runtime.
  Subagent roles hold allow-lists, so a new tool is absent from them unless
  added. A run's role is the general one with `schedule_notes_write` and
  `schedule_nothing_to_report` added and `subagent` removed.
- **Saved state.** A new `SessionRecord` snapshot variant, restored in the
  actor's constructor as the prompt queue's is.

The contract between the runtime and the TUI changes (a new owner, new item
origins, new events for the list), so the surface contract validator's
inventory changes with it.

## Limits and defaults

| Limit | Default | Set in |
| --- | --- | --- |
| Pending alarms per conversation | 20 | configuration |
| Alarm delay | 1 minute to 7 days | configuration |
| Alarm-started turns with no message from the person | 20 | configuration |
| Recurring tasks per conversation | 10 | configuration |
| Shortest interval | 5 minutes | configuration |
| Time limit of a run | 30 minutes | per task |
| Failed runs in a row before a task pauses | 3 | per task |
| Notes | 8 KiB | fixed |
| Runs shown before paging | 20 | fixed |

## Not in this change

- Checks that run a command on a timetable and wake an agent only on a
  condition.
- Triggers from events: webhooks, file changes, CI, new issues.
- A heartbeat, or an agent looking for work on its own when idle.
- Running with the TUI closed.
- Alarms for subagents and side conversations; subagents of a run.
- Grants finer than a mode; a queue of operations awaiting the person.
- Pausing a task the person has long ignored.
- Cron expressions; time zones other than the machine's.
- Editing on the confirmation card.
- `orca exec`, the app server, ACP and daemon-attached TUIs.

## Stages

Each stage ships alone.

1. **Alarms. Implemented on `feat/alarms`.** The `alarm` tool, wake gates,
   the `Alarm due` row, the dock row, saving and resume, the limit on
   unattended wakes, the settable clock, and `/schedule` for listing,
   searching, cancelling, and releasing a hold.
2. **Recurring tasks.** Starting an agent with no turn, timetables, the
   `schedule` tool and the confirmation card, a run's mode and tools, notes,
   outcomes, the report item, history, missed runs, the pause after
   failures. `/schedule` lists tasks with pause, resume, run now and delete.
3. **The whole `/schedule` page.** The edit form (after PR #208 merges),
   paging through history, opening a run's conversation, clearing history,
   disk use, notifications, `orca storage --include-scheduled-runs`, and the
   documentation.

### Run record (stage 1)

Run on 2026-12-02 in a real terminal (a pty, 150 by 50) with the debug build of
`9530a37b`, the real provider (`deepseek-flash`), and a throwaway `ORCA_HOME`
that was deleted afterwards. One conversation carried items 1 to 8.

- [x] Ask the agent to check something in 1 minute. The tool call showed
  `Alarm a1 set for 2026-12-02 09:12 (in 1 min). 1 pending.`, the dock showed
  `◷ 09:12 · <note>`, the row `Alarm due` appeared at 09:12, and the reply began
  `Alarm a1 fired on time.` before running the command of the note. The dock
  row was gone after the wake.
- [x] Set an alarm for 2 minutes, quit: the terminal printed the resume hint and
  `1 alarm pauses until this conversation is resumed.` Resumed 1 minute after
  the due time: the history, `Resumed saved conversation.`, `Alarm due`, then
  the reply, which began `Alarm a2 fired (1 minute late per the notice).`
- [x] Esc during a turn, 40 seconds before an alarm was due. Until the due time
  the dock kept `◷ 09:18 · <note>`; from then it read
  `◷ 1 alarm waiting for your next message` and nothing woke. The next message
  (`ok, carry on`) opened a turn whose reply began `Alarm a3 fired on time`.
- [x] `/schedule` listed `a4 · 09:49 (in 30 min) · check the build` and
  `a5 · Dec 5 09:19 (in 72 h 0 min) · review the release notes`. `Ctrl+D`
  opened `Cancel alarm a4?` with the note; Enter removed the row and the dock
  changed to `◷ Dec 5 09:19 · review the release notes`.
- [x] Plan mode. Asked plainly, the model wrote a plan for setting the alarm
  instead of setting it; told to call the tool, it did, with no approval asked.
  The wake a minute later ran and ended with the mode still `plan`.
- [x] An alarm due while a background agent ran. The agent's session file holds
  no alarm notice and no alarms record; the main one holds all five notices.
  Observed: the main turn stays open until the agent it started has finished,
  and an alarm that comes due meanwhile is not delivered until then. It reached
  the model with the agent's result, about 50 seconds after its due time, with
  no `Alarm due` row (a delivery into a running turn shows none).
- [x] The released 0.5.30 binary opened the conversation, showed no dock row,
  refused `/schedule` as an unknown command, and took a turn. Reopened in the
  new build, the dock showed `◷ Dec 5 09:19 · review the release notes`.
- [x] Cache. The requests of the four wake turns hit 97.6%, 98.4%, 97.8% and
  98.9% of their input tokens; the requests of typed turns in the same
  conversation hit 96.2% to 98.9%.

Also checked: quitting straight after launch, with no turn, prints no resume
hint in the new build and in 0.5.30 alike.

### Run record (stage 1, after the three fixes)

Three of the behaviours above were then changed (the plan's T14, T15, T16).
Run again on 2026-12-02, the same way, with the debug build of `2a44e5eb`. One
conversation carried the four items.

- [x] The tool row says what was asked. Typed turn: `alarm  in 1 min · <note>`.
  In the turn the alarm woke: `alarm  list`. After a quit and a resume the four
  rows of the conversation were rebuilt with the same text.
- [x] The reply names the alarm. Each of the three wakes began with a line like
  ``Alarm `a1` (set 12:51 for 12:52) just fired``.
- [x] An alarm due while the turn waits for a background agent arrives on
  time. The turn started an agent that slept 150 seconds, set an alarm for 1
  minute and waited for the agent with `task_wait`. The reply that named the
  alarm and gave its note appeared 62 seconds after the alarm was set; the
  agent finished 92 seconds after that, and the turn ended then. As before, a
  delivery into a running turn shows no `Alarm due` row.
- [x] Plan mode, asked plainly (`Remind me in 1 minute to stretch.`): the model
  called the tool at once, wrote no plan and asked for no approval. The wake a
  minute later ran with the mode still `plan`.

Seen in the same run and not part of this change: the agent's one `sleep 150`
command was ended after about 30 seconds each time it tried, and the main agent
told it to sleep in shorter pieces.

## Testing

- **Runtime**, with the settable clock and no real waiting:
  - an alarm when idle, when a turn runs, under each gate, and when the gate
    clears;
  - several due together, and with a child's result;
  - overdue on resume; the limit of 20 and its release;
  - fork and rewind;
  - next-run times for both timetable forms, across a clock change in each
    direction and a change of zone;
  - a run's inputs, each outcome, the notes' size limit;
  - skipping, making up one missed run, the time limit, the pause after 3
    failures and what does not count towards it;
  - each mode; a refusal where asking would be needed, for each kind of
    asking; the absent tools;
  - saving and reading back; a reader that does not know the record.
- **TUI**: the dock row, the card, the report item, the page, each in the
  live display and in the one rebuilt after a resume. These are two code
  paths, and the subagent work showed that testing one misses the other.
- **PTY contract**: one alarm and one recurring task from end to end with
  the mock provider, judged on the rebuilt screen.
- **A real terminal, with a real key, at the end of each stage**: an alarm
  two minutes ahead; a task every five minutes for three runs, one of them
  with nothing to report; quit and resume across a due time.
- Windows and Linux in CI. No Unix-only call is added.

## Amendments after the stage 1 research

The research for stage 1 read the code at `38cfcd2e` question by question
(`.superpowers/sdd/2026-12-01-alarms-and-recurring-tasks/research.md`, kept
outside the repository; the plan quotes what it uses). It ran nothing. The
controller checked its main claims against the code. Where this section and
the text above differ, this section wins. Nothing here changes a decision
the owner took; A4, A6 and A9 change what a person can observe and were
reported to the owner as such.

**A1. The wake keeps the origin of a person's turn.** The surface reducer
accepts an admitted turn only with one user item whose origin is the
person's input, and the origin is saved inside a record that 0.5.25 to
0.5.30 know: a new origin there would make those versions quarantine the
conversation, not skip a record. So the alarm wake is, like the wake for
finished agents, a turn opened by a fixed prompt of the runtime's. The
rebuilt display recognises that prompt; the live display is told the reason
with the turn's start. "Origins of their own" in "How it sits in the
runtime" and in "Interface" is withdrawn for stage 1. Stage 2 decides the
report item's form with its own research.

**A2. The note a person sees.** The alarm's notice to the model is a system
delivery, which is not an item of the conversation's display. The note the
person sees (`Alarm: look at CI run 123 · set 14:22`) therefore needs an
item of its own beside the wake's prompt. Stage 1's first task probes
whether a system item with the existing runtime-context origin can be added
with the wake, and at a boundary of a running turn, and is shown again after
the conversation is reopened, by this version and by 0.5.30. If it can, live
and rebuilt displays both show the note from that item. If it cannot, both
show a fixed line, `Alarm due`, and the note is read in the agent's reply
and in `/schedule`; the controller rules after the probe.

**A3. No timer arm, and the wall clock.** The conversation's actor already
passes its loop at least every 50 ms, idle or not, and its own comments warn
against a sleep armed inside `select!`. The monotonic clock does not advance
while a Mac or a Linux machine sleeps. So a due time is a wall-clock instant
in milliseconds, compared on each pass through a clock that tests can set.
There is no new arm. A turn that is running takes the notice in its own
thread at each loop boundary, where a finished agent's result is taken
today; the actor does not deliver it. This answers fact 2 below: its first
half was wrong.

**A4. What holds an alarm.** The gates are those of the wake for finished
agents, and that list has one entry the text above left out: the prompt
queue is paused. Esc pauses it until the person's next message. So after the
person interrupts a turn, due alarms wait for their next message, as
finished agents do. The dock row says they are waiting.

**A5. When the wake cannot start.** The alarm wake has its own two-second
backoff and does not wake twice for the same set of due alarms. A new due
alarm or a message from the person clears that guard.

**A6. The count of unattended wakes.** It is kept in memory and not saved:
resuming a conversation is the person acting. A typed message, a queued
message and a steer reset it, and so does "continue" in `/schedule`.
Answering an approval or a question does not reset it in stage 1. A wake
shared with finished agents counts once.

**A7. Where the tool is offered.** The `computer` tool's flag is also set
for the daemon, so the alarm tool gets a flag of its own, set by the TUI's
launch alone and fixed for the session. With the flag off the tool is not
offered, no alarm store exists, nothing fires and nothing is delivered. A
hidden tool can still be called by name, so the tool also refuses when it
runs without the store. It is offered only at depth 0 and never to an agent
with a tool list of its own. The system prompt is the same for every kind of
session and has no room left, so the guidance on when to set an alarm lives
in the tool's description. Offering the tool changes the cached prefix of
TUI conversations once, on upgrade.

**A8. Limits.** Stage 1 fixes its three limits as constants in one place.
"Set in: configuration" in the table of limits becomes true when someone
needs to change one.

**A9. Notifications.** Desktop and terminal notifications are both off
unless the person has turned them on, the desktop one does not exist on
Windows, and the terminal one is sent only when the terminal is not in
front. "A notification is sent" means: through whichever of the two is on.
The dock row and `/schedule` are the signals every person sees.

**A10. Resume.** `/resume` inside the TUI opens the wake's gates before it
shows the history. Stage 1 changes that order so that an overdue alarm
arrives after the history, as it does when the TUI is launched with a
conversation. A conversation opened by a name that is neither an id nor
"latest" starts its thread with the person's first message, so its overdue
alarms arrive then.

**A11. Saved state.** The record is the first real record that older
versions skip, so it writes the skip mark itself, with a version number. A
rewind leaves alarms as they are, which the code already does. An alarm's
note is redacted where a plan's text is. A `/fork` copies none, which the
code already does.

**A12. What a person does not see.** An alarm delivered into a running turn
shows no line of its own unless the probe of A2 passes for that case; a
finished agent's result behaves the same way today. After `/compact`, a kept
notice shows as a plain system row.

**A13. After the console (PR #208, merged 2026-12-01).** A second reading,
of the TUI at `76948295`, changed these points of "What the person sees"
and "Interface" for stage 1:

- `/schedule` is a command surface like the others: a panel with the
  console off, a page of the centre column with it on, the selected alarm's
  full note in Details. Typing filters the list. Cancel is `Ctrl+D` with
  the standard confirmation, not a letter key: command surfaces type plain
  letters into their search.
- The dock row is drawn in the main conversation's view only, and with the
  console on it is not on screen while a page, a preview of another
  conversation or the Details overlay has the centre. Stage 1 accepts that.
  It adds no entry for Schedule to the Threads column and no mark on
  conversations there.
- The dock's glyph is `◷`, one cell wide like the dock's other glyphs, not
  the emoji of the sketch above: terminals disagree about an emoji's width.
- An agent's view and a side conversation show no alarms. A side
  conversation detaches the main one, so due alarms wait until the person
  returns, as finished agents' results do today.
- Leaving a conversation includes `/fork` and opening another conversation
  from Threads. Every such switch shuts the conversation down. A preview in
  Threads resumes nothing and fires nothing; it shows an earlier alarm wake
  as the line `Alarm due`.

**A14. After stage 1's probes (2026-12-02).** The probe of A2 failed: the
item beside the wake is refused when it is committed, and a running turn has
no way to commit one. So in stage 1 an alarm wake shows the fixed line
`Alarm due` live, after a reopen and in a preview, and an alarm delivered
into a running turn shows no line. The note is not shown by the terminal
after the alarm has fired (it is gone from `/schedule` by then, which A2 got
wrong); instead the wake asks the agent to say first, in one line, which
alarm fired. The note is deliberately not carried in the wake's prompt for
the display to read back, because a turn's prompt is treated as the person's
words (a `$name` in it loads that skill). A note line of its own needs the
conversation's commit rules widened and a proof that 0.5.25 to 0.5.30 still
open such a conversation; that belongs to stage 2, where a run of a
recurring task needs a label too. The other probes held: 0.5.25 and 0.5.30
skip the saved record; inside the terminal a resumed conversation shows its
history, then its resume line, then the wake; an agent kept in the process
cannot reach the main conversation's alarms.

## Amendments after the stage 2 research (2026-12-03)

The research for stage 2 read the code at `99a7e203` (v0.5.32) question by
question (`research-3.md` in the same directory as the stage 1 research,
kept outside the repository). It ran nothing. The controller checked its
main claims against the code. Where this section and the text above differ,
this section wins. Nothing here changes a decision the owner took; A15, A19,
A20 and A22 change what a person can observe and are reported to the owner
as such. A16 and A18 are positions until stage 2's probes confirm them.

**A15. `auto-edit` has no network.** Under `auto-edit` a shell command runs
in the workspace sandbox with the network off, on macOS, Linux and Windows
(`default_sandbox_mode`), unless the person has configured a permission
profile that turns it on. A task that watches CI or fetches (`gh run view`,
`git fetch`) therefore needs `full-auto` or such a profile. This answers
fact 5. The confirmation card of an `auto-edit` task says so in one line
(`Sandboxed: writes stay in the project, no network.`), and the `schedule`
tool's description tells the model, so it can propose `full-auto` where the
work needs the network and the person sees the warning before confirming.

**A16. No new value inside a record older versions know.** The owner of a
subagent's row (`SurfaceSubagentOwner`) is saved inside the conversation's
surface records, which 0.5.25 to 0.5.32 decode strictly: a third owner
there is A1's problem again, and by the reading those versions would
quarantine the conversation. So the third owner of "How it sits in the
runtime" is withdrawn unless a probe shows the released versions open such
a conversation. The position to prove instead: a run is started by the
conversation's actor through `AgentController::launch` with a configuration
of its own; its row, state and label reach the TUI from the schedule
store's own view, the way alarms do; its conversation is the child's own
thread, opened, messaged and stopped by that thread's id. Nothing about a
run is written into the main conversation's surface records.

**A17. Two saved records.** Tasks are saved in a second record,
`runtime.schedules.snapshot`, version 1, marked skippable like the alarms'
record. The alarms' record keeps its version, so 0.5.31 and 0.5.32 go on
using and saving alarms in a conversation that also has tasks, and skip the
tasks. "Saved state" above reads as two records, the latest of each
winning.

**A18. A delivery is a system message for the model and a skippable record
for the person.** This covers a task's report, the note line of an alarm
wake, and the line for an alarm delivered into a running turn (A14). The
model reads an ordinary saved system message, appended once and kept across
a resume, as an alarm's notice is. The line a person sees comes from a new
skippable record that names the delivery, its kind, its label and, for a
report, the run's conversation. Live, after a reopen and in a Threads
preview the line is drawn from that record. An older version shows no line
and keeps the conversation and the system message. If the record is missing
after a crash, the line is rebuilt from the system message; a record with
no system message is dropped. The conversation's commit rules are not
widened. A report does not start a turn of the main conversation.

**A19. What holds a run.** New runs start only while the main conversation
is the one attached to the TUI, by the rule alarms follow: an agent's view
keeps it attached, a side conversation does not. A busy main conversation,
Esc, a paused prompt queue and the limit on unattended wakes do not hold a
run. Esc in the main conversation does not stop a run under way. Leaving
the conversation (`/new`, opening another, `/fork`, quitting) stops its
runs, which end `interrupted`.

**A20. A person in a run's conversation.** The person can open a run's
conversation, send it messages and stop it, as with any agent. Messages do
not change what the run may do: what needs asking is still refused. A stop
by the person ends the run `interrupted`, with the reason `Stopped by you`;
it is not a failure.

**A21. Counting.** An interval is counted from the start of the last run
that started, `run_now` included. A skipped occurrence is used up and does
not move that start. `run_now` does not move an "at" timetable. The count
of failures in a row is reset by `report` and `nothing`, left alone by
`skipped` and `interrupted`, and starts again when the person resumes a
task that paused itself.

**A22. Records are kept from the first version that writes them.** The
conversations of runs are left out of `orca storage` deletion as soon as
stage 2 writes them; the flag that includes them stays in stage 3. Deleting
the conversation that owns a task does not delete the task's notes or
history.

## Facts the plan must confirm first

The readings were not run. Each stage's plan starts with a task that
confirms these in the code and, where it says so, by a probe. If one is
false, the plan stops for a ruling.

1. A runtime-started turn can be given an origin of its own without changing
   what the model receives. **Answered by the stage 1 research: no. See A1
   and A2.**
2. The idle `select!` is the only place a due time has to be noticed, and a
   turn that is running reaches a settled boundary where a notice can land.
   **Answered: no arm is needed, and the boundary exists. See A3.**
3. A child can run under a mode other than its parent's, sandboxed while the
   parent is not. The fallback, if it cannot run in this process, is a
   detached worker, which already takes its own execution settings.
4. An agent can be launched with an owner that is not a turn, and its row,
   its conversation and its end reach the surface.
5. Under `auto-edit`, what a shell command in the sandbox can reach on the
   network (the case that matters: `gh run view`). If it cannot, the
   documentation says that a task which watches CI needs `full-auto`.
6. A session record can be marked so that versions from 0.5.25 on skip it.
   **Confirmed by reading the tags (0.5.25 skips, 0.5.24 does not) and by
   running the released 0.5.25 and 0.5.30 binaries. See A14.**
7. The archive of sessions can hold a run's conversation and still open it.
