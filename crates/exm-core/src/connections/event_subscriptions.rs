//! 软件业务事件的内部领域边界：接收、触发准入、宿主报告启动三者分离。
//!
//! 不提供生产 authority、HTTP 路由、watcher、Core/chat 或自动恢复任务。旧 webhook
//! 的激活组回退不能作为本模块的执行 owner。配置 enabled、管理登录、远端正文及
//! grant 本身均不能批准自动化规则；每次签发/领取/启动须借用真实宿主 owner。
//! 同根只允许一个进程写入；规范化路径及 clone 共锁。耐久提交未知会跨 Drop 保持
//! 本进程关闩。重开只读恢复，票据秘密不恢复，pending 须逐条明确确认，claimed
//! 永不重领。没有跨进程事务、抗受信目录回滚或远端恰好一次的承诺。

use super::authorization::{ConnectionGrant, ConnectionOperationOwner};
use super::identity::{ConnectionKind, ConnectionRef, RegistrationBinding, SourceKind};
use super::registration_store::ConnectionRegistrationStore;
use crate::fsdb::FsDb;
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

const COLLECTION: &str = "connection_event_subscriptions";
const DOCUMENT: &str = "state";
const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_RULES: usize = 128; // 包括撤销墓碑，不删除身份/拒绝证据腾空间。
const MAX_RECEIPTS: usize = 4096;
const MAX_PENDING: usize = 128;
const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;
const MAX_OPEN_ROOTS: usize = 64;
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_RULE_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_TICKET_MS: u64 = 60_000;
const MAX_CURRENT_MS: u64 = 1000;
type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SoftwareEventLimits {
    pub max_body_bytes: usize,
    pub candidates_per_minute: usize,
    pub max_pending: usize,
    pub max_pending_bytes: usize,
    pub max_triggers: u16,
    pub max_causal_depth: usize,
    pub max_causal_triggers: usize,
}
impl Default for SoftwareEventLimits {
    fn default() -> Self {
        Self {
            max_body_bytes: MAX_BODY_BYTES,
            candidates_per_minute: 60,
            max_pending: MAX_PENDING,
            max_pending_bytes: MAX_PENDING_BYTES,
            max_triggers: 64,
            max_causal_depth: 4,
            max_causal_triggers: 16,
        }
    }
}
impl SoftwareEventLimits {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_BODY_BYTES).contains(&self.max_body_bytes)
                && (1..=60).contains(&self.candidates_per_minute)
                && (1..=MAX_PENDING).contains(&self.max_pending)
                && (1..=MAX_PENDING_BYTES).contains(&self.max_pending_bytes)
                && (1..=64).contains(&self.max_triggers)
                && (1..=4).contains(&self.max_causal_depth)
                && (1..=16).contains(&self.max_causal_triggers),
            "事件限额须为非零有界值"
        );
        Ok(())
    }
}

/// 只从真实 grant 视图复制原目标；没有 Deserialize/公开字段，event 无法构造它。
/// 仍不是规则批准：authority 必须另外核对用户明确批准的自动化及当前执行底座。
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SoftwareEventRule {
    id: String,
    owner: ConnectionOperationOwner,
    binding: RegistrationBinding,
    grant_id: String,
    grant_revision: String,
    capability_id: String,
    capability_revision: u64,
    grant_expires_at_ms: u64,
    event_types: BTreeSet<String>,
    expires_at_ms: u64,
    limits: SoftwareEventLimits,
}
impl SoftwareEventRule {
    pub(crate) fn from_grant(
        id: String,
        grant: &ConnectionGrant,
        event_types: BTreeSet<String>,
        expires_at_ms: u64,
        limits: SoftwareEventLimits,
        now_ms: u64,
    ) -> Result<Self> {
        ensure!(grant.active_at(now_ms), "事件规则需要当前有效的原 grant");
        let request = grant.request();
        let rule = Self {
            id,
            owner: request.owner.clone(),
            binding: request.binding.clone(),
            grant_id: grant.id().into(),
            grant_revision: grant.authorization_revision(),
            capability_id: request.capability.id.clone(),
            capability_revision: request.capability.revision,
            grant_expires_at_ms: request.expires_at_ms,
            event_types,
            expires_at_ms,
            limits,
        };
        rule.validate(rule.binding.connection().instance_id())?;
        ensure!(
            now_ms > 0
                && now_ms < rule.expires_at_ms
                && rule.expires_at_ms - now_ms <= MAX_RULE_LIFETIME_MS,
            "事件规则期限无效"
        );
        Ok(rule)
    }
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
    pub(crate) fn owner(&self) -> &ConnectionOperationOwner {
        &self.owner
    }
    pub(crate) fn binding(&self) -> &RegistrationBinding {
        &self.binding
    }
    pub(crate) fn grant_id(&self) -> &str {
        &self.grant_id
    }
    pub(crate) fn grant_revision(&self) -> &str {
        &self.grant_revision
    }
    pub(crate) fn capability_id(&self) -> &str {
        &self.capability_id
    }
    pub(crate) fn capability_revision(&self) -> u64 {
        self.capability_revision
    }
    pub(crate) fn event_types(&self) -> &BTreeSet<String> {
        &self.event_types
    }
    pub(crate) fn grant_expires_at_ms(&self) -> u64 {
        self.grant_expires_at_ms
    }
    pub(crate) fn expires_at_ms(&self) -> u64 {
        self.expires_at_ms
    }
    pub(crate) fn limits(&self) -> SoftwareEventLimits {
        self.limits
    }
    fn validate(&self, instance: &str) -> Result<()> {
        reference(&self.id)?;
        self.owner.validate()?;
        uuid(&self.grant_id)?;
        reference(&self.capability_id)?;
        self.limits.validate()?;
        ensure!(
            self.binding.connection().instance_id() == instance
                && self.binding.connection().kind() == ConnectionKind::Software
                && self.binding.source().kind() == SourceKind::Software
                && self.binding.source().lifecycle().is_known()
                && self.binding.source().subresource_id().is_some()
                && self.binding.source().scope().project_id()
                    == Some(self.owner.project_id.as_str()),
            "软件事件须绑定当前安装、软件账户/资源和原项目"
        );
        let prefix = format!("grant:{}:", self.grant_id);
        let revision = self
            .grant_revision
            .strip_prefix(prefix.as_str())
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0);
        ensure!(
            self.capability_revision > 0
                && revision
                    .is_some_and(|revision| self.grant_revision
                        == format!("grant:{}:{revision}", self.grant_id))
                && !self.event_types.is_empty()
                && self.event_types.len() <= 16
                && self.expires_at_ms > 0
                && self.expires_at_ms <= self.grant_expires_at_ms,
            "事件规则版本、白名单或期限无效"
        );
        for kind in &self.event_types {
            reference(kind)?;
        }
        Ok(())
    }
}

