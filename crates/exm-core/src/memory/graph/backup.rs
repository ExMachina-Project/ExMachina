//! 有权限的引用闭包备份；导入只创建全新的隔离目录，不覆盖正在使用的数据根。
use super::*;
use crate::memory::{MemoryEntry, MemoryHistoryRow, MemoryStore};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const BACKUP_VERSION: u16 = 1;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphBackup {
    pub format: String,
    pub backup_version: u16,
    pub id: String,
    pub exported_at_ms: u64,
    pub origin_revision: u64,
    pub records: Vec<GraphRecord>,
    pub source_history: BTreeMap<String, Vec<MemoryHistoryRow>>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GraphBackupEnvelope {
    payload: GraphBackup,
    sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphDomainMapping {
    pub from: GraphDomain,
    pub into: GraphDomain,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphImportReceipt {
    pub directory: PathBuf,
    pub backup_id: String,
    pub graph_revision: u64,
    pub records: usize,
}

impl GraphBackup {
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let payload = serde_json::to_vec(self)?;
        ensure!(payload.len() <= MAX_GRAPH_BYTES - 256, "图备份超过硬上限");
        Ok(serde_json::to_vec(&GraphBackupEnvelope {
            payload: self.clone(),
            sha256: format!("{:x}", Sha256::digest(payload)),
        })?)
    }
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_GRAPH_BYTES, "图备份超过读取硬上限");
        let envelope: GraphBackupEnvelope =
            serde_json::from_slice(bytes).context("图备份格式损坏、未知字段或重复字段")?;
        let bytes = serde_json::to_vec(&envelope.payload)?;
        ensure!(
            envelope.sha256 == format!("{:x}", Sha256::digest(bytes)),
            "图备份摘要不符；摘要不等于来源可信证明"
        );
        envelope.payload.validate()?;
        Ok(envelope.payload)
    }
    pub fn domains(&self) -> Vec<GraphDomain> {
        self.records
            .iter()
            .map(|record| record.meta().domain.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
    fn snapshot(&self) -> Result<GraphSnapshot> {
        let mut snapshot = GraphSnapshot {
            revision: 1,
            change_id: Some(self.id.clone()),
            applied_changes: BTreeSet::from([self.id.clone()]),
            ..GraphSnapshot::default()
        };
        let mut ids = BTreeSet::new();
        for record in &self.records {
            ensure!(ids.insert(record.meta().id.clone()), "图备份记录ID重复");
            match record {
                GraphRecord::Source(value) => {
                    snapshot
                        .sources
                        .insert(value.meta.id.clone(), value.clone());
                }
                GraphRecord::Entity(value) => {
                    snapshot
                        .entities
                        .insert(value.meta.id.clone(), value.clone());
                }
                GraphRecord::Assertion(value) => {
                    snapshot
                        .assertions
                        .insert(value.meta.id.clone(), value.clone());
                }
                GraphRecord::Relation(value) => {
                    snapshot
                        .relations
                        .insert(value.meta.id.clone(), value.clone());
                }
            }
        }
        snapshot.validate()?;
        Ok(snapshot)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.format == "exmachina-memory-graph" && self.backup_version == BACKUP_VERSION,
            "未知图备份格式；只读保留原文件，禁止降级覆盖"
        );
        super::model::reference(&self.id)?;
        ensure!(
            self.exported_at_ms > 0
                && self.origin_revision > 0
                && self.records.len() <= MAX_GRAPH_RECORDS,
            "备份时间/版本/数量无效"
        );
        let snapshot = self.snapshot()?;
        ensure!(
            self.source_history.len() <= snapshot.sources.len(),
            "备份含不在引用闭包的来源历史"
        );
        for id in self.source_history.keys() {
            ensure!(snapshot.sources.contains_key(id), "历史来源不在备份内");
        }
        for (id, source) in &snapshot.sources {
            let rows = self
                .source_history
                .get(id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            source.entry.validate_history_rows(rows)?;
            ensure!(
                (source.meta.status == GraphStatus::Forgotten)
                    == rows.last().is_some_and(|row| row.change == "forgotten"),
                "备份来源状态与遗忘历史不一致"
            );
        }
        for record in &self.records {
            for evidence in record.evidence() {
                let source = &snapshot.sources[&evidence.source_id];
                if evidence.source_version == source.entry_version() {
                    continue;
                }
                let row = self
                    .source_history
                    .get(&evidence.source_id)
                    .into_iter()
                    .flatten()
                    .find(|row| row.version == evidence.source_version)
                    .context("旧证据缺少原版本内容")?;
                let field = match evidence.field {
                    SourceField::Title => &row.title,
                    SourceField::Body => &row.body,
                };
                ensure!(
                    field.get(evidence.start_byte..evidence.end_byte)
                        == Some(evidence.quote.as_str()),
                    "旧证据与历史原文定位不符"
                );
            }
        }
        Ok(())
    }

    /// 每个原域都须显式映射，且新域相同或更窄。备份的自述/摘要不能授予权限。
    /// 调用者必须事先批准映射；这个方法不把from里的声明当本机既有执行授权。
    pub fn restore_isolated(
        &self,
        destination: &Path,
        mappings: &[GraphDomainMapping],
    ) -> Result<GraphImportReceipt> {
        self.validate()?;
        ensure!(mappings.len() <= MAX_GRAPH_RECORDS, "导入映射超限");
        let mut mapping = BTreeMap::new();
        for value in mappings {
            value.from.validate()?;
            value.into.validate()?;
            ensure!(
                value.into.can_reference(&value.from),
                "图导入映射不能扩大来源权限"
            );
            ensure!(
                mapping
                    .insert(value.from.clone(), value.into.clone())
                    .is_none(),
                "重复导入域映射"
            );
        }
        let required: BTreeSet<_> = self.domains().into_iter().collect();
        ensure!(
            mapping.keys().cloned().collect::<BTreeSet<_>>() == required,
            "必须明确且恰好批准每个原权限域的映射"
        );
        let parent = destination
            .parent()
            .context("导入目标需要明确父目录")?
            .canonicalize()?;
        let name = destination.file_name().context("不能覆盖数据根或根目录")?;
        ensure!(name != "." && name != "..", "隔离目录名无效");
        let destination = parent.join(name);
        ensure!(
            !destination.try_exists()? && std::fs::symlink_metadata(&destination).is_err(),
            "隔离导入目标必须不存在，不能覆盖生产或已有目录"
        );
        let staged = parent.join(format!(".graph-import-{}", uuid::Uuid::new_v4()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&staged)?;
        }
        #[cfg(not(unix))]
        {
            let _ = staged;
            anyhow::bail!("当前平台未接隔离图导入耐久后端");
        }
        #[cfg(unix)]
        {
            let result = (|| -> Result<GraphImportReceipt> {
                let mut backup = self.clone();
                for record in &mut backup.records {
                    let new_domain = mapping
                        .get(&record.meta().domain)
                        .context("导入映射缺失")?
                        .clone();
                    record.meta_mut().domain = new_domain.clone();
                    if let GraphRecord::Source(source) = record {
                        source.entry.group_id = new_domain.group_id.clone();
                        source.entry.agent_id = new_domain.agent_id.clone();
                        match &new_domain.location {
                            GraphLocation::Global => {
                                source.entry.scope = "global".into();
                                source.entry.project_id = None;
                            }
                            GraphLocation::Project { project_id } => {
                                source.entry.scope = "project".into();
                                source.entry.project_id = Some(project_id.clone());
                            }
                            GraphLocation::Session {
                                session_id,
                                project_id,
                            } => {
                                source.entry.scope = "session".into();
                                source.entry.session_id = Some(session_id.clone());
                                source.entry.project_id = project_id.clone();
                            }
                            GraphLocation::LegacyUnresolved { original_scope } => {
                                source.entry.scope = original_scope.clone()
                            }
                        }
                    }
                }
                backup.validate()?;
                let memory = MemoryStore::open(&staged)?;
                let mut content_hashes = BTreeSet::new();
                for record in &backup.records {
                    let GraphRecord::Source(source) = record else {
                        continue;
                    };
                    let collection = if source.meta.status == GraphStatus::Forgotten {
                        crate::memory::TOMBSTONES
                    } else {
                        crate::memory::ENTRIES
                    };
                    memory
                        .db
                        .put_durable(collection, &source.entry.id, &source.entry)?;
                    if source.meta.status != GraphStatus::Forgotten {
                        let hash = crate::memory::render::graph_content_hash_for_entry(
                            &source.entry.title,
                            &source.entry.body,
                            &source.meta.domain,
                            source.entry.learning_source_scope.as_ref(),
                            source.entry.source_ref.as_deref(),
                        )?;
                        ensure!(
                            content_hashes.insert(hash.clone()),
                            "备份中有同域同内容的重复来源，须显式处理，不能重建有歧义去重索引"
                        );
                        memory.db.put_durable(
                            crate::memory::HASH_INDEX,
                            &hash,
                            &serde_json::json!(source.entry.id),
                        )?;
                    }
                    for row in backup
                        .source_history
                        .get(&source.entry.id)
                        .into_iter()
                        .flatten()
                    {
                        memory
                            .db
                            .append_line(crate::memory::HISTORY, &source.entry.id, row)?;
                    }
                }
                memory.reindex()?;
                let graph = MemoryGraphStore::open(&staged)?;
                // 材料关联兼容投影直接读取这份权威快照；不重写LINKS作为第三份
                // 可写事实源，forgotten关系也不能因旧文件缺失/重建而变回active。
                let receipt = graph.restore_empty_snapshot(
                    backup.snapshot()?,
                    &backup.id,
                    backup.exported_at_ms,
                )?;
                drop(graph);
                drop(memory);
                sync_tree(&staged)?;
                promote_new_directory(&staged, &destination)?;
                std::fs::File::open(&parent)?
                    .sync_all()
                    .map_err(|error| anyhow::Error::from(error).context(GraphCommitUnconfirmed))?;
                Ok(GraphImportReceipt {
                    directory: destination.clone(),
                    backup_id: self.id.clone(),
                    graph_revision: receipt.revision,
                    records: self.records.len(),
                })
            })();
            result.with_context(|| {
                format!(
                    "隔离图导入未报告完成；保留暂存证据 {} 与可能已发布的 {}，显式核验，不自动重试",
                    staged.display(),
                    destination.display()
                )
            })
        }
    }
}

impl MemoryStore {
    /// 显式管理备份，和Agent/知识库检索分离；每条记录与每个支持/反驳来源都过滤。
    pub fn graph_export(
        &self,
        authority: &dyn GraphManagementAuthority,
        now_ms: u64,
    ) -> Result<GraphBackup> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let state = graph.inner.state.lock();
        MemoryGraphStore::ensure_readable(&state)?;
        ensure!(
            state.snapshot.revision > 0,
            "没有已提交图；旧条目仍可使用原JSONL导出"
        );
        let mut sources = BTreeMap::new();
        let mut history = BTreeMap::new();
        let mut total_payload_bytes = 0usize;
        for source in state.snapshot.sources.values() {
            if !authority.can_read_domain(&source.meta.domain)? {
                continue;
            }
            let active = self.get_entry_verified_locked(&source.entry.id)?;
            let (entry, status) = if let Some(entry) = active {
                (entry, GraphStatus::Active)
            } else if let Some(entry) = self
                .db
                .get::<MemoryEntry>(crate::memory::TOMBSTONES, &source.entry.id)?
            {
                (entry, GraphStatus::Forgotten)
            } else {
                continue;
            };
            if GraphDomain::from_legacy(&entry) != source.meta.domain {
                continue;
            }
            let mut current = source.clone();
            if current.entry_version() != entry.version_label() {
                current.extraction = GraphExtractionState::Pending;
            }
            current.entry = entry;
            current.meta.status = status;
            current.validate()?;
            add_size(
                &mut total_payload_bytes,
                serde_json::to_vec(&current)?.len(),
            )?;
            let rows = self.history_locked(&current.entry.id)?;
            if !rows.is_empty() {
                add_size(&mut total_payload_bytes, serde_json::to_vec(&rows)?.len())?;
                history.insert(current.entry.id.clone(), rows);
            }
            sources.insert(current.entry.id.clone(), current);
        }
        let filter = |record: &mut GraphRecord| {
            let evidence = match record {
                GraphRecord::Entity(e) => &mut e.evidence,
                GraphRecord::Assertion(a) => &mut a.evidence,
                GraphRecord::Relation(r) => &mut r.evidence,
                GraphRecord::Source(_) => return,
            };
            evidence.retain(|e| sources.contains_key(&e.source_id));
        };
        // 旧图可能只给断言增加了S2而未维护实体支持。过滤掉无权限的S1后，
        // 仅由已授权当前原文定位到的S2补引用闭包，不放宽无来源实体。
        let mut endpoint_support: BTreeMap<String, Vec<GraphEvidence>> = BTreeMap::new();
        for assertion in state.snapshot.assertions.values() {
            if matches!(
                assertion.meta.status,
                GraphStatus::Forgotten | GraphStatus::Pending | GraphStatus::Superseded
            ) || !authority.can_read_domain(&assertion.meta.domain)?
            {
                continue;
            }
            for id in std::iter::once(&assertion.subject).chain(match &assertion.object {
                AssertionObject::Entity { entity_id } => Some(entity_id),
                AssertionObject::Literal { .. } => None,
            }) {
                let Some(entity) = state.snapshot.entities.get(id) else {
                    continue;
                };
                if matches!(
                    entity.meta.status,
                    GraphStatus::Forgotten | GraphStatus::Pending | GraphStatus::Superseded
                ) || !authority.can_read_domain(&entity.meta.domain)?
                {
                    continue;
                }
                for evidence in &assertion.evidence {
                    if !entity.is_located_by(evidence)
                        || !sources.get(&evidence.source_id).is_some_and(|source| {
                            source.meta.status == GraphStatus::Active
                                && source.entry_version() == evidence.source_version
                        })
                        || evidence.validate(&sources).is_err()
                    {
                        continue;
                    }
                    let supports = endpoint_support.entry(id.clone()).or_default();
                    if !supports.contains(evidence) && supports.len() < MAX_EVIDENCE_PER_RECORD {
                        supports.push(evidence.clone());
                    }
                }
            }
        }
        let mut entities = BTreeMap::new();
        let mut assertions = BTreeMap::new();
        let mut relations = BTreeMap::new();
        for value in state.snapshot.entities.values() {
            if !authority.can_read_domain(&value.meta.domain)? {
                continue;
            }
            let mut record = GraphRecord::Entity(value.clone());
            filter(&mut record);
            let GraphRecord::Entity(mut entity) = record else {
                unreachable!()
            };
            if !entity
                .evidence
                .iter()
                .any(|e| e.stance == EvidenceStance::Supports)
            {
                for support in endpoint_support.get(&entity.meta.id).into_iter().flatten() {
                    if !entity.evidence.contains(support) {
                        entity.evidence.push(support.clone());
                    }
                }
                ensure!(
                    entity.evidence.len() <= MAX_EVIDENCE_PER_RECORD,
                    "备份端点支持闭包超限，不能静默丢弃事实"
                );
                entity.aliases.retain(|alias| {
                    entity
                        .evidence
                        .iter()
                        .any(|e| e.stance == EvidenceStance::Supports && e.quote.contains(alias))
                });
            }
            if entity
                .evidence
                .iter()
                .any(|e| e.stance == EvidenceStance::Supports)
            {
                add_size(&mut total_payload_bytes, serde_json::to_vec(&entity)?.len())?;
                entities.insert(entity.meta.id.clone(), entity);
            }
        }
        for value in state.snapshot.assertions.values() {
            if !authority.can_read_domain(&value.meta.domain)?
                || !entities.contains_key(&value.subject)
                || matches!(&value.object, AssertionObject::Entity { entity_id } if !entities.contains_key(entity_id))
            {
                continue;
            }
            let mut record = GraphRecord::Assertion(value.clone());
            filter(&mut record);
            let GraphRecord::Assertion(mut assertion) = record else {
                unreachable!()
            };
            if !assertion
                .evidence
                .iter()
                .any(|e| e.stance == EvidenceStance::Supports)
            {
                continue;
            }
            if assertion.meta.status == GraphStatus::Disputed
                && !assertion.meta.protected
                && !assertion
                    .evidence
                    .iter()
                    .any(|e| e.stance == EvidenceStance::Refutes)
            {
                assertion.meta.status = GraphStatus::Active;
            }
            add_size(
                &mut total_payload_bytes,
                serde_json::to_vec(&assertion)?.len(),
            )?;
            assertions.insert(assertion.meta.id.clone(), assertion);
        }
        let exists = |reference: &GraphNodeRef| match reference {
            GraphNodeRef::Source(id) => sources.contains_key(id),
            GraphNodeRef::Entity(id) => entities.contains_key(id),
            GraphNodeRef::Assertion(id) => assertions.contains_key(id),
        };
        for value in state.snapshot.relations.values() {
            if !authority.can_read_domain(&value.meta.domain)?
                || !exists(&value.from)
                || !exists(&value.to)
            {
                continue;
            }
            let mut record = GraphRecord::Relation(value.clone());
            filter(&mut record);
            let GraphRecord::Relation(mut relation) = record else {
                unreachable!()
            };
            if relation.kind == GraphRelationKind::Supersedes
                && relation.meta.status == GraphStatus::Active
                && !relation
                    .evidence
                    .iter()
                    .any(|e| e.stance == EvidenceStance::Supports)
            {
                // 私有支持被过滤后，公开反驳不能单独继承全局active裁决，也不能
                // 借备份校验失败泄漏另一个范围是否存在支持。
                relation.meta.status = GraphStatus::Pending;
            }
            if !relation.evidence.is_empty() {
                add_size(
                    &mut total_payload_bytes,
                    serde_json::to_vec(&relation)?.len(),
                )?;
                relations.insert(relation.meta.id.clone(), relation);
            }
        }
        let records = sources
            .into_values()
            .map(GraphRecord::Source)
            .chain(entities.into_values().map(GraphRecord::Entity))
            .chain(assertions.into_values().map(GraphRecord::Assertion))
            .chain(relations.into_values().map(GraphRecord::Relation))
            .collect();
        let backup = GraphBackup {
            format: "exmachina-memory-graph".into(),
            backup_version: BACKUP_VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            exported_at_ms: now_ms,
            origin_revision: state.snapshot.revision,
            records,
            source_history: history,
        };
        backup.validate()?;
        Ok(backup)
    }

    pub fn graph_check_export_delivery(
        &self,
        backup: &GraphBackup,
        authority: &dyn GraphManagementAuthority,
    ) -> Result<()> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let state = graph.inner.state.lock();
        MemoryGraphStore::ensure_readable(&state)?;
        ensure!(
            state.snapshot.revision == backup.origin_revision,
            "备份准备后图已变化；不交付旧备份或自动重新导出"
        );
        for record in &backup.records {
            if !authority.can_read_domain(&record.meta().domain)? {
                return Err(GraphAccessDenied.into());
            }
            if let GraphRecord::Source(source) = record {
                let (entry, forgotten) = match self.get_entry_verified_locked(&source.entry.id)? {
                    Some(entry) => (entry, false),
                    None => (
                        self.db
                            .get::<MemoryEntry>(crate::memory::TOMBSTONES, &source.entry.id)?
                            .ok_or(GraphAccessDenied)?,
                        true,
                    ),
                };
                if !authority.can_read_domain(&GraphDomain::from_legacy(&entry))?
                    || !super::legacy::same_source_content(&entry, &source.entry)
                    || forgotten != (source.meta.status == GraphStatus::Forgotten)
                {
                    return Err(GraphAccessDenied.into());
                }
            }
        }
        Ok(())
    }
}

fn add_size(total: &mut usize, bytes: usize) -> Result<()> {
    *total = total.saturating_add(bytes);
    ensure!(
        *total <= MAX_GRAPH_BYTES - 128 * 1024,
        "图备份引用闭包超过单次硬上限；不静默截断备份"
    );
    Ok(())
}

#[cfg(unix)]
fn sync_tree(path: &Path) -> Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else {
            ensure!(kind.is_file(), "隔离导入暂存包含非常规文件");
            std::fs::File::open(entry.path())?.sync_all()?;
        }
    }
    std::fs::File::open(path)?.sync_all()?;
    Ok(())
}
#[cfg(target_os = "linux")]
fn promote_new_directory(from: &Path, into: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let into = std::ffi::CString::new(into.as_os_str().as_bytes())?;
    // RENAME_NOREPLACE防止预检之后其他进程创建的目标被覆盖；不回落可覆盖的rename。
    let status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            into.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
#[cfg(all(unix, not(target_os = "linux")))]
fn promote_new_directory(_: &Path, _: &Path) -> Result<()> {
    anyhow::bail!("当前平台未接不可覆盖的隔离目录发布后端")
}
