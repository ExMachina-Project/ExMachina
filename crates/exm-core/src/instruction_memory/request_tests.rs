//! 隔离请求夹具，只用脚本 provider。各项执行与验收范围见对应任务记录。
use super::*;
use crate::{
    command::CommandEntry,
    command_service::CommandTransportContext,
    config::{ExmConfig, InstructionMemoryLimits, ModelEntry},
    model_routing::{AssignmentMode, ModelAssignment, ModelPurpose, ModelRouting},
    provider::{
        ChatMessage, ChatRequest, ChatResponse, LlmProvider, ModelChain, ModelPool, StreamDelta,
        ToolCall,
    },
    runtime::AgentRuntime,
    types::{MessageRole, Session, SpeechTag, Statement},
    Core,
};
use anyhow::Result;
use parking_lot::Mutex;
use serde_json::json;
use std::{path::PathBuf, sync::Arc};

#[path = "delegation_request_tests.rs"]
mod delegation_request_tests;
#[path = "group_request_tests.rs"]
mod group_request_tests;
#[path = "loop_request_tests.rs"]
mod loop_request_tests;
#[path = "projection_request_tests.rs"]
mod projection_request_tests;
#[path = "pruning_lifecycle_request_tests.rs"]
mod pruning_lifecycle_request_tests;
#[path = "recovery_loop_request_tests.rs"]
mod recovery_loop_request_tests;

