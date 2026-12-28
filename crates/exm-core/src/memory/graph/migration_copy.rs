//! 只接收本地宿主显式登记的隔离副本。HTTP只持有不透明ID，不接受文件路径。
use super::*;
use crate::memory::MemoryStore;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub struct GraphMigrationCopy {
    id: String,
    root: PathBuf,
    active: PathBuf,
    identity: (u64, u64),
    active_identity: (u64, u64),
    memory: MemoryStore,
    operation: parking_lot::Mutex<()>,
    _lease: std::fs::File,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphMigrationCopyStatus {
    pub copy_id: String,
    pub revision: u64,
    pub preflight: GraphMigrationPreflight,
    pub checkpoint: Option<GraphMigrationCopyProgress>,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphMigrationCopyProgress {
    pub id: String,
    pub fingerprint: String,
    pub state: GraphMigrationState,
    pub accepted_sources: usize,
    pub total_sources: usize,
    pub accepted_links: usize,
    pub total_links: usize,
    pub last_source_id: Option<String>,
}
#[derive(Debug, thiserror::Error)]
#[error("迁移状态已提交但回读未确认；显式重读，不重放该批")]
pub struct GraphMigrationCopyReadbackUnconfirmed;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GraphMigrationCopyCommand {
    Accept {
        expected_revision: u64,
        fingerprint: String,
        batch_size: usize,
        resume: bool,
    },
    Pause {
        expected_revision: u64,
    },
    Reopen,
}
impl GraphMigrationCopyCommand {
    pub fn action_key(&self) -> &'static str {
        match self {
            Self::Accept { .. } => "accept",
            Self::Pause { .. } => "pause",
            Self::Reopen => "reopen",
        }
    }
}

impl GraphMigrationCopy {
    /// 此参数就是本地宿主的副本声明，不从管理登录或配置开启推导。不会替操作员
    /// 复制生产库；原数据目录、父子目录及链接集合均拒绝，持有独占副本进程lease。
    #[cfg(unix)]
    pub fn open(active: &Path, copy: &Path) -> Result<Self> {
        let active = active.canonicalize()?;
        let root = copy
            .canonicalize()
            .context("隔离副本须事先准备，登记不会复制生产数据")?;
        ensure!(
            !root.starts_with(&active) && !active.starts_with(&root),
            "迁移副本不能是当前数据根或其父子目录"
        );
        let identity = directory_identity(&root)?;
        let active_identity = directory_identity(&active)?;
        ensure!(
            identity != active_identity,
            "隔离副本和当前数据根不能是同一目录"
        );
        check_collections(&root, &active)?;
        ensure!(root.join("memory").is_dir(), "副本缺少旧memory集合");
        let lease = {
            use std::os::{
                fd::AsRawFd,
                unix::fs::{MetadataExt, OpenOptionsExt},
            };
            let lease = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(root.join(".memory-graph-migration.lock"))?;
            ensure!(
                lease.metadata()?.is_file() && lease.metadata()?.nlink() == 1,
                "副本锁须为独立常规文件"
            );
            let result = unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("隔离副本已由另一个迁移进程持有，不并行写入");
            }
            lease
        };
        let memory = MemoryStore::open(&root)?;
        Ok(Self {
            id: format!("copy-{}", uuid::Uuid::new_v4()),
            root,
            active,
            identity,
            active_identity,
            memory,
            operation: parking_lot::Mutex::new(()),
            _lease: lease,
        })
    }
    #[cfg(not(unix))]
    pub fn open(_active: &Path, _copy: &Path) -> Result<Self> {
        anyhow::bail!("当前平台没有隔离副本独占lease后端");
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    fn check_identity(&self) -> Result<()> {
        ensure!(
            self.root.canonicalize()? == self.root
                && self.active.canonicalize()? == self.active
                && directory_identity(&self.root)? == self.identity
                && directory_identity(&self.active)? == self.active_identity,
            "副本或当前实例目录身份已变化，停止准入，不热切换目录"
        );
        check_collections(&self.root, &self.active)
    }
    fn status_locked(
        &self,
        authority: &dyn GraphManagementAuthority,
    ) -> Result<GraphMigrationCopyStatus> {
        self.check_identity()?;
        let (revision, checkpoint) = {
            let graph = MemoryGraphStore::open_for_operation(&self.root)?;
            let state = graph.inner.state.lock();
            MemoryGraphStore::ensure_readable(&state)?;
            if let Some(checkpoint) = &state.snapshot.migration {
                for domain in &checkpoint.scope_domains {
                    if !authority.can_read_domain(domain)? {
                        return Err(GraphAccessDenied.into());
                    }
                }
            }
            (state.snapshot.revision, state.snapshot.migration.clone())
        };
        let preflight = self.memory.graph_migration_preflight(authority)?;
        let checkpoint = checkpoint.map(|value| GraphMigrationCopyProgress {
            id: value.id,
            fingerprint: value.fingerprint,
            state: value.state,
            accepted_sources: value.accepted_sources,
            total_sources: value.total_sources,
            accepted_links: value.accepted_links,
            total_links: value.total_links,
            last_source_id: value.last_source_id,
        });
        Ok(GraphMigrationCopyStatus {
            copy_id: self.id.clone(),
            revision,
            preflight,
            checkpoint,
        })
    }
    pub fn preflight(
        &self,
        authority: &dyn GraphManagementAuthority,
    ) -> Result<GraphMigrationCopyStatus> {
        let _guard = self.operation.lock();
        self.status_locked(authority)
    }
    /// 一次请求只执行一批；不自动循环、不重放，不触发任何提取模型。
    pub fn apply(
        &self,
        authority: &dyn GraphManagementAuthority,
        command: GraphMigrationCopyCommand,
        now_ms: u64,
    ) -> Result<GraphMigrationCopyStatus> {
        let _guard = self.operation.lock();
        self.check_identity()?;
        let mut migration_committed = false;
        match command {
            GraphMigrationCopyCommand::Accept {
                expected_revision,
                fingerprint,
                batch_size,
                resume,
            } => {
                self.memory.graph_accept_legacy_batch(
                    authority,
                    expected_revision,
                    &fingerprint,
                    batch_size,
                    resume,
                    now_ms,
                )?;
                migration_committed = true;
            }
            GraphMigrationCopyCommand::Pause { expected_revision } => {
                self.memory
                    .graph_pause_legacy_migration(authority, expected_revision, now_ms)?;
                migration_committed = true;
            }
            GraphMigrationCopyCommand::Reopen => {
                // 所有普通句柄均已释放后才可显式重开；不修复未知格式或重放日志。
                MemoryGraphStore::open(&self.root)?.management_availability()?;
            }
        }
        let result = self.status_locked(authority);
        if migration_committed {
            result.context(GraphMigrationCopyReadbackUnconfirmed)
        } else {
            result
        }
    }
}

#[cfg(unix)]
fn directory_identity(path: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "隔离目录不能是软链接"
    );
    Ok((metadata.dev(), metadata.ino()))
}
#[cfg(not(unix))]
fn directory_identity(_: &Path) -> Result<(u64, u64)> {
    anyhow::bail!("当前平台没有隔离目录身份后端")
}

fn check_collections(root: &Path, active: &Path) -> Result<()> {
    let collections = [
        "memory",
        super::super::ENTRIES,
        super::super::TOMBSTONES,
        super::super::HISTORY,
        super::super::LINKS,
        "memory_graph",
        "memory_graph/transactions",
        "memory_graph/revisions",
    ];
    let mut active_directories = std::collections::BTreeSet::new();
    for collection in collections {
        if active.join(collection).is_dir() {
            active_directories.insert(directory_identity(&active.join(collection))?);
        }
    }
    for collection in collections {
        match std::fs::symlink_metadata(root.join(collection)) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir() && !metadata.file_type().is_symlink(),
                    "隔离副本集合不能是链接或非常规目录"
                );
                ensure!(
                    !active_directories.contains(&directory_identity(&root.join(collection))?),
                    "隔离集合不能复用当前实例的目录身份，包括绑定挂载"
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
