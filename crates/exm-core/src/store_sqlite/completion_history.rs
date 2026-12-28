//! SQLite 自己持有来源、快照依据和周期。SQL 事务是单库的发布边界，
//! 只有同时发布指令或投影文件时才需要跨文件恢复屏障。
use super::*;
#[cfg(test)]
use crate::store::completed_exchange::ExchangeStart;
use crate::{
    compaction::progress::{
        CompactionCycleProgress, CompletedSnapshot, CompletionHistory,
        CompletionHistoryUnavailable, CompletionScope,
    },
    context_pruning::digest,
    store::{
        completed_exchange::{self, CompletedExchange, EvidenceRows},
        cycle::{self, CycleState},
        session_binding, BranchBase,
    },
};
use anyhow::ensure;
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    New,
    Existing,
    Copied,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Source {
    version: u16,
    generation: String,
    binding: String,
    lineage: Option<String>,
    origin: Origin,
    cycle: Option<CycleState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<BranchBase>,
}

impl Source {
    fn domain(&self) -> Result<String> {
        digest(&("sqlite-history-v1", &self.binding, &self.generation))
    }
}

/// 每个新受管快照都封存原文前缀。没有完成依据的合法快照也有 seal，旧行保持 NULL。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Seal {
    prefix: String,
    completed: Option<CompletedExchange>,
    cycle: Option<CycleState>,
    instruction: Option<String>,
    projection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<SummaryAtTurn>,
    // Also identifies checkpoints which capture the full summary, including
    // an explicitly empty one. Legacy seals have neither this field nor proof
    // that an absent summary was actually empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ledger: Option<SessionLedger>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SummaryAtTurn {
    text: Option<String>,
    upto: Option<usize>,
    cursor: Option<String>,
}

impl SummaryAtTurn {
    fn capture(source: &Session) -> Option<Self> {
        (source.rolling_summary.is_some()
            || source.summary_upto.is_some()
            || source.summary_cursor.is_some())
        .then(|| Self {
            text: source.rolling_summary.clone(),
            upto: source.summary_upto,
            cursor: source.summary_cursor.clone(),
        })
    }

    fn restore(saved: Option<&Self>, target: &mut Session) {
        target.rolling_summary = saved.and_then(|value| value.text.clone());
        target.summary_upto = saved.and_then(|value| value.upto);
        target.summary_cursor = saved.and_then(|value| value.cursor.clone());
    }
}

/// 分支必须核对选定轮次的独立检查点。外层 None 表示旧快照没有 seal，
/// 内层 None 表示该时点已经明确证明没有对应记录。
pub(super) struct ForkCheckpoint {
    pub(super) turn: usize,
    pub(super) project: Option<String>,
    pub(super) snapshot: Option<String>,
    pub(super) instruction: Option<Option<String>>,
    pub(super) projection: Option<Option<String>>,
}

pub(super) struct SqliteHistory {
    session: Session,
    source: Source,
    turns: Vec<TurnSnapshot>,
    seals: Vec<Option<Seal>>,
}

fn uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

