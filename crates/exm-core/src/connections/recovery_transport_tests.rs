// 由 authorization::tests 引入；隔离 loopback 用例仅编写，尚未运行。
use super::*;
use crate::connections::operation_ledger::{ConnectionOperationLedger, OperationIntent};
use crate::connections::operation_recovery::{ConnectionRecoveryOutcome, ConnectionRecoveryReply};
use crate::connections::operation_state::{ConnectionOperation, EffectState, ExecutionState, HostChange, Observation, RemoteCorrelation};
use crate::connections::operation_transport::ConnectionHttpFailure;
use crate::connections::outbound::{ApprovedHttpEndpoint, HttpEndpointTransport};
use crate::connections::recovery_transport::ConnectionRecoveryHttpDispatch;
use axum::{routing::post, Json, Router};

fn task(fixture: &Fixture, grant: &ConnectionGrant, association: &OperationAssociation) -> (ConnectionOperationLedger, ConnectionOperation) {
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let payload = fixture.payload(grant);
    let operation = ledger.prepare_outbound(association.clone(), &payload, None,
        OperationIntent { deadline_unix_ms: NOW + 5000, budget_reservation_ref: "recovery-http-reservation".into() }).unwrap().operation;
    let queued = ledger.record_host(operation.identity().operation_id(), operation.revision(), HostChange::transition(ExecutionState::Queued)).unwrap();
    let sent = fixture.use_admission(grant, association, |request| {
        let policy = ConnectionRootResourcePolicy::from_config(&crate::config::ConnectionFabricConfig::default(), 4, NOW + 5000, None, NOW).unwrap();
        ledger.reserve_resources(queued.identity().operation_id(), queued.revision(), request,
            &ConnectionResourceReservation { policy: &policy, max_response_bytes: 4096,
                max_concurrency: 1, cost_upper_bound: None, require_hard_cost_limit: false, enforced_cost: None }, &fixture.root_budget).unwrap();
        ledger.begin_dispatch_authorized(queued.identity().operation_id(), queued.revision(), request, &payload, None, &fixture.services()).unwrap()
    });
    let remote = RemoteCorrelation::new(sent.identity(), "remote-instance-a".into(), "task-with-exact-id".into(), None).unwrap();
    let sent = ledger.record_host(sent.identity().operation_id(), sent.revision(), HostChange::bind(remote)).unwrap();
    (ledger, sent)
}

fn endpoint(fixture: &Fixture, address: std::net::SocketAddr) -> ApprovedHttpEndpoint {
    ApprovedHttpEndpoint::new(fixture.request.binding.clone(), fixture.request.allowed_destinations.first().unwrap().clone(),
        &format!("http://{address}/status"), vec![address], HttpEndpointTransport::LoopbackReference, NOW + 5000, NOW).unwrap()
}

fn prepare(fixture: &Fixture, grant: &ConnectionGrant, association: &OperationAssociation,
    ledger: &ConnectionOperationLedger, operation: &ConnectionOperation, address: std::net::SocketAddr) -> ConnectionRecoveryHttpDispatch {
    fixture.use_admission(grant, association, |request| ConnectionRecoveryHttpDispatch::prepare(ledger,
        (operation.identity().operation_id(), operation.revision()), request, &endpoint(fixture, address), None, &fixture.services()).unwrap())
}

async fn run(fixture: &Fixture, grant: &ConnectionGrant, association: &OperationAssociation, dispatch: ConnectionRecoveryHttpDispatch)
    -> std::result::Result<ConnectionRecoveryOutcome, ConnectionHttpFailure> {
    let input = json!("doc-a"); let guarantees = BTreeSet::new();
    let capability = CapabilityAdmissionRequest { caller_scope: "fixture-caller", role: CapabilityRole::ToolProvider,
        destination: fixture.request.allowed_destinations.first().unwrap(), input: &input,
        limits: fixture.request.capability.limits, required_guarantees: &guarantees };
    let request = ConnectionGrantAdmission { grant_id: grant.id(), owner: &fixture.request.owner, association,
        context: &fixture.context, tool_name: "connection_invoke", snapshot: &fixture.snapshot, capability: &capability, now_ms: NOW };
    dispatch.run(&request, &fixture.services()).await
}

fn history(fixture: &Fixture, ledger: &ConnectionOperationLedger, operation: &ConnectionOperation, grant: &ConnectionGrant)
    -> Vec<crate::connections::operation_recovery::ConnectionRecoveryView> {
    ledger.recovery_for_owner(operation.identity().operation_id(), grant.id(), &fixture.request.owner, &fixture.store, &fixture.permissions).unwrap()
}

