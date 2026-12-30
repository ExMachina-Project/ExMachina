//! 实例管理员的关系管理门面；调用方必须鉴权，不能提供给 Agent 或拿它签发 grant。
//! 只管理展示关系。来源配置、配对、凭据、成员绑定及执行权限仍由原 owner 决定。
use super::identity::{ConnectionRef, ConnectionRelation, RegistrationRegistry, RegistrationState};
use super::relations::ConnectionRelationService;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdminRelationMutation {
    pub connection: ConnectionRef,
    pub action: AdminRelationAction,
    pub relation: ConnectionRelation,
    pub expected_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminRelationAction {
    Upsert,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminRelationReceipt {
    pub relation_id: String,
    pub revision: u64,
    pub removed: bool,
    pub management_only: bool,
    pub execution_authorization: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionManagementError {
    NotFound,
    Conflict,
    Invalid,
    Unavailable,
    /// 事实已提交，但完成审计失败；客户端须重新读取，不应自动重试原写入。
    CommittedAuditUnavailable,
}

fn visible_endpoint(registry: &RegistrationRegistry, reference: &ConnectionRef) -> bool {
    reference.instance_id() == registry.instance_id()
        && registry.get(reference).is_some_and(|registration| {
            registration.state() != RegistrationState::Deleted
                && registration.source().scope().project_id().is_none()
        })
}

impl crate::Core {
    /// 仅允许实例范围的当前完整引用；缺失、旧代际和私域端点均统一为 NotFound。
    /// 注册表锁覆盖读/CAS/写；锁顺序为 registration → relation，不跨 await。
    pub fn admin_mutate_connection_relation(
        &self,
        route_connection_id: &str,
        request: AdminRelationMutation,
    ) -> Result<AdminRelationReceipt, ConnectionManagementError> {
        use ConnectionManagementError as Error;
        self.connection_registrations.with_registry(|registry| {
            let apply = || -> Result<AdminRelationReceipt, Error> {
                if request.connection.connection_id() != route_connection_id
                    || (request.relation.from() != &request.connection && request.relation.to() != &request.connection)
                { return Err(Error::Invalid); }
                if [&request.connection, request.relation.from(), request.relation.to()]
                    .iter().any(|reference| !visible_endpoint(registry, reference))
                { return Err(Error::NotFound); }
                let service = ConnectionRelationService::open(&self.config().data_dir).map_err(|_| Error::Unavailable)?;
                let stored = service.stored_relation(request.relation.id());
                if stored.as_ref().is_some_and(|relation| [relation.from(), relation.to()]
                    .iter().any(|reference| !visible_endpoint(registry, reference)))
                { return Err(Error::NotFound); }
                let current = service.get(registry, request.relation.id()).map_err(|_| Error::Unavailable)?;
                if let Some(current) = &current {
                    // 先检查旧关系两端，不能通过改成可见目标读出或覆盖私域关系。
                    if [current.relation().from(), current.relation().to()]
                        .iter().any(|reference| !visible_endpoint(registry, reference))
                    { return Err(Error::NotFound); }
                    if current.relation().revision() != request.expected_revision { return Err(Error::Conflict); }
                } else if request.action == AdminRelationAction::Remove || request.expected_revision != 0 {
                    return Err(Error::NotFound);
                } else if stored.is_some() {
                    return Err(Error::Conflict);
                }
                match request.action {
                    AdminRelationAction::Upsert => {
                        let next_revision = request.expected_revision.checked_add(1).ok_or(Error::Invalid)?;
                        if request.relation.revision() != next_revision { return Err(Error::Conflict); }
                        if service.current_relations(registry).map_err(|_| Error::Unavailable)?.iter().any(|entry| {
                            let relation = entry.relation();
                            relation.id() != request.relation.id() && relation.kind() == request.relation.kind()
                                && relation.from() == request.relation.from() && relation.to() == request.relation.to()
                        }) { return Err(Error::Conflict); }
                    }
                    AdminRelationAction::Remove => {
                        if current.as_ref().is_none_or(|entry| entry.relation() != &request.relation) {
                            return Err(Error::Conflict);
                        }
                    }
                }
                let audit = |commit: &str, revision: u64| self.store.audit_dispatch("connection-management", &serde_json::json!({
                    "kind": "connection.management", "schemaVersion": 1, "actorKind": "instance_admin",
                    "action": request.action, "commit": commit, "createdAt": crate::types::now_iso(),
                    "connectionRef": request.connection, "relationId": request.relation.id(), "revision": revision,
                }));
                audit("pending", request.expected_revision).map_err(|_| Error::Unavailable)?;
                let revision = match request.action {
                    AdminRelationAction::Upsert => service.upsert(registry, request.relation.clone(), request.expected_revision)
                        .map(|relation| relation.revision()),
                    AdminRelationAction::Remove => service.remove(registry, request.relation.id(), request.expected_revision),
                }.map_err(|_| Error::Unavailable)?;
                audit("committed", revision).map_err(|_| Error::CommittedAuditUnavailable)?;
                Ok(AdminRelationReceipt { relation_id: request.relation.id().to_owned(), revision,
                    removed: request.action == AdminRelationAction::Remove,
                    management_only: true, execution_authorization: "unknown" })
            };
            Ok(apply())
        }).map_err(|_| Error::Unavailable)?
    }
}
