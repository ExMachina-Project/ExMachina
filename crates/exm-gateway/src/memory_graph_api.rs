//! 记忆图管理写入；与只读邻域/来源CRUD分离，配置开启与管理登录都不是模型外发许可。
use super::*;
use crate::memory_admin::MemoryScope;
use axum::extract::{
    rejection::{JsonRejection, QueryRejection},
    DefaultBodyLimit,
};
use axum::http::HeaderMap;
use axum::response::Response;
use exm_core::memory::graph::{
    project_key, GraphAccessDenied, GraphCommitUnconfirmed, GraphConflict, GraphEditCommand,
    GraphEditRequest, GraphManagementAuditUnconfirmed, GraphRecord, GraphRecordTarget,
    GraphScopeRepairAuthority, GraphScopeRepairAuthorityRequired, GraphScopeRepairDenied,
    GraphScopeRepairPending, GraphScopeRepairPlan, GraphScopeRepairUnconfirmed, MemoryGraphStore,
    SourceDocument,
};

#[allow(
    clippy::result_large_err,
    reason = "Boundary validation returns the complete Axum rejection response to its handler."
)]
pub(crate) fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    require_admin_credential(state, headers)?;
    if [
        "x-exm-workspace",
        "x-exm-project",
        "x-exm-session",
        "x-exm-actor",
    ]
    .iter()
    .any(|name| headers.contains_key(*name))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"管理图不接受请求头伪造项目/会话权限","code":"invalid_scope"})),
        )
            .into_response());
    }
    Ok(())
}

#[allow(
    clippy::result_large_err,
    reason = "Boundary validation returns the complete Axum rejection response to its handler."
)]
fn require_admin_credential(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let cfg = state.core.config();
    if cfg.security.auth_key.trim().is_empty() {
        let _ = state.core.store.audit_dispatch(
            "memory-graph-management",
            &json!({"kind":"memory.graph.access","stage":"denied","reason":"auth_unconfigured"}),
        );
        return Err((
            StatusCode::FORBIDDEN,
            Json(
                json!({"error":"记忆图管理需要启用管理访问密钥","code":"admin_auth_unconfigured"}),
            ),
        )
            .into_response());
    }
    let provided = headers
        .get("x-auth-key")
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
        });
    if provided != Some(cfg.security.auth_key.as_str()) {
        let _ = state.core.store.audit_dispatch(
            "memory-graph-management",
            &json!({"kind":"memory.graph.access","stage":"denied","reason":"invalid_credential"}),
        );
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"需要管理访问密钥","code":"unauthorized"})),
        )
            .into_response());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenTargetQuery {
    target: String,
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/memory/graph/edits",
            post(edit).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route("/api/memory/graph/export", get(export))
        .route("/api/memory/graph/status", get(processing_status))
        .route("/api/memory/graph/source/:id", get(source_detail))
        .route(
            "/api/memory/graph/reopen",
            post(reopen).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/memory/graph/scope-repair/plan",
            post(scope_repair_plan).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/api/memory/graph/scope-repair/confirm",
            post(scope_repair_confirm).layer(DefaultBodyLimit::max(256 * 1024)),
        )
}

fn repair_rejection(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"error":message,"code":code,"replayAllowed":false,"retryAutomatically":false})),
    )
        .into_response()
}

struct CurrentRepairOwner<'a> {
    inner: &'a dyn GraphScopeRepairAuthority,
    current: &'a dyn Fn() -> anyhow::Result<()>,
}
impl GraphScopeRepairAuthority for CurrentRepairOwner<'_> {
    fn check_target_project(
        &self,
        target: &GraphRecordTarget,
        previous: &GraphRecord,
        project_id: &str,
    ) -> anyhow::Result<()> {
        (self.current)()?;
        self.inner
            .check_target_project(target, previous, project_id)
    }
    fn check_current_source(
        &self,
        previous: &SourceDocument,
        current: &exm_core::memory::MemoryEntry,
    ) -> anyhow::Result<()> {
        (self.current)()?;
        self.inner.check_current_source(previous, current)
    }
}
fn repair_current(
    state: &AppState,
    headers: &HeaderMap,
    target: &str,
    workspace: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        repair_workspace(state, headers).ok().as_deref() == Some(workspace)
            && crate::operation_scope::validate(&state.core, target).is_ok(),
        GraphScopeRepairDenied
    );
    Ok(())
}
fn repair_delivery_unconfirmed(committed: bool) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"code":"scope_repair_delivery_unconfirmed",
        "error":"原管理身份或项目在最终交付前失效；不交付旧计划/回执，保留真实存储事实，不重放",
        "committed":committed,"commitUnconfirmed":false,"deliveryUnconfirmed":true,"actionMayHaveCompleted":committed,
        "retryAutomatically":false,"replayAllowed":false}))).into_response()
}

