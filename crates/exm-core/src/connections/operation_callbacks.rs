//! 操作级回调 wire 只允许远端报告，不接受本地主体/会话、授权、效果或宿主验证字段。
//! 回调票据只用于精确操作的观察；不是工具执行、用户回答或管理 API 的 bearer key。
#[cfg(all(test, unix))]
use super::operation_resources::ConnectionCost;
#[cfg(all(test, unix))]
use super::operation_state::Observation;
use super::operation_state::RemoteCorrelation;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CallbackScope {
    Progress,
    Input,
    Result,
    Usage,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg(all(test, unix))]
pub(crate) enum ConnectionCallbackEvent {
    Observation {
        report: Observation,
    },
    Usage {
        receipt_ref: String,
        total: ConnectionCost,
    },
}
#[cfg(all(test, unix))]
impl ConnectionCallbackEvent {
    pub(super) fn scope(&self) -> CallbackScope {
        match self {
            Self::Usage { .. } => CallbackScope::Usage,
            Self::Observation {
                report: Observation::AwaitingInput {},
            } => CallbackScope::Input,
            Self::Observation {
                report:
                    Observation::ResultReceived {}
                    | Observation::ProcessExited { .. }
                    | Observation::TextReported {}
                    | Observation::ClaimedDone {},
            } => CallbackScope::Result,
            _ => CallbackScope::Progress,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg(all(test, unix))]
pub(crate) struct ConnectionCallbackEnvelope {
    pub ticket_ref: String,
    pub event_id: String,
    pub sequence: u64,
    pub operation_revision: u64,
    pub remote: RemoteCorrelation,
    pub event: ConnectionCallbackEvent,
}
#[cfg(all(test, unix))]
impl ConnectionCallbackEnvelope {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= 64 * 1024,
            "回调大小无效"
        );
        let envelope: Self =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("回调格式或字段无效"))?;
        for value in [&envelope.ticket_ref, &envelope.event_id] {
            let id = uuid::Uuid::parse_str(value)?;
            ensure!(!id.is_nil() && id.to_string() == *value, "回调引用无效");
        }
        ensure!(
            envelope.sequence > 0 && envelope.operation_revision > 0,
            "回调序列或操作版本无效"
        );
        Ok(envelope)
    }
}

/// 没有 Serialize/Debug/Clone，秘密只交原适配器一次，不能进入持久快照或事件。
#[cfg(all(test, unix))]
pub(crate) struct ConnectionCallbackTicket {
    pub(super) ticket_ref: String,
    pub(super) secret: String,
}
#[cfg(all(test, unix))]
impl ConnectionCallbackTicket {
    pub(crate) fn ticket_ref(&self) -> &str {
        &self.ticket_ref
    }
    pub(crate) fn authorization(&self) -> Result<reqwest::header::HeaderValue> {
        let mut value = reqwest::header::HeaderValue::from_str(&format!(
            "ExmCallback {}.{}",
            self.ticket_ref, self.secret
        ))?;
        value.set_sensitive(true);
        Ok(value)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CallbackReceipt {
    pub event_id: String,
    pub sequence: u64,
    pub body_tag: [u8; 32],
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CallbackRegistration {
    pub ticket_ref: String,
    pub authorization_tag: [u8; 32],
    pub remote: RemoteCorrelation,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    pub scopes: BTreeSet<CallbackScope>,
    pub last_sequence: u64,
    pub receipts: Vec<CallbackReceipt>,
    pub renewals: u8,
    pub revoked: bool,
}
impl CallbackRegistration {
    pub(super) fn validate(&self) -> Result<()> {
        let id = uuid::Uuid::parse_str(&self.ticket_ref)?;
        ensure!(
            !id.is_nil()
                && id.to_string() == self.ticket_ref
                && self.authorization_tag != [0; 32]
                && self.issued_at_ms > 0
                && self.expires_at_ms > self.issued_at_ms
                && self.expires_at_ms - self.issued_at_ms <= 60_000
                && !self.scopes.is_empty()
                && self.renewals <= 8
                && self.receipts.len() <= 128,
            "回调租约元数据无效"
        );
        let mut ids = std::collections::HashSet::new();
        let mut sequence = 0;
        for receipt in &self.receipts {
            let id = uuid::Uuid::parse_str(&receipt.event_id)?;
            ensure!(
                !id.is_nil()
                    && id.to_string() == receipt.event_id
                    && ids.insert(&receipt.event_id)
                    && receipt.sequence > sequence
                    && receipt.body_tag != [0; 32],
                "回调去重记录无效"
            );
            sequence = receipt.sequence;
        }
        ensure!(sequence == self.last_sequence, "回调高水位不一致");
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(all(test, unix))]
pub(crate) enum CallbackDisposition {
    Applied,
    Duplicate,
    Stale,
    Closed,
}
