# 执行后端契约与自检

本契约对应 `agent-capability-parity` 第 7 组。代码事实源是
`crates/exm-core/src/exec_backend.rs`；远端 HTTP 客户端适配器位于
`crates/exm-core/src/exec_backend/remote.rs`。

## 当前交付边界

- 保留既有本机受管终端默认路径，不改变生产模型、会话、通道或部署配置。
- 目录声明 `local-managed`、`bubblewrap`、`container`、`remote`。**声明存在不代表适配器已注册或已验收**。
  Core 默认将后三者标为 `unverified`；不因检测到二进制就升级为 ready。
- 提供可插拔的 `BackendLauncher` 和实际远端 HTTP 客户端，适配器由可信服务端显式构造。
  当前没有自动读取远端地址/凭据的配置，也没有向模型开放任意后端启动工具。
- 当前宿主独立验证登记已有显式装配API；没有默认验证owner，不由配置、管理登录、wire Ready或版本探测签发。
  生产仍没有此独立验证owner或真实隔离证据；API存在不等于这些后端已开放。
- 不把旧 `/worker` 集群接口的失败后本地回退语义当成本契约。旧接口未迁移，因此不纳入已就绪后端。
- 可选容器启动器已通过 Linux 编译和静态及隔离领域回归，生产独立核验 owner 仍缺。四项真实容器夹具已在专用 CI 执行，最新仍在工作区挂载阶段失败，任务 7.4 保持未完成。
- 本机PTY交互子能力当前限Unix原master可中断I/O和原child非阻塞回收；Windows缺少该后端，交互启动
  前拒绝，不影响普通前台/管道后台终端。schema与`runtime.terminal_interactive`按此声明，不自报功能
  已验证；相关输入32KiB/250ms、drain500ms/1MiB、回收3秒及未知保留槽位见[协议说明](协议与契约.md)。

## 能力声明

`ExecutionBackendDescriptor.schemaVersion = 1`，声明至少包含：

| 字段 | 含义 |
| --- | --- |
| `id / kind / displayName` | 稳定后端 ID、实现类型与显示名称 |
| `capabilities.platforms / tools` | 支持的平台与真实工具名，例如 `terminal`、`read`、`git` |
| `network / networkEnforced` | 网络模式和主机集合，以及是否能实际强制请求的网络边界 |
| `mounts` | 是否支持显式挂载、项目内约束、读写能力；Docker socket 请求始终拒绝 |
| `identity` | uid/gid 与特权能力声明；Agent 参数不能提高实际执行身份 |
| `resources` | 内存、进程数和最大超时；未知上限不能满足显式有界请求 |
| `persistence / cancellation / isolated` | 持久化级别、停止确认能力、是否具有隔离边界 |
| `browser` | `unsupported / unverified / verified`；`verified` 必须同时声明 `browser` 工具；未验证浏览器不得用于浏览器任务 |
| `readiness` | `ready / missingDependency / unverified / disabled` 及原因 |

## 选择与启动前校验

服务端从实际任务和既有工具闸门构造不可从 JSON 反序列化的
`BackendAuthorization`。请求携带的执行上下文只用于对账，不能自行授予工具、网络或外部写权限。
工具审批与效果判断仍由原工具网关完成；本接口不是替代审批的旁路。

1. 请求必须与可信的会话、根执行、当前执行、项目、预算和取消归属完全一致；遗留上下文不可启动。
2. 工具必须在当前执行白名单内；真实外部效果由服务端判定，请求自称只读不能降低风险。
3. 网络批准取自服务端，不采纳模型自报的主机批准清单。无限制网络同样必须显式批准；
   只有声明可实际强制边界的后端，才能把较宽的网络能力收窄为任务请求的 loopback/allowlist。
   不能强制断网的宿主后端不能假装满足 `network.mode=none`。
4. 挂载须为项目内实际存在的干净绝对路径；拒绝 `..`、符号链接、项目外路径、Docker socket。
   启动前再次核验，避免选择后路径变化直接放行。
5. uid/gid 只能采用批准的身份；显式 root、特权及更换身份请求在选择前拒绝。省略已批准的 uid/gid 也视为身份变化，不能退回后端默认身份。
6. `requiredBackend` 表示明确指定，只尝试该后端。`preferred` 只是排序，不豁免检查。
   `isolationRequired=true` 无安全候选时明确失败，不回退宿主或宿主浏览器。

Core 选择回执将 `execution.backend.selected / execution.backend.rejected` 写入可信来源会话的既有事件流。
拒绝回执保留稳定错误码与候选拒绝原因，不按请求伪造的会话 ID 记账。

## 当前宿主验证登记

