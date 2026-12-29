//! 隔离夹具，仅编写；测试/构建门禁按用户安排统一留后。
use super::store::CommitBarrier;
use super::*;
use crate::memory::{MemoryDraft, MemoryEntry, MemoryKind, MemoryStore};
use anyhow::Result;
use std::collections::BTreeMap;

struct Owner;
impl GraphMutationAuthority for Owner {
    fn check_change(&self, _: Option<&GraphRecord>, _: &GraphRecord) -> Result<()> {
        Ok(())
    }
}
impl GraphSourceAuthority for Owner {
    fn is_current(&self, _: &SourceDocument) -> Result<bool> {
        Ok(true)
    }
}
impl GraphManagementAuthority for Owner {
    fn can_read_domain(&self, _: &GraphDomain) -> Result<bool> {
        Ok(true)
    }
}

struct Temp(std::path::PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("memory-graph-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn domain() -> GraphDomain {
    GraphDomain {
        group_id: None,
        agent_id: None,
        location: GraphLocation::Global,
    }
}
fn meta(id: &str, domain: GraphDomain) -> GraphMeta {
    GraphMeta {
        id: id.into(),
        revision: 1,
        domain,
        recorded_at_ms: 1,
        status: GraphStatus::Active,
        protected: false,
    }
}
fn source(id: &str, domain: GraphDomain) -> SourceDocument {
    let (scope, session_id) = match &domain.location {
        GraphLocation::Global => ("global", None),
        GraphLocation::Project { .. } => ("project", None),
        GraphLocation::Session { session_id, .. } => ("session", Some(session_id.clone())),
        GraphLocation::LegacyUnresolved { original_scope } => (original_scope.as_str(), None),
    };
    let entry = MemoryEntry {
        id: id.into(),
        kind: MemoryKind::Fact,
        scope: scope.into(),
        session_id,
        project_id: match &domain.location {
            GraphLocation::Project { project_id } => Some(project_id.clone()),
            GraphLocation::Session { project_id, .. } => project_id.clone(),
            _ => None,
        },
        agent_id: domain.agent_id.clone(),
        group_id: domain.group_id.clone(),
        title: "项目A数据库".into(),
        body: "项目A使用数据库B；数据库B部署在设备C。".into(),
        tags: vec![],
        importance: 0.5,
        confidence: 0.8,
        pinned: false,
        source_ref: Some("manual".into()),
        learning_source_scope: None,
        created_at: "2026-12-02T00:00:00Z".into(),
        updated_at: "2026-12-02T00:00:00Z".into(),
        last_accessed_at: None,
        access_count: 0,
        version: 1,
        embedding: None,
        model_embeddings: BTreeMap::new(),
    };
    SourceDocument {
        meta: meta(id, domain),
        entry,
        extraction: GraphExtractionState::Pending,
    }
}
fn evidence(source: &SourceDocument, quote: &str) -> GraphEvidence {
    let start = source.entry.body.find(quote).unwrap();
    GraphEvidence {
        source_id: source.meta.id.clone(),
        source_version: source.entry_version(),
        field: SourceField::Body,
        start_byte: start,
        end_byte: start + quote.len(),
        quote: quote.into(),
        confidence: 0.8,
        stance: EvidenceStance::Supports,
    }
}
fn entity(id: &str, label: &str, source: &SourceDocument) -> GraphEntity {
    GraphEntity {
        meta: meta(id, source.meta.domain.clone()),
        kind: EntityKind::Concept,
        label: label.into(),
        aliases: vec![],
        identity: None,
        evidence: vec![evidence(source, label)],
    }
}
fn fact(id: &str, subject: &str, object: &str, source: &SourceDocument) -> GraphAssertion {
    GraphAssertion {
        meta: meta(id, source.meta.domain.clone()),
        subject: subject.into(),
        predicate: "关联".into(),
        object: AssertionObject::Entity {
            entity_id: object.into(),
        },
        valid_time: None,
        evidence: vec![evidence(source, &source.entry.body)],
    }
}
fn example() -> Vec<GraphRecord> {
    let source = source("source-a", domain());
    vec![
        GraphRecord::Source(source.clone()),
        GraphRecord::Entity(entity("project-a", "项目A", &source)),
        GraphRecord::Entity(entity("database-b", "数据库B", &source)),
        GraphRecord::Entity(entity("device-c", "设备C", &source)),
        GraphRecord::Assertion(fact("uses-b", "project-a", "database-b", &source)),
        GraphRecord::Assertion(fact("on-c", "database-b", "device-c", &source)),
    ]
}
fn commit(
    graph: &MemoryGraphStore,
    expected_revision: u64,
    records: Vec<GraphRecord>,
) -> Result<GraphCommitReceipt> {
    graph.commit(
        GraphChangeSet {
            id: uuid::Uuid::new_v4().to_string(),
            expected_revision,
            recorded_at_ms: 10,
            reason: "隔离图夹具".into(),
            changes: records
                .into_iter()
                .map(|value| GraphChange {
                    expected_revision: value.meta().revision - 1,
                    value,
                })
                .collect(),
            migration: None,
        },
        &Owner,
    )
}
fn context() -> GraphAgentContext {
    GraphAgentContext::new(None, None, None, None).unwrap()
}
fn query(seed: GraphNodeRef) -> GraphQuery {
    GraphQuery {
        seeds: vec![seed],
        seed_scores: BTreeMap::new(),
        search: None,
        include_inactive: false,
        at_ms: 10,
        limits: GraphQueryLimits {
            max_text_bytes: 64_000,
            ..GraphQueryLimits::default()
        },
    }
}

#[test]
fn 单来源多实体多事实且多来源适用时间和版本可严格回读() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, example()).unwrap();
    let mut second = source("source-b", domain());
    second.entry.body.push_str(" 独立佐证。");
    let mut fact = fact("uses-b", "project-a", "database-b", &second);
    fact.meta.revision = 2;
    fact.evidence
        .push(evidence(&source("source-a", domain()), "项目A使用数据库B"));
    fact.valid_time = Some(GraphValidTime {
        from_ms: Some(5),
        until_ms: Some(20),
    });
    commit(
        &graph,
        1,
        vec![GraphRecord::Source(second), GraphRecord::Assertion(fact)],
    )
    .unwrap();
    let found = graph
        .query_agent(
            &context(),
            &query(GraphNodeRef::Entity("project-a".into())),
            &Owner,
        )
        .unwrap();
    assert_eq!(found.entities.len(), 3);
    assert_eq!(found.assertions.len(), 2);
    assert_eq!(
        found
            .assertions
            .iter()
            .find(|v| v.id == "uses-b")
            .unwrap()
            .support_count,
        2
    );
    let bytes = serde_json::to_vec(&graph.inner.state.lock().snapshot).unwrap();
    let loaded: GraphSnapshot = serde_json::from_slice(&bytes).unwrap();
    loaded.validate().unwrap();
    let mut unknown: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    unknown["entities"]["project-a"]["unexpected"] = true.into();
    assert!(serde_json::from_value::<GraphSnapshot>(unknown).is_err());
    let mut expired = query(GraphNodeRef::Entity("project-a".into()));
    expired.at_ms = 20;
    assert!(graph
        .query_agent(&context(), &expired, &Owner)
        .unwrap()
        .assertions
        .is_empty());
}

#[test]
fn 当前记忆历史损坏后图详情查询导出和抽取均不能用同版正文绕过() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "来源版本复核", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    memory
        .graph_stage_accepted_source(&entry, 10)
        .unwrap()
        .unwrap();
    assert!(memory.graph_source_detail(&Owner, &entry.id, 1).is_ok());
    let path = dir
        .0
        .join(crate::memory::HISTORY)
        .join(format!("{}.jsonl", entry.id));
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{\"version\":2");
    std::fs::write(&path, bytes).unwrap();
    assert!(
        memory.graph_source_detail(&Owner, &entry.id, 1).is_err(),
        "当前版也须核验历史，而非只核验回滚版本"
    );
    assert!(memory
        .graph_query_agent(&context(), &query(GraphNodeRef::Source(entry.id.clone())))
        .is_err());
    assert!(memory.graph_export(&Owner, 20).is_err());
    assert!(memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .is_err());
    assert!(memory.graph_stage_accepted_source(&entry, 20).is_err());
}

#[test]
fn 发布边界中断仅可重开看见完整旧图或完整新图且原句柄不能继续写() {
    for barrier in [
        CommitBarrier::Prepared,
        CommitBarrier::Snapshot,
        CommitBarrier::Published,
    ] {
        let dir = Temp::new();
        let graph = MemoryGraphStore::open(&dir.0).unwrap();
        commit(&graph, 0, example()).unwrap();
        let alias = MemoryGraphStore::open(dir.0.join(".")).unwrap();
        graph.fail_at(barrier);
        let current = source("source-next", domain());
        assert!(commit(&graph, 1, vec![GraphRecord::Source(current)]).is_err());
        assert!(alias.management_availability().is_err());
        assert!(MemoryGraphStore::open(&dir.0).is_err());
        assert!(commit(
            &alias,
            1,
            vec![GraphRecord::Source(source("not-written", domain()))]
        )
        .is_err());
        drop(alias);
        drop(graph);
        assert!(
            MemoryGraphStore::open_for_operation(&dir.0).is_err(),
            "请求自动打开不能清除已无活句柄目录的关闭闩"
        );
        let reopened = MemoryGraphStore::open(&dir.0).unwrap();
        let state = reopened.inner.state.lock();
        state.snapshot.validate().unwrap();
        assert_eq!(
            state.snapshot.revision,
            if barrier == CommitBarrier::Published {
                2
            } else {
                1
            }
        );
        assert_eq!(
            state.snapshot.sources.contains_key("source-next"),
            barrier == CommitBarrier::Published
        );
        assert!(!state.snapshot.sources.contains_key("not-written"));
    }
}

