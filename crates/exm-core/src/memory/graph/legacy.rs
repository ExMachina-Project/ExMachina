//! 旧来源显式接纳与当前版本核对；打开页面、启动 Core 和预检均不迁移/抽取。
use super::*;
use crate::memory::{LearningVisibility, MemoryEntry, MemoryHistoryRow, MemoryStore, RecallHit};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphMigrationPreflight {
    pub fingerprint: String,
    pub source_count: usize,
    pub forgotten_count: usize,
    pub unresolved_count: usize,
    pub history_versions: usize,
    pub material_links: usize,
    pub orphan_links: usize,
    pub unsupported_links: usize,
}

struct LegacyPlan {
    summary: GraphMigrationPreflight,
    sources: Vec<SourceDocument>,
    links: Vec<GraphRelation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphSourceOnlyReason {
    NoCommittedGraph,
    NoVisibleFacts,
    UnsupportedVersion,
    StorageUnavailable,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRecallResult {
    pub hits: Vec<RecallHit>,
    pub graph: GraphNeighborhood,
    pub source_only_reason: Option<GraphSourceOnlyReason>,
}
struct LegacyOwner<'a> {
    plan: &'a LegacyPlan,
}
impl GraphMutationAuthority for LegacyOwner<'_> {
    fn check_change(&self, _: Option<&GraphRecord>, next: &GraphRecord) -> Result<()> {
        let valid = match next {
            GraphRecord::Source(source) => self.plan.sources.iter().any(|entry| {
                entry.meta.id == source.meta.id
                    && entry.meta.domain == source.meta.domain
                    && same_source_content(&entry.entry, &source.entry)
                    && entry.meta.status == source.meta.status
                    && matches!(source.extraction, GraphExtractionState::Pending)
            }),
            GraphRecord::Relation(relation) => self.plan.links.iter().any(|entry| {
                entry.meta.id == relation.meta.id
                    && entry.meta.domain == relation.meta.domain
                    && entry.kind == relation.kind
                    && entry.from == relation.from
                    && entry.to == relation.to
                    && entry.evidence == relation.evidence
            }),
            _ => false,
        };
        ensure!(valid, "旧材料接纳不能创建实体事实或改写预检范围");
        Ok(())
    }
    fn check_migration(
        &self,
        _: Option<&GraphMigrationCheckpoint>,
        next: &GraphMigrationCheckpoint,
    ) -> Result<()> {
        ensure!(
            next.fingerprint == self.plan.summary.fingerprint
                && next.total_sources == self.plan.sources.len()
                && next.total_links == self.plan.links.len()
                && next.scope_domains
                    == self
                        .plan
                        .sources
                        .iter()
                        .map(|s| s.meta.domain.clone())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect::<Vec<_>>(),
            "迁移不是当前授权预检范围"
        );
        ensure!(
            next.last_source_id.as_ref()
                == next
                    .accepted_sources
                    .checked_sub(1)
                    .and_then(|index| self.plan.sources.get(index))
                    .map(|v| &v.meta.id),
            "迁移游标与预检顺序不符"
        );
        Ok(())
    }
}

