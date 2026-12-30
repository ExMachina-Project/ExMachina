use super::{model::*, ProjectionStore, UserControl};
use crate::{store::Store, types::Session};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlRequest {
    pub expected_revision: u64,
    pub command: UserControl,
}
pub(super) struct ViewDelivery {
    source: String,
    state: String,
}
impl ViewDelivery {
    pub(super) fn capture(store: &Store, session: &str, value: &Value) -> Result<Self> {
        let source = super::request::source_version(store, session)?;
        let state = ProjectionStore::open(store)?.read(session)?;
        ensure!(
            value.get("revision").and_then(Value::as_u64) == Some(state.revision),
            super::PruneConflict
        );
        Ok(Self {
            source,
            state: super::digest(&state)?,
        })
    }
    pub(super) fn check(&self, store: &Store, workspace: &str, session: &str) -> Result<()> {
        user_session(store, workspace, session)?;
        ensure!(
            super::request::source_version(store, session)? == self.source
                && super::digest(&ProjectionStore::open(store)?.read(session)?)? == self.state,
            "片段响应准备后来源或治理状态变化；不交付旧正文，不重放原操作"
        );
        Ok(())
    }
}
pub(crate) fn user_session(store: &Store, workspace: &str, session: &str) -> Result<Session> {
    ensure!(
        crate::peer::current().is_none() && crate::model_routing::caller().is_none(),
        "模型不能借用户投影服务裁决"
    );
    store.require_active_media_source(session)?;
    let project = crate::workspace::pinned(workspace)?;
    let original = store.get_session(session)?.context("原会话不存在")?;
    ensure!(
        original.id == session
            && original.archived_at.is_none()
            && original.collaboration_id.is_none()
            && original.workspace.as_deref() == Some(project.to_string_lossy().as_ref())
            && !(original.parent_session.is_some() && original.parent_upto.is_none()),
        "原会话/项目不符、已归档或属于成员私域"
    );
    Ok(original)
}
pub(crate) fn catalog(store: &Store, session: &str, include_wire_bodies: bool) -> Result<Catalog> {
    let source = super::request::source_version(store, session)?;
    let original = store.get_session(session)?.context("原会话不存在")?;
    let rows = store.context_source_messages(session)?;
    let mut catalog = Catalog::history(session, &rows, legacy_summary(&original, &rows))?;
    let service = ProjectionStore::open(store)?;
    if include_wire_bodies {
        catalog
            .fragments
            .extend(service.wire_catalog(session)?.fragments);
    } else {
        catalog
            .fragments
            .extend(
                service
                    .wire_metadata(session)?
                    .into_iter()
                    .map(|info| Fragment {
                        info,
                        messages: Vec::new(),
                    }),
            );
    }
    ensure!(
        super::request::source_version(store, session)? == source,
        "片段目录准备期间原来源变化；不把旧目录绑定新会话"
    );
    Ok(catalog)
}
pub(crate) fn view(
    store: &Store,
    session: &str,
    enabled: bool,
    expand: Option<&str>,
) -> Result<Value> {
    let source = super::request::source_version(store, session)?;
    let service = ProjectionStore::open(store)?;
    let state = service.read(session)?;
    let original = store.get_session(session)?.context("原会话不存在")?;
    let rows = store.context_source_messages(session)?;
    let mut catalog = Catalog::history(session, &rows, legacy_summary(&original, &rows))?;
    let mut wire: Vec<_> = state.wire_sources.values().cloned().collect();
    wire.sort_by_key(|info| info.order);
    catalog
        .fragments
        .extend(wire.into_iter().map(|info| Fragment {
            info,
            messages: Vec::new(),
        }));
    super::ProtectionSnapshot::read(store, session).apply(&mut catalog)?;
    if let Some(id) = expand {
        let fragment = catalog
            .fragments
            .iter()
            .find(|fragment| fragment.info.fragment_id == id)
            .context("片段不在原会话")?;
        let messages = if id.starts_with("w-") {
            service.wire_source(session, id)?
        } else {
            fragment.messages.clone()
        };
        ensure!(
            service.read(session)?.revision == state.revision,
            super::PruneConflict
        );
        ensure!(
            super::request::source_version(store, session)? == source,
            "片段原文准备后来源变化；不交付旧正文"
        );
        return Ok(
            json!({"sessionId":session,"revision":state.revision,"fragment":fragment.info,"messages":messages,"originalAvailable":!id.starts_with("legacy-")}),
        );
    }
    // 缺原文只返回不可恢复的元信息，不将旧状态当作正文仍存在的证明。
    let missing: std::collections::BTreeSet<_> = state
        .wire_sources
        .values()
        .filter(|info| !service.wire_available(session, info))
        .map(|info| info.fragment_id.as_str())
        .collect();
    let fragments = catalog.fragments.iter().map(|fragment| {
        let control = state.fragment(&fragment.info.fragment_id);
        let available = !fragment.info.fragment_id.starts_with("legacy-") && !missing.contains(fragment.info.fragment_id.as_str());
        let effective = enabled && available && !service.is_closed(session) && fragment.info.protection.is_empty() && !control.pinned && !control.restored
            && fragment.info.superseded_by.as_ref().is_some_and(|id| !missing.contains(id.as_str()) && catalog.fragments.iter().any(|replacement| &replacement.info.fragment_id == id
                && (!replacement.info.protection.is_empty() || state.pins.contains(id) || state.restored.contains(id))))
            && control.decision.as_ref().is_some_and(|decision| decision.source_version == fragment.info.source_version && !matches!(decision.action, ProjectionAction::Keep));
        json!({"source":fragment.info,"state":control,"applied":effective,"originalAvailable":available})
    }).collect::<Vec<_>>();
    ensure!(
        service.read(session)?.revision == state.revision,
        super::PruneConflict
    );
    ensure!(
        super::request::source_version(store, session)? == source,
        "片段清单准备后来源变化；不交付旧响应"
    );
    Ok(
        json!({"sessionId":session,"revision":state.revision,"enabled":enabled,"storageUnconfirmed":service.is_closed(session),"fragments":fragments,
        "history":state.history,"attempts":state.attempts}),
    )
}

pub const HELP: &str = "/context prune list | show <fragmentId> | control <JSON>\ncontrol: {\"expectedRevision\":0,\"command\":{\"action\":\"pin|unpin|restore\",\"fragmentId\":\"原片段ID\"}}；撤销批次用 action=undo,batchId。restore/pin保留原文，下一自动建议不能再删；恢复后超窗则明确受阻。GET/list/show不调用模型，提交未知不重发；不覆盖原 /context 文件来源命令。";
