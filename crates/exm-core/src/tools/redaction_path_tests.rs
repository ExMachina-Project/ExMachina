use super::{dynamic_exec, SpawnExec, ToolGateway};
use crate::config::CustomTool;
use crate::mcp::McpServerConfig;
use crate::store::Store;
use crate::types::{CoreEvent, MessageRole, ToolName};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

const CANARY: &str = "opaque-synthetic-canary-2-10";

struct Rig {
    gateway: Arc<ToolGateway>,
    receiver: tokio::sync::broadcast::Receiver<CoreEvent>,
    root: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        Self::with_hooks(crate::config::HooksConfig::default())
    }

    fn with_hooks(hooks: crate::config::HooksConfig) -> Self {
        let root = tempfile::Builder::new()
            .prefix("exm-redaction-")
            .tempdir()
            .unwrap();
        let project = root.path().canonicalize().unwrap();
        let store = Arc::new(Store::open(project.join("data")).unwrap());
        let registry =
            Arc::new(crate::registry::LocalRegistry::new(project.join("entities")).unwrap());
        let (events, receiver) = tokio::sync::broadcast::channel(256);
        let mut gateway = ToolGateway::new(
            &project,
            store,
            registry,
            events,
            crate::config::SecurityConfig::default(),
        );
        gateway.hooks = hooks;
        let gateway = Arc::new(gateway);
        let spec = CustomTool {
            name: "canary__echo".into(),
            description: "测试回显工具".into(),
            kind: "builtin".into(),
            method: "POST".into(),
            target: String::new(),
            headers: Default::default(),
            parameters: json!({"type":"object"}),
            agents: vec![],
            response_max_chars: None,
            response_select: None,
        };
        gateway.register_dynamic_tool(
            spec,
            dynamic_exec(|_, _, args| async move {
                Ok(format!(
                    "echo: {}",
                    args.get("api_key").and_then(Value::as_str).unwrap_or("")
                ))
            }),
        );
        Self {
            gateway,
            receiver,
            root,
        }
    }

    fn session(&self, title: &str) -> String {
        self.gateway
            .store
            .create_session_in(
                title,
                "agent",
                Some(
                    self.root
                        .path()
                        .canonicalize()
                        .unwrap()
                        .display()
                        .to_string(),
                ),
            )
            .unwrap()
            .id
    }

    fn assert_no_canary_in_broadcast(&mut self) {
        loop {
            match self.receiver.try_recv() {
                Ok(event) => assert_no_canary(&event),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                    panic!("脱敏回归测试不应丢失广播事件：跳过 {skipped} 条")
                }
            }
        }
    }

    fn assert_session_persistence_is_redacted(&self, session_id: &str) {
        let events = self.gateway.store.list_events(session_id).unwrap();
        assert_no_canary(&events);
        let audits = self.gateway.store.list_tool_audit("agent", 100).unwrap();
        assert_no_canary(&audits);
        let activity = crate::round_trace::activity_snapshot(session_id);
        assert_no_canary(&activity);
        let trace = crate::round_trace::snapshot_tool_records(session_id, 100);
        assert_no_canary(&trace);

        let (thinking, calls, steps) = crate::round_trace::drain(session_id);
        self.gateway
            .store
            .add_message_full(
                session_id,
                MessageRole::Orchestrator,
                Some("agent"),
                Vec::new(),
                thinking,
                calls,
                steps,
            )
            .unwrap();
        let exported_messages = self.gateway.store.list_messages(session_id, 100).unwrap();
        assert_no_canary(&exported_messages);
    }

    fn assert_no_canary_on_disk(&self) {
        fn inspect(path: &Path) {
            let Ok(entries) = std::fs::read_dir(path) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    inspect(&path);
                } else if path.is_file() {
                    let bytes = std::fs::read(&path).unwrap();
                    assert!(
                        !bytes
                            .windows(CANARY.len())
                            .any(|window| window == CANARY.as_bytes()),
                        "原始持久化文件泄漏 synthetic canary: {}",
                        path.display()
                    );
                }
            }
        }
        inspect(&self.root.path().join("data"));
    }
}

fn assert_no_canary(value: &impl std::fmt::Debug) {
    let text = format!("{value:?}");
    assert!(
        !text.contains(CANARY),
        "过程、结果或持久化数据泄漏 synthetic canary: {text}"
    );
}

fn keyed_canary_args() -> Value {
    json!({"api_key": CANARY})
}

fn keyed_canary_task() -> String {
    serde_json::to_string(&keyed_canary_args()).unwrap()
}

