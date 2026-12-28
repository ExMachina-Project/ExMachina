//! 仅编写、延后实跑：测试owner不是生产外发/硬费用授权。
use super::*;
use crate::memory::graph::*;
use crate::provider::{ChatRequest, ChatResponse, ModelPool};
use std::sync::atomic::{AtomicUsize, Ordering};

type UsageReceipt = (String, Option<u64>, Option<u64>);
#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    reservations: AtomicUsize,
    drops: AtomicUsize,
    finished: parking_lot::Mutex<Vec<Option<UsageReceipt>>>,
    sent: tokio::sync::Notify,
}
struct Owner(Arc<Probe>);
struct Lease {
    probe: Arc<Probe>,
    source: String,
    version: u64,
    domain: GraphDomain,
    agent: String,
    session: String,
    model: String,
    deadline: std::time::Instant,
}
impl GraphExtractionEgressOwner for Owner {
    fn reserve(
        &self,
        request: &GraphExtractionEgressRequest,
    ) -> anyhow::Result<Box<dyn GraphExtractionEgressLease>> {
        anyhow::ensure!(
            self.0.reservations.fetch_add(1, Ordering::SeqCst) == 0,
            "测试owner只准一次，不重发未知调用"
        );
        anyhow::ensure!(
            request.max_calls == 1
                && request.max_output_tokens == 2048
                && request.max_input_bytes == GRAPH_EXTRACTION_MAX_INPUT_BYTES
                && request.deadline > std::time::Instant::now(),
            "须精确预留一次有界调用"
        );
        Ok(Box::new(Lease {
            probe: self.0.clone(),
            source: request.source_id.clone(),
            version: request.source_version,
            domain: request.domain.clone(),
            agent: request.agent_id.clone(),
            session: request.session_id.clone(),
            model: request.model_reference.clone(),
            deadline: request.deadline,
        }))
    }
}
impl GraphExtractionEgressLease for Lease {
    fn check_dispatch(&self, source: &SourceDocument, model: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            source.entry.id == self.source
                && source.entry_version() == self.version
                && source.meta.domain == self.domain
                && source.entry.agent_id.as_deref() == Some(self.agent.as_str())
                && source.entry.session_id.as_deref() == Some(self.session.as_str())
                && model == self.model
                && std::time::Instant::now() < self.deadline,
            "不是原材料、主体、会话或模型预留"
        );
        Ok(())
    }
    fn finish(&mut self, usage: Option<&GraphExtractionUsage>) -> anyhow::Result<()> {
        self.probe.finished.lock().push(
            usage.map(|usage| (usage.model.clone(), usage.input_tokens, usage.output_tokens)),
        );
        Ok(())
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.probe.drops.fetch_add(1, Ordering::SeqCst);
    }
}

struct SummaryProvider {
    probe: Arc<Probe>,
    tokens: (u64, u64),
    replace_round: Option<String>,
    hang: bool,
}
#[async_trait::async_trait]
impl LlmProvider for SummaryProvider {
    fn name(&self) -> &'static str {
        "graph-summary-lease-fixture"
    }
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
        self.probe.calls.fetch_add(1, Ordering::SeqCst);
        self.probe.sent.notify_one();
        assert_eq!(request.model, "model");
        assert_eq!(request.max_tokens, Some(2048));
        if self.hang {
            std::future::pending::<()>().await;
        }
        let input: serde_json::Value =
            serde_json::from_str(&request.messages.last().unwrap().content)?;
        if let Some(session) = &self.replace_round {
            crate::round_trace::end(session);
            crate::round_trace::begin(session);
        }
        Ok(ChatResponse { content: serde_json::json!({"sourceId":input["sourceId"],"sourceVersion":input["sourceVersion"],
            "entities":[],"assertions":[]}).to_string(), prompt_tokens: self.tokens.0, completion_tokens: self.tokens.1, ..Default::default() })
    }
    async fn stream(
        &self,
        _: ChatRequest,
        _: tokio::sync::mpsc::UnboundedSender<crate::provider::StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        anyhow::bail!("图Summary不允许隐藏流式或兼容回退")
    }
}

