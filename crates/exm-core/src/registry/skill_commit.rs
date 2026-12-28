//! 技能原版本库的耐久提交边界；不另建账本、不提供自动修复或重放。
use anyhow::{Context, Result};
use parking_lot::{Mutex, MutexGuard};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};

#[derive(Debug, thiserror::Error)]
#[error(
    "skill_commit_unconfirmed：技能版本提交待核验；可能已发生部分写入，禁止自动重试或借新句柄续写"
)]
pub struct SkillCommitUnconfirmed;

pub(super) struct SkillCoordination {
    root: PathBuf,
    lock: Mutex<()>,
    closed: AtomicBool,
    #[cfg(test)]
    fail_at: Mutex<Option<SkillCommitBarrier>>,
}

pub(super) fn coordination(root: &Path) -> Result<Arc<SkillCoordination>> {
    type Roots = std::collections::HashMap<PathBuf, Arc<SkillCoordination>>;
    static ROOTS: OnceLock<Mutex<Roots>> = OnceLock::new();
    let root = root.canonicalize()?;
    Ok(ROOTS
        .get_or_init(Default::default)
        .lock()
        .entry(root.clone())
        .or_insert_with(|| {
            Arc::new(SkillCoordination {
                root,
                lock: Mutex::new(()),
                closed: AtomicBool::new(false),
                #[cfg(test)]
                fail_at: Mutex::new(None),
            })
        })
        .clone())
}

struct CommitGuard<'a> {
    owner: &'a SkillCoordination,
    confirmed: bool,
}
impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        if !self.confirmed {
            self.owner.closed.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SkillCommitBarrier {
    AfterArchive,
    AfterPublish,
    AfterLegacyBaseline,
    AfterDirectoryMove,
    AfterLiveRemoval,
    AfterMarker,
}

/// 只回收本次新建且仍为空的技能槽，不删除正文、历史或其他人的文件。
/// 提交未知时原样保留目录证据；成功发布后显式解除清理。
pub(super) struct EmptySlotGuard<'a> {
    path: PathBuf,
    owner: &'a SkillCoordination,
    armed: bool,
}
impl<'a> EmptySlotGuard<'a> {
    pub(super) fn new(path: PathBuf, owner: &'a SkillCoordination) -> Result<Self> {
        let armed = match std::fs::symlink_metadata(&path) {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, owner, armed })
    }
    pub(super) fn keep(&mut self) {
        self.armed = false;
    }
}
impl Drop for EmptySlotGuard<'_> {
    fn drop(&mut self) {
        if self.armed && self.owner.ensure_available().is_ok() {
            let _ = std::fs::remove_dir(self.path.join(".history"));
            let _ = std::fs::remove_dir(&self.path);
        }
    }
}

