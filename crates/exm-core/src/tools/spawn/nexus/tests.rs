//! 使用本地编译的假 CLI，验证真正的 spawn 准入、证据会话、后台回收与停止。
use super::*;
use crate::{
    config::ExmConfig,
    types::{new_id, MessageRole, Statement},
};
use serde_json::{json, Value};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const AGENT: &str = "linked-child-owner";
const TOOLS: &[ToolName] = &[ToolName::Spawn, ToolName::Read];

struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Rig {
    core: crate::Core,
    calls: Arc<AtomicUsize>,
    session: String,
    project: PathBuf,
    _root: Root,
}

impl Rig {
    fn new(enabled: bool) -> Self {
        let base = if cfg!(unix) {
            PathBuf::from("/tmp/opencode")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!("exm-cli-spawn-{}", new_id()));
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let project = project.canonicalize().unwrap();
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let mut cfg = ExmConfig::load(&root);
        cfg.use_mock = true;
        cfg.memory_enabled = false;
        cfg.data_dir = root.join("data");
        cfg.agents_dir = root.join("registry");
        cfg.workspace_root = root.join("workspace");
        cfg.memory_md_path = root.join("workspace/MEMORY.md");
        cfg.nexus.devices.clear();
        cfg.mcp_servers.clear();
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        cfg.llm_profiles.clear();
        cfg.experiments = Default::default();
        let mut link = crate::nexus::cli_fixture("codex", &root);
        link.enabled = enabled;
        let id = link.id.clone();
        cfg.nexus.links = vec![link];
        let core = crate::Core::with_config(cfg).unwrap();
        let def: AgentDefinition = serde_json::from_value(json!({
            "identifier":AGENT,"name":"Linked fixture", "description":"isolated spawn", "tier":"orchestrator",
            "domain":"fixture", "tools":["spawn", "read"], "linkMode":"subagent", "link":id
        })).unwrap();
        core.registry.upsert_single(def, None).unwrap();
        let session = core
            .create_session_for_target_in(
                "fixture",
                &format!("single:{AGENT}"),
                Some(project.to_string_lossy().into_owned()),
            )
            .unwrap()
            .id;
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        core.orchestrator()
            .tools
            .set_spawn_outcome_executor(Arc::new(move |_, _, _, _| {
                counter.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Ok(crate::runtime::SpawnExecutionOutput::completed(
                        "native-model",
                    ))
                })
            }));
        Self {
            core,
            calls,
            session,
            project,
            _root: Root(root),
        }
    }

    async fn execute(&self, args: Value) -> ToolResult {
        self.core
            .orchestrator()
            .tools
            .execute(AGENT, &self.session, TOOLS, ToolName::Spawn, &args)
            .await
    }

    fn use_group(&mut self, mode: LinkMode) {
        self.core
            .registry
            .create_group(Some("spawn-team".into()), "Team", "fixture")
            .unwrap();
        let mut def = self.core.registry.single(AGENT).unwrap();
        def.link_mode = mode;
        def.prompt_file.clear();
        self.core
            .registry
            .upsert_agent("spawn-team", def, None)
            .unwrap();
        self.core.registry.set_active_single(Some(AGENT)).unwrap();
        self.session = self
            .core
            .create_session_for_target_in(
                "group",
                "spawn-team",
                Some(self.project.to_string_lossy().into_owned()),
            )
            .unwrap()
            .id;
    }

    fn records(&self) -> Vec<SpawnExecutionRecord> {
        self.core
            .store
            .list_spawn_executions(&self.session)
            .unwrap()
    }

    async fn wait_for(&self, ready: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("CLI child did not settle: {:?}", self.records()));
    }
}

