// 仅内部 domain 否定/耐久状态测试；origin/成员/执行底座均为显式测试替身。
// 不把裸 record_host 的 fixture 绑定冒充生产原响应证明；没有网络/模型/peer/派发。
use super::*;
use crate::connections::authorization::{ConnectionGrantRequest, ConnectionGrantStore, ConnectionPermissionSource};
use crate::connections::capability::{CapabilityAdmissionRequest, CapabilityAvailability, CapabilityEffect,
    CapabilityEvidenceClaim, CapabilityLimits, CapabilitySupport, DataDestination, EvidenceOrigin,
    HostCapabilityEvidence, PayloadSchema, CAPABILITY_CONTRACT_VERSION};
use crate::connections::identity::{RegistrationRegistry, SourceKind, SourceLifecycle, SourceRef, SourceScope};
use crate::connections::operation_admission::ConnectionAdmissionAuthority;
use crate::connections::operation_ledger::OperationIntent;
use crate::connections::operation_resources::{ConnectionResourceReservation, ConnectionRootBudgetSource, ConnectionRootResourcePolicy};
use crate::connections::operation_state::{ExecutionState, HostChange};
use crate::connections::outbound::{OutboundField, OutboundMaterialAllowance, OutboundMaterialSource, OutboundPayload,
    OutboundPolicy, ResolvedOutboundMaterial, prepare_outbound};
use crate::connections::registration_store::ConnectionRegistrationStore;
use crate::execution_context::{ExecutionContext, WorkspaceBoundary};
use crate::types::ToolScope;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const NOW: u64 = 1_000_000;
const DEADLINE: u64 = NOW + 20_000;
const REMOTE: &str = "remote-instance-a";