/// 仅专用端点接收显式 workspace；普通管理读取、edit 和 TUI 不因此获得项目权限。
#[allow(
    clippy::result_large_err,
    reason = "Boundary validation returns the complete Axum rejection response to its handler."
)]
fn repair_workspace(state: &AppState, headers: &HeaderMap) -> Result<String, Response> {
    require_admin_credential(state, headers).map_err(|response| {
        repair_rejection(
            response.status(),
            "scope_repair_auth_required",
            "归属修复需要已配置且有效的管理凭据；凭据本身不授予目标项目或记录映射",
        )
    })?;
    if headers.get_all("x-exm-workspace").iter().count() != 1
        || ["x-exm-project", "x-exm-session", "x-exm-actor"]
            .iter()
            .any(|name| headers.contains_key(*name))
    {
        return Err(repair_rejection(
            StatusCode::BAD_REQUEST,
            "invalid_project",
            "须明确且只提供一个 X-Exm-Workspace；不接受项目 ID、会话或操作者头",
        ));
    }
    crate::project_scope::required(state, headers).map_err(|_| {
        repair_rejection(
            StatusCode::BAD_REQUEST,
            "invalid_project",
            "明确批准的项目根不是当前可信的绝对规范目录，请重新核对项目连接",
        )
    })
}

