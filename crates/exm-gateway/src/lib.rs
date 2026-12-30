//! EXMACHINA Gateway —— HTTP REST + WebSocket 接入层（docs/02 M4）
//!
//! 边界：本层只做「协议翻译 + 事件转发」，不含任何调度/提示词逻辑。
//! 所有渠道（WebUI、桌面端、第三方 IM bot）共用同一 REST/WS 契约。
#![recursion_limit = "512"]

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use exm_core::config::{ExmConfig, LlmConfig};
use exm_core::types::CoreEvent;
use exm_core::Core;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub mod ambient_media;
pub mod channel_test;
pub mod channel_util;
pub mod connections_api;
mod context_pruning_api;
mod device_api;
pub mod discord;
pub mod identity;
mod instruction_memory_api;
pub mod limits;
pub mod llm_admin;
pub mod matrix;
mod media_api;
mod memory_graph_api;
mod memory_graph_migration;
mod model_routing;
pub mod napcat;
pub mod napcat_tools;
pub mod nexus_api;
pub mod openapi;
mod peer_api;
pub mod plan_mode_tools;
pub mod platform;
pub mod plugin_admin;
pub mod plugins;
pub mod qqbot;
pub mod sanitize;
pub mod singles;
pub mod slack;
pub mod task_queue_tools;
pub mod telegram;
pub mod triggers;
pub mod worker_hub;
// 资源域 handlers（自本文件拆出；build_router 经此引入）
use agents_admin::{
    create_agent, list_agents, remove_agent, remove_agent_from_group, set_agent_model, update_agent,
};
use assets::{download_asset, get_asset, health};
use auth_setup::{auth_dismiss, auth_snooze, auth_status, inbound_channel_id, verify_auth};
use checkpoints::{list_checkpoints, restore_checkpoint};
use config_admin::{get_config, get_config_schema, get_sanitize_stats, put_config};
use groups_admin::{
    activate_group, active_group, create_group, delete_group, list_groups, list_templates,
    set_group_self_optimize, switch_group, update_group,
};
use mcp_admin::{mcp_mount, mcp_refresh, mcp_servers};
use memory_admin::{
    add_memory, export_memory, forget_memory, get_memory_md, list_memory, memory_decay,
    memory_reindex, memory_render, memory_stats, pin_memory, put_memory_md, search_memory,
    update_memory,
};
use openapi::serve_openapi;
use persona::{
    get_agent, get_agent_prompt, get_persona, put_agent_prompt, put_persona, reset_persona,
};
use playbooks::list_playbooks;
use sessions::{
    chat, create_session, delete_session, export_session, export_trajectory, get_effort,
    get_evidence, get_graph, get_session, get_workspace, list_audit, list_messages, list_sessions,
    pin_session, put_effort, put_workspace, queue_add, queue_clear, queue_edit, queue_list,
    queue_move, queue_remove, queue_run, queue_stop, rename_session, search_sessions,
    session_archive, session_batch, session_edit, session_flow_archive, session_fork,
    session_snapshots, session_tokens, session_undo, steer_session, stop_session,
};
use version::{version_apply, version_apply_status, version_check, version_info};
use voice::{voice_speak, voice_transcribe};
use ws::{ws_auth_guard, ws_handler};

pub mod agents_admin;
pub mod assets;
mod auth;
pub mod auth_setup;
pub mod checkpoints;
pub mod config_admin;
pub mod editor;
pub mod groups_admin;
pub mod knowledge_admin;
pub mod mcp_admin;
pub mod memory_admin;
mod operation_scope;
pub mod persona;
pub mod playbooks;
pub mod selfcheck;
pub mod sessions;
pub mod version;
pub mod voice;
pub mod ws;