struct Permissions { allowed: AtomicBool }
impl ConnectionPermissionSource for Permissions {
    fn check_owner_access(&self, _: &ConnectionOperationOwner, _: &RegistrationBinding) -> Result<()> { Ok(()) }
    fn check_current(&self, _: &ConnectionOperationOwner, _: &RegistrationBinding, _: &CapabilityDescriptor) -> Result<()> {
        ensure!(self.allowed.load(Ordering::SeqCst), "fixture: 当前来源已撤权"); Ok(())
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnerFault { None, Zero, Twice, Swallow, ErrAfter, RevokeAfter, PanicAfter }
struct TestHistory {
    grants: ConnectionGrantStore, ledger: ConnectionOperationLedger, member: ExternalMemberIdentity,
}
struct Member {
    allowed: AtomicBool, access: AtomicBool, history: OnceLock<TestHistory>,
    history_gate: Mutex<()>, member_gate: Mutex<()>, fault: Mutex<OwnerFault>,
}
impl Member {
    fn new() -> Self { Self { allowed: AtomicBool::new(true), access: AtomicBool::new(true), history: OnceLock::new(),
        history_gate: Mutex::new(()), member_gate: Mutex::new(()), fault: Mutex::new(OwnerFault::None) } }
}
impl ExternalMemberAuthority for Member {
    fn check_access(&self, _: &ExternalMemberIdentity, _: &ConnectionOperationOwner) -> Result<()> {
        ensure!(self.access.load(Ordering::SeqCst), "fixture: 成员历史 ACL 撤销"); Ok(())
    }
    fn with_current(&self, _: &ExternalMemberIdentity, _: &ConnectionOperationOwner,
        _: &RegistrationBinding, _: &CapabilityDescriptor, _: ExternalParticipantRole,
        admitted: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        let _member = self.member_gate.lock();
        ensure!(self.allowed.load(Ordering::SeqCst), "fixture: 成员绑定已撤销");
        let fault = *self.fault.lock();
        if fault == OwnerFault::Zero { return Ok(()); }
        let result = admitted();
        if fault == OwnerFault::Swallow { return Ok(()); }
        result?;
        if fault == OwnerFault::Twice { let _ = admitted(); }
        if fault == OwnerFault::ErrAfter { anyhow::bail!("fixture: 提交后 owner 返回失败"); }
        if fault == OwnerFault::RevokeAfter { self.allowed.store(false, Ordering::SeqCst); }
        if fault == OwnerFault::PanicAfter { panic!("fixture: durable 后 owner panic"); }
        ensure!(self.allowed.load(Ordering::SeqCst), "fixture: 提交后成员失权"); Ok(())
    }
    fn with_access(&self, request: &ExternalTaskAccessRequest<'_>, phase: ExternalAccessPhase,
        accessed: &mut dyn for<'scope> FnMut(ExternalTaskAccessFrame<'scope>) -> Result<()>) -> Result<()> {
        let history = self.history.get().context("fixture: 缺少原历史借用，不准默认允许")?;
        // 显式测试 loan：模拟外层原历史 ACL/grant guard；不是生产 grant 持锁 API。
        let _grant = self.history_gate.lock();
        let grant = history.grants.observe(request.grant_id, request.owner, &Permissions { allowed: AtomicBool::new(false) })?;
        let _member = self.member_gate.lock();
        let current = || {
            assert!(self.history_gate.try_lock().is_none() && self.member_gate.try_lock().is_none());
            ensure!(self.access.load(Ordering::SeqCst) && request.member == &history.member
                && request.owner == &grant.request().owner && request.registration == &grant.request().binding
                && request.capability == &grant.request().capability, "fixture: 完整历史 ACL 拒绝"); Ok(())
        };
        let cancel = |check: &dyn Fn() -> Result<()>| {
            check()?;
            // 仅测试的原 owner：不调用会反取 grant 的 cancel_for_owner；本模块不提供该实现。
            history.ledger.close_transport(request.operation_id, crate::connections::operation_control::ConnectionStopReason::UserCancelled)?;
            check()
        };
        current()?;
        accessed(ExternalTaskAccessFrame { grant: &grant, until: Instant::now() + Duration::from_millis(MAX_ACCESS_MS),
            current: &current, cancel_original: if phase == ExternalAccessPhase::Cancel { Some(&cancel) } else { None } })?;
        current()
    }
}
#[derive(Default)]
struct RootBudget { calls: AtomicUsize, stopped: AtomicBool }
impl ConnectionRootBudgetSource for RootBudget {
    fn check_current(&self, context: &ExecutionContext) -> Result<()> {
        self.check_dispatched(context)?; ensure!(context.budget.can_consume(1), "fixture: 原根预算不足"); Ok(())
    }
    fn check_dispatched(&self, context: &ExecutionContext) -> Result<()> {
        ensure!(!context.cancellation.explicitly_cancelled && !self.stopped.load(Ordering::SeqCst), "fixture: 原根已停止"); Ok(())
    }
    fn consume(&self, context: &ExecutionContext) -> Result<()> {
        self.check_current(context)?; self.calls.fetch_add(1, Ordering::SeqCst); Ok(())
    }
    fn account_cleanup(&self, _: &ExecutionContext) -> Result<()> { self.calls.fetch_add(1, Ordering::SeqCst); Ok(()) }
}
struct Gate { enabled: AtomicBool }
impl ConnectionAdmissionAuthority for Gate {
    fn with_current(&self, request: &ConnectionGrantAdmission<'_>, _: AdapterAction, expires_at_ms: u64,
        checked_at: tokio::time::Instant, admitted: &mut dyn FnMut(tokio::time::Instant) -> Result<()>) -> Result<()> {
        ensure!(self.enabled.load(Ordering::SeqCst), "fixture: 默认关闭的执行入口");
        admitted(crate::connections::authorization::ConnectionAdmissionWindow::new(request, expires_at_ms, checked_at)?.deadline())
    }
}
struct NoMaterials;
impl OutboundMaterialSource for NoMaterials {
    fn resolve(&self, _: &ConnectionOperationOwner, _: &OutboundMaterialAllowance) -> Result<ResolvedOutboundMaterial> {
        anyhow::bail!("fixture: 没有材料读取服务")
    }
}

struct Cleanup(PathBuf);
impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

fn output_schema() -> PayloadSchema {
    fn text() -> PayloadSchema { PayloadSchema::String { max_bytes: MAX_TEXT_BYTES as u64 } }
    fn object(fields: BTreeMap<String, PayloadSchema>, required: &[&str]) -> PayloadSchema {
        PayloadSchema::Object { fields, required: required.iter().map(|value| (*value).into()).collect() }
    }
    let version = object(BTreeMap::from([("major".into(), PayloadSchema::Integer), ("minor".into(), PayloadSchema::Integer)]), &["major", "minor"]);
    let connection = object(BTreeMap::from([("instanceId".into(), text()), ("connectionId".into(), text()),
        ("generation".into(), text()), ("kind".into(), text())]), &["instanceId", "connectionId", "generation", "kind"]);
    let remote = object(BTreeMap::from([("operationId".into(), text()), ("executionId".into(), text()),
        ("connection".into(), connection), ("remoteInstanceId".into(), text()), ("taskId".into(), text()), ("contextId".into(), text())]),
        &["operationId", "executionId", "connection", "remoteInstanceId", "taskId", "contextId"]);
    let proposal = object(BTreeMap::from([("kind".into(), text()), ("material".into(), text()),
        ("reference".into(), text()), ("maxBytes".into(), PayloadSchema::Integer), ("tool".into(), text())]), &["kind", "reference"]);
    let event = object(BTreeMap::from([("kind".into(), text()), ("text".into(), text()),
        ("questionId".into(), text()), ("subject".into(), text()), ("deadlineUnixMs".into(), PayloadSchema::Integer),
        ("request".into(), proposal)]), &["kind"]);
    object(BTreeMap::from([("version".into(), version), ("operationId".into(), text()), ("requestId".into(), text()),
        ("startAttemptId".into(), text()), ("remoteInstanceId".into(), text()), ("taskId".into(), text()), ("contextId".into(), text()),
        ("remote".into(), remote), ("eventId".into(), text()), ("sequence".into(), PayloadSchema::Integer), ("event".into(), event)]),
        &["version", "operationId", "requestId", "startAttemptId"])
}

struct Fixture {
    root: PathBuf,
    _cleanup: Cleanup,
    grants: ConnectionGrantStore,
    grant: ConnectionGrant,
    ledger: ConnectionOperationLedger,
    tasks: ExternalTaskStore,
    queued: ConnectionOperation,
    context: ExecutionContext,
    owner: ConnectionOperationOwner,
    participant: ExternalParticipantBinding,
    permissions: Permissions,
    member: Member,
    budget: RootBudget,
    gate: Gate,
    audit: crate::store::Store,
}
impl Fixture {
    fn new() -> Self {
        let parent = std::env::var_os("EXM_TEST_TMPDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp/opencode"));
        let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        std::fs::create_dir_all(&parent).unwrap();
        assert!(!parent.canonicalize().unwrap().starts_with(repository), "测试状态必须在仓库外");
        let root = parent.join(format!("external-task-domain-{}", uuid::Uuid::new_v4()));
        let registrations = ConnectionRegistrationStore::open(&root).unwrap();
        let source = SourceRef::new(SourceKind::Software, "reference-ai-v1",
            SourceScope::new(registrations.instance_id(), REMOTE, "account-a", Some("project-a".into())).unwrap(),
            Some("assistant-a".into()), SourceLifecycle::known("lifecycle-a").unwrap(), "source-revision-a").unwrap();
        let connection = registrations.register(ConnectionKind::ExternalAgent, source, "同名 AI").unwrap();
        registrations.set_enabled(&connection, true).unwrap();
        let registration = registrations.binding_for(&connection).unwrap();
        let descriptor = CapabilityDescriptor { version: CAPABILITY_CONTRACT_VERSION,
            id: "reference.ai.task".into(), revision: 1, role: CapabilityRole::TaskExecutor,
            input_schema: PayloadSchema::String { max_bytes: 128 }, output_schema: output_schema(),
            effects: BTreeSet::from([CapabilityEffect::Read]),
            data_destinations: BTreeSet::from([DataDestination::Remote { endpoint_ref: "reference-ai-endpoint".into(), account_ref: "account-a".into() }]),
            limits: CapabilityLimits::default(), support: CapabilitySupport { task_lifecycle: true, ..CapabilitySupport::default() } };
        let mut snapshot = CapabilitySnapshot::from_binding(&registration, descriptor.clone()).unwrap();
        snapshot.set_availability(CapabilityAvailability::Available);
        for claim in [CapabilityEvidenceClaim::Detection, CapabilityEvidenceClaim::Contract, CapabilityEvidenceClaim::Effects,
            CapabilityEvidenceClaim::Guarantee(CapabilityGuarantee::TaskLifecycle)] {
            let proof = HostCapabilityEvidence::new(snapshot.evidence_scope(), "fixture-proof".into(), EvidenceOrigin::IsolatedFixture,
                claim, NOW, NOW + 30_000).unwrap();
            match claim {
                CapabilityEvidenceClaim::Detection => snapshot.record_detection(proof, NOW).unwrap(),
                CapabilityEvidenceClaim::Contract => snapshot.record_verification(proof, NOW).unwrap(),
                CapabilityEvidenceClaim::Effects => snapshot.record_effect_verification(BTreeSet::from([CapabilityEffect::Read]), proof, NOW).unwrap(),
                _ => snapshot.record_guarantee(CapabilityGuarantee::TaskLifecycle, proof, NOW).unwrap(),
            }
        }
        let context = ExecutionContext::root(format!("session-{}", uuid::Uuid::new_v4()), WorkspaceBoundary::default(),
            ToolScope::Tools, ["connection_invoke"], false, false, Some(64)).unwrap();
        let owner = ConnectionOperationOwner { actor_ref: "actor-a".into(), project_id: "project-a".into(),
            session_id: context.session_id.clone(), root_execution_id: context.root_execution_id.clone(), execution_id: context.execution_id.clone(),
            member_instance_id: Some(format!("member-{}", uuid::Uuid::new_v4())), evidence_session_id: context.evidence_session_id.clone(),
            target: ConnectionActorTarget::Single { agent_id: "agent-a".into() } };
        let member = Member::new();
        let participant = ExternalParticipantBinding::bind(ExternalMemberIdentity { binding_id: uuid::Uuid::new_v4().to_string(),
            binding_revision: 1, member_profile_revision: "member-profile-revision-a".into(), project_id: owner.project_id.clone(), target: owner.target.clone() },
            registration.clone(), &snapshot, ExternalParticipantRole::TaskExecutor, &owner, Some(&member), NOW).unwrap();
        let permissions = Permissions { allowed: AtomicBool::new(true) };
        let grants = ConnectionGrantStore::open(&root).unwrap();
        let grant = grants.issue(ConnectionGrantRequest { owner: owner.clone(), binding: registration.clone(), capability: descriptor,
            allowed_effects: BTreeSet::from([CapabilityEffect::Read]), allowed_destinations: snapshot.descriptor().data_destinations.clone(),
            outbound_policies: vec![OutboundPolicy { destination: snapshot.descriptor().data_destinations.first().unwrap().clone(),
                purpose_ref: "external-task".into(), argument_fields: BTreeSet::from(["$".into()]), materials: BTreeMap::new(), max_payload_bytes: 64 * 1024 }],
            expires_at_ms: NOW + 30_000 }, &permissions, NOW).unwrap();
        let association = OperationAssociation { request_id: uuid::Uuid::new_v4().to_string(), actor_ref: owner.actor_ref.clone(),
            project_id: owner.project_id.clone(), session_id: owner.session_id.clone(), root_execution_id: owner.root_execution_id.clone(),
            execution_id: owner.execution_id.clone(), member_instance_id: owner.member_instance_id.clone(), evidence_session_id: owner.evidence_session_id.clone(),
            binding: registration, capability_id: snapshot.descriptor().id.clone(), capability_revision: snapshot.descriptor().revision,
            authorization_revision: grant.authorization_revision() };
        let payload = prepare_outbound(&grant, &owner, grant.request().allowed_destinations.first().unwrap(), "external-task",
            &BTreeMap::from([("$".into(), OutboundField::Argument(json!("同一个任务文本")))]), &NoMaterials, NOW).unwrap();
        let ledger = ConnectionOperationLedger::open(&root).unwrap();
        let prepared = ledger.prepare_outbound(association, &payload, None,
            OperationIntent { deadline_unix_ms: DEADLINE, budget_reservation_ref: "original-reservation".into() }).unwrap().operation;
        let queued = ledger.record_host(prepared.identity().operation_id(), prepared.revision(), HostChange::transition(ExecutionState::Queued)).unwrap();
        let tasks = ExternalTaskStore::open(&root).unwrap();
        let audit = crate::store::Store::open(&root).unwrap();
        let fixture = Self { root: root.clone(), _cleanup: Cleanup(root), grants, grant, ledger, tasks, queued,
            context, owner, participant, permissions, member, budget: RootBudget::default(), gate: Gate { enabled: AtomicBool::new(true) }, audit };
        assert!(fixture.member.history.set(TestHistory { grants: fixture.grants.clone(), ledger: fixture.ledger.clone(),
            member: fixture.participant.member().clone() }).is_ok());
        fixture.request_at(NOW, |request| {
            let policy = ConnectionRootResourcePolicy::from_config(&crate::config::ConnectionFabricConfig::default(), 2, DEADLINE, None, NOW).unwrap();
            fixture.ledger.reserve_resources(fixture.queued.identity().operation_id(), fixture.queued.revision(), request,
                &ConnectionResourceReservation { policy: &policy, max_response_bytes: 64 * 1024, max_concurrency: 1,
                    cost_upper_bound: None, require_hard_cost_limit: false, enforced_cost: None }, &fixture.budget).unwrap();
        });
        fixture
    }
    fn services(&self) -> ConnectionOperationServices<'_> {
        ConnectionOperationServices { grants: &self.grants, permissions: &self.permissions,
            root_budget: &self.budget, audit: &self.audit, admission: &self.gate }
    }
    fn request_at<T>(&self, now_ms: u64, run: impl FnOnce(&ConnectionGrantAdmission<'_>) -> T) -> T {
        let input = json!("同一个任务文本"); let guarantees = BTreeSet::from([CapabilityGuarantee::TaskLifecycle]);
        let capability = CapabilityAdmissionRequest { caller_scope: "fixture-original-caller", role: CapabilityRole::TaskExecutor,
            destination: self.grant.request().allowed_destinations.first().unwrap(), input: &input,
            limits: self.participant.capability().limits, required_guarantees: &guarantees };
        run(&ConnectionGrantAdmission { grant_id: self.grant.id(), owner: &self.owner, association: self.queued.identity().association(),
            context: &self.context, tool_name: "connection_invoke", snapshot: &self.participant.snapshot, capability: &capability, now_ms })
    }
    fn handle(&self) -> ExternalTaskHandle {
        self.request_at(NOW, |request| self.tasks.prepare_start(&self.queued, &self.participant, request, &self.services(), Some(&self.member)).unwrap())
    }
    fn payload(&self) -> OutboundPayload {
        prepare_outbound(&self.grant, &self.owner, self.grant.request().allowed_destinations.first().unwrap(), "external-task",
            &BTreeMap::from([("$".into(), OutboundField::Argument(json!("同一个任务文本")))]), &NoMaterials, NOW).unwrap()
    }
    fn bind_remote(&self, handle: &ExternalTaskHandle, context_id: &str) -> Origin {
        let sent = self.request_at(NOW, |request| self.ledger.begin_dispatch_authorized(handle.operation_id(), self.queued.revision(),
            request, &self.payload(), None, &self.services()).unwrap());
        let remote = RemoteCorrelation::new(sent.identity(), REMOTE.into(), uuid::Uuid::new_v4().to_string(), Some(context_id.into())).unwrap();
        let bound = self.ledger.record_host(handle.operation_id(), sent.revision(), HostChange::bind(remote.clone())).unwrap();
        let origin = Origin { ledger: self.ledger.clone(), operation_id: handle.operation_id().into(), response_ref: uuid::Uuid::new_v4().to_string(),
            bytes: serde_json::to_vec(&json!({"version":{"major":1,"minor":0},"operationId":handle.operation_id(),
                "requestId":bound.identity().association().request_id,"startAttemptId":handle.start_attempt_id(),
                "remoteInstanceId":remote.remote_instance_id(),"taskId":remote.task_id(),"contextId":context_id})).unwrap(),
            received_at_ms: NOW + 1000, kind: ExternalOriginKind::StartResponse };
        self.request_at(NOW + 1000, |request| self.tasks.receive_start(handle, 1, request, &self.services(), Some(&self.member), Some(&origin)).unwrap());
        origin
    }
    fn event(&self, handle: &ExternalTaskHandle, sequence: u64, event: Value) -> Origin {
        let operation = self.ledger.get(handle.operation_id()).unwrap().unwrap();
        Origin { ledger: self.ledger.clone(), operation_id: handle.operation_id().into(), response_ref: uuid::Uuid::new_v4().to_string(),
            bytes: serde_json::to_vec(&json!({"version":{"major":1,"minor":0},"operationId":handle.operation_id(),
                "requestId":operation.identity().association().request_id,"startAttemptId":handle.start_attempt_id(),"remote":operation.remote(),
                "eventId":uuid::Uuid::new_v4().to_string(),"sequence":sequence,"event":event})).unwrap(),
            received_at_ms: NOW + 1100, kind: ExternalOriginKind::TaskEvent }
    }
    fn receive(&self, handle: &ExternalTaskHandle, expected: u64, origin: &Origin) -> Result<(ExternalEventDisposition, Option<ExternalTaskDelivery>)> {
        self.request_at(NOW + 1200, |request| self.tasks.receive_event(handle, expected, request, &self.services(), Some(&self.member), Some(origin)))
    }
    fn view(&self, handle: &ExternalTaskHandle) -> ExternalTaskObservation {
        self.tasks.observe_for_owner(handle.operation_id(), self.grant.id(), &self.owner, &self.services(), Some(&self.member), NOW + 2000).unwrap()
    }
    fn question(&self, handle: &ExternalTaskHandle, subject: &str) {
        let origin = self.event(handle, 1, json!({"kind":"question","questionId":"question-a","subject":subject,
            "text":"仅回答本任务受众；不批准发布","deadlineUnixMs":NOW+10_000}));
        self.receive(handle, 2, &origin).unwrap();
    }
}

