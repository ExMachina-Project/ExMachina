//! 当前写宿主独立验证后的短期后端登记；不读取wire Ready，也不恢复旧进程票据。
use super::*;
use crate::{config::ExmConfig, Core};
use parking_lot::Mutex;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Weak,
    },
};

const MAX_REGISTRATIONS: usize = 32;
const MAX_REGISTRATION_GENERATIONS: u64 = 1024;
const MAX_VERIFICATION_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// 只由当前Core构造，不能反序列化或从远端能力声明恢复。
/// 独立owner必须核验自己保留的当前宿主证据，不把claim本身或evidence_ref当作通过证据。
pub struct HostBackendClaim {
    descriptor: ExecutionBackendDescriptor,
    launcher: Arc<dyn BackendLauncher>,
    store_root: PathBuf,
    host_nonce: String,
    registration_nonce: String,
    evidence_ref: String,
    issued_at_ms: u64,
    expires_at_ms: u64,
}

impl HostBackendClaim {
    pub fn descriptor(&self) -> &ExecutionBackendDescriptor {
        &self.descriptor
    }
    /// 独立owner须核对自己实际验证并持有的原适配器，不仅匹配一个可复制的ID/descriptor。
    pub fn launcher(&self) -> &Arc<dyn BackendLauncher> {
        &self.launcher
    }
    pub fn store_root(&self) -> &Path {
        &self.store_root
    }
    pub fn host_nonce(&self) -> &str {
        &self.host_nonce
    }
    pub fn registration_nonce(&self) -> &str {
        &self.registration_nonce
    }
    pub fn evidence_ref(&self) -> &str {
        &self.evidence_ref
    }
    pub fn issued_at_ms(&self) -> u64 {
        self.issued_at_ms
    }
    pub fn expires_at_ms(&self) -> u64 {
        self.expires_at_ms
    }
}

/// 可信装配边界，不向模型/HTTP注册。查询只核对既有证据，不能触发探测、网络或容器启动。
/// 没有默认实现；宿主核验来源、费用、工具授权及任务准入仍各自独立。
pub trait HostBackendVerifier: Send + Sync {
    fn verify(&self, claim: &HostBackendClaim) -> Result<(), String>;
}

pub(crate) struct HostBackendRegistrations {
    host_nonce: String,
    state: Mutex<RegistrationState>,
}

#[derive(Default)]
struct RegistrationState {
    generation: u64,
    entries: BTreeMap<String, Arc<BackendHostBinding>>,
}

impl HostBackendRegistrations {
    pub(crate) fn new() -> Self {
        Self {
            host_nonce: new_id(),
            state: Mutex::new(RegistrationState::default()),
        }
    }

    /// 配置发布开始即退休，不等待新配置Arc成功安装；保存/重建未知也不能沿用旧验证。
    pub(crate) fn retire(&self) {
        let state = self.state.lock();
        for binding in state.entries.values() {
            binding.retire();
        }
    }
}

impl Drop for HostBackendRegistrations {
    fn drop(&mut self) {
        for binding in self.state.get_mut().entries.values() {
            binding.retire();
        }
    }
}

pub(super) struct BackendHostBinding {
    claim: HostBackendClaim,
    config: Arc<ExmConfig>,
    tools: Weak<crate::tools::ToolGateway>,
    launcher: Arc<dyn BackendLauncher>,
    verifier: Arc<dyn HostBackendVerifier>,
    core: Weak<Core>,
    active: AtomicBool,
    revoked: tokio::sync::watch::Sender<bool>,
    expires: tokio::time::Instant,
    #[cfg(unix)]
    root: std::fs::File,
}

