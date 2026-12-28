//! 协议契约类型 —— 对应 docs/04。
//! JSON 字段名一律 camelCase，与 WebUI/CLI/数据库 payload 保持一致。

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------- 枚举

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpeechTag {
    #[serde(rename = "肯定")]
    肯定,
    #[serde(rename = "否定")]
    否定,
    #[serde(rename = "疑问")]
    疑问,
    #[serde(rename = "报告")]
    报告,
    #[serde(rename = "提案")]
    提案,
    #[serde(rename = "警告")]
    警告,
    #[serde(rename = "要求")]
    要求,
    #[serde(rename = "观测")]
    观测,
}

impl SpeechTag {
    pub fn as_str(self) -> &'static str {
        match self {
            SpeechTag::肯定 => "肯定",
            SpeechTag::否定 => "否定",
            SpeechTag::疑问 => "疑问",
            SpeechTag::报告 => "报告",
            SpeechTag::提案 => "提案",
            SpeechTag::警告 => "警告",
            SpeechTag::要求 => "要求",
            SpeechTag::观测 => "观测",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceLevel {
    A,
    B,
    C,
    D,
}

impl EvidenceLevel {
    pub fn label(self) -> &'static str {
        match self {
            EvidenceLevel::A => "A",
            EvidenceLevel::B => "B",
            EvidenceLevel::C => "C",
            EvidenceLevel::D => "D",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Domain {
    Coordination,
    Research,
    Architecture,
    Implementation,
    Verification,
    Rationality,
    Documentation,
    Integration,
    Operations,
    Security,
    Common,
}

impl Domain {
    pub fn label(self) -> &'static str {
        match self {
            Domain::Coordination => "协调域",
            Domain::Research => "研究域",
            Domain::Architecture => "架构域",
            Domain::Implementation => "实作域",
            Domain::Verification => "校验域",
            Domain::Rationality => "理性域",
            Domain::Documentation => "文档域",
            Domain::Integration => "集成域",
            Domain::Operations => "运维域",
            Domain::Security => "安全域",
            Domain::Common => "公共",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Orchestrator,
    Unit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolName {
    Read,
    Filesystem,
    Terminal,
    /// 精确编辑：old_string → new_string（唯一命中校验，避免整文件覆盖）
    Edit,
    /// 统一 diff 补丁：多文件原子应用（任一文件校验失败整体拒绝）
    Patch,
    /// 仓库检索：按正则搜索文件内容（尊重 .gitignore）
    Grep,
    /// 按 glob 模式列出文件
    Glob,
    #[serde(rename = "web_search")]
    WebSearch,
    /// 抓取网页并提取正文文本
    #[serde(rename = "web_fetch")]
    WebFetch,
    /// 智能体管理（仅组内主智能体可用：创建/修改/删除子个体、设置主智能体）
    #[serde(rename = "agent_manage")]
    AgentManage,
    /// 自主排程：创建/查看/删除定时与一次性任务（AI 自驱工作）
    Schedule,
    /// 浏览器自动化：headless Chrome/Chromium + CDP（导航 / 取正文 / 执行 JS / 截图）
    Browser,
    /// Computer Use：截屏 + 鼠标 / 键盘控制本机桌面（配置开启后下发，输入类动作过审批闸门）
    Computer,
    /// 记忆检索：按查询返回组内命中条目（含其个体私有层）
    #[serde(rename = "memory_read")]
    MemoryRead,
    /// 记忆写入：内容哈希去重，来源标注智能体自写（source=agent）
    #[serde(rename = "memory_write")]
    MemoryWrite,
    /// 记忆关联与主题列示：建立条目关联 / 列示主题下条目及关联链
    #[serde(rename = "memory_link")]
    MemoryLink,
    /// Git 版本控制：多合一动作面（只读 status/diff/log/branch/show/stash-list；
    /// 写 add/commit/restore/stash-push/stash-pop/checkout-b 过审批闸门；push 不在动作面）
    Git,
    /// 子智能体派生：主智能体把封闭子任务交给独立上下文的子智能体执行（单层限制，
    /// 子级无 spawn/agent_manage），返回结论摘要。并发与超时受控（spec: subagent-spawn）
    Spawn,
    /// 跨会话互通：列示/检索同组会话、读取历史、向另一会话投递消息并触发执行。
    /// 组隔离在工具层强制（只允许同 group_id 的会话互相可见）。
    Sessions,
    /// 技能自管理：列示/创建/更新/删除技能包与导出 SKILL.md。
    /// 仅组主智能体与独立指挥体默认获得（子个体需在编成 tools 中显式声明）。
    #[serde(rename = "skill_manage")]
    SkillManage,
    /// 技能只读目录：按适用任务搜索并读取技能摘要/正文，不修改技能目录或权限。
    #[serde(rename = "skill_read")]
    SkillRead,
    /// 动态上下文压缩（实验性，experiments.dynamicCompaction 开启才下发）：
    /// 模型自行判断时机，把窗口外旧历史主动压成滚动摘要
    #[serde(rename = "context_compact")]
    ContextCompact,
    #[serde(rename = "context_view")]
    ContextView,
    #[serde(rename = "context_prune")]
    ContextPrune,
    /// 会话级任务清单（spec: agent-todo）：长任务自组织——全量重写条目（内容+状态），
    /// 清单非空时每轮注入系统提示（✅/🔄/⬜ 渲染），模型随时看到进度全景
    Todo,
    /// 元智能体观测（实验性 experiments.metaAgent）：读运行数据聚合
    /// （按 agent 的工具统计/最近失败/adaptation 现状）
    #[serde(rename = "meta_observe")]
    MetaObserve,
    /// 元智能体改进提议（实验性 experiments.metaAgent）：结构化提议落 [meta] 审批单
    #[serde(rename = "meta_propose")]
    MetaPropose,
    /// 元智能体构建（实验性 experiments.metaAgent）：新智能体/组定义草稿落 [meta] 审批单
    #[serde(rename = "meta_build")]
    MetaBuild,
    /// 语音回复（assistant-parity T2）：文本 → TTS 合成 → 语音条产出（outbox voice
    /// artifact），收束时经平台直发（telegram sendVoice / napcat record）或 WebUI 卡片。
    /// 未配置 TTS 能力模型时返回未装配说明（不进工具面）。
    #[serde(rename = "speech_reply")]
    Speech,
    /// 知识写入（knowledge-base）：通用知识沉淀进全智能体共享知识库
    /// （内容哈希去重，重复写入去重提升）；与记忆分离——知识不分区
    #[serde(rename = "knowledge_write")]
    KnowledgeWrite,
    /// 知识读取（knowledge-base）：op=search 检索 / get 取全文 / list 最近
    #[serde(rename = "knowledge_read")]
    KnowledgeRead,
    /// 图像生成（image-gen）：prompt → 图片（PNG/JPEG/WebP），产物经 outbox
    /// 随本轮回复直发。未配置生图槽位时不下发（不承诺不存在的能力）。
    #[serde(rename = "image_gen")]
    ImageGen,
    /// 图表渲染（chart-rendering）：mermaid 源码 → SVG（Kroki 兼容端点），
    /// 产物经 outbox 随本轮回复直发。chart.endpoint 空串时不下发。
    #[serde(rename = "render_chart")]
    RenderChart,
    /// 深度研究（deep-research）：topic → 计划 → 并行检索 → 引用聚合 →
    /// 结构化 Markdown 报告（四节 + 内联引用 + 来源清单）。
    #[serde(rename = "research_report")]
    ResearchReport,
    /// 有界程序化工具组合（capability-parity 5.2）：JSON 步骤清单串行组合
    /// 当前已授权工具，中间结果不回灌模型，只返回逐步状态与最终摘要。
    /// 子调用走 execute_named 全链（授权/审批/沙箱/脱敏/审计原样生效）。
    #[serde(rename = "programmatic")]
    Programmatic,
    #[serde(rename = "device.audio.play")]
    DeviceAudioPlay,
    #[serde(rename = "device.camera.capture")]
    DeviceCameraCapture,
}

impl ToolName {
    /// 全枚举（能力快照逐项判定用；与 key()/下发链一一对应）
    pub fn all() -> &'static [ToolName] {
        use ToolName::*;
        &[
            Read,
            Filesystem,
            Terminal,
            Edit,
            Patch,
            Grep,
            Glob,
            WebSearch,
            WebFetch,
            AgentManage,
            Schedule,
            Browser,
            Computer,
            MemoryRead,
            MemoryWrite,
            MemoryLink,
            Git,
            Spawn,
            Sessions,
            SkillManage,
            SkillRead,
            ContextCompact,
            ContextView,
            ContextPrune,
            Todo,
            MetaObserve,
            MetaPropose,
            MetaBuild,
            Speech,
            KnowledgeWrite,
            KnowledgeRead,
            ImageGen,
            RenderChart,
            ResearchReport,
            Programmatic,
            DeviceAudioPlay,
            DeviceCameraCapture,
        ]
    }

    pub fn key(self) -> &'static str {
        match self {
            ToolName::Read => "read",
            ToolName::Filesystem => "filesystem",
            ToolName::Terminal => "terminal",
            ToolName::Edit => "edit",
            ToolName::Patch => "patch",
            ToolName::Grep => "grep",
            ToolName::Glob => "glob",
            ToolName::WebSearch => "web_search",
            ToolName::WebFetch => "web_fetch",
            ToolName::AgentManage => "agent_manage",
            ToolName::Schedule => "schedule",
            ToolName::Browser => "browser",
            ToolName::Computer => "computer",
            ToolName::MemoryRead => "memory_read",
            ToolName::MemoryWrite => "memory_write",
            ToolName::MemoryLink => "memory_link",
            ToolName::Git => "git",
            ToolName::Spawn => "spawn",
            ToolName::Sessions => "sessions",
            ToolName::SkillManage => "skill_manage",
            ToolName::SkillRead => "skill_read",
            ToolName::ContextCompact => "context_compact",
            ToolName::ContextView => "context_view",
            ToolName::ContextPrune => "context_prune",
            ToolName::Todo => "todo",
            ToolName::MetaObserve => "meta_observe",
            ToolName::MetaPropose => "meta_propose",
            ToolName::MetaBuild => "meta_build",
            ToolName::Speech => "speech_reply",
            ToolName::KnowledgeWrite => "knowledge_write",
            ToolName::KnowledgeRead => "knowledge_read",
            ToolName::ImageGen => "image_gen",
            ToolName::RenderChart => "render_chart",
            ToolName::ResearchReport => "research_report",
            ToolName::Programmatic => "programmatic",
            ToolName::DeviceAudioPlay => "device.audio.play",
            ToolName::DeviceCameraCapture => "device.camera.capture",
        }
    }

    /// 只读工具（无副作用）：同轮可并发执行（memory_link 混合读/写语义，按写工具串行口径处理）
    pub fn is_readonly(self) -> bool {
        matches!(
            self,
            ToolName::Read
                | ToolName::Grep
                | ToolName::Glob
                | ToolName::WebSearch
                | ToolName::WebFetch
                | ToolName::MemoryRead
                | ToolName::Todo
                | ToolName::MetaObserve
                | ToolName::KnowledgeRead
                | ToolName::SkillRead
                | ToolName::ContextView
        )
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "read" => Some(ToolName::Read),
            "filesystem" => Some(ToolName::Filesystem),
            "terminal" => Some(ToolName::Terminal),
            "edit" => Some(ToolName::Edit),
            "patch" => Some(ToolName::Patch),
            "grep" => Some(ToolName::Grep),
            "glob" => Some(ToolName::Glob),
            "web_search" => Some(ToolName::WebSearch),
            "web_fetch" => Some(ToolName::WebFetch),
            "agent_manage" => Some(ToolName::AgentManage),
            "schedule" => Some(ToolName::Schedule),
            "browser" => Some(ToolName::Browser),
            "computer" => Some(ToolName::Computer),
            "memory_read" => Some(ToolName::MemoryRead),
            "memory_write" => Some(ToolName::MemoryWrite),
            "memory_link" => Some(ToolName::MemoryLink),
            "git" => Some(ToolName::Git),
            "spawn" => Some(ToolName::Spawn),
            "sessions" => Some(ToolName::Sessions),
            "skill_manage" => Some(ToolName::SkillManage),
            "skill_read" => Some(ToolName::SkillRead),
            "context_compact" => Some(ToolName::ContextCompact),
            "context_view" => Some(ToolName::ContextView),
            "context_prune" => Some(ToolName::ContextPrune),
            "meta_observe" => Some(ToolName::MetaObserve),
            "meta_propose" => Some(ToolName::MetaPropose),
            "meta_build" => Some(ToolName::MetaBuild),
            "todo" => Some(ToolName::Todo),
            "speech_reply" => Some(ToolName::Speech),
            "knowledge_write" => Some(ToolName::KnowledgeWrite),
            "knowledge_read" => Some(ToolName::KnowledgeRead),
            "image_gen" => Some(ToolName::ImageGen),
            "render_chart" => Some(ToolName::RenderChart),
            "research_report" => Some(ToolName::ResearchReport),
            "programmatic" => Some(ToolName::Programmatic),
            "device.audio.play" => Some(ToolName::DeviceAudioPlay),
            "device.camera.capture" => Some(ToolName::DeviceCameraCapture),
            _ => None,
        }
    }

    /// 全量工具面（agent-tool-surface 口径：编成未声明 tools = 沿用全量）。
    /// 运行时可见性仍按既有开关收窄：搜索/浏览器/Computer 按探测与配置、
    /// meta 组按实验开关（gateway tool_specs 内判定）——全集只是「声明白名单
    /// 为空时的默认值」，与显式声明全量等价。
    pub fn full_set() -> Vec<Self> {
        vec![
            ToolName::Read,
            ToolName::Filesystem,
            ToolName::Terminal,
            ToolName::Edit,
            ToolName::Patch,
            ToolName::Grep,
            ToolName::Glob,
            ToolName::WebSearch,
            ToolName::WebFetch,
            ToolName::AgentManage,
            ToolName::Schedule,
            ToolName::Browser,
            ToolName::Computer,
            ToolName::MemoryRead,
            ToolName::MemoryWrite,
            ToolName::MemoryLink,
            ToolName::Git,
            ToolName::Spawn,
            ToolName::Sessions,
            ToolName::SkillManage,
            ToolName::SkillRead,
            ToolName::ContextCompact,
            ToolName::ContextView,
            ToolName::ContextPrune,
            ToolName::Todo,
            ToolName::MetaObserve,
            ToolName::MetaPropose,
            ToolName::MetaBuild,
            ToolName::Speech,
            ToolName::KnowledgeWrite,
            ToolName::KnowledgeRead,
            ToolName::ImageGen,
            ToolName::RenderChart,
            ToolName::ResearchReport,
            ToolName::Programmatic,
        ]
    }
}

/// 外部通道路径的能力边界（通道级）：只聊天 / 可调工具 / 可电脑操控。
///
/// 这是**执行期**约束，不是提示词建议：Chat 不下发任何工具 schema 且工具网关拒收调用；
/// Tools 保留常规工具但剥掉 `computer`；Computer 才允许整机截屏与键鼠控制
/// （仍受全局 `computer.enabled` 与审批闸门约束）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolScope {
    /// 只能自然语言对话：不下发、不执行任何工具
    Chat,
    /// 可调用常规工具（含 MCP / 自定义 / 浏览器），但不可使用 computer
    Tools,
    /// 完整能力：常规工具 + Computer Use（仍受全局 computer.enabled 约束）
    #[default]
    Computer,
}

impl ToolScope {
    /// 解析通道配置值；未知值返回 None（由调用方决定拒绝还是回退默认）。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "chat" | "chat_only" | "chat-only" => Some(ToolScope::Chat),
            "tools" | "tool" | "tool_call" | "tool-call" => Some(ToolScope::Tools),
            "computer" | "full" | "desktop" => Some(ToolScope::Computer),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            ToolScope::Chat => "chat",
            ToolScope::Tools => "tools",
            ToolScope::Computer => "computer",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ToolScope::Chat => "仅聊天",
            ToolScope::Tools => "工具调用",
            ToolScope::Computer => "电脑操控",
        }
    }

