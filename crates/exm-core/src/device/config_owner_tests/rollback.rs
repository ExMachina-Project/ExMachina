//! 只迁移生成的配置副本。重开时从磁盘取配置和账本，不传递服务、适配器或旧配置句柄。
use super::*;
use crate::config::CONFIG_VERSION;
use crate::types::{MessageRole, Statement};
use serde_json::{json, Value};
use std::{fs, path::Path};

#[tokio::test]
async fn v2_upgrade_disable_and_restore_preserve_the_original_project_and_artifacts() {
    let dir = Directory {
        path: PathBuf::from("/tmp/opencode")
            .join(format!("device-upgrade-{}", crate::types::new_id())),
    };
    let root = &dir.path;
    let project = root.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(root.join(".exmachina")).unwrap();
    let backup = root.join("source-v2.json");
    let path = root.join(".exmachina/config.json");
    let legacy = json!({
        "configVersion":2, "experiments":{"dynamicCompaction":true},
        "nexus":{"links":[{"id":"remote","name":"旧连结", "kind":"exmachina",
            "endpoint":"https://remote.example.invalid", "enabled":false, "apiKey":"", "command":""}]}
    });
    let source = serde_json::to_vec(&legacy).unwrap();
    fs::write(&backup, &source).unwrap();
    fs::copy(&backup, &path).unwrap();

    // 先有会话与登记产物，再升级配置；检查引用、内容和原会话身份三者。
    let store = crate::store::Store::open(root.join("data")).unwrap();
    let workspace = project
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let session = store
        .create_session_in("迁移前", "original-group", Some(workspace))
        .unwrap();
    let message = store
        .add_message(
            &session.id,
            MessageRole::User,
            None,
            vec![Statement::report("迁移前的正文")],
        )
        .unwrap();
    let asset = crate::device::integration_tests::register_audio(&store, &session);
    let audio = fs::read(project.join(&asset)).unwrap();
    let outbox = store.outbox_snapshot(&session.id).unwrap();
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0]["path"], asset);
    drop(store);

    let check_legacy = |cfg: &ExmConfig| {
        assert!(cfg.experiments.dynamic_compaction);
        assert!(!cfg.experiments.device_connectivity.enabled);
        assert!(cfg.nexus.devices.is_empty());
        assert_eq!(json!(cfg.nexus.links), legacy["nexus"]["links"]);
    };
    check_legacy(&ExmConfig::load_readonly(root));
    assert_eq!(fs::read(&path).unwrap(), source);
    let cfg = ExmConfig::load(root);
    check_legacy(&cfg);
    let upgraded = fs::read(&path).unwrap();
    let saved: Value = serde_json::from_slice(&upgraded).unwrap();
    assert_eq!(saved["configVersion"], CONFIG_VERSION);
    assert_eq!(saved["experiments"]["deviceConnectivity"]["enabled"], false);
    assert_eq!(saved["nexus"], legacy["nexus"]);
    check_legacy(&ExmConfig::load(root));
    assert_eq!(fs::read(&path).unwrap(), upgraded);

    let core = crate::Core::with_config(isolated_config(root, cfg)).unwrap();
    let service = core.devices();
    assert!(!service.enabled());
    assert!(service.audits().is_empty());
    let adapter = Arc::new(DisconnectProbe::new(Outcome::Disconnected));
    service.register_adapter(adapter.clone()).unwrap();
    adapter.inner.add_candidate(DeviceCandidate {
        id: "idle-speaker".into(),
        name: "内存音响".into(),
        kind: DeviceKind::Speaker,
        transport: DeviceTransport::Bluetooth,
        endpoint: None,
        capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
    });
    let mut enabled = (*core.config()).clone();
    enabled.experiments.device_connectivity.enabled = true;
    core.apply_config_async(enabled).await.unwrap();
    assert!(service.enabled() && service.candidates().is_empty());
    assert!(
        ExmConfig::load_readonly(root)
            .experiments
            .device_connectivity
            .enabled
    );
    let owner = context();
    let id = "idle-speaker";
    for command in [
        DeviceManagement::Discover {
            request: DiscoveryRequest {
                transport: DeviceTransport::Bluetooth,
                scope: adapter.id().into(),
                duration_secs: 1,
                max_results: 1,
            },
            confirmed: true,
        },
        DeviceManagement::Pair {
            device_id: id.into(),
            agent_id: String::new(),
            session_id: None,
            capabilities: BTreeSet::new(),
            confirmed: true,
        },
        DeviceManagement::Connect {
            device_id: id.into(),
        },
    ] {
        core.manage_device(&owner, command).await.unwrap();
    }
    assert_eq!(
        service.snapshots()[0].runtime.status,
        DeviceStatus::Connected
    );
    let mut disabled = (*core.config()).clone();
    disabled.experiments.device_connectivity.enabled = false;
    adapter.allow_return();
    core.apply_config_async(disabled).await.unwrap();
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        service.snapshots()[0].runtime.status,
        DeviceStatus::Disconnected
    );
    assert!(!service.enabled() && !service.has_pending_connection_reclaims());
    assert!(
        service.active_requests().is_empty() && core.store.pending_devices().unwrap().is_empty()
    );
    let audits = core.store.device_audits().unwrap();
    assert!(audits.iter().any(|a| a.action == "connection.reclaimed"));
    let disabled = ExmConfig::load_readonly(root);
    assert!(!disabled.experiments.device_connectivity.enabled);
    assert_eq!(disabled.nexus.devices, service.records());
    assert_eq!(json!(disabled.nexus.links), legacy["nexus"]["links"]);
    drop(service);
    drop(core);

    fs::copy(&backup, &path).unwrap();
    check_legacy(&ExmConfig::load_readonly(root));
    assert_eq!(fs::read(&path).unwrap(), source);
    let cfg = ExmConfig::load(root);
    check_legacy(&cfg);
    assert_eq!(fs::read(&path).unwrap(), upgraded);
    let reopened = crate::Core::with_config(isolated_config(root, cfg)).unwrap();
    assert!(!reopened.devices().is_closed() && !reopened.devices().enabled());
    assert!(
        reopened.devices().records().is_empty() && reopened.devices().active_requests().is_empty()
    );
    assert_eq!(reopened.store.device_audits().unwrap(), audits);
    assert!(reopened.store.pending_devices().unwrap().is_empty());
    let original = reopened.store.get_session(&session.id).unwrap().unwrap();
    assert_eq!(original.workspace, session.workspace);
    let messages = reopened.store.list_messages(&session.id, 0).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, message.id);
    assert_eq!(messages[0].statements[0].text, "迁移前的正文");
    assert_eq!(reopened.store.outbox_snapshot(&session.id).unwrap(), outbox);
    assert_eq!(fs::read(project.join(asset)).unwrap(), audio);
    assert_eq!(fs::read(backup).unwrap(), source);
    assert!(adapter.inner.action_calls().is_empty());
}

