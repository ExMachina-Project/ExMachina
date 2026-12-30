//! 根执行资源的连接侧补充记账，不是第二套可重置的本地工具预算。
//!
//! 每次调用/协调/重试/轮询都须先消费原 ToolGateway 的根会话预算；本模块仅把
//! 连接侧硬上限、外部费用预留/可信度和未确认并发槽存入同一操作账本。
//! 费用使用定点微单位；远端口头声明、请求数和本地超时都不能证明已强制限费或费用为零。

#[cfg(all(test, unix))]
use super::capability::{CapabilityGuarantee, CapabilitySnapshot};
use super::identity::RegistrationBinding;
use super::operation_state::OperationAssociation;
use crate::config::ConnectionFabricConfig;
#[cfg(all(test, unix))]
use crate::execution_context::{ContextSource, ExecutionContext, ExecutionKind};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

pub(super) const MAX_ROOTS: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ConnectionCost {
    pub currency: String,
    pub micros: u64,
}
impl ConnectionCost {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.currency.len() == 3 && self.currency.bytes().all(|byte| byte.is_ascii_uppercase()),
            "费用须使用明确的三位大写币种和整数微单位"
        );
        Ok(())
    }
}

/// 从受信根执行服务传入，不从操作正文接受父级截止或硬费用要求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ConnectionRootResourcePolicy {
    pub deadline_unix_ms: u64,
    pub max_calls: u64,
    pub max_polls: u64,
    pub max_result_bytes: u64,
    pub max_transfer_bytes: u64,
    pub max_concurrent_instance: u64,
    pub max_concurrent_connection: u64,
    pub hard_cost_limit: Option<ConnectionCost>,
}
impl ConnectionRootResourcePolicy {
    #[cfg(test)]
    pub(crate) fn from_config(
        config: &ConnectionFabricConfig,
        instance_concurrency: usize,
        parent_deadline_unix_ms: u64,
        hard_cost_limit: Option<ConnectionCost>,
        now_ms: u64,
    ) -> Result<Self> {
        config.validate()?;
        ensure!(
            instance_concurrency > 0 && now_ms > 0 && parent_deadline_unix_ms > now_ms,
            "根执行资源边界无效"
        );
        let deadline_unix_ms = now_ms
            .checked_add(config.max_operation_secs * 1000)
            .ok_or_else(|| anyhow::anyhow!("根执行截止溢出"))?
            .min(parent_deadline_unix_ms);
        let policy = Self {
            deadline_unix_ms,
            max_calls: config.max_calls_per_root,
            max_polls: config.max_polls_per_root,
            max_result_bytes: config.max_result_bytes,
            max_transfer_bytes: (config.max_calls_per_root + config.max_polls_per_root)
                * 2
                * config.max_result_bytes,
            max_concurrent_instance: instance_concurrency as u64,
            max_concurrent_connection: config
                .max_concurrent_per_connection
                .min(instance_concurrency as u64),
            hard_cost_limit,
        };
        policy.validate()?;
        Ok(policy)
    }

