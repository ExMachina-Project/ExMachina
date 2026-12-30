//! Model-profile endpoints for CRUD, live switching, and connectivity tests.
//! 所有档案都是 OpenAI 兼容端点（OpenAI/DeepSeek/通义/Kimi/智谱/Ollama/vLLM…），
//! 切换档案 = 更新配置并 apply_config 热重建运行时。

use crate::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use exm_core::config::{ClientIdentity, CompactionTrigger, LlmProfile, ModelEntry};
use exm_core::provider::{ChatMessage, ChatRequest, OpenAiCompatibleProvider};
use serde::Deserialize;
use serde_json::{json, Value};

/// 密钥掩码哨兵（前后端契约：更新时收到此值 = 沿用服务端旧值，不得当明文入库）
pub(crate) const KEY_MASK: &str = "***已配置***";

/// 密钥清除哨兵（前后端契约：更新时收到此值 = 显式删除该密钥。
/// 空串历史语义是「沿用旧值」（不丢已配密钥），无法表达删除意图——
/// 删除用此哨兵，部分删除（保留其余密钥）的场景只能靠它表达）
pub(crate) const KEY_CLEAR: &str = "__CLEAR__";

fn mask_key(k: &str) -> String {
    if k.trim().is_empty() {
        String::new()
    } else {
        KEY_MASK.to_string()
    }
}

fn profile_json(p: &LlmProfile) -> Value {
    let keys: Vec<Value> = p
        .api_keys
        .iter()
        .map(|k| Value::String(mask_key(k)))
        .collect();
    let models: Vec<Value> = p
        .models
        .iter()
        .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
        .collect();
    json!({
        "id": p.id, "name": p.name, "baseUrl": p.base_url,
        "revision": p.revision,
        "apiKey": mask_key(&p.api_key),
        "apiKeys": keys,
        "apiFormat": if p.api_format.is_empty() { "openai" } else { &p.api_format },
        "effectiveApiFormat": p.client_identity.effective_format(&p.api_format),
        "clientIdentity": p.client_identity,
        "model": p.model,
        "models": models,
        "fallback": p.fallback,
    })
}

/// 模型档案列表（apiKey 掩码回显）
pub async fn list_profiles(State(st): State<AppState>) -> impl IntoResponse {
    let cfg = st.core.config();
    let profiles: Vec<Value> = cfg.llm_profiles.iter().map(profile_json).collect();
    Json(json!({ "active": cfg.active_profile, "mock": cfg.use_mock, "profiles": profiles }))
        .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmProfileBody {
    #[serde(default)]
    pub id: Option<String>,
    /// 客户端读取档案时的原版本；存在时必须匹配，显式策略更新不得省略。
    #[serde(default)]
    pub expected_revision: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    /// 多 Key 池：明文 = 新键；掩码哨兵 = 兼容旧客户端按序数沿用；{"keep": i} = 沿用旧池第 i 把键
    #[serde(default)]
    pub api_keys: Option<Vec<ApiKeyEntry>>,
    /// 显式清空全部密钥（主 Key + Key 池）：true 时 api_key/api_keys 的沿用语义失效。
    /// 此前空字符串被当「沿用旧值」，删掉密钥行保存后密钥永远清不掉——删除必须是显式意图。
    #[serde(default)]
    pub clear_keys: bool,
    #[serde(default)]
    pub api_format: Option<String>,
    /// 缺省沿用旧身份；传默认对象显式关闭。
    #[serde(default)]
    pub client_identity: Option<ClientIdentity>,
    #[serde(default)]
    pub model: Option<String>,
    /// 模型清单（模型名 + 视觉/语音能力开关）；缺省 = 沿用旧清单
    #[serde(default)]
    pub models: Option<Vec<ModelEntryBody>>,
    /// 失败回退：下一个档案 id（空串清除；缺省 = 沿用）
    #[serde(default)]
    pub fallback: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelEntryBody {
    pub model: String,
    #[serde(default)]
    pub vision: Option<bool>,
    #[serde(default)]
    pub audio: Option<bool>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub purposes: Option<Vec<exm_core::model_routing::ModelPurpose>>,
    #[serde(default)]
    pub cost: Option<exm_core::model_routing::ModelCost>,
    #[serde(default)]
    pub usage_notes: Option<String>,
    #[serde(default)]
    pub auto_eligible: Option<bool>,
    /// 省略沿用该档案同名模型的旧策略；显式继承清除，null 不代表保留。
    #[serde(
        default,
        deserialize_with = "exm_core::config::deserialize_compaction_trigger"
    )]
    pub compaction_trigger: Option<CompactionTrigger>,
}

/// Key 池条目：结构化提交让「沿用位」携带旧池引用（删行/插行后不串位），纯掩码字符串保持兼容
#[derive(Deserialize)]
#[serde(untagged)]
pub enum ApiKeyEntry {
    /// 明文新键，或掩码哨兵（按「第 n 个掩码沿用旧池第 n 把键」序数对位）
    Text(String),
    /// 沿用旧池第 keep 把键（0 起）
    Keep { keep: usize },
}