/// 提取器拒绝（请求体 / 查询串解析失败）统一成全站错误契约：400 + {"error": 可读中文}。
///
/// axum 0.7 里 `Json`/`Query` 的拒绝在 MethodRouter 层就变成响应，绕过 handler（`HandleErrorLayer`
/// 对 Router 不生效），默认应答是**纯文本英文内部串**——"Failed to deserialize the JSON body into
/// the target type: missing field `description` at line 1 column 54"。前端一律按 `{"error"}` 读取、
/// 失败时把响应体原样塞进 Error（api.ts::req），于是表单少一个字段，用户看到的就是这串内部英文。
///
/// 不改上百个 handler 的签名，改在响应层做归一：仅当应答是提取器拒绝的特征
/// （415 / 422，或 400 + text/plain）时换壳；本层自己抛的 400 业务错误都是 JSON，不会被误伤。
async fn normalize_rejection(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let resp = next.run(req).await;
    let text_plain = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.starts_with("text/plain"))
        .unwrap_or(false);
    let status = resp.status();
    let is_rejection = status == StatusCode::UNPROCESSABLE_ENTITY
        || status == StatusCode::UNSUPPORTED_MEDIA_TYPE
        || (status == StatusCode::BAD_REQUEST && text_plain);
    if !is_rejection {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024)
        .await
        .unwrap_or_default();
    let raw = String::from_utf8_lossy(&bytes);
    let msg = match status {
        StatusCode::UNPROCESSABLE_ENTITY => format!("请求体字段有误：{}", serde_hint(&raw)),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "需以 application/json 提交请求体".to_string(),
        _ => format!("请求体格式有误：{}", serde_hint(&raw)),
    };
    parts.status = StatusCode::BAD_REQUEST;
    parts.headers.remove(axum::http::header::CONTENT_TYPE);
    parts.headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    let payload = serde_json::to_vec(&json!({ "error": msg })).unwrap_or_default();
    axum::response::Response::from_parts(parts, axum::body::Body::from(payload))
}

/// 从 serde 的拒绝文案里摘出「缺哪个字段 / 类型不对」那段：去掉固定前缀与行号定位噪音
fn serde_hint(text: &str) -> String {
    let msg = text.split_once(": ").map(|(_, r)| r).unwrap_or(text);
    msg.split(" at line ")
        .next()
        .unwrap_or(msg)
        .trim()
        .to_string()
}

#[derive(Clone)]
pub struct AppState {
    pub core: Arc<Core>,
}

/// 后台鉴权：auth_key 非空时 /api/* 需 X-Auth-Key（或 Bearer）；/api/auth/*（verify/status/引导动作）与静态资源豁免
async fn auth_middleware(
    State(st): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let required = !st.core.config().security.auth_key.is_empty();
    let path = req.uri().path();
    // 守 /api/* 与 MCP 挂载；静态资源（壳/登录页）与 verify 豁免。
    // /ws 不在此守卫：浏览器 WebSocket 无法携带自定义头，改由路由级 ws_auth_guard
    // 前置校验查询参数密钥（缺失/错误同样 401，安全口径不降级）。MCP HTTP 挂载（10.3）启用时纳入守卫。
    // OpenAPI 契约文档豁免：端点目录本身非敏感（路径/方法/摘要），机器可发现性优先。
    if path == "/api/openapi.json" {
        return next.run(req).await;
    }
    let mcp_path = {
        let c = st.core.config();
        if c.mcp_serve.enabled {
            format!("/{}", c.mcp_serve.http_path.trim_matches('/'))
        } else {
            String::new()
        }
    };
    let guarded = path.starts_with("/api/") || (!mcp_path.is_empty() && path == mcp_path);
    if !required || path.starts_with("/api/auth/") || !guarded {
        return next.run(req).await;
    }
    // 事件 webhook 豁免（7.2）：自带 HMAC 签名校验（独立密钥），不走全局访问密钥
    if path == "/api/events/webhook" && req.method() == axum::http::Method::POST {
        let ew = &st.core.config().triggers.event_webhook;
        if ew.enabled && !ew.secret.trim().is_empty() {
            return next.run(req).await;
        }
    }
    // 通道入站豁免（保守口径）：webhook 通道配置了自有凭据（secret 非空）时放行，
    // 凭据真伪由 inbound handler 自行校验（不符返回 401）；无自有凭据的通道仍被全局鉴权拦截
    if let Some(id) = inbound_channel_id(path, req.method()) {
        let has_own_secret = crate::platform::load_channels(&st.core).iter().any(|c| {
            c.id == id
                && c.enabled
                && c.secret
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
        });
        if has_own_secret {
            return next.run(req).await;
        }
    }
    let provided = req
        .headers()
        .get("x-auth-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| {
            req.headers()
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer ").map(|s| s.to_string()))
        })
        // 资产端点的 <img>/<a> 通道（部署实测缺陷）：浏览器无法为子资源
        // 携带自定义请求头，只带头部校验时聊天流/会话视图的全部附件图
        // 恒 401（破图）。与 /ws 同款查询参数密钥回退——仅限 GET 的
        // /api/asset*（内联预览与下载两个端点），其余 API 维持「仅头部」
        // 口径不降级。
        .or_else(|| {
            let is_asset_get = req.method() == axum::http::Method::GET
                && matches!(path, "/api/asset" | "/api/asset/download");
            if !is_asset_get {
                return None;
            }
            req.uri().query().and_then(|q| {
                q.split('&').find_map(|kv| {
                    let (k, v) = kv.split_once('=')?;
                    (k == "key").then(|| crate::ws::percent_decode(v))
                })
            })
        });
    match provided {
        Some(k) if auth::constant_time_eq(&k, &st.core.config().security.auth_key) => {
            // 用量治理：API 维度滑动窗口限流（仅外部入口；组内派发不经 HTTP）
            let limits = st.core.config().limits.clone();
            if limits.enabled && limits.max_requests > 0 {
                let now = exm_core::types::now_ms();
                if !crate::limits::RateLimiter::check(
                    "api",
                    limits.window_secs * 1000,
                    limits.max_requests,
                    now,
                ) {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({ "error": "请求过于频繁", "retrySecs": limits.window_secs })),
                    )
                        .into_response();
                }
            }
            next.run(req).await
        }
        _ if path == "/api/nexus/devices" || path.starts_with("/api/nexus/devices/") => {
            device_api::auth_required()
        }
        _ => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "需要访问密钥" })),
        )
            .into_response(),
    }
}

