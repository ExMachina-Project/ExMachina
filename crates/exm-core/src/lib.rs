#![recursion_limit = "256"]
//! EXMACHINA 核心运行时（Rust）
//!
//! 组成：Store(SQLite) → MessageBus(全连结) → LocalRegistry(个体注册表)
//!      → LlmProvider(OpenAI 兼容 / Mock) → ToolGateway → AgentRuntime → Orchestrator
//!
//! 集群兼容：Bus / Registry / Scheduler 均为接口或可替换实现；
//! 单体实现先行，替换为分布式实现时上层业务零改动。

pub mod autonomy;
pub mod browser;
pub mod budget;
pub mod bus;
pub mod capabilities;
pub mod chat_flow;
pub mod collaboration;
pub mod command;
mod command_extensions;
pub mod command_service;
pub mod compaction;
pub mod computer;
pub mod config;
pub mod config_schema;
pub mod connections;
pub mod context_files;
pub mod context_pruning;
pub mod cron;
pub mod device;
pub mod exec_backend;
pub mod execution_actions;
pub mod execution_context;
pub mod fsdb;
pub mod image_stash;
pub mod inbox_stash;
pub mod instruction_memory;
pub mod knowledge;
pub mod learning_candidates;
pub mod mcp;
pub mod mcp_server;
pub mod media_delivery;
pub mod memory;
pub mod meta;
pub mod model_routing;
pub mod nexus;

pub(crate) mod core;
pub mod orchestrator;
pub mod parse;
pub mod patch;
pub mod peer;
pub mod plan;
pub mod plugin;
pub mod provider;
pub mod registry;
pub mod remote;
pub mod round_trace;
pub mod runtime;
pub mod session_origin;
pub(crate) mod skill_selection;
pub mod store;
pub mod store_sqlite;
pub mod task;
pub mod task_queue;
pub mod todo;
pub mod tools;
pub mod trajectory;
pub mod trash;
pub mod types;
pub mod workflow;
pub mod workspace;

#[cfg(test)]
#[allow(dead_code)]
#[path = "../tests/support/agent_acceptance.rs"]
mod acceptance_fixture;

use crate::bus::{InProcessBus, MessageBus};
use crate::config::ExmConfig;
use crate::cron::CronStore;
use crate::memory::MemoryStore;
use crate::orchestrator::{Orchestrator, ORCHESTRATOR_ID};
use crate::provider::{
    FailoverState, LlmProvider, MockLlmProvider, ModelPool, OpenAiCompatibleProvider,
    UnconfiguredProvider,
};
use crate::registry::LocalRegistry;
use crate::runtime::AgentRuntime;
use crate::store::Store;
use crate::tools::ToolGateway;
use crate::types::*;
use parking_lot::{Mutex, RwLock};
use std::sync::Arc;
use tokio::sync::broadcast;

/// 自主记忆摘要提示词（experiments.autoMemoryDigest，9.1）：单次非流式归纳。
/// 输出契约：第一行一句话主题，随后 ≤300 字要点（目标/关键结论/未决事项）。
const DIGEST_SYSTEM_PROMPT: &str = "你是会话记忆归纳器【自主记忆摘要】。把给定会话转录归纳为一条可长期检索的记忆：第一行一句话主题（≤40 字），随后不超过 300 字的要点（目标、关键结论、决策、未决事项）。只输出记忆正文，不要任何前后缀与解释。";

/// Auto Agent 运行态（实验性）：空转连续次数（退避用）+ 上次 Eval 的分钟键
#[derive(Debug, Default)]
pub struct AutoAgentState {
    idle_streak: u32,
    last_tick_minute: i64,
}

/// Meta Agent 巡检态（实验性 experiments.metaAgent）：独立于 Auto Agent 的
/// tick 状态（周期互不干扰）
pub struct MetaAgentState {
    pub last_tick_minute: i64,
}

/// 非中断 steering 的 admission 结果。`Running` 表示文本已进入当前轮次的
/// 安全检查点暂存；`Idle` 表示没有正在运行的轮次，调用方应按普通输入启动。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteeringAdmission {
    Running,
    Idle,
}

type GatewayDynamicRebinder = Arc<dyn Fn(&Core) + Send + Sync>;

/// 核心句柄：所有渠道（CLI / Gateway / 未来桌面端）共用同一实例。
///
/// # 方法分布图（Core 领域拆分，codebase-refactor）
///
/// `impl Core` 按域分布在多个文件（同 crate 同 struct 多 impl 块），组合根留本文件：
/// - `core/sessions.rs`：会话域——create/list/search/delete/undo/edit_resend/fork/
///   stop/pin/archive/checkpoints/snapshots/tokens/usage/turn 快照/session_scope
/// - `core/approvals.rs`：审批域——approval_list/get/decide(_scoped)/grant_session/
///   session_grants/request_git_approval/approval_locks
/// - `core/memory.rs`：记忆域——memory_*（recall/remember/list/stats/pin/forget/
///   reindex/decay/digest）、render_memory_md/compact_memory_md、persona_*
/// - `core/identity.rs`：通道身份与流绑定——identity_*/identities/pairing_*/
///   issue_pairing/redeem/flow_*/channel_flow*/bind_flow/ensure_flow/touch_flow
/// - `core/skills.rs`：技能域——skills/add_skill/import_skill_md/export_skill_md/
///   record_skill_use/remove_skill
/// - `core/plugins.rs`：插件域——plugins()/plugin_install/update/uninstall
/// - `core/autonomy.rs`：实验体调度——auto_agent_tick/meta_agent_tick/
///   memory_digest_session/run_cron_job/run_event_prompt
/// - `lib.rs`（本文件）：组合根——struct 定义、create/with_config/apply_config、
///   chat/chat_scoped(_origin)（跨域粘合）、emit_*、build_orchestrator、
///   session_send_exec、attach_* 注入点、orchestrator()/config()/subscribe()
/// - 注册表转发（agents/groups/playbooks 等对 registry 的薄转发）留本文件
///   （一行转发的聚合视图，拆散反而破坏「Core 是唯一门面」契约）
pub struct Core {
    pub bus: Arc<dyn MessageBus>,
    pub registry: Arc<LocalRegistry>,
    pub store: Arc<Store>,
    pub memory: Arc<MemoryStore>,
    pub knowledge: Arc<crate::knowledge::KnowledgeStore>,
    pub events: broadcast::Sender<CoreEvent>,
    /// 实验性物理设备注册表与运行态服务；与远程 Nexus links 分离。
    pub device_service: Arc<crate::device::DeviceService>,
    pub(crate) execution_backend_ledger: Arc<crate::exec_backend::ledger::BackendJobLedger>,
    /// 当前写宿主的独立后端验证登记；不从配置、远端Ready或旧作业账本恢复。
    pub(crate) execution_backend_registrations: crate::exec_backend::HostBackendRegistrations,
    pub media_delivery: Arc<crate::media_delivery::MediaDeliveryService>,
    /// 统一连接层的本地登记与不透明凭据引用；不包含来源配置或执行授权。
    pub connection_registrations:
        Arc<crate::connections::registration_store::ConnectionRegistrationStore>,
    pub cron: Arc<CronStore>,
    /// Auto Agent 运行态（实验性 experiments.autoAgent）：空转计数 + 上次 tick 分钟
    auto_state: parking_lot::RwLock<AutoAgentState>,
    meta_state: parking_lot::RwLock<MetaAgentState>,
    /// Accepted in-process collaboration turns. Durable history is stored separately.
    collaboration_runs: Mutex<std::collections::HashMap<String, String>>,
    /// 聊天流未读计数（流粒度，内存态）：智能体在流绑定会话产出回复且用户未打开
    /// 该会话时累积；打开即清零。未读是瞬时 UI 状态，重启归零合理（D5 单一事实源）。
    flow_unread: parking_lot::Mutex<std::collections::HashMap<String, u32>>,
    /// 一次性标记（agent-budget-audit 内联提示去重等）：key → 已置位。
    /// 进程内存态；key 由调用方自带语义前缀与生命周期（会话删除不清理——
    /// 预算提示「每进程每会话一次」符合预期）。
    once_flags: parking_lot::Mutex<std::collections::HashSet<String>>,
    /// 审批决定互斥（竞态 P1-1）：审批 id → 执行锁。decide 全程 try_lock 占位，
    /// 双击/多端并发时第二击等先到者收束后返回最新单据（先到者代执行语义），
    /// 命令只执行一次。锁条目不清理（审批单量有限，内存开销可忽略）。
    approval_locks:
        parking_lot::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 会话级审批授权（approval-ergonomics）：会话 → {命令前缀 → ()}。
    /// 「本会话允许」档批准时写入；内存态（重启即清）、随会话删除清理。
    /// 红线：[root] 提权单与破坏性命令永不入表（写入侧校验）。
    session_grants: parking_lot::Mutex<
        std::collections::HashMap<String, std::collections::HashMap<String, ()>>,
    >,
    /// 自引用弱句柄（approval-ergonomics）：attach_session_grant_probe 首次注入后
    /// 缓存；orchestrator 重建路径（rebind_plugin_tools）用它重挂授权探针。
    self_weak: parking_lot::RwLock<Option<std::sync::Weak<Core>>>,
    /// MCP 服务器池（与 Orchestrator 内工具网关共用同一实例）
    mcp: Arc<crate::mcp::McpRegistry>,
    /// 远程执行器（工作者池；网关在 serve 时注入）
    remote: parking_lot::RwLock<Option<Arc<dyn crate::remote::RemoteExecutor>>>,
    /// 插件管理器（plugins/ 目录装载 + 注册面）
    plugins: parking_lot::RwLock<Arc<crate::plugin::PluginManager>>,
    /// Gateway builtin/plugin supervisors are started at most once per Core.
    gateway_plugins_started: std::sync::atomic::AtomicBool,
    /// 视频动作代发执行器（video__act 审批批准后回调；网关侧注入）
    video_act_executor: parking_lot::RwLock<Option<crate::types::VideoActExecutor>>,
    /// Gateway-owned dynamic tools that must survive an orchestrator rebuild.
    /// The executor is retained only as an in-process closure; no request data
    /// or credentials are persisted here.
    dynamic_tool_bindings: parking_lot::RwLock<
        std::collections::BTreeMap<
            String,
            (crate::config::CustomTool, crate::tools::DynamicToolExec),
        >,
    >,
    gateway_dynamic_rebinder: parking_lot::RwLock<Option<GatewayDynamicRebinder>>,
    orchestrator: RwLock<Arc<Orchestrator>>,
    config: Arc<RwLock<Arc<ExmConfig>>>,
    /// 热更新串行准入；不能让正在关闭连接的更新被另一份旧配置抢先重新开启。
    config_apply_lock: tokio::sync::Mutex<()>,
}

/// 本机读改写配置的原快照已失效；拒绝发生在首次保存/撤权前，不重基旧授权。
#[derive(Debug, thiserror::Error)]
#[error("config_revision_conflict：配置或设备授权已变化；请显式重读并重新确认，不重放旧保存")]
pub struct ConfigRevisionConflict;

#[cfg(test)]
mod profile_commit_tests;

/// 跨会话投递执行器工厂：闭包持 Weak<Core>，避免 tools ↔ orchestrator ↔ Core 成环。
fn session_send_exec(weak: std::sync::Weak<Core>) -> crate::tools::SessionSendExec {
    std::sync::Arc::new(move |target, text, origin, wait| {
        let weak = weak.clone();
        Box::pin(async move {
            let Some(core) = weak.upgrade() else {
                anyhow::bail!("Core 已释放");
            };
            let run = async move {
                core.chat_scoped_origin(
                    &target,
                    &text,
                    crate::types::ToolScope::Tools,
                    Some(&origin),
                )
                .await
            };
            if wait {
                run.await.map(|_| "目标会话已完成本轮".to_string())
            } else {
                tokio::spawn(run);
                Ok("已投递（目标会话异步执行）".to_string())
            }
        })
    })
}

