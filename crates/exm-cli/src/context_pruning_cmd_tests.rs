use super::*;
use crate::panel::{Panel, PanelState};
use exm_core::{
    config::ExmConfig,
    types::{new_id, MessageRole, SpeechTag, Statement},
};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};

struct Fixture {
    root: PathBuf,
    core: Arc<Core>,
    session: String,
    project: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("exm-prune-native-{}", new_id()));
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let mut config = ExmConfig::load_readonly(&root);
        config.data_dir = root.join("data");
        config.agents_dir = root.join("registry");
        config.workspace_root = project.clone();
        config.memory_enabled = false;
        config.use_mock = true;
        config.llm_profiles.clear();
        config.llm.api_key.clear();
        config.llm.api_keys.clear();
        config.llm.base_url.clear();
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        config.experiments = Default::default();
        config.experiments.context_pruning = true;
        let core = Arc::new(Core::with_config(config).unwrap());
        core.registry.upsert_single(serde_json::from_value(json!({
            "identifier":"fixture","name":"fixture","description":"isolated native command test",
            "domain":"test","tier":"unit"
        })).unwrap(), None).unwrap();
        let session = core
            .create_session_for_target_in(
                "native projection test",
                "single:fixture",
                Some(project.to_string_lossy().into_owned()),
            )
            .unwrap();
        core.store
            .add_message(
                &session.id,
                MessageRole::User,
                None,
                vec![Statement::new(
                    SpeechTag::要求,
                    "Never publish. Preserve the original source.",
                )],
            )
            .unwrap();
        Self {
            root,
            core,
            session: session.id,
            project,
        }
    }
    async fn view(&self, entry: CommandEntry) -> Value {
        let context = CommandTransportContext {
            entry,
            actor: CommandActor {
                id: "local-console".into(),
                kind: CommandActorKind::User,
                roles: vec!["owner".into(), "admin".into()],
            },
            authenticated: true,
            session: Some(self.session.clone()),
            project: Some(self.project.to_string_lossy().into_owned()),
            flow: None,
            capabilities: vec![],
        };
        let result = self
            .core
            .dispatch_context_pruning(&context, "context.prune.list", json!({}))
            .await;
        assert!(result.ok, "{result:?}");
        result.data
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
#[cfg_attr(
    not(unix),
    ignore = "requires Unix durable command audit and projection CAS"
)]
async fn cli_and_panel_dispatch_share_manual_protection_and_reject_stale_revisions_without_model_calls(
) {
    let f = Fixture::new();
    let original =
        serde_json::to_value(f.core.store.list_messages(&f.session, 0).unwrap()).unwrap();
    let before = f.view(CommandEntry::Cli).await;
    let fragment = before["fragments"][0]["source"]["fragmentId"]
        .as_str()
        .unwrap();
    assert_eq!(before["revision"], 0);
    run(&f.core, &f.session, PruneAction::List).await.unwrap();
    run(
        &f.core,
        &f.session,
        PruneAction::Show {
            fragment_id: fragment.into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(f.view(CommandEntry::Tui).await, before);
    run(
        &f.core,
        &f.session,
        PruneAction::Control {
            json: json!({"expectedRevision":0,
        "command":{"action":"pin","fragmentId":fragment}})
            .to_string(),
        },
    )
    .await
    .unwrap();
    let pinned = f.view(CommandEntry::Tui).await;
    assert_eq!(pinned["revision"], 1);
    assert_eq!(pinned["fragments"][0]["state"]["pinned"], true);
    let mut panel = Panel::new(f.project.clone(), f.root.join("prefs"), true);
    let mut state = PanelState {
        session_id: f.session.clone(),
        session_title: "native test".into(),
        turns: 0,
    };
    panel
        .dispatch(&f.core, &mut state, "/context prune list")
        .await
        .unwrap();
    panel
        .dispatch(
            &f.core,
            &mut state,
            &format!(
                "/context prune control {}",
                json!({
                    "expectedRevision":1,"command":{"action":"restore","fragmentId":fragment}
                })
            ),
        )
        .await
        .unwrap();
    let restored = f.view(CommandEntry::Cli).await;
    assert_eq!(restored["revision"], 2);
    assert_eq!(restored["fragments"][0]["state"]["restored"], true);
    let stale = run(
        &f.core,
        &f.session,
        PruneAction::Control {
            json: json!({"expectedRevision":0,
        "command":{"action":"unpin","fragmentId":fragment}})
            .to_string(),
        },
    )
    .await
    .unwrap_err();
    assert!(stale.to_string().contains("conflict"), "{stale}");
    assert_eq!(f.view(CommandEntry::Tui).await, restored);
    let batch = restored["history"][1]["id"].as_str().unwrap();
    let error = run(
        &f.core,
        &f.session,
        PruneAction::Control {
            json: json!({"expectedRevision":2,"command":{"action":"undo","batchId":batch}})
                .to_string(),
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("只能撤销治理批次"), "{error}");
    assert_eq!(
        f.view(CommandEntry::Tui).await,
        restored,
        "undo cannot remove manual protection"
    );
    panel
        .dispatch(
            &f.core,
            &mut state,
            &format!(
                "/context prune control {}",
                json!({
                    "expectedRevision":2,"command":{"action":"unpin","fragmentId":fragment}
                })
            ),
        )
        .await
        .unwrap();
    let after = f.view(CommandEntry::Cli).await;
    assert_eq!(after["revision"], 3);
    assert_eq!(after["fragments"][0]["state"]["pinned"], false);
    panel
        .dispatch(&f.core, &mut state, "/context")
        .await
        .unwrap();
    assert_eq!(
        f.view(CommandEntry::Tui).await,
        after,
        "the original context source command cannot govern fragments"
    );
    let persisted: Value = exm_core::fsdb::FsDb::open(f.core.store.root())
        .unwrap()
        .get("context_projections", &f.session)
        .unwrap()
        .unwrap();
    assert_eq!(persisted["revision"], 3);
    assert_eq!(
        serde_json::to_value(f.core.store.list_messages(&f.session, 0).unwrap()).unwrap(),
        original
    );
    assert_eq!(f.core.store.usage_total(&f.session), (0, 0, 0));
    assert!(f.core.store.usage_recent(&f.session, 0).is_empty());
    assert!(!std::path::PathBuf::from(f.core.store.root())
        .join("usage")
        .join(format!("{}.jsonl", &f.session))
        .exists());
    assert_eq!(after["attempts"], json!([]));
    assert_eq!(state.session_id, f.session);
}
