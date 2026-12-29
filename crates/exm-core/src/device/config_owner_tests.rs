//! 配置生命周期 owner 的隔离 Core 组合夹具；仅编写，尚未运行。
//! 不 spawn 回收，不调用模型/网络/真实蓝牙；内存停止契约不是硬件验收。
use super::*;
use crate::{
    command::{CommandActor, CommandActorKind, CommandEntry},
    command_service::CommandTransportContext,
    config::ExmConfig,
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

mod rollback;

struct Directory {
    path: PathBuf,
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn isolated_config(root: &std::path::Path, mut config: ExmConfig) -> ExmConfig {
    config.config_path = root.join(".exmachina/config.json");
    config.data_dir = root.join("data");
    config.workspace_root = root.join("project");
    config.agents_dir = root.join("registry");
    config.memory_md_path = root.join("project/MEMORY.md");
    config.webui_dist = root.join("webui/dist");
    config.use_mock = true;
    config.memory_enabled = false;
    config.llm = Default::default();
    config.llm_profiles.clear();
    config.active_profile.clear();
    config.hooks = Default::default();
    config.security = Default::default();
    config.tools.custom.clear();
    config.mcp_servers.clear();
    config
}

#[derive(Clone, Copy)]
enum Outcome {
    Disconnected,
    Unknown,
    Error,
}

struct DisconnectProbe {
    inner: SimulatedAdapter,
    entered: tokio::sync::Notify,
    release: watch::Sender<bool>,
    calls: AtomicUsize,
    returned: AtomicUsize,
    received: Mutex<Vec<DeviceRecord>>,
    outcome: Outcome,
}
impl DisconnectProbe {
    fn new(outcome: Outcome) -> Self {
        let (release, _) = watch::channel(false);
        let inner = SimulatedAdapter::new("config-owner-fixture", DeviceTransport::Bluetooth);
        inner.set_online("idle-speaker", true);
        Self {
            inner,
            entered: tokio::sync::Notify::new(),
            release,
            calls: AtomicUsize::new(0),
            returned: AtomicUsize::new(0),
            received: Mutex::new(Vec::new()),
            outcome,
        }
    }
    fn allow_return(&self) {
        self.release.send_replace(true);
    }
}
#[async_trait]
impl DeviceAdapter for DisconnectProbe {
    fn id(&self) -> &str {
        "config-owner-fixture"
    }
    fn transports(&self) -> BTreeSet<DeviceTransport> {
        [DeviceTransport::Bluetooth].into_iter().collect()
    }
    fn capabilities(&self) -> BTreeSet<DeviceCapability> {
        [DeviceCapability::AudioOutput].into_iter().collect()
    }
    async fn discover(
        &self,
        request: &DiscoveryRequest,
    ) -> Result<Vec<DeviceCandidate>, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::discover(&self.inner, request).await
    }
    async fn pair(&self, candidate: &DeviceCandidate) -> Result<DeviceRecord, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::pair(&self.inner, candidate).await
    }
    async fn unpair(&self, record: &DeviceRecord) -> Result<(), DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::unpair(&self.inner, record).await
    }
    async fn connect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::connect(&self.inner, record).await
    }
    async fn status(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::status(&self.inner, record).await
    }
    async fn disconnect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.received.lock().push(record.clone());
        let mut release = self.release.subscribe();
        self.entered.notify_one();
        loop {
            let released = *release.borrow();
            if released {
                break;
            }
            release.changed().await.map_err(|_| {
                DeviceError::new(DeviceErrorCategory::Unavailable, "夹具停止确认通道已关闭")
            })?;
        }
        self.returned.fetch_add(1, Ordering::SeqCst);
        match self.outcome {
            Outcome::Disconnected => {
                <SimulatedAdapter as DeviceAdapter>::disconnect(&self.inner, record).await
            }
            Outcome::Unknown => Ok(DeviceStatus::Unknown),
            Outcome::Error => Err(DeviceError::new(
                DeviceErrorCategory::Unavailable,
                "内存后端无法证明停止",
            )),
        }
    }
}

