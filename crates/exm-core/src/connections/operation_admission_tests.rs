// 仅由 authorization::tests 引入；真实注册表/共享配置/准入链的隔离用例，尚未运行。
use super::*;
use crate::connections::adapter_registry::{AdapterAction, AdapterCapabilityDeclaration, AdapterContract,
    AdapterHandshake, ConnectionAdapterRegistry};
use crate::connections::operation_admission::{ConnectionAdmissionAuthority, ConnectionExecutionGate, ConnectionExecutionPrerequisites};
use crate::connections::operation_state::{EffectState, ExecutionState};
use parking_lot::{Mutex, RwLock};

struct Prerequisites { ready: AtomicBool, checks: AtomicUsize }
impl ConnectionExecutionPrerequisites for Prerequisites {
    fn check_current(&self, context: &ExecutionContext, _: &crate::config::ExmConfig) -> Result<()> {
        self.checks.fetch_add(1, Ordering::SeqCst); context.validate()?;
        ensure!(self.ready.load(Ordering::SeqCst), "fixture: 执行底座未验收");
        Ok(())
    }
}
struct Authority {
    config: Arc<RwLock<Arc<crate::config::ExmConfig>>>,
    adapters: Arc<Mutex<ConnectionAdapterRegistry>>,
    prerequisites: Arc<Prerequisites>,
    gate: ConnectionExecutionGate,
    revision: u64,
}
impl Authority {
    fn new(fixture: &mut Fixture) -> Self {
        let mut config = crate::config::ExmConfig::load_readonly(&fixture.root); config.data_dir = fixture.root.clone();
        config.experiments.connection_fabric.enabled = true;
        let config = Arc::new(RwLock::new(Arc::new(config)));
        let mut adapters = ConnectionAdapterRegistry::default();
        adapters.register(AdapterContract { id: "admission-fixture".into(), version: CAPABILITY_CONTRACT_VERSION,
            target_kinds: std::collections::HashSet::from([ConnectionKind::Software]),
            actions: BTreeSet::from([AdapterAction::Invoke]), required_capabilities: BTreeSet::new(), max_capabilities: 4 }).unwrap();
        adapters.bind("admission-fixture", fixture.request.binding.clone(), "remote-instance-a".into()).unwrap();
        let adapters = Arc::new(Mutex::new(adapters));
        let prerequisites = Arc::new(Prerequisites { ready: AtomicBool::new(true), checks: AtomicUsize::new(0) });
        let gate = ConnectionExecutionGate::new(config.clone(), adapters.clone(), prerequisites.clone());
        let mut authority = Self { config, adapters, prerequisites, gate, revision: 0 };
        authority.refresh(fixture); authority.verify_current(fixture); authority
    }
    fn update_config(&self, change: impl FnOnce(&mut crate::config::ConnectionFabricConfig)) {
        let mut config = self.config.read().as_ref().clone();
        change(&mut config.experiments.connection_fabric);
        *self.config.write() = Arc::new(config);
    }
    fn refresh(&mut self, fixture: &Fixture) {
        self.revision += 1;
        let mut adapters = self.adapters.lock(); let ticket = adapters.begin_refresh(&fixture.request.binding).unwrap();
        let bytes = serde_json::to_vec(&AdapterHandshake { version: CAPABILITY_CONTRACT_VERSION,
            adapter_id: "admission-fixture".into(), remote_instance_id: "remote-instance-a".into(), revision: self.revision,
            capabilities: vec![AdapterCapabilityDeclaration { descriptor: fixture.request.capability.clone(), actions: BTreeSet::from([AdapterAction::Invoke]) }] }).unwrap();
        adapters.accept_handshake(ticket, &bytes, NOW, NOW + 5000).unwrap();
    }
    fn verify_current(&self, fixture: &mut Fixture) {
        let binding = &fixture.request.binding; let descriptor = &fixture.request.capability;
        let mut adapters = self.adapters.lock();
        let snapshot = adapters.check_current(binding, descriptor, AdapterAction::Invoke, NOW).unwrap().clone();
        for (claim, reference) in [(CapabilityEvidenceClaim::Detection, "current-detection"),
            (CapabilityEvidenceClaim::Contract, "current-contract"), (CapabilityEvidenceClaim::Effects, "current-effects")] {
            let evidence = HostCapabilityEvidence::new(snapshot.evidence_scope(), reference.into(), EvidenceOrigin::IsolatedFixture,
                claim, NOW, NOW + 10_000).unwrap();
            match claim {
                CapabilityEvidenceClaim::Detection => adapters.record_detection(binding, self.revision, &descriptor.id, evidence, NOW).unwrap(),
                CapabilityEvidenceClaim::Contract => adapters.record_verification(binding, self.revision, &descriptor.id, evidence, NOW).unwrap(),
                _ => adapters.record_effect_verification(binding, self.revision, &descriptor.id, descriptor.effects.clone(), evidence, NOW).unwrap(),
            }
        }
        fixture.snapshot = adapters.check_current(binding, descriptor, AdapterAction::Invoke, NOW).unwrap().clone();
    }
    fn probe(&self, fixture: &Fixture, grant: &ConnectionGrant, action: AdapterAction) -> Result<()> {
        let association = fixture.association(grant);
        fixture.use_admission(grant, &association, |request| fixture.services_with(&self.gate).with_admission(request, action, |_, _, _| Ok(())))
    }
}

