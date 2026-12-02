# TUI Command Surfaces, Phase 2 (Console Shell) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `Ctrl+T` from the conversation, or `Ctrl+O` inside a command panel, opens a full-screen console modelled on the Codex desktop app: a top bar over three columns, Threads, the conversation, and Details. On small terminals Orca falls back to the ordinary conversation view, and it returns to the console when the terminal grows again.

**Architecture:**
- **One console state.**
  - `AppState.console: Option<ConsoleState>` records that the user asked for the console, along with its focus and its Threads and Details state.
  - Whether the console is drawn is decided every frame by `ConsoleLayout::for_size(width, height)`. The result is three columns, two columns, or `Off`, the conversation view.
- **The conversation stack draws into any rect.** The body of `ui::render` becomes `render_conversation_stack`:
  - goal banner, transcript, plan panel, dock, queue preview, search, input region, status line.
  - The conversation view passes the whole frame.
  - The console passes the center column, without the status line and with an option row.
- **Surfaces draw where they are placed.**
  - `render_command_surface` already takes a rect. It gains an optional detail rect for the console's Details column.
  - Every width decision uses the painted width instead of the frame width.
- **New read-only data, never loaded on the UI thread:**
  - another conversation's transcript (`load_saved_history_fallback`);
  - the working-tree review (git through the same trusted spawn helper as `workspace_status`);
  - per-turn usage, recorded by the TUI.

  Results come back as TUI-internal `TuiEvent`s carrying a token. A stale token is dropped.

**Tech Stack:** Rust, ratatui, crossterm/qwertty input. Crate `orca-tui` only.

**Spec:** `docs/superpowers/specs/2026-11-29-tui-command-surfaces-design.md`.
- Read §2, §3, §4, §5, §7.1, §7.3, §7.4, §7.6, §7.7, §7.8, §8 phase 2, §9, §11 and §12.
- The mock is `2026-11-29-tui-command-surfaces-mock.html`, part 3.
- Phase 1 established the patterns (SHORTCUTS, hints, goldens, PTY tests): `docs/superpowers/plans/2026-11-29-tui-command-surfaces-phase-1.md`.

## Decisions this plan makes

Spec §12 left these open, or the code contradicts the spec. They are binding for the implementer.

1. **`Ctrl+T` toggles the console.**
   - It is unbound in the conversation, both at the composer and while a turn runs.
   - Sessions (test sessions), Goals & workflows (pause the goal) and the questionnaire (begin chat) bind it too. They receive keys before any global, so it stays theirs there.
   - From the console, `Ctrl+T` closes it again when no command page or dialog is open.
2. **Esc never leaves the console.**
   - In the center, Esc keeps its conversation meanings: interrupt, clear the draft, backtrack.
   - In Threads, Esc clears search before moving focus to the center. In Overview, Esc or Left closes a Review diff or backs out of a detail view. Esc from Overview moves focus to the center.
   - The console is left with `Ctrl+T`, or with `Ctrl+O` from a command page, which shrinks the page back into the panel. The spec's "Esc finally exits" would have taken backtrack away.
3. **`Tab` moves focus through Threads → center → Overview → Threads.**
   - `Shift+Tab` keeps cycling the approval mode, which the status bar advertises.
   - `Tab` yields to the slash menu and `@` completion in the composer, and to tabs and fields inside a command page.
   - A click focuses a column and acts on its row. Threads entries open directly, project headers toggle, and a conversation previews on the first click and switches on the next click or Enter. A command page keeps mouse focus until it closes.
4. **Two columns (100–139 columns, or fewer than 30 rows).** Overview stays a focus stop and draws over the center while focused. Review, Plan, and Usage open from Overview rows. `/cost` and the Threads Usage entry open the Usage view.
5. **Threads lists conversations.** A running turn puts the New thread notice under its row. Overview lists live agents and up to five background tasks. While a live agent is open, Overview still lists Main’s agents and background tasks, including shell commands. Live agents open their own conversations. Saved child conversations preview read-only. `See all` opens the `/tasks` dock. Parallel conversations remain a separate project.
6. **No `▾` on the project and branch.** Neither can be switched in phase 2 (spec §7.3), and a dropdown marker that opens nothing misleads.
7. **No bottom status line in the console.**
   - The top bar carries the status, model, cost, cache hit rate, context and pricing window.
   - The center's option row carries the model, effort, approval mode (`⇧Tab`) and `local`.
8. **Panels advertise the console.** When the console fits, every panel's hints end with `Ctrl+O to expand`, and a page in the console ends with `Ctrl+O to shrink`.

## Global Constraints

- **Untouched areas:**
  - The running display: streaming, tool rows, activity rows. The dock stays in the center column, because spec §7.8 keeps the stage-4 card out until it exists.
  - No runtime protocol, ACP, JSONL or app-server change.
  - `/tasks`, `/agents`, `PanelMode::Agents` and the hosted-child views belong to the live-subagent project. Only call their existing entry points: `agent_workspace_rows`, `open_agent_task`, `UserAction::FocusChildThread`. Do not modify them.
