//! Channel configuration, routing, and shared state.

// ---------------------------------------------------------------- 通道网关（webhook 通道）

use super::*;
/// 支持的平台清单：
/// - `webhook` / `qq` / `wechat`：webhook 桥接语义（社区桥把消息 POST 到 inbound，回复走回调）；
/// - `telegram`：内置长轮询适配器（telegram.rs）；
/// - `qqbot`：QQ 官方机器人（q.qq.com 开放平台，WebSocket 长连接，qqbot.rs）；
/// - `napcat`：OneBot 11 实现（NapCat / Lagrange 等，正向 WebSocket，napcat.rs）；
/// - `discord`：Discord 机器人（Gateway WebSocket，discord.rs）；
/// - `slack`：Slack 应用（Socket Mode，免公网回调，slack.rs）；
/// - `matrix`：Matrix 房间（Client-Server API 长轮询 /sync，matrix.rs）；
/// - `bilibili` / `youtube`：视频平台主动观看与互动（video.rs，按配置轮询热门/关键词视频，
///   读取字幕/简介与评论 → 生成评论/回复 → 可选真发；默认 dry-run）；
/// - `rss`：RSS/Atom 订阅阅读（plugins/rss，按配置轮询新条目 → 阅读简报 → 可选推送）。
pub const CHANNEL_PLATFORMS: &[&str] = &[
    "webhook", "telegram", "qqbot", "napcat", "snowluma", "discord", "slack", "matrix", "qq",
    "wechat", "bilibili", "youtube", "rss",
];

/// 通道定义：外部消息源接入点。平台 = `type`（webhook / telegram / qqbot / napcat …）。
/// 多平台多账号：同类平台可并存多条（每条一个账号），每条可绑定不同智能体组。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Channel {
    pub id: String,
    /// 平台：webhook | telegram | qqbot | napcat | qq | wechat
    #[serde(rename = "type", default = "default_platform")]
    pub kind: String,
    #[serde(default = "default_true_channel")]
    pub enabled: bool,
    /// 账号绑定组：该账号的入站消息在此组上下文执行；缺省 = 激活组
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// 会话白名单：允许交互的会话键（Telegram chat id / QQ openid / OneBot 群号或 QQ 号；空 = 不限）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_chats: Vec<String>,
    /// 管理者账号：外部用户 ID 清单（QQ 号 / Telegram user id 等），命中即视同 admin 角色——
    /// 免配对绑定即拥有管理者判权（与绑定身份的 admin 角色同权并集）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admins: Vec<String>,
    /// 账号备注（同平台多账号时区分用途）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// webhook / qq / wechat 桥接语义：入站密钥校验
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_webhook: Option<String>,
    /// telegram 平台：BotFather 签发的 bot token
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// 平台扩展配置（新平台零结构体改动）：qqbot → appId/appSecret/sandbox；
    /// napcat → url/token。空值键不入库。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config: BTreeMap<String, String>,
    /// 群聊唤醒门控：Some(true)=群内仅提及/回复触发；None=取全局默认（config.identity.groupGateDefault）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_gate: Option<bool>,
    /// 主动回复（实验性）：群聊免 @ 时经决策模型判断是否回应。None/false = 关（仅 @ 触发）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proactive_reply: Option<bool>,
    /// 主动回复率（0~100 百分比采样）：决策口径的软权重——未命中走保守口径
    /// （仅高价值消息回），命中走标准口径；不再硬拦截消息。缺省 100 = 全量标准口径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proactive_rate: Option<u32>,
    /// 提及必回（默认开）：@ 机器人本体 / 引用回复机器人消息直接放行进完整轮次，
    /// 不经主动回复漏斗。关闭后提及消息同样走漏斗（纯陪聊场景）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention_reply: Option<bool>,
    /// 能力边界：chat = 仅聊天；tools = 可调工具（不含 computer）；computer = 完整能力。
    /// 缺省 computer：兼容旧通道配置，不改变既有接入账号的行为。
    #[serde(default = "default_channel_capability")]
    pub capability: String,
    /// 记忆隔离：false（默认）= 同组所有平台会话共享记忆；true = 本通道独立记忆分区。
    #[serde(default)]
    pub memory_isolation: bool,
    pub created_at: String,
}

pub(crate) fn default_platform() -> String {
    "webhook".into()
}
pub(crate) fn default_true_channel() -> bool {
    true
}
pub(crate) fn default_channel_capability() -> String {
    "computer".into()
}

pub(crate) fn channels_path(core: &exm_core::Core) -> std::path::PathBuf {
    core.config().data_dir.join("channels.json")
}

pub(crate) fn load_channels(core: &exm_core::Core) -> Vec<Channel> {
    std::fs::read_to_string(channels_path(core))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(crate) fn save_channels(core: &exm_core::Core, channels: &[Channel]) -> anyhow::Result<()> {
    let p = channels_path(core);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&p, serde_json::to_string_pretty(channels)?)?;
    Ok(())
}

