//! gateway/memory_admin —— 自 lib.rs 按资源域拆出（纯搬移，零行为变更）

use super::*;

/// Request-local memory view. Group and individual visibility follow the runtime's
/// existing private/shared rules; an explicit target never changes the registry.
pub(crate) struct MemoryScope {
    pub(super) explicit: bool,
    group: String,
    agent: Option<String>,
    path: std::path::PathBuf,
}

#[async_trait::async_trait]
impl axum::extract::FromRequestParts<AppState> for MemoryScope {
    type Rejection = (StatusCode, Json<Value>);
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Query(query) =
            Query::<crate::operation_scope::TargetQuery>::from_request_parts(parts, state)
                .await
                .map_err(|error| {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": error.to_string() })),
                    )
                })?;
        let core = &state.core;
        let reg = core.registry();
        let Some(target) = query.target else {
            return Ok(Self {
                explicit: false,
                group: reg.active_group(),
                agent: None,
                path: core.config().memory_md_path.clone(),
            });
        };
        crate::operation_scope::validate(core, &target)?;
        let (group, agent, path) = if let Some(id) = target.strip_prefix("single:") {
            (
                format!("single:{id}"),
                Some(id.to_string()),
                reg.singles_dir_pub().join(id).join("MEMORY.md"),
            )
        } else {
            let dir = reg.group_dir(&target).ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "操作对象不存在" })),
                )
            })?;
            (target, None, dir.join("MEMORY.md"))
        };
        Ok(Self {
            explicit: true,
            group,
            agent,
            path,
        })
    }
}

impl MemoryScope {
    fn visible(&self, entry: &exm_core::memory::MemoryEntry) -> bool {
        !self.explicit
            || (entry.group_id.as_deref().is_none_or(|id| id == self.group)
                && self
                    .agent
                    .as_deref()
                    .is_none_or(|agent| entry.agent_id.as_deref().is_none_or(|id| id == agent)))
    }

    fn check(&self, core: &exm_core::Core, id: &str) -> Result<(), (StatusCode, Json<Value>)> {
        if !self.explicit {
            return Ok(());
        }
        let entry = core.memory_get_entry(id).ok().flatten().or_else(|| {
            core.memory_list_forgotten()
                .ok()?
                .into_iter()
                .find(|entry| entry.id == id)
        });
        if entry.is_some_and(|entry| self.visible(&entry)) {
            Ok(())
        } else {
            Err((
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "当前对象下不存在该记忆" })),
            ))
        }
    }

    fn render(&self, core: &exm_core::Core) -> anyhow::Result<usize> {
        if !self.explicit {
            return core.render_memory_md();
        }
        if let Some(agent) = &self.agent {
            core.memory
                .render_agent_memory_md(agent, Some(&self.group), &self.path)
        } else {
            core.memory.render_group_memory_md(&self.group, &self.path)
        }
    }

    fn rendered<T>(&self, core: &exm_core::Core, result: anyhow::Result<T>) -> anyhow::Result<T> {
        let value = result?;
        self.render(core)?;
        Ok(value)
    }
}

