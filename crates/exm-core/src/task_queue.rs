//! 会话任务队列（task-queue）：智能体在执行当前任务时收到新任务，可自主决定
//! 「并行做」（spawn 子任务立即跑）或「排队」（等当前任务完成后串行执行）。
//!
//! 设计口径（与 todo/image_stash 同族）：
//! - 进程内注册表：任务是「轮次级运行时关注」，重启清零合理（spawn 后台注册表同口径）
//! - parallel 模式 = 复用 spawn 执行器（独立上下文/白名单/并发闸/超时，全部现成）
//! - queued 模式 = 队列暂存；轮次收束钩子（orchestrator）出队下一条继续跑
//! - 事件面：task_queue.updated 广播（WebUI 对话页实时渲染队列状态）
//!
//! 并行/排队的决策权在智能体：工具 schema 说明里给出决策依据
//! （新任务与当前任务是否共享写入路径/是否依赖当前产出）。

use std::collections::HashMap;
use std::sync::OnceLock;

/// 单条队列任务
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct QueuedTask {
    /// tq-<8位id>
    pub id: String,
    /// 会话内单调序号（1 起，按接收顺序；展示与排序口径，不重复）
    #[serde(rename = "seq")]
    pub seq: u64,
    /// 自包含任务书（子任务看不到会话历史，同 spawn 纪律）
    pub task: String,
    /// parallel（已并行派生）| queued（排队中）
    #[serde(rename = "runMode")]
    pub run_mode: String,
    /// queued | dispatching | running | done | failed | cancelled | blocked | pending_recovery
    pub status: String,
    /// parallel 模式关联的后台 spawn id（回收结果用）
    #[serde(rename = "spawnId", default, skip_serializing_if = "String::is_empty")]
    pub spawn_id: String,
    /// 来源入口（chat / http / cli / tui / webui……审计与回执区分普通 steering 与显式入队）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// 项目归属（工作区根路径；空 = 非项目会话）。跨项目查询/编辑/删除按此拒绝。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// 乐观并发版本：每次编辑/状态迁移 +1；调用方带旧 revision 的写入被拒绝
    #[serde(default = "default_revision")]
    pub revision: u64,
    /// 入队时间（ISO）
    pub created_at: String,
    /// 终态时间（ISO；非终态跳过）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// 终态摘要（done=结论预览 / failed|cancelled=原因）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// 审计轨迹：编辑/移动/状态迁移的简要记录（旧文本不保留正文，防重放）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audit: Vec<String>,
}

/// 用户显式授权的一批顺序队列任务。授权只捕获当时已有的 queued 条目；
/// 授权后新增的条目不会被隐式吸收到本批次。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueBatch {
    pub batch_id: String,
    pub task_ids: Vec<String>,
    /// authorized | running | done | stopped | blocked | pending_recovery
    pub status: String,
    pub authorized_at: String,
    pub authorized_by: String,
    /// 授权时的能力边界；重启或重新查询不得把批次提升到更宽范围。
    #[serde(default = "default_batch_scope")]
    pub tool_scope: crate::types::ToolScope,
    #[serde(default)]
    pub stop_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueSnapshot {
    pub items: Vec<QueuedTask>,
    pub batch: Option<QueueBatch>,
    pub running: usize,
    pub queued: usize,
}

fn default_revision() -> u64 {
    1
}

fn default_batch_scope() -> crate::types::ToolScope {
    crate::types::ToolScope::Tools
}

fn queues() -> &'static parking_lot::Mutex<HashMap<String, QueueState>> {
    static Q: OnceLock<parking_lot::Mutex<HashMap<String, QueueState>>> = OnceLock::new();
    Q.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

/// 会话队列状态：条目 + 已分配的单调序号水位（会话内不重复）
#[derive(Default)]
struct QueueState {
    items: Vec<QueuedTask>,
    seq_watermark: u64,
    batch: Option<QueueBatch>,
    /// 已移除条目的 id 墓碑（防止 remove 后 edit/move 以旧 id 复活旧文本）
    removed: Vec<String>,
}

/// Only host code can bind a queue reservation to a spawn. Model arguments
/// cannot nominate a queue ID or borrow another session's reservation.
pub(crate) struct ParallelDispatch {
    pub session_id: String,
    pub task_id: String,
}

tokio::task_local! {
    pub(crate) static PARALLEL_DISPATCH: ParallelDispatch;
}

/// 单会话队列容量上限（防失控：智能体狂塞任务时明确拒绝而非静默堆积）
const QUEUE_CAP: usize = 20;

/// 入队（追加到队尾）。队列满返回 Err（工具层转结构化错误给模型）。
#[allow(clippy::too_many_arguments)]
pub fn enqueue(
    session_id: &str,
    task: &str,
    run_mode: &str,
    spawn_id: &str,
) -> Result<String, String> {
    enqueue_scoped(session_id, task, run_mode, spawn_id, "", None)
}

/// 带来源/项目归属的入队（显式 `/queue` 入口用；普通消息不走这里）。
/// 空 task / 超容量拒绝；返回完整 queue id。
pub fn enqueue_scoped(
    session_id: &str,
    task: &str,
    run_mode: &str,
    spawn_id: &str,
    source: &str,
    workspace: Option<&str>,
) -> Result<String, String> {
    let task = task.trim();
    if task.is_empty() {
        return Err("task 不能为空：请提供自包含任务书".into());
    }
    let mut q = queues().lock();
    let state = q.entry(session_id.to_string()).or_default();
    if state.items.len() >= QUEUE_CAP {
        return Err(format!(
            "任务队列已满（{QUEUE_CAP}）：请先完成或取消现有任务"
        ));
    }
    let id = format!("tq-{}", &crate::types::new_id()[..8]);
    state.seq_watermark += 1;
    let seq = state.seq_watermark;
    state.items.push(QueuedTask {
        id: id.clone(),
        seq,
        task: task.to_string(),
        run_mode: run_mode.to_string(),
        status: if run_mode == "parallel" {
            if spawn_id.is_empty() {
                "dispatching"
            } else {
                "running"
            }
        } else {
            "queued"
        }
        .into(),
        spawn_id: spawn_id.to_string(),
        source: source.to_string(),
        workspace: workspace.map(str::to_string),
        revision: default_revision(),
        created_at: crate::types::now_iso(),
        finished_at: None,
        note: None,
        audit: Vec::new(),
    });
    Ok(id)
}

