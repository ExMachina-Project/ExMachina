//! 临时指令只读观察与CAS管理；认证身份来自宿主，正文/actor不由请求选择。
use super::*;
use axum::{extract::DefaultBodyLimit, http::HeaderMap, response::Response};
use exm_core::{
    command::{CommandActor, CommandActorKind, CommandEntry, CommandErrorCategory, CommandResult},
    command_service::CommandTransportContext,
    instruction_memory::ControlRequest,
};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sessions/:session/instructions", get(list))
        .route("/api/sessions/:session/instructions/history", get(history))
        .route("/api/sessions/:session/instructions/control", post(control))
        .layer(DefaultBodyLimit::max(16 * 1024))
}
#[allow(clippy::result_large_err)]
pub(crate) fn context(
    st: &AppState,
    headers: &HeaderMap,
    session: &str,
) -> Result<CommandTransportContext, Response> {
    let config = st.core.config();
    let key = headers
        .get("x-auth-key")
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
        });
    if config.security.auth_key.trim().is_empty()
        || !key.is_some_and(|key| crate::auth::constant_time_eq(key, &config.security.auth_key))
    {
        return Err((StatusCode::FORBIDDEN, Json(json!({"code":"instruction_auth_required","error":"指令记忆输入与管理需要已配置的管理访问密钥","retryAutomatically":false}))).into_response());
    }
    let workspace = crate::project_scope::required(st, headers)?;
    let bound = st.core.store.get_session(session).ok().flatten();
    if !bound.is_some_and(|bound| {
        bound.workspace.as_deref() == Some(workspace.as_str())
            && bound.collaboration_id.is_none()
            && !(bound.parent_session.is_some() && bound.parent_upto.is_none())
    }) {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error":"原会话/冻结项目不存在，成员证据会话不能接纳用户改令"})),
        )
            .into_response());
    }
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
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"code":"instruction_audit_unconfirmed","committed":true,"retryAutomatically":false,
            "error":"指令操作已返回，完成审计待核验；请显式重读，不重发"}))).into_response();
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
            .dispatch_instruction_guarded(&binding, "instructions.list", json!({}), &|| {
                anyhow::ensure!(
                    context(&st, &headers, &session).is_ok(),
                    "原HTTP指令身份或项目已失效"
                );
                Ok(())
            })
            .await,
    )
}
async fn history(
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
            .dispatch_instruction_guarded(&binding, "instructions.history", json!({}), &|| {
                anyhow::ensure!(
                    context(&st, &headers, &session).is_ok(),
                    "原HTTP指令身份或项目已失效"
                );
                Ok(())
            })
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
            .dispatch_instruction_guarded(
                &binding,
                "instructions.control",
                json!({"expectedRevision":body.expected_revision,"command":body.command}),
                &|| {
                    anyhow::ensure!(
                        context(&st, &headers, &session).is_ok(),
                        "原HTTP指令身份或项目已失效"
                    );
                    Ok(())
                },
            )
            .await,
    )
}

#[cfg(test)]
mod tests;