fn scope_repair_error(error: anyhow::Error) -> Response {
    // 未知可能同时包含底层 denied/conflict；必须先阻止把部分提交当作可重试拒绝。
    if error.is::<GraphScopeRepairUnconfirmed>()
        || error.is::<GraphCommitUnconfirmed>()
        || error.is::<exm_core::memory::MemoryCommitUnconfirmed>()
        || error.is::<GraphManagementAuditUnconfirmed>()
    {
        return repair_rejection(
            StatusCode::SERVICE_UNAVAILABLE,
            "scope_repair_unconfirmed",
            "归属修复结果未确认；可能已有部分历史、来源或图写入，保留计划，不重放请求或清除屏障",
        );
    }
    if error.is::<GraphScopeRepairPending>() {
        return repair_rejection(
            StatusCode::SERVICE_UNAVAILABLE,
            "scope_repair_pending",
            "归属修复仍有待核验屏障；本入口不自动恢复、重开或重放",
        );
    }
    if error.is::<GraphConflict>() {
        return repair_rejection(
            StatusCode::CONFLICT,
            "revision_conflict",
            "图、目标或来源版本已变化；保留草稿，显式重新计划并核对全部来源",
        );
    }
    if error.is::<GraphScopeRepairAuthorityRequired>() {
        return repair_rejection(
            StatusCode::FORBIDDEN,
            "scope_repair_authority_required",
            "宿主缺少可信的独立项目归属修复 owner；管理读取权不授予修复权",
        );
    }
    if error.is::<GraphAccessDenied>() || error.is::<GraphScopeRepairDenied>() {
        return repair_rejection(
            StatusCode::NOT_FOUND,
            "scope_repair_not_authorized",
            "当前明确批准的项目/目标范围内没有全部所需记录或合法原来源",
        );
    }
    if error
        .chain()
        .any(|cause| cause.is::<std::io::Error>() || cause.is::<serde_json::Error>())
    {
        return repair_rejection(
            StatusCode::SERVICE_UNAVAILABLE,
            "scope_repair_unavailable",
            "原来源、图存储或必需审计不可核验；不自动重试",
        );
    }
    repair_rejection(
        StatusCode::BAD_REQUEST,
        "invalid_scope_repair",
        "修复计划、完整引用闭包、来源身份、版本上限或同域去重校验不通过；未报告保存成功",
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScopeRepairPlanRequest {
    expected_revision: u64,
    targets: Vec<GraphRecordTarget>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScopeRepairConfirmRequest {
    plan: GraphScopeRepairPlan,
    confirmed: bool,
}

async fn scope_repair_plan(
    State(state): State<AppState>,
    scope: MemoryScope,
    headers: HeaderMap,
    query: Result<Query<FrozenTargetQuery>, QueryRejection>,
    body: Result<Json<ScopeRepairPlanRequest>, JsonRejection>,
) -> Response {
    let workspace = match repair_workspace(&state, &headers) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Ok(Query(query)) = query else {
        return repair_rejection(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "计划须明确 target、expectedRevision 及完整 targets/版本；不接受 projectId 或其他字段",
        );
    };
    let request = match body {
        Ok(Json(request)) => request,
        Err(error) => {
            return repair_rejection(
                if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                },
                "invalid_request",
                "计划请求损坏、重复字段或超过 256 KiB；未返回部分计划",
            )
        }
    };
    if !scope.explicit || query.target.trim().is_empty() {
        return repair_rejection(
            StatusCode::BAD_REQUEST,
            "invalid_scope",
            "归属修复须明确管理对象，不使用侧栏或激活对象默认值",
        );
    }
    if !state.core.config().memory_enabled || !cfg!(unix) {
        return scope_repair_error(GraphScopeRepairAuthorityRequired.into());
    }
    let result = (|| -> anyhow::Result<_> {
        let owner = state.core.memory_graph_scope_repair_owner(
            &scope,
            &workspace,
            request.expected_revision,
            &request.targets,
        )?;
        let current = || repair_current(&state, &headers, &query.target, &workspace);
        let owner = CurrentRepairOwner {
            inner: &owner,
            current: &current,
        };
        let project_id = project_key(&workspace)?;
        let plan = state.core.memory_graph_plan_legacy_project_repair(
            &scope,
            &owner,
            &query.target,
            request.expected_revision,
            &request.targets,
            &project_id,
        )?;
        Ok(
            json!({"target":query.target,"projectId":project_id,"plan":plan,"committed":false,"replayAllowed":false}),
        )
    })();
    match result {
        Ok(value) if repair_current(&state, &headers, &query.target, &workspace).is_ok() => {
            Json(value).into_response()
        }
        Ok(_) => repair_delivery_unconfirmed(false),
        Err(error) => scope_repair_error(error),
    }
}

async fn scope_repair_confirm(
    State(state): State<AppState>,
    scope: MemoryScope,
    headers: HeaderMap,
    query: Result<Query<FrozenTargetQuery>, QueryRejection>,
    body: Result<Json<ScopeRepairConfirmRequest>, JsonRejection>,
) -> Response {
    let workspace = match repair_workspace(&state, &headers) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Ok(Query(query)) = query else {
        return repair_rejection(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "确认须携带完整 plan 和 confirmed；不接受其他字段",
        );
    };
    let request = match body {
        Ok(Json(request)) => request,
        Err(error) => {
            return repair_rejection(
                if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                },
                "invalid_request",
                "确认请求损坏、重复字段或超过 256 KiB；未报告保存成功",
            )
        }
    };
    if !scope.explicit
        || query.target.trim().is_empty()
        || !request.confirmed
        || request.plan.source_versions.is_empty()
    {
        return repair_rejection(
            StatusCode::BAD_REQUEST,
            "confirmation_required",
            "须逐项核对并明确批准计划中的全部来源/版本到同一项目；不根据图连通性猜测归属",
        );
    }
    if !state.core.config().memory_enabled || !cfg!(unix) {
        return scope_repair_error(GraphScopeRepairAuthorityRequired.into());
    }
    let project_id = match project_key(&workspace) {
        Ok(value) => value,
        Err(error) => return scope_repair_error(error),
    };
    if request.plan.project_id != project_id {
        return repair_rejection(
            StatusCode::CONFLICT,
            "project_mismatch",
            "计划项目与本次明确批准的 X-Exm-Workspace 不一致，禁止执行或自动换项目",
        );
    }
    let result = (|| -> anyhow::Result<_> {
        let owner = state.core.memory_graph_scope_repair_owner(
            &scope,
            &workspace,
            request.plan.expected_revision,
            &request.plan.targets,
        )?;
        let current = || repair_current(&state, &headers, &query.target, &workspace);
        let owner = CurrentRepairOwner {
            inner: &owner,
            current: &current,
        };
        let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis())?;
        let receipt = state.core.memory_graph_edit_with_scope_repair_authority(
            &scope,
            &owner,
            &query.target,
            GraphEditRequest {
                expected_revision: request.plan.expected_revision,
                command: GraphEditCommand::ResolveLegacyProject {
                    targets: request.plan.targets,
                    project_id: project_id.clone(),
                    source_versions: request.plan.source_versions,
                    plan_fingerprint: request.plan.fingerprint,
                    confirmed: true,
                },
            },
            now_ms,
        )?;
        Ok(
            json!({"target":query.target,"projectId":project_id,"committed":true,"receipt":receipt,"replayAllowed":false}),
        )
    })();
    match result {
        Ok(value) if repair_current(&state, &headers, &query.target, &workspace).is_ok() => {
            Json(value).into_response()
        }
        Ok(_) => repair_delivery_unconfirmed(true),
        Err(error) => scope_repair_error(error),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceDetailQuery {
    target: String,
    version: u64,
}
async fn source_detail(
    State(state): State<AppState>,
    scope: MemoryScope,
    headers: HeaderMap,
    Path(id): Path<String>,
    query: Result<Query<SourceDetailQuery>, QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"来源详情须明确target和version","code":"invalid_scope"})),
        )
            .into_response();
    };
    if !scope.explicit || !state.core.config().memory_enabled || query.version == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"来源详情对象、模式或版本无效","code":"invalid_scope"})),
        )
            .into_response();
    }
    match state
        .core
        .memory_graph_source_detail(&scope, &query.target, &id, query.version)
    {
        Ok(detail) => Json(
            json!({"target":query.target,"managementOnly":true,"readOnly":true,"source":detail}),
        )
        .into_response(),
        Err(error) if error.is::<GraphAccessDenied>() => (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"当前范围内不存在该来源版本","code":"not_found"})),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"来源原版本或必需审计无法核验，不交付正文","code":"unavailable"})),
        )
            .into_response(),
    }
}

