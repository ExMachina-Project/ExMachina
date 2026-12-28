//! gateway/platform/approvals —— 自 platform.rs 按资源域拆出（纯搬移，零行为变更）

// ---------------------------------------------------------------- 执行审批

use super::*;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalsQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    pub workspace: Option<String>,
    pub target: Option<String>,
}

pub async fn list_approvals(
    State(st): State<AppState>,
    Query(q): Query<ApprovalsQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(50).clamp(1, 1000);
    if let Some(target) = q.target.as_deref() {
        if let Err((status, body)) = crate::operation_scope::validate(&st.core, target) {
            return (status, body).into_response();
        }
    }
    let root = if let Some(raw) = q.workspace.as_deref() {
        match crate::project_scope::pinned(&st, raw) {
            Ok(root) => Some(root),
            Err(response) => return response,
        }
    } else {
        None
    };
    // 浏览过滤不改变裁决来源；在 take 之前按原审批会话解析对象。
    let result = st
        .core
        .approval_list(q.status.as_deref(), 1000)
        .and_then(|items| {
            let mut visible = Vec::new();
            for item in items {
                let workspace = st.core.approval_workspace(&item)?;
                if workspace.as_deref() != root.as_deref().and_then(|path| path.to_str()) {
                    continue;
                }
                if let Some(target) = q.target.as_deref() {
                    let session = st.core.store.get_session(&item.session_id)?;
                    if !session.is_some_and(|session| session.group_id == target) {
                        continue;
                    }
                }
                visible.push(item);
                if visible.len() >= limit {
                    break;
                }
            }
            Ok(visible)
        });
    match result {
        Ok(items) => Json(serde_json::to_value(items).unwrap_or(Value::Null)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn approve_request(
    State(st): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<ApproveBody>>,
) -> impl IntoResponse {
    // 档位缺省 once（旧客户端不带 body 的兼容口径）
    let scope = body
        .and_then(|Json(b)| b.scope)
        .unwrap_or_else(|| "once".to_string());
    let decision =
        match scope.as_str() {
            "session" => exm_core::types::ApprovalScope::Session,
            "allowlist" => exm_core::types::ApprovalScope::Allowlist,
            "once" => exm_core::types::ApprovalScope::Once { approve: true },
            other => return (
                StatusCode::BAD_REQUEST,
                Json(
                    json!({ "error": format!("未知档位: {other}（可选 once/session/allowlist）") }),
                ),
            )
                .into_response(),
        };
    match st.core.approval_decide_scoped(&id, decision).await {
        Ok(r) => Json(serde_json::to_value(r).unwrap_or(Value::Null)).into_response(),
        Err(error) => decision_error(&id, error),
    }
}

/// approve 请求体（approval-ergonomics）：`scope` 缺省 once（不带 body 的旧客户端兼容）
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ApproveBody {
    #[serde(default)]
    pub scope: Option<String>,
}

pub async fn deny_request(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match st.core.approval_decide(&id, false).await {
        Ok(r) => Json(serde_json::to_value(r).unwrap_or(Value::Null)).into_response(),
        Err(error) => decision_error(&id, error),
    }
}

fn decision_error(id: &str, error: anyhow::Error) -> axum::response::Response {
    if let Some(device) = error
        .downcast_ref::<exm_core::device::DeviceError>()
        .filter(|device| {
            device.category == exm_core::device::DeviceErrorCategory::CommitUnconfirmed
        })
    {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"approvalId":id,"requestId":device.request_id,
            "code":"device_commit_unconfirmed","commitUnconfirmed":true,"actionMayHaveCompleted":true,
            "retryAutomatically":false,"replayAllowed":false,
            "error":"审批动作可能已完成，但设备配置或回收仍待核验；不重放审批、命令或白名单保存"}))).into_response();
    }
    if error.is::<exm_core::ConfigRevisionConflict>() {
        return (StatusCode::CONFLICT, Json(json!({"approvalId":id,"code":"config_revision_conflict",
            "commitUnconfirmed":false,"actionMayHaveCompleted":true,"retryAutomatically":false,"replayAllowed":false,
            "error":"审批动作可能已执行，但后续配置授权因原快照变化被拒绝；先显式核验原审批，不重放原命令或覆盖新配置"}))).into_response();
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error":error.to_string(),"retryAutomatically":false,"replayAllowed":false})),
    )
        .into_response()
}

#[cfg(test)]
#[path = "approvals_config_tests.rs"]
mod config_error_tests;

// ---------------------------------------------------------------- 通道网关（webhook 通道）
