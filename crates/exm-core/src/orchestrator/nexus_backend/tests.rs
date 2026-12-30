use super::*;
use crate::config::ExmConfig;
use std::time::Duration;

struct Rig {
    core: Arc<crate::Core>,
    session: String,
    project: PathBuf,
    root: PathBuf,
}

impl Rig {
    fn new(group: bool, enabled: bool) -> Self {
        let root = std::env::temp_dir().join(format!("exm-nexus-chat-{}", new_id()));
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let project = project.canonicalize().unwrap();
        let mut cfg = ExmConfig::load(&root);
        cfg.data_dir = root.join("data");
        cfg.agents_dir = root.join("registry");
        cfg.workspace_root = root.join("workspace");
        cfg.memory_md_path = root.join("workspace/MEMORY.md");
        cfg.mcp_servers.clear();
        cfg.memory_enabled = false;
        cfg.nexus.devices.clear();
        cfg.use_mock = false;
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        cfg.llm_profiles.clear();
        cfg.experiments = Default::default();
        let mut link = crate::nexus::cli_fixture("codex", &root);
        link.enabled = enabled;
        link.cli_model = "isolated-model".to_string();
        link.cli_provider = "responses".to_string();
        link.cli_base_url = "http://127.0.0.1:1/v1".to_string();
        link.api_key = "private-credential-must-not-appear-in-history".to_string();
        let id = link.id.clone();
        cfg.nexus.links = vec![link];
        let core = Arc::new(crate::Core::with_config(cfg).unwrap());
        let agent = |name: &str| {
            serde_json::from_value::<AgentDefinition>(json!({
                "identifier":name,"name":name,"domain":"test","description":"isolated",
                "tier":"orchestrator","link":id,"linkMode":"backend","tools":["read"]
            }))
            .unwrap()
        };
        let target = if group {
            let group = core
                .registry
                .create_group(None, "isolated", "test")
                .unwrap();
            for name in ["main-cli", "member-cli"] {
                core.registry
                    .upsert_agent(&group.id, agent(name), Some(format!("identity-{name}")))
                    .unwrap();
            }
            core.registry.set_primary(&group.id, "main-cli").unwrap();
            group.id
        } else {
            core.registry
                .upsert_single(agent("main-cli"), Some("identity-main-cli".into()))
                .unwrap();
            "single:main-cli".to_string()
        };
        let session = core
            .create_session_for_target_in(
                "isolated",
                &target,
                Some(project.to_string_lossy().into_owned()),
            )
            .unwrap()
            .id;
        Self {
            core,
            session,
            project,
            root,
        }
    }

    fn input(&self) -> String {
        std::fs::read_to_string(self.project.join("cli-input")).unwrap()
    }
    fn events(&self, name: &str) -> Vec<serde_json::Value> {
        self.core
            .store
            .list_events(&self.session)
            .unwrap()
            .into_iter()
            .filter_map(|row| {
                let event = row.get("payload")?;
                (event["type"] == name).then(|| event["payload"].clone())
            })
            .collect()
    }
    fn messages(&self) -> Vec<crate::types::ChatMessage> {
        self.core.store.list_messages(&self.session, 0).unwrap()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn backend_single_preserves_history_and_receipts_without_local_credentials() {
    let f = Rig::new(false, true);
    for question in ["one-用户输入", "two-用户输入"] {
        f.core.chat(&f.session, question).await.unwrap();
        assert_eq!(f.input().matches(question).count(), 1);
    }
    let input = f.input();
    assert!(
        input.contains("identity-main-cli")
            && input.contains("one-用户输入")
            && input.contains("fixture-reply")
    );
    assert!(!input.contains("private-credential"));
    assert!(!f.root.join("workspace/cli-input").exists());
    assert_eq!(f.messages().len(), 4);
    let events = f.events("run.finished");
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| e["completionReason"] == "completed"
        && e["linkMode"] == "backend"
        && e["usageSource"] == "external"));
    let usage = f.core.store.usage_total_checked(&f.session).unwrap();
    assert_eq!((usage.0, usage.1), (0, 0));
    assert!(
        !serde_json::to_string(&f.core.store.list_events(&f.session).unwrap())
            .unwrap()
            .contains("private-credential")
    );
}