impl exm_core::memory::graph::GraphManagementAuthority for MemoryScope {
    fn can_read_domain(
        &self,
        domain: &exm_core::memory::graph::GraphDomain,
    ) -> anyhow::Result<bool> {
        // 管理投影仍冻结本次对象；它不转换成Agent视角，也不证明执行或模型外发权限。
        Ok(domain.group_id.as_deref().is_none_or(|id| id == self.group)
            && self
                .agent
                .as_deref()
                .is_none_or(|agent| domain.agent_id.as_deref().is_none_or(|id| id == agent)))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MemoryGraphQuery {
    #[serde(rename = "target")]
    _target: Option<String>,
    q: Option<String>,
    seed: Option<String>,
    seed_kind: Option<String>,
    include_inactive: Option<bool>,
    max_hops: Option<usize>,
    max_nodes: Option<usize>,
    max_edges: Option<usize>,
    max_text_bytes: Option<usize>,
}

/// 只读管理邻域；不接收project/session/actor范围，不迁移、抽取、探测或调用模型。
pub(crate) async fn memory_graph(
    State(st): State<AppState>,
    scope: MemoryScope,
    headers: axum::http::HeaderMap,
    migration_copy: Option<axum::Extension<Arc<exm_core::memory::graph::GraphMigrationCopy>>>,
    Query(q): Query<MemoryGraphQuery>,
) -> axum::response::Response {
    use exm_core::memory::graph::{GraphAvailability, GraphNodeRef, GraphQuery, GraphQueryLimits};
    if let Err(response) = crate::memory_graph_api::require_admin(&st, &headers) {
        return response;
    }
    if !scope.explicit {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"图管理读取须明确target","code":"invalid_scope"})),
        )
            .into_response();
    }
    let cfg = st.core.config();
    let defaults = GraphQueryLimits::default();
    let limits = GraphQueryLimits {
        max_hops: q.max_hops.unwrap_or(defaults.max_hops),
        max_nodes: q.max_nodes.unwrap_or(defaults.max_nodes),
        max_edges: q.max_edges.unwrap_or(defaults.max_edges),
        max_text_bytes: q.max_text_bytes.unwrap_or(defaults.max_text_bytes),
    };
    if limits.validate().is_err()
        || q.q
            .as_ref()
            .is_some_and(|value| value.chars().count() > 256)
        || q.seed
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.len() > 128)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"记忆图查询超过范围或硬上限"})),
        )
            .into_response();
    }
    let seeds = match (q.seed, q.seed_kind.as_deref()) {
        (None, None) => vec![],
        (Some(id), Some("source")) => vec![GraphNodeRef::Source(id)],
        (Some(id), Some("entity")) => vec![GraphNodeRef::Entity(id)],
        (Some(id), Some("assertion")) => vec![GraphNodeRef::Assertion(id)],
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"邻域种子须包含合法seed和seedKind"})),
            )
                .into_response()
        }
    };
    let response = |state: &str, graph: Value| {
        let editable = cfg.memory_enabled && state == "ready" && scope.explicit;
        Json(json!({"state":state,"managementOnly":true,"readOnly":!editable,
            "managementCapabilities":{"edit":editable,"migration":cfg.memory_enabled && migration_copy.is_some(),
                "scopeRepair":cfg.memory_enabled && cfg!(unix) && scope.explicit && state == "ready"},"graph":graph})).into_response()
    };
    if !cfg.memory_enabled {
        return response("file_mode", Value::Null);
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    let Some(at_ms) = now_ms else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"宿主时间不可用"})),
        )
            .into_response();
    };
    let search = q.q.filter(|value| !value.trim().is_empty());
    match st.core.memory_graph_query(&scope, q._target.as_deref().unwrap_or_default(), &GraphQuery { seeds, seed_scores: Default::default(), search,
        include_inactive: q.include_inactive.unwrap_or(false), at_ms, limits }) {
        Ok(value) => match value.availability {
            GraphAvailability::SourceOnly => response("source_only", Value::Null),
            GraphAvailability::Unsupported { .. } => response("unsupported", Value::Null),
            GraphAvailability::Ready { .. } => response("ready", serde_json::to_value(value.graph).unwrap_or(Value::Null)),
        },
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"记忆图当前不可读；请保留来源清单并重新读取","code":"graph_unavailable"}))).into_response(),
    }
}