impl SqliteHistory {
    /// 只在第一次启用本格式时为已存在会话登记新的 SQLite 来源。
    /// 不补写快照、完成依据或周期，不把空的旧库会话认作新会话。
    pub(super) fn upgrade_sources(conn: &Connection) -> Result<()> {
        let version: Option<String> = conn
            .query_row(
                "SELECT v FROM meta WHERE k='completion-schema'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(version) = version {
            ensure!(version == "1", "SQLite完成历史格式不受支持，不自动改写");
            return Ok(());
        }
        let started: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM completion_sources) OR EXISTS(SELECT 1 FROM meta WHERE k LIKE 'completion-head:%')",
            [], |row| row.get(0),
        )?;
        ensure!(!started, "SQLite完成历史版本标记丢失，不重新登记");
        let mut stmt = conn.prepare("SELECT * FROM sessions ORDER BY id")?;
        for session in stmt.query_map([], SqliteStore::row_session)? {
            Self::register(conn, &session?, false)?;
        }
        conn.execute("INSERT INTO meta(k,v) VALUES('completion-schema','1')", [])?;
        Ok(())
    }

    pub(super) fn register(conn: &Connection, session: &Session, fresh: bool) -> Result<()> {
        let turns = SqliteStore::turns_conn(conn, &session.id)?;
        ensure!(!fresh || turns.is_empty(), "新会话不能沿用既有快照");
        let source = Source {
            version: 1,
            generation: new_id(),
            binding: session_binding(session)?,
            lineage: None,
            origin: if fresh { Origin::New } else { Origin::Existing },
            cycle: None,
            base: None,
        };
        let seals = Self::read_seals(conn, &session.id)?;
        ensure!(
            seals.iter().all(Option::is_none),
            "不能为孤立的 SQLite 完成依据重新登记来源"
        );
        let history = Self {
            session: session.clone(),
            source,
            turns,
            seals,
        };
        conn.execute(
            "INSERT INTO completion_sources(session_id,state) VALUES(?1,?2)",
            params![session.id, serde_json::to_string(&history.source)?],
        )?;
        conn.execute(
            "INSERT INTO meta(k,v) VALUES('completion-head:' || ?1,?2)",
            params![session.id, history.manifest()?],
        )?;
        Ok(())
    }

    fn read_seals(conn: &Connection, session: &str) -> Result<Vec<Option<Seal>>> {
        let mut stmt = conn.prepare("SELECT completion_seal FROM turn_snapshots WHERE session_id=?1 ORDER BY turn LIMIT 8193")?;
        let mut rows = stmt.query([session])?;
        let mut seals = Vec::new();
        let mut total = 0usize;
        while let Some(row) = rows.next()? {
            let raw: Option<String> = row.get(0)?;
            let seal = raw
                .map(|raw| -> Result<Seal> {
                    total = total.saturating_add(raw.len());
                    ensure!(
                        raw.len() <= 4 * 1024 * 1024 && total <= 64 * 1024 * 1024,
                        "SQLite问答检查点超限"
                    );
                    Ok(serde_json::from_str(&raw)?)
                })
                .transpose()?;
            seals.push(seal);
        }
        Ok(seals)
    }

    /// 原 turn-head 仍按原格式核验。独立的完成历史头额外绑定来源、周期及有序 seal，
    /// 避免清掉单行或整个周期后，以旧 done 或空会话重新初始化。
    fn manifest(&self) -> Result<String> {
        ensure!(
            self.turns.len() == self.seals.len(),
            "SQLite轮次与问答检查点数量不符"
        );
        digest(&(&self.session.id, &self.source, &self.turns, &self.seals))
    }

    pub(super) fn load(conn: &Connection, session: &str) -> Result<Option<Self>> {
        let raw: Option<String> = conn
            .query_row(
                "SELECT state FROM completion_sources WHERE session_id=?1",
                [session],
                |r| r.get(0),
            )
            .optional()?;
        let receipt: Option<String> = conn
            .query_row(
                "SELECT v FROM meta WHERE k='completion-head:' || ?1",
                [session],
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            let orphaned: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM turn_snapshots WHERE session_id=?1 AND completion_seal IS NOT NULL)", [session], |r| r.get(0))?;
            ensure!(
                receipt.is_none()
                    && !orphaned
                    && SqliteStore::get_session_conn(conn, session)?.is_none(),
                "SQLite问答来源丢失，不能降级到无依据历史"
            );
            return Ok(None);
        };
        ensure!(raw.len() <= 4 * 1024 * 1024, "SQLite问答来源超限");
        let source: Source = serde_json::from_str(&raw)?;
        let original =
            SqliteStore::get_session_conn(conn, session)?.context("SQLite问答原会话丢失")?;
        ensure!(
            source.version == 1
                && uuid(&source.generation)
                && source.lineage.as_deref().is_none_or(uuid)
                && source.binding == session_binding(&original)?,
            "SQLite问答来源版本、代际或原会话不符"
        );
        let turns = SqliteStore::turns_conn(conn, session)?;
        let seals = Self::read_seals(conn, session)?;
        let history = Self {
            session: original,
            source,
            turns,
            seals,
        };
        ensure!(
            receipt.context("SQLite完成历史头缺失")? == history.manifest()?,
            "SQLite完成历史头不符"
        );
        Ok(Some(history))
    }

    fn save(&self, conn: &Connection) -> Result<()> {
        let session = &self.session.id;
        let raw = serde_json::to_string(&self.source)?;
        ensure!(raw.len() <= 4 * 1024 * 1024, "SQLite问答来源超限");
        let updated = conn.execute(
            "UPDATE completion_sources SET state=?2 WHERE session_id=?1",
            params![session, raw],
        )?;
        let published = conn.execute(
            "UPDATE meta SET v=?2 WHERE k='completion-head:' || ?1",
            params![session, self.manifest()?],
        )?;
        ensure!(updated == 1 && published == 1, "SQLite完成历史发布目标丢失");
        Ok(())
    }

    pub(super) fn require_legacy_compaction(&self) -> Result<()> {
        ensure!(
            self.source.cycle.is_none(),
            "受管周期的摘要须与周期一同发布，拒绝兼容单写"
        );
        Ok(())
    }

    pub(super) fn check_replacement(mut self, conn: &Connection, session: &Session) -> Result<()> {
        if cycle::summary_version(session)? != cycle::summary_version(&self.session)? {
            self.require_legacy_compaction()?;
        }
        let binding = session_binding(session)?;
        if binding != self.source.binding {
            ensure!(
                self.source.cycle.is_none()
                    && self.turns.is_empty()
                    && self.source.origin != Origin::Copied,
                "不能换绑受管的 SQLite 问答来源"
            );
            self.source.generation = new_id();
            self.source.binding = binding;
            self.save(conn)?;
        }
        Ok(())
    }

    fn verify_rows(&self, rows: &[ChatMessage]) -> Result<Vec<CompletedSnapshot>> {
        let index = EvidenceRows::new(&self.session.id, rows)?;
        let mut completed = if let Some(base) = &self.source.base {
            ensure!(
                self.source.origin == Origin::Copied,
                "SQLite继承依据来源不符"
            );
            base.verify(Some(&self.source.domain()?), rows)?;
            base.positions(&self.session)?
        } else {
            Vec::new()
        };
        let mut previous = self.source.base.as_ref().map_or(0, |base| base.count);
        let mut last_prefix = None;
        for (turn, seal) in self.turns.iter().zip(&self.seals) {
            ensure!(
                turn.message_count >= previous && turn.message_count <= rows.len(),
                "SQLite快照原文缺失或早于继承前缀"
            );
            if let Some(seal) = seal {
                last_prefix = Some((turn.message_count, &seal.prefix));
                if let Some(proof) = &seal.completed {
                    ensure!(proof.before() >= previous, "SQLite问答复用了前轮原文");
                    proof.verify_index(turn, &index)?;
                    completed.push(CompletedSnapshot {
                        snapshot_id: turn.id.clone(),
                        attempt_id: proof.attempt_id().into(),
                        message_count: turn.message_count,
                        inherited_by: None,
                    });
                }
            }
            previous = turn.message_count;
        }
        if let Some((count, prefix)) = last_prefix {
            ensure!(
                digest(&&rows[..count])? == *prefix,
                "SQLite已确认问答的消息前缀已变化"
            );
        }
        Ok(completed)
    }

    fn view(&self, root: &Path, rows: &[ChatMessage]) -> Result<CompletionHistory> {
        ensure!(
            self.session.archived_at.is_none() && self.session.collaboration_id.is_none(),
            "SQLite归档或内部会话不可提供完成进度"
        );
        ensure!(
            self.source.base.is_some()
                || (self.source.origin != Origin::Copied
                    && self.session.parent_session.is_none()
                    && self.session.parent_upto.is_none()),
            CompletionHistoryUnavailable::Inherited
        );
        let completed = self.verify_rows(rows)?;
        let history = CompletionHistory::verified(
            CompletionScope {
                storage_root: root.canonicalize()?,
                session_id: self.session.id.clone(),
                source_generation: self.source.generation.clone(),
                history_domain: self.source.domain()?,
                lineage: self.source.lineage.clone(),
            },
            Some(self.manifest()?),
            digest(&rows)?,
            cycle::summary_version(&self.session)?,
            completed,
            ((self.source.origin == Origin::New && self.source.lineage.is_none())
                || self.source.base.as_ref().is_some_and(BranchBase::is_start))
                && self.turns.is_empty()
                && rows.is_empty(),
        )?;
        if let Some(cycle) = &self.source.cycle {
            cycle.verify_history(&self.session, &history)?;
        }
        Ok(history)
    }

    /// 返回 true 表示已确认的同一次收束，无需重复发布 SQL 或检查点文件。
    pub(super) fn append(
        &mut self,
        root: &Path,
        rows: &[ChatMessage],
        snap: &TurnSnapshot,
        instruction: Option<&str>,
        projection: Option<&str>,
    ) -> Result<bool> {
        let generated = crate::store::validate_snapshot(snap)?;
        ensure!(
            generated || (self.source.cycle.is_none() && self.source.base.is_none()),
            "SQLite受管周期不能追加旧格式快照"
        );
        let observation = completed_exchange::observation(&snap.session_id);
        let completed = observation
            .as_ref()
            .map(|obs| obs.completed(&snap.status))
            .transpose()?
            .flatten();
        if self.source.cycle.is_some() || completed.is_some() {
            self.view(root, rows)?;
        } else {
            self.verify_rows(rows)?;
        }
        if let Some(proof) = &completed {
            ensure!(generated, "完整问答需要唯一受管快照");
            let start = &observation.as_ref().context("问答尝试缺失")?.start;
            let prefix = rows.get(..start.before).context("SQLite问答原文前缀丢失")?;
            ensure!(
                start.root == root.canonicalize()?
                    && start.session == self.session.id
                    && start.binding == self.source.binding
                    && start.generation.0 == self.source.generation
                    && start.generation.1 == self.source.domain()?
                    && start.prefix == digest(&prefix)?,
                "问答开始后 SQLite 来源、代际或原文变化"
            );
            proof.verify_rows(snap, rows)?;
            if let Some((index, existing)) = self.seals.iter().enumerate().find_map(|(i, seal)| {
                let seal = seal.as_ref()?;
                (seal.completed.as_ref()?.attempt_id() == proof.attempt_id()).then_some((i, seal))
            }) {
                ensure!(
                    index + 1 == self.turns.len()
                        && digest(&self.turns[index])? == digest(snap)?
                        && existing.completed.as_ref() == Some(proof)
                        && existing.cycle == self.source.cycle
                        // 可变的当前任务账本允许在收束后编辑。同一次收束只核验
                        // 原快照和已封存的依据，既不重签，也不回写当前账本。
                        && existing.summary == SummaryAtTurn::capture(&self.session)
                        && existing.instruction.as_deref() == instruction
                        && existing.projection.as_deref() == projection
                        && start.history
                            == Some(digest(&(
                                &self.session.id,
                                &self.source,
                                &self.turns[..index],
                                &self.seals[..index]
                            ))?),
                    "问答尝试已经收束，不能重复推进或更改答复、用量、检查点"
                );
                return Ok(true);
            }
            ensure!(
                start.history == Some(self.manifest()?)
                    && proof.before()
                        >= self.turns.last().map_or_else(
                            || self.source.base.as_ref().map_or(0, |base| base.count),
                            |turn| turn.message_count
                        ),
                "SQLite问答的前序历史已变化或复用了前轮原文"
            );
        }
        let seal = if generated {
            Some(Seal {
                prefix: digest(&rows)?,
                completed,
                cycle: self.source.cycle.clone(),
                instruction: instruction.map(str::to_owned),
                projection: projection.map(str::to_owned),
                summary: SummaryAtTurn::capture(&self.session),
                ledger: Some(self.session.ledger.clone()),
            })
        } else {
            None
        };
        self.turns.push(snap.clone());
        self.seals.push(seal);
        Ok(false)
    }

    pub(super) fn publish_snapshot(&self, conn: &Connection, snap: &TurnSnapshot) -> Result<()> {
        if let Some(Some(seal)) = self.seals.last() {
            let raw = serde_json::to_string(seal)?;
            ensure!(raw.len() <= 4 * 1024 * 1024, "SQLite问答检查点超限");
            let changed = conn.execute("UPDATE turn_snapshots SET completion_seal=?2 WHERE id=?1 AND completion_seal IS NULL",
                params![snap.id, raw])?;
            ensure!(changed == 1, "SQLite问答必须绑定同一新增快照");
            let total: usize = conn.query_row("SELECT COALESCE(SUM(length(CAST(completion_seal AS BLOB))),0) FROM turn_snapshots WHERE session_id=?1", [&snap.session_id], |r| r.get(0))?;
            ensure!(total <= 64 * 1024 * 1024, "SQLite问答检查点总量超限");
        }
        self.save(conn)
    }

    pub(super) fn mark_copied(
        mut self,
        conn: &Connection,
        root: &Path,
        parent: &str,
        original: &[ChatMessage],
        copies: &[ChatMessage],
    ) -> Result<Option<ForkCheckpoint>> {
        ensure!(
            self.source.cycle.is_none()
                && self.source.origin != Origin::Copied
                && self.source.base.is_none(),
            "SQLite分支目标已有周期或继承记录，不覆盖"
        );
        self.source.origin = Origin::Copied;
        self.source.lineage = Some(new_id());
        // 无指定时点的旧复制操作只复制原文，不能靠相同的消息条数取得进度。
        if self.session.parent_session.is_none() && self.session.parent_upto.is_none() {
            self.save(conn)?;
            return Ok(None);
        }
        let source = Self::load(conn, parent)?.context("SQLite分支原会话缺失")?;
        let turn = self.session.parent_upto.context("SQLite分支没有选定时点")?;
        ensure!(
            self.session.parent_session.as_deref() == Some(parent)
                && self.session.archived_at.is_none()
                && self.session.collaboration_id.is_none()
                && self.session.workspace == source.session.workspace
                && self.session.memory_partition == source.session.memory_partition
                && self.session.group_id == source.session.group_id
                && self.session.group_type == source.session.group_type
                && digest(&self.session.group_snapshot)? == digest(&source.session.group_snapshot)?,
            "SQLite分支归属、项目或时点不符"
        );
        let history = source.view(root, original)?;
        let selected = if let Some(index) = turn.checked_sub(1) {
            let selected = source
                .turns
                .get(index)
                .context("SQLite分支选定轮次不存在")?;
            ensure!(
                selected.message_count == copies.len(),
                "SQLite分支与选定轮次的原文边界不符"
            );
            Some((selected, source.seals[index].as_ref()))
        } else {
            ensure!(copies.is_empty(), "SQLite分支起点不能携带原文");
            None
        };
        let seal = selected.and_then(|(_, seal)| seal);
        if let Some(seal) = seal {
            ensure!(
                seal.prefix == digest(&&original[..copies.len()])?,
                "SQLite分支原文与选定快照不符"
            );
        }
        SummaryAtTurn::restore(
            seal.and_then(|seal| seal.summary.as_ref()),
            &mut self.session,
        );
        self.session.ledger = seal.and_then(|s| s.ledger.clone()).unwrap_or_default();
        cycle::verify_summary_boundary(&self.session, &original[..copies.len()])?;
        let original_summary = cycle::summary_version(&self.session)?;
        if self.session.summary_cursor.is_some() {
            let upto = self
                .session
                .summary_upto
                .context("SQLite分支摘要缺少覆盖边界")?;
            self.session.summary_cursor = Some(copies[upto - 1].id.clone());
        }
        cycle::verify_summary_boundary(&self.session, copies)?;
        if seal.is_some() || turn == 0 {
            let domain = self.source.domain()?;
            let base = match selected {
                Some((selected, _)) => BranchBase::capture(
                    &self.session,
                    copies,
                    domain.clone(),
                    Some((&history, selected)),
                )?,
                None => BranchBase::at_start(&self.session, domain.clone())?,
            };
            let saved = seal.and_then(|s| s.cycle.as_ref());
            ensure!(
                saved.is_none() || source.source.cycle.is_some(),
                "SQLite分支的父周期丢失"
            );
            let legacy_missing = seal.is_some_and(|s| s.ledger.is_none() && s.summary.is_none())
                && saved.is_some_and(|cycle| cycle.verify_summary(&self.session).is_err());
            let plan = cycle::prepare_branch(
                &self.session,
                &base,
                &original_summary,
                source.source.cycle.as_ref(),
                if legacy_missing { None } else { saved },
            )?;
            self.source.cycle = plan
                .map(|plan| plan.bind(&self.session, domain, self.source.lineage.clone()))
                .transpose()?;
            self.source.base = Some(base);
            self.view(root, copies)?;
        }
        let changed = conn.execute("UPDATE sessions SET rolling_summary=?2,summary_upto=?3,summary_cursor=?4,ledger=?5 WHERE id=?1",
            params![self.session.id, self.session.rolling_summary, self.session.summary_upto, self.session.summary_cursor,
                serde_json::to_string(&self.session.ledger)?])?;
        ensure!(changed == 1, "SQLite分支会话丢失");
        self.save(conn)?;
        Ok(Some(ForkCheckpoint {
            turn,
            project: self.session.workspace,
            snapshot: selected.map(|(snapshot, _)| snapshot.id.clone()),
            instruction: seal.map(|s| s.instruction.clone()),
            projection: seal.map(|s| s.projection.clone()),
        }))
    }

    /// 分开裁剪快照/原文不是恢复操作。退役旧 cursor，无法核验的周期保留未知。
    pub(super) fn trim(
        mut self,
        conn: &Connection,
        root: &Path,
        turns: Option<usize>,
        keep: usize,
    ) -> Result<()> {
        let rows = SqliteStore::instruction_messages_conn(conn, &self.session.id)?;
        let inherited = self.source.base.as_ref().map_or(0, |base| base.count);
        let keep = if turns == Some(0) { inherited } else { keep };
        ensure!(keep >= inherited, "不能单独截断SQLite分支继承前缀");
        if self.source.cycle.is_some() {
            self.view(root, &rows)?;
        } else {
            self.verify_rows(&rows)?;
        }
        if let Some(n) = turns {
            self.turns.truncate(n);
            self.seals.truncate(n);
        }
        self.source.lineage = Some(new_id());
        self.source.cycle = self
            .source
            .cycle
            .take()
            .map(|cycle| cycle.after_trim(self.source.lineage.clone()))
            .transpose()?;
        if self.session.summary_upto.unwrap_or(0) > keep {
            conn.execute("UPDATE sessions SET rolling_summary=NULL, summary_upto=NULL, summary_cursor=NULL WHERE id=?1", [&self.session.id])?;
        }
        self.save(conn)
    }
}

