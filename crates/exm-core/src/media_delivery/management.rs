//! Entry adapters supply trusted identity/project context, never a model actor.
use super::*;
use crate::{
    command::{CommandActorKind, CommandEntry},
    command_service::CommandTransportContext,
};
use serde_json::{json, Value};

/// Inspect using host-native components, then encode the service's relative path.
/// Windows separators must not turn a valid original inbox into another root.
fn inbound_relative_path(
    root: &std::path::Path,
    path: &std::path::Path,
    session_id: &str,
) -> Result<String, MediaError> {
    use std::path::Component;
    let components = path
        .strip_prefix(root)
        .ok()
        .and_then(|relative| {
            relative
                .components()
                .map(|part| match part {
                    Component::Normal(value) => value.to_str(),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| {
            MediaError::new(
                "invalid_media",
                "入站材料不在原会话冻结项目的受控inbox；未读取、复制或改绑",
            )
        })?;
    if components.len() != 5
        || components[0] != ".exmachina"
        || components[1] != "inbox"
        || components[3] != session_id
    {
        return Err(MediaError::new(
            "invalid_media",
            "入站材料没有匹配原会话的冻结子目录；不从其他会话或旧无来源缓存补材料",
        ));
    }
    Ok(components.join("/"))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(
    from = "MediaManagementWire",
    tag = "op",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum MediaManagement {
    List,
    Preview {
        path: String,
    },
    Propose {
        request: MediaDeliveryInput,
    },
    Decide {
        id: String,
        revision: u64,
        fingerprint: String,
        decision: MediaDecision,
    },
    Dispatch {
        id: String,
        revision: u64,
    },
    Verify {
        id: String,
    },
}

// Empty struct variants keep fieldless commands strict on untrusted JSON.
#[derive(Deserialize)]
#[serde(
    tag = "op",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum MediaManagementWire {
    List {},
    Preview {
        path: String,
    },
    Propose {
        request: MediaDeliveryInput,
    },
    Decide {
        id: String,
        revision: u64,
        fingerprint: String,
        decision: MediaDecision,
    },
    Dispatch {
        id: String,
        revision: u64,
    },
    Verify {
        id: String,
    },
}

impl From<MediaManagementWire> for MediaManagement {
    fn from(value: MediaManagementWire) -> Self {
        match value {
            MediaManagementWire::List {} => Self::List,
            MediaManagementWire::Preview { path } => Self::Preview { path },
            MediaManagementWire::Propose { request } => Self::Propose { request },
            MediaManagementWire::Decide {
                id,
                revision,
                fingerprint,
                decision,
            } => Self::Decide {
                id,
                revision,
                fingerprint,
                decision,
            },
            MediaManagementWire::Dispatch { id, revision } => Self::Dispatch { id, revision },
            MediaManagementWire::Verify { id } => Self::Verify { id },
        }
    }
}

#[cfg(all(test, unix))]
#[path = "management_tests.rs"]
mod tests;

impl crate::Core {
    pub fn local_media_context(
        &self,
        session: &str,
        entry: CommandEntry,
    ) -> anyhow::Result<CommandTransportContext> {
        self.local_instruction_context(session, entry)
    }

    fn media_session(
        &self,
        context: &CommandTransportContext,
    ) -> Result<crate::types::Session, MediaError> {
        let channel_admin = context.entry == CommandEntry::Chat
            && context.actor.roles.iter().any(|role| role == "admin")
            && context
                .flow
                .as_deref()
                .and_then(|flow| flow.split_once(':'))
                .is_some_and(|(channel, key)| {
                    self.flow_active_session(channel, key).as_deref() == context.session.as_deref()
                });
        if !context.authenticated
            || context.actor.kind != CommandActorKind::User
            || context.actor.id.is_empty()
            || context.actor.id.len() > 256
            || context.actor.id.chars().any(char::is_control)
            || !(context.actor.roles.iter().any(|role| role == "owner") || channel_admin)
        {
            return Err(MediaError::new(
                "forbidden",
                "媒体管理需要已认证的用户owner；模型文字、登录或配对不是外发授权",
            ));
        }
        let id = context
            .session
            .as_deref()
            .ok_or_else(|| MediaError::new("invalid_args", "媒体管理必须明确原会话"))?;
        let session = self
            .store
            .get_session(id)
            .map_err(|_| MediaError::new("internal", "原会话读取失败"))?
            .ok_or_else(|| MediaError::new("not_found", "原会话不存在"))?;
        self.store.require_active_media_source(id).map_err(|_| {
            MediaError::new(
                "not_found",
                "原会话媒体来源不可用；不恢复旧材料读取或外发权",
            )
        })?;
        if session.workspace.is_none() || session.workspace != context.project {
            return Err(MediaError::new("not_found", "原会话不属于请求的冻结项目"));
        }
        if session.archived_at.is_some()
            || session.collaboration_id.is_some()
            || (session.parent_session.is_some() && session.parent_upto.is_none())
        {
            return Err(MediaError::new(
                "forbidden",
                "已归档或成员/协作证据会话不能代替活动原会话读取材料或批准媒体外发",
            ));
        }
        Ok(session)
    }

    fn registered_media(
        &self,
        session: &crate::types::Session,
        path: &str,
    ) -> Result<(MediaArtifact, Vec<u8>), MediaError> {
        let original = crate::skill_selection::freeze_source(&self.store, session)
            .map_err(|_| MediaError::new("not_found", "原媒体来源缺当前耐久证明"))?;
        let sources = self
            .store
            .media_artifact_sources_bound(session)
            .map_err(|_| MediaError::new("internal", "媒体来源日志不可完整读取，不伪造空目录"))?;
        let source = sources
            .iter()
            .rev()
            .find(|row| {
                row["path"].as_str() == Some(path)
                    && row
                        .get("sourceSession")
                        .and_then(Value::as_str)
                        .is_none_or(|owner| owner == session.id)
            })
            .ok_or_else(|| {
                MediaError::new(
                    "not_found",
                    "该路径不是原会话登记的媒体产物；不读取其他会话或任意文件",
                )
            })?;
        let task = source
            .get("executionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let declared = source["kind"].as_str().unwrap_or("file");
        let result = inspect(session, task, path, declared)?;
        if let Some(expected) = source.get("media").filter(|value| !value.is_null()) {
            let expected: MediaArtifact = serde_json::from_value(expected.clone())
                .map_err(|_| MediaError::new("invalid_media", "历史产物登记格式不受支持"))?;
            if expected != result.0 {
                return Err(MediaError::new(
                    "conflict",
                    "媒体字节、格式或来源变化；须在原任务明确重新登记，不沿用旧确认",
                ));
            }
        }
        if !self.media_delivery.source_current(session)
            || crate::skill_selection::freeze_source(&self.store, session)
                .ok()
                .as_ref()
                != Some(&original)
        {
            return Err(MediaError::delivery(None, false));
        }
        Ok(result)
    }

    pub fn media_inventory(&self, context: &CommandTransportContext) -> Result<Value, MediaError> {
        if context.entry == CommandEntry::Chat {
            return Err(MediaError::new(
                "forbidden",
                "通道媒体读取必须绑定可重新核验的当前控制权，不能仅复用入站角色",
            ));
        }
        let session = self.media_session(context)?;
        self.media_inventory_for_session(&session)
    }

    fn media_inventory_for_session(
        &self,
        session: &crate::types::Session,
    ) -> Result<Value, MediaError> {
        let original = crate::skill_selection::freeze_source(&self.store, session)
            .map_err(|_| MediaError::new("not_found", "原媒体来源缺当前耐久证明"))?;
        let sources = self
            .store
            .media_artifact_sources_bound(session)
            .map_err(|_| MediaError::new("internal", "媒体来源日志不可完整读取"))?;
        let mut paths = std::collections::BTreeSet::new();
        let mut artifacts = Vec::new();
        for source in sources.iter().rev() {
            let Some(path) = source["path"].as_str() else {
                continue;
            };
            if !paths.insert(path) {
                continue;
            }
            // Inventory is metadata only: do not decode up to 256 large files
            // or re-read the complete event log for each row on page load.
            match source.get("media").filter(|value| !value.is_null())
                .and_then(|value| serde_json::from_value::<MediaArtifact>(value.clone()).ok()) {
                Some(artifact) if artifact.source_session == session.id && Some(&artifact.project_root) == session.workspace.as_ref() =>
                    artifacts.push(json!({"status":"registered_not_revalidated","artifact":artifact,"observed":false,"played":false,"published":false})),
                _ => artifacts.push(json!({"status":"unverified","path":path,"reason":"legacy_registration_requires_explicit_preview"})),
            }
        }
        let value = json!({"schemaVersion":MEDIA_DELIVERY_VERSION,"status":self.media_delivery.status_bound(session)?,
            "artifacts":artifacts,"deliveries":self.media_delivery.list_bound(session)?,"connectors":self.media_delivery.connector_directory(session)});
        if !self.media_delivery.source_current(session)
            || crate::skill_selection::freeze_source(&self.store, session)
                .ok()
                .as_ref()
                != Some(&original)
        {
            return Err(MediaError::delivery(None, false));
        }
        Ok(value)
    }

    /// Returns verified original-session bytes to the authenticated adapter.
    /// HTTP serves attachment/nosniff; this method never uploads or plays media.
    pub fn media_preview(
        &self,
        context: &CommandTransportContext,
        path: &str,
    ) -> Result<(MediaArtifact, Vec<u8>), MediaError> {
        if context.entry == CommandEntry::Chat {
            return Err(MediaError::new(
                "forbidden",
                "通道媒体读取必须绑定当前控制权检查",
            ));
        }
        let session = self.media_session(context)?;
        self.registered_media(&session, path)
    }

    /// 可信通道只在新入站开始时冻结来源；无项目旧会话不从全局根补绑。
    pub fn inbound_media_root(
        &self,
        session: &crate::types::Session,
    ) -> Result<std::path::PathBuf, MediaError> {
        if session.archived_at.is_some()
            || session.collaboration_id.is_some()
            || (session.parent_session.is_some() && session.parent_upto.is_none())
            || !self.media_delivery.source_current(session)
        {
            return Err(MediaError::new(
                "not_found",
                "入站原会话不存在、已归档、退役或改绑；未选择其他项目",
            ));
        }
        session
            .workspace
            .as_deref()
            .ok_or_else(|| {
                MediaError::new(
                    "invalid_media",
                    "入站原会话没有冻结项目；不能使用全局工作区补绑",
                )
            })
            .and_then(|root| {
                crate::workspace::pinned(root)
                    .map_err(|_| MediaError::new("invalid_media", "入站原项目不可用"))
            })
    }

    /// Validation for trusted inbound adapters before they attach a newly
    /// received file to its user message. Not an HTTP file lookup or a grant to
    /// send material to a provider/platform. Never copies from the global root.
    pub fn prepare_inbound_media(
        &self,
        session_id: &str,
        path: &std::path::Path,
        declared: &str,
    ) -> Result<(MediaArtifact, Vec<u8>), MediaError> {
        let session = self
            .store
            .get_session(session_id)
            .map_err(|_| MediaError::new("internal", "入站原会话不可读取"))?
            .ok_or_else(|| MediaError::new("not_found", "入站原会话不存在；未读取文件"))?;
        self.store
            .require_active_media_source(session_id)
            .map_err(|_| {
                MediaError::new("not_found", "入站原会话媒体来源不可用；不读取或改绑文件")
            })?;
        if session.id != session_id
            || session.collaboration_id.is_some()
            || (session.parent_session.is_some() && session.parent_upto.is_none())
        {
            return Err(MediaError::new(
                "forbidden",
                "成员证据会话不能代收其他原会话的入站材料",
            ));
        }
        let root = self.inbound_media_root(&session)?;
        let relative = inbound_relative_path(&root, path, session_id)?;
        let result = super::inspect_with_source(&session, None, &relative, declared, true)?;
        if !self.media_delivery.source_current(&session) {
            return Err(MediaError::new(
                "not_found",
                "入站读取期间原会话变化；未生成预览或注入引用",
            ));
        }
        Ok(result)
    }

    /// Authenticated legacy HTTP adapter only. The gateway must authenticate
    /// the request first; this read never supplies an execution/egress grant.
    /// A project/session selector alone is not evidence that a file is owned.
    pub fn legacy_session_asset(
        &self,
        session_id: &str,
        path: &str,
    ) -> Result<(MediaArtifact, Vec<u8>), MediaError> {
        if session_id.is_empty()
            || session_id.len() > 128
            || !session_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(MediaError::new("not_found", "原会话引用无效"));
        }
        let session = self
            .store
            .get_session(session_id)
            .map_err(|_| MediaError::new("internal", "原会话读取失败"))?
            .ok_or_else(|| MediaError::new("not_found", "原会话不存在"))?;
        if session.id != session_id
            || session.workspace.is_none()
            || session.collaboration_id.is_some()
            || (session.parent_session.is_some() && session.parent_upto.is_none())
        {
            return Err(MediaError::new(
                "forbidden",
                "旧资产入口不能推断项目或代替私域材料移交",
            ));
        }
        let messages = self
            .store
            .inbound_source_messages(&session.id)
            .map_err(|_| {
                MediaError::new("internal", "原会话附件来源不可完整读取；不回退全局工作区")
            })?;
        if let Some(attachment) = messages
            .iter()
            .rev()
            .filter(|message| message.role == crate::types::MessageRole::User)
            .flat_map(|message| message.attachments.iter())
            .find(|attachment| {
                attachment.path == path
                    && match attachment.source_session.as_deref() {
                        Some(source) => source == session.id,
                        // Old root-session rows remain readable. An old fork's
                        // unlabelled copy is not proof of a new material grant.
                        None => session.parent_session.is_none(),
                    }
            })
        {
            let result = super::inspect_with_source(&session, None, path, &attachment.kind, true)?;
            if !self.media_delivery.source_current(&session) {
                return Err(MediaError::new(
                    "not_found",
                    "原会话材料来源在读取期间变化；不交付字节",
                ));
            }
            return Ok(result);
        }
        // Generated artifacts need the same original source and byte digest
        // checks as explicit media preview. Tool/event URLs are not evidence.
        self.registered_media(&session, path)
    }

    pub async fn manage_media(
        &self,
        context: &CommandTransportContext,
        command: MediaManagement,
    ) -> Result<Value, MediaError> {
        self.manage_media_entered(context, command, tokio::time::Instant::now())
            .await
    }

    /// Trusted entry adapters capture this clock before identity/context reads
    /// and parsing. It is never accepted from a serialized management request.
    pub async fn manage_media_entered(
        &self,
        context: &CommandTransportContext,
        command: MediaManagement,
        entered: tokio::time::Instant,
    ) -> Result<Value, MediaError> {
        if context.entry == CommandEntry::Chat {
            return Err(MediaError::new(
                "forbidden",
                "通道媒体管理必须使用可重新核验的当前控制权，不能将入站管理员角色固化",
            ));
        }
        self.manage_media_guarded_entered(context, command, entered, &|| Ok(()))
            .await
    }

    pub async fn manage_media_guarded_entered(
        &self,
        context: &CommandTransportContext,
        command: MediaManagement,
        entered: tokio::time::Instant,
        check: &(dyn Fn() -> anyhow::Result<()> + Send + Sync),
    ) -> Result<Value, MediaError> {
        // This is the mutation entry, not connector invocation time. Identity,
        // session reads, lock waits and intent/result audits use this same clock.
        let entered = entered.min(tokio::time::Instant::now());
        let deadline = match &command {
            MediaManagement::Dispatch { .. } => Some(entered + std::time::Duration::from_secs(120)),
            MediaManagement::Verify { .. } => Some(entered + std::time::Duration::from_secs(10)),
            _ => None,
        };
        check().map_err(|_| {
            MediaError::new(
                "forbidden",
                "原媒体请求的当前控制权已失效；未读取正文或修改状态",
            )
        })?;
        let session = self.media_session(context)?;
        let original = crate::skill_selection::freeze_source(&self.store, &session)
            .map_err(|_| MediaError::new("not_found", "原媒体请求缺耐久来源证明"))?;
        let current = || -> Result<(), MediaError> {
            check().map_err(|_| {
                MediaError::new("forbidden", "原媒体请求的控制权已撤销；不复用入站角色")
            })?;
            self.media_session(context)?;
            if !self.media_delivery.source_current(&session)
                || crate::skill_selection::freeze_source(&self.store, &session)
                    .ok()
                    .as_ref()
                    != Some(&original)
            {
                return Err(MediaError::new(
                    "not_found",
                    "原媒体请求来源已退役或改绑，不续签新身份",
                ));
            }
            Ok(())
        };
        current()?;
        if let MediaManagement::List = &command {
            let value = self.media_inventory_for_session(&session)?;
            return current()
                .map(|()| value)
                .map_err(|_| MediaError::delivery(None, false));
        }
        if let MediaManagement::Preview { path } = &command {
            let (artifact, _) = self.registered_media(&session, path)?;
            current().map_err(|_| MediaError::delivery(None, false))?;
            return Ok(
                json!({"schemaVersion":MEDIA_DELIVERY_VERSION,"artifact":artifact,"observed":false,"played":false,"published":false}),
            );
        }
        // Until a queue-item/peer-task authority owner is assembled, root-only
        // waivers must not bleed into another task sharing that root budget.
        if !matches!(&command, MediaManagement::Verify { .. })
            && (crate::task_queue::batch_is_active(&session.id)
                || crate::task_queue::batch_is_authorized(&session.id)
                || session.group_type == crate::types::GroupType::Peer)
        {
            return Err(MediaError::new("unsupported", "队列项/peer任务的独立媒体外发owner尚未装配；保留预览，不把共享根当作本任务免确认授权"));
        }
        let command_name = match &command {
            MediaManagement::Propose { .. } => "propose",
            MediaManagement::Decide { .. } => "decide",
            MediaManagement::Dispatch { .. } => "dispatch",
            MediaManagement::Verify { .. } => "verify",
            _ => unreachable!("read-only handled above"),
        };
        let input_fingerprint = digest(
            &serde_json::to_vec(&command)
                .map_err(|_| MediaError::new("invalid_args", "媒体命令无法编码"))?,
        );
        let audit_id = crate::types::new_id();
        let audit = |phase: &str, details: Value| {
            json!({"schemaVersion":MEDIA_DELIVERY_VERSION,"id":audit_id,"phase":phase,
            "sessionId":session.id,"projectRoot":session.workspace,"actorId":context.actor.id,"entry":context.entry,
            "command":command_name,"inputFingerprint":input_fingerprint,"details":details,"at":crate::types::now_iso()})
        };
        // Durable intent precedes any write/observation. Body and credentials
        // never enter audit text; completion cannot be claimed without fsync.
        self.media_delivery
            .audit(&session.id, &audit("intent", json!({})))?;
        current()?;
        let audit_record = |record: &MediaDeliveryRecord| {
            self.media_delivery.audit(&session.id, &audit("result",
            json!({"deliveryId":record.id,"requestId":record.request_id,"revision":record.revision,"fingerprint":record.fingerprint,
                "candidateState":record.state,"publicationPrepared":true,"responseDelivered":false})))
        };
        let notify_record = |record: &MediaDeliveryRecord| -> Result<(), MediaError> {
            // 事件只含元数据；同步写入也纳入原截止、资源lease和最终授权复核。
            self.emit_publication_notice(
                &session.id,
                "media.delivery.changed",
                json!({"id":record.id,"revision":record.revision,
                "publicationPrepared":true,"responseDelivered":false}),
            )
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))
        };
        let publication = matches!(
            &command,
            MediaManagement::Dispatch { .. } | MediaManagement::Verify { .. }
        );
        let outcome: Result<MediaDeliveryRecord, MediaError> = async {
            Ok(match command {
                MediaManagement::Propose { request } => {
                    let (artifact, _) = self.registered_media(&session, &request.path)?;
                    self.media_delivery
                        .propose_checked(&session, artifact, request, &current)?
                }
                MediaManagement::Decide {
                    id,
                    revision,
                    fingerprint,
                    decision,
                } => self.media_delivery.decide_checked(
                    &session,
                    &id,
                    revision,
                    &fingerprint,
                    &context.actor.id,
                    decision,
                    &current,
                )?,
                MediaManagement::Dispatch { id, revision } => {
                    self.media_delivery
                        .dispatch_guarded_audited_until(
                            &session,
                            &id,
                            revision,
                            deadline.expect("dispatch has entry deadline"),
                            &audit_record,
                            &notify_record,
                            &current,
                        )
                        .await?
                }
                MediaManagement::Verify { id } => {
                    self.media_delivery
                        .verify_guarded_audited_until(
                            &session,
                            &id,
                            deadline.expect("verify has entry deadline"),
                            &audit_record,
                            &notify_record,
                            &current,
                        )
                        .await?
                }
                MediaManagement::List | MediaManagement::Preview { .. } => {
                    unreachable!("read-only handled above")
                }
            })
        }
        .await;
        if let Err(error) = &outcome {
            if error.delivery_unconfirmed {
                let _ = self.emit_publication_notice(
                    &session.id,
                    "media.delivery.response_unconfirmed",
                    json!({"requestId":error.request_id,"deliveryUnconfirmed":true,
                        "actionMayHaveCompleted":error.action_may_have_completed,
                        "commitUnconfirmed":error.commit_unconfirmed,
                        "retryAutomatically":false,"replayAllowed":false}),
                );
            }
        }
        let details = match &outcome {
            Ok(record) => {
                json!({"deliveryId":record.id,"requestId":record.request_id,"revision":record.revision,"fingerprint":record.fingerprint,"state":record.state})
            }
            Err(error) => {
                json!({"code":error.code,"requestId":error.request_id,"commitUnconfirmed":error.commit_unconfirmed,"retryAutomatically":false})
            }
        };
        // Publication preparation was audited while the original resource
        // lease and unknown guard were held; only the later ledger CAS makes
        // it Published. A failed error-audit must not lose an existing unknown
        // request id or replace it with a generic storage error.
        if (!publication || outcome.is_err())
            && self
                .media_delivery
                .audit(&session.id, &audit("result", details))
                .is_err()
        {
            return Err(match outcome {
                Err(error) if error.commit_unconfirmed || error.delivery_unconfirmed => error,
                Err(error) => MediaError::unknown(error.request_id.as_deref()),
                Ok(record) => MediaError::unknown(Some(&record.request_id)),
            });
        }
        let result = outcome?;
        if !publication {
            notify_record(&result)?;
        }
        if current().is_err() {
            // 决定/外部回执可能已耐久：交付失权不反转存储状态、不改签commit未知。
            let _ = self.emit_publication_notice(&session.id, "media.delivery.response_unconfirmed", json!({
                "requestId":result.request_id,"deliveryId":result.id,"deliveryUnconfirmed":true,
                "actionMayHaveCompleted":true,"commitUnconfirmed":false,"retryAutomatically":false,"replayAllowed":false}));
            return Err(MediaError::delivery(Some(&result.request_id), true));
        }
        Ok(
            json!({"schemaVersion":MEDIA_DELIVERY_VERSION,"record":result,"userAccepted":false,"retryAutomatically":false}),
        )
    }

    pub async fn media_command(
        &self,
        context: &CommandTransportContext,
        input: &str,
    ) -> anyhow::Result<String> {
        self.media_command_entered(context, input, tokio::time::Instant::now())
            .await
    }

    pub async fn media_command_entered(
        &self,
        context: &CommandTransportContext,
        input: &str,
        entered: tokio::time::Instant,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(
            context.entry != CommandEntry::Chat,
            "通道媒体命令必须绑定当前控制权回调"
        );
        self.media_command_guarded_entered(context, input, entered, &|| Ok(()))
            .await
    }

    pub async fn media_command_guarded_entered(
        &self,
        context: &CommandTransportContext,
        input: &str,
        entered: tokio::time::Instant,
        check: &(dyn Fn() -> anyhow::Result<()> + Send + Sync),
    ) -> anyhow::Result<String> {
        anyhow::ensure!(input.len() <= 16 * 1024, "媒体命令过长");
        let input = input.trim();
        let command = if input.is_empty() || input == "list" {
            MediaManagement::List
        } else if let Some(path) = input.strip_prefix("preview ") {
            MediaManagement::Preview {
                path: path.trim().into(),
            }
        } else if let Some(json) = input.strip_prefix("manage ") {
            serde_json::from_str::<MediaManagement>(json)?
        } else {
            anyhow::bail!("用法：media list | preview <原会话产物路径> | manage <严格JSON>；预览不播放、不外发，确认不代表用户验收")
        };
        match self
            .manage_media_guarded_entered(context, command, entered, check)
            .await
        {
            Ok(value) => Ok(serde_json::to_string_pretty(&value)?),
            Err(error) => Err(anyhow::anyhow!(serde_json::to_string(&error)?)),
        }
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    #[test]
    fn native_inbox_components_keep_original_session_and_service_path() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["shot.png", "报告 1.txt"] {
            let path = directory
                .path()
                .join(".exmachina")
                .join("inbox")
                .join("channel")
                .join("original-session")
                .join(name);
            assert_eq!(
                inbound_relative_path(directory.path(), &path, "original-session").unwrap(),
                format!(".exmachina/inbox/channel/original-session/{name}")
            );
        }
    }

    #[test]
    fn native_inbox_components_reject_other_roots_sessions_and_traversal() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        for path in [
            root.join(".exmachina/inbox/channel/other-session/shot.png"),
            root.join(".exmachina/inbox/channel/original-session/nested/shot.png"),
            root.join(".exmachina/inbox/channel/original-session/../shot.png"),
            root.join(".exmachina/inbox/channel/shot.png"),
            root.join(".exmachina/inbox-other/channel/original-session/shot.png"),
            root.join("other/inbox/channel/original-session/shot.png"),
            root.with_extension("other")
                .join(".exmachina/inbox/channel/original-session/shot.png"),
        ] {
            assert!(
                inbound_relative_path(root, &path, "original-session").is_err(),
                "unexpected inbox path accepted: {}",
                path.display()
            );
        }
    }

    #[test]
    fn fieldless_media_command_rejects_unknown_identity_fields() {
        let list = json!({"op":"list"});
        let decoded: MediaManagement = serde_json::from_value(list.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), list);
        for extra in ["actor", "session", "project", "unexpected"] {
            let mut untrusted = list.clone();
            untrusted[extra] = json!("forged");
            assert!(serde_json::from_value::<MediaManagement>(untrusted).is_err());
        }
        assert!(serde_json::from_value::<MediaManagement>(json!({"op":"unknown"})).is_err());
    }
}
