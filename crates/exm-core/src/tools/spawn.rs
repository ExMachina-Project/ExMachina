//! 子执行会话的工具授权、并发、停止与结果回收。

mod nexus;

use super::*;
use crate::store::SpawnExecutionRecord;
use crate::tools::SpawnToolSelection;
use futures_util::FutureExt;

fn spawn_completion_reason(status: &str) -> Option<crate::types::CompletionReason> {
    match status {
        "done" => Some(crate::types::CompletionReason::Completed),
        "in_progress" => Some(crate::types::CompletionReason::InProgress),
        "blocked" => Some(crate::types::CompletionReason::Blocked),
        "awaiting_decision" => Some(crate::types::CompletionReason::AwaitingDecision),
        "cancelled" => Some(crate::types::CompletionReason::Cancelled),
        "timeout" => Some(crate::types::CompletionReason::TimedOut),
        "failed" => Some(crate::types::CompletionReason::Failed),
        "interrupted" => Some(crate::types::CompletionReason::InProgress),
        _ => None,
    }
}

/// Own one persisted evidence session, including on timeout, unwind or future drop.
struct SpawnExecution {
    store: Arc<Store>,
    events: tokio::sync::broadcast::Sender<CoreEvent>,
    record: SpawnExecutionRecord,
    redactor: super::redact::ToolRedactor,
    round: Option<crate::round_trace::RoundGuard>,
    _tool_guard: crate::tools::DelegatedToolGuard,
    _budget_guard: crate::tools::ChildBudgetGuard,
    pending_approval_canceller: Option<crate::tools::PendingApprovalCanceller>,
    browser: Arc<crate::browser::BrowserSessions>,
    mcp: Arc<crate::mcp::McpRegistry>,
    finished: bool,
}

impl SpawnExecution {
    fn start(
        gateway: &ToolGateway,
        parent: &str,
        agent: &str,
        args: &serde_json::Value,
        preview: String,
        background: bool,
        selection: &SpawnToolSelection,
    ) -> anyhow::Result<Self> {
        let spawn_id = format!("sp-{}", crate::types::new_id());
        let workspace = gateway.workspace_for_session(parent).canonicalize()?;
        let child = gateway.store.create_child_session_in(
            parent,
            &format!("spawn:{agent}:{spawn_id}"),
            Some(workspace.to_string_lossy().into_owned()),
        )?;
        let queue_task_id = crate::task_queue::PARALLEL_DISPATCH
            .try_with(|dispatch| (dispatch.session_id == parent).then(|| dispatch.task_id.clone()))
            .ok()
            .flatten();
        let record = SpawnExecutionRecord {
            spawn_id,
            queue_task_id,
            parent_session_id: parent.to_owned(),
            parent_execution_id: crate::round_trace::execution_id(parent),
            child_session_id: child.id.clone(),
            agent_id: agent.to_owned(),
            task_preview: preview,
            background,
            started_at: crate::types::now_iso(),
            finished_at: None,
            status: "running".into(),
            completion_reason: None,
            result: None,
            error: None,
        };
        if let Err(error) = gateway.store.put_spawn_execution(&record) {
            let _ = gateway.store.delete_session(&child.id);
            return Err(error);
        }
        if let Some(task_id) = &record.queue_task_id {
            if let Err(error) = crate::task_queue::bind_parallel(
                parent,
                task_id,
                &record.spawn_id,
                &gateway.store,
                &gateway.events,
            ) {
                let mut rejected = record.clone();
                rejected.status = "failed".into();
                rejected.completion_reason = spawn_completion_reason("failed");
                rejected.finished_at = Some(crate::types::now_iso());
                rejected.error = Some("队列关联保存失败；执行器未启动".into());
                let _ = gateway.store.put_spawn_execution(&rejected);
                let _ = gateway.store.delete_session(&child.id);
                return Err(error);
            }
        }
        Ok(Self {
            store: gateway.store.clone(),
            events: gateway.events.clone(),
            record,
            redactor: super::redact::ToolRedactor::from_args(args),
            round: Some(crate::round_trace::RoundGuard::begin(&child.id)),
            _tool_guard: gateway.install_delegated_tool_policy(&child.id, selection),
            _budget_guard: gateway.bind_child_budget(parent, &child.id),
            pending_approval_canceller: gateway.pending_approval_canceller(),
            browser: gateway.browser.clone(),
            mcp: gateway.mcp.clone(),
            finished: false,
        })
    }

