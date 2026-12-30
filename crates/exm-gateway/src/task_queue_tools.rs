//! 会话任务队列工具（task__queue）：智能体在执行当前任务时收到新任务，
//! 自主决定「并行做」（spawn 子任务立即跑，不阻塞当前任务）或「排队」
//! （等当前任务完成后串行执行）。
//!
//! - task__queue op=add：runMode=parallel → 立即经 spawn 执行器派生后台子任务；
//!   runMode=queued → 进队，轮次收束钩子自动出队执行
//! - task__queue op=list：队列快照（含并行任务关联的 spawnId 可回收结果）
//! - task__queue op=cancel：取消排队中任务 / 标记运行中任务待终止说明
//!
//! 注入口径：全会话默认注入（build_injections 由 Core 装配时统一挂载），
//! 与 napcat__*（按通道收窄）不同——任务队列是通用执行面能力。

use exm_core::config::CustomTool;
use exm_core::task_queue;
use exm_core::tools::{dynamic_exec, DynamicToolExec};
use exm_core::Core;
use std::sync::Arc;

/// 工具 schema（单工具三操作，减少工具面碎片）
pub(crate) fn tool_spec() -> CustomTool {
    CustomTool {
        name: "task__queue".into(),
        description: "任务队列：当前任务执行中收到新任务时，自主决定处置方式。\nrunMode=parallel：新任务与当前任务无写入冲突、不依赖当前产出 → 立即派生子智能体并行执行（不阻塞本轮，立即返回 spawnId）。\nrunMode=queued：新任务依赖当前任务产出、或共享写入路径 → 排队，当前任务收束后自动依次执行。\n任务书必须自包含（执行者看不到会话历史）。用 op=list 查看队列，op=cancel 取消。".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["add", "list", "cancel"], "description": "操作：add 入队 / list 查看 / cancel 取消" },
                "task": { "type": "string", "description": "op=add 必填：自包含任务书（目标、范围、期望产出）" },
                "runMode": { "type": "string", "enum": ["parallel", "queued"], "description": "op=add 必填：parallel 立即并行派生 / queued 排队等当前任务完成" },
                "taskId": { "type": "string", "description": "op=cancel 必填：任务 id（tq-…）" },
                "reason": { "type": "string", "description": "op=cancel 可选：取消原因（记录用）" }
            },
            "required": ["op"]
        }),
        ..Default::default()
    }
}

/// 执行闭包（dynamic_exec：Result<String> → DynamicToolOutput）
pub(crate) fn build_exec(core: Arc<Core>) -> DynamicToolExec {
    dynamic_exec(move |agent, session, args| {
        let core = core.clone();
        let agent = agent.to_string();
        let session = session.to_string();
        async move { dispatch(&core, &agent, &session, args).await }
    })
}

/// 注入清单（单条；napcat_tools::build_injections 同构）。
/// 当前经 register_dynamic_tool 全局注册（serve 装配），此入口保留给
/// 需要按会话收窄的场景（如未来按工具面档位下发）。
#[allow(dead_code)]
pub(crate) fn build_injections(core: &Arc<Core>) -> Vec<(CustomTool, DynamicToolExec)> {
    vec![(tool_spec(), build_exec(core.clone()))]
}

/// 工具分发
async fn dispatch(
    core: &Arc<Core>,
    agent_id: &str,
    session_id: &str,
    args: serde_json::Value,
) -> anyhow::Result<String> {
    let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("");
    match op {
        "add" => op_add(core, agent_id, session_id, &args).await,
        "list" => {
            task_queue::reconcile_parallel(session_id, &core.store, &core.events)?;
            Ok(op_list(core, session_id))
        }
        "cancel" => Ok(op_cancel(core, session_id, &args)),
        _ => Ok("op 必须是 add / list / cancel".into()),
    }
}

