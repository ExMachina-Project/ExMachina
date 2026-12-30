//! G1/G2/G3隔离反例；仅编写，测试/编译/类型检查统一后置。
use super::super::*;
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
            .join(format!("memory-graph-consistency-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn context() -> GraphAgentContext {
    GraphAgentContext::new(None, None, None, None).unwrap()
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
fn document(entry: MemoryEntry) -> SourceDocument {
    SourceDocument {
        meta: meta(&entry.id, GraphDomain::from_legacy(&entry)),
        entry,
        extraction: GraphExtractionState::Pending,
    }
}
fn remember(memory: &MemoryStore, title: &str, body: &str) -> SourceDocument {
    let mut draft = MemoryDraft::new(MemoryKind::Fact, title, body);
    draft.scope = "global".into();
    document(memory.remember(&draft).unwrap())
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
fn assertion(id: &str, object: &str, source: &SourceDocument) -> GraphAssertion {
    GraphAssertion {
        meta: meta(id, source.meta.domain.clone()),
        subject: "project-a".into(),
        predicate: "使用".into(),
        object: AssertionObject::Entity {
            entity_id: object.into(),
        },
        valid_time: None,
        evidence: vec![evidence(source, &source.entry.body)],
    }
}
fn commit(
    graph: &MemoryGraphStore,
    expected_revision: u64,
    records: Vec<GraphRecord>,
    at: u64,
) -> GraphCommitReceipt {
    graph
        .commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision,
                recorded_at_ms: at,
                reason: "隔离一致性反例".into(),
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
        .unwrap()
}
fn query(seed: GraphNodeRef, at_ms: u64) -> GraphQuery {
    GraphQuery {
        seeds: vec![seed],
        seed_scores: BTreeMap::new(),
        search: None,
        include_inactive: false,
        at_ms,
        limits: GraphQueryLimits {
            max_hops: 4,
            max_text_bytes: 64_000,
            ..GraphQueryLimits::default()
        },
    }
}
fn basic_records(source: &SourceDocument) -> Vec<GraphRecord> {
    vec![
        GraphRecord::Source(source.clone()),
        GraphRecord::Entity(entity("project-a", "项目A", source)),
        GraphRecord::Entity(entity("database-b", "数据库B", source)),
        GraphRecord::Assertion(assertion("uses-b", "database-b", source)),
    ]
}

#[test]
fn g1_旧工具显式双端落同一图且支持默认关系与别名_无全库接纳或_links双写() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let a = remember(&memory, "材料A", "项目A使用数据库B");
    let b = remember(&memory, "材料B", "独立合法材料B");
    let untouched = remember(&memory, "未指定来源", "绝不自动接纳这份材料");
    memory
        .graph_link_legacy_sources(&context(), &a.entry.id, &b.entry.id, "related")
        .unwrap();
    memory
        .graph_link_legacy_sources(&context(), &a.entry.id, &b.entry.id, "derived_from")
        .unwrap();
    memory
        .graph_link_legacy_sources(&context(), &a.entry.id, &b.entry.id, "derives-from")
        .unwrap();
    memory
        .graph_link_legacy_sources(&context(), &b.entry.id, &a.entry.id, "supports")
        .unwrap();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let state = graph.inner.state.lock();
    assert_eq!(state.snapshot.sources.len(), 2);
    assert!(!state.snapshot.sources.contains_key(&untouched.entry.id));
    assert_eq!(state.snapshot.relations.len(), 3);
    assert_eq!(state.snapshot.revision, 3, "别名重复调用不产生新变更");
    assert!(state.snapshot.entities.is_empty() && state.snapshot.assertions.is_empty());
    drop(state);
    assert!(
        !dir.0.join(crate::memory::LINKS).exists(),
        "新材料边只在图服务持久化"
    );
    let links = memory.graph_legacy_links(&context(), &a.entry.id).unwrap();
    assert_eq!(links.len(), 3);
    assert!(links.iter().any(|link| link["relation"] == "derives-from"));
    let neighborhood = memory
        .graph_query_agent(
            &context(),
            &query(GraphNodeRef::Source(a.entry.id.clone()), 10),
        )
        .unwrap();
    assert_eq!(neighborhood.relations.len(), 3);
    assert!(neighborhood.source_only);
}

#[test]
fn g1_迁移关系图侧遗忘后旧_links不能复活且旧工具重复写不能绕墓碑() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let a = remember(&memory, "材料A", "项目A使用数据库B");
    let b = remember(&memory, "材料B", "合法材料B");
    // 原库夹具直接准备旧格式；不依赖尚待父代理接线的低层CRUD写入口。
    memory.db.append_line(crate::memory::LINKS, &a.entry.id,
        &serde_json::json!({"from":a.entry.id,"to":b.entry.id,"relation":"derived_from","createdAt":"2026-12-02T00:00:00Z"})).unwrap();
    let preflight = memory.graph_migration_preflight(&Owner).unwrap();
    memory
        .graph_accept_legacy_batch(&Owner, 0, &preflight.fingerprint, 128, false, 10)
        .unwrap();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let relation_id = graph
        .inner
        .state
        .lock()
        .snapshot
        .relations
        .keys()
        .next()
        .unwrap()
        .clone();
    assert_eq!(
        memory
            .graph_legacy_links(&context(), &b.entry.id)
            .unwrap()
            .len(),
        1,
        "反向清单也来自同一图"
    );
    memory
        .graph_apply_management_edit(
            &Owner,
            GraphEditRequest {
                expected_revision: 1,
                command: GraphEditCommand::SetStatus {
                    target: GraphRecordTarget {
                        id: relation_id.clone(),
                        expected_revision: 1,
                    },
                    status: GraphStatus::Forgotten,
                },
            },
            11,
        )
        .unwrap();
    assert!(memory
        .graph_legacy_links(&context(), &a.entry.id)
        .unwrap()
        .is_empty());
    assert!(memory
        .graph_link_legacy_sources(&context(), &a.entry.id, &b.entry.id, "derives-from")
        .is_err());
    assert!(memory
        .graph_legacy_links(&context(), &b.entry.id)
        .unwrap()
        .is_empty());
    memory
        .graph_apply_management_edit(
            &Owner,
            GraphEditRequest {
                expected_revision: 2,
                command: GraphEditCommand::SetStatus {
                    target: GraphRecordTarget {
                        id: relation_id,
                        expected_revision: 2,
                    },
                    status: GraphStatus::Active,
                },
            },
            12,
        )
        .unwrap();
    assert_eq!(
        memory
            .graph_legacy_links(&context(), &a.entry.id)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn g1_原生_memory_store关联读写也委托同一权威图_不能绕过关系墓碑() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let a = remember(&memory, "原生材料A", "合法原文A");
    let b = remember(&memory, "原生材料B", "合法原文B");
    memory.link(&a.entry.id, &b.entry.id, "related").unwrap();
    assert!(!dir.0.join(crate::memory::LINKS).exists());
    assert_eq!(memory.links_of(&a.entry.id).unwrap().len(), 1);
    assert_eq!(memory.links_of(&b.entry.id).unwrap().len(), 1);
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let target = graph
        .inner
        .state
        .lock()
        .snapshot
        .relations
        .values()
        .next()
        .unwrap()
        .meta
        .clone();
    memory
        .graph_apply_management_edit(
            &Owner,
            GraphEditRequest {
                expected_revision: 1,
                command: GraphEditCommand::SetStatus {
                    target: GraphRecordTarget {
                        id: target.id,
                        expected_revision: target.revision,
                    },
                    status: GraphStatus::Forgotten,
                },
            },
            target.recorded_at_ms + 1,
        )
        .unwrap();
    assert!(memory.links_of(&a.entry.id).unwrap().is_empty());
    assert!(memory.links_of(&b.entry.id).unwrap().is_empty());
    assert!(memory.link(&a.entry.id, &b.entry.id, "related").is_err());
    assert!(memory
        .link(&a.entry.id, "missing-source", "related")
        .is_err());
    assert!(
        !dir.0.join(crate::memory::LINKS).exists(),
        "低层兼容入口也不能回退旧可写LINKS"
    );
}

#[test]
fn g1_未知图格式不能靠旧_links读写回退绕过可能存在的治理墓碑() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let a = remember(&memory, "材料A", "合法材料A");
    let b = remember(&memory, "材料B", "合法材料B");
    memory
        .db
        .append_line(
            crate::memory::LINKS,
            &a.entry.id,
            &serde_json::json!({"from":a.entry.id,"to":b.entry.id,"relation":"related"}),
        )
        .unwrap();
    std::fs::create_dir(dir.0.join("memory_graph")).unwrap();
    let head = dir.0.join("memory_graph/head.json");
    let bytes = b"{\"schemaVersion\":999,\"futureField\":true}";
    std::fs::write(&head, bytes).unwrap();
    assert!(memory.graph_legacy_links(&context(), &a.entry.id).is_err());
    assert!(memory
        .graph_link_legacy_sources(&context(), &a.entry.id, &b.entry.id, "related")
        .is_err());
    assert_eq!(std::fs::read(head).unwrap(), bytes);
}

#[cfg(target_os = "linux")]
#[test]
fn g1_隔离备份恢复仅靠权威图重建旧协议投影且保留关系墓碑与来源失效() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let a = remember(&memory, "材料A", "合法材料A");
    let b = remember(&memory, "材料B", "合法材料B");
    memory
        .graph_link_legacy_sources(&context(), &a.entry.id, &b.entry.id, "related")
        .unwrap();
    memory
        .graph_link_legacy_sources(&context(), &b.entry.id, &a.entry.id, "contradicts")
        .unwrap();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let forgotten = graph
        .inner
        .state
        .lock()
        .snapshot
        .relations
        .values()
        .find(|r| r.kind == GraphRelationKind::Contradicts)
        .unwrap()
        .meta
        .id
        .clone();
    let at = chrono::Utc::now().timestamp_millis().max(1) as u64 + 1;
    memory
        .graph_apply_management_edit(
            &Owner,
            GraphEditRequest {
                expected_revision: 2,
                command: GraphEditCommand::SetStatus {
                    target: GraphRecordTarget {
                        id: forgotten,
                        expected_revision: 1,
                    },
                    status: GraphStatus::Forgotten,
                },
            },
            at,
        )
        .unwrap();
    let before = memory.graph_legacy_links(&context(), &a.entry.id).unwrap();
    assert_eq!(before.len(), 1);
    let backup = memory.graph_export(&Owner, at + 1).unwrap();
    let mappings: Vec<_> = backup
        .domains()
        .into_iter()
        .map(|domain| GraphDomainMapping {
            from: domain.clone(),
            into: domain,
        })
        .collect();
    let destination = dir.0.join("restored");
    backup.restore_isolated(&destination, &mappings).unwrap();
    assert!(
        !destination.join(crate::memory::LINKS).exists(),
        "不创建另一套可写材料关系投影"
    );
    let restored = MemoryStore::open(&destination).unwrap();
    assert_eq!(
        serde_json::to_value(
            restored
                .graph_legacy_links(&context(), &a.entry.id)
                .unwrap()
        )
        .unwrap(),
        serde_json::to_value(before).unwrap()
    );
    assert!(
        !destination.join(crate::memory::LINKS).exists(),
        "只读兼容清单也不创建旧投影目录"
    );
    restored.forget(&b.entry.id).unwrap();
    assert!(restored
        .graph_legacy_links(&context(), &a.entry.id)
        .unwrap()
        .is_empty());
}