mod collaborations;
mod command_directory;
mod project_scope;

pub fn build_router(core: Arc<Core>) -> Router {
    let state = AppState { core: core.clone() };
    let mut router = Router::new()
        .route("/api/health", get(health))
        // OpenAPI 契约文档（2.3）：静态清单生成，公共面（发现性优先，鉴权豁免见 auth_middleware）
        .route("/api/openapi.json", get(serve_openapi))
        .route("/api/commands", get(command_directory::get_commands))
        .route(
            "/api/capabilities",
            get(command_directory::get_capabilities),
        )
        .route("/api/selfcheck", get(selfcheck::selfcheck))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route("/api/sessions/search", get(search_sessions))
        .route("/api/sessions/:id", get(get_session).delete(delete_session))
        .route("/api/sessions/:id/messages", get(list_messages))
        .route("/api/sessions/:id/export", get(export_session))
        .route("/api/sessions/:id/trajectory", get(export_trajectory))
        .route("/api/sessions/:id/steer", post(steer_session))
        .route(
            "/api/sessions/:id/queue",
            post(queue_add).get(queue_list).delete(queue_clear),
        )
        .route("/api/sessions/:id/queue/run", post(queue_run))
        .route("/api/sessions/:id/queue/stop", post(queue_stop))
        .route(
            "/api/sessions/:id/queue/:qid",
            patch(queue_edit).delete(queue_remove),
        )
        .route("/api/sessions/:id/queue/:qid/move", post(queue_move))
        .route("/api/sessions/:id/chat", post(chat))
        .route("/api/sessions/:id/graph", get(get_graph))
        .route("/api/sessions/:id/evidence", get(get_evidence))
        .route(
            "/api/sessions/:id/title",
            axum::routing::put(rename_session),
        )
        .route("/api/sessions/:id/pin", axum::routing::put(pin_session))
        .route("/api/sessions/batch", axum::routing::post(session_batch))
        .route(
            "/api/sessions/flow-archive",
            axum::routing::post(session_flow_archive),
        )
        // 会话历史管控（组 9）：撤销 / 编辑重发 / 分支派生 / 归档与快照视图
        .route("/api/sessions/:id/undo", post(session_undo))
        .route("/api/sessions/:id/edit", post(session_edit))
        .route("/api/sessions/:id/fork", post(session_fork))
        .route("/api/sessions/:id/archive", get(session_archive))
        .route("/api/sessions/:id/snapshots", get(session_snapshots))
        .route("/api/agents", get(list_agents).post(create_agent))
        .route(
            "/api/agents/:identifier",
            get(get_agent).put(update_agent).delete(remove_agent),
        )
        .route(
            "/api/agents/:identifier/model",
            axum::routing::put(set_agent_model),
        )
        .route(
            "/api/agents/:identifier/persona",
            get(get_persona).put(put_persona).delete(reset_persona),
        )
        .route("/api/groups", get(list_groups).post(create_group))
        .route("/api/templates", get(list_templates))
        .route("/api/version", get(version_info))
        .route("/api/version/check", get(version_check))
        .route("/api/version/apply", post(version_apply))
        .route("/api/version/apply/status", get(version_apply_status))
        .route("/api/groups/active", get(active_group).put(switch_group))
        .route(
            "/api/groups/:id",
            axum::routing::put(update_group).delete(delete_group),
        )
        .route("/api/groups/:id/activate", post(activate_group))
        .route(
            "/api/groups/:id/type",
            put(groups_admin::convert_group_type),
        )
        .route(
            "/api/groups/:id/self-optimize",
            put(set_group_self_optimize),
        )
        .route("/api/playbooks", get(list_playbooks))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/config/schema", get(get_config_schema))
        .route("/api/config/sanitize-stats", get(get_sanitize_stats))
        .route("/api/mcp", get(mcp_servers))
        .route("/api/mcp/refresh", post(mcp_refresh))
        .route(
            "/api/voice/transcribe",
            post(voice_transcribe).layer(axum::extract::DefaultBodyLimit::max(25 * 1024 * 1024)),
        )
        .route("/api/voice/speak", post(voice_speak))
        .route("/api/sessions/:id/tokens", get(session_tokens))
        // 文件检查点（写工具落笔前的自动快照）：回看与回滚
        .route("/api/checkpoints", get(list_checkpoints))
        .route("/api/checkpoints/restore", post(restore_checkpoint))
        // 记忆系统（docs/08 §6）
        .route("/api/memory", get(list_memory).post(add_memory))
        .route("/api/memory/export", get(export_memory))
        .route("/api/memory/search", post(search_memory))
        .route("/api/memory/stats", get(memory_stats))
        .route("/api/memory/graph", get(memory_admin::memory_graph))
        .merge(memory_graph_api::routes())
        .merge(peer_api::routes())
        .merge(context_pruning_api::routes())
        .merge(instruction_memory_api::routes())
        .merge(memory_graph_migration::routes())
        .route("/api/memory/reindex", post(memory_reindex))
        .route("/api/memory/decay", post(memory_decay))
        .route("/api/memory/render", post(memory_render))
        // 已遗忘清单（capability-parity 6.6）：撤销遗忘的入口数据源
        .route("/api/memory/forgotten", get(memory_admin::memory_forgotten))
        .route(
            "/api/memory/:id",
            axum::routing::delete(forget_memory).put(update_memory),
        )
        .route("/api/memory/:id/pin", post(pin_memory))
        // 记忆版本链（capability-parity 6.5）：历史 / 回滚 / 撤销遗忘
        .route(
            "/api/memory/:id/versions",
            get(memory_admin::memory_versions),
        )
        .route(
            "/api/memory/:id/rollback",
            post(memory_admin::memory_rollback),
        )
        .route(
            "/api/memory/:id/restore",
            post(memory_admin::memory_restore),
        )
        // 知识库（knowledge-base）：全局共享知识层管理面
        .route(
            "/api/knowledge",
            get(knowledge_admin::list_knowledge).post(knowledge_admin::add_knowledge),
        )
        .route(
            "/api/knowledge/:id",
            axum::routing::delete(knowledge_admin::delete_knowledge),
        )
        .route("/api/memory/md", get(get_memory_md).put(put_memory_md))
        .route(
            "/ws",
            get(ws_handler).layer(axum::middleware::from_fn_with_state(
                state.clone(),
                ws_auth_guard,
            )),
        )
        .merge(platform::routes())
        .merge(editor::routes())
        .merge(collaborations::routes())
        .merge(llm_admin::routes())
        .merge(model_routing::routes())
        .merge(plugin_admin::routes())
        .merge(identity::routes())
        .merge(limits::routes())
        .merge(singles::routes())
        .merge(worker_hub::routes())
        .merge(triggers::routes())
        .merge(nexus_api::routes())
        .merge(device_api::routes())
        .merge(media_api::routes())
        .merge(connections_api::routes())
        .route(
            "/api/groups/:gid/agents/:identifier",
            axum::routing::delete(remove_agent_from_group),
        )
        .route(
            "/api/groups/:gid/agents/:identifier/prompt",
            get(get_agent_prompt).put(put_agent_prompt),
        )
        // 停止会话运行中的轮次（process-transparency）
        .route("/api/sessions/:id/stop", post(stop_session))
        // 工具审计聚合（ops-visibility）
        .route("/api/audit", get(list_audit))
        // 通道连通测试（integration-ux）
        .route(
            "/api/channels/:id/test",
            post(crate::channel_test::test_channel),
        )
        .route("/api/auth/verify", post(verify_auth))
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/snooze", post(auth_snooze))
        .route("/api/auth/dismiss", post(auth_dismiss))
        // 模型思考强度（reasoning effort）：进程级生效于全部 LLM 调用（指挥体/子个体/工具回路）
        .route("/api/llm/effort", get(get_effort).put(put_effort))
        // 工作目录（干活的项目）：智能体与智能体组通用，优先于组声明与全局根
        .route("/api/workspace", get(get_workspace).put(put_workspace))
        // MCP 服务端 HTTP 挂载（10.3）：配置启用时挂载（默认关闭 = 不挂载）；
        // 挂载在鉴权中间件之前，复用同一鉴权口径
        .merge(mcp_mount(core.clone()))
        // 工作区资产（截图 / 工具输出落盘）：沙箱内只读，聊天工具卡内联预览
        .route("/api/asset", get(get_asset))
        .route("/api/asset/download", get(download_asset))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            project_scope::scope,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        // 提取器拒绝归一为全站错误契约（放在鉴权之内：拒绝体不含数据，但口径一致优先）
        .layer(axum::middleware::from_fn(normalize_rejection))
        .layer(tower_http::cors::CorsLayer::permissive())
        // 请求体上限 2MB（审计补面：此前无限制，1MB 纯文本 chat 直接过——公网部署的 DoS 面）。
        // 注意：Option<Json<T>> 提取器会把 413 吞成 None——需要拒绝语义的端点别用 Option 包 Json。
        // 未来大载荷端点（知识库导入等）用 DefaultBodyLimit::max 在该路由显式覆盖。
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(state);

    // 静态托管 WebUI 构建产物（存在时）；根路径回落 index.html（SPA）
    let dist = core.config().webui_dist.clone();
    if dist.exists() {
        let index = tower_http::services::ServeFile::new(dist.join("index.html"));
        router = router
            .fallback_service(tower_http::services::ServeDir::new(dist).not_found_service(index));
        // 静态资源缓存语义（SW 换版可靠性）：
        // - sw.js / index.html：no-cache（每次回源验证）——sw.js 被浏览器/旧 SW 缓存会阻塞新版接管，
        //   v1 cache-first 时代的 SW 尤其顽固；index.html 引用 hash 资产，同样必须每次回源
        // - /assets/：immutable 长缓存（内容 hash 文件名，内容变则名变）
        router = router.layer(axum::middleware::from_fn(
            |req: axum::extract::Request, next: axum::middleware::Next| async move {
                let is_static =
                    !req.uri().path().starts_with("/api") && !req.uri().path().starts_with("/ws");
                let path = req.uri().path().to_string();
                let mut resp = next.run(req).await;
                if !is_static {
                    return resp;
                }
                let cc = if path.starts_with("/assets/") {
                    "public, max-age=31536000, immutable"
                } else {
                    // sw.js / index.html / 文档 / 其余：每次回源验证
                    "no-cache"
                };
                resp.headers_mut().insert(
                    axum::http::header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static(cc),
                );
                resp
            },
        ));
    }
    router
}

