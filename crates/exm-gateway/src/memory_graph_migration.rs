//! 本地启动登记的隔离副本管理；网络端从不解析或登记文件路径。
use super::*;
use crate::memory_admin::MemoryScope;
use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        DefaultBodyLimit,
    },
    http::HeaderMap,
    response::Response,
    Extension,
};
use exm_core::memory::graph::{
    GraphAccessDenied, GraphCommitUnconfirmed, GraphConflict, GraphMigrationCopy,
    GraphMigrationCopyCommand, GraphMigrationCopyReadbackUnconfirmed,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    target: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Change {
    copy_id: String,
    confirm: bool,
    command: GraphMigrationCopyCommand,
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/memory/graph/migration",
        get(preflight)
            .post(change)
            .layer(DefaultBodyLimit::max(8192)),
    )
}

async fn preflight(
    State(state): State<AppState>,
    scope: MemoryScope,
    headers: HeaderMap,
    copy: Option<Extension<Arc<GraphMigrationCopy>>>,
    query: Result<Query<Target>, QueryRejection>,
) -> Response {
    if let Err(response) = crate::memory_graph_api::require_admin(&state, &headers) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return invalid();
    };
    if !scope.explicit || !state.core.config().memory_enabled {
        return invalid();
    }
    let Some(Extension(copy)) = copy else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"本地宿主未登记隔离迁移副本","code":"copy_unavailable"})),
        )
            .into_response();
    };
    let operation = uuid::Uuid::new_v4().to_string();
    let audit = |stage: &str| {
        state.core.store.audit_dispatch("memory-graph-management",&json!({
        "kind":"memory.graph.migration.preflight","operationId":operation,"copyId":copy.id(),"target":query.target,"stage":stage,
    }))
    };
    if audit("pending").is_err() {
        return unavailable(false);
    }
    match copy.preflight(&scope) {
        Ok(status) => {
            if audit("prepared_for_delivery").is_err() {
                return unavailable(false);
            }
            Json(json!({"target":query.target,"managementOnly":true,"readOnly":true,"migrationTriggered":false,"extractionTriggered":false,"workspace":status})).into_response()
        }
        Err(error) => {
            let _ = audit("not_delivered");
            failure(error)
        }
    }
}

async fn change(
    State(state): State<AppState>,
    scope: MemoryScope,
    headers: HeaderMap,
    copy: Option<Extension<Arc<GraphMigrationCopy>>>,
    query: Result<Query<Target>, QueryRejection>,
    body: Result<Json<Change>, JsonRejection>,
) -> Response {
    if let Err(response) = crate::memory_graph_api::require_admin(&state, &headers) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return invalid();
    };
    let change = match body {
        Ok(Json(change)) => change,
        Err(error) => {
            if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                return (StatusCode::PAYLOAD_TOO_LARGE,Json(json!({"error":"隔离批次命令超过硬上限","code":"invalid_request","replayAllowed":false}))).into_response();
            }
            return invalid();
        }
    };
    if !scope.explicit || !state.core.config().memory_enabled || !change.confirm {
        return invalid();
    }
    let Some(Extension(copy)) = copy else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"隔离副本不可用","code":"copy_unavailable"})),
        )
            .into_response();
    };
    if change.copy_id != copy.id() {
        return (StatusCode::CONFLICT,Json(json!({"error":"副本实例已变化；重新预检，不重放","code":"copy_changed","replayAllowed":false}))).into_response();
    }
    let operation = uuid::Uuid::new_v4().to_string();
    let action = change.command.action_key();
    let audit = |stage: &str| {
        state.core.store.audit_dispatch("memory-graph-management",&json!({
        "kind":"memory.graph.migration.edit","operationId":operation,"copyId":copy.id(),"target":query.target,"action":action,"stage":stage,
    }))
    };
    if audit("pending").is_err() {
        return unavailable(false);
    }
    let now = chrono::Utc::now().timestamp_millis();
    if now <= 0 {
        return unavailable(false);
    }
    match copy.apply(&scope, change.command, now as u64) {
        Ok(status) => {
            if audit("applied").is_err() {
                return unavailable(true);
            }
            Json(json!({"applied":true,"target":query.target,"copyId":copy.id(),"replayed":false,"extractionTriggered":false,"workspace":status})).into_response()
        }
        Err(error) => {
            let _ = audit(if error.is::<GraphAccessDenied>() {
                "denied"
            } else {
                "not_confirmed"
            });
            failure(error)
        }
    }
}
fn invalid() -> Response {
    (StatusCode::BAD_REQUEST,Json(json!({"error":"须明确target、副本实例、确认和闭合批次命令，不接收文件路径","code":"invalid_request","replayAllowed":false}))).into_response()
}
fn unavailable(applied: bool) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE,Json(json!({"error":"必需审计或回读未确认；保留操作状态并显式重读，不重放","code":"audit_unconfirmed","applied":applied,"replayAllowed":false}))).into_response()
}
fn failure(error: anyhow::Error) -> Response {
    if error.is::<GraphMigrationCopyReadbackUnconfirmed>() {
        return unavailable(true);
    }
    let (status, code) = if error.is::<GraphConflict>() {
        (StatusCode::CONFLICT, "revision_conflict")
    } else if error.is::<GraphAccessDenied>() {
        (StatusCode::NOT_FOUND, "not_found")
    } else if error.is::<GraphCommitUnconfirmed>() {
        (StatusCode::SERVICE_UNAVAILABLE, "commit_unconfirmed")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "copy_unavailable")
    };
    (status,Json(json!({"error":"隔离迁移未确认；须显式预检或重开，不重放批次，不自动修复或提取","code":code,"replayAllowed":false}))).into_response()
}
