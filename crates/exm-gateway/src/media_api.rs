//! 原会话媒体与确认边界。项目头、管理身份和执行授权各自检查。
use super::*;
use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit},
    http::HeaderMap,
    response::Response,
};
use exm_core::{
    command::{CommandActor, CommandActorKind, CommandEntry},
    command_service::CommandTransportContext,
    media_delivery::{MediaError, MediaManagement, MEDIA_DELIVERY_VERSION},
};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sessions/:id/media", get(inventory).post(manage))
        .route("/api/sessions/:id/media/asset", get(preview))
        .route("/api/sessions/:id/backend-jobs", get(backend_jobs))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(axum::middleware::from_fn(mark_ingress))
}

#[derive(Clone, Copy)]
struct MediaIngress(tokio::time::Instant);

async fn mark_ingress(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // Set by the route, not a header/body field; includes JSON extraction and
    // media-specific authentication, frozen-session reads and lock waits.
    request
        .extensions_mut()
        .insert(MediaIngress(tokio::time::Instant::now()));
    next.run(request).await
}

fn error_response(error: MediaError) -> Response {
    let status = match error.code.as_str() {
        "media_auth_required" => StatusCode::UNAUTHORIZED,
        "forbidden" => StatusCode::FORBIDDEN,
        "not_found" => StatusCode::NOT_FOUND,
        "conflict" => StatusCode::CONFLICT,
        "limit_exceeded" => StatusCode::PAYLOAD_TOO_LARGE,
        "timeout" => StatusCode::REQUEST_TIMEOUT,
        "unsupported" | "missing_dependency" => StatusCode::NOT_IMPLEMENTED,
        "blocked"
        | "needs_user_action"
        | "media_commit_unconfirmed"
        | "media_delivery_unconfirmed"
        | "internal" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_REQUEST,
    };
    (status, Json(error)).into_response()
}

fn failure(code: &str, message: &str) -> MediaError {
    MediaError {
        code: code.into(),
        request_id: None,
        commit_unconfirmed: false,
        delivery_unconfirmed: code == "media_delivery_unconfirmed",
        action_may_have_completed: false,
        replay_allowed: false,
        retry_automatically: false,
        error: message.into(),
    }
}

#[allow(clippy::result_large_err)]
fn context(
    st: &AppState,
    headers: &HeaderMap,
    session: &str,
) -> Result<CommandTransportContext, Response> {
    let config = st.core.config();
    let supplied = headers
        .get("x-auth-key")
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
        });
    if config.security.auth_key.trim().is_empty()
        || !supplied
            .is_some_and(|key| crate::auth::constant_time_eq(key, &config.security.auth_key))
    {
        return Err(error_response(failure(
            "media_auth_required",
            "媒体管理需要已配置的管理密钥；查询参数不能代替请求头身份",
        )));
    }
    let project = crate::project_scope::required(st, headers)?;
    if !st
        .core
        .store
        .get_session(session)
        .ok()
        .flatten()
        .is_some_and(|original| {
            original.workspace.as_deref() == Some(project.as_str())
                && original.collaboration_id.is_none()
                && !(original.parent_session.is_some() && original.parent_upto.is_none())
        })
    {
        return Err(error_response(failure(
            "not_found",
            "原会话不在冻结项目内或为只读证据会话",
        )));
    }
    Ok(CommandTransportContext {
        entry: CommandEntry::Http,
        actor: CommandActor {
            id: "http-authenticated-owner".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into()],
        },
        authenticated: true,
        session: Some(session.into()),
        project: Some(project),
        flow: None,
        capabilities: Vec::new(),
    })
}