fn pending_approval_canceller(
    weak: std::sync::Weak<Core>,
) -> crate::tools::PendingApprovalCanceller {
    Arc::new(move |session_id: &str| {
        weak.upgrade()
            .map(|core| core.cancel_pending_approvals(session_id))
            .unwrap_or(0)
    })
}

// 初次装配和配置重建共用同一个凭据事实源。
fn bind_plugin_credentials(gateway: &ToolGateway, config: &Arc<RwLock<Arc<ExmConfig>>>) {
    let config = config.clone();
    gateway.set_plugin_credentials_resolver(Box::new(move |pid, key| {
        config
            .read()
            .plugins
            .credentials
            .get(pid)
            .and_then(|keys| keys.get(key))
            .cloned()
    }));
}

fn should_announce_preparation(text: &str) -> bool {
    let text = text.trim();
    text.chars().count() >= 80
        || [
            "帮我修复",
            "请修复",
            "修复",
            "实现",
            "重构",
            "开发",
            "调查",
            "分析",
            "研究",
            "排查",
            "编写",
            "写一个",
            "完善",
            "迁移",
            "部署",
            "验证",
            "测试",
            "整理",
            "梳理",
            "设计",
            "更新",
            "创建",
            "配置",
            "生成",
            "改进",
            "补全",
            "升级",
        ]
        .iter()
        .any(|verb| text.contains(verb))
}

fn preparation_message(text: &str) -> String {
    let summary: String = text
        .lines()
        .next()
        .unwrap_or(text)
        .trim()
        .chars()
        .take(48)
        .collect();
    if summary.is_empty() {
        "我先检查当前会话上下文和可用约束，再开始处理。".into()
    } else {
        format!("准备处理「{summary}」：我先检查当前会话上下文和约束，再执行并验证结果。")
    }
}

impl Core {
    pub fn create(workspace_root: impl AsRef<std::path::Path>) -> anyhow::Result<Self> {
        Self::with_config(ExmConfig::load(workspace_root))
    }

    pub fn with_config(mut cfg: ExmConfig) -> anyhow::Result<Self> {
        cfg.require_model_compaction_runtime()?;
        cfg.experiments.validate_context_policy()?;
        cfg.experiments.connection_fabric.validate()?;
        cfg.renew_llm_profile_revisions(None);
        let store = Arc::new(Store::open(&cfg.data_dir)?);
        let execution_backend_ledger = Arc::new(
            crate::exec_backend::ledger::BackendJobLedger::open(store.clone()),
        );
        let media_delivery = Arc::new(crate::media_delivery::MediaDeliveryService::open(
            store.clone(),
        ));
        crate::instruction_memory::InstructionStore::open(&store)?
            .configure(cfg.experiments.instruction_memory)?;
        let memory = Arc::new(MemoryStore::open(&cfg.data_dir)?);
        let knowledge = Arc::new(crate::knowledge::KnowledgeStore::open(&cfg.data_dir)?);
        let cron = Arc::new(CronStore::open(&cfg.data_dir)?);
        let connection_registrations = Arc::new(
            crate::connections::registration_store::ConnectionRegistrationStore::open(
                &cfg.data_dir,
            )?,
        );
        let auto_state = parking_lot::RwLock::new(AutoAgentState::default());
        let registry = Arc::new(LocalRegistry::new(&cfg.agents_dir)?);
        let bus: Arc<dyn MessageBus> = Arc::new(InProcessBus::new());
        let (events, _rx) = broadcast::channel(8192);
        let device_service = Arc::new(crate::device::DeviceService::new(
            cfg.experiments.device_connectivity.clone(),
            cfg.nexus.devices.clone(),
            events.clone(),
        )?);
        device_service.bind_audit_store(store.clone());
        device_service.restore_wifi_adapters()?;
        // 注册无副作用的宿主探测入口；真正的发现只有显式请求且实验开关开启后才会触发。
        device_service
            .register_adapter(Arc::new(crate::device::BluetoothAdapter::host_default()))?;
        let mcp_handle = crate::mcp::McpRegistry::shared();
        mcp_handle.configure(&cfg.mcp_servers);
        // 插件装载：plugins/ 目录扫描 + builtin 静态注册（exm-gateway 在 create 后补 video）
        let plugins = Arc::new(crate::plugin::PluginManager::new(
            cfg.workspace_root.join("plugins"),
        ));
        plugins.load_all(&cfg.plugins.state);
        // 收编既有机制为虚拟插件（管理面呈现；执行面零变化 = 零迁移）
        plugins.register_virtual("custom-tools", !cfg.tools.custom.is_empty());
        plugins.register_virtual(
            "builtin-resources",
            cfg.workspace_root.join("entities/skills").is_dir(),
        );
        let orchestrator = Arc::new(build_orchestrator(
            &cfg,
            &store,
            &registry,
            &events,
            &memory,
            &knowledge,
            Some(mcp_handle.clone()),
            None,
            Some(cron.clone()),
        )?);
        // All auxiliary tools resolve the executing agent's model policy. Weak references avoid cycles.
        orchestrator.bind_model_tools();
        orchestrator
            .tools
            .bind_device_service(device_service.clone());
        // 回接：插件声明式工具并入工具网关（custom 执行链全套复用）。
        // ToolGateway 构建在 build_orchestrator 内，此处经 orchestrator.tools 追加。
        {
            let plugin_tools: Vec<_> = plugins
                .declarative_tools()
                .into_iter()
                .map(|(_, _, t)| t)
                .collect();
            if !plugin_tools.is_empty() {
                let orch = orchestrator.clone();
                let gateway = orch.tools.clone();
                gateway.append_plugin_tools(plugin_tools);
            }
        }
        let config_shared: Arc<RwLock<Arc<ExmConfig>>> =
            Arc::new(RwLock::new(Arc::new(cfg.clone())));
        bind_plugin_credentials(&orchestrator.tools, &config_shared);

        Ok(Core {
            bus,
            registry,
            store,
            memory,
            knowledge,
            events,
            device_service,
            execution_backend_ledger,
            execution_backend_registrations: crate::exec_backend::HostBackendRegistrations::new(),
            media_delivery,
            connection_registrations,
            cron,
            auto_state,
            meta_state: parking_lot::RwLock::new(MetaAgentState {
                last_tick_minute: 0,
            }),
            collaboration_runs: Mutex::default(),
            flow_unread: parking_lot::Mutex::new(std::collections::HashMap::new()),
            once_flags: parking_lot::Mutex::new(std::collections::HashSet::new()),
            approval_locks: parking_lot::Mutex::new(std::collections::HashMap::new()),
            session_grants: parking_lot::Mutex::new(std::collections::HashMap::new()),
            self_weak: parking_lot::RwLock::new(None),
            mcp: mcp_handle.clone(),
            remote: parking_lot::RwLock::new(None),
            plugins: parking_lot::RwLock::new(plugins),
            gateway_plugins_started: std::sync::atomic::AtomicBool::new(false),
            video_act_executor: parking_lot::RwLock::new(None),
            dynamic_tool_bindings: parking_lot::RwLock::new(std::collections::BTreeMap::new()),
            gateway_dynamic_rebinder: parking_lot::RwLock::new(None),
            config_apply_lock: tokio::sync::Mutex::new(()),
            orchestrator: RwLock::new(orchestrator),
            config: config_shared,
        })
    }

    /// 装配会话授权查询（approval-ergonomics）：把 session_grants 查询面回接到
    /// 工具网关（gate_command 落单前短路）。必须经 Arc<Core> 调用——闭包持 Weak
    /// 引用避免与 orchestrator 成环（tools 由 orchestrator 持有,强引用即环）。
    /// orchestrator 重建路径（apply_config / set_remote 等）由 rebind_plugin_tools
    /// 尾部统一重挂。
    pub fn attach_session_grant_probe(self: &std::sync::Arc<Self>) {
        let weak = std::sync::Arc::downgrade(self);
        *self.self_weak.write() = Some(weak.clone());
        let orch = self.orchestrator.read().clone();
        orch.tools
            .set_session_grant_probe(std::sync::Arc::new(move |sid: &str, cmd: &str| {
                weak.upgrade()
                    .is_some_and(|c| c.session_granted(sid, cmd).is_some())
            }));
        orch.tools
            .set_pending_approval_canceller(pending_approval_canceller(
                self.self_weak.read().clone().unwrap_or_default(),
            ));
    }

    /// 装配跨会话投递执行器（sessions 工具 op=send）：必须经 Arc<Core> 调用。
    /// 闭包持 Weak 引用（tools 由 orchestrator 持有，强引用即环）；orchestrator
    /// 重建路径由 rebind_plugin_tools 尾部统一重挂。
    pub fn attach_session_send_executor(self: &std::sync::Arc<Self>) {
        let weak = std::sync::Arc::downgrade(self);
        *self.self_weak.write() = Some(weak.clone());
        let orch = self.orchestrator.read().clone();
        orch.tools
            .set_session_send_executor(session_send_exec(weak));
        orch.tools
            .set_pending_approval_canceller(pending_approval_canceller(
                self.self_weak.read().clone().unwrap_or_default(),
            ));
    }

    /// 同步配置兼容入口；需要物理连接回收的变更必须改用显式异步 owner。
    /// 拒绝发生在首次耐久写入/撤权之前，不在 setter 内 spawn 或阻塞等待适配器。
    pub fn apply_config(&self, cfg: ExmConfig) -> anyhow::Result<()> {
        let expected = self.config();
        self.apply_config_if_current(&expected, cfg)
    }

    /// read→merge→save入口必须传读取时的同一Arc；锁内核对，不能在此重新签发基线。
    pub fn apply_config_if_current(
        &self,
        expected: &Arc<ExmConfig>,
        cfg: ExmConfig,
    ) -> anyhow::Result<()> {
        self.apply_config_snapshot_if_current(expected, cfg)
            .map(|_| ())
    }

    /// 返回本次实际发布的不可变配置，不能在释放锁后再读取最新配置冒充保存回执。
    pub fn apply_config_snapshot_if_current(
        &self,
        expected: &Arc<ExmConfig>,
        cfg: ExmConfig,
    ) -> anyhow::Result<Arc<ExmConfig>> {
        let _apply = self.try_config_apply()?;
        self.check_config_revision(expected)?;
        let devices_changed = self.validate_config_change(&cfg)?;
        let _device_management = if devices_changed {
            Some(
                self.device_service
                    .management
                    .try_lock()
                    .map_err(|_| anyhow::anyhow!("设备管理进行中，请显式重读配置"))?,
            )
        } else {
            None
        };
        anyhow::ensure!(!devices_changed || !self.device_service.config().enabled
            || (cfg.experiments.device_connectivity.enabled && self.device_service.records().iter().all(|old| cfg.nexus.devices.contains(old))),
            "device_config_requires_async_owner：本次变更需要确认旧设备物理断开；未修改配置，请由异步配置入口显式执行");
        let context = crate::device::DeviceRequestContext::new("core.config", None);
        // Windows 未启用设备时没有本次预留，不能由 guard 析构时的账本读取制造未知。
        let _request = (devices_changed || !cfg!(windows))
            .then(|| self.device_service.guard_request(&context.request_id));
        let result = self
            .publish_config_locked(cfg, devices_changed, &context)
            .and_then(|committed| {
                if devices_changed {
                    self.device_service.complete_config_commit(&context)?;
                }
                Ok(committed)
            });
        self.config_commit_result(&context, devices_changed, result)
    }

    /// 配置与设备生命周期由同一 owner 串行持有至有界回收完成。取消此 future
    /// 保留耐久未知预留；不能以后台任务、换句柄或再次保存冒充已断开。
    pub async fn apply_config_async(&self, cfg: ExmConfig) -> anyhow::Result<()> {
        let expected = self.config();
        self.apply_config_async_if_current(&expected, cfg).await
    }

