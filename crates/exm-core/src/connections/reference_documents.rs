//! loopback 文档软件 v1 的内部协议映射。不是通用 HTTP 工具，不注册生产入口。
//! 正常构建保留账本校验所需的能力标识，协议实现由单元测试调用。
//! 每个目标精确绑定软件来源的账户和文档子资源；正文、摘要和回执均不进入普通审计。
//! 完整回执先提交待核验/拒绝态，显式因果读取另行核验内容；不冒充取消或本地回收。
//! 仅在当前宿主已验证同步完成保证且原协议明确结束活动时释放业务槽，不清未知费用。

#[cfg(test)]
use super::adapter_registry::{AdapterAction, AdapterContract};
#[cfg(all(test, unix))]
use super::authorization::ConnectionGrantAdmission;
#[cfg(test)]
use super::capability::{
    CapabilityDescriptor, CapabilityEffect, CapabilityLimits, CapabilityRole, CapabilitySupport,
    CapabilityVersion, DataDestination, IdempotencySupport, PayloadSchema,
    CAPABILITY_CONTRACT_VERSION,
};
#[cfg(test)]
use super::identity::{ConnectionKind, RegistrationBinding, SourceKind};
#[cfg(all(test, unix))]
use super::operation_ledger::{ConnectionOperationLedger, ConnectionOperationServices};
#[cfg(all(test, unix))]
use super::operation_results::DocumentResultKind;
#[cfg(test)]
use super::operation_state::OperationIdentity;
#[cfg(all(test, unix))]
use super::operation_state::{ConnectionOperation, OperationRevision};
#[cfg(all(test, unix))]
use super::operation_transport::ConnectionHttpResponse;
#[cfg(test)]
use anyhow::{ensure, Context, Result};
#[cfg(test)]
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::Value;
#[cfg(test)]
use sha2::{Digest, Sha256};
#[cfg(test)]
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[cfg(test)]
pub(crate) const ADAPTER_ID: &str = "reference-documents-v1";
pub(super) const READ_CAPABILITY: &str = "reference.documents.read";
pub(super) const WRITE_CAPABILITY: &str = "reference.documents.replace";
#[cfg(test)]
const MAX_DOCUMENT_BYTES: u64 = 64 * 1024;

#[cfg(test)]
pub(crate) fn contract() -> AdapterContract {
    AdapterContract {
        id: ADAPTER_ID.into(),
        version: CAPABILITY_CONTRACT_VERSION,
        target_kinds: HashSet::from([ConnectionKind::Software]),
        actions: BTreeSet::from([AdapterAction::Invoke]),
        required_capabilities: BTreeSet::from([READ_CAPABILITY.into()]),
        max_capabilities: 2,
    }
}