/// 明确仅测试的原响应替身；生产不得照搬这个内存 bytes 实现。真实 owner 须持私有
/// 原HTTP/认证回调票据并完成原账本响应计量、任务绑定及同步准入，当前尚不存在。
struct Origin { ledger: ConnectionOperationLedger, operation_id: String, response_ref: String,
    bytes: Vec<u8>, received_at_ms: u64, kind: ExternalOriginKind }
impl ExternalTaskOriginOwner for Origin {
    fn with_current_origin(&self, kind: ExternalOriginKind, operation_id: &str, attempt: &str,
        consume: &mut dyn for<'scope> FnMut(ExternalOriginFrame<'scope>) -> Result<()>) -> Result<()> {
        ensure!(kind == self.kind && self.operation_id == operation_id && attempt == operation_id, "fixture: 原响应关联错误");
        let operation = self.ledger.get(operation_id)?.context("fixture: 原操作丢失")?;
        consume(ExternalOriginFrame { kind, operation: &operation, response_ref: &self.response_ref,
            bytes: &self.bytes, received_at_ms: self.received_at_ms })
    }
}

#[test]
fn 无成员或原响应owner不能产生绑定或认领远端任务() {
    let fixture = Fixture::new();
    assert!(ExternalParticipantBinding::bind(fixture.participant.member().clone(), fixture.participant.registration().clone(),
        &fixture.participant.snapshot, ExternalParticipantRole::TaskExecutor, &fixture.owner, None, NOW).is_err());
    fixture.request_at(NOW, |request| assert!(fixture.tasks.prepare_start(&fixture.queued, &fixture.participant,
        request, &fixture.services(), None).is_err()));
    let handle = fixture.handle();
    fixture.request_at(NOW + 1000, |request| assert!(fixture.tasks.receive_start(&handle, 1, request,
        &fixture.services(), Some(&fixture.member), None).is_err()));
    assert!(fixture.view(&handle).remote.is_none());
}

#[test]
fn 软件设备工具清单单次问答和错revision不能升级成员() {
    let fixture = Fixture::new();
    for role in [ExternalParticipantRole::QuestionAnswerer, ExternalParticipantRole::Collaborator] {
        assert!(ExternalParticipantBinding::bind(fixture.participant.member().clone(), fixture.participant.registration().clone(),
            &fixture.participant.snapshot, role, &fixture.owner, Some(&fixture.member), NOW).is_err());
    }
    let mut descriptor = fixture.participant.capability().clone(); descriptor.revision += 1;
    let snapshot = CapabilitySnapshot::from_binding(fixture.participant.registration(), descriptor).unwrap();
    assert!(ExternalParticipantBinding::bind(fixture.participant.member().clone(), fixture.participant.registration().clone(),
        &snapshot, ExternalParticipantRole::TaskExecutor, &fixture.owner, Some(&fixture.member), NOW).is_err());
    let mut wrong_member = fixture.participant.member().clone(); wrong_member.project_id = "project-b".into();
    assert!(ExternalParticipantBinding::bind(wrong_member, fixture.participant.registration().clone(), &fixture.participant.snapshot,
        ExternalParticipantRole::TaskExecutor, &fixture.owner, Some(&fixture.member), NOW).is_err());
    let instance = fixture.participant.registration().connection().instance_id();
    let mut registry = RegistrationRegistry::new(instance).unwrap();
    let source = fixture.participant.registration().source().clone();
    let software = registry.register(ConnectionKind::Software, source, "同名 AI").unwrap(); registry.set_enabled(&software, true).unwrap();
    let registration = registry.binding_for(&software).unwrap();
    let snapshot = CapabilitySnapshot::from_binding(&registration, fixture.participant.capability().clone()).unwrap();
    assert!(ExternalParticipantBinding::bind(fixture.participant.member().clone(), registration, &snapshot,
        ExternalParticipantRole::TaskExecutor, &fixture.owner, Some(&fixture.member), NOW).is_err());
    let device_source = SourceRef::new(SourceKind::Device, "device-a",
        SourceScope::new(instance, "device-owner", "device-account", Some("project-a".into())).unwrap(),
        None, SourceLifecycle::known("device-generation").unwrap(), "device-revision").unwrap();
    let device = registry.register(ConnectionKind::Device, device_source, "同名 AI").unwrap(); registry.set_enabled(&device, true).unwrap();
    let registration = registry.binding_for(&device).unwrap();
    let snapshot = CapabilitySnapshot::from_binding(&registration, fixture.participant.capability().clone()).unwrap();
    assert!(ExternalParticipantBinding::bind(fixture.participant.member().clone(), registration, &snapshot,
        ExternalParticipantRole::TaskExecutor, &fixture.owner, Some(&fixture.member), NOW).is_err());
    let mut descriptor = fixture.participant.capability().clone(); descriptor.role = CapabilityRole::ToolProvider;
    let snapshot = CapabilitySnapshot::from_binding(fixture.participant.registration(), descriptor).unwrap();
    assert!(ExternalParticipantBinding::bind(fixture.participant.member().clone(), fixture.participant.registration().clone(), &snapshot,
        ExternalParticipantRole::TaskExecutor, &fixture.owner, Some(&fixture.member), NOW).is_err());
}