    /// 异步配置owner沿用入站读到的原快照；并发Revoke后不能带回旧devices授权。
    pub async fn apply_config_async_if_current(
        &self,
        expected: &Arc<ExmConfig>,
        cfg: ExmConfig,
    ) -> anyhow::Result<()> {
        let _apply = self.try_config_apply()?;
        self.check_config_revision(expected)?;
        let devices_changed = self.validate_config_change(&cfg)?;
        let _device_management = if devices_changed {
            Some(
                self.device_service
                    .management
                    .try_lock()
                    .map_err(|_| anyhow::anyhow!("设备管理进行中，请显式重读配置"))?,
            )
        } else {
            None
        };
        let context = crate::device::DeviceRequestContext::new("core.config", None);
        let _request = (devices_changed || !cfg!(windows))
            .then(|| self.device_service.guard_request(&context.request_id));
        let result = async {
            self.publish_config_locked(cfg, devices_changed, &context)?;
            if devices_changed {
                self.device_service
                    .reclaim_config_connections(&context)
                    .await?;
                self.device_service.complete_config_commit(&context)?;
            }
            Ok(())
        }
        .await;
        self.config_commit_result(&context, devices_changed, result)
    }

    fn try_config_apply(&self) -> anyhow::Result<tokio::sync::MutexGuard<'_, ()>> {
        match self.config_apply_lock.try_lock() {
            Ok(guard) => Ok(guard),
            Err(_) => {
                // 原owner可能已保存/撤权，正等待物理停止；锁竞争也不能遮掉其未知屏障。
                self.check_device_config_commit()?;
                Err(ConfigRevisionConflict.into())
            }
        }
    }

    fn check_device_config_commit(&self) -> anyhow::Result<()> {
        if self
            .device_service
            .has_unconfirmed_config_commit(&self.store)
        {
            return Err(crate::device::DeviceError::new(
                crate::device::DeviceErrorCategory::CommitUnconfirmed,
                "旧设备配置或连接回收待离线核验；不能通过旧快照保存、重启或重放解除",
            )
            .into());
        }
        Ok(())
    }

    fn check_config_revision(&self, expected: &Arc<ExmConfig>) -> anyhow::Result<()> {
        // 提交/回收未知优先于过期基线；不能把已存在的未知屏障包装成普通409。
        self.check_device_config_commit()?;
        anyhow::ensure!(
            Arc::ptr_eq(&self.config(), expected),
            ConfigRevisionConflict
        );
        Ok(())
    }

    /// 只读预检优先保留提交未知屏障；它不是写许可，实际提交仍在owner锁内重验。
    pub fn preflight_config_snapshot(&self, expected: &Arc<ExmConfig>) -> anyhow::Result<()> {
        self.check_config_revision(expected)
    }

    fn validate_config_change(&self, cfg: &ExmConfig) -> anyhow::Result<bool> {
        cfg.require_model_compaction_runtime()?;
        cfg.experiments.validate_context_policy()?;
        cfg.experiments.device_connectivity.validate()?;
        crate::device::DeviceService::validate_records(&cfg.nexus.devices)?;
        cfg.experiments.connection_fabric.validate()?;
        // data_dir 的登记、账本、Store 和安装身份由 Core 初始化绑定，不支持热迁移。
        anyhow::ensure!(
            cfg.data_dir.canonicalize()? == self.connection_registrations.data_root(),
            "不能通过配置热更新切换连接存储目录"
        );
        let current = self.config();
        let devices_changed = cfg.experiments.device_connectivity
            != current.experiments.device_connectivity
            || cfg.nexus.devices != current.nexus.devices;
        self.check_device_config_commit()?;
        Ok(devices_changed)
    }

    fn config_commit_result<T>(
        &self,
        context: &crate::device::DeviceRequestContext,
        changed: bool,
        result: anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        if result.is_err()
            && changed
            && self
                .store
                .pending_devices()
                .map_or(true, |pending| pending.contains(&context.request_id))
        {
            let mut error = crate::device::DeviceError::new(crate::device::DeviceErrorCategory::CommitUnconfirmed,
                "设备配置可能已保存或撤权，但完整发布/物理回收未确认；准入关闭，禁止自动重试，须离线核验");
            error.request_id = Some(context.request_id.clone());
            return Err(error.into());
        }
        result
    }

    /// 调用方持配置锁、需要时另持设备管理锁及同一请求 guard；不在此清除提交预留。
    fn publish_config_locked(
        &self,
        mut cfg: ExmConfig,
        devices_changed: bool,
        device_context: &crate::device::DeviceRequestContext,
    ) -> anyhow::Result<Arc<ExmConfig>> {
        cfg.renew_llm_profile_revisions(Some(&self.config()));
        self.execution_backend_registrations.retire();
        if devices_changed {
            self.device_service.begin_config_commit(device_context)?;
            // 先退休旧授权/发送取消，保存未知亦不可继续沿用旧策略。
            self.device_service.apply_config(
                device_context,
                cfg.experiments.device_connectivity.clone(),
                cfg.nexus.devices.clone(),
            )?;
        }
        let nexus_leases = self.orchestrator().nexus_leases.renew(&self.config(), &cfg);
        let saved = if devices_changed {
            cfg.save_durable()
        } else {
            cfg.save()
        };
        if self.config().experiments.context_pruning
            || cfg.experiments.context_pruning
            || self.config().experiments.instruction_memory
            || cfg.experiments.instruction_memory
        {
            // 保存也可能结果未知；先退休旧策略，后续重建失败亦不允许旧运行继续发送。
            self.orchestrator().tools.retire_context_policy();
        }
        crate::instruction_memory::InstructionStore::open(&self.store)?
            .configure(cfg.experiments.instruction_memory)?;
        if !cfg.experiments.connection_fabric.enabled {
            // 即使配置写盘或后续重建失败，本进程也必须先关闭准入、通知监督器。
            // 关闭不恢复为 enabled，也不冒充远端取消、本地回收或费用已结清。
            self.disable_connection_operations()?;
        }
        saved?;
        if devices_changed {
            self.device_service.restore_wifi_adapters()?;
        }
        self.mcp.configure(&cfg.mcp_servers);
        // 插件状态热更新：重扫目录并应用启停覆盖（进程插件重启在桥接层处理）
        self.plugins.read().load_all(&cfg.plugins.state);
        // 虚拟插件跟随内容出现/消失（CustomTool 增删、skills 目录有无）
        {
            let pm = self.plugins.read().clone();
            if cfg.tools.custom.is_empty() {
                pm.remove_entry("custom-tools");
            } else {
                pm.register_virtual("custom-tools", true);
            }
            if cfg.workspace_root.join("entities/skills").is_dir() {
                pm.register_virtual("builtin-resources", true);
            } else {
                pm.remove_entry("builtin-resources");
            }
        }
        let mut orch = build_orchestrator(
            &cfg,
            &self.store,
            &self.registry,
            &self.events,
            &self.memory,
            &self.knowledge,
            Some(self.mcp.clone()),
            self.remote(),
            Some(self.cron.clone()),
        )?;
        orch.nexus_leases = nexus_leases;
        let orch = Arc::new(orch);
        orch.bind_model_tools();
        let committed = Arc::new(cfg);
        *self.config.write() = committed.clone();
        // Install before rebinding so gateway-owned reconcilers target the new
        // ToolGateway rather than the retired one.
        *self.orchestrator.write() = orch.clone();
        self.rebind_plugin_tools(&orch);
        Ok(committed)
    }

    // ---------------- 插件安装/更新（plugin-ecosystem；CLI 与 REST 共用面） ----------------

    // ---------------- 记忆系统便捷方法（组感知，docs/09 §6） ----------------

    // ---------------- 人设（说话风格） ----------------

    // ---------------- 文件检查点（写前快照的回看与回滚） ----------------

    /// 工作区文件保存（WebUI 编辑器写入口径）：路径防 `..` 兜底、写前检查点、工具审计。
    /// 与写类工具同规则（当日首次改动前的版本落 `.exmachina/checkpoints/`，供回滚）。
    /// 返回结果摘要；越界/非法路径报错。网关侧已做工作区规范化校验，此处兜底拒绝。
    pub fn save_workspace_file(&self, rel: &str, content: &str) -> anyhow::Result<String> {
        let root = self.orchestrator().tools.editor_path(".")?;
        self.save_workspace_file_in(&root, rel, content)
    }

    /// Bind an editor save to the project captured by its HTTP request.
    pub fn save_workspace_file_in(
        &self,
        root: &std::path::Path,
        rel: &str,
        content: &str,
    ) -> anyhow::Result<String> {
        let orchestrator = self.orchestrator();
        let root = root.canonicalize()?;
        anyhow::ensure!(
            root == orchestrator.tools.editor_path(".")?,
            "工作区已切换，请重新打开文件"
        );
        let target = orchestrator.tools.editor_path_in(&root, rel)?;
        let norm = target
            .strip_prefix(&root)?
            .to_string_lossy()
            .replace('\\', "/");
        if let Ok(meta) = std::fs::symlink_metadata(&target) {
            anyhow::ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "只能保存普通文件"
            );
        }
        if target.is_file() {
            let day: String = crate::types::now_iso().chars().take(10).collect();
            let dst = root
                .join(".exmachina")
                .join("checkpoints")
                .join(&day)
                .join(&norm);
            orchestrator.tools.editor_path_in(&root, &norm)?;
            // Checkpoint directories must not redirect the backup outside this project.
            let mut parent = dst.parent();
            while let Some(p) = parent {
                if p == root {
                    break;
                }
                if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
                    anyhow::bail!("检查点目录不能是符号链接");
                }
                parent = p.parent();
            }
            if let Ok(meta) = std::fs::symlink_metadata(&dst) {
                anyhow::ensure!(
                    meta.is_file() && !meta.file_type().is_symlink(),
                    "检查点不能是符号链接或特殊文件"
                );
            } else {
                if let Some(parent) = dst.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&target, &dst)?;
            }
        } else if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, content)?;
        // 审计：agent_id = webui，与智能体审计同账本、来源可区分
        self.store.audit_tool_best_effort(
            "webui",
            "filesystem",
            &serde_json::json!({ "op": "write", "path": norm, "via": "editor" }),
            "编辑器保存",
            0,
        );
        Ok(format!("已保存 {norm}（{} 字节）", content.len()))
    }

    // ---------------- 通道身份与配对码（gateway 身份闸门共用） ----------------

    // ---------------- 聊天流（chat flow）：外部通道的对话单元与会话绑定 ----------------

    /// 供网关在执行前拒绝时发运行错误事件（配额 / 治理类短路，走既有回帖通路）
    pub fn emit_run_error(&self, session_id: &str, message: &str) {
        crate::types::broadcast_core_event(
            &self.events,
            crate::types::CoreEvent {
                kind: "run.error".into(),
                session_id: session_id.to_string(),
                payload: serde_json::json!({ "message": message }),
            },
        );
    }

    /// 通用会话事件广播 + 落事件库（task_queue.updated 等运行时状态面；
    /// 与 ToolGateway::emit_and_persist 同口径——广播供 WS 实时、落库供事件页/刷新回放）
    pub fn emit_session_event(&self, session_id: &str, kind: &str, payload: serde_json::Value) {
        let evt = crate::types::CoreEvent {
            kind: kind.to_string(),
            session_id: session_id.to_string(),
            payload,
        };
        let evt = crate::tools::redact_core_event(evt);
        crate::types::broadcast_core_event(&self.events, evt.clone());
        let env = crate::types::Envelope::new(
            format!("session.{session_id}.events"),
            "core",
            "broadcast",
            "event",
            session_id.to_string(),
            serde_json::to_value(&evt).unwrap_or(serde_json::Value::Null),
        );
        let _ = self.store.append_event(&env);
    }

    /// Only media/backend preparation notices use this fail-closed projection;
    /// existing ordinary events retain their compatibility behavior.
    pub(crate) fn emit_publication_notice(
        &self,
        session_id: &str,
        kind: &str,
        payload: serde_json::Value,
    ) -> anyhow::Result<()> {
        let event = crate::tools::redact_core_event(crate::types::CoreEvent {
            kind: kind.into(),
            session_id: session_id.into(),
            payload,
        });
        let envelope = crate::types::Envelope::new(
            format!("session.{session_id}.events"),
            "core",
            "broadcast",
            "event",
            session_id.to_owned(),
            serde_json::to_value(&event)?,
        );
        self.store.append_publication_event(&envelope, kind)?;
        crate::types::broadcast_core_event(&self.events, event);
        Ok(())
    }

    /// 入站消毒审计事件（inbound-sanitization）：广播 + 落事件库（事件页可查）。
    /// payload 只记模式摘要（通道/账号/模式/处置），MUST NOT 含原文全文。
    pub fn emit_sanitize_finding(&self, payload: serde_json::Value) {
        self.orchestrator
            .read()
            .emit("", "sanitize.finding", payload);
    }

    // ---------------- 会话历史管控（undo / 编辑重发 / fork，组 9） ----------------

    /// 会话运行锁句柄（外部历史操作先 try_lock：处理中一律拒绝）
    fn run_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.store.session_run_lock(session_id)
    }

    pub async fn chat(&self, session_id: &str, text: &str) -> anyhow::Result<()> {
        // 默认能力边界：完整工具面 + Computer（WebUI / CLI / 定时任务的既有行为）
        self.chat_scoped(session_id, text, crate::types::ToolScope::Computer)
            .await
    }

    /// 用户入口显式选择本次roster/汇报者；模型协作工具不能调用。
    pub async fn chat_peer_scoped(
        &self,
        session_id: &str,
        text: &str,
        scope: ToolScope,
        options: crate::peer::PeerStartOptions,
    ) -> anyhow::Result<()> {
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("会话不存在"))?;
        anyhow::ensure!(session.group_type == GroupType::Peer, "本次对象不是平级组");
        crate::peer::START_OPTIONS
            .scope(options, self.chat_scoped(session_id, text, scope))
            .await
    }

    pub fn convert_group_type(
        &self,
        gid: &str,
        expected: GroupType,
        kind: GroupType,
        primary: Option<String>,
    ) -> anyhow::Result<GroupMeta> {
        self.registry
            .convert_group_type(gid, expected, kind, primary, |meta| {
                self.store.freeze_group_session_semantics(meta)
            })
    }

    /// 带能力边界执行一轮：外部通道据此限制「只聊天 / 工具调用 / 电脑操控」。
    pub async fn chat_scoped(
        &self,
        session_id: &str,
        text: &str,
        scope: crate::types::ToolScope,
    ) -> anyhow::Result<()> {
        self.chat_scoped_origin(session_id, text, scope, None).await
    }

    /// 带来源标记的一轮执行：origin 落库进消息 agent_id，语义按前缀区分——
    /// "auto:xxx" 系统自动内容（视频观看/定时/webhook），展示层区分于真人消息；
    /// "im:名字(id)" 外部群聊发送者，展示层消息头署名、模型上下文渲染「用户·名字」；
    /// None = 真人输入（WebUI / 私聊）。
    pub async fn chat_scoped_origin(
        &self,
        session_id: &str,
        text: &str,
        scope: crate::types::ToolScope,
        origin: Option<&str>,
    ) -> anyhow::Result<()> {
        self.chat_round(session_id, text, scope, origin, None, None)
            .await
    }

    /// Background sources revalidate their live switch after waiting for the session lock,
    /// before persisting a new message or starting inference.
    pub async fn chat_scoped_origin_guarded(
        &self,
        session_id: &str,
        text: &str,
        scope: crate::types::ToolScope,
        origin: Option<&str>,
        check: &(dyn Fn() -> anyhow::Result<()> + Send + Sync),
    ) -> anyhow::Result<()> {
        self.chat_round(session_id, text, scope, origin, None, Some(check))
            .await
    }

    /// Direct unit conversations share the same lock, budget and cancellation lifecycle.
    pub async fn chat_with_agent(
        &self,
        session_id: &str,
        agent: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        self.chat_round(
            session_id,
            text,
            crate::types::ToolScope::Computer,
            None,
            Some(agent),
            None,
        )
        .await
    }

    fn emit_task_queue_snapshot(&self, session_id: &str, action: &str) {
        let snapshot = crate::task_queue::snapshot(session_id);
        self.emit_session_event(
            session_id,
            "task_queue.updated",
            serde_json::json!({
                "action": action,
                "items": snapshot.items,
                "batch": snapshot.batch,
                "running": snapshot.running,
                "queued": snapshot.queued,
            }),
        );
    }

    /// 用户显式授权当前队列批次连续推进。这个入口不暴露给模型工具；
    /// 调用方应来自用户命令或控制台 REST 操作。
    pub fn authorize_task_queue_batch(
        &self,
        session_id: &str,
        scope: crate::types::ToolScope,
        authorized_by: &str,
    ) -> anyhow::Result<crate::task_queue::QueueBatch> {
        anyhow::ensure!(
            self.store.get_session(session_id)?.is_some(),
            "会话不存在: {session_id}"
        );
        let batch = crate::task_queue::authorize_batch(session_id, authorized_by, scope)
            .map_err(anyhow::Error::msg)?;
        self.emit_task_queue_snapshot(session_id, "authorize");
        Ok(batch)
    }

    /// 授权并异步启动一批顺序队列任务。没有当前批次时不会创建隐式任务；
    /// 已运行的普通轮次仍由同一会话锁自然排在前面。
    pub async fn start_task_queue_batch(
        &self,
        session_id: &str,
        scope: crate::types::ToolScope,
        authorized_by: &str,
    ) -> anyhow::Result<crate::task_queue::QueueBatch> {
        self.start_task_queue_batch_guarded(session_id, scope, authorized_by, Arc::new(|| Ok(())))
            .await
    }

    /// 检查贯穿会话锁等待和批次各项边界，不把一次命令接纳当作永久执行权。
    pub async fn start_task_queue_batch_guarded(
        &self,
        session_id: &str,
        scope: crate::types::ToolScope,
        authorized_by: &str,
        check: Arc<dyn Fn() -> anyhow::Result<()> + Send + Sync>,
    ) -> anyhow::Result<crate::task_queue::QueueBatch> {
        check()?;
        let original = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("原队列会话不存在"))?;
        self.store.check_channel_session(&original)?;
        let lineage = self.store.history_lineage(session_id)?;
        let batch = self.authorize_task_queue_batch(session_id, scope, authorized_by)?;
        let batch_id = batch.batch_id.clone();
        let run_scope = batch.tool_scope;
        let run_lock = self.run_lock(session_id);
        let orchestrator = self.orchestrator.read().clone();
        let sid = session_id.to_string();
        let media_delivery = self.media_delivery.clone();
        let store = self.store.clone();
        let registry = self.registry.clone();
        tokio::spawn(async move {
            let _run_lock = run_lock.lock().await;
            if !crate::task_queue::batch_is_authorized_for(&sid, &batch_id) {
                return;
            }
            let validate = || -> anyhow::Result<()> {
                store.check_channel_session(&original)?;
                anyhow::ensure!(
                    store.history_lineage(&sid)? == lineage,
                    "排队期间会话历史已回退，须重新核对批次"
                );
                store.check_run_history(&original)?;
                check()
            };
            if let Err(error) = validate() {
                crate::task_queue::block_batch(&sid, &error.to_string());
                orchestrator.emit_task_queue_snapshot(&sid, "blocked");
                return;
            }
            if crate::round_trace::is_running(&sid) {
                crate::task_queue::block_batch(&sid, "会话运行状态与会话锁不一致，批次未启动");
                orchestrator.emit_task_queue_snapshot(&sid, "blocked");
                return;
            }
            orchestrator.tools.reset_task_queue_batch_budget(&sid);
            let _scope = orchestrator
                .tools
                .clone()
                .scoped_session_tool_scope(&sid, run_scope);
            let _round = crate::round_trace::RoundGuard::begin(&sid);
            if let Some(task) = crate::round_trace::execution_id(&sid) {
                media_delivery.begin_task(&sid, &task);
            }
            // spawn不继承task-local。后台批次必须显式冻结原对象/组类型、项目
            // 和模型调用者；不能借执行时的侧栏默认选择其他个体或工作区。
            let result: anyhow::Result<()> = async {
                let _group_run = registry.begin_group_run(
                    &original.group_id,
                    original.group_type,
                    original.group_snapshot.as_ref(),
                )?;
                let context =
                    crate::core::sessions::parse_session_scope(&registry, &original.group_id)
                        .ok_or_else(|| anyhow::anyhow!("原队列对象已不存在；不回退当前侧栏"))?;
                let workspace = original
                    .workspace
                    .as_deref()
                    .map(crate::workspace::pinned)
                    .transpose()?;
                crate::workspace::scope(
                    workspace,
                    crate::registry::round_scope_decl::ROUND_SCOPE.scope(
                        Some(context),
                        crate::registry::round_scope_decl::ROUND_GROUP_META.scope(
                            original.group_snapshot.clone(),
                            async {
                                let caller = crate::model_routing::ModelCaller {
                                    agent_id: orchestrator.orch_id(),
                                    session_id: sid.clone(),
                                };
                                crate::model_routing::MODEL_CALLER
                                    .scope(
                                        caller,
                                        orchestrator.run_authorized_queue(
                                            &sid, run_scope, &batch_id, &validate,
                                        ),
                                    )
                                    .await
                            },
                        ),
                    ),
                )
                .await
            }
            .await;
            if let Err(error) = result {
                crate::task_queue::block_batch(&sid, &error.to_string());
                orchestrator.emit_task_queue_snapshot(&sid, "blocked");
            }
        });
        Ok(batch)
    }

    /// 停止已授权批次，并同时停止当前会话轮次；尚未执行的批次项保持 queued。
    pub fn stop_task_queue_batch(
        &self,
        session_id: &str,
        reason: &str,
    ) -> anyhow::Result<(crate::task_queue::QueueBatch, usize)> {
        let existing = crate::task_queue::batch(session_id)
            .ok_or_else(|| anyhow::anyhow!("当前没有已授权的队列批次"))?;
        anyhow::ensure!(
            matches!(
                existing.status.as_str(),
                "authorized" | "running" | "stopped"
            ),
            "队列批次当前不可停止（{}）",
            existing.status
        );
        let batch = crate::task_queue::request_batch_stop(session_id, reason)
            .ok_or_else(|| anyhow::anyhow!("当前没有已授权的队列批次"))?;
        let batch_task_running = crate::task_queue::batch_has_running_task(session_id);
        let tools = if batch_task_running {
            self.stop_session(session_id).unwrap_or(0)
        } else {
            0
        };
        self.emit_task_queue_snapshot(session_id, "stop");
        Ok((batch, tools))
    }

    async fn chat_round(
        &self,
        session_id: &str,
        text: &str,
        scope: crate::types::ToolScope,
        origin: Option<&str>,
        agent: Option<&str>,
        check: Option<&(dyn Fn() -> anyhow::Result<()> + Send + Sync)>,
    ) -> anyhow::Result<()> {
        let lock = self.run_lock(session_id);
        let _guard = lock.lock().await;
        if let Some(check) = check {
            check()?;
        }
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("会话不存在: {session_id}"))?;
        anyhow::ensure!(
            session.id == session_id && session.archived_at.is_none(),
            "会话已归档或身份不符"
        );
        self.store.check_run_history(&session)?;
        anyhow::ensure!(
            session.collaboration_id.is_none(),
            "请从协作群聊向该成员发消息"
        );
        let _round = crate::round_trace::RoundGuard::begin(session_id);
        if let Some(task) = crate::round_trace::execution_id(session_id) {
            self.media_delivery.begin_task(session_id, &task);
        }
        // 在共享轮次边界装箱，避免公开入口和调用方的 async 包装层各自
        // 内嵌完整对话状态机；默认线程栈仍保持不变。
        let result = Box::pin(self.execute_chat_round(&session, text, scope, origin, agent)).await;
        let unreconciled = crate::round_trace::take_or_close_steering(session_id);
        if !unreconciled.is_empty() {
            let ids: Vec<String> = unreconciled.iter().map(|input| input.id.clone()).collect();
            self.emit_session_event(
                session_id,
                "steering.pending_recovery",
                serde_json::json!({
                    "status": "pending_recovery",
                    "steeringIds": ids,
                    "count": unreconciled.len(),
                    "reason": "当前轮次未能到达消费该 steering 的安全检查点",
                }),
            );
        }
        result
    }

    /// Caller owns the session run lock and round trace (including cancellation).
    async fn execute_chat_round(
        &self,
        session: &Session,
        text: &str,
        scope: ToolScope,
        origin: Option<&str>,
        agent: Option<&str>,
    ) -> anyhow::Result<()> {
        let session_id = session.id.as_str();
        let _group_run = self.registry.begin_group_run(
            &session.group_id,
            session.group_type,
            session.group_snapshot.as_ref(),
        )?;
        // 预算闸门：估算口径超限即拒绝新轮次（0 = 不限）
        let budget = self.config().max_session_tokens;
        if budget > 0 {
            let used = self.session_tokens_estimate(session_id);
            if used >= budget {
                anyhow::bail!("会话 token 预算已耗尽（估算 {used} / {budget}）；请新建会话或上调 maxSessionTokens");
            }
        }
        // 交互上下文对齐会话归属（路由唯一事实源）：会话 group_id 形如
        // "single:<id>"（单智能体）或组名。WebUI 切换目标 / 通道绑定切换 /
        // 子代理会话并发都可能翻转全局激活态，若不对齐，旧会话会被错误的
        // 人格/路由接管（部署实测：组会话在切换到单智能体后仍答指挥体人格）。
        // 实现为 task-local 轮次作用域：归属只在本轮任务内生效，全局激活态
        // 零污染——REST / 通道绑定 / 并发轮次读到的仍是各自显式设置的上下文
        // （旧实现写全局态再还原，run.finished 事件先于还原到达时会泄漏临时态）。
        // begin_group_run 后单体仍可能被移除。无项目的会话也必须保持原来的归属。
        let ctx = crate::core::sessions::parse_session_scope(&self.registry, &session.group_id)
            .ok_or_else(|| anyhow::anyhow!("原会话的对话对象已不存在"))?;
        let workspace = session
            .workspace
            .as_deref()
            .map(crate::workspace::pinned)
            .transpose()?;
        crate::workspace::scope(
            workspace,
            crate::registry::round_scope_decl::ROUND_SCOPE.scope(Some(ctx), crate::registry::round_scope_decl::ROUND_GROUP_META.scope(session.group_snapshot.clone(), async {
                let orch = self.orchestrator();
                // 必须先分流：peer没有primary，也不能用定向成员路径逃逸根任务板。
                if session.group_type == GroupType::Peer {
                    anyhow::ensure!(agent.is_none(), "平级组请使用本根实例任务板，不能绕过协作身份定向执行");
                    anyhow::ensure!(session.parent_session.is_none() || session.parent_upto.is_some(), "平级证据会话仅供观察；不能另作根任务执行或重置实例授权");
                    orch.emit(session_id, "run.progress", serde_json::json!({"stage":"preparing", "message":preparation_message(text),
                        "announce":should_announce_preparation(text), "groupType":"peer"}));
                    return Box::pin(orch.handle_peer_message(session, text, scope, origin)).await;
                }
                let caller_id = agent.map(str::to_string).unwrap_or_else(|| orch.orch_id());
                let progress_agent_id = caller_id.clone();
                let caller = crate::model_routing::ModelCaller {
                    agent_id: caller_id,
                    session_id: session_id.to_string(),
                };
                crate::model_routing::MODEL_CALLER
                    .scope(caller, async {
                        orch.emit(
                            session_id,
                            "run.progress",
                            serde_json::json!({
                                "stage": "preparing",
                                "message": preparation_message(text),
                                "announce": should_announce_preparation(text),
                                "agentId": progress_agent_id,
                            }),
                        );
                        if let Some(agent) = agent {
                            crate::store::completed_exchange::scope(&self.store, session_id, async {
                                let result = Box::pin(orch.unit_direct_round_origin_outcome(
                                    session_id, agent, text, origin,
                                )).await;
                                Box::pin(orch.finalize_round(session_id, result, scope)).await
                            }).await
                        } else {
                            // 避免每层 task-local 都复制最大的未选中执行分支。
                            Box::pin(orch.handle_user_message_scoped(session_id, text, scope, origin)).await
                        }
                    })
                    .await
            })),
        )
        .await
    }

    pub fn mcp(&self) -> Arc<crate::mcp::McpRegistry> {
        self.mcp.clone()
    }

    /// Claim the gateway plugin startup slot. Rebuilding an orchestrator must
    /// not start a second watcher/process supervisor for the same Core.
    pub fn try_start_gateway_plugins(&self) -> bool {
        self.gateway_plugins_started
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }

    /// 注入远程执行器（工作者池）并热重建 Orchestrator 启用远程路由
    pub fn set_remote(&self, remote: Arc<dyn crate::remote::RemoteExecutor>) -> anyhow::Result<()> {
        self.rebuild_orchestrator(Some(remote))
    }

    /// Register a gateway-owned dynamic tool in the current gateway and retain
    /// the binding so configuration/remote rebuilds restore it exactly once.
    pub fn register_dynamic_tool(
        &self,
        spec: crate::config::CustomTool,
        exec: crate::tools::DynamicToolExec,
    ) {
        let name = spec.name.clone();
        self.dynamic_tool_bindings
            .write()
            .insert(name, (spec.clone(), exec.clone()));
        self.orchestrator().tools.register_dynamic_tool(spec, exec);
    }

    /// Remove a retained dynamic binding from the current gateway as well.
    pub fn unregister_dynamic_tool(&self, name: &str) {
        self.dynamic_tool_bindings.write().remove(name);
        self.orchestrator().tools.unregister_dynamic_tool(name);
    }

    /// Register a dynamic tool owned by a gateway/plugin reconciler. It is not
    /// retained across rebuilds; the current configuration must recreate its
    /// closure through the registered rebuilder.
    pub fn register_dynamic_tool_ephemeral(
        &self,
        spec: crate::config::CustomTool,
        exec: crate::tools::DynamicToolExec,
    ) {
        self.orchestrator().tools.register_dynamic_tool(spec, exec);
    }

    pub fn unregister_dynamic_tool_ephemeral(&self, name: &str) {
        self.orchestrator().tools.unregister_dynamic_tool(name);
    }

    /// Set the gateway-owned dynamic reconciler. It runs after every
    /// orchestrator rebuild so stale closures cannot survive configuration
    /// changes. A single slot keeps repeated gateway assembly idempotent.
    pub fn set_gateway_dynamic_rebinder(
        &self,
        rebuilder: std::sync::Arc<dyn Fn(&Core) + Send + Sync>,
    ) {
        *self.gateway_dynamic_rebinder.write() = Some(rebuilder);
    }

    fn remote(&self) -> Option<Arc<dyn crate::remote::RemoteExecutor>> {
        self.remote.read().clone()
    }

    /// 断点续跑：网关重启后，恢复可安全执行的节点；有未知写效果的节点先阻塞核验。
    pub async fn resume_interrupted(&self) -> usize {
        let sessions = match self.list_sessions() {
            Ok(s) => s,
            Err(_) => return 0,
        };
        let mut resumed = 0usize;
        for s in sessions {
            // Recovery is an ordinary session turn: use the same lock and
            // guard as chat so a restart recovery cannot race a new message.
            let lock = self.run_lock(&s.id);
            let _run_lock = lock.lock().await;
            let _round = crate::round_trace::RoundGuard::begin(&s.id);
            if let Some(task) = crate::round_trace::execution_id(&s.id) {
                self.media_delivery.begin_task(&s.id, &task);
            }
            let actions = match self.store.recover_tool_actions(&s.id) {
                Ok(actions) => actions,
                Err(error) => {
                    eprintln!(
                        "[resume] 会话 {} 动作日志不可验证，拒绝自动续跑：{error}",
                        s.id
                    );
                    continue;
                }
            };
            let Some(mut graph) = self.store.latest_graph(&s.id).unwrap_or(None) else {
                continue;
            };
            if graph.status != crate::types::GraphStatus::Executing {
                continue;
            }
            let has_pending = graph.nodes.iter().any(|n| !n.status.is_terminal());
            if !has_pending {
                continue;
            }
            match self.resume_session_graph(&s.id, &mut graph, &actions).await {
                Ok(()) => resumed += 1,
                Err(e) => eprintln!("[resume] 会话 {} 续跑失败：{e}", s.id),
            }
        }
        resumed
    }

    async fn resume_session_graph(
        &self,
        session_id: &str,
        graph: &mut crate::types::TaskGraph,
        actions: &[crate::execution_actions::ToolActionRecord],
    ) -> anyhow::Result<()> {
        use crate::task::{NodeOutcome, Scheduler, TaskGraphModel};
        use futures_util::future::BoxFuture;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        // A node that crossed a write boundary without a verified result is
        // held for user verification. Do not reset it to Ready during replay.
        let verification_nodes =
            crate::execution_actions::nodes_requiring_verification(session_id, &graph.id, actions);
        // 1) 可安全恢复的非终态节点重置为可执行；未核验写动作保持阻塞；已完成节点回流回填
        let mut reports: crate::task::Reports = Default::default();
        for n in graph.nodes.iter_mut() {
            if n.status.is_terminal() {
                if let Some(execution_id) = n.execution_id.as_deref() {
                    if let Ok(Some(r)) =
                        self.store
                            .sync_report_of_node_scoped(session_id, execution_id, &n.id)
                    {
                        reports.insert(n.id.clone(), r);
                    }
                }
            } else if verification_nodes.contains(&n.id) {
                n.status = crate::types::TaskStatus::Blocked;
                n.finished_at = Some(crate::types::now_iso());
            } else {
                n.status = crate::types::TaskStatus::Ready;
                n.retry_count = n.retry_count.saturating_sub(1);
            }
        }
        self.store.save_graph(graph)?;

        // 2) 重建 plan 骨架（收束与账本需要）
        let ledger = self.store.ledger_of(session_id)?;
        let plan = crate::types::OrchestratorPlan {
            route_level: crate::types::RouteLevel::L2,
            playbook: None,
            goal: ledger.task.goal.clone(),
            boundary: crate::types::DispatchBoundary {
                in_scope: ledger.task.constraints.clone(),
                forbidden: ledger.task.forbidden.clone(),
            },
            acceptance: ledger.task.acceptance.clone(),
            nodes: graph
                .nodes
                .iter()
                .map(|n| crate::types::PlanNode {
                    id: n.id.clone(),
                    title: n.title.clone(),
                    agent_identifier: n.agent_identifier.clone(),
                    objective: n.objective.clone(),
                    acceptance: n.acceptance.clone(),
                    depends_on: n.depends_on.clone(),
                    priority: n.priority,
                    model_selection: n.model_selection.clone(),
                })
                .collect(),
            final_answer: None,
        };

        // 3) 重跑调度器（执行器 = Orchestrator 的节点执行路径）；已完成节点状态回放
        let orch = self.orchestrator();
        let recovery_execution_id = crate::round_trace::execution_id(session_id)
            .unwrap_or_else(|| format!("recovery-{}", crate::types::new_id()));
        // A legacy graph has no persisted scope.  Recover it with the
        // restricted Tools scope; absence is never permission to upgrade.
        let recovery_scope = graph.tool_scope.unwrap_or(crate::types::ToolScope::Tools);
        let mut model = TaskGraphModel::from_plan_with_execution_and_scope(
            &plan,
            session_id,
            &recovery_execution_id,
            recovery_scope,
        );
        for n in graph.nodes.iter() {
            if n.status.is_terminal() {
                model.set_status(&n.id, n.status);
                model.set_report_id(&n.id, n.sync_report_id.clone());
                model.set_execution_id(&n.id, n.execution_id.clone());
            }
        }
        let reports_shared: Arc<Mutex<crate::task::Reports>> = Arc::new(Mutex::new(reports));
        let exec = crate::orchestrator::ExecCtx {
            orchestrator: orch.clone(),
            session_id: session_id.to_string(),
            execution_id: recovery_execution_id,
            plan: plan.clone(),
            reports: reports_shared.clone(),
            completion_reasons: Arc::new(Mutex::new(std::collections::HashMap::new())),
            // 恢复执行按完整能力档：工具面已持久化在计划/派发单里
            scope: recovery_scope,
        };
        let exec = Arc::new(exec);
        let scheduler = Scheduler::new(self.config().max_concurrency);
        let store = self.store.clone();
        let events = self.events.clone();
        let sid = session_id.to_string();
        {
            let exec = exec.clone();
            let scheduler_result = scheduler
                .run(
                    &mut model,
                    move |node| -> BoxFuture<'static, NodeOutcome> {
                        let exec = exec.clone();
                        Box::pin(async move { exec.run_node(node).await })
                    },
                    move |g| {
                        let _ = store.save_graph(&g.to_graph());
                        let evt = crate::types::CoreEvent {
                            kind: "graph.updated".into(),
                            session_id: sid.clone(),
                            payload: serde_json::to_value(g.to_graph())
                                .unwrap_or(serde_json::Value::Null),
                        };
                        crate::types::broadcast_core_event(&events, evt);
                    },
                )
                .await;
            if let Err(error) = scheduler_result {
                orch.emit(
                    session_id,
                    "graph.validation_failed",
                    serde_json::json!({ "message": error, "resumed": true }),
                );
            }
        }
        // A terminal replay may not invoke on_change; persist its final graph
        // explicitly rather than leaving the pre-recovery snapshot on disk.
        self.store.save_graph(&model.to_graph())?;

        // 4) 收束（复用指挥体收束路径）
        let final_reports = reports_shared.lock().await.clone();
        let final_text = orch
            .converge(session_id, &plan, &final_reports, &model)
            .await?;
        let statements = crate::orchestrator::text_to_statements(&final_text);
        self.store.add_message(
            session_id,
            crate::types::MessageRole::Orchestrator,
            Some(orch.orch_id().as_str()),
            statements.clone(),
        )?;
        let (artifacts, artifact_source_status) = self.store.outbox_event_snapshot(session_id);
        crate::types::broadcast_core_event(
            &self.events,
            crate::types::CoreEvent {
                kind: "run.finished".into(),
                session_id: session_id.to_string(),
                payload: serde_json::json!({
                    "routeLevel": "L2",
                    "agentId": orch.orch_id(),
                    "graph": model.to_graph(),
                    "statements": statements,
                    "reports": final_reports,
                    "artifacts": artifacts,
                    "artifactSourceStatus": artifact_source_status,
                    "resumed": true,
                }),
            },
        );
        Ok(())
    }

    fn rebuild_orchestrator(
        &self,
        remote: Option<Arc<dyn crate::remote::RemoteExecutor>>,
    ) -> anyhow::Result<()> {
        let _configuration = self
            .config_apply_lock
            .try_lock()
            .map_err(|_| anyhow::anyhow!("配置/工具宿主换代在途，不能并发重建或登记旧后端"))?;
        self.execution_backend_registrations.retire();
        if let Some(remote) = remote {
            *self.remote.write() = Some(remote);
        }
        let cfg = self.config();
        let mut orch = build_orchestrator(
            &cfg,
            &self.store,
            &self.registry,
            &self.events,
            &self.memory,
            &self.knowledge,
            Some(self.mcp.clone()),
            self.remote(),
            Some(self.cron.clone()),
        )?;
        orch.nexus_leases = self.orchestrator().nexus_leases.clone();
        let orch = Arc::new(orch);
        orch.bind_model_tools();
        *self.orchestrator.write() = orch.clone();
        self.rebind_plugin_tools(&orch);
        Ok(())
    }

    /// 把插件工具面（T1 声明式 + T2 进程运行时）重新挂到新 orchestrator。
    /// 所有换 orchestrator 的路径（apply_config / set_remote 等）重建后必调——
    /// 否则进程工具的会话面注册随旧 ToolGateway 一起丢失。
    fn rebind_plugin_tools(&self, orch: &Orchestrator) {
        orch.tools.bind_device_service(self.device_service.clone());
        bind_plugin_credentials(&orch.tools, &self.config);
        let pm = self.plugins.read().clone();
        // T1：声明式内联工具
        let plugin_tools: Vec<_> = pm
            .declarative_tools()
            .into_iter()
            .map(|(_, _, t)| t)
            .collect();
        if !plugin_tools.is_empty() {
            orch.tools.append_plugin_tools(plugin_tools);
        }
        // T2：进程运行时工具（provider 持 supervisor 句柄，重挂即恢复会话面）
        for e in pm.list() {
            if e.form != "process" || !e.enabled {
                continue;
            }
            if let Some(p) = pm.provider_of(&e.manifest.id) {
                if let Some(tp) = p.tool_provider() {
                    orch.tools.register_plugin_runtime_tools(&e.manifest.id, tp);
                }
            }
        }
        // Gateway-owned dynamic tools (queue/plan/video) are not plugin tools;
        // restore them after every rebuild, including set_remote/apply_config.
        for (spec, exec) in self.dynamic_tool_bindings.read().values() {
            orch.tools.register_dynamic_tool(spec.clone(), exec.clone());
        }
        if let Some(rebuilder) = self.gateway_dynamic_rebinder.read().clone() {
            rebuilder(self);
        }
        // 会话授权探针重挂（approval-ergonomics）：orchestrator 重建后 ToolGateway
        // 是新实例,旧探针闭包指向旧网关——用缓存的 Weak<Core> 重新注入。
        if let Some(weak) = self.self_weak.read().clone() {
            orch.tools
                .set_session_grant_probe(std::sync::Arc::new(move |sid: &str, cmd: &str| {
                    weak.upgrade()
                        .is_some_and(|c| c.session_granted(sid, cmd).is_some())
                }));
        }
        // 跨会话投递执行器重挂（sessions 工具）：与授权探针同生命周期。
        if let Some(weak) = self.self_weak.read().clone() {
            orch.tools
                .set_session_send_executor(session_send_exec(weak));
        }
        if let Some(weak) = self.self_weak.read().clone() {
            orch.tools
                .set_pending_approval_canceller(pending_approval_canceller(weak));
        }
    }

    /// 暂存图片附件（随该会话下一轮对话注入规划；每轮取走即清）
    pub fn stage_images(&self, session_id: &str, images: Vec<String>) {
        crate::image_stash::stage(session_id, images);
    }

    pub fn orchestrator(&self) -> Arc<Orchestrator> {
        self.orchestrator.read().clone()
    }

    pub fn config(&self) -> Arc<ExmConfig> {
        self.config.read().clone()
    }

    pub fn devices(&self) -> Arc<crate::device::DeviceService> {
        self.device_service.clone()
    }

    pub fn is_mock(&self) -> bool {
        self.config.read().use_mock
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.events.subscribe()
    }

    // ---------------- 会话与编成便捷方法 ----------------

    /// 会话来源派生补齐（session-management）：title 约定解析 + flow 表 join。
    /// 通道会话 origin = `channel:{id}:{key}`、origin_label = `流显示名·标签`；
    /// 控制台会话 origin = `console`、label 缺省（title 即展示名）。
    fn attach_session_origins(&self, list: &mut [Session]) {
        // flow 表一次读全（量级 = 流数，远小于会话数），join 在内存完成：
        // flow_id（channelId:chatKey）→ 流显示名（缺省 chat_key）
        let flow_names: std::collections::HashMap<String, String> = self
            .channel_flows(None)
            .into_iter()
            .map(|f| {
                let name = if f.display_name.trim().is_empty() {
                    f.chat_key.clone()
                } else {
                    f.display_name.clone()
                };
                (f.id, name)
            })
            .collect();
        for s in list.iter_mut() {
            let origin = crate::session_origin::parse_session_origin(&s.title);
            s.origin = Some(origin.key());
            if let crate::session_origin::SessionOrigin::Channel {
                channel_id,
                chat_key,
                label,
            } = origin
            {
                let flow_id = format!("{channel_id}:{chat_key}");
                let flow_name = flow_names.get(&flow_id).cloned().unwrap_or(chat_key);
                s.origin_label = Some(match label {
                    Some(l) if !l.trim().is_empty() => format!("{flow_name}·{l}"),
                    _ => flow_name,
                });
            } else {
                s.origin_label = None;
            }
        }
    }

    pub fn agents(&self) -> Vec<AgentDefinition> {
        self.registry.list()
    }

    pub fn agent(&self, identifier: &str) -> Option<AgentDefinition> {
        self.registry.get(identifier)
    }

    pub fn playbooks(&self) -> anyhow::Result<Vec<Playbook>> {
        self.registry.load_playbooks()
    }

    // ---------------- 智能体组（docs/09） ----------------

    pub fn list_groups(&self) -> Vec<GroupMeta> {
        self.registry.list_groups()
    }

    pub fn active_group(&self) -> String {
        self.registry.active_group()
    }

    pub fn active_group_meta(&self) -> Option<GroupMeta> {
        self.registry.active_group_meta()
    }

    pub fn switch_group(&self, gid: &str) -> anyhow::Result<()> {
        self.registry.set_active_group(gid)
    }

    pub fn create_group(
        &self,
        id: Option<String>,
        name: &str,
        description: &str,
    ) -> anyhow::Result<GroupMeta> {
        self.registry.create_group(id, name, description)
    }

    pub fn delete_group(&self, gid: &str) -> anyhow::Result<()> {
        self.registry.delete_group(gid)
    }

    /// 组信息更新（group-card-menu）：改名 / 改 id 一步完成。id 变更时迁移全部
    /// 外部引用（会话归属、记忆条目、定时任务、事件触发器），激活组拒绝改 id。
    pub fn update_group_meta(
        &self,
        gid: &str,
        name: &str,
        new_id: Option<&str>,
    ) -> anyhow::Result<GroupMeta> {
        // 改 id 前置守卫：激活组不可改（active_group 落盘引用与运行中轮次按 id 寻址）
        if let Some(nid) = new_id {
            let nid = nid.trim();
            if nid != gid && self.registry.active_group() == gid {
                anyhow::bail!("激活组不可改 id：请先切换到其他组再操作");
            }
        }
        // 1) 名称（registry 落盘 group.json）
        let meta = self.registry.rename_group(gid, name)?;
        // 2) id（目录迁移 + 内存键迁移），随后迁移外部引用
        match new_id.map(str::trim).filter(|s| !s.is_empty() && *s != gid) {
            Some(nid) => {
                let meta = self.registry.change_group_id(gid, nid)?;
                self.rename_group_refs(gid, nid)?;
                Ok(meta)
            }
            None => Ok(meta),
        }
    }

    /// 组 id 迁移的外部引用清扫（change_group_id 成功后调用）：
    /// 会话归属（sessions/group_id）、记忆条目（memory/entries/group_id）、
    /// 定时任务（cron jobs group）、事件触发器（event_triggers group）。
    /// 全部为文档存储的纯字段改写：逐条读-改-写，失败即中断（调用方已先落盘组目录，
    /// 此处失败留下悬空引用——量级小、重跑同 id 迁移可自愈，不做分布式事务）。
    fn rename_group_refs(&self, old_id: &str, new_id: &str) -> anyhow::Result<()> {
        // 会话（含归档）
        for sid in [
            self.store.list_sessions()?,
            self.store.list_archived_sessions()?,
        ]
        .concat()
        {
            if sid.group_id == old_id {
                let mut s = sid;
                s.group_id = new_id.to_string();
                self.store.update_session_group(&s.id, new_id)?;
            }
        }
        // 记忆条目（组维度归属）
        let entries = self.memory.entries_public()?;
        for e in entries {
            if e.group_id.as_deref() == Some(old_id) {
                self.memory.retag_group(&e.id, new_id)?;
            }
        }
        // 定时任务
        let mut jobs = self.cron.list()?;
        let mut dirty = false;
        for j in jobs.iter_mut() {
            if j.group.as_deref() == Some(old_id) {
                j.group = Some(new_id.to_string());
                dirty = true;
            }
        }
        if dirty {
            self.cron.save(&jobs)?;
        }
        // 事件触发器
        for t in self.store.list_event_triggers(None)? {
            if t.group.as_deref() == Some(old_id) {
                let mut t2 = t.clone();
                t2.group = Some(new_id.to_string());
                self.store.put_event_trigger(&t2)?;
            }
        }
        Ok(())
    }

    pub fn group_meta(&self, gid: &str) -> Option<GroupMeta> {
        self.registry.group_meta(gid)
    }

    /// 在激活组内新增/替换个体（用户操作或主智能体经 agent_manage 工具）
    pub fn upsert_agent(
        &self,
        def: AgentDefinition,
        prompt: Option<String>,
    ) -> anyhow::Result<AgentDefinition> {
        let gid = self.registry.active_group();
        self.registry.upsert_agent(&gid, def, prompt)
    }

    pub fn remove_agent(&self, identifier: &str) -> anyhow::Result<()> {
        let gid = self.registry.active_group();
        self.registry.remove_agent(&gid, identifier)
    }

    pub fn set_primary(&self, identifier: &str) -> anyhow::Result<()> {
        let gid = self.registry.active_group();
        self.registry.set_primary(&gid, identifier)
    }

    pub fn registry(&self) -> Arc<LocalRegistry> {
        self.registry.clone()
    }

    // ---------------- 平台能力：技能包 / 定时任务 / 执行审批（docs/10） ----------------

    // ---------------- 视频互动审批（video__act 批准代发） ----------------

    pub fn register_video_act_executor(&self, exec: crate::types::VideoActExecutor) {
        *self.video_act_executor.write() = Some(exec);
    }

    async fn execute_video_act_approval(&self, payload: &str) -> anyhow::Result<String> {
        let exec = self.video_act_executor.read().clone();
        let Some(exec) = exec else {
            anyhow::bail!("视频动作代发执行器未注册（网关未启动？）");
        };
        exec(payload.to_string()).await
    }

    // ---------------- 计划模式（spec: plan-mode） ----------------

    /// 工作台文件树（spec: webui-code-workbench）：.gitignore 口径过滤 + 越权拒绝
    pub fn workbench_tree(&self, rel: &str, depth: usize) -> anyhow::Result<serde_json::Value> {
        self.orchestrator.read().tools.workbench_tree(rel, depth)
    }

    /// 工作台文件读取（read 工具同口径分页）
    pub fn workbench_file(
        &self,
        path: &str,
        offset: u64,
        limit: u64,
    ) -> anyhow::Result<serde_json::Value> {
        self.orchestrator
            .read()
            .tools
            .workbench_file(path, offset, limit)
    }

    fn emit_approval_resolved(&self, req: &ApprovalRequest) {
        crate::types::broadcast_core_event(
            &self.events,
            CoreEvent {
                kind: "approval.resolved".into(),
                session_id: req.session_id.clone(),
                payload: serde_json::json!({ "approvalId": req.id, "status": req.status, "command": req.command }),
            },
        );
    }

    // ---------------------------------------------------------------- Auto Agent（experiments.autoAgent）

    /// Auto Agent 状态（进程内：空转计数 + 上次 tick 分钟）。 Eval 通过次数与
    /// 执行结果落事件流（auto.eval / auto.act），重启归零不影响正确性。
    fn auto_agent_state(&self) -> (u32, i64) {
        let st = self.auto_state.read();
        (st.idle_streak, st.last_tick_minute)
    }

    /// 指挥体身份 = 激活组主智能体 identifier（自定义组随组切换）
    /// 应用 [meta] 提议（批准后）：按 kind 分发到既有写路径。
    /// - prompt：组内 prompts/ 追加补段（带锚点注释）+ 旧版备份 prompts/history/
    /// - adaptation：save_adaptation（自动版本留痕）
    /// - roster：两阶段（全量校验 → 逐 op 应用,失败逆序回滚）
    /// - build：注册新个体（agent_manage create 同校验）
    async fn apply_meta_proposal(
        &self,
        req: &crate::types::ApprovalRequest,
    ) -> anyhow::Result<String> {
        let raw = req
            .meta_json
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("提议单缺 meta_json 载荷"))?;
        let p: crate::tools::MetaProposal =
            serde_json::from_str(raw).map_err(|e| anyhow::anyhow!("提议载荷解析失败: {e}"))?;
        let orch = self.orchestrator.read().clone();
        match p.kind.as_str() {
            "prompt" => {
                let patch = p
                    .change
                    .get("promptPatch")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("change.promptPatch 缺失"))?;
                append_prompt_patch(&orch, &p.target, patch)
            }
            "adaptation" => {
                let content = p
                    .change
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("change.content 缺失"))?;
                let old = orch.registry.load_adaptation(&p.target)?;
                let adapt = crate::types::AgentAdaptation {
                    identifier: p.target.clone(),
                    revision: old.as_ref().map(|a| a.revision + 1).unwrap_or(1),
                    content: content.to_string(),
                    lessons_seen: old.as_ref().map(|a| a.lessons_seen).unwrap_or(0),
                    updated_at: String::new(),
                    basis: old.as_ref().and_then(|a| a.basis.clone()),
                    previous: Vec::new(),
                };
                let saved = orch.registry.save_adaptation(adapt)?;
                Ok(format!(
                    "经验要点已沉淀: {} rev={}（历史版本自动保留）",
                    saved.identifier, saved.revision
                ))
            }
            "roster" => {
                let ops = p
                    .change
                    .get("ops")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| anyhow::anyhow!("change.ops 缺失"))?;
                apply_roster_ops(self, &p.target, ops).await
            }
            "build" => {
                let def = p.change.get("definition").cloned().unwrap_or_default();
                let prompt = p
                    .change
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                register_new_agent(self, &def, prompt).await
            }
            other => Err(anyhow::anyhow!("未知提议类型: {other}")),
        }
    }

    pub fn orchestrator_id(&self) -> String {
        self.registry
            .primary()
            .map(|p| p.identifier)
            .unwrap_or_else(|| ORCHESTRATOR_ID.to_string())
    }
}

