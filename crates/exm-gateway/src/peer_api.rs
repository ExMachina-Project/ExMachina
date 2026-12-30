//! 平级任务用户观察与CAS裁决。绝不以请求中的actor/项目声明替代认证。
use super::*;
use axum::{extract::DefaultBodyLimit, http::HeaderMap, response::Response};
use exm_core::{
    command::{CommandActor, CommandActorKind, CommandEntry, CommandErrorCategory, CommandResult},
    command_service::CommandTransportContext,
    peer::PeerControlRequest,
};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sessions/:session/peer-runs", get(list))
        .route("/api/sessions/:session/peer-runs/:run", get(detail))
        .route(
            "/api/sessions/:session/peer-runs/:run/control",
            post(control),
        )
        .route(
            "/api/sessions/:session/peer-runs/:run/recover",
            post(recover),
        )
        .layer(DefaultBodyLimit::max(16 * 1024))
}

#[allow(clippy::result_large_err)]
pub(crate) fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let config = state.core.config();
    let provided = headers
        .get("x-auth-key")
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
        });
    if config.security.auth_key.trim().is_empty()
        || !provided
            .is_some_and(|key| crate::auth::constant_time_eq(key, &config.security.auth_key))
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(
                json!({"error":"平级任务管理需要已配置的管理访问密钥","code":"peer_auth_required"}),
            ),
        )
            .into_response());
    }
    Ok(())
}

#[allow(clippy::result_large_err)]
fn context(
    st: &AppState,
    headers: &HeaderMap,
    session: &str,
) -> Result<CommandTransportContext, Response> {
    require_admin(st, headers)?;
    let workspace = crate::project_scope::required(st, headers)?;
    Ok(CommandTransportContext {
        entry: CommandEntry::Http,
        actor: CommandActor {
            id: "http-authenticated-owner".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into()],
        },
        authenticated: true,
        session: Some(session.into()),
        project: Some(workspace),
        flow: None,
        capabilities: Vec::new(),
    })
}

fn response(result: CommandResult) -> Response {
    let serialized = match serde_json::to_value(&result) {
        Ok(value) => value,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if result
        .events
        .iter()
        .any(|event| event.kind == "command.audit_completion_pending")
    {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"领域操作已返回，但完成审计回执待核验；不重放","code":"peer_audit_unconfirmed","committed":true,"retryAutomatically":false}))).into_response();
    }
    if result.ok {
        return Json(serialized.get("data").cloned().unwrap_or(Value::Null)).into_response();
    }
    let status = match result.error.as_ref().map(|error| error.category) {
        Some(CommandErrorCategory::NotFound) => StatusCode::NOT_FOUND,
        Some(CommandErrorCategory::Forbidden) => StatusCode::FORBIDDEN,
        Some(CommandErrorCategory::Conflict) => StatusCode::CONFLICT,
        Some(CommandErrorCategory::Unavailable | CommandErrorCategory::Internal) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::BAD_REQUEST,
    };
    (status, Json(json!({"error":serialized["error"]["message"],"details":serialized["error"]["details"],"retryAutomatically":false}))).into_response()
}
async fn list(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(session): Path<String>,
) -> Response {
    let binding = match context(&st, &headers, &session) {
        Ok(value) => value,
        Err(response) => return response,
    };
    response(
        st.core
            .dispatch_peer_action_guarded(&binding, "peer.list", json!({}), &|| {
                anyhow::ensure!(
                    context(&st, &headers, &session).is_ok(),
                    "原HTTP平级任务身份或项目已失效"
                );
                Ok(())
            })
            .await,
    )
}
async fn detail(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((session, run)): Path<(String, String)>,
) -> Response {
    let binding = match context(&st, &headers, &session) {
        Ok(value) => value,
        Err(response) => return response,
    };
    response(
        st.core
            .dispatch_peer_action_guarded(&binding, "peer.show", json!({"runId":run}), &|| {
                anyhow::ensure!(
                    context(&st, &headers, &session).is_ok(),
                    "原HTTP平级任务身份或项目已失效"
                );
                Ok(())
            })
            .await,
    )
}
async fn control(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((session, run)): Path<(String, String)>,
    Json(body): Json<PeerControlRequest>,
) -> Response {
    let binding = match context(&st, &headers, &session) {
        Ok(value) => value,
        Err(response) => return response,
    };
    response(st.core.dispatch_peer_action_guarded(&binding, "peer.control", json!({"runId":run,"expectedRevision":body.expected_revision,"command":body.command}), &|| {
        anyhow::ensure!(context(&st, &headers, &session).is_ok(), "原HTTP平级任务身份或项目已失效"); Ok(())
    }).await)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecoverBody {
    expected_revision: u64,
}
async fn recover(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((session, run)): Path<(String, String)>,
    Json(body): Json<RecoverBody>,
) -> Response {
    let binding = match context(&st, &headers, &session) {
        Ok(value) => value,
        Err(response) => return response,
    };
    response(
        st.core
            .dispatch_peer_action_guarded(
                &binding,
                "peer.recover",
                json!({"runId":run,"expectedRevision":body.expected_revision}),
                &|| {
                    anyhow::ensure!(
                        context(&st, &headers, &session).is_ok(),
                        "原HTTP平级任务身份或项目已失效"
                    );
                    Ok(())
                },
            )
            .await,
    )
}
