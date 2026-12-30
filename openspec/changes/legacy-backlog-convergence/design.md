# Design

## Context

5 个旧变更的实现审计（2026-11-22，全部基于静态证据 + 测试存在性）：

### 已实现且大概率可验收（勾选过期）

| 旧变更 | 实现证据（文件:行为） | 缺的验收 |
|---|---|---|
| update-pipeline 1.1/1.2 | `version.rs`：`deploy_mode()` 三态、`version_check_image`、e2e `deployMode 合法` 断言（main.rs:195） | 单测存在性确认（`cargo test -p exm-gateway --lib version`） |
| update-pipeline 2.1~2.3 | `update_job_running`（state+PID+30min）、`write_update_state`/`UpdatePhase`、apply-update.sh 状态机、apply 400/409 分支 | e2e apply/status 断言面；shellcheck |
| update-pipeline 3.1~3.3 | `release.yml` docker job（ghcr/login/tags/latest）、`deploy/docker-compose.yml`、根 compose `exmachina-dev` 隔离 | compose config 校验；actionlint |
| update-pipeline 4.1/4.2 | WebUI `versionCheck`/deployMode 徽标（cards.tsx:331）；安装指南 43-58 行 | `docs/协议与契约.md` version 端点字段未收录（**真缺口**） |
| session-search 1.x~5.x | `store_sqlite.rs:627` search_sessions（含 1328 行测试）、REST `sessions/search`、`snapshot_preview`（sessions.rs:636）、CommandPalette/SessionHistoryModal/sessionSearch 组件、HistoryOps | 分组逐项测试跑通 + webui tsc/i18n-check + e2e |
| meta-agent 1.x/2.x/4.x/5.x 部分 | `meta.rs`（system_observation）、`tools/meta.rs`（observe/propose/build + meta_json）、`core/autonomy.rs:218` meta_agent_tick、`approvals.rs` [meta] 路由、设置页 metaAgent 开关、审批卡 🧠 badge、docs/元智能体.md | 各分组单测逐项跑通 + e2e |
| exec-confinement 1.1~1.3/2.1~2.3/3.x | `config` exec_user/exec_home、`sandbox.rs` uid_gid 降权 + bwrap --uid/--gid、`allowlist::is_elevation_command`、`approvals.rs:594` [root] 路由（root 执行 + 前缀剥离）、设置页 execUser、审批卡 🚨 badge、安全模型 §执行身份约束、Dockerfile:63 exm 用户 | 单测逐项跑通（core/tests.rs:675 已有提权测试） |
| long-horizon 4.7/8.1~8.6 | 8.2/8.3/8.5/8.6 注记「已转入 land-usability-hardening 完成」 | 无（转承变更已闭环） |

### 真缺口（无任何实现证据）

1. **meta-agent 3.1 轮内反思**：触发阈值（连续失败≥2 / 步数≥8 且产出占比<30%）+ 每轮 1 次上限 + 策略 JSON 注入——全仓 grep `reflect` 无实现痕迹。
2. **docs/协议与契约.md** version 端点增量字段（deployMode/phase/exitCode）——文档未收录已实现的行为。
3. **update-pipeline 3.4/5.2 生产迁移实操**、**exec 4.2 root 环境实测**——需要生产/root 环境，本会话不可代做。

## Goals / Non-Goals

**Goals**
1. 勾选与现实对齐：每个旧任务以「测试通过 / 文档一致 / 组件存在且类型检查过」为验收凭据，同步勾选并附注记。
2. 补齐 2 个真缺口（meta 轮内反思、协议文档字段）。
3. 环境受限项产出验证脚本/手册，显式标记 blocked 状态而不是假装完成。
4. 归档 4 个旧变更（delta specs → 主规格），long-horizon 剩余项转入本变更。

**Non-Goals**
- 不重写任何已实现功能；发现实现缺陷时记录为独立任务，不顺手重构。
- 不动 3 个活跃变更（capability-parity / practical-workbench / device-connectivity）的任何 artifacts。
- 不做生产部署操作（3.4/5.2/4.2 留环境就绪后执行）。

## Decisions

### D1 验收凭据分级

- **A级**：`cargo test` 对应过滤词全绿（引用测试名）。
- **B级**：e2e 断言存在且 `cargo run -p exm-gateway --example e2e` 通过（或注明为何跑不了——并发会话锁 target 时记录 blocked）。
- **C级**：文档/组件存在性 + `tsc --noEmit` / `i18n-check` / `compose config` 等静态校验。
- 勾选注记必须写明凭据级别；C 级勾选同时标注「缺运行时验证」。

### D2 旧变更处理方式

- **勾选同步写回旧变更 tasks.md**（不新建平行清单）——保持 openspec list 进度真实。
- 4 个旧变更全部任务闭环（含 blocked 显式注记）后立即归档（`openspec archive`），delta specs 同步主规格。
- `long-horizon-iteration` 的 6.1/6.2/6.4/9.3/10.1 五项**转入本变更任务组 6 承接**（原变更随之归档）。

### D3 meta 轮内反思实现口径（复用既有模式）

- 挂点：orchestrator 工具循环步进处（`take_steering` 同层），不新建后台任务。
- 触发：连续失败≥2 或（步数≥8 且产出型工具结果占比<30%）；每轮（一次 run）1 次上限，`meta_state` 独立计数。
- 动作：LLM 自评一次（复用 meta_agent_tick 的 Eval 模式），策略 JSON ∈ {replan/redirect/compact/continue}，注入后续循环系统提示；失败降级 continue（零新增阻塞路径）。
- 审计：`meta.reflect` 事件（orchestrator.emit 落库，事件页可查）。
- 默认关：`experiments.metaAgent` 开启时才生效（与 meta-agent 变更口径一致，不新增开关）。

### D4 与并发会话的隔离

- 另一会话在 dev 活跃开发 device-connectivity（core 多文件 dirty）。本变更：
  - 只改 `crates/exm-core/src/orchestrator.rs`（反思钩子）+ `core/autonomy.rs`/`meta.rs`（如需辅助）——先 `git status` 确认这些文件是否 dirty，dirty 则协调后再动。
  - 不碰 config/、device 相关文件；不 stage/commit 任何东西。
  - 全量验证跑不了时（target 锁/编译冲突），记录 blocked 并用单测过滤词隔离验证。

## Risks / Trade-offs

| 风险 | 缓解 |
|---|---|
| 大批量勾选把「静态存在」误判为「已验收」 | D1 分级 + 注记凭据；C 级显式标注缺运行时验证 |
| 归档时 delta specs 与主规格冲突（主规格已手工演进） | 归档前逐 requirement diff，冲突项列入任务再决定 |
| 反思钩子动 orchestrator.rs 与并发会话冲突 | 动手前检查 dirty 状态；必要时等对方收口或改到最小 diff |
| 生产实操项永久 blocked | 产出验证脚本 + 手册，环境就绪即可执行；变更不因它们不归档（显式移交） |

## Migration Plan

无数据迁移。归档 4 个旧变更时 specs 增量并入主规格；`openspec list` 进度即恢复真实。
