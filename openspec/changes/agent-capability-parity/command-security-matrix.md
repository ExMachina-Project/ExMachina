# 命令安全矩阵

## 口径

本矩阵与 `crates/exm-core/src/command.rs` 的公共协议配套。入口只提交
`CommandRequest`，不得在 CLI/TUI、聊天 gate 或 WebUI 另行决定领域副作用。
表中的“可见”只表示可以发现命令；真正执行前仍须由认证身份、会话/项目归属、
能力快照和既有审批事实源再次判定。

稳定拒绝类别只有协议中的 `forbidden`、`unsupported`、`conflict`、
`invalid_args`、`version_mismatch`、`not_found`、`unavailable`、
`approval_required`、`rate_limited` 和 `internal`。入口不得把拒绝文本重新交给
模型猜测执行，也不得用 `internal` 代替可诊断的权限、版本或参数类别。

## 维度定义

| 维度 | 允许值 | 判定原则 |
| --- | --- | --- |
| 入口 | `cli`、`tui`、`chat`、`web_ui`、`http`、受信任 `plugin` | 入口只影响呈现和能力裁剪，不改变命令 owner、权限或副作用。 |
| 身份 | `user`、`service`、`agent`、`system` | 角色来自认证/执行上下文；客户端提交的 actor 不能自行提权。 |
| 作用域 | `global`、`project`、`session`、`flow` | 目标资源必须属于当前身份和项目；跨会话正文不进入拒绝回执。 |
| 副作用 | `none`、`session_state`、`project_state`、`execution_control`、`approval`、`external_effect` | 先做版本、参数、归属和权限预检，再进入领域事实源。 |
| 审批 | `不需要`、`既有审批单`、`用户确认`、`管理员控制` | 命令入口不得降低既有工具、媒体、外部平台或停止操作的审批要求。 |
| 结果 | `succeeded`、`accepted`、`pending`、`rejected`、`failed` | `ok`、`status`、`error.category` 和 `requestId` 在入口间保持一致。 |

## 高风险与运行控制矩阵

