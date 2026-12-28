//! OneBot 11 平台适配器（napcat.rs）：适配 NapCat / Lagrange 等_onebot11_ 实现。
//! 接法：正向 WebSocket —— 连接 OneBot 实现的 WS 服务端（config.url，可选 config.token 访问令牌），
//! 收 `post_type=message` 事件 → 绑定组内执行 → `send_group_msg` / `send_private_msg` 回复。
//! 监督循环每 5 秒对账：新增账号拉起连接，删除/停用/地址或令牌变更的账号回收任务。
//!
//! 收发解耦：入站读取不阻塞（消息处理全部 spawn），动作经 mpsc 通道交给专职写任务，
//! 避免长运行期间无法应答 WS 层 Ping 被服务端断开。

use crate::ambient_media;
use crate::channel_util::{
    builtin_command_inbound as builtin_command, first_seen, media_placeholder,
};
use crate::platform::{
    admit_inbound, report_status, spawn_reply, Channel, ChannelRun, GateDecision, InboundCtx,
    MediaItem,
};
use exm_core::Core;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

struct Conn {
    handle: JoinHandle<()>,
    /// 连接指纹（url+token）：变更即重连
    fingerprint: String,
}

/// 本机发送队列项，不序列化guard；入队不是发送成功，过期或失权不重放。
struct OutboundAction {
    wire: serde_json::Value,
    guard: Option<crate::platform::ReplySendGuard>,
    deadline: tokio::time::Instant,
    accepted: Option<tokio::sync::oneshot::Sender<bool>>,
}

impl OutboundAction {
    fn observation(wire: serde_json::Value) -> Self {
        Self {
            wire,
            guard: None,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(8),
            accepted: None,
        }
    }
    fn current(&self) -> bool {
        tokio::time::Instant::now() < self.deadline
            && self
                .accepted
                .as_ref()
                .is_none_or(|receipt| !receipt.is_closed())
            && match &self.guard {
                Some(guard) => guard(),
                None => {
                    self.wire.get("action").and_then(|action| action.as_str())
                        == Some("get_login_info")
                }
            }
    }
}

struct AbortTask(JoinHandle<()>);
impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn dispatch_action<S>(write: &mut S, mut action: OutboundAction) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
{
    if !action.current() {
        if let Some(accepted) = action.accepted.take() {
            let _ = accepted.send(false);
        }
        return true;
    }
    // 等到sink真正可领取帧后再核权，避免在mpsc或WS背压期间沿用旧检查。
    let ready = tokio::time::timeout_at(
        action.deadline,
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *write).poll_ready(cx)),
    )
    .await;
    let Ok(Ok(())) = ready else {
        return false;
    };
    if !action.current() {
        if let Some(accepted) = action.accepted.take() {
            let _ = accepted.send(false);
        }
        return true;
    }
    if std::pin::Pin::new(&mut *write)
        .start_send(Message::text(action.wire.to_string()))
        .is_err()
    {
        return false;
    }
    // start_send之后即可能有外部效果；flush失败/超时不换连接重试这一帧。
    let flushed = matches!(
        tokio::time::timeout_at(action.deadline, write.flush()).await,
        Ok(Ok(()))
    );
    if let Some(accepted) = action.accepted.take() {
        let _ = accepted.send(flushed);
    }
    flushed
}

async fn enqueue_action(
    tx: &mpsc::UnboundedSender<OutboundAction>,
    wire: serde_json::Value,
    guard: crate::platform::ReplySendGuard,
) -> bool {
    if !guard() {
        return false;
    }
    let (accepted, receipt) = tokio::sync::oneshot::channel();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    if tx
        .send(OutboundAction {
            wire,
            guard: Some(guard),
            deadline,
            accepted: Some(accepted),
        })
        .is_err()
    {
        return false;
    }
    // 等待的是有界的本机传输回执，不把入队当OneBot远端确认或媒体交付证明。
    matches!(
        tokio::time::timeout_at(deadline, receipt).await,
        Ok(Ok(true))
    )
}

fn conns() -> &'static Mutex<HashMap<String, Conn>> {
    static CONNS: OnceLock<Mutex<HashMap<String, Conn>>> = OnceLock::new();
    CONNS.get_or_init(|| Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------- API 调用通道
// OneBot 11 正向 WS 复用事件连接发 API 请求（action + echo）→ 回包按 echo 匹配。
// 用途：引用消息回查（get_msg）、群文件下载 URL（get_group_file_url）等——
// 适配器此前只发不收 API 回包（echo 非自检一律忽略），需要回包的能力全部缺位。

/// 每连接的 API 回包等待表：echo → 回包投递口。写入方是 WS 读循环
///（on_text 识别带 echo 的回包），读取方是 api_call 的调用任务。
struct ApiWaiter {
    channel: String,
    result: mpsc::UnboundedSender<serde_json::Value>,
}
fn api_waiters() -> &'static Mutex<HashMap<String, ApiWaiter>> {
    static W: OnceLock<Mutex<HashMap<String, ApiWaiter>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ApiWaiterLease {
    echo: String,
    live: Arc<std::sync::atomic::AtomicBool>,
}
impl Drop for ApiWaiterLease {
    fn drop(&mut self) {
        self.live.store(false, std::sync::atomic::Ordering::Release);
        api_waiters().lock().remove(&self.echo);
    }
}

/// echo 序号（api_call 生成唯一 echo，避免并发调用互串）
fn api_echo_seq() -> &'static std::sync::atomic::AtomicU64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    &N
}