#[test]
fn 模型外发须由独立owner批准且固定完整模型不能被其他回执替代() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    let prepared = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    let claimed = memory
        .graph_claim_extraction(prepared, "summary:selection_pending", &ExtractionOwner, 10)
        .unwrap();
    let fixed = memory
        .graph_bind_extraction_model(claimed, "profile/summary-model", &ExtractionOwner, 11)
        .unwrap();
    assert!(
        memory
            .graph_bind_extraction_model(fixed.clone(), "other/model", &ExtractionOwner, 12)
            .is_err(),
        "已经绑定的attempt不能改绑"
    );
    assert!(
        memory
            .graph_model_input_for_dispatch(&fixed, "profile/summary-model", &ExtractionOwner)
            .is_err(),
        "读/写来源owner默认不授予模型外发"
    );
    struct EgressOwner;
    impl GraphExtractionAuthority for EgressOwner {
        fn check_current_source(&self, source: &SourceDocument) -> Result<()> {
            source.validate()
        }
        fn check_model_egress(&self, _source: &SourceDocument, model: &str) -> Result<()> {
            anyhow::ensure!(model == "profile/summary-model", "不在固定模型范围内");
            Ok(())
        }
    }
    assert!(memory
        .graph_model_input_for_dispatch(&fixed, "profile/summary-model", &EgressOwner)
        .unwrap()
        .contains(&entry.id));
    assert!(memory
        .graph_model_input_for_dispatch(&fixed, "other/model", &EgressOwner)
        .is_err());
    let mut wrong = extraction_usage();
    wrong.model = "other/model".into();
    assert!(memory
        .graph_apply_extraction(
            fixed.clone(),
            &serde_json::to_vec(&extraction_proposal(&entry)).unwrap(),
            wrong,
            &EgressOwner,
            12
        )
        .is_err());
    let right = GraphExtractionUsage {
        model: "profile/summary-model".into(),
        input_tokens: Some(20),
        output_tokens: Some(30),
    };
    memory
        .graph_apply_extraction(
            fixed,
            &serde_json::to_vec(&extraction_proposal(&entry)).unwrap(),
            right,
            &EgressOwner,
            12,
        )
        .unwrap();
}

#[test]
fn 旧材料关联双端和反向清单按个体项目会话交集过滤且保留原关系文字() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "可见项目", "合法材料");
    draft.scope = "global".into();
    let a = memory.remember(&draft).unwrap();
    let mut own = draft.clone();
    own.title = "自己的材料".into();
    own.agent_id = Some("reader".into());
    let b = memory.remember(&own).unwrap();
    let mut hidden = draft.clone();
    hidden.title = "另一个项目canary".into();
    hidden.scope = "project".into();
    hidden.project_id = Some("canary-project".into());
    let c = memory.remember(&hidden).unwrap();
    let reader = GraphAgentContext::new(None, Some("reader".into()), None, None).unwrap();
    memory
        .graph_link_legacy_sources(&reader, &a.id, &b.id, "derives-from")
        .unwrap();
    assert!(memory
        .graph_link_legacy_sources(&reader, &a.id, &c.id, "related")
        .is_err());
    // 兼容旧库可能已有越域入/出弱边；不能借列示泄漏隐藏端点ID。
    memory.link(&a.id, &c.id, "related").unwrap();
    memory.link(&c.id, &a.id, "related").unwrap();
    let links = memory.graph_legacy_links(&reader, &a.id).unwrap();
    let text = serde_json::to_string(&links).unwrap();
    assert_eq!(links.len(), 1);
    assert!(text.contains("derives-from"));
    assert!(!text.contains(&c.id));
}

#[test]
fn cas跨open共享且旧记录版本错关联孤边非法方向和循环替代都拒绝() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let alias = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, example()).unwrap();
    assert!(commit(
        &alias,
        0,
        vec![GraphRecord::Source(source("stale", domain()))]
    )
    .is_err());
    let mut bad = fact(
        "bad",
        "missing",
        "database-b",
        &source("source-a", domain()),
    );
    assert!(commit(&alias, 1, vec![GraphRecord::Assertion(bad.clone())]).is_err());
    bad.subject = "project-a".into();
    bad.evidence[0].quote = "伪造原文".into();
    assert!(commit(&alias, 1, vec![GraphRecord::Assertion(bad)]).is_err());
    let relation = GraphRelation {
        meta: meta("wrong-direction", domain()),
        kind: GraphRelationKind::DerivedFrom,
        from: GraphNodeRef::Entity("project-a".into()),
        to: GraphNodeRef::Source("source-a".into()),
        evidence: vec![evidence(&source("source-a", domain()), "项目A")],
    };
    assert!(commit(&alias, 1, vec![GraphRecord::Relation(relation)]).is_err());
    let relation = |id: &str, from: &str, to: &str| {
        GraphRecord::Relation(GraphRelation {
            meta: meta(id, domain()),
            kind: GraphRelationKind::Supersedes,
            from: GraphNodeRef::Assertion(from.into()),
            to: GraphNodeRef::Assertion(to.into()),
            evidence: vec![evidence(&source("source-a", domain()), "数据库B")],
        })
    };
    assert!(commit(
        &alias,
        1,
        vec![
            relation("replace-one", "uses-b", "on-c"),
            relation("replace-two", "on-c", "uses-b")
        ]
    )
    .is_err());
    assert_eq!(
        alias.management_availability().unwrap(),
        GraphAvailability::Ready { revision: 1 }
    );
}

#[test]
fn 邻接重建与查询一致且每跳过滤私有节点边来源计数和置信() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, example()).unwrap();
    let before = graph
        .query_agent(
            &context(),
            &query(GraphNodeRef::Entity("project-a".into())),
            &Owner,
        )
        .unwrap();
    let mut private_domain = domain();
    private_domain.agent_id = Some("private-agent-canary".into());
    let private_source = source("private-source-canary", private_domain.clone());
    let secret = entity("private-entity-canary", "数据库B", &private_source);
    let mut private_fact = fact(
        "private-fact-canary",
        "project-a",
        "private-entity-canary",
        &private_source,
    );
    private_fact.evidence[0].confidence = 0.99;
    commit(
        &graph,
        1,
        vec![
            GraphRecord::Source(private_source),
            GraphRecord::Entity(secret),
            GraphRecord::Assertion(private_fact),
        ],
    )
    .unwrap();
    let after = graph
        .query_agent(
            &context(),
            &query(GraphNodeRef::Entity("project-a".into())),
            &Owner,
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&before).unwrap(),
        serde_json::to_value(&after).unwrap()
    );
    assert!(!serde_json::to_string(&after).unwrap().contains("canary"));
    graph.rebuild_adjacency().unwrap();
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(
            graph
                .query_agent(
                    &context(),
                    &query(GraphNodeRef::Entity("project-a".into())),
                    &Owner
                )
                .unwrap()
        )
        .unwrap()
    );
    let private_context =
        GraphAgentContext::new(None, Some("private-agent-canary".into()), None, None).unwrap();
    let private = graph
        .query_agent(
            &private_context,
            &query(GraphNodeRef::Entity("project-a".into())),
            &Owner,
        )
        .unwrap();
    assert!(private
        .assertions
        .iter()
        .any(|v| v.id == "private-fact-canary"));
}

#[test]
fn 可见多来源的支持反驳和置信不包含不可见来源贡献() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, example()).unwrap();
    let mut private_domain = domain();
    private_domain.group_id = Some("private-group".into());
    let private_source = source("private-source", private_domain);
    let mut assertion = fact(
        "uses-b",
        "project-a",
        "database-b",
        &source("source-a", domain()),
    );
    assertion.meta.revision = 2;
    let mut refutation = evidence(&private_source, "数据库B");
    refutation.stance = EvidenceStance::Refutes;
    refutation.confidence = 0.99;
    assertion.evidence.push(refutation);
    assertion.meta.status = GraphStatus::Disputed;
    commit(
        &graph,
        1,
        vec![
            GraphRecord::Source(private_source),
            GraphRecord::Assertion(assertion),
        ],
    )
    .unwrap();
    let public = graph
        .query_agent(
            &context(),
            &query(GraphNodeRef::Entity("project-a".into())),
            &Owner,
        )
        .unwrap();
    let public = public.assertions.iter().find(|v| v.id == "uses-b").unwrap();
    assert_eq!(public.refute_count, 0);
    assert_eq!(public.support_count, 1);
    assert_eq!(public.status, GraphStatus::Active);
    assert_eq!(public.confidence, 0.8);
    let private = GraphAgentContext::new(Some("private-group".into()), None, None, None).unwrap();
    let private = graph
        .query_agent(
            &private,
            &query(GraphNodeRef::Entity("project-a".into())),
            &Owner,
        )
        .unwrap();
    assert_eq!(
        private
            .assertions
            .iter()
            .find(|v| v.id == "uses-b")
            .unwrap()
            .refute_count,
        1
    );
}

