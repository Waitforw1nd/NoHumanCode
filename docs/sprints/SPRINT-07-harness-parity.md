# Sprint 07 · Harness 功能对齐

> **状态：进行中。** 设计已于 2026-12-11 确认（D1–D7 按第 5 节结论）。S7-T1、S7-T2 已在立项分支 `plan/harnessParity` 实现，Linux 门禁与基线一致，Windows 门禁待跑。CLI 现状取自 `dev` `66792edf`，桌面现状取自 Coda 仓库 `dev` `20f7b4e3`。

Coda Harness 有两种形态，共用本仓库的 Agent 内核：

- **桌面**：Coda 以 `EmbeddedEngine` 进程内嵌入内核。工具声明、审查和执行全部经 `ToolHost` 由 Coda 宿主提供（[嵌入接口](../../src/embedded/mod.rs)），本仓库的内建工具不参与。
- **独立 CLI**：`coda chat` 与 `coda ask` 使用本仓库的内建工具（[工作区工具](../../src/workspace.rs)、[命令执行](../../src/command_execution.rs)）和 REPL 指令（[指令表](../../src/cli/slash_commands.rs)）。

两套工具各自演进，名字、参数、默认限制与返回格式都已不同。桌面已有的会话目标、后台服务、子代理、向用户提问等能力 CLI 也没有。本迭代让 CLI 向桌面对齐：先统一工具契约，再分批补齐缺口。桌面需要补的项列在第 4 节，由 Coda 仓库另行实施。

## 1. 差异盘点

### 1.1 两边都有、做法不同的工具

| 能力 | 桌面 | CLI | 主要差异 |
| --- | --- | --- | --- |
| 读文件 | `read` | `read_file` | 桌面：`offset`/`limit`，默认 2000 行或 50 KB，不带行号，不限文件大小，非 UTF-8 有损解码，可读图片。CLI：`start_line`/`end_line` 闭区间，默认 800 行，上限 4 MiB，带行号，但 `content` 与 `numbered_content` 各返回一份，非 UTF-8 报错 |
| 写文件 | `write` | `write_file` | 桌面只回一句成功提示；CLI 回字节数与 diff。CLI 按文件名禁止凭据类文件，桌面不拦 |
| 改文件 | `edit` | `edit_file` | 桌面：`edits[{oldText,newText}]`，匹配失败时宽松匹配，保留 BOM 与 CRLF，diff 只给界面。CLI：`old_string` 单条、`edits[]` 批量、`patch` 三种写法，支持 `replace_all`，diff 回给模型 |
| 列目录 | `ls` | `list_files` | 桌面默认 500 条，列出全部；CLI 固定 200 条，按 `.gitignore` 过滤，跳过符号链接 |
| 找文件 | `glob` | `glob_files` | 桌面固定 200 条、新文件在前，不读 `.gitignore`，不跳过 `target/`；CLI 默认 200 条（最多 500）、字母序，读 `.gitignore` |
| 搜内容 | `grep` | `search_files` | 桌面用 JS 正则，100 条，无上下文与字面量模式，单文件 2 MB；CLI 用 Rust `regex`，正则无效时退回字面量，可带上下文行，默认 50 条（最多 100），单文件 4 MiB |
| 跑命令 | `bash` | `run_command` | 桌面用 bash（Windows 为 Git Bash），不设默认超时（120 秒无输出或 600 秒停止），合并输出、留尾部、完整输出落临时文件，支持后台服务。CLI 用 `sh`（Windows 为 PowerShell），默认 30 秒超时，stdout/stderr 各 64 KiB，剔除名字含 KEY、TOKEN、SECRET 的环境变量 |
| 任务清单 | `todoPlan`（不对 Harness 开放） | `todo_write`、`todo_read` | 参数与状态值不同 |

### 1.2 CLI 缺的工具

| 优先级 | 工具 | 说明 |
| --- | --- | --- |
| P1 | `updateGoal` 及续跑机制 | 见 S7-T2 |
| P1 | `bash` 的 `background`，以及 `bashOutput`、`bashStop` | 开发服务器、文件监听等长驻进程，见 S7-T3 |
| P1 | `askUser` | 模型主动向用户提问，见 S7-T4 |
| P1 | `subAgent` | CLI 只有只读的 `explore_files`、`explore_parallel`，见 S7-T5 |
| P2 | `web_search`、`web_fetch` | 见 S7-T6 |
| P2 | `memory` | CLI 只读取 `AGENTS.md` / `CLAUDE.md`，没有跨会话记忆 |
| P2 | `read` 读图片 | 依赖 S6 规划的图片通道 |
| P3 | 改名、删除、二进制读写，`downloadImage` | 暂用 `bash` 替代，本迭代不做 |