#[test]
fn 开关依赖来源权限和动作都须通过且无新执行或额度消费() {
    let mut fixture = Fixture::new(); let authority = Authority::new(&mut fixture); let grant = fixture.grant();
    assert!(authority.probe(&fixture, &grant, AdapterAction::Invoke).is_ok());
    authority.update_config(|config| config.enabled = false);
    assert!(authority.probe(&fixture, &grant, AdapterAction::Invoke).is_err());
    authority.update_config(|config| config.enabled = true);
    authority.prerequisites.ready.store(false, Ordering::SeqCst);
    assert!(authority.probe(&fixture, &grant, AdapterAction::Invoke).is_err());
    authority.prerequisites.ready.store(true, Ordering::SeqCst);
    let checks = authority.prerequisites.checks.load(Ordering::SeqCst);
    fixture.permissions.allowed.store(false, Ordering::SeqCst);
    assert!(authority.probe(&fixture, &grant, AdapterAction::Invoke).is_err());
    assert_eq!(authority.prerequisites.checks.load(Ordering::SeqCst), checks, "来源 owner 拒绝后不能绕路执行");
    fixture.permissions.allowed.store(true, Ordering::SeqCst);
    assert!(authority.probe(&fixture, &grant, AdapterAction::Status).is_err());
    authority.update_config(|config| config.max_result_bytes = 128);
    assert!(authority.probe(&fixture, &grant, AdapterAction::Invoke).is_err());
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn 相同声明刷新不能沿用旧快照或重贴旧轮次宿主证明() {
    let mut fixture = Fixture::new(); let mut authority = Authority::new(&mut fixture); let grant = fixture.grant();
    let old_snapshot = fixture.snapshot.clone();
    let old_contract = HostCapabilityEvidence::new(old_snapshot.evidence_scope(), "old-contract".into(), EvidenceOrigin::IsolatedFixture,
        CapabilityEvidenceClaim::Contract, NOW, NOW + 10_000).unwrap();
    authority.refresh(&fixture);
    assert!(authority.probe(&fixture, &grant, AdapterAction::Invoke).is_err());
    assert!(authority.adapters.lock().record_verification(&fixture.request.binding, 1, &fixture.request.capability.id,
        old_contract.clone(), NOW).is_err());
    assert!(authority.adapters.lock().record_verification(&fixture.request.binding, authority.revision, &fixture.request.capability.id,
        old_contract, NOW).is_err(), "新清单版本也不能恢复旧作用域证明");
    authority.verify_current(&mut fixture); assert_ne!(fixture.snapshot, old_snapshot);
    let current_grant = fixture.grant();
    assert!(authority.probe(&fixture, &current_grant, AdapterAction::Invoke).is_ok());
    fixture.snapshot = old_snapshot;
    assert!(authority.probe(&fixture, &current_grant, AdapterAction::Invoke).is_err(), "即使新grant也不能提交旧宿主快照");
}

#[test]
fn 同绑定同声明的离线宿主快照不能冒充当前适配器快照() {
    let mut fixture = Fixture::new(); let offline = fixture.snapshot.clone();
    let authority = Authority::new(&mut fixture); let grant = fixture.grant(); fixture.snapshot = offline;
    assert!(authority.probe(&fixture, &grant, AdapterAction::Invoke).is_err());
}

#[test]
fn 准入同步段保持配置和适配器锁直到账本回调结束() {
    let mut fixture = Fixture::new(); let authority = Authority::new(&mut fixture); let grant = fixture.grant();
    let association = fixture.association(&grant); let called = AtomicUsize::new(0);
    fixture.use_admission(&grant, &association, |request| {
        fixture.services_with(&authority.gate).with_admission(request, AdapterAction::Invoke, |_, _, _| {
            assert!(authority.config.try_write().is_none()); assert!(authority.adapters.try_lock().is_none());
            called.fetch_add(1, Ordering::SeqCst); Ok(())
        }).unwrap();
    });
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(authority.config.try_write().is_some()); assert!(authority.adapters.try_lock().is_some());
}

#[tokio::test(start_paused = true)]
async fn 握手租约过期不能用仍有效的宿主证明和旧墙钟继续准入() {
    let mut fixture = Fixture::new(); let authority = Authority::new(&mut fixture); let grant = fixture.grant();
    let association = fixture.association(&grant); let started = tokio::time::Instant::now(); let called = AtomicBool::new(false);
    tokio::time::advance(std::time::Duration::from_millis(5001)).await;
    fixture.use_admission(&grant, &association, |request| {
        assert!(authority.gate.with_current(request, AdapterAction::Invoke, NOW + 10_000, started, &mut |_| {
            called.store(true, Ordering::SeqCst); Ok(())
        }).is_err());
    });
    assert!(!called.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn 内部提交窗口包含握手截止但保留原grant截止不改写业务期限() {
    let mut fixture = Fixture::new(); let authority = Authority::new(&mut fixture); let grant = fixture.grant();
    let association = fixture.association(&grant); let started = tokio::time::Instant::now();
    fixture.use_admission(&grant, &association, |request| {
        fixture.services_with(&authority.gate).with_admission(request, AdapterAction::Invoke, |_, grant_expires_at_ms, window| {
            assert_eq!(grant_expires_at_ms, NOW + 10_000, "不能把原grant的期限冒充成当前握手期限");
            assert_eq!(window.deadline(), started + std::time::Duration::from_millis(5000));
            Ok(())
        }).unwrap();
    });
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn 任务关联保证过期拒绝回调与恢复且不再消费根预算() {
    use crate::connections::capability::CapabilityGuarantee;
    use crate::connections::operation_callbacks::{CallbackScope, ConnectionCallbackEnvelope, ConnectionCallbackEvent};
    use crate::connections::operation_ledger::ConnectionOperationLedger;
    use crate::connections::operation_state::Observation;
    let mut fixture = Fixture::new(); fixture.callback_task();
    let guarantee = CapabilityGuarantee::TaskLifecycle;
    let evidence = HostCapabilityEvidence::new(fixture.snapshot.evidence_scope(), "short-task-proof".into(),
        EvidenceOrigin::IsolatedFixture, CapabilityEvidenceClaim::Guarantee(guarantee), NOW, NOW + 10).unwrap();
    fixture.snapshot.record_guarantee(guarantee, evidence, NOW).unwrap();
    let grant = fixture.grant(); let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let operation = fixture.start_task(&ledger, &grant, &association); let id = operation.identity().operation_id();
    let ticket = fixture.use_admission(&grant, &association, |request| ledger.issue_callback_ticket(id, operation.revision(),
        request, BTreeSet::from([CallbackScope::Progress]), NOW + 100, &fixture.services()).unwrap());
    let authorization = ticket.authorization().unwrap();
    let envelope = ConnectionCallbackEnvelope { ticket_ref: ticket.ticket_ref().into(), event_id: uuid::Uuid::new_v4().to_string(),
        sequence: 1, operation_revision: operation.revision().get(), remote: operation.remote().unwrap().clone(),
        event: ConnectionCallbackEvent::Observation { report: Observation::Running {} } };
    let calls = fixture.root_budget.calls.load(Ordering::SeqCst);
    fixture.use_admission(&grant, &association, |request| {
        let current = ConnectionGrantAdmission { now_ms: NOW + 11, ..*request };
        assert!(ledger.receive_callback(id, authorization.to_str().unwrap(), &serde_json::to_vec(&envelope).unwrap(),
            &current, &fixture.services()).is_err(), "旧票据和有效grant不能代替当前任务保证");
        assert!(ledger.begin_recovery_query(id, operation.revision(), &current, &fixture.services()).is_err());
    });
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), calls);
    assert_eq!(ledger.get(id).unwrap().unwrap(), operation);
}

enum BrokenAuthority { NoCallback, Duplicate, ExpiredWindow, RefuseAfterCommit }
impl ConnectionAdmissionAuthority for BrokenAuthority {
    fn with_current(&self, request: &ConnectionGrantAdmission<'_>, _: AdapterAction,
        grant_expires_at_ms: u64, checked_at: tokio::time::Instant,
        admitted: &mut dyn FnMut(tokio::time::Instant) -> Result<()>) -> Result<()> {
        if matches!(self, Self::NoCallback) { return Ok(()); }
        let mut window = ConnectionAdmissionWindow::new(request, grant_expires_at_ms, checked_at)?;
        if matches!(self, Self::ExpiredWindow) { window.tighten(tokio::time::Instant::now()); }
        let first = admitted(window.deadline());
        if matches!(self, Self::Duplicate) {
            // 即使错误被适配 owner 吞掉，服务自身也不能把重复提交当一次成功返回。
            let _ = admitted(window.deadline()); return first;
        }
        if matches!(self, Self::RefuseAfterCommit) {
            first?; anyhow::bail!("fixture: 原提交已完成但最终准入拒绝");
        }
        first
    }
}

#[test]
fn 准入owner遗漏重复回调或传入失效窗口均不能签发成功() {
    let fixture = Fixture::new(); let grant = fixture.grant(); let association = fixture.association(&grant);
    for (authority, expected_calls) in [(BrokenAuthority::NoCallback, 0), (BrokenAuthority::Duplicate, 1),
        (BrokenAuthority::ExpiredWindow, 0)] {
        let called = AtomicUsize::new(0);
        fixture.use_admission(&grant, &association, |request| {
            assert!(fixture.services_with(&authority).with_admission(request, AdapterAction::Invoke, |_, _, _| {
                called.fetch_add(1, Ordering::SeqCst); Ok(())
            }).is_err());
        });
        assert_eq!(called.load(Ordering::SeqCst), expected_calls);
    }
}

#[tokio::test]
async fn 发送_cas提交后最终准入失败零外发并关闭原操作但不回滚未知预留() {
    let fixture = Fixture::new(); let grant = fixture.grant(); let association = fixture.association(&grant);
    let sends = Arc::new(AtomicUsize::new(0)); let actual = sends.clone();
    let server = HttpServer::spawn(axum::Router::new().route("/", axum::routing::post(move || {
        let sends = actual.clone(); async move { sends.fetch_add(1, Ordering::SeqCst); axum::Json("unexpected") }
    }))).await;
    let (ledger, queued, dispatch) = fixture.try_prepare_http_using(&grant, &association, server.address, &BrokenAuthority::RefuseAfterCommit);
    assert!(dispatch.is_err()); assert_eq!(sends.load(Ordering::SeqCst), 0);
    let operation = ledger.get(queued.identity().operation_id()).unwrap().unwrap();
    assert!(operation.admission_closed()); assert_eq!(operation.effect(), EffectState::Unknown);
    let resources = ledger.resource_view(operation.identity().operation_id()).unwrap().unwrap();
    assert!(resources.slot_held); assert_eq!(resources.confidence, crate::connections::operation_resources::CostConfidence::Unknown);
    assert!(resources.remote_cost.is_none()); assert!(resources.pending_response_bytes > 0);
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 1);
    assert_eq!(resources.calls, 1);
    server.finish().await;
}

#[tokio::test]
async fn 已排队发送在开关关闭依赖失效刷新或来源失联后零_http外发() {
    for cause in ["disabled", "prerequisite", "refresh", "stale", "expired"] {
        let mut fixture = Fixture::new(); let mut authority = Authority::new(&mut fixture);
        let grant = fixture.grant(); let association = fixture.association(&grant); let sends = Arc::new(AtomicUsize::new(0)); let actual = sends.clone();
        let server = HttpServer::spawn(axum::Router::new().route("/", axum::routing::post(move || {
            let sends = actual.clone(); async move { sends.fetch_add(1, Ordering::SeqCst); axum::Json("readback") }
        }))).await;
        let (ledger, operation, dispatch) = fixture.prepare_http_using(&grant, &association, server.address, &authority.gate);
        match cause {
            "disabled" => authority.update_config(|config| config.enabled = false),
            "prerequisite" => authority.prerequisites.ready.store(false, Ordering::SeqCst),
            "refresh" => authority.refresh(&fixture),
            "stale" => authority.adapters.lock().invalidate(&fixture.request.binding, false).unwrap(),
            _ => {}
        }
        let result = fixture.run_http_using(&grant, &association, dispatch,
            if cause == "expired" { NOW + 6000 } else { NOW }, &authority.gate).await;
        assert!(result.is_err(), "{cause}"); assert_eq!(sends.load(Ordering::SeqCst), 0, "{cause}");
        let operation = ledger.get(operation.identity().operation_id()).unwrap().unwrap();
        assert!(operation.admission_closed()); assert_eq!(operation.effect(), EffectState::Unknown);
        assert!(ledger.resource_view(operation.identity().operation_id()).unwrap().unwrap().slot_held);
        assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 1, "排队已领取一次，拒绝不能重新扣数");
        server.finish().await;
    }
}

