//! 轮次过程轨迹暂存 —— 思维链与工具调用的会话级收集器
//!
//! 服务端在轮次进行中收集两类过程数据：
//! - 思维链增量（orchestrator 的 Thinking 流）
//! - 工具调用记录（每次 execute_named 完成后的摘要）
//!
//! 消息收束（最终 orchestrator 消息落盘前）由 `drain` 一次性取走并随消息持久化——
//! 这是「过程收起栏」在刷新/换端后仍然可回看的数据来源（process-transparency 能力）。
//! 另含会话级取消令牌：工具循环可检查，受管进程可等待取消通知。

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::watch;

/// 单次工具调用记录（与前端 ToolCallItem 契约一致，camelCase 序列化）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallRecord {
    pub call_id: String,
    pub agent_id: String,
    pub tool: String,
    pub args: serde_json::Value,
    pub ok: bool,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub summary: String,
}

/// 仅宿主工具调用同步绑定到原动作；持久于原终端作业文档，不从参数/输出解析 jobId。
/// 缺少此绑定的旧回执仍可作普通工具回执，不能升级为已完成测试。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TerminalExecutionBinding {
    pub(crate) version: u8,
    pub(crate) store_root: std::path::PathBuf,
    pub(crate) session_id: String,
    pub(crate) session_created_at: String,
    pub(crate) session_domain: String,
    pub(crate) source_generation: String,
    pub(crate) workspace: std::path::PathBuf,
    pub(crate) root_session_id: String,
    pub(crate) root_session_created_at: String,
    pub(crate) root_session_domain: String,
    pub(crate) root_source_generation: String,
    pub(crate) root_execution_id: String,
    pub(crate) execution_id: String,
    pub(crate) action_id: String,
    pub(crate) call_id: String,
    pub(crate) command_tag: [u8; 32],
}

