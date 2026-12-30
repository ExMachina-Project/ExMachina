//! gateway/sessions —— 自 lib.rs 按资源域拆出（纯搬移，零行为变更）

use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EffortBody {
    /// low | medium | high；空/null = 恢复端点默认
    effort: Option<String>,
    /// 推理 token 硬上限（≥1024 生效；null = 默认安全网 16384）。reasoning+content
    /// 共享预算，防推理模型思考无限烧（anti-runaway-thinking）
    #[serde(default)]
    reasoning_token_cap: Option<u32>,
}

/// 会话内容检索参数（session-search）
#[derive(Deserialize)]
pub(crate) struct SearchParams {
    /// 关键词（去空白后为空 → 400）
    q: Option<String>,
    /// 结果会话上限（缺省 20，钳制 1~50）
    limit: Option<usize>,
    workspace: Option<String>,
    target: Option<String>,
}

/// 会话内容检索（GET /api/sessions/search）：标题 + 最近 200 条消息正文，
/// 大小写不敏感；标题命中优先、同组按活跃倒序；返回命中片段（含 messageId）。
#[allow(clippy::result_large_err)]
pub(crate) async fn search_sessions(
    State(st): State<AppState>,
    Query(p): Query<SearchParams>,
) -> impl IntoResponse {
    let query = p.q.unwrap_or_default().trim().to_string();
    if let Some(target) = p.target.as_deref() {
        if let Err(error) = crate::operation_scope::validate(&st.core, target) {
            return error.into_response();
        }
    }
    if query.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "q 不能为空" })),
        )
            .into_response();
    }
    let limit = p.limit.unwrap_or(20).clamp(1, 50);
    let root = match p
        .workspace
        .as_deref()
        .map(|raw| crate::project_scope::pinned(&st, raw))
        .transpose()
    {
        Ok(root) => root,
        Err(response) => return response,
    };
    match st.core.store.search_sessions_scoped(
        &query,
        limit,
        root.as_deref().and_then(std::path::Path::to_str),
        p.target.as_deref(),
    ) {
        Ok(hits) => Json(json!({ "query": query, "hits": hits })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 当前模型思考强度与推理 token 上限（None = 默认安全网 16384）
pub(crate) async fn get_effort() -> impl IntoResponse {
    Json(json!({
        "effort": exm_core::provider::reasoning_effort(),
        "reasoningTokenCap": exm_core::provider::reasoning_token_cap(),
        "effectiveCap": exm_core::provider::reasoning_token_cap().unwrap_or(16384),
    }))
}

/// 设置模型思考强度（进程级，重启后回到端点默认；客户端可自行记忆并在启动时重设）。
/// body.reasoningTokenCap：推理 token 硬上限（≥1024 生效；null/缺省 = 默认安全网
/// 16384）——对推理模型（reasoning+content 共享预算）这是防「思考无限烧」的硬闸。
pub(crate) async fn put_effort(Json(body): Json<EffortBody>) -> impl IntoResponse {
    if let Some(raw) = body.effort.as_deref() {
        exm_core::provider::set_reasoning_effort(Some(raw));
    }
    if let Some(cap) = body.reasoning_token_cap {
        exm_core::provider::set_reasoning_token_cap(Some(cap));
    }
    Json(json!({
        "ok": true,
        "effort": exm_core::provider::reasoning_effort(),
        "reasoningTokenCap": exm_core::provider::reasoning_token_cap(),
        "effectiveCap": exm_core::provider::reasoning_token_cap().unwrap_or(16384),
    }))
}

// ---------------------------------------------------------------- 工作目录（干活的项目）

/// 当前生效工作区根：显式工作目录 > 激活组声明 > 全局根
pub(crate) async fn get_workspace(State(st): State<AppState>) -> impl IntoResponse {
    let global = st.core.config().workspace_root.clone();
    let explicit = st.core.registry().active_workspace();
    let path = st.core.registry().effective_workspace(&global);
    Json(
        json!({ "workspace": path.to_string_lossy(), "explicit": explicit, "scoped": exm_core::workspace::current().is_some() }),
    )
}

#[derive(Deserialize)]
pub(crate) struct WorkspaceBody {
    /// 项目目录路径；空/null = 清除（回退组声明 / 全局根）
    path: Option<String>,
}

/// 设置工作目录（智能体与智能体组通用；目录必须已存在）
pub(crate) async fn put_workspace(
    State(st): State<AppState>,
    Json(body): Json<WorkspaceBody>,
) -> impl IntoResponse {
    let path = body
        .path
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    match st.core.registry().set_active_workspace(path.as_deref()) {
        Ok(()) => {
            let global = st.core.config().workspace_root.clone();
            let eff = st.core.registry().effective_workspace(&global);
            Json(json!({ "ok": true, "workspace": eff.to_string_lossy() })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct ChatBody {
    text: String,
    /// 图片附件（data URL，多模态输入；随本轮进入规划）
    #[serde(default)]
    images: Vec<String>,
    /// 本轮模式（思考模式）：direct = 强制 L0 直答；full = 强制拆解派发。缺省 = 跟随指挥体规划
    #[serde(default)]
    mode: Option<String>,
    /// 子代理直聊目标：非空 = 本轮绕过编排，直接与该子个体对话（桌面端子代理会话）
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    peer: Option<exm_core::peer::PeerStartOptions>,
}

pub(crate) async fn chat(
    State(st): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<ChatBody>,
) -> impl IntoResponse {
    if body.text.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "text 不能为空" })),
        )
            .into_response();
    }
    let session = st.core.store.get_session(&id).ok().flatten();
    if session.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "会话不存在" })),
        )
            .into_response();
    }
    if let Some(session) = &session {
        if session.group_type == exm_core::types::GroupType::Peer {
            if (session.parent_session.is_some() && session.parent_upto.is_none())
                || body.agent.is_some()
                || body.mode.is_some()
                || !body.images.is_empty()
            {
                return (StatusCode::BAD_REQUEST, Json(json!({"error":"平级根不接受成员直聊、层级规划模式或未绑定的图片输入；证据会话不能另起任务"}))).into_response();
            }
        } else if body.peer.is_some() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"只有平级根会话接受本次实例/汇报者选择"})),
            )
                .into_response();
        }
    }
    let input_context = if st.core.config().experiments.instruction_memory {
        match crate::instruction_memory_api::context(&st, &headers, &id) {
            Ok(context) => Some(context),
            Err(response) => return response,
        }
    } else {
        None
    };
    // 202 受理，运行过程经 WS 推流（core.chat：会话串行 + followup/collect）
    let core = st.core.clone();
    let text = body.text.clone();
    let images = body.images.clone();
    if !images.is_empty() {
        core.stage_images(&id, images);
    }
    if let Some(mode) = &body.mode {
        exm_core::orchestrator::set_session_mode(&id, mode);
    }
    let agent = body.agent.clone();
    let peer = body.peer;
    // steering 分流（capability-parity 3.4，与 /steer 端点同口径）：会话运行中时
    // 普通发送立即作为 steering 受理（不排队开新轮、不同步等待、绝不取消）；
    // 空闲回落普通轮次。WebChat（WebUI 内置聊天）走本端点，与 QQ 等通道
    // 适配器的分流语义完全一致（session-steering spec「聊天通道消息立即引导」）。
    // 子代理直聊不分流（chat_with_agent 有独立的执行面）。
    if agent.is_none() {
        let admission = match &input_context {
            Some(context) => st.core.admit_user_steering(context, &text, Some("webui")),
            None => st.core.admit_steering(&id, &text, Some("webui")),
        };
        match admission {
            Ok(exm_core::SteeringAdmission::Running) => {
                return (
                    StatusCode::ACCEPTED,
                    Json(json!({
                        "accepted": true,
                        "status": "steering_accepted",
                        "running": true,
                        "interrupted": false,
                    })),
                )
                    .into_response();
            }
            Ok(exm_core::SteeringAdmission::Idle) => {}
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        }
    }
    tokio::spawn(async move {
        let execute = async {
            match &agent {
                // 子代理直聊：绕过编排，与该子个体单独对话（用户可见派发任务与传回内容，可直接追问）
                Some(a) => core.chat_with_agent(&id, a, &text).await,
                None => match peer {
                    Some(options) => {
                        core.chat_peer_scoped(
                            &id,
                            &text,
                            exm_core::types::ToolScope::Computer,
                            options,
                        )
                        .await
                    }
                    None => core.chat(&id, &text).await,
                },
            }
        };
        let result = if let Some(context) = &input_context {
            exm_core::instruction_memory::with_input_authority(&core.store, context, &text, execute)
                .await
                .and_then(|result| result)
        } else {
            execute.await
        };
        if let Err(e) = result {
            exm_core::types::broadcast_core_event(
                &core.events,
                CoreEvent {
                    kind: "run.error".into(),
                    session_id: id.clone(),
                    payload: json!({ "message": e.to_string() }),
                },
            );
        }
    });
    (StatusCode::ACCEPTED, Json(json!({ "accepted": true }))).into_response()
}

