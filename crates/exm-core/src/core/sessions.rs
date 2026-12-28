//! core/sessions.rs —— Core 会话域（codebase-refactor 拆分）：会话 CRUD、
//! undo/edit/fork、轮次快照回看、检查点、审批会话授权的归属与查询、会话起源
//! 标记、空闲流批量归档（archive_idle_flow_sessions/archive_flow_sessions）。
//! 纯搬移：方法签名与实现零改动；chat 系跨域粘合留 lib.rs 组合根。

use super::super::Core;
use crate::registry::LocalRegistry;
use crate::types::*;

/// 会话归属键 → 轮次作用域元组：`"single:<id>"` → (单智能体原组回落, Some(id))；
/// 组名 → (组名, None)。目标被删除时返回 None，已绑定会话必须停止执行。
pub(crate) fn parse_session_scope(
    registry: &LocalRegistry,
    group_id: &str,
) -> Option<(String, Option<String>)> {
    if let Some(id) = group_id.strip_prefix("single:") {
        if registry.single_exists(id) {
            return Some((registry.active_group_global(), Some(id.to_string())));
        }
        return None;
    }
    let g = group_id.trim();
    if !g.is_empty() && registry.group_exists(g) {
        return Some((g.to_string(), None));
    }
    None
}

impl Core {
    /// 会话 token 用量：优先真实用量（provider 上报），无记录时退回字符估算（全部消息陈述字符 / 4）
    pub fn session_tokens_estimate(&self, session_id: &str) -> u64 {
        let (prompt, completion, calls) = self.store.usage_total(session_id);
        if calls > 0 {
            return prompt + completion;
        }
        self.store
            .list_messages(session_id, 500)
            .unwrap_or_default()
            .iter()
            .map(|m| {
                m.statements
                    .iter()
                    .map(|s| s.text.chars().count() as u64)
                    .sum::<u64>()
                    / 4
            })
            .sum()
    }
    /// 会话用量明细：(prompt, completion, 调用次数)
    pub fn session_usage(&self, session_id: &str) -> (u64, u64, usize) {
        self.store.usage_total(session_id)
    }
    fn checkpoints_dir(&self) -> std::path::PathBuf {
        self.config()
            .workspace_root
            .join(".exmachina")
            .join("checkpoints")
    }
    /// 检查点清单：(日期, 相对路径, 字节数)，按日期倒序
    pub fn list_checkpoints(&self) -> Vec<(String, String, u64)> {
        let root = self.checkpoints_dir();
        let mut out: Vec<(String, String, u64)> = Vec::new();
        let Ok(days) = std::fs::read_dir(&root) else {
            return out;
        };
        for day in days.flatten() {
            if !day.path().is_dir() {
                continue;
            }
            let date = day.file_name().to_string_lossy().to_string();
            let mut stack = vec![day.path()];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for e in entries.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if let Ok(rel) = p.strip_prefix(&root).map(|r| r.to_path_buf()) {
                        // 去掉前缀的 <日期>/ 段
                        let rel_str = rel
                            .components()
                            .skip(1)
                            .map(|c| c.as_os_str().to_string_lossy().to_string())
                            .collect::<Vec<_>>()
                            .join("/");
                        let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                        out.push((date.clone(), rel_str, size));
                    }
                }
            }
        }
        out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        out
    }
    /// 回滚检查点：`date` 为空取最近一份；返回被覆盖的文件相对路径
    pub fn restore_checkpoint(&self, date: Option<&str>, rel: &str) -> anyhow::Result<String> {
        let target = self
            .config()
            .workspace_root
            .join(".exmachina")
            .join("checkpoints");
        let day = match date {
            Some(d) if !d.trim().is_empty() => d.trim().to_string(),
            _ => self
                .list_checkpoints()
                .first()
                .map(|(d, _, _)| d.clone())
                .ok_or_else(|| anyhow::anyhow!("没有可用的检查点"))?,
        };
        let src = target.join(&day).join(rel);
        if !src.is_file() {
            anyhow::bail!("检查点不存在：{day}/{rel}");
        }
        let dst = self.config().workspace_root.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&src, &dst)?;
        Ok(format!(
            "已回滚 {} → {rel}（来自检查点 {day}）",
            dst.display()
        ))
    }
    /// 消息撤销（9.2）：空闲强校验 → 游标回退（截断部分归档可查）→ 上下文重建
    /// → 可选检查点联动回滚 → 审计事件。返回 {archived, restored, cursor}。
    pub async fn undo_session(
        &self,
        session_id: &str,
        upto_turn: usize,
        restore_files: bool,
    ) -> anyhow::Result<serde_json::Value> {
        let lock = self.run_lock(session_id);
        // 空闲校验：处理中拒绝（spec 硬性要求）
        let _guard = lock
            .try_lock()
            .map_err(|_| anyhow::anyhow!("会话正在处理中，请等待当前任务完成后再撤销"))?;
        anyhow::ensure!(
            !crate::round_trace::is_running(session_id),
            "会话正在处理中，请等待当前任务完成后再撤销"
        );
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("会话不存在: {session_id}"))?;
        anyhow::ensure!(
            session.collaboration_id.is_none(),
            "协作成员会话不能单独撤销"
        );
        let root = if restore_files {
            session
                .workspace
                .as_deref()
                .map(crate::workspace::pinned)
                .transpose()?
        } else {
            None
        };
        anyhow::ensure!(session.id == session_id, "原会话身份不符");
        let history = self.store.restore_turn(&session, upto_turn, None)?;
        let (cursor, archived) = (history.cursor, history.archived);

        // 检查点联动回滚：该轮之后各快照登记的文件变更，按轮次倒序恢复
        let mut restored: Vec<String> = Vec::new();
        if restore_files {
            for snap in history.later {
                for cp in snap.checkpoint_ids.iter().rev() {
                    let Some((date, rel)) = cp.split_once('/') else {
                        continue;
                    };
                    let outcome = if let Some(root) = &root {
                        (|| {
                            let source = crate::workspace::checkpoint(
                                root,
                                date,
                                std::path::Path::new(rel),
                            )?;
                            anyhow::ensure!(source.is_file(), "检查点不存在");
                            let target = self.orchestrator().tools.editor_path_in(root, rel)?;
                            if let Some(parent) = target.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            std::fs::copy(source, target)?;
                            Ok(String::new())
                        })()
                    } else {
                        self.restore_checkpoint(Some(date), rel)
                    };
                    match outcome {
                        Ok(_) => restored.push(cp.clone()),
                        Err(e) => eprintln!("[undo] 检查点恢复失败 {cp}: {e}"),
                    }
                }
            }
        }

        // 只在历史、派生状态和快照裁剪全部确认之后发布。
        self.store.audit_tool_best_effort(
            "webui",
            "session_undo",
            &serde_json::json!({ "session": session_id, "uptoTurn": upto_turn, "restoreFiles": restore_files }),
            &format!("撤销至第 {upto_turn} 轮：归档 {archived} 条，联动回滚 {} 个文件", restored.len()),
            0,
        );
        let payload = serde_json::json!({
            "session": session_id, "uptoTurn": upto_turn, "cursor": cursor,
            "archived": archived, "restored": restored,
        });
        crate::types::broadcast_core_event(
            &self.events,
            CoreEvent {
                kind: "session.undo".into(),
                session_id: session_id.to_string(),
                payload: payload.clone(),
            },
        );
        Ok(payload)
    }
    /// 编辑重发（9.3）：撤销至该轮之前（原内容归档可查）后以新内容触发新一轮处理。
    /// `turn` 为被编辑的用户消息所在轮次。
    pub async fn edit_resend(
        &self,
        session_id: &str,
        turn: usize,
        new_text: &str,
    ) -> anyhow::Result<serde_json::Value> {
        if new_text.trim().is_empty() {
            anyhow::bail!("新内容不能为空");
        }
        let upto = turn.saturating_sub(1);
        let info = self.undo_session(session_id, upto, true).await?;
        // 以新内容重新执行（原内容已在归档中可查）
        self.chat(session_id, new_text).await?;
        Ok(serde_json::json!({ "undone": info, "resent": true, "turn": turn }))
    }
    /// 会话分支派生（9.4）：新会话携带截至该轮的完整历史副本与派生来源标注；
    /// 组归属（= 权限与成员上下文）继承，原会话不变。返回新会话。
    pub fn fork_session(&self, session_id: &str, upto_turn: usize) -> anyhow::Result<Session> {
        let lock = self.run_lock(session_id);
        let _guard = lock
            .try_lock()
            .map_err(|_| anyhow::anyhow!("会话正在处理中，请等待当前任务完成后再分叉"))?;
        anyhow::ensure!(
            !crate::round_trace::is_running(session_id),
            "会话正在处理中，请等待当前任务完成后再分叉"
        );
        let src = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("会话不存在: {session_id}"))?;
        anyhow::ensure!(src.collaboration_id.is_none(), "协作成员会话不能单独分叉");
        anyhow::ensure!(src.id == session_id, "原会话身份不符");
        let now = now_iso();
        let mut fork = Session {
            group_type: src.group_type,
            group_snapshot: src.group_snapshot.clone(),
            id: new_id(),
            title: format!("{}（分支·至第 {upto_turn} 轮）", src.title),
            status: "active".into(),
            origin: None,
            origin_label: None,
            group_id: src.group_id.clone(), // 权限与组继承
            workspace: src.workspace.clone(),
            collaboration_id: None,
            memory_partition: src.memory_partition.clone(), // 记忆分区随会话继承
            rolling_summary: None,                          // 仅可由同代检查点填充
            summary_upto: None,
            summary_cursor: None,
            parent_session: Some(src.id.clone()),
            parent_upto: Some(upto_turn),
            last_message_preview: None,
            last_active_at: None,
            pinned: false,     // 置顶不继承分支
            archived_at: None, // 归档态不继承分支（分支从活跃态开始）
            message_count: None,
            ledger: SessionLedger::default(),
            created_at: now.clone(),
            updated_at: now,
        };
        let copied = self
            .store
            .restore_turn(&src, upto_turn, Some(&mut fork))?
            .cursor;
        self.store.audit_tool_best_effort(
            "webui",
            "session_fork",
            &serde_json::json!({ "source": session_id, "uptoTurn": upto_turn, "fork": fork.id }),
            &format!("派生分支会话 {}（复制 {copied} 条消息）", fork.id),
            0,
        );
        crate::types::broadcast_core_event(
            &self.events,
            CoreEvent {
                kind: "session.fork".into(),
                session_id: fork.id.clone(),
                payload: serde_json::json!({ "source": session_id, "uptoTurn": upto_turn, "fork": fork.id, "copied": copied }),
            },
        );
        Ok(fork)
    }
    /// 停止会话运行中的轮次：置位取消令牌（工具循环检查点终止），返回已执行的工具次数。
    /// 空闲会话（无运行中轮次）返回错误。
    pub fn stop_session(&self, session_id: &str) -> anyhow::Result<usize> {
        self.media_delivery.stop_session(session_id);
        self.devices().end_session(session_id);
        if !crate::round_trace::is_running(session_id) {
            anyhow::bail!("该会话当前没有运行中的任务");
        }
        let stopped_peer_sessions = if let Some(session) = self
            .store
            .get_session(session_id)?
            .filter(|session| session.group_type == GroupType::Peer)
        {
            crate::peer::PeerStore::open(self.store.clone())?.stop_bound_session(&session)?
        } else {
            Vec::new()
        };
        crate::round_trace::request_cancel(session_id);
        let connection_stop =
            crate::connections::operation_ledger::ConnectionOperationLedger::open_existing(
                &self.config().data_dir,
            )
            .and_then(|ledger| {
                ledger
                    .map(|ledger| ledger.close_session(session_id))
                    .transpose()
            });
        let tools = self.orchestrator().tools.clone();
        for child in stopped_peer_sessions {
            self.devices().end_session(&child);
            self.media_delivery.stop_session(&child);
            tools.cancel_background_session(&child);
            tools.cancel_spawn_children(&child);
            self.cancel_pending_approvals(&child);
            self.mcp.close_session(&child);
        }
        tools.cancel_background_session(session_id);
        self.mcp.close_session(session_id);
        let cancelled_spawns = tools.cancel_spawn_children(session_id);
        let cancelled_approvals = self.cancel_pending_approvals(session_id);
        let n = crate::round_trace::tool_count(session_id);
        self.store.audit_tool_best_effort(
            "system",
            "session_stop",
            &serde_json::json!({ "session": session_id }),
            &format!(
                "用户请求停止（当时已执行 {n} 次工具调用，取消 {cancelled_spawns} 个子任务及 {cancelled_approvals} 条本会话待审批动作）"
            ),
            0,
        );
        connection_stop?;
        Ok(n)
    }

    /// 非中断 steering admission：运行中只暂存并落库，不获取会话运行锁，
    /// 也绝不设置取消令牌。输入由运行时在下一处安全检查点消费。
    ///
    /// 返回 `Idle` 时不写入消息；调用方应把原文交给普通 `chat`，以保持空闲
    /// 会话没有虚假的 steering/中断状态。
    pub fn admit_steering(
        &self,
        session_id: &str,
        text: &str,
        source: Option<&str>,
    ) -> anyhow::Result<crate::SteeringAdmission> {
        let text = text.trim();
        anyhow::ensure!(!text.is_empty(), "steering 文本不能为空");
        anyhow::ensure!(
            text.chars().count() <= 20_000,
            "steering 文本超过 20000 字符限制"
        );
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("会话不存在: {session_id}"))?;
        anyhow::ensure!(
            session.collaboration_id.is_none(),
            "协作成员会话不能单独 steering"
        );
        anyhow::ensure!(session.group_type != GroupType::Peer || !crate::round_trace::is_running(session_id),
            "平级根的本次用户约束已冻结；请先停止再发起新任务，或用/peer查看及裁决，不将迟到steering隐式广播给成员");

        let source = source.unwrap_or("unknown");
        let marker = format!("steer:{source}");
        let input = match crate::round_trace::admit_steering(session_id, text, || {
            self.store.add_message(
                session_id,
                MessageRole::User,
                Some(&marker),
                vec![Statement::new(SpeechTag::要求, text)],
            )?;
            Ok(())
        }) {
            Ok(input) => input,
            Err(crate::round_trace::SteeringAdmissionError::NotRunning)
            | Err(crate::round_trace::SteeringAdmissionError::Closed) => {
                return Ok(crate::SteeringAdmission::Idle);
            }
            Err(crate::round_trace::SteeringAdmissionError::QueueFull) => {
                anyhow::bail!("当前轮次 steering 已达上限，请等待安全检查点")
            }
            Err(crate::round_trace::SteeringAdmissionError::Persistence(error)) => {
                return Err(error);
            }
        };

        self.emit_session_event(
            session_id,
            "steering.accepted",
            serde_json::json!({
                "status": "steering_accepted",
                "steeringId": &input.id,
                "sequence": input.sequence,
                "receivedAt": &input.received_at,
                "source": source,
                "running": true,
            }),
        );
        self.store.audit_tool_best_effort(
            source,
            "session_steer",
            &serde_json::json!({ "session": session_id, "steeringId": &input.id, "sequence": input.sequence }),
            "已接收非中断 steering，将在安全检查点生效",
            0,
        );
        Ok(crate::SteeringAdmission::Running)
    }
    pub fn list_sessions_in_group(&self, gid: &str) -> anyhow::Result<Vec<Session>> {
        self.store.list_sessions_in_group(gid)
    }
    /// 当前交互范围（组或智能体）的会话列表
    pub fn list_sessions_in_scope(&self) -> anyhow::Result<Vec<Session>> {
        let mut sessions = self
            .store
            .list_sessions_in_group(&self.registry.active_scope())?;
        sessions.retain(|s| s.workspace.is_none());
        Ok(sessions)
    }
    pub fn delete_session(&self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.store
                .get_session(id)?
                .is_none_or(|s| s.id == id && s.collaboration_id.is_none()),
            "会话身份不符或协作成员会话不能单独删除"
        );
        self.devices().end_session(id);
        self.media_delivery.stop_session(id);
        let _ = crate::image_stash::take(id);
        crate::orchestrator::unmark_im_session(id);
        crate::round_trace::request_cancel(id);
        crate::round_trace::clear_steering(id);
        self.cancel_pending_approvals(id);
        // 会话删除连带清理审批授权与工具预算计数（生命周期 = 会话生命周期）
        self.session_grants.lock().remove(id);
        let orch = self.orchestrator();
        orch.tools.clear_tool_budget(id);
        orch.tools.close_browser_session(id)?;
        self.mcp.close_session(id);
        orch.tools.delete_session_with_background(id)?;
        crate::task_queue::clear(id);
        Ok(())
    }
    /// 会话置顶切换（列表置顶分组数据源）
    pub fn toggle_session_pin(&self, id: &str, pinned: bool) -> anyhow::Result<()> {
        self.store.toggle_session_pin(id, pinned)
    }
    /// 会话归档 / 恢复（可逆状态：归档移出主列表，恢复回原分组）
    pub fn set_session_archived(&self, id: &str, archived: bool) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.store
                .get_session(id)?
                .is_none_or(|s| s.collaboration_id.is_none()),
            "协作成员会话不能单独归档"
        );
        self.store.set_session_archived(id, archived)
    }
    /// 归档区列表（只含归档态，按归档时间倒序；预览口径与主列表一致）
    pub fn list_archived_sessions(&self) -> anyhow::Result<Vec<Session>> {
        let mut list = self.store.list_archived_sessions()?;
        for s in list.iter_mut() {
            s.last_message_preview = self.store.last_message_preview(&s.id, 80);
            s.last_active_at = Some(s.updated_at.clone());
            s.message_count = Some(self.store.message_count(&s.id));
        }
        self.attach_session_origins(&mut list);
        Ok(list)
    }
    /// 管理视角全量会话（含消息数计数；主列表口径 = 未归档）
    pub fn list_sessions_admin(&self) -> anyhow::Result<Vec<Session>> {
        let mut list = self.list_sessions()?;
        for s in list.iter_mut() {
            s.message_count = Some(self.store.message_count(&s.id));
        }
        self.attach_session_origins(&mut list);
        Ok(list)
    }
    pub fn list_sessions_admin_in_workspace(
        &self,
        workspace: &str,
    ) -> anyhow::Result<Vec<Session>> {
        let mut list = self.store.list_sessions_in_workspace(workspace)?;
        for session in &mut list {
            session.message_count = Some(self.store.message_count(&session.id));
        }
        self.attach_session_origins(&mut list);
        Ok(list)
    }
    pub fn create_session(&self, title: &str) -> anyhow::Result<Session> {
        let gid = self.registry.active_scope();
        self.create_session_for_target_in(title, &gid, None)
    }
    pub fn create_session_for_target_in(
        &self,
        title: &str,
        target: &str,
        workspace: Option<String>,
    ) -> anyhow::Result<Session> {
        self.create_bound_target_session(title, target, workspace, None)
    }
    pub(crate) fn create_bound_target_session(
        &self,
        title: &str,
        target: &str,
        workspace: Option<String>,
        collaboration_id: Option<String>,
    ) -> anyhow::Result<Session> {
        self.registry.with_group_type(target, |snapshot| {
            let workspace = if let Some(meta) = snapshot
                .as_ref()
                .filter(|meta| meta.group_type == GroupType::Peer)
            {
                // 新会话才取已配置对象/宿主根；旧会话执行从不重读侧栏或cwd补归属。
                let configured = meta
                    .workspace
                    .as_ref()
                    .map(std::path::PathBuf::from)
                    .map(|path| {
                        if path.is_absolute() {
                            path
                        } else {
                            self.config().workspace_root.join(path)
                        }
                    })
                    .unwrap_or_else(|| self.config().workspace_root.clone());
                let path = workspace.unwrap_or_else(|| configured.to_string_lossy().into_owned());
                Some(
                    crate::workspace::pinned(&path)?
                        .to_string_lossy()
                        .into_owned(),
                )
            } else {
                workspace
            };
            self.store
                .create_typed_session(title, target, workspace, collaboration_id, snapshot)
        })
    }
    pub fn list_sessions(&self) -> anyhow::Result<Vec<Session>> {
        let mut list = self.store.list_sessions()?;
        // 末条消息预览（chat-ergonomics）：会话量级 ≤200，末行微读成本可控
        for s in list.iter_mut() {
            s.last_message_preview = self.store.last_message_preview(&s.id, 80);
            s.last_active_at = Some(s.updated_at.clone());
        }
        Ok(list)
    }
    /// 会话内容检索（标题 + 最近 200 条消息）：REST / 速查共用，
    /// 范围与消息读取窗口一致（命中片段可被聊天页加载并定位）。
    pub fn search_sessions(
        &self,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<SessionSearchHit>> {
        self.store.search_sessions(query, limit)
    }
    /// 登记会话的外部来源（闸门放行时由适配器调用；审批单创建时据此打升级标）
    pub fn stamp_session_origin(&self, session_id: &str, external_id: &str, role: &str) {
        let _ = self.store.put_session_origin(session_id, external_id, role);
    }
    pub fn session_origin(&self, session_id: &str) -> Option<(String, String)> {
        self.store.get_session_origin(session_id).ok().flatten()
    }

    /// 闲置流会话归档扫描（session-management 生命周期治理）。
    /// 口径：通道会话（title 约定解析）· 未归档 · `updated_at` 距 `now` 超过
    /// `idle_days` 天 · 非所在流的活跃绑定会话（flow.active_session 豁免）。
    /// 返回 (归档数, 豁免数)。批量归档复用同一豁免口径（archive_flow_sessions）。
    pub fn archive_idle_flow_sessions(
        &self,
        idle_days: u32,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<(usize, usize)> {
        if idle_days == 0 {
            return Ok((0, 0));
        }
        let horizon = now - chrono::Duration::days(idle_days as i64);
        let horizon_iso = horizon.to_rfc3339();
        let mut targets: Vec<String> = Vec::new();
        let mut skipped = 0usize;
        for s in self.store.list_sessions()? {
            if s.archived_at.is_some() {
                continue;
            }
            let crate::session_origin::SessionOrigin::Channel {
                channel_id,
                chat_key,
                ..
            } = crate::session_origin::parse_session_origin(&s.title)
            else {
                continue;
            };
            // 活跃绑定豁免：下条消息将继续复用该会话
            if self.flow_active_session(&channel_id, &chat_key).as_deref() == Some(s.id.as_str()) {
                skipped += 1;
                continue;
            }
            if s.updated_at < horizon_iso {
                targets.push(s.id.clone());
            }
        }
        for id in &targets {
            self.set_session_archived(id, true)?;
        }
        if !targets.is_empty() {
            crate::types::broadcast_core_event(
                &self.events,
                CoreEvent {
                    kind: "session.idle_archived".into(),
                    session_id: String::new(),
                    payload: serde_json::json!({ "count": targets.len(), "idleDays": idle_days }),
                },
            );
        }
        Ok((targets.len(), skipped))
    }
    /// 按流/按通道归档旧会话（session-management 批量工具）：
    /// 圈定范围内未归档会话全部归档，各流活跃绑定会话豁免。
    /// 返回 (归档数, 豁免数)。
    pub fn archive_flow_sessions(
        &self,
        scope: crate::session_origin::ArchiveScope,
    ) -> anyhow::Result<(usize, usize)> {
        let mut targets: Vec<String> = Vec::new();
        let mut skipped = 0usize;
        for s in self.store.list_sessions()? {
            if s.archived_at.is_some() {
                continue;
            }
            let origin = crate::session_origin::parse_session_origin(&s.title);
            if !scope.matches(&origin) {
                continue;
            }
            if let crate::session_origin::SessionOrigin::Channel {
                channel_id,
                chat_key,
                ..
            } = &origin
            {
                if self.flow_active_session(channel_id, chat_key).as_deref() == Some(s.id.as_str())
                {
                    skipped += 1;
                    continue;
                }
            }
            targets.push(s.id.clone());
        }
        for id in &targets {
            self.set_session_archived(id, true)?;
        }
        Ok((targets.len(), skipped))
    }
}