async fn processing_status(
    State(state): State<AppState>,
    scope: MemoryScope,
    headers: HeaderMap,
    query: Result<Query<FrozenTargetQuery>, QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error":"状态查询须明确target，不接受其他范围参数","code":"invalid_scope"}),
            ),
        )
            .into_response();
    };
    if !scope.explicit || !state.core.config().memory_enabled {
        return (StatusCode::FORBIDDEN, Json(json!({"error":"文件模式或未明确管理对象，图构建状态不可用","code":"graph_read_only"}))).into_response();
    }
    match state.core.memory_graph_processing_status(&scope, &query.target) {
        Ok(counts) => Json(json!({"target":query.target,"managementOnly":true,"readOnly":true,"counts":counts,
            "extractionTriggered":false,"migrationTriggered":false})).into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"当前图状态无法核验；不会自动重开、迁移或重发","code":"unavailable"}))).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReopenRequest {
    confirm: bool,
}

async fn reopen(
    State(state): State<AppState>,
    scope: MemoryScope,
    headers: HeaderMap,
    query: Result<Query<FrozenTargetQuery>, QueryRejection>,
    body: Result<Json<ReopenRequest>, JsonRejection>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers) {
        return response;
    }
    let (Ok(Query(query)), Ok(Json(ReopenRequest { confirm: true }))) = (query, body) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"须明确冻结target并确认重开核验；不会重放任何变更","code":"invalid_request"}))).into_response();
    };
    if !scope.explicit {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"须明确对象","code":"invalid_scope"})),
        )
            .into_response();
    }
    let operation_id = uuid::Uuid::new_v4().to_string();
    let audit = |stage: &str| {
        state.core.store.audit_dispatch("memory-graph-management", &json!({
        "kind":"memory.graph.reopen","operationId":operation_id,"target":query.target,"stage":stage,
    }))
    };
    if audit("pending").is_err() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"重开审计不可用；未清除关闭闩","code":"unavailable"})),
        )
            .into_response();
    }
    match MemoryGraphStore::open(&state.core.config().data_dir).and_then(|graph| graph.management_availability()) {
        Ok(availability) => {
            if audit("reopened").is_err() { return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"已重开但完成审计未确认；仅可重读，不重放变更","code":"audit_unconfirmed","replayAllowed":false}))).into_response(); }
            Json(json!({"target":query.target,"availability":availability,"replayed":false})).into_response()
        }
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"尚有原图句柄或存储/格式无法核验；关闭闩未报告解除，不自动修复或重放","code":"unavailable"}))).into_response(),
    }
}