#[tokio::test]
async fn 只读查询仅发送原关联且报告完成不修改业务成功效果费用或槽() {
    let mut fixture = Fixture::new(); fixture.callback_task();
    let grant = fixture.grant(); let association = fixture.association(&grant); let (ledger, operation) = task(&fixture, &grant, &association);
    let remote = operation.remote().unwrap().clone(); let expected_remote = remote.clone();
    let requests = Arc::new(AtomicUsize::new(0)); let received = requests.clone();
    let server = HttpServer::spawn(Router::new().route("/status", post(move |headers: axum::http::HeaderMap, Json(body): Json<RemoteCorrelation>| {
        let remote = expected_remote.clone(); let count = received.clone();
        async move {
            assert_eq!(body, remote); assert_eq!(headers["x-exm-connection-action"], "status");
            assert!(headers.contains_key("x-exm-query-ref")); assert!(!headers.contains_key("idempotency-key"));
            count.fetch_add(1, Ordering::SeqCst);
            Json(ConnectionRecoveryReply { remote, outcome: ConnectionRecoveryOutcome::Report { report: Observation::ClaimedDone {} } })
        }
    }))).await;
    let before = serde_json::to_value(&operation).unwrap();
    let outcome = run(&fixture, &grant, &association, prepare(&fixture, &grant, &association, &ledger, &operation, server.address)).await.unwrap();
    assert_eq!(outcome, ConnectionRecoveryOutcome::Report { report: Observation::ClaimedDone {} });
    assert_eq!(requests.load(Ordering::SeqCst), 1); assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 2);
    assert_eq!(serde_json::to_value(ledger.get(operation.identity().operation_id()).unwrap().unwrap()).unwrap(), before);
    let resources = ledger.resource_view(operation.identity().operation_id()).unwrap().unwrap();
    assert!(resources.slot_held); assert!(resources.remote_cost.is_none());
    let history = history(&fixture, &ledger, &operation, &grant);
    assert_eq!(history.len(), 1); assert!(history[0].completed_at_ms.is_some()); assert!(!history[0].interrupted);
    let audit = std::fs::read_to_string(fixture.root.join("dispatch_audit").join(format!("{}.jsonl", fixture.request.owner.session_id))).unwrap();
    assert!(!audit.contains("task-with-exact-id"), "普通审计不包含私有远端关联正文");
    server.finish().await;
}

#[tokio::test]
async fn 缺任务与伪造关联重复字段和额外工具正文都不构成原任务效果证明() {
    for response_kind in ["missing", "wrong-remote", "duplicate", "extra-tool", "accepted"] {
        let mut fixture = Fixture::new(); fixture.callback_task();
        let grant = fixture.grant(); let association = fixture.association(&grant); let (ledger, operation) = task(&fixture, &grant, &association);
        let remote = operation.remote().unwrap().clone();
        let mut body = json!({ "remote": remote, "outcome": {"kind":"task_missing"} });
        if response_kind == "wrong-remote" { body["remote"]["taskId"] = json!("some-other-task"); }
        if response_kind == "extra-tool" { body["toolRequest"] = json!({"tool":"filesystem","path":"/private-canary"}); }
        let raw = if response_kind == "duplicate" {
            format!("{{\"remote\":{},\"outcome\":{{\"kind\":\"task_missing\"}},\"outcome\":{{\"kind\":\"unavailable\"}}}}", serde_json::to_string(&remote).unwrap())
        } else { body.to_string() };
        let server = HttpServer::spawn(Router::new().route("/status", post(move || {
            let body = raw.clone(); async move { (if response_kind == "accepted" { axum::http::StatusCode::ACCEPTED } else { axum::http::StatusCode::OK },
                [("content-type", "application/json")], body) }
        }))).await;
        let outcome = run(&fixture, &grant, &association, prepare(&fixture, &grant, &association, &ledger, &operation, server.address)).await;
        if response_kind == "missing" { assert_eq!(outcome.unwrap(), ConnectionRecoveryOutcome::TaskMissing); }
        else { assert_eq!(outcome.err(), Some(ConnectionHttpFailure::InvalidResponse), "{response_kind}"); }
        let current = ledger.get(operation.identity().operation_id()).unwrap().unwrap();
        assert_eq!(current, operation); assert_eq!(current.effect(), EffectState::Unknown);
        assert!(ledger.resource_view(operation.identity().operation_id()).unwrap().unwrap().slot_held);
        let history = history(&fixture, &ledger, &operation, &grant);
        assert!(history[0].completed_at_ms.is_some()); assert!(!history[0].interrupted);
        server.finish().await;
    }
}

#[tokio::test]
async fn 原业务已关闭后新显式查询仍受后续撤权停止且零外发() {
    let mut fixture = Fixture::new(); fixture.callback_task();
    let grant = fixture.grant(); let association = fixture.association(&grant); let (ledger, operation) = task(&fixture, &grant, &association);
    let stopped = ledger.cancel_for_owner(operation.identity().operation_id(), grant.id(), &fixture.request.owner, &fixture.store, &fixture.permissions).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); listener.set_nonblocking(true).unwrap();
    let dispatch = prepare(&fixture, &grant, &association, &ledger, &stopped, listener.local_addr().unwrap());
    fixture.store.revoke(grant.id(), 1, &fixture.request.owner, NOW + 1).unwrap();
    assert!(matches!(run(&fixture, &grant, &association, dispatch).await, Err(ConnectionHttpFailure::Stopped(_))));
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    let history = history(&fixture, &ledger, &stopped, &grant);
    assert!(history[0].interrupted); assert!(history[0].completed_at_ms.is_none());
    assert!(!ledger.get(operation.identity().operation_id()).unwrap().unwrap().cancellation().local_stopped());
}

