// 由 authorization::tests 引入，复用仅测试的真实 grant/根预算/来源权限与 HTTP 夹具。
// 本文件尚未运行；不将这些 fixture 的允许策略接入生产服务。
use super::*;
use crate::connections::operation_ledger::{ConnectionOperationLedger, OperationIntent};
use crate::connections::operation_state::{AcceptanceState, ConnectionOperation, EffectState, ExecutionState, HostChange, OperationIdentity};
use crate::connections::operation_transport::{ConnectionHttpDispatch, ConnectionHttpResponse};
use crate::connections::outbound::{prepare_outbound, ApprovedHttpEndpoint, HttpEndpointTransport,
    OutboundField, OutboundMaterialAllowance, OutboundMaterialSource, ResolvedOutboundMaterial};
use crate::connections::reference_documents::{self, ReferenceDocumentObservation, ReferenceDocumentRequest, ReferenceDocumentTarget};
use std::collections::BTreeMap;
use sha2::Digest;

struct NoMaterials;
impl OutboundMaterialSource for NoMaterials {
    fn resolve(&self, _: &ConnectionOperationOwner, _: &OutboundMaterialAllowance) -> Result<ResolvedOutboundMaterial> {
        anyhow::bail!("文档协议夹具没有任意材料读取入口")
    }
}
struct Documents {
    fixture: Fixture,
    read_grant: ConnectionGrant,
    write_grant: ConnectionGrant,
    read_snapshot: CapabilitySnapshot,
    write_snapshot: CapabilitySnapshot,
    target: ReferenceDocumentTarget,
    started: std::time::Instant,
}
impl Documents {
    fn new() -> Self {
        Self::with_completion_evidence(true)
    }
    fn with_completion_evidence(verified: bool) -> Self {
        Self::with_read_concurrency(verified, 1)
    }
    fn with_read_concurrency(verified: bool, read_concurrency: u32) -> Self {
        let mut fixture = Fixture::new();
        let source = SourceRef::new(SourceKind::Software, reference_documents::ADAPTER_ID,
            SourceScope::new(fixture.registrations.instance_id(), "reference-owner", "account-a", Some("project-a".into())).unwrap(),
            Some("document-a".into()), SourceLifecycle::known("document-generation").unwrap(), "document-revision-a").unwrap();
        let connection = fixture.registrations.register(ConnectionKind::Software, source, "同名文档").unwrap();
        fixture.registrations.set_enabled(&connection, true).unwrap();
        fixture.request.binding = fixture.registrations.binding_for(&connection).unwrap();
        let destination = fixture.request.allowed_destinations.first().unwrap().clone();
        fixture.request.outbound_policies[0].max_payload_bytes = 400 * 1024;
        fixture.request.outbound_policies[0].purpose_ref = "reference-document".into();
        fixture.request.capability = reference_documents::capability(destination.clone(), false, 1).unwrap();
        fixture.request.capability.limits.max_concurrency = read_concurrency;
        fixture.set_effects(BTreeSet::from([CapabilityEffect::Read]));
        if verified { fixture.verify_guarantee(crate::connections::capability::CapabilityGuarantee::SynchronousCompletion); }
        let read_snapshot = fixture.snapshot.clone(); let read_grant = fixture.grant();
        fixture.request.capability = reference_documents::capability(destination, true, 1).unwrap();
        fixture.set_effects(BTreeSet::from([CapabilityEffect::Write]));
        if verified { fixture.verify_guarantee(crate::connections::capability::CapabilityGuarantee::SynchronousCompletion); }
        let write_snapshot = fixture.snapshot.clone(); let write_grant = fixture.grant();
        let target = ReferenceDocumentTarget::new(fixture.request.binding.clone(), "remote-documents-a".into()).unwrap();
        Self { fixture, read_grant, write_grant, read_snapshot, write_snapshot, target, started: std::time::Instant::now() }
    }
    fn now(&self) -> u64 { NOW + u64::try_from(self.started.elapsed().as_millis()).unwrap() }
    fn grant(&self, write: bool) -> &ConnectionGrant { if write { &self.write_grant } else { &self.read_grant } }
    fn with_admission<T>(&self, write: bool, request: &ReferenceDocumentRequest, association: &OperationAssociation,
        run: impl FnOnce(&ConnectionGrantAdmission<'_>) -> T) -> T {
        let grant = self.grant(write); let input = request.input(); let guarantees = BTreeSet::new();
        let capability = CapabilityAdmissionRequest { caller_scope: "reference-documents-fixture", role: CapabilityRole::ToolProvider,
            destination: grant.request().allowed_destinations.first().unwrap(), input: &input,
            limits: grant.request().capability.limits, required_guarantees: &guarantees };
        run(&ConnectionGrantAdmission { grant_id: grant.id(), owner: &self.fixture.request.owner, association,
            context: &self.fixture.context, tool_name: "connection_invoke", snapshot: if write { &self.write_snapshot } else { &self.read_snapshot },
            capability: &capability, now_ms: self.now() })
    }
    fn stage(&self, ledger: &ConnectionOperationLedger, request: &ReferenceDocumentRequest, write: bool,
        address: std::net::SocketAddr, predecessor: Option<&ReferenceDocumentObservation>) -> Result<(OperationIdentity, ConnectionHttpDispatch)> {
        let grant = self.grant(write);
        let mut association = self.fixture.association(grant);
        association.request_id = uuid::Uuid::new_v4().to_string();
        association.capability_id = grant.request().capability.id.clone();
        let policy = &grant.request().outbound_policies[0];
        let payload = prepare_outbound(grant, &self.fixture.request.owner, &policy.destination, &policy.purpose_ref,
            &BTreeMap::from([("$".into(), OutboundField::Argument(request.input()))]), &NoMaterials, self.now())?;
        let operation = ledger.prepare_outbound(association.clone(), &payload, None,
            OperationIntent { deadline_unix_ms: NOW + 5000, budget_reservation_ref: format!("document:{}", association.request_id) })?.operation;
        let queued = if write {
            let action = ledger.prepare_approval(operation.identity().operation_id(), operation.revision(), &self.fixture.request.owner)?;
            ledger.record_approval_decision(&action, true, self.now())?;
            ledger.get(operation.identity().operation_id())?.unwrap()
        } else { ledger.record_host(operation.identity().operation_id(), operation.revision(), HostChange::transition(ExecutionState::Queued))? };
        let dispatch = self.with_admission(write, request, &association, |admission| {
            if let Some(original) = predecessor {
                original.bind_readback(ledger, (queued.identity().operation_id(), queued.revision()), admission, &self.fixture.services())?;
            }
            let policy = ConnectionRootResourcePolicy::from_config(&crate::config::ConnectionFabricConfig::default(), 4, NOW + 5000, None, NOW)?;
            ledger.reserve_resources(queued.identity().operation_id(), queued.revision(), admission,
                &ConnectionResourceReservation { policy: &policy, max_response_bytes: 400 * 1024,
                    max_concurrency: grant.request().capability.limits.max_concurrency,
                    cost_upper_bound: None, require_hard_cost_limit: false, enforced_cost: None }, &self.fixture.root_budget)?;
            let endpoint = ApprovedHttpEndpoint::new(association.binding.clone(), grant.request().allowed_destinations.first().unwrap().clone(),
                &format!("http://{address}/"), vec![address], HttpEndpointTransport::LoopbackReference, NOW + 5000, self.now())?;
            ConnectionHttpDispatch::prepare(ledger, (queued.identity().operation_id(), queued.revision()), admission, &payload, &endpoint, None, &self.fixture.services())
        })?;
        Ok((queued.identity().clone(), dispatch))
    }
    async fn run(&self, request: &ReferenceDocumentRequest, write: bool, identity: &OperationIdentity,
        dispatch: ConnectionHttpDispatch) -> Result<ConnectionHttpResponse> {
        let grant = self.grant(write); let input = request.input(); let guarantees = BTreeSet::new();
        let capability = CapabilityAdmissionRequest { caller_scope: "reference-documents-fixture", role: CapabilityRole::ToolProvider,
            destination: grant.request().allowed_destinations.first().unwrap(), input: &input,
            limits: grant.request().capability.limits, required_guarantees: &guarantees };
        let admission = ConnectionGrantAdmission { grant_id: grant.id(), owner: &self.fixture.request.owner, association: identity.association(),
            context: &self.fixture.context, tool_name: "connection_invoke", snapshot: if write { &self.write_snapshot } else { &self.read_snapshot },
            capability: &capability, now_ms: self.now() };
        Ok(dispatch.run(&admission, &self.fixture.services()).await?)
    }
    fn receive(&self, request: &ReferenceDocumentRequest, write: bool, identity: &OperationIdentity,
        response: ConnectionHttpResponse) -> Result<ReferenceDocumentObservation> {
        self.with_admission(write, request, identity.association(), |admission| request.receive(response, identity, admission, &self.fixture.services()))
    }
    fn commit(&self, request: &ReferenceDocumentRequest, ledger: &ConnectionOperationLedger, written: &ReferenceDocumentObservation,
        read: &ReferenceDocumentObservation) -> Result<ConnectionOperation> {
        let matched = written.verify_readback(read)?;
        self.with_admission(true, request, written.identity().association(), |admission| matched.commit(ledger, admission, &self.fixture.services()))
    }
}

async fn server(documents: &Documents) -> (HttpServer, Arc<AtomicUsize>, PathBuf) {
    let path = documents.fixture.root.join("independent-remote-document.json");
    std::fs::write(&path, serde_json::to_vec(&json!({ "revision": 1, "content": "initial" })).unwrap()).unwrap();
    let actual_path = path.clone(); let writes = Arc::new(AtomicUsize::new(0)); let actual_writes = writes.clone();
    let gate = Arc::new(parking_lot::Mutex::new(()));
    let router = axum::Router::new().route("/", axum::routing::post(move |headers: axum::http::HeaderMap, axum::Json(input): axum::Json<serde_json::Value>| {
        let path = actual_path.clone(); let writes = actual_writes.clone(); let gate = gate.clone();
        async move {
            use axum::response::IntoResponse;
            let _lock = gate.lock();
            if input["accountRef"] != "account-a" || input["documentId"] != "document-a" {
                return axum::http::StatusCode::FORBIDDEN.into_response();
            }
            let mut actual: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let mut status = axum::http::StatusCode::OK;
            let result = if input["action"] == "replace" {
                if input["expectedRevision"] != actual["revision"] {
                    json!({ "kind": "conflict", "currentRevision": actual["revision"] })
                } else {
                    actual["revision"] = (actual["revision"].as_u64().unwrap() + 1).into(); actual["content"] = input["content"].clone();
                    std::fs::write(&path, serde_json::to_vec(&actual).unwrap()).unwrap(); writes.fetch_add(1, Ordering::SeqCst);
                    status = axum::http::StatusCode::CREATED;
                    json!({ "kind": "replaced", "revision": actual["revision"],
                        "sha256": format!("{:x}", sha2::Sha256::digest(actual["content"].as_str().unwrap().as_bytes())) })
                }
            } else {
                json!({ "kind": "document", "revision": actual["revision"], "content": actual["content"],
                    "sha256": format!("{:x}", sha2::Sha256::digest(actual["content"].as_str().unwrap().as_bytes())) })
            };
            (status, axum::Json(json!({ "version": { "major": 1, "minor": 0 },
                "operationId": headers["x-exm-operation-id"].to_str().unwrap(), "requestId": headers["x-exm-request-id"].to_str().unwrap(),
                "remoteInstanceId": "remote-documents-a", "accountRef": "account-a", "documentId": "document-a", "activityComplete": true, "result": result }))).into_response()
        }
    }));
    (HttpServer::spawn(router).await, writes, path)
}

#[tokio::test]
async fn 文档真实发送显式同步结束和独立因果读取核验不冒充本地回收() {
    let documents = Documents::new(); let (server, writes, path) = server(&documents).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let request = documents.target.replace(1, "opaque-private-document-canary".into()).unwrap();
    let (write_id, dispatch) = documents.stage(&ledger, &request, true, server.address, None).unwrap();
    let response = documents.run(&request, true, &write_id, dispatch).await.unwrap();
    let written = documents.receive(&request, true, &write_id, response).unwrap();
    let pending = ledger.get(write_id.operation_id()).unwrap().unwrap();
    assert_eq!(pending.execution(), ExecutionState::ResultReceived); assert_eq!(pending.acceptance(), AcceptanceState::Pending);
    assert!(!pending.is_success()); assert!(pending.remote().is_none());
    let read_request = documents.target.read();
    let (read_id, dispatch) = documents.stage(&ledger, &read_request, false, server.address, Some(&written)).unwrap();
    let response = documents.run(&read_request, false, &read_id, dispatch).await.unwrap();
    let read = documents.receive(&read_request, false, &read_id, response).unwrap();
    let verified = documents.commit(&request, &ledger, &written, &read).unwrap(); assert!(verified.is_success());
    let revision = verified.revision();
    assert_eq!(documents.commit(&request, &ledger, &written, &read).unwrap().revision(), revision, "重复核验不得重复写状态");
    assert_eq!(writes.load(Ordering::SeqCst), 1); assert_eq!(documents.fixture.root_budget.calls.load(Ordering::SeqCst), 2);
    let actual: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(actual, json!({ "revision": 2, "content": "opaque-private-document-canary" }));
    let resources = ledger.resource_view(write_id.operation_id()).unwrap().unwrap();
    assert!(!resources.slot_held); assert!(resources.remote_activity_completed);
    assert!(resources.remote_cost.is_none()); assert!(!verified.cancellation().local_stopped());
    let disk = std::fs::read_to_string(documents.fixture.root.join("connection_operations/ledger.json")).unwrap();
    let audit = std::fs::read_to_string(documents.fixture.root.join("dispatch_audit").join(format!("{}.jsonl", documents.fixture.context.session_id))).unwrap();
    let digest = format!("{:x}", sha2::Sha256::digest(b"opaque-private-document-canary"));
    for text in [&disk, &audit] { assert!(!text.contains("opaque-private-document-canary")); assert!(!text.contains(&digest)); }
    drop(ledger); let reopened = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    assert!(reopened.get(write_id.operation_id()).unwrap().unwrap().is_success());
    assert!(reopened.resource_view(write_id.operation_id()).unwrap().unwrap().remote_activity_completed);
    server.finish().await;
}

#[tokio::test]
async fn 同版本同内容旧读取不能倒填核验因果关系() {
    let documents = Documents::new(); let (server, _, _) = server(&documents).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let write_request = documents.target.replace(1, "updated".into()).unwrap();
    let (write_id, dispatch) = documents.stage(&ledger, &write_request, true, server.address, None).unwrap();
    let response = documents.run(&write_request, true, &write_id, dispatch).await.unwrap();
    let written = documents.receive(&write_request, true, &write_id, response).unwrap();
    let read_request = documents.target.read();
    let (read_id, dispatch) = documents.stage(&ledger, &read_request, false, server.address, None).unwrap();
    let response = documents.run(&read_request, false, &read_id, dispatch).await.unwrap();
    let read = documents.receive(&read_request, false, &read_id, response).unwrap();
    assert!(written.verify_readback(&read).is_ok(), "值比对不是已提交的因果核验");
    assert!(documents.commit(&write_request, &ledger, &written, &read).is_err());
    documents.with_admission(false, &read_request, read_id.association(), |admission| {
        let actual = ledger.get(read_id.operation_id()).unwrap().unwrap();
        assert!(written.bind_readback(&ledger, (read_id.operation_id(), actual.revision()), admission, &documents.fixture.services()).is_err());
    });
    assert!(!ledger.get(write_id.operation_id()).unwrap().unwrap().is_success()); server.finish().await;
}

#[tokio::test]
async fn 结果登记必需审计失败时不交付观察且重开保留未知效果() {
    let documents = Documents::new(); let (server, writes, _) = server(&documents).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let request = documents.target.replace(1, "private-result".into()).unwrap();
    let (identity, dispatch) = documents.stage(&ledger, &request, true, server.address, None).unwrap();
    let response = documents.run(&request, true, &identity, dispatch).await.unwrap();
    let log = documents.fixture.root.join("dispatch_audit").join(format!("{}.jsonl", documents.fixture.context.session_id));
    std::fs::rename(&log, log.with_extension("saved-jsonl")).unwrap(); std::fs::create_dir(&log).unwrap();
    assert!(documents.receive(&request, true, &identity, response).is_err()); assert_eq!(writes.load(Ordering::SeqCst), 1);
    assert!(!ledger.get(identity.operation_id()).unwrap().unwrap().is_success());
    drop(ledger); let reopened = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let operation = reopened.get(identity.operation_id()).unwrap().unwrap();
    assert_eq!(operation.execution(), ExecutionState::Unknown); assert_eq!(operation.effect(), EffectState::Unknown);
    assert!(reopened.resource_view(identity.operation_id()).unwrap().unwrap().slot_held);
    server.finish().await;
}

#[tokio::test]
async fn 仅同步声明和完整正文不能释放未验证远端活动槽() {
    // 读取即使独立声明更大并发，也不能绕过原写入仍活动的单槽限制。
    let documents = Documents::with_read_concurrency(false, 4); let (server, writes, _) = server(&documents).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let request = documents.target.replace(1, "updated".into()).unwrap();
    let (identity, dispatch) = documents.stage(&ledger, &request, true, server.address, None).unwrap();
    let response = documents.run(&request, true, &identity, dispatch).await.unwrap();
    let written = documents.receive(&request, true, &identity, response).unwrap();
    let resources = ledger.resource_view(identity.operation_id()).unwrap().unwrap();
    assert!(resources.slot_held); assert!(!resources.remote_activity_completed); assert!(resources.remote_cost.is_none());
    assert!(documents.stage(&ledger, &documents.target.read(), false, server.address, Some(&written)).is_err(),
        "不能提高并发或用另一能力绕过原同连接的未知活动");
    assert_eq!(writes.load(Ordering::SeqCst), 1); assert_eq!(documents.fixture.root_budget.calls.load(Ordering::SeqCst), 1);
    server.finish().await;
}

#[tokio::test]
async fn 丢弃完整但未解码的响应关闭原准入且不释放远端槽() {
    let documents = Documents::new(); let (server, writes, _) = server(&documents).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let request = documents.target.replace(1, "updated".into()).unwrap();
    let (identity, dispatch) = documents.stage(&ledger, &request, true, server.address, None).unwrap();
    let response = documents.run(&request, true, &identity, dispatch).await.unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    drop(response);
    let operation = ledger.get(identity.operation_id()).unwrap().unwrap();
    assert_eq!(operation.execution(), ExecutionState::Unknown); assert_eq!(operation.effect(), EffectState::Unknown);
    assert!(!operation.cancellation().local_stopped()); assert!(!operation.is_success());
    let resources = ledger.resource_view(identity.operation_id()).unwrap().unwrap();
    assert!(resources.slot_held); assert!(!resources.remote_activity_completed); assert!(resources.remote_cost.is_none());
    assert_eq!(resources.pending_response_bytes, 0, "完整正文已经计量，不能因丢弃再恢复字节额度");
    drop(ledger);
    let reopened = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    assert_eq!(reopened.get(identity.operation_id()).unwrap().unwrap().execution(), ExecutionState::Unknown);
    assert!(reopened.resource_view(identity.operation_id()).unwrap().unwrap().slot_held);
    assert_eq!(writes.load(Ordering::SeqCst), 1); server.finish().await;
}

#[tokio::test]
async fn 相同grant不能以另一正文认领原写入响应() {
    let documents = Documents::new(); let (server, writes, path) = server(&documents).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let request = documents.target.replace(1, "approved".into()).unwrap();
    let (identity, dispatch) = documents.stage(&ledger, &request, true, server.address, None).unwrap();
    let response = documents.run(&request, true, &identity, dispatch).await.unwrap();
    let substituted = documents.target.replace(1, "substituted".into()).unwrap();
    assert!(documents.receive(&substituted, true, &identity, response).is_err());
    assert_eq!(ledger.get(identity.operation_id()).unwrap().unwrap().execution(), ExecutionState::Unknown);
    assert!(ledger.resource_view(identity.operation_id()).unwrap().unwrap().slot_held);
    let actual: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(actual["content"], "approved"); assert_eq!(writes.load(Ordering::SeqCst), 1); server.finish().await;
}

#[tokio::test]
async fn 原始响应重复身份字段不能经_value折叠后绕过严格协议() {
    use axum::response::IntoResponse;
    let documents = Documents::new();
    let server = HttpServer::spawn(axum::Router::new().route("/", axum::routing::post(|headers: axum::http::HeaderMap| async move {
        let body = format!("{{\"version\":{{\"major\":1,\"minor\":0}},\"operationId\":\"wrong\",\"operationId\":\"{}\",\"requestId\":\"{}\",\"remoteInstanceId\":\"remote-documents-a\",\"accountRef\":\"account-a\",\"documentId\":\"document-a\",\"activityComplete\":true,\"result\":{{\"kind\":\"not_found\"}}}}",
            headers["x-exm-operation-id"].to_str().unwrap(), headers["x-exm-request-id"].to_str().unwrap());
        ([(axum::http::header::CONTENT_TYPE, "application/json")], body).into_response()
    }))).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap(); let request = documents.target.read();
    let (identity, dispatch) = documents.stage(&ledger, &request, false, server.address, None).unwrap();
    let response = documents.run(&request, false, &identity, dispatch).await.unwrap();
    assert!(documents.receive(&request, false, &identity, response).is_err());
    let operation = ledger.get(identity.operation_id()).unwrap().unwrap(); assert!(!operation.is_success());
    assert_eq!(operation.execution(), ExecutionState::Unknown);
    assert!(ledger.resource_view(identity.operation_id()).unwrap().unwrap().slot_held); server.finish().await;
}

#[tokio::test]
async fn 文档结果耐久替换失败不交付且重开不伪造同步完成或重发() {
    let documents = Documents::new(); let (server, writes, _) = server(&documents).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let request = documents.target.replace(1, "updated".into()).unwrap();
    let (identity, dispatch) = documents.stage(&ledger, &request, true, server.address, None).unwrap();
    let response = documents.run(&request, true, &identity, dispatch).await.unwrap();
    let path = documents.fixture.root.join("connection_operations/ledger.json"); let backup = path.with_extension("saved-json");
    std::fs::rename(&path, &backup).unwrap(); std::fs::create_dir(&path).unwrap();
    assert!(documents.receive(&request, true, &identity, response).is_err()); assert!(ledger.get(identity.operation_id()).is_err());
    assert_eq!(writes.load(Ordering::SeqCst), 1); drop(ledger);
    std::fs::remove_dir(&path).unwrap(); std::fs::rename(&backup, &path).unwrap();
    let reopened = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let operation = reopened.get(identity.operation_id()).unwrap().unwrap(); assert_eq!(operation.execution(), ExecutionState::Unknown);
    let resources = reopened.resource_view(identity.operation_id()).unwrap().unwrap();
    assert!(resources.slot_held); assert!(!resources.remote_activity_completed); assert!(resources.remote_cost.is_none());
    assert_eq!(writes.load(Ordering::SeqCst), 1); server.finish().await;
}

#[tokio::test]
async fn 根停止撤权或核验审计失败都不能把待核验结果升级为成功() {
    let documents = Documents::new(); let (server, writes, _) = server(&documents).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let request = documents.target.replace(1, "updated".into()).unwrap();
    let (write_id, dispatch) = documents.stage(&ledger, &request, true, server.address, None).unwrap();
    let response = documents.run(&request, true, &write_id, dispatch).await.unwrap();
    let written = documents.receive(&request, true, &write_id, response).unwrap();
    let read_request = documents.target.read();
    let (read_id, dispatch) = documents.stage(&ledger, &read_request, false, server.address, Some(&written)).unwrap();
    let response = documents.run(&read_request, false, &read_id, dispatch).await.unwrap();
    let read = documents.receive(&read_request, false, &read_id, response).unwrap();
    documents.fixture.root_budget.stopped.store(true, Ordering::SeqCst);
    assert!(documents.commit(&request, &ledger, &written, &read).is_err());
    documents.fixture.root_budget.stopped.store(false, Ordering::SeqCst);
    let log = documents.fixture.root.join("dispatch_audit").join(format!("{}.jsonl", documents.fixture.context.session_id));
    let saved = log.with_extension("saved-jsonl");
    std::fs::rename(&log, &saved).unwrap(); std::fs::create_dir(&log).unwrap();
    assert!(documents.commit(&request, &ledger, &written, &read).is_err());
    assert_eq!(ledger.get(write_id.operation_id()).unwrap().unwrap().acceptance(), AcceptanceState::Pending);
    std::fs::remove_dir(&log).unwrap(); std::fs::rename(&saved, &log).unwrap();
    documents.fixture.store.revoke(documents.write_grant.id(), documents.write_grant.revision(),
        &documents.fixture.request.owner, documents.now()).unwrap();
    assert!(documents.commit(&request, &ledger, &written, &read).is_err());
    assert!(!ledger.get(write_id.operation_id()).unwrap().unwrap().is_success());
    assert_eq!(writes.load(Ordering::SeqCst), 1); assert_eq!(documents.fixture.root_budget.calls.load(Ordering::SeqCst), 2);
    server.finish().await;
}

#[tokio::test]
async fn 单调期限到期后旧墙钟上下文不能提交文档核验() {
    let documents = Documents::new(); let (server, writes, _) = server(&documents).await;
    let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
    let request = documents.target.replace(1, "updated".into()).unwrap();
    let (write_id, dispatch) = documents.stage(&ledger, &request, true, server.address, None).unwrap();
    let response = documents.run(&request, true, &write_id, dispatch).await.unwrap();
    let written = documents.receive(&request, true, &write_id, response).unwrap();
    let read_request = documents.target.read();
    let (read_id, dispatch) = documents.stage(&ledger, &read_request, false, server.address, Some(&written)).unwrap();
    let response = documents.run(&read_request, false, &read_id, dispatch).await.unwrap();
    let read = documents.receive(&read_request, false, &read_id, response).unwrap();
    tokio::time::pause(); tokio::time::advance(std::time::Duration::from_secs(6)).await;
    assert!(documents.commit(&request, &ledger, &written, &read).is_err());
    assert_eq!(ledger.get(write_id.operation_id()).unwrap().unwrap().acceptance(), AcceptanceState::Pending);
    assert_eq!(writes.load(Ordering::SeqCst), 1); tokio::time::resume(); server.finish().await;
}

#[tokio::test]
async fn 重开拒绝损坏因果引用及旧账本版本夹带新结果() {
    for corrupt_link in [false, true] {
        let documents = Documents::new(); let (server, writes, _) = server(&documents).await;
        let ledger = ConnectionOperationLedger::open(&documents.fixture.root).unwrap();
        let request = documents.target.replace(1, "updated".into()).unwrap();
        let (write_id, dispatch) = documents.stage(&ledger, &request, true, server.address, None).unwrap();
        let response = documents.run(&request, true, &write_id, dispatch).await.unwrap();
        let written = documents.receive(&request, true, &write_id, response).unwrap();
        let read_request = documents.target.read();
        let (read_id, dispatch) = documents.stage(&ledger, &read_request, false, server.address, Some(&written)).unwrap();
        let response = documents.run(&read_request, false, &read_id, dispatch).await.unwrap();
        let read = documents.receive(&read_request, false, &read_id, response).unwrap();
        assert!(documents.commit(&request, &ledger, &written, &read).unwrap().is_success()); drop(ledger);
        let path = documents.fixture.root.join("connection_operations/ledger.json");
        let mut stored: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        if corrupt_link {
            let entry = stored["operations"].as_array_mut().unwrap().iter_mut().find(|entry| !entry["documentReadback"].is_null()).unwrap();
            entry["documentReadback"]["originalResultRef"] = uuid::Uuid::new_v4().to_string().into();
        } else { stored["schemaVersion"] = 1.into(); }
        std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
        assert!(ConnectionOperationLedger::open(&documents.fixture.root).is_err());
        assert_eq!(writes.load(Ordering::SeqCst), 1); server.finish().await;
    }
}
