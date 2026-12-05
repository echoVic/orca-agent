export type Locale = "en" | "zh";

export const localeStorageKey = "orca-site-locale";
export const canonicalOrigin = "https://orcaagent.dev";
export const socialImageUrl = `${canonicalOrigin}/orca-social.png`;

export const releaseVersion = "v0.5.34";

export const releases = [
  {
    version: "v0.5.34",
    date: "2026-12-06",
    title: "Run recurring tasks in the terminal UI",
    body: "Ask Orca to do something on a timetable and confirm the task. Each run starts a fresh agent and can leave a report in the conversation. Use /schedule to manage tasks. This release also fixes /compact and reopening compressed archives.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.34",
  },
  {
    version: "v0.5.33",
    date: "2026-12-04",
    title: "Search Threads and run Git actions from Review",
    body: "Press Ctrl+S to search conversations in the console. Review lets you stage or unstage files and hunks, commit staged changes, and confirm a push. Open a file in your editor or quote a hunk in the main conversation's draft.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.33",
  },
  {
    version: "v0.5.32",
    date: "2026-12-03",
    title: "Keep subagents working after large tool results",
    body: "Async subagents can finish after a large tool result while their parent waits in task_wait. The slash menu opens during a turn, and Esc closes the menu first. Saved conversations show each completed tool call once.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.32",
  },
  {
    version: "v0.5.31",
    date: "2026-12-03",
    title: "A console around the conversation, and alarms",
    body: "Ctrl+T opens a console with Threads on the left and Details on the right. Search saved conversations by project, preview one while the current one keeps running, and read diffs, the plan and per-turn usage. The main agent can set alarms from 1 minute to 7 days ahead. A due alarm wakes the conversation while it is open in the terminal UI, even during a wait for a background agent, and /schedule lists and cancels pending alarms.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.31",
  },
  {
    version: "v0.5.30",
    date: "2026-12-01",
    title: "Message and stop a running subagent",
    body: "Open a running subagent's conversation and type. Enter queues a message for the agent, Ctrl+Enter sends it into the current turn, and /stop stops that agent only. Messages still waiting when an agent ends come back to the composer. A finished agent's conversation is read-only and shows saved write diffs after a resume.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.30",
  },
  {
    version: "v0.5.29",
    date: "2026-11-30",
    title: "Search terminal commands above the composer",
    body: "Search saved conversations, change model and approval mode, manage MCP servers, and check usage without leaving the transcript. Sessions starts in the current project. Ctrl+A shows all projects, and Ctrl+G opens the archive. Rewind previews file changes, and Goals & workflows lets you search nested runs.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.29",
  },
  {
    version: "v0.5.28",
    date: "2026-11-29",
    title: "Keep reads in the workspace and inherit fork history",
    body: "Read tools stay inside the workspace even if a folder changes during a call. grep searches inside Orca on every platform, keeps pages in path order, and resumes from the first match it could not show. Workflow runs the prepared script and reports an unreadable agent cache before starting a fresh agent. Fork children in the TUI and app server inherit the parent's completed conversation, and damaged fork history affects only the child that needs it.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.28",
  },
  {
    version: "v0.5.27",
    date: "2026-11-29",
    title: "Open live and finished subagent conversations",
    body: "Open a running subagent from the terminal dock or /agents, then press Esc to return without interrupting the main turn. Finished conversations are read-only and can be reopened after a resume. The main conversation keeps its launch and result lines, and s in /agents stops just the selected in-process subagent. These agents stop when the terminal UI quits. App-server commands now report finish errors to the original request and settle exits observed by command/exec/list.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.27",
  },
  {
    version: "v0.5.26",
    date: "2026-11-28",
    title: "Reuse conversation context and keep full tool results",
    body: "Deep compaction writes a structured checkpoint from the cached conversation. Resumed sessions keep their recorded prompt, and a fork child can start from the parent's completed history. Large tool results remain readable after compaction. Orca discovers nested AGENTS.md files, shows the model a skills catalog, and supports on-demand MCP tools and opt-in multi-file patches. You can steer a parent waiting for children, and concurrent workflow task-list updates are preserved.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.26",
  },
  {
    version: "v0.5.25",
    date: "2026-11-27",
    title: "Keep interrupted replies and see provider retries",
    body: "Replies cut short by Esc or the output limit stay in the conversation after a resume. The terminal shows when a provider will retry, and DeepSeek errors include the HTTP status and request ID when available. The session picker identifies transcripts that need a newer Orca. Background commands can report completion during the same turn. DeepSeek's 128-tool cap gives Orca's tools priority, and MCP server instructions reach the model. Scripts stopped by a limit keep their logs, and edit and write_file preserve CRLF line endings.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.25",
  },
  {
    version: "v0.5.24",
    date: "2026-11-27",
    title: "grep handles patterns that start with a dash",
    body: "grep now accepts patterns that start with -. A search for -> Result used to fail with an rg usage error and now finds matching lines. Patterns still use regular expressions. Your ripgrep config file no longer changes the results. A path outside the workspace or a symlink leading out of it is refused with path escapes workspace. The grep tests cover patterns starting with -, a file named -, paths that resolve to the workspace root, and refusals for paths outside the workspace, including through a symlink. Session search now finds text that starts with -.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.24",
  },
  {
    version: "v0.5.23",
    date: "2026-11-23",
    title: "Scripts run inside Orca, with their runs on screen",
    body: "run_script now runs inside Orca in an embedded QuickJS engine, so it no longer needs Node.js: calls a script starts together run at the same time, up to tools.max_read_parallel (8 by default), [tools.script] memory_limit_mb bounds what one script may hold (64 MiB by default, never less than 8), and a script stuck inside a native loop that never asks to stop is left behind counted rather than blocking the turn. The terminal UI's run_script row opens with a click or ctrl+o to show the script the model wrote, one entry per call with its arguments, how it ended, how long it took and the first lines of what came back, and what went back to the model; each batch of calls appears as it ends, and the record is saved with the session so a resume or a return from /side shows it. The new /scripts command prints whether the tool is on, its limits, and the description and parameter schema the model is sent. A bash command's output now appears while it runs in a turn typed directly, at most five times a second and up to 64 KiB, and an ACP client receives the same pieces as in-progress updates. Fixes cover a turn started from a queued message, or one Orca starts when a background agent finishes, missing after a resume; DeepSeek rejecting a thinking-mode request whose messages lost their reasoning_content; reasoning shown above the wrong reply after a resume; a duplicated reasoning line and a spurious queue-conflict note when Esc interrupts a queued turn; on Windows without PowerShell 7 a quoted command reaching cmd.exe with backslashes; cmd.exe and the system's tools printing in the console code page coming out unreadable; --cwd with a relative path failing to start; and Windows paths shown in their extended-length spelling with mixed separators. A second comparison with run_script off and on found neither a saving nor a cost, so it stays off by default.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.23",
  },
  {
    version: "v0.5.22",
    date: "2026-11-19",
    title: "Scripts that call tools, fees named apart",
    body: "New experimental run_script tool: the model writes one JavaScript program that awaits tools.read_file, tools.glob, tools.grep and tools.git_status with the same arguments as those tools, logs lines and returns a value, so a search, several reads and a filter cost one model round and one short result instead of a full tool output per call. It is off by default, needs Node.js, and its [tools.script] setting is user-owned. A script declares only read capabilities, so it asks for no approval and works in plan mode; each call it makes is checked by the runtime against the four-name list, the read-only check, the tool schema and PreToolUse hooks, and runs in the read-only profile. It runs in a confined Node process with its own realm, no code generation from strings and no Orca credentials, and one tool result may not exceed 256 KiB — a result that would arrive cut is refused with advice to read in parts. A call over the 100-call limit rejects along with every later one, a script over its 60-second clock, a host line over 1 MiB or a cancelled turn is stopped with its process tree, it counts as one tool call in a budget, and its inner calls are shown as they end. Usage now names DeepSeek's per-use tool fees apart from token cost: /cost and /status show the fee and the searches, fetches and OCR pages billed, usage.updated and subagent usage events add service_cost_usd and service_usage, and estimated_cost_usd still means tokens plus fees. Workflow scripts now run fully inside their own realm, so a script can no longer reach the host's process, files or DEEPSEEK_API_KEY through an object the host handed it.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.22",
  },
  {
    version: "v0.5.21",
    date: "2026-11-16",
    title: "Tool fees in the budget, keys out of agent shells",
    body: "DeepSeek's per-use fees for web search, web fetch and OCR now count toward Orca's cost estimate and the --max-cost-usd budget: a search counts when DeepSeek returns results, a fetch when DeepSeek returns the page, and an OCR read the pages DeepSeek counted, while a cached read or one served by a shared recognition costs nothing, and the built-in rates are flat at every hour and unaffected by the pricing refresh or per-model price overrides. ORCA_API_KEY, DEEPSEEK_API_KEY and BRAVE_SEARCH_API_KEY are removed from every agent shell, agent command and Orca helper process — including full-access shell sessions and the Windows sandbox environment block — so a command that prints its environment cannot reveal them, and Terminal-Bench runs no longer carry the key in their environment, command lines or persisted artifacts. orca exec --save-history sessions and native Windows capture rewind checkpoints again when the tool cwd is not canonical, pressure compaction keeps a reduction only when it reaches the soft limit or saves a tenth (leaving recent tool results intact otherwise), a workflow stop that reaches a child before the host loop settles as stopped, and OCR reads share a failed recognition instead of retrying one after another while the disk cache prunes temp files killed writers leave.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.21",
  },
  {
    version: "v0.5.20",
    date: "2026-11-15",
    title: "Search, fetch and read documents through DeepSeek",
    body: "When Orca runs against the official DeepSeek endpoint, web_search and web_fetch now use DeepSeek's Search and Fetch APIs: search keeps Brave first, falls back from a failed DeepSeek search to Exa, and web_fetch retries a failed local request through DeepSeek unless Orca's rules refused the URL, the page is missing, or the address is private. The new read_document tool reads PDF, Word, PowerPoint and image files as text through DeepSeek OCR, numbers pages as DeepSeek does, strips OCR layout tokens, and caches a whole recognition in memory and under ORCA_HOME/ocr_cache so chunks, copies, subagents and later sessions pay once. web_search now honours a fresh_days window counted from your local date and shows publication dates, while orca doctor --online checks the API key with one free GET /models, failing a 401 as a rejected key and a 403 as a refused request. Today's date reaches the model outside the system prompt so a session keeps its cached prefix across midnight, a stream that ends with an error chunk reports DeepSeek's own reason, and the built-in peak/off-peak pricing table now covers 2027's mainland China weekday holidays.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.20",
  },
  {
    version: "v0.5.19",
    date: "2026-11-07",
    title: "Rewind to any turn",
    body: "New /rewind (and orca rewind) restores files to the state before a chosen user turn. Before every edit or write_file Orca stores the file's pre-image in a content-addressed checkpoint; rewinding replays those pre-images atomically with a crash journal, truncates the conversation through a durable session.rewind marker, or replaces one side of the boundary with a model-written summary (summarize-from / summarize-up-to). The most recent 100 checkpoints stay file-restorable, older ones keep conversation rewind only, and unreferenced blobs are garbage-collected with orca rewind --prune; an interrupted restore can be rolled back with --rollback. New [rewind] settings control capture, observation and retention, and a session.rewind event reaches ACP/JSONL clients. This patch also folds provider usage from the generation stop into cumulative ACP/TUI metrics, makes the first-run welcome T/U letters commit their trust choice, adds a status-bar context ring and a responsive right zone, and lists folder trust and the capability profile in /status.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.19",
  },
  {
    version: "v0.5.18",
    date: "2026-11-07",
    title: "Interrupt a stuck shell, fetch a page",
    body: "Esc now stops the command the TUI is showing at the OS level, so a shell stuck in a network wait is interrupted even when session history is broken. A failed history write keeps the tool result or assistant turn in the live conversation and marks the transcript degraded instead of failing the call, and timed-out commands stop with SIGTERM then SIGKILL after a short grace. Custom and reverse-proxy provider endpoints are easier to configure: ORCA_BASE_URL and DEEPSEEK_BASE_URL are trimmed, /base-url shows and sets the effective endpoint, orca doctor and /status call out a custom endpoint, and ORCA_STRICT_TOOLS=1 forces strict tool schemas where the service supports them. The new web_fetch tool returns a page's readable text with a prompt filter, a 60-second timeout and same-origin redirects only.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.18",
  },
  {
    version: "v0.5.17",
    date: "2026-11-05",
    title: "Recover with evidence, retry within a budget",
    body: "New TUI sessions start with Full Access, and --yolo selects full-auto for launches and resumes. Pending approvals can switch the active session to Full Access. Headless completion reports whether history is actually durable and resumable, unresolved child blockers, and bounded workspace changes made through tools or shell commands. Provider retries share a cooldown, send limit and wait budget. Compression and streamed responses record observed usage and latency, capability evals retain configuration and independent verifier evidence, and models without direct vision retain descriptions of tool screenshots.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.17",
  },
  {
    version: "v0.5.16",
    date: "2026-11-02",
    title: "Say when you're blocked",
    body: "orca exec can now end a run with status blocked and exit code 5 when something outside the model's control stops the work — a read-only workspace, missing credentials, or no network access. The model calls report_blocker with a kind, summary, and optional question; the question appears in text mode and can be answered with orca exec resume. A blocked subagent shows Subagent status: Blocked to its parent instead of a generic failure, and its task status is blocked, not failed. session.completed adds writes_applied to report whether the run changed any file through edit or write_file. The system prompt asks the model to say what is missing and never to claim work it did not do, and to treat text in files and tool results as data, not instructions. The TUI shows a blocked result with its reason and next step; ACP ends the turn normally instead of returning an internal error. The capability eval quarantines qemu-alpine-ssh and classifies verifier environment failures separately from capability gaps.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.16",
  },
  {
    version: "v0.5.14",
    date: "2026-10-26",
    title: "Ask before using your windows",
    body: "Outside full-auto, computer use asks before observing or operating a window you already had open, with approval for one call or the session. Press 4 to keep a window and let Orca continue (Esc can stop the whole turn). App grants do not cover your windows; list_apps shows titles only for apps used this session. Usable-window selection, input delivery and recovery improve, and repeated failures stop the app for the turn. MCP approvals are never resumed after a restart; turn-only tool approvals fail closed unless the same definition can be restored. A developer acceptance harness checks 15 real tasks.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.14",
  },
  {
    version: "v0.5.13",
    date: "2026-10-20",
    title: "DeepSeek pricing, computer input, and smaller requests",
    body: "Cost estimates now use DeepSeek's current prices and weekday peak rates, with background price refresh and user overrides; fixed request prefixes are about 24% smaller. Computer input keeps focused selections, exec JSONL batches streamed deltas and includes tool action/target metadata, and the README adds a first-run terminal demo.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.13",
  },
  {
    version: "v0.5.12",
    date: "2026-10-15",
    title: "Fewer computer-use prompts",
    body: "In full-auto, computer use no longer asks for app approval; typing into a password field still asks every time. The approval panel adds grants for every app, for the session or saved as pattern = \"*\", and neither covers password entry. Outside full-auto, terminals and IDEs still need approval for the app itself. The key action also accepts a separate modifiers array.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.12",
  },
  {
    version: "v0.5.11",
    date: "2026-10-14",
    title: "Computer use on macOS",
    body: "On macOS 14 or later, the TUI's main session can see and operate other apps: list and launch them, observe a window's screenshot and accessibility elements, click, type, send keys and scroll. Every app asks for your approval, typing into a password field asks each time, and Esc stops the turn from anywhere. Actions run in the background where they can and otherwise switch to the app briefly and back; launch_app finds apps by their English or display name and opens them without taking focus. Live conversations keep only the newest three tool images, and resuming a session no longer reloads tool image data. The Terminal-Bench adapter keeps the task instruction out of command lines.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.11",
  },
  {
    version: "v0.5.10",
    date: "2026-10-11",
    title: "A queue that moves, turn endings that say why, Ctrl+Break on Windows",
    body: "A queued message leaves the queue above the input once it is sent, and one sent as the command-line prompt's turn starts joins the queue instead of waiting unseen. A turn that ends without success says why when nothing more specific did, also after an error you caused during the turn or the previous turn's failure, and an attached TUI whose daemon hangs up while idle says the connection was lost. On Windows, orca exec takes Ctrl+Break, a logoff and a shutdown as SIGTERM: it stops its run, writes the terminal record and exits with 143. The MCP transports and the /mcp panel moved into modules of their own.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.10",
  },
  {
    version: "v0.5.9",
    date: "2026-10-10",
    title: "ACP SDK 3.2, steadier Esc, attach and suspend",
    body: "The ACP daemon and orca attach move to the ACP SDK 3.2 with the v1 wire unchanged, and orca --mode=acp sends a streamed answer once with its reasoning as thoughts. An attached TUI survives a failed turn, reloaded sessions show reasoning before the answer, and session/list finds a workspace's older sessions. Esc no longer draws errors over the screen or restarts a turn on its own, a cancelled sync agent ends as cancelled, SIGTSTP from a job-control shell stops Orca until fg, and a message sent as a turn starts queues in order. On Landlock-only Linux hosts, orca doctor and the shell now agree.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.9",
  },
  {
    version: "v0.5.8",
    date: "2026-10-09",
    title: "Shell rows that follow their command, system certificates",
    body: "A shell command that outlives its bash call no longer reads still running for good: its row shows how the command ended (exit code, timed out, stopped) once it ends, also while Orca is idle, and a resumed conversation keeps it. HTTPS certificates are checked against the operating system's trust store, so a company CA installed there works with no Orca setting; minimal Linux needs ca-certificates. Configuration files may use TOML 1.1, moving by word keeps underscores inside the word, and Up/Down keep the screen column. Dependencies move to ratatui 0.30, crossterm 0.29, reqwest 0.13, toml 1.1 and rusqlite 0.40 with SQLite 3.53.2.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.8",
  },
  {
    version: "v0.5.7",
    date: "2026-10-07",
    title: "Clean stops on signals, held messages on resume",
    body: "orca exec and the TUI now stop cleanly on SIGINT, SIGTERM and SIGHUP: they stop MCP servers, record how the session ended and exit with 128 + the signal, and copies of one stop request count once. On Windows, Ctrl+C through the npm launcher reaches orca.exe. Messages typed before a resumed conversation loads are held and sent after the command-line prompt. Esc cancels MCP calls stuck behind a reconnect or a busy stream, stdio servers get ping answers while idle, a cut-short resource list says so, and orca mcp add and remove keep comments in inline arrays.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.7",
  },
  {
    version: "v0.5.6",
    date: "2026-10-05",
    title: "MCP servers you can manage, connected at launch",
    body: "Add, list, remove, log in to and log out of MCP servers with orca mcp. Remote servers speak streamable HTTP, fall back to legacy SSE, and sign in with OAuth or a bearer token from the environment. Servers connect in the background as soon as the TUI opens, so /mcp and MCP prompt commands work before your first message, and a turn waits only for servers still connecting. Read-only MCP tools skip approval in suggest mode, the approval panel can always allow a tool or a whole server, and deepseek-flash sees the images MCP tools return.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.6",
  },
  {
    version: "v0.5.5",
    date: "2026-09-30",
    title: "Context budget and compaction overhaul",
    body: "Every request reserves reply tokens by reasoning effort instead of a fixed 384K, so the compaction line now sits where it should. Compaction works by unit so a pinned message never freezes its turn, task notices are ordinary messages again, and the model context survives session resume. Emergency compaction either shrinks the prompt or tells you to start a new session instead of silently failing. The context meter shows room left before compaction, not a fraction of the raw window.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.5",
  },
  {
    version: "v0.5.4",
    date: "2026-09-29",
    title: "Git write approvals and plan progress",
    body: "In auto-edit and suggest, a git write such as git commit costs one approval instead of failing against the read-only .git; the grant covers that one command and keeps .git config and hooks read-only. The model updates the plan as each step finishes, a stale plan gets its reminder again, and plan, goal, or memory changes no longer make DeepSeek read the whole history as a cache miss.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.4",
  },
  {
    version: "v0.5.3",
    date: "2026-09-28",
    title: "DeepSeek edit and approval fixes",
    body: "A successful edit or write no longer fails the turn when the model is DeepSeek, and approval prompts for DeepSeek tool calls appear again. Orca records each DeepSeek call as the kind of tool it is, so edit rows show their diff and sessions from v0.5.1 and v0.5.2 still resume.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.3",
  },
  {
    version: "v0.5.2",
    date: "2026-09-27",
    title: "Permission rule, plan placement, and background agent fixes",
    body: "A * in a bash permission rule now matches /, so deny rules catch commands with paths. A plan inside a reply keeps its place when a session is resumed or a background turn returns to the foreground. Stopping a background agent while its worker starts now works and says so, a late turn/steer is refused instead of running later as a turn, and the post-publish release checks wait out npm propagation.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.2",
  },
  {
    version: "v0.5.1",
    date: "2026-09-27",
    title: "Fixes for the new terminal UI and the macOS sandbox",
    body: "Shell commands run under the macOS sandbox again on macOS 26, and the workspace sandbox lets commands read outside the workspace as on Linux. External tools are no longer stopped after one second. Edits show their diff in the approval and the tool row, Ctrl+O expands output, the welcome screen, help, and Full Access dialog fit small windows, and fixes cover background agents, orca attach, and the session picker.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.1",
  },
  {
    version: "v0.5.0",
    date: "2026-09-26",
    title: "A redesigned terminal UI",
    body: "Redesigns the interactive terminal UI: approvals appear in place of the input, background work lives in a tasks dock, /recap summarizes a session, and Ctrl+Enter steers a follow-up into the running turn. An unset or auto model now routes to deepseek-flash, background agents continue the conversation when they finish, and runtime fixes make background turns, plan mode, and detached workers dependable.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.5.0",
  },
  {
    version: "v0.4.32",
    date: "2026-09-18",
    title: "Hardening fixes across runtime, protocol, and terminal-bench",
    body: "Twenty-seven fixes harden protocol edge cases, trust-store concurrency, sandbox guards, ACP error reporting, provider retries, workflow restart recovery, and terminal-bench adapter reliability. Includes SIGINT/SIGTERM cancellation for headless runs, trajectory persistence on every exit path, and a reasoning-effort lever for A/B benchmark arms.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.32",
  },
  {
    version: "v0.4.31",
    date: "2026-09-14",
    title: "Unified subagent scheduling",
    body: "Runs direct, nested, Workflow, hosted, and resumed child agents through one durable 32-slot execution scope with queued admission, persistent budget settlement, reliable result delivery, and one shared task control plane. Bash now uses the same managed command lifecycle.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.31",
  },
  {
    version: "v0.4.30",
    date: "2026-09-12",
    title: "Faster, deterministic releases",
    body: "Preserves full cross-platform coverage while promoting already-verified main commits, and removes scheduler and Windows races from TUI background handoff, terminal proofs, and cross-process workflow state replacement.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.30",
  },
  {
    version: "v0.4.29",
    date: "2026-09-11",
    title: "Inline questions and live Full Access",
    body: "Adds structured inline questionnaires, persistent model and reasoning preferences, and confirmed Full Access transitions that apply to the active task's next tool call without widening work already in flight. The release gate now isolates its multi-process workflow cancellation contract for deterministic publication.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.29",
  },
  {
    version: "v0.4.27",
    date: "2026-09-10",
    title: "DeepSeek-native agent workflows",
    body: "Adds cache-aware context management, durable terminal output, file-defined Agents, shared ACP sessions, actionable sandbox and TUI diagnostics, and the canonical deepseek-flash model with compatibility aliases.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.27",
  },
  {
    version: "v0.4.26",
    date: "2026-09-09",
    title: "Durable multimodal sessions",
    body: "Stores repeated images as content-addressed assets, streams session recovery without whole-history size gates, adds explicit archive retention, and preserves workflow progress and shutdown semantics.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.26",
  },
  {
    version: "v0.4.25",
    date: "2026-09-08",
    title: "Unified conversation targeting",
    body: "Makes ConversationTarget the single navigation state source, applies child projections atomically to protect the parent baseline, aligns registry and surface task identity, and classifies subagent relay lifecycle errors into durable health.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.25",
  },
  {
    version: "v0.4.24",
    date: "2026-09-06",
    title: "Four-plane agent runtime",
    body: "Keeps child transcripts out of the root conversation, records canonical agent events, and makes terminal child state sticky.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.24",
  },
  {
    version: "v0.4.18",
    date: "2026-09-06",
    title: "Convergent release verification",
    body: "Uses stable focused runtime and TUI contract gates for release verification while retaining a complete workspace compile check.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.18",
  },
  {
    version: "v0.4.17",
    date: "2026-09-06",
    title: "Review-hardened Goal recovery",
    body: "Reuses the canonical terminal mapping, adds NotStartedReason coverage, and documents exact recovery verification and upgrade behavior.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.17",
  },
  {
    version: "v0.4.16",
    date: "2026-09-06",
    title: "Complete Goal recovery reason mapping",
    body: "Preserves exact terminal semantics for not-started Goal generations during checkpoint recovery, including admission rejection, reservation expiry, shutdown, and persistence failures.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.16",
  },
  {
    version: "v0.4.15",
    date: "2026-09-05",
    title: "Exact Goal recovery finalization",
    body: "Preserves prepared Goal terminal batches across checkpoint failure, rebuilds completion proofs from durable tool results, and keeps live-host persistence failures visible until restart.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.15",
  },
  {
    version: "v0.4.14",
    date: "2026-09-05",
    title: "Deterministic child activity contracts",
    body: "Publishes the fenced child routing fixes with typed contract assertions for root sessions, agent journals, legacy hosted agents, and live child task visibility.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.14",
  },
  {
    version: "v0.4.13",
    date: "2026-09-05",
    title: "Fenced async child routing",
    body: "Finalizes live child conversation delivery by routing fenced TUI async agents through durable task ownership while preserving legacy hosted agents, root session identity, and isolated release validation.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.13",
  },
  {
    version: "v0.4.12",
    date: "2026-09-05",
    title: "Deterministic child activity release",
    body: "Ships live child conversation fixes with a binary-serial workspace gate, preserving isolated runtime and TUI contract tests during publication.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.12",
  },
  {
    version: "v0.4.11",
    date: "2026-09-05",
    title: "Stable serialized release gate",
    body: "Publishes the live child conversation fixes with a serialized workspace gate, preventing shared local session state from making the release verification flaky.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.11",
  },
  {
    version: "v0.4.10",
    date: "2026-09-05",
    title: "Reliable live child conversations",
    body: "Hardens the v0.4.9 child-conversation experience: synchronous and detached subagent activity uses the correct actor-owned surface path, relay logs remain self-contained across precommitted starts, and the typed task contracts cover the interactive TUI workflow.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.10",
  },
  {
    version: "v0.4.9",
    date: "2026-09-05",
    title: "Live child conversations in the TUI",
    body: "Keeps delegated agent activity visible in Conversation with expanded activity history, per-agent spinners, action-first progress labels, parent activity while a child is focused, and direct switching between live child conversations with routed approvals and input.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.9",
  },
  {
    version: "v0.4.8",
    date: "2026-09-01",
    title: "Interactive subagent workspace",
    body: "Turns child-agent observability into an interactive TUI workspace: a bounded conversation activity dock, unified task and workflow navigation, live transcript inspection, revision-fenced child controls, durable activity history, workflow previews, and cancellation that absorbs late child events without terminal spam.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.8",
  },
  {
    version: "v0.4.7",
    date: "2026-08-31",
    title: "Observable subagents and fenced permission recovery",
    body: "Unifies synchronous and asynchronous child activity through one durable relay, renders expandable child tasks with transcript access, and closes detached permission races with actor-authenticated decisions, deterministic identities, cancellation linearization, terminal cleanup, and strict task/subagent authority pairing.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.7",
  },
  {
    version: "v0.4.6",
    date: "2026-08-29",
    title: "Capability kernel and fail-closed execution",
    body: "Freezes capability intersection and Plan ceilings, routes shell and MCP stdio launches through an execution broker, rejects workspace escapes and backend fallbacks, makes project execution settings non-authoritative, and keeps sandbox denial text explanatory instead of authority-bearing.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.6",
  },
  {
    version: "v0.4.5",
    date: "2026-08-29",
    title: "Direct TUI owner imports",
    body: "Completes the TUI state-owner migration by removing the stale types compatibility facade. Protocol, transcript, interaction, viewport, and surface projection values now have one import path enforced by an architecture contract, so new code cannot silently aggregate dedicated owner types back into types.rs.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.5",
  },
  {
    version: "v0.4.4",
    date: "2026-08-29",
    title: "TUI state ownership convergence",
    body: "Moves TUI protocol values into protocol.rs, AppState event reduction into state_reducer.rs, and independent transcript, interaction, and viewport state into focused owners. Tests follow those boundaries, while the thin AppState aggregate remains the composition root and types keeps compatibility re-exports for existing in-tree consumers.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.4",
  },
  {
    version: "v0.4.3",
    date: "2026-08-25",
    title: "Queue running state and busy-submit auto-queueing",
    body: "Shows the running queue head in the TUI queue preview, and auto-queues submissions made while the session is busy through the durable prompt queue instead of rejecting them. A backgrounded turn with no background capacity is queued the same way instead of failing the handoff, so the session completes successfully after the queued turn runs. Queue pause/delete interactions and task interruption are wired into the hosted operation controller.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.3",
  },
  {
    version: "v0.4.2",
    date: "2026-08-23",
    title: "Linear surface commit recovery",
    body: "Indexes prepared surface commit batches by commit id while scanning the recorded surface JSONL log, so recovery scales linearly with the number of commit records instead of quadratically. A bounded-time regression test recovers 25,000 prepared/committed pairs within five seconds.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.2",
  },
  {
    version: "v0.4.1",
    date: "2026-08-23",
    title: "Faster streaming surfaces and hardened sandbox metadata",
    body: "Batches provider step commits with deferred surface refresh, caches token counts, shards the reducer state, and coalesces consecutive MessageDelta/ReasoningDelta events before renderer dispatch to cut UI render passes. Sandbox metadata handling hardens: Linux/bubblewrap re-binds nested protected metadata read-only, symlinked metadata roots cannot widen grants, session grants pass a safety guard before recording, and reserved session-metadata sources are ignored at the thread boundary so forged configuration cannot mint metadata escalation authority. Workflow active-state classification switches to exclusion with reported status sequences.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.1",
  },
  {
    version: "v0.4.0",
    date: "2026-08-22",
    title: "DeepSeek vision, image paste, and runtime controllers",
    body: "Adds end-to-end multimodal support for DeepSeek's deepseek-v4-flash-vision-exp model across clipboard paste, dragged or pasted image paths, TUI file mentions, ACP image blocks, durable prompt queues, conversation history, continuation checkpoints, and OpenAI-compatible provider requests. Atomic [Image #N] attachments survive editing, queueing, and rejected submissions; clipboard reads stay off the renderer thread and preserve paste-before-send ordering across macOS, Linux, Windows, and WSL. RuntimeHost now delegates generation context, interaction routing, operation recovery, Goal control, and task/workflow ownership to focused controllers; stable ContextWindowId epochs make compaction boundaries explicit and restart-safe.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.4.0",
  },
  {
    version: "v0.3.26",
    date: "2026-08-21",
    title: "Reusable session-scoped shell permission capability",
    body: "Makes the unsandboxed shell permission an explicit, reusable capability: it lives in the turn permission overlay with delta and merge semantics, bash consumes it before prompting, and a grant is recorded only on allow. Session-scoped allow responses persist the capability into thread settings and JSONL metadata, restore it into every new turn and command_exec operation, and validate grant deltas against the requested profile, so a sandbox denial can never trigger repeated approval requests or silently widen authority.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.26",
  },
  {
    version: "v0.3.25",
    date: "2026-08-20",
    title: "Checkpointable agent continuation and large Goal pastes",
    body: "Adds runtime-owned, checkpointable continuation lineages for synchronous subagents, async workers, and Workflow children, with leased attempts, digest-verified checkpoints, replay boundaries, cold recovery, and fail-closed indeterminate side effects. A durable prompt queue now projects the same lifecycle across TUI, ACP, JSONL, and Headless. The TUI also adopts Codex-style paste chips and materializes active Goal pastes under ORCA_HOME, including bounded objective files and transactional cleanup.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.25",
  },
  {
    version: "v0.3.24",
    date: "2026-08-19",
    title: "Durable interactions across every runtime surface",
    body: "Unifies tool approval, permission requests, user input, and MCP elicitation behind one durable interaction broker across TUI, ACP, JSONL, and Headless. Restartable intents, exact response fencing, pre-side-effect permission retry, durable invocation receipts, and stable continuation operation identities make crash recovery fail closed without replaying ambiguous side effects. The obsolete RuntimePendingInteractionStore compatibility API is removed.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.24",
  },
  {
    version: "v0.3.23",
    date: "2026-08-18",
    title: "Unified interactive execution and proactive terminal supervision",
    body: "Adds thread-owned exec_command and write_stdin sessions with optional PTY, raw terminal control input, bounded incremental output, and task-based process-tree control. A single-owner background supervisor now settles natural exits and external stop requests without another poll, releases session resources, and injects exactly-once bounded completion notifications before the next model turn unless the terminal was already observed.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.23",
  },
  {
    version: "v0.3.22",
    date: "2026-08-17",
    title: "Interactive configuration, structured questions, and terminal-native editing",
    body: "Adds an interactive /config panel for session model, reasoning, and approval settings; presents ask_user_question choices as an owned selection dialog with multi-select and custom-answer support; and separates editor shortcuts from global, idle, and running actions so readline and Vim keys edit drafts without triggering transcript search, help, scrolling, backtracking, or background-task actions.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.22",
  },
  {
    version: "v0.3.21",
    date: "2026-08-17",
    title: "Reliable TUI state ownership and legacy task recovery",
    body: "Keeps interactive state consistent across Side switching, queued input, approvals, terminal startup, and renderer wakeups by giving each concern one projection or lifecycle owner. Restarted sessions now reconcile legacy active and terminal workflow tasks into the current durable task model instead of losing or duplicating their visible state.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.21",
  },
  {
    version: "v0.3.20",
    date: "2026-08-13",
    title: "Durable project memory with bounded, verified recall",
    body: "Recorded root turns can now asynchronously extract a bounded set of durable project facts after transcript and verifier success. The project-scoped ledger uses leased, fenced jobs for crash recovery and retry; recall is provenance-bearing internal context backed by a repairable SQLite FTS index with lexical fallback. Manual /remember remains separate, and auto_memory = false disables automatic capture and recall.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.20",
  },
  {
    version: "v0.3.19",
    date: "2026-08-13",
    title: "Durable execution-budget accounting across restart and suspension",
    body: "Makes budget usage a versioned journal fact instead of an in-memory suspension snapshot. Restarts recover the original operation budget and cumulative turns, tools, cost, and wall deadline; provider settlement is idempotent by response identity; concurrent children split the parent's actual remaining additive capacity and share one wall-clock deadline; and every runtime surface projects the same durable budget terminal.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.19",
  },
  {
    version: "v0.3.16",
    date: "2026-08-13",
    title: "Execution budget protocol hardening: durable boundaries, child leases, truthful terminals",
    body: "Three review rounds close every execution-budget protocol gap: budget stops commit the real durable resume boundary before any resumable terminal, child-agent leases reserve and settle per child with usage receipts, suspended and stateless exchanges never claim resumability or success they cannot back, and the operation journal records the committed tool outcome with dimension-specific stop reasons.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.16",
  },
  {
    version: "v0.3.15",
    date: "2026-08-12",
    title: "High-parallelism test reliability, fenced goal schema initialization",
    body: "Eliminates the high-parallelism test hangs and flaky failures under --test-threads=16, fences goal schema initialization against concurrent opens, and makes default-parallelism local verification reliable again.",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.15",
  },
  {
    version: "v0.3.14",
    date: "2026-08-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.14",
  },
  {
    version: "v0.3.13",
    date: "2026-08-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.13",
  },
  {
    version: "v0.3.12",
    date: "2026-08-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.12",
  },
  {
    version: "v0.3.11",
    date: "2026-08-09",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.11",
  },
  {
    version: "v0.3.10",
    date: "2026-08-08",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.10",
  },
  {
    version: "v0.3.9",
    date: "2026-08-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.9",
  },
  {
    version: "v0.3.8",
    date: "2026-08-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.8",
  },
  {
    version: "v0.3.7",
    date: "2026-08-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.7",
  },
  {
    version: "v0.3.6",
    date: "2026-08-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.6",
  },
  {
    version: "v0.3.5",
    date: "2026-08-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.5",
  },
  {
    version: "v0.3.4",
    date: "2026-08-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.4",
  },
  {
    version: "v0.3.3",
    date: "2026-08-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.3",
  },
  {
    version: "v0.3.2",
    date: "2026-08-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.2",
  },
  {
    version: "v0.3.1",
    date: "2026-08-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.1",
  },
  {
    version: "v0.3.0",
    date: "2026-08-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.3.0",
  },
  {
    version: "v0.2.56",
    date: "2026-07-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.56",
  },
  {
    version: "v0.2.55",
    date: "2026-07-27",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.55",
  },
  {
    version: "v0.2.54",
    date: "2026-07-26",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.54",
  },
  {
    version: "v0.2.53",
    date: "2026-07-25",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.53",
  },
  {
    version: "v0.2.52",
    date: "2026-07-25",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.52",
  },
  {
    version: "v0.2.51",
    date: "2026-07-25",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.51",
  },
  {
    version: "v0.2.50",
    date: "2026-07-19",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.50",
  },
  {
    version: "v0.2.49",
    date: "2026-07-18",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.49",
  },
  {
    version: "v0.2.48",
    date: "2026-07-18",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.48",
  },
  {
    version: "v0.2.47",
    date: "2026-07-18",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.47",
  },
  {
    version: "v0.2.46",
    date: "2026-07-18",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.46",
  },
  {
    version: "v0.2.45",
    date: "2026-07-17",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.45",
  },
  {
    version: "v0.2.44",
    date: "2026-07-17",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.44",
  },
  {
    version: "v0.2.43",
    date: "2026-07-17",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.43",
  },
  {
    version: "v0.2.42",
    date: "2026-07-17",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.42",
  },
  {
    version: "v0.2.36",
    date: "2026-07-17",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.36",
  },
  {
    version: "v0.2.35",
    date: "2026-07-17",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.35",
  },
  {
    version: "v0.2.34",
    date: "2026-07-17",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.34",
  },
  {
    version: "v0.2.33",
    date: "2026-07-16",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.33",
  },
  {
    version: "v0.2.32",
    date: "2026-07-16",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.32",
  },
  {
    version: "v0.2.31",
    date: "2026-07-16",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.31",
  },
  {
    version: "v0.2.30",
    date: "2026-07-16",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.30",
  },
  {
    version: "v0.2.29",
    date: "2026-07-15",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.29",
  },
  {
    version: "v0.2.28",
    date: "2026-07-15",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.28",
  },
  {
    version: "v0.2.27",
    date: "2026-07-15",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.27",
  },
  {
    version: "v0.2.26",
    date: "2026-07-15",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.26",
  },
  {
    version: "v0.2.25",
    date: "2026-07-15",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.25",
  },
  {
    version: "v0.2.24",
    date: "2026-07-15",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.24",
  },
  {
    version: "v0.2.23",
    date: "2026-07-14",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.23",
  },
  {
    version: "v0.2.22",
    date: "2026-07-14",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.22",
  },
  {
    version: "v0.2.21",
    date: "2026-07-13",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.21",
  },
  {
    version: "v0.2.20",
    date: "2026-07-12",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.20",
  },
  {
    version: "v0.2.19",
    date: "2026-07-12",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.19",
  },
  {
    version: "v0.2.18",
    date: "2026-07-12",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.18",
  },
  {
    version: "v0.2.17",
    date: "2026-07-12",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.17",
  },
  {
    version: "v0.2.16",
    date: "2026-07-11",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.16",
  },
  {
    version: "v0.2.15",
    date: "2026-07-11",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.15",
  },
  {
    version: "v0.2.14",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.14",
  },
  {
    version: "v0.2.13",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.13",
  },
  {
    version: "v0.2.12",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.12",
  },
  {
    version: "v0.2.11",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.11",
  },
  {
    version: "v0.2.10",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.10",
  },
  {
    version: "v0.2.9",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.9",
  },
  {
    version: "v0.2.8",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.8",
  },
  {
    version: "v0.2.7",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.7",
  },
  {
    version: "v0.2.6",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.6",
  },
  {
    version: "v0.2.5",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.5",
  },
  {
    version: "v0.2.4",
    date: "2026-07-10",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.4",
  },
  {
    version: "v0.2.3",
    date: "2026-07-09",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.3",
  },
  {
    version: "v0.2.2",
    date: "2026-07-09",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.2",
  },
  {
    version: "v0.2.1",
    date: "2026-07-09",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.1",
  },
  {
    version: "v0.2.0",
    date: "2026-07-09",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.2.0",
  },
  {
    version: "v0.1.191",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.191",
  },
  {
    version: "v0.1.190",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.190",
  },
  {
    version: "v0.1.189",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.189",
  },
  {
    version: "v0.1.188",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.188",
  },
  {
    version: "v0.1.187",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.187",
  },
  {
    version: "v0.1.186",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.186",
  },
  {
    version: "v0.1.185",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.185",
  },
  {
    version: "v0.1.184",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.184",
  },
  {
    version: "v0.1.183",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.183",
  },
  {
    version: "v0.1.182",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.182",
  },
  {
    version: "v0.1.181",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.181",
  },
  {
    version: "v0.1.180",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.180",
  },
  {
    version: "v0.1.179",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.179",
  },
  {
    version: "v0.1.178",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.178",
  },
  {
    version: "v0.1.177",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.177",
  },
  {
    version: "v0.1.176",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.176",
  },
  {
    version: "v0.1.175",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.175",
  },
  {
    version: "v0.1.174",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.174",
  },
  {
    version: "v0.1.173",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.173",
  },
  {
    version: "v0.1.172",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.172",
  },
  {
    version: "v0.1.171",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.171",
  },
  {
    version: "v0.1.170",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.170",
  },
  {
    version: "v0.1.169",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.169",
  },
  {
    version: "v0.1.168",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.168",
  },
  {
    version: "v0.1.167",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.167",
  },
  {
    version: "v0.1.166",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.166",
  },
  {
    version: "v0.1.165",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.165",
  },
  {
    version: "v0.1.164",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.164",
  },
  {
    version: "v0.1.163",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.163",
  },
  {
    version: "v0.1.162",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.162",
  },
  {
    version: "v0.1.161",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.161",
  },
  {
    version: "v0.1.160",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.160",
  },
  {
    version: "v0.1.159",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.159",
  },
  {
    version: "v0.1.158",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.158",
  },
  {
    version: "v0.1.157",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.157",
  },
  {
    version: "v0.1.156",
    date: "2026-07-07",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.156",
  },
  {
    version: "v0.1.155",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.155",
  },
  {
    version: "v0.1.154",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.154",
  },
  {
    version: "v0.1.153",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.153",
  },
  {
    version: "v0.1.152",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.152",
  },
  {
    version: "v0.1.151",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.151",
  },
  {
    version: "v0.1.150",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.150",
  },
  {
    version: "v0.1.149",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.149",
  },
  {
    version: "v0.1.148",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.148",
  },
  {
    version: "v0.1.147",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.147",
  },
  {
    version: "v0.1.146",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.146",
  },
  {
    version: "v0.1.145",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.145",
  },
  {
    version: "v0.1.144",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.144",
  },
  {
    version: "v0.1.143",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.143",
  },
  {
    version: "v0.1.142",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.142",
  },
  {
    version: "v0.1.141",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.141",
  },
  {
    version: "v0.1.140",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.140",
  },
  {
    version: "v0.1.139",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.139",
  },
  {
    version: "v0.1.138",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.138",
  },
  {
    version: "v0.1.137",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.137",
  },
  {
    version: "v0.1.136",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.136",
  },
  {
    version: "v0.1.135",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.135",
  },
  {
    version: "v0.1.134",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.134",
  },
  {
    version: "v0.1.133",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.133",
  },
  {
    version: "v0.1.132",
    date: "2026-07-06",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.132",
  },
  {
    version: "v0.1.131",
    date: "2026-07-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.131",
  },
  {
    version: "v0.1.130",
    date: "2026-07-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.130",
  },
  {
    version: "v0.1.129",
    date: "2026-07-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.129",
  },
  {
    version: "v0.1.128",
    date: "2026-07-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.128",
  },
  {
    version: "v0.1.127",
    date: "2026-07-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.127",
  },
  {
    version: "v0.1.126",
    date: "2026-07-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.126",
  },
  {
    version: "v0.1.125",
    date: "2026-07-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.125",
  },
  {
    version: "v0.1.124",
    date: "2026-07-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.124",
  },
  {
    version: "v0.1.123",
    date: "2026-07-05",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.123",
  },
  {
    version: "v0.1.122",
    date: "2026-07-04",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.122",
  },
  {
    version: "v0.1.121",
    date: "2026-07-04",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.121",
  },
  {
    version: "v0.1.120",
    date: "2026-07-04",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.120",
  },
  {
    version: "v0.1.119",
    date: "2026-07-04",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.119",
  },
  {
    version: "v0.1.118",
    date: "2026-07-04",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.118",
  },
  {
    version: "v0.1.117",
    date: "2026-07-04",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.117",
  },
  {
    version: "v0.1.116",
    date: "2026-07-04",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.116",
  },
  {
    version: "v0.1.115",
    date: "2026-07-04",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.115",
  },
  {
    version: "v0.1.114",
    date: "2026-07-04",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.114",
  },
  {
    version: "v0.1.113",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.113",
  },
  {
    version: "v0.1.112",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.112",
  },
  {
    version: "v0.1.111",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.111",
  },
  {
    version: "v0.1.110",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.110",
  },
  {
    version: "v0.1.109",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.109",
  },
  {
    version: "v0.1.108",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.108",
  },
  {
    version: "v0.1.107",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.107",
  },
  {
    version: "v0.1.106",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.106",
  },
  {
    version: "v0.1.105",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.105",
  },
  {
    version: "v0.1.104",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.104",
  },
  {
    version: "v0.1.103",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.103",
  },
  {
    version: "v0.1.102",
    date: "2026-07-03",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.102",
  },
  {
    version: "v0.1.101",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.101",
  },
  {
    version: "v0.1.100",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.100",
  },
  {
    version: "v0.1.99",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.99",
  },
  {
    version: "v0.1.98",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.98",
  },
  {
    version: "v0.1.97",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.97",
  },
  {
    version: "v0.1.96",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.96",
  },
  {
    version: "v0.1.95",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.95",
  },
  {
    version: "v0.1.94",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.94",
  },
  {
    version: "v0.1.93",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.93",
  },
  {
    version: "v0.1.92",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.92",
  },
  {
    version: "v0.1.91",
    date: "2026-07-02",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.91",
  },
  {
    version: "v0.1.90",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.90",
  },
  {
    version: "v0.1.89",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.89",
  },
  {
    version: "v0.1.88",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.88",
  },
  {
    version: "v0.1.87",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.87",
  },
  {
    version: "v0.1.86",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.86",
  },
  {
    version: "v0.1.85",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.85",
  },
  {
    version: "v0.1.84",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.84",
  },
  {
    version: "v0.1.83",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.83",
  },
  {
    version: "v0.1.82",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.82",
  },
  {
    version: "v0.1.81",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.81",
  },
  {
    version: "v0.1.80",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.80",
  },
  {
    version: "v0.1.79",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.79",
  },
  {
    version: "v0.1.78",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.78",
  },
  {
    version: "v0.1.77",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.77",
  },
  {
    version: "v0.1.76",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.76",
  },
  {
    version: "v0.1.75",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.75",
  },
  {
    version: "v0.1.74",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.74",
  },
  {
    version: "v0.1.73",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.73",
  },
  {
    version: "v0.1.72",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.72",
  },
  {
    version: "v0.1.71",
    date: "2026-07-01",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.71",
  },
  {
    version: "v0.1.70",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.70",
  },
  {
    version: "v0.1.69",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.69",
  },
  {
    version: "v0.1.68",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.68",
  },
  {
    version: "v0.1.67",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.67",
  },
  {
    version: "v0.1.66",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.66",
  },
  {
    version: "v0.1.65",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.65",
  },
  {
    version: "v0.1.64",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.64",
  },
  {
    version: "v0.1.63",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.63",
  },
  {
    version: "v0.1.62",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.62",
  },
  {
    version: "v0.1.61",
    date: "2026-06-30",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.61",
  },
  {
    version: "v0.1.59",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.59",
  },
  {
    version: "v0.1.58",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.58",
  },
  {
    version: "v0.1.57",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.57",
  },
  {
    version: "v0.1.56",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.56",
  },
  {
    version: "v0.1.55",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.55",
  },
  {
    version: "v0.1.53",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.53",
  },
  {
    version: "v0.1.52",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.52",
  },
  {
    version: "v0.1.51",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.51",
  },
  {
    version: "v0.1.50",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.50",
  },
  {
    version: "v0.1.49",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.49",
  },
  {
    version: "v0.1.48",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.48",
  },
  {
    version: "v0.1.47",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.47",
  },
  {
    version: "v0.1.46",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.46",
  },
  {
    version: "v0.1.45",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.45",
  },
  {
    version: "v0.1.44",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.44",
  },
  {
    version: "v0.1.43",
    date: "2026-06-29",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.43",
  },
  {
    version: "v0.1.42",
    date: "2026-06-27",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.42",
  },
  {
    version: "v0.1.41",
    date: "2026-06-26",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.41",
  },
  {
    version: "v0.1.40",
    date: "2026-06-26",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.40",
  },
  {
    version: "v0.1.39",
    date: "2026-06-26",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.39",
  },
  {
    version: "v0.1.38",
    date: "2026-06-26",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.38",
  },
  {
    version: "v0.1.37",
    date: "2026-06-26",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.37",
  },
  {
    version: "v0.1.36",
    date: "2026-06-26",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.36",
  },
  {
    version: "v0.1.35",
    date: "2026-06-25",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.35",
  },
  {
    version: "v0.1.34",
    date: "2026-06-25",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.34",
  },
  {
    version: "v0.1.33",
    date: "2026-06-25",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.33",
  },
  {
    version: "v0.1.32",
    date: "2026-06-25",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.32",
  },
  {
    version: "v0.1.31",
    date: "2026-06-25",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.31",
  },
  {
    version: "v0.1.30",
    date: "2026-06-25",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.30",
  },
  {
    version: "v0.1.29",
    date: "2026-06-24",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.29",
  },
  {
    version: "v0.1.28",
    date: "2026-06-24",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.28",
  },
  {
    version: "v0.1.27",
    date: "2026-06-23",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.27",
  },
  {
    version: "v0.1.26",
    date: "2026-06-22",
    url: "https://github.com/echoVic/orca-agent/releases/tag/v0.1.26",
  },
] as const;

