use super::model::*;
use super::store::MemoryGraphStore;
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// 原记忆 owner 持有其同步读取/写入锁调用查询，并核对当前内容版本、归属与遗忘。
/// 没有默认 always-allow 实现；图中曾有一份副本不是当前访问权。
pub trait GraphSourceAuthority {
    fn is_current(&self, source: &SourceDocument) -> Result<bool>;
}
pub trait GraphManagementAuthority {
    fn can_read_domain(&self, domain: &GraphDomain) -> Result<bool>;
}

/// 由执行上下文 owner 提供；不实现 Deserialize，管理范围不能转换成该类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphAgentContext {
    group_id: Option<String>,
    agent_id: Option<String>,
    project_id: Option<String>,
    session_id: Option<String>,
}
impl GraphAgentContext {
    pub fn new(
        group_id: Option<String>,
        agent_id: Option<String>,
        project_id: Option<String>,
        session_id: Option<String>,
    ) -> Result<Self> {
        for id in [&group_id, &agent_id, &project_id, &session_id]
            .into_iter()
            .flatten()
        {
            domain_key(id)?;
        }
        Ok(Self {
            group_id,
            agent_id,
            project_id,
            session_id,
        })
    }
    pub fn can_read(&self, domain: &GraphDomain) -> bool {
        domain
            .group_id
            .as_ref()
            .is_none_or(|id| Some(id) == self.group_id.as_ref())
            && domain
                .agent_id
                .as_ref()
                .is_none_or(|id| Some(id) == self.agent_id.as_ref())
            && match &domain.location {
                GraphLocation::Global => true,
                GraphLocation::Project { project_id } => {
                    Some(project_id) == self.project_id.as_ref()
                }
                GraphLocation::Session {
                    session_id,
                    project_id,
                } => {
                    Some(session_id) == self.session_id.as_ref()
                        && project_id
                            .as_ref()
                            .is_none_or(|id| Some(id) == self.project_id.as_ref())
                }
                GraphLocation::LegacyUnresolved { .. } => false,
            }
    }

    /// 只认会话记录已绑定的项目，不读取进程工作目录/侧栏默认，也不修补旧来源。
    pub fn for_session(session: &crate::types::Session, agent_id: Option<&str>) -> Result<Self> {
        Self::new(
            Some(
                session
                    .memory_partition
                    .clone()
                    .unwrap_or_else(|| session.group_id.clone()),
            ),
            agent_id.map(str::to_owned),
            session.workspace.as_deref().map(project_key).transpose()?,
            Some(session.id.clone()),
        )
    }
}

/// 项目身份来自已有、不可变的会话workspace绑定。仅做命名空间编码，不跟随软链接、
/// 不扫描文件系统；新写入和读取必须使用同一绑定值，旧无归属记录保持未解析。
pub fn project_key(workspace: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    text(workspace, 4096)?;
    Ok(format!(
        "workspace-{:x}",
        Sha256::digest(workspace.as_bytes())
    ))
}