fn profile_revision_matches(existing: Option<&LlmProfile>, body: &LlmProfileBody) -> bool {
    match body.expected_revision.as_deref() {
        Some(revision) => {
            !revision.is_empty() && existing.is_some_and(|profile| profile.revision == revision)
        }
        None => {
            // 旧客户端省略新字段仍可局部更新；不能借此为显式策略重签读取基线。
            !existing.is_some_and(|_| {
                body.models.as_ref().is_some_and(|models| {
                    models
                        .iter()
                        .any(|model| model.compaction_trigger.is_some())
                })
            })
        }
    }
}

fn validate_model_input(models: Option<&[ModelEntryBody]>) -> Result<(), &'static str> {
    for model in models.unwrap_or_default() {
        if model.compaction_trigger.is_some() {
            exm_core::config::validate_compaction_identity(&model.model)?;
        }
    }
    Ok(())
}

fn config_write_error(error: anyhow::Error) -> axum::response::Response {
    if let Some(device) = error.downcast_ref::<exm_core::device::DeviceError>() {
        if device.category == exm_core::device::DeviceErrorCategory::CommitUnconfirmed {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "ok":false,"code":"device_commit_unconfirmed","requestId":device.request_id,
                    "commitUnconfirmed":true,"replayAllowed":false,"retryAutomatically":false,
                    "error":"设备配置或连接回收待核验；禁止自动重试，请离线核验"
                })),
            )
                .into_response();
        }
    }
    if error.is::<exm_core::ConfigRevisionConflict>() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok":false,"code":"config_revision_conflict","commitUnconfirmed":false,
                "replayAllowed":false,"retryAutomatically":false,
                "error":"配置或设备授权已变化；未覆盖新配置，请显式重读后重新确认"
            })),
        )
            .into_response();
    }
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error":error.to_string()})),
    )
        .into_response()
}

fn resolve_profile_input(existing: Option<&LlmProfile>, v: &LlmProfileBody) -> LlmProfile {
    // 显式清空优先：clearKeys=true 时主 Key 与 Key 池一律置空（删除密钥的保存语义）
    let key = if v.clear_keys {
        String::new()
    } else {
        match v.api_key.as_deref() {
            Some(KEY_MASK) | None => existing.map(|e| e.api_key.clone()).unwrap_or_default(),
            Some(KEY_CLEAR) => String::new(), // 显式清除主 Key（保留池）
            Some(k) if k.trim().is_empty() => {
                existing.map(|e| e.api_key.clone()).unwrap_or_default()
            }
            Some(k) => k.to_string(),
        }
    };
    // Key 池：明文 = 新键；{"keep": i} = 沿用旧池第 i 把键（结构化，删行/插行后不串位）；
    // 掩码哨兵 = 兼容旧客户端，按「第 n 个掩码沿用旧池第 n 把有效键」序数对位。
    // clearKeys 时整池跳过（清空优先于一切沿用引用）
    let mut api_keys: Vec<String> = Vec::new();
    // 首键来源标记：区分「污染数据经沿用再现」与「用户明文显式输入同串」——收敛只删前者
    let mut first_key_from_plain = false;
    if let Some(list) = &v.api_keys {
        if !v.clear_keys {
            let old_pool: Vec<&String> = existing
                .map(|e| e.api_keys.iter().filter(|k| !k.trim().is_empty()).collect())
                .unwrap_or_default();
            let mut text_mask_seq = 0usize;
            for k in list {
                match k {
                    ApiKeyEntry::Keep { keep } => {
                        if let Some(old_k) = old_pool.get(*keep) {
                            api_keys.push((*old_k).clone());
                        }
                    }
                    ApiKeyEntry::Text(s) if s == KEY_MASK => {
                        if let Some(old_k) = old_pool.get(text_mask_seq) {
                            api_keys.push((*old_k).clone());
                        }
                        text_mask_seq += 1;
                    }
                    ApiKeyEntry::Text(s) if s == KEY_CLEAR => {
                        // 显式删除该池位：跳过（不沿用旧键、不入新键、不占掩码序数）
                    }
                    ApiKeyEntry::Text(s) if !s.trim().is_empty() => {
                        if api_keys.is_empty() {
                            first_key_from_plain = true;
                        }
                        api_keys.push(s.clone());
                    }
                    ApiKeyEntry::Text(_) => {}
                }
            }
        }
    }
    // 兜底沿用：仅当「前端没有提供任何行级意图」时才沿用旧池——
    // apiKeys 缺省（None）或空列表 = 旧客户端/未提供，保持不丢密钥；
    // apiKeys 非空但解析为空（全是 CLEAR 删除哨兵）= 用户删光了池行，显式意图，如实清空。
    let pool_intent_given = v.api_keys.as_ref().is_some_and(|l| !l.is_empty());
    if api_keys.is_empty() && !v.clear_keys && !pool_intent_given {
        api_keys = existing.map(|e| e.api_keys.clone()).unwrap_or_default();
        first_key_from_plain = false; // 档案整体沿用，首键不是明文输入
    }
    // 重复首键收敛（Key 变两把修复）：污染数据形态是「主 Key == 池[0] 且来自 keep/掩码沿用」。
    // 仅当首键经沿用再现（非明文输入）且与主 Key 同串时剔除——用户明文输入与主 Key 同串
    // 是显式行为（比如故意放两把做热备），保留。
    // 局部更新未提交密钥时完整保留旧池，包括用户显式录入的同值首键。
    if (pool_intent_given || v.api_key.is_some())
        && !first_key_from_plain
        && api_keys.first().is_some_and(|k| *k == key)
    {
        api_keys.remove(0);
    }
    // 模型清单：缺省沿用旧清单；提交时空值模型名剔除。默认模型若不在清单中自动补入（能力未标记）。
    let mut models: Vec<ModelEntry> = match &v.models {
        Some(list) => list
            .iter()
            .map(|m| {
                let old = existing
                    .and_then(|p| p.models.iter().find(|entry| entry.model == m.model.trim()))
                    .cloned()
                    .unwrap_or_default();
                ModelEntry {
                    model: m.model.trim().to_string(),
                    vision: m.vision.unwrap_or(old.vision),
                    audio: m.audio.unwrap_or(old.audio),
                    context_window: m.context_window.unwrap_or(old.context_window),
                    purposes: m.purposes.clone().unwrap_or(old.purposes),
                    cost: m.cost.unwrap_or(old.cost),
                    usage_notes: m.usage_notes.clone().unwrap_or(old.usage_notes),
                    auto_eligible: m.auto_eligible.unwrap_or(old.auto_eligible),
                    compaction_trigger: m
                        .compaction_trigger
                        .or(old.compaction_trigger)
                        .filter(|trigger| !trigger.is_inherit()),
                }
            })
            .filter(|m| !m.model.is_empty())
            .collect(),
        None => existing.map(|e| e.models.clone()).unwrap_or_default(),
    };
    let model_name = v
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| existing.map(|e| e.model.clone()).unwrap_or_default());
    if !model_name.is_empty() && !models.iter().any(|m| m.model == model_name) {
        models.insert(
            0,
            existing
                .and_then(|profile| {
                    profile
                        .models
                        .iter()
                        .find(|model| model.model == model_name)
                })
                .cloned()
                .unwrap_or_else(|| ModelEntry {
                    model: model_name.clone(),
                    ..Default::default()
                }),
        );
    }
    LlmProfile {
        id: v
            .id
            .clone()
            .unwrap_or_else(|| existing.map(|e| e.id.clone()).unwrap_or_default()),
        revision: String::new(),
        name: v.name.clone().unwrap_or_else(|| {
            existing
                .map(|e| e.name.clone())
                .unwrap_or_else(|| "未命名".into())
        }),
        base_url: v
            .base_url
            .clone()
            .unwrap_or_else(|| existing.map(|e| e.base_url.clone()).unwrap_or_default()),
        api_key: key,
        api_keys,
        models,
        api_format: v
            .api_format
            .clone()
            .unwrap_or_else(|| existing.map(|e| e.api_format.clone()).unwrap_or_default()),
        client_identity: v.client_identity.clone().unwrap_or_else(|| {
            existing
                .map(|e| e.client_identity.clone())
                .unwrap_or_default()
        }),
        model: model_name,
        fallback: match v.fallback.as_deref() {
            None => existing.and_then(|e| e.fallback.clone()),
            Some(f) if f.trim().is_empty() => None,
            Some(f) => Some(f.trim().to_string()),
        },
    }
}

