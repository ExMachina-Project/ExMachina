//! 智能连结共用本地登记、会话范围和停止信号。直接后台在模型路由之前接管。
use super::*;
use crate::{config::LinkTarget, round_trace::ModelRequestFence};
use anyhow::{ensure, Context, Result};
use serde_json::json;

#[cfg(test)]
mod tests;

impl Orchestrator {
    /// 工作者传来的定义不能代替会话所属的真实本地登记。
    fn nexus_target(
        &self,
        def: &AgentDefinition,
        session: &str,
        scope: ToolScope,
    ) -> Result<(LinkTarget, PathBuf)> {
        self.tools.validate_context_policy_current()?;
        let source = self
            .store
            .get_session(session)?
            .context("连结原会话已不存在")?;
        ensure!(
            source.archived_at.is_none()
                && source.group_type != GroupType::Peer
                && crate::peer::current().is_none()
                && source.group_id == self.registry.active_scope(),
            "智能连结的会话归属或状态已变化"
        );
        if !source.group_id.starts_with("single:") {
            let current = self
                .registry
                .group_meta(&source.group_id)
                .context("智能连结的原组已不存在")?;
            ensure!(
                current.group_type == source.group_type
                    && source
                        .group_snapshot
                        .as_ref()
                        .is_none_or(|old| old.created_at == current.created_at),
                "智能连结的原组已重建或变更类型"
            );
        }
        let registered = self
            .registry
            .session_agent(&source.group_id, &def.identifier)
            .context("智能连结的原调用者不存在")?;
        let id = def
            .link
            .as_deref()
            .filter(|id| !id.is_empty())
            .context("尚未绑定智能连结")?;
        ensure!(
            registered.link == def.link && registered.link_mode == def.link_mode,
            "原智能连结用途已变化"
        );
        let cfg = self.config_snapshot.read();
        let link = cfg
            .nexus
            .links
            .iter()
            .find(|item| item.id == id && item.enabled)
            .context("连结体不存在或已停用，请检查智能连结设置")?
            .clone();
        self.nexus_leases.check(id)?;
        if link.kind != "exmachina" || def.link_mode != LinkMode::Delegate {
            ensure!(
                scope == ToolScope::Computer
                    && self.tools.session_scope_of(session) == ToolScope::Computer,
                "本机 CLI 需要完整工具作用域，受限会话不会启动外部程序"
            );
            ensure!(
                !crate::plan::is_plan_mode(session),
                "计划模式下不能启动外部 CLI"
            );
        }
        if def.link_mode != LinkMode::Delegate {
            crate::nexus::validate_cli_settings(&link)?;
            ensure!(
                !cfg.experiments.context_pruning && !cfg.experiments.instruction_memory,
                "CLI 暂不能验证片段剔除或指令保护的最终请求，已停止发送"
            );
        }
        let workspace = match source.workspace.as_deref() {
            Some(root) => crate::workspace::pinned(root)?,
            None => cfg
                .workspace_root
                .canonicalize()
                .context("默认 CLI 工作目录不可用")?,
        };
        ensure!(
            workspace.is_dir() && crate::workspace::current().is_none_or(|root| root == workspace),
            "CLI 工作目录与原会话不一致"
        );
        Ok((link, workspace))
    }

    fn nexus_identity(&self, def: &AgentDefinition) -> Result<String> {
        let prompt = if self.registry.single_mode() {
            self.registry.load_single_prompt(&def.prompt_file)
        } else {
            self.registry.load_prompt(&def.prompt_file)
        }
        .context("无法读取原智能体提示词")?;
        let persona = if self.registry.single_mode() {
            self.registry.single_persona(&def.identifier).ok()
        } else {
            self.registry.persona(&def.identifier).ok()
        };
        Ok(format!(
            "你是 {}（@{}）。{}\n{}\n{}",
            def.name,
            def.identifier,
            def.description,
            prompt,
            persona.unwrap_or_default()
        ))
    }