桌面的远程主机、协作空间、画布、媒体生成、应用操作与团队等工具依赖 Coda 宿主，不进入 CLI。

### 1.3 CLI 缺的指令

| 优先级 | 桌面功能 | CLI 指令 |
| --- | --- | --- |
| P1 | 设为目标、继续、停止、终止 | `/goal` |
| P1 | 后台服务列表与停止 | `/services` |
| P1 | 权限三档：每次询问、自动、完全访问 | `/permissions` 改为可切换；现在只有 `/auto` 开关 |
| P2 | 思考强度 | `/effort` |
| P2 | 工程技能 | `/skill:<名称>` |
| P2 | 工程记忆 | `/memory` |
| P2 | 对话回退到某条用户消息 | `/rewind`（只改对话；`/undo`、`/restore` 继续负责文件） |
| P3 | 图片附件 | `@图片路径` |

### 1.4 桌面缺的（CLI 已有）

工具：`git_status`、任务清单、`explore_*`。指令：`/checkpoint`、`/checkpoints`、`/restore`、`/undo`、手动 `/compact`、`/review`、`/plan`、`/export`、`/copy`、`/init`、`/status`、`/jobs`。由 Coda 仓库按第 4 节评估。

## 2. 统一工具契约

契约登记为 [ADR-020](../ARCHITECTURE-DECISIONS.md)。

**命名沿用桌面。** 工具名和参数用桌面现有写法（参数小驼峰）。这些名字已登记在 Coda 的审查分级、界面标签、插件保留名单和会话历史里，CLI 改名的影响面小得多。

**行为取两边较好的一方。** 同一份规格两边各自实现，本迭代不合并代码。是否抽成宿主可复用的公共实现，等契约稳定后再评估。

| 工具 | 参数 | 行为 |
| --- | --- | --- |
| `read` | `path`；`offset`（从 1 起）；`limit` | 默认最多 2000 行或 50 KB，截断时提示下一个 `offset`。每行前加 `行号: `，正文只返回一份。文本上限 4 MiB（D2）。非 UTF-8 有损解码并在结果中注明。图片作为附件返回（CLI 依赖图片通道，见 S7-T6） |
| `write` | `path`；`content` | 自动创建父目录，原子替换。返回写入字节数与 unified diff，diff 预览上限 64 KiB |
| `edit` | `path`；`edits[{oldText, newText, replaceAll?}]` | 每项都对原文匹配，互不重叠；未设 `replaceAll` 时匹配必须唯一。精确匹配失败时按 NFKC 归一化并忽略行尾空白再匹配。保留 BOM 与 CRLF。返回替换处数与 diff。CLI 现有的 `old_string` 单条写法和 `patch` 写法下线（D3） |
| `ls` | `path?`；`limit?`（默认 500） | 字母序，目录名后加 `/`。显式列目录时不按 `.gitignore` 过滤，凭据类文件不列出 |
| `glob` | `pattern`；`path?`；`limit?`（默认 200，最多 500）；`includeIgnored?` | 只返回文件，按修改时间从新到旧。默认按 `.gitignore` 过滤，并跳过 `.git`、`node_modules`、`target`。模式不含 `/` 时匹配任意深度的文件名 |
| `grep` | `pattern`；`path?`；`include?`；`ignoreCase?`；`literal?`；`context?`（0–10，默认 0）；`limit?`（默认 100，最多 100） | 使用 Rust `regex` 语法（D4），`literal: true` 按字面量匹配。输出 `路径:行号: 文本`，上下文行同一格式。跳过二进制文件和超过 4 MiB 的文件，过滤规则同 `glob` |
| `bash` | `command`；`timeout?`（秒，最多 600）；`background?` | shell 选择见 D5。不传 `timeout` 时，连续 120 秒无输出或满 600 秒即停止。stdout 与 stderr 合并，保留最后 2000 行或 50 KB，截断时完整输出写入临时文件并返回路径。返回 `exit_code` 与 `wall_time_seconds`。环境变量规则见 D6。后台模式见 S7-T3 |
| `bashOutput` | `id?` | 见 S7-T3 |
| `bashStop` | `id` | 见 S7-T3 |
| `todoPlan` | `title?`；`items[{id?, content, status}]`，`status` 取 `pending`、`inProgress`、`completed`、`cancelled` | 每次整表替换。CLI 的 `todo_write`、`todo_read` 合并为它，`/todos` 照旧显示 |
| `gitStatus` | `path?` | 由 CLI 的 `git_status` 改名，行为不变：只读返回分支、是否干净、暂存、修改与未跟踪清单和 `diff --stat` 摘要 |

