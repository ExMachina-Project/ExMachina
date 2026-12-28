use super::model_gateway::{PeerMaintenancePurpose, PeerPruningClaim};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_INSTANCES: usize = 8;
pub const MAX_TASKS: usize = 128;
pub const MAX_MESSAGES: usize = 256;
pub const MAX_TRANSFERS: u8 = 4;
pub const MAX_MODEL_CALLS: u32 = 64;
pub const MAX_MEMBER_CALLS: u32 = 24;
pub const MAX_RUN_MS: u64 = 600_000;
pub const MAX_RUN_BYTES: usize = 2 * 1024 * 1024;

/// 只能由用户入口提供；重复definitionId显式创建不同实例，模型工具没有此操作。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerStartOptions {
    #[serde(default)]
    pub instances: Vec<String>,
    pub reporter_index: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerRunStatus {
    Active,
    Completed,
    Partial,
    Blocked,
    Cancelled,
    Interrupted,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerTaskStatus {
    Proposed,
    Ready,
    Claimed,
    Running,
    Review,
    Done,
    Blocked,
    Cancelled,
    Interrupted,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerInstanceStatus {
    Idle,
    Running,
    Stopped,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerInstance {
    pub id: String,
    pub definition_id: String,
    pub execution_id: String,
    pub evidence_session: String,
    pub definition: crate::types::AgentDefinition,
    pub prompt: String,
    pub tool_names: Vec<String>,
    pub status: PeerInstanceStatus,
    pub wake_sequence: u64,
    pub delivered_sequence: u64,
    pub model_calls: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerTransfer {
    pub to: String,
    pub proposed_at_revision: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerTask {
    pub id: String,
    pub revision: u64,
    pub objective: String,
    pub acceptance: Vec<String>,
    pub dependencies: Vec<String>,
    pub proposed_by: Option<String>,
    pub suggested_owner: Option<String>,
    pub owner: Option<String>,
    pub status: PeerTaskStatus,
    pub transfers: u8,
    pub transfer: Option<PeerTransfer>,
    pub evidence: Vec<String>,
    pub blockers: Vec<String>,
    pub result: Option<String>,
    pub completion_reason: Option<crate::types::CompletionReason>,
    pub user_accepted: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerMessage {
    pub id: String,
    pub from_instance: String,
    pub to_instance: String,
    pub task_ref: String,
    pub causal_ref: Option<String>,
    pub sequence: u64,
    pub text: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerReceipt {
    pub request_id: String,
    pub actor: String,
    pub digest: String,
    pub revision: u64,
    pub task_id: Option<String>,
}
/// 只保存在宿主完整快照，不进入成员任务板或公开view；旧快照缺此证据不能自动完成指令。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PeerTaskAcceptance {
    pub actor: String,
    pub instruction_revision: u64,
    pub task_revision: u64,
}
/// 仅宿主构造；保存请求摘要而不是正文，不进入公开任务板。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PeerModelClaim {
    pub id: String,
    pub run_id: String,
    pub instance_id: String,
    pub reserved_tokens: u64,
    pub model: String,
    pub request_fingerprint: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PeerModelUsage {
    pub input: u64,
    pub output: u64,
    pub usage_durable: bool,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PeerModelPurpose {
    #[default]
    Ordinary,
    InstructionMemory,
    ContextPruning,
}
impl PeerModelPurpose {
    fn ordinary(&self) -> bool {
        *self == Self::Ordinary
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PeerModelAttempt {
    pub claim: PeerModelClaim,
    pub usage: Option<PeerModelUsage>,
    // 旧调用始终是普通peer模型；结算时不能靠调用者参数更改用途。
    #[serde(default, skip_serializing_if = "PeerModelPurpose::ordinary")]
    pub purpose: PeerModelPurpose,
    // 只有新具名路径保存完整原票据；缺字段不能将旧普通/维护记录升级成可恢复治理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pruning_claim: Option<PeerPruningClaim>,
}
/// 宿主轮次身份与本轮执行事项；不广播给成员，不从模型参数接收。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PeerTurn {
    pub id: String,
    pub execution_id: String,
    pub evidence_session: String,
    pub tasks: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_round: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_round: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerRun {
    pub schema_version: u32,
    pub id: String,
    pub session_id: String,
    pub group_id: String,
    pub workspace: String,
    pub revision: u64,
    pub status: PeerRunStatus,
    pub objective: String,
    pub constraints: String,
    pub started_at_ms: u64,
    pub deadline_at_ms: u64,
    pub reporter: String,
    pub reporter_reason: String,
    pub tool_scope: crate::types::ToolScope,
    pub instances: BTreeMap<String, PeerInstance>,
    pub tasks: BTreeMap<String, PeerTask>,
    pub messages: Vec<PeerMessage>,
    pub receipts: Vec<PeerReceipt>,
    pub model_calls: u32,
    pub reserved_tokens: u64,
    pub known_tokens: u64,
    pub blockers: Vec<String>,
    pub report: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) instruction_acceptances: BTreeMap<String, PeerTaskAcceptance>,
    // 旧快照缺精确claim时保留原计数/未知预留，不用默认字段返还旧占用。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) model_attempts: BTreeMap<String, PeerModelAttempt>,
    // 旧快照没有轮次身份时不能猜测收束其旧review；重启仍走保守恢复。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) member_turns: BTreeMap<String, PeerTurn>,
    // 新根创建时签发；旧缺字段永远保留None，读/start/control不补发维护owner。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reporter_epoch: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerMemberRequest {
    pub expected_revision: u64,
    pub request_id: String,
    pub command: PeerMemberCommand,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum PeerMemberCommand {
    Propose {
        objective: String,
        acceptance: Vec<String>,
        dependencies: Vec<String>,
        suggested_owner: Option<String>,
    },
    Claim {
        task_id: String,
        expected_task_revision: u64,
    },
    Transfer {
        task_id: String,
        expected_task_revision: u64,
        to_instance: String,
    },
    AcceptTransfer {
        task_id: String,
        expected_task_revision: u64,
    },
    RejectTransfer {
        task_id: String,
        expected_task_revision: u64,
    },
    Submit {
        task_id: String,
        expected_task_revision: u64,
        evidence: Vec<String>,
        result: String,
    },
    Block {
        task_id: String,
        expected_task_revision: u64,
        reason: String,
    },
    Message {
        to_instance: String,
        task_id: String,
        causal_ref: Option<String>,
        text: String,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerControlRequest {
    pub expected_revision: u64,
    pub command: PeerControlCommand,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum PeerControlCommand {
    StopRun,
    StopInstance {
        instance_id: String,
    },
    SetReporter {
        instance_id: String,
    },
    AcceptTask {
        task_id: String,
        expected_task_revision: u64,
    },
    DisputeTask {
        task_id: String,
        expected_task_revision: u64,
        reason: String,
    },
    VerifyProjectWrite {
        expected_epoch: u64,
        action_digest: String,
        writer_quiescent: bool,
        resolution: PeerWriteResolution,
        evidence: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerWriteResolution {
    ConfirmedApplied,
    ConfirmedNotApplied,
}

/// 用户核验不重写工具原始回执、不验收任务，也不构成新的执行/材料外发授权。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerWriteVerification {
    pub run_id: String,
    pub instance_id: String,
    pub epoch: u64,
    pub action_digest: String,
    pub resolution: PeerWriteResolution,
    pub evidence: String,
    pub actor: String,
    pub occurred_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerProjectWriteView {
    pub epoch: u64,
    pub pending_instance: Option<String>,
    pub action_digest: String,
    pub actions: Vec<crate::execution_actions::ToolActionRecord>,
    pub has_live_host: bool,
    pub storage_unconfirmed: bool,
    pub last_verification: Option<PeerWriteVerification>,
}
#[derive(Debug, thiserror::Error)]
#[error("平级任务版本冲突，请显式重读；没有重放操作")]
pub struct PeerConflict;
#[derive(Debug, thiserror::Error)]
#[error("平级任务提交回执未确认；已关闭准入，不重放任何模型或工具")]
pub struct PeerCommitUnconfirmed;

#[derive(Debug, thiserror::Error)]
#[error("平级根任务不属于本会话或项目")]
pub struct PeerNotFound;

/// 用户观察面；不序列化冻结提示词、成员定义、工具授权或私有模型历史。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerInstanceView {
    pub id: String,
    pub definition_id: String,
    pub name: String,
    pub evidence_session: String,
    pub status: PeerInstanceStatus,
    pub model_calls: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerRunSummary {
    pub id: String,
    pub session_id: String,
    pub group_id: String,
    pub revision: u64,
    pub status: PeerRunStatus,
    pub objective: String,
    pub reporter: String,
    pub reporter_reason: String,
    pub started_at_ms: u64,
    pub deadline_at_ms: u64,
    pub model_calls: u32,
    pub known_tokens: u64,
    pub reserved_tokens: u64,
    pub task_count: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerRunView {
    #[serde(flatten)]
    pub summary: PeerRunSummary,
    pub instances: Vec<PeerInstanceView>,
    pub tasks: Vec<PeerTask>,
    pub messages: Vec<PeerMessage>,
    pub blockers: Vec<String>,
    pub report: Option<String>,
    pub project_write: Option<PeerProjectWriteView>,
}
impl PeerRun {
    pub fn summary(&self) -> PeerRunSummary {
        PeerRunSummary {
            id: self.id.clone(),
            session_id: self.session_id.clone(),
            group_id: self.group_id.clone(),
            revision: self.revision,
            status: self.status,
            objective: self.objective.clone(),
            reporter: self.reporter.clone(),
            reporter_reason: self.reporter_reason.clone(),
            started_at_ms: self.started_at_ms,
            deadline_at_ms: self.deadline_at_ms,
            model_calls: self.model_calls,
            known_tokens: self.known_tokens,
            reserved_tokens: self.reserved_tokens,
            task_count: self.tasks.len(),
        }
    }
    pub fn view(&self) -> PeerRunView {
        PeerRunView {
            summary: self.summary(),
            instances: self
                .instances
                .values()
                .map(|member| PeerInstanceView {
                    id: member.id.clone(),
                    definition_id: member.definition_id.clone(),
                    name: member.definition.name.clone(),
                    evidence_session: member.evidence_session.clone(),
                    status: member.status,
                    model_calls: member.model_calls,
                })
                .collect(),
            tasks: self.tasks.values().cloned().collect(),
            messages: self.messages.clone(),
            blockers: self.blockers.clone(),
            report: self.report.clone(),
            project_write: None,
        }
    }
}

pub(super) fn id(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_:".contains(&byte)),
        "平级任务引用无效"
    );
    Ok(())
}
pub(super) fn text(value: &str, max: usize) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && value.len() <= max && !value.contains('\0'),
        "平级任务文字为空或超限"
    );
    Ok(())
}
impl PeerRun {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1 && self.revision > 0,
            "不支持的平级任务版本"
        );
        ensure!(
            self.reporter_epoch.is_none_or(|epoch| epoch > 0),
            "汇报者代际无效；旧缺owner不得补签"
        );
        ensure!(
            self.model_calls <= MAX_MODEL_CALLS
                && self.model_attempts.len() <= self.model_calls as usize,
            "平级模型调用或精确预留数量无效"
        );
        let mut known = 0u64;
        let mut reserved = 0u64;
        let mut calls = BTreeMap::<&str, u32>::new();
        for (key, attempt) in &self.model_attempts {
            let claim = &attempt.claim;
            id(&claim.id)?;
            ensure!(
                key == &claim.id
                    && claim.run_id == self.id
                    && self.instances.contains_key(&claim.instance_id)
                    && claim.reserved_tokens > 0
                    && claim.reserved_tokens <= 262_144
                    && !claim.model.is_empty()
                    && claim.model.len() <= 1024
                    && claim.request_fingerprint.len() == 64
                    && claim
                        .request_fingerprint
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit()),
                "平级模型claim的根/实例/模型或请求摘要不符"
            );
            match (&attempt.purpose, &attempt.pruning_claim) {
                (PeerModelPurpose::ContextPruning, Some(pruning)) => {
                    pruning.validate()?;
                    let owner = pruning.owner();
                    let member = &self.instances[&claim.instance_id];
                    ensure!(
                        pruning.purpose() == PeerMaintenancePurpose::ContextPruning
                            && pruning.id() == claim.id
                            && owner.caller.run_id == self.id
                            && owner.caller.root_session == self.session_id
                            && owner.caller.instance_id == claim.instance_id
                            && owner.caller.agent_id == member.definition_id
                            && owner.caller.evidence_session == member.evidence_session
                            && owner.execution_id == member.execution_id
                            && pruning.reserved_tokens() == claim.reserved_tokens
                            && pruning.model() == claim.model
                            && pruning.request_fingerprint() == claim.request_fingerprint
                            && self
                                .reporter_epoch
                                .is_some_and(|epoch| owner.reporter_epoch <= epoch),
                        "片段治理完整票据与原peer领取/成员执行轴不符"
                    );
                }
                (PeerModelPurpose::ContextPruning, None) => {
                    anyhow::bail!("片段治理缺少完整原票据，不补签旧记录")
                }
                (_, None) => (),
                (_, Some(_)) => anyhow::bail!("普通或指令维护claim不能附带片段治理票据改签用途"),
            }
            *calls.entry(claim.instance_id.as_str()).or_default() += 1;
            if let Some(usage) = &attempt.usage {
                let tokens = usage
                    .input
                    .checked_add(usage.output)
                    .ok_or_else(|| anyhow::anyhow!("平级模型用量溢出"))?;
                ensure!(
                    usage.usage_durable
                        && usage.input > 0
                        && usage.output > 0
                        && tokens <= claim.reserved_tokens,
                    "平级模型用量没有耐久证据、未知或超过原预留"
                );
                known = known
                    .checked_add(tokens)
                    .ok_or_else(|| anyhow::anyhow!("平级根用量溢出"))?;
            } else {
                reserved = reserved
                    .checked_add(claim.reserved_tokens)
                    .ok_or_else(|| anyhow::anyhow!("平级根预留溢出"))?;
            }
        }
        ensure!(
            known <= self.known_tokens
                && reserved <= self.reserved_tokens
                && self
                    .instances
                    .values()
                    .all(|member| member.model_calls <= MAX_MEMBER_CALLS
                        && calls.get(member.id.as_str()).copied().unwrap_or(0)
                            <= member.model_calls),
            "平级根/实例模型计数与精确预留证据不符；不清零旧未知占用"
        );
        id(&self.id)?;
        id(&self.session_id)?;
        id(&self.group_id)?;
        text(&self.workspace, 8192)?;
        text(&self.objective, 16_384)?;
        text(&self.constraints, 16_384)?;
        text(&self.reporter_reason, 2048)?;
        ensure!(
            self.blockers.len() <= 256
                && self
                    .report
                    .as_ref()
                    .is_none_or(|report| report.len() <= 32_768),
            "根阻塞/交付超限"
        );
        for blocker in &self.blockers {
            text(blocker, 2048)?;
        }
        ensure!(
            self.started_at_ms > 0
                && self.deadline_at_ms > self.started_at_ms
                && self.deadline_at_ms - self.started_at_ms <= MAX_RUN_MS,
            "平级任务截止无效"
        );
        ensure!(
            (2..=MAX_INSTANCES).contains(&self.instances.len())
                && self.instances.contains_key(&self.reporter),
            "成员快照或汇报者无效"
        );
        ensure!(
            !self.tasks.is_empty()
                && self.tasks.len() <= MAX_TASKS
                && self.messages.len() <= MAX_MESSAGES
                && self.receipts.len() <= 1024,
            "协作记录为空或达到硬上限"
        );
        let mut sessions = std::collections::BTreeSet::new();
        let mut executions = std::collections::BTreeSet::new();
        for (key, member) in &self.instances {
            id(key)?;
            id(&member.definition_id)?;
            id(&member.execution_id)?;
            id(&member.evidence_session)?;
            ensure!(
                key == &member.id
                    && sessions.insert(&member.evidence_session)
                    && executions.insert(&member.execution_id)
                    && member.delivered_sequence <= member.wake_sequence
                    && member.model_calls <= MAX_MEMBER_CALLS,
                "成员实例身份/预算无效"
            );
            ensure!(
                member.definition_id == member.definition.identifier
                    && member.prompt.len() <= 128 * 1024
                    && member.tool_names.len() <= 512
                    && member
                        .tool_names
                        .iter()
                        .all(|name| !name.is_empty() && name.len() <= 255),
                "冻结成员定义/工具面无效"
            );
        }
        let mut turn_ids = BTreeSet::new();
        ensure!(
            self.member_turns.len() <= self.instances.len(),
            "活动成员轮次数量无效"
        );
        for (instance_id, turn) in &self.member_turns {
            id(&turn.id)?;
            ensure!(
                turn.root_round.is_some() == turn.member_round.is_some(),
                "实际轮次的根/成员round不可只冻结一轴"
            );
            for round in [&turn.root_round, &turn.member_round].into_iter().flatten() {
                id(round)?;
            }
            ensure!(
                turn_ids.insert(&turn.id)
                    && self
                        .instances
                        .get(instance_id)
                        .is_some_and(|member| member.status == PeerInstanceStatus::Running
                            && member.execution_id == turn.execution_id
                            && member.evidence_session == turn.evidence_session)
                    && turn.tasks.len() <= MAX_TASKS
                    && turn.tasks.iter().all(|task| self.tasks.contains_key(task)),
                "宿主轮次身份或触及事项不属于本根实例"
            );
        }
        let mut owners = std::collections::BTreeSet::new();
        for (key, task) in &self.tasks {
            id(key)?;
            text(
                &task.objective,
                if task.proposed_by.is_none() {
                    16_384
                } else {
                    4096
                },
            )?;
            ensure!(
                key == &task.id
                    && task.revision > 0
                    && !task.acceptance.is_empty()
                    && task.acceptance.len() <= 16
                    && task.dependencies.len() <= 32
                    && task.evidence.len() <= 32
                    && task.blockers.len() <= 16
                    && task.transfers <= MAX_TRANSFERS,
                "任务记录超限"
            );
            for item in &task.acceptance {
                text(item, 1024)?;
            }
            for blocker in &task.blockers {
                text(blocker, 2048)?;
            }
            if let Some(result) = &task.result {
                text(result, 8192)?;
            }
            for target in [
                task.owner.as_ref(),
                task.suggested_owner.as_ref(),
                task.proposed_by.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                ensure!(self.instances.contains_key(target), "任务成员引用不在本根");
            }
            if matches!(
                task.status,
                PeerTaskStatus::Claimed | PeerTaskStatus::Running
            ) {
                ensure!(
                    task.owner
                        .as_ref()
                        .is_some_and(|owner| owners.insert(owner)),
                    "活动任务无所有者或实例同时占有多项"
                );
            }
            if let Some(transfer) = &task.transfer {
                ensure!(
                    self.instances.contains_key(&transfer.to)
                        && task.status == PeerTaskStatus::Claimed
                        && task.owner.is_some()
                        && task.owner.as_ref() != Some(&transfer.to)
                        && transfer.proposed_at_revision == task.revision,
                    "转交目标、边界或版本无效"
                );
            }
            ensure!(
                task.dependencies
                    .iter()
                    .all(|dependency| dependency != key && self.tasks.contains_key(dependency)),
                "任务依赖不在本根或自指"
            );
            ensure!(
                task.dependencies
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    == task.dependencies.len(),
                "任务依赖重复"
            );
            if matches!(task.status, PeerTaskStatus::Review | PeerTaskStatus::Done) {
                ensure!(
                    task.owner.is_some() && !task.evidence.is_empty(),
                    "待验收任务缺少所有者或真实回执引用"
                );
            }
            if task.status == PeerTaskStatus::Done {
                ensure!(
                    task.user_accepted
                        && task.blockers.is_empty()
                        && task.completion_reason
                            == Some(crate::types::CompletionReason::Completed),
                    "模型自述或工具返回不能自行验收为done"
                );
            }
        }
        for task in self.tasks.values() {
            let mut pending = task.dependencies.clone();
            let mut visited = std::collections::BTreeSet::new();
            while let Some(next) = pending.pop() {
                ensure!(next != task.id, "任务依赖成环");
                if visited.insert(next.clone()) {
                    pending.extend(self.tasks[&next].dependencies.clone());
                }
            }
        }
        ensure!(
            self.instruction_acceptances.len() <= self.tasks.len(),
            "指令验收凭证超限"
        );
        for (id, receipt) in &self.instruction_acceptances {
            text(&receipt.actor, 256)?;
            ensure!(
                self.tasks
                    .get(id)
                    .is_some_and(|task| task.status == PeerTaskStatus::Done
                        && task.user_accepted
                        && task.revision == receipt.task_revision),
                "指令验收凭证与当前任务版本不符"
            );
        }
        let mut message_ids = std::collections::BTreeSet::new();
        for (offset, message) in self.messages.iter().enumerate() {
            id(&message.id)?;
            text(&message.text, 4096)?;
            ensure!(
                message_ids.insert(&message.id)
                    && message.sequence == offset as u64 + 1
                    && self.instances.contains_key(&message.from_instance)
                    && self.instances.contains_key(&message.to_instance)
                    && self.tasks.contains_key(&message.task_ref),
                "消息归属或序列无效"
            );
            if let Some(cause) = &message.causal_ref {
                ensure!(
                    self.messages[..offset]
                        .iter()
                        .any(|previous| &previous.id == cause
                            && previous.to_instance == message.from_instance
                            && previous.task_ref == message.task_ref),
                    "消息因果引用不可见或陈旧"
                );
            }
        }
        let mut receipt_ids = std::collections::BTreeSet::new();
        for receipt in &self.receipts {
            id(&receipt.request_id)?;
            ensure!(
                receipt_ids.insert((&receipt.actor, &receipt.request_id))
                    && self.instances.contains_key(&receipt.actor)
                    && receipt.revision > 0
                    && receipt.revision <= self.revision
                    && receipt.digest.len() == 64
                    && receipt.digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && receipt
                        .task_id
                        .as_ref()
                        .is_none_or(|task| self.tasks.contains_key(task)),
                "幂等回执归属或版本无效"
            );
        }
        ensure!(
            self.model_calls <= MAX_MODEL_CALLS
                && self
                    .instances
                    .values()
                    .map(|member| u64::from(member.model_calls))
                    .sum::<u64>()
                    == u64::from(self.model_calls)
                && self.known_tokens.saturating_add(self.reserved_tokens) <= 262_144,
            "根模型预算无效"
        );
        if self.status == PeerRunStatus::Completed {
            ensure!(
                self.tasks
                    .values()
                    .all(|task| task.status == PeerTaskStatus::Done),
                "根不能把未验收事项标为完成"
            );
        }
        Ok(())
    }
}
