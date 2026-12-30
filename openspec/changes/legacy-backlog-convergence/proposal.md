# Proposal

## Why

2026-11-05 ~ 11-06 立项的 5 个 OpenSpec 变更长期未推进勾选，但静态审计显示**大量实现已经存在，勾选严重过期**：

| 变更 | 表面进度 | 实际状态（静态证据） |
|---|---|---|
| `update-pipeline-and-deploy-isolation` | 0/14 | 双模式检查/状态机/apply-update.sh/ghcr job/deploy 模板/开发隔离 compose/WebUI 徽标/文档均已实现（`version.rs` deploy_mode/UpdatePhase、`release.yml` docker job、`deploy/docker-compose.yml`） |
| `session-search-and-history` | 0/20 | Store 检索/REST/快照 preview/CommandPalette/SessionHistoryModal/useSessionSearch 组件均在（`store_sqlite.rs:627`、`sessions.rs:636`） |
| `meta-agent` | 0/13 | 配置/数据层/工具组/审批路由/WebUI 开关与 badge/文档齐备（`meta.rs`、`tools/meta.rs`、`core/autonomy.rs:218`）；唯 3.1 轮内反思无证据 |
| `agent-exec-confinement` | 0/11 | 配置/降权/fs 圈禁/提权识别/`[root]` 审批路由/UI badge/文档/Dockerfile exm 用户齐备（`sandbox.rs` uid_gid、`approvals.rs:594`）；唯 4.2 root 环境实测未做 |
| `long-horizon-iteration` | 51/56 | 剩 6.1 托盘角标、6.2 版本比对人工验证、6.4 对话壳对齐、9.3 Super Agent、10.1 收口 |

僵尸勾选掩盖真实进度、剩余真缺口无人认领、主规格与归档流程被卡住。需要一个变更统一承接收口。

## What Changes

- **证据核查对齐**：对每个旧任务跑对应单测/e2e/类型检查/文档核对，证据成立的勾选同步回旧变更 tasks.md（附验收注记）——静态代码不算验收，必须以测试/文档一致为凭。
- **补真缺口**：实现唯一无证据的功能项（meta 轮内反思）；补协议文档增量字段（`docs/协议与契约.md` version 端点 deployMode/phase/exitCode）；核查并补齐 e2e 与 i18n 断言缺口。
- **环境受限项显式化**：生产镜像更新实操（update 3.4/5.2）与 root 环境降权实测（exec 4.2）标记 blocked-on-environment，产出可执行的验证脚本与手册，环境具备时一键验证。
- **归档收口**：上述完成后归档 4 个旧变更（delta specs 同步主规格），`long-horizon-iteration` 剩余桌面端/Super Agent 项转入本变更任务组承接。

### 不并入（明确排除）

- `agent-capability-parity`（活跃主线，本会话承接）
- `agent-practical-workbench`（活跃，12/76）
- `experimental-device-connectivity`（另一会话正在 dev 活跃开发）

## Impact

- **代码**：`crates/exm-core`（meta 轮内反思：orchestrator 循环钩子 + 测试）；无其他大改
- **文档**：`docs/协议与契约.md`（version 端点增量字段）、`docs/元智能体.md`（轮内反思小节）
- **OpenSpec**：5 个旧变更勾选对齐 + 归档；主规格同步
- **环境验证**：生产部署目录与 root 容器环境实操（blocked-on-environment 项）