- **Visual language.**
  - `chrome.rs` is the only source of borders, markers, hints and gutters.
  - Every new render module joins the list in `ui_sources_do_not_hardcode_ansi_colors` (`ui.rs:16441`).
  - No `Color::` literal other than `Color::Reset` in production code.
  - Test modules start with exactly `#[cfg(test)]\nmod tests`.
- **Hint copy:** sentences of the form `<Key> to <verb>`, joined by ` · `.
- **Thresholds (spec §7.4):**
  - `Three` when width ≥ 140 and height ≥ 30.
  - Otherwise `Two` when width ≥ 100 and height ≥ 24.
  - Otherwise `Off`.
- **Column widths:**
  - Threads: `clamp(width × 22 / 100, 28, 36)`.
  - Details, in three columns only: `clamp(width × 30 / 100, 40, 56)`.
  - The center takes the rest.
  - Separators come from `chrome::column_block`.
- **Fixed copy:**
  - Preview in this project: `Preview · Enter to switch`.
  - Preview in another project: `Preview · Open Orca in <path> to work there`.
  - Too small: `The console needs at least 100 columns and 24 rows.`
  - Review: `This folder is not a git repository.` and `No changes in the working tree.`
  - Plan: `No plan yet. Orca shows one when the model writes a plan.`
  - Usage: `No completed turns since Orca started.`
  - Refusals reuse phase 1's copy, for example `Finish or stop the current turn first.`
- **The UI thread never blocks:**
  - Transcripts and git run on named worker threads: `std::thread::Builder::new().name("orca-tui-…")`, as in `mcp_prompt_actions.rs:53`.
  - Results arrive as `TuiEvent`s with a `token: u64`.
- **Process:**
  - Commit after each task. Never push or rebase.
  - Do not override `TMPDIR` or `HOME`, and never touch `~/.orca`.
  - Use `env -u NODE_OPTIONS` for node and workspace-wide cargo tests.
  - Run `orca-tui` tests with `cargo test -p orca-tui --lib <filter> -- --test-threads=1`.
  - Generate goldens with `ORCA_UPDATE_GOLDEN=1`, then read every one and check that it shows what its step is for.
  - Another session edits `orca-tui`. Run `git fetch origin && git merge --no-ff origin/main` before Task 12's checks.

## Review Focus

- **An approval or questionnaire arrives while focus is on Threads or Details.**
  - The interaction takes the center's input slot and focus moves to the center, so `y`/`n` reach it.
  - Test: `an_approval_arriving_while_threads_has_focus_moves_focus_to_the_center` (Task 6).
- **A turn runs while the user previews other conversations.**
  - Streaming keeps going into the current conversation, never into the preview. `Enter` refuses with the phase-1 notice.
  - Test: `previewing_while_a_turn_runs_keeps_streaming_into_the_current_conversation` (Task 7).
- **A large or slow repository.**
  - 10,000 changed files show 500 and `… 9,500 more files`. A diff over 256 KiB ends with `… diff truncated`. A git timeout shows its message inline. The UI never waits.
  - Test: `review_caps_files_and_diff_and_reports_timeouts` (Task 9).
- **A resize while a command page is open in the console.**
  - From 160 to 90 columns, the page becomes the panel with the same query, tab, selection and form. Growing back restores it to the center.
  - Test: `shrinking_with_a_console_page_open_keeps_its_query_and_selection` (Task 11).
- **CJK titles and long project paths in a 28-column Threads column.**
  - Rows truncate by display width with `…`, and metadata drops its lowest-priority field first. Nothing wraps.
  - Test: `threads_rows_fit_cjk_titles_at_minimum_width` (Task 6).

---

### Task 1: Console state, layout and the entry keys

**Files:**
- Create: `crates/orca-tui/src/console/mod.rs`
- Modify:
  - `types.rs`: add the field.
  - `shortcuts.rs`: add `GlobalShortcut::ToggleConsole` on `ctrl+t` and a help row.
  - `global_actions.rs`
  - `command_surface_actions.rs:133`: Ctrl+O is swallowed there today.
  - `surfaces/mod.rs`: the `Ctrl+O to expand` hint.

**Interfaces:**
- Produces:
  ```rust
  pub(crate) enum ConsoleLayout { Three { threads: u16, details: u16 }, Two { threads: u16 }, Off }
  impl ConsoleLayout { pub(crate) fn for_size(width: u16, height: u16) -> Self }
  pub(crate) enum ConsoleFocus { Threads, Center, Details }
  pub(crate) enum DetailsTab { Review, Plan, Usage }
  pub(crate) struct ConsoleState { pub focus: ConsoleFocus, pub details_tab: DetailsTab }
  impl AppState {
      pub(crate) fn console_layout(&self) -> ConsoleLayout; // Off when console is None or the last frame is too small
      pub(crate) fn toggle_console(&mut self) -> Result<(), &'static str>; // Err(too-small copy)
  }
  ```
- Later tasks add fields to `ConsoleState`: `threads` in Task 6, `preview` in Task 7, `review` in Task 9.