pub(crate) async fn get_graph(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.store.latest_graph(&id) {
        Ok(Some(g)) => Json(serde_json::to_value(g).unwrap_or(Value::Null)).into_response(),
        Ok(None) => Json(json!({ "nodes": [] })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct RenameSessionBody {
    title: String,
}

pub(crate) async fn rename_session(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<RenameSessionBody>,
) -> impl IntoResponse {
    let title = b.title.trim().to_string();
    if title.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "标题不能为空" })),
        )
            .into_response();
    }
    match st.core.store.update_session_title(&id, &title) {
        Ok(_) => Json(json!({ "ok": true, "title": title })).into_response(),
        // 「会话不存在」→ 404（REST 状态码矩阵：路径资源不存在不落 500；审计 REST P1-1）
        Err(e) if e.to_string().contains("会话不存在") => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct PinSessionBody {
    pinned: bool,
}

/// 会话置顶切换（PUT /api/sessions/:id/pin）
pub(crate) async fn pin_session(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<PinSessionBody>,
) -> impl IntoResponse {
    match st.core.toggle_session_pin(&id, b.pinned) {
        Ok(_) => Json(json!({ "ok": true, "pinned": b.pinned })).into_response(),
        // 「会话不存在」→ 404（REST 状态码矩阵；审计 REST P1-1）
        Err(e) if e.to_string().contains("会话不存在") => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionBatchBody {
    /// batch 动作：archive（归档）/ unarchive（恢复）/ delete（删除）
    action: String,
    ids: Vec<String>,
}

/// 会话批量操作（POST /api/sessions/batch）。
/// 逐条独立执行（单条失败不断整批），返回作用计数与失败明细——
/// 批量语义 = 「尽力而为 + 全量反馈」，前端据 failed 提示部分失败。
pub(crate) async fn session_batch(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(b): Json<SessionBatchBody>,
) -> impl IntoResponse {
    if b.ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "ids 不能为空" })),
        )
            .into_response();
    }
    if let Some(header) = headers.get("x-exm-workspace") {
        let raw = match header.to_str() {
            Ok(value) => crate::ws::percent_decode(value),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "项目目录请求头无效" })),
                )
                    .into_response()
            }
        };
        let root = match crate::project_scope::pinned(&st, &raw) {
            Ok(root) => root,
            Err(response) => return response,
        };
        for id in &b.ids {
            let Some(session) = st
                .core
                .store
                .get_session(id)
                .ok()
                .flatten()
                .filter(|session| session.workspace.as_deref() == root.to_str())
            else {
                continue; // 不存在/不属本项目 → 执行环 failed 明细（尽力而为语义）
            };
            if session.collaboration_id.is_some() {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": "协作成员会话不能批量操作" })),
                )
                    .into_response();
            }
        }
    } else {
        // 无项目头（全局视角）：不存在的 id 与工作区会话不在此拦截——
        // 前者进 failed 明细，后者 set_session_archived/delete 会按 scope
        // 规则给出错误并进 failed（尽力而为 + 全量反馈）。只拦协作成员硬错误。
        for id in &b.ids {
            if let Some(session) = st.core.store.get_session(id).ok().flatten() {
                if session.collaboration_id.is_some() {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": "协作成员会话不能批量操作" })),
                    )
                        .into_response();
                }
            }
        }
    }
    let mut ok_count = 0usize;
    let mut failed: Vec<Value> = Vec::new();
    for id in &b.ids {
        let r = match b.action.as_str() {
            "archive" => st.core.set_session_archived(id, true),
            "unarchive" => st.core.set_session_archived(id, false),
            "delete" => st.core.delete_session(id),
            other => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("未知动作: {other}") })),
                )
                    .into_response();
            }
        };
        match r {
            Ok(()) => ok_count += 1,
            Err(e) => failed.push(json!({ "id": id, "error": e.to_string() })),
        }
    }
    Json(json!({
        "ok": failed.is_empty(),
        "action": b.action,
        "affected": ok_count,
        "failed": failed,
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FlowArchiveBody {
    /// 归档范围：flow（单流，channelId+chatKey）/ channel（整通道）
    scope: String,
    channel_id: String,
    #[serde(default)]
    chat_key: Option<String>,
}

/// 按流/按通道归档旧会话（POST /api/sessions/flow-archive，session-management）。
/// 圈定范围 = title 前缀解析；各流活跃绑定会话豁免（下条消息继续复用）。
/// 返回归档/豁免计数，前端回执展示。
pub(crate) async fn session_flow_archive(
    State(st): State<AppState>,
    Json(b): Json<FlowArchiveBody>,
) -> impl IntoResponse {
    let scope = match (b.scope.as_str(), b.chat_key.as_deref()) {
        ("flow", Some(k)) if !k.is_empty() => exm_core::session_origin::ArchiveScope::Flow {
            channel_id: b.channel_id.clone(),
            chat_key: k.to_string(),
        },
        ("channel", _) => exm_core::session_origin::ArchiveScope::Channel {
            channel_id: b.channel_id.clone(),
        },
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "scope 应为 flow（需 chatKey）或 channel" })),
            )
                .into_response();
        }
    };
    match st.core.archive_flow_sessions(scope) {
        Ok((archived, skipped)) => Json(json!({
            "ok": true,
            "archived": archived,
            "skipped": skipped,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------- 工具审计聚合（ops-visibility）

/// 工具审计查询（GET /api/audit）：跨个体聚合既有审计分片，服务端过滤
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AuditQuery {
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    /// 审计类别：缺省 = 工具审计；dispatch = 子代理派发审计（agent-budget-audit）
    #[serde(default)]
    kind: Option<String>,
}

pub(crate) async fn list_audit(
    State(st): State<AppState>,
    Query(q): Query<AuditQuery>,
) -> impl IntoResponse {
    // kind=dispatch（agent-budget-audit 3.4）：子代理派发审计（跨会话聚合，
    // 异常条目由前端按 ok/status 高亮）；缺省 = 既有工具审计
    if q.kind.as_deref() == Some("dispatch") {
        return match st
            .core
            .store
            .list_dispatch_audit_all(q.limit.unwrap_or(200).min(1000))
        {
            Ok(items) => Json(json!({ "items": items })).into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        };
    }
    match st.core.store.list_tool_audit_filtered(
        q.agent.as_deref(),
        q.tool.as_deref(),
        q.limit.unwrap_or(200).min(1000),
    ) {
        Ok(items) => Json(json!({ "items": items })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 停止会话运行中的轮次（POST /api/sessions/:id/stop）：运行中返回已执行工具数，空闲返回 409
pub(crate) async fn stop_session(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.stop_session(&id) {
        Ok(tools) => Json(json!({ "ok": true, "toolsExecuted": tools })).into_response(),
        Err(e) => {
            let idle = e.to_string().contains("没有运行中的任务");
            let code = if idle {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (code, Json(json!({ "error": e.to_string() }))).into_response()
        }
    }
}

pub(crate) async fn get_evidence(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.store.list_evidence(&id) {
        Ok(v) => Json(Value::Array(v)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------- 会话历史管控（组 9）

fn history_error(error: anyhow::Error, fallback: StatusCode) -> axum::response::Response {
    if error.is::<exm_core::store::TurnCommitUnconfirmed>() {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
            "code":"turn_commit_unconfirmed", "error":"轮次提交未确认，请先核验原会话，禁止重放",
            "actionMayHaveCompleted":true,"replayAllowed":false,"retryAutomatically":false
        }))).into_response();
    }
    let message = error.to_string();
    let code = if message.contains("处理中") {
        StatusCode::CONFLICT
    } else if message.contains("会话不存在") || message.contains("快照不存在") {
        StatusCode::NOT_FOUND
    } else {
        fallback
    };
    (code, Json(json!({"error": message}))).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UndoBody {
    /// 撤销目标轮次（保留至该轮，其后全部回退）
    turn: usize,
    /// 是否联动回滚该轮之后由写类工具产生的文件变更（经检查点；默认 true）
    #[serde(default)]
    restore_files: Option<bool>,
}

/// 消息撤销（POST /api/sessions/:id/undo）：处理中返回 409
pub(crate) async fn session_undo(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<UndoBody>,
) -> impl IntoResponse {
    match st
        .core
        .undo_session(&id, b.turn, b.restore_files.unwrap_or(true))
        .await
    {
        Ok(info) => Json(info).into_response(),
        Err(e) => history_error(e, StatusCode::BAD_REQUEST),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EditResendBody {
    /// 被编辑的用户消息所在轮次
    turn: usize,
    /// 编辑后的新内容
    text: String,
}

/// 编辑重发（POST /api/sessions/:id/edit）：= 撤销至该轮之前 + 新内容重执行（原内容归档可查）
pub(crate) async fn session_edit(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<EditResendBody>,
) -> impl IntoResponse {
    if b.text.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "text 不能为空" })),
        )
            .into_response();
    }
    match st.core.edit_resend(&id, b.turn, &b.text).await {
        Ok(info) => (StatusCode::ACCEPTED, Json(info)).into_response(),
        Err(e) => history_error(e, StatusCode::BAD_REQUEST),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForkBody {
    /// 分支截至的历史轮次（携带前 N 轮完整副本）
    turn: usize,
}

/// 分支派生（POST /api/sessions/:id/fork）：原会话不变，返回新会话
pub(crate) async fn session_fork(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<ForkBody>,
) -> impl IntoResponse {
    match st.core.fork_session(&id, b.turn) {
        Ok(s) => (
            StatusCode::CREATED,
            Json(serde_json::to_value(s).unwrap_or(Value::Null)),
        )
            .into_response(),
        Err(e) => history_error(e, StatusCode::BAD_REQUEST),
    }
}

/// 归档视图（GET /api/sessions/:id/archive）：被撤销/编辑回退内容的可查留痕
pub(crate) async fn session_archive(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.store.list_archived_messages(&id) {
        Ok(msgs) => Json(serde_json::to_value(msgs).unwrap_or(Value::Null)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 轮次快照清单（GET /api/sessions/:id/snapshots）：undo / fork 的可选轮次与游标。
/// 增量附加 `preview`（该轮用户输入摘要，≤80 字），不返回内部检查点证明。
pub(crate) async fn session_snapshots(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.store.turn_previews(&id) {
        Ok(snaps) => {
            let rows: Vec<Value> = snaps
                .into_iter()
                .map(|(s, preview)| {
                    let mut v = serde_json::to_value(&s).unwrap_or(Value::Null);
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("preview".into(), json!(preview));
                    }
                    v
                })
                .collect();
            Json(Value::Array(rows)).into_response()
        }
        Err(e) => history_error(e, StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// 会话 token 用量（真实用量优先，无记录时字符估算）与预算
pub(crate) async fn session_tokens(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let used = st.core.session_tokens_estimate(&id);
    let budget = st.core.config().max_session_tokens;
    let (prompt, completion, calls) = st.core.session_usage(&id);
    Json(json!({
        "estimate": used,
        "budget": budget,
        "unlimited": budget == 0,
        // 真实用量（provider 上报）：calls > 0 时 estimate 即为实际 token 总量
        "promptTokens": prompt,
        "completionTokens": completion,
        "calls": calls,
        "measured": calls > 0,
    }))
}

// ---------------------------------------------------------------- 会话基础

// ---------------------------------------------------------------- 会话

pub(crate) async fn create_session(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    // 用 Bytes 而非 Option<Json>：Option 会吞掉内层提取器的拒绝（含 413 超限），
    // 使全局请求体上限对这一端点失效（审计 5.3 实证）。Bytes 层超限直接 413。
    // 空 body / 无 title 字段 / title 非 string 均兜底「新会话」（原兼容语义）。
    let v: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "请求体不是合法 JSON" })),
                )
                    .into_response()
            }
        }
    };
    let explicit_title = v
        .get("title")
        .and_then(|t| t.as_str())
        .map(|s| s.to_string());
    // 显式传了 title 字段但 trim 后为空 → 400（「新会话」兜底只覆盖缺省场景；
    // 纯空白标题在会话列表里是不可辨识的垃圾行）
    if explicit_title
        .as_deref()
        .is_some_and(|t| t.trim().is_empty())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "标题不能为空（空白字符不算）" })),
        )
            .into_response();
    }
    let title = explicit_title.unwrap_or_else(|| "新会话".to_string());
    let workspace = match v.get("workspace") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match crate::project_scope::pinned(&st, raw) {
            Ok(root) => Some(root.to_string_lossy().into_owned()),
            Err(response) => return response,
        },
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "workspace 应为绝对目录路径" })),
            )
                .into_response()
        }
    };
    if let Some(header) = headers.get("x-exm-workspace") {
        let header = match header.to_str() {
            Ok(value) => crate::ws::percent_decode(value),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "项目目录请求头无效" })),
                )
                    .into_response()
            }
        };
        if workspace.as_deref() != Some(header.as_str()) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "新会话项目目录与连接项目不匹配" })),
            )
                .into_response();
        }
    }
    let target = match v.get("target") {
        None | Some(Value::Null) => None,
        Some(Value::String(target)) => Some(target.as_str()),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "target 必须是组 ID 或 single:<id>" })),
            )
                .into_response()
        }
    };
    let scope = target
        .map(str::to_string)
        .unwrap_or_else(|| st.core.registry().active_scope());
    let valid = match scope.strip_prefix("single:") {
        Some(id) => st.core.registry().single_exists(id),
        None => st.core.registry().group_exists(&scope),
    };
    if (target.is_some() || workspace.is_some()) && !valid {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "对话对象不存在" })),
        )
            .into_response();
    }
    match st
        .core
        .create_session_for_target_in(&title, &scope, workspace)
    {
        Ok(s) => Json(serde_json::to_value(s).unwrap_or(Value::Null)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[allow(clippy::result_large_err)]
pub(crate) async fn list_sessions(
    State(st): State<AppState>,
    Query(q): Query<SessionListQuery>,
) -> impl IntoResponse {
    if let Some(target) = q.target.as_deref() {
        let valid = match target.strip_prefix("single:") {
            Some(id) => st.core.registry().single_exists(id),
            None => st.core.registry().group_exists(target),
        };
        if !valid {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "对话对象不存在" })),
            )
                .into_response();
        }
    }
    // 组是交互对象：会话列表归属激活组（?all=1 管理视角看全部，附消息数）；
    // ?archived=true 显式查归档区（归档会话不进默认列表）
    let root = match q
        .workspace
        .as_deref()
        .map(|raw| crate::project_scope::pinned(&st, raw))
        .transpose()
    {
        Ok(root) => root,
        Err(response) => return response,
    };
    let result = if q.archived.unwrap_or(false) {
        st.core.list_archived_sessions()
    } else if let Some(root) = root.as_deref().and_then(std::path::Path::to_str) {
        st.core.list_sessions_admin_in_workspace(root)
    } else if q.all.unwrap_or(false) || q.target.is_some() || root.is_some() {
        st.core.list_sessions_admin()
    } else {
        st.core.list_sessions_in_scope()
    };
    match result {
        Ok(mut list) => {
            if let Some(target) = q.target.as_deref() {
                list.retain(|session| session.group_id == target);
            }
            if let Some(root) = root {
                list.retain(|s| s.workspace.as_deref() == root.to_str());
            } else {
                list.retain(|s| s.workspace.is_none());
            }
            let list: Vec<Value> = list
                .into_iter()
                .map(|s| {
                    let running = exm_core::round_trace::is_running(&s.id);
                    let mut value = serde_json::to_value(s).unwrap_or(Value::Null);
                    value["running"] = json!(running);
                    value
                })
                .collect();
            Json(json!(list)).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionListQuery {
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    all: Option<bool>,
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    workspace: Option<String>,
}

pub(crate) async fn delete_session(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.delete_session(&id) {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => history_error(e, StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub(crate) async fn get_session(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.store.get_session(&id) {
        Ok(Some(s)) => {
            let mut value = serde_json::to_value(s).unwrap_or(Value::Null);
            value["running"] = json!(exm_core::round_trace::is_running(&id));
            value["activity"] = json!({ "events": exm_core::round_trace::activity_snapshot(&id) });
            if let Ok(actions) = st.core.store.list_tool_actions(&id) {
                value["executionActions"] = json!(actions);
            }
            // Missing metadata is distinct from an empty list; a failed read must not
            // erase already-visible jobs in a reconnecting client.
            if let Ok(jobs) = st.core.orchestrator().tools.terminal_job_snapshots(&id) {
                value["terminalJobs"] = json!(jobs);
            }
            Json(value).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "会话不存在" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub(crate) async fn list_messages(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.store.list_messages(&id, 200) {
        Ok(msgs) => Json(serde_json::to_value(msgs).unwrap_or(Value::Null)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------- 会话导出

#[derive(Deserialize)]
pub(crate) struct ExportQuery {
    /// markdown | json（缺省 markdown）
    format: Option<String>,
}

fn redact_approval_for_export(
    mut approval: exm_core::types::ApprovalRequest,
) -> exm_core::types::ApprovalRequest {
    approval.command = exm_core::tools::redact_str(&approval.command);
    approval.result = approval.result.as_deref().map(exm_core::tools::redact_str);
    approval.meta_json = approval.meta_json.as_deref().map(|raw| {
        match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(value) => serde_json::to_string(&exm_core::tools::redact_observation(&value))
                .unwrap_or_else(|_| exm_core::tools::redact_str(raw)),
            Err(_) => exm_core::tools::redact_str(raw),
        }
    });
    approval
}

// ---------------------------------------------------------------- 训练轨迹导出

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TrajectoryQuery {
    /// json（缺省）| jsonl（每轮一行）
    format: Option<String>,
    include_thinking: Option<bool>,
    include_tool_args: Option<bool>,
    max_tool_chars: Option<usize>,
}

/// GET /api/sessions/:id/trajectory?format=json|jsonl&includeThinking=false&maxToolChars=2000
/// 训练/评测样本：按轮次切分、默认剥离思维链、工具结果可控截断（schema: exm.trajectory/v1）。
pub(crate) async fn export_trajectory(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<TrajectoryQuery>,
) -> impl IntoResponse {
    let Some(session) = st.core.store.get_session(&id).ok().flatten() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "会话不存在" })),
        )
            .into_response();
    };
    let messages = st.core.store.list_messages(&id, 0).unwrap_or_default();
    let opts = exm_core::trajectory::TrajectoryOptions {
        include_thinking: q.include_thinking.unwrap_or(false),
        include_tool_args: q.include_tool_args.unwrap_or(true),
        max_tool_chars: q.max_tool_chars.unwrap_or(2000).clamp(100, 20_000),
    };
    let trajectory = exm_core::trajectory::build_trajectory(&session, &messages, &opts);
    let jsonl = q.format.as_deref() == Some("jsonl");
    let body = if jsonl {
        exm_core::trajectory::trajectory_jsonl(&trajectory)
    } else {
        serde_json::to_string_pretty(&trajectory).unwrap_or_else(|_| "{}".into())
    };
    let safe_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(12)
        .collect();
    let safe_id = if safe_id.is_empty() {
        "session".to_string()
    } else {
        safe_id
    };
    let fname = format!(
        "exm-trajectory-{}.{}",
        safe_id,
        if jsonl { "jsonl" } else { "json" }
    );
    (
        StatusCode::OK,
        [
            (
                "content-type",
                if jsonl {
                    "application/x-ndjson; charset=utf-8"
                } else {
                    "application/json; charset=utf-8"
                },
            ),
            (
                "content-disposition",
                Box::leak(format!("attachment; filename=\"{fname}\"").into_boxed_str()) as &str,
            ),
        ],
        body,
    )
        .into_response()
}

// ---------------------------------------------------------------- 中断改向

#[derive(Deserialize)]
pub(crate) struct SteerBody {
    pub text: String,
}

// ---------------------------------------------------------------- 后续任务队列（capability-parity 3.3）

/// 队列事件统一出口（capability-parity 3.5）：广播 + 落事件库（刷新/WS 重连
/// 可回放，session-steering spec「从事件恢复队列」）+ 全量快照 payload
///（items/running/queued——前端只认快照形态，回放与实时同一渲染路径）。
fn emit_queue_snapshot(core: &exm_core::Core, session_id: &str, action: &str) {
    let snapshot = exm_core::task_queue::snapshot(session_id);
    core.emit_session_event(
        session_id,
        "task_queue.updated",
        json!({
            "action": action,
            "items": snapshot.items,
            "batch": snapshot.batch,
            "running": snapshot.running,
            "queued": snapshot.queued,
        }),
    );
}

/// POST /api/sessions/:id/queue —— 显式加入后续任务队列（区别于 steering：
/// 普通消息只引导当前任务，`/queue`/此端点才成为独立后续任务）。
/// 空闲会话语义：入队保留 pending（不直接启动轮次）——启动决策在
/// 轮次收束钩子（orchestrator）或用户显式 resume；回执不冒充完成。
pub(crate) async fn queue_add(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(b): Json<QueueAddBody>,
) -> impl IntoResponse {
    let task = b.task.trim().to_string();
    if task.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "task 不能为空" })),
        )
            .into_response();
    }
    if st.core.store.get_session(&id).ok().flatten().is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "会话不存在" })),
        )
            .into_response();
    }
    // 项目归属：工作区头存在时按其固定根记录（跨项目编辑/删除据此拒绝）
    let workspace = match queue_workspace(&st, &headers) {
        Ok(ws) => ws,
        Err(response) => return response,
    };
    let source = b.source.unwrap_or_else(|| "http".into());
    match exm_core::task_queue::enqueue_scoped(
        &id,
        &task,
        "queued",
        "",
        &source,
        workspace.as_deref(),
    ) {
        Ok(queue_id) => {
            let snapshot = exm_core::task_queue::list(&id);
            let seq = snapshot
                .iter()
                .find(|t| t.id == queue_id)
                .map(|t| t.seq)
                .unwrap_or_default();
            emit_queue_snapshot(&st.core, &id, "add");
            (
                StatusCode::ACCEPTED,
                Json(json!({
                    "ok": true,
                    "status": "queued",
                    "queueId": queue_id,
                    "seq": seq,
                    "pending": true,
                })),
            )
                .into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
    }
}