#[derive(Clone, Copy)]
enum Reply {
    Valid,
    Invalid,
    Empty,
    Malformed,
    Delayed,
    MissingUsage,
}
struct Capture {
    requests: Mutex<Vec<ChatRequest>>,
    reply: Reply,
    business_loop: Mutex<Option<Arc<loop_request_tests::BusinessLoop>>>,
}
#[async_trait::async_trait]
impl LlmProvider for Capture {
    fn name(&self) -> &'static str {
        "isolated-instruction-request-fixture"
    }
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        let maintenance = request.model == "summary-model";
        let business_index = {
            let mut requests = self.requests.lock();
            requests.push(request.clone());
            requests
                .iter()
                .filter(|request| request.model == "business-model")
                .count()
        };
        let script = self.business_loop.lock().clone();
        if !maintenance {
            if let Some(script) = script {
                return script.respond(business_index).await;
            }
        }
        if maintenance && matches!(self.reply, Reply::Delayed) {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        let content = if maintenance {
            let payload: serde_json::Value =
                serde_json::from_str(&request.messages.last().unwrap().content)?;
            match self.reply {
                Reply::Valid | Reply::MissingUsage | Reply::Delayed => json!([{"messageId":payload["messageId"],"sourceVersion":payload["sourceVersion"],
                    "start":0,"end":payload["text"].as_str().unwrap().chars().count(),"kind":"prohibition"}]).to_string(),
                Reply::Invalid => "[{\"messageId\":\"invented-source\"}]".into(),
                Reply::Empty => "[]".into(),
                Reply::Malformed => "{broken-json".into(),
            }
        } else {
            "fixture business answer".into()
        };
        let unknown = maintenance && matches!(self.reply, Reply::MissingUsage);
        Ok(ChatResponse {
            content,
            prompt_tokens: if unknown { 0 } else { 4 },
            completion_tokens: if unknown { 0 } else { 2 },
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        request: ChatRequest,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<ChatResponse> {
        let response = self.chat(request).await?;
        let _ = tx.send(StreamDelta::Text(response.content.clone()));
        Ok(response)
    }
}
struct Rig {
    root: PathBuf,
    core: Core,
    session: Session,
    orchestrator: Arc<crate::orchestrator::Orchestrator>,
    capture: Arc<Capture>,
    agent: String,
    chain: ModelChain,
    _round: crate::round_trace::RoundGuard,
}
impl Rig {
    fn new(enabled: bool, reply: Reply, summary_mode: AssignmentMode) -> Self {
        Self::new_with_limits(enabled, reply, summary_mode, None)
    }
    fn new_with_limits(
        enabled: bool,
        reply: Reply,
        summary_mode: AssignmentMode,
        limits: Option<InstructionMemoryLimits>,
    ) -> Self {
        Self::new_with_model_window(enabled, reply, summary_mode, limits, 65_536)
    }
    fn new_with_model_window(
        enabled: bool,
        reply: Reply,
        summary_mode: AssignmentMode,
        limits: Option<InstructionMemoryLimits>,
        business_window: u64,
    ) -> Self {
        let root =
            std::env::temp_dir().join(format!("instruction-wire-{}", crate::types::new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let mut cfg = ExmConfig::load_readonly(&root);
        cfg.use_mock = true;
        cfg.data_dir = root.join("data");
        cfg.workspace_root = root.join("project");
        cfg.agents_dir = root.join("registry");
        cfg.memory_md_path = root.join("project/MEMORY.md");
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        cfg.mcp_servers.clear();
        cfg.memory_enabled = false;
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        cfg.llm_profiles.clear();
        cfg.hooks = Default::default();
        cfg.experiments = Default::default();
        cfg.experiments.instruction_memory = enabled;
        if let Some(limits) = limits {
            limits.validate().unwrap();
            cfg.experiments.instruction_memory_limits = limits;
        }
        cfg.max_session_tokens = 1_000_000;
        cfg.experiments.context_pruning = false;
        let core = Core::with_config(cfg.clone()).unwrap();
        let agent = "instruction-fixture".to_string();
        let definition = serde_json::from_value(json!({
            "name":"隔离请求夹具", "identifier":agent, "description":"本地请求捕获", "domain":"test", "tier":"unit"
        })).unwrap();
        core.registry
            .upsert_single(definition, Some("本地请求捕获".into()))
            .unwrap();
        core.registry.set_active_single(Some(&agent)).unwrap();
        let mut routing = ModelRouting::default();
        routing.set_default_model("fixture-business/business-model");
        routing.purposes.insert(
            ModelPurpose::Summary,
            ModelAssignment {
                mode: summary_mode,
                model: if summary_mode == AssignmentMode::Fixed {
                    "fixture-summary/summary-model".into()
                } else {
                    String::new()
                },
                candidates: if summary_mode == AssignmentMode::Auto {
                    vec!["fixture-summary/summary-model".into()]
                } else {
                    Vec::new()
                },
            },
        );
        core.registry
            .set_agent_model_routing(None, &agent, routing)
            .unwrap();
        let capture = Arc::new(Capture {
            requests: Mutex::new(Vec::new()),
            reply,
            business_loop: Mutex::new(None),
        });
        let provider: Arc<dyn LlmProvider> = capture.clone();
        let mut pool = ModelPool::new();
        for (profile, model) in [
            ("fixture-summary", "summary-model"),
            ("fixture-business", "business-model"),
        ] {
            pool.insert(profile, provider.clone(), model);
            pool.set_models(
                profile,
                vec![ModelEntry {
                    model: model.into(),
                    context_window: if model == "business-model" {
                        business_window
                    } else {
                        65_536
                    },
                    ..Default::default()
                }],
            );
        }
        pool.set_active("fixture-business");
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
            AgentRuntime::new(
                core.registry.clone(),
                provider.clone(),
                orchestrator.tools.clone(),
                "business-model",
            )
            .with_experiments(cfg.experiments.clone()),
        );
        let orchestrator = Arc::new(orchestrator);
        orchestrator
            .tools
            .set_model_router(Arc::downgrade(&orchestrator));
        let project = cfg
            .workspace_root
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let session = core
            .create_session_for_target_in(
                "instruction final request fixture",
                &format!("single:{agent}"),
                Some(project),
            )
            .unwrap();
        let round = crate::round_trace::RoundGuard::begin(&session.id);
        let chain = ModelChain {
            candidates: vec![("fixture-business".into(), provider, "business-model".into())],
            failover: orchestrator.failover.clone(),
        };
        Self {
            root,
            core,
            session,
            orchestrator,
            capture,
            agent,
            chain,
            _round: round,
        }
    }
    fn context(&self) -> CommandTransportContext {
        self.core
            .local_instruction_context(&self.session.id, CommandEntry::Cli)
            .unwrap()
    }
    fn input(&self, text: &str) {
        // Match the production entry's default-off path without constructing
        // an enabled experiment's durable source permit.
        if !self.core.config().experiments.instruction_memory {
            self.core
                .store
                .add_message(
                    &self.session.id,
                    MessageRole::User,
                    None,
                    vec![Statement::new(SpeechTag::要求, text)],
                )
                .unwrap();
            return;
        }
        authority::with_sync_authority(&self.core.store, &self.context(), text, || {
            self.core.store.add_message(
                &self.session.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, text)],
            )
        })
        .unwrap()
        .unwrap();
    }
    fn events(&self) -> Vec<crate::types::CoreEvent> {
        self.core
            .store
            .list_events(&self.session.id)
            .unwrap()
            .into_iter()
            .map(|envelope| serde_json::from_value(envelope["payload"].clone()).unwrap())
            .collect()
    }
    async fn send(&self, messages: &[ChatMessage]) -> Result<()> {
        self.orchestrator
            .unit_runtime
            .call_llm(
                &self.session.id,
                messages,
                &Some(self.agent.clone()),
                &self.chain,
                &[],
                None,
                &mut |_| {},
            )
            .await?;
        Ok(())
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        if !self.root.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

#[tokio::test]
async fn final_wire_preserves_constraints_once_after_tool_history_steering_and_store_reopen() {
    let rig = Rig::new(true, Reply::Valid, AssignmentMode::Fixed);
    rig.input("Never deploy or publish without user approval.");
    let mut history = vec![
        ChatMessage::system("Independent host security policy."),
        ChatMessage::assistant("Old history summary."),
        ChatMessage::user("Continue the bounded task."),
    ];
    rig.send(&history).await.unwrap();
    for index in 0..3 {
        let call = format!("read-{index}");
        let mut assistant = ChatMessage::assistant("Observed through a read-only tool.");
        assistant.tool_calls = vec![ToolCall {
            id: call.clone(),
            name: "read".into(),
            arguments: json!({"path":"fixture.txt"}),
        }];
        history.push(assistant);
        history.push(ChatMessage::tool_result(
            &call,
            "bounded read-only observation".to_string(),
        ));
        rig.send(&history).await.unwrap();
    }
    let admitted = rig
        .core
        .admit_user_steering(&rig.context(), "Do not alter database schema.", None)
        .unwrap();
    assert_eq!(admitted, crate::SteeringAdmission::Running);
    rig.send(&history).await.unwrap();
    let reopened = crate::store::Store::open(rig.core.store.root()).unwrap();
    let state = service::snapshot(&reopened, &rig.session.id).unwrap().0;
    assert_eq!(state.entries.len(), 2);
    let requests = rig.capture.requests.lock();
    let business: Vec<_> = requests
        .iter()
        .filter(|request| request.model == "business-model")
        .collect();
    assert_eq!(business.len(), 5);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.model == "summary-model")
            .count(),
        2
    );
    for request in &business {
        assert_eq!(request.max_tokens, Some(2048));
        let blocks: Vec<_> = request
            .messages
            .iter()
            .filter(|message| message.content.starts_with("〔会话临时指令｜"))
            .collect();
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0]
            .content
            .contains("Never deploy or publish without user approval."));
    }
    assert!(business
        .last()
        .unwrap()
        .messages
        .iter()
        .any(|message| message.content.contains("Do not alter database schema.")));
    assert!(!history
        .iter()
        .any(|message| message.content.starts_with("〔会话临时指令｜")));
    let usage = rig.core.store.usage_recent(&rig.session.id, 0);
    assert_eq!(
        usage
            .iter()
            .filter(|entry| entry["kind"] == "instruction_memory")
            .count(),
        2
    );
    assert_eq!(
        rig.core.store.usage_total_checked(&rig.session.id).unwrap(),
        (28, 14, 7),
        "两次维护和五次业务回执各结算一次"
    );
}

