//! 重开后的显式只读任务核验。不恢复活动租约，不返回 start/invoke/answer 权限，
//! 也不把远端“任务不存在”当作未发生副作用或可以新建同名任务的证明。
use super::operation_state::Observation;
#[cfg(all(test, unix))]
use super::operation_state::RemoteCorrelation;
use serde::{Deserialize, Serialize};

pub(super) const MAX_RECOVERY_ATTEMPTS: usize = 16;

/// 仅由原适配器消费；无 Clone/Serialize/Deserialize，不能当成 wire 或持久执行票据。
#[cfg(all(test, unix))]
pub(crate) struct ConnectionRecoveryPermit {
    pub(super) _ledger: super::operation_ledger::ConnectionOperationLedger,
    pub(super) operation_id: String,
    pub(super) query_ref: String,
    pub(super) remote: RemoteCorrelation,
    pub(super) deadline_unix_ms: u64,
    /// 仅限本次查询的当前准入/握手/任务保证窗口；不改写原异步业务截止。
    pub(super) query_deadline: tokio::time::Instant,
    pub(super) max_response_bytes: u64,
    pub(super) control: super::operation_control::LocalConnectionControl,
    pub(super) resolved: bool,
}

#[cfg(all(test, unix))]
impl Drop for ConnectionRecoveryPermit {
    fn drop(&mut self) {
        if !self.resolved
            && self
                ._ledger
                .interrupt_recovery_query(&self.operation_id, &self.query_ref)
                .is_err()
        {
            eprintln!("[connections] 只读查询中断记录未确认；保留原响应预留且不得重放原领取");
        }
    }
}

/// 固定状态端点的最小回执；不包含正文、工具请求、URL、路径或新执行意图。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg(all(test, unix))]
pub(crate) struct ConnectionRecoveryReply {
    pub remote: RemoteCorrelation,
    pub outcome: ConnectionRecoveryOutcome,
}
#[cfg(all(test, unix))]
impl ConnectionRecoveryPermit {
    pub(crate) fn remote(&self) -> &RemoteCorrelation {
        &self.remote
    }
    pub(crate) fn deadline_unix_ms(&self) -> u64 {
        self.deadline_unix_ms
    }
    pub(crate) fn query_deadline(&self) -> tokio::time::Instant {
        self.query_deadline
    }
    pub(crate) fn max_response_bytes(&self) -> u64 {
        self.max_response_bytes
    }
    pub(super) fn interrupt(&mut self) -> anyhow::Result<()> {
        self._ledger
            .interrupt_recovery_query(&self.operation_id, &self.query_ref)?;
        self.resolved = true;
        Ok(())
    }
}

/// 原适配器只提交有界分类，不复制 URL、路径、错误正文或可执行提议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ConnectionRecoveryOutcome {
    Report { report: Observation },
    TaskMissing,
    Unavailable,
    InvalidResponse,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RecoveryAttempt {
    pub query_ref: String,
    pub operation_revision: u64,
    pub requested_at_ms: u64,
    pub deadline_unix_ms: u64,
    pub completed_at_ms: Option<u64>,
    pub interrupted: bool,
    pub outcome: Option<ConnectionRecoveryOutcome>,
}
impl RecoveryAttempt {
    pub(super) fn validate(&self) -> anyhow::Result<()> {
        let id = uuid::Uuid::parse_str(&self.query_ref)?;
        anyhow::ensure!(
            !id.is_nil()
                && id.to_string() == self.query_ref
                && self.operation_revision > 0
                && self.requested_at_ms > 0
                && self.deadline_unix_ms > self.requested_at_ms
                && self.deadline_unix_ms - self.requested_at_ms <= 600_000
                && self.completed_at_ms.is_some() == self.outcome.is_some()
                && (!self.interrupted || self.completed_at_ms.is_none())
                && self
                    .completed_at_ms
                    .is_none_or(|completed| completed >= self.requested_at_ms),
            "任务核验记录无效"
        );
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg(all(test, unix))]
pub(crate) struct ConnectionRecoveryView {
    pub query_ref: String,
    pub operation_revision: u64,
    pub requested_at_ms: u64,
    pub deadline_unix_ms: u64,
    pub completed_at_ms: Option<u64>,
    pub interrupted: bool,
    pub outcome: Option<ConnectionRecoveryOutcome>,
    // 只读核验记录不成为宿主的成功、无效果、零费用或可再次发送的结论。
    pub provenance: &'static str,
}
#[cfg(all(test, unix))]
impl RecoveryAttempt {
    pub(super) fn view(&self) -> ConnectionRecoveryView {
        ConnectionRecoveryView {
            query_ref: self.query_ref.clone(),
            operation_revision: self.operation_revision,
            requested_at_ms: self.requested_at_ms,
            completed_at_ms: self.completed_at_ms,
            deadline_unix_ms: self.deadline_unix_ms,
            interrupted: self.interrupted,
            outcome: self.outcome,
            provenance: "adapter_readback",
        }
    }
}