#[test]
fn g2_人工给断言添加_s2同步维护有依据端点且_s1遗忘后独立支持仍可召回() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let s1 = remember(&memory, "来源S1", "项目A使用数据库B");
    let s2 = remember(&memory, "来源S2", "独立复核：项目A使用数据库B");
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let mut records = basic_records(&s1);
    records.push(GraphRecord::Source(s2.clone()));
    commit(&graph, 0, records, 10);
    let evidence = vec![evidence(&s1, &s1.entry.body), evidence(&s2, &s2.entry.body)];
    memory
        .graph_apply_management_edit(
            &Owner,
            GraphEditRequest {
                expected_revision: 1,
                command: GraphEditCommand::ReviseAssertion {
                    target: GraphRecordTarget {
                        id: "uses-b".into(),
                        expected_revision: 1,
                    },
                    predicate: "使用".into(),
                    object: AssertionObject::Entity {
                        entity_id: "database-b".into(),
                    },
                    valid_time: None,
                    evidence,
                },
            },
            11,
        )
        .unwrap();
    {
        let state = graph.inner.state.lock();
        for id in ["project-a", "database-b"] {
            assert!(state.snapshot.entities[id]
                .evidence
                .iter()
                .any(|e| e.source_id == s2.entry.id));
            assert_eq!(state.snapshot.entities[id].meta.revision, 2);
        }
    }
    memory.forget(&s1.entry.id).unwrap();
    let found = memory
        .graph_query_agent(
            &context(),
            &query(GraphNodeRef::Source(s2.entry.id.clone()), 12),
        )
        .unwrap();
    assert_eq!(found.assertions.len(), 1);
    assert_eq!(found.assertions[0].support_count, 1);
    assert_eq!(found.entities.len(), 2);
    assert!(found.sources.iter().all(|s| s.id == s2.entry.id));
    memory.forget(&s2.entry.id).unwrap();
    assert!(memory
        .graph_query_agent(
            &context(),
            &query(GraphNodeRef::Entity("project-a".into()), 13)
        )
        .unwrap()
        .assertions
        .is_empty());
}