    fn finish(&mut self, status: &str, result: &ToolResult) -> anyhow::Result<()> {
        self.record.status = status.into();
        self.record.completion_reason = spawn_completion_reason(status);
        self.record.finished_at = Some(crate::types::now_iso());
        self.record.result = result.ok.then(|| self.redactor.text(&result.output));
        self.record.error = result.error.as_deref().map(|text| self.redactor.text(text));
        let (thinking, mut tools, mut steps) =
            crate::round_trace::drain(&self.record.child_session_id);
        let browser_cleanup_error = self.browser.close_now(&self.record.child_session_id).err();
        self.mcp.close_session(&self.record.child_session_id);
        if let Some(error) = &browser_cleanup_error {
            self.record.status = "failed".into();
            self.record.completion_reason = spawn_completion_reason("failed");
            self.record.result = None;
            self.record.error = Some(format!("子任务浏览器资源清理失败：{error}"));
        }
        for tool in &mut tools {
            tool.summary = self.redactor.text(&tool.summary);
        }
        for step in &mut steps {
            if let crate::round_trace::TraceStep::Thinking { text } = step {
                *text = self.redactor.text(text);
            }
        }
        let summary = self
            .record
            .result
            .as_ref()
            .or(self.record.error.as_ref())
            .cloned()
            .unwrap_or_default();
        let message = self.store.add_message_full(
            &self.record.child_session_id,
            crate::types::MessageRole::Unit,
            Some(&format!("spawn-of-{}", self.record.agent_id)),
            vec![crate::types::Statement::report(summary)],
            thinking.map(|text| self.redactor.text(&text)),
            tools,
            steps,
        );
        if let Err(error) = &message {
            self.record.status = "failed".into();
            self.record.completion_reason = spawn_completion_reason("failed");
            self.record.result = None;
            self.record.error = Some(format!("子执行证据持久化失败：{error}"));
        }
        let saved = self.store.put_spawn_execution(&self.record);
        self.finished = saved.is_ok();
        self.round.take();
        message?;
        saved?;
        crate::task_queue::complete_parallel(&self.record, &self.store, &self.events)?;
        if let Some(error) = browser_cleanup_error {
            anyhow::bail!("子任务浏览器资源清理失败：{error}");
        }
        Ok(())
    }

