# Tasks

> P1：先于上下文剔除集成，但可独立开启。各项按 0.5–2h 小批推进；超出则拆分，不以写完代码代替验收。复用 parity 的命令/steer/goal 与工作台执行身份/预算；不改生产配置、真实会话或长期记忆。所有测试和文档随所属批次落地。

当前验收进展（2026-12-29）已接纳 1.1。Windows 下配置测试 33/33、关闭实验零维护请求测试 1/1 和 Gateway 配置集成测试 13/13 通过，覆盖旧配置、全部七项限额、schema 默认值、非法文件保留与写前拒绝。指令记忆 TS 契约、脚本类型、i18n、文档和严格 OpenSpec 校验通过。本轮进一步接纳的 Rust 领域、耐久恢复与管理路径见下文逐项映射，尚未接纳的请求路径和综合门禁继续保持待验收。旧的 Git 依赖阻塞已解除，后续结果以实际运行记录为准。

历史验收边界（2026-12-13）只接纳4.3独立前端面板条件。完整浏览器 `ui-integrated-r37.log` 为302/302、
0失败/0未运行，WebUI/桌面来源、失败草稿、固定/撤销及390px回归与12项维护范围故障组合均实际运行；
脚本类型r26、i18n-r11各2339词条、strict-r8为62/62。证据根为
`/tmp/opencode/exmachina-validation-20261212-integrated/`。Core/Gateway/CLI及FsDb/SQLite新宿主证明
没有本轮运行证据，固定Git依赖拉取仍受代理阻塞；浏览器合成快照/控制回执不证明实际指令提取、注入、
持久恢复、权限或跨入口领域验收，其余任务不勾选，不开启生产实验或部署。

## 1. 实验开关与指令账本

- [x] 1.1 增加默认关闭的 instructionMemory 开关、限额与 schema/设置说明（1h）；配置往返测试证明旧配置兼容、越界限额被拒且关闭无维护任务。
- [x] 1.2 建立版本化指令记录、来源/任务引用、状态和原子更新服务（2h）；单测覆盖幂等、expectedRevision 冲突、固定项保护和非法来源，协议文档列出生命周期。
- [x] 1.3 接入持久检查点与会话存储适配（2h）；FsDb/SQLite 会话测试均经重开验证状态一致，失败提交不前移输入游标。
- [x] 1.4 校验可信用户 origin、会话控制权限与 actor 归属（2h）；否定测试覆盖网页/工具/引用/旁听/Agent 消息、低权限成员改令和模型伪造 actor，安全文档解释来源边界。

## 2. 增量提取与生命周期维护

- [x] 2.1 将持久接纳的普通输入与 steering 接到待处理指令流（2h）；屏障测试证明原消息先落库、压缩前受保护、迟到提取不能吞掉新更正。
- [x] 2.2 使用 Summary 路由增加有界结构化提取/校验（2h）；脚本 provider 覆盖否定词/数量/验收、无来源输出、空/损坏响应和固定模型不被替换，记录实际调用用量。
- [x] 2.3 实现明确 supersede、撤销、待澄清和人工固定保护（1.5h）；同权限明确改令成功，“你看着办”不解除发布禁令，并发人工修订不被旧模型结果覆盖。
- [x] 2.4 关联任务验收/用户明确结束与 task/session 生命周期（2h）；测试只归档已完成 A，不影响 B/会话禁令，run.finished、失败、暂停及预算收束都不清空；同步使用说明。
- [x] 2.5 加入时限/调用/token/文本/条数上限和失败降级（1.5h）；超时/预算/持久失败保留原输入和旧集合，不重跑已处理批次，不将丢约束当成功。

## 3. 请求注入与预算保护

- [x] 3.1 单体与定向聊天每次请求使用同一适用指令块（2h）；捕获首次/多轮工具/steering 后请求，断言有效要求只注入一次且当前任务选择正确。
- [ ] 3.2 组规划、派发和收束接入只读适用子集（2h）；多子任务夹具证明不继承全部父历史、不串私有指令，汇总仍保留用户验收与禁止事项。
- [x] 3.3 同步/后台派生接入指令快照和更新边界（1.5h）；子执行继承约束但不获新增工具/取消权限，跨父会话引用被拒。
- [x] 3.4 将有效指令及未成功提取输入纳入受保护预算（2h）；压缩/裁剪后捕获请求仍有完整限制，保护集合超窗时明确受阻而不发送缺失约束请求；更新预算协议。

