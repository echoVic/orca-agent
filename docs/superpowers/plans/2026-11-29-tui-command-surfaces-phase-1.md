# TUI Command Surfaces, Phase 1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every command outside the running display opens one reusable "command surface", which unfolds from the composer like Claude Code's `/resume`. The old centered dialogs, the full-screen picker and the transcript dumps are removed. The defects found on 2026-11-29 are fixed.

**Architecture:**
- **One surface at a time.** `AppState.command_surface: Option<CommandSurface>` holds the open surface.
- **One renderer.** `surface_view.rs` draws a `SurfaceView` into the composer slot, which is the new `InputRegion::Surface`.
- **One key handler.** `command_surface_actions.rs` handles navigation, search, tabs, forms and Esc layering, and hands `Enter` and `Ctrl+<letter>` to the surface's own module under `surfaces/`.
- **One predicate.** `AppState::blocking_layer()` replaces the hand-written overlay lists, so an open layer blocks globals, paste, mouse and scroll everywhere.

**Tech Stack:** Rust, ratatui, crossterm/qwertty input. Crate `orca-tui`, plus one config writer in `orca-core` (`config/user_edit.rs`).

**Spec:** `docs/superpowers/specs/2026-11-29-tui-command-surfaces-design.md`. Read §1, §2, §5, §7.1, §7.2, §7.5, §7.6, §7.7, §8 phase 1, and §11. The mock is `2026-11-29-tui-command-surfaces-mock.html`.

## Global Constraints

- **Centered modals** remain only for these:
  - the first-run trust screen;
  - the Full Access confirmation;
  - irreversible operations: delete a saved session, restore code with `/rewind`, remove an MCP server.

  Everything else in scope becomes a surface.
- **Untouched areas:**
  - The running display stays as it is: streaming, tool rows, activity rows.
  - No runtime protocol, ACP, JSONL or app-server change.
  - `/tasks`, `/agents`, `PanelMode::Agents` and the hosted-child views belong to the live-subagent project. Do not modify them.
- **Visual language.**
  - `chrome.rs` is the only source of borders, markers, hints and gutters.
  - New render modules join the colour guard list in `ui_sources_do_not_hardcode_ansi_colors` (ui.rs, around line 17965).
  - No `Color::` literal other than `Color::Reset` in production code. A test module must start with exactly `#[cfg(test)]\nmod tests`.
- **Hint copy.** Hints are sentences of the form `<Key> to <verb>`, joined by ` · `, in italic muted text, and they wrap. Example: `Enter to resume · Ctrl+F to fork · Esc to close`.
- **Keys inside a surface:**
  - Printable characters go to the search field.
  - `Space` toggles the detail only while the search field is empty.
  - `Backspace` deletes, `Ctrl+U` clears the search, `←`/`→` move the search cursor.
  - `↑`/`↓`, `Ctrl+P`/`Ctrl+N`, `PgUp`/`PgDn` and `Home`/`End` navigate.
  - `Tab`/`Shift+Tab` change the tab, or the field inside a form.
  - `Enter` runs the primary action. Every other action is `Ctrl+<letter>`.
  - `Ctrl+O` is reserved for phase 2: swallow it and do nothing.
  - `Ctrl+C` keeps its global meaning.
- **Esc layering:** close the form, then clear a non-empty search, then hide the detail on narrow screens, then close the surface. The composer draft is unchanged throughout.
- **Size:**
  - The surface is at most 60% of the frame height and never less than what the search row, one item and the hints need.
  - The detail sits to the right at 100 columns or more.
  - Below 100 columns, `Space` replaces the list with the detail and `Space` or `Esc` returns.
- **Fixed copy:**
  - Rewind empty state: `No checkpoints yet. They appear after Orca edits files.`
  - MCP config notice: `Takes effect in new sessions.`
  - Model prices come from `orca_runtime::pricing` (`FLASH_RATES`, `PRO_RATES`, `PEAK_MULTIPLIER`, `is_peak`).
- **Empty states are sentences in muted text, never diagnostics.**
- **Process:**
  - Commit after each task. Never push or rebase.
  - Do not override `TMPDIR` or `HOME`, and never touch `~/.orca`.
  - Use `env -u NODE_OPTIONS` for workspace-wide cargo tests.
  - Run `orca-tui` tests with `cargo test -p orca-tui --lib -- --test-threads=1`.
  - Another session edits `orca-tui`. Run `git fetch origin && git merge origin/main` before Task 14's checks and resolve any conflicts so both sides keep working.

## Review Focus

- **An approval, a questionnaire or a plan approval arrives while a surface is open.** The interaction takes the composer slot. The surface closes and the draft survives. Test: `approval_arriving_while_a_surface_is_open_takes_the_slot_and_keeps_the_draft` (Task 3).
- **CJK titles at 80 columns.** Items truncate by display width with `…`, and meta fields drop lowest priority first. No row wraps or overflows. Test: `surface_items_fit_cjk_titles_at_eighty_columns` (Task 3).
- **A 12-row terminal.** The surface renders the search row, at least one item and one hint row, and does not panic. Test: `surface_fits_a_twelve_row_terminal` (Task 3).
- **A surface opened while a turn runs.** Opening never interrupts the turn. An action that needs an idle session shows a one-line notice inside the surface and does nothing. Test: `a_surface_opened_while_running_refuses_idle_only_actions_with_a_notice` (Task 5).
- **Paste and resize with a surface open.** Paste goes into the surface's search field, not the composer. A resize from 120 to 80 columns keeps the selection. Tests: `paste_into_an_open_surface_fills_its_search_field`, `resizing_with_a_surface_open_keeps_the_selection` (Task 3).