/// 取会话全队列（时间正序；快照副本）。旧会话无队列 = 空列表。
pub fn list(session_id: &str) -> Vec<QueuedTask> {
    queues()
        .lock()
        .get(session_id)
        .map(|s| s.items.clone())
        .unwrap_or_default()
}

pub fn batch(session_id: &str) -> Option<QueueBatch> {
    queues().lock().get(session_id)?.batch.clone()
}

pub fn snapshot(session_id: &str) -> QueueSnapshot {
    let items = list(session_id);
    QueueSnapshot {
        running: items
            .iter()
            .filter(|t| matches!(t.status.as_str(), "dispatching" | "running"))
            .count(),
        queued: items.iter().filter(|t| t.status == "queued").count(),
        batch: batch(session_id),
        items,
    }
}

fn batch_is_active_status(status: &str) -> bool {
    matches!(status, "authorized" | "running")
}

fn scope_rank(scope: crate::types::ToolScope) -> u8 {
    match scope {
        crate::types::ToolScope::Chat => 0,
        crate::types::ToolScope::Tools => 1,
        crate::types::ToolScope::Computer => 2,
    }
}

fn no_wider_scope(
    requested: crate::types::ToolScope,
    previous: crate::types::ToolScope,
) -> crate::types::ToolScope {
    if scope_rank(requested) <= scope_rank(previous) {
        requested
    } else {
        previous
    }
}

/// 用户显式授权当前已有的顺序队列项连续推进。
pub fn authorize_batch(
    session_id: &str,
    authorized_by: &str,
    tool_scope: crate::types::ToolScope,
) -> Result<QueueBatch, String> {
    let mut q = queues().lock();
    let state = q.entry(session_id.to_string()).or_default();
    let tool_scope = state
        .batch
        .as_ref()
        .filter(|batch| {
            matches!(
                batch.status.as_str(),
                "pending_recovery" | "blocked" | "stopped"
            )
        })
        .map(|batch| no_wider_scope(tool_scope, batch.tool_scope))
        .unwrap_or(tool_scope);
    if let Some(batch) = &state.batch {
        if batch_is_active_status(&batch.status) {
            return Err(format!("已有队列批次正在运行（{}）", batch.batch_id));
        }
    }
    let task_ids: Vec<String> = state
        .items
        .iter()
        .filter(|task| task.run_mode == "queued" && task.status == "queued")
        .map(|task| task.id.clone())
        .collect();
    if task_ids.is_empty() {
        return Err("没有可授权连续推进的 queued 任务".into());
    }
    let batch = QueueBatch {
        batch_id: format!("tqb-{}", &crate::types::new_id()[..8]),
        task_ids,
        status: "authorized".into(),
        authorized_at: crate::types::now_iso(),
        authorized_by: authorized_by.trim().to_string(),
        tool_scope,
        stop_requested: false,
        reason: None,
    };
    state.batch = Some(batch.clone());
    Ok(batch)
}

pub fn batch_is_active(session_id: &str) -> bool {
    queues()
        .lock()
        .get(session_id)
        .and_then(|state| state.batch.as_ref())
        .map(|batch| batch.status == "running" && !batch.stop_requested)
        .unwrap_or(false)
}

/// 已授权但尚未取得会话运行槽的批次。普通轮次不得把它当作普通 queued
/// 队列自动推进；批次 runner 会在当前轮次结束后接管。
pub fn batch_is_authorized(session_id: &str) -> bool {
    queues()
        .lock()
        .get(session_id)
        .and_then(|state| state.batch.as_ref())
        .map(|batch| batch.status == "authorized" && !batch.stop_requested)
        .unwrap_or(false)
}

/// Check that a runner is still authorized for the exact batch it captured.
/// A stopped batch may be reauthorized while its old runner is waiting on the
/// session lock; that stale runner must not consume the replacement batch or
/// apply the old batch's capability scope to it.
pub fn batch_is_authorized_for(session_id: &str, batch_id: &str) -> bool {
    queues()
        .lock()
        .get(session_id)
        .and_then(|state| state.batch.as_ref())
        .is_some_and(|batch| {
            batch.batch_id == batch_id && batch.status == "authorized" && !batch.stop_requested
        })
}

/// Check ownership for a runner that may already have dequeued an item. The
/// batch remains owned while authorized or running, but a stop followed by a
/// replacement authorization invalidates the old runner immediately.
pub fn batch_is_owned_active(session_id: &str, batch_id: &str) -> bool {
    queues()
        .lock()
        .get(session_id)
        .and_then(|state| state.batch.as_ref())
        .is_some_and(|batch| {
            batch.batch_id == batch_id
                && batch_is_active_status(&batch.status)
                && !batch.stop_requested
        })
}

pub fn batch_is_stopped_for(session_id: &str, batch_id: &str) -> bool {
    queues()
        .lock()
        .get(session_id)
        .and_then(|state| state.batch.as_ref())
        .is_some_and(|batch| {
            batch.batch_id == batch_id && (batch.stop_requested || batch.status == "stopped")
        })
}

pub fn batch_is_stopped(session_id: &str) -> bool {
    queues()
        .lock()
        .get(session_id)
        .and_then(|state| state.batch.as_ref())
        .map(|batch| batch.stop_requested || batch.status == "stopped")
        .unwrap_or(false)
}

pub fn batch_has_running_task(session_id: &str) -> bool {
    let queues = queues().lock();
    let Some(state) = queues.get(session_id) else {
        return false;
    };
    let Some(batch) = state.batch.as_ref() else {
        return false;
    };
    state
        .items
        .iter()
        .any(|task| batch.task_ids.contains(&task.id) && task.status == "running")
}

pub fn batch_has_queued_task(session_id: &str) -> bool {
    let queues = queues().lock();
    let Some(state) = queues.get(session_id) else {
        return false;
    };
    let Some(batch) = state.batch.as_ref() else {
        return false;
    };
    state
        .items
        .iter()
        .any(|task| batch.task_ids.contains(&task.id) && task.status == "queued")
}

pub fn request_batch_stop(session_id: &str, reason: &str) -> Option<QueueBatch> {
    let mut q = queues().lock();
    let state = q.get_mut(session_id)?;
    let batch = state.batch.as_mut()?;
    if !batch_is_active_status(&batch.status) {
        return Some(batch.clone());
    }
    batch.stop_requested = true;
    batch.status = "stopped".into();
    batch.reason = Some(crate::tools::redact_str(reason).chars().take(500).collect());
    Some(batch.clone())
}

