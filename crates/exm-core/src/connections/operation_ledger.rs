//! 连接操作的单写者耐久账本；仅记录，不授权、不获取凭据、不建立网络或启动执行。
//!
//! 同进程同规范化 data root 共用锁。幂等索引、状态事件和发送意图在同一文档提交，
//! 确认耐久后才发布内存；任何写入不确定使当前句柄关闭，必须释放所有句柄再重开。
//! 不保证跨进程多写者/对抗受信目录回滚；不能导入另一个安装的活动账本。
//! 参数仅在内存中用于服务端 HMAC，不存原文；HMAC key/指纹没有公开 Serialize/Debug。
//! 当前没有连接执行 API：后续服务仍须在领取发送权前重验 grant/来源/审批/根预算。

#[cfg(all(test, unix))]
use super::operation_control::LocalConnectionControl;
use super::operation_control::{ConnectionStopReason, LocalStopRegistry};
#[cfg(all(test, unix))]
use super::operation_resources::{
    ConnectionActivity, ConnectionResourceReservation, ConnectionResourceView,
    ConnectionRootBudgetSource, ConnectionUsageReceipt,
};
use super::operation_resources::{ConnectionResourceRoot, ReservedConnectionResources};
#[cfg(all(test, unix))]
use super::operation_state::OperationRevision;
use super::operation_state::{
    ConnectionOperation, EffectState, ExecutionState, HostChange, OperationAssociation,
    OperationIdentity,
};
use super::registration_store::{ConnectionRegistrationStore, CredentialReference};
use crate::fsdb::FsDb;
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

const COLLECTION: &str = "connection_operations";
const DOCUMENT: &str = "ledger";
const SCHEMA_VERSION: u16 = 2;
const MAX_OPERATIONS: usize = 4096;
const MAX_DOCUMENT_BYTES: usize = 32 * 1024 * 1024;
// 参数仍仅用于内存 HMAC；须容纳能力有界正文的 JSON 转义，不保存正文或扩大 grant 上限。
const MAX_PARAMETER_BYTES: usize = super::capability::MAX_CAPABILITY_PAYLOAD_BYTES as usize;
type HmacSha256 = Hmac<Sha256>;

/// 既有根预算服务签发的预留引用及绝对截止，不是新的可重置预算器或授权。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OperationIntent {
    pub deadline_unix_ms: u64,
    pub budget_reservation_ref: String,
}
impl OperationIntent {
    fn validate(&self) -> Result<()> {
        ensure!(self.deadline_unix_ms > 0, "操作须有绝对截止时间");
        let reference = &self.budget_reservation_ref;
        ensure!(
            !reference.is_empty()
                && reference.len() <= 256
                && reference
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')),
            "需要有界非秘密预算预留引用"
        );
        Ok(())
    }
}

pub struct PreparedOperation {
    pub operation: ConnectionOperation,
    /// false 表示已有相同业务意图；调用者不能据此再发送。
    pub created: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredOperation {
    scope_tag: [u8; 32],
    parameter_tag: [u8; 32],
    intent: OperationIntent,
    // 使用纯状态模型的私有受信快照，不从 wire 反序列化宿主事实。
    state: Value,
    #[serde(default)]
    approval: Option<super::approval::ConnectionApprovalRecord>,
    #[serde(default)]
    resources: Option<ReservedConnectionResources>,
    #[serde(default)]
    stop_reason: Option<ConnectionStopReason>,
    #[serde(default)]
    callback: Option<super::operation_callbacks::CallbackRegistration>,
    #[serde(default)]
    recovery: Vec<super::operation_recovery::RecoveryAttempt>,
    #[serde(default)]
    document_result: Option<super::operation_results::DocumentResultRecord>,
    #[serde(default)]
    document_readback: Option<super::operation_results::DocumentReadbackLink>,
    #[serde(default)]
    document_verification: Option<super::operation_results::DocumentVerificationRecord>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LedgerDocument {
    schema_version: u16,
    instance_id: String,
    fingerprint_key: [u8; 32],
    operations: Vec<StoredOperation>,
    #[serde(default)]
    resource_roots: Vec<ConnectionResourceRoot>,
}
struct LedgerState {
    document: LedgerDocument,
    operations: Vec<ConnectionOperation>,
    unavailable: bool,
}
struct LedgerInner {
    db: FsDb,
    state: Mutex<LedgerState>,
    local_stops: LocalStopRegistry,
    #[cfg(all(test, unix))]
    fail_commit: Mutex<Option<TestCommitFailure>>,
}
static OPEN_LEDGERS: OnceLock<Mutex<HashMap<PathBuf, Weak<LedgerInner>>>> = OnceLock::new();

/// 本地受信服务；公开读取仍须由 Core/Gateway 的 owner ACL 过滤，不能直接映射路由。
#[derive(Clone)]
pub struct ConnectionOperationLedger {
    inner: Arc<LedgerInner>,
}

/// 仅由受信操作服务装配，来源权限、原根预算及必需审计没有默认放行替身。
#[cfg(all(test, unix))]
pub(crate) struct ConnectionOperationServices<'a> {
    pub grants: &'a super::authorization::ConnectionGrantStore,
    pub permissions: &'a dyn super::authorization::ConnectionPermissionSource,
    pub root_budget: &'a dyn ConnectionRootBudgetSource,
    pub audit: &'a crate::store::Store,
    pub admission: &'a dyn super::operation_admission::ConnectionAdmissionAuthority,
}
#[cfg(all(test, unix))]
impl ConnectionOperationServices<'_> {
    /// 所有执行侧路径使用同一准入；审批/登记/历史读取不通过本方法获得执行权。
    pub(super) fn with_admission<'a, T>(
        &self,
        request: &super::authorization::ConnectionGrantAdmission<'a>,
        action: super::adapter_registry::AdapterAction,
        admitted: impl FnOnce(
            super::capability::CapabilityAdmission<'a>,
            u64,
            super::authorization::ConnectionAdmissionWindow,
        ) -> Result<T>,
    ) -> Result<T> {
        self.with_admission_credential(request, action, None, admitted)
    }

    pub(super) fn with_transport_admission<'a, T>(
        &self,
        request: &super::authorization::ConnectionGrantAdmission<'a>,
        action: super::adapter_registry::AdapterAction,
        credential: Option<&CredentialReference>,
        admitted: impl FnOnce(
            super::capability::CapabilityAdmission<'a>,
            u64,
            super::authorization::ConnectionAdmissionWindow,
        ) -> Result<T>,
    ) -> Result<T> {
        self.with_admission_credential(request, action, Some(credential), admitted)
    }

    fn with_admission_credential<'a, T>(
        &self,
        request: &super::authorization::ConnectionGrantAdmission<'a>,
        action: super::adapter_registry::AdapterAction,
        credential: Option<Option<&CredentialReference>>,
        admitted: impl FnOnce(
            super::capability::CapabilityAdmission<'a>,
            u64,
            super::authorization::ConnectionAdmissionWindow,
        ) -> Result<T>,
    ) -> Result<T> {
        let checked_at = tokio::time::Instant::now();
        self.grants.with_admission_credential(
            request,
            self.permissions,
            credential,
            |admission, expires_at_ms| {
                let mut admission = Some(admission);
                let mut admitted = Some(admitted);
                let mut result = None;
                let mut invocations = 0usize;
                self.admission.with_current(
                    request,
                    action,
                    expires_at_ms,
                    checked_at,
                    &mut |deadline| {
                        invocations = invocations.saturating_add(1);
                        ensure!(invocations == 1, "准入 owner 不能重复调用同次提交");
                        let run = admitted.take().context("准入 owner 不能重复调用同次提交")?;
                        let current = admission.take().context("本次能力准入已消费")?;
                        let mut window = super::authorization::ConnectionAdmissionWindow::new(
                            request,
                            expires_at_ms,
                            checked_at,
                        )?;
                        window.tighten(deadline);
                        window.check()?;
                        result = Some(run(current, expires_at_ms, window.clone())?);
                        window.check()?;
                        Ok(())
                    },
                )?;
                ensure!(invocations == 1, "准入 owner 未恰好完成一次同步提交");
                result.context("准入 owner 未完成本次同步提交")
            },
        )
    }
}

/// 和发送 CAS 一次提交的响应预留；只能由一次性 HTTP 监督器持有。
#[cfg(all(test, unix))]
pub(super) struct ConnectionHttpAdmission {
    pub control: LocalConnectionControl,
    pub response_ref: String,
    pub max_response_bytes: u64,
    pub deadline_unix_ms: u64,
}

