// 由 authorization::tests 引入；仅静态编写，尚未运行。所有存储均为仓库外隔离夹具。
use super::*;
use crate::connections::adapter_registry::AdapterAction;
use crate::connections::operation_ledger::{ConnectionOperationLedger, ConnectionOperationServices, OperationIntent};
use crate::connections::operation_recovery::ConnectionRecoveryOutcome;
use crate::connections::operation_state::{EffectState, ExecutionState, HostChange};

#[test]
fn 旧grant解析的正文不能借同目标同能力的较窄grant发送() {
    use crate::connections::outbound::{prepare_outbound, OutboundField, OutboundMaterialAllowance,
        OutboundMaterialSource, ResolvedOutboundMaterial};
    struct NoMaterials;
    impl OutboundMaterialSource for NoMaterials {
        fn resolve(&self, _: &ConnectionOperationOwner, _: &OutboundMaterialAllowance) -> Result<ResolvedOutboundMaterial> {
            anyhow::bail!("fixture: 不允许读取材料")
        }
    }
    let fixture = Fixture::new();
    let original_grant = fixture.grant();
    let payload = fixture.payload(&original_grant);
    let mut narrower = fixture.request.clone();
    narrower.outbound_policies[0].argument_fields.clear();
    let grant = fixture.store.issue(narrower, &fixture.permissions, NOW).unwrap();
    let policy = &grant.request().outbound_policies[0];
    assert!(prepare_outbound(&grant, &fixture.request.owner, &policy.destination, &policy.purpose_ref,
        &std::collections::BTreeMap::from([("$".into(), OutboundField::Argument(json!("doc-a")))]), &NoMaterials, NOW).is_err());
    fixture.store.revoke(original_grant.id(), 1, &fixture.request.owner, NOW + 1).unwrap();
    let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    // 账本登记本身不授权；即使内部调用方把旧正文登记在新的合法 grant 下，发送也须拒绝。
    let operation = ledger.prepare_outbound(association.clone(), &payload, None,
        OperationIntent { deadline_unix_ms: NOW + 500, budget_reservation_ref: "narrower-grant-reservation".into() }).unwrap().operation;
    let queued = ledger.record_host(operation.identity().operation_id(), operation.revision(), HostChange::transition(ExecutionState::Queued)).unwrap();
    assert!(fixture.dispatch(&grant, &association, &ledger, &queued, &payload).is_err());
    let current = ledger.get(operation.identity().operation_id()).unwrap().unwrap();
    assert_eq!(current.effect(), EffectState::NotSent);
    assert_eq!(current.revision(), queued.revision());
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 0);
    assert!(!ledger.resource_view(operation.identity().operation_id()).unwrap().unwrap().slot_held);
}

