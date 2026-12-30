//! 管理纠错的共享服务；Gateway/CLI只翻译闭合命令，不获得任意图记录写接口。
use super::*;
use crate::memory::MemoryStore;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 三面交互的共同精度边界；下一版也必须可由 JSON 客户端确切确认，不截断 u64。
const REPAIR_MAX_EXACT_REVISION: u64 = 9_007_199_254_740_991;

struct PinnedRepairTarget {
    revision: u64,
    record_digest: String,
}
/// 不可反序列化，不接客户端提供的“授权指纹”；冻结摘要来自本机当前已提交原记录。
struct TrustedRepairOwner<'a> {
    core: &'a crate::Core,
    management: &'a dyn GraphManagementAuthority,
    workspace: String,
    project_id: String,
    approved: BTreeMap<String, PinnedRepairTarget>,
}
impl TrustedRepairOwner<'_> {
    fn check_project(&self) -> Result<()> {
        ensure!(self.core.config().memory_enabled, GraphScopeRepairDenied);
        let pinned = crate::workspace::pinned(&self.workspace)?;
        ensure!(
            pinned.to_str() == Some(self.workspace.as_str())
                && project_key(&self.workspace)? == self.project_id,
            GraphScopeRepairDenied
        );
        Ok(())
    }
    fn check_record(&self, record: &GraphRecord) -> Result<()> {
        self.check_project()?;
        let Some(pinned) = self.approved.get(&record.meta().id) else {
            return Err(GraphScopeRepairDenied.into());
        };
        ensure!(
            pinned.revision == record.meta().revision
                && pinned.record_digest == crate::context_pruning::digest(record)?,
            GraphScopeRepairDenied
        );
        let mut next = record.meta().domain.clone();
        next.location = GraphLocation::Project {
            project_id: self.project_id.clone(),
        };
        if !self.management.can_read_domain(&record.meta().domain)?
            || !self.management.can_read_domain(&next)?
        {
            return Err(GraphAccessDenied.into());
        }
        Ok(())
    }
}
impl GraphScopeRepairAuthority for TrustedRepairOwner<'_> {
    fn check_target_project(
        &self,
        target: &GraphRecordTarget,
        previous: &GraphRecord,
        project_id: &str,
    ) -> Result<()> {
        ensure!(
            project_id == self.project_id
                && target.id == previous.meta().id
                && target.expected_revision == previous.meta().revision,
            GraphScopeRepairDenied
        );
        self.check_record(previous)
    }
    fn check_current_source(
        &self,
        previous: &SourceDocument,
        current: &crate::memory::MemoryEntry,
    ) -> Result<()> {
        self.check_record(&GraphRecord::Source(previous.clone()))?;
        ensure!(
            current.version_label() > 0
                && current.version_label() < REPAIR_MAX_EXACT_REVISION
                && current.id == previous.entry.id
                && current.source_ref == previous.entry.source_ref
                && current.learning_source_scope == previous.entry.learning_source_scope,
            GraphScopeRepairDenied
        );
        if current.is_learning() {
            let Some(binding) = &current.learning_source_scope else {
                return Err(GraphScopeRepairDenied.into());
            };
            let Some(candidate) = current
                .source_ref
                .as_deref()
                .and_then(|value| value.strip_prefix("learning-candidate:"))
            else {
                return Err(GraphScopeRepairDenied.into());
            };
            super::model::reference(candidate)?;
            let registry = self.core.registry();
            // 仅调用原 Store/登记的只读来源核验；不重入 Memory 公开服务或模型调度。
            let source = crate::skill_selection::check_source_in_registry(
                &self.core.store,
                &registry,
                binding,
            )?;
            ensure!(
                source.workspace.as_deref() == Some(self.workspace.as_str()),
                GraphScopeRepairDenied
            );
            let mut projected = current.clone();
            projected.project_id = Some(self.project_id.clone());
            ensure!(
                crate::skill_selection::visible_memory_in_session(
                    &self.core.store,
                    &registry,
                    &projected,
                    &source.id,
                    current.agent_id.as_deref().unwrap_or_default()
                )?,
                GraphScopeRepairDenied
            );
        }
        Ok(())
    }
}

