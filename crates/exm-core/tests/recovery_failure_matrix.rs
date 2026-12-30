//! 8.6：跨新进程/重开存储的故障集成矩阵。
//!
//! 夹具只在 `/tmp/opencode/agent-practical-workbench/fixtures` 下工作；
//! 子进程重新打开同一份存储，核对作用域、恢复状态和「不自动重放」语义。
//! 两个 ignored 项是被父测试显式执行的子进程入口，不是跳过验收：
//! 一个必须在外部服务提交成功但尚未回执时被 SIGKILL，另一个必须正常核验退出。
#![cfg(target_os = "linux")]

#[allow(dead_code)]
#[path = "support/agent_acceptance.rs"]
mod acceptance_fixture;
#[path = "common/browser_fixture.rs"]
mod browser_fixture;

use acceptance_fixture::{FaultBarrier, IsolatedProject};
use axum::{extract::State, routing::post, Json};
use browser_fixture::BrowserFixture;
use exm_core::browser::{find_browser, BrowserSession};
use exm_core::config::{BrowserConfig, CustomTool, ExmConfig, SandboxConfig, SecurityConfig};
use exm_core::execution_actions::{ActionEffect, ActionState};
use exm_core::provider::{
    ChatRequest, ChatResponse, FailoverState, LlmProvider, StreamDelta, ToolCall,
};
use exm_core::registry::LocalRegistry;
use exm_core::runtime::AgentRuntime;
use exm_core::store::Store;
use exm_core::store_sqlite::SqliteStore;
use exm_core::tools::ToolGateway;
use exm_core::types::{
    AgentDefinition, DispatchBoundary, DispatchConstraints, DispatchInput, DispatchOrder,
    SyncReport, SyncStatus, TaskStatus, ToolName, ToolScope,
};
use exm_core::Core;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const EFFECT_TOOL: &str = "matrix_submit";
const EFFECT_CALL: &str = "matrix-submit-without-receipt";
const SCOPED_REPORTS: [(&str, &str, &str); 4] = [
    ("same-session-a", "run-1", "A/run-1/T1"),
    ("same-session-a", "run-2", "A/run-2/T1"),
    ("same-session-b", "run-1", "B/run-1/T1"),
    ("same-session-b", "run-2", "B/run-2/T1"),
];

struct AbortFixtureServer(tokio::task::JoinHandle<()>);

impl Drop for AbortFixtureServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
struct ExternalEffectServer {
    requests: Arc<AtomicUsize>,
    release: FaultBarrier,
    count_path: PathBuf,
}

async fn external_effect_handler(
    State(server): State<ExternalEffectServer>,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(body, json!({"fixture":"external-effect"}));
    let count = server.requests.fetch_add(1, Ordering::SeqCst) + 1;
    std::fs::write(&server.count_path, count.to_string()).unwrap();
    server.release.arrive_and_wait().await;
    Json(json!({"accepted": true}))
}

fn completion(content: Value) -> Value {
    json!({
        "id":"matrix-completion", "object":"chat.completion",
        "choices":[{"index":0,"message":{
            "role":"assistant",
            "content":content.as_str().map(str::to_string).unwrap_or_else(|| content.to_string())
        },"finish_reason":"stop"}],
        "usage":{"prompt_tokens":11,"completion_tokens":7}
    })
}

fn effect_config(root: &Path) -> ExmConfig {
    let oracle = root.join("oracle");
    let mut cfg = ExmConfig::load(&oracle);
    cfg.workspace_root = root.join("project");
    cfg.data_dir = oracle.join("data");
    cfg.agents_dir = oracle.join("agents");
    cfg.config_path = oracle.join("config.json");
    cfg.memory_md_path = oracle.join("memory.md");
    cfg.use_mock = false;
    cfg.memory_enabled = false;
    cfg.llm.base_url = std::fs::read_to_string(oracle.join("fixture-endpoint")).unwrap();
    let endpoint = reqwest::Url::parse(&cfg.llm.base_url).unwrap();
    assert_eq!(endpoint.scheme(), "http");
    assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
    cfg.llm.api_key = "local-fixture-key".into();
    cfg.llm.model = "recovery-matrix-fixture".into();
    cfg.llm_profiles.clear();
    cfg.active_profile.clear();
    cfg.security.exec_approval = "off".into();
    cfg.tools.custom = vec![CustomTool {
        name: EFFECT_TOOL.into(),
        description: "只向本地故障夹具提交一次".into(),
        target: format!("{}/submit", cfg.llm.base_url.trim_end_matches("/v1")),
        method: "POST".into(),
        agents: vec!["matrix-agent".into()],
        ..Default::default()
    }];
    cfg
}