`Core::register_execution_backend` 仅供可信宿主显式装配：完整能力声明、实际 `Arc<dyn BackendLauncher>`、
独立 `HostBackendVerifier`、不含凭据的证据引用及至多24小时期限。`HostBackendClaim` 不能反序列化，包含
原Core随机身份、原数据根、登记nonce、完整声明、原适配器Arc及期限。验证owner必须核对自己持有的独立
证据和原适配器，不能把claim、自报Ready、Docker版本或可读JSON当成核验通过。核验回调仅校验既有证据，
不得在目录读取时启动探测、网络、容器或模型；没有默认放行实现。

装配owner须持续持有不可Clone/Serde的 `HostBackendRegistrationLease`。lease释放、Core退出、单调期限
到期、配置发布尝试、原工具宿主重建或独立证据无法核验均退休原登记。配置保存/重建失败也不保留旧验证；
重新登记须显式再次核验并换nonce，不能延续旧 `PreparedJob` 或旧监督器。配置在途拒新登记。注册最多保留
32个不同ID、1024次换代，不删除失效记录腾出新身份空间；新进程不恢复旧验证，原作业账本仍独立关闩。

默认Unix登记持有原根目录描述符并核对dev/inode和路径；发现替换或别名改向后原登记永久失效。非Unix未接
同等目录身份核验，登记拒绝。此边界不是跨进程排他、跨文件事务或任意未观察整体根回滚的防护声明。

`execution_backends()` 只投影仍有效的登记，缓存目录在选择时也复核原登记；`PreparedJob` 冻结该nonce，
Core监督器同时绑定原launcher Arc、工具/配置代际、来源与根预算。复制descriptor、同名launcher或手工registry
准备不能借票，Core绑定的准备也不能转移给无宿主监督器绕过检查。原lease撤销或到期通知原监督owner，继续
对原handle有界取消/回收；通知不等于真实停止，失败保持unknown，不释放未知费用或自动重放。
公开远端适配器收到Core绑定的准备时，也须已有原监督器冻结来源；直接把目录prepare交给launcher不能
取得发送记录或绕过原调用/预算准入。独立未绑定协议夹具不冒充这一Core证明。

## 可选固定容器适配器

`exec_backend/container.rs` 只支持Linux amd64/arm64的固定Docker-compatible CLI；非Linux启动前拒绝。
`ContainerRuntimeConfig` 不是请求DTO，不反序列化、不搜索PATH，不读取Docker环境、context或宿主凭据。
runtime须为事先批准的绝对ELF文件和SHA-256，daemon仅明确本机Unix socket，客户端目录为独立0700空目录，
镜像固定完整digest及原生平台；不自动pull/build、不换镜像、远端daemon或宿主runner。

纯 `unverified_descriptor` 不探测文件、不启动runtime；真正装配的 `verified` 仅crate内可信宿主可调用，
必须提供无默认实现的 `ContainerBackendVerification`。该独立owner须在装配前核实daemon/cgroup/seccomp、
镜像内固定 `/usr/bin/timeout` PID1、工作区和父路径隔离、无外部替换或并发写者等材料。回调只检查既有证明，不执行探测。
生产启动还要求同一Core登记、完整descriptor和原监督器冻结来源，二者都不能由容器自报Ready或协议替身签发。

每次仅显式挂载一个获准工作区到 `/workspace`；固定非root uid/gid、断网、只读根、drop ALL capabilities、
no-new-privileges、private namespace、内存/PID/时长硬限和有界tmpfs/日志。宿主runtime/工作区持fd并复核身份，
产物经原目录下openat2无链接/无跨挂载读取，要求真实字节不同于启动前基线。
Docker bind source 使用已批准的规范路径，目录 fd 留在原 holder 内用于扫描、字节读取和 dev/inode 核验。
create 前、start 前后和产物交付前均复核该路径与原句柄，不再向 runc 传递 `/proc/<pid>/fd` 来源，
inspect 只接受同一规范来源。宿主独立验证须保证作业期间工作区及父路径没有外部替换者，此处不声明
能够防御宿主并发恶意替换后又还原的路径。期望文件名不作证据。

