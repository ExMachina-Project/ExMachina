use clap::Subcommand;
use exm_core::{
    command::{CommandActor, CommandActorKind, CommandEntry},
    command_service::CommandTransportContext,
};
use exm_core::{
    peer::{PeerControlRequest, PeerStartOptions},
    types::ToolScope,
    Core,
};
use std::path::Path;

/// peer显式启动与普通CLI输入使用同一一次性原文接纳，不把成员输出当成用户输入。
async fn with_peer_input<F: std::future::Future>(
    core: &Core,
    context: &CommandTransportContext,
    text: &str,
    future: F,
) -> anyhow::Result<F::Output> {
    if !core.config().experiments.instruction_memory {
        return Ok(future.await);
    }
    exm_core::instruction_memory::with_input_authority(&core.store, context, text, future).await
}

#[derive(Subcommand)]
pub(crate) enum PeerAction {
    List,
    Show {
        run_id: String,
    },
    /// JSON包含expectedRevision和command；提交未知不自动重放
    Control {
        run_id: String,
        json: String,
    },
    Recover {
        run_id: String,
        #[arg(long)]
        revision: u64,
    },
    /// 沿用原会话/项目；重复--instances值可显式创建同档案多实例
    Start {
        task: String,
        #[arg(long, value_delimiter = ',')]
        instances: Vec<String>,
        #[arg(long)]
        reporter_index: Option<usize>,
    },
}
pub(crate) async fn run(
    core: &Core,
    workspace: &Path,
    session: &str,
    action: PeerAction,
) -> anyhow::Result<()> {
    let workspace = workspace.canonicalize()?.to_string_lossy().into_owned();
    let context = CommandTransportContext {
        entry: CommandEntry::Cli,
        actor: CommandActor {
            id: "local-console".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into(), "admin".into()],
        },
        authenticated: true,
        session: Some(session.into()),
        project: Some(workspace.clone()),
        flow: None,
        capabilities: Vec::new(),
    };
    let output = match action {
        PeerAction::List => core.peer_command(&context, "list").await?,
        PeerAction::Show { run_id } => {
            core.peer_command(&context, &format!("show {run_id}"))
                .await?
        }
        PeerAction::Control { run_id, json } => {
            anyhow::ensure!(json.len() <= 16_384, "peer控制载荷超过16KiB");
            let request: PeerControlRequest = serde_json::from_str(&json)?;
            core.peer_command(
                &context,
                &format!("control {run_id} {}", serde_json::to_string(&request)?),
            )
            .await?
        }
        PeerAction::Recover { run_id, revision } => {
            core.peer_command(&context, &format!("recover {run_id} {revision}"))
                .await?
        }
        PeerAction::Start {
            task,
            instances,
            reporter_index,
        } => {
            core.peer_runs(&workspace, session)?; // 原根/项目预检，不把cwd当已有会话归属
            with_peer_input(
                core,
                &context,
                &task,
                core.chat_peer_scoped(
                    session,
                    &task,
                    ToolScope::Computer,
                    PeerStartOptions {
                        instances,
                        reporter_index,
                    },
                ),
            )
            .await??;
            serde_json::to_string_pretty(&core.peer_runs(&workspace, session)?)?
        }
    };
    println!("{output}");
    Ok(())
}

