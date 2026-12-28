//! napcat 会话工具（napcat__*）：群文件检索 / 群文件下载 / 出站文件发送。
//!
//! 背景（部署实测缺陷）：「把这个群文件下载下来解压私发给我」整链不可达——
//! 模型工具面只有通用 read/terminal，够不到 QQ 群文件（需 NapCat 扩展 API）；
//! 也没有「发文件」入口。本工具组补齐三段：
//! ① napcat__group_files：列群文件（根目录 / 指定文件夹）
//! ② napcat__group_file：经 get_group_file_url 取直链，有界保存到原会话冻结项目的 inbox
//!   （read/terminal 可后续加工：解压、转格式、抽取内容……）
//! ③ napcat__send_file：把工作区文件登记进会话发件箱（outbox），
//!   仅登记待核对产物，不从 run.finished 事件自动读取或上传；真实交付须独立owner。
//!
//! 注入口径：napcat 通道会话经 inject_session_tools 绑定（会话级来源收窄），
//! 与 video__* 观看工具组同一机制；API 回包经 napcat::api_call（echo 等待表）。

use crate::napcat::api_call_checked;
use crate::platform::Channel;
use exm_core::config::CustomTool;
use exm_core::tools::{dynamic_exec, DynamicToolExec};
use exm_core::Core;
use std::sync::Arc;

/// 会话工具组 schema（三件套）
pub(crate) fn tool_specs() -> Vec<CustomTool> {
    vec![
        CustomTool {
            name: "napcat__group_files".into(),
            description: "列出 QQ 群文件（根目录或指定文件夹）。返回文件名/大小/时间的清单与 file_id，配合 napcat__group_file 下载。".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "folderId": { "type": "string", "description": "文件夹 id（可选，缺省列根目录）" }
                }
            }),
            ..Default::default()
        },
        CustomTool {
            name: "napcat__group_file".into(),
            description: "有界下载 QQ 群文件到原会话冻结项目的 inbox，返回项目内相对路径（可用获准的 read/terminal 加工）。先用 napcat__group_files 拿 fileId；原流换绑或缺少冻结项目时拒绝，不使用全局工作区。".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "fileId": { "type": "string", "description": "群文件 id（group_files 返回的 file_id）" },
                    "busid": { "type": "integer", "description": "文件 busid（group_files 返回里有；未知填 0 走默认 102）" },
                    "name": { "type": "string", "description": "保存文件名（可选，缺省用群文件原名）" }
                },
                "required": ["fileId"]
            }),
            ..Default::default()
        },
        CustomTool {
            name: "napcat__send_file".into(),
            description: "把原会话冻结项目内的文件登记为待确认产物；返回不代表已发送。请在原会话媒体面板核对真实字节、目标及本任务确认；缺少独立外发owner时保持阻塞，不自动上传。".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "工作区相对路径（如 downloads/result.zip）" },
                    "caption": { "type": "string", "description": "文件说明（可选，随文件附注）" }
                },
                "required": ["path"]
            }),
            ..Default::default()
        },
    ]
}

/// 构建注入集（napcat 通道会话用；闭包绑定通道快照、会话流键与工具名）。
/// `chat_key` 为流键（QQ 群号），群文件 API 的目标群从这里来——群聊会话
/// 群号即 chat_key；私聊会话为 None（群文件工具如实报不可用）。
pub(crate) fn build_injections(
    core: &Arc<Core>,
    ch: &Channel,
    chat_key: &str,
) -> Vec<(CustomTool, DynamicToolExec)> {
    let group_id = chat_key.parse::<i64>().ok();
    tool_specs()
        .into_iter()
        .map(|spec| {
            let exec = dynamic_exec({
                let core = core.clone();
                let ch = ch.clone();
                let name = spec.name.clone();
                move |_agent: &str, session: &str, args: serde_json::Value| {
                    let core = core.clone();
                    let ch = ch.clone();
                    let name = name.clone();
                    let session = session.to_string();
                    async move { dispatch(&core, &ch, &session, &name, group_id, args).await }
                }
            });
            (spec, exec)
        })
        .collect()
}

/// 分发执行：按工具名路由；错误统一 anyhow → 工具结果 ok=false（模型可读）
async fn dispatch(
    core: &Core,
    ch: &Channel,
    session: &str,
    name: &str,
    group_id: Option<i64>,
    args: serde_json::Value,
) -> anyhow::Result<String> {
    match name {
        "napcat__group_files" => group_files(core, ch, session, group_id, args).await,
        "napcat__group_file" => group_file(core, ch, session, group_id, args).await,
        "napcat__send_file" => send_file(core, session, args),
        _ => anyhow::bail!("未知 napcat 工具: {name}"),
    }
}