#[test]
fn g2_旧图未维护端点也能按_s2当前原文补闭包_没有名称稳定标识或仅反驳不能借引用放宽() {
    for case in [
        "supported",
        "missing-label",
        "missing-identity",
        "refutes",
        "forged-locator",
    ] {
        let dir = Temp::new();
        let memory = MemoryStore::open(&dir.0).unwrap();
        let s1 = remember(&memory, "来源S1", "项目A使用数据库B，实例db-instance-1");
        let s2 = remember(
            &memory,
            "来源S2",
            if case == "missing-label" {
                "项目A使用另一实例"
            } else {
                "项目A使用数据库B"
            },
        );
        let graph = MemoryGraphStore::open(&dir.0).unwrap();
        let mut records = basic_records(&s1);
        if case == "missing-identity" {
            if let GraphRecord::Entity(entity) = &mut records[2] {
                entity.identity = Some("db-instance-1".into());
            }
        }
        let mut second = evidence(&s2, &s2.entry.body);
        if case == "refutes" {
            second.stance = EvidenceStance::Refutes;
        }
        if case == "forged-locator" {
            second.quote = "项目A使用数据库B伪造".into();
        }
        if let GraphRecord::Assertion(assertion) = &mut records[3] {
            assertion.evidence.push(second);
        }
        records.push(GraphRecord::Source(s2.clone()));
        if case == "forged-locator" {
            let result = graph.commit(
                GraphChangeSet {
                    id: uuid::Uuid::new_v4().to_string(),
                    expected_revision: 0,
                    recorded_at_ms: 10,
                    reason: "伪造定位反例".into(),
                    changes: records
                        .into_iter()
                        .map(|value| GraphChange {
                            expected_revision: 0,
                            value,
                        })
                        .collect(),
                    migration: None,
                },
                &Owner,
            );
            assert!(result.is_err());
            continue;
        }
        commit(&graph, 0, records, 10);
        memory.forget(&s1.entry.id).unwrap();
        let found = memory
            .graph_query_agent(
                &context(),
                &query(GraphNodeRef::Source(s2.entry.id.clone()), 11),
            )
            .unwrap();
        assert_eq!(
            found.assertions.len(),
            usize::from(case == "supported"),
            "{case}"
        );
        if case != "supported" {
            assert!(
                !found.entities.iter().any(|e| e.id == "database-b"),
                "{case}"
            );
        }
    }
}

