//! G4 隔离回归：仅编写，未运行；不使用生产来源/模型/凭据。
use super::scope_repair::{fail_repair_at, RepairBarrier};
use super::store::CommitBarrier;
use super::*;
use crate::memory::{MemoryDraft, MemoryEntry, MemoryHistoryRow, MemoryKind, MemoryStore};
use anyhow::Result;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = PathBuf::from("/tmp/opencode")
            .join(format!("memory-scope-repair-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Management;
impl GraphManagementAuthority for Management {
    fn can_read_domain(&self, _: &GraphDomain) -> Result<bool> {
        Ok(true)
    }
}
struct FixtureWriter;
impl GraphMutationAuthority for FixtureWriter {
    fn check_change(&self, _: Option<&GraphRecord>, _: &GraphRecord) -> Result<()> {
        Ok(())
    }
}
struct RepairOwner {
    project: String,
    targets: BTreeSet<String>,
    sources: BTreeSet<String>,
}
impl GraphScopeRepairAuthority for RepairOwner {
    fn check_target_project(
        &self,
        target: &GraphRecordTarget,
        previous: &GraphRecord,
        project_id: &str,
    ) -> Result<()> {
        anyhow::ensure!(
            project_id == self.project
                && self.targets.contains(&target.id)
                && target.id == previous.meta().id,
            "目标映射未明确批准"
        );
        Ok(())
    }
    fn check_current_source(&self, previous: &SourceDocument, current: &MemoryEntry) -> Result<()> {
        anyhow::ensure!(
            self.sources.contains(&current.id)
                && previous.entry.id == current.id
                && previous.entry.learning_source_scope == current.learning_source_scope
                && previous.entry.source_ref == current.source_ref,
            "原来源未批准或冻结身份变化"
        );
        Ok(())
    }
}

struct Fixture {
    dir: Temp,
    memory: MemoryStore,
    graph: MemoryGraphStore,
    owner: RepairOwner,
    targets: Vec<GraphRecordTarget>,
    sources: Vec<MemoryEntry>,
}

fn meta(id: &str, domain: GraphDomain) -> GraphMeta {
    GraphMeta {
        id: id.into(),
        revision: 1,
        domain,
        recorded_at_ms: 10,
        status: GraphStatus::Active,
        protected: false,
    }
}
fn evidence(source: &MemoryEntry) -> GraphEvidence {
    GraphEvidence {
        source_id: source.id.clone(),
        source_version: source.version_label(),
        field: SourceField::Body,
        start_byte: 0,
        end_byte: source.body.len(),
        quote: source.body.clone(),
        confidence: 0.8,
        stance: EvidenceStance::Supports,
    }
}
fn learned_scope() -> crate::types::LearningSourceScope {
    crate::types::LearningSourceScope {
        version: 1,
        source_session: "frozen-session".into(),
        source_created_at: "2026-12-01T00:00:00Z".into(),
        source_generation: None,
        domain: "frozen-original-domain".into(),
        session_only: true,
        agent: Some(crate::types::LearningAgentScope {
            version: 1,
            identifier: "agent-a".into(),
            definition: "frozen-definition".into(),
            registration: "frozen-registration".into(),
            group_created_at: Some("frozen-group-generation".into()),
        }),
    }
}

fn make_fixture(multiple_sources: bool, learning: bool) -> Fixture {
    let dir = Temp::new();
    let memory = MemoryStore::open(&dir.0).unwrap();
    let mut sources = Vec::new();
    for index in 0..(if multiple_sources { 2 } else { 1 }) {
        let mut draft = MemoryDraft::new(
            MemoryKind::Fact,
            format!("旧项目材料 {index}"),
            format!("项目A使用数据库B；独立来源 {index}。"),
        );
        draft.group_id = Some("group-a".into());
        draft.agent_id = Some("agent-a".into());
        draft.session_id = Some("historical-origin-session".into());
        draft.source_ref = Some(if learning {
            format!("learning-candidate:approved-{index}")
        } else {
            "manual".into()
        });
        if learning {
            draft.learning_source_scope = Some(learned_scope());
        }
        sources.push(memory.remember(&draft).unwrap());
    }
    let domain = GraphDomain::from_legacy(&sources[0]);
    let evidence: Vec<_> = sources.iter().map(evidence).collect();
    let mut records: Vec<_> = sources
        .iter()
        .map(|entry| {
            GraphRecord::Source(SourceDocument {
                meta: meta(&entry.id, GraphDomain::from_legacy(entry)),
                entry: entry.clone(),
                extraction: GraphExtractionState::Complete {
                    source_version: entry.version_label(),
                    model: "fixture/no-network".into(),
                    input_tokens: Some(7),
                    output_tokens: Some(3),
                },
            })
        })
        .collect();
    for (id, label) in [("project-a", "项目A"), ("database-b", "数据库B")] {
        records.push(GraphRecord::Entity(GraphEntity {
            meta: meta(id, domain.clone()),
            kind: EntityKind::Concept,
            label: label.into(),
            aliases: vec![],
            identity: None,
            evidence: evidence.clone(),
        }));
    }
    records.push(GraphRecord::Assertion(GraphAssertion {
        meta: meta("uses-b", domain.clone()),
        subject: "project-a".into(),
        predicate: "使用".into(),
        object: AssertionObject::Entity {
            entity_id: "database-b".into(),
        },
        valid_time: None,
        evidence: evidence.clone(),
    }));
    if multiple_sources {
        records.push(GraphRecord::Relation(GraphRelation {
            meta: meta("material-support", domain),
            kind: GraphRelationKind::Supports,
            from: GraphNodeRef::Source(sources[0].id.clone()),
            to: GraphNodeRef::Source(sources[1].id.clone()),
            evidence,
        }));
    }
    let targets: Vec<_> = records
        .iter()
        .map(|record| GraphRecordTarget {
            id: record.meta().id.clone(),
            expected_revision: 1,
        })
        .collect();
    let owner = RepairOwner {
        project: "trusted-project-a".into(),
        targets: targets.iter().map(|target| target.id.clone()).collect(),
        sources: sources.iter().map(|source| source.id.clone()).collect(),
    };
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    graph
        .commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision: 0,
                recorded_at_ms: 10,
                reason: "隔离旧项目图夹具".into(),
                changes: records
                    .into_iter()
                    .map(|value| GraphChange {
                        expected_revision: 0,
                        value,
                    })
                    .collect(),
                migration: None,
            },
            &FixtureWriter,
        )
        .unwrap();
    Fixture {
        dir,
        memory,
        graph,
        owner,
        targets,
        sources,
    }
}
fn make_plan(fixture: &Fixture) -> GraphScopeRepairPlan {
    fixture
        .memory
        .graph_plan_legacy_project_repair(
            &Management,
            &fixture.owner,
            1,
            &fixture.targets,
            &fixture.owner.project,
        )
        .unwrap()
}
fn command(plan: &GraphScopeRepairPlan, confirmed: bool) -> GraphEditRequest {
    GraphEditRequest {
        expected_revision: plan.expected_revision,
        command: GraphEditCommand::ResolveLegacyProject {
            targets: plan.targets.clone(),
            project_id: plan.project_id.clone(),
            source_versions: plan.source_versions.clone(),
            plan_fingerprint: plan.fingerprint.clone(),
            confirmed,
        },
    }
}
fn bytes(root: &Path, collection: &str, id: &str, extension: &str) -> Vec<u8> {
    std::fs::read(root.join(collection).join(format!("{id}.{extension}"))).unwrap()
}
fn pending(root: &Path) -> bool {
    root.join("memory_graph_scope_repair_pending/active.json")
        .is_file()
}
fn snapshot(fixture: &Fixture) -> GraphSnapshot {
    fixture.graph.inner.state.lock().snapshot.clone()
}