#[tokio::test]
async fn primary_skips_planner_and_directed_member_cannot_read_another_members_messages() {
    let f = Rig::new(true, true);
    f.core.chat(&f.session, "old-goal").await.unwrap();
    assert!(f.input().contains("identity-main-cli"));
    for (id, input) in [
        ("other-member", "SECRET-PRIVATE"),
        ("member-cli", "my-previous-reply"),
    ] {
        f.core
            .store
            .add_message(
                &f.session,
                MessageRole::Unit,
                Some(id),
                vec![Statement::report(input)],
            )
            .unwrap();
    }
    f.core
        .chat_with_agent(&f.session, "member-cli", "unit-question")
        .await
        .unwrap();
    let input = f.input();
    assert!(
        input.contains("identity-member-cli")
            && input.contains("my-previous-reply")
            && input.contains("old-goal")
    );
    assert!(!input.contains("SECRET-PRIVATE"));
    assert_eq!(input.matches("unit-question").count(), 1);
    assert_eq!(f.messages().last().unwrap().role, MessageRole::Unit);
    assert_eq!(f.events("unit.finished").len(), 1);
    assert_eq!(f.events("run.finished").len(), 1);
}

#[tokio::test]
async fn directed_single_ignores_same_named_active_group_member() {
    let f = Rig::new(false, true);
    let registry = &f.core.registry;
    let group = registry.create_group(None, "other", "test").unwrap();
    let mut member = registry.single("main-cli").unwrap();
    member.link = None;
    member.link_mode = LinkMode::Delegate;
    member.prompt_file.clear();
    registry
        .upsert_agent(&group.id, member, Some("other-group-identity".into()))
        .unwrap();
    registry.set_active_group(&group.id).unwrap();

    f.core
        .chat_with_agent(&f.session, "main-cli", "direct-single")
        .await
        .unwrap();
    let input = f.input();
    assert!(input.contains("identity-main-cli") && !input.contains("other-group-identity"));
    assert_eq!(f.events("unit.finished")[0]["linkMode"], "backend");
    assert_eq!(registry.active_scope(), group.id);
}

#[tokio::test]
async fn directed_missing_member_and_unrelated_single_are_rejected_before_ingest() {
    let f = Rig::new(true, true);
    let registry = &f.core.registry;
    let group = f
        .core
        .store
        .get_session(&f.session)
        .unwrap()
        .unwrap()
        .group_id;
    let mut member = registry.session_agent(&group, "member-cli").unwrap();
    member.prompt_file.clear();
    registry
        .upsert_single(member, Some("unrelated-single".into()))
        .unwrap();
    registry.remove_agent(&group, "member-cli").unwrap();
    let mut main = registry.session_agent(&group, "main-cli").unwrap();
    main.prompt_file.clear();
    registry
        .upsert_single(main, Some("single-main".into()))
        .unwrap();
    let single = f
        .core
        .create_session_for_target_in("single", "single:main-cli", None)
        .unwrap();
    for session in [&f.session, &single.id] {
        let error = f
            .core
            .chat_with_agent(session, "member-cli", "must-not-leak")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("原会话中未找到个体"), "{error}");
        // 收束时保留失败提示，但既不接纳用户输入，也不产生冒名的成员回复。
        let rows = f.core.store.list_messages(session, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].role, MessageRole::System);
        assert!(rows[0].statements[0].text.contains("原会话中未找到个体"));
        assert!(!rows[0].statements[0].text.contains("must-not-leak"));
    }
    assert!(!f.project.join("cli-started").exists());
    assert!(!f.root.join("workspace/cli-started").exists());
}

#[tokio::test]
async fn failed_link_publication_keeps_old_authorization_revoked_until_explicit_recovery() {
    let f = Rig::new(false, true);
    let old = f.core.orchestrator();
    let cfg = f.core.config();
    let id = &cfg.nexus.links[0].id;
    let mut changed = (*cfg).clone();
    changed.nexus.links[0].enabled = false;
    // 已存在的目录不能写成配置文件。只阻断本次独立测试的保存。
    changed.config_path = f.project.clone();
    assert!(f.core.apply_config(changed).is_err());
    assert!(Arc::ptr_eq(&cfg, &f.core.config()));
    assert!(old.nexus_leases.check(id).is_err());
    assert!(f.core.chat(&f.session, "no-replay").await.is_err());
    assert!(!f.project.join("cli-started").exists());
    f.core.apply_config((*cfg).clone()).unwrap();
    assert!(old.nexus_leases.check(id).is_err());
    f.core.orchestrator().nexus_leases.check(id).unwrap();
    f.core.chat(&f.session, "recovered").await.unwrap();
    assert!(f.input().contains("recovered"));
}

