//! G4：旧 project 的显式归属计划/CAS/确认。不从目录、侧栏、管理读取权推导项目。
//!
//! 这不是跨历史/文档/图的事务：先耐久 pending，再写历史/来源/去重键，最后发布图。
//! 任一未知保留 pending 并关闭同根准入；没有重放、自动恢复或清屏障的管理接口。
use super::*;
use crate::memory::{MemoryEntry, MemoryHistoryRow, MemoryStore};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

const PENDING_COLLECTION: &str = "memory_graph_scope_repair_pending";
const PENDING_FILE: &str = "active.json";
const MAX_SOURCE_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("旧项目归属修复需要独立的目标项目授权 owner；管理读取权不授予修复权")]
pub struct GraphScopeRepairAuthorityRequired;

#[derive(Debug, thiserror::Error)]
#[error("当前 owner 未明确批准全部记录到目标项目的映射及原来源身份")]
pub struct GraphScopeRepairDenied;

#[derive(Debug, thiserror::Error)]
#[error("旧项目归属修复存在待核验耐久屏障；禁止读写、自动恢复或重放")]
pub struct GraphScopeRepairPending;

#[derive(Debug, thiserror::Error)]
#[error("旧项目归属修复结果未确认；可能已有部分历史/来源/图写入，屏障保留，禁止自动重试")]
pub struct GraphScopeRepairUnconfirmed;

/// 与 GraphManagementAuthority 独立，且没有从读取权派生的默认实现。
/// 宿主须固定可信项目身份及每个明确 ID/版本的映射，不能仅核对客户端 projectId。
/// 两个 hook 均同步、不联网、不重入 Memory/Graph；提交持 Memory → Graph 锁调用。
pub trait GraphScopeRepairAuthority {
    fn check_target_project(
        &self,
        target: &GraphRecordTarget,
        previous: &GraphRecord,
        project_id: &str,
    ) -> Result<()>;
    /// 核验原来源仍获批准及冻结学习会话/组/个体登记。不能补发缺失的冻结身份。
    fn check_current_source(&self, previous: &SourceDocument, current: &MemoryEntry) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphScopeRepairSourceVersion {
    pub id: String,
    pub expected_version: u64,
}

/// 只是 CAS 计划，不是授权票据；执行时完整重算并再次询问独立 owner。
/// 多来源必须全部列在 sourceVersions，并由操作者明确确认，不能由连通性猜同项目。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphScopeRepairPlan {
    pub expected_revision: u64,
    pub project_id: String,
    pub targets: Vec<GraphRecordTarget>,
    pub source_versions: Vec<GraphScopeRepairSourceVersion>,
    pub fingerprint: String,
}

struct VerifiedSource {
    source: SourceDocument,
    current: MemoryEntry,
    history: Vec<MemoryHistoryRow>,
    history_bytes: Vec<u8>,
}
struct RepairSelection {
    graph: MemoryGraphStore,
    snapshot: GraphSnapshot,
    records: BTreeMap<String, GraphRecord>,
    sources: BTreeMap<String, VerifiedSource>,
    plan: GraphScopeRepairPlan,
    root: PathBuf,
}
struct PreparedSource {
    next: MemoryEntry,
    rows: Vec<MemoryHistoryRow>,
    history_bytes: Vec<u8>,
    expected_bytes: u64,
}
struct HashChange {
    key: String,
    previous: Option<String>,
    next: Option<String>,
}

/// 只检查独立集合的存在，不解析/信任完成字段，也不改写它。任何残留项（包括坏文件、
/// 临时文件、链接）都不能当作“无 pending”；同根规范路径与别名得到相同结果。
pub(in crate::memory) fn ensure_scope_repair_available(root: &Path) -> Result<()> {
    let checked = (|| -> Result<()> {
        let path = root.join(PENDING_COLLECTION);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "修复屏障集合不是常规目录"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        ensure!(
            std::fs::read_dir(path)?.next().transpose()?.is_none(),
            "修复屏障集合非空"
        );
        Ok(())
    })();
    checked.map_err(|error| error.context(GraphScopeRepairPending))
}

impl MemoryStore {
    /// 显式只读计划：targets 必须已经列全双向引用闭包和每条记录版本；不自动增补
    /// 隐藏记录或把发现的其他来源算作同项目批准，不迁移全库、不运行模型。
    pub fn graph_plan_legacy_project_repair(
        &self,
        management: &dyn GraphManagementAuthority,
        owner: &dyn GraphScopeRepairAuthority,
        expected_revision: u64,
        targets: &[GraphRecordTarget],
        project_id: &str,
    ) -> Result<GraphScopeRepairPlan> {
        let _guard = self.write_lock.lock();
        Ok(self
            .prepare_repair_selection(management, owner, expected_revision, targets, project_id)?
            .plan)
    }

    pub fn graph_resolve_legacy_project(
        &self,
        management: &dyn GraphManagementAuthority,
        owner: &dyn GraphScopeRepairAuthority,
        plan: GraphScopeRepairPlan,
        confirmed: bool,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        self.graph_resolve_legacy_project_checked(
            management,
            owner,
            plan,
            confirmed,
            now_ms,
            &|_| Ok(()),
        )
    }

