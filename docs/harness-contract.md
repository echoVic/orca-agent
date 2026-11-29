# Orca Harness Contract

This document defines the external contract for `orca exec`.

The contract covers: a headless command, a versioned JSONL event stream, approval events, tool events, verification events, and deterministic exit codes.

## Command

```sh
orca exec [options] <prompt>
```

The prompt may also be read from stdin by omitting the positional argument (or
passing `-`). This is the safer form for arbitrary or untrusted text because a
positional prompt is visible in the `orca` process arguments:

```sh
printf '%s' "$INSTRUCTION" | orca exec [options]
```

Both forms produce the same headless session and JSONL contract.

Options:

- `--output-format text|jsonl` — Output format (default: text)
- `--cwd <path>` — Workspace directory
- `--approval-mode suggest|auto-edit|full-auto` — Approval policy (default: auto-edit)
- `--verifier <command>` — Post-completion verification command
- `--model <name>` — Model override
- `--base-url <url>` — API base URL override

## Interactive command surfaces

`/resume` searches saved conversations. In Sessions, `Ctrl+E` asks before archiving. `Ctrl+G` switches to archived conversations, where `Ctrl+E` restores the selection immediately. `/config` opens model, reasoning effort, and approval mode. `/mode` starts on the approval mode field. `/mcp` shows servers, tools, and prompts. Choose **Add a server** to save stdio or HTTP settings to the user configuration. Saved settings take effect the next time Orca attaches a runtime to a new, resumed, forked, or side conversation.

Type to search a surface, use arrows to select, and use `Tab` to switch tabs or fields. Press `Space` with an empty search to toggle a preview on narrow terminals. `Esc` backs out of the form, search, narrow preview, and surface in order. Open Help with `?`, `F1`, or `Ctrl+K` and search its `keys` and `commands` tabs.

## Embedded Server Protocol

```sh
orca --mode=server
```

Server mode reads one JSON object per line from stdin and writes one JSON object per line to
stdout. It retains the legacy one-shot `submit` operation and also exposes stateful thread, turn,
shell, command, permission, file-search, and Mention-search methods. The legacy shape is:

```json
{"id":1,"op":"submit","prompt":"fix the bug in main.rs"}
```

The response stream preserves the request `id` and emits compact protocol events derived from the normal runtime event stream:

```jsonl
{"id":1,"event":"turn_started","turn":1}
{"id":1,"event":"reasoning_delta","text":"Let me look..."}
{"id":1,"event":"tool_requested","tool":"read_file","target":"src/main.rs"}
{"id":1,"event":"tool_completed","tool":"read_file","status":"completed"}
{"id":1,"event":"message_delta","text":"I found the issue..."}
{"id":1,"event":"turn_completed","status":"success"}
```

Unsupported operations and malformed requests emit an `error` event. Server mode exits when stdin closes.

Legacy unbound `submit` runs as a one-shot request. Thread-bound turns and search sessions may keep
running while the server accepts later control/update lines. Events are streamed as they occur and
preserve the request id that owns the stream.

### Streaming file search

The Codex-compatible file-only search protocol accepts multiple explicit roots:

```json
{"id":"files-start","method":"fuzzyFileSearch/sessionStart","params":{"sessionId":"files-1","roots":["/workspace/frontend","/workspace/backend"],"exclude":["target/**"],"respectGitignore":true,"resultLimit":24}}
{"id":"files-update","method":"fuzzyFileSearch/sessionUpdate","params":{"sessionId":"files-1","query":"src/main"}}
{"id":"files-stop","method":"fuzzyFileSearch/sessionStop","params":{"sessionId":"files-1"}}
```

`fuzzyFileSearch/sessionUpdated` notifications stream `files` with canonical `root`, relative
`path`, file/directory `matchType`, score, matched character indices, phase, and scan progress.
Equal relative paths from different roots remain separate results. If roots overlap, the same
filesystem path may appear once per owning root traversal; clients should treat `id`/`root + path`
as identity rather than deduplicating on the relative path alone.

### Unified Mention search

Unified search is bound to a live thread so discovery uses that thread's workspace roots and MCP
registry:

```json
{"id":"thread","method":"thread/start","params":{"runtimeWorkspaceRoots":["/workspace/frontend","/workspace/backend"]}}
{"id":"mentions-start","method":"mention/search/start","params":{"sessionId":"mentions-1","threadId":"thread-id-from-response","resultLimit":12}}
{"id":"mentions-update","method":"mention/search/update","params":{"sessionId":"mentions-1","query":"review"}}
{"id":"mentions-stop","method":"mention/search/stop","params":{"sessionId":"mentions-1"}}
```

