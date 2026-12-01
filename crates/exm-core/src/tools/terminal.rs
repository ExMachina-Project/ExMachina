//! 终端工具与有会话、项目归属的后台受管作业。

use super::*;

/// 后台 spawn 子任务终态（spec: subagent-spawn 异步并行）
#[derive(Debug, Clone)]
pub enum SpawnBgState {
    Running,
    Done(String),
    InProgress(String),
    Blocked(String),
    AwaitingDecision(String),
    Failed(String),
    Timeout,
    Cancelled,
}

/// 后台 spawn 注册条目：终态暂存 + 已读标记（未回收提醒注入用）
pub struct SpawnBgTask {
    pub spawn_id: String,
    pub task_preview: String,
    pub session: String,
    pub child_session_id: String,
    pub started: Instant,
    pub state: parking_lot::RwLock<SpawnBgState>,
    /// Explicit cancellation handle; background work must outlive the parent
    /// chat round but remain stoppable by its owning session.
    pub cancel: tokio::sync::watch::Sender<bool>,
    /// 终态是否已被 status/list 读取（未读的终态进系统提示提醒）
    pub read: parking_lot::RwLock<bool>,
}
impl ToolGateway {
    /// 工作台树遍历辅助（自由函数，见下方 walk_tree）
    pub(crate) async fn tool_terminal(
        &self,
        agent_id: &str,
        session_id: &str,
        args: &serde_json::Value,
    ) -> ToolResult {
        let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("run");
        // 后台任务轮询 / 终止 / 清单（不经过白名单与审批：对象是已批准过的任务）
        match op {
            "write" => {
                return self.write_interactive(
                    session_id,
                    args.get("taskId").and_then(|v| v.as_str()).unwrap_or(""),
                    args.get("data").and_then(|v| v.as_str()).unwrap_or(""),
                )
            }
            "resize" => {
                let cols = args.get("cols").and_then(|v| v.as_u64()).unwrap_or(0);
                let rows = args.get("rows").and_then(|v| v.as_u64()).unwrap_or(0);
                return self.resize_interactive(
                    session_id,
                    args.get("taskId").and_then(|v| v.as_str()).unwrap_or(""),
                    cols,
                    rows,
                );
            }
            "eof" => {
                return self.eof_interactive(
                    session_id,
                    args.get("taskId").and_then(|v| v.as_str()).unwrap_or(""),
                )
            }
            "poll" => {
                let id = args.get("taskId").and_then(|v| v.as_str()).unwrap_or("");
                if id.starts_with("pty-") {
                    return match super::terminal_output::PageRequest::parse(args) {
                        Ok(None) => self.poll_interactive(session_id, id),
                        Ok(Some(page)) => self.poll_interactive_page(session_id, id, page).await,
                        Err(error) => ToolResult::err(error.to_string()),
                    };
                }
                return match super::terminal_output::PageRequest::parse(args) {
                    Ok(None) => self.poll_background(session_id, id),
                    Ok(Some(page)) => self.poll_background_page(session_id, id, page).await,
                    Err(error) => ToolResult::err(error.to_string()),
                };
            }
            "kill" => {
                if args
                    .get("taskId")
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| id.starts_with("pty-"))
                {
                    return self
                        .kill_interactive(
                            session_id,
                            args.get("taskId").and_then(|v| v.as_str()).unwrap_or(""),
                        )
                        .await;
                }
                return self
                    .kill_background(
                        session_id,
                        args.get("taskId").and_then(|v| v.as_str()).unwrap_or(""),
                    )
                    .await;
            }
            "list" => return self.list_background(session_id),
            _ => {}
        }
        let cmd = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if cmd.is_empty() {
            return ToolResult::err("command 不能为空");
        }
        let background = args
            .get("background")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let timeout_secs = args.get("timeoutSecs").and_then(|value| value.as_u64());
        let interactive = match args.get("interactive") {
            None => false,
            Some(value) => match value.as_bool() {
                Some(value) => value,
                None => return ToolResult::err("interactive 必须是布尔值"),
            },
        };
        if interactive && !background {
            return ToolResult::err("interactive 终端必须显式使用 background=true");
        }
        let approval_request = |approval_command: String, elevated: bool| {
            super::terminal_jobs::TerminalApprovalRequest {
                command: cmd.clone(),
                approval_command,
                background,
                timeout_secs,
                interactive,
                elevated,
                exec_user: self.security.exec_user.clone(),
                exec_home: self.security.exec_home.clone(),
            }
        };
        // 逃逸/写入语义（` $( > < &）仍一律拒绝：命令替换绕过解析、重定向写文件、
        // 后台执行，白名单管不住。链式分隔（| && || ;）改走逐段白名单
        // （chain_allowed：每段首命令都过白名单才放行，攻击面与单命令一致）。
        if contains_shell_chain(&cmd) {
            return ToolResult::err(
                "命令包含命令替换 / 重定向 / 后台符（` $( > < &），白名单不放行；请去掉后重试或拆成多次调用。",
            );
        }
        let lowered = cmd.to_lowercase();
        let whitelisted = chain_allowed(&cmd);
        // root 提权闸门（agent-exec-confinement）：提权命令无视白名单直达审批——
        // 白名单匹配的是命令内容（apt/git/...），提权前缀（sudo/su/...）本身越权。
        // execUser 约束开启时才拦截（关 = 旧行为，sudo 按普通命令走既有闸门）。
        if !self.security.exec_user.trim().is_empty()
            && super::allowlist::is_elevation_command(&cmd)
        {
            return self
                .gate_terminal(
                    agent_id,
                    session_id,
                    approval_request(format!("[root] {cmd}"), true),
                )
                .await;
        }
        // risky blocks high-risk commands; always blocks all commands. Allowlist prefixes pass.
        // 拦截后运行时原地等待人工决定（security.approvalWaitSecs）：
        // 批准 → 系统代执行，输出直接回灌本工具结果，模型继续干活；拒绝/超时 → 受阻回流。
        let mode = self.security.exec_approval.as_str();
        // 命令分档闸门（agent-budget-audit 3.3）：tier_gate 联动判定
        // （capability × 审批档 × 命令分档）。Denied 档（rm/format/dd…）无论
        // 白名单命中与否、审批档位为何，一律走审批——off 档对白名单受控命令宽松，
        // 对破坏性命令永远不放行。能力边界（仅聊天档）：本工具在 Chat 档不可达
        // （runtime 执行层全拒），tier_gate 的边界文案兜底防御纵深。
        let scope = self.session_scope_of(session_id);
        let tier = super::allowlist::tier_of_command(&cmd);
        let (tier_pass, tier_deny_msg) = super::allowlist::tier_gate(&cmd, scope, mode);
        if let Some(deny_msg) = tier_deny_msg.filter(|_| !tier_pass) {
            return ToolResult::err(deny_msg);
        }
        if !tier_pass {
            return self
                .gate_terminal(
                    agent_id,
                    session_id,
                    approval_request(format!("[红线] {cmd}"), false),
                )
                .await;
        }
        if !whitelisted {
            // 白名单外命令（审批经济学）：**无害即直通**——非 Denied 档且无
            // 高危特征（is_destructive_command）时不进审批。此前 risky/always
            // 档下白名单外一律进审批，「跑个 mkdir/go/pytest 都要人工介入」。
            // off 档保持白名单即全部边界的历史语义（无害也不例外——off 的
            // 语义就是零信任白名单模式）。
            let harmless =
                tier != super::allowlist::CommandTier::Denied && !is_destructive_command(&lowered);
            if mode == "off" {
                return ToolResult::err(format!(
                    "命令不在白名单: {cmd}（白名单按「命令 + 子命令」逐段匹配——链式命令每段都须在白名单；\
                     可将 security.execApproval 设为 risky/always 走人工审批放行）"
                ));
            }
            if !harmless {
                return self
                    .gate_terminal(agent_id, session_id, approval_request(cmd.clone(), false))
                    .await;
            }
        }
        if mode == "risky" || mode == "always" {
            let allowlisted = self.security.exec_allowlist.iter().any(|p| {
                !p.trim().is_empty() && lowered.starts_with(p.trim().to_lowercase().as_str())
            });
            // 高危判定不再叠加审批档：risky 拦高危（既有语义），always 档
            // 高危也拦但**白名单外无害命令已放行**（上一分支）——「全拦」的
            // 旧语义降级为「高危必拦」，审批只花在真危险的东西上。
            let gated = is_destructive_command(&lowered);
            if gated && !allowlisted {
                return self
                    .gate_terminal(agent_id, session_id, approval_request(cmd.clone(), false))
                    .await;
            }
        }
        // 沙箱 strict：联网类命令（安装/下载/克隆）默认需审批——把「外联」与「本地干活」分开
        if self.sandbox.strict() && !self.sandbox.allow_network && is_network_command(&lowered) {
            return self
                .gate_terminal(agent_id, session_id, approval_request(cmd.clone(), false))
                .await;
        }
        let workspace = match self.workspace_for_session(session_id).canonicalize() {
            Ok(workspace) => workspace,
            Err(error) => return ToolResult::err(format!("项目工作目录不可用: {error}")),
        };
        self.execute_terminal_request(&approval_request(cmd.clone(), false), session_id, workspace)
            .await
    }

    /// 后台 spawn 单查（spec: subagent-spawn）：终态全文返回并置已读（提醒不再注入）
    pub(crate) fn spawn_bg_status(&self, session_id: &str, spawn_id: &str) -> ToolResult {
        if spawn_id.is_empty() {
            return ToolResult::err("op=status 需要 spawnId");
        }
        let Some(mut record) = self.store.get_spawn_execution(spawn_id).ok().flatten() else {
            return ToolResult::err(format!("后台子任务不存在: {spawn_id}"));
        };
        if record.parent_session_id != session_id {
            return ToolResult::err(format!("后台子任务不属于当前会话: {spawn_id}"));
        }
        let guard = self.spawns_bg.lock();
        let live = guard
            .get(spawn_id)
            .filter(|task| task.session == session_id);
        let execution_active = crate::round_trace::is_running(&record.child_session_id);
        let elapsed = live
            .map(|task| task.started.elapsed().as_secs())
            .unwrap_or_else(|| elapsed_seconds(&record.started_at));
        let out = match record.status.as_str() {
            "running" if live.is_some() || execution_active => {
                let task_preview = live
                    .map(|task| task.task_preview.as_str())
                    .unwrap_or(record.task_preview.as_str());
                format!(
                    "子任务 {spawn_id} 运行中（已 {elapsed}s）\nparentExecutionId={}\nchildSessionId={}\n任务：{}\n请稍后再查。",
                    record.parent_execution_id.as_deref().unwrap_or("unavailable"),
                    record.child_session_id,
                    task_preview
                )
            }
            "running" => {
                record.status = "interrupted".into();
                record.completion_reason = Some(crate::types::CompletionReason::InProgress);
                record.finished_at = Some(crate::types::now_iso());
                record.error = Some("执行器已不在运行，结果未自动重放；请检查子会话证据。".into());
                if let Err(error) = self.store.put_spawn_execution(&record) {
                    return ToolResult::err(format!("无法恢复子任务状态：{error}"));
                }
                format!(
                    "子任务 {spawn_id} 已中断（已 {elapsed}s）；childSessionId={}\n{}",
                    record.child_session_id,
                    record.error.as_deref().unwrap_or_default()
                )
            }
            "done" => {
                if let Some(task) = live {
                    *task.read.write() = true;
                }
                format!(
                    "子任务 {spawn_id} 已完成（耗时 {elapsed}s）；parentExecutionId={}；childSessionId={}：\n{}",
                    record.parent_execution_id.as_deref().unwrap_or("unavailable"),
                    record.child_session_id,
                    record.result.as_deref().unwrap_or_default()
                )
            }
            "timeout" => {
                if let Some(task) = live {
                    *task.read.write() = true;
                }
                format!(
                    "子任务 {spawn_id} 超时被终止（{elapsed}s）；childSessionId={}\n{}",
                    record.child_session_id,
                    record.error.as_deref().unwrap_or_default()
                )
            }
            "cancelled" => {
                if let Some(task) = live {
                    *task.read.write() = true;
                }
                format!(
                    "子任务 {spawn_id} 已取消（耗时 {elapsed}s）；childSessionId={}\n{}",
                    record.child_session_id,
                    record.error.as_deref().unwrap_or_default()
                )
            }
            "in_progress" | "blocked" | "awaiting_decision" => {
                if let Some(task) = live {
                    *task.read.write() = true;
                }
                let label = match record.status.as_str() {
                    "in_progress" => "尚未完成",
                    "blocked" => "受阻",
                    _ => "等待裁决",
                };
                format!(
                    "子任务 {spawn_id} {label}（耗时 {elapsed}s）；childSessionId={}\n{}",
                    record.child_session_id,
                    record
                        .error
                        .as_deref()
                        .or(record.result.as_deref())
                        .unwrap_or_default()
                )
            }
            status => {
                if let Some(task) = live {
                    *task.read.write() = true;
                }
                format!(
                    "子任务 {spawn_id} {status}（耗时 {elapsed}s）；childSessionId={}\n{}",
                    record.child_session_id,
                    record
                        .error
                        .as_deref()
                        .or(record.result.as_deref())
                        .unwrap_or_default()
                )
            }
        };
        let out = match record.effective_completion_reason() {
            Some(reason) => format!("{out}\ncompletionReason={}", reason.key()),
            None => out,
        };
        drop(guard);
        ToolResult::ok(out)
    }

    /// Explicitly stop a background child execution. The parent chat round may
    /// already be over, so this uses the child-owned cancellation handle rather
    /// than the parent's round guard.
    pub(crate) fn spawn_bg_cancel(&self, session_id: &str, spawn_id: &str) -> ToolResult {
        if spawn_id.is_empty() {
            return ToolResult::err("op=cancel 需要 spawnId");
        }
        let Some(record) = self.store.get_spawn_execution(spawn_id).ok().flatten() else {
            return ToolResult::err(format!("后台子任务不存在: {spawn_id}"));
        };
        if record.parent_session_id != session_id {
            return ToolResult::err(format!("后台子任务不属于当前会话: {spawn_id}"));
        }
        if record.status != "running" {
            return ToolResult::err(format!("后台子任务已是终态：{}", record.status));
        }
        let cancel = self
            .spawns_bg
            .lock()
            .get(spawn_id)
            .filter(|task| task.session == session_id)
            .map(|task| task.cancel.clone());
        let Some(cancel) = cancel else {
            return ToolResult::err("后台子任务句柄已丢失，已按中断处理；不会自动重放");
        };
        // Child approval loops and child tool calls observe their own session
        // cancellation. Core approval_decide also re-checks this flag before
        // replay, so a late approval cannot execute the canceled action.
        crate::round_trace::request_cancel(&record.child_session_id);
        let _ = cancel.send(true);
        let cancelled_approvals =
            self.cancel_pending_approvals_for_session(&record.child_session_id);
        ToolResult::ok(format!(
            "已请求取消后台子任务 {spawn_id}（同时关闭 {cancelled_approvals} 条待审批动作）；请用 op=status 查询最终终态。"
        ))
    }

    /// Stop all live background children of a session. Explicit parent stop
    /// propagates cancellation; ordinary parent-round completion does not.
    pub(crate) fn cancel_spawn_children(&self, session_id: &str) -> usize {
        let spawn_ids: Vec<String> = self
            .spawns_bg
            .lock()
            .values()
            .filter(|task| task.session == session_id)
            .filter(|task| matches!(&*task.state.read(), SpawnBgState::Running))
            .map(|task| task.spawn_id.clone())
            .collect();
        spawn_ids
            .iter()
            .filter(|spawn_id| self.spawn_bg_cancel(session_id, spawn_id).ok)
            .count()
    }

    /// 后台 spawn 清单（spec: subagent-spawn）：本会话全部子任务，最新在前；
    /// 终态条目顺带置已读（list 全量浏览即视为收讫）
    pub(crate) fn spawn_bg_list(&self, session_id: &str) -> ToolResult {
        let records = match self.store.list_spawn_executions(session_id) {
            Ok(rows) => rows,
            Err(error) => return ToolResult::err(format!("无法读取子任务清单：{error}")),
        };
        if records.is_empty() {
            return ToolResult::ok("当前会话无子任务。");
        }
        let mut guard = self.spawns_bg.lock();
        let mut out = format!("子任务（{} 个，最新在前）：\n", records.len());
        for (i, mut record) in records.into_iter().enumerate() {
            let live = guard
                .get(&record.spawn_id)
                .filter(|task| task.session == session_id);
            let execution_active = crate::round_trace::is_running(&record.child_session_id);
            let elapsed = live
                .map(|task| task.started.elapsed().as_secs())
                .unwrap_or_else(|| elapsed_seconds(&record.started_at));
            if record.status == "running" && live.is_none() && !execution_active {
                record.status = "interrupted".into();
                record.completion_reason = Some(crate::types::CompletionReason::InProgress);
                record.finished_at = Some(crate::types::now_iso());
                record.error = Some("执行器已不在运行，结果未自动重放；请检查子会话证据。".into());
                if let Err(error) = self.store.put_spawn_execution(&record) {
                    return ToolResult::err(format!("无法恢复子任务状态：{error}"));
                }
            }
            let status = match record.status.as_str() {
                "running" => "运行中".to_string(),
                "done" => {
                    if let Some(task) = live {
                        *task.read.write() = true;
                    }
                    "已完成——用 op=status 取结果".to_string()
                }
                "timeout" => "超时终止".to_string(),
                "cancelled" => "已取消".to_string(),
                "in_progress" => "尚未完成——用 op=status 取详情".to_string(),
                "blocked" => "受阻——用 op=status 取详情".to_string(),
                "awaiting_decision" => "等待裁决——用 op=status 取详情".to_string(),
                "failed" => "失败——用 op=status 取详情".to_string(),
                "interrupted" => "中断——未自动重放".to_string(),
                other => format!("{other}（耗时 {elapsed}s）"),
            };
            out.push_str(&format!(
                "{}. [spawnId={}] [parentExecutionId={}] [childSessionId={}] {} [{}]{}\n",
                i + 1,
                record.spawn_id,
                record
                    .parent_execution_id
                    .as_deref()
                    .unwrap_or("unavailable"),
                record.child_session_id,
                record.task_preview,
                status,
                record
                    .effective_completion_reason()
                    .map(|reason| format!(" [completionReason={}]", reason.key()))
                    .unwrap_or_default()
            ));
        }
        // 容量上界：每会话最近 50 条，超出丢最旧（防注册表无限膨胀）
        let mut by_session: Vec<(String, Instant)> = guard
            .values()
            .filter(|t| t.session == session_id)
            .map(|t| (t.spawn_id.clone(), t.started))
            .collect();
        if by_session.len() > 50 {
            by_session.sort_by_key(|(_, s)| *s);
            for (id, _) in by_session.drain(..by_session.len() - 50) {
                guard.remove(&id);
            }
        }
        drop(guard);
        ToolResult::ok(out)
    }

    /// 未回收提醒（spec: subagent-spawn）：本会话已终结未被 status/list 读取的
    /// 后台子任务终态摘要，注入下一轮系统提示（限 5 条，最新在前）
    pub fn spawn_pending_note(&self, session_id: &str) -> Option<String> {
        let guard = self.spawns_bg.lock();
        // 拥有式收集：preview 转成 String，避免注册表锁内借用外泄
        let mut unread: Vec<(std::time::Instant, String, String, usize)> = Vec::new();
        for t in guard.values() {
            if t.session != session_id || *t.read.read() {
                continue;
            }
            let elapsed = t.started.elapsed().as_secs() as usize;
            match &*t.state.read() {
                SpawnBgState::Running => continue,
                SpawnBgState::Done(text) => {
                    let preview: String = text.chars().take(200).collect();
                    unread.push((t.started, t.spawn_id.clone(), preview, elapsed));
                }
                SpawnBgState::InProgress(msg) => {
                    unread.push((
                        t.started,
                        t.spawn_id.clone(),
                        msg.chars().take(200).collect(),
                        elapsed,
                    ));
                }
                SpawnBgState::Blocked(msg) => {
                    unread.push((
                        t.started,
                        t.spawn_id.clone(),
                        msg.chars().take(200).collect(),
                        elapsed,
                    ));
                }
                SpawnBgState::AwaitingDecision(msg) => {
                    unread.push((
                        t.started,
                        t.spawn_id.clone(),
                        msg.chars().take(200).collect(),
                        elapsed,
                    ));
                }
                SpawnBgState::Failed(msg) => {
                    let preview: String = msg.chars().take(200).collect();
                    unread.push((t.started, t.spawn_id.clone(), preview, elapsed));
                }
                SpawnBgState::Timeout => {
                    unread.push((t.started, t.spawn_id.clone(), "超时被终止".into(), elapsed));
                }
                SpawnBgState::Cancelled => {
                    unread.push((t.started, t.spawn_id.clone(), "已取消".into(), elapsed));
                }
            }
        }
        drop(guard);
        if unread.is_empty() {
            return None;
        }
        unread.sort_by_key(|(s, _, _, _)| std::cmp::Reverse(*s));
        let mut out = String::from("## 后台子任务结果待收\n");
        for (_, id, preview, elapsed) in unread.iter().take(5) {
            out.push_str(&format!("- [{id}]（{elapsed}s）：{preview}\n"));
        }
        if unread.len() > 5 {
            out.push_str(&format!("- …（另有 {} 个未列出）\n", unread.len() - 5));
        }
        out.push_str("用 spawn(op=\"status\", spawnId=...) 收取全文。");
        Some(out)
    }
}

fn elapsed_seconds(started_at: &str) -> u64 {
    let Ok(started) = chrono::DateTime::parse_from_rfc3339(started_at) else {
        return 0;
    };
    chrono::Utc::now()
        .signed_duration_since(started.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0) as u64
}