/// 必须在原 MemoryStore 共享写锁内使用，图锁不得反向调用 MemoryStore 写接口。
pub(super) struct CurrentSources<'a> {
    pub store: &'a MemoryStore,
    pub learning_visible: Option<&'a LearningVisibility<'a>>,
}
impl GraphSourceAuthority for CurrentSources<'_> {
    fn is_current(&self, source: &SourceDocument) -> Result<bool> {
        let Some(entry) = self.store.get_entry_verified_locked(&source.entry.id)? else {
            return Ok(false);
        };
        if !same_source_content(&source.entry, &entry) {
            return Ok(false);
        }
        if entry.is_learning() {
            let Some(check) = self.learning_visible else {
                return Ok(false);
            };
            if !check(&entry)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
pub(in crate::memory) fn same_source_content(a: &MemoryEntry, b: &MemoryEntry) -> bool {
    a.id == b.id
        && a.version_label() == b.version_label()
        && a.title == b.title
        && a.body == b.body
        && a.kind == b.kind
        && a.tags == b.tags
        && a.scope == b.scope
        && a.group_id == b.group_id
        && a.agent_id == b.agent_id
        && a.session_id == b.session_id
        && a.source_ref == b.source_ref
        && a.project_id == b.project_id
        && a.learning_source_scope == b.learning_source_scope
}

fn material_kind(label: &str) -> Option<GraphRelationKind> {
    match label {
        "derived_from" | "derives-from" | "derived-from" => Some(GraphRelationKind::DerivedFrom),
        "contradicts" => Some(GraphRelationKind::Contradicts),
        "supersedes" => Some(GraphRelationKind::Supersedes),
        "supports" => Some(GraphRelationKind::Supports),
        "related" => Some(GraphRelationKind::Related),
        _ => None,
    }
}
fn material_label(kind: GraphRelationKind) -> &'static str {
    match kind {
        GraphRelationKind::DerivedFrom => "derives-from",
        GraphRelationKind::Contradicts => "contradicts",
        GraphRelationKind::Supersedes => "supersedes",
        GraphRelationKind::Supports => "supports",
        GraphRelationKind::Related => "related",
    }
}
fn material_id(from: &str, to: &str, kind: GraphRelationKind) -> Result<String> {
    Ok(format!(
        "legacy-link-{:x}",
        Sha256::digest(serde_json::to_vec(&(from, to, kind))?)
    ))
}
fn material_domain(from: &GraphDomain, to: &GraphDomain) -> Result<GraphDomain> {
    if from.can_reference(to) {
        Ok(from.clone())
    } else if to.can_reference(from) {
        Ok(to.clone())
    } else {
        anyhow::bail!("材料端点权限域不兼容")
    }
}
fn material_evidence(source: &SourceDocument) -> GraphEvidence {
    let quote: String = source.entry.body.chars().take(2048).collect();
    GraphEvidence {
        source_id: source.meta.id.clone(),
        source_version: source.entry_version(),
        field: SourceField::Body,
        start_byte: 0,
        end_byte: quote.len(),
        quote,
        confidence: source.entry.confidence,
        stance: EvidenceStance::Supports,
    }
}

impl MemoryStore {
    /// 旧memory_link保持材料关系协议，但双端、反向引用和每次交付均按完整Agent域
    /// 核对。只过滤返回值，不把可见来源的links_of原清单直接交给模型。
    pub fn graph_legacy_links(
        &self,
        context: &GraphAgentContext,
        id: &str,
    ) -> Result<Vec<serde_json::Value>> {
        let _guard = self.write_lock.lock();
        self.graph_material_links_locked(Some(context), id)
    }

    pub fn graph_link_legacy_sources(
        &self,
        context: &GraphAgentContext,
        from: &str,
        to: &str,
        relation: &str,
    ) -> Result<()> {
        let _guard = self.write_lock.lock();
        self.graph_link_material_sources_locked(Some(context), from, to, relation)
    }

    /// 共享兼容服务；调用者须已持MemoryStore写锁。None仅供原宿主治理入口，
    /// 不是Agent的默认管理视角。LINKS只读保留未接纳历史，不再双写。
    pub(in crate::memory) fn graph_material_links_locked(
        &self,
        context: Option<&GraphAgentContext>,
        id: &str,
    ) -> Result<Vec<serde_json::Value>> {
        self.ensure_content_available()?;
        super::model::reference(id)?;
        let entry_for = |id: &str| -> Result<Option<MemoryEntry>> {
            Ok(self.get_entry_verified_locked(id)?.filter(|entry| {
                !entry.is_learning()
                    && context
                        .is_none_or(|context| context.can_read(&GraphDomain::from_legacy(entry)))
            }))
        };
        ensure!(entry_for(id)?.is_some(), "材料不存在或不在当前执行范围内");
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let snapshot = {
            let state = graph.inner.state.lock();
            MemoryGraphStore::ensure_readable(&state)?;
            state.snapshot.clone()
        };
        let key = |from: &str, to: &str, label: &str, domain: &GraphDomain| {
            serde_json::to_string(&(from, to, label, domain))
        };
        let mut shadowed = BTreeSet::new();
        let mut result = BTreeMap::new();
        for relation in snapshot.relations.values() {
            let (GraphNodeRef::Source(from), GraphNodeRef::Source(to)) =
                (&relation.from, &relation.to)
            else {
                continue;
            };
            if from != id && to != id {
                continue;
            }
            if context.is_some_and(|context| !context.can_read(&relation.meta.domain)) {
                continue;
            }
            let label = material_label(relation.kind);
            let key = key(from, to, label, &relation.meta.domain)?;
            // 包括forgotten/pending墓碑：旧文件里的同一材料边不能将其复活。
            shadowed.insert(key.clone());
            if relation.meta.status != GraphStatus::Active {
                continue;
            }
            let mut endpoints_current = true;
            for endpoint in [from, to] {
                let Some(source) = snapshot.sources.get(endpoint) else {
                    endpoints_current = false;
                    break;
                };
                let Some(entry) = entry_for(endpoint)? else {
                    endpoints_current = false;
                    break;
                };
                if source.meta.status != GraphStatus::Active
                    || !same_source_content(&source.entry, &entry)
                {
                    endpoints_current = false;
                    break;
                }
            }
            if !endpoints_current {
                continue;
            }
            let mut supported = false;
            for evidence in &relation.evidence {
                if evidence.stance != EvidenceStance::Supports {
                    continue;
                }
                let Some(source) = snapshot.sources.get(&evidence.source_id) else {
                    continue;
                };
                let Some(entry) = entry_for(&evidence.source_id)? else {
                    continue;
                };
                if source.meta.status == GraphStatus::Active
                    && evidence.source_version == source.entry_version()
                    && same_source_content(&source.entry, &entry)
                    && evidence.validate(&snapshot.sources).is_ok()
                {
                    supported = true;
                    break;
                }
            }
            if supported {
                let created_at = i64::try_from(relation.meta.recorded_at_ms)
                    .ok()
                    .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                    .context("材料关系时间无效")?
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                result.insert(key, serde_json::json!({"from":from,"to":to,"relation":label,"createdAt":created_at}));
            }
        }
        // 不调用links_of_locked，供原CRUD接线时避免递归。仅读旧集合，缺失时
        // 不建LINKS目录；先授权分桶来源，隐藏来源不贡献返回值/截断或读取预算。
        let directory = self.dir.join(super::super::LINKS);
        let entries = match std::fs::symlink_metadata(&directory) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir() && !metadata.file_type().is_symlink(),
                    "旧材料关系集合不是常规目录"
                );
                Some(std::fs::read_dir(&directory)?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let mut legacy = Vec::new();
        let mut input_bytes = 0usize;
        let mut rows = 0usize;
        for path in entries.into_iter().flatten() {
            let path = path?.path();
            if path
                .extension()
                .is_none_or(|extension| extension != "jsonl")
            {
                continue;
            }
            let Some(bucket) = path.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            if super::model::reference(bucket).is_err() || entry_for(bucket)?.is_none() {
                continue;
            }
            let Some(bytes) = super::store::read_bytes(&path, 1024 * 1024)? else {
                continue;
            };
            input_bytes = input_bytes.saturating_add(bytes.len());
            ensure!(input_bytes <= MAX_GRAPH_BYTES, "材料关系读取超过字节硬上限");
            ensure!(
                bytes.is_empty() || bytes.ends_with(b"\n"),
                "旧材料关系尾行不完整，不能交付部分清单"
            );
            for line in std::str::from_utf8(&bytes)?
                .lines()
                .filter(|line| !line.trim().is_empty())
            {
                rows += 1;
                ensure!(rows <= MAX_GRAPH_RECORDS * 4, "材料关系读取超过行数硬上限");
                let link: serde_json::Value = serde_json::from_str(line)?;
                if link.get("from").and_then(|value| value.as_str()) == Some(bucket)
                    && (bucket == id || link.get("to").and_then(|value| value.as_str()) == Some(id))
                {
                    legacy.push(link);
                }
            }
        }
        for link in legacy {
            let Some(from) = link.get("from").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(to) = link.get("to").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(label) = link.get("relation").and_then(|v| v.as_str()) else {
                continue;
            };
            if (from != id && to != id) || from == to || super::model::text(label, 64).is_err() {
                continue;
            }
            let (Some(from_entry), Some(to_entry)) = (entry_for(from)?, entry_for(to)?) else {
                continue;
            };
            let Ok(domain) = material_domain(
                &GraphDomain::from_legacy(&from_entry),
                &GraphDomain::from_legacy(&to_entry),
            ) else {
                continue;
            };
            let label = material_kind(label).map(material_label).unwrap_or(label);
            let key = key(from, to, label, &domain)?;
            if !shadowed.contains(&key) {
                result.entry(key).or_insert(link);
            }
        }
        Ok(result.into_values().take(128).collect())
    }

    pub(in crate::memory) fn graph_link_material_sources_locked(
        &self,
        context: Option<&GraphAgentContext>,
        from: &str,
        to: &str,
        relation: &str,
    ) -> Result<()> {
        self.ensure_content_available()?;
        super::model::reference(from)?;
        super::model::reference(to)?;
        ensure!(from != to, "材料关系不能指向自身");
        super::model::text(relation, 64)?;
        let kind = material_kind(relation).context(
            "材料关系仅支持derives-from/derived_from、contradicts、supersedes、supports、related",
        )?;
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let snapshot = {
            let state = graph.inner.state.lock();
            MemoryGraphStore::ensure_readable(&state)?;
            state.snapshot.clone()
        };
        let mut sources = Vec::new();
        let mut changes = Vec::new();
        let now_ms = chrono::Utc::now().timestamp_millis().max(1) as u64;
        for id in [from, to] {
            let entry = self
                .get_entry_verified_locked(id)?
                .context("材料不存在或不在当前执行范围内")?;
            let domain = GraphDomain::from_legacy(&entry);
            ensure!(
                !entry.is_learning() && context.is_none_or(|context| context.can_read(&domain)),
                "材料不存在或不在当前执行范围内"
            );
            let previous = snapshot.sources.get(id);
            if let Some(old) = previous {
                ensure!(
                    old.meta.domain == domain,
                    "来源归属已改变，须专用显式修复服务，不能通过材料关联搬域"
                );
                if old.meta.status == GraphStatus::Active && same_source_content(&old.entry, &entry)
                {
                    sources.push(old.clone());
                    continue;
                }
                ensure!(
                    old.entry_version() < entry.version_label(),
                    "不能用同版本材料关联恢复或替换图来源"
                );
            }
            let expected = previous.map_or(0, |source| source.meta.revision);
            let source = SourceDocument {
                meta: GraphMeta {
                    id: id.into(),
                    revision: expected.checked_add(1).context("来源图版本耗尽")?,
                    domain,
                    recorded_at_ms: now_ms,
                    status: GraphStatus::Active,
                    protected: entry.pinned,
                },
                entry,
                extraction: GraphExtractionState::Pending,
            };
            source.validate()?;
            changes.push(GraphChange {
                expected_revision: expected,
                value: GraphRecord::Source(source.clone()),
            });
            sources.push(source);
        }
        let domain = material_domain(&sources[0].meta.domain, &sources[1].meta.domain)?;
        if let Some(existing) = snapshot.relations.values().find(|value| {
            value.kind == kind
                && value.from == GraphNodeRef::Source(from.into())
                && value.to == GraphNodeRef::Source(to.into())
                && value.meta.domain == domain
        }) {
            ensure!(
                existing.meta.status == GraphStatus::Active,
                "该材料关系已有图治理状态，须显式管理恢复，旧工具不能复活墓碑"
            );
            ensure!(
                changes.is_empty()
                    && existing
                        .evidence
                        .iter()
                        .any(|e| e.stance == EvidenceStance::Supports
                            && sources.iter().any(|source| source.meta.id == e.source_id
                                && source.entry_version() == e.source_version)),
                "原材料关系支持已变化，须显式核对来源和图关系"
            );
            return Ok(());
        }
        let relation = GraphRelation {
            meta: GraphMeta {
                id: material_id(from, to, kind)?,
                revision: 1,
                domain,
                recorded_at_ms: now_ms,
                status: GraphStatus::Active,
                protected: true,
            },
            kind,
            from: GraphNodeRef::Source(from.into()),
            to: GraphNodeRef::Source(to.into()),
            evidence: vec![material_evidence(&sources[0])],
        };
        ensure!(
            snapshot.record(&relation.meta.id).is_none(),
            "材料关系稳定ID冲突，须显式核对"
        );
        changes.push(GraphChange {
            expected_revision: 0,
            value: GraphRecord::Relation(relation.clone()),
        });
        struct MaterialOwner<'a> {
            sources: &'a [SourceDocument],
            relation: &'a GraphRelation,
        }
        impl GraphMutationAuthority for MaterialOwner<'_> {
            fn check_change(&self, _: Option<&GraphRecord>, next: &GraphRecord) -> Result<()> {
                let expected = match next {
                    GraphRecord::Source(source) => self
                        .sources
                        .iter()
                        .find(|value| value.meta.id == source.meta.id)
                        .cloned()
                        .map(GraphRecord::Source),
                    GraphRecord::Relation(_) => Some(GraphRecord::Relation(self.relation.clone())),
                    _ => None,
                }
                .context("材料关联不能创建实体事实或修改其他来源")?;
                ensure!(
                    serde_json::to_vec(next)? == serde_json::to_vec(&expected)?,
                    "材料关联偏离已核验双端及关系"
                );
                Ok(())
            }
        }
        graph.commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision: snapshot.revision,
                recorded_at_ms: now_ms,
                reason: "旧入口显式关联本次双端材料，统一图事实源且不抽取模型".into(),
                changes,
                migration: None,
            },
            &MaterialOwner {
                sources: &sources,
                relation: &relation,
            },
        )?;
        Ok(())
    }

    /// 词项和同模型空间向量先生成合法来源种子；没有可用图时明确回到原来源，
    /// 不把空图/损坏/未知格式解释成记忆不存在，也不写图或触发提取。
    pub fn graph_recall_with_model(
        &self,
        context: &GraphAgentContext,
        query: &str,
        limit: usize,
        embedding: Option<(&str, &[f32])>,
        at_ms: u64,
        limits: GraphQueryLimits,
    ) -> Result<GraphRecallResult> {
        let learning_visible = |entry: &MemoryEntry| Ok(!entry.is_learning());
        self.graph_recall_with_model_checked(
            context,
            query,
            limit,
            embedding,
            at_ms,
            limits,
            &learning_visible,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Recall validates query bounds, model space, time, visibility and graph authority in one operation."
    )]
    pub(crate) fn graph_recall_with_model_checked(
        &self,
        context: &GraphAgentContext,
        query: &str,
        limit: usize,
        embedding: Option<(&str, &[f32])>,
        at_ms: u64,
        limits: GraphQueryLimits,
        learning_visible: &dyn Fn(&MemoryEntry) -> Result<bool>,
    ) -> Result<GraphRecallResult> {
        ensure!(
            (1..=32).contains(&limit) && at_ms > 0,
            "图召回种子或时间超限"
        );
        limits.validate()?;
        ensure!(query.chars().count() <= 4096, "图召回查询文本超限");
        if let Some((model, vector)) = embedding {
            ensure!(
                !model.trim().is_empty()
                    && !vector.is_empty()
                    && vector.len() <= 16_384
                    && vector.iter().all(|value| value.is_finite()),
                "图召回模型空间或向量无效"
            );
        }
        let candidates =
            self.recall_graph_seeds_checked(context, query, limit, embedding, learning_visible)?;
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let mut hits = Vec::new();
        for mut hit in candidates {
            if let Some(current) = self.get_entry_verified_locked(&hit.entry.id)? {
                if same_source_content(&current, &hit.entry)
                    && context.can_read(&GraphDomain::from_legacy(&current))
                    && (!current.is_learning() || learning_visible(&current)?)
                {
                    hit.entry = current;
                    hits.push(hit);
                }
            }
        }
        let fallback = |reason| GraphRecallResult {
            hits: hits.clone(),
            graph: GraphNeighborhood::default(),
            source_only_reason: Some(reason),
        };
        let graph = match MemoryGraphStore::open_for_operation(&self.dir) {
            Ok(graph) => graph,
            Err(_) => return Ok(fallback(GraphSourceOnlyReason::StorageUnavailable)),
        };
        match graph.management_availability() {
            Ok(GraphAvailability::SourceOnly) => {
                return Ok(fallback(GraphSourceOnlyReason::NoCommittedGraph))
            }
            Ok(GraphAvailability::Unsupported { .. }) => {
                return Ok(fallback(GraphSourceOnlyReason::UnsupportedVersion))
            }
            Err(_) => return Ok(fallback(GraphSourceOnlyReason::StorageUnavailable)),
            Ok(GraphAvailability::Ready { .. }) => (),
        }
        let seeds = hits
            .iter()
            .map(|hit| GraphNodeRef::Source(hit.entry.id.clone()))
            .collect();
        let seed_scores = hits
            .iter()
            .map(|hit| (GraphNodeRef::Source(hit.entry.id.clone()), hit.score))
            .collect();
        let neighborhood = match graph.query_agent(
            context,
            &GraphQuery {
                seeds,
                seed_scores,
                search: None,
                include_inactive: false,
                at_ms,
                limits,
            },
            &CurrentSources {
                store: self,
                learning_visible: Some(learning_visible),
            },
        ) {
            Ok(neighborhood) => neighborhood,
            Err(_) => return Ok(fallback(GraphSourceOnlyReason::StorageUnavailable)),
        };
        let source_only_reason = neighborhood
            .source_only
            .then_some(GraphSourceOnlyReason::NoVisibleFacts);
        Ok(GraphRecallResult {
            hits,
            graph: neighborhood,
            source_only_reason,
        })
    }

    pub fn graph_query_agent(
        &self,
        context: &GraphAgentContext,
        query: &GraphQuery,
    ) -> Result<GraphNeighborhood> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let learning_visible = |entry: &MemoryEntry| Ok(!entry.is_learning());
        MemoryGraphStore::open_for_operation(&self.dir)?.query_agent(
            context,
            query,
            &CurrentSources {
                store: self,
                learning_visible: Some(&learning_visible),
            },
        )
    }
    pub fn graph_query_management(
        &self,
        authority: &dyn GraphManagementAuthority,
        query: &GraphQuery,
    ) -> Result<GraphManagementResult> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let learning_visible = |_entry: &MemoryEntry| Ok(true);
        MemoryGraphStore::open_for_operation(&self.dir)?.query_management(
            authority,
            query,
            &CurrentSources {
                store: self,
                learning_visible: Some(&learning_visible),
            },
        )
    }
    pub fn graph_migration_preflight(
        &self,
        authority: &dyn GraphManagementAuthority,
    ) -> Result<GraphMigrationPreflight> {
        let _guard = self.write_lock.lock();
        Ok(self.legacy_graph_plan(authority)?.summary)
    }

    /// 每批至多128条，来源/旧材料边与游标在同一图提交中发布。调用须显式携带
    /// 当前 graph revision 和预检摘要；中断重开从已发布checkpoint继续，不删旧库。
    pub fn graph_accept_legacy_batch(
        &self,
        authority: &dyn GraphManagementAuthority,
        expected_revision: u64,
        fingerprint: &str,
        batch_size: usize,
        resume: bool,
        now_ms: u64,
    ) -> Result<GraphMigrationCheckpoint> {
        ensure!(
            (1..=128).contains(&batch_size) && now_ms > 0,
            "迁移批次或时间无效"
        );
        let _guard = self.write_lock.lock();
        let plan = self.legacy_graph_plan(authority)?;
        ensure!(
            plan.summary.fingerprint == fingerprint,
            "旧来源已变化，请显式重新预检"
        );
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let snapshot = {
            let state = graph.inner.state.lock();
            MemoryGraphStore::ensure_readable(&state)?;
            if state.snapshot.revision != expected_revision {
                return Err(GraphConflict.into());
            }
            state.snapshot.clone()
        };
        if let Some(previous) = &snapshot.migration {
            for domain in &previous.scope_domains {
                if !authority.can_read_domain(domain)? {
                    return Err(GraphAccessDenied.into());
                }
            }
        }
        let mut progress = match &snapshot.migration {
            Some(previous) if previous.fingerprint == fingerprint => {
                ensure!(
                    previous.state != GraphMigrationState::Paused || resume,
                    "迁移已暂停，须显式继续"
                );
                previous.clone()
            }
            Some(previous) if previous.state == GraphMigrationState::Running => {
                anyhow::bail!("须先暂停原迁移，再重新预检")
            }
            _ => GraphMigrationCheckpoint {
                id: uuid::Uuid::new_v4().to_string(),
                fingerprint: fingerprint.into(),
                scope_domains: plan
                    .sources
                    .iter()
                    .map(|s| s.meta.domain.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                state: GraphMigrationState::Running,
                accepted_sources: 0,
                total_sources: plan.sources.len(),
                last_source_id: None,
                accepted_links: 0,
                total_links: plan.links.len(),
            },
        };
        if progress.state == GraphMigrationState::Complete {
            return Ok(progress);
        }
        let mut changes = Vec::new();
        let mut remaining = batch_size;
        while progress.accepted_sources < plan.sources.len() && remaining > 0 {
            let mut source = plan.sources[progress.accepted_sources].clone();
            source.meta.recorded_at_ms = now_ms;
            let previous = snapshot.sources.get(&source.meta.id);
            // 已接纳的同一来源不重复写，不覆盖人工处理或完成状态。
            let unchanged = previous.is_some_and(|old| {
                same_source_content(&old.entry, &source.entry)
                    && old.meta.status == source.meta.status
            });
            if !unchanged {
                let expected = previous.map_or(0, |v| v.meta.revision);
                source.meta.revision = expected.checked_add(1).context("来源版本耗尽")?;
                changes.push(GraphChange {
                    expected_revision: expected,
                    value: GraphRecord::Source(source.clone()),
                });
            }
            progress.last_source_id = Some(source.meta.id);
            progress.accepted_sources += 1;
            remaining -= 1;
        }
        // 所有材料端点接纳后再处理旧link，不用临时孤边充当正式关系。
        while progress.accepted_sources == plan.sources.len()
            && progress.accepted_links < plan.links.len()
            && remaining > 0
        {
            let mut relation = plan.links[progress.accepted_links].clone();
            relation.meta.recorded_at_ms = now_ms;
            if let Some(old) = snapshot.relations.get(&relation.meta.id) {
                ensure!(
                    old.kind == relation.kind && old.from == relation.from && old.to == relation.to,
                    "旧关系 ID 内容冲突"
                );
            } else {
                changes.push(GraphChange {
                    expected_revision: 0,
                    value: GraphRecord::Relation(relation),
                });
            }
            progress.accepted_links += 1;
            remaining -= 1;
        }
        progress.state = if progress.accepted_sources == progress.total_sources
            && progress.accepted_links == progress.total_links
        {
            GraphMigrationState::Complete
        } else {
            GraphMigrationState::Running
        };
        graph.commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision,
                recorded_at_ms: now_ms,
                reason: "显式接纳旧记忆来源及材料关系；不运行模型抽取".into(),
                changes,
                migration: Some(progress.clone()),
            },
            &LegacyOwner { plan: &plan },
        )?;
        Ok(progress)
    }

    pub fn graph_pause_legacy_migration(
        &self,
        authority: &dyn GraphManagementAuthority,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<GraphMigrationCheckpoint> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let mut progress = {
            let state = graph.inner.state.lock();
            MemoryGraphStore::ensure_readable(&state)?;
            if state.snapshot.revision != expected_revision {
                return Err(GraphConflict.into());
            }
            state.snapshot.migration.clone().context("没有可暂停迁移")?
        };
        ensure!(
            progress.state != GraphMigrationState::Complete,
            "迁移已经完整接纳"
        );
        // 原材料变化时仍允许暂停，但当前管理域不能借此改另一个范围的checkpoint。
        for domain in &progress.scope_domains {
            ensure!(authority.can_read_domain(domain)?, "当前无权暂停原迁移范围");
        }
        if progress.state == GraphMigrationState::Paused {
            return Ok(progress);
        }
        progress.state = GraphMigrationState::Paused;
        struct PauseOwner<'a> {
            progress: &'a GraphMigrationCheckpoint,
        }
        impl GraphMutationAuthority for PauseOwner<'_> {
            fn check_change(&self, _: Option<&GraphRecord>, _: &GraphRecord) -> Result<()> {
                anyhow::bail!("暂停不得修改记录")
            }
            fn check_migration(
                &self,
                _: Option<&GraphMigrationCheckpoint>,
                next: &GraphMigrationCheckpoint,
            ) -> Result<()> {
                ensure!(next == self.progress, "暂停状态不符");
                Ok(())
            }
        }
        graph.commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision,
                recorded_at_ms: now_ms,
                reason: "显式暂停旧来源接纳".into(),
                changes: vec![],
                migration: Some(progress.clone()),
            },
            &PauseOwner {
                progress: &progress,
            },
        )?;
        Ok(progress)
    }

    fn legacy_graph_plan(&self, authority: &dyn GraphManagementAuthority) -> Result<LegacyPlan> {
        self.ensure_content_available()?;
        let mut all = BTreeMap::new();
        let mut fingerprint = Sha256::new();
        let mut input_bytes = 0usize;
        let reserve = |total: &mut usize, bytes: usize| -> Result<()> {
            *total = total.saturating_add(bytes);
            ensure!(
                *total <= MAX_GRAPH_BYTES,
                "隔离预检输入超过单次字节硬上限，不返回部分预检"
            );
            Ok(())
        };
        for (collection, status) in [
            (super::super::ENTRIES, GraphStatus::Active),
            (super::super::TOMBSTONES, GraphStatus::Forgotten),
        ] {
            let directory = self.dir.join(collection);
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for path in entries {
                let path = path?.path();
                if path.extension().is_none_or(|v| v != "json") {
                    continue;
                }
                let bytes =
                    super::store::read_bytes(&path, 1024 * 1024)?.context("预检来源消失")?;
                reserve(&mut input_bytes, bytes.len())?;
                let entry: MemoryEntry = serde_json::from_slice(&bytes)?;
                super::model::reference(&entry.id)?;
                ensure!(
                    path.file_stem().and_then(|v| v.to_str()) == Some(entry.id.as_str()),
                    "旧记忆文件名和ID不符"
                );
                if status == GraphStatus::Forgotten && all.contains_key(&entry.id) {
                    continue;
                }
                ensure!(
                    all.len() < MAX_GRAPH_RECORDS,
                    "旧记忆数量超过本次图接纳硬上限"
                );
                all.insert(entry.id.clone(), (entry, status));
            }
        }
        let all_ids: BTreeSet<_> = all.keys().cloned().collect();
        let mut sources = Vec::new();
        let mut history_versions = 0;
        for (id, (entry, status)) in all {
            let domain = GraphDomain::from_legacy(&entry);
            if !authority.can_read_domain(&domain)? {
                continue;
            }
            let source = SourceDocument {
                meta: GraphMeta {
                    id,
                    revision: 1,
                    domain,
                    recorded_at_ms: 1,
                    status,
                    protected: entry.pinned,
                },
                entry,
                extraction: GraphExtractionState::Pending,
            };
            source.validate()?;
            // 检索次数/最后访问和异步向量回填不是内容修订，不应使分页迁移失去快照。
            let mut logical_source = source.clone();
            logical_source.entry.access_count = 0;
            logical_source.entry.last_accessed_at = None;
            logical_source.entry.embedding = None;
            logical_source.entry.model_embeddings.clear();
            fingerprint.update(serde_json::to_vec(&logical_source)?);
            let history_path = self
                .dir
                .join(super::super::HISTORY)
                .join(format!("{}.jsonl", source.meta.id));
            let mut history_rows = Vec::new();
            if let Some(bytes) = super::store::read_bytes(&history_path, 8 * 1024 * 1024)? {
                reserve(&mut input_bytes, bytes.len())?;
                ensure!(
                    bytes.is_empty() || bytes.ends_with(b"\n"),
                    "旧版本历史尾行不完整；拒绝局部接纳"
                );
                fingerprint.update(&bytes);
                let history = std::str::from_utf8(&bytes)?;
                let mut versions = BTreeSet::new();
                for line in history.lines().filter(|line| !line.trim().is_empty()) {
                    let row: MemoryHistoryRow = serde_json::from_str(line)?;
                    ensure!(
                        row.version > 0
                            && row.version <= source.entry_version()
                            && versions.insert(row.version),
                        "旧版本历史损坏或重复"
                    );
                    source.entry.validate_history_binding_row(&row)?;
                    history_rows.push(row);
                    history_versions += 1;
                }
                ensure!(
                    history.lines().all(|line| !line.trim().is_empty()),
                    "旧版本历史含空行；拒绝部分接纳"
                );
            }
            source.entry.validate_history_rows(&history_rows)?;
            ensure!(
                (source.meta.status == GraphStatus::Forgotten)
                    == history_rows
                        .last()
                        .is_some_and(|row| row.change == "forgotten"),
                "旧来源状态与遗忘历史不一致"
            );
            sources.push(source);
        }
        let source_map: BTreeMap<_, _> = sources.iter().map(|s| (s.meta.id.clone(), s)).collect();
        let mut links = BTreeMap::new();
        let mut orphan_links = 0;
        let mut unsupported_links = 0;
        let mut link_rows = 0usize;
        for source in &sources {
            let path = self
                .dir
                .join(super::super::LINKS)
                .join(format!("{}.jsonl", source.meta.id));
            let Some(bytes) = super::store::read_bytes(&path, 1024 * 1024)? else {
                continue;
            };
            reserve(&mut input_bytes, bytes.len())?;
            for line in std::str::from_utf8(&bytes)?
                .lines()
                .filter(|line| !line.trim().is_empty())
            {
                link_rows += 1;
                ensure!(
                    link_rows <= MAX_GRAPH_RECORDS * 4,
                    "隔离预检材料关系行超过硬上限"
                );
                let value: serde_json::Value = serde_json::from_str(line)?;
                let Some(from) = value.get("from").and_then(|v| v.as_str()) else {
                    unsupported_links += 1;
                    continue;
                };
                let Some(to) = value.get("to").and_then(|v| v.as_str()) else {
                    unsupported_links += 1;
                    continue;
                };
                if from != source.meta.id {
                    unsupported_links += 1;
                    continue;
                }
                if (all_ids.contains(from) && !source_map.contains_key(from))
                    || (all_ids.contains(to) && !source_map.contains_key(to))
                {
                    continue;
                }
                let Some(target) = source_map.get(to) else {
                    orphan_links += 1;
                    continue;
                };
                let Some(kind) = value
                    .get("relation")
                    .and_then(|v| v.as_str())
                    .and_then(material_kind)
                else {
                    unsupported_links += 1;
                    continue;
                };
                let domain = if source.meta.domain.can_reference(&target.meta.domain) {
                    source.meta.domain.clone()
                } else if target.meta.domain.can_reference(&source.meta.domain) {
                    target.meta.domain.clone()
                } else {
                    unsupported_links += 1;
                    continue;
                };
                if from == to {
                    unsupported_links += 1;
                    continue;
                }
                let id = material_id(from, to, kind)?;
                links.insert(
                    id.clone(),
                    GraphRelation {
                        meta: GraphMeta {
                            id,
                            revision: 1,
                            domain,
                            recorded_at_ms: 1,
                            status: GraphStatus::Active,
                            protected: false,
                        },
                        kind,
                        from: GraphNodeRef::Source(from.into()),
                        to: GraphNodeRef::Source(to.into()),
                        evidence: vec![material_evidence(source)],
                    },
                );
            }
        }
        let links: Vec<_> = links.into_values().collect();
        fingerprint.update(serde_json::to_vec(&links)?);
        ensure!(
            sources.len() + links.len() <= MAX_GRAPH_RECORDS,
            "旧来源与材料边超过图接纳硬上限"
        );
        let summary = GraphMigrationPreflight {
            fingerprint: format!("{:x}", fingerprint.finalize()),
            source_count: sources.len(),
            forgotten_count: sources
                .iter()
                .filter(|s| s.meta.status == GraphStatus::Forgotten)
                .count(),
            unresolved_count: sources
                .iter()
                .filter(|s| {
                    matches!(
                        s.meta.domain.location,
                        GraphLocation::LegacyUnresolved { .. }
                    )
                })
                .count(),
            history_versions,
            material_links: links.len(),
            orphan_links,
            unsupported_links,
        };
        Ok(LegacyPlan {
            summary,
            sources,
            links,
        })
    }
}
