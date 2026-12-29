//! 仅编写：当前控制权回调和交付失败不能反转真实决定。无模型/平台调用。
use super::*;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

struct Rig {
    root: PathBuf,
    core: crate::Core,
    session: crate::types::Session,
    context: CommandTransportContext,
}
impl Rig {
    fn new() -> Self {
        let root = PathBuf::from("/tmp/opencode")
            .join(format!("media-management-owner-{}", crate::types::new_id()));
        std::fs::create_dir_all(root.join("project/.exmachina/outbox")).unwrap();
        let mut cfg = crate::config::ExmConfig::load(&root);
        cfg.use_mock = true;
        cfg.data_dir = root.join("data");
        cfg.agents_dir = root.join("registry");
        cfg.workspace_root = root.join("project");
        cfg.memory_md_path = root.join("project/MEMORY.md");
        cfg.memory_enabled = false;
        cfg.experiments = Default::default();
        cfg.mcp_servers.clear();
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        cfg.llm_profiles.clear();
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        let core = crate::Core::with_config(cfg).unwrap();
        let session = core
            .create_session_for_target_in(
                "isolated media control fixture",
                &core.active_group(),
                Some(
                    root.join("project")
                        .canonicalize()
                        .unwrap()
                        .display()
                        .to_string(),
                ),
            )
            .unwrap();
        let mut context = core
            .local_media_context(&session.id, CommandEntry::Cli)
            .unwrap();
        core.bind_flow_session("fixture-channel", "fixture-chat", &session.id)
            .unwrap();
        context.entry = CommandEntry::Chat;
        context.actor.roles = vec!["admin".into()];
        context.flow = Some("fixture-channel:fixture-chat".into());
        std::fs::write(
            root.join("project/.exmachina/outbox/result.txt"),
            b"private fixture caption and artifact",
        )
        .unwrap();
        core.media_delivery.begin_task(&session.id, "original-task");
        {
            let _round = crate::round_trace::RoundGuard::begin(&session.id);
            core.store
                .outbox_push(
                    &session.id,
                    "file",
                    ".exmachina/outbox/result.txt",
                    "fixture",
                )
                .unwrap();
        }
        Self {
            root,
            core,
            session,
            context,
        }
    }
    fn proposal(&self) -> MediaDeliveryRecord {
        let artifact = inspect(
            &self.session,
            Some("original-task".into()),
            ".exmachina/outbox/result.txt",
            "file",
        )
        .unwrap()
        .0;
        self.core
            .media_delivery
            .propose(
                &self.session,
                artifact,
                MediaDeliveryInput {
                    request_id: "original-request".into(),
                    task_id: "original-task".into(),
                    path: ".exmachina/outbox/result.txt".into(),
                    connector_id: "missing-connector".into(),
                    account_ref: "account".into(),
                    target_ref: "target".into(),
                    action: MediaAction::Publish,
                    caption: "PRIVATE-CAPTION-MUST-NOT-LEAK".into(),
                },
            )
            .unwrap()
    }
    fn records(&self) -> Value {
        serde_json::to_value(self.core.store.media_delivery_state().unwrap()).unwrap()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn 通道角色不能替代当前权限回调_无guard读取与裁决均拒绝() {
    let rig = Rig::new();
    let pending = rig.proposal();
    assert!(rig.core.media_inventory(&rig.context).is_err());
    assert!(rig
        .core
        .media_preview(&rig.context, &pending.artifact.path)
        .is_err());
    let command = MediaManagement::Decide {
        id: pending.id.clone(),
        revision: pending.revision,
        fingerprint: pending.fingerprint.clone(),
        decision: MediaDecision::Approve,
    };
    let error = rig
        .core
        .manage_media(&rig.context, command)
        .await
        .unwrap_err();
    assert_eq!(error.code, "forbidden");
    assert_eq!(
        rig.records()["records"][&pending.id]["revision"],
        pending.revision
    );
}

#[tokio::test]
async fn 意图审计后撤权在写前拒绝_旧角色与相同流不续签() {
    let rig = Rig::new();
    let pending = rig.proposal();
    let calls = AtomicUsize::new(0);
    let error = rig
        .core
        .manage_media_guarded_entered(
            &rig.context,
            MediaManagement::Decide {
                id: pending.id.clone(),
                revision: pending.revision,
                fingerprint: pending.fingerprint.clone(),
                decision: MediaDecision::Approve,
            },
            tokio::time::Instant::now(),
            &|| {
                anyhow::ensure!(
                    calls.fetch_add(1, Ordering::SeqCst) < 2,
                    "已撤销管理员，仍为普通已配对成员"
                );
                Ok(())
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "forbidden");
    assert!(!error.commit_unconfirmed);
    assert!(!error.delivery_unconfirmed);
    assert_eq!(
        rig.records()["records"][&pending.id]["revision"],
        pending.revision
    );
    assert!(rig.records()["records"][&pending.id]["decision"].is_null());
    let text = serde_json::to_string(&error).unwrap();
    assert!(!text.contains(&pending.caption));
    assert!(!error.replay_allowed);
}

#[tokio::test]
async fn 确认已提交后失权只拒绝交付_不反转原决定且不授权再次批准() {
    for decision in [
        MediaDecision::Approve,
        MediaDecision::Reject,
        MediaDecision::WaiveForThisTask,
    ] {
        let rig = Rig::new();
        let pending = rig.proposal();
        let check = || {
            let records = rig.records();
            anyhow::ensure!(
                records["records"][&pending.id]["decision"].is_null(),
                "完成审计期间管理员失权"
            );
            Ok(())
        };
        let error = rig
            .core
            .manage_media_guarded_entered(
                &rig.context,
                MediaManagement::Decide {
                    id: pending.id.clone(),
                    revision: pending.revision,
                    fingerprint: pending.fingerprint.clone(),
                    decision,
                },
                tokio::time::Instant::now(),
                &check,
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, "media_delivery_unconfirmed");
        assert!(error.delivery_unconfirmed && error.action_may_have_completed);
        assert!(!error.commit_unconfirmed && !error.retry_automatically && !error.replay_allowed);
        let stored = rig.records();
        assert_eq!(
            stored["records"][&pending.id]["revision"],
            pending.revision + 1
        );
        assert_eq!(
            stored["records"][&pending.id]["decision"]["decision"],
            serde_json::to_value(decision).unwrap()
        );
        assert!(!serde_json::to_string(&error)
            .unwrap()
            .contains(&pending.caption));
        let events = rig.core.store.list_events(&rig.session.id).unwrap();
        let failure = events
            .iter()
            .find(|row| row["payload"]["type"] == "media.delivery.response_unconfirmed")
            .unwrap();
        assert!(!failure.to_string().contains(&pending.caption));
        assert!(!failure.to_string().contains("private fixture"));
        assert_eq!(rig.core.store.usage_total(&rig.session.id), (0, 0, 0));
    }
}

#[tokio::test]
async fn 只读清单最后失权不交付旧正文_不伪造副作用或返回空成功() {
    let rig = Rig::new();
    let _ = rig.proposal();
    let calls = Arc::new(AtomicUsize::new(0));
    let error = rig
        .core
        .manage_media_guarded_entered(
            &rig.context,
            MediaManagement::List,
            tokio::time::Instant::now(),
            &|| {
                anyhow::ensure!(calls.fetch_add(1, Ordering::SeqCst) < 2, "失权");
                Ok(())
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "media_delivery_unconfirmed");
    assert!(error.delivery_unconfirmed);
    assert!(!error.action_may_have_completed && !error.commit_unconfirmed && !error.replay_allowed);
}