    pub(super) fn validate(&self) -> Result<()> {
        let hard = ConnectionFabricConfig::default();
        ensure!(
            self.deadline_unix_ms > 0
                && (1..=hard.max_calls_per_root).contains(&self.max_calls)
                && (1..=hard.max_polls_per_root).contains(&self.max_polls)
                && (1..=hard.max_result_bytes).contains(&self.max_result_bytes)
                && (1..=640 * 1024 * 1024).contains(&self.max_transfer_bytes)
                && self.max_concurrent_instance > 0
                && (1..=hard.max_concurrent_per_connection)
                    .contains(&self.max_concurrent_connection)
                && self.max_concurrent_connection <= self.max_concurrent_instance,
            "连接根资源限制无效"
        );
        if let Some(limit) = &self.hard_cost_limit {
            limit.validate()?;
            ensure!(limit.micros > 0, "硬费用上限不能用零表示无限");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub(crate) enum ConnectionActivity {
    Invoke,
    Coordinate,
    Retry,
    Poll,
    Answer,
    Verify,
    Cancel,
}

/// check_current 不消费；consume 必须使用同一个根执行计数器，不能按 operationId 开新桶。
/// 受信执行服务负责提供上下文；没有默认放行实现，也不能由回调选择预算服务。
#[cfg(all(test, unix))]
pub(crate) trait ConnectionRootBudgetSource: Send + Sync {
    fn check_current(&self, context: &ExecutionContext) -> Result<()>;
    /// 已原子领取本次额度后的安全重检，不要求为同一次发送/交付再留一个步骤。
    /// 停止/撤销仍立即拒绝；后续 status/answer 等新活动必须重新 consume。
    fn check_dispatched(&self, context: &ExecutionContext) -> Result<()>;
    fn consume(&self, context: &ExecutionContext) -> Result<()>;
    fn account_cleanup(&self, context: &ExecutionContext) -> Result<()>;
}

#[cfg(all(test, unix))]
impl ConnectionRootBudgetSource for crate::tools::ToolGateway {
    fn check_current(&self, context: &ExecutionContext) -> Result<()> {
        self.check_dispatched(context)?;
        ensure!(context.budget.can_consume(1), "根执行没有新活动预算");
        Ok(())
    }

    fn check_dispatched(&self, context: &ExecutionContext) -> Result<()> {
        context.validate()?;
        ensure!(
            context.source == ContextSource::Current
                && context.kind != ExecutionKind::Legacy
                && !context.cancellation.explicitly_cancelled
                && !crate::round_trace::is_cancelled(&context.session_id)
                && !crate::round_trace::is_cancelled(&context.evidence_session_id),
            "根执行已停止、无预算或上下文不可执行"
        );
        Ok(())
    }

    fn consume(&self, context: &ExecutionContext) -> Result<()> {
        self.check_current(context)?;
        // 沿用 gateway 的 child->root 映射、档位及会话累计/时间窗限制，不重置本轮。
        self.consume_execution_budget(context)
            .map_err(anyhow::Error::msg)
    }
    fn account_cleanup(&self, context: &ExecutionContext) -> Result<()> {
        self.account_execution_cleanup(context)
            .map_err(anyhow::Error::msg)
    }
}

/// 只有实际原适配器校验过本次远端强制限费值后才能构造；能力自述不满足此接口。
/// 不实现 Deserialize/Serialize/Debug，不能在回调正文中伪造。
#[cfg(test)]
pub(crate) struct HostEnforcedCostLimit {
    association: OperationAssociation,
    limit: ConnectionCost,
    expires_at_ms: u64,
    evidence_ref: String,
}
#[cfg(all(test, unix))]
impl HostEnforcedCostLimit {
    pub(crate) fn verified(
        association: &OperationAssociation,
        snapshot: &CapabilitySnapshot,
        limit: ConnectionCost,
        evidence_ref: &str,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<Self> {
        reference(evidence_ref)?;
        limit.validate()?;
        ensure!(
            now_ms > 0
                && expires_at_ms > now_ms
                && expires_at_ms - now_ms <= 600_000
                && snapshot.matches_binding(&association.binding)?
                && snapshot.descriptor().id == association.capability_id
                && snapshot.descriptor().revision == association.capability_revision
                && snapshot.has_verified_guarantee(CapabilityGuarantee::EnforcedCostLimit, now_ms),
            "本次远端强制限费缺少有效宿主证据"
        );
        Ok(Self {
            association: association.clone(),
            limit,
            expires_at_ms,
            evidence_ref: evidence_ref.into(),
        })
    }
}

#[cfg(test)]
pub(crate) struct ConnectionResourceReservation<'a> {
    pub policy: &'a ConnectionRootResourcePolicy,
    pub max_response_bytes: u64,
    pub max_concurrency: u32,
    pub cost_upper_bound: Option<ConnectionCost>,
    pub require_hard_cost_limit: bool,
    pub enforced_cost: Option<&'a HostEnforcedCostLimit>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ConnectionResourceRoot {
    pub root_execution_id: String,
    pub actor_ref: String,
    pub project_id: String,
    pub session_id: String,
    pub created_at_ms: u64,
    pub policy: ConnectionRootResourcePolicy,
    pub calls: u64,
    pub polls: u64,
    pub transferred_bytes: u64,
    pub cleanup_calls: u64,
    pub closed: bool,
}
impl ConnectionResourceRoot {
    #[cfg(test)]
    pub fn new(
        association: &OperationAssociation,
        policy: ConnectionRootResourcePolicy,
        now_ms: u64,
    ) -> Result<Self> {
        let root = Self {
            root_execution_id: association.root_execution_id.clone(),
            actor_ref: association.actor_ref.clone(),
            project_id: association.project_id.clone(),
            session_id: association.session_id.clone(),
            created_at_ms: now_ms,
            policy,
            calls: 0,
            polls: 0,
            transferred_bytes: 0,
            cleanup_calls: 0,
            closed: false,
        };
        root.validate()?;
        Ok(root)
    }
    pub fn validate(&self) -> Result<()> {
        for value in [
            &self.root_execution_id,
            &self.actor_ref,
            &self.project_id,
            &self.session_id,
        ] {
            reference(value)?;
        }
        self.policy.validate()?;
        ensure!(
            self.created_at_ms > 0
                && self.policy.deadline_unix_ms > self.created_at_ms
                && self.policy.deadline_unix_ms - self.created_at_ms <= 600_000
                && self.calls <= self.policy.max_calls
                && self.polls <= self.policy.max_polls
                && self.cleanup_calls <= self.policy.max_calls
                && self.transferred_bytes <= self.policy.max_transfer_bytes,
            "根资源记录无效"
        );
        Ok(())
    }
    pub fn check_owner(&self, association: &OperationAssociation) -> Result<()> {
        ensure!(
            self.root_execution_id == association.root_execution_id
                && self.actor_ref == association.actor_ref
                && self.project_id == association.project_id
                && self.session_id == association.session_id,
            "同根执行不能变更主体、项目或用户会话来重置连接预算"
        );
        Ok(())
    }
    #[cfg(test)]
    pub fn charge(&mut self, activity: ConnectionActivity, bytes: u64, now_ms: u64) -> Result<()> {
        ensure!(
            !self.closed && now_ms >= self.created_at_ms && now_ms < self.policy.deadline_unix_ms,
            "根准入已关闭或超过原截止"
        );
        if activity == ConnectionActivity::Poll {
            ensure!(self.polls < self.policy.max_polls, "根状态轮询次数已耗尽");
            self.polls += 1;
        } else {
            ensure!(
                self.calls < self.policy.max_calls,
                "根调用、协调或重试次数已耗尽"
            );
            self.calls += 1;
        }
        self.account_bytes(bytes)
    }
    #[cfg(test)]
    pub fn account_bytes(&mut self, bytes: u64) -> Result<()> {
        self.transferred_bytes = self
            .transferred_bytes
            .checked_add(bytes)
            .filter(|total| *total <= self.policy.max_transfer_bytes)
            .ok_or_else(|| anyhow::anyhow!("根传输字节预算已耗尽"))?;
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ReservedConnectionResources {
    pub reservation_ref: String,
    pub binding: RegistrationBinding,
    pub root_execution_id: String,
    pub reserved_at_ms: u64,
    pub deadline_unix_ms: u64,
    pub max_response_bytes: u64,
    pub max_concurrency: u32,
    pub cost_upper_bound: Option<ConnectionCost>,
    pub hard_cost_limit: bool,
    enforced_cost_evidence_ref: Option<String>,
    enforced_cost_expires_at_ms: Option<u64>,
    pub slot_held: bool,
    pub released_not_sent: bool,
    pub cleanup_claimed: bool,
    usage: Option<StoredConnectionUsageReceipt>,
    previous_report: Option<StoredConnectionUsageReceipt>,
    pub response_charges: Vec<(String, u64, Option<u64>)>,
}
impl ReservedConnectionResources {
    #[cfg(test)]
    pub fn new(
        association: &OperationAssociation,
        reservation_ref: String,
        deadline_unix_ms: u64,
        request: &ConnectionResourceReservation<'_>,
        now_ms: u64,
    ) -> Result<Self> {
        request.policy.validate()?;
        let hard_cost_limit =
            request.require_hard_cost_limit || request.policy.hard_cost_limit.is_some();
        if let Some(cost) = &request.cost_upper_bound {
            cost.validate()?;
        }
        if hard_cost_limit {
            let proof = request
                .enforced_cost
                .ok_or_else(|| anyhow::anyhow!("无法证明远端本次硬限费，拒绝启动"))?;
            ensure!(
                &proof.association == association
                    && proof.expires_at_ms > now_ms
                    && proof.expires_at_ms >= deadline_unix_ms
                    && request.cost_upper_bound.as_ref() == Some(&proof.limit),
                "远端限费证据不覆盖本次操作、费用或截止"
            );
        }
        let reservation = Self {
            reservation_ref,
            binding: association.binding.clone(),
            root_execution_id: association.root_execution_id.clone(),
            reserved_at_ms: now_ms,
            deadline_unix_ms,
            max_response_bytes: request.max_response_bytes,
            max_concurrency: request.max_concurrency,
            cost_upper_bound: request.cost_upper_bound.clone(),
            enforced_cost_evidence_ref: request
                .enforced_cost
                .filter(|_| hard_cost_limit)
                .map(|proof| proof.evidence_ref.clone()),
            enforced_cost_expires_at_ms: request
                .enforced_cost
                .filter(|_| hard_cost_limit)
                .map(|proof| proof.expires_at_ms),
            hard_cost_limit,
            slot_held: false,
            released_not_sent: false,
            cleanup_claimed: false,
            usage: None,
            previous_report: None,
            response_charges: Vec::new(),
        };
        reservation.validate(request.policy)?;
        Ok(reservation)
    }
    pub fn validate(&self, policy: &ConnectionRootResourcePolicy) -> Result<()> {
        reference(&self.reservation_ref)?;
        reference(&self.root_execution_id)?;
        ensure!(
            self.reserved_at_ms > 0
                && self.deadline_unix_ms > self.reserved_at_ms
                && self.deadline_unix_ms <= policy.deadline_unix_ms
                && (1..=policy.max_result_bytes).contains(&self.max_response_bytes)
                && (1..=64).contains(&self.max_concurrency)
                && !(self.slot_held && self.released_not_sent),
            "外部资源预留无效"
        );
        if let Some(cost) = &self.cost_upper_bound {
            cost.validate()?;
        }
        ensure!(
            (!self.hard_cost_limit || self.cost_upper_bound.is_some())
                && (policy.hard_cost_limit.is_none() || self.hard_cost_limit),
            "强制限费缺少预留值或验证"
        );
        if self.hard_cost_limit {
            reference(
                self.enforced_cost_evidence_ref
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("强制限费缺少证据来源"))?,
            )?;
            ensure!(
                self.enforced_cost_expires_at_ms
                    .is_some_and(|expires| expires >= self.deadline_unix_ms),
                "限费证据不覆盖原截止"
            );
        }
        if let Some(usage) = &self.usage {
            usage.validate()?;
        }
        if let Some(report) = &self.previous_report {
            report.validate()?;
            ensure!(
                report.confidence == CostConfidence::Reported
                    && self
                        .usage
                        .as_ref()
                        .is_some_and(|usage| usage.confidence >= CostConfidence::Verified),
                "历史远端计量报告缺少宿主核验"
            );
        }
        ensure!(self.response_charges.len() <= 320, "响应计数历史过大");
        let mut ids = std::collections::HashSet::new();
        for (id, limit, actual) in &self.response_charges {
            reference(id)?;
            ensure!(
                ids.insert(id)
                    && (1..=self.max_response_bytes).contains(limit)
                    && actual.is_none_or(|bytes| bytes <= *limit),
                "响应计数重复或超限"
            );
        }
        Ok(())
    }
    /// 低可信报告不会释放差额；None 仍表示未知，不是零。
    pub fn liability(&self) -> Option<&ConnectionCost> {
        if self.released_not_sent {
            return None;
        }
        if let Some(usage) = &self.usage {
            if matches!(
                usage.confidence,
                CostConfidence::Verified | CostConfidence::Enforced
            ) {
                return Some(&usage.total);
            }
        }
        self.cost_upper_bound.as_ref()
    }
    #[cfg(test)]
    pub fn settle(&mut self, receipt: ConnectionUsageReceipt) -> Result<bool> {
        let receipt = receipt.0;
        receipt.validate()?;
        ensure!(!self.released_not_sent, "未发送操作不能结算远端费用");
        if let Some(old) = &self.usage {
            if old.confidence == CostConfidence::Reported
                && receipt.confidence >= CostConfidence::Verified
            {
                self.previous_report = Some(old.clone());
            } else {
                ensure!(
                    old.receipt_ref == receipt.receipt_ref && old.total == receipt.total,
                    "费用回执与首次记录冲突"
                );
                if old.confidence >= receipt.confidence {
                    return Ok(false);
                }
            }
        }
        self.usage = Some(receipt);
        Ok(true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CostConfidence {
    Unknown,
    Reported,
    Verified,
    Enforced,
}

/// 回调仅能使用 reported；提高可信度须由原计量 owner 做实际验证后调用 verified。
/// 公开观察用量另出脱敏视图，不能把本私有存储结构直接作为 wire 导入。
#[cfg(test)]
pub(crate) struct ConnectionUsageReceipt(StoredConnectionUsageReceipt);
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredConnectionUsageReceipt {
    receipt_ref: String,
    total: ConnectionCost,
    confidence: CostConfidence,
    evidence_ref: Option<String>,
}
#[cfg(test)]
impl ConnectionUsageReceipt {
    pub(crate) fn reported(receipt_ref: String, total: ConnectionCost) -> Result<Self> {
        let receipt = StoredConnectionUsageReceipt {
            receipt_ref,
            total,
            confidence: CostConfidence::Reported,
            evidence_ref: None,
        };
        receipt.validate()?;
        Ok(Self(receipt))
    }
    pub(crate) fn verified(
        receipt_ref: String,
        total: ConnectionCost,
        evidence_ref: String,
        enforced: bool,
    ) -> Result<Self> {
        let receipt = StoredConnectionUsageReceipt {
            receipt_ref,
            total,
            evidence_ref: Some(evidence_ref),
            confidence: if enforced {
                CostConfidence::Enforced
            } else {
                CostConfidence::Verified
            },
        };
        receipt.validate()?;
        Ok(Self(receipt))
    }
}
impl StoredConnectionUsageReceipt {
    fn validate(&self) -> Result<()> {
        reference(&self.receipt_ref)?;
        self.total.validate()?;
        if let Some(reference_value) = &self.evidence_ref {
            reference(reference_value)?;
        }
        ensure!(
            self.confidence != CostConfidence::Unknown
                && (self.confidence == CostConfidence::Reported || self.evidence_ref.is_some()),
            "计量可信度缺少宿主证据"
        );
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg(test)]
pub(crate) struct ConnectionResourceView {
    pub reservation_ref: String,
    pub root_execution_id: String,
    pub deadline_unix_ms: u64,
    pub calls: u64,
    pub polls: u64,
    pub transferred_bytes: u64,
    /// 已领取但未确认完成的本操作响应上限；不是已收到零字节的证明。
    pub pending_response_bytes: u64,
    pub pending_response_reads: usize,
    pub cleanup_calls: u64,
    pub root_closed: bool,
    pub slot_held: bool,
    /// 原适配器已验证的同步活动完成；不等于本地回收、取消确认、业务验收或零费用。
    pub remote_activity_completed: bool,
    pub reserved_cost: Option<ConnectionCost>,
    pub remote_cost: Option<ConnectionCost>,
    pub confidence: CostConfidence,
}
#[cfg(test)]
impl ReservedConnectionResources {
    pub fn view(&self, root: &ConnectionResourceRoot) -> ConnectionResourceView {
        ConnectionResourceView {
            reservation_ref: self.reservation_ref.clone(),
            root_execution_id: self.root_execution_id.clone(),
            deadline_unix_ms: self.deadline_unix_ms,
            calls: root.calls,
            polls: root.polls,
            transferred_bytes: root.transferred_bytes,
            pending_response_bytes: self
                .response_charges
                .iter()
                .filter(|(_, _, actual)| actual.is_none())
                .map(|(_, limit, _)| *limit)
                .sum(),
            pending_response_reads: self
                .response_charges
                .iter()
                .filter(|(_, _, actual)| actual.is_none())
                .count(),
            cleanup_calls: root.cleanup_calls,
            root_closed: root.closed,
            slot_held: self.slot_held,
            remote_activity_completed: false,
            reserved_cost: if self.released_not_sent {
                None
            } else {
                self.cost_upper_bound.clone()
            },
            remote_cost: self.usage.as_ref().map(|usage| usage.total.clone()),
            confidence: self
                .usage
                .as_ref()
                .map(|usage| usage.confidence)
                .unwrap_or(CostConfidence::Unknown),
        }
    }
}

fn reference(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 256
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)),
        "资源元数据需要非秘密有界引用"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::identity::{
        ConnectionKind, RegistrationRegistry, SourceKind, SourceLifecycle, SourceRef, SourceScope,
    };

    const NOW: u64 = 1_000;
    fn association() -> OperationAssociation {
        let instance = "11111111-1111-4111-8111-111111111111";
        let mut registry = RegistrationRegistry::new(instance).unwrap();
        let source = SourceRef::new(
            SourceKind::Software,
            "software",
            SourceScope::new(instance, "authority", "account-a", Some("project-a".into())).unwrap(),
            None,
            SourceLifecycle::known("generation-a").unwrap(),
            "revision-a",
        )
        .unwrap();
        let connection = registry
            .register(ConnectionKind::Software, source, "软件")
            .unwrap();
        registry.set_enabled(&connection, true).unwrap();
        OperationAssociation {
            request_id: "request-a".into(),
            actor_ref: "actor-a".into(),
            project_id: "project-a".into(),
            session_id: "session-a".into(),
            root_execution_id: "root-a".into(),
            execution_id: "execution-a".into(),
            member_instance_id: None,
            evidence_session_id: "evidence-a".into(),
            binding: registry.binding_for(&connection).unwrap(),
            capability_id: "software.read".into(),
            capability_revision: 1,
            authorization_revision: "grant-a".into(),
        }
    }
    fn policy() -> ConnectionRootResourcePolicy {
        ConnectionRootResourcePolicy::from_config(
            &ConnectionFabricConfig::default(),
            2,
            NOW + 500,
            None,
            NOW,
        )
        .unwrap()
    }
    fn reservation(
        policy: &ConnectionRootResourcePolicy,
        cost: Option<ConnectionCost>,
    ) -> ReservedConnectionResources {
        ReservedConnectionResources::new(
            &association(),
            "reservation-a".into(),
            NOW + 500,
            &ConnectionResourceReservation {
                policy,
                max_response_bytes: 128,
                max_concurrency: 1,
                cost_upper_bound: cost,
                require_hard_cost_limit: false,
                enforced_cost: None,
            },
            NOW,
        )
        .unwrap()
    }

    #[test]
    fn 父截止并发与字节限制取小且零不是无限() {
        let policy = policy();
        assert_eq!(policy.deadline_unix_ms, NOW + 500);
        assert_eq!(policy.max_concurrent_connection, 2);
        assert!(ConnectionRootResourcePolicy::from_config(
            &ConnectionFabricConfig::default(),
            0,
            NOW + 500,
            None,
            NOW
        )
        .is_err());
        let mut invalid = policy.clone();
        invalid.max_calls = 0;
        assert!(invalid.validate().is_err());
        let mut invalid = policy;
        invalid.max_result_bytes = 1024 * 1024 + 1;
        assert!(invalid.validate().is_err());
        assert!(ConnectionCost {
            currency: "usd".into(),
            micros: 1
        }
        .validate()
        .is_err());
    }

    #[test]
    fn 调用协调重试回答核验与取消共用调用上限而轮询单独有界() {
        let mut root = ConnectionResourceRoot::new(&association(), policy(), NOW).unwrap();
        for activity in [
            ConnectionActivity::Invoke,
            ConnectionActivity::Coordinate,
            ConnectionActivity::Retry,
            ConnectionActivity::Answer,
            ConnectionActivity::Verify,
            ConnectionActivity::Cancel,
        ] {
            root.charge(activity, 1, NOW).unwrap();
        }
        assert_eq!(root.calls, 6);
        for _ in 0..root.policy.max_polls {
            root.charge(ConnectionActivity::Poll, 1, NOW).unwrap();
        }
        assert!(root.charge(ConnectionActivity::Poll, 0, NOW).is_err());
        while root.calls < root.policy.max_calls {
            root.charge(ConnectionActivity::Retry, 0, NOW).unwrap();
        }
        assert!(root.charge(ConnectionActivity::Coordinate, 0, NOW).is_err());
        assert!(root
            .charge(ConnectionActivity::Invoke, 0, NOW + 500)
            .is_err());
        let mut other = association();
        other.actor_ref = "other-actor".into();
        assert!(root.check_owner(&other).is_err());
    }

    #[test]
    fn 未知费用不等于零且重复远端报告不能释放预留() {
        let policy = policy();
        let mut unknown = reservation(&policy, None);
        assert!(unknown
            .view(&ConnectionResourceRoot::new(&association(), policy.clone(), NOW).unwrap())
            .remote_cost
            .is_none());
        assert_eq!(
            unknown
                .view(&ConnectionResourceRoot::new(&association(), policy.clone(), NOW).unwrap())
                .confidence,
            CostConfidence::Unknown
        );
        assert!(unknown
            .settle(
                ConnectionUsageReceipt::verified(
                    "receipt-zero".into(),
                    ConnectionCost {
                        currency: "USD".into(),
                        micros: 0
                    },
                    "host-meter".into(),
                    false
                )
                .unwrap()
            )
            .unwrap());
        assert_eq!(unknown.liability().unwrap().micros, 0);
        let cost = ConnectionCost {
            currency: "USD".into(),
            micros: 100,
        };
        let mut reserved = reservation(&policy, Some(cost));
        let reported = || {
            ConnectionUsageReceipt::reported(
                "receipt-a".into(),
                ConnectionCost {
                    currency: "USD".into(),
                    micros: 1,
                },
            )
            .unwrap()
        };
        assert!(reserved.settle(reported()).unwrap());
        assert!(!reserved.settle(reported()).unwrap());
        assert_eq!(reserved.liability().unwrap().micros, 100);
        let verified = || {
            ConnectionUsageReceipt::verified(
                "host-receipt-a".into(),
                ConnectionCost {
                    currency: "USD".into(),
                    micros: 60,
                },
                "host-meter".into(),
                false,
            )
            .unwrap()
        };
        assert!(reserved.settle(verified()).unwrap());
        assert!(!reserved.settle(verified()).unwrap());
        assert_eq!(reserved.liability().unwrap().micros, 60);
        assert_eq!(reserved.previous_report.as_ref().unwrap().total.micros, 1);
    }

    #[test]
    fn 硬费用任务没有本次强制限费证据时拒绝而非相信上限参数() {
        let association = association();
        let mut policy = policy();
        policy.hard_cost_limit = Some(ConnectionCost {
            currency: "USD".into(),
            micros: 100,
        });
        let request = ConnectionResourceReservation {
            policy: &policy,
            max_response_bytes: 128,
            max_concurrency: 1,
            cost_upper_bound: Some(ConnectionCost {
                currency: "USD".into(),
                micros: 10,
            }),
            require_hard_cost_limit: false,
            enforced_cost: None,
        };
        assert!(ReservedConnectionResources::new(
            &association,
            "reservation-a".into(),
            NOW + 500,
            &request,
            NOW
        )
        .is_err());
    }

    #[test]
    fn 远端报告不能改写已核实费用且未发预留释放不是远端零费用证明() {
        let policy = policy();
        let mut resources = reservation(
            &policy,
            Some(ConnectionCost {
                currency: "USD".into(),
                micros: 100,
            }),
        );
        resources
            .settle(
                ConnectionUsageReceipt::verified(
                    "receipt-a".into(),
                    ConnectionCost {
                        currency: "USD".into(),
                        micros: 50,
                    },
                    "meter-a".into(),
                    true,
                )
                .unwrap(),
            )
            .unwrap();
        assert!(resources
            .settle(
                ConnectionUsageReceipt::reported(
                    "receipt-a".into(),
                    ConnectionCost {
                        currency: "USD".into(),
                        micros: 0
                    }
                )
                .unwrap()
            )
            .is_err());
        assert_eq!(resources.liability().unwrap().micros, 50);
        let mut not_sent = reservation(
            &policy,
            Some(ConnectionCost {
                currency: "USD".into(),
                micros: 100,
            }),
        );
        not_sent.released_not_sent = true;
        assert!(not_sent.liability().is_none());
        assert!(not_sent
            .settle(
                ConnectionUsageReceipt::reported(
                    "receipt-a".into(),
                    ConnectionCost {
                        currency: "USD".into(),
                        micros: 0
                    }
                )
                .unwrap()
            )
            .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn 连接活动消费真实gateway原根会话计数而非新预算桶() {
        use crate::execution_context::WorkspaceBoundary;
        use crate::types::ToolScope;
        let root = std::env::var_os("EXM_TEST_TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp/opencode"))
            .join(format!("connection-shared-budget-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = crate::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.memory_enabled = false;
        config.security.tool_call_budget = crate::config::ToolCallBudget {
            per_turn: 3,
            per_session: 10,
            per_window: 0,
            window_secs: 60,
        };
        let core = crate::Core::with_config(config).unwrap();
        let session = core.create_session("共享根预算").unwrap();
        let tools = core.orchestrator().tools.clone();
        let context = ExecutionContext::root(
            &session.id,
            WorkspaceBoundary::default(),
            ToolScope::Computer,
            ["connection_invoke"],
            false,
            false,
            Some(64),
        )
        .unwrap();
        tools.consume_tool_budget(&session.id).unwrap();
        ConnectionRootBudgetSource::consume(tools.as_ref(), &context).unwrap();
        ConnectionRootBudgetSource::consume(tools.as_ref(), &context).unwrap();
        assert!(ConnectionRootBudgetSource::consume(tools.as_ref(), &context).is_err());
        assert_eq!(tools.tool_budget_snapshot(&session.id)["turnUsed"], 3);
        drop(tools);
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}
