//! 仅编写的定向入口接线夹具；计数 provider 不代表真实深度委托质量验收。
use super::*;
use crate::{
    config::ExmConfig,
    model_routing::ModelRouting,
    provider::{LlmProvider, ModelPool, StreamDelta},
    types::{new_id, AgentDefinition, Tier, ToolName},
};
use anyhow::Result;
use parking_lot::Mutex;
use std::path::PathBuf;

struct Capture {
    requests: Mutex<Vec<ChatRequest>>,
}
#[async_trait::async_trait]
impl LlmProvider for Capture {
    fn name(&self) -> &'static str {
        "isolated-direct-super-fixture"
    }
    async fn chat(&self, request: ChatRequest) -> Result<crate::provider::ChatResponse> {
        self.requests.lock().push(request);
        Ok(crate::provider::ChatResponse {
            content: "范围内交付完成。".into(),
            prompt_tokens: 4,
            completion_tokens: 2,
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        request: ChatRequest,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<crate::provider::ChatResponse> {
        let response = self.chat(request).await?;
        let _ = tx.send(StreamDelta::Text(response.content.clone()));
        Ok(response)
    }
}
struct Rig {
    root: PathBuf,
    core: crate::Core,
    orchestrator: Arc<Orchestrator>,
    capture: Arc<Capture>,
}
impl Rig {
    fn new(enabled: bool) -> Self {
        let root = std::env::temp_dir().join(format!("direct-super-fixture-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let mut cfg = ExmConfig::load(&root);
        cfg.use_mock = true;
        cfg.data_dir = root.join("data");
        cfg.agents_dir = root.join("registry");
        cfg.workspace_root = root.join("project");
        cfg.memory_md_path = root.join("project/MEMORY.md");
        cfg.memory_enabled = false;
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        cfg.mcp_servers.clear();
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        cfg.llm_profiles.clear();
        cfg.experiments = Default::default();
        cfg.experiments.super_agent = enabled;
        let core = crate::Core::with_config(cfg.clone()).unwrap();
        let mut routing = ModelRouting::default();
        routing.set_default_model("fixture-direct/fixture-model");
        let group = core
            .registry
            .create_group(None, "direct", "fixture")
            .unwrap();
        core.registry.set_active_group(&group.id).unwrap();
        let unit = core
            .registry
            .upsert_agent(
                &group.id,
                AgentDefinition {
                    identifier: "direct-fixture-unit".into(),
                    name: "隔离定向个体".into(),
                    domain: "fixture".into(),
                    tier: Tier::Unit,
                    description: "定向对话测试".into(),
                    capabilities: vec![],
                    tools: vec![ToolName::Read],
                    when_to_call: String::new(),
                    link: None,
                    link_mode: Default::default(),
                    max_steps: None,
                    dependencies: vec![],
                    composable_with: vec![],
                    input_schema: Default::default(),
                    output_schema: Default::default(),
                    prompt_file: String::new(),
                    model_hint: None,
                    model_routing: Some(routing),
                },
                Some("只按原用户范围交付；不调用工具或新增权限。".into()),
            )
            .unwrap();
        let mut single = unit;
        single.prompt_file.clear();
        core.registry
            .upsert_single(single, Some("UNRELATED-SINGLE-PROMPT".into()))
            .unwrap();
        core.registry
            .single_set_persona("direct-fixture-unit", "UNRELATED-SINGLE-SOUL")
            .unwrap();
        let capture = Arc::new(Capture {
            requests: Mutex::new(Vec::new()),
        });
        let provider: Arc<dyn LlmProvider> = capture.clone();
        let mut pool = ModelPool::new();
        pool.insert("fixture-direct", provider.clone(), "fixture-model");
        pool.set_active("fixture-direct");
        let mut orchestrator = crate::build_orchestrator(
            &cfg,
            &core.store,
            &core.registry,
            &core.events,
            &core.memory,
            &core.knowledge,
            None,
            None,
            None,
        )
        .unwrap();
        orchestrator.model_pool = Arc::new(pool);
        orchestrator.orch_provider = provider.clone();
        orchestrator.unit_runtime = Arc::new(
            crate::runtime::AgentRuntime::new(
                core.registry.clone(),
                provider,
                orchestrator.tools.clone(),
                "fixture-model",
            )
            .with_experiments(cfg.experiments.clone()),
        );
        let orchestrator = Arc::new(orchestrator);
        orchestrator
            .tools
            .set_model_router(Arc::downgrade(&orchestrator));
        Self {
            root,
            core,
            orchestrator,
            capture,
        }
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn 定向个体入口默认零纪律零停机事件_启用后只加纪律和观察三态() {
    for enabled in [false, true] {
        let rig = Rig::new(enabled);
        let session = rig
            .core
            .create_session("isolated direct super fixture")
            .unwrap();
        let _round = crate::round_trace::RoundGuard::begin(&session.id);
        let reason = rig
            .orchestrator
            .unit_direct_round_origin_outcome(
                &session.id,
                "direct-fixture-unit",
                "仅完成原范围，不提交。",
                None,
            )
            .await
            .unwrap();
        assert_eq!(reason, CompletionReason::Completed);
        let requests = rig.capture.requests.lock();
        assert_eq!(requests.len(), 1, "纪律不新增规划/委派或反思调用");
        let system = requests[0]
            .messages
            .iter()
            .filter(|message| message.role == "system")
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!system.contains("UNRELATED-SINGLE"));
        assert!(system.contains("只按原用户范围交付"));
        assert_eq!(
            system
                .matches(crate::autonomy::SUPER_AGENT_DISCIPLINE)
                .count(),
            usize::from(enabled)
        );
        // knowledge-base 规定全部个体共享知识读写，技能发现也恒下发。
        // 两种开关下的显式文件权限均只读，不得增加文件写入、终端或派生工具。
        let mut names = requests[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        names.sort_unstable();
        assert_eq!(
            names,
            ["knowledge_read", "knowledge_write", "read", "skill_read"]
        );
        assert_eq!(
            rig.core.store.usage_total_checked(&session.id).unwrap(),
            (4, 2, 1)
        );
        drop(requests);
        let rows = rig.core.store.list_events(&session.id).unwrap();
        let events: Vec<_> = rows.iter().filter_map(|row| row.get("payload")).collect();
        let halt: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "super.halt")
            .collect();
        assert_eq!(halt.len(), usize::from(enabled));
        let terminal = events
            .iter()
            .find(|event| event["type"] == "unit.finished")
            .unwrap();
        assert_eq!(terminal["payload"]["direct"], true);
        assert_eq!(terminal["payload"]["completionReason"], "completed");
        if enabled {
            assert_eq!(
                terminal["payload"]["haltKind"],
                halt[0]["payload"]["haltKind"]
            );
            assert_eq!(halt[0]["payload"]["observational"], true);
        } else {
            assert!(terminal["payload"]["haltKind"].is_null());
        }
    }
}
