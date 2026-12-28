//! tools/gateway.rs —— 自 tools.rs 按领域拆出（纯搬移，零行为变更）

use super::*;

/// Delegated tools are divided into built-ins and exact parent-visible extension names.
#[derive(Debug, Clone, Default)]
pub struct SpawnToolSelection {
    pub builtins: Vec<ToolName>,
    pub extensions: Vec<String>,
}

struct ToolInvocation {
    agent_id: String,
    session_id: String,
    allowlist: Vec<ToolName>,
}

tokio::task_local! {
    static TOOL_INVOCATION: ToolInvocation;
    // 工具卡和审计仍需一个脱敏的失败回执。保留底层错误类型交给发起本批调用的运行时，
    // 包括 programmatic 内嵌的串行调用，避免用文本标记触发终止或把费用未知回灌给模型。
    static TOOL_EXECUTION_ERROR: std::cell::RefCell<Option<anyhow::Error>>;
    /// Optional caller-owned cancellation scope for synchronous delegated work.
    /// Research fanout uses this to cancel every child with its root deadline.
    pub(crate) static SPAWN_CANCELLATION: tokio::sync::watch::Receiver<bool>;
}

pub(crate) const MAX_SPAWN_CONCURRENCY: usize = 4;

pub(super) fn ensure_mcp_image_directory(root: &Path, target: &Path) -> anyhow::Result<()> {
    let root = root.canonicalize()?;
    anyhow::ensure!(target.starts_with(&root), "MCP 图像目录越出本会话项目");
    let relative = target.strip_prefix(&root)?;
    let mut current = root.clone();
    for component in relative.components() {
        let std::path::Component::Normal(part) = component else {
            anyhow::bail!("MCP 图像目录包含不安全路径组件");
        };
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => anyhow::ensure!(
                metadata.file_type().is_dir(),
                "MCP 图像目录不能经过符号链接或非目录"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
                anyhow::ensure!(
                    std::fs::symlink_metadata(&current)?.file_type().is_dir(),
                    "MCP 图像目录不能经过符号链接或非目录"
                );
            }
            Err(error) => return Err(error.into()),
        }
        let canonical = current.canonicalize()?;
        anyhow::ensure!(
            canonical.starts_with(&root),
            "MCP 图像目录解析后越出本会话项目"
        );
    }
    Ok(())
}

/// 子智能体派生执行器闭包：(主个体 id, 独立子执行会话 id, 任务描述, 有效工具选择) → 执行产出。
/// 调用方负责创建并持久化委派关系及收束 trace；执行器不得复用父会话或合成共享键。
pub type SpawnExec = Arc<
    dyn Fn(
            &str,
            &str,
            &str,
            SpawnToolSelection,
        ) -> futures_util::future::BoxFuture<'static, anyhow::Result<String>>
        + Send
        + Sync,
>;

/// Result-aware spawn executor used by the runtime; legacy test/plugin
/// executors remain source-compatible and are treated as completed text.
pub type SpawnOutcomeExec = Arc<
    dyn Fn(
            &str,
            &str,
            &str,
            SpawnToolSelection,
        ) -> futures_util::future::BoxFuture<
            'static,
            anyhow::Result<crate::runtime::SpawnExecutionOutput>,
        > + Send
        + Sync,
>;

pub(crate) struct DelegatedToolGuard {
    policies: Arc<
        parking_lot::RwLock<std::collections::HashMap<String, std::collections::HashSet<String>>>,
    >,
    session_id: String,
}

pub(crate) struct ChildBudgetGuard {
    roots: Arc<parking_lot::RwLock<std::collections::HashMap<String, ChildBudgetBinding>>>,
    session_id: String,
}

#[derive(Clone)]
struct ChildBudgetBinding {
    session: String,
    execution: Option<String>,
    sources: Vec<crate::types::LearningSourceScope>,
}

impl Drop for ChildBudgetGuard {
    fn drop(&mut self) {
        self.roots.write().remove(&self.session_id);
    }
}

impl Drop for DelegatedToolGuard {
    fn drop(&mut self) {
        self.policies.write().remove(&self.session_id);
    }
}

/// 插件凭据解析闭包：(插件 id, 键) → 真值（None = 未配置）
pub type PluginCredResolver = Box<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;

/// Cancel pending approvals through Core's per-approval serialization lock.
pub(crate) type PendingApprovalCanceller = Arc<dyn Fn(&str) -> usize + Send + Sync>;

pub(crate) struct PluginCommandTarget<'a> {
    pub manager: &'a crate::plugin::PluginManager,
    pub plugin: &'a str,
    pub version: u16,
    pub credentials: Option<&'a std::collections::BTreeMap<String, String>>,
}

impl PluginCommandTarget<'_> {
    fn redact_result(&self, text: &str) -> String {
        // 插件响应可能回显请求中的真实凭据；替换配置值后才做通用脱敏和持久化。
        let mut secrets: Vec<_> = self
            .credentials
            .into_iter()
            .flat_map(|values| values.values())
            .map(String::as_str)
            .filter(|secret| !secret.is_empty())
            .collect();
        secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
        crate::tools::redact_str(
            &secrets
                .into_iter()
                .fold(text.to_owned(), |text, secret| text.replace(secret, "***")),
        )
    }
}

// 大小差告警：Declarative(CustomTool) 显著大于其余两支（均 Arc 单字）。
// 按项目对 remote.rs 同款告警的既有处理保留原布局（热路径未装箱，避免逐次分配）。
#[allow(clippy::large_enum_variant)]
enum PluginCommandBinding {
    Declarative(crate::config::CustomTool),
    Process(Arc<dyn crate::plugin::ToolProvider>),
    Builtin(DynamicToolExec),
}

/// Unknown extension effects are not safe to run while a session is in plan
/// mode. Only explicitly read-only gateway-owned handlers are allowed;
/// external MCP tools and arbitrary plugin handlers wait for approval.
fn extension_effect_allowed_in_plan(name: &str, args: &serde_json::Value) -> bool {
    match name {
        "plan__mode" => true,
        "task__queue" => args.get("op").and_then(|v| v.as_str()) == Some("list"),
        "video__summary" | "video__subtitle" | "video__danmaku" | "video__comments"
        | "video__uploader" | "video__related" | "video__search" | "video__shots" => true,
        name if name.ends_with(":__resource__") || name.ends_with(":__prompt__") => true,
        _ => false,
    }
}

/// 跨会话投递执行器：(目标会话 id, 文本, 来源标记, 是否等待本轮完成) → 结果说明。
/// Core 装配后回接（闭包持 Weak 引用，避免与 orchestrator 成环）。
pub type SessionSendExec = Arc<
    dyn Fn(
            String,
            String,
            String,
            bool,
        ) -> futures_util::future::BoxFuture<'static, anyhow::Result<String>>
        + Send
        + Sync,
>;

/// 会话授权查询闭包（approval-ergonomics）：(会话 id, 命令全文) → 是否命中会话授权
pub type SessionGrantProbe = std::sync::Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// 语音合成执行器（speech_reply 工具）：文本 → mp3 字节。
/// Core 装配后回接 orchestrator speak_audio（能力槽位链）。
pub type SpeechSynth = Arc<
    dyn Fn(String) -> futures_util::future::BoxFuture<'static, anyhow::Result<Vec<u8>>>
        + Send
        + Sync,
>;

/// 图像生成执行器（image_gen 工具）：(prompt, size) → 图片字节。
/// Core 装配后回接 orchestrator image_gen_bytes（能力槽位链）。
pub type ImageGen = Arc<
    dyn Fn(String, String) -> futures_util::future::BoxFuture<'static, anyhow::Result<Vec<u8>>>
        + Send
        + Sync,
>;

/// 会话工具调用计数器（agent-budget-audit 三值预算）
#[derive(Debug, Default, Clone)]
pub struct ToolCallCounter {
    /// 本轮调用数（chat_execute 进入时清零）
    pub turn: usize,
    /// 会话累计（进程生命周期）
    pub session_total: usize,
    /// 时间窗内的调用时刻戳（毫秒；滑动窗口裁剪）
    pub window_stamps: std::collections::VecDeque<u64>,
}

/// Temporarily applies an explicitly authorized session tool scope while a
/// queue batch runs, then restores the prior host scope on every exit path.
pub struct SessionToolScopeGuard {
    gateway: Arc<ToolGateway>,
    root_session: String,
    previous: Option<crate::types::ToolScope>,
}

impl Drop for SessionToolScopeGuard {
    fn drop(&mut self) {
        let mut scopes = self.gateway.session_scopes.write();
        if let Some(previous) = self.previous {
            scopes.insert(self.root_session.clone(), previous);
        } else {
            scopes.remove(&self.root_session);
        }
    }
}

impl ToolCallCounter {
    /// 裁剪时间窗外旧戳并返回窗内计数
    fn window_count(&mut self, now_ms: u64, window_secs: u64) -> usize {
        if window_secs == 0 {
            return 0;
        }
        let horizon = now_ms.saturating_sub(window_secs * 1000);
        while let Some(&t) = self.window_stamps.front() {
            if t < horizon {
                self.window_stamps.pop_front();
            } else {
                break;
            }
        }
        self.window_stamps.len()
    }
}

/// capability 档位预算表（agent-budget-audit）：chat < tools < computer。
/// config 的 ToolCallBudget 是 computer 档全量值；低档位按比例收严：
/// chat 取 1/4（对话优先,工具只做轻量补充）、tools 取 1/2。
/// 正数限额缩放后至少保留 1；只有显式 0 才表示该项关闭，避免小预算被缩成
/// 0 后反而被当成不限。
pub fn scope_budget(
    full: &crate::config::ToolCallBudget,
    scope: crate::types::ToolScope,
) -> crate::config::ToolCallBudget {
    let scaled = |value: usize, divisor: usize| {
        if value == 0 {
            0
        } else {
            (value / divisor).max(1)
        }
    };
    let (t, s, w) = match scope {
        crate::types::ToolScope::Chat => (
            scaled(full.per_turn, 4),
            scaled(full.per_session, 4),
            scaled(full.per_window, 4),
        ),
        crate::types::ToolScope::Tools => (
            scaled(full.per_turn, 2),
            scaled(full.per_session, 2),
            scaled(full.per_window, 2),
        ),
        crate::types::ToolScope::Computer => (full.per_turn, full.per_session, full.per_window),
    };
    crate::config::ToolCallBudget {
        per_turn: t,
        per_session: s,
        per_window: w,
        window_secs: full.window_secs,
    }
}

