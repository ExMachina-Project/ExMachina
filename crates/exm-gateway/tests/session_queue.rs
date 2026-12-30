#![recursion_limit = "256"]
//! 后续任务队列 REST 面（capability-parity 3.3）：
//! 显式入队有序、CRUD 不重复执行旧文本、空闲会话保留 pending、跨会话拒绝。
use axum::body::Body;
use axum::http::{Request, StatusCode};
use exm_core::config::ExmConfig;
use std::sync::Arc;
use tower::ServiceExt;

struct Fixture {
    core: Arc<exm_core::Core>,
    app: axum::Router,
    dir: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_settings(exm_core::config::ToolCallBudget::default(), "off", 120)
    }

    fn with_budget(tool_call_budget: exm_core::config::ToolCallBudget) -> Self {
        Self::with_settings(tool_call_budget, "off", 120)
    }

    fn with_allowlisted_budget(tool_call_budget: exm_core::config::ToolCallBudget) -> Self {
        Self::with_settings_and_allowlist(tool_call_budget, "off", 120, vec!["echo".into()])
    }

    fn with_approval(exec_approval: &str, approval_wait_secs: u64) -> Self {
        Self::with_settings(
            exm_core::config::ToolCallBudget::default(),
            exec_approval,
            approval_wait_secs,
        )
    }

    fn with_settings(
        tool_call_budget: exm_core::config::ToolCallBudget,
        exec_approval: &str,
        approval_wait_secs: u64,
    ) -> Self {
        Self::with_settings_and_allowlist(
            tool_call_budget,
            exec_approval,
            approval_wait_secs,
            vec![],
        )
    }

    fn with_settings_and_allowlist(
        tool_call_budget: exm_core::config::ToolCallBudget,
        exec_approval: &str,
        approval_wait_secs: u64,
        exec_allowlist: Vec<String>,
    ) -> Self {
        let dir = std::env::temp_dir().join(format!("exm-queue-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = ExmConfig::load(&dir);
        cfg.use_mock = true;
        cfg.memory_enabled = false;
        cfg.security.auth_key = "queue-fixture".into();
        cfg.security.tool_call_budget = tool_call_budget;
        cfg.security.exec_approval = exec_approval.into();
        cfg.security.approval_wait_secs = approval_wait_secs;
        cfg.security.exec_allowlist = exec_allowlist;
        let core = Arc::new(exm_core::Core::with_config(cfg).unwrap());
        core.registry()
            .create_group(Some("queue".into()), "队列测试组", "")
            .unwrap();
        core.registry()
            .upsert_agent(
                "queue",
                exm_core::types::AgentDefinition {
                    name: "队列测试编排器".into(),
                    identifier: "queue-orchestrator".into(),
                    domain: "测试".into(),
                    tier: exm_core::types::Tier::Orchestrator,
                    description: "队列批次验收用编排器".into(),
                    capabilities: vec![],
                    tools: vec![],
                    when_to_call: String::new(),
                    link: None,
                    link_mode: Default::default(),
                    dependencies: vec![],
                    composable_with: vec![],
                    input_schema: Default::default(),
                    output_schema: Default::default(),
                    prompt_file: String::new(),
                    model_hint: None,
                    model_routing: None,
                    max_steps: None,
                },
                None,
            )
            .unwrap();
        core.registry()
            .set_primary("queue", "queue-orchestrator")
            .unwrap();
        core.registry().set_active_group("queue").unwrap();
        Self {
            app: exm_gateway::build_router(core.clone()),
            core,
            dir,
        }
    }

    async fn request(
        &self,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-auth-key", "queue-fixture");
        let request = match body {
            Some(payload) => {
                builder = builder.header("content-type", "application/json");
                builder.body(Body::from(payload.to_string())).unwrap()
            }
            None => builder.body(Body::empty()).unwrap(),
        };
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
        };
        (status, json)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn enable_single_agent(f: &Fixture, identifier: &str) {
    let single: exm_core::types::AgentDefinition = serde_json::from_value(serde_json::json!({
        "name": "队列单智能体测试",
        "identifier": identifier,
        "description": "队列工具边界测试",
        "domain": "测试",
        "tier": "unit"
    }))
    .unwrap();
    f.core
        .registry()
        .upsert_single(single, Some("直接使用工具并报告真实结果".into()))
        .unwrap();
    f.core
        .registry()
        .set_active_single(Some(identifier))
        .unwrap();
}

#[tokio::test]
async fn 三条后续指令按接收顺序入队且序号单调() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-order").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in ["第一条", "第二条", "第三条"] {
        let (status, body) = f
            .request(
                "POST",
                &base,
                Some(serde_json::json!({ "task": task, "source": "chat" })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "入队 202: {body}");
    }
    let (status, body) = f.request("GET", &base, None).await;
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let texts: Vec<&str> = items.iter().map(|t| t["task"].as_str().unwrap()).collect();
    assert_eq!(texts, vec!["第一条", "第二条", "第三条"], "接收顺序");
    let seqs: Vec<u64> = items.iter().map(|t| t["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, vec![1, 2, 3], "单调序号");
    // 回执不冒充完成：pending=true / status=queued
    assert_eq!(items[0]["status"], "queued");
    assert_eq!(items[0]["source"], "chat");
}

#[tokio::test]
async fn 编辑移除移动不重复执行旧文本() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-crud").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    let (_, added) = f
        .request("POST", &base, Some(serde_json::json!({ "task": "旧文本" })))
        .await;
    let qid = added["queueId"].as_str().unwrap().to_string();
    // 当前 revision 从列表取（回执不重复携带）
    let rev = f.request("GET", &base, None).await.1["items"][0]["revision"].as_u64();

    // 编辑：乐观锁错误 revision 拒绝
    let (status, body) = f
        .request(
            "PATCH",
            &format!("{base}/{qid}"),
            Some(serde_json::json!({ "task": "新文本", "revision": 999 })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "错误 revision 拒绝: {body}"
    );
    // 正确编辑
    let (status, body) = f
        .request(
            "PATCH",
            &format!("{base}/{qid}"),
            Some(serde_json::json!({ "task": "新文本", "revision": rev })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 列表只剩新文本；审计记录在（旧文本废弃不重放）
    let (_, list) = f.request("GET", &base, None).await;
    assert_eq!(list["items"][0]["task"], "新文本");
    assert!(!list["items"][0]["audit"].as_array().unwrap().is_empty());

    // 移动（单条钳制无实义但成功）+ 移除
    let (status, _) = f
        .request(
            "POST",
            &format!("{base}/{qid}/move"),
            Some(serde_json::json!({ "position": 1 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = f.request("DELETE", &format!("{base}/{qid}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 移除后编辑被拒绝（不复活旧文本）
    let (status, _) = f
        .request(
            "PATCH",
            &format!("{base}/{qid}"),
            Some(serde_json::json!({ "task": "复活" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, list) = f.request("GET", &base, None).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn 空闲会话入队保留pending不自动启动() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-idle").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    let (status, body) = f
        .request(
            "POST",
            &base,
            Some(serde_json::json!({ "task": "空闲任务" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["status"], "queued", "回执为排队而非执行中");
    assert_eq!(body["pending"], true);
    // 未启动轮次：会话消息区没有 assistant/unit 回复冒充执行
    let messages = f.core.store.list_messages(&session.id, 50).unwrap();
    assert!(
        messages
            .iter()
            .all(|m| m.role != exm_core::types::MessageRole::Unit),
        "空闲入队不得产生执行痕迹"
    );
}

#[tokio::test]
async fn 用户显式run授权三条任务连续推进且无需新输入() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-batch-run").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in ["批次第一条", "批次第二条", "批次第三条"] {
        let (status, _) = f
            .request("POST", &base, Some(serde_json::json!({ "task": task })))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    let (status, body) = f.request("POST", &format!("{base}/run"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "批次授权失败：{body}");
    assert_eq!(body["batch"]["taskIds"].as_array().unwrap().len(), 3);

    for _ in 0..200 {
        let items = exm_core::task_queue::list(&session.id);
        if items.iter().all(|item| item.status == "done") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let items = exm_core::task_queue::list(&session.id);
    assert!(items.iter().all(|item| item.status == "done"), "{items:?}");
    let messages = f.core.store.list_messages(&session.id, 100).unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.agent_id.as_deref() == Some("queue:auto"))
            .count(),
        3,
        "批次应在无新输入时连续执行三条"
    );
    let (_, listed) = f.request("GET", &base, None).await;
    assert_eq!(listed["batch"]["status"], "done");
}

#[tokio::test]
async fn 授权后新增项不被当前批次执行() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-batch-later-addition").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in ["授权时已存在第一项", "授权时已存在第二项"] {
        let (status, _) = f
            .request("POST", &base, Some(serde_json::json!({ "task": task })))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    let (status, body) = f.request("POST", &format!("{base}/run"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "批次授权失败：{body}");
    let (status, added) = f
        .request(
            "POST",
            &base,
            Some(serde_json::json!({ "task": "授权后新增不得被吸收" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if exm_core::task_queue::batch(&session.id).is_some_and(|batch| batch.status == "done")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("授权时已有的两项应完成");

    let items = exm_core::task_queue::list(&session.id);
    assert_eq!(items.len(), 3);
    assert!(items[..2].iter().all(|item| item.status == "done"));
    assert_eq!(items[2].id, added["queueId"].as_str().unwrap());
    assert_eq!(items[2].status, "queued");
    assert_eq!(
        exm_core::task_queue::batch(&session.id)
            .unwrap()
            .task_ids
            .len(),
        2
    );
    assert_eq!(
        f.core
            .store
            .list_messages(&session.id, 100)
            .unwrap()
            .iter()
            .filter(|message| message.agent_id.as_deref() == Some("queue:auto"))
            .count(),
        2,
        "授权后新增项不得创建自动执行消息"
    );
}

#[tokio::test]
async fn 用户显式stop批次后未执行项保持queued且查询可见() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-batch-stop").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in ["停止批次第一条", "停止批次第二条", "停止批次第三条"] {
        let (status, _) = f
            .request("POST", &base, Some(serde_json::json!({ "task": task })))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    // 先建立授权状态，再调用控制面 stop，模拟批次 runner 尚未取得运行槽
    // 的窗口；该路径也证明 stop 不会把未执行项伪报成完成。
    f.core
        .authorize_task_queue_batch(&session.id, exm_core::types::ToolScope::Tools, "test:user")
        .unwrap();
    let (status, body) = f.request("POST", &format!("{base}/stop"), None).await;
    assert_eq!(status, StatusCode::OK, "停止批次失败：{body}");
    assert_eq!(body["batch"]["status"], "stopped");

    let (status, listed) = f.request("GET", &base, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["batch"]["status"], "stopped");
    assert!(listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["status"] == "queued"));
}

#[tokio::test]
async fn 第二项运行中显式stop会取消活动项并保留第三项() {
    use std::sync::atomic::Ordering;

    let f = Fixture::new();
    let session = f.core.create_session("queue-batch-cancel-second").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in [
        "批次第一项普通完成",
        "mock-queue-batch-pause 批次第二项等待模型",
        "批次第三项不得执行",
    ] {
        let (status, _) = f
            .request("POST", &base, Some(serde_json::json!({ "task": task })))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    exm_core::provider::mock::MOCK_QUEUE_ROUND_PAUSED.store(false, Ordering::SeqCst);
    exm_core::provider::mock::MOCK_QUEUE_ROUND_HANG_ONCE.store(true, Ordering::SeqCst);
    let (status, body) = f.request("POST", &format!("{base}/run"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "批次授权失败：{body}");

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !exm_core::provider::mock::MOCK_QUEUE_ROUND_PAUSED.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("第二项模型调用应进入可停止屏障");
    let items = exm_core::task_queue::list(&session.id);
    assert_eq!(items[0].status, "done", "第一项先完成");
    assert_eq!(items[1].status, "running", "停止发生在第二项运行中");
    assert_eq!(items[2].status, "queued");

    let (status, stopped) = f.request("POST", &format!("{base}/stop"), None).await;
    assert_eq!(status, StatusCode::OK, "停止批次失败：{stopped}");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let items = exm_core::task_queue::list(&session.id);
            let batch = exm_core::task_queue::batch(&session.id);
            if items.get(1).is_some_and(|item| item.status == "cancelled")
                && batch
                    .as_ref()
                    .is_some_and(|batch| batch.status == "stopped")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("已停止的第二项应收束为 cancelled");
    let items = exm_core::task_queue::list(&session.id);
    assert_eq!(items[2].status, "queued", "第三项必须保持未执行");
    let messages = f.core.store.list_messages(&session.id, 100).unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.agent_id.as_deref() == Some("queue:auto"))
            .count(),
        2,
        "不得为第三项创建执行消息"
    );
    exm_core::provider::mock::MOCK_QUEUE_ROUND_HANG_ONCE.store(false, Ordering::SeqCst);
    exm_core::provider::mock::MOCK_QUEUE_ROUND_PAUSED.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn 批次工具预算耗尽时阻止首项派发并保留队列意图() {
    let f = Fixture::with_budget(exm_core::config::ToolCallBudget {
        per_turn: 0,
        per_session: 2,
        per_window: 0,
        window_secs: 60,
    });
    let session = f.core.create_session("queue-batch-budget").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in ["预算耗尽前等待第一项", "预算耗尽后仍保留第二项"] {
        let (status, _) = f
            .request("POST", &base, Some(serde_json::json!({ "task": task })))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let tools = f.core.orchestrator().tools.clone();
    tools.set_session_scope(&session.id, exm_core::types::ToolScope::Tools);
    tools.consume_tool_budget(&session.id).unwrap();
    let (status, body) = f.request("POST", &format!("{base}/run"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "批次授权失败：{body}");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while exm_core::task_queue::batch(&session.id).is_none_or(|batch| batch.status != "blocked")
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("预算耗尽应阻止批次推进");
    let items = exm_core::task_queue::list(&session.id);
    assert!(
        items.iter().all(|item| item.status == "queued"),
        "{items:?}"
    );
    assert!(exm_core::task_queue::batch(&session.id)
        .and_then(|batch| batch.reason)
        .is_some_and(|reason| reason.contains("预算已耗尽")));
    assert!(f
        .core
        .store
        .list_messages(&session.id, 100)
        .unwrap()
        .iter()
        .all(|message| message.agent_id.as_deref() != Some("queue:auto")));
    let (_, listed) = f.request("GET", &base, None).await;
    assert_eq!(listed["budget"]["scope"], "Tools");
    assert_eq!(listed["budget"]["sessionUsed"], 1);
}

#[tokio::test]
async fn 重复授权批次不会创建第二次执行() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-batch-duplicate").unwrap();
    exm_core::task_queue::enqueue(&session.id, "重复授权只执行一次", "queued", "").unwrap();

    let first = f
        .core
        .start_task_queue_batch(&session.id, exm_core::types::ToolScope::Tools, "test:first")
        .await
        .unwrap();
    let duplicate = f
        .core
        .start_task_queue_batch(
            &session.id,
            exm_core::types::ToolScope::Tools,
            "test:duplicate",
        )
        .await;
    assert!(
        duplicate.is_err(),
        "同一批次重复授权不得创建第二个 runner：{duplicate:?}"
    );
    assert_eq!(
        exm_core::task_queue::batch(&session.id).unwrap().batch_id,
        first.batch_id
    );

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if exm_core::task_queue::batch(&session.id).is_some_and(|batch| batch.status == "done")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("首个批次应完成");
    assert_eq!(
        f.core
            .store
            .list_messages(&session.id, 100)
            .unwrap()
            .iter()
            .filter(|message| message.agent_id.as_deref() == Some("queue:auto"))
            .count(),
        1
    );
}

#[tokio::test]
async fn 停止后重新授权不会被旧等待runner接管() {
    use std::sync::atomic::Ordering;

    let f = Fixture::with_budget(exm_core::config::ToolCallBudget {
        per_turn: 0,
        per_session: 4,
        per_window: 0,
        window_secs: 60,
    });
    let session = f.core.create_session("queue-batch-stale-runner").unwrap();
    let sid = session.id.clone();
    let core = f.core.clone();
    exm_core::provider::mock::MOCK_QUEUE_ROUND_PAUSED.store(false, Ordering::SeqCst);
    exm_core::provider::mock::MOCK_QUEUE_ROUND_HANG_ONCE.store(true, Ordering::SeqCst);
    let ordinary = tokio::spawn(async move {
        core.chat(&sid, "mock-queue-batch-pause 普通轮次先持有会话锁")
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !exm_core::provider::mock::MOCK_QUEUE_ROUND_PAUSED.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("普通轮次应先进入模型等待屏障");

    let tools = f.core.orchestrator().tools.clone();
    tools.set_session_scope(&session.id, exm_core::types::ToolScope::Computer);
    tools.consume_tool_budget(&session.id).unwrap();
    exm_core::task_queue::enqueue(&session.id, "旧 runner 不得接管的新批次任务", "queued", "")
        .unwrap();

    let old = f
        .core
        .start_task_queue_batch(&session.id, exm_core::types::ToolScope::Tools, "test:old")
        .await
        .unwrap();
    let (stopped, _) = f
        .core
        .stop_task_queue_batch(&session.id, "替换批次")
        .unwrap();
    assert_eq!(stopped.batch_id, old.batch_id);
    assert_eq!(stopped.status, "stopped");

    let replacement = f
        .core
        .start_task_queue_batch(&session.id, exm_core::types::ToolScope::Chat, "test:new")
        .await
        .unwrap();
    assert_ne!(replacement.batch_id, old.batch_id);
    assert_eq!(replacement.tool_scope, exm_core::types::ToolScope::Chat);

    ordinary.await.unwrap().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if exm_core::task_queue::batch(&session.id)
                .is_some_and(|batch| batch.status == "blocked")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("替换批次应以自己的能力范围受阻，而不是被旧 runner 完成");
    assert_eq!(exm_core::task_queue::list(&session.id)[0].status, "queued");
    assert_eq!(
        f.core
            .store
            .list_messages(&session.id, 100)
            .unwrap()
            .iter()
            .filter(|message| message.agent_id.as_deref() == Some("queue:auto"))
            .count(),
        0,
        "旧 Tools runner 不得越过替换后的 Chat 批次预算闸门"
    );
    exm_core::provider::mock::MOCK_QUEUE_ROUND_HANG_ONCE.store(false, Ordering::SeqCst);
    exm_core::provider::mock::MOCK_QUEUE_ROUND_PAUSED.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn 批次使用收窄作用域后恢复会话原作用域() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-batch-scope").unwrap();
    let tools = f.core.orchestrator().tools.clone();
    tools.set_session_scope(&session.id, exm_core::types::ToolScope::Computer);
    exm_core::task_queue::enqueue(&session.id, "作用域收窄后仍应完成", "queued", "").unwrap();

    let batch = f
        .core
        .start_task_queue_batch(&session.id, exm_core::types::ToolScope::Tools, "test:scope")
        .await
        .unwrap();
    assert_eq!(batch.tool_scope, exm_core::types::ToolScope::Tools);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if exm_core::task_queue::batch(&session.id)
                .is_some_and(|current| current.status == "done")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("收窄作用域的批次应完成");
    assert_eq!(
        tools.session_tool_scope(&session.id),
        exm_core::types::ToolScope::Computer,
        "批次结束后不得遗留临时作用域"
    );
}

#[tokio::test]
async fn 批次待审批时阻断当前项且不继续下一项() {
    let f = Fixture::with_approval("risky", 0);
    enable_single_agent(&f, "queue-approval-single");
    let session = f.core.create_session("queue-batch-approval").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in [
        "mock-queue-approval 第一项需要审批",
        "审批未决定时不得执行第二项",
    ] {
        let (status, _) = f
            .request("POST", &base, Some(serde_json::json!({ "task": task })))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    let (status, body) = f.request("POST", &format!("{base}/run"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "批次授权失败：{body}");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let items = exm_core::task_queue::list(&session.id);
            let batch = exm_core::task_queue::batch(&session.id);
            if items.first().is_some_and(|item| item.status == "blocked")
                && items.get(1).is_some_and(|item| item.status == "queued")
                && batch
                    .as_ref()
                    .is_some_and(|batch| batch.status == "blocked")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("待审批项应阻断批次");

    let items = exm_core::task_queue::list(&session.id);
    assert!(items[0]
        .note
        .as_deref()
        .is_some_and(|note| note.contains("awaiting_decision")));
    assert_eq!(
        f.core
            .store
            .list_messages(&session.id, 100)
            .unwrap()
            .iter()
            .filter(|message| message.agent_id.as_deref() == Some("queue:auto"))
            .count(),
        1,
        "审批未决时不得自动执行第二项"
    );
}

#[tokio::test]
async fn 批次连续项共享实际工具预算并在下一项前停止() {
    let f = Fixture::with_allowlisted_budget(exm_core::config::ToolCallBudget {
        per_turn: 0,
        per_session: 1,
        per_window: 0,
        window_secs: 60,
    });
    enable_single_agent(&f, "queue-budget-single");
    let session = f.core.create_session("queue-batch-shared-budget").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in ["触发工具循环 第一项", "触发工具循环 第二项"] {
        let (status, _) = f
            .request("POST", &base, Some(serde_json::json!({ "task": task })))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    let (status, body) = f.request("POST", &format!("{base}/run"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "批次授权失败：{body}");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let items = exm_core::task_queue::list(&session.id);
            let batch = exm_core::task_queue::batch(&session.id);
            if items.first().is_some_and(|item| item.status == "done")
                && items.get(1).is_some_and(|item| item.status == "queued")
                && batch
                    .as_ref()
                    .is_some_and(|batch| batch.status == "blocked")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("共享预算应在第二项派发前阻断批次");

    let (_, listed) = f.request("GET", &base, None).await;
    assert_eq!(listed["budget"]["sessionUsed"], 1);
    assert!(listed["batch"]["reason"]
        .as_str()
        .is_some_and(|reason| reason.contains("预算已耗尽")));
    assert_eq!(
        f.core
            .store
            .list_messages(&session.id, 100)
            .unwrap()
            .iter()
            .filter(|message| message.agent_id.as_deref() == Some("queue:auto"))
            .count(),
        1,
        "预算耗尽时不得派发第二项"
    );
}

#[tokio::test]
async fn 未授权队列仍只推进一项() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-legacy-single-drain").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in ["旧方式第一项", "旧方式第二项", "旧方式第三项"] {
        let (status, _) = f
            .request("POST", &base, Some(serde_json::json!({ "task": task })))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    f.core
        .chat(&session.id, "普通轮次结束后只推进一项")
        .await
        .unwrap();
    let items = exm_core::task_queue::list(&session.id);
    assert_eq!(items[0].status, "done");
    assert_eq!(items[1].status, "queued");
    assert_eq!(items[2].status, "queued");
    assert!(exm_core::task_queue::batch(&session.id).is_none());
}

#[tokio::test]
async fn 跨会话队列id操作被拒绝() {
    let f = Fixture::new();
    let session_a = f.core.create_session("queue-a").unwrap();
    let session_b = f.core.create_session("queue-b").unwrap();
    let base_a = format!("/api/sessions/{}/queue", session_a.id);
    let (_, added) = f
        .request(
            "POST",
            &base_a,
            Some(serde_json::json!({ "task": "A 的任务" })),
        )
        .await;
    let qid = added["queueId"].as_str().unwrap();
    // B 会话持 A 的 qid：查询（list 是会话级，单条无独立 GET）、编辑、删除、移动
    let base_b = format!("/api/sessions/{}/queue", session_b.id);
    let (status, _) = f
        .request(
            "PATCH",
            &format!("{base_b}/{qid}"),
            Some(serde_json::json!({ "task": "篡改" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = f.request("DELETE", &format!("{base_b}/{qid}"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = f
        .request(
            "POST",
            &format!("{base_b}/{qid}/move"),
            Some(serde_json::json!({ "position": 1 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // B 的列表不含 A 的条目（不泄漏正文）
    let (_, list_b) = f.request("GET", &base_b, None).await;
    assert_eq!(list_b["items"].as_array().unwrap().len(), 0);
    // A 的条目原样
    let (_, list_a) = f.request("GET", &base_a, None).await;
    assert_eq!(list_a["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn 清空队列与不存在会话() {
    let f = Fixture::new();
    let session = f.core.create_session("queue-clear").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    f.request("POST", &base, Some(serde_json::json!({ "task": "待清" })))
        .await;
    let (status, body) = f.request("DELETE", &base, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, list) = f.request("GET", &base, None).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 0);
    // 不存在会话 404
    let (status, _) = f.request("GET", "/api/sessions/no-such/queue", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn 队列事件落库可回放且快照完整() {
    // capability-parity 3.5：WS 重连/刷新从事件恢复队列——事件必须落库
    //（不只是广播）且 payload 带全量快照（items/running/queued），前端回放
    // 与实时同一渲染路径；「不显示虚假完成」：入队事件里 status=queued。
    let f = Fixture::new();
    let session = f.core.create_session("queue-replay").unwrap();
    let base = format!("/api/sessions/{}/queue", session.id);
    for task in ["A 任务", "B 任务"] {
        let (status, _) = f
            .request("POST", &base, Some(serde_json::json!({ "task": task })))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    // 事件库回放（与 WebUI 刷新同口径：取事件尾的 task_queue.updated）
    let evts = f.core.store.list_events(&session.id).unwrap();
    // 解包路径与 webui store 回放同构：envelope.payload = CoreEvent{type, payload}
    let snapshot = evts
        .iter()
        .rev()
        .find_map(|env| {
            let evt = env.get("payload")?.as_object()?;
            (evt.get("type").and_then(|v| v.as_str()) == Some("task_queue.updated"))
                .then(|| evt.get("payload").cloned())?
        })
        .expect("队列事件应落库（可回放）");
    let items = snapshot["items"].as_array().expect("快照带全量 items");
    assert_eq!(items.len(), 2, "快照 items 全量：{snapshot}");
    assert_eq!(snapshot["queued"].as_u64(), Some(2));
    assert_eq!(items[1]["status"], "queued", "入队事件不冒充完成");
    assert_eq!(items[1]["task"].as_str(), Some("B 任务"));
}