    /// Core 的必需完成审计也必须在最后清屏障之前确认；回调不得重入 Memory/Graph。
    pub(super) fn graph_resolve_legacy_project_checked(
        &self,
        management: &dyn GraphManagementAuthority,
        owner: &dyn GraphScopeRepairAuthority,
        plan: GraphScopeRepairPlan,
        confirmed: bool,
        now_ms: u64,
        before_clear: &dyn Fn(&GraphCommitReceipt) -> Result<()>,
    ) -> Result<GraphCommitReceipt> {
        ensure!(
            confirmed,
            "须明确确认全部目标记录及全部来源版本的项目归属修复"
        );
        ensure!(
            now_ms > 0
                && plan.fingerprint.len() == 64
                && plan
                    .fingerprint
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit()),
            "修复时间或计划摘要无效"
        );
        let _guard = self.write_lock.lock();
        let selection = self.prepare_repair_selection(
            management,
            owner,
            plan.expected_revision,
            &plan.targets,
            &plan.project_id,
        )?;
        if plan.fingerprint != selection.plan.fingerprint
            || plan.source_versions != selection.plan.source_versions
        {
            return Err(GraphConflict.into());
        }
        let updated_at = i64::try_from(now_ms)
            .ok()
            .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
            .context("修复时间无效")?
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut prepared_sources = BTreeMap::new();
        for (id, verified) in &selection.sources {
            let mut next = verified.current.clone();
            next.project_id = Some(plan.project_id.clone());
            next.version = next
                .version_label()
                .checked_add(1)
                .context("记忆版本耗尽")?;
            next.updated_at = updated_at.clone();
            // 复用原完整链/预算前置门禁；仅在屏障之前调用，之后不重入 ensure。
            let _prepared =
                self.prepare_history_locked(Some(&verified.current), &next, "updated")?;
            let mut rows = Vec::new();
            if verified.history.is_empty() {
                rows.push(MemoryHistoryRow::from_entry(&verified.current, "created"));
            }
            rows.push(MemoryHistoryRow::from_entry(&next, "updated"));
            let mut full = verified.history.clone();
            full.extend(rows.iter().cloned());
            next.validate_history_rows(&full)?;
            let mut history_bytes = verified.history_bytes.clone();
            for row in &rows {
                serde_json::to_writer(&mut history_bytes, row)?;
                history_bytes.push(b'\n');
            }
            ensure!(
                history_bytes.len() <= super::super::commit::MAX_MEMORY_HISTORY_BYTES,
                "修复历史超过完整读取硬上限"
            );
            prepared_sources.insert(
                id.clone(),
                PreparedSource {
                    next,
                    rows,
                    history_bytes,
                    expected_bytes: verified.history_bytes.len() as u64,
                },
            );
        }
        let hash_changes = self.prepare_repair_hash_changes(&selection, &prepared_sources)?;
        // 屏障及图都固定到规范根；后续来源写入不再经输入路径别名解析。
        let repair_db = crate::fsdb::FsDb::open(&selection.root)?;
        let mut changes = Vec::new();
        for (id, previous) in &selection.records {
            let mut value = previous.clone();
            let meta = value.meta_mut();
            ensure!(now_ms >= meta.recorded_at_ms, "修复记录时间不能倒退");
            meta.revision = meta.revision.checked_add(1).context("图记录版本耗尽")?;
            meta.recorded_at_ms = now_ms;
            meta.domain.location = GraphLocation::Project {
                project_id: plan.project_id.clone(),
            };
            if let GraphRecord::Source(source) = &mut value {
                source.entry = prepared_sources[id].next.clone();
                source.extraction = advance_extraction(&source.extraction)?;
            } else {
                advance_evidence(&mut value, &selection.snapshot)?;
            }
            changes.push(GraphChange {
                expected_revision: previous.meta().revision,
                value,
            });
        }
        let change_id = uuid::Uuid::new_v4().to_string();
        let expected_receipt = GraphCommitReceipt {
            change_id: change_id.clone(),
            revision: plan
                .expected_revision
                .checked_add(1)
                .context("图版本耗尽")?,
            records_changed: changes.len(),
        };
        // pending 不含正文/冻结凭据；原内容和旧域证据始终留在原历史和不可变图日志。
        let pending_bytes = serde_json::to_vec(&serde_json::json!({
            "schemaVersion":1, "state":"needs_verification", "changeId":change_id,
            "expectedGraphRevision":plan.expected_revision, "plan":selection.plan, "recordedAtMs":now_ms,
        }))?;
        ensure!(
            pending_bytes.len() <= MAX_SOURCE_BYTES,
            "修复屏障超过写入硬上限"
        );
        let started = Cell::new(false);
        let mut guard = RepairGuard {
            memory: self,
            graph: &selection.graph,
            started: &started,
            confirmed: false,
        };
        let check = || check_owners(management, owner, &selection);
        let result = selection.graph.commit_legacy_project_repair(
            GraphChangeSet {
                id: change_id,
                expected_revision: plan.expected_revision,
                recorded_at_ms: now_ms,
                reason:
                    "显式确认旧项目归属；只补已批准项目身份，保留正文/冻结来源/引用闭包及全部旧版本"
                        .into(),
                changes,
                migration: None,
            },
            &RepairOwner {
                records: &selection.records,
                prepared_sources: &prepared_sources,
                project_id: &plan.project_id,
            },
            &mut || {
                check()?;
                repair_barrier(&selection.root, RepairBarrier::BeforePending)?;
                started.set(true);
                create_pending(&selection.root, &pending_bytes)?;
                repair_barrier(&selection.root, RepairBarrier::AfterPending)?;
                for (id, prepared) in &prepared_sources {
                    check()?;
                    repair_barrier(&selection.root, RepairBarrier::BeforeHistory)?;
                    repair_db.append_lines_durable_bounded(
                        super::super::HISTORY,
                        id,
                        &prepared.rows,
                        prepared.expected_bytes,
                        super::super::commit::MAX_MEMORY_HISTORY_BYTES,
                    )?;
                    repair_barrier(&selection.root, RepairBarrier::AfterHistory)?;
                    check()?;
                    repair_barrier(&selection.root, RepairBarrier::BeforeEntry)?;
                    repair_db.put_durable_checked(
                        super::super::ENTRIES,
                        id,
                        &prepared.next,
                        &check,
                    )?;
                    repair_barrier(&selection.root, RepairBarrier::AfterEntry)?;
                }
                // 内容、标签、ID 不变，词项和向量索引无需改动；去重键须显式换完整新域。
                for change in &hash_changes {
                    ensure!(
                        read_hash(&selection.root, &change.key)? == change.previous,
                        "修复去重键已变化"
                    );
                    match &change.next {
                        Some(id) => {
                            repair_db.put_durable(super::super::HASH_INDEX, &change.key, id)?
                        }
                        None => repair_db.delete_durable(super::super::HASH_INDEX, &change.key)?,
                    }
                }
                check()?;
                repair_barrier(&selection.root, RepairBarrier::BeforeGraph)
            },
            &mut || {
                repair_barrier(&selection.root, RepairBarrier::AfterGraph)?;
                check()?;
                for (id, prepared) in &prepared_sources {
                    let current = read_memory_entry(&selection.root, super::super::ENTRIES, id)?
                        .context("修复来源发布后消失")?;
                    ensure!(
                        serde_json::to_vec(&current)? == serde_json::to_vec(&prepared.next)?,
                        "修复来源发布后完整复核失败"
                    );
                    ensure!(
                        read_memory_entry(&selection.root, super::super::TOMBSTONES, id)?.is_none(),
                        "修复来源出现遗忘墓碑"
                    );
                    let history = super::store::read_bytes(
                        &selection
                            .root
                            .join(super::super::HISTORY)
                            .join(format!("{id}.jsonl")),
                        super::super::commit::MAX_MEMORY_HISTORY_BYTES,
                    )?
                    .context("修复来源历史消失")?;
                    ensure!(
                        history == prepared.history_bytes,
                        "修复来源完整历史复核失败"
                    );
                }
                for change in &hash_changes {
                    ensure!(
                        read_hash(&selection.root, &change.key)? == change.next,
                        "修复去重键复核失败"
                    );
                }
                before_clear(&expected_receipt)?;
                check()?;
                repair_barrier(&selection.root, RepairBarrier::BeforeClear)?;
                clear_pending_last(&selection.root, &pending_bytes)
            },
            &|| started.get(),
        );
        match result {
            Ok(receipt) => {
                guard.confirmed = true;
                Ok(receipt)
            }
            Err(error) if started.get() => Err(error
                .context(crate::memory::MemoryCommitUnconfirmed)
                .context(GraphScopeRepairUnconfirmed)),
            Err(error) => Err(error),
        }
    }

    fn prepare_repair_selection(
        &self,
        management: &dyn GraphManagementAuthority,
        owner: &dyn GraphScopeRepairAuthority,
        expected_revision: u64,
        targets: &[GraphRecordTarget],
        project_id: &str,
    ) -> Result<RepairSelection> {
        self.ensure_content_available()?;
        ensure!(cfg!(unix), "当前平台缺少耐久项目归属修复后端");
        super::model::domain_key(project_id)?;
        ensure!(
            !targets.is_empty() && targets.len() <= MAX_CHANGE_RECORDS,
            "修复须有完整的 1..256 条明确目标"
        );
        let root = self.db.root().canonicalize()?;
        validate_memory_directories(&root)?;
        let graph = MemoryGraphStore::open_for_operation(&root)?;
        let snapshot = graph.edit_snapshot(expected_revision)?;
        snapshot.validate()?;
        ensure!(
            snapshot
                .migration
                .as_ref()
                .is_none_or(|migration| migration.state != GraphMigrationState::Running),
            "须先显式暂停旧来源迁移再修复归属"
        );
        let mut records = BTreeMap::new();
        for target in targets {
            super::model::reference(&target.id)?;
            ensure!(!records.contains_key(&target.id), "修复目标重复");
            let record = snapshot.record(&target.id).ok_or(GraphAccessDenied)?;
            if !management.can_read_domain(&record.meta().domain)? {
                return Err(GraphAccessDenied.into());
            }
            owner
                .check_target_project(target, &record, project_id)
                .map_err(|_| GraphScopeRepairDenied)?;
            let domain = repaired_domain(&record.meta().domain, project_id)?;
            if !management.can_read_domain(&domain)? {
                return Err(GraphAccessDenied.into());
            }
            if target.expected_revision != record.meta().revision {
                return Err(GraphConflict.into());
            }
            records.insert(target.id.clone(), record);
        }
        ensure_exact_closure(&snapshot, &records.keys().cloned().collect())?;
        // 严格全量读取只用于本次去重/碰撞前置核验，不将其他材料迁移或纳入计划。
        let entries = crate::fsdb::FsDb::open(&root)?
            .list_strict_bounded::<MemoryEntry>(
                super::super::ENTRIES,
                MAX_SOURCE_BYTES,
                MAX_GRAPH_RECORDS,
                MAX_GRAPH_BYTES,
            )
            .map_err(|_| anyhow::anyhow!("修复去重输入不完整或超过硬上限；拒绝部分核验"))?;
        let mut all_entries = BTreeMap::new();
        for (key, entry) in entries {
            ensure!(
                key == entry.id && crate::fsdb::sanitize(&key) == key,
                "记忆来源存储键与身份不符"
            );
            GraphDomain::from_legacy(&entry).validate()?;
            all_entries.insert(key, entry);
        }
        let mut sources = BTreeMap::new();
        let mut history_total = 0usize;
        for record in records.values() {
            let GraphRecord::Source(source) = record else {
                continue;
            };
            ensure!(
                source.meta.status == GraphStatus::Active
                    && !matches!(source.extraction, GraphExtractionState::Running { .. }),
                "遗忘或正在抽取的来源不能修复归属"
            );
            let current = all_entries
                .get(&source.meta.id)
                .ok_or(GraphAccessDenied)?
                .clone();
            let current_domain = GraphDomain::from_legacy(&current);
            if current_domain != source.meta.domain
                || !management.can_read_domain(&current_domain)?
            {
                return Err(GraphAccessDenied.into());
            }
            owner
                .check_current_source(source, &current)
                .map_err(|_| GraphScopeRepairDenied)?;
            if current.version_label() != source.entry_version() {
                return Err(GraphConflict.into());
            }
            ensure!(
                current.scope == "project"
                    && current.project_id.is_none()
                    && same_source_content(&current, &source.entry)
                    && current.created_at == source.entry.created_at,
                "原来源版本、正文、完整归属或冻结身份已变化"
            );
            ensure!(
                !current.is_learning() || current.learning_source_scope.is_some(),
                "旧学习来源缺少冻结身份，不能由项目修复补发"
            );
            ensure!(
                read_memory_entry(&root, super::super::TOMBSTONES, &current.id)?.is_none(),
                "原来源已存在遗忘墓碑"
            );
            let history_bytes = super::store::read_bytes(
                &root
                    .join(super::super::HISTORY)
                    .join(format!("{}.jsonl", current.id)),
                super::super::commit::MAX_MEMORY_HISTORY_BYTES,
            )?
            .unwrap_or_default();
            history_total = history_total
                .checked_add(history_bytes.len())
                .context("修复历史预算溢出")?;
            ensure!(
                history_total <= MAX_GRAPH_BYTES,
                "修复来源历史超过单次完整核验硬上限"
            );
            let history = decode_history(&current, &history_bytes)?;
            owner
                .check_current_source(source, &current)
                .map_err(|_| GraphScopeRepairDenied)?;
            sources.insert(
                current.id.clone(),
                VerifiedSource {
                    source: source.clone(),
                    current,
                    history,
                    history_bytes,
                },
            );
        }
        ensure!(!sources.is_empty(), "项目归属修复必须包含完整原来源");
        // 历史定位也逐条核对原版本正文；不把旧图 quote 或连通性当作证据。
        for record in records.values() {
            for evidence in record.evidence() {
                check_original_evidence(evidence, &sources)?;
            }
        }
        let legacy_links =
            check_legacy_link_closure(&root, &snapshot, &records.keys().cloned().collect())?;
        let targets: Vec<_> = records
            .values()
            .map(|record| GraphRecordTarget {
                id: record.meta().id.clone(),
                expected_revision: record.meta().revision,
            })
            .collect();
        let source_versions = sources
            .values()
            .map(|source| GraphScopeRepairSourceVersion {
                id: source.current.id.clone(),
                expected_version: source.current.version_label(),
            })
            .collect();
        let mut fingerprint = Sha256::new();
        fingerprint.update(serde_json::to_vec(&(
            1u16,
            expected_revision,
            project_id,
            &targets,
        ))?);
        fingerprint.update(legacy_links.as_bytes());
        for record in records.values() {
            fingerprint.update(serde_json::to_vec(record)?);
            fingerprint.update(b"\n");
        }
        for source in sources.values() {
            fingerprint.update(serde_json::to_vec(&source.current)?);
            fingerprint.update(b"\n");
            fingerprint.update(&source.history_bytes);
            fingerprint.update(b"\n");
        }
        let plan = GraphScopeRepairPlan {
            expected_revision,
            project_id: project_id.into(),
            targets,
            source_versions,
            fingerprint: format!("{:x}", fingerprint.finalize()),
        };
        let selection = RepairSelection {
            graph,
            snapshot,
            records,
            sources,
            plan,
            root,
        };
        // 计划也先检查完整目标域内容碰撞；执行阶段会再准备精确键写入及历史容量。
        check_content_collisions(&selection, &all_entries)?;
        Ok(selection)
    }

    fn prepare_repair_hash_changes(
        &self,
        selection: &RepairSelection,
        sources: &BTreeMap<String, PreparedSource>,
    ) -> Result<Vec<HashChange>> {
        let mut writes = BTreeMap::new();
        for (id, source) in &selection.sources {
            let next = &sources[id].next;
            let old_hash = entry_hash(&source.current)?;
            let new_hash = entry_hash(next)?;
            ensure!(old_hash != new_hash, "修复前后去重键碰撞");
            let old_owner = read_hash(&selection.root, &old_hash)?;
            ensure!(
                old_owner.as_deref().is_none_or(|owner| owner == id),
                "旧域去重键身份冲突"
            );
            if old_owner.as_deref() == Some(id) {
                insert_hash_change(&mut writes, old_hash, None)?;
            }
            let legacy = super::super::render::content_hash(
                &source.current.title,
                &source.current.body,
                source.current.group_id.as_deref(),
            );
            if read_hash(&selection.root, &legacy)?.as_deref() == Some(id) {
                insert_hash_change(&mut writes, legacy, None)?;
            }
            ensure!(
                read_hash(&selection.root, &new_hash)?
                    .as_deref()
                    .is_none_or(|owner| owner == id),
                "目标域去重键已占用，须先显式处理碰撞"
            );
            insert_hash_change(&mut writes, new_hash, Some(id.clone()))?;
        }
        writes
            .into_iter()
            .map(|(key, next)| {
                Ok(HashChange {
                    previous: read_hash(&selection.root, &key)?,
                    key,
                    next,
                })
            })
            .collect()
    }
}