/// 向指定连接发一条 OneBot API 并等待回包（超时 None）。
/// 连接不在线 / 发送失败同样 None——调用方按「能力不可用」降级，不阻塞消息主链。
pub(crate) async fn api_call_checked(
    ch_id: &str,
    action: &str,
    params: serde_json::Value,
    guard: crate::platform::ReplySendGuard,
) -> Option<serde_json::Value> {
    if !guard()
        || !matches!(
            action,
            "get_msg"
                | "get_group_member_info"
                | "get_group_file_url"
                | "get_group_root_files"
                | "get_group_files_by_folder"
        )
    {
        return None;
    }
    let echo = format!(
        "exm-api-{}",
        api_echo_seq().fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    api_waiters().lock().insert(
        echo.clone(),
        ApiWaiter {
            channel: ch_id.into(),
            result: tx,
        },
    );
    let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let _waiter = ApiWaiterLease {
        echo: echo.clone(),
        live: live.clone(),
    };
    let guard: crate::platform::ReplySendGuard =
        Arc::new(move || live.load(std::sync::atomic::Ordering::Acquire) && guard());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    let sent = {
        let guards = conns().lock();
        guards.get(ch_id).map(|_| ()).is_some()
    };
    // 动作要经该连接的写通道发出：写通道随事件任务存续，这里经 action_tx 全局表投递。
    // （tx 保存在 conns 之外：napcat.rs 用静态表收当前各连接的动作发送端。）
    let ok = if sent {
        action_tx(ch_id)
            .and_then(|tx| {
                tx.send(OutboundAction {
                    wire: serde_json::json!({
                        "action": action,
                        "params": params,
                        "echo": echo,
                    }),
                    guard: Some(guard.clone()),
                    deadline,
                    accepted: None,
                })
                .ok()
            })
            .is_some()
    } else {
        false
    };
    if !ok {
        api_waiters().lock().remove(&echo);
        return None;
    }
    let resp = tokio::time::timeout_at(deadline, rx.recv()).await;
    api_waiters().lock().remove(&echo);
    match resp {
        Ok(Some(v)) => {
            // OneBot 回包：retcode == 1 常见于「异步执行」；0 = 同步成功。其余视为失败。
            let code = v.get("retcode").and_then(|x| x.as_i64()).unwrap_or(-1);
            (code == 0 && guard()).then_some(v)
        }
        _ => None,
    }
}

/// 每连接的动作发送端（api_call 投递用）：连接建立时登记，断开时清除。
fn action_tx(ch_id: &str) -> Option<mpsc::UnboundedSender<OutboundAction>> {
    action_txs().lock().get(ch_id).cloned()
}

fn action_txs() -> &'static Mutex<HashMap<String, mpsc::UnboundedSender<OutboundAction>>> {
    static T: OnceLock<Mutex<HashMap<String, mpsc::UnboundedSender<OutboundAction>>>> =
        OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 父连接任务被abort时也撤掉旧writer入口；旧任务不能删除后来连接的新sender。
struct ActionRegistration {
    channel: String,
    sender: mpsc::UnboundedSender<OutboundAction>,
}
impl Drop for ActionRegistration {
    fn drop(&mut self) {
        let mut senders = action_txs().lock();
        if senders
            .get(&self.channel)
            .is_some_and(|sender| sender.same_channel(&self.sender))
        {
            senders.remove(&self.channel);
        }
    }
}

// ---------------- 事件管道自检（spec: agent-terminal-tools D6） ----------------
// NapCat 侧 bug：WS 连结但事件面不挂（@ 无响应）。连接状态无法反映事件管道健康，
// 用「最近事件时间」对账：连结后长时间零事件 → degraded 告警（限频每小时一条），
// 事件恢复 → 自动回 ok。首次连结前不告警（还没有基线）。

/// 每通道最近事件时间戳（ms；连结成功时初始化，post_type=message 事件刷新）
fn last_event_at() -> &'static Mutex<HashMap<String, u64>> {
    static T: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 每通道上次 degraded 告警时间（ms；限频用，避免夜间静默刷屏）
fn last_degraded_log() -> &'static Mutex<HashMap<String, u64>> {
    static T: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 每通道上次探测回包时间（ms）：连接内存活的连接发 get_login_info 能拿到回包
/// = 协议端口真活（区别于 WS 层活着但协议端假死——容器假活）。任一 API 回包续打点。
fn last_probe_ok() -> &'static Mutex<HashMap<String, u64>> {
    static T: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 每通道最近一次登录在线确认时间（ms；get_login_info 回包带身份时刷新）。
/// 登录轮换期（扫码换号/风控下线）WS 层仍连着、事件面自然零消息——
/// 这不是「事件面未挂载」，不该建议重启（5.4：自检误报）。
fn last_login_ok() -> &'static Mutex<HashMap<String, u64>> {
    static T: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 事件到达打点（on_text 收到 message 事件时调用）
fn note_event(ch_id: &str) {
    let now = exm_core::types::now_ms();
    let mut m = last_event_at().lock();
    let was_silent = m
        .get(ch_id)
        .map(|t| now.saturating_sub(*t) > 30 * 60 * 1000)
        .unwrap_or(false);
    m.insert(ch_id.to_string(), now);
    if was_silent {
        // 事件恢复：状态回 ok（此前若因零事件标过 degraded）
        report_status(ch_id, "ok", "事件管道已恢复（收到新消息事件）");
    }
}

/// 连结成功初始化基线（此后 30min 零事件才视为可疑）
fn note_connected(ch_id: &str) {
    last_event_at()
        .lock()
        .insert(ch_id.to_string(), exm_core::types::now_ms());
    last_degraded_log().lock().remove(ch_id);
    // 登录确认打点同步清：新连接的登录态未知，等 exm-login 回包重新确认
    last_login_ok().lock().remove(ch_id);
}

/// 连接回收时清打点（通道删除/停用/重建）
fn note_conn_reset(ch_id: &str) {
    last_event_at().lock().remove(ch_id);
    last_degraded_log().lock().remove(ch_id);
    last_login_ok().lock().remove(ch_id);
    last_probe_ok().lock().remove(ch_id);
}

/// supervisor 对账环的事件面检查：连结后 30min 零事件 → degraded（限频每小时一条日志）。
/// 首次连结前（无基线）与刚连结 30min 内不告警。
/// 登录态分流（5.4 误报修复）：最近 10min 内确认过登录在线 → 零事件大概率是
/// 「登录轮换期 / 无人说话」，报等待登录（info）而非事件面未挂载（degraded + 重启建议）。
fn check_event_silence(ch_id: &str) {
    let Some(t0) = last_event_at().lock().get(ch_id).copied() else {
        return; // 未连结过：无基线不告警
    };
    let now = exm_core::types::now_ms();
    if now.saturating_sub(t0) <= 30 * 60 * 1000 {
        return; // 窗口内：正常
    }
    // 登录态先验：近期确认在线 → 等待登录轮换完成（不降级、不建议重启）
    let login_recent = last_login_ok()
        .lock()
        .get(ch_id)
        .map(|t| now.saturating_sub(*t) <= 10 * 60 * 1000)
        .unwrap_or(false);
    if login_recent {
        report_status(
            ch_id,
            "ok",
            "连接正常、账号在线；近期无消息事件（可能登录轮换或无人发言）",
        );
        return;
    }
    // 假活分流（1.4）：5min 周期探测发出后 15min 内拿到过任何 API 回包 = 协议端口真活，
    // 问题定性为「账号未登录」（容器活着、协议端活着，等扫码即可，不建议重启容器）；
    // 探测也无回包 = 协议端口假死（容器假活），指引重启 NapCat 容器。
    let probe_recent = last_probe_ok()
        .lock()
        .get(ch_id)
        .map(|t| now.saturating_sub(*t) <= 15 * 60 * 1000)
        .unwrap_or(false);
    let mut logs = last_degraded_log().lock();
    if let Some(last) = logs.get(ch_id) {
        if now.saturating_sub(*last) < 60 * 60 * 1000 {
            return; // 一小时内已告警过：限频
        }
    }
    logs.insert(ch_id.to_string(), now);
    if probe_recent {
        eprintln!(
            "[napcat:{ch_id}] 自检：协议端口正常但账号未登录（探测有回包、登录确认缺失）。\
             请在 NapCat 侧完成扫码登录，无需重启容器"
        );
        report_status(
            ch_id,
            "degraded",
            "协议端口正常但账号未登录；请在 NapCat 完成扫码登录（无需重启容器）",
        );
        return;
    }
    eprintln!(
        "[napcat:{ch_id}] 事件管道自检：连结后 30 分钟零消息事件且探测无回包（NapCat 协议端口疑似假死）。\
         建议重启 NapCat 容器：docker restart napcat-exm"
    );
    report_status(
        ch_id,
        "degraded",
        "连接与探测均无响应（协议端口疑似假死）；建议重启 NapCat 容器",
    );
}

fn fingerprint(ch: &Channel) -> String {
    format!(
        "{}|{}",
        ch.cfg("url").unwrap_or_default(),
        ch.cfg("token").unwrap_or_default()
    )
}

/// 通道配置 TTL 缓存（channel-hot-reload）：channels.json 的解析结果 +
/// 加载时刻。2 秒窗口内多条群消息共享一次磁盘读；窗口过期后首条消息重读。
type ChannelCacheSlot = parking_lot::Mutex<Option<(u64, std::sync::Arc<Vec<Channel>>)>>;

fn channel_cache() -> &'static ChannelCacheSlot {
    static C: std::sync::OnceLock<ChannelCacheSlot> = std::sync::OnceLock::new();
    C.get_or_init(|| parking_lot::Mutex::new(None))
}