---

### Task 1: One blocking-layer predicate

The open layers are listed by hand at about ten sites. `/rewind` was missed at several of them, so `?`, `Ctrl+F`, `Ctrl+L`, `Shift+Tab`, paste, clicks and the wheel leak through it. Replace the lists with one predicate first, so the surface can plug in at one place.

**Files:**
- Modify: `crates/orca-tui/src/types.rs`: add the enum and the method, and use them at lines 880–895.
- Modify these call sites:
  - `ui.rs`: lines 249–291, 435–462, 4494–4502;
  - `key_event_actions.rs`: lines 1906–1920 and 2011–2014;
  - `input_event_actions.rs`: lines 395–400 and 468–475;
  - `renderer_input_router.rs`: line 77;
  - `composer_image_actions.rs`: lines 20–29;
  - `mention_search_manager.rs`: lines 62–70.
- Test: `crates/orca-tui/src/state_integration_tests.rs` and `app_integration_tests.rs`.

**Interfaces:**
- Produces: `pub(crate) enum BlockingLayer { Setup, SessionPicker, FullAccess, Approval, PlanApproval, Recovery, Config, Mcp, Rewind, Questionnaire, ImageViewer, Help, CommandSurface }`.
  - `Setup`, `SessionPicker`, `Config`, `Mcp`, `Rewind` and the old `Help` dialog disappear in later tasks. Delete their variants when their dialogs go.
  - `CommandSurface` is added in Task 3.
- Produces: `impl AppState { pub(crate) fn blocking_layer(&self) -> Option<BlockingLayer> }`. It returns the top-most open layer, in the status-chain order of `status_key_actions.rs:53-120`.

- [ ] **Step 1: Write the failing tests.**
  - `every_blocking_layer_suppresses_global_shortcuts`: for each layer, `?`, `Ctrl+F`, `Ctrl+L` and `Shift+Tab` leave `show_shortcuts`, the search and the approval mode unchanged.
  - `every_blocking_layer_keeps_paste_mouse_and_wheel_from_the_composer_and_transcript`: paste text, a left click on the composer, and a wheel event over the transcript leave the textarea and the transcript scroll unchanged.
  - `rewind_dialog_blocks_globals_like_other_dialogs`: the regression.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- blocking_layer rewind_dialog_blocks --test-threads=1`. Expect the rewind cases to fail.
- [ ] **Step 3:** Implement the enum and the method, and replace each hand list with `state.blocking_layer().is_some()` or a match on it. Keep the Esc precedence doc table (`key_event_actions.rs:1922-1984`) accurate.
- [ ] **Step 4:** Run the same tests and the full `cargo test -p orca-tui --lib -- --test-threads=1`. Expect PASS.
- [ ] **Step 5:** Commit `fix(tui): every open dialog blocks shortcuts, paste and clicks underneath it`.

### Task 2: Chrome tokens for surfaces

**Files:**
- Modify: `crates/orca-tui/src/chrome.rs`. Tests go in its existing test module.

**Interfaces:**
- Produces:
  - `pub(crate) fn surface_rule(theme: &Theme, width: u16) -> Line<'static>`: an accent-coloured `─` rule, the top edge of a surface.
  - `pub(crate) fn surface_title_line(theme: &Theme, title: &str, tabs: &[&str], active_tab: usize, width: u16) -> Line<'static>`: the title is bold accent; the active tab is underlined text colour, the others muted. Tabs that do not fit collapse to `n/m`.
  - `pub(crate) fn search_line(theme: &Theme, query: &str, placeholder: &str, cursor: usize, focused: bool, width: u16) -> Line<'static>`: `⌕ ` plus the query, or the muted placeholder when the query is empty.
  - `pub(crate) struct MetaField { pub text: String, pub priority: u8 }`. Lower priority is dropped first.
  - `pub(crate) fn item_lines(theme: &Theme, selected: bool, marker: Option<Span<'static>>, title: &str, meta: &[MetaField], width: u16) -> [Line<'static>; 2]`:
    - line 1: `MARK_SELECTED` plus a bold accent title when selected, otherwise `MARK_IDLE` plus the title in text colour;
    - line 2: the muted meta fields joined by `HINT_SEPARATOR`, dropping the lowest-priority field until it fits, then truncating with `display_text::truncate_to_display_width`.
  - `pub(crate) fn group_line(theme: &Theme, title: &str) -> Line<'static>`: a muted section title.
  - `pub(crate) fn hint_sentences(theme: &Theme, width: u16, sentences: &[&str]) -> Vec<Line<'static>>`: italic muted text, joined by ` · `, wrapped at sentence boundaries.

- [ ] **Step 1: Write the failing tests.**
  - `item_lines_drop_low_priority_meta_before_truncating`: at width 40 with fields of priority 3/2/1, the priority-1 field is gone, and the line is at most 40 display columns.
  - `item_lines_truncate_cjk_titles_by_display_width`: `"修复登录页面在窄屏下的布局问题和一些别的事情"` at width 20 fits 20 columns and ends with `…`.
  - `hint_sentences_wrap_between_sentences_not_inside_them`.
  - `surface_title_line_collapses_tabs_that_do_not_fit`.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- chrome:: --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement with existing `Theme` helpers only: `accent_style`, `muted_style`, `selection_style`, and `Modifier::ITALIC` / `BOLD` / `UNDERLINED`. No new `Theme` fields.