/// 列群文件：根目录 get_group_root_files / 文件夹 get_group_files_by_folder。
/// 输出精简清单（文件名 + 可读大小 + file_id），模型可直接引用。
async fn group_files(
    core: &Core,
    ch: &Channel,
    session: &str,
    group_id: Option<i64>,
    args: serde_json::Value,
) -> anyhow::Result<String> {
    let Some(gid) = group_id else {
        anyhow::bail!("私聊会话无群文件；请在群聊中使用该工具");
    };
    let destination =
        crate::platform::freeze_session_inbound_media(core, ch, &gid.to_string(), session)
            .ok_or_else(|| anyhow::anyhow!("原群聊绑定已失效；未读取群文件列表"))?;
    let guard = destination
        .control_reply_send_guard(core, "", "")
        .ok_or_else(|| anyhow::anyhow!("原群聊读取作用域不可核验"))?;
    let folder = args
        .get("folderId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (action, params) = match folder {
        Some(fid) => (
            "get_group_files_by_folder",
            serde_json::json!({ "group_id": gid, "folder_id": fid }),
        ),
        None => (
            "get_group_root_files",
            serde_json::json!({ "group_id": gid }),
        ),
    };
    let resp = api_call_checked(&ch.id, action, params, guard)
        .await
        .ok_or_else(|| anyhow::anyhow!("群文件列表失败：NapCat 无响应或不支持该 API"))?;
    let data = resp.get("data").cloned().unwrap_or(serde_json::Value::Null);
    let mut lines: Vec<String> = Vec::new();
    for f in data
        .get("files")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let name = f.get("file_name").and_then(|x| x.as_str()).unwrap_or("?");
        let size = f
            .get("file_size")
            .and_then(|x| x.as_i64())
            .or_else(|| f.get("size").and_then(|x| x.as_i64()))
            .unwrap_or(0);
        let fid = f.get("file_id").and_then(|x| x.as_str()).unwrap_or("");
        let busid = f.get("busid").and_then(|x| x.as_i64()).unwrap_or(102);
        if fid.is_empty() {
            continue;
        }
        lines.push(format!(
            "- {name}（{}，fileId={fid}，busid={busid}）",
            human_size(size)
        ));
    }
    // 子文件夹也列出（嵌套目录可逐层进）
    for d in data
        .get("folders")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let name = d.get("folder_name").and_then(|x| x.as_str()).unwrap_or("?");
        let did = d.get("folder_id").and_then(|x| x.as_str()).unwrap_or("");
        if !did.is_empty() {
            lines.push(format!("- 📁 {name}（folderId={did}）"));
        }
    }
    if lines.is_empty() {
        return Ok("群文件为空（或该目录无文件）。".into());
    }
    Ok(format!("群文件 {} 条：\n{}", lines.len(), lines.join("\n")))
}

/// 下载群文件：原流/会话冻结 → get_group_file_url → 有界下载/会话inbox保存。
/// 返回相对路径（模型用相对路径接 read/terminal）。
async fn group_file(
    core: &Core,
    ch: &Channel,
    session: &str,
    group_id: Option<i64>,
    args: serde_json::Value,
) -> anyhow::Result<String> {
    let Some(gid) = group_id else {
        anyhow::bail!("私聊会话无群文件；请在群聊中使用该工具");
    };
    let destination =
        crate::platform::freeze_session_inbound_media(core, ch, &gid.to_string(), session)
            .ok_or_else(|| {
                anyhow::anyhow!("原群聊流已换绑、会话不可用或没有冻结项目；未请求直链或下载文件")
            })?;
    let fid = args
        .get("fileId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("缺少 fileId（先用 napcat__group_files 查询）"))?;
    let busid = args.get("busid").and_then(|x| x.as_i64()).unwrap_or(102);
    let guard = destination
        .control_reply_send_guard(core, "", "")
        .ok_or_else(|| anyhow::anyhow!("原群聊读取作用域不可核验"))?;
    let resp = api_call_checked(
        &ch.id,
        "get_group_file_url",
        serde_json::json!({ "group_id": gid, "file_id": fid, "busid": busid }),
        guard,
    )
    .await
    .ok_or_else(|| anyhow::anyhow!("获取下载直链失败：NapCat 无响应"))?;
    let url = resp
        .pointer("/data/url")
        .and_then(|x| x.as_str())
        .ok_or_else(|| anyhow::anyhow!("直链为空（文件可能过期或已删除）"))?;
    let bytes = crate::platform::download_bound_inbound(core, Some(&destination), url, None)
        .await
        .ok_or_else(|| anyhow::anyhow!("原会话有界下载未确认；不改绑、自动重试或回退全局目录"))?;
    if bytes.is_empty() {
        anyhow::bail!("下载内容为空");
    }
    // 文件名：参数指定 > URL 提示 > 兜底
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("qqfile-{}.bin", exm_core::types::now_ms()));
    let safe: String = sanitize_name(&name);
    let size = bytes.len();
    let path = crate::platform::save_inbound_media(core, Some(&destination), &safe, bytes)
        .await
        .ok_or_else(|| anyhow::anyhow!("原会话保存未确认；未向新会话交付路径，不自动重试"))?;
    let original = core
        .store
        .get_session(session)?
        .ok_or_else(|| anyhow::anyhow!("原会话已删除，未交付文件引用"))?;
    core.check_channel_session(&original)?;
    anyhow::ensure!(
        core.flow_active_session(&ch.id, &gid.to_string())
            .as_deref()
            == Some(session),
        "原群聊流已换绑；不交付旧下载引用"
    );
    let root = original
        .workspace
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("原会话冻结项目已丢失"))?;
    let rel = std::path::Path::new(&path)
        .strip_prefix(root)?
        .to_string_lossy()
        .to_string();
    Ok(format!(
        "已下载 {} → {rel}（原会话项目内相对路径；仅供获准的 read/terminal 加工，未上传、外发或确认验收）",
        human_size(size as i64)
    ))
}