/// 取本通道的最新配置（TTL 缓存兜底）；读不到回落连接克隆。
/// 通道被删除/禁用不在此拦截——reconcile 5s 周期会摘连接，这里只管
/// 「配置更新及时可见」。
fn fresh_channel(core: &Arc<Core>, conn_clone: &Channel) -> Channel {
    let now = exm_core::types::now_ms();
    let mut slot = channel_cache().lock();
    let need_load = match slot.as_ref() {
        Some((at, _)) => now.saturating_sub(*at) > 2000,
        None => true,
    };
    if need_load {
        *slot = Some((
            now,
            std::sync::Arc::new(crate::platform::load_channels(core)),
        ));
    }
    if let Some((_, list)) = slot.as_ref() {
        if let Some(hit) = list.iter().find(|c| c.id == conn_clone.id) {
            return hit.clone();
        }
    }
    conn_clone.clone()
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
    // snowluma 同走本适配器：SnowLuma 是 OneBot 11 协议端（NapCat 同类替代），
    // 正向 WS 接法与事件/动作契约完全一致——只区分 kind，运行链路零分叉。
    let desired: Vec<Channel> = crate::platform::load_channels(core)
        .into_iter()
        .filter(|c| {
            matches!(c.kind.as_str(), "napcat" | "snowluma") && c.enabled && c.cfg("url").is_some()
        })
        .collect();

    let mut guards = conns().lock();
    let stale: Vec<String> = guards
        .iter()
        .filter(|(id, c)| match desired.iter().find(|d| &d.id == *id) {
            Some(d) => c.fingerprint != fingerprint(d) || c.handle.is_finished(),
            None => true,
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in &stale {
        if let Some(c) = guards.remove(id) {
            c.handle.abort();
            // 事件自检打点随连接回收（重建时 note_connected 重新建基线）
            note_conn_reset(id);
        }
    }
    for ch in &desired {
        if guards.contains_key(&ch.id) {
            // 事件管道自检：已连结通道的对账检查（零事件超窗 → degraded 限频告警）
            check_event_silence(&ch.id);
            continue;
        }
        let core = core.clone();
        let ch_task = ch.clone();
        let fp = fingerprint(ch);
        let handle = tokio::spawn(async move { connect_loop(core, ch_task).await });
        guards.insert(
            ch.id.clone(),
            Conn {
                handle,
                fingerprint: fp,
            },
        );
    }
}

async fn connect_loop(core: Arc<Core>, ch: Channel) {
    let url = ch.cfg("url").unwrap_or_default();
    let token = ch.cfg("token").unwrap_or_default();
    // 断线退避：连续失败按 5→10→20…（封顶 300s）指数递增；连接成功即复位。
    // NapCat 停机维护时不该每 5 秒重试一次敲日志。
    let mut fail_streak: u32 = 0;
    loop {
        // 握手请求：由 String 的 IntoRequest 生成规范 WS 头（tungstenite 0.21+ 不再自动补
        // Sec-WebSocket-Key 等 5 头，手动 Request::builder 缺头即握手失败），再叠加鉴权头。
        // token 为空则不带 Authorization。
        let request = match url.clone().into_client_request() {
            Ok(mut req) => {
                if !token.is_empty() {
                    req.headers_mut()
                        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
                }
                req.headers_mut()
                    .insert("X-Client-Role", "ExMachina-Gateway".parse().unwrap());
                req
            }
            Err(e) => {
                let msg = format!("地址非法（{url}）：{e}");
                eprintln!("[napcat:{}] {msg}", ch.id);
                report_status(&ch.id, "error", msg);
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                continue;
            }
        };
        let ws = match connect_async(request).await {
            Ok((ws, _)) => {
                println!("[napcat:{}] 已连结 {url}", ch.id);
                report_status(&ch.id, "ok", format!("已连结 {url}"));
                // 事件自检基线初始化：连结成功才有「零事件」的对账起点
                note_connected(&ch.id);
                // 复位退避：连上即视为恢复（连上后立刻断开属对端不稳，5s 基线重试可接受）
                fail_streak = 0;
                ws
            }
            Err(e) => {
                let msg = format!("连接失败：{e}");
                eprintln!("[napcat:{}] {msg}", ch.id);
                report_status(&ch.id, "error", msg);
                let wait = std::time::Duration::from_secs((5u64 << fail_streak.min(7)).min(300));
                fail_streak = fail_streak.saturating_add(1);
                tokio::time::sleep(wait).await;
                continue;
            }
        };

        let (mut write, mut read) = ws.split();
        // 动作通道：事件处理任务 → 专职写任务（保持读循环常开，WS 层 Ping 及时应答）
        let (tx, mut rx) = mpsc::unbounded_channel::<OutboundAction>();
        // api_call 投递端登记（连接存活期内有效；断开清除——悬挂调用走超时降级）
        action_txs().lock().insert(ch.id.clone(), tx.clone());
        let registration = ActionRegistration {
            channel: ch.id.clone(),
            sender: tx.clone(),
        };
        let mut writer = AbortTask(tokio::spawn(async move {
            while let Some(v) = rx.recv().await {
                if !dispatch_action(&mut write, v).await {
                    break;
                }
            }
        }));
        // 自检：拿机器人身份（回包在读取循环里识别）
        let _ = tx.send(OutboundAction::observation(
            serde_json::json!({ "action": "get_login_info", "echo": "exm-login" }),
        ));

        // 登录态周期探测（5.4）：每 5min 重发 get_login_info——登录打点 10min 过期，
        // 不续发则「在线但无人说话」的超窗检查拿不到在线证据，误报重启建议
        let probe_tx = tx.clone();
        let probe = AbortTask(tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(5 * 60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await; // 首拍立即（interval 首拍是 now）——已被上面的首发覆盖，跳过
            loop {
                tick.tick().await;
                if probe_tx
                    .send(OutboundAction::observation(
                        serde_json::json!({ "action": "get_login_info", "echo": "exm-login" }),
                    ))
                    .is_err()
                {
                    break; // 连接已断（写任务退出）：探测随之收场
                }
            }
        }));

        let mut writer_joined = false;
        loop {
            let msg = tokio::select! {
                _ = &mut writer.0 => {
                    writer_joined = true;
                    report_status(&ch.id, "error", "发送任务已退出；原连接未确认的消息不重放");
                    break;
                }
                msg = read.next() => match msg { Some(msg) => msg, None => break },
            };
            match msg {
                Ok(Message::Text(s)) => on_text(&core, &ch, &tx, &s).await,
                Ok(Message::Close(c)) => {
                    eprintln!("[napcat:{}] 服务端关闭：{c:?}", ch.id);
                    report_status(&ch.id, "error", "服务端关闭连接");
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    let msg = format!("连接错误：{e}");
                    eprintln!("[napcat:{}] {msg}", ch.id);
                    report_status(&ch.id, "error", msg);
                    break;
                }
            }
        }
        drop(probe);
        // 全局表和在途处理任务仍持有tx，不能靠drop局部tx等待writer自然退出。
        drop(registration);
        writer.0.abort();
        drop(tx);
        if !writer_joined {
            let _ = (&mut writer.0).await;
        }
        // 断开即清除本连接的 api_call 投递端与未决等待（防悬挂 8s 超时）
        api_waiters()
            .lock()
            .retain(|_, waiter| waiter.channel != ch.id && !waiter.result.is_closed());
        // 断线退避：指数递增（连接成功时已复位）
        let wait = std::time::Duration::from_secs((5u64 << fail_streak.min(7)).min(300));
        fail_streak = fail_streak.saturating_add(1);
        tokio::time::sleep(wait).await;
    }
}

async fn on_text(
    core: &Arc<Core>,
    ch: &Channel,
    tx: &mpsc::UnboundedSender<OutboundAction>,
    s: &str,
) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else {
        return;
    };
    // 通道配置热刷新（channel-hot-reload）：连接持有 spawn 时的通道克隆，凭据
    // 之外的字段更新（proactiveReply/admins/allowedChats/groupGate/capability/
    // memoryIsolation/mentionReply）不会重启连接（fingerprint 只含 url|token）——
    // 旧克隆会让配置漂移存活数天（生产实测：proactiveReply 开启后主动回复
    // 永不触发）。每条消息按 id 重读配置（2s TTL 缓存，群聊高峰不打磁盘），
    // 找不到（已删除）回落连接克隆保持收尾兼容。
    let ch = fresh_channel(core, ch);
    // API 回包（带 echo 的响应）：自检回包打日志；exm-api-* 投递给 api_call 等待方
    //（引用回查 / 群文件 URL 等）；其余忽略
    if let Some(echo) = v.get("echo").and_then(|x| x.as_str()) {
        // 协议端口活性打点（1.4 假活判定）：连接内能拿到任何 API 回包
        // = 协议端口真活（WS 层活着但协议端假死时容器假活拿不到回包）
        last_probe_ok()
            .lock()
            .insert(ch.id.clone(), exm_core::types::now_ms());
        if echo.starts_with("exm-api-") {
            let mut waiters = api_waiters().lock();
            if waiters
                .get(echo)
                .is_some_and(|waiter| waiter.channel == ch.id)
            {
                if let Some(waiter) = waiters.remove(echo) {
                    let _ = waiter.result.send(v);
                }
            }
            return;
        }
        if echo == "exm-login" {
            let nick = v
                .pointer("/data/nickname")
                .and_then(|x| x.as_str())
                .unwrap_or("?");
            let uid = v
                .pointer("/data/user_id")
                .and_then(|x| x.as_i64())
                .unwrap_or(0);
            // 登录确认打点（5.4）：拿到身份 = 账号在线。零事件窗口的告警分流依据
            //（在线 → 等待登录轮换文案，而非「事件面未挂载建议重启」）
            let confirmed = uid != 0 && !nick.is_empty() && nick != "?";
            // 日志口径：仅首连（打点表中该通道尚无在线记录）打「已连结」全量日志；
            // 5min 周期探测的回包静默续打点——否则探测每次都刷屏连接日志（生产实测噪音）
            let first = !last_login_ok().lock().contains_key(&ch.id);
            if confirmed {
                last_login_ok()
                    .lock()
                    .insert(ch.id.clone(), exm_core::types::now_ms());
            }
            if confirmed && first {
                println!("[napcat:{}] 机器人已连结：{nick}（{uid}）", ch.id);
            }
            report_status(&ch.id, "ok", format!("机器人 {nick}（{uid}）"));
        }
        return;
    }
    let post = v.get("post_type").and_then(|x| x.as_str()).unwrap_or("");
    if post != "message" {
        return; // meta_event / request / notice 忽略
    }
    // 事件管道自检打点：message 事件到达 = 事件面活着（连结后零事件会 degraded）
    note_event(&ch.id);
    let user_id = v.get("user_id").and_then(|x| x.as_i64());
    // 机器人自己的消息不回环处理（NapCat 开启 reportSelfMessage 时会上报自己说的话）
    if user_id.is_some() && v.get("self_id").and_then(|x| x.as_i64()) == user_id {
        return;
    }
    // 消息去重：OneBot 实现断线重连可能重放最近事件，按 message_id 首见放行
    let msg_id = v
        .get("message_id")
        .map(|x| x.to_string())
        .unwrap_or_default();
    if !first_seen(&format!("napcat:{}", ch.id), &msg_id) {
        return;
    }
    // get_msg / get_group_member_info return on this same socket. Keep the reader
    // available to dispatch their echo responses while the message is prepared.
    tokio::spawn(process_message(core.clone(), ch, tx.clone(), v));
}