## 4. 管理入口与会话恢复

- [x] 4.1 新增指令查询、历史、修订/固定/撤销/恢复服务接口（2h）；路由测试覆盖鉴权、项目/会话、并发版本和 GET 零模型调用，收录 OpenAPI。
- [x] 4.2 通过通用命令目录接 CLI/TUI 与聊天通道 `/instructions`（2h）；同输入跨入口得到同版本/范围，低权限写被拒，帮助文档示例可在本地夹具运行。
- [x] 4.3 增加 WebUI/桌面共享会话指令面板（2h）；浏览器断言来源定位、编辑失败保草稿、固定/撤销和390px操作，文案区别指令记忆/长期记忆图。〔验收：完整r37两端instruction sources/failed draft/frozen CAS/no replay 390px通过，来源仅展开读取、503保原草稿/错误和显式重读锁、重读不重放、固定/撤销真实DOM及原CAS请求；共享文案明确“临时任务约束，不是长期记忆图、项目规则或执行授权”，另含两端失权/health等待ABA故障组合；非真实Rust域或模型验收。〕
- [x] 4.4 接入 undo/fork/delete 与关闭/重开（2h）；重开和分支测试证明只还原时点状态、删除停止注入，归档不冒充验收完成；同步恢复说明。
- [x] 4.5 增加开关重新启用核对和脱敏运行可见性（1.5h）；测试关闭期间改令不复活旧禁令，事件记录提取失败/更新原因且不泄露源私密正文。

## 5. 跨组件验收

- [ ] 5.1 完成大历史→传统压缩→多工具→steer→重启的端到端夹具（2h）；以实际请求与任务状态断言指令保持/归档，不依赖模型自述，记录关闭零额外调用与开启用量。
- [ ] 5.2 运行受影响 Core/Gateway/CLI、脚本类型/i18n、WebUI/桌面回归与严格 spec 校验（2h）；指令记忆与剔除/图谱都关闭的旧行为仍通过，未执行项如实列出，不自动部署。

## 2026-12-29 Unix 领域与恢复验收

已逐项核对草稿 PR #61 的 CI 运行 52537404323、提交 3bad9d46，instruction_memory:: 全组通过。以下接纳以实际断言和持久记录为依据，浏览器合成回执不代替 Rust 领域结果。

| 任务 | 通过证据 |
| --- | --- |
| 1.2、1.4 | source_actor_cas_and_same_directory_concurrent_updates_have_one_winner、user_role_origin_and_display_names_do_not_supply_control_authority、quoted_web_and_tool_data_remain_pending_and_do_not_become_instructions 及命令当前权限组。覆盖来源、CAS、幂等、固定保护、伪造主体和等待后撤权。 |
| 1.3 | admission_is_before_original_and_commit_failure_does_not_advance_cursor、sqlite_reopen_uses_same_admission_ledger_and_manual_cas_source_rules、sqlite_reopens_exact_checkpoint_ids_and_rejects_corrupt_rows、undo_rewrite_and_reopen_restore_one_generation_in_both_domains。JSON/FsDb 和 SQLite 均实际重开，提交失败不推进游标。 |
| 2.1、2.3 | late_results_cannot_overwrite_manual_control_or_new_steering、explicit_changes_are_scoped_and_pinned_or_ambiguous_inputs_do_not_cancel_rules 及 final_wire_preserves_constraints_once_after_tool_history_steering_and_store_reopen。可信原文先接纳，迟到提取不能覆盖人工决定，新 steering 进入真实请求。 |
| 2.4 | task_end_only_archives_matching_task_and_session_restrictions_remain、restoring_active_checkpoint_is_a_new_revision_not_covered_by_previous_task_acceptance 及 closing_reopening_archiving_and_deleting_do_not_grant_acceptance。仅原任务的明确验收收束该任务，不以归档或运行事件清空会话禁令。 |
| 4.1 | Gateway 两项真实路由测试 reads_require_configured_key_and_frozen_project_without_model_work、user_controls_are_versioned_and_reject_private_children_and_body_forgery。鉴权、冻结项目、CAS、私域隔离和 GET 零维护调用通过，契约已收录 OpenAPI。 |
| 4.4、4.5 | recovery_tests 全组、reenable_requires_head_and_explicit_pending_input_selection、child_inherits_subset_not_private_pending_input_and_deleted_parent_stops_injection。包含冷进程、undo/fork、删除、关闭重开、缺来源、迟到发布与未知用量屏障。 |