pub fn block_batch(session_id: &str, reason: &str) -> Option<QueueBatch> {
    let mut q = queues().lock();
    let state = q.get_mut(session_id)?;
    let batch = state.batch.as_mut()?;
    if !batch_is_active_status(&batch.status) {
        return Some(batch.clone());
    }
    batch.stop_requested = true;
    batch.status = "blocked".into();
    batch.reason = Some(crate::tools::redact_str(reason).chars().take(500).collect());
    Some(batch.clone())
}

fn finish_batch_if_complete_locked(state: &mut QueueState) {
    let Some(batch) = state.batch.as_mut() else {
        return;
    };
    if !batch_is_active_status(&batch.status) {
        return;
    }
    let all_terminal = batch.task_ids.iter().all(|id| {
        state
            .items
            .iter()
            .find(|task| &task.id == id)
            .map(|task| task.status != "queued" && task.status != "running")
            .unwrap_or(true)
    });
    if all_terminal {
        batch.status = "done".into();
        batch.reason = None;
    }
}

pub fn dequeue_next_batch(session_id: &str) -> Option<QueuedTask> {
    let batch_id = batch(session_id)?.batch_id;
    dequeue_next_batch_for(session_id, &batch_id)
}

/// 等锁后的旧runner只能消费原授权批次；检查与出队必须在同一队列锁内。
pub(crate) fn dequeue_next_batch_for(session_id: &str, expected_batch: &str) -> Option<QueuedTask> {
    let mut q = queues().lock();
    let state = q.get_mut(session_id)?;
    let task_ids = {
        let batch = state.batch.as_ref()?;
        if batch.batch_id != expected_batch
            || !batch_is_active_status(&batch.status)
            || batch.stop_requested
        {
            return None;
        }
        batch.task_ids.clone()
    };
    let slot = state.items.iter_mut().find(|task| {
        task_ids.iter().any(|id| id == &task.id)
            && task.run_mode == "queued"
            && task.status == "queued"
    });
    let Some(slot) = slot else {
        finish_batch_if_complete_locked(state);
        return None;
    };
    slot.status = "running".into();
    slot.revision += 1;
    if let Some(batch) = state.batch.as_mut() {
        batch.status = "running".into();
    }
    Some(slot.clone())
}

pub fn finish_batch_if_complete(session_id: &str) -> Option<QueueBatch> {
    let mut q = queues().lock();
    let state = q.get_mut(session_id)?;
    finish_batch_if_complete_locked(state);
    state.batch.clone()
}

/// 按 id 查单条（同会话作用域：跨会话 id 查不到 = 拒绝，不泄漏正文）。
pub fn get(session_id: &str, task_id: &str) -> Option<QueuedTask> {
    queues()
        .lock()
        .get(session_id)?
        .items
        .iter()
        .find(|t| t.id == task_id)
        .cloned()
}

/// 编辑排队中的任务文本（steering 生效前用户改主意）。只有 `queued` 状态可编辑；
/// 带旧 revision 的并发写入被拒绝（乐观锁）。历史文本只留审计摘要，不重复执行。
pub fn edit(
    session_id: &str,
    task_id: &str,
    new_task: &str,
    expected_revision: Option<u64>,
) -> Result<QueuedTask, String> {
    let new_task = new_task.trim();
    if new_task.is_empty() {
        return Err("task 不能为空：请提供自包含任务书".into());
    }
    let mut q = queues().lock();
    let state = q.get_mut(session_id).ok_or("队列不存在或已清空")?;
    if state.removed.iter().any(|id| id == task_id) {
        return Err("队列条目已被移除".into());
    }
    let t = state
        .items
        .iter_mut()
        .find(|t| t.id == task_id)
        .ok_or("队列条目不存在")?;
    if t.status != "queued" {
        return Err(format!("仅排队中条目可编辑（当前 {}）", t.status));
    }
    if let Some(expected) = expected_revision {
        if t.revision != expected {
            return Err(format!(
                "revision 不匹配（期望 {expected}，当前 {}）：请刷新后重试",
                t.revision
            ));
        }
    }
    t.revision += 1;
    t.audit
        .push(format!("{} 编辑（旧文本已废弃）", crate::types::now_iso()));
    t.task = new_task.to_string();
    Ok(t.clone())
}

/// 移除排队中的任务（不执行其文本）。
pub fn remove(session_id: &str, task_id: &str) -> Result<(), String> {
    let mut q = queues().lock();
    let state = q.get_mut(session_id).ok_or("队列不存在或已清空")?;
    let idx = state
        .items
        .iter()
        .position(|t| t.id == task_id)
        .ok_or("队列条目不存在")?;
    if state.items[idx].status != "queued" {
        return Err(format!(
            "仅排队中条目可移除（当前 {}）",
            state.items[idx].status
        ));
    }
    state.items.remove(idx);
    state.removed.push(task_id.to_string());
    Ok(())
}

/// 移动排队中任务到指定序位（1 起；越界钳到队首/队尾）。出队仍按 FIFO
///（list 顺序即处理顺序），move 只改变列表位置。
pub fn move_to(
    session_id: &str,
    task_id: &str,
    position: usize,
) -> Result<Vec<QueuedTask>, String> {
    let mut q = queues().lock();
    let state = q.get_mut(session_id).ok_or("队列不存在或已清空")?;
    let idx = state
        .items
        .iter()
        .position(|t| t.id == task_id)
        .ok_or("队列条目不存在")?;
    if state.items[idx].status != "queued" {
        return Err(format!(
            "仅排队中条目可移动（当前 {}）",
            state.items[idx].status
        ));
    }
    let target = position.max(1).min(state.items.len()) - 1;
    let item = state.items.remove(idx);
    state.items.insert(target, item);
    Ok(state.items.clone())
}