- [ ] **Step 4:** Run the same command. Expect PASS.
- [ ] **Step 5:** Commit `feat(tui): chrome tokens for command surfaces`.

### Task 3: The command surface core

**Files:**
- Create:
  - `crates/orca-tui/src/command_surface.rs`: the model;
  - `crates/orca-tui/src/surface_view.rs`: rendering, geometry and hit testing;
  - `crates/orca-tui/src/command_surface_actions.rs`: keys and mouse;
  - `crates/orca-tui/src/surfaces/mod.rs`: kind dispatch.
- Modify:
  - `types.rs`: the `command_surface` field and `BlockingLayer::CommandSurface`;
  - `ui.rs`: `InputRegion::Surface` in `input_region()`, a height in the layout around lines 80–145, and dispatch around lines 207–239;
  - `status_key_actions.rs`: an arm before the idle and running handlers;
  - `key_event_actions.rs`: a new Esc table row;
  - `input_event_actions.rs`: surface clicks and wheel;
  - `state_reducer.rs`: `ApprovalNeeded`, `PermissionApprovalNeeded`, the plan approval and the questionnaire set `command_surface = None`;
  - `lib.rs`: move `assert_golden` and `golden_state` from `ui.rs`'s test module into `test_support`, unchanged, so new modules can use them;
  - `ui.rs`, the colour guard list: add `surface_view.rs`.

**Interfaces:**
- Produces, in `command_surface.rs`:
  - `pub(crate) enum SurfaceKind { Sessions, ModelMode, Mcp, Skills, UsageStatus, Rewind, GoalsWorkflows, Help }`.
  - `pub(crate) struct CommandSurface { pub kind: SurfaceKind, pub tab: usize, pub query: String, pub query_cursor: usize, pub selected: usize, pub scroll: usize, pub detail_open: bool, pub form: Option<SurfaceForm>, pub notice: Option<String>, pub data: SurfaceData }`.
  - `pub(crate) enum SurfaceData`: one variant per kind, holding that kind's own state. Later tasks add the variants. Add a `#[cfg(test)] Fixture(Vec<SurfaceItem>)` variant for this task's tests.
  - `pub(crate) struct SurfaceItem { pub id: String, pub title: String, pub meta: Vec<MetaField>, pub marker: Option<ItemMarker>, pub group: Option<String> }`.
  - `pub(crate) enum ItemMarker { Ok, Warning, Off, Running }`, rendered as `●` in success, warning, muted or accent colour.
  - `pub(crate) struct SurfaceView { pub title: String, pub tabs: Vec<String>, pub search_placeholder: String, pub items: Vec<SurfaceItem>, pub empty_text: String, pub detail: Vec<Line<'static>>, pub hints: Vec<String> }`. `items` are already filtered by `query`.
  - `pub(crate) struct SurfaceForm { pub title: String, pub fields: Vec<FormField>, pub focus: usize }`, `pub(crate) struct FormField { pub label: String, pub kind: FormFieldKind }`, and `pub(crate) enum FormFieldKind { Text { value: String, placeholder: String }, Choice { options: Vec<String>, selected: usize }, Toggle { on: bool } }`.
  - `pub(crate) enum SurfaceOutcome { Stay, Close, CloseAndPrefill(String), Dispatch(UserAction), CloseAndDispatch(UserAction), Confirm(ConfirmRequest), Notice(String) }`.
  - `pub(crate) fn open_surface(state: &mut AppState, kind: SurfaceKind, tab: usize, initial_query: &str)`.
- Produces, in `surfaces/mod.rs`:
  - `pub(crate) fn view(state: &AppState, surface: &CommandSurface, width: u16) -> SurfaceView`;
  - `pub(crate) fn on_command(state: &mut AppState, surface: &mut CommandSurface, command: SurfaceCommand) -> SurfaceOutcome`, with `pub(crate) enum SurfaceCommand { Primary, Shortcut(char), SubmitForm }`.
  - Both dispatch on `kind` to `surfaces::<kind>::{view, on_command}`.
- Produces, in `surface_view.rs`:
  - `pub(crate) fn surface_height(frame_height: u16, view: &SurfaceView, surface: &CommandSurface, width: u16) -> u16`;
  - `pub(crate) fn render_command_surface(frame: &mut Frame, area: Rect, view: &SurfaceView, surface: &CommandSurface, theme: &Theme)`;
  - `pub(crate) struct SurfaceGeometry` and `pub(crate) fn surface_geometry(area: Rect, view: &SurfaceView, surface: &CommandSurface) -> SurfaceGeometry`;
  - `pub(crate) fn surface_hit_index(geometry: &SurfaceGeometry, column: u16, row: u16) -> Option<usize>`.
- Produces, in `command_surface_actions.rs`: `pub(crate) fn handle_command_surface_key(state: &mut AppState, key: KeyEvent, action_tx: &Sender<UserAction>)`. It returns the same type the neighbouring `handle_config_dialog_key`, `handle_mcp_dialog_key` and `handle_rewind_key` return, so the status chain treats it like them.
- Produces: `pub(crate) struct ConfirmRequest { pub title: String, pub body: Vec<String>, pub confirm_label: String, pub action: UserAction }`, the field `AppState.confirm: Option<ConfirmRequest>`, and `BlockingLayer::Confirm`.
- Produces: every `surfaces::<kind>` module declares `pub(crate) const SHORTCUTS: &[(char, &str)]`, the `Ctrl+<letter>` keys it handles together with their hint verbs. The hint sentences are built from it, so the hints and the keys cannot drift apart.

