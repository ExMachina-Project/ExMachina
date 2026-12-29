use super::*;
use serde_json::{json, Value};

const ALLOW: &[ToolName] = &[
    ToolName::ContextCompact,
    ToolName::ContextView,
    ToolName::ContextPrune,
    ToolName::Programmatic,
];

#[tokio::test]
async fn direct_and_programmatic_calls_cannot_bypass_modes_or_select_foreign_sources() {
    for mode in [
        "off",
        "dynamic",
        "sliding",
        "dynamic-sliding",
        "pruning",
        "unwired",
    ] {
        let rig = Rig::new(Reply::UnknownAndStop, 10);
        let o = &rig.orchestrator;
        let session = &rig.script.session;
        let _round = crate::round_trace::RoundGuard::begin(session);
        {
            let mut cfg = o.config_snapshot.write();
            cfg.experiments.dynamic_compaction = matches!(mode, "dynamic" | "dynamic-sliding");
            cfg.experiments.sliding_context_window = matches!(mode, "sliding" | "dynamic-sliding");
            cfg.experiments.context_pruning = mode == "pruning";
            cfg.experiments.validate_context_policy().unwrap();
        }
        if mode == "unwired" {
            o.tools.set_model_router(std::sync::Weak::new());
        }
        let original =
            serde_json::to_value(o.store.context_source_messages(session).unwrap()).unwrap();
        for (name, args) in [
            (
                "context_compact",
                if mode == "dynamic" {
                    json!({"keepRecent":2,"sessionId":"foreign-session"})
                } else {
                    json!({"keepRecent":2})
                },
            ),
            ("context_view", json!({"path":"../foreign-project"})),
            (
                "context_prune",
                json!({"expectedRevision":0,"proposals":[],"sessionId":"foreign-session"}),
            ),
        ] {
            let direct = o
                .tools
                .execute_named_checked("fixture-primary", session, ALLOW, name, &args, None)
                .await
                .unwrap();
            assert!(!direct.ok, "{mode}/{name}");
            let error = direct.error.as_deref().unwrap();
            match name {
                "context_compact" if mode != "dynamic" => {
                    assert!(error.contains("仅在动态压缩开启"), "{mode}: {error}")
                }
                "context_view" | "context_prune" if mode != "pruning" => {
                    assert!(error.contains("contextPruning未开启"), "{mode}: {error}")
                }
                "context_view" | "context_prune" => {
                    assert!(error.contains("session/path"), "{mode}: {error}")
                }
                _ => assert!(
                    error.contains("只接受 keepRecent 和 note"),
                    "{mode}: {error}"
                ),
            }
            let nested = o
                .tools
                .execute_named_checked(
                    "fixture-primary",
                    session,
                    ALLOW,
                    "programmatic",
                    &json!({"steps":[{"tool":name,"args":args}]}),
                    None,
                )
                .await
                .unwrap();
            assert!(!nested.ok, "{mode}/programmatic/{name}");
            let body: Value = serde_json::from_str(&nested.output).unwrap();
            assert_ne!(body["status"], "succeeded");
            assert_eq!(body["steps"].as_array().unwrap().len(), 1);
            assert_ne!(body["steps"][0]["status"], "ok");
        }
        assert_eq!(
            serde_json::to_value(o.store.context_source_messages(session).unwrap()).unwrap(),
            original
        );
        assert_eq!(
            o.store.get_session(session).unwrap().unwrap().summary_upto,
            Some(4)
        );
        assert_eq!(o.store.usage_total_checked(session).unwrap(), (0, 0, 0));
        assert!(rig.script.summaries.lock().is_empty());
        assert!(rig.script.business.lock().is_empty());
        for collection in [
            "context_projections",
            "context_fragment_sources",
            "context_governance_roots",
        ] {
            assert!(
                !PathBuf::from(o.store.root()).join(collection).exists(),
                "{mode}/{collection}"
            );
        }
    }
}

#[test]
fn generic_tool_capabilities_use_the_same_names_and_experiment_gates() {
    use crate::{
        command::{CapabilityStatus, CommandActor, CommandActorKind, CommandEntry},
        command_service::CommandTransportContext,
    };
    let rig = Rig::new(Reply::UnknownAndStop, 0);
    let core = &rig._core;
    let session = &rig.script.session;
    let context = CommandTransportContext {
        entry: CommandEntry::Cli,
        actor: CommandActor {
            id: "fixture-owner".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into()],
        },
        authenticated: true,
        session: Some(session.clone()),
        project: core.store.get_session(session).unwrap().unwrap().workspace,
        flow: None,
        capabilities: Vec::new(),
    };
    for (dynamic, sliding, pruning) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
    ] {
        {
            let orchestrator = core.orchestrator();
            let mut cfg = orchestrator.config_snapshot.write();
            cfg.experiments.dynamic_compaction = dynamic;
            cfg.experiments.sliding_context_window = sliding;
            cfg.experiments.context_pruning = pruning;
        }
        let capabilities =
            core.tool_surface_capabilities(&context, ToolScope::Tools, Some(session));
        for (tool, available) in [
            (ToolName::ContextCompact, dynamic && !sliding && !pruning),
            (ToolName::ContextView, pruning),
            (ToolName::ContextPrune, pruning),
        ] {
            let name = format!("tool.{}", tool.key());
            let item = capabilities.iter().find(|item| item.name == name).unwrap();
            assert_eq!(
                item.status == CapabilityStatus::Available,
                available,
                "{name}"
            );
            assert!(ToolName::full_set().contains(&tool));
        }
    }
    assert!(rig.script.summaries.lock().is_empty());
    assert!(rig.script.business.lock().is_empty());
}

#[tokio::test]
async fn tool_allowlist_and_current_execution_view_are_required_even_when_pruning_is_enabled() {
    let rig = Rig::new(Reply::UnknownAndStop, 10);
    let o = &rig.orchestrator;
    let session = &rig.script.session;
    o.config_snapshot.write().experiments.context_pruning = true;
    let _round = crate::round_trace::RoundGuard::begin(session);
    let proposal = json!({
        "fragmentId":"h-local", "sourceVersion":"a".repeat(64),
        "reason":"local candidate", "action":{"action":"keep"}
    });
    for (name, args) in [
        ("context_view", json!({})),
        (
            "context_prune",
            json!({"expectedRevision":0,"proposals":[proposal]}),
        ),
    ] {
        for allow in [&[][..], ALLOW] {
            let result = o
                .tools
                .execute_named_checked("fixture-primary", session, allow, name, &args, None)
                .await
                .unwrap();
            assert!(!result.ok, "{name}");
            if !allow.is_empty() {
                assert!(result.error.unwrap().contains("当前执行尚无获准片段视图"));
            }
        }
    }
    assert!(rig.script.summaries.lock().is_empty());
    assert!(rig.script.business.lock().is_empty());
    assert_eq!(o.store.usage_total_checked(session).unwrap(), (0, 0, 0));
}
