use super::{inbound_download_tests::rig_with_instruction_memory, *};
use crate::platform::channel::gate::{admit_inbound, GateDecision, InboundCtx};
use exm_core::command::CommandEntry;

fn context<'a>(text: &'a str, external_id: &'a str, is_group: bool) -> InboundCtx<'a> {
    InboundCtx {
        text,
        external_id,
        display_name: "Isolated instruction fixture",
        is_group,
        mentioned: true,
        chat_key: "original-chat",
        flow_name: None,
        media: &[],
    }
}

fn command_receipt(decision: GateDecision) -> serde_json::Value {
    match decision {
        GateDecision::Deny(output) => serde_json::from_str(&output).unwrap(),
        _ => panic!("instruction commands must return directly without starting a model turn"),
    }
}

#[tokio::test]
#[cfg_attr(not(unix), ignore = "requires Unix durable instruction storage")]
async fn real_chat_gate_shares_cli_tui_revision_and_rejects_members_revocation_and_rebinding() {
    for is_group in [false, true] {
        let (core, mut channel, destination, _dirs) = rig_with_instruction_memory(true);
        channel.admins = vec!["fixture-admin".into()];
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        let admitted_channel = channel.clone();
        let original = destination.original_session().unwrap();
        let cli = core
            .local_instruction_context(&original.id, CommandEntry::Cli)
            .unwrap();
        let tui = core
            .local_instruction_context(&original.id, CommandEntry::Tui)
            .unwrap();
        let before: serde_json::Value =
            serde_json::from_str(&core.instruction_command(&cli, "history").await.unwrap())
                .unwrap();
        assert_eq!(before["ok"], true);
        let revision = before["data"]["revision"].as_u64().unwrap();
        let command = format!(
            "/instructions control {}",
            json!({"expectedRevision":revision,"command":{"action":"begin_task","taskRef":"gate-task"}})
        );
        let input = freeze_inbound_input(&core, &channel, "original-chat", &command).unwrap();
        let result = command_receipt(
            admit_inbound(
                &core,
                &channel,
                &context(&command, "fixture-admin", is_group),
                Some(&input),
            )
            .await,
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["data"]["revision"], revision + 1);
        assert_eq!(result["data"]["taskRef"], "gate-task");
        assert_eq!(result["data"]["sessionId"], original.id);
        assert_eq!(result["data"]["workspace"], cli.project.as_deref().unwrap());
        for local in [&cli, &tui] {
            let read: serde_json::Value =
                serde_json::from_str(&core.instruction_command(local, "history").await.unwrap())
                    .unwrap();
            assert_eq!(read["data"], result["data"]);
        }
        let history = "/instructions history";
        let read = command_receipt(
            admit_inbound(
                &core,
                &channel,
                &context(history, "fixture-admin", is_group),
                Some(&input),
            )
            .await,
        );
        assert_eq!(read["data"], result["data"]);
        let member_command = format!(
            "/instructions control {}",
            json!({"expectedRevision":revision + 1,"command":{"action":"begin_task","taskRef":"member-task"}})
        );
        for (text, actor) in [
            (member_command.as_str(), "fixture-member"),
            (command.as_str(), "fixture-admin"),
        ] {
            let denied = admit_inbound(
                &core,
                &channel,
                &context(text, actor, is_group),
                Some(&input),
            )
            .await;
            assert!(!matches!(denied, GateDecision::Allow(_, _)));
            let unchanged: serde_json::Value =
                serde_json::from_str(&core.instruction_command(&cli, "history").await.unwrap())
                    .unwrap();
            assert_eq!(unchanged["data"], result["data"]);
        }
        channel.admins.clear();
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        assert!(matches!(
            admit_inbound(
                &core,
                &admitted_channel,
                &context(&member_command, "fixture-admin", is_group),
                Some(&input),
            )
            .await,
            GateDecision::Ignore
        ));
        channel.admins = vec!["fixture-admin".into()];
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        let replacement = core.create_session("isolated replacement").unwrap();
        core.bind_flow_session(&channel.id, "original-chat", &replacement.id)
            .unwrap();
        assert!(matches!(
            admit_inbound(
                &core,
                &admitted_channel,
                &context(&member_command, "fixture-admin", is_group),
                Some(&input),
            )
            .await,
            GateDecision::Ignore
        ));
        let after: serde_json::Value =
            serde_json::from_str(&core.instruction_command(&cli, "history").await.unwrap())
                .unwrap();
        assert_eq!(after["data"], result["data"]);
        for session in [&original.id, &replacement.id] {
            assert!(core.store.list_messages(session, 0).unwrap().is_empty());
            assert!(core.store.usage_recent(session, 0).is_empty());
        }
    }
}
