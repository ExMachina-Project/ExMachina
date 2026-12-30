//! 实验性设备HTTP边界：认证只授权管理，不替代Agent白名单、grant或逐次采集确认。
use super::*;
use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit},
    http::HeaderMap,
    response::Response,
};
use exm_core::{
    command::{CommandActor, CommandActorKind, CommandEntry},
    command_service::CommandTransportContext,
    device::{
        DeviceCapability, DeviceError, DeviceErrorCategory, DeviceManagement, DiscoveryRequest,
    },
};
use serde::de::DeserializeOwned;
use std::collections::BTreeSet;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/nexus/devices", get(directory))
        .route("/api/nexus/devices/discover", post(discover))
        .route("/api/nexus/devices/:id", axum::routing::delete(unpair))
        .route("/api/nexus/devices/:id/status", get(status))
        .route("/api/nexus/devices/:id/pair", post(pair))
        .route("/api/nexus/devices/:id/grants", post(grant))
        .route("/api/nexus/devices/:id/revoke", post(revoke))
        .route("/api/nexus/devices/:id/connect", post(connect))
        .route("/api/nexus/devices/:id/disconnect", post(disconnect))
        .route(
            "/api/nexus/devices/:id/camera-confirmation",
            post(confirm_camera),
        )
        .route(
            "/api/nexus/devices/:id/actions/audio-play",
            post(audio_play),
        )
        .route(
            "/api/nexus/devices/:id/actions/camera-capture",
            post(camera_capture),
        )
        .route(
            "/api/nexus/devices/:id/actions/:request/cancel",
            post(cancel),
        )
        .layer(DefaultBodyLimit::max(16 * 1024))
}

pub(crate) fn auth_required() -> Response {
    failure(
        StatusCode::UNAUTHORIZED,
        "device_auth_required",
        "设备管理需要已配置的管理密钥",
        false,
    )
}

#[allow(clippy::result_large_err)]
fn context(
    st: &AppState,
    headers: &HeaderMap,
    session: Option<&str>,
) -> Result<CommandTransportContext, Response> {
    let config = st.core.config();
    let supplied = headers
        .get("x-auth-key")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
        });
    if config.security.auth_key.trim().is_empty()
        || !supplied
            .is_some_and(|key| crate::auth::constant_time_eq(key, &config.security.auth_key))
    {
        return Err(auth_required());
    }
    let project = crate::project_scope::required(st, headers).map_err(|rejection| {
        let status = rejection.status();
        let code = if status == StatusCode::FORBIDDEN {
            "forbidden"
        } else {
            "invalid_request"
        };
        failure(status, code, "设备请求需要有效的原项目目录", false)
    })?;
    if let Some(id) = session {
        let allowed = st
            .core
            .store
            .get_session(id)
            .ok()
            .flatten()
            .is_some_and(|original| {
                original.workspace.as_deref() == Some(project.as_str())
                    && original.collaboration_id.is_none()
                    && !(original.parent_session.is_some() && original.parent_upto.is_none())
            });
        if !allowed {
            return Err(failure(
                StatusCode::NOT_FOUND,
                "not_found",
                "原会话不在当前项目或为只读证据会话",
                false,
            ));
        }
    }
    Ok(CommandTransportContext {
        entry: CommandEntry::Http,
        actor: CommandActor {
            id: "http-authenticated-owner".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into()],
        },
        authenticated: true,
        session: session.map(str::to_owned),
        project: Some(project),
        flow: None,
        capabilities: Vec::new(),
    })
}

/// 旧Agent图允许不同读取模式；只有设备管理鉴权与冻结项目同时成立才附加设备分区。
pub(crate) fn topology_nodes(st: &AppState, headers: &HeaderMap) -> Option<Vec<Value>> {
    let ctx = context(st, headers, None).ok()?;
    let directory = st.core.device_directory(&ctx).ok()?;
    Some(directory["devices"].as_array()?.iter().map(|snapshot| json!({
        "nodeType":"physical_device","experimental":true,"deviceId":snapshot["record"]["id"],
        "name":snapshot["record"]["name"],"deviceKind":snapshot["record"]["kind"],
        "capabilities":snapshot["record"]["capabilities"],"status":snapshot["runtime"]["status"],
        "enabled":snapshot["record"]["enabled"],"grants":snapshot["record"]["grants"]
    })).collect())
}

