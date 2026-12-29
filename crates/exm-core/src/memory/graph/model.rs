use crate::memory::{MemoryDraft, MemoryEntry};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const GRAPH_SCHEMA_VERSION: u16 = 1;
pub const MAX_GRAPH_RECORDS: usize = 16_384;
pub const MAX_CHANGE_RECORDS: usize = 256;
pub const MAX_GRAPH_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_EVIDENCE_PER_RECORD: usize = 32;

/// 各轴取交集；None 仅表示该轴不额外限制，不代表调用者可任意选择项目。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphDomain {
    pub group_id: Option<String>,
    pub agent_id: Option<String>,
    pub location: GraphLocation,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(
    from = "GraphLocationWire",
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GraphLocation {
    Global,
    Project {
        project_id: String,
    },
    Session {
        session_id: String,
        project_id: Option<String>,
    },
    /// 旧 project 条目没有可靠 project ID，不能据工作目录或当前选择补授权。
    LegacyUnresolved {
        original_scope: String,
    },
}

// Empty struct wire variants also reject unknown fields for fieldless tagged states.
#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum GraphLocationWire {
    Global {},
    Project {
        project_id: String,
    },
    Session {
        session_id: String,
        project_id: Option<String>,
    },
    LegacyUnresolved {
        original_scope: String,
    },
}
impl From<GraphLocationWire> for GraphLocation {
    fn from(value: GraphLocationWire) -> Self {
        match value {
            GraphLocationWire::Global {} => Self::Global,
            GraphLocationWire::Project { project_id } => Self::Project { project_id },
            GraphLocationWire::Session {
                session_id,
                project_id,
            } => Self::Session {
                session_id,
                project_id,
            },
            GraphLocationWire::LegacyUnresolved { original_scope } => {
                Self::LegacyUnresolved { original_scope }
            }
        }
    }
}

impl GraphDomain {
    pub fn validate(&self) -> Result<()> {
        for id in [&self.group_id, &self.agent_id].into_iter().flatten() {
            domain_key(id)?;
        }
        match &self.location {
            GraphLocation::Global => (),
            GraphLocation::Project { project_id } => domain_key(project_id)?,
            GraphLocation::Session {
                session_id,
                project_id,
            } => {
                domain_key(session_id)?;
                if let Some(id) = project_id {
                    domain_key(id)?;
                }
            }
            GraphLocation::LegacyUnresolved { original_scope } => text(original_scope, 64)?,
        }
        Ok(())
    }

    pub fn from_legacy(entry: &MemoryEntry) -> Self {
        let location = match entry.scope.as_str() {
            "global" => GraphLocation::Global,
            "project" if entry.project_id.is_some() => GraphLocation::Project {
                project_id: entry.project_id.clone().unwrap_or_default(),
            },
            "session" => entry
                .session_id
                .as_ref()
                .map(|id| GraphLocation::Session {
                    session_id: id.clone(),
                    project_id: entry.project_id.clone(),
                })
                .unwrap_or_else(|| GraphLocation::LegacyUnresolved {
                    original_scope: entry.scope.clone(),
                }),
            _ => GraphLocation::LegacyUnresolved {
                original_scope: entry.scope.clone(),
            },
        };
        Self {
            group_id: entry.group_id.clone(),
            agent_id: entry.agent_id.clone(),
            location,
        }
    }

    pub fn from_draft(draft: &MemoryDraft) -> Self {
        let location = match draft.scope.as_str() {
            "global" => GraphLocation::Global,
            "project" => draft
                .project_id
                .as_ref()
                .map(|id| GraphLocation::Project {
                    project_id: id.clone(),
                })
                .unwrap_or_else(|| GraphLocation::LegacyUnresolved {
                    original_scope: draft.scope.clone(),
                }),
            "session" => draft
                .session_id
                .as_ref()
                .map(|id| GraphLocation::Session {
                    session_id: id.clone(),
                    project_id: draft.project_id.clone(),
                })
                .unwrap_or_else(|| GraphLocation::LegacyUnresolved {
                    original_scope: draft.scope.clone(),
                }),
            _ => GraphLocation::LegacyUnresolved {
                original_scope: draft.scope.clone(),
            },
        };
        Self {
            group_id: draft.group_id.clone(),
            agent_id: draft.agent_id.clone(),
            location,
        }
    }