struct RepairGuard<'a> {
    memory: &'a MemoryStore,
    graph: &'a MemoryGraphStore,
    started: &'a Cell<bool>,
    confirmed: bool,
}
impl Drop for RepairGuard<'_> {
    fn drop(&mut self) {
        if self.started.get() && !self.confirmed {
            self.memory.admission_closed.store(true, Ordering::Release);
            self.graph.close_scope_repair_admission();
        }
    }
}

struct RepairOwner<'a> {
    records: &'a BTreeMap<String, GraphRecord>,
    prepared_sources: &'a BTreeMap<String, PreparedSource>,
    project_id: &'a str,
}
impl GraphMutationAuthority for RepairOwner<'_> {
    fn check_change(&self, previous: Option<&GraphRecord>, next: &GraphRecord) -> Result<()> {
        let original = self
            .records
            .get(&next.meta().id)
            .context("修复不能增补未批准记录")?;
        ensure!(
            previous.is_some_and(|value| value.meta() == original.meta())
                && next.meta().domain == repaired_domain(&original.meta().domain, self.project_id)?,
            "修复偏离原记录及批准映射"
        );
        if let GraphRecord::Source(source) = next {
            ensure!(
                serde_json::to_vec(&source.entry)?
                    == serde_json::to_vec(&self.prepared_sources[&source.meta.id].next)?,
                "修复来源偏离完整核验的原文档"
            );
        }
        Ok(())
    }
}