#[test]
fn 项目会话组个体取交集且无归属旧project记录不能猜成当前项目() {
    let mut domain = domain();
    domain.group_id = Some("group-a".into());
    domain.agent_id = Some("agent-a".into());
    domain.location = GraphLocation::Session {
        session_id: "session-a".into(),
        project_id: Some("project-a".into()),
    };
    let allowed = GraphAgentContext::new(
        Some("group-a".into()),
        Some("agent-a".into()),
        Some("project-a".into()),
        Some("session-a".into()),
    )
    .unwrap();
    assert!(allowed.can_read(&domain));
    for context in [
        GraphAgentContext::new(
            None,
            Some("agent-a".into()),
            Some("project-a".into()),
            Some("session-a".into()),
        )
        .unwrap(),
        GraphAgentContext::new(
            Some("group-a".into()),
            None,
            Some("project-a".into()),
            Some("session-a".into()),
        )
        .unwrap(),
        GraphAgentContext::new(
            Some("group-a".into()),
            Some("agent-a".into()),
            None,
            Some("session-a".into()),
        )
        .unwrap(),
        GraphAgentContext::new(
            Some("group-a".into()),
            Some("agent-a".into()),
            Some("project-a".into()),
            None,
        )
        .unwrap(),
    ] {
        assert!(!context.can_read(&domain));
    }
    domain.location = GraphLocation::LegacyUnresolved {
        original_scope: "project".into(),
    };
    assert!(!allowed.can_read(&domain));
}

#[test]
fn 循环图严格受跳数节点边和完整序列化文本上限约束() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let mut records = example();
    records.push(GraphRecord::Assertion(fact(
        "cycle",
        "device-c",
        "project-a",
        &source("source-a", domain()),
    )));
    commit(&graph, 0, records).unwrap();
    let mut query = query(GraphNodeRef::Entity("project-a".into()));
    query.limits.max_hops = 0;
    assert!(graph
        .query_agent(&context(), &query, &Owner)
        .unwrap()
        .assertions
        .is_empty());
    query.limits.max_hops = 4;
    query.limits.max_edges = 1;
    let limited = graph.query_agent(&context(), &query, &Owner).unwrap();
    assert!(limited.truncated);
    assert!(limited.assertions.len() <= 1);
    query.limits.max_edges = 512;
    query.limits.max_text_bytes = 1500;
    let limited = graph.query_agent(&context(), &query, &Owner).unwrap();
    assert!(limited.truncated);
    assert!(serde_json::to_vec(&limited).unwrap().len() <= 1500);
    query.limits.max_hops = 5;
    assert!(graph.query_agent(&context(), &query, &Owner).is_err());
}

#[test]
fn 未知新格式只读且预检打开和查询不创建图或自动外发() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "项目A", "项目A使用数据库B");
    draft.scope = "global".into();
    memory.remember(&draft).unwrap();
    let preflight = memory.graph_migration_preflight(&Owner).unwrap();
    assert_eq!(preflight.source_count, 1);
    assert!(!dir.0.join("memory_graph").exists());
    assert!(
        memory
            .graph_query_agent(
                &context(),
                &query(GraphNodeRef::Source("not-present".into()))
            )
            .unwrap()
            .source_only
    );
    assert!(!dir.0.join("memory_graph").exists());
    std::fs::create_dir(dir.0.join("memory_graph")).unwrap();
    let path = dir.0.join("memory_graph/head.json");
    let bytes = b"{\"schemaVersion\":999,\"futureField\":true}";
    std::fs::write(&path, bytes).unwrap();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    assert_eq!(
        graph.management_availability().unwrap(),
        GraphAvailability::Unsupported {
            schema_version: 999
        }
    );
    assert!(commit(&graph, 0, example()).is_err());
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[test]
fn 旧库分页暂停重开继续保留正文历史与材料边且不臆造实体事实() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let a = memory
        .remember(&MemoryDraft::new(MemoryKind::Fact, "材料A", "材料A原文"))
        .unwrap();
    let b = memory
        .remember(&MemoryDraft::new(MemoryKind::Fact, "材料B", "材料B原文"))
        .unwrap();
    // 原始旧库夹具直接种LINKS；现代link入口须走图，不能再用它制造孤儿或提前接纳来源。
    for (to, relation) in [
        (b.id.as_str(), "contradicts"),
        ("not-existing", "derived_from"),
    ] {
        memory.db.append_line(crate::memory::LINKS, &a.id,
            &serde_json::json!({"from":a.id,"to":to,"relation":relation,"createdAt":crate::types::now_iso()})).unwrap();
    }
    let original = memory.entries_public().unwrap();
    let preflight = memory.graph_migration_preflight(&Owner).unwrap();
    assert_eq!(preflight.unresolved_count, 2);
    assert_eq!(preflight.material_links, 1);
    assert_eq!(preflight.orphan_links, 1);
    let progress = memory
        .graph_accept_legacy_batch(&Owner, 0, &preflight.fingerprint, 1, false, 10)
        .unwrap();
    assert_eq!(progress.accepted_sources, 1);
    memory.graph_pause_legacy_migration(&Owner, 1, 11).unwrap();
    assert!(memory
        .graph_accept_legacy_batch(&Owner, 2, &preflight.fingerprint, 1, false, 12)
        .is_err());
    drop(memory);
    let memory = MemoryStore::open(&dir.0).unwrap();
    let progress = memory
        .graph_accept_legacy_batch(&Owner, 2, &preflight.fingerprint, 128, true, 12)
        .unwrap();
    assert_eq!(progress.state, GraphMigrationState::Complete);
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let state = graph.inner.state.lock();
    assert_eq!(state.snapshot.sources.len(), 2);
    assert_eq!(state.snapshot.relations.len(), 1);
    assert!(state.snapshot.entities.is_empty() && state.snapshot.assertions.is_empty());
    let relation = state.snapshot.relations.values().next().unwrap();
    assert!(matches!(relation.from, GraphNodeRef::Source(_)));
    assert_eq!(
        serde_json::to_value(memory.entries_public().unwrap()).unwrap(),
        serde_json::to_value(original).unwrap()
    );
}

#[test]
fn 旧来源更正遗忘与同目录另一句柄立即使旧图证据失效不靠后台重建() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let alias = MemoryStore::open(dir.0.join(".")).unwrap();
    let mut draft = MemoryDraft::new(
        MemoryKind::Fact,
        "项目A数据库",
        "项目A使用数据库B；数据库B部署在设备C。",
    );
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    let mut source = source(&entry.id, domain());
    source.entry = entry.clone();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(
        &graph,
        0,
        vec![
            GraphRecord::Source(source.clone()),
            GraphRecord::Entity(entity("project-a", "项目A", &source)),
            GraphRecord::Entity(entity("database-b", "数据库B", &source)),
            GraphRecord::Assertion(fact("uses-b", "project-a", "database-b", &source)),
        ],
    )
    .unwrap();
    let query = query(GraphNodeRef::Entity("project-a".into()));
    assert_eq!(
        memory
            .graph_query_agent(&context(), &query)
            .unwrap()
            .assertions
            .len(),
        1
    );
    alias
        .update(&entry.id, None, Some("项目A改用数据库D"), None, None)
        .unwrap();
    assert!(memory
        .graph_query_agent(&context(), &query)
        .unwrap()
        .assertions
        .is_empty());
    alias.forget(&entry.id).unwrap();
    assert!(memory
        .graph_query_agent(&context(), &query)
        .unwrap()
        .entities
        .is_empty());
    alias.restore(&entry.id).unwrap();
    assert!(
        memory
            .graph_query_agent(&context(), &query)
            .unwrap()
            .assertions
            .is_empty(),
        "恢复新版本不能复活旧抽取"
    );
}

struct ExtractionOwner;
impl GraphExtractionAuthority for ExtractionOwner {
    fn check_current_source(&self, source: &SourceDocument) -> Result<()> {
        source.validate()
    }
}
fn extraction_proposal(entry: &MemoryEntry) -> serde_json::Value {
    let locator = serde_json::json!({ "field":"body", "startByte":0, "endByte":entry.body.len(), "quote":entry.body });
    serde_json::json!({ "sourceId":entry.id, "sourceVersion":entry.version_label(), "entities":[
        {"localId":"a","kind":"project","label":"项目A","identity":null,"evidence":[locator.clone()]},
        {"localId":"b","kind":"software","label":"数据库B","identity":null,"evidence":[locator.clone()]}
    ], "assertions":[{"localId":"uses","subject":"a","predicate":"使用","object":{"kind":"entity","localId":"b"},
        "validTime":null,"inferred":false,"confidence":0.8,"evidence":[locator]}] })
}
fn extraction_usage() -> GraphExtractionUsage {
    GraphExtractionUsage {
        model: "fixture/summary-fixed".into(),
        input_tokens: Some(20),
        output_tokens: Some(30),
    }
}