#[derive(Debug, Clone, Copy)]
pub struct GraphQueryLimits {
    pub max_hops: usize,
    pub max_nodes: usize,
    pub max_edges: usize,
    pub max_text_bytes: usize,
}
impl Default for GraphQueryLimits {
    fn default() -> Self {
        Self {
            max_hops: 2,
            max_nodes: 100,
            max_edges: 200,
            max_text_bytes: 12_000,
        }
    }
}
impl GraphQueryLimits {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_hops <= 4
                && (1..=256).contains(&self.max_nodes)
                && (1..=512).contains(&self.max_edges)
                && (256..=64_000).contains(&self.max_text_bytes),
            "图查询超过跳数/节点/关系/文本硬上限"
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct GraphQuery {
    pub seeds: Vec<GraphNodeRef>,
    pub seed_scores: BTreeMap<GraphNodeRef, f64>,
    pub search: Option<String>,
    pub include_inactive: bool,
    pub at_ms: u64,
    pub limits: GraphQueryLimits,
}
impl GraphQuery {
    pub fn validate(&self) -> Result<()> {
        self.limits.validate()?;
        ensure!(
            self.at_ms > 0 && self.seeds.len() <= 32,
            "图查询时间或种子数量无效"
        );
        ensure!(
            self.seed_scores.len() <= 32
                && self
                    .seed_scores
                    .iter()
                    .all(|(seed, score)| self.seeds.contains(seed)
                        && score.is_finite()
                        && (0.0..=1_000_000.0).contains(score)),
            "图种子权重无效"
        );
        for seed in &self.seeds {
            reference(match seed {
                GraphNodeRef::Source(id)
                | GraphNodeRef::Entity(id)
                | GraphNodeRef::Assertion(id) => id,
            })?;
        }
        if let Some(search) = &self.search {
            text(search, 256)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEntityView {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    pub kind: EntityKind,
    pub label: String,
    pub aliases: Vec<String>,
    pub status: GraphStatus,
    pub evidence: Vec<GraphEvidence>,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphAssertionView {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    pub subject: String,
    pub predicate: String,
    pub object: AssertionObject,
    pub valid_time: Option<GraphValidTime>,
    pub status: GraphStatus,
    pub confidence: f64,
    pub support_count: usize,
    pub refute_count: usize,
    pub evidence: Vec<GraphEvidence>,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRelationView {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    pub kind: GraphRelationKind,
    pub from: GraphNodeRef,
    pub to: GraphNodeRef,
    pub status: GraphStatus,
    pub evidence: Vec<GraphEvidence>,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphSourceSummary {
    pub id: String,
    pub entry_version: u64,
    pub title: String,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRecallPath {
    pub seed: GraphNodeRef,
    pub via: Vec<GraphNodeRef>,
    pub score: f64,
    pub reason: String,
}

/// 没有全库计数/度数/全局revision；计数由返回的可见集合计算。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphNeighborhood {
    pub entities: Vec<GraphEntityView>,
    pub assertions: Vec<GraphAssertionView>,
    pub relations: Vec<GraphRelationView>,
    pub sources: Vec<GraphSourceSummary>,
    pub paths: Vec<GraphRecallPath>,
    pub truncated: bool,
    pub source_only: bool,
}
impl Default for GraphNeighborhood {
    fn default() -> Self {
        Self {
            entities: vec![],
            assertions: vec![],
            relations: vec![],
            sources: vec![],
            paths: vec![],
            truncated: false,
            source_only: true,
        }
    }
}

/// 此类型不提供提示注入方法，避免管理视角被误用为执行上下文。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphManagementResult {
    pub revision: u64,
    pub neighborhood: GraphNeighborhood,
}

#[derive(Default)]
pub(super) struct GraphAdjacency {
    outgoing: BTreeMap<String, BTreeSet<String>>,
    incoming: BTreeMap<String, BTreeSet<String>>,
    evidence: BTreeMap<String, BTreeSet<GraphNodeRef>>,
    relations: BTreeMap<GraphNodeRef, BTreeSet<String>>,
}
impl GraphAdjacency {
    pub fn rebuild(graph: &GraphSnapshot) -> Self {
        let mut result = Self::default();
        for assertion in graph.assertions.values() {
            result
                .outgoing
                .entry(assertion.subject.clone())
                .or_default()
                .insert(assertion.meta.id.clone());
            if let AssertionObject::Entity { entity_id } = &assertion.object {
                result
                    .incoming
                    .entry(entity_id.clone())
                    .or_default()
                    .insert(assertion.meta.id.clone());
            }
            for evidence in &assertion.evidence {
                result
                    .evidence
                    .entry(evidence.source_id.clone())
                    .or_default()
                    .insert(GraphNodeRef::Assertion(assertion.meta.id.clone()));
            }
        }
        for entity in graph.entities.values() {
            for evidence in &entity.evidence {
                result
                    .evidence
                    .entry(evidence.source_id.clone())
                    .or_default()
                    .insert(GraphNodeRef::Entity(entity.meta.id.clone()));
            }
        }
        for relation in graph.relations.values() {
            for endpoint in [&relation.from, &relation.to] {
                result
                    .relations
                    .entry(endpoint.clone())
                    .or_default()
                    .insert(relation.meta.id.clone());
            }
        }
        result
    }
}

struct VisibleGraph {
    sources: BTreeMap<String, GraphSourceSummary>,
    entities: BTreeMap<String, GraphEntityView>,
    assertions: BTreeMap<String, GraphAssertionView>,
    relations: BTreeMap<String, GraphRelationView>,
}
impl VisibleGraph {
    fn contains(&self, reference: &GraphNodeRef) -> bool {
        match reference {
            GraphNodeRef::Source(id) => self.sources.contains_key(id),
            GraphNodeRef::Entity(id) => self.entities.contains_key(id),
            GraphNodeRef::Assertion(id) => self.assertions.contains_key(id),
        }
    }
}

impl MemoryGraphStore {
    pub fn query_agent(
        &self,
        context: &GraphAgentContext,
        query: &GraphQuery,
        sources: &dyn GraphSourceAuthority,
    ) -> Result<GraphNeighborhood> {
        ensure!(!query.include_inactive, "Agent召回不能读取管理历史投影");
        self.query_inner(
            query,
            sources,
            &|domain| Ok(context.can_read(domain)),
            false,
        )
        .map(|(_, result)| result)
    }
    pub fn query_management(
        &self,
        authority: &dyn GraphManagementAuthority,
        query: &GraphQuery,
        sources: &dyn GraphSourceAuthority,
    ) -> Result<GraphManagementResult> {
        let (revision, neighborhood) = self.query_inner(
            query,
            sources,
            &|domain| authority.can_read_domain(domain),
            true,
        )?;
        Ok(GraphManagementResult {
            revision,
            neighborhood,
        })
    }

    fn query_inner(
        &self,
        query: &GraphQuery,
        owner: &dyn GraphSourceAuthority,
        can_read: &dyn Fn(&GraphDomain) -> Result<bool>,
        management: bool,
    ) -> Result<(u64, GraphNeighborhood)> {
        query.validate()?;
        let state = self.inner.state.lock();
        Self::ensure_readable(&state)?;
        // 在进入邻接遍历之前逐来源授权；后续每条路径仍只经过这个可见闭包。
        let visible = visible_graph(
            &state.snapshot,
            owner,
            can_read,
            query.at_ms,
            management,
            management && query.include_inactive,
        )?;
        let mut seeds: BTreeSet<GraphNodeRef> = query
            .seeds
            .iter()
            .filter(|seed| visible.contains(seed))
            .cloned()
            .collect();
        if let Some(search) = &query.search {
            let search = search.to_lowercase();
            for entity in visible.entities.values() {
                if entity.label.to_lowercase().contains(&search)
                    || entity
                        .aliases
                        .iter()
                        .any(|v| v.to_lowercase().contains(&search))
                {
                    seeds.insert(GraphNodeRef::Entity(entity.id.clone()));
                }
            }
            for source in visible.sources.values() {
                if source.title.to_lowercase().contains(&search) {
                    seeds.insert(GraphNodeRef::Source(source.id.clone()));
                }
            }
        }
        let mut result = GraphNeighborhood::default();
        let mut queue = VecDeque::new();
        let mut visited = BTreeSet::new();
        let mut scheduled = BTreeSet::new();
        let mut seeds: Vec<_> = seeds.into_iter().collect();
        seeds.sort_by(|a, b| {
            query
                .seed_scores
                .get(b)
                .unwrap_or(&1.0)
                .total_cmp(query.seed_scores.get(a).unwrap_or(&1.0))
                .then(a.cmp(b))
        });
        for seed in seeds {
            let path = GraphRecallPath {
                seed: seed.clone(),
                via: vec![seed.clone()],
                score: query.seed_scores.get(&seed).copied().unwrap_or(1.0),
                reason: "可见来源或实体种子，保留词项/同空间向量排名权重".into(),
            };
            let mut candidate = result.clone();
            add_node(&mut candidate, &seed, &visible);
            candidate.paths.push(path.clone());
            if accept(&mut result, candidate, &query.limits)? {
                scheduled.insert(seed.clone());
                queue.push_back((seed, 0usize, path));
            }
        }
        while let Some((node, depth, path)) = queue.pop_front() {
            if !visited.insert(node.clone()) {
                continue;
            }
            let mut neighbors = BTreeSet::new();
            match &node {
                GraphNodeRef::Source(id) => {
                    for neighbor in state.adjacency.evidence.get(id).into_iter().flatten() {
                        neighbors.insert(neighbor.clone());
                    }
                }
                GraphNodeRef::Entity(id) => {
                    for assertion in state
                        .adjacency
                        .outgoing
                        .get(id)
                        .into_iter()
                        .flatten()
                        .chain(state.adjacency.incoming.get(id).into_iter().flatten())
                    {
                        neighbors.insert(GraphNodeRef::Assertion(assertion.clone()));
                    }
                }
                GraphNodeRef::Assertion(id) => {
                    if let Some(assertion) = visible.assertions.get(id) {
                        neighbors.insert(GraphNodeRef::Entity(assertion.subject.clone()));
                        if let AssertionObject::Entity { entity_id } = &assertion.object {
                            neighbors.insert(GraphNodeRef::Entity(entity_id.clone()));
                        }
                    }
                }
            }
            for neighbor in neighbors {
                // 不可见邻居不影响计数、置信或截断提示。
                let next_depth =
                    depth + usize::from(matches!(&neighbor, GraphNodeRef::Assertion(_)));
                if scheduled.contains(&neighbor)
                    || next_depth > query.limits.max_hops
                    || !visible.contains(&neighbor)
                {
                    continue;
                }
                let mut candidate = result.clone();
                add_node(&mut candidate, &neighbor, &visible);
                let mut next_path = path.clone();
                next_path.via.push(neighbor.clone());
                next_path.score *= 0.65f64.powi((next_depth - depth) as i32)
                    * node_confidence(&neighbor, &visible);
                next_path.reason = "逐跳可见的来源/事实邻接，含跳数衰减".into();
                if !candidate
                    .paths
                    .iter()
                    .any(|p| p.via.last() == Some(&neighbor))
                {
                    candidate.paths.push(next_path.clone());
                }
                if accept(&mut result, candidate, &query.limits)? {
                    scheduled.insert(neighbor.clone());
                    queue.push_back((neighbor, next_depth, next_path));
                }
            }
            for id in state.adjacency.relations.get(&node).into_iter().flatten() {
                let Some(relation) = visible.relations.get(id) else {
                    continue;
                };
                if depth >= query.limits.max_hops {
                    continue;
                }
                let other = if relation.from == node {
                    &relation.to
                } else {
                    &relation.from
                };
                let mut candidate = result.clone();
                add_node(&mut candidate, other, &visible);
                if !candidate.relations.iter().any(|v| v.id == *id) {
                    candidate.relations.push(relation.clone());
                    add_evidence_sources(&mut candidate, &relation.evidence, &visible);
                }
                let mut next_path = path.clone();
                next_path.via.push(other.clone());
                next_path.score *= 0.65;
                next_path.reason = "有可见证据的类型关系".into();
                if !candidate.paths.iter().any(|p| p.via.last() == Some(other)) {
                    candidate.paths.push(next_path.clone());
                }
                if accept(&mut result, candidate, &query.limits)? && scheduled.insert(other.clone())
                {
                    queue.push_back((other.clone(), depth + 1, next_path));
                }
            }
        }
        result.source_only = result.assertions.is_empty();
        Ok((state.snapshot.revision, result))
    }
}

fn visible_graph(
    snapshot: &GraphSnapshot,
    owner: &dyn GraphSourceAuthority,
    can_read: &dyn Fn(&GraphDomain) -> Result<bool>,
    at_ms: u64,
    management: bool,
    include_inactive: bool,
) -> Result<VisibleGraph> {
    let mut sources = BTreeMap::new();
    for source in snapshot.sources.values() {
        if source.meta.status == GraphStatus::Active
            && can_read(&source.meta.domain)?
            && owner.is_current(source)?
        {
            sources.insert(
                source.meta.id.clone(),
                GraphSourceSummary {
                    id: source.meta.id.clone(),
                    entry_version: source.entry_version(),
                    title: source.entry.title.clone(),
                },
            );
        }
    }
    let filter_evidence = |all: &[GraphEvidence]| -> Vec<GraphEvidence> {
        all.iter()
            .filter(|evidence| {
                sources
                    .get(&evidence.source_id)
                    .is_some_and(|source| source.entry_version == evidence.source_version)
                    && evidence.validate(&snapshot.sources).is_ok()
            })
            .cloned()
            .collect()
    };
    let visible_status = |status| {
        include_inactive
            || !matches!(
                status,
                GraphStatus::Forgotten | GraphStatus::Pending | GraphStatus::Superseded
            )
    };
    // 先核对断言的当前可见支持，再为其真实原文定位到的实体补支持闭包。
    // 兼容修复前仅给断言加S2的图；不能因引用了实体ID就让无依据实体可见。
    let mut endpoint_support: BTreeMap<String, Vec<GraphEvidence>> = BTreeMap::new();
    for assertion in snapshot.assertions.values() {
        if !visible_status(assertion.meta.status)
            || !can_read(&assertion.meta.domain)?
            || (!include_inactive
                && assertion
                    .valid_time
                    .as_ref()
                    .is_some_and(|time| !time.contains(at_ms)))
        {
            continue;
        }
        let evidence = filter_evidence(&assertion.evidence);
        for id in std::iter::once(&assertion.subject).chain(match &assertion.object {
            AssertionObject::Entity { entity_id } => Some(entity_id),
            AssertionObject::Literal { .. } => None,
        }) {
            let Some(entity) = snapshot.entities.get(id) else {
                continue;
            };
            if matches!(
                entity.meta.status,
                GraphStatus::Forgotten | GraphStatus::Superseded | GraphStatus::Pending
            ) || !can_read(&entity.meta.domain)?
            {
                continue;
            }
            for support in evidence.iter().filter(|e| entity.is_located_by(e)) {
                let supports = endpoint_support.entry(id.clone()).or_default();
                if !supports.contains(support) && supports.len() < MAX_EVIDENCE_PER_RECORD {
                    supports.push(support.clone());
                }
            }
        }
    }
    let mut entities = BTreeMap::new();
    for entity in snapshot.entities.values() {
        if !visible_status(entity.meta.status) || !can_read(&entity.meta.domain)? {
            continue;
        }
        let mut evidence = filter_evidence(&entity.evidence);
        let directly_supported = evidence
            .iter()
            .any(|e| e.stance == EvidenceStance::Supports);
        if !directly_supported {
            let previous = std::mem::take(&mut evidence);
            evidence.extend(
                endpoint_support
                    .get(&entity.meta.id)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            for item in previous {
                if !evidence.contains(&item) && evidence.len() < MAX_EVIDENCE_PER_RECORD {
                    evidence.push(item);
                }
            }
        }
        for support in endpoint_support.get(&entity.meta.id).into_iter().flatten() {
            if !evidence.contains(support) && evidence.len() < MAX_EVIDENCE_PER_RECORD {
                evidence.push(support.clone());
            }
        }
        if !evidence
            .iter()
            .any(|e| e.stance == EvidenceStance::Supports)
        {
            continue;
        }
        let aliases = entity
            .aliases
            .iter()
            .filter(|alias| {
                evidence.iter().any(|e| {
                    e.stance == EvidenceStance::Supports && e.quote.contains(alias.as_str())
                })
            })
            .cloned()
            .collect();
        entities.insert(
            entity.meta.id.clone(),
            GraphEntityView {
                id: entity.meta.id.clone(),
                revision: management.then_some(entity.meta.revision),
                kind: entity.kind,
                label: entity.label.clone(),
                aliases,
                status: entity.meta.status,
                evidence,
            },
        );
    }
    let mut assertions = BTreeMap::new();
    for assertion in snapshot.assertions.values() {
        if !visible_status(assertion.meta.status)
            || !can_read(&assertion.meta.domain)?
            || !entities.contains_key(&assertion.subject)
            || (!include_inactive
                && assertion
                    .valid_time
                    .as_ref()
                    .is_some_and(|time| !time.contains(at_ms)))
        {
            continue;
        }
        if matches!(&assertion.object, AssertionObject::Entity { entity_id } if !entities.contains_key(entity_id))
        {
            continue;
        }
        let evidence = filter_evidence(&assertion.evidence);
        let support_count = evidence
            .iter()
            .filter(|e| e.stance == EvidenceStance::Supports)
            .map(|e| &e.source_id)
            .collect::<BTreeSet<_>>()
            .len();
        if support_count == 0 {
            continue;
        }
        let refute_count = evidence
            .iter()
            .filter(|e| e.stance == EvidenceStance::Refutes)
            .map(|e| &e.source_id)
            .collect::<BTreeSet<_>>()
            .len();
        let confidence = evidence
            .iter()
            .filter(|e| e.stance == EvidenceStance::Supports)
            .map(|e| e.confidence)
            .fold(0.0f64, f64::max);
        let status = if refute_count > 0
            && matches!(
                assertion.meta.status,
                GraphStatus::Active | GraphStatus::Disputed
            ) {
            GraphStatus::Disputed
        } else if assertion.meta.status == GraphStatus::Disputed && !assertion.meta.protected {
            GraphStatus::Active // 不暴露不可见的反驳来源是否存在。
        } else {
            assertion.meta.status
        };
        assertions.insert(
            assertion.meta.id.clone(),
            GraphAssertionView {
                id: assertion.meta.id.clone(),
                revision: management.then_some(assertion.meta.revision),
                subject: assertion.subject.clone(),
                predicate: assertion.predicate.clone(),
                object: assertion.object.clone(),
                valid_time: assertion.valid_time.clone(),
                status,
                confidence,
                support_count,
                refute_count,
                evidence,
            },
        );
    }
    let mut visible = VisibleGraph {
        sources,
        entities,
        assertions,
        relations: BTreeMap::new(),
    };
    for relation in snapshot.relations.values() {
        if !visible_status(relation.meta.status)
            || !can_read(&relation.meta.domain)?
            || !visible.contains(&relation.from)
            || !visible.contains(&relation.to)
        {
            continue;
        }
        let evidence: Vec<_> = relation
            .evidence
            .iter()
            .filter(|evidence| {
                visible
                    .sources
                    .get(&evidence.source_id)
                    .is_some_and(|source| source.entry_version == evidence.source_version)
                    && evidence.validate(&snapshot.sources).is_ok()
            })
            .cloned()
            .collect();
        if evidence.is_empty() {
            continue;
        }
        visible.relations.insert(
            relation.meta.id.clone(),
            GraphRelationView {
                id: relation.meta.id.clone(),
                revision: management.then_some(relation.meta.revision),
                kind: relation.kind,
                from: relation.from.clone(),
                to: relation.to.clone(),
                status: relation.meta.status,
                evidence,
            },
        );
    }
    // 只用当前可见关系推导冲突/替代，不因私有反驳或后写时间就改变公共结论。
    // 先计算全部可见冲突；有争议/推断起点不能借一条active替代边隐藏旧事实。
    for relation in visible.relations.values() {
        if relation.status != GraphStatus::Active
            || !relation
                .evidence
                .iter()
                .any(|e| e.stance == EvidenceStance::Supports)
            || relation
                .evidence
                .iter()
                .any(|e| e.stance == EvidenceStance::Refutes)
        {
            continue;
        }
        if relation.kind == GraphRelationKind::Contradicts {
            for endpoint in [&relation.from, &relation.to] {
                if let GraphNodeRef::Assertion(id) = endpoint {
                    if let Some(assertion) = visible.assertions.get_mut(id) {
                        if assertion.status == GraphStatus::Active {
                            assertion.status = GraphStatus::Disputed;
                        }
                    }
                }
            }
        }
    }
    let mut superseded = BTreeSet::new();
    let entities = &visible.entities;
    let active_endpoints = |assertion: &GraphAssertionView| {
        std::iter::once(&assertion.subject)
            .chain(match &assertion.object {
                AssertionObject::Entity { entity_id } => Some(entity_id),
                AssertionObject::Literal { .. } => None,
            })
            .all(|id| {
                entities
                    .get(id)
                    .is_some_and(|entity| entity.status == GraphStatus::Active)
            })
    };
    for relation in visible
        .relations
        .values_mut()
        .filter(|r| r.kind == GraphRelationKind::Supersedes && r.status == GraphStatus::Active)
    {
        let (GraphNodeRef::Assertion(from), GraphNodeRef::Assertion(to)) =
            (&relation.from, &relation.to)
        else {
            continue;
        };
        let usable =
            snapshot.has_supersedes_basis(&relation.from, &relation.to, &relation.evidence)
                && relation
                    .evidence
                    .iter()
                    .any(|e| e.stance == EvidenceStance::Supports)
                && !relation
                    .evidence
                    .iter()
                    .any(|e| e.stance == EvidenceStance::Refutes)
                && visible.assertions.get(from).is_some_and(|a| {
                    a.status == GraphStatus::Active
                        && a.support_count > 0
                        && a.refute_count == 0
                        && active_endpoints(a)
                        && a.valid_time
                            .as_ref()
                            .is_some_and(|time| time.contains(at_ms))
                })
                && visible.assertions.get(to).is_some_and(|a| {
                    a.status == GraphStatus::Active
                        && a.support_count > 0
                        && a.refute_count == 0
                        && active_endpoints(a)
                });
        if usable {
            superseded.insert(to.clone());
        } else {
            relation.status = GraphStatus::Pending;
        }
    }
    for id in superseded {
        if include_inactive {
            if let Some(assertion) = visible.assertions.get_mut(&id) {
                assertion.status = GraphStatus::Superseded;
            }
        } else {
            visible.assertions.remove(&id);
        }
    }
    visible.relations.retain(|_, relation| {
        visible_status(relation.status)
            && [&relation.from, &relation.to]
                .into_iter()
                .all(|endpoint| match endpoint {
                    GraphNodeRef::Source(id) => visible.sources.contains_key(id),
                    GraphNodeRef::Entity(id) => visible.entities.contains_key(id),
                    GraphNodeRef::Assertion(id) => visible.assertions.contains_key(id),
                })
    });
    Ok(visible)
}

fn add_node(result: &mut GraphNeighborhood, node: &GraphNodeRef, visible: &VisibleGraph) {
    match node {
        GraphNodeRef::Source(id) => {
            if !result.sources.iter().any(|v| &v.id == id) {
                if let Some(source) = visible.sources.get(id) {
                    result.sources.push(source.clone());
                }
            }
        }
        GraphNodeRef::Entity(id) => {
            if result.entities.iter().any(|v| &v.id == id) {
                return;
            }
            if let Some(entity) = visible.entities.get(id) {
                result.entities.push(entity.clone());
                add_evidence_sources(result, &entity.evidence, visible);
            }
        }
        GraphNodeRef::Assertion(id) => {
            if result.assertions.iter().any(|v| &v.id == id) {
                return;
            }
            if let Some(assertion) = visible.assertions.get(id) {
                add_node(
                    result,
                    &GraphNodeRef::Entity(assertion.subject.clone()),
                    visible,
                );
                if let AssertionObject::Entity { entity_id } = &assertion.object {
                    add_node(result, &GraphNodeRef::Entity(entity_id.clone()), visible);
                }
                result.assertions.push(assertion.clone());
                add_evidence_sources(result, &assertion.evidence, visible);
            }
        }
    }
}
fn add_evidence_sources(
    result: &mut GraphNeighborhood,
    evidence: &[GraphEvidence],
    visible: &VisibleGraph,
) {
    for evidence in evidence {
        add_node(
            result,
            &GraphNodeRef::Source(evidence.source_id.clone()),
            visible,
        );
    }
}
fn node_confidence(node: &GraphNodeRef, visible: &VisibleGraph) -> f64 {
    match node {
        GraphNodeRef::Assertion(id) => visible.assertions.get(id).map_or(0.0, |v| v.confidence),
        _ => 1.0,
    }
}
fn accept(
    result: &mut GraphNeighborhood,
    mut candidate: GraphNeighborhood,
    limits: &GraphQueryLimits,
) -> Result<bool> {
    candidate.source_only = candidate.assertions.is_empty();
    if candidate.entities.len() + candidate.sources.len() > limits.max_nodes
        || candidate.assertions.len() + candidate.relations.len() > limits.max_edges
        || serde_json::to_vec(&candidate)?.len() > limits.max_text_bytes
    {
        result.truncated = true;
        return Ok(false);
    }
    *result = candidate;
    Ok(true)
}
