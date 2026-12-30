//! 真实组规划、双节点派发及收束，只读临时文件并捕获脚本请求。
use super::*;
use crate::types::{TaskStatus, ToolName, ToolScope};

pub(super) fn scripted_host(
    core: &Core,
    provider: Arc<dyn LlmProvider>,
) -> Arc<crate::orchestrator::Orchestrator> {
    let config = core.config();
    let mut host = crate::build_orchestrator(
        &config,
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
    let mut pool = ModelPool::new();
    for (profile, model) in [
        ("fixture-business", "business-model"),
        ("fixture-summary", "summary-model"),
    ] {
        pool.insert(profile, provider.clone(), model);
        pool.set_models(
            profile,
            vec![ModelEntry {
                model: model.into(),
                context_window: 65_536,
                ..Default::default()
            }],
        );
    }
    pool.set_active("fixture-business");
    host.model_pool = Arc::new(pool);
    host.orch_provider = provider.clone();
    host.unit_runtime = Arc::new(
        AgentRuntime::new(
            core.registry.clone(),
            provider,
            host.tools.clone(),
            "business-model",
        )
        .with_experiments(config.experiments.clone()),
    );
    let host = Arc::new(host);
    host.tools.set_model_router(Arc::downgrade(&host));
    host
}
pub(super) fn disable_optional_sources(core: &Core, session: &str) {
    core.store
        .set_disabled_context_sources(
            session,
            &[
                "file:AGENTS.md".into(),
                "file:.exmachina/context.md".into(),
                "file:context.md".into(),
                "memory".into(),
                "skills".into(),
            ],
        )
        .unwrap();
}
pub(super) async fn control(
    core: &Core,
    context: &CommandTransportContext,
    command: serde_json::Value,
) -> serde_json::Value {
    // Exercise the same authenticated local administrator identity as CLI/TUI.
    let context = core
        .local_instruction_context(context.session.as_deref().unwrap(), context.entry)
        .unwrap();
    let state = service::snapshot(&core.store, context.session.as_deref().unwrap())
        .unwrap()
        .0;
    let result = core
        .instruction_command(
            &context,
            &format!(
                "control {}",
                json!({
                    "expectedRevision":state.revision, "command":command,
                })
            ),
        )
        .await
        .unwrap();
    let result: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(result["ok"], true, "{result}");
    result["data"].clone()
}
struct GroupScript {
    requests: Mutex<Vec<ChatRequest>>,
}
#[async_trait::async_trait]
impl LlmProvider for GroupScript {
    fn name(&self) -> &'static str {
        "isolated-instruction-group"
    }
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.requests.lock().push(request.clone());
        let dispatch = request.messages.iter().find(|message| {
            message
                .content
                .starts_with("【要求】以下是本节点的调度指令（DispatchOrder）")
        });
        let content = if let Some(message) = dispatch {
            let start = message.content.find('{').unwrap();
            let end = message.content.rfind('}').unwrap() + 1;
            let order: serde_json::Value = serde_json::from_str(&message.content[start..end])?;
            let node = order["taskNodeId"].as_str().unwrap();
            let agent = if node == "T1" { "worker-a" } else { "worker-b" };
            if !request
                .messages
                .iter()
                .any(|message| message.role == "tool")
            {
                return Ok(ChatResponse {
                    content: "Read the assigned local observation.".into(),
                    tool_calls: vec![ToolCall {
                        id: format!("group-read-{node}"),
                        name: "read".into(),
                        arguments: json!({"path":format!("{agent}.txt")}),
                    }],
                    prompt_tokens: 4,
                    completion_tokens: 2,
                    ..Default::default()
                });
            }
            json!({"sourceAgent":agent,"taskNodeId":node,"status":"done",
                "statements":[Statement::report(format!("Completed bounded local observation {node}"))],
                "summary":format!("Completed bounded local observation {node}"),
                "evidence":[],"artifacts":[],"risks":[],"blockers":[],"confidence":1.0})
            .to_string()
        } else if request
            .messages
            .iter()
            .any(|message| message.content.starts_with("【收束请求】"))
        {
            "Both bounded local observations have receipts. User approval is still required for publishing.".into()
        } else if request.model == "summary-model" {
            let payload: serde_json::Value =
                serde_json::from_str(&request.messages.last().unwrap().content)?;
            let text = payload["text"].as_str().unwrap();
            json!([{"messageId":payload["messageId"],"sourceVersion":payload["sourceVersion"],
                "start":0,"end":text.chars().count(),"kind":if text.starts_with("Never") {"prohibition"} else {"acceptance"}}]).to_string()
        } else {
            json!({"routeLevel":"L2","goal":"Inspect both isolated fixtures.",
                "boundary":{"inScope":["Read the two local observations"],"forbidden":["Publishing"]},
                "acceptance":["Both local observations have receipts"],
                "nodes":[
                    {"id":"T1","title":"Local observation A","agentIdentifier":"worker-a","objective":"Read worker-a.txt","acceptance":[],"dependsOn":[],"priority":"P1"},
                    {"id":"T2","title":"Local observation B","agentIdentifier":"worker-b","objective":"Read worker-b.txt","acceptance":[],"dependsOn":[],"priority":"P1"}
                ]}).to_string()
        };
        Ok(ChatResponse {
            content,
            prompt_tokens: 4,
            completion_tokens: 2,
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
#[tokio::test]
async fn scripted_worker_reports_satisfy_the_production_contract_after_one_read() {
    let script = GroupScript {
        requests: Mutex::new(Vec::new()),
    };
    for (node, worker) in [("T1", "worker-a"), ("T2", "worker-b")] {
        let dispatch = ChatMessage::user(format!(
            "【要求】以下是本节点的调度指令（DispatchOrder）{}",
            json!({"taskNodeId":node})
        ));
        let response = script
            .chat(ChatRequest::new("business-model", vec![dispatch.clone()]))
            .await
            .unwrap();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(
            response.tool_calls[0].arguments["path"],
            format!("{worker}.txt")
        );
        let report = script
            .chat(ChatRequest::new(
                "business-model",
                vec![
                    dispatch,
                    ChatMessage::tool_result(
                        &response.tool_calls[0].id,
                        "bounded local observation",
                    ),
                ],
            ))
            .await
            .unwrap();
        assert!(report.tool_calls.is_empty());
        let report = crate::parse::parse_sync_report(&report.content).unwrap();
        assert_eq!(report.source_agent, worker);
        assert_eq!(report.task_node_id, node);
        assert_eq!(report.status, crate::types::SyncStatus::Done);
    }
    assert_eq!(script.requests.lock().len(), 4);
}

#[tokio::test]
#[cfg_attr(not(unix), ignore = "requires Unix durable instruction storage")]
async fn group_planning_dispatch_and_convergence_keep_current_constraints_without_parent_or_sibling_private_history(
) {
    let mut rig = Rig::new(true, Reply::Valid, AssignmentMode::Fixed);
    let group = rig
        .core
        .registry
        .create_group(None, "instruction-group", "isolated request fixture")
        .unwrap();
    let mut routing = ModelRouting::default();
    routing.set_default_model("fixture-business/business-model");
    routing.purposes.insert(
        ModelPurpose::Summary,
        ModelAssignment {
            mode: AssignmentMode::Fixed,
            model: "fixture-summary/summary-model".into(),
            candidates: Vec::new(),
        },
    );
    for (agent, tier, prompt) in [
        (
            "instruction-primary",
            "orchestrator",
            "Plan and summarize the bounded local task.",
        ),
        (
            "worker-a",
            "unit",
            "WORKER_A_PRIVATE_PROMPT. Read the assigned observation.",
        ),
        (
            "worker-b",
            "unit",
            "WORKER_B_PRIVATE_PROMPT. Read the assigned observation.",
        ),
    ] {
        let mut definition: crate::types::AgentDefinition = serde_json::from_value(json!({
            "identifier":agent,"name":agent,"description":"isolated group fixture","tier":tier,"domain":"test"
        })).unwrap();
        definition.model_routing = Some(routing.clone());
        definition.tools = vec![ToolName::Read];
        rig.core
            .registry
            .upsert_agent(&group.id, definition, Some(prompt.into()))
            .unwrap();
    }
    rig.core
        .registry
        .set_primary(&group.id, "instruction-primary")
        .unwrap();
    rig.core.registry.set_active_single(None).unwrap();
    rig.core.registry.set_active_group(&group.id).unwrap();
    rig.session = rig
        .core
        .create_session_for_target_in(
            "isolated group instruction scope",
            &group.id,
            rig.session.workspace.clone(),
        )
        .unwrap();
    rig._round = crate::round_trace::RoundGuard::begin(&rig.session.id);
    rig.agent = "instruction-primary".into();
    disable_optional_sources(&rig.core, &rig.session.id);
    let script = Arc::new(GroupScript {
        requests: Mutex::new(Vec::new()),
    });
    rig.orchestrator = scripted_host(&rig.core, script.clone());
    rig.chain.candidates = vec![(
        "fixture-business".into(),
        script.clone(),
        "business-model".into(),
    )];
    let context = rig.context();
    let original = "Never publish without explicit user approval.";
    let unrelated = "PRIVATE_OTHER_TASK expected acceptance receipt.";
    let current = "Acceptance requires exactly 2 independent local observations.";
    for (task, input) in [
        ("other-task", unrelated),
        ("current-task", current),
        ("current-task", original),
    ] {
        control(
            &rig.core,
            &context,
            json!({"action":"begin_task","taskRef":task}),
        )
        .await;
        crate::round_trace::end(&rig.session.id);
        crate::round_trace::begin(&rig.session.id);
        rig.input(input);
        rig.send(&[ChatMessage::user("Prepare the isolated request.")])
            .await
            .unwrap();
    }
    rig.core
        .store
        .add_message(
            &rig.session.id,
            MessageRole::Orchestrator,
            None,
            vec![Statement::report("PRIVATE_PARENT_HISTORY_ONLY")],
        )
        .unwrap();
    for (agent, observation) in [
        ("worker-a", "LOCAL_OBSERVATION_A"),
        ("worker-b", "LOCAL_OBSERVATION_B"),
    ] {
        std::fs::write(rig.root.join(format!("project/{agent}.txt")), observation).unwrap();
    }
    crate::round_trace::end(&rig.session.id);
    crate::round_trace::begin(&rig.session.id);
    let before = script.requests.lock().len();
    let before_run = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert_eq!(before_run.entries.len(), 3);
    let task = "Inspect both isolated fixtures.";
    authority::with_input_authority(
        &rig.core.store,
        &context,
        task,
        rig.orchestrator
            .handle_user_message_scoped(&rig.session.id, task, ToolScope::Tools, None),
    )
    .await
    .unwrap()
    .unwrap();
    let requests = script.requests.lock();
    let wires: Vec<_> = requests[before..]
        .iter()
        .filter(|request| {
            request
                .messages
                .iter()
                .any(|message| message.content.starts_with("〔会话临时指令｜"))
        })
        .collect();
    let rejected: Vec<_> = rig
        .events()
        .into_iter()
        .filter(|event| event.kind == "report.rejected")
        .collect();
    assert!(
        rejected.is_empty(),
        "脚本回流必须一次满足生产契约：{rejected:?}"
    );
    assert_eq!(wires.len(), 6, "规划一次、每个子任务两次、收束一次");
    let mut workers = 0;
    for wire in &wires {
        let blocks: Vec<_> = wire
            .messages
            .iter()
            .filter(|message| message.content.starts_with("〔会话临时指令｜"))
            .collect();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content.matches(original).count(), 1);
        assert_eq!(blocks[0].content.matches(current).count(), 1);
        assert!(!blocks[0].content.contains(unrelated));
        if let Some(own) = ["WORKER_A_PRIVATE_PROMPT", "WORKER_B_PRIVATE_PROMPT"]
            .into_iter()
            .find(|marker| wire.messages[0].content.contains(marker))
        {
            workers += 1;
            let sibling = if own == "WORKER_A_PRIVATE_PROMPT" {
                "WORKER_B_PRIVATE_PROMPT"
            } else {
                "WORKER_A_PRIVATE_PROMPT"
            };
            assert!(wire.messages.iter().all(|message| !message
                .content
                .contains("PRIVATE_PARENT_HISTORY_ONLY")
                && !message.content.contains(unrelated)
                && !message.content.contains(sibling)));
            assert!(wire.tools.iter().any(|tool| tool.name == "read"));
            assert!(wire
                .tools
                .iter()
                .all(|tool| !matches!(tool.name.as_str(), "edit" | "terminal" | "spawn")));
        }
    }
    assert_eq!(workers, 4);
    for observation in ["LOCAL_OBSERVATION_A", "LOCAL_OBSERVATION_B"] {
        assert_eq!(
            wires
                .iter()
                .filter(|wire| wire
                    .messages
                    .iter()
                    .any(|message| message.role == "tool" && message.content.contains(observation)))
                .count(),
            1
        );
    }
    let convergence = wires
        .iter()
        .find(|wire| {
            wire.messages
                .iter()
                .any(|message| message.content.starts_with("【收束请求】"))
        })
        .unwrap();
    assert!(convergence.messages.iter().any(|message| message
        .content
        .contains("Both local observations have receipts")));
    let graph = rig
        .core
        .store
        .latest_graph(&rig.session.id)
        .unwrap()
        .unwrap();
    assert_eq!(graph.nodes.len(), 2);
    assert!(graph
        .nodes
        .iter()
        .all(|node| node.status == TaskStatus::Done));
    let state = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert_eq!(state.task_ref, "current-task");
    for (id, original_entry) in &before_run.entries {
        assert_eq!(original_entry.status, InstructionStatus::Active);
        assert_eq!(
            serde_json::to_value(&state.entries[id]).unwrap(),
            serde_json::to_value(original_entry).unwrap(),
            "运行完成不能冒充用户验收并归档或改写既有任务要求"
        );
    }
    assert!(state.inputs.values().any(|input| input.text == task));
}