pub struct ToolGateway {
    context_policy_retired: std::sync::atomic::AtomicBool,
    pub(crate) model_router:
        parking_lot::RwLock<std::sync::Weak<crate::orchestrator::Orchestrator>>,
    /// 独立材料外发/硬费用预算owner；未装配时不执行图模型调用。
    pub(crate) memory_graph_egress:
        parking_lot::RwLock<Option<Arc<dyn crate::memory::graph::GraphExtractionEgressOwner>>>,
    pub(crate) workspace_root: PathBuf,
    pub(crate) store: Arc<Store>,
    pub(crate) registry: Arc<LocalRegistry>,
    pub(crate) events: tokio::sync::broadcast::Sender<CoreEvent>,
    pub(crate) security: SecurityConfig,
    /// 联网搜索后端（未配置 = web_search 不下发，避免「承诺不存在的能力」）
    pub(crate) search: SearchConfig,
    /// 沙箱执行策略（环境净化 / bwrap / strict 闸门）
    pub(crate) sandbox: SandboxConfig,
    /// 生命周期钩子（pre/post tool、run 收束）
    pub(crate) hooks: crate::config::HooksConfig,
    /// 定时任务存储（schedule 工具：AI 自主排程）
    pub(crate) cron: Option<Arc<crate::cron::CronStore>>,
    /// cron 调度时区（automation.timezone；空 = UTC）
    pub(crate) cron_timezone: String,
    /// 子智能体派生执行器（spawn 工具；未注入 = spawn 返回未装配错误）。
    /// RwLock 槽：Core 装配后回接（tools 已 Arc 共享给 runtime，无法再拿可变引用）
    pub(crate) spawn_executor: parking_lot::RwLock<Option<SpawnExec>>,
    pub(crate) spawn_outcome_executor: parking_lot::RwLock<Option<SpawnOutcomeExec>>,
    /// 跨会话投递执行器（sessions 工具 op=send；未注入 = 返回未装配说明）
    pub(crate) session_send_executor: parking_lot::RwLock<Option<SessionSendExec>>,
    /// 会话授权查询（approval-ergonomics）：Core 装配后回接——gate_command
    /// 落审批单前先查会话授权表，命中直通。槽位语义同 spawn_executor。
    pub(crate) session_grant_probe: parking_lot::RwLock<Option<SessionGrantProbe>>,
    /// 上下文压缩执行器（context_compact 工具，实验性；未注入 = 工具返回未装配说明）。
    /// 槽位语义同 spawn_executor：Core 装配后回接 (provider, model)。
    pub(crate) compactor: parking_lot::RwLock<Option<(Arc<dyn LlmProvider>, String)>>,
    /// 深度研究 LLM 通道（research_report 计划与聚合两阶段；未注入 = 工具返回未装配说明）。
    /// 槽位语义同 compactor：Core 装配后回接 (provider, model)。
    pub(crate) research_llm: parking_lot::RwLock<Option<(Arc<dyn LlmProvider>, String)>>,
    /// 语音合成执行器（speech_reply 工具，assistant-parity T2）：文本 → mp3 字节。
    /// 槽位语义同 spawn_executor：Core 装配后回接 orchestrator speak_audio
    /// （能力槽位链：组覆盖 → 全局 speech 模型 → tts-1 兜底）。
    pub(crate) speech_synth: parking_lot::RwLock<Option<SpeechSynth>>,
    pub(crate) device_service: parking_lot::RwLock<Option<Arc<crate::device::DeviceService>>>,
    /// 图像生成执行器（image_gen 工具；未装配时工具不下发、不执行）
    pub(crate) image_gen: parking_lot::RwLock<Option<ImageGen>>,
    /// 图表渲染端点（render_chart 工具；空串 = 关闭不下发）。
    /// RwLock 而非字段直存：config 热更新（apply_config）可改端点
    pub(crate) chart_endpoint: parking_lot::RwLock<String>,
    /// spawn 并发闸（实例级信号量；ToolGateway 装配时按上限创建）
    pub(crate) spawn_semaphore: Arc<tokio::sync::Semaphore>,
    /// spawn 子任务超时（秒；默认 300）
    pub(crate) spawn_timeout_secs: u64,
    pub(crate) background_limits: super::BackgroundLimits,
    pub(crate) background_accepting: Arc<std::sync::atomic::AtomicBool>,
    /// 后台 spawn 子任务注册表（spec: subagent-spawn 异步并行）：
    /// background=true 派生后立即返回，终态暂存供 op=status/list 回收
    pub(crate) spawns_bg: Arc<parking_lot::Mutex<std::collections::HashMap<String, SpawnBgTask>>>,
    pending_approval_canceller: parking_lot::RwLock<Option<PendingApprovalCanceller>>,
    /// Exact per-child tool surface, checked both when schemas are built and when tools execute.
    delegated_tool_policies: Arc<
        parking_lot::RwLock<std::collections::HashMap<String, std::collections::HashSet<String>>>,
    >,
    /// Maps child evidence sessions to the root session whose tool budget they consume.
    /// Child chat loops must not create a fresh budget merely because they have a new
    /// evidence/session id.
    budget_roots: Arc<parking_lot::RwLock<std::collections::HashMap<String, ChildBudgetBinding>>>,
    /// 浏览器配置与按任务会话隔离的进程/profile 管理器
    pub(crate) browser_cfg: crate::config::BrowserConfig,
    pub(crate) browser: Arc<crate::browser::BrowserSessions>,
    /// Computer Use 配置与机械执行器（懒初始化；串行化访问）
    pub(crate) computer_cfg: crate::config::ComputerUseConfig,
    pub(crate) computer: Arc<tokio::sync::Mutex<Option<crate::computer::ComputerSession>>>,
    /// 测试/工作台可注入的机械动作替身；生产为空时调用真实 ComputerSession。
    pub(crate) computer_executor: parking_lot::RwLock<Option<crate::tools::ComputerActionExecutor>>,
    /// MCP 服务器池（第三方工具：mcp:server:tool 全名空间）
    pub(crate) mcp: Arc<crate::mcp::McpRegistry>,
    /// 声明式自定义工具（配置驱动，免写 MCP 服务器；按 agents 可见性放行）
    pub(crate) custom: Vec<crate::config::CustomTool>,
    /// 插件凭据解析面（T1 声明式工具 `${credentials.<key>}` 变量；Core 装配后回接——
    /// ToolGateway 构建期 config 尚未定稿，运行期经此闭包查 `plugins.credentials.<id>`）
    pub(crate) plugin_credentials: parking_lot::RwLock<Option<PluginCredResolver>>,
    /// 插件声明式工具（T1 清单内联 HTTP 工具，命名空间 `<plugin>__<tool>`；
    /// 与 custom 共用执行链——run_custom 全套（http/shell、审计、钩子、落盘））
    pub(crate) plugin_tools: parking_lot::RwLock<Vec<crate::config::CustomTool>>,
    /// 进程插件运行时工具面（T2：握手后发现，无法静态声明）。
    /// key = 插件 id；specs/执行转发到 provider（supervisor 持进程句柄）。
    /// 注册时机：spawn_process_plugin 拉起成功后（Core 回接）。
    pub(crate) plugin_runtime_tools: parking_lot::RwLock<
        std::collections::BTreeMap<String, std::sync::Arc<dyn crate::plugin::ToolProvider>>,
    >,
    /// 动态工具执行器（T3 内置插件用：命名空间工具注册 schema + 自定义 async 执行面）。
    /// key = 工具全名；执行优先级：动态表 > plugin_tools/custom（可覆盖声明式同名）。
    pub(crate) dynamic_tools: parking_lot::RwLock<
        std::collections::BTreeMap<String, (crate::config::CustomTool, DynamicToolExec)>,
    >,
    /// 会话级工具注入（视频观看会话等「按会话来源收窄」的插件工具）：
    /// key = session_id；schema 下发与执行都只对本会话生效，普通会话不可见。
    pub(crate) session_scoped_tools: parking_lot::RwLock<
        std::collections::HashMap<String, Vec<(crate::config::CustomTool, DynamicToolExec)>>,
    >,
    /// 会话级步数预算覆盖（自动任务「防失控」面；None = 走三级默认解析）
    pub(crate) session_step_budgets: parking_lot::RwLock<std::collections::HashMap<String, usize>>,
    /// 工具调用预算计数（agent-budget-audit）：会话 → 计数器。
    /// 三值口径：单轮（chat_execute 进入时清零）/ 会话累计 / 时间窗（滑动）。
    /// 内存态：进程重启清零（防失控是运行时关注,不是持久治理）。
    pub(crate) tool_call_counters:
        parking_lot::Mutex<std::collections::HashMap<String, ToolCallCounter>>,
    /// 会话作用域快照（agent-budget-audit 预算档位判定）：通道会话由
    /// ChannelRun::begin 写入 capability 档位;缺省 Computer（控制台全量）。
    pub(crate) session_scopes:
        parking_lot::RwLock<std::collections::HashMap<String, crate::types::ToolScope>>,
    /// 记忆库（memory_read/write/link 三工具的受控入口；组隔离在工具层强制）
    pub(crate) memory: Option<Arc<crate::memory::MemoryStore>>,
    /// 知识库（knowledge_write/read 两工具的受控入口）。与记忆不同：全局共享
    /// 不分区，恒下发（不受记忆模式/分区排除影响）；None = 未装配，两工具
    /// 执行返回明确错误（Core 装配后必有值）
    pub(crate) knowledge: Option<Arc<crate::knowledge::KnowledgeStore>>,
    /// 深层记忆开关（config.memory.enabled）。false = 文件记忆模式：
    /// memory_read 改读 memory.md（与规划注入同源），memory_write/link 拒绝并引导。
    /// 为什么写工具要拒绝而非照写数据库：文件记忆模式下规划面只注入 memory.md，
    /// 写进数据库的知识永远不会被召回（写入黑洞）——静默成功比失败更伤。
    pub(crate) memory_deep: bool,
    /// memory.md 路径（文件记忆模式的读取源；与 orchestrator 注入用同一路径与同一 8000 字符上限）
    pub(crate) memory_md_path: Option<PathBuf>,
}

impl ToolGateway {
    /// Effective built-in permissions for the current invocation. Prefer the
    /// exact channel/delegation-scoped allowlist carried by the runtime; direct
    /// diagnostic callers fall back to the same compiled agent policy.
    pub(crate) fn effective_builtin_allowlist(
        &self,
        agent_id: &str,
        session_id: &str,
    ) -> Vec<ToolName> {
        let invocation = TOOL_INVOCATION
            .try_with(|invocation| {
                (invocation.agent_id == agent_id && invocation.session_id == session_id)
                    .then(|| invocation.allowlist.clone())
            })
            .ok()
            .flatten();
        let allowlist = invocation.unwrap_or_else(|| {
            self.registry
                .get(agent_id)
                .map(|def| {
                    Self::runtime_allowlist(&def, self.registry.active_group_meta().as_ref())
                })
                .unwrap_or_default()
        });
        let mut allowlist = self
            .session_scope_of(session_id)
            .filter_allowlist(&allowlist);
        if let Some(delegated) = self.delegated_tool_names(session_id) {
            allowlist.retain(|tool| delegated.contains(tool.key()));
        }
        allowlist
    }

    pub(crate) fn effective_tool_names(
        &self,
        agent_id: &str,
        session_id: &str,
    ) -> std::collections::HashSet<String> {
        let mut names = self
            .effective_builtin_allowlist(agent_id, session_id)
            .into_iter()
            .map(|tool| tool.key().to_string())
            .collect::<std::collections::HashSet<_>>();
        if self.session_scope_of(session_id).allows_tools() {
            names.extend(
                self.custom_specs_for(agent_id)
                    .into_iter()
                    .chain(self.mcp().tool_snapshot_for(agent_id))
                    .chain(self.session_tool_specs(session_id))
                    .chain(self.device_tool_specs(
                        agent_id,
                        session_id,
                        &self.effective_builtin_allowlist(agent_id, session_id),
                    ))
                    .map(|spec| spec.name),
            );
        }
        if let Some(delegated) = self.delegated_tool_names(session_id) {
            names.retain(|name| delegated.contains(name));
        }
        names
    }

    /// Trusted caller surface for gateway-owned dynamic handlers. An absent
    /// invocation or an empty allowlist never grants builtin capabilities.
    pub fn invocation_allowlist(&self, agent_id: &str, session_id: &str) -> Option<Vec<ToolName>> {
        TOOL_INVOCATION
            .try_with(|invocation| {
                (invocation.agent_id == agent_id && invocation.session_id == session_id).then(
                    || {
                        self.session_scope_of(session_id)
                            .filter_allowlist(&invocation.allowlist)
                    },
                )
            })
            .ok()
            .flatten()
    }

    pub(crate) fn set_pending_approval_canceller(&self, canceller: PendingApprovalCanceller) {
        *self.pending_approval_canceller.write() = Some(canceller);
    }

    pub(crate) fn cancel_pending_approvals_for_session(&self, session_id: &str) -> usize {
        self.pending_approval_canceller
            .read()
            .as_ref()
            .map(|cancel| cancel(session_id))
            .unwrap_or(0)
    }

    pub(crate) fn pending_approval_canceller(&self) -> Option<PendingApprovalCanceller> {
        self.pending_approval_canceller.read().clone()
    }

    pub(crate) fn workspace_for_session(&self, session_id: &str) -> PathBuf {
        if let Some(root) = crate::workspace::current() {
            return root;
        }
        if let Some(root) = self
            .store
            .get_session(session_id)
            .ok()
            .flatten()
            .and_then(|session| session.workspace)
            .and_then(|raw| crate::workspace::pinned(&raw).ok())
        {
            return root;
        }
        self.effective_root()
    }

    /// 同 `workspace_for_session`，但 effective_root 回落也返回 None——
    /// 分层上下文发现需要「无项目作用域」与「默认根」可区分（默认根不是
    /// 用户批准的项目，不该按项目层读它的 AGENTS.md）。
    /// 会话级上下文来源禁用清单（capability-parity 6.3）：透传 store。
    pub(crate) fn disabled_context_sources(&self, session_id: &str) -> Vec<String> {
        self.store.disabled_context_sources(session_id)
    }

    /// 某类非文件来源（memory / retrieval / skills）在本会话是否被用户禁用。
    /// 每个注入点都必须过这道闸——否则 disable 只是翻了个标志位、回复「下轮生效」
    /// 却什么都没变。key 与 `Core::context_source_set` 同口径。
    pub(crate) fn context_source_disabled(
        &self,
        session_id: &str,
        kind: crate::context_files::SourceKind,
    ) -> bool {
        self.disabled_context_sources(session_id)
            .iter()
            .any(|k| k == kind.key())
    }

    pub(crate) fn workspace_for_session_opt(&self, session_id: &str) -> Option<PathBuf> {
        if let Some(root) = crate::workspace::current() {
            return Some(root);
        }
        self.store
            .get_session(session_id)
            .ok()
            .flatten()
            .and_then(|session| session.workspace)
            .and_then(|raw| crate::workspace::pinned(&raw).ok())
    }
    pub fn new(
        workspace_root: impl AsRef<Path>,
        store: Arc<Store>,
        registry: Arc<LocalRegistry>,
        events: tokio::sync::broadcast::Sender<CoreEvent>,
        security: SecurityConfig,
    ) -> Self {
        let background_accepting = super::terminal_jobs::background_admission(&store);
        if let Err(error) = super::terminal_jobs::recover_records(&store) {
            background_accepting.store(false, std::sync::atomic::Ordering::Release);
            eprintln!("[terminal] 无法安全恢复后台任务元数据，已关闭后台命令准入: {error}");
        }
        let gateway = ToolGateway {
            workspace_root: workspace_root.as_ref().to_path_buf(),
            store,
            registry,
            events,
            security,
            search: SearchConfig::default(),
            sandbox: SandboxConfig::default(),
            hooks: crate::config::HooksConfig::default(),
            cron: None,
            cron_timezone: String::new(),
            spawn_executor: parking_lot::RwLock::new(None),
            spawn_outcome_executor: parking_lot::RwLock::new(None),
            session_send_executor: parking_lot::RwLock::new(None),
            session_grant_probe: parking_lot::RwLock::new(None),
            model_router: parking_lot::RwLock::new(std::sync::Weak::new()),
            context_policy_retired: std::sync::atomic::AtomicBool::new(false),
            memory_graph_egress: parking_lot::RwLock::new(None),
            compactor: parking_lot::RwLock::new(None),
            research_llm: parking_lot::RwLock::new(None),
            speech_synth: parking_lot::RwLock::new(None),
            device_service: parking_lot::RwLock::new(None),
            image_gen: parking_lot::RwLock::new(None),
            chart_endpoint: parking_lot::RwLock::new(String::new()),
            spawn_semaphore: Arc::new(tokio::sync::Semaphore::new(MAX_SPAWN_CONCURRENCY)),
            spawn_timeout_secs: 300,
            background_limits: super::BackgroundLimits::default(),
            background_accepting,
            spawns_bg: Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            pending_approval_canceller: parking_lot::RwLock::new(None),
            delegated_tool_policies: Arc::new(parking_lot::RwLock::new(
                std::collections::HashMap::new(),
            )),
            budget_roots: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
            browser_cfg: crate::config::BrowserConfig::default(),
            browser: Arc::new(crate::browser::BrowserSessions::new()),
            computer_cfg: crate::config::ComputerUseConfig::default(),
            computer: Arc::new(tokio::sync::Mutex::new(None)),
            computer_executor: parking_lot::RwLock::new(None),
            mcp: crate::mcp::McpRegistry::shared(),
            custom: Vec::new(),
            plugin_credentials: parking_lot::RwLock::new(None),
            plugin_tools: parking_lot::RwLock::new(Vec::new()),
            plugin_runtime_tools: parking_lot::RwLock::new(std::collections::BTreeMap::new()),
            dynamic_tools: parking_lot::RwLock::new(std::collections::BTreeMap::new()),
            session_scoped_tools: parking_lot::RwLock::new(std::collections::HashMap::new()),
            session_step_budgets: parking_lot::RwLock::new(std::collections::HashMap::new()),
            tool_call_counters: parking_lot::Mutex::new(std::collections::HashMap::new()),
            session_scopes: parking_lot::RwLock::new(std::collections::HashMap::new()),
            memory: None,
            knowledge: None,
            // 默认深层记忆开启 = 历史行为（未接线 memory 模式的调用方零感知）
            memory_deep: true,
            memory_md_path: None,
        };
        gateway.mcp.set_process_policy(
            &gateway.effective_root(),
            &gateway.security,
            &gateway.sandbox,
        );
        gateway
    }