/// GET /api/sessions/:id/queue —— 队列状态查询（时间正序，含终态条目）
pub(crate) async fn queue_list(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if st.core.store.get_session(&id).ok().flatten().is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "会话不存在" })),
        )
            .into_response();
    }
    let snapshot = exm_core::task_queue::snapshot(&id);
    let tools = st.core.orchestrator().tools.clone();
    let budget = snapshot
        .batch
        .as_ref()
        .map(|batch| tools.tool_budget_snapshot_for_scope(&id, batch.tool_scope))
        .unwrap_or_else(|| tools.tool_budget_snapshot(&id));
    Json(json!({
        "sessionId": id,
        "items": snapshot.items,
        "batch": snapshot.batch,
        "running": snapshot.running,
        "queued": snapshot.queued,
        "budget": budget,
    }))
    .into_response()
}

/// POST /api/sessions/:id/queue/run —— 用户显式授权当前 queued 批次连续推进。
pub(crate) async fn queue_run(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    match st
        .core
        .start_task_queue_batch(
            &id,
            st.core.orchestrator().tools.session_tool_scope(&id),
            "rest:user",
        )
        .await
    {
        Ok(batch) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "ok": true,
                "status": "authorized",
                "batch": batch,
                "pending": true,
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": error.to_string() })),
        )
            .into_response(),
    }
}