/// 登记原会话待核对产物；outbox与事件都不是读取、外发或完成授权。
fn send_file(core: &Core, session: &str, args: serde_json::Value) -> anyhow::Result<String> {
    let rel = args
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("缺少 path（工作区相对路径）"))?;
    // 路径安全：词法消解后禁上跳与绝对路径（文件面同口径，越界即拒）
    let p = std::path::Path::new(rel);
    anyhow::ensure!(!p.is_absolute(), "路径须为工作区相对路径");
    let norm_path = lexical_norm(p);
    for comp in norm_path.components() {
        anyhow::ensure!(
            comp != std::path::Component::ParentDir,
            "路径不允许 ..（越界拒绝）"
        );
    }
    let norm = norm_path.to_string_lossy().replace('\\', "/");
    let original = core
        .store
        .get_session(session)?
        .ok_or_else(|| anyhow::anyhow!("原会话不存在"))?;
    let root = original
        .workspace
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("原会话没有冻结项目；不使用全局工作区补归属"))?;
    let abs = std::path::Path::new(root).join(&norm);
    let meta = std::fs::metadata(&abs).map_err(|_| anyhow::anyhow!("文件不存在：{norm}"))?;
    if meta.is_dir() {
        anyhow::bail!("{norm} 是目录，只支持发送文件");
    }
    let caption = args
        .get("caption")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    core.store
        .outbox_push(session, "file", &norm, &caption)
        .map_err(|e| anyhow::anyhow!("发件箱登记失败：{e}"))?;
    Ok(format!(
        "已登记原会话产物 {norm}（{}）；未上传或发送。请在原会话核对真实字节、目标及本任务确认；缺少独立外发owner时保持阻塞。",
        human_size(meta.len() as i64)
    ))
}

// ---------------------------------------------------------------- 小件

/// 词法规范化（不触盘）：消解 `.` 与 `..`
fn lexical_norm(p: &std::path::Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn human_size(n: i64) -> String {
    if n < 1024 {
        format!("{n}B")
    } else if n < 1024 * 1024 {
        format!("{:.1}KB", n as f64 / 1024.0)
    } else if n < 1024 * 1024 * 1024 {
        format!("{:.1}MB", n as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2}GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "._- ()（）".contains(c) && c != '/' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        format!("qqfile-{}.bin", exm_core::types::now_ms())
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 文件名清洗_路径符替换() {
        assert_eq!(sanitize_name("a/b.txt"), "a_b.txt");
        assert_eq!(sanitize_name("../../etc/passwd"), ".._.._etc_passwd");
        assert!(
            !sanitize_name("小爱人格提示词.docx").is_empty(),
            "中文名保留"
        );
        for unsafe_name in ["", " ", ".", ".."] {
            let before = exm_core::types::now_ms();
            let name = sanitize_name(unsafe_name);
            let after = exm_core::types::now_ms();
            let timestamp = name
                .strip_prefix("qqfile-")
                .and_then(|name| name.strip_suffix(".bin"))
                .and_then(|timestamp| timestamp.parse::<u64>().ok())
                .expect("空名或裸点号必须换为带时间戳的安全兜底名");
            assert!((before..=after).contains(&timestamp));
        }
    }

    #[test]
    fn 人类可读大小() {
        assert_eq!(human_size(512), "512B");
        assert_eq!(human_size(17391), "17.0KB");
        assert_eq!(human_size(2 * 1024 * 1024), "2.0MB");
    }
}
