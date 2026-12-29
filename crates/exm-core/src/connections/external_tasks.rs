//! 外部任务的内部归属/输入/贡献证据接缝，不是任务板、调度器或传输执行器。
//!
//! 每次变更仍求交原 ConnectionOperationServices；成员 owner 和原响应 owner 均无默认
//! 允许实现。后者必须在原操作的当前、已计量响应/认证回调同步段借出正文，不能实现成
//! 接受任意 JSON 的工厂。当前没有生产实现，不能把本模块或 fixture 当作 §5 已验收。
//! 本地旁记录不替代原账本的发送 CAS、grant、材料、审批、根预算、费用或取消事实。
//! 重开只读，不恢复句柄/发送权；容量耗尽拒绝追加，不裁剪旧未知证据。

use super::adapter_registry::AdapterAction;
use super::authorization::{
    ConnectionActorTarget, ConnectionGrant, ConnectionGrantAdmission, ConnectionOperationOwner,
};
use super::capability::{
    CapabilityDescriptor, CapabilityGuarantee, CapabilityRole, CapabilitySnapshot,
    CapabilityVersion,
};
use super::identity::{ConnectionKind, RegistrationBinding};
use super::operation_ledger::{ConnectionOperationLedger, ConnectionOperationServices};
use super::operation_resources::{ConnectionActivity, ConnectionResourceView};
use super::operation_state::{
    AcceptanceState, ConnectionOperation, EffectState, OperationAssociation, RemoteCorrelation,
};
use super::outbound::OutboundMaterialKind;
use crate::fsdb::FsDb;
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use tokio::time::Instant;

const COLLECTION: &str = "connection_external_task_evidence";
const DOCUMENT: &str = "state";
const MAX_TASKS: usize = 256;
const MAX_EVENTS: usize = 64;
const MAX_FRAME_BYTES: usize = 64 * 1024;
const MAX_TEXT_BYTES: usize = 16 * 1024;
const MAX_TASK_BYTES: u64 = 1024 * 1024;
const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_ACCESS_MS: u64 = 1000;
const MAX_OPEN_ROOTS: usize = 256;
type HmacSha256 = Hmac<Sha256>;