impl crate::Core {
    /// HTTP/CLI 仅在操作者显式批准 workspace + 完整 targets/版本后调用。workspace
    /// 必须已经是可信绝对规范根；不调用 cwd、workspace::current、侧栏或激活组补值。
    /// 管理可读只是额外限制，不能代替 approved_targets 中逐记录的明确映射。
    pub fn memory_graph_scope_repair_owner<'a>(
        &'a self,
        management: &'a dyn GraphManagementAuthority,
        workspace: &str,
        expected_revision: u64,
        approved_targets: &[GraphRecordTarget],
    ) -> Result<impl GraphScopeRepairAuthority + 'a> {
        ensure!(
            self.config().memory_enabled && cfg!(unix),
            GraphScopeRepairAuthorityRequired
        );
        super::model::text(workspace, 4096)?;
        let root = crate::workspace::pinned(workspace)?;
        let workspace = root.to_str().ok_or(GraphScopeRepairDenied)?.to_owned();
        let project_id = project_key(&workspace)?;
        ensure!(
            expected_revision > 0
                && expected_revision < REPAIR_MAX_EXACT_REVISION
                && !approved_targets.is_empty()
                && approved_targets.len() <= MAX_CHANGE_RECORDS,
            "修复图版本或明确目标数量超过交互硬上限"
        );
        let _memory_guard = self.memory.write_lock.lock();
        self.memory.ensure_content_available()?;
        let graph = MemoryGraphStore::open_for_operation(&self.memory.dir)
            .map_err(|error| error.context(GraphCommitUnconfirmed))?;
        let snapshot = graph.edit_snapshot(expected_revision)?;
        let mut approved = BTreeMap::new();
        for target in approved_targets {
            super::model::reference(&target.id)?;
            ensure!(
                target.expected_revision > 0
                    && target.expected_revision < REPAIR_MAX_EXACT_REVISION
                    && !approved.contains_key(&target.id),
                "修复目标重复或版本超过交互硬上限"
            );
            let record = snapshot.record(&target.id).ok_or(GraphAccessDenied)?;
            if !management.can_read_domain(&record.meta().domain)? {
                return Err(GraphAccessDenied.into());
            }
            if target.expected_revision != record.meta().revision {
                return Err(GraphConflict.into());
            }
            ensure!(
                matches!(&record.meta().domain.location, GraphLocation::LegacyUnresolved { original_scope } if original_scope == "project"),
                "目标不是缺少项目身份的旧 project"
            );
            let mut next = record.meta().domain.clone();
            next.location = GraphLocation::Project {
                project_id: project_id.clone(),
            };
            if !management.can_read_domain(&next)? {
                return Err(GraphAccessDenied.into());
            }
            if let GraphRecord::Source(source) = &record {
                ensure!(
                    source.entry_version() < REPAIR_MAX_EXACT_REVISION,
                    "来源版本超过可明确确认的交互硬上限"
                );
            }
            approved.insert(
                target.id.clone(),
                PinnedRepairTarget {
                    revision: target.expected_revision,
                    record_digest: crate::context_pruning::digest(&record)?,
                },
            );
        }
        Ok(TrustedRepairOwner {
            core: self,
            management,
            workspace,
            project_id,
            approved,
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("当前冻结的管理范围内不存在该记录或所需来源")]
pub struct GraphAccessDenied;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GraphEditCommand {
    SetStatus {
        target: GraphRecordTarget,
        status: GraphStatus,
    },
    ReviseEntity {
        target: GraphRecordTarget,
        label: String,
        aliases: Vec<String>,
    },
    ReviseAssertion {
        target: GraphRecordTarget,
        predicate: String,
        object: AssertionObject,
        valid_time: Option<GraphValidTime>,
        evidence: Vec<GraphEvidence>,
    },
    Merge {
        from: GraphRecordTarget,
        into: GraphRecordTarget,
    },
    Split {
        from: GraphRecordTarget,
        new_id: String,
        label: String,
        evidence: Vec<GraphEvidence>,
        assertions: Vec<GraphRecordTarget>,
    },
    AddRelation {
        kind: GraphRelationKind,
        from: GraphNodeRef,
        to: GraphNodeRef,
        evidence: Vec<GraphEvidence>,
    },
    Undo {
        change_id: String,
    },
    ResolveLegacyProject {
        targets: Vec<GraphRecordTarget>,
        project_id: String,
        source_versions: Vec<GraphScopeRepairSourceVersion>,
        plan_fingerprint: String,
        confirmed: bool,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphEditRequest {
    pub expected_revision: u64,
    pub command: GraphEditCommand,
}

#[derive(Debug, thiserror::Error)]
#[error("图变更已提交但完成审计未确认；显式重读，不回滚或重放原变更")]
pub struct GraphManagementAuditUnconfirmed {
    pub receipt: GraphCommitReceipt,
}

impl GraphEditCommand {
    pub fn action_key(&self) -> &'static str {
        match self {
            Self::SetStatus { .. } => "set_status",
            Self::ReviseEntity { .. } => "revise_entity",
            Self::ReviseAssertion { .. } => "revise_assertion",
            Self::Merge { .. } => "merge",
            Self::Split { .. } => "split",
            Self::AddRelation { .. } => "add_relation",
            Self::Undo { .. } => "undo",
            Self::ResolveLegacyProject { .. } => "resolve_legacy_project",
        }
    }
}

impl crate::Core {
    /// 管理只读查询也走同一审计边界；不记录搜索正文、种子ID或不可见计数。
    pub fn memory_graph_query(
        &self,
        authority: &dyn GraphManagementAuthority,
        target: &str,
        query: &GraphQuery,
    ) -> Result<GraphManagementRead> {
        super::model::text(target, 256)?;
        query.validate()?;
        ensure!(self.config().memory_enabled, "文件模式不查询图");
        let operation_id = uuid::Uuid::new_v4().to_string();
        let audit = |stage: &str| {
            self.store.audit_dispatch("memory-graph-management", &serde_json::json!({
            "kind":"memory.graph.query","operationId":operation_id,"target":target,"stage":stage,
            "maxHops":query.limits.max_hops,"maxNodes":query.limits.max_nodes,"maxEdges":query.limits.max_edges,
            "includeInactive":query.include_inactive,"actorKind":"management_operator",
        }))
        };
        audit("pending")?;
        let result = (|| {
            let availability = MemoryGraphStore::open_for_operation(&self.config().data_dir)?
                .management_availability()?;
            let graph = if matches!(&availability, GraphAvailability::Ready { .. }) {
                Some(self.memory.graph_query_management(authority, query)?)
            } else {
                None
            };
            Ok(GraphManagementRead {
                availability,
                graph,
            })
        })();
        match result {
            Ok(value) => {
                audit("prepared_for_delivery")?;
                Ok(value)
            }
            Err(error) => {
                let _ = audit("not_delivered");
                Err(error)
            }
        }
    }

    pub fn memory_graph_processing_status(
        &self,
        authority: &dyn GraphManagementAuthority,
        target: &str,
    ) -> Result<GraphProcessingCounts> {
        super::model::text(target, 256)?;
        ensure!(self.config().memory_enabled, "文件模式不查询图构建状态");
        let operation_id = uuid::Uuid::new_v4().to_string();
        let audit = |stage: &str| {
            self.store.audit_dispatch("memory-graph-management", &serde_json::json!({
            "kind":"memory.graph.status","operationId":operation_id,"target":target,"stage":stage,"actorKind":"management_operator",
        }))
        };
        audit("pending")?;
        match self.memory.graph_processing_counts(authority) {
            Ok(counts) => {
                audit("prepared_for_delivery")?;
                Ok(counts)
            }
            Err(error) => {
                let _ = audit("not_delivered");
                Err(error)
            }
        }
    }

    pub fn memory_graph_source_detail(
        &self,
        authority: &dyn GraphManagementAuthority,
        target: &str,
        source_id: &str,
        source_version: u64,
    ) -> Result<GraphSourceDetail> {
        super::model::text(target, 256)?;
        super::model::reference(source_id)?;
        ensure!(
            self.config().memory_enabled && source_version > 0,
            "来源详情模式或版本无效"
        );
        let operation_id = uuid::Uuid::new_v4().to_string();
        let audit = |stage: &str| {
            self.store.audit_dispatch("memory-graph-management", &serde_json::json!({
            "kind":"memory.graph.source","operationId":operation_id,"target":target,"stage":stage,"actorKind":"management_operator",
        }))
        };
        audit("pending")?;
        match self
            .memory
            .graph_source_detail(authority, source_id, source_version)
        {
            Ok(detail) => {
                audit("prepared_for_delivery")?;
                // 与备份交付相同：审计等待后再核原版本/当前来源及权限，不把重新读取
                // 得到的新正文悄悄替换进这一次详情响应。
                if let Err(error) = self.memory.graph_check_source_delivery(&detail, authority) {
                    let _ = audit("not_delivered");
                    return Err(error);
                }
                Ok(detail)
            }
            Err(error) => {
                let _ = audit(if error.is::<GraphAccessDenied>() {
                    "denied"
                } else {
                    "not_delivered"
                });
                Err(error)
            }
        }
    }

    /// 已鉴权管理入口共用必需审计；不记录正文/证据/凭据，也不把审计成功当事实提交。
    pub fn memory_graph_edit(
        &self,
        authority: &dyn GraphManagementAuthority,
        target: &str,
        request: GraphEditRequest,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        self.memory_graph_edit_inner(authority, None, target, request, now_ms)
    }

    /// HTTP/CLI 宿主仅在固定可信项目身份及逐目标映射后调用本入口；普通管理登录
    /// 继续走 memory_graph_edit，不能仅因可读 legacy-unresolved 就获得项目授权。
    pub fn memory_graph_edit_with_scope_repair_authority(
        &self,
        authority: &dyn GraphManagementAuthority,
        repair: &dyn GraphScopeRepairAuthority,
        target: &str,
        request: GraphEditRequest,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        self.memory_graph_edit_inner(authority, Some(repair), target, request, now_ms)
    }

    pub fn memory_graph_plan_legacy_project_repair(
        &self,
        authority: &dyn GraphManagementAuthority,
        repair: &dyn GraphScopeRepairAuthority,
        target: &str,
        expected_revision: u64,
        targets: &[GraphRecordTarget],
        project_id: &str,
    ) -> Result<GraphScopeRepairPlan> {
        super::model::text(target, 256)?;
        ensure!(self.config().memory_enabled, "文件模式不能修复图来源归属");
        let operation_id = uuid::Uuid::new_v4().to_string();
        let audit = |stage: &str| {
            self.store.audit_dispatch("memory-graph-management", &serde_json::json!({
            "kind":"memory.graph.scope_repair.plan", "operationId":operation_id, "target":target,
            "expectedRevision":expected_revision, "stage":stage, "actorKind":"management_operator",
        }))
        };
        audit("pending")?;
        let result = self.memory.graph_plan_legacy_project_repair(
            authority,
            repair,
            expected_revision,
            targets,
            project_id,
        );
        match result {
            Ok(plan) => {
                audit("prepared_for_delivery")?;
                let current = self.memory.graph_plan_legacy_project_repair(
                    authority,
                    repair,
                    expected_revision,
                    targets,
                    project_id,
                )?;
                ensure!(
                    crate::context_pruning::digest(&current)?
                        == crate::context_pruning::digest(&plan)?,
                    GraphConflict
                );
                Ok(plan)
            }
            Err(error) => {
                let _ = audit("not_delivered");
                Err(error)
            }
        }
    }

    fn memory_graph_edit_inner(
        &self,
        authority: &dyn GraphManagementAuthority,
        repair: Option<&dyn GraphScopeRepairAuthority>,
        target: &str,
        request: GraphEditRequest,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        super::model::text(target, 256)?;
        if matches!(
            &request.command,
            GraphEditCommand::ResolveLegacyProject { .. }
        ) {
            ensure!(self.config().memory_enabled, "文件模式不能修复图来源归属");
        }
        let operation_id = uuid::Uuid::new_v4().to_string();
        let audit = |stage: &str, receipt: Option<&GraphCommitReceipt>| {
            self.store.audit_dispatch("memory-graph-management", &serde_json::json!({
            "kind":"memory.graph.edit","operationId":operation_id,"target":target,"action":request.command.action_key(),
            "expectedRevision":request.expected_revision,"stage":stage,"receipt":receipt,"atMs":now_ms,"actorKind":"management_operator",
        }))
        };
        audit("pending", None)?;
        let is_scope_repair = matches!(
            &request.command,
            GraphEditCommand::ResolveLegacyProject { .. }
        );
        let result = if let GraphEditCommand::ResolveLegacyProject {
            targets,
            project_id,
            source_versions,
            plan_fingerprint,
            confirmed,
        } = &request.command
        {
            match repair {
                Some(repair) => self.memory.graph_resolve_legacy_project_checked(
                    authority,
                    repair,
                    GraphScopeRepairPlan {
                        expected_revision: request.expected_revision,
                        targets: targets.clone(),
                        project_id: project_id.clone(),
                        source_versions: source_versions.clone(),
                        fingerprint: plan_fingerprint.clone(),
                    },
                    *confirmed,
                    now_ms,
                    &|receipt| audit("committed", Some(receipt)),
                ),
                None => Err(GraphScopeRepairAuthorityRequired.into()),
            }
        } else {
            self.memory.graph_apply_management_edit_inner(
                authority,
                repair,
                request.clone(),
                now_ms,
            )
        };
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(error) => {
                let stage = if error.is::<GraphCommitUnconfirmed>()
                    || error.is::<GraphScopeRepairUnconfirmed>()
                {
                    "commit_unconfirmed"
                } else if error.is::<GraphAccessDenied>()
                    || error.is::<GraphScopeRepairDenied>()
                    || error.is::<GraphScopeRepairAuthorityRequired>()
                {
                    "denied"
                } else if error.is::<GraphConflict>() {
                    "conflict"
                } else {
                    "rejected_or_unavailable"
                };
                let _ = audit(stage, None);
                return Err(error);
            }
        };
        if !is_scope_repair && audit("committed", Some(&receipt)).is_err() {
            return Err(GraphManagementAuditUnconfirmed { receipt }.into());
        }
        Ok(receipt)
    }

    pub fn memory_graph_export(
        &self,
        authority: &dyn GraphManagementAuthority,
        target: &str,
        now_ms: u64,
    ) -> Result<Vec<u8>> {
        super::model::text(target, 256)?;
        let operation_id = uuid::Uuid::new_v4().to_string();
        let audit = |stage: &str| {
            self.store.audit_dispatch("memory-graph-management", &serde_json::json!({
            "kind":"memory.graph.export","operationId":operation_id,"target":target,"stage":stage,"atMs":now_ms,"actorKind":"management_operator",
        }))
        };
        audit("pending")?;
        let result = self.memory.graph_export(authority, now_ms);
        match result {
            Ok(backup) => {
                let bytes = backup.to_bytes()?;
                audit("prepared_for_delivery")?;
                // 审计/序列化等待之后再次核对当前来源/范围与图版本；失权不交付正文。
                if let Err(error) = self.memory.graph_check_export_delivery(&backup, authority) {
                    let _ = audit("not_delivered");
                    return Err(error);
                }
                Ok(bytes)
            }
            Err(error) => {
                let _ = audit("not_delivered");
                Err(error)
            }
        }
    }
}

impl MemoryStore {
    pub(crate) fn graph_check_source_delivery(
        &self,
        prepared: &GraphSourceDetail,
        authority: &dyn GraphManagementAuthority,
    ) -> Result<()> {
        let current =
            self.graph_source_detail(authority, &prepared.source_id, prepared.source_version)?;
        ensure!(
            &current == prepared,
            "来源详情准备后原版本或当前状态已变化；不交付旧响应或自动改取新材料"
        );
        Ok(())
    }

    /// 原版本材料详情不使用Agent投影，也不把图中旧副本当作当前读取权限。
    pub fn graph_source_detail(
        &self,
        authority: &dyn GraphManagementAuthority,
        source_id: &str,
        source_version: u64,
    ) -> Result<GraphSourceDetail> {
        let _guard = self.write_lock.lock();
        super::model::reference(source_id)?;
        self.ensure_content_available()?;
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let state = graph.inner.state.lock();
        MemoryGraphStore::ensure_readable(&state)?;
        let source = state
            .snapshot
            .sources
            .get(source_id)
            .ok_or(GraphAccessDenied)?;
        if !authority.can_read_domain(&source.meta.domain)? {
            return Err(GraphAccessDenied.into());
        }
        let (current, forgotten) = match self.get_entry_verified_locked(source_id)? {
            Some(entry) => (entry, false),
            None => (
                self.db
                    .get::<crate::memory::MemoryEntry>(crate::memory::TOMBSTONES, source_id)?
                    .ok_or(GraphAccessDenied)?,
                true,
            ),
        };
        let current_domain = GraphDomain::from_legacy(&current);
        if current_domain != source.meta.domain
            || !authority.can_read_domain(&current_domain)?
            || source_version == 0
            || source_version > current.version_label()
        {
            return Err(GraphAccessDenied.into());
        }
        let current_version = current.version_label();
        let detail = if source_version == current_version {
            GraphSourceDetail::from_entry(
                source_id,
                source_version,
                current_version,
                forgotten,
                &current,
            )?
        } else {
            let row = self
                .history_locked(source_id)?
                .into_iter()
                .find(|row| row.version == source_version)
                .ok_or(GraphAccessDenied)?;
            super::model::text(&row.title, 200)?;
            super::model::text(&row.body, 8000)?;
            // 历史行不保存全部归属轴；使用当前已核验来源，不从过期图副本补归属。
            GraphSourceDetail::from_history(
                source_id,
                source_version,
                current_version,
                forgotten,
                &current,
                &row,
            )?
        };
        detail.bind_current_source(&current, source)
    }

    /// 管理构建状态只统计完整域可见且原来源仍为当前版本的记录，不泄露其他域
    /// 任务数/错误码/模型用量。只读且不领取、不迁移、不选择模型。
    pub fn graph_processing_counts(
        &self,
        authority: &dyn GraphManagementAuthority,
    ) -> Result<GraphProcessingCounts> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let state = graph.inner.state.lock();
        MemoryGraphStore::ensure_readable(&state)?;
        let mut result = GraphProcessingCounts::default();
        let learning_visible = |_entry: &crate::memory::MemoryEntry| Ok(true);
        let sources = super::legacy::CurrentSources {
            store: self,
            learning_visible: Some(&learning_visible),
        };
        for source in state.snapshot.sources.values() {
            if source.meta.status != GraphStatus::Active
                || !authority.can_read_domain(&source.meta.domain)?
                || !sources.is_current(source)?
            {
                continue;
            }
            match &source.extraction {
                GraphExtractionState::Pending => result.pending += 1,
                GraphExtractionState::Running { .. } => result.running += 1,
                GraphExtractionState::Complete { .. } => result.complete += 1,
                GraphExtractionState::Failed { .. } => result.failed += 1,
            }
        }
        Ok(result)
    }

    pub fn graph_apply_management_edit(
        &self,
        authority: &dyn GraphManagementAuthority,
        request: GraphEditRequest,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        self.graph_apply_management_edit_inner(authority, None, request, now_ms)
    }

    pub fn graph_apply_management_edit_with_scope_repair_authority(
        &self,
        authority: &dyn GraphManagementAuthority,
        repair: &dyn GraphScopeRepairAuthority,
        request: GraphEditRequest,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        self.graph_apply_management_edit_inner(authority, Some(repair), request, now_ms)
    }

    fn graph_apply_management_edit_inner(
        &self,
        authority: &dyn GraphManagementAuthority,
        repair: Option<&dyn GraphScopeRepairAuthority>,
        request: GraphEditRequest,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        if let GraphEditCommand::ResolveLegacyProject {
            targets,
            project_id,
            source_versions,
            plan_fingerprint,
            confirmed,
        } = &request.command
        {
            let repair = repair.ok_or(GraphScopeRepairAuthorityRequired)?;
            return self.graph_resolve_legacy_project(
                authority,
                repair,
                GraphScopeRepairPlan {
                    expected_revision: request.expected_revision,
                    targets: targets.clone(),
                    project_id: project_id.clone(),
                    source_versions: source_versions.clone(),
                    fingerprint: plan_fingerprint.clone(),
                },
                *confirmed,
                now_ms,
            );
        }
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let snapshot = graph.edit_snapshot(request.expected_revision)?;
        struct ScopedOwner<'a> {
            memory: &'a MemoryStore,
            scope: &'a dyn GraphManagementAuthority,
            snapshot: &'a GraphSnapshot,
            new_entity: Option<&'a str>,
        }
        impl ScopedOwner<'_> {
            fn check_references(&self, record: &GraphRecord) -> Result<()> {
                let mut pending = vec![record.clone()];
                let mut visited = std::collections::BTreeSet::new();
                while let Some(value) = pending.pop() {
                    if !visited.insert(value.meta().id.clone()) {
                        continue;
                    }
                    if !self.scope.can_read_domain(&value.meta().domain)? {
                        return Err(GraphAccessDenied.into());
                    }
                    if let GraphRecord::Source(source) = &value {
                        let current =
                            match self.memory.get_entry_verified_locked(&source.entry.id)? {
                                Some(entry) => Some(entry),
                                None => self
                                    .memory
                                    .db
                                    .get(crate::memory::TOMBSTONES, &source.entry.id)?,
                            };
                        let Some(current) = current else {
                            return Err(GraphAccessDenied.into());
                        };
                        if !self
                            .scope
                            .can_read_domain(&GraphDomain::from_legacy(&current))?
                        {
                            return Err(GraphAccessDenied.into());
                        }
                    }
                    let mut references: Vec<String> = value
                        .evidence()
                        .iter()
                        .map(|e| e.source_id.clone())
                        .collect();
                    match &value {
                        GraphRecord::Assertion(assertion) => {
                            references.push(assertion.subject.clone());
                            if let AssertionObject::Entity { entity_id } = &assertion.object {
                                references.push(entity_id.clone());
                            }
                        }
                        GraphRecord::Relation(relation) => {
                            for endpoint in [&relation.from, &relation.to] {
                                references.push(match endpoint {
                                    GraphNodeRef::Source(id)
                                    | GraphNodeRef::Entity(id)
                                    | GraphNodeRef::Assertion(id) => id.clone(),
                                });
                            }
                        }
                        _ => (),
                    }
                    for id in references {
                        if self.new_entity == Some(id.as_str()) {
                            continue;
                        } // 本次split新实体由同批独立owner校验。
                        let referenced = self.snapshot.record(&id).ok_or(GraphAccessDenied)?;
                        if !visited.contains(&id) {
                            pending.push(referenced);
                        }
                    }
                    ensure!(
                        visited.len() <= MAX_GRAPH_RECORDS
                            && pending.len() <= MAX_GRAPH_RECORDS * 2,
                        "管理引用闭包超限"
                    );
                }
                Ok(())
            }
        }
        impl GraphMutationAuthority for ScopedOwner<'_> {
            fn check_change(
                &self,
                previous: Option<&GraphRecord>,
                next: &GraphRecord,
            ) -> Result<()> {
                ensure!(
                    !matches!(next, GraphRecord::Source(_)),
                    "来源正文/版本须走原记忆治理"
                );
                if !self.scope.can_read_domain(&next.meta().domain)?
                    || previous.is_some_and(|old| old.meta().domain != next.meta().domain)
                {
                    return Err(GraphAccessDenied.into());
                }
                for value in previous.into_iter().chain(std::iter::once(next)) {
                    self.check_references(value)?;
                }
                Ok(())
            }
        }
        let new_entity = match &request.command {
            GraphEditCommand::Split { new_id, .. } => Some(new_id.as_str()),
            _ => None,
        };
        let owner = ScopedOwner {
            memory: self,
            scope: authority,
            snapshot: &snapshot,
            new_entity,
        };
        // 在类型/记录CAS/关系方向检查之前先验证全部显式ID及证据闭包，避免隐藏
        // 记录因版本匹配与否返回不同错误。不存在与范围外统一GraphAccessDenied。
        let check_id = |id: &str| -> Result<()> {
            owner.check_references(&snapshot.record(id).ok_or(GraphAccessDenied)?)
        };
        let check_node = |node: &GraphNodeRef| -> Result<()> {
            check_id(match node {
                GraphNodeRef::Source(id)
                | GraphNodeRef::Entity(id)
                | GraphNodeRef::Assertion(id) => id,
            })
        };
        match &request.command {
            GraphEditCommand::SetStatus { target, .. }
            | GraphEditCommand::ReviseEntity { target, .. } => check_id(&target.id)?,
            GraphEditCommand::ReviseAssertion {
                target,
                object,
                evidence,
                ..
            } => {
                check_id(&target.id)?;
                if let AssertionObject::Entity { entity_id } = object {
                    check_id(entity_id)?;
                }
                for evidence in evidence {
                    check_id(&evidence.source_id)?;
                }
            }
            GraphEditCommand::Merge { from, into } => {
                check_id(&from.id)?;
                check_id(&into.id)?;
            }
            GraphEditCommand::Split {
                from,
                evidence,
                assertions,
                ..
            } => {
                check_id(&from.id)?;
                for target in assertions {
                    check_id(&target.id)?;
                }
                for evidence in evidence {
                    check_id(&evidence.source_id)?;
                }
            }
            GraphEditCommand::AddRelation {
                from, to, evidence, ..
            } => {
                check_node(from)?;
                check_node(to)?;
                for evidence in evidence {
                    check_id(&evidence.source_id)?;
                }
            }
            GraphEditCommand::Undo { .. } => (), // 实际逆变更的每条记录由同一owner再次核验。
            GraphEditCommand::ResolveLegacyProject { .. } => {
                return Err(GraphScopeRepairAuthorityRequired.into())
            }
        }
        let learning_visible = |_entry: &crate::memory::MemoryEntry| Ok(true);
        let sources = super::legacy::CurrentSources {
            store: self,
            learning_visible: Some(&learning_visible),
        };
        let revision = request.expected_revision;
        match request.command.clone() {
            GraphEditCommand::SetStatus { target, status } => {
                graph.set_record_status(revision, &target, status, &owner, &sources, now_ms)
            }
            GraphEditCommand::ReviseEntity {
                target,
                label,
                aliases,
            } => graph.revise_entity(
                revision, &target, &label, &aliases, &owner, &sources, now_ms,
            ),
            GraphEditCommand::ReviseAssertion {
                target,
                predicate,
                object,
                valid_time,
                evidence,
            } => graph.revise_assertion(
                revision, &target, &predicate, object, valid_time, evidence, &owner, &sources,
                now_ms,
            ),
            GraphEditCommand::Merge { from, into } => {
                graph.merge_entities(revision, &from, &into, &owner, &sources, now_ms)
            }
            GraphEditCommand::Split {
                from,
                new_id,
                label,
                evidence,
                assertions,
            } => {
                super::model::reference(&new_id)?;
                let original = snapshot.entities.get(&from.id).ok_or(GraphAccessDenied)?;
                let entity = GraphEntity {
                    meta: GraphMeta {
                        id: new_id,
                        revision: 1,
                        domain: original.meta.domain.clone(),
                        recorded_at_ms: now_ms,
                        status: GraphStatus::Active,
                        protected: true,
                    },
                    kind: original.kind,
                    label,
                    aliases: vec![],
                    identity: None,
                    evidence,
                };
                graph.split_entity(
                    revision,
                    &from,
                    entity,
                    &assertions,
                    &owner,
                    &sources,
                    now_ms,
                )
            }
            GraphEditCommand::AddRelation {
                kind,
                from,
                to,
                evidence,
            } => graph.add_typed_relation(
                revision, kind, &from, &to, evidence, &owner, &sources, now_ms,
            ),
            GraphEditCommand::Undo { change_id } => {
                graph.undo_last_graph_edit(revision, &change_id, &owner, &sources, now_ms)
            }
            GraphEditCommand::ResolveLegacyProject { .. } => {
                Err(GraphScopeRepairAuthorityRequired.into())
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphProcessingCounts {
    pub pending: usize,
    pub running: usize,
    pub complete: usize,
    pub failed: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphManagementRead {
    pub availability: GraphAvailability,
    pub graph: Option<GraphManagementResult>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphSourceDetail {
    pub source_id: String,
    pub source_version: u64,
    pub current_version: u64,
    pub forgotten: bool,
    pub title: String,
    pub body: String,
    pub kind: crate::memory::MemoryKind,
    #[serde(skip)]
    source_fingerprint: String,
}

impl GraphSourceDetail {
    fn bind_current_source(
        mut self,
        current: &crate::memory::MemoryEntry,
        source: &SourceDocument,
    ) -> Result<Self> {
        let current_fingerprint = Self::fingerprint(
            &current.id,
            current.version_label(),
            current.source_ref.as_deref(),
            current.learning_source_scope.as_ref(),
            &current.scope,
            current.project_id.as_deref(),
            current.session_id.as_deref(),
            current.agent_id.as_deref(),
            current.group_id.as_deref(),
            &current.tags,
            &current.title,
            &current.body,
            current.kind,
        )?;
        self.source_fingerprint = crate::context_pruning::digest(&serde_json::json!({
            "selectedVersion": self.source_fingerprint, "currentSource": current_fingerprint,
            "createdAt": &current.created_at, "graphMeta": &source.meta, "extraction": &source.extraction,
        }))?;
        Ok(self)
    }

    fn from_entry(
        source_id: &str,
        source_version: u64,
        current_version: u64,
        forgotten: bool,
        entry: &crate::memory::MemoryEntry,
    ) -> Result<Self> {
        Ok(Self {
            source_id: source_id.into(),
            source_version,
            current_version,
            forgotten,
            title: entry.title.clone(),
            body: entry.body.clone(),
            kind: entry.kind,
            source_fingerprint: Self::fingerprint(
                source_id,
                source_version,
                entry.source_ref.as_deref(),
                entry.learning_source_scope.as_ref(),
                &entry.scope,
                entry.project_id.as_deref(),
                entry.session_id.as_deref(),
                entry.agent_id.as_deref(),
                entry.group_id.as_deref(),
                &entry.tags,
                &entry.title,
                &entry.body,
                entry.kind,
            )?,
        })
    }

    fn from_history(
        source_id: &str,
        source_version: u64,
        current_version: u64,
        forgotten: bool,
        source: &crate::memory::MemoryEntry,
        row: &crate::memory::MemoryHistoryRow,
    ) -> Result<Self> {
        Ok(Self {
            source_id: source_id.into(),
            source_version,
            current_version,
            forgotten,
            title: row.title.clone(),
            body: row.body.clone(),
            kind: row.kind,
            source_fingerprint: Self::fingerprint(
                source_id,
                source_version,
                row.source_ref.as_deref(),
                row.learning_source_scope.as_ref(),
                &source.scope,
                source.project_id.as_deref(),
                source.session_id.as_deref(),
                source.agent_id.as_deref(),
                source.group_id.as_deref(),
                &row.tags,
                &row.title,
                &row.body,
                row.kind,
            )?,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn fingerprint(
        source_id: &str,
        version: u64,
        source_ref: Option<&str>,
        learning_source_scope: Option<&crate::types::LearningSourceScope>,
        scope: &str,
        project_id: Option<&str>,
        session_id: Option<&str>,
        agent_id: Option<&str>,
        group_id: Option<&str>,
        tags: &[String],
        title: &str,
        body: &str,
        kind: crate::memory::MemoryKind,
    ) -> Result<String> {
        crate::context_pruning::digest(&serde_json::json!({
            "id":source_id, "version":version, "sourceRef":source_ref,
            "learningSourceScope":learning_source_scope, "scope":scope, "projectId":project_id,
            "sessionId":session_id, "agentId":agent_id, "groupId":group_id, "tags":tags,
            "title":title, "body":body, "kind":kind,
        }))
    }
}

#[cfg(all(test, unix))]
#[path = "management_repair_tests.rs"]
mod trusted_repair_owner_tests;