`mention/search/updated` notifications merge file, Skill, Plugin, MCP Resource, and MCP Resource
Template candidates. Every candidate includes `id`, `kind`, `display`, `description`, score,
highlight indices, and a typed `target`. The candidate id is opaque and derived from the complete
typed target; clients must preserve it for selection anchors and must not reconstruct it from
display text. Catalog discovery errors are returned in `errors` without discarding healthy
candidates.

### Atomic Mention input

Clients submit the exact selected target instead of sending only display text:

```json
{
  "id": "turn",
  "method": "turn/start",
  "params": {
    "threadId": "thread-id-from-response",
    "input": [
      {"type":"text","text":"compare "},
      {
        "type":"mention",
        "name":"same.txt",
        "target":{
          "type":"file",
          "root":"/workspace/backend",
          "path":"same.txt",
          "kind":"file"
        }
      }
    ]
  }
}
```

Supported targets are `file`, `skill`, `plugin`, `resource`, and `resource_template`. The visible
prompt remains natural (`compare @same.txt`), while the runtime revalidates and expands the bound
target before it enters model history. Bound MCP Resources are read through the same thread
registry used during discovery. Plain text input never infers a Mention: unbound `@...` text remains
literal, even when it names an existing file. Explicit `$skill` prompts remain supported.

### Steering a running turn

`turn/steer` hands text to a turn that is still running:

```json
{"id":"steer","method":"turn/steer","params":{"threadId":"thread-id-from-response","turnId":"turn-id-from-turn-started","input":[{"type":"text","text":"also run the tests"}]}}
```

The reply is a `turn_controlled` event with `"action":"steer"`. `"status":"steered"` means the
turn reads the input before its next model request, and the input joins the turn as a user
message. `"status":"idle"` means the input was not applied: the turn was not running, or it had
already decided to end and could no longer answer it. Send it with `turn/start` instead.

## Event Envelope

Every JSONL line is one event:

```json
{
  "version": "1",
  "run_id": "run-...",
  "seq": 0,
  "timestamp_ms": 1780647978857,
  "type": "session.started",
  "payload": {}
}
```

For `orca exec --output-format jsonl`, consecutive `assistant.reasoning.delta`
events for the same `turn_id` and `item_id` may be merged. The same applies to
`assistant.message.delta` events with the same `turn_id`, `agent_message_item_id`,
and `plan_item_id`. Concatenating their `payload.text` preserves the exact text,
including whitespace. A merged event keeps the first event's envelope, so `seq`
values remain monotonic but may skip values. `model.response.completed` carries
the full response text in `assistant_reasoning` and `assistant_content`.
When Orca keeps a cut-short reply, the same payload records `cut_short` as
`interrupted` or `output_limit` alongside the response identity. The kept
reply carries an empty tool-call list, and the turn retains its cancel or
provider failure status.

Its optional `payload.observation` reports logical provider `elapsed_ms`,
`first_delta_ms`, and `first_delta_kind` (`reasoning`, `text`, or `tool`). The
first delta is the first delivered nonempty reasoning/text or tool event and
may precede visible answer text. Missing deltas remain null; these values do
not isolate transport latency, model latency, or runtime overhead.

`context.compacted.payload.observation` reports local `before_tokens_est` and
`after_tokens_est`, elapsed time, summary requests with outcome and returned
usage, and local prefix reuse estimates. Runtime adds confirmed summary cost
estimates and service cache ratios. Failed, cancelled, and rejected summaries
retain known usage. Missing usage stays null and incomplete totals are labelled.

Deep compaction first replays the conversation through the compaction cut on
the session's model, with one instruction appended for an eight-section
checkpoint. Earlier checkpoints are folded into the new one. DeepSeek bills
cached input at cache-hit rates. The returned usage identifies how much of the
request hit the cache. If the replay cannot produce a smaller usable checkpoint,
Orca tries the hierarchical Flash summary and then local truncation.

Summary requests with `purpose: "replay"` contribute to `usage.updated` and the
operation's cost budget, including when Orca rejects the result. Their cost in
the compaction observation is a breakdown of that same charge. Hierarchical
summary costs are available in the compaction observation. Summary requests
share operation cancellation and deadline controls.

## Event Types

- `session.started`
- `turn.started`
- `assistant.reasoning.delta`
- `assistant.message.delta`
- `model.response.completed`
- `provider.retry`
- `provider.replay.updated`
- `approval.requested`
- `approval.resolved`
- `tool.call.requested`
- `tool.call.completed`
- `subagent.started`
- `subagent.completed`
- `verification.started`
- `verification.completed`
- `error`
- `session.rewind`
- `session.completed`

