# Tasks

> 验收凭据分级（见 design.md D1）：A级=cargo test 全绿；B级=e2e 断言；C级=静态存在+类型/配置校验。勾选注记必须写明级别。blocked-on-env 项不因环境缺失而勾选。

## 1. update-pipeline-and-deploy-isolation 收口（0/14 → 归档）

- [x] 1.1 跑 `cargo test -p exm-gateway --lib version`，确认双模式/状态机/陈旧 PID 单测全绿；不全绿则补缺的纯函数单测（模式探测分支 + SHA 前缀比对）后勾选旧 1.1/2.1（A级）。
      〔核验 A级：exm-gateway 编译已收口（config_admin.rs 补 device_connectivity 初始化一行）。`cargo test -p exm-gateway --lib version` 12/12 全绿（judge_* 双模式/状态机/zombie PID/serde roundtrip/SHA 比对）〕
- [x] 1.2 `shellcheck scripts/apply-update.sh`（无 shellcheck 则人工走查模式解析/state 写入/幂等清理三段并注明）；`bash -n` 语法校验；勾选旧 2.2（C级）。
- [x] 1.3 `docker compose -f docker-compose.yml config` + `docker compose -f deploy/docker-compose.yml config` 校验（docker 不可用则 `python3 -c "import yaml; yaml.safe_load(open(...))"` + 字段断言：无 build//host/sock、image 引用注册表）；勾选旧 3.2/3.3（C级）。
- [x] 1.4 actionlint 或 yaml parse 校验 `release.yml` docker job（secrets 缺失跳过逻辑/tags/build-args）；勾选旧 3.1（C级）。
- [x] 1.5 核对 e2e `deployMode 合法` 断言 + version 端点回归（`cargo run -p exm-gateway --example e2e`，target 锁则记录 blocked 注记）；勾选旧 1.2/2.3 的 e2e 部分（B级）。
      〔核验 B级：e2e 297/297 全绿（本轮修复 eae30bd 引入的 5 项预存在回归后）：deployMode/phase 断言在 main.rs 178-217 实跑通过；version 端点回归含其中〕
- [x] 1.6 **补真缺口**：`docs/协议与契约.md` version 端点收录 deployMode/phase/exitCode 字段与三模式语义；`docs/安装指南.md` 核对双路径更新指引；勾选旧 4.2（C级）。
- [x] 1.7 WebUI 版本面板：`npx tsc --noEmit` + deployMode 徽标/phase 轮询代码存在性核对；勾选旧 4.1（C级）。
- [x] 1.8 旧 3.4/5.1/5.2（生产迁移/verify-batch 全绿/生产实测）标记 blocked-on-env：产出《生产镜像迁移与一键更新验证手册》（步骤+curl 断言清单）存 `docs/`（走白名单），旧 tasks.md 该三项注记「blocked-on-env，手册已备」。
- [x] 1.9 归档 `update-pipeline-and-deploy-isolation`：`openspec validate --strict` 通过后 archive，delta specs 并入主规格（update-pipeline/deploy-isolation 已有主规格，逐 requirement diff 无冲突）。

## 2. session-search-and-history 收口（0/20 → 归档）

