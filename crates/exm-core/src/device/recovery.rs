//! 离线、单写宿主的人工核验。不会重放设备动作或清理损坏证据。
use super::*;
use crate::command::{CommandActorKind, CommandEntry};
use crate::command_service::CommandTransportContext;
use sha2::{Digest, Sha256};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRecoveryVerification {
    pub expected_requests: BTreeSet<String>,
    pub expected_config_fingerprint: String,
    pub externally_stopped: bool,
    pub confirmed: bool,
}

pub(super) fn acquire_owner(
    store: &crate::store::Store,
) -> anyhow::Result<Arc<crate::store::ServiceOwnerLease>> {
    store.acquire_service_owner(crate::store::ServiceOwner::Devices)
}

fn owner(context: &CommandTransportContext) -> anyhow::Result<()> {
    anyhow::ensure!(
        context.authenticated
            && matches!(context.entry, CommandEntry::Cli)
            && matches!(context.actor.kind, CommandActorKind::User)
            && !context.actor.id.is_empty()
            && context.actor.id.len() <= 256
            && !context.actor.id.chars().any(char::is_control)
            && context.actor.roles.iter().any(|role| role == "owner"),
        "设备未知核验仅限离线本地用户CLI，不接受HTTP、模型或TUI管理命令"
    );
    Ok(())
}

impl crate::Core {
    /// 仅返回引用/配置摘要，不查询外部状态，不读媒体，不修复日志。
    pub fn device_recovery_report(
        &self,
        context: &CommandTransportContext,
    ) -> anyhow::Result<serde_json::Value> {
        owner(context)?;
        let service = self.devices();
        let pending = self.store.pending_devices()?;
        self.store.device_audits()?;
        let fingerprint = service.recovery_config_fingerprint()?;
        let owns = service
            .owner_lease
            .lock()
            .as_ref()
            .is_some_and(|owner| owner.check().is_ok());
        Ok(
            serde_json::json!({"experimental":true,"admissionClosed":service.is_closed(),
            "exclusiveOwner":owns,"expectedRequests":pending,
            "expectedConfigFingerprint":fingerprint,"activeInProcess":service.active_requests(),
            "verificationAttemptedInProcess":service.recovery_attempted.load(std::sync::atomic::Ordering::SeqCst),
            "runtimeTouchedInProcess":service.runtime_touched.load(std::sync::atomic::Ordering::SeqCst),
            "requiresExternalStopVerification":true,"retryAutomatically":false}),
        )
    }