原holder在create/start前领取唯一动作、作业及工作区占用，256作业含墓碑，未知owner隔离区最多64个，
不靠Drop、清空历史或重建同ID回收槽。完整容器ID及原owner/scope标签须在inspect、kill和rm前核验。
取消受理不等于停止，rm未知不重发。单次 CLI 控制最多 2 秒，控制流程另有 2.5 秒总界限。
旧 750ms 上限已在真实 OCI 冷启动夹具中超时。总作业截止、输出限额和未知屏障保持有效，未知不返回成功退出码或新产物。
执行登记失效仅关闭新执行/证据交付，原holder仍可在原runtime/socket pin及完整容器身份核验下止损回收；
不能因执行lease撤销拒绝原取消职责，也不能借此停止其他容器或把退出0补签成功。
工作区占用还绑定具体job，回收释放只发生一次，重复回收旧作业不能删除同holder后续作业的占用。
最终rm等待期间若执行验证失效，保留已回收事实但不交付新退出成功、日志或产物。
作业只弱借同一原宿主登记，避免登记持launcher造成owner/record/registration的强引用环；原登记释放不能
借新nonce续执行或交付，也不妨碍原pins止损回收。只有真实未回收/未知owner继续占用有界隔离区。

本模块包含静态、内存和隔离目录领域回归，另有4个真实容器用例显式ignored。后者要求预先独立批准的本地
runtime、socket和digest镜像，并显式提供 `EXM_CONTAINER_FIXTURE_*` 参数及非凭据宿主canary；不会自动拉镜像。
2026-12-29 已核对 PR #61 的 CI 运行 52520625311，前36项逐项通过。随后运行 52554264415、提交
`d1c2c333` 的四项真实容器夹具仍失败。保存的真实 inspect 可成功解码，其中三项明确显示 runc 拒绝
`/proc/<pid>/fd` 工作区 bind source，另一项控制超时。规范路径修复及目录替换回归等待新 CI，不能计作通过。
CI 的专用步骤显式准备既有工作台采用的 Debian 基座，固定镜像摘要、原 Docker ELF 摘要和本机 socket，
使用空客户端目录与非凭据 canary。镜像准备在适配器调用前完成，实际适配器仍禁止自动拉取或替换镜像。
专用步骤仅运行这四项 ignored 用例并要求匹配到测试，失败保留临时夹具供核验。fixture verifier 不签发生产验证。

## 有界生命周期

`prepare_job` 通过上述选择后返回私有字段的 `PreparedJob`；监督器不接受未校验的裸 `JobSpec`。
适配器 ID 必须匹配所选后端，不能用本机适配器假装容器成功。

- 状态：`starting / running / succeeded / failed / timedOut / cancelled / unknown`。
- 启动、状态查询、取消、回收分别有有界等待；默认启动 5 秒、控制调用 3 秒。作业总截止时间从入口开始，包含授权、锁等待和耐久准入；临近 launcher 前重新计算剩余时间。非让出式调用即使返回 Ready，也须在返回后复核截止时间，不能交付迟到成功或新产物/日志。
- 总截止时间由监督器定时器执行，不依赖调用者持续轮询。断连变为 unknown 后仍保留截止清理。
- 取消成功必须是后端确认已停止，不是仅接收请求；未确认或控制超时返回 unknown。
- `operationId` 在同执行内幂等：重复提交返回原作业，换参数返回冲突，不重复启动未知写动作。内存与耐久账本共用完整指纹，包含启动 spec、选择结果、完整选择请求、可信授权、调用者身份及原宿主登记nonce，不只比较命令行。
- 回收成功不等于命令成功；没有可核验退出码时，unknown 不得改成 succeeded。
- 父子执行共享取消绑定，`cancel_binding` 不影响其他执行。
- 根执行、当前/父执行、证据会话、交互会话、项目、日志、产物均保留归属。
  期望文件名不是证据；只登记项目内真实常规文件，虚构 URL/越界文件使回执变为 unknown。
  日志脱敏，最多 256 条且合计 65,536 个 UTF-8 字节；允许多行，截断不切坏字符，重复行不占新预算。产物引用最多 128 项。

`Core::execution_supervisor` 在 launcher 前写入 `Store::root()` 下的 `execution_backend/jobs.json`，多个监督器共享耐久准入、完整指纹和最多 256 项/8 MiB 的账本。服务目录独占 owner 随完整写宿主生命周期持有，不能删历史或未知证据腾出槽。`execution.backend.changed` 仅耐久投影原作业的身份引用和 `publicationPrepared=true / responseDelivered=false`，不携带候选终态、日志或产物；快照提交及最终复核完成后才交付结果。通知或提交失败降级 `persistence_unconfirmed`，内存成功不得覆盖耐久未知。

