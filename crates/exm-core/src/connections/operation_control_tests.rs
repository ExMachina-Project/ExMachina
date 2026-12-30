// 由 authorization::tests 引入；仅编写，统一门禁前不运行。
use super::*;
use crate::connections::operation_control::ConnectionStopReason;
use crate::connections::operation_ledger::{ConnectionOperationLedger, OperationIntent};
use crate::connections::operation_state::{EffectState, ExecutionState};

fn core_for(fixture: &Fixture) -> crate::Core {
    let mut config = crate::config::ExmConfig::load(&fixture.root);
    config.data_dir = fixture.root.clone();
    config.agents_dir = fixture.root.join("entities");
    config.use_mock = true;
    config.experiments.connection_fabric.enabled = true;
    crate::Core::with_config(config).unwrap()
}

#[tokio::test]
async fn 配置关闭通知监督器但不伪造远端停止回收或费用归零() {
    let fixture = Fixture::new();
    let core = core_for(&fixture);
    let grant = fixture.grant(); let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let sent = fixture.start_task(&ledger, &grant, &association);
    let id = sent.identity().operation_id();
    let mut control = ledger.supervise_local(id, NOW).unwrap();
    let before = serde_json::to_value(ledger.resource_view(id).unwrap()).unwrap();
    let mut disabled = core.config().as_ref().clone();
    disabled.experiments.connection_fabric.enabled = false;
    core.apply_config(disabled.clone()).unwrap();
    assert!(!core.config().experiments.connection_fabric.enabled);
    assert_eq!(control.stopped().await, ConnectionStopReason::ConfigurationDisabled);
    let stopped = ledger.get_for_owner(id, grant.id(), &fixture.request.owner, &fixture.store, &fixture.permissions).unwrap().unwrap();
    assert!(stopped.admission_closed());
    assert_eq!(stopped.execution(), ExecutionState::Cancelled);
    assert_eq!(stopped.effect(), EffectState::Unknown);
    assert!(!stopped.cancellation().local_stopped());
    assert_eq!(stopped.cancellation(), sent.cancellation());
    assert_eq!(serde_json::to_value(ledger.resource_view(id).unwrap()).unwrap(), before);
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 1);
    // 幂等关闭不产生第二次状态/预算变化；重新打开开关也不复活原操作。
    core.apply_config(disabled.clone()).unwrap();
    assert_eq!(ledger.get(id).unwrap().unwrap().revision(), stopped.revision());
    disabled.experiments.connection_fabric.enabled = true;
    core.apply_config(disabled).unwrap();
    let payload = fixture.payload(&grant);
    assert!(fixture.dispatch(&grant, &association, &ledger, &stopped, &payload).is_err());
    assert!(ledger.get(id).unwrap().unwrap().admission_closed());
    assert_eq!(serde_json::to_value(ledger.resource_view(id).unwrap()).unwrap(), before);
}