impl Channel {
    /// 平台扩展配置读取（config 键，去除首尾空白）
    pub(crate) fn cfg(&self, key: &str) -> Option<String> {
        self.config
            .get(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    /// 群聊唤醒门控是否开启（通道级覆盖 > 全局默认）
    pub(crate) fn gate_enabled(&self, core: &exm_core::Core) -> bool {
        self.group_gate
            .unwrap_or_else(|| core.config().identity.group_gate_default)
    }

    /// 主动回复是否开启（群聊免 @ 时经决策模型判断是否回应）
    pub(crate) fn proactive_enabled(&self) -> bool {
        self.proactive_reply.unwrap_or(false)
    }

    /// 主动回复率（0~100）：决策口径软权重；非法值钳到 0~100
    pub(crate) fn proactive_rate_pct(&self) -> u32 {
        self.proactive_rate.unwrap_or(100).min(100)
    }

    /// 提及必回（默认开）：@ / 引用回复机器人直接放行，不经主动回复漏斗
    pub(crate) fn mention_reply_enabled(&self) -> bool {
        self.mention_reply.unwrap_or(true)
    }

    /// 能力边界（未知值回退完整档：老配置不因新字段失效）。
    pub(crate) fn tool_scope(&self) -> exm_core::types::ToolScope {
        exm_core::types::ToolScope::parse(&self.capability).unwrap_or_default()
    }

    /// 本通道的记忆分区键：开启隔离时与同组其他平台/网页会话互不可见。
    /// 键里带通道 id，同平台多账号也各自隔离（账号 = 一条通道）。
    pub(crate) fn memory_partition(&self, group_id: &str) -> Option<String> {
        self.memory_isolation
            .then(|| format!("{}::channel:{}", group_id, self.id))
    }
}

// ---------------------------------------------------------------- 通道运行状态

/// 通道运行状态（内置适配器上报；webhook/qq/wechat 桥接无运行时，不产生状态）
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChanStatus {
    /// ok | error
    pub state: String,
    /// 人类可读明细（机器人身份 / 最近一次错误原因）
    pub detail: String,
    /// 最近上报时刻（ISO8601）
    pub at: String,
}

pub(crate) fn chan_statuses() -> &'static Mutex<HashMap<String, ChanStatus>> {
    static S: OnceLock<Mutex<HashMap<String, ChanStatus>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 适配器上报连接状态（连上 / 断开 / 出错均覆盖写，UI 只看最近一次）
pub(crate) fn report_status(id: &str, state: &str, detail: impl Into<String>) {
    chan_statuses().lock().insert(
        id.to_string(),
        ChanStatus {
            state: state.to_string(),
            detail: detail.into(),
            at: exm_core::types::now_iso(),
        },
    );
}

/// 通道删除 / 停用时清除残留状态（下线的账号不该在状态表里阴魂不散）
pub(crate) fn clear_status(id: &str) {
    chan_statuses().lock().remove(id);
}

/// 单通道运行状态读取（连通测试的「长连接平台」口径）
pub(crate) fn status_of(id: &str) -> Option<ChanStatus> {
    chan_statuses().lock().get(id).cloned()
}

/// 通道运行状态总览（通道页状态列轮询）
pub async fn channel_status() -> impl IntoResponse {
    let snapshot = chan_statuses().lock().clone();
    Json(serde_json::to_value(snapshot).unwrap_or(Value::Null)).into_response()
}

// ---------------------------------------------------------------- QQ 官方机器人扫码绑定
// q.qq.com 的 create_bind_task / poll_bind_result 接口：出绑定二维码 → 手机 QQ 扫码
// 确认 → 轮询拿 bot_appid + botEncryptSecret（AES-256-GCM 密文，解出 appSecret）。
// 密文格式：IV(12B) + ciphertext + AuthTag(16B)，key 为创建任务时自拟的 32B 随机数。
// 参照 bili 扫码模式：出码/轮询为无副作用只读接口，凭证只回给前端填表，不落盘
// （保存通道时才随 config 入库并掩码）。

const QQBOT_BIND_HOST: &str = "q.qq.com";

/// 生成 base64 编码的 32 字节绑定密钥（create_bind_task 请求体用）。
/// 随机源用两组 UUIDv4（各 16 字节真随机，uuid 已有依赖不引 rand）。
fn bind_key() -> String {
    use base64::Engine;
    let mut buf = [0u8; 32];
    let u1 = uuid::Uuid::new_v4();
    let u2 = uuid::Uuid::new_v4();
    buf[..16].copy_from_slice(u1.as_bytes());
    buf[16..].copy_from_slice(u2.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(buf)
}

/// AES-256-GCM 解密 botEncryptSecret：base64(IV(12) + ciphertext + tag(16))
fn decrypt_bind_secret(encrypted_b64: &str, key_b64: &str) -> anyhow::Result<String> {
    use base64::Engine;
    let key = base64::engine::general_purpose::STANDARD.decode(key_b64)?;
    let data = base64::engine::general_purpose::STANDARD.decode(encrypted_b64)?;
    if key.len() != 32 || data.len() < 28 {
        anyhow::bail!("绑定密文格式非法");
    }
    type Aes256Gcm = aes_gcm::Aes256Gcm;
    use aes_gcm::aead::{Aead, KeyInit};
    let cipher = Aes256Gcm::new_from_slice(&key)?;
    let iv = &data[..12];
    let tag = &data[data.len() - 16..];
    let ct = &data[12..data.len() - 16];
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(iv);
    let mut sealed = ct.to_vec();
    sealed.extend_from_slice(tag);
    let pt = cipher
        .decrypt((&nonce).into(), sealed.as_ref())
        .map_err(|_| anyhow::anyhow!("绑定密文解密失败（密钥不匹配或数据损坏）"))?;
    Ok(String::from_utf8_lossy(&pt).to_string())
}

#[derive(serde::Deserialize)]
pub struct QQBotBindBody {
    /// 环境：production（默认）| test（test.q.qq.com；二维码 URL 恒用 q.qq.com）
    #[serde(default)]
    env: Option<String>,
}

async fn bind_post_json(url: &str, body: &Value) -> anyhow::Result<Value> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let resp = client
        .post(url)
        .json(body)
        .header("Accept", "application/json")
        .send()
        .await?;
    let status = resp.status();
    let v: Value = resp.json().await?;
    if !status.is_success() {
        anyhow::bail!("HTTP {} from {}", status, url);
    }
    Ok(v)
}

/// 出绑定任务（POST /api/channels/qqbot-bind）：返回 taskId + 连接 URL（前端渲染二维码）。
/// key 由网关生成并随 taskId 一起返回前端（轮询确认时回传用于解密）——网关无状态，
/// 不持久化绑定会话；key 只在本轮HTTP响应中存在，落到前端表单内存。
pub async fn qqbot_bind_start(Json(b): Json<QQBotBindBody>) -> impl IntoResponse {
    let host = if b.env.as_deref() == Some("test") {
        "test.q.qq.com"
    } else {
        QQBOT_BIND_HOST
    };
    let key = bind_key();
    let v = match bind_post_json(
        &format!("https://{host}/lite/create_bind_task"),
        &json!({ "key": key }),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("创建绑定任务失败：{e}") })),
            )
                .into_response()
        }
    };
    if v.get("retcode").and_then(Value::as_i64) != Some(0) {
        let msg = v
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("create_bind_task failed");
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("创建绑定任务失败：{msg}") })),
        )
            .into_response();
    }
    let task_id = v
        .pointer("/data/task_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if task_id.is_empty() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "创建绑定任务失败：缺少 task_id" })),
        )
            .into_response();
    }
    let connect_url = format!(
        "https://{QQBOT_BIND_HOST}/qqbot/openclaw/connect.html?task_id={}&source=&_wv=2",
        urlencode(&task_id)
    );
    Json(json!({ "taskId": task_id, "key": key, "url": connect_url })).into_response()
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 轮询绑定结果（GET /api/channels/qqbot-bind/:task_id?key=<bindKey>）。
/// status: 0 未扫 / 1 待确认 / 2 完成（返回解密后的 appId+appSecret）/ 3 过期。
pub async fn qqbot_bind_poll(
    axum::extract::Path(task_id): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    // Query 提取器会做 URL 解码：前端 encodeURIComponent 后的 base64 key（+/=）
    // 必须还原成原文，否则确认阶段 AES-GCM 解密会因 key 字节不符而失败。
    let key = params.get("key").cloned().unwrap_or_default();
    if task_id.is_empty() || key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "缺少 task_id 或 key" })),
        )
            .into_response();
    }
    let v = match bind_post_json(
        &format!("https://{QQBOT_BIND_HOST}/lite/poll_bind_result"),
        &json!({ "task_id": task_id }),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("轮询绑定结果失败：{e}") })),
            )
                .into_response()
        }
    };
    if v.get("retcode").and_then(Value::as_i64) != Some(0) {
        let msg = v
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("poll_bind_result failed");
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("轮询绑定结果失败：{msg}") })),
        )
            .into_response();
    }
    let status = v
        .pointer("/data/status")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if status == 2 {
        let enc = v
            .pointer("/data/bot_encrypt_secret")
            .and_then(Value::as_str)
            .unwrap_or("");
        // bot_appid 可能是字符串或数字（平台实现差异）：两种都归一成字符串
        let app_id = v
            .pointer("/data/bot_appid")
            .and_then(|x| {
                x.as_str()
                    .map(str::to_string)
                    .or_else(|| x.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        match decrypt_bind_secret(enc, &key) {
            Ok(secret) => Json(json!({
                "state": "confirmed",
                "appId": app_id,
                "appSecret": secret,
                "userOpenid": v.pointer("/data/user_openid").and_then(Value::as_str),
            }))
            .into_response(),
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        }
    } else {
        // 0 未扫 / 1 等待扫码确认（PENDING）→ 继续轮询；3 过期
        Json(json!({ "state": if status == 3 { "expired" } else { "waiting" } })).into_response()
    }
}

// ---------------------------------------------------------------- B 站扫码登录
// 出码与轮询都是无副作用的 passport 只读接口；登录态 Cookie 只在 poll 确认瞬间产生，
// 直接回给前端填表单，不落盘（保存通道时才随 config 入库并掩码）。

pub async fn bili_qr_start() -> impl IntoResponse {
    match crate::plugins::video::bili_qr_generate().await {
        Ok(s) => Json(json!({ "qrcodeKey": s.qrcode_key, "url": s.url })).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("B 站出码失败：{e:#}") })),
        )
            .into_response(),
    }
}