#[cfg(test)]
mod input_tests {
    use super::*;
    use exm_core::types::{MessageRole, SpeechTag, Statement};
    use std::{path::PathBuf, sync::Arc};

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn fixture(enabled: bool) -> (Arc<Core>, CommandTransportContext, Temp) {
        let root = PathBuf::from("/tmp/opencode")
            .join(format!("cli-peer-input-{}", exm_core::types::new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let mut config = exm_core::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.memory_enabled = false;
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        config.llm_profiles.clear();
        config.active_profile.clear();
        config.llm.api_key.clear();
        config.llm.api_keys.clear();
        config.llm.base_url.clear();
        config.experiments.instruction_memory = enabled;
        config.data_dir = root.join("data");
        config.agents_dir = root.join("registry");
        config.workspace_root = root.join("project");
        config.memory_md_path = root.join("project/MEMORY.md");
        let core = Arc::new(Core::with_config(config).unwrap());
        let project = root
            .join("project")
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let session = core
            .store
            .create_session_in("peer CLI input fixture", "fixture", Some(project.clone()))
            .unwrap();
        let context = core
            .local_instruction_context(&session.id, CommandEntry::Cli)
            .unwrap();
        (core, context, Temp(root))
    }

    #[tokio::test]
    async fn peer启动原输入只登记一次_后续继续仍保留首次待提取禁止事项() {
        let (core, context, _temp) = fixture(true);
        let session = context.session.as_deref().unwrap();
        for text in ["禁止发布；只修改隔离项目。", "继续"] {
            with_peer_input(&core, &context, text, async {
                core.store.add_message(
                    session,
                    MessageRole::User,
                    None,
                    vec![Statement::new(SpeechTag::要求, text)],
                )
            })
            .await
            .unwrap()
            .unwrap();
        }
        let listed: serde_json::Value =
            serde_json::from_str(&core.instruction_command(&context, "list").await.unwrap())
                .unwrap();
        let value = &listed["data"];
        assert_eq!(value["pendingInputs"].as_array().unwrap().len(), 2);
        assert!(value["pendingInputs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|input| input["text"] == "禁止发布；只修改隔离项目。"));
        assert_eq!(core.store.list_messages(session, 0).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn peer启动无实验不登记派生指令账本_沿用原普通消息() {
        let (core, context, _temp) = fixture(false);
        let session = context.session.as_deref().unwrap();
        let text = "禁止发布。";
        with_peer_input(&core, &context, text, async {
            core.store.add_message(
                session,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, text)],
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(core.store.list_messages(session, 0).unwrap().len(), 1);
        assert!(!PathBuf::from(core.store.root())
            .join("instruction_admissions")
            .exists());
    }

    #[tokio::test]
    async fn peer启动正文变化或跨主体不能降级成可信接纳() {
        let (core, context, _temp) = fixture(true);
        let session = context.session.as_deref().unwrap();
        let result = with_peer_input(&core, &context, "原禁止事项", async {
            core.store.add_message(
                session,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, "篡改后的内容")],
            )
        })
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(core.store.list_messages(session, 0).unwrap().is_empty());
        let mut forged = context.clone();
        forged.actor.kind = CommandActorKind::Agent;
        let reached = std::sync::atomic::AtomicBool::new(false);
        assert!(with_peer_input(&core, &forged, "原禁止事项", async {
            reached.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .await
        .is_err());
        assert!(!reached.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn 实际peer启动保留roster与汇报者选择_运行预检拒绝仍保留已接纳的原文() {
        let (core, _, _temp) = fixture(true);
        let members = ["fixture-peer-a", "fixture-peer-b"].into_iter().map(|identifier| {
            serde_json::from_value(serde_json::json!({"identifier":identifier,"name":identifier,"domain":"review","tier":"unit",
                "description":"isolated CLI admission fixture","tools":["read"]})).unwrap()
        }).collect();
        let group = core
            .registry
            .create_peer_group(
                Some("cli-peer-input".into()),
                "CLI peer input",
                "isolated fixture",
                members,
                &Default::default(),
            )
            .unwrap();
        let project = core
            .config()
            .workspace_root
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let original = core
            .create_session_for_target_in("CLI peer start", &group.id, Some(project))
            .unwrap();
        let context = core
            .local_instruction_context(&original.id, CommandEntry::Cli)
            .unwrap();
        let text = "禁止发布；先保留本次原指令。";
        let result = with_peer_input(
            &core,
            &context,
            text,
            core.chat_peer_scoped(
                &original.id,
                text,
                ToolScope::Computer,
                PeerStartOptions {
                    instances: vec!["not-in-original-roster".into(); 2],
                    reporter_index: Some(1),
                },
            ),
        )
        .await
        .unwrap();
        assert!(
            result.is_err(),
            "错误roster必须保留拒绝，不能因输入Permit改选组或退回默认成员"
        );
        let listed: serde_json::Value =
            serde_json::from_str(&core.instruction_command(&context, "list").await.unwrap())
                .unwrap();
        assert_eq!(listed["data"]["pendingInputs"].as_array().unwrap().len(), 1);
        assert_eq!(listed["data"]["pendingInputs"][0]["text"], text);
        assert!(core
            .peer_runs(context.project.as_deref().unwrap(), &original.id)
            .unwrap()
            .is_empty());
    }
}
