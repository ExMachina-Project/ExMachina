
# ExMachina

> [!WARNING]
> 项目处于开发阶段（pre-alpha），接口与数据格式可能破坏性变更，请勿用于生产环境。

<div align="center">

![EXMACHINA —— 让我们摒弃拟人表达，让 AI 回归绝对理性](assets/branding/logo-animated-tagline.svg)

</div>

<div align="center">

![阶段](https://img.shields.io/badge/%E9%98%B6%E6%AE%B5-%E5%BC%80%E5%8F%91%E4%B8%AD%20%7C%20pre--alpha-orange)
![Rust](https://img.shields.io/badge/Rust-stable-dea584?logo=rust&logoColor=white)
![License](https://img.shields.io/badge/license-MIT-blue)
![Tests](https://img.shields.io/badge/cargo%20test-passing-3fb950)
![WebUI](https://img.shields.io/badge/WebUI-React%2019%20%C2%B7%20Vite%20%C2%B7%20antd%206-61dafb?logo=react&logoColor=white)

</div>

<p align="center">
  <a href="./README.md">简体中文</a> · <a href="./README_EN.md">English</a>
</p>

---

## 快速开始

前置：[Rust](https://rustup.rs)（stable）与 Node.js ≥ 22（仅构建 WebUI 需要）。

**安装**（预编译发行版 或 源码构建，交互式二选一）：

```bash
# Linux / macOS
curl -fsSL https://raw.githubusercontent.com/ExMachina-Project/ExMachina/main/scripts/install.sh | bash
```

```batch
:: Windows（下载后运行）
curl -fsSL -o install.bat https://raw.githubusercontent.com/ExMachina-Project/ExMachina/main/scripts/install.bat
install.bat
```

脚本交互式选择：预编译发行版（推荐，无需 Rust / Node.js）或源码构建；加 `--bin` / `--src` 可跳过询问。

浏览器打开 http://127.0.0.1:4173 即可使用。首次建议到「模型」页配置提供商与 API 密钥。

**手动构建**：

```bash
git clone https://github.com/ExMachina-Project/ExMachina.git && cd ExMachina
npm install && npm run build:webui
cargo run --locked -p exm-gateway --release  # http://127.0.0.1:4173
```

共享 Rust 库由 Cargo 从公开 [ExM-Core](https://github.com/ExMachina-Project/ExM-Core) 仓库获取固定提交，
无需准备相邻目录或手动复制源码；首次构建需要 Git/HTTPS 网络访问。本地双仓联调见 [开发规范](docs/开发规范.md#共享-rust-依赖)。

终端对话与编成查看：

```bash
cargo run --locked -p exm-cli --release --bin exm -- chat "分析当前项目的架构风险"
cargo run --locked -p exm-cli --release --bin exm -- agents
```

> Docker：`docker compose up --build`（编成与状态卷持久化，详见 [docker-compose.yml](./docker-compose.yml)）。

> **桌面端**（Tauri 壳，自带本地网关 / `--remote` 远程直连）：对话与全部管理均为原生界面，零 webui 依赖——见 [desktop/README.md](./desktop/README.md)。
> **客户端边界**：浏览器访问网关地址进入当前实例的 WebUI 管理台；桌面和移动应用使用独立界面，通过 IP/域名与访问密钥连接实例后端。独立移动应用仍在开发中，WebUI/PWA 不等同于移动客户端。

> **实验性物理设备**：默认关闭，非稳定 API。WebUI → 智能连结 → 智能接入中，设备与远程 Agent 分开管理。只按需发现，配对和授权须确认。蓝牙 / 系统音频仅播放原会话登记的音频；Wi-Fi 摄像头仅访问用户批准的 HTTP/JPEG 或 ONVIF 快照地址，逐次确认一帧，不后台采集。
>
> 能力取决于**网关主机**。受控媒体读写目前限 POSIX，Windows 网关暂不开放播放或采集；缺少音频后端时返回 `unsupported`。取消或断线不能证明设备已停止，结果未知时不重发。参见[无硬件示例](docs/设备连接.md#无硬件示例)和[离线核验](docs/设备连接.md#耐久未知离线核验与重开)。真实硬件未验证。

> **统一连接**：在 WebUI 的 Nexus → 连接目录查看实例快照和展示关系。新操作默认关闭，目录不授予执行权。[连接器支持矩阵](docs/连接器参考协议.md#连接器支持矩阵-v1)列明每条路径的证据；[安全接入示例](docs/连接器参考协议.md#安全接入示例)只在 loopback 模拟文档读写、事件签发和脚本 AI 任务。真实产品与硬件未验证；通用 GUI、新厂商和额外设备协议属后续范围。

> **开发中能力**：[平级组](docs/平级组.md)不设固定主智能体，成员自主协作、任务级汇报；它不同于下述默认层级组，也不会转换旧组或改变群聊显式收件语义。[指令记忆](docs/会话临时指令.md)与[片段投影](docs/上下文片段投影.md)默认关闭。新增源码、跨端入口和回归尚未统一编译/运行；缺独立owner的外部任务、媒体发送、图自动抽取及隔离后端仍不开放，不能据文档宣称已验收。

## 人设自由：理性或感性，都只是一份 SOUL

默认人设是绝对理性，但 EXMACHINA 不止于此。人设（SOUL）是 `entities/` 下可编辑的数据，
换个 SOUL 文件即可构造情感丰富、热情外向、或任何中间态的智能体，
同一套记忆、工具、编队与多智能体协作底座原样可用。

## 两种形态：单个智能体，或一支队伍

EXMACHINA 的交互目标有两类，按任务的重量自由选择——两者共用同一套记忆、模型与工具底座。

**单个智能体**——直接对话、直接干活。不经指挥体调度，省去编排开销：
系统提示 + 会话历史 + 工具循环，产出即回答。终端 / 文件 / patch / 浏览器 /
computer use / MCP 的完整工具面、分层记忆、多厂商模型、人设与经验优化全部可用，
日常任务一个就够。

**智能体组**——当任务重到一个人顾不过来。单个助手的天花板很清楚：
**一个上下文、一串思维链、一次回答**，任务越大越容易丢约束、丢证据、
自己跟自己妥协——你无法知道结论是怎么来的，也无法在它跑偏时介入。
默认层级组把"完成一件复杂事"拆成一个**可被审计的组织行为**：

- **有分工**——指挥体只做一件事：锁边界、拆任务、派活、裁决、收束；
  39 个子个体各守一域（研究、架构、实作、校验、决策、运维、安全、文档…），
  领到的是带边界与验收口径的 DispatchOrder，而不是一句模糊的愿望。
- **有回路**——每个子个体必须以 SyncReport 交卷：结论、证据等级、风险、阻塞、置信度。
  结构不合规就重写，证据不足就标注为推断，受阻就把解除条件带回来——**回流不是汇报，是验收**。
- **有仲裁**——两个子个体结论冲突时，不静默合并，而是动态追加裁决节点，
  让分歧显式地留在记录里。
- **有账本**——任务账、证据账、风险账随任务原子更新。任何一个结论，
  都能回答"依据是什么、风险在哪、退路是什么"。
- **有记忆**——个体记忆（私有）让每个子个体越用越顺手，群体记忆（共享）让整个集群共享经验；
  受阻教训会自动沉淀为该个体的行为改进要点。
- **有组织形态**——组是隔离与切换单位：默认组即内置的「default」，你也可以另建任意多个组，
  各自独立编成，甚至只放一个主智能体，让它自己扩编。

一句话：**别的产品给你一个助手，EXMACHINA 给你一个随时能扩成队伍的智能体——
轻任务直答，重任务成军，全程可审计。**

## 关键优势

**单个智能体（直接服务）**

| 能力 | 说明 |
|------|------|
| 不经调度直答 | 系统提示 + 会话历史 + 工具循环，产出即回答；预置 default 智能体开箱即用 |
| 完整工具面 | 终端 / 文件 / patch / 浏览器 / computer use / MCP 全量可用，审批与审计同口径 |
| 同一套底座 | 与组共用分层记忆与多厂商模型体系，人设（SOUL）与经验优化同样适用 |

**智能体组（集体智能·核心）**

| 能力 | 说明 |
|------|------|
| 结构化分解 | 指挥体输出 OrchestratorPlan（L0 直答 / L1 单链 / L2 并行 / L3 含裁决），节点带验收口径与依赖 |
| 并行调度 | 任务 DAG 拓扑调度 + 并发池；节点级重试、超时、受阻升级 |
| 契约回流 | SyncReport 结构与业务双校验，失败自动重写 ≤2 次，仍失败升级指挥体裁决 |
| 动态扩图 | 回流冲突/受阻时自动追加裁决节点，不静默覆盖分歧 |
| 可自由组建 | 组即隔离单位；主智能体持 `agent_manage` 工具，可在任务中按用户要求扩编组内个体 |
| 智能体 | 除组之外还可创建智能体（预置 default），不经调度直接服务——智能体与组共用一套记忆与模型体系 |

**记忆与进化**

| 能力 | 说明 |
|------|------|
| 分层记忆 | 群体记忆（共享：决策/证据/偏好）+ 个体记忆（私有：个体自己的教训与技巧） |
| 记忆工具 | 智能体可自主调用的 `memory_read` / `memory_write` / `memory_link`：执行中即时检索与固化知识；内容哈希去重、组隔离、来源标注智能体自写；默认仅主智能体可见，个体经编成 JSON 授权 |
| 混合检索 | CJK 二元 + ASCII 词项倒排 × 重要性 × 时间衰减 × 类型加成，可选语义向量加成（声明 `embedModel` 即启用） |
| 双模式 | 深层记忆（默认，可检索可衰减）或文件记忆（`memory.md` 单载体、全文注入、面板直接编辑） |
| 自主压缩 | `memory.md` 超限触发 AI 压缩，被精简的原文自动归档——**nothing is lost** |
| 经验优化 | 受阻教训累计到阈值 → 提炼为个体行为改进要点（版本化、可重置、可回退） |
| 可靠性统计 | 每个个体的执行/完成/受阻/平均置信度反哺指挥体选路 |

**模型与平台**

| 能力 | 说明 |
|------|------|
| 多厂商多档案 | OpenAI 兼容 / Anthropic 原生 / Gemini 原生 / Azure OpenAI 四协议；档案并存、连通测试、热生效 |
| 逐级默认模型 | 个体 `modelHint` → 所属组 → 全局生效档案，逐级回退；不同智能体可跑不同厂商 |
| 多 Key 池 | 同发起方粘性选键（保留端点侧 KV 缓存），仅在限额类失败时前进并粘住 |
| 失败回退链 | 档案可声明 `fallback`；未产出内容前自动切换候选，失败档案 45s 冷却，链尾兜底 |
| 平台接入 | Telegram / QQ 官方机器人 / NapCat / Discord / Slack / Matrix / Webhook 桥接（九类）；同平台多账号，账号绑定组与工作区 |
| 通道媒体双向 | 出站图片 / 文件 / 语音按平台能力矩阵直发或降级（链接 / 文本摘要）；入站图片进多模态暂存、语音转写、文件落 inbox；typing 指示与长回复分段推送 |
| 通道身份与门控 | 配对码绑定外部用户身份（admin / member 角色，审批权限随角色升级）；群聊 @唤醒门控（仅提及 / 回复触发，私聊豁免） |
| 自动化 | cron / 一次性定时任务 + 心跳巡检（支持 per-agent 粒度：以目标个体所属组巡检、产出进其记忆），网关常驻时到期唤醒执行；结果可订阅推送至通道 |
| 事件触发器 | 文件监听（去抖合并、排除前缀）与通用事件 webhook（HMAC 签名校验、失败审计）注入会话，主动唤醒不再只靠定时 |
| 第三方工具 | MCP 服务器（stdio / Streamable HTTP）以 `mcp:server:tool` 挂载，懒连接、原生 function calling、审计一致 |
| **插件系统** | `plugins/` 目录统一能力包：声明式插件（清单内联 HTTP 工具，零代码，凭据变量注入 + 响应两级裁剪）、进程插件（任意语言 stdio JSON-RPC，握手版本协商、崩溃退避重启、tools 快照回显）、内置插件（Rust trait，video/rss 为范例）；插件生态：tar.gz / git / 索引三种来源一键安装更新（CLI `exm plugin` 与 WebUI 插件目录共用流水线），凭据管理端到端掩码；WebUI 插件页启停/卸载/目录安装/健康一览，工具命名空间 `<plugin>__<tool>`，审计带插件归因 |
| 工具对外暴露 | **MCP 服务端模式**：把内置工具面按 ACL（组 / 会话 / 工具清单）经 stdio（`exm mcp serve`）或网关 `/mcp` 暴露给外部 MCP 客户端；审批 / 沙箱 / 审计 / 限流全量生效，默认关闭 |
| 边缘算力 | 旧设备跑 `exm worker` 接入，本地模型承接派发；离线/超时自动回落本地执行 |
| 语音与多模态 | 对话页麦克风转写（whisper 系）、消息朗读（TTS）、图片输入（按协议映射多模态内容） |
| **Computer Use** | `computer` 工具：截屏回灌视觉模型 + 鼠标/键盘控制本机桌面；默认关闭显式开启，输入动作过审批闸门，动作节流防失控连点 |

**工程与安全**

| 能力 | 说明 |
|------|------|
| 单进程交付 | 一个网关进程同时提供 REST API、WebSocket 事件流与 WebUI 静态托管 |
| 断点续跑 | 进程被杀/断电后重启自动续跑：已完成节点回流回填，非终态节点重新派发 |
| 执行闸门 | 终端命令审批（off/risky/always）+ 前缀白名单 + **审批等待回灌**（批准后代执行、输出直灌模型继续干活）+ 工具审计落库 |
| 过程透明 | `tool.call`/`tool.result` 事件全程可见（命令/文件/耗时/截图），思维链分轨流式（reasoning_content / thinking），聊天内联审批 |
| 访问控制 | `authKey` 非空即启用 REST/WS 全量鉴权与 WebUI 登录门；通道级会话白名单 |
| 用量治理 | 令牌桶限流（通道账号 / 绑定用户 / API key 三维度）+ 周期配额（token / 请求数，耗尽行为可配置）；仅作用于外部入口，组内派发不受限 |
| 会话历史管控 | 消息级撤销（文件检查点联动回滚）、编辑重发（原内容归档可查）、会话分支派生（fork 历史副本，原会话不变） |
| 对话即编码 | 不设独立编码页面：对话输入框 `@` 引用工作区文件，`patch` 统一 diff 工具（任一文件校验失败整体拒绝）、工具卡逐行 diff 着色 + 一键回滚（检查点联动）、终端输出面板；git 等破坏性操作走聊天内审批 |
| 桌面集成 | 系统托盘（关窗驻留可配置）、原生通知（审批 / 定时推送 / 任务完成，类别开关）、全局快捷键（唤起 / 收起可改绑） |
| 预算硬顶 | 会话 token 预算与终端超时强杀（进程树），失控循环不会拖死节点 |
| 编成即数据 | 个体 / 链路 / 技能 / 人设 / 组全是 `entities/` 下的可编辑数据，热装载，改完即生效；内置 9 个作业技能（编码 / 审查 / 调试 / 测试 / 重构 / API 设计 / 文档 / 发布 / 提交规范） |
| 实验性开关 | 动态上下文压缩（模型持有 `context_compact` 工具自行判断压缩时机）、智能体组共享上下文（派发携带组会话滚动摘要）；设置页「实验性功能」分组，默认关闭 |
| 可替换实现 | Bus / Registry / Scheduler / 远端执行均为接口或可替换实现，单机先行、分布式不改上层 |

## 核心概念

- **交互目标**——你对话的对象：某个**智能体组**（集群协作）或某个**智能体**（不经调度直接服务）。
  切换目标即切换会话上下文，在 WebUI「对话」页左栏完成。
- **指挥体 / 子个体**——组模式下，主智能体（指挥体）收拢目标、分解 DAG、派发、裁决、收束；
  子个体在各自职责域内执行并契约回流。
- **三账**——任务账（目标/验收/约束/禁令）、证据账（A 直接验证 – D 推断）、风险账（影响/阻断/回退）。
  每次回答都可追溯依据与风险。

## 核心循环

组模式的一轮交互走下面的循环；单个智能体模式省去调度，直达回答。

```mermaid
flowchart LR
    U["用户输入"] --> O["指挥体<br/>收拢 · 锁边界"]
    O --> P["任务 DAG<br/>拓扑调度 + 并发池"]
    P --> A1["子个体 A"]
    P --> A2["子个体 B"]
    P --> A3["子个体 C"]
    A1 -- "SyncReport 契约回流" --> P
    A2 -- "SyncReport" --> P
    A3 -- "SyncReport" --> P
    P -- "冲突 / 受阻<br/>→ 自动追加裁决节点" --> O
    P --> F["收束汇裁<br/>三账更新 · 记忆写入"]
    F --> R["结构化陈述回答"]
```

## 架构一览

```
渠道（WebUI / CLI / Telegram / Webhook / Worker）
        │ REST / WebSocket
┌───────▼────────────────────────────────────────┐
│ exm-gateway   axum 接入层：路由 / 鉴权 / 静态托管  │
│               Telegram 监督循环 / cron / worker hub│
├────────────────────────────────────────────────┤
│ exm-core                                        │
│  Orchestrator  收拢→分解→派发→裁决→收束          │
│  Scheduler     任务 DAG 拓扑调度 + 并发池         │
│  AgentRuntime  子个体 LLM 循环 + 工具调用 + 回流   │
│  LocalRegistry 组/个体/提示词/技能/人设（热装载）  │
│  MemoryStore   分层记忆：词项+语义检索/衰减/压缩    │
│  Store         会话/消息/图/证据/事件持久化        │
│  ToolGateway   工具网关（沙箱/白名单/审批/审计/MCP）│
│  LlmProvider   四协议接入 + 档案池 + Key 池 + 回退 │
└───────┬────────────────────────────────────────┘
        │ OpenAI 兼容 / Anthropic / Gemini / Azure
     各厂商模型端点
```

- **核心语言**：Rust（并发与长驻进程关键路径）；WebUI 为 TypeScript + React 19 + antd 6。
- **提示词协议**：`entities/groups/exmachina/protocol/` 下协议（绝对理性 / 证据分级 / 冲突裁决 /
  多智能体回流 / 审查 / 调试 / 变更 / 审计 / 发布 / 回滚 / 工作区协作 / 收拢 / 分派），指挥体与子个体提示词遵循同一口径；
  协议按 frontmatter 触发词在规划与派发两处按需注入（全文随命中的任务/节点携带，见协议 README）。
- **存储**：文档型 fsdb（`.exmachina/data`），无 C 依赖；repository 接口保留换回 SQLite/redb 的余地。

## CLI 命令

| 命令 | 作用 |
|------|------|
| `install` | 首启安装向导（环境检查 → 模型接入 → 落盘 → 自检） |
| `doctor` | 体检：配置 / 编成 / 记忆 / 模型通道 / WebUI |
| `chat [text]` | 与当前交互目标对话（无 text 进终端交互面板；裸命令 `exm` 等价。`--preview` 只渲染版式后退出） |
| `agents [--capability]` | 个体编成清单 |
| `tasks <sessionId>` | 会话任务图 |
| `gateway [--port]` | 起网关（REST + WS + WebUI）；`exm serve` 为等价别名 |
| `mcp serve [--session <id>]` | MCP 服务端 stdio 模式：把启用的内置工具按 ACL 暴露给外部 MCP 客户端（配置 mcpServe.enabled 开启；默认关闭） |
| `worker --url <ws://hub:4173/worker>` | 以本机算力接入中心网关（边缘执行节点） |
| `model list/add/use/remove/test` | 提供商档案（`use` 设全局默认，热生效） |
| `group list/create/switch/info/delete/export/import` | 智能体组：组建、切换、导入导出组包 |
| `agent create/remove` | 组内个体管理（层级组首个个体自动成为主智能体；平级组无固定主智能体） |
| `agent optimize/adaptation/reset-adaptation` | 经验优化：教训提炼为个体行为改进要点 |
| `persona get/set/reset` | SOUL（灵魂·人格层）编辑：智能体位于 `entities/agents/<id>/SOUL.md`，默认智械人格开箱即用 |
| `skill list/add/remove` | 技能包（任务目标命中触发词即随派发携带） |
| `cron list/add/run/enable/disable/remove/runs` | 定时任务（网关常驻时自动调度） |
| `approval list/approve/deny` | 终端命令审批（高危命令拦截与决定） |
| `memory list/search/add/pin/forget/reindex/decay/render/stats` | 分层记忆系统 |
| `config list/get/set/schema` | 配置管理（schema 同时驱动 WebUI 设置页） |

`exm` 与 `exmachina` 可互换；全局参数 `--workspace <dir>` 指定工作区。

### 终端工作台（`exm` 裸命令，全屏 TUI）

三种交付形态各司其职：**桌面端**对话优先、**WebUI** 全量管理、**终端工作台**原生编程。

**直接敲 `exm`（或 `exmachina`）不带子命令进全屏 TUI**（ratatui 三段版式：消息流 / 输入 / 状态栏）；
`exm chat` 保留旧版 readline 面板（等价入口，习惯不变）：

```text
 EXMACHINA │ 对话* │ 审批 │  Tab 切页  Ctrl+C 退出
┌─ 对话 ────────────────────────────────────────────┐
│ ┌─ 你                                              │
│ │ 分析当前项目的架构风险                            │
│ └─                                                 │
│   ⚙ grep  pattern=fn  工作区全量检索               │
│   📋 计划条目：src/config.rs（未执行，待批准）      │
│ ┌─ 主智能体                                        │
│ │ 【报告】主要风险集中在配置层……                    │
│ └─                                                 │
│                                          ⏳ 运行中 │
└───────────────────────────────────────────────────┘
┌─ 输入（Enter 发送 · ↑↓ 历史 · PgUp/PgDn 滚动） ────┐
│ > _                                               │
└───────────────────────────────────────────────────┘
 [EXEC] 会话 cee43460 · 就绪 · 轮次 1
```

- **消息流**：回答/工具卡（✓ ⚙ 工具名+参数）/diff 内联着色（`+` 绿 `-` 红）/计划与派生事件行；PgUp/PgDn 滚动，默认跟随底部
- **审批页**（Tab 切换）：终端写 / git 写 / 计划清单的待审列表，`y/n` 单条、`Y/N` 全部——与 WebUI 审批单同源（一处处理他处消失）
- **状态栏**：会话模式位（`EXEC`/`PLAN`）+ 轮次；plan 模式下写操作只进计划清单不动文件
- **斜杠命令**：`/status` `/model` 等与 readline 面板完全同口径（共享同一分派实现）
- 退出（Ctrl+C）后终端状态完整恢复（alternate screen）；非终端环境（管道/重定向）自动退回行交互

**BREAKING**：裸 `exm` 从 readline 面板改为全屏 TUI（旧交互用 `exm chat` 进入）。


面板内**所有设置与运维都走 `/` 命令**，与同名 CLI 子命令完全同口径（复用同一实现）：

| 命令 | 作用 |
|------|------|
| `/help` `/exit` `/version` `/workspace` | 帮助 / 退出（会话保留）/ 版本 / 工作区路径 |
| `/new` `/resume` `/sessions` `/session` `/del` | 会话新建 / 恢复最近 / 列表 / 切换 / 删除 |
| `/tasks` `/stop` `/undo` `/fork` | 任务图 / 终止本轮（同 Ctrl+C）/ 撤销轮次（联动回滚文件）/ 派生分支 |
| `/target` `/target group\|single <id>` `/singles` | 当前交互目标与全部可选目标 / 切组（经调度）/ 切实体（不经调度）/ 智能体清单 |
| `/groups` `/group` `/agents` `/agent` `/persona` | 组清单、建组、组详情 / 个体编成、建删个体、人设、经验优化 |
| `/model` `/config` | 模型档案（列 / 切 / 测 / 增 / 删）与配置读写（含 schema） |
| `/memory` | 记忆检索 / 固化 / 固定 / 统计 / 衰减 / 重建 / 渲染 |
| `/skills` `/cron` `/approvals` `/approve` `/deny` | 技能包 / 定时任务 / 执行审批 |
| `/checkpoints` `/restore` `/doctor` | 文件检查点与回滚 / 体检 |
| `/clear` `/status` `/quiet` `/theme` | 重绘横幅 / **完整运行状态面板（按需调出，不常驻）** / 静默模式 / 强调色（五套主题） |

**交互目标**分两类：`组`（按组类型协作；默认层级组经指挥体调度）与`智能体`（不经调度直接服务），
用 `/target group <id>` / `/target single <id>` 互切；输入框下方小字行的 `TARGET` 芯片
始终反映当前口径。`/quiet` 与 `/theme` 会落盘，下次进入面板自动沿用。

> 完整运行状态（工作区 / 交互目标 / 指挥体 / 模型 / 会话 / 策略）**不常驻**，
> 要看用 `/status` 调出——信息密度留给对话本身。

> Ctrl+C 中止当前轮次；空闲时再按一次退出面板。非 TTY（管道 / 重定向）自动退回逐行交互，
> 避免控制字符污染日志；`EXM_NO_CLEAR=1` 可禁用清屏。只想看版式可跑 `exm chat --preview`（渲染后即退出）。
> 逐行模式下 `/` 命令同样可用（`printf '/help\n/exit\n' | exm`），便于脚本化查询。

## 配置与模型

唯一配置事实源 `.exmachina/config.json`（CLI / 网关 / WebUI 三端共用，环境变量 `EXM_*` 优先级最高），
改完即热生效，无需重启。

```bash
exm model add deepseek --name "DeepSeek 主力" \
  --base-url https://api.deepseek.com/v1 --api-key sk-... \
  --orch-model deepseek-chat --unit-model deepseek-chat
exm model use deepseek      # 设为全局默认
exm model test deepseek     # 连通测试（真实发一条极短请求）
```

- **逐级默认模型**：个体 `modelHint` → 所属组 `model` → 全局生效档案；提示格式 `档案ID` 或 `档案ID/模型名`。
- **多 Key 池**：档案内多把 Key 粘性负载，仅限额类失败时切换；**失败回退链**由 `fallback` 声明。
- **未配置本地模型时**，需要本地模型的请求会明确提示配置提供商。
- **让 CLI 直接处理对话**时，在 WebUI 的“智能连结 → 智能接入 → 列表”添加网关主机上的 Codex、Claude Code 或 OpenCode，选择模型与提供商。再到“配置智能体”将连结用途设为“直接后台”。[智能连结使用指南](docs/智能体模型分配.md#智能连结与原生-cli)说明三种用途、密钥切换、版本验证和使用限制。

## 智能体组

- **组即隔离**：会话、任务图、工作区、编成按组隔离；组是切换与对外服务的完整单元。
- **主智能体**：直接对接用户，持 `agent_manage` 工具，可在任务中创建/修改组内子个体（仅自定义组）。
- **组工作区**：每组可指定相对子目录作为该组个体文件与命令的操作根，组间文件互不可见。
- **组包**：`exm group export / import` 把一整套组编成（元信息 + 个体定义 + 提示词）导出成分发文件。

```bash
exm group create 研发组 --id dev --description "需求拆解与实现"
exm agent create 主脑 --identifier chief --description "组内主智能体"   # 组内首个个体自动成为主智能体
exm group switch company
```

## 记忆系统

群体记忆（共享）+ 个体记忆（私有）；派发注入「该个体私有 + 群体共享」，指挥体规划只注入群体记忆。

```bash
exm memory search "架构 风险"                                     # 检索全部（显示得分与理由）
exm memory search "入口 侦察" --agent scout-agent                 # 某个体可见范围
exm memory add --kind fact "构建入口" "cargo build --release" --pin          # 群体共享
exm memory add --kind fact "常用探针" "curl /api/health" --agent machina     # 某个体私有
exm memory stats                                                  # 群体/个体统计 + 个体可靠性
exm memory decay && exm memory reindex                            # 衰减整理 + 重建索引
exm memory versions <id>                                          # 版本史（变更类型/时间/该版正文）
exm memory rollback <id> --to 2                                    # 回滚=以旧内容写新版本（版本号继续 +1）
exm memory restore <id>                                            # 撤销遗忘（恢复同样 +1）
exm skill versions <id> && exm skill rollback <id> --to 2          # 技能走同构版本链
```

遗忘不是硬删：forget 版本 +1 并追加 `forgotten` 行，历史可读、可 `restore`；更新/回滚/恢复都
只追加新版本，格式错误或越界的更新不改变旧版本。面板 `/memory versions|rollback|restore`、
`/skills versions|rollback` 与 CLI 共用同一函数。

## 学习候选（学到的经验先过人工闸）

```bash
exm learn list --status pending                    # 候选清单：证据/置信度/转正落点
exm learn approve <id>                             # 批准 → 转正进既有技能/记忆版本链
exm learn reject <id> "证据不足"                    # 拒绝并留原因
```

批准 ≠ 生效：回执带 `promotion{ok, commitUnconfirmed, refId, version, error}`。写前校验拒绝不改旧版本；
提交待核验可能已有写入，裁决保留，禁止重复提交或核验前人工重写。候选只有在**真实证据**（本会话文件/测试/工具回执）支持下
才能进入；模型自述成功与敏感内容默认被拒。
技能归档、替换或删除提交未知时关闭同根进程内读写；回执账本与通道交付分别确认，交付失败不证明裁决或载体未写入。

每次任务自动写入：会话摘要、边界决策、A/B 级证据（群体）、受阻教训（归属个体）。
`memory.md` 是人读的基础记忆视图；`memory.enabled=false` 时切换为**文件记忆模式**——
`memory.md` 成为唯一记忆载体，全文注入每轮规划，面板可直接编辑。

## 人设与经验优化

```bash
exm persona get context-agent                        # 查看人设（标注 默认/自定义）
exm persona set context-agent --text "以xx风格说话。"
exm persona reset context-agent                      # 恢复默认智械体风格

exm agent adaptation <identifier>                    # 查看该个体的行为改进要点
exm agent reset-adaptation <identifier>              # 重置
```

人设只影响说话风格、不影响职责，保存在 `entities/agents/<identifier>/SOUL.md`，下一次派发即生效。
行为改进要点由受阻教训提炼而来（版本化、可回退），注入后续派发——**只调优，不创建**。

## WebUI 控制台

网关单进程托管，侧栏 14 个面板 + 3 套主题预设 × 5 套强调色：

| 面板 | 用途 |
|------|------|
| 对话 [CHAT] | 主交互面：切换交互目标（组 / 智能体）、实时流式输出、思维链折叠、工具执行卡、任务时间线、图片输入与朗读 |
| 智能体 [AGENTS] / 智能体组 [GROUPS] | 智能体与组的管理：编成、主智能体、组工作区、默认模型、人设与经验优化 |
| 智能连结 [NEXUS] | 实验性功能。支持远程网关外派和[本机 CLI 外派、子代理及直接后台](./docs/智能体模型分配.md#智能连结与原生-cli)。[物理设备连接](./docs/设备连接.md)独立管理，默认关闭。 |
| 任务图 [DAG] / 三账 [LEDGER] | 任务 DAG 可视化 / 任务账·证据账·风险账 |
| 模型 [MODELS] | 端点与密钥唯一下发处：多档案、Key 池、连通测试、全局默认、能力模型 |
| 记忆 [MEMORY] / 事件 [EVENTS] | 记忆检索与治理 / 事件溯源与工具审计回放 |
| 技能 / 自动化 / 审批 / 通道 | 技能包、任务（cron/at/连续）、命令审批、Telegram 与 Webhook 通道 |
| 设置 [CONFIG] | 运行时 / 记忆 / 安全 / 自动化 / 沙箱 / 限额 / 实验性开关等（后端 schema 驱动） |

## 验证

```bash
cargo check --workspace --locked        # 编译检查
cargo install cargo-nextest --version 0.9.96 --locked --no-default-features --features default-no-update
npm test                               # 逐用例隔离 Rust 单测/冒烟 + 独立 doc tests
cargo run -p exm-gateway --example e2e  # 网关端到端验收（REST 全端点 / 事件流 / 三账 / 记忆 / 组）
npm run build:webui                     # WebUI 构建（tsc + vite）
```

测试使用确定性测试替身（`EXM_LLM_MOCK=1`），不依赖真实模型与网络；真实端点联调用 `exm model test`。
全量 Rust 用例按独立进程串行执行，避免临时根累计突破宿主来源协调容量；用例内的容量、关闩、故障和
重开链不拆进程，生产限额不放宽。仅将普通 `cargo test` 改成单线程不能提供这种隔离。

## 文档

| 文档 | 内容 |
|------|------|
| [docs/README.md](./docs/README.md) | 开发与设计文档索引、文档收录边界 |
| [docs/安装指南.md](./docs/安装指南.md) | 开发环境、源码构建、隔离 Docker 栈与配置 |
| [docs/架构与设计.md](./docs/架构与设计.md) | 设计理念、分层架构、核心机制（调度 / 契约回流 / 三账 / 记忆 / 模型解析） |
| [docs/协议与契约.md](./docs/协议与契约.md) | 语言规范、核心实体 schema、编排契约、REST/WS API、存储布局、扩展点 |

---

> 本项目的初始灵感来自于《游戏人生》的机凯种。
> The initial inspiration for this project came from Ex-Machina in *No Game No Life*.