pub async fn bili_qr_poll(Path(qrcode_key): Path<String>) -> impl IntoResponse {
    if qrcode_key.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "缺少 qrcode_key" })),
        )
            .into_response();
    }
    match crate::plugins::video::bili_qr_poll(qrcode_key.trim()).await {
        // Ok(登录态) → 成功；Err(业务码) → 86101 未扫 / 86090 待确认 / 86083 过期
        Ok(Ok(login)) => Json(json!({
            "state": "confirmed",
            "sessdata": login.sessdata,
            "biliJct": login.bili_jct,
            "uid": login.dede_user_id,
            "uname": login.uname,
        }))
        .into_response(),
        Ok(Err(code)) => Json(json!({ "state": "waiting", "code": code })).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("B 站轮询失败：{e:#}") })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------- 通道 CRUD（脱敏回显）

/// 平台 config 中的敏感键（掩码回显；更新时掩码值 = 沿用旧值）。
/// 插件通道（经注册面声明的 kind）再并入清单 sensitive 凭据键（双源并集）。
pub(crate) fn secret_config_keys(kind: &str) -> Vec<&'static str> {
    let static_keys: &[&'static str] = match kind {
        "qqbot" => &["appSecret"],
        // napcat / snowluma 同为 OneBot 11 正向 WS：访问令牌敏感键一致
        "napcat" | "snowluma" => &["token"],
        // Slack Socket Mode 应用级令牌（xapp-）；机器人令牌走顶层 token
        "slack" => &["appToken"],
        // B 站：登录态 Cookie（SESSDATA 鉴权 / biliJct 为 CSRF）；YouTube：API Key / OAuth
        "bilibili" => &["sessdata", "biliJct"],
        "youtube" => &["apiKey", "accessToken"],
        _ => &[],
    };
    static_keys.to_vec()
}

