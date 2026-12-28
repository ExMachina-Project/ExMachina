//! 使用会话绑定的调用者决定是否委派，模型参数没有连结体、命令或模型选择权。
use super::*;
use crate::types::{GroupType, LinkMode, ToolScope};

#[cfg(test)]
mod tests;

impl ToolGateway {
    /// 仅显式 spawn 与绑定到该工具的队列派生参与。研究工具内部的只读并行检索
    /// 没有 spawn 权限，必须保留原有检索执行器与证据采集路径。
    pub(super) fn nexus_subagent_executor(
        &self,
        parent_allowlist: &[ToolName],
        agent: &str,
        parent: &str,
    ) -> anyhow::Result<Option<SpawnOutcomeExec>> {
        if !parent_allowlist.contains(&ToolName::Spawn) {
            return Ok(None);
        }
        let session = self.store.get_session(parent)?.context("父会话已不存在")?;
        let Some(def) = self.registry.session_agent(&session.group_id, agent) else {
            // 保持第三方独立 spawn 执行器的调用约定，绝不从全局激活对象猜测 CLI 身份。
            return Ok(None);
        };
        if def.link_mode != LinkMode::Subagent {
            return Ok(None);
        }
        self.validate_context_policy_current()?;
        anyhow::ensure!(
            def.link.as_deref().is_some_and(|id| !id.trim().is_empty()),
            "子代理未绑定 CLI"
        );
        anyhow::ensure!(
            session.group_type != GroupType::Peer && crate::peer::current().is_none(),
            "平级执行不能委派 CLI 子代理"
        );
        anyhow::ensure!(
            self.session_scope_of(parent) == ToolScope::Computer,
            "CLI 子代理需要本机完整工具权限"
        );
        anyhow::ensure!(
            self.invocation_allowlist(agent, parent)
                .is_some_and(|tools| tools.contains(&ToolName::Spawn))
                && Self::runtime_allowlist(&def, None).contains(&ToolName::Spawn),
            "当前调用者没有派生授权"
        );
        let router = self
            .model_router
            .read()
            .upgrade()
            .context("CLI 子代理运行时不可用")?;
        anyhow::ensure!(
            std::ptr::eq(self, router.tools.as_ref()),
            "CLI 子代理运行时已替换"
        );
        let parent = parent.to_owned();
        let group = session.group_id;
        Ok(Some(Arc::new(move |_, child, task, _| {
            let (child, task) = (child.to_owned(), task.to_owned());
            let (router, def, parent, group) =
                (router.clone(), def.clone(), parent.clone(), group.clone());
            Box::pin(async move {
                router.tools.validate_context_policy_current()?;
                let original = router
                    .store
                    .get_session(&parent)?
                    .context("子代理原会话已不存在")?;
                let child_info = router
                    .store
                    .get_session(&child)?
                    .context("子代理证据会话已不存在")?;
                anyhow::ensure!(
                    original.group_id == group
                        && child_info.group_id == group
                        && original.group_type == GroupType::Hierarchical
                        && child_info.group_type == original.group_type
                        && child_info.parent_session.as_deref() == Some(parent.as_str())
                        && router.tools.session_scope_of(&parent) == ToolScope::Computer,
                    "子代理会话归属或工具权限已变化"
                );
                // 后台子任务可能比父轮次更晚结束，执行期间独立保留原组的运行租约。
                let _group_run = router.registry.begin_group_run(
                    &group,
                    original.group_type,
                    original.group_snapshot.as_ref(),
                )?;
                if !group.starts_with("single:") {
                    let live = router.registry.group_meta(&group).context("原组已不存在")?;
                    anyhow::ensure!(
                        live.group_type == original.group_type
                            && original
                                .group_snapshot
                                .as_ref()
                                .is_none_or(|snapshot| { snapshot.created_at == live.created_at }),
                        "原组已经重建或更改类型"
                    );
                }
                let current = router
                    .registry
                    .session_agent(&group, &def.identifier)
                    .context("子代理原调用者已不存在")?;
                anyhow::ensure!(
                    current.link_mode == LinkMode::Subagent
                        && current.link == def.link
                        && Self::runtime_allowlist(&current, None).contains(&ToolName::Spawn),
                    "子代理绑定或授权已变化"
                );
                let context = crate::core::sessions::parse_session_scope(&router.registry, &group)
                    .context("子代理原作用域已不存在")?;
                let caller = crate::model_routing::ModelCaller {
                    agent_id: def.identifier.clone(),
                    session_id: child.clone(),
                };
                let run = Box::pin(router.run_nexus_child(&def, &parent, &child, &task));
                crate::registry::round_scope_decl::ROUND_SCOPE
                    .scope(
                        Some(context),
                        crate::registry::round_scope_decl::ROUND_GROUP_META.scope(
                            child_info.group_snapshot,
                            crate::model_routing::MODEL_CALLER.scope(caller, run),
                        ),
                    )
                    .await
                    .map(crate::runtime::SpawnExecutionOutput::completed)
            })
        })))
    }
}