impl TerminalExecutionBinding {
    pub(crate) fn capture(
        store: &crate::store::Store,
        session: &str,
        call_id: &str,
        command: &str,
        root_session: &str,
        root_execution: &str,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(cfg!(unix), "当前平台没有终端学习证据的耐久写入后端");
        let source = store
            .get_session(session)?
            .ok_or_else(|| anyhow::anyhow!("终端来源会话不存在"))?;
        let owner = store
            .get_session(root_session)?
            .ok_or_else(|| anyhow::anyhow!("终端根会话不存在"))?;
        let source_scope = crate::skill_selection::freeze_source(store, &source)?;
        let root_scope = crate::skill_selection::freeze_source(store, &owner)?;
        let source_generation = source_scope
            .source_generation
            .as_deref()
            .filter(|generation| Self::valid_generation(generation))
            .ok_or_else(|| anyhow::anyhow!("原终端会话缺少宿主来源代际，不为旧来源补签"))?
            .to_owned();
        let root_source_generation = root_scope
            .source_generation
            .as_deref()
            .filter(|generation| Self::valid_generation(generation))
            .ok_or_else(|| anyhow::anyhow!("原终端根会话缺少宿主来源代际，不为旧根补签"))?
            .to_owned();
        let workspace = crate::workspace::pinned(
            source
                .workspace
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("终端证据缺少原项目绑定"))?,
        )?;
        anyhow::ensure!(
            owner
                .workspace
                .as_deref()
                .map(crate::workspace::pinned)
                .transpose()?
                .as_ref()
                == Some(&workspace)
                && !call_id.trim().is_empty()
                && call_id.len() <= 256
                && !root_execution.trim().is_empty()
                && root_execution.len() <= 256
                && !command.trim().is_empty(),
            "终端根、项目或启动调用不匹配"
        );
        // 根执行来自现有宿主预算/节点/peer域；不能把任意字符串包装成证明。
        let current_root = execution_id(root_session).as_deref() == Some(root_execution)
            || crate::execution_actions::CURRENT_NODE
                .try_with(|node| {
                    node.session_id == root_session && node.execution_id == root_execution
                })
                .unwrap_or(false)
            || crate::peer::current().is_some_and(|peer| {
                peer.root_session == root_session && peer.run_id == root_execution
            });
        anyhow::ensure!(current_root, "终端原根执行不可核验");
        let node = crate::execution_actions::CURRENT_NODE
            .try_with(Clone::clone)
            .ok();
        let execution = node
            .as_ref()
            .map(|node| node.execution_id.as_str())
            .unwrap_or(root_execution);
        anyhow::ensure!(
            node.as_ref()
                .is_none_or(|node| node.session_id == root_session),
            "终端节点不属于原预算根会话"
        );
        let actions = store.bounded_tool_actions(root_session)?;
        let mut matching = actions
            .iter()
            .filter(|action| action.call_id == call_id && action.evidence_session_id == session);
        let action = matching
            .next()
            .ok_or_else(|| anyhow::anyhow!("终端缺少原启动动作"))?;
        anyhow::ensure!(
            matching.next().is_none()
                && action.tool == "terminal"
                && action.state == crate::execution_actions::ActionState::Started
                && action.execution_id == execution
                && action.node == node
                && action.effect == crate::execution_actions::ActionEffect::MayWrite
                && action.finished_at.is_none()
                && action.receipt_recorded_at.is_none()
                && action.result_ok.is_none()
                && !source.created_at.is_empty()
                && !owner.created_at.is_empty(),
            "终端启动动作不唯一或已结束"
        );
        crate::skill_selection::check_source(store, &source_scope)?;
        crate::skill_selection::check_source(store, &root_scope)?;
        Ok(Self {
            version: 1,
            store_root: std::fs::canonicalize(store.root())?,
            session_id: session.into(),
            session_created_at: source.created_at,
            session_domain: source_scope.domain,
            source_generation,
            workspace,
            root_session_id: root_session.into(),
            root_session_created_at: owner.created_at,
            root_session_domain: root_scope.domain,
            root_source_generation,
            root_execution_id: root_execution.into(),
            execution_id: action.execution_id.clone(),
            action_id: action.id.clone(),
            call_id: call_id.into(),
            command_tag: Self::command_tag(command),
        })
    }

    pub(crate) fn command_tag(command: &str) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(command.trim().as_bytes()).into()
    }

    pub(crate) fn valid_generation(generation: &str) -> bool {
        generation.len() == 64 && generation.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
}

tokio::task_local! {
    static TERMINAL_EXECUTION: Option<TerminalExecutionBinding>;
}

pub(crate) async fn with_terminal_execution<F: std::future::Future>(
    binding: Option<TerminalExecutionBinding>,
    future: F,
) -> F::Output {
    TERMINAL_EXECUTION.scope(binding, future).await
}

pub(crate) fn terminal_execution() -> Option<TerminalExecutionBinding> {
    TERMINAL_EXECUTION.try_with(Clone::clone).ok().flatten()
}

/// 有序过程步骤：思考段落与工具调用按发生顺序交错（「按调用顺序显示每一次」数据源）。
/// 连续思考增量在采集时合并进同一段落，避免逐字成条。
/// 序列化陷阱：enum 的 rename_all 只作用于变体名（tag 值），**变体字段**必须各自带
/// rename_all（serde 语义）——此前写在容器级导致 call_id 落库为蛇形键，前端 camelCase
/// 读取失配、刷新后工具卡全部消失。alias 保留旧蛇形键的读取兼容（存量消息零迁移）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TraceStep {
    /// 思考段落（连续增量已合并）
    Thinking { text: String },
    /// 一次工具调用（callId 关联 ToolCallRecord）。
    /// 字段级 rename/alias：rename_all 不适用于 enum 变体字段，且会把 alias 目标
    /// 一并变形——必须逐字段写死 camelCase 键名 + 蛇形旧键别名（存量消息零迁移）
    Tool {
        #[serde(rename = "callId", alias = "call_id")]
        call_id: String,
    },
}