impl SkillCoordination {
    pub(super) fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock()
    }

    pub(super) fn ensure_available(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(SkillCommitUnconfirmed.into());
        }
        Ok(())
    }

    /// 调用方已持根锁，且全部格式/版本/范围/授权预检完成。失败保留真实文件，关闩不重放。
    pub(super) fn commit<T>(&self, write: impl FnOnce() -> Result<T>) -> Result<T> {
        self.ensure_available()?;
        let mut guard = CommitGuard {
            owner: self,
            confirmed: false,
        };
        let value = write().map_err(|error| error.context(SkillCommitUnconfirmed))?;
        guard.confirmed = true;
        Ok(value)
    }

    /// 旧版归档不可覆盖；已存在时完整核对后同步，创建/写入/同步失败均保留原证据。
    pub(super) fn archive(&self, path: &Path, content: &str) -> Result<()> {
        use std::io::Write;
        anyhow::ensure!(
            content.len() <= super::skills::MAX_SKILL_FILE_BYTES,
            "技能归档超过完整读取上限；不先写入不可读历史"
        );
        super::skills::check_skill_file_target(path)?;
        match std::fs::symlink_metadata(path) {
            Ok(_) => anyhow::ensure!(
                super::skills::read_skill_file(path)? == content,
                "技能归档已存在但内容不符；保留原证据"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        self.commit(|| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            match options.open(path) {
                Ok(mut file) => {
                    file.write_all(content.as_bytes())?;
                    file.sync_all()?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    anyhow::ensure!(
                        super::skills::read_skill_file(path)? == content,
                        "技能归档在提交期间发生变化"
                    );
                    std::fs::File::open(path)?.sync_all()?;
                }
                Err(error) => return Err(error.into()),
            }
            self.sync_directory(path.parent().context("技能归档缺少目录")?)?;
            #[cfg(test)]
            self.barrier(SkillCommitBarrier::AfterArchive)?;
            Ok(())
        })
    }

    /// 旧 JSON 首次显式写入/删除前，将其确切当前定义作为同版本标准基线发布。
    /// 整槽暂存后 rename，避免先建空标准槽遮住仍然有效的旧 JSON；读取绝不调用此迁移。
    pub(super) fn publish_legacy_baseline(
        &self,
        directory: &Path,
        current: &crate::types::SkillDef,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        use std::io::Write;
        self.ensure_available()?;
        let target = directory.join(&current.id);
        super::skills::check_skill_file_target(&target)?;
        anyhow::ensure!(
            matches!(std::fs::symlink_metadata(&target),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound),
            "旧技能标准槽已存在；拒绝覆盖或回退"
        );
        let content = super::skills::legacy_skill_baseline(current)?;
        let temporary = directory.join(format!(".skill-slot-{}", crate::types::new_id()));
        std::fs::create_dir(&temporary)?;
        let result = (|| -> Result<()> {
            std::fs::create_dir(temporary.join(".history"))?;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let mut file = options.open(temporary.join("SKILL.md"))?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            drop(file);
            self.sync_directory(&temporary.join(".history"))?;
            check()?;
            super::skills::check_skill_file_target(&target)?;
            self.commit(|| {
                anyhow::ensure!(
                    matches!(std::fs::symlink_metadata(&target),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound),
                    "旧技能标准槽在迁移期间出现"
                );
                std::fs::rename(&temporary, &target)?;
                #[cfg(test)]
                self.barrier(SkillCommitBarrier::AfterLegacyBaseline)?;
                self.sync_directory(directory)
            })
        })();
        if result.is_err() && self.ensure_available().is_ok() {
            let _ = std::fs::remove_file(temporary.join("SKILL.md"));
            let _ = std::fs::remove_dir(temporary.join(".history"));
            let _ = std::fs::remove_dir(&temporary);
        }
        result
    }

    /// 暂存完整正文并同步后再核权。复核明确拒绝尚未发布，不关闭原技能准入；
    /// rename 开始后，正文发布与旧标记/旧JSON清理同属未知失败边界。
    pub(super) fn publish(
        &self,
        path: &Path,
        content: &str,
        check: &dyn Fn() -> Result<()>,
        finish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        use std::io::Write;
        self.ensure_available()?;
        super::skills::check_skill_file_target(path)?;
        let temporary = path.with_file_name(format!(".skill-{}.tmp", crate::types::new_id()));
        let result = (|| -> Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            drop(file);
            check()?;
            super::skills::check_skill_file_target(path)?;
            self.commit(|| {
                std::fs::rename(&temporary, path)?;
                #[cfg(test)]
                self.barrier(SkillCommitBarrier::AfterPublish)?;
                self.sync_directory(path.parent().context("技能正文缺少目录")?)?;
                finish()
            })
        })();
        if result.is_err() && self.ensure_available().is_ok() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }

    /// 同步技能目录、历史目录和新建的各层祖先，不只同步 SKILL.md 的末层目录。
    pub(super) fn sync_directory(&self, directory: &Path) -> Result<()> {
        let directory = directory.canonicalize()?;
        anyhow::ensure!(directory.starts_with(&self.root), "技能目录不在登记根内");
        let mut current = directory.as_path();
        loop {
            std::fs::File::open(current)?.sync_all()?;
            if current == self.root {
                return Ok(());
            }
            current = current.parent().context("技能目录缺少登记根")?;
        }
    }

    #[cfg(test)]
    pub(super) fn fail_at(&self, barrier: SkillCommitBarrier) {
        *self.fail_at.lock() = Some(barrier);
    }

    #[cfg(test)]
    pub(super) fn barrier(&self, barrier: SkillCommitBarrier) -> Result<()> {
        let mut fail_at = self.fail_at.lock();
        if *fail_at == Some(barrier) {
            *fail_at = None;
            anyhow::bail!("隔离技能提交故障");
        }
        Ok(())
    }
}

#[cfg(test)]
impl super::LocalRegistry {
    pub(crate) fn fail_next_skill_commit_after_publish(&self) -> Result<()> {
        coordination(self.dir.parent().unwrap_or(&self.dir))?
            .fail_at(SkillCommitBarrier::AfterPublish);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
