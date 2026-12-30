//! FsDb 周期基线的初始化、治理发布与受管恢复。模型调用不持有存储锁。
//! 状态/回执及快照恢复共用turn_recovery屏障。分支只承接选定检查点的已核验依据，
//! 不把父分支的未来摘要、旧done或删除后的缺省值变成可消费的零轮。
use super::*;
use crate::compaction::progress::{CompactionCycleProgress, CycleBaselineSource};

mod summary;
pub(crate) use summary::SummaryTarget;

const STATES: &str = "compaction_cycles";
const RECEIPTS: &str = "compaction_cycle_receipts";
const ARCHIVES: &str = "compaction_cycle_archives";
const MAX_STATE_BYTES: usize = 16 * 1024;

// 只记已经观察到的受管状态。Drop、新Store与路径别名不忘记同进程回退/缺失；
// 不声称能防御新进程启动前对整个数据根的恶意整体回滚。
type Observed = BTreeMap<(PathBuf, String), (u64, String)>;
fn observed() -> &'static Mutex<Observed> {
    static OBSERVED: OnceLock<Mutex<Observed>> = OnceLock::new();
    OBSERVED.get_or_init(Default::default)
}

fn observe(store: &Store, session: &str, state: Option<&CycleState>) -> Result<()> {
    let key = history_key(&store.db, session)?;
    let mut observed = observed().lock();
    let signature = state
        .map(|state| Ok::<_, anyhow::Error>((state.revision, digest(state)?)))
        .transpose()?;
    if let Some((revision, hash)) = observed.get(&key) {
        ensure!(
            signature
                .as_ref()
                .is_some_and(|(next_revision, next_hash)| next_revision > revision
                    || (next_revision == revision && next_hash == hash)),
            "已观察的周期状态丢失、回退或同版本内容冲突"
        );
    }
    if let Some(signature) = signature {
        ensure!(
            observed.contains_key(&key) || observed.len() < 8192,
            "周期状态观察容量已满，不清除旧证据"
        );
        observed.insert(key, signature);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Baseline {
    source: CycleBaselineSource,
    position: Option<CompletedSnapshot>,
    summary_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CycleState {
    version: u16,
    session: String,
    binding: String,
    history_domain: String,
    lineage: Option<String>,
    revision: u64,
    revision_id: String,
    baseline: Option<Baseline>,
    /// Preserve proof of a published empty origin across subsequent summaries.
    /// Older documents lacking this evidence retain their original hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    empty_origin: Option<String>,
}

fn hash_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn summary_version(source: &Session) -> Result<String> {
    digest(&(
        &source.rolling_summary,
        source.summary_upto,
        &source.summary_cursor,
    ))
}

pub(crate) fn verify_summary_boundary(
    source: &Session,
    rows: &[crate::types::ChatMessage],
) -> Result<()> {
    let count = source.summary_upto.unwrap_or(0);
    if source.rolling_summary.is_none() {
        ensure!(
            count == 0 && source.summary_cursor.is_none(),
            "空摘要不能携带已覆盖原文游标"
        );
        return Ok(());
    }
    ensure!(
        source
            .rolling_summary
            .as_ref()
            .is_some_and(|text| !text.trim().is_empty()),
        "空白摘要不是有效覆盖依据"
    );
    ensure!(
        count > 0 && count <= rows.len(),
        "摘要覆盖位置缺失或超出有效原文"
    );
    if let Some(cursor) = &source.summary_cursor {
        ensure!(
            &rows[count - 1].id == cursor,
            "摘要覆盖消息ID与兼容计数不符"
        );
    } else {
        ensure!(
            rows.len() <= 500,
            "旧摘要相对游标无法完整解释；不猜测周期基线"
        );
    }
    Ok(())
}

impl CycleState {
    pub(crate) fn initial(source: &Session, history: &CompletionHistory) -> Result<Self> {
        let session = history.session_id();
        let position = history.position()?;
        let baseline = Baseline {
            source: if position.is_some() {
                CycleBaselineSource::Upgrade
            } else {
                CycleBaselineSource::NewSession
            },
            position,
            summary_version: history.summary_version().into(),
        };
        let state = CycleState {
            version: 1,
            session: session.into(),
            binding: session_source::binding(source)?,
            history_domain: history.scope().history_domain.clone(),
            lineage: history.scope().lineage.clone(),
            revision: 1,
            revision_id: new_id(),
            empty_origin: baseline
                .position
                .is_none()
                .then(|| baseline.summary_version.clone()),
            baseline: Some(baseline),
        };
        state.validate(session)?;
        Ok(state)
    }

    pub(crate) fn verify_history(
        &self,
        source: &Session,
        history: &CompletionHistory,
    ) -> Result<()> {
        self.validate(&source.id)?;
        ensure!(
            self.binding == session_source::binding(source)?
                && self.lineage == history.scope().lineage
                && self.history_domain == history.scope().history_domain,
            "压缩周期来源或有效历史已经变化"
        );
        self.verify_summary(source)?;
        if let Some(baseline) = &self.baseline {
            history.restore_position(&baseline.position)?;
        }
        Ok(())
    }

    pub(crate) fn after_trim(self, lineage: Option<String>) -> Result<Self> {
        let mut state = next(self, lineage)?;
        state.baseline = None;
        Ok(state)
    }

    /// 旧段只压到选中的完整答复。周期从发布时最后一份已确认答复开始，两处游标不能互推。
    pub(crate) fn advance_summary(
        &self,
        source: &mut Session,
        history: &CompletionHistory,
        rows: &[crate::types::ChatMessage],
        summary: &str,
        upto: usize,
    ) -> Result<Self> {
        self.verify_history(source, history)?;
        self.progress(history)?;
        verify_summary_boundary(source, rows)?;
        ensure!(
            !summary.trim().is_empty()
                && upto > source.summary_upto.unwrap_or(0)
                && history.completed_boundary(upto) == Some(upto),
            "摘要必须非空、覆盖新增旧段且落在完整问答边界"
        );
        let cursor = rows.get(upto - 1).context("待压缩原文已变化")?;
        let position = history.position()?.context("压缩周期缺少完整答复")?;
        let mut state = next(self.clone(), self.lineage.clone())?;
        source.rolling_summary = Some(summary.to_owned());
        source.summary_upto = Some(upto);
        source.summary_cursor = Some(cursor.id.clone());
        source.updated_at = now_iso();
        ensure!(
            serde_json::to_vec(source)?.len() <= 2 * 1024 * 1024,
            "压缩后会话元数据超限"
        );
        state.baseline = Some(Baseline {
            source: CycleBaselineSource::Governance,
            position: Some(position),
            summary_version: summary_version(source)?,
        });
        state.validate(&source.id)?;
        state.verify_summary(source)?;
        Ok(state)
    }

    fn origin(&self, target: &Session) -> Result<Option<Baseline>> {
        let origin = self.empty_origin.as_ref().or_else(|| {
            self.baseline
                .as_ref()
                .filter(|b| b.source == CycleBaselineSource::NewSession && b.position.is_none())
                .map(|b| &b.summary_version)
        });
        let Some(version) = origin else {
            return Ok(None);
        };
        ensure!(
            target.summary_cursor.is_none()
                && target.rolling_summary.is_none()
                && target.summary_upto.is_none()
                && *version == summary_version(target)?,
            "零轮起点不能借用其他摘要"
        );
        Ok(Some(Baseline {
            source: CycleBaselineSource::NewSession,
            position: None,
            summary_version: version.clone(),
        }))
    }

    /// Called only after verifying the current history and checkpoint manifest.
    pub(crate) fn restored_at(
        &self,
        source: &Session,
        lineage: Option<String>,
        checkpoint: Option<&Self>,
        at_start: bool,
        missing_legacy_summary: bool,
    ) -> Result<Self> {
        let mut next_state = next(self.clone(), lineage)?;
        next_state.baseline = if at_start {
            ensure!(checkpoint.is_none(), "起点不能带未来周期");
            self.origin(source)?
        } else if let Some(saved) = checkpoint {
            saved.validate(&source.id)?;
            ensure!(
                saved.binding == self.binding
                    && saved.history_domain == self.history_domain
                    && (saved.revision < self.revision || saved == self),
                "恢复周期跨来源或版本倒退"
            );
            if missing_legacy_summary && saved.verify_summary(source).is_err() {
                None
            } else {
                saved.verify_summary(source)?;
                saved.baseline.clone()
            }
        } else {
            None
        };
        next_state.validate(&source.id)?;
        Ok(next_state)
    }

    pub(super) fn validate(&self, session: &str) -> Result<()> {
        ensure!(
            self.version == 1
                && self.session == session
                && self.revision > 0
                && hash_valid(&self.binding)
                && self
                    .empty_origin
                    .as_ref()
                    .is_none_or(|version| hash_valid(version))
                && hash_valid(&self.history_domain)
                && uuid::Uuid::parse_str(&self.revision_id)
                    .is_ok_and(|id| !id.is_nil() && id.to_string() == self.revision_id),
            "周期状态版本、来源或身份无效"
        );
        if let Some(baseline) = &self.baseline {
            ensure!(hash_valid(&baseline.summary_version), "周期摘要版本无效");
            ensure!(
                matches!(
                    (&baseline.source, &baseline.position),
                    (CycleBaselineSource::NewSession, None)
                        | (
                            CycleBaselineSource::Upgrade | CycleBaselineSource::Governance,
                            Some(_)
                        )
                ),
                "周期基线来源与完成位置不符"
            );
            if let Some(position) = &baseline.position {
                check_snapshot_ref(&position.snapshot_id)?;
                ensure!(
                    position.belongs_to(&self.session)
                        && uuid::Uuid::parse_str(&position.attempt_id)
                            .is_ok_and(|id| !id.is_nil() && id.to_string() == position.attempt_id)
                        && position.message_count > 0,
                    "周期基线缺少同会话的唯一完成依据"
                );
            }
        }
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_STATE_BYTES,
            "周期状态超限"
        );
        Ok(())
    }

    pub(super) fn verify_source(
        &self,
        store: &Store,
        source: &Session,
        head: &TurnHead,
    ) -> Result<()> {
        self.validate(&source.id)?;
        ensure!(
            self.binding == session_source::binding(source)?
                && self.lineage == head.lineage
                && store
                    .registered_generation(source)?
                    .is_some_and(|(_, domain)| domain == self.history_domain),
            "周期状态不属于原会话或有效历史代际"
        );
        Ok(())
    }

    pub(crate) fn verify_summary(&self, source: &Session) -> Result<()> {
        if let Some(baseline) = &self.baseline {
            ensure!(
                baseline.summary_version == summary_version(source)?,
                "摘要表示已变化但周期发布未确认；不能借旧周期继续"
            );
        }
        Ok(())
    }

    pub(crate) fn progress(&self, history: &CompletionHistory) -> Result<CompactionCycleProgress> {
        let baseline = self
            .baseline
            .as_ref()
            .context(CompletionHistoryUnavailable::Baseline)?;
        let cursor = history.restore_position(&baseline.position)?;
        Ok(CompactionCycleProgress {
            revision: self.revision,
            revision_id: self.revision_id.clone(),
            completed_turns: history.completed_since(&cursor)?,
            baseline: cursor,
            source: baseline.source,
        })
    }
}

pub(super) fn load(
    store: &Store,
    session: &str,
    records: &[StoredTurn],
) -> Result<Option<CycleState>> {
    ensure_history_ready(&store.db, session)?;
    let state = store
        .db
        .get_bounded::<CycleState>(STATES, session, MAX_STATE_BYTES)?;
    let receipt = store.db.get_bounded::<String>(RECEIPTS, session, 256)?;
    let expected = TurnHead::load(&store.db, session)?.and_then(|head| head.compaction_cycle);
    ensure!(
        state.as_ref().map(digest).transpose()? == receipt && receipt == expected,
        "周期状态、发布回执或原历史头缺失/不符"
    );
    if let Some(state) = &state {
        state.validate(session)?;
    }
    for checkpoint in records
        .iter()
        .filter_map(|record| record.seal.as_ref()?.compaction_cycle.as_ref())
    {
        checkpoint.validate(session)?;
        let current = state
            .as_ref()
            .context("已有周期检查点但当前周期状态丢失；不补签")?;
        ensure!(
            current.revision >= checkpoint.revision
                && (current.revision != checkpoint.revision || current == checkpoint),
            "周期状态早于已发布检查点或同版本内容冲突"
        );
    }
    observe(store, session, state.as_ref())?;
    Ok(state)
}

pub(super) fn bind_head(head: &mut TurnHead, state: Option<&CycleState>) -> Result<()> {
    head.compaction_cycle = state.map(digest).transpose()?;
    Ok(())
}

pub(super) fn publish(store: &Store, state: Option<&CycleState>) -> Result<()> {
    publish_checked(store, state, &|| Ok(()))
}

fn publish_checked(
    store: &Store,
    state: Option<&CycleState>,
    after_state: &dyn Fn() -> Result<()>,
) -> Result<()> {
    if let Some(state) = state {
        state.validate(&state.session)?;
        let old = store
            .db
            .get_bounded::<CycleState>(STATES, &state.session, MAX_STATE_BYTES)?;
        let receipt = store
            .db
            .get_bounded::<String>(RECEIPTS, &state.session, 256)?;
        ensure!(
            old.as_ref().map(digest).transpose()? == receipt,
            "发布前原周期状态/回执变化，不覆盖"
        );
        observe(store, &state.session, old.as_ref())?;
        if let Some(old) = &old {
            ensure!(
                state.revision > old.revision,
                "周期发布版本必须递增，不重放"
            );
            let prefix = format!("{}_", digest(&state.session)?);
            let key = format!("{prefix}{}_{}", old.revision, old.revision_id);
            let existing = store
                .db
                .get_bounded::<CycleState>(ARCHIVES, &key, MAX_STATE_BYTES)?;
            ensure!(
                existing.as_ref().is_none_or(|state| state == old),
                "不能覆盖不同的原周期归档"
            );
            let archives = store.db.list_strict_matching::<CycleState>(
                ARCHIVES,
                MAX_STATE_BYTES,
                8192,
                64 * 1024 * 1024,
                |key| key.starts_with(&prefix),
            )?;
            ensure!(
                existing.is_some() || archives.len() < 8192,
                "周期归档已满，不删除旧证据"
            );
            if existing.is_none() {
                store.db.put_durable(ARCHIVES, &key, old)?;
            }
        }
        store.db.put_durable(STATES, &state.session, state)?;
        after_state()?;
        store
            .db
            .put_durable(RECEIPTS, &state.session, &digest(state)?)?;
        observe(store, &state.session, Some(state))?;
    }
    Ok(())
}

fn next(mut state: CycleState, lineage: Option<String>) -> Result<CycleState> {
    state.revision = state.revision.checked_add(1).context("周期版本耗尽")?;
    state.revision_id = new_id();
    state.lineage = lineage;
    Ok(state)
}

pub(super) fn prepare_restore(
    source: &Session,
    head: &TurnHead,
    records: &[StoredTurn],
    current: Option<&CycleState>,
    restored: Option<&CycleState>,
) -> Result<Option<CycleState>> {
    let Some(current) = current else {
        ensure!(restored.is_none(), "当前周期缺失，不能借检查点补签");
        return Ok(None);
    };
    let state = current.restored_at(
        source,
        head.lineage.clone(),
        restored,
        records.is_empty(),
        false,
    )?;
    if let Some(baseline) = &state.baseline {
        ensure!(
            baseline.summary_version == summary_version(source)?,
            "恢复周期与选定摘要时点不符"
        );
        if let Some(position) = &baseline.position {
            ensure!(
                head.base
                    .as_ref()
                    .and_then(|base| base.inherited.as_ref())
                    .is_some_and(|inherited| inherited.positions.contains(position))
                    || records
                        .iter()
                        .any(|record| record.snapshot.id == position.snapshot_id
                            && record.snapshot.message_count == position.message_count
                            && record
                                .seal
                                .as_ref()
                                .and_then(|seal| seal.completed_exchange.as_ref())
                                .is_some_and(|proof| proof.attempt_id() == position.attempt_id)),
                "恢复周期基线不在选定有效完成历史中"
            );
        }
    }
    state.validate(&source.id)?;
    Ok(Some(state))
}

pub(super) fn prepare_trim(
    current: Option<CycleState>,
    head: &TurnHead,
) -> Result<Option<CycleState>> {
    // 仅裁剪快照不是完整恢复：不能默认继承未来摘要或声明新零周期。
    current
        .map(|state| state.after_trim(head.lineage.clone()))
        .transpose()
}

/// 先核对选定时点，再由目标存储绑定自己的来源域。SQLite 的目标摘要游标可能已重映射。
pub(crate) struct BranchCycle(Option<Baseline>);

pub(crate) fn prepare_branch(
    target: &Session,
    base: &BranchBase,
    original_summary: &str,
    current: Option<&CycleState>,
    restored: Option<&CycleState>,
) -> Result<Option<BranchCycle>> {
    let Some(current) = current else {
        ensure!(restored.is_none(), "父会话周期丢失，不能从检查点补签");
        return Ok(None);
    };
    if base.is_start() {
        ensure!(
            restored.is_none() && target.parent_upto == Some(0),
            "分支起点带有未来检查点"
        );
        return Ok(Some(BranchCycle(current.origin(target)?)));
    }
    let Some(restored) = restored else {
        return Ok(Some(BranchCycle(None)));
    };
    restored.validate(target.parent_session.as_deref().context("分支缺少原会话")?)?;
    ensure!(
        restored.binding == current.binding
            && restored.history_domain == current.history_domain
            && (restored.revision < current.revision || restored == current),
        "分支周期与原会话来源或版本不符"
    );
    let Some(mut baseline) = restored.baseline.clone() else {
        return Ok(Some(BranchCycle(None)));
    };
    ensure!(
        baseline.summary_version == original_summary,
        "分支摘要与选定周期不符"
    );
    let positions = base.positions(target)?;
    if let Some(position) = &mut baseline.position {
        *position = position.inherited(&target.id);
        ensure!(
            positions.contains(position),
            "分支周期起点不在选定的完成依据中"
        );
    }
    baseline.summary_version = summary_version(target)?;
    Ok(Some(BranchCycle(Some(baseline))))
}

impl BranchCycle {
    pub(crate) fn bind(
        self,
        target: &Session,
        domain: String,
        lineage: Option<String>,
    ) -> Result<CycleState> {
        let state = CycleState {
            version: 1,
            session: target.id.clone(),
            binding: session_source::binding(target)?,
            history_domain: domain,
            lineage,
            revision: 1,
            revision_id: new_id(),
            empty_origin: self
                .0
                .as_ref()
                .filter(|b| b.position.is_none())
                .map(|b| b.summary_version.clone()),
            baseline: self.0,
        };
        state.validate(&target.id)?;
        Ok(state)
    }
}

impl Store {
    /// 明确领取并耐久保存升级基线；非自动迁移、非成功治理，不改变消息或摘要。
    /// 同一已初始化周期不会因重读或更改模型而重置。当前没有API或策略路径调用此入口。
    pub fn initialize_compaction_cycle(
        &self,
        expected: &CompletionHistory,
    ) -> Result<CompactionCycleProgress> {
        self.initialize_cycle_checked(expected, &|| Ok(()))
    }

    fn initialize_cycle_checked(
        &self,
        expected: &CompletionHistory,
        after_state: &dyn Fn() -> Result<()>,
    ) -> Result<CompactionCycleProgress> {
        let session = expected.session_id();
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        let history = self.completed_exchange_history_locked(session)?;
        ensure!(
            &history == expected,
            "周期初始化所依据的历史/来源/摘要已变化；不重读补签"
        );
        let source = self.get_session(session)?.context("周期原会话不存在")?;
        verify_summary_boundary(&source, &self.context_source_messages(session)?)?;
        let (records, mut head) = self.stored_turns(session)?;
        if let Some(state) = load(self, session, &records)? {
            state.verify_source(self, &source, &head)?;
            state.verify_summary(&source)?;
            return state.progress(&history);
        }
        let state = CycleState::initial(&source, &history)?;
        let result = state.progress(&history)?;
        state.validate(session)?;
        bind_head(&mut head, Some(&state))?;
        head.manifest = head.manifest(session, &records)?;
        publish_history(
            &self.db,
            session,
            "compaction_cycle_initialize",
            records.len(),
            || {
                publish_checked(self, Some(&state), after_state)?;
                head.save(&self.db, session)
            },
        )?;
        Ok(result)
    }

    pub fn compaction_cycle_progress(&self, session: &str) -> Result<CompactionCycleProgress> {
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        let history = self.completed_exchange_history_locked(session)?;
        let source = self.get_session(session)?.context("周期原会话不存在")?;
        let (records, head) = self.stored_turns(session)?;
        let state =
            load(self, session, &records)?.context(CompletionHistoryUnavailable::Baseline)?;
        state.verify_source(self, &source, &head)?;
        state.verify_summary(&source)?;
        state.progress(&history)
    }

    /// 未改造的兼容摘要写入不能悄悄推进/破坏已受管周期，必须交给原子治理发布owner。
    pub(in crate::store) fn require_legacy_compaction(&self, session: &str) -> Result<()> {
        let (records, _) = self.stored_turns(session)?;
        ensure!(
            load(self, session, &records)?.is_none(),
            "受管周期的摘要写入须使用同一治理发布边界；不降级旧写入"
        );
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
