//! Telegram adapter: poll for messages, execute in the bound group, and send replies.
//! 每个启用的 telegram 通道 = 一个账号 = 一个独立轮询任务；账号绑定组后消息在该组上下文执行。
//! 监督循环每 5 秒对账：新增账号拉起轮询，删除/停用/token 变更的账号回收任务。

use crate::platform::{
    admit_inbound, caps, report_status, spawn_reply, Channel, ChannelRun, GateDecision, InboundCtx,
    MediaItem,
};
use exm_core::Core;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use tokio::task::JoinHandle;

struct Poller {
    handle: JoinHandle<()>,
    /// token 指纹（尾部 6 字符）：token 变更即重启轮询
    fingerprint: String,
}

fn pollers() -> &'static Mutex<HashMap<String, Poller>> {
    static POLLERS: OnceLock<Mutex<HashMap<String, Poller>>> = OnceLock::new();
    POLLERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fingerprint(token: &Option<String>) -> String {
    token
        .as_deref()
        .unwrap_or("")
        .chars()
        .rev()
        .take(6)
        .collect()
}

pub fn spawn_supervisor(core: Arc<Core>) {
    tokio::spawn(async move {
        loop {
            reconcile(&core).await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
}

async fn reconcile(core: &Arc<Core>) {
    let desired: Vec<Channel> = crate::platform::load_channels(core)
        .into_iter()
        .filter(|c| {
            c.kind == "telegram"
                && c.enabled
                && c.token
                    .as_deref()
                    .map(|t| !t.trim().is_empty())
                    .unwrap_or(false)
        })
        .collect();

    let mut guards = pollers().lock();
    // 回收：已删除 / 停用 / token 变更 / 已退出的账号
    let stale: Vec<String> = guards
        .iter()
        .filter(|(id, p)| match desired.iter().find(|c| &c.id == *id) {
            Some(c) => p.fingerprint != fingerprint(&c.token) || p.handle.is_finished(),
            None => true,
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in &stale {
        if let Some(p) = guards.remove(id) {
            p.handle.abort();
        }
    }
    // 拉起缺失的账号
    for ch in &desired {
        if guards.contains_key(&ch.id) {
            continue;
        }
        let core = core.clone();
        let ch_task = ch.clone();
        let fp = fingerprint(&ch.token);
        let handle = tokio::spawn(async move { poll_loop(core, ch_task).await });
        guards.insert(
            ch.id.clone(),
            Poller {
                handle,
                fingerprint: fp,
            },
        );
    }
}

async fn poll_loop(core: Arc<Core>, ch: Channel) {
    let token = ch.token.clone().unwrap_or_default();
    let api = format!("https://api.telegram.org/bot{}", token.trim());
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(40))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[telegram:{}] 客户端构建失败：{e}", ch.id);
            return;
        }
    };
    // 自检：拿到机器人身份（失败只记日志，通道保留待用户修正 token）
    let mut bot_name = String::new();
    match client.get(format!("{api}/getMe")).send().await {
        Ok(r) if r.status().is_success() => {
            if let Ok(v) = r.json::<serde_json::Value>().await {
                let name = v
                    .pointer("/result/username")
                    .and_then(|x| x.as_str())
                    .unwrap_or("?");
                bot_name = name.to_string();
                println!("[telegram:{}] 机器人已连结：@{name}", ch.id);
                report_status(&ch.id, "ok", format!("@{name}"));
            }
        }
        Ok(r) => {
            let msg = format!("token 校验失败：HTTP {}", r.status());
            eprintln!("[telegram:{}] {msg}", ch.id);
            report_status(&ch.id, "error", msg);
        }
        Err(e) => {
            let msg = format!("网络错误：{e}");
            eprintln!("[telegram:{}] token 校验{msg}", ch.id);
            report_status(&ch.id, "error", msg);
        }
    }

    let mut offset: i64 = 0;
    loop {
        let resp = client
            .get(format!("{api}/getUpdates"))
            .query(&[
                ("timeout", "25".to_string()),
                ("offset", offset.to_string()),
                ("allowed_updates", "[\"message\"]".to_string()),
            ])
            .send()
            .await;
        let body = match resp {
            Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                Ok(v) => v,
                Err(e) => {
                    let msg = format!("响应解析失败：{e}");
                    eprintln!("[telegram:{}] {msg}", ch.id);
                    report_status(&ch.id, "error", msg);
                    continue;
                }
            },
            Ok(r) => {
                let msg = format!("getUpdates HTTP {}", r.status());
                eprintln!("[telegram:{}] {msg}", ch.id);
                report_status(&ch.id, "error", msg);
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
            Err(e) => {
                let msg = format!("getUpdates 网络错误：{e}");
                eprintln!("[telegram:{}] {msg}", ch.id);
                report_status(&ch.id, "error", msg);
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
        };
        // 轮询正常即报 ok（长轮询期间连接活着）
        report_status(
            &ch.id,
            "ok",
            if bot_name.is_empty() {
                "轮询中".into()
            } else {
                format!("@{bot_name}")
            },
        );
        let updates = body
            .pointer("/result")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for u in updates {
            offset = u["update_id"].as_i64().unwrap_or(offset) + 1;
            let chat_id = u.pointer("/message/chat/id").and_then(|v| v.as_i64());
            let Some(chat_id) = chat_id else { continue };
            let mut inbound_media: Option<Vec<(String, String, String)>> = None;
            // 会话白名单：非空时仅放行清单内的 chat
            if !ch.allowed_chats.is_empty()
                && !ch.allowed_chats.iter().any(|a| a == &chat_id.to_string())
            {
                eprintln!("[telegram:{}] chat {chat_id} 不在白名单，已忽略", ch.id);
                continue;
            }
            let mut text = inbound_text(&u);
            // 纯图/纯文件（无文字无语音）：给占位正文让消息继续走——媒体说明由注入注释补上。
            // 曾在这里直接 continue，导致「只发一张图」被整体丢弃（photo 消息永远没有 text 字段）。
            if text.is_none() && has_media(&u) {
                text = Some(if u.pointer("/message/photo").is_some() {
                    "（用户发来一张图片，见附件注入）".to_string()
                } else if u.pointer("/message/voice").is_some() {
                    "（用户发来一段语音，见附件状态）".to_string()
                } else {
                    "（用户发来一个文件，见附件注入）".to_string()
                });
            }
            let Some(text) = text else { continue };
            if text.trim().is_empty() {
                continue;
            }
            let mut text = text;
            // 入站媒体（组 6.4）：photo / document 下载落 inbox，随消息注入
            let mut media: Vec<(String, String, String)> = Vec::new();
            if let Some(file_id) = u
                .pointer("/message/voice/file_id")
                .and_then(|value| value.as_str())
            {
                media.push(("voice".into(), file_id.into(), "voice.ogg".into()));
            }
            if let Some(photos) = u.pointer("/message/photo").and_then(|v| v.as_array()) {
                // 取最大尺寸那张
                let best = photos
                    .iter()
                    .max_by_key(|p| p.get("width").and_then(|x| x.as_i64()).unwrap_or(0));
                if let Some(file_id) = best.and_then(|p| p.get("file_id")).and_then(|x| x.as_str())
                {
                    media.push(("image".into(), file_id.to_string(), "photo.jpg".into()));
                }
            }
            if let Some(doc) = u.pointer("/message/document") {
                let file_id = doc.get("file_id").and_then(|x| x.as_str()).unwrap_or("");
                let name = doc
                    .get("file_name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("document.bin")
                    .to_string();
                if !file_id.is_empty() {
                    media.push(("file".into(), file_id.to_string(), name));
                }
            }
            let destination =
                crate::platform::freeze_inbound_input(&core, &ch, &chat_id.to_string(), &text);
            if !media.is_empty() {
                let mut saved: Vec<(String, String, String)> = Vec::new();
                let base = format!(
                    "https://api.telegram.org/bot{}",
                    ch.token.as_deref().unwrap_or_default()
                );
                for (kind, file_id, name) in &media {
                    if destination.is_none() {
                        saved.push(crate::platform::unavailable_inbound_media(name));
                        continue;
                    }
                    match download_inbound_file(&core, destination.as_ref(), &base, file_id).await {
                        Ok(bytes) => {
                            if let Some(p) = crate::platform::save_inbound_media(
                                &core,
                                destination.as_ref(),
                                name,
                                bytes,
                            )
                            .await
                            {
                                saved.push((kind.clone(), p, name.clone()));
                                if kind == "voice" {
                                    text.push_str(
                                        &crate::channel_util::voice_transcript_note(
                                            &core,
                                            &ch,
                                            Vec::new(),
                                            name,
                                        )
                                        .await,
                                    );
                                }
                            } else {
                                saved.push(crate::platform::unavailable_inbound_media(name));
                            }
                        }
                        Err(_) => saved.push(crate::platform::unavailable_inbound_media(name)),
                    }
                }
                if !saved.is_empty() {
                    // 注入说明在 begin 后由 session 暂存接管：先暂存文本尾注，经 handle_message 传入
                    inbound_media = Some(saved);
                }
            }
            // 入站闸门：/pair 兑换 → 群聊唤醒门控 → 身份管控（capability-completion 组 3）
            let from_id = u
                .pointer("/message/from/id")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                .to_string();
            let display = u
                .pointer("/message/from/username")
                .or_else(|| u.pointer("/message/from/first_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let is_group = matches!(
                u.pointer("/message/chat/type").and_then(|v| v.as_str()),
                Some("group") | Some("supergroup")
            );
            let mut mentioned = u
                .pointer("/message/reply_to_message/from/is_bot")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_group && !mentioned {
                // 提及归一化：实体 mention 且 @ 的正是本 bot（bot 身份经 getMe 缓存）
                let (bot_id, bot_name) = bot_info(ch.token.as_deref().unwrap_or_default()).await;
                if u.pointer("/message/reply_to_message/from/id")
                    .and_then(|v| v.as_i64())
                    == bot_id.parse::<i64>().ok()
                {
                    mentioned = true;
                }
                if let Some(entities) = u.pointer("/message/entities").and_then(|v| v.as_array()) {
                    let hit = entities.iter().any(|e| {
                        e.get("type").and_then(|x| x.as_str()) == Some("mention")
                            && !bot_name.is_empty()
                            && text
                                .to_lowercase()
                                .contains(&format!("@{}", bot_name.to_lowercase()))
                    });
                    mentioned = mentioned || hit;
                }
            }
            let chat_key = chat_id.to_string();
            match admit_inbound(
                &core,
                &ch,
                &InboundCtx {
                    text: &text,
                    external_id: &from_id,
                    display_name: &display,
                    is_group,
                    mentioned,
                    chat_key: &chat_key,
                    flow_name: None,
                    media: &[],
                },
                destination.as_ref(),
            )
            .await
            {
                GateDecision::Allow(clean, _proactive) => {
                    text = clean;
                    // 群聊发送者标记（消息头显示 + 模型上下文区分发言人）
                    let sender_mark =
                        crate::channel_util::sender_origin(is_group, &display, &from_id);
                    // 内置命令（/new /status）：闸门放行后、进入会话执行前拦截——与其他适配器同口径
                    if let Some(reply) = crate::channel_util::builtin_command_inbound(
                        &core,
                        &ch,
                        &chat_key,
                        &text,
                        destination.as_ref(),
                    )
                    .await
                    {
                        if crate::channel_util::inbound_reply_current(
                            &core,
                            &ch.id,
                            &chat_key,
                            destination.as_ref(),
                            &text,
                            &reply,
                        ) {
                            send_message(ch.token.as_deref().unwrap_or_default(), chat_id, &reply)
                                .await;
                        }
                    } else {
                        // 审批/计划快捷指令直裁（approval-ergonomics）：在 begin/回帖任务
                        // 之前处理，避免原轮次审批等待中新建回帖任务造成重复投递与答复丢失
                        if crate::platform::is_quick_directive(&text) {
                            let reply = crate::platform::quick_directive_inbound(
                                &core,
                                &ch,
                                &chat_key,
                                destination.as_ref(),
                                Some(&from_id),
                                &text,
                            )
                            .await
                            .unwrap_or_else(|| "【报告】当前无待审批计划或审批单。".into());
                            if destination.as_ref().is_some_and(|input| {
                                input.matches_input(&core, &ch.id, &chat_key, None)
                            }) {
                                send_message(
                                    ch.token.as_deref().unwrap_or_default(),
                                    chat_id,
                                    &reply,
                                )
                                .await;
                            }
                        } else {
                            handle_message(
                                &core,
                                &ch,
                                chat_id,
                                &from_id,
                                inbound_media.unwrap_or_default(),
                                destination.as_ref(),
                                &text,
                                sender_mark.as_deref(),
                            )
                            .await
                        }
                    }
                }
                GateDecision::Ignore => {}
                GateDecision::Deny(reply) => {
                    if crate::channel_util::inbound_reply_current(
                        &core,
                        &ch.id,
                        &chat_key,
                        destination.as_ref(),
                        &text,
                        &reply,
                    ) {
                        send_message(ch.token.as_deref().unwrap_or_default(), chat_id, &reply)
                            .await;
                    }
                }
            }
        }
    }
}

/// 从 update 提取文本正文：message.text 优先，其次图/文件的 caption 说明
fn inbound_text(u: &serde_json::Value) -> Option<String> {
    u.pointer("/message/text")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            u.pointer("/message/caption")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
}

/// 只有真实接收链覆盖的媒体才生成占位正文；语音保留附件，不先转写再决定原会话。
fn has_media(u: &serde_json::Value) -> bool {
    ["photo", "document", "voice"].iter().any(|k| {
        u.pointer(&format!("/message/{k}"))
            .map(|v| !v.is_null())
            .unwrap_or(false)
    })
}

/// typing 指示（组 6.5）：sendChatAction typing；失败静默（指示属尽力而为）
async fn send_typing(token: &str, chat_id: i64) {
    if token.trim().is_empty() {
        return;
    }
    let api = format!(
        "https://api.telegram.org/bot{}/sendChatAction",
        token.trim()
    );
    let _ = reqwest::Client::new()
        .post(&api)
        .json(&serde_json::json!({ "chat_id": chat_id, "action": "typing" }))
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await;
}

/// telegram 媒体直发（组 6.2）：multipart 上传，按 kind 选端点；失败返回 false（降级并注）
async fn tg_send_media(token: &str, chat_id: i64, item: MediaItem) -> bool {
    if token.trim().is_empty() {
        return false;
    }
    let Ok(bytes) = tokio::fs::read(&item.path).await else {
        return false;
    };
    let field = match item.kind.as_str() {
        "voice" => "voice",
        "file" => "document",
        _ => "photo",
    };
    let api = match item.kind.as_str() {
        "voice" => "sendVoice",
        "file" => "sendDocument",
        _ => "sendPhoto",
    };
    let name = item
        .path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "media".into());
    let mut part = reqwest::multipart::Part::bytes(bytes).file_name(name);
    if item.kind == "voice" {
        part = match part.mime_str("audio/ogg") {
            Ok(p) => p,
            Err(_) => return false,
        };
    }
    let form = reqwest::multipart::Form::new()
        .text("chat_id", chat_id.to_string())
        .text("caption", item.caption.clone())
        .part(field.to_string(), part);
    reqwest::Client::new()
        .post(format!(
            "https://api.telegram.org/bot{}/{api}",
            token.trim()
        ))
        .multipart(form)
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// bot 身份缓存（token → (id, username)）：群聊提及归一化用，懒获取一次
async fn bot_info(token: &str) -> (String, String) {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = map.lock().get(token) {
        return v.clone();
    }
    let info = match reqwest::Client::new()
        .get(format!(
            "https://api.telegram.org/bot{}/getMe",
            token.trim()
        ))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        Ok(r) => match r.json::<serde_json::Value>().await {
            Ok(v) => match (
                v.pointer("/result/id").and_then(|x| x.as_i64()),
                v.pointer("/result/username").and_then(|x| x.as_str()),
            ) {
                (Some(id), Some(name)) => (id.to_string(), name.to_string()),
                _ => (String::new(), String::new()),
            },
            Err(_) => (String::new(), String::new()),
        },
        Err(_) => (String::new(), String::new()),
    };
    map.lock().insert(token.to_string(), info.clone());
    info
}

/// 一条用户消息：组绑定 → 会话复用 → 订阅回复 → 执行 → sendMessage
#[allow(clippy::too_many_arguments)] // 平台上下文与下载前冻结目标逐项透传
async fn handle_message(
    core: &Arc<Core>,
    ch: &Channel,
    chat_id: i64,
    external_id: &str,
    media: Vec<(String, String, String)>,
    destination: Option<&crate::platform::InboundMediaDestination>,
    text: &str,
    sender_mark: Option<&str>,
) {
    // typing 指示（组 6.5）：平台支持即发送，处理结束随回帖自然覆盖
    if caps("telegram").typing {
        send_typing(&ch.token.clone().unwrap_or_default(), chat_id).await;
    }
    let Some((run, rx)) =
        ChannelRun::begin_inbound(core, ch, &chat_id.to_string(), destination, None, None).await
    else {
        return;
    };
    // 入站媒体注入（组 6.4）：图片进多模态暂存（session 维度），文件附路径说明
    let saved: Vec<(String, String, String)> = media
        .iter()
        .map(|(k, p, n)| (k.clone(), p.clone(), n.clone()))
        .collect();
    let note = crate::platform::stage_inbound_media(core, &run.session_id, &saved);
    let text = if note.is_empty() {
        text.to_string()
    } else {
        format!("{text}{note}")
    };
    core.stamp_session_origin(
        &run.session_id,
        external_id,
        core.identity_of(&ch.id, external_id)
            .map(|i| i.id)
            .unwrap_or_else(|| format!("ch:{}:{}", ch.id, external_id))
            .as_str(),
    );
    let token = ch.token.clone().unwrap_or_default();
    let media_token = token.clone();
    let reply = spawn_reply(
        &run,
        rx,
        3800,
        move |text| {
            let token = token.clone();
            async move {
                send_message(&token, chat_id, &text).await;
            }
        },
        move |item| {
            let token = media_token.clone();
            async move { tg_send_media(&token, chat_id, item).await }
        },
    );
    // 群聊发送者标记 → 消息 agent_id（消息头显示 + 模型上下文区分发言人）
    let run = if let Some(mark) = sender_mark {
        run.with_origin(mark)
    } else {
        run
    }
    .with_external_id(external_id);
    run.run(&text).await;
    let _ = reply.await;
}

/// 同一Bot API来源的元数据查询与有界文件下载；不把file_id当作路径或泄漏token到回执。
async fn download_inbound_file(
    core: &exm_core::Core,
    destination: Option<&crate::platform::InboundMediaDestination>,
    api: &str,
    file_id: &str,
) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        !file_id.is_empty() && file_id.len() <= 1024,
        "入站文件标识无效"
    );
    let permit = crate::platform::begin_inbound_download(core, destination)
        .ok_or_else(|| anyhow::anyhow!("原会话/冻结项目或本批下载预算不可用"))?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()?;
    let response = client
        .get(format!("{api}/getFile"))
        .query(&[("file_id", file_id)])
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await?;
    let bytes = crate::platform::read_inbound_response(response, 16 * 1024)
        .await
        .ok_or_else(|| anyhow::anyhow!("入站文件元数据不可用或超过上限"))?;
    let meta: serde_json::Value = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(meta["ok"] == true, "入站文件元数据被平台拒绝");
    let path = meta
        .pointer("/result/file_path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("getFile 缺少 file_path"))?;
    anyhow::ensure!(
        !path.is_empty()
            && path.len() <= 2048
            && path.split('/').all(|part| {
                !part.is_empty()
                    && part != "."
                    && part != ".."
                    && part.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
            }),
        "平台文件路径不是受控相对路径"
    );
    let mut download = reqwest::Url::parse(api)?;
    let account = download
        .path()
        .strip_prefix("/bot")
        .filter(|account| !account.is_empty() && !account.contains('/'))
        .ok_or_else(|| anyhow::anyhow!("Bot API来源格式无效"))?
        .to_owned();
    download.set_path(&format!("/file/bot{account}/{path}"));
    download.set_query(None);
    download.set_fragment(None);
    anyhow::ensure!(
        permit.check_current(core),
        "入站文件元数据等待期间原绑定变化；未领取文件下载，不自动重试"
    );
    let response = client
        .get(download)
        .timeout(std::time::Duration::from_secs(60))
        .send()
        .await?;
    permit
        .read(core, response)
        .await
        .ok_or_else(|| anyhow::anyhow!("入站文件下载失败、为空或超过硬上限"))
}

async fn send_message(token: &str, chat_id: i64, text: &str) {
    if token.trim().is_empty() {
        return;
    }
    // ⚠️ Bot API 的方法名必须拼在路径上（/sendMessage）——曾漏掉，导致回帖静默失败
    let api = format!("https://api.telegram.org/bot{}/sendMessage", token.trim());
    match reqwest::Client::new()
        .post(&api)
        .json(&serde_json::json!({ "chat_id": chat_id, "text": text }))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => {}
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            eprintln!("[telegram] 回复失败：HTTP {status} {body}");
        }
        Err(e) => eprintln!("[telegram] 回复网络错误：{e}"),
    }
}