#[test]
fn 默认管理读取不授予修复权_未确认不可信项目及未批准目标均零写入() {
    let fixture = make_fixture(true, false);
    let plan = make_plan(&fixture);
    let history = bytes(
        &fixture.dir.0,
        crate::memory::HISTORY,
        &fixture.sources[0].id,
        "jsonl",
    );
    let head = std::fs::read(fixture.dir.0.join("memory_graph/head.json")).unwrap();
    let error = fixture
        .memory
        .graph_apply_management_edit(&Management, command(&plan, true), 20)
        .unwrap_err();
    assert!(error.is::<GraphScopeRepairAuthorityRequired>());
    assert!(fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, plan.clone(), false, 20)
        .is_err());
    let mut wrong = plan.clone();
    wrong.project_id = "sidebar-or-cwd-is-not-authorization".into();
    assert!(fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, wrong, true, 20)
        .unwrap_err()
        .is::<GraphScopeRepairDenied>());
    let mut partial_owner = RepairOwner {
        project: fixture.owner.project.clone(),
        targets: fixture.owner.targets.clone(),
        sources: fixture.owner.sources.clone(),
    };
    partial_owner.targets.remove("uses-b");
    assert!(fixture
        .memory
        .graph_resolve_legacy_project(&Management, &partial_owner, plan.clone(), true, 20)
        .unwrap_err()
        .is::<GraphScopeRepairDenied>());
    partial_owner.targets = fixture.owner.targets.clone();
    partial_owner.sources.remove(&fixture.sources[1].id);
    assert!(fixture
        .memory
        .graph_resolve_legacy_project(&Management, &partial_owner, plan, true, 20)
        .unwrap_err()
        .is::<GraphScopeRepairDenied>());
    assert!(!pending(&fixture.dir.0));
    assert_eq!(
        head,
        std::fs::read(fixture.dir.0.join("memory_graph/head.json")).unwrap()
    );
    assert_eq!(
        history,
        bytes(
            &fixture.dir.0,
            crate::memory::HISTORY,
            &fixture.sources[0].id,
            "jsonl"
        )
    );
    assert_eq!(
        fixture
            .memory
            .get_entry_public(&fixture.sources[0].id)
            .unwrap()
            .unwrap()
            .version,
        1
    );
}