    /// 注入记忆库（memory_read/write/link 三工具；未注入时三工具执行返回明确错误）
    pub fn with_memory(mut self, memory: Arc<crate::memory::MemoryStore>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// 注入知识库（knowledge_write/read 两工具；未注入时两工具执行返回明确错误）。
    /// 知识全局共享不分区——不需要记忆那类模式开关，装配即全量语义。
    pub fn with_knowledge(mut self, knowledge: Arc<crate::knowledge::KnowledgeStore>) -> Self {
        self.knowledge = Some(knowledge);
        self
    }

    /// 注入子智能体派生执行器（spawn 工具）：Core 装配后回接 AgentRuntime。
    /// 闭包签名：(主个体 id, 子会话 id, 任务描述, 已求交的内建与扩展工具面) → 执行产出。
    /// 并发/超时控制由网关层实现（spec: subagent-spawn）。
    pub fn set_spawn_executor(&self, exec: SpawnExec) {
        *self.spawn_executor.write() = Some(exec);
    }

    pub fn set_spawn_outcome_executor(&self, exec: SpawnOutcomeExec) {
        *self.spawn_outcome_executor.write() = Some(exec);
    }

    pub(crate) fn install_delegated_tool_policy(
        &self,
        session_id: &str,
        selection: &SpawnToolSelection,
    ) -> DelegatedToolGuard {
        let allowed = selection
            .builtins
            .iter()
            .map(|tool| tool.key().to_string())
            .chain(selection.extensions.iter().cloned())
            .collect();
        self.delegated_tool_policies
            .write()
            .insert(session_id.to_string(), allowed);
        DelegatedToolGuard {
            policies: self.delegated_tool_policies.clone(),
            session_id: session_id.to_string(),
        }
    }

    pub(crate) fn delegated_tool_names(
        &self,
        session_id: &str,
    ) -> Option<std::collections::HashSet<String>> {
        self.delegated_tool_policies.read().get(session_id).cloned()
    }

    pub(crate) fn delegated_tool_allowed(&self, session_id: &str, name: &str) -> bool {
        self.delegated_tool_policies
            .read()
            .get(session_id)
            .is_none_or(|allowed| allowed.contains(name))
    }

    pub(crate) fn filter_delegated_tool_specs(
        &self,
        session_id: &str,
        specs: &mut Vec<crate::provider::ToolSpec>,
    ) {
        if let Some(allowed) = self.delegated_tool_names(session_id) {
            specs.retain(|spec| allowed.contains(&spec.name));
        }
    }

    /// 注入跨会话投递执行器（sessions 工具 op=send）：Core 装配后回接。
    pub fn set_session_send_executor(&self, exec: SessionSendExec) {
        *self.session_send_executor.write() = Some(exec);
    }

    /// 注入会话授权查询（approval-ergonomics）：Core 装配后回接。
    /// 闭包签名：(会话 id, 命令全文) → 是否命中会话授权（前缀口径见 command_head）。
    pub fn set_session_grant_probe(&self, f: SessionGrantProbe) {
        *self.session_grant_probe.write() = Some(f);
    }

    /// 注入上下文压缩执行器（context_compact 工具，实验性开关开启时由 Core 装配后回接）
    pub fn set_compactor(&self, provider: Arc<dyn LlmProvider>, model: String) {
        *self.compactor.write() = Some((provider, model));
    }

    pub fn set_model_router(&self, router: std::sync::Weak<crate::orchestrator::Orchestrator>) {
        *self.model_router.write() = router;
    }

    pub(crate) fn validate_context_request(
        &self,
        request: &crate::context_pruning::request::ProjectedRequest,
    ) -> anyhow::Result<()> {
        self.validate_context_policy_current()?;
        crate::context_pruning::request::validate(&self.store, request)
    }
    pub(crate) fn validate_instruction_request(
        &self,
        request: &crate::instruction_memory::service::ProtectedRequest,
    ) -> anyhow::Result<()> {
        self.validate_context_policy_current()?;
        crate::instruction_memory::service::validate_request(&self.store, request)
    }

    pub(crate) fn context_experiments(&self) -> Option<crate::config::ExperimentsConfig> {
        if self
            .context_policy_retired
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        self.model_router
            .read()
            .upgrade()
            .map(|router| router.context_experiments())
    }
    pub(crate) fn retire_context_policy(&self) {
        self.context_policy_retired
            .store(true, std::sync::atomic::Ordering::Release);
    }
    pub(crate) fn validate_context_policy_current(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self
                .context_policy_retired
                .load(std::sync::atomic::Ordering::Acquire),
            "上下文策略或相关配置已更新；旧执行在发送检查点受阻，请显式继续，不回退旧全量压缩"
        );
        Ok(())
    }