/// 取「排队中」任务（FIFO 出队口径：取最早入队的一条，标记 running）
pub fn dequeue_next(session_id: &str) -> Option<QueuedTask> {
    let mut q = queues().lock();
    let state = q.get_mut(session_id)?;
    // 普通轮次的收束钩子与显式run命令可能并发。它不能抢占专属批次，
    // 也不能在blocked/stopped之后以旧的单条自动执行口径绕过恢复授权。
    if state
        .batch
        .as_ref()
        .is_some_and(|batch| batch.status != "done")
    {
        return None;
    }
    let protected = state
        .batch
        .as_ref()
        .map(|batch| batch.task_ids.as_slice())
        .unwrap_or_default();
    let slot = state.items.iter_mut().find(|t| {
        t.status == "queued"
            && t.run_mode == "queued"
            && t.spawn_id.is_empty()
            && !protected.iter().any(|id| id == &t.id)
    })?;
    slot.status = "running".into();
    slot.revision += 1;
    Some(slot.clone())
}

/// 更新任务状态（工具层回填终态用；不存在静默忽略——终态清理竞态容忍）
pub fn set_status(session_id: &str, task_id: &str, status: &str, note: Option<String>) {
    let mut q = queues().lock();
    if let Some(state) = q.get_mut(session_id) {
        if let Some(t) = state.items.iter_mut().find(|t| t.id == task_id) {
            t.status = status.to_string();
            t.note = note;
            t.revision += 1;
            if matches!(
                status,
                "done" | "failed" | "cancelled" | "blocked" | "pending_recovery"
            ) {
                t.finished_at = Some(crate::types::now_iso());
            }
        }
    }
}

/// 按 spawn id 反查任务（spawn 完成回调关联用）
pub fn task_by_spawn(session_id: &str, spawn_id: &str) -> Option<String> {
    if spawn_id.is_empty() {
        return None;
    }
    queues()
        .lock()
        .get(session_id)?
        .items
        .iter()
        .find(|t| t.spawn_id == spawn_id)
        .map(|t| t.id.clone())
}

fn persist_items(
    session_id: &str,
    items: &[QueuedTask],
    batch: Option<&QueueBatch>,
    store: &crate::store::Store,
    events: &tokio::sync::broadcast::Sender<crate::types::CoreEvent>,
    action: &str,
) -> anyhow::Result<()> {
    let event = crate::tools::redact_core_event(crate::types::CoreEvent {
        kind: "task_queue.updated".into(),
        session_id: session_id.into(),
        payload: serde_json::json!({
            "action": action,
            "items": items,
            "batch": batch,
            "running": items.iter().filter(|t| matches!(t.status.as_str(), "dispatching" | "running")).count(),
            "queued": items.iter().filter(|t| t.status == "queued").count(),
        }),
    });
    store.append_event(&crate::types::Envelope::new(
        format!("session.{session_id}.events"),
        "tools",
        "broadcast",
        "event",
        session_id.to_string(),
        serde_json::to_value(&event)?,
    ))?;
    crate::types::broadcast_core_event(events, event);
    Ok(())
}

/// Persist the dispatching placeholder before calling the spawn tool. A failed
/// write fails admission; it must never fall back to automatic sequential work.
pub fn reserve_parallel(
    session_id: &str,
    task: &str,
    workspace: Option<&str>,
    store: &crate::store::Store,
    events: &tokio::sync::broadcast::Sender<crate::types::CoreEvent>,
) -> anyhow::Result<String> {
    let id = enqueue_scoped(session_id, task, "parallel", "", "task__queue", workspace)
        .map_err(anyhow::Error::msg)?;
    let mut queues = queues().lock();
    let state = queues
        .get_mut(session_id)
        .ok_or_else(|| anyhow::anyhow!("队列已清空"))?;
    if let Err(error) = persist_items(
        session_id,
        &state.items,
        state.batch.as_ref(),
        store,
        events,
        "dispatching",
    ) {
        if let Some(item) = state.items.iter_mut().find(|t| t.id == id) {
            item.status = "failed".into();
            item.note = Some("派发占位保存失败；未启动，不自动重试".into());
        }
        return Err(error);
    }
    Ok(id)
}

pub(crate) fn bind_parallel(
    session_id: &str,
    task_id: &str,
    spawn_id: &str,
    store: &crate::store::Store,
    events: &tokio::sync::broadcast::Sender<crate::types::CoreEvent>,
) -> anyhow::Result<()> {
    anyhow::ensure!(!spawn_id.is_empty(), "缺少 spawn 标识");
    let mut queues = queues().lock();
    let state = queues
        .get_mut(session_id)
        .ok_or_else(|| anyhow::anyhow!("队列占位不存在"))?;
    anyhow::ensure!(
        !state.items.iter().any(|t| t.spawn_id == spawn_id),
        "spawn 已被关联"
    );
    let item = state
        .items
        .iter_mut()
        .find(|t| t.id == task_id)
        .ok_or_else(|| anyhow::anyhow!("队列占位不存在"))?;
    anyhow::ensure!(
        item.run_mode == "parallel" && item.status == "dispatching" && item.spawn_id.is_empty(),
        "队列占位已派发或不可用"
    );
    item.spawn_id = spawn_id.into();
    item.status = "running".into();
    item.revision += 1;
    if let Err(error) = persist_items(
        session_id,
        &state.items,
        state.batch.as_ref(),
        store,
        events,
        "spawn_bound",
    ) {
        let item = state.items.iter_mut().find(|t| t.id == task_id).unwrap();
        item.status = "pending_recovery".into();
        item.note = Some("子任务关联保存失败；禁止自动重放".into());
        return Err(error);
    }
    Ok(())
}

/// Called from the persisted spawn lifecycle, not from model text or a parsed
/// output ID. Repeated/foreign completion notifications are no-ops.
pub fn complete_parallel(
    record: &crate::store::SpawnExecutionRecord,
    store: &crate::store::Store,
    events: &tokio::sync::broadcast::Sender<crate::types::CoreEvent>,
) -> anyhow::Result<bool> {
    let Some(task_id) = record.queue_task_id.as_deref() else {
        return Ok(false);
    };
    let Some(status) = queue_status_from_spawn(record) else {
        return Ok(false);
    };
    let mut queues = queues().lock();
    let Some(state) = queues.get_mut(&record.parent_session_id) else {
        return Ok(false);
    };
    let Some(item) = state.items.iter_mut().find(|t| t.id == task_id) else {
        return Ok(false);
    };
    if item.run_mode != "parallel" || item.spawn_id != record.spawn_id || item.status != "running" {
        return Ok(false);
    }
    let previous = item.clone();
    item.status = status.into();
    item.note = record
        .result
        .as_ref()
        .or(record.error.as_ref())
        .map(|text| text.chars().take(500).collect());
    item.finished_at = record.finished_at.clone();
    item.revision += 1;
    if let Err(error) = persist_items(
        &record.parent_session_id,
        &state.items,
        state.batch.as_ref(),
        store,
        events,
        "spawn_finished",
    ) {
        *state.items.iter_mut().find(|t| t.id == task_id).unwrap() = previous;
        return Err(error);
    }
    Ok(true)
}

