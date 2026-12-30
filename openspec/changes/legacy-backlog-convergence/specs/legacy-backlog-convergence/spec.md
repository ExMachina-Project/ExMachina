# Specification: legacy-backlog-convergence

## ADDED Requirements

### Requirement: 勾选状态与验收凭据对齐

旧变更（update-pipeline-and-deploy-isolation、session-search-and-history、meta-agent、agent-exec-confinement、long-horizon-iteration）的 tasks.md 勾选状态 SHALL 与实际验收证据一致：

- 勾选注记 MUST 标明凭据级别（A=cargo test / B=e2e / C=静态存在+类型或配置校验）。
- 仅有静态代码存在、无运行验证的任务 MUST NOT 直接勾选为完成；C 级勾选 MUST 附「缺运行时验证」标注。
- 需要生产/root/桌面环境的任务 SHALL 显式标记 `blocked-on-env` 并附可执行的验证手册或脚本，MUST NOT 因环境缺失而永久滞留或假装完成。

#### Scenario: 勾选对齐后进度真实

- **WHEN** `openspec list` 查看上述旧变更
- **THEN** 完成数反映已验收任务数；blocked-on-env 项注记可见

### Requirement: 轮内元认知反思（meta-agent 3.1 补实现）

`experiments.metaAgent` 开启时，工具循环 SHALL 在满足触发条件时执行一次轮内反思：

- 触发阈值：连续工具失败 ≥2 次，或步数 ≥8 且产出型工具结果占比 <30%。
- 每轮（单次 run）MUST 至多触发 1 次；反思自身失败 MUST 降级为 continue，不新增阻塞路径。
- 反思产出策略 JSON（replan / redirect / compact / continue）SHALL 注入后续循环的系统提示。
- 每次反思 SHALL 发 `meta.reflect` 审计事件（广播 + 落库，事件页可查）。
- 开关关闭时零行为变化（零额外 LLM 调用、零事件）。

#### Scenario: 连续失败触发反思

- **WHEN** metaAgent 开启且连续两次工具失败
- **THEN** 发出 meta.reflect 事件且后续系统提示携带策略注入

#### Scenario: 每轮一次上限与降级

- **WHEN** 同一轮内再次满足阈值或反思调用失败
- **THEN** 不再触发第二次；失败降级 continue，任务不中断

### Requirement: version 端点契约文档化

`docs/协议与契约.md` SHALL 收录 `/api/version/check` 与 `/api/version/apply/status` 的增量字段：`deployMode`（git|image|none）、`phase`、`exitCode`，及三模式语义与失败口径（镜像模式上游不可达返回 `updateAvailable:null`，MUST NOT 误报「未挂载仓库」）。文档字段 MUST 与 e2e 实际响应一致。

#### Scenario: 文档与实现一致

- **WHEN** 对照 e2e 的 version/check 响应与文档字段表
- **THEN** deployMode/phase/exitCode 三字段名与取值域一致

### Requirement: 旧变更归档与转承

上述 4 个旧变更（update-pipeline-and-deploy-isolation、session-search-and-history、meta-agent、agent-exec-confinement）在全部任务闭环（完成或 blocked-on-env 显式注记）后 SHALL 归档：delta specs 按主规格逐 requirement diff 无冲突后并入。`long-horizon-iteration` 剩余未完成项（托盘角标、对话壳对齐、Super Agent）SHALL 转承至本变更任务组 6，原变更随之归档。

#### Scenario: 归档后清单收敛

- **WHEN** 4+1 个旧变更归档完成
- **THEN** `openspec list` 不再显示它们；转承任务保留在本变更 tasks.md
