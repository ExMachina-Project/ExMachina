//! channel 域分文件：回帖发言权（latest-wins）+ 入站媒体下载/暂存。

use super::*;

// ---------------------------------------------------------------- 回帖发言权（latest-wins）
//
// 重复回复根治（生产实测）：同一会话上并发挂多个回帖任务时（上一轮还在跑，
// 用户又发来新消息——每条入站消息各挂一个 spawn_reply），旧任务不会退出
// （退出只认 run.finished / run.error），旧轮的收束事件会被新旧两个任务
// 同时收到、各发一遍——用户视角「回复发两遍」。
//
// 规则：同会话只允许「最新」回帖任务发言。新任务诞生即接管发言权；被取代
// 的旧任务继续消化事件（保持 channel 容量回收）但一律不发送，直至自己
// 等到收束事件退出。这样每轮回复恰好由一个任务发出一次。
//
// 退出配对（防丢回复，生产实测）：回帖任务的「自己的收束事件」判定 =
// run() 已返回（round_done）后到达的 run.finished/run.error；此时广播里
// 可能还有在途事件（自己的收束紧随 run() 返回，微秒级乱序），故进入
// 「排空模式」把队列里剩余事件全部消化（作为发言人正常发送）再退出。
// 更早到达的收束事件属于前序轮次：代发其回复后继续等自己那轮——旧版
// 在此直接退出，导致追问轮次的回复无人发送（长轮次期间用户追问必现）。
//
// 注：不改收束事件的产生语义，也不合并轮次（排队窗口合并逻辑在 core 侧
// collect_pending_inputs，靠会话串行锁保证），只修「谁有资格发、何时退」。

/// 会话 → 当前发言任务的序号（latest-wins：新任务恒接管；序号在 spawn 前
/// 分配，接管顺序 = 创建顺序 = 轮次排队顺序，与任务体调度顺序无关）。
fn reply_ledger() -> &'static Mutex<HashMap<String, u64>> {
    static SPEAKERS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    SPEAKERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_reply_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub(crate) type ReplySendGuard = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;
tokio::task_local! { static REPLY_SEND_GUARD: ReplySendGuard; }

/// 异步发送队列须显式携带，不能假定writer继承生产任务的task-local。
pub(crate) fn current_reply_send_guard() -> Option<ReplySendGuard> {
    REPLY_SEND_GUARD.try_with(std::sync::Arc::clone).ok()
}

struct ReplySpeakerLease {
    session: String,
    sequence: u64,
}
impl Drop for ReplySpeakerLease {
    fn drop(&mut self) {
        let mut speakers = reply_ledger().lock();
        if speakers.get(&self.session).copied() == Some(self.sequence) {
            speakers.remove(&self.session);
        }
    }
}

