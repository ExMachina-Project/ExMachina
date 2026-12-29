use anyhow::Result;
use std::path::Path;

/// A short, nonblocking lease shared by cooperating processes for this collection.
/// The process-local root mutex must be held before acquiring it.
pub(super) struct ProcessGuard {
    #[cfg(unix)]
    lock: std::fs::File,
    #[cfg(unix)]
    directory: std::fs::File,
    #[cfg(unix)]
    root: std::path::PathBuf,
}

#[cfg(unix)]
const LOCK_NAME: &str = ".chat-flows.lock";

impl ProcessGuard {
    pub(super) fn acquire(root: &Path) -> Result<Self> {
        #[cfg(not(unix))]
        {
            let _ = root;
            Ok(Self {})
        }
        #[cfg(unix)]
        {
            use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
            let directory = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(root)?;
            let name = std::ffi::CString::new(LOCK_NAME)?;
            // SAFETY: the directory and name remain live. The returned fd has one owner.
            let fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC
                        | libc::O_NONBLOCK,
                    0o600,
                )
            };
            anyhow::ensure!(
                fd >= 0,
                "聊天协调文件不可用，{}",
                std::io::Error::last_os_error()
            );
            use std::os::fd::FromRawFd;
            let lock = unsafe { std::fs::File::from_raw_fd(fd) };
            anyhow::ensure!(
                unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
                "原聊天存储正由其他进程使用，稍后重读版本"
            );
            let guard = Self {
                lock,
                directory,
                root: root.to_owned(),
            };
            guard.check()?;
            guard.directory.sync_all()?;
            Ok(guard)
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let root = std::fs::symlink_metadata(&self.root)?;
            let directory = self.directory.metadata()?;
            let named = std::fs::symlink_metadata(self.root.join(LOCK_NAME))?;
            let lock = self.lock.metadata()?;
            anyhow::ensure!(
                root.is_dir()
                    && root.dev() == directory.dev()
                    && root.ino() == directory.ino()
                    && named.is_file()
                    && lock.is_file()
                    && lock.nlink() == 1
                    && named.dev() == lock.dev()
                    && named.ino() == lock.ino(),
                "聊天数据根或协调文件身份已变化，停止本次访问"
            );
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn process_lock_worker() {
        let Some(root) = std::env::var_os("EXM_CHAT_PROCESS_TEST_ROOT") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let _guard = ProcessGuard::acquire(&root).unwrap();
        std::fs::write(root.join("worker-ready"), b"ready").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !root.join("worker-release").exists() {
            assert!(
                Instant::now() < deadline,
                "parent did not release fixture worker"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn another_process_cannot_access_the_collection_until_lease_release() {
        let directory = tempfile::tempdir().unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "chat_flow::coordination::tests::process_lock_worker",
                "--nocapture",
            ])
            .env_clear()
            .env("EXM_CHAT_PROCESS_TEST_ROOT", directory.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = ChildGuard(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !directory.path().join("worker-ready").exists() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "fixture worker exited before acquiring the lease"
            );
            assert!(
                Instant::now() < deadline,
                "fixture worker did not acquire the lease"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ProcessGuard::acquire(directory.path()).is_err());
        std::fs::write(directory.path().join("worker-release"), b"release").unwrap();
        assert!(child.0.wait().unwrap().success());
        let released = ProcessGuard::acquire(directory.path()).unwrap();
        released.check().unwrap();
    }

    #[test]
    fn linked_coordination_files_are_rejected_without_changing_target() {
        for symbolic in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let target = directory.path().join("synthetic-target");
            let lock = directory.path().join(LOCK_NAME);
            std::fs::write(&target, b"unchanged").unwrap();
            if symbolic {
                std::os::unix::fs::symlink(&target, &lock).unwrap();
            } else {
                std::fs::hard_link(&target, &lock).unwrap();
            }
            assert!(ProcessGuard::acquire(directory.path()).is_err());
            assert_eq!(std::fs::read(target).unwrap(), b"unchanged");
        }
    }

    #[test]
    fn replacing_the_named_lock_invalidates_the_original_lease() {
        let directory = tempfile::tempdir().unwrap();
        let guard = ProcessGuard::acquire(directory.path()).unwrap();
        std::fs::rename(
            directory.path().join(LOCK_NAME),
            directory.path().join("saved-lock"),
        )
        .unwrap();
        std::fs::write(directory.path().join(LOCK_NAME), b"replacement").unwrap();
        assert!(guard.check().is_err());
    }
}