`orca exec` emits `provider.retry` before a scheduled provider retry. The
payload contains `attempt` (the 1-based count of completed HTTP sends),
`max_attempts` (the shared send limit), `delay_ms` (the scheduled wait including
any active quota cooldown), `kind` (the provider error kind), and `reason` (up
to 200 characters of the redacted diagnostic). Orca emits this event live.
Terminal errors retain the bounded diagnostic and any available HTTP status
and request ID.
After a successful retry, `context.updated` shows the successful attempt's input
tokens. `usage.updated` includes usage reported by failed attempts as well.

`session.rewind` is emitted on the live runtime event stream after `/rewind`
actually applied and its durable `session.rewind` transcript record was
written. A dry run never emits it: a plan that applies nothing is not a run
fact. It is stream/audit data only: resume never replays it as a conversation
message, and it does not change recorded usage or budget history. The event is
published to observers attached to the live surface and journaled in recorded
sessions; a JSONL server client observes it only when a rewind is driven over
that client's request path. Payload:

```json
{"session_id":"...","target_message_id":"item_...","ordinal":12,
 "mode":"both","dry_run":false,
 "files":{"changed":3,"deleted":1,"unchanged":5,
          "skipped":[{"path":"a.bin","reason":"blob_missing"}]},
 "conversation":{"kind":"truncate","kept_messages":12},
 "rewind_id":"rw_...","duration_ms":41}
```

`mode` is one of `both`, `code`, `conversation`, `summarize_from`,
`summarize_up_to`; `files.skipped` lists restore paths that were intentionally
skipped together with the reason; `conversation` is `null` when the mode did
not touch the conversation, otherwise `kind` is `truncate`, `summarize_from` or
`summarize_up_to` and `kept_messages` is the effective message count after the
rewind; `rewind_id` matches the durable record and is `null` only outside a
recorded session; `duration_ms` is the wall-clock time of the applied command.
Consumers that persist it must treat the transcript `session.rewind` record as
the audit source of truth.

## Run Status

The final `session.completed` event contains one of:

- `success`
- `failed`
- `cancelled`
- `approval_required`
- `verification_failed`
- `budget_exhausted`
- `blocked`: the model called `report_blocker` to declare that it cannot make progress because of something outside its control; the terminal carries the blocker's `kind`, `summary`, and optional `question`.

The event's `writes_applied` field is `true` when the run applied at least one
successful `edit` or `write_file` change, including synchronous and asynchronous
subagents in the current task tree, and `false` otherwise. The signal survives
context compaction and background provider handoff; later user turns count only
new writes. Writes made through shell commands are not detected. This field does
not affect the status or exit code.

The event explicitly reports `resumable`. It is true only after the completion
record has been successfully synced to saved history and a `session_id` is
available. `resume` then contains `session_id` and the command prefix
`orca exec resume`; pass the id as a separate argument and, when needed, the
answer as the following prompt. Otherwise `resume_unavailable_reason` explains
`history_disabled`, `history_write_failed`, or `history_not_confirmed` for a
completion emitted outside the normal turn commit path. An allocated id alone
is not recovery evidence. In text mode, a non-success exit prints the resume command:

```text
To continue this session, run: orca exec resume <session-id>
```

A blocker can include one concrete question (at most 1,000 characters) in
`payload.terminal.blocked.blocker.question`. Answer it with
`orca exec resume <session-id> "<your answer>"`; the answer becomes the resumed
run's prompt, alongside the recorded `report_blocker` call. JSONL runs need
`--save-history` to record a resumable session and include its `session_id` in
`session.completed`. Text output prints `Question: <question>` after the
`blocked: <kind> — <summary>` line and adds `"<your answer>"` to the resume hint.
Without recorded history, it prints the reason and question without a resume hint.

JSONL completion also carries `workspace_observation`, a best-effort content
hash comparison of the workspace before and after the logical turn. Its
`changed` value describes net changes and `attribution` is always `unknown`:
shell commands, another process, or another task can change the same workspace.
A write followed by restoration is no net change. This evidence is independent
of `writes_applied`, verification, status, and exit code.

Observation is bounded to 8,192 entries, 32 MiB total, 2 MiB per file, depth 32
and 250 ms per snapshot. It excludes `.git`, `target`, `node_modules`, and
`.orca`; symlinks and special files are not followed. All filesystem operations run in a background observer. A deadline returns incomplete evidence without waiting for a stalled read; at most one observer per process may remain outstanding. Further observations report `observation_worker_busy` until it finishes. `excluded_directories`
and `limitations` expose the scope. Apple, Linux and Android traversal uses directory
handles and no-follow opens with identity checks. Other targets currently return
`safe_directory_traversal_unavailable` with no file evidence. `complete: false` prevents a negative claim:
`changed` is null when an incomplete scan found no comparable hash delta.
It reports hashes and relative paths, never file contents. TUI turns and turns
without JSONL completion do not incur workspace scans.

