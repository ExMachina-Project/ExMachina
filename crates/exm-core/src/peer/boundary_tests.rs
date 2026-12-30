//! P1/P3/P4隔离回归，仅已编写；不运行终端、网络、模型或生产会话。
use super::{bound_file_path, mutation_paths, with_tool, PeerContext, CURRENT};
use crate::{
    execution_actions::{ActionEffect, ActionGuard, CURRENT_NODE},
    peer::{
        PeerConflict, PeerControlCommand, PeerControlRequest, PeerInstance, PeerInstanceStatus,
        PeerLiveLease, PeerMemberCommand, PeerMemberRequest, PeerReceipt, PeerRun, PeerStore,
        PeerTaskStatus,
    },
    registry::LocalRegistry,
    store::Store,
    tools::{dynamic_exec, ToolGateway, ToolResult},
    types::{new_id, AgentDefinition, CompletionReason, GroupType, Session, ToolName, ToolScope},
};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

struct Rig {
    root: PathBuf,
    workspace: PathBuf,
    store: Arc<Store>,
    registry: Arc<LocalRegistry>,
    service: Arc<PeerStore>,
    session: Session,
    run: PeerRun,
    lease: Option<PeerLiveLease>,
}
fn definition(id: &str) -> AgentDefinition {
    serde_json::from_value(json!({"identifier":id,"name":id,"domain":"review","tier":"unit",
        "description":"isolated boundary fixture","tools":["read","edit","patch","filesystem","terminal"]})).unwrap()
}
impl Rig {
    fn new() -> Self {
        let root = PathBuf::from("/tmp/opencode").join(format!("exm-peer-boundary-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let workspace = root.join("project").canonicalize().unwrap();
        let store = Arc::new(Store::open(root.join("store")).unwrap());
        let registry = Arc::new(LocalRegistry::new(root.join("entities")).unwrap());
        let meta = registry
            .create_peer_group(
                Some("peer-boundary".into()),
                "peer boundary",
                "isolated fixture",
                vec![definition("same-profile"), definition("other")],
                &Default::default(),
            )
            .unwrap();
        assert_eq!(meta.group_type, GroupType::Peer);
        let session = store
            .create_typed_session(
                "peer boundary",
                &meta.id,
                Some(workspace.to_string_lossy().into_owned()),
                None,
                Some(meta.clone()),
            )
            .unwrap();
        let instances = (0..2)
            .map(|index| {
                let evidence = store
                    .create_child_session(&session.id, "isolated peer evidence")
                    .unwrap();
                PeerInstance {
                    id: format!("instance-{index}"),
                    definition_id: "same-profile".into(),
                    execution_id: new_id(),
                    evidence_session: evidence.id,
                    definition: definition("same-profile"),
                    prompt: "fixture".into(),
                    tool_names: [
                        "read",
                        "edit",
                        "patch",
                        "filesystem",
                        "terminal",
                        "fixture_custom",
                        "mcp:fixture:write",
                        "peer",
                    ]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                    status: PeerInstanceStatus::Idle,
                    wake_sequence: 1,
                    delivered_sequence: 0,
                    model_calls: 0,
                }
            })
            .collect();
        let service = PeerStore::open(store.clone()).unwrap();
        let (run, lease) = service
            .create(
                &session,
                "Respect independent task receipts and shared file versions",
                ToolScope::Computer,
                instances,
                None,
            )
            .unwrap();
        Self {
            root,
            workspace,
            store,
            registry,
            service,
            session,
            run,
            lease: Some(lease),
        }
    }
    fn read(&self) -> PeerRun {
        self.service.read(&self.session.id, &self.run.id).unwrap()
    }
    fn start(&self, actor: &str) -> PeerRun {
        self.service.start_turn(&self.run.id, actor).unwrap()
    }
    fn context(&self, actor: &str) -> PeerContext {
        let run = self.read();
        PeerContext::new(
            self.service.clone(),
            &run,
            &run.instances[actor],
            self.registry.clone(),
        )
        .unwrap()
    }
    fn gateway(&self) -> ToolGateway {
        let (events, _) = tokio::sync::broadcast::channel(32);
        ToolGateway::new(
            &self.workspace,
            self.store.clone(),
            self.registry.clone(),
            events,
            Default::default(),
        )
    }
    fn send(&self, actor: &str, request: &PeerMemberRequest) -> anyhow::Result<PeerReceipt> {
        let run = self.read();
        let member = &run.instances[actor];
        self.service.member(
            &run.id,
            &member.evidence_session,
            &member.definition_id,
            request,
        )
    }
    fn member(&self, actor: &str, command: PeerMemberCommand) -> PeerReceipt {
        self.send(
            actor,
            &PeerMemberRequest {
                expected_revision: self.read().revision,
                request_id: new_id(),
                command,
            },
        )
        .unwrap()
    }
    fn propose(
        &self,
        actor: &str,
        dependencies: Vec<String>,
        suggested_owner: Option<String>,
    ) -> String {
        self.member(
            actor,
            PeerMemberCommand::Propose {
                objective: "independent bounded work".into(),
                acceptance: vec!["independent host receipt".into()],
                dependencies,
                suggested_owner,
            },
        )
        .task_id
        .unwrap()
    }
    fn claim(&self, actor: &str, task_id: &str) {
        self.member(
            actor,
            PeerMemberCommand::Claim {
                task_id: task_id.into(),
                expected_task_revision: self.read().tasks[task_id].revision,
            },
        );
    }
    fn control(&self, command: PeerControlCommand) -> anyhow::Result<PeerRun> {
        self.service.control(
            &self.session.id,
            &self.run.id,
            &PeerControlRequest {
                expected_revision: self.read().revision,
                command,
            },
        )
    }
    async fn action(&self, actor: &str, call_id: &str, ok: bool) {
        let run = self.read();
        let member = &run.instances[actor];
        let binding = self
            .service
            .begin_tool(
                &run.id,
                &member.evidence_session,
                &member.definition_id,
                false,
            )
            .unwrap()
            .unwrap();
        CURRENT_NODE
            .scope(binding, async {
                let mut action = ActionGuard::begin(
                    self.store.clone(),
                    &member.evidence_session,
                    call_id,
                    "read",
                    ActionEffect::ReadOnly,
                )
                .unwrap();
                action.finish(ok).unwrap();
            })
            .await;
    }
    fn submit(&self, actor: &str, task: &str, call_id: &str) {
        self.member(
            actor,
            PeerMemberCommand::Submit {
                task_id: task.into(),
                expected_task_revision: self.read().tasks[task].revision,
                evidence: vec![call_id.into()],
                result: "independent artifact checked".into(),
            },
        );
    }
    async fn tool(
        &self,
        gateway: &ToolGateway,
        context: &PeerContext,
        name: &str,
        args: serde_json::Value,
    ) -> ToolResult {
        CURRENT
            .scope(
                context.clone(),
                gateway.execute_named_with_call_id(
                    &context.agent_id,
                    &context.session_id,
                    &[
                        ToolName::Read,
                        ToolName::Edit,
                        ToolName::Patch,
                        ToolName::Filesystem,
                        ToolName::Terminal,
                    ],
                    name,
                    &args,
                    Some(&new_id()),
                ),
            )
            .await
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.lease.take();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn real_gateway_keeps_peer_budget_root_distinct_from_member_action_execution() {
    let rig = Rig::new();
    let gateway = rig.gateway();
    rig.start("instance-0");
    let task = rig.read().tasks.keys().next().unwrap().clone();
    rig.claim("instance-0", &task);
    let context = rig.context("instance-0");
    let member = rig.read().instances["instance-0"].clone();
    let _budget = gateway.bind_child_budget(&rig.session.id, &member.evidence_session);
    std::fs::write(rig.workspace.join("known-file"), "original bytes").unwrap();
    let expected_root = (rig.session.id.clone(), rig.run.id.clone());
    CURRENT
        .scope(context.clone(), async {
            assert_eq!(
                gateway.context_governance_root(&member.evidence_session),
                Some(expected_root.clone())
            );
            assert!(
                rig.tool(&gateway, &context, "read", json!({"path":"known-file"}))
                    .await
                    .ok
            );
            let result = rig
                .tool(
                    &gateway,
                    &context,
                    "filesystem",
                    json!({"op":"write","path":"known-file","content":"bounded new bytes"}),
                )
                .await;
            assert!(
                result.ok,
                "真实文件工具应使用原member动作身份，而不是误比对runId：{:?}",
                result.error
            );
            assert_eq!(
                gateway.context_governance_root(&member.evidence_session),
                Some(expected_root)
            );
        })
        .await;
    let actions = rig.store.bounded_tool_actions(&rig.session.id).unwrap();
    assert_eq!(actions.len(), 2);
    for action in &actions {
        assert_eq!(action.execution_id, member.execution_id);
        assert_ne!(action.execution_id, rig.run.id);
        assert_eq!(action.evidence_session_id, member.evidence_session);
        let node = action.node.as_ref().unwrap();
        assert_eq!(node.graph_id, rig.run.id);
        assert_eq!(node.node_id, task);
        assert_eq!(node.execution_id, member.execution_id);
        assert_eq!(action.result_ok, Some(true));
    }
    assert_eq!(
        std::fs::read_to_string(rig.workspace.join("known-file")).unwrap(),
        "bounded new bytes"
    );
}

#[tokio::test]
async fn unrelated_read_never_authorizes_cached_terminal_mcp_or_custom_overwrite() {
    let rig = Rig::new();
    let gateway = rig.gateway();
    std::fs::write(rig.workspace.join("x"), "v1").unwrap();
    std::fs::write(rig.workspace.join("y"), "unrelated").unwrap();
    rig.start("instance-0");
    rig.start("instance-1");
    let initial = rig.read().tasks.keys().next().unwrap().clone();
    rig.claim("instance-0", &initial);
    let other = rig.propose("instance-0", vec![], Some("instance-1".into()));
    rig.claim("instance-1", &other);
    let a = rig.context("instance-0");
    let b = rig.context("instance-1");
    assert!(rig.tool(&gateway, &a, "read", json!({"path":"x"})).await.ok);
    assert!(rig.tool(&gateway, &b, "read", json!({"path":"x"})).await.ok);
    assert!(
        rig.tool(
            &gateway,
            &b,
            "filesystem",
            json!({"op":"write","path":"x","content":"v2"})
        )
        .await
        .ok
    );
    assert!(rig.tool(&gateway, &a, "read", json!({"path":"y"})).await.ok);
    assert!(!a.reads.lock().contains_key(&rig.workspace.join("x")));
    let epoch = rig.service.project_version(&rig.run.workspace).unwrap();
    assert_eq!(
        a.observed_epoch.load(Ordering::SeqCst),
        epoch,
        "无关读取确实已刷新项目观察点"
    );
    gateway.inject_session_tools(
        &a.session_id,
        ["fixture_custom", "mcp:fixture:write"]
            .into_iter()
            .map(|name| {
                (
                    crate::config::CustomTool {
                        name: name.into(),
                        ..Default::default()
                    },
                    dynamic_exec(|_, _, _| async { Ok("unused".into()) }),
                )
            })
            .collect(),
    );
    let dispatched = AtomicUsize::new(0);
    let before_actions = rig.store.list_tool_actions(&rig.session.id).unwrap().len();
    for (name, args) in [
        (
            "terminal",
            json!({"command":"cat x","path":"y","readOnly":true}),
        ),
        ("terminal", json!({"command":"printf v1 > x"})),
        ("mcp:fixture:write", json!({"path":"y","content":"v1"})),
        ("fixture_custom", json!({"path":"y","content":"v1"})),
    ] {
        let result = CURRENT
            .scope(
                a.clone(),
                crate::workspace::scope(
                    Some(rig.workspace.clone()),
                    with_tool(&gateway, &a.agent_id, &a.session_id, name, &args, async {
                        dispatched.fetch_add(1, Ordering::SeqCst);
                        std::fs::write(rig.workspace.join("x"), "v1").unwrap();
                        ToolResult::ok("overwritten")
                    }),
                ),
            )
            .await;
        assert!(!result.ok);
        assert!(result.error.as_deref().unwrap().contains("写集合"));
        assert_eq!(
            std::fs::read_to_string(rig.workspace.join("x")).unwrap(),
            "v2"
        );
    }
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
    assert_eq!(
        rig.service.project_version(&rig.run.workspace).unwrap(),
        epoch
    );
    assert_eq!(
        rig.store.list_tool_actions(&rig.session.id).unwrap().len(),
        before_actions
    );
    let stale = rig
        .tool(
            &gateway,
            &a,
            "filesystem",
            json!({"op":"write","path":"x","content":"v1"}),
        )
        .await;
    assert!(!stale.ok);
    assert!(stale.error.as_deref().unwrap().contains("修改现有文件前"));
    assert!(rig.tool(&gateway, &a, "read", json!({"path":"x"})).await.ok);
    assert!(
        rig.tool(
            &gateway,
            &a,
            "filesystem",
            json!({"op":"write","path":"x","content":"v3"})
        )
        .await
        .ok
    );
    assert_eq!(
        std::fs::read_to_string(rig.workspace.join("x")).unwrap(),
        "v3"
    );
}

#[tokio::test]
async fn effectful_hooks_and_path_parser_disagreements_cannot_bypass_file_versions() {
    let rig = Rig::new();
    rig.start("instance-0");
    let context = rig.context("instance-0");
    let hooked = rig.gateway().with_hooks(crate::config::HooksConfig {
        pre_tool: vec!["must-not-run".into()],
        ..Default::default()
    });
    let dispatched = AtomicUsize::new(0);
    let result = CURRENT
        .scope(
            context.clone(),
            with_tool(
                &hooked,
                &context.agent_id,
                &context.session_id,
                "read",
                &json!({"path":"y"}),
                async {
                    dispatched.fetch_add(1, Ordering::SeqCst);
                    ToolResult::ok("unused")
                },
            ),
        )
        .await;
    assert!(!result.ok);
    assert!(result.error.as_deref().unwrap().contains("钩子"));
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
    let gateway = rig.gateway();
    CURRENT.scope(context, crate::workspace::scope(Some(rig.workspace.clone()), async {
        assert_eq!(bound_file_path(&gateway, &rig.workspace, " x ").unwrap(), rig.workspace.join("x"));
        assert!(bound_file_path(&gateway, &rig.workspace, "a\\x").is_err());
        let patch = json!({"patch":"--- a/decoy\n+++ b/actual\tname.txt\n@@ -1 +1 @@\n-old\n+new\n"});
        assert_eq!(mutation_paths(&gateway, "patch", &patch).unwrap(), vec![rig.workspace.join("actual\tname.txt")]);
        for op in ["mkdir", "send_file", "future_operation"] {
            assert!(mutation_paths(&gateway, "filesystem", &json!({"op":op,"path":"x"})).is_err());
        }
    })).await;
}

#[test]
fn unowned_ready_proposal_wakes_idle_peers_once_without_assigning_or_resetting_budget() {
    let rig = Rig::new();
    let idle_turn = rig.start("instance-1");
    rig.service
        .finish_turn_bound(&idle_turn, "instance-1", CompletionReason::Completed)
        .unwrap();
    rig.start("instance-0");
    let before = rig.read();
    let request = PeerMemberRequest {
        expected_revision: before.revision,
        request_id: new_id(),
        command: PeerMemberCommand::Propose {
            objective: "new unassigned ready task".into(),
            acceptance: vec!["host receipt".into()],
            dependencies: vec![],
            suggested_owner: None,
        },
    };
    let first = rig.send("instance-0", &request).unwrap();
    let after = rig.read();
    let task = first.task_id.as_deref().unwrap();
    assert_eq!(after.tasks[task].status, PeerTaskStatus::Ready);
    assert!(after.tasks[task].owner.is_none());
    for actor in before.instances.keys() {
        assert_eq!(
            after.instances[actor].wake_sequence,
            before.instances[actor].wake_sequence + 1
        );
    }
    assert_eq!(
        after.instances["instance-1"].status,
        PeerInstanceStatus::Idle
    );
    assert!(
        after.instances["instance-1"].delivered_sequence
            < after.instances["instance-1"].wake_sequence
    );
    let replay = rig.send("instance-0", &request).unwrap();
    assert_eq!(first.revision, replay.revision);
    assert_eq!(
        serde_json::to_value(rig.read()).unwrap(),
        serde_json::to_value(&after).unwrap()
    );
    assert_eq!(
        (after.model_calls, after.known_tokens, after.reserved_tokens),
        (
            before.model_calls,
            before.known_tokens,
            before.reserved_tokens
        )
    );
    rig.start("instance-1");
    rig.claim("instance-1", task);
    assert_eq!(rig.read().tasks[task].owner.as_deref(), Some("instance-1"));
}

#[tokio::test]
async fn dependency_release_and_new_ready_work_share_bounded_stop_aware_wakes() {
    let rig = Rig::new();
    let turn = rig.start("instance-0");
    let task = rig.read().tasks.keys().next().unwrap().clone();
    rig.claim("instance-0", &task);
    let before = rig.read();
    let dependent = rig.propose("instance-0", vec![task.clone()], None);
    let proposed = rig.read();
    assert_eq!(proposed.tasks[&dependent].status, PeerTaskStatus::Proposed);
    for actor in before.instances.keys() {
        assert_eq!(
            proposed.instances[actor].wake_sequence,
            before.instances[actor].wake_sequence
        );
    }
    rig.action("instance-0", "dependency-receipt", true).await;
    rig.submit("instance-0", &task, "dependency-receipt");
    rig.service
        .finish_turn_bound(&turn, "instance-0", CompletionReason::Completed)
        .unwrap();
    rig.control(PeerControlCommand::StopInstance {
        instance_id: "instance-1".into(),
    })
    .unwrap();
    let before = rig.read();
    rig.control(PeerControlCommand::AcceptTask {
        task_id: task.clone(),
        expected_task_revision: before.tasks[&task].revision,
    })
    .unwrap();
    let ready = rig.read();
    assert_eq!(ready.tasks[&dependent].status, PeerTaskStatus::Ready);
    assert_eq!(
        ready.instances["instance-0"].wake_sequence,
        before.instances["instance-0"].wake_sequence + 1
    );
    assert_eq!(
        ready.instances["instance-1"].wake_sequence,
        before.instances["instance-1"].wake_sequence
    );
    assert_eq!(
        ready.instances["instance-1"].status,
        PeerInstanceStatus::Stopped
    );
    rig.start("instance-0");
    let before = rig.read();
    rig.propose("instance-0", vec![], None);
    let after = rig.read();
    assert_eq!(
        after.instances["instance-0"].wake_sequence,
        before.instances["instance-0"].wake_sequence + 1
    );
    assert_eq!(
        after.instances["instance-1"].wake_sequence,
        before.instances["instance-1"].wake_sequence
    );
    rig.control(PeerControlCommand::StopRun).unwrap();
    let stopped = rig.read();
    let late = PeerMemberRequest {
        expected_revision: stopped.revision,
        request_id: new_id(),
        command: PeerMemberCommand::Propose {
            objective: "late work".into(),
            acceptance: vec!["receipt".into()],
            dependencies: vec![],
            suggested_owner: None,
        },
    };
    assert!(rig.send("instance-0", &late).is_err());
    assert_eq!(
        serde_json::to_value(rig.read()).unwrap(),
        serde_json::to_value(stopped).unwrap()
    );
}

#[tokio::test]
async fn later_turn_failure_preserves_old_review_and_original_tool_receipts() {
    let rig = Rig::new();
    let first_turn = rig.start("instance-0");
    let first = rig.read().tasks.keys().next().unwrap().clone();
    rig.claim("instance-0", &first);
    rig.action("instance-0", "first-success", true).await;
    rig.submit("instance-0", &first, "first-success");
    let second = rig.propose("instance-0", vec![], None);
    rig.service
        .finish_turn_bound(&first_turn, "instance-0", CompletionReason::Completed)
        .unwrap();
    let original_task = serde_json::to_value(&rig.read().tasks[&first]).unwrap();
    let original_actions = rig.store.list_tool_actions(&rig.session.id).unwrap();
    let second_turn = rig.start("instance-0");
    rig.claim("instance-0", &second);
    rig.action("instance-0", "second-failure", false).await;
    rig.service
        .finish_turn_bound(&second_turn, "instance-0", CompletionReason::Failed)
        .unwrap();
    let after = rig.read();
    assert_eq!(
        serde_json::to_value(&after.tasks[&first]).unwrap(),
        original_task
    );
    assert_eq!(after.tasks[&first].status, PeerTaskStatus::Review);
    assert_eq!(
        after.tasks[&first].completion_reason,
        Some(CompletionReason::Completed)
    );
    assert_eq!(after.tasks[&second].status, PeerTaskStatus::Blocked);
    assert_eq!(
        after.tasks[&second].completion_reason,
        Some(CompletionReason::Failed)
    );
    let actions = rig.store.list_tool_actions(&rig.session.id).unwrap();
    for original in original_actions {
        let current = actions
            .iter()
            .find(|action| action.id == original.id)
            .unwrap();
        assert_eq!(
            serde_json::to_value(current).unwrap(),
            serde_json::to_value(original).unwrap()
        );
    }
    assert!(actions
        .iter()
        .any(|action| action.call_id == "second-failure" && action.result_ok == Some(false)));
    assert!(rig
        .control(PeerControlCommand::AcceptTask {
            task_id: second.clone(),
            expected_task_revision: after.tasks[&second].revision
        })
        .is_err());
    rig.control(PeerControlCommand::AcceptTask {
        task_id: first.clone(),
        expected_task_revision: after.tasks[&first].revision,
    })
    .unwrap();
    assert_eq!(rig.read().tasks[&first].status, PeerTaskStatus::Done);
    assert!(serde_json::to_value(rig.read().view())
        .unwrap()
        .get("memberTurns")
        .is_none());
}

#[test]
fn old_or_forged_turn_completion_cannot_finish_a_new_same_profile_turn() {
    let rig = Rig::new();
    let old = rig.start("instance-0");
    rig.propose("instance-0", vec![], None);
    rig.service
        .finish_turn_bound(&old, "instance-0", CompletionReason::Completed)
        .unwrap();
    let current = rig.start("instance-0");
    let task = rig.read().tasks.keys().next().unwrap().clone();
    rig.claim("instance-0", &task);
    let before = serde_json::to_value(rig.read()).unwrap();
    assert!(rig
        .service
        .finish_turn_bound(&old, "instance-0", CompletionReason::Failed)
        .unwrap_err()
        .is::<PeerConflict>());
    let mut forged = current.clone();
    forged
        .member_turns
        .get_mut("instance-0")
        .unwrap()
        .execution_id = current.instances["instance-1"].execution_id.clone();
    assert!(rig
        .service
        .finish_turn_bound(&forged, "instance-0", CompletionReason::Failed)
        .is_err());
    assert!(rig
        .service
        .finish_turn_bound(&current, "instance-1", CompletionReason::Failed)
        .is_err());
    assert_eq!(serde_json::to_value(rig.read()).unwrap(), before);
    rig.service
        .finish_turn_bound(&current, "instance-0", CompletionReason::Failed)
        .unwrap();
    assert_eq!(rig.read().tasks[&task].status, PeerTaskStatus::Blocked);
}

#[tokio::test]
async fn current_turn_failure_still_blocks_its_new_review_without_rewriting_receipts() {
    let rig = Rig::new();
    let turn = rig.start("instance-0");
    let task = rig.read().tasks.keys().next().unwrap().clone();
    rig.claim("instance-0", &task);
    rig.action("instance-0", "success-before-provider-failure", true)
        .await;
    rig.submit("instance-0", &task, "success-before-provider-failure");
    let actions =
        serde_json::to_value(rig.store.list_tool_actions(&rig.session.id).unwrap()).unwrap();
    rig.service
        .finish_turn_bound(&turn, "instance-0", CompletionReason::Failed)
        .unwrap();
    let after = rig.read();
    assert_eq!(after.tasks[&task].status, PeerTaskStatus::Blocked);
    assert_eq!(
        after.tasks[&task].completion_reason,
        Some(CompletionReason::Failed)
    );
    assert_eq!(
        after.tasks[&task].evidence,
        vec!["success-before-provider-failure"]
    );
    assert_eq!(
        serde_json::to_value(rig.store.list_tool_actions(&rig.session.id).unwrap()).unwrap(),
        actions
    );
}

#[tokio::test]
async fn coordination_only_failure_is_recorded_without_corrupting_an_older_review() {
    let rig = Rig::new();
    let first = rig.start("instance-0");
    let task = rig.read().tasks.keys().next().unwrap().clone();
    rig.claim("instance-0", &task);
    rig.action("instance-0", "older-review-receipt", true).await;
    rig.submit("instance-0", &task, "older-review-receipt");
    rig.propose("instance-0", vec![], None);
    rig.service
        .finish_turn_bound(&first, "instance-0", CompletionReason::Completed)
        .unwrap();
    let original = serde_json::to_value(&rig.read().tasks[&task]).unwrap();
    let second = rig.start("instance-0");
    rig.service
        .finish_turn_bound(&second, "instance-0", CompletionReason::Failed)
        .unwrap();
    let after = rig.read();
    assert_eq!(serde_json::to_value(&after.tasks[&task]).unwrap(), original);
    assert!(after
        .blockers
        .iter()
        .any(|reason| reason.contains("instance-0") && reason.contains("Failed")));
}

#[test]
fn transfer_wait_and_receiver_failure_are_bound_to_their_own_turns() {
    let rig = Rig::new();
    let sender = rig.start("instance-0");
    let receiver = rig.start("instance-1");
    let task = rig.read().tasks.keys().next().unwrap().clone();
    rig.claim("instance-0", &task);
    rig.member(
        "instance-0",
        PeerMemberCommand::Transfer {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
            to_instance: "instance-1".into(),
        },
    );
    let pending = serde_json::to_value(&rig.read().tasks[&task]).unwrap();
    rig.service
        .finish_turn_bound(&sender, "instance-0", CompletionReason::Completed)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&rig.read().tasks[&task]).unwrap(),
        pending
    );
    rig.member(
        "instance-1",
        PeerMemberCommand::AcceptTransfer {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
        },
    );
    rig.service
        .finish_turn_bound(&receiver, "instance-1", CompletionReason::Failed)
        .unwrap();
    let after = rig.read();
    assert_eq!(after.tasks[&task].owner.as_deref(), Some("instance-1"));
    assert_eq!(after.tasks[&task].status, PeerTaskStatus::Blocked);
    assert_eq!(
        after.tasks[&task].completion_reason,
        Some(CompletionReason::Failed)
    );
}

struct PendingMaintenance {
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl crate::provider::LlmProvider for PendingMaintenance {
    fn name(&self) -> &'static str {
        "isolated-pending-peer-maintenance"
    }
    async fn chat(
        &self,
        _: crate::provider::ChatRequest,
    ) -> anyhow::Result<crate::provider::ChatResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }
    async fn stream(
        &self,
        _: crate::provider::ChatRequest,
        _: tokio::sync::mpsc::UnboundedSender<crate::provider::StreamDelta>,
    ) -> anyhow::Result<crate::provider::ChatResponse> {
        anyhow::bail!("维护夹具不得隐式回退到流调用")
    }
}

#[tokio::test]
async fn maintenance_transport_uses_the_minimum_root_deadline_and_never_retries_unknown_usage() {
    let rig = Rig::new();
    rig.start("instance-0");
    let mut context = rig.context("instance-0");
    context.deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    let mut request = crate::provider::ChatRequest::new(
        "maintenance",
        vec![crate::provider::ChatMessage::user("isolated annotation")],
    );
    request.max_tokens = Some(128);
    let provider = PendingMaintenance {
        calls: AtomicUsize::new(0),
    };
    let attempt = new_id();
    let maintenance_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let result = context
        .instruction_chat_checked(
            &provider,
            request.clone(),
            &attempt,
            4096,
            "fixture/maintenance",
            maintenance_deadline,
            || Ok(()),
        )
        .await;
    assert!(result.is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let unknown = rig.read();
    assert_eq!(
        (
            unknown.model_calls,
            unknown.known_tokens,
            unknown.reserved_tokens
        ),
        (1, 0, 4096)
    );
    assert!(unknown.model_attempts[&attempt].usage.is_none());
    assert!(context
        .instruction_chat_checked(
            &provider,
            request,
            &attempt,
            4096,
            "fixture/maintenance",
            maintenance_deadline,
            || Ok(())
        )
        .await
        .is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(rig.read().reserved_tokens, 4096);
}

#[test]
fn maintenance_claim_is_unique_bound_to_reporter_and_cannot_relabel_ordinary_receipts() {
    let rig = Rig::new();
    rig.start("instance-0");
    rig.start("instance-1");
    let attempt = new_id();
    assert!(rig
        .service
        .reserve_instruction_model(
            &rig.run.id,
            "instance-1",
            &attempt,
            4096,
            "fixture/maintenance",
            &"a".repeat(64)
        )
        .is_err());
    assert!(rig
        .service
        .reserve_instruction_model(
            "another-root",
            "instance-0",
            &attempt,
            4096,
            "fixture/maintenance",
            &"a".repeat(64)
        )
        .is_err());
    let claim = rig
        .service
        .reserve_instruction_model(
            &rig.run.id,
            "instance-0",
            &attempt,
            4096,
            "fixture/maintenance",
            &"a".repeat(64),
        )
        .unwrap();
    assert!(rig
        .service
        .reserve_instruction_model(
            &rig.run.id,
            "instance-0",
            &attempt,
            4096,
            "fixture/maintenance",
            &"a".repeat(64)
        )
        .is_err());
    let mut forged = claim.clone();
    forged.instance_id = "instance-1".into();
    assert!(rig.service.settle_model(&forged, 4, 2).is_err());
    assert_eq!(
        (rig.read().model_calls, rig.read().reserved_tokens),
        (1, 4096)
    );
    rig.service.settle_model(&claim, 4, 2).unwrap();
    rig.service.settle_model(&claim, 4, 2).unwrap();
    let usage = rig.store.usage_recent(&rig.session.id, 10);
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["id"], attempt);
    assert_eq!(usage[0]["kind"], "instruction_memory");
    let ordinary = rig
        .service
        .reserve_model(
            &rig.run.id,
            "instance-0",
            2048,
            "fixture/business",
            &"b".repeat(64),
        )
        .unwrap();
    let old = serde_json::to_value(rig.read()).unwrap();
    assert!(
        old["modelAttempts"][&ordinary.id].get("purpose").is_none(),
        "普通旧记录省略purpose，反序列化仍只能是ordinary"
    );
    assert!(rig
        .service
        .reserve_instruction_model(
            &rig.run.id,
            "instance-0",
            &ordinary.id,
            2048,
            "fixture/business",
            &"b".repeat(64)
        )
        .is_err());
    rig.service.settle_model(&ordinary, 3, 2).unwrap();
    let usage = rig.store.usage_recent(&rig.session.id, 10);
    assert_eq!(usage.len(), 2);
    assert!(usage
        .iter()
        .any(|entry| entry["id"] == ordinary.id && entry["kind"] == "peer_model"));
}