/// POST /api/sessions/:id/queue/stop —— 用户显式停止当前批次。
pub(crate) async fn queue_stop(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    match st.core.stop_task_queue_batch(&id, "用户显式停止队列批次") {
        Ok((batch, tools)) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "status": batch.status,
                "batch": batch,
                "toolsExecuted": tools,
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": error.to_string() })),
        )
            .into_response(),
    }
}

/// PATCH /api/sessions/:id/queue/:qid —— 编辑排队文本（steering 生效前）。
/// 带 revision 乐观锁；历史文本留审计摘要不重复执行。
pub(crate) async fn queue_edit(
    State(st): State<AppState>,
    Path((id, qid)): Path<(String, String)>,
    Json(b): Json<QueueEditBody>,
) -> axum::response::Response {
    let task = b.task.trim().to_string();
    if task.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "task 不能为空" })),
        )
            .into_response();
    }
    // 会话作用域天然拒绝跨会话 qid（查不到 → 404，不泄漏正文）
    match exm_core::task_queue::edit(&id, &qid, &task, b.revision) {
        Ok(item) => {
            emit_queue_snapshot(&st.core, &id, "edit");
            Json(json!({ "ok": true, "item": item })).into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
    }
}

/// DELETE /api/sessions/:id/queue/:qid —— 移除排队条目（不执行其文本）
pub(crate) async fn queue_remove(
    State(st): State<AppState>,
    Path((id, qid)): Path<(String, String)>,
) -> axum::response::Response {
    match exm_core::task_queue::remove(&id, &qid) {
        Ok(()) => {
            emit_queue_snapshot(&st.core, &id, "remove");
            Json(json!({ "ok": true, "status": "removed", "queueId": qid })).into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
    }
}

/// POST /api/sessions/:id/queue/:qid/move —— 移动排队条目到指定序位（1 起，越界钳制）
pub(crate) async fn queue_move(
    State(st): State<AppState>,
    Path((id, qid)): Path<(String, String)>,
    Json(b): Json<QueueMoveBody>,
) -> axum::response::Response {
    match exm_core::task_queue::move_to(&id, &qid, b.position) {
        Ok(items) => {
            emit_queue_snapshot(&st.core, &id, "move");
            Json(json!({ "ok": true, "items": items })).into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
    }
}

/// DELETE /api/sessions/:id/queue —— 清空队列（会话删除/用户显式清空）
pub(crate) async fn queue_clear(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    exm_core::task_queue::clear(&id);
    emit_queue_snapshot(&st.core, &id, "clear");
    Json(json!({ "ok": true, "status": "cleared", "sessionId": id }))
}

#[allow(clippy::result_large_err)]
fn queue_workspace(
    st: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<Option<String>, axum::response::Response> {
    match headers.get("x-exm-workspace") {
        Some(header) => match header.to_str() {
            Ok(raw) => {
                let decoded = crate::ws::percent_decode(raw);
                match crate::project_scope::pinned(st, &decoded) {
                    Ok(root) => Ok(Some(root.to_string_lossy().into_owned())),
                    Err(response) => Err(response),
                }
            }
            Err(_) => Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "项目目录请求头无效" })),
            )
                .into_response()),
        },
        None => Ok(None),
    }
}

