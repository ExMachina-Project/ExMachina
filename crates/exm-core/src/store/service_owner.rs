//! 三类服务共用的目录独占与描述符相对账本提交，不扩展为通用存储修复器。
use super::{ServiceOwner, Store};
use anyhow::{Context, Result};
use std::sync::Arc;

pub(crate) struct ServiceOwnerLease {
    #[cfg(unix)]
    lock: std::fs::File,
    #[cfg(unix)]
    directory: std::fs::File,
    #[cfg(unix)]
    parent: std::fs::File,
    #[cfg(unix)]
    source_root: std::path::PathBuf,
    #[cfg(unix)]
    canonical_root: std::path::PathBuf,
    #[cfg(unix)]
    service: ServiceOwner,
    #[cfg(unix)]
    ledger: parking_lot::Mutex<Option<std::fs::File>>,
    #[cfg(unix)]
    invalid: std::sync::atomic::AtomicBool,
}

impl ServiceOwner {
    #[cfg(unix)]
    fn ledger_name(self) -> &'static str {
        match self {
            Self::Devices => "active.json",
            Self::ExecutionBackend => "jobs.json",
            Self::MediaDelivery => "state.json",
        }
    }
}

#[cfg(unix)]
fn open_at(parent: &std::fs::File, name: &str, flags: libc::c_int) -> Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let name = std::ffi::CString::new(name)?;
    // SAFETY：父句柄和字符串在调用期间有效；成功描述符只交给一个File。
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn same_file(left: &std::fs::File, right: &std::fs::File) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let left = left.metadata()?;
    let right = right.metadata()?;
    Ok(left.dev() == right.dev() && left.ino() == right.ino())
}

#[cfg(unix)]
fn regular(file: &std::fs::File) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "服务文件不是独立常规文件"
    );
    Ok(())
}

impl ServiceOwnerLease {
    #[cfg(unix)]
    fn checked<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        anyhow::ensure!(
            !self.invalid.load(std::sync::atomic::Ordering::SeqCst),
            "服务目录证据已失效；当前宿主必须保持关闭并释放全部句柄"
        );
        let result = operation();
        if result.is_err() {
            self.invalid
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        result
    }

    #[cfg(unix)]
    fn check_directory(&self) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        anyhow::ensure!(
            !self.invalid.load(std::sync::atomic::Ordering::SeqCst),
            "服务owner已失效；不恢复当前宿主"
        );
        anyhow::ensure!(
            self.source_root.canonicalize()? == self.canonical_root,
            "服务存储根已重定向"
        );
        let named_root = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.canonical_root)?;
        let named_directory = open_at(
            &self.parent,
            self.service.name(),
            libc::O_RDONLY | libc::O_DIRECTORY,
        )?;
        let named_lock = open_at(&self.directory, "owner.lock", libc::O_RDONLY)?;
        regular(&self.lock)?;
        regular(&named_lock)?;
        anyhow::ensure!(
            same_file(&self.parent, &named_root)?
                && same_file(&self.directory, &named_directory)?
                && same_file(&self.lock, &named_lock)?,
            "服务目录或锁inode已变化；不恢复原句柄的写权限"
        );
        Ok(())
    }

    #[cfg(unix)]
    fn check_ledger(&self, expected: &std::fs::File) -> Result<()> {
        anyhow::ensure!(
            !self.invalid.load(std::sync::atomic::Ordering::SeqCst),
            "服务owner已失效；不恢复当前宿主"
        );
        regular(expected)?;
        let named = open_at(&self.directory, self.service.ledger_name(), libc::O_RDONLY)?;
        regular(&named)?;
        anyhow::ensure!(
            same_file(expected, &named)?,
            "服务账本inode已变化；不使用缓存覆盖替换后的证据"
        );
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<()> {
        #[cfg(not(unix))]
        {
            anyhow::bail!("缺少已验证的目录独占写宿主");
        }
        #[cfg(unix)]
        {
            self.checked(|| {
                self.check_directory()?;
                let ledger = self.ledger.lock();
                self.check_ledger(ledger.as_ref().context("服务账本没有原始句柄")?)
            })
        }
    }

    pub(crate) fn read<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<T> {
        #[cfg(not(unix))]
        {
            let _ = (name, max_bytes);
            anyhow::bail!("缺少已验证的目录账本读取后端");
        }
        #[cfg(unix)]
        {
            self.checked(|| {
                use std::io::Read;
                anyhow::ensure!(
                    name == self.service.ledger_name(),
                    "不能通过服务owner读取其他文件"
                );
                self.check_directory()?;
                let ledger = self.ledger.lock();
                let expected = ledger.as_ref().context("服务账本没有原始句柄")?;
                self.check_ledger(expected)?;
                let file = open_at(&self.directory, name, libc::O_RDONLY)?;
                regular(&file)?;
                anyhow::ensure!(same_file(expected, &file)?, "服务账本在读取前被替换");
                anyhow::ensure!(
                    file.metadata()?.len() <= max_bytes as u64,
                    "服务账本超过有界读取上限"
                );
                let mut bytes = Vec::new();
                file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
                anyhow::ensure!(bytes.len() <= max_bytes, "服务账本读取期间超过上限");
                let value = serde_json::from_slice(&bytes)?;
                self.check_directory()?;
                self.check_ledger(expected)?;
                Ok(value)
            })
        }
    }

    pub(crate) fn replace<T: serde::Serialize>(
        &self,
        name: &str,
        value: &T,
        max_bytes: usize,
    ) -> Result<()> {
        #[cfg(not(unix))]
        {
            let _ = (name, value, max_bytes);
            anyhow::bail!("缺少已验证的目录账本提交后端");
        }
        #[cfg(unix)]
        {
            self.checked(|| {
                use std::{io::Write, os::fd::AsRawFd};
                anyhow::ensure!(
                    name == self.service.ledger_name(),
                    "不能通过服务owner替换其他文件"
                );
                self.check_directory()?;
                let mut ledger = self.ledger.lock();
                self.check_ledger(ledger.as_ref().context("服务账本没有原始句柄")?)?;
                let bytes = serde_json::to_vec(value)?;
                anyhow::ensure!(bytes.len() <= max_bytes, "服务账本超过提交上限");
                // 旧文件中途丢失也不得重建；只初始化此次独占mkdir创建的新目录。
                let temporary = format!("{name}.{}.tmp", crate::types::new_id());
                let mut file = open_at(
                    &self.directory,
                    &temporary,
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                )?;
                file.write_all(&bytes)?;
                file.sync_all()?;
                self.check_directory()?;
                self.check_ledger(ledger.as_ref().context("服务账本没有原始句柄")?)?;
                regular(&file)?;
                let named_temporary = open_at(&self.directory, &temporary, libc::O_RDONLY)?;
                anyhow::ensure!(same_file(&file, &named_temporary)?, "服务临时账本已被替换");
                let temporary = std::ffi::CString::new(temporary)?;
                let name = std::ffi::CString::new(name)?;
                let result = unsafe {
                    libc::renameat(
                        self.directory.as_raw_fd(),
                        temporary.as_ptr(),
                        self.directory.as_raw_fd(),
                        name.as_ptr(),
                    )
                };
                if result != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                *ledger = Some(file);
                self.directory.sync_all()?;
                self.parent.sync_all()?;
                self.check_directory()?;
                self.check_ledger(ledger.as_ref().context("服务账本提交后句柄丢失")?)?;
                Ok(())
            })
        }
    }
}