pub(crate) async fn list_memory(
    State(st): State<AppState>,
    scope: MemoryScope,
    Query(q): Query<MemoryQuery>,
) -> impl IntoResponse {
    let kind = q
        .kind
        .as_deref()
        .and_then(exm_core::memory::MemoryKind::parse);
    match st.core.memory.list_filtered(
        kind,
        scope.agent.as_deref().or(q.agent.as_deref()),
        q.limit.unwrap_or(30),
        Some(&scope.group),
    ) {
        Ok(items) => Json(serde_json::to_value(items).unwrap_or(Value::Null)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct MemoryQuery {
    #[serde(default)]
    kind: Option<String>,
    /// 个体归属过滤：传入 identifier = 该个体私有 + 群体共享
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

/// 记忆全量导出（memory-lifecycle 6.3）：JSONL 流式返回全量条目，
/// 字段与 REST list 单条一致；?agent= 过滤同 list 口径。
/// 不含派生索引数据（倒排/哈希索引）——仅条目本体。
/// Content-Disposition 带日期文件名（memory-export-<日期>.jsonl）。
pub(crate) async fn export_memory(
    State(st): State<AppState>,
    scope: MemoryScope,
    Query(q): Query<MemoryQuery>,
) -> impl IntoResponse {
    match st.core.memory.list_filtered(
        None,
        scope.agent.as_deref().or(q.agent.as_deref()),
        usize::MAX,
        Some(&scope.group),
    ) {
        Ok(items) => {
            let body = items
                .iter()
                .map(|e| serde_json::to_string(e).unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n");
            let date = chrono::Local::now().format("%Y%m%d");
            let mut resp = axum::response::Response::new(body);
            let h = resp.headers_mut();
            h.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/x-ndjson; charset=utf-8"),
            );
            if let Ok(v) = axum::http::HeaderValue::from_str(&format!(
                "attachment; filename=\"memory-export-{date}.jsonl\""
            )) {
                h.insert(axum::http::header::CONTENT_DISPOSITION, v);
            }
            resp.into_response()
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
pub(crate) struct MemoryBody {
    #[serde(default)]
    kind: Option<String>,
    title: String,
    body: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    pin: bool,
    #[serde(default)]
    importance: Option<f64>,
    #[serde(default)]
    session_id: Option<String>,
    /// 个体归属：传入则为该智能体的私有记忆；缺省为群体共享
    #[serde(default)]
    agent_id: Option<String>,
    /// 跨组全局记忆（缺省归属激活组）
    #[serde(default)]
    global: bool,
}

pub(crate) async fn add_memory(
    State(st): State<AppState>,
    scope: MemoryScope,
    Json(b): Json<MemoryBody>,
) -> impl IntoResponse {
    let kind = b
        .kind
        .as_deref()
        .and_then(exm_core::memory::MemoryKind::parse)
        .unwrap_or(exm_core::memory::MemoryKind::Fact);
    let mut draft = exm_core::memory::MemoryDraft::new(kind, b.title, b.body)
        .importance(b.importance.unwrap_or(0.6))
        .tags(&[]);
    draft.tags = b.tags.clone();
    if let Some(sid) = &b.session_id {
        draft.session_id = Some(sid.clone());
    }
    if let Some(aid) = &b.agent_id {
        draft.agent_id = Some(aid.clone());
    }
    if scope.explicit {
        if b.global {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "当前对象视图不能创建跨组全局记忆" })),
            )
                .into_response();
        }
        draft.group_id = Some(scope.group.clone());
        if scope.agent.is_some() {
            draft.agent_id = scope.agent.clone();
        }
    }
    let result = if scope.explicit {
        scope.rendered(
            &st.core,
            st.core
                .memory
                .remember(&draft)
                .inspect(|entry| st.core.memory_graph_source_accepted(entry)),
        )
    } else if b.global {
        st.core.memory_remember_global(draft)
    } else {
        st.core.memory_remember(draft)
    };
    match result {
        Ok(entry) => {
            if b.pin {
                if scope.explicit {
                    let _ = scope.rendered(&st.core, st.core.memory.pin(&entry.id, true));
                } else {
                    let _ = st.core.memory_pin(&entry.id, true);
                }
            }
            Json(serde_json::to_value(entry).unwrap_or(Value::Null)).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct SearchBody {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
    /// 个体检索：传入 identifier = 该个体私有 + 群体共享
    #[serde(default)]
    agent: Option<String>,
}

pub(crate) async fn search_memory(
    State(st): State<AppState>,
    scope: MemoryScope,
    Json(b): Json<SearchBody>,
) -> impl IntoResponse {
    // 调试检索（8.4）：语义检索启用时与对话内召回同口径（词项+语义混合），
    // 并透出命中词项明细与语义分数数值，供记忆页调试开关呈现
    let result = st
        .core
        .memory_recall_debug_in(
            &b.query,
            b.limit,
            scope.agent.as_deref().or(b.agent.as_deref()),
            &scope.group,
        )
        .await;
    match result {
        Ok(hits) => Json(json!({
            "query": b.query,
            "hits": hits.iter().map(|h| {
                let mut m = json!({
                    "entry": serde_json::to_value(&h.entry).unwrap_or(Value::Null),
                    "score": h.score,
                    "reasons": h.reasons,
                });
                // 调试视图（8.4）：命中词项明细与语义分数数值（有才透出）
                if let Some(t) = &h.matched_terms {
                    m["matchedTerms"] = json!(t);
                }
                if let Some(s) = h.semantic_score {
                    m["semanticScore"] = json!(s);
                }
                m
            }).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub(crate) async fn memory_stats(
    State(st): State<AppState>,
    scope: MemoryScope,
) -> impl IntoResponse {
    let result = if scope.explicit {
        st.core
            .memory
            .stats_filtered(Some(&scope.group), scope.agent.as_deref())
    } else {
        st.core.memory_stats()
    };
    match result {
        Ok(s) => {
            // Legacy reliability records contain only an identifier, not an owning
            // group. Filtering identifiers would mislabel cross-group totals as scoped.
            let stats = if scope.explicit {
                Vec::new()
            } else {
                st.core.memory.agent_stats(20).unwrap_or_default()
            };
            Json(json!({ "memory": s, "agentStats": stats,
                "agentStatsScope": if scope.explicit { "unavailable" } else { "identifier" },
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub(crate) async fn memory_reindex(
    State(st): State<AppState>,
    _scope: MemoryScope,
) -> impl IntoResponse {
    match st.core.memory_reindex() {
        Ok(n) => Json(json!({ "ok": true, "reindexed": n })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub(crate) async fn memory_decay(
    State(st): State<AppState>,
    scope: MemoryScope,
) -> impl IntoResponse {
    let result = if scope.explicit {
        st.core
            .memory
            .decay_filtered(
                st.core.config().memory_half_life_days,
                0.05,
                Some(&scope.group),
                scope.agent.as_deref(),
            )
            .and_then(|n| scope.render(&st.core).map(|_| n))
    } else {
        st.core.memory_decay(0.05)
    };
    match result {
        Ok(n) => Json(json!({ "ok": true, "changed": n })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 读取 memory.md（深层记忆关闭时的唯一记忆载体；文件记忆模式）
pub(crate) async fn get_memory_md(
    State(st): State<AppState>,
    scope: MemoryScope,
) -> impl IntoResponse {
    let path = scope.path;
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    Json(json!({
        "content": content,
        "path": path.display().to_string(),
        "deepEnabled": !st.core.config().memory_enabled,
    }))
}

/// 保存 memory.md
pub(crate) async fn put_memory_md(
    State(st): State<AppState>,
    scope: MemoryScope,
    Json(b): Json<serde_json::Value>,
) -> impl IntoResponse {
    let Some(content) = b.get("content").and_then(|c| c.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "缺少 content" })),
        )
            .into_response();
    };
    let path = scope.path;
    if scope.explicit && content.chars().count() > st.core.config().memory_md_max_chars {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "对象记忆文件超过字数上限，请精简后保存；未修改全局记忆文件" })),
        )
            .into_response();
    }
    if let Err(e) = std::fs::write(&path, content) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("写入失败: {e}") })),
        )
            .into_response();
    }
    // 超限自主压缩：后台执行（LLM 简略 + 旧文归档），写入立即返回
    let over = content.chars().count() > st.core.config().memory_md_max_chars;
    if over {
        let core = st.core.clone();
        tokio::spawn(async move {
            if let Err(e) = core.compact_memory_md().await {
                eprintln!("[memory] memory.md 自动压缩失败：{e}");
            }
        });
    }
    Json(json!({ "ok": true, "compacting": over })).into_response()
}

pub(crate) async fn memory_render(
    State(st): State<AppState>,
    scope: MemoryScope,
) -> impl IntoResponse {
    match scope.render(&st.core) {
        Ok(n) => Json(json!({ "ok": true, "pinned": n })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub(crate) async fn forget_memory(
    State(st): State<AppState>,
    scope: MemoryScope,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(error) = scope.check(&st.core, &id) {
        return error.into_response();
    }
    let result = if scope.explicit {
        let version = st
            .core
            .memory_get_entry(&id)
            .ok()
            .flatten()
            .map(|entry| entry.version_label());
        scope
            .rendered(&st.core, st.core.memory.forget(&id))
            .inspect(|_| {
                if let Some(version) = version {
                    st.core.emit_session_event(
                        exm_core::Core::GOVERNANCE_EVENTS,
                        "memory.forgotten",
                        json!({ "id": id, "version": version }),
                    );
                }
            })
    } else {
        st.core.memory_forget(&id)
    };
    match result {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct PinBody {
    #[serde(default)]
    pinned: bool,
}

pub(crate) async fn pin_memory(
    State(st): State<AppState>,
    scope: MemoryScope,
    Path(id): Path<String>,
    Json(b): Json<PinBody>,
) -> impl IntoResponse {
    if let Err(error) = scope.check(&st.core, &id) {
        return error.into_response();
    }
    let result = if scope.explicit {
        scope.rendered(&st.core, st.core.memory.pin(&id, b.pinned))
    } else {
        st.core.memory_pin(&id, b.pinned)
    };
    match result {
        Ok(_) => Json(json!({ "ok": true, "pinned": b.pinned })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 条目编辑（assistant-parity T3）：title/body/tags/kind 可选字段——
/// 缺省字段不改动；id 不存在 404；非法 kind 400。
#[derive(Deserialize)]
pub(crate) struct MemoryUpdateBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    kind: Option<String>,
}

pub(crate) async fn update_memory(
    State(st): State<AppState>,
    scope: MemoryScope,
    Path(id): Path<String>,
    Json(b): Json<MemoryUpdateBody>,
) -> impl IntoResponse {
    if let Err(error) = scope.check(&st.core, &id) {
        return error.into_response();
    }
    // 空串视为「未提供」：面板清空编辑框不等于清空正文（删除走 forget）
    let title = b.title.filter(|s| !s.trim().is_empty());
    let body = b.body.filter(|s| !s.trim().is_empty());
    let result = if scope.explicit {
        st.core
            .memory
            .update(
                &id,
                title.as_deref(),
                body.as_deref(),
                b.tags,
                b.kind.as_deref(),
            )
            .and_then(|entry| {
                if let Some(entry) = &entry {
                    st.core.memory_graph_source_accepted(entry);
                    scope.render(&st.core)?;
                    st.core.emit_session_event(
                        exm_core::Core::GOVERNANCE_EVENTS,
                        "memory.updated",
                        json!({
                            "id": entry.id, "version": entry.version_label(), "title": entry.title,
                        }),
                    );
                }
                Ok(entry)
            })
    } else {
        st.core.memory_update(
            &id,
            title.as_deref(),
            body.as_deref(),
            b.tags,
            b.kind.as_deref(),
        )
    };
    match result {
        Ok(Some(e)) => Json(serde_json::to_value(e).unwrap_or_default()).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("记忆条目不存在：{id}") })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

/// 已遗忘（可撤销）的记忆清单（capability-parity 6.6，GET /api/memory/forgotten）。
/// 遗忘后条目从常规列表消失——没有这个入口，治理面就无处提供「撤销遗忘」。
/// 返回遗忘当时的完整条目（墓碑保留归属与统计字段），最近遗忘的在前。
pub(crate) async fn memory_forgotten(
    State(st): State<AppState>,
    scope: MemoryScope,
) -> impl IntoResponse {
    match st.core.memory_list_forgotten() {
        Ok(rows) => Json(json!({ "entries": rows.into_iter().filter(|entry| scope.visible(entry)).collect::<Vec<_>>() })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 记忆版本历史（capability-parity 6.5，GET /api/memory/:id/versions）。
/// 条目已被遗忘时 `current` 为 null、`forgotten=true`——客户端不会把「已遗忘」
/// 读成「最后一个版本仍生效」。
pub(crate) async fn memory_versions(
    State(st): State<AppState>,
    scope: MemoryScope,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // 先用当前冻结操作对象过滤，避免对越权 ID 探测历史损坏/长度状态；随后仍以
    // 锁内快照再次核对可见条目，防止检查与返回之间归属变化。
    if let Err(error) = scope.check(&st.core, &id) {
        return error.into_response();
    }
    match st.core.memory_history_snapshot(&id) {
        Ok(snapshot) => {
            let visible = snapshot.current.as_ref().or(snapshot.forgotten.as_ref());
            if (scope.explicit && visible.is_none_or(|entry| !scope.visible(entry)))
                || (snapshot.versions.is_empty() && visible.is_none())
            {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "当前对象下不存在该记忆" })),
                )
                    .into_response();
            }
            Json(json!({
                "id": id,
                "versions": snapshot.versions.iter().map(|r| json!({
                    "version": r.version, "change": r.change, "title": r.title,
                    "kind": r.kind.key(), "tags": r.tags, "changedAt": r.changed_at,
                    // 正文摘要：治理面要能看出「这一版写了什么」才谈得上选择回滚目标
                    "body": r.body,
                })).collect::<Vec<_>>(),
                "current": snapshot.current.as_ref().map(|e| json!(e.version_label()))
                    .unwrap_or(serde_json::Value::Null),
                "forgotten": snapshot.forgotten.is_some(),
            }))
            .into_response()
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
pub(crate) struct MemoryRollbackBody {
    pub to_version: u64,
    pub by: Option<String>,
}

/// 记忆回滚（capability-parity 6.5，POST /api/memory/:id/rollback）：
/// 历史版本经同一校验成为新版本行（版本号单调递增，审计链不断）。
pub(crate) async fn memory_rollback(
    State(st): State<AppState>,
    scope: MemoryScope,
    Path(id): Path<String>,
    Json(b): Json<MemoryRollbackBody>,
) -> impl IntoResponse {
    if let Err(error) = scope.check(&st.core, &id) {
        return error.into_response();
    }
    let by = b.by.clone().unwrap_or_else(|| "console".into());
    let result = if scope.explicit {
        scope.rendered(&st.core, st.core.memory.rollback(&id, b.to_version).inspect(|entry| st.core.memory_graph_source_accepted(entry))).inspect(|entry| {
            st.core.emit_session_event(exm_core::Core::GOVERNANCE_EVENTS, "memory.rolled_back", json!({
                "id": entry.id, "toVersion": b.to_version, "newVersion": entry.version_label(), "by": by,
            }));
        })
    } else {
        st.core.memory_rollback(&id, b.to_version, &by)
    };
    match result {
        Ok(e) => Json(json!({
            "id": e.id, "version": e.version_label(), "rolledBackTo": b.to_version, "by": by,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MemoryRestoreBody {
    pub by: Option<String>,
}

/// 撤销遗忘（capability-parity 6.5，POST /api/memory/:id/restore）：
/// 以被遗忘时的内容重建条目，归属恢复原样，版本号接着走。
pub(crate) async fn memory_restore(
    State(st): State<AppState>,
    scope: MemoryScope,
    Path(id): Path<String>,
    body: Option<Json<MemoryRestoreBody>>,
) -> impl IntoResponse {
    if let Err(error) = scope.check(&st.core, &id) {
        return error.into_response();
    }
    let by = body
        .and_then(|Json(b)| b.by)
        .unwrap_or_else(|| "console".into());
    let result = if scope.explicit {
        scope.rendered(&st.core, st.core.memory.restore(&id).inspect(|entry| st.core.memory_graph_source_accepted(entry))).inspect(|entry| {
            st.core.emit_session_event(exm_core::Core::GOVERNANCE_EVENTS, "memory.restored", json!({
                "id": entry.id, "version": entry.version_label(), "title": entry.title, "by": by,
            }));
        })
    } else {
        st.core.memory_restore(&id, &by)
    };
    match result {
        Ok(e) => Json(json!({
            "id": e.id, "version": e.version_label(), "title": e.title, "by": by,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}
