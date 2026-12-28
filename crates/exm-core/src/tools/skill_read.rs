//! 只读技能目录/search/read 工具。
//!
//! 该入口与 skill_manage 刻意分离：普通 Agent 可以按需发现和读取适用技能，
//! 但不能借此提交候选、导入、更新或删除长期技能。读取走 readonly loader，
//! 不触发旧目录迁移，也不写使用统计或其他状态。

use super::*;

impl ToolGateway {
    pub(crate) fn tool_skill_read(
        &self,
        agent_id: &str,
        session_id: &str,
        args: &serde_json::Value,
    ) -> ToolResult {
        let op = args
            .get("op")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("list")
            .trim();
        let (skills, diagnostics) = match self.registry.load_skills_readonly_diagnostics() {
            Ok(report) => report,
            Err(error) => return ToolResult::err(format!("技能目录读取失败：{error}")),
        };
        let applicable = skills
            .into_iter()
            .filter(|skill| {
                skill.applies_to(agent_id)
                    && crate::skill_selection::visible_in_session(
                        &self.store,
                        skill,
                        Some(session_id),
                        Some(&self.registry),
                    )
            })
            .collect::<Vec<_>>();
        // 未授权技能的路径/解析详情也不能经诊断字段泄露；管理界面保留完整诊断。
        let diagnostics = if diagnostics.is_empty() {
            Vec::<String>::new()
        } else {
            vec!["部分技能不可用；可由治理入口核验".into()]
        };
        let requirements = RequirementContext::new(self, agent_id, session_id, &applicable);
        match op {
            "list" | "search" => {
                let query = args
                    .get("query")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                if op == "search" && query.is_empty() {
                    return ToolResult::err("op=search 需要非空 query");
                }
                let query_lower = query.to_lowercase();
                let limit = args
                    .get("limit")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(20)
                    .clamp(1, 50) as usize;
                let items = applicable
                    .into_iter()
                    .filter(|skill| {
                        op == "list"
                            || [
                                skill.id.as_str(),
                                skill.name.as_str(),
                                skill.description.as_str(),
                            ]
                            .into_iter()
                            .chain(skill.triggers.iter().map(String::as_str))
                            .any(|field| field.to_lowercase().contains(&query_lower))
                    })
                    .take(limit)
                    .map(|skill| summary(&requirements, skill))
                    .collect::<Vec<_>>();
                ToolResult::ok(
                    serde_json::json!({
                        "op": op,
                        "query": (!query.is_empty()).then_some(query),
                        "count": items.len(),
                        "skills": items,
                        "diagnostics": diagnostics,
                    })
                    .to_string(),
                )
            }
            "read" => {
                let id = args
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                if id.is_empty() {
                    return ToolResult::err("op=read 需要技能 id");
                }
                let Some(skill) = applicable.into_iter().find(|skill| skill.id == id) else {
                    return ToolResult::err(format!("技能不存在或不适用于当前个体: {id}"));
                };
                let checks = requirements.check(&skill);
                ToolResult::ok(
                    serde_json::json!({
                        "id": skill.id,
                        "name": skill.name,
                        "description": skill.description,
                        "triggers": skill.triggers,
                        "agents": skill.agents,
                        "requiredTools": skill.required_tools,
                        "dependencies": skill.dependencies,
                        "dependencyStatus": requirement_status(&checks),
                        "requirements": checks,
                        "source": skill.source,
                        "version": skill.version,
                        "instructions": skill.instructions,
                    })
                    .to_string(),
                )
            }
            other => ToolResult::err(format!("未知 op: {other}（支持 list / search / read）")),
        }
    }
}