脚本 provider 的请求级 5 项也均通过，已确认关闭零维护、固定 Summary 路由、损坏/未知提取保留原文、工具历史与 steering 后单份保护和重开投影开关。当前这些证据还没有覆盖所有组派发/收束、同步/后台派生、保护集合超窗、真实传统压缩和全部维护时限边界，因此 2.2、2.5、3.1–3.4、4.2、5.1 继续保持待验收。5.2 等待剩余入口及完整门禁。该轮 CI 整体因其他两项夹具失败，不能据此宣称全部 spec 完成。所有调用为隔离脚本或 mock，没有调用真实模型、开启生产实验或部署。

## 2026-12-29 维护限额增补

CI 运行 52554264415、提交 d1c2c333 的三项新增请求测试均通过。maintenance_timeout_keeps_raw_constraint_and_does_not_repeat_the_attempt 覆盖 500ms 超时、完整原文保留及再次业务请求不重提取。maintenance_input_limit_preserves_the_entire_pending_requirement_without_model_work 覆盖 256 字符封套上限、零维护调用与完整 pending。maintenance_call_and_output_limits_keep_later_input_pending_in_the_original_budget 覆盖一次共享维护调用和 64 token 输出请求上限，后续业务调用不重置预算。空数组、损坏 JSON 与未知用量继续保留原输入并禁止自动重试。

否定词、数量和验收逐字回读、条数与文本提取失败、真实工具历史裁剪、保护集合超窗及跨入口同版本查询的新专项继续补充，因此 2.2、2.5、3.4 与 4.2 尚不据此勾选。该轮普通 Rust 2815/2815、特权浏览器 3/3、Windows、WebUI、工作台与 OpenAPI 门禁通过。实际执行容器和 E2E 构建权限仍失败，整体 CI 未通过。

## 2026-12-29 请求保护与真实聊天闸门增补

新增五项 request_tests 专项，分别覆盖提取条数及单条/总文本上限、Summary 请求中的否定词/数量/验收原文、真实工具历史裁剪、保护集合超窗时零业务请求，以及 CLI/TUI/guarded Chat 同版本控制。超限用例保留旧有效集合与完整 pending，不因后续业务请求重领维护预算。

Gateway 的 instruction_command_tests 另经生产 admit_inbound 入口验证私聊和群聊。测试持久登记本通道管理员并冻结原输入，对比 CLI/TUI 与聊天同一会话、项目、revision 和 taskRef，随后覆盖成员写入、旧 CAS、登记中撤销管理员和原流换绑。失权场景保留旧通道快照，要求实时登记检查拒绝旧授权，且不创建模型轮次或改写替代会话。该测试在 Windows 编译但显式忽略执行，耐久行为仍需 Unix。

以上新增专项尚未取得新 HEAD Linux 执行结果，2.2、2.5、3.4、4.2 保持未完成。既有 CI 通过记录不扩展为本批通过，也不覆盖尚缺的组规划/派发/收束、同步/后台派生或完整传统压缩端到端链。

## 2026-12-30 同步与后台派生增补

delegation_request_tests 新增真实 ToolGateway spawn 入口的同步/后台组合专项，只装配脚本执行器和捕获 provider。父约束应在子业务请求中完整出现一次，父私有历史不进入子请求。显式请求 edit/spawn 不能扩大实际 read 工具子集，直接编辑、递归派生、子会话用户管理权限和跨父会话取消均应拒绝。父会话出现尚未提取的新更正后，子执行不得发送缺少新约束的第二次业务请求，也不转发父私有 pending 正文。

该项尚待编译与 Unix 实跑，3.3 继续保持未完成，不作为真实子智能体质量、工具副作用或任务产物验收证明。

## 2026-12-30 请求保护与跨入口验收接纳