#[derive(Deserialize)]
pub(crate) struct QueueAddBody {
    pub task: String,
    /// 入口标记（http / webui / cli / chat……审计与回执区分）
    pub source: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct QueueEditBody {
    pub task: String,
    /// 乐观锁：与服务端当前 revision 不符则拒绝
    pub revision: Option<u64>,
}

#[derive(Deserialize)]
pub(crate) struct QueueMoveBody {
    /// 目标序位（1 起；越界钳到队首/队尾）
    pub position: usize,
}

/// POST /api/sessions/:id/steer —— 非中断 steering admission。
/// 语义：正在跑 → 立即暂存，当前工具动作继续到安全检查点；空闲 → 等价普通
/// chat。该入口不得调用 stop_session，也不得同步等待当前轮次完成。
pub(crate) async fn steer_session(
    State(st): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(b): Json<SteerBody>,
) -> impl IntoResponse {
    let text = b.text.trim().to_string();
    if text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "text 不能为空" })),
        )
            .into_response();
    }
    if st.core.store.get_session(&id).ok().flatten().is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "会话不存在" })),
        )
            .into_response();
    }
    let input_context = if st.core.config().experiments.instruction_memory {
        match crate::instruction_memory_api::context(&st, &headers, &id) {
            Ok(context) => Some(context),
            Err(response) => return response,
        }
    } else {
        None
    };
    let admission = match match &input_context {
        Some(context) => st.core.admit_user_steering(context, &text, Some("http")),
        None => st.core.admit_steering(&id, &text, Some("http")),
    } {
        Ok(admission) => admission,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": error.to_string() })),
            )
                .into_response();
        }
    };
    if matches!(admission, exm_core::SteeringAdmission::Running) {
        return (
            StatusCode::ACCEPTED,
            Json(json!({
                "accepted": true,
                "status": "steering_accepted",
                "running": true,
                "interrupted": false,
            })),
        )
            .into_response();
    }
    let core = st.core.clone();
    tokio::spawn(async move {
        let result = if let Some(context) = &input_context {
            core.chat_user_input(context, &text, exm_core::types::ToolScope::Computer, None)
                .await
        } else {
            core.chat(&id, &text).await
        };
        if let Err(e) = result {
            exm_core::types::broadcast_core_event(
                &core.events,
                exm_core::types::CoreEvent {
                    kind: "run.error".into(),
                    session_id: id.clone(),
                    payload: json!({ "message": e.to_string() }),
                },
            );
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "accepted": true,
            "status": "accepted",
            "mode": "chat",
            "running": false,
            "interrupted": false,
        })),
    )
        .into_response()
}

