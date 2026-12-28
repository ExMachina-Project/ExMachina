//! 复用既有 ApprovalRequest 的类型化连接动作；只批准本次精确意图，不代发网络。
//! 随机 challenge 指向账本私有参数 HMAC，不公开原参数/秘密散列，也不接受外部文本批准。

use super::authorization::{ConnectionActorTarget, ConnectionOperationOwner};
use super::operation_state::{OperationAssociation, OperationIdentity};
use crate::types::ApprovalRequest;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ConnectionApprovalAction {
    pub approval_id: String,
    pub challenge_ref: String,
    pub operation_id: String,
    pub operation_revision: u64,
    pub owner: ConnectionOperationOwner,
    pub association: OperationAssociation,
    pub deadline_unix_ms: u64,
}
impl ConnectionApprovalAction {
    pub(crate) fn validate(&self) -> Result<()> {
        for value in [&self.approval_id, &self.challenge_ref, &self.operation_id] {
            let uuid = uuid::Uuid::parse_str(value)?;
            ensure!(
                !uuid.is_nil() && uuid.to_string() == *value,
                "连接审批引用无效"
            );
        }
        OperationIdentity::new(self.association.clone())?;
        self.owner.validate()?;
        ensure!(
            self.operation_revision > 0
                && self.deadline_unix_ms > 0
                && self.owner.matches(&self.association),
            "连接审批归属或期限无效"
        );
        Ok(())
    }
    pub(crate) fn agent_id(&self) -> &str {
        match &self.owner.target {
            ConnectionActorTarget::Single { agent_id }
            | ConnectionActorTarget::GroupMember { agent_id, .. } => agent_id,
        }
    }
    pub(crate) fn label(&self) -> String {
        format!(
            "[connection] {} · {} · {}",
            self.association.capability_id,
            self.association.binding.source().scope().account_id(),
            self.association.binding.connection().connection_id()
        )
    }
    pub(crate) fn from_request(request: &ApprovalRequest) -> Result<Self> {
        let raw = request
            .meta_json
            .as_deref()
            .context("连接审批缺少结构化快照")?;
        ensure!(raw.len() <= 32 * 1024, "连接审批快照过大");
        let metadata: serde_json::Value = serde_json::from_str(raw)?;
        let action: Self = serde_json::from_value(
            metadata
                .get("connectionAction")
                .context("连接审批快照缺失")?
                .clone(),
        )?;
        action.validate()?;
        ensure!(
            request.id == action.approval_id
                && request.session_id == action.owner.session_id
                && request.agent_id == action.agent_id()
                && request.command == action.label(),
            "连接审批卡与原动作不一致"
        );
        Ok(action)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConnectionApprovalDecision {
    Pending,
    Approved,
    Denied,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ConnectionApprovalRecord {
    pub action: ConnectionApprovalAction,
    pub decision: ConnectionApprovalDecision,
    pub consumed: bool,
}

impl crate::Core {
    /// 只由受信操作服务调用：先有权限交集及原意图，再复用既有审批库/事件。
    /// 无原始参数、凭据或可公开破解的参数散列；主审批库失败不取消账本的待审闸门。
    #[cfg(all(test, unix))]
    #[allow(dead_code)] // 生产路径只接入已有审批的裁决。
    pub(crate) fn request_connection_approval(
        &self,
        operation_id: &str,
        expected: super::operation_state::OperationRevision,
        request: &super::authorization::ConnectionGrantAdmission<'_>,
        permissions: &dyn super::authorization::ConnectionPermissionSource,
    ) -> Result<ApprovalRequest> {
        let config = self.config();
        ensure!(
            config.experiments.connection_fabric.enabled,
            "统一连接新操作尚未启用"
        );
        ensure!(
            !crate::plan::is_plan_mode(&request.owner.session_id),
            "计划模式不能批准或发送连接动作"
        );
        let session = self
            .store
            .get_session(&request.owner.session_id)?
            .context("连接审批会话不存在")?;
        ensure!(
            session.archived_at.is_none(),
            "归档会话不能请求连接动作审批"
        );
        let grants = super::authorization::ConnectionGrantStore::open(&config.data_dir)?;
        let ledger = super::operation_ledger::ConnectionOperationLedger::open(&config.data_dir)?;
        grants.with_admission(request, permissions, |admission, _| {
            ensure!(admission.approval() == super::capability::ApprovalRequirement::Required, "此能力不需要效果审批");
            let operation = ledger.get(operation_id)?.context("连接操作不存在")?;
            ensure!(operation.identity().association() == request.association, "不是原连接操作的授权快照");
            let action = ledger.prepare_approval(operation_id, expected, request.owner)?;
            if let Some(existing) = self.store.get_approval(&action.approval_id)? {
                ensure!(ConnectionApprovalAction::from_request(&existing)? == action, "主审批库与连接账本冲突");
                return Ok(existing);
            }
            let approval = ApprovalRequest { id: action.approval_id.clone(), session_id: action.owner.session_id.clone(),
                node_id: None, agent_id: action.agent_id().into(), command: action.label(), status: "pending".into(),
                result: None, created_at: crate::types::now_iso(), decided_at: None, origin_user: None, origin_role: None,
                meta_json: Some(serde_json::to_string(&serde_json::json!({ "connectionAction": action, "projectWorkspace": session.workspace }))?) };
            self.store.add_approval(&approval)?;
            crate::types::broadcast_core_event(&self.events, crate::types::CoreEvent { kind: "approval.required".into(),
                session_id: approval.session_id.clone(), payload: serde_json::json!({ "approvalId": approval.id,
                    "agentId": approval.agent_id, "command": approval.command, "operationId": operation_id }) });
            Ok(approval)
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 损坏连接动作绝不回落普通命令或升级会话白名单() {
        let root = std::env::var_os("EXM_TEST_TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp/opencode"))
            .join(format!("connection-approval-core-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = crate::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.memory_enabled = false;
        let core = crate::Core::with_config(config).unwrap();
        let session = core.create_session("连接审批反例").unwrap();
        let marker = root.join("must-not-execute");
        for (command, metadata) in [
            (format!("[connection] touch {}", marker.display()), None),
            (
                format!("touch {}", marker.display()),
                Some("{\"connectionAction\":null}".to_owned()),
            ),
        ] {
            let request = ApprovalRequest {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: session.id.clone(),
                node_id: None,
                agent_id: "agent-a".into(),
                command,
                status: "pending".into(),
                result: None,
                created_at: crate::types::now_iso(),
                decided_at: None,
                origin_user: None,
                origin_role: None,
                meta_json: metadata,
            };
            core.store.add_approval(&request).unwrap();
            assert!(core
                .approval_decide_scoped(&request.id, crate::types::ApprovalScope::Allowlist)
                .await
                .is_err());
            assert_eq!(
                core.store
                    .get_approval(&request.id)
                    .unwrap()
                    .unwrap()
                    .status,
                "pending"
            );
            assert!(!marker.exists());
            assert!(core
                .session_granted(&session.id, "touch anywhere")
                .is_none());
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}