mod restore;

impl SqliteStore {
    /// 使用同一 SQL 快照绑定来源、消息、摘要、完成证据以及周期。跨文件屏障前后均复查。
    fn with_completion_history<T>(
        &self,
        session: &str,
        write: bool,
        f: impl FnOnce(&Connection, SqliteHistory, &[ChatMessage], CompletionHistory) -> Result<T>,
    ) -> Result<T> {
        crate::store::ensure_history_ready(&self.fsdb, session)?;
        let _guard = self.outbox_lock.lock();
        let mut conn = self.conn.lock();
        let behavior = if write {
            rusqlite::TransactionBehavior::Immediate
        } else {
            rusqlite::TransactionBehavior::Deferred
        };
        let tx = conn.transaction_with_behavior(behavior)?;
        ensure!(
            !crate::media_delivery::sources::retired(&self.fsdb, session)?,
            "SQLite问答原会话已退役"
        );
        let state =
            SqliteHistory::load(&tx, session)?.context(CompletionHistoryUnavailable::Source)?;
        let rows = Self::instruction_messages_conn(&tx, session)?;
        let history = state.view(&self.root, &rows)?;
        let value = f(&tx, state, &rows, history)?;
        crate::store::ensure_history_ready(&self.fsdb, session)?;
        tx.commit()?;
        Ok(value)
    }

