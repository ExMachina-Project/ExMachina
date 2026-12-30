//! 投影完成不等于允许发送；预算锁等待、人工恢复和保护变化后必须核对同一请求凭证。
use super::{digest, ProjectionStore, ProtectionSnapshot};
use crate::{provider::ChatMessage, store::Store};
use anyhow::{ensure, Context, Result};

pub(crate) struct ProjectedRequest {
    pub messages: Vec<ChatMessage>,
    pub session: String,
    pub state_version: String,
    pub protection_version: String,
    pub source_version: String,
}
pub(crate) fn source_version(store: &Store, session: &str) -> Result<String> {
    store.require_active_media_source(session)?;
    let history = store.history_version(session)?;
    let original = store.get_session(session)?.context("请求原会话已删除")?;
    ensure!(
        original.id == session && original.archived_at.is_none(),
        "原请求会话已归档或身份不符；不发送陈旧来源"
    );
    let generation = store.session_source_generation(&original)?;
    let rows = store.context_source_messages(session)?;
    let content_history = store.verified_request_history(&original, &rows)?;
    // 不含updatedAt等展示字段；项目缺失仍是缺失，不从全局补绑。记忆分区变化同样使旧请求失效。
    let version = digest(&(
        (
            &original.id,
            &original.created_at,
            &original.group_id,
            original.group_type,
            &original.group_snapshot,
            &original.workspace,
            &original.collaboration_id,
            &original.memory_partition,
            &original.parent_session,
            original.parent_upto,
            &generation,
        ),
        (
            &original.rolling_summary,
            original.summary_upto,
            &original.summary_cursor,
            &content_history,
        ),
        rows,
    ))?;
    ensure!(
        store.session_source_generation(&original)? == generation
            && store.history_version(session)? == history,
        "请求来源换代；不把恢复相同字段签作原请求"
    );
    Ok(version)
}
pub(crate) fn validate(store: &Store, request: &ProjectedRequest) -> Result<()> {
    ensure!(
        store.get_session(&request.session)?.is_some(),
        "投影原会话已删除"
    );
    let service = ProjectionStore::open(store)?;
    ensure!(
        !service.is_closed(&request.session),
        super::PruneCommitUnconfirmed
    );
    ensure!(
        digest(&service.read(&request.session)?)? == request.state_version
            && digest(&ProtectionSnapshot::read(store, &request.session))?
                == request.protection_version
            && source_version(store, &request.session)? == request.source_version,
        "片段来源、人工恢复或宿主保护已变化；请在新安全检查点重建请求，未发送旧投影"
    );
    Ok(())
}