impl Store {
    /// 只登记弱引用；服务和在途lease释放后才解除flock，不由Store延长生命周期。
    pub(crate) fn acquire_service_owner(
        &self,
        service: ServiceOwner,
    ) -> Result<Arc<ServiceOwnerLease>> {
        #[cfg(not(unix))]
        {
            let _ = service;
            anyhow::bail!("缺少已验证的目录独占写宿主");
        }
        #[cfg(unix)]
        {
            use std::{
                io::Write,
                os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
            };
            let mut leases = self.service_owners.lock();
            anyhow::ensure!(
                leases
                    .get(&service)
                    .and_then(std::sync::Weak::upgrade)
                    .is_none(),
                "当前Store已有服务写宿主"
            );
            let canonical_root = self.db.root().canonicalize()?;
            let parent = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&canonical_root)?;
            let name = std::ffi::CString::new(service.name())?;
            let made = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
            if made != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(error.into());
                }
            }
            parent.sync_all()?;
            let directory = open_at(&parent, service.name(), libc::O_RDONLY | libc::O_DIRECTORY)?;
            let create = if made == 0 {
                libc::O_CREAT | libc::O_EXCL
            } else {
                0
            };
            let lock = open_at(&directory, "owner.lock", libc::O_RDWR | create)?;
            regular(&lock)?;
            anyhow::ensure!(
                unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
                "服务目录已有写宿主；先停止原进程并释放全部句柄"
            );
            let lease = Arc::new(ServiceOwnerLease {
                lock,
                directory,
                parent,
                service,
                source_root: self.db.root().to_owned(),
                canonical_root,
                ledger: parking_lot::Mutex::new(None),
                invalid: std::sync::atomic::AtomicBool::new(false),
            });
            lease.check_directory()?;
            if made == 0 {
                let (name, bytes) = match service {
                    ServiceOwner::ExecutionBackend => (
                        "jobs.json",
                        serde_json::to_vec(&crate::exec_backend::ledger::PersistedJobs::empty())?,
                    ),
                    ServiceOwner::MediaDelivery => (
                        "state.json",
                        serde_json::to_vec(&crate::media_delivery::PersistedMedia::empty())?,
                    ),
                    ServiceOwner::Devices => (
                        "active.json",
                        serde_json::to_vec(&std::collections::BTreeSet::<String>::new())?,
                    ),
                };
                let mut seed = open_at(
                    &lease.directory,
                    name,
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                )?;
                seed.write_all(&bytes)?;
                seed.sync_all()?;
            }
            let ledger = open_at(&lease.directory, service.ledger_name(), libc::O_RDONLY)?;
            regular(&ledger)?;
            *lease.ledger.lock() = Some(ledger);
            lease.directory.sync_all()?;
            lease.check()?;
            leases.insert(service, Arc::downgrade(&lease));
            Ok(lease)
        }
    }

    pub(super) fn service_owner(&self, service: ServiceOwner) -> Result<Arc<ServiceOwnerLease>> {
        let owner = self
            .service_owners
            .lock()
            .get(&service)
            .and_then(std::sync::Weak::upgrade)
            .context("服务账本写入缺少仍存活的独占目录宿主")?;
        owner.check()?;
        Ok(owner)
    }

    pub(super) fn read_service_ledger<T: serde::de::DeserializeOwned>(
        &self,
        service: ServiceOwner,
        name: &str,
        max_bytes: usize,
    ) -> Result<T> {
        // 缺owner时不能按路径回读另一宿主/替换目录，再把结果当作自己的缓存事实。
        self.service_owner(service)?.read(name, max_bytes)
    }

    pub(super) fn replace_service_ledger<T: serde::Serialize>(
        &self,
        service: ServiceOwner,
        name: &str,
        value: &T,
        max_bytes: usize,
    ) -> Result<()> {
        self.service_owner(service)?.replace(name, value, max_bytes)
    }
}