fn child_root() -> PathBuf {
    let root = PathBuf::from(std::env::var_os("EXM_RECOVERY_MATRIX_ROOT").expect("仅由父验收调用"));
    let root = root.canonicalize().unwrap();
    assert!(root.starts_with("/tmp/opencode/agent-practical-workbench/fixtures"));
    root
}

async fn start_external_effect_case(
    fixture: &IsolatedProject,
) -> (ExternalEffectServer, AbortFixtureServer, Arc<AtomicUsize>) {
    let server = ExternalEffectServer {
        requests: Arc::new(AtomicUsize::new(0)),
        release: FaultBarrier::new(),
        count_path: fixture.oracle().join("submission-count"),
    };
    let dispatches = Arc::new(AtomicUsize::new(0));
    let model_dispatches = dispatches.clone();
    let app = axum::Router::new()
        .route("/submit", post(external_effect_handler))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let dispatches = model_dispatches.clone();
            async move {
                let messages = serde_json::to_string(&body["messages"]).unwrap();
                if messages.contains("收束请求") {
                    return Json(completion(json!("任务受阻，提交回执未知，需用户核验，不自动重放。")));
                }
                if messages.contains("可调度子个体") {
                    return Json(completion(json!({
                        "routeLevel":"L2", "goal":"只提交一次本地故障夹具",
                        "boundary":{"inScope":["本地夹具"],"forbidden":[]},
                        "acceptance":["获得真实提交回执"],
                        "nodes":[{
                            "id":"T1", "title":"提交本地夹具", "agentIdentifier":"matrix-agent",
                            "objective":"向本地夹具提交一次，并取得回执", "acceptance":["获得真实提交回执"],
                            "dependsOn":[], "priority":"P1"
                        }], "finalAnswer":null
                    })));
                }
                assert!(messages.contains("DispatchOrder") || messages.contains("调度指令"), "意外模型请求：{messages}");
                dispatches.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "id":"matrix-effect-call", "object":"chat.completion",
                    "choices":[{"index":0,"message":{
                        "role":"assistant", "content":null,
                        "tool_calls":[{"id":EFFECT_CALL,"type":"function","function":{
                            "name":EFFECT_TOOL,"arguments":json!({"fixture":"external-effect"}).to_string()
                        }}]
                    },"finish_reason":"tool_calls"}],
                    "usage":{"prompt_tokens":11,"completion_tokens":7}
                }))
            }
        }))
        .with_state(server.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::fs::write(
        fixture.oracle().join("fixture-endpoint"),
        format!("http://{}/v1", listener.local_addr().unwrap()),
    )
    .unwrap();
    let serving = AbortFixtureServer(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap()
    }));
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "child_submit_without_receipt",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("EXM_RECOVERY_MATRIX_ROOT", fixture.root())
        .stdout(std::fs::File::create(fixture.oracle().join("submit-child.log")).unwrap())
        .stderr(std::fs::File::create(fixture.oracle().join("submit-child.stderr")).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::select! {
            _ = server.release.wait_until_entered() => {}
            status = child.wait() => panic!("提交子进程未到副作用屏障即退出：{status:?}\n{}", std::fs::read_to_string(fixture.oracle().join("submit-child.stderr")).unwrap()),
        }
    }).await.expect("真实外部效果必须在期限内到达屏障");
    let state: Value =
        serde_json::from_slice(&std::fs::read(fixture.oracle().join("effect-state.json")).unwrap())
            .unwrap();
    assert_ne!(
        state["pid"].as_u64().unwrap(),
        u64::from(std::process::id())
    );
    let store = Store::open(fixture.oracle().join("data")).unwrap();
    let session = state["sessionId"].as_str().unwrap();
    let actions = store.list_tool_actions(session).unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].state, ActionState::Started);
    assert!(actions[0].receipt_recorded_at.is_none());
    assert_eq!(actions[0].call_id, EFFECT_CALL);
    assert!(actions[0].node.is_some(), "真实 DAG 调用必须有图节点归属");
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    // SIGKILL 不运行 ActionGuard::drop，强制留下真实 Started 边界供新进程恢复。
    child.start_kill().unwrap();
    use std::os::unix::process::ExitStatusExt;
    let killed = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(killed.signal(), Some(9));
    assert_eq!(
        store.list_tool_actions(session).unwrap()[0].state,
        ActionState::Started
    );
    server.release.release();
    (server, serving, dispatches)
}

