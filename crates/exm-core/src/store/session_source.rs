//! 宿主Session来源代际，仅适用于默认FsDb；不是执行、材料或历史访问授权。
//!
//! 所有sessions写入口（包括元数据）须由父模块接到本模块。读面不迁移旧Session。
//! 源变化：pending marker耐久退休旧头 -> 新registry耐久 -> Session耐久 -> ready marker。
//! 这不是跨文件事务或跨进程排他；任何中途失败均保留pending及同根进程内关闩。
//! 同进程观测到的证据丢失/回退不可通过Drop、新Store或路径别名清闩。不能防御
//! 进程重启前恶意整体回滚/替换整个数据根；根UUID不是外部防回滚信任锚。
//! 固定目录描述符用于检查身份；提交仍沿用FsDb路径式checked rename，不冒称openat事务。

use super::Store;
use crate::{fsdb::FsDb, types::Session};
use anyhow::{bail, ensure, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, Metadata},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

const COLLECTION: &str = "session_source";
const REGISTRY: &str = "registry";
const MARKER: &str = "marker";
const VERSION: u16 = 1;
const MAX_SESSIONS: usize = 8192;
const MAX_REGISTRY_BYTES: usize = 8 * 1024 * 1024;
const MAX_MARKER_BYTES: usize = 1024;
const MAX_SESSION_BYTES: usize = 2 * 1024 * 1024;
const MAX_ROOTS: usize = 256;
const MAX_ROOT_ALIASES: usize = 1024;
const MAX_ROOT_PATH_BYTES: usize = 4096;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceRecord {
    binding: String,
    nonce: String,
    revision: u64,
    /// 归档/取消归档只撤销当时的准入，不退休历史。私域变化后即使字段复原也换新的历史身份。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_nonce: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Registry {
    version: u16,
    root: String,
    revision: u64,
    /// 只保留各Session当前代际头；不删除旧Session条目以腾出空间或重用身份。
    sessions: BTreeMap<String, SourceRecord>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Marker {
    version: u16,
    root: String,
    revision: u64,
    registry: String,
    pending: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Inode(u64, u64);

fn inode(metadata: &Metadata) -> Result<Inode> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Inode(metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        bail!("session_source_unsupported: 当前平台未接线耐久来源代际")
    }
}

/// 有界强引用保留目录身份，避免同路径被替换后换一个协调器继续签发。
struct Directory {
    file: File,
    identity: Inode,
}

impl Directory {
    fn open(path: &Path) -> Result<Self> {
        let metadata = std::fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "session_source_path: 来源目录不是固定普通目录"
        );
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let file = options.open(path)?;
        let identity = inode(&metadata)?;
        ensure!(
            inode(&file.metadata()?)? == identity,
            "session_source_path: 打开期间目录身份变化"
        );
        Ok(Self { file, identity })
    }

    fn verify(&self, path: &Path) -> Result<()> {
        let metadata = std::fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && inode(&metadata)? == self.identity
                && inode(&self.file.metadata()?)? == self.identity,
            "session_source_path: 原来源目录丢失、改向或已被替换"
        );
        Ok(())
    }
}

struct Coordination {
    root: PathBuf,
    directory: Directory,
    source_directory: Option<Directory>,
    session_directory: Option<Directory>,
    observed: Option<String>,
    closed: bool,
}

impl Coordination {
    fn verify(&self, db: &FsDb) -> Result<()> {
        ensure!(
            !self.closed,
            "session_source_closed: 来源代际待核验，不补签或重放"
        );
        self.directory.verify(&self.root)?;
        let current = db.root().canonicalize()?;
        ensure!(
            inode(&std::fs::metadata(&current)?)? == self.directory.identity,
            "session_source_path: Store路径不再指向原数据根"
        );
        if let Some(directory) = &self.source_directory {
            directory.verify(&current.join(COLLECTION))?;
        }
        if let Some(directory) = &self.session_directory {
            directory.verify(&current.join("sessions"))?;
        }
        Ok(())
    }