/// op=add：parallel 立即派生 / queued 进队
async fn op_add(
    core: &Arc<Core>,
    agent_id: &str,
    session_id: &str,
    args: &serde_json::Value,
) -> anyhow::Result<String> {
    let task = args
        .get("task")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if task.is_empty() {
        return Ok("task 不能为空：请提供自包含任务书（目标、范围、期望产出）。".into());
    }
    let mode = args
        .get("runMode")
        .and_then(|v| v.as_str())
        .unwrap_or("queued");
    match mode {
        // 先保存占位，再按当前实际调用者的权限派发；关联写入先于执行器启动。
        "parallel" => {
            let gw = core.orchestrator().tools.clone();
            let allowlist = gw
                .invocation_allowlist(agent_id, session_id)
                .ok_or_else(|| anyhow::anyhow!("缺少当前调用者授权上下文，拒绝队列派发"))?;
            anyhow::ensure!(
                allowlist.contains(&exm_core::types::ToolName::Spawn),
                "当前调用者未获 spawn 授权；不派发，也不转为自动排队"
            );
            let session = core
                .store
                .get_session(session_id)?
                .ok_or_else(|| anyhow::anyhow!("当前会话不存在"))?;
            let tid = task_queue::reserve_parallel(
                session_id,
                task,
                session.workspace.as_deref(),
                &core.store,
                &core.events,
            )?;
            let result = gw
                .spawn_reserved_queue_task(agent_id, session_id, &tid)
                .await;
            if result.ok {
                let item = task_queue::get(session_id, &tid)
                    .ok_or_else(|| anyhow::anyhow!("队列关联不存在；禁止自动重试"))?;
                anyhow::ensure!(
                    !item.spawn_id.is_empty(),
                    "缺少持久 spawn 关联；禁止自动重试"
                );
                let spawn_id = item.spawn_id;
                Ok(format!("已并行派生（taskId={tid}, {spawn_id}）：子智能体后台执行中，本轮继续当前任务；用 task__queue op=list 查看进度，spawn op=status spawnId={spawn_id} 回收结果。"))
            } else {
                let reason = result.error.unwrap_or_else(|| "原因未知".into());
                task_queue::fail_parallel_reservation(
                    session_id,
                    &tid,
                    &reason,
                    &core.store,
                    &core.events,
                )?;
                anyhow::bail!(
                    "并行派发未确认（taskId={tid}）：{reason}；未转为顺序任务，不自动重放"
                )
            }
        }
        // 排队：轮次收束钩子出队执行
        "queued" => {
            let tid = task_queue::enqueue(session_id, task, "queued", "")
                .map_err(|e| anyhow::anyhow!(e))?;
            emit_updated(core, session_id);
            Ok(format!(
                "已排队（taskId={tid}）：当前任务收束后自动执行。队列中排在它之前还有 {} 项。",
                queued_count(session_id, &tid)
            ))
        }
        other => anyhow::bail!("不支持的 runMode：{other}；必须是 parallel 或 queued"),
    }
}

/// op=list：队列快照
fn op_list(core: &Arc<Core>, session_id: &str) -> String {
    let snapshot = task_queue::snapshot(session_id);
    let items = &snapshot.items;
    if items.is_empty() {
        return "任务队列为空。".into();
    }
    let mut out = format!("任务队列（{} 项）：\n", items.len());
    if let Some(batch) = &snapshot.batch {
        out.push_str(&format!(
            "批次 {} [{}]：{} 条，授权者={}{}\n",
            batch.batch_id,
            batch.status,
            batch.task_ids.len(),
            batch.authorized_by,
            batch
                .reason
                .as_deref()
                .map(|reason| format!("，原因={reason}"))
                .unwrap_or_default()
        ));
    }
    for t in items {
        let preview: String = t.task.chars().take(60).collect();
        let spawn_tag = if t.spawn_id.is_empty() {
            String::new()
        } else {
            format!("（spawnId={}）", t.spawn_id)
        };
        out.push_str(&format!(
            "- {} [{}] {}：{}…{}\n",
            t.id, t.status, t.run_mode, preview, spawn_tag
        ));
    }
    out.push_str(
        "\nparallel 项用 spawn op=status spawnId=… 回收结果；queued 项等当前任务收束后自动执行。派发中或重启待恢复项不会自动重放。",
    );
    out.push_str(&format!(
        "\n预算：{}",
        core.orchestrator().tools.tool_budget_snapshot(session_id)
    ));
    out
}