**路径与凭据类文件（D1）。** 只接受工程内路径，可以是相对路径，也可以是指向工程内的绝对路径。`.env`、`.env.*`、`*.pem`、`*.key`、`.ssh/`、`.aws/`、`.git/` 默认不可读写。

**旧名兼容。** CLI 会话历史里的旧工具名（`read_file`、`write_file`、`edit_file`、`list_files`、`glob_files`、`search_files`、`run_command`、`git_status`、`todo_write`）保留一个版本，作为新名的别名：审批分级、预览、执行与 `/todos` 恢复都按新名处理，旧参数在执行前转换为新参数（如 `start_line`/`end_line` 转为 `offset`/`limit`，`old_string`/`new_string` 转为 `edits[]`）。会话历史、审批记录与检查点不改写，因为审批绑定的摘要包含工具名与参数，改写会让待审批调用失效。模型侧只声明新名。`todo_read` 没有后继：计划随 `todoPlan` 的结果留在会话历史里。

**`explore_files`、`explore_parallel`** 暂作为 CLI 扩展工具保留原名，是否并入 `subAgent` 在 S7-T5 评估（D7）。

## 3. 工单

推进顺序：先做 S7-T1；S7-T2、S7-T3、S7-T4 可并行；然后 S7-T5；最后 S7-T6。每张工单单独通过门禁后合入 `dev`。

### S7-T1 · 统一工具契约

- **目标**：CLI 内建工具按第 2 节改名，并调整参数与行为，旧名映射可用。
- **领地**：Tech-Runtime（`src/workspace.rs`、`src/command_execution.rs`、`src/tool_*.rs`、`src/approval.rs` 的分类表）；Tech-CLI（结果渲染与 `/todos`）。
- **契约**：ADR-020。
- **验收**：每个工具的参数校验与边界用例（截断、`offset` 续读、`replaceAll`、宽松匹配、BOM 与 CRLF、`.gitignore` 过滤、字面量与上下文搜索、凭据类文件拒绝）；旧会话续接与待审批调用的旧名映射；Windows 与 Linux 门禁全绿。

### S7-T2 · 会话目标

- **用户指令**：
  - `/goal <目标>`：建立目标并开始一段续跑，可用 `--rounds N` 设轮数上限。
  - `/goal`：查看当前目标。
  - `/goal continue`：再续一段。
  - `/goal stop`：暂停；续跑中按 Ctrl+C 效果相同。
  - `/goal cancel`：终止。
- **模型工具**：`updateGoal {goalId, action: "complete" | "blocked", summary}`，与桌面相同，只在目标回合里声明：建立目标的那一轮（Round 0，即用户这条消息）与之后的续跑轮。目标在本轮终结后，本轮后续请求不再声明。模型不能建立、修改目标，也不能改预算。
- **规则**（与桌面一致）：
  - 目标只能由用户建立，每段续跑只由用户显式触发。
  - 每段续跑默认最多 8 轮（可设 1–30），模型请求总数最多 128，每轮请求上限取 64 与剩余预算中较小的值。
  - 连续 3 轮没有任何非只读工具成功执行，就暂停。只读工具白名单为 `read`、`ls`、`glob`、`grep`、`gitStatus`、`todoPlan`、`bashOutput`，CLI 另加只读探索工具 `explore_files`、`explore_parallel`；`bash` 一律算非只读。Round 0 不计入本段请求数，也不计入空转。
  - 一轮用满本轮请求上限是正常的轮界，不算出错。
  - 每轮按当前权限档位重新审批。
- **状态**：
  - 目标状态有 `active`、`paused`、`completed`、`blocked`、`cancelled` 五种，与桌面同名。暂停原因有轮数用尽、请求预算用尽、空转、本轮出错、用户拒绝授权、手动停止和已中断。
  - 进程意外退出时，残留的 `active` 在下次启动时显示为「已中断」，不自动续跑。
  - 分叉出的会话不继承进行中的目标。