async fn export(
    State(state): State<AppState>,
    scope: MemoryScope,
    headers: HeaderMap,
    query: Result<Query<FrozenTargetQuery>, QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"导出须明确target，不接受其他范围参数","code":"invalid_scope"})),
        )
            .into_response();
    };
    if !scope.explicit {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"须明确对象","code":"invalid_scope"})),
        )
            .into_response();
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    if now_ms <= 0 {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"宿主时间不可用"})),
        )
            .into_response();
    }
    match state.core.memory_graph_export(&scope, &query.target, now_ms as u64) {
        Ok(bytes) => ([(axum::http::header::CONTENT_TYPE, "application/json"),
            (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=memory-graph-backup.json")], bytes).into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"无法得到完整、合法的图引用闭包；未输出部分备份，原JSONL来源导出仍保留","code":"graph_backup_unavailable"}))).into_response(),
    }
}

async fn edit(
    State(state): State<AppState>,
    scope: MemoryScope,
    headers: HeaderMap,
    query: Result<Query<FrozenTargetQuery>, QueryRejection>,
    body: Result<Json<GraphEditRequest>, JsonRejection>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error":"必须提供冻结的target，不接受其他范围参数","code":"invalid_scope"}),
            ),
        )
            .into_response();
    };
    if !scope.explicit || query.target.trim().is_empty() || !state.core.config().memory_enabled {
        return (
            StatusCode::FORBIDDEN,
            Json(
                json!({"error":"文件模式或未明确管理对象，不开放图写入","code":"graph_read_only"}),
            ),
        )
            .into_response();
    }
    let request = match body {
        Ok(Json(request)) => request,
        Err(error) => {
            return (
                if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                },
                Json(json!({"error":"图变更请求无效、重复字段或超限","code":"invalid_request"})),
            )
                .into_response()
        }
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    if now_ms <= 0 {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"宿主时间不可用","code":"unavailable"})),
        )
            .into_response();
    }
    match state
        .core
        .memory_graph_edit(&scope, &query.target, request, now_ms as u64)
    {
        Ok(receipt) => {
            Json(json!({"committed":true,"target":query.target,"receipt":receipt})).into_response()
        }
        Err(error) => {
            if let Some(error) = error.downcast_ref::<GraphManagementAuditUnconfirmed>() {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":error.to_string(),"code":"audit_unconfirmed",
                    "committed":true,"target":query.target,"receipt":error.receipt,"replayAllowed":false}))).into_response();
            }
            let (status, code, message) = if error.is::<GraphCommitUnconfirmed>()
                || error.is::<GraphScopeRepairUnconfirmed>()
                || error.is::<exm_core::memory::MemoryCommitUnconfirmed>()
                || error.is::<GraphScopeRepairPending>()
            {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "commit_unconfirmed",
                    "提交结果未确认；保留草稿，不重放原请求或清除归属修复屏障",
                )
            } else if error.is::<GraphConflict>() {
                (
                    StatusCode::CONFLICT,
                    "revision_conflict",
                    "图已变化；保留草稿，显式重读并重新确认，不自动重基",
                )
            } else if error.is::<GraphAccessDenied>() {
                (
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "当前范围内没有该记录或所需来源",
                )
            } else if error.is::<GraphScopeRepairAuthorityRequired>() {
                (
                    StatusCode::FORBIDDEN,
                    "scope_repair_authority_required",
                    "普通 edit 不授予归属修复权；请使用独立的项目归属计划和确认入口",
                )
            } else if error
                .chain()
                .any(|cause| cause.downcast_ref::<std::io::Error>().is_some())
            {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "图存储不可用；保留草稿并显式重读，不自动重试",
                )
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "图关系、证据、权限域或记录版本不匹配，未报告保存成功",
                )
            };
            (
                status,
                Json(json!({"error":message,"code":code,"replayAllowed":false})),
            )
                .into_response()
        }
    }
}

#[cfg(all(test, unix))]
mod scope_repair_tests;
#[cfg(test)]
mod tests;
