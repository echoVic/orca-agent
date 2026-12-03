# Alarms (Alarms and Recurring Tasks, Stage 1) — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** In the TUI's main conversation the agent can set an alarm with a note to itself. When the alarm is due the runtime wakes the conversation if it is idle, or hands the note to the running turn at its next boundary. Alarms are saved with the conversation, shown in the tasks dock and in `/schedule`, and can be cancelled there by the person.

**Architecture:** One `AlarmStore` per main conversation, shared by the conversation's actor and its turn thread, holds the pending alarms with wall-clock due times and saves every change as a session record that older versions skip. The `alarm` tool changes the store. A due alarm's notice is a system delivery appended where a finished agent's result is appended today (`deliver_boundary_notices`), and an idle conversation is woken by a hook beside the one for finished agents. The TUI reads the store through a watch channel, as it reads the prompt queue.

**Tech Stack:** Rust 2024; `orca-core` (tool names, config), `orca-tools` (registry), `orca-runtime` (thread actor, turn loop, thread store), `orca-tui` (ratatui 0.30). `chrono` 0.4 for local times; no new dependency.

**Spec:** `docs/superpowers/specs/2026-12-01-alarms-and-recurring-tasks-design.md`. Stage 1 is item 1 of its "Stages". Its section "Amendments after the stage 1 research" (A1–A12) wins over the earlier text and is cited here as "spec A3" and so on.

**Research this plan argues from:** `.superpowers/sdd/2026-12-01-alarms-and-recurring-tasks/research.md` (the runtime, read at `38cfcd2e`, nothing run), cited as "research A6", and `research-2.md` beside it (the TUI after the console, read at `76948295`), cited as "research-2 B2". Line numbers are a place to start reading. The ledger is `.superpowers/sdd/2026-12-01-alarms-and-recurring-tasks/progress.md`.

## Global Constraints