    /// spawn 由宿主创建证据会话并收束。子进程只接收该次任务书，不继承父会话私有历史。
    pub(crate) async fn run_nexus_child(
        &self,
        def: &AgentDefinition,
        parent: &str,
        child: &str,
        task: &str,
    ) -> Result<String> {
        ensure!(def.link_mode == LinkMode::Subagent, "未授权 CLI 子代理");
        let (link, root) = self.nexus_target(def, parent, self.tools.session_scope_of(parent))?;
        let evidence = self
            .store
            .get_session(child)?
            .context("子代理证据会话不存在")?;
        ensure!(
            evidence.parent_session.as_deref() == Some(parent)
                && evidence.group_id == self.registry.active_scope()
                && evidence.archived_at.is_none()
                && evidence.group_type != GroupType::Peer,
            "子代理证据会话不属于原会话"
        );
        if let Some(workspace) = evidence.workspace.as_deref() {
            ensure!(
                crate::workspace::pinned(workspace)? == root,
                "子代理工作区与父会话不一致"
            );
        }
        let output = self
            .nexus_leases
            .run(
                &link.id,
                crate::nexus::execute_cli_agent(&link, task, &root, child),
            )
            .await?;
        self.nexus_target(def, parent, self.tools.session_scope_of(parent))?;
        Ok(output)
    }

    pub(super) async fn nexus_node(
        &self,
        def: &AgentDefinition,
        node: &TaskNode,
        plan: &OrchestratorPlan,
        reports: &Reports,
        session: &str,
        scope: ToolScope,
    ) -> Result<(String, String)> {
        let (link, root) = self.nexus_target(def, session, scope)?;
        let objective = if node.objective.is_empty() {
            &node.title
        } else {
            &node.objective
        };
        if def.link_mode == LinkMode::Delegate {
            let mut cfg = self.config_snapshot();
            cfg.workspace_root = root;
            cfg.nexus.links = vec![link.clone()];
            let output = self
                .nexus_leases
                .run(
                    &link.id,
                    crate::nexus::execute_link(&cfg, &link.id, objective, &node.acceptance),
                )
                .await?;
            self.nexus_target(def, session, scope)?;
            return Ok(output);
        }
        ensure!(
            def.link_mode == LinkMode::Backend,
            "子代理只能通过 spawn 执行"
        );
        let upstream: Vec<_> = node
            .depends_on
            .iter()
            .filter_map(|dep| {
                reports
                    .get(dep)
                    .map(|report| json!({"id": dep, "summary":report.summary}))
            })
            .collect();
        let order = json!({"objective":objective, "acceptance":node.acceptance, "boundary":plan.boundary,
            "userGoal":plan.goal, "upstream":upstream});
        let prompt = format!(
            "{}\n\n请完成本次派发任务并直接报告结果。\n{}",
            self.nexus_identity(def)?,
            order
        );
        let output = self
            .nexus_leases
            .run(
                &link.id,
                crate::nexus::execute_cli_agent(&link, &prompt, &root, session),
            )
            .await?;
        self.nexus_target(def, session, scope)?;
        Ok((output.chars().take(400).collect(), output))
    }

