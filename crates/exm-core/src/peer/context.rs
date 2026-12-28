//! 宿主任务局部绑定。模型不能以参数选择actor、项目、根预算或取消范围。
use super::{store::now_ms, PeerStore, *};
use crate::{
    provider::{ChatRequest, ChatResponse, LlmProvider},
    tools::{ToolGateway, ToolResult},
    types::ToolName,
};
use anyhow::{ensure, Context, Result};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
};

#[derive(Default)]
struct ProjectState {
    gate: Arc<tokio::sync::RwLock<()>>,
    epoch: AtomicU64,
}
#[derive(Clone)]
pub(crate) struct PeerContext {
    pub service: Arc<PeerStore>,
    pub run_id: String,
    pub root_session: String,
    pub instance_id: String,
    pub agent_id: String,
    pub session_id: String,
    pub deadline: tokio::time::Instant,
    project: Arc<ProjectState>,
    observed_epoch: Arc<AtomicU64>,
    reads: Arc<Mutex<BTreeMap<PathBuf, String>>>,
    history: Arc<Mutex<Vec<crate::provider::ChatMessage>>>,
    registry: Arc<crate::registry::LocalRegistry>,
}
tokio::task_local! { pub(crate) static CURRENT: PeerContext; }
pub(crate) fn current() -> Option<PeerContext> {
    CURRENT.try_with(Clone::clone).ok()
}