/// 新增/更新档案；若更新的是生效档案则同步热生效
pub async fn save_profile(
    State(st): State<AppState>,
    Json(b): Json<LlmProfileBody>,
) -> impl IntoResponse {
    let expected = st.core.config();
    let mut cfg = (*expected).clone();
    let existing =
        b.id.as_deref()
            .and_then(|id| cfg.llm_profiles.iter().find(|p| p.id == id));
    if let Err(error) = st.core.preflight_config_snapshot(&expected) {
        return config_write_error(error);
    }
    if !profile_revision_matches(existing, &b) {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok":false,"code":"llm_profile_revision_conflict",
                "commitUnconfirmed":false,"replayAllowed":false,"retryAutomatically":false,
                "error":"档案读取版本缺失或已变化；未写入，请显式重读后重新确认"
            })),
        )
            .into_response();
    }
    if let Err(error) = validate_model_input(b.models.as_deref()) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":error}))).into_response();
    }
    let mut profile = resolve_profile_input(existing, &b);
    if profile.id.is_empty() {
        profile.id = format!("p{}", &exm_core::types::new_id()[..6]);
    }
    if profile.base_url.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "baseUrl 不能为空" })),
        )
            .into_response();
    }
    if let Err(error) = profile.client_identity.request_headers() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": error.to_string() })),
        )
            .into_response();
    }
    if let Err(error) = exm_core::config::validate_compaction_models(&profile.models) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":error}))).into_response();
    }
    if profile.models.iter().any(|model| {
        model
            .compaction_trigger
            .is_some_and(|trigger| !trigger.is_inherit())
    }) {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "code":"compaction_trigger_unavailable",
                "error":"逐模型触发的计数、发布与预算运行时尚未就绪，未保存覆盖",
                "retryAutomatically":false
            })),
        )
            .into_response();
    }
    if profile.models.len() > 1000
        || profile.models.iter().any(|m| {
            m.model.len() > 256 || m.usage_notes.chars().count() > 2000 || m.purposes.len() > 11
        })
    {
        return (StatusCode::BAD_REQUEST,Json(json!({"error":"模型目录最多 1000 项，模型名最多 256 字节，适用场景最多 2000 字符，用途最多 11 项"}))).into_response();
    }
    // 仅修改目录时保留运行中生效的环境覆盖、默认模型和密钥池。
    let connection_changed = existing.is_none_or(|old| {
        old.base_url != profile.base_url
            || old.api_key != profile.api_key
            || old.api_keys != profile.api_keys
            || old.api_format != profile.api_format
            || old.client_identity != profile.client_identity
            || old.model != profile.model
    });
    if let Some(slot) = cfg.llm_profiles.iter_mut().find(|p| p.id == profile.id) {
        *slot = profile.clone();
    } else {
        cfg.llm_profiles.push(profile.clone());
    }
    if cfg.active_profile == profile.id && connection_changed {
        // 与 activate_profile 同口径：清空键剔除 + 主 Key 补位 + 与主 Key 同串去重
        let mut keys: Vec<String> = profile
            .api_keys
            .iter()
            .filter(|k| !k.trim().is_empty() && **k != profile.api_key)
            .cloned()
            .collect();
        if keys.is_empty() && !profile.api_key.trim().is_empty() {
            keys.push(profile.api_key.clone());
        }
        cfg.llm = exm_core::config::LlmConfig {
            base_url: profile.base_url.clone(),
            api_key: profile.api_key.clone(),
            api_keys: keys,
            api_format: profile.api_format.clone(),
            client_identity: profile.client_identity.clone(),
            model: profile.model.clone(),
        };
    }
    cfg.use_mock = cfg.use_mock || exm_core::config::mock_enabled_from_env();
    match st.core.apply_config_snapshot_if_current(&expected, cfg) {
        Ok(committed) => {
            let saved = committed
                .llm_profiles
                .iter()
                .find(|saved| saved.id == profile.id)
                .expect("本次配置发布保留了已验证的档案");
            Json(
                json!({ "ok": true, "id": saved.id, "mock": committed.use_mock,
                "revision":saved.revision }),
            )
            .into_response()
        }
        Err(error) => config_write_error(error),
    }
}

