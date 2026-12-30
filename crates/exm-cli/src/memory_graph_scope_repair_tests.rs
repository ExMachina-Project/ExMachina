//! 专用 CLI 函数隔离回归；仅编写未运行，不借用普通 edit/TUI 或当前目录项目。
use super::*;
use exm_core::memory::{MemoryDraft, MemoryKind};

struct Fixture {
    root: PathBuf,
    core: Core,
    target: String,
    project: String,
    source_id: String,
}
impl Fixture {
    fn new() -> Self {
        let root =
            PathBuf::from("/tmp/opencode").join(format!("repair-cli-{}", uuid::Uuid::new_v4()));
        let workspace = root.join("approved-project");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = exm_core::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.data_dir = root.join("data");
        config.workspace_root = workspace.clone();
        config.memory_md_path = workspace.join("MEMORY.md");
        config.agents_dir = root.join("registry");
        config.memory_enabled = true;
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        let core = Core::with_config(config).unwrap();
        let target = core.active_group();
        let entry = core
            .memory
            .remember(
                &MemoryDraft::new(MemoryKind::Fact, "旧项目来源", "原文保留不重写").group(&target),
            )
            .unwrap();
        core.memory_graph_source_accepted(&entry);
        Self {
            project: workspace.to_str().unwrap().into(),
            root,
            core,
            target,
            source_id: entry.id,
        }
    }
    fn input(&self) -> RepairPlanInput {
        RepairPlanInput {
            expected_revision: 1,
            targets: vec![GraphRecordTarget {
                id: self.source_id.clone(),
                expected_revision: 1,
            }],
        }
    }
    fn plan(&self) -> GraphScopeRepairPlan {
        let value =
            repair_plan_value(&self.core, &self.target, &self.project, self.input()).unwrap();
        assert_eq!(value["committed"], false);
        assert_eq!(value["replayAllowed"], false);
        serde_json::from_value(value["plan"].clone()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn cli手工_json计划确认必须明确project_target及全部来源确认开关() {
    let fixture = Fixture::new();
    let plan = fixture.plan();
    let request = || RepairConfirmInput {
        plan: plan.clone(),
        confirmed: true,
    };
    assert!(!fixture
        .core
        .config()
        .data_dir
        .join("memory_graph_scope_repair_pending")
        .exists());
    assert!(repair_plan_value(&fixture.core, &fixture.target, ".", fixture.input()).is_err());
    assert!(repair_plan_value(&fixture.core, "", &fixture.project, fixture.input()).is_err());
    assert!(repair_confirm_value(
        &fixture.core,
        &fixture.target,
        &fixture.project,
        request(),
        false
    )
    .is_err());
    assert!(repair_confirm_value(
        &fixture.core,
        &fixture.target,
        &fixture.project,
        RepairConfirmInput {
            plan: plan.clone(),
            confirmed: false
        },
        true
    )
    .is_err());
    let other = fixture.root.join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    assert!(repair_confirm_value(
        &fixture.core,
        &fixture.target,
        other.to_str().unwrap(),
        request(),
        true
    )
    .is_err());
    let committed = repair_confirm_value(
        &fixture.core,
        &fixture.target,
        &fixture.project,
        request(),
        true,
    )
    .unwrap();
    assert_eq!(committed["projectId"], plan.project_id);
    assert_eq!(committed["committed"], true);
    assert_eq!(committed["replayAllowed"], false);
    assert_eq!(committed["receipt"]["revision"], 2);
    let entry = fixture
        .core
        .memory_get_entry(&fixture.source_id)
        .unwrap()
        .unwrap();
    assert_eq!(entry.version, 2);
    assert_eq!(entry.body, "原文保留不重写");
    assert!(repair_confirm_value(
        &fixture.core,
        &fixture.target,
        &fixture.project,
        request(),
        true
    )
    .unwrap_err()
    .is::<GraphConflict>());
}

#[test]
fn cli闭合解析拒绝客户端任意project_id和重复字段_坏学习来源及版本上限不绕过() {
    for value in [
        r#"{"expectedRevision":1,"targets":[],"projectId":"client-project"}"#,
        r#"{"expectedRevision":1,"expectedRevision":2,"targets":[]}"#,
    ] {
        assert!(serde_json::from_str::<RepairPlanInput>(value).is_err());
    }
    let fixture = Fixture::new();
    let mut input = fixture.input();
    input.targets[0].expected_revision = u64::MAX;
    assert!(repair_plan_value(&fixture.core, &fixture.target, &fixture.project, input).is_err());
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "坏学习来源", "原冻结缺失不能补发")
        .group(&fixture.target);
    draft.source_ref = Some("learning-candidate:unbound".into());
    let entry = fixture.core.memory.remember(&draft).unwrap();
    fixture.core.memory_graph_source_accepted(&entry);
    assert!(repair_plan_value(
        &fixture.core,
        &fixture.target,
        &fixture.project,
        RepairPlanInput {
            expected_revision: 2,
            targets: vec![GraphRecordTarget {
                id: entry.id,
                expected_revision: 1
            }],
        }
    )
    .is_err());
    assert!(!fixture
        .core
        .config()
        .data_dir
        .join("memory_graph_scope_repair_pending")
        .exists());
}

#[test]
fn cli待核验优先于底层拒绝且保留pending文件_不提供自动重开清闩() {
    let fixture = Fixture::new();
    let plan = fixture.plan();
    let pending = fixture
        .core
        .config()
        .data_dir
        .join("memory_graph_scope_repair_pending");
    std::fs::create_dir_all(&pending).unwrap();
    let marker = b"keep for explicit verification";
    std::fs::write(pending.join("active.json"), marker).unwrap();
    let error = repair_confirm_value(
        &fixture.core,
        &fixture.target,
        &fixture.project,
        RepairConfirmInput {
            plan,
            confirmed: true,
        },
        true,
    )
    .unwrap_err();
    let error = repair_command_error(error);
    assert!(error.is::<exm_core::memory::MemoryCommitUnconfirmed>());
    assert!(error.to_string().contains("replayAllowed=false"));
    assert_eq!(std::fs::read(pending.join("active.json")).unwrap(), marker);
    let unknown = repair_command_error(
        anyhow::Error::from(GraphScopeRepairDenied).context(GraphScopeRepairUnconfirmed),
    );
    assert!(unknown.to_string().contains("待核验"));
}