#[test]
fn 排队后的较紧准入不能沿用原较大并发或响应预留() {
    for tighten_concurrency in [true, false] {
        let mut fixture = Fixture::new(); fixture.request.capability.limits.max_concurrency = 2;
        fixture.set_effects(BTreeSet::from([CapabilityEffect::Read]));
        let grant = fixture.grant(); let association = fixture.association(&grant); let payload = fixture.payload(&grant);
        let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
        let operation = ledger.prepare_outbound(association.clone(), &payload, None,
            OperationIntent { deadline_unix_ms: NOW + 500, budget_reservation_ref: "queued-resource-reservation".into() }).unwrap().operation;
        let queued = ledger.record_host(operation.identity().operation_id(), operation.revision(), HostChange::transition(ExecutionState::Queued)).unwrap();
        fixture.use_admission(&grant, &association, |request| {
            fixture.reserve(&ledger, &queued, request).unwrap();
            let mut limits = request.capability.limits;
            if tighten_concurrency { limits.max_concurrency = 1; } else { limits.max_output_bytes = 32; }
            let capability = CapabilityAdmissionRequest { limits, ..*request.capability };
            let restricted = ConnectionGrantAdmission { capability: &capability, ..*request };
            assert!(ledger.begin_dispatch_authorized(operation.identity().operation_id(), queued.revision(), &restricted,
                &payload, None, &fixture.services()).is_err());
        });
        let current = ledger.get(operation.identity().operation_id()).unwrap().unwrap();
        assert_eq!(current.revision(), queued.revision()); assert_eq!(current.effect(), EffectState::NotSent);
        let resources = ledger.resource_view(operation.identity().operation_id()).unwrap().unwrap();
        assert!(!resources.slot_held); assert_eq!(resources.calls, 0); assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn HTTP领取两份许可后收紧并发_最终发送准入拒绝且保留未知占槽() {
    let mut fixture = Fixture::new(); fixture.request.capability.limits.max_concurrency = 2;
    fixture.set_effects(BTreeSet::from([CapabilityEffect::Read]));
    let grant = fixture.grant(); let payload = fixture.payload(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap(); let mut claimed = Vec::new();
    for index in 0..2 {
        let mut association = fixture.association(&grant); association.request_id = format!("http-queued-{index}");
        let operation = ledger.prepare_outbound(association.clone(), &payload, None, OperationIntent {
            deadline_unix_ms: NOW + 500, budget_reservation_ref: format!("http-queued-reservation-{index}") }).unwrap().operation;
        let queued = ledger.record_host(operation.identity().operation_id(), operation.revision(), HostChange::transition(ExecutionState::Queued)).unwrap();
        let http = fixture.use_admission(&grant, &association, |request| {
            fixture.reserve(&ledger, &queued, request).unwrap();
            ledger.begin_http_dispatch((queued.identity().operation_id(), queued.revision()), request, &payload, None, &fixture.services()).unwrap()
        });
        claimed.push((association, queued.identity().operation_id().to_owned(), http));
    }
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 2);
    for (association, operation, http) in &claimed {
        fixture.use_admission(&grant, association, |request| {
            ledger.check_http_dispatch_current(operation, &http.response_ref, request).unwrap();
            let capability = CapabilityAdmissionRequest { limits: crate::connections::capability::CapabilityLimits {
                max_concurrency: 1, ..request.capability.limits }, ..*request.capability };
            let tightened = ConnectionGrantAdmission { capability: &capability, ..*request };
            assert!(fixture.services().with_transport_admission(&tightened, AdapterAction::Invoke, None, |_, _, _|
                ledger.check_http_dispatch_current(operation, &http.response_ref, &tightened)).is_err());
        });
        let resources = ledger.resource_view(operation).unwrap().unwrap();
        assert!(resources.slot_held); assert_eq!(resources.pending_response_reads, 1); assert!(resources.remote_cost.is_none());
        assert_eq!(ledger.get(operation).unwrap().unwrap().effect(), EffectState::Unknown);
    }
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 2, "拒绝不重新领取、不退预算；未调用HTTP发送器");
}

#[test]
fn 重开拒绝无停止证据释放槽或抹掉已确认响应字节且不清未知预留() {
    let fixture = Fixture::new(); let grant = fixture.grant(); let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let sent = fixture.start_task(&ledger, &grant, &association); let id = sent.identity().operation_id();
    ledger.reserve_response_bytes(id, "confirmed-response").unwrap();
    ledger.account_response(id, "confirmed-response", 12).unwrap();
    ledger.reserve_response_bytes(id, "unknown-response").unwrap();
    let before = ledger.resource_view(id).unwrap().unwrap();
    let path = fixture.root.join("connection_operations/ledger.json");
    let original = std::fs::read(&path).unwrap(); drop(ledger);
    for corruption in ["released-slot", "forgotten-bytes"] {
        let mut document: Value = serde_json::from_slice(&original).unwrap();
        if corruption == "released-slot" { document["operations"][0]["resources"]["slotHeld"] = json!(false); }
        else { document["resourceRoots"][0]["transferredBytes"] = json!(0); }
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(ConnectionOperationLedger::open(&fixture.root).is_err(), "{corruption}");
    }
    std::fs::write(&path, original).unwrap();
    let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let current = reopened.get(id).unwrap().unwrap();
    assert_eq!(current.execution(), ExecutionState::Unknown); assert_eq!(current.effect(), EffectState::Unknown);
    let after = reopened.resource_view(id).unwrap().unwrap();
    assert!(after.slot_held); assert!(after.remote_cost.is_none());
    assert_eq!(after.transferred_bytes, before.transferred_bytes);
    assert_eq!(after.pending_response_bytes, before.pending_response_bytes);
    assert_eq!(after.pending_response_reads, 1);
}

struct RefuseAfterQueryCommit<'a>(&'a RootBudget);
impl ConnectionRootBudgetSource for RefuseAfterQueryCommit<'_> {
    fn check_current(&self, context: &ExecutionContext) -> Result<()> { self.0.check_current(context) }
    fn check_dispatched(&self, _: &ExecutionContext) -> Result<()> { anyhow::bail!("fixture: 查询已提交但最终根重检失败") }
    fn consume(&self, context: &ExecutionContext) -> Result<()> { self.0.consume(context) }
    fn account_cleanup(&self, context: &ExecutionContext) -> Result<()> { self.0.account_cleanup(context) }
}

