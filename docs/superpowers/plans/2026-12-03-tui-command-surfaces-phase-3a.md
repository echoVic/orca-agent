# TUI Command Surfaces, Phase 3a (Review Actions) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The console's Review stops being read only. You can stage and unstage files and hunks, commit, push with a confirmation, open a file in your editor, and send a comment on a hunk to Orca, all from the Overview's Review view.

**Architecture:**
- Review keeps its worker model. Every git write runs on a named worker thread through `git_command::run_git`, then triggers the normal Review refresh.
- One write runs at a time, and its result is shown in the Review column.
- Push goes through a centered confirmation, because it reaches another machine.
- Opening an editor hands the terminal to the editor with qwertty's `TokioTerminalSession::run_detached`, then repaints.

**Tech Stack:** Rust, ratatui, qwertty 0.1.6. Crate `orca-tui` only.

**Spec:** `docs/superpowers/specs/2026-11-29-tui-command-surfaces-design.md`.
- Read §7.1 (single-letter keys in columns without a text field), §7.3 (right column, Review), §8 phase 3 and §10.
- The user's 2026-12-03 decision moved Review into the Overview.
- The phase-3 code map is at `/Users/qingyun/Documents/GitHub/.orca-fix/dispatch-flaky/phase3-code-map.md`. Read sections 1, 2, 6, 7 and 9.

**Phase 3 is split into three plans.**
- **3a:** this plan, Review actions.
- **3b:** the terminal drawer. It needs a new runtime read API for background command output, built on `TerminalService::read_output_at`.
- **3c:** the work-location switch to a git worktree. It needs `workspace_path` to follow the active thread.

Live subagents in the console already landed in v0.5.31, through the Overview.

## Decisions this plan makes

1. **Keys.** Review has no text field, so it uses single letters, as spec §7.1 allows.

   | Key | Where | Action |
   |---|---|---|
   | `s` | file list | stage or unstage the selected file |
   | `s` | diff view | stage or unstage the selected hunk |
   | `c` | Review | commit |
   | `p` | Review | push |
   | `o` | Review | open the selected file in your editor |
   | `r` | Review | refresh, as today |
   | `Enter` | file list | open the diff |
   | `Enter` | diff view | comment on the selected hunk |
   | `↑`/`↓` | diff view | move between hunks; `PgUp`/`PgDn` still scroll |

   The hints list only the keys that apply to the selected item.
2. **Two groups.** The file list shows `Staged` and `Changes`, the way most editors do. A file with both staged and unstaged edits appears in both groups. Its staged diff is `diff --cached` and its unstaged diff is `diff`.
3. **Commit.**
   - `c` opens a commit form in the right column, with one `Message` text field. The first line is the summary; `Ctrl+J` inserts a newline for a body.
   - `Enter` commits what is staged. With nothing staged, `c` shows `Nothing is staged. s stages the selected file.` and opens no form.
   - Orca does not draft the message in 3a.
   - Hooks run as they do for `git commit`, with a 60 s limit. A failure shows git's stderr in the form's error line and keeps the message.
4. **Push.**
   - `p` opens a centered confirmation:
     - title `Push <branch>`;
     - body `<n> commits to <remote>/<branch>`, or `Sets the upstream to <remote>/<branch>` when there is none;
     - confirm label `Push`.
   - The remote is the branch's upstream remote. Without an upstream it is the only remote, or `origin`; with several remotes and no `origin`, `p` shows `Set an upstream to push this branch.`
   - Never `--force`, never a tag push.
   - The push has a 120 s limit.
   - A credential prompt must fail fast, never hang. The child gets no controlling terminal, and `GIT_TERMINAL_PROMPT=0` and `GCM_INTERACTIVE=never` are set. The error then says `Push needs credentials. Run git push in a terminal once, then try again.`
   - A detached HEAD shows `Check out a branch to push.`
5. **Comment on a hunk.**
   - `Enter` on a hunk appends a block to the main conversation's composer draft and focuses the center. The block is `` In `path` lines a–b: ``, then the hunk as a fenced `diff` block, then an empty line for the request.
   - The existing draft is kept and the block goes after it, through the same path `append_returned` uses.
   - From an agent's view it returns to main first.
   - Nothing is sent until the user presses Enter in the composer.
6. **Open in the editor.**
   - `o` runs `$VISUAL`, then `$EDITOR`. With neither set, it shows `Set $EDITOR to open files from Review.`
   - The editor gets the file's path. For `vi`, `vim`, `nvim`, `nano`, `emacs`, `hx`, `micro` and `kak` it also gets `+<line>` for the hunk's first new line.
   - The terminal is handed over with qwertty `run_detached`, through a new driver call from the renderer to the input thread. On return Orca repaints and refreshes Review.
   - A deleted file cannot be opened: `This file was deleted.`