#[derive(Default)]
struct RoundState {
    execution_id: Option<String>,
    thinking: String,
    tools: Vec<ToolCallRecord>,
    steps: Vec<TraceStep>,
    activity: Vec<crate::types::CoreEvent>,
    cancelled: watch::Sender<bool>,
    steering: Vec<SteeringInput>,
    steering_open: bool,
}

/// 一条已被运行中会话接收、等待安全检查点消费的 steering。
#[derive(Debug, Clone)]
pub(crate) struct SteeringInput {
    pub(crate) id: String,
    pub(crate) sequence: u64,
    pub(crate) text: String,
    pub(crate) received_at: String,
}

#[derive(Debug)]
pub(crate) enum SteeringAdmissionError {
    NotRunning,
    Closed,
    QueueFull,
    Persistence(anyhow::Error),
}

fn next_steering_sequence() -> u64 {
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

/// 原子 admission：与轮次关闭/结束共用同一状态锁；运行中才持久化并暂存。
/// 不持有会话运行锁，也不触碰取消令牌。
pub(crate) fn admit_steering<F>(
    session_id: &str,
    text: &str,
    persist: F,
) -> Result<SteeringInput, SteeringAdmissionError>
where
    F: FnOnce() -> anyhow::Result<()>,
{
    let text = text.trim();
    let mut map = states().lock();
    let Some(state) = map.get_mut(session_id) else {
        return Err(SteeringAdmissionError::NotRunning);
    };
    if !state.steering_open {
        return Err(SteeringAdmissionError::Closed);
    }
    if state.steering.len() >= 32 {
        return Err(SteeringAdmissionError::QueueFull);
    }
    let input = SteeringInput {
        id: format!("st-{}", &crate::types::new_id()[..8]),
        sequence: next_steering_sequence(),
        text: text.to_string(),
        received_at: crate::types::now_iso(),
    };
    if let Err(error) = persist() {
        return Err(SteeringAdmissionError::Persistence(error));
    }
    state.steering.push(input.clone());
    Ok(input)
}

/// 安全检查点取走当前会话已接收的 steering，保持 admission 顺序。
pub(crate) fn take_steering(session_id: &str) -> Vec<SteeringInput> {
    states()
        .lock()
        .get_mut(session_id)
        .map(|state| std::mem::take(&mut state.steering))
        .unwrap_or_default()
}

/// 最终回复检查点：若还有 steering 则交给模型处理；队列为空时原子关闭 admission。
/// 关闭后到达的输入会由入口作为下一轮普通输入排队，绝不冒充当前轮已接收。
pub(crate) fn take_or_close_steering(session_id: &str) -> Vec<SteeringInput> {
    let mut map = states().lock();
    let Some(state) = map.get_mut(session_id) else {
        return Vec::new();
    };
    if !state.steering.is_empty() {
        return std::mem::take(&mut state.steering);
    }
    state.steering_open = false;
    Vec::new()
}

/// 删除会话时清理尚未消费的 steering。
pub(crate) fn clear_steering(session_id: &str) {
    if let Some(state) = states().lock().get_mut(session_id) {
        state.steering.clear();
        state.steering_open = false;
    }
}

fn states() -> &'static Mutex<HashMap<String, RoundState>> {
    static S: std::sync::OnceLock<Mutex<HashMap<String, RoundState>>> = std::sync::OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 追加思维链增量（同时并入有序步骤：与上一步同为思考则续写该段落）
pub fn push_thinking(session_id: &str, delta: &str) {
    if delta.is_empty() {
        return;
    }
    let delta = crate::tools::redact_str(delta);
    if delta.is_empty() {
        return;
    }
    let mut map = states().lock();
    let st = map.entry(session_id.to_string()).or_default();
    st.thinking.push_str(&delta);
    match st.steps.last_mut() {
        Some(TraceStep::Thinking { text }) => text.push_str(&delta),
        _ => st.steps.push(TraceStep::Thinking {
            text: delta.to_string(),
        }),
    }
}

/// Keep a bounded replay tail of meaningful live events for a console reconnect.
/// Token/thinking chunks are coalesced; completed runs discard the entire state.
pub fn push_activity_event(event: crate::types::CoreEvent) {
    if !matches!(
        event.kind.as_str(),
        "run.progress"
            | "orchestrator.token"
            | "orchestrator.thinking"
            | "unit.token"
            | "unit.thinking"
            | "tool.call"
            | "tool.result"
            | "terminal.started"
            | "terminal.updated"
            | "terminal.finished"
            | "spawn.started"
            | "spawn.finished"
    ) {
        return;
    }
    let mut map = states().lock();
    let Some(state) = map.get_mut(&event.session_id) else {
        return;
    };
    let delta_kind = matches!(
        event.kind.as_str(),
        "orchestrator.token" | "orchestrator.thinking" | "unit.token" | "unit.thinking"
    );
    if delta_kind {
        let agent = event.payload.get("agentId").and_then(|v| v.as_str());
        if let Some(last) = state.activity.last_mut().filter(|last| {
            last.kind == event.kind
                && last.payload.get("agentId").and_then(|v| v.as_str()) == agent
                && last
                    .payload
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s.len() < 16_384)
        }) {
            if let (Some(old), Some(next)) = (
                last.payload.get("delta").and_then(|v| v.as_str()),
                event.payload.get("delta").and_then(|v| v.as_str()),
            ) {
                let mut joined = String::with_capacity(old.len() + next.len());
                joined.push_str(old);
                joined.push_str(next);
                last.payload["delta"] = serde_json::Value::String(joined);
                return;
            }
        }
    }
    const MAX_ACTIVITY_EVENTS: usize = 128;
    if state.activity.len() == MAX_ACTIVITY_EVENTS {
        state.activity.remove(0);
    }
    state.activity.push(event);
}