/// 通道脱敏判定：静态表或任一已注册插件清单的 sensitive 凭据键命中即掩码。
/// （插件凭据面由 PluginChannelDecl.credentials.sensitive 声明——通道页渲染与
/// 脱敏回显共用同一清单，两边不会漂移。）
pub(crate) fn is_sensitive_config_key(kind: &str, key: &str, core: &exm_core::Core) -> bool {
    if secret_config_keys(kind).contains(&key) {
        return true;
    }
    core.plugins()
        .enabled_providers()
        .iter()
        .filter_map(|p| p.channel_provider())
        .any(|cp| {
            cp.kinds().iter().any(|k| k == kind)
                && cp
                    .credential_fields()
                    .iter()
                    .any(|f| f.sensitive && f.key == key)
        })
}

/// 通道脱敏序列化：顶层 token/secret 与平台敏感 config 键掩码回显，任何接口都不出明文密钥
pub(crate) fn channel_json(ch: &Channel, core: &exm_core::Core) -> Value {
    let mut v = serde_json::to_value(ch).unwrap_or(Value::Null);
    let Some(obj) = v.as_object_mut() else {
        return v;
    };
    let mask = Value::String(crate::llm_admin::KEY_MASK.into());
    if ch
        .secret
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        obj.insert("secret".into(), mask.clone());
    }
    if ch
        .token
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        obj.insert("token".into(), mask.clone());
    }
    if let Some(cfg) = obj.get_mut("config").and_then(|c| c.as_object_mut()) {
        let keys: Vec<String> = cfg.keys().cloned().collect();
        for k in keys {
            if ch.cfg(&k).is_some() && is_sensitive_config_key(&ch.kind, &k, core) {
                cfg.insert(k, mask.clone());
            }
        }
    }
    v
}

pub async fn list_channels(State(st): State<AppState>) -> impl IntoResponse {
    let list: Vec<Value> = load_channels(&st.core)
        .iter()
        .map(|c| channel_json(c, &st.core))
        .collect();
    Json(list).into_response()
}

/// GET /api/channels/flows：全部聊天流（控制台「外部对话」视图数据源）。
/// 按最后活跃倒序；`?channel=<id>` 过滤单通道。
#[derive(Deserialize)]
pub struct ChannelFlowsQuery {
    channel: Option<String>,
    target: Option<String>,
}