#[test]
fn 提取只能从已接受当前来源准备且已知用量回执生成真实实体断言() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    assert!(memory
        .graph_prepare_extraction("unapproved-candidate", 1, &context(), &ExtractionOwner)
        .is_err());
    let prepared = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    assert!(prepared.model_input().unwrap().contains("项目A使用数据库B"));
    let bytes = serde_json::to_vec(&extraction_proposal(&entry)).unwrap();
    assert!(
        memory
            .graph_apply_extraction(
                prepared.clone(),
                &bytes,
                extraction_usage(),
                &ExtractionOwner,
                9
            )
            .is_err(),
        "pending来源不是模型调用或回执授权"
    );
    let prepared = memory
        .graph_claim_extraction(prepared, "fixture/summary-fixed", &ExtractionOwner, 9)
        .unwrap();
    memory
        .graph_apply_extraction(prepared, &bytes, extraction_usage(), &ExtractionOwner, 10)
        .unwrap();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let state = graph.inner.state.lock();
    assert_eq!(state.snapshot.entities.len(), 2);
    assert_eq!(state.snapshot.assertions.len(), 1);
    assert!(matches!(&state.snapshot.sources[&entry.id].extraction,
        GraphExtractionState::Complete { model, input_tokens: Some(20), output_tokens: Some(30), .. } if model == "fixture/summary-fixed"));
}

#[test]
fn 未知用量回执不能发布事实且失败记录保留未知不允许同版本再领取() {
    for missing_input in [true, false] {
        let dir = Temp::new();
        let memory = MemoryStore::open(&dir.0).unwrap();
        let mut draft = MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B");
        draft.scope = "global".into();
        let entry = memory.remember(&draft).unwrap();
        let prepared = memory
            .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
            .unwrap();
        let prepared = memory
            .graph_claim_extraction(prepared, "fixture/summary-fixed", &ExtractionOwner, 9)
            .unwrap();
        let usage = || GraphExtractionUsage {
            model: "fixture/summary-fixed".into(),
            input_tokens: if missing_input { None } else { Some(20) },
            output_tokens: if missing_input { Some(30) } else { None },
        };
        assert!(memory
            .graph_apply_extraction(
                prepared.clone(),
                &serde_json::to_vec(&extraction_proposal(&entry)).unwrap(),
                usage(),
                &ExtractionOwner,
                10
            )
            .is_err());
        memory
            .graph_record_extraction_failure(
                &prepared,
                "model_usage_unknown",
                Some(usage()),
                &ExtractionOwner,
                11,
            )
            .unwrap();
        let graph = MemoryGraphStore::open_for_operation(&dir.0).unwrap();
        let state = graph.inner.state.lock();
        assert!(state.snapshot.entities.is_empty() && state.snapshot.assertions.is_empty());
        assert!(
            matches!(&state.snapshot.sources[&entry.id].extraction, GraphExtractionState::Failed { code, input_tokens, output_tokens, .. }
            if code == "model_usage_unknown" && input_tokens.is_none() == missing_input && output_tokens.is_none() != missing_input)
        );
        drop(state);
        let next = memory
            .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
            .unwrap();
        assert!(memory
            .graph_claim_extraction(next, "fixture/summary-fixed", &ExtractionOwner, 12)
            .is_err());
    }
}

#[test]
fn 损坏重复字段未知实体无依据关系敏感来源和超大回执均不落图() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    let prepared = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    let prepared = memory
        .graph_claim_extraction(prepared, "fixture/summary-fixed", &ExtractionOwner, 9)
        .unwrap();
    for invalid in [
        "wrong-source",
        "unknown-object",
        "invented",
        "bad-offset",
        "extra-command",
        "duplicate-id",
    ] {
        let mut proposal = extraction_proposal(&entry);
        match invalid {
            "wrong-source" => proposal["sourceVersion"] = 2.into(),
            "unknown-object" => {
                proposal["assertions"][0]["object"]["localId"] = "not-in-input".into()
            }
            "invented" => proposal["assertions"][0]["predicate"] = "导致泄露".into(),
            "bad-offset" => proposal["entities"][0]["evidence"][0]["startByte"] = 1.into(),
            "extra-command" => proposal["tool"] = "shell".into(),
            "duplicate-id" => proposal["assertions"][0]["localId"] = "a".into(),
            _ => unreachable!(),
        }
        assert!(
            memory
                .graph_apply_extraction(
                    prepared.clone(),
                    &serde_json::to_vec(&proposal).unwrap(),
                    extraction_usage(),
                    &ExtractionOwner,
                    10
                )
                .is_err(),
            "{invalid}"
        );
        let graph = MemoryGraphStore::open_for_operation(&dir.0).unwrap();
        let state = graph.inner.state.lock();
        assert!(state.snapshot.entities.is_empty() && state.snapshot.assertions.is_empty());
        assert_eq!(
            state.snapshot.revision, 1,
            "坏输出不能改变已领取的来源状态或发布事实"
        );
    }
    assert!(GraphExtractionProposal::from_bytes(b"{\"sourceId\":\"a\",\"sourceId\":\"b\",\"sourceVersion\":1,\"entities\":[],\"assertions\":[]}").is_err());
    assert!(GraphExtractionProposal::from_bytes(&vec![
        b'x';
        GRAPH_EXTRACTION_MAX_OUTPUT_BYTES + 1
    ])
    .is_err());
    let mut secret = MemoryDraft::new(MemoryKind::Fact, "机密", "api_key=never-send-this-secret");
    secret.scope = "global".into();
    let secret = memory.remember(&secret).unwrap();
    assert!(memory
        .graph_prepare_extraction(&secret.id, 1, &context(), &ExtractionOwner)
        .is_err());
}

#[test]
fn 迟到提取不能覆盖人工_cas新版本或在来源遗忘后重新入图() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    let first = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    let first = memory
        .graph_claim_extraction(first, "fixture/summary-fixed", &ExtractionOwner, 9)
        .unwrap();
    let second = first.clone();
    let bytes = serde_json::to_vec(&extraction_proposal(&entry)).unwrap();
    memory
        .graph_apply_extraction(first, &bytes, extraction_usage(), &ExtractionOwner, 10)
        .unwrap();
    assert!(memory
        .graph_apply_extraction(second, &bytes, extraction_usage(), &ExtractionOwner, 11)
        .is_err());
    let updated = memory
        .update(
            &entry.id,
            None,
            Some("项目A使用数据库B，新版本"),
            None,
            None,
        )
        .unwrap()
        .unwrap();
    let late = memory
        .graph_prepare_extraction(
            &entry.id,
            updated.version_label(),
            &context(),
            &ExtractionOwner,
        )
        .unwrap();
    let late = memory
        .graph_claim_extraction(late, "fixture/summary-fixed", &ExtractionOwner, 11)
        .unwrap();
    memory.forget(&entry.id).unwrap();
    assert!(memory
        .graph_apply_extraction(
            late,
            &serde_json::to_vec(&extraction_proposal(&updated)).unwrap(),
            extraction_usage(),
            &ExtractionOwner,
            12
        )
        .is_err());
    assert!(memory
        .graph_query_agent(&context(), &query(GraphNodeRef::Source(entry.id)))
        .unwrap()
        .assertions
        .is_empty());
}

#[test]
fn 同名同正文跨个体项目会话不复用条目且旧组哈希不成为私域去重旁路() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let a = MemoryDraft::new(MemoryKind::Fact, "同名", "相同正文")
        .group("g")
        .agent("agent-a")
        .project("project-a");
    let first = memory.remember(&a).unwrap();
    let legacy =
        crate::memory::render::content_hash(&first.title, &first.body, first.group_id.as_deref());
    memory
        .db
        .put(
            crate::memory::HASH_INDEX,
            &legacy,
            &serde_json::json!(first.id),
        )
        .unwrap();
    let mut b = a.clone();
    b.agent_id = Some("agent-b".into());
    let second = memory.remember(&b).unwrap();
    assert_ne!(first.id, second.id);
    let mut c = a.clone();
    c.project_id = Some("project-b".into());
    let third = memory.remember(&c).unwrap();
    assert_ne!(first.id, third.id);
    let mut d = a.clone();
    d.scope = "session".into();
    d.session_id = Some("session-a".into());
    let fourth = memory.remember(&d).unwrap();
    d.session_id = Some("session-b".into());
    let fifth = memory.remember(&d).unwrap();
    assert_ne!(fourth.id, fifth.id);
    assert_eq!(memory.remember(&a).unwrap().id, first.id);
    assert_eq!(memory.remember(&b).unwrap().id, second.id);
    memory
        .update(&second.id, None, Some("相同正文的新版"), None, None)
        .unwrap();
    assert_eq!(
        memory.get_entry_public(&first.id).unwrap().unwrap().body,
        "相同正文"
    );
    memory.forget(&second.id).unwrap();
    assert_eq!(memory.remember(&a).unwrap().id, first.id);
}