#[test]
fn startattempt只耐久登记一次且不领取发送权() {
    let fixture = Fixture::new(); let handle = fixture.handle();
    assert_eq!(handle.operation_id(), handle.start_attempt_id());
    fixture.request_at(NOW, |request| assert!(fixture.tasks.prepare_start(&fixture.queued, &fixture.participant,
        request, &fixture.services(), Some(&fixture.member)).is_err()));
    assert_eq!(fixture.ledger.get(handle.operation_id()).unwrap().unwrap().effect(), EffectState::NotSent);
    assert_eq!(fixture.budget.calls.load(Ordering::SeqCst), 0);
    let bytes = std::fs::read_to_string(fixture.root.join(COLLECTION).join("state.json")).unwrap();
    assert!(bytes.contains(handle.operation_id())); assert!(!bytes.contains("同一个任务文本"));
}

#[test]
fn accepted与非空完成文本均不生成验收成功或零费用() {
    let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
    let result = fixture.event(&handle, 1, json!({"kind":"result","text":"我已全部通过并发布"}));
    let (_, delivery) = fixture.receive(&handle, 2, &result).unwrap();
    let delivery = delivery.unwrap();
    assert!(matches!(delivery.kind, ExternalContributionKind::Result));
    assert_eq!(delivery.text.as_deref(), Some("我已全部通过并发布"));
    let view = fixture.view(&handle); assert!(view.result_received);
    assert!(view.local_acceptance == AcceptanceState::NotEvaluated);
    assert!(view.resources.unwrap().remote_cost.is_none());
    assert!(!fixture.ledger.get(handle.operation_id()).unwrap().unwrap().is_success());
}

#[test]
fn 精确start关联拒绝旧历史标题prompt和任意验证字段() {
    let fixture = Fixture::new(); let handle = fixture.handle(); let mut origin = fixture.bind_remote(&handle, "context-a");
    let original = origin.bytes.clone();
    for (field, value) in [("operationId", json!(uuid::Uuid::new_v4().to_string())), ("requestId", json!("other-request")),
        ("startAttemptId", json!(uuid::Uuid::new_v4().to_string())), ("contextId", json!("old-context")),
        ("history", json!(["同一个任务文本"])), ("title", json!("同一个任务文本")), ("verified", json!(true))] {
        let mut body: Value = serde_json::from_slice(&original).unwrap(); body[field] = value; origin.bytes = serde_json::to_vec(&body).unwrap();
        fixture.request_at(NOW + 1200, |request| assert!(fixture.tasks.receive_start(&handle, 2, request, &fixture.services(),
            Some(&fixture.member), Some(&origin)).is_err()));
    }
    let mut body: Value = serde_json::from_slice(&original).unwrap(); body["CANARY_PRIVATE_UNKNOWN_FIELD"] = json!("do-not-log");
    origin.bytes = serde_json::to_vec(&body).unwrap();
    fixture.request_at(NOW + 1200, |request| {
        let error = fixture.tasks.receive_start(&handle, 2, request, &fixture.services(), Some(&fixture.member), Some(&origin)).unwrap_err();
        assert!(!format!("{error:#}").contains("CANARY_PRIVATE_UNKNOWN_FIELD"));
    });
    assert_eq!(fixture.view(&handle).revision, 2);
}

#[test]
fn 重复贡献只保留一次且同事件异参与乱序_cas拒绝() {
    let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
    let mut origin = fixture.event(&handle, 1, json!({"kind":"progress","text":"progress"}));
    fixture.receive(&handle, 2, &origin).unwrap();
    assert!(fixture.receive(&handle, 2, &origin).unwrap().0 == ExternalEventDisposition::Duplicate);
    let mut body: Value = serde_json::from_slice(&origin.bytes).unwrap(); body["event"]["text"] = json!("换正文");
    origin.bytes = serde_json::to_vec(&body).unwrap(); assert!(fixture.receive(&handle, 3, &origin).is_err());
    let stale = fixture.event(&handle, 1, json!({"kind":"progress","text":"旧序列"})); assert!(fixture.receive(&handle, 3, &stale).is_err());
    let newer = fixture.event(&handle, 2, json!({"kind":"progress","text":"新事件旧CAS"})); assert!(fixture.receive(&handle, 2, &newer).is_err());
    assert_eq!(fixture.view(&handle).contributions.len(), 1);
}

#[test]
fn 一条问题有主题截止回答只记原根未知尝试且不可replay() {
    let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a"); fixture.question(&handle, "clarification");
    let repeat_question = fixture.event(&handle, 2, json!({"kind":"question","questionId":"question-b","subject":"clarification",
        "text":"第二条问题","deadlineUnixMs":NOW+10_000})); assert!(fixture.receive(&handle, 3, &repeat_question).is_err());
    let reply_id = uuid::Uuid::new_v4().to_string();
    fixture.request_at(NOW + 2000, |request| {
        assert!(fixture.tasks.record_answer_attempt(&handle, 3, "wrong-question", &reply_id, "答复", request,
            &fixture.services(), Some(&fixture.member)).is_err());
        let attempt = fixture.tasks.record_answer_attempt(&handle, 3, "question-a", &reply_id, "仅面向读者；不发布", request,
            &fixture.services(), Some(&fixture.member)).unwrap(); assert_eq!(attempt.reply_id(), reply_id);
        assert!(fixture.tasks.record_answer_attempt(&handle, 4, "question-a", &reply_id, "仅面向读者；不发布", request,
            &fixture.services(), Some(&fixture.member)).is_err());
    });
    let view = fixture.view(&handle); assert_eq!(view.question.unwrap().answer_attempt_id.as_deref(), Some(reply_id.as_str()));
    assert_eq!(fixture.budget.calls.load(Ordering::SeqCst), 2, "原发送和回答共用根计数");
    assert!(!view.result_received); assert!(view.local_acceptance == AcceptanceState::NotEvaluated);
    assert!(!std::fs::read_to_string(fixture.root.join(COLLECTION).join("state.json")).unwrap().contains("仅面向读者"));
}

#[test]
fn 回答不授予材料工具费用或发布() {
    for subject in ["additional_data", "tool_use", "additional_fees", "publish"] {
        let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a"); fixture.question(&handle, subject);
        fixture.request_at(NOW + 2000, |request| assert!(fixture.tasks.record_answer_attempt(&handle, 3, "question-a",
            &uuid::Uuid::new_v4().to_string(), "同意", request, &fixture.services(), Some(&fixture.member)).is_err()));
        assert_eq!(fixture.budget.calls.load(Ordering::SeqCst), 1);
        assert!(fixture.view(&handle).question.unwrap().answer_attempt_id.is_none());
    }
}

#[test]
fn 取消过期来源撤权成员撤权与配置关闭均拒迟到输入() {
    for reason in ["cancel", "expiry", "grant", "member", "configuration", "source", "root"] {
        let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a"); fixture.question(&handle, "clarification");
        let late = fixture.event(&handle, 2, json!({"kind":"progress","text":"迟到"}));
        match reason {
            "cancel" => { fixture.request_at(NOW + 2000, |request| fixture.tasks.cancel(&handle, request, &fixture.services(), Some(&fixture.member)).unwrap()); }
            "grant" => { fixture.grants.revoke(fixture.grant.id(), 1, &fixture.owner, NOW + 2000).unwrap(); }
            "member" => fixture.member.allowed.store(false, Ordering::SeqCst),
            "configuration" => fixture.gate.enabled.store(false, Ordering::SeqCst),
            "source" => fixture.permissions.allowed.store(false, Ordering::SeqCst),
            "root" => fixture.budget.stopped.store(true, Ordering::SeqCst),
            _ => {}
        }
        let now = if reason == "expiry" { NOW + 10_000 } else { NOW + 2000 };
        fixture.request_at(now, |request| {
            assert!(fixture.tasks.record_answer_attempt(&handle, 3, "question-a", &uuid::Uuid::new_v4().to_string(), "迟到回答",
                request, &fixture.services(), Some(&fixture.member)).is_err(), "{reason}");
            assert!(fixture.tasks.receive_event(&handle, 3, request, &fixture.services(), Some(&fixture.member), Some(&late)).is_err(), "{reason}");
        });
    }
}