#[test]
fn 双向闭包缺来源端点实体断言或关系均拒绝_超过256不截断_多来源必须全部确认() {
    let fixture = make_fixture(true, false);
    for target in &fixture.targets {
        let partial: Vec<_> = fixture
            .targets
            .iter()
            .filter(|item| item.id != target.id)
            .cloned()
            .collect();
        assert!(
            fixture
                .memory
                .graph_plan_legacy_project_repair(
                    &Management,
                    &fixture.owner,
                    1,
                    &partial,
                    &fixture.owner.project
                )
                .is_err(),
            "{}",
            target.id
        );
    }
    let too_many = vec![fixture.targets[0].clone(); 257];
    assert!(fixture
        .memory
        .graph_plan_legacy_project_repair(
            &Management,
            &fixture.owner,
            1,
            &too_many,
            &fixture.owner.project
        )
        .is_err());
    let mut incomplete = make_plan(&fixture);
    incomplete.source_versions.pop();
    assert!(fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, incomplete, true, 20)
        .unwrap_err()
        .is::<GraphConflict>());
    assert!(!pending(&fixture.dir.0));
}

#[test]
fn 记录_cas图_cas正文版本及计划摘要改变均在屏障前拒绝() {
    let fixture = make_fixture(false, false);
    let original = make_plan(&fixture);
    let mut stale = original.clone();
    stale.expected_revision = 0;
    assert!(fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, stale, true, 20)
        .unwrap_err()
        .is::<GraphConflict>());
    let mut stale = original.clone();
    stale.targets[0].expected_revision += 1;
    assert!(fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, stale, true, 20)
        .unwrap_err()
        .is::<GraphConflict>());
    let mut wrong = original.clone();
    wrong.fingerprint = "0".repeat(64);
    assert!(fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, wrong, true, 20)
        .unwrap_err()
        .is::<GraphConflict>());
    fixture
        .memory
        .update(
            &fixture.sources[0].id,
            None,
            Some("已更新的原材料"),
            None,
            None,
        )
        .unwrap();
    assert!(fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, original, true, 20)
        .unwrap_err()
        .is::<GraphConflict>());
    assert!(!pending(&fixture.dir.0));
}

#[test]
fn 目标项目同域同内容及已占用哈希均拒绝_不自动合并来源() {
    let fixture = make_fixture(false, false);
    let original = &fixture.sources[0];
    let mut duplicate = MemoryDraft::new(original.kind, &original.title, &original.body)
        .project(&fixture.owner.project);
    duplicate.group_id = original.group_id.clone();
    duplicate.agent_id = original.agent_id.clone();
    fixture.memory.remember(&duplicate).unwrap();
    assert!(fixture
        .memory
        .graph_plan_legacy_project_repair(
            &Management,
            &fixture.owner,
            1,
            &fixture.targets,
            &fixture.owner.project
        )
        .is_err());
    assert!(!pending(&fixture.dir.0));

    let fresh = make_fixture(false, false);
    let plan = make_plan(&fresh);
    let mut target = fresh.sources[0].clone();
    target.project_id = Some(fresh.owner.project.clone());
    let hash = crate::memory::render::graph_content_hash_for_entry(
        &target.title,
        &target.body,
        &GraphDomain::from_legacy(&target),
        None,
        target.source_ref.as_deref(),
    )
    .unwrap();
    fresh
        .memory
        .db
        .put(crate::memory::HASH_INDEX, &hash, &"another-explicit-owner")
        .unwrap();
    assert!(fresh
        .memory
        .graph_resolve_legacy_project(&Management, &fresh.owner, plan, true, 20)
        .is_err());
    assert!(!pending(&fresh.dir.0));
}

#[test]
fn 未接纳旧弱边不被修复静默丢弃或猜作同项目_完整已接纳旧边保留() {
    let incomplete = make_fixture(false, false);
    incomplete
        .memory
        .db
        .append_line(
            crate::memory::LINKS,
            &incomplete.sources[0].id,
            &serde_json::json!({
                "from":incomplete.sources[0].id, "to":"unapproved-old-source", "relation":"related",
            }),
        )
        .unwrap();
    assert!(incomplete
        .memory
        .graph_plan_legacy_project_repair(
            &Management,
            &incomplete.owner,
            1,
            &incomplete.targets,
            &incomplete.owner.project
        )
        .is_err());
    assert!(!pending(&incomplete.dir.0));

    let complete = make_fixture(true, false);
    complete
        .memory
        .db
        .append_line(
            crate::memory::LINKS,
            &complete.sources[0].id,
            &serde_json::json!({
                "from":complete.sources[0].id, "to":complete.sources[1].id, "relation":"supports",
            }),
        )
        .unwrap();
    let legacy = bytes(
        &complete.dir.0,
        crate::memory::LINKS,
        &complete.sources[0].id,
        "jsonl",
    );
    let plan = make_plan(&complete);
    complete
        .memory
        .graph_resolve_legacy_project(&Management, &complete.owner, plan, true, 20)
        .unwrap();
    assert_eq!(
        bytes(
            &complete.dir.0,
            crate::memory::LINKS,
            &complete.sources[0].id,
            "jsonl"
        ),
        legacy
    );
}