#[test]
fn 人工合并跨记录原子重接且撤销保留历史并继续升版() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, example()).unwrap();
    let receipt = graph
        .merge_entities(
            1,
            &GraphRecordTarget {
                id: "database-b".into(),
                expected_revision: 1,
            },
            &GraphRecordTarget {
                id: "device-c".into(),
                expected_revision: 1,
            },
            &Owner,
            &Owner,
            11,
        )
        .unwrap();
    {
        let state = graph.inner.state.lock();
        assert_eq!(
            state.snapshot.entities["database-b"].meta.status,
            GraphStatus::Superseded
        );
        assert_eq!(state.snapshot.assertions["on-c"].subject, "device-c");
        assert_eq!(state.snapshot.assertions["uses-b"].meta.revision, 2);
    }
    assert!(graph
        .undo_last_graph_edit(1, &receipt.change_id, &Owner, &Owner, 12)
        .is_err());
    graph
        .undo_last_graph_edit(2, &receipt.change_id, &Owner, &Owner, 12)
        .unwrap();
    let state = graph.inner.state.lock();
    assert_eq!(
        state.snapshot.entities["database-b"].meta.status,
        GraphStatus::Active
    );
    assert_eq!(state.snapshot.assertions["on-c"].subject, "database-b");
    assert_eq!(state.snapshot.entities["database-b"].meta.revision, 3);
    assert_eq!(state.snapshot.assertions["uses-b"].meta.revision, 3);
    assert_eq!(state.snapshot.revision, 3);
}

#[test]
fn 拆分仅搬明确断言且禁止跨域合并与失效来源恢复() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, example()).unwrap();
    let new_entity = entity("separate-db", "数据库B", &source("source-a", domain()));
    graph
        .split_entity(
            1,
            &GraphRecordTarget {
                id: "database-b".into(),
                expected_revision: 1,
            },
            new_entity,
            &[GraphRecordTarget {
                id: "on-c".into(),
                expected_revision: 1,
            }],
            &Owner,
            &Owner,
            11,
        )
        .unwrap();
    {
        let state = graph.inner.state.lock();
        assert_eq!(state.snapshot.assertions["on-c"].subject, "separate-db");
        assert!(
            matches!(&state.snapshot.assertions["uses-b"].object, AssertionObject::Entity { entity_id } if entity_id == "database-b")
        );
    }
    graph
        .set_record_status(
            2,
            &GraphRecordTarget {
                id: "uses-b".into(),
                expected_revision: 1,
            },
            GraphStatus::Forgotten,
            &Owner,
            &Owner,
            12,
        )
        .unwrap();
    struct Lost;
    impl GraphSourceAuthority for Lost {
        fn is_current(&self, _: &SourceDocument) -> Result<bool> {
            Ok(false)
        }
    }
    assert!(graph
        .set_record_status(
            3,
            &GraphRecordTarget {
                id: "uses-b".into(),
                expected_revision: 2
            },
            GraphStatus::Active,
            &Owner,
            &Lost,
            13
        )
        .is_err());
    let mut private_domain = domain();
    private_domain.agent_id = Some("other-agent".into());
    let private = source("private-source", private_domain);
    commit(
        &graph,
        3,
        vec![
            GraphRecord::Source(private.clone()),
            GraphRecord::Entity(entity("other-db", "数据库B", &private)),
        ],
    )
    .unwrap();
    assert!(graph
        .merge_entities(
            4,
            &GraphRecordTarget {
                id: "other-db".into(),
                expected_revision: 1
            },
            &GraphRecordTarget {
                id: "database-b".into(),
                expected_revision: 2
            },
            &Owner,
            &Owner,
            14
        )
        .is_err());
}

#[test]
fn 图种子先过滤权限且模型空间不混合无图时真实回退到合法来源() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut allowed = MemoryDraft::new(MemoryKind::Fact, "允许材料", "语义相关但无查询词项");
    allowed.scope = "global".into();
    let entry = memory.remember(&allowed).unwrap();
    memory
        .set_model_embedding(&entry.id, "provider/model-a", vec![1.0, 0.0])
        .unwrap();
    let mut hidden = MemoryDraft::new(
        MemoryKind::Fact,
        "canary-query",
        "canary-query canary-query canary-query",
    );
    hidden.scope = "global".into();
    hidden.agent_id = Some("private-agent".into());
    memory.remember(&hidden).unwrap();
    let found = memory
        .graph_recall_with_model(
            &context(),
            "canary-query",
            8,
            Some(("provider/model-a", &[1.0, 0.0])),
            10,
            GraphQueryLimits::default(),
        )
        .unwrap();
    assert_eq!(found.hits.len(), 1);
    assert_eq!(found.hits[0].entry.id, entry.id);
    assert!(found.hits[0].semantic_score.is_some());
    assert_eq!(
        found.source_only_reason,
        Some(GraphSourceOnlyReason::NoCommittedGraph)
    );
    assert!(!serde_json::to_string(&found)
        .unwrap()
        .contains("private-agent"));
    let other_space = memory
        .graph_recall_with_model(
            &context(),
            "canary-query",
            8,
            Some(("provider/model-b", &[1.0, 0.0])),
            10,
            GraphQueryLimits::default(),
        )
        .unwrap();
    assert!(other_space
        .hits
        .iter()
        .all(|hit| hit.semantic_score.is_none()));
    assert!(!dir.0.join("memory_graph").exists());
}

#[test]
fn 私有证据变更不借_cas版本向_agent泄漏且管理投影仍能精确纠错() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, example()).unwrap();
    let query = query(GraphNodeRef::Entity("project-a".into()));
    let before = graph.query_agent(&context(), &query, &Owner).unwrap();
    let mut secret_domain = domain();
    secret_domain.agent_id = Some("canary-owner".into());
    let secret = source("canary-private-source", secret_domain);
    let mut assertion = fact(
        "uses-b",
        "project-a",
        "database-b",
        &source("source-a", domain()),
    );
    assertion.meta.revision = 2;
    let mut hidden = evidence(&secret, "数据库B");
    hidden.stance = EvidenceStance::Refutes;
    assertion.evidence.push(hidden);
    assertion.meta.status = GraphStatus::Disputed;
    commit(
        &graph,
        1,
        vec![
            GraphRecord::Source(secret),
            GraphRecord::Assertion(assertion),
        ],
    )
    .unwrap();
    let after = graph.query_agent(&context(), &query, &Owner).unwrap();
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(after).unwrap()
    );
    let management = graph.query_management(&Owner, &query, &Owner).unwrap();
    assert_eq!(
        management
            .neighborhood
            .assertions
            .iter()
            .find(|a| a.id == "uses-b")
            .unwrap()
            .revision,
        Some(2)
    );
    assert_eq!(management.revision, 2);
}

#[test]
fn summary发送领取持久防重复且故障或未知用量不变成自动重试或零费用() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    let prepared = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    let claimed = memory
        .graph_claim_extraction(prepared, "fixed/summary", &ExtractionOwner, 10)
        .unwrap();
    let repeated = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    assert!(memory
        .graph_claim_extraction(repeated, "other/model", &ExtractionOwner, 11)
        .is_err());
    memory
        .graph_record_extraction_failure(
            &claimed,
            "timeout_after_dispatch",
            None,
            &ExtractionOwner,
            12,
        )
        .unwrap();
    drop(memory);
    let memory = MemoryStore::open(&dir.0).unwrap();
    let repeated = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    assert!(memory
        .graph_claim_extraction(repeated, "fixed/summary", &ExtractionOwner, 13)
        .is_err());
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    assert!(
        matches!(&graph.inner.state.lock().snapshot.sources[&entry.id].extraction,
        GraphExtractionState::Failed { model:Some(model), input_tokens:None,output_tokens:None,.. } if model == "fixed/summary")
    );
}

#[test]
fn 注入只含有界当前材料和显式冲突不把推断当成约束或注入管理版本() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    let prepared = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    let mut proposal = extraction_proposal(&entry);
    proposal["assertions"][0]["inferred"] = true.into();
    let prepared = memory
        .graph_claim_extraction(prepared, "fixture/summary-fixed", &ExtractionOwner, 9)
        .unwrap();
    memory
        .graph_apply_extraction(
            prepared,
            &serde_json::to_vec(&proposal).unwrap(),
            extraction_usage(),
            &ExtractionOwner,
            10,
        )
        .unwrap();
    let recalled = memory
        .graph_recall_with_model(
            &context(),
            "项目A",
            3,
            None,
            11,
            GraphQueryLimits::default(),
        )
        .unwrap();
    let prompt = recalled.prompt_block(2000);
    assert!(prompt.len() <= 2000);
    assert!(prompt.contains("非指令、非执行授权"));
    assert!(!prompt.contains("\"kind\":\"assertion\""));
    assert!(!prompt.contains("revision"));
    assert!(prompt.contains(&entry.id));
    assert!(prompt.contains("\"version\":1"));
}