#[test]
fn 查询提交后最终根重检失败会中断无人持有的领取而不退预算或重放() {
    let mut fixture = Fixture::new(); fixture.callback_task();
    let grant = fixture.grant(); let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let operation = fixture.start_task(&ledger, &grant, &association); let id = operation.identity().operation_id();
    let budget = RefuseAfterQueryCommit(&fixture.root_budget);
    fixture.use_admission(&grant, &association, |request| {
        let services = ConnectionOperationServices { root_budget: &budget, ..fixture.services() };
        assert!(ledger.begin_recovery_query(id, operation.revision(), request, &services).is_err());
    });
    let history = ledger.recovery_for_owner(id, grant.id(), &fixture.request.owner, &fixture.store, &fixture.permissions).unwrap();
    assert_eq!(history.len(), 1); assert!(history[0].interrupted); assert!(history[0].completed_at_ms.is_none());
    let first_query_ref = history[0].query_ref.clone();
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 2);
    let permit = fixture.use_admission(&grant, &association, |request|
        ledger.begin_recovery_query(id, operation.revision(), request, &fixture.services()).unwrap());
    assert_ne!(permit.query_ref, first_query_ref); drop(permit);
    let resources = ledger.resource_view(id).unwrap().unwrap();
    assert_eq!(resources.calls, 3); assert_eq!(resources.pending_response_reads, 2);
    assert!(resources.slot_held); assert!(resources.remote_cost.is_none());
    assert_eq!(ledger.get(id).unwrap().unwrap(), operation);
}

#[test]
fn 查询完整计量后交付前停止仍通知原监督器而保留已提交的回读事实() {
    let mut fixture = Fixture::new(); fixture.callback_task();
    let grant = fixture.grant(); let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let operation = fixture.start_task(&ledger, &grant, &association); let id = operation.identity().operation_id();
    let permit = fixture.use_admission(&grant, &association, |request|
        ledger.begin_recovery_query(id, operation.revision(), request, &fixture.services()).unwrap());
    let remote = permit.remote().clone();
    let permit = ledger.finish_recovery_query(permit, &remote, ConnectionRecoveryOutcome::TaskMissing, 12, NOW + 1, &fixture.audit).unwrap();
    fixture.use_admission(&grant, &association, |request| {
        let delivered = ConnectionGrantAdmission { now_ms: NOW + 1, ..*request };
        ledger.check_recovery_query_current(&permit, &delivered).unwrap();
    });
    ledger.cancel_for_owner(id, grant.id(), &fixture.request.owner, &fixture.store, &fixture.permissions).unwrap();
    assert!(permit.control.is_stopped(), "完成计量不能提前注销交付监督器");
    assert!(fixture.root_budget.check_dispatched(&fixture.context).is_ok(), "本例单操作停止不依赖根owner替身代判");
    fixture.use_admission(&grant, &association, |request| {
        let delivered = ConnectionGrantAdmission { now_ms: NOW + 1, ..*request };
        assert!(fixture.services().with_transport_admission(&delivered, AdapterAction::Status, None, |_, _, _|
            ledger.check_recovery_query_current(&permit, &delivered)).is_err());
    });
    drop(permit);
    let history = ledger.recovery_for_owner(id, grant.id(), &fixture.request.owner, &fixture.store, &fixture.permissions).unwrap();
    assert_eq!(history.len(), 1); assert_eq!(history[0].completed_at_ms, Some(NOW + 1)); assert!(!history[0].interrupted);
    assert_eq!(history[0].outcome, Some(ConnectionRecoveryOutcome::TaskMissing));
    let current = ledger.get(id).unwrap().unwrap();
    assert_eq!(current.effect(), EffectState::Unknown); assert!(!current.is_success()); assert!(!current.cancellation().local_stopped());
    let resources = ledger.resource_view(id).unwrap().unwrap();
    assert!(resources.slot_held); assert!(resources.remote_cost.is_none()); assert_eq!(resources.pending_response_reads, 0);
}