**Layout,** top to bottom:
1. `surface_rule`;
2. the title and tabs;
3. the search line;
4. the list, in two-line items with a blank row between items and group titles where the group changes; the detail sits to the right at 100 columns or more, splitting the width 55:45;
5. the notice, if any;
6. the hint sentences.

The composer is not drawn while a surface is open. The textarea is never cleared.

**Confirmations:** `ConfirmRequest { title: String, body: Vec<String>, confirm_label: String, action: UserAction }`. Render it as a centered `chrome::panel_block` over everything, with the hint `Enter to confirm · Esc to cancel`. Add it to `BlockingLayer`. It is the only new centered dialog.

- [ ] **Step 1: Write the failing tests,** using a `SurfaceData::Fixture` surface.
  - `surface_takes_the_composer_slot_and_keeps_the_draft`: draft `"hello"`, open, close; the textarea is still `"hello"`, and the frame never shows the composer prompt while open.
  - `typing_filters_items_and_ctrl_u_clears_the_query`.
  - `space_toggles_detail_only_when_the_query_is_empty`.
  - `esc_closes_form_then_query_then_detail_then_surface`: four Esc presses, checking the state after each.
  - `surface_height_never_exceeds_sixty_percent_of_the_frame`: at 34 rows with 40 items, the height is at most 20.
  - `surface_fits_a_twelve_row_terminal`.
  - `surface_items_fit_cjk_titles_at_eighty_columns`.
  - `detail_sits_beside_the_list_from_one_hundred_columns`: at 100 columns both are visible; at 99 only the list is.
  - `ctrl_o_inside_a_surface_does_nothing_and_does_not_expand_tool_output`.
  - `approval_arriving_while_a_surface_is_open_takes_the_slot_and_keeps_the_draft`.
  - `paste_into_an_open_surface_fills_its_search_field`.
  - `resizing_with_a_surface_open_keeps_the_selection`.
  - `clicking_a_row_selects_it_and_clicking_it_again_runs_the_primary_action`: the hit test agrees with the geometry, as in `approval_hit_test_agrees_with_the_rendered_option_rows`.
  - `wheel_over_a_surface_scrolls_its_list_not_the_transcript`.
  - `surface_shortcuts_avoid_reserved_keys_and_each_other`: for every `SurfaceKind`, `SHORTCUTS` contains no `c`, `p`, `n`, `u` or `o`, and no letter twice. Later tasks add their kinds to this test.
  - `confirm_request_renders_centered_and_enter_dispatches_its_action`.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- surface --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement the model, the renderer, the geometry, the key handler, the mouse handling, the reducer closes and the Esc table row. `UserAction` stays unchanged here.
- [ ] **Step 4:** Run the same command and the full `orca-tui` lib tests. Expect PASS.
- [ ] **Step 5:** Commit `feat(tui): a command surface that unfolds from the composer`.

### Task 4: The `/` command list, `$` and `@` in surface style

**Files:**
- Modify:
  - `slash_menu_actions.rs`: the filter at line 34, selection at lines 43–47, and Enter/Tab at lines 149 and 186;
  - `ui.rs`: `render_slash_menu` (around line 6259) and `render_mention_candidates` (around line 6325);
  - `commands/mod.rs`: add group metadata to `all_commands` (around line 238).
- Test: `slash_menu_actions.rs` and `ui.rs` tests.

**Interfaces:**
- Produces: `pub(crate) fn command_group(name: &str) -> &'static str`, which returns one of `"Session"`, `"Model"`, `"Tools"`, `"Tasks"`, `"Info"`:
  - Session: new, resume, fork, rename, rewind, compact, recap, clear.
  - Model: model, mode, config, base-url, plan.
  - Tools: mcp, skills, scripts, workflows, goal, and dynamic workflows, skills and MCP prompts.
  - Tasks: agents, tasks, queue, side.
  - Info: status, cost, copy, remember, trust.

The list keeps filtering from the composer text and stays anchored above the composer. The composer remains visible.

- [ ] **Step 1: Write the failing tests.**
  - `typing_an_exact_command_name_selects_it`: `/mode` then Enter runs `/mode`, not `/model`.
  - `a_placeholder_command_prefills_instead_of_running`: Enter on `/workflow:<name>` leaves `/workflow:` in the textarea and dispatches nothing.
  - `slash_list_shows_two_line_items_grouped`: the frame contains `Session` and `Model` group titles, and each command's description on the line below its name.
  - `skill_candidates_show_the_name_once`: a skill named `release-notes` appears once per item.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- slash_ skill_candidates --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement. Ordering:
  - an exact match goes first and is selected;
  - then prefix matches in `all_commands` order, grouped;
  - `selected` resets to the exact match or to 0 whenever the filter changes.

  Render items with `chrome::item_lines`, at most 12 visible items with scrolling, and hints `Enter to run · Tab to complete · Esc to close`.
- [ ] **Step 4:** Run the same command. Expect PASS.
- [ ] **Step 5:** Commit `fix(tui): the command list picks the exact command and shows it in surface style`.

### Task 5: Sessions surface (`/resume`)