#[test]
fn 当前来源新元数据使完整next无效时也必须在_memory回调前拒绝() {
    let fixture = make_fixture(false, false);
    fixture
        .memory
        .set_embedding(&fixture.sources[0].id, vec![])
        .unwrap();
    let plan = make_plan(&fixture);
    let before = bytes(
        &fixture.dir.0,
        crate::memory::HISTORY,
        &fixture.sources[0].id,
        "jsonl",
    );
    let error = fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, plan, true, 20)
        .unwrap_err();
    assert!(!error.is::<GraphScopeRepairUnconfirmed>() && !error.is::<GraphCommitUnconfirmed>());
    assert!(!pending(&fixture.dir.0));
    assert_eq!(
        bytes(
            &fixture.dir.0,
            crate::memory::HISTORY,
            &fixture.sources[0].id,
            "jsonl"
        ),
        before
    );
    assert_eq!(
        fixture.graph.management_availability().unwrap(),
        GraphAvailability::Ready { revision: 1 }
    );
}

#[test]
fn 无历史普通旧版修复先归档确切v1_不丢正文或补学习冻结() {
    let fixture = make_fixture(false, false);
    let mut legacy = fixture.sources[0].clone();
    legacy.version = 0;
    fixture
        .memory
        .db
        .put(crate::memory::ENTRIES, &legacy.id, &legacy)
        .unwrap();
    fixture
        .memory
        .db
        .delete_lines(crate::memory::HISTORY, &legacy.id)
        .unwrap();
    fixture
        .graph
        .inner
        .state
        .lock()
        .snapshot
        .sources
        .get_mut(&legacy.id)
        .unwrap()
        .entry
        .version = 0;
    let plan = make_plan(&fixture);
    fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, plan, true, 20)
        .unwrap();
    let rows = fixture.memory.history(&legacy.id).unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| (row.version, row.change.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, "created"), (2, "updated")]
    );
    assert!(rows
        .iter()
        .all(|row| row.body == legacy.body && row.learning_source_scope.is_none()));
}

#[test]
fn 未冻结学习来源及原冻结或引用变化均拒绝_成功只新增项目身份并保留冻结() {
    for alteration in ["missing", "frozen", "source_ref"] {
        let fixture = make_fixture(false, true);
        let original = make_plan(&fixture);
        let mut entry = fixture.sources[0].clone();
        match alteration {
            "missing" => entry.learning_source_scope = None,
            "frozen" => entry
                .learning_source_scope
                .as_mut()
                .unwrap()
                .source_created_at
                .push_str("changed"),
            "source_ref" => entry.source_ref = Some("learning-candidate:substituted".into()),
            _ => unreachable!(),
        }
        fixture
            .memory
            .db
            .put(crate::memory::ENTRIES, &entry.id, &entry)
            .unwrap();
        assert!(fixture
            .memory
            .graph_resolve_legacy_project(&Management, &fixture.owner, original, true, 20)
            .is_err());
        assert!(!pending(&fixture.dir.0));
    }
    let fixture = make_fixture(false, true);
    let plan = make_plan(&fixture);
    let before = fixture.sources[0].clone();
    fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, plan, true, 20)
        .unwrap();
    let after = fixture
        .memory
        .get_entry_public(&before.id)
        .unwrap()
        .unwrap();
    assert_eq!(after.learning_source_scope, before.learning_source_scope);
    assert_eq!(after.source_ref, before.source_ref);
    assert_eq!(after.group_id, before.group_id);
    assert_eq!(after.agent_id, before.agent_id);
    assert_eq!(after.session_id, before.session_id);
    assert_eq!(after.version, 2);
    for row in fixture.memory.history(&before.id).unwrap() {
        assert_eq!(row.learning_source_scope, before.learning_source_scope);
        assert_eq!(row.source_ref, before.source_ref);
    }

    let old_learning = make_fixture(false, true);
    let mut entry = old_learning.sources[0].clone();
    entry.learning_source_scope = None;
    old_learning
        .memory
        .db
        .put(crate::memory::ENTRIES, &entry.id, &entry)
        .unwrap();
    old_learning
        .graph
        .inner
        .state
        .lock()
        .snapshot
        .sources
        .get_mut(&entry.id)
        .unwrap()
        .entry
        .learning_source_scope = None;
    let history_error = old_learning.memory.history(&entry.id).unwrap_err();
    assert!(!history_error.is::<crate::memory::MemoryCommitUnconfirmed>());
    // 同步移除隔离旧版行中的冻结字段，仍不能把完整但未冻结的旧学习材料补成授权。
    let mut history: Vec<MemoryHistoryRow> = old_learning
        .memory
        .db
        .read_lines_complete_bounded(crate::memory::HISTORY, &entry.id, 8 * 1024 * 1024)
        .unwrap();
    for row in &mut history {
        row.learning_source_scope = None;
    }
    old_learning
        .memory
        .db
        .rewrite_lines(crate::memory::HISTORY, &entry.id, &history)
        .unwrap();
    assert!(old_learning
        .memory
        .graph_plan_legacy_project_repair(
            &Management,
            &old_learning.owner,
            1,
            &old_learning.targets,
            &old_learning.owner.project
        )
        .is_err());
    assert!(!pending(&old_learning.dir.0));
}