pub async fn list_channel_flows(
    State(st): State<AppState>,
    Query(q): Query<ChannelFlowsQuery>,
) -> impl IntoResponse {
    if let Some(target) = q.target.as_deref() {
        if let Err(error) = crate::operation_scope::validate(&st.core, target) { return error.into_response(); }
    }
    let channels = load_channels(&st.core);
    let flows: Vec<Value> = st
        .core
        .channel_flows(q.channel.as_deref())
        .iter()
        .filter(|flow| q.target.as_deref().is_none_or(|target| {
            if let Some(id) = &flow.active_session {
                return st.core.store.get_session(id).ok().flatten().is_some_and(|s| s.group_id == target);
            }
            channels.iter().find(|c| c.id == flow.channel_id).is_some_and(|channel|
                channel.group.as_deref().unwrap_or(&st.core.registry().active_scope()) == target)
        }))
        .map(|f| {
            json!({
                "id": f.id,
                "channelId": f.channel_id,
                "chatKey": f.chat_key,
                "displayName": if f.display_name.is_empty() { f.chat_key.clone() } else { f.display_name.clone() },
                "isGroup": f.is_group,
                "activeSession": f.active_session,
                "unread": st.core.flow_unread_count(&f.channel_id, &f.chat_key),
                "lastMessage": f.last_message,
                "lastActiveAt": f.last_active_at,
                "createdAt": f.created_at,
            })
        })
        .collect();
    Json(flows).into_response()
}

/// 流未读清零（spec experience-iteration：用户打开流绑定会话时调用）
pub async fn read_channel_flow(
    State(st): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    // 流 id = `{channelId}:{chatKey}`（channel 不含 ':'，chat_key 可能含——rsplit 拆）
    let Some((channel_id, chat_key)) = id.rsplit_once(':') else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "非法流 id（应为 channelId:chatKey）" })),
        )
            .into_response();
    };
    st.core.clear_flow_unread(channel_id, chat_key);
    Json(json!({ "ok": true })).into_response()
}

/// 流内会话切换已退役（聊天流固定单会话）：列表/改绑端点一并移除，
/// 会话复用只走流绑定（flow_active_session → ensure_flow_session_atomic）。

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelBody {
    /// 创建必填；更新走路径参数，body 可不带（缺省即空串）
    #[serde(default)]
    pub id: String,
    /// 平台：webhook（默认）| telegram | qqbot | napcat | qq | wechat
    #[serde(default)]
    pub platform: Option<String>,
    /// 账号绑定组
    #[serde(default)]
    pub group: Option<String>,
    /// 会话白名单（空 = 不限）
    #[serde(default)]
    pub allowed_chats: Option<Vec<String>>,
    /// 管理者账号（外部用户 ID 清单；判权视同 admin）
    #[serde(default)]
    pub admins: Option<Vec<String>>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub reply_webhook: Option<String>,
    /// telegram bot token
    #[serde(default)]
    pub token: Option<String>,
    /// 平台扩展配置（qqbot: appId/appSecret/sandbox；napcat: url/token）
    #[serde(default)]
    pub config: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
    /// 群聊唤醒门控（None = 取全局默认）
    #[serde(default)]
    pub group_gate: Option<bool>,
    /// 主动回复（None = 创建用关；更新不传 = 保持）
    #[serde(default)]
    pub proactive_reply: Option<bool>,
    /// 主动回复率 0~100（None = 创建用 100；更新不传 = 保持）
    #[serde(default)]
    pub proactive_rate: Option<u32>,
    /// 提及必回（None = 创建用开；更新不传 = 保持）
    #[serde(default)]
    pub mention_reply: Option<bool>,
    /// 能力边界：chat | tools | computer（None = 创建用完整档；更新不传 = 保持）
    #[serde(default)]
    pub capability: Option<String>,
    /// 记忆隔离（None = 创建用共享，更新不传 = 保持）
    #[serde(default)]
    pub memory_isolation: Option<bool>,
}