**Files:**
- Create: `crates/orca-tui/src/surfaces/sessions.rs`.
- Modify:
  - `slash_command_actions.rs`, lines 491–500: `/resume [query]` opens the surface with the query;
  - `app.rs`, lines 221–236: the launch-time picker opens the surface over the welcome screen;
  - `session_picker_actions.rs`: keep the data loading and the actions, and remove the full-screen key handling;
  - `ui.rs`: remove `render_session_picker` and the early return at lines 75–78.
- Remove `AppStatus::SessionPicker` and its status-chain arm.

**Interfaces:**
- Consumes:
  - `RuntimeSurfaceHostHandle::list_saved_session_page`, called the same way `session_picker_actions.rs` calls it today;
  - the existing `SessionPickerAction::{Resume, Fork, Rename, Archive, Delete, CopySessionId}` paths and their `UserAction::*SavedSession` dispatches.
- Produces: `SurfaceData::Sessions(SessionsSurfaceState { all_projects: bool, show_test_sessions: bool, page: <existing page type> })`.

**Behaviour:**
- **Items.** The title is the session title. Meta fields, priority in brackets: relative time [5], branch [4], turns [3], model [2], size [1]. Use only the fields the summary already provides.
- **Groups.** Group by project. The current project comes first.
- **Detail.** It shows the summary fields in full. A conversation preview is phase 2.
- **Keys:**
  - `Enter` resumes;
  - `Ctrl+F` forks;
  - `Ctrl+R` opens a one-field rename form;
  - `Ctrl+E` archives or unarchives;
  - `Ctrl+D` asks for a `ConfirmRequest`, then deletes;
  - `Ctrl+Y` copies the ID;
  - `Ctrl+A` toggles all projects;
  - `Ctrl+T` toggles test sessions;
  - `Ctrl+N` starts a new session.
- **Hints:** `Enter to resume · Ctrl+F to fork · Ctrl+R to rename · Ctrl+E to archive · Ctrl+D to delete · Ctrl+Y to copy the ID · Ctrl+A to show all projects · Space to preview · Esc to close`.
- **While a turn runs:**
  - resume, fork and new show the notice `Finish or stop the current turn first.` and stay open;
  - rename, archive and copy work.
- `/new`, `/clear`, `/fork <title>` and `/rename <title>` with arguments still act directly. They leave a one-line receipt (Task 13).

- [ ] **Step 1: Write the failing tests.**
  - `resume_opens_the_sessions_surface_with_its_query`: `/resume todo` gives `query == "todo"`.
  - `sessions_group_by_project_and_show_two_line_items`.
  - `ctrl_d_asks_before_deleting_a_session`: a `ConfirmRequest` is shown, and confirming dispatches the delete.
  - `a_surface_opened_while_running_refuses_idle_only_actions_with_a_notice`.
  - `launch_time_picker_opens_the_sessions_surface_over_the_welcome_screen`.
  - Goldens via `assert_golden`: `surface-sessions-{80,120,160}x{24,34}`.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- sessions --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement. Then generate the goldens with `ORCA_UPDATE_GOLDEN=1`, read them, and check them against the mock's Resume panel.
- [ ] **Step 4:** Run the same command without the variable, and the full lib tests. Expect PASS.
- [ ] **Step 5:** Commit `feat(tui): /resume opens a sessions surface instead of a full-screen picker`.

### Task 6: Model & mode surface (`/model`, `/mode`, `/config`)

**Files:**
- Create: `crates/orca-tui/src/surfaces/model_mode.rs`.
- Modify:
  - `slash_command_actions.rs`: the bare `/model`, `/mode` and `/config` open this surface. `/model <name>` and `/mode <mode>` keep acting directly.
  - `slash_menu_actions.rs`: remove the `/model`, effort and `/mode` submenus (lines 228–316).
  - `config_dialog_actions.rs` and `ui.rs` `render_config_dialog`: remove them, along with `ConfigDialog` and `BlockingLayer::Config`.

**Interfaces:**
- Consumes:
  - `preset_models` / `available_models()` for the model list;
  - `state.model_name` and `state.reasoning_effort`;
  - `request_settings_change` in `full_access_confirmation_actions.rs:13`, which keeps the Full Access confirmation.
- Produces: `SurfaceData::ModelMode(ModelModeState)`. It is a form with three fields:
  - **Model:** a choice rendered as two-line items, with meta `$<miss>/M in · $<hit> cached · $<out>/M out` from `pricing::rates`;
  - **Effort:** a choice among `low`, `medium`, `high`, `max`;
  - **Mode:** a choice among `suggest`, `auto-edit`, `full-auto`, `plan`.
- The title line's right side shows `Off-peak · half price until HH:MM` or `Peak · prices are doubled until HH:MM`. Compute it with `pricing::rates::is_peak` at the local time, and display the next boundary in local time.
- `Enter` applies the whole form through `request_settings_change` and closes with the receipt `Model: <model> · <effort> · <mode>`.

- [ ] **Step 1: Write the failing tests.**
  - `config_model_and_mode_open_the_same_surface`: the `mode` command lands on the Mode field.
  - `model_items_show_cache_hit_and_miss_prices`: the frame contains `$0.003 cached` for flash.
  - `peak_label_reflects_the_clock`: use an injectable clock: `pricing::rates::peak_instant` gives `Peak`, `off_peak_instant` gives `Off-peak`.
  - `choosing_full_auto_still_asks_for_full_access`.
  - `model_with_an_argument_still_applies_directly`.
  - Goldens: `surface-model-{80,120,160}x{24,34}`.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- model_mode config_model peak_label --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement, and remove the config dialog and the submenus.