export type ReleaseEntry = (typeof releases)[number];
export type ReleaseVersion = ReleaseEntry["version"];

export const links = {
  github: "https://github.com/echoVic/orca-agent",
  npm: "https://www.npmjs.com/package/@blade-ai/orca",
  releases: "https://github.com/echoVic/orca-agent/releases/latest",
  telegram: "https://t.me/+11No1w5ZbTMyZTQ1",
  blog: "https://echovic.com",
  home: "/",
  changelog: "/changelog/",
  terminalCodingAgent: "/terminal-coding-agent/",
  deepseekCodingAgent: "/deepseek-coding-agent/",
  githubWorkflows: "/github/",
  mcp: "/mcp/",
  docs: "/docs/",
} as const;

export function detectInitialLocale(): Locale {
  if (typeof window === "undefined") {
    return "en";
  }
  const stored = window.localStorage.getItem(localeStorageKey);
  if (stored === "en" || stored === "zh") {
    return stored;
  }
  return window.navigator.language.toLowerCase().startsWith("zh") ? "zh" : "en";
}

function setMetaAttribute(
  selector: string,
  attributeName: "content" | "href",
  value: string,
  createElement: () => HTMLMetaElement | HTMLLinkElement,
) {
  const existing = document.head.querySelector<HTMLMetaElement | HTMLLinkElement>(selector);
  const element = existing ?? createElement();
  element.setAttribute(attributeName, value);
  if (!existing) {
    document.head.appendChild(element);
  }
}