pub async fn delete_profile(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let expected = st.core.config();
    let mut cfg = (*expected).clone();
    if cfg.llm_profiles.len() <= 1 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "至少保留一个模型档案" })),
        )
            .into_response();
    }
    let Some(pos) = cfg.llm_profiles.iter().position(|p| p.id == id) else {
        // 幂等 200（D4 决议推广，审计 REST P1-2）：重复删除目标已不在 → 成功
        return Json(json!({ "ok": true })).into_response();
    };
    cfg.llm_profiles.remove(pos);
    if cfg.active_profile == id {
        let first = cfg.llm_profiles[0].clone();
        cfg.active_profile = first.id.clone();
        let mut keys = first.api_keys.clone();
        if keys.is_empty() && !first.api_key.trim().is_empty() {
            keys.push(first.api_key.clone());
        }
        cfg.llm = exm_core::config::LlmConfig {
            base_url: first.base_url.clone(),
            api_key: first.api_key.clone(),
            api_keys: keys,
            api_format: first.api_format.clone(),
            client_identity: first.client_identity.clone(),
            model: first.model.clone(),
        };
    }
    cfg.use_mock = cfg.use_mock || exm_core::config::mock_enabled_from_env();
    let active = cfg.active_profile.clone();
    match st.core.apply_config_if_current(&expected, cfg) {
        Ok(_) => Json(json!({ "ok": true, "active": active })).into_response(),
        Err(error) if error.downcast_ref::<exm_core::device::DeviceError>().is_some_and(|error|
            error.category == exm_core::device::DeviceErrorCategory::CommitUnconfirmed) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok":false,"code":"device_commit_unconfirmed",
                "requestId":error.downcast_ref::<exm_core::device::DeviceError>().and_then(|error| error.request_id.as_deref()),
                "commitUnconfirmed":true,"replayAllowed":false,"retryAutomatically":false,
                "error":"设备配置或连接回收待核验；禁止自动重试，请离线核验"})),
        ).into_response(),
        Err(error) if error.is::<exm_core::ConfigRevisionConflict>() => (
            StatusCode::CONFLICT,
            Json(json!({"ok":false,"code":"config_revision_conflict","commitUnconfirmed":false,
                "replayAllowed":false,"retryAutomatically":false,
                "error":"配置或设备授权已变化；未覆盖新配置，请显式重读后重新确认"})),
        ).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 切换生效档案（热生效：重建 Provider / Runtime / Orchestrator）
