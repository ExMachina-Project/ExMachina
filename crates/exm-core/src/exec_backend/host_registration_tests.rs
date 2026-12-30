//! 当前宿主登记的隔离领域回归；仅编写，未运行，不启动进程、容器、远端或模型。
use super::*;
use crate::{execution_context::WorkspaceBoundary, types::ToolScope};
use std::sync::atomic::AtomicUsize;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let root =
            PathBuf::from("/tmp/opencode").join(format!("backend-registration-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        Self(root)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_core(temp: &Temp) -> Arc<Core> {
    let mut config = ExmConfig::load(&temp.0);
    config.use_mock = true;
    config.memory_enabled = false;
    config.mcp_servers.clear();
    config.nexus.links.clear();
    config.nexus.devices.clear();
    config.llm_profiles.clear();
    config.active_profile.clear();
    config.llm.api_key.clear();
    config.llm.api_keys.clear();
    config.llm.base_url.clear();
    config.data_dir = temp.0.join("data");
    config.agents_dir = temp.0.join("registry");
    config.workspace_root = temp.0.join("project");
    config.memory_md_path = temp.0.join("project/MEMORY.md");
    Arc::new(Core::with_config(config).unwrap())
}

struct FixtureLauncher {
    id: String,
    starts: AtomicUsize,
    controls: AtomicUsize,
}
#[async_trait::async_trait]
impl BackendLauncher for FixtureLauncher {
    fn backend_id(&self) -> &str {
        &self.id
    }
    async fn start(&self, _: &PreparedJob, _: &str) -> Result<BackendJobHandle, String> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Err("fixture must not launch".into())
    }
    async fn poll(&self, _: &BackendJobHandle) -> BackendJobPoll {
        self.controls.fetch_add(1, Ordering::SeqCst);
        BackendJobPoll::Disconnected {
            detail: "fixture only".into(),
        }
    }
    async fn cancel(&self, _: &BackendJobHandle) -> Result<(), String> {
        self.controls.fetch_add(1, Ordering::SeqCst);
        Err("no real stop evidence".into())
    }
    async fn reap(&self, _: &BackendJobHandle) -> Result<JobOutcome, String> {
        self.controls.fetch_add(1, Ordering::SeqCst);
        Err("no real reap evidence".into())
    }
}

/// 原监督器组合夹具只返回Running，不自报工作完成或任何产物验收。
struct RunningLauncher {
    starts: AtomicUsize,
    cancels: AtomicUsize,
    reaps: AtomicUsize,
}
#[async_trait::async_trait]
impl BackendLauncher for RunningLauncher {
    fn backend_id(&self) -> &str {
        "container"
    }
    async fn start(&self, job: &PreparedJob, id: &str) -> Result<BackendJobHandle, String> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(BackendJobHandle {
            backend_id: job.spec.backend_id.clone(),
            job_id: id.into(),
            reference: format!("original-{id}"),
        })
    }
    async fn poll(&self, _: &BackendJobHandle) -> BackendJobPoll {
        BackendJobPoll::Running
    }
    async fn cancel(&self, handle: &BackendJobHandle) -> Result<(), String> {
        if handle.reference != format!("original-{}", handle.job_id) {
            return Err("not original fixture handle".into());
        }
        self.cancels.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn reap(&self, handle: &BackendJobHandle) -> Result<JobOutcome, String> {
        if handle.reference != format!("original-{}", handle.job_id) {
            return Err("not original fixture handle".into());
        }
        self.reaps.fetch_add(1, Ordering::SeqCst);
        Ok(JobOutcome {
            code: None,
            artifacts: vec![],
            logs: vec![],
        })
    }
}

/// 只有测试构造：自己持有完整预期声明、适配器Arc及隔离根，不因claim自报Ready就通过。
/// 该oracle不是当前真实宿主或容器的核验owner，不装入任何生产启动路径。
struct FixtureVerifier {
    descriptor: ExecutionBackendDescriptor,
    launcher: Arc<dyn BackendLauncher>,
    root: PathBuf,
    revoked: AtomicBool,
    calls: AtomicUsize,
    after: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}