    pub(crate) async fn pruning_execution_history(
        &self,
        agent: &str,
        session: &str,
    ) -> anyhow::Result<Vec<crate::provider::ChatMessage>> {
        let router = self
            .model_router
            .read()
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("片段历史路由未装配"))?;
        router.pruning_execution_history(agent, session).await
    }

    pub(crate) async fn agent_aux_model(
        &self,
        purpose: crate::model_routing::ModelPurpose,
        task: &str,
        fallback: Option<(Arc<dyn LlmProvider>, String)>,
    ) -> anyhow::Result<(Arc<dyn LlmProvider>, String)> {
        let router = self.model_router.read().upgrade();
        match router {
            Some(router) => router.caller_model(purpose, task).await,
            None => fallback.ok_or_else(|| anyhow::anyhow!("模型路由未装配")),
        }
    }

    /// 用量证据保留实际档案，不能把两个档案下的同名模型合并。
    pub(crate) async fn agent_aux_model_full(
        &self,
        purpose: crate::model_routing::ModelPurpose,
        task: &str,
        fallback: Option<(Arc<dyn LlmProvider>, String)>,
    ) -> anyhow::Result<(String, Arc<dyn LlmProvider>, String)> {
        let router = self.model_router.read().upgrade();
        match router {
            Some(router) => router.caller_model_full(purpose, task).await,
            None => fallback
                .map(|(provider, model)| (String::new(), provider, model))
                .ok_or_else(|| anyhow::anyhow!("模型路由未装配")),
        }
    }

    pub(crate) fn agent_purpose_ready(
        &self,
        def: &AgentDefinition,
        purpose: crate::model_routing::ModelPurpose,
        fallback: bool,
    ) -> bool {
        self.model_router
            .read()
            .upgrade()
            .map(|r| r.purpose_ready(def, purpose))
            .unwrap_or(fallback)
    }

    /// 注入深度研究 LLM 通道（research_report 计划与聚合两阶段）
    pub fn set_research_llm(&self, provider: Arc<dyn LlmProvider>, model: String) {
        *self.research_llm.write() = Some((provider, model));
    }

    /// 注入语音合成执行器（speech_reply 工具）：Core 装配后回接。
    pub fn set_speech_synth(&self, synth: SpeechSynth) {
        *self.speech_synth.write() = Some(synth);
    }

    /// 注入图像生成执行器（image_gen 工具）：Core 装配后回接。
    pub fn set_image_gen(&self, gen: ImageGen) {
        *self.image_gen.write() = Some(gen);
    }

    /// 图像生成是否装配（决定 image_gen 是否下发：能力未回接不承诺）
    pub fn image_gen_ready(&self) -> bool {
        if let Some(router) = self.model_router.read().upgrade() {
            return router.image_gen_ready();
        }
        self.image_gen.read().is_some()
    }

    /// 注入图表渲染端点（render_chart 工具；Core 装配与配置热更新时设置）。
    /// 空串 = 关闭（工具不下发）
    pub fn set_chart_endpoint(&self, endpoint: &str) {
        *self.chart_endpoint.write() = endpoint.trim().to_string();
    }

    /// 图表渲染是否启用（决定 render_chart 是否下发）
    pub fn chart_ready(&self) -> bool {
        !self.chart_endpoint.read().is_empty()
    }

    /// 注入记忆模式（config.memory.enabled + memory_md_path）。
    /// `deep=false` 进入文件记忆模式：三工具口径与规划注入对齐（read 读 md、write/link 拒绝并引导）。
    pub fn with_memory_mode(mut self, deep: bool, md_path: PathBuf) -> Self {
        self.memory_deep = deep;
        self.memory_md_path = Some(md_path);
        self
    }

    /// 深层记忆是否开启（工具 schema 下发口径用）
    pub fn memory_deep(&self) -> bool {
        self.memory_deep
    }

    /// 注入联网搜索后端配置（未配置时 web_search 不下发给模型）
    pub fn with_search(mut self, search: SearchConfig) -> Self {
        self.search = search;
        self
    }

    /// 注入声明式自定义工具（配置驱动）
    pub fn with_custom_tools(mut self, tools: Vec<crate::config::CustomTool>) -> Self {
        self.custom = tools;
        self
    }

    /// 追加插件声明式工具（T1 零代码形态：构建期注入用；Core 回接走 append_plugin_tools）
    pub fn with_plugin_tools(self, tools: Vec<crate::config::CustomTool>) -> Self {
        self.append_plugin_tools(tools);
        self
    }

    /// 就地追加插件工具（Core 装配后回接用：ToolGateway 已包在 Arc 里不可再构建）。
    /// 重复调用幂等（同名先注册者胜，custom 与本表都算已注册）。
    pub fn append_plugin_tools(&self, tools: Vec<crate::config::CustomTool>) {
        let mut guard = self.plugin_tools.write();
        for t in tools {
            if guard.iter().any(|c| c.name == t.name) {
                continue; // 先注册者胜
            }
            if self.custom.iter().any(|c| c.name == t.name) {
                continue; // 与 config CustomTool 冲突：config 优先
            }
            guard.push(t);
        }
    }

    /// 注册进程插件运行时工具面（T2：拉起握手成功后由 spawn_process_plugin 回接）。
    /// 幂等：同 id 重复注册覆盖（重启场景新 supervisor 顶旧）。
    pub fn register_plugin_runtime_tools(
        &self,
        plugin_id: &str,
        provider: std::sync::Arc<dyn crate::plugin::ToolProvider>,
    ) {
        self.plugin_runtime_tools
            .write()
            .insert(plugin_id.to_string(), provider);
    }

    /// 摘除进程插件运行时工具面（禁用/卸载用）
    pub fn unregister_plugin_runtime_tools(&self, plugin_id: &str) {
        self.plugin_runtime_tools.write().remove(plugin_id);
    }

    /// 当前注册的全部插件工具（诊断/管理端点用）
    pub fn plugin_tools(&self) -> Vec<crate::config::CustomTool> {
        self.plugin_tools.read().clone()
    }

    pub(crate) fn plugin_command_status(
        &self,
        agent_id: &str,
        name: &str,
        target: &PluginCommandTarget<'_>,
    ) -> crate::command::CapabilityStatus {
        self.plugin_command_binding(agent_id, name, target)
            .err()
            .unwrap_or(crate::command::CapabilityStatus::Available)
    }

    fn plugin_command_binding(
        &self,
        agent_id: &str,
        name: &str,
        target: &PluginCommandTarget<'_>,
    ) -> Result<PluginCommandBinding, crate::command::CapabilityStatus> {
        use crate::command::CapabilityStatus as Status;

        let local = name
            .strip_prefix(&format!("{}__", target.plugin))
            .ok_or(Status::Forbidden)?;
        let entry = target
            .manager
            .get(target.plugin)
            .ok_or(Status::Unavailable)?;
        if !entry.enabled {
            return Err(Status::Disabled);
        }
        if entry.error.is_some() {
            return Err(Status::Unavailable);
        }
        let version = entry
            .manifest
            .commands
            .get(local)
            .ok_or(Status::Unavailable)?
            .version;
        if version != target.version {
            return Err(Status::Unavailable);
        }
        match entry.form.as_str() {
            "declarative" => {
                let manifest_tool = entry
                    .manifest
                    .tools
                    .iter()
                    .find(|tool| tool.name == local)
                    .ok_or(Status::MissingDependency)?;
                if !manifest_tool.visible_to(agent_id) {
                    return Err(Status::Forbidden);
                }
                let mut tool = manifest_tool.clone();
                tool.name = name.into();
                if !self.plugin_tools.read().contains(&tool) {
                    return Err(Status::MissingDependency);
                }
                if tool.kind_norm() == "http"
                    && std::iter::once(tool.target.as_str())
                        .chain(tool.headers.values().map(String::as_str))
                        .any(|value| {
                            !self
                                .resolve_credential_vars(target.plugin, value)
                                .1
                                .is_empty()
                        })
                {
                    return Err(Status::MissingDependency);
                }
                Ok(PluginCommandBinding::Declarative(tool))
            }
            "process" => {
                let active_provider = target
                    .manager
                    .provider_of(target.plugin)
                    .and_then(|provider| provider.tool_provider())
                    .ok_or(Status::MissingDependency)?;
                if !active_provider.ready() {
                    return Err(Status::MissingDependency);
                }
                let declared = active_provider
                    .tool_specs()
                    .into_iter()
                    .find(|tool| tool.name == name)
                    .ok_or(Status::MissingDependency)?;
                if !declared.visible_to(agent_id)
                    || entry
                        .manifest
                        .tools
                        .iter()
                        .any(|tool| tool.name == local && !tool.visible_to(agent_id))
                {
                    return Err(Status::Forbidden);
                }
                // 执行使用管理器当前 provider，不会因 ToolGateway 同名表项而绕到旧进程或别的插件。
                let attached = self
                    .plugin_runtime_tools
                    .read()
                    .get(target.plugin)
                    .cloned()
                    .is_some_and(|provider| provider.tool_specs().contains(&declared));
                if !attached {
                    return Err(Status::MissingDependency);
                }
                Ok(PluginCommandBinding::Process(active_provider))
            }
            "builtin" => {
                let (tool, exec) = self.dynamic_tool(name).ok_or(Status::MissingDependency)?;
                if !tool.visible_to(agent_id) {
                    return Err(Status::Forbidden);
                }
                Ok(PluginCommandBinding::Builtin(exec))
            }
            _ => Err(Status::Unavailable),
        }
    }

    /// 注入插件凭据解析面（Core 装配后回接：查 `plugins.credentials.<插件id>.<键>`）
    pub fn set_plugin_credentials_resolver(&self, f: PluginCredResolver) {
        *self.plugin_credentials.write() = Some(f);
    }

    /// 解析文本中的 `${credentials.<key>}` 变量（插件工具执行期）。
    /// 返回 (解析后文本, 缺失键列表)——缺失时不发部分鉴权请求，由调用方拒绝。
    pub(crate) fn resolve_credential_vars(
        &self,
        plugin_id: &str,
        text: &str,
    ) -> (String, Vec<String>) {
        let mut missing = Vec::new();
        // 形如 ${credentials.api_token}（键名：字母/数字/_/-）
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(i) = rest.find("${credentials.") {
            out.push_str(&rest[..i]);
            let after = &rest[i + "${credentials.".len()..];
            match after.find('}') {
                Some(j) => {
                    let key = &after[..j];
                    if key.is_empty()
                        || !key
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    {
                        // 非法键名：原样保留（不视为变量）
                        out.push_str("${credentials.");
                        rest = after;
                        continue;
                    }
                    let resolver = self.plugin_credentials.read();
                    let hit = resolver.as_ref().and_then(|f| f(plugin_id, key));
                    match hit {
                        Some(v) => out.push_str(&v),
                        None => {
                            // 缺键：保留原文（调用方按 missing 拒绝；纯函数面可测）
                            missing.push(key.to_string());
                            out.push_str(&rest[i..i + "${credentials.".len() + key.len() + 1]);
                        }
                    }
                    rest = &after[j + 1..];
                }
                None => {
                    out.push_str("${credentials.");
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        (out, missing)
    }

    /// 注册动态命名空间工具（T3 内置插件：schema + 自定义 async 执行面）。
    /// 名字须含 `<plugin>__<tool>` 命名空间；同名重复注册 = 覆盖（热更新用）。
    pub fn register_dynamic_tool(&self, spec: crate::config::CustomTool, exec: DynamicToolExec) {
        self.dynamic_tools
            .write()
            .insert(spec.name.clone(), (spec, exec));
    }

    /// 注销动态命名空间工具（插件停用/通道下线回收工具面）
    pub fn unregister_dynamic_tool(&self, name: &str) {
        self.dynamic_tools.write().remove(name);
    }

    /// 按名查动态工具（执行面用）
    pub fn dynamic_tool(&self, name: &str) -> Option<(crate::config::CustomTool, DynamicToolExec)> {
        self.dynamic_tools.read().get(name).cloned()
    }

    /// 当前注册的动态工具 schema 清单（诊断用）
    pub fn dynamic_tool_names(&self) -> Vec<String> {
        self.dynamic_tools.read().keys().cloned().collect()
    }

    /// 会话级工具注入：把一组工具绑定到指定会话（视频观看会话等「按会话来源
    /// 收窄」的场景）。同名重复注入 = 覆盖；轮次结束须调用 clear_session_tools 清理。
    pub fn inject_session_tools(
        &self,
        session_id: &str,
        tools: Vec<(crate::config::CustomTool, DynamicToolExec)>,
    ) {
        self.session_scoped_tools
            .write()
            .insert(session_id.to_string(), tools);
    }

    /// 清理会话级注入（观看轮次收束时调用；防泄漏）
    pub fn clear_session_tools(&self, session_id: &str) {
        self.session_scoped_tools.write().remove(session_id);
    }

    /// 按会话查注入工具（执行面用）
    pub(crate) fn session_tool(
        &self,
        session_id: &str,
        name: &str,
    ) -> Option<(crate::config::CustomTool, DynamicToolExec)> {
        self.session_scoped_tools
            .read()
            .get(session_id)
            .and_then(|v| v.iter().find(|(c, _)| c.name == name).cloned())
    }

    /// 会话级注入工具的 schema（runtime 下发用：session_id 变体）
    pub fn session_tool_specs(&self, session_id: &str) -> Vec<crate::provider::ToolSpec> {
        let to_spec = |c: &crate::config::CustomTool| crate::provider::ToolSpec {
            name: c.name.trim().to_string(),
            description: if c.description.trim().is_empty() {
                format!("插件会话工具 {}", c.name)
            } else {
                c.description.clone()
            },
            parameters: c.param_schema(),
        };
        self.session_scoped_tools
            .read()
            .get(session_id)
            .map(|v| v.iter().map(|(c, _)| to_spec(c)).collect())
            .unwrap_or_default()
    }

    /// 设置会话级步数预算（视频观看轮次等自动任务的「防失控」通道面配置）：
    /// n=0 清除覆盖（回落个体 maxSteps / 档位 / 全局默认）。
    pub fn set_session_step_budget(&self, session_id: &str, steps: usize) {
        let mut map = self.session_step_budgets.write();
        if steps == 0 {
            map.remove(session_id);
        } else {
            map.insert(session_id.to_string(), steps);
        }
    }

    /// 查会话级步数覆盖（None = 未设置，走默认三级解析）
    pub fn session_step_budget(&self, session_id: &str) -> Option<usize> {
        self.session_step_budgets.read().get(session_id).copied()
    }

    /// Return the root session used for the shared tool budget. A child session
    /// has its own evidence/trace identity, but never its own budget bucket.
    fn budget_root_session(&self, session_id: &str) -> String {
        self.budget_roots
            .read()
            .get(session_id)
            .map(|binding| binding.session.clone())
            .unwrap_or_else(|| session_id.to_string())
    }
    pub(crate) fn context_governance_root(&self, session_id: &str) -> Option<(String, String)> {
        if let Some(context) = crate::peer::current() {
            return Some((context.root_session, context.run_id));
        }
        if let Some(binding) = self.budget_roots.read().get(session_id).cloned() {
            // 委派建立时冻结根轮次，不能因父结束/开始下一轮而借用新轮次预算或证明。
            if binding
                .sources
                .iter()
                .any(|source| crate::skill_selection::check_source(&self.store, source).is_err())
            {
                return None;
            }
            return binding
                .execution
                .map(|execution| (binding.session, execution));
        }
        let root = self.budget_root_session(session_id);
        let execution = crate::execution_actions::CURRENT_NODE
            .try_with(|node| (node.session_id == root).then(|| node.execution_id.clone()))
            .ok()
            .flatten()
            .or_else(|| crate::round_trace::execution_id(&root))?;
        Some((root, execution))
    }

    fn action_root(&self, session_id: &str) -> anyhow::Result<Option<(String, String)>> {
        if let Some(binding) = self.budget_roots.read().get(session_id).cloned() {
            for source in &binding.sources {
                crate::skill_selection::check_source(&self.store, source)?;
            }
        }
        // 节点执行身份与共同费用根是两个轴。peer的费用根是runId，动作仍属于
        // 宿主签发的member.execution_id；不能为了共用预算把节点动作改签成runId。
        if let Ok(node) = crate::execution_actions::CURRENT_NODE.try_with(Clone::clone) {
            return Ok(Some((node.session_id, node.execution_id)));
        }
        Ok(self.context_governance_root(session_id))
    }

    /// Bind a newly-created child evidence session to its parent's root budget.
    /// The parent itself remains the root, even when it is already a delegated
    /// session from another integration path.
    pub(crate) fn bind_child_budget(
        &self,
        parent_session_id: &str,
        child_session_id: &str,
    ) -> ChildBudgetGuard {
        let root = self.budget_root_session(parent_session_id);
        let execution = self
            .context_governance_root(parent_session_id)
            .filter(|(owner, _)| owner == &root)
            .map(|(_, execution)| execution);
        let inherited = self.budget_roots.read().get(parent_session_id).cloned();
        let sources = (|| -> anyhow::Result<Vec<crate::types::LearningSourceScope>> {
            let mut sources = if let Some(inherited) = inherited {
                anyhow::ensure!(
                    inherited.session == root && !inherited.sources.is_empty(),
                    "父执行缺少冻结来源链"
                );
                for source in &inherited.sources {
                    crate::skill_selection::check_source(&self.store, source)?;
                }
                inherited.sources
            } else {
                let source = self
                    .store
                    .get_session(&root)?
                    .ok_or_else(|| anyhow::anyhow!("原执行根已删除"))?;
                vec![crate::skill_selection::freeze_source(&self.store, &source)?]
            };
            anyhow::ensure!(
                sources.len() < 32,
                "派生来源链超过32项，不截断来源或扩大权限"
            );
            let child = self
                .store
                .get_session(child_session_id)?
                .ok_or_else(|| anyhow::anyhow!("新证据会话不存在"))?;
            anyhow::ensure!(
                child.parent_session.as_deref() == Some(parent_session_id)
                    && child.parent_upto.is_none(),
                "新证据会话不属于原父执行"
            );
            sources.push(crate::skill_selection::freeze_source(&self.store, &child)?);
            Ok(sources)
        })()
        .ok();
        // 旧来源缺证明可以保持普通预算继承，但不能取得新的执行完成签名。
        let (execution, sources) = match sources {
            Some(sources) => (execution, sources),
            None => (None, Vec::new()),
        };
        self.budget_roots.write().insert(
            child_session_id.to_string(),
            ChildBudgetBinding {
                session: root,
                execution,
                sources,
            },
        );
        ChildBudgetGuard {
            roots: self.budget_roots.clone(),
            session_id: child_session_id.to_string(),
        }
    }

    /// 单轮预算清零（agent-budget-audit）：chat_execute 每轮进入时调用——
    /// 单轮预算只约束「一轮用户输入」内的工具循环,跨轮不累计。
    pub fn reset_turn_tool_budget(&self, session_id: &str) {
        let root = self.budget_root_session(session_id);
        // A child starts a new chat loop, not a new root turn. Only the root
        // caller may reset the shared per-turn allowance.
        if root != session_id {
            return;
        }
        if crate::task_queue::batch_is_active(session_id)
            || crate::task_queue::batch_is_authorized(session_id)
        {
            return;
        }
        if let Some(c) = self.tool_call_counters.lock().get_mut(&root) {
            c.turn = 0;
        }
    }

    /// Starts a fresh per-turn allowance once, before the first item in an
    /// explicitly authorized batch. Individual queue items share that allowance.
    pub fn reset_task_queue_batch_budget(&self, session_id: &str) {
        let root = self.budget_root_session(session_id);
        if root == session_id {
            if let Some(counter) = self.tool_call_counters.lock().get_mut(&root) {
                counter.turn = 0;
            }
        }
    }

    /// 会话删除时清理预算计数（与步数覆盖/授权表同生命周期）
    pub fn clear_tool_budget(&self, session_id: &str) {
        let root = self.budget_root_session(session_id);
        let mut roots = self.budget_roots.write();
        roots.remove(session_id);
        if root == session_id {
            roots.retain(|_, mapped_root| mapped_root.session != session_id);
        }
        drop(roots);
        if root == session_id {
            self.tool_call_counters.lock().remove(&root);
            self.session_scopes.write().remove(&root);
        }
    }

    /// 记录会话作用域（agent-budget-audit）：ChannelRun::begin 快照通道 capability。
    /// 控制台/CLI 会话不写（缺省 Computer 全量档）。
    pub fn set_session_scope(&self, session_id: &str, scope: crate::types::ToolScope) {
        self.session_scopes
            .write()
            .insert(session_id.to_string(), scope);
    }

    /// 查会话作用域（缺省 Computer）
    pub(crate) fn session_scope_of(&self, session_id: &str) -> crate::types::ToolScope {
        let root = self.budget_root_session(session_id);
        self.session_scopes
            .read()
            .get(&root)
            .copied()
            .unwrap_or_default()
    }

    /// Public host query for explicit user-controlled batch operations. The
    /// returned snapshot is the session's existing capability boundary; a
    /// queue authorization must not silently widen it.
    pub fn session_tool_scope(&self, session_id: &str) -> crate::types::ToolScope {
        let root = self.budget_root_session(session_id);
        self.session_scopes
            .read()
            .get(&root)
            .copied()
            .unwrap_or(crate::types::ToolScope::Tools)
    }

    pub fn scoped_session_tool_scope(
        self: &Arc<Self>,
        session_id: &str,
        scope: crate::types::ToolScope,
    ) -> SessionToolScopeGuard {
        let root = self.budget_root_session(session_id);
        let previous = self.session_scopes.write().insert(root.clone(), scope);
        SessionToolScopeGuard {
            gateway: self.clone(),
            root_session: root,
            previous,
        }
    }

    /// 工具调用预算预检 + 计数（agent-budget-audit）。
    /// 超限返回余量说明（调用方以受限结果回灌模型收束）;未超限计数并放行。
    /// scope 取会话快照（通道 capability;缺省 Computer）,档位表 scope_budget。
    pub fn consume_tool_budget(&self, session_id: &str) -> Result<(), String> {
        self.consume_tool_budget_with_ceiling(session_id, None)
    }

    /// 连接/外部协调消费同一根会话计数；明确根步数只会收紧原预算，不能新开桶。
    pub(crate) fn consume_execution_budget(
        &self,
        context: &crate::execution_context::ExecutionContext,
    ) -> Result<(), String> {
        context
            .validate()
            .map_err(|_| "执行预算上下文无效".to_string())?;
        let ceiling = (!context.budget.unlimited).then_some((
            context.budget.max_steps as usize,
            context.budget.consumed_steps as usize,
        ));
        self.consume_tool_budget_with_ceiling(&context.session_id, ceiling)
    }

    /// 宿主关闭准入后仅为原远端任务的一次回收调用记账。此入口不提供执行许可，
    /// 必须由连接账本的一次性 cleanup CAS 限制，不能作为业务预算不足时的重试路径。
    #[cfg(all(test, unix))]
    pub(crate) fn account_execution_cleanup(
        &self,
        context: &crate::execution_context::ExecutionContext,
    ) -> Result<(), String> {
        context
            .validate()
            .map_err(|_| "回收预算上下文无效".to_string())?;
        let root = self.budget_root_session(&context.session_id);
        let budget = scope_budget(
            &self.security.tool_call_budget,
            self.session_scope_of(&context.session_id),
        );
        let mut counters = self.tool_call_counters.lock();
        let counter = counters.entry(root).or_default();
        counter.turn = counter.turn.saturating_add(1);
        counter.session_total = counter.session_total.saturating_add(1);
        if budget.per_window > 0 {
            counter.window_stamps.push_back(crate::types::now_ms());
        }
        Ok(())
    }

    fn consume_tool_budget_with_ceiling(
        &self,
        session_id: &str,
        ceiling: Option<(usize, usize)>,
    ) -> Result<(), String> {
        let root = self.budget_root_session(session_id);
        let scope = self.session_scope_of(session_id);
        let full = self.security.tool_call_budget;
        let b = scope_budget(&full, scope);
        let now = crate::types::now_ms();
        let mut map = self.tool_call_counters.lock();
        let c = map.entry(root).or_default();
        let floor = ceiling.map(|(_, consumed)| consumed).unwrap_or_default();
        let turn_used = c.turn.max(floor);
        let session_used = c.session_total.max(floor);
        if let Some((max_steps, already_consumed)) = ceiling {
            if c.turn.max(already_consumed) >= max_steps {
                return Err("根执行步数预算已耗尽，连接不能通过新操作或轮询重置".into());
            }
        }
        if b.per_turn > 0 && turn_used >= b.per_turn {
            return Err(format!(
                "单轮工具调用预算已耗尽（上限 {}，本轮已用 {}）。请基于已有结果收束本轮回复；下轮输入后预算恢复。",
                b.per_turn, turn_used
            ));
        }
        if b.per_session > 0 && session_used >= b.per_session {
            return Err(format!(
                "本会话工具调用累计预算已耗尽（上限 {}）。继续操作请开新会话或让管理员调整 security.toolCallBudget。",
                b.per_session
            ));
        }
        if b.per_window > 0 && c.window_count(now, b.window_secs) >= b.per_window {
            return Err(format!(
                "时间窗工具调用预算已耗尽（{} 秒内上限 {}）。请稍候重试或减少连续调用。",
                b.window_secs, b.per_window
            ));
        }
        // 即使旧配置关闭软预算，也保留原计数以便后续更严格的根执行约束求交；
        // 不改变 disabled 的不设限行为、公开快照或时间窗规则。
        c.turn = turn_used.saturating_add(1);
        c.session_total = session_used.saturating_add(1);
        if b.per_window > 0 {
            c.window_stamps.push_back(now);
        }
        Ok(())
    }

    /// 预算余量快照（事件载荷/调试用）
    pub fn tool_budget_snapshot(&self, session_id: &str) -> serde_json::Value {
        self.tool_budget_snapshot_for_scope(session_id, self.session_scope_of(session_id))
    }

    pub fn tool_budget_snapshot_for_scope(
        &self,
        session_id: &str,
        scope: crate::types::ToolScope,
    ) -> serde_json::Value {
        let root = self.budget_root_session(session_id);
        let full = self.security.tool_call_budget;
        if full.disabled() {
            return serde_json::json!({ "enabled": false });
        }
        let b = scope_budget(&full, scope);
        let mut map = self.tool_call_counters.lock();
        let (turn_used, session_used, window_used) = map
            .get_mut(&root)
            .map(|counter| {
                (
                    counter.turn,
                    counter.session_total,
                    counter.window_count(crate::types::now_ms(), b.window_secs),
                )
            })
            .unwrap_or_default();
        serde_json::json!({
            "enabled": true,
            "scope": format!("{scope:?}"),
            "rootSession": root,
            "perTurn": b.per_turn, "turnUsed": turn_used,
            "perSession": b.per_session, "sessionUsed": session_used,
            "perWindow": b.per_window, "windowUsed": window_used, "windowSecs": b.window_secs,
        })
    }

    /// Reasons that prevent another queue item from starting under this scope.
    pub fn task_queue_budget_exhaustion(
        &self,
        session_id: &str,
        scope: crate::types::ToolScope,
    ) -> Option<String> {
        let full = self.security.tool_call_budget;
        if full.disabled() {
            return None;
        }
        let b = scope_budget(&full, scope);
        let root = self.budget_root_session(session_id);
        let mut counters = self.tool_call_counters.lock();
        let counter = counters.entry(root).or_default();
        if b.per_turn > 0 && counter.turn >= b.per_turn {
            return Some(format!(
                "队列批次单轮工具预算已耗尽（上限 {}，已用 {}）",
                b.per_turn, counter.turn
            ));
        }
        if b.per_session > 0 && counter.session_total >= b.per_session {
            return Some(format!(
                "队列批次会话工具预算已耗尽（上限 {}，已用 {}）",
                b.per_session, counter.session_total
            ));
        }
        if b.per_window > 0 {
            let used = counter.window_count(crate::types::now_ms(), b.window_secs);
            if used >= b.per_window {
                return Some(format!(
                    "队列批次时间窗工具预算已耗尽（{} 秒内上限 {}，已用 {}）",
                    b.window_secs, b.per_window, used
                ));
            }
        }
        None
    }

    /// 该个体可见的自定义工具 schema（与内置工具一起随 function calling 下发）。
    /// 插件工具（`<plugin>__<tool>` 命名空间）一并发下——清单未配 agents = 全体可见。
    pub fn custom_specs_for(&self, agent_id: &str) -> Vec<crate::provider::ToolSpec> {
        let to_spec = |c: &crate::config::CustomTool| crate::provider::ToolSpec {
            name: c.name.trim().to_string(),
            description: if c.description.trim().is_empty() {
                format!("自定义工具 {}（{}）", c.name, c.kind_norm())
            } else {
                c.description.clone()
            },
            parameters: c.param_schema(),
        };
        self.custom
            .iter()
            .filter(|c| c.visible_to(agent_id))
            .map(to_spec)
            .chain(
                self.plugin_tools
                    .read()
                    .iter()
                    .filter(|c| c.visible_to(agent_id))
                    .map(to_spec),
            )
            .chain(
                self.dynamic_tools
                    .read()
                    .values()
                    .filter(|(c, _)| c.visible_to(agent_id))
                    .map(|(c, _)| to_spec(c)),
            )
            // 进程插件运行时工具（T2 握手发现；清单未配 agents = 全体可见）
            .chain(
                self.plugin_runtime_tools
                    .read()
                    .values()
                    .filter(|p| p.ready())
                    .flat_map(|p| p.tool_specs().into_iter())
                    .filter(|c| c.visible_to(agent_id))
                    .map(|c| to_spec(&c)),
            )
            .collect()
    }

    /// 自定义工具是否已声明（诊断 / doctor 用）
    pub fn has_custom_tool(&self, name: &str) -> bool {
        self.custom.iter().any(|c| c.name == name)
    }

    /// 注入生命周期钩子配置
    pub fn with_hooks(mut self, hooks: crate::config::HooksConfig) -> Self {
        self.hooks = hooks;
        self
    }

    /// 注入沙箱执行策略
    pub fn with_sandbox(mut self, sandbox: SandboxConfig) -> Self {
        self.sandbox = sandbox;
        self.mcp
            .set_process_policy(&self.effective_root(), &self.security, &self.sandbox);
        self
    }

    /// 注入浏览器配置（browser 工具）
    pub fn with_browser(mut self, browser: crate::config::BrowserConfig) -> Self {
        self.browser_cfg = browser;
        self
    }

    /// 注入 Computer Use 配置（computer 工具；enabled=false 时不下发）
    pub fn with_computer(mut self, computer: crate::config::ComputerUseConfig) -> Self {
        self.computer_cfg = computer;
        self
    }

    /// Computer Use 是否可用（总开关开启即下发——无交互桌面时调用会得到明确报错，
    /// 而「承诺存在但配置关闭」与「不存在」是两回事）
    pub fn computer_ready(&self) -> bool {
        self.computer_cfg.enabled
    }

    /// 浏览器是否可用（探测可执行文件；不可用时不下发 browser 工具，避免「承诺不存在的能力」）
    pub fn browser_ready(&self) -> bool {
        if crate::browser::find_browser(&self.browser_cfg.executable).is_none() {
            return false;
        }
        if !matches!(
            self.browser_cfg
                .sandbox
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "required" | "unsafe-no-sandbox"
        ) {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            if self
                .browser_cfg
                .sandbox
                .trim()
                .eq_ignore_ascii_case("required")
            {
                match crate::config::resolve_exec_identity(
                    &self.security.exec_user,
                    &self.security.exec_home,
                ) {
                    Ok(Some(identity)) if identity.uid != 0 => {
                        if unsafe { libc::geteuid() } != 0
                            && (identity.uid != unsafe { libc::geteuid() }
                                || identity.gid != unsafe { libc::getegid() })
                        {
                            return false;
                        }
                    }
                    Ok(None) if unsafe { libc::geteuid() } != 0 => {}
                    _ => return false,
                }
            }
        }
        true
    }

    /// Close resources owned by a deleted task session; active calls are
    /// marked for shutdown and finish cleanup when they release their lock.
    pub(crate) fn close_browser_session(&self, session_id: &str) -> anyhow::Result<()> {
        self.browser.close_now(session_id)
    }

    /// 注入定时任务存储（schedule 工具）
    pub fn with_cron(mut self, cron: Arc<crate::cron::CronStore>) -> Self {
        self.cron = Some(cron);
        self
    }

    /// cron 调度时区（schedule 工具回显/创建说明按该时区解释 cron；
    /// 空 = UTC 既有行为）。来源 automation.timezone。
    pub fn with_cron_timezone(mut self, tz: String) -> Self {
        self.cron_timezone = tz;
        self
    }

    /// 搜索后端是否就绪（决定 web_search 是否出现在下发给模型的工具表里）
    pub fn search_ready(&self) -> bool {
        self.search.ready()
    }

    /// 语音合成是否装配（决定 speech_reply 是否下发：能力未回接不承诺）
    pub fn speech_ready(&self) -> bool {
        self.speech_synth.read().is_some()
    }

    /// 主动搜索纪律注入门控（proactive-search）：任一搜索通路可用
    /// （API 后端就绪 / 浏览器可探测）且开关开启。全部不可用或显式关闭时
    /// 返回 false——提示层零注入（零回归语义）。
    pub fn search_discipline_ready(&self) -> bool {
        self.search.proactive && (self.search.ready() || self.browser_ready())
    }

    /// 上下文来源就绪汇报（capability-parity 6.3）：skills 探测归口 gateway
    /// （技能目录在位）；memory/retrieval 由 Core 聚合层补充（记忆服务与
    /// 会话摘要在 Core 手里，gateway 不重复探测）。
    pub fn context_skills_ready(&self) -> bool {
        self.workspace_root.join("entities/skills").is_dir()
    }

    /// 测试可见：审批单断言用
    #[cfg(test)]
    pub(crate) fn store_for_test(&self) -> &Store {
        &self.store
    }

    /// 单智能体对话循环全局步数上限（security.chatMaxSteps；0 值配置视为默认）
    pub fn chat_max_steps(&self) -> usize {
        let v = self.security.chat_max_steps;
        if v == 0 {
            24
        } else {
            v
        }
    }

    /// 上下文预算安全线（security.contextBudgetRatio；越界值回落 0.8）
    pub fn context_budget_ratio(&self) -> f64 {
        let r = self.security.context_budget_ratio;
        if (0.5..=1.0).contains(&r) {
            r
        } else {
            0.8
        }
    }

    /// 记录一次 LLM 调用的真实用量（provider 返回的 usage；session 空 = 归入 unattributed）
    pub fn record_usage(
        &self,
        session_id: &str,
        prompt_tokens: u64,
        completion_tokens: u64,
        model: &str,
    ) -> anyhow::Result<()> {
        // peer::chat 已统一记录包括自动选择器与汇报者在内的根/实例用量。
        if crate::peer::current().is_some() {
            return Ok(());
        }
        let scope = if session_id.trim().is_empty() {
            "unattributed"
        } else {
            session_id.trim()
        };
        self.store
            .add_usage_durable(scope, prompt_tokens, completion_tokens, model)
            .map_err(|error| error.context(super::ModelUsageCommitUnconfirmed))
    }

    /// 每个真实回执独立提交至原证据trace，成功/迟到/空流共用此边界。
    /// peer已在独立双日志结算，外层不能重复记账。
    pub(crate) fn record_model_response_usage(
        &self,
        session: &str,
        prompt: u64,
        completion: u64,
        model: &str,
    ) -> anyhow::Result<()> {
        let trace = crate::context_pruning::execution::active_trace(session);
        self.record_usage(
            trace.as_deref().unwrap_or(session),
            prompt,
            completion,
            model,
        )
    }

    /// 运行收束钩子（onRunEnd）：由指挥体在 run 结束时调用
    pub fn run_end_hooks(&self, status: &str, session_id: &str, agent_id: &str) -> Vec<String> {
        if self.hooks.on_run_end.is_empty() {
            return Vec::new();
        }
        let hooks = self.hooks.on_run_end.clone();
        let mut notes = Vec::new();
        for h in hooks {
            let (ok, out) = run_hook_command(
                &h,
                &self.workspace_for_session(session_id),
                &[
                    ("EXM_HOOK", "run_end"),
                    ("EXM_RUN_STATUS", status),
                    ("EXM_SESSION", session_id),
                    ("EXM_AGENT", agent_id),
                ],
            );
            if !ok {
                notes.push(format!("钩子失败（{h}）：{out}"));
            }
        }
        notes
    }

    /// 注入 MCP 服务器池（build_orchestrator 配置后传入同一实例）
    pub fn with_mcp(mut self, mcp: Arc<crate::mcp::McpRegistry>) -> Self {
        self.mcp = mcp;
        self.mcp
            .set_process_policy(&self.effective_root(), &self.security, &self.sandbox);
        self
    }

    pub fn mcp(&self) -> Arc<crate::mcp::McpRegistry> {
        self.mcp.clone()
    }

    pub(crate) fn has_effectful_hooks(&self) -> bool {
        !self.hooks.pre_tool.is_empty() || !self.hooks.post_tool.is_empty()
    }

    /// 执行 MCP 工具（全名 mcp:server:tool）；审计与内置工具一致落库，事件流对用户可见
    pub async fn execute_mcp(
        &self,
        agent_id: &str,
        session_id: &str,
        full_name: &str,
        args: &serde_json::Value,
    ) -> ToolResult {
        let workspace = match self.store.get_session(session_id) {
            Ok(session) => match session.and_then(|session| session.workspace) {
                Some(path) => match crate::workspace::pinned(&path) {
                    Ok(path) => Some(path),
                    Err(error) => {
                        return ToolResult::err(format!("MCP 项目作用域无效：{error}"));
                    }
                },
                None => crate::workspace::current(),
            },
            Err(error) => {
                return ToolResult::err(format!("读取 MCP 项目作用域失败：{error}"));
            }
        };
        crate::workspace::scope(
            workspace,
            crate::peer::with_tool(
                self,
                agent_id,
                session_id,
                full_name,
                args,
                self.execute_mcp_scoped(agent_id, session_id, full_name, args),
            ),
        )
        .await
    }

    async fn execute_mcp_scoped(
        &self,
        agent_id: &str,
        session_id: &str,
        full_name: &str,
        args: &serde_json::Value,
    ) -> ToolResult {
        if crate::round_trace::is_cancelled(session_id) {
            return ToolResult::err("本轮已被用户停止，拒绝迟到工具调用");
        }
        if !self.delegated_tool_allowed(session_id, full_name) {
            return ToolResult::err(format!("子任务未获授权使用扩展工具：{full_name}"));
        }
        let started = Instant::now();
        let result_redactor = super::redact::ToolRedactor::from_args(args);
        let call_id = format!("t{}", &crate::types::new_id()[..12]);
        self.emit_and_persist(CoreEvent {
            kind: "tool.call".into(),
            session_id: session_id.to_string(),
            payload: serde_json::json!({
                "callId": call_id, "agentId": agent_id, "tool": full_name, "args": args,
            }),
        });
        let blocked = if !self.session_scope_of(session_id).allows_tools() {
            Some(ToolResult::err("当前通道能力边界不允许 MCP 工具"))
        } else if crate::plan::is_plan_mode(session_id)
            && !extension_effect_allowed_in_plan(full_name, args)
        {
            Some(ToolResult::err(
                "计划模式不直接执行效果未分类的 MCP 工具；请先获得计划批准",
            ))
        } else if let Err(reason) = self.consume_tool_budget(session_id) {
            self.emit_and_persist(CoreEvent {
                kind: "tool.budget".into(),
                session_id: session_id.to_string(),
                payload: serde_json::json!({
                    "callId": call_id, "tool": full_name, "reason": reason,
                    "budget": self.tool_budget_snapshot(session_id),
                }),
            });
            Some(ToolResult::err(format!("【预算受限】{reason}")))
        } else {
            None
        };
        let mut action = None;
        let result = match blocked {
            Some(result) => result,
            None => match self.action_root(session_id).and_then(|root| {
                crate::execution_actions::ActionGuard::begin_rooted(
                    self.store.clone(),
                    session_id,
                    &call_id,
                    full_name,
                    crate::execution_actions::ActionEffect::MayWrite,
                    root,
                )
            }) {
                Err(error) => ToolResult::err(format!("动作开始边界保存失败，未执行：{error}")),
                Ok(guard) => {
                    action = Some(guard);
                    match self
                        .mcp
                        .call_scoped(
                            full_name,
                            agent_id,
                            args,
                            session_id,
                            &self.workspace_for_session(session_id),
                        )
                        .await
                    {
                        Some(result) => {
                            self.mcp_content_result(session_id, full_name, result, &result_redactor)
                        }
                        None => ToolResult::err(format!("MCP 工具不存在或未开放: {full_name}")),
                    }
                }
            },
        };
        let mut result = result_redactor.result(result);
        if let Some(action) = &mut action {
            if let Err(error) = action.finish(result.ok) {
                result = result_redactor.result(ToolResult::err(error.to_string()));
            }
        }
        let summary: String = if result.ok {
            result.output.chars().take(200).collect()
        } else {
            result
                .error
                .clone()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect()
        };
        if let Err(e) = self.store.audit_tool_ex(
            agent_id,
            full_name,
            args,
            &summary,
            started.elapsed().as_millis() as u64,
            result.ok,
        ) {
            eprintln!("[audit] 审计落库失败：{}", e);
        }
        // 轮次过程轨迹：随收束落盘到最终消息（过程收起栏数据源）
        crate::round_trace::push_tool(
            session_id,
            crate::round_trace::ToolCallRecord {
                call_id: call_id.clone(),
                agent_id: agent_id.to_string(),
                tool: full_name.to_string(),
                args: super::redact::redact_json(args),
                ok: result.ok,
                duration_ms: started.elapsed().as_millis() as u64,
                summary,
            },
        );
        self.emit_tool_result(session_id, &call_id, agent_id, full_name, &result, &started);
        result
    }

    fn mcp_content_result(
        &self,
        session_id: &str,
        source: &str,
        result: crate::mcp::McpToolResult,
        redactor: &super::redact::ToolRedactor,
    ) -> ToolResult {
        // 脱敏必须早于截断；图片字节永不进入文本事件/审计。
        let mut text = redactor.text(&result.text);
        let images = if result.ok && !result.images.is_empty() {
            match self.persist_mcp_images(session_id, &result.images) {
                Ok(paths) => {
                    text.push_str(&format!(
                        "\nMCP 图像来源 {source}，已保存为本会话工作区材料：\n{}",
                        paths
                            .iter()
                            .map(|path| format!("- {path}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    ));
                    paths
                }
                Err(error) => {
                    let error = redactor.text(&format!("MCP 图像保存失败：{error}"));
                    return ToolResult {
                        ok: false,
                        output: text.chars().take(8000).collect(),
                        error: Some(format!(
                            "{error}\n{}",
                            text.chars().take(1600).collect::<String>()
                        )),
                        images: Vec::new(),
                    };
                }
            }
        } else {
            Vec::new()
        };
        ToolResult {
            ok: result.ok,
            output: text.chars().take(8000).collect(),
            error: (!result.ok).then(|| text.chars().take(2000).collect()),
            images,
        }
    }

    fn persist_mcp_images(
        &self,
        session_id: &str,
        images: &[crate::mcp::McpToolImage],
    ) -> anyhow::Result<Vec<String>> {
        anyhow::ensure!(
            !images.is_empty() && images.len() <= crate::mcp::MAX_MCP_IMAGES_PER_CALL,
            "MCP 图像数量超过上限"
        );
        let mut total_bytes = 0usize;
        for image in images {
            anyhow::ensure!(
                crate::mcp::mcp_image_format(&image.mime_type, &image.bytes)
                    == Some(image.extension.as_str()),
                "MCP 图像格式或 MIME 校验失败"
            );
            anyhow::ensure!(
                !image.bytes.is_empty() && image.bytes.len() <= crate::mcp::MAX_MCP_IMAGE_BYTES,
                "MCP 单张图像超过 8 MiB 上限"
            );
            total_bytes = total_bytes.saturating_add(image.bytes.len());
        }
        anyhow::ensure!(
            total_bytes <= crate::mcp::MAX_MCP_TOTAL_IMAGE_BYTES,
            "MCP 图像合计超过 8 MiB 上限"
        );

        let root = self.workspace_for_session(session_id).canonicalize()?;
        anyhow::ensure!(root.is_dir(), "MCP 项目作用域不是目录");
        self.check_exec_home(&root)?;
        let session_key = crate::mcp::image_session_key(session_id);
        let image_dir = root.join(".exmachina").join("mcp-images").join(session_key);
        ensure_mcp_image_directory(&root, &image_dir)?;

        let file_key = crate::types::new_id();
        let mut created = Vec::with_capacity(images.len());
        for (index, image) in images.iter().enumerate() {
            let name = format!("{file_key}-{index}.{}", image.extension);
            let path = image_dir.join(&name);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    if let Err(error) = std::io::Write::write_all(&mut file, &image.bytes) {
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        for previous in &created {
                            let _ = std::fs::remove_file(previous);
                        }
                        return Err(error.into());
                    }
                    created.push(path.clone());
                }
                Err(error) => {
                    for previous in &created {
                        let _ = std::fs::remove_file(previous);
                    }
                    return Err(error.into());
                }
            }
        }
        Ok(created
            .iter()
            .map(|path| {
                path.strip_prefix(&root)
                    .expect("MCP image path is rooted in its project")
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect())
    }

    /// 生效工作区根：显式工作目录（干活的项目）> 激活组声明 > 全局根（统一走注册表口径）
    pub(crate) fn effective_root(&self) -> PathBuf {
        let root = self.registry.effective_workspace(&self.workspace_root);
        let has_explicit_workspace = self.registry.active_workspace().is_some()
            || self
                .registry
                .active_group_meta()
                .and_then(|group| group.workspace)
                .is_some();
        if !has_explicit_workspace
            && root == self.workspace_root
            && !self.security.exec_user.trim().is_empty()
        {
            if let Ok(Some(identity)) = crate::config::resolve_exec_identity(
                &self.security.exec_user,
                &self.security.exec_home,
            ) {
                return PathBuf::from(identity.home);
            }
        }
        root
    }

    /// 工具层事件发双层：实时广播（WS 推流）+ 事件库落盘（历史可回放）。
    /// 此前 tool.call/tool.result 只广播不落库——历史会话的事件页看不到任何工具过程，
    /// 「过程透明」只对在线连接生效。落库量与工具次数同阶（每次调用 2 条），
    /// 与 token 流水账（一次运行数千条）不同量级，不会刷屏。
    pub(crate) fn emit_and_persist(&self, evt: CoreEvent) {
        let evt = super::redact::redact_core_event(evt);
        crate::round_trace::push_activity_event(evt.clone());
        crate::types::broadcast_core_event(&self.events, evt.clone());
        if evt.kind == "run.progress" {
            return;
        }
        let env = crate::types::Envelope::new(
            format!("session.{}.events", evt.session_id),
            "tools",
            "broadcast",
            "event",
            evt.session_id.clone(),
            serde_json::to_value(&evt).unwrap_or(serde_json::Value::Null),
        );
        let _ = self.store.append_event(&env);
    }

    /// 执行内置工具（按枚举）：白名单外拒绝 → preTool 钩子（可拦截）→ 执行 → 结果落盘 → postTool 钩子 → 审计
    pub async fn execute(
        &self,
        agent_id: &str,
        session_id: &str,
        allowlist: &[ToolName],
        tool: ToolName,
        args: &serde_json::Value,
    ) -> ToolResult {
        self.execute_named(agent_id, session_id, allowlist, tool.key(), args)
            .await
    }

    /// 同 `execute`，但回执标识采用模型 tool call 的 id（语义见
    /// `execute_named_with_call_id`）。只读工具走并发分支时也必须带 id，否则落盘
    /// callId 与回填给模型的不一致，模型无法引用真实回执。
    pub async fn execute_with_call_id(
        &self,
        agent_id: &str,
        session_id: &str,
        allowlist: &[ToolName],
        tool: ToolName,
        args: &serde_json::Value,
        call_id: Option<&str>,
    ) -> ToolResult {
        self.execute_named_with_call_id(agent_id, session_id, allowlist, tool.key(), args, call_id)
            .await
    }

    /// 执行任意工具名：内置（按 `allowlist` 放行）或**声明式自定义工具**（按 `agents` 可见性放行）。
    /// 模型给出的工具名统一走这里，钩子 / 结果落盘 / 审计对两类工具一视同仁。
    /// `session_id` 用于：工具执行事件（tool.call / tool.result）与审批单归属——渠道可按会话过滤呈现。
    pub async fn execute_named(
        &self,
        agent_id: &str,
        session_id: &str,
        allowlist: &[ToolName],
        name: &str,
        args: &serde_json::Value,
    ) -> ToolResult {
        self.execute_named_with_call_id(agent_id, session_id, allowlist, name, args, None)
            .await
    }

    /// 同 `execute_named`，但回执标识采用调用方给出的 `call_id`（模型原生 tool call 的
    /// id）。落盘的工具记录（`ChatMessage.tool_calls[].callId`）、`tool.call`/`tool.result`
    /// 事件与模型上下文里的 tool result 消息 id 三者对齐——模型据此**引用**本会话的
    /// 真实回执（学习候选证据核验，capability-parity 6.4）。`None` 时沿用内部生成。
    pub async fn execute_named_with_call_id(
        &self,
        agent_id: &str,
        session_id: &str,
        allowlist: &[ToolName],
        name: &str,
        args: &serde_json::Value,
        call_id: Option<&str>,
    ) -> ToolResult {
        self.execute_named_bound(agent_id, session_id, allowlist, name, args, None, call_id)
            .await
    }

    pub(crate) async fn execute_named_checked(
        &self,
        agent_id: &str,
        session_id: &str,
        allowlist: &[ToolName],
        name: &str,
        args: &serde_json::Value,
        call_id: Option<&str>,
    ) -> anyhow::Result<ToolResult> {
        TOOL_EXECUTION_ERROR
            .scope(std::cell::RefCell::new(None), async {
                let result = self
                    .execute_named_with_call_id(
                        agent_id, session_id, allowlist, name, args, call_id,
                    )
                    .await;
                match TOOL_EXECUTION_ERROR.with(|slot| slot.take()) {
                    Some(error) => Err(error),
                    None => Ok(result),
                }
            })
            .await
    }

    pub(crate) async fn execute_plugin_command(
        &self,
        agent_id: &str,
        session_id: &str,
        name: &str,
        args: &serde_json::Value,
        target: PluginCommandTarget<'_>,
    ) -> ToolResult {
        self.execute_named_bound(agent_id, session_id, &[], name, args, Some(target), None)
            .await
    }

    // 参数个数随 call_id 透传到 8 个：这几个是同一执行链的私有转发层，每个参数都被
    // 内层原样使用；打包成 struct 会让三个调用点的可读性更差。
    #[allow(clippy::too_many_arguments)]
    async fn execute_named_bound(
        &self,
        agent_id: &str,
        session_id: &str,
        allowlist: &[ToolName],
        name: &str,
        args: &serde_json::Value,
        plugin_command: Option<PluginCommandTarget<'_>>,
        call_id: Option<&str>,
    ) -> ToolResult {
        let workspace = match self.store.get_session(session_id).and_then(|session| {
            session
                .and_then(|s| s.workspace)
                .as_deref()
                .map(crate::workspace::pinned)
                .transpose()
        }) {
            Ok(workspace) => workspace.or_else(crate::workspace::current),
            Err(e) => return ToolResult::err(format!("读取项目作用域失败：{e}")),
        };
        crate::workspace::scope(
            workspace,
            crate::model_routing::MODEL_CALLER.scope(
                crate::model_routing::ModelCaller {
                    agent_id: agent_id.to_string(),
                    session_id: session_id.to_string(),
                },
                TOOL_INVOCATION.scope(
                    ToolInvocation {
                        agent_id: agent_id.to_string(),
                        session_id: session_id.to_string(),
                        allowlist: allowlist.to_vec(),
                    },
                    // 工具执行器含多种互斥分支，避免跨多层 task-local 再内联整个状态机。
                    crate::peer::with_tool(
                        self,
                        agent_id,
                        session_id,
                        name,
                        args,
                        Box::pin(self.execute_named_inner(
                            agent_id,
                            session_id,
                            allowlist,
                            name,
                            args,
                            plugin_command,
                            call_id,
                        )),
                    ),
                ),
            ),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_named_inner(
        &self,
        agent_id: &str,
        session_id: &str,
        allowlist: &[ToolName],
        name: &str,
        args: &serde_json::Value,
        plugin_command: Option<PluginCommandTarget<'_>>,
        call_id: Option<&str>,
    ) -> ToolResult {
        if crate::round_trace::is_cancelled(session_id) {
            return ToolResult::err("本轮已被用户停止，拒绝迟到工具调用");
        }
        if !self.delegated_tool_allowed(session_id, name) {
            return ToolResult::err(format!("子任务未获授权使用工具：{name}"));
        }
        let started = Instant::now();
        // 回执标识：调用方给出（模型 tool call id）则原样落盘，否则内部生成。
        // 空串视为未给出。
        let call_id = match call_id.map(str::trim) {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => format!("t{}", &crate::types::new_id()[..12]),
        };
        let result_redactor = super::redact::ToolRedactor::from_args(args);
        // 工具执行事件（call）：文件操作 / 终端命令 / 截屏对用户全程可见——编程软件式的过程透明
        // 插件工具归因：`<plugin>__<tool>` 名字解析出 plugin id 写入事件（审计可检索）
        let plugin_attr = crate::plugin::parse_namespaced(name)
            .map(|(p, _)| serde_json::json!(p))
            .unwrap_or(serde_json::Value::Null);
        // 载荷脱敏（agent-budget-audit 3.5）：密钥类参数（token/sk-/password…）
        // 进事件与审计前打码——事件库与广播都是明文面，原文只留在工具执行现场。
        let args_redacted = super::redact::redact_json(args);
        self.emit_and_persist(CoreEvent {
            kind: "tool.call".into(),
            session_id: session_id.to_string(),
            payload: serde_json::json!({
                "callId": call_id, "agentId": agent_id, "tool": name, "args": args_redacted,
                "plugin": plugin_attr,
            }),
        });
        // 工具调用预算（agent-budget-audit）：超限即熔断——不执行本次调用,
        // 受限结果回灌模型（说明预算状态）,模型自然收束本轮;事件页可见熔断条目。
        if let Err(reason) = self.consume_tool_budget(session_id) {
            self.emit_and_persist(CoreEvent {
                kind: "tool.budget".into(),
                session_id: session_id.to_string(),
                payload: serde_json::json!({
                    "callId": call_id, "tool": name, "reason": reason,
                    "budget": self.tool_budget_snapshot(session_id),
                }),
            });
            let blocked = result_redactor.result(ToolResult::err(format!("【预算受限】{reason}")));
            // A budget rejection is still a completed tool call from the
            // model's perspective. Keep the call/result event pair intact so
            // clients and persisted traces cannot leave a permanently
            // pending tool card.
            self.emit_tool_result(session_id, &call_id, agent_id, name, &blocked, &started);
            return blocked;
        }
        // peer只执行宿主绑定的耐久协调服务；不触发通用执行hooks，避免一次snapshot
        // 暗中产生未绑定任务/项目lease的副作用。仍消耗相同根工具预算。
        if name == "peer" && crate::peer::current().is_some() {
            let result = match self.session_tool(session_id, name) {
                Some((_, exec)) => {
                    let output = exec(agent_id, session_id, args.clone()).await;
                    if output.ok {
                        ToolResult::ok(output.text)
                    } else {
                        ToolResult::err(output.text)
                    }
                }
                None => ToolResult::err("协作工具未绑定到本实例"),
            };
            let result = result_redactor.result(result);
            self.emit_tool_result(session_id, &call_id, agent_id, name, &result, &started);
            return result;
        }
        // 计划模式拦截（spec: plan-mode）：写类工具不执行，转为计划条目累积清单。
        // 读取类工具放行（read/grep/glob/web/截屏/git 只读等）
        if let Some(tool) = ToolName::parse(name) {
            if crate::plan::is_plan_mode(session_id) && crate::plan::is_write_tool(tool, args) {
                let item = crate::plan::to_plan_item(tool, args);
                crate::plan::push_item(session_id, item.clone());
                let pending_count = crate::plan::list_items(session_id).len();
                self.emit_and_persist(CoreEvent {
                    kind: "plan.item".into(),
                    session_id: session_id.to_string(),
                    payload: serde_json::json!({
                        "itemId": item.id, "tool": item.tool, "target": item.target,
                        "action": item.action, "pendingCount": pending_count,
                    }),
                });
                // 首条出现 = 待审批状态生效：广播 + 复用 approvals 通道落计划审批单
                // （批准/拒绝经 approval_decide 的 [plan] 分支或 REST 计划端点处理）
                if pending_count == 1 {
                    let req = crate::types::ApprovalRequest {
                        id: crate::types::new_id()[..8].to_string(),
                        session_id: session_id.to_string(),
                        node_id: None,
                        agent_id: agent_id.to_string(),
                        command: format!("[plan] 会话计划清单（{} 条待执行）", pending_count),
                        status: "pending".into(),
                        result: None,
                        created_at: crate::types::now_iso(),
                        decided_at: None,
                        origin_user: None,
                        origin_role: None,

                        meta_json: None,
                    };
                    let _ = self.store.add_approval(&req);
                    crate::plan::set_pending_approval(session_id, &req.id);
                    self.emit_and_persist(CoreEvent {
                        kind: "plan.pending".into(),
                        session_id: session_id.to_string(),
                        payload: serde_json::json!({
                            "count": 1,
                            "approvalId": req.id,
                        }),
                    });
                }
                let blocked = result_redactor.result(ToolResult::ok(format!(
                    "【计划模式】该写操作已记录为计划条目（{} {} {}），未执行；\
                     继续规划或等待用户批准计划后统一执行。",
                    item.action, item.tool, item.target
                )));
                self.emit_tool_result(session_id, &call_id, agent_id, name, &blocked, &started);
                return blocked;
            }
        }
        // 工具或 hook 跨过执行边界前必须先保存关联；失败不能继续产生效果。
        let effect = if self.hooks.pre_tool.is_empty() && self.hooks.post_tool.is_empty() {
            crate::execution_actions::action_effect(name, args)
        } else {
            crate::execution_actions::ActionEffect::MayWrite
        };
        let mut action = match self.action_root(session_id).and_then(|root| {
            crate::execution_actions::ActionGuard::begin_rooted(
                self.store.clone(),
                session_id,
                &call_id,
                name,
                effect,
                root,
            )
        }) {
            Ok(action) => action,
            Err(error) => {
                let blocked = result_redactor.result(ToolResult::err(format!(
                    "动作开始边界保存失败，未执行：{error}"
                )));
                self.emit_tool_result(session_id, &call_id, agent_id, name, &blocked, &started);
                return blocked;
            }
        };
        // preTool 钩子：非零退出即拦截（返回原因给模型，计入审计）
        if !self.hooks.pre_tool.is_empty() {
            let args_json =
                serde_json::to_string(&super::redact::redact_json(args)).unwrap_or_default();
            let short_args: String = args_json.chars().take(4000).collect();
            let root = self.workspace_for_session(session_id);
            let root_s = root.display().to_string();
            for h in self.hooks.pre_tool.clone() {
                let (ok, out) = run_hook_command(
                    &h,
                    &root,
                    &[
                        ("EXM_HOOK", "pre_tool"),
                        ("EXM_TOOL", name),
                        ("EXM_AGENT", agent_id),
                        ("EXM_ARGS", &short_args),
                        ("EXM_WORKSPACE", &root_s),
                    ],
                );
                if !ok {
                    let why = if out.trim().is_empty() {
                        h.clone()
                    } else {
                        out.clone()
                    };
                    let mut blocked =
                        result_redactor.result(ToolResult::err(format!("preTool 钩子拦截：{why}")));
                    if let Err(error) = action.finish(false) {
                        blocked = result_redactor.result(ToolResult::err(error.to_string()));
                    }
                    if let Err(e) = self.store.audit_tool_ex(
                        agent_id,
                        name,
                        args,
                        "preTool 钩子拦截",
                        started.elapsed().as_millis() as u64,
                        false,
                    ) {
                        eprintln!("[audit] 审计落库失败：{}", e);
                    }
                    self.emit_tool_result(session_id, &call_id, agent_id, name, &blocked, &started);
                    return blocked;
                }
            }
        }

        let mut research_web_call = None;
        let mut result = match ToolName::parse(name) {
            Some(tool) => {
                if !allowlist.contains(&tool) {
                    ToolResult::err(format!("工具 {} 不在本节点放行白名单内", tool.key()))
                } else if tool == ToolName::AgentManage
                    && self
                        .registry
                        .active_group_meta()
                        .and_then(|m| m.primary)
                        .as_deref()
                        != Some(agent_id)
                {
                    // 纵深防御：allowlist 注入之外再校验调用者身份
                    ToolResult::err("agent_manage 仅限激活组主智能体使用")
                } else if tool == ToolName::Computer {
                    self.tool_computer(agent_id, session_id, args).await
                } else if tool == ToolName::Terminal {
                    self.with_terminal_request_evidence(
                        session_id,
                        &call_id,
                        args,
                        self.tool_terminal(agent_id, session_id, args),
                    )
                    .await
                } else if tool == ToolName::Programmatic {
                    // 有界程序化组合（5.2）：需要 allowlist 做子调用授权面
                    // （dispatch 无该参数——在此前置路由）
                    self.tool_programmatic(agent_id, session_id, allowlist, args)
                        .await
                } else if tool == ToolName::Spawn {
                    // 子任务只能收窄不能扩权（capability-parity 5.5）：请求白名单
                    // 与父 allowlist 求交后传给执行器
                    self.tool_spawn(allowlist, agent_id, session_id, args).await
                } else if tool == ToolName::ContextCompact {
                    match self.tool_context_compact(agent_id, session_id, args).await {
                        Ok(result) => result,
                        Err(error) => {
                            let _ = TOOL_EXECUTION_ERROR.try_with(|slot| {
                                slot.borrow_mut().get_or_insert(error);
                            });
                            ToolResult::err("压缩执行或提交未确认，已停止本次调用，请勿自动重试")
                        }
                    }
                } else if matches!(tool, ToolName::ContextView | ToolName::ContextPrune) {
                    if !self
                        .context_experiments()
                        .is_some_and(|experiments| experiments.context_pruning)
                    {
                        ToolResult::err("contextPruning未开启或原路由未装配")
                    } else {
                        match crate::context_pruning::execution::tool(
                            &self.store,
                            agent_id,
                            session_id,
                            name,
                            args,
                        ) {
                            Ok(value) => ToolResult::ok(value.to_string()),
                            Err(error) => ToolResult::err(error.to_string()),
                        }
                    }
                } else if matches!(tool, ToolName::WebSearch | ToolName::WebFetch) {
                    let call = super::research_evidence::WebCall::new(session_id, &call_id, tool);
                    let result = if tool == ToolName::WebSearch {
                        call.scope_boxed(Box::pin(self.tool_web_search(args))).await
                    } else {
                        call.scope_boxed(Box::pin(self.tool_web_fetch(args))).await
                    };
                    research_web_call = Some(call);
                    result
                } else {
                    self.dispatch(agent_id, session_id, tool, args).await
                }
            }
            // 非内置名：会话级注入（视频观看会话）→ 动态命名空间工具（T3 内置插件）→ 声明式自定义工具
            None => {
                if let Some(target) = &plugin_command {
                    if crate::plan::is_plan_mode(session_id) {
                        ToolResult::err("计划模式不直接执行效果未分类的插件工具")
                    } else if crate::round_trace::is_cancelled(session_id) {
                        ToolResult::err("本轮已被用户停止，拒绝迟到插件命令")
                    } else {
                        match self.plugin_command_binding(agent_id, name, target) {
                            Ok(PluginCommandBinding::Declarative(tool)) => {
                                self.run_custom(agent_id, session_id, &tool, args).await
                            }
                            Ok(PluginCommandBinding::Process(provider)) => {
                                match provider.call_tool_output(name, args) {
                                    Ok(result) => self.mcp_content_result(
                                        session_id,
                                        name,
                                        result,
                                        &result_redactor,
                                    ),
                                    Err(_) => ToolResult::err("插件进程工具未成功执行"),
                                }
                            }
                            Ok(PluginCommandBinding::Builtin(exec)) => {
                                let out = exec(agent_id, session_id, args.clone()).await;
                                self.dynamic_result(session_id, out)
                            }
                            Err(_) => ToolResult::err("插件命令的工具授权或运行依赖已改变"),
                        }
                    }
                // 普通工具调用继续按会话级注入优先（视频观看会话等）。
                } else if let Some((spec, exec)) = self.session_tool(session_id, name) {
                    if crate::plan::is_plan_mode(session_id)
                        && !extension_effect_allowed_in_plan(name, args)
                    {
                        ToolResult::err("计划模式不直接执行效果未分类的扩展工具")
                    } else if spec.visible_to(agent_id) {
                        let out = exec(agent_id, session_id, args.clone()).await;
                        self.dynamic_result(session_id, out)
                    } else {
                        ToolResult::err(format!(
                            "工具 {name} 未对本个体开放（插件工具的 agents 未包含 {agent_id}）"
                        ))
                    }
                } else if let Some((spec, exec)) = self.dynamic_tool(name) {
                    // 动态表（T3 内置插件全局注册面）
                    if crate::plan::is_plan_mode(session_id)
                        && !extension_effect_allowed_in_plan(name, args)
                    {
                        ToolResult::err("计划模式不直接执行效果未分类的扩展工具")
                    } else if spec.visible_to(agent_id) {
                        let out = exec(agent_id, session_id, args.clone()).await;
                        self.dynamic_result(session_id, out)
                    } else {
                        ToolResult::err(format!(
                            "工具 {name} 未对本个体开放（插件工具的 agents 未包含 {agent_id}）"
                        ))
                    }
                } else {
                    // 查找顺序：config CustomTool 先于插件工具（先注册者胜）；
                    // 进程插件运行时工具最后（T2 握手发现面）
                    let found = self
                        .custom
                        .iter()
                        .find(|c| c.name == name)
                        .cloned()
                        .or_else(|| {
                            self.plugin_tools
                                .read()
                                .iter()
                                .find(|c| c.name == name)
                                .cloned()
                        });
                    match found {
                        Some(_ct) if crate::plan::is_plan_mode(session_id) => {
                            ToolResult::err("计划模式不直接执行效果未分类的扩展工具")
                        }
                        Some(ct) if ct.visible_to(agent_id) => {
                            self.run_custom(agent_id, session_id, &ct, args).await
                        }
                        Some(_) => ToolResult::err(format!(
                            "工具 {name} 未对本个体开放（自定义工具的 agents 未包含 {agent_id}）"
                        )),
                        None => {
                            // 进程插件运行时工具（T2）：转发到 provider（supervisor → 子进程）
                            let found = self
                                .plugin_runtime_tools
                                .read()
                                .values()
                                .filter(|p| p.ready())
                                .find_map(|p| {
                                    let spec =
                                        p.tool_specs().into_iter().find(|c| c.name == name)?;
                                    Some((p.clone(), spec))
                                });
                            match found {
                                Some((_, spec)) if !spec.visible_to(agent_id) => ToolResult::err(
                                    format!(
                                        "工具 {name} 未对本个体开放（插件工具的 agents 未包含 {agent_id}）"
                                    ),
                                ),
                                Some((_, _))
                                    if crate::plan::is_plan_mode(session_id)
                                        && !extension_effect_allowed_in_plan(name, args) =>
                                {
                                    ToolResult::err("计划模式不直接执行效果未分类的扩展工具")
                                }
                                Some((p, _)) => match p.call_tool_output(name, args) {
                                    Ok(result) => self.mcp_content_result(session_id, name, result, &result_redactor),
                                    Err(e) => ToolResult::err(format!("插件工具执行失败：{e}")),
                                },
                                // 内建视频工具的注册随通道回收；残留下发调用应说明能力缺口，
                                // 而不是暗示名字拼错。此处只返回失败，不恢复工具或切换提供者。
                                None if matches!(name, "video__summary" | "video__subtitle" | "video__danmaku"
                                    | "video__comments" | "video__uploader" | "video__related"
                                    | "video__search" | "video__shots" | "video__act") => ToolResult::err(format!(
                                        "视频工具 {name} 当前不可用：未配置支持该工具的视频通道，或视频插件/通道已停用"
                                    )),
                                None => ToolResult::err(format!("未知工具：{name}")),
                            }
                        }
                    }
                }
            }
        };
        if let Some(target) = &plugin_command {
            result.output = target.redact_result(&result.output);
            result.error = result
                .error
                .as_deref()
                .map(|error| target.redact_result(error));
        }
        result = result_redactor.result(result);
        let terminal_op = (name == ToolName::Terminal.key())
            .then(|| args.get("op").and_then(|v| v.as_str()))
            .flatten();
        let structured_page =
            terminal_op == Some("poll") && super::terminal_output::wants_output_page(args);
        // 后台日志已经在受限存储内；查询不再向工作区复制日志，分页也必须保留完整 JSON。
        let result = if matches!(terminal_op, Some("poll" | "list" | "kill")) {
            result
        } else {
            self.spill_if_large(name, result)
        };
        // postTool 钩子：仅留痕（失败不改变工具结果，但会追加到输出末尾提示）
        let mut result = result;
        if !self.hooks.post_tool.is_empty() {
            let mut page_warning = None;
            let root = self.effective_root();
            let root_s = root.display().to_string();
            let ok_s = if result.ok { "true" } else { "false" };
            let preview: String = if result.ok {
                result.output.chars().take(4000).collect()
            } else {
                result
                    .error
                    .clone()
                    .unwrap_or_default()
                    .chars()
                    .take(4000)
                    .collect()
            };
            for h in self.hooks.post_tool.clone() {
                let (hook_ok, out) = run_hook_command(
                    &h,
                    &root,
                    &[
                        ("EXM_HOOK", "post_tool"),
                        ("EXM_TOOL", name),
                        ("EXM_AGENT", agent_id),
                        ("EXM_TOOL_OK", ok_s),
                        ("EXM_OUTPUT", &preview),
                        ("EXM_WORKSPACE", &root_s),
                    ],
                );
                if !hook_ok {
                    if structured_page && result.ok {
                        page_warning.get_or_insert_with(|| {
                            super::redact_str(&out)
                                .chars()
                                .take(300)
                                .collect::<String>()
                        });
                        continue;
                    }
                    let tail = format!(
                        "\n[postTool 钩子失败] {}",
                        out.chars().take(300).collect::<String>()
                    );
                    if result.ok {
                        result.output.push_str(&tail);
                    } else if let Some(e) = result.error.as_mut() {
                        e.push_str(&tail);
                    }
                }
            }
            if let Some(warning) = page_warning {
                if let Ok(serde_json::Value::Object(mut page)) =
                    serde_json::from_str(&result.output)
                {
                    page.insert("postToolWarning".into(), serde_json::Value::String(warning));
                    result.output = serde_json::Value::Object(page).to_string();
                }
            }
        }
        result = result_redactor.result(result);
        if let Err(error) = action.finish(result.ok) {
            result = result_redactor.result(ToolResult::err(error.to_string()));
        }
        if let Some(call) = research_web_call {
            call.finish(result.ok, &result_redactor);
        }
        let summary = if result.ok {
            result.output.chars().take(200).collect::<String>()
        } else {
            result
                .error
                .clone()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect()
        };
        if let Err(e) = self.store.audit_tool_ex(
            agent_id,
            name,
            args,
            &summary,
            started.elapsed().as_millis() as u64,
            result.ok,
        ) {
            eprintln!("[audit] 审计落库失败：{}", e);
        }
        // 轮次过程轨迹：与 execute_mcp 一致,内置/自定义工具执行同样随收束落盘到最终消息
        crate::round_trace::push_tool(
            session_id,
            crate::round_trace::ToolCallRecord {
                call_id: call_id.clone(),
                agent_id: agent_id.to_string(),
                tool: name.to_string(),
                args: super::redact::redact_json(args),
                ok: result.ok,
                duration_ms: started.elapsed().as_millis() as u64,
                summary,
            },
        );
        self.emit_tool_result(session_id, &call_id, agent_id, name, &result, &started);
        result
    }

    /// 工具执行事件（result）：状态 / 耗时 / 摘要 / 图像清单——渠道据此渲染工具卡与截图预览
    pub(crate) fn emit_tool_result(
        &self,
        session_id: &str,
        call_id: &str,
        agent_id: &str,
        name: &str,
        result: &ToolResult,
        started: &Instant,
    ) {
        let text = if result.ok {
            result.output.clone()
        } else {
            result.error.clone().unwrap_or_default()
        };
        // 插件归因（与 tool.call 对称；非插件工具为 null 不占字段语义）
        let plugin_attr = crate::plugin::parse_namespaced(name)
            .map(|p| serde_json::json!(p.0))
            .unwrap_or(serde_json::Value::Null);
        self.emit_and_persist(CoreEvent {
            kind: "tool.result".into(),
            session_id: session_id.to_string(),
            payload: serde_json::json!({
                "callId": call_id, "agentId": agent_id, "tool": name,
                "ok": result.ok,
                "durationMs": started.elapsed().as_millis() as u64,
                "summary": text.chars().take(400).collect::<String>(),
                "images": result.images,
                "plugin": plugin_attr,
            }),
        });
        // 历史回放可见工具的成败与耗时摘要（不止「开始了」）——落库在 emit_and_persist 内完成
    }

    /// 结果超阈值时全文落盘并回填「摘要 + 路径 + 行数」，供模型按需用 read 取回。
    /// 阈值 0 = 关闭（仅按工具自身的截断）。
    pub(crate) fn spill_if_large(&self, name: &str, result: ToolResult) -> ToolResult {
        let limit = self.security.tool_output_spill_chars;
        if limit == 0 {
            return result;
        }
        let (text, is_err) = if result.ok {
            (result.output.clone(), false)
        } else {
            (result.error.clone().unwrap_or_default(), true)
        };
        if text.chars().count() <= limit {
            return result;
        }
        let root = self.effective_root();
        let dir = root.join(".exmachina").join("tool-output");
        if std::fs::create_dir_all(&dir).is_err() {
            return result;
        }
        let stamp = crate::types::now_iso().replace([':', '-'], "");
        let file = dir.join(format!("{stamp}-{name}.txt"));
        if std::fs::write(&file, &text).is_err() {
            return result;
        }
        let lines = text.lines().count();
        let head: String = text.chars().take(4000).collect();
        let rel = file
            .strip_prefix(&root)
            .map(|p| p.display().to_string().replace('\\', "/"))
            .unwrap_or_else(|_| file.display().to_string());
        let note = format!(
            "{head}\n\n…（结果共 {total} 字符 / {lines} 行，已截断）\n完整内容已落盘：{rel}\n可用 read 工具按 offset/limit 分段读取。",
            total = text.chars().count()
        );
        let mut spilled = if is_err {
            ToolResult::err(note)
        } else {
            ToolResult::ok(note)
        };
        // 文本结果超限不能丢掉同一工具调用携带的真实图像附件；否则
        // runtime 只会看到“已落盘”的文字而无法把图片传给视觉模型。
        spilled.images = result.images;
        spilled
    }

    pub(crate) async fn dispatch(
        &self,
        agent_id: &str,
        session_id: &str,
        tool: ToolName,
        args: &serde_json::Value,
    ) -> ToolResult {
        match tool {
            ToolName::Read => self.tool_read(args),
            ToolName::Edit => self.tool_edit(session_id, args),
            ToolName::Patch => self.tool_patch(session_id, args),
            ToolName::Grep => self.tool_grep(args),
            ToolName::Glob => self.tool_glob(args),
            ToolName::Filesystem => self.tool_fs(session_id, args),
            ToolName::Terminal => self.tool_terminal(agent_id, session_id, args).await,
            ToolName::WebSearch => self.tool_web_search(args).await,
            ToolName::WebFetch => self.tool_web_fetch(args).await,
            ToolName::AgentManage => self.tool_agent_manage(args),
            ToolName::Schedule => self.tool_schedule(args),
            ToolName::Browser => self.tool_browser(session_id, args).await,
            ToolName::Computer => self.tool_computer(agent_id, session_id, args).await,
            ToolName::MemoryRead => self.tool_memory_read(agent_id, session_id, args),
            ToolName::MemoryWrite => {
                self.tool_memory_write_with_graph(agent_id, session_id, args)
                    .await
            }
            ToolName::MemoryLink => self.tool_memory_link(agent_id, session_id, args),
            ToolName::Git => self.tool_git(agent_id, session_id, args).await,
            ToolName::Sessions => self.tool_sessions(agent_id, session_id, args).await,
            ToolName::SkillManage => self.tool_skill_manage(agent_id, session_id, args),
            ToolName::SkillRead => self.tool_skill_read(agent_id, session_id, args),
            ToolName::Todo => self.tool_todo(session_id, args),
            ToolName::Speech => self.tool_speech(session_id, args).await,
            ToolName::DeviceAudioPlay | ToolName::DeviceCameraCapture => {
                self.tool_device(agent_id, session_id, tool, args).await
            }
            ToolName::ImageGen => self.tool_image_gen(session_id, args).await,
            ToolName::Programmatic => {
                // allowlist 在 execute_named_inner 层传入（dispatch 无该参数）；
                // 此分支不会到达——见 execute_named_inner 的前置路由
                self.tool_programmatic(agent_id, session_id, &[], args)
                    .await
            }
            ToolName::Spawn => {
                // dispatch 无 allowlist 参数：此兜底分支传空父面 = 默认只读子任务
                self.tool_spawn(&[], agent_id, session_id, args).await
            }
            ToolName::RenderChart => self.tool_render_chart(session_id, args).await,
            ToolName::ResearchReport => self.tool_research_report(agent_id, session_id, args).await,
            ToolName::KnowledgeWrite => self.tool_knowledge_write(agent_id, session_id, args).await,
            ToolName::KnowledgeRead => self.tool_knowledge_read(agent_id, session_id, args).await,
            ToolName::MetaObserve | ToolName::MetaPropose | ToolName::MetaBuild => {
                self.tool_meta(agent_id, session_id, tool, args).await
            }
            ToolName::ContextCompact => unreachable!("context_compact 在 execute_named 预分发"),
            ToolName::ContextView | ToolName::ContextPrune => {
                unreachable!("片段工具在execute_named预分发")
            }
        }
    }

    /// 审批闸门是否开启（risky/always）——白名单外命令转人工审批；off 档直接拒绝
    pub fn is_approval_gated(&self) -> bool {
        matches!(self.security.exec_approval.as_str(), "risky" | "always")
    }
}