fn queue_status_from_spawn(record: &crate::store::SpawnExecutionRecord) -> Option<&'static str> {
    match record.status.as_str() {
        "done"
            if record.effective_completion_reason()
                == Some(crate::types::CompletionReason::Completed) =>
        {
            Some("done")
        }
        "failed" | "timeout" => Some("failed"),
        "cancelled" => Some("cancelled"),
        "blocked" | "in_progress" | "awaiting_decision" => Some("blocked"),
        "interrupted" => Some("pending_recovery"),
        _ => None,
    }
}

/// A rejected dispatch remains terminal, never silently queued for a later
/// wider-authority round. If a spawn is already bound, leave its lifecycle alone.
pub fn fail_parallel_reservation(
    session_id: &str,
    task_id: &str,
    reason: &str,
    store: &crate::store::Store,
    events: &tokio::sync::broadcast::Sender<crate::types::CoreEvent>,
) -> anyhow::Result<()> {
    let mut queues = queues().lock();
    let Some(state) = queues.get_mut(session_id) else {
        return Ok(());
    };
    let Some(item) = state.items.iter_mut().find(|t| t.id == task_id) else {
        return Ok(());
    };
    if item.status != "dispatching" || !item.spawn_id.is_empty() {
        return Ok(());
    }
    item.status = "failed".into();
    item.note = Some(crate::tools::redact_str(reason).chars().take(500).collect());
    item.finished_at = Some(crate::types::now_iso());
    item.revision += 1;
    persist_items(
        session_id,
        &state.items,
        state.batch.as_ref(),
        store,
        events,
        "dispatch_failed",
    )
}

/// Repair a missed completion notification from the durable spawn record;
/// polling does not execute work and duplicate notifications stay idempotent.
pub fn reconcile_parallel(
    session_id: &str,
    store: &crate::store::Store,
    events: &tokio::sync::broadcast::Sender<crate::types::CoreEvent>,
) -> anyhow::Result<()> {
    for item in list(session_id) {
        if item.run_mode != "parallel" || item.status != "running" || item.spawn_id.is_empty() {
            continue;
        }
        if let Some(record) = store.get_spawn_execution(&item.spawn_id)? {
            if record.parent_session_id == session_id
                && record.queue_task_id.as_deref() == Some(&item.id)
            {
                complete_parallel(&record, store, events)?;
            }
        }
    }
    Ok(())
}

/// 会话队列清空（会话删除时联动清理）
pub fn clear(session_id: &str) {
    queues().lock().remove(session_id);
}