impl std::fmt::Debug for BackendHostBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BackendHostBinding")
            .field("backend", &self.claim.descriptor.id)
            .field("active", &self.active.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl BackendHostBinding {
    pub(super) fn descriptor(&self) -> &ExecutionBackendDescriptor {
        &self.claim.descriptor
    }
    pub(super) fn nonce(&self) -> &str {
        &self.claim.registration_nonce
    }
    pub(super) fn matches_launcher(&self, launcher: &Arc<dyn BackendLauncher>) -> bool {
        Arc::ptr_eq(&self.launcher, launcher)
    }

    fn retire(&self) {
        self.active.store(false, Ordering::Release);
        self.revoked.send_replace(true);
    }

    pub(super) fn check_original(&self) -> Result<(), String> {
        match self.core.upgrade() {
            Some(core) => self.check(&core),
            None => {
                self.retire();
                Err("backend_registration_unverified: 原宿主已退出".into())
            }
        }
    }

    pub(super) async fn wait_revoked(&self) {
        let mut revoked = self.revoked.subscribe();
        tokio::select! {
            _ = revoked.wait_for(|revoked| *revoked) => {},
            _ = tokio::time::sleep_until(self.expires) => { self.retire(); },
        }
    }

    fn context_current(&self, core: &Core, at_ms: u64, at: tokio::time::Instant) -> bool {
        if !self.active.load(Ordering::Acquire)
            || at >= self.expires
            || at_ms < self.claim.issued_at_ms
            || at_ms >= self.claim.expires_at_ms
            || !Arc::ptr_eq(&core.config(), &self.config)
            || core.execution_backend_registrations.host_nonce != self.claim.host_nonce
            || self
                .tools
                .upgrade()
                .is_none_or(|tools| !Arc::ptr_eq(&core.orchestrator().tools, &tools))
        {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let expected = self.root.metadata();
            let current = std::fs::symlink_metadata(&self.claim.store_root);
            if !matches!((expected, current), (Ok(expected), Ok(current)) if current.is_dir() && !current.file_type().is_symlink()
                && expected.dev() == current.dev() && expected.ino() == current.ino())
            {
                return false;
            }
            std::fs::canonicalize(core.store.root()).is_ok_and(|root| root == self.claim.store_root)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    pub(super) fn check(&self, core: &Core) -> Result<(), String> {
        let result = (|| {
            if !self.context_current(core, now_ms(), tokio::time::Instant::now()) {
                return Err(
                    "backend_registration_unverified: 原宿主、配置/工具代际、目录或验证期限已失效"
                        .into(),
                );
            }
            self.verifier.verify(&self.claim).map_err(|_| {
                "backend_registration_unverified: 独立宿主验证证据已不可核验".to_string()
            })?;
            // 验证回调也可能等待；不能拿回调前的时间/配置快照发布准入。
            if !self.context_current(core, now_ms(), tokio::time::Instant::now()) {
                return Err("backend_registration_unverified: 核验期间原宿主或验证期限变化".into());
            }
            Ok(())
        })();
        if result.is_err() {
            self.retire();
        }
        result
    }
}

/// 必须由装配owner持有至完整服务生命周期结束。Drop只撤销新执行/交付权，不能伪称远端已停止。
/// 不可Clone/Serde，不提供恢复旧票据或在线解除失效的接口。
pub struct HostBackendRegistrationLease {
    binding: Arc<BackendHostBinding>,
}

impl HostBackendRegistrationLease {
    pub fn backend_id(&self) -> &str {
        &self.binding.claim.descriptor.id
    }
    pub fn registration_nonce(&self) -> &str {
        self.binding.nonce()
    }
}

impl Drop for HostBackendRegistrationLease {
    fn drop(&mut self) {
        self.binding.retire();
    }
}

impl Core {
    /// 只供显式可信宿主装配。Ready JSON、docker --version、管理登录均不能代替verifier。
    pub fn register_execution_backend(
        self: &Arc<Self>,
        descriptor: ExecutionBackendDescriptor,
        launcher: Arc<dyn BackendLauncher>,
        verifier: Arc<dyn HostBackendVerifier>,
        evidence_ref: &str,
        valid_for: Duration,
    ) -> Result<HostBackendRegistrationLease, String> {
        let _configuration = self
            .config_apply_lock
            .try_lock()
            .map_err(|_| "宿主配置变更在途，不能登记旧验证后端")?;
        if !cfg!(unix) {
            return Err("当前平台没有已接宿主后端登记目录身份核验".into());
        }
        if valid_for.is_zero()
            || valid_for > MAX_VERIFICATION_LIFETIME
            || !descriptor.ready()
            || descriptor.id != launcher.backend_id()
            || evidence_ref.is_empty()
            || evidence_ref.len() > 256
            || !evidence_ref.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.')
            })
        {
            return Err("宿主后端登记参数、真实适配器或短期验证引用无效".into());
        }
        let encoded = serde_json::to_vec(&descriptor).map_err(|_| "后端声明无法编码")?;
        if encoded.len() > 64 * 1024 {
            return Err("后端完整能力声明超过64KiB".into());
        }
        let mut validation = ExecutionBackendRegistry::new();
        validation.register(descriptor.clone())?;
        for (id, kind) in [
            ("local-managed", BackendKind::LocalManaged),
            ("bubblewrap", BackendKind::Bubblewrap),
            ("container", BackendKind::Container),
            ("remote", BackendKind::Remote),
        ] {
            if descriptor.id == id && descriptor.kind != kind {
                return Err("内置后端ID不能用于另一类运行适配器".into());
            }
        }
        let root = std::fs::canonicalize(self.store.root()).map_err(|_| "原宿主数据根不可核验")?;
        let issued_at_ms = now_ms();
        let expires_at_ms = issued_at_ms
            .checked_add(u64::try_from(valid_for.as_millis()).map_err(|_| "验证期限溢出")?)
            .ok_or("验证期限溢出")?;
        let binding = Arc::new(BackendHostBinding {
            claim: HostBackendClaim {
                descriptor,
                launcher: launcher.clone(),
                store_root: root.clone(),
                host_nonce: self.execution_backend_registrations.host_nonce.clone(),
                registration_nonce: new_id(),
                evidence_ref: evidence_ref.into(),
                issued_at_ms,
                expires_at_ms,
            },
            config: self.config(),
            tools: Arc::downgrade(&self.orchestrator().tools),
            launcher,
            verifier,
            core: Arc::downgrade(self),
            active: AtomicBool::new(true),
            revoked: tokio::sync::watch::channel(false).0,
            expires: tokio::time::Instant::now() + valid_for,
            #[cfg(unix)]
            root: {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(root)
                    .map_err(|_| "原宿主目录身份不可持有")?
            },
        });
        binding.check(self)?;
        // 不在外部owner核验后无限等待协调锁，再把等待前的证据发布成当前准入。
        let mut state = self
            .execution_backend_registrations
            .state
            .try_lock()
            .ok_or("宿主后端登记协调在途；未发布本次登记，请显式重新核验")?;
        let id = binding.claim.descriptor.id.clone();
        if state
            .entries
            .get(&id)
            .is_some_and(|previous| previous.active.load(Ordering::Acquire))
        {
            return Err("后端已有活动宿主登记，须先显式释放原lease；不覆盖或移交原作业".into());
        }
        if state.generation >= MAX_REGISTRATION_GENERATIONS
            || (!state.entries.contains_key(&id) && state.entries.len() >= MAX_REGISTRATIONS)
        {
            return Err("宿主后端登记已满；不删除旧失效证明腾空间".into());
        }
        if !binding.context_current(self, now_ms(), tokio::time::Instant::now()) {
            binding.retire();
            return Err("登记等待期间原宿主或验证期限变化".into());
        }
        state.generation += 1;
        state.entries.insert(id, binding.clone());
        Ok(HostBackendRegistrationLease { binding })
    }

    pub(super) fn registered_backend_bindings(&self) -> Vec<Arc<BackendHostBinding>> {
        self.execution_backend_registrations
            .state
            .lock()
            .entries
            .values()
            .cloned()
            .collect()
    }
}

#[cfg(all(test, unix))]
#[path = "host_registration_tests.rs"]
mod tests;
