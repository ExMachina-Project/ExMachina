use super::model::*;
use super::model_gateway::{
    PeerMaintenancePurpose, PeerPruningCaller, PeerPruningClaim, PeerPruningOwner, PeerPruningUsage,
};
use crate::{fsdb::FsDb, store::Store, types::*};
use anyhow::{ensure, Context, Result};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, OnceLock},
};

#[derive(Default)]
struct Coordination {
    live: BTreeSet<String>,
    closed: BTreeSet<String>,
    closed_sessions: BTreeSet<String>,
    closed_projects: BTreeSet<String>,
    model_usage_unconfirmed: BTreeSet<String>,
    model_usage_sessions: BTreeSet<String>,
}
pub(crate) struct PeerStore {
    db: FsDb,
    store: Arc<Store>,
    coordination: Arc<Mutex<Coordination>>,
    #[cfg(all(test, unix))]
    before_pruning_usage_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
pub(crate) struct PeerLiveLease {
    service: Arc<PeerStore>,
    run_id: String,
}
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct RunIndex {
    ids: Vec<String>,
}
/// 这里只读共同治理的admission摘要，不取得其协调锁、不修复或结算原账本。
/// 与现有RootGovernance保持相同字段；未知字段/用途、null或损坏值不降格默认空预算。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GovernanceAdmission {
    format: u32,
    execution: String,
    budget_session: String,
    started_at_ms: u64,
    #[serde(default)]
    instruction_started_at_ms: Option<u64>,
    reservations: Vec<GovernanceAdmissionReservation>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GovernanceAdmissionReservation {
    id: String,
    session: String,
    tokens: u64,
    #[serde(default)]
    actual_tokens: Option<u64>,
    #[serde(default = "pruning_admission_purpose")]
    purpose: PeerMaintenancePurpose,
    #[serde(default)]
    candidate_digest: Option<String>,
}
fn pruning_admission_purpose() -> PeerMaintenancePurpose {
    PeerMaintenancePurpose::ContextPruning
}
#[derive(serde::Serialize, serde::Deserialize)]
struct ProjectVersion {
    workspace: String,
    epoch: u64,
    pending_run: Option<String>,
    pending_instance: Option<String>,
    #[serde(default)]
    pending_before_actions: Vec<String>,
    #[serde(default)]
    last_verification: Option<PeerWriteVerification>,
    #[serde(default)]
    verification_history: Vec<PeerWriteVerification>,
}
impl Drop for PeerLiveLease {
    fn drop(&mut self) {
        let mut coordination = self.service.coordination.lock();
        coordination.live.remove(&self.run_id);
        // 提交不确定时Drop也不能再写一份推测的快照覆盖耐久状态。
        if coordination.closed.contains(&self.run_id) {
            return;
        }
        if let Ok(mut run) = self.service.read_unlocked(&self.run_id) {
            if run.status == PeerRunStatus::Active {
                interrupt(&mut run, "运行宿主已释放，未确认工具效果须核验，不自动重放");
                if self.service.commit(&run).is_err() {
                    PeerStore::close_run(&mut coordination, &run);
                }
            }
        } else {
            coordination.closed.insert(self.run_id.clone());
        }
    }
}

impl PeerStore {
    fn coordinator(root: &std::path::Path) -> Arc<Mutex<Coordination>> {
        static COORDINATORS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Mutex<Coordination>>>>> =
            OnceLock::new();
        COORDINATORS
            .get_or_init(Default::default)
            .lock()
            .entry(root.to_path_buf())
            .or_default()
            .clone()
    }
    fn close_run(coordination: &mut Coordination, run: &PeerRun) {
        coordination.closed.insert(run.id.clone());
        coordination.closed_sessions.insert(run.session_id.clone());
        crate::round_trace::request_cancel(&run.session_id);
        for member in run.instances.values() {
            crate::round_trace::request_cancel(&member.evidence_session);
        }
    }
    pub(crate) fn open(store: Arc<Store>) -> Result<Arc<Self>> {
        let root = std::fs::canonicalize(store.root())?;
        let coordination = Self::coordinator(&root);
        Ok(Arc::new(Self {
            db: FsDb::open(root)?,
            store,
            coordination,
            #[cfg(all(test, unix))]
            before_pruning_usage_write: Mutex::new(None),
        }))
    }
    #[cfg(all(test, unix))]
    pub(crate) fn before_pruning_usage_write_for_test(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_pruning_usage_write.lock() = Some(Box::new(hook));
    }
    fn read_unlocked(&self, run_id: &str) -> Result<PeerRun> {
        id(run_id)?;
        let run: PeerRun = self
            .db
            .get_bounded("peer_runs", run_id, MAX_RUN_BYTES)?
            .ok_or(PeerNotFound)?;
        run.validate()?;
        ensure!(run.id == run_id, "平级任务存储身份不符");
        // 已结算标记不能独立解除未知占用；重开也读取两份有界完整原usage，而非只信bool。
        for attempt in run
            .model_attempts
            .values()
            .filter(|attempt| attempt.purpose == PeerModelPurpose::ContextPruning)
        {
            if let (Some(claim), Some(usage)) = (&attempt.pruning_claim, &attempt.usage) {
                ensure!(
                    self.pruning_usage_recorded(&run.session_id, claim, usage.input, usage.output)?
                        && self.pruning_usage_recorded(
                            &claim.owner().caller.evidence_session,
                            claim,
                            usage.input,
                            usage.output
                        )?,
                    "片段治理已结算标记缺少两条唯一精确原用量，不恢复执行或释放预算"
                );
            }
        }
        Ok(run)
    }
    fn commit(&self, run: &PeerRun) -> Result<()> {
        self.commit_checked(run, &|| Ok(()))
    }
    fn commit_checked(&self, run: &PeerRun, current: &dyn Fn() -> Result<()>) -> Result<()> {
        run.validate()?;
        ensure!(
            serde_json::to_vec(run)?.len() <= MAX_RUN_BYTES,
            "协作完整快照超限"
        );
        self.db
            .put_durable_checked("peer_runs", &run.id, run, current)
    }
    fn check_session(&self, run: &PeerRun, session_id: &str) -> Result<Session> {
        self.store.require_active_media_source(session_id)?;
        let session = self
            .store
            .get_session(session_id)?
            .context("平级任务会话不可见")?;
        ensure!(
            session.collaboration_id.is_none()
                && session.group_type == GroupType::Peer
                && session.group_id == run.group_id
                && session.workspace.as_deref() == Some(run.workspace.as_str()),
            "平级任务冻结组/项目不符"
        );
        ensure!(
            session.id == run.session_id
                || (session.parent_session.as_deref() == Some(run.session_id.as_str())
                    && session.parent_upto.is_none()
                    && run
                        .instances
                        .values()
                        .any(|member| member.evidence_session == session.id)),
            "跨根实例或会话引用"
        );
        Ok(session)
    }
    pub(crate) fn read(&self, session_id: &str, run_id: &str) -> Result<PeerRun> {
        let _coordination = self.coordination.lock();
        let run = self.read_unlocked(run_id)?;
        if session_id != run.session_id {
            return Err(PeerNotFound.into());
        }
        self.check_session(&run, session_id)?;
        Ok(run)
    }
    pub(crate) fn list(&self, session_id: &str) -> Result<Vec<PeerRun>> {
        id(session_id)?;
        let _coordination = self.coordination.lock();
        let index: RunIndex = self
            .db
            .get_bounded("peer_session_runs", session_id, 64 * 1024)?
            .unwrap_or_default();
        ensure!(
            index.ids.len() <= 256
                && index.ids.iter().collect::<BTreeSet<_>>().len() == index.ids.len(),
            "平级会话索引超限或重复"
        );
        index
            .ids
            .iter()
            .map(|run_id| {
                let run = self.read_unlocked(run_id)?;
                ensure!(run.session_id == session_id, "平级任务索引归属不符");
                self.check_session(&run, session_id)?;
                Ok(run)
            })
            .collect()
    }
    pub(crate) fn create(
        self: &Arc<Self>,
        session: &Session,
        objective: &str,
        scope: ToolScope,
        instances: Vec<PeerInstance>,
        requested_reporter: Option<&str>,
    ) -> Result<(PeerRun, PeerLiveLease)> {
        ensure!(
            cfg!(unix),
            "平级耐久执行暂只支持POSIX宿主，不降级非耐久存储"
        );
        ensure!(session.group_type == GroupType::Peer, "会话不是平级组");
        text(objective, 16_384)?;
        let mut coordination = self.coordination.lock();
        ensure!(
            !coordination.model_usage_sessions.contains(&session.id),
            crate::tools::ModelUsageCommitUnconfirmed
        );
        ensure!(
            !coordination.closed_sessions.contains(&session.id),
            "原会话根提交待核验，不能靠缺失索引或新根清闩"
        );
        let mut index: RunIndex = self
            .db
            .get_bounded("peer_session_runs", &session.id, 64 * 1024)?
            .unwrap_or_default();
        ensure!(
            index.ids.len() < 256,
            "本会话平级根任务达到256条硬上限，请显式创建新会话"
        );
        ensure!(
            index.ids.iter().collect::<BTreeSet<_>>().len() == index.ids.len(),
            "本会话索引包含重复根"
        );
        for previous in &index.ids {
            let previous_run = self.read_unlocked(previous)?;
            ensure!(
                previous_run.session_id == session.id
                    && previous_run.status != PeerRunStatus::Active
                    && !coordination.live.contains(previous)
                    && !coordination.closed.contains(previous)
                    && previous_run.reserved_tokens == 0,
                "原会话存在活动、未回收或模型用量待核验根，禁止新根覆盖执行身份或清零未知预留"
            );
            ensure!(
                !self.governance_unsettled(&previous_run)?,
                "原peer根仍有共同治理未知预留；新runId不能清零或补证"
            );
        }
        let instance_count = instances.len();
        let instances: BTreeMap<_, _> = instances
            .into_iter()
            .map(|instance| (instance.id.clone(), instance))
            .collect();
        ensure!(
            instance_count == instances.len(),
            "roster实例标识重复，不能静默合并"
        );
        let reporter = requested_reporter
            .map(str::to_owned)
            .or_else(|| instances.keys().next().cloned())
            .context("缺少汇报者")?;
        ensure!(
            instances.contains_key(&reporter),
            "汇报者不在本次可用实例中"
        );
        let now = now_ms();
        let mut run = PeerRun {
            schema_version: 1,
            id: new_id(),
            session_id: session.id.clone(),
            group_id: session.group_id.clone(),
            workspace: session
                .workspace
                .clone()
                .context("平级执行须冻结明确工作区")?,
            revision: 1,
            status: PeerRunStatus::Active,
            objective: objective.into(),
            constraints: objective.into(),
            started_at_ms: now,
            deadline_at_ms: now + MAX_RUN_MS,
            reporter,
            reporter_reason: if requested_reporter.is_some() {
                "用户明确指定"
            } else {
                "本次实例id稳定排序首位；无额外权限"
            }
            .into(),
            tool_scope: scope,
            instances,
            tasks: BTreeMap::new(),
            messages: Vec::new(),
            receipts: Vec::new(),
            model_calls: 0,
            reserved_tokens: 0,
            known_tokens: 0,
            blockers: Vec::new(),
            report: None,
            instruction_acceptances: BTreeMap::new(),
            model_attempts: BTreeMap::new(),
            member_turns: BTreeMap::new(),
            reporter_epoch: Some(1),
        };
        let initial = PeerTask {
            id: new_id(),
            revision: 1,
            objective: objective.into(),
            acceptance: vec!["按用户原文约束提交可核对结果；验收未确认保持review".into()],
            dependencies: Vec::new(),
            proposed_by: None,
            suggested_owner: None,
            owner: None,
            status: PeerTaskStatus::Ready,
            transfers: 0,
            transfer: None,
            evidence: Vec::new(),
            blockers: Vec::new(),
            result: None,
            completion_reason: None,
            user_accepted: false,
        };
        run.tasks.insert(initial.id.clone(), initial);
        ensure!(
            self.check_session(&run, &run.session_id)?
                .archived_at
                .is_none(),
            "归档会话不能创建平级新根；历史读取不恢复执行权"
        );
        for member in run.instances.values() {
            self.check_session(&run, &member.evidence_session)?;
        }
        if self.commit(&run).is_err() {
            Self::close_run(&mut coordination, &run);
            return Err(PeerCommitUnconfirmed.into());
        }
        index.ids.push(run.id.clone());
        if self
            .db
            .put_durable("peer_session_runs", &session.id, &index)
            .is_err()
        {
            Self::close_run(&mut coordination, &run);
            return Err(PeerCommitUnconfirmed.into());
        }
        coordination.live.insert(run.id.clone());
        Ok((
            run.clone(),
            PeerLiveLease {
                service: self.clone(),
                run_id: run.id.clone(),
            },
        ))
    }
    fn active(&self, run: &PeerRun, coordination: &Coordination) -> Result<()> {
        ensure!(
            !coordination.model_usage_unconfirmed.contains(&run.id),
            crate::tools::ModelUsageCommitUnconfirmed
        );
        ensure!(
            !coordination.closed.contains(&run.id),
            "平级任务关闭准入，提交回执待核验"
        );
        ensure!(
            self.check_session(run, &run.session_id)?
                .archived_at
                .is_none(),
            "原平级根会话已归档；不恢复执行权"
        );
        ensure!(
            coordination.live.contains(&run.id)
                && run.status == PeerRunStatus::Active
                && now_ms() < run.deadline_at_ms
                && !crate::round_trace::is_cancelled(&run.session_id),
            "平级任务已停止、过期或宿主不再运行"
        );
        Ok(())
    }
    fn actor<'a>(
        &self,
        run: &'a PeerRun,
        session_id: &str,
        agent_id: &str,
    ) -> Result<&'a PeerInstance> {
        ensure!(
            self.check_session(run, session_id)?.archived_at.is_none(),
            "平级成员证据会话已归档；不继续执行"
        );
        let member = run
            .instances
            .values()
            .find(|member| {
                member.evidence_session == session_id && member.definition_id == agent_id
            })
            .context("调用者不是本根宿主绑定实例")?;
        ensure!(
            member.status == PeerInstanceStatus::Running
                && !crate::round_trace::is_cancelled(session_id),
            "实例已停止或中断"
        );
        Ok(member)
    }
    fn update<T>(
        &self,
        run_id: &str,
        expected: Option<u64>,
        require_active: bool,
        edit: impl FnOnce(&mut PeerRun) -> Result<T>,
    ) -> Result<(PeerRun, T)> {
        self.update_checked(run_id, expected, require_active, &|| Ok(()), edit)
    }
    fn update_checked<T>(
        &self,
        run_id: &str,
        expected: Option<u64>,
        require_active: bool,
        current: &dyn Fn() -> Result<()>,
        edit: impl FnOnce(&mut PeerRun) -> Result<T>,
    ) -> Result<(PeerRun, T)> {
        let mut coordination = self.coordination.lock();
        let mut run = self.read_unlocked(run_id)?;
        ensure!(!coordination.closed.contains(run_id), PeerCommitUnconfirmed);
        current()?;
        if require_active {
            self.active(&run, &coordination)?;
        }
        if expected.is_some_and(|expected| expected != run.revision) {
            return Err(PeerConflict.into());
        }
        let result = edit(&mut run)?;
        run.revision = run.revision.checked_add(1).context("平级任务版本耗尽")?;
        if let Err(error) = self.commit_checked(&run, current) {
            if error.is::<crate::fsdb::DurableWriteRejected>() {
                return Err(error);
            }
            Self::close_run(&mut coordination, &run);
            return Err(error.context(PeerCommitUnconfirmed));
        }
        Ok((run, result))
    }
    pub(crate) fn member(
        &self,
        run_id: &str,
        session_id: &str,
        agent_id: &str,
        request: &PeerMemberRequest,
    ) -> Result<PeerReceipt> {
        id(&request.request_id)?;
        let digest = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&request.command)?)
        );
        // 同一临界区内先查幂等回执再做CAS；并发重试也不会重复变更/唤醒。
        let mut coordination = self.coordination.lock();
        let mut run = self.read_unlocked(run_id)?;
        self.active(&run, &coordination)?;
        let actor = self.actor(&run, session_id, agent_id)?.id.clone();
        ensure!(
            run.member_turns.contains_key(&actor),
            "协作操作缺少本次宿主执行轮次；旧快照不能恢复执行权"
        );
        if let Some(receipt) = run
            .receipts
            .iter()
            .find(|receipt| receipt.request_id == request.request_id && receipt.actor == actor)
        {
            ensure!(receipt.digest == digest, "同幂等键的协作内容已变化");
            return Ok(receipt.clone());
        }
        if run.revision != request.expected_revision {
            return Err(PeerConflict.into());
        }
        ensure!(run.receipts.len() < 1024, "协作操作达到根上限");
        let task_id = apply_member(&mut run, &actor, &request.command, &self.store)?;
        if matches!(
            &request.command,
            PeerMemberCommand::Claim { .. }
                | PeerMemberCommand::Transfer { .. }
                | PeerMemberCommand::AcceptTransfer { .. }
                | PeerMemberCommand::Submit { .. }
                | PeerMemberCommand::Block { .. }
        ) {
            if let Some(task_id) = &task_id {
                touch_turn_task(&mut run, &actor, task_id)?;
            }
        }
        run.revision = run.revision.checked_add(1).context("平级任务版本耗尽")?;
        let receipt = PeerReceipt {
            request_id: request.request_id.clone(),
            actor,
            digest,
            revision: run.revision,
            task_id,
        };
        run.receipts.push(receipt.clone());
        if self.commit(&run).is_err() {
            Self::close_run(&mut coordination, &run);
            return Err(PeerCommitUnconfirmed.into());
        }
        Ok(receipt)
    }
    pub(crate) fn control(
        &self,
        session_id: &str,
        run_id: &str,
        request: &PeerControlRequest,
    ) -> Result<PeerRun> {
        self.control_with_instruction_acceptance(session_id, run_id, request, None)
    }
    /// current只做宿主身份/绑定复核，不重入PeerStore或模型/网络；最终发布前再调用。
    pub(crate) fn control_checked(
        &self,
        session_id: &str,
        run_id: &str,
        request: &PeerControlRequest,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<PeerRun> {
        self.control_with_instruction_acceptance_checked(session_id, run_id, request, None, current)
    }
    pub(crate) fn control_with_instruction_acceptance(
        &self,
        session_id: &str,
        run_id: &str,
        request: &PeerControlRequest,
        acceptance: Option<PeerTaskAcceptance>,
    ) -> Result<PeerRun> {
        self.control_with_instruction_acceptance_checked(
            session_id,
            run_id,
            request,
            acceptance,
            &|| Ok(()),
        )
    }
    pub(crate) fn control_with_instruction_acceptance_checked(
        &self,
        session_id: &str,
        run_id: &str,
        request: &PeerControlRequest,
        acceptance: Option<PeerTaskAcceptance>,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<PeerRun> {
        ensure!(
            acceptance.is_none()
                || matches!(&request.command, PeerControlCommand::AcceptTask { .. }),
            "指令验收凭证仅用于用户明确验收"
        );
        ensure!(
            !matches!(
                &request.command,
                PeerControlCommand::VerifyProjectWrite { .. }
            ),
            "项目核验必须经过可信用户命令服务"
        );
        let (run, ()) = self.update_checked(
            run_id,
            Some(request.expected_revision),
            false,
            current,
            |run| {
                ensure!(run.session_id == session_id, "任务不可见");
                self.check_session(run, session_id)?;
                match &request.command {
                    PeerControlCommand::StopRun => {
                        ensure!(
                            run.status == PeerRunStatus::Active,
                            "根任务已收束，停止不会重开或改写旧结果"
                        );
                        run.status = PeerRunStatus::Cancelled;
                        for member in run.instances.values_mut() {
                            member.status = PeerInstanceStatus::Stopped;
                        }
                        run.member_turns.clear();
                        for task in run.tasks.values_mut().filter(|task| {
                            !matches!(task.status, PeerTaskStatus::Done | PeerTaskStatus::Review)
                        }) {
                            task.status = PeerTaskStatus::Cancelled;
                            task.revision += 1;
                            task.transfer = None;
                        }
                    }
                    PeerControlCommand::StopInstance { instance_id } => {
                        ensure!(run.status == PeerRunStatus::Active, "根任务已收束");
                        let member = run.instances.get_mut(instance_id).context("实例不在本根")?;
                        member.status = PeerInstanceStatus::Stopped;
                        run.member_turns.remove(instance_id);
                        for task in run.tasks.values_mut().filter(|task| {
                            task.owner.as_ref() == Some(instance_id)
                                && matches!(
                                    task.status,
                                    PeerTaskStatus::Claimed | PeerTaskStatus::Running
                                )
                        }) {
                            task.status = PeerTaskStatus::Interrupted;
                            task.revision += 1;
                            task.transfer = None;
                            task.blockers
                                .push("实例被停止；工具效果核验前不转交或重跑".into());
                        }
                        replace_reporter(run)?;
                    }
                    PeerControlCommand::SetReporter { instance_id } => {
                        ensure!(
                            run.status == PeerRunStatus::Active,
                            "根任务已收束，临时汇报角色已失效"
                        );
                        let member = run.instances.get(instance_id).context("汇报者不在本根")?;
                        ensure!(
                            !matches!(
                                member.status,
                                PeerInstanceStatus::Stopped | PeerInstanceStatus::Interrupted
                            ),
                            "汇报者不可用"
                        );
                        if run.reporter != *instance_id {
                            advance_reporter_epoch(run)?;
                            run.reporter = instance_id.clone();
                        }
                        run.reporter_reason = "用户明确替换；不改变任务/工具权限".into();
                    }
                    PeerControlCommand::AcceptTask {
                        task_id,
                        expected_task_revision,
                    } => {
                        let current = run.tasks.get(task_id).context("任务不在本根")?;
                        validate_acceptance_evidence(run, current, &self.store)?;
                        let project = self.project_state(&run.workspace)?;
                        ensure!(
                            project.pending_run.as_deref() != Some(run.id.as_str())
                                || project.pending_instance != current.owner,
                            "该实例仍有未决项目写效果，不以人工任务验收清除写屏障"
                        );
                        let task = task_mut(run, task_id, *expected_task_revision)?;
                        ensure!(
                            task.status == PeerTaskStatus::Review
                                && task.blockers.is_empty()
                                && task.completion_reason == Some(CompletionReason::Completed),
                            "只能验收无阻塞且正常返回的review任务"
                        );
                        task.status = PeerTaskStatus::Done;
                        task.user_accepted = true;
                        task.revision = task.revision.checked_add(1).context("平级任务版本耗尽")?;
                        if let Some(receipt) = &acceptance {
                            ensure!(
                                receipt.task_revision == task.revision,
                                "指令验收凭证的任务版本不符"
                            );
                            run.instruction_acceptances
                                .insert(task_id.clone(), receipt.clone());
                        }
                        refresh_ready(run)?;
                        if run.status == PeerRunStatus::Partial
                            && run
                                .tasks
                                .values()
                                .all(|task| task.status == PeerTaskStatus::Done)
                        {
                            run.status = PeerRunStatus::Completed;
                        }
                    }
                    PeerControlCommand::DisputeTask {
                        task_id,
                        expected_task_revision,
                        reason,
                    } => {
                        text(reason, 2048)?;
                        let task = task_mut(run, task_id, *expected_task_revision)?;
                        ensure!(task.blockers.len() < 16, "任务阻塞记录超限");
                        task.status = PeerTaskStatus::Blocked;
                        task.blockers.push(reason.clone());
                        task.user_accepted = false;
                        task.transfer = None;
                        task.revision += 1;
                        invalidate_dependents(run, task_id);
                        let affected: BTreeSet<_> = run
                            .tasks
                            .values()
                            .filter(|task| task.status == PeerTaskStatus::Blocked)
                            .filter_map(|task| task.owner.clone())
                            .collect();
                        for member in run.instances.values_mut().filter(|member| {
                            affected.contains(&member.id)
                                && member.status == PeerInstanceStatus::Running
                        }) {
                            member.status = PeerInstanceStatus::Interrupted;
                        }
                        run.member_turns
                            .retain(|instance_id, _| !affected.contains(instance_id));
                        if run.status == PeerRunStatus::Active {
                            replace_reporter(run)?;
                        } else if run.status == PeerRunStatus::Completed {
                            run.status = PeerRunStatus::Blocked;
                        }
                    }
                    PeerControlCommand::VerifyProjectWrite { .. } => {
                        anyhow::bail!("缺少可信用户核验身份")
                    }
                }
                let tasks = &run.tasks;
                run.instruction_acceptances.retain(|id, receipt| {
                    tasks.get(id).is_some_and(|task| {
                        task.user_accepted
                            && task.status == PeerTaskStatus::Done
                            && task.revision == receipt.task_revision
                    })
                });
                // 已交付模型措辞只是旧版本历史；后续验收/异议后的详情只展示当前宿主事实。
                if run.report.is_some() {
                    run.report = Some(super::public_report(run));
                }
                Ok(())
            },
        )?;
        // 耐久关闭准入先于传播取消；即使通知失败，迟到工具仍过active检查。
        match &request.command {
            PeerControlCommand::StopRun => {
                for member in run.instances.values() {
                    crate::round_trace::request_cancel(&member.evidence_session);
                }
                crate::round_trace::request_cancel(session_id);
            }
            PeerControlCommand::StopInstance { instance_id } => {
                crate::round_trace::request_cancel(&run.instances[instance_id].evidence_session);
            }
            _ => (),
        }
        for member in run.instances.values().filter(|member| {
            matches!(
                member.status,
                PeerInstanceStatus::Stopped | PeerInstanceStatus::Interrupted
            )
        }) {
            crate::round_trace::request_cancel(&member.evidence_session);
        }
        Ok(run)
    }
    /// 同一进程协调锁下读取当前宿主验收，不把成员自述、普通事件或旧ACL作为证据。
    /// 返回后不持有peer锁；指令锁不得反向调用此方法。
    pub(crate) fn instruction_acceptance(
        store: &Store,
        session: &str,
        project: &str,
        run_id: &str,
        task_id: &str,
    ) -> Result<Option<(PeerTaskAcceptance, String)>> {
        id(run_id)?;
        id(task_id)?;
        let root = std::fs::canonicalize(store.root())?;
        let coordination = Self::coordinator(&root);
        let guard = coordination.lock();
        ensure!(
            !guard.closed.contains(run_id) && !guard.closed_sessions.contains(session),
            PeerCommitUnconfirmed
        );
        let db = FsDb::open(root)?;
        let run: PeerRun = db
            .get_bounded("peer_runs", run_id, MAX_RUN_BYTES)?
            .ok_or(PeerNotFound)?;
        run.validate()?;
        let original = store.get_session(session)?.ok_or(PeerNotFound)?;
        ensure!(
            run.id == run_id
                && run.session_id == session
                && run.workspace == project
                && original.group_id == run.group_id
                && original.workspace.as_deref() == Some(project)
                && original.group_type == GroupType::Peer,
            PeerNotFound
        );
        let task = run.tasks.get(task_id).context("指令关联任务不在此根")?;
        let Some(receipt) = run.instruction_acceptances.get(task_id) else {
            return Ok(None);
        };
        validate_acceptance_evidence(&run, task, store)?;
        let version = crate::context_pruning::digest(&(
            run_id,
            task_id,
            task.revision,
            receipt,
            &task.evidence,
            task.completion_reason,
        ))?;
        Ok(Some((receipt.clone(), version)))
    }
    pub(crate) fn start_turn(&self, run_id: &str, instance_id: &str) -> Result<PeerRun> {
        self.update(run_id, None, true, |run| {
            if run.reporter == instance_id {
                advance_reporter_epoch(run)?;
            }
            let member = run.instances.get_mut(instance_id).context("实例不在本根")?;
            ensure!(
                member.status == PeerInstanceStatus::Idle
                    && member.delivered_sequence < member.wake_sequence,
                "没有新的实例唤醒或实例不可用"
            );
            ensure!(
                !run.member_turns.contains_key(instance_id),
                "原宿主轮次尚未收束，不能替换身份"
            );
            member.status = PeerInstanceStatus::Running;
            member.delivered_sequence = member.wake_sequence;
            let tasks = run
                .tasks
                .values()
                .filter(|task| {
                    task.owner.as_deref() == Some(instance_id)
                        && matches!(
                            task.status,
                            PeerTaskStatus::Claimed | PeerTaskStatus::Running
                        )
                })
                .map(|task| task.id.clone())
                .collect();
            run.member_turns.insert(
                instance_id.into(),
                PeerTurn {
                    id: new_id(),
                    execution_id: member.execution_id.clone(),
                    evidence_session: member.evidence_session.clone(),
                    tasks,
                    root_round: crate::round_trace::execution_id(&run.session_id),
                    member_round: crate::round_trace::execution_id(&member.evidence_session),
                },
            );
            // 缺任一实际round时旧普通/指令路径兼容，但不构造半份可用于pruning的owner。
            if let Some(turn) = run.member_turns.get_mut(instance_id) {
                if turn.root_round.is_none() || turn.member_round.is_none() {
                    turn.root_round = None;
                    turn.member_round = None;
                }
            }
            Ok(())
        })
        .map(|(run, ())| run)
    }
    /// 兼容既有本地夹具；生产调度必须带start_turn返回的轮次快照。
    #[cfg(test)]
    #[cfg(unix)]
    pub(crate) fn finish_turn(
        &self,
        run_id: &str,
        instance_id: &str,
        completion: CompletionReason,
    ) -> Result<()> {
        let started = {
            let _coordination = self.coordination.lock();
            self.read_unlocked(run_id)?
        };
        self.finish_turn_bound(&started, instance_id, completion)
    }
    pub(crate) fn finish_turn_bound(
        &self,
        started: &PeerRun,
        instance_id: &str,
        completion: CompletionReason,
    ) -> Result<()> {
        let expected = started
            .member_turns
            .get(instance_id)
            .context("收束缺少start_turn宿主轮次身份")?;
        let original = started
            .instances
            .get(instance_id)
            .context("收束实例不在原roster")?;
        ensure!(
            original.execution_id == expected.execution_id
                && original.evidence_session == expected.evidence_session,
            "原轮次实例身份不符"
        );
        self.update(&started.id, None, false, |run| {
            ensure!(run.session_id == started.session_id, "收束轮次不属于原根会话");
            let Some(turn) = run.member_turns.get(instance_id) else { return Ok(()); };
            if turn.id != expected.id || turn.execution_id != expected.execution_id || turn.evidence_session != expected.evidence_session
                || turn.root_round != expected.root_round || turn.member_round != expected.member_round {
                return Err(PeerConflict.into());
            }
            let touched = turn.tasks.clone();
            let member = run.instances.get_mut(instance_id).context("实例不在本根")?;
            ensure!(member.status == PeerInstanceStatus::Running && member.execution_id == expected.execution_id
                && member.evidence_session == expected.evidence_session, "当前轮次实例身份不符");
            member.status = PeerInstanceStatus::Idle;
            run.member_turns.remove(instance_id);
            for task in run.tasks.values_mut().filter(|task| touched.contains(&task.id) && task.owner.as_deref() == Some(instance_id)
                && matches!(task.status, PeerTaskStatus::Claimed | PeerTaskStatus::Running | PeerTaskStatus::Review)) {
                if completion == CompletionReason::Completed && task.status == PeerTaskStatus::Claimed && task.transfer.is_some() { continue; }
                task.completion_reason = Some(completion);
                if completion != CompletionReason::Completed || task.status != PeerTaskStatus::Review {
                    task.status = PeerTaskStatus::Blocked; task.transfer = None;
                    if task.blockers.len() < 16 { task.blockers.push("成员轮次未提交可验收回执或非正常完成；不将运行结束当done".into()); }
                }
                task.revision = task.revision.checked_add(1).context("平级任务版本耗尽")?;
            }
            // 即使本轮只协调、没有执行事项，真实失败也要保留在根级事实中，
            // 不能靠改坏旧review来“记录失败”，也不能因排除旧任务而吞掉失败。
            if completion != CompletionReason::Completed {
                let blocker = format!("实例{instance_id}存在{completion:?}的执行轮次；仅收束本轮事项，未改写旧任务或工具回执");
                if !run.blockers.contains(&blocker) {
                    ensure!(run.blockers.len() < 256, "根阻塞证据达到上限，不丢弃真实轮次失败");
                    run.blockers.push(blocker);
                }
            }
            Ok(())
        })?;
        Ok(())
    }
    /// 只读获取实际reporter本轮owner。旧缺代际/实际round/turn一律None，不借持久Running补签。
    fn pruning_owner_unlocked(
        &self,
        run: &PeerRun,
        coordination: &Coordination,
        caller: &PeerPruningCaller,
    ) -> Result<Option<PeerPruningOwner>> {
        for value in [
            &caller.run_id,
            &caller.root_session,
            &caller.instance_id,
            &caller.agent_id,
            &caller.evidence_session,
            &caller.root_round,
            &caller.member_round,
        ] {
            id(value)?;
        }
        self.active(run, coordination)?;
        ensure!(
            run.id == caller.run_id && run.session_id == caller.root_session,
            "片段治理caller不属于原peer预算根"
        );
        let Some(epoch) = run.reporter_epoch else {
            return Ok(None);
        };
        if run.reporter != caller.instance_id {
            return Ok(None);
        }
        let member = self.actor(run, &caller.evidence_session, &caller.agent_id)?;
        ensure!(
            member.id == caller.instance_id,
            "片段治理不能借同档案另一实例执行"
        );
        let Some(turn) = run.member_turns.get(&caller.instance_id) else {
            return Ok(None);
        };
        let (Some(root_round), Some(member_round)) = (&turn.root_round, &turn.member_round) else {
            return Ok(None);
        };
        ensure!(
            turn.execution_id == member.execution_id
                && turn.evidence_session == member.evidence_session
                && root_round == &caller.root_round
                && member_round == &caller.member_round
                && crate::round_trace::execution_id(&caller.root_session).as_deref()
                    == Some(root_round.as_str())
                && crate::round_trace::execution_id(&caller.evidence_session).as_deref()
                    == Some(member_round.as_str()),
            "片段治理原root/member round或动作execution已失效，不续签新轮次"
        );
        Ok(Some(PeerPruningOwner {
            caller: caller.clone(),
            execution_id: member.execution_id.clone(),
            turn_id: turn.id.clone(),
            reporter: run.reporter.clone(),
            reporter_epoch: epoch,
        }))
    }
    pub(crate) fn capture_pruning_owner(
        &self,
        caller: &PeerPruningCaller,
    ) -> Result<Option<PeerPruningOwner>> {
        let coordination = self.coordination.lock();
        let run = self.read_unlocked(&caller.run_id)?;
        self.pruning_owner_unlocked(&run, &coordination, caller)
    }
    fn check_pruning_owner_unlocked(
        &self,
        run: &PeerRun,
        coordination: &Coordination,
        owner: &PeerPruningOwner,
    ) -> Result<()> {
        ensure!(
            self.pruning_owner_unlocked(run, coordination, &owner.caller)?
                .as_ref()
                == Some(owner),
            "片段治理原reporter代际/turn/执行轴已变化；缺owner默认拒绝"
        );
        Ok(())
    }
    pub(crate) fn check_pruning_owner(&self, owner: &PeerPruningOwner) -> Result<()> {
        let coordination = self.coordination.lock();
        let run = self.read_unlocked(&owner.caller.run_id)?;
        self.check_pruning_owner_unlocked(&run, &coordination, owner)
    }

    /// 两领域锁不嵌套：先核共同治理原票据并释放projection锁，再等peer锁。
    /// 等锁期间projection若失效，宿主在真正发送前再validate，已写预留不退款/补claim。
    pub(crate) fn reserve_pruning_model_checked(
        &self,
        claim: &PeerPruningClaim,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        claim.validate()?;
        crate::context_pruning::ProjectionStore::open(&self.store)?.validate_peer_claim(claim)?;
        let owner = claim.owner();
        let caller = &owner.caller;
        let mut coordination = self.coordination.lock();
        let mut run = self.read_unlocked(&caller.run_id)?;
        current()?;
        self.check_pruning_owner_unlocked(&run, &coordination, owner)?;
        ensure!(
            !self.governance_unsettled_except(
                &run,
                Some((claim.id(), PeerMaintenancePurpose::ContextPruning))
            )?,
            "原peer另有未确认共同治理，不能切换成员/候选新领claim补证"
        );
        ensure!(
            !run.model_attempts.contains_key(claim.id()),
            "原治理claim已经领取，不能重试或改签用途"
        );
        ensure!(
            !run.model_attempts.values().any(|attempt| attempt.purpose
                == PeerModelPurpose::ContextPruning
                && attempt.usage.is_none()),
            "原peer治理仍有未知调用，不能新建claim补证或重复收费"
        );
        let index: RunIndex = self
            .db
            .get_bounded("peer_session_runs", &run.session_id, 64 * 1024)?
            .context("原peer会话索引缺失，不补根")?;
        ensure!(
            index.ids.contains(&run.id)
                && index.ids.len() <= 256
                && index.ids.iter().collect::<BTreeSet<_>>().len() == index.ids.len(),
            "原peer会话索引身份损坏"
        );
        for previous in index.ids.iter().filter(|id| *id != &run.id) {
            let previous = self.read_unlocked(previous)?;
            ensure!(
                previous.session_id == run.session_id
                    && !previous.model_attempts.contains_key(claim.id()),
                "治理claim已经属于原会话其他peer根；不能重新领取"
            );
        }
        ensure!(
            !self.pruning_usage_present(&run.session_id, claim.id())?
                && !self.pruning_usage_present(&caller.evidence_session, claim.id())?,
            "治理claim已有用量但没有本次原领取；不重放外部调用补证"
        );
        let tokens = claim.reserved_tokens();
        let member = run
            .instances
            .get_mut(&caller.instance_id)
            .context("片段治理原实例不存在")?;
        ensure!(
            member.model_calls < MAX_MEMBER_CALLS
                && run.model_calls < MAX_MODEL_CALLS
                && run
                    .known_tokens
                    .checked_add(run.reserved_tokens)
                    .and_then(|total| total.checked_add(tokens))
                    .is_some_and(|total| total <= 262_144),
            "片段治理原peer根/实例预算耗尽，不另开预算桶"
        );
        member.model_calls = member
            .model_calls
            .checked_add(1)
            .context("实例调用计数溢出")?;
        run.model_calls = run.model_calls.checked_add(1).context("根调用计数溢出")?;
        run.reserved_tokens = run
            .reserved_tokens
            .checked_add(tokens)
            .context("peer预留溢出")?;
        let model_claim = PeerModelClaim {
            id: claim.id().into(),
            run_id: caller.run_id.clone(),
            instance_id: caller.instance_id.clone(),
            reserved_tokens: tokens,
            model: claim.model().into(),
            request_fingerprint: claim.request_fingerprint().into(),
        };
        run.model_attempts.insert(
            claim.id().into(),
            PeerModelAttempt {
                claim: model_claim,
                usage: None,
                purpose: PeerModelPurpose::ContextPruning,
                pruning_claim: Some(claim.clone()),
            },
        );
        run.revision = run.revision.checked_add(1).context("平级版本耗尽")?;
        run.validate()?;
        ensure!(
            serde_json::to_vec(&run)?.len() <= MAX_RUN_BYTES,
            "完整peer治理领取快照超限；未写peer预算"
        );
        // commit_checked先预检完整状态/容量，真正rename之前仍在同peer锁内复核当前owner/权限。
        let committed = {
            let final_check = || {
                self.check_pruning_owner_unlocked(&run, &coordination, owner)?;
                current()
            };
            self.commit_checked(&run, &final_check)
        };
        if let Err(error) = committed {
            if error.is::<crate::fsdb::DurableWriteRejected>() {
                return Err(error);
            }
            Self::close_run(&mut coordination, &run);
            return Err(error.context(PeerCommitUnconfirmed));
        }
        Ok(())
    }

    fn pruning_usage_present(&self, session: &str, attempt: &str) -> Result<bool> {
        id(session)?;
        id(attempt)?;
        let entries: Vec<serde_json::Value> =
            self.db
                .read_lines_complete_bounded("usage", session, 16 * 1024 * 1024)?;
        let matching = entries
            .iter()
            .filter(|entry| entry.get("id").and_then(|value| value.as_str()) == Some(attempt))
            .count();
        ensure!(
            matching <= 1,
            "原模型usage ID重复；不以重复日志结算或继续调用"
        );
        Ok(matching == 1)
    }
    fn pruning_usage_recorded(
        &self,
        session: &str,
        claim: &PeerPruningClaim,
        input: u64,
        output: u64,
    ) -> Result<bool> {
        let entries: Vec<serde_json::Value> =
            self.db
                .read_lines_complete_bounded("usage", session, 16 * 1024 * 1024)?;
        let mut matching = entries
            .iter()
            .filter(|entry| entry.get("id").and_then(|value| value.as_str()) == Some(claim.id()));
        let first = matching.next();
        ensure!(matching.next().is_none(), "原治理usage回执重复");
        let Some(entry) = first else {
            return Ok(false);
        };
        let caller = &claim.owner().caller;
        ensure!(
            entry.get("runId").and_then(|value| value.as_str()) == Some(caller.run_id.as_str())
                && entry.get("instanceId").and_then(|value| value.as_str())
                    == Some(caller.instance_id.as_str())
                && entry.get("kind").and_then(|value| value.as_str())
                    == Some(claim.purpose().as_str())
                && entry.get("model").and_then(|value| value.as_str()) == Some(claim.model())
                && entry.get("promptTokens").and_then(|value| value.as_u64()) == Some(input)
                && entry
                    .get("completionTokens")
                    .and_then(|value| value.as_u64())
                    == Some(output),
            "治理usage的原claim/root/member/purpose/model或精确费用不符"
        );
        Ok(true)
    }

    /// proof仅由同次provider真实返回构造；已知费用先落账，迟到失权由最终projection发布拒绝。
    /// 不拿projection锁、不重新读取/改签当前reporter；旧receipt不可借另一claim补用量。
    pub(crate) fn settle_pruning_model(
        &self,
        claim: &PeerPruningClaim,
        proof: &PeerPruningUsage,
    ) -> Result<()> {
        claim.validate()?;
        ensure!(
            proof.claim() == claim,
            "真实治理usage proof不是该原精确claim"
        );
        let caller = &claim.owner().caller;
        let (input, output) = proof.tokens();
        let mut coordination = self.coordination.lock();
        let mut run = self.read_unlocked(&caller.run_id)?;
        ensure!(
            !coordination.closed.contains(&run.id),
            PeerCommitUnconfirmed
        );
        let attempt = run
            .model_attempts
            .get(claim.id())
            .context("本根没有精确治理预留")?;
        ensure!(
            attempt.purpose == PeerModelPurpose::ContextPruning
                && attempt.pruning_claim.as_ref() == Some(claim)
                && attempt.claim.id == claim.id()
                && attempt.claim.run_id == caller.run_id
                && attempt.claim.instance_id == caller.instance_id
                && attempt.claim.reserved_tokens == claim.reserved_tokens()
                && attempt.claim.model == claim.model()
                && attempt.claim.request_fingerprint == claim.request_fingerprint()
                && run.session_id == caller.root_session,
            "真实治理用量与原peer冻结领取不符，不重绑root/成员/用途或费用"
        );
        let usage = PeerModelUsage {
            input,
            output,
            usage_durable: true,
        };
        if let Some(previous) = &attempt.usage {
            ensure!(previous == &usage, "相同治理claim不能绑定另一份用量");
            ensure!(
                self.pruning_usage_recorded(&run.session_id, claim, input, output)?
                    && self.pruning_usage_recorded(
                        &caller.evidence_session,
                        claim,
                        input,
                        output
                    )?,
                "原耐久治理usage丢失"
            );
            return Ok(());
        }
        let accounting = (|| -> Result<()> {
            ensure!(
                coordination.live.contains(&run.id),
                "原provider宿主已释放，不由重启补签用量"
            );
            let actual = input.checked_add(output).context("治理用量溢出")?;
            ensure!(
                input > 0
                    && output > 0
                    && actual <= claim.reserved_tokens()
                    && run.reserved_tokens >= claim.reserved_tokens(),
                "治理provider用量未知或超原预留，不退款"
            );
            let member = run
                .instances
                .get(&caller.instance_id)
                .context("原治理成员不存在")?;
            ensure!(
                member.evidence_session == caller.evidence_session
                    && member.execution_id == claim.owner().execution_id
                    && member.definition_id == caller.agent_id,
                "治理原成员执行/证据轴已被改绑"
            );
            // 所有确定性状态/容量/版本先预检；部分日志成功后也不能再按缺失标记重放追加。
            let mut next = run.clone();
            next.model_attempts
                .get_mut(claim.id())
                .context("原治理claim消失")?
                .usage = Some(usage.clone());
            next.known_tokens = next
                .known_tokens
                .checked_add(actual)
                .context("治理根用量溢出")?;
            next.reserved_tokens = next
                .reserved_tokens
                .checked_sub(claim.reserved_tokens())
                .context("治理预留不符")?;
            next.revision = next.revision.checked_add(1).context("治理提交版本耗尽")?;
            next.validate()?;
            ensure!(
                serde_json::to_vec(&next)?.len() <= MAX_RUN_BYTES,
                "完整治理结算快照超限"
            );
            ensure!(
                !self.pruning_usage_present(&run.session_id, claim.id())?
                    && !self.pruning_usage_present(&caller.evidence_session, claim.id())?,
                "原usage已部分/全部写入但peer提交未知；只核验不追加或重放"
            );
            #[cfg(all(test, unix))]
            if let Some(hook) = self.before_pruning_usage_write.lock().take() {
                hook();
            }
            for session in [&run.session_id, &caller.evidence_session] {
                self.store.add_peer_maintenance_usage(
                    session,
                    claim.id(),
                    &run.id,
                    &caller.instance_id,
                    input,
                    output,
                    claim.model(),
                    claim.purpose(),
                )?;
            }
            ensure!(
                self.pruning_usage_recorded(&run.session_id, claim, input, output)?
                    && self.pruning_usage_recorded(
                        &caller.evidence_session,
                        claim,
                        input,
                        output
                    )?,
                "治理usage写后核验失败"
            );
            self.commit(&next)?;
            run = next;
            Ok(())
        })();
        if let Err(error) = accounting {
            Self::close_run(&mut coordination, &run);
            coordination.model_usage_unconfirmed.insert(run.id.clone());
            coordination
                .model_usage_sessions
                .insert(run.session_id.clone());
            return Err(error
                .context(PeerCommitUnconfirmed)
                .context(crate::tools::ModelUsageCommitUnconfirmed));
        }
        Ok(())
    }

    /// 原宿主仍持冻结root session时，即便peer文档已损坏也先关原会话准入。
    /// 参数只能来自宿主上下文/新根接纳快照，不从provider正文或模型工具参数取得。
    pub(crate) fn halt_model_usage_unconfirmed_bound(
        &self,
        run_id: &str,
        root_session: &str,
    ) -> Result<()> {
        self.halt_commit_unconfirmed_bound(run_id, root_session, true)
    }
    /// 投影/共同根提交未知也必须关闭peer新根入口；不把已确认的provider费用伪标未知。
    pub(crate) fn halt_pruning_commit_unconfirmed_bound(
        &self,
        run_id: &str,
        root_session: &str,
    ) -> Result<()> {
        self.halt_commit_unconfirmed_bound(run_id, root_session, false)
    }
    fn halt_commit_unconfirmed_bound(
        &self,
        run_id: &str,
        root_session: &str,
        model_usage: bool,
    ) -> Result<()> {
        id(run_id)?;
        id(root_session)?;
        let mut coordination = self.coordination.lock();
        coordination.closed.insert(run_id.into());
        coordination.closed_sessions.insert(root_session.into());
        if model_usage {
            coordination.model_usage_unconfirmed.insert(run_id.into());
            coordination
                .model_usage_sessions
                .insert(root_session.into());
        }
        crate::round_trace::request_cancel(root_session);
        let run: PeerRun = self
            .db
            .get_bounded("peer_runs", run_id, MAX_RUN_BYTES)?
            .ok_or(PeerNotFound)?;
        ensure!(
            run.id == run_id && run.session_id == root_session,
            "提交未知关闭不能改绑原根会话"
        );
        run.validate()?;
        Self::close_run(&mut coordination, &run);
        Ok(())
    }
    pub(crate) fn model_usage_unconfirmed(&self, run_id: &str) -> bool {
        self.coordination
            .lock()
            .model_usage_unconfirmed
            .contains(run_id)
    }
    pub(crate) fn session_model_usage_unconfirmed(&self, session: &str) -> bool {
        self.coordination
            .lock()
            .model_usage_sessions
            .contains(session)
    }

    /// 仅检查原peer根是否还保留共同治理未知占用，不取得projection锁、更不修复/结算它。
    /// 新根admission在peer锁内只读耐久文档；完整claim校验仍由原ProjectionStore负责。
    fn governance_unsettled(&self, run: &PeerRun) -> Result<bool> {
        self.governance_unsettled_except(run, None)
    }
    fn governance_unsettled_except(
        &self,
        run: &PeerRun,
        allowed_attempt: Option<(&str, PeerMaintenancePurpose)>,
    ) -> Result<bool> {
        let key = crate::context_pruning::digest(&run.id)?;
        let Some(root) = self.db.get_bounded::<GovernanceAdmission>(
            "context_governance_roots",
            &key,
            16 * 1024,
        )?
        else {
            ensure!(
                !run.model_attempts
                    .values()
                    .any(|attempt| attempt.purpose == PeerModelPurpose::ContextPruning),
                "已有peer治理票据但共同原根预算缺失，不借新根清零"
            );
            return Ok(false);
        };
        ensure!(
            root.format == 1
                && root.execution == run.id
                && root.budget_session == run.session_id
                && root.started_at_ms > 0
                && root
                    .instruction_started_at_ms
                    .is_none_or(|started| started > 0),
            "原peer共同治理账本归属损坏；不按缺失预算继续"
        );
        let reservations = &root.reservations;
        ensure!(
            reservations.len() <= 4
                && reservations
                    .iter()
                    .filter(
                        |reservation| reservation.purpose == PeerMaintenancePurpose::ContextPruning
                    )
                    .count()
                    <= 2
                && reservations
                    .iter()
                    .filter(|reservation| reservation.purpose
                        == PeerMaintenancePurpose::InstructionMemory)
                    .count()
                    <= 2,
            "原治理预留清单损坏"
        );
        for attempt in run
            .model_attempts
            .values()
            .filter(|attempt| attempt.purpose == PeerModelPurpose::ContextPruning)
        {
            let claim = attempt
                .pruning_claim
                .as_ref()
                .context("原peer治理缺完整票据")?;
            ensure!(
                reservations
                    .iter()
                    .any(|reservation| reservation.id == claim.id()
                        && reservation.session == claim.projection_session()
                        && reservation.purpose == claim.purpose()
                        && reservation.tokens == claim.reserved_tokens()
                        && reservation.candidate_digest.as_deref()
                            == Some(claim.candidate_digest())),
                "原共同治理预留与peer完整冻结票据不符；不能删除/改写原claim后继续"
            );
        }
        let mut ids = BTreeSet::new();
        let mut unknown = false;
        for reservation in reservations {
            let attempt = reservation.id.as_str();
            id(attempt)?;
            let session = reservation.session.as_str();
            id(session)?;
            let purpose = reservation.purpose.as_str();
            let tokens = reservation.tokens;
            ensure!(
                ids.insert(attempt)
                    && tokens > 0
                    && reservation.candidate_digest.as_deref().is_none_or(|value| {
                        value.len() == 64
                            && value
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    })
                    && (session == run.session_id
                        || run
                            .instances
                            .values()
                            .any(|member| member.evidence_session == session)),
                "原治理预留重复或来源/用途不符"
            );
            match reservation.actual_tokens {
                None => {
                    if Some((attempt, reservation.purpose)) != allowed_attempt {
                        unknown = true;
                    }
                }
                Some(actual) => {
                    ensure!(actual > 0 && actual <= tokens, "原治理实际用量超原预留");
                    if reservation.purpose == PeerMaintenancePurpose::ContextPruning {
                        let saved = run
                            .model_attempts
                            .get(attempt)
                            .context("共同治理已结算但原peer领取缺失；不按同金额日志补证")?;
                        let claim = saved
                            .pruning_claim
                            .as_ref()
                            .context("已结算治理缺完整原peer票据")?;
                        ensure!(
                            saved.purpose == PeerModelPurpose::ContextPruning
                                && claim.projection_session() == session
                                && claim.reserved_tokens() == tokens
                                && saved.usage.as_ref().is_some_and(|usage| usage.usage_durable
                                    && usage.input.checked_add(usage.output) == Some(actual)),
                            "共同治理已结算标记与原peer精确领取/费用不符"
                        );
                    }
                    let entries: Vec<serde_json::Value> = self.db.read_lines_complete_bounded(
                        "usage",
                        &run.session_id,
                        16 * 1024 * 1024,
                    )?;
                    let matching: Vec<_> = entries
                        .iter()
                        .filter(|entry| {
                            entry.get("id").and_then(|value| value.as_str()) == Some(attempt)
                        })
                        .collect();
                    ensure!(
                        matching.len() == 1
                            && matching[0].get("kind").and_then(|value| value.as_str())
                                == Some(purpose)
                            && matching[0]
                                .get("promptTokens")
                                .and_then(|value| value.as_u64())
                                .and_then(|input| matching[0]
                                    .get("completionTokens")
                                    .and_then(|value| value.as_u64())
                                    .and_then(|output| input.checked_add(output)))
                                == Some(actual),
                        "原治理伪已结算标记没有唯一精确根usage；不允许新根继续"
                    );
                }
            }
        }
        Ok(unknown)
    }

    pub(crate) fn reserve_model(
        &self,
        run_id: &str,
        instance_id: &str,
        tokens: u64,
        model: &str,
        request_fingerprint: &str,
    ) -> Result<PeerModelClaim> {
        self.reserve_model_for(
            run_id,
            instance_id,
            &new_id(),
            tokens,
            model,
            request_fingerprint,
            PeerModelPurpose::Ordinary,
        )
    }
    pub(crate) fn reserve_instruction_model(
        &self,
        run_id: &str,
        instance_id: &str,
        attempt: &str,
        tokens: u64,
        model: &str,
        request_fingerprint: &str,
    ) -> Result<PeerModelClaim> {
        self.reserve_model_for(
            run_id,
            instance_id,
            attempt,
            tokens,
            model,
            request_fingerprint,
            PeerModelPurpose::InstructionMemory,
        )
    }
    /// 两层预算共享claim ID而不共享退款路径；领取后不重用/改签为另一次模型调用。
    #[allow(clippy::too_many_arguments)]
    fn reserve_model_for(
        &self,
        run_id: &str,
        instance_id: &str,
        attempt: &str,
        tokens: u64,
        model: &str,
        request_fingerprint: &str,
        purpose: PeerModelPurpose,
    ) -> Result<PeerModelClaim> {
        id(attempt)?;
        ensure!(
            tokens > 0
                && tokens <= 262_144
                && !model.is_empty()
                && model.len() <= 1024
                && request_fingerprint.len() == 64
                && request_fingerprint
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit()),
            "平级模型预留参数无效"
        );
        let (_, claim) = self.update(run_id, None, true, |run| {
            ensure!(
                !run.model_attempts.contains_key(attempt),
                "模型claim ID已领取，不能复用、重试或切换维护用途"
            );
            if purpose == PeerModelPurpose::Ordinary {
                ensure!(
                    !self.governance_unsettled(run)?,
                    "原维护费用/发布仍有未知预留，不调用业务/选择器/汇报模型补证"
                );
            }
            if purpose == PeerModelPurpose::InstructionMemory {
                // 原静态指令claim仍复用自己的共同预留；不能借另一维护用途越过旧未知治理。
                ensure!(
                    !self.governance_unsettled_except(
                        run,
                        Some((attempt, PeerMaintenancePurpose::InstructionMemory))
                    )?,
                    "原peer另有未确认共同治理，不另领指令claim或追加模型补证"
                );
                ensure!(
                    run.reporter == instance_id && run.member_turns.contains_key(instance_id),
                    "前置指令维护须绑定实际汇报者执行轮次"
                );
                let member = run
                    .instances
                    .get(instance_id)
                    .context("维护实例不在原根roster")?;
                self.actor(run, &member.evidence_session, &member.definition_id)?;
                let index: RunIndex = self
                    .db
                    .get_bounded("peer_session_runs", &run.session_id, 64 * 1024)?
                    .unwrap_or_default();
                ensure!(
                    index.ids.contains(&run.id)
                        && index.ids.len() <= 256
                        && index.ids.iter().collect::<BTreeSet<_>>().len() == index.ids.len(),
                    "平级原会话索引无效"
                );
                for previous in index.ids.iter().filter(|id| *id != &run.id) {
                    let previous = self.read_unlocked(previous)?;
                    ensure!(
                        previous.session_id == run.session_id
                            && !previous.model_attempts.contains_key(attempt),
                        "维护claim ID已属于原会话其他根，不能重新领取"
                    );
                }
            }
            let member = run.instances.get_mut(instance_id).context("实例不在本根")?;
            ensure!(
                member.status == PeerInstanceStatus::Running
                    && member.model_calls < MAX_MEMBER_CALLS
                    && run.model_calls < MAX_MODEL_CALLS
                    && run
                        .known_tokens
                        .saturating_add(run.reserved_tokens)
                        .saturating_add(tokens)
                        <= 262_144,
                "平级根/实例模型预算耗尽"
            );
            member.model_calls += 1;
            run.model_calls += 1;
            run.reserved_tokens += tokens;
            let claim = PeerModelClaim {
                id: attempt.into(),
                run_id: run.id.clone(),
                instance_id: instance_id.into(),
                reserved_tokens: tokens,
                model: model.into(),
                request_fingerprint: request_fingerprint.into(),
            };
            run.model_attempts.insert(
                claim.id.clone(),
                PeerModelAttempt {
                    claim: claim.clone(),
                    usage: None,
                    purpose,
                    pruning_claim: None,
                },
            );
            Ok(claim)
        })?;
        Ok(claim)
    }
    pub(crate) fn settle_model(
        &self,
        claim: &PeerModelClaim,
        input: u64,
        output: u64,
    ) -> Result<()> {
        self.settle_model_bound(claim, None, input, output)
    }
    fn settle_model_bound(
        &self,
        claim: &PeerModelClaim,
        root_session: Option<&str>,
        input: u64,
        output: u64,
    ) -> Result<()> {
        let mut coordination = self.coordination.lock();
        let mut run = self.read_unlocked(&claim.run_id)?;
        ensure!(
            root_session.is_none_or(|root| root == run.session_id),
            "模型结算不能把宿主原根会话改绑为当前损坏字段"
        );
        ensure!(
            !coordination.closed.contains(&run.id),
            "平级模型提交待核验，保留原预留，不重放结算"
        );
        let attempt = run
            .model_attempts
            .get(&claim.id)
            .context("模型回执没有本根精确预留")?;
        ensure!(
            attempt.purpose != PeerModelPurpose::ContextPruning && attempt.pruning_claim.is_none(),
            "片段治理仅接受同次真实返回构造的具名usage proof，不走普通结算入口"
        );
        ensure!(
            &attempt.claim == claim,
            "模型回执的根/实例/模型/请求或额度不符，不能按相同金额结算其他调用"
        );
        let usage = PeerModelUsage {
            input,
            output,
            usage_durable: true,
        };
        if let Some(previous) = &attempt.usage {
            ensure!(previous == &usage, "相同模型claim不能绑定不同真实用量");
            return Ok(());
        }
        ensure!(
            coordination.live.contains(&run.id),
            "原模型调用宿主已释放；重启或恢复不能猜测结算未确认用量"
        );
        let actual = input.checked_add(output).context("模型用量溢出")?;
        ensure!(
            input > 0
                && output > 0
                && actual <= claim.reserved_tokens
                && run.reserved_tokens >= claim.reserved_tokens,
            "模型用量未知或超过原精确预留，保留未知占用"
        );
        let known = run
            .known_tokens
            .checked_add(actual)
            .context("根模型用量溢出")?;
        let member = run
            .instances
            .get(&claim.instance_id)
            .context("模型回执实例不在原根")?;
        // 两份真实用量均先耐久；部分成功、失败或重启不能提前释放原预留。
        let persist = |session: &str| match attempt.purpose {
            PeerModelPurpose::Ordinary => self.store.add_peer_model_usage(
                session,
                &claim.id,
                &run.id,
                &claim.instance_id,
                input,
                output,
                &claim.model,
            ),
            PeerModelPurpose::InstructionMemory => self.store.add_peer_maintenance_usage(
                session,
                &claim.id,
                &run.id,
                &claim.instance_id,
                input,
                output,
                &claim.model,
                PeerMaintenancePurpose::InstructionMemory,
            ),
            PeerModelPurpose::ContextPruning => anyhow::bail!("片段治理不能按普通模型回执结算"),
        };
        let persisted = persist(&run.session_id).and_then(|()| persist(&member.evidence_session));
        if persisted.is_err() {
            Self::close_run(&mut coordination, &run);
            return Err(PeerCommitUnconfirmed.into());
        }
        run.model_attempts
            .get_mut(&claim.id)
            .context("模型claim在原锁内消失")?
            .usage = Some(usage);
        run.reserved_tokens -= claim.reserved_tokens;
        run.known_tokens = known;
        run.revision = run.revision.checked_add(1).context("平级任务版本耗尽")?;
        if self.commit(&run).is_err() {
            Self::close_run(&mut coordination, &run);
            return Err(PeerCommitUnconfirmed.into());
        }
        Ok(())
    }
    /// 普通模型也在peer锁内读回该原claim；只读边界不从任意调用者参数猜测用途。
    /// 已知provider返回后的落账失败保持旧调用兼容错误，并额外带统一用量未知类型。
    pub(crate) fn settle_model_response(
        &self,
        claim: &PeerModelClaim,
        root_session: &str,
        input: u64,
        output: u64,
    ) -> Result<()> {
        self.settle_model_bound(claim, Some(root_session), input, output)
            .map_err(|error| {
                let _ = self.halt_model_usage_unconfirmed_bound(&claim.run_id, root_session);
                error.context(crate::tools::ModelUsageCommitUnconfirmed)
            })
    }
    pub(crate) fn begin_tool(
        &self,
        run_id: &str,
        session_id: &str,
        agent: &str,
        coordination_only: bool,
    ) -> Result<Option<crate::execution_actions::NodeActionBinding>> {
        if coordination_only {
            let coordination = self.coordination.lock();
            let run = self.read_unlocked(run_id)?;
            self.active(&run, &coordination)?;
            self.actor(&run, session_id, agent)?;
            return Ok(None);
        }
        let (run, task_id) = self.update(run_id, None, true, |run| {
            let actor = self.actor(run, session_id, agent)?.clone();
            if coordination_only {
                return Ok(None);
            }
            let tasks: Vec<_> = run
                .tasks
                .values()
                .filter(|task| {
                    task.owner.as_ref() == Some(&actor.id)
                        && matches!(
                            task.status,
                            PeerTaskStatus::Claimed | PeerTaskStatus::Running
                        )
                })
                .map(|task| task.id.clone())
                .collect();
            ensure!(tasks.len() == 1, "执行工具前须原子认领恰好一个可运行任务");
            let task = run.tasks.get_mut(&tasks[0]).context("任务已不存在")?;
            ensure!(
                task.transfer.is_none(),
                "转交协商中不能开始工具；接收或拒绝后显式重读"
            );
            if task.status == PeerTaskStatus::Claimed {
                task.status = PeerTaskStatus::Running;
                task.revision += 1;
            }
            let task_id = task.id.clone();
            touch_turn_task(run, &actor.id, &task_id)?;
            Ok(Some(task_id))
        })?;
        Ok(
            task_id.map(|node_id| crate::execution_actions::NodeActionBinding {
                session_id: run.session_id.clone(),
                execution_id: run
                    .instances
                    .values()
                    .find(|member| member.evidence_session == session_id)
                    .map(|member| member.execution_id.clone())
                    .unwrap_or_default(),
                graph_id: run.id,
                node_id,
            }),
        )
    }
    pub(crate) fn quiesce_for_report(&self, run_id: &str) -> Result<PeerRun> {
        self.update(run_id, None, false, |run| {
            for member in run
                .instances
                .values_mut()
                .filter(|member| member.status == PeerInstanceStatus::Running)
            {
                member.status = PeerInstanceStatus::Interrupted;
            }
            run.member_turns.clear();
            for task in run.tasks.values_mut().filter(|task| {
                matches!(
                    task.status,
                    PeerTaskStatus::Claimed | PeerTaskStatus::Running
                )
            }) {
                task.status = PeerTaskStatus::Interrupted;
                task.revision += 1;
                task.transfer = None;
                if task.blockers.len() < 16 {
                    task.blockers
                        .push("执行future已收束；未核验效果不转交或重跑".into());
                }
            }
            Ok(())
        })
        .map(|(run, ())| run)
    }
    #[cfg(test)]
    #[cfg(unix)]
    pub(crate) fn conclude(
        &self,
        run_id: &str,
        draft: Option<super::PeerReportDraft>,
    ) -> Result<PeerRun> {
        let original = {
            let _coordination = self.coordination.lock();
            self.read_unlocked(run_id)?
        };
        self.conclude_reporter_bound(run_id, draft, Some(&original))
    }
    pub(crate) fn conclude_reporter_bound(
        &self,
        run_id: &str,
        draft: Option<super::PeerReportDraft>,
        original: Option<&PeerRun>,
    ) -> Result<PeerRun> {
        self.update(run_id, None, false, |run| {
            let owner_current = original.is_some_and(|original| {
                original.id == run.id
                    && original.session_id == run.session_id
                    && original.reporter == run.reporter
                    && original.reporter_epoch.is_some()
                    && original.reporter_epoch == run.reporter_epoch
            });
            let model_summary = draft
                .filter(|draft| {
                    owner_current
                        && run.status == PeerRunStatus::Active
                        && draft.text.len() <= 16_384
                        && super::report_digest(run)
                            .is_ok_and(|digest| digest == draft.basis_digest)
                })
                .map(|draft| draft.text);
            if run.status == PeerRunStatus::Active {
                run.member_turns.clear();
                for member in run
                    .instances
                    .values_mut()
                    .filter(|member| member.status == PeerInstanceStatus::Running)
                {
                    member.status = PeerInstanceStatus::Interrupted;
                }
                for task in run.tasks.values_mut().filter(|task| {
                    matches!(
                        task.status,
                        PeerTaskStatus::Claimed | PeerTaskStatus::Running
                    )
                }) {
                    task.status = PeerTaskStatus::Interrupted;
                    task.revision += 1;
                    task.transfer = None;
                    if task.blockers.len() < 16 {
                        task.blockers
                            .push("根运行已收束；未核验执行不得自动重放".into());
                    }
                }
                run.status = if run
                    .tasks
                    .values()
                    .all(|task| task.status == PeerTaskStatus::Done)
                {
                    PeerRunStatus::Completed
                } else if run.tasks.values().any(|task| {
                    matches!(task.status, PeerTaskStatus::Review | PeerTaskStatus::Done)
                }) {
                    PeerRunStatus::Partial
                } else {
                    PeerRunStatus::Blocked
                };
                if run.blockers.is_empty() && run.status != PeerRunStatus::Completed {
                    run.blockers
                        .push("没有新的有界推进；review待用户验收，受阻项不自动唤醒".into());
                }
            }
            let deterministic = super::public_report(run);
            let report = model_summary
                .map(|summary| format!("{summary}\n\n{deterministic}"))
                .unwrap_or(deterministic);
            ensure!(report.len() <= 32_768, "汇报超限");
            run.report = Some(report);
            Ok(())
        })
        .map(|(run, ())| run)
    }
    pub(crate) fn prepare_reporter(&self, run_id: &str) -> Result<PeerRun> {
        self.update(run_id, None, true, |run| {
            replace_reporter(run)?;
            advance_reporter_epoch(run)?;
            let member = run.instances.get_mut(&run.reporter).context("没有汇报者")?;
            ensure!(
                member.status == PeerInstanceStatus::Idle,
                "汇报者仍在执行或不可用"
            );
            ensure!(
                !run.member_turns.contains_key(&run.reporter),
                "执行轮次尚未收束，不能复用为汇报轮次"
            );
            member.status = PeerInstanceStatus::Running;
            let mut turn = PeerTurn {
                id: new_id(),
                execution_id: member.execution_id.clone(),
                evidence_session: member.evidence_session.clone(),
                tasks: BTreeSet::new(),
                root_round: crate::round_trace::execution_id(&run.session_id),
                member_round: crate::round_trace::execution_id(&member.evidence_session),
            };
            if turn.root_round.is_none() || turn.member_round.is_none() {
                turn.root_round = None;
                turn.member_round = None;
            }
            run.member_turns.insert(run.reporter.clone(), turn);
            Ok(())
        })
        .map(|(run, ())| run)
    }
    /// 同进程协调下核验最终版本并发布；迟到的用户异议先提交时旧报告不交付。
    /// deliver只允许本地同步落盘/摘要事件，不允许在此锁内await或发送模型/工具请求。
    pub(crate) fn publish_report(
        &self,
        expected: &PeerRun,
        deliver: impl FnOnce(&PeerRun) -> Result<()>,
    ) -> Result<()> {
        let coordination = self.coordination.lock();
        let current = self.read_unlocked(&expected.id)?;
        ensure!(
            !coordination.closed.contains(&current.id),
            "报告提交待核验，不交付推测结果"
        );
        self.check_session(&current, &expected.session_id)?;
        if current.revision != expected.revision
            || current.report != expected.report
            || current.reporter != expected.reporter
            || current.reporter_epoch != expected.reporter_epoch
        {
            return Err(PeerConflict.into());
        }
        deliver(&current)
    }
    pub(crate) fn finish_reporter_bound(&self, expected: &PeerRun) -> Result<()> {
        let owner = expected
            .member_turns
            .get(&expected.reporter)
            .context("汇报收尾缺少原真实轮次")?;
        self.update(&expected.id, None, false, |run| {
            ensure!(
                run.session_id == expected.session_id
                    && run.reporter == expected.reporter
                    && run.reporter_epoch == expected.reporter_epoch
                    && run
                        .member_turns
                        .get(&expected.reporter)
                        .is_some_and(|turn| turn.id == owner.id
                            && turn.execution_id == owner.execution_id
                            && turn.evidence_session == owner.evidence_session
                            && turn.root_round == owner.root_round
                            && turn.member_round == owner.member_round),
                "迟到汇报不能收束新reporter或新轮次"
            );
            let member = run
                .instances
                .get_mut(&expected.reporter)
                .context("原汇报实例不存在")?;
            ensure!(
                member.status == PeerInstanceStatus::Running,
                "原汇报轮次已收束"
            );
            member.status = PeerInstanceStatus::Idle;
            run.member_turns.remove(&expected.reporter);
            Ok(())
        })?;
        Ok(())
    }
    pub(crate) fn check_reporter_bound(&self, expected: &PeerRun) -> Result<()> {
        let coordination = self.coordination.lock();
        let run = self.read_unlocked(&expected.id)?;
        self.active(&run, &coordination)?;
        let original = expected
            .instances
            .get(&expected.reporter)
            .context("汇报缺少原成员")?;
        let current = self.actor(&run, &original.evidence_session, &original.definition_id)?;
        ensure!(
            run.session_id == expected.session_id
                && run.reporter == expected.reporter
                && current.id == expected.reporter
                && run.reporter_epoch == expected.reporter_epoch
                && expected.member_turns.contains_key(&expected.reporter)
                && run.member_turns.get(&expected.reporter)
                    == expected.member_turns.get(&expected.reporter),
            "汇报原reporter代际/本轮owner已变化，不发送或发布旧正文"
        );
        let turn = &run.member_turns[&run.reporter];
        if let (Some(root), Some(member)) = (&turn.root_round, &turn.member_round) {
            ensure!(
                crate::round_trace::execution_id(&run.session_id).as_ref() == Some(root)
                    && crate::round_trace::execution_id(&current.evidence_session).as_ref()
                        == Some(member),
                "原汇报round已变化"
            );
        }
        Ok(())
    }
    #[cfg(all(test, unix))]
    pub(crate) fn recover(
        &self,
        session_id: &str,
        run_id: &str,
        expected_revision: u64,
    ) -> Result<PeerRun> {
        self.recover_checked(session_id, run_id, expected_revision, &|| Ok(()))
    }
    pub(crate) fn recover_checked(
        &self,
        session_id: &str,
        run_id: &str,
        expected_revision: u64,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<PeerRun> {
        let mut coordination = self.coordination.lock();
        let mut run = self.read_unlocked(run_id)?;
        ensure!(!coordination.closed.contains(run_id), PeerCommitUnconfirmed);
        current()?;
        ensure!(!coordination.live.contains(run_id), "任务宿主仍在运行");
        ensure!(run.session_id == session_id, "任务不可见");
        self.check_session(&run, session_id)?;
        if run.revision != expected_revision {
            return Err(PeerConflict.into());
        }
        if run.status == PeerRunStatus::Active {
            interrupt(&mut run, "重启后无活动宿主；待审批和未知写效果只核验不重放");
        }
        run.revision = run.revision.checked_add(1).context("平级任务版本耗尽")?;
        if let Err(error) = self.commit_checked(&run, current) {
            if error.is::<crate::fsdb::DurableWriteRejected>() {
                return Err(error);
            }
            Self::close_run(&mut coordination, &run);
            return Err(error.context(PeerCommitUnconfirmed));
        }
        Ok(run)
    }

    pub(crate) fn stop_bound_session(&self, session: &Session) -> Result<Vec<String>> {
        let root = if session.parent_upto.is_none() {
            session.parent_session.as_deref().unwrap_or(&session.id)
        } else {
            &session.id
        };
        let mut stopped = Vec::new();
        for run in self.list(root)? {
            if run.status != PeerRunStatus::Active {
                continue;
            }
            let command = if run.session_id == session.id {
                PeerControlCommand::StopRun
            } else if let Some(member) = run
                .instances
                .values()
                .find(|member| member.evidence_session == session.id)
            {
                PeerControlCommand::StopInstance {
                    instance_id: member.id.clone(),
                }
            } else {
                continue;
            };
            let run = self.control(
                root,
                &run.id,
                &PeerControlRequest {
                    expected_revision: run.revision,
                    command,
                },
            )?;
            stopped.extend(
                run.instances
                    .values()
                    .filter(|member| member.status == PeerInstanceStatus::Stopped)
                    .map(|member| member.evidence_session.clone()),
            );
        }
        Ok(stopped)
    }

    /// 项目写入的耐久未决标记。Drop/进程重启不清除；其他根也不能用新实例绕过。
    pub(crate) fn project_version(&self, workspace: &str) -> Result<u64> {
        let _coordination = self.coordination.lock();
        Ok(self.project_state(workspace)?.epoch)
    }
    fn project_state(&self, workspace: &str) -> Result<ProjectVersion> {
        let key = format!("{:x}", Sha256::digest(workspace.as_bytes()));
        let mut state: ProjectVersion = self
            .db
            .get_bounded("peer_projects", &key, 2 * 1024 * 1024)?
            .unwrap_or(ProjectVersion {
                workspace: workspace.into(),
                epoch: 0,
                pending_run: None,
                pending_instance: None,
                pending_before_actions: Vec::new(),
                last_verification: None,
                verification_history: Vec::new(),
            });
        if let Some(last) = state.last_verification.as_ref().filter(|last| {
            !state
                .verification_history
                .iter()
                .any(|entry| entry.epoch == last.epoch)
        }) {
            state.verification_history.push(last.clone());
        }
        ensure!(
            state.workspace == workspace
                && state.pending_run.is_some() == state.pending_instance.is_some()
                && state.pending_before_actions.len() <= 2000
                && state.verification_history.len() <= 256,
            "共享项目版本身份或写屏障无效"
        );
        let mut previous = 0;
        for entry in &state.verification_history {
            id(&entry.run_id)?;
            id(&entry.instance_id)?;
            text(&entry.evidence, 4096)?;
            text(&entry.actor, 512)?;
            ensure!(
                entry.epoch > previous
                    && entry.epoch < state.epoch
                    && entry.action_digest.len() == 64
                    && entry
                        .action_digest
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit()),
                "项目核验历史身份/版本无效"
            );
            previous = entry.epoch;
        }
        Ok(state)
    }
    pub(crate) fn start_project_write(
        &self,
        run_id: &str,
        instance_id: &str,
        observed: u64,
    ) -> Result<u64> {
        let mut coordination = self.coordination.lock();
        let run = self.read_unlocked(run_id)?;
        self.active(&run, &coordination)?;
        ensure!(
            !coordination.closed_projects.contains(&run.workspace),
            "共享项目提交回执未知，所有新根写入均已关闭"
        );
        let member = run
            .instances
            .get(instance_id)
            .context("项目写实例不在本根")?;
        self.actor(&run, &member.evidence_session, &member.definition_id)?;
        let mut state = self.project_state(&run.workspace)?;
        ensure!(
            state.pending_run.is_none() && state.pending_instance.is_none(),
            "共享项目存在未决写效果，必须只读核验；不能靠新任务清除"
        );
        ensure!(state.epoch == observed, "共享项目版本已变化，拒绝陈旧写入");
        state.epoch = state.epoch.checked_add(1).context("共享项目版本耗尽")?;
        state.pending_run = Some(run.id.clone());
        state.pending_instance = Some(instance_id.into());
        state.pending_before_actions = self
            .store
            .bounded_tool_actions(&run.session_id)?
            .into_iter()
            .map(|action| action.id)
            .collect();
        let key = format!("{:x}", Sha256::digest(run.workspace.as_bytes()));
        if self.db.put_durable("peer_projects", &key, &state).is_err() {
            coordination.closed_projects.insert(run.workspace.clone());
            Self::close_run(&mut coordination, &run);
            return Err(PeerCommitUnconfirmed.into());
        }
        Ok(state.epoch)
    }
    pub(crate) fn finish_project_write(&self, run_id: &str, instance_id: &str) -> Result<()> {
        let mut coordination = self.coordination.lock();
        let run = self.read_unlocked(run_id)?;
        let member = run
            .instances
            .get(instance_id)
            .context("项目写实例不在本根")?;
        ensure!(
            !coordination.closed_projects.contains(&run.workspace),
            "共享项目提交回执未知，不自动解锁"
        );
        let mut state = self.project_state(&run.workspace)?;
        ensure!(
            state.pending_run.as_deref() == Some(run_id)
                && state.pending_instance.as_deref() == Some(instance_id),
            "项目写lease不符"
        );
        let actions: Vec<_> = self
            .store
            .bounded_tool_actions(&run.session_id)?
            .into_iter()
            .filter(|action| {
                action.evidence_session_id == member.evidence_session
                    && action.effect == crate::execution_actions::ActionEffect::MayWrite
                    && action.node.as_ref().is_some_and(|binding| {
                        binding.graph_id == run.id && binding.execution_id == member.execution_id
                    })
                    && !state.pending_before_actions.contains(&action.id)
            })
            .collect();
        ensure!(
            !actions.is_empty()
                && actions.iter().all(|action| action.state
                    == crate::execution_actions::ActionState::Returned
                    && !action.requires_verification
                    && action.result_ok == Some(true)
                    && action.receipt_recorded_at.is_some()),
            "共享项目写效果未确认；保留耐久写屏障，禁止自动解锁或重放"
        );
        state.pending_run = None;
        state.pending_instance = None;
        state.pending_before_actions.clear();
        let key = format!("{:x}", Sha256::digest(run.workspace.as_bytes()));
        if self.db.put_durable("peer_projects", &key, &state).is_err() {
            coordination.closed_projects.insert(run.workspace.clone());
            Self::close_run(&mut coordination, &run);
            return Err(PeerCommitUnconfirmed.into());
        }
        Ok(())
    }

    fn project_view(
        &self,
        run: &PeerRun,
        state: &ProjectVersion,
        coordination: &Coordination,
    ) -> Result<Option<PeerProjectWriteView>> {
        let pending = state.pending_run.as_deref() == Some(run.id.as_str());
        let verification = state
            .verification_history
            .iter()
            .rev()
            .find(|verification| verification.run_id == run.id)
            .cloned();
        if !pending && verification.is_none() {
            return Ok(None);
        }
        let actions: Vec<_> = if pending {
            let member = run
                .instances
                .get(
                    state
                        .pending_instance
                        .as_deref()
                        .context("项目屏障缺少实例")?,
                )
                .context("项目屏障实例不在原根")?;
            self.store
                .bounded_tool_actions(&run.session_id)?
                .into_iter()
                .filter(|action| {
                    action.evidence_session_id == member.evidence_session
                        && action.effect == crate::execution_actions::ActionEffect::MayWrite
                        && action.node.as_ref().is_some_and(|binding| {
                            binding.graph_id == run.id
                                && binding.execution_id == member.execution_id
                        })
                        && !state.pending_before_actions.contains(&action.id)
                })
                .collect()
        } else {
            Vec::new()
        };
        let digest = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(
                &state.workspace,
                state.epoch,
                &state.pending_run,
                &state.pending_instance,
                &actions
            ))?)
        );
        Ok(Some(PeerProjectWriteView {
            epoch: state.epoch,
            pending_instance: if pending {
                state.pending_instance.clone()
            } else {
                None
            },
            action_digest: digest,
            actions,
            has_live_host: coordination.live.contains(&run.id),
            storage_unconfirmed: coordination.closed_projects.contains(&run.workspace)
                || coordination.closed.contains(&run.id),
            last_verification: verification,
        }))
    }

    pub(crate) fn view(&self, session_id: &str, run_id: &str) -> Result<PeerRunView> {
        let coordination = self.coordination.lock();
        let run = self.read_unlocked(run_id)?;
        if run.session_id != session_id {
            return Err(PeerNotFound.into());
        }
        self.check_session(&run, session_id)?;
        let mut view = run.view();
        view.project_write =
            self.project_view(&run, &self.project_state(&run.workspace)?, &coordination)?;
        Ok(view)
    }

    /// 仅确认旧写者已静止后的显式用户核验。单文档原子保存核验与清屏障；
    /// 原始失败/未知工具证据和任务状态保持不变，不启动任务，不返还预算。
    #[cfg(all(test, unix))]
    pub(crate) fn verify_project_write(
        &self,
        session_id: &str,
        run_id: &str,
        request: &PeerControlRequest,
        actor: &str,
    ) -> Result<PeerRun> {
        self.verify_project_write_checked(session_id, run_id, request, actor, &|| Ok(()))
    }
    pub(crate) fn verify_project_write_checked(
        &self,
        session_id: &str,
        run_id: &str,
        request: &PeerControlRequest,
        actor: &str,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<PeerRun> {
        let PeerControlCommand::VerifyProjectWrite {
            expected_epoch,
            action_digest,
            writer_quiescent,
            resolution,
            evidence,
        } = &request.command
        else {
            anyhow::bail!("不是项目核验命令");
        };
        text(evidence, 4096)?;
        text(actor, 512)?;
        ensure!(*writer_quiescent, "须先在只读/外部核验中确认旧写者均已静止");
        let mut coordination = self.coordination.lock();
        let run = self.read_unlocked(run_id)?;
        ensure!(
            !coordination.closed.contains(run_id)
                && !coordination.closed_projects.contains(&run.workspace),
            PeerCommitUnconfirmed
        );
        current()?;
        if run.session_id != session_id {
            return Err(PeerNotFound.into());
        }
        self.check_session(&run, session_id)?;
        if run.revision != request.expected_revision {
            return Err(PeerConflict.into());
        }
        ensure!(
            !coordination.live.contains(run_id) && run.status != PeerRunStatus::Active,
            "先停止并回收旧运行宿主，不在运行中解除写屏障"
        );
        let mut state = self.project_state(&run.workspace)?;
        let view = self
            .project_view(&run, &state, &coordination)?
            .context("本根没有待核验项目写屏障")?;
        ensure!(
            view.pending_instance.is_some(),
            "项目写屏障已解除，不重放核验"
        );
        if view.epoch != *expected_epoch || view.action_digest != *action_digest {
            return Err(PeerConflict.into());
        }
        ensure!(
            state.verification_history.len() < 256,
            "项目核验历史达到保留上限，须离线归档核验；不静默删除旧证据"
        );
        state.last_verification = Some(PeerWriteVerification {
            run_id: run.id.clone(),
            instance_id: view.pending_instance.context("缺少原写实例")?,
            epoch: state.epoch,
            action_digest: action_digest.clone(),
            resolution: *resolution,
            evidence: crate::tools::redact_str(evidence),
            actor: actor.into(),
            occurred_at: now_iso(),
        });
        state
            .verification_history
            .push(state.last_verification.clone().context("缺少核验记录")?);
        state.epoch = state.epoch.checked_add(1).context("共享项目版本耗尽")?;
        state.pending_run = None;
        state.pending_instance = None;
        state.pending_before_actions.clear();
        let key = format!("{:x}", Sha256::digest(run.workspace.as_bytes()));
        if let Err(error) = self
            .db
            .put_durable_checked("peer_projects", &key, &state, current)
        {
            if error.is::<crate::fsdb::DurableWriteRejected>() {
                return Err(error);
            }
            coordination.closed_projects.insert(run.workspace.clone());
            Self::close_run(&mut coordination, &run);
            return Err(error.context(PeerCommitUnconfirmed));
        }
        Ok(run)
    }
}

