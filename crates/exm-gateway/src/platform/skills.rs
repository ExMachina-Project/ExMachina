//! gateway/platform/skills —— 自 platform.rs 按资源域拆出（纯搬移，零行为变更）

// ---------------------------------------------------------------- 技能包

use super::*;

pub(super) fn skill_error_response(
    error: anyhow::Error,
    fallback: StatusCode,
) -> axum::response::Response {
    if error
        .downcast_ref::<exm_core::registry::SkillCommitUnconfirmed>()
        .is_some()
    {
        return (
            StatusCode::CONFLICT,
            Json(
                json!({"error":exm_core::tools::redact_str(&error.to_string()),
            "code":"skill_commit_unconfirmed", "category":"conflict", "commitUnconfirmed":true,
            "replayAllowed":false, "retryAutomatically":false}),
            ),
        )
            .into_response();
    }
    let conflict = error
        .downcast_ref::<exm_core::registry::SkillVersionConflict>()
        .is_some();
    (if conflict { StatusCode::CONFLICT } else { fallback }, Json(json!({
        "error":exm_core::tools::redact_str(&error.to_string()),
        "category":if conflict { "conflict" } else if fallback.is_client_error() { "invalid_args" } else { "internal" },
        "retryAutomatically":false,
    }))).into_response()
}

pub async fn list_skills(State(st): State<AppState>) -> impl IntoResponse {
    match st.core.skills() {
        Ok(s) => Json(serde_json::to_value(s).unwrap_or(Value::Null)).into_response(),
        Err(e) => skill_error_response(e, StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillBody {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    pub instructions: String,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub required_tools: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
}

pub async fn create_skill(
    State(st): State<AppState>,
    Json(b): Json<SkillBody>,
) -> impl IntoResponse {
    let skill = exm_core::types::SkillDef {
        id: b.id.trim().to_string(),
        name: b.name.trim().to_string(),
        description: b.description,
        triggers: b
            .triggers
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        instructions: b.instructions.trim().to_string(),
        agents: b
            .agents
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        created_at: exm_core::types::now_iso(),
        source: "manual".into(),
        required_tools: b
            .required_tools
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        dependencies: b
            .dependencies
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        ..Default::default()
    };
    match st.core.add_skill(skill) {
        // 返回**落盘结果**（含 version/updatedAt）——不是入参回显，否则客户端拿到的
        // version 永远是 0，与 CLI/回滚读到的版本事实源不一致。
        Ok(written) => Json(serde_json::to_value(written).unwrap_or(Value::Null)).into_response(),
        Err(e) => skill_error_response(e, StatusCode::BAD_REQUEST),
    }
}

/// PUT只编辑原版本内容，不从请求重建source/visibility/创建身份，版本冲突不自动重试。
pub async fn update_skill(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(update): Json<exm_core::types::SkillContentUpdate>,
) -> impl IntoResponse {
    match st.core.skill_update_content(&id, &update) {
        Ok(written) => Json(json!(written)).into_response(),
        Err(error) => skill_error_response(error, StatusCode::BAD_REQUEST),
    }
}

pub async fn delete_skill(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match st.core.remove_skill(&id) {
        // 幂等语义（对齐 sessions DELETE）：不存在也 200——重复删除/并发删除安全，
        // 客户端无需区分「刚删过」与「从未存在」
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => skill_error_response(e, StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillImportBody {
    /// SKILL.md 原文（与 url 二选一）
    #[serde(default)]
    pub content: Option<String>,
    /// 远端 SKILL.md 地址（http/https；与 content 二选一）
    #[serde(default)]
    pub url: Option<String>,
}

/// POST /api/skills/import —— 从 SKILL.md 原文或远端 URL 导入技能（同 id 覆盖）。
pub async fn import_skill(
    State(st): State<AppState>,
    Json(b): Json<SkillImportBody>,
) -> impl IntoResponse {
    const MAX_BYTES: usize = 512 * 1024;
    if b.content.is_some() == b.url.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "content 与 url 必须且只能提供一个" })),
        )
            .into_response();
    }
    let raw = if let Some(c) = b.content.as_deref().filter(|c| !c.trim().is_empty()) {
        c.to_string()
    } else if let Some(url) = b.url.as_deref().filter(|u| !u.trim().is_empty()) {
        let url = url.trim();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "url 必须以 http(s):// 开头" })),
            )
                .into_response();
        }
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("HTTP 客户端构建失败: {e}") })),
                )
                    .into_response()
            }
        };
        let mut resp = match client.get(url).send().await {
            Ok(r) => r,
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("抓取失败: {e}") })),
                )
                    .into_response()
            }
        };
        if !resp.status().is_success() {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("远端返回 HTTP {}", resp.status().as_u16()) })),
            )
                .into_response();
        }
        if resp
            .content_length()
            .is_some_and(|size| size > MAX_BYTES as u64)
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "SKILL.md 超过512 KiB上限" })),
            )
                .into_response();
        }
        let mut bytes = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if bytes.len().saturating_add(chunk.len()) > MAX_BYTES {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "SKILL.md 超过512 KiB上限" })),
                        )
                            .into_response();
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": "SKILL.md响应未完整读取；未导入" })),
                    )
                        .into_response()
                }
            }
        }
        match String::from_utf8(bytes) {
            Ok(raw) => raw,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "SKILL.md必须为完整UTF-8文本" })),
                )
                    .into_response()
            }
        }
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "content 与 url 至少提供一个" })),
        )
            .into_response();
    };
    if raw.len() > MAX_BYTES {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "SKILL.md 超过512 KiB上限" })),
        )
            .into_response();
    }
    match st.core.import_skill_md(&raw) {
        Ok(skill) => Json(serde_json::to_value(skill).unwrap_or(Value::Null)).into_response(),
        Err(e) => skill_error_response(e, StatusCode::BAD_REQUEST),
    }
}

