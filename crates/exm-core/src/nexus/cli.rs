//! 原生 CLI 每次只处理一次输入。命令、提供商和模型由宿主配置，历史只走 stdin。
use super::{LinkTarget, DEFAULT_TIMEOUT_SECS};
use crate::round_trace::{self, ModelRequestFence};
use anyhow::{ensure, Context, Result};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

mod launch;
mod opencode;
mod response;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::cli_fixture;

const MAX_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PROMPT_BYTES: usize = 2 * 1024 * 1024;
// Windows 上 OpenCode 首次启动可能需要十几秒。版本检查不发送对话或密钥。
const OPENCODE_VERSION_TIMEOUT_SECS: u64 = 60;

// 仅旧派发 API 接受原有自定义命令行。新设置一旦存在，就不能静默回退到旧命令。
pub(super) fn legacy_command(link: &LinkTarget) -> bool {
    !launch::native_command(link)
        && [
            &link.cli_model,
            &link.cli_profile,
            &link.cli_effort,
            &link.cli_provider,
            &link.cli_base_url,
            &link.api_key,
        ]
        .iter()
        .all(|value| value.trim().is_empty())
}

fn valid_name(value: &str, limit: usize, extra: &str) -> bool {
    value.is_empty()
        || value.len() <= limit
            && value
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

fn validate_url(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value).map_err(|_| anyhow::anyhow!("CLI 提供商地址无效"))?;
    let host = url.host_str().context("CLI 提供商地址缺少主机名")?;
    let local = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && local),
        "CLI 提供商仅允许 HTTPS 或本机回环 HTTP"
    );
    ensure!(
        value
            .split_once("://")
            .is_some_and(|(_, rest)| !rest.starts_with('/')
                && !rest.split('/').next().unwrap_or_default().contains('@'))
            && !value.chars().any(|c| c.is_whitespace()
                || c.is_control()
                || matches!(c, '\\' | '{' | '}' | '"'))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "CLI 提供商地址不能包含凭据、查询参数或片段"
    );
    Ok(())
}

/// 仅校验静态设置。调用方在复用旧密钥后校验，不启动 CLI 或访问网络。
pub fn validate_cli_settings(link: &LinkTarget) -> Result<()> {
    let kind = link.kind.as_str();
    ensure!(
        matches!(kind, "codex" | "claude" | "opencode"),
        "仅支持原生 Codex、Claude Code 和 OpenCode CLI"
    );
    ensure!(
        launch::native_command(link),
        "请使用内置命令名或同名原生可执行文件的绝对路径，不能附加参数"
    );
    let model = link.cli_model.trim();
    let profile = link.cli_profile.trim();
    let effort = link.cli_effort.trim();
    ensure!(valid_name(model, 256, "._:/@+#-"), "CLI 模型名无效");
    ensure!(
        kind == "codex" || profile.is_empty() && effort.is_empty(),
        "只有 Codex 支持配置档案和推理强度"
    );
    ensure!(valid_name(profile, 64, "_.-"), "Codex 档案名无效");
    ensure!(
        matches!(effort, "" | "minimal" | "low" | "medium" | "high" | "xhigh"),
        "Codex 推理强度无效"
    );
    let provider = link.cli_provider.trim();
    let base = link.cli_base_url.trim();
    if provider.is_empty() {
        ensure!(
            base.is_empty() && link.api_key.is_empty(),
            "配置地址或密钥前请先选择 CLI 提供商"
        );
        return Ok(());
    }
    ensure!(
        matches!(
            (kind, provider),
            ("codex", "responses")
                | ("claude", "anthropic" | "anthropic-bearer")
                | ("opencode", "openai-compatible" | "anthropic")
        ),
        "该 CLI 不支持所选提供商协议"
    );
    ensure!(profile.is_empty(), "自定义提供商不能同时指定 Codex 档案");
    ensure!(
        !model.is_empty() && !base.is_empty() && !link.api_key.is_empty(),
        "自定义提供商必须填写模型、地址和密钥"
    );
    ensure!(
        link.api_key.len() <= 8192 && link.api_key.bytes().all(|b| b.is_ascii_graphic()),
        "CLI 提供商密钥格式无效"
    );
    validate_url(base)
}

pub(super) fn probe(link: &LinkTarget) -> Result<()> {
    validate_cli_settings(link)?;
    launch::resolve(link).map(|_| ())
}