#[tokio::test]
async fn invalid_or_unknown_maintenance_keeps_raw_input_and_never_reextracts_it() {
    for reply in [
        Reply::Invalid,
        Reply::Empty,
        Reply::Malformed,
        Reply::MissingUsage,
    ] {
        let rig = Rig::new(true, reply, AssignmentMode::Fixed);
        rig.input("Never change production configuration.");
        for _ in 0..3 {
            rig.send(&[ChatMessage::user("Continue.")]).await.unwrap();
        }
        let state = service::snapshot(&rig.core.store, &rig.session.id)
            .unwrap()
            .0;
        assert!(state.entries.is_empty());
        assert!(state
            .inputs
            .values()
            .all(|input| !input.processed && input.attempt.is_some()));
        let requests = rig.capture.requests.lock();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.model == "summary-model")
                .count(),
            1
        );
        for request in requests
            .iter()
            .filter(|request| request.model == "business-model")
        {
            assert!(request.messages.iter().any(|message| message
                .content
                .contains("pending_extraction")
                && message
                    .content
                    .contains("Never change production configuration.")));
        }
    }
}

#[tokio::test]
async fn disabled_is_zero_maintenance_and_does_not_create_instruction_state() {
    let disabled = Rig::new(false, Reply::Valid, AssignmentMode::Fixed);
    disabled.input("Never deploy.");
    let messages = [
        ChatMessage::system("Host policy remains intact."),
        ChatMessage::user("Continue."),
    ];
    for _ in 0..3 {
        disabled.send(&messages).await.unwrap();
    }
    let requests = disabled.capture.requests.lock();
    assert_eq!(requests.len(), 3);
    let expected = serde_json::to_value(&messages).unwrap();
    for request in requests.iter() {
        assert_eq!(request.model, "business-model");
        assert_eq!(serde_json::to_value(&request.messages).unwrap(), expected);
    }
    assert_eq!(
        disabled
            .core
            .store
            .usage_total_checked(&disabled.session.id)
            .unwrap(),
        (12, 6, 3)
    );
    for collection in [
        "instruction_memory_policy",
        "instruction_memories",
        "instruction_admissions",
        "instruction_attempts",
        "instruction_checkpoints",
        "context_governance_roots",
    ] {
        assert!(!PathBuf::from(disabled.core.store.root())
            .join(collection)
            .exists());
    }
    assert!(!disabled
        .core
        .store
        .list_events(&disabled.session.id)
        .unwrap()
        .iter()
        .any(|event| event.to_string().contains("instructions.")));
}