#[test]
fn 撤权已落盘但账本路径读取失败也中断活动等待而不伪造停止事实() {
    let fixture = Fixture::new(); let grant = fixture.grant(); let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let operation = fixture.start_task(&ledger, &grant, &association); let id = operation.identity().operation_id();
    let control = ledger.supervise_local(id, NOW).unwrap();
    let path = fixture.root.join("connection_operations"); let backup = fixture.root.join("saved-connection-operations");
    std::fs::rename(&path, &backup).unwrap();
    std::os::unix::fs::symlink("connection_operations", &path).unwrap();
    let result = fixture.store.revoke(grant.id(), 1, &fixture.request.owner, NOW + 1);
    std::fs::remove_file(&path).unwrap(); std::fs::rename(&backup, &path).unwrap();
    assert!(result.is_err()); assert!(control.is_stopped());
    assert!(!fixture.store.observe(grant.id(), &fixture.request.owner, &fixture.permissions).unwrap().active_at(NOW + 2));
    assert_eq!(ledger.get(id).unwrap().unwrap(), operation, "通知不能冒充已耐久提交的本地或远端停止");
    let resources = ledger.resource_view(id).unwrap().unwrap();
    assert!(resources.slot_held); assert!(resources.remote_cost.is_none());
    // 同一次撤销重试只收口停止传播，不撤回或重复发放 grant。
    fixture.store.revoke(grant.id(), 2, &fixture.request.owner, NOW + 2).unwrap();
    assert!(ledger.get(id).unwrap().unwrap().admission_closed());
}

#[test]
fn 集合目录丢失不能把仍存活的原账本和监督器当作没有活动() {
    let fixture = Fixture::new(); let grant = fixture.grant(); let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let operation = fixture.start_task(&ledger, &grant, &association); let id = operation.identity().operation_id();
    let control = ledger.supervise_local(id, NOW).unwrap();
    let before = serde_json::to_value(ledger.resource_view(id).unwrap()).unwrap();
    let path = fixture.root.join("connection_operations");
    std::fs::rename(&path, fixture.root.join("saved-live-ledger")).unwrap();
    let existing = ConnectionOperationLedger::open_existing(&fixture.root).unwrap().expect("仍有原进程写者");
    assert_eq!(existing.get(id).unwrap().unwrap(), operation);
    assert!(!path.exists(), "发现原写者本身不新建集合或发出动作");
    fixture.store.revoke(grant.id(), 1, &fixture.request.owner, NOW + 1).unwrap();
    assert!(control.is_stopped());
    let stopped = ledger.get(id).unwrap().unwrap();
    assert!(stopped.admission_closed()); assert_eq!(stopped.effect(), EffectState::Unknown);
    assert!(!stopped.cancellation().local_stopped());
    assert_eq!(serde_json::to_value(ledger.resource_view(id).unwrap()).unwrap(), before);
    drop(existing); drop(control); drop(ledger);
    let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
    assert_eq!(reopened.get(id).unwrap().unwrap(), stopped, "重开保留原幂等身份和停止记录，不重建空账本");
    assert_eq!(serde_json::to_value(reopened.resource_view(id).unwrap()).unwrap(), before);
}
