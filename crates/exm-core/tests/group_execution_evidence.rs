//! Group dispatch acceptance: real code edit and loopback web fetch, followed by
//! report, evidence, audit, and child-session reads from a newly opened store.

use axum::{routing::get, routing::post, Json};
use exm_core::config::ExmConfig;
use exm_core::{store::Store, Core};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn completion(content: Value) -> Value {
    let content = match content {
        Value::String(text) => text,
        value => value.to_string(),
    };
    json!({
        "id": "chatcmpl-fixture",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 17, "completion_tokens": 9}
    })
}

fn tool_call(name: &str, id: &str, arguments: Value) -> Value {
    json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 17, "completion_tokens": 9}
    })
}

fn plan_body() -> Value {
    completion(json!({
        "routeLevel": "L1",
        "goal": "并行完成代码修改与网页核验",
        "boundary": {"inScope": ["src"], "forbidden": []},
        "acceptance": ["代码文件已真实修改", "loopback 页面正文已读取"],
        "nodes": [
            {
                "id": "T1",
                "title": "修改代码文件",
                "agentIdentifier": "coding-agent",
                "objective": "将 src/demo.rs 中的 before 替换为 after",
                "acceptance": ["src/demo.rs 内容包含 after"],
                "dependsOn": [],
                "priority": "P1"
            },
            {
                "id": "T2",
                "title": "读取 loopback 网页",
                "agentIdentifier": "web-verifier",
                "objective": "读取本地验收页面并确认正文中的 PAGE-ORACLE-7F3A",
                "acceptance": ["真实页面正文包含 PAGE-ORACLE-7F3A"],
                "dependsOn": [],
                "priority": "P1"
            }
        ],
        "finalAnswer": null
    }))
}