impl HostBackendVerifier for FixtureVerifier {
    fn verify(&self, claim: &HostBackendClaim) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.revoked.load(Ordering::Acquire)
            || claim.descriptor() != &self.descriptor
            || !Arc::ptr_eq(claim.launcher(), &self.launcher)
            || claim.store_root() != self.root.as_path()
            || claim.host_nonce().is_empty()
            || claim.registration_nonce().is_empty()
            || claim.evidence_ref() != "fixture:independent-facts-v1"
            || claim.expires_at_ms() <= claim.issued_at_ms()
        {
            return Err("independent fixture facts mismatch".into());
        }
        let after = self.after.lock().take();
        if let Some(after) = after {
            after();
        }
        Ok(())
    }
}

fn facts(
    core: &Core,
    id: &str,
) -> (
    ExecutionBackendDescriptor,
    Arc<FixtureLauncher>,
    Arc<FixtureVerifier>,
) {
    let mut descriptor = ExecutionBackendRegistry::builtin(false, true, false)
        .get("container")
        .unwrap()
        .clone();
    descriptor.id = id.into();
    descriptor.display_name = format!("isolated fixture {id}");
    let launcher = Arc::new(FixtureLauncher {
        id: id.into(),
        starts: AtomicUsize::new(0),
        controls: AtomicUsize::new(0),
    });
    let verifier = Arc::new(FixtureVerifier {
        descriptor: descriptor.clone(),
        launcher: launcher.clone(),
        root: std::fs::canonicalize(core.store.root()).unwrap(),
        revoked: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
        after: Mutex::new(None),
    });
    (descriptor, launcher, verifier)
}

fn register(
    core: &Arc<Core>,
    descriptor: &ExecutionBackendDescriptor,
    launcher: &Arc<FixtureLauncher>,
    verifier: &Arc<FixtureVerifier>,
) -> HostBackendRegistrationLease {
    core.register_execution_backend(
        descriptor.clone(),
        launcher.clone(),
        verifier.clone(),
        "fixture:independent-facts-v1",
        Duration::from_secs(60),
    )
    .unwrap()
}

fn request(temp: &Temp, backend: &str) -> (BackendAuthorization, BackendSelectionRequest, JobSpec) {
    let project = temp
        .0
        .join("project")
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    let execution = ExecutionContext::root(
        "registration-fixture-session",
        WorkspaceBoundary::project(project),
        ToolScope::Computer,
        ["terminal"],
        false,
        false,
        Some(10),
    )
    .unwrap();
    let identity = IdentityRequest {
        uid: Some(1001),
        gid: Some(1001),
        elevated: false,
    };
    let authority = BackendAuthorization::new(
        execution.clone(),
        Some("fixture-project".into()),
        identity.clone(),
    )
    .unwrap();
    let request = BackendSelectionRequest {
        execution: execution.clone(),
        project_id: Some("fixture-project".into()),
        required_tools: ["terminal".into()].into_iter().collect(),
        browser: false,
        network: NetworkRequirement::none(),
        mounts: vec![],
        identity,
        resources: ResourceRequest {
            memory_mb: Some(128),
            processes: Some(8),
            timeout_ms: 1000,
        },
        persistence: PersistenceCapability::ProjectWorkspace,
        cancellation: true,
        external_effects: false,
        isolation_required: true,
        preferred: vec![],
        required_backend: Some(backend.into()),
    };
    let spec = JobSpec {
        execution,
        project_id: request.project_id.clone(),
        backend_id: backend.into(),
        operation: JobOperation::Write,
        operation_id: "fixture-operation".into(),
        command: vec!["fixture-never-execute".into()],
        timeout_ms: 1000,
        artifacts: vec![],
        summary: "fixture only, no real start evidence".into(),
    };
    (authority, request, spec)
}

#[test]
fn 默认无独立owner_自报_ready声明不使_core隔离后端可选择() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (_, launcher, _) = facts(&core, "container");
    let (authority, request, spec) = request(&temp, "container");
    assert!(!core.execution_backends().get("container").unwrap().ready());
    assert!(core
        .execution_backends()
        .prepare_job(&authority, &request, spec)
        .is_err());
    assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
    assert_eq!(launcher.controls.load(Ordering::SeqCst), 0);
}