async fn inventory(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let binding = match context(&st, &headers, &id) {
        Ok(context) => context,
        Err(error) => return error,
    };
    match st.core.media_inventory(&binding) {
        Ok(value) if context(&st, &headers, &id).is_ok() => Json(value).into_response(),
        Ok(_) => error_response(failure(
            "media_delivery_unconfirmed",
            "读取期间原管理身份或项目失效，未交付旧正文；不重放",
        )),
        Err(error) => error_response(error),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaRequest {
    schema_version: u16,
    command: MediaManagement,
}

async fn manage(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Extension(ingress): axum::Extension<MediaIngress>,
    body: Result<Json<MediaRequest>, JsonRejection>,
) -> Response {
    let binding = match context(&st, &headers, &id) {
        Ok(context) => context,
        Err(error) => return error,
    };
    let request = match body {
        Ok(Json(body)) => body,
        Err(_) => return error_response(failure("invalid_args", "媒体请求JSON或大小无效")),
    };
    if request.schema_version != MEDIA_DELIVERY_VERSION {
        return error_response(failure(
            "version_mismatch",
            "媒体协议版本不匹配；未执行命令",
        ));
    }
    match st
        .core
        .manage_media_guarded_entered(&binding, request.command, ingress.0, &|| {
            anyhow::ensure!(
                context(&st, &headers, &id).is_ok(),
                "原HTTP媒体身份或项目已失效"
            );
            Ok(())
        })
        .await
    {
        Ok(value) => Json(value).into_response(),
        Err(error) => error_response(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewQuery {
    path: String,
}

async fn preview(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<PreviewQuery>,
) -> Response {
    let binding = match context(&st, &headers, &id) {
        Ok(context) => context,
        Err(error) => return error,
    };
    let (artifact, bytes) = match st.core.media_preview(&binding, &query.path) {
        Ok(result) => result,
        Err(error) => return error_response(error),
    };
    if context(&st, &headers, &id).is_err() {
        return error_response(failure(
            "media_delivery_unconfirmed",
            "读取期间原管理身份或项目失效；未交付媒体字节",
        ));
    }
    // Only the authenticated original-session byte reader reaches this response.
    // Never redirect to a plugin URL, execute SVG/HTML, autoplay, or set cookies.
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    if let Ok(mime) = artifact.mime_type.parse() {
        headers.insert("content-type", mime);
    }
    if let Ok(hash) = artifact.sha256.parse() {
        headers.insert("x-content-sha256", hash);
    }
    headers.insert(
        "content-disposition",
        "attachment; filename=artifact"
            .parse()
            .expect("static header"),
    );
    headers.insert(
        "x-content-type-options",
        "nosniff".parse().expect("static header"),
    );
    headers.insert(
        "content-security-policy",
        "default-src 'none'; sandbox"
            .parse()
            .expect("static header"),
    );
    headers.insert(
        "cache-control",
        "private, no-store".parse().expect("static header"),
    );
    response
}

async fn backend_jobs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    use exm_core::exec_backend::BackendJobsReadError;
    let ctx = match context(&st, &headers, &id) {
        Ok(ctx) => ctx,
        Err(error) => return error,
    };
    let Some(project) = ctx.project.as_deref() else {
        return error_response(failure("not_found", "后端作业原项目不可核验"));
    };
    let original = match st.core.store.get_session(&id) {
        Ok(Some(original)) if original.id == id => original,
        _ => return error_response(failure("not_found", "后端作业原来源不可核验")),
    };
    let read_error = |error: &anyhow::Error| match error.downcast_ref::<BackendJobsReadError>() {
        Some(BackendJobsReadError::SourceUnavailable) => error_response(failure(
            "not_found",
            "后端作业不属于当前完整来源或原冻结项目",
        )),
        Some(BackendJobsReadError::SourceUnverified) => error_response(failure(
            "conflict",
            "旧作业缺少完整冻结来源证明；保留账本，不补签或重放",
        )),
        _ => error_response(failure(
            "internal",
            "后端耐久作业无法完整读取；未伪造空列表或重连作业",
        )),
    };
    let jobs = match st.core.execution_backend_jobs_in(&original, project) {
        Ok(jobs) => jobs,
        Err(error) => return read_error(&error),
    };
    let response = Json(json!({"schemaVersion":exm_core::exec_backend::EXEC_BACKEND_SCHEMA_VERSION,"jobs":&jobs,"replayed":false})).into_response();
    // 序列化后再次核验身份、完整原绑定和原项目；只读无审计也不是交付豁免。
    match st.core.execution_backend_jobs_in(&original, project) {
        Ok(current) if current == jobs => {}
        Ok(_) => {
            return error_response(failure(
                "conflict",
                "后端作业快照在读取期间变化；未交付旧视图，请明确重读",
            ))
        }
        Err(error) => return read_error(&error),
    }
    let current = match context(&st, &headers, &id) {
        Ok(current) => current,
        Err(error) => return error,
    };
    if current.session != ctx.session
        || current.project != ctx.project
        || st.core.store.check_channel_session(&original).is_err()
        || exm_core::workspace::pinned(project).is_err()
    {
        return error_response(failure(
            "not_found",
            "后端作业读取期间原来源或项目已变化；未交付历史快照",
        ));
    }
    response
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
#[path = "media_api/backend_scope_tests.rs"]
mod backend_scope_tests;