fn check_owners(
    management: &dyn GraphManagementAuthority,
    owner: &dyn GraphScopeRepairAuthority,
    selection: &RepairSelection,
) -> Result<()> {
    for target in &selection.plan.targets {
        let record = &selection.records[&target.id];
        if !management.can_read_domain(&record.meta().domain)?
            || !management.can_read_domain(&repaired_domain(
                &record.meta().domain,
                &selection.plan.project_id,
            )?)?
        {
            return Err(GraphAccessDenied.into());
        }
        owner
            .check_target_project(target, record, &selection.plan.project_id)
            .map_err(|_| GraphScopeRepairDenied)?;
    }
    for source in selection.sources.values() {
        owner
            .check_current_source(&source.source, &source.current)
            .map_err(|_| GraphScopeRepairDenied)?;
    }
    Ok(())
}

fn repaired_domain(old: &GraphDomain, project_id: &str) -> Result<GraphDomain> {
    ensure!(
        matches!(&old.location, GraphLocation::LegacyUnresolved { original_scope } if original_scope == "project"),
        "只能显式修复缺少项目身份的旧 project，不能搬移其他域、未知 scope 或 session"
    );
    let mut domain = old.clone();
    domain.location = GraphLocation::Project {
        project_id: project_id.into(),
    };
    domain.validate()?;
    Ok(domain)
}