    #[cfg(test)]
    pub(crate) fn capture_exchange_start(&self, session: &str) -> Result<Option<ExchangeStart>> {
        self.with_completion_history(session, false, |_, state, rows, history| {
            Ok(Some(ExchangeStart {
                root: history.scope().storage_root.clone(),
                session: session.into(),
                binding: state.source.binding,
                generation: (
                    history.scope().source_generation.clone(),
                    history.scope().history_domain.clone(),
                ),
                history: history.history_version().map(str::to_owned),
                before: rows.len(),
                prefix: history.message_prefix().into(),
            }))
        })
    }

    pub fn completed_exchange_history(&self, session: &str) -> Result<CompletionHistory> {
        self.with_completion_history(session, false, |_, _, _, history| Ok(history))
    }

    pub fn initialize_compaction_cycle(
        &self,
        expected: &CompletionHistory,
    ) -> Result<CompactionCycleProgress> {
        self.with_completion_history(
            expected.session_id(),
            true,
            |conn, mut state, rows, history| {
                ensure!(
                    &history == expected,
                    "SQLite周期初始化所依据的来源、历史或摘要已变化"
                );
                cycle::verify_summary_boundary(&state.session, rows)?;
                if let Some(cycle) = &state.source.cycle {
                    return cycle.progress(&history);
                }
                let cycle = CycleState::initial(&state.session, &history)?;
                let progress = cycle.progress(&history)?;
                state.source.cycle = Some(cycle);
                state.save(conn)?;
                Ok(progress)
            },
        )
    }