#[test]
fn 完整独立事实接纳只影响当前目录_不写账本或启动后端() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let path = temp.0.join("data/execution_backend/jobs.json");
    let before = std::fs::read(&path).unwrap();
    let lease = register(&core, &descriptor, &launcher, &verifier);
    assert_eq!(lease.backend_id(), "container");
    assert!(!lease.registration_nonce().is_empty());
    assert_eq!(
        core.execution_backends().get("container"),
        Some(&descriptor)
    );
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
    assert_eq!(launcher.controls.load(Ordering::SeqCst), 0);
    assert!(verifier.calls.load(Ordering::SeqCst) >= 2);
}

#[test]
fn verifier拒绝时不写活动登记_恢复wire_ready不能补签() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    verifier.revoked.store(true, Ordering::Release);
    assert!(core
        .register_execution_backend(
            descriptor,
            launcher.clone(),
            verifier,
            "fixture:independent-facts-v1",
            Duration::from_secs(60)
        )
        .is_err());
    assert!(core.registered_backend_bindings().is_empty());
    assert!(!core.execution_backends().get("container").unwrap().ready());
    assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
}

#[test]
fn 同名替代launcher和复制descriptor不能借原独立证据登记() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let (_, other, _) = facts(&core, "container");
    assert!(core
        .register_execution_backend(
            descriptor.clone(),
            other.clone(),
            verifier.clone(),
            "fixture:independent-facts-v1",
            Duration::from_secs(60)
        )
        .is_err());
    let mut changed = descriptor.clone();
    changed.capabilities.resources.memory_mb = Some(8192);
    assert!(core
        .register_execution_backend(
            changed,
            launcher.clone(),
            verifier.clone(),
            "fixture:independent-facts-v1",
            Duration::from_secs(60)
        )
        .is_err());
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let supervisor = core.execution_supervisor(other.clone());
    assert!(supervisor
        .inner
        .host
        .as_ref()
        .unwrap()
        .registration
        .is_none());
    assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
    assert_eq!(other.starts.load(Ordering::SeqCst), 0);
    drop(lease);
}

#[test]
fn 活动登记拒绝覆盖_失败尝试不撤销原lease() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    assert!(core
        .register_execution_backend(
            descriptor.clone(),
            launcher.clone(),
            verifier.clone(),
            "fixture:independent-facts-v1",
            Duration::from_secs(60)
        )
        .is_err());
    assert!(lease.binding.check(&core).is_ok());
    assert_eq!(core.registered_backend_bindings().len(), 1);
}

#[test]
fn lease释放后缓存目录不能再选择_同_id重新登记不复活原准备或监督器() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let nonce = lease.registration_nonce().to_owned();
    let cached = core.execution_backends();
    let (authority, request, spec) = request(&temp, "container");
    let prepared = cached
        .prepare_job(&authority, &request, spec.clone())
        .unwrap();
    let old = core.execution_supervisor(launcher.clone());
    assert!(old
        .inner
        .host
        .as_ref()
        .unwrap()
        .registration_current(&core, &prepared));
    drop(lease);
    assert!(cached.select(&authority, &request).is_err());
    assert!(cached
        .prepare_job(&authority, &request, spec.clone())
        .is_err());
    let renewed = register(&core, &descriptor, &launcher, &verifier);
    assert_ne!(renewed.registration_nonce(), nonce);
    let fresh = core
        .execution_backends()
        .prepare_job(&authority, &request, spec)
        .unwrap();
    let fresh_supervisor = core.execution_supervisor(launcher.clone());
    assert!(fresh_supervisor
        .inner
        .host
        .as_ref()
        .unwrap()
        .registration_current(&core, &fresh));
    assert!(!fresh_supervisor
        .inner
        .host
        .as_ref()
        .unwrap()
        .registration_current(&core, &prepared));
    assert!(!old
        .inner
        .host
        .as_ref()
        .unwrap()
        .registration_current(&core, &fresh));
    assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
}

#[test]
fn 相同wire_ready的手工registry准备不能取得_core登记证明() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let _lease = register(&core, &descriptor, &launcher, &verifier);
    let mut untrusted = ExecutionBackendRegistry::new();
    untrusted.register(descriptor).unwrap();
    let (authority, request, spec) = request(&temp, "container");
    let prepared = untrusted.prepare_job(&authority, &request, spec).unwrap();
    assert!(prepared.host_binding.is_none());
    assert!(!core
        .execution_supervisor(launcher)
        .inner
        .host
        .as_ref()
        .unwrap()
        .registration_current(&core, &prepared));
}