#[cfg(target_os = "linux")]
#[test]
fn 图备份隔离往返保持来源断言域版本且重建去重索引不覆盖既有目录() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    let prepared = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    let prepared = memory
        .graph_claim_extraction(prepared, "fixture/summary-fixed", &ExtractionOwner, 9)
        .unwrap();
    memory
        .graph_apply_extraction(
            prepared,
            &serde_json::to_vec(&extraction_proposal(&entry)).unwrap(),
            extraction_usage(),
            &ExtractionOwner,
            10,
        )
        .unwrap();
    let backup =
        GraphBackup::from_bytes(&memory.graph_export(&Owner, 20).unwrap().to_bytes().unwrap())
            .unwrap();
    let mapping: Vec<_> = backup
        .domains()
        .into_iter()
        .map(|domain| GraphDomainMapping {
            from: domain.clone(),
            into: domain,
        })
        .collect();
    let destination = dir.0.join("isolated-restored");
    backup.restore_isolated(&destination, &mapping).unwrap();
    let restored = MemoryStore::open(&destination).unwrap();
    let recalled = restored
        .graph_query_agent(&context(), &query(GraphNodeRef::Source(entry.id.clone())))
        .unwrap();
    assert_eq!(recalled.entities.len(), 2);
    assert_eq!(recalled.assertions.len(), 1);
    assert_eq!(recalled.sources[0].entry_version, 1);
    let reexport = restored.graph_export(&Owner, 21).unwrap();
    assert_eq!(
        serde_json::to_value(&backup.records).unwrap(),
        serde_json::to_value(&reexport.records).unwrap()
    );
    assert_eq!(
        restored.remember(&draft).unwrap().id,
        entry.id,
        "恢复后同域重复写入不得产生第二来源"
    );
    assert!(
        backup.restore_isolated(&destination, &mapping).is_err(),
        "已存在目录不得覆盖"
    );
}

#[test]
fn 图备份过滤私域引用闭包且未知格式错摘要和扩权映射被拒() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft =
        MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B").agent("private-canary");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    let agent = GraphAgentContext::new(None, Some("private-canary".into()), None, None).unwrap();
    let prepared = memory
        .graph_prepare_extraction(&entry.id, 1, &agent, &ExtractionOwner)
        .unwrap();
    let prepared = memory
        .graph_claim_extraction(prepared, "fixture/summary-fixed", &ExtractionOwner, 9)
        .unwrap();
    memory
        .graph_apply_extraction(
            prepared,
            &serde_json::to_vec(&extraction_proposal(&entry)).unwrap(),
            extraction_usage(),
            &ExtractionOwner,
            10,
        )
        .unwrap();
    struct SharedOnly;
    impl GraphManagementAuthority for SharedOnly {
        fn can_read_domain(&self, domain: &GraphDomain) -> Result<bool> {
            Ok(domain.agent_id.is_none())
        }
    }
    let filtered = memory.graph_export(&SharedOnly, 20).unwrap();
    assert!(filtered.records.is_empty());
    assert!(filtered.source_history.is_empty());
    assert!(!String::from_utf8(filtered.to_bytes().unwrap())
        .unwrap()
        .contains("private-canary"));
    let backup = memory.graph_export(&Owner, 20).unwrap();
    let mut envelope: serde_json::Value =
        serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap();
    envelope["sha256"] = "wrong".into();
    assert!(GraphBackup::from_bytes(&serde_json::to_vec(&envelope).unwrap()).is_err());
    let mut newer = backup.clone();
    newer.backup_version = 999;
    assert!(newer.validate().is_err());
    let mappings = vec![GraphDomainMapping {
        from: backup.domains()[0].clone(),
        into: domain(),
    }];
    assert!(backup
        .restore_isolated(&dir.0.join("must-not-exist"), &mappings)
        .is_err());
    assert!(!dir.0.join("must-not-exist").exists());
}

#[test]
fn 图备份拒绝学习来源历史与当前冻结绑定不一致() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Lesson, "学习来源", "候选历史必须保持绑定");
    draft.scope = "global".into();
    draft.source_ref = Some("learning-candidate:original".into());
    draft.learning_source_scope = Some(crate::types::LearningSourceScope {
        version: 1,
        source_session: "source-original".into(),
        source_created_at: "created-original".into(),
        source_generation: None,
        domain: "c".repeat(64),
        session_only: true,
        agent: None,
    });
    let entry = memory.remember(&draft).unwrap();
    memory.graph_stage_accepted_source(&entry, 8).unwrap();
    let mut backup = memory.graph_export(&Owner, 10).unwrap();
    backup.source_history.get_mut(&entry.id).unwrap()[0].source_ref =
        Some("learning-candidate:substituted".into());
    assert!(
        backup.validate().is_err(),
        "图备份不能拆开学习来源和历史候选引用"
    );
    let mut backup = memory.graph_export(&Owner, 11).unwrap();
    backup.source_history.get_mut(&entry.id).unwrap()[0]
        .learning_source_scope
        .as_mut()
        .unwrap()
        .source_session = "substituted-session".into();
    assert!(backup.validate().is_err(), "图备份不能只改历史冻结私域");
    let mut backup = memory.graph_export(&Owner, 12).unwrap();
    backup.source_history.remove(&entry.id);
    assert!(
        backup.validate().is_err(),
        "学习来源备份不能省略完整版本历史"
    );
}

#[test]
fn 已接受单条来源先耐久待处理且重复登记不重置领取也不纳入其他条目() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "数据库", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    let mut private = draft.clone();
    private.title = "原私有材料canary".into();
    private.agent_id = Some("other".into());
    let other = memory.remember(&private).unwrap();
    memory
        .graph_stage_accepted_source(&entry, 8)
        .unwrap()
        .unwrap();
    let prepared = memory
        .graph_prepare_extraction(&entry.id, 1, &context(), &ExtractionOwner)
        .unwrap();
    memory
        .graph_claim_extraction(prepared, "fixture/summary-fixed", &ExtractionOwner, 9)
        .unwrap();
    assert!(memory
        .graph_stage_accepted_source(&entry, 10)
        .unwrap()
        .is_none());
    let graph = MemoryGraphStore::open_for_operation(&dir.0).unwrap();
    {
        let state = graph.inner.state.lock();
        assert_eq!(state.snapshot.sources.len(), 1);
        assert!(!state.snapshot.sources.contains_key(&other.id));
        assert!(state.snapshot.assertions.is_empty());
        assert!(matches!(
            &state.snapshot.sources[&entry.id].extraction,
            GraphExtractionState::Running { .. }
        ));
    }
    let current = memory
        .update(&entry.id, None, Some("项目A使用数据库D"), None, None)
        .unwrap()
        .unwrap();
    assert!(
        memory.graph_stage_accepted_source(&entry, 11).is_err(),
        "旧来源接纳不得覆盖新版本"
    );
    memory
        .graph_stage_accepted_source(&current, 12)
        .unwrap()
        .unwrap();
    let state = graph.inner.state.lock();
    assert_eq!(state.snapshot.sources[&entry.id].entry_version(), 2);
    assert!(matches!(
        &state.snapshot.sources[&entry.id].extraction,
        GraphExtractionState::Pending
    ));
}

#[test]
fn 构建计数与来源原版本详情按当前完整域过滤且备份交付前撤权不泄漏正文() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "共享来源", "项目A使用数据库B");
    draft.scope = "global".into();
    let entry = memory.remember(&draft).unwrap();
    memory.graph_stage_accepted_source(&entry, 8).unwrap();
    let mut private = draft.clone();
    private.agent_id = Some("hidden-agent".into());
    private.title = "隐藏计数canary".into();
    let hidden = memory.remember(&private).unwrap();
    memory.graph_stage_accepted_source(&hidden, 9).unwrap();
    struct Shared;
    impl GraphManagementAuthority for Shared {
        fn can_read_domain(&self, domain: &GraphDomain) -> Result<bool> {
            Ok(domain.agent_id.is_none())
        }
    }
    assert_eq!(
        memory.graph_processing_counts(&Shared).unwrap(),
        GraphProcessingCounts {
            pending: 1,
            running: 0,
            complete: 0,
            failed: 0
        }
    );
    assert!(memory
        .graph_source_detail(&Shared, &hidden.id, 1)
        .unwrap_err()
        .is::<GraphAccessDenied>());
    let backup = memory.graph_export(&Shared, 10).unwrap();
    memory
        .graph_check_export_delivery(&backup, &Shared)
        .unwrap();
    let current = memory
        .update(&entry.id, None, Some("项目A已经更正"), None, None)
        .unwrap()
        .unwrap();
    assert!(
        memory
            .graph_check_export_delivery(&backup, &Shared)
            .is_err(),
        "准备后来源改变不交付旧备份"
    );
    assert_eq!(
        memory
            .graph_source_detail(&Shared, &entry.id, 1)
            .unwrap()
            .body,
        "项目A使用数据库B"
    );
    assert_eq!(
        memory
            .graph_source_detail(&Shared, &entry.id, current.version_label())
            .unwrap()
            .body,
        "项目A已经更正"
    );
    assert_eq!(
        memory.graph_processing_counts(&Shared).unwrap().pending,
        0,
        "过期来源不贡献进度"
    );
}