/// GET /api/sessions/:id/export?format=markdown|json
/// Markdown：消息 + 思考/工具摘要 + 审批记录（人读归档）；JSON：结构化全量（机读回放）。
pub(crate) async fn export_session(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<ExportQuery>,
) -> impl IntoResponse {
    let Some(session) = st.core.store.get_session(&id).ok().flatten() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "会话不存在" })),
        )
            .into_response();
    };
    let msgs = st
        .core
        .store
        .list_messages(&id, 100_000)
        .unwrap_or_default();
    let approvals = st
        .core
        .approval_list(None, 100_000)
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.session_id == id)
        .map(redact_approval_for_export)
        .collect::<Vec<_>>();

    let session_title = exm_core::tools::redact_str(&session.title);
    let session_json = exm_core::tools::redact_observation(
        &serde_json::to_value(&session).unwrap_or(serde_json::Value::Null),
    );

    let fname = format!(
        "exm-session-{}-{}.{}",
        session_title
            .replace('/', "-")
            .chars()
            .take(24)
            .collect::<String>(),
        id.chars().take(8).collect::<String>(),
        if q.format.as_deref() == Some("json") {
            "json"
        } else {
            "md"
        }
    );

    if q.format.as_deref() == Some("json") {
        let body = json!({
            "session": session_json,
            "messages": msgs,
            "approvals": approvals,
        });
        let body = serde_json::to_string_pretty(&body).unwrap_or_else(|_| "{}".into());
        (
            StatusCode::OK,
            [
                ("content-type", "application/json; charset=utf-8"),
                (
                    "content-disposition",
                    Box::leak(format!("attachment; filename=\"{fname}\"").into_boxed_str()) as &str,
                ),
            ],
            body,
        )
            .into_response()
    } else {
        let mut md = String::new();
        md.push_str(&format!("# 会话导出：{}\n\n", session_title));
        md.push_str(&format!(
            "- 会话 ID：`{}`\n- 创建：{}\n- 状态：{}\n- 消息数：{}\n\n---\n\n",
            session.id,
            session.created_at,
            session.status,
            msgs.len()
        ));
        for m in &msgs {
            let role = match m.role {
                exm_core::types::MessageRole::User => "用户",
                exm_core::types::MessageRole::Orchestrator => "指挥体",
                exm_core::types::MessageRole::Unit => "子个体",
                exm_core::types::MessageRole::System => "系统",
            };
            let agent = m.agent_id.as_deref().unwrap_or("");
            md.push_str(&format!(
                "## {}{} · {}\n\n",
                role,
                if agent.is_empty() {
                    String::new()
                } else {
                    format!("（{agent}）")
                },
                m.created_at
            ));
            if let Some(th) = &m.thinking {
                if !th.trim().is_empty() {
                    md.push_str(&format!(
                        "<details><summary>思考过程（{} 字符）</summary>\n\n```\n{}\n```\n\n</details>\n\n",
                        th.chars().count(),
                        th
                    ));
                }
            }
            if !m.tool_calls.is_empty() {
                md.push_str(&format!(
                    "**工具调用 × {}**：{}\n\n",
                    m.tool_calls.len(),
                    m.tool_calls
                        .iter()
                        .map(|c| format!("`{}`", c.tool))
                        .collect::<Vec<_>>()
                        .join(" ")
                ));
            }
            for s in &m.statements {
                let text = s.text.trim();
                if text.is_empty() {
                    continue;
                }
                md.push_str(&format!("{text}\n\n"));
            }
        }
        if !approvals.is_empty() {
            md.push_str("---\n\n## 审批记录\n\n");
            for a in &approvals {
                md.push_str(&format!(
                    "- **{}** `{}`（{}）— {}{}\n",
                    a.status,
                    a.command.chars().take(120).collect::<String>(),
                    a.created_at,
                    a.agent_id,
                    a.result
                        .as_deref()
                        .map(|r| format!(" → {}", r.chars().take(200).collect::<String>()))
                        .unwrap_or_default()
                ));
            }
        }
        (
            StatusCode::OK,
            [
                ("content-type", "text/markdown; charset=utf-8"),
                (
                    "content-disposition",
                    Box::leak(format!("attachment; filename=\"{fname}\"").into_boxed_str()) as &str,
                ),
            ],
            md,
        )
            .into_response()
    }
}

