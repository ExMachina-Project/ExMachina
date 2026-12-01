//! 持久化 —— 基于纯 Rust 文档存储（FsDb）。
//!
//! 与 docs/04 §6 的对应关系（原 SQLite 表 → 文档集合）：
//!   sessions              → `sessions/{id}.json`
//!   messages              → `messages/{sessionId}.jsonl`（追加日志）
//!   task_graphs+task_nodes → `graphs/{sessionId}.json`（图与节点同文档）+ `graph_history/{sessionId}.jsonl`
//!   sync_reports          → `sync_reports/{reportId}.json` + scoped execution indexes
//!   evidence              → `evidence/{sessionId}.jsonl`
//!   tool_audit            → `tool_audit/{agentId}.jsonl`（超长自动裁剪）
//!   events                → `events/{sessionId}.jsonl`
//!   turn_snapshots        → `turn_snapshots/{sessionId}:{turn}.json`（undo/分支基座）
//!   identities            → `identities/{channel}:{externalId}.json`（通道用户配对）
//!   event_triggers        → `event_triggers/{id}.json`（文件监听 / webhook 事件源）
//!
//! 之所以是文档而非 SQL：构建环境无任何 C 编译器（见 docs/架构与设计.md）。
//! 存储层位于 repository 接口之后，替换回 SQLite/redb 不影响上层。

use crate::collaboration::{CollaborationRecord, CollaborationTurn};
use crate::fsdb::FsDb;
use crate::types::*;
use anyhow::Result;
use parking_lot::Mutex;
use std::path::Path;

fn scoped_sync_report_key(session_id: &str, execution_id: &str, node_id: &str) -> String {
    format!("{session_id}:{execution_id}:{node_id}")
}

fn project_memory_partition(group: &str, workspace: &str) -> String {
    let hash = group
        .bytes()
        .chain([0])
        .chain(workspace.bytes())
        .fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
    format!("project-{hash:016x}")
}

pub struct Store {
    db: FsDb,
    /// 三账为读-改-写热点（并发节点同时回流），此锁保证不丢更新
    ledger_lock: Mutex<()>,
    action_lock: Mutex<()>,
}

const MAX_AUDIT_LINES: usize = 2000;
pub(crate) const MAX_TERMINAL_LOG_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn redact_chat_message(mut message: ChatMessage) -> ChatMessage {
    if message.role == MessageRole::User {
        return message;
    }
    for statement in &mut message.statements {
        statement.text = crate::tools::redact_str(&statement.text);
    }
    message.thinking = message.thinking.map(|text| crate::tools::redact_str(&text));
    message.last_message_preview = message
        .last_message_preview
        .map(|text| crate::tools::redact_str(&text));
    for call in &mut message.tool_calls {
        call.args = crate::tools::redact_json(&call.args);
        call.summary = crate::tools::redact_str(&call.summary);
    }
    for step in &mut message.steps {
        if let crate::round_trace::TraceStep::Thinking { text } = step {
            *text = crate::tools::redact_str(text);
        }
    }
    message
}

/// Persisted metadata for a supervised terminal process. PIDs and control
/// handles are deliberately excluded: they are never valid across restarts.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TerminalJobRecord {
    pub id: String,
    pub session_id: String,
    pub workspace: String,
    pub command: String,
    pub started_at_ms: u64,
    pub deadline_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    /// running | exited | cancelled | timedOut | failed | interrupted
    pub status: String,
    pub exit_code: Option<i32>,
    pub output_bytes: usize,
    pub log_bytes: usize,
    /// 新日志的下一个块序号；旧记录为已保留的块数。
    pub output_chunks: u64,
    pub output_truncated: bool,
    /// 新日志的末尾游标；None 表示旧版前缀日志，旧截断量不可推算。
    #[serde(default)]
    pub output_end_byte: Option<u64>,
    #[serde(default)]
    pub output_preview: String,
    pub error: Option<String>,
    /// prepared | started | completed | interrupted | unknown
    #[serde(default = "default_terminal_action_phase")]
    pub action_phase: String,
    /// The instant at which the runner crossed the external-action boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_finished_at_ms: Option<u64>,
    /// none | possible | unknown (runner exit never proves the user's external postcondition)
    #[serde(default = "default_terminal_effect_state")]
    pub effect_state: String,
    /// A persisted execution receipt.  Missing means that the action result
    /// was not durably observed before interruption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_recorded_at_ms: Option<u64>,
    /// User-facing next step for an unknown external effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_action: Option<String>,
}

fn default_terminal_action_phase() -> String {
    "unknown".into()
}

fn default_terminal_effect_state() -> String {
    "unknown".into()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TerminalJobOutputChunk {
    pub sequence: u64,
    pub stream: String,
    pub text: String,
    /// 脱敏后 UTF-8 输出的起始字节。旧日志没有独立偏移。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_byte: Option<u64>,
}

/// A durable delegation relation. Process handles never survive a store reopen.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnExecutionRecord {
    pub spawn_id: String,
    /// Trusted queue reservation, bound before the executor can start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_task_id: Option<String>,
    pub parent_session_id: String,
    pub parent_execution_id: Option<String>,
    pub child_session_id: String,
    pub agent_id: String,
    pub task_preview: String,
    pub background: bool,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// running | done | in_progress | blocked | awaiting_decision | failed | timeout | cancelled | interrupted
    pub status: String,
    /// Explicit task outcome; absent for running and legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_reason: Option<crate::types::CompletionReason>,
    pub result: Option<String>,
    pub error: Option<String>,
}

impl SpawnExecutionRecord {
    pub fn effective_completion_reason(&self) -> Option<crate::types::CompletionReason> {
        self.completion_reason.or(match self.status.as_str() {
            "done" => Some(crate::types::CompletionReason::Completed),
            "in_progress" => Some(crate::types::CompletionReason::InProgress),
            "blocked" => Some(crate::types::CompletionReason::Blocked),
            "awaiting_decision" => Some(crate::types::CompletionReason::AwaitingDecision),
            "cancelled" => Some(crate::types::CompletionReason::Cancelled),
            "timeout" => Some(crate::types::CompletionReason::TimedOut),
            "failed" => Some(crate::types::CompletionReason::Failed),
            // Interrupted work has an unknown result and must not appear completed.
            "interrupted" => Some(crate::types::CompletionReason::InProgress),
            _ => None,
        })
    }
}