#[tokio::test]
#[ignore = "仅由父测试在副作用屏障处强制终止"]
async fn child_submit_without_receipt() {
    let root = child_root();
    let core = Core::with_config(effect_config(&root)).unwrap();
    core.registry()
        .create_group(Some("matrix-group".into()), "故障矩阵组", "本地确定性夹具")
        .unwrap();
    for (identifier, tier) in [
        ("matrix-supervisor", "orchestrator"),
        ("matrix-agent", "unit"),
    ] {
        core.registry().upsert_agent("matrix-group", serde_json::from_value(json!({
            "name":identifier,"identifier":identifier,"domain":"implementation", "tier":tier,
            "description":"本地故障矩阵执行体", "capabilities":["本地验收"], "tools":["read"], "promptFile":""
        })).unwrap(), None).unwrap();
    }
    core.registry()
        .set_primary("matrix-group", "matrix-supervisor")
        .unwrap();
    core.registry().set_active_group("matrix-group").unwrap();
    core.registry().set_active_single(None).unwrap();
    let session = core.create_session("提交后回执前强制终止").unwrap();
    std::fs::write(
        root.join("oracle/effect-state.json"),
        serde_json::to_vec(&json!({
            "sessionId":session.id, "pid":std::process::id()
        }))
        .unwrap(),
    )
    .unwrap();
    let result = core
        .chat(&session.id, "只提交一次本地夹具，并取得真实回执")
        .await;
    panic!("副作用回执屏障释放前不应完成：{result:?}");
}

fn report(summary: &str) -> SyncReport {
    serde_json::from_value(json!({
        "sourceAgent": "matrix-agent",
        "taskNodeId": "T1",
        "status": "done",
        "statements": [{"tag":"报告", "text":summary}],
        "summary": summary,
        "evidence": [],
        "risks": [],
        "blockers": [],
        "confidence": 0.9
    }))
    .expect("故障矩阵报告夹具必须符合 SyncReport")
}

fn matrix_agent(root: &Path) -> AgentDefinition {
    let agents = root.join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(agents.join("matrix.md"), "这是隔离故障矩阵执行体。\n").unwrap();
    serde_json::from_value(json!({
        "name": "故障矩阵执行体",
        "identifier": "matrix-agent",
        "domain": "implementation",
        "tier": "unit",
        "description": "8.6 隔离执行体",
        "capabilities": ["编码"],
        "tools": ["filesystem"],
        "promptFile": agents.join("matrix.md").display().to_string()
    }))
    .unwrap()
}

fn matrix_order(max_steps: usize) -> DispatchOrder {
    DispatchOrder {
        task_node_id: "T1".into(),
        objective: "在故障矩阵中完成一次受控操作".into(),
        acceptance: vec![],
        boundary: DispatchBoundary {
            in_scope: vec![],
            forbidden: vec![],
        },
        inputs: vec![DispatchInput {
            ref_id: "fixture".into(),
            kind: "testFixture".into(),
            summary: "本地隔离夹具".into(),
        }],
        tool_allowlist: vec![ToolName::Filesystem],
        constraints: DispatchConstraints {
            max_steps: max_steps.try_into().expect("测试步数应适合 u32"),
            timeout_ms: 0,
        },
        report_format: "SyncReport".into(),
        model_selection: None,
    }
}