#[cfg(test)]
impl PeerStore {
    pub(super) fn with_command_lock_for_test<T>(&self, action: impl FnOnce() -> T) -> T {
        let _guard = self.coordination.lock();
        action()
    }
    #[cfg(unix)]
    pub(crate) fn with_pruning_lock_for_test<T>(&self, action: impl FnOnce() -> T) -> T {
        let _guard = self.coordination.lock();
        action()
    }
}

fn task_mut<'a>(run: &'a mut PeerRun, id: &str, expected: u64) -> Result<&'a mut PeerTask> {
    let task = run.tasks.get_mut(id).context("任务不在本根")?;
    if task.revision != expected {
        return Err(PeerConflict.into());
    }
    Ok(task)
}
fn touch_turn_task(run: &mut PeerRun, actor: &str, task_id: &str) -> Result<()> {
    ensure!(
        run.tasks
            .get(task_id)
            .is_some_and(|task| task.owner.as_deref() == Some(actor)),
        "本轮执行事项不属于调用实例"
    );
    let member = run.instances.get(actor).context("轮次实例不在本根")?;
    let turn = run
        .member_turns
        .get_mut(actor)
        .context("执行事项缺少宿主轮次身份")?;
    ensure!(
        turn.execution_id == member.execution_id
            && turn.evidence_session == member.evidence_session,
        "执行事项的轮次身份不符"
    );
    turn.tasks.insert(task_id.into());
    Ok(())
}
fn bump_wake(run: &mut PeerRun, target: &str) -> Result<()> {
    let member = run.instances.get_mut(target).context("接收实例不在本根")?;
    ensure!(
        !matches!(
            member.status,
            PeerInstanceStatus::Stopped | PeerInstanceStatus::Interrupted
        ),
        "接收实例不可用"
    );
    member.wake_sequence = member
        .wake_sequence
        .checked_add(1)
        .context("唤醒序号耗尽")?;
    Ok(())
}
fn ready_wake_targets(
    instances: &BTreeMap<String, PeerInstance>,
    suggested_owner: Option<&str>,
) -> BTreeSet<String> {
    if let Some(target) = suggested_owner {
        [target.to_owned()].into_iter().collect()
    } else {
        instances.keys().cloned().collect()
    }
}
fn wake_ready(run: &mut PeerRun, targets: BTreeSet<String>) -> Result<()> {
    // 一次新就绪事件最多通知冻结roster各一次；不分配owner，不恢复已停止的根或实例。
    if run.status != PeerRunStatus::Active {
        return Ok(());
    }
    for target in targets {
        if run.instances.get(&target).is_some_and(|member| {
            !matches!(
                member.status,
                PeerInstanceStatus::Stopped | PeerInstanceStatus::Interrupted
            )
        }) {
            bump_wake(run, &target)?;
        }
    }
    Ok(())
}
fn refresh_ready(run: &mut PeerRun) -> Result<()> {
    let done: BTreeSet<_> = run
        .tasks
        .values()
        .filter(|task| task.status == PeerTaskStatus::Done)
        .map(|task| task.id.clone())
        .collect();
    let mut wake = BTreeSet::new();
    for task in run
        .tasks
        .values_mut()
        .filter(|task| task.status == PeerTaskStatus::Proposed)
    {
        if task
            .dependencies
            .iter()
            .all(|dependency| done.contains(dependency))
        {
            task.status = PeerTaskStatus::Ready;
            task.revision += 1;
            wake.extend(ready_wake_targets(
                &run.instances,
                task.suggested_owner.as_deref(),
            ));
        }
    }
    wake_ready(run, wake)
}
fn validate_acceptance_evidence(run: &PeerRun, task: &PeerTask, store: &Store) -> Result<()> {
    let member = task
        .owner
        .as_ref()
        .and_then(|owner| run.instances.get(owner))
        .context("验收任务没有原实例")?;
    let actions = store.bounded_tool_actions(&run.session_id)?;
    let belongs = |action: &crate::execution_actions::ToolActionRecord| {
        action.node.as_ref().is_some_and(|binding| {
            binding.session_id == run.session_id
                && binding.graph_id == run.id
                && binding.node_id == task.id
        })
    };
    ensure!(
        !task.evidence.is_empty()
            && task
                .evidence
                .iter()
                .all(|reference| actions.iter().any(|action| belongs(action)
                    && action.call_id == *reference
                    && action.evidence_session_id == member.evidence_session
                    && action
                        .node
                        .as_ref()
                        .is_some_and(|binding| binding.execution_id == member.execution_id)
                    && action.state == crate::execution_actions::ActionState::Returned
                    && action.result_ok == Some(true)
                    && action.receipt_recorded_at.is_some()
                    && !action.requires_verification)),
        "原任务成功工具回执已不可核验；不以旧review快照冒充验收"
    );
    ensure!(
        !actions.iter().any(|action| belongs(action)
            && (action.state != crate::execution_actions::ActionState::Returned
                || action.result_ok != Some(true)
                || action.requires_verification
                || action.receipt_recorded_at.is_none())),
        "原任务有失败或未知动作，不能用部分证据验收"
    );
    Ok(())
}
fn invalidate_dependents(run: &mut PeerRun, disputed: &str) {
    let mut invalid: BTreeSet<String> = [disputed.to_owned()].into_iter().collect();
    loop {
        let next: Vec<_> = run
            .tasks
            .values()
            .filter(|task| {
                !invalid.contains(&task.id)
                    && task
                        .dependencies
                        .iter()
                        .any(|dependency| invalid.contains(dependency))
            })
            .map(|task| task.id.clone())
            .collect();
        if next.is_empty() {
            break;
        }
        invalid.extend(next);
    }
    for task in run
        .tasks
        .values_mut()
        .filter(|task| task.id != disputed && invalid.contains(&task.id))
    {
        task.status = PeerTaskStatus::Blocked;
        task.user_accepted = false;
        task.transfer = None;
        task.revision += 1;
        if task.blockers.len() < 16 {
            task.blockers
                .push("依赖验收被提出异议；不得继续执行或把旧结果当done".into());
        }
    }
    if run.status != PeerRunStatus::Active {
        run.status = PeerRunStatus::Blocked;
    }
}
fn apply_member(
    run: &mut PeerRun,
    actor: &str,
    command: &PeerMemberCommand,
    store: &Store,
) -> Result<Option<String>> {
    match command {
        PeerMemberCommand::Propose {
            objective,
            acceptance,
            dependencies,
            suggested_owner,
        } => {
            text(objective, 4096)?;
            ensure!(
                !acceptance.is_empty()
                    && acceptance.len() <= 16
                    && dependencies.len() <= 32
                    && run.tasks.len() < MAX_TASKS
                    && dependencies
                        .iter()
                        .all(|dependency| run.tasks.contains_key(dependency)),
                "提议超限或依赖不在本根"
            );
            for item in acceptance {
                text(item, 1024)?;
            }
            ensure!(
                dependencies.iter().collect::<BTreeSet<_>>().len() == dependencies.len(),
                "依赖重复"
            );
            if let Some(target) = suggested_owner {
                ensure!(
                    run.instances.get(target).is_some_and(|member| !matches!(
                        member.status,
                        PeerInstanceStatus::Stopped | PeerInstanceStatus::Interrupted
                    )),
                    "建议接收实例不在本根或已不可用"
                );
            }
            let task = PeerTask {
                id: new_id(),
                revision: 1,
                objective: objective.clone(),
                acceptance: acceptance.clone(),
                dependencies: dependencies.clone(),
                proposed_by: Some(actor.into()),
                suggested_owner: suggested_owner.clone(),
                owner: None,
                status: if dependencies
                    .iter()
                    .all(|dependency| run.tasks[dependency].status == PeerTaskStatus::Done)
                {
                    PeerTaskStatus::Ready
                } else {
                    PeerTaskStatus::Proposed
                },
                transfers: 0,
                transfer: None,
                evidence: Vec::new(),
                blockers: Vec::new(),
                result: None,
                completion_reason: None,
                user_accepted: false,
            };
            let wake = if task.status == PeerTaskStatus::Ready {
                ready_wake_targets(&run.instances, task.suggested_owner.as_deref())
            } else {
                BTreeSet::new()
            };
            let id = task.id.clone();
            run.tasks.insert(id.clone(), task);
            wake_ready(run, wake)?;
            Ok(Some(id))
        }
        PeerMemberCommand::Claim {
            task_id,
            expected_task_revision,
        } => {
            ensure!(
                !run.tasks
                    .values()
                    .any(|task| task.owner.as_deref() == Some(actor)
                        && matches!(
                            task.status,
                            PeerTaskStatus::Claimed | PeerTaskStatus::Running
                        )),
                "实例已有活动任务"
            );
            ensure!(
                run.tasks
                    .get(task_id)
                    .is_some_and(|task| task.dependencies.iter().all(|dependency| run
                        .tasks
                        .get(dependency)
                        .is_some_and(|dependency| dependency.status == PeerTaskStatus::Done))),
                "依赖尚未验收或已产生分歧"
            );
            let task = task_mut(run, task_id, *expected_task_revision)?;
            ensure!(
                task.status == PeerTaskStatus::Ready && task.owner.is_none(),
                "任务不可认领"
            );
            task.owner = Some(actor.into());
            task.status = PeerTaskStatus::Claimed;
            task.revision += 1;
            Ok(Some(task_id.clone()))
        }
        PeerMemberCommand::Transfer {
            task_id,
            expected_task_revision,
            to_instance,
        } => {
            ensure!(
                to_instance != actor && run.instances.contains_key(to_instance),
                "转交目标无效"
            );
            let task = task_mut(run, task_id, *expected_task_revision)?;
            // 已发出工具后的任务不以转交隐藏未知效果；只在claimed边界协商交接。
            ensure!(
                task.owner.as_deref() == Some(actor)
                    && task.status == PeerTaskStatus::Claimed
                    && task.transfer.is_none()
                    && task.transfers < MAX_TRANSFERS,
                "当前事项不能转交或达到上限"
            );
            task.revision += 1;
            task.transfers += 1;
            task.transfer = Some(PeerTransfer {
                to: to_instance.clone(),
                proposed_at_revision: task.revision,
            });
            bump_wake(run, to_instance)?;
            Ok(Some(task_id.clone()))
        }
        PeerMemberCommand::AcceptTransfer {
            task_id,
            expected_task_revision,
        }
        | PeerMemberCommand::RejectTransfer {
            task_id,
            expected_task_revision,
        } => {
            if matches!(command, PeerMemberCommand::AcceptTransfer { .. }) {
                ensure!(
                    !run.tasks
                        .values()
                        .any(|task| task.owner.as_deref() == Some(actor)
                            && matches!(
                                task.status,
                                PeerTaskStatus::Claimed | PeerTaskStatus::Running
                            )),
                    "接收实例已有活动任务"
                );
            }
            let task = task_mut(run, task_id, *expected_task_revision)?;
            ensure!(
                task.status == PeerTaskStatus::Claimed
                    && task
                        .transfer
                        .as_ref()
                        .is_some_and(|transfer| transfer.to == actor
                            && transfer.proposed_at_revision == task.revision),
                "转交已过期或非接收方"
            );
            let old_owner = task.owner.clone();
            if matches!(command, PeerMemberCommand::AcceptTransfer { .. }) {
                task.owner = Some(actor.into());
            }
            task.transfer = None;
            task.completion_reason = None;
            task.revision += 1;
            if matches!(command, PeerMemberCommand::RejectTransfer { .. }) {
                if let Some(owner) = old_owner {
                    bump_wake(run, &owner)?;
                }
            }
            Ok(Some(task_id.clone()))
        }
        PeerMemberCommand::Submit {
            task_id,
            expected_task_revision,
            evidence,
            result,
        } => {
            text(result, 8192)?;
            ensure!(
                !evidence.is_empty()
                    && evidence.len() <= 32
                    && evidence.iter().collect::<BTreeSet<_>>().len() == evidence.len(),
                "须提交明确不重复的工具证据"
            );
            let member = &run.instances[actor];
            let actions = store.bounded_tool_actions(&run.session_id)?;
            for reference in evidence {
                ensure!(
                    actions.iter().any(|action| &action.call_id == reference
                        && action.evidence_session_id == member.evidence_session
                        && action.result_ok == Some(true)
                        && !action.requires_verification
                        && action.receipt_recorded_at.is_some()
                        && action
                            .node
                            .as_ref()
                            .is_some_and(|binding| binding.graph_id == run.id
                                && binding.node_id == *task_id
                                && binding.execution_id == member.execution_id)),
                    "证据不是本实例/任务的已记录成功回执"
                );
            }
            ensure!(
                !actions.iter().any(|action| action
                    .node
                    .as_ref()
                    .is_some_and(
                        |binding| binding.graph_id == run.id && binding.node_id == *task_id
                    )
                    && (action.result_ok == Some(false)
                        || action.requires_verification
                        || action.state != crate::execution_actions::ActionState::Returned)),
                "本任务仍有失败或未知工具效果，不准以部分成功覆盖"
            );
            let task = task_mut(run, task_id, *expected_task_revision)?;
            ensure!(
                task.owner.as_deref() == Some(actor)
                    && task.status == PeerTaskStatus::Running
                    && task.blockers.is_empty(),
                "只有活动所有者可提交无阻塞任务"
            );
            task.evidence = evidence.clone();
            task.result = Some(result.clone());
            task.status = PeerTaskStatus::Review;
            task.revision += 1;
            Ok(Some(task_id.clone()))
        }
        PeerMemberCommand::Block {
            task_id,
            expected_task_revision,
            reason,
        } => {
            text(reason, 2048)?;
            let task = task_mut(run, task_id, *expected_task_revision)?;
            ensure!(
                task.owner.as_deref() == Some(actor)
                    && matches!(
                        task.status,
                        PeerTaskStatus::Claimed | PeerTaskStatus::Running | PeerTaskStatus::Review
                    )
                    && task.blockers.len() < 16,
                "不能阻塞他人或已终结事项"
            );
            task.status = PeerTaskStatus::Blocked;
            task.blockers.push(reason.clone());
            task.transfer = None;
            task.revision += 1;
            Ok(Some(task_id.clone()))
        }
        PeerMemberCommand::Message {
            to_instance,
            task_id,
            causal_ref,
            text: body,
        } => {
            text(body, 4096)?;
            ensure!(
                to_instance != actor
                    && run.instances.contains_key(to_instance)
                    && run.tasks.contains_key(task_id)
                    && run.messages.len() < MAX_MESSAGES,
                "消息目标/任务无效或达到上限"
            );
            if let Some(cause) = causal_ref {
                ensure!(
                    run.messages.iter().any(|message| &message.id == cause
                        && message.to_instance == actor
                        && &message.task_ref == task_id),
                    "因果消息不是本实例可见的本任务消息"
                );
                ensure!(
                    !run.messages
                        .iter()
                        .any(|message| message.from_instance == actor
                            && message.causal_ref.as_ref() == Some(cause)),
                    "因果消息已回复，不重复唤醒"
                );
            }
            ensure!(
                !run.messages
                    .iter()
                    .any(|message| message.from_instance == actor
                        && &message.to_instance == to_instance
                        && &message.task_ref == task_id
                        && message.text == *body),
                "重复内容不产生新唤醒"
            );
            bump_wake(run, to_instance)?;
            run.messages.push(PeerMessage {
                id: new_id(),
                from_instance: actor.into(),
                to_instance: to_instance.clone(),
                task_ref: task_id.clone(),
                causal_ref: causal_ref.clone(),
                sequence: run.messages.len() as u64 + 1,
                text: body.clone(),
            });
            Ok(Some(task_id.clone()))
        }
    }
}
fn replace_reporter(run: &mut PeerRun) -> Result<()> {
    if run.instances.get(&run.reporter).is_some_and(|member| {
        !matches!(
            member.status,
            PeerInstanceStatus::Stopped | PeerInstanceStatus::Interrupted
        )
    }) {
        return Ok(());
    }
    if let Some(next) = run.instances.values().find(|member| {
        !matches!(
            member.status,
            PeerInstanceStatus::Stopped | PeerInstanceStatus::Interrupted
        )
    }) {
        let next = next.id.clone();
        advance_reporter_epoch(run)?;
        run.reporter = next;
        run.reporter_reason = "原汇报者不可用，按剩余实例id稳定排序替换；不重跑任务".into();
    } else {
        run.status = PeerRunStatus::Blocked;
        run.blockers.push("没有可用汇报者".into());
    }
    Ok(())
}
fn advance_reporter_epoch(run: &mut PeerRun) -> Result<()> {
    if let Some(epoch) = run.reporter_epoch {
        run.reporter_epoch = Some(
            epoch
                .checked_add(1)
                .context("汇报者代际耗尽，不重用旧owner")?,
        );
    }
    Ok(())
}
fn interrupt(run: &mut PeerRun, reason: &str) {
    run.status = PeerRunStatus::Interrupted;
    run.revision = run.revision.saturating_add(1);
    run.member_turns.clear();
    run.blockers.push(reason.into());
    for member in run.instances.values_mut() {
        if member.status != PeerInstanceStatus::Stopped {
            member.status = PeerInstanceStatus::Interrupted;
        }
    }
    for task in run.tasks.values_mut().filter(|task| {
        matches!(
            task.status,
            PeerTaskStatus::Claimed | PeerTaskStatus::Running
        )
    }) {
        task.status = PeerTaskStatus::Interrupted;
        task.revision = task.revision.saturating_add(1);
        task.transfer = None;
        task.blockers.push("效果未知，必须核验，不自动重放".into());
    }
}
pub(super) fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(1) as u64
}