    fn pin_existing(&mut self, db: &FsDb) -> Result<()> {
        self.verify(db)?;
        for (name, pinned) in [
            (COLLECTION, &mut self.source_directory),
            ("sessions", &mut self.session_directory),
        ] {
            if pinned.is_none() {
                let path = self.root.join(name);
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => *pinned = Some(Directory::open(&path)?),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        self.verify(db)
    }

    #[cfg(unix)]
    fn prepare_directories(&mut self, db: &FsDb) -> Result<()> {
        self.pin_existing(db)?;
        for (name, pinned) in [
            (COLLECTION, &mut self.source_directory),
            ("sessions", &mut self.session_directory),
        ] {
            if pinned.is_none() {
                let path = self.root.join(name);
                std::fs::create_dir(&path)?;
                *pinned = Some(Directory::open(&path)?);
            }
        }
        self.verify(db)
    }
}

#[derive(Default)]
struct Roots {
    paths: BTreeMap<PathBuf, Arc<Mutex<Coordination>>>,
    identities: BTreeMap<Inode, Arc<Mutex<Coordination>>>,
}

fn coordination(db: &FsDb) -> Result<Arc<Mutex<Coordination>>> {
    // 强引用不能在最后一个Store Drop时回收；总根数和别名数满额即拒绝，不淘汰关闩。
    static ROOTS: OnceLock<Mutex<Roots>> = OnceLock::new();
    let raw = if db.root().is_absolute() {
        db.root().to_path_buf()
    } else {
        std::env::current_dir()?.join(db.root())
    };
    ensure!(
        raw.as_os_str().len() <= MAX_ROOT_PATH_BYTES,
        "session_source_limit: 数据根路径过长"
    );
    let mut roots = ROOTS.get_or_init(Default::default).lock();
    let known = roots.paths.get(&raw).cloned();
    let resolved = (|| -> Result<(PathBuf, Directory)> {
        let root = raw.canonicalize()?;
        ensure!(
            root.as_os_str().len() <= MAX_ROOT_PATH_BYTES,
            "来源根规范路径过长"
        );
        let directory = Directory::open(&root)?;
        directory.verify(&root)?;
        Ok((root, directory))
    })();
    let (root, directory) = match resolved {
        Ok(resolved) => resolved,
        Err(error) => {
            if let Some(known) = known {
                known.lock().closed = true;
            }
            return Err(error.context("session_source_path: 原数据根无法核验"));
        }
    };
    let existing = known
        .or_else(|| roots.paths.get(&root).cloned())
        .or_else(|| roots.identities.get(&directory.identity).cloned());
    let shared = if let Some(shared) = existing {
        {
            let mut state = shared.lock();
            if state.directory.identity != directory.identity || state.verify(db).is_err() {
                state.closed = true;
                bail!("session_source_closed: 数据根身份变化或来源协调器已关闩");
            }
        }
        shared
    } else {
        ensure!(
            roots.identities.len() < MAX_ROOTS,
            "session_source_limit: 进程来源根协调器已满，不回收旧关闩"
        );
        Arc::new(Mutex::new(Coordination {
            root: root.clone(),
            directory,
            source_directory: None,
            session_directory: None,
            observed: None,
            closed: false,
        }))
    };
    let extra = [&raw, &root]
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|path| !roots.paths.contains_key(*path))
        .count();
    ensure!(
        roots
            .paths
            .len()
            .checked_add(extra)
            .is_some_and(|count| count <= MAX_ROOT_ALIASES),
        "session_source_limit: 数据根别名已满，不淘汰旧关闩"
    );
    let identity = shared.lock().directory.identity;
    roots.identities.insert(identity, shared.clone());
    roots.paths.insert(raw, shared.clone());
    roots.paths.insert(root, shared.clone());
    Ok(shared)
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key != "."
        && key != ".."
        && !key.chars().any(char::is_control)
        && crate::fsdb::sanitize(key) == key
}

fn hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}
fn uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

