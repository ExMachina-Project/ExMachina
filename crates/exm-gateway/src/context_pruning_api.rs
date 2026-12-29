//! 管理员原会话/项目绑定的片段观察与CAS控制；GET不运行治理。
use super::*;
use axum::{extract::DefaultBodyLimit, http::HeaderMap, response::Response};
use exm_core::{
    command::{CommandActor, CommandActorKind, CommandEntry, CommandErrorCategory, CommandResult},
    command_service::CommandTransportContext,
    context_pruning::ControlRequest,
};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sessions/:session/context-pruning", get(list))
        .route(
            "/api/sessions/:session/context-pruning/fragments/:fragment",
            get(show),
        )
        .route(
            "/api/sessions/:session/context-pruning/control",
            post(control),
        )
        .layer(DefaultBodyLimit::max(16 * 1024))
}
#[allow(clippy::result_large_err)]
fn context(
    st: &AppState,
    headers: &HeaderMap,
    session: &str,
) -> Result<CommandTransportContext, Response> {
    let config = st.core.config();
    let key = headers
        .get("x-auth-key")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
        });
    if config.security.auth_key.trim().is_empty()
        || !key.is_some_and(|key| crate::auth::constant_time_eq(key, &config.security.auth_key))
    {
        return Err((StatusCode::FORBIDDEN, Json(json!({"code":"context_prune_auth_required","error":"片段管理需要已配置的管理访问密钥"}))).into_response());
    }
    let workspace = crate::project_scope::required(st, headers)?;
    Ok(CommandTransportContext {
        entry: CommandEntry::Http,
        actor: CommandActor {
            id: "http-authenticated-owner".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into(), "admin".into()],
        },
        authenticated: true,
        session: Some(session.into()),
        project: Some(workspace),
        flow: None,
        capabilities: Vec::new(),
    })
}
fn response(result: CommandResult) -> Response {
    if result
        .events
        .iter()
        .any(|event| event.kind == "command.audit_completion_pending")
    {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"code":"context_prune_audit_unconfirmed","committed":true,"retryAutomatically":false,"error":"领域操作已返回，完成审计待核验；请显式重读，不重发"}))).into_response();
    }
    if result.ok {
        return Json(result.data).into_response();
    }
    let status = match result.error.as_ref().map(|error| error.category) {
        Some(CommandErrorCategory::Forbidden) => StatusCode::FORBIDDEN,
        Some(CommandErrorCategory::NotFound) => StatusCode::NOT_FOUND,
        Some(CommandErrorCategory::Conflict) => StatusCode::CONFLICT,
        Some(CommandErrorCategory::Unavailable | CommandErrorCategory::Internal) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::BAD_REQUEST,
    };
    let Ok(serialized) = serde_json::to_value(&result) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        status,
        Json(json!({"error":serialized["error"],"retryAutomatically":false})),
    )
        .into_response()
}
async fn list(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(session): Path<String>,
) -> Response {
    let binding = match context(&st, &headers, &session) {
        Ok(context) => context,
        Err(response) => return response,
    };
    response(
        st.core
            .dispatch_context_pruning_guarded(&binding, "context.prune.list", json!({}), &|| {
                anyhow::ensure!(
                    context(&st, &headers, &session).is_ok(),
                    "原HTTP片段身份或项目已失效"
                );
                Ok(())
            })
            .await,
    )
}
async fn show(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((session, fragment)): Path<(String, String)>,
) -> Response {
    let binding = match context(&st, &headers, &session) {
        Ok(context) => context,
        Err(response) => return response,
    };
    response(
        st.core
            .dispatch_context_pruning_guarded(
                &binding,
                "context.prune.show",
                json!({"fragmentId":fragment}),
                &|| {
                    anyhow::ensure!(
                        context(&st, &headers, &session).is_ok(),
                        "原HTTP片段身份或项目已失效"
                    );
                    Ok(())
                },
            )
            .await,
    )
}
async fn control(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(session): Path<String>,
    Json(body): Json<ControlRequest>,
) -> Response {
    let binding = match context(&st, &headers, &session) {
        Ok(context) => context,
        Err(response) => return response,
    };
    response(
        st.core
            .dispatch_context_pruning_guarded(
                &binding,
                "context.prune.control",
                json!({"expectedRevision":body.expected_revision,"command":body.command}),
                &|| {
                    anyhow::ensure!(
                        context(&st, &headers, &session).is_ok(),
                        "原HTTP片段身份或项目已失效"
                    );
                    Ok(())
                },
            )
            .await,
    )
}