#[test]
fn g2_修订可保留失效_s1历史定位但只新增当前_s2支持_不复活实体墓碑() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let s1 = remember(&memory, "来源S1", "项目A使用数据库B");
    let s2 = remember(&memory, "来源S2", "项目A使用数据库B，独立支持");
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let mut records = basic_records(&s1);
    records.push(GraphRecord::Source(s2.clone()));
    commit(&graph, 0, records, 10);
    memory.forget(&s1.entry.id).unwrap();
    memory
        .graph_apply_management_edit(
            &Owner,
            GraphEditRequest {
                expected_revision: 1,
                command: GraphEditCommand::ReviseAssertion {
                    target: GraphRecordTarget {
                        id: "uses-b".into(),
                        expected_revision: 1,
                    },
                    predicate: "使用".into(),
                    object: AssertionObject::Entity {
                        entity_id: "database-b".into(),
                    },
                    valid_time: None,
                    evidence: vec![evidence(&s1, &s1.entry.body), evidence(&s2, &s2.entry.body)],
                },
            },
            11,
        )
        .unwrap();
    assert_eq!(
        memory
            .graph_query_agent(
                &context(),
                &query(GraphNodeRef::Source(s2.entry.id.clone()), 12)
            )
            .unwrap()
            .assertions
            .len(),
        1
    );
    memory
        .graph_apply_management_edit(
            &Owner,
            GraphEditRequest {
                expected_revision: 2,
                command: GraphEditCommand::SetStatus {
                    target: GraphRecordTarget {
                        id: "database-b".into(),
                        expected_revision: 2,
                    },
                    status: GraphStatus::Forgotten,
                },
            },
            13,
        )
        .unwrap();
    assert!(memory
        .graph_query_agent(&context(), &query(GraphNodeRef::Source(s2.entry.id), 14))
        .unwrap()
        .assertions
        .is_empty());
}

#[test]
fn g2_过滤私有_s1后仅导出_s2可见支持时保持引用闭包() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut draft =
        MemoryDraft::new(MemoryKind::Fact, "私有来源S1", "项目A使用数据库B").agent("private-s1");
    draft.scope = "global".into();
    let s1 = document(memory.remember(&draft).unwrap());
    let s2 = remember(&memory, "共享来源S2", "项目A使用数据库B，独立材料");
    let mut records = basic_records(&s1);
    for record in &mut records[1..] {
        record.meta_mut().domain = s2.meta.domain.clone();
    }
    if let GraphRecord::Assertion(assertion) = &mut records[3] {
        assertion.evidence.push(evidence(&s2, &s2.entry.body));
    }
    records.push(GraphRecord::Source(s2.clone()));
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, records, 10);
    struct Shared;
    impl GraphManagementAuthority for Shared {
        fn can_read_domain(&self, domain: &GraphDomain) -> Result<bool> {
            Ok(domain.agent_id.is_none())
        }
    }
    let found = memory
        .graph_query_agent(
            &context(),
            &query(GraphNodeRef::Source(s2.entry.id.clone()), 11),
        )
        .unwrap();
    assert_eq!(found.assertions.len(), 1);
    assert_eq!(found.assertions[0].support_count, 1);
    assert!(!serde_json::to_string(&found)
        .unwrap()
        .contains(&s1.entry.id));
    let backup = memory.graph_export(&Shared, 12).unwrap();
    backup.validate().unwrap();
    assert_eq!(
        backup
            .records
            .iter()
            .filter(|r| matches!(r, GraphRecord::Entity(_)))
            .count(),
        2
    );
    assert_eq!(
        backup
            .records
            .iter()
            .filter(|r| matches!(r, GraphRecord::Assertion(_)))
            .count(),
        1
    );
    assert!(!serde_json::to_string(&backup)
        .unwrap()
        .contains(&s1.entry.id));
}