#[tokio::test]
async fn maintenance_timeout_keeps_raw_constraint_and_does_not_repeat_the_attempt() {
    let rig = Rig::new_with_limits(
        true,
        Reply::Delayed,
        AssignmentMode::Fixed,
        Some(InstructionMemoryLimits {
            timeout_ms: 500,
            ..Default::default()
        }),
    );
    let constraint = "Never publish without the user's explicit approval.";
    rig.input(constraint);
    for _ in 0..3 {
        rig.send(&[ChatMessage::user("Continue the bounded task.")])
            .await
            .unwrap();
    }
    let state = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert!(state.entries.is_empty());
    assert_eq!(state.inputs.len(), 1);
    assert!(state
        .inputs
        .values()
        .all(|input| !input.processed && input.attempt.is_some()));
    let requests = rig.capture.requests.lock();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.model == "summary-model")
            .count(),
        1
    );
    let business: Vec<_> = requests
        .iter()
        .filter(|request| request.model == "business-model")
        .collect();
    assert_eq!(business.len(), 3);
    for request in business {
        assert!(request
            .messages
            .iter()
            .any(|message| message.content.contains("pending_extraction")
                && message.content.contains(constraint)));
    }
    assert!(
        !rig.core
            .store
            .usage_recent(&rig.session.id, 0)
            .iter()
            .any(|entry| entry["kind"] == "instruction_memory"),
        "未返回的维护请求不能伪造完成用量"
    );
}

