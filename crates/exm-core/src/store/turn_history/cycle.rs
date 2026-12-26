//! FsDb周期基线owner。仅显式初始化与受管恢复写入；不接模型调用、不推进治理周期。
//! 状态/回执及快照恢复共用turn_recovery屏障。分支完成依据未接时保留未知，
//! 不把父分支、旧done或删除后的缺省值变成可消费的零轮。
use super::*;
use crate::compaction::progress::{CompactionCycleProgress, CycleBaselineSource};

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
pub(super) struct CycleState {
    version: u16,
    session: String,
    binding: String,
    history_domain: String,
    lineage: Option<String>,
    revision: u64,
    revision_id: String,
    baseline: Option<Baseline>,
}

fn hash_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn summary_version(source: &Session) -> Result<String> {
    digest(&(
        &source.rolling_summary,
        source.summary_upto,
        &source.summary_cursor,
    ))
}

fn verify_summary_boundary(store: &Store, source: &Session) -> Result<()> {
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
    let rows = store.context_source_messages(&source.id)?;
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
    pub(super) fn validate(&self, session: &str) -> Result<()> {
        ensure!(
            self.version == 1
                && self.session == session
                && self.revision > 0
                && hash_valid(&self.binding)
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
                        | (CycleBaselineSource::Upgrade, Some(_))
                ),
                "周期基线来源与完成位置不符"
            );
            if let Some(position) = &baseline.position {
                check_snapshot_ref(&position.snapshot_id)?;
                ensure!(
                    position
                        .snapshot_id
                        .starts_with(&format!("{}:", self.session))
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

    pub(super) fn verify_summary(&self, source: &Session) -> Result<()> {
        if let Some(baseline) = &self.baseline {
            ensure!(
                baseline.summary_version == summary_version(source)?,
                "摘要表示已变化但周期发布未确认；不能借旧周期继续"
            );
        }
        Ok(())
    }

    fn progress(&self, history: &CompletionHistory) -> Result<CompactionCycleProgress> {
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
    let mut state = next(current.clone(), head.lineage.clone())?;
    state.baseline = restored
        .and_then(|state| state.baseline.clone())
        .or_else(|| {
            // 唯一可直接恢复的零起点：此前确实在空新会话上发布过origin，且当前选择turn0。
            (records.is_empty())
                .then(|| {
                    current
                        .baseline
                        .as_ref()
                        .filter(|baseline| {
                            baseline.source == CycleBaselineSource::NewSession
                                && baseline.position.is_none()
                        })
                        .cloned()
                })
                .flatten()
        });
    if let Some(restored) = restored {
        restored.validate(&source.id)?;
        ensure!(
            restored.revision <= current.revision
                && restored.binding == current.binding
                && restored.history_domain == current.history_domain,
            "恢复周期跨来源或版本倒退"
        );
    }
    if let Some(baseline) = &state.baseline {
        ensure!(
            baseline.summary_version == summary_version(source)?,
            "恢复周期与选定摘要时点不符"
        );
        if let Some(position) = &baseline.position {
            ensure!(
                records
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
    current
        .map(|state| {
            let mut state = next(state, head.lineage.clone())?;
            // 仅裁剪快照不是完整恢复：不能默认继承未来摘要或声明新零周期。
            state.baseline = None;
            Ok(state)
        })
        .transpose()
}

pub(super) fn fork_unknown(
    store: &Store,
    target: &Session,
    head: &TurnHead,
    current: Option<&CycleState>,
    restored: Option<&CycleState>,
) -> Result<Option<CycleState>> {
    if current.is_none() && restored.is_none() {
        return Ok(None);
    }
    ensure!(
        store
            .db
            .get_bounded::<CycleState>(STATES, &target.id, MAX_STATE_BYTES)?
            .is_none()
            && store
                .db
                .get_bounded::<String>(RECEIPTS, &target.id, 256)?
                .is_none(),
        "分支目标已有周期状态，不能覆盖"
    );
    let domain = head
        .base
        .as_ref()
        .context("分支周期缺少已发布来源域")?
        .domain
        .clone();
    Ok(Some(CycleState {
        version: 1,
        session: target.id.clone(),
        binding: session_source::binding(target)?,
        history_domain: domain,
        lineage: head.lineage.clone(),
        revision: 1,
        revision_id: new_id(),
        baseline: None,
    }))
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
        verify_summary_boundary(self, &source)?;
        let (records, mut head) = self.stored_turns(session)?;
        if let Some(state) = load(self, session, &records)? {
            state.verify_source(self, &source, &head)?;
            state.verify_summary(&source)?;
            return state.progress(&history);
        }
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
            binding: session_source::binding(&source)?,
            history_domain: history.scope().history_domain.clone(),
            lineage: history.scope().lineage.clone(),
            revision: 1,
            revision_id: new_id(),
            baseline: Some(baseline),
        };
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