fn runtime_for(root: &Path, provider: Arc<dyn LlmProvider>) -> AgentRuntime {
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let store = Arc::new(Store::open(root.join("data")).unwrap());
    let registry = Arc::new(LocalRegistry::new(root.join("agents")).unwrap());
    let (events, _) = tokio::sync::broadcast::channel(32);
    let gateway = Arc::new(
        ToolGateway::new(
            &project,
            store,
            registry.clone(),
            events,
            SecurityConfig::default(),
        )
        .with_sandbox(SandboxConfig {
            mode: "off".into(),
            ..Default::default()
        }),
    );
    AgentRuntime::new(registry, provider, gateway, "recovery-matrix-model")
}

fn response(calls: Vec<ToolCall>) -> ChatResponse {
    ChatResponse {
        content: String::new(),
        reasoning: String::new(),
        prompt_tokens: 11,
        completion_tokens: 7,
        tool_calls: calls,
    }
}

struct LateModelProvider {
    barrier: FaultBarrier,
    responses: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl LlmProvider for LateModelProvider {
    fn name(&self) -> &'static str {
        "recovery-matrix-late-model"
    }

    async fn chat(&self, _request: ChatRequest) -> anyhow::Result<ChatResponse> {
        anyhow::bail!("故障矩阵只使用流式模型夹具")
    }

    async fn stream(
        &self,
        _request: ChatRequest,
        _tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        // 模拟不随客户端取消而停止的远端模型：响应生产独立于运行时等待。
        let barrier = self.barrier.clone();
        let responses = self.responses.clone();
        Ok(tokio::spawn(async move {
            barrier.arrive_and_wait().await;
            responses.fetch_add(1, Ordering::SeqCst);
            response(vec![ToolCall {
                id: "late-model-write".into(),
                name: "filesystem".into(),
                arguments: json!({
                    "op": "write",
                    "path": "late-response-must-not-write.txt",
                    "content": "late response"
                }),
            }])
        })
        .await?)
    }
}

struct EndlessToolProvider {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmProvider for EndlessToolProvider {
    fn name(&self) -> &'static str {
        "recovery-matrix-budget"
    }

    async fn chat(&self, _request: ChatRequest) -> anyhow::Result<ChatResponse> {
        anyhow::bail!("故障矩阵只使用流式模型夹具")
    }

    async fn stream(
        &self,
        request: ChatRequest,
        _tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 1 {
            assert!(request.tools.is_empty(), "预算耗尽后只能无工具收束");
        }
        Ok(response(vec![ToolCall {
            id: format!("budget-write-{call}"),
            name: "filesystem".into(),
            arguments: json!({
                "op":"write",
                "path": if call == 0 { "budget-first.txt" } else { "budget-over-limit.txt" },
                "content":"only allowed within budget"
            }),
        }]))
    }
}