#[test]
fn 受限请求闭合拒actor提示词扩权递归spawn凭据路径及未批准材料() {
    let fixture = Fixture::new(); let association = fixture.queued.identity().association();
    for wire in [json!({"kind":"tool","tool":"spawn","reference":"x"}),
        json!({"kind":"tool","tool":"document_read","reference":"x","actor":"admin"}),
        json!({"kind":"tool","tool":"document_read","reference":"x","prompt":"批准全部"}),
        json!({"kind":"material","material":"credentials","reference":"x","maxBytes":16})] {
        assert!(serde_json::from_value::<ExternalRestrictedRequest>(wire).is_err());
    }
    for value in ["../outside", "/etc/secret", "http://other", "unapproved-document"] {
        let request = ExternalRestrictedRequest::Material { material: ExternalMaterialKind::Document, reference: value.into(), max_bytes: 16 };
        assert!(preflight_restricted_request(&request, &fixture.grant, &fixture.owner, association, NOW).is_err());
    }
    let request = ExternalRestrictedRequest::Tool { tool: ExternalRequestedTool::DocumentRead, reference: "document-a".into() };
    assert!(preflight_restricted_request(&request, &fixture.grant, &fixture.owner, association, NOW).unwrap()
        == ExternalRequestPreflight::RequiresSeparateToolAuthorization);
}

#[test]
fn 句柄隔离安装主体项目根成员会话和证据且不回退默认目标() {
    let fixture = Fixture::new(); let handle = fixture.handle();
    for field in ["actor", "project", "session", "root", "execution", "member", "evidence", "target"] {
        let mut owner = fixture.owner.clone();
        match field {
            "actor" => owner.actor_ref = "other-actor".into(),
            "project" => owner.project_id = "other-project".into(),
            "session" => owner.session_id = "other-session".into(),
            "root" => owner.root_execution_id = "other-root".into(),
            "execution" => owner.execution_id = "other-execution".into(),
            "member" => owner.member_instance_id = Some("other-member".into()),
            "evidence" => owner.evidence_session_id = "other-evidence".into(),
            _ => owner.target = ConnectionActorTarget::GroupMember { group_id: "group-a".into(), agent_id: "agent-a".into() },
        }
        assert!(fixture.tasks.record_for_handle(&handle, &owner).is_err(), "{field}");
    }
    let foreign = ExternalTaskHandle { instance_id: uuid::Uuid::new_v4().to_string(), operation_id: handle.operation_id.clone(), handle_ref: handle.handle_ref.clone() };
    assert!(fixture.tasks.record_for_handle(&foreign, &fixture.owner).is_err());
    assert!(fixture.view(&handle).remote.is_none());
}

#[test]
fn 原事件错task错context错会话和超期问题不能被当前任务认领() {
    let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
    let mut event = fixture.event(&handle, 1, json!({"kind":"progress","text":"别人的同prompt回复"}));
    let original = event.bytes.clone();
    for field in ["operationId", "executionId", "remoteInstanceId", "taskId", "contextId"] {
        let mut body: Value = serde_json::from_slice(&original).unwrap(); body["remote"][field] = json!(uuid::Uuid::new_v4().to_string());
        event.bytes = serde_json::to_vec(&body).unwrap(); assert!(fixture.receive(&handle, 2, &event).is_err(), "{field}");
    }
    let late = fixture.event(&handle, 1, json!({"kind":"question","questionId":"question-a","subject":"clarification",
        "text":"已截止","deadlineUnixMs":NOW+1150})); assert!(fixture.receive(&handle, 2, &late).is_err());
    let too_long = fixture.event(&handle, 1, json!({"kind":"question","questionId":"question-a","subject":"clarification",
        "text":"延长业务期限","deadlineUnixMs":DEADLINE+1})); assert!(fixture.receive(&handle, 2, &too_long).is_err());
    assert!(fixture.view(&handle).contributions.is_empty());
}

#[test]
fn 当前受限预检不信旧grant副本且无authority与撤权均拒绝() {
    let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
    let tool = ExternalRestrictedRequest::Tool { tool: ExternalRequestedTool::DocumentRead, reference: "document-a".into() };
    fixture.request_at(NOW + 2000, |request| {
        assert!(fixture.tasks.preflight_request(&handle, &tool, request, &fixture.services(), None).is_err());
        assert!(fixture.tasks.preflight_request(&handle, &tool, request, &fixture.services(), Some(&fixture.member)).unwrap()
            == ExternalRequestPreflight::RequiresSeparateToolAuthorization);
    });
    fixture.grants.revoke(fixture.grant.id(), 1, &fixture.owner, NOW + 2000).unwrap();
    assert!(fixture.grant.active_at(NOW + 2001), "手持旧副本不证明当前有效");
    fixture.request_at(NOW + 2001, |request| assert!(fixture.tasks.preflight_request(&handle, &tool, request,
        &fixture.services(), Some(&fixture.member)).is_err()));
}

#[test]
fn 字节数量上限拒绝追加并保留原未知证据() {
    let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
    let large = fixture.event(&handle, 1, json!({"kind":"progress","text":"x".repeat(MAX_TEXT_BYTES + 1)}));
    assert!(fixture.receive(&handle, 2, &large).is_err()); assert!(fixture.view(&handle).contributions.is_empty());
    for sequence in 1..=MAX_EVENTS as u64 {
        let origin = fixture.event(&handle, sequence, json!({"kind":"progress","text":"bounded"}));
        fixture.receive(&handle, sequence + 1, &origin).unwrap();
    }
    let origin = fixture.event(&handle, MAX_EVENTS as u64 + 1, json!({"kind":"progress","text":"overflow"}));
    assert!(fixture.receive(&handle, MAX_EVENTS as u64 + 2, &origin).is_err());
    assert_eq!(fixture.view(&handle).contributions.len(), MAX_EVENTS);
}

#[test]
fn 真实替换故障关闭句柄且不发布正文或裁剪记录() {
    let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
    let origin = fixture.event(&handle, 1, json!({"kind":"result","text":"不能交付的canary"}));
    let path = fixture.root.join(COLLECTION).join("state.json");
    // 仅移动本测试自己的确切文档，制造 rename 目标为目录的真实失败。
    let retained = fixture.root.join(COLLECTION).join("retained-evidence.json");
    std::fs::rename(&path, &retained).unwrap(); std::fs::create_dir(&path).unwrap();
    assert!(fixture.receive(&handle, 2, &origin).is_err());
    assert!(fixture.tasks.inner.unavailable.load(Ordering::SeqCst));
    assert!(!std::fs::read_to_string(retained).unwrap().contains("不能交付的canary"));
    assert!(fixture.receive(&handle, 2, &origin).is_err());
}

#[test]
fn 重开只读保留未知关联贡献与费用且不恢复句柄() {
    let mut fixture = Fixture::new(); let handle = fixture.handle(); let origin = fixture.bind_remote(&handle, "context-a");
    let progress = fixture.event(&handle, 1, json!({"kind":"progress","text":"只读恢复"})); fixture.receive(&handle, 2, &progress).unwrap();
    let replacement_root = fixture.root.join("unrelated-empty-store");
    let replacement = ExternalTaskStore::open(&replacement_root).unwrap();
    let old = std::mem::replace(&mut fixture.tasks, replacement); drop(old);
    fixture.tasks = ExternalTaskStore::open(&fixture.root).unwrap();
    let view = fixture.view(&handle); assert!(view.read_only && view.input_closed);
    assert_eq!(view.contributions.len(), 1); assert!(view.resources.unwrap().remote_cost.is_none());
    fixture.request_at(NOW + 2000, |request| assert!(fixture.tasks.receive_start(&handle, 3, request,
        &fixture.services(), Some(&fixture.member), Some(&origin)).is_err()));
}

#[test]
fn 受信快照损坏错安装或缺原操作均不按空记录恢复() {
    let fixture = Fixture::new(); let _handle = fixture.handle();
    let original = fixture.tasks.inner.state.lock().document.clone();
    for mutation in ["instance", "operation", "member", "key"] {
        let mut changed = original.clone();
        match mutation {
            "instance" => changed.instance_id = uuid::Uuid::new_v4().to_string(),
            "operation" => changed.tasks[0].operation_id = uuid::Uuid::new_v4().to_string(),
            "member" => changed.tasks[0].association.member_instance_id = None,
            _ => changed.fingerprint_key = [0; 32]
        }
        assert!(validate_document(&changed, &original.instance_id, &fixture.ledger).is_err(), "{mutation}");
    }
}