fn failure(status: StatusCode, code: &str, message: &str, unknown: bool) -> Response {
    failure_for(status, code, message, unknown, None)
}
fn failure_for(
    status: StatusCode,
    code: &str,
    message: &str,
    unknown: bool,
    request: Option<&str>,
) -> Response {
    (status, Json(json!({"experimental":true,"requestId":request.map(str::to_owned).unwrap_or_else(exm_core::types::new_id),"status":if code=="unsupported" {"unsupported"} else {"failed"},
        "code":code,"error":message,"commitUnconfirmed":unknown,"replayAllowed":false,"retryAutomatically":false}))).into_response()
}
fn response(result: Result<Value, DeviceError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            let status = match error.category {
                DeviceErrorCategory::InvalidRequest | DeviceErrorCategory::InvalidMedia => {
                    StatusCode::BAD_REQUEST
                }
                DeviceErrorCategory::Forbidden => StatusCode::FORBIDDEN,
                DeviceErrorCategory::NotFound => StatusCode::NOT_FOUND,
                DeviceErrorCategory::Conflict | DeviceErrorCategory::Cancelled => {
                    StatusCode::CONFLICT
                }
                DeviceErrorCategory::LimitExceeded => StatusCode::PAYLOAD_TOO_LARGE,
                DeviceErrorCategory::Unsupported => StatusCode::NOT_IMPLEMENTED,
                DeviceErrorCategory::Unavailable
                | DeviceErrorCategory::Internal
                | DeviceErrorCategory::CommitUnconfirmed => StatusCode::SERVICE_UNAVAILABLE,
            };
            failure_for(
                status,
                error.category.as_str(),
                &error.message,
                error.category == DeviceErrorCategory::CommitUnconfirmed,
                error.request_id.as_deref(),
            )
        }
    }
}
#[allow(clippy::result_large_err)]
fn body<T: DeserializeOwned>(body: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    body.map(|Json(value)| value).map_err(|error| {
        // 在这里归一提取错误，避免外层 415/422 通用处理丢掉设备回执字段。
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                "limit_exceeded",
                "设备请求正文超过 16 KiB",
                false,
            )
        } else {
            failure(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "设备请求需要符合协议的 JSON 正文",
                false,
            )
        }
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DiscoverBody {
    request: DiscoveryRequest,
    confirmed: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GrantBody {
    agent_id: String,
    session_id: String,
    capabilities: BTreeSet<DeviceCapability>,
    confirmed: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubjectBody {
    agent_id: String,
    session_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfirmBody {
    agent_id: String,
    session_id: String,
    confirmed: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AudioBody {
    agent_id: String,
    session_id: String,
    asset: String,
}

async fn directory(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let ctx = match context(&st, &headers, None) {
        Ok(ctx) => ctx,
        Err(error) => return error,
    };
    response(st.core.device_directory(&ctx))
}
async fn discover(
    State(st): State<AppState>,
    headers: HeaderMap,
    input: Result<Json<DiscoverBody>, JsonRejection>,
) -> Response {
    let ctx = match context(&st, &headers, None) {
        Ok(ctx) => ctx,
        Err(error) => return error,
    };
    let input = match body(input) {
        Ok(input) => input,
        Err(error) => return error,
    };
    response(
        st.core
            .manage_device(
                &ctx,
                DeviceManagement::Discover {
                    request: input.request,
                    confirmed: input.confirmed,
                },
            )
            .await,
    )
}
async fn pair(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    input: Result<Json<GrantBody>, JsonRejection>,
) -> Response {
    grant_or_pair(st, headers, id, input, true).await
}
async fn grant(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    input: Result<Json<GrantBody>, JsonRejection>,
) -> Response {
    grant_or_pair(st, headers, id, input, false).await
}
async fn grant_or_pair(
    st: AppState,
    headers: HeaderMap,
    id: String,
    input: Result<Json<GrantBody>, JsonRejection>,
    pair: bool,
) -> Response {
    if let Err(error) = context(&st, &headers, None) {
        return error;
    }
    let input = match body(input) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let ctx = match context(&st, &headers, Some(&input.session_id)) {
        Ok(ctx) => ctx,
        Err(error) => return error,
    };
    let command = if pair {
        DeviceManagement::Pair {
            device_id: id,
            agent_id: input.agent_id,
            session_id: Some(input.session_id),
            capabilities: input.capabilities,
            confirmed: input.confirmed,
        }
    } else {
        DeviceManagement::Grant {
            device_id: id,
            agent_id: input.agent_id,
            session_id: Some(input.session_id),
            capabilities: input.capabilities,
            confirmed: input.confirmed,
        }
    };
    response(st.core.manage_device(&ctx, command).await)
}

async fn simple(st: AppState, headers: HeaderMap, command: DeviceManagement) -> Response {
    let ctx = match context(&st, &headers, None) {
        Ok(ctx) => ctx,
        Err(error) => return error,
    };
    response(st.core.manage_device(&ctx, command).await)
}
async fn unpair(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    simple(st, headers, DeviceManagement::Unpair { device_id: id }).await
}
async fn revoke(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    simple(st, headers, DeviceManagement::Revoke { device_id: id }).await
}
async fn connect(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    simple(st, headers, DeviceManagement::Connect { device_id: id }).await
}
async fn disconnect(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    simple(st, headers, DeviceManagement::Disconnect { device_id: id }).await
}
async fn status(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    simple(st, headers, DeviceManagement::Status { device_id: id }).await
}

async fn confirm_camera(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    input: Result<Json<ConfirmBody>, JsonRejection>,
) -> Response {
    if let Err(error) = context(&st, &headers, None) {
        return error;
    }
    let input = match body(input) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let ctx = match context(&st, &headers, Some(&input.session_id)) {
        Ok(ctx) => ctx,
        Err(error) => return error,
    };
    response(
        st.core
            .manage_device(
                &ctx,
                DeviceManagement::ConfirmCamera {
                    device_id: id,
                    agent_id: input.agent_id,
                    session_id: input.session_id,
                    confirmed: input.confirmed,
                },
            )
            .await,
    )
}
async fn audio_play(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    input: Result<Json<AudioBody>, JsonRejection>,
) -> Response {
    if let Err(error) = context(&st, &headers, None) {
        return error;
    }
    let input = match body(input) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let ctx = match context(&st, &headers, Some(&input.session_id)) {
        Ok(ctx) => ctx,
        Err(error) => return error,
    };
    response(
        st.core
            .execute_device_action(
                &ctx,
                &input.agent_id,
                &id,
                exm_core::types::ToolName::DeviceAudioPlay,
                Some(&input.asset),
            )
            .await,
    )
}
async fn camera_capture(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    input: Result<Json<SubjectBody>, JsonRejection>,
) -> Response {
    if let Err(error) = context(&st, &headers, None) {
        return error;
    }
    let input = match body(input) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let ctx = match context(&st, &headers, Some(&input.session_id)) {
        Ok(ctx) => ctx,
        Err(error) => return error,
    };
    response(
        st.core
            .execute_device_action(
                &ctx,
                &input.agent_id,
                &id,
                exm_core::types::ToolName::DeviceCameraCapture,
                None,
            )
            .await,
    )
}
async fn cancel(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, request)): Path<(String, String)>,
    input: Result<Json<SubjectBody>, JsonRejection>,
) -> Response {
    if let Err(error) = context(&st, &headers, None) {
        return error;
    }
    let input = match body(input) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let ctx = match context(&st, &headers, Some(&input.session_id)) {
        Ok(ctx) => ctx,
        Err(error) => return error,
    };
    if !st.core.devices().active_requests().iter().any(|active| {
        active["requestId"].as_str() == Some(request.as_str())
            && active["deviceId"].as_str() == Some(id.as_str())
    }) {
        return failure(
            StatusCode::NOT_FOUND,
            "not_found",
            "设备活动请求不存在",
            false,
        );
    }
    response(
        st.core
            .manage_device(
                &ctx,
                DeviceManagement::Cancel {
                    request_id: request,
                    agent_id: input.agent_id,
                    session_id: input.session_id,
                },
            )
            .await,
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod test_evidence;

#[cfg(test)]
mod publication_error_tests;
