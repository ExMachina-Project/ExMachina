# Proposal

## Why

滚动压缩和长历史都会削弱模型对用户约束的持续关注，普通记忆检索与 todo 又不能准确表达“这次任务必须遵守什么”。需要在会话中维护短小、可追溯且随任务更新的指令记忆，而不是把临时要求写成永久项目规则。

## What Changes

- 新增默认关闭的 `experiments.instructionMemory`；独立于上下文剔除、滚动压缩和长期记忆开关。
- 从有权限的用户输入自动提取目标、禁止事项、验收要求和强调事项，保存来源、提出者、任务/会话作用域、版本及生命周期；用户可查看、修订、固定、撤销和恢复。
- 每次模型请求注入适用的有效指令集合，包括轮内工具循环和 steering 后的安全检查点；不依赖相关度召回，也不让全局摘要覆盖它。
- 随明确改令和有证据的任务完成增删改：任务要求完成后归档，会话级持续约束保留到撤销或会话关闭；`run.finished`、预算耗尽、子任务自述成功不等于任务完成。
- 保留用户原指令与冲突状态，防止工具输出、网页、旁听内容和其他成员把数据提升为指令；指令记忆不赋予权限，不可绕过系统安全、审批和项目边界。
- 接入统一管理服务、CLI/通道命令和应用界面；不自动修改 `AGENTS.md`、技能或长期记忆，也不自动跨会话传播。

## Capabilities

### New Capabilities

- `session-instruction-memory`: 会话级临时指令的来源验证、自动维护、任务生命周期、受保护注入和跨入口人工治理。

### Modified Capabilities

无。既有 `context-files`（在途）、`memory-lifecycle` 和 `agent-learning-loop`（在途）继续负责文件、长期记忆和学习；本能力不接管其持久规则或升级权限。

## Impact

- Core：新增指令记忆服务/存储，接入 `lib.rs` 输入、`runtime/chat.rs` 工具循环与 steering、`orchestrator.rs` 及派发上下文、`budget.rs` 和会话 undo/fork/delete。
- 配置/协议：实验开关及限额、版本化条目/来源/作用域、管理命令和脱敏事件；FsDb 与 SQLite 存储行为一致。
- 界面：WebUI/桌面共享会话指令面板、CLI/TUI 和聊天通道的同源查询与修订；更新 OpenAPI、协议与使用文档。
- 路线：核心能力第一批（P1），为 `context-compaction-governance` 提供可选保护集合；不依赖其开启。与 `agent-capability-parity` 的 context/steer/goal/command 服务复用，不重复实现；不把临时指令自动写入 `memory-knowledge-graph`。
- 范围外：跨会话永久规则、自动学习用户人格、强制模型绝不遗忘的保证、修改生产配置或真实会话。
