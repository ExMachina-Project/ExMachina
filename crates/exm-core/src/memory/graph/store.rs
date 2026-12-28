use super::model::*;
use super::query::GraphAdjacency;
use anyhow::{ensure, Context, Result};
use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

const DIRECTORY: &str = "memory_graph";

#[derive(Debug, thiserror::Error)]
#[error("图版本冲突；保留草稿并显式重读，禁止自动重基或重放")]
pub struct GraphConflict;
#[derive(Debug, thiserror::Error)]
#[error("图提交结果未确认；释放全部句柄后重开核验，禁止自动重放")]
pub struct GraphCommitUnconfirmed;

/// 实际记忆/学习 owner 实现；管理登录、客户端传入的作用域和图记录均不是写入证明。
/// 提交持图锁调用；只能同步检查，不能重入图服务或访问模型/网络。
pub trait GraphMutationAuthority {
    fn check_change(&self, previous: Option<&GraphRecord>, next: &GraphRecord) -> Result<()>;
    fn check_migration(
        &self,
        _previous: Option<&GraphMigrationCheckpoint>,
        _next: &GraphMigrationCheckpoint,
    ) -> Result<()> {
        anyhow::bail!("当前写入 owner 不能修改迁移状态")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GraphHead {
    schema_version: u16,
    revision: u64,
    journal_id: String,
    previous_journal_id: Option<String>,
    snapshot_sha256: String,
    change_sha256: String,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreparedGraphChange {
    schema_version: u16,
    previous: Option<GraphHead>,
    head: GraphHead,
    changes: GraphChangeSet,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restored_from_backup: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GraphAvailability {
    SourceOnly,
    Ready { revision: u64 },
    Unsupported { schema_version: u64 },
}

pub(super) struct GraphState {
    pub snapshot: GraphSnapshot,
    pub adjacency: GraphAdjacency,
    head: Option<GraphHead>,
    unsupported_version: Option<u64>,
    pub unavailable: bool,
    root: PathBuf,
    admission_closed: Arc<AtomicBool>,
}
pub(super) struct GraphStoreInner {
    root: PathBuf,
    pub state: Mutex<GraphState>,
    admission_closed: Arc<AtomicBool>,
    #[cfg(all(test, unix))]
    fail_at: Mutex<Option<CommitBarrier>>,
}

struct OpenGraph {
    handle: Weak<GraphStoreInner>,
    admission_closed: Arc<AtomicBool>,
}
static OPEN_GRAPHS: OnceLock<Mutex<HashMap<PathBuf, OpenGraph>>> = OnceLock::new();

/// 同进程、同规范化目录共用锁；不宣称跨进程事务或防宿主回滚。
/// 当前写后端要求 POSIX 文件/目录同步。未知格式不写入，不清理任何原图文件。
#[derive(Clone)]
pub struct MemoryGraphStore {
    pub(super) inner: Arc<GraphStoreInner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphCommitReceipt {
    pub change_id: String,
    pub revision: u64,
    pub records_changed: usize,
}

impl MemoryGraphStore {
    pub fn open(data_root: impl AsRef<Path>) -> Result<Self> {
        Self::open_inner(data_root.as_ref(), true)
    }

    /// 请求/召回/队列自动路径不能以临时句柄自然Drop冒充操作者显式重开。
    /// 关闭闩保留在目录登记中，只有全部句柄释放后的open才可重新核验并清除。
    pub fn open_for_operation(data_root: impl AsRef<Path>) -> Result<Self> {
        Self::open_inner(data_root.as_ref(), false)
    }

    fn open_inner(data_root: &Path, explicit_reopen: bool) -> Result<Self> {
        let root = data_root
            .canonicalize()
            .context("记忆图要求已存在的受信数据目录")?;
        // 专用跨 Memory/Graph 修复屏障不适用普通图的“释放后重开”恢复语义。
        // 即使没有任何旧句柄或使用路径别名，也必须先拒绝残留 pending。
        super::scope_repair::ensure_scope_repair_available(&root)?;
        let mut open = OPEN_GRAPHS.get_or_init(Mutex::default).lock();
        open.retain(|_, value| {
            value.handle.strong_count() > 0 || value.admission_closed.load(Ordering::Acquire)
        });
        if let Some(inner) = open.get(&root).and_then(|entry| entry.handle.upgrade()) {
            ensure!(
                !inner.admission_closed.load(Ordering::Acquire),
                "图提交结果不确定，须释放全部句柄再显式重开核验"
            );
            return Ok(Self { inner });
        }
        let admission_closed = open
            .get(&root)
            .map(|entry| entry.admission_closed.clone())
            .unwrap_or_default();
        ensure!(
            explicit_reopen || !admission_closed.load(Ordering::Acquire),
            "图提交结果未确认；自动读取不会清除关闭闩，须显式重开核验"
        );
        let head_path = root.join(DIRECTORY).join("head.json");
        let bytes = read_bytes(&head_path, 4096)?;
        let mut snapshot = GraphSnapshot::default();
        let mut head = None;
        let mut unsupported_version = None;
        if let Some(bytes) = bytes {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Version {
                schema_version: u64,
            }
            let version: Version = serde_json::from_slice(&bytes)?;
            if version.schema_version != u64::from(GRAPH_SCHEMA_VERSION) {
                unsupported_version = Some(version.schema_version);
            } else {
                let current: GraphHead = serde_json::from_slice(&bytes)?;
                let loaded = read_committed(&root, &current)?;
                snapshot = loaded;
                head = Some(current);
            }
        }
        let adjacency = GraphAdjacency::rebuild(&snapshot);
        let inner = Arc::new(GraphStoreInner {
            root: root.clone(),
            state: Mutex::new(GraphState {
                snapshot,
                adjacency,
                head,
                unsupported_version,
                unavailable: false,
                root: root.clone(),
                admission_closed: admission_closed.clone(),
            }),
            admission_closed: admission_closed.clone(),
            #[cfg(all(test, unix))]
            fail_at: Mutex::new(None),
        });
        admission_closed.store(false, Ordering::Release);
        open.insert(
            root,
            OpenGraph {
                handle: Arc::downgrade(&inner),
                admission_closed,
            },
        );
        Ok(Self { inner })
    }

    /// 仅供管理/诊断，不作为 Agent 结果中的全库 revision 或隐藏节点计数。
    pub fn management_availability(&self) -> Result<GraphAvailability> {
        let state = self.inner.state.lock();
        Self::ensure_admitted(&state)?;
        Ok(if let Some(schema_version) = state.unsupported_version {
            GraphAvailability::Unsupported { schema_version }
        } else if state.head.is_none() {
            GraphAvailability::SourceOnly
        } else {
            GraphAvailability::Ready {
                revision: state.snapshot.revision,
            }
        })
    }

    /// 准备日志 → 不可变完整快照 → 原子发布 head；只有 head 指向的完整提交可读。
    /// 任一 IO/同步不确定使全部同目录句柄拒绝继续写，不能自动重放变更集。
    pub fn commit(
        &self,
        changes: GraphChangeSet,
        authority: &dyn GraphMutationAuthority,
    ) -> Result<GraphCommitReceipt> {
        self.commit_inner(
            changes,
            authority,
            false,
            &mut || Ok(()),
            &mut || Ok(()),
            &|| false,
        )
    }

    /// 仅由持有 Memory 协调锁的显式归属修复服务调用。全部图校验和序列化完成后
    /// 才允许回调写原来源；回调只能使用已准备的私有耐久写，不重入公开 Memory API。
    pub(super) fn commit_legacy_project_repair(
        &self,
        changes: GraphChangeSet,
        authority: &dyn GraphMutationAuthority,
        write_sources: &mut dyn FnMut() -> Result<()>,
        confirm_sources: &mut dyn FnMut() -> Result<()>,
        writes_started: &dyn Fn() -> bool,
    ) -> Result<GraphCommitReceipt> {
        self.commit_inner(
            changes,
            authority,
            true,
            write_sources,
            confirm_sources,
            writes_started,
        )
    }

    fn commit_inner(
        &self,
        changes: GraphChangeSet,
        authority: &dyn GraphMutationAuthority,
        allow_repair: bool,
        write_sources: &mut dyn FnMut() -> Result<()>,
        confirm_sources: &mut dyn FnMut() -> Result<()>,
        writes_started: &dyn Fn() -> bool,
    ) -> Result<GraphCommitReceipt> {
        let mut state = self.inner.state.lock();
        Self::ensure_writable(&state)?;
        reference(&changes.id)?;
        text(&changes.reason, 512)?;
        ensure!(
            changes.recorded_at_ms > 0
                && (!changes.changes.is_empty() || changes.migration.is_some())
                && changes.changes.len() <= MAX_CHANGE_RECORDS,
            "图变更数量或时间无效"
        );
        if changes.expected_revision != state.snapshot.revision {
            return Err(GraphConflict.into());
        }
        ensure!(
            !state.snapshot.applied_changes.contains(&changes.id),
            "变更 ID 已使用，不能重放"
        );
        if allow_repair {
            super::scope_repair::validate_repair_changes(&state.snapshot, &changes)?;
        }
        let mut next = state.snapshot.clone();
        next.revision = next.revision.checked_add(1).context("图版本耗尽")?;
        next.change_id = Some(changes.id.clone());
        next.applied_changes.insert(changes.id.clone());
        if let Some(checkpoint) = &changes.migration {
            checkpoint.validate()?;
            if let Some(previous) = &state.snapshot.migration {
                if previous.id == checkpoint.id {
                    ensure!(
                        previous.fingerprint == checkpoint.fingerprint
                            && previous.total_sources == checkpoint.total_sources
                            && previous.scope_domains == checkpoint.scope_domains
                            && previous.total_links == checkpoint.total_links
                            && checkpoint.accepted_sources >= previous.accepted_sources
                            && checkpoint.accepted_links >= previous.accepted_links,
                        "迁移快照变化或游标倒退，须显式重新预检"
                    );
                } else {
                    ensure!(
                        previous.state != GraphMigrationState::Running,
                        "须先显式暂停原迁移"
                    );
                }
            }
            authority.check_migration(state.snapshot.migration.as_ref(), checkpoint)?;
            next.migration = Some(checkpoint.clone());
        }
        let mut touched = BTreeSet::new();
        for change in &changes.changes {
            let meta = change.value.meta();
            ensure!(
                touched.insert(meta.id.clone()),
                "同一变更集不能重复修改记录"
            );
            let previous = state.snapshot.record(&meta.id);
            if previous.as_ref().map_or(0, |v| v.meta().revision) != change.expected_revision
                || change.expected_revision.checked_add(1) != Some(meta.revision)
            {
                return Err(GraphConflict.into());
            }
            ensure!(
                meta.recorded_at_ms <= changes.recorded_at_ms,
                "记录时间晚于变更集"
            );
            if let Some(previous) = &previous {
                ensure!(
                    std::mem::discriminant(previous) == std::mem::discriminant(&change.value),
                    "不能复用其他类型的记录 ID"
                );
                ensure!(
                    meta.recorded_at_ms >= previous.meta().recorded_at_ms,
                    "图记录时间不能倒退"
                );
                // 域修复/搬移须显式专用服务重新校验所有引用，不能普通 upsert 扩权。
                ensure!(
                    allow_repair || previous.meta().domain == meta.domain,
                    "普通更新不能改变图权限域"
                );
                if let (GraphRecord::Source(old), GraphRecord::Source(new)) =
                    (previous, &change.value)
                {
                    ensure!(
                        new.entry_version() >= old.entry_version(),
                        "来源版本不能回退"
                    );
                    if new.entry_version() == old.entry_version() {
                        ensure!(
                            new.entry.title == old.entry.title
                                && new.entry.body == old.entry.body
                                && new.entry.kind == old.entry.kind
                                && new.entry.tags == old.entry.tags,
                            "同一来源版本不能更换内容"
                        );
                    }
                }
            }
            authority.check_change(previous.as_ref(), &change.value)?;
            match &change.value {
                GraphRecord::Source(value) => {
                    next.sources.insert(meta.id.clone(), value.clone());
                }
                GraphRecord::Entity(value) => {
                    next.entities.insert(meta.id.clone(), value.clone());
                }
                GraphRecord::Assertion(value) => {
                    next.assertions.insert(meta.id.clone(), value.clone());
                }
                GraphRecord::Relation(value) => {
                    next.relations.insert(meta.id.clone(), value.clone());
                }
            }
        }
        next.validate()?;
        // 新证据必须定位当前版本；旧来源引用只能随原记录保留，不能伪造旧版本证据。
        for change in &changes.changes {
            let previous = state.snapshot.record(&change.value.meta().id);
            for evidence in change.value.evidence() {
                if evidence.source_version != next.sources[&evidence.source_id].entry_version() {
                    ensure!(
                        previous
                            .as_ref()
                            .is_some_and(|old| old.evidence().contains(evidence)),
                        "新证据不能引用未核对的历史版本"
                    );
                }
            }
        }
        let snapshot_bytes = encode_bounded(&next)?;
        let change_bytes = encode_bounded(&changes)?;
        let journal_id = uuid::Uuid::new_v4().to_string();
        let head = GraphHead {
            schema_version: GRAPH_SCHEMA_VERSION,
            revision: next.revision,
            previous_journal_id: state.head.as_ref().map(|v| v.journal_id.clone()),
            journal_id,
            snapshot_sha256: digest(&snapshot_bytes),
            change_sha256: digest(&change_bytes),
        };
        let prepared = PreparedGraphChange {
            schema_version: GRAPH_SCHEMA_VERSION,
            previous: state.head.clone(),
            head: head.clone(),
            changes: changes.clone(),
            restored_from_backup: None,
        };
        let prepared_bytes = encode_bounded(&prepared)?;
        // 连派生索引及回执也预先准备；清 pending 成功之后不再执行可失败的工作。
        let adjacency = GraphAdjacency::rebuild(&next);
        let receipt = GraphCommitReceipt {
            change_id: changes.id.clone(),
            revision: next.revision,
            records_changed: changes.changes.len(),
        };
        if let Err(error) = write_sources() {
            // 专用回调尚未尝试建立屏障时的确定拒绝，没有任何图/来源版本写入。
            if allow_repair && !writes_started() {
                return Err(error);
            }
            self.inner.admission_closed.store(true, Ordering::Release);
            state.unavailable = true;
            return Err(error.context(GraphCommitUnconfirmed));
        }
        let written = (|| -> Result<()> {
            self.publish(&prepared_bytes, &snapshot_bytes, &head)?;
            if allow_repair {
                let published: GraphHead =
                    read_required(&self.inner.root.join(DIRECTORY).join("head.json"))?;
                ensure!(
                    serde_json::to_vec(&published)? == serde_json::to_vec(&head)?,
                    "修复图发布后 head 已变化"
                );
                ensure!(
                    serde_json::to_vec(&read_committed(&self.inner.root, &published)?)?
                        == snapshot_bytes,
                    "修复图发布后完整快照复核失败"
                );
            }
            confirm_sources()
        })();
        if let Err(error) = written {
            self.inner.admission_closed.store(true, Ordering::Release);
            state.unavailable = true;
            return Err(error.context(GraphCommitUnconfirmed));
        }
        state.adjacency = adjacency;
        state.snapshot = next;
        state.head = Some(head);
        Ok(receipt)
    }

    /// 派生索引只在内存重建；不写事实、不递增 revision，也不创建未存在的图。
    pub fn rebuild_adjacency(&self) -> Result<()> {
        let mut state = self.inner.state.lock();
        Self::ensure_writable(&state)?;
        state.adjacency = GraphAdjacency::rebuild(&state.snapshot);
        Ok(())
    }

    /// 仅由全新隔离根的备份恢复调用；保留材料/记录原版本，不伪造本地逐次编辑历史。
    /// 日志显式标记restore，普通commit仍强制每个记录版本恰好+1。
    #[cfg(unix)]
    pub(super) fn restore_empty_snapshot(
        &self,
        snapshot: GraphSnapshot,
        backup_id: &str,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        let mut state = self.inner.state.lock();
        Self::ensure_writable(&state)?;
        ensure!(
            state.head.is_none() && state.snapshot.revision == 0,
            "备份只能安装到全新隔离图根"
        );
        snapshot.validate()?;
        ensure!(
            snapshot.revision == 1
                && snapshot.change_id.as_deref() == Some(backup_id)
                && now_ms > 0,
            "隔离恢复关联无效"
        );
        let changes = GraphChangeSet {
            id: backup_id.into(),
            expected_revision: 0,
            recorded_at_ms: now_ms,
            reason: "显式隔离备份恢复；原记录版本保留，非伪造的本机编辑历史".into(),
            changes: vec![],
            migration: None,
        };
        let bytes = encode_bounded(&snapshot)?;
        let head = GraphHead {
            schema_version: GRAPH_SCHEMA_VERSION,
            revision: 1,
            journal_id: uuid::Uuid::new_v4().to_string(),
            previous_journal_id: None,
            snapshot_sha256: digest(&bytes),
            change_sha256: digest(&serde_json::to_vec(&changes)?),
        };
        let journal = PreparedGraphChange {
            schema_version: GRAPH_SCHEMA_VERSION,
            previous: None,
            head: head.clone(),
            changes,
            restored_from_backup: Some(backup_id.into()),
        };
        if let Err(error) = self.publish(&encode_bounded(&journal)?, &bytes, &head) {
            self.inner.admission_closed.store(true, Ordering::Release);
            state.unavailable = true;
            return Err(error.context(GraphCommitUnconfirmed));
        }
        let count = snapshot.sources.len()
            + snapshot.entities.len()
            + snapshot.assertions.len()
            + snapshot.relations.len();
        state.adjacency = GraphAdjacency::rebuild(&snapshot);
        state.snapshot = snapshot;
        state.head = Some(head);
        Ok(GraphCommitReceipt {
            change_id: backup_id.into(),
            revision: 1,
            records_changed: count,
        })
    }

    /// 撤销明确指定的最后一份图纠错变更，不按“当前最新”猜目标；来源/迁移须走
    /// 原服务，不能用图撤销覆盖旧MemoryStore。新提交继续升版，日志和旧图都保留。
    pub fn undo_last_graph_edit(
        &self,
        expected_revision: u64,
        change_id: &str,
        owner: &dyn GraphMutationAuthority,
        sources: &dyn super::query::GraphSourceAuthority,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        reference(change_id)?;
        let (snapshot, head) = {
            let state = self.inner.state.lock();
            Self::ensure_readable(&state)?;
            ensure!(
                state.snapshot.revision == expected_revision
                    && state.snapshot.change_id.as_deref() == Some(change_id),
                "撤销目标已不是当前明确变更，请先重读历史，不自动撤销后来的修改"
            );
            (
                state.snapshot.clone(),
                state.head.clone().context("没有可撤销图提交")?,
            )
        };
        let journal: PreparedGraphChange = read_required(
            &self
                .inner
                .root
                .join(DIRECTORY)
                .join("transactions")
                .join(format!("{}.json", head.journal_id)),
        )?;
        ensure!(
            journal.changes.id == change_id
                && journal.changes.migration.is_none()
                && journal
                    .changes
                    .changes
                    .iter()
                    .all(|change| !matches!(&change.value, GraphRecord::Source(_))),
            "来源接纳/抽取/迁移须走原版本服务，不能图侧覆盖来源"
        );
        let previous = journal
            .previous
            .as_ref()
            .map(|head| read_committed(&self.inner.root, head))
            .transpose()?
            .unwrap_or_default();
        let mut values = Vec::new();
        for change in &journal.changes.changes {
            let current = snapshot
                .record(&change.value.meta().id)
                .context("原变更当前记录缺失")?;
            ensure!(
                current.meta().revision == change.value.meta().revision,
                "撤销目标记录已被后续修订"
            );
            let value = match previous.record(&change.value.meta().id) {
                Some(value) => value,
                None => {
                    let mut value = current;
                    value.meta_mut().status = GraphStatus::Forgotten;
                    value
                }
            };
            values.push(value);
        }
        self.commit_manual_values(
            &snapshot,
            values,
            owner,
            sources,
            "显式撤销最后一份人工图纠错；以新版本保留原历史",
            now_ms,
        )
    }

    pub(super) fn ensure_readable(state: &GraphState) -> Result<()> {
        Self::ensure_writable(state)
    }
    fn ensure_admitted(state: &GraphState) -> Result<()> {
        ensure!(
            !state.unavailable && !state.admission_closed.load(Ordering::Acquire),
            "图提交未确认，须显式重开核验"
        );
        if let Err(error) = super::scope_repair::ensure_scope_repair_available(&state.root) {
            state.admission_closed.store(true, Ordering::Release);
            return Err(error.context(GraphCommitUnconfirmed));
        }
        Ok(())
    }
    fn ensure_writable(state: &GraphState) -> Result<()> {
        Self::ensure_admitted(state)?;
        ensure!(
            state.unsupported_version.is_none(),
            "未知记忆图格式：仅可使用旧来源检索，禁止覆盖或迁移"
        );
        Ok(())
    }

    pub(super) fn close_scope_repair_admission(&self) {
        self.inner.admission_closed.store(true, Ordering::Release);
        self.inner.state.lock().unavailable = true;
    }

    fn publish(&self, prepared: &[u8], snapshot: &[u8], head: &GraphHead) -> Result<()> {
        #[cfg(not(unix))]
        {
            let _ = (prepared, snapshot, head);
            anyhow::bail!("当前平台未接记忆图耐久写后端");
        }
        #[cfg(unix)]
        {
            let directory = self.inner.root.join(DIRECTORY);
            create_directory(&directory, &self.inner.root)?;
            let journals = directory.join("transactions");
            let revisions = directory.join("revisions");
            create_directory(&journals, &directory)?;
            create_directory(&revisions, &directory)?;
            write_immutable(
                &journals.join(format!("{}.json", head.journal_id)),
                prepared,
            )?;
            self.barrier(CommitBarrier::Prepared)?;
            write_immutable(
                &revisions.join(format!("{}.json", head.journal_id)),
                snapshot,
            )?;
            self.barrier(CommitBarrier::Snapshot)?;
            let temp = directory.join(format!("head-{}.tmp", head.journal_id));
            write_immutable(&temp, &serde_json::to_vec(head)?)?;
            std::fs::rename(&temp, directory.join("head.json"))?;
            std::fs::File::open(&directory)?.sync_all()?;
            self.barrier(CommitBarrier::Published)?;
            Ok(())
        }
    }

    #[cfg(unix)]
    fn barrier(&self, point: CommitBarrier) -> Result<()> {
        #[cfg(all(test, unix))]
        if self.inner.fail_at.lock().as_ref() == Some(&point) {
            anyhow::bail!("fixture: 图提交边界中断");
        }
        let _ = point;
        Ok(())
    }

    #[cfg(all(test, unix))]
    pub(super) fn fail_at(&self, point: CommitBarrier) {
        *self.inner.fail_at.lock() = Some(point);
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitBarrier {
    Prepared,
    Snapshot,
    Published,
}

fn read_committed(root: &Path, head: &GraphHead) -> Result<GraphSnapshot> {
    ensure!(
        head.schema_version == GRAPH_SCHEMA_VERSION && head.revision > 0,
        "图 head 版本无效"
    );
    uuid::Uuid::parse_str(&head.journal_id).context("图日志 ID 无效")?;
    if let Some(id) = &head.previous_journal_id {
        uuid::Uuid::parse_str(id)?;
    }
    let dir = root.join(DIRECTORY);
    let bytes = read_bytes(
        &dir.join("revisions")
            .join(format!("{}.json", head.journal_id)),
        MAX_GRAPH_BYTES,
    )?
    .context("已发布图快照缺失")?;
    ensure!(digest(&bytes) == head.snapshot_sha256, "图快照摘要不符");
    let snapshot: GraphSnapshot = serde_json::from_slice(&bytes)?;
    snapshot.validate()?;
    let journal: PreparedGraphChange = read_required(
        &dir.join("transactions")
            .join(format!("{}.json", head.journal_id)),
    )?;
    if let Some(backup_id) = &journal.restored_from_backup {
        ensure!(
            head.revision == 1
                && journal.previous.is_none()
                && journal.changes.changes.is_empty()
                && snapshot.change_id.as_ref() == Some(backup_id),
            "隔离恢复日志与首个发布版本不符"
        );
    }
    ensure!(
        journal.schema_version == GRAPH_SCHEMA_VERSION
            && serde_json::to_vec(&journal.head)? == serde_json::to_vec(head)?
            && journal.changes.expected_revision.checked_add(1) == Some(head.revision)
            && journal.changes.id == snapshot.change_id.as_deref().unwrap_or("")
            && journal.previous.as_ref().map(|v| &v.journal_id)
                == head.previous_journal_id.as_ref()
            && journal
                .previous
                .as_ref()
                .map_or(0, |v| v.revision)
                .checked_add(1)
                == Some(head.revision)
            && digest(&serde_json::to_vec(&journal.changes)?) == head.change_sha256
            && snapshot.revision == head.revision,
        "图准备日志与发布版本不符"
    );
    Ok(snapshot)
}

fn read_required<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(
        &read_bytes(path, MAX_GRAPH_BYTES)?.context("已提交图记录缺失")?,
    )?)
}
pub(super) fn read_bytes(path: &Path, max: usize) -> Result<Option<Vec<u8>>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(file.metadata()?.is_file(), "图路径不是常规文件");
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "图文件超过读取硬上限");
    Ok(Some(bytes))
}
fn encode_bounded<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    struct Limited {
        bytes: Vec<u8>,
    }
    impl std::io::Write for Limited {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.bytes.len().saturating_add(bytes.len()) > MAX_GRAPH_BYTES {
                return Err(std::io::Error::other("图文件超过写入硬上限"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = Limited { bytes: Vec::new() };
    serde_json::to_writer(&mut out, value)?;
    Ok(out.bytes)
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(unix)]
fn create_directory(path: &Path, parent: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => ensure!(
            std::fs::symlink_metadata(path)?.file_type().is_dir(),
            "图目录不能是符号链接或其他类型"
        ),
        Err(error) => return Err(error.into()),
    }
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}
#[cfg(unix)]
fn write_immutable(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::File::open(path.parent().context("图文件缺少父目录")?)?.sync_all()?;
    Ok(())
}