- [ ] **Step 1: Write the failing tests** (in `console/mod.rs` and `renderer_input_router.rs` tests)
  - `console_layout_thresholds`:
    - `for_size(140, 30)` is `Three { threads: 30, details: 42 }`.
    - `for_size(200, 50)` is `Three { threads: 36, details: 56 }`.
    - `(139, 30)`, `(160, 29)` and `(100, 24)` are `Two`, with `threads` 30, 35 and 28.
    - `(99, 40)` and `(160, 23)` are `Off`.
  - `ctrl_t_toggles_the_console_from_the_conversation`:
    - Idle with an empty composer: `Ctrl+T` sets `console` to `Some` with focus `Center`, and `Ctrl+T` again sets it to `None`.
    - Repeat with `AppStatus::Running`: the turn is not interrupted.
  - `ctrl_t_inside_sessions_still_shows_test_sessions`: with Sessions open, `Ctrl+T` flips its test-session toggle and `console` stays `None`.
  - `ctrl_t_on_a_small_terminal_leaves_one_line`: at 90×30, `console` stays `None`, and exactly one System line reads `The console needs at least 100 columns and 24 rows.`
  - `ctrl_o_in_a_panel_opens_the_console_with_the_same_surface`:
    - Open `/mcp` and type `fil`. `Ctrl+O` sets `console` to `Some`, with `query == "fil"` and the same `selected` and `tab`.
    - `Ctrl+O` again sets `console` to `None` and leaves the surface open.
    - At 90×30, `Ctrl+O` leaves `console` `None` and sets the surface notice to the too-small copy.
  - `ctrl_o_in_the_console_center_still_expands_tool_output`: with no surface open in the console, `Ctrl+O` toggles the latest expandable tool row, as in the conversation.
  - `panel_hints_offer_ctrl_o_only_when_the_console_fits`: at 120×34 the Help hints end with `Ctrl+O to expand`; at 90×30 they don't.
  - Extend `advertised_help_keys_reach_their_actions` with the `ctrl+t` row, "open or close the console".
- [ ] **Step 2: Run them and see them fail:** `cargo test -p orca-tui --lib console -- --test-threads=1`.
- [ ] **Step 3: Implement.**
  - `ToggleConsole` runs in `handle_global_shortcut`, so it only fires when no blocking layer is open.
  - `Ctrl+O` in `handle_list_key` and `handle_form_key` calls `toggle_console`.
  - While the console layout is not `Off`, `ui::render` draws a skeleton: an empty top bar row and three `column_block`s.
- [ ] **Step 4: Run the tests and see them pass.** Add the golden `console-skeleton-160x40`.
- [ ] **Step 5: Commit:** `feat(tui): open and close the console with Ctrl+T and Ctrl+O`.

### Task 2: Chrome tokens for the console

**Files:**
- Modify: `crates/orca-tui/src/chrome.rs`.

**Interfaces:**
- Produces:
  ```rust
  pub(crate) enum ColumnSide { Left, Right }
  pub(crate) fn column_block(theme: &Theme, side: ColumnSide, focused: bool) -> Block<'static>; // one vertical border: accent when focused, dim otherwise
  pub(crate) fn top_bar_line(theme: &Theme, left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: u16) -> Line<'static>;
  pub(crate) fn preview_banner(theme: &Theme, text: &str, width: u16) -> Line<'static>;
  pub(crate) fn usage_bar(theme: &Theme, fraction: f64, width: u16) -> Span<'static>; // eighth blocks ▏▎▍▌▋▊▉█
  pub(crate) fn tab_strip(theme: &Theme, tabs: &[&str], active: usize, focused: bool) -> Line<'static>;
  ```

- [ ] **Step 1: Write the failing tests:**
  - `usage_bar_uses_eighth_blocks`:
    - `usage_bar(_, 0.5, 8)` is `"████"`;
    - `usage_bar(_, 0.06, 8)` is `"▌"`;
    - `usage_bar(_, 0.0, 8)` is `""`.
  - `column_block_is_accented_only_when_focused`.
  - `top_bar_drops_right_fields_before_overflowing`: the right fields drop from the left end, and the pricing window and status always stay.
  - `tab_strip_marks_the_active_tab`.
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement**, with colours only from `Theme`.
- [ ] **Step 4: Run them and see them pass.** Also run `ui_sources_do_not_hardcode_ansi_colors`.
- [ ] **Step 5: Commit:** `feat(tui): add console chrome for columns, top bar, bars and tabs`.

### Task 3: The conversation stack in the center column

**Files:**
- Create: `crates/orca-tui/src/console/view.rs`.
- Modify:
  - `ui.rs`: split `render` at `:52`, use `main_layout` at `:398`, and route every width through `area` instead of `frame.area()`, including `composer_visual_layout` at `:3844` and the popup anchors at `:290` and `:298`.

**Interfaces:**
- Produces:
  ```rust
  pub(crate) struct StackOptions { pub status_line: bool, pub option_row: bool }
  pub(crate) fn render_conversation_stack(frame: &mut Frame, area: Rect, state: &mut AppState, textarea: &TextArea, theme: &Theme, options: StackOptions);
  pub(crate) fn render_console(frame: &mut Frame, layout: ConsoleLayout, state: &mut AppState, textarea: &TextArea, theme: &Theme);
  ```