fn references(record: &GraphRecord) -> BTreeSet<String> {
    let mut refs: BTreeSet<_> = record
        .evidence()
        .iter()
        .map(|evidence| evidence.source_id.clone())
        .collect();
    match record {
        GraphRecord::Assertion(assertion) => {
            refs.insert(assertion.subject.clone());
            if let AssertionObject::Entity { entity_id } = &assertion.object {
                refs.insert(entity_id.clone());
            }
        }
        GraphRecord::Relation(relation) => {
            for endpoint in [&relation.from, &relation.to] {
                refs.insert(match endpoint {
                    GraphNodeRef::Source(id)
                    | GraphNodeRef::Entity(id)
                    | GraphNodeRef::Assertion(id) => id.clone(),
                });
            }
        }
        _ => (),
    }
    refs
}

fn ensure_exact_closure(snapshot: &GraphSnapshot, ids: &BTreeSet<String>) -> Result<()> {
    ensure!(
        !ids.is_empty() && ids.len() <= MAX_CHANGE_RECORDS,
        "修复引用闭包超过 256 条或为空"
    );
    for record in snapshot
        .sources
        .values()
        .cloned()
        .map(GraphRecord::Source)
        .chain(snapshot.entities.values().cloned().map(GraphRecord::Entity))
        .chain(
            snapshot
                .assertions
                .values()
                .cloned()
                .map(GraphRecord::Assertion),
        )
        .chain(
            snapshot
                .relations
                .values()
                .cloned()
                .map(GraphRecord::Relation),
        )
    {
        let included = ids.contains(&record.meta().id);
        let refs = references(&record);
        ensure!(
            !included || refs.iter().all(|id| ids.contains(id)),
            "修复缺少完整出向引用闭包；须明确批准全部目标"
        );
        ensure!(
            included || refs.is_disjoint(ids),
            "修复缺少完整入向引用闭包；须明确批准全部目标"
        );
    }
    Ok(())
}