#[test]
fn 成功保留旧正文版本及旧未解析图_全部新引用域完整并且没有重新抽取() {
    let fixture = make_fixture(true, false);
    let plan = make_plan(&fixture);
    let old = snapshot(&fixture);
    let old_head: serde_json::Value = serde_json::from_slice(
        &std::fs::read(fixture.dir.0.join("memory_graph/head.json")).unwrap(),
    )
    .unwrap();
    let old_snapshot_path = fixture
        .dir
        .0
        .join("memory_graph/revisions")
        .join(format!("{}.json", old_head["journalId"].as_str().unwrap()));
    let old_bytes = std::fs::read(&old_snapshot_path).unwrap();
    let receipt = fixture
        .memory
        .graph_apply_management_edit_with_scope_repair_authority(
            &Management,
            &fixture.owner,
            command(&plan, true),
            20,
        )
        .unwrap();
    assert_eq!(receipt.revision, 2);
    assert_eq!(receipt.records_changed, fixture.targets.len());
    let next = snapshot(&fixture);
    next.validate().unwrap();
    for target in &fixture.targets {
        let previous = old.record(&target.id).unwrap();
        let current = next.record(&target.id).unwrap();
        assert_eq!(current.meta().revision, 2);
        assert_eq!(
            current.meta().domain.group_id,
            previous.meta().domain.group_id
        );
        assert_eq!(
            current.meta().domain.agent_id,
            previous.meta().domain.agent_id
        );
        assert_eq!(
            current.meta().domain.location,
            GraphLocation::Project {
                project_id: fixture.owner.project.clone()
            }
        );
        assert_eq!(current.meta().status, previous.meta().status);
        assert_eq!(current.meta().protected, previous.meta().protected);
        assert!(current
            .evidence()
            .iter()
            .all(|evidence| evidence.source_version == 2));
    }
    for previous in &fixture.sources {
        let current = fixture
            .memory
            .get_entry_public(&previous.id)
            .unwrap()
            .unwrap();
        assert_eq!(current.body, previous.body);
        assert_eq!(current.title, previous.title);
        assert_eq!(current.tags, previous.tags);
        assert_eq!(current.version, 2);
        assert_eq!(current.session_id, previous.session_id);
        let rows = fixture.memory.history(&previous.id).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.version).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(rows[0].body, rows[1].body);
        assert!(matches!(
            &next.sources[&previous.id].extraction,
            GraphExtractionState::Complete {
                source_version: 2,
                input_tokens: Some(7),
                output_tokens: Some(3),
                ..
            }
        ));
    }
    assert_eq!(std::fs::read(old_snapshot_path).unwrap(), old_bytes);
    assert!(!pending(&fixture.dir.0));
    assert!(matches!(
        &old.sources[&fixture.sources[0].id].meta.domain.location,
        GraphLocation::LegacyUnresolved { .. }
    ));
    let context = GraphAgentContext::new(
        Some("group-a".into()),
        Some("agent-a".into()),
        Some(fixture.owner.project.clone()),
        None,
    )
    .unwrap();
    let query = GraphQuery {
        seeds: vec![GraphNodeRef::Entity("project-a".into())],
        seed_scores: Default::default(),
        search: None,
        include_inactive: false,
        at_ms: 20,
        limits: GraphQueryLimits::default(),
    };
    let visible = fixture.memory.graph_query_agent(&context, &query).unwrap();
    assert_eq!(visible.assertions.len(), 1);
    assert_eq!(visible.sources.len(), 2);
    let outside = GraphAgentContext::new(
        Some("group-a".into()),
        Some("agent-a".into()),
        Some("other-project".into()),
        None,
    )
    .unwrap();
    assert!(fixture
        .memory
        .graph_query_agent(&outside, &query)
        .unwrap()
        .sources
        .is_empty());
    let original = &fixture.sources[0];
    let old_hash = crate::memory::render::graph_content_hash_for_entry(
        &original.title,
        &original.body,
        &GraphDomain::from_legacy(original),
        None,
        original.source_ref.as_deref(),
    )
    .unwrap();
    assert!(fixture.memory.hash_lookup(&old_hash).unwrap().is_none());
    let mut duplicate = MemoryDraft::new(original.kind, &original.title, &original.body)
        .project(&fixture.owner.project);
    duplicate.group_id = original.group_id.clone();
    duplicate.agent_id = original.agent_id.clone();
    duplicate.session_id = original.session_id.clone();
    let deduplicated = fixture.memory.remember(&duplicate).unwrap();
    assert_eq!(deduplicated.id, original.id);
    assert_eq!(deduplicated.version, 2);
    assert!(
        fixture
            .memory
            .graph_resolve_legacy_project(&Management, &fixture.owner, plan, true, 20)
            .is_err(),
        "不自动重放已使用计划"
    );
}

#[test]
fn 全部引用闭包中的已遗忘事实保留墓碑状态_不阻断来源修复也不被恢复() {
    let fixture = make_fixture(false, false);
    {
        let mut state = fixture.graph.inner.state.lock();
        let assertion = state.snapshot.assertions.get_mut("uses-b").unwrap();
        assertion.meta.status = GraphStatus::Forgotten;
        assertion.meta.protected = true;
    }
    let plan = make_plan(&fixture);
    fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, plan, true, 20)
        .unwrap();
    let next = snapshot(&fixture);
    assert_eq!(
        next.assertions["uses-b"].meta.status,
        GraphStatus::Forgotten
    );
    assert!(next.assertions["uses-b"].meta.protected);
    assert_eq!(
        next.assertions["uses-b"].meta.domain.location,
        GraphLocation::Project {
            project_id: fixture.owner.project.clone()
        }
    );
}