- [ ] **Step 4:** Run the same command and the full lib tests. Expect PASS.
- [ ] **Step 5:** Commit `feat(tui): one surface for model, effort and approval mode, with DeepSeek prices`.

### Task 7: MCP surface (`/mcp`), including adding a server

**Files:**
- Create: `crates/orca-tui/src/surfaces/mcp.rs`.
- Modify:
  - `crates/orca-core/src/config/user_edit.rs`:
    - add `pub fn set_user_mcp_server_disabled_in(dir: &Path, name: &str, disabled: bool) -> io::Result<PathBuf>`, plus the `_in`-less wrapper, like `add_user_mcp_server`;
    - make `server_to_table` (line 721) write `disabled = true` when it is set.
  - `slash_command_actions.rs`, lines 50–85: `/mcp` always opens the surface, even with no servers. An attached session shows the existing refusal as the surface notice and lists read-only.
  - `mcp_panel.rs` and `mcp_dialog_actions.rs`: move their details and actions into the surface module, and remove the centered dialog and `BlockingLayer::Mcp`.

**Interfaces:**
- Consumes:
  - `state.mcp_catalog`, `state.mcp_server_configs`, `state.mcp_actions_in_flight`;
  - `spawn_mcp_server_action` for reconnect, log in and log out (`mcp_server_actions.rs:43`);
  - `add_user_mcp_server_in`, `remove_user_mcp_server_in`, and the new `set_user_mcp_server_disabled_in`, with the config directory resolved as the CLI resolves it in `orca_runtime::command::mcp::add`.
- Produces: `SurfaceData::Mcp(McpSurfaceState)`. It has three tabs, `servers`, `tools` and `prompts`.

**Servers tab:**
- **Items.** The marker shows the status. Meta: transport [4], status or `needs login` [5], `<n> tools` [3], `on demand` [2].
- **Last item:** `+ Add a server`.
- **Detail:** the existing details, meaning the tools, prompts and filters.
- **Keys:**
  - `Ctrl+R` reconnects;
  - `Ctrl+L` logs in, or cancels a pending login;
  - `Ctrl+X` logs out;
  - `Ctrl+E` enables or disables, and writes the config;
  - `Ctrl+D` removes the server after a `ConfirmRequest`.

**Add form:**
- Fields:
  - name (text);
  - transport (`stdio` or `http`);
  - for stdio: command (text) and arguments (text, split like the CLI does);
  - for http: url (text) and sign-in (`OAuth` or `token from env`, plus the env var name, as text);
  - tools (`on demand` or `all`).
- Validate the same way the CLI's `build_server` does (`runtime/command/mcp.rs:367`). Show errors inline under the field.
- `Enter` saves with `add_user_mcp_server_in`.
- Every write shows the notice `Takes effect in new sessions.`

**Tools tab:** the tools with server and rule name.

**Prompts tab:** `Enter` closes the surface and prefills `/mcp__<server>__<prompt> `.

- [ ] **Step 1: Write the failing tests.**
  - In `orca-core`: `disabled_servers_round_trip_through_the_user_config`, and `set_user_mcp_server_disabled_in_toggles_one_server`.
  - In `orca-tui`:
    - `mcp_opens_with_no_servers_and_offers_to_add_one`, with no CLI hint in the frame;
    - `adding_a_server_writes_the_user_config_and_says_new_sessions`, using a temp config dir passed explicitly, never `~/.orca`;
    - `removing_a_server_asks_first`;
    - `prompts_tab_prefills_the_prompt_command`.
  - Goldens: `surface-mcp-{80,120,160}x{24,34}`, plus `surface-mcp-add-120x34`.
- [ ] **Step 2:** Run `cargo test -p orca-core --lib -- user_mcp disabled_servers --test-threads=1` and `cargo test -p orca-tui --lib -- mcp --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the same commands and the full lib tests. Expect PASS.
- [ ] **Step 5:** Commit `feat(tui): manage MCP servers in a surface, including adding one`.

### Task 8: Skills surface (`/skills`)

**Files:**
- Create: `crates/orca-tui/src/surfaces/skills.rs`.
- Modify: `slash_command_actions.rs` line 450, so `/skills` opens the surface instead of prefilling `$`.

**Interfaces:**
- Consumes: the same discovery the `$` popup uses (`MentionCatalog::discover_skills` → `discover_metadata`).
- Produces: `SurfaceData::Skills(SkillsSurfaceState)`.

**Behaviour:**
- **Items.** The title is the skill name, shown once. Meta: description [5], source `project` or `user` [3].
- **Detail:** the first 40 lines of the skill's `SKILL.md`.
- **Keys:** `Enter` closes and prefills `$<id> `.
- **Hints:** `Enter to use · Space to preview · Esc to close`.

- [ ] **Step 1: Write the failing tests.** `skills_surface_lists_each_skill_once_with_its_description`, `enter_prefills_the_skill_token`, and goldens `surface-skills-{80,120,160}x{24,34}`.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- skills_surface enter_prefills --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat(tui): /skills opens a skills surface with a preview`.

### Task 9: Usage & status surface (`/cost`, `/status`)