pub async fn create_channel(
    State(st): State<AppState>,
    Json(b): Json<ChannelBody>,
) -> impl IntoResponse {
    let id = b.id.trim().to_string();
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "非法通道 id" })),
        )
            .into_response();
    }
    let platform = b.platform.clone().unwrap_or_else(|| "webhook".into());
    if !CHANNEL_PLATFORMS.contains(&platform.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("不支持的平台（可选 {}）", CHANNEL_PLATFORMS.join(" / ")) })),
        )
            .into_response();
    }
    if platform == "telegram" && b.token.as_deref().is_none_or(|t| t.trim().is_empty()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "telegram 通道需要 bot token" })),
        )
            .into_response();
    }
    let config: BTreeMap<String, String> = b
        .config
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .collect();
    // 新平台必填项：qqbot 需要 appId + appSecret；napcat 需要 WS 地址
    if platform == "qqbot"
        && (config.get("appId").is_none_or(|v| v.trim().is_empty())
            || config.get("appSecret").is_none_or(|v| v.trim().is_empty()))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "qqbot 通道需要 config.appId 与 config.appSecret" })),
        )
            .into_response();
    }
    if matches!(platform.as_str(), "napcat" | "snowluma")
        && config.get("url").is_none_or(|v| v.trim().is_empty())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "napcat/snowluma 通道需要 config.url（OneBot 11 正向 WebSocket 地址）" })),
        )
            .into_response();
    }
    // discord / slack / matrix 的顶层 token 均为必填（bot token 或 access token）
    if matches!(platform.as_str(), "discord" | "slack" | "matrix")
        && b.token.as_deref().is_none_or(|t| t.trim().is_empty())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "该平台需要 token（Discord bot token / Slack bot token / Matrix access token）" })),
        )
            .into_response();
    }
    if platform == "slack" && config.get("appToken").is_none_or(|v| v.trim().is_empty()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "slack 通道需要 config.appToken（Socket Mode 应用级令牌）" })),
        )
            .into_response();
    }
    if platform == "matrix" && config.get("homeserver").is_none_or(|v| v.trim().is_empty()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "matrix 通道需要 config.homeserver（如 https://matrix.org）" })),
        )
            .into_response();
    }
    if platform == "bilibili"
        && (config.get("sessdata").is_none_or(|v| v.trim().is_empty())
            || config.get("biliJct").is_none_or(|v| v.trim().is_empty()))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "bilibili 通道需要 config.sessdata 与 config.biliJct（登录 Cookie）" })),
        )
            .into_response();
    }
    if platform == "youtube" && config.get("apiKey").is_none_or(|v| v.trim().is_empty()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "youtube 通道需要 config.apiKey（YouTube Data API v3）" })),
        )
            .into_response();
    }
    // actRole 合法性（点播评论准入：admin/member）
    if let Some(r) = config.get("actRole") {
        let r = r.trim();
        if !r.is_empty() && r != "admin" && r != "member" {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "config.actRole 须为 admin 或 member" })),
            )
                .into_response();
        }
    }
    let capability = b
        .capability
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("computer");
    if exm_core::types::ToolScope::parse(capability).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "capability 须为 chat / tools / computer" })),
        )
            .into_response();
    }
    // 绑定目标校验：组 id 或 single:<智能体id>（单智能体为默认形态）
    if let Some(g) = b.group.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if !target_exists(&st.core, g) {
            return (
                StatusCode::BAD_REQUEST,
                Json(
                    json!({ "error": "绑定的智能体或组不存在（智能体写 single:<id>，组写组 id）" }),
                ),
            )
                .into_response();
        }
    }
    let mut channels = load_channels(&st.core);
    if channels.iter().any(|c| c.id == id) {
        return (StatusCode::CONFLICT, Json(json!({ "error": "通道已存在" }))).into_response();
    }
    let ch = Channel {
        id,
        kind: platform,
        enabled: b.enabled.unwrap_or(true),
        group: b.group.clone().filter(|s| !s.trim().is_empty()),
        allowed_chats: b.allowed_chats.clone().unwrap_or_default(),
        admins: b.admins.clone().unwrap_or_default(),
        account: b.account.clone().filter(|s| !s.trim().is_empty()),
        secret: b.secret.filter(|s| !s.trim().is_empty()),
        reply_webhook: b.reply_webhook.filter(|s| !s.trim().is_empty()),
        token: b.token.filter(|s| !s.trim().is_empty()),
        config,
        group_gate: b.group_gate,
        proactive_reply: b.proactive_reply,
        proactive_rate: b.proactive_rate,
        mention_reply: b.mention_reply,
        capability: capability.to_string(),
        memory_isolation: b.memory_isolation.unwrap_or(false),
        created_at: exm_core::types::now_iso(),
    };
    channels.push(ch.clone());
    if let Err(e) = save_channels(&st.core, &channels) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    Json(channel_json(&ch, &st.core)).into_response()
}