fn decode_history(entry: &MemoryEntry, bytes: &[u8]) -> Result<Vec<MemoryHistoryRow>> {
    ensure!(
        bytes.is_empty() || bytes.ends_with(b"\n"),
        "修复来源历史含未完成尾行"
    );
    let rows = std::str::from_utf8(bytes)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect::<Result<Vec<MemoryHistoryRow>>>()?;
    entry.validate_history_rows(&rows)?;
    ensure!(
        rows.first()
            .is_none_or(|row| row.version == 1 && row.change == "created"),
        "修复须核验从 v1 开始的完整原历史链；不能补写缺失的旧版本"
    );
    ensure!(
        rows.last().is_none_or(|row| row.change != "forgotten"),
        "修复来源历史仍处于遗忘终态"
    );
    Ok(rows)
}

fn check_original_evidence(
    evidence: &GraphEvidence,
    sources: &BTreeMap<String, VerifiedSource>,
) -> Result<()> {
    let verified = sources
        .get(&evidence.source_id)
        .context("修复证据缺少明确批准的来源")?;
    let original = if evidence.source_version == verified.current.version_label() {
        match evidence.field {
            SourceField::Title => &verified.current.title,
            SourceField::Body => &verified.current.body,
        }
    } else {
        let row = verified
            .history
            .iter()
            .find(|row| row.version == evidence.source_version && row.is_content_version())
            .context("修复证据缺少可核验原历史版本")?;
        match evidence.field {
            SourceField::Title => &row.title,
            SourceField::Body => &row.body,
        }
    };
    ensure!(
        original.get(evidence.start_byte..evidence.end_byte) == Some(evidence.quote.as_str()),
        "修复证据与原版本正文不符"
    );
    Ok(())
}

fn entry_hash(entry: &MemoryEntry) -> Result<String> {
    super::super::render::graph_content_hash_for_entry(
        &entry.title,
        &entry.body,
        &GraphDomain::from_legacy(entry),
        entry.learning_source_scope.as_ref(),
        entry.source_ref.as_deref(),
    )
}

fn check_content_collisions(
    selection: &RepairSelection,
    all: &BTreeMap<String, MemoryEntry>,
) -> Result<()> {
    let mut future = BTreeMap::new();
    for source in selection.sources.values() {
        let mut next = source.current.clone();
        next.project_id = Some(selection.plan.project_id.clone());
        ensure!(
            future.insert(entry_hash(&next)?, next.id).is_none(),
            "本次多来源修复将产生同域同内容碰撞"
        );
    }
    for (id, entry) in all {
        if selection.sources.contains_key(id) {
            continue;
        }
        ensure!(
            !future.contains_key(&entry_hash(entry)?),
            "目标项目已有同域同内容记忆，不能合并或接管去重键"
        );
    }
    Ok(())
}

fn insert_hash_change(
    writes: &mut BTreeMap<String, Option<String>>,
    key: String,
    next: Option<String>,
) -> Result<()> {
    if let Some(previous) = writes.get(&key) {
        ensure!(previous == &next, "修复前后去重键相互碰撞");
    }
    writes.insert(key, next);
    Ok(())
}

