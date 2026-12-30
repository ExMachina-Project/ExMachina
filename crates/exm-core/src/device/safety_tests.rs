//! 开发回归：仅使用隔离目录/内存适配器；本轮不执行。
use super::*;

fn wav() -> Vec<u8> {
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(68u32.to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(8000u32.to_le_bytes());
    bytes.extend(16000u32.to_le_bytes());
    bytes.extend(2u16.to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(32u32.to_le_bytes());
    bytes.extend([0; 32]);
    bytes
}
fn record(transport: DeviceTransport, capability: DeviceCapability) -> DeviceRecord {
    DeviceRecord {
        id: "fixture-device".into(),
        name: "内存设备".into(),
        transport,
        kind: if capability == DeviceCapability::ImageCapture {
            DeviceKind::Camera
        } else {
            DeviceKind::Speaker
        },
        endpoint: if transport == DeviceTransport::WifiHttpJpeg {
            Some("http://192.168.1.20/snapshot.jpg".into())
        } else {
            None
        },
        adapter_id: Some("safety-fixture".into()),
        approved_addresses: BTreeSet::new(),
        capabilities: [capability].into_iter().collect(),
        enabled: true,
        grants: vec![DeviceGrant {
            id: "grant".into(),
            device_id: "fixture-device".into(),
            capabilities: [capability].into_iter().collect(),
            agent_id: Some("agent".into()),
            session_id: Some("session".into()),
            granted_at: crate::types::now_iso(),
            revoked_at: None,
        }],
    }
}
fn rig(
    capability: DeviceCapability,
) -> (DeviceService, Arc<SimulatedAdapter>, DeviceRequestContext) {
    let transport = if capability == DeviceCapability::ImageCapture {
        DeviceTransport::WifiHttpJpeg
    } else {
        DeviceTransport::Bluetooth
    };
    let (events, _) = broadcast::channel(64);
    let service = DeviceService::new(
        crate::config::DeviceConnectivityConfig {
            enabled: true,
            ..Default::default()
        },
        vec![record(transport, capability)],
        events,
    )
    .unwrap();
    let adapter = Arc::new(SimulatedAdapter::new("safety-fixture", transport));
    adapter.set_online("fixture-device", true);
    service.register_adapter(adapter.clone()).unwrap();
    service.set_runtime("fixture-device", DeviceStatus::Connected, None, None);
    (
        service,
        adapter,
        DeviceRequestContext::new("agent", Some("session".into())),
    )
}

#[tokio::test]
async fn audio_requires_complete_media_and_exact_subject_before_adapter_use() {
    let (service, adapter, ctx) = rig(DeviceCapability::AudioOutput);
    assert_eq!(
        service
            .audio_play(&ctx, "fixture-device", b"not audio")
            .await
            .unwrap_err()
            .category,
        DeviceErrorCategory::InvalidMedia
    );
    let alien = DeviceRequestContext::new("other", Some("session".into()));
    assert_eq!(
        service
            .audio_play(&alien, "fixture-device", &wav())
            .await
            .unwrap_err()
            .category,
        DeviceErrorCategory::Forbidden
    );
    assert!(adapter.played().is_empty());
    let receipt = service
        .audio_play(&ctx, "fixture-device", &wav())
        .await
        .unwrap();
    assert!(receipt.activity_complete);
    assert_eq!(receipt.bytes, Some(wav().len()));
    assert_eq!(adapter.played().len(), 1);
    assert!(service.active_requests().is_empty());
}

#[tokio::test]
async fn oversized_or_long_audio_is_rejected_before_adapter_admission() {
    let (service, adapter, ctx) = rig(DeviceCapability::AudioOutput);
    let mut audio = wav();
    audio.truncate(44);
    audio[4..8].copy_from_slice(&32036u32.to_le_bytes());
    audio[40..44].copy_from_slice(&32000u32.to_le_bytes());
    audio.resize(32044, 0);
    assert_eq!(audio_duration_ms(&audio).unwrap(), 2000);
    {
        let mut config = service.config.write();
        config.max_audio_duration_secs = 1;
        config.max_audio_bytes = audio.len() as u64;
    }
    let long = service
        .audio_play(&ctx, "fixture-device", &audio)
        .await
        .unwrap_err();
    assert_eq!(long.category, DeviceErrorCategory::LimitExceeded);
    assert!(long.message.contains("时长"));
    {
        let mut config = service.config.write();
        config.max_audio_duration_secs = 2;
        config.max_audio_bytes = audio.len() as u64 - 1;
    }
    let large = service
        .audio_play(&ctx, "fixture-device", &audio)
        .await
        .unwrap_err();
    assert_eq!(large.category, DeviceErrorCategory::LimitExceeded);
    assert!(large.message.contains("大小"));
    assert!(adapter.played().is_empty());
    assert!(adapter.action_calls().is_empty());
    assert!(service.active_requests().is_empty());
    assert!(service.audits().is_empty());
    assert!(!service.is_closed());
}

#[tokio::test]
async fn camera_confirmation_is_one_use_and_media_must_fully_decode() {
    let (service, adapter, ctx) = rig(DeviceCapability::ImageCapture);
    assert_eq!(
        service
            .camera_capture(&ctx, "fixture-device")
            .await
            .unwrap_err()
            .category,
        DeviceErrorCategory::Forbidden
    );
    let owner = DeviceRequestContext::new("owner", Some("session".into()));
    service
        .confirm_camera_capture(&owner, "fixture-device", "agent", "session")
        .unwrap();
    adapter.set_image("fixture-device", "image/jpeg", vec![0xff, 0xd8, 0xff, 0xd9]);
    assert_eq!(
        service
            .camera_capture(&ctx, "fixture-device")
            .await
            .unwrap_err()
            .category,
        DeviceErrorCategory::InvalidMedia
    );
    assert!(!service.consume_camera_confirmation(&ctx, "fixture-device"));
    assert!(
        !service.is_closed(),
        "已明确停止的坏图像不能被当作成功，也无需伪造外部未知"
    );
}

#[tokio::test]
async fn stopped_session_cannot_publish_an_already_returned_receipt() {
    let (service, _, ctx) = rig(DeviceCapability::AudioOutput);
    let expected = service.record("fixture-device").unwrap();
    let version = service.publication_version("session");
    service
        .audio_play(&ctx, "fixture-device", &wav())
        .await
        .unwrap();
    service.end_session("session");
    assert!(service
        .publish_authorized(
            &ctx,
            &expected,
            version,
            DeviceCapability::AudioOutput,
            || Ok(())
        )
        .is_err());
    assert!(
        service.enabled(),
        "仅使原会话旧请求失效，不全局关闭无关设备"
    );
}

#[cfg(unix)]
#[test]
fn dropped_lease_remains_durable_unknown_after_reopen() {
    let root = std::path::PathBuf::from("/tmp/opencode")
        .join(format!("device-drop-{}", crate::types::new_id()));
    {
        let store = Arc::new(crate::store::Store::open(&root).unwrap());
        let (service, _, ctx) = rig(DeviceCapability::AudioOutput);
        service.bind_audit_store(store.clone());
        let lease = service
            .begin_action(&ctx, "fixture-device", DeviceCapability::AudioOutput)
            .unwrap();
        drop(lease);
        assert!(service.is_closed());
        assert_eq!(service.active_requests().len(), 1);
        assert!(store.pending_devices().unwrap().contains(&ctx.request_id));
        drop(service);
        let (reopened, _, _) = rig(DeviceCapability::AudioOutput);
        reopened.bind_audit_store(store);
        assert!(
            reopened.owner_lease.lock().is_some(),
            "必须实际取得新宿主，而不只是因旧flock占用而拒绝"
        );
        assert!(reopened.is_closed(), "重启不清除未知预留或自动重放");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn inflight_action_keeps_directory_owner_until_lease_drop_even_after_service_drop() {
    let root = std::path::PathBuf::from("/tmp/opencode")
        .join(format!("device-owner-lifetime-{}", crate::types::new_id()));
    let store = Arc::new(crate::store::Store::open(&root).unwrap());
    let (service, _, ctx) = rig(DeviceCapability::AudioOutput);
    service.bind_audit_store(store.clone());
    let lease = service
        .begin_action(&ctx, "fixture-device", DeviceCapability::AudioOutput)
        .unwrap();
    drop(service);
    let (other, _, _) = rig(DeviceCapability::AudioOutput);
    other.bind_audit_store(store.clone());
    assert!(other.owner_lease.lock().is_none());
    assert!(other.is_closed());
    drop(other);
    drop(lease);
    let (reopened, _, _) = rig(DeviceCapability::AudioOutput);
    reopened.bind_audit_store(store.clone());
    assert!(
        reopened.owner_lease.lock().is_some(),
        "在途租约释放后应取得宿主，但未知预留仍使服务关闭"
    );
    assert!(reopened.is_closed());
    assert!(store.pending_devices().unwrap().contains(&ctx.request_id));
    drop(reopened);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn unpublished_capture_is_removed_and_paths_are_owned_by_original_session() {
    let root = std::path::PathBuf::from("/tmp/opencode")
        .join(format!("device-file-{}", crate::types::new_id()));
    std::fs::create_dir_all(&root).unwrap();
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(1, 1)
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
    let bytes = encoded.into_inner();
    let capture = DeviceCapture {
        receipt: DeviceActionReceipt {
            request_id: "request".into(),
            device_id: "device".into(),
            status: DeviceStatus::Connected,
            activity_complete: true,
            summary: String::new(),
            bytes: Some(bytes.len()),
        },
        mime_type: "image/png".into(),
        bytes,
    };
    let saved = persist_capture(&root, "session-a", &capture).unwrap();
    let path = saved.path().to_owned();
    assert!(path.contains(&crate::mcp::image_session_key("session-a")));
    assert!(root.join(&path).is_file());
    drop(saved);
    assert!(!root.join(&path).exists());
    std::os::unix::fs::symlink(
        "/tmp/opencode",
        root.join(".exmachina/inbox/devices/redirect"),
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn bad_pending_or_partial_audit_closes_admission_without_repairing_source() {
    let root = std::path::PathBuf::from("/tmp/opencode")
        .join(format!("device-corrupt-{}", crate::types::new_id()));
    std::fs::create_dir_all(root.join("device_audit")).unwrap();
    std::fs::write(root.join("device_audit/events.jsonl"), b"{\"requestId\":").unwrap();
    let store = Arc::new(crate::store::Store::open(&root).unwrap());
    let (service, _, _) = rig(DeviceCapability::AudioOutput);
    service.bind_audit_store(store);
    assert!(service.is_closed());
    assert_eq!(
        std::fs::read(root.join("device_audit/events.jsonl")).unwrap(),
        b"{\"requestId\":"
    );
    drop(service);
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn windows_unused_device_backend_allows_only_unrelated_config_writes() {
    let root = std::env::temp_dir().join(format!("exm-unused-device-{}", crate::types::new_id()));
    std::fs::create_dir(&root).unwrap();
    let mut config = crate::config::ExmConfig::load_readonly(&root);
    config.data_dir = root.join("data");
    config.agents_dir = root.join("entities");
    config.use_mock = true;
    config.memory_enabled = false;
    config.experiments.device_connectivity.enabled = false;
    config.nexus.devices.clear();
    let core = crate::Core::with_config(config).unwrap();
    for _ in 0..2 {
        let original = core.config();
        let mut next = (*original).clone();
        next.max_concurrency += 1;
        core.apply_config_if_current(&original, next).unwrap();
        core.devices().end_session("unused-device-session");
    }
    let original = core.config();
    assert!(core.devices().is_closed());
    assert!(core.store.pending_devices().is_err());
    assert!(!original.data_dir.join("device_admission").exists());
    assert!(!original.data_dir.join("device_audit").exists());
    let bytes = std::fs::read(&original.config_path).unwrap();
    let mut next = (*original).clone();
    next.experiments.device_connectivity.enabled = true;
    let error = core.apply_config_if_current(&original, next).unwrap_err();
    assert_eq!(
        error.downcast_ref::<DeviceError>().unwrap().category,
        DeviceErrorCategory::CommitUnconfirmed
    );
    assert_eq!(std::fs::read(&original.config_path).unwrap(), bytes);
    assert!(Arc::ptr_eq(&core.config(), &original));
    assert!(core.preflight_config_snapshot(&original).is_err());
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn windows_device_evidence_never_becomes_a_clean_disabled_backend() {
    let root = std::env::temp_dir().join(format!("exm-device-evidence-{}", crate::types::new_id()));
    let store = Arc::new(crate::store::Store::open(&root).unwrap());
    let bind = |enabled, records| {
        let (events, _) = broadcast::channel(16);
        let config = crate::config::DeviceConnectivityConfig {
            enabled,
            ..Default::default()
        };
        let service = DeviceService::new(config, records, events).unwrap();
        service.bind_audit_store(store.clone());
        service
    };
    assert!(bind(true, vec![]).has_unconfirmed_config_commit(&store));
    let existing = record(DeviceTransport::Bluetooth, DeviceCapability::AudioOutput);
    assert!(bind(false, vec![existing]).has_unconfirmed_config_commit(&store));
    let closed = bind(false, vec![]);
    closed.close_admission();
    assert!(closed.has_unconfirmed_config_commit(&store));
    for (directory, file) in [
        ("device_admission", "active.json"),
        ("device_audit", "events.jsonl"),
    ] {
        let before = bind(false, vec![]);
        assert!(!before.has_unconfirmed_config_commit(&store));
        let path = root.join(directory);
        std::fs::create_dir(&path).unwrap();
        assert!(bind(false, vec![]).has_unconfirmed_config_commit(&store));
        std::fs::write(path.join(file), br#"["unconfirmed"]"#).unwrap();
        let after = bind(false, vec![]);
        assert!(before.has_unconfirmed_config_commit(&store));
        assert!(after.has_unconfirmed_config_commit(&store));
        assert_eq!(
            std::fs::read(path.join(file)).unwrap(),
            br#"["unconfirmed"]"#
        );
        std::fs::remove_file(path.join(file)).unwrap();
        std::fs::remove_dir(path).unwrap();
        assert!(before.has_unconfirmed_config_commit(&store));
        assert!(after.has_unconfirmed_config_commit(&store));
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn missing_pending_on_explicit_reopen_closes_without_recreating_empty_evidence() {
    let root = std::path::PathBuf::from("/tmp/opencode")
        .join(format!("device-missing-{}", crate::types::new_id()));
    let store = Arc::new(crate::store::Store::open(&root).unwrap());
    let (service, _, _) = rig(DeviceCapability::AudioOutput);
    service.bind_audit_store(store.clone());
    assert!(!service.is_closed());
    assert!(store.pending_devices().unwrap().is_empty());
    drop(service);
    std::fs::remove_file(root.join("device_admission/active.json")).unwrap();
    let (reopened, _, _) = rig(DeviceCapability::AudioOutput);
    reopened.bind_audit_store(store.clone());
    assert!(
        reopened.owner_lease.lock().is_none(),
        "既有账本缺失时不得签发新写宿主"
    );
    assert!(reopened.is_closed());
    assert!(store.pending_devices().is_err());
    assert!(
        !root.join("device_admission/active.json").exists(),
        "不得由close_admission重建空预留"
    );
    drop(reopened);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn dns_rebinding_never_expands_an_approved_private_address_set() {
    let approved: BTreeSet<IpAddr> = ["192.168.1.20".parse().unwrap()].into_iter().collect();
    let original: std::net::SocketAddr = "192.168.1.20:80".parse().unwrap();
    let changed: std::net::SocketAddr = "10.20.30.40:80".parse().unwrap();
    assert_eq!(
        select_approved_address([original], &approved, false).unwrap(),
        original
    );
    assert_eq!(
        select_approved_address([changed], &approved, false)
            .unwrap_err()
            .category,
        DeviceErrorCategory::Forbidden
    );
    assert_eq!(
        select_approved_address([changed, original], &approved, false).unwrap(),
        original,
        "多地址 DNS 只能选择原批准集合交集，不选择另一个私网地址"
    );
    assert_eq!(
        select_approved_address(
            [original, "169.254.169.254:80".parse().unwrap()],
            &approved,
            false
        )
        .unwrap_err()
        .category,
        DeviceErrorCategory::Forbidden
    );
    let ula: BTreeSet<IpAddr> = ["fd12::20".parse().unwrap()].into_iter().collect();
    assert_eq!(
        select_approved_address(["[fd99::40]:443".parse().unwrap()], &ula, false)
            .unwrap_err()
            .category,
        DeviceErrorCategory::Forbidden
    );
}

#[test]
fn legacy_network_records_and_url_only_hostnames_do_not_gain_private_network_permission() {
    let mut legacy = record(
        DeviceTransport::WifiHttpJpeg,
        DeviceCapability::ImageCapture,
    );
    let id = "wifi-snapshot-WifiHttpJpeg";
    legacy.adapter_id = Some(id.into());
    let endpoint = legacy.endpoint.clone().unwrap();
    let mut wire = serde_json::to_value(&legacy).unwrap();
    wire.as_object_mut().unwrap().remove("approvedAddresses");
    let decoded: DeviceRecord = serde_json::from_value(wire).unwrap();
    assert!(decoded.approved_addresses.is_empty());
    assert!(
        !WifiEndpointAllowlist::new(["http://camera.invalid/snapshot.jpg".into()])
            .unwrap()
            .allows("http://camera.invalid/snapshot.jpg")
    );
    let (events, _) = broadcast::channel(16);
    let service = DeviceService::new(
        crate::config::DeviceConnectivityConfig {
            enabled: true,
            ..Default::default()
        },
        vec![decoded],
        events,
    )
    .unwrap();
    service.restore_wifi_adapters().unwrap();
    assert!(service
        .authorized_devices("agent", "session", DeviceCapability::ImageCapture)
        .is_empty());
    assert!(
        service
            .record("fixture-device")
            .unwrap()
            .approved_addresses
            .is_empty(),
        "回装不得解析或补全旧记录"
    );
    legacy.approved_addresses = ["192.168.1.20".parse().unwrap()].into_iter().collect();
    let allowlist = WifiEndpointAllowlist::with_approved_addresses([(
        endpoint.clone(),
        legacy.approved_addresses.clone(),
    )])
    .unwrap();
    let adapter = WifiSnapshotAdapter::new(
        id,
        DeviceTransport::WifiHttpJpeg,
        allowlist,
        Duration::from_secs(1),
        1024,
    )
    .unwrap();
    assert!(adapter.approves_record(&legacy));
    let round_trip: DeviceRecord =
        serde_json::from_value(serde_json::to_value(&legacy).unwrap()).unwrap();
    assert_eq!(round_trip.approved_addresses, legacy.approved_addresses);
    assert!(management::public_snapshot(DeviceSnapshot {
        record: legacy,
        runtime: Default::default()
    })["record"]
        .get("approvedAddresses")
        .is_none());
}

#[test]
fn valid_nine_mib_image_is_rejected_before_physical_capture_can_claim_visual_success() {
    let mut state = 0x51ab_37d5u32;
    let pixels: Vec<u8> = (0..1536 * 1536 * 4)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_raw(1536, 1536, pixels)
        .unwrap()
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
    let bytes = encoded.into_inner();
    let config = crate::config::DeviceConnectivityConfig {
        max_image_bytes: 10 * 1024 * 1024,
        ..Default::default()
    };
    assert!(
        bytes.len() > crate::mcp::MAX_MCP_IMAGE_BYTES
            && bytes.len() as u64 <= config.max_image_bytes
    );
    image::load_from_memory(&bytes).unwrap();
    let ctx = DeviceRequestContext::new("agent", Some("session".into()));
    let capture = DeviceCapture {
        receipt: DeviceActionReceipt {
            request_id: ctx.request_id.clone(),
            device_id: "camera".into(),
            status: DeviceStatus::Connected,
            activity_complete: true,
            summary: String::new(),
            bytes: Some(bytes.len()),
        },
        mime_type: "image/png".into(),
        bytes,
    };
    assert_eq!(
        capture_byte_limit(&config),
        crate::mcp::MAX_MCP_IMAGE_BYTES as u64
    );
    assert_eq!(
        validate_capture(&capture, &config, &ctx, "camera")
            .unwrap_err()
            .category,
        DeviceErrorCategory::LimitExceeded
    );
}

struct DisconnectProbe {
    inner: Arc<SimulatedAdapter>,
    calls: std::sync::atomic::AtomicUsize,
    confirm: bool,
}
impl DisconnectProbe {
    fn new(inner: Arc<SimulatedAdapter>, confirm: bool) -> Self {
        Self {
            inner,
            calls: std::sync::atomic::AtomicUsize::new(0),
            confirm,
        }
    }
}
#[async_trait]
impl DeviceAdapter for DisconnectProbe {
    fn id(&self) -> &str {
        <SimulatedAdapter as DeviceAdapter>::id(&self.inner)
    }
    fn transports(&self) -> BTreeSet<DeviceTransport> {
        <SimulatedAdapter as DeviceAdapter>::transports(&self.inner)
    }
    fn capabilities(&self) -> BTreeSet<DeviceCapability> {
        <SimulatedAdapter as DeviceAdapter>::capabilities(&self.inner)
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
    async fn disconnect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.confirm {
            <SimulatedAdapter as DeviceAdapter>::disconnect(&self.inner, record).await
        } else {
            Ok(DeviceStatus::Unknown)
        }
    }
    async fn status(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::status(&self.inner, record).await
    }
}

#[tokio::test]
async fn idle_disable_requires_explicit_bounded_reclaim_and_keeps_the_original_adapter() {
    let (service, inner, _) = rig(DeviceCapability::AudioOutput);
    let original = Arc::new(DisconnectProbe::new(inner.clone(), true));
    *service.adapters.write() = vec![original.clone()];
    let ctx = DeviceRequestContext::new("lifecycle-owner", None);
    service
        .apply_config(&ctx, Default::default(), service.records())
        .unwrap();
    assert_eq!(
        original.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "同步setter不spawn、不冒充回收"
    );
    assert_eq!(service.snapshots()[0].runtime.status, DeviceStatus::Unknown);
    assert!(service.complete_config_commit(&ctx).is_err());
    assert!(!service.enabled());
    let replacement = Arc::new(DisconnectProbe::new(inner, true));
    *service.adapters.write() = vec![replacement.clone()];
    service.reclaim_config_connections(&ctx).await.unwrap();
    service.complete_config_commit(&ctx).unwrap();
    assert_eq!(original.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        replacement.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "不能拿新适配器确认旧连接"
    );
    assert!(!service.has_pending_connection_reclaims());
    assert_eq!(
        service.snapshots()[0].runtime.status,
        DeviceStatus::Disconnected
    );
}

#[tokio::test]
async fn config_reclaim_waits_for_the_original_cancelled_action_lease_before_disconnect() {
    let (service, inner, action) = rig(DeviceCapability::AudioOutput);
    let original = Arc::new(DisconnectProbe::new(inner, true));
    *service.adapters.write() = vec![original.clone()];
    let lease = service
        .begin_action(&action, "fixture-device", DeviceCapability::AudioOutput)
        .unwrap();
    let owner = DeviceRequestContext::new("lifecycle-owner", None);
    service
        .apply_config(&owner, Default::default(), service.records())
        .unwrap();
    assert!(lease.is_cancelled());
    let reclaim = service.reclaim_config_connections(&owner);
    tokio::pin!(reclaim);
    tokio::select! {
        result = &mut reclaim => panic!("原动作尚未确认停止，不能先断开并释放槽：{result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(1)) => {}
    }
    assert_eq!(original.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        service
            .finish_action(
                &action,
                &lease,
                Err(DeviceError::new(
                    DeviceErrorCategory::Cancelled,
                    "未dispatch动作已停止"
                ))
            )
            .unwrap_err()
            .category,
        DeviceErrorCategory::Cancelled
    );
    reclaim.await.unwrap();
    assert_eq!(original.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(service.active_requests().is_empty());
    assert!(!service.has_pending_connection_reclaims());
}

#[cfg(unix)]
#[tokio::test]
async fn deleted_idle_connection_with_unconfirmed_reclaim_stays_unknown_and_is_not_retried() {
    let root = std::path::PathBuf::from("/tmp/opencode")
        .join(format!("device-retire-{}", crate::types::new_id()));
    let store = Arc::new(crate::store::Store::open(&root).unwrap());
    let (service, inner, _) = rig(DeviceCapability::AudioOutput);
    service.bind_audit_store(store.clone());
    let original = Arc::new(DisconnectProbe::new(inner, false));
    *service.adapters.write() = vec![original.clone()];
    let ctx = DeviceRequestContext::new("lifecycle-owner", None);
    service.begin_config_commit(&ctx).unwrap();
    service
        .apply_config(&ctx, service.config(), Vec::new())
        .unwrap();
    assert!(service.records().is_empty());
    assert!(service.has_pending_connection_reclaims());
    assert_eq!(
        service
            .reclaim_config_connections(&ctx)
            .await
            .unwrap_err()
            .category,
        DeviceErrorCategory::CommitUnconfirmed
    );
    assert!(service.is_closed());
    assert_eq!(
        service.runtimes.read()["fixture-device"].status,
        DeviceStatus::Unknown
    );
    let pending = store.pending_devices().unwrap();
    assert!(pending.contains(&ctx.request_id));
    assert!(pending.len() >= 2);
    assert!(service.reclaim_config_connections(&ctx).await.is_err());
    assert!(service.complete_config_commit(&ctx).is_err());
    assert_eq!(original.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(store.pending_devices().unwrap(), pending);
    drop(service);
    drop(store);
    let _ = std::fs::remove_dir_all(root);
}
