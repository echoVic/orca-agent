# Live Subagent Conversations, Stage 3: Messages and Stop — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** In a running agent's conversation, Enter queues a message for that agent and Ctrl+Enter steers its running turn, while main runs or not. The agent takes its queued messages before it reports to main. `/stop` stops that agent alone, main is told, and messages still queued for it come back to the composer without overwriting anything there.

**Architecture:** A hosted child's thread already has a prompt queue that can drain (research A2). What it lacks is a task contract. Today the worker settles the task after the first operation, so a queued turn after that becomes a new continuation task. This plan gives the child's actor a **task-scoped close gate**. After each operation ends, the actor drains the next queued entry under the same task, or, with the queue empty, closes it and sends the worker one close receipt (the last operation's reply, usage summed). A stop or cancel closes the same gate. The entries it could not send stay listed in the closed queue's last snapshot, and the TUI hands them back. In the TUI, a message is stamped with its conversation when it is accepted and routed by that stamp through the view to the child's queue. The controller stays on main.

**Tech Stack:** Rust 2024, `orca-runtime` (thread actors, prompt queue, task registry, surface), `orca-tui` (ratatui 0.30, crossterm 0.29). Real-terminal checks: Python `pty` + `pyte` (driver `/tmp/orca-stage2/drive.py` with `ptyserve.py`; memory `feedback_verify_tui_in_real_terminal.md`).

**Spec:** `docs/superpowers/specs/2026-11-24-live-subagent-conversations-design.md`. Stage 3 covers R4, T3 and T4, "To verify first" item 7, and what the stage 2 run left to stage 3 (its run record, "Seen and left to stage 3").

**Research this plan argues from:** `.superpowers/sdd/2026-11-30-live-subagent-conversations-stage-3/research.md`, by reading at `21179d00`, sections A–G, cited as "research A2", "research B5" and so on. The ledger is `.superpowers/sdd/2026-11-24-live-subagent-conversations-stage-1/progress.md`. The CodeRabbit findings ruled into this stage are `.superpowers/sdd/2026-11-26-live-subagent-conversations-stage-2/coderabbit-199-report.md` 4726544571 and 4726544575.

## Global Constraints

- **Branch** `feat/live-subagent-messages`, from `origin/main` once `fix/tests-after-0.5.27` has landed. The ledger records the SHA.
  - One commit per task. A fix after review is a new commit; nothing is amended.
  - Implementers do not push; the controller does.
  - The first commit adds this plan as `docs/superpowers/plans/2026-11-30-live-subagent-conversations-stage-3.md`.
- **Other hosts and kinds stay as they are.**
  - `orca exec`, the app server and ACP keep today's behaviour unless a task says otherwise in so many words.
  - `tests/subagent_contract.rs` passes without being edited.
  - Detached subagents (isolation, custom types, a finite budget, `resume_from`, usable fork history) are left exactly as they are.
- **What the model sees changes in two places only, both named here.**
  1. A parent's result from an agent that took queued messages is the last turn's reply (R4).
  2. `/stop` adds one sentence (Task 7).

  No tool description and no other tool-result or notice text changes.
- **Strings a person reads** are used exactly as written in the task that introduces them. Existing strings are not reworded unless the task says so.
- **Both display paths.** Live display and the display rebuilt from a snapshot (return, resume) are two paths. Every task that changes what a conversation shows proves both, and its report says which test proves which.
- **No new warnings.**
  - No new `#[allow(...)]`.
  - No new clippy warning in touched code. Count with `cargo clippy -p orca-runtime -p orca-tui -p orca-core -j 4 2>&1 | grep -c "^warning"`; the count at the branch point is in the ledger.
  - No `unwrap()` outside tests.
- **Validators and manifests.**
  - A new direct platform call is recorded in the Windows platform manifest.
  - A new `orca_runtime::surface` export, variant or field is recorded in the surface contract manifest and its digests.
  - `for f in scripts/validate-*.mjs scripts/test-validate-*.mjs; do node "$f" >/dev/null || echo "FAILED $f"; done` prints nothing at the end of every task.
  - `scripts/` is edited only where a task names the line. Anything else a validator pins is reported to the controller first. Frozen JSONL request and event counts do not change (research G).
- **CPU** (the person's rule):
  - one cargo at a time, in the foreground, with a timeout;
  - `-j 4`, `--test-threads 2`;
  - no load helpers.

  `crates/orca-runtime/tests/runtime_surface_interaction.rs` runs with `--test-threads=1`.
- **The key.** The contents of `~/.orca/auth.json` are never printed, logged, copied into a report or committed. Only Task 9's run uses the real key, and the controller runs it.
- **Read before writing.** Where a step gives the behaviour, the names and the test but not every line of code, read the code it touches first. Line numbers are from `21179d00` and are a place to start. Where a test is given as a name plus assertions in comments, write a real assertion for every commented one.
- **Ordering in tests.** Tests order on the effect itself: a committed record, a receipt, a snapshot, a channel. Never on a sleep. A kept-host test that panics can hang its run; report it by name instead of waiting it out.

## Rulings made while planning (the controller's, recorded in the ledger)

These answer research "Open questions for the controller" 1–6.

1. **The whole queue, gated on Task 1.** Stage 3 builds R4 as the spec states it: queue, edits, drain, one task. Task 1's probes 7a and 7b must show that a hosted child's thread drains its queue and that a per-operation completion can be observed on both kept paths (scheduled async and sync). If they cannot, the controller rules after Task 1 between building the gate anyway and the spec's fallback. In the fallback, Enter in an agent's view steers its running operation, there are no queued-message rows for agents, and a message with images or bindings, or with no running operation, is handed back. Tasks 4–9 then shrink to match.
2. **Ctrl+Enter in an agent's view is main's Ctrl+Enter.**
   - With an operation running and a text-only message, it steers that operation.
   - Otherwise, with images or bindings or between operations, the message is queued at the front, the way main does it today: insert, then a revision-fenced move to the front, keeping the entry where it is if the move loses a race (`T/operation_controller.rs:349`).
   - A steer is never retried against a different operation or task.
3. **What comes back never replaces a draft.**
   - The composer is one composer across views; Task 1 confirms this (A5).
   - Anything handed back is appended to it: a refused submit, a late refusal, or a stopped agent's unsent messages.
     - If the composer is empty, the returned message becomes the draft exactly, as today.
     - If it holds text, the returned text follows the current draft after one blank line. Its mention bindings are shifted by that offset (`MentionBindings` is positional, `R/mentions.rs:596-607`), and its images are appended.
     - Several returned messages are joined in queue order the same way.
   - Returned drafts live in memory only. Quitting does not keep them, and the docs say so.
   - This answers CodeRabbit 4726544575.
4. **Stop lands at the child's close gate, whatever main is doing.**
   - `StopTask` for a kept agent works whenever the agent's task is active. That includes main being idle while an async agent drains its queue.
   - The child's actor is where stop, close and drain are ordered.
   - A hosted child's queue never pauses silently. A failed admission or a failed expansion closes the gate with the entries kept for hand-back, and ends the task `Failed` with that error. A parent never waits on a paused child.
5. **Two person-stop sentences, by origin.**
   - `s` in the Agents panel keeps `SUBAGENT_STOPPED_BY_PERSON` exactly (`R/tasks.rs:1153`).
   - `/stop` in the agent's view gives `the person using Orca stopped this subagent from its conversation; it was not stopped by you and it did not fail. Do not start it again unless they ask.`
   - The origin is a typed field carried with the person's stop intent, not inferred from text. `is_a_persons_stop` (`R/tasks.rs:1160`) accepts the marker with either exact sentence, and records written by 0.5.27 still read as panel stops.
6. **Replay scope.**
   - The result and usage are operation-scoped from Task 2 on. The task's end is its close receipt.
   - Under this plan no new task is created on a hosted child's thread; Task 2 disables the continuation branch for a gated queue. So the general immutable end boundary and the saved-snapshot reader stay later work.
   - E3 (end-line order) and E6 (a replayed write's diff) are fixed in Task 8 only if Task 1 (A7, A8) shows that the saved data holds what the fix needs. Otherwise they are recorded and deferred.

## Amendments after Task 1 (the controller's; they win over a task's own text)

Task 1's answers are in `.superpowers/sdd/2026-11-30-live-subagent-conversations-stage-3/task-1-report.md` (probe branch `probe/stage-3`, a02574dc, from 14c88b29; never merged). Line numbers cited from it are at 14c88b29.

**M1. Ruling 1: the gate is built; the fallback is not taken.**
- A1: a kept child's thread drains its own queue in FIFO order on both kept paths, scheduled async and sync. Every operation runs on the child's thread.
- A2: each operation's end can be observed on both paths, even with typed admission forced onto the raw fallback.
- What is missing is the payload. The raw `OperationHandle` the worker holds carries an ID and an outcome only. The worker's later snapshot read misses when the next operation is already active (`Err(OperationActive)`). Task 2's receipt is therefore built in the child's actor, as Task 2 already says, and never from the worker's handle or a thread snapshot.

**M2. Task 2: what the receipt holds, and when it is built.**
- **Built at each operation's end.** The child's actor builds each operation's outcome when that operation terminalizes (the actor checkpoint near `R/runtime_host.rs:23794`), before the next entry is admitted. This holds on the typed path, the raw fallback and a failure alike.
  - `reply` is that operation's own last assistant text, taken from that operation's own items. For a steered operation that made two provider requests, it is the last request's text. It is never the thread's last assistant line, and never anything read after the next admission.
  - The usage delta is that operation's own, from the actor's accounting. For a steered operation it is the sum of both requests (A2: input 33 + 44 = 77). It is never a whole-thread snapshot and never a difference of cumulative counters.
- **`TaskQueueClosed.usage`** sums every admitted operation's delta, including a failed one's. That spend is real: A2's textless case shows actor usage `55/56/1` that the failed typed terminal does not carry.
- **A failed operation closes the gate `Failed`** (ruling 4) and keeps the entries it had not sent.
  - This includes a provider response with no content and no tool calls. Today that is `Failed { class: RuntimeInvariant, message: "assistant response did not contain content or tool calls" }`.
  - `TaskQueueClosed` gains `failure: Option<…>`, of the type the worker maps today for one failed operation. The record's failure and the parent's result text are then exactly what one failed operation gives today.
  - The fallback `agent <id> completed` is only for a *successful* last operation with no text. It is never used for a failure.
- **One delivery, after close.** A4: today the original task settles while operation two is still held, and the parent already has its result at that point. For async that is `<task-notification>` with result revision 1; for sync it is the in-band tool result `agent mock-tool-1 completed`.
  - With the gate, the record's settlement, the async notification and the sync tool result each happen once, after close.
  - The tests assert at the hold point that the parent's history holds no result or notification for the agent, and after close that it holds exactly one.
- **One record.** A1: today operation two takes the original `Running` record (`managed=false`), but which side of settlement it lands on is a race. Operation three creates a second, managed continuation record (`managed=true`).
  - The tests assert that the registry holds exactly one record bound to the child's thread throughout, and that it stays active until close.
- **The close is published.** A10: today a queue watcher sees dispatch and pause revisions and never a close. Closing publishes a new revision with `closed: Some(..)` to every watcher of that queue.
- **The raw path is tested too.** Add `a_kept_agent_on_the_raw_path_reports_its_last_reply_and_summed_usage`. It forces the raw fallback with a `#[cfg(test)]` seam that refuses the first delegated typed start, as the probe's seam at `R/runtime_actor/thread_actor_operation.rs:4066` did. Name the seam in the report.
- **Also add** `a_failed_queued_operation_fails_the_task_with_its_own_error`: the textless mock as the second operation. It asserts that the gate closes `Failed`, the record's failure, that the summed usage includes the failed operation, and that the third entry is still listed.
- **Fixtures.** Copy only what a test needs from the probe branch, for example the mock-provider markers in `crates/orca-provider/src/lib.rs` (hold, second, steer, textless, known usage). The probe's diagnostics (`stage3 admission …`, the actor delta logger) do not land.

**M3. Task 3.**
- **Stop closes; it does not pause.** A3: today `StopTask` pauses the child's queue (revision 2, `paused`, the entry kept, `dispatch: None`), and the parent gets the panel sentence exactly. Task 3 replaces the pause with a close `Stopped` that keeps the same entries listed.
- **`a_kept_agent_stops_while_main_is_idle` depends on a state that may not exist.**
  - A9 showed that a stop is refused today when main has no active generation: `Uncommitted::Invalid`, code `IllegalState`, `this subagent cannot be stopped independently` (`R/runtime_actor/thread_actor_operation.rs:2354`). The probe only reached that with a child that was already `Stopping`.
  - Main's natural end waits for active child tasks (`settle_children_before_return`, `R/runtime_turn_loop.rs:620`), and Esc or Ctrl+C on main stops its children. After Task 2 the task stays active until close, so main may never be idle while a kept agent drains.
  - First, with Task 2 in place, find whether any production path leaves main idle while a kept child's task is active.
  - **If one does,** it is the RED fixture: today's refusal above. The stop then routes by the child's active task binding, not by an active parent operation and not through the detached-task exception.
  - **If none does,** replace the test with `a_kept_agent_stops_while_main_waits_for_it`. Main's turn stays active in `settle_children_before_return` until the agent's gate closes, and a `StopTask` in that window is accepted and closes the gate `Stopped`. Keep the `:2354` requirement, and say in the report which path you checked.
  - Never build a state only a fixture can reach.
- **Failed expansion.** A6: an expansion that fails at drain is reported as a `String` from `R/mentions.rs:728`. The drain uses the child's workspace and registry (`R/runtime_host.rs:18154`). The two texts are:
  - `failed to resolve bound @<path>: No such file or directory (os error 2)`;
  - `MCP server '<name>' is not connected`.

  Today either one rolls back and pauses (`:18167`). Under ruling 4 it closes `Failed` with that text and keeps the entry for hand-back. `a_failed_queued_turn_closes_the_gate_and_fails_the_task` uses the missing-file case.

**M4. Task 4.**
- A5 confirms one composer across views: one textarea (`T/app.rs:329`), with bindings and images in the shared `AppState` (`T/types.rs:659`).
- A6: the view-side mention context in an agent's view is the child's (its workspace and MCP registry), so completion offers only what the child can expand. A main-only MCP server's resources are not offered there.

**M5. Tasks 5 and 6:** as planned. A hand-back comes only from a snapshot with `closed: Some(..)`, never from a paused or empty queue (A10).

**M6. Task 7:** as planned (A3 confirms the panel sentence exactly).

**M7. Task 8: E6 and E3 are in, E3 last.**
- **E6.** A7: the child's session file commits `Tool.Completed.result.file_change.UnifiedDiff` with the path, digest and hunk. The cold child view goes through `saved_or_checkpoint` (`T/hosted_child.rs:1086`) and `HistoryReplay` (`:1145`, `T/hosted_session.rs:970`), and drops it.
  - The fix feeds the cold view the diff from the saved typed records, with a bounded read of committed records. It never re-diffs the workspace. The checkpoint fallback stays without a diff.
  - RED is today's resumed row `✎ write  stage3-patch.txt` with no counts and no hunk. GREEN is `+1 −0` and the same hunk as the live row.
- **E3.** A8: main's committed records order the child's end (`Subagent.Completed`, cursor 33→35) before the later reply (`Assistant.ResponseCompleted`, cursor 39→40) in the same operation. The reduced snapshot keeps neither position (`R/runtime_surface/projection.rs:1460`, `:1497`; `R/runtime_surface/reducer.rs:8940`), and the rebuilt view puts the end below the reply.
  - The fix carries the main commit position into the reduced subagent item and the reply item, and places end lines by it.
  - This may add one surface field, recorded in the surface contract manifest and its digests (Global Constraints).
  - If it needs more than one new surface field, or changes the frozen JSONL counts, stop and report instead of building it; E3 is then deferred.
  - Test within one turn and across two dated turns, after return and after resume, with no duplicate lines.

**M8. Task 9:** as planned. The docs describe the gate, not today's early result or pause.

## File Structure

| File | Responsibility in this plan |
|---|---|
| `crates/orca-runtime/src/runtime_host.rs` (prompt queue actor: `try_drain_prompt_queue` ~`:18120`, idle loop ~`:18815`, active/idle handling ~`:20070`, terminalization ~`:23786`) | The task-scoped close gate: drain under the same task, close when empty, close on stop, the closed snapshot (Tasks 2, 3). |
| `crates/orca-runtime/src/prompt_queue.rs` | `PromptQueueSnapshot.closed`; `PromptQueueMutationError::AgentFinished` (Tasks 2, 3). |
| `crates/orca-runtime/src/agent_controller.rs` (`launch` `:349`, `settle_operation` `:951`, `AgentTurnAdmission` `:60-138`) | The worker settles on the close receipt, not the first operation; there is no continuation task for a gated queue (Task 2). |
| `crates/orca-runtime/src/runtime_subagent_call.rs` (`run_threaded_agent_worker` `:1200`) | One result, usage summed, the stop origin (Tasks 2, 7). |
| `crates/orca-runtime/src/runtime_actor/thread_actor_operation.rs` (`control_surface_task` `:2328`, `stop_kept_subagent` `:2158`) | Stop with main idle; the stop reaches the child's gate (Task 3). |
| `crates/orca-runtime/src/tasks.rs` (`:1153-1161`, stop requests `:5797-6042`) | The typed stop origin and the second sentence (Task 7). |
| `crates/orca-tui/src/queued_input_actions.rs`, `idle_submit_actions.rs`, `protocol.rs` (`UserAction`) | The stamp at acceptance (Task 4). |
| `crates/orca-tui/src/action_dispatcher.rs`, `hosted_view.rs`, `hosted_controller.rs`, `hosted_session.rs`, `operation_controller.rs` | Route by stamp to the child through the view. Adoption and the `AgentRuns` guard are removed (Task 4). |
| `crates/orca-tui/src/hosted_child.rs`, `queued_input.rs`, `ui.rs` (`:966-987`) | The agent's queue rows and their edits. Main's queue comes back on return (Task 5). |
| `crates/orca-tui/src/runtime_event_actions.rs` (`:150-209`), `state_reducer.rs` (`:994`, `:1028`), `diagnostics.rs` (`:78`) | Append, never replace. The returned-messages notice. A hand-back is a notice, not an invalid-input card (Task 6). |
| `crates/orca-tui/src/commands/mod.rs`, `slash_command_actions.rs`, `slash_menu_actions.rs`, `ui.rs` (`:4836-4861`) | `/stop` and the row's ` · /stop` (Task 7). |
| `crates/orca-tui/src/diagnostics.rs` (`:359`), `subagent_lines.rs` (`:24`, `:234`), `ui.rs` (`:2345`, `:2396`, `:5039`) | Small things E2, E4 and E5, plus E3 and E6 if Task 1 allows (Task 8). |
| `docs/subagents.md`, `tests/tui_pty_contract.rs`, the spec's run note | What changed for a person; the gate run (Task 9). |

Tasks that share a file run in the order given; none runs in parallel with another.

---

### Task 1: Run the probes the plan relies on

Nothing in this task lands on the branch. It answers spec item 7 and the questions the research could not answer by reading. It stops the plan where an answer contradicts a later task.

**Files:**
- Create: `.superpowers/sdd/2026-11-30-live-subagent-conversations-stage-3/task-1-report.md` (git-ignored). Frames and saved homes go under `/tmp/orca-stage3/p<N>/`.
- Probe code: a throwaway branch `probe/stage-3` from the branch point, in its own worktree with its own `CARGO_TARGET_DIR` (memory `feedback_baseline_worktree_target.md`). It is never merged; the report names its commits.
- Read: research F (the probe table) and A1–A7; `tests/tui_pty_contract.rs:702` and `:1387` (marker fixtures); `crates/orca-provider/src/lib.rs:673` and `:977` (the release-marker mock); `T/hosted_child.rs:1918` (the cursor and bridge fixture).

**Interfaces:**
- Produces: answers A1–A10, each with the test output, frame or file that shows it. Later tasks name the answer they depend on.

- [ ] **Step 1: A1, item 7a: does a kept child's thread drain its own queue?** Use a runtime test on the keeping host with no TUI and no child visit.
  - Hold the delegated operation on a release marker.
  - Find the child's thread through the task binding.
  - Register a queue watch and a typed observer before adding.
  - `Add` two distinct inputs, then release the marker.

  Record, in order:
  - every operation the child's thread starts, with its operation ID and the provider request text;
  - the registry record's status and revision at each step;
  - whether the original task settles after operation one;
  - whether `AgentTurnAdmission` makes a continuation task for operation two;
  - which thread runs each turn (never main).

  Run it for the scheduled async path and the sync path.
- [ ] **Step 2: A2, item 7b: what is there to supervise each operation?** For each operation in step 1, check which of these the worker could hold:
  - a typed completion,
  - a raw `OperationHandle`,
  - the queue follow (`QueueSurfaceFollow`, `R/runtime_host.rs:3387`).

  Check whether each one carries the operation's own reply and usage delta. Then repeat with:
  - typed admission forced to fail, so the raw fallback runs;
  - a last turn with no text reply;
  - a last operation that was steered and makes two requests.
- [ ] **Step 3: A3: a stop against a queue today.** On a held child with one queued entry, call `s`'s path (`StopTask`), then release the marker. Record:
  - what happens to the entry (runs, stays, lost);
  - the record's end;
  - what the parent is told.
- [ ] **Step 4: A4: the parent's wait and the wake.** Use a sync parent and an async parent, each with a held child holding one queued entry. Record:
  - when the parent's `task_wait` or automatic notice is delivered: before or after the queued turn;
  - whether 5′'s wake fires twice for one child.
- [ ] **Step 5: A5: one composer across views (PTY).** Type a draft in main, open a running agent, then return. Record frames of:
  - the composer in the agent's view (the same draft?);
  - the composer after return.

  Also confirm by reading where the composer's state lives.
- [ ] **Step 6: A6: what a child can take.** Send a queued message to a kept child with each of:
  - a bound path inside the workspace;
  - a path that no longer exists;
  - a resource from an MCP server main has;
  - an image.

  Record each one's expansion or refusal, and the error type.
- [ ] **Step 7: A7 (E6) and A8 (E3): what the saved data holds.**
  - A7: a kept child writes a distinct one-line file. Look at its tool row live, finished in the same process, and after `--resume latest`. Does the saved typed snapshot hold the patch? Answer from the session file.
  - A8: does main's surface hold an ordering anchor for a child's end (a commit sequence or time) that places it before a later main reply in the same turn?
- [ ] **Step 8: A9 and A10.**
  - A9: `StopTask` on a running kept async child while main is idle. What does `control_surface_task` (`:2354`) answer?
  - A10: when a thread's task ends, does a queue watcher get a final snapshot, and with what?
- [ ] **Step 9: Report.** One section per answer, with its evidence. Then "what this changes in the plan": for each of Tasks 2–9, "as planned" or what must change. If A1 or A2 says the per-operation completion cannot be observed on a kept path, stop and tell the controller before Task 2 (ruling 1).

---

### Task 2: One task through its queue (R4)

**Files:**
- Modify: `crates/orca-runtime/src/runtime_host.rs`:
  - the drain at `try_drain_prompt_queue` ~`:18120`;
  - the idle loop ~`:18815`;
  - the terminalization ~`:23786`;
  - a new close step beside them.
- Modify: `crates/orca-runtime/src/prompt_queue.rs` (`PromptQueueSnapshot` `:170`, `PromptQueueMutationError` `:217`).
- Modify: `crates/orca-runtime/src/agent_controller.rs` (`launch` `:349`, `settle_operation` `:951`, `AgentTurnAdmission::acquire` `:60-138`).
- Modify: `crates/orca-runtime/src/runtime_subagent_call.rs` (`run_threaded_agent_worker` `:1200`, result `:1443-1549`).
- Test: `crates/orca-runtime/src/runtime_host.rs` tests, beside `a_person_can_stop_one_kept_subagent`.

**Interfaces:**
- Consumes: A1, A2 (which completion to hold), A4.
- Produces:
  - `PromptQueueSnapshot.closed: Option<PromptQueueClosed>`, where `PromptQueueClosed { reason: QueueCloseReason }` and `QueueCloseReason` is one of `Finished`, `Stopped`, `Failed`.
  - `PromptQueueMutationError::AgentFinished { current: PromptQueueSnapshot }`, with Display `the agent has finished`.
  - A close receipt the worker awaits:
    ```rust
    pub(crate) struct TaskQueueClosed {
        pub last_operation: Option<OperationId>,
        pub reply: Option<String>,
        pub usage: UsageTotals,
        pub reason: QueueCloseReason,
    }
    ```
    `reply` is the last operation's reply, and `usage` is the sum of the task's operations.
  - Tasks 3, 5 and 6 read `closed`, and Task 4 maps `AgentFinished`.

Why: research A1–A5. Today the worker settles after operation one. A queued turn then runs under a new continuation task, or races the settlement.

- [ ] **Step 1: The failing tests.**

```rust
    #[test]
    fn a_kept_agent_takes_its_queued_messages_before_it_reports() {
        // Keeping host; parent turn starts one kept agent held on a release marker.
        // While held: child_thread.prompt_queue(Add) twice ("first queued", "second queued").
        // Release. Then:
        //   the child's thread ran three operations, in order, all under the original task id;
        //   the registry has one record for the agent, settled once, after the third operation;
        //   the parent's result text is the third operation's reply, not the first's;
        //   the record's usage equals the sum of the three operations' mock usage;
        //   the child's queue snapshot is closed with reason Finished and no items.
    }

    #[test]
    fn a_message_after_the_agent_finished_is_refused() {
        // As above with no queued message; after the record settles:
        //   child_thread.prompt_queue(Add) returns AgentFinished;
        //   its Display is "the agent has finished";
        //   no operation starts on the child's thread.
    }

    #[test]
    fn an_add_racing_the_close_runs_or_is_refused_never_lost() {
        // A test seam holds the actor at the close step (between "queue empty" and "closed").
        // Add during the hold. Release. Exactly one of:
        //   the entry ran as a fourth operation under the original task, then Finished; or
        //   the Add returned AgentFinished with the original input in hand.
        // Assert which, and that the entry is neither run twice nor silently dropped.
    }
```

  Add the same first test for the sync path, `a_sync_kept_agent_takes_its_queued_messages_before_it_reports`.

- [ ] **Step 2: Run them and see them fail.** The first fails because the record settles after operation one with the first reply. The second fails because the `Add` is accepted.
- [ ] **Step 3: The gate in the child's actor.**
  - When an operation on a thread whose queue is task-gated terminalizes, the actor reconciles the journal and any accepted-but-unapplied steer. Then, in one step:
    - if the queue holds an entry, it drains it under the same task;
    - if the queue is empty, it closes the queue with `Finished` and sends `TaskQueueClosed` to the registered receiver.
  - Idle `Add` and the post-terminal drain go through the same gate.
  - Adding to a closed queue returns `AgentFinished` with the snapshot, and the input stays with the caller.
  - The gate is registered by `AgentController::launch` before the first operation starts, and only under a host that keeps its subagents.
- [ ] **Step 4: The worker settles on the receipt.**
  - `settle_operation` becomes "settle on close": it follows each operation the gate starts with the completion A2 names, and interrupts the current one on task cancellation.
  - It takes `reply` and `usage` from the receipt. It does not scan the child's whole history, and it does not sum whole-thread snapshots (research A4).
  - `AgentTurnAdmission::acquire` reuses the original active task for a gated drain and never takes the continuation branch there.
  - `run_threaded_agent_worker` writes the one result as today, with the receipt's reply. If the last operation has no reply, it uses the existing fallback `agent <id> completed`, never an earlier operation's reply.
  - The kept child's MCP registry closes after the receipt, not after operation one.
- [ ] **Step 5: Run.**
  - The new tests.
  - `cargo test -p orca-runtime --lib kept_subagent -j 4 -- --test-threads 2`.
  - `cargo test --test subagent_contract -j 4`.
  - `cargo test -p orca-runtime --test runtime_host -j 4 -- --test-threads 2`.
- [ ] **Step 6: Validators, fmt, commit.** `feat(runtime): a kept agent takes its queued messages before it reports`

---

### Task 3: Stop closes the gate and keeps what it could not send

**Files:**
- Modify: `crates/orca-runtime/src/runtime_host.rs`:
  - the gate from Task 2;
  - `stop_kept_subagents` ~`:4733`.
- Modify: `crates/orca-runtime/src/runtime_actor/thread_actor_operation.rs` (`control_surface_task` `:2328-2365`, `stop_kept_subagent` `:2158`).
- Test: `runtime_host.rs` tests.

**Interfaces:**
- Consumes: Task 2's gate and `closed`; A3, A9, A10.
- Produces: a stopped, cancelled or failed task's child queue is closed with `Stopped` or `Failed`. Its last snapshot still lists, in order, every entry that was not sent. Task 6 hands these back.

Why: research A5–A7 and rulings 3 and 4.

- [ ] **Step 1: The failing tests.**

```rust
    #[test]
    fn stopping_a_kept_agent_keeps_its_unsent_messages_listed() {
        // Held kept agent with two queued entries. StopTask (the Agents panel's path).
        //   the record ends stopped with SUBAGENT_STOPPED_BY_PERSON;
        //   the child's last queue snapshot: closed Stopped, items == the two entries, in order;
        //   no operation started after the stop;
        //   a later Add returns AgentFinished.
    }

    #[test]
    fn a_kept_agent_stops_while_main_is_idle() {
        // Async kept agent; main's turn ends while the agent is held with one queued entry.
        // StopTask from main's view with main idle:
        //   accepted (not refused for want of an active main operation);
        //   the record ends stopped; the entry is listed in the closed snapshot.
    }

    #[test]
    fn a_failed_queued_turn_closes_the_gate_and_fails_the_task() {
        // Held kept agent; queue an entry whose expansion fails (A6's failing case).
        // Release:
        //   the queue is closed Failed, the entry listed;
        //   the record ends failed with the expansion error;
        //   the queue is not left paused.
    }

    #[test]
    fn quitting_closes_a_draining_agents_gate() {
        // Kept agent between two queued operations. stop_kept_subagents (R6's path):
        //   the record ends stopped, not indeterminate;
        //   no further operation starts;
        //   the call returns within its bound.
    }
```

- [ ] **Step 2: Run them and see them fail**, as A3 and A9 say they fail today.
- [ ] **Step 3: Stop reaches the gate.**
  - The person's stop intent, from `stop_kept_subagent`, and a task cancellation (main's Esc or Ctrl+C, a parent cancel, quit) all close the child's gate with `Stopped`, and cancel the operation that was actually admitted.
  - What counts as unsent:
    - a prepared head that was not admitted is unsent, and so is an accepted-but-unapplied steer;
    - an accepted or running head is not.
  - `control_surface_task` accepts a stop for an active kept binding without an active main operation. It validates the existing fence (task ID, revision, background owner). Main's actor acknowledges the intent and does not wait for the child's terminal.
  - A failed admission or expansion closes with `Failed` (ruling 4).
- [ ] **Step 4: Run.**
  - The new tests and Task 2's.
  - `cargo test -p orca-runtime --lib stop -j 4 -- --test-threads 2`.
  - `cargo test --test subagent_contract -j 4`.
  - The whole `orca-runtime --lib` once, unfiltered.
- [ ] **Step 5: Validators, fmt, commit.** `feat(runtime): stopping a kept agent keeps the messages it had not sent`

---

### Task 4: A message goes where it was typed, and the controller stays on main (T3, CodeRabbit 4726544571)

**Files:**
- Modify:
  - `crates/orca-tui/src/protocol.rs` (`UserAction` submit variants gain a `target: MessageTarget`);
  - `queued_input_actions.rs` (`:117`, `:155`, `:198`, `:264`, `:284`);
  - `idle_submit_actions.rs` (`:29`, `:250`, `:310`).
- Modify:
  - `action_dispatcher.rs` (`:247` guard, `:391`, `:431`, `:480`);
  - `hosted_view.rs` (`adopt` `:201`, `OutOfStep` `:56`, `:313`);
  - `hosted_controller.rs` (`follow_view` `:302`, `:417`; `:721`, `:750`, `:776`, `:805`);
  - `hosted_session.rs` (`:439`);
  - `operation_controller.rs` (`:447`).
- Test: `action_dispatcher.rs`, `hosted_child.rs` live fixture, `state_integration_tests.rs`.

**Interfaces:**
- Consumes: Task 2's `AgentFinished`, A5, A6.
- Produces:
  ```rust
  pub(crate) enum MessageTarget {
      Main,
      Side { thread: ThreadId },
      Agent { owner: ThreadId, task_id: String, thread: ThreadId },
      ReadOnly,
  }
  ```
  It is set when the composer's text becomes an action, and carried unchanged through any hold, retry or mailbox.
  - The view gains `send_to_agent(target, action) -> Result<(), MessageRefused>`, with
    ```rust
    pub(crate) struct MessageRefused {
        pub action: UserAction,   // the whole draft, given back intact
        pub message: String,      // the line the person reads
    }
    ```
  - `AGENT_STILL_RUNNING` and `OutOfStep::AgentRuns` are removed.

Why: research B1–B3 and B5. A message typed in an agent's view must reach that agent and nothing else, even if the view changes before it is sent.

- [ ] **Step 1: The failing tests.**

```rust
    #[test]
    fn enter_in_a_running_agents_view_queues_for_that_agent() {
        // Live fixture, main running, agent A held. In A's view: QueuePrompt("for A").
        //   A's queue lists "for A"; main's queue is unchanged; nothing handed back.
    }

    #[test]
    fn ctrl_enter_in_a_running_agents_view_steers_its_operation() {
        // As above, SubmitNow("steer A"), text only:
        //   A's next provider request carries "steer A"; main's operation got nothing.
        // With an image: queued at the front of A's queue, not steered.
    }

    #[test]
    fn a_held_message_keeps_its_target_across_a_return() {
        // Full controller mailbox; QueuePrompt in A's view; Return before it is sent.
        //   it reaches A's queue, not main's.
        // Repeat for main → A, A → B, and A finishing in between: the last is handed
        // back with "this agent has finished: return to the main conversation to send a message".
    }

    #[test]
    fn the_controller_stays_on_main_while_an_agent_is_on_screen() {
        // Open A with main idle; submit in main after return:
        //   main's turn runs on main's thread;
        //   at no point did the controller's thread equal A's thread.
    }
```

- [ ] **Step 2: Run them and see them fail.** Today the first is handed back with `AGENT_ON_SCREEN`.
- [ ] **Step 3: Stamp, route, de-adopt.**
  - Stamp at the acceptance points research B5 names, before any hold, image work or optimistic effect.
  - The dispatcher resolves the stamp and chooses the route before any retry or mailbox:
    - `Agent` goes to the view's child queue or steer (ruling 2);
    - `Main` and `Side` go as today;
    - `ReadOnly`, or an `Agent` whose task has ended, is handed back with today's finished string.
  - Remove `HostedView::adopt` from focusing a child. Split what `announce_runtime_ready` did for a child (mention context, queue observation, recap and withdrawal, attachment transition) into a view-side setup (research B2), and keep main's binding.
  - Keep the refusal for a finished or checkpoint view.
- [ ] **Step 4: Run.**
  - The new tests.
  - The whole `orca-tui --lib` once.
  - `tui_esc_closes_agents_before_returning_from_the_running_child` and `tui_tasks_workspace_stops_one_subagent_without_terminal_spam` (`tests/tui_pty_contract.rs:702`, `:625`).
- [ ] **Step 5: The tests that change on purpose** (research G):
  - `a_message_typed_in_an_agents_view_comes_back_with_its_text` (`T/action_dispatcher.rs:972`) becomes a delivery test.
  - `a_message_in_an_agents_view_is_handed_back_whether_or_not_a_turn_runs` (`T/operation_controller.rs:2156`) and the `out_of_step` cases (`T/hosted_view.rs:403`) keep only the finished and stale cases.
  - `a_refused_message_comes_back_with_its_text` and `full_event_mailbox_retains_complete_child_drafts_in_order` (`:935`, `:1046`) are rebased onto a finished agent.

  List each one in the report, with the reason.
- [ ] **Step 6: Validators, fmt, commit.** `feat(orca-tui): a message typed in an agent's view goes to that agent`

---

### Task 5: The agent's queue above the composer

**Files:**
- Modify: `crates/orca-tui/src/hosted_child.rs` (focus `:876`, `:951`; return `:1397`), `queued_input.rs` (`:738`, `:825`), `ui.rs` (`:966-987`), `hosted_session.rs` (`:392`, `:454`).
- Test: the `hosted_child.rs` live fixture; `ui.rs` render tests.

**Interfaces:**
- Consumes: Task 4's routing and the child's queue watch; Task 2's `closed`.
- Produces: a queue preview keyed by `(thread, revision)`. Edits carry the child's queue revision.

- [ ] **Step 1: The failing tests.**

```rust
    #[test]
    fn an_agents_queued_messages_are_listed_in_its_view() {
        // Two messages queued for A from A's view: A's view lists both above the composer.
        // Return: main's queue preview shows main's queue only.
        // Open A again: both listed (hydrated from A's queue, not from TUI memory).
    }

    #[test]
    fn editing_an_agents_queued_message_edits_its_queue() {
        // Alt+Up in A's view pulls A's last queued message into the composer;
        // A's queue no longer lists it.
        // A revision conflict keeps the edit's text in the composer.
    }

    #[test]
    fn the_queue_rows_follow_the_conversation_on_screen_after_a_rebuild() {
        // Projection-rebuilt child view (ChildProjectionReset): A's rows come from A's snapshot.
    }
```

- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Subscribe to and hydrate the child's queue.**
  - Hydrate when the child's attachment projects, after the reset, in the focus transition's order (research B4).
  - Reject snapshots for another thread, and revisions out of order.
  - On return, restore main's preview from main's queue watch. Main's watch keeps running while the agent is on screen.
  - Do not use `SubmitQueued` as a second sender for a child (research B1).
- [ ] **Step 4: Run.** The new tests, and the whole `orca-tui --lib` once.
- [ ] **Step 5: Validators, fmt, commit.** `feat(orca-tui): an agent's queued messages are listed in its view`

---

### Task 6: What comes back is added to the draft (CodeRabbit 4726544575, E1)

**Files:**
- Modify: `crates/orca-tui/src/runtime_event_actions.rs` (`:150-209`), `state_reducer.rs` (`:994`, `:1028`), `diagnostics.rs` (`:78`), `protocol.rs` (a `TuiEvent::QueuedMessagesReturned { task_id, label, entries }`).
- Test: `runtime_event_actions.rs` tests, `state_integration_tests.rs`, `tests/tui_pty_contract.rs:1573`.

**Interfaces:**
- Consumes: Task 3's closed snapshot with its unsent entries; Task 4's targets.
- Produces:
  - an `append_returned(text, bindings, images)` helper on the composer's state (wherever A5 finds it held), the only way returned content enters the composer;
  - the notice `Messages queued for <name> came back to the composer.`, where `<name>` is the agent's label as `Agent stopped: <name>` uses it.

- [ ] **Step 1: The failing tests.**

```rust
    #[test]
    fn a_late_refusal_is_added_after_a_newer_draft() {
        // Composer holds "newer" with one image and one bound mention.
        // A SubmissionRejected for an older "older" (with its own image and mention) arrives:
        //   composer text == "newer\n\nolder";
        //   both images present, in that order;
        //   both mentions bound, the second shifted by len("newer\n\n");
        //   no turn started, status unchanged.
    }

    #[test]
    fn a_stopped_agents_unsent_messages_come_back_once() {
        // A stopped with two unsent entries; composer empty:
        //   composer == "first\n\nsecond", with their images and bindings;
        //   notice "Messages queued for A came back to the composer." once;
        //   a second identical snapshot changes nothing (dedup by entry id).
        // Same with A off screen (stopped from main's Agents panel).
    }

    #[test]
    fn a_hand_back_is_a_notice_not_an_invalid_input_card() {
        // Message in a finished agent's view:
        //   the composer gets the text back;
        //   the transcript shows the finished line as a notice;
        //   no "Input was not accepted [input.invalid]" card and no
        //   "Correct the input and submit it again.".
        // Real invalid input still shows its card (submission_rejection_removes_optimistic_user_and_returns_idle unchanged).
    }
```

- [ ] **Step 2: Run them and see them fail.** Today the composer is replaced, nothing comes back from a stop, and the card shows.
- [ ] **Step 3: Append, never replace.**
  - Capture the newer composer before reducing an older receipt.
  - Reconcile only the matching optimistic submission or token (research B5).
  - Route every hand-back through `append_returned`.
  - The TUI watches the queue of every agent it sent a message to, not only the one on screen. When that queue's snapshot is closed with entries, it hands them back once, keyed by entry ID. Nothing else of an agent off screen is held.
  - A conversation hand-back produces a notice. The `input.invalid` diagnostic stays for real invalid input.
- [ ] **Step 4: Run.**
  - The new tests.
  - The whole `orca-tui --lib` once.
  - `tui_a_finished_agent_opens_its_conversation_now_and_after_a_resume`, with its finished-refusal assertion kept, plus a check that no invalid-input card shows.
- [ ] **Step 5: Validators, fmt, commit.** `fix(orca-tui): what comes back is added to the draft, not put in its place`

---

### Task 7: `/stop` in an agent's view (T4)

**Files:**
- Modify: `crates/orca-tui/src/commands/mod.rs` (`:75`, `:212`, `:265`, `:301`), `slash_command_actions.rs` (`:134`, `:379`), `slash_menu_actions.rs` (`:29`), `ui.rs` (`:4836-4861`).
- Modify: `crates/orca-runtime/src/tasks.rs` (`:1153-1161`, `:1239`), `runtime_subagent_call.rs` (`:1515`, `:1579`), `runtime_actor/thread_actor_generation.rs` (`:91`), and the stop request path (`StopTask` → `stop_kept_subagent`).
- Test: `commands` tests, `ui.rs` render tests (`:12222`, `:12239`), `tasks.rs` tests, `tests/tui_pty_contract.rs:702` and `:625`.

**Interfaces:**
- Consumes: Task 3's stop through the gate; Task 4's targets.
- Produces:
  - `StopOrigin { AgentsPanel, AgentConversation }`, carried with the person's stop intent;
  - `SUBAGENT_STOPPED_BY_PERSON_IN_CONVERSATION`, with the ruling 5 sentence.

- [ ] **Step 1: The failing tests.**

```rust
    #[test]
    fn stop_in_a_running_agents_view_stops_that_agent() {
        // A and B running; in A's view "/stop":
        //   StopTask for A's task id (not the selected panel row, not main);
        //   A's record ends stopped with SUBAGENT_STOPPED_BY_PERSON_IN_CONVERSATION;
        //   B and main go on; "/stop" never reaches a provider or a queue.
    }

    #[test]
    fn stop_is_offered_only_in_a_running_agents_view() {
        // Slash menu in main: no "/stop". In a finished agent's view: none.
        // Typed "/stop" in main: today's unknown-command line.
        // In a finished agent's view: "This agent has finished. Its conversation is read-only."
    }

    #[test]
    fn a_stop_from_the_conversation_reads_as_the_persons() {
        // tasks.rs: is_a_persons_stop is true for the marker with either sentence;
        // a 0.5.27 record (marker + panel sentence) still reads as a panel stop;
        // the pending parent message carries the conversation sentence for /stop.
    }
```

  Also extend `running_child_activity_line_after_live_turn_start_does_not_offer_interrupt` and `running_child_activity_line_after_projection_rebuild_does_not_offer_interrupt`: the row reads `Running <elapsed> · <detail> · /stop`; main's row is unchanged; a finished view's row has no hint.
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: The command, the row, the origin.**
  - `/stop` takes no arguments. Its catalog description is `Stop this agent`, and it is discoverable only in a live, bound agent's view.
  - On execution it checks the accepted target, then sends the existing parent-routed `StopTask` for that task with `StopOrigin::AgentConversation`.
  - Keep `/agents` and `s` unchanged, with `AgentsPanel`.
  - Do not put `/stop` or Ctrl+C into the Esc stack (research C1).
  - Change the classifiers and the saved-record readback together.
- [ ] **Step 4: Run.**
  - The new tests.
  - The whole `orca-tui --lib` and the whole `orca-runtime --lib`, once each.
  - The two PTY tests, extended. `:702`'s child frame shows `· /stop` and no `Esc interrupt`. `:625` adds `/stop` on the focused agent: one stopped record, the parent's reply, and no notification loop.
- [ ] **Step 5: Validators, fmt, commit.** `feat(orca-tui): /stop in an agent's view stops that agent`

---

### Task 8: Small things the stage 2 run found

**Files:** as research E names them.

- [ ] **E2.** A cancelled agent's card in a read-only view drops `Submit the request again to retry.` and keeps its status and reason (`T/diagnostics.rs:359`; `T/surface_projection.rs:1905`, `:2397`, `:2413`; `T/hosted_child.rs:346`). Main's retry advice stays where it applies. Prove the live → finished path and the reopen after resume.
- [ ] **E4.**
  - `Agent failed: <name>` and `Agent blocked: <name>` show the agent's name. The reason moves to the task details (`T/subagent_lines.rs:24`, `:234`; `docs/subagents.md:143`).
  - Test with a name different from the error, on live and resumed rows. The indeterminate details stay reachable.
- [ ] **E5.** The compact list and dock labels collapse whitespace runs, including newlines and CRLF, to one space before clamping. The full command and the history are untouched (`T/ui.rs:2345`, `:2396`, `:5039`). Test `line1\nline2` and a heredoc in both labels.
- [ ] **E3 and E6, only if Task 1 allows.**
  - If A8 shows an ordering anchor, place a child's end line by it. Test an end before main's final reply that is committed after it, within one turn and across two dated turns, after return and after resume.
  - If A7 shows the patch in the saved typed snapshot, feed it to the cold child view so a replayed write shows `+1 −0` and its diff.
  - Otherwise, record each one as deferred, with A7 or A8 as the reason.
- [ ] **Run.** Each item's tests; the whole `orca-tui --lib` once.
- [ ] **Commit.** One commit per item: `fix(orca-tui): <what a person no longer sees>`.

---

### Task 9: What a person is told, and the terminal

- [ ] **Docs.** In `docs/subagents.md` ("Subagents Started From The TUI"):
  - Replace the live hand-back (`:130`) with Enter, Ctrl+Enter, the agent's queue and its edits.
  - Add `/stop` beside `s`, and the conversation sentence beside the panel's (`:149`).
  - Say that messages queued for an agent come back to the composer when it is stopped, and that quitting does not keep them.
  - Leave the idle-main quit warning (`:163`) as it is. If ruling 1 took the fallback, describe steering only.
  - Update the README and `site/src/docs/md/{en,zh}/terminal-ui.mdx` where they say a message in an agent's view is handed back.
- [ ] **The whole suite.** `cargo nextest run --workspace --all-targets --locked --profile ci --no-fail-fast --retries 0`, once. List each failure with its cause.
- [ ] **The real-terminal run** (the controller, with the real key; spec stage 3):
  1. In auto-edit, with main running, start two agents that each write a file and an essay.
  2. Open one, queue a message to it, and steer the other from its own view.
  3. The reply main receives reflects both.
  4. `/stop` one agent with a message still queued: main is told with the conversation sentence, and the queued message comes back to the composer after a draft typed meanwhile.
  5. Return, `--resume latest`, and open both again.

  Frames go under `/tmp/orca-stage3/run-*/`. The run is recorded in the spec, under the stage 2 run record.

---

## Self-review of this plan against the spec

- **R4**: Task 2 (drain under one task, last reply, usage summed, close, refusal after close) and Task 3 (stop closes and returns).
- **T3**:
  - Task 4 (Enter and Ctrl+Enter through the view; adoption and the `AgentRuns` half of the guard removed; the finished guard kept);
  - Task 5 (queue edits and rows);
  - Task 6 (handed back to the composer).
- **T4**: Task 7 (Esc unchanged; `/stop`; the row reads `Running 12s · writing · /stop`).
- **Item 7 and its fallback**: Task 1, ruling 1.
- **Stage 2 leftovers**: Task 6 (E1), Task 8 (E2–E6).
- **CodeRabbit 4726544571**: Task 4. **4726544575**: Task 6.
- **The spec's Testing list for this stage**:
  - the queue drains before the task settles, and a message after closing is refused (Task 2);
  - quitting leaves tasks stopped (Task 3);
  - Enter and Ctrl+Enter reach the child with main running (Task 4);
  - a message to a finished agent is handed back (Tasks 4, 6);
  - Esc returns and interrupts nothing (Task 7's unchanged Esc stack);
  - `tests/subagent_contract.rs` stays untouched (Global Constraints).
- **Not in this change** (spec): asking on a subagent's behalf; continuing a finished subagent; conversations for detached kinds. None is touched.