- `ui::render` draws setup, then either `render_console` or `render_conversation_stack(frame, frame.area(), …, StackOptions { status_line: true, option_row: false })`.
- Centered layers keep centering on `frame.area()`: Full Access, `render_confirm`, the rewind dialog, recovery, plan approval and the image viewer.
- The option row is `<model> · <effort> · ⇧Tab <mode> · local`. A click on it opens Model & mode (Task 8 puts that page in the center).

- [ ] **Step 1: Write the failing tests:**
  - `conversation_stack_in_a_rect_matches_the_full_frame_view`:
    - The state has tool rows, a plan panel, the dock and a composer draft.
    - Draw it full-frame at the center's width, then inside the console at 160×40.
    - Every row of the center column equals the full-frame row, apart from the status line and the option row.
  - `centered_dialogs_stay_centered_on_the_frame_in_the_console`: the Full Access dialog at 160×40.
  - `wheel_over_the_center_scrolls_the_conversation`: the routing uses the center's `transcript_area`.
  - `option_row_click_opens_model_and_mode`.
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.** This is a move-and-parameterize change only. The existing goldens for the conversation view must not change.
- [ ] **Step 4: Run the tests and the whole `orca-tui` lib suite, and see them pass.** Add the golden `console-conversation-160x40`.
- [ ] **Step 5: Commit:** `feat(tui): draw the conversation inside the console's center column`.

### Task 4: Top bar

**Files:**
- Modify: `console/view.rs` and `workspace_status.rs`, which exposes the git label for reuse.

**Content:**
- Left: `<project>`, the last path component, truncated with `…`. Then `<branch>`, or the detached commit, from `GitIdentity::label`. Then `+N −M` once Review has a snapshot (Task 9).
- Right: `<status>` · `<model>` · `$<cost>` · `cache NN%` · `ctx NN%` · `Off-peak · half price` or `Peak`.
  - Money uses the Usage & status formatter.
  - Pricing uses `orca_runtime::pricing::rates::is_peak`, with the clock injected in tests.
- When narrow, drop `ctx`, then `cache`, then `model`.

- [ ] **Step 1: Write the failing tests:**
  - `top_bar_shows_the_pricing_window_cache_and_context`, with off-peak and peak clocks.
  - `top_bar_at_100_columns_keeps_status_and_pricing`.
  - `top_bar_omits_diff_stats_until_review_loads`.
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run them and see them pass.**
- [ ] **Step 5: Commit:** `feat(tui): show project, branch, spend and pricing in the console top bar`.

### Task 5: Extract the session catalog

This is a pure refactor. The Sessions surface's tests and goldens must stay unchanged.

**Files:**
- Create: `crates/orca-tui/src/session_catalog.rs`.
- Modify: `surfaces/sessions.rs`: move out `read_page`, the page merge and dedupe, `ProjectKey` and `cache_project_key`, and the grouping in `matching`.

**Interfaces:**
- Produces:
  ```rust
  pub(crate) enum ProjectKey { Canonical(PathBuf), Saved(String) }
  pub(crate) struct SessionCatalog { /* pages, dedupe set, project_keys */ }
  impl SessionCatalog {
      pub(crate) fn open(workspace_path: &str, query: Option<&str>, archived: bool) -> io::Result<Self>;
      pub(crate) fn load_more(&mut self) -> io::Result<bool>; // false when there is no next page
      pub(crate) fn sessions(&self) -> &[SessionSummary];
      pub(crate) fn is_current_project(&self, session: &SessionSummary) -> bool;
      pub(crate) fn projects(&self) -> Vec<CatalogProject<'_>>; // current project first, then newest first; top-level sessions only
      pub(crate) fn children_of(&self, parent_id: &str) -> Vec<&SessionSummary>; // is_child_thread(), newest first
  }
  pub(crate) struct CatalogProject<'a> { pub key: &'a ProjectKey, pub label: &'a str, pub current: bool, pub sessions: Vec<&'a SessionSummary> }
  ```
- Keep the `project_keys` map lookup with `.get()` and a string fallback, never indexing. This is followups item 7.

- [ ] **Step 1: Write the failing tests:**
  - `catalog_groups_children_under_their_parent`;
  - `catalog_lookup_falls_back_to_the_string_for_an_uncached_cwd`.
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Move the code**, with Sessions calling the catalog.
- [ ] **Step 4: Run the whole `orca-tui` lib suite.** Every Sessions test and golden must pass unchanged.
- [ ] **Step 5: Commit:** `refactor(tui): share the saved-session catalog between Sessions and the console`.

### Task 6: The Threads column

**Files:**
- Create: `console/threads.rs` and `console/actions.rs`.
- Modify: `console/mod.rs`, `console/view.rs`, `status_key_actions.rs` and `key_event_actions.rs`, plus the Esc table (`key_event_actions.rs:1777`).