/// 服务重启后的队列再物化（capability-parity 3.6「服务重启」）：队列注册表是
/// 进程内存态（重启清零），但落库的 `task_queue.updated` 快照事件会让刷新
/// 回放出**永远不会执行的虚假 queued/running 条目**。从事件尾取最后快照，
/// 把未终态项以 `pending_recovery` 重新装回内存注册表；并行项优先按持久
/// spawn 关联回读终态。未关联或仍运行的动作不自动执行，等用户确认。
/// 返回受影响的会话数。
pub fn rematerialize_from_events(session_id: &str, store: &crate::store::Store) -> usize {
    let evts = match store.list_events(session_id) {
        Ok(v) => v,
        Err(_) => return 0,
    };
    // 事件尾向前找最近的全量快照（与 webui 回放同口径：无 items 的旧格式跳过）
    let snapshot = evts.iter().rev().find_map(|env| {
        let evt = env.get("payload")?.as_object()?;
        if evt.get("type").and_then(|v| v.as_str()) != Some("task_queue.updated") {
            return None;
        }
        let d = evt.get("payload")?;
        let items = d.get("items")?.as_array()?;
        Some((items.clone(), d.get("batch").cloned()))
    });
    let Some((items, raw_batch)) = snapshot else {
        return 0;
    };
    let spawn_records = store.list_spawn_executions(session_id).unwrap_or_default();
    let mut materialized = Vec::new();
    for raw in items {
        let Ok(mut t) = serde_json::from_value::<QueuedTask>(raw.clone()) else {
            continue;
        };
        if matches!(t.status.as_str(), "queued" | "dispatching" | "running") {
            let associated = (t.run_mode == "parallel")
                .then(|| {
                    spawn_records
                        .iter()
                        .find(|record| record.queue_task_id.as_deref() == Some(&t.id))
                })
                .flatten();
            if let Some(record) = associated {
                t.spawn_id = record.spawn_id.clone();
                if let Some(status) = queue_status_from_spawn(record) {
                    t.status = status.into();
                    t.note = record
                        .result
                        .as_ref()
                        .or(record.error.as_ref())
                        .map(|text| text.chars().take(500).collect());
                    t.finished_at = record.finished_at.clone();
                } else {
                    t.status = "pending_recovery".into();
                    t.note =
                        Some("服务重启：已关联子任务但尚无终态；先查询状态，不自动重放".into());
                }
            } else {
                t.status = "pending_recovery".into();
                t.note = Some(
                    "服务重启：队列项转入待恢复；先核验已有子任务及外部效果，不自动重放".into(),
                );
            }
            t.revision += 1;
            materialized.push(t);
        }
    }
    if materialized.is_empty() && raw_batch.is_none() {
        return 0;
    }
    let mut q = queues().lock();
    let state = q.entry(session_id.to_string()).or_default();
    if let Some(raw_batch) = raw_batch {
        if let Ok(mut batch) = serde_json::from_value::<QueueBatch>(raw_batch) {
            if batch_is_active_status(&batch.status) {
                batch.status = "pending_recovery".into();
                batch.stop_requested = true;
                batch.reason = Some("服务重启：已授权批次不会自动继续，需用户重新授权".into());
            }
            state.batch = Some(batch);
        }
    }
    let watermark = state.seq_watermark;
    for t in materialized {
        state.seq_watermark = state.seq_watermark.max(t.seq);
        if !state.items.iter().any(|old| old.id == t.id) && !state.removed.contains(&t.id) {
            state.items.push(t);
        }
    }
    // 保留既有水位（防重启后 seq 回退重复）
    state.seq_watermark = state.seq_watermark.max(watermark);
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 入队出队_fifo() {
        let sid = "tq-ses-a";
        clear(sid);
        let id1 = enqueue(sid, "任务一", "queued", "").unwrap();
        let _ = enqueue(sid, "任务二", "queued", "").unwrap();
        let next = dequeue_next(sid).unwrap();
        assert_eq!(next.id, id1, "先入先出");
        assert_eq!(next.status, "running");
        // 再出队是任务二
        let next2 = dequeue_next(sid).unwrap();
        assert_eq!(next2.task, "任务二");
        assert!(dequeue_next(sid).is_none(), "空队列返回 None");
        clear(sid);
    }

    #[test]
    fn 空任务与容量上限() {
        let sid = "tq-ses-b";
        clear(sid);
        assert!(enqueue(sid, "  ", "queued", "").is_err());
        for i in 0..QUEUE_CAP {
            enqueue(sid, &format!("任务{i}"), "queued", "").unwrap();
        }
        assert!(enqueue(sid, "超额", "queued", "").is_err(), "超容量应拒绝");
        clear(sid);
    }

    #[test]
    fn 状态回填与spawn反查() {
        let sid = "tq-ses-c";
        clear(sid);
        let id = enqueue(sid, "并行任务", "parallel", "sp-abc").unwrap();
        assert!(task_by_spawn(sid, "sp-abc").is_some());
        set_status(sid, &id, "done", Some("结论".into()));
        let listed = list(sid);
        assert_eq!(listed[0].status, "done");
        assert_eq!(listed[0].note.as_deref(), Some("结论"));
        assert!(listed[0].finished_at.is_some());
        // running 状态不会被 dequeue_next 取走
        assert!(dequeue_next(sid).is_none());
        clear(sid);
    }

    #[test]
    fn 并行占位不进入顺序出队且spawn完成幂等关联() {
        let root = std::env::temp_dir().join(format!("exm-tq-parallel-{}", crate::types::new_id()));
        let store = crate::store::Store::open(&root).unwrap();
        let (events, _) = tokio::sync::broadcast::channel(16);
        let sid = "tq-parallel-lifecycle";
        clear(sid);
        let id = reserve_parallel(sid, "parallel", None, &store, &events).unwrap();
        assert_eq!(get(sid, &id).unwrap().status, "dispatching");
        assert!(dequeue_next(sid).is_none(), "占位不得泄漏到顺序路径");

        let record = crate::store::SpawnExecutionRecord {
            spawn_id: "sp-parallel-lifecycle".into(),
            queue_task_id: Some(id.clone()),
            parent_session_id: sid.into(),
            parent_execution_id: Some("exec-parent".into()),
            child_session_id: "child".into(),
            agent_id: "agent".into(),
            task_preview: "parallel".into(),
            background: true,
            started_at: crate::types::now_iso(),
            finished_at: None,
            status: "running".into(),
            completion_reason: None,
            result: None,
            error: None,
        };
        store.put_spawn_execution(&record).unwrap();
        bind_parallel(sid, &id, &record.spawn_id, &store, &events).unwrap();
        assert_eq!(get(sid, &id).unwrap().status, "running");
        let mut finished = record.clone();
        finished.status = "done".into();
        finished.completion_reason = Some(crate::types::CompletionReason::Completed);
        finished.finished_at = Some(crate::types::now_iso());
        finished.result = Some("verified runner result".into());
        store.put_spawn_execution(&finished).unwrap();
        assert!(complete_parallel(&finished, &store, &events).unwrap());
        assert!(!complete_parallel(&finished, &store, &events).unwrap());
        let completed = get(sid, &id).unwrap();
        assert_eq!(completed.status, "done");
        assert_eq!(completed.spawn_id, finished.spawn_id);
        assert!(dequeue_next(sid).is_none(), "并行完成项不能重复顺序执行");

        let queued = enqueue(sid, "queued", "queued", "").unwrap();
        assert_eq!(dequeue_next(sid).unwrap().id, queued);
        clear(sid);
        let _ = std::fs::remove_dir_all(root);
    }

    // ---- capability-parity 3.1：归属/序号/revision/来源/审计/跨会话拒绝 ----

    #[test]
    fn 旧会话缺字段按空队列读取() {
        let sid = "tq-ses-legacy";
        clear(sid);
        assert!(list(sid).is_empty(), "从未入队的会话读空队列");
        assert!(get(sid, "tq-anyone").is_none());
        assert!(dequeue_next(sid).is_none());
        clear(sid);
    }

    #[test]
    fn 序号单调且按接收顺序() {
        let sid = "tq-ses-seq";
        clear(sid);
        enqueue(sid, "一", "queued", "").unwrap();
        enqueue(sid, "二", "queued", "").unwrap();
        let items = list(sid);
        assert_eq!(items[0].seq, 1);
        assert_eq!(items[1].seq, 2, "会话内单调递增");
        let third = enqueue(sid, "三", "queued", "").unwrap();
        assert_eq!(get(sid, &third).unwrap().seq, 3);
        clear(sid);
    }

    #[test]
    fn 跨会话查询编辑删除被拒绝() {
        let sid_a = "tq-ses-x";
        let sid_b = "tq-ses-y";
        clear(sid_a);
        clear(sid_b);
        let id_a = enqueue(sid_a, "A 的任务", "queued", "").unwrap();
        // B 会话持 A 的 queue id：查询/编辑/删除全部拒绝，不泄漏正文
        assert!(get(sid_b, &id_a).is_none(), "跨会话查询拒绝");
        assert!(edit(sid_b, &id_a, "篡改", None).is_err(), "跨会话编辑拒绝");
        assert!(remove(sid_b, &id_a).is_err(), "跨会话删除拒绝");
        assert!(
            get(sid_a, &id_a).unwrap().task == "A 的任务",
            "原条目不受影响"
        );
        clear(sid_a);
        clear(sid_b);
    }

    #[test]
    fn 编辑带乐观锁与状态门() {
        let sid = "tq-ses-edit";
        clear(sid);
        let id = enqueue(sid, "原任务", "queued", "").unwrap();
        let rev1 = get(sid, &id).unwrap().revision;
        // 正确 revision 的编辑成功，revision +1，审计有痕
        let edited = edit(sid, &id, "新任务", Some(rev1)).unwrap();
        assert_eq!(edited.task, "新任务");
        assert_eq!(edited.revision, rev1 + 1);
        assert!(!edited.audit.is_empty(), "编辑留审计记录");
        // 旧 revision 再编辑被拒绝（并发冲突）
        assert!(edit(sid, &id, "并发写", Some(rev1)).is_err());
        // running 条目不可编辑
        dequeue_next(sid);
        assert!(edit(sid, &id, "运行中改", None).is_err());
        clear(sid);
    }

    #[test]
    fn 移除后旧id不可复活() {
        let sid = "tq-ses-rm";
        clear(sid);
        let id = enqueue(sid, "待移除", "queued", "").unwrap();
        remove(sid, &id).unwrap();
        assert!(get(sid, &id).is_none());
        // remove 后 edit/move 不能以旧 id 复活旧文本
        assert!(edit(sid, &id, "复活", None).is_err());
        assert!(move_to(sid, &id, 1).is_err());
        // 二次 remove 同 id 报不存在
        assert!(remove(sid, &id).is_err());
        clear(sid);
    }

    #[test]
    fn 移动钳制与出队顺序() {
        let sid = "tq-ses-mv";
        clear(sid);
        let _a = enqueue(sid, "甲", "queued", "").unwrap();
        let b = enqueue(sid, "乙", "queued", "").unwrap();
        let _c = enqueue(sid, "丙", "queued", "").unwrap();
        // 乙移到队首（position 1）
        let items = move_to(sid, &b, 1).unwrap();
        assert_eq!(items[0].task, "乙");
        // 越界钳制到队尾
        let items = move_to(sid, &b, 99).unwrap();
        assert_eq!(items.last().unwrap().task, "乙");
        // FIFO 出队按移动后的列表顺序
        let next = dequeue_next(sid).unwrap();
        assert_eq!(next.task, "甲", "未被移动的条目仍按原相对顺序");
        clear(sid);
    }

    #[test]
    fn 来源与项目归属字段() {
        let sid = "tq-ses-scope";
        clear(sid);
        let id = enqueue_scoped(sid, "/queue 指令", "queued", "", "chat", Some("/proj/x")).unwrap();
        let t = get(sid, &id).unwrap();
        assert_eq!(t.source, "chat");
        assert_eq!(t.workspace.as_deref(), Some("/proj/x"));
        // 旧入口 enqueue() 无来源：source 空、workspace None
        let id2 = enqueue(sid, "工具入队", "queued", "").unwrap();
        let t2 = get(sid, &id2).unwrap();
        assert_eq!(t2.source, "");
        assert!(t2.workspace.is_none());
        clear(sid);
    }

    /// capability-parity 3.6「服务重启」：队列注册表是内存态（重启清零），
    /// 落库快照事件会把虚假的 queued/running 回放给用户。rematerialize 从
    /// 事件尾取最后全量快照，未终态项装回为 pending_recovery（不自动执行、
    /// 不虚报完成），终态项不复活，旧格式（无 items）事件不炸。
    #[test]
    fn 重启后未终态项从事件快照再物化为待恢复() {
        let tmp = std::env::temp_dir().join(format!("exm-tq-restart-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let store = crate::store::Store::open(&tmp).unwrap();
        let sid = "tq-restart-ses";
        clear(sid);

        // 落一条全量快照事件（模拟 3.5 的 emit_session_event 落库链路：
        // envelope.payload = CoreEvent{type, payload}）
        let q1 = enqueue_scoped(sid, "重启前排队的任务", "queued", "", "webui", None).unwrap();
        let items = list(sid);
        let evt = serde_json::json!({
            "type": "task_queue.updated",
            "sessionId": sid,
            "payload": { "action": "add", "items": items, "running": 0, "queued": 1 },
        });
        let env = crate::types::Envelope::new(
            format!("session.{sid}.events"),
            "core",
            "broadcast",
            "event",
            sid.to_string(),
            evt,
        );
        store.append_event(&env).unwrap();

        // 模拟重启：内存注册表清零（进程退出即如此）
        clear(sid);
        assert!(list(sid).is_empty(), "重启后内存队列为空");

        // 再物化：未终态项回来，状态 pending_recovery
        let n = rematerialize_from_events(sid, &store);
        assert_eq!(n, 1, "应恢复 1 个会话的队列");
        let items = list(sid);
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].status, "pending_recovery",
            "不虚报 queued：{items:?}"
        );
        assert_eq!(items[0].task, "重启前排队的任务");
        assert_eq!(items[0].source, "webui", "来源保留");
        assert_eq!(items[0].id, q1, "id 稳定（编辑/移除仍可对准）");

        // 终态项不复活：快照里 done 的条目再物化后不出现。
        set_status(sid, &q1, "done", None);
        let snapshot_done = serde_json::json!({
            "type": "task_queue.updated",
            "payload": { "action": "finish", "items": list(sid), "running": 0, "queued": 0 },
        });
        let env2 = crate::types::Envelope::new(
            format!("session.{sid}.events"),
            "core",
            "broadcast",
            "event",
            sid.to_string(),
            snapshot_done,
        );
        store.append_event(&env2).unwrap();
        clear(sid);
        let n2 = rematerialize_from_events(sid, &store);
        assert_eq!(n2, 0, "全终态快照不再物化");
        assert!(list(sid).is_empty());

        // 旧格式（无 items）事件：跳过不炸、不产生虚假空队列。
        // 使用没有更早快照的独立会话，避免把“跳过旧事件”和“保留最近
        // 的终态快照”混成同一个断言。
        let legacy_sid = "tq-ses-legacy-event";
        clear(legacy_sid);
        let env3 = crate::types::Envelope::new(
            format!("session.{legacy_sid}.events"),
            "core",
            "broadcast",
            "event",
            legacy_sid.to_string(),
            serde_json::json!({
                "type": "task_queue.updated",
                "payload": { "action": "add", "queueId": "legacy-1", "seq": 1 },
            }),
        );
        store.append_event(&env3).unwrap();
        assert_eq!(rematerialize_from_events(legacy_sid, &store), 0);
        clear(legacy_sid);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn 重启恢复并行队列使用持久spawn关联且不重放() {
        let tmp = std::env::temp_dir().join(format!(
            "exm-tq-parallel-restart-{}",
            crate::types::new_id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let store = crate::store::Store::open(&tmp).unwrap();
        let sid = "tq-parallel-restart";
        clear(sid);
        let id = enqueue(sid, "并行恢复任务", "parallel", "sp-parallel-restart").unwrap();
        let record = crate::store::SpawnExecutionRecord {
            spawn_id: "sp-parallel-restart".into(),
            queue_task_id: Some(id.clone()),
            parent_session_id: sid.into(),
            parent_execution_id: None,
            child_session_id: "child-restart".into(),
            agent_id: "agent".into(),
            task_preview: "并行恢复任务".into(),
            background: true,
            started_at: crate::types::now_iso(),
            finished_at: Some(crate::types::now_iso()),
            status: "done".into(),
            completion_reason: Some(crate::types::CompletionReason::Completed),
            result: Some("真实子任务结果".into()),
            error: None,
        };
        store.put_spawn_execution(&record).unwrap();
        let snapshot = serde_json::json!({
            "type": "task_queue.updated",
            "payload": { "items": list(sid), "running": 1, "queued": 0 },
        });
        store
            .append_event(&crate::types::Envelope::new(
                format!("session.{sid}.events"),
                "test",
                "broadcast",
                "event",
                sid,
                snapshot,
            ))
            .unwrap();
        clear(sid);
        assert_eq!(rematerialize_from_events(sid, &store), 1);
        let recovered = get(sid, &id).unwrap();
        assert_eq!(recovered.status, "done");
        assert_eq!(recovered.spawn_id, record.spawn_id);
        assert_eq!(recovered.note.as_deref(), Some("真实子任务结果"));
        assert!(dequeue_next(sid).is_none());
        clear(sid);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn 用户授权只捕获当时queued项并可停止批次() {
        let sid = "tq-authorized-batch";
        clear(sid);
        let first = enqueue(sid, "第一项", "queued", "").unwrap();
        let second = enqueue(sid, "第二项", "queued", "").unwrap();
        let batch = authorize_batch(sid, "user:test", crate::types::ToolScope::Tools).unwrap();
        assert_eq!(batch.task_ids, vec![first.clone(), second.clone()]);
        assert_eq!(batch.status, "authorized");

        let third = enqueue(sid, "授权后新增", "queued", "").unwrap();
        let next = dequeue_next_batch(sid).unwrap();
        assert_eq!(next.id, first);
        set_status(sid, &next.id, "done", None);
        assert_eq!(dequeue_next_batch(sid).unwrap().id, second);
        assert!(
            dequeue_next_batch(sid).is_none(),
            "运行中的第二项不能重复出队"
        );

        let stopped = request_batch_stop(sid, "用户停止").unwrap();
        assert_eq!(stopped.status, "stopped");
        assert!(stopped.stop_requested);
        assert_eq!(get(sid, &third).unwrap().status, "queued");
        assert!(dequeue_next_batch(sid).is_none());
        let resumed = authorize_batch(sid, "user:test", crate::types::ToolScope::Computer).unwrap();
        assert_eq!(resumed.tool_scope, crate::types::ToolScope::Tools);
        clear(sid);
    }

    #[test]
    fn 批次重启恢复范围并保守待恢复且不自动出队() {
        let root =
            std::env::temp_dir().join(format!("exm-tq-batch-restart-{}", crate::types::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::store::Store::open(&root).unwrap();
        let (events, _) = tokio::sync::broadcast::channel(16);
        let sid = "tq-batch-restart";
        clear(sid);
        enqueue(sid, "恢复后不得自动执行的第一项", "queued", "").unwrap();
        enqueue(sid, "保留待恢复的第二项", "queued", "").unwrap();
        let original = authorize_batch(sid, "user:test", crate::types::ToolScope::Tools).unwrap();
        dequeue_next_batch(sid).expect("首项已进入运行态");
        let items = list(sid);
        let batch_snapshot = batch(sid);
        persist_items(
            sid,
            &items,
            batch_snapshot.as_ref(),
            &store,
            &events,
            "batch_running",
        )
        .unwrap();

        clear(sid);
        assert_eq!(rematerialize_from_events(sid, &store), 1);
        let recovered_batch = batch(sid).unwrap();
        assert_eq!(recovered_batch.status, "pending_recovery");
        assert!(recovered_batch.stop_requested);
        assert_eq!(recovered_batch.tool_scope, original.tool_scope);
        assert!(list(sid)
            .iter()
            .all(|task| task.status == "pending_recovery"));
        assert!(dequeue_next_batch(sid).is_none(), "重启不得重放批次任务");
        clear(sid);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn 阻塞批次不会自动吸收或执行授权后新增项() {
        let sid = "tq-authorized-blocked";
        clear(sid);
        let first = enqueue(sid, "第一项", "queued", "").unwrap();
        let second = enqueue(sid, "第二项", "queued", "").unwrap();
        authorize_batch(sid, "user:test", crate::types::ToolScope::Tools).unwrap();
        let next = dequeue_next_batch(sid).unwrap();
        assert_eq!(next.id, first);
        set_status(sid, &next.id, "failed", Some("预算耗尽".into()));
        block_batch(sid, "预算耗尽");
        assert_eq!(batch(sid).unwrap().status, "blocked");
        assert_eq!(get(sid, &second).unwrap().status, "queued");
        assert!(dequeue_next_batch(sid).is_none());
        enqueue(sid, "授权后新增，仍须单独授权", "queued", "").unwrap();
        assert!(
            dequeue_next(sid).is_none(),
            "普通轮次收束不能绕过阻塞批次的恢复授权"
        );
        clear(sid);
    }

    #[test]
    fn 普通轮次不能抢占显式批次_旧批次runner不能消费新批次() {
        let sid = format!("tq-owned-{}", crate::types::new_id());
        let task = enqueue(&sid, "只执行原授权批次", "queued", "").unwrap();
        let old = authorize_batch(&sid, "user:old", crate::types::ToolScope::Chat).unwrap();
        assert!(dequeue_next(&sid).is_none());
        request_batch_stop(&sid, "撤销原批次");
        assert!(dequeue_next(&sid).is_none());
        let current = authorize_batch(&sid, "user:new", crate::types::ToolScope::Chat).unwrap();
        assert_ne!(old.batch_id, current.batch_id);
        assert!(dequeue_next_batch_for(&sid, &old.batch_id).is_none());
        assert_eq!(get(&sid, &task).unwrap().status, "queued");
        assert_eq!(
            dequeue_next_batch_for(&sid, &current.batch_id).unwrap().id,
            task
        );
        clear(&sid);
    }
}
