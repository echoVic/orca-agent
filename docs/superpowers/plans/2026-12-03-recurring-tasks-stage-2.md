# Recurring Tasks (Stage 2) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A person can have an agent do something on a timetable: the main agent proposes a recurring task, the person confirms it on a card, and at each due time a fresh agent runs it unattended and reports only when there is something to say.

**Architecture:** A schedule store beside `AlarmStore`, owned by the conversation's actor and saved in its own skippable record. The actor starts each run through `AgentController::launch` with the task's own mode and the handlers that refuse what would need asking. A run's row and a delivery's line reach the TUI from the store's view and from skippable records, so nothing new is written into records that 0.5.25 to 0.5.32 decode strictly.

**Tech Stack:** Rust (`orca-runtime`, `orca-tui`, `orca-core`, `orca-tools`), `chrono` for local time, the existing thread store and task registry.

**Spec:** `docs/superpowers/specs/2026-12-01-alarms-and-recurring-tasks-design.md`. "Amendments after the stage 2 research" (A15–A22) wins over A1–A14, which win over the text above them.

**Research:** `.superpowers/sdd/2026-12-01-alarms-and-recurring-tasks/research-3.md` (git-ignored; read it from the checkout). Cited below as "research-3 C6". It was read at `99a7e203`, not run. Where the code contradicts it, the code wins and the report says so.

## Global Constraints

- Branch `feat/recurring-tasks`, cut from main at `99a7e203` (v0.5.32). New commits only: no amend, no rebase, no push.
- **Older versions.** No new enum value, field with a required meaning, or event kind is written inside a record type that any of 0.5.25, 0.5.30, 0.5.31 and 0.5.32 knows, unless a probe of Task 2 shows all four still open the conversation. New saved data goes into new record types marked `"ignorable": true` with a `version`.
- **The model's prefix.** The tools of stage 2 are registered only where the launch flag for alarms is set (`config.alarms.interactive`), as `alarm` is. A host with the flag off sees no change in its tool list, its MCP estimate or the dispatch of an external tool of the same name.
- **Unattended means refused.** In a run, anything that would ask a person is refused at once and named. Nothing waits, nothing is allowed by timeout, and no allowance of the main conversation's is passed to a run.
- **Time.** Due times are wall-clock instants in milliseconds, read through the clock tests can set. No test sleeps to let time pass. A run's 30-minute limit is measured on the monotonic clock.
- **CPU.** One cargo at a time, `-j 4`, `--test-threads 2`. No load generators. Check `uptime` before a long run and say so in the report if the load is above 12.
- **Homes.** No test or probe writes under the real `~/.orca` or `~/.agents`. `~/.orca/auth.json` is never read. A throwaway `ORCA_HOME` goes under `~/Library/Caches/` and is deleted afterwards.
- **Tests.** A test that waits for a subagent gets 30 seconds on Windows. A test that records history takes `with_orca_home`. "Nothing happened" is asserted by observing a completed actor pass, not by a short quiet period.
- **Validators.** Before a task reports `DONE`: `node scripts/validate-runtime-surface-contract.mjs`, `node scripts/validate-windows-platform-boundaries.mjs`, `node scripts/validate-execution-broker-boundary.mjs`, `node scripts/validate-http-client-boundary.mjs`. A new libc or Unix call is entered in the Windows inventory; a new surface export updates the contract inventory and its three digests.

## Rulings made while planning (the controller's, recorded in the ledger)

