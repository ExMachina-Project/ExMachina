# Design

## Context

动机见 `proposal.md`。当前 `GroupMeta.primary`、`registry/agents.rs::primary` 和 `orchestrator.rs` 的规划/DAG/收束都以主智能体为中心；`task.rs` 提供拓扑/并发执行。`collaboration.rs` 明确是用户定向 fan-out、固定成员各自持会话，既不能自主分工也不该被悄悄改义。

`runtime/chat.rs` 已支持独立 Agent 工具循环，模型路由按调用者配置生效；`agent-practical-workbench` 已规划执行身份、根预算、停止、真实完成和重启回收。本设计消费这些底座，不把当前有待修复的旧执行行为当作已满足。

用户选定平级协作加任务级临时汇报者；不是固定选一个新指挥体，也不是用多数票替代证据。

## Goals / Non-Goals

**Goals:** 同一网关/已批准工作区内可运行的平级组；协作对等但权限分离，任务板原子、消息有界、汇报可追溯。

**Non-Goals:** 不做跨网关共识/无限扩容，不放开递归 spawn，不自动合并任意并行文件修改，也不把宿主调度器伪装成新的 LLM 总指挥。

## Decisions

### 1. 先按组类型分流，再解析成员身份

`GroupMeta` 增加默认 hierarchical 的类型；peer 创建不要求 primary，若提交固定 primary 则明确校验提示移除，不沿用其特权。组详情、导入导出、模型设置、目标选择及通道绑定保留类型，禁止运行中修改类型；类型转换需显式操作并只作用于新建会话，既有会话继续其快照语义。

Core 在要求 orch_id/primary 之前分流到 peer runner，防止“没有 primary”使准备状态或模型路由就失败。peer 成员路由遵从成员配置/组默认，不让临时汇报者覆盖固定模型。

备选：保留 primary 但把称呼改成平级。拒绝：仍有统一规划和权限中心，不能满足新组类型。

### 2. 根任务、任务板、成员实例和消息分层

根记录有 groupSession/runId/workspace/rosterSnapshot/authorization/budget/cancel/reporter/revision。成员实例有 instanceId/definitionId/executionId/evidenceSession；同档案可在配置上限内多个实例，身份由宿主创建。成员只能提议工作，不能自行无限创建实例或修改编成。

任务记录 `taskId/objective/acceptance/dependencies/owner/status/revision/evidence/blockers`；状态至少 proposed/ready/claimed/running/review/done/blocked/cancelled/interrupted。claim 原子独占，transfer 先 proposed 再由目标接受和 CAS 交接；失败/拒绝维持旧所有者。循环依赖与自指在写入时拒绝。

消息有 messageId/fromInstance/to/taskRef/causalRef/sequence；服务端覆盖 from、校验接收方和任务归属，持久化再触发唤醒。没有进展的重复消息不重新唤醒。备选：自由文本聊天室做全部协调。拒绝：无法原子认领、可恢复或证明谁有执行权。

### 3. 成员自主，宿主只做确定性运行治理

入站任务建立共享目标与初始待分解事项；对当前可用成员做一次有界启动通知，成员通过同一协作工具提出/认领任务与发消息，不由隐藏 primary LLM 统一规划。调度器只推进有依赖满足且有所有者的事项、分配受限并发槽并校验权限。

初始硬顶：每根最多 8 个活动实例、并发不高于原全局限制、128 个任务、256 条消息、每项最多 4 次转交、10 分钟总截止和根调用预算；配置允许收紧，放宽仍有强制上限。无 ready 但未终态、消息往返无新证据或用完预算则 block 并请求用户，不无限发“继续思考”。子实例不能 reset 根计数。

### 4. 共享黑板不等于共享私有历史

共享目标/约束/验收、任务板、公共消息与证据引用；实例私有工具轨迹按现有权限从控制台展开，不能自动广播给其他成员。指令记忆开时共享适用只读快照，关时携带可信用户约束原文；上下文剔除/记忆图均不是 peer 可运行的前置开关。

协作工具按根授权和该成员能力交集解析，角色平等不代表全工具，汇报者也一样。未知效果 MCP/插件/终端按有副作用处理。共享工作区先用项目级写互斥（已知只读可并发），执行前重检文件/资源版本；可识别独立资源的后续细粒度优化不改变防覆盖契约。

备选：每成员自由改同一目录最后写入胜出。拒绝：会覆盖未读变更，协作完成无法审计。

### 5. 临时汇报者是一项工作，不是权力

用户显式指定优先，否则取本次可用实例中稳定排序的第一位，公开选择原因；任务结束角色失效。汇报者不可改其他成员权限/任务状态或检索其私有记忆，仅依据公共证据生成最终答复。失效时在剩余成员按同规则替换，不重跑已完成工作。

任务 done 需要满足验收/证据校验或用户明确认可；意见冲突记为 blocker，不能由汇报者或多数文本票盖过失败测试。需要新增范围/对外副作用继续走用户授权，而不是协作讨论即获准。