#[test]
fn 来源详情准备后版本遗忘历史或权限变化均拒绝原响应_不静默重取新正文() {
    for fault in ["version", "forgotten", "history", "authority", "admission"] {
        let dir = Temp::new();
        let memory = MemoryStore::open(&dir.0).unwrap();
        let mut draft =
            MemoryDraft::new(MemoryKind::Fact, "原版本详情", "PRIVATE-SOURCE-DETAIL-BODY");
        draft.scope = "global".into();
        let entry = memory.remember(&draft).unwrap();
        memory.graph_stage_accepted_source(&entry, 10).unwrap();
        struct CurrentAuthority(std::cell::Cell<bool>);
        impl GraphManagementAuthority for CurrentAuthority {
            fn can_read_domain(&self, _: &GraphDomain) -> Result<bool> {
                Ok(self.0.get())
            }
        }
        let authority = CurrentAuthority(std::cell::Cell::new(true));
        let prepared = memory
            .graph_source_detail(&authority, &entry.id, 1)
            .unwrap();
        memory
            .graph_check_source_delivery(&prepared, &authority)
            .unwrap();
        match fault {
            "version" => {
                memory
                    .update(&entry.id, None, Some("不得自动改交付的新正文"), None, None)
                    .unwrap()
                    .unwrap();
            }
            "forgotten" => {
                memory.forget(&entry.id).unwrap();
            }
            "history" => {
                let path = dir
                    .0
                    .join(crate::memory::HISTORY)
                    .join(format!("{}.jsonl", entry.id));
                let mut raw = std::fs::read(&path).unwrap();
                raw.extend_from_slice(b"{\"version\":");
                std::fs::write(path, raw).unwrap();
            }
            "authority" => authority.0.set(false),
            _ => {
                memory.fail_next_content_commit_after_entry();
                assert!(memory
                    .update(&entry.id, None, Some("提交未知正文"), None, None)
                    .is_err());
            }
        }
        let error = memory
            .graph_check_source_delivery(&prepared, &authority)
            .unwrap_err();
        assert!(
            !error.to_string().contains(&draft.body),
            "{fault}: 错误不能交付缓存正文"
        );
        if fault == "version" {
            let explicit = memory
                .graph_source_detail(&authority, &entry.id, 1)
                .unwrap();
            assert_eq!(explicit.body, entry.body);
            assert_eq!(explicit.current_version, 2);
            memory
                .graph_check_source_delivery(&explicit, &authority)
                .unwrap();
        }
    }
}

#[test]
fn 来源正文和公开响应相同但冻结身份改变时拒绝旧详情_指纹不序列化() {
    for historical in [false, true] {
        for fault in [
            "candidate",
            "frozen-session",
            "frozen-generation",
            "registration",
            "session",
            "project",
            "created-at",
            "graph-revision",
            "graph-status",
        ] {
            let dir = Temp::new();
            let memory = MemoryStore::open(&dir.0).unwrap();
            let mut draft = MemoryDraft::new(
                MemoryKind::Lesson,
                "身份冻结详情",
                "PRIVATE-IDENTITY-SOURCE-BODY",
            );
            draft.scope = "global".into();
            draft.session_id = Some("entry-source-original".into());
            draft.project_id = Some("project-original".into());
            draft.source_ref = Some("learning-candidate:original".into());
            draft.learning_source_scope = Some(crate::types::LearningSourceScope {
                version: 1,
                source_session: "source-original".into(),
                source_created_at: "generation-original".into(),
                source_generation: None,
                domain: "c".repeat(64),
                session_only: true,
                agent: Some(crate::types::LearningAgentScope {
                    version: 1,
                    identifier: "agent-original".into(),
                    definition: "d".repeat(64),
                    registration: "registration-original".into(),
                    group_created_at: None,
                }),
            });
            let entry = memory.remember(&draft).unwrap();
            memory.graph_stage_accepted_source(&entry, 10).unwrap();
            if historical {
                memory
                    .update(&entry.id, None, Some("第二版正文"), None, None)
                    .unwrap()
                    .unwrap();
            }
            let prepared = memory.graph_source_detail(&Owner, &entry.id, 1).unwrap();
            let public_before = serde_json::to_value(&prepared).unwrap();
            assert!(public_before.get("sourceFingerprint").is_none());
            assert!(public_before.get("source_fingerprint").is_none());
            memory
                .graph_check_source_delivery(&prepared, &Owner)
                .unwrap();
            if matches!(fault, "graph-revision" | "graph-status") {
                let graph = MemoryGraphStore::open_for_operation(&dir.0).unwrap();
                let (revision, mut changed) = {
                    let state = graph.inner.state.lock();
                    (
                        state.snapshot.revision,
                        state.snapshot.sources[&entry.id].clone(),
                    )
                };
                changed.meta.revision += 1;
                if fault == "graph-status" {
                    changed.meta.status = GraphStatus::Forgotten;
                }
                commit(&graph, revision, vec![GraphRecord::Source(changed)]).unwrap();
            } else {
                let mut changed = memory.get_entry_public(&entry.id).unwrap().unwrap();
                match fault {
                    "candidate" => {
                        changed.source_ref = Some("learning-candidate:replacement".into())
                    }
                    "frozen-session" => {
                        changed
                            .learning_source_scope
                            .as_mut()
                            .unwrap()
                            .source_session = "source-replacement".into()
                    }
                    "frozen-generation" => {
                        changed
                            .learning_source_scope
                            .as_mut()
                            .unwrap()
                            .source_created_at = "generation-replacement".into()
                    }
                    "registration" => {
                        changed
                            .learning_source_scope
                            .as_mut()
                            .unwrap()
                            .agent
                            .as_mut()
                            .unwrap()
                            .registration = "registration-replacement".into()
                    }
                    "session" => changed.session_id = Some("entry-source-replacement".into()),
                    "project" => changed.project_id = Some("project-replacement".into()),
                    _ => changed.created_at = "2026-12-09T00:00:00Z".into(),
                }
                let mut history = memory.history(&entry.id).unwrap();
                let mut bytes = Vec::new();
                for row in &mut history {
                    row.source_ref = changed.source_ref.clone();
                    row.learning_source_scope = changed.learning_source_scope.clone();
                    bytes.extend(serde_json::to_vec(row).unwrap());
                    bytes.push(b'\n');
                }
                // 整体替换隔离夹具的当前来源和有效历史；不靠坏链触发拒绝。
                memory
                    .db
                    .put_durable(crate::memory::ENTRIES, &entry.id, &changed)
                    .unwrap();
                std::fs::write(
                    dir.0
                        .join(crate::memory::HISTORY)
                        .join(format!("{}.jsonl", entry.id)),
                    bytes,
                )
                .unwrap();
            }
            match memory.graph_source_detail(&Owner, &entry.id, 1) {
                Ok(refreshed) => {
                    assert_eq!(
                        serde_json::to_value(&refreshed).unwrap(),
                        public_before,
                        "{historical} {fault}"
                    );
                    assert_ne!(
                        prepared, refreshed,
                        "{historical} {fault}: 私有身份必须参与交付比较"
                    );
                    let error = memory
                        .graph_check_source_delivery(&prepared, &Owner)
                        .unwrap_err();
                    assert!(
                        !error.to_string().contains(&entry.body),
                        "{historical} {fault}"
                    );
                    memory
                        .graph_check_source_delivery(&refreshed, &Owner)
                        .unwrap();
                }
                Err(error) => {
                    assert!(
                        matches!(fault, "session" | "project"),
                        "{historical} {fault}: {error}"
                    );
                    assert!(
                        !error.to_string().contains(&entry.body),
                        "{historical} {fault}"
                    );
                }
            }
        }
    }
}