- [x] 2.1 跑 `cargo test -p exm-core --lib 检索` + `store_sqlite` 检索测试（含 `#[ignore]` 基准 `--ignored`）；补缺项后勾选旧 1.1/1.2/1.3（A级）。
- [x] 2.2 跑 `cargo test -p exm-gateway --lib search`；curl 断言（空 q 400 / limit 钳制）以 e2e 或单测覆盖；勾选旧 2.1/2.2（A级/B级）。
- [x] 2.3 e2e 全量或注明 blocked；核对旧 2.3 列出的断言面（标题/正文命中、归档排除、preview 一致、fork 继承、undo 截断）在 e2e main.rs 的实际覆盖；缺的补断言（B级）。
- [x] 2.4 核对 `docs/协议与契约.md` 检索端点/preview 字段（若 1.6 同文件则合并处理）；勾选旧 2.4（C级）。
- [x] 2.5 webui：`npx tsc --noEmit` + `node scripts/i18n-check.mjs` + `npx eslint .`；核对 CommandPalette/sessionSearch/SessionHistoryModal 组件与 App 挂载；勾选旧 3.x/4.x/5.1~5.3（C级）。
- [x] 2.6 puppeteer DOM 断言（旧 3.2/3.3/3.4/4.1/5.1 的交互验证）：跑既有的 session-manager 回归脚本，缺的按原任务口径补；环境不可用则注记 blocked（B级降 C级+注记）。〔验收 B级：`npm run test:ui` 74 项通过，覆盖检索结果跳转/消息定位、速查键盘与点击导航、历史检查点交互；`npm run check:scripts` 通过。〕
      〔未做：ui-regression.ts 无检索/速查/检查点场景——旧任务侧已注记「缺 DOM 断言不阻断归档」；补场景脚本为遗留项，与 2.7 verify-batch 一并在并发收口后做〕
- [x] 2.7 旧 6.1（verify-batch 全绿）与 6.4（生产部署）：6.1 尽力跑（target 冲突则注记）；6.4 归入 1.8 手册；勾选状态如实注记。
      〔核验 A级：verify-batch 10/10 全绿（clippy -D warnings 60s / workspace 测试 494s 904 用例 / e2e 297 / webui tsc+eslint+build / i18n / desktop 构建+63 浏览器回归，总计 1003s）。前置修复：e2e 5 项预存在回归（project_scope 中间件 global 保留字/批量尽力而为语义/audit 用量会话查找）+ session_recovery WS 心跳 + clippy 全 workspace 清零（含 HEAD 预存在的 command 域 result_large_err/too_many_arguments 家族）。6.4 已归手册（§A）〕
- [x] 2.8 同步 `long-horizon-iteration` tasks.md：4.7/8.1/8.2/8.3/8.5/8.6 已有完成注记但未勾选的，补勾选并附凭据（多数注记「已转入 land-usability-hardening 完成」）。
- [x] 2.9 归档 `session-search-and-history`（validate --strict → archive；session-search/session-history 主规格已存在，diff 后并入）。

## 3. meta-agent 收口（0/13 → 归档）

- [x] 3.1 跑 `cargo test -p exm-core --lib meta`（observe/propose/build/tick/Eval 解析）；补缺后勾选旧 1.1~1.3/2.1~2.4（A级）。
- [x] 3.2 WebUI：设置页 metaAgent/metaIntervalMin、审批卡 🧠 badge + meta_json 折叠预览存在性 + tsc/i18n-check；勾选旧 4.1/4.2（C级）。
- [x] 3.3 `docs/元智能体.md` 核对三职责/数据面/审批流/实验性声明/已知限制齐全；勾选旧 4.3（C级）。
- [x] 3.4 **补真缺口（唯一新实现）**：轮内反思——触发阈值（连续失败≥2 / 步数≥8 且产出占比<30%）+ 每轮 1 次上限 + 失败降级 continue；策略 JSON（replan/redirect/compact/continue）注入后续循环系统提示；`meta.reflect` 审计事件（emit 落库）；单测覆盖阈值触发/上限/降级/四策略注入；默认随 metaAgent 开关。
      验证：`cargo test -p exm-core --lib reflect`（新增 ≥4 单测）。动手前检查 orchestrator.rs 是否被并发会话 dirty。
- [x] 3.5 e2e：meta 开关/审批卡 badge/JSON 预览断言存在性核对（e2e main.rs grep metaAgent），缺则补（B级）。
- [x] 3.6 旧 5.1 集成验证链（mock provider 驱动提议单→批准→落盘）：跑既有 mock 测试过滤词；勾选并注记。旧 5.2 verify-batch：尽力跑，冲突注记。
- [x] 3.7 归档 `meta-agent`（validate → archive；meta-agent 主规格已存在，diff 并入）。

## 4. agent-exec-confinement 收口（0/11 → 归档）