`blockers` aggregates current unresolved blocked tasks within the current task
tree, including descendants reloaded from persistent worker records. Each entry
contains `task_id`, `parent_task_id`, `kind`, `summary`, optional `question`,
evidence and `resolution: unresolved`. Old records without structured details
report unknown kind instead of guessing from error text. Tasks that have since
completed or retried are excluded. A blocked child does not by itself change the
parent's final status; the parent may complete independent work.

A resumed run appends to the original transcript and owns a fresh budget scope:
the previous invocation's `max_budget` ceiling does not carry over, while its
usage records remain durable.

To restore only the durable message boundary, pass `--resume-at <MESSAGE_ID>`
(a persisted conversation item id) to the `resume` subcommand or to
`--resume`/`--continue`. Messages after the boundary — including uncommitted
tool calls — are not replayed to the model, and an unknown boundary fails
closed before the provider is called:

```text
orca exec resume <session-id> --resume-at <message-id> "continue"
```

When a headless session stops at `budget_exhausted`, the runtime also appends
a typed `session.checkpoint` record to the transcript before the terminal
projection:

```json
{"type":"session.checkpoint","session_id":"...","status":"budget_exhausted",
 "reason":"max_inner_turns","budget_consumed":{"input_tokens":120,...},
 "last_committed_message_id":"item_...","resumable":true,
 "task_plan":"...","recorded_at":"..."}
```

The checkpoint is audit data — execution always resumes from the transcript's
committed messages, and uncommitted side effects are never claimed as
exactly-once (restore repairs them as indeterminate).

### File checkpoints and `/rewind`

When a session records history, the runtime captures one file checkpoint per
turn. Before a write-class tool (`edit`, `write_file`) applies a change, the
pre-image of the target file is stored as a content-addressed blob under
`$ORCA_HOME/rewind/sessions/<session_id>/objects/<sha256>`; when the turn ends,
the runtime appends a `session.snapshot` transcript record. Bash commands,
external tools and other processes that edit the workspace are not captured:
the bounded workspace observation reports them as untracked paths, and a
rewind never restores them.

Capture is configured by the `[rewind]` table of the effective configuration
(user `config.toml`, and for a trusted workspace `.orca/config.toml`):

```toml
[rewind]
enabled = true            # capture a checkpoint per turn; false also empties /rewind
observe_untracked = true  # compare the turn-start/end observation for untracked changes
max_checkpoints = 100     # snapshots retained per session (minimum 1)
```

The environment kill switches still win over the file:
`ORCA_DISABLE_FILE_HISTORY` (a non-empty value other than `0`) disables
capture, and `ORCA_REWIND_DISABLE_OBSERVE` (any value) disables the
turn-boundary workspace observation. A configuration error falls back to these
documented defaults.

A `session.snapshot` record carries the turn's user message id
(`at_message_id`), its `ordinal` among rewindable user messages, the canonical
workspace `root`, and a `files` map whose `pre` entry is the state before the
first write of that turn (`null` = the file did not exist, so a rewind deletes
it) and `post_sha256` the digest after the last successful write:

```json
{"type":"session.snapshot","schema_version":1,"snapshot_id":"snap_...",
 "session_id":"...","at_message_id":"item_...","ordinal":12,
 "root":"/workspace","complete":true,
 "files":{"src/a.rs":{"pre":{"sha256":"ab...","size":812,"encoding":"zstd"},
                      "post_sha256":"cd..."}},
 "untracked":["docs/x.md"],"limitations":[],"recorded_at":"..."}
```

`orca rewind --at <MESSAGE_ID> [--mode both|code|conversation|summarize-from|summarize-up-to] [--dry-run]
[--json] [--force] [--rollback OP_ID] [--prune]` restores the state at that
user message: files from the recorded pre-images and/or the conversation
truncated to before the message.
The interactive TUI exposes the same operation as `/rewind` (alias
`/checkpoint`). During an active turn it shows “Rewind is available when the
turn finishes.” An open surface loads its checkpoints when the turn ends.
File restores are applied atomically with a crash journal. A conversation
rewind appends a `session.rewind` record that the transcript loader folds in:

```json
{"type":"session.rewind","schema_version":1,"session_id":"...",
 "rewind_id":"rw_...","at_message_id":"item_...",
 "kept_messages":12,"kept_compactions":0,"kept_summaries":0,
 "conversation":{"kind":"truncate"},
 "files":{"restored":3,"deleted":1,"skipped":0},
 "recorded_at":"..."}
```