fn read_hash(root: &Path, key: &str) -> Result<Option<String>> {
    let bytes = super::store::read_bytes(
        &root
            .join(super::super::HASH_INDEX)
            .join(format!("{key}.json")),
        4096,
    )?;
    bytes
        .map(|bytes| Ok(serde_json::from_slice::<String>(&bytes)?))
        .transpose()
}
fn read_memory_entry(root: &Path, collection: &str, id: &str) -> Result<Option<MemoryEntry>> {
    ensure!(crate::fsdb::sanitize(id) == id, "修复来源文件键无效");
    let bytes = super::store::read_bytes(
        &root.join(collection).join(format!("{id}.json")),
        MAX_SOURCE_BYTES,
    )?;
    bytes
        .map(|bytes| Ok(serde_json::from_slice::<MemoryEntry>(&bytes)?))
        .transpose()
}
fn validate_memory_directories(root: &Path) -> Result<()> {
    for relative in [
        "memory",
        super::super::ENTRIES,
        super::super::HISTORY,
        super::super::TOMBSTONES,
        super::super::HASH_INDEX,
        super::super::LINKS,
    ] {
        match std::fs::symlink_metadata(root.join(relative)) {
            Ok(metadata) => ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "修复来源集合不可为链接或非常规目录"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// 未接纳的旧弱边也不能在改域后静默断开或获得新可见性。只检查，不创建图关系；
/// 凡触及本次来源的旧边，双端及已接纳关系都必须已经在操作者明确批准的闭包内。
fn check_legacy_link_closure(
    root: &Path,
    snapshot: &GraphSnapshot,
    selected: &BTreeSet<String>,
) -> Result<String> {
    let checked = (|| -> Result<String> {
        let directory = root.join(super::super::LINKS);
        let paths = match std::fs::read_dir(&directory) {
            Ok(paths) => paths,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(format!("{:x}", Sha256::digest(b"")))
            }
            Err(error) => return Err(error.into()),
        };
        let mut files = BTreeSet::new();
        for path in paths {
            let path = path?;
            if path
                .path()
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                ensure!(
                    path.file_type()?.is_file() && files.len() < MAX_GRAPH_RECORDS,
                    "旧材料关系文件无效或过多"
                );
                files.insert(path.path());
            }
        }
        let mut total = 0usize;
        let mut rows = 0usize;
        let mut fingerprint = Sha256::new();
        for path in files {
            let bytes =
                super::store::read_bytes(&path, MAX_SOURCE_BYTES)?.context("旧材料关系消失")?;
            total = total
                .checked_add(bytes.len())
                .context("旧材料关系字节预算溢出")?;
            ensure!(
                total <= MAX_GRAPH_BYTES && (bytes.is_empty() || bytes.ends_with(b"\n")),
                "旧材料关系超过硬上限或含未完成行"
            );
            let key = path
                .file_stem()
                .and_then(|key| key.to_str())
                .context("旧材料关系文件键无效")?;
            for line in std::str::from_utf8(&bytes)?.lines() {
                rows += 1;
                ensure!(rows <= MAX_GRAPH_RECORDS * 4, "旧材料关系行数超限");
                let link: serde_json::Value = serde_json::from_str(line)?;
                let from = link
                    .get("from")
                    .and_then(|value| value.as_str())
                    .context("旧材料关系缺少起点")?;
                let to = link
                    .get("to")
                    .and_then(|value| value.as_str())
                    .context("旧材料关系缺少终点")?;
                if !selected.contains(from) && !selected.contains(to) {
                    continue;
                }
                ensure!(
                    from == key
                        && selected.contains(from)
                        && selected.contains(to)
                        && snapshot.sources.contains_key(from)
                        && snapshot.sources.contains_key(to),
                    "旧材料关系闭包不完整"
                );
                let kind = match link.get("relation").and_then(|value| value.as_str()) {
                    Some("derived_from" | "derives-from" | "derived-from") => {
                        GraphRelationKind::DerivedFrom
                    }
                    Some("contradicts") => GraphRelationKind::Contradicts,
                    Some("supersedes") => GraphRelationKind::Supersedes,
                    Some("supports") => GraphRelationKind::Supports,
                    Some("related") => GraphRelationKind::Related,
                    _ => anyhow::bail!("旧材料关系类型尚未接纳"),
                };
                ensure!(
                    snapshot.relations.values().any(|relation| selected
                        .contains(&relation.meta.id)
                        && relation.kind == kind
                        && relation.from == GraphNodeRef::Source(from.into())
                        && relation.to == GraphNodeRef::Source(to.into())),
                    "旧材料关系尚未由显式来源接纳服务处理"
                );
                fingerprint.update(key.as_bytes());
                fingerprint.update(b"\n");
                fingerprint.update(line.as_bytes());
                fingerprint.update(b"\n");
            }
        }
        Ok(format!("{:x}", fingerprint.finalize()))
    })();
    // 不把另一私域坏行的路径/端点/行数装入当前范围的错误文本。
    checked
        .map_err(|_| anyhow::anyhow!("旧材料引用未完整核验/接纳；须先显式接纳并批准全部引用目标"))
}

fn advance_extraction(state: &GraphExtractionState) -> Result<GraphExtractionState> {
    let mut next = state.clone();
    match &mut next {
        GraphExtractionState::Pending => (),
        GraphExtractionState::Complete { source_version, .. }
        | GraphExtractionState::Failed { source_version, .. } => {
            *source_version = source_version.checked_add(1).context("抽取来源版本耗尽")?
        }
        GraphExtractionState::Running { .. } => anyhow::bail!("正在抽取的来源不能修复归属"),
    }
    Ok(next)
}
fn advance_evidence(record: &mut GraphRecord, snapshot: &GraphSnapshot) -> Result<()> {
    let evidence = match record {
        GraphRecord::Entity(entity) => &mut entity.evidence,
        GraphRecord::Assertion(assertion) => &mut assertion.evidence,
        GraphRecord::Relation(relation) => &mut relation.evidence,
        GraphRecord::Source(_) => return Ok(()),
    };
    for evidence in evidence {
        if snapshot
            .sources
            .get(&evidence.source_id)
            .is_some_and(|source| evidence.source_version == source.entry_version())
        {
            evidence.source_version = evidence
                .source_version
                .checked_add(1)
                .context("证据来源版本耗尽")?;
        }
    }
    Ok(())
}

/// 私有提交内核也核对唯一许可的形状；allow_repair 不是任意改域/upsert 开关。
pub(super) fn validate_repair_changes(
    snapshot: &GraphSnapshot,
    changes: &GraphChangeSet,
) -> Result<()> {
    ensure!(changes.migration.is_none(), "项目归属修复不能夹带迁移状态");
    let ids: BTreeSet<_> = changes
        .changes
        .iter()
        .map(|change| change.value.meta().id.clone())
        .collect();
    ensure!(ids.len() == changes.changes.len(), "项目归属修复目标重复");
    ensure_exact_closure(snapshot, &ids)?;
    let mut projects = BTreeSet::new();
    let mut source_count = 0usize;
    for change in &changes.changes {
        let previous = snapshot
            .record(&change.value.meta().id)
            .context("项目归属修复不能创建记录")?;
        let GraphLocation::Project { project_id } = &change.value.meta().domain.location else {
            anyhow::bail!("修复只能显式绑定项目")
        };
        projects.insert(project_id);
        let mut expected = previous.clone();
        let meta = expected.meta_mut();
        meta.domain = repaired_domain(&meta.domain, project_id)?;
        meta.revision = meta.revision.checked_add(1).context("图记录版本耗尽")?;
        meta.recorded_at_ms = changes.recorded_at_ms;
        if let GraphRecord::Source(old) = &mut expected {
            let GraphRecord::Source(new) = &change.value else {
                anyhow::bail!("修复不能更换记录类型")
            };
            source_count += 1;
            ensure!(
                old.entry.scope == "project"
                    && old.entry.project_id.is_none()
                    && old.meta.status == GraphStatus::Active,
                "只能修复未遗忘且缺项目身份的原 project 来源"
            );
            let mut projected = old.entry.clone();
            projected.project_id = Some(project_id.clone());
            projected.version = projected
                .version_label()
                .checked_add(1)
                .context("记忆版本耗尽")?;
            ensure!(
                same_source_content(&projected, &new.entry)
                    && new.entry.version == projected.version
                    && new.entry.created_at == old.entry.created_at
                    && (!old.entry.is_learning() || old.entry.learning_source_scope.is_some()),
                "修复不得改变原文、其他归属轴、候选引用或学习冻结身份"
            );
            // 统计/向量可能比旧图副本新；实际 owner 另核对完整当前 Memory 文档。
            old.entry = new.entry.clone();
            old.extraction = advance_extraction(&old.extraction)?;
        } else {
            advance_evidence(&mut expected, snapshot)?;
        }
        ensure!(
            serde_json::to_vec(&expected)? == serde_json::to_vec(&change.value)?,
            "修复夹带了归属/版本延续以外的图修改"
        );
    }
    ensure!(
        projects.len() == 1 && source_count > 0,
        "修复必须明确确认同一目标项目及全部原来源"
    );
    Ok(())
}

fn create_pending(root: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(not(unix))]
    {
        let _ = (root, bytes);
        anyhow::bail!("当前平台缺少耐久修复屏障后端");
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let directory = root.join(PENDING_COLLECTION);
        match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.into()),
        }
        ensure_scope_repair_available(root)?;
        std::fs::File::open(root)?.sync_all()?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join(PENDING_FILE))?;
        // 任何错误都不删除屏障，原来源只有在下列同步全成功后才开始写入。
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::File::open(&directory)?.sync_all()?;
        std::fs::File::open(root)?.sync_all()?;
        Ok(())
    }
}