/// op=cancel：取消任务（排队中直接取消；运行中 parallel 提示走 spawn 停止语义）
fn op_cancel(core: &Arc<Core>, session_id: &str, args: &serde_json::Value) -> String {
    let tid = args.get("taskId").and_then(|v| v.as_str()).unwrap_or("");
    if tid.is_empty() {
        return "op=cancel 需要 taskId（op=list 查看）".into();
    }
    let reason = args
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("智能体请求取消")
        .to_string();
    let items = task_queue::list(session_id);
    let Some(t) = items.iter().find(|t| t.id == tid) else {
        return format!("任务不存在: {tid}");
    };
    match t.status.as_str() {
        "queued" => {
            task_queue::set_status(session_id, tid, "cancelled", Some(reason.clone()));
            emit_updated(core, session_id);
            format!("已取消 {tid}：{reason}")
        }
        "dispatching" => {
            task_queue::set_status(session_id, tid, "cancelled", Some(reason.clone()));
            emit_updated(core, session_id);
            format!("已取消尚未启动的派发占位 {tid}：{reason}")
        }
        "running" => {
            if t.spawn_id.is_empty() {
                format!("{tid} 正在收束钩子中执行，无法取消；如需中断当前会话轮次请请求用户停止。")
            } else {
                format!("{tid} 是并行子任务（{0}）：子任务超时由网关强制控制；如需立即终止请请求用户停止会话。", t.spawn_id)
            }
        }
        s => format!("{tid} 已是终态（{s}），无需取消。"),
    }
}

// ---------------------------------------------------------------- 辅助

/// 排队中计数（排除刚入队的这条——入队提示「前面还有几项」用）
fn queued_count(session_id: &str, exclude_id: &str) -> usize {
    task_queue::list(session_id)
        .iter()
        .filter(|t| t.status == "queued" && t.id != exclude_id)
        .count()
}