// ---------------------------------------------------------------- 启动

/// 启动网关并阻塞运行。
///
/// `host`：默认 `0.0.0.0`（公网可访问，方便本地开发用 `127.0.0.1` 收紧）。
///   可通过 `EXM_HOST` 环境变量覆盖；显式传 `None` 时读取环境变量，传 `Some(s)` 时强制使用 `s`。
pub async fn serve(core: Arc<Core>, port: u16, host: Option<&str>) -> anyhow::Result<()> {
    serve_with_graph_copy(core, port, host, None).await
}

/// 副本只能由本地宿主显式传入；默认serve不登记、不复制、不迁移。
pub async fn serve_with_graph_copy(
    core: Arc<Core>,
    port: u16,
    host: Option<&str>,
    migration_copy: Option<Arc<exm_core::memory::graph::GraphMigrationCopy>>,
) -> anyhow::Result<()> {
    core.attach_session_send_executor();
    platform::spawn_cron_scheduler(core.clone());
    // 回收站周期清理（spec: trash-retention；1h 间隔 + 启动错峰，supervisor 同款模式）
    {
        let core_for_trash = core.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(120)).await; // 启动错峰
            loop {
                exm_core::trash::cleanup_once(&core_for_trash);
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
    }
    // 过期配对码自动清理：未兑换的码过期即成死数据，周期清扫（1h 间隔；
    // TTL 默认 600s，清理粒度远小于有效期，不会出现可见的过期残留）
    {
        let core_for_codes = core.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(180)).await; // 启动错峰（与回收站错开）
            loop {
                core_for_codes.purge_expired_pairing_codes();
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
    }
    // 通道接入：EXM_CHANNELS=off / none 时全部不拉起（开发预览/本地调试用——
    // 防止 dev 实例与生产实例同时连同一账号产生重复回复与配对竞争）。
    // off 只关通道 supervisor（cron/心跳/插件照常），不影响控制台会话使用。
    let channels_off = matches!(
        std::env::var("EXM_CHANNELS")
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "off" | "none" | "0" | "false"
    );
    if channels_off {
        println!("[gateway]   通道  EXM_CHANNELS=off：全部通道不拉起（开发预览模式）");
    } else {
        telegram::spawn_supervisor(core.clone());
        napcat::spawn_supervisor(core.clone());
        qqbot::spawn_supervisor(core.clone());
        discord::spawn_supervisor(core.clone());
        slack::spawn_supervisor(core.clone());
        matrix::spawn_supervisor(core.clone());
    }
    // 插件装载面：builtin 插件注册 + watcher 拉起（video 走新路径，行为等价）
    plugins::spawn_all(core.clone());
    // 会话任务队列工具（task__queue）：全局动态工具——智能体执行中收到新任务时
    // 自主决定并行（spawn 派生）或排队（收束钩子串行执行），机制见 task_queue_tools。
    core.register_dynamic_tool(
        crate::task_queue_tools::tool_spec(),
        crate::task_queue_tools::build_exec(core.clone()),
    );
    // 计划模式工具（plan__mode）：智能体自主决定「先计划再执行」节奏——
    // 用户对话中要求先计划、或 agent 判断任务复杂/高风险时自行进入计划模式；
    // WebUI 不再提供硬开关（plan-mode-tools：模式决定权归 agent）
    core.register_dynamic_tool(
        crate::plan_mode_tools::tool_spec(),
        crate::plan_mode_tools::build_exec(core.clone()),
    );
    // 视频互动审批代发执行器（video__act approval=always 批准后的 [video] 回调）
    {
        let core_for_act = core.clone();
        core.register_video_act_executor(Arc::new(move |payload| {
            let core = core_for_act.clone();
            Box::pin(
                async move { plugins::video::tools::execute_act_payload(&core, &payload).await },
            )
        }));
    }
    // 事件触发器（7.1）：文件监听（配置启用时才启动）
    triggers::spawn_file_watcher(core.clone());
    // 分布式执行：工作者池注入（有工作者在线即自动路由远程，失败回落本地）
    {
        let st = AppState { core: core.clone() };
        core.set_remote(worker_hub::hub(&st))?;
    }
    // 断点续跑：上次进程中断的会话（图非终态）自动重新调度收束。
    // 后台执行——续跑可能包含完整的多节点调度与 LLM 往返，绝不能阻塞端口绑定（否则健康检查超时、整站 502）
    {
        let core = core.clone();
        tokio::spawn(async move {
            let n = core.resume_interrupted().await;
            if n > 0 {
                println!("[gateway] 断点续跑：已恢复 {n} 个中断会话（后台）");
            }
            // 队列重启再物化（capability-parity 3.6）：队列注册表是内存态，
            // 重启清零；但落库快照事件会让刷新回放出永远不执行的虚假条目。
            // 从事件尾把未终态项装回为 pending_recovery（不自动执行），
            // 并发新快照事件让已连接的 WebUI 立即收敛到真实状态。
            let mut recovered_sessions = 0usize;
            let mut recovered_items = 0usize;
            if let Ok(sessions) = core.list_sessions() {
                for s in &sessions {
                    let before = exm_core::task_queue::list(&s.id).len();
                    if exm_core::task_queue::rematerialize_from_events(&s.id, &core.store) > 0 {
                        let items = exm_core::task_queue::list(&s.id);
                        recovered_sessions += 1;
                        recovered_items += items.len() - before;
                        let queued = items.iter().filter(|t| t.status == "queued").count();
                        let running = items.iter().filter(|t| t.status == "running").count();
                        core.emit_session_event(
                            &s.id,
                            "task_queue.updated",
                            serde_json::json!({
                                "action": "pending_recovery",
                                "reason": "服务重启",
                                "items": items,
                                "batch": exm_core::task_queue::batch(&s.id),
                                "running": running,
                                "queued": queued,
                            }),
                        );
                    }
                }
            }
            if recovered_items > 0 {
                println!(
                    "[gateway] 队列重启恢复：{recovered_sessions} 个会话共 {recovered_items} 条转入待恢复（pending_recovery，不自动执行）"
                );
            }
        });
    }
    // MCP 工具清单后台刷新（懒连接，失败仅记录；首次调用会重试）
    {
        let mcp = core.mcp();
        tokio::spawn(async move {
            for (id, r) in mcp.refresh_all().await {
                match r {
                    Ok(n) if n > 0 => println!("[mcp] {id}: {n} 个工具就绪"),
                    Ok(_) => {}
                    Err(e) => eprintln!("[mcp] {id}: 清单获取失败（首次调用时重试）: {e}"),
                }
            }
        });
    }
    let mut router = build_router(core.clone());
    if let Some(copy) = migration_copy {
        router = router.layer(axum::Extension(copy));
    }
    // 默认监听 0.0.0.0，公网可访问（避免「能跑起来」但远程访问不到的尴尬）。
    // 本地严格隔离可设环境变量 EXM_HOST=127.0.0.1 或显式传 Some("127.0.0.1")。
    let host_str: String = match host {
        Some(s) => s.to_string(),
        None => std::env::var("EXM_HOST").unwrap_or_else(|_| "0.0.0.0".to_string()),
    };
    let bind_addr: std::net::IpAddr = host_str
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid --host/EXM_HOST value {host_str:?}: {e}"))?;
    let addr = std::net::SocketAddr::from((bind_addr, port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("[gateway] EXMACHINA Gateway 已启动");
    println!("[gateway]   REST  http://{addr}/api");
    println!("[gateway]   WS    ws://{addr}/ws?sessionId=<id>");
    println!(
        "[gateway]   LLM   {}",
        if core.is_mock() {
            "测试替身（EXM_LLM_MOCK=1）".to_string()
        } else {
            let c = core.config();
            let configured = !c.llm.api_key.trim().is_empty() || !c.llm.api_keys.is_empty();
            if configured {
                format!(
                    "{}（{}）",
                    if c.active_profile.is_empty() {
                        "全局通道"
                    } else {
                        c.active_profile.as_str()
                    },
                    c.llm.base_url
                )
            } else {
                "未配置 —— 请在「提供商」页填写端点与 API Key".to_string()
            }
        }
    );
    println!(
        "[gateway]   个体  {}（1 指挥体 + {} 子个体）",
        core.registry.count(),
        core.registry.units().len()
    );
    let dist = core.config().webui_dist.clone();
    println!(
        "[gateway]   WebUI {}",
        if dist.exists() {
            format!("{}", dist.display())
        } else {
            "未构建（运行 npm run build:webui 后可由本网关托管）".to_string()
        }
    );
    // 通道能力摘要（协议与契约·通道能力矩阵）：启动时一行说清各启用通道的
    // 出站能力面——配置了媒体不可直发的平台，用户在投递降级时能对上号
    {
        let chans = platform::load_channels(&core);
        let enabled: Vec<_> = chans.iter().filter(|c| c.enabled).collect();
        if enabled.is_empty() {
            println!("[gateway]   通道  无启用通道（控制台会话可直接使用）");
        } else {
            let lines: Vec<String> = enabled
                .iter()
                .map(|c| {
                    let cp = platform::channel::caps(&c.kind);
                    let media = |b: bool| if b { "✓" } else { "—" };
                    format!(
                        "{}[{}] {}（图{} 文{} 语{}）",
                        c.kind,
                        if c.enabled { "启用" } else { "停用" },
                        c.account.as_deref().unwrap_or(&c.id),
                        media(cp.image),
                        media(cp.file),
                        media(cp.voice)
                    )
                })
                .collect();
            println!("[gateway]   通道  {}", lines.join("｜"));
        }
    }
    let shutdown_core = core.clone();
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        wait_for_shutdown_signal().await;
        if let Err(error) = shutdown_core.mcp().shutdown().await {
            eprintln!("[gateway] MCP 进程清理未确认: {error}");
        }
        if let Err(error) = shutdown_core
            .orchestrator()
            .tools
            .shutdown_background()
            .await
        {
            eprintln!("[gateway] 后台终端清理未确认: {error}");
        }
    })
    .await?;
    Ok(())
}

