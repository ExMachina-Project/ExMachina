use super::{inbound_download_tests::rig_with_instruction_memory, *};
use crate::platform::channel::gate::{admit_inbound, GateDecision, InboundCtx};
use exm_core::{
    command::{CommandActor, CommandActorKind, CommandEntry},
    command_service::CommandTransportContext,
    types::{MessageRole, SpeechTag, Statement},
};
use serde_json::Value;

fn input<'a>(text: &'a str, actor: &'a str, is_group: bool) -> InboundCtx<'a> {
    InboundCtx {
        text,
        external_id: actor,
        display_name: "Isolated projection test",
        is_group,
        mentioned: true,
        chat_key: "original-chat",
        flow_name: None,
        media: &[],
    }
}
fn receipt(decision: GateDecision) -> Value {
    match decision {
        GateDecision::Deny(output) => serde_json::from_str(&output).unwrap(),
        _ => panic!("projection commands must return without starting a model turn"),
    }
}
async fn local_view(core: &exm_core::Core, context: &CommandTransportContext) -> Value {
    let result = core
        .dispatch_context_pruning(context, "context.prune.list", json!({}))
        .await;
    assert!(result.ok, "{result:?}");
    result.data
}

#[tokio::test]
#[cfg_attr(
    not(unix),
    ignore = "requires Unix durable command audit and projection CAS"
)]
async fn real_chat_projection_controls_share_cli_tui_revision_and_stop_after_revocation_or_rebinding(
) {
    for is_group in [false, true] {
        let (core, mut channel, destination, _dirs) = rig_with_instruction_memory(false);
        let mut config = (*core.config()).clone();
        config.experiments.context_pruning = true;
        core.apply_config(config).unwrap();
        channel.admins = vec!["fixture-admin".into()];
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        let admitted_channel = channel.clone();
        let session = destination.original_session().unwrap();
        core.store
            .add_message(
                &session.id,
                MessageRole::User,
                None,
                vec![Statement::new(
                    SpeechTag::要求,
                    "Never publish. PRIVATE_PRUNE_GATE",
                )],
            )
            .unwrap();
        let original =
            serde_json::to_value(core.store.list_messages(&session.id, 0).unwrap()).unwrap();
        let cli = CommandTransportContext {
            entry: CommandEntry::Cli,
            actor: CommandActor {
                id: "local-console".into(),
                kind: CommandActorKind::User,
                roles: vec!["owner".into(), "admin".into()],
            },
            authenticated: true,
            session: Some(session.id.clone()),
            project: session.workspace.clone(),
            flow: None,
            capabilities: vec![],
        };
        let tui = CommandTransportContext {
            entry: CommandEntry::Tui,
            ..cli.clone()
        };
        let before = local_view(&core, &cli).await;
        assert_eq!(before["revision"], 0);
        let fragment = before["fragments"][0]["source"]["fragmentId"]
            .as_str()
            .unwrap();
        let command = format!(
            "/context prune control {}",
            json!({"expectedRevision":0,
            "command":{"action":"pin","fragmentId":fragment}})
        );
        let frozen = freeze_inbound_input(&core, &channel, "original-chat", &command).unwrap();
        let pinned = receipt(
            admit_inbound(
                &core,
                &channel,
                &input(&command, "fixture-admin", is_group),
                Some(&frozen),
            )
            .await,
        );
        assert_eq!(pinned["ok"], true);
        assert_eq!(pinned["data"]["revision"], 1);
        assert_eq!(pinned["data"]["fragments"][0]["state"]["pinned"], true);
        for local in [&cli, &tui] {
            assert_eq!(local_view(&core, local).await, pinned["data"]);
        }
        let list = receipt(
            admit_inbound(
                &core,
                &channel,
                &input("/context prune list", "fixture-admin", is_group),
                Some(&frozen),
            )
            .await,
        );
        assert_eq!(list["data"], pinned["data"]);
        let restored = core
            .dispatch_context_pruning(
                &tui,
                "context.prune.control",
                json!({
                    "expectedRevision":1,"command":{"action":"restore","fragmentId":fragment}
                }),
            )
            .await;
        assert!(restored.ok, "{restored:?}");
        assert_eq!(restored.data["revision"], 2);
        let undo = format!(
            "/context prune control {}",
            json!({"expectedRevision":2,
            "command":{"action":"undo","batchId":restored.data["history"][1]["id"]}})
        );
        let refused = admit_inbound(
            &core,
            &channel,
            &input(&undo, "fixture-admin", is_group),
            Some(&frozen),
        )
        .await;
        assert!(
            matches!(refused, GateDecision::Deny(output) if output.contains("只能撤销治理批次"))
        );
        assert_eq!(local_view(&core, &cli).await, restored.data);
        let unpin = format!(
            "/context prune control {}",
            json!({"expectedRevision":2,
            "command":{"action":"unpin","fragmentId":fragment}})
        );
        let after = receipt(
            admit_inbound(
                &core,
                &channel,
                &input(&unpin, "fixture-admin", is_group),
                Some(&frozen),
            )
            .await,
        );
        assert_eq!(after["data"]["revision"], 3);
        assert_eq!(after["data"]["fragments"][0]["state"]["pinned"], false);
        assert_eq!(after["data"]["fragments"][0]["state"]["restored"], false);
        let unpin = format!(
            "/context prune control {}",
            json!({"expectedRevision":3,
            "command":{"action":"unpin","fragmentId":fragment}})
        );
        for (text, actor) in [
            (command.as_str(), "fixture-admin"),
            (unpin.as_str(), "fixture-member"),
        ] {
            let denied = admit_inbound(
                &core,
                &channel,
                &input(text, actor, is_group),
                Some(&frozen),
            )
            .await;
            match denied {
                GateDecision::Deny(output) => {
                    assert!(!output.contains("PRIVATE_PRUNE_GATE"));
                    if actor == "fixture-admin" {
                        assert!(output.contains("conflict"), "{output}");
                    }
                }
                GateDecision::Ignore if actor == "fixture-member" => {},
                _ => panic!("stale control must return a refusal and unauthorized control must not deliver data"),
            }
            assert_eq!(local_view(&core, &cli).await, after["data"]);
        }
        channel.admins.clear();
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        assert!(matches!(
            admit_inbound(
                &core,
                &admitted_channel,
                &input(&unpin, "fixture-admin", is_group),
                Some(&frozen)
            )
            .await,
            GateDecision::Ignore
        ));
        channel.admins = vec!["fixture-admin".into()];
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        let replacement = core.create_session("independent replacement").unwrap();
        core.bind_flow_session(&channel.id, "original-chat", &replacement.id)
            .unwrap();
        assert!(matches!(
            admit_inbound(
                &core,
                &admitted_channel,
                &input(&unpin, "fixture-admin", is_group),
                Some(&frozen)
            )
            .await,
            GateDecision::Ignore
        ));
        assert_eq!(local_view(&core, &tui).await, after["data"]);
        assert_eq!(
            serde_json::to_value(core.store.list_messages(&session.id, 0).unwrap()).unwrap(),
            original
        );
        assert!(core
            .store
            .list_messages(&replacement.id, 0)
            .unwrap()
            .is_empty());
        for id in [&session.id, &replacement.id] {
            assert_eq!(core.store.usage_total(id), (0, 0, 0));
            assert!(core.store.usage_recent(id, 0).is_empty());
            assert!(!std::path::PathBuf::from(core.store.root())
                .join("usage")
                .join(format!("{}.jsonl", id))
                .exists());
        }
        assert_eq!(after["data"]["attempts"], json!([]));
    }
}