/// 明确排序嵌套对象；完整group_snapshot不能受嵌套map枚举顺序影响。
fn canonical(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(object) => serde_json::Value::Object(
            object
                .into_iter()
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .map(|(key, value)| (key, canonical(value)))
                .collect(),
        ),
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(canonical).collect())
        }
        value => value,
    }
}

fn digest(value: &impl Serialize) -> Result<String> {
    crate::context_pruning::digest(&canonical(serde_json::to_value(value)?))
}

pub(crate) fn binding(session: &Session) -> Result<String> {
    digest(&(
        &session.id,
        &session.created_at,
        &session.group_id,
        session.group_type,
        &session.group_snapshot,
        &session.workspace,
        &session.memory_partition,
        &session.parent_session,
        session.parent_upto,
        &session.collaboration_id,
        &session.archived_at,
    ))
}

fn validate_input(session: &Session) -> Result<()> {
    ensure!(
        valid_key(&session.id)
            && !session.created_at.trim().is_empty()
            && !session.group_id.trim().is_empty(),
        "session_source_invalid: Session身份或文档键无效，不静默安全化别名"
    );
    ensure!(
        serde_json::to_vec(session)?.len() <= MAX_SESSION_BYTES,
        "session_source_limit: 完整Session超过2MiB，不截断"
    );
    Ok(())
}

fn validate_registry(registry: &Registry, marker: &Marker) -> Result<()> {
    ensure!(
        registry.version == VERSION
            && marker.version == VERSION
            && uuid(&registry.root)
            && registry.root == marker.root
            && registry.revision > 0
            && registry.revision == marker.revision
            && !marker.pending
            && hex(&marker.registry)
            && digest(registry)? == marker.registry
            && !registry.sessions.is_empty()
            && registry.sessions.len() <= MAX_SESSIONS,
        "session_source_unverified: 代际版本、根标识、pending或完整摘要不一致"
    );
    let mut nonces = BTreeSet::new();
    let mut revisions = BTreeSet::new();
    for (id, record) in &registry.sessions {
        ensure!(
            valid_key(id)
                && hex(&record.binding)
                && uuid(&record.nonce)
                && nonces.insert(&record.nonce)
                && record.history_nonce.as_deref().is_none_or(uuid)
                && record.revision > 0
                && record.revision <= registry.revision
                && revisions.insert(record.revision),
            "session_source_unverified: 来源记录损坏、重复或修订无效"
        );
    }
    ensure!(
        revisions.last().copied() == Some(registry.revision),
        "session_source_unverified: 全局修订不是最新来源头"
    );
    Ok(())
}

struct Documents {
    registry: Option<Registry>,
    marker: Option<Marker>,
}

fn documents(db: &FsDb) -> Result<Documents> {
    Ok(Documents {
        registry: db.get_bounded(COLLECTION, REGISTRY, MAX_REGISTRY_BYTES)?,
        marker: db.get_bounded(COLLECTION, MARKER, MAX_MARKER_BYTES)?,
    })
}

fn observe(db: &FsDb, state: &mut Coordination) -> Result<Documents> {
    let result = (|| -> Result<Documents> {
        state.pin_existing(db)?;
        let loaded = documents(db)?;
        match (&loaded.registry, &loaded.marker) {
            (None, None) => ensure!(
                state.observed.is_none() && state.source_directory.is_none(),
                "session_source_unverified: 已有来源目录或证据缺失，不按首次使用初始化"
            ),
            (Some(registry), Some(marker)) => {
                validate_registry(registry, marker)?;
                ensure!(
                    state
                        .observed
                        .as_ref()
                        .is_none_or(|expected| expected == &marker.registry),
                    "session_source_unverified: 已观察的来源代际发生宿主外更改或回退"
                );
                state.observed = Some(marker.registry.clone());
            }
            _ => bail!("session_source_unverified: 来源registry/marker不完整，不重开补签"),
        }
        state.verify(db)?;
        Ok(loaded)
    })();
    if result.is_err() {
        state.closed = true;
    }
    result
}