账本初始化只允许本次独占新建的服务目录；既有目录缺锁/账本不是空安装。写入与重开共用快照边界：尝试次数恒为 1，执行/证据/会话及可选父执行、项目身份最多 256 个 UTF-8 字节且无空白/控制字符；父执行不得等于当前执行。重开逐行核对状态/终态原因、冻结归属、项目根、产物路径和日志边界，未确认发布候选亦须完整核验。历史产物只检查干净绝对路径与冻结项目包含关系，不因文件后来被移除便否认旧证据，也不把历史路径当作当前文件读取授权。损坏行使整本账本不可读，不返回缓存列表或启动新作业。读写和缓存列表均复核同一 owner 的目录描述符与原账本 inode，原目录、根目录、锁或账本被替换时拒绝，不跟随新路径写入、不重建丢失证据。检测失败后当前 lease 永久失效，即使恢复旧路径也不能在线恢复。Store 仅保留弱引用，不擅自延长服务生命周期。

启动或监督 future 的 Drop、宿主重开和发布未知均保留原作业与未知屏障，不自动重放、换后端或回退宿主。尚未调用 launcher 的取消分支只记录本地未启动，不伪造远端停止，也不向占位 handle 发送 poll/reap。当前工具宿主、冻结原对象、工具白名单交集、原根和后端登记在启动及结果发布前复核，停止或重建后的迟到结果不交付。

同步事件写入也计入原截止；超时后的响应和最终账本压制新成功、新产物及日志。已经及时耐久交付的退出是历史事实，后续回收不会因时间经过而倒改；但另一个 future 写入的耐久 Drop/提交未知屏障优先于内存缓存，poll/cancel/reap 的快捷返回不得越过该屏障。

通知、最终同步与复核在途时，只读清单保留上一个已提交视图，不能抢先读到候选成功；较新的提交未知屏障仍立即可见。旧 `with_observer` 签名保留，但只传递 `publication_prepared_not_delivered` 未确认通知且清空日志/产物，不能用它推断任务完成；新装配使用可报告写入失败的 `with_publication_observer`。

重启只读快照，不重建执行。未完整回收的历史作业保持 `unknown` 并关闭目录准入；目前没有可将提交未知或 Drop 屏障自动清除的恢复入口。显式查询、取消和回收不产生第二次启动；收到迟到退出码也不能清除 `persistence_unconfirmed` 或把未知预算变成退款。

## 远端适配器协议

端点由服务端显式提供，只接受 HTTPS 或数字 loopback HTTP；禁用代理和重定向，凭据不放在 URL 中。
每个响应有大小上限。客户端不重试写请求，也不调用其他后端代替。

| 请求 | 回执 |
| --- | --- |
| `GET <base>/capabilities` | `ExecutionBackendDescriptor`，版本 1；未验证依赖须如实返回 unverified |
| `POST <base>/jobs/:id` | 请求含 schemaVersion、jobId、selection、spec；回执须匹配版本/ID 且 `accepted=true` |
| `GET <base>/jobs/:id` | `status=running / exited / disconnected`；exited 带真实退出码、日志和产物引用 |
| `POST <base>/jobs/:id/cancel` | 只有 `stopped=true` 才是停止确认 |
| `DELETE <base>/jobs/:id` | 回收结果 `code: number \| null`、artifacts、logs；null 不代表命令成功 |

作业请求使用同一 `Idempotency-Key`。实例只操作本实例已提交的作业；远端实现仍必须校验自身的身份、
项目与作业所有权，并实际实施所声明的挂载、网络、身份和资源限制，不能只信任请求中的声明。
客户端在首次POST前单锁领取该作业的唯一发送权；并发同ID、启动回执未知后的再次start及同ID换完整描述
均不发第二次POST，不依赖对端幂等去重。最多256个发送记录，回收后保留墓碑，不通过删除已回收或未知记录
腾空间。回收未知仍保留原控制owner；已确认回收仅停止后续控制，不恢复原发送权。
所有作业响应以 `{schemaVersion: 1, jobId, result}` 封装，表中回执列描述的是 `result`；
其他作业 ID 或未知版本的响应被拒绝。HTTP 客户端显式禁用包括默认协议重试在内的所有重试。
原始响应直接解码类型化frame/受理/停止回执，不先转为Value折叠重复字段；重复jobId、accepted、stopped
不能覆盖先前拒绝或错关联。自动解压关闭，部分响应、Content-Range、重复编码头及非单一identity编码不采信为完整回执。
非持久化故障的运行态查询可补充真实终态，但提交未知、Drop、宿主重开、撤权和原截止约束仍须保留；不能靠远端自报结果重开耐久准入，也不会再提交启动动作。
监督器仅对未请求取消的纯 `backend_disconnected` 查询未知接受后续原终态；取消/启动/协议/回收未知不能
被迟到退出0、日志或文件引用重签成功，后续查询断连也不能覆盖较早的更强未知原因。回收确认单独保留。

## 只读自检命令