fn proposed_repair(snapshot: &GraphSnapshot, project: &str) -> GraphChangeSet {
    let mut changes = Vec::new();
    for id in snapshot
        .sources
        .keys()
        .chain(snapshot.entities.keys())
        .chain(snapshot.assertions.keys())
        .chain(snapshot.relations.keys())
    {
        let mut value = snapshot.record(id).unwrap();
        value.meta_mut().revision += 1;
        value.meta_mut().recorded_at_ms = 20;
        value.meta_mut().domain.location = GraphLocation::Project {
            project_id: project.into(),
        };
        match &mut value {
            GraphRecord::Source(source) => {
                source.entry.project_id = Some(project.into());
                source.entry.version = 2;
                source.extraction = GraphExtractionState::Complete {
                    source_version: 2,
                    model: "fixture/no-network".into(),
                    input_tokens: Some(7),
                    output_tokens: Some(3),
                };
            }
            GraphRecord::Entity(entity) => {
                for item in &mut entity.evidence {
                    item.source_version = 2;
                }
            }
            GraphRecord::Assertion(assertion) => {
                for item in &mut assertion.evidence {
                    item.source_version = 2;
                }
            }
            GraphRecord::Relation(relation) => {
                for item in &mut relation.evidence {
                    item.source_version = 2;
                }
            }
        }
        changes.push(GraphChange {
            expected_revision: 1,
            value,
        });
    }
    GraphChangeSet {
        id: uuid::Uuid::new_v4().to_string(),
        expected_revision: 1,
        recorded_at_ms: 20,
        reason: "隔离专用形状校验".into(),
        changes,
        migration: None,
    }
}

#[test]
fn 普通commit仍禁止改域_专用内核拒绝轴变化正文变化冻结变化和其他图修订() {
    let fixture = make_fixture(false, true);
    let old = snapshot(&fixture);
    let proposal = proposed_repair(&old, &fixture.owner.project);
    assert!(fixture
        .graph
        .commit(proposal.clone(), &FixtureWriter)
        .is_err());
    for alteration in [
        "group",
        "agent",
        "body",
        "frozen",
        "source_ref",
        "status",
        "label",
    ] {
        let mut changed = proposal.clone();
        for change in &mut changed.changes {
            if alteration == "group" {
                change.value.meta_mut().domain.group_id = None;
            }
            if alteration == "agent" {
                change.value.meta_mut().domain.agent_id = Some("other-agent".into());
            }
            match &mut change.value {
                GraphRecord::Source(source) => match alteration {
                    "body" => source.entry.body.push_str(" changed"),
                    "frozen" => source
                        .entry
                        .learning_source_scope
                        .as_mut()
                        .unwrap()
                        .domain
                        .push_str(" changed"),
                    "source_ref" => source.entry.source_ref = None,
                    _ => (),
                },
                GraphRecord::Entity(entity) if alteration == "label" => {
                    entity.label.push_str(" changed")
                }
                _ => (),
            }
            if alteration == "status" {
                change.value.meta_mut().status = GraphStatus::Disputed;
            }
        }
        let called = std::cell::Cell::new(false);
        assert!(
            fixture
                .graph
                .commit_legacy_project_repair(
                    changed,
                    &FixtureWriter,
                    &mut || {
                        called.set(true);
                        Ok(())
                    },
                    &mut || Ok(()),
                    &|| false
                )
                .is_err(),
            "{alteration}"
        );
        assert!(!called.get(), "所有专用形状校验须先于任何 Memory 写回调");
    }
    assert!(!pending(&fixture.dir.0));
}