#[test]
fn g2_私有_s2不能借端点闭包改变公共实体路径计数或截断提示() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let s1 = remember(&memory, "来源S1", "项目A使用数据库B");
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, basic_records(&s1), 10);
    memory.forget(&s1.entry.id).unwrap();
    let request = query(GraphNodeRef::Entity("project-a".into()), 12);
    let before = memory.graph_query_agent(&context(), &request).unwrap();
    let mut draft = MemoryDraft::new(
        MemoryKind::Fact,
        "canary私有S2",
        "项目A使用数据库B，独立支持canary",
    )
    .agent("private-s2");
    draft.scope = "global".into();
    let s2 = document(memory.remember(&draft).unwrap());
    let mut fact = assertion("uses-b", "database-b", &s1);
    fact.meta.revision = 2;
    fact.evidence.push(evidence(&s2, &s2.entry.body));
    commit(
        &graph,
        1,
        vec![
            GraphRecord::Source(s2.clone()),
            GraphRecord::Assertion(fact),
        ],
        11,
    );
    let after = memory.graph_query_agent(&context(), &request).unwrap();
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(&after).unwrap()
    );
    assert!(!serde_json::to_string(&after).unwrap().contains("canary"));
    let private = GraphAgentContext::new(None, Some("private-s2".into()), None, None).unwrap();
    assert_eq!(
        memory
            .graph_query_agent(&private, &request)
            .unwrap()
            .assertions
            .len(),
        1
    );
}

fn replacement_records(memory: &MemoryStore) -> (Vec<GraphRecord>, SourceDocument, SourceDocument) {
    let old = remember(memory, "旧事实来源", "项目A使用数据库B");
    let new = remember(
        memory,
        "明确迁移来源",
        "项目A于2026-12-01从数据库B迁移到数据库C，使用数据库C。",
    );
    let mut records = basic_records(&old);
    records.push(GraphRecord::Source(new.clone()));
    records.push(GraphRecord::Entity(entity("database-c", "数据库C", &new)));
    let mut fact = assertion("uses-c", "database-c", &new);
    fact.valid_time = Some(GraphValidTime {
        from_ms: Some(1_796_083_200_000),
        until_ms: None,
    });
    records.push(GraphRecord::Assertion(fact));
    (records, old, new)
}
fn replacement(evidence: Vec<GraphEvidence>, domain: GraphDomain) -> GraphRelation {
    GraphRelation {
        meta: meta("replacement", domain),
        kind: GraphRelationKind::Supersedes,
        from: GraphNodeRef::Assertion("uses-c".into()),
        to: GraphNodeRef::Assertion("uses-b".into()),
        evidence,
    }
}
const AFTER_MIGRATION: u64 = 1_796_169_600_000;