Rewind never changes recorded token usage or budget history, and it keeps the
same session id. A file restore is refused when the workspace moved: the
session metadata's `cwd` and the target snapshot's `root` are compared after
canonicalization, and a mismatch returns an `InvalidInput` error (the session
workspace vs. the checkpoint workspace) instead of writing pre-images into a
different tree. The CLI refuses to overwrite files whose current contents were
changed outside tracked tool writes unless `--force` is passed; the TUI asks
for explicit confirmation instead. A session keeps its most recent
`max_checkpoints` (default 100) checkpoints; evicting older ones appends a
`session.snapshot_retention` watermark, after which their records stay in the
transcript for audit but only their conversation rewind remains available
(`snapshot_evicted`). Eviction also garbage-collects, best effort, the
pre-image blobs that only evicted snapshots referenced; a failure is logged and
never fails the turn. An interrupted file restore leaves a journal behind: the
next rewind reports `pending_rewind_recovery` and
`orca rewind --rollback OP_ID` restores the workspace to its pre-restore
state. `orca rewind --prune` still garbage-collects on demand.

The `summarize-from` and `summarize-up-to` modes replace one side of the target
boundary with a model-written historical summary instead of dropping it: the
summary is generated when the rewind is applied (never on a dry run), is
persisted in the `session.rewind` record, and is replayed as a pinned system
message on resume. Its usage is priced for the model that served the summary
request into `summary_usage.estimated_cost_usd`. A failed summary leaves the
transcript untouched.
Transcripts that contain `session.snapshot` or `session.rewind` records are not
readable by Orca versions that predate them.

## Exit Codes

- `0`: success
- `1`: failed
- `2`: verification failed
- `3`: approval required or denied
- `4`: budget exhausted
- `5`: blocked
- `130`: cancelled

## Tool Contract

Built-in tools:

| Tool | Action | Description |
|------|--------|-------------|
| `read_file` | read | Reads UTF-8 file content, truncated at 8KB |
| `glob` | read | Finds files and directories by glob pattern or `mode: "fuzzy"` path query, sorted as workspace-relative paths; returns `(no matches)` when the path is missing or no entries match |
| `list_files` | read | Compatibility alias for directory listing; returns sorted names and `(empty)` for missing directories |
| `grep` | read | In-process byte regex search with line numbers and path-ordered pages. Returns `(no matches)` for an empty search. |
| `git_status` | read | Runs `git status --short` |
| `web_search` | network | Searches the web for current information |
| `bash` | shell | Executes via `sh -c` under the active approval policy and sandbox |
| `edit` | write | Exact text replacement under the active approval policy and sandbox |
| `write_file` | write | Creates or overwrites a file under the active approval policy and sandbox |
| `subagent` | agent | Runs a synchronous child agent with `description` and `prompt`, returning the child summary |
| `Workflow` | agent | Starts a background dynamic workflow |
| `report_blocker` | agent | Declares a terminal blocker with `kind` and `summary`; offered only in headless `orca exec` root runs outside goal mode |
| `update_plan` | read | Updates the visible plan state |
| `get_goal` | read | Reads active persistent goal state while goal mode is running |
| `create_goal` | read | Creates a persistent goal while goal mode is running and no unfinished goal exists |
| `update_goal` | read | Submits an evidence-bearing complete/blocked intent for turn-end verification while Goal mode is running |
| `ask_user_question` | read | Asks 1-4 structured questions through the interactive runtime; each question has a header and 2-4 described options, with optional preview and multi-select support |

`read_file`, `read_document`, `grep`, `glob`, and `list_files` resolve paths inside the workspace. An empty path selects the workspace root. Paths that leave the workspace, have a missing intermediate directory, or use a file as a directory are refused. On Windows, drive-relative paths such as `C:foo` are also refused. Orca resolves the workspace path when the runtime accepts it. Each read reopens that path without following links or junctions. A regular directory recreated at the same path remains readable. Explicit links that resolve inside the workspace still work, and hard links are ordinary files. `glob` and `list_files` check each selected entry before returning it.

`grep` searches in process on every platform and orders results by native path for stable pagination. It uses byte regexes with Unicode enabled by default, accepts byte escapes in `(?-u:…)` groups, and refuses literal line breaks in patterns. It strips a UTF-8 BOM and decodes BOM-marked UTF-16. CRLF lines are matched without the CR, so `^needle$` matches `needle\r\n`. A single-file search includes the file name. Paths use forward slashes on Windows and keep literal backslashes on Unix. Recursive searches skip binary and unreadable files. An explicit binary match reports `binary file matches`, and a failed read of an explicit file reports the error. Lines above 16 MiB are skipped and counted in one note. Directory handles are bounded and sorting memory grows with the number of eligible paths. A search returns after 120 seconds even if a read stalls. The stalled read can keep the search worker alive until the read returns.