impl Store {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Ok(Store {
            db: FsDb::open(root)?,
            ledger_lock: Mutex::new(()),
            action_lock: Mutex::new(()),
        })
    }

    pub fn root(&self) -> String {
        self.db.root().display().to_string()
    }

    pub(crate) fn insert_tool_action(
        &self,
        record: &crate::execution_actions::ToolActionRecord,
    ) -> Result<()> {
        let _lock = self.action_lock.lock();
        crate::execution_actions::write(&self.db, record, true)
    }

    pub(crate) fn update_tool_action(
        &self,
        record: &crate::execution_actions::ToolActionRecord,
    ) -> Result<()> {
        let _lock = self.action_lock.lock();
        crate::execution_actions::write(&self.db, record, false)
    }

    pub fn list_tool_actions(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::execution_actions::ToolActionRecord>> {
        let _lock = self.action_lock.lock();
        crate::execution_actions::read(&self.db, session_id)
    }

    pub(crate) fn recover_tool_actions(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::execution_actions::ToolActionRecord>> {
        let _lock = self.action_lock.lock();
        crate::execution_actions::recover(&self.db, session_id)
    }

    // ---------------- 会话 / 三账 ----------------

    pub fn create_session(&self, title: &str, group_id: &str) -> Result<Session> {
        self.create_session_in(title, group_id, None)
    }

    pub fn create_session_in(
        &self,
        title: &str,
        group_id: &str,
        workspace: Option<String>,
    ) -> Result<Session> {
        self.create_bound_session(title, group_id, workspace, None)
    }

    pub(crate) fn create_bound_session(
        &self,
        title: &str,
        group_id: &str,
        workspace: Option<String>,
        collaboration_id: Option<String>,
    ) -> Result<Session> {
        let id = new_id();
        let now = now_iso();
        let memory_partition = if collaboration_id.is_some() {
            Some(format!("collaboration-{id}"))
        } else {
            workspace
                .as_deref()
                .map(|workspace| project_memory_partition(group_id, workspace))
        };
        let s = Session {
            id,
            title: title.to_string(),
            status: "active".into(),
            origin: None,
            origin_label: None,
            group_id: if group_id.trim().is_empty() {
                "exmachina".into()
            } else {
                group_id.to_string()
            },
            memory_partition,
            workspace,
            collaboration_id,
            rolling_summary: None,
            summary_upto: None,
            summary_cursor: None,
            parent_session: None,
            parent_upto: None,
            last_message_preview: None,
            last_active_at: None,
            pinned: false,
            archived_at: None,
            message_count: None,
            ledger: SessionLedger::default(),
            created_at: now.clone(),
            updated_at: now,
        };
        self.db.put("sessions", &s.id, &s)?;
        Ok(s)
    }

    /// 子会话（派发运行台账）：归属父会话的组，标注 parent_session。
    /// 每个节点派发建一个——子个体的过程流与最终消息落在这里，主会话只留派发/回流标记。
    pub fn create_child_session(&self, parent_id: &str, title: &str) -> Result<Session> {
        self.create_child_session_in(parent_id, title, None)
    }

    /// Delegations freeze the approved effective workspace even for a legacy parent.
    pub(crate) fn create_child_session_in(
        &self,
        parent_id: &str,
        title: &str,
        workspace: Option<String>,
    ) -> Result<Session> {
        let parent = match self.get_session(parent_id)? {
            Some(s) => s,
            None => anyhow::bail!("会话不存在: {parent_id}"),
        };
        let now = now_iso();
        let child = Session {
            id: new_id(),
            title: title.to_string(),
            status: "active".into(),
            origin: None,
            origin_label: None,
            group_id: parent.group_id.clone(),
            workspace: workspace.or_else(|| parent.workspace.clone()),
            collaboration_id: parent.collaboration_id.clone(),
            memory_partition: parent.memory_partition.clone(),
            rolling_summary: None,
            summary_upto: None,
            summary_cursor: None,
            parent_session: Some(parent.id.clone()),
            parent_upto: None,
            last_message_preview: None,
            last_active_at: None,
            pinned: false,
            archived_at: None,
            message_count: None,
            ledger: SessionLedger::default(),
            created_at: now.clone(),
            updated_at: now,
        };
        // 证据会话独立不代表重新启用父任务已禁用的来源。先持久化快照，
        // 保存失败时不发布可执行子会话；父会话之后的更改不回写旧子执行。
        self.set_disabled_context_sources(&child.id, &self.disabled_context_sources(parent_id))?;
        self.db.put("sessions", &child.id, &child)?;
        Ok(child)
    }

    /// 会话置顶切换（会话列表置顶分组数据源）。
    /// 持 ledger_lock：与 update_ledger/mutate_ledger 等同族读改写互斥——
    /// 并发时 pin 的整会话写回会把三账/消息数改动静默覆盖（审计竞态 P1-5 场景B）。
    pub fn toggle_session_pin(&self, id: &str, pinned: bool) -> Result<()> {
        let _guard = self.ledger_lock.lock();
        match self.get_session(id)? {
            Some(mut s) => {
                s.pinned = pinned;
                self.db.put("sessions", &s.id, &s)?;
                Ok(())
            }
            None => Err(anyhow::anyhow!("会话不存在: {id}")),
        }
    }

    /// 会话归档 / 恢复（archived_at = Some(时间) 即归档态；None 即恢复）。
    /// 归档是可逆状态：不删消息，只把会话移出主列表与聊天左栏。
    pub fn set_session_archived(&self, id: &str, archived: bool) -> Result<()> {
        match self.get_session(id)? {
            Some(mut s) => {
                // 同状态幂等（批量端点重试安全，长程迭代 4.3）：重复归档/重复恢复
                // 不刷新 archived_at——归档区按归档时间倒序，重试不应把旧条目顶到顶部
                if s.archived_at.is_some() == archived {
                    return Ok(());
                }
                s.archived_at = if archived { Some(now_iso()) } else { None };
                self.db.put("sessions", &s.id, &s)?;
                Ok(())
            }
            None => Err(anyhow::anyhow!("会话不存在: {id}")),
        }
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        self.db.get("sessions", id)
    }

    pub(crate) fn put_collaboration(&self, room: &CollaborationRecord) -> Result<()> {
        self.db.put("collaborations", &room.room.id, room)
    }

    pub(crate) fn get_collaboration(&self, id: &str) -> Result<Option<CollaborationRecord>> {
        self.db.get("collaborations", id)
    }

    pub(crate) fn list_collaborations(&self) -> Result<Vec<CollaborationRecord>> {
        self.db.list("collaborations")
    }

    pub(crate) fn put_collaboration_turn(
        &self,
        room: &str,
        turn: &CollaborationTurn,
    ) -> Result<()> {
        self.db
            .put(&format!("collaboration_turns/{room}"), &turn.id, turn)
    }

    pub(crate) fn get_collaboration_turn(&self, room: &str, id: &str) -> Result<CollaborationTurn> {
        self.db
            .get(&format!("collaboration_turns/{room}"), id)?
            .ok_or_else(|| anyhow::anyhow!("协作轮次记录不存在"))
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        let all: Vec<Session> = self.db.list("sessions")?;
        // 主列表不含归档态（归档区走 list_archived_sessions 专用视图）
        let mut list: Vec<Session> = all
            .into_iter()
            .filter(|s| s.archived_at.is_none() && s.collaboration_id.is_none())
            .collect();
        // 置顶优先，组内按活跃时间倒序（列表结构 = 置顶分组 + 时间分组）
        list.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        list.truncate(200);
        Ok(list)
    }

    /// Apply the list cap after project filtering so one project's active sessions cannot
    /// disappear behind more recently updated sessions from another project.
    pub fn list_sessions_in_workspace(&self, workspace: &str) -> Result<Vec<Session>> {
        let all: Vec<Session> = self.db.list("sessions")?;
        let mut list: Vec<Session> = all
            .into_iter()
            .filter(|session| {
                session.archived_at.is_none()
                    && session.collaboration_id.is_none()
                    && session.workspace.as_deref() == Some(workspace)
            })
            .collect();
        list.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        list.truncate(200);
        Ok(list)
    }

    /// 归档区视图：只含归档态，按归档时间倒序（最近归档在前）
    pub fn list_archived_sessions(&self) -> Result<Vec<Session>> {
        let all: Vec<Session> = self.db.list("sessions")?;
        let mut list: Vec<Session> = all
            .into_iter()
            .filter(|s| s.archived_at.is_some() && s.collaboration_id.is_none())
            .collect();
        list.sort_by(|a, b| b.archived_at.cmp(&a.archived_at));
        Ok(list)
    }

    /// 会话消息条数（JSONL 非空行计数；无文件 = 0）。与管理页「消息数」列同口径。
    pub fn message_count(&self, session_id: &str) -> usize {
        let path = self
            .db
            .root()
            .join("messages")
            .join(format!("{session_id}.jsonl"));
        std::fs::read_to_string(path)
            .map(|c| c.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0)
    }

    /// 会话最后一条消息的纯文本预览（末行 JSONL 直接取，避免整文件反序列化）
    pub fn last_message_preview(&self, session_id: &str, max_chars: usize) -> Option<String> {
        let path = self
            .db
            .root()
            .join("messages")
            .join(format!("{session_id}.jsonl"));
        let content = std::fs::read_to_string(path).ok()?;
        let last_line = content.lines().rev().find(|l| !l.trim().is_empty())?;
        let v: serde_json::Value = serde_json::from_str(last_line).ok()?;
        let text = v
            .get("statements")
            .and_then(|s| s.as_array())
            .and_then(|a| a.first())
            .and_then(|s| s.get("text"))
            .and_then(|t| t.as_str())?
            .trim()
            .to_string();
        Some(text.chars().take(max_chars).collect())
    }

    pub fn update_ledger(&self, session_id: &str, ledger: &SessionLedger) -> Result<()> {
        let _guard = self.ledger_lock.lock();
        let mut session = match self.get_session(session_id)? {
            Some(s) => s,
            None => anyhow::bail!("会话不存在: {session_id}"),
        };
        session.ledger = ledger.clone();
        session.updated_at = now_iso();
        self.db.put("sessions", session_id, &session)
    }

    /// 原子读-改-写三账（并发回流安全：不会互相覆盖）
    pub fn mutate_ledger<F>(&self, session_id: &str, f: F) -> Result<SessionLedger>
    where
        F: FnOnce(&mut SessionLedger),
    {
        let _guard = self.ledger_lock.lock();
        let mut session = match self.get_session(session_id)? {
            Some(s) => s,
            None => anyhow::bail!("会话不存在: {session_id}"),
        };
        f(&mut session.ledger);
        session.updated_at = now_iso();
        let ledger = session.ledger.clone();
        self.db.put("sessions", session_id, &session)?;
        Ok(ledger)
    }

    pub fn ledger_of(&self, session_id: &str) -> Result<SessionLedger> {
        Ok(self
            .get_session(session_id)?
            .map(|s| s.ledger)
            .unwrap_or_default())
    }

    /// 设置会话的记忆分区（None = 与同组共享；Some = 平台独立记忆命名空间）。
    /// 通道每次执行前按最新通道配置同步，启停隔离即时生效。
    pub fn set_session_memory_partition(
        &self,
        session_id: &str,
        partition: Option<&str>,
    ) -> Result<()> {
        let _guard = self.ledger_lock.lock();
        let mut session = match self.get_session(session_id)? {
            Some(s) => s,
            None => anyhow::bail!("会话不存在: {session_id}"),
        };
        let next = partition
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if session.memory_partition == next {
            return Ok(());
        }
        session.memory_partition = next;
        session.updated_at = now_iso();
        self.db.put("sessions", session_id, &session)
    }

    /// 更新会话滚动摘要（上下文压缩，docs/架构与设计.md）
    /// 更新会话标题（重命名）
    pub fn update_session_title(&self, session_id: &str, title: &str) -> Result<()> {
        let _guard = self.ledger_lock.lock();
        let mut session = match self.get_session(session_id)? {
            Some(s) => s,
            None => anyhow::bail!("会话不存在: {session_id}"),
        };
        session.title = title.trim().to_string();
        session.updated_at = now_iso();
        self.db.put("sessions", session_id, &session)
    }

    // ---------------- 上下文来源治理（capability-parity 6.3） ----------------

    /// 会话级上下文来源禁用清单（jsonl 追加：{"disabled": ["file:AGENTS.md", ...]}，
    /// 末行生效）。来源键 = "file:<name>" / "memory" / "retrieval" / "skills"。
    pub fn disabled_context_sources(&self, session_id: &str) -> Vec<String> {
        self.db
            .read_lines::<serde_json::Value>("context_disabled", session_id, 0)
            .unwrap_or_default()
            .into_iter()
            .last()
            .and_then(|v| {
                v.get("disabled").and_then(|d| d.as_array()).map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    /// 更新禁用清单（全量覆盖语义：传空数组 = 全部启用）。
    pub fn set_disabled_context_sources(
        &self,
        session_id: &str,
        disabled: &[String],
    ) -> Result<()> {
        let value = serde_json::json!({ "disabled": disabled, "at": now_iso() });
        self.db.append_line("context_disabled", session_id, &value)
    }

    // ---------------- 学习候选账本（capability-parity 6.4） ----------------

    /// 全量候选（追加账本按 id 去重取最新——update 是补写终态行）。
    pub fn list_learning_candidates(&self) -> Vec<crate::learning_candidates::LearningCandidate> {
        let mut by_id: std::collections::BTreeMap<
            String,
            crate::learning_candidates::LearningCandidate,
        > = std::collections::BTreeMap::new();
        for row in self
            .db
            .list_all_lines("learning_candidates")
            .unwrap_or_default()
        {
            if let Ok(cand) =
                serde_json::from_value::<crate::learning_candidates::LearningCandidate>(row)
            {
                by_id.insert(cand.id.clone(), cand);
            }
        }
        let mut list: Vec<_> = by_id.into_values().collect();
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        list
    }

    /// 追加候选行。
    pub fn append_learning_candidate(
        &self,
        candidate: &crate::learning_candidates::LearningCandidate,
    ) -> Result<()> {
        self.db.append_line("learning_candidates", "all", candidate)
    }

    /// 裁决落账（补写终态行；读取侧按 id 去重取最新）。
    pub fn update_learning_candidate(
        &self,
        candidate: &crate::learning_candidates::LearningCandidate,
    ) -> Result<()> {
        self.db.append_line("learning_candidates", "all", candidate)
    }

    /// 会话归属组迁移（组改 id 的引用清扫，group-id-migration）：只改 group_id，
    /// 不动标题/时间戳/账目——组维度的列表与过滤随新 id 即时生效。
    pub fn update_session_group(&self, session_id: &str, group_id: &str) -> Result<()> {
        let _guard = self.ledger_lock.lock();
        let mut session = match self.get_session(session_id)? {
            Some(s) => s,
            None => anyhow::bail!("会话不存在: {session_id}"),
        };
        session.group_id = group_id.to_string();
        self.db.put("sessions", session_id, &session)
    }

    /// 直接设置会话活跃时间（测试与数据修正用；不动消息与账目）。
    /// 闲置归档判定读 updated_at，此入口让测试能把会话拨回任意时点。
    pub fn set_session_active_at(&self, session_id: &str, iso: &str) -> Result<()> {
        let _guard = self.ledger_lock.lock();
        let mut session = match self.get_session(session_id)? {
            Some(s) => s,
            None => anyhow::bail!("会话不存在: {session_id}"),
        };
        session.updated_at = iso.to_string();
        self.db.put("sessions", session_id, &session)
    }

    /// 更新会话滚动摘要（上下文压缩，docs/架构与设计.md）
    pub fn update_compaction(&self, session_id: &str, summary: &str, upto: usize) -> Result<()> {
        self.update_compaction_cursor(session_id, summary, upto, None)
    }

    /// 持久化摘要及其最后覆盖的消息 ID；`summary_upto` 保留为兼容计数。
    pub fn update_compaction_cursor(
        &self,
        session_id: &str,
        summary: &str,
        upto: usize,
        cursor: Option<&str>,
    ) -> Result<()> {
        let _guard = self.ledger_lock.lock();
        let mut session = match self.get_session(session_id)? {
            Some(s) => s,
            None => anyhow::bail!("会话不存在: {session_id}"),
        };
        session.rolling_summary = if summary.trim().is_empty() {
            None
        } else {
            Some(summary.to_string())
        };
        session.summary_upto = Some(upto);
        session.summary_cursor = cursor.map(str::to_string);
        session.updated_at = now_iso();
        self.db.put("sessions", session_id, &session)
    }

    // ---------------- 消息 ----------------

    pub fn add_message(
        &self,
        session_id: &str,
        role: MessageRole,
        agent_id: Option<&str>,
        statements: Vec<Statement>,
    ) -> Result<ChatMessage> {
        self.add_message_with_turn(session_id, role, agent_id, statements, None)
    }

    /// 带轮次号的消息落盘（工具卡回滚按钮的 undo 目标；轮次收束前用户/系统消息也可标注）
    pub fn add_message_with_turn(
        &self,
        session_id: &str,
        role: MessageRole,
        agent_id: Option<&str>,
        mut statements: Vec<Statement>,
        turn: Option<usize>,
    ) -> Result<ChatMessage> {
        if role != MessageRole::User {
            for statement in &mut statements {
                statement.text = crate::tools::redact_str(&statement.text);
            }
        }
        let msg = ChatMessage {
            id: new_id(),
            session_id: session_id.to_string(),
            role,
            agent_id: agent_id.map(|s| s.to_string()),
            statements,
            created_at: now_iso(),
            turn,
            token_usage: None,
            thinking: None,
            tool_calls: Vec::new(),
            steps: Vec::new(),
            attachments: Vec::new(),
            last_message_preview: None,
            last_active_at: None,
        };
        self.db.append_line("messages", session_id, &msg)?;
        Ok(msg)
    }

    /// 带过程数据的消息落盘（思维链 + 工具轨迹 + 有序步骤；过程收起栏的数据来源）
    // 过程数据的各轨字段逐项透传，与 fsdb/sqlite 两实现签名保持一致
    #[allow(clippy::too_many_arguments)]
    pub fn add_message_full(
        &self,
        session_id: &str,
        role: MessageRole,
        agent_id: Option<&str>,
        mut statements: Vec<Statement>,
        thinking: Option<String>,
        tool_calls: Vec<crate::round_trace::ToolCallRecord>,
        steps: Vec<crate::round_trace::TraceStep>,
    ) -> Result<ChatMessage> {
        // 轮次标注：收束消息落库时快照尚未记录，本轮号 = 最新快照 + 1（与 record_turn_snapshot 同口径）
        let turn = self
            .latest_turn_snapshot(session_id)
            .ok()
            .flatten()
            .map(|s| s.turn + 1)
            .or(Some(1));
        if role != MessageRole::User {
            for statement in &mut statements {
                statement.text = crate::tools::redact_str(&statement.text);
            }
        }
        let mut msg = self.add_message_with_turn(session_id, role, agent_id, statements, turn)?;
        msg.thinking = thinking
            .filter(|s| !s.trim().is_empty())
            .map(|s| crate::tools::redact_str(&s));
        msg.tool_calls = tool_calls
            .into_iter()
            .map(|mut call| {
                call.args = crate::tools::redact_json(&call.args);
                call.summary = crate::tools::redact_str(&call.summary);
                call
            })
            .collect();
        msg.steps = steps;
        // 消息是 jsonl 追加日志:add_message 已追加无过程数据的行,这里按 id 原位替换。
        // (此前用 put 写独立文档,read_lines 只读 jsonl——思维链/工具轨迹刷新后即失)
        let mut all: Vec<ChatMessage> = self.db.read_lines("messages", session_id, 0)?;
        if let Some(slot) = all.iter_mut().find(|m| m.id == msg.id) {
            *slot = msg.clone();
        }
        self.db.rewrite_lines("messages", session_id, &all)?;
        Ok(msg)
    }

    pub fn list_messages(&self, session_id: &str, limit: usize) -> Result<Vec<ChatMessage>> {
        self.db
            .read_lines::<ChatMessage>("messages", session_id, limit)
            .map(|messages| messages.into_iter().map(redact_chat_message).collect())
    }

    /// 按消息 id 回填入站附件（im-inbound-attach）：落库与暂存取走之间无原子性，
    /// 回填失败静默降级（占位文本仍在，只是缩略图缺失）——不阻塞消息主链。
    pub fn attach_inbound(
        &self,
        session_id: &str,
        message_id: &str,
        items: Vec<crate::types::InboundAttachment>,
    ) {
        if items.is_empty() {
            return;
        }
        let ok = (|| -> Result<bool> {
            let mut all: Vec<ChatMessage> = self.db.read_lines("messages", session_id, 0)?;
            let mut hit = false;
            if let Some(slot) = all.iter_mut().find(|m| m.id == message_id) {
                slot.attachments.extend(items);
                hit = true;
            }
            if !hit {
                return Ok(false);
            }
            self.db.rewrite_lines("messages", session_id, &all)?;
            Ok(true)
        })()
        .unwrap_or(false);
        if !ok {
            eprintln!("[store] 入站附件回填失败（消息 {message_id}）");
        }
    }

    // ---------------- 会话内容检索（session-search） ----------------

    /// 检索未归档会话：标题 + 最近 200 条消息正文，大小写不敏感子串匹配。
    /// 标题命中优先，同组按活跃时间倒序；每会话最多 2 条片段，`limit` 为结果会话上限。
    /// 只读、无索引：扫描上界与消息读取窗口一致（≤200 会话 × 最近 200 条），
    /// 保证命中片段一定能被 `GET /sessions/:id/messages` 的窗口加载到。
    pub fn search_sessions(&self, query: &str, limit: usize) -> Result<Vec<SessionSearchHit>> {
        self.search_sessions_in(query, limit, None)
    }

    pub fn search_sessions_in(
        &self,
        query: &str,
        limit: usize,
        workspace: Option<&str>,
    ) -> Result<Vec<SessionSearchHit>> {
        self.search_sessions_scoped(query, limit, workspace, None)
    }

    pub fn search_sessions_scoped(
        &self,
        query: &str,
        limit: usize,
        workspace: Option<&str>,
        target: Option<&str>,
    ) -> Result<Vec<SessionSearchHit>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let q_lower = q.to_lowercase();
        let limit = limit.max(1);
        let mut sessions = if let Some(root) = workspace {
            self.list_sessions_in_workspace(root)?
        } else {
            self.list_sessions()?
                .into_iter()
                .filter(|s| s.workspace.is_none())
                .collect()
        };
        if let Some(target) = target { sessions.retain(|session| session.group_id == target); }
        sessions.truncate(200);
        let mut hits: Vec<SessionSearchHit> = Vec::new();
        for s in sessions {
            // 读取失败按无命中处理：单会话损坏不应拖垮全量检索
            let msgs = self.list_messages(&s.id, 200).unwrap_or_default();
            let title_match = s.title.to_lowercase().contains(&q_lower);
            let matched: Vec<&ChatMessage> = msgs
                .iter()
                .filter(|m| {
                    let text = message_text(m);
                    !text.is_empty() && text.to_lowercase().contains(&q_lower)
                })
                .collect();
            if !title_match && matched.is_empty() {
                continue;
            }
            let last_active_at = msgs
                .last()
                .map(|m| m.created_at.clone())
                .unwrap_or_else(|| s.updated_at.clone());
            let snippets = matched
                .iter()
                .take(2)
                .map(|m| {
                    let body = message_text(m);
                    MessageSnippet {
                        message_id: m.id.clone(),
                        role: m.role,
                        text: snippet_around(&body, &q_lower, 80),
                        created_at: m.created_at.clone(),
                        agent_id: m.agent_id.clone(),
                    }
                })
                .collect();
            hits.push(SessionSearchHit {
                session_id: s.id.clone(),
                title: s.title.clone(),
                title_match,
                message_matches: matched.len(),
                snippets,
                last_active_at,
            });
        }
        hits.sort_by(|a, b| {
            b.title_match
                .cmp(&a.title_match)
                .then_with(|| b.last_active_at.cmp(&a.last_active_at))
        });
        hits.truncate(limit);
        Ok(hits)
    }

    // ---------------- 消息历史管控（undo / 编辑重发 / fork 基座） ----------------

    /// 截断活跃消息流：保留前 keep 条，被截断部分**先归档**（归档可查，spec 硬性要求）
    pub fn truncate_messages(&self, session_id: &str, keep: usize) -> Result<usize> {
        let mut all: Vec<ChatMessage> = self.db.read_lines("messages", session_id, 0)?;
        if keep >= all.len() {
            return Ok(0);
        }
        let archived: Vec<ChatMessage> = all.split_off(keep);
        let n = archived.len();
        for m in archived {
            self.db.append_line("message_archive", session_id, &m)?;
        }
        self.db.rewrite_lines("messages", session_id, &all)?;
        Ok(n)
    }

    /// 被截断内容的归档视图（undo / 编辑重发的可查留痕）
    pub fn list_archived_messages(&self, session_id: &str) -> Result<Vec<ChatMessage>> {
        self.db.read_lines("message_archive", session_id, 0)
    }

    /// 复制会话历史前缀（fork 用）：把 src 的前 keep 条消息复制为 dst 的活跃历史
    pub fn copy_messages_prefix(
        &self,
        src_session: &str,
        dst_session: &str,
        keep: usize,
    ) -> Result<usize> {
        let all: Vec<ChatMessage> = self.db.read_lines("messages", src_session, 0)?;
        let prefix: Vec<ChatMessage> = all.into_iter().take(keep).collect();
        let n = prefix.len();
        self.db.rewrite_lines("messages", dst_session, &prefix)?;
        Ok(n)
    }

    /// 登记本轮写类工具产生的检查点引用（`date/rel`，轮次快照联动回滚用）
    pub fn record_checkpoint_ref(&self, session_id: &str, date: &str, rel: &str) -> Result<()> {
        self.db.append_line(
            "turn_checkpoints",
            session_id,
            &serde_json::json!({ "ref": format!("{date}/{rel}"), "at": now_iso() }),
        )
    }

    /// 取走本轮检查点引用（读出即清空；轮次收束时并入快照）
    pub fn drain_checkpoint_refs(&self, session_id: &str) -> Result<Vec<String>> {
        let items: Vec<serde_json::Value> =
            self.db.read_lines("turn_checkpoints", session_id, 0)?;
        if !items.is_empty() {
            self.db
                .rewrite_lines::<serde_json::Value>("turn_checkpoints", session_id, &[])?;
        }
        Ok(items
            .into_iter()
            .filter_map(|v| v.get("ref").and_then(|r| r.as_str()).map(|s| s.to_string()))
            .collect())
    }

    /// 直接落一份会话文档（fork 的派生会话：完整元数据由调用方构造）
    pub fn insert_session(&self, session: &Session) -> Result<()> {
        self.db.put("sessions", &session.id, session)
    }

    // ---------------- 任务图 ----------------

    pub fn save_graph(&self, graph: &TaskGraph) -> Result<()> {
        self.db.put("graphs", &graph.session_id, graph)?;
        // 历史留痕（幂等：以图 id 去重）
        let history: Vec<TaskGraph> = self.db.read_lines("graph_history", &graph.session_id, 0)?;
        if !history.iter().any(|g| g.id == graph.id) {
            self.db
                .append_line("graph_history", &graph.session_id, graph)?;
        }
        Ok(())
    }

    pub fn latest_graph(&self, session_id: &str) -> Result<Option<TaskGraph>> {
        self.db.get("graphs", session_id)
    }

    // ---------------- 回流与证据 ----------------

    pub fn add_sync_report(&self, report: &SyncReport) -> Result<String> {
        let id = new_id();
        let mut value = serde_json::to_value(report)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("id".into(), serde_json::json!(id));
            obj.insert("createdAt".into(), serde_json::json!(now_iso()));
        }
        self.db.put("sync_reports", &id, &value)?;
        self.db.put(
            "sync_reports_by_node",
            &report.task_node_id,
            &serde_json::json!(id),
        )?;
        Ok(id)
    }

    /// Store a report under the exact session/execution/node tuple.  The
    /// execution id is deliberately persisted in both the document and the
    /// index; callers must never infer it from a short node id.
    pub fn add_sync_report_scoped(
        &self,
        session_id: &str,
        execution_id: &str,
        report: &SyncReport,
    ) -> Result<String> {
        let id = new_id();
        let mut value = serde_json::to_value(report)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("id".into(), serde_json::json!(id));
            obj.insert("createdAt".into(), serde_json::json!(now_iso()));
            obj.insert("sessionId".into(), serde_json::json!(session_id));
            obj.insert("executionId".into(), serde_json::json!(execution_id));
        }
        self.db.put("sync_reports", &id, &value)?;
        self.db.put(
            "sync_reports_by_scope",
            &scoped_sync_report_key(session_id, execution_id, &report.task_node_id),
            &serde_json::json!(id),
        )?;
        Ok(id)
    }

    /// 节点最新回流（断点续跑回填用）
    pub fn sync_report_of_node(&self, node_id: &str) -> Result<Option<SyncReport>> {
        let v = self.report_for_node(node_id)?;
        Ok(v.and_then(|v| serde_json::from_value(v).ok()))
    }

    pub fn report_for_node(&self, node_id: &str) -> Result<Option<serde_json::Value>> {
        let id: Option<serde_json::Value> = self.db.get("sync_reports_by_node", node_id)?;
        match id.and_then(|v| v.as_str().map(|s| s.to_string())) {
            Some(rid) => self.db.get("sync_reports", &rid),
            None => Ok(None),
        }
    }

    /// Read only a report whose persisted metadata exactly matches all three
    /// ownership dimensions.  Missing legacy metadata is not upgraded by
    /// guesswork and therefore returns no scoped result.
    pub fn report_for_node_scoped(
        &self,
        session_id: &str,
        execution_id: &str,
        node_id: &str,
    ) -> Result<Option<serde_json::Value>> {
        let key = scoped_sync_report_key(session_id, execution_id, node_id);
        let id: Option<serde_json::Value> = self.db.get("sync_reports_by_scope", &key)?;
        let Some(rid) = id.and_then(|v| v.as_str().map(str::to_owned)) else {
            return Ok(None);
        };
        let Some(value): Option<serde_json::Value> = self.db.get("sync_reports", &rid)? else {
            return Ok(None);
        };
        let matches = value.get("sessionId").and_then(|v| v.as_str()) == Some(session_id)
            && value.get("executionId").and_then(|v| v.as_str()) == Some(execution_id)
            && value.get("taskNodeId").and_then(|v| v.as_str()) == Some(node_id);
        Ok(matches.then_some(value))
    }

    pub fn sync_report_of_node_scoped(
        &self,
        session_id: &str,
        execution_id: &str,
        node_id: &str,
    ) -> Result<Option<SyncReport>> {
        Ok(self
            .report_for_node_scoped(session_id, execution_id, node_id)?
            .and_then(|value| serde_json::from_value(value).ok()))
    }

    pub fn add_evidence(
        &self,
        session_id: &str,
        items: &[EvidenceItem],
        sync_report_id: Option<&str>,
    ) -> Result<()> {
        for e in items {
            let mut value = serde_json::to_value(e)?;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("id".into(), serde_json::json!(new_id()));
                obj.insert("sessionId".into(), serde_json::json!(session_id));
                obj.insert("syncReportId".into(), serde_json::json!(sync_report_id));
                obj.insert("createdAt".into(), serde_json::json!(now_iso()));
            }
            self.db.append_line("evidence", session_id, &value)?;
        }
        Ok(())
    }

    pub fn list_evidence(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        self.db.read_lines("evidence", session_id, 0)
    }

    /// 尽力而为审计（P2-6 吞错收敛）：审计落库失败不打断业务主流程，
    /// 但 MUST 留日志痕迹（磁盘满/IO 故障时「无审计痕迹」可从日志发现，
    /// 而非静默成功——高危操作无审计是安全问题，不能零观测）
    pub fn audit_tool_best_effort(
        &self,
        agent_id: &str,
        tool: &str,
        args: &serde_json::Value,
        result_summary: &str,
        duration_ms: u64,
    ) {
        if let Err(e) = self.audit_tool(agent_id, tool, args, result_summary, duration_ms) {
            eprintln!("[audit] 审计落库失败（{agent_id}/{tool}）：{e}");
        }
    }

    pub fn audit_tool(
        &self,
        agent_id: &str,
        tool: &str,
        args: &serde_json::Value,
        result_summary: &str,
        duration_ms: u64,
    ) -> Result<()> {
        self.audit_tool_ex(agent_id, tool, args, result_summary, duration_ms, true)
    }

    /// 带 ok 位审计（meta-agent 聚合层的失败判定依赖；旧条目缺省视为成功）
    pub fn audit_tool_ex(
        &self,
        agent_id: &str,
        tool: &str,
        args: &serde_json::Value,
        result_summary: &str,
        duration_ms: u64,
        ok: bool,
    ) -> Result<()> {
        let entry = crate::tools::redact_json(&serde_json::json!({
            "id": new_id(),
            "agentId": agent_id,
            "tool": tool,
            "args": args,
            "resultSummary": result_summary,
            "durationMs": duration_ms,
            "ok": ok,
            "createdAt": now_iso(),
        }));
        self.db.append_line("tool_audit", agent_id, &entry)?;

        // 容量裁剪：超过上限时保留最近一半
        let mut lines: Vec<serde_json::Value> = self.db.read_lines("tool_audit", agent_id, 0)?;
        if lines.len() > MAX_AUDIT_LINES {
            let keep = lines.split_off(lines.len() - MAX_AUDIT_LINES / 2);
            self.db.rewrite_lines("tool_audit", agent_id, &keep)?;
        }
        Ok(())
    }

    pub fn list_tool_audit(&self, agent_id: &str, limit: usize) -> Result<Vec<serde_json::Value>> {
        self.db
            .read_lines::<serde_json::Value>("tool_audit", agent_id, limit)
            .map(|entries| entries.iter().map(crate::tools::redact_json).collect())
    }

    /// 子代理派发审计（agent-budget-audit 3.4）：按主会话追加 jsonl。
    /// 记录面：派发者会话 / 目标个体 / 任务摘要 / 耗时 / token 消耗 / 结果状态；
    /// 异常（failed/blocked/timeout）由查询侧按 status 高亮。
    pub fn audit_dispatch(&self, session_id: &str, entry: &serde_json::Value) -> Result<()> {
        let safe = crate::tools::redact_observation(entry);
        self.db.append_line("dispatch_audit", session_id, &safe)?;
        // 容量裁剪与 tool_audit 同口径
        let mut lines: Vec<serde_json::Value> =
            self.db.read_lines("dispatch_audit", session_id, 0)?;
        if lines.len() > MAX_AUDIT_LINES {
            let keep = lines.split_off(lines.len() - MAX_AUDIT_LINES / 2);
            self.db.rewrite_lines("dispatch_audit", session_id, &keep)?;
        }
        Ok(())
    }

    /// 派发审计查询（按会话；时间倒序 limit 封顶）
    pub fn list_dispatch_audit(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        self.db
            .read_lines::<serde_json::Value>("dispatch_audit", session_id, limit)
            .map(|entries| {
                entries
                    .iter()
                    .map(crate::tools::redact_observation)
                    .collect()
            })
    }

    /// 跨会话派发审计聚合（时间倒序 limit 封顶；审计页数据源）
    pub fn list_dispatch_audit_all(&self, limit: usize) -> Result<Vec<serde_json::Value>> {
        let mut all: Vec<serde_json::Value> = self.db.list_all_lines("dispatch_audit")?;
        all = all.iter().map(crate::tools::redact_observation).collect();
        all.reverse();
        all.truncate(limit);
        Ok(all)
    }

    /// 跨个体聚合的工具审计查询（agent/tool 过滤，时间倒序，limit 封顶）
    pub fn list_tool_audit_filtered(
        &self,
        agent: Option<&str>,
        tool: Option<&str>,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        // 审计是追加日志（{agentId}.jsonl），须用 list_all_lines 跨文件枚举——
        // 此前误用 list()（只扫 .json 文档）导致审计面永远为空
        let mut all: Vec<serde_json::Value> = self.db.list_all_lines("tool_audit")?;
        all = all.iter().map(crate::tools::redact_observation).collect();
        if let Some(a) = agent {
            all.retain(|v| v.get("agentId").and_then(|x| x.as_str()) == Some(a));
        }
        if let Some(t) = tool {
            all.retain(|v| {
                v.get("tool")
                    .and_then(|x| x.as_str())
                    .map(|x| x.to_lowercase())
                    .unwrap_or_default()
                    .contains(&t.to_lowercase())
            });
        }
        all.sort_by(|a, b| {
            let ka = a.get("createdAt").and_then(|x| x.as_str()).unwrap_or("");
            let kb = b.get("createdAt").and_then(|x| x.as_str()).unwrap_or("");
            kb.cmp(ka)
        });
        all.truncate(limit);
        Ok(all)
    }

    // ---------------- 用量台账（真实 token，替代字符粗估） ----------------

    /// 记录一次 LLM 调用的真实用量（provider 返回的 usage；0/0 不记）
    pub fn add_usage(
        &self,
        session_id: &str,
        prompt_tokens: u64,
        completion_tokens: u64,
        model: &str,
    ) -> Result<()> {
        if prompt_tokens == 0 && completion_tokens == 0 {
            return Ok(());
        }
        let entry = serde_json::json!({
            "id": new_id(),
            "promptTokens": prompt_tokens,
            "completionTokens": completion_tokens,
            "model": model,
            "createdAt": now_iso(),
        });
        self.db.append_line("usage", session_id, &entry)
    }

    /// 会话累计用量：(prompt, completion, 调用次数)
    pub fn usage_total(&self, session_id: &str) -> (u64, u64, usize) {
        let lines: Vec<serde_json::Value> = self
            .db
            .read_lines("usage", session_id, 0)
            .unwrap_or_default();
        let mut p = 0u64;
        let mut c = 0u64;
        for l in &lines {
            p += l.get("promptTokens").and_then(|v| v.as_u64()).unwrap_or(0);
            c += l
                .get("completionTokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        }
        (p, c, lines.len())
    }

    /// 最近 N 条用量明细（管理视图）
    pub fn usage_recent(&self, session_id: &str, limit: usize) -> Vec<serde_json::Value> {
        self.db
            .read_lines("usage", session_id, limit)
            .unwrap_or_default()
    }

    // ---------------- 事件溯源 ----------------

    pub fn append_event(&self, env: &Envelope) -> Result<()> {
        let mut safe = env.clone();
        safe.payload = crate::tools::redact_observation(&safe.payload);
        self.db.append_line("events", &safe.session_id, &safe)
    }

    pub fn list_events(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        self.db
            .read_lines::<serde_json::Value>("events", session_id, 0)
            .map(|events| {
                events
                    .iter()
                    .map(crate::tools::redact_observation)
                    .collect()
            })
    }

    // ---------------- 执行审批（docs/10） ----------------

    pub fn add_approval(&self, req: &ApprovalRequest) -> Result<()> {
        self.db.put("approvals", &req.id, req)
    }

    pub fn get_approval(&self, id: &str) -> Result<Option<ApprovalRequest>> {
        self.db.get("approvals", id)
    }

    pub fn update_approval(&self, req: &ApprovalRequest) -> Result<()> {
        self.db.put("approvals", &req.id, req)
    }

    pub fn put_spawn_execution(&self, execution: &SpawnExecutionRecord) -> Result<()> {
        let mut safe = execution.clone();
        safe.task_preview = crate::tools::redact_str(&safe.task_preview);
        safe.result = safe.result.map(|text| crate::tools::redact_str(&text));
        safe.error = safe.error.map(|text| crate::tools::redact_str(&text));
        self.db.put("spawn_executions", &safe.spawn_id, &safe)
    }

    pub fn get_spawn_execution(&self, spawn_id: &str) -> Result<Option<SpawnExecutionRecord>> {
        self.db.get("spawn_executions", spawn_id)
    }

    pub fn list_spawn_executions(&self, parent_session: &str) -> Result<Vec<SpawnExecutionRecord>> {
        let mut rows: Vec<SpawnExecutionRecord> = self.db.list("spawn_executions")?;
        rows.retain(|row| row.parent_session_id == parent_session);
        rows.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then(a.spawn_id.cmp(&b.spawn_id))
        });
        rows.truncate(50);
        Ok(rows)
    }

    pub fn put_terminal_job(&self, job: &TerminalJobRecord) -> Result<()> {
        self.db.put("terminal_jobs", &job.id, job)
    }

    pub fn get_terminal_job(&self, id: &str) -> Result<Option<TerminalJobRecord>> {
        self.db.get("terminal_jobs", id)
    }

    pub fn list_terminal_jobs(&self) -> Result<Vec<TerminalJobRecord>> {
        self.db.list("terminal_jobs")
    }

    pub fn append_terminal_output(&self, id: &str, chunk: &TerminalJobOutputChunk) -> Result<()> {
        self.db.append_line("terminal_job_output", id, chunk)
    }

    pub fn list_terminal_output(&self, id: &str) -> Result<Vec<TerminalJobOutputChunk>> {
        self.db
            .read_lines_bounded("terminal_job_output", id, MAX_TERMINAL_LOG_BYTES)
    }

    pub(crate) fn write_terminal_output<'a>(
        &self,
        id: &str,
        chunks: impl IntoIterator<Item = &'a TerminalJobOutputChunk>,
        append_at: Option<usize>,
        limit: usize,
    ) -> Result<()> {
        self.db
            .write_lines_bounded("terminal_job_output", id, chunks, append_at, limit)
    }

    pub fn delete_terminal_job(&self, id: &str) -> Result<()> {
        self.db.delete_lines("terminal_job_output", id)?;
        self.db.delete("terminal_jobs", id)
    }

    fn delete_terminal_jobs_for_session(&self, session_id: &str) -> Result<()> {
        for job in self
            .list_terminal_jobs()?
            .into_iter()
            .filter(|job| job.session_id == session_id)
        {
            self.delete_terminal_job(&job.id)?;
        }
        Ok(())
    }

    /// 按组列出会话（组是交互对象：会话归属创建时的激活组）
    pub fn list_sessions_in_group(&self, group_id: &str) -> Result<Vec<Session>> {
        let all: Vec<Session> = self.db.list("sessions")?;
        let mut list: Vec<Session> = all
            .into_iter()
            .filter(|s| {
                s.group_id == group_id && s.archived_at.is_none() && s.collaboration_id.is_none()
            })
            .collect();
        list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        list.truncate(200);
        Ok(list)
    }

    /// 删除会话及其派生数据（消息/任务图/事件/证据/归档/快照）
    pub fn delete_session(&self, id: &str) -> Result<()> {
        self.delete_terminal_jobs_for_session(id)?;
        for execution in self.db.list::<SpawnExecutionRecord>("spawn_executions")? {
            if execution.parent_session_id == id || execution.child_session_id == id {
                self.db.delete("spawn_executions", &execution.spawn_id)?;
            }
        }
        self.db.delete("sessions", id)?;
        for (col, key) in [
            ("messages", id),
            ("graphs", id),
            ("graph_history", id),
            ("events", id),
            ("evidence", id),
            ("message_archive", id),
            ("turn_checkpoints", id),
            ("execution_actions", id),
        ] {
            let _ = self.db.delete(col, key);
        }
        // 轮次快照按 `{sessionId}:{turn}` 键存储，逐条清理
        for snap in self.list_turn_snapshots(id)? {
            let _ = self.db.delete("turn_snapshots", &snap.id);
        }
        Ok(())
    }

    pub fn list_approvals(
        &self,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ApprovalRequest>> {
        let mut list: Vec<ApprovalRequest> = self.db.list("approvals")?;
        if let Some(s) = status {
            list.retain(|r| r.status == s);
        }
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        list.truncate(limit);
        Ok(list)
    }

    // ---------------------------------------------------------------- 轮次快照（undo / 编辑重发 / 分支基座）

    /// 写入轮次快照（每轮次结束原子落一条；id = `{sessionId}:{turn}`）
    pub fn put_turn_snapshot(&self, snap: &TurnSnapshot) -> Result<()> {
        self.db.put("turn_snapshots", &snap.id, snap)
    }

    pub fn list_turn_snapshots(&self, session_id: &str) -> Result<Vec<TurnSnapshot>> {
        let mut list: Vec<TurnSnapshot> = self.db.list("turn_snapshots")?;
        list.retain(|s| s.session_id == session_id);
        list.sort_by(|a, b| a.turn.cmp(&b.turn).then(a.created_at.cmp(&b.created_at)));
        Ok(list)
    }

    pub fn latest_turn_snapshot(&self, session_id: &str) -> Result<Option<TurnSnapshot>> {
        Ok(self.list_turn_snapshots(session_id)?.pop())
    }

    /// 撤销后的孤儿快照清理（保留 turn <= upto 的快照）
    pub fn prune_turn_snapshots_after(&self, session_id: &str, upto_turn: usize) -> Result<()> {
        for snap in self.list_turn_snapshots(session_id)? {
            if snap.turn > upto_turn {
                self.db.delete("turn_snapshots", &snap.id)?;
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- 通道用户身份（配对绑定）

    /// 身份主键约定：`{channel}:{externalId}`（同通道账号唯一）
    pub fn put_identity(&self, identity: &UserIdentity) -> Result<()> {
        self.db.put("identities", &identity.id, identity)
    }

    pub fn get_identity(&self, channel: &str, external_id: &str) -> Result<Option<UserIdentity>> {
        self.db
            .get("identities", &format!("{channel}:{external_id}"))
    }

    pub fn get_identity_by_id(&self, id: &str) -> Result<Option<UserIdentity>> {
        self.db.get("identities", id)
    }

    pub fn list_identities(&self) -> Result<Vec<UserIdentity>> {
        let mut list: Vec<UserIdentity> = self.db.list("identities")?;
        list.sort_by(|a, b| b.paired_at.cmp(&a.paired_at));
        Ok(list)
    }

    pub fn delete_identity(&self, id: &str) -> Result<()> {
        self.db.delete("identities", id)
    }

    // ---------------------------------------------------------------- 会话产物 outbox（媒体投递）

    /// 登记本会话产生的媒体产物（截图自动登记；`.exmachina/outbox/` 写入登记）
    pub fn outbox_push(
        &self,
        session_id: &str,
        kind: &str,
        path: &str,
        caption: &str,
    ) -> Result<()> {
        self.db.append_line(
            "session_outbox",
            session_id,
            &serde_json::json!({ "kind": kind, "path": path, "caption": caption, "at": now_iso() }),
        )
    }

    /// 排空产物（读出即清空，防重复投递）
    pub fn outbox_drain(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        let items: Vec<serde_json::Value> = self.db.read_lines("session_outbox", session_id, 0)?;
        if !items.is_empty() {
            self.db
                .rewrite_lines::<serde_json::Value>("session_outbox", session_id, &[])?;
        }
        Ok(items)
    }

    /// Non-consuming view used to attach real deliverables to a task report.
    pub fn outbox_snapshot(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        self.db.read_lines("session_outbox", session_id, 0)
    }

    /// 排空产物（含派发子会话）：子个体在派发运行里 send_file/截图/语音登记的
    /// outbox 落在子会话名下，主会话收束时若只 drain 自己的键，产物会永远滞留
    /// （部署实测：创意个体生成 SVG 后 send_file 成功，用户却收不到任何文件）。
    /// 这里把「本会话 + parent 指向它的子会话」一并排空，按登记时间排序。
    pub fn outbox_drain_with_children(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        let mut kids: Vec<String> = self
            .db
            .list::<Session>("sessions")?
            .into_iter()
            .filter(|s| s.parent_session.as_deref() == Some(session_id))
            .map(|s| s.id)
            .collect();
        kids.push(session_id.to_string());
        let mut all: Vec<(String, serde_json::Value)> = Vec::new();
        for key in &kids {
            for item in self.outbox_drain(key)? {
                let at = item
                    .get("at")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                all.push((at, item));
            }
        }
        all.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(all.into_iter().map(|(_, v)| v).collect())
    }

    // ---------------------------------------------------------------- 会话来源（通道身份升级语义）

    /// 登记会话的外部来源（通道闸门放行时写入；审批单创建时读取打标）
    pub fn put_session_origin(
        &self,
        session_id: &str,
        external_id: &str,
        role: &str,
    ) -> Result<()> {
        self.db.put(
            "session_origins",
            session_id,
            &serde_json::json!({ "externalId": external_id, "role": role }),
        )
    }

    pub fn get_session_origin(&self, session_id: &str) -> Result<Option<(String, String)>> {
        let v: Option<serde_json::Value> = self.db.get("session_origins", session_id)?;
        Ok(v.map(|v| {
            (
                v.get("externalId")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                v.get("role")
                    .and_then(|x| x.as_str())
                    .unwrap_or("member")
                    .to_string(),
            )
        }))
    }

    // ---------------------------------------------------------------- 配对码（一次性、限时）

    pub fn put_pairing_code(&self, code: &PairingCode) -> Result<()> {
        self.db.put("pairing_codes", &code.code, code)
    }

    pub fn get_pairing_code(&self, code: &str) -> Result<Option<PairingCode>> {
        self.db.get("pairing_codes", code)
    }

    pub fn list_pairing_codes(&self) -> Result<Vec<PairingCode>> {
        let mut list: Vec<PairingCode> = self.db.list("pairing_codes")?;
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(list)
    }

    /// 兑销（单次有效）：删除并返回原码
    pub fn consume_pairing_code(&self, code: &str) -> Result<Option<PairingCode>> {
        match self.db.get::<PairingCode>("pairing_codes", code)? {
            Some(c) => {
                self.db.delete("pairing_codes", code)?;
                Ok(Some(c))
            }
            None => Ok(None),
        }
    }

    /// 显式删除配对码（控制台撤销 / 过期码清理；幂等：不存在也 Ok）
    pub fn delete_pairing_code(&self, code: &str) -> Result<()> {
        self.db.delete("pairing_codes", code)
    }

    // ---------------------------------------------------------------- 通道聊天流（chat flow）

    pub fn put_channel_flow(&self, flow: &ChannelFlow) -> Result<()> {
        self.db.put("channel_flows", &flow.id, flow)
    }

    pub fn get_channel_flow(&self, id: &str) -> Result<Option<ChannelFlow>> {
        self.db.get("channel_flows", id)
    }

    pub fn list_channel_flows(&self, channel: Option<&str>) -> Result<Vec<ChannelFlow>> {
        let mut list: Vec<ChannelFlow> = self.db.list("channel_flows")?;
        if let Some(c) = channel {
            list.retain(|f| f.channel_id == c);
        }
        list.sort_by(|a, b| b.last_active_at.cmp(&a.last_active_at));
        Ok(list)
    }

    pub fn delete_channel_flow(&self, id: &str) -> Result<()> {
        self.db.delete("channel_flows", id)
    }

    // ---------------------------------------------------------------- 事件触发器（文件监听 / webhook 事件源）

    pub fn put_event_trigger(&self, trigger: &EventTrigger) -> Result<()> {
        self.db.put("event_triggers", &trigger.id, trigger)
    }

    pub fn get_event_trigger(&self, id: &str) -> Result<Option<EventTrigger>> {
        self.db.get("event_triggers", id)
    }

    pub fn list_event_triggers(&self, kind: Option<&str>) -> Result<Vec<EventTrigger>> {
        let mut list: Vec<EventTrigger> = self.db.list("event_triggers")?;
        if let Some(k) = kind {
            list.retain(|t| t.kind == k);
        }
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(list)
    }

    pub fn delete_event_trigger(&self, id: &str) -> Result<()> {
        self.db.delete("event_triggers", id)
    }
}

// ---------------------------------------------------------------- 检索片段工具（session-search）

/// 消息正文（多陈述句合并；检索与片段共用同一口径）
pub(crate) fn message_text(m: &ChatMessage) -> String {
    m.statements
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 命中位置附近的片段：命中前后各取若干字符，总长 ≤max（含省略号），空白折叠。
/// 快速路径（小写串与原文等长，ASCII/CJK 常见）按字节下标直接切片；
/// Unicode 小写展开等罕见情形退化为字符窗口比较，保证不 panic、不产生非法切片。
pub(crate) fn snippet_around(text: &str, q_lower: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() || max == 0 || q_lower.is_empty() {
        return flat.chars().take(max).collect();
    }
    let lower = flat.to_lowercase();
    if lower.len() == flat.len() {
        if let Some(pos) = lower.find(q_lower) {
            // 等长时小写串的字节下标与原文一一对应
            return cut_window(&flat, pos, pos + q_lower.len(), max);
        }
    }
    if let Some((start, end)) = find_char_window(&flat, q_lower) {
        return cut_window(
            &flat,
            char_to_byte(&flat, start),
            char_to_byte(&flat, end),
            max,
        );
    }
    flat.chars().take(max).collect()
}

/// 以命中区间为中心截取字符窗口：前后各分 `(max-命中字符数)/2` 个字符，
/// 首尾越界加省略号；总字符数不超过 max。
fn cut_window(text: &str, m_start: usize, m_end: usize, max: usize) -> String {
    let match_chars = text[m_start..m_end].chars().count();
    let side = max.saturating_sub(match_chars).saturating_sub(2) / 2;
    let mut start = m_start;
    for _ in 0..side {
        match text[..start].char_indices().next_back() {
            Some((i, _)) => start = i,
            None => break,
        }
    }
    let mut end = m_end;
    for _ in 0..side {
        match text[end..].chars().next() {
            Some(c) => end += c.len_utf8(),
            None => break,
        }
    }
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&text[start..end]);
    if end < text.len() {
        out.push('…');
    }
    out
}

/// 慢路径：按字符窗口做小写比较定位命中区间（返回字符下标）。
fn find_char_window(text: &str, q_lower: &str) -> Option<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    let q_chars = q_lower.chars().count();
    if q_chars == 0 || q_chars > chars.len() {
        return None;
    }
    for i in 0..=(chars.len() - q_chars) {
        let window: String = chars[i..i + q_chars].iter().collect();
        if window.to_lowercase() == q_lower {
            return Some((i, i + q_chars));
        }
    }
    None
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

#[cfg(test)]
mod store_tests {
    use super::*;

    fn test_store() -> Store {
        let dir = std::env::temp_dir().join(format!("exm-store-{}", uuid::Uuid::new_v4()));
        Store::open(&dir).expect("打开测试存储失败")
    }

    fn sync_report(node: &str, summary: &str) -> SyncReport {
        SyncReport {
            source_agent: "test-agent".into(),
            task_node_id: node.into(),
            status: SyncStatus::Done,
            statements: vec![Statement::report(summary)],
            summary: summary.into(),
            evidence: vec![],
            artifacts: vec![],
            risks: vec![],
            blockers: vec![],
            conflicts: None,
            next_suggestion: NextSuggestion::default(),
            confidence: 1.0,
            repaired: None,
        }
    }

    #[test]
    fn 回流索引_会话执行轮次和节点三重隔离() {
        let store = test_store();
        store
            .add_sync_report_scoped("session-a", "exec-1", &sync_report("T1", "a-1"))
            .unwrap();
        store
            .add_sync_report_scoped("session-a", "exec-2", &sync_report("T1", "a-2"))
            .unwrap();
        store
            .add_sync_report_scoped("session-b", "exec-1", &sync_report("T1", "b-1"))
            .unwrap();

        assert_eq!(
            store
                .sync_report_of_node_scoped("session-a", "exec-1", "T1")
                .unwrap()
                .unwrap()
                .summary,
            "a-1"
        );
        assert_eq!(
            store
                .sync_report_of_node_scoped("session-a", "exec-2", "T1")
                .unwrap()
                .unwrap()
                .summary,
            "a-2"
        );
        assert!(store
            .sync_report_of_node_scoped("session-c", "exec-1", "T1")
            .unwrap()
            .is_none());
    }

    #[test]
    fn 恢复回读_作用域回流保留真实证据阻塞和产物() {
        let store = test_store();
        let mut report = sync_report("T1", "test did not pass");
        report.status = SyncStatus::Blocked;
        report.evidence.push(EvidenceItem {
            level: EvidenceLevel::C,
            kind: EvidenceKind::Test,
            reference: "session:child-1/tool:test-call".into(),
            note: "exitCode=1".into(),
        });
        report.blockers.push(BlockerItem {
            reason: "required test failed".into(),
            unblock_condition: "rerun tests successfully".into(),
        });
        report.artifacts.push(ArtifactItem {
            kind: "file".into(),
            reference: "target/test-report.txt".into(),
            caption: "test output".into(),
        });
        store
            .add_sync_report_scoped("parent-session", "exec-4", &report)
            .unwrap();

        let restored = store
            .sync_report_of_node_scoped("parent-session", "exec-4", "T1")
            .unwrap()
            .expect("recovery reads only this execution's report");
        assert_eq!(
            restored.completion_reason(),
            crate::types::CompletionReason::Blocked
        );
        assert_eq!(
            restored.evidence[0].reference,
            "session:child-1/tool:test-call"
        );
        assert_eq!(restored.blockers[0].reason, "required test failed");
        assert_eq!(restored.artifacts[0].reference, "target/test-report.txt");
    }

    #[test]
    fn 回流旧索引_没有上下文时不猜测归属() {
        let store = test_store();
        store.add_sync_report(&sync_report("T1", "legacy")).unwrap();
        assert!(store
            .sync_report_of_node_scoped("session-a", "exec-1", "T1")
            .unwrap()
            .is_none());
    }

    #[test]
    fn legacy_spawn_record_读取时从终态兼容推导完成原因() {
        let legacy = serde_json::json!({
            "spawnId": "sp-old",
            "parentSessionId": "parent",
            "parentExecutionId": null,
            "childSessionId": "child",
            "agentId": "agent",
            "taskPreview": "legacy task",
            "background": true,
            "startedAt": "2026-01-01T00:00:00Z",
            "finishedAt": "2026-01-01T00:00:01Z",
            "status": "timeout",
            "result": null,
            "error": "timed out"
        });
        let record: SpawnExecutionRecord = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            record.effective_completion_reason(),
            Some(crate::types::CompletionReason::TimedOut)
        );
    }

    /// 子会话产物汇入（回归锚定）：派发子个体 send_file 登记的 outbox 落在子会话，
    /// 主会话收束 drain_with_children 必须一并带走——只 drain 主键会让文件永远发不出。
    #[test]
    fn 产物汇入_子会话outbox随主会话收束排空() {
        let store = test_store();
        let main = store.create_session("主会话", "g1").unwrap();
        let child = store
            .create_child_session(&main.id, "sub:creative-agent:生成SVG·T1")
            .unwrap();
        // 子个体在派发运行里登记产物；主会话自己也有一条（顺序验证用）
        store
            .outbox_push(&child.id, "file", "output/a.svg", "子个体产物")
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        store
            .outbox_push(&main.id, "image", "shot.png", "主会话截图")
            .unwrap();

        // 旧口径只 drain 主会话：拿得到自己的产物，但子个体的拿不到（缺陷现场）
        let old = store.outbox_drain(&main.id).unwrap();
        assert_eq!(old.len(), 1, "主会话自己的产物应被旧口径取走");
        assert_eq!(
            old[0].get("path").and_then(|v| v.as_str()),
            Some("shot.png")
        );
        // 重新登记后再走新口径
        store
            .outbox_push(&main.id, "image", "shot.png", "主会话截图")
            .unwrap();
        let items = store.outbox_drain_with_children(&main.id).unwrap();
        assert_eq!(items.len(), 2, "子会话 + 主会话产物都要收走");
        // 按登记时间排序：子个体产物（先登记）在前
        assert_eq!(
            items[0].get("path").and_then(|v| v.as_str()),
            Some("output/a.svg")
        );
        // 读出即清空：子会话与主会话都不留残余
        assert!(store.outbox_drain(&child.id).unwrap().is_empty());
        assert!(store
            .outbox_drain_with_children(&main.id)
            .unwrap()
            .is_empty());
    }

    /// 审计追加日志：写入后过滤读回（回归——list() 只扫 .json 文档曾致审计面永远为空）
    #[test]
    fn 审计_写入与跨文件过滤读回() {
        let store = test_store();
        store.audit_tool_best_effort(
            "machina",
            "fs.read",
            &serde_json::json!({"path": "/a"}),
            "ok",
            3,
        );
        store.audit_tool_best_effort(
            "webui",
            "editor.save",
            &serde_json::json!({"path": "/b"}),
            "ok",
            1,
        );
        // 全量（跨 agent 文件合并）
        let all = store.list_tool_audit_filtered(None, None, 100).unwrap();
        assert_eq!(all.len(), 2, "两个 agent 的审计都要能读回");
        // agent 过滤
        let machina = store
            .list_tool_audit_filtered(Some("machina"), None, 100)
            .unwrap();
        assert_eq!(machina.len(), 1);
        assert_eq!(machina[0]["agentId"], "machina");
        // tool 模糊过滤（大小写不敏感）
        let hit = store
            .list_tool_audit_filtered(None, Some("EDITOR"), 100)
            .unwrap();
        assert_eq!(hit.len(), 1, "tool 过滤大小写不敏感");
        assert_eq!(hit[0]["tool"], "editor.save");
    }

    #[test]
    fn 轮次快照_增查裁剪() {
        let store = test_store();
        for turn in 1..=3 {
            store
                .put_turn_snapshot(&TurnSnapshot {
                    id: format!("s1:{turn}"),
                    session_id: "s1".into(),
                    turn,
                    message_count: turn * 2,
                    checkpoint_ids: vec![format!("cp-{turn}")],
                    prompt_tokens: 100,
                    completion_tokens: 50,
                    status: "done".into(),
                    created_at: format!("2026-01-0{turn}T00:00:00Z"),
                })
                .unwrap();
        }
        let list = store.list_turn_snapshots("s1").unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].turn, 1, "按轮次升序");
        let latest = store.latest_turn_snapshot("s1").unwrap().unwrap();
        assert_eq!(latest.turn, 3);
        assert!(
            store.latest_turn_snapshot("s2").unwrap().is_none(),
            "会话隔离"
        );

        store.prune_turn_snapshots_after("s1", 2).unwrap();
        let list = store.list_turn_snapshots("s1").unwrap();
        assert_eq!(list.len(), 2, "裁剪后仅保留 turn<=2");
        assert_eq!(list[1].turn, 2);
    }

    #[test]
    fn 用户身份_绑定查询删除() {
        let store = test_store();
        let identity = UserIdentity {
            id: "telegram:10086".into(),
            channel: "telegram".into(),
            external_id: "10086".into(),
            display_name: "测试用户".into(),
            role: "member".into(),
            paired_at: "2026-01-01T00:00:00Z".into(),
            note: "冒烟配对".into(),
        };
        store.put_identity(&identity).unwrap();
        let got = store.get_identity("telegram", "10086").unwrap().unwrap();
        assert_eq!(got.display_name, "测试用户");
        assert_eq!(got.role, "member");
        assert!(store.get_identity("telegram", "other").unwrap().is_none());
        assert_eq!(store.list_identities().unwrap().len(), 1);
        store.delete_identity("telegram:10086").unwrap();
        assert!(store.get_identity("telegram", "10086").unwrap().is_none());
    }

    #[test]
    fn 会话记忆分区_设置清除与子会话继承() {
        let store = test_store();
        let s = store.create_session("平台会话", "g1").unwrap();
        assert!(s.memory_partition.is_none(), "默认共享记忆");
        store
            .set_session_memory_partition(&s.id, Some("g1::channel:bili"))
            .unwrap();
        let got = store.get_session(&s.id).unwrap().unwrap();
        assert_eq!(got.memory_partition.as_deref(), Some("g1::channel:bili"));
        let child = store.create_child_session(&s.id, "派发子会话").unwrap();
        assert_eq!(
            child.memory_partition.as_deref(),
            Some("g1::channel:bili"),
            "子会话继承分区"
        );
        store.set_session_memory_partition(&s.id, None).unwrap();
        let got = store.get_session(&s.id).unwrap().unwrap();
        assert!(got.memory_partition.is_none(), "关闭隔离立即回到共享");
    }

    #[test]
    fn 子会话继承上下文禁用快照且不随父会话后续更改串改() {
        let store = test_store();
        let parent = store.create_session("上下文来源父会话", "g1").unwrap();
        store
            .set_disabled_context_sources(&parent.id, &["file:AGENTS.md".into()])
            .unwrap();

        let child = store
            .create_child_session(&parent.id, "派生子会话")
            .unwrap();
        assert_eq!(
            store.disabled_context_sources(&child.id),
            vec!["file:AGENTS.md".to_string()],
            "子会话必须继承其创建时的父级禁用边界"
        );

        store.set_disabled_context_sources(&parent.id, &[]).unwrap();
        assert_eq!(
            store.disabled_context_sources(&child.id),
            vec!["file:AGENTS.md".to_string()],
            "父会话之后的启用操作不能回写在途子执行"
        );
        let next_child = store
            .create_child_session(&parent.id, "后续派生子会话")
            .unwrap();
        assert!(store.disabled_context_sources(&next_child.id).is_empty());
        let reopened = Store::open(store.root()).unwrap();
        assert_eq!(
            reopened.disabled_context_sources(&child.id),
            vec!["file:AGENTS.md".to_string()],
            "重开存储不能遗失在途子执行的禁用边界"
        );
    }

    #[test]
    fn 事件触发器_按类型过滤() {
        let store = test_store();
        for (id, kind) in [("t1", "file_watch"), ("t2", "event_webhook")] {
            store
                .put_event_trigger(&EventTrigger {
                    id: id.into(),
                    kind: kind.into(),
                    name: id.into(),
                    pattern: "*.rs".into(),
                    group: None,
                    prompt: "事件：{event}".into(),
                    enabled: true,
                    created_at: "2026-01-01T00:00:00Z".into(),
                    last_fired_at: None,
                })
                .unwrap();
        }
        assert_eq!(store.list_event_triggers(None).unwrap().len(), 2);
        let fw = store.list_event_triggers(Some("file_watch")).unwrap();
        assert_eq!(fw.len(), 1);
        assert_eq!(fw[0].id, "t1");
        assert!(store.get_event_trigger("t2").unwrap().is_some());
        store.delete_event_trigger("t2").unwrap();
        assert!(store.get_event_trigger("t2").unwrap().is_none());
    }

    /// 入站附件回填（im-inbound-attach）：落库后按 id 回填 → list_messages 读回可见
    #[test]
    fn 入站附件回填() {
        let store = test_store();
        let s = store.create_session("附件回填", "exmachina").unwrap();
        let msg = store
            .add_message(
                &s.id,
                MessageRole::User,
                Some("im:测试用户"),
                vec![Statement::new(SpeechTag::要求, "（用户发来附件：图片 x1）")],
            )
            .unwrap();
        let items = vec![crate::types::InboundAttachment {
            kind: "image".into(),
            path: ".exmachina/inbox/napcat-exm/pic.png".into(),
            name: "pic.png".into(),
        }];
        store.attach_inbound(&s.id, &msg.id, items);
        let read = store.list_messages(&s.id, 10).unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].attachments.len(), 1, "回填后应能读回附件");
        assert_eq!(
            read[0].attachments[0].path,
            ".exmachina/inbox/napcat-exm/pic.png"
        );
        assert_eq!(read[0].attachments[0].name, "pic.png");
        // 空回填（无附件通道）不影响消息
        store.attach_inbound(&s.id, &msg.id, Vec::new());
        let again = store.list_messages(&s.id, 10).unwrap();
        assert_eq!(again[0].attachments.len(), 1);
    }

    /// 检索：标题 / 正文 / 大小写 / 同会话去重 / 片段截断
    #[test]
    fn 检索_标题正文与片段() {
        let store = test_store();
        let a = store.create_session("部署方案复盘", "exmachina").unwrap();
        store
            .add_message(
                &a.id,
                MessageRole::User,
                None,
                vec![Statement::new(
                    SpeechTag::要求,
                    "周末讨论 Kubernetes 滚动发布（同步）",
                )],
            )
            .unwrap();
        store
            .add_message(
                &a.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, "另外 kube-proxy 也要升级")],
            )
            .unwrap();
        let b = store.create_session("闲聊", "exmachina").unwrap();
        store
            .add_message(
                &b.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, "今天天气不错（同步）")],
            )
            .unwrap();

        // 正文命中（大小写不敏感）：同会话多条只出现一次，片段 ≤2
        let hits = store.search_sessions("KUBERNETES", 20).unwrap();
        assert_eq!(hits.len(), 1, "只应有会话 a 命中");
        assert_eq!(hits[0].session_id, a.id);
        assert!(!hits[0].title_match);
        assert_eq!(hits[0].message_matches, 1);
        assert_eq!(hits[0].snippets.len(), 1);
        assert!(
            hits[0].snippets[0].text.contains("Kubernetes"),
            "片段应含关键词"
        );
        assert!(!hits[0].snippets[0].message_id.is_empty());

        // 标题命中优先于仅正文命中
        let h2 = store.search_sessions("部署", 20).unwrap();
        assert_eq!(h2[0].session_id, a.id);
        assert!(h2[0].title_match);

        // limit 生效：两会话均命中「同步」时，limit 0 至少保留 1 条
        assert_eq!(store.search_sessions("同步", 20).unwrap().len(), 2);
        assert_eq!(store.search_sessions("同步", 0).unwrap().len(), 1);
    }

    /// 检索性能上界（手动运行，默认 ignore）：200 会话 × 200 条消息，单次 <1s。
    #[test]
    #[ignore]
    fn 检索_基准() {
        let store = test_store();
        for i in 0..200 {
            let s = store
                .create_session(&format!("基准会话 {i}"), "exmachina")
                .unwrap();
            for j in 0..200 {
                store
                    .add_message(
                        &s.id,
                        MessageRole::User,
                        None,
                        vec![Statement::new(
                            SpeechTag::要求,
                            format!("消息 {j} 内容 needle-{i}-{j}"),
                        )],
                    )
                    .unwrap();
            }
        }
        let start = std::time::Instant::now();
        let hits = store.search_sessions("needle-199-199", 20).unwrap();
        let dur = start.elapsed();
        println!("检索耗时: {:?}，命中 {}", dur, hits.len());
        assert_eq!(hits.len(), 1, "应命中唯一针眼");
        assert!(dur.as_millis() < 1000, "检索耗时超界: {dur:?}");
    }

    /// 检索：归档会话排除、200 条窗口边界、空查询、Unicode 小写展开不 panic
    #[test]
    fn 归档幂等_同状态不刷新时间戳() {
        let store = test_store();
        let s = store.create_session("幂等归档", "exmachina").unwrap();
        store.set_session_archived(&s.id, true).unwrap();
        let first = store
            .get_session(&s.id)
            .unwrap()
            .unwrap()
            .archived_at
            .clone();
        assert!(first.is_some());
        // 同状态重复归档：成功且时间戳不变（归档区排序稳定，批量重试安全）
        store.set_session_archived(&s.id, true).unwrap();
        let second = store
            .get_session(&s.id)
            .unwrap()
            .unwrap()
            .archived_at
            .clone();
        assert_eq!(first, second, "重复归档不刷新 archived_at");
        // 重复恢复同理
        store.set_session_archived(&s.id, false).unwrap();
        store.set_session_archived(&s.id, false).unwrap();
        let got = store.get_session(&s.id).unwrap().unwrap();
        assert!(got.archived_at.is_none(), "恢复后归档时间清除");
        // 不存在的 id 仍报错（错误语义保留：操作者应知道目标消失，进 failed 明细）
        assert!(store.set_session_archived("no-such", true).is_err());
    }

    #[test]
    fn 检索_归档窗口与边界() {
        let store = test_store();
        let archived = store.create_session("归档针眼", "exmachina").unwrap();
        store
            .add_message(
                &archived.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, "unique-needle-archived")],
            )
            .unwrap();
        store.set_session_archived(&archived.id, true).unwrap();
        assert!(
            store
                .search_sessions("unique-needle-archived", 20)
                .unwrap()
                .is_empty(),
            "归档会话不得命中"
        );

        // 窗口边界：最旧一条放入 200 条窗口之外 → 不命中；最新一条 → 命中
        let old = store.create_session("长会话", "exmachina").unwrap();
        store
            .add_message(
                &old.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, "窗口外针眼-outside-window")],
            )
            .unwrap();
        for i in 0..200 {
            store
                .add_message(
                    &old.id,
                    MessageRole::User,
                    None,
                    vec![Statement::new(SpeechTag::要求, format!("普通消息 {i}"))],
                )
                .unwrap();
        }
        // 现在共 201 条：最近 200 条窗口不含最旧的 outside-window
        assert!(
            store
                .search_sessions("outside-window", 20)
                .unwrap()
                .is_empty(),
            "窗口外消息不得命中"
        );
        store
            .add_message(
                &old.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, "最新针眼-window-needle")],
            )
            .unwrap();
        let hits = store.search_sessions("window-needle", 20).unwrap();
        assert_eq!(hits.len(), 1, "窗口内最新消息应命中");
        assert!(
            store.search_sessions("   ", 20).unwrap().is_empty(),
            "空查询无结果"
        );

        // Unicode 小写展开（İ → i̇，字节变长）：不得 panic，仍能定位/截取
        let u = store.create_session("Unicode", "exmachina").unwrap();
        store
            .add_message(
                &u.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, "İstanbul 会议纪要")],
            )
            .unwrap();
        let hits = store.search_sessions("stanbul", 20).unwrap();
        assert_eq!(hits.len(), 1, "Unicode 展开文本应能命中");
        assert!(!hits[0].snippets.is_empty());
    }
}