#[tokio::test]
async fn 配置关闭拒绝排队中的迟到批准且无账本时不新建账本() {
    let mut fixture = Fixture::new();
    let core = core_for(&fixture);
    let mut disabled = core.config().as_ref().clone(); disabled.experiments.connection_fabric.enabled = false;
    core.apply_config(disabled.clone()).unwrap();
    assert!(!fixture.root.join("connection_operations").exists());
    fixture.set_effects(BTreeSet::from([CapabilityEffect::Write]));
    let grant = fixture.grant(); let association = fixture.association(&grant);
    let payload = fixture.payload(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let prepared = ledger.prepare_outbound(association, &payload, None,
        OperationIntent { deadline_unix_ms: NOW + 500, budget_reservation_ref: "pending-config-stop".into() }).unwrap().operation;
    let id = prepared.identity().operation_id();
    let action = ledger.prepare_approval(id, prepared.revision(), &fixture.request.owner).unwrap();
    core.apply_config(disabled).unwrap();
    assert_eq!(ledger.record_approval_decision(&action, true, NOW).unwrap(),
        crate::connections::approval::ConnectionApprovalDecision::Denied);
    let stopped = ledger.get(id).unwrap().unwrap();
    assert!(stopped.admission_closed()); assert_eq!(stopped.effect(), EffectState::NotSent);
    assert!(stopped.cancellation().local_stopped(), "未发送才可证明无需回收外部传输");
    assert_eq!(fixture.root_budget.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn 配置保存失败也保持本进程关闭且停止通知不恢复授权() {
    let fixture = Fixture::new(); let core = core_for(&fixture);
    let grant = fixture.grant(); let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let sent = fixture.start_task(&ledger, &grant, &association);
    let mut control = ledger.supervise_local(sent.identity().operation_id(), NOW).unwrap();
    let invalid_path = fixture.root.join("config-is-directory"); std::fs::create_dir(&invalid_path).unwrap();
    let mut disabled = core.config().as_ref().clone();
    disabled.experiments.connection_fabric.enabled = false; disabled.config_path = invalid_path;
    assert!(core.apply_config(disabled).is_err());
    assert!(!core.config().experiments.connection_fabric.enabled);
    assert_eq!(control.stopped().await, ConnectionStopReason::ConfigurationDisabled);
    assert!(!ledger.get(sent.identity().operation_id()).unwrap().unwrap().cancellation().local_stopped());
}

#[tokio::test]
async fn 关闭停止记录写盘失败保持关闭并中断所有共享监督器直到显式重开() {
    let fixture = Fixture::new(); let core = core_for(&fixture);
    let grant = fixture.grant(); let association = fixture.association(&grant);
    let ledger = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let sent = fixture.start_task(&ledger, &grant, &association);
    let id = sent.identity().operation_id().to_owned();
    let mut control = ledger.supervise_local(&id, NOW).unwrap();
    let before = serde_json::to_value(ledger.resource_view(&id).unwrap()).unwrap();
    let path = fixture.root.join("connection_operations/ledger.json");
    let backup = fixture.root.join("ledger-before-disable.json");
    std::fs::rename(&path, &backup).unwrap(); std::fs::create_dir(&path).unwrap();
    let mut disabled = core.config().as_ref().clone(); disabled.experiments.connection_fabric.enabled = false;
    assert!(core.apply_config(disabled).is_err());
    assert!(!core.config().experiments.connection_fabric.enabled);
    assert_eq!(control.stopped().await, ConnectionStopReason::Interrupted);
    assert!(ledger.get(&id).is_err());
    assert!(ConnectionOperationLedger::open(&fixture.root).is_err(), "活动监督器持有不可用账本，不能另开写者");
    std::fs::remove_dir(&path).unwrap(); std::fs::rename(backup, path).unwrap();
    drop(control); drop(ledger);
    let reopened = ConnectionOperationLedger::open(&fixture.root).unwrap();
    let restored = reopened.get(&id).unwrap().unwrap();
    assert!(restored.admission_closed()); assert_eq!(restored.effect(), EffectState::Unknown);
    assert!(!restored.cancellation().local_stopped());
    assert_eq!(serde_json::to_value(reopened.resource_view(&id).unwrap()).unwrap(), before);
}

#[tokio::test]
async fn 并发配置更新与存储目录热切换在写盘前拒绝() {
    let fixture = Fixture::new(); let core = core_for(&fixture);
    let mut config = core.config().as_ref().clone();
    config.experiments.connection_fabric.enabled = false;
    let path = config.config_path.clone();
    let before = std::fs::read(&path).ok();
    let lock = core.config_apply_lock.try_lock().unwrap();
    assert!(core.apply_config(config.clone()).is_err());
    assert_eq!(std::fs::read(&path).ok(), before);
    assert!(core.config().experiments.connection_fabric.enabled);
    drop(lock);
    let other_root = fixture.root.join("another-data-root"); std::fs::create_dir(&other_root).unwrap();
    config.data_dir = other_root.clone();
    assert!(core.apply_config(config).is_err());
    assert_eq!(std::fs::read(&path).ok(), before);
    assert!(!other_root.join("connection_operations").exists());
    assert!(!fixture.root.join("connection_operations").exists());
}