- **存储**：
  - SQLite 从 v20 迁移到 v21（以合入时 `SCHEMA_VERSION` 为准），新增会话级目标记录：编号、目标全文、状态、轮数与请求计数及上限、结论、时间。
  - 状态变化写入现有事件流。
  - 实现：表 `session_goals`（迁移 `session-goals-v21`，`SCHEMA_VERSION = 21`），每个会话最多一个未结束目标（部分唯一索引）；写入按修订号比对，不会互相覆盖。新目标在第一轮真正请求模型时才落库。事件 kind 为 `unknown:goal`，`event` 取 `created`、`paused`、`resumed`、`completed`、`blocked`、`cancelled`。每轮请求上限经 `TaskRepository::round_limit` 只对本轮生效，不写进任务规格，之后的普通回合不受影响。
- **提示与显示**：
  - 每轮注入一段系统提醒，写明目标全文、当前轮次、剩余预算和完成判据。这段提醒不记为用户消息：Round 0 的提醒接在用户原话之后，显示和导出时去掉；续跑轮的整条消息就是提醒，导出时标为「自动续跑 · 第 k/N 轮」。
  - REPL 状态行显示进度，如「目标推进中 · 第 2/8 轮」；结束时打印结论。
- **领地**：Tech-Runtime（续跑循环、存储迁移、工具）；Tech-CLI（指令、状态行）。
- **验收**：
  - 正常流程：建立后完成；受阻。
  - 暂停条件：轮数或请求预算用尽；空转熔断。
  - 恢复：Ctrl+C 暂停后继续；进程被结束后重启显示「已中断」。
  - 分叉不继承目标。
- **CLI 的停止**：续跑期间 REPL 不读输入，停止靠 Ctrl+C；`/goal stop` 用于两段之间，把上次进程遗留的「已中断」目标明确改为手动暂停。
- **验收记录**：[`tests/session_goal.rs`](../../tests/session_goal.rs) 经真实 `coda chat` 进程与模拟模型覆盖上述全部验收项，另验证普通回合不声明 `updateGoal`、导出不含提醒原文；Linux 已通过，Windows 待跑。

### S7-T3 · 后台服务

- **`bash` 后台模式**：传 `background: true` 时，几秒内返回服务编号、早期输出和输出中发现的本机网址，服务挂在当前会话上。每个会话最多同时 5 个。后台模式忽略 `timeout`；命令本身就是服务，不加 `&`、`nohup`。
- **`bashOutput {id?}`**：不带 `id` 时列出本会话全部服务。带 `id` 时返回状态、结束后的退出码、网址，以及自上次读取以来的新输出（最多 16000 字符）。
- **`bashStop {id}`**：结束服务及其进程树并移出列表，返回退出状态和最后几行输出；对已结束的服务同样移除。
- **指令**：`/services` 列出服务，`/services stop <id>` 停止。
- **生命周期**：CLI 退出时（`/exit`、Ctrl+D、终端关闭）结束本进程启动的全部服务进程树，复用 `process_lifetime` 的 Job Object 与进程组管理。CLI 进程之外不保活。
- **审批**：后台命令与前台命令走同一套审批规则。
- **领地**：Tech-Runtime（服务表与进程管理）；Tech-CLI（指令与提示）。
- **验收**：启动开发服务器，读输出拿到网址，再停止；第 6 个服务被拒绝；退出后 Windows 与 Linux 均无残留进程。

### S7-T4 · 提问与权限档位

- **`askUser`**：
  - 参数与桌面相同：`question`、`title?`、`options[]`、`multiple?`、`defaultValue?`；多个问题时用 `fields[]`。
  - 返回 `answer`；多题表单另返回 `values`；用户整组跳过时返回 `skipped: true`。
  - REPL 里用方向键或编号作答。非交互的 `coda ask` 不声明该工具。
- **权限三档**：`/permissions` 显示当前档位并可切换。

  | 档位 | 行为 |
  | --- | --- |
  | `ask`（每次询问） | 只有读工程内文件的操作直接执行 |
  | `auto`（自动） | 删除、提权、对外发送、安装软件、接触凭据、写工程外、内联代码要先问，其余直接执行 |
  | `full`（完全访问） | 除硬性禁止外全部放行 |

  - 硬性禁止的操作（格式化磁盘、删除根目录或主目录等）在任何档位都不执行。
  - 删除目标含变量或无法静态解析时，每次都要确认。
  - 风险分类与桌面对齐，现有的 `ToolEffect` 四类按此细分。
  - `/auto` 保留，作为 `auto` 与 `ask` 之间的切换。