/// GET /api/skills/:id/export —— 导出 SKILL.md 原文（可分享/迁移）。
pub async fn export_skill(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match st.core.export_skill_md(&id) {
        Ok(Some(md)) => {
            // 文件名只保留安全字符（legacy json 技能 id 可能含引号/分隔符）
            let safe_id: String = id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            let safe_id = if safe_id.is_empty() {
                "skill".to_string()
            } else {
                safe_id
            };
            (
                StatusCode::OK,
                [
                    ("content-type", "text/markdown; charset=utf-8".to_string()),
                    (
                        "content-disposition",
                        format!("attachment; filename=\"SKILL-{safe_id}.md\""),
                    ),
                ],
                md,
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("技能不存在: {id}") })),
        )
            .into_response(),
        Err(e) => skill_error_response(e, StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[cfg(test)]
mod commit_error_tests {
    use super::*;

    #[tokio::test]
    async fn 技能未知提交保留类型跨上下文映射为冲突_不返回普通参数拒绝() {
        // 这里只验证错误契约映射；真实发布/删除晚期故障由 Core 的隔离屏障覆盖。
        for fallback in [StatusCode::BAD_REQUEST, StatusCode::INTERNAL_SERVER_ERROR] {
            let error = anyhow::Error::new(exm_core::registry::SkillCommitUnconfirmed)
                .context("治理入口上下文");
            let response = skill_error_response(error, fallback);
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            let json: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["code"], "skill_commit_unconfirmed");
            assert_eq!(json["category"], "conflict");
            assert_eq!(json["commitUnconfirmed"], true);
            assert_eq!(json["replayAllowed"], false);
            assert_eq!(json["retryAutomatically"], false);
            assert!(json.get("version").is_none() && json.get("instructions").is_none());
        }
        let response =
            skill_error_response(anyhow::anyhow!("格式校验拒绝"), StatusCode::BAD_REQUEST);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["category"], "invalid_args");
        assert!(json.get("commitUnconfirmed").is_none());
    }
}