7. **Who runs these.** Only the user's keys start a git write or an editor. They run with the user's privileges, as if typed in a shell. The model never gets them.
8. **One write at a time.** While a write runs, Review shows `Working…` on its title row. Another write key shows `Wait for the current git command to finish.`

## Global Constraints

- **Untouched areas:**
  - the runtime protocol, ACP, JSONL and the app server;
  - the live-subagent entry points;
  - the model's tools.
- **Visual language:** chrome tokens only. Any new render module joins `ui_sources_do_not_hardcode_ansi_colors`.
- **The UI thread never blocks:** git writes and their refreshes run on named workers (`orca-tui-review-write`) and send `TuiEvent`s with tokens.
- **Process:**
  - Commit after each task. Never push or rebase.
  - Do not override `TMPDIR` or `HOME`, and never touch `~/.orca`.
  - Use `env -u NODE_OPTIONS` for node and for workspace-wide cargo tests.
  - Generate goldens with `ORCA_UPDATE_GOLDEN=1`, then read them.
  - Run `git fetch origin && git merge --no-ff origin/main` before Task 6's checks.
- **Git test fixtures:**
  - temp repositories with `-c user.name=Orca Test -c user.email=orca@example.invalid -c commit.gpgsign=false`;
  - a local bare repository as the remote;
  - skip when `git` is missing.

## Review Focus

- **A file with both staged and unstaged edits.**
  - Staging the rest moves it fully to `Staged`, and unstaging moves it back.
  - Test: `a_partly_staged_file_appears_in_both_groups_and_moves_whole` (Task 2).
- **A pre-commit hook that rejects the commit.**
  - The hook's message shows in the form, the form stays open with the message, and nothing is committed.
  - Test: `a_rejected_commit_keeps_the_form_and_shows_the_hook_output` (Task 3).
- **A push that needs credentials, or a remote that refuses.**
  - The push fails within seconds with the fixed copy, or with git's refusal text. It never hangs and never prompts.
  - Test: `a_push_needing_credentials_fails_fast` (Task 4), with an `http://127.0.0.1:<closed port>` remote and an askpass trap that would block.
- **The editor exits with an error, or `$EDITOR` points to a missing program.**
  - Orca returns to the console intact, repaints, and shows `Could not start <editor>: <error>`.
  - Test: `a_missing_editor_leaves_the_console_intact` (Task 5).
- **A hunk comment while main is running.**
  - The block goes into the draft. Enter then queues it as today, and nothing is lost.
  - Test: `a_hunk_comment_while_running_appends_to_the_draft` (Task 5).

---

### Task 1: Git writes with stderr and limits

**Files:**
- `git_command.rs`: add stderr and a write variant.
- `console/review/git.rs`

**Interfaces:**
```rust
pub(crate) struct GitCommandResult { /* existing fields */ pub stderr: Vec<u8> }
pub(crate) fn run_git_write(workspace: &Path, args: &[&str], label: &'static str, timeout: Duration) -> io::Result<GitCommandResult>;
```
- `run_git_write`:
  - sets `GIT_TERMINAL_PROMPT=0` and `GCM_INTERACTIVE=never`;
  - starts the child with no controlling terminal: `setsid` on Unix, `CREATE_NO_WINDOW` and a detached console on Windows;
  - keeps 64 KiB per stream.
- Update the Windows platform validator pins if it reports them.

- [ ] **Step 1:** Failing tests:
  - `git_write_returns_stderr`;
  - `git_write_has_no_controlling_terminal`: on Unix, a `GIT_ASKPASS` script that tries to open `/dev/tty` fails at once.
- [ ] **Step 2:** Implement.
- [ ] **Step 3:** Check that every existing caller of `run_git` still compiles and passes.
- [ ] **Step 4:** Commit `feat(tui): run git writes without a terminal and keep their errors`.

### Task 2: Staged and unstaged groups, and staging

**Files:** `console/review.rs`, `console/review/git.rs`, `console/details.rs` (or wherever Review renders).

**Interfaces:**
- `ReviewFile` gains `staged: bool`.
- The snapshot reads `status --porcelain=v1 -z` index and worktree columns, plus `diff --numstat -z --cached` and `diff --numstat -z`.
- `enum ReviewWrite { Stage { path }, Unstage { path }, StageHunk { path, patch }, UnstageHunk { path, patch } }`
  - A file is staged with `add -- <path>` and unstaged with `restore --staged -- <path>`.
  - A hunk is staged with `apply --cached --unidiff-zero -` and unstaged with `apply --cached --reverse -`. The patch is built from the parsed hunk and passed on stdin.

