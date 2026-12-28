//! HTTP endpoints for agent-group administration.

use super::*;

// ---------------------------------------------------------------- 智能体组

pub(crate) async fn list_groups(State(st): State<AppState>) -> impl IntoResponse {
    Json(json!({
        "active": st.core.active_group(),
        "groups": st.core.list_groups(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateGroupBody {
    name: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    description: Option<String>,
    /// 组模板 id(entities/templates/group/<id>):提供后附加模板 SOUL(组人格骨架)
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    group_type: exm_core::types::GroupType,
    #[serde(default)]
    members: Vec<exm_core::types::AgentDefinition>,
    #[serde(default)]
    member_ids: Vec<String>,
    #[serde(default)]
    prompts: serde_json::Map<String, Value>,
    primary: Option<String>,
}

/// 编成模板清单(GET /api/templates):unit = 子个体模板,group = 组模板
pub(crate) async fn list_templates(State(st): State<AppState>) -> impl IntoResponse {
    Json(json!({ "templates": st.core.registry().list_templates() }))
}

pub(crate) async fn create_group(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(mut b): Json<CreateGroupBody>,
) -> impl IntoResponse {
    if b.group_type == exm_core::types::GroupType::Peer {
        if let Err(response) = crate::peer_api::require_admin(&st, &headers) {
            return response;
        }
        if b.primary.is_some() || b.template.is_some() {
            return (StatusCode::BAD_REQUEST, Json(json!({"error":"平级组不能设置固定primary或套用层级组模板；请一次提供至少两成员"}))).into_response();
        }
        if !b.member_ids.is_empty() {
            if !b.members.is_empty() || !b.prompts.is_empty() || b.member_ids.len() > 64 {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"memberIds与完整members/prompts不可混用，最多64成员"})),
                )
                    .into_response();
            }
            for identifier in &b.member_ids {
                let Some(mut member) = st.core.registry().single(identifier) else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":"所选独立档案已不存在，未发布组"})),
                    )
                        .into_response();
                };
                let prompt = match st.core.registry().load_single_prompt(&member.prompt_file) {
                    Ok(prompt) => prompt,
                    Err(error) => {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error":error.to_string()})),
                        )
                            .into_response()
                    }
                };
                member.prompt_file = format!("copy-{}", member.identifier);
                b.prompts
                    .insert(member.prompt_file.clone(), Value::String(prompt));
                b.members.push(member);
            }
        }
        return match st.core.registry().create_peer_group(
            b.id,
            &b.name,
            b.description.as_deref().unwrap_or(""),
            b.members,
            &b.prompts,
        ) {
            Ok(meta) => (StatusCode::CREATED, Json(meta)).into_response(),
            Err(error) => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":error.to_string()})),
            )
                .into_response(),
        };
    }
    if !b.members.is_empty()
        || !b.member_ids.is_empty()
        || !b.prompts.is_empty()
        || b.primary.is_some()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"这些字段仅用于显式平级组创建；层级组成员沿用现有成员管理入口"})),
        )
            .into_response();
    }
    // 模板创建:附加模板 SOUL(组人格骨架)
    if let Some(tpl) = b
        .template
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        return match st.core.registry().create_group_from_template(
            tpl,
            b.id,
            &b.name,
            b.description.as_deref().unwrap_or(""),
        ) {
            Ok(meta) => Json(serde_json::to_value(meta).unwrap_or(Value::Null)).into_response(),
            Err(e) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        };
    }
    match st
        .core
        .create_group(b.id, &b.name, b.description.as_deref().unwrap_or(""))
    {
        Ok(meta) => Json(serde_json::to_value(meta).unwrap_or(Value::Null)).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub(crate) async fn active_group(State(st): State<AppState>) -> impl IntoResponse {
    Json(json!({ "active": st.core.active_group() }))
}

#[derive(Deserialize)]
pub(crate) struct SwitchGroupBody {
    id: String,
}

pub(crate) async fn switch_group(
    State(st): State<AppState>,
    Json(b): Json<SwitchGroupBody>,
) -> impl IntoResponse {
    match st.core.switch_group(&b.id) {
        Ok(_) => Json(json!({ "ok": true, "active": b.id })).into_response(),
        // 「组不存在」→ 404（REST 状态码矩阵；审计 REST P1-1）
        Err(e) if e.to_string().contains("组不存在") => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub(crate) async fn activate_group(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    switch_group(State(st), Json(SwitchGroupBody { id })).await
}

pub(crate) async fn delete_group(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.delete_group(&id) {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        // 幂等 200（D4 决议推广，审计 REST P1-2）：重复删除目标已不在 → 成功而非 404/400
        Err(e) if e.to_string().contains("组不存在") => {
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateGroupBody {
    name: String,
    /// 新组 id（缺省/同值 = 只改名；改 id 会迁移会话/记忆/任务/触发器引用）
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    group_type: Option<exm_core::types::GroupType>,
}

/// 组信息更新（group-card-menu）：PUT /api/groups/:id，改名 + 可选改 id。
pub(crate) async fn update_group(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<UpdateGroupBody>,
) -> impl IntoResponse {
    if b.group_type.is_some_and(|kind| {
        st.core
            .registry()
            .group_meta(&id)
            .is_none_or(|meta| meta.group_type != kind)
    }) {
        return (
            StatusCode::CONFLICT,
            Json(
                json!({"error":"组类型只能通过显式type转换入口修改；旧客户端省略字段不会重置类型"}),
            ),
        )
            .into_response();
    }
    match st.core.update_group_meta(&id, &b.name, b.id.as_deref()) {
        Ok(meta) => Json(serde_json::to_value(meta).unwrap_or(Value::Null)).into_response(),
        Err(e) if e.to_string().contains("组不存在") => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ConvertGroupBody {
    expected_type: exm_core::types::GroupType,
    group_type: exm_core::types::GroupType,
    primary: Option<String>,
}
pub(crate) async fn convert_group_type(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ConvertGroupBody>,
) -> impl IntoResponse {
    if let Err(response) = crate::peer_api::require_admin(&st, &headers) {
        return response;
    }
    match st
        .core
        .convert_group_type(&id, body.expected_type, body.group_type, body.primary)
    {
        Ok(meta) => Json(meta).into_response(),
        Err(error) => (
            StatusCode::CONFLICT,
            Json(json!({"error":error.to_string(),"retryAutomatically":false})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct GroupSelfOptimizeBody {
    enabled: bool,
}

/// 自我优化开关（group-self-optimize）：PUT /api/groups/:id/self-optimize。
/// 开启后主智能体可在运行中经 agent_manage 自行增删改本组子个体。
pub(crate) async fn set_group_self_optimize(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<GroupSelfOptimizeBody>,
) -> impl IntoResponse {
    match st.core.registry().set_group_self_optimize(&id, b.enabled) {
        Ok(meta) => Json(json!({
            "ok": true,
            "selfOptimize": meta.self_optimize_enabled(),
        }))
        .into_response(),
        Err(e) if e.to_string().contains("组不存在") => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}