pub(crate) fn spawn_reply<F, Fut, M, MFut>(
    run: &ChannelRun,
    rx: tokio::sync::broadcast::Receiver<CoreEvent>,
    max_chars: usize,
    send: F,
    send_media: M,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
    M: Fn(MediaItem) -> MFut + Send + 'static,
    MFut: std::future::Future<Output = bool> + Send,
{
    spawn_reply_with_approval(run, rx, max_chars, send, send_media, None)
}

/// `spawn_reply` 的审批富消息变体：审批事件优先交给 `approval_send` 钩子
/// （平台原生控件），失败再走普通文本分段。其余事件行为完全一致。
pub(crate) fn spawn_reply_with_approval<F, Fut, M, MFut>(
    run: &ChannelRun,
    rx: tokio::sync::broadcast::Receiver<CoreEvent>,
    max_chars: usize,
    send: F,
    send_media: M,
    approval_send: Option<ApprovalHook>,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
    M: Fn(MediaItem) -> MFut + Send + 'static,
    MFut: std::future::Future<Output = bool> + Send,
{
    // Compatibility argument only. These closures have no durable dispatch
    // owner, root lease or exact receipt contract and must never be called by
    // an event subscriber. A future connector must use MediaDeliveryService.
    drop(send_media);
    let run = run.clone();
    // 发言权接管（latest-wins）：spawn 前登记（顺序即创建顺序），
    // 本任务成为该会话当前唯一发言人；旧任务自此静默。
    let my_seq = next_reply_seq();
    reply_ledger().lock().insert(run.session_id.clone(), my_seq);
    let lease = ReplySpeakerLease {
        session: run.session_id.clone(),
        sequence: my_seq,
    };
    let send_run = run.clone();
    let send_guard: ReplySendGuard = std::sync::Arc::new(move || {
        reply_ledger().lock().get(&send_run.session_id).copied() == Some(my_seq)
            && send_run.check_binding().is_ok()
    });
    tokio::spawn(REPLY_SEND_GUARD.scope(send_guard, async move {
        let _speaker = lease;
        let mut rx = rx;
        let sid = run.session_id.clone();
        let is_speaker = || {
            let owns_reply = reply_ledger().lock().get(&sid).copied() == Some(my_seq);
            owns_reply && run.check_binding().is_ok()
        };
        // round_done 兜底（见模块注释）：无收束事件的异常路径下防悬挂
        let round_done = || run.round_done.load(std::sync::atomic::Ordering::Acquire);
        // steering-only 轮次（capability-parity 3.4）：本任务没有自己的执行，
        // 退出条件 = 被引导轮次的收束事件（代发其答复后排空退出）。
        // 心跳兜底改为观察「会话已无运行轮次」（round_trace）：被引导轮次
        // 结束后若收束事件在广播中丢失（异常路径），仍可退出防悬挂。
        let steering_only = || run.steering_only.load(std::sync::atomic::Ordering::Acquire);
        // 收流容错（竞态 P1-4）：Lagged = 广播环溢出丢了一批旧事件，新事件仍在
        // 环里——必须继续收，退出会让本轮回复静默丢失。Closed = 发送端全关。
        //
        // 观察通道（无单发等待，杜绝错过通知的悬挂）：
        // - 主 select 等事件，同时等 250ms 心跳 tick；
        // - round_done 置位后（tick 观察到，或收束事件到达时已置位）：进入
        //   排空模式，try_recv 消化完在途广播后退出。
        //
        // 退出条件（三选一）：
        // ① 消化到收束事件且 round_done 已置位（进入排空，消化完退出）；
        // ② round_done 置位但无收束事件（异常路径兜底，排空后退出防悬挂）；
        // ③ 已被更新任务取代时到达的收束事件（静默让位退出）。
        // steering-only（3.4）另有一条：被引导轮次的收束事件到达即视为
        // 「自己的收束」（代发其答复，排空退出）——它没有自己的执行，等待的
        // 就是那场被引导的运行。
        let mut draining = false;
        let mut preparation_sent = false;
        loop {
            let evt = if draining {
                match rx.try_recv() {
                    Ok(evt) => evt,
                    Err(_) => break, // 排空完毕，无收束事件：兜底退出
                }
            } else {
                tokio::select! {
                    r = rx.recv() => match r {
                        Ok(evt) => evt,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {
                        if round_done() || (steering_only() && !exm_core::round_trace::is_running(&sid)) {
                            draining = true;
                        }
                        continue;
                    }
                }
            };
            if evt.session_id != run.session_id {
                continue;
            }
            // 已被更新的回帖任务取代：静默让位——不再发送，见到收束事件即退出
            //（自己的轮次与回复由接管的发言任务负责送达）。
            if !is_speaker() {
                if matches!(evt.kind.as_str(), "run.finished" | "run.error") {
                    break;
                }
                continue;
            }
            if evt.kind == "run.progress" {
                if preparation_sent {
                    continue;
                }
                if let Some(text) = run.take_reply(&evt, max_chars) {
                    preparation_sent = true;
                    send(text).await;
                }
                continue;
            }
            // An event, outbox entry or supported platform MIME is not a user
            // confirmation or a material-disclosure/execution authorization.
            let media_notes = media_confirmation_notes(&evt, &run.kind);
            if let Some(text) = run.take_reply(&evt, max_chars) {
                // 流未读 +1：智能体在本流产出回复（spec experience-iteration 未读徽标；
                // 用户打开该会话时清零）。一次收束记一条未读（不是按分段计数）。
                if let Some((ch_id, chat_key)) = run.flow.as_ref() {
                    run.core.bump_flow_unread(ch_id, chat_key);
                }
                // 审批事件优先走平台富消息（approval-ergonomics 平台交互）：
                // 如 QQ 官方机器人按钮，点击即产生 ok:/no: 裁决指令；失败回落文本。
                if evt.kind == "approval.required" {
                    if let (Some(hook), Some(id)) = (
                        approval_send.as_ref(),
                        evt.payload.get("approvalId").and_then(|v| v.as_str()),
                    ) {
                        let prompt = ApprovalPrompt {
                            approval_id: id.to_string(),
                            text: text.clone(),
                        };
                        if hook(prompt).await {
                            continue;
                        }
                        if !is_speaker() { break; }
                    }
                }
                // 长回复分段推送（组 6.6）：按平台上限逐段送达，顺序保持。
                // 段数封顶（IM 防轰炸）：异常超长触顶时截断并注明去处——
                // 需要完整长文的场景（文档/代码交付）应走文件产物而非刷屏。
                // 官方机器人被动回复每条入站消息限 ~5 次（群 5 次/5 分钟），
                // 审批/计划推送还共享同一额度——qqbot 单独收紧防后段静默失败。
                let segments = split_reply(&text, max_chars);
                let total = segments.len();
                let max_segments = if run.kind == "qqbot" {
                    4
                } else {
                    MAX_REPLY_SEGMENTS
                };
                if total <= max_segments {
                    for (i, seg) in segments.into_iter().enumerate() {
                        if !is_speaker() { break; }
                        // 产物注记并入最后一段（文本主体保持整洁）
                        if i + 1 == total && !media_notes.is_empty() {
                            send(format!("{seg}\n{}", media_notes.join("\n"))).await;
                        } else {
                            send(seg).await;
                        }
                    }
                } else {
                    let capped = total - max_segments;
                    for seg in segments.into_iter().take(max_segments - 1) {
                        if !is_speaker() { break; }
                        send(seg).await;
                    }
                    if !is_speaker() { break; }
                    let mut note = media_notes.join("\n");
                    note.truncate(
                        note.char_indices()
                            .nth(200)
                            .map(|(i, _)| i)
                            .unwrap_or(note.len()),
                    );
                    send(format!(
                        "（内容过长已截断，略去末尾 {capped} 段；完整回复见工作台会话记录）\n{note}"
                    ))
                    .await;
                }
                // 退出判定（见模块注释）：收束事件 + 本轮已执行完（round_done）
                // ⇒ 自己那轮收束事件已到达。广播里可能还有紧随的在途事件
                //（emit 与 store 微秒级乱序）：进入排空模式消化完再退出，
                // 防止把同批收束答复漏发。更早到达（round_done 未置位）的
                // 收束事件属于前序轮次：代发后继续等自己那轮。
                if matches!(evt.kind.as_str(), "run.finished" | "run.error")
                    && (round_done() || steering_only())
                {
                    draining = true;
                }
            }
        }
    }))
}

fn media_confirmation_notes(event: &CoreEvent, platform: &str) -> Vec<String> {
    if event.kind != "run.finished" {
        return Vec::new();
    }
    if event
        .payload
        .get("artifactSourceStatus")
        .and_then(serde_json::Value::as_str)
        == Some("unavailable")
    {
        return vec!["媒体来源未能完整读取或耐久归档；不表示没有产物。请在原会话核验，未自动读取文件、上传或重发。".into()];
    }
    let Some(artifacts) = event
        .payload
        .get("artifacts")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    if artifacts.is_empty() {
        return Vec::new();
    }
    // Never echo event paths, captions, targets or child-session bindings to
    // the platform, and never touch bytes based on an event-provided path.
    let native = artifacts.iter().take(256).any(|artifact| {
        media_fallback(
            platform,
            artifact
                .get("kind")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("file"),
        ) == MediaFallback::Native
    });
    vec![format!("📎 收到产物登记信息，尚未上传、发布或确认验收。请在原会话媒体面板或本流 /media list 核对真实产物与确认状态；{}。",
        if native { "平台媒体外发的独立授权与预算owner尚未装配，不会自动发送" }
        else { "本平台没有已装配的此类媒体交付连接器，不换平台或编造下载链接" })]
}

#[cfg(test)]
mod media_confirmation_tests {
    use super::*;

    #[test]
    fn 事件产物只提示确认且不回显路径正文或子域绑定() {
        let event = CoreEvent {
            kind: "run.finished".into(),
            session_id: "original".into(),
            payload: json!({"artifacts":[
                {"kind":"image","path":"/private/never-read.png","caption":"PRIVATE-CAPTION","sourceSession":"PRIVATE-CHILD"}
            ]}),
        };
        for platform in [
            "telegram", "discord", "slack", "matrix", "napcat", "snowluma", "qqbot", "unknown",
        ] {
            let notes = media_confirmation_notes(&event, platform).join("\n");
            assert!(notes.contains("尚未上传"));
            assert!(!notes.contains("never-read"));
            assert!(!notes.contains("PRIVATE"));
            assert!(!notes.contains("http"));
        }
    }

    #[test]
    fn 来源归档失败不能被表示为空产物成功() {
        let event = CoreEvent {
            kind: "run.finished".into(),
            session_id: "original".into(),
            payload: json!({"artifacts":[],"artifactSourceStatus":"unavailable"}),
        };
        let notes = media_confirmation_notes(&event, "telegram").join("\n");
        assert!(notes.contains("不表示没有产物"));
        assert!(notes.contains("未自动读取文件"));
    }

    /// 只驱动真实订阅循环，不运行轮次/模型，也不连接任何平台。
    #[tokio::test]
    async fn 平台订阅产物事件绝不调用旧上传闭包且不泄漏私域元数据() {
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        };
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("media-subscriber-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let mut config = exm_core::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.data_dir = root.join("data");
        config.workspace_root = root.join("workspace");
        config.agents_dir = root.join("registry");
        config.memory_md_path = root.join("workspace/MEMORY.md");
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        config.memory_enabled = false;
        crate::test_support::seed_registry(&config.agents_dir);
        let core = Arc::new(exm_core::Core::with_config(config).unwrap());
        for platform in [
            "telegram", "discord", "slack", "matrix", "napcat", "snowluma", "qqbot", "unknown",
        ] {
            let run = ChannelRun {
                frozen_session: None,
                core: core.clone(),
                session_id: format!("isolated-{platform}-{}", uuid::Uuid::new_v4()),
                kind: platform.into(),
                scope: exm_core::types::ToolScope::Tools,
                origin: None,
                external_id: None,
                proactive: false,
                flow: None,
                round_done: Arc::new(AtomicBool::new(true)),
                steering_only: Arc::new(AtomicBool::new(false)),
            };
            let (events, receiver) = tokio::sync::broadcast::channel(8);
            let uploads = Arc::new(AtomicUsize::new(0));
            let upload_count = uploads.clone();
            let replies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let sent = replies.clone();
            let task = spawn_reply_with_approval(
                &run,
                receiver,
                2000,
                move |text| {
                    let sent = sent.clone();
                    async move {
                        sent.lock().unwrap().push(text);
                    }
                },
                move |_| {
                    upload_count.fetch_add(1, Ordering::SeqCst);
                    async { true }
                },
                None,
            );
            events.send(CoreEvent { kind: "run.finished".into(), session_id: "unrelated-private-session".into(),
                payload: json!({"statements":[{"tag":"报告","text":"PRIVATE-OTHER-TEXT"}],"artifacts":[{"path":"PRIVATE-OTHER.png","kind":"image"}]}) }).unwrap();
            events.send(CoreEvent { kind: "run.finished".into(), session_id: run.session_id.clone(), payload: json!({
                "statements":[{"tag":"报告","text":"isolated normal reply"}],
                "artifacts":[{"kind":"image","path":"/PRIVATE-PATH.png","caption":"PRIVATE-CAPTION","sourceSession":"PRIVATE-CHILD","target":"PRIVATE-TARGET"}]
            }) }).unwrap();
            drop(events);
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                uploads.load(Ordering::SeqCst),
                0,
                "{platform}不能从事件取得外发权"
            );
            let text = replies.lock().unwrap().join("\n");
            assert!(text.contains("isolated normal reply"));
            assert!(text.contains("尚未上传"));
            assert!(!text.contains("PRIVATE"));
            assert!(!text.contains("http"));
        }
        drop(core);
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// 入站媒体内容指纹（SHA-256 截断 16 hex）：去重键。不依赖文件名——
/// 平台重推常改名，字节相同才是真重复。
pub(crate) fn media_fingerprint(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    let digest = h.finalize();
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

pub(crate) struct InboundMediaDestination {
    /// None只表示已完整读取并确认尚未绑定的控制命令，不表示读取失败。
    original: Option<exm_core::types::Session>,
    // 无冻结项目的旧会话仍可冻结文本身份，但不因此获得材料目录。
    root: Option<std::path::PathBuf>,
    channel: String,
    chat_key: String,
    budget: std::sync::Mutex<(usize, u64)>,
    downloads: std::sync::Mutex<(usize, u64)>,
    // 仅本次/reset的确切控制文本和已确认目的快照，不可变成普通回复/附件授权。
    reset_reply: std::sync::Mutex<Option<(exm_core::types::Session, String)>>,
}

/// 显式的接收失败注记，不是空产物、路径或可读取的来源。
pub(crate) fn unavailable_inbound_media(name: &str) -> (String, String, String) {
    (
        "unavailable".into(),
        String::new(),
        name.chars().take(256).collect(),
    )
}

pub(crate) fn freeze_inbound_input(
    core: &exm_core::Core,
    ch: &Channel,
    chat_key: &str,
    text: &str,
) -> Option<InboundMediaDestination> {
    if chat_key.trim().is_empty() {
        return None;
    }
    let flow = core.store.get_channel_flow_for(&ch.id, chat_key).ok()?;
    if (text.trim_start().starts_with('/') || is_quick_directive(text))
        && flow
            .as_ref()
            .is_none_or(|flow| flow.active_session.is_none())
    {
        // /pair、/queue、/stop等控制入口不能因为冻结输入就新建普通聊天会话。
        return Some(InboundMediaDestination {
            original: None,
            root: None,
            channel: ch.id.clone(),
            chat_key: chat_key.into(),
            budget: Default::default(),
            downloads: Default::default(),
            reset_reply: Default::default(),
        });
    }
    freeze_inbound_media(core, ch, chat_key)
}

/// 在下载/异步等待之前冻结一次；不修改已有会话的项目或归属。
pub(crate) fn freeze_inbound_media(
    core: &exm_core::Core,
    ch: &Channel,
    chat_key: &str,
) -> Option<InboundMediaDestination> {
    if chat_key.trim().is_empty() {
        return None;
    }
    let id = super::gate::ensure_flow_session(core, ch, chat_key, None, false)?;
    let original = core.store.get_session(&id).ok().flatten()?;
    core.check_channel_session(&original).ok()?;
    // 分区只在本次输入冻结前同步；不能下载完成后再给旧请求签一个新私域。
    let original = core
        .store
        .set_session_memory_partition_checked(
            &original,
            ch.memory_partition(&original.group_id).as_deref(),
        )
        .ok()?;
    core.check_channel_session(&original).ok()?;
    let root = core.inbound_media_root(&original).ok();
    let input = InboundMediaDestination {
        original: Some(original),
        root,
        channel: ch.id.clone(),
        chat_key: chat_key.into(),
        budget: Default::default(),
        downloads: Default::default(),
        reset_reply: Default::default(),
    };
    input
        .matches_input(core, &ch.id, chat_key, Some(&id))
        .then_some(input)
}

/// 会话工具只可使用宿主已绑定的原流，不借文件请求新建会话或跟随新绑定。
pub(crate) fn freeze_session_inbound_media(
    core: &exm_core::Core,
    ch: &Channel,
    chat_key: &str,
    session_id: &str,
) -> Option<InboundMediaDestination> {
    if core.flow_active_session(&ch.id, chat_key).as_deref() != Some(session_id) {
        return None;
    }
    let original = core.store.get_session(session_id).ok().flatten()?;
    core.check_channel_session(&original).ok()?;
    let root = core.inbound_media_root(&original).ok();
    Some(InboundMediaDestination {
        original: Some(original),
        root,
        channel: ch.id.clone(),
        chat_key: chat_key.into(),
        budget: Default::default(),
        downloads: Default::default(),
        reset_reply: Default::default(),
    })
}

impl InboundMediaDestination {
    pub(crate) fn original_session(&self) -> Option<exm_core::types::Session> {
        self.original.clone()
    }
    pub(super) fn retain_reset_reply(
        &self,
        core: &exm_core::Core,
        expected: &exm_core::types::Session,
        reply: &str,
    ) {
        if core.store.check_channel_control_receipt(expected).is_err() {
            return;
        }
        let Ok(Some(flow)) = core
            .store
            .get_channel_flow_for(&self.channel, &self.chat_key)
        else {
            return;
        };
        if flow.active_session.as_deref() != Some(expected.id.as_str()) {
            return;
        }
        if let Ok(mut receipt) = self.reset_reply.lock() {
            *receipt = Some((expected.clone(), reply.into()));
        }
    }
    pub(super) fn retain_failed_reset_reply(&self, core: &exm_core::Core, reply: &str) {
        let Some(original) = &self.original else {
            return;
        };
        let Ok(Some(current)) = core.store.get_session(&original.id) else {
            return;
        };
        // 失败只允许原流的同一身份（可已归档）；绝不采纳任意后来绑定作为目的地。
        let mut expected = original.clone();
        expected.archived_at = current.archived_at;
        self.retain_reset_reply(core, &expected, reply);
    }
    pub(crate) fn matches_reset_reply(
        &self,
        core: &exm_core::Core,
        channel: &str,
        chat: &str,
        reply: &str,
    ) -> bool {
        if self.channel != channel || self.chat_key != chat {
            return false;
        }
        let Ok(receipt) = self.reset_reply.lock() else {
            return false;
        };
        let Some((expected, text)) = receipt.as_ref() else {
            return false;
        };
        text == reply
            && core.store.check_channel_control_receipt(expected).is_ok()
            && core
                .store
                .get_channel_flow_for(channel, chat)
                .is_ok_and(|flow| {
                    flow.and_then(|flow| flow.active_session).as_deref()
                        == Some(expected.id.as_str())
                })
    }
    pub(crate) fn control_reply_send_guard(
        &self,
        core: &exm_core::Core,
        input: &str,
        reply: &str,
    ) -> Option<ReplySendGuard> {
        let (expected, reset) = if self.current(core) {
            (self.original.clone(), false)
        } else {
            if input.trim() != "/reset"
                || !self.matches_reset_reply(core, &self.channel, &self.chat_key, reply)
            {
                return None;
            }
            let receipt = self.reset_reply.lock().ok()?;
            (Some(receipt.as_ref()?.0.clone()), true)
        };
        let store = core.store.clone();
        let channel = self.channel.clone();
        let chat = self.chat_key.clone();
        Some(std::sync::Arc::new(move || {
            let Ok(flow) = store.get_channel_flow_for(&channel, &chat) else {
                return false;
            };
            let bound = flow
                .as_ref()
                .and_then(|flow| flow.active_session.as_deref());
            match &expected {
                Some(expected) => {
                    bound == Some(expected.id.as_str())
                        && if reset {
                            store.check_channel_control_receipt(expected).is_ok()
                        } else {
                            store.check_channel_session(expected).is_ok()
                        }
                }
                None => bound.is_none(),
            }
        }))
    }
    pub(crate) fn ambient_scope(
        &self,
        core: &exm_core::Core,
    ) -> Option<crate::ambient_media::Scope> {
        let original = self.original.as_ref()?;
        let root = self.root.as_ref()?;
        if !self.current(core) {
            return None;
        }
        // 不含展示/活跃时间；不同Store、会话、组快照、项目、分区及继承域绝不共窗。
        let key = serde_json::to_string(&(
            core.store.root(),
            &self.channel,
            &self.chat_key,
            root,
            (
                &original.id,
                &original.created_at,
                &original.group_id,
                original.group_type,
                &original.group_snapshot,
                &original.workspace,
                &original.memory_partition,
                &original.collaboration_id,
                &original.parent_session,
                original.parent_upto,
            ),
        ))
        .ok()?;
        Some(crate::ambient_media::Scope::new(
            key,
            self.control_reply_send_guard(core, "", "")?,
        ))
    }
    fn current(&self, core: &exm_core::Core) -> bool {
        let Ok(flow) = core
            .store
            .get_channel_flow_for(&self.channel, &self.chat_key)
        else {
            return false;
        };
        let bound = flow
            .as_ref()
            .and_then(|flow| flow.active_session.as_deref());
        match &self.original {
            Some(original) => {
                bound == Some(original.id.as_str())
                    && core.check_channel_session(original).is_ok()
                    && self.root.as_ref().is_none_or(|expected| {
                        core.inbound_media_root(original)
                            .is_ok_and(|root| &root == expected)
                    })
            }
            None => bound.is_none(),
        }
    }
    pub(crate) fn matches_input(
        &self,
        core: &exm_core::Core,
        channel: &str,
        chat: &str,
        session: Option<&str>,
    ) -> bool {
        self.channel == channel
            && self.chat_key == chat
            && session.is_none_or(|session| {
                self.original
                    .as_ref()
                    .is_some_and(|original| session == original.id)
            })
            && self.current(core)
    }
}

/// 每次先占满本批剩余额度；只有完整、有界的成功读取才能返还未使用部分。
/// 元数据/响应失败、取消或Drop保留占用，不把未知下载当成零字节反复重试。
pub(crate) struct InboundDownloadPermit<'a> {
    destination: &'a InboundMediaDestination,
    maximum: u64,
}

pub(crate) fn begin_inbound_download<'a>(
    core: &exm_core::Core,
    destination: Option<&'a InboundMediaDestination>,
) -> Option<InboundDownloadPermit<'a>> {
    let destination = destination?;
    destination.root.as_ref()?;
    if !destination.current(core) {
        return None;
    }
    let mut budget = destination.downloads.lock().ok()?;
    let maximum = exm_core::media_delivery::MAX_MEDIA_BYTES.checked_sub(budget.1)?;
    if budget.0 >= 16 || maximum == 0 {
        return None;
    }
    budget.0 += 1;
    budget.1 = exm_core::media_delivery::MAX_MEDIA_BYTES;
    Some(InboundDownloadPermit {
        destination,
        maximum,
    })
}

impl InboundDownloadPermit<'_> {
    pub(crate) fn check_current(&self, core: &exm_core::Core) -> bool {
        self.destination.current(core)
    }
    pub(crate) async fn read(
        self,
        core: &exm_core::Core,
        response: reqwest::Response,
    ) -> Option<Vec<u8>> {
        let bytes = read_inbound_response(response, self.maximum).await?;
        if !self.destination.current(core) {
            return None;
        }
        let mut budget = self.destination.downloads.lock().ok()?;
        budget.1 = budget
            .1
            .checked_sub(self.maximum)?
            .checked_add(bytes.len() as u64)?;
        Some(bytes)
    }
}

pub(crate) async fn download_bound_inbound(
    core: &exm_core::Core,
    destination: Option<&InboundMediaDestination>,
    url: &str,
    token: Option<&str>,
) -> Option<Vec<u8>> {
    let permit = begin_inbound_download(core, destination)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .ok()?;
    let request = client.get(url).timeout(std::time::Duration::from_secs(60));
    let request = if let Some(token) = token {
        request.bearer_auth(token)
    } else {
        request
    };
    permit.read(core, request.send().await.ok()?).await
}

/// 入站暂存写到原会话冻结项目的 `.exmachina/inbox/<channel>/<session>/`。
/// 命中截断指纹也比较完整字节；返回路径不是来源登记或模型/外发授权。
pub(crate) async fn save_inbound_media(
    core: &exm_core::Core,
    destination: Option<&InboundMediaDestination>,
    name: &str,
    bytes: Vec<u8>,
) -> Option<String> {
    let destination = destination?;
    let root = destination.root.as_ref()?.clone();
    if !destination.current(core) {
        return None;
    }
    {
        let mut budget = destination.budget.lock().ok()?;
        let total = budget.1.checked_add(bytes.len() as u64)?;
        if budget.0 >= 16 || total > exm_core::media_delivery::MAX_MEDIA_BYTES {
            return None;
        }
        budget.0 += 1;
        budget.1 = total;
    }
    let channel = destination.channel.clone();
    let session = destination.original.as_ref()?.id.clone();
    let name = name.to_owned();
    let path = tokio::task::spawn_blocking(move || {
        exm_core::media_delivery::persist_bound_inbound_media(
            &root, &channel, &session, &name, &bytes,
        )
    })
    .await
    .ok()?
    .ok()?;
    if !destination.current(core) {
        return None;
    }
    Some(path.display().to_string())
}

pub(crate) async fn read_inbound_response(
    mut response: reqwest::Response,
    limit: u64,
) -> Option<Vec<u8>> {
    if !response.status().is_success()
        || response.content_length().is_some_and(|bytes| bytes > limit)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if (bytes.len() as u64).checked_add(chunk.len() as u64)? > limit {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    (!bytes.is_empty()).then_some(bytes)
}

#[cfg(test)]
#[path = "instruction_command_tests.rs"]
mod instruction_command_tests;

#[cfg(test)]
mod inbound_download_tests {
    use super::*;
    fn rig() -> (
        std::sync::Arc<exm_core::Core>,
        Channel,
        InboundMediaDestination,
        crate::platform::TestDirs,
    ) {
        rig_with_instruction_memory(false)
    }

    pub(super) fn rig_with_instruction_memory(
        instruction_memory: bool,
    ) -> (
        std::sync::Arc<exm_core::Core>,
        Channel,
        InboundMediaDestination,
        crate::platform::TestDirs,
    ) {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("inbound-budget-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let mut cfg = exm_core::config::ExmConfig::load(&root);
        cfg.use_mock = true;
        cfg.memory_enabled = false;
        cfg.experiments.instruction_memory = instruction_memory;
        cfg.mcp_servers.clear();
        cfg.data_dir = root.join("data");
        cfg.agents_dir = root.join("agents");
        cfg.workspace_root = root.join("workspace");
        cfg.memory_md_path = root.join("workspace/MEMORY.md");
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        crate::test_support::seed_registry(&cfg.agents_dir);
        let core = std::sync::Arc::new(exm_core::Core::with_config(cfg).unwrap());
        let channel: Channel = serde_json::from_value(json!({"id":"download-fixture","type":"webhook","createdAt":exm_core::types::now_iso()})).unwrap();
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        let destination = freeze_inbound_media(&core, &channel, "original-chat").unwrap();
        (
            core,
            channel,
            destination,
            crate::platform::TestDirs(vec![root]),
        )
    }
    async fn response(wire: &'static [u8]) -> reqwest::Response {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            socket.write_all(wire).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        reqwest::Client::new()
            .get(format!("http://{address}/attachment"))
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn 入站下载拒绝错误状态_空正文_超大声明及无长度的实际超限正文() {
        for wire in [
            &b"HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail"[..],
            &b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..],
            &b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\nConnection: close\r\n\r\n"[..],
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\n1234\r\n4\r\n5678\r\n0\r\n\r\n"[..],
        ] { assert!(read_inbound_response(response(wire).await, 4).await.is_none()); }
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nsafe";
        assert_eq!(
            read_inbound_response(response(wire).await, 4)
                .await
                .unwrap(),
            b"safe"
        );
    }

    #[tokio::test]
    async fn 下载成功只归还未使用额度_同批累计字节和十六次上限不重置() {
        let (core, channel, destination, _dirs) = rig();
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nsafe";
        // 用剩余8字节驱动真实有界读取，无需分配64MiB夹具。
        destination.downloads.lock().unwrap().1 = exm_core::media_delivery::MAX_MEDIA_BYTES - 8;
        for _ in 0..2 {
            let permit = begin_inbound_download(&core, Some(&destination)).unwrap();
            assert!(
                begin_inbound_download(&core, Some(&destination)).is_none(),
                "在途领取不能超订剩余额度"
            );
            assert_eq!(
                permit.read(&core, response(wire).await).await.unwrap(),
                b"safe"
            );
        }
        assert_eq!(
            *destination.downloads.lock().unwrap(),
            (2, exm_core::media_delivery::MAX_MEDIA_BYTES)
        );
        assert!(begin_inbound_download(&core, Some(&destination)).is_none());
        let count_destination = freeze_inbound_media(&core, &channel, "original-chat").unwrap();
        for _ in 0..16 {
            begin_inbound_download(&core, Some(&count_destination))
                .unwrap()
                .read(&core, response(wire).await)
                .await
                .unwrap();
        }
        assert_eq!(*count_destination.downloads.lock().unwrap(), (16, 64));
        assert!(begin_inbound_download(&core, Some(&count_destination)).is_none());
    }

    #[tokio::test]
    async fn 下载失败或领取后放弃保留整批未知占用_换流后的完整回执也不返还() {
        for mode in ["drop", "failure", "rebind"] {
            let (core, channel, destination, _dirs) = rig();
            let permit = begin_inbound_download(&core, Some(&destination)).unwrap();
            match mode {
                "drop" => {}
                "failure" => {
                    let wire = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail";
                    assert!(permit.read(&core, response(wire).await).await.is_none());
                }
                _ => {
                    let other = core.create_session("new binding").unwrap();
                    core.bind_flow_session(&channel.id, "original-chat", &other.id)
                        .unwrap();
                    assert!(!permit.check_current(&core));
                    let wire =
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nsafe";
                    assert!(permit.read(&core, response(wire).await).await.is_none());
                    assert!(ChannelRun::begin_inbound(
                        &core,
                        &channel,
                        "original-chat",
                        Some(&destination),
                        None,
                        None
                    )
                    .await
                    .is_none());
                    assert_eq!(
                        core.flow_active_session(&channel.id, "original-chat")
                            .as_deref(),
                        Some(other.id.as_str())
                    );
                    assert!(core.store.list_messages(&other.id, 0).unwrap().is_empty());
                }
            }
            assert_eq!(
                *destination.downloads.lock().unwrap(),
                (1, exm_core::media_delivery::MAX_MEDIA_BYTES),
                "{mode}"
            );
            assert!(begin_inbound_download(&core, Some(&destination)).is_none());
        }
    }

    #[tokio::test]
    async fn 分区在下载前冻结_首次入站可接纳_等待后改分区不回写旧值() {
        let (core, mut channel, _previous, _dirs) = rig();
        channel.memory_isolation = true;
        let destination = freeze_inbound_media(&core, &channel, "original-chat").unwrap();
        let frozen = destination.original_session().unwrap();
        assert!(frozen
            .memory_partition
            .as_deref()
            .is_some_and(|partition| partition.starts_with("project-channel-")));
        let (run, _) = ChannelRun::begin_inbound(
            &core,
            &channel,
            "original-chat",
            Some(&destination),
            None,
            None,
        )
        .await
        .unwrap();
        run.check_binding().unwrap();
        assert_eq!(
            run.frozen_session.as_ref().unwrap().memory_partition,
            frozen.memory_partition
        );
        core.store
            .set_session_memory_partition(&frozen.id, None)
            .unwrap();
        let changed = core
            .store
            .get_session(&frozen.id)
            .unwrap()
            .unwrap()
            .memory_partition;
        assert_ne!(changed, frozen.memory_partition);
        assert!(ChannelRun::begin_inbound(
            &core,
            &channel,
            "original-chat",
            Some(&destination),
            None,
            None
        )
        .await
        .is_none());
        assert_eq!(
            core.store
                .get_session(&frozen.id)
                .unwrap()
                .unwrap()
                .memory_partition,
            changed,
            "旧在途输入不能把后来更新的记忆边界写回旧分区"
        );
        assert!(run.check_binding().is_err());
    }

    #[tokio::test]
    async fn 缺冻结输入不能跟随新流_旧会话无项目仍收文本但拒绝下载和保存() {
        let (core, channel, _, _dirs) = rig();
        assert!(
            ChannelRun::begin_inbound(&core, &channel, "never-created", None, None, None)
                .await
                .is_none()
        );
        assert!(core
            .flow_active_session(&channel.id, "never-created")
            .is_none());
        let legacy = core
            .store
            .create_session("legacy original", "single:exmachina")
            .unwrap();
        core.bind_flow_session(&channel.id, "legacy-chat", &legacy.id)
            .unwrap();
        let destination = freeze_inbound_media(&core, &channel, "legacy-chat").unwrap();
        assert!(begin_inbound_download(&core, Some(&destination)).is_none());
        assert!(save_inbound_media(
            &core,
            Some(&destination),
            "rejected.txt",
            b"no project".to_vec()
        )
        .await
        .is_none());
        let (run, _) = ChannelRun::begin_inbound(
            &core,
            &channel,
            "legacy-chat",
            Some(&destination),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(run.session_id, legacy.id);
        run.check_binding().unwrap();
        assert!(run.frozen_session.as_ref().unwrap().workspace.is_none());
        assert!(core
            .store
            .get_session(&legacy.id)
            .unwrap()
            .unwrap()
            .workspace
            .is_none());
        assert!(!core
            .config()
            .workspace_root
            .join(".exmachina/inbox")
            .exists());
        core.store.set_session_archived(&legacy.id, true).unwrap();
        assert!(ChannelRun::begin_inbound(
            &core,
            &channel,
            "legacy-chat",
            Some(&destination),
            None,
            None
        )
        .await
        .is_none());
    }

    #[tokio::test]
    async fn 控制命令冻结未绑定态而不代建会话_后来的新绑定不能接管旧命令() {
        let (core, mut channel, _, _dirs) = rig();
        channel.admins = vec!["fixture-admin".into()];
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        for (chat, text) in [
            ("empty-queue", "/queue later"),
            ("empty-stop", "/stop"),
            ("empty-pair", "/pair invalid"),
            ("empty-instructions", "/instructions list"),
        ] {
            let input = freeze_inbound_input(&core, &channel, chat, text).unwrap();
            assert!(input.original_session().is_none());
            assert!(begin_inbound_download(&core, Some(&input)).is_none());
            let context = InboundCtx {
                text,
                external_id: "fixture-admin",
                display_name: "fixture",
                is_group: false,
                mentioned: true,
                chat_key: chat,
                flow_name: None,
                media: &[],
            };
            assert!(matches!(
                super::super::gate::admit_inbound(&core, &channel, &context, Some(&input)).await,
                GateDecision::Deny(_)
            ));
            assert!(core
                .store
                .get_channel_flow(&exm_core::Core::flow_id(&channel.id, chat))
                .unwrap()
                .is_none());
            let replacement = core.create_session("later command target").unwrap();
            core.bind_flow_session(&channel.id, chat, &replacement.id)
                .unwrap();
            assert!(matches!(
                super::super::gate::admit_inbound(&core, &channel, &context, Some(&input)).await,
                GateDecision::Ignore
            ));
            assert!(exm_core::task_queue::list(&replacement.id).is_empty());
            assert!(core
                .store
                .list_messages(&replacement.id, 10)
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test]
    async fn 未绑定控制命令不认领旧标题_身份闸门覆盖命令直答与旁听() {
        let (core, mut channel, destination, _dirs) = rig();
        channel.group_gate = Some(true);
        let legacy = core
            .create_session(&format!("channel:{}:legacy-title-only", channel.id))
            .unwrap();
        exm_core::task_queue::enqueue_scoped(
            &legacy.id,
            "PRIVATE-LEGACY-TASK",
            "queued",
            "",
            "chat",
            None,
        )
        .unwrap();
        channel.admins = vec!["fixture-admin".into()];
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        let input =
            freeze_inbound_input(&core, &channel, "legacy-title-only", "/queue list").unwrap();
        let context = InboundCtx {
            text: "/queue list",
            external_id: "fixture-admin",
            display_name: "fixture",
            is_group: false,
            mentioned: true,
            chat_key: "legacy-title-only",
            flow_name: None,
            media: &[],
        };
        match super::super::gate::admit_inbound(&core, &channel, &context, Some(&input)).await {
            GateDecision::Deny(text) => {
                assert!(text.contains("还没有会话"));
                assert!(!text.contains("PRIVATE-LEGACY-TASK"));
            }
            _ => panic!("未绑定态只能返回本流尚无会话，不能按旧标题读取其他会话"),
        }
        assert!(core
            .store
            .get_channel_flow(&exm_core::Core::flow_id(&channel.id, "legacy-title-only"))
            .unwrap()
            .is_none());
        let original = destination.original_session().unwrap();
        let mut config = (*core.config()).clone();
        config.identity.identity_required = true;
        core.apply_config(config).unwrap();
        for text in [
            "/queue forbidden-task",
            "/queue list",
            "/plan start forbidden-plan",
            "/goal",
            "/context",
            "/learn",
        ] {
            let context = InboundCtx {
                text,
                external_id: "unpaired",
                display_name: "unpaired",
                is_group: false,
                mentioned: true,
                chat_key: "original-chat",
                flow_name: None,
                media: &[],
            };
            match super::super::gate::admit_inbound(&core, &channel, &context, Some(&destination))
                .await
            {
                GateDecision::Deny(text) => {
                    assert!(text.contains("/pair"), "命令不能绕过身份闸门：{text}")
                }
                _ => panic!("未配对的命令必须拒绝"),
            }
        }
        let ambient = InboundCtx {
            text: "unpaired ambient",
            external_id: "unpaired",
            display_name: "unpaired",
            is_group: true,
            mentioned: false,
            chat_key: "original-chat",
            flow_name: None,
            media: &[],
        };
        assert!(matches!(
            super::super::gate::admit_inbound(&core, &channel, &ambient, Some(&destination)).await,
            GateDecision::Ignore
        ));
        assert!(core
            .store
            .list_messages(&original.id, 10)
            .unwrap()
            .is_empty());
        assert!(exm_core::task_queue::list(&original.id).is_empty());
        assert!(!exm_core::plan::is_plan_mode(&original.id));
        // 配对兑换仍可在完全未绑定的流中执行，不为兑换创建聊天会话。
        let code = core.issue_pairing_code("fixture", None, 600).unwrap();
        let text = format!("/pair {}", code.code);
        let input = freeze_inbound_input(&core, &channel, "pair-only", &text).unwrap();
        let context = InboundCtx {
            text: &text,
            chat_key: "pair-only",
            ..ambient
        };
        assert!(matches!(
            super::super::gate::admit_inbound(&core, &channel, &context, Some(&input)).await,
            GateDecision::Deny(_)
        ));
        assert!(core.identity_of(&channel.id, "unpaired").is_some());
        assert!(core
            .store
            .get_channel_flow(&exm_core::Core::flow_id(&channel.id, "pair-only"))
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn 快捷裁决未绑定不代建_前缀只匹配原会话_换绑和缺发送者均拒绝() {
        let (core, channel, input, _dirs) = rig();
        let original = input.original_session().unwrap();
        for text in ["plan:yes", "plan:no", "ok:shared", "no:shared"] {
            let empty = freeze_inbound_input(&core, &channel, "unbound-quick", text).unwrap();
            assert!(empty.original_session().is_none());
            let output = quick_directive_inbound(
                &core,
                &channel,
                "unbound-quick",
                Some(&empty),
                Some("owner"),
                text,
            )
            .await
            .unwrap();
            assert!(output.contains("未绑定"));
            assert!(core
                .store
                .get_channel_flow(&exm_core::Core::flow_id(&channel.id, "unbound-quick"))
                .unwrap()
                .is_none());
        }
        let other = core.create_session("private other approval").unwrap();
        let pending = |id: &str, session: &str| exm_core::types::ApprovalRequest {
            id: id.into(),
            session_id: session.into(),
            node_id: None,
            agent_id: "fixture".into(),
            command: "private command".into(),
            status: "pending".into(),
            result: None,
            created_at: exm_core::types::now_iso(),
            decided_at: None,
            origin_user: Some("owner".into()),
            origin_role: None,
            meta_json: None,
        };
        core.store
            .add_approval(&pending("shared-original", &original.id))
            .unwrap();
        core.store
            .add_approval(&pending("shared-private-other", &other.id))
            .unwrap();
        let output = quick_directive_inbound(
            &core,
            &channel,
            "original-chat",
            Some(&input),
            Some("owner"),
            "no:shared",
        )
        .await
        .unwrap();
        assert!(output.contains("shared-original"));
        assert!(!output.contains("shared-private-other"));
        assert_eq!(
            core.approval_get("shared-original")
                .unwrap()
                .unwrap()
                .status,
            "denied"
        );
        assert_eq!(
            core.approval_get("shared-private-other")
                .unwrap()
                .unwrap()
                .status,
            "pending"
        );
        let item = exm_core::plan::to_plan_item(
            exm_core::types::ToolName::Filesystem,
            &json!({"op":"write","path":"not-written.txt","content":"private"}),
        );
        exm_core::plan::push_item(&original.id, item);
        let output = quick_directive_inbound(
            &core,
            &channel,
            "original-chat",
            Some(&input),
            None,
            "plan:yes",
        )
        .await
        .unwrap();
        assert!(output.contains("发送者"));
        assert_eq!(core.plan_list(&original.id).len(), 1);
        core.bind_flow_session(&channel.id, "original-chat", &other.id)
            .unwrap();
        let output = quick_directive_inbound(
            &core,
            &channel,
            "original-chat",
            Some(&input),
            Some("owner"),
            "no:shared-private-other",
        )
        .await
        .unwrap();
        assert!(output.contains("不可核验"));
        assert!(!output.contains("shared-private-other"));
        assert_eq!(
            core.approval_get("shared-private-other")
                .unwrap()
                .unwrap()
                .status,
            "pending"
        );
        assert_eq!(core.plan_list(&original.id).len(), 1);
        exm_core::plan::approve(&original.id);
    }

    #[test]
    fn 重置换绑_cas拒绝迟到旧绑定与流损坏_不覆盖后来会话() {
        let (core, channel, input, _dirs) = rig();
        let original = input.original_session().unwrap();
        let replacement = core.create_session("later binding").unwrap();
        let candidate = core.create_session("reset candidate").unwrap();
        core.bind_flow_session(&channel.id, "original-chat", &replacement.id)
            .unwrap();
        assert!(core
            .bind_flow_session_named_checked(
                &channel.id,
                "original-chat",
                &candidate.id,
                Some(&original.id),
                None,
                None
            )
            .is_err());
        assert!(core
            .bind_flow_session_named_checked(
                &channel.id,
                "original-chat",
                &candidate.id,
                None,
                None,
                None
            )
            .is_err());
        assert_eq!(
            core.flow_active_session(&channel.id, "original-chat")
                .as_deref(),
            Some(replacement.id.as_str())
        );
        let db = exm_core::fsdb::FsDb::open(core.store.root()).unwrap();
        db.put(
            "channel_flows",
            &exm_core::Core::flow_id(&channel.id, "corrupt-cas"),
            &json!({"invalid":"retained"}),
        )
        .unwrap();
        assert!(core
            .bind_flow_session_named_checked(
                &channel.id,
                "corrupt-cas",
                &candidate.id,
                None,
                None,
                None
            )
            .is_err());
        assert_eq!(
            db.get::<serde_json::Value>(
                "channel_flows",
                &exm_core::Core::flow_id(&channel.id, "corrupt-cas")
            )
            .unwrap()
            .unwrap(),
            json!({"invalid":"retained"})
        );
    }

    #[tokio::test]
    async fn 学习候选通道列表及裁决只限原会话_空绑定与坏账本不回退全局() {
        let (core, mut channel, input, _dirs) = rig();
        let original = input.original_session().unwrap();
        channel.admins.push("owner".into());
        save_channels(&core, std::slice::from_ref(&channel)).unwrap();
        let other = core.create_session("private learning source").unwrap();
        let candidate = |session: &str, title: &str| {
            core.store
                .add_message_full(
                    session,
                    exm_core::types::MessageRole::Orchestrator,
                    None,
                    vec![],
                    None,
                    vec![exm_core::round_trace::ToolCallRecord {
                        call_id: "learning-source-receipt".into(),
                        agent_id: "fixture".into(),
                        tool: "read".into(),
                        args: json!({"path":"README.md"}),
                        ok: true,
                        duration_ms: 1,
                        summary: String::new(),
                    }],
                    vec![],
                )
                .unwrap();
            core.learning_submit(&exm_core::learning_candidates::CandidateDraft {
                target: "memory",
                target_id: None,
                title,
                content: "private candidate contents",
                scope: "group",
                triggers: &["fixture".into()],
                source_session: session,
                source_goal: "fixture",
                evidence: &[(
                    exm_core::learning_candidates::CandidateEvidenceKind::ToolReceipt,
                    "learning-source-receipt".into(),
                )],
            })
            .unwrap()
        };
        let mine = candidate(&original.id, "original visible title");
        let theirs = candidate(&other.id, "private other title");
        let unbound =
            freeze_inbound_input(&core, &channel, "unbound-learning", "/learn list").unwrap();
        for (chat, text, frozen) in [
            ("original-chat", "/learn list".to_string(), &input),
            ("unbound-learning", "/learn list".to_string(), &unbound),
            (
                "original-chat",
                format!("/learn reject {} not allowed", theirs.id),
                &input,
            ),
        ] {
            let context = InboundCtx {
                text: &text,
                external_id: "owner",
                display_name: "owner",
                is_group: false,
                mentioned: true,
                chat_key: chat,
                flow_name: None,
                media: &[],
            };
            let GateDecision::Deny(output) =
                admit_inbound(&core, &channel, &context, Some(frozen)).await
            else {
                panic!("学习命令必须产生控制回执");
            };
            assert!(!output.contains("private other title"));
            assert!(!output.contains("private candidate contents"));
            if chat == "unbound-learning" {
                assert!(output.contains("未绑定"));
            } else if text == "/learn list" {
                assert!(output.contains("original visible title"));
                assert!(output.contains("1 项"));
            } else {
                assert!(output.contains("没有可裁决"));
            }
        }
        assert!(core
            .store
            .get_channel_flow(&exm_core::Core::flow_id(&channel.id, "unbound-learning"))
            .unwrap()
            .is_none());
        assert_eq!(
            core.learning_candidates(None)
                .unwrap()
                .iter()
                .find(|candidate| candidate.id == theirs.id)
                .unwrap()
                .status,
            "pending"
        );
        let db = exm_core::fsdb::FsDb::open(core.store.root()).unwrap();
        db.append_line("learning_candidates", "all", &json!({"broken":"retained"}))
            .unwrap();
        assert!(core
            .learning_candidates_in_session(&original, None)
            .is_err());
        assert!(core
            .learning_decide_in_session(&original, &mine.id, false, "owner", None, &|| Ok(()))
            .is_err());
    }

    #[tokio::test]
    async fn 状态直答冻结原对象_换绑后不查询后来会话_重置例外只给控制回执() {
        let (core, mut channel, input, _dirs) = rig();
        let original = input.original_session().unwrap();
        channel.group = Some("future-only-config-target".into());
        let output = crate::channel_util::builtin_command_inbound(
            &core,
            &channel,
            "original-chat",
            "/status",
            Some(&input),
        )
        .await
        .unwrap();
        assert!(output.contains(&original.group_id));
        assert!(!output.contains("future-only-config-target"));
        let later = core.create_session("later private status").unwrap();
        core.bind_flow_session(&channel.id, "original-chat", &later.id)
            .unwrap();
        let output = crate::channel_util::builtin_command_inbound(
            &core,
            &channel,
            "original-chat",
            "/status",
            Some(&input),
        )
        .await
        .unwrap();
        assert!(output.contains("不可核验"));
        assert!(!output.contains(&later.id));
        assert!(!crate::channel_util::inbound_reply_current(
            &core,
            &channel.id,
            "original-chat",
            Some(&input),
            "/status",
            &output
        ));
        assert!(!crate::channel_util::inbound_reply_current(
            &core,
            &channel.id,
            "original-chat",
            Some(&input),
            "/reset",
            "not a reset receipt"
        ));
        assert!(!crate::channel_util::inbound_reply_current(
            &core,
            &channel.id,
            "original-chat",
            None,
            "/reset",
            "not a reset receipt"
        ));
    }

    #[tokio::test]
    async fn 重置回执只跨过本次换绑_不授权其他正文材料或后来的目的地() {
        for initially_bound in [true, false] {
            let (core, mut channel, input, _dirs) = rig();
            channel.admins.push("owner".into());
            save_channels(&core, std::slice::from_ref(&channel)).unwrap();
            let unbound = freeze_inbound_input(&core, &channel, "reset-empty", "/reset").unwrap();
            let (chat, frozen) = if initially_bound {
                ("original-chat", &input)
            } else {
                ("reset-empty", &unbound)
            };
            let original = frozen.original_session();
            let context = InboundCtx {
                text: "/reset",
                external_id: "owner",
                display_name: "owner",
                is_group: false,
                mentioned: true,
                chat_key: chat,
                flow_name: None,
                media: &[],
            };
            let GateDecision::Deny(output) =
                admit_inbound(&core, &channel, &context, Some(frozen)).await
            else {
                panic!("本次重置应返回确切控制回执");
            };
            assert!(output.contains("已重置"));
            let next = core.flow_active_session(&channel.id, chat).unwrap();
            if let Some(original) = original {
                assert_ne!(next, original.id);
                assert!(core
                    .store
                    .get_session(&original.id)
                    .unwrap()
                    .unwrap()
                    .archived_at
                    .is_some());
                let current = core.store.get_session(&next).unwrap().unwrap();
                assert_eq!(current.group_id, original.group_id);
                assert_eq!(current.workspace, original.workspace);
            }
            assert!(!frozen.matches_input(&core, &channel.id, chat, None));
            assert!(begin_inbound_download(&core, Some(frozen)).is_none());
            let current = |command, reply| {
                crate::channel_util::inbound_reply_current(
                    &core,
                    &channel.id,
                    chat,
                    Some(frozen),
                    command,
                    reply,
                )
            };
            assert!(current("/reset", &output));
            assert!(!current("/reset", "PRIVATE-OLD-RESULT"));
            assert!(!current("/status", &output));
            let later = core.create_session("later replacement").unwrap();
            core.bind_flow_session(&channel.id, chat, &later.id)
                .unwrap();
            assert!(
                !current("/reset", &output),
                "本次重置回执不能跨过第二次换绑"
            );
            assert!(core.store.list_messages(&later.id, 10).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn 迟到控制输入重读管理员账号及白名单_新默认目标不改原会话() {
        for change in [
            "admin",
            "disable",
            "remove",
            "account",
            "whitelist",
            "corrupt",
        ] {
            let (core, mut channel, input, _dirs) = rig();
            let original = input.original_session().unwrap();
            channel.admins.push("original-owner".into());
            save_channels(&core, std::slice::from_ref(&channel)).unwrap();
            let actor =
                inbound_actor_guard(&core, &channel, "original-chat", "original-owner").unwrap();
            assert!(actor());
            let mut later = channel.clone();
            match change {
                "admin" => later.admins.clear(),
                "disable" => later.enabled = false,
                "account" => later.account = Some("different-platform-account".into()),
                "whitelist" => later.allowed_chats = vec!["different-chat".into()],
                _ => {}
            }
            match change {
                "remove" => save_channels(&core, &[]).unwrap(),
                "corrupt" => std::fs::write(
                    super::super::super::channels::channels_path(&core),
                    b"not-json",
                )
                .unwrap(),
                _ => save_channels(&core, &[later]).unwrap(),
            }
            assert!(!actor(), "{change}使原权限的异步发送凭证失效");
            let context = InboundCtx {
                text: "/reset",
                external_id: "original-owner",
                display_name: "original-owner",
                is_group: false,
                mentioned: true,
                chat_key: "original-chat",
                flow_name: None,
                media: &[],
            };
            assert!(
                !matches!(admit_inbound(&core, &channel, &context, Some(&input)).await,
                GateDecision::Deny(reply) if reply.contains("已重置"))
            );
            assert!(core
                .store
                .get_session(&original.id)
                .unwrap()
                .unwrap()
                .archived_at
                .is_none());
            assert_eq!(
                core.flow_active_session(&channel.id, "original-chat")
                    .as_deref(),
                Some(original.id.as_str())
            );
        }
    }

    #[tokio::test]
    async fn 原生发送队列显式继承发言凭证_新回帖接管和abort均关闭旧凭证() {
        let (core, channel, input, _dirs) = rig();
        let (run, _) =
            ChannelRun::begin_inbound(&core, &channel, "original-chat", Some(&input), None, None)
                .await
                .unwrap();
        let (events, receiver) = tokio::sync::broadcast::channel(8);
        let (published, guard_received) = tokio::sync::oneshot::channel();
        let published = std::sync::Arc::new(std::sync::Mutex::new(Some(published)));
        let first = spawn_reply(
            &run,
            receiver,
            3500,
            move |_| {
                let published = published.clone();
                async move {
                    let guard = current_reply_send_guard().expect("原生产任务携带发言凭证");
                    if let Some(published) = published.lock().unwrap().take() {
                        let _ = published.send(guard);
                    }
                    std::future::pending::<()>().await;
                }
            },
            |_| async { false },
        );
        events
            .send(CoreEvent {
                kind: "run.finished".into(),
                session_id: run.session_id.clone(),
                payload: json!({"statements":[{"text":"original reply"}]}),
            })
            .unwrap();
        let guard = tokio::time::timeout(std::time::Duration::from_secs(2), guard_received)
            .await
            .unwrap()
            .unwrap();
        assert!(guard());
        let (_next_events, receiver) = tokio::sync::broadcast::channel(8);
        let second = spawn_reply(&run, receiver, 3500, |_| async {}, |_| async { false });
        let next_sequence = reply_ledger().lock().get(&run.session_id).copied().unwrap();
        assert!(!guard(), "跨task发送者必须重查最新发言权，不能只核会话绑定");
        first.abort();
        let _ = first.await;
        assert_eq!(
            reply_ledger().lock().get(&run.session_id).copied(),
            Some(next_sequence),
            "旧任务Drop不清除新发言人"
        );
        second.abort();
        let _ = second.await;
        assert!(!reply_ledger().lock().contains_key(&run.session_id));
        assert!(!guard());
    }

    #[test]
    fn 旁听窗口冻结原私域_换绑改分区归档退役不把旧材料交给新输入() {
        for change in ["rebind", "partition", "archive", "retire"] {
            let (core, channel, input, _dirs) = rig();
            let original = input.original_session().unwrap();
            let old_scope = input.ambient_scope(&core).unwrap();
            crate::ambient_media::push(
                &old_scope,
                vec![("image".into(), "/private/old.png".into(), "old.png".into())],
            );
            match change {
                "rebind" => {
                    let next = core
                        .create_session_for_target_in(
                            "later input",
                            &original.group_id,
                            original.workspace.clone(),
                        )
                        .unwrap();
                    core.bind_flow_session(&channel.id, "original-chat", &next.id)
                        .unwrap();
                }
                "partition" => core
                    .store
                    .set_session_memory_partition(&original.id, Some("different-private-partition"))
                    .unwrap(),
                "archive" => core.store.set_session_archived(&original.id, true).unwrap(),
                _ => {
                    let db = exm_core::fsdb::FsDb::open(core.store.root()).unwrap();
                    db.put("session_media_retired", &original.id, &true)
                        .unwrap();
                }
            }
            assert!(
                crate::ambient_media::take(&old_scope).is_empty(),
                "{change}后旧消费者无权取窗"
            );
            let bound = core
                .flow_active_session(&channel.id, "original-chat")
                .unwrap();
            let next = freeze_session_inbound_media(&core, &channel, "original-chat", &bound);
            if let Some(scope) = next.as_ref().and_then(|input| input.ambient_scope(&core)) {
                assert!(
                    crate::ambient_media::take(&scope).is_empty(),
                    "{change}后的新快照不能继承旧窗"
                );
                crate::ambient_media::push(
                    &scope,
                    vec![("image".into(), "/current/new.png".into(), "new.png".into())],
                );
                let items = crate::ambient_media::take(&scope);
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].2, "new.png");
            } else {
                assert!(matches!(change, "archive" | "retire"));
            }
        }
    }

    #[test]
    fn 重置等锁后失权不归档原会话_未绑定候选不能按旧标题被普通输入认领() {
        let (core, channel, input, _dirs) = rig();
        let original = input.original_session().unwrap();
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let result = core.reset_channel_flow_session_guarded(
            &channel.id,
            "failed-empty-reset",
            None,
            Some(&original.group_id),
            None,
            false,
            &|| {
                anyhow::ensure!(
                    checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0,
                    "本次控制权已撤回"
                );
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(core
            .store
            .get_channel_flow(&exm_core::Core::flow_id(&channel.id, "failed-empty-reset"))
            .unwrap()
            .is_none());
        let candidates: Vec<_> = core
            .store
            .list_sessions()
            .unwrap()
            .into_iter()
            .filter(|session| session.title.contains("failed-empty-reset:reset:"))
            .collect();
        assert_eq!(candidates.len(), 1);
        let later = freeze_inbound_input(
            &core,
            &channel,
            "failed-empty-reset",
            "fresh ordinary input",
        )
        .unwrap();
        assert_ne!(later.original_session().unwrap().id, candidates[0].id);
        assert!(core
            .store
            .get_session(&original.id)
            .unwrap()
            .unwrap()
            .archived_at
            .is_none());
    }

    #[test]
    fn 重置失败回执限定原归档快照_恢复改私域退役和再次换绑均使其失效() {
        for change in ["restore", "partition", "retire", "rebind"] {
            let (core, channel, input, _dirs) = rig();
            let original = input.original_session().unwrap();
            let checks = std::sync::atomic::AtomicUsize::new(0);
            assert!(core
                .reset_channel_flow_session_guarded(
                    &channel.id,
                    "original-chat",
                    Some(&original),
                    None,
                    None,
                    false,
                    &|| {
                        anyhow::ensure!(
                            checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3,
                            "归档后控制权已撤回"
                        );
                        Ok(())
                    }
                )
                .is_err());
            let archived = core.store.get_session(&original.id).unwrap().unwrap();
            assert!(archived.archived_at.is_some());
            assert!(
                core.check_channel_session(&archived).is_err(),
                "控制回执快照不能恢复执行权"
            );
            let reply = "重置未确认完成；请在控制台核验。";
            input.retain_failed_reset_reply(&core, reply);
            assert!(input.matches_reset_reply(&core, &channel.id, "original-chat", reply));
            assert!(!input.matches_reset_reply(&core, &channel.id, "other-chat", reply));
            match change {
                "restore" => core
                    .store
                    .set_session_archived(&original.id, false)
                    .unwrap(),
                "partition" => core
                    .store
                    .set_session_memory_partition(&original.id, Some("later-private-boundary"))
                    .unwrap(),
                "retire" => {
                    let db = exm_core::fsdb::FsDb::open(core.store.root()).unwrap();
                    db.put("session_media_retired", &original.id, &true)
                        .unwrap();
                }
                _ => {
                    let replacement = core.create_session("later binding").unwrap();
                    core.bind_flow_session(&channel.id, "original-chat", &replacement.id)
                        .unwrap();
                }
            }
            assert!(
                !input.matches_reset_reply(&core, &channel.id, "original-chat", reply),
                "{change}必须重新关闭回执例外"
            );
        }
    }

    #[test]
    fn 入站分区同步是原快照_cas_改归属归档与后来分区都不可被覆盖() {
        for change in ["partition", "workspace", "group", "archive"] {
            let (core, channel, destination, _dirs) = rig();
            let original = destination.original_session().unwrap();
            let mut changed = core.store.get_session(&original.id).unwrap().unwrap();
            match change {
                "partition" => {
                    changed.memory_partition = Some("newer-private-boundary".into());
                }
                "workspace" => {
                    changed.workspace = Some("/different-project".into());
                }
                "group" => {
                    changed.group_id = "different-subject".into();
                }
                _ => {
                    changed.archived_at = Some(exm_core::types::now_iso());
                }
            }
            core.store.insert_session(&changed).unwrap();
            assert!(core
                .store
                .set_session_memory_partition_checked(
                    &original,
                    channel.memory_partition(&original.group_id).as_deref()
                )
                .is_err());
            let retained = core.store.get_session(&original.id).unwrap().unwrap();
            assert_eq!(retained.memory_partition, changed.memory_partition);
            assert_eq!(retained.workspace, changed.workspace);
            assert_eq!(retained.group_id, changed.group_id);
            assert_eq!(retained.archived_at, changed.archived_at);
        }
    }

    #[tokio::test]
    async fn 旧控制命令和旁听不迁移到新流_流文档读取失败也不冒充未绑定() {
        let (core, mut channel, original, _dirs) = rig();
        channel.admins = vec!["fixture-admin".into()];
        let previous = original.original_session().unwrap();
        let replacement = core.create_session("different flow root").unwrap();
        core.bind_flow_session(&channel.id, "original-chat", &replacement.id)
            .unwrap();
        for text in ["/queue do-not-move", "old ambient input"] {
            let context = InboundCtx {
                text,
                external_id: "fixture-admin",
                display_name: "fixture",
                is_group: true,
                mentioned: false,
                chat_key: "original-chat",
                flow_name: None,
                media: &[],
            };
            assert!(matches!(
                super::super::gate::admit_inbound(&core, &channel, &context, Some(&original)).await,
                GateDecision::Ignore
            ));
        }
        for session in [&previous.id, &replacement.id] {
            assert!(exm_core::task_queue::list(session).is_empty());
            assert!(core.store.list_messages(session, 10).unwrap().is_empty());
        }
        let input = freeze_inbound_input(
            &core,
            &channel,
            "unbound-before-corruption",
            "/queue no-fallback",
        )
        .unwrap();
        let db = exm_core::fsdb::FsDb::open(core.store.root()).unwrap();
        db.put(
            "channel_flows",
            &exm_core::Core::flow_id(&channel.id, "unbound-before-corruption"),
            &json!({"invalid":"retained evidence"}),
        )
        .unwrap();
        assert!(!input.matches_input(&core, &channel.id, "unbound-before-corruption", None));
        assert!(freeze_inbound_input(
            &core,
            &channel,
            "unbound-before-corruption",
            "/queue no-fallback"
        )
        .is_none());
    }

    #[tokio::test]
    async fn 原流在第一段等待期间换绑_不继续发送余段或截断提示() {
        for repeats in [6, 100] {
            let (core, channel, destination, _dirs) = rig();
            let (run, receiver) = ChannelRun::begin_inbound(
                &core,
                &channel,
                "original-chat",
                Some(&destination),
                None,
                None,
            )
            .await
            .unwrap();
            let other = core.create_session("new binding").unwrap();
            let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let messages = sent.clone();
            let bound_core = core.clone();
            let channel_id = channel.id.clone();
            run.round_done
                .store(true, std::sync::atomic::Ordering::Release);
            let task = spawn_reply(
                &run,
                receiver,
                60,
                move |text| {
                    let messages = messages.clone();
                    let core = bound_core.clone();
                    let channel = channel_id.clone();
                    let other = other.id.clone();
                    async move {
                        messages.lock().unwrap().push(text);
                        core.bind_flow_session(&channel, "original-chat", &other)
                            .unwrap();
                    }
                },
                |_| async { panic!("不得调用无owner的旧上传闭包") },
            );
            core.events.send(CoreEvent { kind: "run.finished".into(), session_id: run.session_id.clone(),
                payload: json!({"statements":[{"tag":"报告","text":"正文分段与原绑定复核。".repeat(repeats)}]}) }).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sent.lock().unwrap().len(),
                1,
                "换流后不得发送后续段或截断提示"
            );
        }
    }
}

/// 入站媒体注入会话：图片走多模态暂存（data URL），文件/语音注入路径说明。
/// 追加到消息文本后由模型一并感知。返回注入说明文本。
/// 同时把附件元数据（工作区相对路径）登记进会话暂存，随本轮 user 消息落库
/// （im-inbound-attach）——WebUI 聊天流据此渲染缩略图/下载卡片。
pub(crate) fn stage_inbound_media(
    core: &exm_core::Core,
    session_id: &str,
    saved: &[(String, String, String)], // (kind, 绝对路径, 文件名)
) -> String {
    let mut notes = String::new();
    let mut rels: Vec<exm_core::types::InboundAttachment> = Vec::new();
    let mut remaining = exm_core::media_delivery::MAX_MEDIA_BYTES;
    for (kind, path, name) in saved.iter().take(16) {
        if kind == "unavailable" {
            notes.push_str(&format!("\n（附件 {name} 未接收：原会话/冻结项目、下载或批次边界未通过；未读取、转写、注入或生成预览引用）"));
            continue;
        }
        let (artifact, bytes) = match core.prepare_inbound_media(
            session_id,
            std::path::Path::new(path),
            kind,
        ) {
            Ok(result) if result.0.bytes <= remaining => result,
            _ => {
                notes.push_str(&format!("\n（附件 {name} 读取失败：原会话归属、格式或有界字节检查未通过；未注入模型或生成预览引用）"));
                continue;
            }
        };
        remaining -= artifact.bytes;
        rels.push(exm_core::types::InboundAttachment {
            kind: kind.clone(),
            path: artifact.path.clone(),
            name: name.clone(),
            source_session: Some(session_id.into()),
        });
        match kind.as_str() {
            "image" => {
                use base64::Engine as _;
                let data = format!(
                    "data:{};base64,{}",
                    artifact.mime_type,
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                );
                exm_core::image_stash::stage(session_id, vec![data]);
                // Keep the existing neutral user annotation, not a claim of
                // model observation, external disclosure or user acceptance.
                notes.push_str(&format!("\n（附图 {name}）"));
            }
            "voice" => {
                notes.push_str(&format!("\n（语音 {name}：{}）", artifact.path));
            }
            _ => {
                notes.push_str(&format!("\n（附件 {name}：{}）", artifact.path));
            }
        }
    }
    if saved.len() > 16 {
        notes.push_str("\n（入站附件超过16项；超出部分未读取、注入或生成预览引用）");
    }
    if !rels.is_empty() {
        exm_core::inbox_stash::stage(session_id, rels);
    }
    notes
}

#[cfg(test)]
#[path = "context_pruning_command_tests.rs"]
mod context_pruning_command_tests;