#[tokio::test]
async fn 当前_core准备不能移到无宿主监督器绕过来源预算和调用身份() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let _lease = register(&core, &descriptor, &launcher, &verifier);
    let (authority, request, spec) = request(&temp, "container");
    let prepared = core
        .execution_backends()
        .prepare_job(&authority, &request, spec)
        .unwrap();
    let supervisor = ExecJobSupervisor::new(launcher.clone());
    let refusal = supervisor.start(prepared).await.unwrap_err();
    assert_eq!(refusal.code, "forbidden");
    assert!(refusal.job_id.is_none());
    assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
    assert!(supervisor.list().await.is_empty());
}

#[tokio::test]
async fn 当前_core准备不能直接交公开远端适配器跳过原监督器_不创建发送记录() {
    // 同crate构造无网络client，仅核真实start写前门禁；不连接loopback或任何远端。
    let temp = Temp::new();
    let core = open_core(&temp);
    let (mut descriptor, _, _) = facts(&core, "remote");
    descriptor.kind = BackendKind::Remote;
    let remote =
        Arc::new(super::super::remote::RemoteBackendLauncher::isolated_fixture(descriptor.clone()));
    let verifier = Arc::new(FixtureVerifier {
        descriptor: descriptor.clone(),
        launcher: remote.clone(),
        root: std::fs::canonicalize(core.store.root()).unwrap(),
        revoked: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
        after: Mutex::new(None),
    });
    let _lease = core
        .register_execution_backend(
            descriptor,
            remote.clone(),
            verifier,
            "fixture:independent-facts-v1",
            Duration::from_secs(60),
        )
        .unwrap();
    let (authority, request, spec) = request(&temp, "remote");
    let job = core
        .execution_backends()
        .prepare_job(&authority, &request, spec)
        .unwrap();
    assert!(remote
        .start(&job, "job-direct-core-denied")
        .await
        .unwrap_err()
        .contains("原监督器"));
    assert_eq!(remote.attempts_for_test(), 0);
}

#[test]
fn 配置_a到_b到_a没有中间读回_旧登记仍永久失效() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let original = core.config();
    let mut other = (*original).clone();
    other.memory_enabled = !other.memory_enabled;
    core.apply_config_if_current(&original, other).unwrap();
    let intermediate = core.config();
    core.apply_config_if_current(&intermediate, (*original).clone())
        .unwrap();
    assert!(!Arc::ptr_eq(&core.config(), &original));
    assert!(lease.binding.check(&core).is_err());
    assert!(!core.execution_backends().get("container").unwrap().ready());
}

#[test]
fn 配置保存失败即使未安装新_arc_原后端验证也已退役() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let original = core.config();
    let mut failed = (*original).clone();
    failed.config_path = temp.0.join("cannot-write-config-file");
    std::fs::create_dir(&failed.config_path).unwrap();
    assert!(core.apply_config_if_current(&original, failed).is_err());
    assert!(Arc::ptr_eq(&core.config(), &original));
    assert!(lease.binding.check(&core).is_err());
    assert!(!core.execution_backends().get("container").unwrap().ready());
}

#[test]
fn 配置写owner持锁时拒新登记_不写旧验证记录() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let _write = core.config_apply_lock.try_lock().unwrap();
    assert!(core
        .register_execution_backend(
            descriptor,
            launcher,
            verifier,
            "fixture:independent-facts-v1",
            Duration::from_secs(60)
        )
        .is_err());
    assert!(core.registered_backend_bindings().is_empty());
}

#[test]
fn 独立owner失效被观察后恢复相同事实_不在线解除旧登记闩() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    verifier.revoked.store(true, Ordering::Release);
    assert!(lease.binding.check(&core).is_err());
    verifier.revoked.store(false, Ordering::Release);
    assert!(lease.binding.check(&core).is_err());
    assert!(!core.execution_backends().get("container").unwrap().ready());
}

#[test]
fn verifier回调后复核配置代际_不使用回调前快照发布_ready() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let original = Arc::downgrade(&core);
    *verifier.after.lock() = Some(Box::new(move || {
        let core = original.upgrade().unwrap();
        let expected = core.config();
        core.apply_config_if_current(&expected, (*expected).clone())
            .unwrap();
    }));
    assert!(lease.binding.check(&core).is_err());
    assert!(!lease.binding.active.load(Ordering::Acquire));
}