impl PeerContext {
    pub(crate) fn new(
        service: Arc<PeerStore>,
        run: &PeerRun,
        member: &PeerInstance,
        registry: Arc<crate::registry::LocalRegistry>,
    ) -> Result<Self> {
        static PROJECTS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<ProjectState>>>> = OnceLock::new();
        let workspace = crate::workspace::pinned(&run.workspace)?;
        let project = PROJECTS
            .get_or_init(Default::default)
            .lock()
            .entry(workspace)
            .or_default()
            .clone();
        let epoch = service.project_version(&run.workspace)?;
        project.epoch.fetch_max(epoch, Ordering::SeqCst);
        Ok(Self {
            service,
            run_id: run.id.clone(),
            root_session: run.session_id.clone(),
            instance_id: member.id.clone(),
            agent_id: member.definition_id.clone(),
            session_id: member.evidence_session.clone(),
            deadline: tokio::time::Instant::now()
                + std::time::Duration::from_millis(
                    run.deadline_at_ms.saturating_sub(now_ms()).min(MAX_RUN_MS),
                ),
            project,
            observed_epoch: Arc::new(AtomicU64::new(epoch)),
            reads: Default::default(),
            history: Default::default(),
            registry,
        })
    }
    pub(crate) fn check(&self) -> Result<PeerRun> {
        ensure!(
            tokio::time::Instant::now() < self.deadline
                && !crate::round_trace::is_cancelled(&self.root_session)
                && !crate::round_trace::is_cancelled(&self.session_id),
            "平级任务/实例已停止或超时"
        );
        self.service
            .begin_tool(&self.run_id, &self.session_id, &self.agent_id, true)?;
        let run = self.service.read(&self.root_session, &self.run_id)?;
        ensure!(
            self.registry.group_meta(&run.group_id).is_some()
                && self
                    .registry
                    .agents_in_group(&run.group_id)
                    .iter()
                    .any(|member| member.identifier == self.agent_id),
            "原组/成员当前资格已撤下；冻结快照不是持续执行授权"
        );
        Ok(run)
    }
    pub(crate) fn private_history(&self) -> Vec<crate::provider::ChatMessage> {
        let mut history = self.history.lock().clone();
        // 审批/取消可能在tool feedback落入下一次模型请求前结束；不携带悬空tool-call协议。
        if history
            .last()
            .is_some_and(|message| message.role == "assistant" && !message.tool_calls.is_empty())
        {
            history.pop();
        }
        history
    }
    pub(crate) fn save_private_history(
        &self,
        messages: &[crate::provider::ChatMessage],
        response: &ChatResponse,
    ) -> Result<()> {
        let mut history: Vec<_> = messages
            .iter()
            .filter(|message| message.role != "system")
            .cloned()
            .collect();
        let mut assistant = crate::provider::ChatMessage::assistant(response.content.clone());
        assistant.tool_calls = response.tool_calls.clone();
        history.push(assistant);
        ensure!(
            serde_json::to_vec(&history)?.len() <= 128 * 1024,
            "实例私有上下文超过硬上限；不截断工具因果链"
        );
        *self.history.lock() = history;
        Ok(())
    }
    /// 指令维护已经领取共同治理claim；同ID占用peer根/实例额度，只有精确结算后返回正文。
    /// 不使用普通chat包装，避免再领一份claim或把instruction_memory记成peer_model。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn instruction_chat_checked(
        &self,
        provider: &dyn LlmProvider,
        request: ChatRequest,
        attempt: &str,
        reserved: u64,
        model: &str,
        deadline: tokio::time::Instant,
        mut validate: impl FnMut() -> Result<()>,
    ) -> Result<ChatResponse> {
        ensure!(
            !self.service.model_usage_unconfirmed(&self.run_id),
            crate::tools::ModelUsageCommitUnconfirmed
        );
        let deadline = deadline.min(self.deadline);
        let root_fence = crate::round_trace::ModelRequestFence::capture(&self.root_session);
        let member_fence = crate::round_trace::ModelRequestFence::capture(&self.session_id);
        self.check()?;
        root_fence.check()?;
        member_fence.check()?;
        validate()?;
        ensure!(
            tokio::time::Instant::now() < deadline,
            "平级前置指令维护已超过原根或维护截止，未发送"
        );
        ensure!(
            model
                .split_once('/')
                .is_some_and(|(profile, selected)| !profile.is_empty() && selected == request.model)
                && request.tools.is_empty()
                && request
                    .max_tokens
                    .is_some_and(|tokens| (1..=2048).contains(&tokens)),
            "指令维护模型/输出限额或工具面不符，未领取peer额度"
        );
        let encoded = serde_json::to_vec(&(
            &request.messages,
            &request.tools,
            &request.model,
            &request.key_hint,
            request.temperature.to_bits(),
            request.max_tokens,
            &request.reasoning,
            provider.name(),
        ))?;
        ensure!(
            encoded.len() <= 128 * 1024,
            "平级指令维护输入超过硬上限，未发送"
        );
        let fingerprint = format!("{:x}", Sha256::digest(&encoded));
        let claim = self.service.reserve_instruction_model(
            &self.run_id,
            &self.instance_id,
            attempt,
            reserved,
            model,
            &fingerprint,
        )?;
        let response = tokio::select! {
            biased;
            // 同poll返回的真实用量/typed未知优先；不能先选取消而丢掉已Ready回执。
            result = crate::provider::chat_single_attempt_checked(provider, request, deadline, 16 * 1024, || {
                self.check()?; root_fence.check()?; member_fence.check()?; validate()
            }) => result,
            _ = crate::round_trace::wait_for_cancel(root_fence.cancellation()) => anyhow::bail!("平级根停止；指令维护用量可能未知，保留两层预留，不重发"),
            _ = crate::round_trace::wait_for_cancel(member_fence.cancellation()) => anyhow::bail!("平级实例停止；指令维护用量可能未知，保留两层预留，不重发"),
        };
        let response = match response {
            Ok(response) => response,
            Err(error) if error.is::<crate::tools::ModelUsageCommitUnconfirmed>() => {
                let _ = self
                    .service
                    .halt_model_usage_unconfirmed_bound(&self.run_id, &self.root_session);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let mut receipt_accounting = super::model_gateway::KnownReceiptAccounting::new(self);
        self.service.settle_model_response(
            &claim,
            &self.root_session,
            response.prompt_tokens,
            response.completion_tokens,
        )?;
        receipt_accounting.confirm();
        // 已知回执先结算；正文是否仍可发布由调用方按原来源/截止再次检查。
        Ok(response)
    }
}

/// 包含自动模型分配/协调/执行/汇报，领取后任何错误或Drop都不退调用次数。
#[cfg(all(test, unix))]
pub(crate) async fn chat(provider: &dyn LlmProvider, request: ChatRequest) -> Result<ChatResponse> {
    chat_checked(provider, request, || Ok(())).await
}

/// 耐久预留可能等待同根锁；发送前重查，不跨await持有指令/投影锁。
pub(crate) async fn chat_checked(
    provider: &dyn LlmProvider,
    mut request: ChatRequest,
    mut validate: impl FnMut() -> Result<()>,
) -> Result<ChatResponse> {
    validate()?;
    let Some(context) = current() else {
        return provider.chat(request).await;
    };
    let root_fence = crate::round_trace::ModelRequestFence::capture(&context.root_session);
    let member_fence = crate::round_trace::ModelRequestFence::capture(&context.session_id);
    root_fence.check()?;
    member_fence.check()?;
    context.check()?;
    request.max_tokens = Some(request.max_tokens.unwrap_or(2048).min(2048));
    let encoded = serde_json::to_vec(&(
        &request.messages,
        &request.tools,
        &request.model,
        &request.key_hint,
        request.temperature.to_bits(),
        request.max_tokens,
        &request.reasoning,
        provider.name(),
    ))?;
    let bytes = encoded.len();
    ensure!(bytes <= 128 * 1024, "平级单次模型输入超过128KiB");
    let reserve = (bytes as u64).saturating_add(2048);
    let fingerprint = format!("{:x}", Sha256::digest(&encoded));
    let claim = context.service.reserve_model(
        &context.run_id,
        &context.instance_id,
        reserve,
        &request.model,
        &fingerprint,
    )?;
    context.check()?;
    validate()?;
    let response = tokio::select! {
        biased;
        _ = crate::round_trace::wait_for_cancel(root_fence.cancellation()) => anyhow::bail!("平级根任务已停止；调用/费用可能未知，不重发"),
        _ = crate::round_trace::wait_for_cancel(member_fence.cancellation()) => anyhow::bail!("平级实例已停止；调用/费用可能未知，不重发"),
        result = crate::provider::chat_single_attempt_checked(provider, request, context.deadline, 512 * 1024, || {
            root_fence.check()?; member_fence.check()?; context.check()?; validate()
        }) => result?,
    };
    context
        .service
        .settle_model(&claim, response.prompt_tokens, response.completion_tokens)?;
    context.check()?;
    root_fence.check()?;
    member_fence.check()?;
    Ok(response)
}

/// 写锁覆盖审批、执行和回执；无法由宿主核验完整写集合的效果在派发前拒绝。
pub(crate) async fn with_tool<F>(
    gateway: &ToolGateway,
    agent: &str,
    session: &str,
    name: &str,
    args: &serde_json::Value,
    future: F,
) -> ToolResult
where
    F: Future<Output = ToolResult>,
{
    let Some(context) = current() else {
        return future.await;
    };
    let prepare = || -> Result<()> {
        ensure!(
            context.session_id == session && context.agent_id == agent,
            "工具调用者不是宿主冻结实例"
        );
        let run = context.check()?;
        let frozen = run
            .instances
            .get(&context.instance_id)
            .context("实例不在冻结roster")?;
        ensure!(
            frozen.tool_names.iter().any(|allowed| allowed == name),
            "工具不在本次冻结授权交集中"
        );
        let member = gateway
            .registry
            .agents_in_group(&run.group_id)
            .into_iter()
            .find(|member| member.identifier == agent)
            .context("平级成员已删除")?;
        if let Some(tool) = ToolName::parse(name) {
            let allowed = ToolGateway::scoped_runtime_allowlist(
                &member,
                gateway.registry.group_meta(&run.group_id).as_ref(),
                run.tool_scope,
            );
            ensure!(
                allowed.contains(&tool)
                    && !matches!(
                        tool,
                        ToolName::Spawn | ToolName::AgentManage | ToolName::Sessions
                    ),
                "平级提议不授予成员工具、递归派生或管理权"
            );
        } else if name != "peer" {
            ensure!(
                gateway.effective_tool_names(agent, session).contains(name),
                "扩展工具当前已撤下或不可用"
            );
        }
        if name == "terminal" {
            ensure!(
                args.get("background")
                    .is_none_or(|value| value == &serde_json::json!(false))
                    && !args
                        .get("interactive")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                "平级项目写lease不支持后台/交互进程；使用有界前台执行"
            );
        }
        Ok(())
    };
    if let Err(error) = prepare() {
        return ToolResult::err(error.to_string());
    }
    if name == "peer" {
        return future.await;
    }
    // 钩子也能改写任意文件；内建工具的已知路径不能替钩子声明写集合。
    if gateway.has_effectful_hooks() {
        return ToolResult::err(
            "平级工具钩子的写集合/版本不可核验，未派发；项目互斥不能代替资源版本校验",
        );
    }
    let writing = crate::execution_actions::action_effect(name, args)
        == crate::execution_actions::ActionEffect::MayWrite;
    enum Gate {
        Read(tokio::sync::OwnedRwLockReadGuard<()>),
        Write(tokio::sync::OwnedRwLockWriteGuard<()>),
    }
    let lock = async {
        if writing {
            Gate::Write(context.project.gate.clone().write_owned().await)
        } else {
            Gate::Read(context.project.gate.clone().read_owned().await)
        }
    };
    let gate = tokio::select! {
        biased;
        _ = crate::round_trace::wait_for_cancel(crate::round_trace::subscribe_cancel(&context.root_session)) => return ToolResult::err("平级根已停止，未取得项目锁"),
        _ = crate::round_trace::wait_for_cancel(crate::round_trace::subscribe_cancel(&context.session_id)) => return ToolResult::err("实例已停止，未取得项目锁"),
        result = tokio::time::timeout_at(context.deadline, lock) => match result {
            Ok(gate) => gate, Err(_) => return ToolResult::err("平级项目锁等待超过根截止，未执行工具"),
        },
    };
    let read_version = if name == "read" {
        let snapshot = (|| -> Result<_> {
            let run = context.check()?;
            let path = bound_file_path(
                gateway,
                &PathBuf::from(run.workspace),
                args.get("path")
                    .and_then(|value| value.as_str())
                    .context("读取缺少文件路径")?,
            )?;
            context.reads.lock().remove(&path);
            let before = fingerprint(&path)?;
            Ok((path, before))
        })();
        match snapshot {
            Ok(snapshot) => Some(snapshot),
            Err(error) => return ToolResult::err(error.to_string()),
        }
    } else {
        None
    };
    // 显式读取guard字段，确保锁一直活到回执处理结束。
    match &gate {
        Gate::Read(guard) => {
            let _ = &**guard;
        }
        Gate::Write(guard) => {
            let _ = &**guard;
        }
    }
    if let Err(error) = prepare() {
        return ToolResult::err(error.to_string());
    }
    if writing {
        let paths = match mutation_paths(gateway, name, args) {
            Ok(paths) => paths,
            Err(error) => return ToolResult::err(error.to_string()),
        };
        if context.project.epoch.load(Ordering::SeqCst)
            != context.observed_epoch.load(Ordering::SeqCst)
        {
            return ToolResult::err(
                "共享项目版本已由其他实例推进；拒绝陈旧写入。保留草稿并报告受阻，不自动重基或重放",
            );
        }
        for path in &paths {
            match fingerprint(path) {
                Ok(Some(now)) if context.reads.lock().get(path) == Some(&now) => (),
                Ok(None) => (),
                Ok(Some(_)) => {
                    return ToolResult::err(
                        "修改现有文件前须经read读取本实例版本；未读更新不能覆盖",
                    )
                }
                Err(error) => return ToolResult::err(error.to_string()),
            }
        }
    }
    let node = match context
        .service
        .begin_tool(&context.run_id, session, agent, false)
    {
        Ok(Some(node)) => node,
        Ok(None) => return ToolResult::err("执行工具缺少认领事项"),
        Err(error) => return ToolResult::err(error.to_string()),
    };
    if writing {
        match context.service.start_project_write(
            &context.run_id,
            &context.instance_id,
            context.observed_epoch.load(Ordering::SeqCst),
        ) {
            Ok(epoch) => {
                // 在await之前推进，Drop仍留下版本和耐久pending，不再释放成可写。
                context.project.epoch.fetch_max(epoch, Ordering::SeqCst);
                context.observed_epoch.store(epoch, Ordering::SeqCst);
                context.reads.lock().clear();
            }
            Err(error) => return ToolResult::err(error.to_string()),
        }
    }
    let result = crate::execution_actions::CURRENT_NODE.scope(node, async {
        tokio::select! {
            biased;
            _ = crate::round_trace::wait_for_cancel(crate::round_trace::subscribe_cancel(&context.root_session)) => ToolResult::err("平级根已停止；已派发工具效果待核验，不重发"),
            _ = crate::round_trace::wait_for_cancel(crate::round_trace::subscribe_cancel(&context.session_id)) => ToolResult::err("实例已停止；已派发工具效果待核验，不重发"),
            _ = tokio::time::sleep_until(context.deadline) => ToolResult::err("平级根截止；已派发工具效果待核验，不重发"),
            result = future => result,
        }
    }).await;
    if writing {
        // 取消/截止分支未必产生动作回执；不能因“没有找到未知动作”误判为已确认。
        if !result.ok {
            return ToolResult::err(format!(
                "{}；写入可能已派发，保留耐久项目屏障；只读核验后由用户裁决，不重发",
                result.error.as_deref().unwrap_or("工具未确认成功")
            ));
        }
        if let Err(error) = context
            .service
            .finish_project_write(&context.run_id, &context.instance_id)
        {
            return ToolResult::err(format!("{error}；原工具可能已生效，不重发"));
        }
    }
    if result.ok {
        if let Some((path, before)) = read_version {
            let value = match fingerprint(&path) {
                Ok(Some(value)) if before.as_ref() == Some(&value) => value,
                _ => {
                    return ToolResult::err(
                        "文件在读取期间变化或版本不可核验；未登记写入前置版本，请显式重读",
                    )
                }
            };
            let run = match context.check() {
                Ok(run) => run,
                Err(error) => return ToolResult::err(error.to_string()),
            };
            let epoch = match context.service.project_version(&run.workspace) {
                Ok(epoch) => epoch,
                Err(error) => return ToolResult::err(format!("读取后的项目版本核验失败：{error}")),
            };
            context.project.epoch.fetch_max(epoch, Ordering::SeqCst);
            let mut reads = context.reads.lock();
            // 无关文件的读取只能刷新项目观察点，不能保留其他文件的旧写前置版本。
            if context.observed_epoch.load(Ordering::SeqCst) != epoch {
                reads.clear();
            }
            context.observed_epoch.store(epoch, Ordering::SeqCst);
            reads.insert(path, value);
        }
    }
    drop(gate);
    match context.check() {
        Ok(_) => result,
        Err(error) => ToolResult::err(format!(
            "{error}；工具可能已提交，未交付迟到结果，不回滚或重发"
        )),
    }
}
fn fingerprint(path: &std::path::Path) -> Result<Option<String>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        file.metadata()?.is_file(),
        "平级修改目录或链接需要独立资源owner，不能以文件版本授权"
    );
    let mut bytes = Vec::new();
    file.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 8 * 1024 * 1024, "共享文件超过版本核对硬上限");
    Ok(Some(format!("{:x}", Sha256::digest(&bytes))))
}
fn bound_file_path(gateway: &ToolGateway, root: &std::path::Path, raw: &str) -> Result<PathBuf> {
    // resolve_safe 是实际文件工具的解析规则（含trim）。校验路径必须和执行目标相同，
    // 不能把反斜杠/空白等规范化差异变成“核对不存在路径、改写另一个文件”。
    let path = gateway.editor_path_in(root, raw.trim())?;
    ensure!(
        gateway.resolve_safe(raw)? == path,
        "共享文件核验路径与工具执行路径不符，未派发"
    );
    Ok(path)
}
fn mutation_paths(
    gateway: &ToolGateway,
    name: &str,
    args: &serde_json::Value,
) -> Result<Vec<PathBuf>> {
    let context = current().context("共享写集合缺少宿主实例绑定")?;
    let run = context.check()?;
    let root = PathBuf::from(run.workspace);
    let mut paths = Vec::new();
    match name {
        "edit" | "filesystem" => {
            let op = args.get("op").and_then(|value| value.as_str()).unwrap_or("write");
            ensure!(name == "edit" || matches!(op, "write" | "delete" | "rename"), "该文件操作缺少可核验的资源owner/版本，未派发");
            paths.push(bound_file_path(gateway, &root, args.get("path").and_then(|value| value.as_str()).context("缺少文件路径")?)?);
            if name == "filesystem" && op == "rename" {
                paths.push(bound_file_path(gateway, &root, args.get("newPath").and_then(|value| value.as_str()).context("rename缺少目标路径")?)?);
            }
        }
        "patch" => {
            // 与实际执行共享解析器，不把hunk中的---/+++内容或不同路径规则当作写集合。
            let patches = crate::patch::parse_unified_diff(args.get("patch").and_then(|value| value.as_str()).context("缺少patch")?)?;
            ensure!(patches.len() <= 64, "共享patch写集合超限");
            for patch in patches { paths.push(bound_file_path(gateway, &root, &patch.path)?); }
        }
        // terminal/MCP/自定义/插件等没有可信写集合；模型自报path或命令名都不是证明。
        _ => anyhow::bail!("工具写集合/资源版本不可核验，未派发；请使用可核验的文件工具或报告受阻，项目互斥不授权未知写入"),
    }
    ensure!(
        !paths.is_empty() && paths.len() <= 64,
        "共享写集合为空或超限，未派发"
    );
    paths.sort();
    paths.dedup();
    Ok(paths)
}

#[cfg(all(test, unix))]
#[path = "boundary_tests.rs"]
mod boundary_tests;