impl ConnectionOperationLedger {
    pub fn open(data_root: impl AsRef<Path>) -> Result<Self> {
        let db = FsDb::open(data_root)?;
        let root = db.root().canonicalize()?;
        let registrations = ConnectionRegistrationStore::open(&root)?;
        let instance_id = registrations.instance_id();
        let mut ledgers = OPEN_LEDGERS.get_or_init(Mutex::default).lock();
        ledgers.retain(|_, ledger| ledger.strong_count() > 0);
        if let Some(inner) = ledgers.get(&root).and_then(Weak::upgrade) {
            ensure!(
                !inner.state.lock().unavailable,
                "账本提交结果不确定，须释放句柄后重开核验"
            );
            return Ok(Self { inner });
        }
        let db = FsDb::open(&root)?;
        let path = root.join(COLLECTION).join(format!("{DOCUMENT}.json"));
        let document = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file() && metadata.len() <= MAX_DOCUMENT_BYTES as u64,
                    "操作账本不是有界普通文件"
                );
                let mut bytes = Vec::new();
                std::fs::File::open(&path)?
                    .take(MAX_DOCUMENT_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                ensure!(bytes.len() <= MAX_DOCUMENT_BYTES, "操作账本过大");
                serde_json::from_slice::<LedgerDocument>(&bytes)
                    .context("操作账本损坏，不能重置为空")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ensure!(
                    !root.join(COLLECTION).try_exists()?,
                    "操作账本文档缺失，不能重置幂等历史"
                );
                let mut entropy = Vec::with_capacity(64);
                for _ in 0..4 {
                    entropy.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
                }
                let document = LedgerDocument {
                    schema_version: SCHEMA_VERSION,
                    instance_id: instance_id.into(),
                    fingerprint_key: Sha256::digest(&entropy).into(),
                    operations: Vec::new(),
                    resource_roots: Vec::new(),
                };
                db.put_durable(COLLECTION, DOCUMENT, &document)?;
                document
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(
            matches!(document.schema_version, 1 | SCHEMA_VERSION)
                && document.instance_id == instance_id
                && document.fingerprint_key != [0; 32]
                && document.operations.len() <= MAX_OPERATIONS,
            "操作账本版本、安装身份或容量无效"
        );
        ensure!(
            document.schema_version == SCHEMA_VERSION
                || document
                    .operations
                    .iter()
                    .all(|entry| entry.document_result.is_none()
                        && entry.document_readback.is_none()
                        && entry.document_verification.is_none()),
            "旧账本版本不能夹带新结果或核验事实"
        );
        ensure!(
            document.resource_roots.len() <= super::operation_resources::MAX_ROOTS,
            "根资源记录达到上限"
        );
        let mut resource_root_ids = HashSet::new();
        for root in &document.resource_roots {
            root.validate()?;
            ensure!(
                resource_root_ids.insert(root.root_execution_id.clone()),
                "根资源记录重复"
            );
        }
        let mut operations = Vec::with_capacity(document.operations.len());
        let mut scopes = HashSet::new();
        let mut ids = HashSet::new();
        let mut reservation_refs = HashSet::new();
        let mut recovered = document.clone();
        let mut changed = recovered.schema_version != SCHEMA_VERSION;
        recovered.schema_version = SCHEMA_VERSION;
        for entry in &mut recovered.operations {
            entry.intent.validate()?;
            let bytes = serde_json::to_vec(&entry.state)?;
            let mut operation = ConnectionOperation::restore_trusted(instance_id, &bytes)?;
            ensure!(
                entry.recovery.len() <= super::operation_recovery::MAX_RECOVERY_ATTEMPTS,
                "操作核验记录过多"
            );
            let mut query_refs = HashSet::new();
            for attempt in &mut entry.recovery {
                attempt.validate()?;
                ensure!(
                    operation.remote().is_some()
                        && attempt.operation_revision <= operation.revision().get()
                        && attempt.deadline_unix_ms <= entry.intent.deadline_unix_ms
                        && query_refs.insert(&attempt.query_ref)
                        && entry.resources.as_ref().is_some_and(|resources| resources
                            .response_charges
                            .iter()
                            .any(|(id, _, actual)| id == &attempt.query_ref
                                && actual.is_some() == attempt.completed_at_ms.is_some())),
                    "操作核验与原关联、版本或响应预留不匹配"
                );
                // 旧进程已失去查询句柄：保留未确认读取的字节预留，不假定零传输。
                // 新的显式安全查询另记次数/预留，不重放该次查询的许可。
                if attempt.completed_at_ms.is_none() && !attempt.interrupted {
                    attempt.interrupted = true;
                    changed = true;
                }
            }
            if let Some(callback) = &mut entry.callback {
                callback.validate()?;
                ensure!(
                    operation.remote() == Some(&callback.remote)
                        && callback.expires_at_ms <= entry.intent.deadline_unix_ms,
                    "回调关联或截止不属于原操作"
                );
                // 恢复只读观察，不恢复活动票据；真正重连须重验后另发短期操作票据。
                if !callback.revoked {
                    callback.revoked = true;
                    changed = true;
                }
            }
            if let Some(resources) = &entry.resources {
                let root = document
                    .resource_roots
                    .iter()
                    .find(|root| root.root_execution_id == resources.root_execution_id)
                    .context("资源预留丢失原根执行")?;
                root.check_owner(operation.identity().association())?;
                resources.validate(&root.policy)?;
                ensure!(
                    resources.deadline_unix_ms == entry.intent.deadline_unix_ms
                        && resources.binding == operation.identity().association().binding
                        && resources.reservation_ref == entry.intent.budget_reservation_ref
                        && resources.reserved_at_ms >= root.created_at_ms
                        && reservation_refs.insert(resources.reservation_ref.clone())
                        && (!resources.released_not_sent
                            || operation.effect() == EffectState::NotSent)
                        && (!resources.slot_held || operation.effect() != EffectState::NotSent),
                    "账本资源预留与发送状态不符"
                );
                ensure!(
                    operation.effect() == EffectState::NotSent
                        || resources.slot_held
                        || operation.cancellation().remote()
                            == super::operation_state::RemoteCancellation::Confirmed
                        || entry
                            .document_result
                            .as_ref()
                            .is_some_and(|result| result.activity_completed),
                    "已发送操作缺少远端停止或同步完成证据，不能恢复为已释放并发槽"
                );
            }
            if let Some(approval) = &entry.approval {
                approval.action.validate()?;
                ensure!(
                    approval.action.operation_id == operation.identity().operation_id()
                        && &approval.action.association == operation.identity().association()
                        && approval.action.deadline_unix_ms == entry.intent.deadline_unix_ms
                        && approval.action.operation_revision <= operation.revision().get()
                        && (!approval.consumed
                            || (approval.decision
                                == super::approval::ConnectionApprovalDecision::Approved
                                && operation.effect() != EffectState::NotSent)),
                    "账本审批快照不匹配"
                );
            }
            let scope = scope_bytes(operation.identity().association())?;
            ensure!(
                verify_tag(
                    &document.fingerprint_key,
                    b"scope-v1",
                    &scope,
                    &entry.scope_tag
                ) && entry.parameter_tag != [0; 32]
                    && scopes.insert(entry.scope_tag)
                    && ids.insert(operation.identity().operation_id().to_owned()),
                "账本幂等索引或操作身份无效"
            );
            // 可能已发送的活动记录在进程重开后只能核验，不能重新领取发送权。
            if operation.effect() != EffectState::NotSent && !operation.admission_closed() {
                operation.record_host(
                    operation.revision(),
                    HostChange::transition(ExecutionState::Unknown),
                )?;
                entry.state = snapshot(&operation)?;
                changed = true;
            }
            operations.push(operation);
        }
        validate_document_records(&recovered, &operations)?;
        for (index, root) in recovered.resource_roots.iter().enumerate() {
            ensure!(
                check_root_cost(&recovered, index).is_ok() || root.closed,
                "超限费用记录没有关闭根准入"
            );
            let confirmed_response_bytes = recovered
                .operations
                .iter()
                .filter_map(|entry| entry.resources.as_ref())
                .filter(|resources| resources.root_execution_id == root.root_execution_id)
                .flat_map(|resources| &resources.response_charges)
                .filter_map(|(_, _, actual)| *actual)
                .try_fold(0u64, |total, bytes| {
                    total.checked_add(bytes).context("已确认响应累计溢出")
                })?;
            ensure!(
                root.transferred_bytes >= confirmed_response_bytes,
                "根传输计量少于已确认响应，不能重开后重用已花费额度"
            );
            ensure!(
                root.transferred_bytes
                    .checked_add(pending_response_bytes(&recovered, &root.root_execution_id)?)
                    .is_some_and(|bytes| bytes <= root.policy.max_transfer_bytes),
                "恢复后的响应预留超过根传输上限"
            );
        }
        if changed {
            db.put_durable(COLLECTION, DOCUMENT, &recovered)?;
        }
        let inner = Arc::new(LedgerInner {
            db,
            state: Mutex::new(LedgerState {
                document: recovered,
                operations,
                unavailable: false,
            }),
            local_stops: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(all(test, unix))]
            fail_commit: Mutex::new(None),
        });
        ledgers.insert(root, Arc::downgrade(&inner));
        Ok(Self { inner })
    }

    /// 停止/禁用既有资源不创建新的账本；文档缺失或损坏仍拒绝，不能当作没有活动。
    pub(crate) fn open_existing(data_root: impl AsRef<Path>) -> Result<Option<Self>> {
        if !data_root.as_ref().join(COLLECTION).try_exists()? {
            // 集合目录丢失不抹掉仍由传输/监督器持有的原写者；停止须使用原内存
            // 全量历史提交，不能把“盘上不存在”解释成没有活动而漏发撤权通知。
            let Some(ledgers) = OPEN_LEDGERS.get() else {
                return Ok(None);
            };
            let root = data_root.as_ref().canonicalize()?;
            let inner = { ledgers.lock().get(&root).and_then(Weak::upgrade) };
            let Some(inner) = inner else {
                return Ok(None);
            };
            ensure!(
                !inner.state.lock().unavailable,
                "活动账本不可用，停止结果未确认"
            );
            return Ok(Some(Self { inner }));
        }
        Self::open(data_root).map(Some)
    }

    /// 授权存储不确定时只通知本进程仍持有的监督器，不打开/创建/恢复任何文档。
    /// data_root 由 FsDb/授权 owner 传入规范化受信目录，不采纳外部回调中的路径。
    pub(crate) fn interrupt_live(data_root: &Path) {
        let Some(ledgers) = OPEN_LEDGERS.get() else {
            return;
        };
        let inner = { ledgers.lock().get(data_root).and_then(Weak::upgrade) };
        if let Some(inner) = inner {
            Self { inner }.signal_local_stops(None, ConnectionStopReason::Interrupted);
        }
    }

    /// effective_parameters 必须是宿主解析后的完整参数（不能先脱敏），但不含原始凭据。
    /// credential 只接受来源服务的类型化非秘密引用及 revision。返回 prepared 不授权发送。
    pub fn prepare(
        &self,
        association: OperationAssociation,
        effective_parameters: &Value,
        credential: Option<&CredentialReference>,
        intent: OperationIntent,
    ) -> Result<PreparedOperation> {
        intent.validate()?;
        let identity = OperationIdentity::new(association)?;
        if let Some(credential) = credential {
            ensure!(
                credential.source() == identity.association().binding.source(),
                "凭据引用来源与操作不符"
            );
        }
        let bytes = parameter_bytes(
            identity.association(),
            effective_parameters,
            credential,
            &intent,
        )?;
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本提交结果不确定，禁止新准入");
        ensure!(
            identity.association().binding.connection().instance_id() == state.document.instance_id,
            "不能跨实例登记操作"
        );
        let scope = scope_bytes(identity.association())?;
        let scope_tag = tag(&state.document.fingerprint_key, b"scope-v1", &scope)?;
        if let Some(index) = state
            .document
            .operations
            .iter()
            .position(|entry| entry.scope_tag == scope_tag)
        {
            let entry = &state.document.operations[index];
            ensure!(
                verify_tag(
                    &state.document.fingerprint_key,
                    b"parameters-v1",
                    &bytes,
                    &entry.parameter_tag
                ),
                "同幂等标识的有效参数冲突"
            );
            return Ok(PreparedOperation {
                operation: state.operations[index].clone(),
                created: false,
            });
        }
        ensure!(
            state.operations.len() < MAX_OPERATIONS,
            "操作账本达到上限，不能清理幂等历史后重发"
        );
        let operation = ConnectionOperation::prepared(identity);
        let mut next = state.document.clone();
        next.operations.push(StoredOperation {
            scope_tag,
            parameter_tag: tag(&state.document.fingerprint_key, b"parameters-v1", &bytes)?,
            intent,
            state: snapshot(&operation)?,
            approval: None,
            resources: None,
            stop_reason: None,
            callback: None,
            recovery: Vec::new(),
            document_result: None,
            document_readback: None,
            document_verification: None,
        });
        self.commit(&mut state, next)?;
        state.operations.push(operation.clone());
        Ok(PreparedOperation {
            operation,
            created: true,
        })
    }

    /// 软件/AI路径须以实际解析后的出站正文构建幂等意图，不能只对文档名或脱敏摘要取指纹。
    #[cfg(all(test, unix))]
    pub(crate) fn prepare_outbound(
        &self,
        association: OperationAssociation,
        payload: &super::outbound::OutboundPayload,
        credential: Option<&CredentialReference>,
        intent: OperationIntent,
    ) -> Result<PreparedOperation> {
        let parameters = payload.effective_parameters(&association)?;
        self.prepare(association, &parameters, credential, intent)
    }

    /// 内部读取不重新授予权限，也不发起恢复动作；ACL 在后续操作服务求交。
    pub fn get(&self, operation_id: &str) -> Result<Option<ConnectionOperation>> {
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本提交结果不确定，须重开核验");
        Ok(state
            .operations
            .iter()
            .find(|operation| operation.identity().operation_id() == operation_id)
            .cloned())
    }

    /// 即使 grant 已撤销/过期，原 owner 在当前来源 ACL 允许时仍可读历史；不恢复准入。
    #[cfg(all(test, unix))]
    pub(crate) fn get_for_owner(
        &self,
        operation_id: &str,
        grant_id: &str,
        owner: &super::authorization::ConnectionOperationOwner,
        grants: &super::authorization::ConnectionGrantStore,
        permissions: &dyn super::authorization::ConnectionPermissionSource,
    ) -> Result<Option<ConnectionOperation>> {
        let grant = grants.observe(grant_id, owner, permissions)?;
        let operation = self.get(operation_id)?;
        Ok(operation.filter(|operation| {
            let association = operation.identity().association();
            owner.matches(association)
                && association.binding == grant.request().binding
                && association.capability_id == grant.request().capability.id
                && association.capability_revision == grant.request().capability.revision
                && association.authorization_revision == format!("grant:{}:1", grant.id())
        }))
    }

    /// 和原业务意图共用耐久提交；重复登记不会刷新根期限、费用预留或计数。
    #[cfg(all(test, unix))]
    pub(crate) fn reserve_resources(
        &self,
        operation_id: &str,
        expected: OperationRevision,
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        reservation: &ConnectionResourceReservation<'_>,
        root_budget: &dyn ConnectionRootBudgetSource,
    ) -> Result<ConnectionResourceView> {
        root_budget.check_current(request.context)?;
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("连接操作不存在")?;
        let operation = &state.operations[index];
        ensure!(
            operation.revision() == expected
                && operation.identity().association() == request.association
                && request.owner.matches(request.association)
                && !operation.admission_closed()
                && operation.effect() == EffectState::NotSent,
            "只能为原未发送操作预留资源"
        );
        ensure!(
            request
                .snapshot
                .matches_binding(&request.association.binding)?
                && request.snapshot.descriptor().id == request.association.capability_id
                && request.snapshot.descriptor().revision
                    == request.association.capability_revision
                && reservation.max_response_bytes <= request.capability.limits.max_output_bytes
                && reservation.max_concurrency <= request.capability.limits.max_concurrency,
            "资源限制超过本次能力准入"
        );
        let entry = &state.document.operations[index];
        let resources = ReservedConnectionResources::new(
            request.association,
            entry.intent.budget_reservation_ref.clone(),
            entry.intent.deadline_unix_ms,
            reservation,
            request.now_ms,
        )?;
        let mut next = state.document.clone();
        let root_index = match next
            .resource_roots
            .iter()
            .position(|root| root.root_execution_id == request.association.root_execution_id)
        {
            Some(index) => index,
            None => {
                ensure!(
                    next.resource_roots.len() < super::operation_resources::MAX_ROOTS,
                    "根资源历史已满，不能重置旧预算"
                );
                next.resource_roots.push(ConnectionResourceRoot::new(
                    request.association,
                    reservation.policy.clone(),
                    request.now_ms,
                )?);
                next.resource_roots.len() - 1
            }
        };
        let root = &next.resource_roots[root_index];
        root.check_owner(request.association)?;
        ensure!(
            root.policy == *reservation.policy
                && !root.closed
                && request.now_ms < root.policy.deadline_unix_ms,
            "根资源限制变化、已停止或过期，不能重置原预算"
        );
        if let Some(old) = &entry.resources {
            ensure!(
                old.reservation_ref == resources.reservation_ref
                    && old.root_execution_id == resources.root_execution_id
                    && old.deadline_unix_ms == resources.deadline_unix_ms
                    && old.max_response_bytes == resources.max_response_bytes
                    && old.max_concurrency == resources.max_concurrency
                    && old.cost_upper_bound == resources.cost_upper_bound
                    && old.hard_cost_limit == resources.hard_cost_limit
                    && !old.released_not_sent,
                "原资源预留冲突"
            );
            return Ok(old.view(root));
        }
        ensure!(
            next.operations
                .iter()
                .enumerate()
                .all(|(other_index, other)| other_index == index
                    || other.intent.budget_reservation_ref != resources.reservation_ref),
            "预算预留引用不能绑定多个意图"
        );
        next.operations[index].resources = Some(resources);
        check_root_cost(&next, root_index)?;
        let view = next.operations[index]
            .resources
            .as_ref()
            .context("预留缺失")?
            .view(&next.resource_roots[root_index]);
        self.commit(&mut state, next)?;
        Ok(view)
    }

    /// 所有真实只读状态/核验重试及协调都走同一个根预算；此方法本身不会发网络。
    /// 非只读重放仍须被操作服务禁止，消费 Retry 额度不构成第二次发送许可。
    #[cfg(all(test, unix))]
    pub(crate) fn consume_activity(
        &self,
        operation_id: &str,
        activity: ConnectionActivity,
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        root_budget: &dyn ConnectionRootBudgetSource,
        outbound_bytes: u64,
    ) -> Result<ConnectionResourceView> {
        ensure!(
            !matches!(
                activity,
                ConnectionActivity::Invoke | ConnectionActivity::Cancel
            ),
            "初次发送或取消只能通过对应的一次性发送/安全回收 CAS"
        );
        root_budget.check_current(request.context)?;
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("连接操作不存在")?;
        ensure!(
            state.operations[index].identity().association() == request.association,
            "活动不属于原执行"
        );
        ensure!(
            state.operations[index].effect() != EffectState::NotSent,
            "未发送意图不能领取后续通信额度"
        );
        ensure!(
            !state.operations[index].admission_closed()
                || matches!(
                    activity,
                    ConnectionActivity::Verify | ConnectionActivity::Cancel
                ),
            "终态不能准入后续业务动作"
        );
        let mut next = state.document.clone();
        let root_index =
            charge_resource_activity(&mut next, index, activity, outbound_bytes, request.now_ms)?;
        root_budget.consume(request.context)?;
        let view = next.operations[index]
            .resources
            .as_ref()
            .context("资源缺失")?
            .view(&next.resource_roots[root_index]);
        self.commit(&mut state, next)?;
        Ok(view)
    }

    /// 回执只能由认证回调或原计量 owner 构造；重复只返回 false，不双重释放预留。
    /// 超出根限额的实际费用仍耐久保留，并关闭后续准入，不能靠返回错误抹掉费用。
    #[cfg(all(test, unix))]
    pub(crate) fn settle_usage(
        &self,
        operation_id: &str,
        receipt: ConnectionUsageReceipt,
    ) -> Result<bool> {
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("连接操作不存在")?;
        ensure!(
            state.operations[index].effect() != EffectState::NotSent,
            "尚未发送不能产生远端费用"
        );
        let mut next = state.document.clone();
        let resources = next.operations[index]
            .resources
            .as_mut()
            .context("连接操作没有费用预留")?;
        if !resources.settle(receipt)? {
            return Ok(false);
        }
        let root_index = next
            .resource_roots
            .iter()
            .position(|root| root.root_execution_id == resources.root_execution_id)
            .context("根资源不存在")?;
        let overrun = check_root_cost(&next, root_index).is_err();
        let root_execution_id = next.resource_roots[root_index].root_execution_id.clone();
        if overrun {
            next.resource_roots[root_index].closed = true;
        }
        self.commit(&mut state, next)?;
        drop(state);
        if overrun {
            self.close_matching(ConnectionStopReason::BudgetExceeded, |operation| {
                operation.identity().association().root_execution_id == root_execution_id
            })?;
        }
        Ok(true)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn resource_view(
        &self,
        operation_id: &str,
    ) -> Result<Option<ConnectionResourceView>> {
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let Some(entry) = state
            .document
            .operations
            .iter()
            .zip(&state.operations)
            .find(|(_, operation)| operation.identity().operation_id() == operation_id)
            .map(|(entry, _)| entry)
        else {
            return Ok(None);
        };
        let Some(resources) = &entry.resources else {
            return Ok(None);
        };
        let root = state
            .document
            .resource_roots
            .iter()
            .find(|root| root.root_execution_id == resources.root_execution_id)
            .context("根资源不存在")?;
        let mut view = resources.view(root);
        view.remote_activity_completed = entry
            .document_result
            .as_ref()
            .is_some_and(|result| result.activity_completed);
        Ok(Some(view))
    }

    /// 仍须原 grant/来源/当前工具面有效，并消费原根预算和绝对截止；过期或失权后
    /// 只能读本地历史，不能借“恢复”创建新根、新任务或重发有副作用请求。
    #[cfg(all(test, unix))]
    pub(crate) fn begin_recovery_query(
        &self,
        operation_id: &str,
        expected: OperationRevision,
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<super::operation_recovery::ConnectionRecoveryPermit> {
        use super::operation_recovery::{
            ConnectionRecoveryPermit, RecoveryAttempt, MAX_RECOVERY_ATTEMPTS,
        };
        services.with_admission(request, super::adapter_registry::AdapterAction::Status, |_, grant_expires_at_ms, mut window| {
            services.root_budget.check_current(request.context)?;
            window.tighten_unix_ms(request.snapshot.verified_guarantee_expires_at_ms(
                super::capability::CapabilityGuarantee::TaskLifecycle, request.now_ms)
                .context("没有已验证的可靠任务查询协议，恢复仅保留本地观察")?)?;
            let mut state = self.inner.state.lock(); ensure!(!state.unavailable, "账本不可用");
            let index = state.operations.iter().position(|operation| operation.identity().operation_id() == operation_id).context("操作不存在")?;
            let operation = &state.operations[index];
            ensure!(operation.revision() == expected && operation.identity().association() == request.association
                && operation.effect() != EffectState::NotSent, "仅核验原已可能发送的操作，不启动未发送意图");
            let remote = operation.remote().context("远端关联缺失，禁止按标题、提示词或旧会话猜测")?.clone();
            let entry = &state.document.operations[index];
            window.tighten_unix_ms(entry.intent.deadline_unix_ms)?;
            let now_ms = window.now_ms()?;
            ensure!(entry.intent.deadline_unix_ms <= grant_expires_at_ms, "核验截止超过原 grant，不能恢复其执行租约");
            ensure!(entry.recovery.len() < MAX_RECOVERY_ATTEMPTS && entry.recovery.iter().all(|attempt| attempt.completed_at_ms.is_some() || attempt.interrupted),
                "已有未确认查询或核验次数耗尽，不能并发重放原查询");
            let query_ref = uuid::Uuid::new_v4().to_string();
            let mut next = state.document.clone();
            charge_resource_activity(&mut next, index, ConnectionActivity::Verify, serde_json::to_vec(&remote)?.len() as u64, now_ms)?;
            let max_response_bytes = reserve_response_in_document(&mut next, index, &query_ref)?;
            let deadline_unix_ms = entry.intent.deadline_unix_ms;
            let control = LocalConnectionControl::register_activity(self.clone(), self.inner.local_stops.clone(),
                operation_id.into(), query_ref.clone(), &request.association.session_id, deadline_unix_ms, now_ms)?;
            next.operations[index].recovery.push(RecoveryAttempt { query_ref: query_ref.clone(), operation_revision: expected.get(),
                requested_at_ms: request.now_ms, deadline_unix_ms, completed_at_ms: None, interrupted: false, outcome: None });
            audit_pending(services.audit, &next, index, operation,
                super::operation_observation::ConnectionAuditPhase::RecoveryIntent)?;
            window.check()?;
            services.root_budget.consume(request.context)?;
            self.commit(&mut state, next)?;
            // 先释放账本锁，再建立 RAII 查询许可。最终窗口/根重检失败也须中断已提交
            // 的本次领取；不能留下没有监督器、却永久阻挡后续显式查询的活动记录。
            drop(state);
            let permit = ConnectionRecoveryPermit { _ledger: self.clone(), operation_id: operation_id.into(), query_ref, remote,
                deadline_unix_ms, query_deadline: window.deadline(), max_response_bytes, control, resolved: false };
            window.check()?;
            services.root_budget.check_dispatched(request.context)?;
            Ok(permit)
        })
    }

    /// 受信适配器完成有界读取后消费许可；迟到核验只补原操作记录，绝不复活原状态。
    /// 回执无法确认时 pending 保留，重开不返回第二份相同查询许可。
    #[cfg(all(test, unix))]
    pub(crate) fn finish_recovery_query(
        &self,
        mut permit: super::operation_recovery::ConnectionRecoveryPermit,
        remote: &super::operation_state::RemoteCorrelation,
        outcome: super::operation_recovery::ConnectionRecoveryOutcome,
        response_bytes: u64,
        now_ms: u64,
        audit: &crate::store::Store,
    ) -> Result<super::operation_recovery::ConnectionRecoveryPermit> {
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == permit.operation_id)
            .context("操作不存在")?;
        ensure!(
            state.operations[index].remote() == Some(remote) && remote == &permit.remote,
            "核验回读不属于原远端任务"
        );
        let mut next = state.document.clone();
        let attempt = next.operations[index]
            .recovery
            .iter_mut()
            .find(|attempt| attempt.query_ref == permit.query_ref)
            .context("查询许可不存在")?;
        ensure!(
            attempt.completed_at_ms.is_none()
                && !attempt.interrupted
                && now_ms >= attempt.requested_at_ms
                && attempt.deadline_unix_ms == permit.deadline_unix_ms
                && response_bytes <= permit.max_response_bytes,
            "查询许可已消费、时钟无效或响应超限"
        );
        attempt.completed_at_ms = Some(now_ms);
        attempt.outcome = Some(outcome);
        account_response_in_document(&mut next, index, &permit.query_ref, response_bytes)?;
        audit_pending(
            audit,
            &next,
            index,
            &state.operations[index],
            super::operation_observation::ConnectionAuditPhase::RecoveryReadback,
        )?;
        self.commit(&mut state, next)?;
        permit.resolved = true;
        // 实际回读先保存，但本地监督器须保持到最终交付重检之后；计量完成不是撤权
        // 或后续停止通知的豁免。返回许可已消费，不能再次读取或改写本次回执。
        Ok(permit)
    }

    /// 丢弃/断连只标记这次查询中断，保留未确认响应字节、原业务效果、槽及费用。
    /// 新显式查询另计数，不重新签发原 query_ref，也不需要伪造进程重启。
    #[cfg(all(test, unix))]
    pub(super) fn interrupt_recovery_query(
        &self,
        operation_id: &str,
        query_ref: &str,
    ) -> Result<()> {
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用，查询中断未确认");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("查询原操作不存在")?;
        let attempt = state.document.operations[index]
            .recovery
            .iter()
            .find(|attempt| attempt.query_ref == query_ref)
            .context("查询领取不存在")?;
        if attempt.completed_at_ms.is_some() || attempt.interrupted {
            return Ok(());
        }
        let mut next = state.document.clone();
        next.operations[index]
            .recovery
            .iter_mut()
            .find(|attempt| attempt.query_ref == query_ref)
            .context("查询领取不存在")?
            .interrupted = true;
        self.commit(&mut state, next)
    }

    #[cfg(all(test, unix))]
    pub(super) fn check_recovery_query_current(
        &self,
        permit: &super::operation_recovery::ConnectionRecoveryPermit,
        request: &super::authorization::ConnectionGrantAdmission<'_>,
    ) -> Result<()> {
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == permit.operation_id)
            .context("原查询操作不存在")?;
        let operation = &state.operations[index];
        let entry = &state.document.operations[index];
        let attempt = entry
            .recovery
            .iter()
            .find(|attempt| attempt.query_ref == permit.query_ref)
            .context("原查询不存在")?;
        let resources = entry.resources.as_ref().context("原查询资源不存在")?;
        let root = state
            .document
            .resource_roots
            .iter()
            .find(|root| root.root_execution_id == resources.root_execution_id)
            .context("原查询根执行不存在")?;
        ensure!(
            operation.identity().association() == request.association
                && operation.remote() == Some(&permit.remote)
                && !root.closed
                && attempt.completed_at_ms.is_some() == permit.resolved
                && !attempt.interrupted
                && attempt.deadline_unix_ms == permit.deadline_unix_ms
                && request.now_ms < attempt.deadline_unix_ms
                && tokio::time::Instant::now() < permit.query_deadline()
                && !permit.control.is_stopped(),
            "原查询已停止、过期或不是当前原任务"
        );
        Ok(())
    }

    #[cfg(all(test, unix))]
    pub(crate) fn recovery_for_owner(
        &self,
        operation_id: &str,
        grant_id: &str,
        owner: &super::authorization::ConnectionOperationOwner,
        grants: &super::authorization::ConnectionGrantStore,
        permissions: &dyn super::authorization::ConnectionPermissionSource,
    ) -> Result<Vec<super::operation_recovery::ConnectionRecoveryView>> {
        self.get_for_owner(operation_id, grant_id, owner, grants, permissions)?
            .context("操作不存在或不可访问")?;
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("操作不存在")?;
        Ok(state.document.operations[index]
            .recovery
            .iter()
            .map(|attempt| attempt.view())
            .collect())
    }

    /// 原适配器以宿主生成的响应 ID 计量已受限读取的实际字节；重复确认不重复记账。
    /// 先用 reserve_response_bytes 限制流式读取，不允许先完整缓存未知大小响应。
    #[cfg(all(test, unix))]
    pub(crate) fn account_response(
        &self,
        operation_id: &str,
        response_ref: &str,
        bytes: u64,
    ) -> Result<bool> {
        ensure!(
            !response_ref.is_empty()
                && response_ref.len() <= 128
                && response_ref
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)),
            "响应计量引用无效"
        );
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("连接操作不存在")?;
        ensure!(
            state.operations[index].effect() != EffectState::NotSent,
            "未发送操作不能记远端响应"
        );
        let mut next = state.document.clone();
        ensure!(
            !next.operations[index]
                .recovery
                .iter()
                .any(|attempt| attempt.query_ref == response_ref),
            "恢复读取须原子完成核验记录及响应计量"
        );
        if !account_response_in_document(&mut next, index, response_ref, bytes)? {
            return Ok(false);
        }
        self.commit(&mut state, next)?;
        Ok(true)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn reserve_response_bytes(
        &self,
        operation_id: &str,
        response_ref: &str,
    ) -> Result<u64> {
        ensure!(
            !response_ref.is_empty()
                && response_ref.len() <= 128
                && response_ref
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)),
            "响应计量引用无效"
        );
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("连接操作不存在")?;
        let mut next = state.document.clone();
        let limit = reserve_response_in_document(&mut next, index, response_ref)?;
        self.commit(&mut state, next)?;
        Ok(limit)
    }

    /// 精确 owner 的停止仍使用当前历史访问 ACL；失效 grant 不妨碍原 owner 停止。
    #[cfg(all(test, unix))]
    pub(crate) fn cancel_for_owner(
        &self,
        operation_id: &str,
        grant_id: &str,
        owner: &super::authorization::ConnectionOperationOwner,
        grants: &super::authorization::ConnectionGrantStore,
        permissions: &dyn super::authorization::ConnectionPermissionSource,
    ) -> Result<ConnectionOperation> {
        self.get_for_owner(operation_id, grant_id, owner, grants, permissions)?
            .context("操作不存在或不可访问")?;
        self.close_matching(ConnectionStopReason::UserCancelled, |operation| {
            operation.identity().operation_id() == operation_id
        })?;
        self.get(operation_id)?.context("操作不存在")
    }

    #[cfg(all(test, unix))]
    pub(crate) fn close_for_grant(
        &self,
        grant: &super::authorization::ConnectionGrant,
    ) -> Result<usize> {
        let revision = format!("grant:{}:1", grant.id());
        self.close_matching(ConnectionStopReason::GrantRevoked, |operation| {
            let association = operation.identity().association();
            association.authorization_revision == revision
                && grant.request().owner.matches(association)
                && association.binding == grant.request().binding
        })
    }

    pub(crate) fn close_for_connection(
        &self,
        connection: &super::identity::ConnectionRef,
    ) -> Result<usize> {
        self.close_matching(ConnectionStopReason::SourceDisabled, |operation| {
            operation.identity().association().binding.connection() == connection
        })
    }

    /// 全局新操作开关关闭只终止既有活动；不建立新账本，不清除事实/预留或签发取消权。
    pub(crate) fn close_for_configuration(&self) -> Result<usize> {
        self.close_matching(ConnectionStopReason::ConfigurationDisabled, |_| true)
    }

    /// 只由已有认证会话/根停止入口调用，不从外部正文采纳 sessionId。
    pub(crate) fn close_session(&self, session_id: &str) -> Result<usize> {
        self.close_matching(ConnectionStopReason::RootCancelled, |operation| {
            operation.identity().association().session_id == session_id
        })
    }

    #[cfg(all(test, unix))]
    pub(crate) fn close_root(
        &self,
        owner: &super::authorization::ConnectionOperationOwner,
    ) -> Result<usize> {
        owner.validate()?;
        self.close_matching(ConnectionStopReason::RootCancelled, |operation| {
            let association = operation.identity().association();
            association.root_execution_id == owner.root_execution_id
                && association.session_id == owner.session_id
                && association.actor_ref == owner.actor_ref
                && association.project_id == owner.project_id
        })
    }

    #[cfg(all(test, unix))]
    pub(crate) fn expire_due(&self, now_ms: u64) -> Result<usize> {
        ensure!(now_ms > 0, "过期检查时钟无效");
        let due = {
            let state = self.inner.state.lock();
            ensure!(!state.unavailable, "账本不可用");
            state
                .document
                .operations
                .iter()
                .zip(&state.operations)
                .filter(|(entry, _)| {
                    entry.stop_reason.is_none() && now_ms >= entry.intent.deadline_unix_ms
                })
                .map(|(_, operation)| operation.identity().operation_id().to_owned())
                .collect::<HashSet<_>>()
        };
        self.close_matching(ConnectionStopReason::Deadline, |operation| {
            due.contains(operation.identity().operation_id())
        })
    }

    fn close_matching(
        &self,
        reason: ConnectionStopReason,
        matches: impl Fn(&ConnectionOperation) -> bool,
    ) -> Result<usize> {
        use super::operation_state::{CancellationUpdate, EvidenceProvenance, HostEvidenceRef};
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用，停止结果未确认");
        let mut next = state.document.clone();
        let mut operations = state.operations.clone();
        let mut stopped = Vec::new();
        let mut affected = Vec::new();
        let mut root_changed = false;
        for (index, operation) in operations.iter_mut().enumerate() {
            if !matches(operation) {
                continue;
            }
            affected.push(operation.identity().operation_id().to_owned());
            if matches!(
                reason,
                ConnectionStopReason::RootCancelled | ConnectionStopReason::BudgetExceeded
            ) {
                if let Some(root) = next.resource_roots.iter_mut().find(|root| {
                    root.root_execution_id == operation.identity().association().root_execution_id
                }) {
                    root_changed |= !root.closed;
                    root.closed = true;
                }
            }
            if next.operations[index].stop_reason.is_some() {
                continue;
            }
            if !operation.admission_closed() {
                let execution = match reason {
                    ConnectionStopReason::Deadline => ExecutionState::TimedOut,
                    ConnectionStopReason::Interrupted => ExecutionState::Unknown,
                    _ => ExecutionState::Cancelled,
                };
                if let Err(error) =
                    operation.record_host(operation.revision(), HostChange::transition(execution))
                {
                    state.unavailable = true;
                    self.signal_local_stops(None, ConnectionStopReason::Interrupted);
                    return Err(error);
                }
            }
            // 先保留实际超时/取消终态，再补未发送时可证明的本地停止；已发送只通知
            // 监督器，不能冒充进程树/传输已回收。后者须 acknowledge_local_stop。
            if operation.effect() == EffectState::NotSent
                && !operation.cancellation().local_stopped()
            {
                let evidence = HostEvidenceRef::new(
                    operation.identity(),
                    format!("connection-stop:{}", uuid::Uuid::new_v4()),
                    EvidenceProvenance::HostVerification,
                )?;
                let result = operation.record_host(
                    operation.revision(),
                    HostChange::cancel(CancellationUpdate::LocalStopped, evidence),
                );
                if let Err(error) = result {
                    state.unavailable = true;
                    self.signal_local_stops(None, ConnectionStopReason::Interrupted);
                    return Err(error);
                }
            }
            next.operations[index].state = snapshot(operation)?;
            next.operations[index].stop_reason = Some(reason);
            if let Some(callback) = &mut next.operations[index].callback {
                callback.revoked = true;
            }
            if let Some(approval) = &mut next.operations[index].approval {
                if approval.decision == super::approval::ConnectionApprovalDecision::Pending {
                    approval.decision = super::approval::ConnectionApprovalDecision::Denied;
                }
            }
            if operation.effect() == EffectState::NotSent {
                if let Some(resources) = &mut next.operations[index].resources {
                    resources.released_not_sent = true;
                }
            }
            stopped.push(operation.identity().operation_id().to_owned());
        }
        if stopped.is_empty() && !root_changed {
            self.signal_local_stops(Some(&affected), reason);
            return Ok(0);
        }
        if let Err(error) = self.commit(&mut state, next) {
            state.unavailable = true;
            self.signal_local_stops(None, ConnectionStopReason::Interrupted);
            return Err(error);
        }
        state.operations = operations;
        self.signal_local_stops(Some(&affected), reason);
        Ok(stopped.len())
    }

    fn signal_local_stops(&self, operation_ids: Option<&[String]>, reason: ConnectionStopReason) {
        for registration in self.inner.local_stops.lock().values() {
            if operation_ids.is_none_or(|ids| ids.contains(&registration.operation_id)) {
                registration.sender.send_if_modified(|current| {
                    if current.is_some() {
                        false
                    } else {
                        *current = Some(reason);
                        true
                    }
                });
            }
        }
    }

    /// 原受信传输只关闭已绑定的这次操作；无外部路由，也不接受另选目标。
    #[cfg(all(test, unix))]
    pub(super) fn close_transport(
        &self,
        operation_id: &str,
        reason: ConnectionStopReason,
    ) -> Result<()> {
        let original = self.get(operation_id)?.context("原传输操作不存在")?;
        let owner = original.identity().association();
        self.close_matching(reason, |operation| {
            let association = operation.identity().association();
            if reason == ConnectionStopReason::BudgetExceeded {
                association.root_execution_id == owner.root_execution_id
                    && association.actor_ref == owner.actor_ref
                    && association.project_id == owner.project_id
                    && association.session_id == owner.session_id
            } else {
                operation.identity().operation_id() == operation_id
            }
        })?;
        Ok(())
    }

    /// 构建请求前只读取原截止；发送 CAS 仍会重新检查同一个 revision/完整关联。
    #[cfg(all(test, unix))]
    pub(super) fn http_dispatch_deadline(
        &self,
        target: (&str, OperationRevision),
        association: &OperationAssociation,
    ) -> Result<u64> {
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == target.0)
            .context("操作不存在或不可访问")?;
        ensure!(
            state.operations[index].revision() == target.1
                && state.operations[index].identity().association() == association,
            "请求不是原操作快照"
        );
        Ok(state.document.operations[index].intent.deadline_unix_ms)
    }

    /// 发送许可可能排队；真正执行前由授权同步段重新检查，不二次消费已领取的额度。
    #[cfg(all(test, unix))]
    pub(super) fn check_http_dispatch_current(
        &self,
        operation_id: &str,
        response_ref: &str,
        request: &super::authorization::ConnectionGrantAdmission<'_>,
    ) -> Result<()> {
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("原传输操作不存在")?;
        let operation = &state.operations[index];
        let entry = &state.document.operations[index];
        let resources = entry.resources.as_ref().context("原传输资源缺失")?;
        let root = state
            .document
            .resource_roots
            .iter()
            .find(|root| root.root_execution_id == resources.root_execution_id)
            .context("原根资源缺失")?;
        ensure!(
            operation.identity().association() == request.association
                && !operation.admission_closed()
                && entry.stop_reason.is_none()
                && operation.effect() != EffectState::NotSent
                && !root.closed
                && request.now_ms < entry.intent.deadline_unix_ms
                && resources.slot_held
                && resources
                    .response_charges
                    .iter()
                    .any(|(id, _, actual)| id == response_ref && actual.is_none()),
            "原 HTTP 发送许可已停止、过期或消费，不能发送"
        );
        // 已领取不等于已发送。最终准入收窄时，不能继续沿用排队时较大的并发票据；
        // 未知活动仍持槽，拒绝不退预留、不以本地停止猜测远端已归零。
        ensure!(
            resources.max_concurrency <= request.capability.limits.max_concurrency,
            "原 HTTP 许可超过当前较紧并发限制，未发送且不自动重新领取"
        );
        let active = state
            .document
            .operations
            .iter()
            .filter_map(|entry| entry.resources.as_ref())
            .filter(|resources| resources.slot_held);
        let mut instance_count = 0u64;
        let mut connection_count = 0u64;
        let mut instance_limit = root.policy.max_concurrent_instance;
        let mut connection_limit = root
            .policy
            .max_concurrent_connection
            .min(u64::from(request.capability.limits.max_concurrency));
        for slot in active {
            instance_count += 1;
            let policy = &state
                .document
                .resource_roots
                .iter()
                .find(|root| root.root_execution_id == slot.root_execution_id)
                .context("活动 HTTP 槽缺少冻结根限制")?
                .policy;
            instance_limit = instance_limit.min(policy.max_concurrent_instance);
            if slot.binding.connection() == resources.binding.connection() {
                connection_count += 1;
                connection_limit = connection_limit
                    .min(u64::from(slot.max_concurrency))
                    .min(policy.max_concurrent_connection);
            }
        }
        ensure!(
            instance_count <= instance_limit && connection_count <= connection_limit,
            "发送前实例或原连接并发已超过当前限制；未知槽不释放或重放"
        );
        Ok(())
    }

    #[cfg(all(test, unix))]
    pub(super) fn finish_http_readback(
        &self,
        operation_id: &str,
        response_ref: &str,
        bytes: u64,
        audit: &crate::store::Store,
    ) -> Result<()> {
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("原传输操作不存在")?;
        let mut next = state.document.clone();
        ensure!(
            !next.operations[index]
                .recovery
                .iter()
                .any(|attempt| attempt.query_ref == response_ref),
            "不能结算恢复查询的预留"
        );
        ensure!(
            account_response_in_document(&mut next, index, response_ref, bytes)?,
            "HTTP 回读不能重复结算"
        );
        audit_pending(
            audit,
            &next,
            index,
            &state.operations[index],
            super::operation_observation::ConnectionAuditPhase::HttpReadback,
        )?;
        self.commit(&mut state, next)
    }

    /// 调用者持有当前 grant→登记的同步准入锁；只接实际 HTTP 校验后生成的不可恢复票据。
    /// 元数据、结果态与待核验/拒绝态一次提交，失败不能交付正文；不确认取消或本地回收。
    #[cfg(all(test, unix))]
    pub(super) fn record_document_result(
        &self,
        readback: &super::operation_transport::ConnectionHttpReadback<'_>,
        observation: &super::reference_documents::ReferenceDocumentObservation,
    ) -> Result<String> {
        use super::operation_results::{DocumentResultKind, DocumentResultRecord};
        use super::operation_state::{AcceptanceState, EvidenceProvenance, HostEvidenceRef};
        readback.check_current_window()?;
        readback.check_root_current()?;
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == readback.operation_id())
            .context("原 HTTP 文档操作不存在")?;
        let original = &state.operations[index];
        let entry = &state.document.operations[index];
        let recorded_at_ms = readback.now_ms()?;
        check_result_root(&state.document, index, recorded_at_ms)?;
        ensure!(entry.stop_reason.is_none(), "已停止操作不能重新认领原结果");
        ensure!(
            original.identity() == observation.identity()
                && original.identity().association() == readback.association(),
            "文档观察不是原响应或执行身份"
        );
        let bytes = observation.fingerprint_bytes()?;
        let private_tag = tag(
            &state.document.fingerprint_key,
            b"document-result-v1",
            &bytes,
        )?;
        if let Some(result) = &entry.document_result {
            ensure!(
                result.response_ref == readback.response_ref()
                    && result.private_tag == private_tag
                    && result.kind == observation.kind(),
                "同操作不能替换已提交文档观察"
            );
            return Ok(result.record_ref.clone());
        }
        let capability_id = original.identity().association().capability_id.as_str();
        let expected_capability = match observation.kind() {
            DocumentResultKind::Document => super::reference_documents::READ_CAPABILITY,
            DocumentResultKind::Replaced | DocumentResultKind::Conflict => {
                super::reference_documents::WRITE_CAPABILITY
            }
            DocumentResultKind::NotFound => capability_id,
        };
        ensure!(
            capability_id == expected_capability
                && matches!(
                    capability_id,
                    super::reference_documents::READ_CAPABILITY
                        | super::reference_documents::WRITE_CAPABILITY
                )
                && !original.admission_closed()
                && entry.stop_reason.is_none()
                && recorded_at_ms < entry.intent.deadline_unix_ms
                && entry.resources.as_ref().is_some_and(|resources| resources
                    .response_charges
                    .iter()
                    .any(|(id, _, actual)| id == readback.response_ref() && actual.is_some())),
            "文档结果缺少原完整响应计量，或已停止、过期、改变能力"
        );
        let record_ref = uuid::Uuid::new_v4().to_string();
        let evidence = HostEvidenceRef::new(
            original.identity(),
            record_ref.clone(),
            EvidenceProvenance::AdapterReadback,
        )?;
        let mut operation = original.clone();
        operation.record_host(
            operation.revision(),
            HostChange::adapter_result(evidence.clone()),
        )?;
        let verdict = if matches!(
            observation.kind(),
            DocumentResultKind::Conflict | DocumentResultKind::NotFound
        ) {
            AcceptanceState::Rejected
        } else {
            AcceptanceState::Pending
        };
        operation.record_host(
            operation.revision(),
            HostChange::evaluate(verdict, Some(evidence.clone()), vec![evidence]),
        )?;
        let mut next = state.document.clone();
        next.operations[index].document_result = Some(DocumentResultRecord {
            record_ref: record_ref.clone(),
            response_ref: readback.response_ref().into(),
            kind: observation.kind(),
            recorded_at_ms,
            activity_completed: readback.completion_evidence_ref().is_some(),
            completion_evidence_ref: readback.completion_evidence_ref().map(str::to_owned),
            private_tag,
        });
        // 严格参考协议的显式活动完成回执 + 当前宿主验证的同步保证才释放业务槽。
        // 完整 HTTP 正文/状态码、内容验收和 Drop 本身均没有这项权力，也不据此结算费用。
        if readback.completion_evidence_ref().is_some() {
            next.operations[index]
                .resources
                .as_mut()
                .context("原文档资源缺失")?
                .slot_held = false;
        }
        next.operations[index].state = snapshot(&operation)?;
        audit_pending(
            readback.audit(),
            &next,
            index,
            &operation,
            super::operation_observation::ConnectionAuditPhase::DocumentResult,
        )?;
        readback.check_current_window()?;
        readback.check_root_current()?;
        self.commit(&mut state, next)?;
        state.operations[index] = operation;
        readback.check_current_window()?;
        readback.check_root_current()?;
        Ok(record_ref)
    }

    #[cfg(all(test, unix))]
    pub(super) fn bind_document_readback(
        &self,
        original: &super::reference_documents::ReferenceDocumentObservation,
        target: (&str, OperationRevision),
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<()> {
        use super::operation_results::{DocumentReadbackLink, DocumentResultKind};
        original.check_deadline()?;
        services.with_admission(
            request,
            super::adapter_registry::AdapterAction::Invoke,
            |_, _, window| {
                services.root_budget.check_current(request.context)?;
                let mut state = self.inner.state.lock();
                ensure!(!state.unavailable, "账本不可用");
                let now_ms = window.now_ms()?;
                let original_index = state
                    .operations
                    .iter()
                    .position(|operation| operation.identity() == original.identity())
                    .context("原写操作不存在")?;
                let original_entry = &state.document.operations[original_index];
                check_result_root(&state.document, original_index, now_ms)?;
                let result = original_entry
                    .document_result
                    .as_ref()
                    .context("原写回执尚未登记")?;
                ensure!(
                    result.kind == DocumentResultKind::Replaced
                        && result.record_ref == original.record_ref()?
                        && verify_tag(
                            &state.document.fingerprint_key,
                            b"document-result-v1",
                            &original.fingerprint_bytes()?,
                            &result.private_tag
                        )
                        && now_ms >= result.recorded_at_ms
                        && now_ms < original_entry.intent.deadline_unix_ms
                        && original_entry.stop_reason.is_none(),
                    "独立核验不是原已提交且未过期的写回执"
                );
                let index = state
                    .operations
                    .iter()
                    .position(|operation| operation.identity().operation_id() == target.0)
                    .context("独立读取操作不存在")?;
                let operation = &state.operations[index];
                let entry = &state.document.operations[index];
                ensure!(
                    operation.revision() == target.1
                        && operation.identity().association() == request.association
                        && operation.effect() == EffectState::NotSent
                        && operation.execution() == ExecutionState::Queued
                        && !operation.admission_closed()
                        && entry.stop_reason.is_none()
                        && now_ms < entry.intent.deadline_unix_ms
                        && document_scope_matches(
                            original.identity().association(),
                            request.association
                        ),
                    "独立读取须在原范围内、排队且尚未发送，不能倒填旧读取"
                );
                let link = DocumentReadbackLink {
                    original_operation_id: original.identity().operation_id().into(),
                    original_result_ref: result.record_ref.clone(),
                };
                if let Some(previous) = &entry.document_readback {
                    ensure!(previous == &link, "独立读取不能换绑其他写操作");
                    window.check()?;
                    original.check_deadline()?;
                    return Ok(());
                }
                let mut next = state.document.clone();
                next.operations[index].document_readback = Some(link);
                audit_pending(
                    services.audit,
                    &next,
                    index,
                    operation,
                    super::operation_observation::ConnectionAuditPhase::DocumentReadbackLink,
                )?;
                window.check()?;
                original.check_deadline()?;
                services.root_budget.check_current(request.context)?;
                self.commit(&mut state, next)?;
                window.check()?;
                original.check_deadline()?;
                services.root_budget.check_current(request.context)
            },
        )
    }

    /// 仅提交已独立获取的实际内容比对；不发送、不重领根额度，不释放未知远端槽/费用。
    /// 两份不可从 wire 恢复的观察还须与同账本的因果链接、回执及当前原写权限匹配。
    #[cfg(all(test, unix))]
    pub(super) fn verify_document_readback(
        &self,
        matched: &super::reference_documents::ReferenceWriteReadback,
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<ConnectionOperation> {
        use super::operation_results::{
            DocumentReadbackLink, DocumentResultKind, DocumentVerificationRecord,
        };
        use super::operation_state::{AcceptanceState, EvidenceProvenance, HostEvidenceRef};
        matched.check_deadline()?;
        services.with_admission(
            request,
            super::adapter_registry::AdapterAction::Invoke,
            |_, _, window| {
                services.root_budget.check_dispatched(request.context)?;
                ensure!(
                    matched.original().association() == request.association,
                    "核验不是原写操作的当前授权"
                );
                let mut state = self.inner.state.lock();
                ensure!(!state.unavailable, "账本不可用");
                let index = state
                    .operations
                    .iter()
                    .position(|operation| operation.identity() == matched.original())
                    .context("原写操作不存在")?;
                let read_index = state
                    .operations
                    .iter()
                    .position(|operation| operation.identity() == matched.readback())
                    .context("独立读取不存在")?;
                let now_ms = window.now_ms()?;
                check_result_root(&state.document, index, now_ms)?;
                let entry = &state.document.operations[index];
                let read_entry = &state.document.operations[read_index];
                let result = entry.document_result.as_ref().context("原写结果不存在")?;
                let read_result = read_entry
                    .document_result
                    .as_ref()
                    .context("独立读取结果不存在")?;
                let expected_link = DocumentReadbackLink {
                    original_operation_id: matched.original().operation_id().into(),
                    original_result_ref: matched.original_result_ref()?.into(),
                };
                ensure!(
                    result.record_ref == matched.original_result_ref()?
                        && read_result.record_ref == matched.readback_result_ref()?
                        && result.kind == DocumentResultKind::Replaced
                        && read_result.kind == DocumentResultKind::Document
                        && read_entry.document_readback.as_ref() == Some(&expected_link)
                        && document_scope_matches(
                            matched.original().association(),
                            matched.readback().association()
                        )
                        && read_result.recorded_at_ms >= result.recorded_at_ms
                        && now_ms >= read_result.recorded_at_ms
                        && now_ms < entry.intent.deadline_unix_ms
                        && entry.stop_reason.is_none(),
                    "文档核验缺少原因果链接、完整结果或有效期限"
                );
                if let Some(previous) = &entry.document_verification {
                    ensure!(
                        previous.readback_operation_id == matched.readback().operation_id()
                            && previous.readback_result_ref == read_result.record_ref,
                        "已核验操作不能换另一份读取覆盖"
                    );
                    window.check()?;
                    matched.check_deadline()?;
                    return Ok(state.operations[index].clone());
                }
                let mut operation = state.operations[index].clone();
                ensure!(
                    operation.execution() == ExecutionState::ResultReceived
                        && operation.acceptance() == AcceptanceState::Pending,
                    "不能以迟到核验覆盖失败、拒绝或已停止的原结果"
                );
                let receipt = HostEvidenceRef::new(
                    operation.identity(),
                    result.record_ref.clone(),
                    EvidenceProvenance::AdapterReadback,
                )?;
                let record_ref = uuid::Uuid::new_v4().to_string();
                let proof = HostEvidenceRef::new(
                    operation.identity(),
                    record_ref.clone(),
                    EvidenceProvenance::HostVerification,
                )?;
                operation.record_host(
                    operation.revision(),
                    HostChange::effect(EffectState::Applied, proof.clone()),
                )?;
                operation.record_host(
                    operation.revision(),
                    HostChange::evaluate(AcceptanceState::Verified, Some(receipt), vec![proof]),
                )?;
                let mut next = state.document.clone();
                next.operations[index].state = snapshot(&operation)?;
                next.operations[index].document_verification = Some(DocumentVerificationRecord {
                    record_ref,
                    readback_operation_id: matched.readback().operation_id().into(),
                    readback_result_ref: read_result.record_ref.clone(),
                    recorded_at_ms: now_ms,
                });
                audit_pending(
                    services.audit,
                    &next,
                    index,
                    &operation,
                    super::operation_observation::ConnectionAuditPhase::DocumentVerification,
                )?;
                window.check()?;
                matched.check_deadline()?;
                services.root_budget.check_dispatched(request.context)?;
                self.commit(&mut state, next)?;
                state.operations[index] = operation.clone();
                window.check()?;
                matched.check_deadline()?;
                services.root_budget.check_dispatched(request.context)?;
                Ok(operation)
            },
        )
    }

    #[cfg(all(test, unix))]
    pub(crate) fn supervise_local(
        &self,
        operation_id: &str,
        now_ms: u64,
    ) -> Result<LocalConnectionControl> {
        let state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("操作不存在")?;
        let operation = &state.operations[index];
        ensure!(
            operation.effect() != EffectState::NotSent
                && !operation.admission_closed()
                && state.document.operations[index].stop_reason.is_none(),
            "未发送或已停止操作不能创建本地执行监督器"
        );
        LocalConnectionControl::register(
            self.clone(),
            self.inner.local_stops.clone(),
            operation_id.into(),
            &operation.identity().association().session_id,
            state.document.operations[index].intent.deadline_unix_ms,
            now_ms,
        )
    }

    /// 只能在真实传输/受管进程已完成本地回收之后由原监督器调用；不是停止请求或 Drop。
    #[cfg(all(test, unix))]
    pub(crate) fn acknowledge_local_stop(
        &self,
        operation_id: &str,
        evidence: super::operation_state::HostEvidenceRef,
    ) -> Result<ConnectionOperation> {
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("操作不存在")?;
        ensure!(
            state.document.operations[index].stop_reason.is_some(),
            "尚未关闭本操作准入"
        );
        let mut operation = state.operations[index].clone();
        if operation.cancellation().local_stopped() {
            return Ok(operation);
        }
        operation.record_host(
            operation.revision(),
            HostChange::cancel(
                super::operation_state::CancellationUpdate::LocalStopped,
                evidence,
            ),
        )?;
        let mut next = state.document.clone();
        next.operations[index].state = snapshot(&operation)?;
        self.commit(&mut state, next)?;
        state.operations[index] = operation.clone();
        Ok(operation)
    }

    /// 原适配器检查取消协议结果，先记事实再释放并发；此操作不清费用，也不改变外部效果。
    #[cfg(all(test, unix))]
    pub(crate) fn record_remote_cancel(
        &self,
        operation_id: &str,
        update: super::operation_state::CancellationUpdate,
        evidence: super::operation_state::HostEvidenceRef,
    ) -> Result<ConnectionOperation> {
        use super::operation_state::CancellationUpdate;
        ensure!(
            update != CancellationUpdate::LocalStopped,
            "本地停止应通过关闭准入路径"
        );
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("操作不存在")?;
        let mut operation = state.operations[index].clone();
        ensure!(
            operation.effect() != EffectState::NotSent
                && state.document.operations[index].stop_reason.is_some(),
            "只能核验已发送且准入已关闭的操作"
        );
        if update == CancellationUpdate::RemoteRequested {
            ensure!(
                state.document.operations[index]
                    .resources
                    .as_ref()
                    .is_some_and(|resources| resources.cleanup_claimed),
                "尚未耐久领取原任务的取消请求权"
            );
        }
        if matches!(
            update,
            CancellationUpdate::RemoteRequested | CancellationUpdate::RemoteConfirmed
        ) {
            ensure!(
                operation.remote().is_some(),
                "没有原远端任务关联，不能声称请求或确认其停止"
            );
        }
        operation.record_host(operation.revision(), HostChange::cancel(update, evidence))?;
        let mut next = state.document.clone();
        next.operations[index].state = snapshot(&operation)?;
        if update == CancellationUpdate::RemoteConfirmed {
            if let Some(resources) = &mut next.operations[index].resources {
                resources.slot_held = false;
            }
        }
        self.commit(&mut state, next)?;
        state.operations[index] = operation.clone();
        Ok(operation)
    }

    /// 一次性宿主安全回收：撤权/根取消/业务预算耗尽不应阻止尝试停止原远端任务。
    /// 此额外安全配额单独计数且每个已发操作最多一次，不准入业务、恢复或重试发送。
    #[cfg(all(test, unix))]
    pub(crate) fn claim_remote_cleanup(
        &self,
        operation_id: &str,
        context: &crate::execution_context::ExecutionContext,
        root_budget: &dyn ConnectionRootBudgetSource,
        now_ms: u64,
    ) -> Result<super::operation_control::RemoteCleanupPermit> {
        context.validate()?;
        ensure!(
            context.source == crate::execution_context::ContextSource::Current && now_ms > 0,
            "回收上下文无效"
        );
        let deadline_unix_ms = now_ms.checked_add(5_000).context("回收截止溢出")?;
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用，取消提交结果未确认");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("操作不存在")?;
        let operation = &state.operations[index];
        let association = operation.identity().association();
        ensure!(
            state.document.operations[index].stop_reason.is_some()
                && operation.effect() != EffectState::NotSent
                && context.session_id == association.session_id
                && context.root_execution_id == association.root_execution_id
                && context.execution_id == association.execution_id
                && context.evidence_session_id == association.evidence_session_id,
            "只允许回收原已发送且关闭准入的操作"
        );
        let remote = operation
            .remote()
            .context("没有可靠远端任务，不得按标题或提示词猜测取消目标")?
            .clone();
        let mut next = state.document.clone();
        let resources = next.operations[index]
            .resources
            .as_mut()
            .context("资源预留缺失")?;
        ensure!(
            !resources.cleanup_claimed && !resources.released_not_sent,
            "原远端回收已领取，提交不确定时不能重放"
        );
        resources.cleanup_claimed = true;
        let root = next
            .resource_roots
            .iter_mut()
            .find(|root| root.root_execution_id == resources.root_execution_id)
            .context("根资源不存在")?;
        ensure!(
            root.cleanup_calls < root.policy.max_calls,
            "一次性安全回收配额已耗尽"
        );
        root.cleanup_calls += 1;
        root_budget.account_cleanup(context)?;
        self.commit(&mut state, next)?;
        Ok(super::operation_control::RemoteCleanupPermit {
            remote,
            deadline_unix_ms,
        })
    }

    /// 原适配器取得精确远端 task 后签发；票据不会落盘或进入普通事件。
    #[cfg(all(test, unix))]
    pub(crate) fn issue_callback_ticket(
        &self,
        operation_id: &str,
        expected: OperationRevision,
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        scopes: std::collections::BTreeSet<super::operation_callbacks::CallbackScope>,
        expires_at_ms: u64,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<super::operation_callbacks::ConnectionCallbackTicket> {
        use super::operation_callbacks::{CallbackRegistration, ConnectionCallbackTicket};
        services.with_admission(
            request,
            super::adapter_registry::AdapterAction::Status,
            |_, grant_expires_at_ms, mut window| {
                services.root_budget.check_current(request.context)?;
                window.tighten_unix_ms(
                    request
                        .snapshot
                        .verified_guarantee_expires_at_ms(
                            super::capability::CapabilityGuarantee::TaskLifecycle,
                            request.now_ms,
                        )
                        .context("没有经过宿主验证的任务关联，不能签发操作回调")?,
                )?;
                let mut state = self.inner.state.lock();
                ensure!(!state.unavailable, "账本不可用");
                let index = state
                    .operations
                    .iter()
                    .position(|operation| operation.identity().operation_id() == operation_id)
                    .context("操作不存在")?;
                let operation = &state.operations[index];
                ensure!(
                    operation.revision() == expected
                        && operation.identity().association() == request.association
                        && !operation.admission_closed()
                        && operation.effect() != EffectState::NotSent,
                    "回调只能绑定原已发送且未停止操作"
                );
                let remote = operation
                    .remote()
                    .context("操作没有可靠远端任务关联")?
                    .clone();
                window.tighten_unix_ms(state.document.operations[index].intent.deadline_unix_ms)?;
                let now_ms = window.now_ms()?;
                ensure!(
                    expires_at_ms > now_ms
                        && expires_at_ms - request.now_ms <= 60_000
                        && expires_at_ms <= grant_expires_at_ms
                        && expires_at_ms
                            <= state.document.operations[index].intent.deadline_unix_ms
                        && !scopes.is_empty(),
                    "回调租约期限或范围无效"
                );
                let renewals = match &state.document.operations[index].callback {
                    Some(previous) => previous
                        .renewals
                        .checked_add(1)
                        .filter(|renewals| *renewals <= 8)
                        .context("回调续租次数耗尽")?,
                    None => 0,
                };
                let ticket = ConnectionCallbackTicket {
                    ticket_ref: uuid::Uuid::new_v4().to_string(),
                    secret: format!(
                        "{}{}{}{}",
                        uuid::Uuid::new_v4().simple(),
                        uuid::Uuid::new_v4().simple(),
                        uuid::Uuid::new_v4().simple(),
                        uuid::Uuid::new_v4().simple()
                    ),
                };
                let authorization = ticket.authorization()?;
                let authorization_tag = tag(
                    &state.document.fingerprint_key,
                    b"callback-auth-v1",
                    &callback_auth_bytes(operation_id, authorization.to_str()?)?,
                )?;
                let callback = CallbackRegistration {
                    ticket_ref: ticket.ticket_ref.clone(),
                    authorization_tag,
                    remote,
                    issued_at_ms: request.now_ms,
                    expires_at_ms,
                    scopes,
                    last_sequence: 0,
                    receipts: Vec::new(),
                    renewals,
                    revoked: false,
                };
                callback.validate()?;
                let mut next = state.document.clone();
                next.operations[index].callback = Some(callback);
                charge_resource_activity(
                    &mut next,
                    index,
                    ConnectionActivity::Coordinate,
                    0,
                    now_ms,
                )?;
                audit_pending(
                    services.audit,
                    &next,
                    index,
                    operation,
                    super::operation_observation::ConnectionAuditPhase::CallbackLease,
                )?;
                window.check()?;
                services.root_budget.consume(request.context)?;
                self.commit(&mut state, next)?;
                window.check()?;
                services.root_budget.check_dispatched(request.context)?;
                Ok(ticket)
            },
        )
    }

    /// 仅处理观察/远端费用报告，不调用工具、不产生审批或宿主已验证事实。
    /// 去重高水位、操作状态及 reported 用量在同一提交中写入，失败不确认受理。
    #[cfg(all(test, unix))]
    pub(crate) fn receive_callback(
        &self,
        operation_id: &str,
        authorization: &str,
        bytes: &[u8],
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<super::operation_callbacks::CallbackDisposition> {
        use super::operation_callbacks::{
            CallbackDisposition, CallbackReceipt, ConnectionCallbackEnvelope,
            ConnectionCallbackEvent,
        };
        use super::operation_state::{EvidenceProvenance, HostEvidenceRef};
        let envelope = ConnectionCallbackEnvelope::from_bytes(bytes)?;
        let auth_bytes = callback_auth_bytes(operation_id, authorization)?;
        let body = serde_json::to_vec(&canonical(&serde_json::to_value(&envelope)?, 0)?)?;
        services.with_admission(
            request,
            super::adapter_registry::AdapterAction::Status,
            |_, _, mut window| {
                services.root_budget.check_current(request.context)?;
                window.tighten_unix_ms(
                    request
                        .snapshot
                        .verified_guarantee_expires_at_ms(
                            super::capability::CapabilityGuarantee::TaskLifecycle,
                            request.now_ms,
                        )
                        .context("当前任务关联保证已失效，不能受理回调")?,
                )?;
                let mut state = self.inner.state.lock();
                ensure!(!state.unavailable, "账本不可用");
                let index = state
                    .operations
                    .iter()
                    .position(|operation| operation.identity().operation_id() == operation_id)
                    .context("回调认证失败")?;
                let operation = &state.operations[index];
                let callback = state.document.operations[index]
                    .callback
                    .as_ref()
                    .context("回调认证失败")?;
                window.tighten_unix_ms(callback.expires_at_ms)?;
                window.tighten_unix_ms(state.document.operations[index].intent.deadline_unix_ms)?;
                let now_ms = window.now_ms()?;
                ensure!(
                    operation.identity().association() == request.association
                        && !callback.revoked
                        && now_ms >= callback.issued_at_ms
                        && now_ms < callback.expires_at_ms
                        && callback.ticket_ref == envelope.ticket_ref
                        && operation.remote() == Some(&envelope.remote)
                        && callback.remote == envelope.remote
                        && callback.scopes.contains(&envelope.event.scope())
                        && verify_tag(
                            &state.document.fingerprint_key,
                            b"callback-auth-v1",
                            &auth_bytes,
                            &callback.authorization_tag
                        ),
                    "回调认证、原任务、期限或动作范围无效"
                );
                let body_tag = tag(&state.document.fingerprint_key, b"callback-body-v1", &body)?;
                if let Some(receipt) = callback
                    .receipts
                    .iter()
                    .find(|receipt| receipt.event_id == envelope.event_id)
                {
                    ensure!(
                        receipt.sequence == envelope.sequence
                            && verify_tag(
                                &state.document.fingerprint_key,
                                b"callback-body-v1",
                                &body,
                                &receipt.body_tag
                            ),
                        "回调事件标识被异参复用"
                    );
                    return Ok(CallbackDisposition::Duplicate);
                }
                if envelope.sequence <= callback.last_sequence {
                    return Ok(CallbackDisposition::Stale);
                }
                if operation.admission_closed()
                    || state.document.operations[index].stop_reason.is_some()
                {
                    return Ok(CallbackDisposition::Closed);
                }
                ensure!(
                    envelope.operation_revision == operation.revision().get()
                        && callback.receipts.len() < 128,
                    "回调操作版本冲突或去重历史达到上限"
                );
                let mut operation = operation.clone();
                let mut next = state.document.clone();
                match &envelope.event {
                    ConnectionCallbackEvent::Observation { report } => {
                        ensure!(
                            callback_progress_allowed(operation.execution(), *report),
                            "回调不能倒退已观察执行状态"
                        );
                        let evidence = HostEvidenceRef::new(
                            operation.identity(),
                            format!("connection-callback:{}", envelope.event_id),
                            EvidenceProvenance::RemoteReport,
                        )?;
                        operation.record_host(
                            operation.revision(),
                            HostChange::observe(envelope.remote.clone(), *report, evidence),
                        )?;
                    }
                    ConnectionCallbackEvent::Usage { receipt_ref, total } => {
                        let usage =
                            ConnectionUsageReceipt::reported(receipt_ref.clone(), total.clone())?;
                        next.operations[index]
                            .resources
                            .as_mut()
                            .context("缺少原费用记录")?
                            .settle(usage)?;
                    }
                }
                charge_resource_activity(
                    &mut next,
                    index,
                    ConnectionActivity::Coordinate,
                    bytes.len() as u64,
                    now_ms,
                )?;
                let callback = next.operations[index]
                    .callback
                    .as_mut()
                    .context("回调租约缺失")?;
                callback.last_sequence = envelope.sequence;
                callback.receipts.push(CallbackReceipt {
                    event_id: envelope.event_id,
                    sequence: envelope.sequence,
                    body_tag,
                });
                next.operations[index].state = snapshot(&operation)?;
                audit_pending(
                    services.audit,
                    &next,
                    index,
                    &operation,
                    super::operation_observation::ConnectionAuditPhase::CallbackIntent,
                )?;
                window.check()?;
                services.root_budget.consume(request.context)?;
                self.commit(&mut state, next)?;
                state.operations[index] = operation;
                window.check()?;
                services.root_budget.check_dispatched(request.context)?;
                Ok(CallbackDisposition::Applied)
            },
        )
    }

    /// 在发布既有审批卡前先持久化精确 challenge；主审批库写失败时仍无法发送。
    #[cfg(all(test, unix))]
    pub(crate) fn prepare_approval(
        &self,
        operation_id: &str,
        expected: OperationRevision,
        owner: &super::authorization::ConnectionOperationOwner,
    ) -> Result<super::approval::ConnectionApprovalAction> {
        use super::approval::{
            ConnectionApprovalAction, ConnectionApprovalDecision, ConnectionApprovalRecord,
        };
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| {
                operation.identity().operation_id() == operation_id
                    && owner.matches(operation.identity().association())
            })
            .context("操作不存在或不可访问")?;
        if let Some(record) = &state.document.operations[index].approval {
            ensure!(
                record.decision == ConnectionApprovalDecision::Pending
                    && record.action.owner == *owner,
                "连接审批已经处理，不能重新签发"
            );
            let operation = &state.operations[index];
            ensure!(
                (expected.get() == record.action.operation_revision
                    || expected.get().checked_add(1) == Some(record.action.operation_revision))
                    && !operation.admission_closed()
                    && operation.execution() == ExecutionState::AwaitingApproval
                    && operation.revision().get() == record.action.operation_revision,
                "连接审批的操作版本已改变或停止"
            );
            return Ok(record.action.clone());
        }
        let mut operation = state.operations[index].clone();
        ensure!(
            operation.effect() == EffectState::NotSent
                && operation.execution() == ExecutionState::Prepared,
            "仅未发送的原始意图可请求连接审批"
        );
        operation.record_host(
            expected,
            HostChange::transition(ExecutionState::AwaitingApproval),
        )?;
        let action = ConnectionApprovalAction {
            approval_id: uuid::Uuid::new_v4().to_string(),
            challenge_ref: uuid::Uuid::new_v4().to_string(),
            operation_id: operation_id.into(),
            operation_revision: operation.revision().get(),
            owner: owner.clone(),
            association: operation.identity().association().clone(),
            deadline_unix_ms: state.document.operations[index].intent.deadline_unix_ms,
        };
        action.validate()?;
        let mut next = state.document.clone();
        next.operations[index].state = snapshot(&operation)?;
        next.operations[index].approval = Some(ConnectionApprovalRecord {
            action: action.clone(),
            decision: ConnectionApprovalDecision::Pending,
            consumed: false,
        });
        self.commit(&mut state, next)?;
        state.operations[index] = operation;
        Ok(action)
    }

    /// 只记录已认证管理入口的决定，不执行。Core 须先重检 grant/开关，禁止从回调调用。
    /// 已耐久裁决可用于修复主审批库确认丢失，不反转第一次决定。
    pub(crate) fn record_approval_decision(
        &self,
        action: &super::approval::ConnectionApprovalAction,
        approve: bool,
        now_ms: u64,
    ) -> Result<super::approval::ConnectionApprovalDecision> {
        use super::approval::ConnectionApprovalDecision;
        action.validate()?;
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本不可用");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == action.operation_id)
            .context("连接审批操作不存在")?;
        let old = state.document.operations[index]
            .approval
            .as_ref()
            .context("连接操作没有审批 challenge")?;
        ensure!(old.action == *action, "连接审批目标、参数绑定或版本已改变");
        if old.decision != ConnectionApprovalDecision::Pending {
            return Ok(old.decision);
        }
        let mut operation = state.operations[index].clone();
        if approve {
            ensure!(
                now_ms > 0
                    && now_ms < action.deadline_unix_ms
                    && !operation.admission_closed()
                    && operation.execution() == ExecutionState::AwaitingApproval
                    && operation.revision().get() == action.operation_revision
                    && !crate::plan::is_plan_mode(&action.owner.session_id),
                "连接审批已过期、变更、停止或仍处于计划模式"
            );
            operation.record_host(
                operation.revision(),
                HostChange::transition(ExecutionState::Queued),
            )?;
        } else if !operation.admission_closed() {
            operation.record_host(
                operation.revision(),
                HostChange::transition(ExecutionState::Cancelled),
            )?;
        }
        let decision = if approve {
            ConnectionApprovalDecision::Approved
        } else {
            ConnectionApprovalDecision::Denied
        };
        let mut next = state.document.clone();
        next.operations[index].state = snapshot(&operation)?;
        next.operations[index]
            .approval
            .as_mut()
            .context("审批记录缺失")?
            .decision = decision;
        if decision == ConnectionApprovalDecision::Denied {
            next.operations[index].stop_reason = Some(ConnectionStopReason::ApprovalDenied);
            if let Some(resources) = &mut next.operations[index].resources {
                if operation.effect() == EffectState::NotSent {
                    resources.released_not_sent = true;
                }
            }
        }
        self.commit(&mut state, next)?;
        state.operations[index] = operation;
        Ok(decision)
    }

    /// 与幂等登记共用锁，事件/状态CAS和发送意图不可分开落盘。不是 wire 请求入口。
    #[cfg(all(test, unix))]
    pub(crate) fn record_host(
        &self,
        operation_id: &str,
        expected: OperationRevision,
        change: HostChange,
    ) -> Result<ConnectionOperation> {
        let mut state = self.inner.state.lock();
        ensure!(!state.unavailable, "账本提交结果不确定，禁止新准入");
        let index = state
            .operations
            .iter()
            .position(|operation| operation.identity().operation_id() == operation_id)
            .context("操作不存在")?;
        let mut operation = state.operations[index].clone();
        operation.record_host(expected, change)?;
        let mut next = state.document.clone();
        next.operations[index].state = snapshot(&operation)?;
        self.commit(&mut state, next)?;
        state.operations[index] = operation.clone();
        Ok(operation)
    }

    /// 后续受信适配服务唯一的发送边界；只有一个并发调用能得到耐久后的结果。
    /// 此函数不实际发送。返回失败不能外发；返回成功后回执丢失也不能再次领取。
    #[cfg(all(test, unix))]
    fn begin_dispatch(
        &self,
        operation_id: &str,
        expected: OperationRevision,
    ) -> Result<ConnectionOperation> {
        self.record_host(operation_id, expected, HostChange::dispatch_started())
    }

    /// 授权和账本发送CAS在同一同步准入段内排序；适配器不得使用裸 begin_dispatch。
    /// 这仍非完整执行服务：计划/审批、材料及根预算的实际预留须由上层先完成。
    #[cfg(all(test, unix))]
    pub(crate) fn begin_dispatch_authorized(
        &self,
        operation_id: &str,
        expected: OperationRevision,
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        payload: &super::outbound::OutboundPayload,
        credential: Option<&CredentialReference>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<ConnectionOperation> {
        self.dispatch_authorized(
            (operation_id, expected),
            request,
            payload,
            credential,
            services,
            false,
        )
        .map(|(operation, _)| operation)
    }

    #[cfg(all(test, unix))]
    pub(super) fn begin_http_dispatch(
        &self,
        target: (&str, OperationRevision),
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        payload: &super::outbound::OutboundPayload,
        credential: Option<&CredentialReference>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<ConnectionHttpAdmission> {
        let (_, http) =
            self.dispatch_authorized(target, request, payload, credential, services, true)?;
        http.context("HTTP 发送未得到原子监督和响应预留")
    }

    #[cfg(all(test, unix))]
    fn dispatch_authorized(
        &self,
        target: (&str, OperationRevision),
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        payload: &super::outbound::OutboundPayload,
        credential: Option<&CredentialReference>,
        services: &ConnectionOperationServices<'_>,
        supervised_http: bool,
    ) -> Result<(ConnectionOperation, Option<ConnectionHttpAdmission>)> {
        let (operation_id, expected) = target;
        let mut committed = false;
        let result = services.with_transport_admission(
            request,
            super::operation_admission::initial_action(request.capability.role),
            credential,
            |admission, grant_expires_at_ms, mut window| {
                services.root_budget.check_current(request.context)?;
                let needs_approval =
                    admission.approval() == super::capability::ApprovalRequirement::Required;
                if needs_approval {
                    ensure!(
                        !crate::plan::is_plan_mode(&request.owner.session_id),
                        "计划模式不能发送有副作用连接动作"
                    );
                }
                payload.matches_input(
                    request.association,
                    request.capability.input,
                    request.capability.destination,
                )?;
                let parameters = payload.effective_parameters(request.association)?;
                let mut state = self.inner.state.lock();
                ensure!(!state.unavailable, "账本提交结果不确定，禁止发送");
                let index = state
                    .operations
                    .iter()
                    .position(|operation| operation.identity().operation_id() == operation_id)
                    .context("操作不存在或不可访问")?;
                let mut operation = state.operations[index].clone();
                window.tighten_unix_ms(state.document.operations[index].intent.deadline_unix_ms)?;
                let now_ms = window.now_ms()?;
                ensure!(
                    operation.identity().association() == request.association,
                    "准入不是该操作的原授权快照"
                );
                ensure!(
                    now_ms < state.document.operations[index].intent.deadline_unix_ms,
                    "操作截止已到，不能重新领取发送权"
                );
                ensure!(
                    state.document.operations[index].intent.deadline_unix_ms <= grant_expires_at_ms,
                    "操作截止不能晚于原 grant；不能在授权过期后继续持有活动传输"
                );
                let bytes = parameter_bytes(
                    request.association,
                    &parameters,
                    credential,
                    &state.document.operations[index].intent,
                )?;
                ensure!(
                    verify_tag(
                        &state.document.fingerprint_key,
                        b"parameters-v1",
                        &bytes,
                        &state.document.operations[index].parameter_tag
                    ),
                    "实际外发参数、材料或凭据已改变，须新意图及审批"
                );
                let resources = state.document.operations[index]
                    .resources
                    .as_ref()
                    .context("缺少原资源预留，禁止发送")?;
                ensure!(
                    resources.max_response_bytes <= request.capability.limits.max_output_bytes
                        && resources.max_concurrency <= request.capability.limits.max_concurrency,
                    "原资源预留超过当前较紧能力准入，不能沿用排队时的较大额度"
                );
                if needs_approval {
                    let approval = state.document.operations[index]
                        .approval
                        .as_ref()
                        .context("实际效果需要本次连接审批")?;
                    ensure!(
                        approval.decision == super::approval::ConnectionApprovalDecision::Approved
                            && !approval.consumed
                            && approval.action.owner == *request.owner
                            && &approval.action.association == request.association,
                        "连接审批未批准、已消费或不匹配"
                    );
                }
                operation.record_host(expected, HostChange::dispatch_started())?;
                let mut next = state.document.clone();
                next.operations[index].state = snapshot(&operation)?;
                if needs_approval {
                    next.operations[index]
                        .approval
                        .as_mut()
                        .context("审批记录缺失")?
                        .consumed = true;
                }
                claim_resource_slot(&mut next, index, payload.len(), now_ms)?;
                let http = if supervised_http {
                    let response_ref = uuid::Uuid::new_v4().to_string();
                    let max_response_bytes =
                        reserve_response_in_document(&mut next, index, &response_ref)?;
                    let deadline_unix_ms = next.operations[index].intent.deadline_unix_ms;
                    let control = LocalConnectionControl::register(
                        self.clone(),
                        self.inner.local_stops.clone(),
                        operation_id.into(),
                        &request.association.session_id,
                        deadline_unix_ms,
                        now_ms,
                    )?;
                    Some(ConnectionHttpAdmission {
                        control,
                        response_ref,
                        max_response_bytes,
                        deadline_unix_ms,
                    })
                } else {
                    None
                };
                audit_pending(
                    services.audit,
                    &next,
                    index,
                    &operation,
                    super::operation_observation::ConnectionAuditPhase::DispatchIntent,
                )?;
                window.check()?;
                // 消费原根预算后才耐久提交发送意图；若落盘失败宁可多计一次，不退预算并外发。
                services.root_budget.consume(request.context)?;
                self.commit(&mut state, next)?;
                state.operations[index] = operation.clone();
                committed = true;
                window.check()?;
                services.root_budget.check_dispatched(request.context)?;
                Ok((operation, http))
            },
        );
        // CAS 已耐久提交但准入/根在返回前失效时，不签发发送许可，也不遗留开放准入。
        // 不回滚真实发送意图、原根计数、未知费用或槽；停止提交失败明确向上传播。
        if committed && result.is_err() {
            self.close_transport(operation_id, ConnectionStopReason::Interrupted)
                .context("发送意图已提交但最终准入失败，停止收口尚未确认")?;
        }
        result
    }

    fn commit(&self, state: &mut LedgerState, next: LedgerDocument) -> Result<()> {
        ensure!(
            serde_json::to_vec(&next)?.len() <= MAX_DOCUMENT_BYTES,
            "操作账本超过字节上限"
        );
        #[cfg(all(test, unix))]
        let failure = self.inner.fail_commit.lock().take();
        #[cfg(all(test, unix))]
        if failure == Some(TestCommitFailure::BeforeWrite) {
            state.unavailable = true;
            self.signal_local_stops(None, ConnectionStopReason::Interrupted);
            anyhow::bail!("fixture: 发送前写入失败");
        }
        if self
            .inner
            .db
            .put_durable(COLLECTION, DOCUMENT, &next)
            .is_err()
        {
            state.unavailable = true;
            self.signal_local_stops(None, ConnectionStopReason::Interrupted);
            anyhow::bail!("操作账本提交结果不确定，禁止发送并须重开核验");
        }
        #[cfg(all(test, unix))]
        if failure == Some(TestCommitFailure::AfterDurableWrite) {
            state.unavailable = true;
            self.signal_local_stops(None, ConnectionStopReason::Interrupted);
            anyhow::bail!("fixture: 耐久写后确认丢失");
        }
        state.document = next;
        Ok(())
    }
}

fn snapshot(operation: &ConnectionOperation) -> Result<Value> {
    Ok(serde_json::from_slice(&operation.trusted_snapshot()?)?)
}

#[cfg(all(test, unix))]
fn check_result_root(document: &LedgerDocument, index: usize, now_ms: u64) -> Result<()> {
    let entry = document.operations.get(index).context("原结果操作不存在")?;
    let resources = entry.resources.as_ref().context("原结果缺少根资源预留")?;
    let root = document
        .resource_roots
        .iter()
        .find(|root| root.root_execution_id == resources.root_execution_id)
        .context("原结果根资源不存在")?;
    ensure!(
        !root.closed
            && now_ms >= root.created_at_ms
            && now_ms < root.policy.deadline_unix_ms
            && now_ms < resources.deadline_unix_ms
            && now_ms < entry.intent.deadline_unix_ms,
        "原结果根已关闭或超过资源/业务截止"
    );
    Ok(())
}

fn document_scope_matches(write: &OperationAssociation, read: &OperationAssociation) -> bool {
    write.capability_id == super::reference_documents::WRITE_CAPABILITY
        && read.capability_id == super::reference_documents::READ_CAPABILITY
        && write.request_id != read.request_id
        && write.binding == read.binding
        && write.actor_ref == read.actor_ref
        && write.project_id == read.project_id
        && write.session_id == read.session_id
        && write.root_execution_id == read.root_execution_id
        && write.execution_id == read.execution_id
        && write.member_instance_id == read.member_instance_id
        && write.evidence_session_id == read.evidence_session_id
}

/// 重开验证因果引用和状态证据，不恢复正文、活动读取许可、授权或未完成的核验动作。
fn validate_document_records(
    document: &LedgerDocument,
    operations: &[ConnectionOperation],
) -> Result<()> {
    use super::operation_results::DocumentResultKind;
    use super::operation_state::{AcceptanceState, EvidenceProvenance};
    let mut records = HashSet::new();
    for (entry, operation) in document.operations.iter().zip(operations) {
        if let Some(result) = &entry.document_result {
            result.validate()?;
            ensure!(
                records.insert(result.record_ref.clone())
                    && result.recorded_at_ms < entry.intent.deadline_unix_ms
                    && operation.execution() == ExecutionState::ResultReceived
                    && operation.effect() != EffectState::NotSent
                    && operation
                        .has_evidence(&result.record_ref, EvidenceProvenance::AdapterReadback)
                    && entry.resources.as_ref().is_some_and(|resources| resources
                        .response_charges
                        .iter()
                        .any(|(id, _, actual)| id == &result.response_ref && actual.is_some())),
                "文档结果与原响应计量或状态证据不符"
            );
            if result.activity_completed {
                ensure!(
                    entry
                        .resources
                        .as_ref()
                        .is_some_and(|resources| !resources.slot_held),
                    "原同步活动已完成却仍持有业务并发槽"
                );
            }
            match result.kind {
                DocumentResultKind::Document => ensure!(
                    operation.identity().association().capability_id
                        == super::reference_documents::READ_CAPABILITY,
                    "文档读取结果的能力不匹配"
                ),
                DocumentResultKind::Replaced | DocumentResultKind::Conflict => ensure!(
                    operation.identity().association().capability_id
                        == super::reference_documents::WRITE_CAPABILITY,
                    "文档替换结果的能力不匹配"
                ),
                DocumentResultKind::NotFound => ensure!(
                    matches!(
                        operation.identity().association().capability_id.as_str(),
                        super::reference_documents::READ_CAPABILITY
                            | super::reference_documents::WRITE_CAPABILITY
                    ),
                    "文档结果的能力不匹配"
                ),
            }
            if matches!(
                result.kind,
                DocumentResultKind::Conflict | DocumentResultKind::NotFound
            ) {
                ensure!(
                    operation.acceptance() == AcceptanceState::Rejected,
                    "文档冲突或不存在不能恢复为成功"
                );
            }
        }
        if let Some(link) = &entry.document_readback {
            link.validate()?;
            let original_index = operations
                .iter()
                .position(|original| {
                    original.identity().operation_id() == link.original_operation_id
                })
                .context("独立文档读取丢失原写操作")?;
            let original = document.operations[original_index]
                .document_result
                .as_ref()
                .context("独立读取丢失原写回执")?;
            ensure!(
                original.kind == DocumentResultKind::Replaced
                    && original.record_ref == link.original_result_ref
                    && document_scope_matches(
                        operations[original_index].identity().association(),
                        operation.identity().association()
                    ),
                "独立文档读取的原回执或执行范围不匹配"
            );
            if let Some(result) = &entry.document_result {
                ensure!(
                    result.recorded_at_ms >= original.recorded_at_ms,
                    "独立文档读取时钟先于原写回执"
                );
            }
        }
        if let Some(verification) = &entry.document_verification {
            verification.validate()?;
            let result = entry
                .document_result
                .as_ref()
                .context("文档核验丢失原结果")?;
            let read_index = operations
                .iter()
                .position(|read| {
                    read.identity().operation_id() == verification.readback_operation_id
                })
                .context("文档核验丢失独立读取")?;
            let read_entry = &document.operations[read_index];
            let read_result = read_entry
                .document_result
                .as_ref()
                .context("文档核验丢失独立读取结果")?;
            ensure!(
                records.insert(verification.record_ref.clone())
                    && result.kind == DocumentResultKind::Replaced
                    && read_result.kind == DocumentResultKind::Document
                    && read_result.record_ref == verification.readback_result_ref
                    && read_entry
                        .document_readback
                        .as_ref()
                        .is_some_and(|link| link.original_operation_id
                            == operation.identity().operation_id()
                            && link.original_result_ref == result.record_ref)
                    && document_scope_matches(
                        operation.identity().association(),
                        operations[read_index].identity().association()
                    )
                    && verification.recorded_at_ms >= read_result.recorded_at_ms
                    && verification.recorded_at_ms < entry.intent.deadline_unix_ms
                    && operation.has_evidence(
                        &verification.record_ref,
                        EvidenceProvenance::HostVerification
                    )
                    && operation.is_success(),
                "文档核验与原因果关联、结果或宿主状态证据不符"
            );
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
fn audit_pending(
    store: &crate::store::Store,
    document: &LedgerDocument,
    index: usize,
    operation: &ConnectionOperation,
    phase: super::operation_observation::ConnectionAuditPhase,
) -> Result<()> {
    let view = document.operations[index]
        .resources
        .as_ref()
        .map(|resources| {
            let root = document
                .resource_roots
                .iter()
                .find(|root| root.root_execution_id == resources.root_execution_id)
                .context("审计的根资源不存在")?;
            let mut view = resources.view(root);
            view.remote_activity_completed = document.operations[index]
                .document_result
                .as_ref()
                .is_some_and(|result| result.activity_completed);
            Ok::<_, anyhow::Error>(view)
        })
        .transpose()?;
    super::operation_observation::audit_intent(store, operation, phase, view.as_ref())
}

#[cfg(all(test, unix))]
fn callback_auth_bytes(operation_id: &str, authorization: &str) -> Result<Vec<u8>> {
    ensure!(
        authorization.starts_with("ExmCallback ")
            && authorization.len() <= 256
            && !authorization.bytes().any(|byte| byte.is_ascii_control()),
        "回调认证格式无效"
    );
    Ok(serde_json::to_vec(&(operation_id, authorization))?)
}

#[cfg(all(test, unix))]
fn callback_progress_allowed(
    execution: ExecutionState,
    report: super::operation_state::Observation,
) -> bool {
    use super::operation_state::Observation;
    !matches!(
        report,
        Observation::Accepted {} | Observation::HttpAccepted {}
    ) || matches!(execution, ExecutionState::Queued | ExecutionState::Accepted)
}

fn check_root_cost(document: &LedgerDocument, root_index: usize) -> Result<()> {
    let root = &document.resource_roots[root_index];
    let mut total = 0u64;
    for resources in document
        .operations
        .iter()
        .filter_map(|entry| entry.resources.as_ref())
        .filter(|resources| {
            resources.root_execution_id == root.root_execution_id && !resources.released_not_sent
        })
    {
        let cost = resources.liability();
        if resources.hard_cost_limit {
            let upper = resources
                .cost_upper_bound
                .as_ref()
                .context("强制限费操作缺少上限")?;
            let cost = cost.context("强制限费操作缺少可核验上限或实际费用")?;
            ensure!(
                cost.currency == upper.currency && cost.micros <= upper.micros,
                "实际计量违反本次已验证的远端限费，关闭准入"
            );
        }
        if let Some(limit) = &root.policy.hard_cost_limit {
            let cost = cost.context("硬费用根不能包含未知且没有强制上限的远端任务")?;
            ensure!(
                cost.currency == limit.currency,
                "同根费用币种不同，不能隐式汇率换算"
            );
            total = total.checked_add(cost.micros).context("根费用累计溢出")?;
            ensure!(total <= limit.micros, "根费用已花费与未结预留超过硬上限");
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
fn charge_resource_activity(
    document: &mut LedgerDocument,
    index: usize,
    activity: ConnectionActivity,
    bytes: u64,
    now_ms: u64,
) -> Result<usize> {
    let resources = document.operations[index]
        .resources
        .as_ref()
        .context("没有耐久资源预留，禁止通信")?;
    ensure!(
        !resources.released_not_sent
            && now_ms >= resources.reserved_at_ms
            && now_ms < resources.deadline_unix_ms,
        "资源预留已释放或超过原截止"
    );
    let root_index = document
        .resource_roots
        .iter()
        .position(|root| root.root_execution_id == resources.root_execution_id)
        .context("根资源不存在")?;
    let pending = pending_response_bytes(document, &resources.root_execution_id)?;
    let root = &document.resource_roots[root_index];
    ensure!(
        root.transferred_bytes
            .checked_add(pending)
            .and_then(|total| total.checked_add(bytes))
            .is_some_and(|total| total <= root.policy.max_transfer_bytes),
        "传输与尚未结清的读取预留超过根上限"
    );
    check_root_cost(document, root_index)?;
    document.resource_roots[root_index].charge(activity, bytes, now_ms)?;
    Ok(root_index)
}

fn pending_response_bytes(document: &LedgerDocument, root_execution_id: &str) -> Result<u64> {
    let mut pending = 0u64;
    for resources in document
        .operations
        .iter()
        .filter_map(|entry| entry.resources.as_ref())
        .filter(|resources| resources.root_execution_id == root_execution_id)
    {
        for (_, limit, actual) in &resources.response_charges {
            if actual.is_none() {
                pending = pending.checked_add(*limit).context("响应预留字节溢出")?;
            }
        }
    }
    Ok(pending)
}

#[cfg(all(test, unix))]
fn reserve_response_in_document(
    document: &mut LedgerDocument,
    index: usize,
    response_ref: &str,
) -> Result<u64> {
    let resources = document.operations[index]
        .resources
        .as_ref()
        .context("资源预留缺失")?;
    ensure!(
        !resources
            .response_charges
            .iter()
            .any(|(id, _, _)| id == response_ref),
        "响应读取额度已经领取；提交或读取不确定时不能并发复用原领取结果"
    );
    let root = document
        .resource_roots
        .iter()
        .find(|root| root.root_execution_id == resources.root_execution_id)
        .context("根资源不存在")?;
    let pending = pending_response_bytes(document, &root.root_execution_id)?;
    let limit = resources.max_response_bytes.min(
        root.policy
            .max_transfer_bytes
            .saturating_sub(root.transferred_bytes)
            .saturating_sub(pending),
    );
    ensure!(
        limit > 0 && resources.response_charges.len() < 320,
        "根响应字节或数量预算已耗尽"
    );
    document.operations[index]
        .resources
        .as_mut()
        .context("资源缺失")?
        .response_charges
        .push((response_ref.into(), limit, None));
    Ok(limit)
}

#[cfg(all(test, unix))]
fn account_response_in_document(
    document: &mut LedgerDocument,
    index: usize,
    response_ref: &str,
    bytes: u64,
) -> Result<bool> {
    let resources = document.operations[index]
        .resources
        .as_mut()
        .context("操作资源预留缺失")?;
    let (_, limit, actual) = resources
        .response_charges
        .iter_mut()
        .find(|(id, _, _)| id == response_ref)
        .context("未在读取前预留响应字节")?;
    if let Some(previous) = actual {
        ensure!(*previous == bytes, "相同响应引用的大小冲突");
        return Ok(false);
    }
    ensure!(bytes <= *limit, "响应超过原预留大小");
    *actual = Some(bytes);
    let root = document
        .resource_roots
        .iter_mut()
        .find(|root| root.root_execution_id == resources.root_execution_id)
        .context("根资源不存在")?;
    root.account_bytes(bytes)?;
    Ok(true)
}

#[cfg(all(test, unix))]
fn claim_resource_slot(
    document: &mut LedgerDocument,
    index: usize,
    bytes: u64,
    now_ms: u64,
) -> Result<()> {
    let resources = document.operations[index]
        .resources
        .as_ref()
        .context("没有耐久资源预留，禁止发送")?;
    ensure!(
        !resources.slot_held && !resources.released_not_sent,
        "资源发送槽已领取或预留已释放"
    );
    let root = document
        .resource_roots
        .iter()
        .find(|root| root.root_execution_id == resources.root_execution_id)
        .context("根资源不存在")?;
    let mut per_connection = root
        .policy
        .max_concurrent_connection
        .min(resources.max_concurrency as u64);
    let mut per_instance = root.policy.max_concurrent_instance;
    let mut instance_active = 0u64;
    let mut connection_active = 0u64;
    for active in document
        .operations
        .iter()
        .filter_map(|entry| entry.resources.as_ref())
        .filter(|resources| resources.slot_held)
    {
        instance_active += 1;
        let active_root = document
            .resource_roots
            .iter()
            .find(|root| root.root_execution_id == active.root_execution_id)
            .context("活动槽丢失原根限制，禁止新准入")?;
        per_instance = per_instance.min(active_root.policy.max_concurrent_instance);
        if active.binding.connection() == resources.binding.connection() {
            connection_active += 1;
            per_connection = per_connection
                .min(active.max_concurrency as u64)
                .min(active_root.policy.max_concurrent_connection);
        }
    }
    ensure!(
        instance_active < per_instance && connection_active < per_connection,
        "实例或连接并发已满；未知远端活动仍占槽，不能用本地超时释放"
    );
    charge_resource_activity(document, index, ConnectionActivity::Invoke, bytes, now_ms)?;
    document.operations[index]
        .resources
        .as_mut()
        .context("资源预留缺失")?
        .slot_held = true;
    Ok(())
}

fn parameter_bytes(
    association: &OperationAssociation,
    parameters: &Value,
    credential: Option<&CredentialReference>,
    intent: &OperationIntent,
) -> Result<Vec<u8>> {
    // 在 json! 和规范化克隆前先有界计数，防止为巨大输入再分配整份副本。
    super::outbound::encode_bounded(parameters, MAX_PARAMETER_BYTES as u64)?;
    if let Some(credential) = credential {
        ensure!(
            credential.source() == association.binding.source(),
            "凭据引用来源与操作不符"
        );
    }
    let value = canonical(
        &serde_json::json!({ "association": association, "parameters": parameters,
        "credential": credential, "intent": intent }),
        0,
    )?;
    let bytes = serde_json::to_vec(&value)?;
    ensure!(bytes.len() <= MAX_PARAMETER_BYTES, "操作参数超过指纹上限");
    Ok(bytes)
}
fn scope_bytes(association: &OperationAssociation) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        association.binding.connection().instance_id(),
        &association.actor_ref,
        &association.project_id,
        &association.root_execution_id,
        &association.request_id,
    ))?)
}
fn tag(key: &[u8; 32], domain: &[u8], bytes: &[u8]) -> Result<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| anyhow::anyhow!("指纹密钥无效"))?;
    mac.update(domain);
    mac.update(&[0]);
    mac.update(bytes);
    Ok(mac.finalize().into_bytes().into())
}
fn verify_tag(key: &[u8; 32], domain: &[u8], bytes: &[u8], expected: &[u8; 32]) -> bool {
    let Ok(mut mac) = HmacSha256::new_from_slice(key) else {
        return false;
    };
    mac.update(domain);
    mac.update(&[0]);
    mac.update(bytes);
    mac.verify_slice(expected).is_ok()
}
fn canonical(value: &Value, depth: usize) -> Result<Value> {
    ensure!(depth <= 32, "操作参数嵌套过深");
    match value {
        Value::Object(object) => {
            ensure!(object.len() <= 1024, "操作参数对象过大");
            let sorted = object
                .iter()
                .map(|(key, value)| Ok((key.clone(), canonical(value, depth + 1)?)))
                .collect::<Result<BTreeMap<_, _>>>()?;
            Ok(Value::Object(sorted.into_iter().collect()))
        }
        Value::Array(array) => {
            ensure!(array.len() <= 4096, "操作参数数组过大");
            Ok(Value::Array(
                array
                    .iter()
                    .map(|value| canonical(value, depth + 1))
                    .collect::<Result<Vec<_>>>()?,
            ))
        }
        _ => Ok(value.clone()),
    }
}

#[cfg(all(test, unix))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum TestCommitFailure {
    BeforeWrite,
    AfterDurableWrite,
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::connections::identity::{
        ConnectionKind, SourceKind, SourceLifecycle, SourceRef, SourceScope,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    struct Fixture {
        root: PathBuf,
        association: OperationAssociation,
    }
    impl Fixture {
        fn new() -> Self {
            let base = std::env::var_os("EXM_TEST_TMPDIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp/opencode"));
            let root = base.join(format!("connection-ledger-{}", uuid::Uuid::new_v4()));
            let registrations = ConnectionRegistrationStore::open(&root).unwrap();
            let source = SourceRef::new(
                SourceKind::Software,
                "document-service",
                SourceScope::new(
                    registrations.instance_id(),
                    "owner",
                    "account-a",
                    Some("project-a".into()),
                )
                .unwrap(),
                Some("assistant".into()),
                SourceLifecycle::known("generation-1").unwrap(),
                "revision-1",
            )
            .unwrap();
            let connection = registrations
                .register(ConnectionKind::ExternalAgent, source, "同名助手")
                .unwrap();
            registrations.set_enabled(&connection, true).unwrap();
            let association = OperationAssociation {
                request_id: "request-1".into(),
                actor_ref: "actor-a".into(),
                project_id: "project-a".into(),
                session_id: "session-a".into(),
                root_execution_id: "root-a".into(),
                execution_id: "execution-a".into(),
                member_instance_id: Some("member-a".into()),
                evidence_session_id: "evidence-a".into(),
                binding: registrations.binding_for(&connection).unwrap(),
                capability_id: "document-write".into(),
                capability_revision: 1,
                authorization_revision: "grant-1".into(),
            };
            Self { root, association }
        }
        fn intent(&self) -> OperationIntent {
            OperationIntent {
                deadline_unix_ms: 2_000_000_000_000,
                budget_reservation_ref: "reservation-a".into(),
            }
        }
        fn prepare(&self, ledger: &ConnectionOperationLedger) -> PreparedOperation {
            ledger
                .prepare(
                    self.association.clone(),
                    &serde_json::json!({"document": "doc-a", "body": "fixture"}),
                    None,
                    self.intent(),
                )
                .unwrap()
        }
        fn queued(&self, ledger: &ConnectionOperationLedger) -> ConnectionOperation {
            let operation = self.prepare(ledger).operation;
            ledger
                .record_host(
                    operation.identity().operation_id(),
                    operation.revision(),
                    HostChange::transition(ExecutionState::Queued),
                )
                .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn 新根或更高能力并发不能覆盖原在途连接和实例的较小限制() {
        use super::super::operation_resources::ConnectionRootResourcePolicy;
        for same_connection in [true, false] {
            let fixture = Fixture::new();
            let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
            fixture.prepare(&ledger);
            let mut incoming = fixture.association.clone();
            incoming.request_id = "request-2".into();
            incoming.root_execution_id = "root-b".into();
            incoming.execution_id = "execution-b".into();
            if !same_connection {
                let registrations = ConnectionRegistrationStore::open(&fixture.root).unwrap();
                let source = SourceRef::new(
                    SourceKind::Software,
                    "another-document-service",
                    SourceScope::new(
                        registrations.instance_id(),
                        "owner",
                        "account-b",
                        Some("project-a".into()),
                    )
                    .unwrap(),
                    Some("another-assistant".into()),
                    SourceLifecycle::known("generation-1").unwrap(),
                    "revision-1",
                )
                .unwrap();
                let connection = registrations
                    .register(ConnectionKind::ExternalAgent, source, "其他助手")
                    .unwrap();
                registrations.set_enabled(&connection, true).unwrap();
                incoming.binding = registrations.binding_for(&connection).unwrap();
            }
            ledger
                .prepare(
                    incoming.clone(),
                    &serde_json::json!("second"),
                    None,
                    fixture.intent(),
                )
                .unwrap();
            let mut document = ledger.inner.state.lock().document.clone();
            let active_policy = ConnectionRootResourcePolicy::from_config(
                &crate::config::ConnectionFabricConfig::default(),
                if same_connection { 4 } else { 1 },
                1500,
                None,
                1000,
            )
            .unwrap();
            let incoming_policy = ConnectionRootResourcePolicy::from_config(
                &crate::config::ConnectionFabricConfig::default(),
                4,
                1500,
                None,
                1000,
            )
            .unwrap();
            for (index, association, policy, max_concurrency) in [
                (
                    0,
                    &fixture.association,
                    &active_policy,
                    if same_connection { 1 } else { 4 },
                ),
                (1, &incoming, &incoming_policy, 4),
            ] {
                document
                    .resource_roots
                    .push(ConnectionResourceRoot::new(association, policy.clone(), 1000).unwrap());
                document.operations[index].resources = Some(
                    ReservedConnectionResources::new(
                        association,
                        format!("reservation-{index}"),
                        1500,
                        &ConnectionResourceReservation {
                            policy,
                            max_response_bytes: 128,
                            max_concurrency,
                            cost_upper_bound: None,
                            require_hard_cost_limit: false,
                            enforced_cost: None,
                        },
                        1000,
                    )
                    .unwrap(),
                );
            }
            // 仅验证资源纯值算法，不把它当成已完成授权/发送的证据。
            claim_resource_slot(&mut document, 0, 1, 1000).unwrap();
            let before = serde_json::to_value(&document).unwrap();
            assert!(claim_resource_slot(&mut document, 1, 1, 1000).is_err());
            assert_eq!(
                serde_json::to_value(&document).unwrap(),
                before,
                "拒绝不得消费根计数或发布新槽"
            );
        }
    }

    #[test]
    fn 并发重复登记只持久化同一业务意图() {
        let fixture = Fixture::new();
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let barrier = Arc::new(Barrier::new(8));
        let threads = (0..8)
            .map(|_| {
                let ledger = ledger.clone();
                let barrier = barrier.clone();
                let association = fixture.association.clone();
                let intent = fixture.intent();
                std::thread::spawn(move || {
                    barrier.wait();
                    let result = ledger
                        .prepare(
                            association,
                            &serde_json::json!({"document": "doc-a", "body": "fixture"}),
                            None,
                            intent,
                        )
                        .unwrap();
                    (
                        result.created,
                        result.operation.identity().operation_id().to_owned(),
                    )
                })
            })
            .collect::<Vec<_>>();
        let results = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|(created, _)| *created).count(), 1);
        assert!(results.iter().all(|(_, id)| id == &results[0].1));
        assert_eq!(ledger.inner.state.lock().document.operations.len(), 1);
    }

    #[test]
    fn 同键异参及目标能力凭据和预算变化冲突且不存原文() {
        let fixture = Fixture::new();
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let params =
            serde_json::json!({"secretField": "fixture-canary-do-not-store", "lowEntropy": "1234"});
        let credential = CredentialReference::new(
            fixture.association.binding.source().clone(),
            uuid::Uuid::new_v4().to_string(),
            1,
        )
        .unwrap();
        let first = ledger
            .prepare(
                fixture.association.clone(),
                &params,
                Some(&credential),
                fixture.intent(),
            )
            .unwrap();
        let same = ledger
            .prepare(
                fixture.association.clone(),
                &params,
                Some(&credential),
                fixture.intent(),
            )
            .unwrap();
        assert!(!same.created);
        assert_eq!(same.operation.identity(), first.operation.identity());
        assert!(ledger.prepare(fixture.association.clone(), &serde_json::json!({"secretField": "fixture-canary-do-not-store", "lowEntropy": "4321"}), Some(&credential), fixture.intent()).is_err());
        for field in ["session", "capability", "authorization"] {
            let mut changed = fixture.association.clone();
            match field {
                "session" => changed.session_id = "session-b".into(),
                "capability" => changed.capability_revision += 1,
                _ => changed.authorization_revision = "grant-2".into(),
            }
            assert!(ledger
                .prepare(changed, &params, Some(&credential), fixture.intent())
                .is_err());
        }
        let mut intent = fixture.intent();
        intent.deadline_unix_ms += 1;
        assert!(ledger
            .prepare(
                fixture.association.clone(),
                &params,
                Some(&credential),
                intent
            )
            .is_err());
        let changed_credential =
            CredentialReference::new(credential.source().clone(), credential.credential_id(), 2)
                .unwrap();
        assert!(ledger
            .prepare(
                fixture.association.clone(),
                &params,
                Some(&changed_credential),
                fixture.intent()
            )
            .is_err());
        let stored =
            std::fs::read_to_string(fixture.root.join(COLLECTION).join("ledger.json")).unwrap();
        assert!(!stored.contains("fixture-canary-do-not-store"));
        assert!(!stored.contains("\"1234\""));
        assert!(!stored.contains("lowEntropy"));
        assert!(!serde_json::to_string(&first.operation)
            .unwrap()
            .contains("parameterTag"));
    }

    #[test]
    fn 规范化对象键序不改变指纹而调用者与根执行隔离() {
        let fixture = Fixture::new();
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let first: Value = serde_json::from_str(r#"{"z":1,"a":{"y":2,"b":3}}"#).unwrap();
        let reordered: Value = serde_json::from_str(r#"{"a":{"b":3,"y":2},"z":1}"#).unwrap();
        assert!(
            ledger
                .prepare(fixture.association.clone(), &first, None, fixture.intent())
                .unwrap()
                .created
        );
        assert!(
            !ledger
                .prepare(
                    fixture.association.clone(),
                    &reordered,
                    None,
                    fixture.intent()
                )
                .unwrap()
                .created
        );
        for root in [false, true] {
            let mut association = fixture.association.clone();
            if root {
                association.root_execution_id = "root-b".into();
            } else {
                association.actor_ref = "actor-b".into();
            }
            assert!(
                ledger
                    .prepare(association, &first, None, fixture.intent())
                    .unwrap()
                    .created
            );
        }
    }

    #[test]
    fn 两个打开句柄并发领取发送权只能成功一次且旧状态不能覆盖() {
        let fixture = Fixture::new();
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let other = ConnectionOperationLedger::open(fixture.root.join(".")).unwrap();
        let operation = fixture.queued(&ledger);
        let expected = operation.revision();
        let id = operation.identity().operation_id().to_owned();
        let counter = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let threads = [ledger.clone(), other]
            .into_iter()
            .map(|ledger| {
                let counter = counter.clone();
                let barrier = barrier.clone();
                let id = id.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    if ledger.begin_dispatch(&id, expected).is_ok() {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                })
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(
            ledger.get(&id).unwrap().unwrap().effect(),
            EffectState::Unknown
        );
        assert!(ledger
            .record_host(
                &id,
                expected,
                HostChange::transition(ExecutionState::Failed)
            )
            .is_err());
    }

    #[test]
    fn 写入或耐久确认失败均零发送且句柄关闭() {
        for failure in [
            TestCommitFailure::BeforeWrite,
            TestCommitFailure::AfterDurableWrite,
        ] {
            let fixture = Fixture::new();
            let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
            let operation = fixture.queued(&ledger);
            let id = operation.identity().operation_id().to_owned();
            *ledger.inner.fail_commit.lock() = Some(failure);
            let sends = AtomicUsize::new(0);
            if ledger.begin_dispatch(&id, operation.revision()).is_ok() {
                sends.fetch_add(1, Ordering::SeqCst);
            }
            assert_eq!(sends.load(Ordering::SeqCst), 0);
            assert!(fixture.prepare_result(&ledger).is_err());
            assert!(ConnectionOperationLedger::open(&fixture.root).is_err());
            drop(ledger);
            let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
            let restored = reopened.get(&id).unwrap().unwrap();
            if failure == TestCommitFailure::AfterDurableWrite {
                assert_eq!(restored.execution(), ExecutionState::Unknown);
                assert_eq!(restored.effect(), EffectState::Unknown);
                assert!(reopened.begin_dispatch(&id, restored.revision()).is_err());
            } else {
                assert_eq!(restored.effect(), EffectState::NotSent);
            }
        }
    }
    impl Fixture {
        fn prepare_result(&self, ledger: &ConnectionOperationLedger) -> Result<PreparedOperation> {
            ledger.prepare(
                self.association.clone(),
                &serde_json::json!({"document": "doc-a", "body": "fixture"}),
                None,
                self.intent(),
            )
        }
    }

    #[test]
    fn 发送后丢回执重开不重放且原预算和关联不变() {
        let fixture = Fixture::new();
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = fixture.queued(&ledger);
        let id = operation.identity().operation_id().to_owned();
        ledger.begin_dispatch(&id, operation.revision()).unwrap();
        drop(ledger);
        let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let result = fixture.prepare(&reopened);
        assert!(!result.created);
        assert_eq!(result.operation.identity().operation_id(), id);
        assert_eq!(
            result.operation.identity().association(),
            &fixture.association
        );
        assert_eq!(result.operation.execution(), ExecutionState::Unknown);
        assert!(reopened
            .begin_dispatch(&id, result.operation.revision())
            .is_err());
        assert_eq!(
            reopened.inner.state.lock().document.operations[0].intent,
            fixture.intent()
        );
    }

    #[test]
    fn 真实文件替换失败不授予发送权也不发布新内存() {
        let fixture = Fixture::new();
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = fixture.queued(&ledger);
        let id = operation.identity().operation_id().to_owned();
        let path = fixture.root.join(COLLECTION).join("ledger.json");
        let backup = fixture.root.join("committed-ledger-backup.json");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(ledger.begin_dispatch(&id, operation.revision()).is_err());
        assert_eq!(
            ledger.inner.state.lock().operations[0].effect(),
            EffectState::NotSent
        );
        assert!(ledger.get(&id).is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        drop(ledger);
        let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
        assert_eq!(
            reopened.get(&id).unwrap().unwrap().effect(),
            EffectState::NotSent
        );
    }

    #[test]
    fn 缺失损坏跨实例账本不可当空集合恢复() {
        let fixture = Fixture::new();
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        fixture.prepare(&ledger);
        drop(ledger);
        let path = fixture.root.join(COLLECTION).join("ledger.json");
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"not-json").unwrap();
        assert!(ConnectionOperationLedger::open(&fixture.root).is_err());
        let mut document: Value = serde_json::from_slice(&original).unwrap();
        document["instanceId"] = Value::String(uuid::Uuid::new_v4().to_string());
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(ConnectionOperationLedger::open(&fixture.root).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(ConnectionOperationLedger::open(&fixture.root).is_err());
    }
}
