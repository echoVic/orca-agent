# Orca Agent

Orca Agent 是为终端打造的 DeepSeek 原生编程智能体。

给 Orca Agent 一个任务，它会读取代码、编辑文件、运行命令、验证结果，并持续工作，
直到任务完成或需要你的决定。交互式工作使用 TUI，脚本和 CI 使用 `orca exec`。
Orca 使用 Rust 构建，在本地运行，并采用 MIT 许可证。

[English](README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja-JP.md) · [Tiếng Việt](README.vi.md) · [한국어](README.ko-KR.md) · [Español](README.es-419.md) · [Português](README.pt-BR.md)

> **命名说明。** Orca Agent 与名称同为 Orca 的其他项目无关，包括 stablyai/orca 桌面智能体编排器、Plotly 的 `orca` 包和 GNOME Orca 屏幕阅读器。本仓库是 [orcaagent.dev](https://orcaagent.dev/) 上的 DeepSeek 原生终端编程智能体。

[官网](https://orcaagent.dev/) · [更新日志](https://orcaagent.dev/changelog/) · [版本发布](https://github.com/echoVic/orca-agent/releases/latest) · [npm](https://www.npmjs.com/package/@blade-ai/orca)

## 安装

```bash
npm install -g @blade-ai/orca
```

也可以直接安装原生二进制文件：

```bash
curl -fsSL https://orcaagent.dev/install.sh | sh
```

Windows PowerShell 使用：

```powershell
irm https://orcaagent.dev/install.ps1 | iex
```

在项目目录中执行以下命令，为该工作区配置受限沙箱 capability：

```powershell
& ([scriptblock]::Create((irm https://orcaagent.dev/install.ps1))) -SetupSandbox
```

npm 包支持 macOS、Linux 和 Windows 的 ARM64 与 x64 平台。也可以从
[GitHub Releases](https://github.com/echoVic/orca-agent/releases/latest) 下载预编译文件。

Orca 用操作系统的证书库验证 HTTPS 证书，公司代理的 CA 装进系统证书库即可使用。精简版
Linux（例如 slim 容器镜像）需要先安装 `ca-certificates`：系统里没有任何 CA 证书时，
Orca 发不出任何网络请求，普通 HTTP 也不行。`SSL_CERT_FILE` 和 `SSL_CERT_DIR` 的用法见
[配置说明](https://orcaagent.dev/docs/#configuration)。

Windows 上会优先使用 PowerShell 7；即使它不在 `PATH` 中，Orca 也会检查标准
安装目录。未安装 PowerShell 7 时，受限会话回退到 `cmd.exe`。Windows
PowerShell 5.1 仅适用于不需要 AppContainer 隔离的显式配置。协议中的命令数组
会作为原生 Windows argv 直接启动，不再经过 shell 二次解析；旧字符串命令仍按
已解析的 shell 方言执行。

## 使用

```bash
export DEEPSEEK_API_KEY=sk-...

orca                                      # 打开终端界面，默认 Full Access
orca --yolo                               # 以 Full Access（full-auto）启动
orca --yolo --continue                    # 开启 Full Access 并恢复最近会话
orca exec "修复失败的测试"                 # 无界面运行
orca exec --yolo "完成任务"                # 使用 Full Access 无界面运行
printf '%s' "$INSTRUCTION" | orca exec   # 提示词不出现在命令行参数里
orca exec --verifier "cargo test" "修复它" # 完成前执行验证
orca exec resume SESSION_ID "继续"        # 恢复无界面会话
orca exec resume --last "继续"            # 恢复最近的会话
orca exec resume SID --resume-at MID "继续"  # 恢复到消息边界为止
orca --resume [SESSION_ID]                # 恢复保存的会话
orca --fork SESSION_ID                    # 分叉保存的会话
orca acp                                  # 连接 ACP 客户端
orca app-server                           # 提供 JSON-RPC app 协议
orca --plan exec --json -C ./project "分析代码"  # 只读 JSONL 运行
orca doctor                               # 在本地检查密钥、目录信任和沙箱
orca doctor --online                      # 再向服务确认它是否接受这个密钥
```

Windows PowerShell 使用 `$env:DEEPSEEK_API_KEY = "sk-..."` 设置密钥；后续 `orca` 命令相同。
仍然支持把提示词作为位置参数传入；如果提示词里有任务之后会在进程表中搜索或结束的内容，请通过 stdin 传入，
这样它不会出现在 `orca` 的命令行里。

Orca 还提供可选的[共享 ACP 会话](docs/acp-daemon.md)（Unix 上的 `orca daemon`、`orca attach` 和 `orca acp-bridge`）、
[文件定义的子代理](docs/subagents.md)和[持久化终端输出分页](docs/architecture/adr/0006-unified-exec-terminal-service.md)。

### 终端界面

在项目目录里运行 `orca`。第一次在某个目录运行时，Orca 会请你选择信任该目录或以不信任方式继续：
信任后 Orca 才会加载项目自带的配置、指令、skills、agents 和 workflows，它不会开启、也不会绕过操作系统沙箱。
之后输入任务并按 `Enter`。

没有配置模式时，新 TUI 会话默认使用 Full Access（`full-auto`，即 yolo）。显式的
`--mode`、`ORCA_MODE` 或用户配置中的模式优先；恢复会话时沿用会话保存的模式，
需要强制开启 Full Access 时传入 `--yolo`。无界面的 `exec` 和共享 daemon 默认使用 `auto-edit`。

- **引用与命令。** `@` 引用文件、skills、插件和 MCP 资源；`$` 插入 skill；`/` 打开命令菜单；`?` 列出全部按键。`Ctrl+V` 粘贴剪贴板里的图片。
- **查看进展。** 回复以 `●` 标记，思考过程折叠成一行 `⋯ thinking`，每个工具调用的输出显示在 `│` 竖线下方。`Ctrl+O` 展开最近一条折叠的输出，`Ctrl+Shift+O` 全部展开。状态栏显示审批模式、模型和推理强度、上下文剩余比例以及用量。
- **引导运行中的轮次。** `Esc` 先关闭打开的斜杠命令菜单或 `@` 引用弹窗。两者都关着时，`Esc` 才会中断当前轮次。`Enter` 把追加消息排进队列，等下一轮发送；`Ctrl+Enter` 把它直接送进正在运行的轮次（需要支持 kitty 键盘协议的终端）；`Ctrl+B` 把当前轮次放到后台，但有子代理在界面进程内运行时，本轮会留在前台。
- **审批工具调用。** 需要审批的调用会把输入框变成审批面板：允许一次、允许这个调用（同一工具、同一目标以后不再询问）、本会话内允许该工具，或拒绝。`Esc` 表示拒绝；本轮已经执行过 computer 调用后，Esc 会直接停止整轮。窗口面板上，按 `4` 保留窗口并让 Orca 继续。MCP 工具还可以选择总是允许这个工具或它所在的整个服务器，作为规则保存到你的配置里。`Shift+Tab` 依次切换 `suggest` → `auto-edit` → `full-auto` → `plan`；等待审批时则直接打开 Full Access 确认。确认后无需等当前轮次结束就能切到 `full-auto`，再回答一次原来的待审批请求即可继续。下一次工具调用使用新策略，已经准入的工具和已经启动的子代理继续使用原来的策略。模式变更记录在当前会话中，恢复时继续使用；不会修改用户配置中的默认模式。
- **后台工作。** `/tasks` 显示对话下方的任务 dock，后台轮次、子代理、命令、监控任务和 Workflow child 都在这里。在 `/agents` 中选中进程内子代理，按 `Enter` 打开对话。子代理运行时，按 `Enter` 把消息加入它的队列，按 `Ctrl+Enter` 尝试引导它正在进行的轮次。已结束的对话是只读的。在 `/agents` 中按 `s` 可单独停止运行中的子代理。其他任务可查看记录，并在支持时恢复或重试。你空闲时，Orca 可以带着后台子代理的结果继续对话。`/workflows` 保留 Workflow 运行树。
- **MCP 服务器。** TUI 一打开，配置里的服务器就在后台开始连接。`/mcp` 显示每个服务器的状态、工具和 prompts，可以重新连接、登录或退出登录；每个 MCP prompt 都是一条斜杠命令：`/mcp__<server>__<prompt>`。
- **macOS 上的 computer use。** 在 macOS 14 及以上，TUI 主会话可以观察和操作其他应用，用来检查界面、在没有命令行接口的应用里做事，或在你指定的应用里完成工作。应用可授权一次、本会话或保存为规则；在 `full-auto` 之外，你原先开着的窗口另行询问，应用授权不覆盖它们。按 `4` 保留窗口并让 Orca 继续（Esc 可能直接停止整轮）。密码输入单独询问，适用的整个工具规则预先批准时除外。只显示本会话用过的应用的窗口标题。系统权限和前台切换见 [Computer Use](https://orcaagent.dev/docs/#computer-use)。
- **计划、目标与回顾。** `/plan` 只读调查，最后给出待你批准的计划；`/goal` 设置持久目标；`/recap` 总结当前会话，你离开一段时间再回来时 Orca 也会自动写一份；`/side` 打开侧边对话，适合临时问个问题。
- **会话。** `/new` 开始新会话。按 `Ctrl+S` 搜索会话，控制台可见时在 Threads 中搜索，隐藏时在 Sessions 中搜索；如果打开的命令页自己使用 `Ctrl+S`（例如 Goals & workflows 用它停止运行），则由该页处理。在控制台中，`/resume` 也会打开 Threads 搜索。控制台隐藏时，`/resume` 在 Sessions 中显示当前项目的会话，可分叉、重命名、归档、删除和复制会话 ID。按 `Ctrl+A` 查看所有项目。其他命令包括 `/fork [名称]`、`/rename [名称]`、`/model`、`/config` 和 `/copy [N]`。模型和推理强度的选择会保存到用户 `config.toml`，新会话也会沿用。`/status` 显示实际的 execution profile、shell sandbox 和 permission profile。`Ctrl+L` 只清屏，不清除会话；退出时 Orca 会输出 `orca --resume <SESSION_ID>` 恢复命令。

[终端界面指南](https://orcaagent.dev/docs/#terminal-ui)介绍了屏幕上的各个部分和全部按键。

即使归档文件已经压缩，也可以用 `orca --resume <id>` 打开，之后还能用同一个 ID 再次恢复。
`/compact` 压缩的是模型上下文，界面上的对话记录会保留。

已记录的会话默认开启项目自动记忆；需要明确记住用户或项目事实时，使用 `/remember`。
采集、召回、存储、隐私和删除见 [Memory](docs/memory.md)。

### 闹钟

想让 Orca 稍后检查一件事，直接发消息即可，例如“10 分钟后看看这次 CI 有没有跑完”。
主代理会用 `alarm` 工具给自己设一次性闹钟，记下要做的事和时间。闹钟可设在 1 分钟到
7 天后，每个会话最多有 20 个待触发的闹钟。

闹钟触发时，界面会在 `Alarm due` 一行显示闹钟备注。如果闹钟唤醒了空闲会话，
Orca 会请代理先说明是哪个闹钟响了。
如果当前轮次还在运行，代理会在下一步收到闹钟提醒。闹钟只在终端界面中打开的会话里运行。
如果还有闹钟待触发，退出或切换会话时，Orca 会提示暂停了几个。恢复会话时，已到期的闹钟
会在历史记录显示后唤醒会话。如果启动时按标题打开会话，闹钟会等你发出第一条消息。

任务 dock 显示下一个闹钟或定期任务，例如 `◷ 14:32 · note · 2 more`。用 `/schedule` 查看列表，
输入文字搜索，按 `Ctrl+D` 并确认即可取消选中的闹钟。如果闹钟连续唤醒会话 20 次，期间你
没有发消息，Orca 会暂停闹钟，直到你发消息或在 `/schedule` 中按 `Enter` 继续。用 `Esc`
中断轮次也会让到期的闹钟等到下一条消息，也可以在 `/schedule` 中按 `Enter` 解除这次暂停。
达到 20 次唤醒上限时，通知沿用你的现有设置。

子代理和侧边对话不能设置闹钟。侧边对话打开时，闹钟不会在主会话中启动新轮次，主会话中
已在运行的轮次仍可收到提醒。
`orca exec`、app server、ACP 和 daemon 均不提供闹钟。Orca 0.5.25 到 0.5.30 可以打开
保存过闹钟的会话，并忽略闹钟。更早的版本无法打开含有这种新记录的会话。

### 定期任务

可以直接告诉 Orca：“每个工作日上午 9 点，汇总昨天的本地提交。”主代理会用 `schedule`
工具提出任务。任务可以每隔几分钟、几小时或几天运行一次，也可以指定一周中的哪几天、几点运行。
新建任务或修改已有任务时，确认卡片会列出名称、执行周期、接下来三次的运行时间、权限模式和
任务提示词。无论当前是什么审批模式，都要等你确认后才会保存。

任务可选择 `auto-edit` 或 `full-auto`。`auto-edit` 可以在受信任的项目内修改文件，
Shell 命令不能联网。`full-auto` 有完整访问权限，卡片上会单独注明。每次都启动一个新代理，
按任务提示词做事，不继承主会话的对话历史。它不能向你提问或申请审批，遇到需要审批的操作
就会以失败结束。定时任务运行时不能用 `lifetime: "workspace"` 启动命令。
有报告时，主会话会显示一条备注，主代理在下次请求时读到它。报告本身不会
启动新轮次。

在 `/schedule` 选中任务，按 `Ctrl+S` 暂停或恢复，空闲时可按 `Ctrl+R` 立即运行，或按
`Ctrl+D` 并确认删除。运行中的任务会以 `<任务名> · scheduled` 出现在 `/agents`、任务 dock
和控制台的 Overview 中，可以像操作其他代理一样打开对话、发消息或停止它。默认连续失败三次
就会暂停任务，单次运行满 30 分钟会被停止。

只有在终端界面中打开任务所属的会话时，任务才会运行。重新打开会话时，每个仍启用的任务最多
补跑一次。切换会话或退出时，正在运行的任务会停止。`orca exec`、app server、ACP 和 daemon
均不提供定期任务。

### 在 Pilion Browser 中使用 Orca

[Pilion Browser](https://github.com/echoVic/pilion-browser) 是一个作为 ACP 客户端的桌面浏览器。在它的 Agent 面板中选择 **Orca**，Pilion 会以 `orca --mode=acp` 启动 Orca、转发 `DEEPSEEK_API_KEY`，并把自己的标签页作为 MCP 工具（`browser_snapshot`、`browser_screenshot`、导航、点击、输入）交给 Orca 操作，支持操作前确认和人工接管。macOS、Windows、Linux 安装包见 [Pilion Releases](https://github.com/echoVic/pilion-browser/releases)。

## 核心能力

- 直接适配 DeepSeek 的推理和工具调用语义，支持 SSE 流式输出、前缀缓存友好提示词、
  自动上下文管理和请求重试。
- 读取、搜索、编辑和写入代码，运行 Shell 命令，并使用指定命令验证结果。
  `bash` 是唯一的命令启动入口，它启动的命令归属于任务而不是工具调用：长时间
  构建、CI watch 和交互式 PTY 会话在调用返回后继续运行。`yield_time_ms` 只限
  制本次调用等待多久，`timeout_ms` 才是唯一的调用方执行期限。`task_read_output`、
  `task_send_input`、`task_wait`、`task_stop` 通过 `task_id` 读取输出、写入输入、
  等待完成和停止命令。后台监督器会在无需继续轮询的情况下结算已退出或停止的
  会话，并在下一轮模型执行前注入一次有界的完成通知。
- 通过 `suggest`、沙箱内 `auto-edit`、完全访问 `full-auto` 和只读 `plan`
  模式控制风险，同时提供目录信任机制。
- 在本地保存对话历史，支持恢复、分叉、搜索、重命名、归档和压缩。
- 保存有历史记录的会话中较长的 MCP、外部工具和网页工具结果，模型可以用
  `read_file` 分段读取，也可以用 `grep` 搜索。在 `[tools]` 下设置
  `apply_patch = true`，可以一次修改多个文件。
- 默认没有隐式轮次上限；可通过 `[budget]` 配置（`--max-turns`、
  `--max-tool-calls`、`--max-cost-usd`、`--max-wall-time-secs`）显式约束
  单次运行，预算耗尽时先结算当前工具、创建检查点，再以退出码 4 结束，并在
  JSONL 流中携带类型化终端对象。
- 运行没有固定轮次上限的持久目标（Goal 累计 token 预算耗尽时会禁用自动续跑），
  并通过子智能体和 JavaScript 工作流处理长任务。Conversation 最多保留 4 行
  子代理实时摘要，每个子代理最多持久化 8 条活动历史。`/agents` 可打开子代理的实时对话，
  在对话里可以把消息加入队列或引导当前轮次。已结束的子代理可打开只读对话。在 `/agents`
  中按 `s` 可单独停止运行中的子代理。对于只能查看记录的任务，界面会按任务状态提供可用的后续操作。
- 直接、嵌套、Workflow、托管、续跑和恢复的子代理共用每棵根任务树的持久执行
  作用域。默认 32 个执行 lease 是容量上限而非派单目标；超出的已接受任务排队且
  不提前创建 worker，等待子任务的父代理会释放名额并在恢复前重新进入公平队列。
  新建子代理时，`subagent` 可用 `context: "fork"` 传入父代理已完成的 DeepSeek 对话。
- 在工作区受信任后加载项目指令、Skills、Plugins、自定义工具、MCP 工具和资源。
  读取或修改文件时，Orca 会查找子目录中的 `AGENTS.md`，也会把可用的 skill 目录发给模型。
- 用 `orca mcp add`、`list`、`get`、`remove`、`login` 和 `logout` 管理 MCP 服务器：本地 stdio 服务器，以及通过 streamable HTTP 或旧版 SSE 连接、用 OAuth 或环境变量里的 bearer token 登录的远程服务器。
  在服务器配置中设置 `tool_loading = "on-demand"` 可按需加载工具。
- 为编辑器、测试框架和 CI 提供稳定的 JSONL、app-server 与 Agent Client
  Protocol（ACP）协议。

配置优先级依次为命令行参数、环境变量、受信任项目配置、用户配置和默认值。运行 `orca --help`
或 `orca exec --help` 查看完整命令。用户配置位于 `~/.orca/config.toml`；
受信任的项目还可以提供 `.orca/config.toml`、`AGENTS.md`、规则、Skills 和工作流。

未配置模型或模型为 `auto` 时，Orca 使用 `deepseek-flash`（DeepSeek-V4.1-Flash）。
可以通过 `/model`、`--model`，或在 `config.toml` 中设置 `model = "deepseek-v4-pro"` 改用 Pro；
0.5.0 之前的版本会把 `auto` 路由到 Pro。两个模型均采用 100 万 token 上下文，并允许最多 384K 输出 token。
旧名称 `deepseek-v4-flash` 和 `deepseek-v4-flash-vision-exp` 仍可作为兼容输入，
Orca 会将其归一化为 `deepseek-flash`，并统一采用 Flash 计费和图片能力。
Orca 会显式开启 DeepSeek 思考模式：可以在 `config.toml` 中将 `reasoning_effort` 设为 `low`、`high` 或 `max`（默认），
也可以使用 `ORCA_REASONING_EFFORT`。

成本估算按 DeepSeek 公布的价格计算，包括周一至周五北京时间 9:00–12:00 和 14:00–18:00 的高峰价（中国法定节假日全天按空闲价）。Orca 自带发布时的价格，每个进程在会话启动时检查一次：缓存缺失或已满 24 小时，就在后台从 [models.dev](https://models.dev) 刷新。在 `~/.orca/config.toml` 的 `[pricing]` 里设置 `refresh = false` 就不会联网刷新价格。要自己给某个模型定价（比如通过其他 endpoint 调用的模型），在 `[models."<名称>".pricing]` 里设置 `input_cache_miss`、`input_cache_hit` 和 `output`（美元 / 百万 tokens），这个价格不分时段。这两项都只在用户配置里生效。

ACP 客户端和 TUI 都可以输入 JPEG、PNG、GIF 和 WebP 图片：Flash 直接读取图片，
Pro 会先用 Flash 做面向任务的图片分析，再交给 Pro 继续。在 TUI 中用 `Ctrl+V` 粘贴剪贴板里的图片，
也可以拖入或粘贴图片路径，或通过 `@` 选择图片文件。Orca 继续使用 Chat Completions，
并按 DeepSeek 要求在工具调用轮次完整回传服务端返回的 `reasoning_content`。

更多文档：

- [文档站](https://orcaagent.dev/docs/)与[终端界面指南](https://orcaagent.dev/docs/#terminal-ui)
- [持久 Goal 模式](docs/goal-mode.md)
- [Memory](docs/memory.md)
- [Harness 与 app-server 协议](docs/harness-contract.md)
- [动态工作流设计](docs/claude-code-workflow-parity.md)
- [生产路线图](docs/production-roadmap.md)

## 可靠性

- TUI、Headless、ACP 和 JSONL 会话共用同一个 Runtime Host，统一负责 turn
  生命周期、取消、持久化与终态。
- Goal 和会话存储在异步 Actor 循环之外执行；即使磁盘变慢或 SQLite 忙碌，
  取消、状态查询等无关控制也不会被一起卡住。
- 取消前台 turn 时，会同时停止它拥有的子智能体任务树，但不会误伤无关任务。
- SIGINT、SIGTERM 和 SIGHUP 会像正常退出一样结束运行：`orca exec` 一启动就接管
  这些信号，TUI 也同样处理。正在运行的工作和 MCP 服务器会被停止，会话记下如何结束，
  退出码为 128 + 信号编号；同时送达的同一个停止请求只算一次。Windows 上，`orca exec`
  把控制台的 Ctrl+C 当作 SIGINT，把 Ctrl+Break、注销和关机当作 SIGTERM。
- 使用 Esc 取消时会提交唯一的 child 终态并忽略该 attempt 的迟到活动，父会话恢复
  输入后，已停止的子代理不会继续向终端刷屏。
- 后台分离运行的 worker 不会占住终端，任务不存在或租约丢失后会自行结束。
- 切换会话时先启动新 Runtime，再关闭当前 Runtime。重命名、分叉、归档与删除
  经过 revision 校验和持久化提交，旧会话附件排队中的事件不会污染新会话。
- Runtime Surface 与平台边界契约会在 CI 中验证，通过后才构建 macOS、Linux
  和 Windows 发布产物。

## 社区

- QQ 群：`472309526`
- [Telegram](https://t.me/+11No1w5ZbTMyZTQ1)

## 参与贡献

贡献前请阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。对于较大或涉及兼容性的改动，
请先提交 Issue。

- [报告问题](https://github.com/echoVic/orca-agent/issues/new?template=bug_report.yml)
- [提出功能建议](https://github.com/echoVic/orca-agent/issues/new?template=feature_request.yml)
- [获取帮助](SUPPORT.md)
- [报告安全漏洞](SECURITY.md)

## 许可证

[MIT](LICENSE)