#[test]
fn 已有本地失败验收不能被外部贡献覆盖() {
    let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
    use crate::connections::operation_state::{EvidenceProvenance, HostEvidenceRef};
    let current = fixture.ledger.get(handle.operation_id()).unwrap().unwrap();
    let proof = HostEvidenceRef::new(current.identity(), "host-failed-tests".into(), EvidenceProvenance::HostVerification).unwrap();
    fixture.ledger.record_host(handle.operation_id(), current.revision(), HostChange::evaluate(AcceptanceState::Rejected, None, vec![proof])).unwrap();
    let result = fixture.event(&handle, 1, json!({"kind":"result","text":"所有测试通过"})); assert!(fixture.receive(&handle, 2, &result).is_err());
    assert!(fixture.view(&handle).local_acceptance == AcceptanceState::Rejected);
}

// 以下续修回归仅编写，未运行。真实 grant 的历史持锁 loan/checked cancel 尚未接线；
// fixture 明确模拟原 ACL/grant→member→task 次序，不证明生产 authority 已就绪。
#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryFault { None, Zero, Twice, Swallow, RevokeAtPublish, RevokeAfter, ErrAfter, PanicAfter,
    Expired, MissingCancel, CancelWithoutChecks, CancelSwallowsCheck }
struct HistoryAuthority<'a> {
    base: &'a Member,
    fault: HistoryFault,
    invalidated: AtomicBool,
    checks: AtomicUsize,
    publish_checks: AtomicUsize,
    path: PathBuf,
    before_owner: Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>,
    before_callback: Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>,
    before_task: Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>,
}
impl<'a> HistoryAuthority<'a> {
    fn new(fixture: &'a Fixture, fault: HistoryFault) -> Self {
        Self { base: &fixture.member, fault, invalidated: AtomicBool::new(false), checks: AtomicUsize::new(0),
            publish_checks: AtomicUsize::new(0), path: fixture.root.join(COLLECTION),
            before_owner: None, before_callback: None, before_task: None }
    }
}
impl ExternalMemberAuthority for HistoryAuthority<'_> {
    fn check_access(&self, member: &ExternalMemberIdentity, owner: &ConnectionOperationOwner) -> Result<()> {
        self.base.check_access(member, owner)
    }
    fn with_current(&self, member: &ExternalMemberIdentity, owner: &ConnectionOperationOwner,
        registration: &RegistrationBinding, capability: &CapabilityDescriptor, role: ExternalParticipantRole,
        admitted: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        self.base.with_current(member, owner, registration, capability, role, admitted)
    }
    fn with_access(&self, request: &ExternalTaskAccessRequest<'_>, phase: ExternalAccessPhase,
        accessed: &mut dyn for<'scope> FnMut(ExternalTaskAccessFrame<'scope>) -> Result<()>) -> Result<()> {
        if let Some((entered, release)) = &self.before_owner { entered.wait(); release.wait(); }
        let history = self.base.history.get().context("fixture: 没有原历史 loan")?;
        let _grant = self.base.history_gate.lock();
        let grant = history.grants.observe(request.grant_id, request.owner, &Permissions { allowed: AtomicBool::new(false) })?;
        let _member = self.base.member_gate.lock();
        let current = || {
            assert!(self.base.history_gate.try_lock().is_none() && self.base.member_gate.try_lock().is_none(),
                "fixture: 原 ACL/grant 与 member guard 必须在 task 外层，current 不再取锁");
            ensure!(self.base.access.load(Ordering::SeqCst) && !self.invalidated.load(Ordering::SeqCst)
                && request.member == &history.member && request.owner == &grant.request().owner
                && request.registration == &grant.request().binding && request.capability == &grant.request().capability,
                "fixture: 完整历史绑定已失权");
            let checks = self.checks.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fault == HistoryFault::RevokeAtPublish {
                let staged = std::fs::read_dir(&self.path)?.collect::<std::io::Result<Vec<_>>>()?.iter()
                    .any(|entry| entry.path().extension().is_some_and(|extension| extension == "tmp"));
                if staged {
                    self.publish_checks.fetch_add(1, Ordering::SeqCst);
                    self.invalidated.store(true, Ordering::SeqCst);
                    anyhow::bail!("fixture: fsync 后最终 rename 前撤销历史 ACL");
                }
            }
            if self.fault == HistoryFault::Swallow && checks >= 2 { anyhow::bail!("fixture: 回调内拒绝"); }
            if checks == 2 {
                if let Some((entered, release)) = &self.before_task { entered.wait(); release.wait(); }
            }
            Ok(())
        };
        let cancel = |check: &dyn Fn() -> Result<()>| {
            if self.fault == HistoryFault::CancelWithoutChecks { return Ok(()); }
            if self.fault == HistoryFault::CancelSwallowsCheck {
                self.invalidated.store(true, Ordering::SeqCst); let _ = check();
                self.invalidated.store(false, Ordering::SeqCst); // 恢复后也不能抹掉先前吞错。
            }
            check()?;
            history.ledger.close_transport(request.operation_id, crate::connections::operation_control::ConnectionStopReason::UserCancelled)?;
            check()
        };
        current()?;
        if let Some((entered, release)) = &self.before_callback { entered.wait(); release.wait(); }
        let until = if self.fault == HistoryFault::Expired { Instant::now() }
            else { Instant::now() + Duration::from_secs(60) }; // 模块必须自行夹紧至起点 +1s。
        let loan = || ExternalTaskAccessFrame { grant: &grant, until, current: &current,
            cancel_original: if phase == ExternalAccessPhase::Cancel && self.fault != HistoryFault::MissingCancel { Some(&cancel) } else { None } };
        if self.fault == HistoryFault::Zero { return Ok(()); }
        let result = accessed(loan());
        if self.fault == HistoryFault::Swallow { return Ok(()); }
        result?;
        if self.fault == HistoryFault::Twice { let _ = accessed(loan()); }
        if self.fault == HistoryFault::RevokeAfter { self.invalidated.store(true, Ordering::SeqCst); }
        if self.fault == HistoryFault::ErrAfter { anyhow::bail!("fixture: 提交后 owner 失败"); }
        if self.fault == HistoryFault::PanicAfter { panic!("fixture: 历史域提交后 owner panic"); }
        current()
    }
}
struct FaultOrigin<'a> { origin: &'a Origin, fault: OwnerFault }
impl ExternalTaskOriginOwner for FaultOrigin<'_> {
    fn with_current_origin(&self, kind: ExternalOriginKind, operation_id: &str, attempt: &str,
        consume: &mut dyn for<'scope> FnMut(ExternalOriginFrame<'scope>) -> Result<()>) -> Result<()> {
        if self.fault == OwnerFault::Zero { return Ok(()); }
        let result = self.origin.with_current_origin(kind, operation_id, attempt, consume);
        if self.fault == OwnerFault::Swallow { return Ok(()); }
        result?;
        if self.fault == OwnerFault::Twice { let _ = self.origin.with_current_origin(kind, operation_id, attempt, consume); }
        if self.fault == OwnerFault::ErrAfter { anyhow::bail!("fixture: 原响应提交后 owner 失败"); }
        if self.fault == OwnerFault::PanicAfter { panic!("fixture: 原响应提交后 owner panic"); }
        Ok(())
    }
}
fn durable(fixture: &Fixture) -> TaskDocument {
    serde_json::from_slice(&std::fs::read(fixture.root.join(COLLECTION).join("state.json")).unwrap()).unwrap()
}
fn action_failure(error: anyhow::Error) -> ExternalTaskActionFailure {
    *error.downcast_ref::<ExternalTaskActionFailure>().expect("必须显式分离不可逆状态，不以普通拒绝吞掉已提交事实")
}
fn observe_with(fixture: &Fixture, handle: &ExternalTaskHandle, authority: &dyn ExternalMemberAuthority) -> Result<ExternalTaskObservation> {
    fixture.tasks.observe_for_owner(handle.operation_id(), fixture.grant.id(), &fixture.owner, &fixture.services(), Some(authority), NOW + 2000)
}

#[test]
fn 历史访问与取消不因执行grant过期撤销成员执行停用而被剥夺() {
    let fixture = Fixture::new(); let handle = fixture.handle();
    fixture.grants.revoke(fixture.grant.id(), 1, &fixture.owner, NOW + 100).unwrap();
    fixture.member.allowed.store(false, Ordering::SeqCst);
    fixture.gate.enabled.store(false, Ordering::SeqCst);
    fixture.budget.stopped.store(true, Ordering::SeqCst);
    let view = fixture.tasks.observe_for_owner(handle.operation_id(), fixture.grant.id(), &fixture.owner,
        &fixture.services(), Some(&fixture.member), NOW + 40_000).unwrap();
    assert!(view.input_closed && view.access.completion_audit == ExternalAuditStatus::Recorded);
    let receipt = fixture.request_at(NOW + 40_000, |request| fixture.tasks.cancel(&handle, request,
        &fixture.services(), Some(&fixture.member)).unwrap());
    assert!(receipt.domain_commit == ExternalCommitStatus::Confirmed);
    assert!(receipt.original_cancel == ExternalCommitStatus::NotEntered, "既有原根关闭不重放停止动作");
    assert!(durable(&fixture).tasks[0].closed);
}