#[test]
fn g3_新建和状态恢复门禁拒绝反驳推断冲突未知时间及无明确方向依据() {
    for case in [
        "refutes",
        "inferred",
        "disputed",
        "unknown-time",
        "unlocated-time",
        "unrelated-quote",
    ] {
        let dir = Temp::new();
        let memory = MemoryStore::open(&dir.0).unwrap();
        let (mut records, old, new) = replacement_records(&memory);
        let mut proof = evidence(&new, &new.entry.body);
        for record in &mut records {
            if let GraphRecord::Assertion(assertion) = record {
                if assertion.meta.id != "uses-c" {
                    continue;
                }
                match case {
                    "inferred" => assertion.meta.status = GraphStatus::Inferred,
                    "disputed" => {
                        assertion.meta.status = GraphStatus::Disputed;
                        assertion.meta.protected = true;
                    }
                    "unknown-time" => assertion.valid_time = None,
                    "unlocated-time" => {
                        assertion.valid_time = Some(GraphValidTime {
                            from_ms: Some(123_456_789),
                            until_ms: None,
                        })
                    }
                    _ => (),
                }
            }
        }
        if case == "refutes" {
            proof.stance = EvidenceStance::Refutes;
        }
        if case == "unrelated-quote" {
            proof = evidence(&old, "数据库B");
        }
        let graph = MemoryGraphStore::open(&dir.0).unwrap();
        commit(&graph, 0, records, 10);
        graph
            .add_typed_relation(
                1,
                GraphRelationKind::Supersedes,
                &GraphNodeRef::Assertion("uses-c".into()),
                &GraphNodeRef::Assertion("uses-b".into()),
                vec![proof],
                &Owner,
                &Owner,
                AFTER_MIGRATION,
            )
            .unwrap();
        let state = graph.inner.state.lock();
        let relation = state.snapshot.relations.values().next().unwrap().clone();
        drop(state);
        assert_eq!(relation.meta.status, GraphStatus::Pending, "{case}");
        assert!(
            graph
                .set_record_status(
                    2,
                    &GraphRecordTarget {
                        id: relation.meta.id,
                        expected_revision: 1
                    },
                    GraphStatus::Active,
                    &Owner,
                    &Owner,
                    AFTER_MIGRATION + 1
                )
                .is_err(),
            "{case}"
        );
        let found = memory
            .graph_query_agent(
                &context(),
                &query(
                    GraphNodeRef::Entity("project-a".into()),
                    AFTER_MIGRATION + 1,
                ),
            )
            .unwrap();
        assert!(
            found.assertions.iter().any(|a| a.id == "uses-b"),
            "{case}不能隐藏旧事实"
        );
    }
}

#[test]
fn g3_模型校验不允许只有反驳的active替代而旧active关系也须重新核对起点与时间() {
    for case in [
        "refutes",
        "inferred",
        "disputed",
        "unknown-time",
        "future",
        "valid",
    ] {
        let dir = Temp::new();
        let memory = MemoryStore::open(&dir.0).unwrap();
        let (mut records, _, new) = replacement_records(&memory);
        let mut proof = evidence(&new, &new.entry.body);
        for record in &mut records {
            if let GraphRecord::Assertion(assertion) = record {
                if assertion.meta.id == "uses-c" {
                    if case == "inferred" {
                        assertion.meta.status = GraphStatus::Inferred;
                    }
                    if case == "disputed" {
                        assertion.meta.status = GraphStatus::Disputed;
                        assertion.meta.protected = true;
                    }
                    if case == "unknown-time" {
                        assertion.valid_time = None;
                    }
                }
            }
        }
        if case == "refutes" {
            proof.stance = EvidenceStance::Refutes;
        }
        records.push(GraphRecord::Relation(replacement(
            vec![proof],
            new.meta.domain.clone(),
        )));
        let graph = MemoryGraphStore::open(&dir.0).unwrap();
        if case == "refutes" {
            assert!(graph
                .commit(
                    GraphChangeSet {
                        id: uuid::Uuid::new_v4().to_string(),
                        expected_revision: 0,
                        recorded_at_ms: 10,
                        reason: "只有反驳的替代反例".into(),
                        changes: records
                            .into_iter()
                            .map(|value| GraphChange {
                                expected_revision: 0,
                                value
                            })
                            .collect(),
                        migration: None
                    },
                    &Owner
                )
                .is_err());
            continue;
        }
        commit(&graph, 0, records, 10);
        let at = if case == "future" {
            1_796_083_200_000 - 1
        } else {
            AFTER_MIGRATION
        };
        let found = memory
            .graph_query_agent(
                &context(),
                &query(GraphNodeRef::Entity("project-a".into()), at),
            )
            .unwrap();
        assert_eq!(
            found.assertions.iter().any(|a| a.id == "uses-b"),
            case != "valid",
            "{case}"
        );
        if case == "inferred" {
            assert_eq!(
                found
                    .assertions
                    .iter()
                    .find(|a| a.id == "uses-c")
                    .unwrap()
                    .status,
                GraphStatus::Inferred
            );
        }
    }
}