pub async fn activate_profile(
    State(st): State<AppState>,
    Json(b): Json<LlmProfileBody>,
) -> impl IntoResponse {
    let Some(id) = b.id.clone() else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "需要 id" }))).into_response();
    };
    let expected = st.core.config();
    let mut cfg = (*expected).clone();
    let Some(p) = cfg.llm_profiles.iter().find(|p| p.id == id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "档案不存在" })),
        )
            .into_response();
    };
    cfg.active_profile = p.id.clone();
    let mut keys = p.api_keys.clone();
    // 池空时主 Key 补位（Key 轮换需要非空池）；主 Key 已在池中（历史污染数据）则去重
    keys.retain(|k| !k.trim().is_empty() && *k != p.api_key);
    if keys.is_empty() && !p.api_key.trim().is_empty() {
        keys.push(p.api_key.clone());
    }
    cfg.llm = exm_core::config::LlmConfig {
        base_url: p.base_url,
        api_key: p.api_key,
        api_keys: keys,
        api_format: p.api_format.clone(),
        client_identity: p.client_identity.clone(),
        model: p.model,
    };
    cfg.use_mock = cfg.use_mock || exm_core::config::mock_enabled_from_env();
    match st.core.apply_config_if_current(&expected, cfg) {
        Ok(_) => {
            Json(json!({ "ok": true, "active": id, "mock": st.core.is_mock() })).into_response()
        }
        Err(error) if error.downcast_ref::<exm_core::device::DeviceError>().is_some_and(|error|
            error.category == exm_core::device::DeviceErrorCategory::CommitUnconfirmed) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok":false,"code":"device_commit_unconfirmed",
                "requestId":error.downcast_ref::<exm_core::device::DeviceError>().and_then(|error| error.request_id.as_deref()),
                "commitUnconfirmed":true,"replayAllowed":false,"retryAutomatically":false,
                "error":"设备配置或连接回收待核验；禁止自动重试，请离线核验"})),
        ).into_response(),
        Err(error) if error.is::<exm_core::ConfigRevisionConflict>() => (
            StatusCode::CONFLICT,
            Json(json!({"ok":false,"code":"config_revision_conflict","commitUnconfirmed":false,
                "replayAllowed":false,"retryAutomatically":false,
                "error":"配置或设备授权已变化；未覆盖新配置，请显式重读后重新确认"})),
        ).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 连通测试：复用真实请求与响应解析（16 token，30s 超时），草稿不落盘。
pub async fn test_profile(
    State(st): State<AppState>,
    Json(b): Json<LlmProfileBody>,
) -> impl IntoResponse {
    let cfg = st.core.config();
    let profile = match &b.id {
        Some(id) => cfg.llm_profiles.iter().find(|p| p.id == *id).cloned(),
        None => Some(LlmProfile {
            id: "resolved".into(),
            revision: String::new(),
            name: "resolved".into(),
            base_url: cfg.llm.base_url.clone(),
            api_key: cfg.llm.api_key.clone(),
            api_keys: cfg.llm.api_keys.clone(),
            api_format: cfg.llm.api_format.clone(),
            client_identity: cfg.llm.client_identity.clone(),
            model: cfg.llm.model.clone(),
            models: Vec::new(),
            fallback: None,
        }),
    };
    let Some(saved) = profile else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "档案不存在" })),
        )
            .into_response();
    };
    let p = resolve_profile_input(Some(&saved), &b);
    // 探针密钥：主 Key 优先，为空则回落 Key 池首键（与连通测试对齐已配置的键）
    let probe_key = if p.api_key.trim().is_empty() {
        p.api_keys.first().cloned().unwrap_or_default()
    } else {
        p.api_key.clone()
    };
    if probe_key.trim().is_empty() {
        return Json(
            json!({ "ok": false, "configured": false, "message": "该档案尚未配置 API Key" }),
        )
        .into_response();
    }
    let provider = match OpenAiCompatibleProvider::with_format(&p.base_url, vec![], &p.api_format)
        .with_client_identity(&p.client_identity)
    {
        Ok(provider) => provider,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": error.to_string() })),
            )
                .into_response()
        }
    };
    let mut request = ChatRequest::new(&p.model, vec![ChatMessage::user("ping")]);
    request.max_tokens = Some(16);
    let stream = provider.chat_uses_stream();
    let rb = provider.chat_http_request(&probe_key, &request, stream);
    let preview = provider.identity_preview(&p.model);
    let t0 = std::time::Instant::now();
    let resp = rb.timeout(std::time::Duration::from_secs(30)).send().await;
    match resp {
        Ok(r) => {
            let status = r.status().as_u16();
            let result = if (200..300).contains(&status) {
                provider
                    .parse_chat_http_response(r, stream)
                    .await
                    .map(|_| ())
                    .map_err(|_| anyhow::anyhow!("上游响应无效、未完成或包含错误事件"))
            } else {
                let body = r.text().await.unwrap_or_default();
                Err(anyhow::anyhow!(
                    OpenAiCompatibleProvider::rejected_request_summary(status, &body)
                ))
            };
            let latency_ms = t0.elapsed().as_millis() as u64;
            Json(json!({
                "ok": result.is_ok(),
                "status": status,
                "latencyMs": latency_ms,
                "identity": preview,
                "error": result.err().map(|error| error.to_string()),
            }))
            .into_response()
        }
        Err(error) => {
            let error = OpenAiCompatibleProvider::transport_error("模型服务连通测试失败", error);
            Json(json!({ "ok": false, "latencyMs": t0.elapsed().as_millis() as u64, "identity":preview,"error": error.to_string() })).into_response()
        }
    }
}

