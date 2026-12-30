# OpenClaw / Hermes 能力对标矩阵

## 快照与口径

- **采集日期：** 2026-11-21。
- **OpenClaw：** 官方仓库主线快照 `dc73ec0bac0c68089d41ee48b32c9a72fe018087`，并记录发布标签 `v2026.11.10-beta.1`。固定代码快照：[GitHub commit](https://github.com/openclaw/openclaw/commit/dc73ec0bac0c68089d41ee48b32c9a72fe018087)。
- **Hermes Agent：** 官方稳定版 `v0.23.3`，提交 `caafe5389ae585ef77387a962aee05b1bcf17029`。固定代码快照：[GitHub tag](https://github.com/NousResearch/hermes-agent/tree/v0.23.3) · [GitHub commit](https://github.com/NousResearch/hermes-agent/commit/caafe5389ae585ef77387a962aee05b1bcf17029)。
- 行为证据优先取两项目官方文档；文档可能随主线变化，本文记录的访问日不等同于文档本身不可变。没有从所列来源确认的行为明确写成“未验证”，不以相似功能名称推定覆盖。
- ExMachina 现状来自本地源码和主规格静态盘点；除明确标注测试外，不将代码存在视为集成验收通过。状态仅使用：**已覆盖、部分覆盖、缺失、未验证、依赖缺失、已禁用、不适用**。
- “唯一责任变更”指本矩阵所列缺口的主实现归属；已有能力作为复用基线列出，不重复立项。阶段引用 `tasks.md`。

## 来源索引

| ID | 官方来源 | 本矩阵使用的证据 |
| --- | --- | --- |
| O1 | [OpenClaw Slash commands](https://docs.openclaw.ai/tools/slash-commands) | `/help`、`/model`、`/status`、`/queue`、`/steer`、`/stop`、技能/插件命令、命令授权与入口行为。 |
| O2 | [OpenClaw Goal](https://docs.openclaw.ai/tools/goal) | 持久会话目标、生命周期、预算、目标工具、自动继续和跨 TUI/聊天/UI 呈现。 |
| O3 | [OpenClaw Agent workspace](https://docs.openclaw.ai/concepts/agent-workspace)、[Memory overview](https://docs.openclaw.ai/concepts/memory/) | 工作区说明文件、用户/长期/日常记忆及上下文注入。 |
| O4 | [OpenClaw Exec](https://docs.openclaw.ai/tools/exec)、[Sandboxing](https://docs.openclaw.ai/gateway/sandboxing)、[tool policy](https://docs.openclaw.ai/gateway/sandbox-vs-tool-policy-vs-elevated) | 终端执行、沙箱/宿主选择、工具 allow/deny 与审批边界。 |
| H1 | [Hermes Slash Commands Reference](https://hermes-agent.nousresearch.com/docs/reference/slash-commands) | CLI 与消息入口共享 `COMMAND_REGISTRY`、`/queue`、`/steer`、`/goal`、`/plan`、模型/状态及动态技能命令。 |
| H2 | [Hermes Persistent Goals](https://hermes-agent.nousresearch.com/docs/user-guide/features/goals) | 会话级目标、续跑与预算、完成契约、质量门、用户消息优先级和 TUI/桌面/消息入口。 |
| H3 | [Hermes Context Files](https://hermes-agent.nousresearch.com/docs/user-guide/features/context-files) | 项目上下文文件发现、目录链、优先级、渐进发现、安全检查和预算截断。 |
| H4 | [Hermes Code Execution](https://hermes-agent.nousresearch.com/docs/user-guide/features/code-execution) | `execute_code` 程序化工具调用、RPC、白名单、凭据清理、资源限制和远端后端。 |

## 能力矩阵

| 能力项 | OpenClaw / Hermes 证据 | ExMachina 现状与本地证据 | 覆盖状态 | 风险与剩余差距 | 阶段 / 唯一责任变更 |
| --- | --- | --- | --- | --- | --- |
| `/help` 与统一命令发现 | O1：帮助和命令目录按命令类型、入口与授权配置工作；H1：CLI/消息命令由共享注册表驱动，并含动态技能命令。 | `crates/exm-core/src/command.rs` 是版本化目录；TUI `/help` 保留兼容帮助并追加按 TUI 入口裁剪的目录快照，CLI `exm help`/`command catalog` 提供目录投影，动态技能/插件由 `command_extensions` 每次重建。HTTP `GET /api/commands` 与 `/api/capabilities` 提供只读目录/能力查询，协议和生成矩阵见 `docs/command-directory.md`、`docs/command-entry-matrix.md`。 | 部分覆盖 | 文档矩阵逐条可执行性尚未全部在隔离环境验收；部分目录 handler 仍由兼容入口持有，聊天 slash 和 WebUI 尚未接入统一 dispatch。2.7 保持未完成。 | P0，2.1–2.7；`agent-capability-parity` |
| `/model` 与模型配置 | O1：支持列举、当前状态、会话/Agent/全局作用域切换和入口授权；H1：支持模型/别名及会话设置。 | CLI/panel、WebUI 模型设置和模型路由均存在；见 `crates/exm-cli/src/panel/commands.rs`、`webui/src/views/models/`、`openspec/specs/model-settings-ux/spec.md`。 | 部分覆盖 | 能力分散在不同 handler；聊天命令和无 UI 配置流程未与同一契约对齐。 | P0，2.1–2.7；`agent-capability-parity`（复用 `model-settings-ux`） |
| `/status`、会话状态与能力查询 | O1：`/status` 报告运行/执行状态，`/tools` 查询当前会话可用工具；H1：命令注册表覆盖 status。 | Panel `/status`、会话 API、TUI 状态栏和工具按身份下发已存在；命令目录 `status` 与 HTTP `/api/capabilities` 提供协议化的入口/身份/作用域快照。 | 部分覆盖 | 运行状态与工具能力尚未完全合并为一张领域状态视图；5.1 仍需扩展程序化工具能力快照。 | P0，1.3–2.7、5.1；`agent-capability-parity` |
| 明确 `/queue` 与队列管理 | O1：`/queue` 管理活动运行队列模式并关联 follow-up/steering；H1：队列不打断当前响应，CLI 支持列出、编辑、删除、移动和清除。 | `crates/exm-core/src/task_queue.rs` 和 `crates/exm-gateway/src/task_queue_tools.rs` 提供进程内 Agent 工具队列及 FIFO；目前不具备完整用户命令语义、入口/来源/修订审计和跨重启恢复契约。`agent-practical-workbench` 另有自主任务队列任务；它与用户显式 `/queue` 是否共享底层需在 3.1 实施前核对，不能据名称认定为同一能力。 | 部分覆盖 | 不得把 Agent 自主 task queue 当作用户显式后续队列；项缺少来源与 revision，重启状态需明确。 | P0，3.1、3.3–3.6；`agent-capability-parity` |
| 普通消息运行中 steering | O1：`/steer` 将指导注入当前运行；H1：`/steer` 在下一工具调用后注入，不开启新轮次且不打断工具循环。 | Core `admit_steering` 使用独立 admission 与轮次 FIFO；runtime/orchestrator/finalize 在安全检查点消费；HTTP `/api/sessions/:id/steer` 返回 202，不调用 `stop_session`，并有 Core/runtime/gateway sentinel 测试。 | 已覆盖（Core/HTTP） | 聊天 gate、WebUI 普通发送和明确 `/queue` 仍待 3.3–3.6；当前不能把所有入口标为完成。 | P0，3.2、3.4–3.6；`agent-capability-parity` |
| 显式 `/stop` 与取消 | O1：`/stop` 中止活动轮次并报告清理结果；H1：`/stop` 停止后台进程。 | Core 有 `stop_session`，聊天 gate 有少量控制命令：`crates/exm-core/src/lib.rs`、`crates/exm-gateway/src/platform/channel/gate.rs`。 | 部分覆盖 | 各入口需统一权限、目标会话、真实取消终态；普通消息不能隐式 stop。 | P0，1.4、3.4–3.6；`agent-capability-parity` |
| `/plan` 只读规划与批准 | O1：本轮检查的 slash 文档没有取得完整 `/plan` 工作流证据，记为未验证；H1：列出内建 `/plan`。 | 已有 `plan-mode` 写操作拦截、`plan.item`、审批和回放：`crates/exm-core/src/plan.rs`、`openspec/specs/plan-mode/spec.md`；通用 `/plan` 命令未形成。 | 部分覆盖 | 不重复实现拦截器；补统一命令适配、参数/状态查询和跨入口事件一致性。 | P0，4.4、4.5；`agent-capability-parity`（复用 `plan-mode`） |
| `/spec` 编程规格 | O1、H1：本次查阅的官方命令来源未取得与本项目定义等价的会话规格命令证据，外部行为记为未验证。 | `Core::spec_get/spec_update/spec_clear/spec_export` 保存会话事件；CLI/TUI 支持 show/draft/edit/export/clear。导出只接受项目内相对路径，拒绝 `openspec`、穿越和符号链接越界，并在写入前检查敏感字段；workflow 测试覆盖普通状态不写工作区和显式导出。 | 已覆盖（4.3） | `/spec` 与 goal/plan/todo 的跨入口关联视图、聊天/WebUI 适配仍属 4.5–4.6；未把导出误标为 OpenSpec artifact 修改。 | P0/P1，4.3、4.5–4.6；`agent-capability-parity` |
| `/goal` 持久目标与有界续跑 | O2、H2：两者均记录持久会话目标、生命周期和预算控制；自动继续需受控，且目标不等于任务队列。 | 当前 `goal` 主要作为本轮任务账/提示字段使用（例如 `crates/exm-core/src/types.rs`、`crates/exm-core/src/orchestrator.rs`）；未找到目标 ID/revision、持久状态机与显式续跑控制。 | 缺失 | 不可把一次任务目标、cron 或 queue 冒充持久 goal；完成必须有验证证据，续跑必须有限额且可暂停。 | P0/P1，4.1–4.6；`agent-capability-parity` |
| 分层项目/用户上下文文件 | O3：工作区指令、用户与记忆文件分层注入并受预算控制；H3：发现项目规则文件、目录链和子目录上下文，带来源与安全检查。 | Core 会加载 Agent/组提示文件（`crates/exm-core/src/runtime/chat.rs`、`crates/exm-core/src/registry/agents.rs`、`crates/exm-core/src/registry/groups.rs`）；未发现通用项目目录/用户级上下文发现器。 | 部分覆盖 | Agent prompt 文件不等同项目上下文；增加来源/优先级/预算时须拒绝越界路径、敏感文件并保持内容为不可信指令。 | P1，6.1–6.3；`agent-capability-parity` |
| 程序化工具调用 / code execution | O4：OpenClaw 有受工具策略/沙箱控制的 shell exec；H4：`execute_code` 可经 RPC 调用白名单工具、过滤中间结果并实施资源上限。 | ExMachina 有 terminal、browser、MCP 和 spawn 等离散工具及运行进程边界；未发现允许脚本按授权组合工具并回传紧凑结果的共享入口。 | 部分覆盖 | shell 执行不能视为程序化工具组合；防止递归/自扩权/凭据访问，子调用必须继续走原授权与副作用闸门。 | P1，5.1–5.4、5.6；`agent-capability-parity`（复用 `agent-practical-workbench` 的受管进程基座） |
| 能力快照与延迟工具发现 | O1：`/tools` 报告当前会话可调用工具而非静态配置；H4：程序化子调用按可用工具白名单分发。 | `ToolGateway` 按身份/会话组装工具 schema：`crates/exm-core/src/tools/gateway.rs`、`crates/exm-core/src/runtime/chat.rs`；在途执行隔离变更也含能力快照任务。 | 部分覆盖 | 声明、依赖就绪和实际授权必须区分；CLI 查询不得把不可执行能力报告为就绪。 | P1，5.1、5.6；`agent-capability-parity`（依赖 `agent-practical-workbench` 3.1–3.4） |
| 记忆、技能与学习治理 | O3：OpenClaw 记录上下文/记忆来源及跨会话记忆边界；H1/H3 提供技能命令和项目上下文机制，但本次未验证等价的完整学习治理闭环。 | 已有分区记忆、知识库、技能和优化代码：`crates/exm-core/src/memory/`、`crates/exm-core/src/knowledge/`、`crates/exm-core/src/registry/skills.rs`；主流对标变更已完成。 | 部分覆盖 | 不重复建存储；候选须绑定真实证据、范围和版本，排除私密数据，支持审批/撤回/回滚。 | P1，6.4–6.6；`agent-capability-parity`（复用 `agent-mainstream-parity-3`） |
| 模型用途与可解释路由 | O1：模型命令能查看/切换当前模型和作用域；本次官方命令证据不等同于用途路由契约。H1：命令可查询模型目录和别名。 | Core 有用途路由模块 `crates/exm-core/src/model_routing/`，并有 `agent-model-routing` 主规格。 | 部分覆盖 | 新用途必须记录实际 provider/model、能力判定和回退原因；不能由默认模型猜测用途支持。 | P1，5.5；`agent-capability-parity`（增量扩展 `agent-model-routing`） |
| 子代理 / 子执行安全继承 | O1：提供当前会话子代理查询命令；H1 提供 `/subagents`；两者证据不替代完整隔离验证。 | Core 已有 spawn 和工具白名单：`crates/exm-core/src/tools/spawn.rs`、`crates/exm-core/src/execution_context.rs`；`subagent-spawn` 主规格及 `agent-practical-workbench` 任务覆盖底座。 | 部分覆盖 | 子执行只能继承或收窄项目、工具、预算、取消和产物权限，不可跨会话查询证据。 | P1，5.5；`agent-practical-workbench`（唯一责任：基础隔离；本变更只接入 parity 的后端/路由契约） |
| 执行后端（本地/容器/远端） | O4：OpenClaw 文档描述 gateway/sandbox/node 执行位置及审批；H4：文档提及 Docker/SSH/Modal 远端 code execution 后端。 | 在途工作已有受管进程和执行身份边界；`agent-practical-workbench`、`agent-exec-confinement` 正在补隔离底座；当前未见统一后端能力清单/选择协议。 | 部分覆盖 | 选择不得扩权或静默回落宿主；超时/断连需返回未知或失败，不重放写副作用。 | P1，7.1–7.4；`agent-capability-parity`（复用上述在途隔离任务） |
| 媒体产物、预览与外部交付 | O1：slash 参考暴露 TTS 等媒体控制入口；其本身不能证明跨媒体的产物登记/发布回执语义。Hermes 本次媒体交付端到端证据未验证。 | 已有图像暂存、媒体插件和通道 outbox：`crates/exm-core/src/image_stash.rs`、`crates/exm-gateway/src/ambient_media.rs` 及平台插件；无统一媒体确认契约证据。 | 部分覆盖 | 必须使用真实文件和连接器回执；外部发布默认确认，验证码/权限限制停止，未知回执不得重发。 | P1/P2，8.1–8.5；`agent-capability-parity`（复用 `agent-mainstream-parity-3` 产物能力） |
| 插件/动态命令与入口一致性 | O1：核心、插件、技能命令注册来源分层并受开关/授权控制；H1：共享命令注册表支持动态技能别名。 | Core 有插件与动态工具注册：`crates/exm-core/src/plugin.rs`、`crates/exm-core/src/tools/gateway.rs`；WebUI 直接调用多组 REST API，CLI 与聊天各自分发。 | 部分覆盖 | 插件不得覆盖核心命令；入口只能适配呈现，不能分叉权限、会话、审批和业务状态。 | P0/P1，2.1–2.7、9.1–9.2；`agent-capability-parity` |

## 入口盘点与重复项排除

本节是 1.2 的入口事实源。列出的“已实现”只表示当前代码存在对应入口，不表示已满足本变更的统一语义；“缺失/不一致”是后续实现范围。源码盘点日期同为 2026-11-21。

### CLI 顶层子命令

| 入口 | 当前实现与证据 | 缺失/语义不一致 | 现有规格/唯一归属 |
| --- | --- | --- | --- |
| 顶层 `exm` / `exmachina`、`-p/--print`、`--output-format`、`--session/-c/-r` | `crates/exm-cli/src/lib.rs:27-64`；裸命令进入 TUI，`-p` 走无头执行，已有 resume 优先级。 | 没有公共 CommandRequest/Result；命令错误和敏感字段尚未统一为稳定错误类别。 | `openspec/specs/cli-tui/spec.md`、`headless-print`；本变更 1.3、2.2、2.5。 |
| `tui`、`chat` | `crates/exm-cli/src/lib.rs:66-91`；TUI、readline/panel 和无头 chat 均能发起会话轮次。 | 交互面使用 panel 私有分发，尚未调用共享目录；运行中 steering/queue 尚不存在统一 CLI 语义。 | `cli-tui`；本变更 2.3–2.5、3.3。 |
| `install`、`doctor`、`gateway/serve`、`worker`、`openapi`、`mcp serve` | `crates/exm-cli/src/lib.rs:70-77,118-138,200-224`；安装、自检、服务、工作者、契约和 MCP 均有顶层入口。 | 命令目录/能力查询不覆盖这些运维入口；危险配置修改和输出脱敏仍由各 handler 自行处理。 | `onboarding-selfcheck`、`plugin-process-bridge`、`openapi-contract`；本变更 2.1–2.2、9.1。 |
| `agents`、`tasks`、`trajectory` | `crates/exm-cli/src/lib.rs:92-116`；可查个体、DAG 和轨迹。 | 未以通用 `status`/能力快照结果契约输出；子执行/轨迹跨会话安全边界需与统一命令审计接合。 | `agent-todo`、`subagent-spawn`；本变更 2.2、5.5、9.1。 |
| `group`、`agent`、`persona`、`config` | `crates/exm-cli/src/lib.rs:140-159,361-453`；组/个体/人设/配置的 CRUD 和切换均有子命令。 | 配置可通过 CLI 完成但没有与 WebUI/聊天共享 CommandDescriptor、作用域/身份和 JSON 错误协议；密钥参数需统一脱敏。 | `cli-tui`、`model-settings-ux`；本变更 2.2–2.5。 |
| `memory`、`knowledge`、`skill`、`cron` | `crates/exm-cli/src/lib.rs:160-179,455-552`；记忆、知识、技能、定时任务操作丰富。 | 现有能力不等于学习治理/上下文来源管理；动态技能命令缺命名空间冲突和能力快照接入。 | `agent-mainstream-parity-3` 已完成底座、`agent-learning-loop`、`context-files`；本变更 2.6、6.3–6.6。 |
| `approval`、`model`、`checkpoint`、`plugin` | `crates/exm-cli/src/lib.rs:180-210,227-263,346-359`；审批、模型档案、检查点和插件管理均有入口。 | 未统一审批/模型持久化的身份、项目/会话作用域和错误类别；插件命令不能覆盖核心命令的规则尚未由共享目录强制。 | `model-settings-ux`、`plugin-registry`、`plugin-security`、`plan-mode`；本变更 1.4、2.2、2.6。 |

### Panel/TUI 斜杠命令

`crates/exm-cli/src/panel/commands.rs:8-14` 的发现表当前包含：`help`、`exit/quit`、`version`、`workspace`、`clear`、`status`、`quiet`、`theme`、`caps`、`copy`、`new`、`resume`、`sessions`、`session`、`del`、`tasks`、`stop`、`undo`、`fork`、`flows`、`target`、`singles`、`groups`、`group`、`agents`、`agent`、`persona`、`model`、`config`、`memory`、`skills`、`cron`、`approvals`、`approve`、`deny`、`checkpoints`、`restore`、`doctor`。实际分派位于 `crates/exm-cli/src/panel/mod.rs:417`，帮助内容由 `HELP_GROUPS` 渲染。

| 现状 | 盘点结论 | 归属与排除 |
| --- | --- | --- |
| 既有命令实现 | 会话、模型、配置、审批、cron、skills/memory、状态和 TUI 辅助命令已有本地 handler；旧别名由 panel 直接匹配。 | 由 `cli-tui` 保持零回归；本变更只把它们映射到公共目录，不复制领域 handler。 |
| 入口缺失 | 发现表没有 `queue`、`steer`、`plan`、`spec`、`goal`，也没有统一 `approval`/`skills` 子命令树；`plan` 目前靠动态 `plan__mode` 工具和 UI/通道快捷裁决。 | 本变更 2.3–2.5、3.3、4.3–4.4 负责；已有 `plan-mode` 拦截器、`agent-todo` 清单不重复实现。 |
| 语义不一致 | `stop` 直接停轮；panel 普通文本在 `run_panel_with_session` 中同步等待 `chat::run_round`，不适合运行中异步 steering；`/resume` 只取最近会话，顶层 `-r/-c` 另有匹配规则。 | 本变更 1.3–1.4、3.2–3.6 统一协议；`cli-tui` 的已有交互和顶层参数保留。 |

### WebUI API 与按钮/控件

| 领域 | 当前 API/控件 | 当前状态 | 缺失/排除 |
| --- | --- | --- | --- |
| 会话与消息 | `client/src/api/sessions.ts` 的 sessions/chat/messages/events/stop/undo/edit/fork/snapshots/plan；`webui/src/views/ChatView.tsx` 会话列表、发送、停止、计划卡、审批卡和任务状态条。 | 已有 WebUI 功能面和 WS 事件呈现。 | 普通发送没有“运行中 steering admission”协议；没有独立「加入队列」按钮；goal/spec 未接入。由本变更 3.2、3.5、4.x 负责。 |
| 模型与路由 | `/api/llm/*`、`/api/llm/catalog`、模型选择器、`ModelRoutingEditor`。 | 模型档案、能力徽章和用途分配已有 UI。 | 与聊天/CLI 的同一命令语义、版本、权限和持久化结果未统一；复用 `model-settings-ux`，由本变更 1.3、2.2 负责公共包装。 |
| 配置/组/个体/人设 | `/api/config`、`/api/groups/*`、`/api/agents/*`、设置页和 `AgentSettingsDialog`/`GroupSettingsDialog`。 | 可通过应用按钮完成大量配置操作。 | CLI 必须具备等价无 UI 路径；按钮不能绕过公共授权、审批和审计。由本变更 2.2–2.5 负责。 |
| 审批/计划 | `/api/approvals/*`、`/api/sessions/:id/plan`；`ChatMessages` 的审批卡和 `PlanCard`。 | 已有批准/拒绝和计划回放呈现，且复用 `plan-mode`。 | `/plan status/show/approve/reject/edit` 统一命令尚缺；返回结果/请求 ID/错误类别未与 CLI/聊天统一。由本变更 4.4、9.1–9.2 负责。 |
| 技能/cron/记忆/知识/插件 | `/api/skills*`、`/api/cron*`、`/api/memory*`、`/api/knowledge*`、`/api/plugins*` 及对应设置视图。 | 既有治理 UI/API；存储事实源继续复用。 | 上下文来源 list/detail/disable/refresh 和学习候选治理未形成统一命令入口；插件动态命令需接入目录。由本变更 2.6、6.3–6.6 负责。 |
| 通道/媒体/工作台 | `/api/channels*`、`/api/asset*`、`/api/workbench/*`、语音端点；聊天附件、媒体预览和频道设置按钮。 | 平台插件、图片暂存、工作台和 outbox 已存在。 | 无通用媒体确认/未知回执协议；平台特定动作留在连接器，核心由本变更 8.x 补契约。 |

### 聊天 gate 与适配器

| 入口现状 | 当前实现与证据 | 差距/唯一归属 |
| --- | --- | --- |
| 闸门前置控制 | `crates/exm-gateway/src/platform/channel/gate.rs:42-233` 先处理 `/stop`、`/pair`、`/reset`/退役的 `/new`、`/sessions`、`/use`，再做群聊唤醒、身份、限流、消毒；Telegram、NapCat/QQ、Slack 等适配器消费 `GateDecision`。 | 普通消息进入后仍依赖现有 `ChannelRun`/chat 路径，尚无通用 slash command registry；`/queue`/`/steer` 未被 gate 解析。由本变更 2.1–2.2、3.4 负责。 |
| 运行中 steering | 当前 `POST /api/sessions/:id/steer` 在 `crates/exm-gateway/src/sessions.rs:905-943` 先 `stop_session` 再 `chat`；`client/src/api/sessions.ts` 仅提供该 stop-then-chat endpoint。 | 与不中断 steering 相反，必须改为 admission/检查点事件；由本变更 3.2、3.4–3.6 负责。 |
| 计划/审批快捷文本 | `crates/exm-gateway/src/platform/channel/exec.rs:379-519` 支持 `plan:yes`/`plan:no`、`ok:<id>`/`no:<id>`，且做来源用户/管理员校验。 | 这是已有审批兼容入口，不等同 `/plan`；保留别名并映射公共命令，不能复制计划拦截器。由本变更 4.4 负责。 |
| 普通文本与群聊旁听 | gate 的 `Allow`/`Ignore` 和 `record_ambient` 区分 @/私聊、主动插话和旁听；旁听写入 `imctx:`，不触发轮次。 | steering 回执和队列回执尚未结构化，不能把普通文本隐式入后续队列；由本变更 3.2、3.4、3.6 负责。 |

### 现有规格、在途变更与重复项判定

| 已有事实源 | 本变更处理方式 |
| --- | --- |
| `openspec/specs/cli-tui/spec.md` | 保留既有 panel/TUI 命令和无头入口零回归；本变更只增加公共目录适配和缺失的 queue/steer/plan/spec/goal 语义。 |
| `openspec/specs/plan-mode/spec.md` | 继续使用既有 plan 拦截、条目、审批和回放；不新建第二个写操作拦截器。 |
| `openspec/specs/agent-todo/spec.md` | `todo` 仍是会话执行进度，不改造成 goal/spec/plan 或后续队列。 |
| `openspec/specs/model-settings-ux/spec.md` | 复用模型档案、能力徽章和分配事实源；不在命令目录复制模型配置存储。 |
| `agent-task-queue` | 当前仅在 `openspec/changes/agent-practical-workbench/proposal.md` 作为能力名称出现，没有同名独立 change/spec；现有 `task_queue.rs` 是 Agent 自主并行/排队工具。用户显式 `/queue` 的会话/项目/来源/revision 语义由本变更负责，若实施时底层可复用则只做最小字段增量。 |
| `agent-practical-workbench`、`agent-mainstream-parity-3`、`long-horizon-iteration` | 作为在途/已完成依赖交叉引用；本变更不重复受管进程、浏览器、记忆、图像、TUI 和 cron 底座，只补本变更列出的契约缺口。 |

## 阶段与交叉归属

- **P0：** 建立公共命令契约、入口发现和安全矩阵；交付不打断 steering、明确队列以及 `/plan`、`/spec`、`/goal` 的命令边界。
- **P1：** 在既有隔离、记忆/技能、模型路由和 spawn 能力上补程序化执行、上下文治理与执行后端；不重建既有存储或受管进程实现。
- **P1/P2：** 统一媒体预览、确认和连接器回执；平台账号与平台特定自动化只由连接器承接。
- 责任变更始终按表中唯一责任列判定。`agent-practical-workbench`、`agent-mainstream-parity-3`、`long-horizon-iteration` 仅作为已有能力/依赖引用；除表中明确分配的基础隔离和已完成记忆/图像底座外，不在本变更复制实现。`agent-task-queue` 在 `agent-practical-workbench/proposal.md` 中作为能力名称被引用，但当前 OpenSpec change 列表中没有同名独立变更；其与现有 task queue 的范围须由任务 1.2 明确，不把它当成已完成规格。

## 本轮证据限制

此矩阵是 2026-11-21 的规划基线，不是实现完成报告。对外部文档未明确覆盖的 `/spec`、OpenClaw `/plan` 细节、Hermes 学习治理和媒体交付行为保留“未验证”；对应任务实施和验收前，状态不得改成“已覆盖”。后续版本更新须新增快照或变更记录，不覆盖本快照结论。

## 2026-12-15 本地覆盖复核

本次只更新 ExMachina 侧的判断。外部版本、采集日期、来源链接和未验证项仍以 2026-11-21 的 O1–O4、H1–H4 为准。上文的入口盘点是历史快照，以下按相同的 18 个能力项给出当前结论。

**判读方式：** 表中“部分覆盖”指出已有证据的范围，后列给出缺口。`T` 指[任务清单](tasks.md)的既有核验，`R` 指本次缺少 Rust 执行结果，`U` 指隔离客户端回归，`F` 指历史日志。新代码只有静态依据时，不能沿用旧测试推定通过。下表没有整项升级为“已覆盖”。独立通过的客户端行为另列，不能据此关闭后端任务。

### 本地能力与剩余风险

路径前缀 `C/`、`G/`、`L/` 分别指 `crates/exm-core/`、`crates/exm-gateway/`、`crates/exm-cli/`。阶段后的任务编号属于该行唯一责任变更。依赖的主规格和协作变更见上文交叉索引。

| 能力项 | 当前状态 | 用户可见行为、实现与证据 | 剩余风险与验收依赖 | 阶段及任务 | 唯一责任变更 |
|---|---|---|---|---|---|
| `/help` 与统一命令发现 | 部分覆盖 | CLI、TUI 帮助和 HTTP 目录按入口展示；`L/tests/command_help_isolated.rs` 对照生成矩阵和帮助（T2.7）。 | R：重验当前目录与真实入口；`unsupported_entry` 不能当作可执行。 | P0 2.1–2.7、9.1 | `agent-capability-parity` |
| `/model` 与模型配置 | 部分覆盖 | `C/src/command.rs` 定义 `model.use`；WebUI 实例能力设置与个体路由分离（U1）。 | R：CLI、通道、WebUI 同一档案切换的权限、落盘和错误仍待对账。 | P0 2.2–2.5、9.2 | `agent-capability-parity` |
| `/status`、会话状态与能力查询 | 部分覆盖 | `G/src/command_directory.rs` 按身份返回能力；`client/src/api/sessions.ts` 读取工作流关联（T4.5、T5.1）。 | R：重验项目归属、协议版本、依赖变化；目录可见不保证执行就绪。 | P0 2.7、4.5、5.1 | `agent-capability-parity` |
| 明确 `/queue` 与队列管理 | 部分覆盖 | `C/src/task_queue.rs` 维护序号、修订及事件恢复；`G/tests/session_queue.rs` 包含显式批次与跨会话拒绝（T3.1、T3.3、T3.6）。 | R：重验重启后待恢复、批次停止与实际出队；自动化编辑页测试只操作 cron。 | P0 3.1、3.3–3.6、9.2 | `agent-capability-parity` |
| 普通消息运行中 steering | 部分覆盖 | `G/src/sessions.rs` 的 `steer_session` 对运行中接纳返回 202；`G/src/platform/channel/exec.rs` 在运行锁前分流（T3.2、T3.4）。 | F1、R：须重跑写工具检查点与通道即时回执；`C/src/core/sessions.rs` 拒绝向运行中平级根隐式广播。 | P0 3.2、3.4–3.6、9.2 | `agent-capability-parity` |
| 显式 `/stop` 与取消 | 部分覆盖 | `G/src/platform/channel/gate.rs` 单独处理停止；WebUI 请求固定原目标，503 后不重发（U2）。 | F1、R：还需核验共享会话管理员、迟到写入、子执行和实际回收。 | P0 3.4–3.6、9.2 | `agent-capability-parity` |
| `/plan` 只读规划与批准 | 部分覆盖 | `C/src/plan.rs` 复用原计划清单；`G/src/platform/tests_channel_plan.rs` 验证聊天入口（T4.4）。 | R：U3 仅覆盖审批请求；计划条目批准后的真实回放及审计仍需跨入口核对。 | P0 4.4–4.6、9.2 | `agent-capability-parity` |
| `/spec` 编程规格 | 部分覆盖 | `C/src/workflow.rs` 的 `spec_update` 与 `spec_export` 分离；`L/tests/spec_command.rs` 核对显式导出（F2、T4.3）。 | R：需重验新项目绑定、导出及修改规格不批准计划；外部等价行为未验证。 | P0/P1 4.3、4.5–4.6、9.2 | `agent-capability-parity` |
| `/goal` 持久目标与有界续跑 | 部分覆盖 | `C/src/core/goal_continue.rs` 已有显式续跑与预算控制；`C/tests/goal_continue_e2e.rs` 有模拟裁决用例（T4.1–4.2、F2）。 | R：重验实际耗用、超时及重启；模拟裁决不证明真实模型质量。 | P0/P1 4.1–4.6、9.2 | `agent-capability-parity` |
| 分层项目/用户上下文文件 | 部分覆盖 | `C/src/context_files.rs` 按层发现、标注来源和裁剪；`C/tests/context_files_e2e.rs` 是集成入口（T6.1–6.3）。 | R：重验目录边界、冲突、单来源失败及实际模型请求的预算。 | P1 6.1–6.3 | `agent-capability-parity` |
| 程序化工具调用 / code execution | 部分覆盖 | `C/src/tools/programmatic.rs` 的 JSON 步骤按序调用原工具，输出逐步摘要（T5.2–5.4、T5.6）。 | F1、R：与任意脚本运行有别；需重验子调用审批、取消、限额和后端回收。 | P1 5.2–5.4、5.6 | `agent-capability-parity` |
| 能力快照与延迟工具发现 | 部分覆盖 | `C/src/command_extensions.rs` 的 `tool_surface_capabilities` 与模型工具面按作用域裁剪（T5.1）。 | R：需以当前宿主登记对照命令展示、模型实际收到的工具和执行时拒绝原因。 | P1 5.1、7.1–7.2 | `agent-capability-parity` |
| 记忆、技能与学习治理 | 部分覆盖 | `C/src/workflow.rs` 的 `learning_decide` 复用版本库；候选与转正分别记账（T6.4–6.6、U4）。 | R：来源换代、原生版本迁移、转正提交未知与交付失权仍需真实文件故障回归。 | P1 6.4–6.6、9.3 | `agent-capability-parity` |
| 模型用途与可解释路由 | 部分覆盖 | `C/src/orchestrator/model_routing/tests.rs` 有音频能力、候选耗尽及离线档案用例（T5.5–5.6）。 | R：需核对实际用途、请求与返回模型、回退原因和用量；U1 只验证配置请求。 | P1 5.5–5.6、9.4 | `agent-capability-parity` |
| 子代理 / 子执行安全继承 | 部分覆盖 | `C/src/tools/spawn.rs` 求交父级工具面；`C/src/execution_context.rs` 区分根、子执行与证据会话（工作台 5.1–5.5）。 | R：需重验父取消、共享预算与产物隔离；可选后端适配另归下行。 | P1 5.1–5.5 | `agent-practical-workbench` |
| 执行后端（本地/容器/远端） | 依赖缺失 | `C/src/exec_backend.rs` 定义选择和监督；`C/src/exec_backend/host_registration.rs` 要求独立 `HostBackendVerifier`。 | R、D1：缺生产核验方、批准镜像和真实回收证据。启动、回收未知均不能退回宿主执行。 | P1 7.1–7.4 | `agent-capability-parity` |
| 媒体产物、预览与外部交付 | 部分覆盖 | `C/src/media_delivery/service.rs` 区分提案、批准、发送、核验；双端已核对原会话决定及未知状态（U5）。 | R、D2：缺生产连接器、外发授权、资源结算和平台回执；用户批准不证明发布。 | P1/P2 8.1–8.5 | `agent-capability-parity` |
| 插件/动态命令与入口一致性 | 部分覆盖 | `C/src/command_extensions.rs` 重建技能与插件目录，`L/tests/extension_command.rs` 核对版本（T2.6、U6）。 | R：重新核对撤权、卸载后残留调用及命名冲突；目录安装请求不证明扩展可执行。 | P0/P1 2.6–2.7、9.1–9.2 | `agent-capability-parity` |

### 已覆盖的客户端行为（仅限列明范围）

以下各项只认 r79 同批次完整浏览器日志中的具名断言。`npm run test:ui` 使用隔离 REST/WS 夹具，WebUI 与桌面 UI 共 349 个不同用例，0 失败、0 未运行，关闭时 HTTP/WS 旁路为 0，退出码 0。可在 `scripts/ui-regression.ts` 及 `scripts/fixtures/console-detail-regression.ts` 按下表片段定位。

| 编号 | 本次确定性证据 | 日志用例名片段 | 结论边界 |
|---|---|---|---|
| U1 | WebUI 保存选定的全局语音能力，个体路由写入次数为零 | `model page stays instance-scoped and saves only global capabilities` | 不证明实际模型调用 |
| U2 | WebUI 改默认对象后只向原任务发一次停止请求，503 后显示错误并保留原历史 | `console stop retains original task scope on 503` | 不证明远端已停 |
| U3 | WebUI 批准时只提交预览过的原会话两项，排除后来到达的审批 | `session approvals batches only the selected source-session commands once` | 不证明工具或计划执行 |
| U4 | 390px 键盘展开技能全文、未声明依赖提示和原版本，零写入 | `console skill full instructions dependencies and original version` | 不证明版本库或学习转正 |
| U5 | WebUI、Desktop 各两项：切换撤回旧确认，未知写入保留原稿；迟到清单、重连不重发 | `media confirmation freezes source`、`media version changes discard late inventory` | 不证明真实字节、播放或外发 |
| U6 | WebUI 取消安装零写入，确认后仅提交一次原目录来源 | `console plugin installation confirmation stays instance-scoped` | 不证明安装或插件运行成功 |

配套检查：`npm run test:media-contract` 校验合成清单与错误语义，`npm run test:operation-context` 15/15、`npm run test:session-history` 17/17。`npm run test:connection-directory` 28/28 和 `npm run test:connection-fixtures` 36/36 属统一连接目录及协议替身，不能计作执行后端或媒体连接器验收。

### 失败记录与复现入口

原日志不入库。下列批次名相对仓库外的 `exmachina-validation-20261212-integrated` 证据目录；r78、r79 由各自的 `rNN-termination.json` 定位原始目录、总控和复核摘要。r79 的 `directory-review-r79.json` SHA-256 是 `40079e8f5a99db06040cf4b4239468e7f6d76d47b0cf6679e32ca2f7360de950`，记录同期日志、截图摘要和用例名。复核时先校对批次、来源和退出码，再查具名用例。离开原证据环境后，缺少文件应标为无法复核。

| 编号 | 观察结果 | 复核入口与限制 |
|---|---|---|
| F1 | 早期 `target/test-logs/final-core-steering.log` 2 通过、1 失败，写工具检查点报 `StorageFull`。`exm-core-lib-serial-final.log` 470 通过、9 失败、1 忽略，含停止、图像回灌和工具循环。 | T3.2 另有历史通过说明。此处保留原失败，磁盘清理不改变测试结果。当前须重跑 `C/src/runtime/tests.rs` 及 `G/src/platform/tests_channel_steering.rs`。 |
| F2 | 早期同目录 `final-core-workflow.log` 4 项、`final-cli-spec-integration.log` 和 `final-cli-tui-spec.log` 各 1 项报告通过。 | 限旧工作流和显式导出；没有当前构建及全入口验收证明。 |
| R | `cargo-fetch-r71.log` 与 `cargo-metadata-offline-r71.log` 退出码 101；前者代理连接失败，后者无法离线检出。`rustfmt-workspace-r71.log` 退出码 1，涉及 258 个路径。 | 命令分别为 `cargo fetch --locked`、`cargo metadata --format-version 1 --locked --offline`、`cargo fmt --all -- --check`。锁定 `https://github.com/ExMachina-Project/ExM-Core.git` 的 `b6487c6b924c7920d9466dba002f09300cffcbba`；当前缺本地提交与 cargo-nextest。 |
| F3 | r76 目录 21 通过、6 失败；r77 `r77-interruption-record.json` 记录完整 UI 缺退出码；r78 `check-scripts-r78.log` 的 TS2345 阻断浏览器。 | 各批次独立保留。U1–U6 仅取 r79 的 `ui-integrated-r79.log`；同批 `npm run check:scripts`、`npm run check:i18n`、`npm run build:webui` 通过，WebUI ESLint 仍有 33 个警告。 |

### 未验证依赖和责任

- **D1 · 7.1–7.4，执行后端。** `agent-capability-parity` 负责后端选择、登记和监督。受管进程与镜像基座由 `agent-practical-workbench` 提供。参见[执行后端契约](../../../docs/execution-backends.md)。当前可用磁盘低于 16 GiB 镜像门槛。`C/tests/execution_backend_remote.rs` 为本地替身，`C/src/exec_backend/container_tests.rs` 中 4 个显式忽略的真实容器用例须另行批准并验证；另缺 Windows 可中断 PTY 后端、冷启动后的原宿主核验。旧 worker、宿主浏览器和测试核验器均不能担保隔离。
- **D2 · 8.1–8.5，媒体交付。** `agent-capability-parity` 负责[通用媒体契约](../../../docs/媒体预览与交付.md)。真实字节和来源须通过 `C/src/media_delivery/source_binding_tests.rs` 等领域回归。账号、上传、互动、限流与真实平台回执由插件承接；线上缺 `MediaDispatchOwner`、费用和独立完成证明。`needs_verification` 不重发。厂商专有菜单和移动端原生功能不适用于核心追平，另作平台适配。
- **9.1–9.3，跨入口。** `agent-capability-parity` 负责契约与实际回执对账。依赖恢复后在隔离工作区运行 `cargo check --workspace --all-targets --locked`、`npm run test:rust`（nextest 0.9.96，串行、零重试）、`npm run test:rust-doc`、`cargo clippy --workspace --all-targets --locked -- -D warnings` 和 `npm run e2e`。按 `.github/workflows/ci.yml` 用 `EXM_OPENAPI_CONTRACT_EXCHANGES` 保存真实响应，执行 `cargo run -p exm-cli --bin exm --locked -- openapi --out "$RUNNER_TEMP/openapi.json"` 和 `python scripts/check-openapi.py "$RUNNER_TEMP/openapi.json" --exchanges "$RUNNER_TEMP/openapi-exchanges.json"`。还须逐条核对[命令安全矩阵](command-security-matrix.md)的权限、事件、最终效果和审计。以上 Rust、OpenAPI 及全入口回归本批未执行。
- **9.4，真实任务。** `agent-capability-parity` 负责对照结果，工作台负责隔离运行。9.4 引用的工作台 8.4 在当前[任务清单](../agent-practical-workbench/tasks.md)中无同号项，须确认映射。8.1 和 8.5 尚缺实际验收。MiniMax 三类任务须另获授权和费用、请求、token、工具步数预算，每批最多 90 分钟；目前未执行。
- **9.5，证据复核。** `agent-capability-parity` 负责矩阵。按原表核对 18 个名称与唯一归属、逐项检查来源和失败记录。新增“已覆盖”结论必须能定位到相同作用域的确定性断言、实际文件、事件或回执；只有源码、缺依赖、失败或退出码丢失时不得升级。最后运行 `openspec validate agent-capability-parity --strict` 并保留独立输出。严格校验只验证规格结构。

## 2026-12-29 执行后端验收更新

本节补充上述历史快照，外部项目版本与来源保持原记录。执行后端当前为部分覆盖，任务 7.1、7.2、7.3 已有实跑依据。PR #61 的 Linux CI 运行 52520625311、提交 `4da0bec6` 中，监督/能力/选择 52/52、耐久账本 4/4、宿主登记 25/25、管理权限 11/11、真实 loopback HTTP 16/16 全部逐项通过。对应源码至 `3bad9d46` 没有变化，具体契约见[执行后端文档](../../../docs/execution-backends.md)。

容器静态及领域夹具另通过 36/36，四项真实容器用例尚待专用 CI 实跑，7.4 保持未完成。新步骤固定既有工作台采用的 Debian 基座摘要，只访问一次性 CI Docker daemon、临时工作区和空客户端配置，不登记生产后端。生产独立核验 owner、真实产品后端和 Windows 可中断 PTY 能力仍保留原边界。该轮 CI 整体失败，后续文档测试、OpenAPI、E2E 继续独立验收。
