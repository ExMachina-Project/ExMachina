# Design

## Context

现有 Nexus 配置和 `/api/nexus/*` 面向远程 EXMACHINA 网关及本机 CLI 智能体；语音合成已能生成 outbox 音频，入站图像也已有媒体暂存与视觉注入链。物理设备接入不能复用远程 Agent 的 `LinkTarget`，也不能把“能发现”直接视为“可执行”：蓝牙音频、局域网摄像头和其他设备的协议、权限与生命周期不同。

## Goals / Non-Goals

**Goals:**

- 建立独立的、默认关闭的实验性设备注册与适配器层。
- 支持用户主动发现、确认配对、授权撤销、状态查询和真实失败回报。
- 首批提供蓝牙/系统音频输出和用户指定 Wi-Fi 摄像头单帧采集的适配器边界；无后端时明确 `unsupported`。
- 让 Agent 只看到当前会话、个体和设备授权交集中的能力，并复用既有媒体、视觉、审批、审计和资源限制。
- 让 WebUI、HTTP API 与工具调用共享同一设备事实源和事件口径。

**Non-Goals:**

- 不在首版承诺支持所有厂商协议、自动配网、自动蓝牙配对或任意 IoT 指令。
- 不默认持续监听摄像头/麦克风，不实现后台环境录音或隐式拍照。
- 不让设备适配器执行任意 shell、任意 HTTP 请求、任意局域网端口扫描或绕过现有工具审批。
- 不把物理设备节点改造成可执行的远程 Agent，也不改变现有远程 Nexus 连结体的任务派发语义。

## Decisions

### 1. 独立的设备领域模型，不扩展 `LinkTarget`

新增 `DeviceRecord`、`DeviceTransport`、`DeviceKind`、`DeviceCapability`、`DeviceGrant` 和运行态 `DeviceStatus`。配置只保存稳定设备标识、用户命名、传输类型、批准端点引用、授权能力和启用态；运行态连接句柄、发现结果和临时配对数据不落普通项目配置。

理由：远程 Agent 的 endpoint/API key/任务派发与物理设备的配对、媒体和隐私生命周期不同。合并字段会导致旧 Nexus 入口把设备误当成 Agent，也会让设备凭据进入不适合的执行路径。

替代方案：直接给 `LinkTarget.kind` 增加 bluetooth/camera/speaker。拒绝，因为无法表达设备能力授权、按次摄像头确认和设备状态，且会破坏现有链接兼容性。

### 2. 适配器以能力为边界，核心不依赖厂商协议

定义异步 `DeviceAdapter` 契约：`discover`、`pair`、`unpair`、`connect`、`disconnect`、`status` 和受限能力动作。每个适配器返回 `DeviceDescriptor` 和能力 schema；执行器只接受已配对记录中的设备 ID 与适配器声明的动作。

首批后端分层：

- 蓝牙音频：使用宿主可用的系统音频路由/蓝牙后端，把播放目标绑定为已批准的音频 sink；不能确认系统路由时返回 unsupported，不伪造 A2DP 控制成功。
- Wi-Fi 摄像头：支持用户明确配置的 HTTP/JPEG snapshot 或 ONVIF snapshot 端点；端点必须通过设备 allowlist 校验。RTSP、厂商云端和持续视频流留给后续适配器，不在首版偷偷转码。
- 测试适配器：内存设备可模拟离线、能力缺失、授权撤销、超限和媒体结果，所有核心契约测试不依赖真实硬件。

替代方案：在 Core 中直接实现每个品牌协议。拒绝，因为平台和厂商差异会侵入会话/工具领域，测试也会依赖硬件。

### 3. 发现和配对是管理面操作，Agent 只消费已授权能力

HTTP/WebUI 的发现请求必须携带明确 transport 与有限范围/持续时间；发现结果是候选，不自动写入已配对设备。配对、首次授权和能力 grant 必须产生确认事件。Agent 工具不提供任意 `device.command`，只注册结构化动作（首版 `device.audio.play`、`device.camera.capture`），并在发放 schema 时检查实验开关、设备 grant、个体工具白名单和当前会话授权。

理由：把“设备存在”与“Agent 可控制”分离，才能防止普通模型提示词或插件获得扫描、拍摄和局域网控制能力。

### 4. 媒体复用现有产物和视觉注入链

音频播放输入只接受已登记的 outbox/media asset 引用或受限的 Core 生成语音结果，不接受模型直接提供的任意本地路径。摄像头采集结果经过尺寸、字节、超时和单次调用限制，落入现有 inbox/image stash 生命周期，再以真实媒体引用注入当前会话；审计和普通事件只保存 hash/引用及元数据，不保存正文。