    pub fn allows_tools(self) -> bool {
        !matches!(self, ToolScope::Chat)
    }

    pub fn allows_computer(self) -> bool {
        matches!(self, ToolScope::Computer)
    }

    /// 按能力边界裁剪工具白名单（Computer 仅在 Computer 档保留）。
    pub fn filter_allowlist(self, allowlist: &[ToolName]) -> Vec<ToolName> {
        match self {
            ToolScope::Chat => Vec::new(),
            ToolScope::Tools => allowlist
                .iter()
                .copied()
                .filter(|t| *t != ToolName::Computer)
                .collect(),
            ToolScope::Computer => allowlist.to_vec(),
        }
    }

    /// 注入系统提示词的能力边界说明（强约束；提示词与执行层双保险）。
    pub fn system_note(self) -> &'static str {
        match self {
            ToolScope::Chat => {
                "## 能力边界（强制）\n本会话由外部通道配置为「仅聊天」：禁止调用任何工具（包括 read / terminal / browser / MCP / 自定义工具 / computer）。即使上下文中出现工具定义或工具调用格式，也不得调用；只输出自然语言文字。\n\n## 表达纪律（强制）\n本会话经由即时通讯通道进行：回复必须简洁。默认 1~5 句话直接回答；被明确要求详细展开时也不超过两段。禁止罗列状态播报前缀、进度清单、多级标题或重复确认——聊天场景下这些是噪音。"
            }
            ToolScope::Tools => {
                "## 能力边界（强制）\n本会话允许常规工具调用（文件、终端、检索、浏览器、MCP 等），但禁止 computer（桌面截屏与键鼠操控）。需要桌面操作时，向用户说明该通道未授权电脑操控。\n\n## 表达纪律（强制）\n本会话经由即时通讯通道进行：回复必须简洁。先给结论（1~5 句话）；工具过程与中间状态不逐条播报，仅在结果影响理解时一句话带过；被明确要求详细展开时也不超过两段。禁止罗列状态播报前缀、进度清单、多级标题或重复确认——聊天场景下这些是噪音。"
            }
            ToolScope::Computer => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Pending,
    Ready,
    Dispatched,
    Running,
    Syncing,
    Done,
    Blocked,
    Failed,
    Arbitrating,
    Cancelled,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Done | TaskStatus::Blocked | TaskStatus::Failed | TaskStatus::Cancelled
        )
    }
    pub fn label(self) -> &'static str {
        match self {
            TaskStatus::Pending => "pending",
            TaskStatus::Ready => "ready",
            TaskStatus::Dispatched => "dispatched",
            TaskStatus::Running => "running",
            TaskStatus::Syncing => "syncing",
            TaskStatus::Done => "done",
            TaskStatus::Blocked => "blocked",
            TaskStatus::Failed => "failed",
            TaskStatus::Arbitrating => "arbitrating",
            TaskStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Priority {
    P0,
    P1,
    P2,
    P3,
}

impl Priority {
    pub fn label(self) -> &'static str {
        match self {
            Priority::P0 => "P0",
            Priority::P1 => "P1",
            Priority::P2 => "P2",
            Priority::P3 => "P3",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    InProgress,
    Done,
    Blocked,
    NeedArbitration,
}

/// Explicit terminal meaning of an execution, separate from whether its async
/// future returned successfully.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionReason {
    Completed,
    InProgress,
    Blocked,
    AwaitingDecision,
    Cancelled,
    TimedOut,
    Failed,
}

impl CompletionReason {
    pub fn key(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::AwaitingDecision => "awaiting_decision",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Failed => "failed",
        }
    }
}