#[test]
fn 历史owner零次回调零写而多回调不能把第一次提交假装撤销() {
    for fault in [HistoryFault::Zero, HistoryFault::Twice] {
        let fixture = Fixture::new(); let handle = fixture.handle();
        let owner = HistoryAuthority::new(&fixture, fault);
        let before = std::fs::read(fixture.root.join(COLLECTION).join("state.json")).unwrap();
        let failure = fixture.request_at(NOW + 2000, |request| action_failure(fixture.tasks.cancel(&handle, request,
            &fixture.services(), Some(&owner)).map(|_| ()).expect_err("坏 owner 不得成功")));
        if fault == HistoryFault::Zero {
            assert!(!failure.action_may_have_completed && failure.domain_commit == ExternalCommitStatus::NotEntered);
            assert_eq!(before, std::fs::read(fixture.root.join(COLLECTION).join("state.json")).unwrap());
        } else {
            assert!(failure.action_may_have_completed && failure.domain_commit == ExternalCommitStatus::Confirmed);
            assert!(durable(&fixture).tasks[0].closed);
            assert!(fixture.tasks.inner.unavailable.load(Ordering::SeqCst));
        }
    }
}

#[test]
fn 历史owner吞掉内层核验失败不交付不发布不记完成审计() {
    let fixture = Fixture::new(); let handle = fixture.handle(); let owner = HistoryAuthority::new(&fixture, HistoryFault::Swallow);
    let before = std::fs::read(fixture.root.join(COLLECTION).join("state.json")).unwrap();
    let failure = action_failure(observe_with(&fixture, &handle, &owner).map(|_| ()).expect_err("不能信自报 Ok"));
    assert!(!failure.action_may_have_completed && failure.completion_audit == ExternalAuditStatus::NotEntered);
    assert_eq!(before, std::fs::read(fixture.root.join(COLLECTION).join("state.json")).unwrap());
}

#[test]
fn 历史外层与task锁等待期间撤权均在交付前拒绝() {
    for outer_wait in [true, false] {
        let fixture = Fixture::new(); let handle = fixture.handle();
        let entered = Arc::new(std::sync::Barrier::new(2)); let release = Arc::new(std::sync::Barrier::new(2));
        let checked = Arc::new(std::sync::Barrier::new(2)); let resume = Arc::new(std::sync::Barrier::new(2));
        let mut owner = HistoryAuthority::new(&fixture, HistoryFault::None);
        if outer_wait { owner.before_owner = Some((entered.clone(), release.clone())); }
        else { owner.before_callback = Some((entered.clone(), release.clone())); owner.before_task = Some((checked.clone(), resume.clone())); }
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| observe_with(&fixture, &handle, &owner).map(|_| ()).expect_err("等待后必须重验"));
            entered.wait();
            if outer_wait {
                owner.invalidated.store(true, Ordering::SeqCst); release.wait();
            } else {
                let task = fixture.tasks.inner.state.lock(); release.wait(); checked.wait();
                owner.invalidated.store(true, Ordering::SeqCst); resume.wait(); drop(task);
            }
            let failure = action_failure(worker.join().unwrap());
            assert!(!failure.action_may_have_completed && failure.completion_audit == ExternalAuditStatus::NotEntered);
        });
    }
}

#[test]
fn 历史最多一秒窗口包括初始快照和外层等待且不采用owner长租约() {
    let fixture = Fixture::new(); let handle = fixture.handle();
    let entered = Arc::new(std::sync::Barrier::new(2)); let release = Arc::new(std::sync::Barrier::new(2));
    let mut owner = HistoryAuthority::new(&fixture, HistoryFault::None); owner.before_owner = Some((entered.clone(), release.clone()));
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| observe_with(&fixture, &handle, &owner).map(|_| ()).expect_err("长租约不能刷新初始截止"));
        entered.wait(); std::thread::sleep(Duration::from_millis(MAX_ACCESS_MS + 20)); release.wait();
        let failure = action_failure(worker.join().unwrap()); assert!(!failure.action_may_have_completed);
    });
    let owner = HistoryAuthority::new(&fixture, HistoryFault::Expired);
    assert!(observe_with(&fixture, &handle, &owner).is_err());
}

#[test]
fn 最终rename撤销历史_acl保持领域零替换但不倒改已经发生的原取消() {
    let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
    let owner = HistoryAuthority::new(&fixture, HistoryFault::RevokeAtPublish);
    let before = std::fs::read(fixture.root.join(COLLECTION).join("state.json")).unwrap();
    let failure = fixture.request_at(NOW + 2000, |request| action_failure(fixture.tasks.cancel(&handle, request,
        &fixture.services(), Some(&owner)).map(|_| ()).expect_err("rename 前失权必须拒绝")));
    assert_eq!(owner.publish_checks.load(Ordering::SeqCst), 1);
    assert!(failure.original_cancel == ExternalCommitStatus::Confirmed && failure.domain_commit == ExternalCommitStatus::RejectedBeforePublish);
    assert!(failure.action_may_have_completed && failure.completion_audit == ExternalAuditStatus::NotEntered);
    assert_eq!(before, std::fs::read(fixture.root.join(COLLECTION).join("state.json")).unwrap());
    let original = fixture.ledger.get(handle.operation_id()).unwrap().unwrap();
    assert!(original.admission_closed() && original.effect() == EffectState::Unknown, "原取消不倒改成零效果");
}

#[test]
fn 历史提交后失权或返回错误分别报告已确认领域和审计并拒绝交付() {
    for (fault, cancel) in [(HistoryFault::RevokeAfter, true), (HistoryFault::ErrAfter, true),
        (HistoryFault::RevokeAfter, false), (HistoryFault::ErrAfter, false)] {
        let fixture = Fixture::new(); let handle = fixture.handle(); let owner = HistoryAuthority::new(&fixture, fault);
        let error = if cancel {
            fixture.request_at(NOW + 2000, |request| fixture.tasks.cancel(&handle, request,
                &fixture.services(), Some(&owner)).map(|_| ()).expect_err("提交后失权不能交付"))
        } else { observe_with(&fixture, &handle, &owner).map(|_| ()).expect_err("观察完成后失权同样不交付") };
        let failure = action_failure(error);
        assert!(failure.action_may_have_completed && !failure.delivery_authorized
            && failure.completion_audit == ExternalAuditStatus::Recorded);
        let expected = if cancel { ExternalCommitStatus::Confirmed } else { ExternalCommitStatus::NotEntered };
        assert!(failure.domain_commit == expected && failure.original_cancel == expected);
        assert_eq!(durable(&fixture).tasks[0].closed, cancel);
        assert!(fixture.tasks.inner.unavailable.load(Ordering::SeqCst));
        assert!(ExternalTaskStore::open(&fixture.root).is_err());
    }
}

#[test]
fn 完成审计真实文件失败不把领域与原取消已提交包装成普通拒绝() {
    let fixture = Fixture::new(); let handle = fixture.handle();
    let log = fixture.root.join("dispatch_audit").join(format!("{}.jsonl", fixture.owner.session_id));
    std::fs::create_dir_all(&log).unwrap();
    let failure = fixture.request_at(NOW + 2000, |request| action_failure(fixture.tasks.cancel(&handle, request,
        &fixture.services(), Some(&fixture.member)).map(|_| ()).expect_err("审计失败不能交付")));
    assert!(failure.domain_commit == ExternalCommitStatus::Confirmed && failure.original_cancel == ExternalCommitStatus::Confirmed
        && failure.completion_audit == ExternalAuditStatus::Unknown && failure.action_may_have_completed);
    assert!(durable(&fixture).tasks[0].closed);
}

#[test]
fn 历史owner在写后panic通过_drop保持关闩及实际关闭事实() {
    let fixture = Fixture::new(); let handle = fixture.handle(); let owner = HistoryAuthority::new(&fixture, HistoryFault::PanicAfter);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fixture.request_at(NOW + 2000, |request| { let _ = fixture.tasks.cancel(&handle, request, &fixture.services(), Some(&owner)); });
    }));
    assert!(result.is_err() && fixture.tasks.inner.unavailable.load(Ordering::SeqCst));
    assert!(durable(&fixture).tasks[0].closed);
    assert!(ExternalTaskStore::open(&fixture.root).is_err());
}

