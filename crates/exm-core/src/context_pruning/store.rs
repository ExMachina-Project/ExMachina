use super::model::*;
use crate::store::PreparedCheckpoint;
use crate::{config::ContextPruningLimits, fsdb::FsDb, store::Store};
use anyhow::{ensure, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, OnceLock},
};

#[derive(Debug, thiserror::Error)]
#[error("context_prune_revision_conflict：片段投影已变化，请显式重读")]
pub struct PruneConflict;
#[derive(Debug, thiserror::Error)]
#[error("context_prune_commit_unconfirmed：提交待核验，禁止自动重放；停写核验后显式重开宿主")]
pub struct PruneCommitUnconfirmed;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum UserControl {
    Pin { fragment_id: String },
    Unpin { fragment_id: String },
    Restore { fragment_id: String },
    Undo { batch_id: String },
}

#[derive(Default)]
struct Coordination {
    closed: BTreeSet<String>,
}
pub(crate) struct ProjectionStore {
    db: FsDb,
    coordination: Arc<Mutex<Coordination>>,
}
/// 轮次提交期间与用户控制、模型回执共用一把锁。锁内不跨 await。
pub(crate) struct ProjectionHistory<'a> {
    store: &'a ProjectionStore,
    guard: parking_lot::MutexGuard<'a, Coordination>,
}

pub(crate) struct ProjectionRestore {
    state: ProjectionState,
    archive: Option<ProjectionState>,
    copies: Vec<WireSource>,
}
mod remap;

pub(crate) struct ProjectionPublication<'a> {
    pub store: &'a Store,
    pub target: &'a crate::store::cycle::SummaryTarget,
    pub current: &'a dyn Fn() -> Result<()>,
}