#[test]
fn 数据根替换后即使恢复旧目录_已观察登记仍不能恢复() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let root = temp.0.join("data");
    let old = temp.0.join("original-data");
    std::fs::rename(&root, &old).unwrap();
    std::fs::create_dir(&root).unwrap();
    assert!(lease.binding.check(&core).is_err());
    std::fs::remove_dir(&root).unwrap();
    std::fs::rename(&old, &root).unwrap();
    assert!(lease.binding.check(&core).is_err());
    assert!(!core.execution_backends().get("container").unwrap().ready());
}

#[test]
fn 目录别名不能借原inode重定向登记核验() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let root = temp.0.join("data");
    let old = temp.0.join("original-data");
    std::fs::rename(&root, &old).unwrap();
    std::os::unix::fs::symlink(&old, &root).unwrap();
    assert!(lease.binding.check(&core).is_err());
    std::fs::remove_file(&root).unwrap();
    std::fs::rename(&old, &root).unwrap();
    assert!(lease.binding.check(&core).is_err());
}

#[tokio::test(start_paused = true)]
async fn 单调期限到期拒旧缓存_不依赖墙钟正常前进() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let cached = core.execution_backends();
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(lease.binding.check(&core).is_err());
    let (authority, request, _) = request(&temp, "container");
    assert!(cached.select(&authority, &request).is_err());
}

#[tokio::test]
async fn 显式lease释放通知原等待者_不等调用方poll才撤销() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let binding = lease.binding.clone();
    drop(lease);
    tokio::time::timeout(Duration::from_secs(1), binding.wait_revoked())
        .await
        .unwrap();
    assert!(binding.check_original().is_err());
    assert_eq!(
        launcher.controls.load(Ordering::SeqCst),
        0,
        "通知撤权不等于伪造真实stop/reap确认"
    );
}

#[tokio::test]
async fn 原_core退出主动撤销_外持lease或registry不延长宿主执行权() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let binding = lease.binding.clone();
    let cached = core.execution_backends();
    drop(core);
    tokio::time::timeout(Duration::from_secs(1), binding.wait_revoked())
        .await
        .unwrap();
    assert!(binding.check_original().is_err());
    let (authority, request, _) = request(&temp, "container");
    assert!(cached.select(&authority, &request).is_err());
}

#[test]
fn 登记字节期限平台和适配器参数边界_不能由_ready绕过() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    for duration in [Duration::ZERO, Duration::from_secs(24 * 60 * 60 + 1)] {
        assert!(core
            .register_execution_backend(
                descriptor.clone(),
                launcher.clone(),
                verifier.clone(),
                "fixture:independent-facts-v1",
                duration
            )
            .is_err());
    }
    for reference in [
        "",
        "https://credentials.invalid/private",
        "credential with spaces",
        "bad\nline",
    ] {
        assert!(core
            .register_execution_backend(
                descriptor.clone(),
                launcher.clone(),
                verifier.clone(),
                reference,
                Duration::from_secs(1)
            )
            .is_err());
    }
    let mut large = descriptor.clone();
    large.display_name = "x".repeat(65_537);
    assert!(core
        .register_execution_backend(
            large,
            launcher.clone(),
            verifier.clone(),
            "fixture:independent-facts-v1",
            Duration::from_secs(1)
        )
        .is_err());
    let mut wrong_kind = descriptor.clone();
    wrong_kind.kind = BackendKind::Remote;
    assert!(core
        .register_execution_backend(
            wrong_kind,
            launcher,
            verifier,
            "fixture:independent-facts-v1",
            Duration::from_secs(1)
        )
        .is_err());
    assert!(core.registered_backend_bindings().is_empty());
}

#[test]
fn 登记32个不同_id满额不淘汰旧记录_释放lease也不为新_id腾证据槽() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let mut leases = Vec::new();
    for index in 0..32 {
        let (descriptor, launcher, verifier) = facts(&core, &format!("fixture-{index}"));
        leases.push(register(&core, &descriptor, &launcher, &verifier));
    }
    assert_eq!(core.registered_backend_bindings().len(), 32);
    drop(leases.remove(0));
    let (descriptor, launcher, verifier) = facts(&core, "fixture-33");
    assert!(core
        .register_execution_backend(
            descriptor,
            launcher,
            verifier,
            "fixture:independent-facts-v1",
            Duration::from_secs(60)
        )
        .is_err());
    assert_eq!(core.registered_backend_bindings().len(), 32);
    assert!(core
        .registered_backend_bindings()
        .iter()
        .any(|binding| binding.descriptor().id == "fixture-0"));
}