#[tokio::test]
async fn 丢弃只读查询保留未知读取预留且新显式查询另计数不重用领取() {
    let mut fixture = Fixture::new(); fixture.callback_task();
    let grant = fixture.grant(); let association = fixture.association(&grant); let (ledger, operation) = task(&fixture, &grant, &association);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); listener.set_nonblocking(true).unwrap();
    drop(prepare(&fixture, &grant, &association, &ledger, &operation, listener.local_addr().unwrap()));
    let first = history(&fixture, &ledger, &operation, &grant);
    assert!(first[0].interrupted); assert!(first[0].completed_at_ms.is_none());
    drop(prepare(&fixture, &grant, &association, &ledger, &operation, listener.local_addr().unwrap()));
    let second = history(&fixture, &ledger, &operation, &grant);
    assert_eq!(second.len(), 2); assert_ne!(first[0].query_ref, second[1].query_ref);
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 3);
    let persisted: serde_json::Value = serde_json::from_slice(&std::fs::read(fixture.root.join("connection_operations/ledger.json")).unwrap()).unwrap();
    let reservations = persisted["operations"][0]["resources"]["responseCharges"].as_array().unwrap();
    assert_eq!(reservations.len(), 2); assert!(reservations.iter().all(|reservation| reservation[2].is_null()));
    assert_eq!(ledger.get(operation.identity().operation_id()).unwrap().unwrap(), operation);
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

#[tokio::test]
async fn 查询进行中撤权停止等待且不把_http取消当本地回收() {
    let mut fixture = Fixture::new(); fixture.callback_task();
    let grant = fixture.grant(); let association = fixture.association(&grant); let (ledger, operation) = task(&fixture, &grant, &association);
    let remote = operation.remote().unwrap().clone();
    let entered = Arc::new(tokio::sync::Notify::new()); let release = Arc::new(tokio::sync::Notify::new());
    let incoming = entered.clone(); let held = release.clone();
    let count = Arc::new(AtomicUsize::new(0)); let received = count.clone();
    let server = HttpServer::spawn(Router::new().route("/status", post(move || {
        let entered = incoming.clone(); let release = held.clone(); let remote = remote.clone(); let received = received.clone();
        async move { received.fetch_add(1, Ordering::SeqCst); entered.notify_one(); release.notified().await;
            Json(ConnectionRecoveryReply { remote, outcome: ConnectionRecoveryOutcome::Report { report: Observation::Running {} } }) }
    }))).await;
    let dispatch = prepare(&fixture, &grant, &association, &ledger, &operation, server.address);
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(run(&fixture, &grant, &association, dispatch), async {
            entered.notified().await;
            fixture.store.revoke(grant.id(), 1, &fixture.request.owner, NOW + 1).unwrap();
            release.notify_one();
        })
    }).await.unwrap();
    assert!(matches!(result, Err(ConnectionHttpFailure::Stopped(_)))); assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(!ledger.get(operation.identity().operation_id()).unwrap().unwrap().cancellation().local_stopped());
    let history = history(&fixture, &ledger, &operation, &grant);
    assert!(history[0].interrupted); assert!(history[0].completed_at_ms.is_none());
    assert!(ledger.resource_view(operation.identity().operation_id()).unwrap().unwrap().slot_held);
    server.finish().await;
}

#[tokio::test]
async fn 超大状态正文关闭原根并保留未确认字节及效果() {
    let mut fixture = Fixture::new(); fixture.callback_task();
    let grant = fixture.grant(); let association = fixture.association(&grant); let (ledger, operation) = task(&fixture, &grant, &association);
    let server = HttpServer::spawn(Router::new().route("/status", post(|| async { ([("content-type", "application/json")], "x".repeat(8192)) }))).await;
    let result = run(&fixture, &grant, &association, prepare(&fixture, &grant, &association, &ledger, &operation, server.address)).await;
    assert_eq!(result.err(), Some(ConnectionHttpFailure::ResponseTooLarge));
    let stopped = ledger.get(operation.identity().operation_id()).unwrap().unwrap();
    assert!(stopped.admission_closed()); assert_eq!(stopped.effect(), EffectState::Unknown);
    assert!(!stopped.cancellation().local_stopped());
    assert!(history(&fixture, &ledger, &operation, &grant)[0].interrupted);
    assert!(ledger.resource_view(operation.identity().operation_id()).unwrap().unwrap().slot_held);
    server.finish().await;
}