// 依赖装配函数：八个入参即 Orchestrator 的全部协作者，收拢成 struct 反而造一个只用一次的壳
#[allow(clippy::too_many_arguments)]
pub fn build_orchestrator(
    cfg: &ExmConfig,
    store: &Arc<Store>,
    registry: &Arc<LocalRegistry>,
    events: &broadcast::Sender<CoreEvent>,
    memory: &Arc<MemoryStore>,
    knowledge: &Arc<crate::knowledge::KnowledgeStore>,
    mcp: Option<Arc<crate::mcp::McpRegistry>>,
    remote: Option<Arc<dyn crate::remote::RemoteExecutor>>,
    cron: Option<Arc<CronStore>>,
) -> anyhow::Result<Orchestrator> {
    cfg.require_model_compaction_runtime()?;
    // 启动期推理治理（anti-runaway-thinking 部署固化）：进程级 effort / token cap
    // 经环境变量 EXM_REASONING_EFFORT / EXM_REASONING_TOKEN_CAP 注入——否则容器
    // 重启即回端点默认，「响应太慢」随每次部署复发（effort 是进程内存态）。
    // 运行时仍可经 /api/llm/effort 覆盖（进程内存优先于启动环境）。
    if let Ok(v) = std::env::var("EXM_REASONING_EFFORT") {
        if !v.trim().is_empty() {
            crate::provider::set_reasoning_effort(Some(v.trim()));
        }
    }
    if let Ok(v) = std::env::var("EXM_REASONING_TOKEN_CAP") {
        if let Ok(n) = v.trim().parse::<u32>() {
            crate::provider::set_reasoning_token_cap(Some(n));
        }
    }
    // 全局通道：有端点与密钥即真实推理；未配置时——测试替身模式给替身，产品模式给「未配置」指引通道
    let provider: Arc<dyn LlmProvider> = {
        let mut keys = cfg.llm.api_keys.clone();
        if keys.is_empty() && !cfg.llm.api_key.trim().is_empty() {
            keys.push(cfg.llm.api_key.clone());
        }
        if keys.is_empty() || cfg.llm.base_url.trim().is_empty() {
            if cfg.use_mock {
                Arc::new(MockLlmProvider)
            } else {
                Arc::new(UnconfiguredProvider::new("全局通道"))
            }
        } else {
            Arc::new(
                OpenAiCompatibleProvider::with_format(
                    cfg.llm.base_url.clone(),
                    keys,
                    &cfg.llm.api_format,
                )
                .with_client_identity(&cfg.llm.client_identity)?,
            )
        }
    };
    let mcp = mcp.unwrap_or_else(crate::mcp::McpRegistry::shared);
    mcp.configure(&cfg.mcp_servers);
    let mut gateway = ToolGateway::new(
        &cfg.workspace_root,
        store.clone(),
        registry.clone(),
        events.clone(),
        cfg.security.clone(),
    )
    .with_search(cfg.search.clone())
    .with_hooks(cfg.hooks.clone())
    .with_sandbox(cfg.sandbox.clone())
    .with_browser(cfg.browser.clone())
    .with_computer(cfg.computer.clone())
    .with_custom_tools(cfg.tools.custom.clone())
    .with_mcp(mcp);
    if let Some(c) = &cron {
        gateway = gateway.with_cron(c.clone());
    }
    // cron 时区（automation.timezone）：schedule 工具回显/下次执行按本地墙上时钟解释
    gateway = gateway.with_cron_timezone(cfg.automation.timezone.clone());
    // 记忆工具（memory_read/write/link）的受控入口：组隔离在工具层强制
    gateway = gateway.with_memory(memory.clone());
    // 记忆模式对齐（深层记忆关闭 = 文件记忆模式）：工具面读 md、拒写库，与规划注入同源
    gateway = gateway.with_memory_mode(cfg.memory_enabled, cfg.memory_md_path.clone());
    // 知识工具（knowledge_write/read）的受控入口：全局共享不分区，装配即全量语义
    gateway = gateway.with_knowledge(knowledge.clone());
    // 图表渲染端点（render_chart 工具）：chart.endpoint 空 = 关闭
    gateway.set_chart_endpoint(&cfg.chart_endpoint);
    // 深度研究通道（research_report 计划与聚合两阶段）
    gateway.set_research_llm(provider.clone(), cfg.llm.model.clone());
    let tools = Arc::new(gateway);
    let unit_runtime = Arc::new(
        AgentRuntime::new(
            registry.clone(),
            provider.clone(),
            tools.clone(),
            cfg.llm.model.clone(),
        )
        .with_experiments(cfg.experiments.clone()),
    );
    // 动态上下文压缩（实验性）：开关开启才装配压缩器——schema 下发与执行体同门。
    // 滑动窗口模式（实验性，互斥）开启时不装配：窗口语义替代模型主动压缩。
    if cfg.experiments.dynamic_compaction && !cfg.experiments.sliding_context_window {
        tools.set_compactor(provider.clone(), cfg.llm.model.clone());
    }
    // 模型档案运行池：每个档案独立 Provider。
    // 规则：**显式配置优先**——有端点与密钥即真实推理；未配置时，测试替身模式给替身，产品模式给「未配置」指引通道。
    let mut pool = ModelPool::new();
    for p in &cfg.llm_profiles {
        let mut keys = p.api_keys.clone();
        if keys.is_empty() && !p.api_key.trim().is_empty() {
            keys.push(p.api_key.clone());
        }
        let profile_provider: Arc<dyn LlmProvider> =
            if keys.is_empty() || p.base_url.trim().is_empty() {
                if cfg.use_mock {
                    Arc::new(MockLlmProvider)
                } else {
                    Arc::new(UnconfiguredProvider::new(format!("档案 {}", p.id)))
                }
            } else {
                Arc::new(
                    OpenAiCompatibleProvider::with_format(p.base_url.clone(), keys, &p.api_format)
                        .with_client_identity(&p.client_identity)?,
                )
            };
        pool.insert(p.id.clone(), profile_provider, p.model.clone());
        pool.set_models(p.id.clone(), p.models.clone());
        if let Some(fb) = &p.fallback {
            pool.set_fallback(&p.id, fb);
        }
    }
    pool.set_active(cfg.active_profile.clone());
    let pool = Arc::new(pool);
    // 子智能体派生执行器（spawn 工具，spec: subagent-spawn）：
    // 构造临时个体（自包含任务书为系统提示）+ 空历史跑 chat_execute。
    // 独立上下文 = 不继承会话历史；子级精确工具面由网关按派发会话强制收窄。
    {
        let runtime = unit_runtime.clone();
        let spawn_candidate = pool.spawn_candidate(cfg, runtime.provider_clone());
        let spawn_exec: crate::tools::SpawnOutcomeExec = Arc::new(
            move |agent_id: &str,
                  session_id: &str,
                  task: &str,
                  tools: crate::tools::SpawnToolSelection| {
                let runtime = runtime.clone();
                let candidate = spawn_candidate.clone();
                let def = crate::types::AgentDefinition {
                    name: "派生子智能体".into(),
                    identifier: agent_id.to_string(),
                    domain: "派生".into(),
                    tier: crate::types::Tier::Unit,
                    description: "封闭子任务执行（独立上下文）".into(),
                    capabilities: vec![],
                    tools: tools.builtins,
                    when_to_call: String::new(),
                    dependencies: vec![],
                    composable_with: vec![],
                    input_schema: Default::default(),
                    output_schema: Default::default(),
                    prompt_file: String::new(),
                    model_hint: None,
                    model_routing: None,
                    link: None,
                    link_mode: Default::default(),
                    max_steps: None,
                };
                let task = task.to_string();
                let system =
                    "# 派生子智能体\n\n你是被派生出来执行封闭子任务的智能体。看不到主会话历史；\
                 仅依据本轮任务书自主使用已授权工具，并输出结论摘要（含关键产出引用）。"
                        .to_string();
                let chain = crate::provider::ModelChain {
                    candidates: vec![candidate],
                    failover: Arc::new(crate::provider::FailoverState::default()),
                };
                let session = session_id.to_string();
                Box::pin(async move {
                    runtime
                        .chat_execute_with_context_budget_outcome(
                            &def,
                            system,
                            vec![crate::provider::ChatMessage::user(format!(
                                "## 任务书\n{task}"
                            ))],
                            &session,
                            &session,
                            chain,
                            false,
                            crate::types::ToolScope::Tools,
                            false,
                            None, // 在实际候选发送前统一扣除输出预留并核算输入。
                            |_| {},
                        )
                        .await
                        .map(|outcome| crate::runtime::SpawnExecutionOutput {
                            text: outcome.text,
                            completion_reason: outcome.completion_reason,
                        })
                })
            },
        );
        tools.set_spawn_outcome_executor(spawn_exec);
    }
    let orch = Orchestrator {
        registry: registry.clone(),
        orch_provider: provider,
        model_pool: pool,
        failover: Arc::new(FailoverState::default()),
        remote_enabled: remote.is_some(),
        remote,
        unit_runtime,
        tools,
        store: store.clone(),
        memory: memory.clone(),
        knowledge: knowledge.clone(),
        memory_enabled: cfg.memory_enabled,
        memory_recall_limit: cfg.memory_recall_limit,
        memory_md_path: cfg.memory_md_path.clone(),
        knowledge_inject_top_k: cfg.knowledge_inject_top_k,
        knowledge_inject_max_chars: cfg.knowledge_inject_max_chars,
        events: events.clone(),
        orch_model: cfg.llm.model.clone(),
        memory_semantic_model: cfg.memory_semantic_model.clone(),
        speech_target: cfg.speech_model.clone(),
        stt_target: cfg.stt_model.clone(),
        vision_relay_target: cfg.vision_relay_model.clone(),
        image_gen_target: cfg.image_gen_model.clone(),
        max_concurrency: cfg.max_concurrency,
        max_unit_steps: cfg.automation.unit_max_steps,
        queue_draining: parking_lot::Mutex::new(std::collections::HashSet::new()),
        auto_adapt: cfg.automation.auto_adapt,
        config_snapshot: Arc::new(parking_lot::RwLock::new(cfg.clone())),
        nexus_leases: crate::nexus::LinkLeases::new(&cfg.nexus.links),
    };
    // 语音合成回接（assistant-parity T2）：speech_reply 工具 → orchestrator
    // speak_audio（能力槽位链：组覆盖 speech → 全局 speech → tts-1 兜底）。
    // build_orchestrator 无 Arc 环境无法拿 Weak——回接在 Core::new 装配处完成
    // （orchestrator 进 Arc 之后）；这里只负责把 tools 交出去。
    Ok(orch)
}