fn report_body(node: &str, summary: &str) -> Value {
    completion(json!({
        "sourceAgent": if node == "T1" { "coding-agent" } else { "web-verifier" },
        "taskNodeId": node,
        "status": "done",
        "statements": [{"tag":"报告", "text": summary}],
        "summary": summary,
        "evidence": [],
        "risks": [],
        "blockers": [],
        "confidence": 0.95
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn group_dispatches_code_and_web_and_recovers_scoped_evidence_after_store_reopen() {
    let root = std::env::temp_dir().join(format!("exm-group-evidence-{}", uuid::Uuid::new_v4()));
    let workspace = root.join("workspace");
    let entities = root.join("entities");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(workspace.join("src/demo.rs"), "fn work() { before(); }\n").unwrap();

    let page_hits = Arc::new(AtomicUsize::new(0));
    let page_hits_handler = page_hits.clone();
    let page = axum::Router::new().route(
        "/acceptance",
        get(move || {
            let hits = page_hits_handler.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                axum::response::Html(
                    "<!doctype html><title>Fixture</title><p>PAGE-ORACLE-7F3A</p>".to_string(),
                )
            }
        }),
    );
    let page_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let page_url = format!("http://{}/acceptance", page_listener.local_addr().unwrap());
    let page_server = tokio::spawn(async move { axum::serve(page_listener, page).await.unwrap() });

    let converge_requests = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let converge_sink = converge_requests.clone();
    let dispatch_requests = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let dispatch_sink = dispatch_requests.clone();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let converge_sink = converge_sink.clone();
            let dispatch_sink = dispatch_sink.clone();
            let page_url = page_url.clone();
            async move {
                let messages = body["messages"].as_array().cloned().unwrap_or_default();
                let messages_text = serde_json::to_string(&messages).unwrap_or_default();
                let system_text = messages
                    .iter()
                    .filter(|message| message["role"] == "system")
                    .filter_map(|message| message["content"].as_str())
                    .collect::<String>();

                if messages_text.contains("收束请求") {
                    converge_sink.lock().push(messages_text);
                    return Json(completion(json!("代码和网页子任务均已完成。")));
                }
                if system_text.contains("可调度子个体") {
                    return Json(plan_body());
                }
                if messages_text.contains("DispatchOrder") || messages_text.contains("调度指令")
                {
                    let node =
                        if messages_text.contains("T2") || messages_text.contains("web-verifier") {
                            "T2"
                        } else {
                            "T1"
                        };
                    dispatch_sink
                        .lock()
                        .push(format!("{node}\n{messages_text}"));
                    let has_tool_result = messages.iter().any(|message| message["role"] == "tool");
                    if has_tool_result {
                        let summary = if node == "T2" {
                            "loopback 页面已读取，正文包含 PAGE-ORACLE-7F3A"
                        } else {
                            "src/demo.rs 已真实修改"
                        };
                        return Json(report_body(node, summary));
                    }
                    if node == "T2" {
                        return Json(tool_call(
                            "web_fetch",
                            "call-web-t2",
                            json!({"url": page_url, "maxChars": 1000}),
                        ));
                    }
                    return Json(tool_call(
                        "edit",
                        "call-edit-t1",
                        json!({
                            "path": "src/demo.rs",
                            "old_string": "before",
                            "new_string": "after"
                        }),
                    ));
                }
                Json(completion(json!("fixture fallback")))
            }
        }),
    );
    let model_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_port = model_listener.local_addr().unwrap().port();
    let model_server = tokio::spawn(async move { axum::serve(model_listener, app).await.unwrap() });

    let mut cfg = ExmConfig::load(&root);
    cfg.workspace_root = workspace.clone();
    cfg.agents_dir = entities;
    cfg.data_dir = root.join("data");
    cfg.config_path = root.join("config.json");
    cfg.memory_md_path = root.join("memory.md");
    cfg.use_mock = false;
    cfg.memory_enabled = false;
    cfg.security.exec_approval = "off".into();
    cfg.llm.base_url = format!("http://127.0.0.1:{model_port}/v1");
    cfg.llm.api_key = "fixture-key".into();
    cfg.llm.model = "group-fixture".into();
    cfg.llm_profiles.clear();

    let core = Core::with_config(cfg).expect("create isolated group Core");
    core.registry()
        .create_group(
            Some("group-fixture".into()),
            "隔离验收组",
            "group dispatch fixture",
        )
        .expect("create a non-built-in fixture group");
    let supervisor = serde_json::from_value(json!({
        "name": "验收监督者",
        "identifier": "fixture-supervisor",
        "domain": "coordination",
        "tier": "orchestrator",
        "description": "确定性组调度验收",
        "capabilities": ["任务规划与委派"],
        "tools": ["read"],
        "promptFile": ""
    }))
    .unwrap();
    let coder = serde_json::from_value(json!({
        "name": "编码验收体",
        "identifier": "coding-agent",
        "domain": "implementation",
        "tier": "unit",
        "description": "修改隔离验收项目",
        "capabilities": ["编码实现"],
        "tools": ["read", "edit"],
        "promptFile": ""
    }))
    .unwrap();
    for agent in [supervisor, coder] {
        core.registry()
            .upsert_agent("group-fixture", agent, None)
            .expect("register fixture group agent");
    }
    core.registry()
        .set_primary("group-fixture", "fixture-supervisor")
        .unwrap();
    core.registry().set_active_group("group-fixture").unwrap();
    core.registry().set_active_single(None).unwrap();
    let verifier = serde_json::from_value(json!({
        "name": "网页核验体",
        "identifier": "web-verifier",
        "domain": "verification",
        "tier": "unit",
        "description": "读取本地 loopback 网页并核验正文",
        "capabilities": ["网页读取"],
        "tools": ["web_fetch"],
        "promptFile": "web-verifier.md"
    }))
    .unwrap();
    core.registry()
        .upsert_agent("group-fixture", verifier, None)
        .expect("register web verifier in the active group");
    core.registry()
        .write_skill(&exm_core::types::SkillDef {
            id: "dag-code-task-skill".into(),
            name: "代码任务技能夹具".into(),
            description: "只适用于代码修改节点".into(),
            triggers: vec!["修改代码".into()],
            instructions: "DAG_CODE_NODE_SKILL_SENTINEL".into(),
            agents: vec!["coding-agent".into()],
            ..Default::default()
        })
        .expect("write DAG skill fixture");
    let session = core.create_session("代码与网页组调度").unwrap();
    core.chat(&session.id, "并行修改代码并核验本地网页")
        .await
        .unwrap();

    assert!(
        std::fs::read_to_string(workspace.join("src/demo.rs"))
            .unwrap()
            .contains("after"),
        "coding child must make the actual workspace edit"
    );
    assert_eq!(
        page_hits.load(Ordering::SeqCst),
        1,
        "web child must fetch the fixture"
    );
    let dispatches = dispatch_requests.lock();
    let code_requests = dispatches
        .iter()
        .filter(|request| request.starts_with("T1\n"))
        .collect::<Vec<_>>();
    let web_requests = dispatches
        .iter()
        .filter(|request| request.starts_with("T2\n"))
        .collect::<Vec<_>>();
    assert!(
        !code_requests.is_empty(),
        "coding node model requests captured"
    );
    assert!(!web_requests.is_empty(), "web node model requests captured");
    assert!(code_requests
        .iter()
        .any(|request| request.contains("DAG_CODE_NODE_SKILL_SENTINEL")));
    assert!(web_requests
        .iter()
        .all(|request| !request.contains("DAG_CODE_NODE_SKILL_SENTINEL")));
    drop(dispatches);

    let graph = core.store.latest_graph(&session.id).unwrap().unwrap();
    assert_eq!(graph.nodes.len(), 2);
    assert!(
        graph.nodes.iter().all(|node| {
            node.status == exm_core::types::TaskStatus::Done
                && node.execution_id.is_some()
                && node.sync_report_id.is_some()
        }),
        "group nodes did not complete: {:?}",
        graph
            .nodes
            .iter()
            .map(|node| (&node.id, node.status))
            .collect::<Vec<_>>()
    );

    let root_store = core.store.root();
    let reopened = Store::open(&root_store).expect("reopen store using a fresh Store instance");
    let mut child_sessions = Vec::new();
    for node in &graph.nodes {
        let execution_id = node.execution_id.as_deref().unwrap();
        let report = reopened
            .sync_report_of_node_scoped(&session.id, execution_id, &node.id)
            .unwrap()
            .expect("scoped report must survive store reopen");
        let report_record = reopened
            .report_for_node_scoped(&session.id, execution_id, &node.id)
            .unwrap()
            .expect("raw scoped report metadata must survive store reopen");
        assert_eq!(
            node.sync_report_id.as_deref(),
            report_record["id"].as_str(),
            "graph node must link the exact persisted report"
        );
        assert!(reopened
            .sync_report_of_node_scoped("wrong-session", execution_id, &node.id)
            .unwrap()
            .is_none());
        assert!(reopened
            .sync_report_of_node_scoped(&session.id, "wrong-execution", &node.id)
            .unwrap()
            .is_none());
        assert!(reopened
            .sync_report_of_node_scoped(&session.id, execution_id, "wrong-node")
            .unwrap()
            .is_none());
        assert_eq!(
            report.completion_reason(),
            exm_core::types::CompletionReason::Completed
        );
        let required_tool = if node.id == "T1" {
            "call-edit-t1"
        } else {
            "call-web-t2"
        };
        let receipt = report
            .evidence
            .iter()
            .find(|item| item.reference.ends_with(&format!("/tool:{required_tool}")))
            .unwrap_or_else(|| {
                panic!(
                    "missing real {required_tool} receipt: {:?}",
                    report.evidence
                )
            });
        let child = receipt
            .reference
            .strip_prefix("session:")
            .and_then(|value| value.split_once("/tool:").map(|(session, _)| session))
            .expect("receipt must be scoped to its actual child session");
        assert_ne!(
            child, session.id,
            "DAG evidence must not be attributed to the root"
        );
        child_sessions.push(child.to_string());
        let usage = reopened.usage_total(child);
        assert!(
            usage.0 > 0 && usage.1 > 0 && usage.2 > 0,
            "child usage must persist: {usage:?}"
        );
        let messages = reopened.list_messages(child, 0).unwrap();
        assert!(
            !messages.is_empty(),
            "child execution history must be durable"
        );
        let tool_receipt = messages
            .iter()
            .flat_map(|message| &message.tool_calls)
            .find(|call| call.call_id == required_tool)
            .expect("actual child tool receipt must be persisted");
        if node.id == "T2" {
            assert!(tool_receipt.summary.contains("PAGE-ORACLE-7F3A"));
        }
    }
    assert_ne!(
        child_sessions[0], child_sessions[1],
        "parallel nodes use distinct child sessions"
    );

    let audits = reopened.list_dispatch_audit(&session.id, 10).unwrap();
    assert_eq!(
        audits.len(),
        2,
        "each group dispatch must persist one audit row"
    );
    assert!(audits.iter().all(|audit| {
        audit["ok"] == true
            && audit["completionReason"] == "completed"
            && audit["childSessionId"]
                .as_str()
                .is_some_and(|id| child_sessions.contains(&id.to_string()))
    }));
    assert!(
        audits.iter().all(|audit| {
            audit["promptTokens"].as_u64().unwrap_or_default() > 0
                && audit["completionTokens"].as_u64().unwrap_or_default() > 0
        }),
        "dispatch audits must carry the persisted nonzero child usage"
    );
    for audit in &audits {
        let child = audit["childSessionId"].as_str().unwrap();
        let (prompt, completion, _) = reopened.usage_total(child);
        assert_eq!(audit["promptTokens"].as_u64(), Some(prompt));
        assert_eq!(audit["completionTokens"].as_u64(), Some(completion));
    }
    let convergence = converge_requests.lock();
    assert_eq!(
        convergence.len(),
        1,
        "orchestrator must perform final convergence"
    );
    assert!(convergence[0].contains("PAGE-ORACLE-7F3A"));
    assert!(convergence[0].contains("call-web-t2"));
    assert!(convergence[0].contains("call-edit-t1"));

    model_server.abort();
    page_server.abort();
    let _ = std::fs::remove_dir_all(root);
}
