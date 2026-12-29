//! 连接 grant 的受信管理存储与执行时交集。不是登录/目录 ACL，也不提供执行入口。
//!
//! grant 精确绑定主体、项目、会话、根/当前执行、成员、登记及完整能力声明；没有
//! 空值通配或组首成员回退。来源 owner 每次重新检查，旧评估不能作为租约缓存。
//! 调用方须先认证管理者/实际执行主体，不能把请求正文反序列化后直接视为宿主身份。
//! grant 与状态账本分开保存；授权锁内的同步准入回调只供操作服务登记发送边界，
//! 不允许跨 await 持有锁。适配器真正发送/回调仍须消费撤销和取消（后续服务负责）。

#[cfg(all(test, unix))]
use super::capability::{
    CapabilityAdmission, CapabilityAdmissionRequest, CapabilityEvidenceClaim, CapabilitySnapshot,
    EvidenceOrigin, HostCapabilityAuthorization, HostCapabilityEvidence,
};
use super::capability::{CapabilityDescriptor, CapabilityEffect, CapabilityRole, DataDestination};
use super::identity::RegistrationBinding;
use super::operation_state::OperationAssociation;
#[cfg(all(test, unix))]
use super::operation_state::OperationIdentity;
use super::registration_store::ConnectionRegistrationStore;
#[cfg(all(test, unix))]
use crate::execution_context::{ContextSource, ExecutionContext, ExecutionKind};
use crate::fsdb::FsDb;
use anyhow::{ensure, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

const COLLECTION: &str = "connection_grants";
const DOCUMENT: &str = "state";
const MAX_GRANTS: usize = 4096;
const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_GRANT_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;

/// 这是实际执行者的类型，不是资源筛选值。组内动作必须有明确成员。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConnectionActorTarget {
    Single {
        #[serde(rename = "agentId")]
        agent_id: String,
    },
    GroupMember {
        #[serde(rename = "groupId")]
        group_id: String,
        #[serde(rename = "agentId")]
        agent_id: String,
    },
}
impl ConnectionActorTarget {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Single { agent_id } => reference(agent_id),
            Self::GroupMember { group_id, agent_id } => {
                reference(group_id)?;
                reference(agent_id)
            }
        }
    }
}

/// 由认证及执行服务填充的精确归属；None 成员只表示非成员操作。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectionOperationOwner {
    pub actor_ref: String,
    pub project_id: String,
    pub session_id: String,
    pub root_execution_id: String,
    pub execution_id: String,
    pub member_instance_id: Option<String>,
    pub evidence_session_id: String,
    pub target: ConnectionActorTarget,
}
impl ConnectionOperationOwner {
    pub(super) fn validate(&self) -> Result<()> {
        for value in [
            &self.actor_ref,
            &self.project_id,
            &self.session_id,
            &self.root_execution_id,
            &self.execution_id,
            &self.evidence_session_id,
        ]
        .into_iter()
        .chain(self.member_instance_id.iter())
        {
            reference(value)?;
        }
        self.target.validate()
    }

    pub fn matches(&self, association: &OperationAssociation) -> bool {
        self.actor_ref == association.actor_ref
            && self.project_id == association.project_id
            && self.session_id == association.session_id
            && self.root_execution_id == association.root_execution_id
            && self.execution_id == association.execution_id
            && self.member_instance_id == association.member_instance_id
            && self.evidence_session_id == association.evidence_session_id
    }

    #[cfg(all(test, unix))]
    fn check_context(&self, context: &ExecutionContext, tool: &str) -> Result<()> {
        self.validate()?;
        context.validate()?;
        ensure!(
            context.source == ContextSource::Current && context.kind != ExecutionKind::Legacy,
            "旧执行上下文不能获得连接授权"
        );
        ensure!(
            self.session_id == context.session_id
                && self.root_execution_id == context.root_execution_id
                && self.execution_id == context.execution_id
                && self.evidence_session_id == context.evidence_session_id
                && context.budget.root_execution_id == self.root_execution_id,
            "连接与当前执行上下文不匹配"
        );
        ensure!(
            !context.cancellation.explicitly_cancelled && context.authorization.allows(tool),
            "执行已取消或本地工具面未授权"
        );
        Ok(())
    }
}

/// 由实际来源/会话/项目权限 owner 实现。每次 issue、观察和准入都调用，缺省没有
/// 放行实现；必须验证当前成员归属及项目/会话访问，不能只测试管理员目录可见。
#[cfg(all(test, unix))]
pub(crate) trait ConnectionPermissionSource: Send + Sync {
    /// 历史观察的当前归属 ACL，与能否继续执行该能力分开。
    fn check_owner_access(
        &self,
        owner: &ConnectionOperationOwner,
        binding: &RegistrationBinding,
    ) -> Result<()>;
    fn check_current(
        &self,
        owner: &ConnectionOperationOwner,
        binding: &RegistrationBinding,
        capability: &CapabilityDescriptor,
    ) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectionGrantRequest {
    pub owner: ConnectionOperationOwner,
    pub binding: RegistrationBinding,
    pub capability: CapabilityDescriptor,
    pub allowed_effects: BTreeSet<CapabilityEffect>,
    pub allowed_destinations: BTreeSet<DataDestination>,
    pub outbound_policies: Vec<super::outbound::OutboundPolicy>,
    pub expires_at_ms: u64,
}
impl ConnectionGrantRequest {
    fn validate(&self, instance: &str) -> Result<()> {
        self.owner.validate()?;
        self.capability.validate()?;
        ensure!(
            self.binding.connection().instance_id() == instance,
            "grant 不能跨安装"
        );
        if let Some(project) = self.binding.source().scope().project_id() {
            ensure!(project == self.owner.project_id, "grant 来源项目不匹配");
        }
        ensure!(
            self.capability.role != CapabilityRole::Resource
                && !self.allowed_effects.is_empty()
                && !self.allowed_destinations.is_empty()
                && self
                    .allowed_destinations
                    .is_subset(&self.capability.data_destinations),
            "grant 能力、效果或目的地无效"
        );
        ensure!(
            (1..=16).contains(&self.outbound_policies.len()),
            "grant 需要有界出站白名单"
        );
        let mut destinations = BTreeSet::new();
        for policy in &self.outbound_policies {
            policy.validate()?;
            ensure!(
                self.allowed_destinations.contains(&policy.destination)
                    && destinations.insert(policy.destination.clone()),
                "grant 出站目的地重复或未获授权"
            );
        }
        ensure!(
            destinations == self.allowed_destinations,
            "grant 每个目的地均须独立出站白名单"
        );
        Ok(())
    }
}

/// 公开只读视图，无 Deserialize；不能导入恢复有效授权。撤销不可逆，重新授权须新 ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionGrant {
    id: String,
    revision: u64,
    request: ConnectionGrantRequest,
    issued_at_ms: u64,
    revoked_at_ms: Option<u64>,
}
impl ConnectionGrant {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn request(&self) -> &ConnectionGrantRequest {
        &self.request
    }
    pub fn active_at(&self, now_ms: u64) -> bool {
        self.revoked_at_ms.is_none()
            && self.issued_at_ms <= now_ms
            && now_ms < self.request.expires_at_ms
    }
    /// 非秘密快照引用，纳入 OperationAssociation/参数指纹，绝不是 bearer 凭据。
    pub fn authorization_revision(&self) -> String {
        format!("grant:{}:{}", self.id, self.revision)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredGrant {
    id: String,
    revision: u64,
    request: ConnectionGrantRequest,
    issued_at_ms: u64,
    revoked_at_ms: Option<u64>,
}
impl StoredGrant {
    fn view(&self) -> ConnectionGrant {
        ConnectionGrant {
            id: self.id.clone(),
            revision: self.revision,
            request: self.request.clone(),
            issued_at_ms: self.issued_at_ms,
            revoked_at_ms: self.revoked_at_ms,
        }
    }
    fn validate(&self, instance: &str) -> Result<()> {
        let id = uuid::Uuid::parse_str(&self.id)?;
        ensure!(!id.is_nil() && id.to_string() == self.id, "grant ID 无效");
        self.request.validate(instance)?;
        ensure!(
            self.issued_at_ms > 0
                && self.request.expires_at_ms > self.issued_at_ms
                && self.request.expires_at_ms - self.issued_at_ms <= MAX_GRANT_LIFETIME_MS,
            "grant 期限无效"
        );
        match self.revoked_at_ms {
            None => ensure!(self.revision == 1, "grant revision 无效"),
            Some(at) => ensure!(
                self.revision == 2 && at >= self.issued_at_ms,
                "grant 撤销记录无效"
            ),
        }
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GrantDocument {
    schema_version: u16,
    instance_id: String,
    grants: Vec<StoredGrant>,
}
struct GrantState {
    document: GrantDocument,
    unavailable: bool,
}
struct GrantInner {
    #[cfg(all(test, unix))]
    db: FsDb,
    state: Mutex<GrantState>,
    registrations: ConnectionRegistrationStore,
}
static OPEN_STORES: OnceLock<Mutex<HashMap<PathBuf, Weak<GrantInner>>>> = OnceLock::new();

#[derive(Clone)]
pub struct ConnectionGrantStore {
    inner: Arc<GrantInner>,
}
impl ConnectionGrantStore {
    #[cfg(all(test, unix))]
    pub(super) fn registrations(&self) -> &ConnectionRegistrationStore {
        &self.inner.registrations
    }
    /// 懒打开：不接 Core 启动探测，也不因浏览目录创建授权文档。
    pub fn open(data_root: impl AsRef<Path>) -> Result<Self> {
        let db = FsDb::open(data_root)?;
        let root = db.root().canonicalize()?;
        let registrations = ConnectionRegistrationStore::open(&root)?;
        let instance = registrations.instance_id();
        let mut stores = OPEN_STORES.get_or_init(Mutex::default).lock();
        stores.retain(|_, store| store.strong_count() > 0);
        if let Some(inner) = stores.get(&root).and_then(Weak::upgrade) {
            ensure!(
                !inner.state.lock().unavailable,
                "grant 存储不可用，须释放全部句柄后核验"
            );
            return Ok(Self { inner });
        }
        let path = root.join(COLLECTION).join(format!("{DOCUMENT}.json"));
        let document = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file() && metadata.len() <= MAX_DOCUMENT_BYTES as u64,
                    "grant 文档不是有界普通文件"
                );
                let mut bytes = Vec::new();
                std::fs::File::open(path)?
                    .take(MAX_DOCUMENT_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                ensure!(bytes.len() <= MAX_DOCUMENT_BYTES, "grant 文档超限");
                serde_json::from_slice::<GrantDocument>(&bytes)
                    .context("grant 存储损坏，不得按空集合重建")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ensure!(
                    !root.join(COLLECTION).try_exists()?,
                    "grant 文档缺失，拒绝丢失撤销历史"
                );
                let document = GrantDocument {
                    schema_version: 1,
                    instance_id: instance.into(),
                    grants: Vec::new(),
                };
                db.put_durable(COLLECTION, DOCUMENT, &document)?;
                document
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(
            document.schema_version == 1
                && document.instance_id == instance
                && document.grants.len() <= MAX_GRANTS,
            "grant 版本、安装或数量无效"
        );
        let mut ids = HashSet::new();
        for grant in &document.grants {
            grant.validate(instance)?;
            ensure!(ids.insert(&grant.id), "grant ID 重复");
        }
        let inner = Arc::new(GrantInner {
            #[cfg(all(test, unix))]
            db: FsDb::open(&root)?,
            registrations,
            state: Mutex::new(GrantState {
                document,
                unavailable: false,
            }),
        });
        stores.insert(root, Arc::downgrade(&inner));
        Ok(Self { inner })
    }

    /// 仅供已认证管理服务使用；wire 不能选择权限检查器。当前没有 HTTP/工具入口。
    #[cfg(all(test, unix))]
    pub(crate) fn issue(
        &self,
        request: ConnectionGrantRequest,
        permissions: &dyn ConnectionPermissionSource,
        now_ms: u64,
    ) -> Result<ConnectionGrant> {
        request.validate(self.inner.registrations.instance_id())?;
        ensure!(
            now_ms > 0
                && request.expires_at_ms > now_ms
                && request.expires_at_ms - now_ms <= MAX_GRANT_LIFETIME_MS,
            "grant 期限须有界且未过期"
        );
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "grant 存储不可用");
        self.inner
            .registrations
            .validate_binding(&request.binding)?;
        permissions.check_owner_access(&request.owner, &request.binding)?;
        permissions.check_current(&request.owner, &request.binding, &request.capability)?;
        ensure!(
            state.document.grants.len() < MAX_GRANTS,
            "grant 容量已满，不删除撤销历史"
        );
        let grant = StoredGrant {
            id: uuid::Uuid::new_v4().to_string(),
            revision: 1,
            request,
            issued_at_ms: now_ms,
            revoked_at_ms: None,
        };
        let view = grant.view();
        let mut next = state.document.clone();
        next.grants.push(grant);
        self.commit(&mut state, next)?;
        Ok(view)
    }

    /// 撤销/读取仍按原精确 owner 鉴权；不能把知道 grant ID 当成权限。
    #[cfg(all(test, unix))]
    pub(crate) fn revoke(
        &self,
        id: &str,
        expected_revision: u64,
        owner: &ConnectionOperationOwner,
        now_ms: u64,
    ) -> Result<ConnectionGrant> {
        owner.validate()?;
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "grant 存储不可用");
        let index = state
            .document
            .grants
            .iter()
            .position(|grant| grant.id == id && grant.request.owner == *owner)
            .context("grant 不存在或不可访问")?;
        let old = &state.document.grants[index];
        ensure!(expected_revision == old.revision, "grant revision 冲突");
        let view = if old.revoked_at_ms.is_some() {
            old.view()
        } else {
            ensure!(now_ms >= old.issued_at_ms, "grant 撤销时钟无效");
            let mut next = state.document.clone();
            next.grants[index].revision = 2;
            next.grants[index].revoked_at_ms = Some(now_ms);
            let view = next.grants[index].view();
            self.commit(&mut state, next)?;
            view
        };
        drop(state);
        // 授权先耐久撤销，再关闭已有操作并通知本地监督器。两文档不是事务；
        // 失败须明确报告，绝不继续按旧内存授权发送。重复撤销会重试停止收口。
        let stopped =
            super::operation_ledger::ConnectionOperationLedger::open_existing(self.inner.db.root())
                .and_then(|ledger| ledger.map_or(Ok(0), |ledger| ledger.close_for_grant(&view)));
        if stopped.is_err() {
            // 撤销已落盘但停止传播失败也必须唤醒原本地等待；不能依赖账本打开成功
            // 才通知。这里只中断通知，不把未知的耐久停止、回收或远端效果写成已确认。
            super::operation_ledger::ConnectionOperationLedger::interrupt_live(
                self.inner.db.root(),
            );
        }
        stopped.context("grant 已撤销，但连接操作停止尚未确认")?;
        Ok(view)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn observe(
        &self,
        id: &str,
        owner: &ConnectionOperationOwner,
        permissions: &dyn ConnectionPermissionSource,
    ) -> Result<ConnectionGrant> {
        owner.validate()?;
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "grant 存储不可用");
        let grant = state
            .document
            .grants
            .iter()
            .find(|grant| grant.id == id && grant.request.owner == *owner)
            .context("grant 不存在或不可访问")?;
        permissions.check_owner_access(owner, &grant.request.binding)?;
        Ok(grant.view())
    }

    /// 仅校验用户裁决可记录到原 grant，绝不返回执行票据。来源 owner/根预算/取消
    /// 的完整重检仍由实际发送准入执行，撤权与批准并发也不能借裁决绕过准入。
    pub(crate) fn check_approval_current(
        &self,
        action: &super::approval::ConnectionApprovalAction,
        now_ms: u64,
    ) -> Result<()> {
        action.validate()?;
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "grant 存储不可用");
        let grant = state
            .document
            .grants
            .iter()
            .find(|grant| {
                grant.request.owner == action.owner
                    && grant.view().authorization_revision()
                        == action.association.authorization_revision
            })
            .context("连接审批的原 grant 不存在或已撤销")?;
        ensure!(
            grant.view().active_at(now_ms)
                && now_ms < action.deadline_unix_ms
                && action.association.binding == grant.request.binding
                && action.association.capability_id == grant.request.capability.id
                && action.association.capability_revision == grant.request.capability.revision,
            "连接审批的原目标、版本或期限已失效"
        );
        self.inner
            .registrations
            .validate_binding(&grant.request.binding)?;
        Ok(())
    }

    /// 不返回可缓存 bearer 票据。同步回调处于 grant 锁内，与撤销严格排序；
    /// 回调只能登记本次准入，不能绕过后续审批、出站材料、真实预算与设备确认。
    #[cfg(all(test, unix))]
    pub(crate) fn with_admission<'a, T>(
        &self,
        request: &ConnectionGrantAdmission<'a>,
        permissions: &dyn ConnectionPermissionSource,
        admitted: impl FnOnce(CapabilityAdmission<'a>, u64) -> Result<T>,
    ) -> Result<T> {
        self.with_admission_credential(request, permissions, None, admitted)
    }

    /// 外层 None 用于非传输检查；Some(None) 精确要求无凭据，不能跳过轮换检查。
    #[cfg(all(test, unix))]
    pub(super) fn with_admission_credential<'a, T>(
        &self,
        request: &ConnectionGrantAdmission<'a>,
        permissions: &dyn ConnectionPermissionSource,
        credential: Option<Option<&super::registration_store::CredentialReference>>,
        admitted: impl FnOnce(CapabilityAdmission<'a>, u64) -> Result<T>,
    ) -> Result<T> {
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "grant 存储不可用");
        let grant = state
            .document
            .grants
            .iter()
            .find(|grant| grant.id == request.grant_id && grant.request.owner == *request.owner)
            .context("grant 不存在或不可访问")?;
        let view = grant.view();
        ensure!(view.active_at(request.now_ms), "grant 已失效或撤销");
        ensure!(
            request.owner.matches(request.association)
                && request.association.authorization_revision == view.authorization_revision()
                && request.association.binding == grant.request.binding
                && request.association.capability_id == grant.request.capability.id
                && request.association.capability_revision == grant.request.capability.revision,
            "操作与 grant 快照不匹配"
        );
        OperationIdentity::new(request.association.clone())?;
        request
            .owner
            .check_context(request.context, request.tool_name)?;
        self.inner
            .registrations
            .validate_binding(&grant.request.binding)?;
        ensure!(
            request.snapshot.matches_binding(&grant.request.binding)?
                && request.snapshot.descriptor() == &grant.request.capability,
            "能力或登记已变化，须重新授权"
        );
        permissions.check_owner_access(request.owner, &grant.request.binding)?;
        permissions.check_current(
            request.owner,
            &grant.request.binding,
            request.snapshot.descriptor(),
        )?;
        ensure!(
            grant
                .request
                .allowed_destinations
                .contains(request.capability.destination),
            "grant 未授权数据目的地"
        );
        let evidence = HostCapabilityEvidence::new(
            request.snapshot.evidence_scope(),
            view.authorization_revision(),
            EvidenceOrigin::HostInspection,
            CapabilityEvidenceClaim::Authorization,
            request.now_ms,
            request
                .now_ms
                .saturating_add(1000)
                .min(grant.request.expires_at_ms),
        )?;
        let authorization = HostCapabilityAuthorization::evaluated(
            request.capability.caller_scope.into(),
            true,
            evidence,
        )?;
        let admission =
            request
                .snapshot
                .check_admission(request.capability, &authorization, request.now_ms)?;
        ensure!(
            admission
                .effective_effects()
                .is_subset(&grant.request.allowed_effects),
            "grant 未覆盖实际效果"
        );
        if admission
            .effective_effects()
            .iter()
            .any(|effect| *effect != CapabilityEffect::Read)
        {
            ensure!(
                request.context.authorization.allow_external_writes,
                "根执行未授权外部副作用"
            );
        }
        // 最后一次登记检查和发送账本 CAS 共用来源锁。禁用/换凭据不能在检查后
        // 抢先生效却仍让该段作为新准入；锁顺序固定 grant -> registration -> ledger。
        match credential {
            Some(expected) => self.inner.registrations.with_current_credential(
                &grant.request.binding,
                expected,
                || admitted(admission, grant.request.expires_at_ms),
            ),
            None => self.inner.registrations.with_registry(|registry| {
                registry.validate_binding(&grant.request.binding)?;
                admitted(admission, grant.request.expires_at_ms)
            }),
        }
    }