#[test]
fn g3_来源明确方向和已生效日期可裁决但矛盾边先于替代计算且推断不升格() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let (records, old, new) = replacement_records(&memory);
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, records, 10);
    graph
        .add_typed_relation(
            1,
            GraphRelationKind::Supersedes,
            &GraphNodeRef::Assertion("uses-c".into()),
            &GraphNodeRef::Assertion("uses-b".into()),
            vec![evidence(&new, &new.entry.body)],
            &Owner,
            &Owner,
            AFTER_MIGRATION,
        )
        .unwrap();
    assert_eq!(
        graph
            .inner
            .state
            .lock()
            .snapshot
            .relations
            .values()
            .next()
            .unwrap()
            .meta
            .status,
        GraphStatus::Active
    );
    let found = memory
        .graph_query_agent(
            &context(),
            &query(GraphNodeRef::Entity("project-a".into()), AFTER_MIGRATION),
        )
        .unwrap();
    assert!(!found.assertions.iter().any(|a| a.id == "uses-b"));
    assert!(found.assertions.iter().any(|a| a.id == "uses-c"));
    graph
        .add_typed_relation(
            2,
            GraphRelationKind::Contradicts,
            &GraphNodeRef::Assertion("uses-c".into()),
            &GraphNodeRef::Assertion("uses-b".into()),
            vec![evidence(&old, &old.entry.body)],
            &Owner,
            &Owner,
            AFTER_MIGRATION + 1,
        )
        .unwrap();
    let found = memory
        .graph_query_agent(
            &context(),
            &query(
                GraphNodeRef::Entity("project-a".into()),
                AFTER_MIGRATION + 2,
            ),
        )
        .unwrap();
    assert_eq!(found.assertions.len(), 2);
    assert!(found
        .assertions
        .iter()
        .all(|a| a.status == GraphStatus::Disputed));
}

#[test]
fn g3_替代证据仅私有或被更正时不能隐藏仍有独立支持的旧事实() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let (mut records, _, new) = replacement_records(&memory);
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "私有替代证据canary", &new.entry.body)
        .agent("private-proof");
    draft.scope = "global".into();
    let proof = document(memory.remember(&draft).unwrap());
    records.push(GraphRecord::Source(proof.clone()));
    records.push(GraphRecord::Relation(replacement(
        vec![evidence(&proof, &proof.entry.body)],
        new.meta.domain.clone(),
    )));
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, records, 10);
    let public = memory
        .graph_query_agent(
            &context(),
            &query(GraphNodeRef::Entity("project-a".into()), AFTER_MIGRATION),
        )
        .unwrap();
    assert_eq!(public.assertions.len(), 2);
    assert!(!serde_json::to_string(&public).unwrap().contains("canary"));
    let private = GraphAgentContext::new(None, Some("private-proof".into()), None, None).unwrap();
    assert_eq!(
        memory
            .graph_query_agent(
                &private,
                &query(GraphNodeRef::Entity("project-a".into()), AFTER_MIGRATION)
            )
            .unwrap()
            .assertions
            .len(),
        1
    );
    memory
        .update(
            &proof.entry.id,
            None,
            Some("已撤回迁移裁决，须重新核对"),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        memory
            .graph_query_agent(
                &private,
                &query(
                    GraphNodeRef::Entity("project-a".into()),
                    AFTER_MIGRATION + 1
                )
            )
            .unwrap()
            .assertions
            .len(),
        2
    );
}

#[test]
fn g3_撤销关系遗忘也须重验当前证据而非盲目恢复历史active() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let (records, _, new) = replacement_records(&memory);
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, records, 10);
    graph
        .add_typed_relation(
            1,
            GraphRelationKind::Supersedes,
            &GraphNodeRef::Assertion("uses-c".into()),
            &GraphNodeRef::Assertion("uses-b".into()),
            vec![evidence(&new, &new.entry.body)],
            &Owner,
            &Owner,
            AFTER_MIGRATION,
        )
        .unwrap();
    let id = graph
        .inner
        .state
        .lock()
        .snapshot
        .relations
        .values()
        .next()
        .unwrap()
        .meta
        .id
        .clone();
    let forgotten = memory
        .graph_apply_management_edit(
            &Owner,
            GraphEditRequest {
                expected_revision: 2,
                command: GraphEditCommand::SetStatus {
                    target: GraphRecordTarget {
                        id,
                        expected_revision: 1,
                    },
                    status: GraphStatus::Forgotten,
                },
            },
            AFTER_MIGRATION + 1,
        )
        .unwrap();
    memory
        .update(
            &new.entry.id,
            None,
            Some("已撤回迁移裁决，原替代证据已无效"),
            None,
            None,
        )
        .unwrap();
    assert!(memory
        .graph_apply_management_edit(
            &Owner,
            GraphEditRequest {
                expected_revision: 3,
                command: GraphEditCommand::Undo {
                    change_id: forgotten.change_id
                }
            },
            AFTER_MIGRATION + 2
        )
        .is_err());
    assert!(memory
        .graph_query_agent(
            &context(),
            &query(
                GraphNodeRef::Entity("project-a".into()),
                AFTER_MIGRATION + 3
            )
        )
        .unwrap()
        .assertions
        .iter()
        .any(|a| a.id == "uses-b"));
}