`.git` is always skipped. Recursive searches skip hidden entries unless an ignore rule explicitly includes them. Orca reads regular ignore files of at most 1 MiB, with `.rgignore`, `.ignore`, `.gitignore`, `info/exclude`, and global excludes in that order. It reads ancestor `.ignore` and `.gitignore` files through the Git root. Ignore files above that root, `.jj`-only roots, and escaping of special characters in displayed file names are unsupported. Relative `core.excludesFile` paths resolve from the workspace. The default global excludes file is `$XDG_CONFIG_HOME/git/ignore` or `~/.config/git/ignore`.

To decide whether an outside Git directory belongs to the workspace, Orca reads the workspace's `.git` pointer and checks the candidate `worktrees/<name>/gitdir` backlink or the candidate Git directory's own `config` for `core.worktree`. `config` can therefore be read before the association is established. The backlink must point to the workspace's `.git` file, or `core.worktree` must resolve to the workspace. The association gates `info/exclude`. System, global and XDG Git configuration can supply `core.excludesFile`. All these reads affect filtering only. Orca never returns their content to the model through search discovery.

The model's `Workflow` tool accepts a saved workflow `name` without path separators. `.` and `..` are invalid names. A model-supplied `scriptPath` must resolve inside the workspace, a trusted ancestor's `.orca/workflows`, or your user workflows directory. You can still pass a path directly to `orca workflow run`. Draft IDs must be a single component. Orca reads drafts and resume artifacts from the verified session directory. The host receives the prepared script bytes directly.

Tools are registered through a canonical registry. Each tool spec declares its capability set, renderer hint, exposure, aliases, and concurrent-safety flag. Runtime approval derives from the resolved tool spec instead of a separate hard-coded name list. Tool arguments are validated before execution with common JSON Schema object keywords, enums, arrays, and `oneOf` / `anyOf` composition.

`ask_user_question` accepts `questions` with 1-4 entries. Each entry requires a
`header` of at most 12 characters, a non-empty `question`, and 2-4 distinct
`options` containing `label` and `description`; `preview` and `multiSelect` are
optional. Orca asks the questions in order through the runtime-owned interaction
broker by publishing one typed questionnaire. In the TUI, the questionnaire replaces the
composer in the bottom input region while the transcript remains visible and
scrollable. Arrow or `j`/`k` keys move, Tab or left/right changes questions,
Enter confirms, and Space toggles multi-select choices. Typing starts an inline
custom answer; `Ctrl+T` starts a Chat response for conversational clarification.
A completed call returns compact JSON as
`{"answers":{"question":"answer"}}`, or `{"answers":{},"chat":"..."}` for
Chat. Dismissal cancels the whole tool call. Headless execution fails
deterministically instead of waiting for input. `ask_user_question` is the only
registered and model-visible user-question tool.

JSONL clients receive both the legacy `question` / `choices` fields and the
complete `questions` array. They answer a questionnaire with
`user_input/respond` parameters shaped as
`{"requestId":"...","answers":[{"questionId":"question-1","answers":["..."]}]}`.
The legacy `answer` string and the `chat` string remain supported; `answer`,
`answers`, and `chat` are mutually exclusive, and omitting all three cancels
the request. Submitted entries must use unique IDs from the emitted
questionnaire and contain non-empty answers. Questions the user explicitly
chooses to leave unanswered are omitted from the array.

Tool events:
- `tool.call.requested` — emitted before execution, contains `name`, `action`, `target`
- `tool.call.completed` — emitted after execution, contains `name`, `status` (completed/failed/denied), `output`, `truncated`

Requested-tool metadata uses the executing session or turn's tool definitions,
including writable MCP and shell-classified external tools. Resource targets
are `server:uri`; read_skill targets are its `id` argument, usually the skill
directory name; Workflow targets prefer `scriptPath`, then name or draft id. Inline Workflow code has the target `<inline workflow>`
and cannot match any pattern-based permission rule, including wildcards;
whole-tool rules keep their scope.

External tools:
- Orca loads `~/.orca/tools/*.toml` at startup.
- Each descriptor defines `name`, `description`, `action_kind`, `command`, and `schema`.
- Descriptors are advertised to the model as function tools.
- Commands run from the workspace directory with raw JSON arguments always on
  stdin and, up to 64 KiB, mirrored in `ORCA_TOOL_ARGS` for compatibility.