    /// self 比目标相同或更窄时才可引用其公开字段；不跨个体、组、项目拼接实体。
    pub fn can_reference(&self, target: &Self) -> bool {
        fn axis(child: &Option<String>, parent: &Option<String>) -> bool {
            parent.is_none() || child == parent
        }
        axis(&self.group_id, &target.group_id)
            && axis(&self.agent_id, &target.agent_id)
            && match (&self.location, &target.location) {
                (_, GraphLocation::Global) => true,
                (
                    GraphLocation::Project { project_id: a },
                    GraphLocation::Project { project_id: b },
                ) => a == b,
                (
                    GraphLocation::Session {
                        project_id: Some(a),
                        ..
                    },
                    GraphLocation::Project { project_id: b },
                ) => a == b,
                (
                    GraphLocation::Session {
                        session_id: a,
                        project_id: pa,
                    },
                    GraphLocation::Session {
                        session_id: b,
                        project_id: pb,
                    },
                ) => a == b && (pb.is_none() || pa == pb),
                (
                    GraphLocation::LegacyUnresolved { original_scope: a },
                    GraphLocation::LegacyUnresolved { original_scope: b },
                ) => a == b,
                _ => false,
            }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphStatus {
    Active,
    Pending,
    Inferred,
    Disputed,
    Superseded,
    Forgotten,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphMeta {
    pub id: String,
    pub revision: u64,
    pub domain: GraphDomain,
    pub recorded_at_ms: u64,
    pub status: GraphStatus,
    /// 人工固定/修订不是事实证明，但禁止旧抽取作业覆盖。
    pub protected: bool,
}
impl GraphMeta {
    pub fn validate(&self) -> Result<()> {
        reference(&self.id)?;
        self.domain.validate()?;
        ensure!(
            self.revision > 0 && self.recorded_at_ms > 0,
            "图记录版本或时间无效"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    from = "GraphExtractionStateWire",
    tag = "state",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GraphExtractionState {
    Pending,
    Running {
        source_version: u64,
        attempt_id: String,
        model: String,
        started_at_ms: u64,
    },
    Complete {
        source_version: u64,
        model: String,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    },
    Failed {
        source_version: u64,
        code: String,
        model: Option<String>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    },
}

#[derive(Deserialize)]
#[serde(
    tag = "state",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum GraphExtractionStateWire {
    Pending {},
    Running {
        source_version: u64,
        attempt_id: String,
        model: String,
        started_at_ms: u64,
    },
    Complete {
        source_version: u64,
        model: String,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    },
    Failed {
        source_version: u64,
        code: String,
        model: Option<String>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    },
}
impl From<GraphExtractionStateWire> for GraphExtractionState {
    fn from(value: GraphExtractionStateWire) -> Self {
        match value {
            GraphExtractionStateWire::Pending {} => Self::Pending,
            GraphExtractionStateWire::Running {
                source_version,
                attempt_id,
                model,
                started_at_ms,
            } => Self::Running {
                source_version,
                attempt_id,
                model,
                started_at_ms,
            },
            GraphExtractionStateWire::Complete {
                source_version,
                model,
                input_tokens,
                output_tokens,
            } => Self::Complete {
                source_version,
                model,
                input_tokens,
                output_tokens,
            },
            GraphExtractionStateWire::Failed {
                source_version,
                code,
                model,
                input_tokens,
                output_tokens,
            } => Self::Failed {
                source_version,
                code,
                model,
                input_tokens,
                output_tokens,
            },
        }
    }
}

/// entry 保留旧 ID/正文/版本/固定等契约；图中的 revision 是独立 CAS 版本。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SourceDocument {
    pub meta: GraphMeta,
    pub entry: MemoryEntry,
    pub extraction: GraphExtractionState,
}

impl SourceDocument {
    pub fn validate(&self) -> Result<()> {
        self.meta.validate()?;
        ensure!(
            self.meta.id == self.entry.id && self.entry.version_label() > 0,
            "来源与旧条目 ID/版本不符"
        );
        ensure!(
            matches!(
                self.meta.status,
                GraphStatus::Active | GraphStatus::Forgotten
            ),
            "来源生命周期无效"
        );
        text(&self.entry.title, 200)?;
        text(&self.entry.body, 8000)?;
        ensure!(self.entry.tags.len() <= 64, "来源标签过多");
        for tag in &self.entry.tags {
            text(tag, 128)?;
        }
        confidence(self.entry.confidence)?;
        confidence(self.entry.importance)?;
        ensure!(
            self.meta.domain.group_id == self.entry.group_id
                && self.meta.domain.agent_id == self.entry.agent_id,
            "来源不能改写旧条目的个体或组归属"
        );
        match (&self.meta.domain.location, self.entry.scope.as_str()) {
            (GraphLocation::Global, "global") => (),
            (GraphLocation::Project { project_id }, "project") => ensure!(
                self.entry.project_id.as_ref() == Some(project_id),
                "来源项目归属不符"
            ),
            (
                GraphLocation::Session {
                    session_id,
                    project_id,
                },
                "session",
            ) => ensure!(
                self.entry.session_id.as_ref() == Some(session_id)
                    && &self.entry.project_id == project_id,
                "来源会话或项目归属不符"
            ),
            (GraphLocation::LegacyUnresolved { original_scope }, scope) => {
                ensure!(original_scope == scope, "旧作用域不符")
            }
            _ => anyhow::bail!("来源位置不能扩大原条目作用域"),
        }
        match &self.extraction {
            GraphExtractionState::Pending => (),
            GraphExtractionState::Running {
                source_version,
                attempt_id,
                model,
                started_at_ms,
            } => {
                ensure!(
                    *source_version == self.entry.version_label() && *started_at_ms > 0,
                    "抽取领取版本/时间无效"
                );
                reference(attempt_id)?;
                text(model, 256)?;
            }
            GraphExtractionState::Complete {
                source_version,
                model,
                ..
            } => {
                ensure!(
                    *source_version == self.entry.version_label(),
                    "抽取来源已更新"
                );
                text(model, 256)?;
            }
            GraphExtractionState::Failed {
                source_version,
                code,
                model,
                ..
            } => {
                ensure!(
                    *source_version == self.entry.version_label(),
                    "失败记录来源已更新"
                );
                reference(code)?;
                if let Some(model) = model {
                    text(model, 256)?;
                }
            }
        }
        // 保留同空间向量，但拒绝无界或非有限数字；图查询不自行混用这些空间。
        ensure!(self.entry.model_embeddings.len() <= 16, "来源向量空间过多");
        for (model, vector) in &self.entry.model_embeddings {
            text(model, 256)?;
            validate_vector(vector)?;
        }
        if let Some(vector) = &self.entry.embedding {
            validate_vector(vector)?;
        }
        Ok(())
    }
    pub fn entry_version(&self) -> u64 {
        self.entry.version_label()
    }
}

fn validate_vector(vector: &[f32]) -> Result<()> {
    ensure!(
        !vector.is_empty() && vector.len() <= 16_384 && vector.iter().all(|v| v.is_finite()),
        "来源向量无效"
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceField {
    Title,
    Body,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStance {
    Supports,
    Refutes,
}

/// UTF-8 字节定位，不把模型提供的 quote 当作证据；提交时核对原版本实际切片。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphEvidence {
    pub source_id: String,
    pub source_version: u64,
    pub field: SourceField,
    pub start_byte: usize,
    pub end_byte: usize,
    pub quote: String,
    pub confidence: f64,
    pub stance: EvidenceStance,
}
impl GraphEvidence {
    pub fn validate(&self, sources: &BTreeMap<String, SourceDocument>) -> Result<()> {
        reference(&self.source_id)?;
        confidence(self.confidence)?;
        text(&self.quote, 2048)?;
        ensure!(
            self.source_version > 0 && self.start_byte < self.end_byte,
            "来源定位无效"
        );
        let source = sources.get(&self.source_id).context("来源端点不存在")?;
        // 历史定位允许保留旧版本，不可见性由查询逐次检查；不能伪造未来版本。
        ensure!(
            self.source_version <= source.entry_version(),
            "来源版本尚不存在"
        );
        if self.source_version == source.entry_version() {
            let original = match self.field {
                SourceField::Title => &source.entry.title,
                SourceField::Body => &source.entry.body,
            };
            ensure!(
                original.get(self.start_byte..self.end_byte) == Some(self.quote.as_str()),
                "来源定位与原文不符"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Person,
    Organization,
    Project,
    Software,
    Device,
    Concept,
    Event,
    Place,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphEntity {
    pub meta: GraphMeta,
    pub kind: EntityKind,
    pub label: String,
    pub aliases: Vec<String>,
    /// 可选稳定标识只在同权限域比较，名称从不作为跨来源合并键。
    pub identity: Option<String>,
    pub evidence: Vec<GraphEvidence>,
}
impl GraphEntity {
    /// 断言的支持不能仅因引用实体ID就支持其公开身份；原文须同时定位显示名及
    /// 已有稳定标识。不按同名推断同一实例，也不借闭包恢复已遗忘/合并实体。
    pub(super) fn is_located_by(&self, evidence: &GraphEvidence) -> bool {
        evidence.stance == EvidenceStance::Supports
            && evidence.quote.contains(&self.label)
            && self
                .identity
                .as_ref()
                .is_none_or(|identity| evidence.quote.contains(identity))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AssertionObject {
    Entity { entity_id: String },
    Literal { value: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphValidTime {
    pub from_ms: Option<u64>,
    pub until_ms: Option<u64>,
}
impl GraphValidTime {
    pub fn contains(&self, at: u64) -> bool {
        self.from_ms.is_none_or(|from| at >= from) && self.until_ms.is_none_or(|until| at < until)
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.from_ms.zip(self.until_ms).is_none_or(|(a, b)| a < b),
            "事实适用时间区间无效"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphAssertion {
    pub meta: GraphMeta,
    pub subject: String,
    pub predicate: String,
    pub object: AssertionObject,
    /// None 明确表示未知；不能把记录时间当作事实开始时间。
    pub valid_time: Option<GraphValidTime>,
    pub evidence: Vec<GraphEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum GraphNodeRef {
    Source(String),
    Entity(String),
    Assertion(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Supports/Related仅表达旧材料关系，不是实体断言的支持或确认权。
pub enum GraphRelationKind {
    DerivedFrom,
    Contradicts,
    Supersedes,
    Supports,
    Related,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphRelation {
    pub meta: GraphMeta,
    pub kind: GraphRelationKind,
    pub from: GraphNodeRef,
    pub to: GraphNodeRef,
    pub evidence: Vec<GraphEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "recordType",
    content = "record",
    rename_all = "snake_case",
    deny_unknown_fields
)]
#[allow(
    clippy::large_enum_variant,
    reason = "Preserve the public owned-payload API without adding an allocation to every record."
)]
pub enum GraphRecord {
    Source(SourceDocument),
    Entity(GraphEntity),
    Assertion(GraphAssertion),
    Relation(GraphRelation),
}
impl GraphRecord {
    pub fn meta(&self) -> &GraphMeta {
        match self {
            Self::Source(v) => &v.meta,
            Self::Entity(v) => &v.meta,
            Self::Assertion(v) => &v.meta,
            Self::Relation(v) => &v.meta,
        }
    }
    pub fn evidence(&self) -> &[GraphEvidence] {
        match self {
            Self::Source(_) => &[],
            Self::Entity(v) => &v.evidence,
            Self::Assertion(v) => &v.evidence,
            Self::Relation(v) => &v.evidence,
        }
    }
    pub fn meta_mut(&mut self) -> &mut GraphMeta {
        match self {
            Self::Source(v) => &mut v.meta,
            Self::Entity(v) => &mut v.meta,
            Self::Assertion(v) => &mut v.meta,
            Self::Relation(v) => &mut v.meta,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphChange {
    pub expected_revision: u64,
    pub value: GraphRecord,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphChangeSet {
    pub id: String,
    pub expected_revision: u64,
    pub recorded_at_ms: u64,
    pub reason: String,
    pub changes: Vec<GraphChange>,
    pub migration: Option<GraphMigrationCheckpoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphMigrationState {
    Running,
    Paused,
    Complete,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphMigrationCheckpoint {
    pub id: String,
    pub fingerprint: String,
    pub state: GraphMigrationState,
    pub scope_domains: Vec<GraphDomain>,
    pub accepted_sources: usize,
    pub total_sources: usize,
    pub last_source_id: Option<String>,
    pub accepted_links: usize,
    pub total_links: usize,
}
impl GraphMigrationCheckpoint {
    pub fn validate(&self) -> Result<()> {
        reference(&self.id)?;
        ensure!(
            self.fingerprint.len() == 64 && self.fingerprint.bytes().all(|b| b.is_ascii_hexdigit()),
            "迁移快照摘要无效"
        );
        ensure!(
            self.scope_domains.len() <= MAX_GRAPH_RECORDS,
            "迁移权限域过多"
        );
        for domain in &self.scope_domains {
            domain.validate()?;
        }
        ensure!(
            self.accepted_sources <= self.total_sources
                && self.accepted_links <= self.total_links
                && self.total_sources + self.total_links <= MAX_GRAPH_RECORDS,
            "迁移计数无效"
        );
        ensure!(
            (self.accepted_sources == 0) == self.last_source_id.is_none(),
            "迁移来源游标无效"
        );
        if let Some(id) = &self.last_source_id {
            reference(id)?;
        }
        if self.state == GraphMigrationState::Complete {
            ensure!(
                self.accepted_sources == self.total_sources
                    && self.accepted_links == self.total_links,
                "迁移尚未完整接纳"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphSnapshot {
    pub schema_version: u16,
    pub revision: u64,
    pub change_id: Option<String>,
    pub applied_changes: BTreeSet<String>,
    pub migration: Option<GraphMigrationCheckpoint>,
    pub sources: BTreeMap<String, SourceDocument>,
    pub entities: BTreeMap<String, GraphEntity>,
    pub assertions: BTreeMap<String, GraphAssertion>,
    pub relations: BTreeMap<String, GraphRelation>,
}
impl Default for GraphSnapshot {
    fn default() -> Self {
        Self {
            schema_version: GRAPH_SCHEMA_VERSION,
            revision: 0,
            change_id: None,
            applied_changes: BTreeSet::new(),
            migration: None,
            sources: BTreeMap::new(),
            entities: BTreeMap::new(),
            assertions: BTreeMap::new(),
            relations: BTreeMap::new(),
        }
    }
}
impl GraphSnapshot {
    pub fn record(&self, id: &str) -> Option<GraphRecord> {
        self.sources
            .get(id)
            .cloned()
            .map(GraphRecord::Source)
            .or_else(|| self.entities.get(id).cloned().map(GraphRecord::Entity))
            .or_else(|| self.assertions.get(id).cloned().map(GraphRecord::Assertion))
            .or_else(|| self.relations.get(id).cloned().map(GraphRecord::Relation))
    }

    /// 只证明来源中的明确替代陈述和适用起点；不使用记录时间、置信分数或连通性。
    /// 生命周期、当前原版本及调用者可见性由写入/查询各自的owner再次核对。
    pub(super) fn has_supersedes_basis(
        &self,
        from: &GraphNodeRef,
        to: &GraphNodeRef,
        evidence: &[GraphEvidence],
    ) -> bool {
        let (GraphNodeRef::Assertion(from), GraphNodeRef::Assertion(to)) = (from, to) else {
            // 旧材料层的supersedes不是实体事实裁决，绝不用于隐藏断言。
            return matches!(
                (from, to),
                (GraphNodeRef::Source(_), GraphNodeRef::Source(_))
            ) && evidence
                .iter()
                .any(|e| e.stance == EvidenceStance::Supports);
        };
        let (Some(new), Some(old)) = (self.assertions.get(from), self.assertions.get(to)) else {
            return false;
        };
        if new.subject != old.subject || new.predicate != old.predicate || new.object == old.object
        {
            return false;
        }
        let Some(start) = new.valid_time.as_ref().and_then(|time| time.from_ms) else {
            return false;
        };
        if old.valid_time.as_ref().is_some_and(|time| {
            time.from_ms.is_some_and(|old_start| old_start >= start)
                || time.until_ms.is_some_and(|end| end > start)
        }) {
            return false;
        }
        let Some(subject) = self.entities.get(&new.subject) else {
            return false;
        };
        let object_label = |object: &AssertionObject| match object {
            AssertionObject::Entity { entity_id } => self
                .entities
                .get(entity_id)
                .map(|entity| entity.label.clone()),
            AssertionObject::Literal { value } => Some(value.clone()),
        };
        let (Some(old_label), Some(new_label)) =
            (object_label(&old.object), object_label(&new.object))
        else {
            return false;
        };
        evidence.iter().any(|e| {
            let identities_located =
                [&old.object, &new.object]
                    .into_iter()
                    .all(|object| match object {
                        AssertionObject::Entity { entity_id } => {
                            self.entities.get(entity_id).is_some_and(|entity| {
                                entity
                                    .identity
                                    .as_ref()
                                    .is_none_or(|id| e.quote.contains(id))
                            })
                        }
                        AssertionObject::Literal { .. } => true,
                    });
            subject.is_located_by(e)
                && e.quote.contains(&new.predicate)
                && identities_located
                && explicit_replacement_statement(
                    &e.quote,
                    &subject.label,
                    &new.predicate,
                    &old_label,
                    &new_label,
                    start,
                )
        })
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == GRAPH_SCHEMA_VERSION,
            "不支持的记忆图版本"
        );
        ensure!(
            (self.revision == 0) == self.change_id.is_none(),
            "图提交关联无效"
        );
        if let Some(id) = &self.change_id {
            reference(id)?;
        }
        ensure!(
            self.applied_changes.len() <= 65_536
                && self.applied_changes.len() as u64 == self.revision,
            "图变更集合与提交版本不符"
        );
        for id in &self.applied_changes {
            reference(id)?;
        }
        ensure!(
            self.change_id
                .as_ref()
                .is_none_or(|id| self.applied_changes.contains(id)),
            "图当前变更未登记"
        );
        if let Some(checkpoint) = &self.migration {
            checkpoint.validate()?;
            ensure!(
                checkpoint.accepted_sources <= self.sources.len(),
                "迁移来源计数没有已提交记录"
            );
            ensure!(
                checkpoint
                    .last_source_id
                    .as_ref()
                    .is_none_or(|id| self.sources.contains_key(id)),
                "迁移游标来源不存在"
            );
        }
        let count =
            self.sources.len() + self.entities.len() + self.assertions.len() + self.relations.len();
        ensure!(count <= MAX_GRAPH_RECORDS, "图记录超过单库硬上限");
        ensure!(self.revision != 0 || count == 0, "未提交图不能有记录");
        let mut ids = BTreeSet::new();
        for (key, record) in self
            .sources
            .iter()
            .map(|(k, v)| (k, GraphRecord::Source(v.clone())))
            .chain(
                self.entities
                    .iter()
                    .map(|(k, v)| (k, GraphRecord::Entity(v.clone()))),
            )
            .chain(
                self.assertions
                    .iter()
                    .map(|(k, v)| (k, GraphRecord::Assertion(v.clone()))),
            )
            .chain(
                self.relations
                    .iter()
                    .map(|(k, v)| (k, GraphRecord::Relation(v.clone()))),
            )
        {
            let meta = record.meta();
            meta.validate()?;
            ensure!(
                key == &meta.id && ids.insert(key),
                "图记录 ID 重复或映射不符"
            );
            match &record {
                GraphRecord::Source(source) => source.validate()?,
                GraphRecord::Entity(entity) => {
                    text(&entity.label, 200)?;
                    ensure!(entity.aliases.len() <= 16, "实体别名过多");
                    for alias in &entity.aliases {
                        text(alias, 200)?;
                    }
                    if let Some(identity) = &entity.identity {
                        text(identity, 256)?;
                    }
                }
                GraphRecord::Assertion(assertion) => {
                    text(&assertion.predicate, 128)?;
                    self.check_endpoint(meta, &GraphNodeRef::Entity(assertion.subject.clone()))?;
                    match &assertion.object {
                        AssertionObject::Entity { entity_id } => {
                            self.check_endpoint(meta, &GraphNodeRef::Entity(entity_id.clone()))?
                        }
                        AssertionObject::Literal { value } => text(value, 2048)?,
                    }
                    if let Some(time) = &assertion.valid_time {
                        time.validate()?;
                    }
                }
                GraphRecord::Relation(relation) => {
                    ensure!(relation.from != relation.to, "关系不能指向自身");
                    self.check_endpoint(meta, &relation.from)?;
                    self.check_endpoint(meta, &relation.to)?;
                    ensure!(
                        match relation.kind {
                            GraphRelationKind::DerivedFrom
                            | GraphRelationKind::Supports
                            | GraphRelationKind::Related => matches!(
                                (&relation.from, &relation.to),
                                (GraphNodeRef::Source(_), GraphNodeRef::Source(_))
                            ),
                            GraphRelationKind::Contradicts | GraphRelationKind::Supersedes =>
                                matches!(
                                    (&relation.from, &relation.to),
                                    (GraphNodeRef::Assertion(_), GraphNodeRef::Assertion(_))
                                        | (GraphNodeRef::Source(_), GraphNodeRef::Source(_))
                                ),
                        },
                        "关系方向或端点类型非法"
                    );
                    if relation.kind == GraphRelationKind::Supersedes
                        && relation.meta.status == GraphStatus::Active
                    {
                        ensure!(
                            relation
                                .evidence
                                .iter()
                                .any(|e| e.stance == EvidenceStance::Supports),
                            "明确替代不能仅有反驳证据"
                        );
                    }
                }
            }
            if !matches!(&record, GraphRecord::Source(_)) {
                ensure!(
                    !record.evidence().is_empty()
                        && record.evidence().len() <= MAX_EVIDENCE_PER_RECORD,
                    "图记录须有有界的来源定位"
                );
                for evidence in record.evidence() {
                    evidence.validate(&self.sources)?;
                    let source = &self.sources[&evidence.source_id];
                    ensure!(
                        meta.domain.can_reference(&source.meta.domain)
                            || source.meta.domain.can_reference(&meta.domain),
                        "证据跨越不兼容权限域"
                    );
                }
            }
        }
        self.validate_supersedes()?;
        Ok(())
    }

    fn check_endpoint(&self, child: &GraphMeta, reference: &GraphNodeRef) -> Result<()> {
        let endpoint = match reference {
            GraphNodeRef::Source(id) => self.sources.get(id).map(|v| &v.meta),
            GraphNodeRef::Entity(id) => self.entities.get(id).map(|v| &v.meta),
            GraphNodeRef::Assertion(id) => self.assertions.get(id).map(|v| &v.meta),
        }
        .context("图关系端点不存在")?;
        ensure!(
            child.domain.can_reference(&endpoint.domain),
            "关系不能跨越端点权限域"
        );
        Ok(())
    }

    fn validate_supersedes(&self) -> Result<()> {
        let mut edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
        for relation in self.relations.values().filter(|v| {
            v.kind == GraphRelationKind::Supersedes && v.meta.status != GraphStatus::Forgotten
        }) {
            if let (GraphNodeRef::Assertion(from), GraphNodeRef::Assertion(to)) =
                (&relation.from, &relation.to)
            {
                edges.entry(from).or_default().push(to);
                indegree.entry(from).or_default();
                *indegree.entry(to).or_default() += 1;
            }
        }
        let mut queue: std::collections::VecDeque<_> = indegree
            .iter()
            .filter(|(_, n)| **n == 0)
            .map(|(id, _)| *id)
            .collect();
        let mut seen = 0;
        while let Some(id) = queue.pop_front() {
            seen += 1;
            for to in edges.get(id).into_iter().flatten() {
                let degree = indegree.get_mut(to).context("替代关系索引不完整")?;
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(*to);
                }
            }
        }
        ensure!(seen == indegree.len(), "明确替代关系不能形成循环");
        Ok(())
    }
}

fn explicit_replacement_statement(
    quote: &str,
    subject: &str,
    predicate: &str,
    old: &str,
    new: &str,
    start: u64,
) -> bool {
    // 不把“两个库名+迁移关键词+任意日期”当证明。只识别完整、正向且绑定生效
    // 时间和新事实的字面陈述；否定/引用包装/计划/条件/其余措辞均保持pending。
    let mut times = vec![
        format!("生效时间={start}"),
        format!("effective_at_ms={start}"),
    ];
    if let Some(time) = i64::try_from(start)
        .ok()
        .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
    {
        times.push(time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        times.push(time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true));
        // 仅整日UTC起点可由日期证明，不能凭同一天的日期猜测具体时刻。
        if start.is_multiple_of(86_400_000) {
            times.push(time.format("%Y-%m-%d").to_string());
            times.push(time.format("%Y年%-m月%-d日").to_string());
        }
    }
    let statement = quote.trim().trim_end_matches(['。', '.', '！', '!']).trim();
    times.iter().any(|time| {
        [
            format!("{subject}于{time}从{old}迁移到{new}，{predicate}{new}"),
            format!("{subject}于{time}从{old}迁移至{new}，{predicate}{new}"),
            format!("{subject}于{time}用{new}替代{old}，{predicate}{new}"),
            format!("{subject}于{time}由{old}改用{new}，{predicate}{new}"),
            format!("{subject} migrated from {old} to {new}, effective {time}; {predicate} {new}"),
            format!("{subject} replaced {old} with {new}, effective {time}; {predicate} {new}"),
        ]
        .iter()
        .any(|candidate| statement == candidate.as_str())
    })
}

pub(super) fn reference(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b)),
        "图引用格式无效"
    );
    Ok(())
}
pub(super) fn domain_key(value: &str) -> Result<()> {
    text(value, 256)?;
    ensure!(
        !value.chars().any(char::is_control),
        "图权限域标识含控制字符"
    );
    Ok(())
}
pub(super) fn text(value: &str, max_chars: usize) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && !value.contains('\0') && value.chars().count() <= max_chars,
        "图文本为空或超限"
    );
    Ok(())
}
fn confidence(value: f64) -> Result<()> {
    ensure!(
        value.is_finite() && (0.0..=1.0).contains(&value),
        "置信/重要性数值无效"
    );
    Ok(())
}
