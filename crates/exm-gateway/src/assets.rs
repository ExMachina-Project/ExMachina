//! 兼容资产端点：仅按原会话的耐久来源读取，不回退全局工作区。

use super::*;

// ---------------------------------------------------------------- 健康与配置

/// 保留旧URL名称，但原会话、耐久来源、格式及有界字节检查均不可省略。
pub(crate) async fn get_asset(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<AssetQuery>,
) -> impl IntoResponse {
    session_asset(&st, &headers, q, false)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AssetQuery {
    path: String,
    #[serde(default)]
    session_id: Option<String>,
    /// <img> 无法携带请求头：与 /ws 同款查询参数密钥
    #[serde(default)]
    key: Option<String>,
}

/// 原会话兼容下载；与媒体登记共用64MiB上限，不因旧URL放宽范围或格式。
pub(crate) async fn download_asset(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<AssetQuery>,
) -> impl IntoResponse {
    session_asset(&st, &headers, q, true)
}

fn session_asset(
    st: &AppState,
    headers: &axum::http::HeaderMap,
    q: AssetQuery,
    download: bool,
) -> axum::response::Response {
    let auth = st.core.config().security.auth_key.clone();
    let provided = headers
        .get("x-auth-key")
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
        })
        .or(q.key.as_deref());
    if !auth.is_empty() && !provided.is_some_and(|key| crate::auth::constant_time_eq(key, &auth)) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"code":"media_auth_required","error":"需要访问密钥"})),
        )
            .into_response();
    }
    let Some(session) = q.session_id.as_deref().filter(|id| !id.is_empty()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"code":"original_session_required","error":"旧资产URL必须明确sessionId；不再读取全局工作区，请从原会话打开媒体"}))).into_response();
    };
    let (artifact, bytes) = match st.core.legacy_session_asset(session, &q.path) {
        Ok(asset) => asset,
        Err(error) => {
            let status = match error.code.as_str() {
                "not_found" => StatusCode::NOT_FOUND,
                "forbidden" => StatusCode::FORBIDDEN,
                "conflict" => StatusCode::CONFLICT,
                "invalid_media" => StatusCode::BAD_REQUEST,
                "missing_dependency" | "unsupported" => StatusCode::NOT_IMPLEMENTED,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            return (status, Json(error)).into_response();
        }
    };
    if !download && bytes.len() > 8 * 1024 * 1024 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "内联资产超过8MiB；请显式下载原会话已登记文件",
        )
            .into_response();
    }
    let inline = !download && artifact.preview_capability == "inline_image";
    let name: String = q
        .path
        .rsplit('/')
        .next()
        .unwrap_or("download")
        .chars()
        .take(100)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let mut response = bytes.into_response();
    let out = response.headers_mut();
    // Never execute SVG/HTML or trust an extension as an inline MIME claim.
    out.insert(
        "content-type",
        artifact
            .mime_type
            .parse()
            .unwrap_or_else(|_| axum::http::HeaderValue::from_static("application/octet-stream")),
    );
    let disposition = if inline {
        "inline".to_owned()
    } else {
        format!("attachment; filename=\"{name}\"")
    };
    if let Ok(value) = disposition.parse() {
        out.insert("content-disposition", value);
    }
    out.insert(
        "x-content-type-options",
        axum::http::HeaderValue::from_static("nosniff"),
    );
    out.insert(
        "cache-control",
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    out.insert(
        "referrer-policy",
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    out.insert(
        "content-security-policy",
        axum::http::HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    if let Ok(value) = artifact.sha256.parse() {
        out.insert("x-exm-media-sha256", value);
    }
    response
}

pub(crate) async fn health(State(st): State<AppState>) -> impl IntoResponse {
    let running_sessions = exm_core::round_trace::running_count();
    let pending_approvals = st
        .core
        .approval_list(Some("pending"), 1000)
        .map(|approvals| approvals.len())
        .unwrap_or(0);
    Json(json!({
        "ok": true,
        "mock": st.core.is_mock(),
        "features": (["session-workspace-v1", "session-target-v1", "collaboration-v1", "peer-agent-groups-v1", "context-pruning-v1", "instruction-memory-v1", "device-connectivity-v1", "media-delivery-v1", "execution-backend-jobs-v1", "operation-scope-v1", "approval-target-v1", "memory-graph-query-v1", "memory-graph-edit-v1", "memory-graph-reopen-v1", "memory-graph-export-v1", "memory-graph-status-v1", "memory-graph-source-v1", "memory-graph-migration-v1", "memory-graph-scope-repair-v1"]
            .into_iter().filter(|feature| *feature != "peer-agent-groups-v1" || cfg!(unix)).collect::<Vec<_>>()),
        "agents": st.core.registry.count(),
        "runningSessions": running_sessions,
        "pendingApprovals": pending_approvals,
        "provider": if st.core.is_mock() { "mock" } else { "openai-compatible" },
    }))
}