async fn process_message(
    core: Arc<Core>,
    ch: Channel,
    tx: mpsc::UnboundedSender<OutboundAction>,
    raw: serde_json::Value,
) {
    let v = &raw;
    let group_id = v.get("group_id").and_then(|x| x.as_i64());
    let user_id = v.get("user_id").and_then(|x| x.as_i64());
    let peer = group_id
        .map(|g| g.to_string())
        .or(user_id.map(|u| u.to_string()));
    if !ch.allowed_chats.is_empty()
        && !peer
            .as_ref()
            .is_some_and(|peer| ch.allowed_chats.contains(peer))
    {
        eprintln!("[napcat:{}] {peer:?} 不在白名单，已忽略", ch.id);
        return;
    }
    let mut text = extract_text(v.get("message").unwrap_or(&serde_json::Value::Null));
    let Some(actor_guard) = crate::platform::inbound_actor_guard(
        &core,
        &ch,
        peer.as_deref().unwrap_or(""),
        &user_id.map(|id| id.to_string()).unwrap_or_default(),
    ) else {
        return;
    };
    let destination =
        crate::platform::freeze_inbound_input(&core, &ch, peer.as_deref().unwrap_or(""), &text);
    let command = is_reply_command(&text).then(|| text.clone());
    let prepare_material = command.is_none()
        && crate::platform::inbound_identity_allowed(
            &core,
            &ch,
            &user_id.map(|id| id.to_string()).unwrap_or_default(),
        );
    let binding_guard = destination
        .as_ref()
        .and_then(|input| input.control_reply_send_guard(&core, &text, ""))
        .map(|binding| {
            let actor = actor_guard.clone();
            Arc::new(move || actor() && binding()) as crate::platform::ReplySendGuard
        });
    // @ 名字回查（流显示可读性）：extract_text 是纯同步转换，at 段缺
    // data.name 时只能落 `@QQ号` 占位——群名片/昵称回查是异步 API 调用
    // （get_group_member_info），在拿到文本后补：把 `@数字` 换回真名。
    // 失败静默保留占位（名字是增益不是义务）。
    if prepare_material {
        if let Some(guard) = &binding_guard {
            text = resolve_at_names(&ch.id, group_id, v, &text, guard).await;
        }
    }
    // 引用消息回查（get_msg）：reply 段的 id 换回原文——「回复图片：这是什么」
    // 若不带原文，模型只看到「这是什么」三个字，引用语义整个丢失。
    // 注记拼在正文头（【回复 某人：…】），引用附件复用当前消息的媒体处理链。
    let reply_ids = reply_para_ids(v.get("message").unwrap_or(&serde_json::Value::Null));
    // 引用回查（get_msg，单次）：注记拼正文头（【回复 某人：…】）+ 是否指向
    // 机器人本体（判提及）一并提取——尽力而为，回查失败不阻塞主链。
    let mut reply_hits = false;
    let mut media = collect_media(v.get("message").unwrap_or(&serde_json::Value::Null));
    if prepare_material && !reply_ids.is_empty() {
        let Some(guard) = &binding_guard else {
            return;
        };
        let quote = reply_quote_note(&ch.id, &reply_ids, v_self_id(v), guard).await;
        text = format!("{}{text}", quote.text);
        reply_hits = quote.hits_self;
        media.extend(quote.media);
    }
    // 入站媒体段（组 6.4）：先盘类型，纯媒体消息给占位正文——
    // 曾在文本为空时直接 return，「只发一张图」被整体丢弃
    if text.trim().is_empty() {
        let kinds: Vec<&str> = media.iter().map(|(k, _)| k.as_str()).collect();
        text = media_placeholder(&kinds);
    }
    if text.trim().is_empty() {
        return;
    }
    // 旁听媒体预下载（ambient-media-attach）：**未被 @** 的群媒体在闸门**前**
    // 下载入窗——@ 轮次 take 注入模型的窗口先于闸门就绪（旧序曾致旁听图片
    // 丢窗）。仅未提及消息预下载：@ 轮次走主链自行下载注入，预下载会造成
    // 同图双份（take 取走 + 主链再下）。take 语义不变（取走即清）。
    // 下载结果同时随任务带入闸门（InboundCtx.media）——旁听占位消息的附件
    // 回填只挂本条消息自带的媒体，不再读窗口快照（曾致每条旁听消息复读
    // 窗口内全部近期图片）。
    let will_be_ambient = group_id.is_some()
        && prepare_material
        && !media.is_empty()
        && !reply_hits
        && !is_mentioned(
            v.get("message").unwrap_or(&serde_json::Value::Null),
            v_self_id(v),
        );
    let mut prewindowed: Vec<(String, String, String)> = Vec::new();
    if will_be_ambient {
        for (kind, src) in media.iter().take(16) {
            if !actor_guard() {
                return;
            }
            if kind != "image" {
                continue;
            }
            let name = format!("napcat-{}.png", exm_core::types::now_ms());
            if destination.is_none() {
                prewindowed.push(crate::platform::unavailable_inbound_media(&name));
                continue;
            }
            // 平台载荷的file://不是宿主文件读取授权；仅接有界HTTP下载。
            let bytes =
                crate::platform::download_bound_inbound(&core, destination.as_ref(), src, None)
                    .await;
            if !actor_guard() {
                return;
            }
            if let Some(b) = bytes {
                if let Some(p) =
                    crate::platform::save_inbound_media(&core, destination.as_ref(), &name, b).await
                {
                    prewindowed.push((kind.clone(), p, name));
                } else {
                    prewindowed.push(crate::platform::unavailable_inbound_media(&name));
                }
            } else {
                prewindowed.push(crate::platform::unavailable_inbound_media(&name));
            }
        }
        if !actor_guard() {
            return;
        }
        if let Some(scope) = destination
            .as_ref()
            .and_then(|input| input.ambient_scope(&core))
        {
            ambient_media::push(
                &scope,
                prewindowed
                    .iter()
                    .filter(|(kind, _, _)| kind != "unavailable")
                    .cloned()
                    .collect(),
            );
        }
    }
    // 流展示名：群聊取事件 group_name，私聊取对端昵称。
    let flow_name: Option<String> = raw
        .pointer("/group_name")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            raw.pointer("/sender/nickname")
                .and_then(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && group_id.is_none())
        });
    let Some((external_id, text, sender_mark, proactive)) = napcat_gate(
        &core,
        &ch,
        &tx,
        group_id,
        user_id,
        &raw,
        command.as_deref().unwrap_or(&text),
        &prewindowed,
        reply_hits,
        destination.as_ref(),
        &actor_guard,
    )
    .await
    else {
        // 旁听媒体已在闸门前预下载，record_ambient 回填本条消息的附件。
        return;
    };
    // Command replies do not need quoted media. In particular, a voice transcript
    // must not turn an approval directive into an ordinary model request.
    let peer = group_id
        .map(|g| g.to_string())
        .or_else(|| user_id.map(|u| u.to_string()))
        .unwrap_or_default();
    if let Some(reply) = builtin_command(&core, &ch, &peer, &text, destination.as_ref()).await {
        if let Some(guard) = destination
            .as_ref()
            .and_then(|input| input.control_reply_send_guard(&core, &text, &reply))
        {
            send_text(&tx, group_id, user_id, &reply, guard).await;
        }
        return;
    }
    if crate::platform::is_quick_directive(&text) {
        let reply = crate::platform::quick_directive_inbound(
            &core,
            &ch,
            &peer,
            destination.as_ref(),
            Some(&external_id),
            &text,
        )
        .await
        .unwrap_or_else(|| "【报告】当前无待审批计划或审批单。".into());
        if let Some(guard) = destination
            .as_ref()
            .and_then(|input| input.control_reply_send_guard(&core, &text, &reply))
        {
            send_text(&tx, group_id, user_id, &reply, guard).await;
        }
        return;
    }
    // 入站和引用的媒体共用有界保存；命中旧缓存也由保存层比较完整字节。
    if !destination
        .as_ref()
        .is_some_and(|destination| destination.matches_input(&core, &ch.id, &peer, None))
    {
        crate::platform::report_status(
            &ch.id,
            "error",
            "入站等待期间原绑定已失效；未消费新流窗口、读取材料或执行",
        );
        return;
    }
    if !actor_guard() {
        return;
    }
    let mut saved: Vec<(String, String, String)> = destination
        .as_ref()
        .and_then(|input| input.ambient_scope(&core))
        .map(|scope| ambient_media::take(&scope))
        .unwrap_or_default();
    let mut transcript_note = String::new();
    if media.len() > 16 {
        transcript_note.push_str("\n（附件超过16项，超出部分未下载或读取）");
    }
    for (kind, src) in media.into_iter().take(16) {
        if !actor_guard() {
            return;
        }
        let name = format!(
            "napcat-{}.{}",
            exm_core::types::now_ms(),
            if kind == "image" {
                "png"
            } else if kind == "voice" {
                "ogg"
            } else {
                "bin"
            }
        );
        if destination.is_none() {
            saved.push(crate::platform::unavailable_inbound_media(&name));
            continue;
        }
        let bytes =
            crate::platform::download_bound_inbound(&core, destination.as_ref(), &src, None).await;
        if !actor_guard() {
            return;
        }
        if let Some(b) = bytes {
            if let Some(p) =
                crate::platform::save_inbound_media(&core, destination.as_ref(), &name, b.clone())
                    .await
            {
                if saved.iter().any(|(previous_kind, previous_path, _)| {
                    previous_kind == &kind && previous_path == &p
                }) {
                    continue;
                }
                saved.push((kind.clone(), p, name.clone()));
                if kind == "voice" {
                    transcript_note.push_str(
                        &crate::channel_util::voice_transcript_note(&core, &ch, b, &name).await,
                    );
                }
            } else {
                saved.push(crate::platform::unavailable_inbound_media(&name));
            }
        } else {
            saved.push(crate::platform::unavailable_inbound_media(&name));
        }
    }
    let text = if transcript_note.is_empty() {
        text
    } else {
        format!("{text}{transcript_note}")
    };
    handle_message(
        &core,
        &ch,
        &tx,
        group_id,
        user_id,
        &external_id,
        saved,
        destination.as_ref(),
        &text,
        sender_mark.as_deref(),
        flow_name.as_deref(),
        proactive,
        actor_guard,
    )
    .await;
}

async fn send_text(
    tx: &mpsc::UnboundedSender<OutboundAction>,
    group_id: Option<i64>,
    user_id: Option<i64>,
    text: &str,
    guard: crate::platform::ReplySendGuard,
) {
    let action = match group_id {
        Some(group_id) => serde_json::json!({
            "action": "send_group_msg",
            "params": { "group_id": group_id, "message": [{ "type": "text", "data": { "text": text } }] },
        }),
        None => serde_json::json!({
            "action": "send_private_msg",
            "params": { "user_id": user_id.unwrap_or(0), "message": [{ "type": "text", "data": { "text": text } }] },
        }),
    };
    let _ = enqueue_action(tx, action, guard).await;
}

/// OneBot 消息体 → 附件段清单 (kind, 来源)：kind ∈ image | file | voice（record 归一为 voice）；
/// 来源取 data.url，缺省回退 data.file（可能是本地 file:// 路径，由调用方分支处理）。
fn collect_media(m: &serde_json::Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(arr) = m.as_array() else {
        return out; // CQ 码字符串形态不带结构化附件段（NapCat 默认数组段）
    };
    for seg in arr {
        let t = seg.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let kind = match t {
            "image" => "image",
            "file" => "file",
            // 语音段（record / voice 两种写法都见过）；视频体积大且无消费方，不采
            "record" | "voice" => "voice",
            _ => continue,
        };
        let url = seg
            .pointer("/data/url")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let file = seg
            .pointer("/data/file")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let src = if !url.is_empty() {
            url.to_string()
        } else {
            file.to_string()
        };
        if src.is_empty() {
            continue;
        }
        out.push((kind.to_string(), src));
    }
    out
}