- **领地**：Tech-Runtime（`src/approval.rs`）；Tech-CLI（提问渲染与指令）。
- **验收**：
  - 三档下逐类命令的放行与询问矩阵。
  - 硬性禁止项在 `full` 下仍被拒绝。
  - 提问在单选、多选、表单、跳过、Ctrl+C 下的返回值。

### S7-T5 · 子代理

- **工具**：`subAgent {tasks[{name, task, context?}]}`，多个任务并行执行。
  - `context: "fresh"`（缺省）：空上下文起步，`task` 里要写清全部背景。
  - `context: "fork"`：继承父会话当前分支的快照。
  - 子代理不能再派子代理（`ACT:` 简化，之后按需放开）。
  - 不提供桌面的团队与远端 A2A 参数。
- **权限**：子代理沿用父会话的权限档位与写入范围；审批请求在 REPL 里逐个弹出并标明来源；只回传最终结论。
- **持久化**：复用现有任务持久化，子任务独立落盘、可恢复，在 `/jobs` 中可见。
- **评估项**：`explore_*` 是否并入（D7）。
- **领地**：Tech-Runtime（engine、store）；Tech-CLI（`/jobs` 与审批呈现）。
- **验收**：并行改两个不相交文件；`fork` 子代理能引用父会话里的约定；中途 Ctrl+C 后恢复；子代理的审批正确标注来源。

### S7-T6 · 第二批能力

- **`web_search`**：参数 `query`、`maxResults?`、`includeDomains?`、`excludeDomains?`、`timeRange?`、`depth?`。默认使用免密钥的 DuckDuckGo，可改配 Tavily，密钥存入系统钥匙串。
- **`web_fetch`**：参数 `url`、`maxChars?`。
- 两个联网工具只访问公开 https 地址，拒绝私网和本机地址，也拒绝重定向到这些地址。返回结果作为参考资料，不当作指令。
- **`memory`**：取桌面参数的子集，`action` 为 `read`、`save`、`add`、`search`，配合 `content`、`query`。
  - 记忆按工程身份隔离，存在 CLI 数据库里。
  - 固定记忆每轮自动载入，上限 1500 字符。
  - `/memory` 用来查看与编辑。
- **`/effort <档位>`**：设置思考强度，由 Tech-Provider 按各路由的协议映射。
- **`/skill:<名称>`**：发现并加载工程技能。技能目录在立项时按桌面现状核对，与桌面一致。
- **`/rewind`**：把对话回退到选定的用户消息，只改历史，不动文件。
- **图片**：支持 `@图片路径` 作为附件，`read` 也能读图片。依赖 S6 规划的图片通道。

## 4. 桌面侧配套（Coda 仓库实施）

- 按 ADR-020 调整桌面工具：
  - `read` 带行号并设上限。
  - `write`、`edit` 把 diff 回给模型；`edit` 支持 `replaceAll`。
  - `glob`、`grep` 读 `.gitignore`、跳过 `target`，`grep` 支持 `literal` 与 `context`，并改用 Rust `regex`。
  - `bash` 按 D5、D6 调整。
  - 拦截凭据类文件。
- Harness 会话开放 `todoPlan`，新增 `gitStatus`。
- 评估是否补齐文件检查点与撤销、手动压缩、`/review`、`/plan`、`/export`。

## 5. 决策

2026-12-11 确认，七项均按下表结论执行。

| 编号 | 决策 | 影响 |
| --- | --- | --- |
| D1 | 凭据类文件默认不可读写 | 桌面现状不拦，改后 Harness 不能再直接读写 `.env` |
| D2 | `read` 文本上限 4 MiB | 桌面现状不限，大日志要改用 `bash` 截取 |
| D3 | `edit` 只保留 `edits[]` 写法 | CLI 的 `old_string` 单条与 `patch` 写法下线 |
| D4 | `grep` 统一用 Rust `regex` 语法 | 桌面现为 JS 正则，将失去环视与反向引用 |
| D5 | Windows 上优先 Git Bash，找不到时回退 PowerShell，工具描述写明实际 shell | CLI 现为 PowerShell；桌面找不到 bash 时直接报错 |
| D6 | `bash` 剔除名字含 KEY、TOKEN、SECRET 的环境变量 | 桌面现状不剔除，改后这类变量（如 `GITHUB_TOKEN`）不再传给命令 |
| D7 | `explore_*` 暂保留原名，是否并入 `subAgent` 在 S7-T5 评估 | 本迭代前四张工单不涉及 |