#[tokio::test]
async fn changing_an_active_link_cancels_the_old_round_and_rejects_late_replies() {
    for disable in [true, false] {
        let f = Rig::new(false, true);
        let old = f.core.orchestrator();
        let id = f.core.config().nexus.links[0].id.clone();
        let round = Box::pin(f.core.chat(&f.session, "SLEEP-SPAWN-TEST"));
        let changed = async {
            while !f.project.join("cli-started").is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let mut cfg = (*f.core.config()).clone();
            cfg.max_session_tokens = 1_000_000;
            f.core.apply_config(cfg.clone()).unwrap();
            old.nexus_leases.check(&id).unwrap();
            if disable {
                cfg.nexus.links[0].enabled = false;
            } else {
                cfg.nexus.links[0].cli_base_url = "http://127.0.0.1:2/v1".into();
            }
            f.core.apply_config(cfg).unwrap();
            assert!(old.nexus_leases.check(&id).is_err());
            assert_eq!(
                f.core.orchestrator().nexus_leases.check(&id).is_err(),
                disable
            );
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(40), async {
            tokio::join!(round, changed)
        })
        .await
        .expect("配置热更新必须在 CLI 自行退出前取消旧轮次");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("智能连结已停用或设置已变化"), "{error}");
        assert!(!f.project.join("cli-finished").exists());
        assert!(f
            .messages()
            .iter()
            .all(|m| !matches!(m.role, MessageRole::Unit | MessageRole::Orchestrator)));
        assert!(f.events("orchestrator.token").is_empty());
        assert_eq!(f.events("run.finished").len(), 1);
    }
}

#[tokio::test]
async fn disabled_restricted_and_nonzero_exit_never_fall_back_to_the_model() {
    let f = Rig::new(false, false);
    let error = f
        .core
        .chat(&f.session, "disabled")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("停用"), "{error}");
    assert!(!f.project.join("cli-started").exists());
    let f = Rig::new(false, true);
    for scope in [ToolScope::Chat, ToolScope::Tools] {
        let error = f
            .core
            .chat_scoped(&f.session, "restricted", scope)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("作用域"), "{error}");
    }
    assert!(!f.project.join("cli-started").exists());
    let error = f
        .core
        .chat(&f.session, "FIXTURE-FAIL")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("CLI") && !error.contains("fixture-secret-error"),
        "{error}"
    );
    assert!(f.project.join("cli-started").exists());
    assert!(!f
        .messages()
        .iter()
        .any(|m| m.role == MessageRole::Orchestrator));
    assert_eq!(f.events("run.finished").len(), 3);
}

#[tokio::test]
async fn backend_refuses_planning_images_and_unverifiable_context_before_launch() {
    let f = Rig::new(false, true);
    crate::plan::set_plan_mode(&f.session, true);
    let result = f.core.chat(&f.session, "plan-only").await;
    crate::plan::set_plan_mode(&f.session, false);
    assert!(result.unwrap_err().to_string().contains("计划模式"));

    crate::image_stash::stage(&f.session, vec!["data:image/png;base64,AA==".into()]);
    let error = f.core.chat(&f.session, "image").await.unwrap_err();
    assert!(error.to_string().contains("仅接收文本"), "{error}");
    assert!(crate::image_stash::take(&f.session).is_empty());

    let orch = f.core.orchestrator();
    for pruning in [true, false] {
        {
            let mut cfg = orch.config_snapshot.write();
            cfg.experiments.context_pruning = pruning;
            cfg.experiments.instruction_memory = !pruning;
        }
        let error = f.core.chat(&f.session, "protected").await.unwrap_err();
        assert!(error.to_string().contains("停止发送"), "{error}");
    }
    assert!(!f.project.join("cli-started").exists());
    let messages = f.messages();
    assert_eq!(messages.len(), 8);
    for (pair, input) in
        messages
            .as_chunks::<2>()
            .0
            .iter()
            .zip(["plan-only", "image", "protected", "protected"])
    {
        assert_eq!(pair[0].role, MessageRole::User);
        assert_eq!(pair[0].statements[0].text, input);
        assert_eq!(pair[1].role, MessageRole::System);
        assert!(pair[1].statements[0].text.contains("本轮运行失败"));
    }
}

