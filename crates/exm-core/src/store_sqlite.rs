//! SQLite 存储底座(B1)——主库 = 会话/消息/任务图/回流/账本/快照/审计。
//!
//! 布局(见 docs/多核心连结架构.md §1):
//! - `<data>/store.sqlite` 主库(WAL,单写者互斥锁)
//! - 浅层记忆(MEMORY.md)与深层记忆(分库 SQLite)是独立层级,不在本模块
//! - 证据 / 事件 / 检查点引用 / outbox / 会话来源 / 审批 / 身份 / 配对码 / 事件触发器
//!   本批次仍走 FsDb(低频小集合),后续批次按需演进
//! - 打开时自动检测旧 FSDB 数据并一次性迁移(原文件归档留存)

use crate::fsdb::FsDb;
use crate::types::*;
use anyhow::{Context, Result};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension};
use std::path::{Path, PathBuf};

mod completion_history;
use completion_history::SqliteHistory;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS completion_sources (
    session_id TEXT PRIMARY KEY,
    state TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    group_id TEXT NOT NULL,
    memory_partition TEXT,
    rolling_summary TEXT,
    summary_upto INTEGER,
    summary_cursor TEXT,
    parent_session TEXT,
    parent_upto INTEGER,
    pinned INTEGER NOT NULL DEFAULT 0,
    ledger TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_group ON sessions(group_id, updated_at DESC);
CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL,
    agent_id TEXT,
    statements TEXT NOT NULL,
    created_at TEXT NOT NULL,
    token_usage TEXT,
    thinking TEXT,
    tool_calls TEXT NOT NULL DEFAULT '[]',
    attachments TEXT NOT NULL DEFAULT '[]',
    archived INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_messages ON messages(session_id, archived, seq);
CREATE TABLE IF NOT EXISTS graphs (
    session_id TEXT PRIMARY KEY,
    graph TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS graph_history (
    session_id TEXT NOT NULL,
    graph_id TEXT NOT NULL,
    graph TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sync_reports (
    id TEXT PRIMARY KEY,
    node_id TEXT NOT NULL,
    session_id TEXT,
    execution_id TEXT,
    report TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_reports_node ON sync_reports(node_id, created_at DESC);
CREATE TABLE IF NOT EXISTS tool_audit (
    id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    tool TEXT NOT NULL,
    args TEXT NOT NULL,
    result_summary TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_audit_agent ON tool_audit(agent_id, created_at DESC);
CREATE TABLE IF NOT EXISTS turn_snapshots (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    turn INTEGER NOT NULL,
    message_count INTEGER NOT NULL,
    checkpoint_ids TEXT NOT NULL,
    prompt_tokens INTEGER NOT NULL,
    completion_tokens INTEGER NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS usage (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    prompt_tokens INTEGER NOT NULL,
    completion_tokens INTEGER NOT NULL,
    model TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_usage_session ON usage(session_id, created_at DESC);
"#;

const MAX_AUDIT_ROWS: usize = 2000;

pub struct SqliteStore {
    conn: Mutex<Connection>,
    /// 本批次仍走 FsDb 的低频集合(证据/事件/检查点/outbox/来源/审批/身份/配对/触发器)
    pub(crate) fsdb: FsDb,
    root: PathBuf,
    outbox_lock: Mutex<()>,
    flow_locks: crate::store::channel_flow::FlowLocks,
    chat_flows: crate::chat_flow::ChatFlowStore,
}

#[cfg(test)]
#[path = "store_sqlite/completion_history_tests.rs"]
mod completion_history_tests;

/// 旧库平滑升级：列不存在时补建（CREATE TABLE IF NOT EXISTS 不覆盖已存表结构）
fn add_column_if_missing(conn: &Connection, table: &str, column: &str, ddl: &str) -> Result<()> {
    let exists: bool = conn.query_row(
        &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name='{column}'"),
        [],
        |r| r.get::<_, i64>(0).map(|n| n > 0),
    )?;
    if !exists {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {ddl}"),
            [],
        )?;
    }
    Ok(())
}

fn now_iso() -> String {
    crate::types::now_iso()
}

fn new_id() -> String {
    crate::types::new_id()
}

impl SqliteStore {
    /// 打开主库;若存在旧 FSDB 数据且主库为空,自动一次性迁移
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(&root)?;
        let mut conn =
            Connection::open(root.join("store.sqlite")).context("打开 store.sqlite 失败")?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;",
        )?;
        let schema = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        schema.execute_batch(SCHEMA).context("初始化 schema 失败")?;
        // 旧库列补齐（CREATE TABLE IF NOT EXISTS 不会给已存在的表加新列）
        for (table, column, ddl) in [
            ("sessions", "pinned", "INTEGER NOT NULL DEFAULT 0"),
            ("sessions", "archived_at", "TEXT"),
            ("sessions", "workspace", "TEXT"),
            ("sessions", "collaboration_id", "TEXT"),
            ("sessions", "memory_partition", "TEXT"),
            ("sessions", "summary_cursor", "TEXT"),
            (
                "sessions",
                "group_type",
                "TEXT NOT NULL DEFAULT 'hierarchical'",
            ),
            ("sessions", "group_snapshot", "TEXT"),
            ("messages", "turn", "INTEGER"),
            ("messages", "steps", "TEXT NOT NULL DEFAULT '[]'"),
            ("messages", "attachments", "TEXT NOT NULL DEFAULT '[]'"),
            ("turn_snapshots", "completion_seal", "TEXT"),
            ("sync_reports", "session_id", "TEXT"),
            ("sync_reports", "execution_id", "TEXT"),
        ] {
            add_column_if_missing(&schema, table, column, ddl)?;
        }
        schema.execute(
            "CREATE INDEX IF NOT EXISTS idx_reports_scope
             ON sync_reports(session_id, execution_id, node_id, created_at DESC)",
            [],
        )?;
        schema.commit()?;

        let flow_locks = crate::store::channel_flow::coordination(&root)?;
        let chat_flows = crate::chat_flow::ChatFlowStore::open(&root)?;
        let store = SqliteStore {
            conn: Mutex::new(conn),
            fsdb: FsDb::open(&root)?,
            root: root.clone(),
            outbox_lock: Mutex::new(()),
            flow_locks,
            chat_flows,
        };

        let n = store.migrate_from_fsdb()?;
        if n > 0 {
            eprintln!("[store] 已从 FSDB 迁移 {n} 条记录至 store.sqlite(原文件归档留存)");
        }
        Ok(store)
    }

    pub fn root(&self) -> String {
        self.root.display().to_string()
    }

    pub fn chat_flows(&self) -> &crate::chat_flow::ChatFlowStore {
        &self.chat_flows
    }

    // ------------------------------------------------- 自动迁移(FSDB → SQLite)

    fn migrate_from_fsdb(&self) -> Result<usize> {
        let mut connection = self.conn.lock();
        let conn =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let migrated: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE k='migrated' AND v='1')",
            [],
            |r| r.get(0),
        )?;
        let legacy = &self.fsdb;
        // 已标migrated的库也不能忽略同根后来出现的受管周期后自动降级。
        for collection in [
            "compaction_cycles",
            "compaction_cycle_receipts",
            "compaction_cycle_archives",
        ] {
            anyhow::ensure!(
                legacy
                    .list_strict_bounded::<serde_json::Value>(collection, 16 * 1024, 1, 16 * 1024)?
                    .is_empty(),
                "SQLite尚不支持导入受管压缩周期；保留原存储并核验隔离副本"
            );
        }
        if migrated {
            SqliteHistory::upgrade_sources(&conn)?;
            conn.commit()?;
            return Ok(0);
        }
        // 新轮次头、退休证据和待核验标记都不能按无证明的旧快照导入。
        for collection in [
            "turn_heads",
            "turn_head_receipts",
            "turn_retired_ids",
            "turn_recovery",
        ] {
            anyhow::ensure!(
                legacy
                    .list_strict_bounded::<serde_json::Value>(collection, 4096, 1, 4096)?
                    .is_empty(),
                "SQLite旧格式导入不支持受管轮次或未核验历史；须保留原存储并先核验隔离副本"
            );
        }
        let mut n = 0usize;
        let mut sessions = std::collections::BTreeSet::new();
        for (key, s) in legacy.list_strict_bounded::<Session>(
            "sessions",
            2 * 1024 * 1024,
            8192,
            64 * 1024 * 1024,
        )? {
            anyhow::ensure!(
                key == s.id
                    && sessions.insert(s.id.clone())
                    && !crate::media_delivery::sources::retired(legacy, &s.id)?,
                "旧会话身份不符或已退役，拒绝导入"
            );
            crate::store::ensure_history_ready(legacy, &s.id)?;
            anyhow::ensure!(
                Self::get_session_conn(&conn, &s.id)?.is_none(),
                "SQLite已有同名会话，不覆盖"
            );
            Self::insert_session_conn(&conn, &s)?;
            n += 1;
            for (collection, archived) in [("messages", false), ("message_archive", true)] {
                let rows = legacy.read_lines_complete_bounded::<ChatMessage>(
                    collection,
                    &s.id,
                    16 * 1024 * 1024,
                )?;
                for (i, m) in rows.iter().enumerate() {
                    anyhow::ensure!(
                        m.session_id == s.id && !m.id.is_empty(),
                        "导入消息缺少身份或不属于原会话"
                    );
                    Self::insert_message_conn(&conn, &s.id, (i + 1) as i64, m, archived)?;
                    n += 1;
                }
            }
        }
        for (_, g) in legacy.list_strict_bounded::<TaskGraph>(
            "graphs",
            16 * 1024 * 1024,
            8192,
            64 * 1024 * 1024,
        )? {
            conn.execute(
                "INSERT INTO graphs(session_id, graph, updated_at) VALUES(?1,?2,?3)",
                rusqlite::params![g.session_id, serde_json::to_string(&g)?, now_iso()],
            )?;
            n += 1;
        }
        for (key, v) in legacy.list_strict_bounded::<serde_json::Value>(
            "sync_reports",
            4 * 1024 * 1024,
            8192,
            64 * 1024 * 1024,
        )? {
            let id = v["id"].as_str().context("回流缺少身份")?;
            anyhow::ensure!(id == key, "回流身份不符");
            let node = v["taskNodeId"].as_str().context("回流缺少节点")?;
            let session = v["sessionId"].as_str();
            let execution = v["executionId"].as_str();
            conn.execute(
                "INSERT INTO sync_reports(id,node_id,session_id,execution_id,report,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                rusqlite::params![id, node, session, execution, v.to_string(), now_iso()],
            )?;
            n += 1;
        }
        // 快照
        for (key, snap) in legacy.list_strict_bounded::<TurnSnapshot>(
            "turn_snapshots",
            4 * 1024 * 1024,
            8192,
            64 * 1024 * 1024,
        )? {
            anyhow::ensure!(
                !crate::store::validate_snapshot(&snap)?
                    && key == crate::fsdb::sanitize(&snap.id)
                    && sessions.contains(&snap.session_id),
                "不能降级受管轮次或导入孤立快照"
            );
            Self::put_snapshot_conn(&conn, &snap)?;
            n += 1;
        }
        for id in sessions {
            let turns = Self::turns_conn(&conn, &id)?;
            let count = Self::instruction_messages_conn(&conn, &id)?.len();
            anyhow::ensure!(
                turns.last().is_none_or(|turn| turn.message_count <= count),
                "迁移缺失快照所需的原消息"
            );
            Self::save_turn_head(&conn, &id, &turns)?;
        }
        conn.execute("INSERT INTO meta(k,v) VALUES('migrated','1')", [])?;
        SqliteHistory::upgrade_sources(&conn)?;
        conn.commit()?;
        Ok(n)
    }

    // ------------------------------------------------- 会话 / 三账

    fn insert_session_conn(conn: &Connection, s: &Session) -> anyhow::Result<()> {
        conn.execute(
            "INSERT OR REPLACE INTO sessions(id,title,status,group_id,rolling_summary,summary_upto,summary_cursor,parent_session,parent_upto,pinned,archived_at,ledger,created_at,updated_at,workspace,memory_partition,collaboration_id,group_type,group_snapshot)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            rusqlite::params![
                s.id,
                s.title,
                s.status,
                s.group_id,
                s.rolling_summary,
                s.summary_upto,
                s.summary_cursor,
                s.parent_session,
                s.parent_upto,
                s.pinned as i64,
                s.archived_at,
                serde_json::to_string(&s.ledger)?,
                s.created_at,
                s.updated_at,
                s.workspace,
                s.memory_partition,
                s.collaboration_id,
                match s.group_type { crate::types::GroupType::Hierarchical => "hierarchical", crate::types::GroupType::Peer => "peer" },
                s.group_snapshot.as_ref().map(serde_json::to_string).transpose()?,
            ],
        )?;
        Ok(())
    }

    fn row_session(row: &rusqlite::Row) -> rusqlite::Result<Session> {
        Ok(Session {
            group_snapshot: row
                .get::<_, Option<String>>("group_snapshot")?
                .map(|json| {
                    serde_json::from_str(&json).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })
                })
                .transpose()?,
            group_type: match row.get::<_, String>("group_type")?.as_str() {
                "hierarchical" => crate::types::GroupType::Hierarchical,
                "peer" => crate::types::GroupType::Peer,
                _ => return Err(rusqlite::Error::InvalidQuery),
            },
            id: row.get("id")?,
            title: row.get("title")?,
            status: row.get("status")?,
            origin: None,
            origin_label: None,
            group_id: row.get("group_id")?,
            workspace: row.get("workspace")?,
            collaboration_id: row.get("collaboration_id")?,
            memory_partition: row.get("memory_partition")?,
            rolling_summary: row.get("rolling_summary")?,
            summary_upto: row.get("summary_upto")?,
            summary_cursor: row.get("summary_cursor")?,
            parent_session: row.get("parent_session")?,
            parent_upto: row.get("parent_upto")?,
            pinned: row.get::<_, i64>("pinned").unwrap_or(0) != 0,
            archived_at: row.get("archived_at")?,
            message_count: None,
            ledger: serde_json::from_str(&row.get::<_, String>("ledger")?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
            last_message_preview: None,
            last_active_at: None,
        })
    }

    pub fn create_session(&self, title: &str, group_id: &str) -> Result<Session> {
        let now = now_iso();
        let s = Session {
            group_type: Default::default(),
            group_snapshot: None,
            id: new_id(),
            title: title.to_string(),
            status: "active".into(),
            origin: None,
            origin_label: None,
            group_id: if group_id.trim().is_empty() {
                "exmachina".into()
            } else {
                group_id.to_string()
            },
            memory_partition: None,
            rolling_summary: None,
            workspace: None,
            collaboration_id: None,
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
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        anyhow::ensure!(
            Self::get_session_conn(&tx, &s.id)?.is_none(),
            "SQLite会话身份已存在"
        );
        Self::insert_session_conn(&tx, &s)?;
        SqliteHistory::register(&tx, &s, true)?;
        tx.commit()?;
        Ok(s)
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        crate::store::ensure_history_ready(&self.fsdb, id)?;
        let conn = self.conn.lock();
        let session = Self::get_session_conn(&conn, id)?;
        crate::store::ensure_history_ready(&self.fsdb, id)?;
        Ok(session)
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        let conn = self.conn.lock();
        // 主列表不含归档态（归档区走 list_archived_sessions）
        let mut st = conn.prepare(
            "SELECT * FROM sessions WHERE archived_at IS NULL ORDER BY pinned DESC, updated_at DESC LIMIT 200",
        )?;
        let rows = st.query_map([], Self::row_session)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// 归档区视图：只含归档态，按归档时间倒序
    pub fn list_archived_sessions(&self) -> Result<Vec<Session>> {
        let conn = self.conn.lock();
        let mut st = conn.prepare(
            "SELECT * FROM sessions WHERE archived_at IS NOT NULL ORDER BY archived_at DESC",
        )?;
        let rows = st.query_map([], Self::row_session)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// 会话最后一条消息的纯文本预览
    pub fn last_message_preview(&self, session_id: &str, max_chars: usize) -> Option<String> {
        let conn = self.conn.lock();
        let statements: String = conn
            .query_row(
                "SELECT statements FROM messages WHERE session_id=?1 AND archived=0 ORDER BY seq DESC LIMIT 1",
                rusqlite::params![session_id],
                |r| r.get::<_, String>(0),
            )
            .ok()?;
        let v: serde_json::Value = serde_json::from_str(&statements).ok()?;
        let text = v
            .as_array()
            .and_then(|a| a.first())
            .and_then(|s| s.get("text"))
            .and_then(|t| t.as_str())?
            .trim()
            .to_string();
        Some(text.chars().take(max_chars).collect())
    }

    pub fn update_ledger(&self, session_id: &str, ledger: &SessionLedger) -> Result<()> {
        self.mutate_ledger(session_id, |l| *l = ledger.clone())?;
        Ok(())
    }

    /// 原子读-改-写三账(SQLite 单写者互斥,并发回流安全)
    pub fn mutate_ledger<F>(&self, session_id: &str, f: F) -> Result<SessionLedger>
    where
        F: FnOnce(&mut SessionLedger),
    {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::store::ensure_history_ready(&self.fsdb, session_id)?;
        let mut session = Self::get_session_conn(&tx, session_id)?
            .ok_or_else(|| anyhow::anyhow!("会话不存在: {session_id}"))?;
        f(&mut session.ledger);
        tx.execute(
            "UPDATE sessions SET ledger=?2, updated_at=?3 WHERE id=?1",
            rusqlite::params![
                session_id,
                serde_json::to_string(&session.ledger)?,
                now_iso()
            ],
        )?;
        tx.commit()?;
        Ok(session.ledger)
    }

    pub fn ledger_of(&self, session_id: &str) -> Result<SessionLedger> {
        let conn = self.conn.lock();
        Ok(Self::get_session_conn(&conn, session_id)?
            .map(|s| s.ledger)
            .unwrap_or_default())
    }

    fn get_session_conn(conn: &Connection, id: &str) -> anyhow::Result<Option<Session>> {
        let mut st = conn.prepare("SELECT * FROM sessions WHERE id=?1")?;
        let mut rows = st.query(rusqlite::params![id])?;
        Ok(rows.next()?.map(Self::row_session).transpose()?)
    }

    pub fn update_session_title(&self, session_id: &str, title: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE sessions SET title=?2, updated_at=?3 WHERE id=?1",
            rusqlite::params![title.trim(), now_iso(), session_id],
        )?;
        Ok(())
    }

    pub fn update_compaction(&self, session_id: &str, summary: &str, upto: usize) -> Result<()> {
        self.update_compaction_cursor(session_id, summary, upto, None)
    }

    pub fn update_compaction_cursor(
        &self,
        session_id: &str,
        summary: &str,
        upto: usize,
        cursor: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::store::ensure_history_ready(&self.fsdb, session_id)?;
        if let Some(history) = SqliteHistory::load(&tx, session_id)? {
            history.require_legacy_compaction()?;
        }
        tx.execute(
            "UPDATE sessions SET rolling_summary=?2, summary_upto=?3, summary_cursor=?4, updated_at=?5 WHERE id=?1",
            rusqlite::params![
                session_id,
                if summary.trim().is_empty() {
                    None
                } else {
                    Some(summary.to_string())
                },
                upto,
                cursor,
                now_iso()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------- 消息

    fn insert_message_conn(
        conn: &Connection,
        session_id: &str,
        seq: i64,
        m: &ChatMessage,
        archived: bool,
    ) -> anyhow::Result<()> {
        conn.execute(
            "INSERT INTO messages(id,session_id,seq,role,agent_id,statements,created_at,token_usage,thinking,tool_calls,attachments,archived,turn,steps)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            rusqlite::params![
                m.id,
                session_id,
                seq,
                serde_json::to_value(m.role)?.as_str().context("消息角色格式无效")?,
                m.agent_id,
                serde_json::to_string(&m.statements)?,
                m.created_at,
                m.token_usage.as_ref().map(serde_json::to_string).transpose()?,
                m.thinking,
                serde_json::to_string(&m.tool_calls)?,
                serde_json::to_string(&m.attachments)?,
                archived as i64,
                m.turn,
                serde_json::to_string(&m.steps)?,
            ],
        )?;
        Ok(())
    }

    fn row_message(r: &rusqlite::Row) -> rusqlite::Result<ChatMessage> {
        Ok(ChatMessage {
            id: r.get("id")?,
            session_id: r.get("session_id")?,
            role: {
                let raw: String = r.get("role")?;
                serde_json::from_value(serde_json::Value::String(raw)).unwrap_or(MessageRole::User)
            },
            agent_id: r.get("agent_id")?,
            statements: serde_json::from_str(&r.get::<_, String>("statements")?)
                .unwrap_or_default(),
            created_at: r.get("created_at")?,
            turn: r.get("turn")?,
            token_usage: r
                .get::<_, Option<String>>("token_usage")?
                .and_then(|s| serde_json::from_str(&s).ok()),
            thinking: r.get("thinking")?,
            tool_calls: serde_json::from_str(&r.get::<_, String>("tool_calls")?)
                .unwrap_or_default(),
            steps: serde_json::from_str(&r.get::<_, String>("steps")?).unwrap_or_default(),
            attachments: r
                .get::<_, Option<String>>("attachments")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default(),
            last_message_preview: None,
            last_active_at: None,
        })
    }

    // 指令来源和inputHead不能沿用列表的容错解码：坏role不能变成User，坏JSON不能变为空正文。
    fn row_instruction_message(r: &rusqlite::Row) -> rusqlite::Result<ChatMessage> {
        fn decode<T: serde::de::DeserializeOwned>(raw: &str) -> rusqlite::Result<T> {
            serde_json::from_str(raw).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        }
        let role: String = r.get("role")?;
        Ok(ChatMessage {
            id: r.get("id")?,
            session_id: r.get("session_id")?,
            role: decode(&serde_json::to_string(&role).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?)?,
            agent_id: r.get("agent_id")?,
            statements: decode(&r.get::<_, String>("statements")?)?,
            created_at: r.get("created_at")?,
            turn: r.get("turn")?,
            token_usage: r
                .get::<_, Option<String>>("token_usage")?
                .map(|raw| decode(&raw))
                .transpose()?,
            thinking: r.get("thinking")?,
            tool_calls: decode(&r.get::<_, String>("tool_calls")?)?,
            steps: decode(&r.get::<_, String>("steps")?)?,
            attachments: decode(&r.get::<_, String>("attachments")?)?,
            last_message_preview: None,
            last_active_at: None,
        })
    }

    pub fn add_message(
        &self,
        session_id: &str,
        role: MessageRole,
        agent_id: Option<&str>,
        statements: Vec<Statement>,
    ) -> Result<ChatMessage> {
        self.add_message_with_turn(session_id, role, agent_id, statements, None)
    }

    /// SQLite后端的已认证原输入适配；同一任务局部permit与FsDb写入屏障共用，
    /// 不以role/origin替代宿主控制权，也不为旧消息自动回填指令。
    pub fn add_user_input(
        &self,
        context: &crate::command_service::CommandTransportContext,
        text: &str,
        origin: Option<&str>,
    ) -> Result<ChatMessage> {
        let session = context.session.as_deref().context("缺少原会话")?;
        let original = self.get_session(session)?.context("原会话不存在")?;
        let authority =
            crate::instruction_memory::authority::Authority::from_session(context, &original)?;
        crate::instruction_memory::authority::with_permit(authority, text, || {
            self.add_message(
                session,
                MessageRole::User,
                origin,
                vec![Statement::new(SpeechTag::要求, text)],
            )
        })?
    }

    /// 严格来源读取，不采用普通列表的损坏行过滤语义。
    fn instruction_messages(&self, session: &str) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock();
        Self::instruction_messages_conn(&conn, session)
    }

    fn instruction_messages_conn(conn: &Connection, session: &str) -> Result<Vec<ChatMessage>> {
        let mut statement =
            conn.prepare("SELECT * FROM messages WHERE session_id=?1 AND archived=0 ORDER BY seq")?;
        let rows = statement.query_map(rusqlite::params![session], |row| {
            Ok((
                row.get::<_, usize>("seq")?,
                Self::row_instruction_message(row)?,
            ))
        })?;
        let mut messages = Vec::new();
        let mut bytes = 0usize;
        let mut ids = std::collections::BTreeSet::new();
        for row in rows {
            let (seq, message) = row?;
            anyhow::ensure!(
                seq == messages.len() + 1 && !message.id.is_empty(),
                "SQLite原消息序号不连续或缺少身份"
            );
            bytes = bytes.saturating_add(serde_json::to_vec(&message)?.len());
            anyhow::ensure!(
                bytes <= 16 * 1024 * 1024
                    && message.session_id == session
                    && ids.insert(message.id.clone()),
                "SQLite指令原消息超过上限、归属错误或重复"
            );
            messages.push(message);
        }
        Ok(messages)
    }

    /// 与FsDb复用同一账本和来源验证；调用者仍须走上层命令审计，不因后端切换取得权限。
    pub fn instruction_memory_snapshot(
        &self,
        context: &crate::command_service::CommandTransportContext,
        history: bool,
    ) -> Result<serde_json::Value> {
        let session = context.session.as_deref().context("缺少原会话")?;
        anyhow::ensure!(
            !crate::media_delivery::sources::retired(&self.fsdb, session)?,
            "指令原会话已退役"
        );
        let original = self.get_session(session)?.context("原会话不存在")?;
        let authority =
            crate::instruction_memory::authority::Authority::from_session(context, &original)?;
        let service = crate::instruction_memory::InstructionStore::open_root(&self.root)?;
        let state = service.read(session, &authority.project)?;
        let mode = service.mode()?;
        let messages = self.instruction_messages(session)?;
        state.verify_sources(&messages)?;
        let head = crate::context_pruning::digest(
            &messages
                .iter()
                .map(|row| (&row.id, &row.role, &row.agent_id, &row.statements))
                .collect::<Vec<_>>(),
        )?;
        crate::instruction_memory::service::view_state(&state, &mode, head, history)
    }

    pub fn control_instruction_memory(
        &self,
        context: &crate::command_service::CommandTransportContext,
        request: &crate::instruction_memory::ControlRequest,
        limits: &crate::config::InstructionMemoryLimits,
    ) -> Result<serde_json::Value> {
        let session = context.session.as_deref().context("缺少原会话")?;
        let original = self.get_session(session)?.context("原会话不存在")?;
        let authority =
            crate::instruction_memory::authority::Authority::from_session(context, &original)?;
        let service = crate::instruction_memory::InstructionStore::open_root(&self.root)?;
        service
            .read(session, &authority.project)?
            .verify_sources(&self.instruction_messages(session)?)?;
        let manual = if let crate::instruction_memory::InstructionControl::Revise { text, .. } =
            &request.command
        {
            Some(crate::instruction_memory::model::revision_source(
                session, text,
            ))
        } else {
            None
        };
        service.control(
            &authority,
            request,
            |state| {
                let original = self.get_session(session)?.context("指令裁决原会话已删除")?;
                authority.check_current_session(&original)?;
                anyhow::ensure!(
                    !crate::media_delivery::sources::retired(&self.fsdb, session)?,
                    "指令裁决原会话已退役"
                );
                let messages = self.instruction_messages(session)?;
                state.verify_sources(&messages)?;
                crate::context_pruning::digest(
                    &messages
                        .iter()
                        .map(|row| (&row.id, &row.role, &row.agent_id, &row.statements))
                        .collect::<Vec<_>>(),
                )
            },
            manual.as_ref(),
            limits,
            |message| {
                self.persist_instruction_input(
                    message,
                    &authority,
                    crate::instruction_memory::service::InputPersistence::Append { durable: true },
                )
            },
        )?;
        self.instruction_memory_snapshot(context, true)
    }

    /// 带轮次号的消息落盘（与 fsdb 实现同口径）
    pub fn add_message_with_turn(
        &self,
        session_id: &str,
        role: MessageRole,
        agent_id: Option<&str>,
        statements: Vec<Statement>,
        turn: Option<usize>,
    ) -> Result<ChatMessage> {
        self.persist_message(crate::store::Store::new_message(
            session_id, role, agent_id, statements, turn,
        ))
    }

    fn persist_message(&self, msg: ChatMessage) -> Result<ChatMessage> {
        let msg = crate::store::redact_chat_message(msg);
        crate::instruction_memory::service::persist_message(
            &self.root,
            &msg,
            |authority, write| {
                // 与附件/退役统一为outbox→conn；删除释放outbox后才拿指令协调锁。
                if let Some(authority) = authority {
                    return self.persist_instruction_input(&msg, authority, write);
                }
                let _outbox = self.outbox_lock.lock();
                let mut conn = self.conn.lock();
                self.append_message(&mut conn, &msg, None)
            },
        )?;
        Ok(msg)
    }

    fn append_message(
        &self,
        conn: &mut Connection,
        message: &ChatMessage,
        authority: Option<&crate::instruction_memory::authority::Authority>,
    ) -> Result<()> {
        let session = &message.session_id;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::store::ensure_history_ready(&self.fsdb, session)?;
        anyhow::ensure!(
            !crate::media_delivery::sources::retired(&self.fsdb, session)?,
            "消息原会话已退役"
        );
        if let Some(authority) = authority {
            let original = Self::get_session_conn(&tx, session)?.context("可信输入原会话已删除")?;
            authority.check_current_session(&original)?;
            let rows = Self::instruction_messages_conn(&tx, session)?;
            anyhow::ensure!(
                serde_json::to_vec(&rows)?
                    .len()
                    .saturating_add(serde_json::to_vec(message)?.len())
                    <= 16 * 1024 * 1024,
                "SQLite可信输入超过完整读取上限"
            );
        }
        if let Some(turn) = message.turn {
            anyhow::ensure!(
                turn == Self::turns_conn(&tx, session)?.len() + 1,
                "SQLite原消息轮次已变化"
            );
        }
        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq),0)+1 FROM messages WHERE session_id=?1 AND archived=0",
            rusqlite::params![session],
            |row| row.get(0),
        )?;
        Self::insert_message_conn(&tx, session, seq, message, false)?;
        tx.commit()?;
        Ok(())
    }

    /// 指令协调锁→outbox→conn；只读幂等不会补写丢失原文或沿用旧宿主凭证。
    pub(crate) fn persist_instruction_input(
        &self,
        message: &ChatMessage,
        authority: &crate::instruction_memory::authority::Authority,
        write: crate::instruction_memory::service::InputPersistence,
    ) -> Result<()> {
        use crate::instruction_memory::service::{verify_existing_input, InputPersistence};
        let _outbox = self.outbox_lock.lock();
        let mut conn = self.conn.lock();
        let session = &message.session_id;
        anyhow::ensure!(
            !crate::media_delivery::sources::retired(&self.fsdb, session)?,
            "可信输入原会话已退役，未追加或补造原文"
        );
        let original = Self::get_session_conn(&conn, session)?.context("可信输入原会话已删除")?;
        authority.check_current_session(&original)?;
        authority.check_source(message)?;
        match write {
            InputPersistence::VerifyExisting => {
                let existing = conn.query_row(
                    "SELECT * FROM messages WHERE id=?1 AND session_id=?2 AND archived=0",
                    rusqlite::params![message.id, session],
                    Self::row_instruction_message,
                )?;
                verify_existing_input(message, &existing)
            }
            InputPersistence::Append { durable } => {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM messages WHERE id=?1",
                    rusqlite::params![message.id],
                    |row| row.get(0),
                )?;
                anyhow::ensure!(count == 0, "可信输入原消息已存在，不覆盖或重复追加");
                // FULL只强化此连接的持久保证，不把WAL checkpoint当作派生账本事务。
                if durable {
                    conn.execute_batch("PRAGMA synchronous=FULL;")?;
                }
                self.append_message(&mut conn, message, Some(authority))
            }
        }
    }

    /// 带过程数据的消息落盘(思维链 + 工具轨迹 + 有序步骤)
    // 与 fsdb 实现的 add_message_full 签名保持一致（各轨字段逐项透传）
    #[allow(clippy::too_many_arguments)]
    pub fn add_message_full(
        &self,
        session_id: &str,
        role: MessageRole,
        agent_id: Option<&str>,
        statements: Vec<Statement>,
        thinking: Option<String>,
        tool_calls: Vec<crate::round_trace::ToolCallRecord>,
        steps: Vec<crate::round_trace::TraceStep>,
    ) -> Result<ChatMessage> {
        // 轮次标注：与 fsdb 实现同口径（本轮号 = 最新快照 + 1）
        let turn = self
            .latest_turn_snapshot(session_id)?
            .map_or(0, |snapshot| snapshot.turn)
            .checked_add(1)
            .context("轮次耗尽")?;
        let mut msg =
            crate::store::Store::new_message(session_id, role, agent_id, statements, Some(turn));
        msg.thinking = thinking.filter(|s| !s.trim().is_empty());
        msg.tool_calls = tool_calls;
        msg.steps = steps;
        self.persist_message(msg)
    }

    /// 兼容旧记录调用；执行入口须处理checked回填的失败。
    pub fn attach_inbound(
        &self,
        session_id: &str,
        message_id: &str,
        items: Vec<crate::types::InboundAttachment>,
    ) {
        if self
            .attach_inbound_checked(session_id, message_id, items)
            .is_err()
        {
            eprintln!("[store] SQLite入站附件来源未能完整回填；不以丢失来源的缩略图冒充成功");
        }
    }

    pub fn attach_inbound_checked(
        &self,
        session_id: &str,
        message_id: &str,
        mut items: Vec<crate::types::InboundAttachment>,
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let _outbox = self.outbox_lock.lock();
        anyhow::ensure!(
            !crate::media_delivery::sources::retired(&self.fsdb, session_id)?,
            "原会话入站来源已退役，不能回填或恢复旧权"
        );
        anyhow::ensure!(self.get_session(session_id)?.is_some(), "入站原会话不存在");
        for item in &mut items {
            anyhow::ensure!(
                item.source_session
                    .as_deref()
                    .is_none_or(|source| source == session_id),
                "不能重新标记其他原会话附件"
            );
            item.source_session = Some(session_id.into());
        }
        let conn = self.conn.lock();
        conn.execute_batch("PRAGMA synchronous=FULL;")?;
        let original: String = conn.query_row(
            "SELECT attachments FROM messages WHERE session_id=?1 AND id=?2 AND role='user' AND archived=0",
            rusqlite::params![session_id, message_id], |row| row.get(0))?;
        let mut attachments: Vec<crate::types::InboundAttachment> =
            serde_json::from_str(&original)?;
        attachments.extend(items);
        let json = serde_json::to_string(&attachments)?;
        anyhow::ensure!(json.len() <= 16 * 1024 * 1024, "入站附件来源超过上限");
        let changed = conn.execute("UPDATE messages SET attachments=?3 WHERE session_id=?1 AND id=?2 AND attachments=?4 AND archived=0
            AND seq > (SELECT COALESCE(MAX(message_count),0) FROM turn_snapshots WHERE session_id=?1)",
            rusqlite::params![session_id, message_id, json, original])?;
        anyhow::ensure!(changed == 1, "入站原消息在回填期间变化");
        Ok(())
    }

    pub fn list_messages(&self, session_id: &str, limit: usize) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock();
        let lim: i64 = if limit == 0 { -1 } else { limit as i64 };
        let mut st = conn.prepare(
            "SELECT * FROM (SELECT * FROM messages WHERE session_id=?1 AND archived=0 ORDER BY seq DESC LIMIT ?2) ORDER BY seq ASC",
        )?;
        let rows = st.query_map(rusqlite::params![session_id, lim], Self::row_message)?;
        Ok(rows
            .filter_map(|r| r.ok())
            .map(crate::store::redact_chat_message)
            .collect())
    }

    /// 会话内容检索（与 FSDB 实现同口径）：标题 + 最近 200 条消息正文，
    /// 大小写不敏感；标题命中优先、同组按活跃时间倒序；每会话 ≤2 条片段。
    /// 当前运行时走 FSDB（`crate::store::Store`），此实现保持两存储 API 对等。
    pub fn search_sessions(&self, query: &str, limit: usize) -> Result<Vec<SessionSearchHit>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let q_lower = q.to_lowercase();
        let limit = limit.max(1);
        let mut hits: Vec<SessionSearchHit> = Vec::new();
        for s in self.list_sessions()? {
            let msgs = self.list_messages(&s.id, 200).unwrap_or_default();
            let title_match = s.title.to_lowercase().contains(&q_lower);
            let matched: Vec<&ChatMessage> = msgs
                .iter()
                .filter(|m| {
                    let text = crate::store::message_text(m);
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
                    let body = crate::store::message_text(m);
                    MessageSnippet {
                        message_id: m.id.clone(),
                        role: m.role,
                        text: crate::store::snippet_around(&body, &q_lower, 80),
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

    /// 截断活跃消息流:保留前 keep 条,被截断部分标记归档(可查)
    pub fn truncate_messages(&self, session_id: &str, keep: usize) -> Result<usize> {
        let mut connection = self.conn.lock();
        let conn =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::store::ensure_history_ready(&self.fsdb, session_id)?;
        anyhow::ensure!(
            Self::turns_conn(&conn, session_id)?
                .last()
                .is_none_or(|turn| turn.message_count <= keep),
            "不能单独截断已确认的SQLite轮次"
        );
        let dropped: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=?1 AND archived=0 AND seq>?2)",
            rusqlite::params![session_id, keep],
            |row| row.get(0),
        )?;
        if dropped {
            if let Some(history) = SqliteHistory::load(&conn, session_id)? {
                history.trim(&conn, &self.root, None, keep)?;
            }
        }
        let keep = i64::try_from(keep).context("截断游标越界")?;
        let n = conn.execute(
            "UPDATE messages SET archived=1 WHERE session_id=?1 AND archived=0 AND id NOT IN (
                SELECT id FROM messages WHERE session_id=?1 AND archived=0 ORDER BY seq ASC LIMIT ?2
            )",
            rusqlite::params![session_id, keep],
        )?;
        conn.commit()?;
        Ok(n)
    }

    pub fn list_archived_messages(&self, session_id: &str) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock();
        let mut st = conn.prepare(
            "SELECT * FROM messages WHERE session_id=?1 AND archived=1 ORDER BY seq ASC",
        )?;
        let rows = st.query_map(rusqlite::params![session_id], Self::row_message)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// 复制会话历史前缀(fork 用)
    pub fn copy_messages_prefix(
        &self,
        src_session: &str,
        dst_session: &str,
        keep: usize,
    ) -> Result<usize> {
        let projections = crate::context_pruning::ProjectionStore::open_root(&self.root)?;
        let instructions = crate::instruction_memory::InstructionStore::open_root(&self.root)?;
        let mut projection = projections.history();
        let mut instruction = instructions.history();
        let _outbox = self.outbox_lock.lock();
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for session in [src_session, dst_session] {
            crate::store::ensure_history_ready(&self.fsdb, session)?;
            anyhow::ensure!(
                !crate::media_delivery::sources::retired(&self.fsdb, session)?,
                "SQLite分支会话已退役"
            );
        }
        anyhow::ensure!(
            src_session != dst_session
                && Self::instruction_messages_conn(&tx, dst_session)?.is_empty()
                && Self::turns_conn(&tx, dst_session)?.is_empty(),
            "SQLite分支目标已有历史，不可覆盖"
        );
        let original = Self::instruction_messages_conn(&tx, src_session)?;
        let mut prefix = original
            .get(..keep)
            .context("SQLite分支所需原文不完整")?
            .to_vec();
        let history = SqliteHistory::load(&tx, dst_session)?.context("SQLite分支目标会话不存在")?;
        for (i, copy) in prefix.iter_mut().enumerate() {
            copy.id = new_id(); // SQLite 的消息主键跨会话唯一，不移动原会话的消息。
            copy.session_id = dst_session.to_owned();
            for attachment in &mut copy.attachments {
                if attachment.source_session.is_none() {
                    attachment.source_session = Some(src_session.into());
                }
            }
            Self::insert_message_conn(&tx, dst_session, (i + 1) as i64, copy, false)?;
        }
        let persisted = Self::instruction_messages_conn(&tx, dst_session)?;
        anyhow::ensure!(
            crate::context_pruning::digest(&persisted)? == crate::context_pruning::digest(&prefix)?,
            "SQLite分支前缀复制不完整"
        );
        let checkpoint =
            history.mark_copied(&tx, &self.root, src_session, &original, &persisted)?;
        if let Some(checkpoint) = checkpoint {
            let snapshot = checkpoint.snapshot.as_deref();
            let sources = &original[..keep];
            let mut instructions = instruction.prepare_restore(
                src_session,
                dst_session,
                checkpoint.project.as_deref(),
                snapshot,
                checkpoint.instruction.as_ref(),
                Some(sources),
            )?;
            let mut projections = projection.prepare_restore(
                src_session,
                dst_session,
                snapshot,
                checkpoint.projection.as_ref(),
            )?;
            // 先在原 ID 上验证时点与来源，随后才允许把检查点绑定给已读回的副本。
            if let Some(plan) = &mut instructions {
                plan.remap_copied_messages(sources, &persisted)?;
            }
            if let Some(plan) = &mut projections {
                plan.remap_copied_messages(sources, &persisted)?;
            }
            if instructions.is_some() || projections.is_some() {
                anyhow::ensure!(cfg!(unix), "当前平台不支持耐久跨文件分支");
                if let Some(project) = checkpoint.project.as_deref() {
                    crate::workspace::pinned(project)?;
                }
                crate::store::ensure_history_ready(&self.fsdb, src_session)?;
                crate::store::publish_history(
                    &self.fsdb,
                    dst_session,
                    "sqlite_fork",
                    checkpoint.turn,
                    || {
                        instruction.publish(instructions)?;
                        projection.publish(projections)?;
                        tx.commit()?;
                        Ok(())
                    },
                )?;
                return Ok(prefix.len());
            }
        }
        for session in [src_session, dst_session] {
            crate::store::ensure_history_ready(&self.fsdb, session)?;
        }
        tx.commit()?;
        Ok(prefix.len())
    }

    pub fn record_checkpoint_ref(&self, session_id: &str, date: &str, rel: &str) -> Result<()> {
        self.fsdb.append_line(
            "turn_checkpoints",
            session_id,
            &serde_json::json!({ "ref": format!("{date}/{rel}"), "at": now_iso() }),
        )
    }

    pub fn drain_checkpoint_refs(&self, session_id: &str) -> Result<Vec<String>> {
        let items: Vec<serde_json::Value> =
            self.fsdb.read_lines("turn_checkpoints", session_id, 0)?;
        if !items.is_empty() {
            self.fsdb
                .rewrite_lines::<serde_json::Value>("turn_checkpoints", session_id, &[])?;
        }
        Ok(items
            .into_iter()
            .filter_map(|v| v.get("ref").and_then(|r| r.as_str()).map(|s| s.to_string()))
            .collect())
    }

    pub fn insert_session(&self, session: &Session) -> Result<()> {
        let _guard = self.outbox_lock.lock();
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::store::ensure_history_ready(&self.fsdb, &session.id)?;
        anyhow::ensure!(
            !crate::media_delivery::sources::retired(&self.fsdb, &session.id)?,
            "SQLite已退役会话不能重用"
        );
        let exists = Self::get_session_conn(&tx, &session.id)?.is_some();
        if let Some(history) = SqliteHistory::load(&tx, &session.id)? {
            history.check_replacement(&tx, session)?;
        }
        Self::insert_session_conn(&tx, session)?;
        if !exists {
            SqliteHistory::register(&tx, session, false)?;
        }
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------- 任务图

    pub fn save_graph(&self, graph: &TaskGraph) -> Result<()> {
        let conn = self.conn.lock();
        let json = serde_json::to_string(graph)?;
        conn.execute(
            "INSERT OR REPLACE INTO graphs(session_id, graph, updated_at) VALUES(?1,?2,?3)",
            rusqlite::params![graph.session_id, json, now_iso()],
        )?;
        // 历史留痕(幂等:以图 id 去重)
        let known: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM graph_history WHERE session_id=?1 AND graph_id=?2",
                rusqlite::params![graph.session_id, graph.id],
                |r| r.get::<_, i64>(0),
            )
            .map(|c| c > 0)
            .unwrap_or(false);
        if !known {
            conn.execute(
                "INSERT INTO graph_history(session_id, graph_id, graph, created_at) VALUES(?1,?2,?3,?4)",
                rusqlite::params![graph.session_id, graph.id, json, now_iso()],
            )?;
        }
        Ok(())
    }

    pub fn latest_graph(&self, session_id: &str) -> Result<Option<TaskGraph>> {
        let conn = self.conn.lock();
        let json: Option<String> = conn
            .query_row(
                "SELECT graph FROM graphs WHERE session_id=?1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .ok();
        Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
    }

    // ------------------------------------------------- 回流与证据

    pub fn add_sync_report(&self, report: &SyncReport) -> Result<String> {
        let id = new_id();
        let mut value = serde_json::to_value(report)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("id".into(), serde_json::json!(id));
            obj.insert("createdAt".into(), serde_json::json!(now_iso()));
        }
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO sync_reports(id,node_id,session_id,execution_id,report,created_at)
             VALUES(?1,?2,NULL,NULL,?3,?4)",
            rusqlite::params![id, report.task_node_id, value.to_string(), now_iso()],
        )?;
        Ok(id)
    }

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
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO sync_reports(id,node_id,session_id,execution_id,report,created_at)
             VALUES(?1,?2,?3,?4,?5,?6)",
            rusqlite::params![
                id,
                report.task_node_id,
                session_id,
                execution_id,
                value.to_string(),
                now_iso()
            ],
        )?;
        Ok(id)
    }

    /// 节点最新回流(断点续跑回填用)
    pub fn sync_report_of_node(&self, node_id: &str) -> Result<Option<SyncReport>> {
        let v = self.report_for_node(node_id)?;
        Ok(v.and_then(|v| serde_json::from_value(v).ok()))
    }

    pub fn report_for_node(&self, node_id: &str) -> Result<Option<serde_json::Value>> {
        let conn = self.conn.lock();
        let json: Option<String> = conn
            .query_row(
                "SELECT report FROM sync_reports WHERE node_id=?1 ORDER BY created_at DESC LIMIT 1",
                rusqlite::params![node_id],
                |r| r.get(0),
            )
            .ok();
        Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
    }

    pub fn report_for_node_scoped(
        &self,
        session_id: &str,
        execution_id: &str,
        node_id: &str,
    ) -> Result<Option<serde_json::Value>> {
        let conn = self.conn.lock();
        let json: Option<String> = conn
            .query_row(
                "SELECT report FROM sync_reports
                 WHERE session_id=?1 AND execution_id=?2 AND node_id=?3
                 ORDER BY created_at DESC LIMIT 1",
                rusqlite::params![session_id, execution_id, node_id],
                |r| r.get(0),
            )
            .ok();
        Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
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
            self.fsdb.append_line("evidence", session_id, &value)?;
        }
        Ok(())
    }

    pub fn list_evidence(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        self.fsdb.read_lines("evidence", session_id, 0)
    }

    pub fn list_evidence_complete(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        crate::learning_candidates::validate_evidence_ledger(
            session_id,
            self.fsdb
                .read_lines_complete_bounded("evidence", session_id, 4 * 1024 * 1024)?,
        )
    }

    // ------------------------------------------------- 工具审计(SQLite)

    pub fn audit_tool(
        &self,
        agent_id: &str,
        tool: &str,
        args: &serde_json::Value,
        result_summary: &str,
        duration_ms: u64,
    ) -> Result<()> {
        let args = crate::tools::redact_json(args);
        let result_summary = crate::tools::redact_str(result_summary);
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO tool_audit(id,agent_id,tool,args,result_summary,duration_ms,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            rusqlite::params![new_id(), agent_id, tool, args.to_string(), result_summary, duration_ms as i64, now_iso()],
        )?;
        // 容量裁剪:每 agent 超上限保留最近一半
        conn.execute(
            "DELETE FROM tool_audit WHERE agent_id=?1 AND id NOT IN (
                SELECT id FROM tool_audit WHERE agent_id=?1 ORDER BY created_at DESC LIMIT ?2
            )",
            rusqlite::params![agent_id, (MAX_AUDIT_ROWS / 2) as i64],
        )?;
        Ok(())
    }

    pub fn list_tool_audit(&self, agent_id: &str, limit: usize) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn.lock();
        let mut st = conn.prepare(
            "SELECT args, result_summary, duration_ms, created_at, agent_id, tool, id FROM tool_audit
             WHERE agent_id=?1 ORDER BY created_at DESC LIMIT ?2",
        )?;
        let rows = st.query_map(rusqlite::params![agent_id, limit as i64], |r| {
            Ok(serde_json::json!({
                "agentId": r.get::<_, String>("agent_id")?,
                "tool": r.get::<_, String>("tool")?,
                "args": serde_json::from_str::<serde_json::Value>(&r.get::<_, String>("args").unwrap_or_default()).unwrap_or_default(),
                "resultSummary": r.get::<_, String>("result_summary")?,
                "durationMs": r.get::<_, i64>("duration_ms")?,
                "createdAt": r.get::<_, String>("created_at")?,
                "id": r.get::<_, String>("id")?,
            }))
        })?;
        Ok(rows
            .filter_map(|r| r.ok())
            .map(|entry| crate::tools::redact_json(&entry))
            .collect())
    }

    /// 跨个体聚合的工具审计查询(agent/tool 过滤,时间倒序,limit 封顶)
    pub fn list_tool_audit_filtered(
        &self,
        agent: Option<&str>,
        tool: Option<&str>,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn.lock();
        let mut st = conn.prepare(
            "SELECT args, result_summary, duration_ms, created_at, agent_id, tool, id FROM tool_audit
             ORDER BY created_at DESC LIMIT 5000",
        )?;
        let mut all: Vec<serde_json::Value> = st
            .query_map([], |r| {
                Ok(serde_json::json!({
                    "agentId": r.get::<_, String>("agent_id")?,
                    "tool": r.get::<_, String>("tool")?,
                    "args": serde_json::from_str::<serde_json::Value>(&r.get::<_, String>("args").unwrap_or_default()).unwrap_or_default(),
                    "resultSummary": r.get::<_, String>("result_summary")?,
                    "durationMs": r.get::<_, i64>("duration_ms")?,
                    "createdAt": r.get::<_, String>("created_at")?,
                    "id": r.get::<_, String>("id")?,
                }))
            })?
            .filter_map(|r| r.ok())
            .map(|entry| crate::tools::redact_json(&entry))
            .collect();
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
        all.truncate(limit);
        Ok(all)
    }

    // ------------------------------------------------- 用量台账(SQLite)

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
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO usage(id,session_id,prompt_tokens,completion_tokens,model,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
            rusqlite::params![new_id(), session_id, prompt_tokens as i64, completion_tokens as i64, model, now_iso()],
        )?;
        Ok(())
    }

    pub fn usage_total(&self, session_id: &str) -> (u64, u64, usize) {
        let conn = self.conn.lock();
        let Ok(mut st) = conn.prepare(
            "SELECT COALESCE(SUM(prompt_tokens),0), COALESCE(SUM(completion_tokens),0), COUNT(*)
             FROM usage WHERE session_id=?1",
        ) else {
            return (0, 0, 0);
        };
        st.query_row(rusqlite::params![session_id], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as usize,
            ))
        })
        .unwrap_or((0, 0, 0))
    }

    pub fn usage_recent(&self, session_id: &str, limit: usize) -> Vec<serde_json::Value> {
        let conn = self.conn.lock();
        let Ok(mut st) = conn.prepare(
            "SELECT prompt_tokens, completion_tokens, model, created_at FROM usage
             WHERE session_id=?1 ORDER BY created_at DESC LIMIT ?2",
        ) else {
            return Vec::new();
        };
        st.query_map(rusqlite::params![session_id, limit as i64], |r| {
            Ok(serde_json::json!({
                "promptTokens": r.get::<_, i64>(0)?,
                "completionTokens": r.get::<_, i64>(1)?,
                "model": r.get::<_, String>(2)?,
                "createdAt": r.get::<_, String>(3)?,
            }))
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    // ------------------------------------------------- 事件溯源(FsDb,B1 保留)

    pub fn append_event(&self, env: &Envelope) -> Result<()> {
        let mut safe = env.clone();
        safe.payload = crate::tools::redact_observation(&safe.payload);
        self.fsdb.append_line("events", &safe.session_id, &safe)
    }

    pub fn list_events(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        self.fsdb
            .read_lines::<serde_json::Value>("events", session_id, 0)
            .map(|events| {
                events
                    .iter()
                    .map(crate::tools::redact_observation)
                    .collect()
            })
    }

    // ------------------------------------------------- 执行审批(FsDb,B1 保留)

    pub fn add_approval(&self, req: &ApprovalRequest) -> Result<()> {
        self.fsdb.put("approvals", &req.id, req)
    }

    pub fn get_approval(&self, id: &str) -> Result<Option<ApprovalRequest>> {
        self.fsdb.get("approvals", id)
    }

    pub fn update_approval(&self, req: &ApprovalRequest) -> Result<()> {
        self.fsdb.put("approvals", &req.id, req)
    }

    /// 按组列出会话
    pub fn list_sessions_in_group(&self, group_id: &str) -> Result<Vec<Session>> {
        let conn = self.conn.lock();
        // 组内主列表不含归档态
        let mut st = conn.prepare(
            "SELECT * FROM sessions WHERE group_id=?1 AND archived_at IS NULL ORDER BY updated_at DESC LIMIT 200",
        )?;
        let rows = st.query_map(rusqlite::params![group_id], Self::row_session)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// 删除会话及其派生数据(SQLite 侧 + FsDb 侧)
    pub fn delete_session(&self, id: &str) -> Result<()> {
        {
            let _guard = self.outbox_lock.lock();
            crate::store::ensure_history_ready(&self.fsdb, id)?;
            crate::media_delivery::sources::retire(&self.fsdb, id)?;
        }
        crate::instruction_memory::InstructionStore::open_root(&self.root)?.delete_session(id)?;
        let mut connection = self.conn.lock();
        let conn =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        conn.execute("INSERT INTO meta(k,v) SELECT 'retired-turn:' || id,session_id FROM turn_snapshots WHERE session_id=?1", [id])?;
        conn.execute("DELETE FROM sessions WHERE id=?1", rusqlite::params![id])?;
        conn.execute(
            "DELETE FROM messages WHERE session_id=?1",
            rusqlite::params![id],
        )?;
        conn.execute(
            "DELETE FROM graphs WHERE session_id=?1",
            rusqlite::params![id],
        )?;
        conn.execute(
            "DELETE FROM graph_history WHERE session_id=?1",
            rusqlite::params![id],
        )?;
        conn.execute(
            "DELETE FROM turn_snapshots WHERE session_id=?1",
            rusqlite::params![id],
        )?;
        conn.execute("DELETE FROM completion_sources WHERE session_id=?1", [id])?;
        conn.execute(
            "DELETE FROM meta WHERE k IN ('turn-head:' || ?1, 'completion-head:' || ?1)",
            [id],
        )?;
        conn.commit()?;
        drop(connection);
        // FsDb 侧(本批次保留的集合)
        for (col, key) in [("events", id), ("evidence", id), ("turn_checkpoints", id)] {
            let _ = self.fsdb.delete(col, key);
        }
        Ok(())
    }

    pub fn list_approvals(
        &self,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ApprovalRequest>> {
        let mut list: Vec<ApprovalRequest> = self.fsdb.list("approvals")?;
        if let Some(s) = status {
            list.retain(|r| r.status == s);
        }
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        list.truncate(limit);
        Ok(list)
    }

    // ------------------------------------------------- 轮次快照(SQLite)

    fn put_snapshot_conn(conn: &Connection, snap: &TurnSnapshot) -> anyhow::Result<()> {
        conn.execute(
            "INSERT INTO turn_snapshots(id,session_id,turn,message_count,checkpoint_ids,prompt_tokens,completion_tokens,status,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                snap.id,
                snap.session_id,
                snap.turn,
                snap.message_count,
                serde_json::to_string(&snap.checkpoint_ids)?,
                snap.prompt_tokens,
                snap.completion_tokens,
                snap.status,
                snap.created_at,
            ],
        )?;
        Ok(())
    }

    fn row_snapshot(r: &rusqlite::Row) -> rusqlite::Result<TurnSnapshot> {
        Ok(TurnSnapshot {
            id: r.get("id")?,
            session_id: r.get("session_id")?,
            turn: r.get("turn")?,
            message_count: r.get("message_count")?,
            checkpoint_ids: serde_json::from_str(&r.get::<_, String>("checkpoint_ids")?).map_err(
                |error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        4,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                },
            )?,
            prompt_tokens: r.get("prompt_tokens")?,
            completion_tokens: r.get("completion_tokens")?,
            status: r.get("status")?,
            created_at: r.get("created_at")?,
        })
    }

    pub fn put_turn_snapshot(&self, snap: &TurnSnapshot) -> Result<()> {
        let generated = crate::store::validate_snapshot(snap)?;
        let projection = crate::context_pruning::ProjectionStore::open_root(&self.root)?;
        let instruction = crate::instruction_memory::InstructionStore::open_root(&self.root)?;
        let mut projection = projection.history();
        let mut instruction = instruction.history();
        let _outbox = self.outbox_lock.lock();
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let session = &snap.session_id;
        crate::store::ensure_history_ready(&self.fsdb, session)?;
        anyhow::ensure!(
            !crate::media_delivery::sources::retired(&self.fsdb, session)?,
            "SQLite原会话已退役"
        );
        let retired: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE k='retired-turn:' || ?1)",
            [&snap.id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(!retired, "SQLite已裁剪的轮次身份不可复用");
        let mut previous = Self::turns_conn(&tx, session)?;
        let mut history = SqliteHistory::load(&tx, session)?;
        if let Some(last) = previous.last() {
            anyhow::ensure!(
                generated || !crate::store::validate_snapshot(last)?,
                "SQLite受管历史不得降级"
            );
        }
        let source = Self::get_session_conn(&tx, session)?;
        let rows = Self::instruction_messages_conn(&tx, session)?;
        if generated {
            anyhow::ensure!(
                source.as_ref().is_some_and(|s| s.archived_at.is_none())
                    && rows.len() == snap.message_count,
                "SQLite原会话或消息游标不符"
            );
        }
        let instructions = source
            .and_then(|s| s.workspace)
            .map(|project| instruction.prepare_checkpoint(session, &project, &snap.id, Some(&rows)))
            .transpose()?
            .flatten();
        let projections = projection.prepare_checkpoint(session, &snap.id)?;
        if let Some(history) = &mut history {
            if history.append(
                &self.root,
                &rows,
                snap,
                instructions.as_ref().map(|plan| plan.hash()),
                projections.as_ref().map(|plan| plan.hash()),
            )? {
                return Ok(());
            }
        }
        anyhow::ensure!(
            previous.len() < 8192
                && snap.turn == previous.len() + 1
                && previous
                    .last()
                    .is_none_or(|last| last.message_count <= snap.message_count),
            "SQLite轮次不连续或游标倒退"
        );
        Self::put_snapshot_conn(&tx, snap)?;
        if let Some(history) = history {
            history.publish_snapshot(&tx, snap)?;
        }
        previous.push(snap.clone());
        Self::save_turn_head(&tx, session, &previous)?;
        crate::store::ensure_history_ready(&self.fsdb, session)?;
        if instructions.is_some() || projections.is_some() {
            anyhow::ensure!(cfg!(unix), "当前平台不支持耐久跨文件检查点");
            // 预检和 SQL 拒绝在副本发布前回滚。跨数据库/文件发布一旦开始则须保留待核验标记。
            return crate::store::publish_history(
                &self.fsdb,
                session,
                "sqlite_snapshot",
                snap.turn,
                || {
                    instruction.publish_checkpoint(session, instructions)?;
                    projection.publish_checkpoint(session, projections)?;
                    tx.commit()?;
                    Ok(())
                },
            );
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_turn_snapshots(&self, session_id: &str) -> Result<Vec<TurnSnapshot>> {
        crate::store::ensure_history_ready(&self.fsdb, session_id)?;
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let turns = Self::turns_conn(&tx, session_id)?;
        crate::store::ensure_history_ready(&self.fsdb, session_id)?;
        Ok(turns)
    }

    fn save_turn_head(conn: &Connection, session: &str, turns: &[TurnSnapshot]) -> Result<()> {
        anyhow::ensure!(
            serde_json::to_vec(turns)?.len() <= 64 * 1024 * 1024,
            "SQLite完整快照超限"
        );
        let manifest = crate::context_pruning::digest(&(session, turns))?;
        conn.execute(
            "INSERT OR REPLACE INTO meta(k,v) VALUES('turn-head:' || ?1,?2)",
            rusqlite::params![session, manifest],
        )?;
        Ok(())
    }

    fn turns_conn(conn: &Connection, session_id: &str) -> Result<Vec<TurnSnapshot>> {
        let mut st = conn.prepare(
            "SELECT * FROM turn_snapshots WHERE session_id=?1 ORDER BY turn ASC, created_at ASC LIMIT 8193",
        )?;
        let rows = st.query_map(rusqlite::params![session_id], Self::row_snapshot)?;
        let turns = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        anyhow::ensure!(turns.len() <= 8192, "SQLite轮次快照超限");
        let mut generated = false;
        for (index, turn) in turns.iter().enumerate() {
            let managed = crate::store::validate_snapshot(turn)?;
            anyhow::ensure!(!generated || managed, "SQLite受管历史已降级");
            generated |= managed;
            anyhow::ensure!(turn.turn == index + 1, "SQLite轮次重复或缺失");
        }
        anyhow::ensure!(
            turns
                .windows(2)
                .all(|pair| pair[0].message_count <= pair[1].message_count),
            "SQLite游标倒退"
        );
        let manifest: Option<String> = conn
            .query_row(
                "SELECT v FROM meta WHERE k='turn-head:' || ?1",
                [session_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(manifest) = manifest {
            anyhow::ensure!(
                manifest == crate::context_pruning::digest(&(session_id, &turns))?,
                "SQLite轮次清单不符"
            );
        } else {
            anyhow::ensure!(!generated, "SQLite轮次清单丢失");
        }
        Ok(turns)
    }

    pub fn latest_turn_snapshot(&self, session_id: &str) -> Result<Option<TurnSnapshot>> {
        Ok(self.list_turn_snapshots(session_id)?.pop())
    }

    fn retire_snapshots(conn: &Connection, session_id: &str, kept: &[TurnSnapshot]) -> Result<()> {
        let turn = i64::try_from(kept.len()).context("SQLite裁剪轮号越界")?;
        conn.execute("INSERT INTO meta(k,v) SELECT 'retired-turn:' || id,session_id FROM turn_snapshots WHERE session_id=?1 AND turn>?2",
            rusqlite::params![session_id, turn])?;
        conn.execute(
            "DELETE FROM turn_snapshots WHERE session_id=?1 AND turn>?2",
            rusqlite::params![session_id, turn],
        )?;
        Self::save_turn_head(conn, session_id, kept)
    }

    pub fn prune_turn_snapshots_after(&self, session_id: &str, upto_turn: usize) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::store::ensure_history_ready(&self.fsdb, session_id)?;
        let mut previous = Self::turns_conn(&tx, session_id)?;
        if upto_turn >= previous.len() {
            return Ok(());
        }
        previous.truncate(upto_turn);
        if let Some(history) = SqliteHistory::load(&tx, session_id)? {
            let keep = previous.last().map_or(0, |snap| snap.message_count);
            history.trim(&tx, &self.root, Some(upto_turn), keep)?;
        }
        Self::retire_snapshots(&tx, session_id, &previous)?;
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------- 以下集合本批次保留 FsDb

    pub fn put_identity(&self, identity: &UserIdentity) -> Result<()> {
        self.fsdb.put("identities", &identity.id, identity)
    }

    pub fn get_identity(&self, channel: &str, external_id: &str) -> Result<Option<UserIdentity>> {
        self.fsdb
            .get("identities", &format!("{channel}:{external_id}"))
    }

    pub fn get_identity_by_id(&self, id: &str) -> Result<Option<UserIdentity>> {
        self.fsdb.get("identities", id)
    }

    pub fn list_identities(&self) -> Result<Vec<UserIdentity>> {
        let mut list: Vec<UserIdentity> = self.fsdb.list("identities")?;
        list.sort_by(|a, b| b.paired_at.cmp(&a.paired_at));
        Ok(list)
    }

    pub fn delete_identity(&self, id: &str) -> Result<()> {
        self.fsdb.delete("identities", id)
    }

    pub fn outbox_push(
        &self,
        session_id: &str,
        kind: &str,
        path: &str,
        caption: &str,
    ) -> Result<()> {
        let _guard = self.outbox_lock.lock();
        let session = self
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("没有原会话，不能登记媒体来源"))?;
        anyhow::ensure!(session.id == session_id, "原会话引用不匹配");
        crate::media_delivery::sources::push(
            &self.fsdb,
            session_id,
            Some(&session),
            kind,
            path,
            caption,
        )
    }

    pub fn outbox_drain(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        let _guard = self.outbox_lock.lock();
        crate::media_delivery::sources::drain(&self.fsdb, session_id)
    }

    pub fn outbox_snapshot(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        let _guard = self.outbox_lock.lock();
        crate::media_delivery::sources::snapshot(&self.fsdb, session_id)
    }

    pub fn media_artifact_sources(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        let _guard = self.outbox_lock.lock();
        crate::media_delivery::sources::inventory(&self.fsdb, session_id)
    }

    pub fn outbox_drain_with_children(&self, session_id: &str) -> Result<Vec<serde_json::Value>> {
        self.outbox_drain(session_id)
    }

    pub fn put_session_origin(
        &self,
        session_id: &str,
        external_id: &str,
        role: &str,
    ) -> Result<()> {
        self.fsdb.put(
            "session_origins",
            session_id,
            &serde_json::json!({ "externalId": external_id, "role": role }),
        )
    }

    pub fn get_session_origin(&self, session_id: &str) -> Result<Option<(String, String)>> {
        let v: Option<serde_json::Value> = self.fsdb.get("session_origins", session_id)?;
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

    pub fn put_pairing_code(&self, code: &PairingCode) -> Result<()> {
        self.fsdb.put("pairing_codes", &code.code, code)
    }

    pub fn get_pairing_code(&self, code: &str) -> Result<Option<PairingCode>> {
        self.fsdb.get("pairing_codes", code)
    }

    pub fn list_pairing_codes(&self) -> Result<Vec<PairingCode>> {
        let mut list: Vec<PairingCode> = self.fsdb.list("pairing_codes")?;
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(list)
    }

    pub fn consume_pairing_code(&self, code: &str) -> Result<Option<PairingCode>> {
        match self.fsdb.get::<PairingCode>("pairing_codes", code)? {
            Some(c) => {
                self.fsdb.delete("pairing_codes", code)?;
                Ok(Some(c))
            }
            None => Ok(None),
        }
    }

    /// 显式删除配对码（控制台撤销 / 过期码清理；幂等：不存在也 Ok）
    pub fn delete_pairing_code(&self, code: &str) -> Result<()> {
        self.fsdb.delete("pairing_codes", code)
    }

    // ---------------------------------------------------------------- 通道聊天流（chat flow）

    pub fn put_channel_flow(&self, flow: &ChannelFlow) -> Result<()> {
        crate::store::channel_flow::with_flow(&self.flow_locks, &self.fsdb, &flow.id, |mutation| {
            mutation.put(flow)
        })
    }

    pub fn get_channel_flow(&self, id: &str) -> Result<Option<ChannelFlow>> {
        crate::store::channel_flow::read(&self.fsdb, id)
    }

    /// SQLite的流仍在同根FsDb中；授权读取同样核对原始元组，而非只比拼接id。
    pub fn get_channel_flow_for(&self, channel: &str, chat: &str) -> Result<Option<ChannelFlow>> {
        crate::store::channel_flow::read_for(&self.fsdb, channel, chat)
    }

    pub fn list_channel_flows(&self, channel: Option<&str>) -> Result<Vec<ChannelFlow>> {
        let mut list: Vec<ChannelFlow> = self.fsdb.list("channel_flows")?;
        if let Some(c) = channel {
            list.retain(|f| f.channel_id == c);
        }
        list.sort_by(|a, b| b.last_active_at.cmp(&a.last_active_at));
        Ok(list)
    }

    pub fn delete_channel_flow(&self, id: &str) -> Result<()> {
        crate::store::channel_flow::with_flow(&self.flow_locks, &self.fsdb, id, |mutation| {
            mutation.delete()
        })
    }

    pub fn put_event_trigger(&self, trigger: &EventTrigger) -> Result<()> {
        self.fsdb.put("event_triggers", &trigger.id, trigger)
    }

    pub fn get_event_trigger(&self, id: &str) -> Result<Option<EventTrigger>> {
        self.fsdb.get("event_triggers", id)
    }

    pub fn list_event_triggers(&self, kind: Option<&str>) -> Result<Vec<EventTrigger>> {
        let mut list: Vec<EventTrigger> = self.fsdb.list("event_triggers")?;
        if let Some(k) = kind {
            list.retain(|t| t.kind == k);
        }
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(list)
    }

    pub fn delete_event_trigger(&self, id: &str) -> Result<()> {
        self.fsdb.delete("event_triggers", id)
    }
}

#[cfg(test)]
mod store_tests {
    use super::*;
    use crate::store::Store;

    fn test_store() -> Store {
        let dir = std::env::temp_dir().join(format!("exm-store-{}", uuid::Uuid::new_v4()));
        Store::open(&dir).expect("打开测试存储失败")
    }

    fn sqlite_test_store() -> SqliteStore {
        let dir = std::env::temp_dir().join(format!("exm-sqlite-{}", uuid::Uuid::new_v4()));
        SqliteStore::open(&dir).expect("打开测试 SQLite 存储失败")
    }

    #[test]
    fn sqlite原生流写入与同根_store复合操作共锁_安全化冲突和元组歧义均拒绝() {
        let root = std::env::temp_dir().join(format!("sqlite-flow-lock-{}", new_id()));
        let native = Store::open(&root).unwrap();
        let sqlite = SqliteStore::open(root.join(".")).unwrap();
        let flow = ChannelFlow {
            id: crate::Core::flow_id("account", "chat:one"),
            channel_id: "account".into(),
            chat_key: "chat:one".into(),
            active_session: None,
            display_name: "原流".into(),
            is_group: false,
            last_message: String::new(),
            last_active_at: String::new(),
            created_at: now_iso(),
        };
        native.with_channel_flow(&flow.id, |mutation| {
            let lock = sqlite
                .flow_locks
                .lock()
                .get(&crate::fsdb::sanitize(&flow.id))
                .cloned()
                .unwrap();
            assert!(
                lock.try_lock().is_none(),
                "SQLite直写须等待同根Store已持有的确切流锁"
            );
            mutation.put(&flow).unwrap();
        });
        let mut updated = flow.clone();
        updated.display_name = "SQLite原生更新".into();
        sqlite.put_channel_flow(&updated).unwrap();
        assert_eq!(
            native
                .get_channel_flow_for("account", "chat:one")
                .unwrap()
                .unwrap()
                .display_name,
            updated.display_name
        );
        let conflicting = ChannelFlow {
            id: crate::Core::flow_id("account", "chat_one"),
            chat_key: "chat_one".into(),
            ..flow.clone()
        };
        assert!(sqlite.put_channel_flow(&conflicting).is_err());
        assert!(sqlite.get_channel_flow(&conflicting.id).is_err());
        assert!(sqlite.delete_channel_flow(&conflicting.id).is_err());
        assert!(
            sqlite.get_channel_flow_for("account:chat", "one").is_err(),
            "相同拼接id不能授予另一原元组读取权"
        );
        sqlite.delete_channel_flow(&flow.id).unwrap();
        assert!(native.get_channel_flow(&flow.id).unwrap().is_none());
        drop(sqlite);
        drop(native);
        std::fs::remove_dir_all(root).unwrap();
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
    fn sqlite回流索引_会话执行轮次和节点三重隔离() {
        let store = sqlite_test_store();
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
    fn sqlite旧回流没有上下文时不猜测归属() {
        let store = sqlite_test_store();
        store.add_sync_report(&sync_report("T1", "legacy")).unwrap();
        assert!(store
            .sync_report_of_node_scoped("session-a", "exec-1", "T1")
            .unwrap()
            .is_none());
    }

    #[test]
    fn sqlite恢复回读_作用域回流保留真实证据阻塞和产物() {
        let store = sqlite_test_store();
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
    fn sqlite滚动摘要持久化稳定消息游标() {
        let store = sqlite_test_store();
        let session = store.create_session("压缩游标", "exmachina").unwrap();
        store
            .update_compaction_cursor(&session.id, "摘要", 520, Some("message-520"))
            .unwrap();

        let loaded = store.get_session(&session.id).unwrap().unwrap();
        assert_eq!(loaded.rolling_summary.as_deref(), Some("摘要"));
        assert_eq!(loaded.summary_upto, Some(520));
        assert_eq!(loaded.summary_cursor.as_deref(), Some("message-520"));

        // 旧调用用于清空/兼容更新时必须同时清除稳定游标。
        store.update_compaction(&session.id, "", 0).unwrap();
        let cleared = store.get_session(&session.id).unwrap().unwrap();
        assert_eq!(cleared.summary_cursor, None);
    }

    /// 检索（sqlite 同口径）：正文大小写不敏感命中、空查询无结果
    #[test]
    fn 检索_sqlite同口径() {
        let store = sqlite_test_store();
        let a = store.create_session("部署方案", "exmachina").unwrap();
        store
            .add_message(
                &a.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, "Kubernetes 滚动发布")],
            )
            .unwrap();
        let hits = store.search_sessions("kubernetes", 20).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, a.id);
        assert!(!hits[0].snippets.is_empty());
        assert!(store.search_sessions("   ", 20).unwrap().is_empty());
    }

    #[test]
    fn 轮次快照_增查裁剪() {
        let store = sqlite_test_store();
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
}