/// OneBot 消息的入站闸门（群聊唤醒 + 身份管控）：在 spawn 的任务内执行
/// 闸门放行时返回 (external_id, 消毒后文本)——消毒后文本替代原始 text 进入会话执行
#[allow(clippy::too_many_arguments)] // 平台入站上下文天然多参数，拆结构体收益低
async fn napcat_gate(
    core: &Core,
    ch: &Channel,
    tx: &tokio::sync::mpsc::UnboundedSender<OutboundAction>,
    group_id: Option<i64>,
    user_id: Option<i64>,
    raw: &serde_json::Value,
    text: &str,
    media: &[(String, String, String)],
    reply_hits: bool,
    destination: Option<&crate::platform::InboundMediaDestination>,
    actor_guard: &crate::platform::ReplySendGuard,
) -> Option<(String, String, Option<String>, bool)> {
    let is_group = group_id.is_some();
    // 提及归一化：@ 机器人本体才算提及（群内 @ 机器人是主语义）。
    // NapCat 上报两种格式：CQ 码字符串（[CQ:at qq=xxx]）与数组段
    // （[{"type":"at","data":{"qq":"..."}}]）——后者是默认，只认 CQ 码时
    // 数组消息恒判「未提及」→ 群聊唤醒门控全灭（群里说话无反应的根因）。
    let self_id = v_self_id(raw);
    let raw_message = raw.get("message");
    // 提及判定：@ 机器人本体 **或引用回复机器人消息**——「回复」与「@」同为
    // 明确点名（回复机器人上一条发言却因不带 at 段被当未提及 → 概率丢弃 =
    // 用户点名石沉大海）。回查引用消息的 sender 是否机器人本体（get_msg）。
    let at_hit = raw_message
        .map(|m| is_mentioned(m, self_id))
        .unwrap_or(false);
    let mentioned = if at_hit {
        true
    } else {
        // 引用判提及复用主链已回查的结果（reply_quote_hits_self 经 reply_hits
        // 传入，见 handle_ws_msg）——同一条消息不再二次 get_msg。
        reply_hits
    };
    let external_id = user_id.map(|u| u.to_string()).unwrap_or_default();
    // 会话键（与 ChannelRun::begin 同口径）：群号优先，私聊为用户 id
    let peer = group_id
        .map(|g| g.to_string())
        .or_else(|| user_id.map(|u| u.to_string()))
        .unwrap_or_default();
    // 发送者真名（card 优先，回落昵称，再回落 QQ 号）——配对/身份判定用
    // 真名而非裸号（控制台身份页与流内显示可辨认）
    let sender_name = raw
        .pointer("/sender/card")
        .or_else(|| raw.pointer("/sender/nickname"))
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| external_id.clone());
    let ctx = InboundCtx {
        text,
        external_id: &external_id,
        display_name: &sender_name,
        is_group,
        mentioned,
        chat_key: &peer,
        // 本条消息自带的已落盘媒体（闸门前预下载）：旁听路径附件回填用
        media,
        // 流展示名：群名（事件自带）优先；私聊用发送者昵称（对端即流主体）
        flow_name: raw
            .pointer("/group_name")
            .and_then(|x| x.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if is_group {
                    None
                } else {
                    raw.pointer("/sender/nickname")
                        .and_then(|x| x.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                }
            }),
    };
    // 群聊发送者标记（消息头显示 + 模型上下文区分发言人）：card 优先，回落昵称，再回落 QQ 号
    let sender_mark = crate::channel_util::sender_origin(
        is_group,
        raw.pointer("/sender/card")
            .or_else(|| raw.pointer("/sender/nickname"))
            .and_then(|x| x.as_str())
            .unwrap_or(""),
        &external_id,
    );
    if !actor_guard() {
        return None;
    }
    match admit_inbound(core, ch, &ctx, destination).await {
        GateDecision::Allow(clean, proactive) => Some((external_id, clean, sender_mark, proactive)),
        GateDecision::Ignore => None,
        GateDecision::Deny(reply) => {
            let Some(guard) =
                destination.and_then(|input| input.control_reply_send_guard(core, text, &reply))
            else {
                return None;
            };
            let actor = actor_guard.clone();
            let guard = Arc::new(move || actor() && guard()) as crate::platform::ReplySendGuard;
            send_text(tx, group_id, user_id, &reply, guard).await;
            None
        }
    }
}

/// OneBot 消息体 → 纯文本：数组段取 text；at 段转写为 `@<名字|qq>` 内联
/// （群聊「@张三 你看」若整个丢弃 at 段，@谁的信息就丢了——部署实测用户
/// 反馈带@的消息语义残缺）；CQ 码字符串剥掉非文本段（at 码同样转写）。
fn extract_text(m: &serde_json::Value) -> String {
    if let Some(arr) = m.as_array() {
        let mut out = String::new();
        for seg in arr {
            match seg.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(t) = seg.pointer("/data/text").and_then(|t| t.as_str()) {
                        out.push_str(t);
                    }
                }
                Some("at") => {
                    // 名字优先（NapCat 常带 data.name），缺省回落 qq 号
                    let name = seg
                        .pointer("/data/name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    let qq = seg
                        .pointer("/data/qq")
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    let who = if name.trim().is_empty() { qq } else { name };
                    if !who.trim().is_empty() {
                        out.push_str(&format!("@{who}"));
                    }
                }
                _ => {}
            }
        }
        out
    } else if let Some(s) = m.as_str() {
        strip_cq(s)
    } else {
        String::new()
    }
}

/// @ 占位名字回查：文本中 `@<纯数字>`（extract_text 在 at 段缺 data.name
/// 时的回落形态）经 OneBot API 回查群名片/昵称后替换为真名。
/// 群内用 get_group_member_info（群名片 card 优先，回落昵称）；私聊场景
/// at 语义罕见，仅群内回查。回查失败/超时保留占位原文——名字是增益
/// 不是义务，不阻塞消息主链。
async fn resolve_at_names(
    ch_id: &str,
    group_id: Option<i64>,
    raw: &serde_json::Value,
    text: &str,
    guard: &crate::platform::ReplySendGuard,
) -> String {
    use std::collections::HashMap;
    let Some(gid) = group_id else {
        return text.to_string();
    };
    let targets = collect_at_placeholders(text);
    if targets.is_empty() {
        return text.to_string();
    }
    let self_id = v_self_id(raw);
    let mut names: HashMap<String, String> = HashMap::new();
    for qq in &targets {
        // 机器人本体：事件 sender 段自带昵称，无需 API 回查
        if let Some(sid) = self_id {
            if qq == &sid.to_string() {
                if let Some(nick) = raw
                    .pointer("/sender/nickname")
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    names.insert(qq.clone(), nick.to_string());
                    continue;
                }
            }
        }
        let Some(resp) = api_call_checked(
            ch_id,
            "get_group_member_info",
            serde_json::json!({ "group_id": gid, "user_id": qq.parse::<i64>().unwrap_or(0), "no_cache": false }),
            guard.clone(),
        )
        .await
        else {
            continue;
        };
        let name = resp
            .pointer("/data/card")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                resp.pointer("/data/nickname")
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if let Some(name) = name {
            names.insert(qq.clone(), name.to_string());
        }
    }
    apply_at_names(text, &names)
}

/// 收集文本中的 `@数字` 占位（QQ 号长度 5~12 位；去重）。按字符迭代——
/// 中文正文是 UTF-8 多字节，字节索引切片会拆坏序列。
fn collect_at_placeholders(text: &str) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    let mut cs = text.chars().peekable();
    while let Some(c) = cs.next() {
        if c == '@' {
            let mut digits = String::new();
            while let Some(&dc) = cs.peek() {
                if dc.is_ascii_digit() {
                    digits.push(dc);
                    cs.next();
                } else {
                    break;
                }
            }
            if (5..=12).contains(&digits.len()) && !targets.iter().any(|t| t == &digits) {
                targets.push(digits);
            }
        }
    }
    targets
}

/// 占位替换：`names` 中命中的 `@数字` 换成 `@名字`；未命中原样保留。
/// 按字符迭代推进（天然 UTF-8 边界安全）。
fn apply_at_names(text: &str, names: &std::collections::HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cs = text.chars().peekable();
    while let Some(c) = cs.next() {
        if c == '@' {
            let mut digits = String::new();
            while let Some(&dc) = cs.peek() {
                if dc.is_ascii_digit() {
                    digits.push(dc);
                    cs.next();
                } else {
                    break;
                }
            }
            if (5..=12).contains(&digits.len()) {
                if let Some(name) = names.get(&digits) {
                    out.push('@');
                    out.push_str(name);
                    continue;
                }
            }
            // 未命中：@ 与已吃掉的数字原样回填
            out.push('@');
            out.push_str(&digits);
            continue;
        }
        out.push(c);
    }
    out
}

/// 回复消息体的 id 清单（reply 段，按事件顺序）。
/// 引用语义在 IM 高频出现（「回复图片：这是什么」），id 是回查原文的唯一钥匙。
fn reply_para_ids(m: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut add = |id: String| {
        let id = id.trim();
        if !id.is_empty() && !out.iter().any(|old| old == id) {
            out.push(id.to_string());
        }
    };
    if let Some(arr) = m.as_array() {
        for seg in arr {
            if seg.get("type").and_then(|t| t.as_str()) == Some("reply") {
                if let Some(id) = seg.pointer("/data/id") {
                    match id {
                        serde_json::Value::String(id) => add(id.clone()),
                        serde_json::Value::Number(id) if id.is_i64() || id.is_u64() => {
                            add(id.to_string());
                        }
                        _ => {}
                    }
                }
            }
        }
    } else if let Some(s) = m.as_str() {
        // CQ 码：[CQ:reply,id=123]
        for cap in s.split("[CQ:reply,").skip(1) {
            if let Some(rest) = cap.split(']').next() {
                for kv in rest.split(',') {
                    let mut it = kv.splitn(2, '=');
                    if it.next() == Some("id") {
                        add(it.next().unwrap_or("").to_string());
                    }
                }
            }
        }
    }
    out
}

/// Only the current message can invoke a channel command. A recovered quote
/// must neither hide a reply to an approval prompt nor become a command itself.
fn is_reply_command(text: &str) -> bool {
    let text = text.trim();
    matches!(text, "/stop" | "/reset" | "/status")
        || ["/new", "/sessions", "/use"]
            .iter()
            .any(|command| text == *command || text.starts_with(&format!("{command} ")))
        || text
            .strip_prefix("/pair ")
            .is_some_and(|code| !code.trim().is_empty())
        || crate::platform::is_quick_directive(text)
}

#[derive(Default)]
struct ReplyQuote {
    text: String,
    hits_self: bool,
    media: Vec<(String, String)>,
}

const MAX_REPLY_TEXT_CHARS: usize = 8_000;

