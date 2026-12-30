use crate::{
    command::{CommandActorKind, CommandEntry},
    command_service::CommandTransportContext,
    store::Store,
    types::{ChatMessage, MessageRole},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
};

/// 只能由认证适配器构造，不是模型参数、显示名或消息origin推导的权限。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Authority {
    pub actor: String,
    pub session: String,
    pub project: String,
    pub entry: CommandEntry,
    /// 仅属于本次宿主接纳；历史记录不能反序列化成新的原文写入凭证。
    #[serde(skip)]
    binding: String,
    #[serde(skip)]
    source_generation: Option<String>,
    #[serde(skip)]
    history: Option<String>,
}
struct Permit {
    authority: Authority,
    input_hash: String,
    claimed: AtomicBool,
}
tokio::task_local! { static INPUT: Permit; }
impl Authority {
    pub(crate) fn from_context(store: &Store, context: &CommandTransportContext) -> Result<Self> {
        let session = context.session.as_deref().context("缺少原会话")?;
        store.require_active_media_source(session)?;
        let original = store.get_session(session)?.context("原会话不存在")?;
        let mut authority = Self::from_session(context, &original)?;
        authority.source_generation = Some(store.session_source_generation(&original)?);
        authority.history = store.history_lineage(session)?;
        Ok(authority)
    }
    pub(crate) fn from_session(
        context: &CommandTransportContext,
        original: &crate::types::Session,
    ) -> Result<Self> {
        ensure!(
            context.authenticated
                && context.actor.kind == CommandActorKind::User
                && matches!(
                    context.entry,
                    CommandEntry::Cli
                        | CommandEntry::Tui
                        | CommandEntry::Http
                        | CommandEntry::WebUi
                        | CommandEntry::Chat
                )
                && context
                    .actor
                    .roles
                    .iter()
                    .any(|role| matches!(role.as_str(), "owner" | "admin"))
                && !context.actor.id.trim().is_empty()
                && context.actor.id.len() <= 256,
            "指令管理需要宿主确认的用户控制权"
        );
        ensure!(
            crate::peer::current().is_none() && crate::model_routing::caller().is_none(),
            "模型或成员不能借用户入口裁决指令"
        );
        let session = context.session.as_deref().context("缺少原会话")?;
        let project = context.project.as_deref().context("缺少冻结项目")?;
        super::service::validate_user_session(original, project, session)?;
        Ok(Self {
            actor: context.actor.id.clone(),
            session: session.into(),
            project: project.into(),
            entry: context.entry,
            binding: Self::binding_version(original)?,
            source_generation: None,
            history: None,
        })
    }
    fn binding_version(session: &crate::types::Session) -> Result<String> {
        crate::context_pruning::digest(&(
            &session.id,
            &session.created_at,
            &session.group_id,
            session.group_type,
            &session.group_snapshot,
            &session.workspace,
            &session.collaboration_id,
            &session.memory_partition,
            &session.parent_session,
            session.parent_upto,
        ))
    }
    /// 在消息/会话元数据锁或SQLite连接锁内复核，不在等锁前认权。
    pub(crate) fn check_current_session(&self, session: &crate::types::Session) -> Result<()> {
        super::service::validate_user_session(session, &self.project, &self.session)?;
        ensure!(
            !self.binding.is_empty() && Self::binding_version(session)? == self.binding,
            "可信输入的原会话身份或私域在接纳前已变化；不改绑或降级为无来源写入"
        );
        Ok(())
    }
    pub(crate) fn require_live_admission(&self) -> Result<()> {
        ensure!(
            !self.binding.is_empty(),
            "历史提出者元数据不是新的原输入接纳凭证"
        );
        Ok(())
    }
    /// 默认FsDb入口在原消息/元数据锁内核验宿主耐久代际；SQL兼容入口不伪称已有该证明。
    pub(crate) fn check_current_source(
        &self,
        store: &Store,
        session: &crate::types::Session,
    ) -> Result<()> {
        self.check_current_session(session)?;
        ensure!(
            self.history == store.history_lineage(&self.session)?
                && self
                    .source_generation
                    .as_ref()
                    .is_some_and(|generation| store
                        .session_source_generation(session)
                        .is_ok_and(|current| &current == generation)),
            "原输入来源已换代或缺宿主证明；A→B→A不续签旧接纳凭证"
        );
        Ok(())
    }
    pub(crate) fn check_source(&self, message: &ChatMessage) -> Result<()> {
        ensure!(
            message.session_id == self.session
                && message.role == MessageRole::User
                && message
                    .agent_id
                    .as_deref()
                    .is_none_or(|origin| !origin.starts_with("auto:")
                        && !origin.starts_with("imctx:")
                        && !origin.starts_with("agent:")
                        && !origin.starts_with("session:")),
            "不是已获准的直接用户任务输入"
        );
        Ok(())
    }
}
/// 认证适配器在普通输入或steering接纳期间显式绑定；作用域不会被tokio::spawn隐式继承。
pub async fn with_input_authority<F: Future>(
    store: &Store,
    context: &CommandTransportContext,
    text: &str,
    future: F,
) -> Result<F::Output> {
    let authority = Authority::from_context(store, context)?;
    Ok(INPUT
        .scope(
            Permit {
                authority,
                input_hash: crate::context_pruning::digest(&text.trim())?,
                claimed: AtomicBool::new(false),
            },
            future,
        )
        .await)
}
pub(crate) fn take(session: &str, text: &str) -> Result<Option<Authority>> {
    if INPUT
        .try_with(|permit| {
            permit.authority.session != session || permit.claimed.load(Ordering::SeqCst)
        })
        .unwrap_or(true)
    {
        return Ok(None);
    }
    let hash = crate::context_pruning::digest(&text.trim())?;
    ensure!(
        INPUT
            .try_with(|permit| permit.input_hash == hash)
            .unwrap_or(false),
        "可信输入正文在接纳前已变化，不能降级为无来源写入"
    );
    Ok(INPUT
        .try_with(|permit| {
            (permit.authority.session == session
                && permit.input_hash == hash
                && !permit.claimed.swap(true, Ordering::SeqCst))
            .then(|| permit.authority.clone())
        })
        .ok()
        .flatten())
}
pub(crate) fn with_sync_authority<T>(
    store: &Store,
    context: &CommandTransportContext,
    text: &str,
    action: impl FnOnce() -> T,
) -> Result<T> {
    with_permit(Authority::from_context(store, context)?, text, action)
}
pub(crate) fn with_permit<T>(
    authority: Authority,
    text: &str,
    action: impl FnOnce() -> T,
) -> Result<T> {
    let permit = Permit {
        authority,
        input_hash: crate::context_pruning::digest(&text.trim())?,
        claimed: AtomicBool::new(false),
    };
    Ok(INPUT.sync_scope(permit, action))
}