const CHILD: &str = "EXM_ISOLATED_DEVICE_RECOVERY_FIXTURE";

async fn cold_host(root: &Path, phase: &str) {
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", "device::config_owner_tests::rollback::restoring_an_enabled_config_does_not_erase_an_unconfirmed_disconnect", "--nocapture"])
        .current_dir(root).env_clear().env(CHILD, phase).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(20), child.output())
        .await
        .expect("独立离线宿主必须有界退出")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let marker = format!(
        "device-cold-host:{phase}:{}",
        root.file_name().unwrap().to_str().unwrap()
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains(&marker));
}

async fn inspect_cold_host(phase: &str) {
    let root = std::env::current_dir().unwrap();
    let name = root.file_name().unwrap().to_str().unwrap();
    let id = name.strip_prefix("device-config-owner-").unwrap();
    assert_eq!(uuid::Uuid::parse_str(id).unwrap().to_string(), id);
    assert_eq!(
        root.parent().unwrap(),
        Path::new("/tmp/opencode").canonicalize().unwrap()
    );
    let (parent, pending, audits, stopped): (
        u32,
        BTreeSet<String>,
        Vec<DeviceAuditEvent>,
        DeviceStatus,
    ) = serde_json::from_slice(&fs::read(root.join("expected.json")).unwrap()).unwrap();
    assert_ne!(parent, std::process::id());
    assert_eq!(stopped, DeviceStatus::Disconnected);
    let cfg = isolated_config(&root, ExmConfig::load_readonly(&root));
    assert!(cfg.experiments.device_connectivity.enabled);
    let core = crate::Core::with_config(cfg).unwrap();
    let service = core.devices();
    let owner = context();
    let report = core.device_recovery_report(&owner).unwrap();
    assert_eq!(report["exclusiveOwner"], true);
    assert_eq!(report["runtimeTouchedInProcess"], false);
    assert_eq!(report["activeInProcess"], json!([]));
    assert_eq!(service.snapshots()[0].runtime.status, DeviceStatus::Unknown);
    assert!(service.candidates().is_empty() && service.capture_confirmations.lock().is_empty());
    assert!(service.audits().is_empty());
    match phase {
        "verify" => {
            assert!(service.is_closed() && !service.enabled());
            assert_eq!(report["expectedRequests"], json!(pending));
            assert_eq!(core.store.device_audits().unwrap(), audits);
            unknown(
                &core
                    .apply_config_async((*core.config()).clone())
                    .await
                    .unwrap_err(),
            );
            let verification = |externally_stopped| DeviceRecoveryVerification {
                expected_requests: pending.clone(),
                expected_config_fingerprint: report["expectedConfigFingerprint"]
                    .as_str()
                    .unwrap()
                    .into(),
                externally_stopped,
                confirmed: true,
            };
            assert!(core
                .verify_device_recovery(&owner, verification(false))
                .is_err());
            assert_eq!(core.store.pending_devices().unwrap(), pending);
            assert_eq!(core.store.device_audits().unwrap(), audits);
            let receipt = core
                .verify_device_recovery(&owner, verification(true))
                .unwrap();
            assert_eq!(receipt["replayed"], false);
            assert_eq!(receipt["processRemainsClosed"], true);
            assert!(service.is_closed() && !service.enabled());
            assert!(core
                .verify_device_recovery(&owner, verification(true))
                .is_err());
            let saved = core.store.device_audits().unwrap();
            assert_eq!(
                Some(saved.last().unwrap().request_id.as_str()),
                receipt["requestId"].as_str()
            );
        }
        "reopen" => {
            assert!(!service.is_closed() && service.enabled());
            assert_eq!(report["expectedRequests"], json!([]));
            assert_eq!(report["verificationAttemptedInProcess"], false);
        }
        _ => panic!("未知的隔离测试阶段"),
    }
    assert!(core.store.pending_devices().unwrap().is_empty());
    let after = core.store.device_audits().unwrap();
    assert_eq!(after.len(), audits.len() + 1);
    assert!(after.starts_with(&audits));
    assert_eq!(
        after.last().unwrap().action,
        "recovery.external_stop_verified"
    );
    assert_eq!(service.snapshots()[0].runtime.status, DeviceStatus::Unknown);
    assert!(service.active_requests().is_empty());
    println!("device-cold-host:{phase}:{name}");
}