    async fn run(
        mut self,
        exec: SpawnOutcomeExec,
        task: String,
        tools: SpawnToolSelection,
        timeout: u64,
        cancellation: Option<tokio::sync::watch::Receiver<bool>>,
        scoped_cancellation: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> (&'static str, ToolResult) {
        let future = exec(
            &self.record.agent_id,
            &self.record.child_session_id,
            &task,
            tools,
        );
        let child_session_id = self.record.child_session_id.clone();
        let execution = std::panic::AssertUnwindSafe(future).catch_unwind();
        tokio::pin!(execution);
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(timeout));
        tokio::pin!(deadline);
        let cancelled = async move {
            tokio::select! {
                biased;
                _ = crate::round_trace::wait_for_cancel(cancellation) => {},
                _ = crate::round_trace::wait_for_cancel(scoped_cancellation) => {},
            }
        };
        tokio::pin!(cancelled);

        // The timeout surrounds the entire child executor, including model,
        // tool and approval waits. Cancellation wins ties so a just-arrived
        // response cannot finish the task after an explicit stop.
        let outcome = tokio::select! {
            biased;
            _ = &mut cancelled => {
                crate::round_trace::request_cancel(&child_session_id);
                if let Some(cancel) = &self.pending_approval_canceller {
                    cancel(&child_session_id);
                }
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    &mut execution,
                ).await;
                None
            }
            _ = &mut deadline => {
                crate::round_trace::request_cancel(&child_session_id);
                if let Some(cancel) = &self.pending_approval_canceller {
                    cancel(&child_session_id);
                }
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    &mut execution,
                ).await;
                Some(Err(()))
            }
            result = &mut execution => Some(Ok(result)),
        };
        let (status, result) = match outcome {
            Some(Ok(Ok(Ok(output)))) => {
                let text = self.redactor.text(&output.text);
                let status = match output.completion_reason {
                    crate::types::CompletionReason::Completed => "done",
                    crate::types::CompletionReason::InProgress => "in_progress",
                    crate::types::CompletionReason::Blocked => "blocked",
                    crate::types::CompletionReason::AwaitingDecision => "awaiting_decision",
                    crate::types::CompletionReason::Cancelled => "cancelled",
                    crate::types::CompletionReason::TimedOut => "timeout",
                    crate::types::CompletionReason::Failed => "failed",
                };
                if output.completion_reason == crate::types::CompletionReason::Completed {
                    (status, ToolResult::ok(text))
                } else {
                    (
                        status,
                        ToolResult::err(format!(
                            "子任务终态为 {}，未标记为完成：{}",
                            output.completion_reason.key(),
                            text
                        )),
                    )
                }
            }
            Some(Ok(Ok(Err(error)))) => (
                "failed",
                ToolResult::err(format!(
                    "子任务执行失败：{}",
                    self.redactor.text(&error.to_string())
                )),
            ),
            Some(Ok(Err(_))) => (
                "failed",
                ToolResult::err("子任务执行异常（panic），未声明完成"),
            ),
            Some(Err(())) => (
                "timeout",
                ToolResult::err(format!(
                    "子任务超时（{timeout} 秒）被终止：请缩小任务范围或调大 timeoutSecs"
                )),
            ),
            None => (
                "cancelled",
                ToolResult::err("子任务已被显式取消；未完成动作不得自动重放"),
            ),
        };
        // Browser resource reclamation follows the executor outcome. Its short
        // grace period doesn't consume the model/tool deadline.
        #[cfg(windows)]
        if result.ok {
            self.browser.prepare_child_close(&child_session_id).await;
        }
        if let Err(error) = self.finish(status, &result) {
            return (
                "failed",
                ToolResult::err(format!(
                    "子任务结果持久化失败：{}",
                    self.redactor.text(&error.to_string())
                )),
            );
        }
        (status, result)
    }
}

impl Drop for SpawnExecution {
    fn drop(&mut self) {
        if !self.finished {
            if let Err(error) = self.finish(
                "interrupted",
                &ToolResult::err("子执行在结果回收前中断；不得自动重放可能产生副作用的步骤"),
            ) {
                eprintln!(
                    "[spawn] 无法保存中断执行：{}",
                    super::redact::redact_str(&error.to_string())
                );
            }
        }
        self.round.take();
    }
}

impl ToolGateway {
    /// Queue handler entry: preserve the exact current dynamic-tool caller,
    /// including its empty/limited builtin surface. The queue ID is a host
    /// reservation and is never taken from spawn model arguments.
    pub async fn spawn_reserved_queue_task(
        &self,
        agent_id: &str,
        session_id: &str,
        task_id: &str,
    ) -> ToolResult {
        let Some(allowlist) = self.invocation_allowlist(agent_id, session_id) else {
            return ToolResult::err("缺少当前调用者授权上下文，拒绝队列派发");
        };
        let Some(item) = crate::task_queue::get(session_id, task_id) else {
            return ToolResult::err("队列占位不存在");
        };
        if item.run_mode != "parallel" || item.status != "dispatching" {
            return ToolResult::err("队列占位已派发或不可用");
        }
        let args = serde_json::json!({"task": item.task, "background": true});
        crate::task_queue::PARALLEL_DISPATCH
            .scope(
                crate::task_queue::ParallelDispatch {
                    session_id: session_id.into(),
                    task_id: task_id.into(),
                },
                self.execute_named(agent_id, session_id, &allowlist, "spawn", &args),
            )
            .await
    }