fn current(db: &FsDb, id: &str) -> Result<Option<Session>> {
    let session: Option<Session> = db.get_bounded("sessions", id, MAX_SESSION_BYTES)?;
    if let Some(session) = &session {
        validate_input(session)?;
        ensure!(
            session.id == id,
            "session_source_unverified: Session键/身份不符"
        );
    }
    Ok(session)
}

#[derive(Clone)]
struct Expected {
    registry: Option<String>,
    marker: Option<String>,
    session: Option<String>,
}

/// FsDb回调在临时文件fsync之后、rename之前执行；不得重入来源协调锁。
fn check(db: &FsDb, state: &Coordination, id: &str, expected: &Expected) -> Result<()> {
    state.verify(db)?;
    let loaded = documents(db)?;
    ensure!(
        loaded.registry.as_ref().map(digest).transpose()? == expected.registry
            && loaded.marker.as_ref().map(digest).transpose()? == expected.marker
            && current(db, id)?.as_ref().map(digest).transpose()? == expected.session,
        "session_source_unverified: 原Session或代际证据在提交/交付前变化"
    );
    state.verify(db)
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Checkpoint {
    AfterGeneration,
    AfterSession,
    Finish,
}

#[cfg(unix)]
fn put(
    store: &Store,
    session: &Session,
    durable: bool,
    checkpoint: &dyn Fn(Checkpoint) -> Result<()>,
) -> Result<()> {
    // 所有参数/编码校验先于协调器、目录创建和任何标记写入。
    validate_input(session)?;
    // 显式删除留下的墓碑与无故消失的 Session 不同。拒绝旧 ID，不能因此关闭其他分支的来源。
    ensure!(
        !crate::media_delivery::sources::retired(&store.db, &session.id)?,
        "session_source_retired: 已删除来源不能重用或补签"
    );
    let target_binding = binding(session)?;
    let target_session = digest(session)?;
    let shared = coordination(&store.db)?;
    let mut state = shared.lock();
    let loaded = observe(&store.db, &mut state)?;
    let original = match current(&store.db, &session.id) {
        Ok(original) => original,
        Err(error) => {
            state.closed = true;
            return Err(error.context("session_source_unverified: 当前Session不可完整读取"));
        }
    };
    let old_binding = original.as_ref().map(binding).transpose()?;
    let record = loaded
        .registry
        .as_ref()
        .and_then(|registry| registry.sessions.get(&session.id));
    if let Some(record) = record {
        if old_binding.as_deref() != Some(record.binding.as_str()) {
            state.closed = true;
            bail!("session_source_unverified: 已登记Session丢失或来源被绕过写入口改绑，不自动修复");
        }
    }
    let mut expected = Expected {
        registry: loaded.registry.as_ref().map(digest).transpose()?,
        marker: loaded.marker.as_ref().map(digest).transpose()?,
        session: original.as_ref().map(digest).transpose()?,
    };
    if old_binding.as_ref() == Some(&target_binding) {
        // 旧Session缺代际时，同域元数据/显式insert也不能补签。仅保留原写入语义。
        let result = (|| -> Result<()> {
            check(&store.db, &state, &session.id, &expected)?;
            if durable {
                store
                    .db
                    .put_durable_checked("sessions", &session.id, session, &|| {
                        check(&store.db, &state, &session.id, &expected)
                    })?;
            } else {
                store.db.put("sessions", &session.id, session)?;
            }
            expected.session = Some(target_session);
            check(&store.db, &state, &session.id, &expected)
        })();
        if result.is_err() {
            state.closed = true;
        }
        return result
            .context("session_source_commit_unconfirmed: 同域Session写入未确认，不换代或自动重试");
    }

    let history_nonce = if let (Some(mut previous), Some(record)) = (original, record) {
        previous.archived_at.clone_from(&session.archived_at);
        (binding(&previous)? == target_binding).then(|| {
            record
                .history_nonce
                .clone()
                .unwrap_or_else(|| record.nonce.clone())
        })
    } else {
        None
    };
    let mut next = loaded.registry.unwrap_or_else(|| Registry {
        version: VERSION,
        root: crate::types::new_id(),
        revision: 0,
        sessions: BTreeMap::new(),
    });
    ensure!(
        next.sessions.contains_key(&session.id) || next.sessions.len() < MAX_SESSIONS,
        "session_source_limit: 已达8192来源，不删除旧证据腾出空间"
    );
    let revision = next
        .revision
        .checked_add(1)
        .context("session_source_limit: 来源修订溢出，不回绕或重新签发根UUID")?;
    let nonce = crate::types::new_id();
    ensure!(
        next.sessions.values().all(|record| record.nonce != nonce),
        "session_source_invalid: 新nonce冲突，未写Session"
    );
    next.sessions.insert(
        session.id.clone(),
        SourceRecord {
            binding: target_binding,
            nonce,
            revision,
            history_nonce,
        },
    );
    next.revision = revision;
    ensure!(
        serde_json::to_vec(&next)?.len() <= MAX_REGISTRY_BYTES,
        "session_source_limit: 代际registry超过8MiB，不截断"
    );
    let next_digest = digest(&next)?;
    let pending = Marker {
        version: VERSION,
        root: next.root.clone(),
        revision,
        registry: next_digest.clone(),
        pending: true,
    };
    let ready = Marker {
        pending: false,
        ..pending.clone()
    };
    ensure!(
        serde_json::to_vec(&pending)?.len() <= MAX_MARKER_BYTES,
        "session_source_limit: pending marker超限"
    );
    // 任何下列失败都可能已经退休旧代际。绝不回写旧nonce、删pending或由Drop清闩。
    let result = (|| -> Result<()> {
        state.prepare_directories(&store.db)?;
        store
            .db
            .put_durable_checked(COLLECTION, MARKER, &pending, &|| {
                check(&store.db, &state, &session.id, &expected)
            })?;
        expected.marker = Some(digest(&pending)?);
        check(&store.db, &state, &session.id, &expected)?;
        store
            .db
            .put_durable_checked(COLLECTION, REGISTRY, &next, &|| {
                check(&store.db, &state, &session.id, &expected)
            })?;
        expected.registry = Some(next_digest.clone());
        check(&store.db, &state, &session.id, &expected)?;
        checkpoint(Checkpoint::AfterGeneration)?;
        // 新Session及源变更无条件耐久；durable=false不能把权限变化降为普通put。
        store
            .db
            .put_durable_checked("sessions", &session.id, session, &|| {
                check(&store.db, &state, &session.id, &expected)
            })?;
        expected.session = Some(target_session);
        check(&store.db, &state, &session.id, &expected)?;
        checkpoint(Checkpoint::AfterSession)?;
        store
            .db
            .put_durable_checked(COLLECTION, MARKER, &ready, &|| {
                checkpoint(Checkpoint::Finish)?;
                check(&store.db, &state, &session.id, &expected)
            })?;
        expected.marker = Some(digest(&ready)?);
        check(&store.db, &state, &session.id, &expected)?;
        state.observed = Some(next_digest);
        Ok(())
    })();
    if result.is_err() {
        state.closed = true;
    }
    result.context("session_source_commit_unconfirmed: 代际/Session跨文件提交待核验，保留pending，不补签或重放")
}

impl Store {
    /// 所有Session写入口唯一接纳点；只取独立来源锁，不获取ledger/message/action锁。
    /// durable仅控制同域元数据写，新会话/源变化始终耐久。旧数据不因metadata写而迁移。
    pub(crate) fn put_session_with_source_generation(
        &self,
        session: &Session,
        durable: bool,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            put(self, session, durable, &|_| Ok(()))
        }
        #[cfg(not(unix))]
        {
            // 新来源证明后端尚仅POSIX；不能因此阻断原平台默认关闭实验时的普通聊天。
            // 普通会话仍按原存储语义保存，freeze接口明确unsupported、不生成弱证明。
            validate_input(session)?;
            if durable {
                self.db.put_durable("sessions", &session.id, session)
            } else {
                self.db.put("sessions", &session.id, session)
            }
        }
    }

    /// 只读冻结证明。调用方仍须独立核验活动来源、项目、组/个体和实际操作授权，
    /// 并与提交时冻结的返回值比较；A->B->A的Session值可相同，但代际不可复用。
    pub(crate) fn session_source_generation(&self, original: &Session) -> Result<String> {
        self.registered_generation(original)?
            .map(|(generation, _)| generation)
            .context("session_source_missing: 旧Session没有耐久来源记录，不补签")
    }

    /// None 只表示完整检查后确认未登记的旧会话。普通历史可继续读取，不能据此恢复受管实验。
    pub(super) fn registered_generation(
        &self,
        original: &Session,
    ) -> Result<Option<(String, String)>> {
        self.require_active_media_source(&original.id)?;
        self.read_registered_generation(original)
    }

    /// 仅用于已取得消息和会话锁、尚未解除发布屏障的新分支。只返回历史身份，不签发执行凭据。
    pub(super) fn publish_new_branch(&self, branch: &Session) -> Result<String> {
        ensure!(
            branch.parent_upto.is_some() && current(&self.db, &branch.id)?.is_none(),
            "不能覆盖现有分支"
        );
        self.put_session_with_source_generation(branch, true)?;
        self.read_registered_generation(branch)?
            .map(|(_, history)| history)
            .context("未确认分支历史身份")
    }

    fn read_registered_generation(&self, original: &Session) -> Result<Option<(String, String)>> {
        ensure!(
            cfg!(unix),
            "session_source_unsupported: 当前平台未接线耐久来源代际；不退化为字段摘要或内存计数"
        );
        validate_input(original)?;
        let original_binding = binding(original)?;
        let shared = coordination(&self.db)?;
        let mut state = shared.lock();
        let Documents { registry, marker } = observe(&self.db, &mut state)?;
        // 可证明的旧未登记与“已登记证据丢失”分开：前者只拒绝本来源冻结，不补签，
        // 也不能把一次媒体读取失败扩散成同根普通聊天全部不可写。
        let Some(registry) =
            registry.filter(|registry| registry.sessions.contains_key(&original.id))
        else {
            return Ok(None);
        };
        let result = (|| -> Result<(Registry, Session)> {
            let record = registry
                .sessions
                .get(&original.id)
                .context("session_source_missing: Session没有耐久来源记录")?;
            let current = current(&self.db, &original.id)?
                .context("session_source_missing: 已登记Session丢失")?;
            ensure!(
                binding(&current)? == record.binding,
                "session_source_unverified: 当前完整来源与耐久代际不符"
            );
            Ok((registry, current))
        })();
        let (registry, current) = match result {
            Ok(result) => result,
            Err(error) => {
                state.closed = true;
                return Err(error);
            }
        };
        // 合法旧快照不匹配不污染新代际；只有耐久证据缺失/损坏/改绑才关闭整个根。
        let record = registry
            .sessions
            .get(&original.id)
            .context("session_source_missing: 原来源代际头缺失")?;
        ensure!(
            record.binding == original_binding,
            "session_source_mismatch: 原Session快照已失效，不转移冻结来源"
        );
        let expected = Expected {
            registry: Some(digest(&registry)?),
            marker: marker.as_ref().map(digest).transpose()?,
            session: Some(digest(&current)?),
        };
        if let Err(error) = check(&self.db, &state, &original.id, &expected) {
            state.closed = true;
            return Err(error);
        }
        let generation = digest(&(
            VERSION,
            &registry.root,
            &original.id,
            record.revision,
            &record.nonce,
            &record.binding,
        ))?;
        let history = digest(&(
            VERSION,
            &registry.root,
            &original.id,
            record.history_nonce.as_ref().unwrap_or(&record.nonce),
        ))?;
        Ok(Some((generation, history)))
    }
}

#[cfg(all(test, unix))]
#[path = "session_source_tests.rs"]
mod tests;