**Files:**
- Create: `crates/orca-tui/src/surfaces/usage_status.rs`.
- Modify: `slash_command_actions.rs`, lines 323–339 and 535–543. `/cost` opens tab `usage` and `/status` opens tab `status`. `format_status` and `tool_fee_summary` become data for the surface; remove their transcript output.

**Interfaces:**
- Consumes:
  - `AppState::usage` (surface_projection.rs:652);
  - the fields `format_status` reads today;
  - `pricing::rates::{service_cost_usd, is_peak}`.
- Produces: `SurfaceData::UsageStatus`, with two tabs.

**Usage tab:** session cost, cache hit %, input / output / cache tokens, DeepSeek search / fetch / OCR fees, and peak or off-peak.

**Status tab:** grouped two-line items, label then value:
- Session: title, id;
- Model: model, endpoint;
- Safety: mode, folder trust, sandbox, capability profile, permission profile;
- Workspace: cwd;
- Context: context left;
- Work: goal, active tasks, recoverable.

Read-only. `Ctrl+Y` copies the selected value.

- [ ] **Step 1: Write the failing tests.** `cost_and_status_open_tabs_of_one_surface`, `status_no_longer_writes_to_the_transcript`, `usage_shows_cache_hit_rate_and_tool_fees`, and goldens `surface-usage-{80,120,160}x{24,34}` and `surface-status-120x34`.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- usage status_no_longer --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat(tui): /cost and /status open a usage and status surface`.

### Task 10: Rewind surface (`/rewind`) and its empty state

**Files:**
- Create: `crates/orca-tui/src/surfaces/rewind.rs`.
- Modify:
  - `state_reducer.rs`, lines 1409–1413: an empty checkpoint list opens the surface with the empty text instead of pushing `ChatMessage::Error`.
  - `hosted_context.rs`, line 160: with no thread, also open the empty surface, not `TuiEvent::Error`.
  - `rewind_panel.rs` and `rewind_actions.rs`: move the list and the restore choices into the surface. Keep the confirm page as the centered modal; the golden `rewind-confirm` stays.

**Interfaces:**
- Consumes: `ListRewindCheckpoints` / `RewindToCheckpoint` (hosted_context.rs:128–199), and `RewindState` / `RewindPhase` (types.rs:278–307).
- Produces: `SurfaceData::Rewind(RewindSurfaceState)`.

**Behaviour:**
- **Items.** The title is the prompt text. Meta: time [5], files changed [4].
- **Detail:** the dry-run diff.
- **Keys:** `Enter` opens a form with the restore choices (`code`, `conversation`, `both`). Code restores go through the centered confirm.
- **Empty text:** `No checkpoints yet. They appear after Orca edits files.`
- When rewind is disabled, the empty text is instead: `Rewind is off in this session's settings.`

- [ ] **Step 1: Write the failing tests.**
  - `empty_rewind_shows_a_sentence_not_a_runtime_error`: no `Runtime error` and no `runtime.failed` anywhere in the frame or the transcript.
  - `rewind_lists_checkpoints_with_a_diff_preview`.
  - `restoring_code_still_asks_in_the_centered_dialog`.
  - Goldens: `surface-rewind-{80,120,160}x{24,34}` and `surface-rewind-empty-120x34`.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- rewind --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run, including the existing rewind tests and PTY `tui_rewind_opens_the_checkpoint_picker_and_esc_closes_it`, updated to the new copy. Expect PASS.
- [ ] **Step 5:** Commit `fix(tui): /rewind opens a surface, and an empty list is a sentence, not an error`.

### Task 11: Goals & workflows surface (`/goal`, `/workflows`, `/scripts`)

**Files:**
- Create: `crates/orca-tui/src/surfaces/goals_workflows.rs`.
- Modify:
  - `slash_command_actions.rs`: a bare `/goal` opens tab `goal`, `/workflows` opens tab `workflows`, `/scripts` opens tab `scripts`. `/goal <objective>` and its subcommands with arguments keep acting directly.
  - `workflow_panel.rs` and `workflow_panel_actions.rs`: move the run list and its actions into the surface, and remove `PanelMode::Workflows`. Every caller that switched to it opens this surface on the `workflows` tab instead.

**Interfaces:**
- Consumes:
  - `state.surface_goal`;
  - `WorkflowPanelState` data from the projection (`update_workflow_panel`);
  - `discover_saved_workflows` (commands/mod.rs:428);
  - the data `format_scripts` reads.
- Produces: `SurfaceData::GoalsWorkflows(GoalsWorkflowsState)`, with three tabs.

**Goal tab:**
- The objective and status.
- Keys: `Ctrl+E` prefills `/goal edit `, `Ctrl+T` pauses or resumes, `Ctrl+D` clears after a `ConfirmRequest`.

**Workflows tab:**
- Saved workflows: `Enter` prefills `/workflow:<name> `.
- Runs with their status.
- Every action `workflow_panel_actions.rs` offers today, each on a `Ctrl+<letter>` not used above, and listed in the hints.

**Scripts tab:** read-only.