草稿 PR #61 的 CI 运行 52576172127、提交 c710c337 已实际执行新增请求及 Gateway 聊天专项，接纳 2.2、2.5、3.4、4.2。Summary 固定路由逐字保留否定词、数量和验收，非法来源、空数组、损坏输出及未知用量均保留原输入。时限、共同维护调用及输出预算、条数、单条和总文本限额覆盖失败保留旧集合。真实工具历史裁剪后保护完整有效指令和 pending，保护集合超窗时零业务请求。CLI/TUI/guarded Chat 与生产 admit_inbound 的私聊、群聊均核对同版本和冻结归属，低权限、旧 CAS、登记撤权与流换绑拒绝，管理查询零模型调用。

本地新增 loop_request_tests 经真实 handle_user_message_scoped 与 unit_direct_round_origin_outcome 验证首次请求、两次临时文件 read 以及中途 steering。脚本在第二轮工具执行处用会话限定的无外部效果工具和 Notify 屏障接纳更正，预期第三次请求包含完整更正、单份指令块和两份工具观察，业务与维护用量分别核对。该新测试及同步/后台派生测试尚待最终静态检查和 Unix 执行，3.1、3.3 不勾选，3.2、5.1 继续待补。

上述远端运行普通 Rust 为 2824 通过、1 项浏览器 DOM 引用失效、16 跳过，E2E 另有 12 项失败，完整 CI 未通过。新增本地修复尚未推送或实跑，不据此接纳综合门禁。仅使用临时目录、脚本模型和 loopback，没有真实模型调用、生产配置更改或部署。

## 2026-12-30 组执行与传统压缩恢复夹具

新增 group_request_tests，经真实 handle_user_message_scoped 覆盖组规划、两个实际只读子任务和最终收束。各业务请求逐项核对单份适用指令、当前任务验收及会话禁令，另一个任务的要求不进入保护块。子请求检查父私有历史与兄弟提示词隔离，两个临时文件的实际 read 回执分别捕获，任务图终态不能自动归档用户尚未结束的要求。未改变派发创建失败时的既有处理逻辑。

新增 recovery_loop_request_tests，以 60 条合成历史触发真实传统摘要，摘要故意省略原限制，再执行两次临时文件 read，在工具检查点接纳 steering。夹具核对原历史未改、业务请求保护完整、共同维护预算耗尽后更正保持 pending，以及原宿主和 provider 释放后冷重开恢复。新宿主只提取未完成的更正，已处理来源不重放，随后经版本化用户命令明确结束原任务，验证仅任务项完成、会话禁令继续注入。另运行实验关闭的同链路对照，区分传统摘要调用和新增指令维护用量，全部用量以固定脚本回执精确断言。

两项新增夹具已通过 Windows workspace/all-targets Clippy 和格式检查，Unix 实跑仍未执行，3.2、5.1 保持未完成。单体/定向聊天与同步/后台派生的前一版新增夹具已通过 Windows workspace/all-targets Clippy，尚无 Unix 执行证据，3.1、3.3 也保持未完成。以上均为本地未提交改动，不引用旧 HEAD 的远端结果替代新源码验收。

2026-12-30 核对 CI 运行 52589992488、提交 c9a8f694 的逐项日志，接纳 3.1 与 3.3。single_and_directed_chat_loops_keep_one_constraint_block_after_tools_and_steering 与 synchronous_and_background_spawn_keep_constraints_without_tools_or_cross_parent_control 均在 Linux 实际通过，相关请求夹具源码与该提交一致。前者捕获单体及定向聊天的首次、工具循环和 steering 请求，后者核对同步/后台子执行的约束快照、工具范围及跨父会话控制拒绝。组规划与冷恢复组合夹具因管理命令使用缺少 admin 的测试身份而失败，修复后仍须重新实跑，3.2、5.1、综合门禁 5.2 保持未完成。整轮普通 Rust 为 2827 通过、2 失败、16 跳过，E2E 为 310 通过、5 失败，没有据此接纳整轮门禁。

2026-12-30 请求夹具修复待复验。CI 52600152056 的普通 Rust 用例为 2831 通过、2 失败、16 跳过，E2E 315/315、特权浏览器 3/3、固定容器 4/4 通过。两项失败分别来自组脚本报告缺少至少一条 statement，及冷重开结束任务时输入提出者与控制身份不一致。本批让报告满足既有 SyncReport 契约，保留六次组请求与四次 worker 请求的严格断言，并增加直接调用生产报告解析器的脚本回归。请求夹具统一使用生产 local_instruction_context 身份，没有修改同一提出者校验。3.2、5.1 继续等待新提交的 Linux 实际请求验收。