- A command runs until it exits or the turn is cancelled. When
  `[tools] shell_timeout_secs` is set, it also stops the command after that
  many seconds, and the call fails with `timed out after Ns`.

`glob` is the preferred file discovery tool. It accepts the existing `pattern` argument for glob searches and `{"mode":"fuzzy","query":"..."}` for fuzzy path discovery. `list_files` remains accepted for compatibility but is not recommended in the system prompt.

Hook stdout protocol:
- `{"action":"allow"}` allows the operation.
- `{"action":"deny","reason":"..."}` blocks the hook target.
- `{"action":"modify","modified_target":"..."}` rewrites a tool target.
- `{"action":"inject","context":"..."}` injects model context.
- When JSON declares an `action`, unsupported actions and malformed action
  payloads fail the hook instead of being silently injected or ignored.
- Non-JSON stdout and JSON without `action` are treated as injected context.

Subagent events:
- `subagent.started` — emitted when the child agent starts, contains `id`, `description`
- `subagent.completed` — emitted when the child agent finishes, contains `id`, `description`, `status`, `output`, `error`

Persistent goal mode:
- `/goal` is a TUI feature, not a headless `orca exec` contract.
- Goals are keyed by saved TUI session id and stored transactionally in `$ORCA_HOME/goals.sqlite3` or `~/.orca/goals.sqlite3`. A validated `goals_1.json` is migrated once and backed up only after commit.
- One runtime `GoalActor` owns state, outer-turn accounting, terminal intents, usage, and recovery. `RuntimeHost` owns the composite GoalRun and continuation admission; the TUI does not run a continuation loop.
- Runtime owners share one in-process lease and use an exclusive cross-process `flock`. Only the first owner recovers stale in-flight runs; opening a `GoalStore` reader has no recovery side effect.
- `get_goal`, `create_goal`, and `update_goal` are advertised only while a live Goal turn carries an explicit `GoalTurnContext`. Outside Goal mode they return failed tool results instead of creating hidden state.
- `update_goal` accepts only evidence-bearing `complete` or typed `blocked` intents. The acknowledgement is deferred; only turn-end verifier output can persist `complete` or `blocked`.
- Rejected terminal intents emit request/ack events but do not enter the SQLite pending-intent ledger. Accepted/deferred acknowledgements and persisted intent rows must match exactly.
- Progress and stop policy use closed outer turns and structured verifier gaps. Inner model/tool iterations and token deltas do not advance the no-progress threshold.
- Continuation is rejected for queued user input, cancellation, pending interaction, active workflow ownership, plan mode, duplicate generation fences, inactive state, or exhausted budget.
- Pause, verifier/control-plane failure, crash recovery, and no-progress are typed resumable reasons. Resume starts a fresh run and generation fence; recovery never calls the provider automatically.
- Active pause, interrupt, and shutdown persist `Paused(User)` before cancellation. `/goal pause` returns only after generation join, usage settlement, outer-turn closure, and clearing the in-flight run.
- Goal/plan/runtime/skill steering uses bounded `InternalContextFragment` system messages outside transcript history. Tool-result content is never modified.
- `goal.intent.requested`, `goal.intent.acknowledged`, turn/verification/transition events, typed continuation admitted/rejected events, and `goal.paused`, `goal.recovered`, and `goal.completed` are journaled and sent to TUI/ACP observers.

## Approval Policy

Four modes control which tool actions require user confirmation. `auto-edit`
is autonomous within the workspace sandbox; crossing that boundary still uses
the runtime permission flow. `full-auto` removes both the approval prompt and
the default sandbox boundary.

| Mode | read | write | network | agent | shell |
|------|------|-------|---------|-------|-------|
| `suggest` | allow | ask | ask | ask | ask |
| `auto-edit` (default) | allow | allow | allow | allow | allow |
| `full-auto` | allow | allow | allow | allow | allow |
| `plan` | allow | deny | deny | deny | deny |

Behavior of `ask`:
- In **text mode**: prompts the user interactively on stderr for y/n confirmation
- In **jsonl mode**: automatically denies (no interactive input available)

When an action is denied:
- `approval.requested` and `approval.resolved` (decision=deny) events are emitted
- The tool result status is `denied`
- The run terminates with status `approval_required` and exit code `3`

## Provider Contract

The default (and only production) provider is DeepSeek. Internal test providers (`mock`, `deepseek-fixture`) exist for harness testing but are not user-facing.

### DeepSeek Provider