    /// 读取已生效的摘要，不启动本地摘要或选型。已落库的消息 ID 决定本次输入边界。
    fn nexus_prompt(
        &self,
        def: &AgentDefinition,
        session: &str,
        input_id: &str,
        directed: bool,
    ) -> Result<String> {
        let mut prompt = self.nexus_identity(def)?;
        if is_im_session(session) {
            prompt.push_str(IM_DISCIPLINE);
        }
        if self.config_snapshot.read().experiments.super_agent {
            prompt.push_str(crate::autonomy::SUPER_AGENT_DISCIPLINE);
        }
        let mut pending = Vec::new();
        loop {
            let admitted = crate::round_trace::take_or_close_steering(session);
            if admitted.is_empty() {
                break;
            }
            pending.extend(admitted);
            ensure!(pending.len() <= 32, "运行中补充过多，已停止发送");
        }
        let mut history = self
            .rolling_history(
                session,
                self.compact_params(None, true),
                directed.then_some(def.identifier.as_str()),
                None,
            )?
            .current();
        let current = history
            .rows
            .iter()
            .position(|row| row.id == input_id && row.role == MessageRole::User)
            .context("本次对话输入已不在原会话有效历史中")?;
        history.rows.truncate(current + 1);
        if let Some(summary) = history.summary {
            prompt.push_str(&format!("\n\n## 更早的对话摘要\n{summary}"));
        }
        let messages =
            history_with_ambient_labeled(&history.rows, |message, text| match message.role {
                MessageRole::Orchestrator => Some(ChatMessage::assistant(if directed {
                    format!("【指挥体】{text}")
                } else {
                    text
                })),
                MessageRole::Unit
                    if directed && message.agent_id.as_deref() == Some(&def.identifier) =>
                {
                    Some(ChatMessage::assistant(text))
                }
                _ => None,
            });
        ensure!(
            messages.last().is_some_and(|m| m.role == "user"),
            "缺少本轮用户输入"
        );
        let mut transcript: Vec<_> = messages
            .iter()
            .map(|m| json!({"role":m.role,"content":m.content}))
            .collect();
        if !pending.is_empty() {
            for input in &pending {
                transcript.push(json!({"role":"user","content":input.text}));
            }
            let ids: Vec<_> = pending.iter().map(|input| &input.id).collect();
            self.emit(
                session,
                "steering.applied",
                json!({"status":"steering_applied","steeringIds":ids,"checkpoint":"nexus"}),
            );
        }
        if let Some(skill) = crate::command_extensions::take_skill_context(session, &def.identifier)
        {
            prompt.push_str(&format!("\n\n## 用户指定的技能\n{skill}"));
        }
        prompt
            .push_str("\n\n以下是会话记录，按时间排列。请直接回应本轮用户请求，仅输出回复正文。\n");
        prompt.push_str(&serde_json::to_string(&transcript)?);
        Ok(prompt)
    }

    pub(super) async fn nexus_direct_round(
        &self,
        def: &AgentDefinition,
        session: &str,
        input_id: &str,
        scope: ToolScope,
        directed: bool,
    ) -> Result<CompletionReason> {
        let fence = ModelRequestFence::capture(session);
        let event = if directed {
            "unit.finished"
        } else {
            "run.finished"
        };
        let mut payload = json!({"agentId":def.identifier,"linkMode":def.link_mode,"linkId":def.link,
            "direct":true,"routeLevel":"direct","nexus":true,"usageSource":"external"});
        let result: Result<CompletionReason> = async {
            let images = crate::image_stash::take(session);
            ensure!(images.is_empty(), "当前 CLI 后台仅接收文本，未调用视觉转述或其他本地模型");
            fence.check()?;
            let (link, root) = self.nexus_target(def, session, scope)?;
            let prompt = self.nexus_prompt(def, session, input_id, directed)?;
            self.emit(session, "run.progress", json!({"stage":"model","agentId":def.identifier,
                "linkId":link.id,"linkMode":"backend","message":format!("正在通过 {} 处理本轮输入。",link.name)}));
            self.nexus_target(def, session, scope)?;
            fence.check()?;
            let output = self.nexus_leases.run(&link.id, crate::nexus::execute_cli_agent(&link, &prompt, &root, session)).await?;
            self.nexus_target(def, session, scope)?;
            fence.check()?;
            let (thinking, tools, steps) = crate::round_trace::drain(session);
            let role = if directed { MessageRole::Unit } else { MessageRole::Orchestrator };
            let message = self.store.add_message_full(session, role, Some(&def.identifier),
                vec![Statement::report(&output)], thinking, tools, steps)?;
            crate::store::completed_exchange::reply(&message, CompletionReason::Completed);
            self.emit(session, if directed { "unit.token" } else { "orchestrator.token" },
                json!({"agentId":def.identifier,"direct":true,"delta":output}));
            payload["statements"] = json!(message.statements);
            payload["haltKind"] = json!(self.emit_super_halt(session, &def.identifier, CompletionReason::Completed, &output));
            if !directed {
                let (artifacts, status) = self.store.outbox_event_snapshot(session);
                payload["artifacts"] = json!(artifacts);
                payload["artifactSourceStatus"] = json!(status);
            }
            Ok(CompletionReason::Completed)
        }.await;
        if let Err(error) = &result {
            payload["error"] = json!(crate::tools::redact_str(&error.to_string()));
        }
        payload["completionReason"] = json!(completion_reason_for_round(session, &result).key());
        self.emit(session, event, payload);
        result
    }
}