#[cfg(test)]
mod steering_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tower::ServiceExt;

    fn core() -> exm_core::Core {
        let dir = std::env::temp_dir().join(format!("exm-steer-http-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = exm_core::config::ExmConfig::load(&dir);
        cfg.use_mock = true;
        cfg.memory_enabled = false;
        exm_core::Core::with_config(cfg).expect("创建 Core 失败")
    }

    #[tokio::test]
    async fn steer_endpoint_admits_without_stop_or_waiting_for_current_round() {
        let core = Arc::new(core());
        let session = core.create_session("steering-http").unwrap();
        exm_core::round_trace::begin(&session.id);
        let app = crate::build_router(core.clone());
        let started = Instant::now();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/steer", session.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "text": "写入后再调整方向" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(started.elapsed() < Duration::from_secs(1));
        let payload: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(payload["status"], "steering_accepted");
        assert_eq!(payload["interrupted"], false);
        assert_eq!(payload["running"], true);
        assert!(!exm_core::round_trace::is_cancelled(&session.id));
        assert!(core
            .store
            .list_messages(&session.id, 0)
            .unwrap()
            .iter()
            .any(|message| message
                .statements
                .iter()
                .any(|statement| statement.text == "写入后再调整方向")));
        exm_core::round_trace::end(&session.id);
    }
}

#[cfg(test)]
mod snapshot_tests {
    use exm_core::types::{MessageRole, Statement, TurnSnapshot};

    #[test]
    fn 快照预览_轮次对应与截断() {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("turn-preview-{}", exm_core::types::new_id()));
        let store = exm_core::store::Store::open(&root).unwrap();
        let id = store.create_session("预览", "fixture").unwrap().id;
        assert!(store.turn_previews(&id).unwrap().is_empty());
        let long = "字".repeat(200);
        for (index, text) in ["第一轮输入", "帮我重构压缩模块", "", long.as_str()]
            .iter()
            .enumerate()
        {
            let turn = index + 1;
            if !text.is_empty() {
                store
                    .add_message(&id, MessageRole::User, None, vec![Statement::report(*text)])
                    .unwrap();
            }
            store
                .add_message(
                    &id,
                    MessageRole::User,
                    Some("steer:local"),
                    vec![Statement::report("更正")],
                )
                .unwrap();
            store
                .put_turn_snapshot(&TurnSnapshot {
                    id: format!("{id}:{turn}:{}", exm_core::types::new_id()),
                    session_id: id.clone(),
                    turn,
                    message_count: store.message_count(&id),
                    checkpoint_ids: vec![],
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    status: "done".into(),
                    created_at: exm_core::types::now_iso(),
                })
                .unwrap();
        }
        let previews = store.turn_previews(&id).unwrap();
        assert_eq!(previews.len(), 4);
        assert_eq!(previews[0].1, "第一轮输入");
        assert_eq!(previews[1].1, "帮我重构压缩模块");
        assert_eq!(previews[2].1, "");
        assert_eq!(previews[3].1, "字".repeat(80));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod export_redaction_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::sync::Arc;
    use tower::ServiceExt;

    const CANARY: &str = "opaque-synthetic-canary-2-10";

    fn core() -> exm_core::Core {
        let dir = std::path::Path::new("/tmp/opencode/agent-practical-workbench/redaction-tests")
            .join(format!("gateway-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = exm_core::config::ExmConfig::load(&dir);
        config.use_mock = true;
        config.memory_enabled = false;
        exm_core::Core::with_config(config).expect("创建隔离测试 Core")
    }

    #[tokio::test]
    async fn 会话导出对审批命令结果与结构化参数脱敏() {
        let core = Arc::new(core());
        let session = core.create_session("export-redaction").unwrap();
        core.store
            .add_approval(&exm_core::types::ApprovalRequest {
                id: "redaction-approval".into(),
                session_id: session.id.clone(),
                node_id: None,
                agent_id: "agent".into(),
                command: format!("run api_key={CANARY}"),
                status: "failed".into(),
                result: Some(format!("request failed token={CANARY}")),
                created_at: exm_core::types::now_iso(),
                decided_at: None,
                origin_user: None,
                origin_role: None,
                meta_json: Some(serde_json::json!({"api_key": CANARY}).to_string()),
            })
            .unwrap();

        let app = crate::build_router(core);
        for format in ["json", "markdown"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/api/sessions/{}/export?format={format}",
                            session.id
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let text = String::from_utf8(body.to_vec()).unwrap();
            assert!(!text.contains(CANARY), "{format} 导出泄漏审批 canary");
            assert!(text.contains("***"), "{format} 导出应包含脱敏占位符");
        }
    }
}