#[test]
fn 原宿主1024次登记换代后拒1025_不通过重用同_id清水位() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let mut first = None;
    for index in 0..1024 {
        let lease = register(&core, &descriptor, &launcher, &verifier);
        if index == 0 {
            first = Some(lease.binding.clone());
        }
        drop(lease);
    }
    assert_eq!(
        core.execution_backend_registrations.state.lock().generation,
        1024
    );
    assert!(core
        .register_execution_backend(
            descriptor,
            launcher,
            verifier,
            "fixture:independent-facts-v1",
            Duration::from_secs(60)
        )
        .is_err());
    assert!(first.unwrap().check(&core).is_err());
    assert_eq!(core.registered_backend_bindings().len(), 1);
}

#[test]
fn 所有候选核验后再查所选登记_后续verifier撤销首选不能返回旧_ready() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (first, launcher, verifier) = facts(&core, "fixture-first");
    let lease = register(&core, &first, &launcher, &verifier);
    let (second, other, second_verifier) = facts(&core, "fixture-second");
    let _other_lease = register(&core, &second, &other, &second_verifier);
    let cached = core.execution_backends();
    let original = lease.binding.clone();
    *second_verifier.after.lock() = Some(Box::new(move || original.retire()));
    let (authority, mut request, _) = request(&temp, "fixture-first");
    request.required_backend = None;
    request.preferred = vec!["fixture-first".into(), "fixture-second".into()];
    let result = cached.select(&authority, &request);
    assert_eq!(result.unwrap_err().code, BackendRejectCode::NoReadyBackend);
    assert!(lease.binding.check(&core).is_err());
    assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn 工具宿主重建开始即通知原owner撤销_不等待下一次目录查询() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let (descriptor, launcher, verifier) = facts(&core, "container");
    let lease = register(&core, &descriptor, &launcher, &verifier);
    let original_tools = core.orchestrator().tools.clone();
    core.rebuild_orchestrator(None).unwrap();
    assert!(!Arc::ptr_eq(&original_tools, &core.orchestrator().tools));
    tokio::time::timeout(Duration::from_secs(1), lease.binding.wait_revoked())
        .await
        .unwrap();
    assert!(!lease.binding.active.load(Ordering::Acquire));
    assert_eq!(
        launcher.controls.load(Ordering::SeqCst),
        0,
        "没有真实启动的登记不能凭通知伪造stop/reap"
    );
}