// 只有受信磁盘文档可反序列化规则；不能提供 wire -> SoftwareEventRule 的公开转换。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRuleSpec {
    id: String,
    owner: ConnectionOperationOwner,
    binding: RegistrationBinding,
    grant_id: String,
    grant_revision: String,
    capability_id: String,
    capability_revision: u64,
    grant_expires_at_ms: u64,
    event_types: BTreeSet<String>,
    expires_at_ms: u64,
    limits: SoftwareEventLimits,
}
impl StoredRuleSpec {
    fn rule(&self) -> SoftwareEventRule {
        SoftwareEventRule {
            id: self.id.clone(),
            owner: self.owner.clone(),
            binding: self.binding.clone(),
            grant_id: self.grant_id.clone(),
            grant_revision: self.grant_revision.clone(),
            capability_id: self.capability_id.clone(),
            capability_revision: self.capability_revision,
            grant_expires_at_ms: self.grant_expires_at_ms,
            event_types: self.event_types.clone(),
            expires_at_ms: self.expires_at_ms,
            limits: self.limits,
        }
    }
    fn from_rule(rule: &SoftwareEventRule) -> Self {
        Self {
            id: rule.id.clone(),
            owner: rule.owner.clone(),
            binding: rule.binding.clone(),
            grant_id: rule.grant_id.clone(),
            grant_revision: rule.grant_revision.clone(),
            capability_id: rule.capability_id.clone(),
            capability_revision: rule.capability_revision,
            grant_expires_at_ms: rule.grant_expires_at_ms,
            event_types: rule.event_types.clone(),
            expires_at_ms: rule.expires_at_ms,
            limits: rule.limits,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EventSubscriptionRef {
    pub rule_id: String,
    pub generation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventAuthorityPhase {
    ApproveRule,
    IssueTicket,
    ConfirmRule,
    ConfirmPending,
    ClaimTrigger,
    StartTask,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventAccessPhase {
    Observe,
    Revoke,
    AbandonPending,
}

type EventAccessCallback<'a> = dyn FnMut(Instant, &dyn Fn() -> Result<()>) -> Result<()> + 'a;

/// 私有借用式宿主扩展点，无默认允许实现。None 直接拒绝，不能从请求/body 选择实现。
/// with_current 必须在当前 grant→登记→来源/适配器→配置/自动化/目标/根 owner 同步
/// 段内恰好调用一次；核对完整 rule、明确批准、当前权限/预算/取消及期限。仅给 enabled
/// 或目录管理员返回 Ok 是无效实现。回调不能跨 await、重入本模块或反向获取外层锁。
/// admitted 的期限是本次当前检查的最短期限，最多 1 秒，不刷新原业务截止。
pub(crate) trait ConnectionEventAuthority: Send + Sync {
    /// 历史访问的当前权限，与 grant 可执行/过期/来源启用状态分开。宿主必须按原
    /// ACL/grant→登记→来源/目标 owner→event 的锁顺序，持有外层锁恰好调用一次
    /// accessed，并在返回前再次核验同一完整 rule 的当前访问权。不能只查目录管理员。
    /// until 是最短的单调 ACL 期限；模块另从等待任何锁之前起计最多 1 秒。
    /// current 只借用已持有的外层 guard/当前撤权状态，不得获取任何外层锁、重入
    /// event、跨 await 或缓存。模块在取得 event 锁、最终 rename 前及交付前调用它，
    /// 因而不能以早先 Ok、请求正文或解码快照伪造最终访问事实。没有默认实现。
    fn with_access<'callback>(
        &self,
        rule: &SoftwareEventRule,
        phase: EventAccessPhase,
        accessed: &'callback mut EventAccessCallback<'callback>,
    ) -> Result<()>;
    fn with_current(
        &self,
        rule: &SoftwareEventRule,
        phase: EventAuthorityPhase,
        now_ms: u64,
        admitted: &mut dyn FnMut(u64) -> Result<()>,
    ) -> Result<()>;
}

/// 全文原始字节 HMAC；闭合 envelope 不允许 actor/session/授权/计数/因果深度字段。
/// data 是唯一外部文本，不能解释成命令；相同语义但字节不同也不是相同回执。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SoftwareEventEnvelope {
    pub schema_version: u16,
    pub ticket_ref: String,
    pub subscription: EventSubscriptionRef,
    pub subscription_revision: u64,
    pub connection: ConnectionRef,
    pub source_revision: String,
    pub grant_revision: String,
    pub account_ref: String,
    pub resource_ref: String,
    pub event_id: String,
    pub sequence: u64,
    pub occurred_at_ms: u64,
    pub event_type: String,
    pub cause_ref: Option<String>,
    pub data: String,
}

/// 秘密只在本进程/原适配器持有；没有 Debug/Clone/Serde，不写入持久快照/审计。
pub(crate) struct EventCallbackTicket {
    ticket_ref: String,
    secret: [u8; 32],
}
impl EventCallbackTicket {
    pub(crate) fn ticket_ref(&self) -> &str {
        &self.ticket_ref
    }
    pub(crate) fn signing_secret(&self) -> &[u8; 32] {
        &self.secret
    }
}
/// 原适配器/宿主确定票据的事件起因，不从通知正文选择。写回回执必须沿用宿主
/// 给出的 cause_ref；来源无法区分独立通知与写回时，真实 owner 不得批准其触发。
pub(crate) enum EventTicketOrigin<'a> {
    ExternalNotification,
    CausedBy(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EventReceiveDisposition {
    Pending,
    Duplicate,
    Stale,
    Closed,
    RecoveryRequired,
    RateLimited,
    QueueFull,
    PayloadLimit,
    EventTypeDenied,
    CausalLoop,
    CausalLimit,
    UnknownCause,
    TriggerLimit,
    CapacityClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DeliveryState {
    NotQueued,
    Pending,
    Claimed,
    Unknown,
    HostReportedStarted,
    Abandoned,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TicketRegistration {
    id: String,
    issued_at_ms: u64,
    expires_at_ms: u64,
    cause_ref: Option<String>,
}
struct LiveTicket {
    secret: [u8; 32],
    deadline: Instant,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRule {
    reference: EventSubscriptionRef,
    revision: u64,
    spec: StoredRuleSpec,
    issued_at_ms: u64,
    revoked_at_ms: Option<u64>,
    closed_for_unknown: bool,
    last_sequence: u64,
    triggers: u16,
    ticket_issues: u8,
    ticket: Option<TicketRegistration>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Receipt {
    subscription: EventSubscriptionRef,
    event_id: String,
    event_type: String,
    sequence: u64,
    body_tag: [u8; 32],
    received_at_ms: u64,
    disposition: EventReceiveDisposition,
    state: DeliveryState,
    data: Option<String>,
    cause: Option<StoredCause>,
    claim_id: Option<String>,
    host_task_ref: Option<String>,
    confirmed_at_ms: Option<u64>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuleHop {
    rule_id: String,
    generation: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredCause {
    reference: String,
    root_id: String,
    parent_ref: Option<String>,
    path: Vec<RuleHop>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CauseRoot {
    id: String,
    owner: ConnectionOperationOwner,
    fired_rules: Vec<String>,
    limit: usize,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConnectionRate {
    connection: ConnectionRef,
    times_ms: Vec<u64>,
    limit: usize,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventDocument {
    schema_version: u16,
    instance_id: String,
    fingerprint_key: [u8; 32],
    revision: u64,
    last_now_ms: u64,
    capacity_closed: bool,
    rules: Vec<StoredRule>,
    receipts: Vec<Receipt>,
    causes: Vec<StoredCause>,
    roots: Vec<CauseRoot>,
    rates: Vec<ConnectionRate>,
}
struct EventState {
    document: EventDocument,
    live_tickets: HashMap<String, LiveTicket>,
    unconfirmed_rules: HashSet<String>,
    unconfirmed_pending: HashSet<(String, String)>,
}
struct EventInner {
    db: FsDb,
    registrations: ConnectionRegistrationStore,
    state: Mutex<EventState>,
    unavailable: AtomicBool,
}
struct OpenRoot {
    weak: Weak<EventInner>,
    quarantine: Option<Arc<EventInner>>,
}
static OPEN_ROOTS: OnceLock<Mutex<HashMap<PathBuf, OpenRoot>>> = OnceLock::new();

#[derive(Clone)]
pub(crate) struct ConnectionEventSubscriptions {
    inner: Arc<EventInner>,
}

/// 仅有界安全元数据，无正文、秘密、私有正文 HMAC 或可重放票据。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventSubscriptionView {
    pub reference: EventSubscriptionRef,
    pub revision: u64,
    pub revoked: bool,
    pub recovery_required: bool,
    pub closed_for_unknown: bool,
    pub storage_unknown: bool,
    pub capacity_closed: bool,
    pub last_sequence: u64,
    pub received: usize,
    pub pending: usize,
    pub pending_bytes: usize,
    pub triggers_admitted: u16,
    pub host_reported_started: usize,
    pub unknown_claims: usize,
    pub rejected: usize,
    pub dispositions: Vec<EventDispositionCount>,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventDispositionCount {
    pub reason: EventReceiveDisposition,
    pub count: usize,
}

impl ConnectionEventSubscriptions {
    /// 懒只读打开：未有事件集合时不创建文档/订阅，更不会启动 watcher 或远程通信。
    pub(crate) fn open(registrations: &ConnectionRegistrationStore) -> Result<Self> {
        let root = registrations.data_root().canonicalize()?;
        let mut stores = OPEN_ROOTS.get_or_init(Mutex::default).lock();
        stores.retain(|_, slot| slot.quarantine.is_some() || slot.weak.strong_count() > 0);
        if let Some(inner) = stores.get(&root).and_then(|slot| slot.weak.upgrade()) {
            return Ok(Self { inner });
        }
        ensure!(
            stores.len() < MAX_OPEN_ROOTS,
            "事件存储打开根目录数量已满，未知关闩不能丢弃"
        );
        let db = FsDb::open(&root)?;
        let stored = db.get_bounded::<EventDocument>(COLLECTION, DOCUMENT, MAX_DOCUMENT_BYTES)?;
        let mut document = match stored {
            Some(document) => {
                document.validate(registrations.instance_id())?;
                document
            }
            None => {
                ensure!(
                    !root.join(COLLECTION).try_exists()?,
                    "事件文档缺失，不能清空重放/撤销证据"
                );
                EventDocument {
                    schema_version: 1,
                    instance_id: registrations.instance_id().into(),
                    fingerprint_key: random_key(),
                    revision: 1,
                    last_now_ms: 0,
                    capacity_closed: false,
                    rules: Vec::new(),
                    receipts: Vec::new(),
                    causes: Vec::new(),
                    roots: Vec::new(),
                    rates: Vec::new(),
                }
            }
        };
        // 崩溃前领取/启动意图没有可恢复的执行权。只派生只读 unknown 关闩，
        // 不落盘、不查询或重放；确认规则也不能抹去该未知归属。
        for rule in &mut document.rules {
            if document.receipts.iter().any(|receipt| {
                receipt.subscription == rule.reference
                    && matches!(
                        receipt.state,
                        DeliveryState::Claimed | DeliveryState::Unknown
                    )
            }) {
                rule.closed_for_unknown = true;
            }
        }
        let unconfirmed_rules = document
            .rules
            .iter()
            .filter(|rule| rule.revoked_at_ms.is_none())
            .map(|rule| rule.reference.generation.clone())
            .collect();
        let unconfirmed_pending = document
            .receipts
            .iter()
            .filter(|receipt| receipt.state == DeliveryState::Pending)
            .map(|receipt| pending_key(&receipt.subscription, &receipt.event_id))
            .collect();
        let inner = Arc::new(EventInner {
            db,
            registrations: registrations.clone(),
            unavailable: AtomicBool::new(false),
            state: Mutex::new(EventState {
                document,
                live_tickets: HashMap::new(),
                unconfirmed_rules,
                unconfirmed_pending,
            }),
        });
        stores.insert(
            root,
            OpenRoot {
                weak: Arc::downgrade(&inner),
                quarantine: None,
            },
        );
        Ok(Self { inner })
    }

    pub(crate) fn approve(
        &self,
        rule: SoftwareEventRule,
        authority: Option<&dyn ConnectionEventAuthority>,
        now_ms: u64,
    ) -> Result<EventSubscriptionRef> {
        rule.validate(self.inner.registrations.instance_id())?;
        ensure!(
            now_ms > 0
                && now_ms < rule.expires_at_ms
                && rule.expires_at_ms - now_ms <= MAX_RULE_LIFETIME_MS,
            "事件规则期限无效"
        );
        self.current(
            &rule,
            EventAuthorityPhase::ApproveRule,
            authority,
            now_ms,
            |window| {
                let mut state = self.inner.state.lock();
                self.inner.ready(&state, now_ms)?;
                ensure!(
                    state.document.rules.len() < MAX_RULES && !state.document.capacity_closed,
                    "事件规则容量已满"
                );
                ensure!(
                    state
                        .document
                        .rules
                        .iter()
                        .rev()
                        .find(|old| old.spec.id == rule.id)
                        .is_none_or(|old| old.revoked_at_ms.is_some()),
                    "同 ID 规则尚未撤销，禁止原位换目标"
                );
                let reference = EventSubscriptionRef {
                    rule_id: rule.id.clone(),
                    generation: uuid::Uuid::new_v4().to_string(),
                };
                let mut next = state.document.clone();
                next.rules.push(StoredRule {
                    reference: reference.clone(),
                    revision: 1,
                    spec: StoredRuleSpec::from_rule(&rule),
                    issued_at_ms: now_ms,
                    revoked_at_ms: None,
                    closed_for_unknown: false,
                    last_sequence: 0,
                    triggers: 0,
                    ticket_issues: 0,
                    ticket: None,
                });
                if let Some(rate) = next
                    .rates
                    .iter_mut()
                    .find(|rate| &rate.connection == rule.binding.connection())
                {
                    rate.limit = rate.limit.min(rule.limits.candidates_per_minute);
                }
                window.commit(&self.inner, &mut state, next, now_ms)?;
                window.check()?;
                Ok(reference)
            },
        )
    }

    /// 撤销只要求历史归属访问；过期/关开关不能阻止撤销。CAS 绑定完整规则代际。
    pub(crate) fn revoke(
        &self,
        reference: &EventSubscriptionRef,
        expected_revision: u64,
        authority: Option<&dyn ConnectionEventAuthority>,
        now_ms: u64,
    ) -> Result<()> {
        self.access(
            reference,
            EventAccessPhase::Revoke,
            authority,
            |rule, window| {
                let mut state = self.inner.state.lock();
                window.check()?;
                self.inner.ready(&state, now_ms)?;
                let index = access_rule_index(&state.document, reference, rule)?;
                let old = &state.document.rules[index];
                ensure!(old.revision == expected_revision, "事件规则 revision 冲突");
                if old.revoked_at_ms.is_some() {
                    return window.check();
                }
                let mut next = state.document.clone();
                next.rules[index].revision = next.rules[index]
                    .revision
                    .checked_add(1)
                    .context("事件规则版本耗尽")?;
                next.rules[index].revoked_at_ms = Some(now_ms);
                let ticket = next.rules[index].ticket.take().map(|ticket| ticket.id);
                window.commit(&self.inner, &mut state, next, now_ms)?;
                if let Some(ticket) = ticket {
                    state.live_tickets.remove(&ticket);
                }
                window.check()
            },
        )
    }

    pub(crate) fn issue_ticket(
        &self,
        reference: &EventSubscriptionRef,
        origin: EventTicketOrigin<'_>,
        expires_at_ms: u64,
        authority: Option<&dyn ConnectionEventAuthority>,
        now_ms: u64,
    ) -> Result<EventCallbackTicket> {
        let rule = self.rule(reference)?;
        ensure!(
            expires_at_ms > now_ms
                && expires_at_ms - now_ms <= MAX_TICKET_MS
                && expires_at_ms <= rule.expires_at_ms,
            "事件回调票据须短时且不超出原规则/grant"
        );
        self.current(
            &rule,
            EventAuthorityPhase::IssueTicket,
            authority,
            now_ms,
            |window| {
                let mut state = self.inner.state.lock();
                self.inner.ready(&state, now_ms)?;
                let index = active_rule(&state, reference, now_ms)?;
                ensure!(
                    state.document.rules[index].ticket_issues < 8,
                    "事件票据签发次数已满"
                );
                let cause_ref =
                    match origin {
                        EventTicketOrigin::ExternalNotification => None,
                        EventTicketOrigin::CausedBy(reference) => {
                            uuid(reference)?;
                            let cause = state
                                .document
                                .causes
                                .iter()
                                .find(|cause| cause.reference == reference)
                                .context("宿主因果票据不存在")?;
                            ensure!(
                                state.document.roots.iter().any(
                                    |root| root.id == cause.root_id && root.owner == rule.owner
                                ),
                                "不能借用其他 owner 的因果票据"
                            );
                            Some(reference.to_owned())
                        }
                    };
                let mut next = state.document.clone();
                let old_ticket = next.rules[index].ticket.take().map(|ticket| ticket.id);
                let ticket = EventCallbackTicket {
                    ticket_ref: uuid::Uuid::new_v4().to_string(),
                    secret: random_key(),
                };
                next.rules[index].ticket_issues += 1;
                next.rules[index].ticket = Some(TicketRegistration {
                    id: ticket.ticket_ref.clone(),
                    issued_at_ms: now_ms,
                    expires_at_ms,
                    cause_ref,
                });
                let deadline = window
                    .started
                    .checked_add(Duration::from_millis(expires_at_ms - now_ms))
                    .context("事件票据期限溢出")?;
                window.commit(&self.inner, &mut state, next, now_ms)?;
                if let Some(old) = old_ticket {
                    state.live_tickets.remove(&old);
                }
                state.live_tickets.insert(
                    ticket.ticket_ref.clone(),
                    LiveTicket {
                        secret: ticket.secret,
                        deadline,
                    },
                );
                window.check()?;
                Ok(ticket)
            },
        )
    }

    /// 只登记认证后的数据候选，不签发执行权限，不排队重复/乱序事件，也不调用宿主。
    pub(crate) fn receive(
        &self,
        ticket_ref: &str,
        signature: &str,
        bytes: &[u8],
        now_ms: u64,
    ) -> Result<EventReceiveDisposition> {
        uuid(ticket_ref)?;
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_BODY_BYTES,
            "事件原始正文超限"
        );
        let mut state = self.inner.state.lock();
        self.inner.ready(&state, now_ms)?;
        let index = state
            .document
            .rules
            .iter()
            .position(|rule| {
                rule.ticket
                    .as_ref()
                    .is_some_and(|ticket| ticket.id == ticket_ref)
            })
            .context("事件认证无效或已关闭")?;
        let rule = &state.document.rules[index];
        let ticket = rule.ticket.as_ref().context("事件认证无效或已关闭")?;
        let live = state
            .live_tickets
            .get(ticket_ref)
            .context("事件票据不恢复，须重新明确签发")?;
        let ticket_deadline = live.deadline;
        ensure!(
            now_ms >= ticket.issued_at_ms
                && now_ms < ticket.expires_at_ms
                && Instant::now() < live.deadline,
            "事件认证已过期"
        );
        verify_signature(&live.secret, bytes, signature)?;
        let envelope: SoftwareEventEnvelope =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("事件格式或字段无效"))?;
        validate_envelope(&envelope, rule, ticket, now_ms)?;
        let tag = fingerprint(&state.document.fingerprint_key, bytes)?;
        if state.document.receipts.iter().any(|old| {
            old.event_id == envelope.event_id
                && old.subscription != envelope.subscription
                && state.document.rules.iter().any(|old_rule| {
                    old_rule.reference == old.subscription
                        && old_rule.spec.binding.connection() == rule.spec.binding.connection()
                        && old_rule.spec.binding.source().scope().account_id()
                            == rule.spec.binding.source().scope().account_id()
                        && old_rule.spec.binding.source().subresource_id()
                            == rule.spec.binding.source().subresource_id()
                })
        }) {
            return Ok(EventReceiveDisposition::Duplicate);
        }
        if let Some(old) = state.document.receipts.iter().find(|old| {
            old.subscription == envelope.subscription && old.event_id == envelope.event_id
        }) {
            ensure!(
                old.sequence == envelope.sequence
                    && verifies(&state.document.fingerprint_key, bytes, &old.body_tag),
                "事件 ID 与完整正文冲突"
            );
            return Ok(EventReceiveDisposition::Duplicate);
        }
        if envelope.sequence <= rule.last_sequence {
            return Ok(EventReceiveDisposition::Stale);
        }
        if rule.revoked_at_ms.is_some()
            || rule.closed_for_unknown
            || now_ms >= rule.spec.expires_at_ms
        {
            return Ok(EventReceiveDisposition::Closed);
        }
        if state.unconfirmed_rules.contains(&rule.reference.generation) {
            return Ok(EventReceiveDisposition::RecoveryRequired);
        }
        if state.document.capacity_closed {
            return Ok(EventReceiveDisposition::CapacityClosed);
        }
        let mut next = state.document.clone();
        if next.receipts.len() >= MAX_RECEIPTS || next.roots.len() >= MAX_RECEIPTS {
            next.capacity_closed = true;
            self.inner.commit(&mut state, next, now_ms, &|| Ok(()))?;
            return Ok(EventReceiveDisposition::CapacityClosed);
        }
        let spec = &rule.spec;
        let (pending, pending_bytes) = pending_for(&next, spec.binding.connection());
        let (pending_limit, byte_limit) = next
            .rules
            .iter()
            .filter(|rule| rule.spec.binding.connection() == spec.binding.connection())
            .fold(
                (spec.limits.max_pending, spec.limits.max_pending_bytes),
                |(count, bytes), rule| {
                    (
                        count.min(rule.spec.limits.max_pending),
                        bytes.min(rule.spec.limits.max_pending_bytes),
                    )
                },
            );
        let rate_limit = next
            .rules
            .iter()
            .filter(|rule| rule.spec.binding.connection() == spec.binding.connection())
            .fold(spec.limits.candidates_per_minute, |limit, rule| {
                limit.min(rule.spec.limits.candidates_per_minute)
            });
        let global_bytes: usize = next
            .receipts
            .iter()
            .filter_map(|receipt| receipt.data.as_ref())
            .map(String::len)
            .sum();
        let global_pending = next
            .receipts
            .iter()
            .filter(|receipt| receipt.state == DeliveryState::Pending)
            .count();
        let mut disposition = if bytes.len() > spec.limits.max_body_bytes {
            EventReceiveDisposition::PayloadLimit
        } else if !spec.event_types.contains(&envelope.event_type) {
            EventReceiveDisposition::EventTypeDenied
        } else if rule.triggers >= spec.limits.max_triggers {
            EventReceiveDisposition::TriggerLimit
        } else if pending >= pending_limit
            || global_pending >= MAX_PENDING
            || pending_bytes.saturating_add(envelope.data.len()) > byte_limit
            || global_bytes.saturating_add(envelope.data.len()) > MAX_PENDING_BYTES
        {
            EventReceiveDisposition::QueueFull
        } else {
            EventReceiveDisposition::Pending
        };
        // 同连接所有规则共享滚动窗口，并与仍保存的更紧限制求交，不靠换规则涨配额。
        let rate_index = match next
            .rates
            .iter()
            .position(|rate| &rate.connection == spec.binding.connection())
        {
            Some(index) => index,
            None => {
                next.rates.push(ConnectionRate {
                    connection: spec.binding.connection().clone(),
                    times_ms: Vec::new(),
                    limit: spec.limits.candidates_per_minute,
                });
                next.rates.len() - 1
            }
        };
        let rate = &mut next.rates[rate_index];
        rate.limit = rate.limit.min(rate_limit);
        rate.times_ms
            .retain(|at| now_ms.saturating_sub(*at) < 60_000);
        if rate.times_ms.len() >= rate.limit {
            disposition = EventReceiveDisposition::RateLimited;
        } else {
            rate.times_ms.push(now_ms);
        }
        let mut cause = None;
        if disposition == EventReceiveDisposition::Pending {
            match resolve_cause(&next, &envelope, spec) {
                Ok(resolved) => cause = Some(resolved),
                Err(reason) => disposition = reason,
            }
        }
        if let Some(cause) = &cause {
            if let Some(root) = next.roots.iter_mut().find(|root| root.id == cause.root_id) {
                root.limit = root.limit.min(spec.limits.max_causal_triggers);
            } else {
                next.roots.push(CauseRoot {
                    id: cause.root_id.clone(),
                    owner: spec.owner.clone(),
                    fired_rules: Vec::new(),
                    limit: spec.limits.max_causal_triggers,
                });
            }
        }
        next.rules[index].last_sequence = envelope.sequence;
        next.receipts.push(Receipt {
            subscription: envelope.subscription,
            event_id: envelope.event_id,
            event_type: envelope.event_type,
            sequence: envelope.sequence,
            body_tag: tag,
            received_at_ms: now_ms,
            disposition,
            state: if disposition == EventReceiveDisposition::Pending {
                DeliveryState::Pending
            } else {
                DeliveryState::NotQueued
            },
            data: (disposition == EventReceiveDisposition::Pending).then_some(envelope.data),
            cause,
            claim_id: None,
            host_task_ref: None,
            confirmed_at_ms: None,
        });
        if serde_json::to_vec(&next)?.len() > MAX_DOCUMENT_BYTES - 4096 {
            let mut closed = state.document.clone();
            closed.capacity_closed = true;
            self.inner.commit(&mut state, closed, now_ms, &|| Ok(()))?;
            return Ok(EventReceiveDisposition::CapacityClosed);
        }
        self.inner.commit(&mut state, next, now_ms, &|| {
            ensure!(Instant::now() < ticket_deadline, "事件落盘前票据已过期");
            Ok(())
        })?;
        if Instant::now() >= ticket_deadline {
            self.inner.poison();
            anyhow::bail!("事件已存但回调窗口过期，保持只读待核验");
        }
        Ok(disposition)
    }

    /// 恢复确认只解除本轮规则的只读恢复状态，不签发票据、不确认 pending 或启动。
    pub(crate) fn confirm_rule(
        &self,
        reference: &EventSubscriptionRef,
        authority: Option<&dyn ConnectionEventAuthority>,
        now_ms: u64,
    ) -> Result<()> {
        let rule = self.rule(reference)?;
        self.current(
            &rule,
            EventAuthorityPhase::ConfirmRule,
            authority,
            now_ms,
            |window| {
                let mut state = self.inner.state.lock();
                self.inner.ready(&state, now_ms)?;
                let index = rule_index(&state.document, reference)?;
                ensure!(
                    state.document.rules[index].revoked_at_ms.is_none()
                        && !state.document.rules[index].closed_for_unknown,
                    "已撤销或未知规则不能靠恢复确认复活"
                );
                let ticket = state.document.rules[index]
                    .ticket
                    .as_ref()
                    .map(|ticket| ticket.id.clone());
                let next = state_document_without_ticket(&state.document, index);
                window.commit(&self.inner, &mut state, next, now_ms)?;
                if let Some(ticket) = ticket {
                    state.live_tickets.remove(&ticket);
                }
                state.unconfirmed_rules.remove(&reference.generation);
                Ok(())
            },
        )
    }

    pub(crate) fn confirm_pending(
        &self,
        reference: &EventSubscriptionRef,
        event_id: &str,
        authority: Option<&dyn ConnectionEventAuthority>,
        now_ms: u64,
    ) -> Result<()> {
        let rule = self.rule(reference)?;
        self.current(
            &rule,
            EventAuthorityPhase::ConfirmPending,
            authority,
            now_ms,
            |window| {
                let mut state = self.inner.state.lock();
                self.inner.ready(&state, now_ms)?;
                active_rule(&state, reference, now_ms)?;
                let index = receipt_index(&state.document, reference, event_id)?;
                ensure!(
                    state.document.receipts[index].state == DeliveryState::Pending,
                    "仅 pending 候选可明确确认，已领取不得重放"
                );
                let mut next = state.document.clone();
                next.receipts[index].confirmed_at_ms = Some(now_ms);
                window.commit(&self.inner, &mut state, next, now_ms)?;
                state
                    .unconfirmed_pending
                    .remove(&pending_key(reference, event_id));
                Ok(())
            },
        )
    }

    /// 唯一领取先耐久计入触发数/因果根，绝不是实际任务已启动。返回值不可克隆/导入。
    pub(crate) fn claim(
        &self,
        reference: &EventSubscriptionRef,
        event_id: &str,
        authority: Option<&dyn ConnectionEventAuthority>,
        now_ms: u64,
    ) -> Result<EventTriggerClaim> {
        let rule = self.rule(reference)?;
        self.current(
            &rule,
            EventAuthorityPhase::ClaimTrigger,
            authority,
            now_ms,
            |window| {
                let mut state = self.inner.state.lock();
                self.inner.ready(&state, now_ms)?;
                let rule_index = active_rule(&state, reference, now_ms)?;
                let index = receipt_index(&state.document, reference, event_id)?;
                let receipt = &state.document.receipts[index];
                ensure!(
                    receipt.state == DeliveryState::Pending
                        && !state
                            .unconfirmed_pending
                            .contains(&pending_key(reference, event_id)),
                    "事件不是当前已确认 pending，不能重复领取"
                );
                ensure!(
                    now_ms.saturating_sub(receipt.received_at_ms) < MAX_TICKET_MS,
                    "事件候选已过期，不能自动重放"
                );
                let stored = &state.document.rules[rule_index];
                ensure!(
                    stored.triggers < rule.limits.max_triggers,
                    "规则触发总上限已满"
                );
                let mut cause = receipt.cause.clone().context("pending 缺失宿主因果归属")?;
                let root_index = state
                    .document
                    .roots
                    .iter()
                    .position(|root| root.id == cause.root_id)
                    .context("因果根缺失")?;
                let root = &state.document.roots[root_index];
                ensure!(
                    root.owner == rule.owner
                        && !root.fired_rules.contains(&rule.id)
                        && root.fired_rules.len() < root.limit.min(rule.limits.max_causal_triggers)
                        && cause.path.len() < rule.limits.max_causal_depth,
                    "同因果规则已触发或因果上限已满"
                );
                ensure!(
                    state.document.causes.len() < MAX_RECEIPTS,
                    "已发因果票据容量已满"
                );
                let data = receipt.data.clone().context("pending 正文缺失")?;
                let event_type = receipt.event_type.clone();
                let claim_id = uuid::Uuid::new_v4().to_string();
                cause.parent_ref = (!cause.path.is_empty()).then(|| cause.reference.clone());
                cause.reference = uuid::Uuid::new_v4().to_string();
                cause.path.push(RuleHop {
                    rule_id: rule.id.clone(),
                    generation: reference.generation.clone(),
                });
                let mut next = state.document.clone();
                next.rules[rule_index].triggers += 1;
                next.roots[root_index].limit = next.roots[root_index]
                    .limit
                    .min(rule.limits.max_causal_triggers);
                next.roots[root_index].fired_rules.push(rule.id.clone());
                next.causes.push(cause.clone());
                next.receipts[index].claim_id = Some(claim_id.clone());
                next.receipts[index].data = None;
                next.receipts[index].cause = Some(cause.clone());
                next.receipts[index].state = DeliveryState::Claimed;
                window.commit(&self.inner, &mut state, next, now_ms)?;
                drop(state);
                let claim = EventTriggerClaim {
                    inner: self.inner.clone(),
                    subscription: reference.clone(),
                    event_id: event_id.into(),
                    claim_id,
                    rule: rule.clone(),
                    event_type,
                    data,
                    cause_ref: cause.reference,
                };
                window.check()?;
                Ok(claim)
            },
        )
    }

    /// 最终 current 回调再次求交后，先存 unknown 发送意图，才让原宿主尝试启动一次。
    /// 模块没有 spawn/新 Core/chat；host_task_ref 仅宿主报告关联，不证明执行成功/效果。
    pub(crate) fn start_claimed(
        &self,
        claim: EventTriggerClaim,
        authority: Option<&dyn ConnectionEventAuthority>,
        sensitive_values: &[&str],
        now_ms: u64,
        start: impl for<'a> FnOnce(EventTriggerInput<'a>) -> Result<EventHostStartReceipt>,
    ) -> Result<()> {
        ensure!(
            Arc::ptr_eq(&self.inner, &claim.inner),
            "触发领取属于另一个安装存储"
        );
        let rule = claim.rule.clone();
        let text = external_text(&rule, &claim.event_id, &claim.data, sensitive_values)?;
        self.current(
            &rule,
            EventAuthorityPhase::StartTask,
            authority,
            now_ms,
            |window| {
                // 当前 owner -> 事件锁覆盖最后一次检查、意图和宿主同步准入。撤销不能
                // 抢在最终检查之后完成却仍启动；start 不得重入这些锁或异步运行任务。
                let mut state = self.inner.state.lock();
                self.inner.ready(&state, now_ms)?;
                active_rule(&state, &claim.subscription, now_ms)?;
                let index = receipt_index(&state.document, &claim.subscription, &claim.event_id)?;
                let receipt = &state.document.receipts[index];
                ensure!(
                    receipt.state == DeliveryState::Claimed
                        && receipt.claim_id.as_deref() == Some(claim.claim_id.as_str())
                        && now_ms.saturating_sub(receipt.received_at_ms) < MAX_TICKET_MS,
                    "触发领取已失效或不再拥有启动权"
                );
                let mut next = state.document.clone();
                next.receipts[index].state = DeliveryState::Unknown;
                window.commit(&self.inner, &mut state, next, now_ms)?;
                window.check()?;
                let host = start(EventTriggerInput {
                    rule: &rule,
                    event_id: &claim.event_id,
                    event_type: &claim.event_type,
                    external_data: &text,
                    cause_ref: &claim.cause_ref,
                })?;
                // 没有 current 的后验通过就不记已报告启动；未知证据绝不回滚或释放原执行 owner。
                window.check()?;
                ensure!(
                    state.document.receipts[index].state == DeliveryState::Unknown,
                    "启动状态已变化，保留未知"
                );
                let mut next = state.document.clone();
                next.receipts[index].state = DeliveryState::HostReportedStarted;
                next.receipts[index].host_task_ref = Some(host.task_ref);
                window.commit(&self.inner, &mut state, next, now_ms)?;
                window.check()
            },
        )
    }

    /// 只显式放弃未领取候选并清除其正文；不影响已领取/未知任务的 owner、预算或效果。
    pub(crate) fn abandon_pending(
        &self,
        reference: &EventSubscriptionRef,
        event_id: &str,
        authority: Option<&dyn ConnectionEventAuthority>,
        now_ms: u64,
    ) -> Result<()> {
        self.access(
            reference,
            EventAccessPhase::AbandonPending,
            authority,
            |rule, window| {
                let mut state = self.inner.state.lock();
                window.check()?;
                self.inner.ready(&state, now_ms)?;
                access_rule_index(&state.document, reference, rule)?;
                let index = receipt_index(&state.document, reference, event_id)?;
                ensure!(
                    state.document.receipts[index].state == DeliveryState::Pending,
                    "只能放弃未领取候选"
                );
                let mut next = state.document.clone();
                next.receipts[index].state = DeliveryState::Abandoned;
                next.receipts[index].data = None;
                window.commit(&self.inner, &mut state, next, now_ms)?;
                state
                    .unconfirmed_pending
                    .remove(&pending_key(reference, event_id));
                window.check()
            },
        )
    }

    pub(crate) fn observe(
        &self,
        reference: &EventSubscriptionRef,
        authority: Option<&dyn ConnectionEventAuthority>,
    ) -> Result<EventSubscriptionView> {
        self.access(
            reference,
            EventAccessPhase::Observe,
            authority,
            |rule, window| {
                let state = self.inner.state.lock();
                window.check()?;
                let index = access_rule_index(&state.document, reference, rule)?;
                let stored = &state.document.rules[index];
                let receipts: Vec<_> = state
                    .document
                    .receipts
                    .iter()
                    .filter(|receipt| receipt.subscription == *reference)
                    .collect();
                let mut dispositions = BTreeMap::new();
                for receipt in &receipts {
                    *dispositions.entry(receipt.disposition).or_insert(0) += 1;
                }
                let view = EventSubscriptionView {
                    reference: reference.clone(),
                    revision: stored.revision,
                    revoked: stored.revoked_at_ms.is_some(),
                    recovery_required: state.unconfirmed_rules.contains(&reference.generation),
                    closed_for_unknown: stored.closed_for_unknown,
                    storage_unknown: self.inner.unavailable.load(Ordering::SeqCst),
                    capacity_closed: state.document.capacity_closed,
                    last_sequence: stored.last_sequence,
                    received: receipts.len(),
                    pending: receipts
                        .iter()
                        .filter(|receipt| receipt.state == DeliveryState::Pending)
                        .count(),
                    pending_bytes: receipts
                        .iter()
                        .filter_map(|receipt| receipt.data.as_ref())
                        .map(String::len)
                        .sum(),
                    triggers_admitted: stored.triggers,
                    host_reported_started: receipts
                        .iter()
                        .filter(|receipt| receipt.state == DeliveryState::HostReportedStarted)
                        .count(),
                    unknown_claims: receipts
                        .iter()
                        .filter(|receipt| {
                            matches!(
                                receipt.state,
                                DeliveryState::Claimed | DeliveryState::Unknown
                            )
                        })
                        .count(),
                    rejected: receipts
                        .iter()
                        .filter(|receipt| receipt.disposition != EventReceiveDisposition::Pending)
                        .count(),
                    dispositions: dispositions
                        .into_iter()
                        .map(|(reason, count)| EventDispositionCount { reason, count })
                        .collect(),
                };
                window.check()?;
                Ok(view)
            },
        )
    }

    fn rule(&self, reference: &EventSubscriptionRef) -> Result<SoftwareEventRule> {
        uuid(&reference.generation)?;
        reference_id(reference)?;
        let state = self.inner.state.lock();
        Ok(
            state.document.rules[rule_index(&state.document, reference)?]
                .spec
                .rule(),
        )
    }

    fn access<T>(
        &self,
        reference: &EventSubscriptionRef,
        phase: EventAccessPhase,
        authority: Option<&dyn ConnectionEventAuthority>,
        run: impl FnOnce(&SoftwareEventRule, &AccessWindow<'_>) -> Result<T>,
    ) -> Result<T> {
        // 读取不可变规则的短 event 锁先释放，再进入外层 owner；不在 event 锁内反向核权。
        // 起点先于这次读取及后续外层/event 锁等待，不以已过期 grant 限制历史访问。
        let started = Instant::now();
        let hard_deadline = started
            .checked_add(Duration::from_millis(MAX_CURRENT_MS))
            .context("事件历史访问窗口溢出")?;
        let rule = self.rule(reference)?;
        rule.validate(self.inner.registrations.instance_id())?;
        let authority = authority.context("没有软件事件当前历史访问 owner")?;
        let mut attempt = CurrentAttempt {
            inner: self.inner.clone(),
            committed: Arc::new(AtomicBool::new(false)),
            completed: false,
        };
        let mut run = Some(run);
        let mut value = None;
        let mut calls = 0usize;
        let mut callback_failed = false;
        let mut access_deadline = None;
        let outcome = authority.with_access(&rule, phase, &mut |until, current| {
            calls += 1;
            if calls != 1 {
                callback_failed = true;
                anyhow::bail!("事件历史访问 owner 重复调用访问回调");
            }
            let result = (|| {
                let deadline = until.min(hard_deadline);
                access_deadline = Some(deadline);
                let window = AccessWindow {
                    deadline,
                    current,
                    committed: attempt.committed.clone(),
                };
                window.check()?;
                let action = run.take().context("事件历史访问回调已被消费")?;
                let result = action(&rule, &window)?;
                window.check()?;
                value = Some(result);
                Ok(())
            })();
            callback_failed |= result.is_err();
            result
        });
        // 结果暂存在本层，待 owner 持原锁的最终核验及单调期限通过才交付。提交后
        // 返回错误/吞错/失权/panic 不能伪称零效果或回滚真实撤销/正文清除证据。
        if calls != 1
            || callback_failed
            || outcome.is_err()
            || !access_deadline.is_some_and(|deadline| Instant::now() < deadline)
        {
            if calls > 1 {
                self.inner.poison();
            }
            if attempt.committed.load(Ordering::SeqCst) {
                anyhow::bail!(
                    "事件历史访问在耐久提交后未获最终确认，结果未知；不能宣称未生效或自动重放"
                );
            }
            outcome?;
            anyhow::bail!("事件历史访问没有完成唯一当前核验，不交付结果");
        }
        let value = value.context("事件历史访问 owner 没有提供访问结果")?;
        attempt.completed = true;
        Ok(value)
    }

    fn current<T>(
        &self,
        rule: &SoftwareEventRule,
        phase: EventAuthorityPhase,
        authority: Option<&dyn ConnectionEventAuthority>,
        now_ms: u64,
        run: impl FnOnce(&CurrentWindow) -> Result<T>,
    ) -> Result<T> {
        let started = Instant::now();
        ensure!(
            !self.inner.unavailable.load(Ordering::SeqCst),
            "事件提交结果未知，当前进程保持只读关闩"
        );
        ensure!(
            now_ms > 0 && now_ms < rule.expires_at_ms && now_ms < rule.grant_expires_at_ms,
            "事件规则/grant 已过期"
        );
        // 必要的独立快照检查；authority 还必须在自己的原 owner 锁内最终检查同一绑定。
        self.inner.registrations.validate_binding(&rule.binding)?;
        let authority = authority.context("没有软件事件宿主 authority，拒绝触发准入")?;
        let mut attempt = CurrentAttempt {
            inner: self.inner.clone(),
            committed: Arc::new(AtomicBool::new(false)),
            completed: false,
        };
        let mut run = Some(run);
        let mut value = None;
        let mut calls = 0usize;
        let mut callback_failed = false;
        let mut current_deadline = None;
        let outcome = authority.with_current(rule, phase, now_ms, &mut |until| {
            calls += 1;
            if calls != 1 {
                callback_failed = true;
                anyhow::bail!("事件 authority 重复调用准入回调");
            }
            let result = (|| {
                ensure!(
                    until > now_ms && until - now_ms <= MAX_CURRENT_MS,
                    "宿主事件准入窗口无效"
                );
                let deadline = started
                    .checked_add(Duration::from_millis(
                        until.min(rule.expires_at_ms).min(rule.grant_expires_at_ms) - now_ms,
                    ))
                    .context("事件准入窗口溢出")?;
                current_deadline = Some(deadline);
                let window = CurrentWindow {
                    started,
                    deadline,
                    committed: attempt.committed.clone(),
                };
                window.check()?;
                let action = run.take().context("事件准入回调已被消费")?;
                value = Some(action(&window)?);
                window.check()
            })();
            callback_failed |= result.is_err();
            result
        });
        // 不能相信 owner 吞掉错误、零次/两次回调，或提交后返回失败；全部关闭本根。
        if calls != 1
            || callback_failed
            || outcome.is_err()
            || !current_deadline.is_some_and(|deadline| Instant::now() < deadline)
        {
            if calls > 1 {
                self.inner.poison();
            }
            outcome?;
            anyhow::bail!("事件 authority 没有完成唯一当前准入");
        }
        let value = value.context("事件 authority 没有提供准入结果")?;
        attempt.completed = true;
        Ok(value)
    }
}

pub(crate) struct EventTriggerClaim {
    inner: Arc<EventInner>,
    subscription: EventSubscriptionRef,
    event_id: String,
    claim_id: String,
    rule: SoftwareEventRule,
    event_type: String,
    data: String,
    cause_ref: String,
}
impl Drop for EventTriggerClaim {
    fn drop(&mut self) {
        self.inner
            .close_unknown(&self.subscription, &self.event_id, &self.claim_id);
    }
}
/// 借用且非 Serde 的原目标输入；外部正文已标明来源/数据，不允许它修改 rule 或因果计数。
pub(crate) struct EventTriggerInput<'a> {
    pub rule: &'a SoftwareEventRule,
    pub event_id: &'a str,
    pub event_type: &'a str,
    pub external_data: &'a str,
    pub cause_ref: &'a str,
}
pub(crate) struct EventHostStartReceipt {
    task_ref: String,
}
impl EventHostStartReceipt {
    pub(crate) fn reported(task_ref: String) -> Result<Self> {
        reference(&task_ref)?;
        Ok(Self { task_ref })
    }
}
struct CurrentAttempt {
    inner: Arc<EventInner>,
    committed: Arc<AtomicBool>,
    completed: bool,
}
impl Drop for CurrentAttempt {
    fn drop(&mut self) {
        if !self.completed && self.committed.load(Ordering::SeqCst) {
            self.inner.poison();
        }
    }
}
struct CurrentWindow {
    started: Instant,
    deadline: Instant,
    committed: Arc<AtomicBool>,
}
impl CurrentWindow {
    fn check(&self) -> Result<()> {
        ensure!(Instant::now() < self.deadline, "事件当前准入窗口已过期");
        Ok(())
    }
    fn commit(
        &self,
        inner: &Arc<EventInner>,
        state: &mut EventState,
        document: EventDocument,
        now_ms: u64,
    ) -> Result<()> {
        inner.commit(state, document, now_ms, &|| self.check())?;
        self.committed.store(true, Ordering::SeqCst);
        Ok(())
    }
}
struct AccessWindow<'a> {
    deadline: Instant,
    current: &'a dyn Fn() -> Result<()>,
    committed: Arc<AtomicBool>,
}
impl AccessWindow<'_> {
    fn check(&self) -> Result<()> {
        ensure!(Instant::now() < self.deadline, "事件当前历史访问窗口已过期");
        (self.current)()?;
        ensure!(Instant::now() < self.deadline, "事件当前历史访问核验已过期");
        Ok(())
    }
    fn commit(
        &self,
        inner: &Arc<EventInner>,
        state: &mut EventState,
        document: EventDocument,
        now_ms: u64,
    ) -> Result<()> {
        inner.commit(state, document, now_ms, &|| self.check())?;
        self.committed.store(true, Ordering::SeqCst);
        self.check()
    }
}

impl EventInner {
    fn ready(&self, state: &EventState, now_ms: u64) -> Result<()> {
        ensure!(
            !self.unavailable.load(Ordering::SeqCst),
            "事件提交结果未知，当前进程保持只读关闩"
        );
        ensure!(
            now_ms > 0 && now_ms >= state.document.last_now_ms,
            "事件宿主时钟倒退或无效"
        );
        Ok(())
    }
    fn poison(self: &Arc<Self>) {
        self.unavailable.store(true, Ordering::SeqCst);
        // open 在目录锁内绝不获取 state 锁；避免与 state→quarantine 的错误收口反锁。
        let mut roots = OPEN_ROOTS.get_or_init(Mutex::default).lock();
        if let Some(slot) = roots.get_mut(self.db.root()) {
            slot.quarantine = Some(self.clone());
        }
    }
    fn commit(
        self: &Arc<Self>,
        state: &mut EventState,
        mut next: EventDocument,
        now_ms: u64,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.ready(state, now_ms)?;
        next.last_now_ms = now_ms;
        next.revision = state
            .document
            .revision
            .checked_add(1)
            .context("事件存储 revision 耗尽")?;
        next.validate(self.registrations.instance_id())?;
        ensure!(
            serde_json::to_vec(&next)?.len() <= MAX_DOCUMENT_BYTES,
            "事件存储字节容量已满，拒绝新内容而不丢旧证据"
        );
        if ensure_regular_collection(self.db.root(), state.document.last_now_ms > 0).is_err() {
            self.poison();
            anyhow::bail!("事件存储路径已变化，关闭当前进程准入");
        }
        if self
            .db
            .put_durable_checked(COLLECTION, DOCUMENT, &next, check)
            .is_err()
        {
            self.poison();
            anyhow::bail!("事件耐久提交未确认，关闭当前进程新准入，不自动重放");
        }
        state.document = next;
        Ok(())
    }
    fn close_unknown(
        self: &Arc<Self>,
        subscription: &EventSubscriptionRef,
        event_id: &str,
        claim_id: &str,
    ) {
        let mut state = self.state.lock();
        if self.unavailable.load(Ordering::SeqCst) {
            return;
        }
        let result = (|| -> Result<()> {
            let rule_index = rule_index(&state.document, subscription)?;
            let index = receipt_index(&state.document, subscription, event_id)?;
            let receipt = &state.document.receipts[index];
            if receipt.claim_id.as_deref() != Some(claim_id)
                || !matches!(
                    receipt.state,
                    DeliveryState::Claimed | DeliveryState::Unknown
                )
            {
                return Ok(());
            }
            let mut next = state.document.clone();
            next.receipts[index].state = DeliveryState::Unknown;
            next.rules[rule_index].closed_for_unknown = true;
            let now_ms = next.last_now_ms;
            self.commit(&mut state, next, now_ms, &|| Ok(()))
        })();
        if result.is_err() {
            self.poison();
        }
    }
}

fn active_rule(state: &EventState, reference: &EventSubscriptionRef, now_ms: u64) -> Result<usize> {
    let index = rule_index(&state.document, reference)?;
    let rule = &state.document.rules[index];
    ensure!(
        !state.document.capacity_closed
            && rule.revoked_at_ms.is_none()
            && !rule.closed_for_unknown
            && now_ms >= rule.issued_at_ms
            && now_ms < rule.spec.expires_at_ms
            && !state.unconfirmed_rules.contains(&reference.generation),
        "事件规则已关闭、过期或需明确恢复确认"
    );
    Ok(index)
}
fn rule_index(document: &EventDocument, reference: &EventSubscriptionRef) -> Result<usize> {
    document
        .rules
        .iter()
        .position(|rule| rule.reference == *reference)
        .context("事件规则不存在或代际不匹配")
}
fn access_rule_index(
    document: &EventDocument,
    reference: &EventSubscriptionRef,
    expected: &SoftwareEventRule,
) -> Result<usize> {
    let index = rule_index(document, reference)?;
    ensure!(
        document.rules[index].spec.rule() == *expected,
        "事件历史访问的完整原规则已变化"
    );
    Ok(index)
}
fn receipt_index(
    document: &EventDocument,
    reference: &EventSubscriptionRef,
    event_id: &str,
) -> Result<usize> {
    document
        .receipts
        .iter()
        .position(|receipt| receipt.subscription == *reference && receipt.event_id == event_id)
        .context("事件候选不存在或不属于原规则")
}
fn pending_key(reference: &EventSubscriptionRef, event_id: &str) -> (String, String) {
    (reference.generation.clone(), event_id.into())
}
fn reference_id(value: &EventSubscriptionRef) -> Result<()> {
    reference(&value.rule_id)
}
fn state_document_without_ticket(document: &EventDocument, index: usize) -> EventDocument {
    let mut next = document.clone();
    next.rules[index].ticket = None;
    next
}
fn pending_for(document: &EventDocument, connection: &ConnectionRef) -> (usize, usize) {
    let mut count = 0;
    let mut bytes = 0;
    for receipt in document
        .receipts
        .iter()
        .filter(|receipt| receipt.state == DeliveryState::Pending)
    {
        if document.rules.iter().any(|rule| {
            rule.reference == receipt.subscription && rule.spec.binding.connection() == connection
        }) {
            count += 1;
            bytes += receipt.data.as_ref().map_or(0, String::len);
        }
    }
    (count, bytes)
}
fn resolve_cause(
    document: &EventDocument,
    envelope: &SoftwareEventEnvelope,
    spec: &StoredRuleSpec,
) -> std::result::Result<StoredCause, EventReceiveDisposition> {
    let Some(reference) = &envelope.cause_ref else {
        return Ok(StoredCause {
            reference: uuid::Uuid::new_v4().to_string(),
            root_id: uuid::Uuid::new_v4().to_string(),
            parent_ref: None,
            path: Vec::new(),
        });
    };
    let cause = document
        .causes
        .iter()
        .find(|cause| cause.reference == *reference)
        .ok_or(EventReceiveDisposition::UnknownCause)?;
    let root = document
        .roots
        .iter()
        .find(|root| root.id == cause.root_id)
        .ok_or(EventReceiveDisposition::UnknownCause)?;
    if root.owner != spec.owner {
        return Err(EventReceiveDisposition::UnknownCause);
    }
    if cause.path.iter().any(|hop| hop.rule_id == spec.id) || root.fired_rules.contains(&spec.id) {
        return Err(EventReceiveDisposition::CausalLoop);
    }
    if cause.path.len() >= spec.limits.max_causal_depth
        || root.fired_rules.len() >= root.limit.min(spec.limits.max_causal_triggers)
    {
        return Err(EventReceiveDisposition::CausalLimit);
    }
    Ok(cause.clone())
}
fn validate_envelope(
    envelope: &SoftwareEventEnvelope,
    rule: &StoredRule,
    ticket: &TicketRegistration,
    now_ms: u64,
) -> Result<()> {
    uuid(&envelope.event_id)?;
    reference(&envelope.event_type)?;
    if let Some(cause) = &envelope.cause_ref {
        uuid(cause)?;
    }
    ensure!(
        envelope.schema_version == 1
            && envelope.ticket_ref == ticket.id
            && envelope.subscription == rule.reference
            && envelope.subscription_revision == rule.revision
            && envelope.connection == *rule.spec.binding.connection()
            && envelope.source_revision == rule.spec.binding.source().revision()
            && envelope.grant_revision == rule.spec.grant_revision
            && envelope.account_ref == rule.spec.binding.source().scope().account_id()
            && Some(envelope.resource_ref.as_str()) == rule.spec.binding.source().subresource_id()
            && envelope.cause_ref == ticket.cause_ref
            && envelope.sequence > 0
            && envelope.occurred_at_ms >= ticket.issued_at_ms
            && envelope.occurred_at_ms <= now_ms
            && now_ms - envelope.occurred_at_ms < MAX_TICKET_MS,
        "事件不属于原订阅/账户/资源/版本/有效期"
    );
    ensure!(
        !envelope
            .data
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
        "事件正文包含二进制控制数据"
    );
    Ok(())
}
fn random_key() -> [u8; 32] {
    let mut key = [0; 32];
    key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key
}
fn fingerprint(key: &[u8; 32], bytes: &[u8]) -> Result<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| anyhow::anyhow!("事件密钥无效"))?;
    mac.update(b"exm-software-event-body-v1\0");
    mac.update(bytes);
    Ok(mac.finalize().into_bytes().into())
}
fn verifies(key: &[u8; 32], bytes: &[u8], tag: &[u8; 32]) -> bool {
    let Ok(mut mac) = HmacSha256::new_from_slice(key) else {
        return false;
    };
    mac.update(b"exm-software-event-body-v1\0");
    mac.update(bytes);
    mac.verify_slice(tag).is_ok()
}
fn verify_signature(key: &[u8; 32], bytes: &[u8], signature: &str) -> Result<()> {
    let hex = signature.strip_prefix("sha256=").context("事件签名无效")?;
    ensure!(hex.len() == 64, "事件签名无效");
    let mut tag = [0; 32];
    for (index, pair) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let nibble = |byte: u8| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        };
        tag[index] = (nibble(pair[0]).context("事件签名无效")? << 4)
            | nibble(pair[1]).context("事件签名无效")?;
    }
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| anyhow::anyhow!("事件签名无效"))?;
    mac.update(bytes);
    mac.verify_slice(&tag)
        .map_err(|_| anyhow::anyhow!("事件签名无效"))
}
fn reference(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b)),
        "需要非空有界事件引用"
    );
    Ok(())
}
fn uuid(value: &str) -> Result<()> {
    let id = uuid::Uuid::parse_str(value)?;
    ensure!(
        !id.is_nil() && id.to_string() == value,
        "事件 UUID 引用无效"
    );
    Ok(())
}
fn ensure_regular_collection(root: &Path, require_existing: bool) -> Result<()> {
    let collection = root.join(COLLECTION);
    match std::fs::symlink_metadata(&collection) {
        Ok(metadata) => ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "事件集合不可为别名或非常规目录"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure!(!require_existing, "事件集合缺失，不能按旧内存重建");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    match std::fs::symlink_metadata(collection.join(format!("{DOCUMENT}.json"))) {
        Ok(metadata) => ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "事件文档不可为别名或非常规文件"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure!(!require_existing, "事件文档缺失，不能按旧内存重建")
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
fn external_text(
    rule: &SoftwareEventRule,
    event_id: &str,
    data: &str,
    sensitive_values: &[&str],
) -> Result<String> {
    ensure!(
        sensitive_values.len() <= 256
            && sensitive_values
                .iter()
                .all(|value| value.len() <= MAX_BODY_BYTES)
            && sensitive_values
                .iter()
                .map(|value| value.len())
                .sum::<usize>()
                <= 256 * 1024,
        "事件脱敏输入超限"
    );
    let guard =
        crate::tools::ToolRedactor::from_args(&serde_json::json!({ "secret": sensitive_values }));
    let safe = guard.text(data);
    Ok(crate::tools::wrap_external_for(
        "软件事件",
        &format!("{}:{event_id}", rule.id),
        &safe,
        8000,
    ))
}

impl EventDocument {
    fn validate(&self, instance: &str) -> Result<()> {
        ensure!(
            self.schema_version == 1
                && self.instance_id == instance
                && self.fingerprint_key != [0; 32]
                && self.revision > 0
                && self.rules.len() <= MAX_RULES
                && self.receipts.len() <= MAX_RECEIPTS
                && self.causes.len() <= MAX_RECEIPTS
                && self.roots.len() <= MAX_RECEIPTS
                && self.rates.len() <= MAX_RULES,
            "事件文档版本/安装/容量无效"
        );
        let mut generations = HashSet::new();
        let mut latest: HashMap<&str, &StoredRule> = HashMap::new();
        let mut tickets = HashSet::new();
        for rule in &self.rules {
            rule.spec.rule().validate(instance)?;
            uuid(&rule.reference.generation)?;
            ensure!(
                rule.reference.rule_id == rule.spec.id
                    && generations.insert(&rule.reference.generation)
                    && rule.issued_at_ms > 0
                    && rule.issued_at_ms <= self.last_now_ms
                    && rule.spec.expires_at_ms > rule.issued_at_ms
                    && rule.spec.expires_at_ms - rule.issued_at_ms <= MAX_RULE_LIFETIME_MS
                    && rule.triggers <= rule.spec.limits.max_triggers
                    && rule.ticket_issues <= 8,
                "事件规则身份/期限/计数无效"
            );
            if let Some(old) = latest.insert(&rule.spec.id, rule) {
                ensure!(old.revoked_at_ms.is_some(), "旧规则未撤销就重建");
            }
            match rule.revoked_at_ms {
                None => ensure!(rule.revision == 1, "活动事件规则版本无效"),
                Some(at) => ensure!(
                    rule.revision == 2
                        && at >= rule.issued_at_ms
                        && at <= self.last_now_ms
                        && rule.ticket.is_none(),
                    "事件撤销证据无效"
                ),
            }
            if let Some(ticket) = &rule.ticket {
                uuid(&ticket.id)?;
                ensure!(
                    tickets.insert(&ticket.id)
                        && rule.ticket_issues > 0
                        && ticket.issued_at_ms >= rule.issued_at_ms
                        && ticket.issued_at_ms <= self.last_now_ms
                        && ticket.expires_at_ms > ticket.issued_at_ms
                        && ticket.expires_at_ms - ticket.issued_at_ms <= MAX_TICKET_MS
                        && ticket.expires_at_ms <= rule.spec.expires_at_ms,
                    "事件票据期限/身份无效"
                );
                if let Some(reference) = &ticket.cause_ref {
                    ensure!(
                        self.causes.iter().any(|cause| cause.reference == *reference
                            && self
                                .roots
                                .iter()
                                .any(|root| root.id == cause.root_id
                                    && root.owner == rule.spec.owner)),
                        "事件票据因果归属无效"
                    );
                }
            }
        }
        let mut root_ids = HashSet::new();
        for root in &self.roots {
            uuid(&root.id)?;
            root.owner.validate()?;
            let mut fired = HashSet::new();
            ensure!(
                root_ids.insert(&root.id)
                    && (1..=16).contains(&root.limit)
                    && root.fired_rules.len() <= root.limit,
                "事件因果根或计数无效"
            );
            for id in &root.fired_rules {
                reference(id)?;
                ensure!(fired.insert(id), "同因果规则重复触发");
            }
        }
        let mut cause_ids = HashSet::new();
        for cause in &self.causes {
            self.validate_cause(cause)?;
            ensure!(
                cause_ids.insert(&cause.reference) && !cause.path.is_empty(),
                "已发因果引用重复或缺失路径"
            );
        }
        let mut event_ids = HashSet::new();
        let mut watermarks = HashMap::new();
        let mut claims = HashSet::new();
        let mut pending = 0;
        let mut pending_bytes = 0;
        for receipt in &self.receipts {
            uuid(&receipt.event_id)?;
            reference(&receipt.event_type)?;
            ensure!(
                event_ids.insert((&receipt.subscription.generation, &receipt.event_id))
                    && receipt.sequence > 0
                    && receipt.body_tag != [0; 32]
                    && receipt.received_at_ms > 0
                    && receipt.received_at_ms <= self.last_now_ms,
                "事件回执身份/序列/时间无效"
            );
            let rule = &self.rules[rule_index(self, &receipt.subscription)?];
            ensure!(
                receipt.received_at_ms >= rule.issued_at_ms
                    && receipt.received_at_ms < rule.spec.expires_at_ms
                    && receipt.sequence
                        > *watermarks
                            .get(&receipt.subscription.generation)
                            .unwrap_or(&0),
                "事件水位或原规则期限无效"
            );
            watermarks.insert(&receipt.subscription.generation, receipt.sequence);
            ensure!(
                !matches!(
                    receipt.disposition,
                    EventReceiveDisposition::Duplicate
                        | EventReceiveDisposition::Stale
                        | EventReceiveDisposition::Closed
                        | EventReceiveDisposition::RecoveryRequired
                        | EventReceiveDisposition::CapacityClosed
                ),
                "不可持久化的事件处置"
            );
            if let Some(cause) = &receipt.cause {
                self.validate_cause(cause)?;
                ensure!(
                    self.roots
                        .iter()
                        .any(|root| root.id == cause.root_id && root.owner == rule.spec.owner),
                    "事件回执因果根不属于原 owner"
                );
            }
            if let Some(at) = receipt.confirmed_at_ms {
                ensure!(
                    at >= receipt.received_at_ms && at <= self.last_now_ms,
                    "候选确认时间无效"
                );
            }
            match receipt.state {
                DeliveryState::NotQueued => ensure!(
                    receipt.disposition != EventReceiveDisposition::Pending
                        && receipt.data.is_none()
                        && receipt.cause.is_none()
                        && receipt.claim_id.is_none()
                        && receipt.host_task_ref.is_none(),
                    "拒绝事件夹带启动事实"
                ),
                DeliveryState::Pending => {
                    let data = receipt.data.as_ref().context("pending 缺失正文")?;
                    ensure!(
                        receipt.disposition == EventReceiveDisposition::Pending
                            && receipt.cause.is_some()
                            && receipt.claim_id.is_none()
                            && receipt.host_task_ref.is_none()
                            && data.len() <= rule.spec.limits.max_body_bytes
                            && rule.spec.event_types.contains(&receipt.event_type)
                            && !data
                                .chars()
                                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
                        "pending 事件状态无效"
                    );
                    let cause = receipt.cause.as_ref().context("pending 缺失因果归属")?;
                    ensure!(
                        cause.path.len() < rule.spec.limits.max_causal_depth
                            && !cause.path.iter().any(|hop| hop.rule_id == rule.spec.id),
                        "pending 因果链含当前规则循环"
                    );
                    if !cause.path.is_empty() {
                        ensure!(
                            self.causes
                                .iter()
                                .any(|old| old.reference == cause.reference
                                    && old.root_id == cause.root_id
                                    && old.parent_ref == cause.parent_ref
                                    && old.path == cause.path),
                            "pending 因果链不是宿主已发票据"
                        );
                    }
                    pending += 1;
                    pending_bytes += data.len();
                }
                DeliveryState::Abandoned => ensure!(
                    receipt.disposition == EventReceiveDisposition::Pending
                        && receipt.data.is_none()
                        && receipt.cause.is_some()
                        && receipt.claim_id.is_none()
                        && receipt.host_task_ref.is_none(),
                    "放弃候选夹带启动事实"
                ),
                DeliveryState::Claimed
                | DeliveryState::Unknown
                | DeliveryState::HostReportedStarted => {
                    let claim = receipt
                        .claim_id
                        .as_ref()
                        .context("已领取事件缺少领取身份")?;
                    uuid(claim)?;
                    ensure!(
                        claims.insert(claim)
                            && receipt.disposition == EventReceiveDisposition::Pending
                            && receipt.data.is_none()
                            && receipt.cause.is_some(),
                        "已领取事件状态无效"
                    );
                    ensure!(
                        receipt.host_task_ref.is_some()
                            == (receipt.state == DeliveryState::HostReportedStarted),
                        "宿主启动报告事实无效"
                    );
                    if let Some(task) = &receipt.host_task_ref {
                        reference(task)?;
                    }
                    let cause = receipt.cause.as_ref().context("已领取事件缺少因果归属")?;
                    let root = self
                        .roots
                        .iter()
                        .find(|root| root.id == cause.root_id)
                        .context("领取因果根缺失")?;
                    ensure!(
                        root.owner == rule.spec.owner
                            && root.fired_rules.contains(&rule.spec.id)
                            && cause
                                .path
                                .last()
                                .is_some_and(|hop| hop.rule_id == rule.spec.id
                                    && hop.generation == rule.reference.generation)
                            && self
                                .causes
                                .iter()
                                .any(|old| old.reference == cause.reference
                                    && old.root_id == cause.root_id
                                    && old.parent_ref == cause.parent_ref
                                    && old.path == cause.path),
                        "领取因果计数/已发链不匹配"
                    );
                }
            }
        }
        ensure!(
            pending <= MAX_PENDING && pending_bytes <= MAX_PENDING_BYTES,
            "事件队列数量/字节超限"
        );
        for rule in &self.rules {
            ensure!(
                watermarks
                    .get(&rule.reference.generation)
                    .copied()
                    .unwrap_or(0)
                    == rule.last_sequence,
                "事件规则高水位不完整"
            );
            let claimed = self
                .receipts
                .iter()
                .filter(|receipt| {
                    receipt.subscription == rule.reference && receipt.claim_id.is_some()
                })
                .count();
            ensure!(
                claimed == rule.triggers as usize,
                "事件触发计数不能由输入或恢复重置"
            );
            let (count, bytes) = pending_for(self, rule.spec.binding.connection());
            ensure!(
                count <= rule.spec.limits.max_pending
                    && bytes <= rule.spec.limits.max_pending_bytes,
                "连接队列超出更紧规则限制"
            );
        }
        ensure!(
            self.causes.len() == claims.len(),
            "已发因果票据与唯一领取证据数量不一致"
        );
        for cause in &self.causes {
            ensure!(
                self.receipts
                    .iter()
                    .filter(|receipt| receipt.claim_id.is_some()
                        && receipt
                            .cause
                            .as_ref()
                            .is_some_and(|stored| stored.reference == cause.reference))
                    .count()
                    == 1,
                "已发因果票据缺少唯一原领取"
            );
        }
        let mut connections = HashSet::new();
        for rate in &self.rates {
            ensure!(
                rate.connection.instance_id() == instance
                    && rate.connection.kind() == ConnectionKind::Software
                    && connections.insert(&rate.connection)
                    && (1..=60).contains(&rate.limit)
                    && rate.times_ms.len() <= 60
                    && rate
                        .times_ms
                        .iter()
                        .all(|at| *at > 0 && *at <= self.last_now_ms)
                    && rate.times_ms.windows(2).all(|pair| pair[0] <= pair[1]),
                "事件速率窗口身份/容量未知"
            );
            let limit = self
                .rules
                .iter()
                .filter(|rule| rule.spec.binding.connection() == &rate.connection)
                .map(|rule| rule.spec.limits.candidates_per_minute)
                .min()
                .context("事件速率缺少原连接规则")?;
            ensure!(limit == rate.limit, "事件速率限额不是原规则更紧交集");
            let receipts: Vec<_> = self
                .receipts
                .iter()
                .filter(|receipt| {
                    self.rules.iter().any(|rule| {
                        rule.reference == receipt.subscription
                            && rule.spec.binding.connection() == &rate.connection
                    })
                })
                .collect();
            let last = receipts
                .last()
                .context("事件速率窗口缺少完整候选证据")?
                .received_at_ms;
            let times: Vec<_> = receipts
                .iter()
                .filter(|receipt| {
                    last.saturating_sub(receipt.received_at_ms) < 60_000
                        && receipt.disposition != EventReceiveDisposition::RateLimited
                })
                .map(|receipt| receipt.received_at_ms)
                .collect();
            ensure!(times == rate.times_ms, "事件速率容量不能从不完整窗口恢复");
        }
        for receipt in &self.receipts {
            let rule = &self.rules[rule_index(self, &receipt.subscription)?];
            ensure!(
                self.rates
                    .iter()
                    .any(|rate| &rate.connection == rule.spec.binding.connection()),
                "事件候选缺失耐久速率窗口，不能按零容量恢复"
            );
        }
        // 每个根的总数须可由唯一领取证据重算，不能只相信可篡改计数。
        for root in &self.roots {
            let mut claimed = HashSet::new();
            let mut limit = 16;
            let mut associated = false;
            for receipt in self.receipts.iter().filter(|receipt| {
                receipt
                    .cause
                    .as_ref()
                    .is_some_and(|cause| cause.root_id == root.id)
            }) {
                let rule = &self.rules[rule_index(self, &receipt.subscription)?];
                limit = limit.min(rule.spec.limits.max_causal_triggers);
                associated = true;
            }
            ensure!(
                associated && limit == root.limit,
                "因果根容量缺少原规则完整交集"
            );
            for receipt in self.receipts.iter().filter(|receipt| {
                receipt.claim_id.is_some()
                    && receipt
                        .cause
                        .as_ref()
                        .is_some_and(|cause| cause.root_id == root.id)
            }) {
                ensure!(
                    claimed.insert(&receipt.subscription.rule_id),
                    "同因果根同规则被重复领取"
                );
            }
            ensure!(
                claimed.len() == root.fired_rules.len()
                    && root.fired_rules.iter().all(|id| claimed.contains(id)),
                "因果根已发计数不完整"
            );
        }
        Ok(())
    }
    fn validate_cause(&self, cause: &StoredCause) -> Result<()> {
        uuid(&cause.reference)?;
        uuid(&cause.root_id)?;
        let root = self
            .roots
            .iter()
            .find(|root| root.id == cause.root_id)
            .context("事件因果根缺失")?;
        ensure!(cause.path.len() <= 4, "事件因果链过深");
        let mut rules = HashSet::new();
        if cause.path.len() <= 1 {
            ensure!(cause.parent_ref.is_none(), "根因果不能夹带父票据");
        } else {
            let parent_ref = cause
                .parent_ref
                .as_ref()
                .context("事件因果链缺少原宿主父票据")?;
            ensure!(
                self.causes
                    .iter()
                    .any(|parent| parent.reference == *parent_ref
                        && parent.root_id == cause.root_id
                        && parent.path.as_slice() == &cause.path[..cause.path.len() - 1]),
                "事件因果链不能缩短或猜测父代"
            );
        }
        for hop in &cause.path {
            uuid(&hop.generation)?;
            reference(&hop.rule_id)?;
            ensure!(
                rules.insert(&hop.rule_id)
                    && root.fired_rules.contains(&hop.rule_id)
                    && self
                        .rules
                        .iter()
                        .any(|rule| rule.reference.generation == hop.generation
                            && rule.spec.id == hop.rule_id
                            && rule.spec.owner == root.owner),
                "事件因果链不是宿主已发归属"
            );
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
#[path = "event_subscriptions_tests.rs"]
mod tests;