fn summary(context: &RequirementContext, skill: crate::types::SkillDef) -> serde_json::Value {
    let checks = context.check(&skill);
    serde_json::json!({
        "id": skill.id,
        "name": skill.name,
        "description": skill.description,
        "triggers": skill.triggers,
        "agents": skill.agents,
        "requiredTools": skill.required_tools,
        "dependencies": skill.dependencies,
        "dependencyStatus": requirement_status(&checks),
        "requirements": checks,
        "source": skill.source,
        "version": skill.version,
    })
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RequirementCheck {
    kind: &'static str,
    name: String,
    status: &'static str,
    reason: String,
}

struct RequirementContext {
    permitted: std::collections::HashSet<String>,
    available: std::collections::HashSet<String>,
    environment: Option<crate::capabilities::TaskCapabilitySnapshot>,
    models: std::collections::HashMap<&'static str, bool>,
}

impl RequirementContext {
    fn new(
        gateway: &ToolGateway,
        agent_id: &str,
        session_id: &str,
        skills: &[crate::types::SkillDef],
    ) -> Self {
        use crate::model_routing::ModelPurpose;
        let def = gateway.registry.get(agent_id);
        let purpose_ready = |purpose, fallback| {
            def.as_ref()
                .map(|def| gateway.agent_purpose_ready(def, purpose, fallback))
                .unwrap_or(fallback)
        };
        let models = std::collections::HashMap::from([
            (
                "model.research",
                purpose_ready(
                    ModelPurpose::Research,
                    gateway.research_llm.read().is_some(),
                ),
            ),
            (
                "model.speech",
                purpose_ready(ModelPurpose::Speech, gateway.speech_ready()),
            ),
            (
                "model.image_gen",
                purpose_ready(ModelPurpose::ImageGen, gateway.image_gen_ready()),
            ),
            ("model.vision", purpose_ready(ModelPurpose::Vision, false)),
            (
                "model.transcribe",
                purpose_ready(ModelPurpose::Transcribe, false),
            ),
        ]);
        let router = gateway.model_router.read().upgrade();
        let experiments = router
            .as_ref()
            .map(|router| router.config_snapshot().experiments)
            .unwrap_or_default();
        let specs = ToolGateway::tool_specs_gated(
            &gateway.effective_builtin_allowlist(agent_id, session_id),
            gateway.search_ready(),
            gateway.browser_ready(),
            gateway.computer_ready(),
            models["model.speech"],
            models["model.image_gen"],
            gateway.chart_ready(),
            gateway.memory_deep(),
        );
        let specs = ToolGateway::tool_specs_experiments(
            specs,
            experiments.dynamic_compaction,
            experiments.sliding_context_window,
            experiments.meta_agent,
            experiments.context_pruning,
        );
        let permitted = gateway.effective_tool_names(agent_id, session_id);
        let mut available = specs
            .into_iter()
            .map(|spec| spec.name)
            .collect::<std::collections::HashSet<_>>();
        available.extend(
            permitted
                .iter()
                .filter(|name| ToolName::parse(name).is_none())
                .cloned(),
        );
        let environment = skills
            .iter()
            .any(|skill| {
                skill
                    .dependencies
                    .iter()
                    .any(|name| name.starts_with("runtime."))
            })
            .then(|| {
                let mut config = router
                    .as_ref()
                    .map(|router| router.config_snapshot())
                    .unwrap_or_else(|| {
                        crate::config::ExmConfig::load_readonly(&gateway.workspace_root)
                    });
                config.security = gateway.security.clone();
                config.sandbox = gateway.sandbox.clone();
                config.browser = gateway.browser_cfg.clone();
                config.computer = gateway.computer_cfg.clone();
                crate::capabilities::inspect_task_environment(
                    &config,
                    &gateway.workspace_for_session(session_id),
                )
            });
        Self {
            permitted,
            available,
            environment,
            models,
        }
    }

    fn check(&self, skill: &crate::types::SkillDef) -> Vec<RequirementCheck> {
        use crate::capabilities::TaskCapabilityStatus;
        let tools = skill.required_tools.iter().map(|name| {
            let (status, reason) = if !self.permitted.contains(name) {
                ("permission_denied", "当前个体、通道或委派未授权该工具")
            } else if !self.available.contains(name) {
                (
                    "missing_dependency",
                    "工具依赖、模型槽位或实验开关未就绪；当前不下发",
                )
            } else {
                ("ready", "当前工具面允许调用；不是任务验收通过的证据")
            };
            RequirementCheck {
                kind: "tool",
                name: name.clone(),
                status,
                reason: reason.into(),
            }
        });
        let dependencies = skill.dependencies.iter().map(|name| {
            let (status, reason) = if let Some(ready) = self.models.get(name.as_str()) {
                if *ready {
                    ("ready", "当前身份的模型用途已装配；尚未执行生成".into())
                } else {
                    ("missing_dependency", "当前身份缺少可用的模型用途；先配置或选择允许的替代流程".into())
                }
            } else if let Some(fact) = self.environment.as_ref().and_then(|env| env.get(name)) {
                let status = match fact.status {
                    TaskCapabilityStatus::Forbidden => "permission_denied",
                    TaskCapabilityStatus::MissingDependency
                    | TaskCapabilityStatus::NotConfigured
                    | TaskCapabilityStatus::Disabled
                    | TaskCapabilityStatus::Failed => "missing_dependency",
                    TaskCapabilityStatus::Ready if fact.callable => "ready",
                    _ => "declared_unverified",
                };
                (status, fact.reason.clone())
            } else {
                ("declared_unverified", "未执行依赖探测；按技能步骤显式验证所选格式/模块，失败须受阻；查询不导入模块、不安装软件".into())
            };
            RequirementCheck {
                kind: "dependency",
                name: name.clone(),
                status,
                reason,
            }
        });
        tools.chain(dependencies).collect()
    }
}

fn requirement_status(checks: &[RequirementCheck]) -> &'static str {
    if checks.is_empty() {
        return "unknown";
    }
    for status in [
        "permission_denied",
        "missing_dependency",
        "declared_unverified",
    ] {
        if checks.iter().any(|check| check.status == status) {
            return status;
        }
    }
    "ready"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SecurityConfig;
    use crate::registry::LocalRegistry;
    use crate::store::Store;
    use crate::types::{SkillDef, ToolName};
    use std::sync::Arc;

    fn gateway() -> (ToolGateway, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("exm-skill-read-{}", crate::types::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let registry = LocalRegistry::new(root.join("entities")).unwrap();
        registry
            .write_skill(&SkillDef {
                id: "web-verify".into(),
                name: "网页核验".into(),
                description: "检查网页表单并核对真实回执".into(),
                triggers: vec!["网页".into(), "核验".into()],
                instructions: "先观察页面，再执行操作，最后读取服务端回执。".into(),
                agents: vec!["coding-agent".into()],
                required_tools: vec!["web_fetch".into()],
                dependencies: vec!["network".into()],
                source: "fixture".into(),
                version: 1,
                ..Default::default()
            })
            .unwrap();
        registry
            .write_skill(&SkillDef {
                id: "browser-verify".into(),
                name: "浏览器核验".into(),
                description: "通过已授权浏览器观察页面".into(),
                triggers: vec!["网页".into()],
                instructions: "先观察，再操作。".into(),
                agents: vec!["coding-agent".into()],
                required_tools: vec!["browser".into()],
                source: "fixture".into(),
                version: 1,
                ..Default::default()
            })
            .unwrap();
        let store = Arc::new(Store::open(root.join("data")).unwrap());
        let (events, _) = tokio::sync::broadcast::channel(16);
        (
            ToolGateway::new(
                root.clone(),
                store,
                Arc::new(registry),
                events,
                SecurityConfig::default(),
            )
            .with_browser(crate::config::BrowserConfig {
                executable: root.join("missing-browser").to_string_lossy().into_owned(),
                ..Default::default()
            }),
            root,
        )
    }

    #[test]
    fn 私域技能在模型目录搜索正文管理导出及自动注入中使用相同边界() {
        let (gateway, root) = gateway();
        let project = root.join("frozen-project");
        std::fs::create_dir_all(&project).unwrap();
        let source = gateway
            .store
            .create_session_in(
                "private learning",
                "private-group",
                Some(project.display().to_string()),
            )
            .unwrap();
        let other = gateway
            .store
            .create_session_in("other project", "private-group", None)
            .unwrap();
        let scoped = SkillDef {
            id: "private-scope-skill".into(),
            name: "私域名称不外泄".into(),
            triggers: vec!["核验".into()],
            instructions: "私域正文不外泄".into(),
            source: "learning".into(),
            visibility: Some(crate::types::SkillVisibility::Scoped(
                crate::skill_selection::freeze_source(&gateway.store, &source).unwrap(),
            )),
            ..Default::default()
        };
        gateway.registry.write_skill_versioned(&scoped).unwrap();
        for session in [&source.id, &other.id] {
            let allowed = session == &source.id;
            for args in [
                serde_json::json!({"op":"list"}),
                serde_json::json!({"op":"search", "query":"私域"}),
                serde_json::json!({"op":"read", "id":scoped.id}),
            ] {
                let result = gateway.tool_skill_read("coding-agent", session, &args);
                let exposed = result.output.contains("私域名称不外泄")
                    || result.output.contains("私域正文不外泄");
                assert_eq!(exposed, allowed, "skill_read {args}");
            }
            for args in [
                serde_json::json!({"op":"list"}),
                serde_json::json!({"op":"export", "id":scoped.id}),
            ] {
                let result = gateway.tool_skill_manage("coding-agent", session, &args);
                assert_eq!(
                    result.output.contains("私域名称不外泄"),
                    allowed,
                    "skill_manage {args}"
                );
            }
            let injected = crate::skill_selection::discover_for_task(
                &gateway.registry,
                &gateway.store,
                session,
                "coding-agent",
                "核验",
            );
            assert_eq!(
                injected.iter().any(|item| item.skill.id == scoped.id),
                allowed
            );
        }
        gateway
            .store
            .set_session_memory_partition(&source.id, Some("changed-private-scope"))
            .unwrap();
        let result = gateway.tool_skill_read(
            "coding-agent",
            &source.id,
            &serde_json::json!({"op":"read", "id":scoped.id}),
        );
        assert!(!result.ok);
        assert!(!result.output.contains("私域正文不外泄"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 坏技能历史在模型目录搜索导出和自动注入中均不可旁路_不泄露坏技能诊断() {
        let (gateway, root) = gateway();
        let first = SkillDef {
            id: "history-hidden".into(),
            name: "PRIVATE-HISTORY-NAME".into(),
            instructions: "PRIVATE-HISTORY-BODY".into(),
            triggers: vec!["核验".into()],
            ..Default::default()
        };
        gateway.registry.write_skill_versioned(&first).unwrap();
        gateway.registry.write_skill_versioned(&first).unwrap();
        let path = root.join("entities/skills/history-hidden/.history/v1.md");
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, "PRIVATE-BROKEN-HISTORY").unwrap();
        for args in [
            serde_json::json!({"op":"list"}),
            serde_json::json!({"op":"search","query":"PRIVATE"}),
            serde_json::json!({"op":"read","id":first.id}),
        ] {
            let result = gateway.tool_skill_read("coding-agent", "skill-read-session", &args);
            assert!(
                !result.output.contains(&first.name)
                    && !result.output.contains(&first.instructions)
            );
            assert!(
                !result.output.contains("PRIVATE-BROKEN-HISTORY")
                    && !result.output.contains("v1.md"),
                "模型诊断不回显隐藏路径或坏历史正文"
            );
        }
        for args in [
            serde_json::json!({"op":"list"}),
            serde_json::json!({"op":"export","id":first.id}),
        ] {
            let result = gateway.tool_skill_manage("coding-agent", "skill-read-session", &args);
            assert!(
                !result.output.contains(&first.name)
                    && !result.output.contains(&first.instructions)
            );
        }
        assert!(crate::skill_selection::discover_for_task(
            &gateway.registry,
            &gateway.store,
            "skill-read-session",
            "coding-agent",
            "核验"
        )
        .iter()
        .all(|injection| injection.skill.id != first.id));
        let list = gateway.tool_skill_read(
            "coding-agent",
            "skill-read-session",
            &serde_json::json!({"op":"list"}),
        );
        assert!(
            list.output.contains("web-verify"),
            "坏技能不能隐藏其他有效技能或阻断普通对话"
        );
        std::fs::write(&path, original).unwrap();
        let restored = gateway.tool_skill_read(
            "coding-agent",
            "skill-read-session",
            &serde_json::json!({"op":"read","id":first.id}),
        );
        assert!(
            restored.ok && restored.output.contains(&first.instructions),
            "明确完整旧链恢复与提交未知关闩不同"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn 只读技能入口支持目录搜索和正文读取且不需要skill_manage() {
        let (gateway, root) = gateway();
        let allow = vec![ToolName::SkillRead, ToolName::WebFetch];
        let list = gateway
            .execute_named(
                "coding-agent",
                "skill-read-session",
                &allow,
                ToolName::SkillRead.key(),
                &serde_json::json!({"op":"list"}),
            )
            .await;
        assert!(list.ok, "目录读取失败：{:?}", list.error);
        let value: serde_json::Value = serde_json::from_str(&list.output).unwrap();
        let web_skill = value["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|skill| skill["id"] == "web-verify")
            .unwrap();
        assert_eq!(web_skill["source"], "fixture");
        assert_eq!(web_skill["requiredTools"][0], "web_fetch");
        assert_eq!(web_skill["dependencyStatus"], "declared_unverified");
        let browser_skill = value["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|skill| skill["id"] == "browser-verify")
            .unwrap();
        assert_eq!(browser_skill["dependencyStatus"], "permission_denied");
        assert!(web_skill.get("instructions").is_none());

        let search = gateway
            .execute_named(
                "coding-agent",
                "skill-read-session",
                &allow,
                ToolName::SkillRead.key(),
                &serde_json::json!({"op":"search", "query":"网页"}),
            )
            .await;
        assert!(search.ok, "技能搜索失败：{:?}", search.error);
        let value: serde_json::Value = serde_json::from_str(&search.output).unwrap();
        assert_eq!(value["count"], 2);

        let read = gateway
            .execute_named(
                "coding-agent",
                "skill-read-session",
                &allow,
                ToolName::SkillRead.key(),
                &serde_json::json!({"op":"read", "id":"web-verify"}),
            )
            .await;
        assert!(read.ok, "技能正文读取失败：{:?}", read.error);
        let value: serde_json::Value = serde_json::from_str(&read.output).unwrap();
        assert!(value["instructions"]
            .as_str()
            .unwrap()
            .contains("服务端回执"));

        let browser_read = gateway
            .execute_named(
                "coding-agent",
                "skill-read-session",
                &[ToolName::SkillRead, ToolName::Browser],
                ToolName::SkillRead.key(),
                &serde_json::json!({"op":"read", "id":"browser-verify"}),
            )
            .await;
        assert!(browser_read.ok);
        let value: serde_json::Value = serde_json::from_str(&browser_read.output).unwrap();
        assert_eq!(value["dependencyStatus"], "missing_dependency");

        let denied_read = gateway
            .execute_named(
                "coding-agent",
                "skill-read-session",
                &[ToolName::SkillRead],
                ToolName::SkillRead.key(),
                &serde_json::json!({"op":"read", "id":"web-verify"}),
            )
            .await;
        assert!(denied_read.ok);
        let value: serde_json::Value = serde_json::from_str(&denied_read.output).unwrap();
        assert_eq!(value["dependencyStatus"], "permission_denied");
        assert!(
            !root.join("entities/skills/.usage.jsonl").exists(),
            "只读查询不得创建使用统计文件"
        );

        let denied = gateway
            .execute_named(
                "other-agent",
                "skill-read-session",
                &allow,
                ToolName::SkillRead.key(),
                &serde_json::json!({"op":"read", "id":"web-verify"}),
            )
            .await;
        assert!(!denied.ok, "不适用个体不得读取技能正文");
        let _ = std::fs::remove_dir_all(root);
    }
}
