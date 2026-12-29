use clap::Subcommand;
use exm_core::{
    command::{CommandActor, CommandActorKind, CommandEntry},
    command_service::CommandTransportContext,
    context_pruning::ControlRequest,
    Core,
};

#[derive(Subcommand)]
pub(crate) enum PruneAction {
    /// 查询清单/保护/治理理由，不调用模型
    List,
    /// 展开原片段原文
    Show { fragment_id: String },
    /// CAS操作JSON；包含expectedRevision和command，不自动重试
    Control { json: String },
}
pub(crate) async fn run(core: &Core, session: &str, action: PruneAction) -> anyhow::Result<()> {
    let input = match action {
        PruneAction::List => "list".into(),
        PruneAction::Show { fragment_id } => format!("show {fragment_id}"),
        PruneAction::Control { json } => {
            anyhow::ensure!(json.len() <= 16 * 1024, "片段命令超限");
            format!(
                "control {}",
                serde_json::to_string(&serde_json::from_str::<ControlRequest>(&json)?)?
            )
        }
    };
    let project = core
        .store
        .get_session(session)?
        .and_then(|session| session.workspace)
        .ok_or_else(|| anyhow::anyhow!("原会话缺少冻结项目，不从cwd或侧栏补归属"))?;
    let context = CommandTransportContext {
        entry: CommandEntry::Cli,
        actor: CommandActor {
            id: "local-console".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into(), "admin".into()],
        },
        authenticated: true,
        session: Some(session.into()),
        project: Some(project),
        flow: None,
        capabilities: Vec::new(),
    };
    println!("{}", core.context_pruning_command(&context, &input).await?);
    Ok(())
}

#[cfg(test)]
#[path = "context_pruning_cmd_tests.rs"]
mod tests;