// ---------------------------------------------------------------- [meta] 提议应用辅助（meta-agent）

/// prompt 类应用：组内提示词追加补段（锚点注释定位）+ 旧版备份 history/
fn append_prompt_patch(orch: &Orchestrator, target: &str, patch: &str) -> anyhow::Result<String> {
    let Some(gdir) = orch.registry.group_dir_of_agent(target) else {
        anyhow::bail!("个体不在激活组内（提示词补段只作用于组内成员）: {target}");
    };
    let prompt_file = gdir.join("prompts").join(format!("{target}.md"));
    let old = std::fs::read_to_string(&prompt_file).unwrap_or_default();
    // 备份旧版（history/ 按时间戳命名,可手工回滚）
    let hist_dir = gdir.join("prompts").join("history");
    std::fs::create_dir_all(&hist_dir)?;
    let stamp = crate::types::now_iso().replace(':', "-");
    std::fs::write(hist_dir.join(format!("{target}-{stamp}.md")), &old)?;
    // 追加补段（锚点注释 = 生成时间,人工可 grep 定位全部元智能体改动）
    let anchor = format!("<!-- meta: {} -->", crate::types::now_iso());
    let new = format!("{old}\n\n{anchor}\n{patch}\n");
    std::fs::write(&prompt_file, new)?;
    Ok(format!(
        "提示词补段已应用: {target}（锚点 {anchor};旧版已备份 prompts/history/）"
    ))
}