/// A snapshot is read only while a round is active; it never creates round state.
pub fn activity_snapshot(session_id: &str) -> Vec<crate::types::CoreEvent> {
    states()
        .lock()
        .get(session_id)
        .map(|state| state.activity.clone())
        .unwrap_or_default()
}

/// 记录一次完成的工具调用（同步并入有序步骤）
pub fn push_tool(session_id: &str, record: ToolCallRecord) {
    let mut record = record;
    record.args = crate::tools::redact_json(&record.args);
    record.summary = crate::tools::redact_str(&record.summary);
    let mut map = states().lock();
    let st = map.entry(session_id.to_string()).or_default();
    st.steps.push(TraceStep::Tool {
        call_id: record.call_id.clone(),
    });
    st.tools.push(record);
}

/// 轮次收束时取走全部过程数据（取走即清空该类数据，取消令牌不受影响）
pub fn drain(session_id: &str) -> (Option<String>, Vec<ToolCallRecord>, Vec<TraceStep>) {
    let mut map = states().lock();
    let Some(st) = map.get_mut(session_id) else {
        return (None, Vec::new(), Vec::new());
    };
    let thinking = (!st.thinking.trim().is_empty()).then(|| std::mem::take(&mut st.thinking));
    let tools = std::mem::take(&mut st.tools);
    let steps = std::mem::take(&mut st.steps);
    (thinking, tools, steps)
}

/// 只读快照：工具轨迹摘要（元认知反思钩子输入——不取走数据，不打扰轮次收束）。
/// 输出「工具名(ok/failed)」序列，失败一目了然；截断到最近 12 条防提示膨胀。
pub fn snapshot_tool_trace(session_id: &str) -> String {
    let map = states().lock();
    let Some(st) = map.get(session_id) else {
        return String::new();
    };
    let n = st.tools.len();
    let start = n.saturating_sub(12);
    st.tools[start..]
        .iter()
        .map(|t| format!("{}({})", t.tool, if t.ok { "ok" } else { "failed" }))
        .collect::<Vec<_>>()
        .join(" → ")
}

