//! Agent and interaction-target endpoints:
//! 目标 = 智能体组（集体协作）| 智能体（独立工作，不属于任何组）。
//! 用户可切换到某个组或某个智能体，但组的成员不提供智能体切换（组内个体按协作设计）。

use crate::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use exm_core::types::AgentDefinition;
use serde::Deserialize;
use serde_json::{json, Value};

/// 当前交互目标
pub async fn get_target(State(st): State<AppState>) -> impl IntoResponse {
    let reg = st.core.registry();
    match reg.active_single() {
        Some(id) => {
            let def = reg.single(&id);
            Json(json!({
                "mode": "single",
                "id": id,
                "name": def.as_ref().map(|d| d.name.clone()),
                "primary": id,
            }))
            .into_response()
        }
        None => {
            let meta = st.core.active_group_meta();
            Json(json!({
                "mode": "group",
                "id": st.core.active_group(),
                "name": meta.as_ref().map(|m| m.name.clone()),
                "groupType": meta.as_ref().map(|m| m.group_type),
                "primary": meta.and_then(|m| m.primary),
            }))
            .into_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetBody {
    pub mode: String,
    #[serde(default)]
    pub id: Option<String>,
}

/// 切换交互目标：mode=group 回到激活组；mode=single 切到指定智能体
pub async fn set_target(
    State(st): State<AppState>,
    Json(b): Json<TargetBody>,
) -> impl IntoResponse {
    let result = match b.mode.as_str() {
        // 回组模式：id 可选（WebUI 切组时携带）。先清单智能体上下文，
        // 再切指定组——缺省时维持当前激活组
        "group" => st.core.registry().set_active_single(None).and_then(|_| {
            match b.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(g) => st
                    .core
                    .registry()
                    .set_active_group(g)
                    .map(|_| json!({ "mode": "group" })),
                None => Ok(json!({ "mode": "group" })),
            }
        }),
        "single" => {
            let id = b.id.clone().unwrap_or_default();
            st.core
                .registry()
                .set_active_single(Some(&id))
                .map(|_| json!({ "mode": "single", "id": id }))
        }
        _ => Err(anyhow::anyhow!("mode 须为 group 或 single")),
    };
    match result {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ok".into(), json!(true));
            }
            Json(v).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn list_singles(State(st): State<AppState>) -> impl IntoResponse {
    let singles = st.core.registry().list_singles();
    let active = st.core.registry().active_single();
    Json(json!({
        "active": active,
        "singles": singles.iter().map(|d| {
            json!({
                "identifier": d.identifier, "name": d.name, "description": d.description,
                "domain": d.domain, "tier": d.tier, "modelHint": d.model_hint,
                "capabilities": d.capabilities,
                "modelRouting": d.model_routing, "tools": d.tools,
                "link": d.link, "linkMode": d.link_mode,
            })
        }).collect::<Vec<_>>(),
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SingleBody {
    pub name: String,
    pub identifier: String,
    pub description: String,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    /// 默认模型（"档案ID" 或 "档案ID/模型名"；缺省 = 跟随全局生效档案）
    #[serde(default)]
    pub model: Option<String>,
    /// 连结体代理绑定（智能连结网络）：提供即绑定（校验存在）
    #[serde(default)]
    pub link: Option<String>,
    pub link_mode: Option<exm_core::types::LinkMode>,
}

pub async fn create_single(
    State(st): State<AppState>,
    Json(b): Json<SingleBody>,
) -> impl IntoResponse {
    let (link, link_mode) =
        match crate::nexus_api::create_binding(&st, b.link.as_deref(), b.link_mode, None) {
            Ok(binding) => binding,
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": error.to_string() })),
                )
                    .into_response()
            }
        };
    let mut tools = vec![
        exm_core::types::ToolName::Read,
        exm_core::types::ToolName::Filesystem,
        exm_core::types::ToolName::Terminal,
    ];
    if link_mode == exm_core::types::LinkMode::Subagent {
        tools.push(exm_core::types::ToolName::Spawn);
    }
    let def = AgentDefinition {
        name: b.name,
        identifier: b.identifier,
        domain: b.domain.unwrap_or_else(|| "通用".into()),
        tier: exm_core::types::Tier::Orchestrator,
        description: b.description,
        capabilities: vec![],
        tools,
        when_to_call: String::new(),
        dependencies: vec![],
        composable_with: vec![],
        input_schema: Default::default(),
        output_schema: Default::default(),
        prompt_file: String::new(),
        model_hint: b.model.filter(|s| !s.trim().is_empty()),
        model_routing: None,
        link,
        link_mode,
        max_steps: None,
    };
    match st.core.registry().upsert_single(def, b.prompt) {
        Ok(saved) => Json(serde_json::to_value(saved).unwrap_or(Value::Null)).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn delete_single(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.registry().remove_single(&id) {
        // 幂等 200（D4 决议推广，审计 REST P1-2）：重复删除目标已不在 → 成功
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 更新智能体可编辑字段（name/domain/description/capabilities/tools/model_hint）。
/// URL 已确定独立智能体，注册表在写锁内再次核实该目标。identifier 不可改。
pub async fn update_single(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<crate::agents_admin::AgentUpdateBody>,
) -> impl IntoResponse {
    if !st.core.registry().single_exists(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "智能体不存在" })),
        )
            .into_response();
    }
    let target = format!("single:{id}");
    if b.target
        .as_deref()
        .is_some_and(|requested| requested != target)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "操作对象与独立智能体不匹配" })),
        )
            .into_response();
    }
    match crate::nexus_api::update_binding(&st, Some(&target), &id, &b.into_patch(), |_, _| Ok(()))
    {
        Ok((_, saved)) => Json(serde_json::to_value(saved).unwrap_or(Value::Null)).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SinglePersonaBody {
    pub persona: String,
}

/// 智能体人设读取（与组内个体同语义；无自定义文件回落默认人设）
pub async fn get_single_persona(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.registry().single_persona(&id) {
        Ok(persona) => {
            let custom = st
                .core
                .registry()
                .single_persona_is_custom(&id)
                .unwrap_or(false);
            Json(json!({
                "identifier": id,
                "persona": persona,
                "custom": custom,
                "default": exm_core::registry::LocalRegistry::DEFAULT_PERSONA,
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 保存智能体人设（agents/singles/personas/<id>.md）
pub async fn put_single_persona(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<SinglePersonaBody>,
) -> impl IntoResponse {
    match st.core.registry().single_set_persona(&id, &b.persona) {
        Ok(_) => Json(json!({ "ok": true, "custom": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 重置智能体人设为默认
pub async fn delete_single_persona(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.core.registry().single_reset_persona(&id) {
        Ok(_) => Json(json!({ "ok": true, "custom": false })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/target", get(get_target).put(set_target))
        .route("/api/singles", get(list_singles).post(create_single))
        .route(
            "/api/singles/:id",
            axum::routing::put(update_single).delete(delete_single),
        )
        .route(
            "/api/singles/:id/persona",
            get(get_single_persona)
                .put(put_single_persona)
                .delete(delete_single_persona),
        )
        .route(
            "/api/singles/:id/prompt",
            get(get_single_prompt).put(put_single_prompt),
        )
}

// ---------------------------------------------------------------- 系统提示词（PROMPT.md）读写

/// 智能体系统提示词读取（GET /api/singles/:id/prompt）
pub async fn get_single_prompt(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let Some(def) = st.core.registry().single(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "智能体不存在" })),
        )
            .into_response();
    };
    match st.core.registry().load_single_prompt(&def.prompt_file) {
        Ok(prompt) => {
            Json(json!({ "identifier": id, "promptFile": def.prompt_file, "prompt": prompt }))
                .into_response()
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "提示词文件不存在", "promptFile": def.prompt_file })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct PromptBody {
    pub prompt: String,
}

/// 智能体系统提示词保存（PUT /api/singles/:id/prompt）：热生效，下一轮对话即装载。
/// 保存即迁移：存量 AGENTS.md 落盘为 PROMPT.md 并回写 def.promptFile（正式名）
pub async fn put_single_prompt(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<PromptBody>,
) -> impl IntoResponse {
    let Some(def) = st.core.registry().single(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "智能体不存在" })),
        )
            .into_response();
    };
    if b.prompt.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "提示词不能为空" })),
        )
            .into_response();
    }
    match st
        .core
        .registry()
        .write_single_prompt(&def.prompt_file, &b.prompt)
    {
        Ok(final_name) => {
            // 旧名 → 新名：def 回写（读/导出/语言变体解析都走 promptFile）
            if final_name != def.prompt_file {
                let mut updated = def.clone();
                updated.prompt_file = final_name.clone();
                let _ = st.core.registry().upsert_single(updated, None);
            }
            Json(json!({ "ok": true, "identifier": id, "promptFile": final_name })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}