#[tokio::test]
async fn backend_requires_the_original_workspace_and_registered_binding() {
    let f = Rig::new(true, true);
    let group = f
        .core
        .store
        .get_session(&f.session)
        .unwrap()
        .unwrap()
        .group_id;
    let orch = f.core.orchestrator();
    let mut def = f.core.registry.session_agent(&group, "member-cli").unwrap();
    let context = crate::core::sessions::parse_session_scope(&f.core.registry, &group);
    crate::registry::round_scope_decl::ROUND_SCOPE
        .scope(context, async {
            let check =
                |def: &AgentDefinition| orch.nexus_target(def, &f.session, ToolScope::Computer);
            assert_eq!(check(&def).unwrap().1, f.project);
            crate::workspace::scope(Some(f.root.clone()), async {
                assert!(check(&def).err().unwrap().to_string().contains("工作目录"));
            })
            .await;
            def.link_mode = LinkMode::Delegate;
            assert!(check(&def)
                .err()
                .unwrap()
                .to_string()
                .contains("用途已变化"));
        })
        .await;
    assert!(!f.project.join("cli-started").exists());
}

#[tokio::test]
async fn stopping_backend_reaps_cli_and_does_not_deliver_a_late_reply() {
    let f = Rig::new(false, true);
    let core = f.core.clone();
    let session = f.session.clone();
    let handle = tokio::spawn(async move { core.chat(&session, "SLEEP-SPAWN-TEST").await });
    tokio::time::timeout(Duration::from_secs(15), async {
        while !f.project.join("cli-started").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(crate::round_trace::request_cancel(&f.session));
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .unwrap()
        .unwrap()
        .expect("显式停止须正常完成取消收束");
    let messages = f.messages();
    let stopped = messages.last().unwrap();
    assert_eq!(stopped.role, MessageRole::System);
    assert!(stopped
        .statements
        .iter()
        .any(|item| item.text.contains("本轮已被用户停止")));
    assert!(!f
        .messages()
        .iter()
        .any(|m| m.role == MessageRole::Orchestrator));
    assert_eq!(f.events("run.finished")[0]["completionReason"], "cancelled");
}

#[tokio::test]
async fn graph_member_backend_and_legacy_delegation_have_different_inputs() {
    let f = Rig::new(true, true);
    let _round = crate::round_trace::RoundGuard::begin(&f.session);
    for mode in [LinkMode::Backend, LinkMode::Delegate] {
        f.core
            .registry
            .update_agent(
                "member-cli",
                &crate::registry::AgentPatch {
                    link_mode: Some(mode),
                    ..Default::default()
                },
            )
            .unwrap();
        let plan: OrchestratorPlan = serde_json::from_value(json!({
            "routeLevel":"L1", "goal":"parent-goal", "boundary":{"inScope":[],"forbidden":["boundary-item"]},
            "nodes":[{"id":"N1","title":"node","objective":"node-objective","agentIdentifier":"member-cli",
                "priority":"P1", "acceptance":["node-acceptance"]}]
        })).unwrap();
        let graph = TaskGraphModel::from_plan(&plan, &f.session);
        let ctx = ExecCtx {
            orchestrator: f.core.orchestrator(),
            session_id: f.session.clone(),
            execution_id: new_id(),
            plan,
            reports: Default::default(),
            completion_reasons: Default::default(),
            scope: ToolScope::Computer,
        };
        let result = ctx.run_node(graph.list().pop().unwrap()).await;
        assert_eq!(result.status, TaskStatus::Done, "{:?}", result.error);
        assert!(result.sync_report_id.is_some());
        assert_eq!(
            ctx.reports.lock().await[&result.node_id].summary,
            "fixture-reply"
        );
        let input = f.input();
        assert!(input.contains("node-objective") && input.contains("node-acceptance"));
        assert_eq!(
            input.contains("identity-member-cli"),
            mode == LinkMode::Backend
        );
        assert_eq!(input.contains("boundary-item"), mode == LinkMode::Backend);
    }
}