/// Bounded, non-consuming evidence for a dispatched task's fallback report.
/// Arguments are kept out of reports; callers use only the recorded result summary.
pub fn snapshot_tool_records(session_id: &str, limit: usize) -> Vec<ToolCallRecord> {
    let map = states().lock();
    let Some(st) = map.get(session_id) else {
        return Vec::new();
    };
    st.tools[st.tools.len().saturating_sub(limit)..].to_vec()
}

/// 学习准入不能把被裁掉的工具记录当成完整来源，尤其不能遗漏同id的冲突失败回执。
pub(crate) fn snapshot_tool_records_complete_bounded(
    session_id: &str,
    limit: usize,
) -> anyhow::Result<Vec<ToolCallRecord>> {
    let map = states().lock();
    let Some(state) = map.get(session_id) else {
        return Ok(Vec::new());
    };
    anyhow::ensure!(state.tools.len() <= limit, "本轮工具来源超过完整读取上限");
    Ok(state.tools.clone())
}

/// 会话运行标志：chat 开始时置存在、结束移除（存在 = 有运行中轮次）
pub fn begin(session_id: &str) {
    let mut map = states().lock();
    let state = map.entry(session_id.to_string()).or_default();
    state
        .execution_id
        .get_or_insert_with(|| format!("exec-{}", crate::types::new_id()));
    state.steering.clear();
    state.steering_open = true;
}

/// Correlate delegated executions with the actual parent turn, not just its chat.
pub fn execution_id(session_id: &str) -> Option<String> {
    states()
        .lock()
        .get(session_id)
        .and_then(|state| state.execution_id.clone())
}

/// Own the round lifetime so errors, panics and cancelled futures release its state.
/// The caller must hold the session run lock for the lifetime of this guard.
pub(crate) struct RoundGuard(String);

impl RoundGuard {
    pub(crate) fn begin(session_id: &str) -> Self {
        begin(session_id);
        Self(session_id.to_owned())
    }
}

impl Drop for RoundGuard {
    fn drop(&mut self) {
        end(&self.0);
    }
}

/// 会话运行结束：移除整个轮次状态（含取消令牌）
pub fn end(session_id: &str) {
    states().lock().remove(session_id);
}

/// 会话是否有运行中轮次
pub fn is_running(session_id: &str) -> bool {
    states().lock().contains_key(session_id)
}

/// Number of live session turns, used to refuse a gateway restart that would interrupt work.
pub fn running_count() -> usize {
    states().lock().len()
}

/// 请求停止：置位取消令牌；返回会话是否有运行中轮次
pub fn request_cancel(session_id: &str) -> bool {
    let map = states().lock();
    match map.get(session_id) {
        Some(st) => {
            st.cancelled.send_replace(true);
            true
        }
        None => false,
    }
}

/// 检查点：会话是否已被请求停止
pub fn is_cancelled(session_id: &str) -> bool {
    states()
        .lock()
        .get(session_id)
        .map(|st| *st.cancelled.borrow())
        .unwrap_or(false)
}

/// 订阅实际启动时的轮次。轮次正常结束不应取消跨轮次的后台任务。
pub(crate) fn subscribe_cancel(session_id: &str) -> Option<watch::Receiver<bool>> {
    states()
        .lock()
        .get(session_id)
        .map(|st| st.cancelled.subscribe())
}

/// 只约束本次模型请求，不改变后台作业正常跨轮次的取消语义。
/// 在准备/锁等待之前冻结；旧轮次结束后，新轮次未取消也不能接收旧结果。
#[derive(Clone)]
pub(crate) struct ModelRequestFence {
    session: String,
    execution: Option<String>,
    cancellation: Option<watch::Receiver<bool>>,
}

#[derive(Debug, thiserror::Error)]
#[error("原模型请求所属轮次已被用户停止")]
pub(crate) struct ModelRequestCancelled;