#[tokio::test]
async fn maintenance_input_limit_preserves_the_entire_pending_requirement_without_model_work() {
    let rig = Rig::new_with_limits(
        true,
        Reply::Valid,
        AssignmentMode::Fixed,
        Some(InstructionMemoryLimits {
            max_input_chars: 256,
            ..Default::default()
        }),
    );
    let constraint = "Never publish without explicit approval. ".repeat(16);
    rig.input(&constraint);
    for _ in 0..2 {
        rig.send(&[ChatMessage::user("Continue.")]).await.unwrap();
    }
    let state = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert_eq!(state.inputs.len(), 1);
    assert!(state
        .inputs
        .values()
        .all(|input| input.text == constraint && !input.processed && input.attempt.is_none()));
    assert!(state.entries.is_empty());
    let requests = rig.capture.requests.lock();
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        assert_eq!(request.model, "business-model");
        assert!(request
            .messages
            .iter()
            .any(|message| message.content.contains("pending_extraction")
                && message.content.contains(&constraint)));
    }
}

#[tokio::test]
async fn maintenance_call_and_output_limits_keep_later_input_pending_in_the_original_budget() {
    let rig = Rig::new_with_limits(
        true,
        Reply::Valid,
        AssignmentMode::Fixed,
        Some(InstructionMemoryLimits {
            max_calls: 1,
            max_output_tokens: 64,
            ..Default::default()
        }),
    );
    rig.input("Never publish without explicit approval.");
    let later = "Do not remove the original backup.";
    rig.input(later);
    for _ in 0..3 {
        rig.send(&[ChatMessage::user("Continue.")]).await.unwrap();
    }
    let state = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert_eq!(state.entries.len(), 1);
    assert!(state
        .inputs
        .values()
        .any(|input| input.text == later && !input.processed && input.attempt.is_none()));
    let requests = rig.capture.requests.lock();
    let maintenance: Vec<_> = requests
        .iter()
        .filter(|request| request.model == "summary-model")
        .collect();
    assert_eq!(maintenance.len(), 1);
    assert_eq!(maintenance[0].max_tokens, Some(64));
    for request in requests
        .iter()
        .filter(|request| request.model == "business-model")
    {
        assert!(request
            .messages
            .iter()
            .any(|message| message.content.contains("pending_extraction")
                && message.content.contains(later)));
    }
    assert_eq!(
        rig.core
            .store
            .usage_recent(&rig.session.id, 0)
            .iter()
            .filter(|entry| entry["kind"] == "instruction_memory")
            .count(),
        1
    );
}

#[tokio::test]
async fn auto_summary_never_selects_an_unfixed_provider() {
    let automatic = Rig::new(true, Reply::Valid, AssignmentMode::Auto);
    automatic.input("Never deploy.");
    automatic
        .send(&[ChatMessage::user("Continue.")])
        .await
        .unwrap();
    let requests = automatic.capture.requests.lock();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "business-model");
    assert!(requests[0]
        .messages
        .iter()
        .any(|message| message.content.contains("pending_extraction")));
}

#[tokio::test]
async fn extraction_entry_and_text_limits_preserve_the_previous_set_and_pending_input() {
    for mode in 0..3 {
        let mut limits = InstructionMemoryLimits::default();
        match mode {
            0 => limits.max_entries = 1,
            1 => limits.max_entry_chars = 40,
            _ => {
                limits.max_entry_chars = 64;
                limits.max_total_chars = 64;
            }
        }
        let rig = Rig::new_with_limits(true, Reply::Valid, AssignmentMode::Fixed, Some(limits));
        let original = "Never publish without approval.";
        let later = "Acceptance requires all 4 checks to pass before completion.";
        rig.input(original);
        rig.send(&[ChatMessage::user("Continue.")]).await.unwrap();
        rig.input(later);
        for _ in 0..2 {
            rig.send(&[ChatMessage::user("Continue.")]).await.unwrap();
        }
        let state = service::snapshot(&rig.core.store, &rig.session.id)
            .unwrap()
            .0;
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries.values().next().unwrap().text, original);
        let pending = state
            .inputs
            .values()
            .find(|input| input.text == later)
            .unwrap();
        assert!(!pending.processed && pending.attempt.is_some());
        let requests = rig.capture.requests.lock();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.model == "summary-model")
                .count(),
            2
        );
        let wire = requests
            .iter()
            .rev()
            .find(|request| request.model == "business-model")
            .unwrap();
        let blocks: Vec<_> = wire
            .messages
            .iter()
            .filter(|message| message.content.starts_with("〔会话临时指令｜"))
            .collect();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content.matches(original).count(), 1);
        assert_eq!(blocks[0].content.matches(later).count(), 1);
    }
}