fn assert_pending_closed(
    memory: &MemoryStore,
    graph: &MemoryGraphStore,
    root: &Path,
    source_id: &str,
) {
    assert!(pending(root));
    let error = memory.get_entry_public(source_id).unwrap_err();
    assert!(error.is::<crate::memory::MemoryCommitUnconfirmed>());
    assert!(memory.history(source_id).is_err());
    assert!(memory.entries_public().is_err());
    assert!(memory.pin(source_id, true).is_err());
    assert!(memory
        .update(source_id, None, Some("不允许重试"), None, None)
        .is_err());
    assert!(graph.management_availability().is_err());
    assert!(graph.rebuild_adjacency().is_err());
    assert!(MemoryGraphStore::open(root).is_err());
    assert!(MemoryGraphStore::open_for_operation(root.join(".")).is_err());
    assert!(MemoryStore::open(root.join("."))
        .unwrap()
        .get_entry_public(source_id)
        .is_err());
    let alias = root.with_file_name(format!("alias-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::symlink(root, &alias).unwrap();
    assert!(MemoryStore::open(&alias)
        .unwrap()
        .get_entry_public(source_id)
        .is_err());
    assert!(MemoryGraphStore::open(&alias).is_err());
    std::fs::remove_file(alias).unwrap();
}

#[test]
fn history_entry_graph前后及清屏障前失败保留真实证据_全部句柄释放后重开仍闭闩() {
    for barrier in [
        RepairBarrier::AfterPending,
        RepairBarrier::BeforeHistory,
        RepairBarrier::AfterHistory,
        RepairBarrier::BeforeEntry,
        RepairBarrier::AfterEntry,
        RepairBarrier::BeforeGraph,
        RepairBarrier::AfterGraph,
        RepairBarrier::BeforeClear,
        RepairBarrier::ClearPending,
    ] {
        let fixture = make_fixture(false, false);
        let plan = make_plan(&fixture);
        let source_id = fixture.sources[0].id.clone();
        fail_repair_at(&fixture.dir.0, barrier);
        let error = fixture
            .memory
            .graph_resolve_legacy_project(&Management, &fixture.owner, plan, true, 20)
            .unwrap_err();
        assert!(
            error.is::<GraphScopeRepairUnconfirmed>()
                && error.is::<GraphCommitUnconfirmed>()
                && error.is::<crate::memory::MemoryCommitUnconfirmed>()
        );
        let pending_before = std::fs::read(
            fixture
                .dir
                .0
                .join("memory_graph_scope_repair_pending/active.json"),
        )
        .unwrap();
        let rows: Vec<MemoryHistoryRow> = fixture
            .memory
            .db
            .read_lines_complete_bounded(crate::memory::HISTORY, &source_id, 8 * 1024 * 1024)
            .unwrap();
        assert_eq!(
            rows.len(),
            if matches!(
                barrier,
                RepairBarrier::AfterPending | RepairBarrier::BeforeHistory
            ) {
                1
            } else {
                2
            }
        );
        let current: MemoryEntry = fixture
            .memory
            .db
            .get(crate::memory::ENTRIES, &source_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            current.version,
            if matches!(
                barrier,
                RepairBarrier::AfterPending
                    | RepairBarrier::BeforeHistory
                    | RepairBarrier::AfterHistory
                    | RepairBarrier::BeforeEntry
            ) {
                1
            } else {
                2
            }
        );
        let head: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.dir.0.join("memory_graph/head.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            head["revision"].as_u64().unwrap(),
            if matches!(
                barrier,
                RepairBarrier::AfterGraph
                    | RepairBarrier::BeforeClear
                    | RepairBarrier::ClearPending
            ) {
                2
            } else {
                1
            }
        );
        assert_pending_closed(&fixture.memory, &fixture.graph, &fixture.dir.0, &source_id);
        let Fixture {
            dir, memory, graph, ..
        } = fixture;
        drop(memory);
        drop(graph);
        let reopened = MemoryStore::open(&dir.0).unwrap();
        assert!(reopened.get_entry_public(&source_id).is_err());
        assert!(MemoryGraphStore::open(&dir.0).is_err());
        assert_eq!(
            std::fs::read(dir.0.join("memory_graph_scope_repair_pending/active.json")).unwrap(),
            pending_before,
            "重开不修改/清除屏障"
        );
    }
}

#[test]
fn 图日志快照head发布各失败窗口也关闭_memory且不能靠普通图显式重开绕过() {
    for barrier in [
        CommitBarrier::Prepared,
        CommitBarrier::Snapshot,
        CommitBarrier::Published,
    ] {
        let fixture = make_fixture(false, false);
        let plan = make_plan(&fixture);
        fixture.graph.fail_at(barrier);
        assert!(fixture
            .memory
            .graph_resolve_legacy_project(&Management, &fixture.owner, plan, true, 20)
            .unwrap_err()
            .is::<GraphScopeRepairUnconfirmed>());
        assert_pending_closed(
            &fixture.memory,
            &fixture.graph,
            &fixture.dir.0,
            &fixture.sources[0].id,
        );
    }
}

#[test]
fn 屏障之前确定失败不关闩_完成审计失败在清屏障前闭闩() {
    let fixture = make_fixture(false, false);
    let plan = make_plan(&fixture);
    fail_repair_at(&fixture.dir.0, RepairBarrier::BeforePending);
    let error = fixture
        .memory
        .graph_resolve_legacy_project(&Management, &fixture.owner, plan, true, 20)
        .unwrap_err();
    assert!(!error.is::<GraphScopeRepairUnconfirmed>() && !error.is::<GraphCommitUnconfirmed>());
    assert!(!pending(&fixture.dir.0));
    assert_eq!(
        fixture
            .memory
            .get_entry_public(&fixture.sources[0].id)
            .unwrap()
            .unwrap()
            .version,
        1
    );
    assert_eq!(
        fixture.graph.management_availability().unwrap(),
        GraphAvailability::Ready { revision: 1 }
    );

    let audit_failure = make_fixture(false, false);
    let plan = make_plan(&audit_failure);
    let error = audit_failure
        .memory
        .graph_resolve_legacy_project_checked(
            &Management,
            &audit_failure.owner,
            plan,
            true,
            20,
            &|_| anyhow::bail!("隔离完成审计未确认"),
        )
        .unwrap_err();
    assert!(error.is::<GraphScopeRepairUnconfirmed>());
    assert_pending_closed(
        &audit_failure.memory,
        &audit_failure.graph,
        &audit_failure.dir.0,
        &audit_failure.sources[0].id,
    );
}

#[test]
fn 原来源授权在历史或正文写入后撤销不能伪装为无副作用拒绝() {
    struct Revocable<'a> {
        pinned: &'a RepairOwner,
        root: &'a Path,
        after_entry: bool,
    }
    impl GraphScopeRepairAuthority for Revocable<'_> {
        fn check_target_project(
            &self,
            target: &GraphRecordTarget,
            previous: &GraphRecord,
            project_id: &str,
        ) -> Result<()> {
            self.pinned
                .check_target_project(target, previous, project_id)
        }
        fn check_current_source(
            &self,
            previous: &SourceDocument,
            current: &MemoryEntry,
        ) -> Result<()> {
            self.pinned.check_current_source(previous, current)?;
            let changed = if self.after_entry {
                let entry: MemoryEntry = serde_json::from_slice(&bytes(
                    self.root,
                    crate::memory::ENTRIES,
                    &current.id,
                    "json",
                ))?;
                entry.version_label() > current.version_label()
            } else {
                std::str::from_utf8(&bytes(
                    self.root,
                    crate::memory::HISTORY,
                    &current.id,
                    "jsonl",
                ))?
                .lines()
                .map(serde_json::from_str::<MemoryHistoryRow>)
                .collect::<std::result::Result<Vec<_>, _>>()?
                .iter()
                .any(|row| row.version > current.version_label())
            };
            anyhow::ensure!(!changed, "隔离来源登记已撤权");
            Ok(())
        }
    }
    for after_entry in [false, true] {
        let fixture = make_fixture(false, false);
        let plan = make_plan(&fixture);
        let revoked = Revocable {
            pinned: &fixture.owner,
            root: &fixture.dir.0,
            after_entry,
        };
        let error = fixture
            .memory
            .graph_resolve_legacy_project(&Management, &revoked, plan, true, 20)
            .unwrap_err();
        assert!(
            error.is::<GraphScopeRepairDenied>()
                && error.is::<GraphScopeRepairUnconfirmed>()
                && error.is::<GraphCommitUnconfirmed>()
        );
        assert_pending_closed(
            &fixture.memory,
            &fixture.graph,
            &fixture.dir.0,
            &fixture.sources[0].id,
        );
    }
}