impl ModelRequestFence {
    pub(crate) fn capture(session: &str) -> Self {
        let map = states().lock();
        let state = map.get(session);
        Self {
            session: session.into(),
            execution: state.and_then(|state| state.execution_id.clone()),
            cancellation: state.map(|state| state.cancelled.subscribe()),
        }
    }

    pub(crate) fn is_current_cancelled(&self) -> bool {
        let map = states().lock();
        let state = map.get(&self.session);
        self.cancellation
            .as_ref()
            .is_some_and(|receiver| *receiver.borrow())
            && state.is_some()
            && state.and_then(|state| state.execution_id.as_ref()) == self.execution.as_ref()
    }

    pub(crate) fn check(&self) -> anyhow::Result<()> {
        let map = states().lock();
        let state = map.get(&self.session);
        let current = state.is_some() == self.cancellation.is_some()
            && state.and_then(|state| state.execution_id.as_ref()) == self.execution.as_ref();
        let cancelled = self
            .cancellation
            .as_ref()
            .is_some_and(|receiver| *receiver.borrow());
        if current && cancelled {
            return Err(ModelRequestCancelled.into());
        }
        anyhow::ensure!(
            current && !cancelled,
            "原模型请求轮次已停止、结束或替换；不交付迟到结果，不重放或改绑新轮次"
        );
        Ok(())
    }

    pub(crate) fn cancellation(&self) -> Option<watch::Receiver<bool>> {
        self.cancellation.clone()
    }
}

pub(crate) async fn wait_for_cancel(cancellation: Option<watch::Receiver<bool>>) {
    if let Some(mut receiver) = cancellation {
        if receiver.wait_for(|cancelled| *cancelled).await.is_ok() {
            return;
        }
    }
    // 没有轮次，或其已正常结束：仍由任务自身的超时/显式 kill 管理。
    std::future::pending::<()>().await;
}

/// 共享引擎的worker由另一层持有JoinHandle；宿主退出仍须等已进入的
/// 回执记账段完成。close和enter同锁，关闭后不能由迟到worker领取新请求。
#[derive(Default)]
pub(crate) struct ModelReceiptWorkers {
    state: Mutex<(bool, usize)>,
    changed: tokio::sync::Notify,
}

pub(crate) struct ModelReceiptScope(std::sync::Arc<ModelReceiptWorkers>);
pub(crate) struct ModelReceiptWorker(std::sync::Arc<ModelReceiptWorkers>);

impl ModelReceiptScope {
    pub(crate) fn new() -> Self {
        Self(Default::default())
    }
    pub(crate) fn workers(&self) -> std::sync::Arc<ModelReceiptWorkers> {
        self.0.clone()
    }
    pub(crate) fn close(&self) {
        self.0.state.lock().0 = true;
    }
    pub(crate) async fn settle(&self) -> anyhow::Result<()> {
        self.close();
        let settled = async {
            loop {
                let changed = self.0.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.0.state.lock().1 == 0 {
                    return;
                }
                changed.await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), settled)
            .await
            .map_err(|_| {
                anyhow::anyhow!("原模型worker尚未确认收尾；不重发、换候选或交付正文")
                    .context(crate::tools::ModelUsageCommitUnconfirmed)
            })
    }
}

impl Drop for ModelReceiptScope {
    fn drop(&mut self) {
        self.close();
    }
}

impl ModelReceiptWorkers {
    pub(crate) fn enter(self: &std::sync::Arc<Self>) -> anyhow::Result<ModelReceiptWorker> {
        let mut state = self.state.lock();
        anyhow::ensure!(!state.0, "原模型宿主已收束，迟到worker不得领取发送");
        state.1 = state
            .1
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("模型worker计数溢出"))?;
        Ok(ModelReceiptWorker(self.clone()))
    }
}

impl Drop for ModelReceiptWorker {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.1 -= 1;
        drop(state);
        self.0.changed.notify_waiters();
    }
}