struct Fixture {
    core: crate::Core,
    router: Arc<crate::orchestrator::Orchestrator>,
    session: crate::types::Session,
    root: PathBuf,
    probe: Arc<Probe>,
}
impl Fixture {
    fn new(tokens: (u64, u64), replace_round: bool, hang: bool) -> Self {
        let root =
            std::env::temp_dir().join(format!("exm-summary-lease-{}", crate::types::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = crate::config::ExmConfig::load(&root);
        cfg.workspace_root = root.clone();
        cfg.data_dir = root.join("data");
        cfg.agents_dir = root.join("entities");
        cfg.memory_enabled = true;
        cfg.memory_md_path = root.join("memory.md");
        cfg.use_mock = true;
        cfg.llm_profiles = vec![crate::config::LlmProfile {
            id: "summary".into(),
            name: "Fixture".into(),
            model: "model".into(),
            models: vec![crate::config::ModelEntry {
                model: "model".into(),
                purposes: vec![crate::model_routing::ModelPurpose::Summary],
                ..Default::default()
            }],
            ..Default::default()
        }];
        cfg.active_profile = "summary".into();
        let core = crate::Core::with_config(cfg.clone()).unwrap();
        core.registry
            .create_group(Some("summary-fixture".into()), "Summary fixture", "")
            .unwrap();
        let mut agent: AgentDefinition = serde_json::from_value(
            serde_json::json!({"identifier":"summary-agent","name":"Summary agent",
            "description":"fixture","tier":"orchestrator","domain":"fixture"}),
        )
        .unwrap();
        agent.tools = vec![ToolName::MemoryWrite];
        agent.model_routing = Some(crate::model_routing::ModelRouting {
            default: crate::model_routing::ModelAssignment {
                mode: crate::model_routing::AssignmentMode::Fixed,
                model: "summary/model".into(),
                ..Default::default()
            },
            ..Default::default()
        });
        core.registry
            .upsert_agent("summary-fixture", agent, None)
            .unwrap();
        core.registry
            .set_primary("summary-fixture", "summary-agent")
            .unwrap();
        core.registry.set_active_single(None).unwrap();
        core.registry.set_active_group("summary-fixture").unwrap();
        let session = core
            .create_channel_session("Summary original", "summary-fixture")
            .unwrap();
        let probe = Arc::new(Probe::default());
        let provider = Arc::new(SummaryProvider {
            probe: probe.clone(),
            tokens,
            replace_round: replace_round.then(|| session.id.clone()),
            hang,
        });
        let mut pool = ModelPool::new();
        pool.insert("summary", provider, "model");
        pool.set_models("summary", cfg.llm_profiles[0].models.clone());
        pool.set_active("summary");
        let mut router = crate::build_orchestrator(
            &cfg,
            &core.store,
            &core.registry,
            &core.events,
            &core.memory,
            &core.knowledge,
            None,
            None,
            Some(core.cron.clone()),
        )
        .unwrap();
        router.model_pool = Arc::new(pool);
        let router = Arc::new(router);
        router.bind_model_tools();
        *router.tools.memory_graph_egress.write() = Some(Arc::new(Owner(probe.clone())));
        Self {
            core,
            router,
            session,
            root,
            probe,
        }
    }
    async fn write(&self) -> ToolResult {
        self.router
            .tools
            .execute(
                "summary-agent",
                &self.session.id,
                &[ToolName::MemoryWrite],
                ToolName::MemoryWrite,
                &serde_json::json!({"kind":"fact","title":"原材料","body":"项目A使用数据库B"}),
            )
            .await
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        crate::round_trace::end(&self.session.id);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
struct ReadAll;
impl GraphManagementAuthority for ReadAll {
    fn can_read_domain(&self, _: &GraphDomain) -> anyhow::Result<bool> {
        Ok(true)
    }
}

#[tokio::test]
async fn 图summary完整回执仅在用量耐久后结算_未知与缺失计数保留独立预留() {
    for (tokens, block_ledger, known) in [
        ((7, 3), false, true),
        ((0, 3), false, false),
        ((7, 0), false, false),
        ((7, 3), true, false),
    ] {
        let f = Fixture::new(tokens, false, false);
        if block_ledger {
            std::fs::create_dir_all(
                f.root
                    .join("data/usage")
                    .join(format!("{}.jsonl", f.session.id)),
            )
            .unwrap();
        }
        let result = f.write().await;
        assert!(result.ok, "原材料写入不回滚: {:?}", result.error);
        assert_eq!(f.probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(f.probe.reservations.load(Ordering::SeqCst), 1);
        {
            let finished = f.probe.finished.lock();
            assert_eq!(finished.len(), 1);
            assert_eq!(finished[0].is_some(), known);
            if known {
                assert_eq!(
                    finished[0],
                    Some(("summary/model".into(), Some(7), Some(3)))
                );
            }
            if block_ledger {
                assert!(result.output.contains("用量提交待核验"));
            }
        }
        assert_eq!(f.probe.drops.load(Ordering::SeqCst), 1);
        let counts = f.core.memory.graph_processing_counts(&ReadAll).unwrap();
        assert_eq!(counts.complete, usize::from(known));
        assert_eq!(counts.failed, usize::from(!known));
        let second = f.write().await;
        assert!(second.ok);
        assert_eq!(
            f.probe.calls.load(Ordering::SeqCst),
            1,
            "失败状态/同内容来源不能授权重放"
        );
    }
}

#[tokio::test]
async fn 图summary迟到换轮先保留真实用量_仅费用结算不发布图事实() {
    let f = Fixture::new((7, 3), true, false);
    crate::round_trace::begin(&f.session.id);
    let result = f.write().await;
    assert!(result.ok);
    assert!(
        result.output.contains("响应后任务已停止"),
        "{}",
        result.output
    );
    assert_eq!(
        f.core.store.usage_total_checked(&f.session.id).unwrap(),
        (7, 3, 1)
    );
    assert_eq!(
        *f.probe.finished.lock(),
        vec![Some(("summary/model".into(), Some(7), Some(3)))]
    );
    assert_eq!(
        f.core
            .memory
            .graph_processing_counts(&ReadAll)
            .unwrap()
            .complete,
        0
    );
}

#[tokio::test]
async fn 图summary任务drop不提交虚假已知费用或重新请求() {
    let f = Fixture::new((7, 3), false, true);
    crate::round_trace::begin(&f.session.id);
    {
        let work = f.write();
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => panic!("模型尚未给回执，不能完成: {:?}", result.ok),
            _ = f.probe.sent.notified() => {}
        }
    }
    // 离开作用域已Drop真正的future，而非仅丢Pin引用。
    assert!(f.probe.finished.lock().is_empty());
    assert_eq!(f.probe.drops.load(Ordering::SeqCst), 1);
    assert_eq!(f.probe.calls.load(Ordering::SeqCst), 1);
}