pub(crate) struct ClaimedAttempt {
    pub id: String,
    pub revision: u64,
    execution: String,
    budget_session: String,
    session: String,
    candidate_digest: String,
    model: String,
    reserved_tokens: u64,
}
#[derive(Serialize, Deserialize)]
struct WireSource {
    session: String,
    fragment_id: String,
    source_version: String,
    messages: Vec<crate::provider::ChatMessage>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RootReservation {
    id: String,
    session: String,
    tokens: u64,
    #[serde(default)]
    actual_tokens: Option<u64>,
    #[serde(default = "pruning_purpose")]
    purpose: String,
    #[serde(default)]
    candidate_digest: Option<String>,
}
fn pruning_purpose() -> String {
    "context_pruning".into()
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RootGovernance {
    format: u32,
    execution: String,
    budget_session: String,
    started_at_ms: u64,
    #[serde(default)]
    instruction_started_at_ms: Option<u64>,
    reservations: Vec<RootReservation>,
}
pub(crate) struct InstructionReservation {
    pub id: String,
    pub execution: String,
    pub budget_session: String,
    pub session: String,
    pub deadline_ms: u64,
    candidate_digest: String,
    reserved_tokens: u64,
}
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
impl ProjectionStore {
    pub(crate) fn open(store: &Store) -> Result<Self> {
        Self::open_root(store.root())
    }
    pub(crate) fn open_root(root: impl AsRef<std::path::Path>) -> Result<Self> {
        let root = root.as_ref().canonicalize()?;
        static COORDINATORS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Mutex<Coordination>>>>> =
            OnceLock::new();
        let coordination = COORDINATORS
            .get_or_init(Default::default)
            .lock()
            .entry(root.clone())
            .or_default()
            .clone();
        Ok(Self {
            db: FsDb::open(root)?,
            coordination,
        })
    }
    fn read_unlocked(&self, session: &str) -> Result<ProjectionState> {
        reference(session)?;
        crate::store::ensure_history_ready(&self.db, session)?;
        let state = self
            .db
            .get_bounded::<ProjectionState>("context_projections", session, MAX_STATE_BYTES)?
            .unwrap_or_else(|| ProjectionState::empty(session));
        state.validate(session)?;
        Ok(state)
    }
    pub(crate) fn read(&self, session: &str) -> Result<ProjectionState> {
        let _guard = self.coordination.lock();
        self.read_unlocked(session)
    }
    pub(crate) fn is_closed(&self, session: &str) -> bool {
        self.coordination.lock().closed.contains(session)
    }
    fn root_governance(&self, execution: &str, budget_session: &str) -> Result<RootGovernance> {
        reference(execution)?;
        reference(budget_session)?;
        let state = self
            .db
            .get_bounded::<RootGovernance>(
                "context_governance_roots",
                &digest(&execution)?,
                16 * 1024,
            )?
            .unwrap_or_else(|| RootGovernance {
                format: 1,
                execution: execution.into(),
                budget_session: budget_session.into(),
                started_at_ms: now_ms(),
                instruction_started_at_ms: None,
                reservations: Vec::new(),
            });
        self.validate_root(&state, execution, budget_session)?;
        Ok(state)
    }
    fn validate_root(
        &self,
        state: &RootGovernance,
        execution: &str,
        budget_session: &str,
    ) -> Result<()> {
        reference(&state.execution)?;
        reference(&state.budget_session)?;
        ensure!(
            state.format == 1
                && state.execution == execution
                && state.budget_session == budget_session
                && state.started_at_ms > 0
                && state
                    .instruction_started_at_ms
                    .is_none_or(|started| started > 0)
                && state.reservations.len() <= 4
                && state
                    .reservations
                    .iter()
                    .filter(|reservation| reservation.purpose == "context_pruning")
                    .count()
                    <= 2
                && state
                    .reservations
                    .iter()
                    .filter(|reservation| reservation.purpose == "instruction_memory")
                    .count()
                    <= 2
                && state
                    .reservations
                    .iter()
                    .map(|reservation| &reservation.id)
                    .collect::<BTreeSet<_>>()
                    .len()
                    == state.reservations.len()
                && state
                    .reservations
                    .iter()
                    .all(|reservation| reservation.tokens > 0
                        && matches!(
                            reservation.purpose.as_str(),
                            "context_pruning" | "instruction_memory"
                        )
                        && reservation
                            .actual_tokens
                            .is_none_or(|actual| actual > 0 && actual <= reservation.tokens)),
            "根治理预算归属或格式不符"
        );
        for reservation in &state.reservations {
            reference(&reservation.id)?;
            reference(&reservation.session)?;
            ensure!(
                reservation
                    .candidate_digest
                    .as_deref()
                    .is_none_or(hash_valid),
                "根治理候选摘要无效"
            );
            if let Some(tokens) = reservation.actual_tokens {
                ensure!(
                    self.maintenance_usage_matches(
                        budget_session,
                        &reservation.id,
                        &reservation.purpose,
                        tokens
                    )?,
                    "根治理已结算标记缺少同用途、同ID和精确用量的耐久回执；不解除未知预留"
                );
            }
        }
        ensure!(
            serde_json::to_vec(state)?.len() <= 16 * 1024,
            "根治理预算记录超过保留上限"
        );
        Ok(())
    }
    /// 汇总原预算会话的全部根；新根、子会话或重启不能清除先前未知调用。
    fn unknown_reservations(&self, budget_session: &str) -> Result<(u64, usize)> {
        let mut reserved = 0u64;
        let mut count = 0usize;
        let mut attempts = BTreeSet::new();
        for (key, root) in self.db.list_strict_bounded::<RootGovernance>(
            "context_governance_roots",
            16 * 1024,
            8192,
            16 * 1024 * 1024,
        )? {
            ensure!(
                key == digest(&root.execution)? && root.format == 1 && root.reservations.len() <= 4,
                "根治理预算记录损坏"
            );
            if root.budget_session != budget_session {
                continue;
            }
            count += 1;
            ensure!(count <= 256, "原会话治理根保留已满，不删除未知占用继续");
            self.validate_root(&root, &root.execution, budget_session)?;
            for reservation in &root.reservations {
                ensure!(
                    attempts.insert(reservation.id.clone()),
                    "同一预算会话的治理回执ID跨根重复，不能重复结算或解除预留"
                );
                if reservation.actual_tokens.is_none() {
                    reserved = reserved
                        .checked_add(reservation.tokens)
                        .ok_or_else(|| anyhow::anyhow!("跨根未知治理预留溢出"))?;
                }
            }
        }
        Ok((reserved, count))
    }
    fn recorded_tokens(&self, session: &str) -> Result<u64> {
        let lines: Vec<serde_json::Value> =
            self.db
                .read_lines_complete_bounded("usage", session, 16 * 1024 * 1024)?;
        lines.iter().try_fold(0u64, |sum, value| {
            let input = value
                .get("promptTokens")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| anyhow::anyhow!("用量台账缺promptTokens"))?;
            let output = value
                .get("completionTokens")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| anyhow::anyhow!("用量台账缺completionTokens"))?;
            sum.checked_add(input)
                .and_then(|sum| sum.checked_add(output))
                .ok_or_else(|| anyhow::anyhow!("用量台账求和溢出"))
        })
    }
    fn maintenance_usage_matches(
        &self,
        session: &str,
        attempt: &str,
        purpose: &str,
        tokens: u64,
    ) -> Result<bool> {
        let lines: Vec<serde_json::Value> =
            self.db
                .read_lines_complete_bounded("usage", session, 16 * 1024 * 1024)?;
        let matching: Vec<_> = lines
            .iter()
            .filter(|value| value.get("id").and_then(serde_json::Value::as_str) == Some(attempt))
            .collect();
        ensure!(matching.len() <= 1, "维护用量回执重复，不能解除未知预留");
        Ok(matching.first().is_some_and(|value| {
            value.get("kind").and_then(serde_json::Value::as_str) == Some(purpose)
                && value
                    .get("promptTokens")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|prompt| {
                        value
                            .get("completionTokens")
                            .and_then(serde_json::Value::as_u64)
                            .and_then(|completion| prompt.checked_add(completion))
                    })
                    == Some(tokens)
        }))
    }
    pub(crate) fn check_request_budget(
        &self,
        budget_session: &str,
        limit: u64,
        used: u64,
        request_tokens: u64,
    ) -> Result<()> {
        if limit == 0 {
            return Ok(());
        }
        let _guard = self.coordination.lock();
        // 已结算的根可能在调用方读用量之后释放未知预留；锁内重新读，不能两边都漏计。
        let used = used.max(self.recorded_tokens(budget_session)?);
        let (unknown, _) = self.unknown_reservations(budget_session)?;
        ensure!(
            used.saturating_add(unknown).saturating_add(request_tokens) <= limit,
            "原会话含未知治理预留的token预算不足；不退款、重跑或清零继续"
        );
        Ok(())
    }
    pub(crate) fn remaining_governance_ms(
        &self,
        execution: &str,
        budget_session: &str,
        limits: &ContextPruningLimits,
    ) -> Result<u64> {
        let guard = self.coordination.lock();
        let key = format!("root:{}", digest(&execution)?);
        ensure!(!guard.closed.contains(&key), PruneCommitUnconfirmed);
        let root = self.root_governance(execution, budget_session)?;
        let now = now_ms();
        if now < root.started_at_ms
            || root
                .reservations
                .iter()
                .filter(|reservation| reservation.purpose == "context_pruning")
                .count()
                >= limits.max_calls as usize
        {
            return Ok(0);
        }
        Ok(root
            .started_at_ms
            .saturating_add(limits.timeout_ms)
            .saturating_sub(now)
            .min(limits.timeout_ms))
    }
    pub(crate) fn remember_wire(&self, catalog: &Catalog) -> Result<()> {
        let mut guard = self.coordination.lock();
        ensure!(
            !guard.closed.contains(&catalog.session),
            PruneCommitUnconfirmed
        );
        let mut state = self.read_unlocked(&catalog.session)?;
        let mut changed = false;
        for fragment in &catalog.fragments {
            if let Some(existing) = state.wire_sources.get_mut(&fragment.info.fragment_id) {
                ensure!(
                    existing.source_version == fragment.info.source_version,
                    "wire来源身份碰撞"
                );
                self.load_wire(&catalog.session, existing)?;
                if existing.protection != fragment.info.protection
                    || existing.superseded_by != fragment.info.superseded_by
                    || existing.protection_version != fragment.info.protection_version
                    || existing.task_refs != fragment.info.task_refs
                {
                    existing.protection = fragment.info.protection.clone();
                    existing.superseded_by = fragment.info.superseded_by.clone();
                    existing.protection_version = fragment.info.protection_version.clone();
                    existing.task_refs = fragment.info.task_refs.clone();
                    changed = true;
                }
                continue;
            }
            ensure!(
                state.wire_sources.len() < 4096,
                "轮内原文保留达到片段上限；不裁掉旧来源继续"
            );
            ensure!(
                state
                    .wire_sources
                    .values()
                    .map(|info| info.chars)
                    .sum::<usize>()
                    .saturating_add(fragment.info.chars)
                    <= 8 * 1024 * 1024,
                "轮内原文总保留达到硬上限；须显式创建新会话，不静默删除旧材料"
            );
            let source = WireSource {
                session: catalog.session.clone(),
                fragment_id: fragment.info.fragment_id.clone(),
                source_version: fragment.info.source_version.clone(),
                messages: fragment.messages.clone(),
            };
            ensure!(
                serde_json::to_vec(&source)?.len() <= 8 * 1024 * 1024,
                "轮内单片段超过原文保留上限；未发送模型请求"
            );
            let key = digest(&(catalog.session.as_str(), fragment.info.fragment_id.as_str()))?;
            if let Some(existing) = self.db.get_bounded::<WireSource>(
                "context_fragment_sources",
                &key,
                8 * 1024 * 1024,
            )? {
                ensure!(
                    existing.session == source.session
                        && existing.fragment_id == source.fragment_id
                        && existing.source_version == source.source_version
                        && digest(&existing.messages)? == source.source_version,
                    "已保留wire来源损坏，禁止覆盖"
                );
            } else if self
                .db
                .put_durable("context_fragment_sources", &key, &source)
                .is_err()
            {
                guard.closed.insert(catalog.session.clone());
                return Err(PruneCommitUnconfirmed.into());
            }
            let mut info = fragment.info.clone();
            info.order = state.wire_sources.len();
            state.wire_sources.insert(info.fragment_id.clone(), info);
            changed = true;
        }
        if changed {
            self.save(&mut guard, &mut state)?;
        }
        Ok(())
    }
    fn load_wire(&self, session: &str, info: &FragmentInfo) -> Result<WireSource> {
        let key = digest(&(session, &info.fragment_id))?;
        let source = self
            .db
            .get_bounded::<WireSource>("context_fragment_sources", &key, 8 * 1024 * 1024)?
            .ok_or_else(|| anyhow::anyhow!("轮内原文缺失不可恢复"))?;
        ensure!(
            source.session == session
                && source.fragment_id == info.fragment_id
                && source.source_version == info.source_version
                && digest(&source.messages)? == info.source_version,
            "轮内原文身份/hash不符，不可恢复"
        );
        Ok(source)
    }
    pub(super) fn wire_available(&self, session: &str, info: &FragmentInfo) -> bool {
        self.load_wire(session, info).is_ok()
    }
    pub(crate) fn wire_catalog(&self, session: &str) -> Result<Catalog> {
        let _guard = self.coordination.lock();
        let state = self.read_unlocked(session)?;
        let mut fragments = Vec::new();
        for info in state.wire_sources.values() {
            let source = self.load_wire(session, info)?;
            fragments.push(Fragment {
                info: info.clone(),
                messages: source.messages,
            });
        }
        fragments.sort_by_key(|fragment| fragment.info.order);
        Ok(Catalog {
            session: session.into(),
            fragments,
        })
    }
    pub(crate) fn wire_metadata(&self, session: &str) -> Result<Vec<FragmentInfo>> {
        let _guard = self.coordination.lock();
        let state = self.read_unlocked(session)?;
        let mut sources: Vec<_> = state.wire_sources.into_values().collect();
        sources.sort_by_key(|info| info.order);
        Ok(sources)
    }
    pub(crate) fn wire_source(
        &self,
        session: &str,
        fragment_id: &str,
    ) -> Result<Vec<crate::provider::ChatMessage>> {
        let _guard = self.coordination.lock();
        let state = self.read_unlocked(session)?;
        let info = state
            .wire_sources
            .get(fragment_id)
            .ok_or_else(|| anyhow::anyhow!("片段不在原会话"))?;
        Ok(self.load_wire(session, info)?.messages)
    }
    fn validate_save(state: &ProjectionState) -> Result<()> {
        state.validate(&state.session)?;
        ensure!(
            serde_json::to_vec(state)?.len() <= MAX_STATE_BYTES,
            "投影保留达到硬上限，不静默删除审计"
        );
        Ok(())
    }
    fn save(&self, coordination: &mut Coordination, state: &mut ProjectionState) -> Result<()> {
        self.save_checked(coordination, state, &|| Ok(()))
    }
    fn next_revision(state: &mut ProjectionState) -> Result<()> {
        state.revision = state
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("投影版本耗尽"))?;
        Self::validate_save(state)
    }
    fn save_checked(
        &self,
        coordination: &mut Coordination,
        state: &mut ProjectionState,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        Self::next_revision(state)?;
        self.persist_checked(coordination, state, current)
    }
    fn persist_checked(
        &self,
        coordination: &mut Coordination,
        state: &ProjectionState,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        if let Err(error) =
            self.db
                .put_durable_checked("context_projections", &state.session, state, current)
        {
            // 已同步临时文件但最终授权拒绝，目标从未发布；不能误标提交未知，
            // 也不能把rename/目录同步失败降格成无副作用的拒绝。
            if error.is::<crate::fsdb::DurableWriteRejected>() {
                return Err(error);
            }
            coordination.closed.insert(state.session.clone());
            return Err(error.context(PruneCommitUnconfirmed));
        }
        Ok(())
    }
    fn admit(&self, guard: &Coordination, session: &str, expected: u64) -> Result<ProjectionState> {
        ensure!(!guard.closed.contains(session), PruneCommitUnconfirmed);
        ensure!(
            !crate::media_delivery::sources::retired(&self.db, session)?,
            "投影原会话已退役"
        );
        let state = self.read_unlocked(session)?;
        ensure!(state.revision == expected, PruneConflict);
        Ok(state)
    }
    fn batch(state: &mut ProjectionState, origin: &str, changes: Vec<Change>) -> Result<()> {
        ensure!(
            state.history.len() < MAX_HISTORY && !changes.is_empty() && changes.len() <= MAX_BATCH,
            "投影历史满额或批次为空，禁止删证据继续"
        );
        for change in &changes {
            state.set(&change.fragment_id, &change.after);
        }
        state.history.push(Batch {
            id: crate::types::new_id(),
            revision: state
                .revision
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("投影版本耗尽"))?,
            origin: origin.into(),
            changes,
            before_chars: None,
            after_chars: None,
        });
        Ok(())
    }
    fn proposals(
        state: &mut ProjectionState,
        catalog: &Catalog,
        proposals: &[Proposal],
        origin: &str,
    ) -> Result<()> {
        catalog.validate_proposals(state, proposals)?;
        let changes = proposals
            .iter()
            .map(|proposal| {
                let before = state.fragment(&proposal.fragment_id);
                let mut after = before.clone();
                // 即便模型只提议keep也不得借机解除人工固定/恢复。
                after.decision = Some(Decision {
                    source_version: proposal.source_version.clone(),
                    reason: proposal.reason.clone(),
                    action: proposal.action.clone(),
                });
                Change {
                    fragment_id: proposal.fragment_id.clone(),
                    before,
                    after,
                }
            })
            .collect();
        let before = catalog.project(state)?.after_chars;
        Self::batch(state, origin, changes)?;
        let after = catalog.project(state)?.after_chars;
        ensure!(after <= before, "治理没有净节省，保留上版");
        if let Some(batch) = state.history.last_mut() {
            batch.before_chars = Some(before);
            batch.after_chars = Some(after);
        }
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn apply(
        &self,
        catalog: &Catalog,
        expected: u64,
        proposals: &[Proposal],
        origin: &str,
    ) -> Result<ProjectionState> {
        let mut guard = self.coordination.lock();
        let mut state = self.admit(&guard, &catalog.session, expected)?;
        Self::proposals(&mut state, catalog, proposals, origin)?;
        self.save(&mut guard, &mut state)?;
        Ok(state)
    }
    pub(crate) fn apply_candidate(
        &self,
        catalog: &Catalog,
        expected: u64,
        proposals: &[Proposal],
        publication: Option<ProjectionPublication<'_>>,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<ProjectionState> {
        let mut guard = self.coordination.lock();
        current()?;
        let mut state = self.admit(&guard, &catalog.session, expected)?;
        Self::proposals(&mut state, catalog, proposals, "model_candidate")?;
        Self::next_revision(&mut state)?;
        if let Some(publication) = publication {
            self.publish_batch(catalog, &state, publication, || {
                self.persist_checked(&mut guard, &state, &|| Ok(()))
            })?;
        } else {
            // Peer 工具只能提交轮内片段，不能代替父会话推进持久问答周期。
            ensure!(
                catalog
                    .fragments
                    .iter()
                    .all(|fragment| fragment.info.fragment_id.starts_with("w-")),
                "轮内候选不能携带其他会话历史"
            );
            self.persist_checked(&mut guard, &state, current)?;
        }
        Ok(state)
    }

    fn publish_batch(
        &self,
        catalog: &Catalog,
        state: &ProjectionState,
        publication: ProjectionPublication<'_>,
        write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let store = publication.store;
        ensure!(
            PathBuf::from(store.root()).canonicalize()? == self.db.root(),
            "治理发布不属于原始数据根"
        );
        let session = &catalog.session;
        let protection = super::ProtectionSnapshot::read(store, session);
        let version = digest(&protection)?;
        ensure!(
            catalog
                .fragments
                .iter()
                .all(|fragment| fragment.info.protection_version.as_ref() == Some(&version)),
            "治理发布前宿主保护已变化"
        );
        let affected = catalog.shortened_history(state)?;
        // 读取活动历史的检查必须先于指令锁、消息锁和待核验屏障。
        (publication.current)()?;
        crate::instruction_memory::service::with_current_protection(
            store,
            session,
            protection.instruction_stamp.as_deref(),
            || store.publish_projection_change(session, publication.target, &affected, write),
        )
    }

    #[cfg(test)]
    pub(crate) fn control(
        &self,
        catalog: &Catalog,
        expected: u64,
        command: &UserControl,
    ) -> Result<ProjectionState> {
        self.control_checked(catalog, expected, command, &|| Ok(()))
    }
    /// current同步复核原操作者/绑定，不能重入ProjectionStore协调锁。
    pub(crate) fn control_checked(
        &self,
        catalog: &Catalog,
        expected: u64,
        command: &UserControl,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<ProjectionState> {
        let mut guard = self.coordination.lock();
        let mut state = self.admit(&guard, &catalog.session, expected)?;
        current()?;
        let changes = match command {
            UserControl::Undo { batch_id } => {
                let batch = state
                    .history
                    .iter()
                    .find(|batch| &batch.id == batch_id)
                    .ok_or_else(|| anyhow::anyhow!("原批次不存在"))?;
                ensure!(
                    matches!(batch.origin.as_str(), "automatic" | "model_candidate"),
                    "只能撤销治理批次；人工保护请显式解除，历史时点请使用会话undo/fork"
                );
                let mut changes = Vec::new();
                for change in &batch.changes {
                    ensure!(
                        catalog
                            .fragments
                            .iter()
                            .any(|fragment| fragment.info.fragment_id == change.fragment_id),
                        "批次原片段已不在此分支，不能撤销未来来源"
                    );
                    ensure!(
                        state.fragment(&change.fragment_id) == change.after,
                        PruneConflict
                    );
                    // 撤销自动治理等同人工恢复，下一建议不能马上再次删除。
                    let mut after = change.before.clone();
                    after.decision = None;
                    after.restored = true;
                    changes.push(Change {
                        fragment_id: change.fragment_id.clone(),
                        before: change.after.clone(),
                        after,
                    });
                }
                changes
            }
            UserControl::Pin { fragment_id }
            | UserControl::Restore { fragment_id }
            | UserControl::Unpin { fragment_id } => {
                ensure!(
                    catalog
                        .fragments
                        .iter()
                        .any(|fragment| &fragment.info.fragment_id == fragment_id
                            && !fragment.info.fragment_id.starts_with("legacy-")),
                    "片段不属于当前原会话或缺失原文不可恢复"
                );
                let before = state.fragment(fragment_id);
                let mut after = before.clone();
                match command {
                    UserControl::Pin { .. } => {
                        after.pinned = true;
                        after.decision = None;
                    }
                    UserControl::Restore { .. } => {
                        after.restored = true;
                        after.decision = None;
                    }
                    UserControl::Unpin { .. } => {
                        after.pinned = false;
                        after.restored = false;
                    }
                    _ => unreachable!(),
                }
                vec![Change {
                    fragment_id: fragment_id.clone(),
                    before,
                    after,
                }]
            }
        };
        for change in &changes {
            if let Some(info) = state.wire_sources.get(&change.fragment_id) {
                self.load_wire(&catalog.session, info)?;
            }
        }
        Self::batch(&mut state, "user", changes)?;
        self.save_checked(&mut guard, &mut state, current)?;
        Ok(state)
    }
    /// 先耐久领取调用/token占用。未知用量、取消或Drop无退款，也不能隐式重试同候选。
    #[allow(
        clippy::too_many_arguments,
        reason = "The durable claim checks the execution, model, session budget and governance deadline together under one lock."
    )]
    pub(crate) fn claim(
        &self,
        session: &str,
        expected: u64,
        execution: &str,
        candidate_digest: &str,
        model: &str,
        tokens: u64,
        limits: &ContextPruningLimits,
        budget_session: &str,
        session_token_limit: u64,
        session_used: u64,
        governance_started_ms: u64,
    ) -> Result<Option<ClaimedAttempt>> {
        let mut guard = self.coordination.lock();
        let mut state = self.admit(&guard, session, expected)?;
        reference(execution)?;
        limits.validate()?;
        crate::store::ensure_history_ready(&self.db, budget_session)?;
        ensure!(
            !crate::media_delivery::sources::retired(&self.db, budget_session)?,
            "预算原会话已退役"
        );
        let now = now_ms();
        ensure!(
            hash_valid(candidate_digest)
                && !model.is_empty()
                && model.len() <= 1024
                && !model.chars().any(char::is_control)
                && tokens > 0
                && governance_started_ms > 0
                && governance_started_ms <= now,
            "治理领取的候选、模型、预留或起始时间无效；未写预算或调用模型"
        );
        let root_key = digest(&execution)?;
        let closed_key = format!("root:{root_key}");
        ensure!(!guard.closed.contains(&closed_key), PruneCommitUnconfirmed);
        let mut root = self.root_governance(execution, budget_session)?;
        root.started_at_ms = root.started_at_ms.min(governance_started_ms);
        if root
            .reservations
            .iter()
            .filter(|reservation| reservation.purpose == "context_pruning")
            .count()
            >= limits.max_calls as usize
            || now < root.started_at_ms
            || now >= root.started_at_ms.saturating_add(limits.timeout_ms)
        {
            return Ok(None);
        }
        if state
            .attempts
            .iter()
            .find(|attempt| attempt.root_execution == execution)
            .is_some_and(|attempt| now >= attempt.started_at_ms.saturating_add(limits.timeout_ms))
        {
            return Ok(None);
        }
        if state
            .attempts
            .iter()
            .any(|attempt| attempt.candidate_digest == candidate_digest)
            || state
                .attempts
                .iter()
                .filter(|attempt| attempt.root_execution == execution)
                .count()
                >= limits.max_calls as usize
            || state.attempts.last().is_some_and(|attempt| {
                now < attempt.started_at_ms.saturating_add(limits.cooldown_ms)
            })
        {
            return Ok(None);
        }
        ensure!(
            state.attempts.len() < MAX_HISTORY,
            "治理预留记录满额，拒绝新调用"
        );
        let (unknown, roots) = self.unknown_reservations(budget_session)?;
        ensure!(
            !root.reservations.is_empty() || roots < 256,
            "原会话治理根保留已满，不删旧占用继续"
        );
        let session_used = session_used.max(self.recorded_tokens(budget_session)?);
        if session_token_limit > 0
            && session_used.saturating_add(unknown).saturating_add(tokens) > session_token_limit
        {
            return Ok(None);
        }
        let attempt_id = crate::types::new_id();
        root.reservations.push(RootReservation {
            id: attempt_id.clone(),
            session: session.into(),
            tokens,
            actual_tokens: None,
            purpose: pruning_purpose(),
            candidate_digest: Some(candidate_digest.into()),
        });
        state.attempts.push(Attempt {
            id: attempt_id.clone(),
            root_execution: execution.into(),
            candidate_digest: candidate_digest.into(),
            model: model.into(),
            started_at_ms: now,
            reserved_tokens: tokens,
            actual_tokens: None,
            status: "usage_unknown".into(),
        });
        // 根预留是提交边界，不得先写它再发现会话版本耗尽、字段损坏或容量已满。
        let mut next = state.clone();
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("投影版本耗尽"))?;
        Self::validate_save(&next)?;
        self.validate_root(&root, execution, budget_session)?;
        // 根领取先耐久；之后会话记录失败也不退预算，所有子执行/同档案实例共用同一根上限。
        if self
            .db
            .put_durable("context_governance_roots", &root_key, &root)
            .is_err()
        {
            guard.closed.insert(closed_key);
            guard.closed.insert(session.into());
            return Err(PruneCommitUnconfirmed.into());
        }
        self.save(&mut guard, &mut state)?;
        Ok(Some(ClaimedAttempt {
            id: attempt_id,
            revision: state.revision,
            execution: execution.into(),
            budget_session: budget_session.into(),
            session: session.into(),
            candidate_digest: candidate_digest.into(),
            model: model.into(),
            reserved_tokens: tokens,
        }))
    }
    #[cfg(test)]
    pub(crate) fn finish(
        &self,
        catalog: &Catalog,
        claim: &ClaimedAttempt,
        proposals: Option<&[Proposal]>,
        usage: Option<u64>,
        usage_durable: bool,
    ) -> Result<ProjectionState> {
        self.finish_checked(catalog, claim, proposals, usage, usage_durable, None)
    }

    pub(crate) fn finish_checked(
        &self,
        catalog: &Catalog,
        claim: &ClaimedAttempt,
        proposals: Option<&[Proposal]>,
        usage: Option<u64>,
        usage_durable: bool,
        publication: Option<ProjectionPublication<'_>>,
    ) -> Result<ProjectionState> {
        let mut guard = self.coordination.lock();
        ensure!(
            !guard.closed.contains(&catalog.session),
            PruneCommitUnconfirmed
        );
        ensure!(
            catalog.session == claim.session,
            "治理回执不属于冻结原会话，不能替换结算对象"
        );
        let mut state = self.read_unlocked(&catalog.session)?;
        let unchanged = state.revision == claim.revision;
        let attempt = state
            .attempts
            .iter_mut()
            .find(|attempt| attempt.id == claim.id)
            .ok_or_else(|| anyhow::anyhow!("治理调用领取不存在"))?;
        ensure!(
            attempt.root_execution == claim.execution
                && attempt.candidate_digest == claim.candidate_digest
                && attempt.model == claim.model
                && attempt.reserved_tokens == claim.reserved_tokens,
            "治理会话账本与宿主冻结的原领取身份不符；不重绑执行、候选、模型或预算"
        );
        ensure!(
            attempt.status == "usage_unknown",
            "治理回执已处理，禁止重复结算"
        );
        attempt.actual_tokens =
            usage.filter(|tokens| *tokens > 0 && *tokens <= attempt.reserved_tokens);
        attempt.status = if attempt.actual_tokens.is_none() {
            "receipt_unknown"
        } else if unchanged {
            "returned"
        } else {
            "stale"
        }
        .into();
        let execution = attempt.root_execution.clone();
        let actual_tokens = attempt.actual_tokens;
        let reserved_tokens = attempt.reserved_tokens;
        let candidate_digest = attempt.candidate_digest.clone();
        let root_key = digest(&execution)?;
        ensure!(
            !guard.closed.contains(&format!("root:{root_key}")),
            PruneCommitUnconfirmed
        );
        let mut root = self
            .db
            .get_bounded::<RootGovernance>("context_governance_roots", &root_key, 16 * 1024)?
            .ok_or_else(|| anyhow::anyhow!("根治理预留缺失"))?;
        let budget_session = claim.budget_session.clone();
        self.validate_root(&root, &execution, &budget_session)?;
        ensure!(
            root.reservations
                .iter()
                .any(|reservation| reservation.id == claim.id
                    && reservation.session == catalog.session
                    && reservation.purpose == "context_pruning"
                    && reservation.tokens == reserved_tokens
                    && reservation.actual_tokens.is_none()
                    && reservation
                        .candidate_digest
                        .as_deref()
                        .is_none_or(|digest| digest == candidate_digest)),
            "治理回执与原根预留的会话、用途、候选或额度不符；不发布投影或解除预留"
        );
        let confirmed_usage = match actual_tokens {
            Some(tokens) if usage_durable => self.maintenance_usage_matches(
                &budget_session,
                &claim.id,
                "context_pruning",
                tokens,
            )?,
            _ => false,
        };
        if !confirmed_usage {
            attempt.actual_tokens = None;
            if unchanged {
                attempt.status = "receipt_unknown".into();
            }
        }
        if unchanged && confirmed_usage {
            if let Some(proposals) = proposals.filter(|proposals| !proposals.is_empty()) {
                let mut candidate = state.clone();
                if Self::proposals(&mut candidate, catalog, proposals, "automatic").is_ok() {
                    state = candidate;
                }
            }
        }
        Self::next_revision(&mut state)?;
        if confirmed_usage {
            let reservation = root
                .reservations
                .iter_mut()
                .find(|reservation| {
                    reservation.id == claim.id && reservation.session == catalog.session
                })
                .ok_or_else(|| anyhow::anyhow!("根治理预留归属不符"))?;
            reservation.actual_tokens = actual_tokens;
            self.validate_root(&root, &execution, &budget_session)?;
        }
        let mut write = || -> Result<()> {
            self.persist_checked(&mut guard, &state, &|| Ok(()))?;
            if confirmed_usage {
                if let Err(error) =
                    self.db
                        .put_durable("context_governance_roots", &root_key, &root)
                {
                    guard.closed.insert(format!("root:{root_key}"));
                    guard.closed.insert(catalog.session.clone());
                    return Err(error.context(PruneCommitUnconfirmed));
                }
            }
            Ok(())
        };
        if let Some(publication) =
            publication.filter(|_| state.automatic_batch(claim.revision).is_some())
        {
            self.publish_batch(catalog, &state, publication, write)?;
        } else {
            write()?;
        }
        Ok(state)
    }
    /// peer先读共同治理原claim再取得自己的锁；不能在peer锁内反向取得本协调锁。
    pub(crate) fn validate_peer_claim(
        &self,
        claim: &crate::peer::model_gateway::PeerPruningClaim,
    ) -> Result<()> {
        let guard = self.coordination.lock();
        self.peer_claim_unlocked(&guard, claim, true)?;
        Ok(())
    }
    fn peer_claim_unlocked(
        &self,
        guard: &Coordination,
        claim: &crate::peer::model_gateway::PeerPruningClaim,
        exact_revision: bool,
    ) -> Result<(ProjectionState, RootGovernance, String)> {
        claim.validate()?;
        let caller = &claim.owner().caller;
        let session = claim.projection_session();
        let key = digest(&caller.run_id)?;
        ensure!(
            !guard.closed.contains(session) && !guard.closed.contains(&format!("root:{key}")),
            PruneCommitUnconfirmed
        );
        ensure!(
            caller.root_session != caller.evidence_session,
            "peer维护根计费与成员证据轴不能重合"
        );
        let state = self.read_unlocked(session)?;
        ensure!(
            !exact_revision || state.revision == claim.projection_revision(),
            PruneConflict
        );
        let attempt = state
            .attempts
            .iter()
            .find(|attempt| attempt.id == claim.id())
            .ok_or_else(|| anyhow::anyhow!("peer治理原会话领取缺失"))?;
        ensure!(
            attempt.root_execution == caller.run_id
                && attempt.candidate_digest == claim.candidate_digest()
                && attempt.model == claim.model()
                && attempt.reserved_tokens == claim.reserved_tokens()
                && attempt.status == "usage_unknown"
                && attempt.actual_tokens.is_none(),
            "peer治理票据与原执行、候选、模型、额度或未结状态不符；不重新签发领取"
        );
        let root = self
            .db
            .get_bounded::<RootGovernance>("context_governance_roots", &key, 16 * 1024)?
            .ok_or_else(|| anyhow::anyhow!("peer共同治理原根预留缺失"))?;
        self.validate_root(&root, &caller.run_id, &caller.root_session)?;
        ensure!(
            root.reservations
                .iter()
                .any(|reservation| reservation.id == claim.id()
                    && reservation.session == session
                    && reservation.purpose == "context_pruning"
                    && reservation.tokens == claim.reserved_tokens()
                    && reservation.actual_tokens.is_none()
                    && reservation.candidate_digest.as_deref() == Some(claim.candidate_digest())),
            "peer共同治理用途、候选、额度或预算归属不符；保留未知预留"
        );
        Ok((state, root, key))
    }
    fn peer_usage_matches(
        &self,
        session: &str,
        claim: &crate::peer::model_gateway::PeerPruningClaim,
        prompt: u64,
        completion: u64,
    ) -> Result<bool> {
        let lines: Vec<serde_json::Value> =
            self.db
                .read_lines_complete_bounded("usage", session, 16 * 1024 * 1024)?;
        let matching: Vec<_> = lines
            .iter()
            .filter(|line| line.get("id").and_then(serde_json::Value::as_str) == Some(claim.id()))
            .collect();
        ensure!(
            matching.len() <= 1,
            "peer维护同ID用量重复，不能解除预留或发布投影"
        );
        let caller = &claim.owner().caller;
        Ok(matching.first().is_some_and(|line| {
            line.get("kind").and_then(serde_json::Value::as_str) == Some(claim.purpose().as_str())
                && line.get("runId").and_then(serde_json::Value::as_str)
                    == Some(caller.run_id.as_str())
                && line.get("instanceId").and_then(serde_json::Value::as_str)
                    == Some(caller.instance_id.as_str())
                && line.get("model").and_then(serde_json::Value::as_str) == Some(claim.model())
                && line.get("promptTokens").and_then(serde_json::Value::as_u64) == Some(prompt)
                && line
                    .get("completionTokens")
                    .and_then(serde_json::Value::as_u64)
                    == Some(completion)
        }))
    }
    /// 只接受同一次具名provider返回且两轴耐久提交后的不可反序列化receipt。
    /// current不取投影锁，锁等待后及原临时文件已sync/rename前复核原owner。
    pub(crate) fn finish_peer_checked(
        &self,
        catalog: &Catalog,
        original: &ClaimedAttempt,
        proposals: Option<&[Proposal]>,
        receipt: Option<&crate::peer::model_gateway::PeerPruningReceipt>,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<ProjectionState> {
        let mut guard = self.coordination.lock();
        current()?;
        let receipt =
            receipt.ok_or_else(|| anyhow::anyhow!("peer治理没有原具名耐久回执；保留未知预留"))?;
        let claim = receipt.claim();
        let caller = &claim.owner().caller;
        ensure!(
            catalog.session == original.session
                && original.session == claim.projection_session()
                && original.id == claim.id()
                && original.revision == claim.projection_revision()
                && original.execution == caller.run_id
                && original.budget_session == caller.root_session
                && original.candidate_digest == claim.candidate_digest()
                && original.model == claim.model()
                && original.reserved_tokens == claim.reserved_tokens(),
            "peer回执不能更换原共同治理领取"
        );
        let (mut state, mut root, key) = self.peer_claim_unlocked(&guard, claim, false)?;
        let (prompt, completion) = receipt.tokens();
        let tokens = prompt
            .checked_add(completion)
            .filter(|tokens| prompt > 0 && completion > 0 && *tokens <= original.reserved_tokens)
            .ok_or_else(|| anyhow::anyhow!("peer治理精确回执用量无效；保留原预留"))?;
        ensure!(
            receipt.response().prompt_tokens == prompt
                && receipt.response().completion_tokens == completion
                && self.peer_usage_matches(&caller.root_session, claim, prompt, completion)?
                && self.peer_usage_matches(&caller.evidence_session, claim, prompt, completion)?,
            "peer治理同次回执缺少两条精确原用量，不发布建议、不重复记费或解除预留"
        );
        let unchanged = state.revision == original.revision;
        let attempt = state
            .attempts
            .iter_mut()
            .find(|attempt| attempt.id == original.id)
            .ok_or_else(|| anyhow::anyhow!("peer治理原领取缺失"))?;
        attempt.actual_tokens = Some(tokens);
        attempt.status = if unchanged { "returned" } else { "stale" }.into();
        if unchanged {
            if let Some(proposals) = proposals.filter(|proposals| !proposals.is_empty()) {
                let mut candidate = state.clone();
                if Self::proposals(&mut candidate, catalog, proposals, "automatic").is_ok() {
                    state = candidate;
                }
            }
        }
        // 若此处失权/提交未知，保持原根预留；已确认的费用不退款、不重跑补证。
        self.save_checked(&mut guard, &mut state, current)?;
        let reservation = root
            .reservations
            .iter_mut()
            .find(|reservation| {
                reservation.id == original.id && reservation.session == catalog.session
            })
            .ok_or_else(|| anyhow::anyhow!("peer共同治理原根预留消失"))?;
        reservation.actual_tokens = Some(tokens);
        if let Err(error) =
            self.db
                .put_durable_checked("context_governance_roots", &key, &root, current)
        {
            guard.closed.insert(format!("root:{key}"));
            guard.closed.insert(catalog.session.clone());
            return Err(error.context(PruneCommitUnconfirmed));
        }
        Ok(state)
    }
    /// 指令维护复用同一根token锁与未知预留集合，不另开可清零的预算桶。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reserve_instruction(
        &self,
        session: &str,
        execution: &str,
        budget_session: &str,
        candidate_digest: &str,
        tokens: u64,
        limits: &crate::config::InstructionMemoryLimits,
        session_limit: u64,
        used: u64,
    ) -> Result<Option<InstructionReservation>> {
        let mut guard = self.coordination.lock();
        limits.validate()?;
        reference(session)?;
        crate::store::ensure_history_ready(&self.db, session)?;
        crate::store::ensure_history_ready(&self.db, budget_session)?;
        ensure!(
            !crate::media_delivery::sources::retired(&self.db, session)?
                && !crate::media_delivery::sources::retired(&self.db, budget_session)?,
            "指令维护或预算原会话已退役"
        );
        ensure!(
            hash_valid(candidate_digest),
            "指令维护候选摘要无效；未写根预算或调用模型"
        );
        let key = digest(&execution)?;
        let closed = format!("root:{key}");
        ensure!(
            !guard.closed.contains(&closed) && !guard.closed.contains(session),
            PruneCommitUnconfirmed
        );
        let mut root = self.root_governance(execution, budget_session)?;
        let now = now_ms();
        let started = root.instruction_started_at_ms.unwrap_or(now);
        let calls = root
            .reservations
            .iter()
            .filter(|reservation| reservation.purpose == "instruction_memory");
        if tokens == 0
            || calls.clone().count() >= limits.max_calls as usize
            || now < started
            || now >= started.saturating_add(limits.timeout_ms)
            || calls.into_iter().any(|reservation| {
                reservation.candidate_digest.as_deref() == Some(candidate_digest)
            })
        {
            return Ok(None);
        }
        let (unknown, roots) = self.unknown_reservations(budget_session)?;
        ensure!(
            !root.reservations.is_empty() || roots < 256,
            "原会话治理根保留已满"
        );
        let used = used.max(self.recorded_tokens(budget_session)?);
        if session_limit > 0 && used.saturating_add(unknown).saturating_add(tokens) > session_limit
        {
            return Ok(None);
        }
        root.instruction_started_at_ms = Some(started);
        let id = crate::types::new_id();
        root.reservations.push(RootReservation {
            id: id.clone(),
            session: session.into(),
            tokens,
            actual_tokens: None,
            purpose: "instruction_memory".into(),
            candidate_digest: Some(candidate_digest.into()),
        });
        self.validate_root(&root, execution, budget_session)?;
        if self
            .db
            .put_durable("context_governance_roots", &key, &root)
            .is_err()
        {
            guard.closed.insert(closed);
            guard.closed.insert(session.into());
            return Err(PruneCommitUnconfirmed.into());
        }
        Ok(Some(InstructionReservation {
            id,
            execution: execution.into(),
            budget_session: budget_session.into(),
            session: session.into(),
            deadline_ms: started.saturating_add(limits.timeout_ms),
            candidate_digest: candidate_digest.into(),
            reserved_tokens: tokens,
        }))
    }
    pub(crate) fn settle_instruction(
        &self,
        claim: &InstructionReservation,
        tokens: u64,
        usage_durable: bool,
    ) -> Result<()> {
        let mut guard = self.coordination.lock();
        let key = digest(&claim.execution)?;
        let closed = format!("root:{key}");
        ensure!(
            !guard.closed.contains(&closed) && !guard.closed.contains(&claim.session),
            PruneCommitUnconfirmed
        );
        let mut root = self.root_governance(&claim.execution, &claim.budget_session)?;
        let reservation = root
            .reservations
            .iter_mut()
            .find(|reservation| {
                reservation.id == claim.id
                    && reservation.session == claim.session
                    && reservation.purpose == "instruction_memory"
                    && reservation.tokens == claim.reserved_tokens
                    && reservation
                        .candidate_digest
                        .as_deref()
                        .is_none_or(|digest| digest == claim.candidate_digest)
            })
            .ok_or_else(|| {
                anyhow::anyhow!("指令维护根预留与宿主冻结的原领取身份、候选或额度不符")
            })?;
        ensure!(reservation.actual_tokens.is_none(), "禁止重复结算指令维护");
        if !usage_durable || tokens == 0 || tokens > reservation.tokens {
            return Ok(());
        }
        if !self.maintenance_usage_matches(
            &claim.budget_session,
            &claim.id,
            "instruction_memory",
            tokens,
        )? {
            return Ok(());
        }
        reservation.actual_tokens = Some(tokens);
        if self
            .db
            .put_durable("context_governance_roots", &key, &root)
            .is_err()
        {
            guard.closed.insert(closed);
            guard.closed.insert(claim.session.clone());
            return Err(PruneCommitUnconfirmed.into());
        }
        Ok(())
    }
    pub(crate) fn history(&self) -> ProjectionHistory<'_> {
        ProjectionHistory {
            store: self,
            guard: self.coordination.lock(),
        }
    }
    #[cfg(test)]
    pub(crate) fn checkpoint(&self, session: &str, snapshot: &str) -> Result<()> {
        let mut history = self.history();
        let plan = history.prepare_checkpoint(session, snapshot)?;
        history.publish_checkpoint(session, plan)
    }
    #[cfg(test)]
    pub(crate) fn restore_checkpoint(
        &self,
        source: &str,
        target: &str,
        snapshot: Option<&str>,
    ) -> Result<()> {
        let mut history = self.history();
        let plan = history.prepare_restore(source, target, snapshot, None)?;
        history.publish(plan)
    }
}

