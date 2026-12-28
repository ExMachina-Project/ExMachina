//! 仅编写的隔离配置闭环；只使用内存适配器契约，不调用真实设备、模型或生产管理面。
use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use exm_core::{
    config::{DeviceConnectivityConfig, ExmConfig},
    Core,
};
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;

struct Directory {
    path: PathBuf,
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
struct Fixture {
    core: Arc<Core>,
    app: Router,
    root: Arc<Directory>,
}
impl Fixture {
    fn new() -> Self {
        let root = PathBuf::from("/tmp/opencode")
            .join(format!("device-config-api-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let mut config = ExmConfig::load(&root);
        config.use_mock = true;
        config.data_dir = root.join("data");
        config.workspace_root = root.join("project");
        config.agents_dir = root.join("registry");
        config.memory_md_path = root.join("project/MEMORY.md");
        config.security = Default::default();
        config.security.auth_key = "fixture-device-config-key".into();
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        config.memory_enabled = false;
        config.llm = Default::default();
        config.llm_profiles.clear();
        config.active_profile.clear();
        config.hooks = Default::default();
        config.tools.custom.clear();
        config.experiments = Default::default();
        config.experiments.device_connectivity.max_discovery_secs = 19;
        config.experiments.device_connectivity.max_audio_bytes = 8192;
        config.experiments.device_connectivity.max_image_bytes = 4096;
        let core = Arc::new(Core::with_config(config).unwrap());
        let app = crate::build_router(core.clone());
        Self {
            root: Arc::new(Directory { path: root }),
            core,
            app,
        }
    }
    async fn call(&self, method: &str, body: Value) -> (StatusCode, Value) {
        self.request(method, "/api/config", body).await
    }
    async fn request(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let workspace = self.root.path.join("project").canonicalize().unwrap();
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("x-auth-key", "fixture-device-config-key")
            .header("X-Exm-Workspace", workspace.to_str().unwrap())
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
}

#[test]
fn 嵌套设备配置省略保留_非法字段类型和边界写前拒绝() {
    let current = DeviceConnectivityConfig {
        max_discovery_secs: 7,
        max_image_bytes: 4096,
        ..Default::default()
    };
    let enabled = current.patched(&json!({"enabled":true})).unwrap();
    assert!(enabled.enabled);
    assert_eq!(enabled.max_discovery_secs, 7);
    assert_eq!(enabled.max_image_bytes, 4096);
    assert_eq!(enabled.patched(&json!({})).unwrap(), enabled);
    for bad in [
        Value::Null,
        json!(true),
        json!([]),
        json!({"enabled":null}),
        json!({"enabled":"false"}),
        json!({"maxImageBytes":0}),
        json!({"maxImageEdge":63}),
        json!({"maxDiscoverySecs":301}),
        json!({"maxDiscoveryResults":-1}),
        json!({"captureIntervalSecs":1.5}),
        json!({"endpoint":"http://unapproved"}),
    ] {
        assert!(enabled.patched(&bad).is_err(), "{bad}");
    }
    let omitted: PartialExperiments = serde_json::from_value(json!({"superAgent":true})).unwrap();
    assert!(omitted.device_connectivity.is_none());
    let explicit_null: PartialExperiments =
        serde_json::from_value(json!({"deviceConnectivity":null})).unwrap();
    assert_eq!(explicit_null.device_connectivity, Some(Value::Null));
}

#[tokio::test]
async fn 管理配置真实回显启停_限额省略不复位且非法提交无旁效() {
    let fixture = Fixture::new();
    let (status, before) = fixture.call("GET", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let expected = before["experiments"]["deviceConnectivity"].clone();
    assert_eq!(expected["enabled"], false);
    assert_eq!(expected["maxDiscoverySecs"], 19);
    assert_eq!(expected["maxAudioBytes"], 8192);
    let patch = |value: Value| json!({"experiments":{"deviceConnectivity":value}});
    for enabled in [true, false] {
        let (status, receipt) = fixture.call("PUT", patch(json!({"enabled":enabled}))).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(
            fixture
                .core
                .config()
                .experiments
                .device_connectivity
                .enabled,
            enabled
        );
        let (_, after) = fixture.call("GET", Value::Null).await;
        let mut changed = expected.clone();
        changed["enabled"] = json!(enabled);
        assert_eq!(after["experiments"]["deviceConnectivity"], changed);
        assert_eq!(fixture.core.devices().config().enabled, enabled);
        assert!(fixture.core.devices().records().is_empty());
    }
    for bad in [
        Value::Null,
        json!({"enabled":null}),
        json!({"maxAudioBytes":0}),
        json!({"unknown":true}),
    ] {
        let old = fixture
            .core
            .config()
            .experiments
            .device_connectivity
            .clone();
        let (status, error) = fixture
            .call(
                "PUT",
                json!({"experiments":{"superAgent":true,"deviceConnectivity":bad}}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(fixture.core.config().experiments.device_connectivity, old);
        assert!(!fixture.core.config().experiments.super_agent);
    }
}

#[cfg(unix)]
mod config_owner_regression {
    use super::*;
    use crate::device_api::test_evidence;
    use exm_core::device::{
        DeviceAdapter, DeviceCandidate, DeviceCapability, DeviceError, DeviceErrorCategory,
        DeviceGrant, DeviceKind, DeviceRecord, DeviceService, DeviceStatus, DeviceTransport,
        DiscoveryRequest, SimulatedAdapter,
    };
    use std::{
        collections::BTreeSet,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use tokio::sync::{watch, Mutex, Notify};

    #[derive(Clone, Copy)]
    enum Outcome {
        Disconnected,
        Unknown,
        Error,
    }

    // 内存停止契约探针，不是生产蓝牙支持或真实设备停止证据。
    struct IdleAdapter {
        inner: SimulatedAdapter,
        entered: Notify,
        release: watch::Sender<bool>,
        calls: AtomicUsize,
        returned: AtomicUsize,
        received: Mutex<Vec<DeviceRecord>>,
        outcome: Outcome,
    }
    impl IdleAdapter {
        fn new(outcome: Outcome) -> Self {
            let (release, _) = watch::channel(false);
            let inner =
                SimulatedAdapter::new("http-config-owner-fixture", DeviceTransport::Bluetooth);
            inner.set_online("idle-speaker", true);
            Self {
                inner,
                entered: Notify::new(),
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
    #[async_trait::async_trait]
    impl DeviceAdapter for IdleAdapter {
        fn id(&self) -> &str {
            "http-config-owner-fixture"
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
            self.received.lock().await.push(record.clone());
            let mut release = self.release.subscribe();
            self.entered.notify_one();
            loop {
                let released = *release.borrow();
                if released {
                    break;
                }
                release.changed().await.map_err(|_| {
                    DeviceError::new(DeviceErrorCategory::Unavailable, "夹具确认通道关闭")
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
                    "内存后端不能证明停止",
                )),
            }
        }
    }

    async fn idle_fixture(outcome: Outcome) -> (Fixture, Arc<IdleAdapter>, DeviceRecord) {
        let fixture = Fixture::new();
        let probe = Arc::new(IdleAdapter::new(outcome));
        let record = DeviceRecord {
            id: "idle-speaker".into(),
            name: "内存闲置音响".into(),
            transport: DeviceTransport::Bluetooth,
            kind: DeviceKind::Speaker,
            endpoint: None,
            approved_addresses: BTreeSet::new(),
            adapter_id: Some("http-config-owner-fixture".into()),
            capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
            enabled: true,
            grants: vec![DeviceGrant {
                id: "fixture-only-grant".into(),
                device_id: "idle-speaker".into(),
                capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
                agent_id: Some("fixture-agent".into()),
                session_id: None,
                granted_at: exm_core::types::now_iso(),
                revoked_at: None,
            }],
        };
        let mut config = (*fixture.core.config()).clone();
        config.experiments.device_connectivity.enabled = true;
        config.nexus.devices = vec![record.clone()];
        fixture.core.apply_config(config).unwrap();
        fixture
            .core
            .devices()
            .register_adapter(probe.clone())
            .unwrap();
        let (status, value) = fixture
            .request(
                "POST",
                "/api/nexus/devices/idle-speaker/connect",
                Value::Null,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["result"]["runtime"]["status"], "connected");
        assert!(fixture.core.devices().active_requests().is_empty());
        assert!(test_evidence::pending(&fixture.root.path).is_empty());
        (fixture, probe, record)
    }
    fn disable_patch() -> Value {
        json!({"experiments":{"deviceConnectivity":{"enabled":false}}})
    }
    async fn save_from(
        fixture: &Fixture,
        expected: Arc<ExmConfig>,
        body: Value,
    ) -> (StatusCode, Value) {
        let body: ConfigBody = serde_json::from_value(body).unwrap();
        let response = put_config_from_snapshot(
            AppState {
                core: fixture.core.clone(),
            },
            body,
            expected,
        )
        .await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn stale_settings_merge_cannot_restore_a_concurrently_revoked_device_grant() {
        let (fixture, probe, record) = idle_fixture(Outcome::Disconnected).await;
        let expected = fixture.core.config();
        let original_concurrency = expected.max_concurrency;
        assert!(expected.nexus.devices[0].grants[0].revoked_at.is_none());
        let (status, revoked) = fixture
            .request(
                "POST",
                "/api/nexus/devices/idle-speaker/revoke",
                Value::Null,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{revoked}");
        assert!(!Arc::ptr_eq(&expected, &fixture.core.config()));
        assert!(fixture.core.config().nexus.devices[0].grants[0]
            .revoked_at
            .is_some());
        let saved = std::fs::read(&fixture.core.config().config_path).unwrap();
        let audits = test_evidence::audits(&fixture.root.path);
        let (status, value) = save_from(
            &fixture,
            expected,
            json!({"maxConcurrency":original_concurrency + 1}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{value}");
        assert_eq!(value["code"], "config_revision_conflict");
        assert_eq!(value["commitUnconfirmed"], false);
        assert_eq!(value["retryAutomatically"], false);
        assert_eq!(value["replayAllowed"], false);
        assert_eq!(fixture.core.config().max_concurrency, original_concurrency);
        assert!(fixture.core.config().nexus.devices[0].grants[0]
            .revoked_at
            .is_some());
        assert!(fixture.core.devices().records()[0].grants[0]
            .revoked_at
            .is_some());
        assert_eq!(
            std::fs::read(&fixture.core.config().config_path).unwrap(),
            saved
        );
        assert_eq!(test_evidence::audits(&fixture.root.path), audits);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            fixture.core.devices().snapshots()[0].runtime.status,
            DeviceStatus::Connected,
            "撤权不是物理回收，本次旧配置也不能偷偷回收原连接"
        );
        assert_eq!(record.id, fixture.core.devices().records()[0].id);
    }

    #[tokio::test]
    async fn equal_config_fields_after_a_b_a_still_reject_the_old_read_modify_write_baseline() {
        let fixture = Fixture::new();
        let expected = fixture.core.config();
        for enabled in [true, false] {
            let (status, value) = fixture
                .call("PUT", json!({"experiments":{"superAgent":enabled}}))
                .await;
            assert_eq!(status, StatusCode::OK, "{value}");
        }
        assert_eq!(
            fixture.core.config().experiments.super_agent,
            expected.experiments.super_agent
        );
        let saved = std::fs::read(&fixture.core.config().config_path).unwrap();
        let (status, value) = save_from(
            &fixture,
            expected.clone(),
            json!({"maxConcurrency":expected.max_concurrency + 1}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{value}");
        assert_eq!(value["code"], "config_revision_conflict");
        assert_eq!(
            std::fs::read(&fixture.core.config().config_path).unwrap(),
            saved
        );
        let mut stale = (*expected).clone();
        stale.max_concurrency += 1;
        assert!(fixture
            .core
            .apply_config_if_current(&expected, stale)
            .unwrap_err()
            .is::<exm_core::ConfigRevisionConflict>());
        let current = fixture.core.config();
        let mut next = (*current).clone();
        next.max_concurrency += 1;
        fixture
            .core
            .apply_config_if_current(&current, next)
            .unwrap();
        assert_eq!(
            fixture.core.config().max_concurrency,
            current.max_concurrency + 1
        );
    }

    #[tokio::test]
    async fn existing_unknown_device_commit_wins_over_a_stale_config_baseline() {
        let (fixture, probe, _) = idle_fixture(Outcome::Unknown).await;
        let expected = fixture.core.config();
        probe.allow_return();
        let (status, value) = fixture.call("PUT", disable_patch()).await;
        assert_unknown(status, &value);
        let saved = std::fs::read(&fixture.core.config().config_path).unwrap();
        let pending = test_evidence::pending(&fixture.root.path);
        let (status, value) = save_from(
            &fixture,
            expected.clone(),
            json!({"maxConcurrency":expected.max_concurrency + 1}),
        )
        .await;
        assert_unknown(status, &value);
        assert_ne!(value["code"], "config_revision_conflict");
        assert_eq!(
            std::fs::read(&fixture.core.config().config_path).unwrap(),
            saved
        );
        assert_eq!(test_evidence::pending(&fixture.root.path), pending);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    }

    fn assert_unknown(status: StatusCode, value: &Value) {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{value}");
        assert_eq!(value["ok"], false);
        assert_eq!(value["code"], "device_commit_unconfirmed");
        assert_eq!(value["commitUnconfirmed"], true);
        assert_eq!(value["replayAllowed"], false);
        assert_eq!(value["retryAutomatically"], false);
    }
    async fn assert_saved_but_unknown(fixture: &Fixture) {
        let (status, config) = fixture.call("GET", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            config["experiments"]["deviceConnectivity"]["enabled"], false,
            "配置面可能已保存，不能以失败响应暗示已回滚"
        );
        let saved: Value =
            serde_json::from_slice(&std::fs::read(&fixture.core.config().config_path).unwrap())
                .unwrap();
        assert_eq!(saved["experiments"]["deviceConnectivity"]["enabled"], false);
        let (status, directory) = fixture
            .request("GET", "/api/nexus/devices", Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(directory["enabled"], false);
        assert_eq!(directory["admissionClosed"], true);
        assert_eq!(
            directory["devices"][0]["runtime"]["status"], "unknown",
            "配置已保存不等于真实回收完成"
        );
    }

    #[tokio::test]
    async fn http_disable_waits_for_original_idle_disconnect_and_serializes_config_and_device_management(
    ) {
        let (fixture, probe, record) = idle_fixture(Outcome::Disconnected).await;
        let service: Arc<DeviceService> = fixture.core.devices();
        let adapters = service.adapters();
        let mut update = Box::pin(fixture.call("PUT", disable_patch()));
        assert_eq!(
            probe.calls.load(Ordering::SeqCst),
            0,
            "创建HTTP future不能spawn设备回收"
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::select! { response = update.as_mut() => panic!("收到停止证据前HTTP不能成功：{response:?}"), _ = probe.entered.notified() => {} }
        }).await.unwrap();
        assert_eq!(probe.returned.load(Ordering::SeqCst), 0);
        assert_eq!(probe.received.lock().await.as_slice(), &[record]);
        assert!(Arc::ptr_eq(&service, &fixture.core.devices()));
        assert_eq!(service.adapters(), adapters);
        let (_, config) = fixture.call("GET", Value::Null).await;
        assert_eq!(
            config["experiments"]["deviceConnectivity"]["enabled"],
            false
        );
        let (_, directory) = fixture
            .request("GET", "/api/nexus/devices", Value::Null)
            .await;
        assert_eq!(directory["devices"][0]["runtime"]["status"], "unknown");
        let pending = test_evidence::pending(&fixture.root.path);
        assert!(pending.len() >= 2);
        let saved = std::fs::read(&fixture.core.config().config_path).unwrap();
        let (status, value) = fixture
            .call(
                "PUT",
                json!({"maxConcurrency":fixture.core.config().max_concurrency + 1}),
            )
            .await;
        assert_unknown(status, &value);
        assert_ne!(
            value["code"], "config_revision_conflict",
            "配置锁竞争不能把已有回收未知包装成普通409"
        );
        for uri in [
            "/api/nexus/devices/idle-speaker/revoke",
            "/api/nexus/devices/idle-speaker/disconnect",
        ] {
            let (status, value) = fixture.request("POST", uri, Value::Null).await;
            assert_eq!(status, StatusCode::CONFLICT, "{value}");
            assert_eq!(value["retryAutomatically"], false);
        }
        assert_eq!(
            std::fs::read(&fixture.core.config().config_path).unwrap(),
            saved
        );
        assert_eq!(test_evidence::pending(&fixture.root.path), pending);
        probe.allow_return();
        let (status, value) = tokio::time::timeout(Duration::from_secs(1), update.as_mut())
            .await
            .unwrap();
        drop(update);
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["ok"], true);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.returned.load(Ordering::SeqCst), 1);
        assert!(test_evidence::pending(&fixture.root.path).is_empty());
        assert!(!service.has_pending_connection_reclaims());
        assert!(!service.is_closed());
        let (_, directory) = fixture
            .request("GET", "/api/nexus/devices", Value::Null)
            .await;
        assert_eq!(directory["devices"][0]["runtime"]["status"], "disconnected");
        assert_eq!(fixture.call("PUT", disable_patch()).await.0, StatusCode::OK);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn http_unknown_is_a_real_503_and_repeated_save_or_reopen_never_replays_disconnect() {
        for outcome in [Outcome::Unknown, Outcome::Error] {
            let (fixture, probe, _) = idle_fixture(outcome).await;
            probe.allow_return();
            let (status, value) = fixture.call("PUT", disable_patch()).await;
            assert_unknown(status, &value);
            assert!(value["requestId"].is_string());
            assert_saved_but_unknown(&fixture).await;
            let pending = test_evidence::pending(&fixture.root.path);
            let saved = std::fs::read(&fixture.core.config().config_path).unwrap();
            let audits = test_evidence::audits(&fixture.root.path);
            for body in [
                disable_patch(),
                json!({"experiments":{"deviceConnectivity":{"enabled":true}}}),
                json!({}),
            ] {
                let (status, value) = fixture.call("PUT", body).await;
                assert_unknown(status, &value);
            }
            assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
            assert_eq!(test_evidence::pending(&fixture.root.path), pending);
            assert_eq!(test_evidence::audits(&fixture.root.path), audits);
            assert_eq!(
                std::fs::read(&fixture.core.config().config_path).unwrap(),
                saved
            );
            let config = (*fixture.core.config()).clone();
            let Fixture { root, core, app } = fixture;
            drop(app);
            drop(core);
            let core = Arc::new(Core::with_config(config).unwrap());
            assert!(core.devices().is_closed());
            assert_eq!(test_evidence::pending(&root.path), pending);
            core.devices().register_adapter(probe.clone()).unwrap();
            let app = crate::build_router(core.clone());
            let reopened = Fixture { core, app, root };
            let (status, value) = reopened.call("PUT", disable_patch()).await;
            assert_unknown(status, &value);
            assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
            assert_eq!(test_evidence::pending(&reopened.root.path), pending);
            assert_saved_but_unknown(&reopened).await;
        }
    }

    #[tokio::test]
    async fn cancelled_http_future_leaves_unknown_pending_no_background_completion_and_followup_503(
    ) {
        let (fixture, probe, _) = idle_fixture(Outcome::Disconnected).await;
        let mut update = Box::pin(fixture.call("PUT", disable_patch()));
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::select! { response = update.as_mut() => panic!("未确认停止不能完成：{response:?}"), _ = probe.entered.notified() => {} }
        }).await.unwrap();
        let pending_before_drop = test_evidence::pending(&fixture.root.path);
        assert!(pending_before_drop.len() >= 2);
        drop(update);
        assert!(fixture.core.devices().is_closed());
        let pending = test_evidence::pending(&fixture.root.path);
        assert!(pending.is_superset(&pending_before_drop));
        probe.allow_return();
        tokio::task::yield_now().await;
        assert_eq!(
            probe.returned.load(Ordering::SeqCst),
            0,
            "取消HTTP owner后不能有spawn的断开任务继续发布完成"
        );
        let (status, value) = fixture.call("PUT", disable_patch()).await;
        assert_unknown(status, &value);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(test_evidence::pending(&fixture.root.path), pending);
        assert_saved_but_unknown(&fixture).await;
    }
}
