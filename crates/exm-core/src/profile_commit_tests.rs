use crate::{config::ExmConfig, Core};
use std::path::PathBuf;

struct Fixture {
    core: Core,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("exm-profile-commit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let mut config = ExmConfig::load_readonly(&root);
        config.data_dir = root.join(".exmachina/data");
        config.agents_dir = root.join("entities");
        config.memory_enabled = false;
        config.use_mock = true;
        config.security.auth_key = "synthetic-profile-commit-auth".into();
        config.llm.api_key.clear();
        config.llm.api_keys.clear();
        for profile in &mut config.llm_profiles {
            profile.api_key.clear();
            profile.api_keys.clear();
        }
        Self {
            core: Core::with_config(config).unwrap(),
            root,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn profile_commit_receipt_keeps_the_exact_snapshot_after_a_later_save() {
    let f = Fixture::new();
    let initial = f.core.config();
    let mut next = (*initial).clone();
    next.llm_profiles[0].name = "first publication".into();
    let first = f
        .core
        .apply_config_snapshot_if_current(&initial, next)
        .unwrap();
    let first_version = first.llm_profiles[0].revision.clone();
    let mut next = (*first).clone();
    next.llm_profiles[0].name = "second publication".into();
    let second = f
        .core
        .apply_config_snapshot_if_current(&first, next)
        .unwrap();
    assert_ne!(second.llm_profiles[0].revision, first_version);
    assert_eq!(first.llm_profiles[0].revision, first_version);
    assert_eq!(first.llm_profiles[0].name, "first publication");
    assert_eq!(second.llm_profiles[0].name, "second publication");
    let bytes = std::fs::read(&second.config_path).unwrap();
    let error = f
        .core
        .apply_config_if_current(&initial, (*initial).clone())
        .unwrap_err();
    assert!(error.is::<crate::ConfigRevisionConflict>());
    assert_eq!(std::fs::read(&second.config_path).unwrap(), bytes);
}

#[tokio::test]
async fn profile_commit_sync_async_and_a_fresh_core_share_the_same_version_rules() {
    let f = Fixture::new();
    let initial = f.core.config();
    let mut next = (*initial).clone();
    next.llm_profiles[0].name = "async definition".into();
    f.core
        .apply_config_async_if_current(&initial, next)
        .await
        .unwrap();
    let changed = f.core.config();
    assert_ne!(
        changed.llm_profiles[0].revision,
        initial.llm_profiles[0].revision
    );
    let mut next = (*changed).clone();
    next.max_concurrency += 1;
    f.core.apply_config_if_current(&changed, next).unwrap();
    let unchanged = f.core.config();
    assert_eq!(
        unchanged.llm_profiles[0].revision,
        changed.llm_profiles[0].revision
    );
    let mut restarted = (*unchanged).clone();
    restarted.data_dir = f.root.join("separate-restart-store");
    let restarted = Core::with_config(restarted).unwrap();
    assert_ne!(
        restarted.config().llm_profiles[0].revision,
        unchanged.llm_profiles[0].revision
    );
}

#[test]
fn profile_commit_preflight_keeps_unknown_device_commit_ahead_of_stale_revision() {
    let f = Fixture::new();
    let stale = f.core.config();
    let mut next = (*stale).clone();
    next.max_concurrency += 1;
    f.core.apply_config_if_current(&stale, next).unwrap();
    let snapshot = f.core.config();
    #[cfg(not(windows))]
    f.core
        .store
        .device_pending("synthetic-unconfirmed-config", true)
        .unwrap();
    // Windows 不能取得设备写入租约。直接放置待核验副本，验证预检不会改写它。
    #[cfg(windows)]
    let evidence = {
        let path = snapshot.data_dir.join("device_admission/active.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, br#"["synthetic-unconfirmed-config"]"#).unwrap();
        path
    };
    f.core.devices().close_admission();
    #[cfg(not(windows))]
    let pending = f.core.store.pending_devices().unwrap();
    #[cfg(windows)]
    let pending = std::fs::read(&evidence).unwrap();
    let before = std::fs::read(&snapshot.config_path).unwrap();
    let error = f.core.preflight_config_snapshot(&stale).unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<crate::device::DeviceError>()
            .unwrap()
            .category,
        crate::device::DeviceErrorCategory::CommitUnconfirmed
    );
    assert!(!error.is::<crate::ConfigRevisionConflict>());
    #[cfg(not(windows))]
    assert_eq!(f.core.store.pending_devices().unwrap(), pending);
    #[cfg(windows)]
    assert_eq!(std::fs::read(&evidence).unwrap(), pending);
    assert_eq!(std::fs::read(&snapshot.config_path).unwrap(), before);
}