- Default model: `auto`, which routes the main loop to `deepseek-flash` (`deepseek-v4-pro` before 0.5.0); auxiliary tasks use `deepseek-flash`
- Default base URL: `https://api.deepseek.com`
- Transport: OpenAI-compatible Chat Completions (the Responses API is not required by the runtime)
- Thinking mode: explicitly enabled on every request with `thinking.type = "enabled"`
- Default reasoning effort: `max`; supported values are `low`, `high`, and `max` via `reasoning_effort`, `ORCA_REASONING_EFFORT`, or `DEEPSEEK_REASONING_EFFORT`
- Model limits: 1M-token context window and 384K maximum output for
  `deepseek-flash` and `deepseek-v4-pro`. Retired aliases
  `deepseek-v4-flash` and `deepseek-v4-flash-vision-exp` normalize to
  `deepseek-flash`.
- Multimodal input: every model selection accepts ordered text/image blocks
  from ACP plus TUI clipboard images, dragged or pasted paths/`file://` URLs,
  and image file mentions. Flash, including an unset or `auto` model (which
  routes to `deepseek-flash`), receives images directly; Pro first persists a
  task-aware Flash vision analysis as untrusted User data, including tool snapshots, strips unsupported binary blocks from the
  coding-model request, and fails the complete turn if analysis fails.
- TUI clipboard input: background decoding produces fenced `[Image #N]`
  attachments that survive queueing, queue edits, and submission rejection;
  macOS, Linux, Windows, and WSL have native paths, while headless SSH sessions
  use remote image paths instead. Composer previews and submitted message
  thumbnails use terminal-compatible true-color cells; Enter/click opens a
  zoomable and pannable viewer.
- Streaming: SSE with real-time reasoning/content deltas
- Authentication: `DEEPSEEK_API_KEY` (required)
- HTTP retry: up to 3 retries after the initial send, with exponential backoff and integer/date `Retry-After`; runtime, transport and response recovery share a logical send/wait budget. Same-process endpoint-path and credential digests share 429/503 cooldown.
- Timeout: 30s connect, 120s request, 300s streaming
- `finish_reason=length` → error (response truncated)
- `finish_reason=content_filter` → error (content blocked)

Response mapping:
- `reasoning_content` → `assistant.reasoning.delta` + `provider.replay.updated`
- `content` → `assistant.message.delta`
- `tool_calls` → parsed into `tool.call.requested` events
- a tool-call response without `reasoning_content` → tool call remains executable, with no fabricated replay state
- errors → `error` event + status `failed`

### Agent Loop

The runtime executes a multi-turn agent loop with no implicit turn ceiling.
Explicit `[budget]` dimensions (`max_turns`, `max_tool_calls`,
`max_cost_usd_micros`, `max_wall_time_ms`) are independently optional:

1. Send conversation to DeepSeek (with system prompt + tool schemas)
2. If response calls `report_blocker` with valid arguments → return blocked with the declared blocker (headless exec only)
3. If response contains other tool calls → execute each tool → add results to conversation → next turn
4. If response is a final message → return success
5. If an explicit budget dimension is exhausted → the operation stops with a
   typed `OperationTerminal::Stopped` (exit code 4) after settling the current
   tool and creating a checkpoint; the `session.completed` event carries the
   typed terminal object.

Subagents run the same loop as a child conversation. Synchronous, asynchronous,
and workflow child agents apply one immutable delegation snapshot for the parent
approval/plan mode, active and configured permission profiles, workspace roots,
permission rules, additional working directories, and model selection. A
request-level child model override can replace only the captured model.

Context window management:
- Window size: DeepSeek V4 1M-token context window, compacted at the configured threshold with response reserve
- Compaction threshold: 80% utilization
- Strategy: preserve system message + most recent messages, truncate older history with a marker

### Replay State

`provider.replay.updated` preserves provider-specific context for multi-turn DeepSeek thinking/tool-use flows (`reasoning_content` + tool call IDs). When DeepSeek returns reasoning with a tool call, the next request fully replays that reasoning alongside its assistant tool calls. If DeepSeek omits reasoning for a tool call, Orca executes the call without fabricating replay state. Recorded sessions also restore the latest provider prompt occupancy before a resumed turn; the TUI's typed context revision prevents an older snapshot from replacing a newer legacy context observation, and assistant stream hydration preserves stream-open order without duplicating an identical completed response.

## Configuration

Priority: Environment variables > CLI arguments > config files > defaults.

Config file path: `$ORCA_HOME/config.toml` or `~/.orca/config.toml`. Project overrides can also live at `.orca/config.toml` in the workspace.

Config file fields include `model`, `api_key`, `base_url`, `approval_mode`, permission rules, hooks, MCP servers, and related runtime settings.