/// 更新通道（启停 / 换组 / 换 token 等）
pub async fn update_channel(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<ChannelBody>,
) -> impl IntoResponse {
    let mut channels = load_channels(&st.core);
    let Some(ch) = channels.iter_mut().find(|c| c.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "通道不存在" })),
        )
            .into_response();
    };
    if b.enabled == Some(false) {
        // 停用即下线：清掉运行状态，避免「已停用」的账号还挂着旧状态
        clear_status(&id);
    }
    if let Some(v) = &b.enabled {
        ch.enabled = *v;
    }
    if let Some(v) = b.group_gate {
        ch.group_gate = Some(v);
    }
    if let Some(v) = b.proactive_reply {
        ch.proactive_reply = Some(v);
    }
    if let Some(v) = b.proactive_rate {
        ch.proactive_rate = Some(v.min(100));
    }
    if let Some(v) = b.mention_reply {
        ch.mention_reply = Some(v);
    }
    if let Some(v) = &b.capability {
        let cap = v.trim();
        if exm_core::types::ToolScope::parse(cap).is_none() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "capability 须为 chat / tools / computer" })),
            )
                .into_response();
        }
        ch.capability = cap.to_ascii_lowercase();
    }
    if let Some(v) = b.memory_isolation {
        ch.memory_isolation = v;
    }
    if let Some(v) = &b.group {
        ch.group = if v.trim().is_empty() {
            None
        } else {
            Some(v.clone())
        };
    }
    if let Some(v) = &b.allowed_chats {
        ch.allowed_chats = v.iter().filter(|s| !s.trim().is_empty()).cloned().collect();
    }
    // 管理者账号：整表替换（空 = 清空；条目为外部用户 ID）
    if let Some(v) = &b.admins {
        ch.admins = v.iter().filter(|s| !s.trim().is_empty()).cloned().collect();
    }
    if let Some(v) = &b.account {
        ch.account = if v.trim().is_empty() {
            None
        } else {
            Some(v.clone())
        };
    }
    // 敏感字段三态：掩码 = 沿用旧值；空 = 清除；其余 = 新值（与提供商页同一语义）
    if let Some(v) = &b.secret {
        let t = v.trim();
        if t == crate::llm_admin::KEY_MASK {
            // 掩码回传，保留旧值
        } else if t.is_empty() {
            ch.secret = None;
        } else {
            ch.secret = Some(t.to_string());
        }
    }
    if let Some(v) = &b.reply_webhook {
        ch.reply_webhook = if v.trim().is_empty() {
            None
        } else {
            Some(v.clone())
        };
    }
    if let Some(v) = &b.token {
        let t = v.trim();
        if t == crate::llm_admin::KEY_MASK {
            // 掩码回传，保留旧值
        } else if t.is_empty() {
            ch.token = None;
        } else {
            ch.token = Some(t.to_string());
        }
    }
    if let Some(v) = &b.config {
        // actRole 合法性前置校验（点播评论准入：admin/member）
        if let Some(r) = v.get("actRole") {
            let r = r.trim();
            if !r.is_empty() && r != "admin" && r != "member" {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "config.actRole 须为 admin 或 member" })),
                )
                    .into_response();
            }
        }
        // 整表替换：UI 编辑时按平台提交完整配置；启停等局部更新不带 config 即保持不变。
        // 敏感键掩码回传 = 从旧表取回原值；空值键不入库（用户清空敏感键即删除）。
        // 防误丢保护：敏感键在旧表有值而新表缺失时保留旧值——API 直接 PUT 局部
        // config（如仅 actRole）不应静默清掉登录凭据（部署实测踩坑）。
        let mut next: BTreeMap<String, String> = BTreeMap::new();
        for (k, val) in v {
            let t = val.trim();
            if t.is_empty() {
                continue;
            }
            if t == crate::llm_admin::KEY_MASK {
                if let Some(old) = ch.config.get(k) {
                    next.insert(k.clone(), old.clone());
                }
                continue;
            }
            next.insert(k.clone(), t.to_string());
        }
        for (k, old) in &ch.config {
            if !next.contains_key(k)
                && !v.contains_key(k)
                && is_sensitive_config_key(&ch.kind, k, &st.core)
            {
                next.insert(k.clone(), old.clone());
            }
        }
        ch.config = next;
    }
    let saved = ch.clone();
    match save_channels(&st.core, &channels) {
        Ok(_) => Json(channel_json(&saved, &st.core)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn delete_channel(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let mut channels = load_channels(&st.core);
    let before = channels.len();
    channels.retain(|c| c.id != id);
    if channels.len() == before {
        // 幂等 200（D4 决议推广，审计 REST P1-2）：重复删除目标已不在 → 成功
        return Json(json!({ "ok": true })).into_response();
    }
    match save_channels(&st.core, &channels) {
        Ok(_) => {
            clear_status(&id);
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboundBody {
    #[serde(default)]
    pub secret: Option<String>,
    pub text: String,
    #[serde(default)]
    pub sender_id: Option<String>,
    /// 会话键：相同键复用同一会话；缺省按 senderId；再缺省 default
    #[serde(default)]
    pub session_key: Option<String>,
    #[serde(default)]
    pub reply_webhook: Option<String>,
}

pub async fn channel_inbound(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<InboundBody>,
) -> impl IntoResponse {
    let Some(channel) = load_channels(&st.core).into_iter().find(|c| c.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "通道不存在" })),
        )
            .into_response();
    };
    if !channel.enabled {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "通道已停用" })),
        )
            .into_response();
    }
    if let Some(secret) = &channel.secret {
        if b.secret.as_deref() != Some(secret.as_str()) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "通道密钥不符" })),
            )
                .into_response();
        }
    }
    if b.text.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "text 不能为空" })),
        )
            .into_response();
    }
    // 账号绑定目标（单智能体或组）：入站消息在绑定的上下文执行（会话也归属该 scope）
    let prev_group = st.core.active_group();
    let prev_single = st.core.registry().active_single();
    let target = channel
        .group
        .clone()
        .unwrap_or_else(|| format!("{SINGLE_PREFIX}{}", default_single_id(&st.core)));
    let switched = switch_context_to(&st.core, &target);
    // 会话复用（聊天流模型）：流绑定优先——不主动切换固定复用同一会话；
    // 流无有效绑定时回落旧 title 寻址（升级迁移），再没有就开新会话并绑定流
    let key = b
        .session_key
        .clone()
        .or_else(|| b.sender_id.clone())
        .unwrap_or_else(|| "default".into());
    let title = format!("channel:{}:{}", channel.id, key);
    let scope_id = st.core.registry().active_scope();
    let session = match st
        .core
        .flow_active_session(&channel.id, &key)
        .and_then(|sid| st.core.store.get_session(&sid).ok().flatten())
        .filter(|s| s.group_id == scope_id)
        .or_else(|| {
            // 旧数据：按 title 寻址的存量会话自动认领到流上
            let legacy = st
                .core
                .list_sessions_in_group(&scope_id)
                .ok()
                .and_then(|list| list.into_iter().find(|s| s.title == title));
            if let Some(s) = &legacy {
                let _ = st.core.bind_flow_session(&channel.id, &key, &s.id);
            }
            legacy
        })
        .or_else(|| match st.core.create_session(&title) {
            Ok(s) => {
                let _ = st.core.bind_flow_session(&channel.id, &key, &s.id);
                Some(s)
            }
            Err(_) => None,
        }) {
        Some(s) => s,
        None => {
            if switched {
                restore_context(&st.core, &prev_group, &prev_single);
            }
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "会话建立失败" })),
            )
                .into_response();
        }
    };
    // 流预览回写（入站消毒后文本 → 列表展示；失败不影响执行）
    // 消毒审计：webhook 路径此处已有会话，落库挂在会话事件流（事件页可查）
    let (clean_text, findings) = crate::sanitize::sanitize_with(
        b.text.trim(),
        Some(&st.core.config().security.sanitize_rules),
    );
    if !findings.is_empty() {
        crate::sanitize::note_findings(&findings);
        st.core.orchestrator().emit(
            &session.id,
            "sanitize.finding",
            json!({
                "channel": channel.id,
                "externalId": b.sender_id.clone().unwrap_or_default(),
                "patterns": findings.iter().map(|f| f.rule).collect::<Vec<_>>(),
                "actions": findings.iter().map(|f| f.action).collect::<Vec<_>>(),
            }),
        );
    }
    let _ = st.core.touch_flow_message(&channel.id, &key, &clean_text);
    // 能力边界 + 记忆隔离：webhook 与内置适配器走同一套通道配置语义
    let tool_scope = channel.tool_scope();
    let partition = channel.memory_partition(&scope_id);
    let _ = st
        .core
        .store
        .set_session_memory_partition(&session.id, partition.as_deref());
    // 出站回调：通道级 replyWebhook 或请求级覆盖；运行结束后推送最终事件载荷
    let reply_url = b
        .reply_webhook
        .clone()
        .or_else(|| channel.reply_webhook.clone());
    if let Some(url) = reply_url {
        let core = st.core.clone();
        let sid = session.id.clone();
        let channel_id = channel.id.clone();
        let flow_key = key.clone();
        let mut rx = core.subscribe();
        tokio::spawn(async move {
            while let Ok(evt) = rx.recv().await {
                if evt.session_id != sid {
                    continue;
                }
                if evt.kind == "run.finished" || evt.kind == "run.error" {
                    let _ = reqwest::Client::new()
                        .post(&url)
                        .json(&evt.payload)
                        .send()
                        .await;
                    // 流未读 +1（与 spawn_reply 同语义）：智能体回复送达 = 用户有未读
                    core.bump_flow_unread(&channel_id, &flow_key);
                    break;
                }
            }
        });
    }
    // 202 受理，运行过程经 WS 推流；运行结束后恢复交互上下文
    // 注：消毒在上文流预览回写处完成（clean_text 复用），此处仅收束所有权
    let core = st.core.clone();
    let text = clean_text;
    let sid = session.id.clone();
    tokio::spawn(async move {
        let r = core.chat_scoped(&sid, &text, tool_scope).await;
        if switched {
            restore_context(&core, &prev_group, &prev_single);
        }
        if let Err(e) = r {
            exm_core::types::broadcast_core_event(
                &core.events,
                CoreEvent {
                    kind: "run.error".into(),
                    session_id: sid,
                    payload: json!({ "message": e.to_string() }),
                },
            );
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({ "accepted": true, "sessionId": session.id, "group": st.core.active_group() })),
    )
        .into_response()
}