- **R1. Stage 2's edge.** In: the schedule store and its record, timetables, the run and its outcomes, notes, the two run-only tools, the `schedule` tool and its card, the report line, the alarm note line and the mid-turn alarm line (A14, A18), the tasks in `/schedule` with pause, resume, run now and delete, the dock row, the label of a run in Agents and Overview, and keeping runs' conversations out of `orca storage` deletion (A22). Out, for stage 3: the edit form, paging through history, opening a run from history, clearing history, disk use, notifications for a report and for a task that paused itself, `--include-scheduled-runs`, and the user documentation beyond the release note.
- **R2. The card.** `create` and `update` wait on the existing tool-approval waiter with a preview. The check is made where the actor applies a change to the store, so no mode, saved allowance or alias reaches the store without the person's answer. Esc refuses. A queued message leaves the card open. Leaving the conversation cancels it. A late or repeated answer changes nothing.
- **R3. Keys in `/schedule`.** `Ctrl+D` deletes a task (with the standard confirmation) as it cancels an alarm, `Ctrl+S` pauses or resumes, `Ctrl+R` runs now. Only the keys that apply to the selected row are shown. Task 1 checks that the console does not take these keys first.
- **R4. One list.** `/schedule` shows alarms and tasks in one list, the next due first and paused tasks last, each task with its next time and its last outcome.

## File Structure

Written after the probes, with the amendments of Tasks 1 and 2. The research's proposal is in research-3, "A proposed order of tasks".

---

### Task 1: Probes in the runtime

No product commit. Throwaway tests and patches are written in the checkout, run, and removed (`git status --short` is empty at the end). Report: `task-21-report.md` in the ledger's directory, one section per probe with the code that was run, the command, the result and a one-line answer.

**Files:** none kept.

- [ ] **Step 1: Baseline.** On `feat/recurring-tasks` record: `cargo clippy -p orca-runtime -p orca-tui -p orca-core -p orca-tools -j 4 2>&1 | grep -c "^warning"`; the totals of `cargo test -p orca-runtime --lib -j 4 -- --test-threads 2` and `cargo test -p orca-tui --lib -j 4 -- --test-threads 2`, with the names of the tests that fail in your sandbox; the four validators.

- [ ] **Step 2: Probe 1 — a child with no turn (spec fact 4, A16).** In a host test beside `an_agent_launched_after_a_finished_turn_starts_its_child_thread` (`crates/orca-runtime/tests/runtime_host.rs:1583`), with the fake provider and a main conversation that has taken no turn at all, call `AgentController::launch` with `surface_activity: None` and a child `RunConfig` built by hand. Answer each with a run:
  1. Does the child start, take its turn and end? What does `AgentLaunchResult` hold (thread id, status, final message, error, `UsageTotals`)?
  2. Is the child a live thread the host can address by id while it runs: can a prompt be queued on it, can it be steered, can it be stopped by its cancellation token and through the host (`RuntimeHostHandle`, the path quit uses, `runtime_host.rs:4831`)?
  3. Is anything written into the main conversation's session file or surface ledger by this launch? Diff the file before and after.
  4. Does the launch take a running slot of the execution scope (`execution_scope.rs:531–895`), and is the slot given back at the end? What does a launch do when no slot is free: queue, refuse, or run anyway?
  5. Repeat 1–3 while the main conversation is inside a turn (a provider call held open by the fake provider).
  6. The raw-turn fallback at `agent_controller.rs:498`: when is it taken, and does a child started that way have a recorded conversation that can be opened later by id?
  7. Does the end of such a child reach the main conversation as an owed result (a wake for finished agents, a boundary notice)? It must not. If it does, name the place that would have to tell the two apart.

- [ ] **Step 3: Probe 2 — a run's own mode (spec fact 3).** With the launch of probe 1: a child configured `auto-edit` under a main conversation in `full-auto`, then the reverse, then a main conversation in `plan`.
  1. For each, what approval mode, sandbox mode for `bash` (`bash_sandbox_for_cwd`, `terminal_service.rs:1489`; `default_sandbox_mode`, `server/command_exec_sandbox.rs:194`), permission rules, active permission profile and working directory does the child's tool router see? Read them where the tools read them, not from the config that was passed in.
  2. Install `RefusingApprovalHandler` and `RefusingPermissionHandler` as kept children do (`runtime_subagent_call.rs:1385–1400`). For an `auto-edit` child: a file edit inside the workspace (allowed), a `bash` command the rules send to `prompt`, a `request_permissions` call, an MCP tool with no saved allowance, an `ask_user`-style call by name. For each: is it refused without any approval event reaching the main conversation's surface, what does the model get back, and does the turn go on?
  3. Does any allowance of the main conversation's (an allow-once receipt, a session-wide allowance, a mode override, a permission overlay) reach the child? List each mechanism and say how you checked.
  4. Where would a run be stopped, with the refused operation's name as its reason, before the next provider call? Name the function; do not build it.