### 5. 实验开关与安全默认值

配置新增 `experiments.deviceConnectivity.enabled`（默认 `false`）和资源限制/授权策略。关闭、设备解绑、适配器失效或会话结束时，后续动作立即拒绝并尝试安全断开；正在进行的采集/播放只能进入明确的 stopped/failed 状态。设备 endpoint 校验复用项目范围与 SSRF 防护，凭据使用现有脱敏/密钥存储口径。

配置撤权与物理断开分别确认。异步配置 owner 持有同一配置锁、设备管理锁和请求 guard 至有界原适配器
断开及最后耐久提交；同步入口需回收时写前拒绝，不 spawn 或把撤权伪报成断开。所有配置读改写入口
传入开始合并时的同一 Arc，锁内 CAS 拒绝并发新状态或 A→B→A，不为旧设备授权重新签基线。已有设备
提交/回收未知在锁竞争分支也优先返回 typed `CommitUnconfirmed`/503，不降为普通409，不重放。

真实单帧采集后、进入原会话视觉暂存前的审计同样独立确认；发布错误保留原类型及 request id，提交
未知优先于外层取消上下文。审计未确认不暂存、不重采补票，设备后端与夹具均不证明模型已观察画面。

### 6. REST/API 与 WebUI 只调用设备服务

新增设备管理路由只负责发现、配对、状态和明确动作请求，不在路由中复制适配器逻辑。建议端点包括：`GET /api/nexus/devices`、`POST /api/nexus/devices/discover`、`POST /api/nexus/devices/:id/pair`、`DELETE /api/nexus/devices/:id`、`GET /api/nexus/devices/:id/status`、`POST /api/nexus/devices/:id/actions/audio-play`、`POST /api/nexus/devices/:id/actions/camera-capture`。所有端点带实验性标记、稳定错误类别和审计 request id；OpenAPI 与路由对账测试同步更新。

### 7. 设备授权绑定身份；摄像头逐次确认来自可信管理入口

设备能力 grant 必须包含明确的授权主体范围（至少 agent 标识；可选会话约束），能力授权交集为实验开关、设备启用/配对状态、grant 主体与会话范围、当前 Agent 工具白名单及适配器能力。旧配置中的缺省范围按无人授权处理，不能迁移成对所有 Agent 开放。管理员管理接口可以读取设备状态，但 Agent 动作不能借共享 `DeviceRecord` 越过主体检查。

摄像头工具参数中的布尔值或模型生成文本永远不构成逐次确认。经认证的用户管理入口在确认设备、会话及本次采集后，签发服务端保存的一次性授权记录；该记录绑定 device/session/agent、短时有效、单次消费，不能由普通 Agent 工具调用创建或重放。没有该记录时 Agent camera action 返回稳定 `forbidden`，不访问设备。配对时授予 `image_capture` 只表示该主体可请求进入逐次确认流程，不表示持续拍摄或跳过每次确认。

替代方案：复用设备级全局 grant 或让 Agent 传 `confirmed=true`。拒绝，因为两者无法证明调用主体被授权或用户确实确认了本次采集。

## Risks / Trade-offs

- [蓝牙/系统音频跨平台差异] → 后端能力探测与 `unsupported` 结果优先；先覆盖模拟后端和宿主可验证的系统路由，不把设备列表当作播放成功。
- [局域网摄像头存在 SSRF/凭据泄露风险] → 仅允许显式批准 endpoint，禁止重定向越界、私网范围扩张和任意 URL；响应脱敏，媒体不进日志。
- [摄像头隐私误用] → 默认关闭、按次 grant、UI 明示采集中、会话结束停止；Agent 不提供连续流工具。
- [设备断线造成虚假完成] → 适配器动作采用 started/accepted/succeeded/failed 状态机，只有设备确认结果才报告成功，并保留超时和取消事件。
- [实验协议未来变更] → API/配置/设备能力标注 experimental，适配器版本化，测试设备与真实设备分离；不承诺首版配置长期兼容。
- [媒体占用和长时间播放] → 音频时长/大小、摄像头分辨率/大小/频率均设上限，单设备动作串行化并支持取消。

## Migration Plan

1. 增加默认关闭的配置字段和空设备存储迁移；旧 `nexus.links` 数据原样保留。
2. 先上线核心模型、模拟适配器、设备目录/能力裁剪和只读状态 API，再开启真实蓝牙/Wi-Fi 后端。
3. WebUI 以独立“实验性设备”区域展示，不改变现有远程 Agent Nexus 列表和拓扑数据。
4. 发现/配对和设备动作均可单独关闭；回滚时禁用实验开关即可停止新动作，删除设备运行态不影响会话文本、远程 Agent 链接或已有音频产物。