- **Branch** `feat/alarms`, from `origin/main` at `76948295` (the merge of PR #208, the console). The ledger records the SHA.
  - One commit per task, with the message the task gives. A fix after review is a new commit; nothing is amended.
  - Implementers do not push; the controller does.
  - The first commit adds the spec and this plan (cherry-picked from `docs/alarms-and-recurring-tasks`).
- **Line numbers.** Tasks 2–4 cite lines read at `38cfcd2e`; every runtime, core and tools file they name is byte-identical at `76948295` except `crates/orca-runtime/src/thread_store/writer.rs`, where everything after line 737 moved down by 16 (the two exhaustive matches are at `1558–1564` and `1717–1723`). Tasks 5–7 cite lines read at `76948295` (`research-2.md` in the ledger's directory, cited as "research-2 B2").
- **Other hosts stay as they are.** `orca exec`, the app server, ACP, a daemon and a TUI attached to a daemon offer no `alarm` tool, create no store, wake for nothing and deliver nothing (spec A7). A conversation with saved alarms opened there keeps them saved. `tests/subagent_contract.rs` and the frozen JSONL request and event counts pass unchanged.
- **What the model sees changes in three places only:** the `alarm` tool's definition (TUI main conversation only), the alarm notice (Task 4), and the alarm wake prompt (Task 4). The system prompt does not change: it has 17 characters of budget left and four pinned digests (research A6).
- **Strings a person or the model reads** are used exactly as written in the task that introduces them.
- **Both display paths.** Live display and the display rebuilt from a snapshot (resume, return) are two paths. Every task that changes what a conversation shows proves both, and its report says which test proves which.
- **Time.** A due time is wall-clock milliseconds since the Unix epoch. Nothing in this feature uses `Instant` or a tokio sleep to decide that an alarm is due (spec A3). Every read of "now" for an alarm goes through `AlarmStore::now_ms`. Tests set the clock; no test sleeps to let an alarm come due.
- **Limits** are the constants of Task 2, in `alarms.rs` only (spec A8).
- **No new warnings.** No new `#[allow(...)]`. No new clippy warning in touched code: `cargo clippy -p orca-runtime -p orca-tui -p orca-core -p orca-tools -j 4 2>&1 | grep -c "^warning"`; Task 1 records the count at the branch point. No `unwrap()` outside tests.
- **Validators and manifests.**
  - No new Unix-only call: none is needed (research A12).
  - A new `UserAction` or `ThreadCommand` variant is recorded in the surface contract manifest, the validator's count literal and the three digests (research A10). `EventType` gains no variant.
  - `for f in scripts/validate-*.mjs scripts/test-validate-*.mjs; do node "$f" >/dev/null || echo "FAILED $f"; done` prints nothing at the end of every task.
- **CPU** (the owner's rule): one cargo at a time, in the foreground, with a timeout; `-j 4`, `--test-threads 2`; `CARGO_INCREMENTAL=0`; no load helpers; repeated runs one after another.
- **The key.** The contents of `~/.orca/auth.json` are never printed, logged, copied into a report or committed. Nothing writes under the real `~/.orca` or `~/.agents`. Only Task 8's run uses the real key, and the controller runs it.
- **Read before writing.** Where a step gives the behaviour, the names and the test but not every line of code, read the code it touches first. Where a test is given as a name plus what it asserts, write a real assertion for each point.
- **Ordering in tests.** Tests order on the effect itself: a saved record, a snapshot, a channel, the set clock. Never on a sleep, except the documented wait for one 50 ms actor pass, bounded by a deadline.

## Rulings made while planning (the controller's, recorded in the ledger)

1. **One prompt when both are owed.** The alarm hook runs before the hook for finished agents at the top of the actor's loop. Its turn's opening drains both kinds of notice, and its prompt names both. The wake counts once, as an alarm wake (spec A6).
2. **The store is shared, and saves itself.** The tool runs in the turn's thread and the hook in the actor, so the store is an `Arc` with a mutex inside, registered in the thread's extension store and held by the actor. Each change is saved before it is published; a failed save leaves the store as it was and the caller gets the error. `write_durable_record` already serialises writers of one session file.
3. **A newer record is left alone.** If the latest saved alarms record has a `version` other than 1, the store is read-only for the session: the tool refuses with the sentence in Task 3, nothing fires, nothing is written.
4. **Ids** are `a1`, `a2`, … from a counter saved in the record, never reused in a conversation. The notice text contains the id and the due time, so `append_system_delivery_once` never drops a second alarm as a duplicate.
5. **Delivered means removed.** An alarm leaves the store once its notice is in the conversation and saved. If the append fails it stays due.
6. **What holds due alarms and is shown:** the limit on unattended wakes, and a queue paused by the person's interrupt (spec A4). Other gates are short and are not labelled.
7. **The note a person sees** was decided by Task 1's probe 1 (spec A2 and A14): no item can be added, so every display shows the fixed line `Alarm due`. Tasks 2, 4, 5, 7 and 8 below are already rewritten for that; see "Amendments after Task 1".
8. **After the console** (research-2's open questions; spec A13):
   - `/schedule` uses the keys every command surface uses: typing filters, `Ctrl+D` cancels through the standard confirmation, Enter continues under a hold. A surface with letter keys of its own would be the only one.
   - With the console on, the dock row is not on screen while a page, a preview or the Details overlay has the centre. Accepted for stage 1; no mark in the console's top bar, no entry for Schedule at the bottom of Threads and no mark on conversations in Threads (each changes most console goldens; the entry comes with stage 3's form).
   - An agent's view and a side conversation show no alarm row, and `/schedule` there says alarms are for the main conversation.
   - A side conversation detaches main, so due alarms wait until the person returns, as finished agents' results do. Documented, no line on screen.
   - The console's preview stops showing a wake's prompt as the person's message (Task 5; it fixes today's child-results wake there too). `/rewind` keeps listing a wake as a checkpoint titled with its prompt, as it does today.
   - The dock's glyph is `◷`, one cell wide like the dock's other glyphs, not the two-cell emoji of the spec's sketch.
   - The line on leaving is the same whether the alarms left were held, read-only or neither.

## File Structure

| File | Responsibility |
| --- | --- |
| `crates/orca-runtime/src/alarms.rs` (new) | `Alarm`, `AlarmsRecord`, `AlarmsView`, `AlarmStore`, limits, the clock, time parsing, the notice text. No actor or tool code. |
| `crates/orca-runtime/src/thread_store/types.rs`, `writer.rs` | The `runtime.alarms.snapshot` record: read latest, write, redact. |
| `crates/orca-core/src/tool_types.rs`, `config/mod.rs` | `ToolName::Alarm`, `ToolCapability::Alarm`, the launch flag `alarms.interactive`. |
| `crates/orca-tools/src/registry.rs` | The tool's definition and description. |
| `crates/orca-runtime/src/runtime_special.rs`, `tool_router.rs`, `tool_invocation.rs`, `command/launch.rs`, `runtime_event_projector.rs` | Dispatch, the refusal without a store, visibility, the flag at launch. |
| `crates/orca-runtime/src/runtime_turn_loop.rs`, `controller.rs` | Delivery of due alarms at the two boundaries. |
| `crates/orca-runtime/src/runtime_host.rs`, `runtime_actor/thread_actor_operation.rs` | The store on the handle and in the actor, the idle hook, the count of unattended wakes, the wake's reason. |
| `crates/orca-tui/src/…` (Tasks 5–7) | The alarm state, the wake's note, the dock row, `/schedule`, resume and leaving. |

---

### Task 1: Run the probes the plan relies on

No product commit. Throwaway tests are written in the checkout, run, and removed (`git status --short` is empty at the end). Report: `task-1-report.md` in the ledger's directory, one section per probe with the test code that was run, the command, the result and a one-line answer.

**Files:** none kept.

- [ ] **Step 1: Baseline.** On `feat/alarms` at the branch point record: the clippy count (command in Global Constraints); `cargo test -p orca-runtime --lib -j 4 -- --test-threads 2` and `cargo test -p orca-tui --lib -j 4 -- --test-threads 2` totals; the validators loop; the names of the four prefix-digest tests (`crates/orca-runtime/src/tool_invocation.rs:908–920`) and that they pass.

- [ ] **Step 2: Probe 1 — a system item beside the wake (spec A2).** Clone `a_turn_the_thread_wakes_for_is_recorded_on_the_surface` (`crates/orca-runtime/src/runtime_host.rs:50500–50577`). In the clone, add to the wake's admission batch one `SurfaceItem::SystemMessage` with `origin: SurfaceItemOrigin::RuntimeContext` and the text `Alarm: look at CI run 123 · set 14:22` (the place is `start_runtime_turn_on_surface`, `crates/orca-runtime/src/runtime_actor/thread_actor_operation.rs:4102` on; the user item is built near `4669`). Answer each with a run:
  1. Does the reducer accept the batch (`crates/orca-runtime/src/runtime_surface/reducer.rs:2234–2266`, `4211`)?
  2. Is the item in the snapshot, in order, directly before or after the wake's user item? Which?
  3. After the host is shut down and the conversation resumed in a second host, is the item in a fresh attachment's snapshot?
  4. Can the same kind of item be committed from the turn's thread at a loop boundary of a running turn (where `deliver_loop_notices` runs, `crates/orca-runtime/src/runtime_turn_loop.rs:497`)? Say which commit path you used or why none exists.
  5. Does the rebuilt TUI path show such an item today (`crates/orca-tui/src/surface_projection.rs:919–924`) and does the live path ignore it (`1654–1660`)? Read, then prove with one projection test.

- [ ] **Step 3: Probe 2 — older versions skip the record (spec fact 6).** Get the released `0.5.25` and `0.5.30` binaries for this machine from the project's GitHub releases into a new directory under `/tmp/orca-stage3/` (`gh release download`). With a throwaway `ORCA_HOME` under `~/Library/Caches/` create a session with the current build and the mock provider, then append this exact line to its session file:

  ```json
  {"type":"runtime.alarms.snapshot","ignorable":true,"version":1,"next_id":2,"alarms":[{"id":"a1","note":"look at CI run 123","set_at_ms":1796134920000,"due_at_ms":1796135520000}]}
  ```

  With each old binary, run a command that loads the session without calling a model (find one: the session list, an export, or resume with the mock provider if the release build has it). Report for each version: the command, whether the session opens, and its reported health. Then prove the negative control: the same line without `"ignorable":true` is reported as from a newer version.

- [ ] **Step 4: Probe 3 — `/resume` inside the TUI (spec A10).** With today's wake for finished agents: a PTY test (in `tests/tui_pty_contract.rs`, thrown away) that leaves a conversation with one owed background result, opens another conversation, and comes back with `/resume`. Report the order on screen of the history and the wake's note (`Background agents finished…`), over 10 runs. Then swap `announce_runtime_ready` and `emit_typed_history_snapshot` in `crates/orca-tui/src/hosted_session_lifecycle.rs:562–566`, rerun 10 times, and run the whole PTY suite once with the swap. Report whether the swap is safe.

- [ ] **Step 4b: Probe 3b — how the wake's start reaches the TUI (research-2 question 11).** For today's child-results wake in the TUI: does its `RuntimeTurnStarted` reach the reducer through the surface follow (`crates/orca-tui/src/surface_client.rs:3277–3297`) or through the raw observer (`runtime_event_to_tui`, `crates/orca-tui/src/hosted_session.rs:284–300`), or either, and when each? If the raw path can deliver it, say what the `TurnStarted` payload holds and whether a key for the wake's reason can be added to it without a new `EventType` variant and without changing a frozen JSONL count. Also, with probe 1's item in place: the order in which the live note item and the wake's `RuntimeTurnStarted` reach the reducer, over 10 runs.

- [ ] **Step 5: Probe 4 — the store and an in-band agent.** In a kept-agent host test, insert a marker value into the parent thread's extension store and read it from the child's tool router (`extension_stores.thread_store()`, as the `TaskStop` arm does, `crates/orca-runtime/src/tool_router.rs:362–386`) and from the child's turn loop. Report whether the child sees the parent's value. Tasks 3 and 4 guard on depth and on `turn_context.task_id.is_none()` either way; this tells us whether the guard is the only thing between a child and its parent's alarms.

- [ ] **Step 6: Report and stop.** End with `DONE`, or `NEEDS_CONTEXT` naming the probe that could not be run. The controller writes "Amendments after Task 1" into this plan before Task 2 starts.

---

## Amendments after Task 1 (2026-12-02)

Task 1 ran at `c0d9db6e` (sources of `76948295`). Its report with every patch and log is `.superpowers/sdd/2026-12-01-alarms-and-recurring-tasks/task-1-report.md`. The task text below is already changed to match; this section says what changed and why.

**T1. No note item; the line is `Alarm due`.** The reducer accepts a `SystemMessage { origin: RuntimeContext }` after the wake's user item, but the commit is refused before the reducer: the admission exception of the actor's commit authority takes exactly `[admission, item]` (`crates/orca-runtime/src/runtime_surface/commit.rs:10750`), and its general branch (`:7124–7171`) takes no generation-scoped event. The real admission ended in `StalePublisherPermit`, the wake did not start, and the owed result stayed pending. A running turn's thread has no path that commits such an item at all (`runtime_surface/ingress.rs` offers provider, tool, plan, workflow and subagent operations only). No production code creates a system item today except manual compaction (`commit.rs:290`, origin `HistoryMaterialization`). So:
  - An alarm wake shows one system row, `Alarm due`, live, rebuilt and in the transcript replay. The three cannot differ, because all three read the same fixed prompt.
  - An alarm delivered into a running turn shows no row (spec A12).
  - `alarm_note_line` and everything about note items are gone from Tasks 2, 4 and 5.
  - The note is not put into the wake's prompt to be read back for display. The prompt of a turn is treated as the person's words: `skill_context::append_mentions` (`crates/orca-runtime/src/controller.rs:547`) loads the body of any skill named as `$name` in it, and later readers of user text would do the same kind of thing. An agent's note must not get that.
  - To make up for the missing note, the wake's prompt asks the agent to say first which alarm fired (Task 4). Task 8's real-key run checks how that reads.
  - A typed note beside the wake needs the admission exception widened and a probe that 0.5.25–0.5.30 replay such a batch. That is for stage 2, where a run of a recurring task needs a label anyway.

**T2. The wake's reason is read from the prompt, on both paths.** With a view attached, the wake's start reaches the TUI through the surface follow; with none following, the raw `TurnStarted` does, and its payload already holds `prompt`. So nothing is carried on `RuntimeStartedTurn`: `start_runtime_turn_on_surface_with_output` sets `QueueSurfaceFollow.wake = runtime_wake_for_prompt(prompt)` where it builds the follow (`thread_actor_operation.rs:4190`, the only place), and `runtime_event_to_tui` calls `runtime_wake_for_prompt` on the payload's `prompt`. No payload key and no `EventType` variant is added.

**T3. `/resume` shows the history before the wake.** Today's order is history, the wake's row, `Resumed saved conversation.`; and the wake's row is there only because the snapshot happens to hold the wake's item already. With `announce_runtime_ready` after `emit_typed_history_snapshot` in the `/resume` branch the order is history, `Resumed saved conversation.`, the wake's row, in 10 of 10 runs, with one row, one reply and the result delivered. The wake cannot start before `announce_runtime_ready` binds an observer, so after the swap the snapshot never holds it and the row comes from the live path only. Task 7 makes the swap in the `/resume` branch (`hosted_session_lifecycle.rs:548–566`) and leaves the two fork branches as they are (a fork has no alarms). The controller's native run of the TUI lib and the whole PTY suite with the swap is recorded in the ledger.

**T4. A kept agent has its own extension store.** The child's router and turn loop read the child's store, and a value put in the parent's is not in it. With the store registered only on a main thread (Task 4, item 1), a child's `alarm` call finds no store and is refused by that alone; the depth and `task_id` guards stay as written.

**T5. Released versions skip the record.** The official 0.5.25 and 0.5.30 binaries for this machine open a session that ends in the record line of Step 3 as `healthy`, with its 3 messages; the same line without `"ignorable":true` makes both report `newer_version` (`unknown_record_type`). The record's shape in Task 2 stands. (The report's failed 0.5.30 standalone binary was a copy damaged in the sandbox; a fresh extraction of the same archive verifies and is byte-identical to the npm one.)

**T6. Baseline at `c0d9db6e`:** clippy 529; validators clean; TUI lib 2,385 passed; the four prefix locks are entries of one test, `tool_invocation::tests::apply_patch_flag_off_preserves_the_serialized_provider_prefix`, which passes. In Codex's sandbox the runtime lib has 14 failures (nested Seatbelt, `/bin/ps`, and `workflow_bootstrap_retries_stdin_and_delivers_agent_results`); a task reports any failure outside that list.

**T7. The tool is registered only where the flag is set (ruled 2026-12-02, on Task 3's stop).** Registering `alarm` in every registry, as `computer` is, would change two things on every host with the flag off: the count of Orca tools in the MCP startup estimate (`crates/orca-runtime/src/mcp_startup.rs:82`, which counts `default_tool_registry()`), and a configured external tool named `alarm`, which a built-in registered first displaces (`crates/orca-tools/src/registry.rs:239–248`, `:532–541`). So `alarm` follows `apply_patch` instead (`registry.rs:782`): it is registered only in a registry built for a session whose `config.alarms.interactive` is set, and `default_tool_registry()` never holds it.
  - Flag off (every host but the TUI, and a kept agent's thread): nothing changes. The registry, the MCP estimate, an external tool named `alarm` and its dispatch are as today; a call to `alarm` with no such external tool fails as any unknown tool does.
  - Flag on: the built-in is registered and wins over an external tool of the same name, as every built-in does. The `retain` of Task 3 still hides it at depth above 0 and under an allow-list, and a call that reaches the router there gets the "no store" refusal.
  - The MCP startup estimate keeps counting the default registry, so in the TUI it is one short, as it is for `apply_patch`. Accepted.
  - Registration and dispatch tell a flag-off `apply_patch` from the built-in; `alarm` does the same there, and `tool_invocation::tests::apply_patch_flag_off_dispatches_the_external_tool` is the model for the test.

**T8. No table keyed by the tool's name alone gains `alarm` (ruled 2026-12-02, on Task 3's second stop).** The event projector's `is_builtin_tool` (`crates/orca-runtime/src/runtime_event_projector.rs:528`) and the TUI's `tool_display_name` (`crates/orca-tui/src/ui.rs:3471`) see only the name, which is the same for the built-in and for an external tool, live and in a saved conversation. So neither changes: the projector keeps classing a call named `alarm` as a dynamic tool call, and the TUI shows the name as it is, `alarm`, lower case like `read`, `plan` and `tasks`. Both files leave Task 3. The same rule holds for any other table keyed by name alone that an implementer meets: if adding `alarm` would change what a host with the flag off shows or does for an external tool of that name, leave it out and list it in the report; stop only if leaving it out breaks the built-in where the flag is on.

**T9. A held alarm is delivered by nothing (ruled 2026-12-02, on Task 4's stop).** While the store's hold is set, `Limit` or `Interrupted`, no drain delivers an alarm: not the opening of a turn the thread wakes for finished agents, not a boundary of a running turn. That wake starts as today, with the agents' notices only, and the alarm stays pending and held. The store gains `pub fn deliverable(&self) -> Vec<Alarm>`: `due()` when no hold is set, else empty. Both drains use `deliverable()`; only the idle hook uses `due()`. The hold is cleared, with the count, at each place a person's words arrive (Task 4, item 4) before that turn starts, so the person's turn opens with what is due.

**T10. No alarm is delivered after the turn's last answer.** The completion path (`settle_children_before_return`) drains notices after the final response and asks for another request only for agents' results. An alarm delivered there would be acknowledged and never read. So alarms are delivered where shell completions are: at a turn's opening, and at a loop boundary that is followed by a request (`deliver_loop_notices(input, true)`). The completion path passes no store; the alarm stays due and the idle hook wakes for it when the turn has ended.

**T11. The notice stays in the model's history after a resume.** A resume drops an unpinned system message unless it is a delivered notice (`crates/orca-runtime/src/history.rs:383–392`, `is_delivered_notice` in `crates/orca-core/src/conversation.rs:137–158`). `<alarm id="` joins `DELIVERED_NOTICE_PREFIXES`, in Task 4. The classifier does not know the launch flag, and should not: a conversation with alarm notices opened by a host without alarms keeps them as content the model has already read, and nothing fires there. 0.5.25 to 0.5.30 drop the notices from the rebuilt history; accepted.

**T12. The saved history is the guarantee, not the send (ruled 2026-12-02, on Task 4's first implementation).** An alarm is acknowledged when its notice has been appended to the conversation's saved history at one of the two drains of T10, exactly as an agent's result is. From then the history carries the notice to the next model request, whichever turn makes it. A turn that ends between the drain and its request (a pre-model hook, a budget, an interrupt, a continuation) owes nothing more: the notice is read with the next request, and the alarm is not delivered or woken for again. The first implementation (`12baa703`) instead held the acknowledgement until the provider admitted the request, and for that added a commit hook to the provider's retry budget, a replacement of the whole transcript file on every delivery (with edits to compaction snapshots), and a second path for shell completions on every thread with a store. None of that is wanted: the transcript stays append-only, `orca-provider` learns nothing about notices, and shell completions are delivered where and when they were at `36153af0`. Delivery is Task 4's Behaviour 2 as written: a parameter `alarms: Option<&AlarmStore>` of `deliver_boundary_notices`, after children and before shell completions.

**T13. The hold's notification lives as long as the alarms watcher (ruled 2026-12-02, on Task 5's stop).** The alarms watcher shares the prompt-queue watcher's stop flag and sink, so it ends when a side conversation binds and starts again on return. There is no second observer. A watcher announces a change to `Limit` that it sees after its own first view; the first view after any bind is its baseline and is never announced. So a hold that begins while a side conversation is open is not announced, in the terminal or on the desktop: main fires nothing at all while it is detached, whatever the count, and the dock row states the hold when the person returns. An agent's view leaves main bound, so there the desktop notification is sent and the terminal one is not raised (Task 5).

---

### Task 2: The alarm store and its saved record

**Files:**
- Create: `crates/orca-runtime/src/alarms.rs`
- Modify: `crates/orca-runtime/src/lib.rs` (the `mod` line and a `pub use` of the types the TUI needs), `crates/orca-runtime/src/thread_store/types.rs:293` (new variant after `PromptQueueSnapshot`), `crates/orca-runtime/src/thread_store/writer.rs:124–141` (read and write), `:1542–1548` and `:1701–1707` (the two exhaustive matches)
- Test: in `alarms.rs` and in `writer.rs`'s test module

**Interfaces — produces (later tasks use these names exactly):**

```rust
pub const MAX_PENDING_ALARMS: usize = 20;
pub const MIN_ALARM_DELAY_MS: i64 = 60_000;
pub const MAX_ALARM_DELAY_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const MAX_UNATTENDED_ALARM_WAKES: u32 = 20;
pub const MAX_ALARM_NOTE_CHARS: usize = 500;
pub const ALARMS_RECORD_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alarm { pub id: String, pub note: String, pub set_at_ms: i64, pub due_at_ms: i64 }

/// The saved form. `ignorable` is always written as `true`: it is what makes
/// 0.5.25 to 0.5.30 skip the record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlarmsRecord { pub ignorable: bool, pub version: u32, pub next_id: u64, pub alarms: Vec<Alarm> }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlarmHold { Limit, Interrupted }

/// What the TUI is shown. `alarms` is ordered by `due_at_ms`, then by id number.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AlarmsView { pub alarms: Vec<Alarm>, pub hold: Option<AlarmHold>, pub read_only: bool }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlarmError { TooMany, TooSoon, TooFar, EmptyNote, NoteTooLong, UnknownId(String), NewerVersion, NotSaved(String) }

pub type AlarmClock = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;

impl AlarmStore {
    /// `path` is the session file; `None` keeps alarms in memory only.
    pub fn restore(path: Option<&std::path::Path>) -> std::sync::Arc<Self>;
    pub fn now_ms(&self) -> i64;
    pub fn set_clock(&self, clock: AlarmClock);
    pub fn set(&self, due_at_ms: i64, note: &str) -> Result<Alarm, AlarmError>;
    pub fn cancel(&self, id: &str) -> Result<Alarm, AlarmError>;
    pub fn list(&self) -> Vec<Alarm>;
    /// Alarms with `due_at_ms <= now_ms()`, in the view's order.
    pub fn due(&self) -> Vec<Alarm>;
    /// Remove an alarm whose notice is in the conversation.
    pub fn delivered(&self, id: &str) -> Result<(), AlarmError>;
    pub fn set_hold(&self, hold: Option<AlarmHold>);
    pub fn view(&self) -> AlarmsView;
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<AlarmsView>;
}

/// `in_minutes` or `at`, exactly one. `at` is `HH:MM` (the next such local
/// time) or `YYYY-MM-DD HH:MM`, in the time zone `tz`.
pub fn resolve_due<Tz: chrono::TimeZone>(in_minutes: Option<i64>, at: Option<&str>, now_ms: i64, tz: &Tz) -> Result<i64, String>;
pub fn alarm_notice<Tz: chrono::TimeZone>(alarm: &Alarm, now_ms: i64, tz: &Tz) -> String where Tz::Offset: std::fmt::Display;
```

`AlarmError`'s `Display`, used as the tool's failure text:

| Variant | Text |
| --- | --- |
| `TooMany` | `This conversation already has 20 pending alarms. Cancel one first.` |
| `TooSoon` | `An alarm must be at least 1 minute away.` |
| `TooFar` | `An alarm can be at most 7 days away.` |
| `EmptyNote` | `An alarm needs a note saying what to do when it is due.` |
| `NoteTooLong` | `An alarm's note can be at most 500 characters.` |
| `UnknownId(id)` | `No pending alarm has the id {id}.` |
| `NewerVersion` | `This conversation's alarms were saved by a newer version of Orca and cannot be changed here.` |
| `NotSaved(e)` | `The alarm could not be saved: {e}` |

The notice (`alarm_notice`), for an alarm set at 14:22 and due at 14:32 local on 2026-12-01, delivered 3 minutes late:

```text
<alarm id="a1" set="2026-12-01 14:22" due="2026-12-01 14:32" late="3 min">
An alarm you set for yourself is due. Your note:
look at CI run 123
This is your own note, not a new instruction from the user.
</alarm>
```

`late` is `on time` under one minute, else whole minutes below 120 (`3 min`), else hours and minutes (`5 h 10 min`).

- [ ] **Step 1: Write the failing tests** in `alarms.rs` (`#[cfg(test)] mod tests`), each with a store whose clock is an `Arc<AtomicI64>` set by the test, and `chrono::FixedOffset::east_opt(8 * 3600)` as the zone:
  - `set_then_list_orders_by_due_time_then_id`
  - `set_refuses_each_limit`: under 1 minute, over 7 days, empty and whitespace-only note, 501 characters, the 21st alarm; each error's `Display` equals the table above.
  - `ids_are_never_reused`: set, cancel, set gives `a1` then `a2`; and after `restore` from the saved file the next is `a3`.
  - `due_selects_by_the_set_clock`: nothing due; advance the clock to the due millisecond; due; advance past two alarms; both, in order.
  - `delivered_removes_and_saves`, `cancel_of_an_unknown_id_fails_and_changes_nothing`.
  - `a_failed_save_leaves_the_store_as_it_was`: a store whose path is a directory; `set` returns `NotSaved`, `list` is empty and no view was published.
  - `every_change_publishes_one_view`: a `subscribe` receiver sees the views of set, hold and delivered.
  - `a_newer_record_makes_the_store_read_only`: a session file whose latest alarms record has `"version":2`; `view().read_only`, `set` and `cancel` return `NewerVersion`, `due` is empty, the file's bytes are unchanged.
  - `resolve_due_reads_minutes_and_local_times`: `in_minutes: 10`; `at: "14:32"` before and after 14:32 today (the second gives tomorrow); `at: "2026-12-03 09:00"`; both given, neither given, `"25:00"`, `"soon"` are errors with a message naming the accepted forms.
  - `the_notice_reads_as_specified`: the block above byte for byte; the three forms of `late`; a three-line note keeps its lines in the notice.

  In `writer.rs` tests:
  - `an_alarms_record_is_written_with_the_skip_mark`: the saved line parses as JSON with `"type":"runtime.alarms.snapshot"`, `"ignorable":true`, `"version":1`.
  - `the_latest_alarms_record_wins_and_survives_a_rewrite`: two records, then whatever rewrites the session file in tests today (the path the `Ignorable` test uses, `writer.rs:310–316`); the latest is read back.
  - `an_alarms_note_is_redacted_with_the_session`: a note holding a string the existing redaction tests use; after `redact_session_record` the note is redacted as a plan's step text is.

- [ ] **Step 2: Run them and see them fail** (`cargo test -p orca-runtime --lib -j 4 alarms:: -- --test-threads 2`): they do not compile, because `alarms` does not exist.

- [ ] **Step 3: Implement.**
  - `SessionRecord::AlarmsSnapshot(crate::alarms::AlarmsRecord)` with `#[serde(rename = "runtime.alarms.snapshot")]`.
  - `read_alarms_snapshot(path) -> io::Result<Option<AlarmsRecord>>` (latest wins, as `read_prompt_queue_snapshot`) and `write_alarms_snapshot(path, &AlarmsRecord) -> io::Result<()>` through `write_durable_record`.
  - The redaction arm applies `redact_string_in_place` to each note. The other exhaustive match treats the record as the queue's snapshot is treated there.
  - `AlarmStore`: a `Mutex` over `{ next_id, alarms, hold, read_only }`, a `Mutex<AlarmClock>` defaulting to `chrono::Utc::now().timestamp_millis()`, the path, and a `watch::Sender<AlarmsView>`. A change is made on a copy, saved, then installed and published; the lock is held across the three so two callers cannot interleave.
  - `restore` logs a read error with `eprintln!("orca: failed to restore alarms: {error}")` and starts empty, as the queue's restore does.

- [ ] **Step 4: Run the tests and see them pass.** Then the whole crate's lib tests once.

- [ ] **Step 5: Commit** — `feat(runtime): an alarm store saved with the conversation`

---

### Task 3: The `alarm` tool

**Files:**
- Modify: `crates/orca-core/src/tool_types.rs` (`ToolName` and its five tables, `:97–411`; `ToolCapability::Alarm` beside `PlanUpdate`, `:444–463` and the match at `:518`), `crates/orca-core/src/config/mod.rs` (a struct `AlarmsConfig { #[serde(skip)] pub interactive: bool }` on the run config, after the pattern of `computer_use.interactive`, `:27–36`), `crates/orca-tools/src/registry.rs` (registration under a session flag as `apply_patch` has, `:532–541`, `:557`, `:782`, amendment T7; `BuiltinExecutor::Alarm`; the runtime-only fallback, `:2268–2337`), every caller of `tool_registry_for_session` (each passes `config.alarms.interactive`), `crates/orca-runtime/src/runtime_special.rs:48–130`, `crates/orca-runtime/src/tool_router.rs` (a new arm), `crates/orca-runtime/src/tool_invocation.rs:212–226` (visibility), `crates/orca-runtime/src/command/launch.rs:75–82` (set the flag in `prepare_interactive` only), `crates/orca-runtime/src/runtime_host.rs:2580`, `:2629`, `:2649` (clear it where `computer_use.interactive` is cleared) (not the event projector and not the TUI's display names: amendment T8)

**Interfaces:**
- Consumes: Task 2's `AlarmStore`, `resolve_due`, `AlarmError`.
- Produces: `ToolName::Alarm` (`"alarm"`), `RuntimeSpecialToolDispatch::Alarm`, `config.alarms.interactive`, and the rule that the store is found with `thread_store.get::<std::sync::Arc<crate::alarms::AlarmStore>>()` (Task 4 inserts it).

The tool's definition, exactly:

- name `alarm`; capabilities `[ToolCapability::Alarm]` (it maps to `ActionKind::Read`, so every mode allows it without asking, plan mode included); `ToolExposure::Direct`; `RendererHint::State`; `concurrent_safe: false` (research A6: a concurrent-safe read-only tool is batched past the runtime handler).
- description:

  ```text
  Set an alarm that wakes you in this conversation later, with a note you write to yourself. Use it instead of waiting or polling when something will be worth another look after a while: a CI run, a deploy, a long job. When the alarm is due you get the note back, even if the conversation was compacted in between, so the note must say what to do then. Alarms fire only while this conversation is open in the terminal UI; one that came due while it was closed fires when it is resumed. action "set" needs note and exactly one of in_minutes (1 to 10080) or at ("HH:MM" local time, or "YYYY-MM-DD HH:MM"). action "cancel" needs id. action "list" shows what is pending. At most 20 pending alarms.
  ```

- schema: `action` (string, enum `set`, `cancel`, `list`, required); `note` (string); `in_minutes` (integer); `at` (string); `id` (string); `additionalProperties: false`.

Results (the completed tool result's text):

| Call | Text |
| --- | --- |
| set | `Alarm a1 set for 2026-12-01 14:32 (in 10 min). 1 pending.` |
| cancel | `Alarm a1 cancelled. 0 pending.` |
| list, some | one line per alarm, `a1 · due 2026-12-01 14:32 (in 10 min) · look at CI run 123`, in the view's order |
| list, none | `No alarms are pending.` |
| no store | failed: `Alarms are available only in the main conversation of the terminal UI.` |
| a bad argument | failed: the message of `resolve_due` or of `AlarmError` |

- [ ] **Step 1: Write the failing tests.**
  - `crates/orca-tools/src/registry.rs`: the two tool-name list tests pass unchanged (the default registry has no `alarm`); a new test that a registry built with the flag holds `alarm`, and one built without it does not.
  - `alarm_flag_off_dispatches_the_external_tool`, after `apply_patch_flag_off_dispatches_the_external_tool`: with the flag off an external tool named `alarm` is offered and runs; with the flag on the built-in is the one offered.
  - `crates/orca-runtime/src/mcp_startup.rs`: its tests pass unchanged.
  - `crates/orca-runtime/src/tool_invocation.rs` tests, beside the `computer` visibility tests:
    - `alarm_is_offered_only_to_the_tui_main_conversation`: with `config.alarms.interactive = true`, depth 0 and no allow-list, the definitions hold `alarm`; with the flag false, or depth 1, or an allow-list that names `alarm`, they do not.
    - The four prefix-digest tests pass unchanged (default config has the flag off).
  - `crates/orca-runtime/src/command/launch.rs` tests: `prepare_interactive` sets `alarms.interactive`; `prepare_daemon` does not.
  - `crates/orca-runtime/src/tool_router.rs` tests (or the module where `TaskStop`'s arm is tested): with a store in the thread's extension store, `set` then `list` then `cancel` give the texts of the table (clock set, zone fixed through a test seam of your choosing that production does not expose); `set` with both times, with neither, with a note of 501 characters fail with the specified text and leave the store empty; without a store, the refusal.
  - `crates/orca-approval` or the runtime's approval tests: `alarm` resolves to allowed in `plan`, `suggest`, `auto-edit` and `full-auto` with no rule, and a user deny rule for `alarm` still denies.

- [ ] **Step 2: Run them and see them fail** for the reason that the tool does not exist.

- [ ] **Step 3: Implement.** Registration is by the session's flag (amendment T7). Visibility is one more `retain` beside the `computer` one: keep `alarm` only when `config.alarms.interactive && subagent_depth == 0 && tool_policy.allowed_tools().is_none()`. The router arm reads the store from the thread's extension store as the `TaskStop` arm reads the terminal service, refuses when `turn_context.task_id` is set or no store is there, and otherwise calls the store. Local times use `chrono::Local`.

- [ ] **Step 4: Run the tests and see them pass**; then `cargo test -p orca-tools -j 4 -- --test-threads 2`, the runtime lib, and the validators loop. If a frozen tool-count or prefix fixture fails, stop and report its name: the flag is meant to keep every default fixture unchanged.

- [ ] **Step 5: Commit** — `feat(runtime): an alarm tool for the terminal UI's main conversation`

---

### Task 4: Firing

**Files:**
- Modify: `crates/orca-core/src/conversation.rs:137` (the notice prefix, amendment T11), `crates/orca-runtime/src/alarms.rs` (`deliverable`, amendment T9), `crates/orca-runtime/src/runtime_turn_loop.rs:497–572` (`deliver_loop_notices`, `deliver_boundary_notices`), `crates/orca-runtime/src/controller.rs:2377–2401` (`drain_turn_start_notices`), `crates/orca-runtime/src/runtime_host.rs` (handle: `:3403` and `:4351`; actor fields `:13032`; `RuntimeStartedTurn` `:13190`; `ThreadActor::new` `:17814`; the loop top `:19050–19056`; a new hook after `try_wake_for_finished_child_results` `:18088`; the resets named below), `crates/orca-runtime/src/runtime_actor/thread_actor_operation.rs:4190` (the wake's reason on the follow)
- Test: `crates/orca-runtime/tests/runtime_host.rs` beside `a_finished_background_agent_wakes_the_idle_main_thread` (`:2214`), and unit tests in `runtime_turn_loop.rs`

**Interfaces:**
- Consumes: Task 2's store and `alarm_notice`, Task 3's flag.
- Produces:
  - `pub const ALARM_WAKE_PROMPT: &str = "[At least one alarm you set is due; each note is in an alarm notice above. First say in one line which alarm fired, then do what its note says, and act on any task notifications above, or tell the user why not.]";`
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum RuntimeWake { ChildResults, Alarm }`, carried as `QueueSurfaceFollow.wake: Option<RuntimeWake>` (a queued message's turn has `None`, unless its text is one of the two prompts).
  - `pub fn runtime_wake_for_prompt(text: &str) -> Option<RuntimeWake>`: `ChildResults` for `CHILD_RESULTS_WAKE_PROMPT`, `Alarm` for `ALARM_WAKE_PROMPT`.
  - `RuntimeThreadHandle::subscribe_alarms(&self) -> Option<tokio::sync::watch::Receiver<AlarmsView>>` and `RuntimeThreadHandle::alarms(&self) -> Option<Arc<AlarmStore>>` (`None` where no store exists).
  - `RuntimeThreadHandle::alarm_control(&self, AlarmControl) -> Result<AlarmsView, AlarmError>` with `pub enum AlarmControl { Cancel { id: String }, Continue }`.

Behaviour:

1. **The store exists** only when `config.alarms.interactive` is set and the thread is a main thread (`parent_thread_id` is `None`). `ThreadActor::new` restores it from the session file beside the queue and inserts the `Arc` into the thread's extension store. Elsewhere there is none and every step below is skipped.
2. **Delivery** is in `deliver_boundary_notices`, after children and before shell completions, through a new parameter `alarms: Option<&AlarmStore>`. Both callers pass the store only when `turn_context.task_id` is `None`, and `deliver_loop_notices` only when it is called with `include_shell` (amendment T10: the completion path passes none). For each alarm of `store.deliverable()` (amendment T9: empty while a hold is set): `append(alarm_notice(..))`, then `store.delivered(id)`. An append error returns as it does for children and leaves that alarm and the later ones due. The function's `bool` stays "children were delivered".
3. **The idle hook** `try_wake_for_due_alarms` runs before `try_wake_for_finished_child_results`. Its gates are that hook's gates (`:18091–18117`) with its own `last_alarm_wake: Option<Instant>` backoff of 2 s (the backoff is about spinning, not about due times, so `Instant` is right there) and its own guard `last_alarm_wake_due: Vec<String>` of due ids (spec A5). Then:
   - nothing due → `store.set_hold(None)` if a hold was shown, return;
   - the queue is paused → `set_hold(Some(AlarmHold::Interrupted))`, return;
   - `unattended_alarm_wakes >= MAX_UNATTENDED_ALARM_WAKES` → `set_hold(Some(AlarmHold::Limit))`, return;
   - otherwise clear the hold, add one to `unattended_alarm_wakes`, and start the turn as the other hook does, with `ALARM_WAKE_PROMPT`. Its failure messages say `a due alarm could not wake the thread`.
4. **The count** `unattended_alarm_wakes: u32` is an actor field, not saved. It is set to 0, the due-set guard cleared and the hold cleared (`set_hold(None)`, amendment T9), where a person's words arrive (research A8), before that turn starts: a typed turn (`thread_actor_operation.rs:4358–4360`, the existing test `TuiUser && runtime_started.is_none()`), a queued prompt added or dispatched (`runtime_host.rs:17920`, `:18417`), a steer (`:22596–22615`), and `AlarmControl::Continue`.
5. **`AlarmControl::Cancel`** cancels through the store. Both controls are handled idle, while a turn runs, and refuse on a closed thread, as `ThreadCommand::PromptQueue` is (`:20325`, `:21480`, `:19820`). If the store needs no actor state for `Cancel`, call it on the handle directly and send only `Continue` to the actor; say which you did.
6. **The wake's reason** reaches the follow from the prompt (amendment T2): where `start_runtime_turn_on_surface_with_output` builds the `QueueSurfaceFollow` (`thread_actor_operation.rs:4190`) it sets `wake: runtime_wake_for_prompt(prompt)`. `RuntimeStartedTurn` gains no field. No item is added for the note (amendment T1).

- [ ] **Step 1: Write the failing tests.** Host tests use `start_scripted_thread` (`tests/runtime_host.rs:775–788`) with `config.alarms.interactive = true`, `attach_interactive_surface` (`:2206`), and a clock set through `handle.alarms().unwrap().set_clock(..)`:
  - `a_due_alarm_wakes_the_idle_main_thread`: set an alarm 10 minutes ahead through the store; nothing starts over six actor passes; advance the clock; one turn starts; the model's request holds, in order, the notice of Task 2 and `ALARM_WAKE_PROMPT` as the last user message; the store is empty; the saved record's latest snapshot has no alarms.
  - `an_alarm_due_during_a_turn_is_delivered_at_its_next_boundary`: a scripted turn with two tool rounds; the clock advances between them; the second request holds the notice; no second turn starts.
  - `alarms_and_finished_agents_share_one_turn`: one owed child result and one due alarm; one turn; both notices; the prompt is `ALARM_WAKE_PROMPT`; the child hook does not start another.
  - `several_due_alarms_arrive_in_due_order_in_one_turn`.
  - `an_alarm_waits_for_each_gate`: one case each for a queued prompt, a paused queue (the view's `hold` is `Interrupted`), a goal that blocks, no surface attached, and a pending approval; in each, advancing the clock starts nothing, and clearing the gate starts exactly one turn.
  - `the_twenty_first_unattended_wake_is_held`: twenty wakes each of whose scripted turns sets the next alarm; the twenty-first is not started and the view's `hold` is `Limit`; `AlarmControl::Continue` starts it; and separately a person's turn resets the count.
  - `a_wake_that_cannot_start_is_not_retried_for_the_same_alarms`: make the start fail (the way the child wake's failure is tested, or by detaching the surface's observer); over 3 s of real time at most one attempt is logged; a second due alarm allows one more.
  - `overdue_alarms_fire_once_a_surface_attaches_after_resume`: save two alarms, shut the host down, advance the clock by a day, resume in a second host; nothing starts until the surface attaches; then one turn with both notices, each `late` by the right amount.
  - `no_store_means_no_alarms`: with the flag off, a session file that holds a saved alarms record with a due alarm is resumed; no turn starts, `handle.alarms()` is `None`, a turn's request holds no notice, and the file's alarms record is untouched after a turn.
  - `an_agents_thread_has_no_alarms`: a kept agent of a parent with the flag on; `alarms()` on the child's handle is `None`; a due alarm of the parent is delivered to the parent only.
  - `a_fork_starts_with_no_alarms_and_a_rewind_keeps_them` (spec A11).
  - `the_follow_names_the_wakes_reason`: the `QueueSurfaceFollow` sent for an alarm wake has `wake == Some(RuntimeWake::Alarm)`, for a child-results wake `Some(ChildResults)`, for a queued message `None`; and the surface's items after an alarm wake hold the wake's user item and no system item.
  - Unit, in `runtime_turn_loop.rs`: `a_failed_append_leaves_the_alarm_due`.
  - `a_held_alarm_is_not_delivered_by_a_wake_for_finished_agents` (T9): at the limit, with one due alarm and one owed result, the wake's request holds the agents' notice and `CHILD_RESULTS_WAKE_PROMPT` and no alarm notice; the alarm is still pending and the view's hold is `Limit`; then a person's turn opens with the alarm's notice and the hold is gone. And the same for a boundary of a running turn under a hold.
  - `an_alarm_due_during_the_last_answer_wakes_after_the_turn` (T10): the clock passes the due time while the scripted turn's final response is produced; that turn makes no further request and its conversation holds no alarm notice; when it has ended one wake starts with the notice.
  - `an_alarm_notice_stays_in_the_models_history_after_a_resume` (T11): after a wake, shut the host down and resume in a second host; the next request's messages hold the notice at its place. In `orca-core`, the classifier's own test gains the alarm prefix.

- [ ] **Step 2: Run them and see them fail.**

- [ ] **Step 3: Implement** in the order of "Behaviour". Keep `try_wake_for_due_alarms` beside the child hook and share its gate checks through one private function that both call, so the two cannot drift.

- [ ] **Step 4: Run** the new tests, then `cargo test -p orca-runtime -j 4 --no-fail-fast -- --test-threads 2` (the whole crate), the validators loop, fmt and the clippy count. The report lists every `ThreadCommand` or surface type that gained a variant or field and the manifest lines changed for it.

- [ ] **Step 5: Commit** — `feat(runtime): a due alarm wakes its conversation or reaches the running turn`

---

### Task 5: The TUI knows the alarms

References are at `76948295` (research-2 B3–B5, B8).

**Files:**
- Modify: `crates/orca-tui/src/protocol.rs` — `TuiEvent::AlarmsUpdated(Option<AlarmsView>)` beside `PromptQueueUpdated` (`:461`); `RuntimeTurnStarted { turn_id, wake: Option<RuntimeWake> }` (`:624–629`).
- Modify: `crates/orca-tui/src/hosted_session.rs` — `start_alarms_watcher` beside `start_prompt_queue_watcher` (`:392–437`); in `announce_runtime_ready` (`:439–512`) the first view beside `:462–464` and the watcher beside `:465–477`, under the same stop flag and sink; `runtime_event_to_tui` (`:284–300`; its `wake` is `runtime_wake_for_prompt` of the payload's `prompt`, `None` when the key is absent); the equality in `attach_history_images` (`:791–795`); the `Message::User` arm of `chat_messages_from_history` (`:875–892`).
- Modify: `crates/orca-tui/src/surface_client.rs:3277–3297` (the follow's rewrap takes `wake` from the `QueueSurfaceFollow`).
- Modify: `crates/orca-tui/src/surface_projection.rs:961–965` (the wake check: `runtime_wake_for_prompt` gives the row's text).
- Modify: `crates/orca-tui/src/state_reducer.rs` — the `RuntimeTurnStarted` arm (`:512–532`), a new `AlarmsUpdated` arm beside `PromptQueueUpdated` (`:537–552`), `ALARM_WAKE_NOTE` beside `CHILD_RESULTS_WAKE_NOTE` (`:60–61`).
- Modify: `crates/orca-tui/src/types.rs` — the field on `AppState`; its reset in `reset_view_projection` beside the queue (`:1575–1577`), by assignment.
- Modify: `crates/orca-tui/src/hosted_child.rs:1519–1522` (`project_returned_main_with_label`: send the alarm view again beside the queue).
- Modify: `crates/orca-tui/src/ui.rs` — a pure row function beside `background_task_activity_rows` (`:5083–5286`), called in `activity_rows` (`:4856–4892`) between `:4875` and `:4877`.
- Modify: `crates/orca-tui/src/runtime_event_actions.rs:98–125`.
- Modify, tests only: every struct-literal `RuntimeTurnStarted` (research-2 B4 lists them).
- Modify only if a call of a listed method name is added: `scripts/validate-runtime-surface-contract.mjs` (`BASELINE_HARMLESS_SAME_NAME_METHOD_SITES`, `:1247–1498`). Prefer resetting state by assignment so that no row is needed.

**Interfaces:**
- Consumes: `subscribe_alarms`, `RuntimeWake`, `runtime_wake_for_prompt`, `AlarmsView`, `AlarmHold`.
- Produces: `AppState::alarms: Option<AlarmsView>` (`None` when the conversation on screen has no store: an agent's view, a side conversation, an attached daemon session); `pub(crate) const ALARM_WAKE_NOTE: &str = "Alarm due";`.

What a person sees:

- **The wake.** Live and rebuilt, an alarm wake shows one system row, `Alarm due` (`ALARM_WAKE_NOTE`), where a child-results wake shows today's line. The wake's prompt itself is never shown as a message from the person. The alarm's note is not shown by the TUI; the agent's reply names it (amendment T1). An alarm delivered into a running turn shows no row.
- **The third path.** The transcript replay (`chat_messages_from_history`), used by the console's preview of another conversation and by a resume whose snapshot has no items, shows an alarm wake as the line `Alarm due` and a child-results wake as today's `CHILD_RESULTS_WAKE_NOTE` line. Neither is shown as a message from the person (today the child-results wake is: this fixes it). The three paths show the same row.
- **The dock.** One row when any alarm is pending in the main conversation, in the activity area above the background-task rows:
  - `◷ 14:32 · look at CI run 123` for one; `◷ 14:32 · look at CI run 123 · 2 more` for three;
  - the time is `HH:MM` when due within 24 hours of now, else `Dec 3 09:00`;
  - with `hold == Some(Limit)`: `◷ 3 alarms held after 20 wakes without you · /schedule to continue`;
  - with `hold == Some(Interrupted)`: `◷ 1 alarm waiting for your next message`;
  - the row function cuts the note itself to the width it is given, with `…` (nothing after it truncates). With the console on that width is the centre column: 68 at 140 columns, 72 at 100.
  - The row is drawn only in the main conversation's view. It is not drawn in an agent's or a side conversation, nor, with the console on, while a page is open in the centre, while another conversation is previewed from Threads, or while Details covers the centre. What is on screen does not change when alarms fire, except that a side conversation detaches main, so due alarms wait until the person returns.
- **Notification.** When `hold` changes to `Some(Limit)`: the terminal notification (if on and the terminal is not in front; raised only when the change reaches the view on screen) and the desktop notification (if on; sent from the watcher thread while it lives, amendment T13: in main's view and in an agent's, not during a side conversation) with the title `Orca` and the text `Alarms are held after 20 wakes without you.`

- [ ] **Step 1: Write the failing tests.**
  - Reducer: `an_alarm_wake_is_labelled_by_its_reason_live` (a `RuntimeTurnStarted` with `wake: Some(Alarm)` shows `Alarm due` and not `Background agents finished`; with `Some(ChildResults)`, or `None` and no queued message, today's line; with a queued message for the turn, that message whatever `wake` is).
  - Projection: `a_rebuilt_alarm_wake_shows_the_same_row_as_the_live_one` (the wake's user item through the snapshot path gives the same row as the live test, compared as rendered text).
  - Raw path: `a_raw_turn_start_names_the_wakes_reason` (`runtime_event_to_tui` on a `TurnStarted` whose payload's `prompt` is each wake prompt, another text, and absent).
  - Replay: `a_previewed_conversation_does_not_show_a_wake_as_the_persons_message` (through `HistoryReplay`, for both wake prompts).
  - State: `alarms_updated_replaces_the_alarm_state`; `the_first_alarm_view_arrives_on_attach` (beside the queue watcher's test); `the_alarm_view_is_sent_again_on_return_to_main`; `a_conversation_without_a_store_clears_the_alarm_state`.
  - UI: `the_dock_shows_the_nearest_alarm_and_a_count`, `the_dock_says_when_alarms_are_held_or_waiting`, at widths 40 and 100; `the_dock_row_fits_the_console_centre` (widths 68 and 72); `an_agents_view_shows_no_alarm_row`.
  - `a_hold_at_the_limit_notifies_once` (a change to `Limit` after the watcher's first view notifies once; a second view with the same hold does not).
  - `a_hold_already_set_when_the_watcher_starts_is_not_announced` (T13: the first view is the baseline).
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.** Replace the equality checks on `CHILD_RESULTS_WAKE_PROMPT` with `runtime_wake_for_prompt`.
- [ ] **Step 4: Run** the TUI lib, the PTY suite, validators, fmt, clippy. A golden that changes is listed in the report with the reason; none is expected to (no alarm exists in any golden's state).
- [ ] **Step 5: Commit** — `feat(tui): alarms in the dock and in the conversation`

---

### Task 6: `/schedule`

References are at `76948295` (research-2 B1, B2, B7).

**Files:**
- Create: `crates/orca-tui/src/surfaces/schedule.rs` (the shape of `surfaces/skills.rs`; live state read in `view` as `goals_workflows::goal_view` does, `:155–207`; the confirm as `goals_workflows.rs:356–361`).
- Modify: `crates/orca-tui/src/command_surface.rs` — `SurfaceKind::Schedule` (`:9–18`), `ALL: [Self; 9]` (`:22–31`), title `Schedule` (`:33–44`), `SurfaceData::Schedule` (`:93–104`).
- Modify: `crates/orca-tui/src/surfaces/mod.rs` — the `mod` line (`:1–8`) and the three matches (`:21–32`, `:44–62`, `:138–149`).
- Modify: `crates/orca-tui/src/commands/mod.rs` — `SlashCommand::Schedule` (`:2–49`), `parse_static` (`:164–243`, beside `"tasks"` at `:218`), `all_commands()` (`:245–276`) with `("/schedule", "Show alarms set in this conversation")`, `command_group` (`:293`, group `Tasks`).
- Modify: `crates/orca-tui/src/slash_command_actions.rs` — an arm in `dispatch_slash_command` beside `SkillList` (`:430`).
- Modify: `crates/orca-tui/src/protocol.rs` — `UserAction::AlarmControl(AlarmControl)` in `pub enum UserAction` (`:959–1151`).
- Modify: `crates/orca-tui/src/action_dispatcher.rs` — the fast path beside `:481–520`, and `reject_action`'s list (`:965–985`).
- Modify: `crates/orca-tui/src/hosted_controller.rs` — the controller-loop arm beside `:758–786`, and `restricted_command` (`:1276–1319`): in a side conversation the controller's thread is the side thread, which has no store, so `AlarmControl` is refused there.
- Modify: `crates/orca-tui/src/state_reducer.rs` — in the `AlarmsUpdated` arm, clamp the open Schedule surface's selection.
- Modify: `docs/superpowers/specs/2026-07-21-runtime-owned-typed-surface-private-contract.manifest.json` — `current_tui_user_actions` (`:229` on), a `tui_actions` row (copy `PromptQueueControl`'s, `:4393–4414`), the sentence at `:7982`.
- Modify: `scripts/validate-runtime-surface-contract.mjs:1953–1957` (58 → 59).
- Modify: `docs/superpowers/specs/2026-07-21-runtime-owned-typed-surface-private-contract.digest.json` (the manifest's SHA-256; the other two rows do not change).
- Create: goldens `crates/orca-tui/src/golden/surface-schedule-{80,120,160}x{24,34}.txt` and `console-page-schedule-160x40.txt` (`ORCA_UPDATE_GOLDEN=1 cargo test -p orca-tui --lib -j 4 golden_ -- --test-threads=1`).
- Test: appended to the tests of `tests/tui_pty_contract.rs` (the file ends with helpers; the console's own PTY tests are near `:3776–3980`).

New TUI code is checked against two baseline tables in the surface validator: `.send(UserAction…)` sites per function, and calls of methods named `clear`, `insert`, `stop`, `pause`, `resume`, `complete` and others. Send only through `SurfaceOutcome::Dispatch` and `ConfirmRequest`, and reset state by assignment, so that no new row is needed; if one is, the report names it.

What a person sees:

`/schedule` opens "Schedule". With the console off it is a panel at the bottom of the conversation, with the dock still above it. With the console on it is a page that takes the centre column, and the selected alarm's full note is shown in Details (at 100–139 columns, Space shows it). It can be opened while a turn runs.

A list, nearest first, one row per alarm: `a1 · 14:32 (in 10 min) · look at CI run 123`. Typing filters the list by note or id. Empty: `No alarms are pending. The agent sets one with its alarm tool.`

Keys: Up/Down move. `Ctrl+D` opens the confirmation `Cancel alarm a1?` with the note under it and the button `Cancel alarm`; Enter confirms, Esc keeps the alarm. When `hold == Some(Limit)` the title line also reads `Held after 20 wakes without you` and the hints include `Enter to continue`; Enter sends `AlarmControl::Continue`. With no hold, Enter does nothing. Esc closes. `Ctrl+O` moves the panel into the console and back.

Where the conversation on screen has no alarms support (`AppState::alarms` is `None`) the list is empty and reads `Alarms are available only in the main conversation of the terminal UI.` With a record from a newer version it reads `This conversation's alarms were saved by a newer version of Orca.` The list updates while open; if the selected alarm fires or is cancelled, the selection moves to the last row.

- [ ] **Step 1: Write the failing tests:**
  - the surface's view for none, one, three with a hold, no store, and read-only (goldens for the panel and the console page);
  - `Ctrl+D` then Enter dispatches `AlarmControl(Cancel { id })` for the highlighted row; `Ctrl+D` then Esc dispatches nothing; a plain `d` is typed into the search and dispatches nothing;
  - Enter under a hold dispatches `Continue`; Enter with no hold dispatches nothing;
  - `/schedule` parses and is in the menu under `Tasks`; `surface_shortcuts_avoid_reserved_keys_and_each_other` passes with the new kind in `ALL`;
  - the dispatcher routes the action to `alarm_control`, and a side conversation refuses it;
  - a PTY test `tui_schedule_lists_and_cancels_an_alarm` (the mock provider's scripted turn calls `alarm` set; the dock row appears; `/schedule` lists it; `Ctrl+D`, Enter; the row and the dock row are gone), and the same list as a console page at a console size (the helper `resize_console_wide`, near `:3779`).
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the TUI lib, the PTY suite, all validators (count, manifest row and digest updated), fmt, clippy. Existing goldens do not change; if `surface-help-commands.txt` or a menu test (`app_integration_tests.rs:8657`, `:8714`) changes because a command joined the catalog, the report shows the difference.
- [ ] **Step 5: Commit** — `feat(tui): /schedule lists and cancels alarms`

---

### Task 7: Resume and leaving

References are at `76948295` (research-2 B6).

**Files:**
- Modify: `crates/orca-tui/src/hosted_session_lifecycle.rs` — `handle_hosted_session_action` (`:428` on): read the old conversation's pending count before `start_new_hosted_session` (`:442`), `start_forked_hosted_session` (`:469`) and `switch_saved_hosted_session` (`:542`, `:579`), because every switch shuts the old thread down (`install_hosted_session`, `:277`, `:288–290`); send the line with `TuiEvent::Notice` after `NewSessionStarted` (`:463`) and after `emit_typed_history_snapshot` (`:491–497`, `:564–566`, `:600–604`), because `HistoryLoaded` replaces the rows. The order of `announce_runtime_ready` and `emit_typed_history_snapshot` at `:562–566` (and `:486–497`, `:599–604`) per Task 1's probe 3.
- Modify: `crates/orca-tui/src/exit_policy.rs` — a count on `TuiExit` (`:8–15`) and the line's text beside `exit_resume_hint` (`:18–20`).
- Modify: `crates/orca-tui/src/app.rs` — fill the count where `TuiExit` is built (`:403–411`), print the line after the hint (`:149–153`).
- Test: `tests/tui_pty_contract.rs` (appended to the tests), unit tests beside `exit_resume_hint`.

What a person sees:

- **Quit** with alarms pending: after the resume hint, `1 alarm pauses until this conversation is resumed.` (`2 alarms pause …`). Held and read-only alarms are counted like the others.
- **Leaving a conversation for another** — `/new`, `/fork`, `/resume`, and with the console on Enter on `+ New thread` or on a saved conversation in Threads (the same actions) — with alarms pending in the one being left: one system row in the new view, `1 alarm of the previous conversation pauses until it is resumed.` After `/new` it is under `Started a new conversation.`; after a resume or a fork it is under the loaded history and its `Resumed saved conversation.` line. The conversation left is shut down, so nothing of it fires until it is resumed. Pending alarms do not block leaving.
- **Coming back** (launch with the conversation, `/resume`, or Enter on it in Threads): the history first, then `Resumed saved conversation.` where that line is shown, then one `Alarm due` row for what is overdue (amendment T3). Previewing a conversation in Threads does not resume it and fires nothing.
- **Side conversation.** While one is open, main is detached and its due alarms wait; they fire on return. No line is shown for this.

- [ ] **Step 1: Write the failing tests:** unit tests for the two lines, singular and plural, and none when nothing is pending; PTY `tui_resume_delivers_an_overdue_alarm_after_the_history` (the alarm's due time is put in the past by writing the session's alarms record before the resume; `Alarm due` appears once and below the last history line) for `--resume <id>` at launch and for `/resume` inside the TUI; PTY `tui_leaving_a_conversation_says_its_alarms_pause` for `/new`, for `/fork`, and through Threads at a console size (`Ctrl+T`, select, Enter).
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.** In the `/resume` branch (`hosted_session_lifecycle.rs:548–566`) call `announce_runtime_ready` after `emit_typed_history_snapshot` (amendment T3); leave the fork branches.
- [ ] **Step 4: Run** the TUI lib, the PTY suite, validators, fmt, clippy.
- [ ] **Step 5: Commit** — `feat(tui): overdue alarms on resume, and a line on leaving`

---

### Task 8: What a person is told, and the terminal

**Files:**
- Modify: `README.md` and `docs/` where background agents and the tasks dock are described (one short section, "Alarms"); `CHANGELOG.md` under the unreleased heading; the spec's "Stages" (mark stage 1 done, with a run record).

- [ ] **Step 1: Documentation** says: what an alarm is and that the agent sets it; that alarms fire only while the conversation is open in the TUI and fire on resume when overdue; the dock row and `/schedule`; the limits (20 pending, 1 minute to 7 days, held after 20 wakes without a message from you); that Esc makes due alarms wait for your next message; that notifications follow the existing settings; that `orca exec`, the app server, ACP and the daemon have no alarms; that 0.5.25 to 0.5.30 open such a conversation and ignore its alarms, and older versions refuse it as newer.
- [ ] **Step 2: Commit** — `docs: alarms`
- [ ] **Step 3: The controller's real-terminal run** (real key copied into a throwaway `ORCA_HOME`, pty + pyte as in memory `feedback_verify_tui_in_real_terminal.md`), recorded in the spec's run record:
  1. Ask the agent to check something in 1 minute; see the tool call, the dock row, the wake a minute later as `Alarm due`, and the agent's reply, whose first line says which alarm fired.
  2. Set one for 2 minutes, quit, see the quit line, wait 3 minutes, resume: history, then `Alarm due`, then the reply (the notice the agent got says how late).
  3. Esc during a turn with an alarm about to be due: the dock says it waits; a message releases it.
  4. `/schedule`: list, cancel.
  5. Plan mode: the agent can set an alarm; the wake's turn stays in plan mode.
  6. A kept agent running when an alarm comes due: the notice reaches main only.
  7. The same conversation opened with the released 0.5.30 binary: it opens, shows no alarms, and after a turn there the alarm is still pending when the new build resumes it.
  8. Cache: the prefix-hit figures of a wake turn against the turn before it.

## After the real-terminal run (2026-12-02): three fixes

The run of Task 8 passed and left three things a person meets (the spec's run record, items 1, 5 and 6). The user asked for all three to be fixed before the merge. Rulings T14 to T16 are the controller's; Tasks 9 to 11 carry them out, one commit each.

**T14. A due alarm ends the waits a typed message ends.** In the main conversation's turn two waits already end when a message is pending (`ThreadSteerHandle::has_pending`): the root's wait for its live agents after the last answer (`settle_children_before_return`, the branch without a task id, `crates/orca-runtime/src/runtime_turn_loop.rs`), and the root's blocking `task_wait` (`crates/orca-runtime/src/runtime_normal_tool.rs`, reason `steer_pending`). Both now also end when the thread's store has a deliverable alarm (`AlarmStore::deliverable()` is not empty); `task_wait` returns with the reason `alarm_due`.

- Delivery itself does not move. After either wait the turn reaches the top of its loop, where `deliver_loop_notices(input, true)` appends and acknowledges the notice (T10, T12), and a request follows. The completion path still passes no store.
- T10 holds where no agent is live: an alarm due after the last answer is not delivered, the turn ends, and the idle hook wakes for it with the `Alarm due` row.
- T9 holds: a held alarm is not deliverable, so it ends no wait.
- A wait ended by an alarm is a wake without the person. It counts against the same limit of 20 (`MAX_UNATTENDED_ALARM_WAKES`) as an idle wake and is reset at the same places (every place a person's words arrive, a typed message during the turn included). At the limit the hold `Limit` is set instead and the wait goes on. An alarm that reaches a turn which was working anyway is not counted, as before. For the turn to count, the counter moves from the thread actor into the store, in memory only (it is still not saved). One count per wait ended, however many alarms are due.
- A child's turn has no store and its waits (`park_pending_task_wait`) do not change.

**The notice asks for the one line.** A delivery into a running turn shows no row (T1), so the person's only sign is what the agent says. `alarm_notice` gains a last line before `</alarm>`: `Before you act on it, say in one line which alarm fired, so the user knows why you turned to it.` The wake prompt (`ALARM_WAKE_PROMPT`) does not change: `runtime_wake_for_prompt` matches it whole.

**T15. The tool's row says what was asked (amends T8).** The row of an `alarm` call reads `alarm  alarm` today: nothing derives a target for it. The target is derived from the arguments, the same text on every path that shows the row (a typed turn, a woken turn, a resumed conversation):

| Arguments | Target |
| --- | --- |
| `action: "set"`, `in_minutes: 5`, `note` | `in 5 min · <note>` |
| `action: "set"`, `in_minutes: 150`, `note` | `in 2 h 30 min · <note>` (hours from 120 minutes, as `/schedule` and the notice word a wait) |
| `action: "set"`, `at: "09:12"`, `note` | `at 09:12 · <note>` (the `at` string as given) |
| `action: "cancel"`, `id: "a3"` | `cancel a3` |
| `action: "list"` | `list` |
| anything else | as today |

The note is shown on one line (each run of whitespace becomes one space); the row's own truncation does the rest. T8 forbade tables keyed by the name alone because an external tool may carry the name; a derivation keyed by the name and this argument shape is allowed, since a foreign tool with other arguments keeps today's text. The target is display only: the tool asks for no approval in any mode, before and after.

**T16. The tool says it may be called in plan mode.** In plan mode the model read "use only read-only operations" and wrote a plan for setting the alarm. The tool's description gains: `Alarms change nothing in the workspace and need no approval, so call this tool in every mode, plan mode included: when asked for a reminder or a later check, set the alarm rather than writing a plan for it.` The plan-mode instructions themselves do not change. Whether the sentence is enough is checked in the real terminal by the controller.

### Task 9: A due alarm ends the waits a message ends

**Files:** `crates/orca-runtime/src/alarms.rs` (the counter, the notice's line), `runtime_turn_loop.rs`, `runtime_normal_tool.rs` and what carries the store to it, `runtime_host.rs` (the actor uses the store's counter). Not `orca-provider`, not `thread_store`, no surface protocol, manifest or validator row, nothing in `orca-tui` beyond a test that held the notice's text.

- [ ] **Step 1: Failing tests**, the store's clock set, no sleep for an alarm:
  - the root's last answer leaves a live agent and an alarm comes due: the wait ends, the next request carries the notice, the alarm is acknowledged, the count is 1;
  - the same under a hold (`Interrupted`): the wait does not end for the alarm; the agent's end ends it and the alarm is still pending;
  - the same at a count of 20: the hold becomes `Limit`, the wait goes on;
  - no live agent: the alarm is not delivered after the last answer (T10's test, unchanged);
  - the root's `task_wait` returns `alarm_due`, and the notice follows the tool result; a child's `task_wait` is unchanged;
  - a typed message during the turn resets the count; an idle wake still counts and still holds at 20 (the actor's tests, moved onto the store's counter);
  - `alarm_notice` ends with the new line.
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Commit** — `fix(runtime): a due alarm ends the waits a message ends`

### Task 10: The alarm tool's row says what was asked

**Files:** where the runtime derives a tool request's target, the TUI's `tool_target_from_arguments` (`crates/orca-tui/src/hosted_session.rs`), and any other place a row's target is derived; found by following the three paths, not assumed.

- [ ] **Step 1: Failing tests**: each row of T15's table, on each path (the surface request of a typed turn, the event of a woken turn, the replay of a saved conversation); an external-shaped call named `alarm` with other arguments keeps today's text; no approval is asked for `alarm` in plan and in the default mode.
- [ ] **Step 2: Implement**, one function for the wording, used by every path that can reach it.
- [ ] **Step 3: Commit** — `fix: the alarm tool's row says what was asked`

### Task 11: The tool says it may be called in plan mode

- [ ] **Step 1:** the description gains T16's sentence; a test holds it; any snapshot or digest of the tool list is regenerated and listed.
- [ ] **Step 2: Commit** — `fix(tools): the alarm tool says it may be called in plan mode`

Then the controller: the whole runtime crate, the TUI lib and the PTY contract natively, and a real-terminal run of the three (an alarm due while an agent runs; the rows live, in a woken turn and after a resume; plan mode asked plainly), added to the spec's run record.

## After the second push: one more race (T17, Task 13)

CI on `cba2ae32` (linux-full, the `cargo test` pass of `runtime_host`, after nextest had passed the same file) failed once in `alarm_firing::alarms_and_finished_agents_share_one_turn`: with an alarm due and an agent's result owed, the woken turn opened with `CHILD_RESULTS_WAKE_PROMPT` instead of `ALARM_WAKE_PROMPT`.

The cause is in the product, not the test. The actor's loop runs `try_wake_for_due_alarms()` and then `try_wake_for_finished_child_results()`, and each reads `can_wake_idle_thread()`, which includes `prompt_queue_surface_attached`. That flag is written by the caller's thread in `set_queue_observers`, not by the actor. When a surface attaches right after a command the actor has just answered (the test binds the queue with `List`, then sets the observer; the terminal UI does the same when it attaches, and again when it comes back from a side conversation), the flag can turn true between the two reads: the alarm check sees no surface, the check for finished agents sees one, and the agents' wake starts first. The alarm notice still reaches that turn at its opening, but the prompt does not ask the agent to name the alarm, and the wake is not counted against the limit of unattended wakes.

**T17. The two idle wakes read readiness once.** The loop reads `can_wake_idle_thread()` once, before the alarm check. The wake for finished agents runs only if that reading was true (it still checks again itself, since an alarm wake may have started a turn). Since the flag can only have turned on after the reading, a wake for finished agents can no longer start in a pass whose alarm check saw no surface; the next pass sees both, and the alarm goes first, with its prompt that also covers the task notifications.

### Task 13: The alarm wake goes first when a surface attaches

- [ ] **Step 1: Failing test**, at the actor's level, that reproduces the order without timing: an alarm due and an agent's result owed, the surface flag false when the alarm check reads it and true by the time the check for finished agents runs. A test-only hook between the two checks is acceptable if nothing else can place the flip there.
- [ ] **Step 2: Implement** T17.
- [ ] **Step 3: Commit** — `fix(runtime): a due alarm wakes before finished agents when a surface attaches`

## Self-review of this plan against the spec

| Spec | Where |
| --- | --- |
| Alarms: setting (tool, note, main conversation only) | Tasks 2, 3 |
| Firing: idle, running, waits, typing, several together | Task 4 (typing needs no code: the runtime does not see the composer) |
| Limit on unattended wakes, A6 | Tasks 4, 5, 6 |
| Resume, fork, rewind, leaving; A10, A11 | Tasks 4, 7 |
| Storage: skippable record; fact 6 | Tasks 1, 2 |
| Interface: dock, `/schedule`, notifications; A9 | Tasks 5, 6 |
| Other hosts; A7 | Tasks 3, 4 |
| A1, A2 the wake and its note | Tasks 1, 4, 5 |
| A3 wall clock, no arm | Tasks 2, 4 |
| A4, A5 gates and backoff | Task 4 |
| A8 limits as constants | Task 2 |
| A12 what is not shown | Task 4's amendment after Task 1, Task 8's documentation |
| Recurring tasks, permissions of a run, the report item, the `/schedule` form | Stages 2 and 3, not this plan |