    pub fn verify_device_recovery(
        &self,
        context: &CommandTransportContext,
        verification: DeviceRecoveryVerification,
    ) -> anyhow::Result<serde_json::Value> {
        owner(context)?;
        let service = self.devices();
        let _management = service
            .management
            .try_lock()
            .map_err(|_| anyhow::anyhow!("设备管理活动尚未退出"))?;
        let _transition = service.transition.lock();
        anyhow::ensure!(
            service
                .owner_lease
                .lock()
                .as_ref()
                .is_some_and(|owner| owner.check().is_ok()),
            "没有可核验的目录独占权；先停止另一个设备写宿主，不重建旧证据"
        );
        anyhow::ensure!(
            service.is_closed()
                && service.generation() == 0
                && service.active.lock().is_empty()
                && !service
                    .runtime_touched
                    .load(std::sync::atomic::Ordering::SeqCst),
            "核验必须在停止全部活动并显式重开后的离线进程进行；当前进程不能在线解锁"
        );
        anyhow::ensure!(
            verification.confirmed && verification.externally_stopped,
            "必须人工核实全部相关外部播放、采集、配对/连接已停止；取消请求、断线或重启本身不是证明"
        );
        anyhow::ensure!(
            verification.expected_config_fingerprint == service.recovery_config_fingerprint()?,
            "设备配置摘要已变化，重新读取并核实"
        );
        anyhow::ensure!(
            !service
                .recovery_attempted
                .swap(true, std::sync::atomic::Ordering::SeqCst),
            "本进程已尝试提交核验；保持关闭，退出并显式重开后再读取完整证据，不在线重试"
        );
        let request = crate::types::new_id();
        let evidence = DeviceAuditEvent {
            request_id: request.clone(),
            actor: context.actor.id.clone(),
            session_id: None,
            action: "recovery.external_stop_verified".into(),
            device_id: None,
            result: format!(
                "人工核验外部停止；config={}；pending={}；不认定成功、不重放、不恢复确认或旧授权",
                verification.expected_config_fingerprint,
                hex_digest(&serde_json::to_vec(&verification.expected_requests)?)
            ),
            error_category: None,
            at: crate::types::now_iso(),
        };
        if let Err(error) = self
            .store
            .verify_device_pending(&verification.expected_requests, &evidence)
        {
            service.close_admission();
            return Err(error.context("设备核验提交未知或CAS冲突；当前进程保持关闭，不自动重试"));
        }
        // 不打开当前进程，不清理active，不制造设备Connected/播放成功状态。
        Ok(
            serde_json::json!({"experimental":true,"requestId":request,"verifiedForReopen":true,
            "processRemainsClosed":true,"replayed":false,"accepted":false,"retryAutomatically":false}),
        )
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
impl DeviceService {
    fn recovery_config_fingerprint(&self) -> anyhow::Result<String> {
        Ok(hex_digest(&serde_json::to_vec(&(
            self.config(),
            self.records(),
        ))?))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::command::CommandActor;

    struct Fixture {
        root: std::path::PathBuf,
        config: crate::config::ExmConfig,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::path::PathBuf::from("/tmp/opencode")
                .join(format!("device-recovery-{}", crate::types::new_id()));
            std::fs::create_dir_all(root.join("workspace")).unwrap();
            let mut config = crate::config::ExmConfig::load(&root);
            config.use_mock = true;
            config.data_dir = root.join("data");
            config.workspace_root = root.join("workspace");
            config.memory_md_path = root.join("workspace/MEMORY.md");
            config.agents_dir = root.join("agents");
            config.memory_enabled = false;
            config.llm_profiles.clear();
            config.active_profile.clear();
            config.mcp_servers.clear();
            config.nexus.links.clear();
            config.nexus.devices.clear();
            config.experiments.device_connectivity.enabled = false;
            Self { root, config }
        }
        fn open(&self) -> crate::Core {
            crate::Core::with_config(self.config.clone()).unwrap()
        }
        fn seed_unknown(&self) {
            let core = self.open();
            for request in ["request-one", "request-two"] {
                core.store.device_pending(request, true).unwrap();
            }
            core.devices().close_admission();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn context() -> CommandTransportContext {
        CommandTransportContext {
            entry: CommandEntry::Cli,
            authenticated: true,
            actor: CommandActor {
                id: "local-recovery-fixture".into(),
                kind: CommandActorKind::User,
                roles: vec!["owner".into()],
            },
            session: None,
            project: None,
            flow: None,
            capabilities: vec![],
        }
    }
    fn verification(report: &serde_json::Value) -> DeviceRecoveryVerification {
        DeviceRecoveryVerification {
            expected_requests: serde_json::from_value(report["expectedRequests"].clone()).unwrap(),
            expected_config_fingerprint: report["expectedConfigFingerprint"]
                .as_str()
                .unwrap()
                .into(),
            externally_stopped: true,
            confirmed: true,
        }
    }

    #[test]
    fn 离线新宿主完整核验先审计后清集合_当前仍关闭且不可重复提交() {
        let fixture = Fixture::new();
        fixture.seed_unknown();
        let core = fixture.open();
        let context = context();
        let report = core.device_recovery_report(&context).unwrap();
        assert_eq!(report["exclusiveOwner"], true);
        assert_eq!(report["activeInProcess"], serde_json::json!([]));
        assert_eq!(core.devices().generation(), 0);
        let result = core
            .verify_device_recovery(&context, verification(&report))
            .unwrap();
        assert_eq!(result["processRemainsClosed"], true);
        assert_eq!(result["replayed"], false);
        assert!(core.store.pending_devices().unwrap().is_empty());
        assert!(core.devices().is_closed());
        let audits = core.store.device_audits().unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "recovery.external_stop_verified");
        assert!(core
            .verify_device_recovery(&context, verification(&report))
            .is_err());
        assert_eq!(core.store.device_audits().unwrap().len(), 1);
        assert!(core.store.pending_devices().unwrap().is_empty());
        drop(core);
        let reopened = fixture.open();
        assert!(!reopened.devices().is_closed());
        assert!(reopened.store.pending_devices().unwrap().is_empty());
    }

    #[test]
    fn 非_cli_非用户_未确认和旧配置不得核验_完整pending冲突不得部分清除() {
        let fixture = Fixture::new();
        fixture.seed_unknown();
        let core = fixture.open();
        let trusted = context();
        let report = core.device_recovery_report(&trusted).unwrap();
        let before = core.store.pending_devices().unwrap();
        for entry in [
            CommandEntry::Tui,
            CommandEntry::Http,
            CommandEntry::Chat,
            CommandEntry::WebUi,
            CommandEntry::Plugin,
        ] {
            let mut untrusted = trusted.clone();
            untrusted.entry = entry;
            assert!(core.device_recovery_report(&untrusted).is_err());
            assert!(core
                .verify_device_recovery(&untrusted, verification(&report))
                .is_err());
        }
        let mut untrusted = trusted.clone();
        untrusted.actor.kind = CommandActorKind::Agent;
        assert!(core
            .verify_device_recovery(&untrusted, verification(&report))
            .is_err());
        let mut unconfirmed = verification(&report);
        unconfirmed.externally_stopped = false;
        assert!(core.verify_device_recovery(&trusted, unconfirmed).is_err());
        let mut stale = verification(&report);
        stale.expected_config_fingerprint = "0".repeat(64);
        assert!(core.verify_device_recovery(&trusted, stale).is_err());
        assert_eq!(
            core.device_recovery_report(&trusted).unwrap()["verificationAttemptedInProcess"],
            false
        );
        let mut incomplete = verification(&report);
        incomplete.expected_requests.remove("request-two");
        assert!(core.verify_device_recovery(&trusted, incomplete).is_err());
        assert_eq!(core.store.pending_devices().unwrap(), before);
        assert!(core.store.device_audits().unwrap().is_empty());
        assert!(
            core.verify_device_recovery(&trusted, verification(&report))
                .is_err(),
            "提交冲突后须退出重开，不能在线补交"
        );
        drop(core);
        let reopened = fixture.open();
        let report = reopened.device_recovery_report(&trusted).unwrap();
        assert!(reopened
            .verify_device_recovery(&trusted, verification(&report))
            .is_ok());
    }

    #[test]
    fn 审计半行保留完整未知集合_不修复不清零且本进程不能再次核验() {
        let fixture = Fixture::new();
        fixture.seed_unknown();
        let core = fixture.open();
        let context = context();
        let report = core.device_recovery_report(&context).unwrap();
        let pending = core.store.pending_devices().unwrap();
        let path = fixture.root.join("data/device_audit/events.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{partial").unwrap();
        assert!(core
            .verify_device_recovery(&context, verification(&report))
            .is_err());
        assert_eq!(core.store.pending_devices().unwrap(), pending);
        assert!(core.devices().is_closed());
        assert_eq!(std::fs::read(&path).unwrap(), b"{partial");
        assert!(core
            .verify_device_recovery(&context, verification(&report))
            .unwrap_err()
            .to_string()
            .contains("本进程已尝试"));
    }

    #[test]
    fn 配置代际为零不代表离线新宿主_普通动作或会话停止后必须重开() {
        for action in ["request", "session_stop"] {
            let fixture = Fixture::new();
            fixture.seed_unknown();
            let core = fixture.open();
            let trusted = context();
            let report = core.device_recovery_report(&trusted).unwrap();
            let pending = core.store.pending_devices().unwrap();
            let service = core.devices();
            if action == "session_stop" {
                service.end_session("original-session");
            } else {
                service
                    .validate_context(&DeviceRequestContext::new("local-device-fixture", None))
                    .unwrap();
            }
            assert_eq!(
                service.generation(),
                0,
                "普通请求不借改变配置代际破坏其他动作"
            );
            assert!(service.active.lock().is_empty());
            assert!(core
                .verify_device_recovery(&trusted, verification(&report))
                .is_err());
            assert_eq!(core.store.pending_devices().unwrap(), pending);
            assert!(core.store.device_audits().unwrap().is_empty());
            assert_eq!(
                core.device_recovery_report(&trusted).unwrap()["verificationAttemptedInProcess"],
                false
            );
            drop(service);
            drop(core);
            let reopened = fixture.open();
            let report = reopened.device_recovery_report(&trusted).unwrap();
            assert_eq!(report["runtimeTouchedInProcess"], false);
            assert!(reopened
                .verify_device_recovery(&trusted, verification(&report))
                .is_ok());
        }
    }
}