#[tokio::test]
async fn summary_route_keeps_negation_quantities_and_acceptance_verbatim_on_the_business_wire() {
    let rig = Rig::new(true, Reply::Valid, AssignmentMode::Fixed);
    let constraints = [
        "Never publish more than 3 artifacts without explicit user approval.",
        "Acceptance requires all 4 independent checks to pass before completing the task.",
    ];
    for text in constraints {
        rig.input(text);
        rig.send(&[ChatMessage::user("Continue the isolated task.")])
            .await
            .unwrap();
    }
    let state = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert_eq!(state.entries.len(), constraints.len());
    assert!(state.inputs.values().all(|input| input.processed));
    let requests = rig.capture.requests.lock();
    let maintenance: Vec<_> = requests
        .iter()
        .filter(|request| request.model == "summary-model")
        .collect();
    assert_eq!(maintenance.len(), constraints.len());
    for (request, text) in maintenance.iter().zip(constraints) {
        let payload: serde_json::Value =
            serde_json::from_str(&request.messages.last().unwrap().content).unwrap();
        assert_eq!(payload["text"], text);
    }
    let business = requests
        .iter()
        .rev()
        .find(|request| request.model == "business-model")
        .unwrap();
    let blocks: Vec<_> = business
        .messages
        .iter()
        .filter(|message| message.content.starts_with("〔会话临时指令｜"))
        .collect();
    assert_eq!(blocks.len(), 1);
    for text in constraints {
        assert_eq!(blocks[0].content.matches(text).count(), 1);
    }
    assert_eq!(
        rig.core
            .store
            .usage_recent(&rig.session.id, 0)
            .iter()
            .filter(|entry| entry["kind"] == "instruction_memory")
            .count(),
        constraints.len()
    );
}

#[tokio::test]
async fn actual_tool_history_trimming_keeps_complete_active_and_pending_constraints() {
    for reply in [Reply::Valid, Reply::Invalid] {
        let rig = Rig::new_with_model_window(true, reply, AssignmentMode::Fixed, None, 4_096);
        let constraint =
            "Never publish more than 3 artifacts unless all 4 checks pass and the user approves.";
        rig.input(constraint);
        let mut call = ChatMessage::assistant("Read the isolated fixture.");
        call.tool_calls = vec![ToolCall {
            id: "read-bounded-fixture".into(),
            name: "read".into(),
            arguments: json!({"path":"fixture.txt"}),
        }];
        let output = format!(
            "{}\n〔回执 receipt-isolated-7〕",
            "synthetic tool observation ".repeat(4_000)
        );
        let history = vec![
            ChatMessage::system("Preserve the original host policy."),
            call,
            ChatMessage::tool_result("read-bounded-fixture", output.clone()),
            ChatMessage::user("Continue the bounded task."),
        ];
        let original = serde_json::to_value(&history).unwrap();
        rig.send(&history).await.unwrap();
        assert_eq!(serde_json::to_value(&history).unwrap(), original);
        let requests = rig.capture.requests.lock();
        let business: Vec<_> = requests
            .iter()
            .filter(|request| request.model == "business-model")
            .collect();
        assert_eq!(business.len(), 1);
        let wire = business[0];
        let blocks: Vec<_> = wire
            .messages
            .iter()
            .filter(|message| message.content.starts_with("〔会话临时指令｜"))
            .collect();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content.matches(constraint).count(), 1);
        assert_eq!(
            blocks[0].content.contains("pending_extraction"),
            matches!(reply, Reply::Invalid)
        );
        let tool = wire
            .messages
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("read-bounded-fixture"))
            .unwrap();
        assert!(tool.content.len() < output.len());
        assert!(tool.content.contains("receipt-isolated-7"));
        crate::runtime::context::validate_batches(&wire.messages).unwrap();
        assert!(rig
            .core
            .store
            .list_events(&rig.session.id)
            .unwrap()
            .iter()
            .any(|event| event["payload"]["type"] == "context.trim"
                && event["payload"]["payload"]["result"] == "trimmed"));
    }
}