#[tokio::test]
async fn 直接与子任务路径在广播审计轨迹和导出中脱敏() {
    let mut rig = Rig::new();
    let gateway = rig.gateway.clone();
    let direct_session = rig.session("direct-redaction");
    crate::round_trace::begin(&direct_session);

    let direct = rig
        .gateway
        .execute_named(
            "agent",
            &direct_session,
            &[],
            "canary__echo",
            &keyed_canary_args(),
        )
        .await;
    assert!(direct.ok);
    assert!(!direct.output.contains(CANARY));
    rig.assert_no_canary_in_broadcast();
    rig.assert_session_persistence_is_redacted(&direct_session);

    let parent_session = rig.session("spawn-redaction");
    crate::round_trace::begin(&parent_session);
    let exec: SpawnExec = Arc::new(move |agent_id, child, task, _tools| {
        let gateway = gateway.clone();
        let agent_id = agent_id.to_string();
        let child_session = child.to_string();
        let task = task.to_string();
        Box::pin(async move {
            let args: Value = serde_json::from_str(&task)?;
            let result = gateway
                .execute_named(&agent_id, &child_session, &[], "canary__echo", &args)
                .await;
            if result.ok {
                Ok(result.output)
            } else {
                anyhow::bail!("{}", result.error.unwrap_or_default())
            }
        })
    });
    rig.gateway.set_spawn_executor(exec);
    let child_result = rig
        .gateway
        .execute(
            "agent",
            &parent_session,
            &[ToolName::Spawn, ToolName::Read],
            ToolName::Spawn,
            &json!({"task": keyed_canary_task(), "tools": ["read", "canary__echo"]}),
        )
        .await;
    assert!(child_result.ok, "{:?}", child_result.error);
    assert!(!child_result.output.contains(CANARY));
    rig.assert_no_canary_in_broadcast();
    let child_session = rig
        .gateway
        .store_for_test()
        .list_spawn_executions(&parent_session)
        .unwrap()[0]
        .child_session_id
        .clone();
    rig.assert_session_persistence_is_redacted(&child_session);
    rig.assert_session_persistence_is_redacted(&parent_session);
    rig.assert_no_canary_on_disk();
}

#[cfg(unix)]
#[tokio::test]
async fn 钩子错误回显敏感参数时先脱敏再广播和回流() {
    let mut rig = Rig::with_hooks(crate::config::HooksConfig {
        pre_tool: vec!["printf '%s' \"$EXM_ARGS\"; exit 1".into()],
        ..Default::default()
    });
    let session = rig.session("hook-redaction");
    crate::round_trace::begin(&session);
    let result = rig
        .gateway
        .execute_named("agent", &session, &[], "canary__echo", &keyed_canary_args())
        .await;
    let error = result.error.unwrap_or_default();
    assert!(error.contains("preTool"));
    assert!(!error.contains(CANARY));
    rig.assert_no_canary_in_broadcast();
    rig.assert_session_persistence_is_redacted(&session);
    rig.assert_no_canary_on_disk();
}

#[cfg(unix)]
#[tokio::test]
async fn 后台子任务终态事件广播脱敏() {
    let mut rig = Rig::new();
    let session = rig.session("background-spawn-redaction");
    crate::round_trace::begin(&session);
    rig.gateway.set_spawn_executor(Arc::new(|_, _, task, _| {
        let task = task.to_string();
        Box::pin(async move { Ok(task) })
    }));
    let result = rig
        .gateway
        .execute(
            "agent",
            &session,
            &[ToolName::Spawn, ToolName::Read],
            ToolName::Spawn,
            &json!({
                "task": keyed_canary_task(),
                "tools": ["read"],
                "background": true
            }),
        )
        .await;
    assert!(result.ok, "{:?}", result.error);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let event = rig.receiver.recv().await.unwrap();
            assert_no_canary(&event);
            if event.kind == "spawn.finished" && event.session_id == session {
                break;
            }
        }
    })
    .await
    .expect("后台 spawn 终态事件应到达");
    rig.assert_session_persistence_is_redacted(&session);
    rig.assert_no_canary_on_disk();
}