struct Fixture {
    core: crate::Core,
    probe: Arc<DisconnectProbe>,
    original: DeviceRecord,
    root: Arc<Directory>,
}
impl Fixture {
    async fn new(outcome: Outcome) -> Self {
        let root = Arc::new(Directory {
            path: PathBuf::from("/tmp/opencode")
                .join(format!("device-config-owner-{}", crate::types::new_id())),
        });
        std::fs::create_dir_all(root.path.join("project")).unwrap();
        let original = DeviceRecord {
            id: "idle-speaker".into(),
            name: "内存闲置音响".into(),
            transport: DeviceTransport::Bluetooth,
            kind: DeviceKind::Speaker,
            endpoint: None,
            approved_addresses: BTreeSet::new(),
            adapter_id: Some("config-owner-fixture".into()),
            capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
            enabled: true,
            grants: vec![DeviceGrant {
                id: "scoped-grant".into(),
                device_id: "idle-speaker".into(),
                capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
                agent_id: Some("fixture-agent".into()),
                session_id: Some("original-session".into()),
                granted_at: crate::types::now_iso(),
                revoked_at: None,
            }],
        };
        let mut config = isolated_config(&root.path, ExmConfig::load_readonly(&root.path));
        config.nexus.links.clear();
        config.nexus.devices = vec![original.clone()];
        config.experiments = Default::default();
        config.experiments.device_connectivity.enabled = true;
        let core = crate::Core::with_config(config).unwrap();
        let probe = Arc::new(DisconnectProbe::new(outcome));
        core.devices().register_adapter(probe.clone()).unwrap();
        core.manage_device(
            &context(),
            DeviceManagement::Connect {
                device_id: original.id.clone(),
            },
        )
        .await
        .unwrap();
        assert!(
            !core.config().config_path.exists(),
            "连接不是配置首次保存许可"
        );
        assert!(core.devices().active_requests().is_empty());
        assert!(core.store.pending_devices().unwrap().is_empty());
        Self {
            root,
            core,
            probe,
            original,
        }
    }
    fn disabled(&self) -> ExmConfig {
        let mut next = (*self.core.config()).clone();
        next.experiments.device_connectivity.enabled = false;
        next
    }
    fn deleted(&self) -> ExmConfig {
        let mut next = (*self.core.config()).clone();
        next.nexus.devices.clear();
        next
    }
    fn saved(&self) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(&self.core.config().config_path).unwrap()).unwrap()
    }
}
fn context() -> CommandTransportContext {
    CommandTransportContext {
        entry: CommandEntry::Cli,
        authenticated: true,
        actor: CommandActor {
            id: "isolated-config-owner".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into()],
        },
        session: None,
        project: None,
        flow: None,
        capabilities: Vec::new(),
    }
}
fn unknown(error: &anyhow::Error) {
    assert_eq!(
        error
            .downcast_ref::<DeviceError>()
            .map(|error| error.category),
        Some(DeviceErrorCategory::CommitUnconfirmed),
        "{error:#}"
    );
}

#[tokio::test]
async fn sync_physical_changes_fail_before_first_write_revocation_or_adapter_dispatch() {
    let f = Fixture::new(Outcome::Disconnected).await;
    for persisted in [false, true] {
        if persisted {
            f.core.config().save_durable().unwrap();
        }
        let before = std::fs::read(&f.core.config().config_path).ok();
        for operation in ["disable", "delete", "rename", "revoke"] {
            let config = f.core.config();
            let service = f.core.devices();
            let generation = service.generation();
            let audits = service.audits();
            let pending = f.core.store.pending_devices().unwrap();
            let mut next = (*config).clone();
            next.max_concurrency += 1;
            match operation {
                "disable" => next.experiments.device_connectivity.enabled = false,
                "delete" => next.nexus.devices.clear(),
                "rename" => next.nexus.devices[0].name = "不能提前发布的新名称".into(),
                _ => next.nexus.devices[0].grants[0].revoked_at = Some(crate::types::now_iso()),
            }
            let error = f.core.apply_config(next).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("device_config_requires_async_owner"),
                "{error:#}"
            );
            assert!(Arc::ptr_eq(&config, &f.core.config()));
            assert_eq!(service.generation(), generation);
            assert_eq!(service.records(), vec![f.original.clone()]);
            assert_eq!(service.audits(), audits);
            assert_eq!(
                service.authorized_devices(
                    "fixture-agent",
                    "original-session",
                    DeviceCapability::AudioOutput
                ),
                vec![f.original.id.clone()]
            );
            assert_eq!(
                service.snapshots()[0].runtime.status,
                DeviceStatus::Connected
            );
            assert!(!service.has_pending_connection_reclaims());
            assert_eq!(f.core.store.pending_devices().unwrap(), pending);
            assert_eq!(std::fs::read(&config.config_path).ok(), before);
            assert_eq!(f.probe.calls.load(Ordering::SeqCst), 0);
            assert!(service.enabled());
        }
    }
}