#[cfg(test)]
mod qqbot_bind_tests {
    use super::decrypt_bind_secret;
    use aes_gcm::aead::{Aead, KeyInit};
    use base64::Engine;

    #[test]
    fn 扫码绑定密文按_iv_密文_tag_解密() {
        // 模拟 q.qq.com 的 botEncryptSecret：base64(IV(12) + ciphertext + tag(16))
        let key = [7u8; 32];
        let nonce = [9u8; 12];
        let cipher = aes_gcm::Aes256Gcm::new_from_slice(&key).unwrap();
        let ct = cipher
            .encrypt((&nonce).into(), b"app-secret-xyz".as_ref())
            .unwrap();
        let mut sealed = nonce.to_vec();
        sealed.extend_from_slice(&ct);
        let key_b64 = base64::engine::general_purpose::STANDARD.encode(key);
        let sealed_b64 = base64::engine::general_purpose::STANDARD.encode(sealed);
        assert_eq!(
            decrypt_bind_secret(&sealed_b64, &key_b64).unwrap(),
            "app-secret-xyz"
        );
    }

    #[test]
    fn 轮询_query_还原_url_编码的绑定密钥() {
        use axum::extract::Query;
        use std::collections::HashMap;
        let uri: axum::http::Uri = "/?key=ab%2Bcd%2Fef%3D".parse().unwrap();
        let Query(params) = Query::<HashMap<String, String>>::try_from_uri(&uri).unwrap();
        assert_eq!(params.get("key").map(String::as_str), Some("ab+cd/ef="));
    }
}
