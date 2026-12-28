//! 本地用户设备管理；默认只读，不注册为模型工具。
use clap::Subcommand;
use exm_core::{command::CommandEntry, Core};

#[cfg(all(test, unix))]
mod tests;

#[derive(Subcommand)]
pub(crate) enum DeviceAction {
    /// 只读缓存目录；不扫描、连接或启动模型
    List,
    /// 显式管理JSON（op/confirmed）；管理身份不替代Agent grant
    Manage { json: String },
    /// 只播放原会话登记asset，JSON含deviceId/agentId/asset
    Play { json: String },
    /// 采集一次；须先manage创建此设备/Agent/原会话的一次性确认
    Capture { json: String },
    /// 离线只读未知预留和配置摘要，不检查外部设备
    RecoveryReport,
    /// 人工逐项核实外部停止后的完整CAS JSON；当前进程仍保持关闭
    VerifyRecovery { json: String },
}
pub(crate) async fn run(core: &Core, session: &str, action: DeviceAction) -> anyhow::Result<()> {
    let context = core.local_device_context(session, CommandEntry::Cli)?;
    match &action {
        DeviceAction::RecoveryReport => {
            println!("{}", core.device_recovery_report(&context)?);
            return Ok(());
        }
        DeviceAction::VerifyRecovery { json } => {
            anyhow::ensure!(json.len() <= 64 * 1024, "核验输入超限");
            println!(
                "{}",
                core.verify_device_recovery(&context, serde_json::from_str(json)?)?
            );
            return Ok(());
        }
        _ => {}
    }
    let input = match action {
        DeviceAction::List => "list".into(),
        DeviceAction::Manage { json } => format!("manage {json}"),
        DeviceAction::Play { json } => format!("play {json}"),
        DeviceAction::Capture { json } => format!("capture {json}"),
        DeviceAction::RecoveryReport | DeviceAction::VerifyRecovery { .. } => {
            unreachable!("recovery handled above")
        }
    };
    println!(
        "{}",
        crate::command_future(|| core.device_command(&context, &input)).await?
    );
    Ok(())
}
