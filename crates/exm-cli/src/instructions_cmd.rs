use clap::Subcommand;
use exm_core::{command::CommandEntry, instruction_memory::ControlRequest, Core};

#[derive(Subcommand)]
pub(crate) enum InstructionAction {
    /// 只读查看临时指令、来源与重新启用核对状态，零模型调用
    List,
    /// 只读版本历史
    History,
    /// expectedRevision与command组成的CAS JSON；失败须先显式重读
    Control { json: String },
}
pub(crate) async fn run(
    core: &Core,
    session: &str,
    action: InstructionAction,
) -> anyhow::Result<()> {
    let context = core.local_instruction_context(session, CommandEntry::Cli)?;
    let input = match action {
        InstructionAction::List => "list".into(),
        InstructionAction::History => "history".into(),
        InstructionAction::Control { json } => {
            anyhow::ensure!(json.len() <= 16 * 1024, "临时指令命令超限");
            format!(
                "control {}",
                serde_json::to_string(&serde_json::from_str::<ControlRequest>(&json)?)?
            )
        }
    };
    println!("{}", core.instruction_command(&context, &input).await?);
    Ok(())
}