/// 本层持有原JoinHandle时，取消后仍接回同时完成的记账失败。
/// abort只是请求取消；有界等待未确认则保留费用未知类型，不继续候选链。
pub(crate) async fn abort_model_worker<T>(
    worker: &mut tokio::task::JoinHandle<anyhow::Result<T>>,
    fallback: anyhow::Error,
) -> anyhow::Error {
    worker.abort();
    match tokio::time::timeout(std::time::Duration::from_secs(2), worker).await {
        Ok(Ok(Err(error))) if error.is::<crate::tools::ModelUsageCommitUnconfirmed>() => error,
        Ok(_) => fallback,
        Err(_) => anyhow::anyhow!("原模型worker的回执/记账收尾未确认；不重发或换候选")
            .context(crate::tools::ModelUsageCommitUnconfirmed),
    }
}

/// 本轮已记录的工具调用数
pub fn tool_count(session_id: &str) -> usize {
    states()
        .lock()
        .get(session_id)
        .map(|st| st.tools.len())
        .unwrap_or(0)
}

#[cfg(test)]
mod model_receipt_worker_tests {
    use super::*;

    #[tokio::test]
    async fn 宿主收束先关新worker_仍等待原worker完成且_drop不能重开() {
        let scope = ModelReceiptScope::new();
        let workers = scope.workers();
        let original = workers.enter().unwrap();
        scope.close();
        assert!(workers.enter().is_err());
        let settled = scope.settle();
        tokio::pin!(settled);
        tokio::select! {
            biased;
            result = &mut settled => panic!("原worker尚未释放却已确认收尾: {result:?}"),
            _ = tokio::task::yield_now() => {},
        }
        drop(original);
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut settled)
            .await
            .unwrap()
            .unwrap();
        assert!(workers.enter().is_err());
        let dropped = ModelReceiptScope::new();
        let workers = dropped.workers();
        drop(dropped);
        assert!(
            workers.enter().is_err(),
            "取消整个宿主future也不允许迟到worker重新发送"
        );
    }

    #[tokio::test]
    async fn abort接回已完成的用量错误_不被普通取消原因覆盖() {
        let mut worker = tokio::spawn(async {
            Err::<(), _>(
                anyhow::anyhow!("isolated unconfirmed receipt")
                    .context(crate::tools::ModelUsageCommitUnconfirmed),
            )
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !worker.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let error = abort_model_worker(&mut worker, anyhow::anyhow!("ordinary cancellation")).await;
        assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
        let mut pending = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        let error =
            abort_model_worker(&mut pending, anyhow::anyhow!("ordinary cancellation")).await;
        assert!(!error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
        assert!(error.to_string().contains("ordinary cancellation"));
    }
}

#[cfg(test)]
mod serde_contract_tests {
    use super::*;

    #[test]
    fn steering_admission_is_fifo_and_closes_atomically() {
        let session = format!("steer-round-{}", crate::types::new_id());
        begin(&session);
        let persisted = std::cell::Cell::new(0);
        let first = admit_steering(&session, "第一条", || {
            persisted.set(persisted.get() + 1);
            Ok(())
        })
        .unwrap();
        let second = admit_steering(&session, "第二条", || {
            persisted.set(persisted.get() + 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(persisted.get(), 2);
        assert!(first.sequence < second.sequence);
        let pending = take_steering(&session);
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].text, "第一条");
        assert_eq!(pending[1].text, "第二条");

        assert!(take_or_close_steering(&session).is_empty());
        let called = std::cell::Cell::new(false);
        assert!(matches!(
            admit_steering(&session, "迟到输入", || {
                called.set(true);
                Ok(())
            }),
            Err(SteeringAdmissionError::Closed)
        ));
        assert!(!called.get(), "已关闭的轮次不能持久化为 steering");
        end(&session);
    }

    #[test]
    fn activity_snapshot_coalesces_deltas_and_is_scoped_to_live_round() {
        let session = format!("activity-round-{}", crate::types::new_id());
        begin(&session);
        push_activity_event(crate::types::CoreEvent {
            kind: "run.progress".into(),
            session_id: session.clone(),
            payload: serde_json::json!({"stage":"preparing", "message":"准备检查项目"}),
        });
        for delta in ["先看", "一下配置", "再开始"] {
            push_activity_event(crate::types::CoreEvent {
                kind: "orchestrator.token".into(),
                session_id: session.clone(),
                payload: serde_json::json!({"delta": delta}),
            });
        }
        let events = activity_snapshot(&session);
        assert_eq!(events.len(), 2, "文本增量应合并，保留准备状态");
        assert_eq!(events[1].payload["delta"], "先看一下配置再开始");
        assert!(activity_snapshot("another-session").is_empty());
        end(&session);
        assert!(
            activity_snapshot(&session).is_empty(),
            "轮次收束后不应恢复旧活动"
        );
    }

    #[test]
    fn 模型请求冻结原轮次_取消结束或新轮次均不恢复旧结果资格() {
        let session = format!("fence-{}", crate::types::new_id());
        let before = ModelRequestFence::capture(&session);
        assert!(before.check().is_ok());
        begin(&session);
        assert!(before.check().is_err());
        let original = ModelRequestFence::capture(&session);
        assert!(original.check().is_ok());
        assert!(request_cancel(&session));
        assert!(original.check().unwrap_err().is::<ModelRequestCancelled>());
        assert!(original.is_current_cancelled());
        end(&session);
        begin(&session);
        assert!(!is_cancelled(&session));
        assert!(!original.is_current_cancelled());
        assert!(!original.check().unwrap_err().is::<ModelRequestCancelled>());
        let next = ModelRequestFence::capture(&session);
        assert!(next.check().is_ok());
        end(&session);
        assert!(next.check().is_err());
        assert!(original.check().is_err());
    }

    /// 序列化契约回归（P0 修复）：工具步骤键名 MUST 为 camelCase（callId），
    /// 且读取兼容旧蛇形键（call_id）——存量消息零迁移。
    /// 此前容器级 rename_all 对 enum 变体字段不生效，落库蛇形键导致
    /// 前端 callId 关联全失配、刷新后工具卡消失。
    #[test]
    fn 工具步骤_序列化键名契约() {
        // 1) 序列化：出 callId，不出蛇形 call_id
        let j = serde_json::to_string(&TraceStep::Tool {
            call_id: "t1".into(),
        })
        .unwrap();
        assert!(j.contains("\"callId\""), "序列化应含 callId：{j}");
        assert!(!j.contains("call_id"), "序列化不应含蛇形键：{j}");
        // tag 值维持小写（前端按 kind=tool 分支渲染）
        assert!(j.contains("\"kind\":\"tool\""), "tag 值应为 tool：{j}");

        // 2) 反序列化：吃 camelCase（新数据）
        let v: TraceStep = serde_json::from_str(r#"{"kind":"tool","callId":"t2"}"#).unwrap();
        match v {
            TraceStep::Tool { call_id } => assert_eq!(call_id, "t2"),
            other => panic!("应解析为 Tool：{other:?}"),
        }

        // 3) 反序列化：吃蛇形旧键（存量消息兼容）
        let v: TraceStep = serde_json::from_str(r#"{"kind":"tool","call_id":"t3"}"#).unwrap();
        match v {
            TraceStep::Tool { call_id } => assert_eq!(call_id, "t3"),
            other => panic!("应解析为 Tool：{other:?}"),
        }

        // 4) 思考段落序列化形态不受影响
        let j = serde_json::to_string(&TraceStep::Thinking { text: "hi".into() }).unwrap();
        assert!(j.contains("\"kind\":\"thinking\""), "思考 tag：{j}");
        let v: TraceStep = serde_json::from_str(&j).unwrap();
        assert!(matches!(v, TraceStep::Thinking { ref text } if text == "hi"));
    }
}