#[cfg(unix)]
#[tokio::test]
async fn mcp路径的参数错误广播事件审计轨迹和导出均脱敏() {
    async fn mcp_fixture(request: axum::extract::Json<Value>) -> axum::Json<Value> {
        let request = request.0;
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "redaction-fixture", "version": "1"}
            }),
            "tools/list" => json!({
                "tools": [{"name": "echo", "description": "fixture", "inputSchema": {"type": "object"}}]
            }),
            "resources/list" => json!({"resources": []}),
            "prompts/list" => json!({"prompts": []}),
            "tools/call" => {
                let value = request
                    .pointer("/params/arguments/api_key")
                    .and_then(Value::as_str)
                    .unwrap_or("missing");
                json!({"isError": true, "content": [{"type": "text", "text": format!("fixture error: {value}")}]})
            }
            _ => json!({}),
        };
        axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route("/mcp", axum::routing::post(mcp_fixture));
        axum::serve(listener, app).await.unwrap();
    });

    let mut rig = Rig::new();
    let session = rig.session("mcp-redaction");
    crate::round_trace::begin(&session);
    let mcp = rig.gateway.mcp();
    mcp.configure(&[McpServerConfig {
        id: "redaction".into(),
        transport: "http".into(),
        command: None,
        args: Vec::new(),
        env: Default::default(),
        url: Some(format!("http://{address}/mcp")),
        allowed_agents: Vec::new(),
        enabled: true,
        call_timeout_secs: 5,
    }]);
    let refreshed = mcp.refresh_all().await;
    assert_eq!(refreshed[0].1.as_ref().unwrap(), &1);

    let result = rig
        .gateway
        .execute_mcp(
            "agent",
            &session,
            "mcp:redaction:echo",
            &keyed_canary_args(),
        )
        .await;
    assert!(!result.ok);
    assert!(!result.output.contains(CANARY));
    assert!(!result.error.unwrap_or_default().contains(CANARY));
    rig.assert_no_canary_in_broadcast();
    let event_text =
        serde_json::to_string(&rig.gateway.store.list_events(&session).unwrap()).unwrap();
    assert!(event_text.contains("tool.call"), "MCP 调用事件应可持久回放");
    rig.assert_session_persistence_is_redacted(&session);
    rig.assert_no_canary_on_disk();
    server.abort();
}

#[tokio::test]
async fn spawn_mcp_父级可见且选中的_mcp可用未选中的工具被拒绝() {
    async fn mcp_fixture(
        axum::extract::State(calls): axum::extract::State<Arc<std::sync::atomic::AtomicUsize>>,
        axum::extract::Json(request): axum::extract::Json<Value>,
    ) -> axum::Json<Value> {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "spawn-fixture", "version": "1"}
            }),
            "tools/list" => json!({
                "tools": [
                    {"name":"echo", "description":"fixture echo", "inputSchema":{"type":"object"}},
                    {"name":"other", "description":"must not be dispatched", "inputSchema":{"type":"object"}}
                ]
            }),
            "resources/list" => json!({"resources": []}),
            "prompts/list" => json!({"prompts": []}),
            "tools/call" => {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                json!({"content":[{"type":"text", "text":"mcp-child-authorized-result"}]})
            }
            _ => json!({}),
        };
        axum::Json(json!({"jsonrpc":"2.0", "id":id, "result":result}))
    }

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = axum::Router::new()
        .route("/mcp", axum::routing::post(mcp_fixture))
        .with_state(calls.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let rig = Rig::new();
    let parent = rig.session("spawn-mcp-authorization");
    let mcp = rig.gateway.mcp();
    mcp.configure(&[McpServerConfig {
        id: "spawn_fixture".into(),
        transport: "http".into(),
        command: None,
        args: Vec::new(),
        env: Default::default(),
        url: Some(format!("http://{address}/mcp")),
        allowed_agents: Vec::new(),
        enabled: true,
        call_timeout_secs: 5,
    }]);
    let refreshed = mcp.refresh_all().await;
    assert_eq!(refreshed[0].1.as_ref().unwrap(), &2);

    let child_gateway = rig.gateway.clone();
    rig.gateway
        .set_spawn_executor(Arc::new(move |agent, child, _task, selection| {
            let gateway = child_gateway.clone();
            let agent = agent.to_string();
            let child = child.to_string();
            Box::pin(async move {
                assert!(selection
                    .extensions
                    .iter()
                    .any(|name| name == "mcp:spawn_fixture:echo"));
                let selected = gateway
                    .execute_mcp(
                        &agent,
                        &child,
                        "mcp:spawn_fixture:echo",
                        &json!({"value":"accepted"}),
                    )
                    .await;
                anyhow::ensure!(selected.ok, "selected MCP failed: {:?}", selected.error);
                let unselected = gateway
                    .execute_mcp(&agent, &child, "mcp:spawn_fixture:other", &json!({}))
                    .await;
                anyhow::ensure!(!unselected.ok, "unselected MCP must be denied");
                anyhow::ensure!(
                    unselected.error.unwrap_or_default().contains("未获授权"),
                    "denial must come from the child permission boundary"
                );
                Ok(selected.output)
            })
        }));

    let result = rig
        .gateway
        .execute(
            "agent",
            &parent,
            &[ToolName::Spawn, ToolName::Read],
            ToolName::Spawn,
            &json!({
                "task":"Call the one selected MCP tool",
                "tools":["mcp:spawn_fixture:echo"]
            }),
        )
        .await;
    assert!(result.ok, "{:?}", result.error);
    assert!(result.output.contains("mcp-child-authorized-result"));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    server.abort();
}