### 6. 停止、重启和入口集成

单实例 stop 与全根 stop 分离；全根先关闭消息/认领准入，再取消模型/工具等待、失效迟到审批并收敛资源。持久状态不是活句柄；重启将不明进行项标记 interrupted/unknown-effect，显示核验入口，绝不仅凭租约超时重放写操作。

新增任务板/消息/实例和 reporter 状态查询，经统一 command service 暴露 `/peer` 操作，UI 与 CLI/TUI/通道同源。沿用 WS 与 session 活动快照，事件需根/实例/任务/版本，重连按版本去重；不得把整个其他会话轨迹混进主视图。

`collaboration-v1` 只需能把 peer 组解析为合法 target，用户原显式 recipients 仍是外层边界；不自动召唤房间其他对象。导入/导出 peer 需能力版本，旧客户端不能编辑不识别的组类型以免丢字段。

## Risks / Trade-offs

- [没有固定领导导致无人做决定] → 原子任务板、任务级汇报、无进展硬顶和用户裁决，先保证有界受阻再优化成功率。
- [提议被理解成授权] → 工具侧交集校验与来源标签，禁止模型提供 actor/取消范围。
- [共享项目写锁降低并行度] → 首版优先可靠，读与独立实例规划并行；不为速度自动建未知 worktree 或合并补丁。
- [多实例产生重复工作/费用] → 原子认领和幂等消息，根预算含规划/协调/汇报所有调用。

## Migration Plan

1. 缺省类型保持 hierarchical，内置组不转换；新 peer 元数据只在显式创建时产生。
2. 首批只在隔离夹具验证两到三成员自主分工/互转/并发冲突/停止/恢复，前置复用工作台身份和预算验收。
3. 界面再开放新类型创建；文档清楚区分独立智能体、层级组、平级组、项目协作群聊。
4. 回退先停止 peer 任务，旧版本只继续支持层级组；不能把未知 peer 数据降格为默认 primary 执行。不改生产组、不自动部署。

### 实现收口与待验证边界

身份、状态/证据、同源命令、项目写屏障、人工核验、未知提交关闭准入和隔离回退的长期契约集中在 `docs/平级组.md`。根/索引提交未知除原根外还关闭原会话准入，索引缺失不能成为另起新根的理由；无宿主的持久 active 也须显式 recover。交付后的用户异议刷新当前宿主报告，不重用旧模型摘要。

核验记录在项目单文档中保留有界历史，不随下一根覆盖。成员当前资格在每次模型/工具边界重查；文件读取前后指纹一致才登记本实例写前置版本。peer 动作保留满额时拒绝新动作，不淘汰旧失败或验收依据。耐久能力只在 POSIX 网关公布。

新增 Rust/REST/UI 用例和 CI 入口仅已编写；按用户要求，测试、类型检查、构建、浏览器、真实模型和严格 spec 门禁留到全部开发结束后统一运行，任务验收复选框保持未勾选。独立计数 provider 不替代真实模型或独立产物 oracle，生产组、会话、配置和部署均不自动修改。

原reporter代际、根/成员实际round及turn耐久冻结，A→B→A和下一轮不复活旧维护owner；旧缺字段保持
可读但不补签。新runner真实admission才登记原成员，治理capture缺登记保持keep。片段维护复用共同
claim ID/闭合用途/runId预算轴和member动作轴，双精确usage及peer快照确认后才签本次receipt；投影在
锁等待后和最终rename前再核owner，peer锁不得反向取得投影锁。共同发布未知阻止新peer根，不倒改费用。
普通/片段/指令模型同poll先接Ready provider回执，再看取消；KnownReceiptAccounting使记账异常或Drop
关闭原根/会话，typed用量提交未知贯穿成员、汇报、bootstrap和外层，不经.ok()/普通失败吞掉，也不补
第二模型。通用finalize也先保typed用量未知，run.error带稳定code/usageCommitUnconfirmed及不可重放字段，
以failed而非清理信号造成的cancelled收束。12个project_wire、15个receipt领域、7个runner/收尾及新增2个
指令bootstrap回归未运行；真实事件oracle核Envelope.payload.type和payload，不用错误层级作空过断言。
6.2兼容链另补旧层级converge不得吞typed会计未知或在原轮次失效后生成fallback；非peer请求同poll
provider Ready先结算再核正文。新增3个真实converge入口夹具仅编写，普通网络失败原聚合行为保持。

Flow只读旁观与显式管理复用同任务板；管理/证据导航冻结原session/workspace/selectionRevision，二次
选择失败保无输入/控制壳和独立错误，用户返回只新核验原根，不续旧票据。三面板layout清理取消health
等待后的旧发送；裁决冻结原owner、根选择token、快照和事件代际，侧栏重渲染不替换原快照。相关9个
Flow、6个desktop离线及12个共享维护浏览器回归已接实际runner但未运行，任务5.3/5.4不可据此勾选。