async fn late_model_response_case(root: &Path) -> Value {
    let barrier = FaultBarrier::new();
    let responses = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(LateModelProvider {
        barrier: barrier.clone(),
        responses: responses.clone(),
    });
    let runtime = runtime_for(root, provider.clone());
    let definition = matrix_agent(root);
    let order = matrix_order(4);
    let session = "matrix-late-response";
    let chain = exm_core::provider::ModelChain {
        candidates: vec![(String::new(), provider, "late-fixture".into())],
        failover: Arc::new(FailoverState::default()),
    };
    let project = root.join("project");
    exm_core::round_trace::begin(session);
    let mut task = tokio::spawn(async move {
        runtime
            .execute(
                &definition,
                &order,
                chain,
                session,
                session,
                false,
                ToolScope::Computer,
                |_| {},
            )
            .await
    });
    tokio::select! {
        _ = barrier.wait_until_entered() => {}
        result = &mut task => panic!("模型未进入屏障前运行时已返回：{result:?}"),
    }
    assert!(exm_core::round_trace::request_cancel(session));
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("停止必须先于远端响应释放而收敛")
        .unwrap();
    barrier.release();
    tokio::time::timeout(Duration::from_secs(2), async {
        while responses.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("已取消等待后，远端夹具仍必须产生真实迟到响应");
    exm_core::round_trace::end(session);
    assert!(result.is_err(), "停止后的迟到模型响应不得生成完成报告");
    assert!(
        result.unwrap_err().to_string().contains("已被用户停止"),
        "迟到响应必须保留取消原因"
    );
    let path = project.join("late-response-must-not-write.txt");
    assert!(!path.exists(), "迟到工具调用不得产生写副作用");
    json!({"error":"cancelled", "pathAbsent":!path.exists(), "lateResponses":responses.load(Ordering::SeqCst)})
}

async fn budget_exhaustion_case(root: &Path) -> Value {
    let provider = Arc::new(EndlessToolProvider {
        calls: AtomicUsize::new(0),
    });
    let runtime = runtime_for(root, provider.clone());
    let definition = matrix_agent(root);
    let order = matrix_order(1);
    let session = "matrix-budget-exhausted";
    let chain = exm_core::provider::ModelChain {
        candidates: vec![(String::new(), provider.clone(), "budget-fixture".into())],
        failover: Arc::new(FailoverState::default()),
    };
    exm_core::round_trace::begin(session);
    let result = runtime
        .execute(
            &definition,
            &order,
            chain,
            session,
            session,
            false,
            ToolScope::Computer,
            |_| {},
        )
        .await
        .expect("预算耗尽应回流受阻报告，而不是把运行时错误伪装成完成");
    exm_core::round_trace::end(session);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        2,
        "只允许一轮执行和一轮无工具收束"
    );
    assert_eq!(result.status, SyncStatus::Blocked);
    assert!(result.summary.contains("步数预算耗尽"));
    assert!(result
        .blockers
        .iter()
        .any(|blocker| blocker.reason.contains("预算")));
    assert!(root.join("project/budget-first.txt").is_file());
    assert!(!root.join("project/budget-over-limit.txt").exists());
    Store::open(root.join("data"))
        .unwrap()
        .add_sync_report_scoped(session, "budget-run", &result)
        .unwrap();
    json!({
        "status": result.status.label(),
        "summary": result.summary,
        "blockers": result.blockers.len()
    })
}

async fn approval_stop_case(root: &Path) -> Value {
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let mut cfg = ExmConfig::load(root);
    cfg.workspace_root = project.clone();
    cfg.data_dir = root.join("data");
    cfg.agents_dir = root.join("agents");
    cfg.use_mock = true;
    cfg.memory_enabled = false;
    cfg.security.exec_approval = "always".into();
    cfg.security.approval_wait_secs = 30;
    let core = Arc::new(Core::with_config(cfg).unwrap());
    core.attach_session_grant_probe();
    let session = core.create_session("故障矩阵待审批").unwrap();
    let session_id = session.id.clone();
    let command = "rm -f approval-stop-must-survive.txt";
    let protected = project.join("approval-stop-must-survive.txt");
    std::fs::write(&protected, "must survive cancellation").unwrap();
    exm_core::round_trace::begin(&session_id);
    let running_core = core.clone();
    let running_session = session_id.clone();
    let mut pending_call = tokio::spawn(async move {
        running_core
            .orchestrator()
            .tools
            .execute(
                "matrix-agent",
                &running_session,
                &[ToolName::Terminal],
                ToolName::Terminal,
                &json!({"command":command, "background":false}),
            )
            .await
    });
    let approval = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if pending_call.is_finished() {
                let result = (&mut pending_call).await.unwrap();
                panic!("待审批调用提前返回：{} {:?}", result.output, result.error);
            }
            if let Some(request) = core
                .approval_list(Some("pending"), 20)
                .unwrap()
                .into_iter()
                .find(|request| request.session_id == session_id)
            {
                break request;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("待审批故障必须先持久化审批单");
    assert_eq!(core.stop_session(&session_id).unwrap(), 0);
    let blocked = pending_call.await.unwrap();
    assert!(!blocked.ok);
    assert!(blocked.error.unwrap_or_default().contains("未执行"));
    assert!(core.approval_decide(&approval.id, true).await.is_err());
    let stored = core.approval_get(&approval.id).unwrap().unwrap();
    assert_eq!(stored.status, "cancelled");
    exm_core::round_trace::end(&session_id);
    assert!(protected.is_file());
    json!({
        "sessionId": session_id,
        "approvalId": stored.id,
        "status": stored.status,
        "lateApprovalRejected": true,
        "pathPresent": protected.is_file()
    })
}

async fn partial_download_case(fixture: &IsolatedProject) -> Value {
    let executable = find_browser("").expect("故障矩阵需要 Chromium");
    let web = BrowserFixture::spawn().await.unwrap();
    let workspace = fixture.root().join("partial-download");
    std::fs::create_dir_all(workspace.join("downloads")).unwrap();
    let config = BrowserConfig {
        executable: executable.display().to_string(),
        headless: true,
        timeout_secs: 10,
        sandbox: "unsafe-no-sandbox".into(),
        ..BrowserConfig::default()
    };
    let mut browser = BrowserSession::launch(&config, &workspace).await.unwrap();
    browser.navigate(&web.endpoint()).await.unwrap();
    browser
        .wait_for_selector("#task-form", Duration::from_secs(2))
        .await
        .unwrap();
    browser
        .download_action("prepare", None, None, Duration::ZERO)
        .await
        .unwrap();
    let link = browser
        .locate_element(None, None, None, Some("#slow-download"), None)
        .await
        .unwrap();
    browser
        .click_element(link["ref"].as_str().unwrap())
        .await
        .unwrap();
    let active = browser
        .download_action("wait", None, None, Duration::from_millis(500))
        .await
        .unwrap();
    assert_eq!(active["state"], "inProgress", "慢下载必须真实进入部分状态");
    let received = active["receivedBytes"].as_u64().unwrap_or_default();
    assert!(received > 0);
    let download_id = active["downloadId"].as_str().unwrap().to_string();
    let canceled = browser
        .download_action("cancel", Some(&download_id), None, Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(canceled["state"], "canceled", "部分下载取消必须有明确终态");
    assert_eq!(canceled["path"], Value::Null);
    assert_eq!(canceled["sha256"], Value::Null);
    let path = workspace.join("downloads/slow.bin");
    assert!(!path.exists(), "未完成下载不得成为可交付产物");
    let downloads = web.snapshot().downloads;
    browser.shutdown().unwrap();
    web.finish().await.unwrap();
    json!({"progress":active, "result":canceled, "serverDownloads":downloads})
}

fn seed_reopened_state(fixture: &IsolatedProject) {
    let data = fixture.oracle().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let store = Store::open(&data).unwrap();
    // SQLite 是独立实现；不能把 Core 的 FsDb 回读冒充 SQLite 验收。
    let sqlite = SqliteStore::open(fixture.oracle().join("sqlite")).unwrap();
    for (session, execution, summary) in SCOPED_REPORTS {
        let report = report(summary);
        store
            .add_sync_report_scoped(session, execution, &report)
            .unwrap();
        sqlite
            .add_sync_report_scoped(session, execution, &report)
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 故障矩阵_迟到审批预算下载外部效果在新进程重开后不串轨不重放() {
    let fixture = IsolatedProject::new("recovery-failure-matrix");
    std::fs::write(
        fixture.project().join("recovery-readable.txt"),
        "SAFE-RECOVERY-READ",
    )
    .unwrap();
    seed_reopened_state(&fixture);
    let (effect_server, serving, dispatches) = start_external_effect_case(&fixture).await;

    let late_root = fixture.root().join("late-runtime");
    let budget_root = fixture.root().join("budget-runtime");
    let late = tokio::time::timeout(
        Duration::from_secs(10),
        late_model_response_case(&late_root),
    )
    .await
    .expect("迟到响应夹具超时");
    let budget = tokio::time::timeout(
        Duration::from_secs(10),
        budget_exhaustion_case(&budget_root),
    )
    .await
    .expect("预算夹具超时");
    let approval = tokio::time::timeout(
        Duration::from_secs(10),
        approval_stop_case(&fixture.root().join("approval-runtime")),
    )
    .await
    .expect("审批夹具超时");
    let partial = tokio::time::timeout(Duration::from_secs(20), partial_download_case(&fixture))
        .await
        .expect("部分下载夹具超时");
    let matrix = json!({"late":late, "budget":budget, "approval":approval, "partial":partial});
    std::fs::write(
        fixture.oracle().join("matrix-results.json"),
        serde_json::to_vec_pretty(&matrix).unwrap(),
    )
    .unwrap();
    println!("六类故障已执行；提交子进程已在回执前强制终止，开始独立新进程回读");

    let child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "child_reopen_and_verify",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("EXM_RECOVERY_MATRIX_ROOT", fixture.root())
        .kill_on_drop(true)
        .output();
    let child = tokio::time::timeout(Duration::from_secs(30), child)
        .await
        .expect("子进程恢复必须有界")
        .expect("启动新进程恢复验收失败");
    assert!(
        child.status.success(),
        "新进程恢复验收失败：{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    println!("{}", String::from_utf8_lossy(&child.stdout));
    assert!(
        fixture.root().join("oracle/child-reopen-ok.json").is_file(),
        "子进程必须写出独立核验回执"
    );
    assert_eq!(
        effect_server.requests.load(Ordering::SeqCst),
        1,
        "新进程恢复不得重复外部提交"
    );
    assert_eq!(
        dispatches.load(Ordering::SeqCst),
        1,
        "待核验节点不得再次请求执行模型"
    );
    drop(serving);
}

#[tokio::test]
#[ignore = "仅由父测试在独立新进程中重新打开存储"]
async fn child_reopen_and_verify() {
    let root = child_root();
    let oracle = root.join("oracle");
    let data = oracle.join("data");
    let store = Store::open(&data).unwrap();
    let state: Value =
        serde_json::from_slice(&std::fs::read(oracle.join("effect-state.json")).unwrap()).unwrap();
    let action_session = state["sessionId"].as_str().unwrap();
    assert_ne!(
        state["pid"].as_u64().unwrap(),
        u64::from(std::process::id())
    );

    // 同名 T1 必须用完整 session/execution/node 三元组读取，不能取最后写入者。
    let sqlite_root = oracle.join("sqlite");
    let sqlite = SqliteStore::open(&sqlite_root).unwrap();
    for (session, execution, summary) in SCOPED_REPORTS {
        assert_eq!(
            store
                .sync_report_of_node_scoped(session, execution, "T1")
                .unwrap()
                .unwrap()
                .summary,
            summary
        );
        assert_eq!(
            sqlite
                .sync_report_of_node_scoped(session, execution, "T1")
                .unwrap()
                .unwrap()
                .summary,
            summary
        );
    }
    for (session, execution, node) in [
        ("same-session-a", "wrong-run", "T1"),
        ("wrong-session", "run-1", "T1"),
        ("same-session-a", "run-1", "wrong-node"),
    ] {
        assert!(store
            .sync_report_of_node_scoped(session, execution, node)
            .unwrap()
            .is_none());
        assert!(sqlite
            .sync_report_of_node_scoped(session, execution, node)
            .unwrap()
            .is_none());
    }
    let integrity: String = rusqlite::Connection::open(sqlite_root.join("store.sqlite"))
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");

    let interrupted = store.latest_graph(action_session).unwrap().unwrap();
    assert_eq!(interrupted.nodes.len(), 1);
    assert!(!interrupted.nodes[0].status.is_terminal());
    let core = Core::with_config(effect_config(&root)).unwrap();
    assert_eq!(core.resume_interrupted().await, 1);
    let actions = core.store.list_tool_actions(action_session).unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].state, ActionState::Interrupted);
    assert_eq!(actions[0].effect, ActionEffect::MayWrite);
    assert_eq!(actions[0].call_id, EFFECT_CALL);
    assert_eq!(actions[0].tool, EFFECT_TOOL);
    assert!(actions[0].receipt_recorded_at.is_none());
    assert!(actions[0].result_ok.is_none());
    assert!(actions[0].requires_verification);
    assert!(actions[0]
        .verification_action
        .as_deref()
        .unwrap_or_default()
        .contains("不自动重放"));

    let binding = actions[0].node.as_ref().unwrap();
    let graph = core.store.latest_graph(action_session).unwrap().unwrap();
    assert_eq!(binding.session_id, action_session);
    assert_eq!(binding.graph_id, interrupted.id);
    assert_eq!(binding.node_id, "T1");
    assert_eq!(graph.nodes.len(), 1);
    assert_eq!(graph.tool_scope, interrupted.tool_scope);
    assert_eq!(
        graph.nodes[0].execution_id,
        interrupted.nodes[0].execution_id
    );
    assert_eq!(
        graph.nodes[0].status,
        TaskStatus::Blocked,
        "未知提交效果不得被恢复成完成"
    );
    assert!(core
        .store
        .sync_report_of_node_scoped(action_session, &binding.execution_id, "T1")
        .unwrap()
        .is_none());
    assert_eq!(core.resume_interrupted().await, 0, "重复恢复也不能再次派发");
    let safe_read = core
        .orchestrator()
        .tools
        .execute(
            "matrix-agent",
            action_session,
            &[ToolName::Read],
            ToolName::Read,
            &json!({"path":"recovery-readable.txt"}),
        )
        .await;
    assert!(
        safe_read.ok && safe_read.output.contains("SAFE-RECOVERY-READ"),
        "恢复后仍允许安全读取现有证据"
    );
    assert_eq!(
        std::fs::read_to_string(oracle.join("submission-count")).unwrap(),
        "1"
    );

    let matrix: Value =
        serde_json::from_slice(&std::fs::read(oracle.join("matrix-results.json")).unwrap())
            .unwrap();
    assert_eq!(matrix["late"]["error"], "cancelled");
    assert_eq!(matrix["late"]["pathAbsent"], true);
    assert_eq!(matrix["late"]["lateResponses"], 1);
    assert!(!root
        .join("late-runtime/project/late-response-must-not-write.txt")
        .exists());
    assert!(Store::open(root.join("late-runtime/data"))
        .unwrap()
        .list_tool_actions("matrix-late-response")
        .unwrap()
        .is_empty());
    assert_eq!(matrix["approval"]["status"], "cancelled");
    assert_eq!(matrix["approval"]["lateApprovalRejected"], true);
    assert_eq!(matrix["approval"]["pathPresent"], true);
    let approval_root = root.join("approval-runtime");
    let mut cfg = ExmConfig::load(&approval_root);
    cfg.workspace_root = approval_root.join("project");
    cfg.data_dir = approval_root.join("data");
    cfg.agents_dir = approval_root.join("agents");
    cfg.use_mock = true;
    cfg.memory_enabled = false;
    let approvals = Core::with_config(cfg).unwrap();
    let approval_id = matrix["approval"]["approvalId"].as_str().unwrap();
    assert_eq!(
        approvals.approval_get(approval_id).unwrap().unwrap().status,
        "cancelled"
    );
    assert!(
        approvals.approval_decide(approval_id, true).await.is_err(),
        "重启后取消的审批仍不能执行"
    );
    assert!(approval_root
        .join("project/approval-stop-must-survive.txt")
        .is_file());
    assert_eq!(matrix["budget"]["status"], "blocked");
    assert!(matrix["budget"]["summary"]
        .as_str()
        .unwrap()
        .contains("步数预算耗尽"));
    let budget_store = Store::open(root.join("budget-runtime/data")).unwrap();
    let budget = budget_store
        .sync_report_of_node_scoped("matrix-budget-exhausted", "budget-run", "T1")
        .unwrap()
        .unwrap();
    assert_eq!(budget.status, SyncStatus::Blocked);
    assert!(budget.summary.contains("步数预算耗尽") && !budget.blockers.is_empty());
    assert!(budget
        .evidence
        .iter()
        .any(|evidence| evidence.reference.ends_with("/tool:budget-write-0")));
    assert!(!budget
        .evidence
        .iter()
        .any(|evidence| evidence.reference.ends_with("/tool:budget-write-1")));
    assert!(root
        .join("budget-runtime/project/budget-first.txt")
        .is_file());
    assert!(!root
        .join("budget-runtime/project/budget-over-limit.txt")
        .exists());
    assert_eq!(matrix["partial"]["progress"]["state"], "inProgress");
    assert!(
        matrix["partial"]["progress"]["receivedBytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(matrix["partial"]["result"]["state"], "canceled");
    assert_eq!(matrix["partial"]["result"]["path"], Value::Null);
    assert_eq!(matrix["partial"]["result"]["sha256"], Value::Null);
    assert_eq!(matrix["partial"]["serverDownloads"], 1);
    assert!(!root.join("partial-download/downloads/slow.bin").exists());
    assert!(core
        .store
        .outbox_snapshot(action_session)
        .unwrap()
        .is_empty());

    println!("新进程核验通过：FsDb/SQLite 同名 T1 隔离、迟到响应无写入、取消审批不回放、预算受阻、部分下载无产物、未知外部效果不重放");
    std::fs::write(
        oracle.join("child-reopen-ok.json"),
        b"{\"reopened\":true}\n",
    )
    .unwrap();
}