/// 本参考协议不创建异步任务、AI 上下文或本地工具回调；支持声明仍不是验证证据。
#[cfg(test)]
pub(crate) fn capability(
    destination: DataDestination,
    write: bool,
    revision: u64,
) -> Result<CapabilityDescriptor> {
    ensure!(
        matches!(&destination, DataDestination::Remote { .. }),
        "参考软件需要独立批准的远端目的地"
    );
    let mut input_fields = BTreeMap::from([
        ("accountRef".into(), text(128)),
        ("documentId".into(), text(128)),
        ("action".into(), text(16)),
    ]);
    if write {
        input_fields.insert("expectedRevision".into(), PayloadSchema::Integer);
        input_fields.insert("content".into(), text(MAX_DOCUMENT_BYTES));
    }
    let input_schema = object(input_fields, true);
    let result_schema = PayloadSchema::Object {
        fields: BTreeMap::from([
            ("kind".into(), text(16)),
            ("revision".into(), PayloadSchema::Integer),
            ("currentRevision".into(), PayloadSchema::Integer),
            ("content".into(), text(MAX_DOCUMENT_BYTES)),
            ("sha256".into(), text(64)),
        ]),
        required: BTreeSet::from(["kind".into()]),
    };
    let output_schema = object(
        BTreeMap::from([
            (
                "version".into(),
                object(
                    BTreeMap::from([
                        ("major".into(), PayloadSchema::Integer),
                        ("minor".into(), PayloadSchema::Integer),
                    ]),
                    true,
                ),
            ),
            ("operationId".into(), text(128)),
            ("requestId".into(), text(128)),
            ("remoteInstanceId".into(), text(128)),
            ("accountRef".into(), text(128)),
            ("documentId".into(), text(128)),
            ("activityComplete".into(), PayloadSchema::Boolean),
            ("result".into(), result_schema),
        ]),
        true,
    );
    let descriptor = CapabilityDescriptor {
        version: CAPABILITY_CONTRACT_VERSION,
        id: if write {
            WRITE_CAPABILITY
        } else {
            READ_CAPABILITY
        }
        .into(),
        revision,
        role: CapabilityRole::ToolProvider,
        input_schema,
        output_schema,
        effects: BTreeSet::from([if write {
            CapabilityEffect::Write
        } else {
            CapabilityEffect::Read
        }]),
        data_destinations: BTreeSet::from([destination]),
        limits: CapabilityLimits {
            timeout_ms: 10_000,
            // JSON 转义可将一个内容字节编码为六字节；完整载荷仍受独立正文上限约束。
            max_input_bytes: 400 * 1024,
            max_output_bytes: 400 * 1024,
            max_concurrency: 1,
        },
        support: CapabilitySupport {
            synchronous_completion: true,
            idempotency: if write {
                IdempotencySupport::RequestKey
            } else {
                IdempotencySupport::Unsupported
            },
            ..CapabilitySupport::default()
        },
    };
    descriptor.validate()?;
    Ok(descriptor)
}
#[cfg(test)]
fn text(max_bytes: u64) -> PayloadSchema {
    PayloadSchema::String { max_bytes }
}
#[cfg(test)]
fn object(fields: BTreeMap<String, PayloadSchema>, all_required: bool) -> PayloadSchema {
    let required = if all_required {
        fields.keys().cloned().collect()
    } else {
        BTreeSet::new()
    };
    PayloadSchema::Object { fields, required }
}

/// 由受信来源 owner 装配；没有 URL、路径或调用方 client，也不能指向设备或 AI。
#[cfg(test)]
pub(crate) struct ReferenceDocumentTarget {
    binding: RegistrationBinding,
    remote_instance_id: String,
    document_id: String,
}
#[cfg(test)]
impl ReferenceDocumentTarget {
    pub(crate) fn new(binding: RegistrationBinding, remote_instance_id: String) -> Result<Self> {
        ensure!(
            binding.connection().kind() == ConnectionKind::Software
                && binding.source().kind() == SourceKind::Software
                && binding.source().source_id() == ADAPTER_ID,
            "参考文档桥只接受软件来源，不桥接设备、MCP 或 AI 身份"
        );
        reference(&remote_instance_id)?;
        let document_id = binding
            .source()
            .subresource_id()
            .context("参考文档目标须有确切文档子资源")?
            .to_owned();
        reference(&document_id)?;
        reference(binding.source().scope().account_id())?;
        Ok(Self {
            binding,
            remote_instance_id,
            document_id,
        })
    }

    /// 输入是固定账户/文档与结构化数据；写入必须携带非零旧版本，拒绝盲覆盖或版本溢出。
    pub(crate) fn read(&self) -> ReferenceDocumentRequest {
        ReferenceDocumentRequest {
            binding: self.binding.clone(),
            remote_instance_id: self.remote_instance_id.clone(),
            account_ref: self.binding.source().scope().account_id().into(),
            document_id: self.document_id.clone(),
            action: DocumentAction::Read,
        }
    }
    pub(crate) fn replace(
        &self,
        expected_revision: u64,
        content: String,
    ) -> Result<ReferenceDocumentRequest> {
        ensure!(
            expected_revision > 0
                && expected_revision < u64::MAX
                && content.len() as u64 <= MAX_DOCUMENT_BYTES,
            "条件写入版本或文档大小无效"
        );
        Ok(ReferenceDocumentRequest {
            action: DocumentAction::Replace {
                expected_revision,
                content,
            },
            ..self.read()
        })
    }
}