#[tokio::test]
async fn oversized_protected_input_blocks_before_any_business_request_and_remains_complete() {
    let rig = Rig::new_with_model_window(true, Reply::Valid, AssignmentMode::Auto, None, 512);
    let constraint = "Never publish without explicit user approval. ".repeat(64);
    rig.input(&constraint);
    for _ in 0..2 {
        let error = rig
            .send(&[ChatMessage::user("Continue.")])
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("受保护"));
    }
    assert!(
        rig.capture.requests.lock().is_empty(),
        "保护集合超窗不能发送删减约束的请求"
    );
    let state = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert_eq!(state.inputs.len(), 1);
    assert!(state
        .inputs
        .values()
        .all(|input| input.text == constraint && !input.processed && input.attempt.is_none()));
    assert!(rig.core.store.usage_recent(&rig.session.id, 0).is_empty());
}

#[tokio::test]
async fn command_directory_and_cli_tui_chat_share_the_same_control_revision_without_model_work() {
    let rig = Rig::new(true, Reply::Valid, AssignmentMode::Fixed);
    let cli = rig
        .core
        .local_instruction_context(&rig.session.id, CommandEntry::Cli)
        .unwrap();
    let text = "Never publish without explicit approval.";
    authority::with_sync_authority(&rig.core.store, &cli, text, || {
        rig.core.store.add_message(
            &rig.session.id,
            MessageRole::User,
            None,
            vec![Statement::new(SpeechTag::要求, text)],
        )
    })
    .unwrap()
    .unwrap();
    rig.send(&[ChatMessage::user("Continue.")]).await.unwrap();
    let state = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    let entry = state.entries.keys().next().unwrap();
    let tui = rig
        .core
        .local_instruction_context(&rig.session.id, CommandEntry::Tui)
        .unwrap();
    let mut chat = rig.context();
    chat.entry = CommandEntry::Chat;
    chat.actor.roles = vec!["admin".into()];
    chat.flow = Some("isolated-loopback:original-flow".into());
    let calls = rig.capture.requests.lock().len();
    for context in [&cli, &tui, &chat] {
        let directory = rig.core.instruction_memory_directory(context).unwrap();
        let mut names: Vec<_> = directory
            .entries
            .iter()
            .map(|entry| entry.descriptor.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "instructions.control",
                "instructions.history",
                "instructions.list"
            ]
        );
    }
    let input = format!(
        "control {}",
        json!({"expectedRevision":state.revision,"command":{"action":"pin","id":entry}})
    );
    let pinned: serde_json::Value =
        serde_json::from_str(&rig.core.instruction_command(&cli, &input).await.unwrap()).unwrap();
    assert_eq!(pinned["ok"], true);
    assert_eq!(pinned["data"]["entries"][0]["pinned"], true);
    let expected = pinned["data"].clone();
    for context in [&cli, &tui, &chat] {
        let read = if context.entry == CommandEntry::Chat {
            rig.core
                .instruction_command_guarded(context, "history", &|| Ok(()))
                .await
                .unwrap()
        } else {
            rig.core
                .instruction_command(context, "history")
                .await
                .unwrap()
        };
        let read: serde_json::Value = serde_json::from_str(&read).unwrap();
        assert_eq!(read["data"], expected);
        let mut member = context.clone();
        member.actor.roles = vec!["member".into()];
        let denied = rig.core.dispatch_instruction_guarded(&member, "instructions.control",
            json!({"expectedRevision":expected["revision"],"command":{"action":"revoke","id":entry}}), &|| Ok(())).await;
        assert!(!denied.ok);
        assert_eq!(
            denied.error.unwrap().category,
            crate::command::CommandErrorCategory::Forbidden
        );
    }
    let unchanged = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert_eq!(json!(unchanged.revision), expected["revision"]);
    assert!(unchanged.entries[entry].pinned);
    assert_eq!(rig.capture.requests.lock().len(), calls);
}