impl SyncStatus {
    pub fn label(self) -> &'static str {
        match self {
            SyncStatus::InProgress => "in_progress",
            SyncStatus::Done => "done",
            SyncStatus::Blocked => "blocked",
            SyncStatus::NeedArbitration => "need_arbitration",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphStatus {
    Planning,
    Executing,
    Converged,
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Orchestrator,
    Unit,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Code,
    Config,
    Log,
    Test,
    Command,
    Doc,
    #[serde(rename = "userInput")]
    UserInput,
    Reasoning,
}

impl EvidenceKind {
    pub fn label(self) -> &'static str {
        match self {
            EvidenceKind::Code => "code",
            EvidenceKind::Config => "config",
            EvidenceKind::Log => "log",
            EvidenceKind::Test => "test",
            EvidenceKind::Command => "command",
            EvidenceKind::Doc => "doc",
            EvidenceKind::UserInput => "userInput",
            EvidenceKind::Reasoning => "reasoning",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskSeverity {
    Low,
    Mid,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum RouteLevel {
    L0,
    L1,
    L2,
    L3,
}

// ---------------------------------------------------------------- 智能体组与个体定义

/// 组级能力模型覆盖（"档案ID" 或 "档案ID/模型名"）：每个组可用不同的模型栈；
/// 任一项缺省 = 跟随「模型设置」页的全局槽位
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GroupCapabilities {
    /// 语音合成（TTS）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech: Option<String>,
    /// 语音识别 / 语音转述
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcribe: Option<String>,
    /// 视觉转述
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_relay: Option<String>,
    /// 嵌入（组记忆语义检索）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<String>,
    /// 图像生成（image-gen）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_gen: Option<String>,
}

// ---------------------------------------------------------------- 编成模板

/// 编成模板元数据(entities/templates/<kind>/<id>/template.json):用户与 agent 均可基于模板创建
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    /// unit = 子个体模板;group = 组模板
    pub kind: String,
}

/// 缺省只兼容旧层级组；未知类型必须反序列化失败，不能降格执行。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupType {
    #[default]
    Hierarchical,
    Peer,
}

/// 智能体组元数据：组是隔离与切换的基本单位（docs/09）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupMeta {
    #[serde(default)]
    pub group_type: GroupType,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 组内主智能体：直接对接用户、拥有组内最大权限（可增删改其他智能体）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
    /// 组工作区：该组个体的工具操作根目录（相对 = 全局工作区下；缺省 = 全局工作区）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// 组默认模型（"档案ID" 或 "档案ID/模型名"；缺省 = 跟随全局生效档案；
    /// 组内未显式指定模型的个体随组）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_routing: Option<crate::model_routing::ModelRouting>,
    /// 组级能力模型覆盖：每组可用不同模型栈；缺省字段跟随全局槽位
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<GroupCapabilities>,
    /// 自我优化开关（group-self-optimize）：开启后主智能体可在运行中自行增删改
    /// 子个体（含内置组解除编成保护）；缺省 = 关（保持出厂保护口径）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_optimize: Option<bool>,
    /// 内置组（默认智能集群）：定义受保护，不可增删个体
    #[serde(default)]
    pub builtin: bool,
    pub created_at: String,
}

impl GroupMeta {
    pub fn validate_members(&self, members: &[AgentDefinition]) -> anyhow::Result<()> {
        if self.group_type == GroupType::Peer {
            anyhow::ensure!(
                !self.builtin && self.primary.is_none(),
                "平级组不能是内置组或设置固定primary"
            );
            let ids: std::collections::BTreeSet<_> =
                members.iter().map(|member| &member.identifier).collect();
            anyhow::ensure!(
                members.len() >= 2 && ids.len() == members.len(),
                "平级组须至少两位不重复成员"
            );
            anyhow::ensure!(
                !self.self_optimize_enabled(),
                "平级协作不授予自动修改编成权"
            );
            anyhow::ensure!(
                members
                    .iter()
                    .all(|member| member.link_mode == LinkMode::Delegate),
                "平级协作不支持 CLI 后台或子代理"
            );
        }
        Ok(())
    }
    /// 自我优化是否生效：显式开启才生效（缺省/None = 关）
    pub fn self_optimize_enabled(&self) -> bool {
        self.self_optimize.unwrap_or(false)
    }
}

fn empty_io_schema() -> AgentIoSchema {
    AgentIoSchema {
        required: vec![],
        optional: vec![],
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentIoSchema {
    #[serde(default)]
    pub required: Vec<String>,
    #[serde(default)]
    pub optional: Vec<String>,
}

/// 同一智能连结在不同个体上的用途。旧定义的 link 只接收外派任务。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkMode {
    #[default]
    Delegate,
    Subagent,
    Backend,
}

impl LinkMode {
    fn is_delegate(&self) -> bool {
        *self == Self::Delegate
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefinition {
    pub name: String,
    pub identifier: String,
    /// 领域标签（自由文本；默认组装载时将旧枚举值规范化为中文标签）
    pub domain: String,
    pub tier: Tier,
    pub description: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub tools: Vec<ToolName>,
    #[serde(default)]
    pub when_to_call: String,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub composable_with: Vec<String>,
    #[serde(default = "empty_io_schema")]
    pub input_schema: AgentIoSchema,
    #[serde(default = "empty_io_schema")]
    pub output_schema: AgentIoSchema,
    #[serde(default)]
    pub prompt_file: String,
    #[serde(default)]
    pub model_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_routing: Option<crate::model_routing::ModelRouting>,
    /// 引用 nexus.links 中的连结体，配置和密钥只由智能连结持有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "LinkMode::is_delegate")]
    pub link_mode: LinkMode,
    /// 单智能体对话循环工具步数上限覆盖（None = 用全局默认 security.chatMaxSteps；
    /// 组派发路径不受此项影响，仍取派发约束 unitMaxSteps）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<usize>,
}

// ---------------------------------------------------------------- 消息与三账

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Statement {
    pub tag: SpeechTag,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_level: Option<EvidenceLevel>,
}

impl Statement {
    pub fn new(tag: SpeechTag, text: impl Into<String>) -> Self {
        Statement {
            tag,
            text: text.into(),
            evidence_level: None,
        }
    }
    pub fn report(text: impl Into<String>) -> Self {
        Statement::new(SpeechTag::报告, text)
    }
    pub fn warn(text: impl Into<String>) -> Self {
        Statement::new(SpeechTag::警告, text)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LedgerTask {
    pub goal: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub forbidden: Vec<String>,
    #[serde(default)]
    pub priorities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEvidenceItem {
    pub text: String,
    pub level: EvidenceLevel,
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEvidence {
    #[serde(default)]
    pub confirmed: Vec<LedgerEvidenceItem>,
    #[serde(default)]
    pub gaps: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerRisk {
    #[serde(default)]
    pub open_assertions: Vec<String>,
    #[serde(default)]
    pub impact: Vec<String>,
    #[serde(default)]
    pub revert_paths: Vec<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionLedger {
    pub task: LedgerTask,
    pub evidence: LedgerEvidence,
    pub risk: LedgerRisk,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    /// 新会话由registry捕获；旧会话缺省层级语义，转换组不能改绑旧会话。
    #[serde(default)]
    pub group_type: GroupType,
    /// 只冻结执行类型/primary及当时模型默认，不是当前管理权限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_snapshot: Option<GroupMeta>,
    pub id: String,
    pub title: String,
    pub status: String,
    /// 会话归属的智能体组（组是交互对象：切组即切换会话上下文；旧数据归入 default）
    #[serde(default = "default_session_group")]
    pub group_id: String,
    /// Immutable project root for this conversation. Legacy sessions retain gateway defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Backing session for a collaboration room (also inherited by dispatched children).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collaboration_id: Option<String>,
    /// 记忆分区覆盖（外部通道「记忆隔离」用）：None = 与同组所有会话共享记忆；
    /// Some(partition) = 该会话的读写都落在独立分区，不与同组其他平台会话互通。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_partition: Option<String>,
    /// 滚动摘要：超出窗口的历史经 LLM 压缩后的连续上下文（多轮对话记忆）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling_summary: Option<String>,
    /// 摘要已覆盖到的消息条数（增量压缩从此续起）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_upto: Option<usize>,
    /// 稳定压缩游标：摘要最后覆盖的消息 ID。优先于兼容计数使用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_cursor: Option<String>,
    /// 派生来源（fork 分支）：原会话 id 与截至轮次；非派生会话为空
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_upto: Option<usize>,
    /// 末条消息预览与活跃时间（list_sessions 动态附加，不入存储）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_active_at: Option<String>,
    /// 用户置顶（会话列表置顶分组；默认 false）
    #[serde(default)]
    pub pinned: bool,
    /// 归档时间（ISO）：None = 未归档；Some = 已归档（移出主列表与聊天左栏，
    /// 归档区可见可恢复——归档是可逆状态而非删除，旧数据缺省 None 零迁移）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    /// 会话来源（session-management，读时派生不入存储）：`console` 或
    /// `channel:{channelId}:{chatKey}`。由 title 约定解析，新旧会话同口径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// 来源展示名（读时派生）：通道会话 = `流显示名·标签`（流名来自 flow 表，
    /// 缺省 chat_key）；控制台会话缺省（展示名即 title）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_label: Option<String>,
    /// 消息条数（管理页附加，不入存储）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_count: Option<usize>,
    pub ledger: SessionLedger,
    pub created_at: String,
    pub updated_at: String,
}

fn default_session_group() -> String {
    "exmachina".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub id: String,
    pub session_id: String,
    pub role: MessageRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub statements: Vec<Statement>,
    pub created_at: String,
    /// 所属轮次（写库时标注；工具卡回滚按钮的 undo 目标）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<TokenUsage>,
    /// 本轮思维链（收束时由服务端留存，过程收起栏数据源）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// 末条消息预览与活跃时间（会话列表扫描用，不入存储——list_sessions 动态附加）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_active_at: Option<String>,
    /// 本轮工具调用轨迹（收束时由服务端留存）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<crate::round_trace::ToolCallRecord>,
    /// 有序过程步骤（思考段落 / 工具调用按发生顺序交错；「按调用顺序显示每一次」数据源）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<crate::round_trace::TraceStep>,
    /// 入站附件（im-inbound-attach）：外部通道发来的图片/文件/语音随 user 消息落库，
    /// WebUI 会话视图据此渲染缩略图（此前只落占位文本，聊天流里看不到用户发过的图）。
    /// path 为工作区相对路径（展示层经 /api/asset 预览）；与出站 artifacts（outbox）字段同名异源。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<InboundAttachment>,
}

/// 入站附件条目（im-inbound-attach）：随 user 消息落库的媒体元数据
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InboundAttachment {
    /// image | voice | file
    pub kind: String,
    /// 工作区相对路径（.exmachina/inbox/...；展示层经 /api/asset 内联预览）
    pub path: String,
    /// 原始文件名（展示层 caption / 下载名）
    pub name: String,
    /// Original receiving session, assigned by the host before persistence.
    /// Fork/copy preserves this value; a parent relation is not a read grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session: Option<String>,
}

// ---------------------------------------------------------------- 会话检索（session-search）

/// 会话检索命中：标题或最近 200 条消息正文匹配关键词。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchHit {
    pub session_id: String,
    pub title: String,
    /// 标题本身命中（标题命中的结果排在仅正文命中之前）
    pub title_match: bool,
    /// 命中消息条数（同一会话只出现一次，这里计全部命中）
    pub message_matches: usize,
    /// 命中消息片段（至多 2 条；含 messageId 供前端定位）
    pub snippets: Vec<MessageSnippet>,
    /// 会话最近活跃时间（末条消息时间，缺省 updatedAt）
    pub last_active_at: String,
}

/// 检索命中的单条消息片段（正文截断至约 80 字符且保留关键词）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSnippet {
    pub message_id: String,
    pub role: MessageRole,
    pub text: String,
    pub created_at: String,
    /// 来源标记（im: / imctx: / auto: 等），普通消息缺失
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt: u64,
    pub completion: u64,
}

// ---------------------------------------------------------------- 任务 DAG

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskNode {
    pub id: String,
    pub session_id: String,
    pub graph_id: String,
    pub agent_identifier: String,
    pub title: String,
    pub objective: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<crate::model_routing::ModelSelection>,
    pub acceptance: Vec<String>,
    pub priority: Priority,
    pub depends_on: Vec<String>,
    pub status: TaskStatus,
    #[serde(default)]
    pub input_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_report_id: Option<String>,
    /// Exact execution round that produced this node.  Legacy graphs omit it
    /// and are never matched to a scoped report by inference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    pub retry_count: u32,
    pub idempotency_key: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskGraph {
    pub id: String,
    pub session_id: String,
    pub nodes: Vec<TaskNode>,
    pub status: GraphStatus,
    /// Capability scope used by this graph.  Legacy graphs omit it and must
    /// recover with a restricted scope rather than silently gaining Computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_scope: Option<ToolScope>,
    pub created_at: String,
}

// ---------------------------------------------------------------- 调度与回流

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchBoundary {
    pub in_scope: Vec<String>,
    pub forbidden: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchInput {
    pub ref_id: String,
    pub kind: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchConstraints {
    pub max_steps: u32,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchOrder {
    pub task_node_id: String,
    pub objective: String,
    pub acceptance: Vec<String>,
    pub boundary: DispatchBoundary,
    pub inputs: Vec<DispatchInput>,
    pub tool_allowlist: Vec<ToolName>,
    pub constraints: DispatchConstraints,
    pub report_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<crate::model_routing::ModelSelection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceItem {
    pub level: EvidenceLevel,
    pub kind: EvidenceKind,
    #[serde(rename = "ref")]
    pub reference: String,
    /// 备注可缺省：模型常省略（提示词模板将其示为「…」占位），缺省按空串收——
    /// 结构校验只应拦「字段类型错」，不该因可选括注字段把整份报告打回（重写预算 2 次，打回即节点失败）
    #[serde(default)]
    pub note: String,
}

/// A deliverable registered by a real tool in this execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactItem {
    pub kind: String,
    pub reference: String,
    #[serde(default)]
    pub caption: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskItem {
    pub text: String,
    pub severity: RiskSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockerItem {
    pub reason: String,
    pub unblock_condition: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictItem {
    pub parties: Vec<String>,
    pub point: String,
    pub levels: std::collections::BTreeMap<String, EvidenceLevel>,
    pub suggestion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppendNodeProposal {
    pub title: String,
    pub agent_identifier: String,
    pub objective: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NextSuggestion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_nodes: Option<Vec<AppendNodeProposal>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub source_agent: String,
    pub task_node_id: String,
    pub status: SyncStatus,
    pub statements: Vec<Statement>,
    pub summary: String,
    #[serde(default)]
    pub evidence: Vec<EvidenceItem>,
    /// Real deliverables collected from the execution outbox; old reports omit it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactItem>,
    #[serde(default)]
    pub risks: Vec<RiskItem>,
    #[serde(default)]
    pub blockers: Vec<BlockerItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts: Option<Vec<ConflictItem>>,
    #[serde(default)]
    pub next_suggestion: NextSuggestion,
    pub confidence: f64,
    /// 解析层受控修复标记（sync-report-resilience）：缺白名单字段
    /// （summary/confidence/title/agentIdentifier）补齐重试成功时置 true。
    /// 旁路标记——不是契约必填字段，仅事件与回流 JSON 可见，指挥体可识别
    /// 低置信来源。正常解析产出 None（不序列化，旧契约不变）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repaired: Option<bool>,
}

impl SyncReport {
    /// A Done status with unresolved blockers is not a completed execution.
    pub fn completion_reason(&self) -> CompletionReason {
        match self.status {
            SyncStatus::Done if self.blockers.is_empty() => CompletionReason::Completed,
            SyncStatus::Done | SyncStatus::Blocked => CompletionReason::Blocked,
            SyncStatus::InProgress => CompletionReason::InProgress,
            SyncStatus::NeedArbitration => CompletionReason::AwaitingDecision,
        }
    }
}

// ---------------------------------------------------------------- 指挥体计划

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanNode {
    pub id: String,
    pub title: String,
    pub agent_identifier: String,
    pub objective: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub priority: Priority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<crate::model_routing::ModelSelection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorPlan {
    pub route_level: RouteLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playbook: Option<String>,
    pub boundary: DispatchBoundary,
    pub goal: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub nodes: Vec<PlanNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_answer: Option<Vec<Statement>>,
}

// ---------------------------------------------------------------- Playbook

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybookStep {
    pub key: String,
    pub agent_identifier: String,
    pub title: String,
    pub objective_template: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub parallel: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playbook {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub trigger_signals: Vec<String>,
    pub description: String,
    pub steps: Vec<PlaybookStep>,
    pub terminal: String,
}

// ---------------------------------------------------------------- 全连结消息与事件

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub id: String,
    pub topic: String,
    pub from: String,
    pub to: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_node_id: Option<String>,
    pub payload: serde_json::Value,
    pub trace_id: String,
    pub created_at: String,
}

impl Envelope {
    pub fn new(
        topic: impl Into<String>,
        from: impl Into<String>,
        to: impl Into<String>,
        kind: impl Into<String>,
        session_id: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        Envelope {
            id: uuid::Uuid::new_v4().to_string(),
            topic: topic.into(),
            from: from.into(),
            to: to.into(),
            kind: kind.into(),
            session_id: session_id.into(),
            task_node_id: None,
            payload,
            trace_id: uuid::Uuid::new_v4().to_string(),
            created_at: now_iso(),
        }
    }
}

/// 推送给渠道（WS/CLI）的核心事件
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub session_id: String,
    pub payload: serde_json::Value,
}

/// Broadcast only a sanitized event payload. Persistence applies the same sanitizer
/// independently so alternate stores and live subscribers share one safety boundary.
pub fn broadcast_core_event(sender: &tokio::sync::broadcast::Sender<CoreEvent>, event: CoreEvent) {
    let _ = sender.send(crate::tools::redact_core_event(event));
}

/// 领域标签规范化：默认组旧枚举值 → 中文标签（自定义组可用任意文本）
pub fn normalize_domain(raw: &str) -> String {
    match raw {
        "coordination" => "协调域".into(),
        "research" => "研究域".into(),
        "architecture" => "架构域".into(),
        "implementation" => "实作域".into(),
        "verification" => "校验域".into(),
        "rationality" => "理性域".into(),
        "documentation" => "文档域".into(),
        "integration" => "集成域".into(),
        "operations" => "运维域".into(),
        "security" => "安全域".into(),
        "common" => "公共".into(),
        other => other.to_string(),
    }
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Unix 毫秒时间戳（配对码过期等数值比较口径）
pub fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

// ---------------------------------------------------------------- 技能包（SKILL.md 通用格式）

/// 学习来源的冻结私域；摘要不含消息正文，也不是可脱离当前Store使用的授权票据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LearningSourceScope {
    pub version: u32,
    pub source_session: String,
    pub source_created_at: String,
    /// 宿主在来源写入时签发的耐久代际；旧缺证明记录只可治理，读取不得补签。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_generation: Option<String>,
    pub domain: String,
    /// 缺项目、派生或协作会话不能被猜测扩散到同名组的其他会话。
    pub session_only: bool,
    /// 个体候选在提交时冻结登记定义与组代际；摘要本身不是当前登记或执行授权。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<LearningAgentScope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LearningAgentScope {
    pub version: u32,
    pub identifier: String,
    pub definition: String,
    /// 由宿主耐久登记签发；旧摘要缺此字段可被读取治理，但不能补作当前授权。
    #[serde(default)]
    pub registration: String,
    /// 组的登记代际；独立个体没有组登记，不能拿侧栏补值。
    pub group_created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "binding",
    rename_all = "snake_case",
    deny_unknown_fields
)]
#[allow(
    clippy::large_enum_variant,
    reason = "Preserve the public owned-payload API without adding an allocation to every record."
)]
pub enum SkillVisibility {
    /// 仅显式全局治理批准的学习候选使用；不是由空agents推断。
    Global,
    Scoped(LearningSourceScope),
}

/// 技能包：任务目标命中触发词时，把指令注入相关个体的派发指令。
/// 存储格式 = SKILL.md（YAML frontmatter + Markdown 正文=instructions，跨工具通用标准）；
/// 旧 `*.json` 单文件仍可读（热转换，迁移零成本）。热装载，扩编不写代码。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SkillDef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 触发词：目标/节点标题包含任一词即注入
    #[serde(default)]
    pub triggers: Vec<String>,
    /// 随派发下发的行为约束与作业知识（= SKILL.md 正文）
    pub instructions: String,
    /// 适用的个体 identifier；空 = 全体适用
    #[serde(default)]
    pub agents: Vec<String>,
    /// 可选工具要求；旧技能缺省为空，表示依赖未知而不是全部就绪。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_tools: Vec<String>,
    /// 可选运行依赖（命令名、包名或能力标识），仅作诊断元数据。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub created_at: String,
    /// 运行期使用统计（由技能目录侧车 `.usage.jsonl` 聚合，不写入 SKILL.md）
    #[serde(default)]
    pub use_count: u64,
    /// 成功完成次数（工具注入技能后所在节点终态为完成）
    #[serde(default)]
    pub success_count: u64,
    /// 最近一次使用时间（ISO）
    #[serde(default)]
    pub last_used_at: String,
    /// 来源：manual / agent / import / learning；标签本身不授予读取或发布权。
    #[serde(default)]
    pub source: String,
    /// 单调递增版本号（capability-parity 6.5 受控写入）：每次成功更新 +1，
    /// 新版本未生效前旧版本保持可注入；回滚 = 恢复历史版本行。
    #[serde(default)]
    pub version: u64,
    /// 最近一次版本变更时间（ISO）
    #[serde(default)]
    pub updated_at: String,
    /// 缺字段的手工/导入技能保留兼容；旧learning技能缺范围时拒绝自动/模型读取。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<SkillVisibility>,
}

impl SkillDef {
    pub fn applies_to(&self, agent: &str) -> bool {
        self.agents.is_empty() || self.agents.iter().any(|a| a == agent)
    }

    pub fn matches(&self, text: &str) -> bool {
        crate::skill_selection::skill_match_score(self, text) > 0
    }
}

/// 管理面内容编辑：不可通过编辑请求替换source、冻结visibility或创建身份。
/// 可选字段缺席时保留原值；expectedVersion在同一技能写锁内比较，删除后不能隐式新建。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillContentUpdate {
    pub expected_version: u64,
    pub name: String,
    pub instructions: String,
    pub description: Option<String>,
    pub triggers: Option<Vec<String>>,
    pub agents: Option<Vec<String>>,
    pub required_tools: Option<Vec<String>>,
    pub dependencies: Option<Vec<String>>,
}

/// 协议文档（`<组目录>/protocol/*.md`）：frontmatter 元数据 + 正文。
/// 按触发词在规划（plan）与派发（unit）两处按需注入，见 protocol/README.md。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolDef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 触发词：任务输入或节点目标包含任一词即命中
    #[serde(default)]
    pub triggers: Vec<String>,
    /// 注入点：plan（仅规划）| unit（仅派发）| both（缺省）
    #[serde(default)]
    pub scope: String,
    /// 限定的个体 identifier；空 = 全体适用（仅 unit 注入生效）
    #[serde(default)]
    pub agents: Vec<String>,
    /// 协议正文（不含 frontmatter）
    pub body: String,
}

impl ProtocolDef {
    pub fn injects_plan(&self) -> bool {
        self.scope != "unit"
    }

    pub fn injects_unit(&self) -> bool {
        self.scope != "plan"
    }

    pub fn applies_to(&self, agent: &str) -> bool {
        self.agents.is_empty() || self.agents.iter().any(|a| a == agent)
    }

    pub fn matches(&self, text: &str) -> bool {
        self.triggers
            .iter()
            .any(|t| !t.trim().is_empty() && text.contains(t.trim()))
    }
}

// ---------------------------------------------------------------- 自动化（cron/心跳，docs/10）

/// 定时任务：五段 cron 表达式或一次性 `at`（ISO8601）；到期由网关调度器唤醒智能体执行。
///
/// 三种任务类型（`kind`）共用一张表与一套启停/运行记录：
/// - `cron`  定时任务：按五段 cron 周期触发
/// - `at`    预约任务：到点把 `prompt` 投递到指定会话（额度用尽后挂起续跑是典型用法）
/// - `queue` 连续任务：按 `steps` 顺序逐个执行被引用任务的定义（同会话或不同会话皆可）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronJob {
    pub id: String,
    pub name: String,
    pub prompt: String,
    /// 任务类型：cron | at | queue；缺省（存量数据）按 cron / at 有无推断——见 `job_kind`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 五段 cron：分 时 日 月 周（`*` 数字 `a-b` `a,b` `c-d/n` `*/n`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// 一次性触发时间（ISO8601）；触发后自动停用
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// 预约任务：投递到的已有会话 id（空 = 沿用 session_title 新建/复用）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_session: Option<String>,
    /// 连续任务：按序执行的任务 id 列表（每步复用被引用任务的定义）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
    /// 执行组；None = 运行时激活组
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// 会话标题（复用同名会话；缺省 job-<id>）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_title: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    /// 上次运行的分钟戳（同一分钟只跑一次的去重键）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_minute: Option<String>,
    /// 结果推送订阅的通道 id 清单（空 = 不推送，维持现状：仅落会话与运行日志）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_channels: Vec<String>,
    #[serde(default)]
    pub created_at: String,
}

/// 任务类型常量（与 `CronJob.kind` 同口径，前端亦按此三值渲染）
pub const KIND_CRON: &str = "cron";
pub const KIND_AT: &str = "at";
pub const KIND_QUEUE: &str = "queue";

/// 任务类型：显式 `kind` 优先；存量数据（无 kind）按 cron / at 有无推断。
/// 连续任务必须显式声明 kind=queue（它既无 cron 也无 at 时无法靠推断得出）。
pub fn job_kind(job: &CronJob) -> &str {
    match job.kind.as_deref() {
        Some(k) if !k.is_empty() => k,
        _ => {
            if job.cron.is_some() {
                KIND_CRON
            } else if job.at.is_some() {
                KIND_AT
            } else {
                KIND_CRON
            }
        }
    }
}

fn default_true() -> bool {
    true
}

/// 定时任务的一次运行记录
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronRun {
    pub id: String,
    pub job_id: String,
    pub job_name: String,
    pub session_id: String,
    pub started_at: String,
    pub finished_at: String,
    /// done | in_progress | blocked | awaiting_decision | cancelled | timed_out | failed
    pub status: String,
    pub summary: String,
}

// ---------------------------------------------------------------- 执行审批（docs/10）

/// 视频动作代发执行器（video__act 审批批准后回调）：
/// 入参 = 审批单内 JSON 载荷（channel/videoId/text/replyTo），返回执行结果文本。
/// 网关侧注入（video 插件装配时），Core 不直接依赖平台 API。
pub type VideoActExecutor = std::sync::Arc<
    dyn Fn(String) -> futures_util::future::BoxFuture<'static, anyhow::Result<String>>
        + Send
        + Sync,
>;

/// 审批决定放行粒度（approval-ergonomics）：
/// - Once：本次执行（旧行为，缺省档）
/// - Session：本次执行 + 同命令前缀本会话后续自动放行
/// - Allowlist：本次执行 + 前缀持久写入 security.execAllowlist
///
/// 拒绝语义由 Once{approve:false} 承载（拒绝无档位可言）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalScope {
    Once { approve: bool },
    Session,
    Allowlist,
}

impl ApprovalScope {
    pub fn is_approve(&self) -> bool {
        matches!(
            self,
            ApprovalScope::Once { approve: true }
                | ApprovalScope::Session
                | ApprovalScope::Allowlist
        )
    }
}

/// 终端命令审批单：命令被闸门拦截后挂起，等待用户批准后由系统代执行
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub agent_id: String,
    pub command: String,
    /// pending | approved | denied | executed | failed
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<String>,
    /// 发起会话的外部用户（通道来源会话才有；控制台/智能体发起为空）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_user: Option<String>,
    /// member 发起的审批须管理员在控制台批准（升级语义标注）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_role: Option<String>,
    /// [meta] 提议单的结构化载荷（meta-agent：完整提议 JSON,应用时反序列化）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta_json: Option<String>,
}

// ---------------------------------------------------------------- 通道用户身份（配对绑定）

/// 配对码：控制台签发的一次性短码，外部用户在通道内 `/pair <码>` 完成绑定
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingCode {
    /// 短码本身即主键（8 位随机码）
    pub code: String,
    /// 签发备注
    #[serde(default)]
    pub note: String,
    /// 目标平台（空 = 通用）；限定后其他平台提交无效
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_platform: Option<String>,
    pub created_by: String,
    pub created_at: String,
    /// 过期时间（Unix 毫秒）
    pub expires_at_ms: u64,
    /// 预设角色：admin | member（缺省 member）；兑换时身份直接落此角色，
    /// 免除「先 member 后手动提权」两步割裂
    #[serde(default)]
    pub role: String,
}

/// 绑定的外部用户身份：通道账号 → 平台用户档案（配对码换发的长期绑定）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserIdentity {
    /// `{channel}:{externalId}`
    pub id: String,
    /// 所属通道平台（telegram/discord/slack/...）
    pub channel: String,
    /// 通道侧账号标识（chat/user id）
    pub external_id: String,
    /// 通道侧展示名
    pub display_name: String,
    /// admin | member
    pub role: String,
    pub paired_at: String,
    /// 签发配对码时的备注
    #[serde(default)]
    pub note: String,
}

// ---------------------------------------------------------------- 通道聊天流（chat flow）

/// 通道聊天流：外部 IM 的一个对话单元（群聊 / 私聊各一条流；无细分对话的
/// 平台一如视频通道整通道一条流）。一条流绑定一个活跃会话——不主动切换时
/// 固定复用同一会话，让跨轮上下文与记忆自然延续。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelFlow {
    /// 主键：`{channelId}:{chatKey}`（群号 / 私聊用户 id / 平台固定键）
    pub id: String,
    pub channel_id: String,
    /// 流内对话键（与 id 的 chatKey 同值，列表展示与按通道过滤用）
    pub chat_key: String,
    /// 流的展示名（群名 / 对端昵称；缺省用 chat_key）
    #[serde(default)]
    pub display_name: String,
    /// 是否群聊流（私聊 false；影响展示分组）
    #[serde(default)]
    pub is_group: bool,
    /// 当前绑定的会话 id（None = 尚未有会话，下次消息自动开新会话）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session: Option<String>,
    /// 最后一条消息预览（列表展示）
    #[serde(default)]
    pub last_message: String,
    pub last_active_at: String,
    pub created_at: String,
}

// ---------------------------------------------------------------- 事件触发器（文件监听 / webhook 事件源）

/// 事件触发器：匹配的事件经去抖后注入目标组会话（复用 cron 的注入通路）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventTrigger {
    pub id: String,
    /// file_watch | event_webhook
    pub kind: String,
    pub name: String,
    /// 匹配模式：file_watch = 相对工作区的 glob；event_webhook = 事件类型（* = 全部）
    pub pattern: String,
    /// 目标组；空 = 运行时激活组
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// 注入提示词模板（`{event}` 占位替换为事件摘要）
    pub prompt: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fired_at: Option<String>,
}

// ---------------------------------------------------------------- 会话轮次快照（undo / 编辑重发 / 分支基座）

/// 会话轮次快照：每轮次结束记录消息游标与检查点链，支撑历史回退类操作
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnSnapshot {
    /// 旧记录为 `{sessionId}:{turn}`；撤销后轮号可复用，新记录追加本次快照的唯一代号。
    pub id: String,
    pub session_id: String,
    /// 轮次序号（从 1 递增）
    pub turn: usize,
    /// 快照时的消息条数（消息游标：撤销即截断到该计数）
    pub message_count: usize,
    /// 本轮写类工具产生的检查点 ID（联动回滚文件变更）
    #[serde(default)]
    pub checkpoint_ids: Vec<String>,
    /// 本轮真实 token 用量（配额与台账口径）
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    /// done | failed
    pub status: String,
    pub created_at: String,
}

// ---------------------------------------------------------------- 经验优化（子个体自适应，docs/10 §5）

/// 子个体的经验改进要点：由历史教训与可靠性统计提炼，常驻注入该个体的每次派发。
/// 只调优既有个体的作业行为，不创建个体；版本化保存，可查看历史与重置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAdaptation {
    pub identifier: String,
    /// 行为要点（"- " 开头的列表文本，最多 6 条）
    pub content: String,
    pub revision: u32,
    /// 已计入提炼的教训条数（自动触发的增量阈值依据）
    pub lessons_seen: u32,
    pub updated_at: String,
    /// 生成依据的统计快照（runs/done/blocked/failed/avgConfidence）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<serde_json::Value>,
    /// 历史版本（最多保留 5 个）
    #[serde(default)]
    pub previous: Vec<AgentAdaptationVersion>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAdaptationVersion {
    pub revision: u32,
    pub content: String,
    pub updated_at: String,
}

#[cfg(test)]
mod tool_scope_tests {
    use super::*;

    #[test]
    fn 能力边界_解析与白名单裁剪() {
        let all = vec![
            ToolName::Read,
            ToolName::Terminal,
            ToolName::Browser,
            ToolName::Computer,
        ];
        assert_eq!(
            ToolScope::default(),
            ToolScope::Computer,
            "缺省完整档兼容旧行为"
        );
        assert_eq!(ToolScope::parse("chat"), Some(ToolScope::Chat));
        assert_eq!(ToolScope::parse("TOOLS"), Some(ToolScope::Tools));
        assert_eq!(ToolScope::parse("full"), Some(ToolScope::Computer));
        assert_eq!(ToolScope::parse("nope"), None);

        assert!(ToolScope::Chat.filter_allowlist(&all).is_empty());
        let tools = ToolScope::Tools.filter_allowlist(&all);
        assert!(tools.contains(&ToolName::Read));
        assert!(tools.contains(&ToolName::Browser));
        assert!(
            !tools.contains(&ToolName::Computer),
            "工具档必须剥掉电脑操控"
        );
        assert_eq!(ToolScope::Computer.filter_allowlist(&all), all);
        assert!(!ToolScope::Tools.system_note().is_empty());
        assert!(ToolScope::Computer.system_note().is_empty());
    }

    #[test]
    fn 回流状态_完成原因不会把进行中或阻塞标成完成() {
        let report = |status, blockers| SyncReport {
            source_agent: "agent".into(),
            task_node_id: "T1".into(),
            status,
            statements: vec![Statement::report("summary")],
            summary: "summary".into(),
            evidence: vec![],
            artifacts: vec![],
            risks: vec![],
            blockers,
            conflicts: None,
            next_suggestion: NextSuggestion::default(),
            confidence: 0.5,
            repaired: None,
        };
        assert_eq!(
            report(SyncStatus::Done, vec![]).completion_reason(),
            CompletionReason::Completed
        );
        assert_eq!(
            report(
                SyncStatus::Done,
                vec![BlockerItem {
                    reason: "not verified".into(),
                    unblock_condition: "run tests".into(),
                }]
            )
            .completion_reason(),
            CompletionReason::Blocked
        );
        assert_eq!(
            report(SyncStatus::InProgress, vec![]).completion_reason(),
            CompletionReason::InProgress
        );
        assert_eq!(
            report(SyncStatus::NeedArbitration, vec![]).completion_reason(),
            CompletionReason::AwaitingDecision
        );
    }
}