#[tokio::test]
async fn core原工具入口启动后释放验证lease_无主动poll仍由原owner有界回收且保留未知() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let definition = serde_json::from_value(serde_json::json!({"identifier":"fixture-backend","name":"fixture backend",
        "description":"isolated host invocation fixture","domain":"review","tier":"unit","tools":["terminal"]})).unwrap();
    core.registry.upsert_single(definition, None).unwrap();
    let project = temp
        .0
        .join("project")
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    let session = core
        .store
        .create_session_in(
            "original backend invocation",
            "single:fixture-backend",
            Some(project),
        )
        .unwrap();
    let (descriptor, _, _) = facts(&core, "container");
    let launcher = Arc::new(RunningLauncher {
        starts: AtomicUsize::new(0),
        cancels: AtomicUsize::new(0),
        reaps: AtomicUsize::new(0),
    });
    let verifier = Arc::new(FixtureVerifier {
        descriptor: descriptor.clone(),
        launcher: launcher.clone(),
        root: std::fs::canonicalize(core.store.root()).unwrap(),
        revoked: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
        after: Mutex::new(None),
    });
    let lease = core
        .register_execution_backend(
            descriptor,
            launcher.clone(),
            verifier,
            "fixture:independent-facts-v1",
            Duration::from_secs(60),
        )
        .unwrap();
    let supervisor = core.execution_supervisor(launcher.clone());
    let weak = Arc::downgrade(&core);
    let started = Arc::new(Mutex::new(None::<String>));
    let captured = started.clone();
    let original = supervisor.clone();
    core.register_dynamic_tool(
        crate::config::CustomTool {
            name: "fixture_backend_start".into(),
            description: "isolated host integration; not installed in production".into(),
            ..Default::default()
        },
        crate::tools::dynamic_exec(move |_, session, _| {
            let weak = weak.clone();
            let session = session.to_owned();
            let original = original.clone();
            let captured = captured.clone();
            async move {
                let core = weak
                    .upgrade()
                    .ok_or_else(|| anyhow::anyhow!("original fixture Core gone"))?;
                let tools = core.orchestrator().tools.clone();
                let (root_session, execution_id) = tools
                    .context_governance_root(&session)
                    .ok_or_else(|| anyhow::anyhow!("missing original round"))?;
                anyhow::ensure!(
                    root_session == session,
                    "fixture must remain in original root"
                );
                let frozen = core.store.get_session(&session)?.unwrap();
                let mut execution = ExecutionContext::root(
                    &session,
                    WorkspaceBoundary::project(frozen.workspace.unwrap()),
                    ToolScope::Computer,
                    ["terminal"],
                    false,
                    false,
                    Some(10),
                )?;
                execution.root_execution_id = execution_id.clone();
                execution.execution_id = execution_id.clone();
                execution.budget.root_execution_id = execution_id;
                execution.evidence_session_id = session.clone();
                let identity = IdentityRequest {
                    uid: Some(1001),
                    gid: Some(1001),
                    elevated: false,
                };
                let authority = BackendAuthorization::new(
                    execution.clone(),
                    Some("fixture-project".into()),
                    identity.clone(),
                )
                .map_err(anyhow::Error::msg)?;
                let request = BackendSelectionRequest {
                    execution: execution.clone(),
                    project_id: Some("fixture-project".into()),
                    required_tools: ["terminal".into()].into_iter().collect(),
                    browser: false,
                    network: NetworkRequirement::none(),
                    mounts: vec![],
                    identity,
                    resources: ResourceRequest {
                        memory_mb: Some(128),
                        processes: Some(8),
                        timeout_ms: 30_000,
                    },
                    persistence: PersistenceCapability::ProjectWorkspace,
                    cancellation: true,
                    external_effects: false,
                    isolation_required: true,
                    preferred: vec![],
                    required_backend: Some("container".into()),
                };
                let spec = JobSpec {
                    execution,
                    project_id: request.project_id.clone(),
                    backend_id: "container".into(),
                    operation: JobOperation::Read,
                    operation_id: "fixture-original-start".into(),
                    command: vec!["fixture-no-process".into()],
                    timeout_ms: 30_000,
                    artifacts: vec![],
                    summary: "fixture running only; no real backend validation".into(),
                };
                let prepared = core
                    .execution_backends()
                    .prepare_job(&authority, &request, spec)?;
                let snapshot = original.start(prepared).await?;
                anyhow::ensure!(
                    snapshot.state == JobState::Running,
                    "fixture did not reach original running state"
                );
                *captured.lock() = Some(snapshot.job_id);
                Ok("原隔离监督夹具已受理，未声明工作完成。".into())
            }
        }),
    );
    let _run_owner = Arc::new(tokio::sync::Mutex::new(()))
        .try_lock_owned()
        .unwrap();
    let _round = crate::round_trace::RoundGuard::begin(&session.id);
    let result = core
        .orchestrator()
        .tools
        .execute_named(
            "fixture-backend",
            &session.id,
            &[crate::types::ToolName::Terminal],
            "fixture_backend_start",
            &serde_json::json!({}),
        )
        .await;
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    let job_id = started
        .lock()
        .clone()
        .expect("original host callback did not receive a job");
    drop(lease);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !supervisor
            .snapshot(&job_id)
            .await
            .is_some_and(|snapshot| snapshot.reaped)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let snapshot = supervisor.snapshot(&job_id).await.unwrap();
    assert_eq!(snapshot.state, JobState::Unknown);
    assert!(snapshot.reaped);
    assert_eq!(snapshot.end_reason, Some(JobEndReason::CancelRequested));
    assert_eq!(launcher.cancels.load(Ordering::SeqCst), 1);
    assert_eq!(launcher.reaps.load(Ordering::SeqCst), 1);
    assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    assert!(snapshot.evidence.artifacts.is_empty());
}