**Steps:**
- [ ] Failing tests:
  - `review_groups_staged_and_unstaged_changes`;
  - `a_partly_staged_file_appears_in_both_groups_and_moves_whole` (Review Focus);
  - `s_stages_and_unstages_a_file`;
  - `s_in_a_diff_stages_only_the_selected_hunk`;
  - `untracked_files_stage_with_s`.
- [ ] Implement.
- [ ] Goldens: `console-review-groups-160x40` and `console-review-hunk-160x40`.
- [ ] Commit `feat(tui): stage and unstage files and hunks in Review`.

### Task 3: Commit

**Files:** `console/review.rs`, plus a commit form reusing `SurfaceForm` chrome.

- [ ] Failing tests:
  - `c_with_nothing_staged_shows_the_notice`;
  - `c_commits_the_staged_changes_with_the_message`, which runs `git log -1 --format=%B` and checks the summary and body;
  - `a_rejected_commit_keeps_the_form_and_shows_the_hook_output` (Review Focus);
  - `ctrl_j_adds_a_body_line`.
- [ ] Implement. After a commit, refresh Review and show `Committed <short sha> <summary>` on the title row until the next key.
- [ ] Golden `console-review-commit-form-160x40`.
- [ ] Commit `feat(tui): commit staged changes from Review`.

### Task 4: Push

**Files:**
- `console/review.rs`
- `command_surface.rs`: `ConfirmAction::GitPush { remote, branch, set_upstream }`
- `command_surface_actions.rs`

- [ ] Failing tests, all against a local bare remote:
  - `p_asks_before_pushing_and_names_the_target`;
  - `confirming_pushes_the_branch`, which checks the bare repository's ref;
  - `a_branch_without_upstream_sets_it_on_push`;
  - `a_push_needing_credentials_fails_fast` (Review Focus), which must finish in under 10 s;
  - `a_rejected_push_shows_the_refusal`, using a non-fast-forward;
  - `detached_head_cannot_push`.
- [ ] Implement, with the centered confirmation reusing the fresh-key rule.
- [ ] Golden `console-review-push-confirm-160x40`.
- [ ] Commit `feat(tui): push from Review after a confirmation`.

### Task 5: Hunk comments and the editor

**Files:**
- `console/review.rs`
- `runtime_event_actions.rs`: expose the append path as `pub(crate) fn append_to_draft(state, text)`
- `input_runtime.rs`: a `DetachRequest` control from the renderer to the input thread, answered after `run_detached` returns
- `renderer_loop.rs`

- [ ] Failing tests:
  - `enter_on_a_hunk_appends_a_quote_to_the_main_draft`;
  - `a_hunk_comment_from_an_agent_view_returns_to_main_first`;
  - `a_hunk_comment_while_running_appends_to_the_draft` (Review Focus);
  - `o_runs_the_editor_with_the_line_for_known_editors`, with a fake editor script that records its arguments;
  - `a_missing_editor_leaves_the_console_intact` (Review Focus);
  - `o_without_an_editor_shows_the_notice`.
- [ ] Implement the terminal hand-off: suspend input, `run_detached`, then resume and force a full repaint. Add a PTY test, `tui_review_o_opens_the_editor_and_returns`, using a fake editor that writes a marker and exits.
- [ ] Commit `feat(tui): comment on a hunk and open files from Review`.

### Task 6: Real terminal, docs and checks

- [ ] **Merge main.**
- [ ] **Real-terminal run, tmux and Ghostty.** Use a temp repository with a bare remote. Stage, commit, push, comment on a hunk, and open `vi` with `o`, then quit back. Read every capture.
- [ ] **Docs.** Update the English and Chinese Terminal UI pages, and `docs/releases/unreleased.md`.
- [ ] **Checks:**
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets --locked -j 4`, with no warnings on added lines
  - `cargo check --release --workspace --locked`
  - `env -u NODE_OPTIONS cargo nextest run -p orca-tui --lib --locked --profile ci-serial --retries 0`
  - `env -u NODE_OPTIONS cargo test --test tui_pty_contract -- --test-threads=1`
  - both TUI end-to-end suites, one at a time
  - every validator and its test script
  - the site build and `check:seo`
  - `cargo check --target x86_64-pc-windows-msvc --locked -p orca-core -p orca-platform`, if either crate changed
- [ ] **Commit** `docs(tui): describe the Review actions`.