    #[cfg(all(test, unix))]
    fn commit(&self, state: &mut GrantState, document: GrantDocument) -> Result<()> {
        ensure!(
            serde_json::to_vec(&document)?.len() <= MAX_DOCUMENT_BYTES,
            "grant 文档达到字节上限"
        );
        if self
            .inner
            .db
            .put_durable(COLLECTION, DOCUMENT, &document)
            .is_err()
        {
            state.unavailable = true;
            // 撤销是否落盘不确定时，除拒绝所有新准入，还须通知已活动的本地监督器。
            // 这里只中断内存等待；不虚构耐久停止事实，也不释放远端并发或费用。
            super::operation_ledger::ConnectionOperationLedger::interrupt_live(
                self.inner.db.root(),
            );
            anyhow::bail!("grant 提交结果不确定，关闭授权准入并须重开核验");
        }
        state.document = document;
        Ok(())
    }
}

/// 调用方均为受信操作服务；不能由模型/回调自报 owner、context 或来源权限。
#[cfg(all(test, unix))]
pub(crate) struct ConnectionGrantAdmission<'a> {
    pub grant_id: &'a str,
    pub owner: &'a ConnectionOperationOwner,
    pub association: &'a OperationAssociation,
    pub context: &'a ExecutionContext,
    pub tool_name: &'a str,
    pub snapshot: &'a CapabilitySnapshot,
    pub capability: &'a CapabilityAdmissionRequest<'a>,
    pub now_ms: u64,
}

/// 当前一次同步准入的单调窗口，不是可缓存授权或整个异步任务的新业务截止。
/// 起点在等待 grant/登记/账本锁之前取得；旧墙钟上下文不能忽略这段耗时。
#[derive(Clone)]
#[cfg(all(test, unix))]
pub(super) struct ConnectionAdmissionWindow {
    checked_at: tokio::time::Instant,
    now_ms: u64,
    deadline: tokio::time::Instant,
}
#[cfg(all(test, unix))]
impl ConnectionAdmissionWindow {
    pub fn new(
        request: &ConnectionGrantAdmission<'_>,
        grant_expires_at_ms: u64,
        checked_at: tokio::time::Instant,
    ) -> Result<Self> {
        let expires_at_ms = grant_expires_at_ms.min(
            request
                .snapshot
                .admission_expires_at_ms(request.capability, request.now_ms)?,
        );
        ensure!(
            request.now_ms > 0 && request.now_ms < expires_at_ms,
            "当前准入窗口已失效"
        );
        let deadline = checked_at
            .checked_add(std::time::Duration::from_millis(
                expires_at_ms - request.now_ms,
            ))
            .context("当前准入单调期限溢出")?;
        let window = Self {
            checked_at,
            now_ms: request.now_ms,
            deadline,
        };
        window.check()?;
        Ok(window)
    }
    pub fn tighten(&mut self, deadline: tokio::time::Instant) {
        self.deadline = self.deadline.min(deadline);
    }
    pub fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }
    pub fn tighten_unix_ms(&mut self, expires_at_ms: u64) -> Result<()> {
        ensure!(expires_at_ms > self.now_ms, "当前独立保证窗口已失效");
        let deadline = self
            .checked_at
            .checked_add(std::time::Duration::from_millis(
                expires_at_ms - self.now_ms,
            ))
            .context("独立保证单调期限溢出")?;
        self.tighten(deadline);
        self.check()
    }
    pub fn check(&self) -> Result<()> {
        ensure!(
            tokio::time::Instant::now() < self.deadline,
            "等待、校验或提交已超过当前准入窗口"
        );
        Ok(())
    }
    pub fn now_ms(&self) -> Result<u64> {
        self.check()?;
        let elapsed_ms =
            u64::try_from(self.checked_at.elapsed().as_millis()).context("准入耗时溢出")?;
        self.now_ms
            .checked_add(elapsed_ms)
            .context("准入墙钟下界溢出")
    }
}