/// roster 类应用：两阶段——先全量校验（agent_manage_op 干跑）,再逐 op 应用。
/// 应用中断时逆序回滚已应用项。
async fn apply_roster_ops(
    core: &Core,
    _target: &str,
    ops: &[serde_json::Value],
) -> anyhow::Result<String> {
    let orch = core.orchestrator.read().clone();
    let Some(meta) = orch.registry.active_group_meta() else {
        anyhow::bail!("无激活组");
    };
    if meta.builtin {
        anyhow::bail!("内置组的定义受保护：提议被拒绝");
    }
    // 阶段一：全量校验（对 add 校验可解析,对 remove/update 校验存在性）
    let mut checked: Vec<(String, serde_json::Value)> = Vec::new();
    for op in ops {
        let opk = op.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let ident = op.get("identifier").and_then(|v| v.as_str()).unwrap_or("");
        match opk {
            "add" => {
                let name = op.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if ident.is_empty() || name.is_empty() {
                    anyhow::bail!("add op 需要 identifier/name");
                }
                if orch.registry.get(ident).is_some() {
                    anyhow::bail!("个体已存在: {ident}");
                }
            }
            "remove" | "update" => {
                if orch.registry.get(ident).is_none() {
                    anyhow::bail!("个体不存在: {ident}");
                }
            }
            other => anyhow::bail!("未知 roster op: {other}"),
        }
        checked.push((opk.to_string(), op.clone()));
    }
    // 阶段二：逐 op 应用;记录已应用的反操作用于回滚。
    // roster 语义 → agent_manage 动作面映射:add=create / remove=delete
    let managed_op = |k: &str| -> String {
        match k {
            "add" => "create".to_string(),
            "remove" => "delete".to_string(),
            other => other.to_string(),
        }
    };
    let mut applied: Vec<(String, String)> = Vec::new(); // (op, identifier)
    for (opk, op) in &checked {
        // 每次应用前取最新组快照:前一个 op 可能改 primary/builtin 态,
        // 陈旧 meta 会误判(primary.is_none() 导致误设主智能体)
        let live_meta = orch
            .registry
            .active_group_meta()
            .unwrap_or_else(|| meta.clone());
        let res = orch.tools.agent_manage_op(&live_meta, &managed_op(opk), op);
        match res {
            Ok(_) => applied.push((
                opk.clone(),
                op.get("identifier")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            )),
            Err(e) => {
                // 逆序回滚
                for (aop, aid) in applied.iter().rev() {
                    let undo = if aop == "add" {
                        serde_json::json!({ "op": "delete", "identifier": aid })
                    } else {
                        serde_json::json!({ "op": "create", "identifier": aid, "name": aid, "description": "回滚占位（roster 中断恢复）" })
                    };
                    let lm = orch
                        .registry
                        .active_group_meta()
                        .unwrap_or_else(|| meta.clone());
                    let _ = orch.tools.agent_manage_op(&lm, "delete", &undo);
                }
                anyhow::bail!("roster 应用中断（{e}）;已回滚 {} 项", applied.len());
            }
        }
    }
    Ok(format!(
        "roster 提议已应用: {} 项操作全部成功",
        checked.len()
    ))
}