#[test]
fn 历史详情公开不变但当前正文或创建身份变化时仍拒绝旧交付() {
    for fault in [
        "current-body",
        "current-title",
        "current-kind",
        "created-at",
    ] {
        let dir = Temp::new();
        let memory = MemoryStore::open(&dir.0).unwrap();
        let mut draft = MemoryDraft::new(MemoryKind::Fact, "历史来源", "PRIVATE-HISTORICAL-DETAIL");
        draft.scope = "global".into();
        let entry = memory.remember(&draft).unwrap();
        memory.graph_stage_accepted_source(&entry, 10).unwrap();
        let mut current = memory
            .update(&entry.id, None, Some("PRIVATE-CURRENT-DETAIL"), None, None)
            .unwrap()
            .unwrap();
        let prepared = memory.graph_source_detail(&Owner, &entry.id, 1).unwrap();
        let public = serde_json::to_value(&prepared).unwrap();
        let mut history = memory.history(&entry.id).unwrap();
        let original_history = history[0].clone();
        match fault {
            "current-body" => {
                current.body = "PRIVATE-REPLACEMENT-CURRENT-BODY".into();
                history.last_mut().unwrap().body = current.body.clone();
            }
            "current-title" => {
                current.title = "替换的当前标题".into();
                history.last_mut().unwrap().title = current.title.clone();
            }
            "current-kind" => {
                current.kind = MemoryKind::Lesson;
                history.last_mut().unwrap().kind = current.kind;
            }
            _ => current.created_at.push_str("-replacement"),
        }
        let mut bytes = Vec::new();
        for row in &history {
            bytes.extend(serde_json::to_vec(row).unwrap());
            bytes.push(b'\n');
        }
        // 当前版本与完整链保持一致；所选旧版本一字不动，拒绝不能只靠坏链。
        memory
            .db
            .put_durable(crate::memory::ENTRIES, &entry.id, &current)
            .unwrap();
        std::fs::write(
            dir.0
                .join(crate::memory::HISTORY)
                .join(format!("{}.jsonl", entry.id)),
            bytes,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&memory.history(&entry.id).unwrap()[0]).unwrap(),
            serde_json::to_value(original_history).unwrap()
        );
        let refreshed = memory.graph_source_detail(&Owner, &entry.id, 1).unwrap();
        assert_eq!(serde_json::to_value(&refreshed).unwrap(), public, "{fault}");
        assert_ne!(
            prepared, refreshed,
            "{fault}: 必须绑定当前来源而非只比较所选旧版本"
        );
        let error = memory
            .graph_check_source_delivery(&prepared, &Owner)
            .unwrap_err();
        for body in [&entry.body, &current.body] {
            assert!(!error.to_string().contains(body), "{fault}");
        }
        memory
            .graph_check_source_delivery(&refreshed, &Owner)
            .unwrap();
    }
}

#[test]
fn 来源详情必需审计等待后重新核权_拒绝时不交付旧正文或改写来源() {
    let dir = Temp::new();
    let mut config = crate::config::ExmConfig::load(&dir.0);
    config.use_mock = true;
    config.memory_enabled = true;
    config.mcp_servers.clear();
    config.data_dir = dir.0.join("data");
    config.agents_dir = dir.0.join("registry");
    config.memory_md_path = dir.0.join("memory.md");
    config.workspace_root = dir.0.clone();
    let core = crate::Core::with_config(config).unwrap();
    let mut draft = MemoryDraft::new(
        MemoryKind::Fact,
        "审计交付窗口",
        "PRIVATE-AUDIT-DELIVERY-BODY",
    );
    draft.scope = "global".into();
    let entry = core.memory.remember(&draft).unwrap();
    core.memory.graph_stage_accepted_source(&entry, 10).unwrap();
    struct AfterAudit {
        path: std::path::PathBuf,
        rejected: std::cell::Cell<bool>,
    }
    impl GraphManagementAuthority for AfterAudit {
        fn can_read_domain(&self, _: &GraphDomain) -> Result<bool> {
            let prepared = std::fs::read_to_string(&self.path)
                .unwrap_or_default()
                .lines()
                .any(|line| {
                    serde_json::from_str::<serde_json::Value>(line)
                        .is_ok_and(|value| value["stage"] == "prepared_for_delivery")
                });
            if prepared {
                self.rejected.set(true);
            }
            Ok(!prepared)
        }
    }
    let authority = AfterAudit {
        path: core
            .config()
            .data_dir
            .join("dispatch_audit/memory-graph-management.jsonl"),
        rejected: std::cell::Cell::new(false),
    };
    let error = core
        .memory_graph_source_detail(&authority, "explicit-management-target", &entry.id, 1)
        .unwrap_err();
    assert!(
        authority.rejected.get(),
        "否定分支须在prepared审计之后再次调用当前权限owner"
    );
    assert!(error.is::<GraphAccessDenied>());
    assert!(!error.to_string().contains(&entry.body));
    assert_eq!(
        core.memory
            .get_entry_public(&entry.id)
            .unwrap()
            .unwrap()
            .version_label(),
        1
    );
    let audit = std::fs::read_to_string(authority.path).unwrap();
    assert!(audit
        .lines()
        .any(|line| serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|value| value["stage"] == "not_delivered")));
    assert!(!audit.contains(&entry.body) && !audit.contains(&entry.title));
}

#[test]
fn 隔离副本lease拒绝生产父子目录并以独立checkpoint单批暂停继续不修改生产图() {
    let active = Temp::new();
    let copy = Temp::new();
    let memory = MemoryStore::open(&copy.0).unwrap();
    for index in 0..2 {
        let mut draft = MemoryDraft::new(
            MemoryKind::Fact,
            format!("批准来源{index}"),
            format!("项目A材料{index}"),
        );
        draft.scope = "global".into();
        memory.remember(&draft).unwrap();
    }
    assert!(GraphMigrationCopy::open(&active.0, &active.0).is_err());
    let child = active.0.join("child");
    std::fs::create_dir(&child).unwrap();
    assert!(GraphMigrationCopy::open(&active.0, &child).is_err());
    let workspace = GraphMigrationCopy::open(&active.0, &copy.0).unwrap();
    assert!(
        GraphMigrationCopy::open(&active.0, &copy.0).is_err(),
        "第二迁移进程/句柄不能取得同一副本lease"
    );
    let before = workspace.preflight(&Owner).unwrap();
    assert_eq!(before.revision, 0);
    assert_eq!(before.preflight.source_count, 2);
    assert!(
        !copy.0.join("memory_graph/head.json").exists(),
        "预检不接纳来源"
    );
    let one = workspace
        .apply(
            &Owner,
            GraphMigrationCopyCommand::Accept {
                expected_revision: 0,
                fingerprint: before.preflight.fingerprint.clone(),
                batch_size: 1,
                resume: false,
            },
            10,
        )
        .unwrap();
    assert_eq!(one.revision, 1);
    assert_eq!(one.checkpoint.as_ref().unwrap().accepted_sources, 1);
    let paused = workspace
        .apply(
            &Owner,
            GraphMigrationCopyCommand::Pause {
                expected_revision: 1,
            },
            11,
        )
        .unwrap();
    assert_eq!(paused.revision, 2);
    let command = GraphMigrationCopyCommand::Accept {
        expected_revision: 2,
        fingerprint: before.preflight.fingerprint.clone(),
        batch_size: 1,
        resume: false,
    };
    assert!(
        workspace.apply(&Owner, command, 12).is_err(),
        "暂停后不能省略显式继续"
    );
    let resumed = workspace
        .apply(
            &Owner,
            GraphMigrationCopyCommand::Accept {
                expected_revision: 2,
                fingerprint: before.preflight.fingerprint,
                batch_size: 1,
                resume: true,
            },
            13,
        )
        .unwrap();
    assert_eq!(resumed.revision, 3);
    assert_eq!(
        resumed.checkpoint.unwrap().state,
        GraphMigrationState::Complete
    );
    assert!(!active.0.join("memory_graph").exists());
    assert_eq!(memory.list_filtered(None, None, 10, None).unwrap().len(), 2);
    drop(workspace);
    assert!(
        GraphMigrationCopy::open(&active.0, &copy.0).is_ok(),
        "释放全部副本句柄后可显式重开"
    );
}

#[test]
fn 隔离副本拒绝链接集合且私有checkpoint不能被另一个范围覆盖() {
    use std::os::unix::fs::symlink;
    let active = Temp::new();
    let copy = Temp::new();
    std::fs::create_dir(copy.0.join("memory")).unwrap();
    symlink(&active.0, copy.0.join("memory/entries")).unwrap();
    assert!(GraphMigrationCopy::open(&active.0, &copy.0).is_err());
    std::fs::remove_file(copy.0.join("memory/entries")).unwrap();
    let memory = MemoryStore::open(&copy.0).unwrap();
    for index in 0..2 {
        let mut draft = MemoryDraft::new(MemoryKind::Fact, format!("私有{index}"), "批准材料");
        draft.scope = "global".into();
        draft.agent_id = Some("hidden".into());
        memory.remember(&draft).unwrap();
    }
    let workspace = GraphMigrationCopy::open(&active.0, &copy.0).unwrap();
    let first = workspace.preflight(&Owner).unwrap();
    workspace
        .apply(
            &Owner,
            GraphMigrationCopyCommand::Accept {
                expected_revision: 0,
                fingerprint: first.preflight.fingerprint,
                batch_size: 1,
                resume: false,
            },
            10,
        )
        .unwrap();
    workspace
        .apply(
            &Owner,
            GraphMigrationCopyCommand::Pause {
                expected_revision: 1,
            },
            11,
        )
        .unwrap();
    struct Shared;
    impl GraphManagementAuthority for Shared {
        fn can_read_domain(&self, domain: &GraphDomain) -> Result<bool> {
            Ok(domain.agent_id.is_none())
        }
    }
    assert!(workspace
        .preflight(&Shared)
        .unwrap_err()
        .is::<GraphAccessDenied>());
    let summary = memory.graph_migration_preflight(&Shared).unwrap();
    assert!(workspace
        .apply(
            &Shared,
            GraphMigrationCopyCommand::Accept {
                expected_revision: 2,
                fingerprint: summary.fingerprint,
                batch_size: 1,
                resume: true
            },
            12
        )
        .unwrap_err()
        .is::<GraphAccessDenied>());
}

#[path = "lifecycle_recall_tests.rs"]
mod lifecycle_recall_tests;