| 规范命令/操作 | 允许入口 | 身份与作用域 | 副作用 | 审批/确认 | 允许条件 | 稳定拒绝类别 | 回执边界 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 普通消息 steering | `chat`、`web_ui`、`cli`、`tui` | 已认证用户；当前 `session`/`flow` | `session_state`、安全检查点引导 | 不新增停止审批；仍受当前运行授权 | 会话存在；运行中立即 admission，空闲按普通输入 | `forbidden`、`not_found`、`unavailable` | 只返回 `steering_accepted`/`accepted` 和检查点信息；不得回显其他会话正文；不得隐式生成 queue 项。 |
| `queue.add` / `/queue <指令>` | `chat`、`web_ui`、`cli`、`tui` | 已认证用户；当前 `session` + `project` | `session_state` | 按队列/项目写权限 | 指令非空、队列归属匹配、当前版本有效 | `invalid_args`、`forbidden`、`conflict`、`not_found` | 返回 queue ID、序号、revision、来源和状态；不返回其他队列项正文。 |
| `queue.list/edit/remove/move/clear` | `web_ui`、`cli`、`tui`；聊天仅暴露明确子命令 | 用户/管理员；队列所属 `session` + `project` | `session_state` | 所属用户；共享会话的清空/移动可要求管理员 | queue ID、revision 和归属匹配；编辑不得重放旧文本 | `not_found`、`forbidden`、`conflict`、`invalid_args` | 冲突只报告当前 revision/状态，不带被拒绝项的跨会话内容。 |
| `/stop` / `execution.stop` | `chat`、`web_ui`、`cli`、`tui` | 会话 owner 或明确管理员；`session`/运行 ID | `execution_control` | 管理员控制；沿用真实取消与回收闸门 | 目标运行属于当前会话，且取消令牌/回收可查询 | `forbidden`、`not_found`、`conflict`、`unavailable` | 返回真实 `accepted`/`succeeded`/`failed` 终态和运行 ID；不能把普通消息当 stop。 |
| `model.list/status` | 全部支持命令的入口 | 已认证用户；global/project/session 读作用域 | `none` | 不需要 | 能力快照允许当前入口查看 | `unsupported`、`forbidden`、`version_mismatch` | 只返回已授权模型摘要；密钥、完整 provider 配置和其他项目不出结果。 |
| `model.use` / 模型持久化 | `chat`、`web_ui`、`cli`、`tui` | 用户/管理员；明确 project 或 session 作用域 | `project_state` 或 `session_state` | 项目配置写权限；必要时配置审批 | profile/model 存在、能力匹配、版本未过期 | `invalid_args`、`not_found`、`forbidden`、`conflict`、`unavailable` | 返回规范 profile/model 标识和新 revision；不返回 API key；失败不得部分持久化。 |
| `approval.decide` / 批准计划或工具 | `chat`、`web_ui`、`cli`、`tui` | 审批 owner/授权管理员；`session` + 审批所属项目 | `approval`，随后可能触发受控副作用 | 必须匹配原审批单、身份和 revision | 单次决定幂等；目标未过期；领域审批事实源可执行 | `forbidden`、`not_found`、`conflict`、`version_mismatch` | 返回审批 ID、决定和真实执行/待执行状态；不回显其他审批单参数。 |
| `plan.status/show/edit` | `chat`、`web_ui`、`cli`、`tui` | 会话 owner；`session` | `session_state` | 查看不需要；修改需要会话写权限 | 复用现有 plan-mode 清单和 revision | `not_found`、`forbidden`、`conflict`、`invalid_args` | 显示当前会话计划项和来源；未授权计划内容不得泄漏。 |
| `plan.approve/reject` | `chat`、`web_ui`、`cli`、`tui` | 会话 owner/审批管理员；`session` + `project` | `approval` / `execution_control` | 既有计划审批，批准后逐项回放 | plan revision 匹配；写操作仍只在批准后执行 | `forbidden`、`conflict`、`version_mismatch`、`approval_required` | 拒绝保留计划；批准广播每项真实结果；不得把模型文本当已执行。 |
| `goal.start/edit/pause/resume/complete/block/clear` | `chat`、`web_ui`、`cli`、`tui` | 用户/管理员；最多一个 `session` goal | `session_state`，可能触发有界继续 | 目标变更不自动替换运行中轮次；resume/start 须明确 | ID/revision、状态机、预算和真实验证均满足 | `invalid_args`、`forbidden`、`conflict`、`version_mismatch`、`approval_required` | 返回 goal 状态/revision/note；不把 goal 变成 queue/cron；运行中改目标只返回等待或明确确认。 |
| `spec.draft/show/edit/clear/export` | `chat`、`web_ui`、`cli`、`tui` | 用户；`session`/`project` | 前四项 `session_state`；`export` `project_state` | 普通草拟不批准 plan；导出必须明确确认 | spec revision 匹配；export 路径在批准项目内且非敏感 | `invalid_args`、`forbidden`、`conflict`、`version_mismatch`、`unsupported` | 普通 `/spec` 不写 `openspec/`；导出回执显示目标路径和 revision，不回显凭据。 |
| 外部媒体发送/发布/评论 | `web_ui`、`cli`、`chat`、受支持 `plugin` | 用户授权；`session` + 真实连接器 | `external_effect` | 默认 `user confirmation`；仅本任务明确免确认可跳过一次 | 真实产物、目标摘要、连接器能力、权限和确认均存在 | `approval_required`、`forbidden`、`unsupported`、`unavailable`、`conflict` | 默认 `awaiting_user_confirmation`；验证码、权限、平台限制或未知回执立即停止，不能伪报成功或自动重发。 |

## 入口裁剪规则

1. **聊天：** 只有以 `/` 开头且命令存在于当前能力快照的文本进入命令服务；普通文本走 steering admission。未知或不支持的 slash 命令返回 `unsupported`/`invalid_args`，不能交给模型猜测。
2. **CLI/TUI：** 斜杠别名和顶层子命令都转换成相同 `CommandRequest`；既有命令的领域 handler 保留，但权限、版本和错误结果由公共协议包装。
3. **WebUI/HTTP：** 按钮提交规范命令请求，不模拟聊天文本；HTTP 只返回 `CommandResult`，不得用另一套状态码正文替代稳定 `error.category`。
4. **插件：** 只能注册带命名空间的 owner；核心命令名称/别名冲突在注册阶段拒绝。插件能力声明不等于依赖就绪或执行成功。
5. **身份与资源：** 服务端以认证上下文覆盖客户端 actor/role，并重新验证 session/project/flow 归属。任何拒绝结果只带必要的资源 ID、revision 和通用原因，不携带跨会话正文、密钥或完整参数。

## 确定性证据

- `crates/exm-core/src/command.rs` 的 `核心命令请求在入口夹具中往返且结果语义一致` 覆盖模型切换、审批、队列和计划请求，以及 mock CLI、loopback channel、HTTP fixture 三种 wire 形态。
- 同文件的 `result_wire_deterministically_redacts_sensitive_fields_everywhere` 验证结果数据、错误详情、事件和后续动作均经过统一脱敏，且结果没有 session/project/actor/原始 args 字段。
- 同文件的 `协议版本不匹配可被确定性识别` 验证未知协议版本不会被当作当前版本执行。
