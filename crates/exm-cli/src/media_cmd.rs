//! 本地显式媒体管理；读取原字节不等于观察、播放或发布。
use clap::Subcommand;
use exm_core::{command::CommandEntry, media_delivery::MediaManagement, Core};

#[derive(Subcommand)]
pub(crate) enum MediaAction {
    /// 原会话登记、确认和待核验请求；元数据清单不重读大文件
    List,
    /// 有界回读并核对真实字节，输出摘要，不自动播放或打开程序
    Preview { path: String },
    /// 将核对后的原字节复制到明确输出文件；拒绝覆盖现有文件
    Download {
        path: String,
        output: std::path::PathBuf,
    },
    /// 严格的op JSON：propose/decide/dispatch/verify；未装配owner不外发
    Manage { json: String },
}

pub(crate) async fn run(core: &Core, session: &str, action: MediaAction) -> anyhow::Result<()> {
    let entered = tokio::time::Instant::now();
    let context = core.local_media_context(session, CommandEntry::Cli)?;
    let command = match action {
        MediaAction::List => MediaManagement::List,
        MediaAction::Preview { path } => MediaManagement::Preview { path },
        MediaAction::Manage { json } => {
            anyhow::ensure!(json.len() <= 16 * 1024, "媒体请求过长");
            serde_json::from_str(&json)?
        }
        MediaAction::Download { path, output } => {
            use std::io::Write;
            let (artifact, bytes) = core.media_preview(&context, &path)?;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            }
            let mut file = options.open(&output)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({"schemaVersion":1,
                "artifact":artifact,"output":output,"observed":false,"played":false,"published":false}))?
            );
            return Ok(());
        }
    };
    match core.manage_media_entered(&context, command, entered).await {
        Ok(value) => {
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(())
        }
        Err(error) => Err(anyhow::anyhow!(serde_json::to_string(&error)?)),
    }
}