// 旧集合只有通过严格读取的原键才能曾经成功写入。不能以冒号替换后的同名键认领旧副本。
const CHECKPOINTS: &str = "context_projection_checkpoints_v2";
impl ProjectionHistory<'_> {
    fn load(&self, session: &str, snapshot: &str) -> Result<Option<ProjectionState>> {
        crate::store::check_snapshot_ref(snapshot)?;
        let key = digest(&(session, snapshot))?;
        let mut state =
            self.store
                .db
                .get_bounded::<ProjectionState>(CHECKPOINTS, &key, MAX_STATE_BYTES)?;
        if state.is_none() && crate::fsdb::sanitize(snapshot) == snapshot {
            state = self.store.db.get_bounded(
                "context_projection_checkpoints",
                snapshot,
                MAX_STATE_BYTES,
            )?;
        }
        if let Some(state) = &state {
            state.validate(session)?;
        }
        Ok(state)
    }
    pub(crate) fn prepare_checkpoint(
        &self,
        session: &str,
        snapshot: &str,
    ) -> Result<Option<PreparedCheckpoint<ProjectionState>>> {
        ensure!(!self.guard.closed.contains(session), PruneCommitUnconfirmed);
        let state = self.store.read_unlocked(session)?;
        let existing = self.load(session, snapshot)?;
        if existing.is_none() && state.revision == 0 {
            return Ok(None);
        }
        for info in state.wire_sources.values() {
            self.store.load_wire(session, info)?;
        }
        PreparedCheckpoint::prepare(CHECKPOINTS, digest(&(session, snapshot))?, state, existing)
            .map(Some)
    }
    pub(crate) fn publish_checkpoint(
        &mut self,
        session: &str,
        plan: Option<PreparedCheckpoint<ProjectionState>>,
    ) -> Result<()> {
        if let Some(plan) = plan {
            if let Err(error) = plan.publish(&self.store.db) {
                self.guard.closed.insert(session.into());
                return Err(error.context(PruneCommitUnconfirmed));
            }
        }
        Ok(())
    }
    pub(crate) fn prepare_restore(
        &self,
        source: &str,
        target: &str,
        snapshot: Option<&str>,
        sealed_hash: Option<&Option<String>>,
    ) -> Result<Option<ProjectionRestore>> {
        reference(source)?;
        reference(target)?;
        ensure!(
            !self.guard.closed.contains(source) && !self.guard.closed.contains(target),
            PruneCommitUnconfirmed
        );
        let old = self.store.read_unlocked(target)?;
        ensure!(
            source == target || old.revision == 0,
            "分支目标已有投影记录，不能覆盖"
        );
        let restored = snapshot
            .map(|id| self.load(source, id))
            .transpose()?
            .flatten();
        if let Some(expected) = sealed_hash {
            ensure!(
                restored.as_ref().map(digest).transpose()?.as_ref() == expected.as_ref(),
                "投影检查点缺失或与轮次不符"
            );
        }
        // 未登记投影的旧轮次只保留原文，不能从当前分支借用未来的决策。
        let mut state = restored.unwrap_or_else(|| ProjectionState::empty(target));
        let source_revision = if source == target {
            old.revision
        } else {
            self.store.read_unlocked(source)?.revision
        };
        ensure!(
            state.revision <= source_revision,
            "当前投影丢失或早于恢复点，不能遗忘撤销后的领取事实"
        );
        if state.revision == 0 && old.revision == 0 {
            return Ok(None);
        }
        let mut copies = Vec::new();
        for info in state.wire_sources.values() {
            let mut fragment = self.store.load_wire(source, info)?;
            if source != target {
                fragment.session = target.into();
                ensure!(
                    serde_json::to_vec(&fragment)?.len() <= 8 * 1024 * 1024,
                    "分支原文超出完整读取上限"
                );
                let key = digest(&(target, &info.fragment_id))?;
                ensure!(
                    self.store
                        .db
                        .get_bounded::<WireSource>(
                            "context_fragment_sources",
                            &key,
                            8 * 1024 * 1024
                        )?
                        .is_none(),
                    "分支原文不得覆盖已有副本"
                );
                copies.push(fragment);
            }
        }
        state.session = target.into();
        state.revision = old.revision.max(state.revision);
        state.revision = state
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("投影版本耗尽"))?;
        // 所有分支共享同一轮原预留证据；无模型调用，不复制未来决策，不退原未知占用。
        if source == target {
            state.attempts = old.attempts.clone();
            ensure!(
                state.history.len() < MAX_HISTORY,
                "撤销投影审计已满，不删除旧证据"
            );
            state.history.push(Batch {
                id: crate::types::new_id(),
                revision: state.revision,
                origin: format!("checkpoint_restore:{}", digest(&old)?),
                changes: Vec::new(),
                before_chars: None,
                after_chars: None,
            });
        }
        ProjectionStore::validate_save(&state)?;
        Ok(Some(ProjectionRestore {
            state,
            archive: (source == target).then_some(old),
            copies,
        }))
    }
    pub(crate) fn publish(&mut self, plan: Option<ProjectionRestore>) -> Result<()> {
        let Some(plan) = plan else {
            return Ok(());
        };
        let db = &self.store.db;
        let target = &plan.state.session;
        let write = || -> Result<()> {
            if let Some(old) = &plan.archive {
                db.put_durable("context_projection_archives", &digest(old)?, old)?;
            }
            for fragment in &plan.copies {
                db.put_durable(
                    "context_fragment_sources",
                    &digest(&(target, &fragment.fragment_id))?,
                    fragment,
                )?;
            }
            db.put_durable("context_projections", target, &plan.state)
        };
        if let Err(error) = write() {
            self.guard.closed.insert(target.clone());
            return Err(error.context(PruneCommitUnconfirmed));
        }
        Ok(())
    }
}

#[cfg(test)]
impl ProjectionStore {
    #[cfg(unix)]
    pub(crate) fn with_pruning_lock_for_test<T>(&self, action: impl FnOnce() -> T) -> T {
        let _guard = self.coordination.lock();
        action()
    }

    pub(super) fn with_command_lock_for_test<T>(&self, action: impl FnOnce() -> T) -> T {
        let _guard = self.coordination.lock();
        action()
    }
}

#[cfg(test)]
mod publication_tests;