#[tokio::test]
async fn 实际回读后关闭开关拒绝正文交付但当前历史_acl仍可读取未知记录() {
    let mut fixture = Fixture::new(); let authority = Authority::new(&mut fixture);
    let grant = fixture.grant(); let association = fixture.association(&grant); let sends = Arc::new(AtomicUsize::new(0)); let actual = sends.clone();
    let server = HttpServer::spawn(axum::Router::new().route("/", axum::routing::post(move || {
        let sends = actual.clone(); async move { sends.fetch_add(1, Ordering::SeqCst); axum::Json("private-result") }
    }))).await;
    let (ledger, operation, dispatch) = fixture.prepare_http_using(&grant, &association, server.address, &authority.gate);
    let response = fixture.run_http_using(&grant, &association, dispatch, NOW, &authority.gate).await.unwrap();
    let now_ms = response.received_at_ms(); authority.update_config(|config| config.enabled = false);
    fixture.use_admission(&grant, &association, |request| {
        let current = ConnectionGrantAdmission { now_ms, ..*request };
        assert!(response.decode_json::<String>(&current, &fixture.services_with(&authority.gate)).is_err());
    });
    let historical = ledger.get_for_owner(operation.identity().operation_id(), grant.id(), &fixture.request.owner,
        &fixture.store, &fixture.permissions).unwrap().unwrap();
    assert_eq!(historical.execution(), ExecutionState::Unknown); assert!(!historical.is_success());
    assert_eq!(sends.load(Ordering::SeqCst), 1); assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 1);
    server.finish().await;
}