**Rows, top to bottom:**
1. `+ New thread`.
2. The search line, using `chrome::search_line`.
3. Project groups.
   - The current project is expanded. Others are collapsed as `<label> · N`, using `TREE_COLLAPSED` or `TREE_EXPANDED`.
   - Session rows have two lines, `title` and `time · model`, and the current conversation is marked.
   - Under the current conversation are its agents, from `agent_workspace_rows(state.visible_conversation_tasks())`, one line each: `title · running|done|failed`.
   - Under other conversations are their saved children, from `children_of`: `title · <updated>`.
4. The entries `Goals & workflows`, `Skills`, `MCP`, `Settings` and `Usage`.
   - The first four open `SurfaceKind::{GoalsWorkflows, Skills, Mcp, ModelMode}` in the center.
   - `Usage` moves focus to Details on its Usage tab (spec §7.5: the Usage tab is the console's form of `/cost`).

**Keys while Threads has focus:**
- Printable keys go to its search. Backspace and `Ctrl+U` work as in surfaces.
- `↑`/`↓`, `Ctrl+P`/`Ctrl+N`, `PgUp`/`PgDn` and `Home`/`End` move.
- With an empty search, `→`/`←` expand or collapse a project.
- `Enter` acts on the row:
  - New thread: `UserAction::NewSession`. Off Idle it refuses with `Finish or stop the current turn first.`
  - Project: toggle it.
  - The current conversation: focus the center.
  - An agent: `open_agent_task`.
  - An entry: open its page.
  - Other conversations: Task 7.
- Esc follows decision 2.
- `Tab` moves focus.
- The next catalog page loads when the selection is within 3 rows of the end.
- A click selects, and the wheel scrolls.
- **One time formatter.** Threads, Sessions and Rewind share one relative-time formatter, with `just now`, `5 min ago`, `3 h ago` and `2 d ago`. Today Rewind writes `25m ago`. The Sessions and Rewind goldens change accordingly.
- **Esc table:** add one preflight row after row 7: "In the console, with focus on Threads or Details, clear that column's search, else move focus to the center."

**Interfaces:**
- Produces:
  ```rust
  pub(crate) struct ThreadsState { pub catalog: Option<SessionCatalog>, pub query: String, pub query_cursor: usize, pub selected: usize, pub scroll: usize, pub collapsed: HashSet<ProjectKey> }
  pub(crate) enum ConsoleEntry { GoalsWorkflows, Skills, Mcp, Settings, Usage }
  pub(crate) enum ThreadRow<'a> { NewThread, Project { key: &'a ProjectKey, label: &'a str, count: usize, expanded: bool }, Session { summary: &'a SessionSummary, current: bool }, Agent { task: AgentWorkspaceRow<'a> }, SavedChild { summary: &'a SessionSummary }, Entry(ConsoleEntry) }
  pub(crate) fn thread_rows<'a>(state: &'a AppState, threads: &'a ThreadsState) -> Vec<ThreadRow<'a>>;
  pub(crate) fn handle_console_key(state: &mut AppState, key: KeyEvent, action_tx: &Sender<UserAction>) -> bool; // true when consumed
  ```

- [ ] **Step 1: Write the failing tests:**
  - `threads_lists_new_thread_current_project_first_and_entries_last`
  - `threads_search_filters_titles_across_projects`
  - `enter_on_new_thread_starts_one_when_idle_and_refuses_while_running`
  - `enter_on_an_agent_row_opens_its_conversation`: asserts `UserAction::FocusChildThread`.
  - `enter_on_an_entry_opens_its_page_in_the_center`: MCP gives `command_surface.kind == Mcp`.
  - `tab_cycles_focus_and_yields_to_the_slash_menu_and_completion`
  - `esc_in_threads_clears_search_then_focuses_the_center`
  - `threads_rows_fit_cjk_titles_at_minimum_width` (Review Focus)
  - `an_approval_arriving_while_threads_has_focus_moves_focus_to_the_center` (Review Focus)
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run them and see them pass.** Add the goldens `console-threads-160x40` and `console-threads-agents-160x40`.
- [ ] **Step 5: Commit:** `feat(tui): list conversations, agents and pages in the console's Threads column`.

### Task 7: Preview another conversation, then switch

**Files:**
- Create: `console/preview.rs`.
- Modify: `protocol.rs`, `state_reducer.rs`, `console/actions.rs` and `console/view.rs`.

**Interfaces:**
- Consumes:
  - `hosted_session::load_saved_history_fallback(selector) -> Result<SessionTranscript, String>` (`hosted_session.rs:830`);
  - `HistoryReplay::convert` (`:1002`);
  - `TranscriptRenderCache` and `viewport_paragraph`. `hosted_child.rs:1139` `cold_conversation` is the precedent.
- Produces:
  ```rust
  pub(crate) struct ConversationPreview { pub session_id: String, pub other_project: Option<String>, pub token: u64, pub body: PreviewBody }
  pub(crate) enum PreviewBody { Loading, Ready { messages: Vec<ChatMessage>, cache: TranscriptRenderCache, scroll: u16 }, Failed(String) }
  pub(crate) fn spawn_preview_load(session_id: String, token: u64, event_tx: Sender<TuiEvent>) -> Result<(), Box<TuiEvent>>;
  // TuiEvent::ConversationPreviewLoaded { session_id: String, token: u64, result: Result<Vec<ChatMessage>, String> }
  ```

**Behavior:**
- **When it loads.** Selecting another conversation while Threads has focus starts a load with a new token. Keep an 8-entry LRU of finished previews by session ID.
- **What the center shows:**
  - the banner, using the fixed copy;
  - the read-only transcript, with its own cache. The wheel and `PgUp`/`PgDn` scroll it.
  - the current conversation's composer, unfocused.
- **When it ends.** Moving focus off Threads, or selecting the current conversation, ends the preview.
- **`Enter` in this project** sends `UserAction::ResumeSavedSession` with phase 1's rules, so the runtime refusal still applies.
- **`Enter` in another project** shows the banner copy as a notice and does not switch.
- **Test loader.** Tests inject the loader the way `TEST_PAGES` does.

- [ ] **Step 1: Write the failing tests:**
  - `selecting_another_session_shows_its_preview_after_loading`
  - `a_late_preview_result_for_an_old_selection_is_dropped`
  - `previewing_while_a_turn_runs_keeps_streaming_into_the_current_conversation` (Review Focus)
  - `enter_on_a_preview_switches_like_resume`: `ResumeSavedSession` with that ID.
  - `another_projects_preview_refuses_to_switch_and_names_its_path`
  - `a_missing_session_file_shows_an_inline_error`: a muted line, with no diagnostic in the transcript.
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run them and see them pass.** Add the goldens `console-preview-160x40` and `console-preview-other-project-160x40`.
- [ ] **Step 5: Commit:** `feat(tui): preview another conversation in the console before switching`.

### Task 8: Command pages in the console

**Files:**
- Modify:
  - `surface_view.rs`: `render_command_surface` at `:303`, `surface_height` at `:167`.
  - `command_surface.rs`
  - `command_surface_actions.rs`: `:23`, `:298`, `:308` and `:347` use the frame width today.
  - `surfaces/mod.rs`: the hint width at `:79–92`.
  - `console/view.rs`
  - `slash_command_actions.rs`

**Interfaces:**
- Changes:
  ```rust
  pub(crate) fn render_command_surface(frame: &mut Frame, area: Rect, detail_area: Option<Rect>, view: &SurfaceView, surface: &CommandSurface, theme: &Theme, focused: bool) -> SurfaceGeometry;
  // CommandSurface gains `painted_width: u16`, set by the renderer; every width decision reads it
  ```

**Behavior:**
- **Where a page draws.** A page opened in the console renders into the whole center column: by a slash command, a Threads entry, `Ctrl+O`, or an option-row click.
  - It has no accent rule; the column block frames it.
  - It is not capped at 60% of the height.
  - The composer is hidden, as in the panel.
- **Where the detail and form go.** In three columns they draw in the Details column. In two columns they draw inside the center, as the panel does.
- **Closing the page** brings back the Review, Plan and Usage tabs.
- **Commands the console handles itself (spec §7.5, console column):**
  - `/resume [query]` moves focus to Threads, with the query in its search. Sessions does not open.
  - `/cost` moves focus to Details on its Usage tab.
  - `/status` opens Usage & status on its `status` tab in the center.
- **Centered confirmations are unchanged.**
- **Hints with no item selected.** With nothing selected, for example after a search with no matches, every surface shows only its view toggles, tab switching, `Ctrl+O` and Esc. Sessions already does this; generalize it in `surfaces/mod.rs`.

- [ ] **Step 1: Write the failing tests:**
  - `surfaces_without_a_selection_offer_only_view_hints`: Usage & status with the query `zzzz` no longer offers `Ctrl+Y to copy the value`.
  - `a_page_in_the_console_draws_its_detail_in_the_details_column`: MCP at 160×40, with the detail text inside the Details column's x range.
  - `surface_width_decisions_follow_the_painted_width`: in the 92-column center at 120×34, Space replaces the list with the preview, because the painted width is under 100.
  - `slash_command_in_the_console_opens_in_the_center`
  - `resume_in_the_console_focuses_the_threads_search`: `/resume todo` gives focus `Threads` and query `todo`, and `command_surface` stays `None`.
  - `cost_in_the_console_shows_the_usage_tab`
  - `ctrl_o_round_trip_keeps_query_tab_selection_and_form`: a half-filled MCP add form survives `Ctrl+O` twice.
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.** The panel goldens must stay unchanged, apart from the `Ctrl+O to expand` hint that Task 1 already added.
- [ ] **Step 4: Run them and see them pass.** Add the goldens `console-page-mcp-160x40`, `console-page-model-160x40` and `console-page-sessions-120x34`.
- [ ] **Step 5: Commit:** `feat(tui): open command pages in the console's center with details beside them`.

### Task 9: The Review tab

**Files:**
- Create:
  - `crates/orca-tui/src/git_command.rs`: move `run_git` and `GitCommandResult` out of `workspace_status.rs:104–170`.
  - `console/review.rs`.
- Modify: `workspace_status.rs`, `protocol.rs`, `state_reducer.rs` and `console/view.rs`.

**Interfaces:**
- Produces:
  ```rust
  pub(crate) fn run_git(workspace: &Path, args: &[&str], label: &'static str, timeout: Duration, limit: usize) -> io::Result<GitCommandResult>;
  pub(crate) struct ReviewSnapshot { pub branch: Option<GitIdentity>, pub files: Vec<ReviewFile>, pub more_files: usize, pub insertions: usize, pub deletions: usize }
  pub(crate) struct ReviewFile { pub path: String, pub status: ReviewStatus, pub insertions: usize, pub deletions: usize, pub binary: bool }
  pub(crate) enum ReviewStatus { Modified, Added, Deleted, Renamed, Untracked }
  pub(crate) enum ReviewState { NotLoaded, Loading, NotARepository, Ready(ReviewSnapshot), Failed(String) }
  // TuiEvent::ReviewLoaded { token: u64, result: Result<Option<ReviewSnapshot>, String> }   (None = not a repository)
  // TuiEvent::ReviewDiffLoaded { token: u64, path: String, result: Result<String, String> }
  ```

**Git, all through `run_git` with the label `tui:review`:**
- `rev-parse --is-inside-work-tree`.
- `status --porcelain=v1 -z --untracked-files=all`.
- `diff --numstat -z <base> --`. `<base>` is `HEAD`, or the empty tree `4b825dc642cb6eb9a060e54bf8d69288fbee4904` when `rev-parse --verify --quiet HEAD` fails.
- `diff --no-color --no-ext-diff <base> -- <path>` for the selected file.
- Untracked files are read directly. A NUL byte in the first 8 KiB means binary. Otherwise build a new-file diff.

**Limits:**
- 2 s per command and 1 MiB per stream.
- 500 files, then `… N more files`.
- 256 KiB per diff, then `… diff truncated`.

**Refresh:**
- When the console opens, when Details switches to Review, after `TuiEvent::SessionCompleted`, and on `r` in Review.
- One load at a time.
- Each snapshot also updates the top bar's `+N −M` and branch, and the conversation view's `git:` label.

**View:**
- Rows show the status letter, the path and `+N −M`.
- `Enter` shows the diff with `diff_highlight::render_unified_diff`. `Esc` returns to the list. `PgUp`/`PgDn` scroll.

**Validators:** run `env -u NODE_OPTIONS node scripts/validate-windows-platform-boundaries.mjs` and update any pin it reports for the new spawn site.

- [ ] **Step 1: Write the failing tests.** The git tests use a temp repository and skip when `git` is not on `PATH`.
  - `review_lists_changed_and_untracked_files_with_counts`
  - `review_of_a_repository_without_commits_compares_with_the_empty_tree`
  - `review_outside_a_repository_says_so`
  - `review_caps_files_and_diff_and_reports_timeouts`, with an injected runner (Review Focus)
  - `review_refreshes_after_a_turn_completes`
  - `top_bar_shows_review_diff_stats`
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run them and the validators, and see them pass.** Add the goldens `console-review-160x40` and `console-review-diff-160x40`, built from fixture snapshots.
- [ ] **Step 5: Commit:** `feat(tui): review working-tree changes in the console`.

### Task 10: The Plan and Usage tabs

**Files:**
- Create: `console/details.rs`.
- Modify:
  - `surface_projection.rs`: `SurfaceMetricsState` at `:577`.
  - `state_reducer.rs`: record on `TurnStarted` and `SessionCompleted`.
  - `ui.rs`: extract the plan lines from `render_plan_panel` at `:3204`, which keeps using them.

**Interfaces:**
- Produces:
  ```rust
  pub(crate) struct TurnUsage { pub index: usize, pub cost_usd: f64, pub input_tokens: u64, pub output_tokens: u64, pub cache_tokens: u64, pub peak: bool }
  impl SurfaceMetricsState { pub(crate) fn turns(&self) -> &VecDeque<TurnUsage> } // last 100, main conversation only, cleared when the attachment changes
  pub(crate) fn plan_lines(explanation: Option<&str>, items: &[PlanItem], failed: bool, theme: &Theme, width: u16) -> Vec<Line<'static>>;
  ```
- A turn's usage is `usage()` at `SessionCompleted` minus `usage()` at `TurnStarted`. Nothing is recorded while an agent's conversation is on screen.

**Plan tab:** the current plan, else the latest archived `ChatMessage::PlanUpdate`, else the empty copy.

**Usage tab:**
- First the totals: cost, the token subtotal, tool fees, cache hit rate and context left, using phase 1's formatters.
- Then the pricing window.
- Then one row per turn, newest first: `#12 <usage_bar> $0.0123 · 91% cached`. Bars are scaled to the largest turn shown.
- With no turns, the empty copy.

- [ ] **Step 1: Write the failing tests:**
  - `turn_usage_records_each_completed_turn_as_a_delta`
  - `turn_usage_ignores_agent_views_and_resets_on_switch`
  - `usage_tab_scales_bars_to_the_largest_turn`
  - `plan_tab_falls_back_to_the_last_archived_plan`
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.** The existing plan-panel goldens must not change.
- [ ] **Step 4: Run them and see them pass.** Add the goldens `console-plan-160x40` and `console-usage-160x40`.
- [ ] **Step 5: Commit:** `feat(tui): show the plan and per-turn usage in the console`.

### Task 11: Two columns and the responsive fallback

**Files:**
- Modify: `console/view.rs`, `console/actions.rs` and `input_event_actions.rs` (`handle_resize_event` at `:231`).

**Behavior:**
- **`Two`.** Threads plus the center. When Details has focus, it draws over the center with `tab_strip(["review", "plan", "usage"])`. With Details focused, `←`/`→` switch tabs in both layouts.
- **`Off`.** The conversation view draws, and `console` keeps its state.
- **Growing back** restores focus, the Threads selection, the preview and where a page is placed. A page open in the console becomes the panel under `Off` and returns to the center afterwards.
- **`Ctrl+T` under `Off`** while `console` is `Some` leaves console mode, setting it to `None`, with no extra line.

- [ ] **Step 1: Write the failing tests:**
  - `two_columns_draw_details_over_the_center_when_focused`
  - `shrinking_below_the_threshold_shows_the_conversation_view_and_growing_restores_the_console`
  - `shrinking_with_a_console_page_open_keeps_its_query_and_selection` (Review Focus)
  - `ctrl_t_after_shrinking_leaves_console_mode`
- [ ] **Step 2: Run them and see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run them and see them pass.** Add the goldens:
  - `console-three-140x30`, the smallest three-column frame
  - `console-two-120x34`
  - `console-two-details-120x34`
  - `console-two-100x24`
  - `console-off-99x30`
  - `console-off-160x23`
- [ ] **Step 5: Commit:** `feat(tui): fit the console to two columns and fall back on small terminals`.

### Task 12: PTY, real terminal, docs and checks

**Files:**
- Modify:
  - `tests/tui_pty_contract.rs`
  - `tests/tui-e2e/orca-extended.sh`
  - `site/src/docs/md/en/terminal-ui.mdx` and `site/src/docs/md/zh/terminal-ui.mdx`
  - `docs/releases/unreleased.md`

- [ ] **Step 1: PTY.**
  - Add `PtyProcess::resize(&mut self, cols: u16, rows: u16)`. It sets `TIOCSWINSZ` on the master; the harness is Unix-only.
  - Add these tests:
    - `tui_console_ctrl_t_opens_and_closes`
    - `tui_console_ctrl_o_expands_mcp_and_back`
    - `tui_console_falls_back_below_100_columns_and_returns`
    - `tui_console_preview_then_enter_resumes_that_session`: a seeded catalog, asserting the exact resumed session ID.
- [ ] **Step 2: End to end.** In `orca-extended.sh`:
  - at 160×40, `Ctrl+T` shows `Threads`;
  - `Tab` moves the focus;
  - `Ctrl+T` closes the console;
  - at 90×30 the composer is visible.

  Run both suites locally with `ORCA_BIN=target/debug/orca`. `tui-test` is at `/opt/homebrew/bin/tui-test`.
- [ ] **Step 3: Merge main:** `git fetch origin && git merge --no-ff origin/main`, resolving any conflicts so both sides keep working.
- [ ] **Step 4: Real terminal.**
  - Copy `target/debug/orca` to `/tmp/orca-tui-capture/orca-dev`.
  - Capture at 160×40, 120×34 and 90×30 in tmux with `/tmp/orca-live-scripts/tui_capture_flows.py`, adding the console flows. Then capture in the Ghostty harness (`~/.claude/orca-ghostty-harness`).
  - Confirm that `Ctrl+T` arrives in both.
  - Read every capture and every new golden, and check that each shows what its step is for.
  - List the capture paths in the report.
- [ ] **Step 5: Docs.**
  - The Terminal UI pages, in English and Chinese, describe:
    - the console;
    - `Ctrl+T`, `Ctrl+O`, `Tab` and the Esc layers;
    - the thresholds;
    - the preview-then-switch rule.
  - Add the unreleased notes.
- [ ] **Step 6: Final checks:**
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets --locked -j 4`, with no warnings on lines this branch added
  - `cargo check --release --workspace --locked`
  - `env -u NODE_OPTIONS cargo nextest run -p orca-tui --lib --locked --profile ci-serial --retries 0`
  - `env -u NODE_OPTIONS cargo test --workspace --all-targets --no-fail-fast -- --test-threads=1`
  - `env -u NODE_OPTIONS cargo test --test tui_pty_contract -- --test-threads=1`
  - both TUI end-to-end suites
  - every validator and its test script
  - the site build and `check:seo`
  - `cargo check --target x86_64-pc-windows-msvc --locked -p orca-core -p orca-platform`, if either crate changed
- [ ] **Step 7: Commit:** `docs(tui): describe the console`.