/// 无 Serialize/Debug；仅 input() 明确提供原审批/出站白名单所需的完整有效参数。
#[cfg(test)]
pub(crate) struct ReferenceDocumentRequest {
    binding: RegistrationBinding,
    remote_instance_id: String,
    account_ref: String,
    document_id: String,
    action: DocumentAction,
}
#[cfg(test)]
enum DocumentAction {
    Read,
    Replace {
        expected_revision: u64,
        content: String,
    },
}
#[cfg(test)]
impl ReferenceDocumentRequest {
    pub(crate) fn input(&self) -> Value {
        match &self.action {
            DocumentAction::Read => {
                serde_json::json!({ "action": "read", "accountRef": self.account_ref, "documentId": self.document_id })
            }
            DocumentAction::Replace {
                expected_revision,
                content,
            } => serde_json::json!({ "action": "replace", "accountRef": self.account_ref,
                "documentId": self.document_id, "expectedRevision": expected_revision, "content": content }),
        }
    }

    /// 只能消费原真实 HTTP 回读，不能把回调自报正文或其他操作的 JSON 当成本次结果。
    #[cfg(all(test, unix))]
    pub(crate) fn receive(
        &self,
        response: ConnectionHttpResponse,
        identity: &OperationIdentity,
        admission: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<ReferenceDocumentObservation> {
        let response_operation_id = response.operation_id().to_owned();
        let status = response.status();
        response.decode_json_with(
            admission,
            services,
            |envelope: DocumentEnvelope, readback| {
                ensure!(
                    response_operation_id == identity.operation_id()
                        && identity.association() == admission.association
                        && self.binding == admission.association.binding
                        && self.input() == *admission.capability.input,
                    "参考文档回读不是原操作、目标或批准参数"
                );
                let expected_id = match &self.action {
                    DocumentAction::Read => READ_CAPABILITY,
                    DocumentAction::Replace { .. } => WRITE_CAPABILITY,
                };
                ensure!(
                    identity.association().capability_id == expected_id,
                    "参考文档动作与原能力不匹配"
                );
                let mut observation = self.validate_response(identity, status, envelope)?;
                observation.record_ref = Some(readback.record_document(&observation)?);
                observation.deadline = Some(readback.deadline());
                Ok(observation)
            },
        )
    }

    fn validate_response(
        &self,
        identity: &OperationIdentity,
        status: u16,
        envelope: DocumentEnvelope,
    ) -> Result<ReferenceDocumentObservation> {
        envelope.version.validate()?;
        ensure!(
            identity.association().binding == self.binding
                && envelope.activity_complete
                && envelope.operation_id == identity.operation_id()
                && envelope.request_id == identity.association().request_id
                && envelope.remote_instance_id == self.remote_instance_id
                && envelope.account_ref == self.account_ref
                && envelope.document_id == self.document_id,
            "参考文档回执关联不匹配，不能按同名或旧内容认领"
        );
        // 202 仅受理；本协议只接受同步的固定 200/201 回执，不把其当异步成功。
        let observation = match (&self.action, status, envelope.result) {
            (
                DocumentAction::Read,
                200,
                DocumentResult::Document {
                    revision,
                    content,
                    sha256,
                },
            ) => {
                ensure!(
                    revision > 0
                        && content.len() as u64 <= MAX_DOCUMENT_BYTES
                        && digest_matches(&content, &sha256),
                    "参考文档正文、版本或摘要无效"
                );
                DocumentObservation::Document {
                    remote_instance_id: self.remote_instance_id.clone(),
                    revision,
                    content,
                    sha256,
                }
            }
            (
                DocumentAction::Replace {
                    expected_revision,
                    content,
                },
                200 | 201,
                DocumentResult::Replaced { revision, sha256 },
            ) => {
                ensure!(
                    revision == *expected_revision + 1 && digest_matches(content, &sha256),
                    "条件写入回执与批准版本或正文不匹配"
                );
                DocumentObservation::Replaced {
                    remote_instance_id: self.remote_instance_id.clone(),
                    revision,
                    sha256,
                }
            }
            (
                DocumentAction::Replace { .. },
                200,
                DocumentResult::Conflict { current_revision },
            ) => {
                ensure!(current_revision > 0, "版本冲突回执无效");
                DocumentObservation::Conflict { current_revision }
            }
            (_, 200, DocumentResult::NotFound {}) => DocumentObservation::NotFound,
            _ => anyhow::bail!("参考文档状态或回执种类不符合原动作"),
        };
        Ok(ReferenceDocumentObservation {
            identity: identity.clone(),
            data: observation,
            #[cfg(all(test, unix))]
            record_ref: None,
            #[cfg(all(test, unix))]
            deadline: None,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg(test)]
struct DocumentEnvelope {
    version: CapabilityVersion,
    operation_id: String,
    request_id: String,
    remote_instance_id: String,
    account_ref: String,
    document_id: String,
    activity_complete: bool,
    result: DocumentResult,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg(test)]
enum DocumentResult {
    Document {
        revision: u64,
        content: String,
        sha256: String,
    },
    Replaced {
        revision: u64,
        sha256: String,
    },
    Conflict {
        #[serde(rename = "currentRevision")]
        current_revision: u64,
    },
    NotFound {},
}

/// 不实现 Deserialize/Serialize/Debug，不能从 wire 恢复或直接塞入事件/模型上下文。
/// Document 正文仍须经原外部文本包装/脱敏和当前 ACL 才可交付。
#[cfg(test)]
pub(crate) struct ReferenceDocumentObservation {
    identity: OperationIdentity,
    data: DocumentObservation,
    #[cfg(all(test, unix))]
    record_ref: Option<String>,
    #[cfg(all(test, unix))]
    deadline: Option<tokio::time::Instant>,
}
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg(test)]
enum DocumentObservation {
    Document {
        remote_instance_id: String,
        revision: u64,
        content: String,
        sha256: String,
    },
    Replaced {
        remote_instance_id: String,
        revision: u64,
        sha256: String,
    },
    Conflict {
        current_revision: u64,
    },
    NotFound,
}
/// 只是两次已准入回读的精确比对，不是任意可反序列化的 verified 票据。
#[cfg(test)]
pub(crate) struct ReferenceWriteReadback {
    original: OperationIdentity,
    readback: OperationIdentity,
    #[cfg(all(test, unix))]
    original_result_ref: Option<String>,
    #[cfg(all(test, unix))]
    readback_result_ref: Option<String>,
    #[cfg(all(test, unix))]
    deadline: Option<tokio::time::Instant>,
}
#[cfg(test)]
impl ReferenceDocumentObservation {
    #[cfg(all(test, unix))]
    pub(super) fn check_deadline(&self) -> Result<()> {
        ensure!(
            self.deadline
                .is_some_and(|deadline| tokio::time::Instant::now() < deadline),
            "原文档观察缺少有效单调业务截止"
        );
        Ok(())
    }
    #[cfg(all(test, unix))]
    pub(super) fn identity(&self) -> &OperationIdentity {
        &self.identity
    }
    #[cfg(all(test, unix))]
    pub(super) fn record_ref(&self) -> Result<&str> {
        self.record_ref.as_deref().context("原文档观察尚未耐久提交")
    }
    #[cfg(all(test, unix))]
    pub(super) fn kind(&self) -> DocumentResultKind {
        match &self.data {
            DocumentObservation::Document { .. } => DocumentResultKind::Document,
            DocumentObservation::Replaced { .. } => DocumentResultKind::Replaced,
            DocumentObservation::Conflict { .. } => DocumentResultKind::Conflict,
            DocumentObservation::NotFound => DocumentResultKind::NotFound,
        }
    }
    /// 只供账本私有 HMAC；不导出到普通审计、事件或客户端。
    #[cfg(all(test, unix))]
    pub(super) fn fingerprint_bytes(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(&self.identity, &self.data))?)
    }

    /// 单独读取必须在发送前绑定原已提交写回执，不允许拿更早读取倒填因果关系。
    #[cfg(all(test, unix))]
    pub(crate) fn bind_readback(
        &self,
        ledger: &ConnectionOperationLedger,
        target: (&str, OperationRevision),
        admission: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<()> {
        ensure!(
            self.kind() == DocumentResultKind::Replaced,
            "独立核验需要原条件替换回执"
        );
        ledger.bind_document_readback(self, target, admission, services)
    }

    pub(crate) fn verify_readback(&self, readback: &Self) -> Result<ReferenceWriteReadback> {
        let DocumentObservation::Replaced {
            remote_instance_id: write_instance,
            revision: expected_revision,
            sha256: expected_sha256,
        } = &self.data
        else {
            anyhow::bail!("原观察不是条件写入回执");
        };
        let DocumentObservation::Document {
            remote_instance_id: read_instance,
            revision,
            content,
            sha256,
        } = &readback.data
        else {
            anyhow::bail!("核验缺少独立实际文档读取");
        };
        let write_identity = &self.identity;
        let read_identity = &readback.identity;
        let a = write_identity.association();
        let b = read_identity.association();
        ensure!(
            write_instance == read_instance
                && write_identity.operation_id() != read_identity.operation_id()
                && a.request_id != b.request_id
                && a.binding == b.binding
                && a.actor_ref == b.actor_ref
                && a.project_id == b.project_id
                && a.session_id == b.session_id
                && a.root_execution_id == b.root_execution_id
                && a.execution_id == b.execution_id
                && a.evidence_session_id == b.evidence_session_id
                && a.member_instance_id == b.member_instance_id
                && a.capability_id == WRITE_CAPABILITY
                && b.capability_id == READ_CAPABILITY
                && revision == expected_revision
                && sha256 == expected_sha256
                && digest_matches(content, sha256),
            "实际回读与原写入的账户、文档、执行或精确版本不匹配"
        );
        Ok(ReferenceWriteReadback {
            original: write_identity.clone(),
            readback: read_identity.clone(),
            #[cfg(all(test, unix))]
            original_result_ref: self.record_ref.clone(),
            #[cfg(all(test, unix))]
            readback_result_ref: readback.record_ref.clone(),
            #[cfg(all(test, unix))]
            deadline: self
                .deadline
                .zip(readback.deadline)
                .map(|(write, read)| write.min(read)),
        })
    }
}
#[cfg(all(test, unix))]
impl ReferenceWriteReadback {
    pub(super) fn check_deadline(&self) -> Result<()> {
        ensure!(
            self.deadline
                .is_some_and(|deadline| tokio::time::Instant::now() < deadline),
            "核验缺少原单调截止或已经过期"
        );
        Ok(())
    }
    pub(super) fn original(&self) -> &OperationIdentity {
        &self.original
    }
    pub(super) fn readback(&self) -> &OperationIdentity {
        &self.readback
    }
    pub(super) fn original_result_ref(&self) -> Result<&str> {
        self.original_result_ref
            .as_deref()
            .context("原写回执尚未耐久登记")
    }
    pub(super) fn readback_result_ref(&self) -> Result<&str> {
        self.readback_result_ref
            .as_deref()
            .context("独立读取尚未耐久登记")
    }
    pub(crate) fn commit(
        &self,
        ledger: &ConnectionOperationLedger,
        admission: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<ConnectionOperation> {
        ledger.verify_document_readback(self, admission, services)
    }
}
#[cfg(test)]
fn digest_matches(content: &str, sha256: &str) -> bool {
    sha256.len() == 64
        && sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && format!("{:x}", Sha256::digest(content.as_bytes())) == sha256
}
#[cfg(test)]
fn reference(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)),
        "参考文档需要有界非秘密引用"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::identity::{
        RegistrationRegistry, SourceLifecycle, SourceRef, SourceScope,
    };
    use crate::connections::operation_state::OperationAssociation;

    fn target(account: &str) -> ReferenceDocumentTarget {
        let instance = "11111111-1111-4111-8111-111111111111";
        let mut registry = RegistrationRegistry::new(instance).unwrap();
        let source = SourceRef::new(
            SourceKind::Software,
            ADAPTER_ID,
            SourceScope::new(
                instance,
                "reference-instance",
                account,
                Some("project-a".into()),
            )
            .unwrap(),
            Some("document-a".into()),
            SourceLifecycle::known("source-generation-a").unwrap(),
            "source-revision-a",
        )
        .unwrap();
        let connection = registry
            .register(ConnectionKind::Software, source, "同名文档")
            .unwrap();
        registry.set_enabled(&connection, true).unwrap();
        ReferenceDocumentTarget::new(
            registry.binding_for(&connection).unwrap(),
            "remote-instance-a".into(),
        )
        .unwrap()
    }
    fn identity(target: &ReferenceDocumentTarget, write: bool) -> OperationIdentity {
        OperationIdentity::new(OperationAssociation {
            request_id: uuid::Uuid::new_v4().to_string(),
            actor_ref: "actor-a".into(),
            project_id: "project-a".into(),
            session_id: "session-a".into(),
            root_execution_id: "root-a".into(),
            execution_id: "execution-a".into(),
            member_instance_id: None,
            evidence_session_id: "evidence-a".into(),
            binding: target.binding.clone(),
            capability_id: if write {
                WRITE_CAPABILITY
            } else {
                READ_CAPABILITY
            }
            .into(),
            capability_revision: 1,
            authorization_revision: if write { "grant-write" } else { "grant-read" }.into(),
        })
        .unwrap()
    }
    fn envelope(
        target: &ReferenceDocumentTarget,
        identity: &OperationIdentity,
        result: DocumentResult,
    ) -> DocumentEnvelope {
        DocumentEnvelope {
            version: CAPABILITY_CONTRACT_VERSION,
            operation_id: identity.operation_id().into(),
            request_id: identity.association().request_id.clone(),
            remote_instance_id: target.remote_instance_id.clone(),
            account_ref: target.binding.source().scope().account_id().into(),
            document_id: target.document_id.clone(),
            activity_complete: true,
            result,
        }
    }
    fn digest(content: &str) -> String {
        format!("{:x}", Sha256::digest(content.as_bytes()))
    }

    #[test]
    fn 参考能力声明闭合并区分只读与条件写入() {
        let destination = DataDestination::Remote {
            endpoint_ref: "reference-endpoint".into(),
            account_ref: "account-a".into(),
        };
        let target = target("account-a");
        let read = capability(destination.clone(), false, 1).unwrap();
        let write = capability(destination, true, 1).unwrap();
        read.validate_input(&target.read().input()).unwrap();
        let request = target.replace(1, "实际内容".into()).unwrap();
        write.validate_input(&request.input()).unwrap();
        assert!(read.validate_input(&request.input()).is_err());
        assert!(write.validate_input(&target.read().input()).is_err());
        assert!(target.replace(0, "x".into()).is_err());
        assert!(target.replace(u64::MAX, "x".into()).is_err());
        assert!(target
            .replace(1, "x".repeat(MAX_DOCUMENT_BYTES as usize + 1))
            .is_err());
        let mut input = request.input();
        input["url"] = "http://unapproved.invalid".into();
        assert!(write.validate_input(&input).is_err());
        assert_eq!(contract().max_capabilities, 2);
    }

    #[test]
    fn 正文大小摘要回执种类和202均不能冒充完整文档() {
        let target = target("account-a");
        let identity = identity(&target, false);
        let request = target.read();
        for (status, result) in [
            (
                202,
                DocumentResult::Document {
                    revision: 1,
                    content: "document".into(),
                    sha256: digest("document"),
                },
            ),
            (
                200,
                DocumentResult::Document {
                    revision: 0,
                    content: "document".into(),
                    sha256: digest("document"),
                },
            ),
            (
                200,
                DocumentResult::Document {
                    revision: 1,
                    content: "document".into(),
                    sha256: digest("other"),
                },
            ),
            (
                200,
                DocumentResult::Replaced {
                    revision: 1,
                    sha256: digest("document"),
                },
            ),
        ] {
            assert!(request
                .validate_response(&identity, status, envelope(&target, &identity, result))
                .is_err());
        }
        let mut invalid =
            serde_json::to_value(envelope(&target, &identity, DocumentResult::NotFound {}))
                .unwrap();
        invalid["verified"] = true.into();
        assert!(serde_json::from_value::<DocumentEnvelope>(invalid).is_err());
        let mut incomplete = envelope(&target, &identity, DocumentResult::NotFound {});
        incomplete.activity_complete = false;
        assert!(
            request
                .validate_response(&identity, 200, incomplete)
                .is_err(),
            "不能以正文完整冒充协议活动已结束"
        );
    }

    #[test]
    fn 同名跨账户任务或远端实例的旧回执不能认领() {
        let a = target("account-a");
        let b = target("account-b");
        let identity = identity(&a, false);
        let result = || DocumentResult::Document {
            revision: 1,
            content: "document".into(),
            sha256: digest("document"),
        };
        assert!(a
            .read()
            .validate_response(&identity, 200, envelope(&b, &identity, result()))
            .is_err());
        let mut wrong = envelope(&a, &identity, result());
        wrong.operation_id = uuid::Uuid::new_v4().to_string();
        assert!(a.read().validate_response(&identity, 200, wrong).is_err());
        let mut wrong = envelope(&a, &identity, result());
        wrong.remote_instance_id = "other-instance".into();
        assert!(a.read().validate_response(&identity, 200, wrong).is_err());
        let mut wrong = envelope(&a, &identity, result());
        wrong.document_id = "other-document".into();
        assert!(a.read().validate_response(&identity, 200, wrong).is_err());
    }

    #[test]
    fn 条件写入冲突不当成功且必须独立读取精确新版本才能比对() {
        let target = target("account-a");
        let write_id = identity(&target, true);
        let read_id = identity(&target, false);
        let request = target.replace(1, "updated".into()).unwrap();
        let conflict = request
            .validate_response(
                &write_id,
                200,
                envelope(
                    &target,
                    &write_id,
                    DocumentResult::Conflict {
                        current_revision: 4,
                    },
                ),
            )
            .unwrap();
        assert!(matches!(
            &conflict.data,
            DocumentObservation::Conflict {
                current_revision: 4
            }
        ));
        let written = request
            .validate_response(
                &write_id,
                201,
                envelope(
                    &target,
                    &write_id,
                    DocumentResult::Replaced {
                        revision: 2,
                        sha256: digest("updated"),
                    },
                ),
            )
            .unwrap();
        assert!(written.verify_readback(&conflict).is_err());
        for (revision, content) in [(1, "updated"), (2, "wrong"), (3, "updated")] {
            let readback = target
                .read()
                .validate_response(
                    &read_id,
                    200,
                    envelope(
                        &target,
                        &read_id,
                        DocumentResult::Document {
                            revision,
                            content: content.into(),
                            sha256: digest(content),
                        },
                    ),
                )
                .unwrap();
            assert!(written.verify_readback(&readback).is_err());
        }
        let readback = target
            .read()
            .validate_response(
                &read_id,
                200,
                envelope(
                    &target,
                    &read_id,
                    DocumentResult::Document {
                        revision: 2,
                        content: "updated".into(),
                        sha256: digest("updated"),
                    },
                ),
            )
            .unwrap();
        let matched = written.verify_readback(&readback).unwrap();
        assert_eq!(matched.original.operation_id(), write_id.operation_id());
        assert_eq!(matched.readback.operation_id(), read_id.operation_id());
    }
}