/// A local preview never contacts the upstream or returns authentication headers.
pub async fn preview_identity(
    State(st): State<AppState>,
    Json(body): Json<LlmProfileBody>,
) -> axum::response::Response {
    let config = st.core.config();
    let existing = body
        .id
        .as_ref()
        .and_then(|id| config.llm_profiles.iter().find(|profile| &profile.id == id));
    if body.id.is_some() && existing.is_none() {
        return (StatusCode::NOT_FOUND, Json(json!({"error":"档案不存在"}))).into_response();
    }
    let profile = resolve_profile_input(existing, &body);
    match OpenAiCompatibleProvider::with_format(&profile.base_url, vec![], &profile.api_format)
        .with_client_identity(&profile.client_identity)
    {
        Ok(provider) => Json(provider.identity_preview(&profile.model)).into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":error.to_string()})),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------- 能力模型槽位

/// 能力模型总览：语音合成 / 语音转述 / 视觉转述 / 嵌入。
/// 嵌入与「记忆」页的语义检索是同一字段（memory.semanticModel），两处入口等价。
pub async fn get_capabilities(State(st): State<AppState>) -> impl IntoResponse {
    let cfg = st.core.config();
    Json(json!({
        "speech": cfg.speech_model,
        "transcribe": cfg.stt_model,
        "visionRelay": cfg.vision_relay_model,
        "embedding": cfg.memory_semantic_model,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesBody {
    #[serde(default)]
    pub speech: Option<String>,
    #[serde(default)]
    pub transcribe: Option<String>,
    #[serde(default)]
    pub vision_relay: Option<String>,
    #[serde(default)]
    pub embedding: Option<String>,
}

/// 更新能力模型槽位（"档案ID" 或 "档案ID/模型名"；空串 = 清除回落默认；缺省 = 沿用）
pub async fn put_capabilities(
    State(st): State<AppState>,
    Json(b): Json<CapabilitiesBody>,
) -> impl IntoResponse {
    let expected = st.core.config();
    let mut cfg = (*expected).clone();
    if let Some(v) = b.speech {
        cfg.speech_model = v.trim().to_string();
    }
    if let Some(v) = b.transcribe {
        cfg.stt_model = v.trim().to_string();
    }
    if let Some(v) = b.vision_relay {
        cfg.vision_relay_model = v.trim().to_string();
    }
    if let Some(v) = b.embedding {
        cfg.memory_semantic_model = v.trim().to_string();
    }
    cfg.use_mock = cfg.use_mock || exm_core::config::mock_enabled_from_env();
    match st.core.apply_config_if_current(&expected, cfg) {
        Ok(_) => {
            let cfg = st.core.config();
            Json(json!({
                "ok": true,
                "speech": cfg.speech_model,
                "transcribe": cfg.stt_model,
                "visionRelay": cfg.vision_relay_model,
                "embedding": cfg.memory_semantic_model,
            }))
            .into_response()
        }
        Err(error) if error.downcast_ref::<exm_core::device::DeviceError>().is_some_and(|error|
            error.category == exm_core::device::DeviceErrorCategory::CommitUnconfirmed) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok":false,"code":"device_commit_unconfirmed",
                "requestId":error.downcast_ref::<exm_core::device::DeviceError>().and_then(|error| error.request_id.as_deref()),
                "commitUnconfirmed":true,"replayAllowed":false,"retryAutomatically":false,
                "error":"设备配置或连接回收待核验；禁止自动重试，请离线核验"})),
        ).into_response(),
        Err(error) if error.is::<exm_core::ConfigRevisionConflict>() => (
            StatusCode::CONFLICT,
            Json(json!({"ok":false,"code":"config_revision_conflict","commitUnconfirmed":false,
                "replayAllowed":false,"retryAutomatically":false,
                "error":"配置或设备授权已变化；未覆盖新配置，请显式重读后重新确认"})),
        ).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/llm/profiles", get(list_profiles).post(save_profile))
        .route(
            "/api/llm/profiles/:id",
            axum::routing::delete(delete_profile),
        )
        .route("/api/llm/active", axum::routing::put(activate_profile))
        .route("/api/llm/test", post(test_profile))
        .route("/api/llm/identity", post(preview_identity))
        .route("/api/llm/models", post(list_provider_models))
        .route(
            "/api/llm/capabilities",
            axum::routing::get(get_capabilities).put(put_capabilities),
        )
}

// ---------------------------------------------------------------- 远端模型清单拉取（模型页「获取可用模型」）

#[cfg(test)]
#[path = "llm_admin/compaction_tests.rs"]
mod compaction_tests;

/// 拉取端点的可用模型清单：按档案 id 解析（沿用已存密钥，掩码语义安全）或显式端点+明文密钥。
/// openai → GET /models；anthropic → GET /v1/models；gemini → GET /v1beta/models；
/// azure（deployment 自管，无清单 API）与未知协议返回空清单 + 说明。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListModelsBody {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_format: Option<String>,
    #[serde(default)]
    pub client_identity: Option<ClientIdentity>,
}

pub async fn list_provider_models(
    State(st): State<AppState>,
    Json(b): Json<ListModelsBody>,
) -> impl IntoResponse {
    let cfg = st.core.config();
    let (base, probe_key, fmt, identity) = if let Some(id) = &b.id {
        let Some(p) = cfg.llm_profiles.iter().find(|p| p.id == *id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "档案不存在" })),
            )
                .into_response();
        };
        let key = if p.api_key.trim().is_empty() {
            p.api_keys.first().cloned().unwrap_or_default()
        } else {
            p.api_key.clone()
        };
        (
            p.base_url.trim_end_matches('/').to_string(),
            key,
            if p.api_format.is_empty() {
                "openai".into()
            } else {
                p.api_format.clone()
            },
            b.client_identity
                .clone()
                .unwrap_or_else(|| p.client_identity.clone()),
        )
    } else {
        let base = b
            .base_url
            .clone()
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string();
        if base.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "baseUrl 不能为空" })),
            )
                .into_response();
        }
        (
            base,
            b.api_key.clone().unwrap_or_default(),
            b.api_format.clone().unwrap_or_else(|| "openai".into()),
            b.client_identity.clone().unwrap_or_default(),
        )
    };
    let provider = match OpenAiCompatibleProvider::with_format(&base, vec![], &fmt)
        .with_client_identity(&identity)
    {
        Ok(provider) => provider,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": error.to_string() })),
            )
                .into_response()
        }
    };
    let identity_headers = provider.request_identity_headers();
    let base = provider.api_base();
    let fmt = identity.effective_format(&fmt);
    if probe_key.trim().is_empty() {
        return Json(json!({ "ok": false, "configured": false, "models": [], "message": "尚未配置 API Key" }))
            .into_response();
    }
    let client = reqwest::Client::new();
    let rb = match fmt {
        "anthropic" if base.ends_with("/v1") => client
            .get(format!("{base}/models"))
            .header("x-api-key", &probe_key)
            .header("anthropic-version", "2023-06-01"),
        "anthropic" => client
            .get(format!("{base}/v1/models"))
            .header("x-api-key", &probe_key)
            .header("anthropic-version", "2023-06-01"),
        "gemini" => client
            .get(format!("{base}/v1beta/models"))
            .query(&[("key", &probe_key)]),
        "azure" => {
            return Json(json!({
                "ok": true, "models": [],
                "message": "Azure 的模型 = 部署名（deployment），请手动填写部署清单"
            }))
            .into_response()
        }
        _ => client.get(format!("{base}/models")).bearer_auth(&probe_key),
    };
    let resp = rb
        .headers(identity_headers)
        .timeout(std::time::Duration::from_secs(12))
        .send()
        .await;
    match resp {
        Ok(r) => {
            let status = r.status().as_u16();
            let Ok(body) = r.text().await else {
                return Json(json!({ "ok": false, "models": [], "error": "响应读取失败" }))
                    .into_response();
            };
            if !(200..300).contains(&status) {
                return Json(json!({
                    "ok": false, "status": status, "models": [],
                    "error": body.chars().take(300).collect::<String>(),
                }))
                .into_response();
            }
            // 三种响应形态归一为模型名字符串数组
            let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut models: Vec<String> = Vec::new();
            if let Some(list) = v.get("data").and_then(|d| d.as_array()) {
                for m in list {
                    if let Some(id) = m.get("id").and_then(|x| x.as_str()) {
                        models.push(id.to_string());
                    }
                }
            }
            if let Some(list) = v.get("models").and_then(|d| d.as_array()) {
                for m in list {
                    // gemini: "models/gemini-2.5-flash" → "gemini-2.5-flash"
                    if let Some(name) = m.get("name").and_then(|x| x.as_str()) {
                        models.push(name.trim_start_matches("models/").to_string());
                    }
                }
            }
            models.sort();
            models.dedup();
            Json(json!({ "ok": true, "models": models })).into_response()
        }
        Err(e) => {
            Json(json!({ "ok": false, "models": [], "error": e.to_string() })).into_response()
        }
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;

    fn existing() -> LlmProfile {
        LlmProfile {
            id: "p1".into(),
            revision: String::new(),
            name: "测试档案".into(),
            base_url: "https://api.test.com/v1".into(),
            api_key: "sk-main".into(),
            api_keys: vec!["sk-pool-1".into(), "sk-pool-2".into()],
            models: vec![],
            api_format: "openai".into(),
            client_identity: ClientIdentity::default(),
            model: "m1".into(),
            fallback: None,
        }
    }

    fn body(json: serde_json::Value) -> LlmProfileBody {
        serde_json::from_value(json).unwrap()
    }

    /// 删除密钥保存无效的回归：clearKeys=true 时主 Key 与 Key 池全部清空
    #[test]
    fn 密钥解析_显式清空标志清掉全部密钥() {
        let old = existing();
        // 模拟前端删空所有密钥行的提交
        let b = body(json!({ "id": "p1", "apiKey": "", "apiKeys": [], "clearKeys": true }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "", "主 Key 应被清空");
        assert!(p.api_keys.is_empty(), "Key 池应被清空");
    }

    /// 不带 clearKeys 的空提交沿用旧密钥（既有「不丢已配密钥」语义保持）
    #[test]
    fn 密钥解析_空提交不带清空标志沿用旧值() {
        let old = existing();
        let b = body(json!({ "id": "p1", "apiKey": "", "apiKeys": [] }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "sk-main");
        assert_eq!(p.api_keys.len(), 2);
    }

    /// apiKey=__CLEAR__ 哨兵：只清主 Key，池保留（部分删除场景）
    #[test]
    fn 密钥解析_清除哨兵只删主键保留池() {
        let old = existing();
        let b = body(json!({
            "id": "p1",
            "apiKey": KEY_CLEAR,
            "apiKeys": [ { "keep": 0 } ]
        }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "", "主 Key 应被清除哨兵置空");
        assert_eq!(
            p.api_keys,
            vec!["sk-pool-1".to_string()],
            "池按 keep 精确替换"
        );
    }

    /// 池行全部为 CLEAR 哨兵：显式清池（不再兜底沿用），主 Key 不受影响
    #[test]
    fn 密钥解析_池全删除哨兵清空池保留主键() {
        let old = existing();
        let b = body(json!({
            "id": "p1",
            "apiKey": KEY_MASK,
            "apiKeys": [ KEY_CLEAR, KEY_CLEAR ]
        }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "sk-main", "主 Key 掩码沿用不受池删除影响");
        assert!(p.api_keys.is_empty(), "池行全为 CLEAR = 显式清池");
    }

    /// 掩码 = 沿用主 Key；{keep: i} = 按索引沿用池内键（删行/插行不串位）
    #[test]
    fn 密钥解析_掩码与keep索引对位沿用() {
        let old = existing();
        let b = body(json!({
            "id": "p1",
            "apiKey": KEY_MASK,
            "apiKeys": [ { "keep": 1 }, "sk-new" ]
        }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "sk-main");
        assert_eq!(
            p.api_keys,
            vec!["sk-pool-2".to_string(), "sk-new".to_string()]
        );
    }

    /// clearKeys 与掩码并存时清空优先（删除是显式意图，优先级最高）
    #[test]
    fn 密钥解析_清空标志优先于掩码() {
        let old = existing();
        let b = body(json!({
            "id": "p1",
            "apiKey": KEY_MASK,
            "apiKeys": [ { "keep": 0 } ],
            "clearKeys": true
        }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "");
        assert!(p.api_keys.is_empty());
    }

    /// Key 池污染修复回归 ①：池空档案（主 Key 经 activate 补位进运行时）保存时，
    /// 主 Key 不得经任何路径混进档案池（keep 引用与掩码序数都指向空档案池，取不到键）。
    #[test]
    fn 密钥解析_池空档案保存后主键不进档案池() {
        let old = LlmProfile {
            api_keys: vec![],
            ..existing()
        };
        // 前端编辑池空档案：只有主 Key 掩码行，无池行 → apiKeys 缺省走兜底沿用（空池）
        let b = body(json!({ "id": "p1", "apiKey": KEY_MASK }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "sk-main");
        assert!(p.api_keys.is_empty(), "池空档案保存后主 Key 不进池：{p:?}");

        // 前端带显式空行提交（对齐 oldPoolSize=0 的序列）同口径
        let b = body(json!({ "id": "p1", "apiKey": KEY_MASK, "apiKeys": [] }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "sk-main");
        assert!(p.api_keys.is_empty());
    }

    /// Key 池污染修复回归 ②：已污染档案（主 Key == 池[0]，生产 pb9a743 形态）经
    /// keep/掩码沿用保存后，重复首键收敛、档案池回干净。
    #[test]
    fn 密钥解析_已污染档案经沿用保存后收敛为池空() {
        let old = LlmProfile {
            api_keys: vec!["sk-main".into()], // 污染形态：池[0] == 主 Key
            ..existing()
        };
        // 前端打开编辑：主 Key 掩码行（keep:-1）+ 池[0] 掩码行（keep:0）→ 原样保存
        let b = body(json!({
            "id": "p1",
            "apiKey": KEY_MASK,
            "apiKeys": [ { "keep": 0 } ]
        }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "sk-main");
        assert!(
            p.api_keys.is_empty(),
            "污染档案经沿用保存应收敛为池空：{p:?}"
        );
    }

    /// Key 池污染修复回归 ③：用户明文输入与主 Key 同串 = 显式行为，保留不误删。
    #[test]
    fn 密钥解析_明文输入与主键同串时保留() {
        let old = existing();
        // 明文池首键 == 旧主 Key（用户粘贴同一把键进池）
        let b = body(json!({
            "id": "p1",
            "apiKey": KEY_MASK,
            "apiKeys": [ "sk-main", { "keep": 0 } ]
        }));
        let p = resolve_profile_input(Some(&old), &b);
        assert_eq!(p.api_key, "sk-main");
        assert_eq!(
            p.api_keys,
            vec!["sk-main".to_string(), "sk-pool-1".to_string()],
            "明文输入是显式行为，不收敛"
        );
    }
}