/// build 类应用：注册新个体（走 agent_manage create 同校验路径）
async fn register_new_agent(
    core: &Core,
    def: &serde_json::Value,
    prompt: &str,
) -> anyhow::Result<String> {
    let orch = core.orchestrator.read().clone();
    let Some(meta) = orch.registry.active_group_meta() else {
        anyhow::bail!("无激活组");
    };
    if meta.builtin {
        anyhow::bail!("内置组的定义受保护：不能在内置组建新个体");
    }
    let create_arg = serde_json::json!({
        "op": "create",
        "identifier": def.get("name").and_then(|v| v.as_str()).unwrap_or(""),
        "name": def.get("name").and_then(|v| v.as_str()).unwrap_or(""),
        "description": def
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("元智能体构建"),
        "domain": def.get("domain").and_then(|v| v.as_str()).unwrap_or(""),
        "tier": def.get("tier").and_then(|v| v.as_str()).unwrap_or("unit"),
        "prompt": prompt,
    });
    let out = orch.tools.agent_manage_op(&meta, "create", &create_arg)?;
    Ok(format!(
        "新个体已注册: {}（{}）",
        def.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
        serde_json::to_string(&out).unwrap_or_default()
    ))
}

// 原 lib.rs 内联测试整体迁出（纯搬移）→ core/tests.rs（Core 领域拆分第一批前置）；
// 拆分后经 core/mod.rs 挂载（tests 在 core/ 内部声明），此处不再重复挂载

#[cfg(test)]
#[path = "../tests/common/registry_fixture.rs"]
pub(crate) mod test_support;