#[tokio::test]
async fn async_disable_and_delete_hold_the_original_idle_adapter_and_both_locks_until_confirmed_disconnect(
) {
    for delete in [false, true] {
        let f = Fixture::new(Outcome::Disconnected).await;
        let service = f.core.devices();
        let original_adapter = service.adapter_for(&f.original).unwrap();
        let adapters = service.adapters();
        let next = if delete { f.deleted() } else { f.disabled() };
        let mut update = Box::pin(f.core.apply_config_async(next));
        assert_eq!(
            f.probe.calls.load(Ordering::SeqCst),
            0,
            "创建future不spawn回收"
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::select! { result = update.as_mut() => panic!("未收到停止证据不能返回成功：{result:?}"), _ = f.probe.entered.notified() => {} }
        }).await.unwrap();
        assert_eq!(f.probe.returned.load(Ordering::SeqCst), 0);
        assert_eq!(
            f.probe.received.lock().as_slice(),
            std::slice::from_ref(&f.original)
        );
        assert!(Arc::ptr_eq(&service, &f.core.devices()));
        assert_eq!(service.adapters(), adapters);
        assert!(Arc::ptr_eq(
            &original_adapter,
            &service.adapter_by_id("config-owner-fixture").unwrap()
        ));
        assert_eq!(
            service.runtimes.read()[&f.original.id].status,
            DeviceStatus::Unknown
        );
        assert!(!service.enabled());
        assert!(service.has_pending_connection_reclaims());
        assert!(service.management.try_lock().is_err());
        assert!(f.core.config_apply_lock.try_lock().is_err());
        let retirement = service.pending_connection_reclaims();
        let pending = f.core.store.pending_devices().unwrap();
        assert_eq!(retirement.len(), 1);
        assert!(pending.contains(retirement[0]["requestId"].as_str().unwrap()));
        assert!(pending.contains(retirement[0]["originRequestId"].as_str().unwrap()));
        if delete {
            assert!(f.core.config().nexus.devices.is_empty());
            assert!(serde_json::from_value::<crate::config::NexusConfig>(
                f.saved()["nexus"].clone()
            )
            .unwrap()
            .devices
            .is_empty());
        } else {
            assert!(!f.core.config().experiments.device_connectivity.enabled);
            assert_eq!(
                f.saved()["experiments"]["deviceConnectivity"]["enabled"],
                false
            );
        }
        let saved = std::fs::read(&f.core.config().config_path).unwrap();
        unknown(&f.core.apply_config((*f.core.config()).clone()).unwrap_err());
        unknown(
            &f.core
                .apply_config_async((*f.core.config()).clone())
                .await
                .unwrap_err(),
        );
        let expected = f.core.config();
        unknown(
            &f.core
                .apply_config_if_current(&expected, (*expected).clone())
                .unwrap_err(),
        );
        unknown(
            &f.core
                .apply_config_async_if_current(&expected, (*expected).clone())
                .await
                .unwrap_err(),
        );
        for command in [
            DeviceManagement::Status {
                device_id: f.original.id.clone(),
            },
            DeviceManagement::Revoke {
                device_id: f.original.id.clone(),
            },
            DeviceManagement::Unpair {
                device_id: f.original.id.clone(),
            },
        ] {
            assert_eq!(
                f.core
                    .manage_device(&context(), command)
                    .await
                    .unwrap_err()
                    .category,
                DeviceErrorCategory::Conflict
            );
        }
        assert_eq!(std::fs::read(&f.core.config().config_path).unwrap(), saved);
        assert_eq!(f.core.store.pending_devices().unwrap(), pending);
        f.probe.allow_return();
        tokio::time::timeout(Duration::from_secs(1), update.as_mut())
            .await
            .unwrap()
            .unwrap();
        drop(update);
        assert_eq!(f.probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(f.probe.returned.load(Ordering::SeqCst), 1);
        assert!(!service.has_pending_connection_reclaims());
        assert!(f.core.store.pending_devices().unwrap().is_empty());
        assert!(!service.is_closed());
        if delete {
            assert!(service.records().is_empty());
            assert!(!service.runtimes.read().contains_key(&f.original.id));
        } else {
            assert_eq!(
                service.snapshots()[0].runtime.status,
                DeviceStatus::Disconnected
            );
        }
        f.core
            .apply_config_async((*f.core.config()).clone())
            .await
            .unwrap();
        assert_eq!(f.probe.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn an_existing_management_owner_blocks_config_before_first_write_or_retirement() {
    let f = Fixture::new(Outcome::Disconnected).await;
    let service = f.core.devices();
    let ctx = context();
    let mut disconnect = Box::pin(f.core.manage_device(
        &ctx,
        DeviceManagement::Disconnect {
            device_id: f.original.id.clone(),
        },
    ));
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::select! { result = disconnect.as_mut() => panic!("停止确认前管理不得完成：{result:?}"), _ = f.probe.entered.notified() => {} }
    }).await.unwrap();
    let pending = f.core.store.pending_devices().unwrap();
    let config = f.core.config();
    assert!(f
        .core
        .apply_config(f.disabled())
        .unwrap_err()
        .to_string()
        .contains("设备管理进行中"));
    assert!(f
        .core
        .apply_config_async(f.disabled())
        .await
        .unwrap_err()
        .to_string()
        .contains("设备管理进行中"));
    assert!(Arc::ptr_eq(&config, &f.core.config()));
    assert!(!config.config_path.exists());
    assert!(!service.has_pending_connection_reclaims());
    assert_eq!(service.records(), vec![f.original.clone()]);
    assert_eq!(f.core.store.pending_devices().unwrap(), pending);
    f.probe.allow_return();
    disconnect.await.unwrap();
    assert!(f.core.store.pending_devices().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_disconnect_preserves_saved_config_unknown_runtime_and_pending_without_online_replay(
) {
    for outcome in [Outcome::Unknown, Outcome::Error] {
        let f = Fixture::new(outcome).await;
        let service = f.core.devices();
        f.probe.allow_return();
        let error = f.core.apply_config_async(f.disabled()).await.unwrap_err();
        unknown(&error);
        assert!(error
            .downcast_ref::<DeviceError>()
            .unwrap()
            .request_id
            .is_some());
        assert!(service.is_closed());
        assert!(!f.core.config().experiments.device_connectivity.enabled);
        assert_eq!(
            f.saved()["experiments"]["deviceConnectivity"]["enabled"],
            false
        );
        assert_eq!(service.snapshots()[0].runtime.status, DeviceStatus::Unknown);
        assert!(service.has_pending_connection_reclaims());
        assert_eq!(service.pending_connection_reclaims()[0]["attempted"], true);
        assert_eq!(
            service.pending_connection_reclaims()[0]["adapterId"],
            "config-owner-fixture"
        );
        let pending = f.core.store.pending_devices().unwrap();
        assert!(pending.len() >= 2);
        let saved = std::fs::read(&f.core.config().config_path).unwrap();
        let audits = f.core.store.device_audits().unwrap();
        for enabled in [false, true] {
            let mut retry = (*f.core.config()).clone();
            retry.experiments.device_connectivity.enabled = enabled;
            retry.max_concurrency += 1;
            unknown(&f.core.apply_config_async(retry).await.unwrap_err());
        }
        assert_eq!(f.probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(f.core.store.pending_devices().unwrap(), pending);
        assert_eq!(f.core.store.device_audits().unwrap(), audits);
        assert_eq!(std::fs::read(&f.core.config().config_path).unwrap(), saved);
        let root = f.root.clone();
        let config = (*f.core.config()).clone();
        let probe = f.probe.clone();
        drop(service);
        drop(f);
        let reopened = crate::Core::with_config(config).unwrap();
        assert!(
            reopened.devices().owner_lease.lock().is_some(),
            "必须是旧owner已释放后的真实重开"
        );
        assert!(reopened.devices().is_closed());
        assert_eq!(reopened.store.pending_devices().unwrap(), pending);
        reopened.devices().register_adapter(probe.clone()).unwrap();
        unknown(
            &reopened
                .apply_config_async((*reopened.config()).clone())
                .await
                .unwrap_err(),
        );
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            reopened.devices().snapshots()[0].runtime.status,
            DeviceStatus::Unknown
        );
        drop(reopened);
        drop(root);
    }
}

#[tokio::test]
async fn dropping_the_config_future_keeps_unknown_durable_reservations_and_does_not_leave_a_spawned_reclaimer(
) {
    let f = Fixture::new(Outcome::Disconnected).await;
    let service = f.core.devices();
    let mut update = Box::pin(f.core.apply_config_async(f.deleted()));
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::select! { result = update.as_mut() => panic!("未确认断开不能完成：{result:?}"), _ = f.probe.entered.notified() => {} }
    }).await.unwrap();
    let pending = f.core.store.pending_devices().unwrap();
    assert!(pending.len() >= 2);
    assert_eq!(
        service.runtimes.read()[&f.original.id].status,
        DeviceStatus::Unknown
    );
    assert!(f.core.config().nexus.devices.is_empty());
    drop(update);
    assert!(service.is_closed());
    assert!(f
        .core
        .store
        .pending_devices()
        .unwrap()
        .is_superset(&pending));
    assert_eq!(
        service.runtimes.read()[&f.original.id].status,
        DeviceStatus::Unknown
    );
    assert_eq!(service.pending_connection_reclaims()[0]["attempted"], true);
    f.probe.allow_return();
    tokio::task::yield_now().await;
    assert_eq!(f.probe.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.probe.returned.load(Ordering::SeqCst),
        0,
        "丢弃owner不能有后台回收继续发布"
    );
    let pending = f.core.store.pending_devices().unwrap();
    let saved = std::fs::read(&f.core.config().config_path).unwrap();
    unknown(
        &f.core
            .apply_config_async((*f.core.config()).clone())
            .await
            .unwrap_err(),
    );
    assert_eq!(f.core.store.pending_devices().unwrap(), pending);
    assert_eq!(std::fs::read(&f.core.config().config_path).unwrap(), saved);
    let root = f.root.clone();
    let config = (*f.core.config()).clone();
    let probe = f.probe.clone();
    drop(service);
    drop(f);
    let reopened = crate::Core::with_config(config).unwrap();
    assert!(reopened.devices().owner_lease.lock().is_some());
    assert!(reopened.devices().is_closed());
    assert_eq!(reopened.store.pending_devices().unwrap(), pending);
    assert!(reopened.devices().records().is_empty());
    reopened.devices().register_adapter(probe.clone()).unwrap();
    unknown(
        &reopened
            .apply_config_async((*reopened.config()).clone())
            .await
            .unwrap_err(),
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    assert_eq!(probe.returned.load(Ordering::SeqCst), 0);
    drop(reopened);
    drop(root);
}

#[tokio::test]
async fn unresponsive_idle_disconnect_has_a_real_bound_and_cannot_be_retried_as_a_new_config_save()
{
    let f = Fixture::new(Outcome::Disconnected).await;
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        f.core.apply_config_async(f.disabled()),
    )
    .await
    .expect("未响应的断开必须由生产有界owner结束，而不是永久pending")
    .unwrap_err();
    unknown(&error);
    let service = f.core.devices();
    assert!(service.is_closed());
    assert!(service.has_pending_connection_reclaims());
    assert_eq!(service.snapshots()[0].runtime.status, DeviceStatus::Unknown);
    let pending = f.core.store.pending_devices().unwrap();
    assert!(pending.len() >= 2);
    f.probe.allow_return();
    tokio::task::yield_now().await;
    unknown(
        &f.core
            .apply_config_async((*f.core.config()).clone())
            .await
            .unwrap_err(),
    );
    assert_eq!(f.probe.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.probe.returned.load(Ordering::SeqCst), 0);
    assert_eq!(f.core.store.pending_devices().unwrap(), pending);
}