    /// 子智能体派生（spec: subagent-spawn）：
    /// - 独立上下文（空历史）、自包含任务书
    /// - 工具白名单强制剔除 spawn/agent_manage（单层限制）
    /// - 实例级并发信号量 + 独立超时（超限/超时明确说明）
    /// - 启动/完成/失败事件进主会话事件流（可观测）
    pub(crate) async fn tool_spawn(
        &self,
        parent_allowlist: &[ToolName],
        agent_id: &str,
        session_id: &str,
        args: &serde_json::Value,
    ) -> ToolResult {
        if !args.as_object().is_some_and(|args| {
            args.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "task" | "tools" | "timeoutSecs" | "background" | "op" | "spawnId"
                )
            })
        }) {
            return ToolResult::err("spawn 不接受额外参数，连结体、模型和工作区由宿主绑定");
        }
        // 后台回收面（spec: subagent-spawn 异步并行）：status/list 不走派生流程，
        // 也不依赖执行器装配（只读注册表）
        match args.get("op").and_then(|v| v.as_str()).unwrap_or("") {
            "status" => {
                let sid = args.get("spawnId").and_then(|v| v.as_str()).unwrap_or("");
                return self.spawn_bg_status(session_id, sid);
            }
            "cancel" => {
                let sid = args.get("spawnId").and_then(|v| v.as_str()).unwrap_or("");
                return self.spawn_bg_cancel(session_id, sid);
            }
            "list" => return self.spawn_bg_list(session_id),
            "" if args.get("op").is_none() && args.get("spawnId").is_none() => {}
            _ => return ToolResult::err("spawn 管理操作仅支持 status、list 或 cancel"),
        }
        if self.delegated_tool_names(session_id).is_some() {
            return ToolResult::err("子任务禁止再次派生");
        }
        let detailed = self.spawn_outcome_executor.read().clone();
        let legacy = self.spawn_executor.read().clone();
        let exec: SpawnOutcomeExec = match (detailed, legacy) {
            (Some(exec), _) => exec,
            (None, Some(exec)) => Arc::new(move |agent, session, task, selection| {
                let future = exec(agent, session, task, selection);
                Box::pin(async move {
                    future
                        .await
                        .map(crate::runtime::SpawnExecutionOutput::completed)
                })
            }),
            (None, None) => return ToolResult::err("spawn 执行器未装配（运行时未就绪）"),
        };
        let task = args
            .get("task")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if task.is_empty() {
            return ToolResult::err("task 不能为空：请提供自包含任务书（目标、范围、期望产出）");
        }
        // Resolve the child's built-in surface from the same readiness gates used by the
        // parent's schemas; extension names must be visible to the parent right now.
        let default_readonly = [
            ToolName::Read,
            ToolName::Grep,
            ToolName::Glob,
            ToolName::WebFetch,
            ToolName::SkillRead,
        ];
        let parent_builtin_allowlist = if parent_allowlist.is_empty() {
            default_readonly.to_vec()
        } else {
            parent_allowlist.to_vec()
        };
        let parent_delegated = self.delegated_tool_names(session_id);
        let parent_builtin_allowlist = ToolGateway::resolve_scoped_allowlist(
            &parent_builtin_allowlist,
            self.session_scope_of(session_id),
            parent_delegated.as_ref(),
        );
        let builtin_specs = ToolGateway::tool_specs_gated(
            &parent_builtin_allowlist,
            self.search_ready(),
            self.browser_ready(),
            false,
            self.speech_ready(),
            self.image_gen_ready(),
            self.chart_ready(),
            self.memory_deep(),
        );
        // 不继承父视图/人工裁决权；被显式委派的片段工具只读子执行独立scope。
        // 旧全量压缩与meta管理仍不进入委派，递归和桌面操作另行禁止。
        let pruning = self
            .context_experiments()
            .is_some_and(|experiments| experiments.context_pruning);
        let builtin_specs =
            ToolGateway::tool_specs_experiments(builtin_specs, false, false, false, pruning);
        let available_builtins: std::collections::HashSet<String> =
            builtin_specs.iter().map(|spec| spec.name.clone()).collect();
        let forbidden_builtin = |tool: ToolName| {
            matches!(
                tool,
                ToolName::Spawn
                    | ToolName::AgentManage
                    | ToolName::Computer
                    | ToolName::ResearchReport
            )
        };
        let visible_extensions: std::collections::HashSet<String> =
            if self.session_scope_of(session_id).allows_tools() {
                self.custom_specs_for(agent_id)
                    .into_iter()
                    .chain(self.mcp().tool_snapshot_for(agent_id))
                    .map(|spec| spec.name)
                    .collect()
            } else {
                std::collections::HashSet::new()
            };
        let mut selection = SpawnToolSelection::default();
        if let Some(requested) = args.get("tools").and_then(|value| value.as_array()) {
            let mut denied_extensions = Vec::new();
            for name in requested.iter().filter_map(serde_json::Value::as_str) {
                if let Some(tool) = ToolName::parse(name) {
                    if !forbidden_builtin(tool)
                        && available_builtins.contains(tool.key())
                        && parent_builtin_allowlist.contains(&tool)
                        && !selection.builtins.contains(&tool)
                    {
                        selection.builtins.push(tool);
                    }
                } else if visible_extensions.contains(name) {
                    if !selection.extensions.iter().any(|value| value == name) {
                        selection.extensions.push(name.to_string());
                    }
                } else {
                    denied_extensions.push(name.to_string());
                }
            }
            if !denied_extensions.is_empty() {
                return ToolResult::err(format!(
                    "拒绝未对父个体开放或未就绪的扩展工具：{}",
                    denied_extensions.join(", ")
                ));
            }
        } else {
            selection.builtins = default_readonly
                .into_iter()
                .filter(|tool| {
                    available_builtins.contains(tool.key())
                        && parent_builtin_allowlist.contains(tool)
                })
                .collect();
        }
        if selection.builtins.is_empty() && selection.extensions.is_empty() {
            return ToolResult::err("工具白名单为空（或全部被剔除）：至少保留一个工具");
        }
        let exec = match self.nexus_subagent_executor(parent_allowlist, agent_id, session_id) {
            Ok(Some(cli)) => {
                // 仍经过原生 spawn 的工具授权求交，CLI 不获得 EXM 内建、MCP 或插件执行权。
                selection = SpawnToolSelection::default();
                cli
            }
            Ok(None) => exec,
            Err(error) => return ToolResult::err(format!("CLI 子代理未启动，{error}")),
        };
        let timeout = args
            .get("timeoutSecs")
            .and_then(|v| v.as_u64())
            .unwrap_or(self.spawn_timeout_secs)
            .clamp(5, 1800);
        // 并发闸：try_acquire 即时反馈（排队语义由主智能体重试承担）
        let sem = self.spawn_semaphore.clone();
        let Ok(permit) = sem.clone().try_acquire_owned() else {
            return ToolResult::err(format!(
                "子智能体并发已达上限（{}）：请等待在跑子任务完成后再派生",
                sem.available_permits()
            ));
        };
        let background = args
            .get("background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let result_redactor = super::redact::ToolRedactor::from_args(args);
        let task_preview: String = result_redactor.text(task).chars().take(120).collect();
        let execution = match SpawnExecution::start(
            self,
            session_id,
            agent_id,
            args,
            task_preview.clone(),
            background,
            &selection,
        ) {
            Ok(execution) => execution,
            Err(error) => return ToolResult::err(format!("无法创建子执行会话：{error}")),
        };
        let spawn_id = execution.record.spawn_id.clone();
        let child_session_id = execution.record.child_session_id.clone();
        let parent_execution_id = execution.record.parent_execution_id.clone();
        self.emit_and_persist(CoreEvent {
            kind: "spawn.started".into(),
            session_id: session_id.to_string(),
            payload: serde_json::json!({
                "spawnId": spawn_id, "agentId": agent_id,
                "childSessionId": child_session_id, "parentExecutionId": parent_execution_id,
                "taskPreview": task_preview,
                "tools": selection
                    .builtins
                    .iter()
                    .map(|tool| tool.key().to_string())
                    .chain(selection.extensions.iter().cloned())
                    .collect::<Vec<_>>(),
                "background": background,
            }),
        });
        // 后台模式（spec: subagent-spawn）：立即返回 spawnId，许可随任务体持有至终结；
        // 终态写注册表 + spawn.finished 事件，主智能体期间可继续对话/派生/调工具
        if background {
            let registry = self.spawns_bg.clone();
            let events = self.events.clone();
            // 持久化通道一并移入任务体：终态事件落 store（REST 事件面/WebUI 刷新后可见）
            let store = self.store.clone();
            let session = session_id.to_string();
            let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
            registry.lock().insert(
                spawn_id.clone(),
                SpawnBgTask {
                    spawn_id: spawn_id.clone(),
                    task_preview: task_preview.clone(),
                    session: session.clone(),
                    child_session_id: child_session_id.clone(),
                    started: Instant::now(),
                    state: parking_lot::RwLock::new(SpawnBgState::Running),
                    cancel: cancel_tx,
                    read: parking_lot::RwLock::new(false),
                },
            );
            let task_owned = task.to_string();
            let sid_evt = spawn_id.clone();
            let execution_child = child_session_id.clone();
            let _handle = tokio::spawn(async move {
                let _p = permit; // 许可随任务体存活，终结自动释放
                let (status, result) = execution
                    .run(exec, task_owned, selection, timeout, Some(cancel_rx), None)
                    .await;
                let (state, preview) = if result.ok {
                    let preview = result.output.chars().take(160).collect::<String>();
                    (SpawnBgState::Done(result.output), preview)
                } else if status == "timeout" {
                    (SpawnBgState::Timeout, String::new())
                } else if status == "cancelled" {
                    (SpawnBgState::Cancelled, "已取消".into())
                } else if status == "in_progress" {
                    let error = result
                        .error
                        .unwrap_or_else(|| "子任务仍有未完成事项".into());
                    (SpawnBgState::InProgress(error.clone()), error)
                } else if status == "blocked" {
                    let error = result.error.unwrap_or_else(|| "子任务受阻".into());
                    (SpawnBgState::Blocked(error.clone()), error)
                } else if status == "awaiting_decision" {
                    let error = result.error.unwrap_or_else(|| "子任务等待用户裁决".into());
                    (SpawnBgState::AwaitingDecision(error.clone()), error)
                } else {
                    let error = result.error.unwrap_or_default();
                    (SpawnBgState::Failed(error.clone()), error)
                };
                if let Some(t) = registry.lock().get(&sid_evt) {
                    *t.state.write() = state;
                }
                let completion_reason = store
                    .get_spawn_execution(&sid_evt)
                    .ok()
                    .flatten()
                    .and_then(|record| record.effective_completion_reason())
                    .or_else(|| spawn_completion_reason(status));
                let evt = crate::tools::redact_core_event(CoreEvent {
                    kind: "spawn.finished".into(),
                    session_id: session,
                    payload: serde_json::json!({
                        "spawnId": sid_evt, "status": status,
                        "completionReason": completion_reason.map(|reason| reason.key()),
                        "background": true,
                        "childSessionId": execution_child, "parentExecutionId": parent_execution_id,
                        "summaryPreview": preview,
                    }),
                });
                crate::round_trace::push_activity_event(evt.clone());
                crate::types::broadcast_core_event(&events, evt.clone());
                // 落 store：REST 事件 API / WebUI 刷新后可查（与 emit_and_persist 同口径）
                let env = crate::types::Envelope::new(
                    format!("session.{}.events", evt.session_id),
                    "tools",
                    "broadcast",
                    "event",
                    evt.session_id.clone(),
                    serde_json::to_value(&evt).unwrap_or(serde_json::Value::Null),
                );
                let _ = store.append_event(&env);
            });
            return ToolResult::ok(format!(
                "子任务已后台启动：spawnId={spawn_id}\nchildSessionId={child_session_id}\n任务：{task_preview}\n用 spawn(op=\"status\", spawnId=\"{spawn_id}\") 查询结果；spawn(op=\"list\") 列全部。完成后下一轮上下文会自动提醒。"
            ));
        }
        let task_owned = task.to_string();
        let cancellation = crate::round_trace::subscribe_cancel(session_id);
        let scoped_cancellation = super::gateway::SPAWN_CANCELLATION
            .try_with(Clone::clone)
            .ok();
        let (status, mut result) = execution
            .run(
                exec,
                task_owned,
                selection,
                timeout,
                cancellation,
                scoped_cancellation,
            )
            .await;
        self.emit_and_persist(CoreEvent {
            kind: "spawn.finished".into(),
            session_id: session_id.to_string(),
            payload: serde_json::json!({
                "spawnId": spawn_id, "status": status,
                "completionReason": spawn_completion_reason(status).map(|reason| reason.key()),
                "background": false,
                "childSessionId": child_session_id, "parentExecutionId": parent_execution_id,
                "summaryPreview": result.output.chars().take(160).collect::<String>(),
                "error": result.error,
            }),
        });
        let receipt = format!(
            "spawnId={spawn_id}\nchildSessionId={child_session_id}\ncompletionReason={}",
            spawn_completion_reason(status)
                .map(|reason| reason.key())
                .unwrap_or("unknown")
        );
        if result.ok {
            result.output.push_str(&format!("\n\n{receipt}"));
        } else {
            result.error = Some(format!("{}\n{receipt}", result.error.unwrap_or_default()));
        }
        result
    }

    /// 主动压缩只使用当前会话、当前调用者的摘要路由，不接受跨会话来源。
    pub(crate) async fn tool_context_compact(
        &self,
        agent_id: &str,
        session_id: &str,
        args: &serde_json::Value,
    ) -> anyhow::Result<ToolResult> {
        if !self.context_experiments().is_some_and(|e| {
            e.dynamic_compaction && !e.sliding_context_window && !e.context_pruning
        }) {
            return Ok(ToolResult::err(
                "仅在动态压缩开启且滑动窗口和片段剔除关闭时可主动压缩",
            ));
        }
        if self.context_source_disabled(session_id, crate::context_files::SourceKind::Retrieval) {
            return Ok(ToolResult::err("会话摘要来源已禁用"));
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Options {
            keep_recent: Option<u64>,
            #[serde(default)]
            note: String,
        }
        let Ok(options) = serde_json::from_value::<Options>(args.clone()) else {
            return Ok(ToolResult::err("主动压缩只接受 keepRecent 和 note"));
        };
        let keep = options
            .keep_recent
            .unwrap_or(crate::compaction::COMPACT_KEEP as u64)
            .clamp(2, 100) as usize;
        let history = crate::compaction::RollingHistory::manual(
            &self.store,
            session_id,
            keep,
            Some(agent_id),
        )?;
        if !history.needs_summary() {
            return Ok(ToolResult::ok("窗口外没有可压缩的历史，无需压缩。"));
        }
        let fallback = self.compactor.read().clone();
        let target = self.agent_aux_model_full(
            crate::model_routing::ModelPurpose::Summary,
            "压缩会话历史",
            fallback,
        );
        let response = history
            .request_checked(self, session_id, &options.note, target)
            .await?;
        let Some((summary, n)) = history.finish_manual(&self.store, session_id, response)? else {
            return Ok(ToolResult::err(
                "未获得有效摘要，保留原有摘要和未覆盖的历史。",
            ));
        };
        crate::context_pruning::execution::note_manual_summary(agent_id, session_id);
        self.emit_and_persist(CoreEvent {
            kind: "context.compacted".into(),
            session_id: session_id.to_string(),
            payload: serde_json::json!({
                "agentId": agent_id, "messagesCompacted": n,
                "keepRecent": keep, "summaryChars": summary.chars().count(),
            }),
        });
        Ok(ToolResult::ok(format!(
            "已压缩 {n} 条更早历史为滚动摘要（保留至少 {keep} 条原文）。摘要要点：{}",
            summary.chars().take(300).collect::<String>()
        )))
    }
}