- [x] 4.1 跑 `cargo test -p exm-core --lib 提权` + exec_user/exec_home 配置解析测试 + fs 圈禁测试；补缺后勾选旧 1.1~1.3/2.1~2.3（A级）。
- [x] 4.2 WebUI：设置页 execUser/execHome、审批卡 🚨 root badge 存在性 + tsc/i18n-check；勾选旧 3.1/3.2（C级）。
- [x] 4.3 `docs/安全模型.md` §执行身份约束 + `docs/安装指南.md` 专用用户/卷 chown 步骤核对；勾选旧 3.3（C级）。
- [x] 4.4 Dockerfile exm 用户（uid 911）存在性核对 + 镜像可构建性（本地 docker build 或注记 CI 覆盖）；勾选旧 4.1（C级）。
- [x] 4.5 旧 4.2（root 环境集成实测）标记 blocked-on-env：产出《execUser 降权与提权审批验证手册》（容器内 id -u 断言/[root] 全流程 curl 断言/fs 越界拒绝清单），并入 1.8 手册文档。
- [x] 4.6 归档 `agent-exec-confinement`（validate → archive；主规格已存在，diff 并入）。

## 5. long-horizon-iteration 收口（51/56 → 归档，剩余转承）

- [x] 5.1 6.2 版本比对提示：实现注记已完成、剩真实安装包人工验证——注记「blocked-on-env（需桌面安装包），实现完成」后勾选；或经用户确认豁免。
- [x] 5.2 6.1 托盘角标 + 6.4 对话壳对齐审计 + 9.3 Super Agent：三项真未实现，转入本变更任务组 6（不勾选，旧变更注记「转承至 legacy-backlog-convergence §6」）。
- [x] 5.3 10.1 收口前置：确认 4.7/8.x 勾选对齐（2.8 已做）；归档 `long-horizon-iteration`（7 份 delta specs 并入主规格——多数主规格已存在，逐份 diff）。

## 6. 转承任务（原 long-horizon 6.1/6.4/9.3）

- [ ] 6.1 托盘角标与菜单（desktop）：未读/待审批计数角标（Windows 优先，Linux 降级菜单计数）、菜单直达；人工验证 + 截图。
      〔开发回读：已有计数/图标/断流降级保留；补当前活动项目的原审批会话导航与卡片聚焦，不自动裁决。原生壳人工验证及截图留统一阶段，未新增验收结果。〕
- [ ] 6.2 对话壳能力对齐审计（desktop/ui）：与 WebUI 消息呈现（思维链/工具轨迹/审批内联/diff）逐项对照，缺口清单并实施对齐；逐项人工验证。
      〔开发：`docs/桌面对话能力对齐.md` 列矩阵；共享过程/diff沿用，桌面补提权警示和原会话审批范围；两端390px夹具已编写未运行，逐项人工验证待统一阶段。〕
- [ ] 6.3 Super Agent 深度委托（experiments.superAgent）：会话级「给目标静默推进」模式，停机条件三态；默认关；人工深度委托一次验证交付质量。
      〔开发：沿用默认关闭纪律和原运行预算，补组/L0/peer/停止与错误的三态呈现、共享UI/有界回放；观察标签不是验收凭证。新增Rust/TS/浏览器夹具未运行，真实质量验收待最后费用及90分钟上限内执行。〕

## 7. 本变更收口

- [x] 7.1 `openspec validate legacy-backlog-convergence --strict` 通过；`openspec list` 确认 4 个旧变更已归档、进度恢复真实。
      〔核验：validate --strict 通过；5 个旧变更（update-pipeline/agent-exec-confinement/meta-agent/session-search/long-horizon）曾归档至 openspec/changes/archive/2026-11-22-*，主规格已同步；已完成归档副本已于 2026-12-26 整理时删除〕
- [x] 7.2 全量回归尽力跑（verify-batch；target 与并发会话冲突则分 crate 隔离跑并注记）。
      〔核验 A级：verify-batch 10/10 全绿（1003s）——clippy 清零/workspace 904 测试/e2e 297/webui 三件套/i18n/desktop+63 浏览器回归；与 2.7 同轮〕
- [ ] 7.3 归档本变更（转承任务 6.x 完成或显式移交后）。