#[test]
fn 进程无旧句柄时残留或损坏屏障也不解析为已完成_空集合才可正常打开() {
    let dir = Temp::new();
    let path = dir.0.join("memory_graph_scope_repair_pending");
    std::fs::create_dir(&path).unwrap();
    assert_eq!(
        MemoryStore::open(&dir.0)
            .unwrap()
            .entries_public()
            .unwrap()
            .len(),
        0
    );
    std::fs::write(path.join("active.json"), b"{\"state\":\"completed\"}").unwrap();
    assert!(MemoryStore::open(&dir.0)
        .unwrap()
        .entries_public()
        .unwrap_err()
        .is::<crate::memory::MemoryCommitUnconfirmed>());
    assert!(MemoryGraphStore::open(&dir.0).is_err());
    assert_eq!(
        std::fs::read(path.join("active.json")).unwrap(),
        b"{\"state\":\"completed\"}"
    );
}

#[test]
fn 正在抽取已遗忘历史损坏或非project旧作用域均不借修复接纳() {
    for state in ["running", "forgotten", "history", "unknown", "session"] {
        let fixture = make_fixture(false, false);
        if state == "running" {
            fixture
                .graph
                .inner
                .state
                .lock()
                .snapshot
                .sources
                .get_mut(&fixture.sources[0].id)
                .unwrap()
                .extraction = GraphExtractionState::Running {
                source_version: 1,
                attempt_id: "fixture-attempt".into(),
                model: "fixture/no-network".into(),
                started_at_ms: 10,
            };
        } else if state == "forgotten" {
            fixture.memory.forget(&fixture.sources[0].id).unwrap();
        } else if state == "history" {
            let path = fixture
                .dir
                .0
                .join(crate::memory::HISTORY)
                .join(format!("{}.jsonl", fixture.sources[0].id));
            let mut original = std::fs::read(&path).unwrap();
            original.extend_from_slice(b"{\"version\":2");
            std::fs::write(path, original).unwrap();
        } else {
            let mut snapshot = fixture.graph.inner.state.lock();
            for source in snapshot.snapshot.sources.values_mut() {
                source.entry.scope = state.into();
                source.meta.domain.location = GraphLocation::LegacyUnresolved {
                    original_scope: state.into(),
                };
            }
            for entity in snapshot.snapshot.entities.values_mut() {
                entity.meta.domain.location = GraphLocation::LegacyUnresolved {
                    original_scope: state.into(),
                };
            }
            for assertion in snapshot.snapshot.assertions.values_mut() {
                assertion.meta.domain.location = GraphLocation::LegacyUnresolved {
                    original_scope: state.into(),
                };
            }
        }
        assert!(
            fixture
                .memory
                .graph_plan_legacy_project_repair(
                    &Management,
                    &fixture.owner,
                    1,
                    &fixture.targets,
                    &fixture.owner.project
                )
                .is_err(),
            "{state}"
        );
        assert!(!pending(&fixture.dir.0));
    }
}
