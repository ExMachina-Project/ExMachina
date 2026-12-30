//! Core owns this durable admission barrier; process-local supervisors share it.
//! An unfinished job on reopen is evidence of uncertainty, not a retry request.
use super::*;
use parking_lot::Mutex;

#[cfg(all(test, unix))]
mod tests;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PersistedJobs {
    version: u16,
    admission_closed: bool,
    jobs: BTreeMap<String, PersistedJob>,
}

impl PersistedJobs {
    pub(crate) fn empty() -> Self {
        Self {
            version: 1,
            admission_closed: false,
            jobs: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistedJob {
    snapshot: JobSnapshot,
    fingerprint: String,
    /// 首次准入的宿主来源摘要与冻结执行/项目身份的交叉摘要；不按当前会话给旧行补签。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_binding: Option<String>,
    /// 候选先落盘但不替换已确认视图；进程崩溃不能把候选回执升级成成功。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publication_candidate: Option<JobSnapshot>,
}

struct State {
    persisted: PersistedJobs,
    readable: bool,
    closed: bool,
    publications: BTreeMap<String, JobSnapshot>,
}

/// 请求内证明不序列化，也不授予启动、重连、回收或文件读取权限。
struct ManagementProof {
    source_binding: String,
    sources: Vec<crate::types::Session>,
}

pub(super) struct PublicationView {
    ledger: Arc<BackendJobLedger>,
    job: String,
    confirmed: bool,
}
impl PublicationView {
    pub(super) fn confirm(&mut self, snapshot: &JobSnapshot) -> Result<(), String> {
        if self.job != snapshot.job_id || self.confirmed {
            return Err("发布凭证不属于原作业或已消费，不能确认其他候选".into());
        }
        self.ledger.confirm_publication(snapshot)?;
        self.confirmed = true;
        Ok(())
    }
}
impl Drop for PublicationView {
    fn drop(&mut self) {
        if !self.confirmed {
            self.ledger.abandon(&self.job);
        }
        self.ledger.state.lock().publications.remove(&self.job);
    }
}

pub(crate) struct BackendJobLedger {
    store: Arc<crate::store::Store>,
    state: Mutex<State>,
    owner: Option<Arc<crate::store::ServiceOwnerLease>>,
}

impl BackendJobLedger {
    fn valid_snapshot(snapshot: &JobSnapshot) -> bool {
        let evidence = &snapshot.evidence;
        let identity = |value: &str| {
            !value.is_empty()
                && value.len() <= 256
                && !value
                    .chars()
                    .any(|ch| ch.is_control() || ch.is_whitespace())
        };
        let valid_terminal = match snapshot.state {
            JobState::Starting | JobState::Running => {
                snapshot.end_reason.is_none()
                    && snapshot.error.is_none()
                    && snapshot.recoverable_action.is_none()
                    && !snapshot.reaped
                    && !snapshot.cancel_requested
            }
            JobState::Succeeded => {
                snapshot.end_reason == Some(JobEndReason::Completed)
                    && snapshot.error.is_none()
                    && snapshot.recoverable_action.is_none()
            }
            JobState::Failed => {
                matches!(
                    snapshot.end_reason,
                    Some(JobEndReason::ExitFailure | JobEndReason::StartFailed)
                ) && snapshot.error.is_some()
            }
            JobState::TimedOut => {
                snapshot.end_reason == Some(JobEndReason::DeadlineExceeded)
                    && snapshot.cancel_requested
            }
            JobState::Cancelled => {
                snapshot.end_reason == Some(JobEndReason::CancelRequested)
                    && snapshot.cancel_requested
            }
            JobState::Unknown => snapshot.end_reason.is_some_and(|reason| {
                matches!(
                    reason,
                    JobEndReason::DeadlineExceeded
                        | JobEndReason::CancelRequested
                        | JobEndReason::CancelFailed
                        | JobEndReason::BackendDisconnected
                        | JobEndReason::ReapFailed
                        | JobEndReason::PersistenceUnconfirmed
                        | JobEndReason::StartFailed
                        | JobEndReason::ProtocolMismatch
                        | JobEndReason::InvalidEvidence
                )
            }),
        };
        snapshot.schema_version == EXEC_BACKEND_SCHEMA_VERSION
            && !snapshot.job_id.is_empty() && snapshot.job_id.len() <= 160
            && snapshot.job_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            && valid_backend_id(&snapshot.operation_id)
            && snapshot.attempts == 1
            && snapshot.started_at_ms > 0 && snapshot.deadline_ms >= snapshot.started_at_ms
            && snapshot.summary.len() <= 4000 && snapshot.summary.chars().count() <= 1000
            && valid_backend_id(&evidence.backend_id) && identity(&evidence.root_execution_id)
            && identity(&evidence.execution_id) && identity(&evidence.evidence_session_id)
            && identity(&evidence.session_id) && evidence.execution_id != evidence.evidence_session_id
            && evidence.parent_execution_id.as_ref().is_none_or(|id| identity(id) && id != &evidence.execution_id)
            && evidence.project_id.as_ref().is_none_or(|id| identity(id))
            && evidence.project_root.as_ref().is_none_or(|path| valid_job_path(path))
            && evidence.artifacts.len() <= MAX_JOB_ARTIFACTS && evidence.logs.len() <= MAX_JOB_LOGS
            // 重开只验证历史引用的结构和冻结项目，不因文件已移除而否认旧证据。
            && evidence.artifacts.iter().all(|path| valid_job_path(path)
                && evidence.project_root.as_ref().is_some_and(|root| Path::new(path).starts_with(root)))
            && evidence.logs.iter().fold(0usize, |size, log| size.saturating_add(log.len())) <= MAX_JOB_LOG_BYTES
            && snapshot.error.as_ref().is_none_or(|error| error.len() <= 8000 && error.chars().count() <= 2000)
            && snapshot.recoverable_action.as_ref().is_none_or(|action| !action.is_empty() && action.len() <= 2048 && action.chars().count() <= 512)
            && valid_terminal
    }

    fn available(&self, state: &mut State) -> Result<(), String> {
        if !state.readable
            || self
                .owner
                .as_ref()
                .is_none_or(|owner| owner.check().is_err())
        {
            state.closed = true;
            state.persisted.admission_closed = true;
            state.readable = false;
            return Err("backend_commit_unconfirmed: 独占目录、锁或原账本不可核验；不返回缓存成功或重建证据".into());
        }
        Ok(())
    }

    pub(crate) fn open(store: Arc<crate::store::Store>) -> Self {
        let owner = store
            .acquire_service_owner(crate::store::ServiceOwner::ExecutionBackend)
            .ok();
        let loaded = store.execution_backend_jobs();
        let readable = loaded.is_ok();
        let mut persisted = loaded.unwrap_or_else(|_| PersistedJobs::empty());
        let mut valid = persisted.version == 1 && persisted.jobs.len() <= 256;
        let mut keys = BTreeSet::new();
        for (id, row) in &mut persisted.jobs {
            let candidate_pending = row.publication_candidate.is_some();
            valid &= row.publication_candidate.as_ref().is_none_or(|candidate| {
                Self::same_binding(&row.snapshot, candidate) && Self::valid_snapshot(candidate)
            });
            let snapshot = &mut row.snapshot;
            valid &= id == &snapshot.job_id
                && Self::valid_snapshot(snapshot)
                && row.fingerprint.len() == 64
                && row
                    .fingerprint
                    .bytes()
                    .all(|ch| ch.is_ascii_digit() || matches!(ch, b'a'..=b'f'))
                && row
                    .source_binding
                    .as_ref()
                    .is_none_or(|binding| Self::valid_source_binding(binding))
                && keys.insert((
                    snapshot.evidence.execution_id.clone(),
                    snapshot.operation_id.clone(),
                ));
            if candidate_pending || !snapshot.reaped || snapshot.state == JobState::Unknown {
                persisted.admission_closed = true;
                mark_unknown(
                    snapshot,
                    JobEndReason::PersistenceUnconfirmed,
                    "上次宿主未确认完整回收或候选发布；外部活动与提交待核验，没有恢复或重放作业",
                );
            }
        }
        let closed = owner.is_none() || !readable || !valid || persisted.admission_closed;
        Self {
            store,
            state: Mutex::new(State {
                persisted,
                readable: readable && valid,
                closed,
                publications: BTreeMap::new(),
            }),
            owner,
        }
    }

    pub(super) fn publication_view(self: &Arc<Self>, job: &str) -> Result<PublicationView, String> {
        let mut state = self.state.lock();
        self.available(&mut state)?;
        if state.publications.contains_key(job) {
            return Err("原作业已有发布投影在途，不能并发覆盖".into());
        }
        let previous = state
            .persisted
            .jobs
            .get(job)
            .ok_or("原作业没有耐久准入")?
            .snapshot
            .clone();
        state.publications.insert(job.into(), previous);
        Ok(PublicationView {
            ledger: self.clone(),
            job: job.into(),
            confirmed: false,
        })
    }

    fn visible(state: &State, row: &PersistedJob) -> JobSnapshot {
        if row.snapshot.end_reason == Some(JobEndReason::PersistenceUnconfirmed) {
            return row.snapshot.clone();
        }
        state
            .publications
            .get(&row.snapshot.job_id)
            .unwrap_or(&row.snapshot)
            .clone()
    }

    // 原始投影仅用于执行器内部隔离测试，管理入口必须使用 snapshots_in。
    #[cfg(test)]
    #[cfg(unix)]
    pub(super) fn snapshots(&self, session: &str) -> Result<Vec<JobSnapshot>, String> {
        let mut state = self.state.lock();
        self.available(&mut state)?;
        Ok(state
            .persisted
            .jobs
            .values()
            .filter(|row| row.snapshot.evidence.session_id == session)
            .map(|row| Self::visible(&state, row))
            .collect())
    }

    fn valid_source_binding(binding: &str) -> bool {
        binding.len() == 64
            && binding
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    }

    pub(super) fn source_digest(
        store: &crate::store::Store,
        sources: &[crate::types::Session],
    ) -> Result<String, BackendJobsReadError> {
        let frozen = sources
            .iter()
            .map(|source| crate::skill_selection::freeze_source(store, source))
            .collect::<anyhow::Result<Vec<_>>>()
            .map_err(|_| BackendJobsReadError::SourceUnavailable)?;
        for source in &frozen {
            crate::skill_selection::check_source(store, source)
                .map_err(|_| BackendJobsReadError::SourceUnavailable)?;
        }
        crate::context_pruning::digest(&frozen).map_err(|_| BackendJobsReadError::SourceUnavailable)
    }

    fn management_binding(
        snapshot: &JobSnapshot,
        source_binding: &str,
    ) -> Result<String, BackendJobsReadError> {
        let evidence = &snapshot.evidence;
        crate::context_pruning::digest(&(
            source_binding,
            &evidence.backend_id,
            &evidence.root_execution_id,
            &evidence.execution_id,
            &evidence.evidence_session_id,
            &evidence.parent_execution_id,
            &evidence.session_id,
            &evidence.project_id,
            &evidence.project_root,
        ))
        .map_err(|_| BackendJobsReadError::SourceUnavailable)
    }

    fn check_origin(
        &self,
        original: &crate::types::Session,
        project: &str,
    ) -> Result<(), BackendJobsReadError> {
        if !valid_job_path(project)
            || original.workspace.as_deref() != Some(project)
            || crate::workspace::current()
                .is_some_and(|current| current.as_path() != Path::new(project))
            || crate::workspace::pinned(project).is_err()
            || self.store.check_channel_session(original).is_err()
        {
            return Err(BackendJobsReadError::SourceUnavailable);
        }
        Ok(())
    }

    fn current_sources(
        &self,
        snapshot: &JobSnapshot,
        original: &crate::types::Session,
        project: &str,
    ) -> Result<Vec<crate::types::Session>, BackendJobsReadError> {
        self.check_origin(original, project)?;
        let evidence = &snapshot.evidence;
        if evidence.session_id != original.id
            || evidence.project_root.as_deref() != Some(project)
            || match evidence.parent_execution_id.as_deref() {
                None => evidence.root_execution_id != evidence.execution_id,
                Some(parent) => {
                    parent != evidence.root_execution_id.as_str()
                        || evidence.execution_id == evidence.root_execution_id
                }
            }
        {
            return Err(BackendJobsReadError::SourceUnavailable);
        }
        let mut sources = vec![original.clone()];
        if evidence.evidence_session_id != original.id {
            let child = self
                .store
                .get_session(&evidence.evidence_session_id)
                .map_err(|_| BackendJobsReadError::SourceUnavailable)?
                .filter(|child| child.id == evidence.evidence_session_id)
                .ok_or(BackendJobsReadError::SourceUnavailable)?;
            if child.workspace.as_deref() != Some(project)
                || child.collaboration_id.is_some()
                || child.parent_session.as_deref() != Some(original.id.as_str())
                || child.parent_upto.is_some()
                || child.group_id != original.group_id
                || child.group_type != original.group_type
                || self.store.check_learning_session(&child).is_err()
            {
                return Err(BackendJobsReadError::SourceUnavailable);
            }
            sources.push(child);
        }
        Ok(sources)
    }

    fn management_proof(
        &self,
        snapshot: &JobSnapshot,
        original: &crate::types::Session,
        project: &str,
        frozen: Option<&str>,
    ) -> Result<ManagementProof, BackendJobsReadError> {
        let sources = self.current_sources(snapshot, original, project)?;
        // JobEvidence没有会话创建身份/组快照/分区，不能从当前同名会话推断历史owner。
        let frozen = frozen
            .filter(|binding| Self::valid_source_binding(binding))
            .ok_or(BackendJobsReadError::SourceUnverified)?;
        // 验证与交付必须保存同一次冻结摘要。验证后重新freeze可能恰逢ABA并为旧行补成新代际。
        let source_binding = Self::source_digest(&self.store, &sources)?;
        if Self::management_binding(snapshot, &source_binding)? != frozen {
            return Err(BackendJobsReadError::SourceUnavailable);
        }
        Ok(ManagementProof {
            source_binding,
            sources,
        })
    }

    fn recheck_proof(
        &self,
        proof: &ManagementProof,
        project: &str,
    ) -> Result<(), BackendJobsReadError> {
        let original = proof
            .sources
            .first()
            .ok_or(BackendJobsReadError::SourceUnavailable)?;
        self.check_origin(original, project)?;
        for source in &proof.sources {
            // 使用Store的完整口径，包含group_snapshot；不能用活动ID或较浅媒体摘要代替。
            self.store
                .check_learning_session(source)
                .map_err(|_| BackendJobsReadError::SourceUnavailable)?;
        }
        if Self::source_digest(&self.store, &proof.sources)? != proof.source_binding {
            return Err(BackendJobsReadError::SourceUnavailable);
        }
        Ok(())
    }

    pub(crate) fn snapshots_in(
        &self,
        original: &crate::types::Session,
        project: &str,
    ) -> Result<Vec<JobSnapshot>, BackendJobsReadError> {
        self.snapshots_in_then(original, project, || {})
    }

    pub(super) fn snapshots_in_then(
        &self,
        original: &crate::types::Session,
        project: &str,
        prepared: impl FnOnce(),
    ) -> Result<Vec<JobSnapshot>, BackendJobsReadError> {
        let mut state = self.state.lock();
        self.available(&mut state)
            .map_err(|_| BackendJobsReadError::LedgerUnavailable)?;
        self.check_origin(original, project)?;
        let original_binding = Self::source_digest(&self.store, std::slice::from_ref(original))?;
        let mut snapshots = Vec::new();
        let mut proofs = Vec::new();
        for row in state
            .persisted
            .jobs
            .values()
            .filter(|row| row.snapshot.evidence.session_id == original.id)
        {
            let snapshot = Self::visible(&state, row);
            let proof =
                self.management_proof(&snapshot, original, project, row.source_binding.as_deref())?;
            snapshots.push(snapshot);
            proofs.push(proof);
        }
        prepared();
        self.available(&mut state)
            .map_err(|_| BackendJobsReadError::LedgerUnavailable)?;
        for proof in &proofs {
            self.recheck_proof(proof, project)?;
        }
        // 空集合也要最终核验，不让等待期间改绑被当成一次成功读取。
        self.check_origin(original, project)?;
        if Self::source_digest(&self.store, std::slice::from_ref(original))? != original_binding {
            return Err(BackendJobsReadError::SourceUnavailable);
        }
        Ok(snapshots)
    }

    pub(super) fn snapshot(&self, job: &str) -> Result<Option<JobSnapshot>, String> {
        let mut state = self.state.lock();
        self.available(&mut state)?;
        Ok(state
            .persisted
            .jobs
            .get(job)
            .map(|row| Self::visible(&state, row)))
    }

    pub(super) fn admit(
        &self,
        snapshot: &JobSnapshot,
        fingerprint: &str,
    ) -> Result<Option<JobSnapshot>, String> {
        self.admit_frozen(snapshot, fingerprint, None)
    }

    /// 调用者只能传PreparedJob在宿主校验时冻结的摘要；None的旧行不能经此接口升级。
    pub(super) fn admit_bound(
        &self,
        snapshot: &JobSnapshot,
        fingerprint: &str,
        source_binding: &str,
    ) -> Result<Option<JobSnapshot>, String> {
        self.admit_frozen(snapshot, fingerprint, Some(source_binding))
    }

    fn admit_frozen(
        &self,
        snapshot: &JobSnapshot,
        fingerprint: &str,
        source_binding: Option<&str>,
    ) -> Result<Option<JobSnapshot>, String> {
        let mut state = self.state.lock();
        self.available(&mut state)?;
        if !Self::valid_snapshot(snapshot)
            || snapshot.state != JobState::Starting
            || fingerprint.len() != 64
            || !fingerprint
                .bytes()
                .all(|ch| ch.is_ascii_digit() || matches!(ch, b'a'..=b'f'))
        {
            return Err("invalid_request: 后端准入快照或请求摘要无效；未写账本或调用启动器".into());
        }
        let frozen_binding = if let Some(frozen) = source_binding {
            let original = self
                .store
                .get_session(&snapshot.evidence.session_id)
                .map_err(|_| "backend_source_unavailable: 原来源不可完整读取")?
                .ok_or("backend_source_unavailable: 原来源不存在")?;
            let project = snapshot
                .evidence
                .project_root
                .as_deref()
                .ok_or("backend_source_unavailable: 原作业没有冻结项目")?;
            let sources = self
                .current_sources(snapshot, &original, project)
                .map_err(|error| error.to_string())?;
            let source_binding =
                Self::source_digest(&self.store, &sources).map_err(|error| error.to_string())?;
            if !Self::valid_source_binding(frozen) || source_binding != frozen {
                return Err(
                    "backend_source_unavailable: 现来源不匹配宿主已冻结摘要；未补签作业".into(),
                );
            }
            Some(
                Self::management_binding(snapshot, &source_binding)
                    .map_err(|error| error.to_string())?,
            )
        } else {
            None
        };
        if let Some(previous) = state.persisted.jobs.values().find(|row| {
            row.snapshot.evidence.execution_id == snapshot.evidence.execution_id
                && row.snapshot.operation_id == snapshot.operation_id
        }) {
            if previous.fingerprint != fingerprint {
                return Err("idempotency_conflict: 原作业ID不能绑定新参数或授权".into());
            }
            if frozen_binding.is_some() && previous.source_binding != frozen_binding {
                return Err(
                    "backend_source_unverified: 原耐久行缺少或不匹配冻结来源；不为旧作业补签"
                        .into(),
                );
            }
            return Ok(Some(Self::visible(&state, previous)));
        }
        if state.closed || self.owner.is_none() {
            return Err(
                "backend_commit_unconfirmed: 耐久准入关闭；保留证据，不重放或改用宿主".into(),
            );
        }
        if state.persisted.jobs.len() >= 256 {
            return Err("backend_limit_exceeded: 作业账本已满；不删除历史或未知证据腾出槽".into());
        }
        if state.persisted.jobs.contains_key(&snapshot.job_id) {
            return Err("idempotency_conflict: 作业身份已绑定另一执行；未覆盖原证据".into());
        }
        state.persisted.jobs.insert(
            snapshot.job_id.clone(),
            PersistedJob {
                snapshot: snapshot.clone(),
                fingerprint: fingerprint.into(),
                source_binding: frozen_binding,
                publication_candidate: None,
            },
        );
        if self
            .store
            .save_execution_backend_jobs(&state.persisted)
            .is_err()
        {
            state.closed = true;
            state.persisted.admission_closed = true;
            if let Some(row) = state.persisted.jobs.get_mut(&snapshot.job_id) {
                mark_unknown(
                    &mut row.snapshot,
                    JobEndReason::PersistenceUnconfirmed,
                    "启动准入耐久提交未知；未调用启动器",
                );
            }
            return Err("backend_commit_unconfirmed: 启动准入耐久提交未知，未调用启动器".into());
        }
        Ok(None)
    }

    fn same_binding(left: &JobSnapshot, right: &JobSnapshot) -> bool {
        left.job_id == right.job_id
            && left.schema_version == right.schema_version
            && left.operation_id == right.operation_id
            && left.operation == right.operation
            && left.attempts == right.attempts
            && left.started_at_ms == right.started_at_ms
            && left.deadline_ms == right.deadline_ms
            && left.evidence.backend_id == right.evidence.backend_id
            && left.evidence.root_execution_id == right.evidence.root_execution_id
            && left.evidence.execution_id == right.evidence.execution_id
            && left.evidence.evidence_session_id == right.evidence.evidence_session_id
            && left.evidence.parent_execution_id == right.evidence.parent_execution_id
            && left.evidence.session_id == right.evidence.session_id
            && left.evidence.project_id == right.evidence.project_id
            && left.evidence.project_root == right.evidence.project_root
    }

    pub(super) fn publish(&self, snapshot: &JobSnapshot) -> Result<(), String> {
        let mut state = self.state.lock();
        self.available(&mut state)?;
        let confirmed = state
            .publications
            .get(&snapshot.job_id)
            .or_else(|| {
                state
                    .persisted
                    .jobs
                    .get(&snapshot.job_id)
                    .map(|row| &row.snapshot)
            })
            .cloned();
        let row = state
            .persisted
            .jobs
            .get_mut(&snapshot.job_id)
            .ok_or("后端作业未持有耐久准入")?;
        if !Self::same_binding(&row.snapshot, snapshot) || !Self::valid_snapshot(snapshot) {
            state.closed = true;
            state.persisted.admission_closed = true;
            return Err("后端快照结构或证据归属无效，拒绝发布".into());
        }
        if row.snapshot.end_reason == Some(JobEndReason::PersistenceUnconfirmed)
            && snapshot.end_reason != Some(JobEndReason::PersistenceUnconfirmed)
        {
            return Err("旧耐久提交/Drop屏障尚未显式核验，迟到回执不能清除未知".into());
        }
        if snapshot.state == JobState::Unknown {
            row.snapshot = snapshot.clone();
            if let Some(confirmed) = &confirmed {
                row.snapshot.evidence = confirmed.evidence.clone();
                row.snapshot.summary = confirmed.summary.clone();
            }
            state.closed = true;
            state.persisted.admission_closed = true;
        } else {
            row.publication_candidate = Some(snapshot.clone());
        }
        if self
            .store
            .save_execution_backend_jobs(&state.persisted)
            .is_err()
        {
            state.closed = true;
            state.persisted.admission_closed = true;
            if let Some(row) = state.persisted.jobs.get_mut(&snapshot.job_id) {
                if let Some(confirmed) = &confirmed {
                    row.snapshot.evidence = confirmed.evidence.clone();
                    row.snapshot.summary = confirmed.summary.clone();
                }
                mark_unknown(
                    &mut row.snapshot,
                    JobEndReason::PersistenceUnconfirmed,
                    "后端快照耐久提交未知，不交付成功",
                );
            }
            return Err("后端快照耐久提交未知，不能交付成功或自动重试".into());
        }
        Ok(())
    }

    fn confirm_publication(&self, snapshot: &JobSnapshot) -> Result<(), String> {
        let mut state = self.state.lock();
        self.available(&mut state)?;
        if !state.publications.contains_key(&snapshot.job_id) {
            return Err("原作业没有活动发布凭证".into());
        }
        let row = state
            .persisted
            .jobs
            .get_mut(&snapshot.job_id)
            .ok_or("原作业耐久准入已丢失")?;
        if snapshot.state == JobState::Unknown {
            return if row.snapshot == *snapshot {
                Ok(())
            } else {
                Err("未知作业未完整耐久，不能确认发布".into())
            };
        }
        if row.snapshot.end_reason == Some(JobEndReason::PersistenceUnconfirmed)
            || row.publication_candidate.as_ref() != Some(snapshot)
        {
            return Err("候选发布已失效或与最终复核结果不符".into());
        }
        let previous = row.snapshot.clone();
        row.snapshot = snapshot.clone();
        row.publication_candidate = None;
        if self
            .store
            .save_execution_backend_jobs(&state.persisted)
            .is_err()
        {
            let row = state
                .persisted
                .jobs
                .get_mut(&snapshot.job_id)
                .ok_or("原作业耐久准入已丢失")?;
            row.snapshot = previous;
            row.publication_candidate = Some(snapshot.clone());
            mark_unknown(
                &mut row.snapshot,
                JobEndReason::PersistenceUnconfirmed,
                "候选发布确认耐久提交未知；不交付候选成功",
            );
            state.closed = true;
            state.persisted.admission_closed = true;
            return Err("backend_commit_unconfirmed: 候选发布确认待核验".into());
        }
        Ok(())
    }

    /// Drop never frees a slot. The prior durable Starting/Running row already
    /// closes admission on reopen even if this final uncertainty write fails.
    pub(super) fn abandon(&self, job_id: &str) {
        let mut state = self.state.lock();
        if self.owner.is_none() || !state.readable {
            return;
        }
        let confirmed = state.publications.get(job_id).cloned();
        let publishing = confirmed.is_some();
        let Some(row) = state.persisted.jobs.get_mut(job_id) else {
            return;
        };
        if row.snapshot.reaped && row.snapshot.state != JobState::Unknown && !publishing {
            return;
        }
        if let Some(confirmed) = confirmed {
            row.snapshot.evidence = confirmed.evidence;
            row.snapshot.summary = confirmed.summary;
        }
        mark_unknown(
            &mut row.snapshot,
            JobEndReason::PersistenceUnconfirmed,
            "启动或监督future未完整交付；保留耐久预留与外部活动未知，不重放",
        );
        row.snapshot.cancel_requested = true;
        state.closed = true;
        state.persisted.admission_closed = true;
        let _ = self.store.save_execution_backend_jobs(&state.persisted);
    }
}