#[tokio::test]
async fn restoring_an_enabled_config_does_not_erase_an_unconfirmed_disconnect() {
    if let Ok(phase) = std::env::var(CHILD) {
        return inspect_cold_host(&phase).await;
    }
    let f = Fixture::new(Outcome::Unknown).await;
    let root = f.root.clone();
    let path = f.core.config().config_path.clone();
    f.core.config().save_durable().unwrap();
    let backup = fs::read(&path).unwrap();
    f.probe.allow_return();
    let error = f.core.apply_config_async(f.disabled()).await.unwrap_err();
    unknown(&error);
    let pending = f.core.store.pending_devices().unwrap();
    let request = error
        .downcast_ref::<DeviceError>()
        .unwrap()
        .request_id
        .as_ref()
        .unwrap();
    assert!(pending.contains(request));
    let audits = f.core.store.device_audits().unwrap();
    let failed = audits
        .iter()
        .find(|a| a.action == "connection.reclaim_unconfirmed")
        .unwrap();
    assert_ne!(&failed.request_id, request);
    assert!(pending.contains(&failed.request_id));
    assert_ne!(fs::read(&path).unwrap(), backup);
    // 模拟宿主从另一路径核实停止，绝不能把 Unknown 当成外部停止证据。
    let probe = f.probe.clone();
    let record = f.original.clone();
    drop(f);
    assert_eq!(
        probe.status(&record).await.unwrap(),
        DeviceStatus::Connected
    );
    probe.inner.set_online(&record.id, false);
    let stopped = probe.status(&record).await.unwrap();
    assert_eq!(stopped, DeviceStatus::Disconnected);
    fs::write(
        root.path.join("expected.json"),
        serde_json::to_vec(&(std::process::id(), pending, audits, stopped)).unwrap(),
    )
    .unwrap();
    fs::write(&path, &backup).unwrap();
    for phase in ["verify", "reopen"] {
        cold_host(&root.path, phase).await;
        assert_eq!(fs::read(&path).unwrap(), backup);
    }
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    assert!(probe.inner.action_calls().is_empty());
}