fn reference(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)),
        "需要非空有界身份引用"
    );
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    mod document_results {
        include!("reference_documents_integration_tests.rs");
    }
    mod execution_admission {
        include!("operation_admission_tests.rs");
    }
    mod configuration_control {
        include!("operation_control_tests.rs");
    }
    mod recovery_transport {
        include!("recovery_transport_tests.rs");
    }
    mod boundary_contracts {
        include!("operation_boundary_tests.rs");
    }
    use super::super::operation_resources::{
        ConnectionResourceReservation, ConnectionResourceView, ConnectionRootBudgetSource,
        ConnectionRootResourcePolicy,
    };
    use crate::connections::capability::{
        CapabilityAvailability, CapabilityLimits, CapabilitySupport, PayloadSchema,
        CAPABILITY_CONTRACT_VERSION,
    };
    use crate::connections::identity::{
        ConnectionKind, SourceKind, SourceLifecycle, SourceRef, SourceScope,
    };
    use crate::execution_context::WorkspaceBoundary;
    use crate::types::ToolScope;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const NOW: u64 = 1_000;
    #[derive(Default)]
    struct RootBudget {
        calls: AtomicUsize,
        stopped: AtomicBool,
    }
    impl ConnectionRootBudgetSource for RootBudget {
        fn check_current(&self, context: &ExecutionContext) -> Result<()> {
            self.check_dispatched(context)?;
            ensure!(context.budget.can_consume(1), "fixture: 新活动预算已耗尽");
            Ok(())
        }
        fn check_dispatched(&self, context: &ExecutionContext) -> Result<()> {
            ensure!(
                !context.cancellation.explicitly_cancelled && !self.stopped.load(Ordering::SeqCst),
                "fixture: 根执行停止"
            );
            Ok(())
        }
        fn consume(&self, context: &ExecutionContext) -> Result<()> {
            self.check_current(context)?;
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn account_cleanup(&self, _: &ExecutionContext) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn 当前准入窗口计入等待锁的耗时且不延长原业务期限() {
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let checked_at = tokio::time::Instant::now();
        tokio::time::advance(std::time::Duration::from_millis(25)).await;
        let window = fixture.use_admission(&grant, &association, |request| {
            // 模拟在 grant/登记锁或来源权限 owner 内等待期间，短期 grant 已经过期。
            ConnectionAdmissionWindow::new(request, NOW + 20, checked_at)
        });
        assert!(window.is_err());
        let checked_at = tokio::time::Instant::now();
        let mut window = fixture.use_admission(&grant, &association, |request| {
            ConnectionAdmissionWindow::new(request, NOW + 100, checked_at).unwrap()
        });
        let original_deadline = checked_at + std::time::Duration::from_millis(40);
        window.tighten(original_deadline);
        window.tighten(checked_at + std::time::Duration::from_millis(90));
        assert_eq!(window.deadline(), original_deadline);
        tokio::time::advance(std::time::Duration::from_millis(39)).await;
        assert_eq!(window.now_ms().unwrap(), NOW + 39);
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        assert!(window.check().is_err());
        assert_eq!(
            fixture.root_budget.calls.load(Ordering::SeqCst),
            0,
            "窗口检查不消费新一步额度"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn 宿主证据与可选同步保证到期会收紧本次准入窗口() {
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let checked_at = tokio::time::Instant::now();
        let mut window = fixture.use_admission(&grant, &association, |request| {
            ConnectionAdmissionWindow::new(request, NOW + 20_000, checked_at).unwrap()
        });
        assert_eq!(
            window.deadline(),
            checked_at + std::time::Duration::from_millis(10_000),
            "宿主证据先于较长grant到期"
        );
        window.tighten_unix_ms(NOW + 5).unwrap();
        tokio::time::advance(std::time::Duration::from_millis(5)).await;
        assert!(window.now_ms().is_err());
        assert!(window.tighten_unix_ms(NOW + 100).is_err());
        assert_eq!(
            window.deadline(),
            checked_at + std::time::Duration::from_millis(5)
        );
    }
    struct Permissions {
        allowed: AtomicBool,
        calls: AtomicUsize,
    }
    impl ConnectionPermissionSource for Permissions {
        fn check_owner_access(
            &self,
            _: &ConnectionOperationOwner,
            _: &RegistrationBinding,
        ) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            ensure!(
                self.allowed.load(Ordering::SeqCst),
                "fixture: 当前归属访问被拒绝"
            );
            Ok(())
        }
        fn check_current(
            &self,
            _owner: &ConnectionOperationOwner,
            _binding: &RegistrationBinding,
            _capability: &CapabilityDescriptor,
        ) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            ensure!(
                self.allowed.load(Ordering::SeqCst),
                "fixture: 来源或会话权限已撤销"
            );
            Ok(())
        }
    }
    /// 仅授权/账本单元夹具使用的显式替身；真实注册表/开关接线另有集成否定矩阵。
    struct FixtureAdmission {
        enabled: AtomicBool,
    }
    impl super::super::operation_admission::ConnectionAdmissionAuthority for FixtureAdmission {
        fn with_current(
            &self,
            request: &ConnectionGrantAdmission<'_>,
            _: super::super::adapter_registry::AdapterAction,
            grant_expires_at_ms: u64,
            checked_at: tokio::time::Instant,
            admitted: &mut dyn FnMut(tokio::time::Instant) -> Result<()>,
        ) -> Result<()> {
            ensure!(
                self.enabled.load(Ordering::SeqCst),
                "fixture: 连接执行准入关闭"
            );
            admitted(
                ConnectionAdmissionWindow::new(request, grant_expires_at_ms, checked_at)?
                    .deadline(),
            )
        }
    }
    struct Fixture {
        _cleanup: Cleanup,
        root: PathBuf,
        store: ConnectionGrantStore,
        registrations: ConnectionRegistrationStore,
        context: ExecutionContext,
        request: ConnectionGrantRequest,
        snapshot: CapabilitySnapshot,
        permissions: Permissions,
        root_budget: RootBudget,
        audit: crate::store::Store,
        admission: FixtureAdmission,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::var_os("EXM_TEST_TMPDIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp/opencode"))
                .join(format!("connection-grants-{}", uuid::Uuid::new_v4()));
            let registrations = ConnectionRegistrationStore::open(&root).unwrap();
            let source = SourceRef::new(
                SourceKind::Software,
                "documents",
                SourceScope::new(
                    registrations.instance_id(),
                    "owner",
                    "account-a",
                    Some("project-a".into()),
                )
                .unwrap(),
                None,
                SourceLifecycle::known("source-generation-a").unwrap(),
                "source-revision-a",
            )
            .unwrap();
            let connection = registrations
                .register(ConnectionKind::Software, source, "同名软件")
                .unwrap();
            registrations.set_enabled(&connection, true).unwrap();
            let binding = registrations.binding_for(&connection).unwrap();
            let context = ExecutionContext::root(
                format!("session-{}", uuid::Uuid::new_v4()),
                WorkspaceBoundary::default(),
                ToolScope::Tools,
                ["connection_invoke"],
                false,
                true,
                Some(64),
            )
            .unwrap();
            let owner = ConnectionOperationOwner {
                actor_ref: "authenticated-actor".into(),
                project_id: "project-a".into(),
                session_id: context.session_id.clone(),
                root_execution_id: context.root_execution_id.clone(),
                execution_id: context.execution_id.clone(),
                member_instance_id: None,
                evidence_session_id: context.evidence_session_id.clone(),
                target: ConnectionActorTarget::Single {
                    agent_id: "agent-a".into(),
                },
            };
            let descriptor = CapabilityDescriptor {
                version: CAPABILITY_CONTRACT_VERSION,
                id: "documents.read".into(),
                revision: 1,
                role: CapabilityRole::ToolProvider,
                input_schema: PayloadSchema::String { max_bytes: 64 },
                output_schema: PayloadSchema::String { max_bytes: 64 },
                effects: BTreeSet::from([CapabilityEffect::Read]),
                data_destinations: BTreeSet::from([DataDestination::Remote {
                    endpoint_ref: "endpoint-a".into(),
                    account_ref: "account-a".into(),
                }]),
                limits: CapabilityLimits::default(),
                support: CapabilitySupport::default(),
            };
            let mut snapshot =
                CapabilitySnapshot::from_binding(&binding, descriptor.clone()).unwrap();
            snapshot.set_availability(CapabilityAvailability::Available);
            for (claim, reference) in [
                (CapabilityEvidenceClaim::Detection, "detection"),
                (CapabilityEvidenceClaim::Contract, "contract"),
                (CapabilityEvidenceClaim::Effects, "effects"),
            ] {
                let evidence = HostCapabilityEvidence::new(
                    snapshot.evidence_scope(),
                    reference.into(),
                    EvidenceOrigin::IsolatedFixture,
                    claim,
                    NOW,
                    NOW + 10_000,
                )
                .unwrap();
                match claim {
                    CapabilityEvidenceClaim::Detection => {
                        snapshot.record_detection(evidence, NOW).unwrap()
                    }
                    CapabilityEvidenceClaim::Contract => {
                        snapshot.record_verification(evidence, NOW).unwrap()
                    }
                    _ => snapshot
                        .record_effect_verification(
                            BTreeSet::from([CapabilityEffect::Read]),
                            evidence,
                            NOW,
                        )
                        .unwrap(),
                }
            }
            let request = ConnectionGrantRequest {
                owner,
                binding,
                capability: descriptor,
                allowed_effects: BTreeSet::from([CapabilityEffect::Read]),
                allowed_destinations: snapshot.descriptor().data_destinations.clone(),
                outbound_policies: vec![super::super::outbound::OutboundPolicy {
                    destination: snapshot
                        .descriptor()
                        .data_destinations
                        .first()
                        .unwrap()
                        .clone(),
                    purpose_ref: "read-document".into(),
                    argument_fields: BTreeSet::from(["$".into()]),
                    materials: Default::default(),
                    max_payload_bytes: 1024,
                }],
                expires_at_ms: NOW + 10_000,
            };
            let store = ConnectionGrantStore::open(&root).unwrap();
            let audit = crate::store::Store::open(&root).unwrap();
            Self {
                _cleanup: Cleanup(root.clone()),
                root,
                store,
                registrations,
                context,
                request,
                snapshot,
                audit,
                admission: FixtureAdmission {
                    enabled: AtomicBool::new(true),
                },
                root_budget: RootBudget::default(),
                permissions: Permissions {
                    allowed: AtomicBool::new(true),
                    calls: AtomicUsize::new(0),
                },
            }
        }
        fn grant(&self) -> ConnectionGrant {
            self.store
                .issue(self.request.clone(), &self.permissions, NOW)
                .unwrap()
        }
        fn set_effects(&mut self, effects: BTreeSet<CapabilityEffect>) {
            self.request.capability.effects = effects.clone();
            self.request.allowed_effects = effects.clone();
            let mut snapshot = CapabilitySnapshot::from_binding(
                &self.request.binding,
                self.request.capability.clone(),
            )
            .unwrap();
            snapshot.set_availability(CapabilityAvailability::Available);
            for (claim, reference) in [
                (CapabilityEvidenceClaim::Detection, "detection"),
                (CapabilityEvidenceClaim::Contract, "contract"),
                (CapabilityEvidenceClaim::Effects, "effects"),
            ] {
                let evidence = HostCapabilityEvidence::new(
                    snapshot.evidence_scope(),
                    reference.into(),
                    EvidenceOrigin::IsolatedFixture,
                    claim,
                    NOW,
                    NOW + 10_000,
                )
                .unwrap();
                match claim {
                    CapabilityEvidenceClaim::Detection => {
                        snapshot.record_detection(evidence, NOW).unwrap()
                    }
                    CapabilityEvidenceClaim::Contract => {
                        snapshot.record_verification(evidence, NOW).unwrap()
                    }
                    _ => snapshot
                        .record_effect_verification(effects.clone(), evidence, NOW)
                        .unwrap(),
                }
            }
            self.snapshot = snapshot;
        }
        fn verify_guarantee(&mut self, guarantee: super::super::capability::CapabilityGuarantee) {
            let evidence = HostCapabilityEvidence::new(
                self.snapshot.evidence_scope(),
                "guarantee-fixture".into(),
                EvidenceOrigin::IsolatedFixture,
                CapabilityEvidenceClaim::Guarantee(guarantee),
                NOW,
                NOW + 10_000,
            )
            .unwrap();
            self.snapshot
                .record_guarantee(guarantee, evidence, NOW)
                .unwrap();
        }
        fn callback_task(&mut self) {
            self.request.capability.support.task_lifecycle = true;
            self.set_effects(BTreeSet::from([CapabilityEffect::Read]));
            self.verify_guarantee(super::super::capability::CapabilityGuarantee::TaskLifecycle);
        }
        fn start_task(
            &self,
            ledger: &super::super::operation_ledger::ConnectionOperationLedger,
            grant: &ConnectionGrant,
            association: &OperationAssociation,
        ) -> super::super::operation_state::ConnectionOperation {
            use super::super::operation_ledger::OperationIntent;
            use super::super::operation_state::{ExecutionState, HostChange, RemoteCorrelation};
            let payload = self.payload(grant);
            let operation = ledger
                .prepare_outbound(
                    association.clone(),
                    &payload,
                    None,
                    OperationIntent {
                        deadline_unix_ms: NOW + 500,
                        budget_reservation_ref: format!("reservation:{}", association.request_id),
                    },
                )
                .unwrap()
                .operation;
            let queued = ledger
                .record_host(
                    operation.identity().operation_id(),
                    operation.revision(),
                    HostChange::transition(ExecutionState::Queued),
                )
                .unwrap();
            let sent = self
                .dispatch(grant, association, ledger, &queued, &payload)
                .unwrap();
            let remote = RemoteCorrelation::new(
                sent.identity(),
                "remote-instance-a".into(),
                "remote-task-a".into(),
                None,
            )
            .unwrap();
            ledger
                .record_host(
                    sent.identity().operation_id(),
                    sent.revision(),
                    HostChange::bind(remote),
                )
                .unwrap()
        }
        fn payload(&self, grant: &ConnectionGrant) -> super::super::outbound::OutboundPayload {
            use super::super::outbound::*;
            struct NoMaterials;
            impl OutboundMaterialSource for NoMaterials {
                fn resolve(
                    &self,
                    _: &ConnectionOperationOwner,
                    _: &OutboundMaterialAllowance,
                ) -> Result<ResolvedOutboundMaterial> {
                    anyhow::bail!("fixture: 不允许读取材料")
                }
            }
            let policy = &grant.request().outbound_policies[0];
            prepare_outbound(
                grant,
                &self.request.owner,
                &policy.destination,
                &policy.purpose_ref,
                &std::collections::BTreeMap::from([(
                    "$".into(),
                    OutboundField::Argument(json!("doc-a")),
                )]),
                &NoMaterials,
                NOW,
            )
            .unwrap()
        }
        fn dispatch(
            &self,
            grant: &ConnectionGrant,
            association: &OperationAssociation,
            ledger: &super::super::operation_ledger::ConnectionOperationLedger,
            operation: &super::super::operation_state::ConnectionOperation,
            payload: &super::super::outbound::OutboundPayload,
        ) -> Result<super::super::operation_state::ConnectionOperation> {
            let input = json!("doc-a");
            let guarantees = BTreeSet::new();
            let capability = CapabilityAdmissionRequest {
                caller_scope: "fixture-caller",
                role: CapabilityRole::ToolProvider,
                destination: self.request.allowed_destinations.first().unwrap(),
                input: &input,
                limits: self.request.capability.limits,
                required_guarantees: &guarantees,
            };
            let admission = ConnectionGrantAdmission {
                grant_id: grant.id(),
                owner: &self.request.owner,
                association,
                context: &self.context,
                tool_name: "connection_invoke",
                snapshot: &self.snapshot,
                capability: &capability,
                now_ms: NOW,
            };
            self.reserve(ledger, operation, &admission)?;
            ledger.begin_dispatch_authorized(
                operation.identity().operation_id(),
                operation.revision(),
                &admission,
                payload,
                None,
                &self.services(),
            )
        }
        fn services(&self) -> super::super::operation_ledger::ConnectionOperationServices<'_> {
            self.services_with(&self.admission)
        }
        fn services_with<'a>(
            &'a self,
            admission: &'a dyn super::super::operation_admission::ConnectionAdmissionAuthority,
        ) -> super::super::operation_ledger::ConnectionOperationServices<'a> {
            super::super::operation_ledger::ConnectionOperationServices {
                grants: &self.store,
                permissions: &self.permissions,
                root_budget: &self.root_budget,
                audit: &self.audit,
                admission,
            }
        }
        fn prepare_http(
            &self,
            grant: &ConnectionGrant,
            association: &OperationAssociation,
            address: std::net::SocketAddr,
        ) -> (
            super::super::operation_ledger::ConnectionOperationLedger,
            super::super::operation_state::ConnectionOperation,
            super::super::operation_transport::ConnectionHttpDispatch,
        ) {
            self.prepare_http_using(grant, association, address, &self.admission)
        }
        fn prepare_http_using(
            &self,
            grant: &ConnectionGrant,
            association: &OperationAssociation,
            address: std::net::SocketAddr,
            authority: &dyn super::super::operation_admission::ConnectionAdmissionAuthority,
        ) -> (
            super::super::operation_ledger::ConnectionOperationLedger,
            super::super::operation_state::ConnectionOperation,
            super::super::operation_transport::ConnectionHttpDispatch,
        ) {
            let (ledger, queued, dispatch) =
                self.try_prepare_http_using(grant, association, address, authority);
            (ledger, queued, dispatch.unwrap())
        }
        fn try_prepare_http_using(
            &self,
            grant: &ConnectionGrant,
            association: &OperationAssociation,
            address: std::net::SocketAddr,
            authority: &dyn super::super::operation_admission::ConnectionAdmissionAuthority,
        ) -> (
            super::super::operation_ledger::ConnectionOperationLedger,
            super::super::operation_state::ConnectionOperation,
            Result<super::super::operation_transport::ConnectionHttpDispatch>,
        ) {
            use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
            use super::super::operation_state::{ExecutionState, HostChange};
            use super::super::outbound::{ApprovedHttpEndpoint, HttpEndpointTransport};
            let ledger = ConnectionOperationLedger::open(&self.root).unwrap();
            let payload = self.payload(grant);
            let operation = ledger
                .prepare_outbound(
                    association.clone(),
                    &payload,
                    None,
                    OperationIntent {
                        deadline_unix_ms: NOW + 5000,
                        budget_reservation_ref: "http-reservation".into(),
                    },
                )
                .unwrap()
                .operation;
            let queued = if self
                .request
                .allowed_effects
                .iter()
                .any(|effect| *effect != CapabilityEffect::Read)
            {
                let action = ledger
                    .prepare_approval(
                        operation.identity().operation_id(),
                        operation.revision(),
                        &self.request.owner,
                    )
                    .unwrap();
                ledger.record_approval_decision(&action, true, NOW).unwrap();
                ledger
                    .get(operation.identity().operation_id())
                    .unwrap()
                    .unwrap()
            } else {
                ledger
                    .record_host(
                        operation.identity().operation_id(),
                        operation.revision(),
                        HostChange::transition(ExecutionState::Queued),
                    )
                    .unwrap()
            };
            let endpoint = ApprovedHttpEndpoint::new(
                association.binding.clone(),
                self.request.allowed_destinations.first().unwrap().clone(),
                &format!("http://{address}/"),
                vec![address],
                HttpEndpointTransport::LoopbackReference,
                NOW + 5000,
                NOW,
            )
            .unwrap();
            let dispatch = self.use_admission(grant, association, |request| {
                let policy = ConnectionRootResourcePolicy::from_config(
                    &crate::config::ConnectionFabricConfig::default(),
                    4,
                    NOW + 5000,
                    None,
                    NOW,
                )
                .unwrap();
                ledger
                    .reserve_resources(
                        queued.identity().operation_id(),
                        queued.revision(),
                        request,
                        &ConnectionResourceReservation {
                            policy: &policy,
                            max_response_bytes: 128,
                            max_concurrency: self.request.capability.limits.max_concurrency.min(2),
                            cost_upper_bound: None,
                            require_hard_cost_limit: false,
                            enforced_cost: None,
                        },
                        &self.root_budget,
                    )
                    .unwrap();
                super::super::operation_transport::ConnectionHttpDispatch::prepare(
                    &ledger,
                    (queued.identity().operation_id(), queued.revision()),
                    request,
                    &payload,
                    &endpoint,
                    None,
                    &self.services_with(authority),
                )
            });
            (ledger, queued, dispatch)
        }
        async fn run_http(
            &self,
            grant: &ConnectionGrant,
            association: &OperationAssociation,
            dispatch: super::super::operation_transport::ConnectionHttpDispatch,
        ) -> std::result::Result<
            super::super::operation_transport::ConnectionHttpResponse,
            super::super::operation_transport::ConnectionHttpFailure,
        > {
            self.run_http_at(grant, association, dispatch, NOW).await
        }
        async fn run_http_at(
            &self,
            grant: &ConnectionGrant,
            association: &OperationAssociation,
            dispatch: super::super::operation_transport::ConnectionHttpDispatch,
            now_ms: u64,
        ) -> std::result::Result<
            super::super::operation_transport::ConnectionHttpResponse,
            super::super::operation_transport::ConnectionHttpFailure,
        > {
            self.run_http_using(grant, association, dispatch, now_ms, &self.admission)
                .await
        }
        async fn run_http_using(
            &self,
            grant: &ConnectionGrant,
            association: &OperationAssociation,
            dispatch: super::super::operation_transport::ConnectionHttpDispatch,
            now_ms: u64,
            authority: &dyn super::super::operation_admission::ConnectionAdmissionAuthority,
        ) -> std::result::Result<
            super::super::operation_transport::ConnectionHttpResponse,
            super::super::operation_transport::ConnectionHttpFailure,
        > {
            let input = json!("doc-a");
            let guarantees = BTreeSet::new();
            let capability = CapabilityAdmissionRequest {
                caller_scope: "fixture-caller",
                role: CapabilityRole::ToolProvider,
                destination: self.request.allowed_destinations.first().unwrap(),
                input: &input,
                limits: self.request.capability.limits,
                required_guarantees: &guarantees,
            };
            let admission = ConnectionGrantAdmission {
                grant_id: grant.id(),
                owner: &self.request.owner,
                association,
                context: &self.context,
                tool_name: "connection_invoke",
                snapshot: &self.snapshot,
                capability: &capability,
                now_ms,
            };
            dispatch
                .run(&admission, &self.services_with(authority))
                .await
        }
        fn reserve(
            &self,
            ledger: &super::super::operation_ledger::ConnectionOperationLedger,
            operation: &super::super::operation_state::ConnectionOperation,
            admission: &ConnectionGrantAdmission<'_>,
        ) -> Result<ConnectionResourceView> {
            let policy = ConnectionRootResourcePolicy::from_config(
                &crate::config::ConnectionFabricConfig::default(),
                4,
                NOW + 500,
                None,
                NOW,
            )?;
            let reservation = ConnectionResourceReservation {
                policy: &policy,
                max_response_bytes: self.request.capability.limits.max_output_bytes,
                max_concurrency: self.request.capability.limits.max_concurrency,
                cost_upper_bound: None,
                require_hard_cost_limit: false,
                enforced_cost: None,
            };
            ledger.reserve_resources(
                operation.identity().operation_id(),
                operation.revision(),
                admission,
                &reservation,
                &self.root_budget,
            )
        }
        fn use_admission<T>(
            &self,
            grant: &ConnectionGrant,
            association: &OperationAssociation,
            run: impl FnOnce(&ConnectionGrantAdmission<'_>) -> T,
        ) -> T {
            let input = json!("doc-a");
            let guarantees = BTreeSet::new();
            let capability = CapabilityAdmissionRequest {
                caller_scope: "fixture-caller",
                role: CapabilityRole::ToolProvider,
                destination: self.request.allowed_destinations.first().unwrap(),
                input: &input,
                limits: self.request.capability.limits,
                required_guarantees: &guarantees,
            };
            run(&ConnectionGrantAdmission {
                grant_id: grant.id(),
                owner: &self.request.owner,
                association,
                context: &self.context,
                tool_name: "connection_invoke",
                snapshot: &self.snapshot,
                capability: &capability,
                now_ms: NOW,
            })
        }
        fn association(&self, grant: &ConnectionGrant) -> OperationAssociation {
            let owner = &self.request.owner;
            OperationAssociation {
                request_id: "request-a".into(),
                actor_ref: owner.actor_ref.clone(),
                project_id: owner.project_id.clone(),
                session_id: owner.session_id.clone(),
                root_execution_id: owner.root_execution_id.clone(),
                execution_id: owner.execution_id.clone(),
                member_instance_id: owner.member_instance_id.clone(),
                evidence_session_id: owner.evidence_session_id.clone(),
                binding: self.request.binding.clone(),
                capability_id: self.request.capability.id.clone(),
                capability_revision: self.request.capability.revision,
                authorization_revision: grant.authorization_revision(),
            }
        }
        fn admit(
            &self,
            grant_id: &str,
            association: &OperationAssociation,
            owner: &ConnectionOperationOwner,
            context: &ExecutionContext,
            snapshot: &CapabilitySnapshot,
            now_ms: u64,
        ) -> Result<()> {
            let input = json!("doc-a");
            let guarantees = BTreeSet::new();
            let capability = CapabilityAdmissionRequest {
                caller_scope: "fixture-caller",
                role: CapabilityRole::ToolProvider,
                destination: self.request.allowed_destinations.first().unwrap(),
                input: &input,
                limits: self.request.capability.limits,
                required_guarantees: &guarantees,
            };
            self.store.with_admission(
                &ConnectionGrantAdmission {
                    grant_id,
                    owner,
                    association,
                    context,
                    tool_name: "connection_invoke",
                    snapshot,
                    capability: &capability,
                    now_ms,
                },
                &self.permissions,
                |_, _| Ok(()),
            )
        }
    }
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct HttpServer {
        address: std::net::SocketAddr,
        shutdown: Option<tokio::sync::oneshot::Sender<()>>,
        task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    }
    impl HttpServer {
        async fn spawn(router: axum::Router) -> Self {
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let (shutdown, stop) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                axum::serve(listener, router)
                    .with_graceful_shutdown(async {
                        let _ = stop.await;
                    })
                    .await
            });
            Self {
                address,
                shutdown: Some(shutdown),
                task: Some(task),
            }
        }
        async fn finish(mut self) {
            self.shutdown.take().unwrap().send(()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), self.task.take().unwrap())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }
    impl Drop for HttpServer {
        fn drop(&mut self) {
            if let Some(task) = self.task.take() {
                task.abort();
            }
        }
    }

    #[test]
    fn 无grant和空主体不授权而管理目录不是执行授权() {
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        assert!(fixture
            .admit(
                "",
                &association,
                &fixture.request.owner,
                &fixture.context,
                &fixture.snapshot,
                NOW
            )
            .is_err());
        let mut owner = fixture.request.owner.clone();
        owner.actor_ref.clear();
        assert!(fixture
            .admit(
                grant.id(),
                &association,
                &owner,
                &fixture.context,
                &fixture.snapshot,
                NOW
            )
            .is_err());
        let unverified = CapabilitySnapshot::from_binding(
            &fixture.request.binding,
            fixture.request.capability.clone(),
        )
        .unwrap();
        assert!(fixture
            .admit(
                grant.id(),
                &association,
                &fixture.request.owner,
                &fixture.context,
                &unverified,
                NOW
            )
            .is_err());
        fixture
            .admit(
                grant.id(),
                &association,
                &fixture.request.owner,
                &fixture.context,
                &fixture.snapshot,
                NOW,
            )
            .unwrap();
    }

    #[test]
    fn 来源权限每次重检且过期和撤权不沿用排队批准() {
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        fixture
            .admit(
                grant.id(),
                &association,
                &fixture.request.owner,
                &fixture.context,
                &fixture.snapshot,
                NOW,
            )
            .unwrap();
        fixture.permissions.allowed.store(false, Ordering::SeqCst);
        assert!(fixture
            .admit(
                grant.id(),
                &association,
                &fixture.request.owner,
                &fixture.context,
                &fixture.snapshot,
                NOW + 1
            )
            .is_err());
        fixture.permissions.allowed.store(true, Ordering::SeqCst);
        assert!(fixture
            .admit(
                grant.id(),
                &association,
                &fixture.request.owner,
                &fixture.context,
                &fixture.snapshot,
                fixture.request.expires_at_ms
            )
            .is_err());
        fixture
            .store
            .revoke(
                grant.id(),
                grant.revision(),
                &fixture.request.owner,
                NOW + 2,
            )
            .unwrap();
        assert!(fixture
            .admit(
                grant.id(),
                &association,
                &fixture.request.owner,
                &fixture.context,
                &fixture.snapshot,
                NOW + 3
            )
            .is_err());
        assert!(fixture.permissions.calls.load(Ordering::SeqCst) >= 3);
    }

    #[test]
    fn 主体项目会话根执行成员和组单体各自不能冒用() {
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        for field in [
            "actor",
            "project",
            "session",
            "root",
            "execution",
            "member",
            "target",
        ] {
            let mut owner = fixture.request.owner.clone();
            match field {
                "actor" => owner.actor_ref = "other".into(),
                "project" => owner.project_id = "other".into(),
                "session" => owner.session_id = "other".into(),
                "root" => owner.root_execution_id = "other".into(),
                "execution" => owner.execution_id = "other".into(),
                "member" => owner.member_instance_id = Some("other".into()),
                _ => {
                    owner.target = ConnectionActorTarget::GroupMember {
                        group_id: "agent-a".into(),
                        agent_id: "agent-a".into(),
                    }
                }
            }
            assert!(
                fixture
                    .admit(
                        grant.id(),
                        &association,
                        &owner,
                        &fixture.context,
                        &fixture.snapshot,
                        NOW
                    )
                    .is_err(),
                "{field}"
            );
            assert!(
                fixture
                    .store
                    .observe(grant.id(), &owner, &fixture.permissions)
                    .is_err(),
                "{field}"
            );
            assert!(
                fixture
                    .store
                    .revoke(grant.id(), 1, &owner, NOW + 1)
                    .is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn 登记失效或同revision偷换能力均拒绝() {
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let mut declaration = fixture.request.capability.clone();
        declaration.effects.insert(CapabilityEffect::Write);
        let changed =
            CapabilitySnapshot::from_binding(&fixture.request.binding, declaration).unwrap();
        assert!(fixture
            .admit(
                grant.id(),
                &association,
                &fixture.request.owner,
                &fixture.context,
                &changed,
                NOW
            )
            .is_err());
        fixture
            .registrations
            .set_enabled(fixture.request.binding.connection(), false)
            .unwrap();
        fixture
            .registrations
            .set_enabled(fixture.request.binding.connection(), true)
            .unwrap();
        assert!(fixture
            .admit(
                grant.id(),
                &association,
                &fixture.request.owner,
                &fixture.context,
                &fixture.snapshot,
                NOW
            )
            .is_err());
    }

    #[test]
    fn 当前工具面和取消上下文不能被旧grant覆盖() {
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        for cancelled in [false, true] {
            let mut context = fixture.context.clone();
            if cancelled {
                context.cancellation.explicitly_cancelled = true;
            } else {
                context.authorization.allowed_tools.clear();
            }
            assert!(fixture
                .admit(
                    grant.id(),
                    &association,
                    &fixture.request.owner,
                    &context,
                    &fixture.snapshot,
                    NOW
                )
                .is_err());
        }
    }

    #[test]
    fn 撤销_cas与重开存储不恢复旧授权() {
        let fixture = Fixture::new();
        let grant = fixture.grant();
        assert!(fixture
            .store
            .revoke(grant.id(), 9, &fixture.request.owner, NOW + 1)
            .is_err());
        let revoked = fixture
            .store
            .revoke(grant.id(), 1, &fixture.request.owner, NOW + 1)
            .unwrap();
        assert_eq!(revoked.revision(), 2);
        let id = grant.id().to_owned();
        let owner = fixture.request.owner.clone();
        let permissions = Permissions {
            allowed: AtomicBool::new(true),
            calls: AtomicUsize::new(0),
        };
        let Fixture {
            _cleanup,
            root,
            store,
            registrations,
            ..
        } = fixture;
        drop(store);
        drop(registrations);
        let reopened = ConnectionGrantStore::open(root).unwrap();
        let restored = reopened.observe(&id, &owner, &permissions).unwrap();
        assert_eq!(restored, revoked);
        assert!(!restored.active_at(NOW + 2));
    }

    #[test]
    fn grant真实写入失败关闭所有共享句柄且不返回成功() {
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger =
            super::super::operation_ledger::ConnectionOperationLedger::open(&fixture.root).unwrap();
        let sent = fixture.start_task(&ledger, &grant, &association);
        let id = sent.identity().operation_id();
        let control = ledger.supervise_local(id, NOW).unwrap();
        let other = ConnectionGrantStore::open(&fixture.root).unwrap();
        let path = fixture.root.join(COLLECTION).join("state.json");
        let backup = fixture.root.join("grant-backup.json");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(fixture
            .store
            .revoke(grant.id(), 1, &fixture.request.owner, NOW + 1)
            .is_err());
        assert!(
            control.is_stopped(),
            "授权提交不确定也必须中断活动本地监督器"
        );
        assert!(
            !ledger
                .get(id)
                .unwrap()
                .unwrap()
                .cancellation()
                .local_stopped(),
            "通知不冒充实际传输回收"
        );
        assert!(other
            .observe(grant.id(), &fixture.request.owner, &fixture.permissions)
            .is_err());
        assert!(fixture
            .store
            .issue(fixture.request.clone(), &fixture.permissions, NOW)
            .is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(backup, path).unwrap();
    }

    #[test]
    fn 真实账本准入核对正文指纹且原owner撤销后仍可读历史() {
        use crate::connections::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use crate::connections::operation_state::{EffectState, ExecutionState, HostChange};
        use crate::connections::outbound::{
            prepare_outbound, OutboundField, OutboundMaterialAllowance, OutboundMaterialSource,
            ResolvedOutboundMaterial,
        };
        struct NoMaterials;
        impl OutboundMaterialSource for NoMaterials {
            fn resolve(
                &self,
                _: &ConnectionOperationOwner,
                _: &OutboundMaterialAllowance,
            ) -> Result<ResolvedOutboundMaterial> {
                anyhow::bail!("fixture: 本次不允许读取材料")
            }
        }
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let policy = &grant.request().outbound_policies[0];
        let payload_for = |value: &str| {
            prepare_outbound(
                &grant,
                &fixture.request.owner,
                &policy.destination,
                &policy.purpose_ref,
                &std::collections::BTreeMap::from([(
                    "$".into(),
                    OutboundField::Argument(json!(value)),
                )]),
                &NoMaterials,
                NOW,
            )
            .unwrap()
        };
        let payload = payload_for("doc-a");
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let prepared = ledger
            .prepare_outbound(
                association.clone(),
                &payload,
                None,
                OperationIntent {
                    deadline_unix_ms: NOW + 500,
                    budget_reservation_ref: "reservation-a".into(),
                },
            )
            .unwrap()
            .operation;
        let id = prepared.identity().operation_id();
        let queued = ledger
            .record_host(
                id,
                prepared.revision(),
                HostChange::transition(ExecutionState::Queued),
            )
            .unwrap();
        let changed = payload_for("doc-b");
        let input = json!("doc-a");
        let guarantees = BTreeSet::new();
        let capability = CapabilityAdmissionRequest {
            caller_scope: "caller-a",
            role: CapabilityRole::ToolProvider,
            destination: &policy.destination,
            input: &input,
            limits: fixture.request.capability.limits,
            required_guarantees: &guarantees,
        };
        let admission = ConnectionGrantAdmission {
            grant_id: grant.id(),
            owner: &fixture.request.owner,
            association: &association,
            context: &fixture.context,
            tool_name: "connection_invoke",
            snapshot: &fixture.snapshot,
            capability: &capability,
            now_ms: NOW,
        };
        fixture.reserve(&ledger, &queued, &admission).unwrap();
        assert!(ledger
            .begin_dispatch_authorized(
                id,
                queued.revision(),
                &admission,
                &changed,
                None,
                &fixture.services()
            )
            .is_err());
        // 连预检输入也一并替换，仍须命中原账本正文 HMAC，而不是只比较当前两份输入。
        let changed_input = json!("doc-b");
        let changed_capability = CapabilityAdmissionRequest {
            input: &changed_input,
            ..capability
        };
        let changed_admission = ConnectionGrantAdmission {
            capability: &changed_capability,
            ..admission
        };
        assert!(ledger
            .begin_dispatch_authorized(
                id,
                queued.revision(),
                &changed_admission,
                &changed,
                None,
                &fixture.services()
            )
            .is_err());
        assert_eq!(
            ledger.get(id).unwrap().unwrap().effect(),
            EffectState::NotSent
        );
        ledger
            .begin_dispatch_authorized(
                id,
                queued.revision(),
                &admission,
                &payload,
                None,
                &fixture.services(),
            )
            .unwrap();
        assert_eq!(
            ledger.get(id).unwrap().unwrap().effect(),
            EffectState::Unknown
        );
        fixture
            .store
            .revoke(grant.id(), 1, &fixture.request.owner, NOW + 1)
            .unwrap();
        assert!(ledger
            .get_for_owner(
                id,
                grant.id(),
                &fixture.request.owner,
                &fixture.store,
                &fixture.permissions
            )
            .unwrap()
            .is_some());
        let mut other = fixture.request.owner.clone();
        other.session_id = "other-session".into();
        assert!(ledger
            .get_for_owner(id, grant.id(), &other, &fixture.store, &fixture.permissions)
            .is_err());
        assert!(ledger
            .begin_dispatch_authorized(
                id,
                queued.revision(),
                &admission,
                &payload,
                None,
                &fixture.services()
            )
            .is_err());
    }

    #[test]
    fn 缺失损坏或跨安装grant文档不能当空集合恢复() {
        let fixture = Fixture::new();
        fixture.grant();
        let Fixture {
            _cleanup,
            root,
            store,
            registrations,
            ..
        } = fixture;
        drop(store);
        drop(registrations);
        let path = root.join(COLLECTION).join("state.json");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"not-json").unwrap();
        assert!(ConnectionGrantStore::open(&root).is_err());
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        value["instanceId"] = json!(uuid::Uuid::new_v4().to_string());
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(ConnectionGrantStore::open(&root).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(ConnectionGrantStore::open(&root).is_err());
    }

    #[test]
    fn 写入发布隐私实体费用和未知效果不能走只读免审() {
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_state::{EffectState, ExecutionState, HostChange};
        for effect in [
            CapabilityEffect::Write,
            CapabilityEffect::Publish,
            CapabilityEffect::Privacy,
            CapabilityEffect::Physical,
            CapabilityEffect::Charge,
            CapabilityEffect::Unknown,
        ] {
            let mut fixture = Fixture::new();
            fixture.set_effects(BTreeSet::from([effect]));
            let grant = fixture.grant();
            let association = fixture.association(&grant);
            let payload = fixture.payload(&grant);
            let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
            let operation = ledger
                .prepare_outbound(
                    association.clone(),
                    &payload,
                    None,
                    OperationIntent {
                        deadline_unix_ms: NOW + 500,
                        budget_reservation_ref: "reservation-a".into(),
                    },
                )
                .unwrap()
                .operation;
            let queued = ledger
                .record_host(
                    operation.identity().operation_id(),
                    operation.revision(),
                    HostChange::transition(ExecutionState::Queued),
                )
                .unwrap();
            assert!(
                fixture
                    .dispatch(&grant, &association, &ledger, &queued, &payload)
                    .is_err(),
                "{effect:?}"
            );
            assert_eq!(
                ledger
                    .get(operation.identity().operation_id())
                    .unwrap()
                    .unwrap()
                    .effect(),
                EffectState::NotSent
            );
        }
    }

    #[test]
    fn 审批绑定原意图且批准只排队发送时原子消费一次() {
        use super::super::approval::ConnectionApprovalDecision;
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_state::{EffectState, ExecutionState};
        let mut fixture = Fixture::new();
        fixture.set_effects(BTreeSet::from([CapabilityEffect::Write]));
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let payload = fixture.payload(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = ledger
            .prepare_outbound(
                association.clone(),
                &payload,
                None,
                OperationIntent {
                    deadline_unix_ms: NOW + 500,
                    budget_reservation_ref: "reservation-a".into(),
                },
            )
            .unwrap()
            .operation;
        let id = operation.identity().operation_id();
        let action = ledger
            .prepare_approval(id, operation.revision(), &fixture.request.owner)
            .unwrap();
        for field in ["challenge", "target", "version", "deadline"] {
            let mut changed = action.clone();
            match field {
                "challenge" => changed.challenge_ref = uuid::Uuid::new_v4().to_string(),
                "target" => {
                    changed.owner.target = ConnectionActorTarget::Single {
                        agent_id: "agent-b".into(),
                    }
                }
                "version" => changed.association.capability_revision += 1,
                _ => changed.deadline_unix_ms += 1,
            }
            assert!(
                ledger
                    .record_approval_decision(&changed, true, NOW)
                    .is_err(),
                "{field}"
            );
        }
        fixture.store.check_approval_current(&action, NOW).unwrap();
        assert_eq!(
            ledger.record_approval_decision(&action, true, NOW).unwrap(),
            ConnectionApprovalDecision::Approved
        );
        let queued = ledger.get(id).unwrap().unwrap();
        assert_eq!(queued.execution(), ExecutionState::Queued);
        assert_eq!(queued.effect(), EffectState::NotSent);
        let sent = fixture
            .dispatch(&grant, &association, &ledger, &queued, &payload)
            .unwrap();
        assert_eq!(sent.effect(), EffectState::Unknown);
        assert!(fixture
            .dispatch(&grant, &association, &ledger, &sent, &payload)
            .is_err());
        assert_eq!(
            ledger
                .record_approval_decision(&action, false, NOW + 1)
                .unwrap(),
            ConnectionApprovalDecision::Approved
        );
    }

    #[test]
    fn 计划模式过期与撤权拒绝迟到批准且拒绝决定不反转() {
        use super::super::approval::ConnectionApprovalDecision;
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        let mut fixture = Fixture::new();
        fixture.set_effects(BTreeSet::from([CapabilityEffect::Write]));
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let payload = fixture.payload(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = ledger
            .prepare_outbound(
                association,
                &payload,
                None,
                OperationIntent {
                    deadline_unix_ms: NOW + 500,
                    budget_reservation_ref: "reservation-a".into(),
                },
            )
            .unwrap()
            .operation;
        let action = ledger
            .prepare_approval(
                operation.identity().operation_id(),
                operation.revision(),
                &fixture.request.owner,
            )
            .unwrap();
        crate::plan::set_plan_mode(&fixture.request.owner.session_id, true);
        let plan_denied = ledger.record_approval_decision(&action, true, NOW).is_err();
        crate::plan::set_plan_mode(&fixture.request.owner.session_id, false);
        assert!(plan_denied);
        assert!(ledger
            .record_approval_decision(&action, true, NOW + 500)
            .is_err());
        fixture
            .store
            .revoke(grant.id(), 1, &fixture.request.owner, NOW + 1)
            .unwrap();
        assert!(fixture
            .store
            .check_approval_current(&action, NOW + 2)
            .is_err());
        assert_eq!(
            ledger
                .record_approval_decision(&action, false, NOW + 2)
                .unwrap(),
            ConnectionApprovalDecision::Denied
        );
        assert_eq!(
            ledger
                .record_approval_decision(&action, true, NOW + 3)
                .unwrap(),
            ConnectionApprovalDecision::Denied
        );
    }

    #[test]
    fn 持久调用轮询与响应计量不因同意图重试或重复回执归零() {
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_resources::{
            ConnectionActivity, ConnectionCost, ConnectionUsageReceipt, CostConfidence,
        };
        use super::super::operation_state::{ExecutionState, HostChange};
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let payload = fixture.payload(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = ledger
            .prepare_outbound(
                association.clone(),
                &payload,
                None,
                OperationIntent {
                    deadline_unix_ms: NOW + 500,
                    budget_reservation_ref: "reservation-a".into(),
                },
            )
            .unwrap()
            .operation;
        let queued = ledger
            .record_host(
                operation.identity().operation_id(),
                operation.revision(),
                HostChange::transition(ExecutionState::Queued),
            )
            .unwrap();
        fixture
            .dispatch(&grant, &association, &ledger, &queued, &payload)
            .unwrap();
        let id = operation.identity().operation_id();
        fixture.use_admission(&grant, &association, |request| {
            for activity in [
                ConnectionActivity::Coordinate,
                ConnectionActivity::Retry,
                ConnectionActivity::Poll,
            ] {
                ledger
                    .consume_activity(id, activity, request, &fixture.root_budget, 1)
                    .unwrap();
            }
        });
        assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 4);
        let limit = ledger.reserve_response_bytes(id, "response-a").unwrap();
        assert!(limit > 0 && limit <= 1024 * 1024);
        assert!(
            ledger.reserve_response_bytes(id, "response-a").is_err(),
            "并发读取不能复用同一预留"
        );
        assert!(ledger.account_response(id, "response-a", 12).unwrap());
        assert!(!ledger.account_response(id, "response-a", 12).unwrap());
        assert!(ledger.account_response(id, "response-a", 13).is_err());
        let reported = || {
            ConnectionUsageReceipt::reported(
                "receipt-a".into(),
                ConnectionCost {
                    currency: "USD".into(),
                    micros: 20,
                },
            )
            .unwrap()
        };
        assert!(ledger.settle_usage(id, reported()).unwrap());
        assert!(!ledger.settle_usage(id, reported()).unwrap());
        let verified = || {
            ConnectionUsageReceipt::verified(
                "host-receipt-a".into(),
                ConnectionCost {
                    currency: "USD".into(),
                    micros: 20,
                },
                "meter-a".into(),
                false,
            )
            .unwrap()
        };
        assert!(ledger.settle_usage(id, verified()).unwrap());
        assert!(!ledger.settle_usage(id, verified()).unwrap());
        let before = ledger.resource_view(id).unwrap().unwrap();
        assert_eq!((before.calls, before.polls), (3, 1));
        assert_eq!(before.confidence, CostConfidence::Verified);
        let operation_id = id.to_owned();
        drop(ledger);
        let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let after = reopened.resource_view(&operation_id).unwrap().unwrap();
        assert_eq!(
            (after.calls, after.polls, after.transferred_bytes),
            (before.calls, before.polls, before.transferred_bytes)
        );
        assert_eq!(after.remote_cost.unwrap().micros, 20);
        assert!(after.slot_held, "重开未确认远端执行仍占原并发槽");
    }

    #[test]
    fn 超时或本地停止不释放远端并发或把未知费用当零() {
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_state::{
            CancellationUpdate, EvidenceProvenance, ExecutionState, HostChange, HostEvidenceRef,
            RemoteCancellation,
        };
        for unsupported in [true, false] {
            let fixture = Fixture::new();
            let grant = fixture.grant();
            let association = fixture.association(&grant);
            let payload = fixture.payload(&grant);
            let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
            let operation = ledger
                .prepare_outbound(
                    association.clone(),
                    &payload,
                    None,
                    OperationIntent {
                        deadline_unix_ms: NOW + 500,
                        budget_reservation_ref: "reservation-a".into(),
                    },
                )
                .unwrap()
                .operation;
            let id = operation.identity().operation_id();
            let queued = ledger
                .record_host(
                    id,
                    operation.revision(),
                    HostChange::transition(ExecutionState::Queued),
                )
                .unwrap();
            let sent = fixture
                .dispatch(&grant, &association, &ledger, &queued, &payload)
                .unwrap();
            let remote = super::super::operation_state::RemoteCorrelation::new(
                sent.identity(),
                "remote-a".into(),
                "task-a".into(),
                None,
            )
            .unwrap();
            let sent = ledger
                .record_host(id, sent.revision(), HostChange::bind(remote))
                .unwrap();
            let control = ledger.supervise_local(id, NOW).unwrap();
            assert!(!control.is_stopped());
            ledger
                .record_host(
                    id,
                    sent.revision(),
                    HostChange::transition(ExecutionState::TimedOut),
                )
                .unwrap();
            let mut second = association.clone();
            second.request_id = "request-b".into();
            let second_op = ledger
                .prepare_outbound(
                    second.clone(),
                    &payload,
                    None,
                    OperationIntent {
                        deadline_unix_ms: NOW + 500,
                        budget_reservation_ref: "reservation-b".into(),
                    },
                )
                .unwrap()
                .operation;
            let second_queued = ledger
                .record_host(
                    second_op.identity().operation_id(),
                    second_op.revision(),
                    HostChange::transition(ExecutionState::Queued),
                )
                .unwrap();
            assert!(fixture
                .dispatch(&grant, &second, &ledger, &second_queued, &payload)
                .is_err());
            ledger
                .cancel_for_owner(
                    id,
                    grant.id(),
                    &fixture.request.owner,
                    &fixture.store,
                    &fixture.permissions,
                )
                .unwrap();
            assert!(control.is_stopped());
            assert!(ledger.resource_view(id).unwrap().unwrap().slot_held);
            assert!(ledger
                .resource_view(id)
                .unwrap()
                .unwrap()
                .remote_cost
                .is_none());
            let evidence = || {
                HostEvidenceRef::new(
                    sent.identity(),
                    "remote-cancel-evidence".into(),
                    EvidenceProvenance::HostVerification,
                )
                .unwrap()
            };
            if unsupported {
                let stopped = ledger
                    .record_remote_cancel(id, CancellationUpdate::Unsupported, evidence())
                    .unwrap();
                assert_eq!(
                    stopped.cancellation().remote(),
                    RemoteCancellation::Unsupported
                );
                assert!(ledger.resource_view(id).unwrap().unwrap().slot_held);
                assert!(ledger
                    .record_remote_cancel(id, CancellationUpdate::RemoteConfirmed, evidence())
                    .is_err());
                continue;
            }
            let mut cancelled_context = fixture.context.clone();
            cancelled_context.cancellation.explicitly_cancelled = true;
            let cleanup = ledger
                .claim_remote_cleanup(id, &cancelled_context, &fixture.root_budget, NOW + 600)
                .unwrap();
            assert_eq!(cleanup.remote().task_id(), "task-a");
            assert_eq!(cleanup.deadline_unix_ms(), NOW + 5_600);
            assert!(ledger
                .claim_remote_cleanup(id, &cancelled_context, &fixture.root_budget, NOW + 601)
                .is_err());
            assert_eq!(ledger.resource_view(id).unwrap().unwrap().cleanup_calls, 1);
            ledger
                .record_remote_cancel(id, CancellationUpdate::RemoteRequested, evidence())
                .unwrap();
            ledger
                .record_remote_cancel(id, CancellationUpdate::RemoteConfirmed, evidence())
                .unwrap();
            let after = ledger.resource_view(id).unwrap().unwrap();
            assert!(!after.slot_held);
            assert!(after.remote_cost.is_none());
        }
    }

    #[test]
    fn 撤权和来源禁用通知本地监督器且不影响另一根操作() {
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_state::{EffectState, ExecutionState, HostChange};
        for revoke_grant in [true, false] {
            let fixture = Fixture::new();
            let grant = fixture.grant();
            let association = fixture.association(&grant);
            let payload = fixture.payload(&grant);
            let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
            let operation = ledger
                .prepare_outbound(
                    association.clone(),
                    &payload,
                    None,
                    OperationIntent {
                        deadline_unix_ms: NOW + 500,
                        budget_reservation_ref: "reservation-a".into(),
                    },
                )
                .unwrap()
                .operation;
            let id = operation.identity().operation_id();
            let queued = ledger
                .record_host(
                    id,
                    operation.revision(),
                    HostChange::transition(ExecutionState::Queued),
                )
                .unwrap();
            fixture
                .dispatch(&grant, &association, &ledger, &queued, &payload)
                .unwrap();
            let control = ledger.supervise_local(id, NOW).unwrap();
            let mut other = association.clone();
            other.root_execution_id = "another-root".into();
            other.authorization_revision = "unrelated-grant".into();
            let unrelated = ledger
                .prepare_outbound(
                    other,
                    &payload,
                    None,
                    OperationIntent {
                        deadline_unix_ms: NOW + 500,
                        budget_reservation_ref: "reservation-other".into(),
                    },
                )
                .unwrap()
                .operation;
            if revoke_grant {
                fixture
                    .store
                    .revoke(grant.id(), 1, &fixture.request.owner, NOW + 1)
                    .unwrap();
            } else {
                fixture
                    .registrations
                    .set_enabled(fixture.request.binding.connection(), false)
                    .unwrap();
            }
            assert!(control.is_stopped());
            let stopped = ledger.get(id).unwrap().unwrap();
            assert!(
                !stopped.cancellation().local_stopped(),
                "发出停止通知不等于本地传输已经回收"
            );
            let evidence = super::super::operation_state::HostEvidenceRef::new(
                stopped.identity(),
                "local-cleanup-a".into(),
                super::super::operation_state::EvidenceProvenance::HostVerification,
            )
            .unwrap();
            assert!(ledger
                .acknowledge_local_stop(id, evidence)
                .unwrap()
                .cancellation()
                .local_stopped());
            assert_eq!(stopped.effect(), EffectState::Unknown);
            assert!(ledger.resource_view(id).unwrap().unwrap().slot_held);
            if revoke_grant {
                assert_eq!(
                    ledger
                        .get(unrelated.identity().operation_id())
                        .unwrap()
                        .unwrap()
                        .execution(),
                    ExecutionState::Prepared
                );
            } else {
                assert!(ledger
                    .get(unrelated.identity().operation_id())
                    .unwrap()
                    .unwrap()
                    .admission_closed());
            }
        }
    }

    #[test]
    fn 单操作跨会话停止拒绝且全根停止保留已发效果() {
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_state::{EffectState, ExecutionState, HostChange};
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let payload = fixture.payload(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = ledger
            .prepare_outbound(
                association.clone(),
                &payload,
                None,
                OperationIntent {
                    deadline_unix_ms: NOW + 500,
                    budget_reservation_ref: "reservation-a".into(),
                },
            )
            .unwrap()
            .operation;
        let id = operation.identity().operation_id();
        let queued = ledger
            .record_host(
                id,
                operation.revision(),
                HostChange::transition(ExecutionState::Queued),
            )
            .unwrap();
        fixture
            .dispatch(&grant, &association, &ledger, &queued, &payload)
            .unwrap();
        let mut other = fixture.request.owner.clone();
        other.session_id = "another-session".into();
        assert!(ledger
            .cancel_for_owner(id, grant.id(), &other, &fixture.store, &fixture.permissions)
            .is_err());
        assert!(!ledger.get(id).unwrap().unwrap().admission_closed());
        assert_eq!(ledger.close_root(&fixture.request.owner).unwrap(), 1);
        assert!(ledger.resource_view(id).unwrap().unwrap().root_closed);
        assert_eq!(
            ledger.get(id).unwrap().unwrap().effect(),
            EffectState::Unknown
        );
    }

    #[test]
    fn 回调精确绑定原任务且重复乱序与终态报告不能倒退或双结算() {
        use super::super::operation_callbacks::{
            CallbackDisposition, CallbackScope, ConnectionCallbackEnvelope, ConnectionCallbackEvent,
        };
        use super::super::operation_ledger::ConnectionOperationLedger;
        use super::super::operation_state::{ExecutionState, Observation};
        let mut fixture = Fixture::new();
        fixture.callback_task();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = fixture.start_task(&ledger, &grant, &association);
        let id = operation.identity().operation_id();
        let scopes = BTreeSet::from([
            CallbackScope::Progress,
            CallbackScope::Result,
            CallbackScope::Usage,
        ]);
        let ticket = fixture.use_admission(&grant, &association, |request| {
            ledger
                .issue_callback_ticket(
                    id,
                    operation.revision(),
                    request,
                    scopes,
                    NOW + 100,
                    &fixture.services(),
                )
                .unwrap()
        });
        let authorization = ticket.authorization().unwrap();
        assert!(authorization.is_sensitive());
        let authorization = authorization.to_str().unwrap();
        let running = ConnectionCallbackEnvelope {
            ticket_ref: ticket.ticket_ref().into(),
            event_id: uuid::Uuid::new_v4().to_string(),
            sequence: 2,
            operation_revision: operation.revision().get(),
            remote: operation.remote().unwrap().clone(),
            event: ConnectionCallbackEvent::Observation {
                report: Observation::Running {},
            },
        };
        let receive = |envelope: &ConnectionCallbackEnvelope| {
            fixture.use_admission(&grant, &association, |request| {
                ledger.receive_callback(
                    id,
                    authorization,
                    &serde_json::to_vec(envelope).unwrap(),
                    request,
                    &fixture.services(),
                )
            })
        };
        let usage = ConnectionCallbackEnvelope {
            sequence: 1,
            event_id: uuid::Uuid::new_v4().to_string(),
            event: ConnectionCallbackEvent::Usage {
                receipt_ref: "remote-receipt-a".into(),
                total: super::super::operation_resources::ConnectionCost {
                    currency: "USD".into(),
                    micros: 25,
                },
            },
            ..running.clone()
        };
        assert_eq!(receive(&usage).unwrap(), CallbackDisposition::Applied);
        assert_eq!(receive(&usage).unwrap(), CallbackDisposition::Duplicate);
        assert_eq!(receive(&running).unwrap(), CallbackDisposition::Applied);
        let calls = fixture.root_budget.calls.load(Ordering::SeqCst);
        assert_eq!(receive(&running).unwrap(), CallbackDisposition::Duplicate);
        assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), calls);
        let stale = ConnectionCallbackEnvelope {
            sequence: 1,
            event_id: uuid::Uuid::new_v4().to_string(),
            ..running.clone()
        };
        assert_eq!(receive(&stale).unwrap(), CallbackDisposition::Stale);
        let current = ledger.get(id).unwrap().unwrap();
        let backwards = ConnectionCallbackEnvelope {
            sequence: 3,
            event_id: uuid::Uuid::new_v4().to_string(),
            operation_revision: current.revision().get(),
            event: ConnectionCallbackEvent::Observation {
                report: Observation::Accepted {},
            },
            ..running.clone()
        };
        assert!(receive(&backwards).is_err());
        let result = ConnectionCallbackEnvelope {
            event: ConnectionCallbackEvent::Observation {
                report: Observation::ResultReceived {},
            },
            ..backwards
        };
        assert_eq!(receive(&result).unwrap(), CallbackDisposition::Applied);
        let closed = ledger.get(id).unwrap().unwrap();
        assert_eq!(closed.execution(), ExecutionState::ResultReceived);
        assert!(!closed.is_success());
        let cost = ledger.resource_view(id).unwrap().unwrap();
        assert_eq!(
            cost.confidence,
            super::super::operation_resources::CostConfidence::Reported
        );
        assert_eq!(cost.remote_cost.unwrap().micros, 25);
        let late = ConnectionCallbackEnvelope {
            sequence: 4,
            event_id: uuid::Uuid::new_v4().to_string(),
            operation_revision: closed.revision().get(),
            ..running
        };
        assert_eq!(receive(&late).unwrap(), CallbackDisposition::Closed);
        assert_eq!(receive(&result).unwrap(), CallbackDisposition::Duplicate);
        let bytes = std::fs::read_to_string(fixture.root.join("connection_operations/ledger.json"))
            .unwrap();
        assert!(!bytes.contains(authorization));
        assert!(!bytes.contains(&ticket.secret));
    }

    #[test]
    fn 回调伪造主体会话授权及高可信用量字段在解码阶段拒绝且不回显秘密() {
        use super::super::operation_callbacks::{
            ConnectionCallbackEnvelope, ConnectionCallbackEvent,
        };
        use super::super::operation_state::Observation;
        let mut fixture = Fixture::new();
        fixture.callback_task();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger =
            super::super::operation_ledger::ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = fixture.start_task(&ledger, &grant, &association);
        let envelope = ConnectionCallbackEnvelope {
            ticket_ref: uuid::Uuid::new_v4().to_string(),
            event_id: uuid::Uuid::new_v4().to_string(),
            sequence: 1,
            operation_revision: operation.revision().get(),
            remote: operation.remote().unwrap().clone(),
            event: ConnectionCallbackEvent::Observation {
                report: Observation::Running {},
            },
        };
        for field in [
            "actorRef",
            "sessionId",
            "projectId",
            "authorizationRevision",
            "approved",
            "effect",
            "verified",
        ] {
            let mut wire = serde_json::to_value(&envelope).unwrap();
            wire[field] = json!("secret-canary-must-not-echo");
            let error = ConnectionCallbackEnvelope::from_bytes(&serde_json::to_vec(&wire).unwrap())
                .err()
                .unwrap();
            assert!(!format!("{error:#}").contains("secret-canary"));
        }
        let mut wire = serde_json::to_value(envelope).unwrap();
        wire["event"]["kind"] = json!("approve");
        assert!(
            ConnectionCallbackEnvelope::from_bytes(&serde_json::to_vec(&wire).unwrap()).is_err()
        );
        assert!(ConnectionCallbackEnvelope::from_bytes(&vec![b' '; 64 * 1024 + 1]).is_err());
    }

    #[test]
    fn 伪造凭据错误远端任务过期票据和撤权均不能消费回调() {
        use super::super::operation_callbacks::{
            CallbackScope, ConnectionCallbackEnvelope, ConnectionCallbackEvent,
        };
        use super::super::operation_state::{Observation, RemoteCorrelation};
        let mut fixture = Fixture::new();
        fixture.callback_task();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger =
            super::super::operation_ledger::ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = fixture.start_task(&ledger, &grant, &association);
        let id = operation.identity().operation_id();
        let ticket = fixture.use_admission(&grant, &association, |request| {
            ledger
                .issue_callback_ticket(
                    id,
                    operation.revision(),
                    request,
                    BTreeSet::from([CallbackScope::Progress]),
                    NOW + 10,
                    &fixture.services(),
                )
                .unwrap()
        });
        let header = ticket.authorization().unwrap();
        let header = header.to_str().unwrap();
        let envelope = ConnectionCallbackEnvelope {
            ticket_ref: ticket.ticket_ref().into(),
            event_id: uuid::Uuid::new_v4().to_string(),
            sequence: 1,
            operation_revision: operation.revision().get(),
            remote: operation.remote().unwrap().clone(),
            event: ConnectionCallbackEvent::Observation {
                report: Observation::Running {},
            },
        };
        fixture.use_admission(&grant, &association, |request| {
            let bytes = serde_json::to_vec(&envelope).unwrap();
            assert!(ledger
                .receive_callback(
                    id,
                    "ExmCallback forged",
                    &bytes,
                    request,
                    &fixture.services()
                )
                .is_err());
            let mut wrong = envelope.clone();
            wrong.remote = RemoteCorrelation::new(
                operation.identity(),
                "remote-instance-a".into(),
                "another-task".into(),
                None,
            )
            .unwrap();
            assert!(ledger
                .receive_callback(
                    id,
                    header,
                    &serde_json::to_vec(&wrong).unwrap(),
                    request,
                    &fixture.services()
                )
                .is_err());
            let expired = ConnectionGrantAdmission {
                now_ms: NOW + 10,
                ..*request
            };
            assert!(ledger
                .receive_callback(id, header, &bytes, &expired, &fixture.services())
                .is_err());
        });
        fixture
            .store
            .revoke(grant.id(), 1, &fixture.request.owner, NOW + 1)
            .unwrap();
        fixture.use_admission(&grant, &association, |request| {
            assert!(ledger
                .receive_callback(
                    id,
                    header,
                    &serde_json::to_vec(&envelope).unwrap(),
                    request,
                    &fixture.services()
                )
                .is_err())
        });
    }

    #[test]
    fn 并发同一回调仅一次状态推进且重开不恢复活动票据() {
        use super::super::operation_callbacks::{
            CallbackDisposition, CallbackScope, ConnectionCallbackEnvelope, ConnectionCallbackEvent,
        };
        use super::super::operation_state::Observation;
        let mut fixture = Fixture::new();
        fixture.callback_task();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger =
            super::super::operation_ledger::ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = fixture.start_task(&ledger, &grant, &association);
        let id = operation.identity().operation_id();
        let ticket = fixture.use_admission(&grant, &association, |request| {
            ledger
                .issue_callback_ticket(
                    id,
                    operation.revision(),
                    request,
                    BTreeSet::from([CallbackScope::Progress]),
                    NOW + 100,
                    &fixture.services(),
                )
                .unwrap()
        });
        let header = ticket.authorization().unwrap();
        let header = header.to_str().unwrap();
        let bytes = serde_json::to_vec(&ConnectionCallbackEnvelope {
            ticket_ref: ticket.ticket_ref().into(),
            event_id: uuid::Uuid::new_v4().to_string(),
            sequence: 1,
            operation_revision: operation.revision().get(),
            remote: operation.remote().unwrap().clone(),
            event: ConnectionCallbackEvent::Observation {
                report: Observation::Running {},
            },
        })
        .unwrap();
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        fixture.use_admission(&grant, &association, |request| {
                            ledger
                                .receive_callback(id, header, &bytes, request, &fixture.services())
                                .unwrap()
                        })
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == CallbackDisposition::Applied)
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == CallbackDisposition::Duplicate)
                .count(),
            7
        );
        drop(ledger);
        let reopened =
            super::super::operation_ledger::ConnectionOperationLedger::open(&fixture.root).unwrap();
        fixture.use_admission(&grant, &association, |request| {
            assert!(reopened
                .receive_callback(id, header, &bytes, request, &fixture.services())
                .is_err())
        });
    }

    #[test]
    fn 根费用预留只由宿主核验释放差额且违反远端限费仍保留实付并关闭根() {
        use super::super::capability::{CapabilityGuarantee, MeteringSupport};
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_resources::{
            ConnectionCost, ConnectionUsageReceipt, HostEnforcedCostLimit,
        };
        use super::super::operation_state::ConnectionOperation;
        let mut fixture = Fixture::new();
        fixture.request.capability.support.metering = MeteringSupport::HardCostLimit;
        fixture.request.capability.limits.max_concurrency = 2;
        fixture.set_effects(BTreeSet::from([CapabilityEffect::Charge]));
        fixture.verify_guarantee(CapabilityGuarantee::EnforcedCostLimit);
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let payload = fixture.payload(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let policy = ConnectionRootResourcePolicy::from_config(
            &crate::config::ConnectionFabricConfig::default(),
            4,
            NOW + 500,
            Some(ConnectionCost {
                currency: "USD".into(),
                micros: 100,
            }),
            NOW,
        )
        .unwrap();
        let reserve = |association: &OperationAssociation, operation: &ConnectionOperation| {
            let cost = ConnectionCost {
                currency: "USD".into(),
                micros: 60,
            };
            let proof = HostEnforcedCostLimit::verified(
                association,
                &fixture.snapshot,
                cost.clone(),
                "host-enforced-limit",
                NOW + 500,
                NOW,
            )
            .unwrap();
            fixture.use_admission(&grant, association, |request| {
                ledger.reserve_resources(
                    operation.identity().operation_id(),
                    operation.revision(),
                    request,
                    &ConnectionResourceReservation {
                        policy: &policy,
                        max_response_bytes: 1024,
                        max_concurrency: 2,
                        cost_upper_bound: Some(cost),
                        require_hard_cost_limit: true,
                        enforced_cost: Some(&proof),
                    },
                    &fixture.root_budget,
                )
            })
        };
        let prepare = |association: &OperationAssociation, reservation_ref: &str| {
            ledger
                .prepare_outbound(
                    association.clone(),
                    &payload,
                    None,
                    OperationIntent {
                        deadline_unix_ms: NOW + 500,
                        budget_reservation_ref: reservation_ref.into(),
                    },
                )
                .unwrap()
                .operation
        };
        let approve = |operation: &ConnectionOperation| {
            let action = ledger
                .prepare_approval(
                    operation.identity().operation_id(),
                    operation.revision(),
                    &fixture.request.owner,
                )
                .unwrap();
            ledger.record_approval_decision(&action, true, NOW).unwrap();
            ledger
                .get(operation.identity().operation_id())
                .unwrap()
                .unwrap()
        };
        let first = approve(&prepare(&association, "reservation-a"));
        reserve(&association, &first).unwrap();
        fixture.use_admission(&grant, &association, |request| {
            ledger
                .begin_dispatch_authorized(
                    first.identity().operation_id(),
                    first.revision(),
                    request,
                    &payload,
                    None,
                    &fixture.services(),
                )
                .unwrap()
        });
        let mut second_association = association.clone();
        second_association.request_id = "request-b".into();
        let second = prepare(&second_association, "reservation-b");
        assert!(reserve(&second_association, &second).is_err());
        ledger
            .settle_usage(
                first.identity().operation_id(),
                ConnectionUsageReceipt::reported(
                    "receipt-a".into(),
                    ConnectionCost {
                        currency: "USD".into(),
                        micros: 1,
                    },
                )
                .unwrap(),
            )
            .unwrap();
        assert!(
            reserve(&second_association, &second).is_err(),
            "远端自报不能释放差额"
        );
        let verified = || {
            ConnectionUsageReceipt::verified(
                "host-receipt-a".into(),
                ConnectionCost {
                    currency: "USD".into(),
                    micros: 20,
                },
                "meter-a".into(),
                true,
            )
            .unwrap()
        };
        assert!(ledger
            .settle_usage(first.identity().operation_id(), verified())
            .unwrap());
        assert!(!ledger
            .settle_usage(first.identity().operation_id(), verified())
            .unwrap());
        reserve(&second_association, &second).unwrap();
        let second = approve(&second);
        fixture.use_admission(&grant, &second_association, |request| {
            ledger
                .begin_dispatch_authorized(
                    second.identity().operation_id(),
                    second.revision(),
                    request,
                    &payload,
                    None,
                    &fixture.services(),
                )
                .unwrap()
        });
        assert!(
            ledger
                .resource_view(first.identity().operation_id())
                .unwrap()
                .unwrap()
                .slot_held
        );
        // 适配器的“强制”保证若被真实核验推翻，仍保留实际费用并关闭同根后续准入。
        assert!(ledger
            .settle_usage(
                second.identity().operation_id(),
                ConnectionUsageReceipt::verified(
                    "host-receipt-b".into(),
                    ConnectionCost {
                        currency: "USD".into(),
                        micros: 120
                    },
                    "meter-b".into(),
                    true
                )
                .unwrap()
            )
            .unwrap());
        let overrun = ledger
            .resource_view(second.identity().operation_id())
            .unwrap()
            .unwrap();
        assert!(overrun.root_closed);
        assert_eq!(overrun.remote_cost.unwrap().micros, 120);
        let before = ledger
            .resource_view(first.identity().operation_id())
            .unwrap()
            .unwrap();
        assert!(before.root_closed);
        assert_eq!(before.remote_cost.unwrap().micros, 20);
        assert!(ledger
            .settle_usage(
                first.identity().operation_id(),
                ConnectionUsageReceipt::verified(
                    "host-receipt-a".into(),
                    ConnectionCost {
                        currency: "USD".into(),
                        micros: 120
                    },
                    "meter-a".into(),
                    true
                )
                .unwrap()
            )
            .is_err());
    }

    #[test]
    fn 重开后只读核验原任务且任务丢失不改归属效果或再次发送() {
        use super::super::operation_ledger::ConnectionOperationLedger;
        use super::super::operation_recovery::ConnectionRecoveryOutcome;
        use super::super::operation_state::{EffectState, ExecutionState};
        let mut fixture = Fixture::new();
        fixture.callback_task();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let sent = fixture.start_task(&ledger, &grant, &association);
        let id = sent.identity().operation_id();
        drop(ledger);
        let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let original = reopened.get(id).unwrap().unwrap();
        assert_eq!(original.execution(), ExecutionState::Unknown);
        let permit = fixture.use_admission(&grant, &association, |request| {
            reopened
                .begin_recovery_query(id, original.revision(), request, &fixture.services())
                .unwrap()
        });
        assert_eq!(permit.remote(), original.remote().unwrap());
        assert!(permit.max_response_bytes() > 0);
        assert_eq!(permit.deadline_unix_ms(), NOW + 500);
        let remote = permit.remote().clone();
        reopened
            .finish_recovery_query(
                permit,
                &remote,
                ConnectionRecoveryOutcome::TaskMissing,
                12,
                NOW + 1,
                &fixture.audit,
            )
            .unwrap();
        assert_eq!(
            reopened.get(id).unwrap().unwrap(),
            original,
            "只读查询不得改写原未知终态或效果"
        );
        let view = reopened
            .recovery_for_owner(
                id,
                grant.id(),
                &fixture.request.owner,
                &fixture.store,
                &fixture.permissions,
            )
            .unwrap();
        assert_eq!(view.len(), 1);
        assert_eq!(
            view[0].outcome,
            Some(ConnectionRecoveryOutcome::TaskMissing)
        );
        assert_eq!(view[0].provenance, "adapter_readback");
        let mut wrong = fixture.request.owner.clone();
        wrong.session_id = "other-session".into();
        assert!(reopened
            .recovery_for_owner(id, grant.id(), &wrong, &fixture.store, &fixture.permissions)
            .is_err());
        let payload = fixture.payload(&grant);
        assert!(fixture
            .dispatch(&grant, &association, &reopened, &original, &payload)
            .is_err());
        assert_eq!(
            reopened.get(id).unwrap().unwrap().effect(),
            EffectState::Unknown
        );
        assert_eq!(reopened.resource_view(id).unwrap().unwrap().calls, 2);
        fixture.use_admission(&grant, &association, |request| {
            let expired = ConnectionGrantAdmission {
                now_ms: NOW + 500,
                ..*request
            };
            assert!(reopened
                .begin_recovery_query(id, original.revision(), &expired, &fixture.services())
                .is_err());
        });
    }

    #[test]
    fn 查询许可保持账本存活且进程丢失后保留未确认字节不重领原查询() {
        use super::super::operation_ledger::ConnectionOperationLedger;
        use super::super::operation_recovery::ConnectionRecoveryOutcome;
        use super::super::operation_state::ExecutionState;
        let mut fixture = Fixture::new();
        fixture.callback_task();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let sent = fixture.start_task(&ledger, &grant, &association);
        let id = sent.identity().operation_id();
        let permit = fixture.use_admission(&grant, &association, |request| {
            ledger
                .begin_recovery_query(id, sent.revision(), request, &fixture.services())
                .unwrap()
        });
        drop(ledger);
        let shared = ConnectionOperationLedger::open(&fixture.root).unwrap();
        assert_eq!(
            shared.get(id).unwrap().unwrap().execution(),
            ExecutionState::Queued,
            "活动查询句柄不能触发第二份恢复"
        );
        fixture.use_admission(&grant, &association, |request| {
            assert!(shared
                .begin_recovery_query(id, sent.revision(), request, &fixture.services())
                .is_err())
        });
        drop(shared);
        drop(permit);
        let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let original = reopened.get(id).unwrap().unwrap();
        let history = reopened
            .recovery_for_owner(
                id,
                grant.id(),
                &fixture.request.owner,
                &fixture.store,
                &fixture.permissions,
            )
            .unwrap();
        assert!(history[0].interrupted);
        assert!(history[0].outcome.is_none());
        let next = fixture.use_admission(&grant, &association, |request| {
            reopened
                .begin_recovery_query(id, original.revision(), request, &fixture.services())
                .unwrap()
        });
        let remote = next.remote().clone();
        reopened
            .finish_recovery_query(
                next,
                &remote,
                ConnectionRecoveryOutcome::Unavailable,
                0,
                NOW + 1,
                &fixture.audit,
            )
            .unwrap();
        let history = reopened
            .recovery_for_owner(
                id,
                grant.id(),
                &fixture.request.owner,
                &fixture.store,
                &fixture.permissions,
            )
            .unwrap();
        assert_eq!(history.len(), 2);
        assert_ne!(history[0].query_ref, history[1].query_ref);
        assert_eq!(
            reopened.resource_view(id).unwrap().unwrap().calls,
            3,
            "重开不能重置查询的根计数"
        );
    }

    #[test]
    fn 没有可靠任务协议未发送或权限已失效时恢复不能产生查询许可() {
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_state::{ExecutionState, HostChange, RemoteCorrelation};
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let payload = fixture.payload(&grant);
        let operation = ledger
            .prepare_outbound(
                association.clone(),
                &payload,
                None,
                OperationIntent {
                    deadline_unix_ms: NOW + 500,
                    budget_reservation_ref: "reservation-a".into(),
                },
            )
            .unwrap()
            .operation;
        let id = operation.identity().operation_id();
        fixture.use_admission(&grant, &association, |request| {
            assert!(ledger
                .begin_recovery_query(id, operation.revision(), request, &fixture.services())
                .is_err())
        });
        let queued = ledger
            .record_host(
                id,
                operation.revision(),
                HostChange::transition(ExecutionState::Queued),
            )
            .unwrap();
        let sent = fixture
            .dispatch(&grant, &association, &ledger, &queued, &payload)
            .unwrap();
        let remote =
            RemoteCorrelation::new(sent.identity(), "remote-a".into(), "task-a".into(), None)
                .unwrap();
        let bound = ledger
            .record_host(id, sent.revision(), HostChange::bind(remote))
            .unwrap();
        fixture.use_admission(&grant, &association, |request| {
            assert!(ledger
                .begin_recovery_query(id, bound.revision(), request, &fixture.services())
                .is_err())
        });
        assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 1);
        fixture
            .store
            .revoke(grant.id(), 1, &fixture.request.owner, NOW + 1)
            .unwrap();
        fixture.use_admission(&grant, &association, |request| {
            assert!(ledger
                .begin_recovery_query(id, bound.revision(), request, &fixture.services())
                .is_err())
        });
        assert!(ledger
            .recovery_for_owner(
                id,
                grant.id(),
                &fixture.request.owner,
                &fixture.store,
                &fixture.permissions
            )
            .unwrap()
            .is_empty());
    }

    #[test]
    fn 未发超时保留超时轴且监督器也是共享账本句柄() {
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_state::ExecutionState;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let payload = fixture.payload(&grant);
        let operation = ledger
            .prepare_outbound(
                association,
                &payload,
                None,
                OperationIntent {
                    deadline_unix_ms: NOW + 500,
                    budget_reservation_ref: "reservation-a".into(),
                },
            )
            .unwrap()
            .operation;
        assert_eq!(ledger.expire_due(NOW + 500).unwrap(), 1);
        let expired = ledger
            .get(operation.identity().operation_id())
            .unwrap()
            .unwrap();
        assert_eq!(expired.execution(), ExecutionState::TimedOut);
        assert!(expired.cancellation().local_stopped());

        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let sent = fixture.start_task(&ledger, &grant, &association);
        let id = sent.identity().operation_id();
        let control = ledger.supervise_local(id, NOW).unwrap();
        drop(ledger);
        let shared = ConnectionOperationLedger::open(&fixture.root).unwrap();
        assert_eq!(
            shared.get(id).unwrap().unwrap().execution(),
            ExecutionState::Queued
        );
        shared.close_root(&fixture.request.owner).unwrap();
        assert!(control.is_stopped());
    }

    #[test]
    fn 必需审计写入失败保持零发送且普通审计不含出站正文() {
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_state::{EffectState, ExecutionState, HostChange};
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let payload = fixture.payload(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = ledger
            .prepare_outbound(
                association.clone(),
                &payload,
                None,
                OperationIntent {
                    deadline_unix_ms: NOW + 500,
                    budget_reservation_ref: "reservation-a".into(),
                },
            )
            .unwrap()
            .operation;
        let queued = ledger
            .record_host(
                operation.identity().operation_id(),
                operation.revision(),
                HostChange::transition(ExecutionState::Queued),
            )
            .unwrap();
        let log = fixture
            .root
            .join("dispatch_audit")
            .join(format!("{}.jsonl", fixture.context.session_id));
        std::fs::create_dir_all(&log).unwrap();
        assert!(fixture
            .dispatch(&grant, &association, &ledger, &queued, &payload)
            .is_err());
        assert_eq!(
            ledger
                .get(operation.identity().operation_id())
                .unwrap()
                .unwrap()
                .effect(),
            EffectState::NotSent
        );
        let resources = ledger
            .resource_view(operation.identity().operation_id())
            .unwrap()
            .unwrap();
        assert!(!resources.slot_held);
        assert_eq!(resources.calls, 0);
        assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 0);
        std::fs::remove_dir(&log).unwrap();
        fixture
            .dispatch(&grant, &association, &ledger, &queued, &payload)
            .unwrap();
        let entries = fixture
            .audit
            .list_dispatch_audit(&fixture.context.session_id, 10)
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["commit"], "pending");
        assert_eq!(entries[0]["phase"], "dispatch_intent");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(!text.contains("doc-a"));
        assert!(!text.contains("fingerprint"));
        assert!(!text.contains("parameterTag"));
        assert!(text.contains(operation.identity().operation_id()));
    }

    #[test]
    fn 操作截止晚于原授权时拒绝发送而不让传输监督越过grant期限() {
        use super::super::operation_ledger::{ConnectionOperationLedger, OperationIntent};
        use super::super::operation_state::{EffectState, ExecutionState, HostChange};
        let mut fixture = Fixture::new();
        fixture.request.expires_at_ms = NOW + 250;
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let payload = fixture.payload(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = ledger
            .prepare_outbound(
                association.clone(),
                &payload,
                None,
                OperationIntent {
                    deadline_unix_ms: NOW + 500,
                    budget_reservation_ref: "reservation-a".into(),
                },
            )
            .unwrap()
            .operation;
        let queued = ledger
            .record_host(
                operation.identity().operation_id(),
                operation.revision(),
                HostChange::transition(ExecutionState::Queued),
            )
            .unwrap();
        assert!(fixture
            .dispatch(&grant, &association, &ledger, &queued, &payload)
            .is_err());
        assert_eq!(
            ledger
                .get(operation.identity().operation_id())
                .unwrap()
                .unwrap()
                .effect(),
            EffectState::NotSent
        );
        assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn http真实传输只发一次且202和完整正文不形成任务成功或释放远端槽() {
        use super::super::operation_state::{AcceptanceState, EffectState, ExecutionState};
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let router = axum::Router::new().route(
            "/",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                    let calls = handler_calls.clone();
                    async move {
                        assert_eq!(body, json!("doc-a"));
                        assert!(headers.contains_key("idempotency-key"));
                        assert_eq!(headers["idempotency-key"], headers["x-exm-operation-id"]);
                        assert_eq!(headers["x-exm-request-id"], "request-a");
                        calls.fetch_add(1, Ordering::SeqCst);
                        (
                            axum::http::StatusCode::ACCEPTED,
                            axum::Json(json!("queued")),
                        )
                    }
                },
            ),
        );
        let server = HttpServer::spawn(router).await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let id = queued.identity().operation_id();
        let response = fixture
            .run_http(&grant, &association, dispatch)
            .await
            .unwrap();
        assert_eq!(response.status(), 202);
        let received_at_ms = response.received_at_ms();
        let value: String = fixture.use_admission(&grant, &association, |request| {
            let current = ConnectionGrantAdmission {
                now_ms: received_at_ms,
                ..*request
            };
            response.decode_json(&current, &fixture.services()).unwrap()
        });
        assert_eq!(value, "queued");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let actual = ledger.get(id).unwrap().unwrap();
        assert_eq!(actual.execution(), ExecutionState::Queued);
        assert_eq!(actual.acceptance(), AcceptanceState::NotEvaluated);
        assert_eq!(actual.effect(), EffectState::Unknown);
        assert!(!actual.cancellation().local_stopped());
        let resources = ledger.resource_view(id).unwrap().unwrap();
        assert!(resources.slot_held);
        assert_eq!(resources.calls, 1);
        assert_eq!(resources.pending_response_reads, 0);
        assert_eq!(resources.pending_response_bytes, 0);
        assert_eq!(resources.transferred_bytes, 7 + 8);
        assert!(resources.remote_cost.is_none());
        assert!(fixture
            .dispatch(
                &grant,
                &association,
                &ledger,
                &queued,
                &fixture.payload(&grant)
            )
            .is_err());
        let audit = fixture
            .audit
            .list_dispatch_audit(&fixture.context.session_id, 10)
            .unwrap();
        assert!(audit
            .iter()
            .any(|entry| entry["phase"] == "http_readback" && entry["commit"] == "pending"));
        server.finish().await;
    }

    #[tokio::test]
    async fn http排队后来源失权会在实际发送前再次拒绝且丢弃许可不留可重发状态() {
        use super::super::operation_state::{EffectState, ExecutionState};
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let calls = handler_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!("unused"))
                }
            }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        fixture.permissions.allowed.store(false, Ordering::SeqCst);
        assert!(fixture
            .run_http(&grant, &association, dispatch)
            .await
            .is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let actual = ledger
            .get(queued.identity().operation_id())
            .unwrap()
            .unwrap();
        assert_eq!(actual.execution(), ExecutionState::Unknown);
        assert_eq!(actual.effect(), EffectState::Unknown);
        assert!(!actual.cancellation().local_stopped());

        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        drop(dispatch);
        assert_eq!(
            ledger
                .get(queued.identity().operation_id())
                .unwrap()
                .unwrap()
                .execution(),
            ExecutionState::Unknown
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        server.finish().await;
    }

    #[tokio::test]
    async fn http响应超限关闭同根准入并保留未确认费用与响应预留() {
        use super::super::operation_transport::ConnectionHttpFailure;
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(|| async { axum::Json(json!("x".repeat(256))) }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        assert_eq!(
            fixture.run_http(&grant, &association, dispatch).await.err(),
            Some(ConnectionHttpFailure::ResponseTooLarge)
        );
        let resources = ledger
            .resource_view(queued.identity().operation_id())
            .unwrap()
            .unwrap();
        assert!(resources.root_closed);
        assert!(resources.slot_held);
        assert!(resources.remote_cost.is_none());
        assert_eq!(resources.pending_response_reads, 1);
        assert_eq!(resources.pending_response_bytes, 128);
        assert_eq!(
            resources.transferred_bytes, 7,
            "未知读取不伪装已收到零字节或释放原预留"
        );
        let ledger_text =
            std::fs::read_to_string(fixture.root.join("connection_operations/ledger.json"))
                .unwrap();
        assert!(
            !ledger_text.contains(&"x".repeat(256)),
            "远端正文不能进账本"
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn http取消只停止本地等待不虚构远端已停或释放并发且不泄露正文() {
        use super::super::operation_state::{EffectState, RemoteCancellation};
        use super::super::operation_transport::ConnectionHttpFailure;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handler_entered = entered.clone();
        let handler_release = release.clone();
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let entered = handler_entered.clone();
                let release = handler_release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    axum::Json(json!("opaque-private-media-canary"))
                }
            }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let id = queued.identity().operation_id();
        let cancel = async {
            tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
                .await
                .unwrap();
            ledger
                .cancel_for_owner(
                    id,
                    grant.id(),
                    &fixture.request.owner,
                    &fixture.store,
                    &fixture.permissions,
                )
                .unwrap();
        };
        let (result, ()) = tokio::join!(fixture.run_http(&grant, &association, dispatch), cancel);
        assert_eq!(
            result.err(),
            Some(ConnectionHttpFailure::Stopped(
                super::super::operation_control::ConnectionStopReason::UserCancelled
            ))
        );
        let actual = ledger.get(id).unwrap().unwrap();
        assert_eq!(actual.effect(), EffectState::Unknown);
        assert!(!actual.cancellation().local_stopped());
        assert_eq!(
            actual.cancellation().remote(),
            RemoteCancellation::NotRequested
        );
        assert!(ledger.resource_view(id).unwrap().unwrap().slot_held);
        let audit = serde_json::to_string(
            &fixture
                .audit
                .list_dispatch_audit(&fixture.context.session_id, 10)
                .unwrap(),
        )
        .unwrap();
        assert!(!audit.contains("opaque-private-media-canary"));
        release.notify_one();
        server.finish().await;
    }

    #[tokio::test]
    async fn http完整回读后撤权不能交付正文且坏_json不能变成协议结果() {
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    "not-json opaque-secret-canary",
                )
            }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (_, _, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let response = fixture
            .run_http(&grant, &association, dispatch)
            .await
            .unwrap();
        let now_ms = response.received_at_ms();
        let error = fixture.use_admission(&grant, &association, |request| {
            let current = ConnectionGrantAdmission { now_ms, ..*request };
            response
                .decode_json::<String>(&current, &fixture.services())
                .unwrap_err()
        });
        assert!(!error.to_string().contains("opaque-secret-canary"));
        server.finish().await;

        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(|| async { axum::Json(json!("private-result")) }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (_, _, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let response = fixture
            .run_http(&grant, &association, dispatch)
            .await
            .unwrap();
        let now_ms = response.received_at_ms();
        fixture
            .store
            .revoke(grant.id(), 1, &fixture.request.owner, now_ms)
            .unwrap();
        fixture.use_admission(&grant, &association, |request| {
            let current = ConnectionGrantAdmission { now_ms, ..*request };
            assert!(response
                .decode_json::<String>(&current, &fixture.services())
                .is_err());
        });
        server.finish().await;
    }

    #[tokio::test]
    async fn http写后部分响应断连不重试且保留未知状态和未确认读取() {
        use super::super::operation_state::{EffectState, ExecutionState};
        use super::super::operation_transport::ConnectionHttpFailure;
        let mut fixture = Fixture::new();
        fixture.request.capability.id = "documents.write".into();
        fixture.set_effects(BTreeSet::from([CapabilityEffect::Write]));
        let document = fixture.root.join("reference-remote-document.json");
        let server_document = document.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let calls = handler_calls.clone();
                let document = server_document.clone();
                async move {
                    std::fs::write(document, br#"{"version":2,"body":"updated"}"#).unwrap();
                    calls.fetch_add(1, Ordering::SeqCst);
                    let chunks = futures_util::stream::iter([
                        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                            b"\"opaque-partial-secret",
                        )),
                        Err(std::io::Error::other("opaque-wire-error-canary")),
                    ]);
                    axum::response::Response::builder()
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .body(axum::body::Body::from_stream(chunks))
                        .unwrap()
                }
            }),
        ))
        .await;
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let id = queued.identity().operation_id();
        let error = fixture
            .run_http(&grant, &association, dispatch)
            .await
            .err()
            .unwrap();
        assert_eq!(error, ConnectionHttpFailure::Interrupted);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read_to_string(document).unwrap(),
            r#"{"version":2,"body":"updated"}"#
        );
        assert!(!error.to_string().contains("opaque-"));
        let actual = ledger.get(id).unwrap().unwrap();
        assert_eq!(actual.execution(), ExecutionState::Unknown);
        assert_eq!(actual.effect(), EffectState::Unknown);
        assert!(!actual.cancellation().local_stopped());
        let resources = ledger.resource_view(id).unwrap().unwrap();
        assert!(resources.slot_held);
        assert_eq!(resources.pending_response_reads, 1);
        assert_eq!(resources.pending_response_bytes, 128);
        assert!(resources.remote_cost.is_none());
        assert!(fixture
            .dispatch(
                &grant,
                &association,
                &ledger,
                &queued,
                &fixture.payload(&grant)
            )
            .is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.finish().await;
    }

    #[tokio::test]
    async fn http重定向和非_json响应不会成为额外调用或可交付正文() {
        use super::super::operation_transport::ConnectionHttpFailure;
        let followed = Arc::new(AtomicUsize::new(0));
        let destination_calls = followed.clone();
        let router = axum::Router::new()
            .route(
                "/",
                axum::routing::post(|| async { axum::response::Redirect::temporary("/forbidden") }),
            )
            .route(
                "/forbidden",
                axum::routing::post(move || {
                    let calls = destination_calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        axum::Json(json!("forbidden"))
                    }
                }),
            );
        let server = HttpServer::spawn(router).await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (_, _, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        assert_eq!(
            fixture.run_http(&grant, &association, dispatch).await.err(),
            Some(ConnectionHttpFailure::InvalidResponse)
        );
        assert_eq!(followed.load(Ordering::SeqCst), 0);
        server.finish().await;

        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(|| async { "opaque-nonjson-canary" }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (_, _, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let error = fixture
            .run_http(&grant, &association, dispatch)
            .await
            .err()
            .unwrap();
        assert_eq!(error, ConnectionHttpFailure::InvalidResponse);
        assert!(!error.to_string().contains("opaque-nonjson-canary"));
        server.finish().await;

        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::PARTIAL_CONTENT,
                    axum::Json(json!("incomplete")),
                )
            }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (_, _, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        assert_eq!(
            fixture.run_http(&grant, &association, dispatch).await.err(),
            Some(ConnectionHttpFailure::InvalidResponse)
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn http已批准动作排队后切换计划模式仍必须零发送() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let calls = handler_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!("unused"))
                }
            }),
        ))
        .await;
        let mut fixture = Fixture::new();
        fixture.set_effects(BTreeSet::from([CapabilityEffect::Write]));
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        crate::plan::set_plan_mode(&fixture.context.session_id, true);
        let result = fixture.run_http(&grant, &association, dispatch).await;
        crate::plan::set_plan_mode(&fixture.context.session_id, false);
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!ledger
            .get(queued.identity().operation_id())
            .unwrap()
            .unwrap()
            .is_success());
        assert_eq!(
            fixture.root_budget.calls.load(Ordering::SeqCst),
            1,
            "拒绝不是退回已消费额度并重领发送权"
        );
        server.finish().await;
    }

    #[tokio::test(start_paused = true)]
    async fn http排队耗时包含在原绝对截止中且过期不会刷新传输timeout() {
        use super::super::operation_state::ExecutionState;
        use super::super::operation_transport::ConnectionHttpFailure;
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let calls = handler_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!("unused"))
                }
            }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        tokio::time::advance(std::time::Duration::from_millis(5000)).await;
        assert_eq!(
            fixture.run_http(&grant, &association, dispatch).await.err(),
            Some(ConnectionHttpFailure::Stopped(
                super::super::operation_control::ConnectionStopReason::Deadline
            ))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let actual = ledger
            .get(queued.identity().operation_id())
            .unwrap()
            .unwrap();
        assert_eq!(actual.execution(), ExecutionState::TimedOut);
        assert!(!actual.cancellation().local_stopped());
        server.finish().await;
    }

    #[tokio::test]
    async fn http发送和交付都重新检查原根预算但不会重复扣除发送额度() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let calls = handler_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!("private-result"))
                }
            }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        fixture.root_budget.stopped.store(true, Ordering::SeqCst);
        assert!(fixture
            .run_http(&grant, &association, dispatch)
            .await
            .is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 1);
        assert!(
            ledger
                .resource_view(queued.identity().operation_id())
                .unwrap()
                .unwrap()
                .slot_held
        );

        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (_, _, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let response = fixture
            .run_http(&grant, &association, dispatch)
            .await
            .unwrap();
        let now_ms = response.received_at_ms();
        fixture.root_budget.stopped.store(true, Ordering::SeqCst);
        fixture.use_admission(&grant, &association, |request| {
            let current = ConnectionGrantAdmission { now_ms, ..*request };
            assert!(response
                .decode_json::<String>(&current, &fixture.services())
                .is_err());
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 1);
        let mut fixture = Fixture::new();
        fixture.context.budget.max_steps = 1;
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (_, _, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        fixture.context.budget.consumed_steps = 1;
        let response = fixture
            .run_http(&grant, &association, dispatch)
            .await
            .unwrap();
        let now_ms = response.received_at_ms();
        fixture.use_admission(&grant, &association, |request| {
            let current = ConnectionGrantAdmission { now_ms, ..*request };
            assert_eq!(
                response
                    .decode_json::<String>(&current, &fixture.services())
                    .unwrap(),
                "private-result"
            );
        });
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            fixture.root_budget.calls.load(Ordering::SeqCst),
            1,
            "已获准的最后一次发送/交付不要求再领取一个步骤"
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn http当前可信墙钟向前只缩短期限且回读时间不能退回原排队时间() {
        use super::super::operation_transport::ConnectionHttpFailure;
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let calls = handler_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!("readback"))
                }
            }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (_, _, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let response = fixture
            .run_http_at(&grant, &association, dispatch, NOW + 1000)
            .await
            .unwrap();
        assert!(response.received_at_ms() >= NOW + 1000);
        let now_ms = response.received_at_ms();
        fixture.use_admission(&grant, &association, |request| {
            let current = ConnectionGrantAdmission { now_ms, ..*request };
            assert_eq!(
                response
                    .decode_json::<String>(&current, &fixture.services())
                    .unwrap(),
                "readback"
            );
        });
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (_, _, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        assert_eq!(
            fixture
                .run_http_at(&grant, &association, dispatch, NOW + 5000)
                .await
                .err(),
            Some(ConnectionHttpFailure::Stopped(
                super::super::operation_control::ConnectionStopReason::Deadline
            ))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.finish().await;
    }

    #[tokio::test]
    async fn http真实回读后必需审计失败不交付正文或结算未确认预留() {
        use super::super::operation_transport::ConnectionHttpFailure;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handler_entered = entered.clone();
        let handler_release = release.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let entered = handler_entered.clone();
                let release = handler_release.clone();
                let calls = handler_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    entered.notify_one();
                    release.notified().await;
                    axum::Json(json!("opaque-private-readback-canary"))
                }
            }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let block_audit = async {
            tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
                .await
                .unwrap();
            let log = fixture
                .root
                .join("dispatch_audit")
                .join(format!("{}.jsonl", fixture.context.session_id));
            std::fs::rename(&log, log.with_extension("saved-jsonl")).unwrap();
            std::fs::create_dir(&log).unwrap();
            release.notify_one();
        };
        let (result, ()) = tokio::join!(
            fixture.run_http(&grant, &association, dispatch),
            block_audit
        );
        assert_eq!(
            result.err(),
            Some(ConnectionHttpFailure::StorageUnconfirmed)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let resources = ledger
            .resource_view(queued.identity().operation_id())
            .unwrap()
            .unwrap();
        assert_eq!(resources.pending_response_reads, 1);
        assert_eq!(resources.pending_response_bytes, 128);
        assert!(resources.slot_held);
        assert!(resources.remote_cost.is_none());
        let stored =
            std::fs::read_to_string(fixture.root.join("connection_operations/ledger.json"))
                .unwrap();
        assert!(!stored.contains("opaque-private-readback-canary"));
        assert!(!ledger
            .get(queued.identity().operation_id())
            .unwrap()
            .unwrap()
            .is_success());
        server.finish().await;
    }

    #[tokio::test]
    async fn http回读账本真实替换失败关闭句柄且重开保留未知并发与字节预留() {
        use super::super::operation_ledger::ConnectionOperationLedger;
        use super::super::operation_state::ExecutionState;
        use super::super::operation_transport::ConnectionHttpFailure;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handler_entered = entered.clone();
        let handler_release = release.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let server = HttpServer::spawn(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let entered = handler_entered.clone();
                let release = handler_release.clone();
                let calls = handler_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    entered.notify_one();
                    release.notified().await;
                    axum::Json(json!("readback"))
                }
            }),
        ))
        .await;
        let fixture = Fixture::new();
        let grant = fixture.grant();
        let association = fixture.association(&grant);
        let (ledger, queued, dispatch) = fixture.prepare_http(&grant, &association, server.address);
        let path = fixture.root.join("connection_operations/ledger.json");
        let backup = path.with_extension("saved-json");
        let block_ledger = async {
            tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
                .await
                .unwrap();
            std::fs::rename(&path, &backup).unwrap();
            std::fs::create_dir(&path).unwrap();
            release.notify_one();
        };
        let (result, ()) = tokio::join!(
            fixture.run_http(&grant, &association, dispatch),
            block_ledger
        );
        assert_eq!(
            result.err(),
            Some(ConnectionHttpFailure::StorageUnconfirmed)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(ledger.get(queued.identity().operation_id()).is_err());
        drop(ledger);
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let actual = reopened
            .get(queued.identity().operation_id())
            .unwrap()
            .unwrap();
        assert_eq!(actual.execution(), ExecutionState::Unknown);
        assert!(!actual.cancellation().local_stopped());
        let resources = reopened
            .resource_view(queued.identity().operation_id())
            .unwrap()
            .unwrap();
        assert!(resources.slot_held);
        assert_eq!(resources.pending_response_bytes, 128);
        assert_eq!(resources.pending_response_reads, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.finish().await;
    }
}