/// 必须是宿主的显式本地绑定记录，不是远端 self-claim 或 AgentDefinition.link 迁移。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ExternalMemberIdentity {
    pub binding_id: String,
    pub binding_revision: u64,
    pub member_profile_revision: String,
    pub project_id: String,
    pub target: ConnectionActorTarget,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExternalParticipantRole {
    QuestionAnswerer,
    TaskExecutor,
    Collaborator,
}
impl ExternalParticipantRole {
    fn capability_role(self) -> CapabilityRole {
        match self {
            Self::QuestionAnswerer => CapabilityRole::QuestionAnswerer,
            Self::TaskExecutor => CapabilityRole::TaskExecutor,
            Self::Collaborator => CapabilityRole::Collaborator,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ParticipantRecord {
    member: ExternalMemberIdentity,
    registration: RegistrationBinding,
    capability: CapabilityDescriptor,
    role: ExternalParticipantRole,
}
impl ParticipantRecord {
    fn validate(&self, owner: &ConnectionOperationOwner) -> Result<()> {
        owner.validate()?;
        uuid_ref(&self.member.binding_id)?;
        reference(&self.member.member_profile_revision)?;
        self.capability.validate()?;
        ensure!(
            self.member.binding_revision > 0
                && self.member.project_id == owner.project_id
                && self.member.target == owner.target,
            "本地成员绑定或项目/类型不匹配"
        );
        ensure!(
            self.registration.connection().kind() == ConnectionKind::ExternalAgent
                && self.registration.source().lifecycle().is_known(),
            "软件、设备或未纳管 link 不能成为外部成员"
        );
        if let Some(project) = self.registration.source().scope().project_id() {
            ensure!(project == owner.project_id, "外部来源项目不匹配");
        }
        ensure!(
            self.capability.role == self.role.capability_role(),
            "角色不能从产品名称、tools/list 或关系升级"
        );
        if matches!(&owner.target, ConnectionActorTarget::GroupMember { .. }) {
            ensure!(
                owner.member_instance_id.is_some()
                    && self.role != ExternalParticipantRole::QuestionAnswerer,
                "组成员须有独立实例及任务协议；单次问答不能成为自主成员"
            );
        }
        if self.role != ExternalParticipantRole::QuestionAnswerer {
            ensure!(
                owner.member_instance_id.is_some() && owner.evidence_session_id != owner.session_id,
                "外部成员运行须有明确实例与独立证据会话"
            );
        }
        Ok(())
    }
}

/// 完整当前宿主快照只驻内存，不实现 Serde；保存的声明/revision 本身不恢复宿主事实。
pub(crate) struct ExternalParticipantBinding {
    record: ParticipantRecord,
    snapshot: CapabilitySnapshot,
}

/// 由成员档案/原组织服务唯一 owner 实现。不能用管理登录/目录可见性代替成员权限。
/// with_current 须持有当前绑定/档案的同步守卫直到回调完成，恰好调用一次、不跨 await。
/// 层级/peer 尚无验收 owner 时必须拒绝相关绑定，不准静默 primary 回退。
pub(crate) trait ExternalMemberAuthority: Send + Sync {
    fn check_access(
        &self,
        member: &ExternalMemberIdentity,
        owner: &ConnectionOperationOwner,
    ) -> Result<()>;
    fn with_current(
        &self,
        member: &ExternalMemberIdentity,
        owner: &ConnectionOperationOwner,
        registration: &RegistrationBinding,
        capability: &CapabilityDescriptor,
        role: ExternalParticipantRole,
        admitted: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()>;
    /// 必须先取得原历史 ACL/grant，再取得 member guard，最后才回调 task 域；没有默认
    /// 允许实现。current 只能读取已借用 guard/撤权状态，不得获取 grant/member/task 锁。
    /// 原 grant 过期/撤销执行权不等于历史 ACL 失效；须核对完整原绑定，而非 active_at。
    /// frame 必须在原 owner 同步段借出，返回前再次 current；不可缓存、跨 await 或重入。
    fn with_access(
        &self,
        request: &ExternalTaskAccessRequest<'_>,
        phase: ExternalAccessPhase,
        accessed: &mut dyn for<'scope> FnMut(ExternalTaskAccessFrame<'scope>) -> Result<()>,
    ) -> Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExternalAccessPhase {
    Observe,
    Cancel,
}

/// 完整不可缓存的历史绑定输入，不是 grant 或可反序列化请求。
pub(crate) struct ExternalTaskAccessRequest<'a> {
    pub operation_id: &'a str,
    pub member: &'a ExternalMemberIdentity,
    pub owner: &'a ConnectionOperationOwner,
    pub registration: &'a RegistrationBinding,
    pub capability: &'a CapabilityDescriptor,
    pub association: &'a OperationAssociation,
    pub grant_id: &'a str,
}

type ExternalCancelOriginal<'a> = dyn Fn(&dyn Fn() -> Result<()>) -> Result<()> + 'a;

/// 原历史 owner 借用接缝。cancel_original 只能调用已在外层授权的原账本停止 CAS，
/// 必须消费 final_current 至原停止提交前后；不能调用会重新拿 grant 的 cancel_for_owner。
/// 既有 grant 服务没有这种持锁历史借用/checked cancel API，故当前无生产实现。
/// 缺少真实 loan 或取消闭包时必须拒绝，不允许以默认 Ok/本模块裸停止充当它。
pub(crate) struct ExternalTaskAccessFrame<'a> {
    pub grant: &'a ConnectionGrant,
    pub until: Instant,
    pub current: &'a dyn Fn() -> Result<()>,
    pub cancel_original: Option<&'a ExternalCancelOriginal<'a>>,
}

impl ExternalParticipantBinding {
    pub(crate) fn bind(
        member: ExternalMemberIdentity,
        registration: RegistrationBinding,
        snapshot: &CapabilitySnapshot,
        role: ExternalParticipantRole,
        owner: &ConnectionOperationOwner,
        authority: Option<&dyn ExternalMemberAuthority>,
        now_ms: u64,
    ) -> Result<Self> {
        let record = ParticipantRecord {
            member,
            registration,
            capability: snapshot.descriptor().clone(),
            role,
        };
        record.validate(owner)?;
        ensure!(
            now_ms > 0 && snapshot.matches_binding(&record.registration)?,
            "不是完整登记绑定的能力快照"
        );
        if role != ExternalParticipantRole::QuestionAnswerer {
            ensure!(
                snapshot.has_verified_guarantee(CapabilityGuarantee::TaskLifecycle, now_ms),
                "缺少宿主任务关联保证"
            );
        }
        if role == ExternalParticipantRole::Collaborator {
            ensure!(
                snapshot.has_verified_guarantee(
                    CapabilityGuarantee::BidirectionalCollaboration,
                    now_ms
                ),
                "缺少宿主双向协作保证"
            );
        }
        with_member(authority, &record, owner, None, || Ok(()))?;
        Ok(Self {
            record,
            snapshot: snapshot.clone(),
        })
    }
    pub(crate) fn member(&self) -> &ExternalMemberIdentity {
        &self.record.member
    }
    pub(crate) fn registration(&self) -> &RegistrationBinding {
        &self.record.registration
    }
    pub(crate) fn capability(&self) -> &CapabilityDescriptor {
        &self.record.capability
    }
    pub(crate) fn role(&self) -> ExternalParticipantRole {
        self.record.role
    }
}

fn with_member<T>(
    authority: Option<&dyn ExternalMemberAuthority>,
    record: &ParticipantRecord,
    owner: &ConnectionOperationOwner,
    attempt: Option<&ActionProgress>,
    run: impl FnOnce() -> Result<T>,
) -> Result<T> {
    record.validate(owner)?;
    let authority = authority.context("外部成员当前 authority 未装配，拒绝准入")?;
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(MAX_ACCESS_MS))
        .context("成员准入窗口溢出")?;
    authority.check_access(&record.member, owner)?;
    let mut run = Some(run);
    let mut output = None;
    let mut count = 0usize;
    let mut callback_failed = false;
    let outcome = authority.with_current(
        &record.member,
        owner,
        &record.registration,
        &record.capability,
        record.role,
        &mut || {
            count = count.saturating_add(1);
            if count > 1 {
                if let Some(attempt) = attempt {
                    attempt.protocol_violation.store(true, Ordering::SeqCst);
                }
            }
            let result = (|| {
                ensure!(
                    count == 1 && Instant::now() < deadline,
                    "成员 owner 重复调用或准入窗口已过期"
                );
                let value = run.take().context("成员当前准入已消费")?()?;
                ensure!(Instant::now() < deadline, "成员提交/交付超过当前窗口");
                output = Some(value);
                Ok(())
            })();
            callback_failed |= result.is_err();
            result
        },
    );
    ensure!(
        count == 1 && !callback_failed && outcome.is_ok() && Instant::now() < deadline,
        "成员 owner 未完成唯一当前准入或吞掉了内层失败"
    );
    output.context("成员当前准入未完成")
}

/// 只有本次 prepare_start 返回；不能从 URL/回调/快照反序列化、克隆或恢复为发送许可。
pub(crate) struct ExternalTaskHandle {
    instance_id: String,
    operation_id: String,
    handle_ref: String,
}
impl ExternalTaskHandle {
    pub(crate) fn operation_id(&self) -> &str {
        &self.operation_id
    }
    /// 一次 start attempt 就是原耐久操作 ID；不因相同 AI/文本或重试换 ID。
    pub(crate) fn start_attempt_id(&self) -> &str {
        &self.operation_id
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExternalOriginKind {
    StartResponse,
    TaskEvent,
}

/// 仅 host trait 内部参数，不实现 Serde/Clone/Debug。bytes 必须是原响应未经替换的正文。
/// 原 owner 必须证明：原账本发送 CAS、响应/回调认证与计量、当前 grant/根/停止及期限，
/// 回调/查询的 response_ref 与确切操作/远端任务绑定。不能按标题/history/prompt 找正文。
/// 借用只在 with_current_origin 同步段有效；模块不把此结构当公共 accepted 工厂。
pub(crate) struct ExternalOriginFrame<'scope> {
    pub kind: ExternalOriginKind,
    pub operation: &'scope ConnectionOperation,
    pub response_ref: &'scope str,
    pub bytes: &'scope [u8],
    pub received_at_ms: u64,
}

/// 缺少异步原响应原子 API 时的拒绝接缝，当前刻意没有生产实现。
/// 实现方只能消费 ConnectionHttpResponse::decode_json_with 的私有原回读，或原账本
/// 认证回调/Status 的等价私有票据，且必须同步维护原账本的远端绑定/观察。
/// 不得实现成“调用者提交 Value/字符串 + 自报 response_ref 即接受”。
pub(crate) trait ExternalTaskOriginOwner: Send + Sync {
    fn with_current_origin(
        &self,
        kind: ExternalOriginKind,
        operation_id: &str,
        start_attempt_id: &str,
        consume: &mut dyn for<'scope> FnMut(ExternalOriginFrame<'scope>) -> Result<()>,
    ) -> Result<()>;
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExternalQuestionSubject {
    Clarification,
    AdditionalData,
    ToolUse,
    AdditionalFees,
    Publish,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExternalMaterialKind {
    Document,
    ProjectFile,
    Artifact,
}
impl ExternalMaterialKind {
    fn outbound(self) -> OutboundMaterialKind {
        match self {
            Self::Document => OutboundMaterialKind::Document,
            Self::ProjectFile => OutboundMaterialKind::ProjectFile,
            Self::Artifact => OutboundMaterialKind::Artifact,
        }
    }
}

/// 闭合操作集，没有 actor、任意 URL/路径/命令、提示词授权或递归 spawn 字段。
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExternalRequestedTool {
    DocumentRead,
    ArtifactInspect,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ExternalRestrictedRequest {
    Material {
        material: ExternalMaterialKind,
        reference: String,
        #[serde(rename = "maxBytes")]
        max_bytes: u64,
    },
    Tool {
        tool: ExternalRequestedTool,
        reference: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExternalRequestPreflight {
    RequiresOriginalGovernance,
    RequiresSeparateToolAuthorization,
}

/// 只做必要条件的否定预检，任何返回值都不是材料读取、执行、费用或外发许可。
fn preflight_restricted_request(
    request: &ExternalRestrictedRequest,
    grant: &ConnectionGrant,
    owner: &ConnectionOperationOwner,
    association: &OperationAssociation,
    now_ms: u64,
) -> Result<ExternalRequestPreflight> {
    ensure!(
        grant.active_at(now_ms)
            && &grant.request().owner == owner
            && owner.matches(association)
            && grant.request().binding == association.binding
            && grant.authorization_revision() == association.authorization_revision
            && grant.request().capability.id == association.capability_id
            && grant.request().capability.revision == association.capability_revision,
        "原任务授权已失效或串域"
    );
    match request {
        ExternalRestrictedRequest::Material {
            material,
            reference: requested,
            max_bytes,
        } => {
            reference(requested)?;
            ensure!(
                (1..=MAX_FRAME_BYTES as u64).contains(max_bytes),
                "材料请求大小无效"
            );
            ensure!(
                grant.request().outbound_policies.iter().any(|policy| policy
                    .materials
                    .values()
                    .any(|allowance| allowance.kind == material.outbound()
                        && allowance.reference == *requested
                        && *max_bytes <= allowance.max_bytes)),
                "材料不在原确切外发白名单内，须另授权"
            );
            Ok(ExternalRequestPreflight::RequiresOriginalGovernance)
        }
        ExternalRestrictedRequest::Tool {
            reference: requested,
            ..
        } => {
            reference(requested)?;
            // 成员/回答/材料 grant 不构成本地工具授权；只能交原工具网关重新求交。
            Ok(ExternalRequestPreflight::RequiresSeparateToolAuthorization)
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StartEnvelope {
    version: CapabilityVersion,
    operation_id: String,
    request_id: String,
    start_attempt_id: String,
    remote_instance_id: String,
    task_id: String,
    context_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventEnvelope {
    version: CapabilityVersion,
    operation_id: String,
    request_id: String,
    start_attempt_id: String,
    remote: RemoteCorrelation,
    event_id: String,
    sequence: u64,
    event: TaskEvent,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum TaskEvent {
    Progress {
        text: String,
    },
    Result {
        text: String,
    },
    Question {
        #[serde(rename = "questionId")]
        question_id: String,
        subject: ExternalQuestionSubject,
        text: String,
        #[serde(rename = "deadlineUnixMs")]
        deadline_unix_ms: u64,
    },
    RestrictedRequest {
        request: ExternalRestrictedRequest,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExternalContributionKind {
    Progress,
    Result,
    Question,
    RestrictedRequest,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Contribution {
    event_id: String,
    sequence: u64,
    response_ref: String,
    received_at_ms: u64,
    kind: ExternalContributionKind,
    private_tag: [u8; 32],
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QuestionRecord {
    question_id: String,
    subject: ExternalQuestionSubject,
    deadline_unix_ms: u64,
    reply: Option<ReplyRecord>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReplyRecord {
    reply_id: String,
    private_tag: [u8; 32],
    attempted_at_ms: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskRecord {
    operation_id: String,
    handle_ref: String,
    owner: ConnectionOperationOwner,
    association: OperationAssociation,
    participant: ParticipantRecord,
    prepared_at_ms: u64,
    deadline_unix_ms: u64,
    revision: u64,
    remote: Option<RemoteCorrelation>,
    start_response_ref: Option<String>,
    start_tag: Option<[u8; 32]>,
    contributions: Vec<Contribution>,
    total_received_bytes: u64,
    result_received: bool,
    question: Option<QuestionRecord>,
    closed: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskDocument {
    schema_version: u16,
    instance_id: String,
    fingerprint_key: [u8; 32],
    tasks: Vec<TaskRecord>,
}
struct TaskState {
    document: TaskDocument,
    reopened_read_only: bool,
}
struct TaskInner {
    db: FsDb,
    ledger: ConnectionOperationLedger,
    state: Mutex<TaskState>,
    unavailable: AtomicBool,
}
struct OpenTaskRoot {
    weak: Weak<TaskInner>,
    quarantine: Option<Arc<TaskInner>>,
}
static OPEN_STORES: OnceLock<Mutex<HashMap<PathBuf, OpenTaskRoot>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExternalCommitStatus {
    NotEntered,
    Confirmed,
    Unknown,
    RejectedBeforePublish,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExternalAuditStatus {
    NotEntered,
    Recorded,
    Unknown,
}

/// 只标本地不可逆边界；没有 remote applied/取消确认/费用归零或网络已交付结论。
#[derive(Debug, Clone, Copy, Serialize, thiserror::Error)]
#[serde(rename_all = "camelCase")]
#[error("外部任务未交付：actionMayHaveCompleted={action_may_have_completed}, domainCommit={domain_commit:?}, originalCancel={original_cancel:?}, rootAccounting={root_accounting:?}, completionAudit={completion_audit:?}；保留原事实，禁止自动补票或重放")]
pub(crate) struct ExternalTaskActionFailure {
    pub action_may_have_completed: bool,
    pub domain_commit: ExternalCommitStatus,
    pub original_cancel: ExternalCommitStatus,
    pub root_accounting: ExternalCommitStatus,
    pub completion_audit: ExternalAuditStatus,
    pub delivery_authorized: bool,
}
struct ActionProgress {
    domain: AtomicU8,
    original_cancel: AtomicU8,
    root_accounting: AtomicU8,
    audit: AtomicU8,
    protocol_violation: AtomicBool,
}
impl ActionProgress {
    fn new() -> Self {
        Self {
            domain: AtomicU8::new(0),
            original_cancel: AtomicU8::new(0),
            root_accounting: AtomicU8::new(0),
            audit: AtomicU8::new(0),
            protocol_violation: AtomicBool::new(false),
        }
    }
    fn status(value: &AtomicU8) -> ExternalCommitStatus {
        match value.load(Ordering::SeqCst) {
            0 => ExternalCommitStatus::NotEntered,
            1 => ExternalCommitStatus::Unknown,
            2 => ExternalCommitStatus::Confirmed,
            4 => ExternalCommitStatus::RejectedBeforePublish,
            _ => ExternalCommitStatus::Unknown,
        }
    }
    fn failure(&self) -> ExternalTaskActionFailure {
        let audit = match self.audit.load(Ordering::SeqCst) {
            0 => ExternalAuditStatus::NotEntered,
            2 => ExternalAuditStatus::Recorded,
            _ => ExternalAuditStatus::Unknown,
        };
        let domain = Self::status(&self.domain);
        let cancel = Self::status(&self.original_cancel);
        let root = Self::status(&self.root_accounting);
        let may = |status| {
            matches!(
                status,
                ExternalCommitStatus::Confirmed | ExternalCommitStatus::Unknown
            )
        };
        ExternalTaskActionFailure {
            action_may_have_completed: may(domain)
                || may(cancel)
                || may(root)
                || audit != ExternalAuditStatus::NotEntered,
            domain_commit: domain,
            original_cancel: cancel,
            root_accounting: root,
            completion_audit: audit,
            delivery_authorized: false,
        }
    }
}
struct ActionAttempt {
    inner: Arc<TaskInner>,
    progress: ActionProgress,
    completed: bool,
}
impl Drop for ActionAttempt {
    fn drop(&mut self) {
        if !self.completed
            && (self.progress.failure().action_may_have_completed
                || self.progress.protocol_violation.load(Ordering::SeqCst))
        {
            self.inner.poison();
        }
    }
}
impl TaskInner {
    /// 无 task 锁；panic/Drop 可在任意提交点关闩，不反取 grant/member/配置锁。
    fn poison(self: &Arc<Self>) {
        self.unavailable.store(true, Ordering::SeqCst);
        let mut stores = OPEN_STORES.get_or_init(Mutex::default).lock();
        if let Some(slot) = stores.get_mut(self.db.root()) {
            slot.quarantine = Some(self.clone());
        }
        drop(stores);
        ConnectionOperationLedger::interrupt_live(self.db.root());
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExternalAccessReceipt {
    pub phase: ExternalAccessPhase,
    pub original_cancel: ExternalCommitStatus,
    pub domain_commit: ExternalCommitStatus,
    pub completion_audit: ExternalAuditStatus,
    /// 仅同一当前守卫内允许返回，不代表客户端/远端已收到。
    pub delivery_authorized: bool,
}
struct AccessWindow<'a> {
    started: Instant,
    deadline: Instant,
    current: &'a dyn Fn() -> Result<()>,
}
impl AccessWindow<'_> {
    fn check(&self) -> Result<()> {
        ensure!(Instant::now() < self.deadline, "外部任务历史访问窗口已过期");
        (self.current)()?;
        ensure!(
            Instant::now() < self.deadline,
            "外部任务历史最终核验超过窗口"
        );
        Ok(())
    }
    fn receipt(
        &self,
        phase: ExternalAccessPhase,
        attempt: &ActionProgress,
    ) -> ExternalAccessReceipt {
        let status = attempt.failure();
        ExternalAccessReceipt {
            phase,
            original_cancel: status.original_cancel,
            domain_commit: status.domain_commit,
            completion_audit: status.completion_audit,
            delivery_authorized: true,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ExternalTaskStore {
    inner: Arc<TaskInner>,
}

/// 不实现 Serde/Debug；正文仍是外部数据，交付必须走原脱敏/外部内容包装和当前 ACL。
pub(crate) struct ExternalTaskDelivery {
    pub kind: ExternalContributionKind,
    pub text: Option<String>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExternalEventDisposition {
    Applied,
    Duplicate,
}

/// 只记录回答的未知发送意图，不返回字节、工具、授权、发网许可或 Answered 成功。
pub(crate) struct ExternalAnswerAttempt {
    reply_id: String,
}
impl ExternalAnswerAttempt {
    pub(crate) fn reply_id(&self) -> &str {
        &self.reply_id
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExternalQuestionView {
    pub question_id: String,
    pub subject: ExternalQuestionSubject,
    pub deadline_unix_ms: u64,
    /// Some 表示原回答可能发送；不是远端收到、附带动作批准或重新发送的许可。
    pub answer_attempt_id: Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExternalContributionView {
    pub event_id: String,
    pub sequence: u64,
    pub response_ref: String,
    pub received_at_ms: u64,
    pub kind: ExternalContributionKind,
    pub provenance: &'static str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExternalTaskObservation {
    pub operation_id: String,
    pub association: OperationAssociation,
    pub member: ExternalMemberIdentity,
    pub role: ExternalParticipantRole,
    pub capability: CapabilityDescriptor,
    pub revision: u64,
    pub remote: Option<RemoteCorrelation>,
    pub result_received: bool,
    pub question: Option<ExternalQuestionView>,
    pub contributions: Vec<ExternalContributionView>,
    pub local_acceptance: AcceptanceState,
    /// 唯一费用真值仍是原操作资源视图；None 表示未观测，不是零。
    pub resources: Option<ConnectionResourceView>,
    pub read_only: bool,
    pub input_closed: bool,
    pub storage_unknown: bool,
    pub access: ExternalAccessReceipt,
}

impl ExternalTaskStore {
    /// 同规范化目录共享写者；只创建证据旁记录，绝不连接、spawn、读历史或导入长记忆。
    /// 新进程/全部句柄释放后的打开永远只读，不从耐久记录重建有效发送句柄。
    pub(crate) fn open(data_root: impl AsRef<Path>) -> Result<Self> {
        let db = FsDb::open(data_root)?;
        let root = db.root().canonicalize()?;
        let registrations = super::registration_store::ConnectionRegistrationStore::open(&root)?;
        let instance_id = registrations.instance_id().to_owned();
        let mut stores = OPEN_STORES.get_or_init(Mutex::default).lock();
        stores.retain(|_, slot| slot.quarantine.is_some() || slot.weak.strong_count() > 0);
        if let Some(inner) = stores.get(&root).and_then(|slot| slot.weak.upgrade()) {
            ensure!(
                !inner.unavailable.load(Ordering::SeqCst),
                "外部任务本进程关闩未解除，不得借 Drop/重开补票"
            );
            return Ok(Self { inner });
        }
        ensure!(
            stores.len() < MAX_OPEN_ROOTS,
            "外部任务打开目录容量已满，不丢未知关闩"
        );
        let path = root.join(COLLECTION).join(format!("{DOCUMENT}.json"));
        let (document, reopened_read_only) = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file() && metadata.len() <= MAX_DOCUMENT_BYTES as u64,
                    "外部任务记录不是有界普通文件"
                );
                let mut bytes = Vec::new();
                std::fs::File::open(path)?
                    .take(MAX_DOCUMENT_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                ensure!(bytes.len() <= MAX_DOCUMENT_BYTES, "外部任务记录超限");
                (
                    serde_json::from_slice::<TaskDocument>(&bytes)
                        .context("外部任务记录损坏，不得清空未知证据")?,
                    true,
                )
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ensure!(
                    !root.join(COLLECTION).try_exists()?,
                    "外部任务文档缺失，不得重置 attempt/replay 历史"
                );
                let mut entropy = Vec::new();
                for _ in 0..4 {
                    entropy.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
                }
                let document = TaskDocument {
                    schema_version: 1,
                    instance_id: instance_id.clone(),
                    fingerprint_key: Sha256::digest(&entropy).into(),
                    tasks: Vec::new(),
                };
                db.put_durable(COLLECTION, DOCUMENT, &document)?;
                (document, false)
            }
            Err(error) => return Err(error.into()),
        };
        let ledger = ConnectionOperationLedger::open(&root)?;
        validate_document(&document, &instance_id, &ledger)?;
        let inner = Arc::new(TaskInner {
            db: FsDb::open(&root)?,
            ledger,
            unavailable: AtomicBool::new(false),
            state: Mutex::new(TaskState {
                document,
                reopened_read_only,
            }),
        });
        stores.insert(
            root,
            OpenTaskRoot {
                weak: Arc::downgrade(&inner),
                quarantine: None,
            },
        );
        Ok(Self { inner })
    }

    /// 原操作须已耐久排队、未发送。只登记一次 attempt（原 operationId），不领取发送权。
    /// 调用方之后仍须原 ConnectionHttpDispatch::prepare/run，不可据本句柄自行 outgoing。
    pub(crate) fn prepare_start(
        &self,
        operation: &ConnectionOperation,
        participant: &ExternalParticipantBinding,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
    ) -> Result<ExternalTaskHandle> {
        self.attempt(|attempt| {
            self.prepare_start_attempt(
                operation,
                participant,
                request,
                services,
                authority,
                attempt,
            )
        })
    }
    fn prepare_start_attempt(
        &self,
        operation: &ConnectionOperation,
        participant: &ExternalParticipantBinding,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
        attempt: &ActionProgress,
    ) -> Result<ExternalTaskHandle> {
        ensure!(
            participant.role() != ExternalParticipantRole::QuestionAnswerer,
            "单次问答不是可恢复 start/task 协议"
        );
        ensure!(
            participant.snapshot == *request.snapshot
                && participant.record.registration == request.association.binding
                && participant.capability().id == request.association.capability_id
                && participant.capability().revision == request.association.capability_revision,
            "成员不是当前完整能力/登记快照"
        );
        services.with_admission(request, AdapterAction::Start, |_, _, mut window| {
            with_member(
                authority,
                &participant.record,
                request.owner,
                Some(attempt),
                || {
                    services.root_budget.check_current(request.context)?;
                    let current = self
                        .inner
                        .ledger
                        .get(operation.identity().operation_id())?
                        .context("原任务操作不存在")?;
                    ensure!(
                        current == *operation
                            && current.identity().association() == request.association
                            && request.owner.matches(request.association)
                            && current.effect() == EffectState::NotSent
                            && current.execution()
                                == super::operation_state::ExecutionState::Queued
                            && !current.admission_closed(),
                        "外部 start 只能附着原排队未发送操作"
                    );
                    let deadline_unix_ms = self.inner.ledger.http_dispatch_deadline(
                        (current.identity().operation_id(), current.revision()),
                        request.association,
                    )?;
                    window.tighten_unix_ms(deadline_unix_ms)?;
                    let now_ms = window.now_ms()?;
                    let mut state = self.inner.state.lock();
                    self.writable(&state)?;
                    ensure!(
                        state.document.tasks.len() < MAX_TASKS,
                        "外部任务历史已满，不裁剪未知任务"
                    );
                    ensure!(
                        !state
                            .document
                            .tasks
                            .iter()
                            .any(|task| task.operation_id == current.identity().operation_id()),
                        "原 start attempt 已登记，不签发第二句柄或重试许可"
                    );
                    // 同一成员运行不能被两个业务意图借用；不同任务必须各有实例和证据会话。
                    ensure!(
                        !state.document.tasks.iter().any(|task| task
                            .association
                            .member_instance_id
                            == request.association.member_instance_id
                            || task.association.evidence_session_id
                                == request.association.evidence_session_id),
                        "成员实例/证据会话已用于另一次外部任务"
                    );
                    let handle_ref = uuid::Uuid::new_v4().to_string();
                    let task = TaskRecord {
                        operation_id: current.identity().operation_id().into(),
                        handle_ref: handle_ref.clone(),
                        owner: request.owner.clone(),
                        association: request.association.clone(),
                        participant: participant.record.clone(),
                        prepared_at_ms: now_ms,
                        deadline_unix_ms,
                        revision: 1,
                        remote: None,
                        start_response_ref: None,
                        start_tag: None,
                        contributions: Vec::new(),
                        total_received_bytes: 0,
                        result_received: false,
                        question: None,
                        closed: false,
                    };
                    let mut next = state.document.clone();
                    next.tasks.push(task);
                    self.commit(&mut state, next, attempt, &|| {
                        window.check()?;
                        services.root_budget.check_dispatched(request.context)
                    })?;
                    window.check()?;
                    Ok(ExternalTaskHandle {
                        instance_id: state.document.instance_id.clone(),
                        operation_id: current.identity().operation_id().into(),
                        handle_ref,
                    })
                },
            )
        })
    }

    /// 只从原可信 response owner 借出的确切回执绑定，普通 Value、标题、旧历史无入口。
    /// 原账本须先持久绑定，本旁记录失败只能留下 unknown；两者不是跨文档事务。
    /// 真实 owner 须提供原响应/关联的原子集成后才能装配生产入口。
    pub(crate) fn receive_start(
        &self,
        handle: &ExternalTaskHandle,
        expected_revision: u64,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
        origin: Option<&dyn ExternalTaskOriginOwner>,
    ) -> Result<()> {
        self.with_current_origin(
            handle,
            request,
            services,
            authority,
            origin,
            ExternalOriginKind::StartResponse,
            |state, index, frame| {
                let envelope: StartEnvelope = serde_json::from_slice(frame.bytes)
                    .map_err(|_| anyhow::anyhow!("外部 start 回执字段无效"))?;
                envelope.version.validate()?;
                let task = &state.document.tasks[index];
                ensure!(
                    envelope.operation_id == task.operation_id
                        && envelope.start_attempt_id == task.operation_id
                        && envelope.request_id == task.association.request_id
                        && envelope.remote_instance_id
                            == task.association.binding.source().scope().authority_id(),
                    "start 不是原可信操作/请求/实例"
                );
                reference(&envelope.context_id)?;
                let remote = RemoteCorrelation::new(
                    frame.operation.identity(),
                    envelope.remote_instance_id,
                    envelope.task_id,
                    Some(envelope.context_id),
                )?;
                // origin owner 必须已经在原账本提交同一绑定；本旁记录不能凭正文绕过它。
                ensure!(
                    frame.operation.remote() == Some(&remote),
                    "缺少原操作账本的精确远端绑定，保持 unknown"
                );
                let tag = body_tag(&state.document.fingerprint_key, b"start", frame.bytes)?;
                if task.remote.is_some() {
                    ensure!(
                        task.remote.as_ref() == Some(&remote)
                            && task.start_tag == Some(tag)
                            && task.start_response_ref.as_deref() == Some(frame.response_ref),
                        "不能替换原 start 回执"
                    );
                    return Ok(());
                }
                ensure!(task.revision == expected_revision, "外部任务 revision 冲突");
                ensure!(
                    !state
                        .document
                        .tasks
                        .iter()
                        .any(|other| other.remote.as_ref().is_some_and(|bound| bound
                            .remote_instance_id()
                            == remote.remote_instance_id()
                            && other.association.binding.source().scope().account_id()
                                == task.association.binding.source().scope().account_id()
                            && (bound.task_id() == remote.task_id()
                                || bound.context_id() == remote.context_id()))),
                    "新任务不能复用其他任务/项目/成员的远端 task 或 context"
                );
                let mut next = state.document.clone();
                let task = &mut next.tasks[index];
                task.remote = Some(remote);
                task.start_response_ref = Some(frame.response_ref.into());
                task.start_tag = Some(tag);
                task.total_received_bytes = frame.bytes.len() as u64;
                bump(task)?;
                state.document = next;
                Ok(())
            },
        )
    }

    pub(crate) fn receive_event(
        &self,
        handle: &ExternalTaskHandle,
        expected_revision: u64,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
        origin: Option<&dyn ExternalTaskOriginOwner>,
    ) -> Result<(ExternalEventDisposition, Option<ExternalTaskDelivery>)> {
        let mut disposition = ExternalEventDisposition::Applied;
        let mut delivery = None;
        self.with_current_origin(
            handle,
            request,
            services,
            authority,
            origin,
            ExternalOriginKind::TaskEvent,
            |state, index, frame| {
                let envelope: EventEnvelope = serde_json::from_slice(frame.bytes)
                    .map_err(|_| anyhow::anyhow!("外部事件字段无效"))?;
                envelope.version.validate()?;
                uuid_ref(&envelope.event_id)?;
                let task = &state.document.tasks[index];
                ensure!(
                    envelope.operation_id == task.operation_id
                        && envelope.start_attempt_id == task.operation_id
                        && envelope.request_id == task.association.request_id
                        && task.remote.as_ref() == Some(&envelope.remote)
                        && frame.operation.remote() == Some(&envelope.remote)
                        && envelope.sequence > 0,
                    "外部事件不是原精确 task"
                );
                let tag = body_tag(&state.document.fingerprint_key, b"event", frame.bytes)?;
                if let Some(prior) = task
                    .contributions
                    .iter()
                    .find(|item| item.event_id == envelope.event_id)
                {
                    ensure!(
                        prior.sequence == envelope.sequence && prior.private_tag == tag,
                        "外部事件 replay 异参冲突"
                    );
                    disposition = ExternalEventDisposition::Duplicate;
                    return Ok(());
                }
                ensure!(
                    task.revision == expected_revision
                        && task.contributions.len() < MAX_EVENTS
                        && task
                            .contributions
                            .last()
                            .is_none_or(|item| item.sequence < envelope.sequence),
                    "外部事件 CAS/序列/数量无效"
                );
                let bytes = task
                    .total_received_bytes
                    .checked_add(frame.bytes.len() as u64)
                    .context("外部观察字节溢出")?;
                ensure!(
                    bytes <= MAX_TASK_BYTES,
                    "外部任务观察累计超限，不删除旧证据"
                );
                let mut next = state.document.clone();
                let task = &mut next.tasks[index];
                let (kind, text) = match envelope.event {
                    TaskEvent::Progress { text } => {
                        ensure!(!task.result_received, "结果后迟到进度不能回退观察");
                        check_text(&text)?;
                        (ExternalContributionKind::Progress, Some(text))
                    }
                    TaskEvent::Result { text } => {
                        ensure!(!task.result_received, "不能重复交付第二份结果");
                        check_text(&text)?;
                        task.result_received = true;
                        // 空/非空文本和 selfclaim 均不写 AcceptanceState 或 EffectState。
                        (ExternalContributionKind::Result, Some(text))
                    }
                    TaskEvent::Question {
                        question_id,
                        subject,
                        text,
                        deadline_unix_ms,
                    } => {
                        reference(&question_id)?;
                        check_text(&text)?;
                        ensure!(
                            task.question.is_none()
                                && deadline_unix_ms > frame.received_at_ms
                                && deadline_unix_ms > request.now_ms
                                && deadline_unix_ms <= task.deadline_unix_ms,
                            "只允许一条有界问题，不能覆盖/续期开新问题"
                        );
                        task.question = Some(QuestionRecord {
                            question_id,
                            subject,
                            deadline_unix_ms,
                            reply: None,
                        });
                        (ExternalContributionKind::Question, Some(text))
                    }
                    TaskEvent::RestrictedRequest { request } => {
                        match request {
                            ExternalRestrictedRequest::Material {
                                reference: value,
                                max_bytes,
                                ..
                            } => {
                                reference(&value)?;
                                ensure!(
                                    (1..=MAX_FRAME_BYTES as u64).contains(&max_bytes),
                                    "材料请求大小无效"
                                );
                            }
                            ExternalRestrictedRequest::Tool {
                                reference: value, ..
                            } => reference(&value)?,
                        }
                        // 只留提议元数据，不解析文件、不执行工具、不创建 grant/审批/成员。
                        (ExternalContributionKind::RestrictedRequest, None)
                    }
                };
                task.total_received_bytes = bytes;
                task.contributions.push(Contribution {
                    event_id: envelope.event_id,
                    sequence: envelope.sequence,
                    response_ref: frame.response_ref.into(),
                    received_at_ms: frame.received_at_ms,
                    kind,
                    private_tag: tag,
                });
                bump(task)?;
                delivery = Some(ExternalTaskDelivery { kind, text });
                state.document = next;
                Ok(())
            },
        )?;
        Ok((disposition, delivery))
    }

    /// 当前 task/成员/原 grant 的否定预检；静态 grant 副本不能单独放行。返回的两种
    /// Requires* 均不是执行许可，只有原材料/工具 owner 可以另行授权并执行。
    pub(crate) fn preflight_request(
        &self,
        handle: &ExternalTaskHandle,
        proposal: &ExternalRestrictedRequest,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
    ) -> Result<ExternalRequestPreflight> {
        let record = self.record_for_handle(handle, request.owner)?;
        ensure!(
            record.association == *request.association
                && record.participant.capability == *request.snapshot.descriptor(),
            "提议不是原任务/完整能力声明"
        );
        // 先读取快照，再在原授权同步段重验；不能在 grant 锁中再次 observe 同一存储。
        let grant =
            services
                .grants
                .observe(request.grant_id, request.owner, services.permissions)?;
        services.with_admission(request, AdapterAction::Status, |_, _, mut window| {
            with_member(authority, &record.participant, request.owner, None, || {
                window.tighten_unix_ms(record.deadline_unix_ms)?;
                if let Some(question) = &record.question {
                    window.tighten_unix_ms(question.deadline_unix_ms)?;
                }
                services.root_budget.check_dispatched(request.context)?;
                let current = self
                    .inner
                    .ledger
                    .get(handle.operation_id())?
                    .context("提议原操作不存在")?;
                ensure!(
                    current.identity().association() == request.association
                        && !current.admission_closed()
                        && current.remote() == record.remote.as_ref()
                        && record.remote.is_some(),
                    "提议不是原活动 task"
                );
                let state = self.inner.state.lock();
                self.writable(&state)?;
                let index = handle_index(&state.document, handle, request.owner)?;
                ensure!(
                    !state.document.tasks[index].closed,
                    "任务已关闭，拒绝迟到工具/材料提议"
                );
                let outcome = preflight_restricted_request(
                    proposal,
                    &grant,
                    request.owner,
                    request.association,
                    window.now_ms()?,
                )?;
                window.check()?;
                Ok(outcome)
            })
        })
    }

    /// 原 authenticated answer 入口的发送前旁记录，不是 answer dispatch。缺少原动作
    /// 参数/材料/审批/发送CAS接线时，调用方不得发送；本接口没有任何 outgoing 方法。
    /// 原根先计 Answer，再耐久登记一次未知尝试；失败宁多计，不恢复或上调预算。
    // 原任务、当前授权、服务和回答版本分别核对，保持现有调用边界。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_answer_attempt(
        &self,
        handle: &ExternalTaskHandle,
        expected_revision: u64,
        question_id: &str,
        reply_id: &str,
        answer: &str,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
    ) -> Result<ExternalAnswerAttempt> {
        self.attempt(|attempt| {
            self.record_answer_attempt_current(
                handle,
                expected_revision,
                question_id,
                reply_id,
                answer,
                request,
                services,
                authority,
                attempt,
            )
        })
    }
    #[allow(clippy::too_many_arguments)]
    fn record_answer_attempt_current(
        &self,
        handle: &ExternalTaskHandle,
        expected_revision: u64,
        question_id: &str,
        reply_id: &str,
        answer: &str,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
        attempt: &ActionProgress,
    ) -> Result<ExternalAnswerAttempt> {
        reference(question_id)?;
        uuid_ref(reply_id)?;
        check_text(answer)?;
        let record = self.record_for_handle(handle, request.owner)?;
        ensure!(
            record.association == *request.association
                && record.participant.capability == *request.snapshot.descriptor(),
            "回答不是原任务/完整能力声明"
        );
        services.with_admission(request, AdapterAction::Answer, |_, _, mut window| {
            with_member(
                authority,
                &record.participant,
                request.owner,
                Some(attempt),
                || {
                    window.tighten_unix_ms(record.deadline_unix_ms)?;
                    let current = self
                        .inner
                        .ledger
                        .get(handle.operation_id())?
                        .context("回答原操作不存在")?;
                    ensure!(
                        current.identity().association() == request.association
                            && !current.admission_closed()
                            && current.remote() == record.remote.as_ref()
                            && record.remote.is_some(),
                        "回答不属于原活动 task"
                    );
                    let mut state = self.inner.state.lock();
                    self.writable(&state)?;
                    let index = handle_index(&state.document, handle, request.owner)?;
                    let task = &state.document.tasks[index];
                    ensure!(
                        !task.closed && task.revision == expected_revision,
                        "回答 task 已关闭或 CAS 冲突"
                    );
                    let question = task.question.as_ref().context("原任务没有待输入问题")?;
                    ensure!(
                        question.question_id == question_id && question.reply.is_none(),
                        "问题不属于原 task 或回答尝试已领取，禁止 replay"
                    );
                    ensure!(
                        question.subject == ExternalQuestionSubject::Clarification,
                        "额外数据/工具/费用/发布须另授权，普通回答不得批准"
                    );
                    window.tighten_unix_ms(question.deadline_unix_ms)?;
                    let now_ms = window.now_ms()?;
                    let tag = body_tag(
                        &state.document.fingerprint_key,
                        b"answer",
                        &serde_json::to_vec(&(question_id, reply_id, answer))?,
                    )?;
                    services.root_budget.check_current(request.context)?;
                    // 不重入授权锁；只消费原账本/ToolGateway 的根计数，绝不新建预算桶。
                    attempt.root_accounting.store(1, Ordering::SeqCst);
                    self.inner.ledger.consume_activity(
                        handle.operation_id(),
                        ConnectionActivity::Answer,
                        request,
                        services.root_budget,
                        answer.len() as u64,
                    )?;
                    attempt.root_accounting.store(2, Ordering::SeqCst);
                    let mut next = state.document.clone();
                    let task = &mut next.tasks[index];
                    task.question.as_mut().context("原问题丢失")?.reply = Some(ReplyRecord {
                        reply_id: reply_id.into(),
                        private_tag: tag,
                        attempted_at_ms: now_ms,
                    });
                    bump(task)?;
                    self.commit(&mut state, next, attempt, &|| {
                        window.check()?;
                        services.root_budget.check_dispatched(request.context)?;
                        let latest = self
                            .inner
                            .ledger
                            .get(handle.operation_id())?
                            .context("回答原操作不存在")?;
                        ensure!(
                            latest == current && !latest.admission_closed(),
                            "回答提交前原任务已变更/停止"
                        );
                        Ok(())
                    })?;
                    window.check()?;
                    Ok(ExternalAnswerAttempt {
                        reply_id: reply_id.into(),
                    })
                },
            )
        })
    }

    /// 取消只消费原历史 owner 的已授权借用，不在 member/task 锁内重新获取 grant。
    /// 原账本停止、领域关闭、完成审计和允许返回四个阶段分别确认；任何后验失权不回滚。
    pub(crate) fn cancel(
        &self,
        handle: &ExternalTaskHandle,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
    ) -> Result<ExternalAccessReceipt> {
        self.access(
            handle.operation_id(),
            request.grant_id,
            request.owner,
            ExternalAccessPhase::Cancel,
            authority,
            |record, frame, window, attempt| {
                ensure!(
                    record.association == *request.association,
                    "取消不是原完整操作绑定"
                );
                {
                    let state = self.inner.state.lock();
                    window.check()?;
                    self.writable(&state)?;
                    handle_index(&state.document, handle, request.owner)?;
                }
                let original = self
                    .inner
                    .ledger
                    .get(handle.operation_id())?
                    .context("取消原操作不存在")?;
                ensure!(
                    original.identity().association() == &record.association,
                    "取消原操作已变更归属"
                );
                window.check()?;
                if !original.admission_closed() {
                    let cancel = frame
                        .cancel_original
                        .context("缺少原账本持锁历史取消借用；禁止裸停止或反取 grant")?;
                    let checks = std::cell::Cell::new(0usize);
                    let check_failed = std::cell::Cell::new(false);
                    let final_current = || {
                        checks.set(checks.get().saturating_add(1));
                        let result = window.check();
                        if result.is_err() {
                            check_failed.set(true);
                        }
                        result
                    };
                    attempt.original_cancel.store(1, Ordering::SeqCst);
                    cancel(&final_current)?;
                    ensure!(
                        checks.get() >= 2 && !check_failed.get(),
                        "原取消 owner 未消费最终 current 或吞掉其失败，不能信其自报 Ok"
                    );
                    let stopped = self
                        .inner
                        .ledger
                        .get(handle.operation_id())?
                        .context("原取消后操作不存在")?;
                    ensure!(
                        stopped.identity().association() == &record.association
                            && stopped.admission_closed(),
                        "原取消没有可读取的同操作关闭事实"
                    );
                    attempt.original_cancel.store(2, Ordering::SeqCst);
                    window.check()?;
                }
                let revision = {
                    let mut state = self.inner.state.lock();
                    window.check()?;
                    self.writable(&state)?;
                    let index = handle_index(&state.document, handle, request.owner)?;
                    if !state.document.tasks[index].closed {
                        let mut next = state.document.clone();
                        next.tasks[index].closed = true;
                        bump(&mut next.tasks[index])?;
                        self.commit(&mut state, next, attempt, &|| window.check())?;
                    }
                    state.document.tasks[index].revision
                };
                self.access_audit(
                    record,
                    ExternalAccessPhase::Cancel,
                    revision,
                    services,
                    window,
                    attempt,
                )?;
                window.check()?;
                Ok(window.receipt(ExternalAccessPhase::Cancel, attempt))
            },
        )
    }

    /// 历史访问只读本地已有记录，不恢复句柄、不联网/轮询/补答或更改验收事实。
    pub(crate) fn observe_for_owner(
        &self,
        operation_id: &str,
        grant_id: &str,
        owner: &ConnectionOperationOwner,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
        now_ms: u64,
    ) -> Result<ExternalTaskObservation> {
        self.access(
            operation_id,
            grant_id,
            owner,
            ExternalAccessPhase::Observe,
            authority,
            |record, _, window, attempt| {
                let operation = self
                    .inner
                    .ledger
                    .get(operation_id)?
                    .context("观察原操作不存在")?;
                ensure!(
                    operation.identity().association() == &record.association,
                    "观察原操作归属已变化"
                );
                let (task, reopened_read_only) = {
                    let state = self.inner.state.lock();
                    window.check()?;
                    (
                        state
                            .document
                            .tasks
                            .iter()
                            .find(|task| task.operation_id == operation_id && task.owner == *owner)
                            .context("外部任务不存在或不可访问")?
                            .clone(),
                        state.reopened_read_only,
                    )
                };
                let elapsed = u64::try_from(window.started.elapsed().as_millis())
                    .context("历史观察耗时溢出")?;
                let now_ms = now_ms.checked_add(elapsed).context("历史观察时钟溢出")?;
                ensure!(now_ms >= task.prepared_at_ms, "观察时钟无效");
                let storage_unknown = self.inner.unavailable.load(Ordering::SeqCst);
                let input_closed = storage_unknown
                    || reopened_read_only
                    || task.closed
                    || operation.admission_closed()
                    || now_ms >= task.deadline_unix_ms
                    || task
                        .question
                        .as_ref()
                        .is_some_and(|question| now_ms >= question.deadline_unix_ms);
                let resources = self.inner.ledger.resource_view(operation_id)?;
                let mut view = ExternalTaskObservation {
                    operation_id: task.operation_id.clone(),
                    association: task.association.clone(),
                    member: task.participant.member.clone(),
                    role: task.participant.role,
                    capability: task.participant.capability.clone(),
                    revision: task.revision,
                    remote: task.remote.clone(),
                    result_received: task.result_received,
                    question: task.question.as_ref().map(|question| ExternalQuestionView {
                        question_id: question.question_id.clone(),
                        subject: question.subject,
                        deadline_unix_ms: question.deadline_unix_ms,
                        answer_attempt_id: question
                            .reply
                            .as_ref()
                            .map(|reply| reply.reply_id.clone()),
                    }),
                    contributions: task
                        .contributions
                        .iter()
                        .map(|item| ExternalContributionView {
                            event_id: item.event_id.clone(),
                            sequence: item.sequence,
                            response_ref: item.response_ref.clone(),
                            received_at_ms: item.received_at_ms,
                            kind: item.kind,
                            provenance: "remote_report",
                        })
                        .collect(),
                    local_acceptance: operation.acceptance(),
                    resources,
                    read_only: reopened_read_only || storage_unknown,
                    input_closed,
                    storage_unknown,
                    access: window.receipt(ExternalAccessPhase::Observe, attempt),
                };
                window.check()?;
                self.access_audit(
                    record,
                    ExternalAccessPhase::Observe,
                    task.revision,
                    services,
                    window,
                    attempt,
                )?;
                view.access = window.receipt(ExternalAccessPhase::Observe, attempt);
                window.check()?;
                Ok(view)
            },
        )
    }

    fn access<T>(
        &self,
        operation_id: &str,
        grant_id: &str,
        owner: &ConnectionOperationOwner,
        phase: ExternalAccessPhase,
        authority: Option<&dyn ExternalMemberAuthority>,
        run: impl FnOnce(
            &TaskRecord,
            &ExternalTaskAccessFrame<'_>,
            &AccessWindow<'_>,
            &ActionProgress,
        ) -> Result<T>,
    ) -> Result<T> {
        // 起点先于短 task 快照和任何外层锁等待。快照锁释放后才进入 grant→member→task。
        let started = Instant::now();
        let hard_deadline = started
            .checked_add(Duration::from_millis(MAX_ACCESS_MS))
            .context("外部历史访问窗口溢出")?;
        uuid_ref(operation_id)?;
        uuid_ref(grant_id)?;
        owner.validate()?;
        let record = {
            let state = self.inner.state.lock();
            state
                .document
                .tasks
                .iter()
                .find(|task| task.operation_id == operation_id && task.owner == *owner)
                .context("外部任务不存在或不可访问")?
                .clone()
        };
        record.participant.validate(owner)?;
        ensure!(
            record.association.authorization_revision == format!("grant:{grant_id}:1"),
            "不是原历史 grant 绑定"
        );
        let authority = authority.context("没有原 grant/成员历史访问借用 owner")?;
        let request = ExternalTaskAccessRequest {
            operation_id,
            member: &record.participant.member,
            owner,
            registration: &record.participant.registration,
            capability: &record.participant.capability,
            association: &record.association,
            grant_id,
        };
        self.attempt_mode(phase == ExternalAccessPhase::Observe, |attempt| {
            let mut run = Some(run);
            let mut value = None;
            let mut calls = 0usize;
            let mut callback_failed = false;
            let mut access_deadline = None;
            let outcome = authority.with_access(&request, phase, &mut |frame| {
                calls = calls.saturating_add(1);
                if calls > 1 {
                    attempt.protocol_violation.store(true, Ordering::SeqCst);
                }
                let result = (|| {
                    ensure!(calls == 1, "历史访问 owner 重复回调");
                    let deadline = frame.until.min(hard_deadline);
                    access_deadline = Some(deadline);
                    let window = AccessWindow {
                        started,
                        deadline,
                        current: frame.current,
                    };
                    window.check()?;
                    ensure!(
                        frame.grant.id() == grant_id
                            && &frame.grant.request().owner == owner
                            && frame.grant.request().binding == *request.registration
                            && frame.grant.request().capability == *request.capability
                            && owner.matches(request.association),
                        "历史 loan 不匹配完整原 grant/成员/能力"
                    );
                    // 不调用 get_for_owner/cancel_for_owner/grants.observe：它们会反向拿 grant。
                    let action = run.take().context("历史访问动作已经消费")?;
                    let output = action(&record, &frame, &window, attempt)?;
                    window.check()?;
                    value = Some(output);
                    Ok(())
                })();
                callback_failed |= result.is_err();
                result
            });
            ensure!(
                calls == 1
                    && !callback_failed
                    && outcome.is_ok()
                    && access_deadline.is_some_and(|deadline| Instant::now() < deadline),
                "历史 owner 未完成唯一最终核验或吞掉内层错误，不交付结果"
            );
            value.context("历史访问 owner 没有返回域结果")
        })
    }

    fn access_audit(
        &self,
        task: &TaskRecord,
        phase: ExternalAccessPhase,
        revision: u64,
        services: &ConnectionOperationServices<'_>,
        window: &AccessWindow<'_>,
        attempt: &ActionProgress,
    ) -> Result<()> {
        window.check()?;
        attempt.audit.store(1, Ordering::SeqCst);
        let status = attempt.failure();
        services.audit.audit_dispatch(&task.owner.session_id, &serde_json::json!({
            "kind": "connection.external_task.access", "schemaVersion": 1, "phase": phase,
            "operationId": task.operation_id, "memberBindingId": task.participant.member.binding_id,
            "revision": revision, "originalCancel": status.original_cancel, "domainCommit": status.domain_commit,
            "completionAudit": "recording", "delivery": "pending_final_access",
        }))?;
        // 原 Store 确认追加，不冒称跨文档事务、fsync 耐久或客户端已收到。
        attempt.audit.store(2, Ordering::SeqCst);
        window.check()
    }

    fn record_for_handle(
        &self,
        handle: &ExternalTaskHandle,
        owner: &ConnectionOperationOwner,
    ) -> Result<TaskRecord> {
        let state = self.inner.state.lock();
        self.writable(&state)?;
        let index = handle_index(&state.document, handle, owner)?;
        Ok(state.document.tasks[index].clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn with_current_origin(
        &self,
        handle: &ExternalTaskHandle,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
        origin: Option<&dyn ExternalTaskOriginOwner>,
        kind: ExternalOriginKind,
        receive: impl FnMut(&mut TaskState, usize, ExternalOriginFrame<'_>) -> Result<()>,
    ) -> Result<()> {
        self.attempt(|attempt| {
            self.with_current_origin_attempt(
                handle, request, services, authority, origin, kind, receive, attempt,
            )
        })
    }
    #[allow(clippy::too_many_arguments)]
    fn with_current_origin_attempt(
        &self,
        handle: &ExternalTaskHandle,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        authority: Option<&dyn ExternalMemberAuthority>,
        origin: Option<&dyn ExternalTaskOriginOwner>,
        kind: ExternalOriginKind,
        mut receive: impl FnMut(&mut TaskState, usize, ExternalOriginFrame<'_>) -> Result<()>,
        attempt: &ActionProgress,
    ) -> Result<()> {
        let origin = origin.context("原可信异步响应 owner 未装配，不能认领 task/正文")?;
        let record = self.record_for_handle(handle, request.owner)?;
        ensure!(
            record.association == *request.association
                && record.participant.capability == *request.snapshot.descriptor()
                && request
                    .snapshot
                    .matches_binding(&record.participant.registration)?,
            "不是原完整任务/能力快照"
        );
        services.with_admission(
            request,
            if kind == ExternalOriginKind::StartResponse {
                AdapterAction::Start
            } else {
                AdapterAction::Status
            },
            |_, _, mut window| {
                with_member(
                    authority,
                    &record.participant,
                    request.owner,
                    Some(attempt),
                    || {
                        window.tighten_unix_ms(record.deadline_unix_ms)?;
                        let mut count = 0usize;
                        let mut callback_failed = false;
                        let mut callback_completed = false;
                        let outcome = origin.with_current_origin(
                            kind,
                            handle.operation_id(),
                            handle.start_attempt_id(),
                            &mut |frame| {
                                count = count.saturating_add(1);
                                if count > 1 {
                                    attempt.protocol_violation.store(true, Ordering::SeqCst);
                                }
                                let result = (|| {
                                    ensure!(count == 1, "原响应 owner 不能重复交付同一同步段");
                                    window.check()?;
                                    services.root_budget.check_dispatched(request.context)?;
                                    uuid_ref(frame.response_ref)?;
                                    ensure!(
                                        frame.kind == kind
                                            && !frame.bytes.is_empty()
                                            && frame.bytes.len() <= MAX_FRAME_BYTES
                                            && frame.bytes.len() as u64
                                                <= request.capability.limits.max_output_bytes
                                            && frame.operation.identity().operation_id()
                                                == handle.operation_id()
                                            && frame.operation.identity().association()
                                                == request.association
                                            && frame.operation.effect() != EffectState::NotSent
                                            && !frame.operation.admission_closed()
                                            && frame.received_at_ms >= record.prepared_at_ms
                                            && frame.received_at_ms <= window.now_ms()?,
                                        "缺少原已发送、未关闭、当前期限内的可信响应"
                                    );
                                    let current = self
                                        .inner
                                        .ledger
                                        .get(handle.operation_id())?
                                        .context("原响应操作不存在")?;
                                    ensure!(
                                        current == *frame.operation,
                                        "原响应 owner 借出了旧操作快照"
                                    );
                                    let value: serde_json::Value =
                                        serde_json::from_slice(frame.bytes).map_err(|_| {
                                            anyhow::anyhow!("原外部响应不是合法 JSON")
                                        })?;
                                    request
                                        .snapshot
                                        .descriptor()
                                        .validate_output(&value)
                                        .map_err(|_| {
                                            anyhow::anyhow!("原外部响应不符合当前完整能力输出限制")
                                        })?;
                                    let mut state = self.inner.state.lock();
                                    self.writable(&state)?;
                                    let index =
                                        handle_index(&state.document, handle, request.owner)?;
                                    let task = &state.document.tasks[index];
                                    ensure!(
                                        !task.closed
                                            && task.question.as_ref().is_none_or(|question| window
                                                .now_ms()
                                                .is_ok_and(|now| now < question.deadline_unix_ms)),
                                        "任务/问题已关闭或截止，拒绝迟到输入"
                                    );
                                    // 在独立候选副本上运行；解码/CAS失败不会修改内存或持久证据。
                                    let mut candidate = TaskState {
                                        document: state.document.clone(),
                                        reopened_read_only: false,
                                    };
                                    receive(&mut candidate, index, frame)?;
                                    if let Some(question) =
                                        &candidate.document.tasks[index].question
                                    {
                                        window.tighten_unix_ms(question.deadline_unix_ms)?;
                                    }
                                    let check = || {
                                        window.check()?;
                                        services.root_budget.check_dispatched(request.context)?;
                                        let latest = self
                                            .inner
                                            .ledger
                                            .get(handle.operation_id())?
                                            .context("原响应操作不存在")?;
                                        ensure!(
                                            latest == current && !latest.admission_closed(),
                                            "观察提交前原任务已变更/停止"
                                        );
                                        Ok(())
                                    };
                                    if candidate.document.tasks[index].revision
                                        != state.document.tasks[index].revision
                                    {
                                        self.commit(
                                            &mut state,
                                            candidate.document,
                                            attempt,
                                            &check,
                                        )?;
                                    } else {
                                        check()?;
                                    }
                                    window.check()?;
                                    callback_completed = true;
                                    Ok(())
                                })();
                                callback_failed |= result.is_err();
                                result
                            },
                        );
                        ensure!(
                            count == 1 && callback_completed && !callback_failed && outcome.is_ok(),
                            "原响应 owner 未完成唯一原回读或吞掉内层错误"
                        );
                        Ok(())
                    },
                )
            },
        )
    }

    fn attempt<T>(&self, run: impl FnOnce(&ActionProgress) -> Result<T>) -> Result<T> {
        self.attempt_mode(false, run)
    }
    fn attempt_mode<T>(
        &self,
        allow_closed_history: bool,
        run: impl FnOnce(&ActionProgress) -> Result<T>,
    ) -> Result<T> {
        let mut attempt = ActionAttempt {
            inner: self.inner.clone(),
            progress: ActionProgress::new(),
            completed: false,
        };
        match run(&attempt.progress) {
            Ok(value) if allow_closed_history || !self.inner.unavailable.load(Ordering::SeqCst) => {
                attempt.completed = true;
                Ok(value)
            }
            Ok(_) => Err(anyhow::Error::new(attempt.progress.failure())),
            Err(_) => Err(anyhow::Error::new(attempt.progress.failure())),
        }
    }
    fn writable(&self, state: &TaskState) -> Result<()> {
        ensure!(
            !self.inner.unavailable.load(Ordering::SeqCst) && !state.reopened_read_only,
            "外部任务已关闭或重开只读，不能恢复 start/answer/回调准入"
        );
        Ok(())
    }
    fn commit(
        &self,
        state: &mut TaskState,
        next: TaskDocument,
        attempt: &ActionProgress,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.writable(state)?;
        ensure!(
            serde_json::to_vec(&next)?.len() <= MAX_DOCUMENT_BYTES,
            "外部任务文档超限，不能裁剪旧未知证据"
        );
        let final_check = || {
            ensure!(
                !self.inner.unavailable.load(Ordering::SeqCst),
                "外部任务已因另一不可逆失败关闩"
            );
            check()?;
            ensure!(
                !self.inner.unavailable.load(Ordering::SeqCst),
                "外部任务最终核验期间已关闩"
            );
            Ok(())
        };
        final_check()?;
        attempt.domain.store(1, Ordering::SeqCst);
        if let Err(error) =
            self.inner
                .db
                .put_durable_checked(COLLECTION, DOCUMENT, &next, &final_check)
        {
            if error
                .downcast_ref::<crate::fsdb::DurableWriteRejected>()
                .is_some()
            {
                attempt.domain.store(4, Ordering::SeqCst); // 最终 rename 前明确拒绝：目标零替换。
            } else {
                attempt.domain.store(3, Ordering::SeqCst);
            }
            return Err(error);
        }
        attempt.domain.store(2, Ordering::SeqCst);
        state.document = next;
        final_check()
    }
}

fn handle_index(
    document: &TaskDocument,
    handle: &ExternalTaskHandle,
    owner: &ConnectionOperationOwner,
) -> Result<usize> {
    ensure!(document.instance_id == handle.instance_id, "任务句柄跨安装");
    document
        .tasks
        .iter()
        .position(|task| {
            task.operation_id == handle.operation_id
                && task.handle_ref == handle.handle_ref
                && task.owner == *owner
        })
        .context("外部任务不存在或句柄/owner不匹配")
}
fn bump(task: &mut TaskRecord) -> Result<()> {
    task.revision = task
        .revision
        .checked_add(1)
        .context("外部任务 revision 耗尽")?;
    Ok(())
}
fn body_tag(key: &[u8; 32], domain: &[u8], bytes: &[u8]) -> Result<[u8; 32]> {
    let mut mac =
        HmacSha256::new_from_slice(key).map_err(|_| anyhow::anyhow!("外部任务私有指纹密钥无效"))?;
    mac.update(domain);
    mac.update(&[0]);
    mac.update(bytes);
    Ok(mac.finalize().into_bytes().into())
}
fn reference(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)),
        "需要有界非秘密引用"
    );
    Ok(())
}
fn uuid_ref(value: &str) -> Result<()> {
    let id = uuid::Uuid::parse_str(value)?;
    ensure!(!id.is_nil() && id.to_string() == value, "需要规范非空 UUID");
    Ok(())
}
fn check_text(value: &str) -> Result<()> {
    ensure!(value.len() <= MAX_TEXT_BYTES, "外部文本超过单次字节上限");
    Ok(())
}

fn validate_document(
    document: &TaskDocument,
    instance_id: &str,
    ledger: &ConnectionOperationLedger,
) -> Result<()> {
    ensure!(
        document.schema_version == 1
            && document.instance_id == instance_id
            && document.fingerprint_key != [0; 32]
            && document.tasks.len() <= MAX_TASKS,
        "外部任务版本、安装或数量无效"
    );
    let mut operations = HashSet::new();
    let mut handles = HashSet::new();
    let mut evidence = HashSet::new();
    let mut instances = HashSet::new();
    let mut remote_tasks = HashSet::new();
    let mut contexts = HashSet::new();
    for task in &document.tasks {
        uuid_ref(&task.operation_id)?;
        uuid_ref(&task.handle_ref)?;
        task.participant.validate(&task.owner)?;
        let original = ledger
            .get(&task.operation_id)?
            .context("外部证据缺少原操作，不得重新认领")?;
        ensure!(
            operations.insert(&task.operation_id)
                && handles.insert(&task.handle_ref)
                && original.identity().association() == &task.association
                && task.owner.matches(&task.association)
                && task.participant.registration == task.association.binding
                && task.participant.capability.id == task.association.capability_id
                && task.participant.capability.revision == task.association.capability_revision
                && task.association.binding.connection().instance_id() == instance_id
                && task.revision > 0
                && task.prepared_at_ms > 0
                && task.deadline_unix_ms > task.prepared_at_ms
                && task.deadline_unix_ms - task.prepared_at_ms <= 600_000
                && task.contributions.len() <= MAX_EVENTS
                && task.total_received_bytes <= MAX_TASK_BYTES
                && evidence.insert(&task.association.evidence_session_id)
                && instances.insert(
                    task.association
                        .member_instance_id
                        .as_deref()
                        .context("外部成员实例缺失")?
                ),
            "外部任务归属/版本/边界无效"
        );
        ensure!(
            task.remote.is_some() == task.start_response_ref.is_some()
                && task.remote.is_some() == task.start_tag.is_some(),
            "远端绑定缺少原 start 回执"
        );
        if let Some(remote) = &task.remote {
            ensure!(
                original.remote() == Some(remote)
                    && task.start_tag != Some([0; 32])
                    && remote.remote_instance_id()
                        == task.association.binding.source().scope().authority_id(),
                "远端旁记录不匹配原可信操作"
            );
            uuid_ref(
                task.start_response_ref
                    .as_deref()
                    .context("start 响应引用缺失")?,
            )?;
            let account = task.association.binding.source().scope().account_id();
            ensure!(
                remote_tasks.insert((remote.remote_instance_id(), account, remote.task_id()))
                    && contexts.insert((
                        remote.remote_instance_id(),
                        account,
                        remote.context_id().context("独立任务上下文缺失")?
                    )),
                "外部任务/上下文跨域复用"
            );
        }
        let mut event_ids = HashSet::new();
        let mut sequence = 0;
        let mut results = 0;
        let mut questions = 0;
        for item in &task.contributions {
            uuid_ref(&item.event_id)?;
            uuid_ref(&item.response_ref)?;
            ensure!(
                task.remote.is_some()
                    && event_ids.insert(&item.event_id)
                    && item.sequence > sequence
                    && item.private_tag != [0; 32]
                    && item.received_at_ms >= task.prepared_at_ms
                    && item.received_at_ms < task.deadline_unix_ms,
                "外部贡献 replay/期限或来源无效"
            );
            sequence = item.sequence;
            results += usize::from(item.kind == ExternalContributionKind::Result);
            questions += usize::from(item.kind == ExternalContributionKind::Question);
        }
        ensure!(
            results <= 1
                && task.result_received == (results == 1)
                && questions <= 1
                && task.question.is_some() == (questions == 1),
            "外部结果/问题正交记录不完整"
        );
        if let Some(question) = &task.question {
            reference(&question.question_id)?;
            ensure!(
                question.deadline_unix_ms > task.prepared_at_ms
                    && question.deadline_unix_ms <= task.deadline_unix_ms,
                "问题截止无效"
            );
            if let Some(reply) = &question.reply {
                uuid_ref(&reply.reply_id)?;
                ensure!(
                    question.subject == ExternalQuestionSubject::Clarification
                        && reply.private_tag != [0; 32]
                        && reply.attempted_at_ms >= task.prepared_at_ms
                        && reply.attempted_at_ms < question.deadline_unix_ms,
                    "回答旁记录无原问题或另授权边界无效"
                );
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    include!("external_tasks_tests.rs");
}
