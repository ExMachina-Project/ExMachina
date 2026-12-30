//! 仅编写的真实converge入口回归；脚本provider不证明真实模型或生产费用验收。
use super::*;
use crate::{
    config::{ExmConfig, LlmProfile},
    model_routing::ModelRouting,
    provider::{ChatResponse, LlmProvider, ModelPool, StreamDelta},
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Clone, Copy)]
enum Reply {
    Typed,
    TypedStop,
    EmptyTypedStop,
    EmptyKnownStop,
    OrdinaryFailure,
}
struct Script {
    reply: Reply,
    session: String,
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl LlmProvider for Script {
    fn name(&self) -> &'static str {
        "isolated-convergence-receipt"
    }
    async fn chat(&self, _: ChatRequest) -> anyhow::Result<ChatResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if matches!(
            self.reply,
            Reply::TypedStop | Reply::EmptyTypedStop | Reply::EmptyKnownStop
        ) {
            crate::round_trace::request_cancel(&self.session);
        }
        if matches!(self.reply, Reply::OrdinaryFailure) {
            anyhow::bail!("isolated network unavailable");
        }
        if matches!(self.reply, Reply::EmptyKnownStop) {
            return Ok(ChatResponse {
                content: "LATE-SUMMARY-MUST-NOT-PUBLISH".into(),
                prompt_tokens: 5,
                completion_tokens: 3,
                ..Default::default()
            });
        }
        Err(
            anyhow::anyhow!("isolated provider receipt cannot be durably confirmed")
                .context(crate::tools::ModelUsageCommitUnconfirmed),
        )
    }
    async fn stream(
        &self,
        request: ChatRequest,
        _: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        if matches!(self.reply, Reply::EmptyTypedStop | Reply::EmptyKnownStop) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            return Ok(ChatResponse {
                prompt_tokens: 2,
                completion_tokens: 1,
                ..Default::default()
            });
        }
        self.chat(request).await
    }
}
struct Rig {
    root: PathBuf,
    core: crate::Core,
    orchestrator: Arc<Orchestrator>,
    script: Arc<Script>,
    session: String,
}
impl Rig {
    fn new(reply: Reply) -> Self {
        let root = PathBuf::from("/tmp/opencode").join(format!("convergence-receipt-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let mut cfg = ExmConfig::load(&root);
        cfg.use_mock = true;
        cfg.memory_enabled = false;
        cfg.data_dir = root.join("data");
        cfg.agents_dir = root.join("registry");
        cfg.workspace_root = root.join("project");
        cfg.memory_md_path = root.join("project/MEMORY.md");
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        cfg.mcp_servers.clear();
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        cfg.experiments = Default::default();
        cfg.llm_profiles = vec![LlmProfile {
            id: "fixture-summary".into(),
            model: "fixed".into(),
            ..Default::default()
        }];
        cfg.active_profile = "fixture-summary".into();
        let core = crate::Core::with_config(cfg.clone()).unwrap();
        core.registry
            .create_group(
                Some("converge-fixture".into()),
                "Converge fixture",
                "fixture",
            )
            .unwrap();
        let mut primary: AgentDefinition = serde_json::from_value(serde_json::json!({
            "identifier":"fixture-primary","name":"Fixture","description":"isolated receipt fixture","tier":"orchestrator","domain":"fixture"
        })).unwrap();
        let mut routing = ModelRouting::default();
        routing.set_default_model("fixture-summary/fixed");
        primary.model_routing = Some(routing);
        core.registry
            .upsert_agent("converge-fixture", primary, None)
            .unwrap();
        core.registry
            .set_primary("converge-fixture", "fixture-primary")
            .unwrap();
        core.registry.set_active_group("converge-fixture").unwrap();
        core.registry.set_active_single(None).unwrap();
        let session = core
            .create_session("isolated convergence receipt")
            .unwrap()
            .id;
        let script = Arc::new(Script {
            reply,
            session: session.clone(),
            calls: AtomicUsize::new(0),
        });
        let mut pool = ModelPool::new();
        pool.insert("fixture-summary", script.clone(), "fixed");
        pool.set_active("fixture-summary");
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
        orchestrator.orch_provider = script.clone();
        let orchestrator = Arc::new(orchestrator);
        orchestrator
            .tools
            .set_model_router(Arc::downgrade(&orchestrator));
        Self {
            root,
            core,
            orchestrator,
            script,
            session,
        }
    }
    async fn converge(&self) -> anyhow::Result<String> {
        let plan = OrchestratorPlan {
            goal: "Keep original receipts; never publish or deploy".into(),
            route_level: RouteLevel::L2,
            playbook: None,
            boundary: crate::types::DispatchBoundary {
                in_scope: vec![],
                forbidden: vec![],
            },
            acceptance: vec![],
            nodes: vec![],
            final_answer: None,
        };
        let mut graph = TaskGraphModel::new(&self.session);
        graph.add_node(
            NewNode {
                agent_identifier: "fixture-primary".into(),
                title: "bounded fixture".into(),
                objective: "inspect".into(),
                acceptance: vec![],
                priority: Priority::P1,
            },
            Some("T1".into()),
            &[],
        );
        let report: SyncReport = serde_json::from_value(serde_json::json!({
            "sourceAgent":"fixture-primary", "taskNodeId":"T1", "status":"done", "statements":[], "summary":"original bounded result",
            "evidence":[], "artifacts":[], "risks":[], "blockers":[], "confidence":1.0
        })).unwrap();
        self.orchestrator
            .converge(
                &self.session,
                &plan,
                &Reports::from([("T1".into(), report)]),
                &graph,
            )
            .await
    }
    fn fallback_count(&self) -> usize {
        self.core
            .store
            .list_events(&self.session)
            .unwrap()
            .iter()
            .filter(|event| event["payload"]["type"] == "converge.fallback")
            .count()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn completed_node_never_turns_original_usage_unknown_into_a_successful_convergence_fallback()
{
    for reply in [Reply::Typed, Reply::TypedStop, Reply::EmptyTypedStop] {
        let rig = Rig::new(reply);
        let _round = crate::round_trace::RoundGuard::begin(&rig.session);
        let error = rig.converge().await.unwrap_err();
        assert!(
            error.is::<crate::tools::ModelUsageCommitUnconfirmed>(),
            "{error:#}"
        );
        assert_eq!(rig.fallback_count(), 0);
        assert_eq!(
            rig.script.calls.load(Ordering::SeqCst),
            if matches!(reply, Reply::EmptyTypedStop) {
                2
            } else {
                1
            }
        );
        assert_eq!(rig.core.store.usage_recent(&rig.session, 64).len(), usize::from(matches!(reply, Reply::EmptyTypedStop)),
            "Only the original known empty stream is charged; unknown usage is never guessed or replayed");
    }
}

#[tokio::test]
async fn same_poll_known_compatibility_receipt_is_charged_before_cancel_without_publishing_fallback(
) {
    let rig = Rig::new(Reply::EmptyKnownStop);
    let _round = crate::round_trace::RoundGuard::begin(&rig.session);
    let error = rig.converge().await.unwrap_err();
    assert!(!error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
    assert_eq!(rig.script.calls.load(Ordering::SeqCst), 2);
    assert_eq!(rig.fallback_count(), 0);
    assert_eq!(
        rig.core.store.usage_total_checked(&rig.session).unwrap().0,
        7
    );
    assert_eq!(
        rig.core.store.usage_total_checked(&rig.session).unwrap().1,
        4
    );
}

#[tokio::test]
async fn current_ordinary_network_failure_still_delivers_the_existing_completed_node_aggregate() {
    let rig = Rig::new(Reply::OrdinaryFailure);
    let _round = crate::round_trace::RoundGuard::begin(&rig.session);
    let text = rig.converge().await.unwrap();
    assert!(text.contains("original bounded result"));
    assert_eq!(rig.fallback_count(), 1);
    assert_eq!(rig.script.calls.load(Ordering::SeqCst), 1);
}