#[test]
fn g3_带日期的否定计划与条件迁移陈述仍待处理_不能只因同时出现两个库名就替代() {
    for modifier in ["计划", "未", "如果", "可能", "错误描述："] {
        let dir = Temp::new();
        let memory = MemoryStore::open(&dir.0).unwrap();
        let old = remember(&memory, "旧事实", "项目A使用数据库B");
        let new = remember(
            &memory,
            "待核对迁移",
            &format!("项目A{modifier}于2026-12-01从数据库B迁移到数据库C，使用数据库C。"),
        );
        let mut records = basic_records(&old);
        records.push(GraphRecord::Source(new.clone()));
        records.push(GraphRecord::Entity(entity("database-c", "数据库C", &new)));
        let mut fact = assertion("uses-c", "database-c", &new);
        fact.valid_time = Some(GraphValidTime {
            from_ms: Some(1_796_083_200_000),
            until_ms: None,
        });
        records.push(GraphRecord::Assertion(fact));
        let graph = MemoryGraphStore::open(&dir.0).unwrap();
        commit(&graph, 0, records, 10);
        graph
            .add_typed_relation(
                1,
                GraphRelationKind::Supersedes,
                &GraphNodeRef::Assertion("uses-c".into()),
                &GraphNodeRef::Assertion("uses-b".into()),
                vec![evidence(&new, &new.entry.body)],
                &Owner,
                &Owner,
                AFTER_MIGRATION,
            )
            .unwrap();
        assert_eq!(
            graph
                .inner
                .state
                .lock()
                .snapshot
                .relations
                .values()
                .next()
                .unwrap()
                .meta
                .status,
            GraphStatus::Pending,
            "{modifier}"
        );
        assert!(memory
            .graph_query_agent(
                &context(),
                &query(GraphNodeRef::Entity("project-a".into()), AFTER_MIGRATION)
            )
            .unwrap()
            .assertions
            .iter()
            .any(|a| a.id == "uses-b"));
    }
}

#[test]
fn g3_备份过滤私有支持后仅余公开反驳不能保留active替代或泄漏私域() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let (mut records, old, new) = replacement_records(&memory);
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "私有支持canary", &new.entry.body)
        .agent("private-proof");
    draft.scope = "global".into();
    let private = document(memory.remember(&draft).unwrap());
    let mut refutation = evidence(&old, &old.entry.body);
    refutation.stance = EvidenceStance::Refutes;
    records.push(GraphRecord::Source(private.clone()));
    records.push(GraphRecord::Relation(replacement(
        vec![evidence(&private, &private.entry.body), refutation],
        new.meta.domain.clone(),
    )));
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, records, 10);
    struct Shared;
    impl GraphManagementAuthority for Shared {
        fn can_read_domain(&self, domain: &GraphDomain) -> Result<bool> {
            Ok(domain.agent_id.is_none())
        }
    }
    let backup = memory.graph_export(&Shared, AFTER_MIGRATION).unwrap();
    backup.validate().unwrap();
    let relation = backup
        .records
        .iter()
        .find_map(|record| match record {
            GraphRecord::Relation(r) => Some(r),
            _ => None,
        })
        .unwrap();
    assert_eq!(relation.meta.status, GraphStatus::Pending);
    assert!(!serde_json::to_string(&backup)
        .unwrap()
        .contains(&private.entry.id));
    assert!(!serde_json::to_string(&backup).unwrap().contains("canary"));
}

#[test]
fn g3_推断起点即使有可见反驳或矛盾边也不升格成可注入断言且不能隐藏旧事实() {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let (mut records, old, new) = replacement_records(&memory);
    for record in &mut records {
        if let GraphRecord::Assertion(assertion) = record {
            if assertion.meta.id == "uses-c" {
                assertion.meta.status = GraphStatus::Inferred;
                let mut refute = evidence(&old, &old.entry.body);
                refute.stance = EvidenceStance::Refutes;
                assertion.evidence.push(refute);
            }
        }
    }
    records.push(GraphRecord::Relation(replacement(
        vec![evidence(&new, &new.entry.body)],
        new.meta.domain.clone(),
    )));
    let mut conflict = replacement(
        vec![evidence(&old, &old.entry.body)],
        new.meta.domain.clone(),
    );
    conflict.meta.id = "conflict".into();
    conflict.kind = GraphRelationKind::Contradicts;
    records.push(GraphRecord::Relation(conflict));
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, records, 10);
    let found = memory
        .graph_query_agent(
            &context(),
            &query(GraphNodeRef::Entity("project-a".into()), AFTER_MIGRATION),
        )
        .unwrap();
    assert_eq!(
        found
            .assertions
            .iter()
            .find(|a| a.id == "uses-c")
            .unwrap()
            .status,
        GraphStatus::Inferred
    );
    assert!(found.assertions.iter().any(|a| a.id == "uses-b"));
    let result = GraphRecallResult {
        hits: vec![],
        graph: found,
        source_only_reason: None,
    };
    assert!(!result.prompt_block(64_000).contains("\"id\":\"uses-c\""));
}