/// 广播队列更新事件（WebUI 实时渲染）
fn emit_updated(core: &Core, session_id: &str) {
    let snapshot = task_queue::snapshot(session_id);
    core.emit_session_event(
        session_id,
        "task_queue.updated",
        serde_json::json!({
            "items": snapshot.items,
            "batch": snapshot.batch,
            "running": snapshot.running,
            "queued": snapshot.queued,
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn list空队列与入队后快照() {
        let core = test_core();
        let sid = "tq-tool-ses";
        task_queue::clear(sid);
        let out = dispatch(&core, "agent", sid, serde_json::json!({"op": "list"}))
            .await
            .unwrap();
        assert!(out.contains("为空"), "{out}");
        task_queue::enqueue(sid, "测试任务：检索全库", "queued", "").unwrap();
        let out = dispatch(&core, "agent", sid, serde_json::json!({"op": "list"}))
            .await
            .unwrap();
        assert!(out.contains("1 项"), "{out}");
        assert!(out.contains("检索全库"), "{out}");
        task_queue::clear(sid);
    }

    #[tokio::test]
    async fn cancel排队中任务() {
        let core = test_core();
        let sid = "tq-tool-ses2";
        task_queue::clear(sid);
        let tid = task_queue::enqueue(sid, "要取消的任务", "queued", "").unwrap();
        let out = dispatch(
            &core,
            "agent",
            sid,
            serde_json::json!({"op": "cancel", "taskId": tid, "reason": "不需要了"}),
        )
        .await
        .unwrap();
        assert!(out.contains("已取消"), "{out}");
        let listed = task_queue::list(sid);
        assert_eq!(listed[0].status, "cancelled");
        // 再取消一次：已是终态
        let out = dispatch(
            &core,
            "agent",
            sid,
            serde_json::json!({"op": "cancel", "taskId": tid}),
        )
        .await
        .unwrap();
        assert!(out.contains("终态"), "{out}");
        task_queue::clear(sid);
    }

    #[tokio::test]
    async fn unsupported_run_mode_is_rejected_without_enqueueing() {
        let core = test_core();
        let sid = core.create_session("invalid queue mode").unwrap().id;
        task_queue::clear(&sid);
        let result = dispatch(
            &core,
            "orchestrator",
            &sid,
            serde_json::json!({"op":"add", "runMode":"parallel-ish", "task":"do not enqueue"}),
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("不支持的 runMode"));
        assert!(task_queue::list(&sid).is_empty());
        task_queue::clear(&sid);
    }

    #[tokio::test]
    async fn empty_builtin_allowlist_cannot_dispatch_or_fall_back_to_queue() {
        let core = test_core();
        let sid = core.create_session("empty queue auth").unwrap().id;
        task_queue::clear(&sid);
        core.register_dynamic_tool(tool_spec(), build_exec(core.clone()));
        let gw = core.orchestrator().tools.clone();
        let agent = "orchestrator";
        let result = gw
            .execute_named(
                agent,
                &sid,
                &[],
                "task__queue",
                &serde_json::json!({"op":"add", "runMode":"parallel", "task":"不可派发"}),
            )
            .await;
        assert!(!result.ok, "空白内建授权不能等价于全部授权");
        assert!(result.error.unwrap_or_default().contains("未获 spawn 授权"));
        assert!(
            task_queue::list(&sid).is_empty(),
            "未授权时不得遗留 queued 后备任务"
        );
        assert!(core.store.list_spawn_executions(&sid).unwrap().is_empty());
        task_queue::clear(&sid);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parallel_reservation_binds_spawn_and_completes_idempotently() {
        let core = test_core();
        let session = core.create_session("parallel queue lifecycle").unwrap();
        task_queue::clear(&session.id);
        core.register_dynamic_tool(tool_spec(), build_exec(core.clone()));
        let gateway = core.orchestrator().tools.clone();
        gateway.set_spawn_outcome_executor(Arc::new(|_, _, _, _| {
            Box::pin(async {
                Ok(exm_core::runtime::SpawnExecutionOutput::completed(
                    "parallel result",
                ))
            })
        }));
        let agent = "orchestrator";
        let allowlist = [
            exm_core::types::ToolName::Spawn,
            exm_core::types::ToolName::Read,
            exm_core::types::ToolName::Grep,
            exm_core::types::ToolName::Glob,
        ];
        let result = gateway
            .execute_named(
                agent,
                &session.id,
                &allowlist,
                "task__queue",
                &serde_json::json!({"op":"add", "runMode":"parallel", "task":"并行执行一次"}),
            )
            .await;
        assert!(result.ok, "并行派发失败：{:?}", result.error);
        let task_id = result
            .output
            .split("taskId=")
            .nth(1)
            .and_then(|tail| {
                tail.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-')
                    .next()
            })
            .expect("返回 task id")
            .to_string();
        let item = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let item = task_queue::get(&session.id, &task_id).expect("reserved queue item");
                if matches!(item.status.as_str(), "done" | "failed" | "blocked") {
                    break item;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("spawn completion should be associated");
        assert_eq!(
            item.status, "done",
            "parallel spawn did not complete: {item:?}"
        );
        assert!(!item.spawn_id.is_empty());
        let spawn = core
            .store
            .get_spawn_execution(&item.spawn_id)
            .unwrap()
            .unwrap();
        assert_eq!(spawn.queue_task_id.as_deref(), Some(task_id.as_str()));
        assert!(
            !task_queue::complete_parallel(&spawn, &core.store, &core.events).unwrap(),
            "重复完成通知不得再次收束队列项"
        );
        assert!(
            task_queue::dequeue_next(&session.id).is_none(),
            "并行项不能被顺序出队重复执行"
        );

        let queued = task_queue::enqueue(&session.id, "正常顺序任务", "queued", "").unwrap();
        assert_eq!(task_queue::dequeue_next(&session.id).unwrap().id, queued);
        task_queue::clear(&session.id);
    }

    fn test_core() -> Arc<Core> {
        let dir = std::env::temp_dir().join(format!("exm-tq-{}", exm_core::types::new_id()));
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        Arc::new(Core::create(&dir).expect("创建 Core 失败"))
    }
}