#[tokio::test]
async fn linked_spawn_only_sends_task_and_uses_normal_child_receipt() {
    let rig = Rig::new(true);
    let _parent = crate::round_trace::RoundGuard::begin(&rig.session);
    rig.core
        .store
        .add_message(
            &rig.session,
            MessageRole::User,
            None,
            vec![Statement::report("PRIVATE-PARENT-MESSAGE")],
        )
        .unwrap();
    let output = rig
        .execute(json!({"task":"isolated-child-request", "tools":["read"]}))
        .await;
    assert!(output.ok, "{:?}", output.error);
    assert!(output.output.contains("fixture-reply"));
    let records = rig.records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.status, "done");
    assert_eq!(
        record.parent_execution_id,
        crate::round_trace::execution_id(&rig.session)
    );
    assert!(
        output.output.contains(&record.child_session_id)
            && output.output.contains(&record.spawn_id)
    );
    let child = rig
        .core
        .store
        .get_session(&record.child_session_id)
        .unwrap()
        .unwrap();
    assert_eq!(child.parent_session.as_deref(), Some(rig.session.as_str()));
    assert_eq!(
        rig.core
            .store
            .list_messages(&child.id, 0)
            .unwrap()
            .last()
            .unwrap()
            .statements[0]
            .text,
        "fixture-reply"
    );
    let prompt = std::fs::read_to_string(rig.project.join("cli-input")).unwrap();
    assert_eq!(prompt, "isolated-child-request");
    assert!(!prompt.contains("PRIVATE-PARENT-MESSAGE"));
    assert_eq!(rig.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn linked_background_finishes_after_parent_round_and_can_be_collected() {
    let rig = Rig::new(true);
    let parent = crate::round_trace::RoundGuard::begin(&rig.session);
    let started = rig
        .execute(json!({"task":"background-request", "background":true}))
        .await;
    assert!(started.ok, "{:?}", started.error);
    drop(parent);
    rig.wait_for(|| rig.records().iter().any(|r| r.status != "running"))
        .await;
    let record = &rig.records()[0];
    assert_eq!(record.status, "done", "{:?}", record.error);
    assert!(record.background);
    let status = rig
        .execute(json!({"op":"status", "spawnId":record.spawn_id}))
        .await;
    assert!(
        status.ok && status.output.contains("fixture-reply"),
        "{:?}",
        status.error
    );
    assert_eq!(rig.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn linked_background_cancel_preserves_terminal_receipt_and_denies_nested_spawn() {
    let mut rig = Rig::new(true);
    rig.use_group(LinkMode::Subagent);
    let parent = crate::round_trace::RoundGuard::begin(&rig.session);
    let started = rig
        .execute(json!({"task":"SLEEP-SPAWN-TEST", "background":true}))
        .await;
    assert!(started.ok, "{:?}", started.error);
    drop(parent);
    rig.wait_for(|| rig.project.join("cli-started").is_file())
        .await;
    assert!(rig.core.registry.delete_group("spawn-team").is_err());
    let record = &rig.records()[0];
    let gateway = &rig.core.orchestrator().tools;
    assert_eq!(
        gateway
            .delegated_tool_names(&record.child_session_id)
            .unwrap()
            .len(),
        0
    );
    let nested = gateway
        .execute(
            AGENT,
            &record.child_session_id,
            TOOLS,
            ToolName::Spawn,
            &json!({"task":"nested"}),
        )
        .await;
    assert!(!nested.ok);
    let cancel = rig
        .execute(json!({"op":"cancel", "spawnId":record.spawn_id}))
        .await;
    assert!(cancel.ok, "{:?}", cancel.error);
    rig.wait_for(|| rig.records()[0].status != "running").await;
    assert_eq!(rig.records()[0].status, "cancelled");
    assert!(rig.records()[0].result.is_none());
    assert_eq!(rig.calls.load(Ordering::SeqCst), 0);
    rig.core.registry.delete_group("spawn-team").unwrap();
}

#[tokio::test]
async fn cli_identity_permission_and_tool_intersection_are_not_model_controlled() {
    let rig = Rig::new(true);
    for key in [
        "link",
        "linkId",
        "linkMode",
        "model",
        "cliModel",
        "command",
        "workspace",
        "agentId",
    ] {
        let mut args = json!({"task":"reject"});
        args[key] = json!("override");
        assert!(!rig.execute(args).await.ok, "{key}");
    }
    assert!(
        !rig.execute(json!({"task":"reject", "tools":["terminal"]}))
            .await
            .ok
    );
    for scope in [ToolScope::Chat, ToolScope::Tools] {
        rig.core
            .orchestrator()
            .tools
            .set_session_scope(&rig.session, scope);
        assert!(!rig.execute(json!({"task":"reject"})).await.ok);
    }
    assert!(rig.records().is_empty());
    assert_eq!(rig.calls.load(Ordering::SeqCst), 0);
    assert!(!rig.project.join("cli-input").exists());
}

#[tokio::test]
async fn disabled_link_fails_without_falling_back_to_the_local_model() {
    let rig = Rig::new(false);
    let output = rig.execute(json!({"task":"reject"})).await;
    assert!(!output.ok);
    assert_eq!(rig.records()[0].status, "failed");
    assert_eq!(rig.calls.load(Ordering::SeqCst), 0);
    assert!(!rig.project.join("cli-input").exists());
}

#[tokio::test]
async fn nonzero_cli_exit_keeps_failed_receipt_private_and_never_retries_locally() {
    let rig = Rig::new(true);
    let _parent = crate::round_trace::RoundGuard::begin(&rig.session);
    let output = rig.execute(json!({"task":"FIXTURE-FAIL"})).await;
    assert!(!output.ok);
    assert_eq!(
        std::fs::read_to_string(rig.project.join("cli-input")).unwrap(),
        "FIXTURE-FAIL"
    );
    let records = rig.records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.status, "failed");
    assert!(record.result.is_none());
    let evidence = rig
        .core
        .store
        .list_messages(&record.child_session_id, 0)
        .unwrap();
    assert_eq!(evidence.len(), 1);
    for message in [
        output.error.as_deref().unwrap(),
        record.error.as_deref().unwrap(),
        evidence[0].statements[0].text.as_str(),
    ] {
        assert!(!message.contains("fixture-secret-error"));
        assert!(!message.contains("fixture-reply"));
    }
    assert_eq!(rig.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn same_named_group_member_keeps_native_executor_when_only_single_is_linked() {
    let mut rig = Rig::new(true);
    rig.use_group(LinkMode::Delegate);
    let output = rig.execute(json!({"task":"stay-native"})).await;
    assert!(
        output.ok && output.output.contains("native-model"),
        "{:?}",
        output.error
    );
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
    assert!(!rig.project.join("cli-input").exists());
}