fn opencode_v1(raw: &[u8]) -> bool {
    let Ok(value) = std::str::from_utf8(raw) else {
        return false;
    };
    let value = value.trim();
    if value.chars().any(char::is_whitespace) {
        return false;
    }
    let value = value.strip_prefix('v').unwrap_or(value);
    let mut parts = value
        .split(['-', '+'])
        .next()
        .unwrap_or_default()
        .split('.');
    parts.next() == Some("1")
        && (0..2).all(|_| {
            parts
                .next()
                .is_some_and(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
        })
        && parts.next().is_none()
}

/// 每轮启动独立进程，不复用 CLI 的会话或把用户输入拼入 argv。
pub async fn execute_cli_agent(
    link: &LinkTarget,
    prompt: &str,
    workspace: &Path,
    session: &str,
) -> Result<String> {
    let fence = ModelRequestFence::capture(session);
    fence.check()?;
    ensure!(link.enabled, "CLI 连结体已停用");
    validate_cli_settings(link)?;
    ensure!(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT_BYTES,
        "CLI 输入为空或超出大小限制"
    );
    ensure!(workspace.is_dir(), "CLI 工作目录不可用");
    let executable = launch::resolve(link)?;
    let mut command = executable.command();
    let _home = if link.kind == "opencode" {
        let home = opencode::Home::new()?;
        // v2 配置和权限模式不同，未经验证不得用 v1 参数发送提示或密钥。
        let mut version = executable.command();
        home.configure(&mut version, false);
        version.arg("--version").current_dir(workspace);
        let raw = run(version, None, session, OPENCODE_VERSION_TIMEOUT_SECS).await?;
        ensure!(opencode_v1(&raw), "仅支持 OpenCode 1.x，未发送请求");
        fence.check()?;
        let local_auth = link.cli_provider.trim().is_empty();
        let home = if local_auth {
            home.with_local_settings().await?
        } else {
            home
        };
        home.configure(&mut command, local_auth);
        Some(home)
    } else {
        None
    };
    command.current_dir(workspace);
    launch::configure(&mut command, link);
    fence.check()?;
    let output = run(command, Some(prompt), session, DEFAULT_TIMEOUT_SECS).await?;
    fence.check()?;
    let text = response::parse(&link.kind, &output)?;
    ensure!(
        link.api_key.is_empty() || !text.contains(&link.api_key),
        "CLI 回复包含敏感凭据，已阻止交付"
    );
    fence.check()?;
    Ok(text)
}

/// stdin 写入、stdout 读取和等待退出并行完成，避免任一管道先写满后互锁。
/// 不保留 stderr 或底层错误中的路径、参数和远端响应。
pub(super) async fn run(
    mut command: Command,
    prompt: Option<&str>,
    session: &str,
    timeout_secs: u64,
) -> Result<Vec<u8>> {
    let fence = ModelRequestFence::capture(session);
    fence.check()?;
    command
        .stdin(if prompt.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let mut child = command
        .spawn()
        .map_err(|_| anyhow::anyhow!("CLI 启动失败，请检查安装和执行权限"))?;
    #[cfg(windows)]
    let _job =
        crate::tools::sandbox::attach_job(&child, &crate::tools::sandbox::ShellOpts::plain());
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().context("CLI 输出管道不可用")?;
    let io = async {
        let send = async move {
            if let Some(prompt) = prompt {
                let mut pipe = stdin.context("CLI 输入管道不可用")?;
                pipe.write_all(prompt.as_bytes())
                    .await
                    .map_err(|_| anyhow::anyhow!("CLI 未接收完整输入"))?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let read = async move {
            let mut output = Vec::new();
            stdout
                .take(MAX_OUTPUT_BYTES + 1)
                .read_to_end(&mut output)
                .await
                .map_err(|_| anyhow::anyhow!("CLI 输出读取失败"))?;
            ensure!(
                output.len() as u64 <= MAX_OUTPUT_BYTES,
                "CLI 输出超出大小限制"
            );
            Ok(output)
        };
        let wait = async {
            let status = child
                .wait()
                .await
                .map_err(|_| anyhow::anyhow!("无法确认 CLI 退出状态"))?;
            ensure!(status.success(), "CLI 执行失败，请核对本机认证、模型和版本");
            Ok(())
        };
        let (_, output, _) = tokio::try_join!(send, read, wait)?;
        Ok(output)
    };
    let output = tokio::select! {
        biased;
        _ = round_trace::wait_for_cancel(fence.cancellation()) => Err(anyhow::anyhow!("CLI 执行已停止")),
        _ = tokio::time::sleep(Duration::from_secs(timeout_secs)) => Err(anyhow::anyhow!("CLI 智能体执行超时")),
        result = io => result,
    };
    // 先收回进程，再让调用者释放临时配置目录。Windows 仍打开的文件会阻止清理。
    if output.is_err() && child.id().is_some() {
        let _ = child.kill().await;
    }
    fence.check()?;
    output
}