    pub fn compaction_cycle_progress(&self, session: &str) -> Result<CompactionCycleProgress> {
        self.with_completion_history(session, false, |_, state, _, history| {
            state
                .source
                .cycle
                .context(CompletionHistoryUnavailable::Baseline)?
                .progress(&history)
        })
    }

    /// 以领取时的完整历史、摘要和消息前缀作比较。SQL 事务内同时发布摘要、周期和回执。
    pub fn publish_compaction_summary(
        &self,
        expected: &CompletionHistory,
        summary: &str,
        upto: usize,
    ) -> Result<CompactionCycleProgress> {
        let (progress, version) = self.with_completion_history(
            expected.session_id(), true, |conn, mut state, rows, history| {
                ensure!(&history == expected, "SQLite待发布摘要所依据的来源、历史或摘要已变化");
                let cycle = state.source.cycle.as_ref().context(CompletionHistoryUnavailable::Baseline)?
                    .advance_summary(&mut state.session, &history, rows, summary, upto)?;
                let progress = cycle.progress(&history)?;
                let changed = conn.execute(
                    "UPDATE sessions SET rolling_summary=?2, summary_upto=?3, summary_cursor=?4, updated_at=?5 WHERE id=?1",
                    params![state.session.id, state.session.rolling_summary, state.session.summary_upto,
                        state.session.summary_cursor, state.session.updated_at],
                )?;
                ensure!(changed == 1, "SQLite摘要发布目标丢失");
                state.source.cycle = Some(cycle);
                state.save(conn)?;
                Ok((progress, state.manifest()?))
            },
        )?;
        completed_exchange::confirm_summary_publication(expected, version);
        Ok(progress)
    }
}