- [ ] **Step 1: Write the failing tests.**
  - `goal_workflows_and_scripts_open_tabs_of_one_surface`.
  - `saved_workflow_enter_prefills_its_command`.
  - `every_workflow_panel_action_is_reachable_from_the_surface`: one assertion per existing action.
  - `workflows_panel_mode_is_gone`: this is a compile-level check, so delete the variant and fix every caller.
  - Goldens: `surface-goals-{80,120,160}x{24,34}`.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- goal_workflows saved_workflow every_workflow --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat(tui): goals, workflows and scripts share one surface`.

### Task 12: Help surface (`?`, F1, `Ctrl+K`)

**Files:**
- Create: `crates/orca-tui/src/surfaces/help.rs`.
- Modify:
  - `global_actions.rs` line 70 / `toggle_shortcuts`: open the Help surface.
  - `ui.rs`: remove `render_shortcuts`, `show_shortcuts` and `shortcuts_scroll`.
  - `src/golden/help.txt`: regenerate it as the surface at 110×40.

**Interfaces:**
- Consumes: `SHORTCUT_HINTS` (shortcuts.rs:631), `active_shortcut_scopes`, and `all_commands()` for a `commands` tab.
- Produces: `SurfaceData::Help`, with two tabs.
  - **Keys tab:** items show the keys as the title and the action as meta [5]. Group them by scope.
  - **Commands tab:** items show the command name as the title and the description as meta [5]. Group them by `command_group`.

- [ ] **Step 1: Write the failing tests.** `help_opens_as_a_searchable_surface`, where typing `rewind` finds `/rewind`; `help_keys_are_backed_by_registered_bindings`, which keeps the existing guard semantics; and the updated `golden_help_panel`.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- help_ golden_help --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat(tui): help is a searchable surface`.

### Task 13: One-line receipts and leftover cleanup

**Files:**
- Modify: `slash_command_actions.rs`, `state_reducer.rs`, `recap_view.rs`, `ui.rs` and `types.rs`.

**Behaviour:**
- **One-line receipts.** These commands perform an action and leave exactly one System line, without `expanded`:
  - `/compact`;
  - `/new` and `/clear`;
  - `/copy [N]`;
  - `/remember <note>`;
  - `/trust …`;
  - `/base-url …`;
  - `/fork <title>` and `/rename <title>`;
  - `/model <name>` and `/mode <mode>`.

  Their wording keeps today's meaning, shortened to one line.
- **Recap.** The `/recap` detail no longer opens a centered dialog. The detail text goes into the conversation as one collapsible System block. The activity strip stays.
- **Cleanup.**
  - Delete every now-unused type, `BlockingLayer` variant, render function and key handler left by Tasks 5–12.
  - Update `surface_boundary_tests.rs` for removed and added `UserAction` variants, if any.
  - Update the Esc precedence doc table.

- [ ] **Step 1: Write the failing tests.**
  - `action_commands_leave_one_receipt_line`: one assertion per command above.
  - `recap_detail_goes_to_the_conversation_not_a_dialog`.
  - `every_blocking_layer_is_an_allowed_kind`. The only `BlockingLayer` variants left are:
    - `FullAccess`, `Confirm` and the first-run `Setup`: the spec's centered modals;
    - `Approval` and `Questionnaire`: they live in the composer slot;
    - `PlanApproval` and `Recovery`: kept as they are, per spec §7.5;
    - `ImageViewer`;
    - `CommandSurface`.

    The test matches exhaustively on the enum, so a new variant fails to compile until someone classifies it.
- [ ] **Step 2:** Run `cargo test -p orca-tui --lib -- receipt recap_detail no_centered --test-threads=1`. Expect FAIL.
- [ ] **Step 3:** Implement and delete the dead code.
- [ ] **Step 4:** Run the full `orca-tui` lib tests. Expect PASS.
- [ ] **Step 5:** Commit `refactor(tui): action commands leave one receipt line, and old dialogs are gone`.

### Task 14: PTY tests, real-terminal check, docs and workspace checks

**Files:**
- Modify: `tests/tui_pty_contract.rs`; `site/src/docs/md/{en,zh}/` (the pages that describe slash commands and keys); `docs/` pages that describe `/resume`, `/mcp`, `/config` or help; `docs/releases/unreleased.md`.

- [ ] **Step 1: PTY tests,** at the harness's 120×40.
  - `tui_resume_surface_searches_and_esc_restores_the_draft`;
  - `tui_mode_command_runs_mode_not_model`;
  - `tui_mcp_surface_adds_a_server_to_the_user_config`, using the harness's private `ORCA_HOME`;
  - `tui_rewind_empty_state_is_a_sentence`;
  - `tui_help_surface_finds_a_command`.
- [ ] **Step 2: Real-terminal check.** Run `/tmp/orca-live-scripts/tui_capture2.py` against a debug build. Pass the binary path as an argument by adapting its launcher, and capture at 80×24, 120×34 and 160×40. Attach the text captures to the report.
- [ ] **Step 3: Docs and release note.** Cover the new surfaces and their keys, MCP adding with the "new sessions" rule, `/mode`, and the rewind empty state. Do not mention the console; it is phase 2.
- [ ] **Step 4: Merge and check.** Run `git fetch origin && git merge origin/main`, then:
  - `cargo fmt --all -- --check`;
  - `cargo clippy --workspace --all-targets --locked -j 4`;
  - `env -u NODE_OPTIONS cargo test --workspace --all-targets --no-fail-fast -- --test-threads=1`;
  - `env -u NODE_OPTIONS cargo nextest run -p orca-tui --lib --locked --profile ci-serial --retries 0`;
  - every validator and its test script;
  - the site build and SEO check;
  - `cargo check --target x86_64-pc-windows-msvc --locked --all-targets -p orca-core -p orca-platform`.
- [ ] **Step 5:** Commit `docs: command surfaces for resume, model, MCP, skills, usage, rewind, goals and help`.