/// Parse the message body, not the surrounding get_msg data object. Quoted media
/// follows the same download/staging path as attachments in the current message.
fn parse_reply_quote(data: &serde_json::Value, self_id: Option<i64>) -> ReplyQuote {
    let sender_id = data
        .pointer("/sender/user_id")
        .and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()));
    let sender = ["/sender/card", "/sender/nickname"]
        .iter()
        .find_map(|path| {
            data.pointer(path)?
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })
        .map(str::to_string)
        .or_else(|| sender_id.map(|id| id.to_string()))
        .unwrap_or_else(|| "未知".into());
    let message = data.get("message").filter(|value| !value.is_null());
    let media = message.map(collect_media).unwrap_or_default();
    let mut body = message.map(extract_text).unwrap_or_default();
    if body.trim().is_empty() {
        body = data
            .get("raw_message")
            .map(extract_text)
            .unwrap_or_default();
    }
    if !media.is_empty() {
        let kinds: Vec<_> = media.iter().map(|(kind, _)| kind.as_str()).collect();
        body.push_str(&media_placeholder(&kinds));
    }
    if body.trim().is_empty() {
        body = "（原消息无可读取的文本或附件）".into();
    }
    let mut chars = body.trim().chars();
    let mut body: String = chars.by_ref().take(MAX_REPLY_TEXT_CHARS).collect();
    if chars.next().is_some() {
        body.push_str("…（引用内容过长，已截断）");
    }
    ReplyQuote {
        text: format!("【回复 {sender}：{body}】\n"),
        hits_self: self_id.is_some() && sender_id == self_id,
        media,
    }
}

/// Resolve a reply once for its text, sender and attachments. Failed lookups
/// remain explicit in the model context instead of silently losing the quote.
async fn reply_quote_note(
    ch_id: &str,
    msg_ids: &[String],
    self_id: Option<i64>,
    guard: &crate::platform::ReplySendGuard,
) -> ReplyQuote {
    let mut quote = ReplyQuote::default();
    for id in msg_ids.iter().take(3) {
        let message_id = id
            .parse::<i64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| serde_json::Value::String(id.clone()));
        let Some(resp) = api_call_checked(
            ch_id,
            "get_msg",
            serde_json::json!({ "message_id": message_id }),
            guard.clone(),
        )
        .await
        else {
            quote
                .text
                .push_str(&format!("【引用消息 {id}：原消息读取失败，内容不可用】\n"));
            continue;
        };
        let note = parse_reply_quote(&resp["data"], self_id);
        quote.text.push_str(&note.text);
        quote.hits_self |= note.hits_self;
        quote.media.extend(note.media);
    }
    quote
}

/// 取上报事件里的机器人自身 QQ（self_id 字段；数组段提及判定的比对基准）
fn v_self_id(raw: &serde_json::Value) -> Option<i64> {
    raw.get("self_id").and_then(|x| x.as_i64())
}

/// 消息是否 @ 了机器人本体（两种上报格式都认；群内 @ 他人不算）。
/// CQ 码：`[CQ:at qq=2511705734]`；数组段：`{"type":"at","data":{"qq":"2511705734"}}`。
fn is_mentioned(m: &serde_json::Value, self_id: Option<i64>) -> bool {
    if let Some(arr) = m.as_array() {
        arr.iter().any(|seg| {
            let qq = seg
                .pointer("/data/qq")
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse::<i64>().ok());
            seg.get("type").and_then(|t| t.as_str()) == Some("at") && qq == self_id
        })
    } else if let Some(s) = m.as_str() {
        let Some(self_id) = self_id else {
            return s.contains("[CQ:at");
        };
        // 逐个 [CQ:at 出现位，检查其后参数段（到 ] 为止）是否 qq=<self_id>
        let mut rest = s;
        while let Some(i) = rest.find("[CQ:at") {
            let tail = &rest[i + 6..];
            let end = tail.find(']').unwrap_or(tail.len());
            if tail[..end].contains(&format!("qq={self_id}")) {
                return true;
            }
            rest = &rest[i + 6..];
        }
        false
    } else {
        false
    }
}