```sh
exm backend list
exm --output-format json backend list
exm --output-format json backend check local-managed
exm --output-format json backend check container
exm --output-format json backend jobs <original-session> --project <original-project-root>
```

`check` 只对固定程序执行 `--version`，不连接 Docker daemon、不拉取镜像、不启动容器、不访问远端。
`jobs` 及 HTTP `GET /api/sessions/:id/backend-jobs` 仅读原会话快照，不重连作业；HTTP 还要求配置的管理密钥与冻结项目请求头。
列表逐行核对首次准入的原会话、证据会话、创建身份、完整组快照、分区、派生关系和宿主耐久来源代际，
并与执行/父执行/后端/项目身份交叉绑定。验证和最终交付保存同一次冻结摘要，不在验证后重新签新代际。
任何旧行缺证明或不匹配均拒绝整个投影，不静默过滤成空；未观察的 A→B→A 恢复相同字段也不复活旧行。
空列表同样冻结并最终复核原来源代际；清单读取不补签、不删除历史、不恢复执行权。
`dependencyAvailable=true` 只表示二进制可调用；脚本必须另看 `ready` 与 `backend.readiness`。
报告依赖缺口本身退出 0，未知后端或非法参数非零退出；JSON 不混入人类提示。

严格沙箱显式要求 bwrap 而 bwrap 不可用时，现有终端路径在 spawn 前失败，不静默退回宿主。
非 strict 的既有本机行为保持不变；不能把这种兼容路径标成已验证的隔离后端。

## 确定性验收

2026-12-29 的 Windows 回归已通过能力声明序列化及全部选择矩阵，包含缺能力、未验证依赖、错误平台和授权边界拒绝。完整能力、选择与内存生命周期组复验为 36/36 通过，截止时间用例另连续复跑三次通过。此前一次失败发生在启动准入阶段，尚未到达目标回调，旧夹具只给出了 15ms 的准入时间。夹具现预留正常准入时间，再以非让出式等待跨越真实截止。生产截止、授权和隔离判断均保持原样。Linux 耐久账本与远端故障的逐项结果见下文，四项实际容器夹具最新失败，规范挂载修复继续等待 CI 复验。

```sh
cargo nextest run -p exm-core --locked --lib -E 'test(exec_backend::)' --test-threads=1 --retries=0 --no-tests=fail
cargo nextest run -p exm-core --locked --test execution_backend_remote --test-threads=1 --retries=0 --no-tests=fail
cargo nextest run -p exm-cli --locked --test command_help_isolated --test-threads=1 --retries=0 --no-tests=fail
```

前两组分别验证授权/路径/资源/有界生命周期，以及真实 loopback HTTP 的回执、响应断连和停止未确认。
统一验收使用固定 cargo-nextest 0.9.96 逐用例进程隔离。2026-12-29 已逐项核对草稿 PR #61 的 Linux CI 运行 52520625311，提交 `4da0bec6`。监督、能力与选择组 52/52，耐久账本 4/4，宿主登记 25/25，管理权限 11/11，以及真实 loopback HTTP 16/16 全部通过。对应后端源码至 `3bad9d46` 没有变化，接纳任务 7.3。该轮 CI 整体仍失败，后续 Rust 文档测试、OpenAPI 与 E2E 没有据此标为通过。Windows 本地及 Linux CI 的 workspace 全目标 Clippy 已通过。
loopback 服务是协议替身，不是实际容器验收，也不证明生产远端工作者或浏览器依赖可用。
上述实跑覆盖耐久账本、Drop/重开、完整请求幂等和截止后迟到回执。账本子模块覆盖坏候选整本拒绝、非法准入不覆盖旧作业、256 字节归属、多行中文日志及真实 UTF-8 截断。

`host_registration_tests.rs` 的25个隔离回归覆盖无owner、完整事实、原launcher、nonce/旧准备、配置
ABA/保存失败、根目录/别名、单调期限、撤销通知、候选核验后撤权、工具宿主重建及32身份/1024换代边界；它们不启动后端、模型或进程。
其中一例经真实ToolGateway调用作用域和Core监督器，核原lease撤销后不依赖主动poll的原owner取消/回收；
运行适配器仅为内存隔离夹具，不是实际容器、远端或产品验证。
远端协议的16项实跑包含并发单次发送、未知/回收不复发、非法ID写前拒绝、256/257发送保留边界及原始重复字段/编码头拒绝。两类夹具仅用于协议验收，生产宿主仍须提供独立验证材料。
监督器实跑包含取消失败/回收失败后的迟到零退出不得清闩，以及纯查询断连仍可显式核验原终态的兼容边界。真实容器任务 7.4 和生产后端可用性继续单独验收。