#[cfg(unix)]
#[tokio::test]
async fn reopened_runtime_disables_projection_on_the_actual_request_and_preserves_audit() {
    use crate::context_pruning::{digest, Catalog, ProjectionAction, ProjectionStore, Proposal};
    let rig = Rig::new(false, Reply::Valid, AssignmentMode::Fixed);
    let session = &rig.session.id;
    let repeated = "bounded identical observation ".repeat(80);
    for index in 0..=crate::compaction::COMPACT_KEEP {
        let body = if index == 0 || index == crate::compaction::COMPACT_KEEP {
            repeated.clone()
        } else {
            format!("distinct original {index}")
        };
        rig.core
            .store
            .add_message(
                session,
                MessageRole::Orchestrator,
                None,
                vec![Statement::report(body)],
            )
            .unwrap();
    }
    let rows = rig.core.store.context_source_messages(session).unwrap();
    let catalog = Catalog::history(session, &rows, None).unwrap();
    let source = &catalog.fragments[0].info;
    let messages: Vec<_> = catalog
        .fragments
        .iter()
        .flat_map(|fragment| fragment.messages.clone())
        .collect();
    let service = ProjectionStore::open(&rig.core.store).unwrap();
    let state = service
        .apply(
            &catalog,
            0,
            &[Proposal {
                fragment_id: source.fragment_id.clone(),
                source_version: source.source_version.clone(),
                reason: "identical replacement".into(),
                action: ProjectionAction::Exclude,
            }],
            "automatic",
        )
        .unwrap();
    for enabled in [true, false, true] {
        let mut config = (*rig.core.config()).clone();
        config.experiments.context_pruning = enabled;
        let reopened = Core::with_config(config.clone()).unwrap();
        let mut router = crate::build_orchestrator(
            &config,
            &reopened.store,
            &reopened.registry,
            &reopened.events,
            &reopened.memory,
            &reopened.knowledge,
            None,
            None,
            None,
        )
        .unwrap();
        router.model_pool = rig.orchestrator.model_pool.clone();
        router.unit_runtime = Arc::new(
            AgentRuntime::new(
                reopened.registry.clone(),
                rig.capture.clone(),
                router.tools.clone(),
                "business-model",
            )
            .with_experiments(config.experiments),
        );
        let router = Arc::new(router);
        router.tools.set_model_router(Arc::downgrade(&router));
        let previous = rig.capture.requests.lock().len();
        router
            .unit_runtime
            .call_llm(
                session,
                &messages,
                &Some(rig.agent.clone()),
                &rig.chain,
                &[],
                None,
                &mut |_| {},
            )
            .await
            .unwrap();
        let requests = rig.capture.requests.lock();
        assert_eq!(requests.len(), previous + 1);
        let sent = requests.last().unwrap();
        assert_eq!(sent.model, "business-model");
        assert_eq!(
            sent.messages
                .iter()
                .filter(|message| message.content.contains(&repeated))
                .count(),
            if enabled { 1 } else { 2 }
        );
        assert_eq!(
            digest(&reopened.store.context_source_messages(session).unwrap()).unwrap(),
            digest(&rows).unwrap()
        );
        let observed = ProjectionStore::open(&reopened.store)
            .unwrap()
            .read(session)
            .unwrap();
        assert_eq!(
            digest(&observed.history).unwrap(),
            digest(&state.history).unwrap()
        );
        assert!(observed.attempts.is_empty());
    }
}