fn strip_cq(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("[CQ:") {
        out.push_str(&rest[..i]);
        let close = rest[i..].find(']');
        let Some(j) = close else {
            // 找不到收尾 ] ：原样保留标记与后面正文，曾把前缀重复拼一遍
            out.push_str(&rest[i..]);
            rest = "";
            break;
        };
        let code = &rest[i + 4..i + j]; // [CQ:xxx,key=val,...] 的 xxx,key=val,... 部分
        let kind = code.split(',').next().unwrap_or("").trim();
        if kind == "at" {
            // at 码转写为可读 @（与数组段同口径）：qq= 名字缺失时用号
            let mut who = "";
            let mut qq = "";
            for kv in code.split(',') {
                if let Some(v) = kv.strip_prefix("qq=") {
                    qq = v.trim();
                } else if let Some(v) = kv.strip_prefix("name=") {
                    who = v.trim();
                }
            }
            let who = if who.is_empty() { qq } else { who };
            if !who.is_empty() {
                out.push_str(&format!("@{who}"));
            }
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    out
}

/// 一条用户消息：组绑定 → 会话复用 → 订阅回复 → 执行 → send_group_msg / send_private_msg
#[allow(clippy::too_many_arguments)]
// 平台适配器的消息上下文逐项透传
async fn handle_message(
    core: &Arc<Core>,
    ch: &Channel,
    tx: &mpsc::UnboundedSender<OutboundAction>,
    group_id: Option<i64>,
    user_id: Option<i64>,
    external_id: &str,
    media: Vec<(String, String, String)>,
    destination: Option<&crate::platform::InboundMediaDestination>,
    text: &str,
    sender_mark: Option<&str>,
    flow_name: Option<&str>,
    proactive: bool,
    actor_guard: crate::platform::ReplySendGuard,
) {
    if !actor_guard() {
        return;
    }
    // 会话键：群聊优先，无群号走私聊
    let peer = group_id
        .map(|g| g.to_string())
        .or(user_id.map(|u| u.to_string()))
        .unwrap_or_default();
    let Some((run, rx)) = ChannelRun::begin_inbound(
        core,
        ch,
        &peer,
        destination,
        flow_name,
        Some(group_id.is_some()),
    )
    .await
    else {
        return;
    };
    if !actor_guard() {
        return;
    }
    core.stamp_session_origin(
        &run.session_id,
        external_id,
        core.identity_of(&ch.id, external_id)
            .map(|i| i.id)
            .unwrap_or_else(|| format!("ch:{}:{}", ch.id, external_id))
            .as_str(),
    );
    // napcat 会话工具组（群文件 / 发文件）：绑定本流（群号取 chat_key）。
    // 注入 = 本轮生效；轮次收束后清理（防工具面泄漏到无关会话）。
    core.orchestrator().tools.inject_session_tools(
        &run.session_id,
        crate::napcat_tools::build_injections(core, ch, &peer),
    );
    // 入站媒体注入（组 6.4）：图片进多模态暂存，文件附路径说明
    let note = crate::platform::stage_inbound_media(core, &run.session_id, &media);
    let text = if note.is_empty() {
        text.to_string()
    } else {
        format!("{text}{note}")
    };
    let tx = tx.clone();
    let media_tx = tx.clone();
    let reply_actor = actor_guard.clone();
    let reply = spawn_reply(
        &run,
        rx,
        3500,
        move |text| {
            let tx = tx.clone();
            let actor = reply_actor.clone();
            async move {
                let action = match group_id {
                    Some(g) => serde_json::json!({
                        "action": "send_group_msg",
                        "params": { "group_id": g, "message": [{ "type": "text", "data": { "text": text } }] },
                    }),
                    None => serde_json::json!({
                        "action": "send_private_msg",
                        "params": { "user_id": user_id.unwrap_or(0), "message": [{ "type": "text", "data": { "text": text } }] },
                    }),
                };
                if let Some(guard) = crate::platform::current_reply_send_guard() {
                    let guard =
                        Arc::new(move || actor() && guard()) as crate::platform::ReplySendGuard;
                    let _ = enqueue_action(&tx, action, guard).await;
                }
            }
        },
        move |item: MediaItem| {
            let tx = media_tx.clone();
            async move {
                // OneBot 11：base64:// 数据段（远程 NapCat 同样可用，免文件系统共享）
                let (seg_type, mime) = match item.kind.as_str() {
                    "voice" => ("record", "audio/ogg"),
                    "file" => ("file", "application/octet-stream"),
                    _ => ("image", "image/png"),
                };
                let Ok(bytes) = tokio::fs::read(&item.path).await else {
                    return false;
                };
                use base64::Engine as _;
                let data = format!(
                    "base64://{}",
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                );
                let name = item
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "media".into());
                let seg = match seg_type {
                    "file" => {
                        serde_json::json!({ "type": "file", "data": { "file": data, "name": name } })
                    }
                    _ => serde_json::json!({ "type": seg_type, "data": { "file": data } }),
                };
                let _ = mime;
                let action = match group_id {
                    Some(g) => serde_json::json!({
                        "action": "send_group_msg",
                        "params": { "group_id": g, "message": [seg] },
                    }),
                    None => serde_json::json!({
                        "action": "send_private_msg",
                        "params": { "user_id": user_id.unwrap_or(0), "message": [seg] },
                    }),
                };
                let Some(guard) = crate::platform::current_reply_send_guard() else {
                    return false;
                };
                enqueue_action(&tx, action, guard).await
            }
        },
    );
    // 群聊发送者标记 → 消息 agent_id（消息头显示 + 模型上下文区分发言人）
    let run = if let Some(mark) = sender_mark {
        run.with_origin(mark)
    } else {
        run
    }
    .with_external_id(external_id)
    .with_proactive(proactive);
    let session_id = run.session_id.clone();
    // steering-only 标志与 run() 共享（run 消费 self，先取 Arc 引用）
    let steering_flag = run.steering_only.clone();
    if actor_guard() {
        run.run_guarded(&text, move || {
            anyhow::ensure!(actor_guard(), "原输入账号、白名单或发送者权限已失效");
            Ok(())
        })
        .await;
    } else {
        reply.abort();
    }
    let run_was_steering = steering_flag.load(std::sync::atomic::Ordering::Acquire);
    let _ = reply.await;
    // 会话工具组随轮次收束清理（注入键 = 本轮数据库会话 id）。
    // steering-only 提前返回时不清理：注入工具正被运行中的被引导轮次使用
    //（capability-parity 3.4），清理时机归真实轮次的收束路径。
    if !run_was_steering {
        core.orchestrator().tools.clear_session_tools(&session_id);
    }
}

// ---------------------------------------------------------------- 测试（纯函数部分）

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // 开发回归夹具：只编写，统一验收阶段前不运行。
    struct BackpressuredSink {
        frames: Arc<Mutex<Vec<Message>>>,
        ready: Arc<std::sync::atomic::AtomicBool>,
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        wake: Arc<Mutex<Option<std::task::Waker>>>,
    }
    impl futures_util::Sink<Message> for BackpressuredSink {
        type Error = ();
        fn poll_ready(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            if self.ready.load(std::sync::atomic::Ordering::Acquire) {
                return std::task::Poll::Ready(Ok(()));
            }
            *self.wake.lock() = Some(cx.waker().clone());
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            std::task::Poll::Pending
        }
        fn start_send(self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), ()> {
            self.frames.lock().push(item);
            Ok(())
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn onebot发送须在背压解除后重核原guard_生产者取消也不发送排队帧() {
        for change in ["revoked", "dropped", "valid"] {
            let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let frames = Arc::new(Mutex::new(Vec::new()));
            let wake = Arc::new(Mutex::new(None::<std::task::Waker>));
            let (entered, polled) = tokio::sync::oneshot::channel();
            let sink = BackpressuredSink {
                frames: frames.clone(),
                ready: ready.clone(),
                wake: wake.clone(),
                entered: Some(entered),
            };
            let (accepted, receipt) = tokio::sync::oneshot::channel();
            let checked = live.clone();
            let action = OutboundAction {
                wire: json!({"action":"send_group_msg","params":{"group_id":1,"message":"original reply"}}),
                guard: Some(Arc::new(move || {
                    checked.load(std::sync::atomic::Ordering::Acquire)
                })),
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(2),
                accepted: Some(accepted),
            };
            let task = tokio::spawn(async move {
                let mut sink = sink;
                dispatch_action(&mut sink, action).await
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), polled)
                .await
                .unwrap()
                .unwrap();
            let receipt = if change == "dropped" {
                drop(receipt);
                None
            } else {
                Some(receipt)
            };
            if change == "revoked" {
                live.store(false, std::sync::atomic::Ordering::Release);
            }
            ready.store(true, std::sync::atomic::Ordering::Release);
            wake.lock().take().unwrap().wake();
            assert!(task.await.unwrap());
            assert_eq!(
                frames.lock().len(),
                usize::from(change == "valid"),
                "{change}必须在start_send前判定"
            );
            if let Some(receipt) = receipt {
                assert_eq!(receipt.await.unwrap(), change == "valid");
            }
        }
    }

    #[tokio::test]
    async fn onebot观察入口不能伪造发送授权_过期及未知API都不出网() {
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut sink = BackpressuredSink {
            frames: frames.clone(),
            ready,
            wake: Default::default(),
            entered: None,
        };
        for name in [
            "send_group_msg",
            "send_private_msg",
            "upload_group_file",
            "get_msg",
            "unknown",
        ] {
            assert!(
                dispatch_action(
                    &mut sink,
                    OutboundAction::observation(json!({"action":name}))
                )
                .await
            );
        }
        let mut expired = OutboundAction::observation(json!({"action":"get_login_info"}));
        expired.deadline = tokio::time::Instant::now();
        assert!(dispatch_action(&mut sink, expired).await);
        assert!(frames.lock().is_empty());
        assert!(
            dispatch_action(
                &mut sink,
                OutboundAction::observation(json!({"action":"get_login_info"}))
            )
            .await
        );
        assert_eq!(frames.lock().len(), 1);
    }

    #[test]
    fn 旧连接清理不删除新连接入口_API回查Drop后原队列guard关闭() {
        let channel = format!("native-queue-{}", uuid::Uuid::new_v4());
        let (old, _) = mpsc::unbounded_channel();
        let (new, _) = mpsc::unbounded_channel();
        action_txs().lock().insert(channel.clone(), old.clone());
        let old_registration = ActionRegistration {
            channel: channel.clone(),
            sender: old,
        };
        action_txs().lock().insert(channel.clone(), new.clone());
        drop(old_registration);
        assert!(action_tx(&channel).unwrap().same_channel(&new));
        drop(ActionRegistration {
            channel: channel.clone(),
            sender: new,
        });
        assert!(action_tx(&channel).is_none());
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let checked = live.clone();
        let action = OutboundAction {
            wire: json!({"action":"get_msg"}),
            guard: Some(Arc::new(move || {
                checked.load(std::sync::atomic::Ordering::Acquire)
            })),
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            accepted: None,
        };
        assert!(action.current());
        drop(ApiWaiterLease {
            echo: "isolated-unused-echo".into(),
            live,
        });
        assert!(!action.current());
    }

    /// 通道配置热刷新（channel-hot-reload）：连接克隆是 spawn 时的快照，
    /// fingerprint 只含凭据——凭据外的字段更新（proactiveReply/admins 等）
    /// 不重启连接。fresh_channel 必须能看到磁盘上的最新配置。
    ///（生产实测根因：proactiveReply 开启后连接仍持旧克隆，主动回复永不触发。）
    #[test]
    fn 通道热刷新_配置更新及时可见() {
        let dir = std::env::temp_dir().join(format!("exm-hotreload-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        let core = std::sync::Arc::new(exm_core::Core::create(&dir).expect("创建 Core 失败"));
        let conn_clone = Channel {
            id: "hot-ch".into(),
            kind: "napcat".into(),
            enabled: true,
            group: None,
            allowed_chats: vec![],
            admins: vec![],
            account: None,
            secret: None,
            reply_webhook: None,
            token: None,
            config: Default::default(),
            group_gate: None,
            proactive_reply: None, // 连接建立时主动回复还是关的
            proactive_rate: None,
            mention_reply: None,
            capability: "computer".into(),
            memory_isolation: false,
            created_at: exm_core::types::now_iso(),
        };
        // 首次：磁盘无配置文件 → 回落连接克隆
        assert!(!fresh_channel(&core, &conn_clone).proactive_enabled());
        // 磁盘写入新配置（proactiveReply=true + admins）
        let updated = Channel {
            proactive_reply: Some(true),
            admins: vec!["boss".into()],
            ..conn_clone.clone()
        };
        crate::platform::save_channels(&core, &[updated]).unwrap();
        // TTL 缓存直读旁路：测试不等 2s 窗口，直接清缓存再取
        *channel_cache().lock() = None;
        let fresh = fresh_channel(&core, &conn_clone);
        assert!(
            fresh.proactive_enabled(),
            "配置更新应及时可见（连接克隆不可吞噬）"
        );
        assert!(fresh.admins.iter().any(|a| a == "boss"));
        // 通道删除（磁盘清空）：回落连接克隆，收尾兼容
        crate::platform::save_channels(&core, &[]).unwrap();
        *channel_cache().lock() = None;
        assert_eq!(fresh_channel(&core, &conn_clone).id, "hot-ch");
    }

    /// 登录态分流（5.4 误报修复）：超窗零事件但近期确认在线 → ok（等待登录轮换
    /// 文案，不降级不建议重启）；登录打点过期/从未确认 → 维持 degraded 原判。
    #[test]
    fn 事件自检_在线零事件不误报重启() {
        let id = format!("napcat-selftest-{}", exm_core::types::new_id());
        note_connected(&id);
        // 拨回 31 分钟前（超窗）
        last_event_at()
            .lock()
            .insert(id.clone(), exm_core::types::now_ms() - 31 * 60 * 1000);
        // 在线确认 5 分钟前（10min 窗口内）→ 不降级，报等待登录
        last_login_ok()
            .lock()
            .insert(id.clone(), exm_core::types::now_ms() - 5 * 60 * 1000);
        check_event_silence(&id);
        let st = crate::platform::status_of(&id);
        assert_eq!(
            st.as_ref().map(|s| s.state.as_str()),
            Some("ok"),
            "在线零事件不应降级"
        );
        let detail = st.map(|s| s.detail).unwrap_or_default();
        assert!(
            detail.contains("在线") || detail.contains("轮换"),
            "文案应为等待登录/在线而非重启建议：{detail}"
        );
        assert!(!detail.contains("重启"), "不得建议重启：{detail}");

        // 登录打点 15 分钟前（10min 窗口外，视为登录态不明）→ 维持降级判
        let id2 = format!("napcat-selftest-{}", exm_core::types::new_id());
        note_connected(&id2);
        last_event_at()
            .lock()
            .insert(id2.clone(), exm_core::types::now_ms() - 31 * 60 * 1000);
        last_login_ok()
            .lock()
            .insert(id2.clone(), exm_core::types::now_ms() - 15 * 60 * 1000);
        check_event_silence(&id2);
        assert_eq!(
            crate::platform::status_of(&id2).map(|s| s.state),
            Some("degraded".into()),
            "登录态不明 + 超窗零事件应维持降级"
        );
        note_conn_reset(&id);
        note_conn_reset(&id2);
    }

    /// 假活分流（1.4）：超窗零事件 + 登录不明时——探测近期有回包 = 协议端口活，
    /// 定性「账号未登录」（指引扫码、不建议重启容器）；探测无回包 = 协议端口假死
    ///（容器假活，指引重启容器）。两类失败的修复指引必须可区分。
    #[test]
    fn 事件自检_假活与未登录分流() {
        // 分支一：探测 5 分钟前有回包（协议端口活）→ 报未登录，不提重启容器
        let id = format!("napcat-selftest-{}", exm_core::types::new_id());
        note_connected(&id);
        last_event_at()
            .lock()
            .insert(id.clone(), exm_core::types::now_ms() - 31 * 60 * 1000);
        last_probe_ok()
            .lock()
            .insert(id.clone(), exm_core::types::now_ms() - 5 * 60 * 1000);
        check_event_silence(&id);
        let st = crate::platform::status_of(&id);
        assert_eq!(
            st.as_ref().map(|s| s.state.as_str()),
            Some("degraded"),
            "登录不明应降级"
        );
        let detail = st.map(|s| s.detail).unwrap_or_default();
        assert!(
            detail.contains("未登录") && detail.contains("扫码"),
            "协议端口活应报未登录并指引扫码：{detail}"
        );
        assert!(
            !detail.contains("建议重启") && !detail.contains("重启 NapCat"),
            "端口活不得建议重启容器：{detail}"
        );
        note_conn_reset(&id);

        // 分支二：探测也无回包（协议端口假死）→ 指引重启容器
        let id2 = format!("napcat-selftest-{}", exm_core::types::new_id());
        note_connected(&id2);
        last_event_at()
            .lock()
            .insert(id2.clone(), exm_core::types::now_ms() - 31 * 60 * 1000);
        // 不写 last_probe_ok：探测从未拿到回包
        check_event_silence(&id2);
        let st2 = crate::platform::status_of(&id2);
        assert_eq!(
            st2.as_ref().map(|s| s.state.as_str()),
            Some("degraded"),
            "假活应降级"
        );
        let detail2 = st2.map(|s| s.detail).unwrap_or_default();
        assert!(
            detail2.contains("重启"),
            "协议端口假死应指引重启容器：{detail2}"
        );
        assert!(!detail2.contains("未登录"), "假活不得误报未登录：{detail2}");
        note_conn_reset(&id2);
    }

    /// 事件管道自检（D6）：连结正常 + 超窗零事件 → degraded；事件到达 → ok。
    /// 时间面用打点表直接操纵（不对表 mock 时钟）。
    #[test]
    fn 事件自检_超窗零事件降级_事件到达恢复() {
        let id = format!("napcat-selftest-{}", exm_core::types::new_id());
        // 未连结：无基线不告警
        check_event_silence(&id);
        assert_eq!(crate::platform::status_of(&id).map(|s| s.state), None);

        // 连结建基线：窗口内不告警
        note_connected(&id);
        check_event_silence(&id);
        assert_ne!(
            crate::platform::status_of(&id).map(|s| s.state),
            Some("degraded".into())
        );

        // 基线拨回 31 分钟前：超窗 → degraded
        last_event_at()
            .lock()
            .insert(id.clone(), exm_core::types::now_ms() - 31 * 60 * 1000);
        check_event_silence(&id);
        assert_eq!(
            crate::platform::status_of(&id).map(|s| s.state),
            Some("degraded".into()),
            "超窗零事件应降级"
        );

        // 限频：一小时内重复检查不再重复刷状态（detail 不变即未重报——此处只验不恐慌）
        check_event_silence(&id);

        // 事件到达 → 恢复 ok
        note_event(&id);
        assert_eq!(
            crate::platform::status_of(&id).map(|s| s.state),
            Some("ok".into()),
            "事件到达应恢复"
        );

        // 回收清打点（不残留到下个同名通道）
        note_conn_reset(&id);
        assert!(last_event_at().lock().get(&id).is_none());
    }

    /// 文本提取：数组段拼接 text；at 段转写为 `@<名字|qq>` 内联（@ 语义不丢）
    #[test]
    fn 文本提取_数组段拼接() {
        let m = json!([
            { "type": "text", "data": { "text": "帮我" } },
            { "type": "image", "data": { "url": "https://x/y.png" } },
            { "type": "text", "data": { "text": "看这张图" } },
            { "type": "at", "data": { "qq": "10086" } },
        ]);
        assert_eq!(extract_text(&m), "帮我看这张图@10086");
        // at 段带名字（NapCat 常见形态）：名字优先
        let m2 = json!([
            { "type": "at", "data": { "qq": "10086", "name": "黑星" } },
            { "type": "text", "data": { "text": " 你看这个" } },
        ]);
        assert_eq!(extract_text(&m2), "@黑星 你看这个");
        // 空白 at 段（qq/name 全缺）：不产生悬挂 @
        let m3 = json!([
            { "type": "at", "data": {} },
            { "type": "text", "data": { "text": "正文" } },
        ]);
        assert_eq!(extract_text(&m3), "正文");
        // 非数组（CQ 码字符串）走剥离路径
        assert_eq!(extract_text(&json!("看[CQ:image,id=1]这张")), "看这张");
    }

    /// @ 占位名字回查（纯函数层）：收集/替换/边界语义三面。
    /// 异步回查（get_group_member_info）依赖 WS 连接，此处锚定纯文本变换。
    #[test]
    fn at占位名字回查_收集与替换() {
        use std::collections::HashMap;
        let mut names = HashMap::new();
        names.insert("10086".to_string(), "黑星".to_string());
        // 基础替换：中文正文 + @QQ号 → @名字
        assert_eq!(
            apply_at_names("帮我看这张图@10086 你看", &names),
            "帮我看这张图@黑星 你看"
        );
        // 短数字串（<5 位）不是 QQ 占位：不替换（@100 是普通文本）
        assert_eq!(apply_at_names("第@100 名", &names), "第@100 名");
        // 未命中的 QQ 号原样保留
        assert_eq!(apply_at_names("@99999 在吗", &names), "@99999 在吗");
        // 同一人多次 @ 只替换全部
        assert_eq!(
            apply_at_names("@10086 你好，@10086 再见", &names),
            "@黑星 你好，@黑星 再见"
        );
        // 收集去重：同一 QQ 只出现一次；@ 后超长数字串整体拒收（不留残段）
        assert_eq!(
            collect_at_placeholders("@12345 @12345 @678901234567890"),
            vec!["12345".to_string()]
        );
        // 中文紧贴 @数字（字节边界场景）：名字替换不破坏多字节字符
        assert_eq!(apply_at_names("问@10086一下", &names), "问@黑星一下");
    }

    /// CQ 码剥离：完整码剥掉；未闭合码不吞后面正文；at 码转写为 @（语义保留）
    #[test]
    fn cq码剥离_未闭合不吞正文() {
        assert_eq!(strip_cq("[CQ:at,qq=1]你好"), "@1你好");
        assert_eq!(strip_cq("[CQ:at,qq=1,name=黑星]你好"), "@黑星你好");
        assert_eq!(strip_cq("a[CQ:x]b[CQ:y]c"), "abc");
        assert_eq!(strip_cq("没有码"), "没有码");
        assert_eq!(strip_cq("未闭合[CQ:at"), "未闭合[CQ:at");
    }

    /// 附件段盘型：image / file / record(→voice) 分类，缺来源的段跳过，非数组段返回空
    #[test]
    fn 附件段盘型_语音归一与来源回退() {
        let m = json!([
            { "type": "image", "data": { "url": "https://x/a.png", "file": "a.png" } },
            { "type": "record", "data": { "file": "file:///tmp/b.mp3" } },
            { "type": "file", "data": {} },
            { "type": "at", "data": { "qq": "1" } },
        ]);
        let media = collect_media(&m);
        assert_eq!(media.len(), 2, "缺来源的 file 段与 at 段不收：{media:?}");
        assert_eq!(
            media[0],
            ("image".to_string(), "https://x/a.png".to_string()),
            "url 优先"
        );
        assert_eq!(
            media[1],
            ("voice".to_string(), "file:///tmp/b.mp3".to_string()),
            "record 归一为 voice"
        );
        // CQ 码字符串形态：无结构化段 → 空（不至于误采）
        assert!(collect_media(&json!("[CQ:image,url=x]")).is_empty());
    }

    /// 提及判定回归（群里无反应根因）：数组段是 NapCat 默认上报格式，
    /// 只认 CQ 码时数组消息恒「未提及」→ 群聊唤醒门控静默全灭。
    #[test]
    fn 提及判定_数组段与cq码() {
        let self_id = Some(2511705734i64);
        // 数组段：@ 机器人本体
        let arr_hit = json!([
            { "type": "at", "data": { "qq": "2511705734" } },
            { "type": "text", "data": { "text": " 在吗" } }
        ]);
        assert!(is_mentioned(&arr_hit, self_id), "数组段 @ 机器人应判提及");
        // 数组段：@ 他人不算
        let arr_other = json!([{ "type": "at", "data": { "qq": "10086" } }]);
        assert!(!is_mentioned(&arr_other, self_id), "@ 他人不应判提及");
        // CQ 码：qq 参数命中
        let cq_hit = json!("[CQ:at,qq=2511705734] 在吗");
        assert!(is_mentioned(&cq_hit, self_id), "CQ 码 @ 机器人应判提及");
        // CQ 码：@ 他人
        let cq_other = json!("[CQ:at,qq=10086] 帮我叫他");
        assert!(!is_mentioned(&cq_other, self_id), "CQ 码 @ 他人不应判提及");
        // 无 self_id（异常上报）：CQ 码退化为「含 at 即提及」（旧行为），数组段严格不命中
        assert!(is_mentioned(&cq_hit, None));
        assert!(!is_mentioned(&arr_hit, None));
    }

    /// 提及判定补全（引用回复）：回复机器人消息与「@」同为明确点名——
    /// 回复段指向机器人上一条发言却因不带 at 段被判未提及 → 漏斗概率丢弃
    /// = 用户点名石沉大海。reply_para_ids 提取引用链 id（回查 sender 的钥匙）。
    #[test]
    fn 提及判定_引用回复段id提取() {
        // 数组段 reply：标准形态
        let arr = json!([
            { "type": "reply", "data": { "id": "12345" } },
            { "type": "text", "data": { "text": " 这个怎么用" } }
        ]);
        assert_eq!(reply_para_ids(&arr), vec!["12345".to_string()]);
        // CQ 码形态：[CQ:reply,id=12345]
        let cq = json!("[CQ:reply,id=67890] 这个呢");
        assert_eq!(reply_para_ids(&cq), vec!["67890".to_string()]);
        // 无引用：空
        assert!(reply_para_ids(&json!([{ "type": "text", "data": { "text": "hi" } }])).is_empty());
        assert!(reply_para_ids(&json!("没有回复的纯文本")).is_empty());
        // 引用链多条（多级回复）：按事件顺序全收
        let multi = json!([
            { "type": "reply", "data": { "id": "111" } },
            { "type": "reply", "data": { "id": "222" } }
        ]);
        assert_eq!(
            reply_para_ids(&multi),
            vec!["111".to_string(), "222".to_string()]
        );
    }
}

#[cfg(test)]
#[path = "napcat_reply_tests.rs"]
mod reply_tests;