- [ ] **Step 4: Probe 3 — the TUI can follow a child it was not told about by the ledger (A16).** `hosted_child` resolves a row's bound thread id to a live thread and checks it against the current binding (`crates/orca-tui/src/hosted_child.rs:731–910`). With probe 1's child and no subagent projection for it:
  1. What exactly does opening an agent's view need from the projection (which fields of the binding), and what refuses when there is none?
  2. Give the smallest change that lets the view be opened from a thread id supplied by another source (the schedule store's view), keeping the checks that make a stale id fail. Prototype it and show the child's live conversation rendering, a queued message arriving and a stop, in one `hosted_child` test built on `with_progressing_agent_view` (`:5057`).
  3. What do the Agents panel and Overview read for their rows (`surface_projection.rs:2060`, `console/overview.rs:184`), and what is the smallest way to add rows that come from the schedule store's view with the label `<task name> · scheduled`?

- [ ] **Step 5: Probe 4 — a line with no turn (A18).** The live display is fed by the surface follow and by raw events. For an idle main conversation:
  1. Can the TUI be told of a new delivery record by a watcher of its own, as `start_prompt_queue_watcher` and the alarms' watcher tell it of their state, and draw a system row at the end of the transcript? Prototype with a fixed row and show it in a reducer test.
  2. After a reopen the transcript is rebuilt by `HistoryReplay::convert_all(saved.messages)` (`hosted_session.rs:967–1116`), and a Threads preview by `load_session_preview` (`thread_store/local.rs:556`). An unknown record never reaches either. What must the loader carry for a delivery record to become a row at its place in the order? Say how a record is anchored to its place: by the id of the saved system message it accompanies, or by its position in the file.
  3. For an alarm delivered into a running turn (`deliver_boundary_notices`, `runtime_turn_loop.rs:540`): where is the same record written, and how does the live display learn of it while the turn's own events are streaming?

- [ ] **Step 6: Probe 5 — keys.** In a PTY test built on `tui_schedule_lists_and_cancels_an_alarm` (`tests/tui_pty_contract.rs:4329`), with the console on and off: do `Ctrl+S` and `Ctrl+R` reach the `/schedule` list's shortcut handler, or does the console, the terminal (flow control for `Ctrl+S`) or a global binding take them first? If either is taken, propose two free keys.

- [ ] **Step 7: Report and stop.** End with `DONE`, or `NEEDS_CONTEXT` naming the probe that could not be run and why. The controller writes "Amendments after Tasks 1 and 2" into this plan before Task 3 starts.

### Task 2: Probes against the released versions

No product commit. Report: `task-22-report.md` in the ledger's directory, in the form of Task 1's.

**Files:** none kept.

- [ ] **Step 1: The binaries.** Get the released binaries for this machine of 0.5.25, 0.5.30, 0.5.31 and 0.5.32 into `/tmp/orca-stage3/rel2/<version>/` (`gh release download` from `echoVic/orca-agent`; stage 1's notes are in `/tmp/orca-stage3/al1-release-report.md` and `al1-release-probe.py`). Verify each prints its version. A standalone binary copied inside the sandbox was damaged once in stage 1: extract afresh and compare checksums.

- [ ] **Step 2: Probe 6 — the tasks' record (A17).** With a throwaway `ORCA_HOME` create a session with the current build and the mock provider that sets one alarm, so its file ends with a `runtime.alarms.snapshot` of version 1. Append this exact line:

  ```json
  {"type":"runtime.schedules.snapshot","ignorable":true,"version":1,"next_id":2,"tasks":[{"id":"s1","name":"Daily commit summary","rule":{"at":"09:00","days":"weekdays"},"prompt":"Summarise yesterday's commits.","mode":"auto-edit","state":"active","next_due_at_ms":1796374800000}]}
  ```

  With each of the four binaries, load the session without calling a model (stage 1 found the command). Report for each: whether it opens, its health, and for 0.5.31 and 0.5.32 whether the alarm is still listed and still writable (not read-only). Negative control: the same line without `"ignorable":true`.

- [ ] **Step 3: Probe 7 — the delivery record (A18).** The same, with this line appended after a saved system message of the session:

  ```json
  {"type":"runtime.delivery.presented","ignorable":true,"version":1,"id":"d1","kind":"report","label":"Recurring task \"Daily commit summary\" · 09:00","run_session":"00000000-0000-4000-8000-000000000001","at_ms":1796374800000}
  ```

  Report for each binary: opens, health, and what the transcript shows where the system message is.

- [ ] **Step 4: Probe 8 — do older versions keep what they skip?** With 0.5.31 and with 0.5.32: open the session of probes 6 and 7, take one turn (point the binary at a local fake provider through its configuration if the release build has no mock provider; if no turn can be taken without a real key, say so and stop this probe there), quit, and inspect the file. Are the two appended lines still there, byte for byte, and where? Then `/compact`, `/rewind` to before the lines, and `/fork`, each on a fresh copy: are the lines kept, dropped or copied? Then open each result with the current build and report what it restores.

- [ ] **Step 5: Probe 9 — the negative control for A16.** Take a session of the current build in which the main agent started one subagent with the mock provider. In a copy of the file, change one saved subagent owner from the `Generation` form to a made-up third form, keeping the JSON valid. Open with each of the four binaries. Report: opens or not, health, and the error code. This is expected to quarantine; the probe is to know, not to fix.

- [ ] **Step 6: Probe 10 — an archived run still opens (spec fact 7).** With the current build: a session that has a recorded child. Archive the child's session, then compress it (`thread_store/local.rs:335–430`). Each time, load its preview and open it by id. Report what works. Then run the selection of `orca storage` (dry run only) with an age that would select it and report whether it is selected today, and the function that would have to exclude it (`thread_store/retention.rs:230–304`).

- [ ] **Step 7: Probe 11 — the network under `auto-edit` on this Mac (A15).** Write the test, but it cannot run in your sandbox: a `bash` tool call under `auto-edit`, through the route the model's tool uses, that connects to a listener the test opens on `127.0.0.1`, and the same under `full-auto` as the positive control. Give the exact command in the report; the controller runs it outside the sandbox.

- [ ] **Step 8: Report and stop.** As Task 1's Step 7.

---

## Tasks 3 to 8

Written after the amendments that follow Tasks 1 and 2, because the owner of a run and the form of a delivery decide the files of every later task. Their order, from research-3:

3. Timetables and the schedule store, with its saved record and the per-task directory (`notes.md`, `runs.jsonl`). No launches.
4. The run: admission, launch, the 30-minute limit, outcomes, `interrupted` on resume, the pause after failures, usage and cost, keeping runs out of `orca storage` deletion.
5. A run's permissions and tools: the task's mode, every refusal path, `schedule_notes_write`, `schedule_nothing_to_report`, and no `alarm`, `schedule`, `subagent` or computer use by any name.
6. Deliveries: the report line, the alarm note line, the mid-turn alarm line, live, after a reopen and in a preview.
7. The `schedule` tool and the confirmation card.
8. `/schedule`, the dock row, the labels in Agents and Overview; the release note; the controller's run in a real terminal with the real provider.