async fn wait_for_shutdown_signal() {
    let interrupt = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("[gateway] 无法监听退出信号: {error}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                eprintln!("[gateway] 无法监听 SIGTERM: {error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! { _ = interrupt => {}, _ = terminate => {} }
}

#[cfg(test)]
mod dynamic_tool_registration_tests {
    use super::*;
    use exm_core::config::ExmConfig;
    use exm_core::tools::dynamic_exec;
    use std::sync::Arc;

    struct NoopRemote;
    #[async_trait::async_trait]
    impl exm_core::remote::RemoteExecutor for NoopRemote {
        fn accepts(&self, _def: &exm_core::types::AgentDefinition) -> bool {
            false
        }

        async fn execute(
            &self,
            _session_id: &str,
            _def: &exm_core::types::AgentDefinition,
            _order: &exm_core::types::DispatchOrder,
            _attach_images: bool,
            _on_delta: &(dyn Fn(exm_core::provider::StreamDelta) + Send + Sync),
        ) -> anyhow::Result<exm_core::types::SyncReport> {
            anyhow::bail!("fixture remote is not used")
        }
    }

    #[test]
    fn gateway_owned_tools_survive_core_rebuild_without_duplicates() {
        let root =
            std::env::temp_dir().join(format!("exm-gateway-dynamic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = ExmConfig::load(&root);
        cfg.use_mock = true;
        cfg.workspace_root = root.clone();
        let core = Arc::new(Core::with_config(cfg).unwrap());
        let exec = dynamic_exec(|_, _, _| async { Ok("fixture".to_string()) });

        for spec in [
            task_queue_tools::tool_spec(),
            plan_mode_tools::tool_spec(),
            exm_core::config::CustomTool {
                name: "video__summary".into(),
                description: "fixture".into(),
                ..Default::default()
            },
        ] {
            core.register_dynamic_tool(spec, exec.clone());
        }
        let before = core.orchestrator().tools.dynamic_tool_names();
        assert_eq!(
            before.iter().filter(|name| *name == "task__queue").count(),
            1
        );
        assert_eq!(
            before.iter().filter(|name| *name == "plan__mode").count(),
            1
        );
        assert_eq!(
            before
                .iter()
                .filter(|name| *name == "video__summary")
                .count(),
            1
        );

        core.set_remote(Arc::new(NoopRemote)).unwrap();
        let after_remote = core.orchestrator().tools.dynamic_tool_names();
        assert_eq!(
            after_remote
                .iter()
                .filter(|name| *name == "task__queue")
                .count(),
            1
        );
        assert_eq!(
            after_remote
                .iter()
                .filter(|name| *name == "plan__mode")
                .count(),
            1
        );
        assert_eq!(
            after_remote
                .iter()
                .filter(|name| *name == "video__summary")
                .count(),
            1
        );

        let replacement = (*core.config()).clone();
        core.apply_config(replacement).unwrap();
        let after = core.orchestrator().tools.dynamic_tool_names();
        assert_eq!(
            after.iter().filter(|name| *name == "task__queue").count(),
            1
        );
        assert_eq!(after.iter().filter(|name| *name == "plan__mode").count(), 1);
        assert_eq!(
            after
                .iter()
                .filter(|name| *name == "video__summary")
                .count(),
            1
        );

        core.unregister_dynamic_tool("video__summary");
        assert!(!core
            .orchestrator()
            .tools
            .dynamic_tool_names()
            .iter()
            .any(|name| name == "video__summary"));
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
#[path = "../../exm-core/tests/common/registry_fixture.rs"]
pub(crate) mod test_support;
