//! 独立可信 owner 夹具；仅编写，未运行，不访问生产根或模型。
use super::*;
use crate::memory::{MemoryDraft, MemoryEntry, MemoryKind};
use std::path::PathBuf;

struct Fixture {
    root: PathBuf,
    workspace: String,
    core: crate::Core,
}
impl Fixture {
    fn new() -> Self {
        let root =
            PathBuf::from("/tmp/opencode").join(format!("repair-owner-{}", uuid::Uuid::new_v4()));
        let workspace = root.join("project-a");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = crate::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.data_dir = root.join("data");
        config.workspace_root = workspace.clone();
        config.agents_dir = root.join("registry");
        config.memory_md_path = workspace.join("MEMORY.md");
        config.memory_enabled = true;
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        Self {
            workspace: workspace.to_str().unwrap().into(),
            core: crate::Core::with_config(config).unwrap(),
            root,
        }
    }
    fn stage(&self, draft: MemoryDraft) -> (MemoryEntry, SourceDocument, Vec<GraphRecordTarget>) {
        let entry = self.core.memory.remember(&draft).unwrap();
        self.core.memory_graph_source_accepted(&entry);
        let graph = MemoryGraphStore::open(&self.core.config().data_dir).unwrap();
        let snapshot = graph.edit_snapshot(1).unwrap();
        let source = snapshot.sources[&entry.id].clone();
        let targets = vec![GraphRecordTarget {
            id: entry.id.clone(),
            expected_revision: source.meta.revision,
        }];
        (entry, source, targets)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
struct ReadAll;
impl GraphManagementAuthority for ReadAll {
    fn can_read_domain(&self, _: &GraphDomain) -> Result<bool> {
        Ok(true)
    }
}
struct ReadNothing;
impl GraphManagementAuthority for ReadNothing {
    fn can_read_domain(&self, _: &GraphDomain) -> Result<bool> {
        Ok(false)
    }
}

#[test]
fn 工厂只冻结明确目标及当前真实记录_客户端随机摘要或相同版本正文不可替代() {
    let fixture = Fixture::new();
    let (entry, source, targets) = fixture.stage(MemoryDraft::new(
        MemoryKind::Fact,
        "旧项目",
        "已批准的普通材料",
    ));
    let owner = fixture
        .core
        .memory_graph_scope_repair_owner(&ReadAll, &fixture.workspace, 1, &targets)
        .unwrap();
    let project = project_key(&fixture.workspace).unwrap();
    let record = GraphRecord::Source(source.clone());
    owner
        .check_target_project(&targets[0], &record, &project)
        .unwrap();
    owner.check_current_source(&source, &entry).unwrap();
    assert!(owner
        .check_target_project(&targets[0], &record, "client-selected-project")
        .is_err());
    let mut changed = record.clone();
    if let GraphRecord::Source(source) = &mut changed {
        source.entry.body.push_str(" 替换正文");
    }
    assert!(
        owner
            .check_target_project(&targets[0], &changed, &project)
            .is_err(),
        "同 meta/CAS 不等于原完整记录"
    );
    let extra = GraphRecordTarget {
        id: "not-approved".into(),
        expected_revision: 1,
    };
    assert!(owner
        .check_target_project(&extra, &record, &project)
        .is_err());
    let mut plan = fixture
        .core
        .memory_graph_plan_legacy_project_repair(
            &ReadAll,
            &owner,
            "explicit-target",
            1,
            &targets,
            &project,
        )
        .unwrap();
    plan.fingerprint = "a".repeat(64);
    assert!(fixture
        .core
        .memory
        .graph_resolve_legacy_project(&ReadAll, &owner, plan, true, crate::types::now_ms())
        .unwrap_err()
        .is::<GraphConflict>());
    assert!(!fixture
        .core
        .config()
        .data_dir
        .join("memory_graph_scope_repair_pending")
        .exists());
}

#[test]
fn 不从cwd或管理读取权补项目_非规范别名超限版本和未授权范围均拒绝() {
    let fixture = Fixture::new();
    let (_, _, targets) = fixture.stage(MemoryDraft::new(MemoryKind::Fact, "旧项目", "合法材料"));
    for root in ["", ".", "relative-project"] {
        assert!(fixture
            .core
            .memory_graph_scope_repair_owner(&ReadAll, root, 1, &targets)
            .is_err());
    }
    let alias = fixture.root.join("project-alias");
    std::os::unix::fs::symlink(&fixture.workspace, &alias).unwrap();
    assert!(fixture
        .core
        .memory_graph_scope_repair_owner(&ReadAll, alias.to_str().unwrap(), 1, &targets)
        .is_err());
    assert!(fixture
        .core
        .memory_graph_scope_repair_owner(&ReadNothing, &fixture.workspace, 1, &targets)
        .is_err());
    assert!(fixture
        .core
        .memory_graph_scope_repair_owner(
            &ReadAll,
            &fixture.workspace,
            REPAIR_MAX_EXACT_REVISION,
            &targets
        )
        .is_err());
    let mut oversized = targets.clone();
    oversized[0].expected_revision = REPAIR_MAX_EXACT_REVISION;
    assert!(fixture
        .core
        .memory_graph_scope_repair_owner(&ReadAll, &fixture.workspace, 1, &oversized)
        .is_err());
    assert!(fixture
        .core
        .memory_graph_scope_repair_owner(
            &ReadAll,
            &fixture.workspace,
            1,
            &vec![targets[0].clone(); 257]
        )
        .is_err());
}

#[test]
fn 学习来源须由原会话冻结项目和当前登记验证_不能把缺冻结或已删除会话补成项目授权() {
    let fixture = Fixture::new();
    let group = fixture.core.active_group();
    let original = fixture
        .core
        .store
        .create_session_in("原学习会话", &group, Some(fixture.workspace.clone()))
        .unwrap();
    let binding = crate::skill_selection::freeze_source(&fixture.core.store, &original).unwrap();
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "旧学习项目", "保留原学习来源，不接新会话");
    draft.group_id = Some(
        original
            .memory_partition
            .clone()
            .unwrap_or(original.group_id.clone()),
    );
    draft.session_id = Some(original.id.clone());
    draft.learning_source_scope = Some(binding.clone());
    draft.source_ref = Some("learning-candidate:approved-fixture".into());
    let (entry, source, targets) = fixture.stage(draft);
    let owner = fixture
        .core
        .memory_graph_scope_repair_owner(&ReadAll, &fixture.workspace, 1, &targets)
        .unwrap();
    owner.check_current_source(&source, &entry).unwrap();
    let mut missing = entry.clone();
    missing.learning_source_scope = None;
    assert!(owner.check_current_source(&source, &missing).is_err());
    let mut changed = entry.clone();
    changed
        .learning_source_scope
        .as_mut()
        .unwrap()
        .domain
        .push_str("-changed");
    assert!(owner.check_current_source(&source, &changed).is_err());
    fixture.core.store.delete_session(&original.id).unwrap();
    assert!(owner.check_current_source(&source, &entry).is_err());
    assert_eq!(entry.learning_source_scope, Some(binding));
    assert!(!fixture
        .core
        .config()
        .data_dir
        .join("memory_graph_scope_repair_pending")
        .exists());
}