fn clear_pending_last(root: &Path, expected: &[u8]) -> Result<()> {
    let directory = root.join(PENDING_COLLECTION);
    let mut entries = std::fs::read_dir(&directory)?;
    let entry = entries
        .next()
        .transpose()?
        .context("修复屏障已消失，不能确认")?;
    ensure!(
        entry.file_name() == PENDING_FILE && entries.next().transpose()?.is_none(),
        "修复屏障集合已变化"
    );
    ensure!(
        super::store::read_bytes(&directory.join(PENDING_FILE), MAX_SOURCE_BYTES)?.as_deref()
            == Some(expected),
        "修复屏障内容已变化"
    );
    // POSIX unlink 是最后一个可失败操作：错误保留 pending；成功之后没有可能失败的
    // fsync/写入。刻意不承诺删除耐久性，崩溃可能使 pending 再现（只会多闭闩）。
    // 不采用 delete_durable：unlink 后 fsync 失败会留下“错误但屏障已无”的危险窗口。
    repair_barrier(root, RepairBarrier::ClearPending)?;
    std::fs::remove_file(directory.join(PENDING_FILE))?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RepairBarrier {
    BeforePending,
    AfterPending,
    BeforeHistory,
    AfterHistory,
    BeforeEntry,
    AfterEntry,
    BeforeGraph,
    AfterGraph,
    BeforeClear,
    ClearPending,
}

#[cfg(test)]
static REPAIR_FAILURES: std::sync::OnceLock<parking_lot::Mutex<BTreeMap<PathBuf, RepairBarrier>>> =
    std::sync::OnceLock::new();

fn repair_barrier(root: &Path, point: RepairBarrier) -> Result<()> {
    #[cfg(test)]
    if REPAIR_FAILURES
        .get_or_init(parking_lot::Mutex::default)
        .lock()
        .get(root)
        == Some(&point)
    {
        anyhow::bail!("隔离项目归属修复边界中断");
    }
    let _ = (root, point);
    Ok(())
}

#[cfg(test)]
#[cfg(unix)]
pub(super) fn fail_repair_at(root: &Path, point: RepairBarrier) {
    REPAIR_FAILURES
        .get_or_init(parking_lot::Mutex::default)
        .lock()
        .insert(root.canonicalize().unwrap(), point);
}
