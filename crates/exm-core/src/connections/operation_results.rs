//! 适配器结果的受信账本元数据。只从本机耐久账本恢复，不是 wire 输入或产物仓库。
//! 不保存正文、内容摘要、凭据或远端任意路径；私有 HMAC 仅用于原观察一致性检查。

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DocumentResultKind {
    Document,
    Replaced,
    Conflict,
    NotFound,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct DocumentResultRecord {
    pub record_ref: String,
    pub response_ref: String,
    pub kind: DocumentResultKind,
    pub recorded_at_ms: u64,
    pub activity_completed: bool,
    pub completion_evidence_ref: Option<String>,
    pub private_tag: [u8; 32],
}
impl DocumentResultRecord {
    pub fn validate(&self) -> Result<()> {
        uuid_ref(&self.record_ref)?;
        uuid_ref(&self.response_ref)?;
        ensure!(
            self.recorded_at_ms > 0 && self.private_tag != [0; 32],
            "文档结果记录无效"
        );
        ensure!(
            self.activity_completed == self.completion_evidence_ref.is_some(),
            "同步完成缺少原宿主保证证据"
        );
        if let Some(reference) = &self.completion_evidence_ref {
            ensure!(
                !reference.is_empty()
                    && reference.len() <= 128
                    && reference
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)),
                "同步完成保证引用无效"
            );
        }
        Ok(())
    }
}

/// 在独立读取越过发送边界之前提交，不能用旧读取或并发中的旧响应倒填因果关系。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct DocumentReadbackLink {
    pub original_operation_id: String,
    pub original_result_ref: String,
}
impl DocumentReadbackLink {
    pub fn validate(&self) -> Result<()> {
        uuid_ref(&self.original_operation_id)?;
        uuid_ref(&self.original_result_ref)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct DocumentVerificationRecord {
    pub record_ref: String,
    pub readback_operation_id: String,
    pub readback_result_ref: String,
    pub recorded_at_ms: u64,
}
impl DocumentVerificationRecord {
    pub fn validate(&self) -> Result<()> {
        uuid_ref(&self.record_ref)?;
        uuid_ref(&self.readback_operation_id)?;
        uuid_ref(&self.readback_result_ref)?;
        ensure!(self.recorded_at_ms > 0, "文档核验时钟无效");
        Ok(())
    }
}

fn uuid_ref(value: &str) -> Result<()> {
    let id = uuid::Uuid::parse_str(value)?;
    ensure!(
        !id.is_nil() && id.to_string() == value,
        "文档记录需要规范的非空宿主引用"
    );
    Ok(())
}