export function setNamedMeta(name: string, content: string) {
  setMetaAttribute(`meta[name="${name}"]`, "content", content, () => {
    const meta = document.createElement("meta");
    meta.setAttribute("name", name);
    return meta;
  });
}

export function setPropertyMeta(property: string, content: string) {
  setMetaAttribute(`meta[property="${property}"]`, "content", content, () => {
    const meta = document.createElement("meta");
    meta.setAttribute("property", property);
    return meta;
  });
}

export function setCanonicalLink(href: string) {
  setMetaAttribute('link[rel="canonical"]', "href", href, () => {
    const link = document.createElement("link");
    link.setAttribute("rel", "canonical");
    return link;
  });
}

export type SeoEntry = {
  title: string;
  description: string;
  ogTitle: string;
  ogDescription: string;
  imageAlt: string;
  locale: string;
};

export function applySeoHead(locale: Locale, seo: SeoEntry, canonicalUrl: string) {
  document.documentElement.lang = locale === "zh" ? "zh-CN" : "en";
  document.title = seo.title;
  setCanonicalLink(canonicalUrl);
  setNamedMeta("description", seo.description);
  setNamedMeta("twitter:title", seo.ogTitle);
  setNamedMeta("twitter:description", seo.ogDescription);
  setNamedMeta("twitter:image", socialImageUrl);
  setNamedMeta("twitter:image:alt", seo.imageAlt);
  setPropertyMeta("og:title", seo.ogTitle);
  setPropertyMeta("og:description", seo.ogDescription);
  setPropertyMeta("og:url", canonicalUrl);
  setPropertyMeta("og:image", socialImageUrl);
  setPropertyMeta("og:image:alt", seo.imageAlt);
  setPropertyMeta("og:locale", seo.locale);
  setPropertyMeta("og:locale:alternate", locale === "zh" ? "en_US" : "zh_CN");
}