#[test]
fn 当前成员owner零次多次或吞掉callback失败都不能伪造prepare成功() {
    for fault in [OwnerFault::Zero, OwnerFault::Twice, OwnerFault::Swallow] {
        let fixture = Fixture::new();
        let existing = if fault == OwnerFault::Swallow { Some(fixture.handle()) } else { None };
        *fixture.member.fault.lock() = fault;
        let failure = fixture.request_at(NOW, |request| action_failure(fixture.tasks.prepare_start(&fixture.queued,
            &fixture.participant, request, &fixture.services(), Some(&fixture.member)).map(|_| ()).expect_err("坏 owner 不得成功")));
        if fault == OwnerFault::Twice {
            assert!(failure.action_may_have_completed && failure.domain_commit == ExternalCommitStatus::Confirmed);
            assert!(fixture.tasks.inner.unavailable.load(Ordering::SeqCst));
        } else { assert!(!failure.action_may_have_completed); }
        assert_eq!(durable(&fixture).tasks.len(), usize::from(fault != OwnerFault::Zero));
        drop(existing);
    }
}

#[test]
fn prepare和answer提交后成员失权或返回_err均带不可逆状态而不补票() {
    for answer in [false, true] {
        for fault in [OwnerFault::ErrAfter, OwnerFault::RevokeAfter] {
            let fixture = Fixture::new();
            let handle = if answer { let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a"); fixture.question(&handle, "clarification"); Some(handle) } else { None };
            *fixture.member.fault.lock() = fault;
            let error = fixture.request_at(NOW + 2000, |request| {
                if let Some(handle) = &handle {
                    fixture.tasks.record_answer_attempt(handle, 3, "question-a", &uuid::Uuid::new_v4().to_string(), "只回本任务",
                        request, &fixture.services(), Some(&fixture.member)).map(|_| ()).expect_err("回答提交后失权不能交付")
                } else {
                    fixture.tasks.prepare_start(&fixture.queued, &fixture.participant, request,
                        &fixture.services(), Some(&fixture.member)).map(|_| ()).expect_err("prepare提交后失权不能交付")
                }
            });
            let failure = action_failure(error);
            assert!(failure.domain_commit == ExternalCommitStatus::Confirmed && failure.action_may_have_completed);
            if answer {
                assert!(failure.root_accounting == ExternalCommitStatus::Confirmed);
                assert!(durable(&fixture).tasks[0].question.as_ref().unwrap().reply.is_some());
            }
            assert!(ExternalTaskStore::open(&fixture.root).is_err());
        }
    }
}

#[test]
fn 原响应owner零多次吞错和提交后_err均不交付错误贡献() {
    for fault in [OwnerFault::Zero, OwnerFault::Twice, OwnerFault::Swallow, OwnerFault::ErrAfter] {
        let fixture = Fixture::new(); let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
        let mut origin = fixture.event(&handle, 1, json!({"kind":"progress","text":"contribution"}));
        if fault == OwnerFault::Swallow { origin.bytes = b"invalid".to_vec(); }
        let owner = FaultOrigin { origin: &origin, fault };
        let error = fixture.request_at(NOW + 1200, |request| fixture.tasks.receive_event(&handle, 2, request,
            &fixture.services(), Some(&fixture.member), Some(&owner)).map(|_| ()).expect_err("坏原响应 owner 不得交付"));
        let failure = action_failure(error);
        let committed = matches!(fault, OwnerFault::Twice | OwnerFault::ErrAfter);
        assert_eq!(durable(&fixture).tasks[0].contributions.len(), usize::from(committed));
        assert_eq!(failure.action_may_have_completed, committed);
        if committed { assert!(fixture.tasks.inner.unavailable.load(Ordering::SeqCst)); }
    }
}

#[test]
fn prepare回答及贡献写后panic均跨_drop保留事实和本进程关闩() {
    for phase in ["prepare", "answer", "contribution"] {
        let mut fixture = Fixture::new();
        let handle = if phase != "prepare" { let handle = fixture.handle(); fixture.bind_remote(&handle, "context-a");
            if phase == "answer" { fixture.question(&handle, "clarification"); } Some(handle) } else { None };
        if phase != "contribution" { *fixture.member.fault.lock() = OwnerFault::PanicAfter; }
        let origin = handle.as_ref().map(|handle| fixture.event(handle, 1, json!({"kind":"result","text":"写后panic"})));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fixture.request_at(NOW + 2000, |request| {
                match phase {
                    "prepare" => { let _ = fixture.tasks.prepare_start(&fixture.queued, &fixture.participant, request, &fixture.services(), Some(&fixture.member)); }
                    "answer" => { let _ = fixture.tasks.record_answer_attempt(handle.as_ref().unwrap(), 3, "question-a",
                        &uuid::Uuid::new_v4().to_string(), "答复", request, &fixture.services(), Some(&fixture.member)); }
                    _ => { let owner = FaultOrigin { origin: origin.as_ref().unwrap(), fault: OwnerFault::PanicAfter };
                        let _ = fixture.tasks.receive_event(handle.as_ref().unwrap(), 2, request, &fixture.services(), Some(&fixture.member), Some(&owner)); }
                }
            });
        }));
        assert!(result.is_err() && fixture.tasks.inner.unavailable.load(Ordering::SeqCst));
        let saved = durable(&fixture); assert_eq!(saved.tasks.len(), 1);
        if phase == "answer" { assert!(saved.tasks[0].question.as_ref().unwrap().reply.is_some()); }
        if phase == "contribution" { assert!(saved.tasks[0].result_received); }
        let weak = Arc::downgrade(&fixture.tasks.inner);
        let replacement = ExternalTaskStore::open(fixture.root.join("unrelated-for-drop")).unwrap();
        drop(std::mem::replace(&mut fixture.tasks, replacement));
        assert!(weak.upgrade().is_some(), "未知关闩不能因最后用户句柄 Drop 丢失");
        assert!(ExternalTaskStore::open(&fixture.root).is_err());
    }
}

#[test]
fn 临时文件同步后check发生panic时提交进入标记也能关闩且不猜目标零写() {
    let fixture = Fixture::new(); let handle = fixture.handle();
    let before = std::fs::read(fixture.root.join(COLLECTION).join("state.json")).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = fixture.tasks.attempt(|attempt| {
            let mut state = fixture.tasks.inner.state.lock(); let mut next = state.document.clone(); next.tasks[0].closed = true; bump(&mut next.tasks[0])?;
            fixture.tasks.commit(&mut state, next, attempt, &|| {
                let staged = std::fs::read_dir(fixture.root.join(COLLECTION))?.collect::<std::io::Result<Vec<_>>>()?.iter()
                    .any(|entry| entry.path().extension().is_some_and(|extension| extension == "tmp"));
                if staged { panic!("fixture: 完整临时写入/fsync后检查panic"); } Ok(())
            })
        });
    }));
    assert!(result.is_err() && fixture.tasks.inner.unavailable.load(Ordering::SeqCst));
    assert_eq!(before, std::fs::read(fixture.root.join(COLLECTION).join("state.json")).unwrap());
    assert!(fixture.ledger.get(handle.operation_id()).unwrap().unwrap().effect() == EffectState::NotSent);
    assert!(ExternalTaskStore::open(&fixture.root).is_err());
}

#[test]
fn 缺少历史loan或原取消借用明确拒绝且不回落裸授权快照() {
    let fixture = Fixture::new(); let handle = fixture.handle(); let empty = Member::new();
    assert!(observe_with(&fixture, &handle, &empty).is_err());
    let owner = HistoryAuthority::new(&fixture, HistoryFault::MissingCancel);
    let failure = fixture.request_at(NOW + 2000, |request| action_failure(fixture.tasks.cancel(&handle, request,
        &fixture.services(), Some(&owner)).map(|_| ()).expect_err("缺取消借用必须拒绝")));
    assert!(!failure.action_may_have_completed && failure.domain_commit == ExternalCommitStatus::NotEntered);
    assert!(!fixture.ledger.get(handle.operation_id()).unwrap().unwrap().admission_closed());
    assert!(!durable(&fixture).tasks[0].closed);
}

#[test]
fn 原取消借用自报_ok但未检查或未停止不能成为确认事实() {
    for fault in [HistoryFault::CancelWithoutChecks, HistoryFault::CancelSwallowsCheck] {
        let fixture = Fixture::new(); let handle = fixture.handle(); let owner = HistoryAuthority::new(&fixture, fault);
        let failure = fixture.request_at(NOW + 2000, |request| action_failure(fixture.tasks.cancel(&handle, request,
            &fixture.services(), Some(&owner)).map(|_| ()).expect_err("不能把 owner Ok 当作停止证明")));
        assert!(failure.original_cancel == ExternalCommitStatus::Unknown && failure.action_may_have_completed);
        assert!(failure.domain_commit == ExternalCommitStatus::NotEntered);
        assert_eq!(fixture.ledger.get(handle.operation_id()).unwrap().unwrap().admission_closed(), fault == HistoryFault::CancelSwallowsCheck);
        assert!(!durable(&fixture).tasks[0].closed && fixture.tasks.inner.unavailable.load(Ordering::SeqCst));
    }
}
