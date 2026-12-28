//! 智能连结网络管理端点（实验性）——连结体清单 CRUD。
//! 存储于 config.nexus（apply_config 热生效），路由 /api/nexus/links。

use crate::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use exm_core::config::{ExmConfig, LinkTarget};
use exm_core::types::{AgentDefinition, GroupType, LinkMode};
use serde::Deserialize;
use serde_json::{json, Value};

// 用白名单构造管理视图，不能直接序列化持有凭据的持久化结构。
fn link_view(link: &LinkTarget) -> Value {
    json!({
        "id": link.id, "name": link.name, "kind": link.kind, "enabled": link.enabled,
        "endpoint": link.endpoint, "command": link.command,
        "cliModel": link.cli_model, "cliProfile": link.cli_profile, "cliEffort": link.cli_effort,
        "cliProvider": link.cli_provider, "cliBaseUrl": link.cli_base_url,
        "apiKeyConfigured": !link.api_key.is_empty(),
    })
}

pub async fn list_links(State(st): State<AppState>) -> impl IntoResponse {
    let cfg = st.core.config();
    let links: Vec<_> = cfg.nexus.links.iter().map(link_view).collect();
    Json(json!({ "links": links, "cliAgentBackend": true })).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkBody {
    pub id: String,
    pub name: String,
    pub kind: Option<String>,
    pub endpoint: Option<String>,
    pub api_key: Option<String>,
    pub command: Option<String>,
    pub enabled: Option<bool>,
    pub cli_model: Option<String>,
    pub cli_profile: Option<String>,
    pub cli_effort: Option<String>,
    pub cli_provider: Option<String>,
    pub cli_base_url: Option<String>,
}

impl LinkBody {
    fn resolve(self, cfg: &ExmConfig) -> anyhow::Result<LinkTarget> {
        let id = self.id.trim();
        anyhow::ensure!(
            !id.is_empty()
                && id.len() <= 48
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
            "id 须为 1-48 位字母/数字/-/_"
        );
        anyhow::ensure!(!self.name.trim().is_empty(), "name 不能为空");
        let before = cfg.nexus.links.iter().find(|link| link.id == id);
        let kind = self
            .kind
            .as_deref()
            .or_else(|| before.map(|link| link.kind.as_str()))
            .unwrap_or("exmachina");
        let previous = before.filter(|link| link.kind == kind);
        let mut link = previous.cloned().unwrap_or_default();
        link.id = id.to_owned();
        link.name = self.name.trim().to_owned();
        link.kind = kind.to_owned();
        link.enabled = self.enabled.unwrap_or(link.enabled);
        for (field, input) in [
            (&mut link.endpoint, self.endpoint),
            (&mut link.command, self.command),
            (&mut link.cli_model, self.cli_model),
            (&mut link.cli_profile, self.cli_profile),
            (&mut link.cli_effort, self.cli_effort),
            (&mut link.cli_provider, self.cli_provider),
            (&mut link.cli_base_url, self.cli_base_url),
        ] {
            if let Some(value) = input {
                *field = value.trim().to_owned();
            }
        }
        // 兼容旧客户端留空沿用密钥。密钥仅属于原服务和原程序，切换协议、主机或命令都不复用。
        let supplied = self.api_key.as_deref().unwrap_or_default().trim();
        if !supplied.is_empty()
            || !previous.is_some_and(|old| {
                old.endpoint == link.endpoint
                    && old.command == link.command
                    && old.cli_provider == link.cli_provider
                    && old.cli_base_url == link.cli_base_url
            })
        {
            link.api_key = supplied.to_owned();
        }
        let native = matches!(kind, "codex" | "claude" | "opencode");
        if native
            && link.cli_provider.is_empty()
            && previous.is_some_and(|old| !old.cli_provider.is_empty())
        {
            anyhow::ensure!(supplied.is_empty(), "恢复 CLI 默认提供商时请移除密钥");
            link.cli_base_url.clear();
            link.api_key.clear();
        }
        let has_overrides = [
            &link.cli_provider,
            &link.cli_base_url,
            &link.cli_model,
            &link.cli_profile,
            &link.cli_effort,
        ]
        .iter()
        .any(|value| !value.is_empty());
        anyhow::ensure!(
            native || !has_overrides,
            "只有原生 CLI 支持模型和提供商设置"
        );
        match kind {
            "exmachina" => anyhow::ensure!(!link.endpoint.is_empty(), "请配置网关地址"),
            "custom" => {
                anyhow::ensure!(!link.command.is_empty(), "请配置命令行");
                anyhow::ensure!(link.api_key.is_empty(), "自定义命令不能携带提供商密钥");
            }
            "codex" | "claude" | "opencode" => {
                // 旧命令行只有外派语义，任何 CLI 配置覆盖都要求原生执行器。
                if has_overrides || !link.api_key.is_empty() || link.command.is_empty() {
                    exm_core::nexus::validate_cli_settings(&link)?;
                }
            }
            _ => anyhow::bail!("未知连结体类型"),
        }
        Ok(link)
    }
}

/// POST /api/nexus/links。回执只读本次成功发布的快照。
pub async fn save_link(State(st): State<AppState>, Json(b): Json<LinkBody>) -> impl IntoResponse {
    let expected = st.core.config();
    let link = match b.resolve(&expected) {
        Ok(link) => link,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": error.to_string() })),
            )
                .into_response()
        }
    };
    let id = link.id.clone();
    let mut cfg: ExmConfig = (*expected).clone();
    if let Some(slot) = cfg.nexus.links.iter_mut().find(|l| l.id == link.id) {
        *slot = link;
    } else {
        cfg.nexus.links.push(link);
    }
    match st.core.apply_config_snapshot_if_current(&expected, cfg) {
        Ok(committed) => {
            let saved = committed.nexus.links.iter().find(|link| link.id == id).map(link_view);
            Json(json!({ "ok": true, "link": saved })).into_response()
        }
        Err(error) if error.downcast_ref::<exm_core::device::DeviceError>().is_some_and(|error|
            error.category == exm_core::device::DeviceErrorCategory::CommitUnconfirmed) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok":false,"code":"device_commit_unconfirmed",
                "requestId":error.downcast_ref::<exm_core::device::DeviceError>().and_then(|error| error.request_id.as_deref()),
                "commitUnconfirmed":true,"replayAllowed":false,"retryAutomatically":false,
                "error":"设备配置或连接回收待核验；禁止自动重试，请离线核验"})),
        ).into_response(),
        Err(error) if error.is::<exm_core::ConfigRevisionConflict>() => (
            StatusCode::CONFLICT,
            Json(json!({"ok":false,"code":"config_revision_conflict","commitUnconfirmed":false,
                "replayAllowed":false,"retryAutomatically":false,
                "error":"配置或设备授权已变化；未覆盖新配置，请显式重读后重新确认"})),
        ).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "连结配置保存失败，请核验原配置" })),
        )
            .into_response(),
    }
}

/// 删除连结体（DELETE /api/nexus/links/:id）：同步清理个体上的死绑定（link 置空）
pub async fn delete_link(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let expected = st.core.config();
    let mut cfg: ExmConfig = (*expected).clone();
    let before = cfg.nexus.links.len();
    cfg.nexus.links.retain(|l| l.id != id);
    if cfg.nexus.links.len() != before {
        if let Err(error) = st.core.apply_config_if_current(&expected, cfg) {
            if let Some(device) = error
                .downcast_ref::<exm_core::device::DeviceError>()
                .filter(|error| {
                    error.category == exm_core::device::DeviceErrorCategory::CommitUnconfirmed
                })
            {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok":false,"code":"device_commit_unconfirmed",
                    "requestId":device.request_id,"commitUnconfirmed":true,"replayAllowed":false,"retryAutomatically":false,
                    "error":"设备配置或连接回收待核验；禁止自动重试，请离线核验"}))).into_response();
            }
            if error.is::<exm_core::ConfigRevisionConflict>() {
                return (StatusCode::CONFLICT, Json(json!({"ok":false,"code":"config_revision_conflict","commitUnconfirmed":false,
                    "replayAllowed":false,"retryAutomatically":false,
                    "error":"配置或设备授权已变化；未覆盖新配置，请显式重读后重新确认"}))).into_response();
            }
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": exm_core::tools::redact_str(&error.to_string()) })),
            )
                .into_response();
        }
    }
    // 目标已不在配置中也不能把上次失败的清理冒充完成。这里只响应本次显式请求，
    // 不自动重试；登记未知或耐久定义与缓存不符仍由原owner拒绝。
    let pruned = match st.core.registry().prune_stale_links(&id) {
        Ok(pruned) => pruned,
        Err(error) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "ok": false, "linkRemoved": true, "cleanupComplete": false,
                    "error": exm_core::tools::redact_str(&error.to_string()),
                })),
            )
                .into_response()
        }
    };
    if pruned > 0 {
        eprintln!("[nexus] 连结体 {id} 删除：清理 {pruned} 个个体的死绑定");
    }
    Json(json!({ "ok": true, "pruned": pruned, "linkRemoved": true, "cleanupComplete": true }))
        .into_response()
}

/// 连通性测试（POST /api/nexus/links/:id/probe）：验证地址可达 / 鉴权通过 / 命令存在。
/// 秒级返回，不做任务级执行。
pub async fn probe_link_handler(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let cfg = (*st.core.config()).clone();
    match exm_core::nexus::probe_link(&cfg, &id).await {
        Ok(_) => Json(json!({ "ok": true, "message": "" })).into_response(),
        Err(e) => Json(json!({ "ok": false, "message": e.to_string() })).into_response(),
    }
}

/// 拓扑聚合视图（GET /api/nexus/graph）：节点（连结体）+ 边（个体→连结体绑定）。
/// 拓扑图与管理页同源（nexus-topology-admin）：节点带名称/类型/启用态，
/// 边带个体 id/名称与绑定方向（个体 → 连结体，任务转交方向）。
pub async fn graph(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let cfg = st.core.config();
    let nodes: Vec<Value> = cfg
        .nexus
        .links
        .iter()
        .map(|l| {
            json!({
                "id": l.id, "name": l.name, "kind": l.kind, "enabled": l.enabled,
                "endpoint": if l.kind == "exmachina" { l.endpoint.clone() } else { String::new() },
            })
        })
        .collect();
    // 边：所有个体的 link 绑定（智能体 + 组内个体）
    let mut edges: Vec<Value> = Vec::new();
    let mut push_edge = |agent: &exm_core::types::AgentDefinition, link: &str, target: &str| {
        edges.push(json!({
            "agentId": agent.identifier, "agentName": agent.name, "linkId": link, "linkMode": agent.link_mode,
            "target": target,
        }));
    };
    for a in st.core.registry().list_singles() {
        if let Some(link) = a.link.as_deref() {
            if link.is_empty() {
                continue;
            }
            push_edge(&a, link, &format!("single:{}", a.identifier));
        }
    }
    for g in st.core.registry().list_groups() {
        for a in st.core.registry().agents_in_group(&g.id) {
            if let Some(link) = a.link.as_deref() {
                if link.is_empty() {
                    continue;
                }
                push_edge(&a, link, &g.id);
            }
        }
    }
    let devices = crate::device_api::topology_nodes(&st, &headers);
    Json(
        json!({ "nodes": nodes, "edges": edges, "deviceNodesAvailable":devices.is_some(),
        "deviceNodes":devices.unwrap_or_default() }),
    )
    .into_response()
}

/// 管理写入时验证完整绑定，运行时还须重新检查当前配置和会话授权。
fn verify_binding(
    cfg: &ExmConfig,
    id: Option<&str>,
    mode: LinkMode,
    peer: bool,
) -> anyhow::Result<()> {
    let Some(id) = id else {
        anyhow::ensure!(mode == LinkMode::Delegate, "请先选择连结体");
        return Ok(());
    };
    let link = cfg
        .nexus
        .links
        .iter()
        .find(|link| link.id == id)
        .ok_or_else(|| anyhow::anyhow!("连结体不存在，请先在「智能连结」添加"))?;
    if mode != LinkMode::Delegate {
        anyhow::ensure!(!peer, "平级组不支持 CLI 子代理或后台");
        anyhow::ensure!(link.enabled, "该连结体已停用");
        exm_core::nexus::validate_cli_settings(link)?;
    }
    Ok(())
}

pub(crate) fn create_binding(
    st: &AppState,
    link: Option<&str>,
    mode: Option<LinkMode>,
    group: Option<&str>,
) -> anyhow::Result<(Option<String>, LinkMode)> {
    let id = link.map(str::trim).filter(|v| !v.is_empty());
    let mode = mode.unwrap_or_default();
    let peer = group
        .and_then(|gid| st.core.registry().group_meta(gid))
        .is_some_and(|g| g.group_type == GroupType::Peer);
    verify_binding(&st.core.config(), id, mode, peer)?;
    Ok((id.map(str::to_owned), mode))
}

pub(crate) fn update_binding(
    st: &AppState,
    target: Option<&str>,
    identifier: &str,
    patch: &exm_core::registry::AgentPatch,
    condition: impl FnOnce(&AgentDefinition, &AgentDefinition) -> anyhow::Result<()>,
) -> anyhow::Result<(String, AgentDefinition)> {
    let cfg = st.core.config();
    let mut owner = String::new();
    let definition = st.core.registry().update_agent_in_checked(
        target,
        identifier,
        patch,
        |old, next, group| {
            condition(old, next)?;
            owner = group.map_or_else(|| format!("single:{identifier}"), |g| g.id.clone());
            if patch.link.is_some() || patch.link_mode.is_some() {
                anyhow::ensure!(
                    next.link.is_some()
                        || patch.link_mode.unwrap_or_default() == LinkMode::Delegate,
                    "请先选择连结体"
                );
                verify_binding(
                    &cfg,
                    next.link.as_deref(),
                    next.link_mode,
                    group.is_some_and(|g| g.group_type == GroupType::Peer),
                )?;
            }
            Ok(())
        },
    )?;
    Ok((owner, definition))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EdgeBody {
    pub action: String,
    pub target: Option<String>,
    pub agent_id: String,
    pub link_id: String,
    pub link_mode: Option<LinkMode>,
}

/// 同一来源可切换用途。对原边的比较与定义写入共用一次锁。
pub async fn edit_edge(State(st): State<AppState>, Json(b): Json<EdgeBody>) -> impl IntoResponse {
    let id = b.link_id.trim();
    let agent = b.agent_id.trim();
    if id.is_empty() || agent.is_empty() || !matches!(b.action.as_str(), "bind" | "unbind") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "请指定有效动作、个体和连结体" })),
        )
            .into_response();
    }
    let binding = b.action == "bind";
    let patch = exm_core::registry::AgentPatch {
        link: Some(binding.then(|| id.to_string())),
        link_mode: if binding { b.link_mode } else { None },
        ..Default::default()
    };
    let result = update_binding(&st, b.target.as_deref(), agent, &patch, |old, next| {
        if binding {
            anyhow::ensure!(
                old.link != next.link || old.link_mode != next.link_mode,
                "绑定冲突：该连结与用途已存在"
            );
        } else {
            anyhow::ensure!(
                old.link.as_deref() == Some(id)
                    && b.link_mode.is_none_or(|mode| mode == old.link_mode),
                "绑定冲突：原连结或用途已变化"
            );
        }
        Ok(())
    });
    match result {
        Ok((target, def)) => Json(json!({
            "ok": true, "target": target, "agentId": def.identifier, "linkId": def.link, "linkMode": def.link_mode,
        })).into_response(),
        Err(e) => {
            let msg = e.to_string();
            let code = if msg.starts_with("绑定冲突") { StatusCode::CONFLICT }
                else if msg.contains("不存在") { StatusCode::NOT_FOUND }
                else { StatusCode::BAD_REQUEST };
            (code, Json(json!({ "error": msg }))).into_response()
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/nexus/links", get(list_links).post(save_link))
        .route("/api/nexus/links/:id", axum::routing::delete(delete_link))
        .route(
            "/api/nexus/links/:id/probe",
            axum::routing::post(probe_link_handler),
        )
        .route("/api/nexus/graph", get(graph))
        .route("/api/nexus/edges", axum::routing::put(edit_edge))
}

#[cfg(test)]
mod binding_tests;

#[cfg(test)]
mod real_cli;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn test_state() -> AppState {
        let dir = std::env::temp_dir().join(format!("exm-nexus-api-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let core = exm_core::Core::create(&dir).expect("创建 Core 失败");
        AppState {
            core: std::sync::Arc::new(core),
        }
    }

    /// oneshot 消耗 Router：每次由 mk_app 重建（state 共享同一 Arc<Core>，配置/注册表状态跨请求保留）
    async fn call(app: Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let resp = app.oneshot(req).await.unwrap();
        let code = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (code, v)
    }

    fn json_req(method: &str, uri: &str, body: Option<serde_json::Value>) -> Request<Body> {
        let mut b = Request::builder().method(method).uri(uri);
        if body.is_some() {
            b = b.header("content-type", "application/json");
        }
        b.body(Body::from(body.map(|v| v.to_string()).unwrap_or_default()))
            .unwrap()
    }

    fn mk_app(st: &AppState) -> Router {
        routes().with_state(AppState {
            core: st.core.clone(),
        })
    }

    /// 保存 → 列表 → probe（CLI 形态）→ 删除回路
    #[tokio::test]
    async fn 连结体_crud与探测回路() {
        let st = test_state();

        // 保存 CLI 连结体（echo 存在于 PATH）
        #[cfg(windows)]
        let echo_cmd = "cmd /c echo";
        #[cfg(not(windows))]
        let echo_cmd = "echo";
        let (code, v) = call(
            mk_app(&st),
            json_req(
                "POST",
                "/api/nexus/links",
                Some(serde_json::json!({
                    "id": "cli-echo", "name": "回显", "kind": "custom",
                    "command": echo_cmd,
                    "enabled": true
                })),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{v:?}");
        // 列表可见
        let (_, list) = call(mk_app(&st), json_req("GET", "/api/nexus/links", None)).await;
        assert_eq!(list["links"].as_array().unwrap().len(), 1);

        // probe：命令在 PATH 上 → ok
        let (_, p) = call(
            mk_app(&st),
            json_req("POST", "/api/nexus/links/cli-echo/probe", None),
        )
        .await;
        assert_eq!(p["ok"], serde_json::json!(true), "{p:?}");

        // probe 不存在的连结体：不 ok，带人话诊断
        let (_, p2) = call(
            mk_app(&st),
            json_req("POST", "/api/nexus/links/ghost/probe", None),
        )
        .await;
        assert_eq!(p2["ok"], serde_json::json!(false));

        // 删除
        let (code, _) = call(
            mk_app(&st),
            json_req("DELETE", "/api/nexus/links/cli-echo", None),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        let (_, list2) = call(mk_app(&st), json_req("GET", "/api/nexus/links", None)).await;
        assert!(list2["links"].as_array().unwrap().is_empty());
    }

    /// 删除连结体时清理个体死绑定：绑定 → 删连结体 → 个体 link 置空
    #[tokio::test]
    async fn 删除连结体_清理个体死绑定() {
        let st = test_state();
        let core = st.core.clone();
        {
            let mut cfg = (*core.config()).clone();
            cfg.nexus.links.push(LinkTarget {
                id: "lnk1".into(),
                name: "测试连结".into(),
                kind: "custom".into(),
                command: "echo".into(),
                ..Default::default()
            });
            core.apply_config(cfg).unwrap();
        }
        let saved = core
            .registry()
            .upsert_single(
                exm_core::types::AgentDefinition {
                    name: "代理体".into(),
                    identifier: "proxy-1".into(),
                    domain: "通用".into(),
                    tier: exm_core::types::Tier::Orchestrator,
                    description: "连结体代理".into(),
                    capabilities: vec![],
                    tools: vec![],
                    when_to_call: String::new(),
                    dependencies: vec![],
                    composable_with: vec![],
                    input_schema: Default::default(),
                    output_schema: Default::default(),
                    prompt_file: String::new(),
                    model_hint: None,
                    model_routing: None,
                    link: Some("lnk1".into()),
                    link_mode: Default::default(),
                    max_steps: None,
                },
                None,
            )
            .expect("创建智能体失败");
        assert_eq!(saved.link.as_deref(), Some("lnk1"));

        let (code, v) = call(
            mk_app(&st),
            json_req("DELETE", "/api/nexus/links/lnk1", None),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{v:?}");
        assert_eq!(
            v["pruned"],
            serde_json::json!(1),
            "应清理 1 个死绑定：{v:?}"
        );

        // 个体仍在，link 已置空（registry 直接验证；core 与 app 共享同一 Arc）
        let singles = core.registry().list_singles();
        let proxy = singles
            .iter()
            .find(|d| d.identifier == "proxy-1")
            .expect("个体应保留");
        assert_eq!(proxy.link, None, "死绑定应被清理");
    }

    #[tokio::test]
    async fn 删除后登记清理失败如实回执_再次显式删除不因配置已空伪报成功() {
        let st = test_state();
        let mut cfg = (*st.core.config()).clone();
        cfg.nexus.links.push(LinkTarget {
            id: "faulted-link".into(),
            name: "隔离清理故障".into(),
            kind: "custom".into(),
            command: "never-called".into(),
            ..Default::default()
        });
        st.core.apply_config(cfg).unwrap();
        let definition = exm_core::types::AgentDefinition {
            name: "隔离代理".into(),
            identifier: "cleanup-fault-proxy".into(),
            domain: "通用".into(),
            tier: exm_core::types::Tier::Orchestrator,
            description: "只验证本地清理失败".into(),
            capabilities: vec![],
            tools: vec![],
            when_to_call: String::new(),
            dependencies: vec![],
            composable_with: vec![],
            input_schema: Default::default(),
            output_schema: Default::default(),
            prompt_file: String::new(),
            model_hint: None,
            model_routing: None,
            link: Some("faulted-link".into()),
            link_mode: Default::default(),
            max_steps: None,
        };
        st.core.registry().upsert_single(definition, None).unwrap();
        let path = st
            .core
            .config()
            .agents_dir
            .join("agents/cleanup-fault-proxy/agent.json");
        std::fs::write(&path, "{truncated").unwrap();
        for _ in 0..2 {
            let (code, response) = call(
                mk_app(&st),
                json_req("DELETE", "/api/nexus/links/faulted-link", None),
            )
            .await;
            assert_eq!(code, StatusCode::CONFLICT, "{response}");
            assert_eq!(response["ok"], false);
            assert_eq!(response["linkRemoved"], true);
            assert_eq!(response["cleanupComplete"], false);
            assert!(st
                .core
                .config()
                .nexus
                .links
                .iter()
                .all(|link| link.id != "faulted-link"));
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "{truncated",
                "不能覆盖当前坏源后伪报清理成功"
            );
            assert_eq!(
                st.core
                    .registry()
                    .single("cleanup-fault-proxy")
                    .unwrap()
                    .link
                    .as_deref(),
                Some("faulted-link")
            );
        }
    }

    /// 拓扑聚合与连边编辑（nexus-topology-admin）：graph 返回节点+边；
    /// bind/unbind 落盘 + 重复边 409 + 未绑定解绑 409 + 连结体不存在 404
    #[tokio::test]
    async fn 连边编辑_拓扑聚合与冲突语义() {
        let st = test_state();

        // 造一个连结体 + 一个智能体
        let (code, v) = call(
            mk_app(&st),
            json_req(
                "POST",
                "/api/nexus/links",
                Some(serde_json::json!({
                    "id": "l1", "name": "远端", "kind": "exmachina",
                    "endpoint": "http://127.0.0.1:59999", "enabled": true
                })),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{v:?}");
        let def = exm_core::types::AgentDefinition {
            name: "边测".into(),
            identifier: "edge-agent".into(),
            domain: "测试".into(),
            tier: exm_core::types::Tier::Orchestrator,
            description: "连边编辑验证".into(),
            tools: vec![],
            when_to_call: String::new(),
            prompt_file: "edge-agent.md".into(),
            capabilities: vec![],
            dependencies: vec![],
            composable_with: vec![],
            input_schema: Default::default(),
            output_schema: Default::default(),
            link: None,
            link_mode: Default::default(),
            max_steps: None,
            model_hint: None,
            model_routing: None,
        };
        st.core.registry().upsert_single(def, None).unwrap();

        // graph：1 节点 0 边
        let (_, g) = call(mk_app(&st), json_req("GET", "/api/nexus/graph", None)).await;
        assert_eq!(g["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(g["edges"].as_array().unwrap().len(), 0);
        assert_eq!(g["nodes"][0]["name"], "远端");

        // bind：建立边 → graph 1 边
        let (code, v) = call(
            mk_app(&st),
            json_req(
                "PUT",
                "/api/nexus/edges",
                Some(serde_json::json!({
                    "action": "bind", "agentId": "edge-agent", "linkId": "l1"
                })),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{v:?}");
        let (_, g) = call(mk_app(&st), json_req("GET", "/api/nexus/graph", None)).await;
        let edges = g["edges"].as_array().unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0]["agentId"], "edge-agent");
        assert_eq!(edges[0]["linkId"], "l1");

        // 重复 bind 同一连结体 → 409
        let (code, v) = call(
            mk_app(&st),
            json_req(
                "PUT",
                "/api/nexus/edges",
                Some(serde_json::json!({
                    "action": "bind", "agentId": "edge-agent", "linkId": "l1"
                })),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::CONFLICT, "{v:?}");

        // 不存在的连结体 → 404
        let (code, _) = call(
            mk_app(&st),
            json_req(
                "PUT",
                "/api/nexus/edges",
                Some(serde_json::json!({
                    "action": "bind", "agentId": "edge-agent", "linkId": "no-such"
                })),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);

        // unbind → 边清零；再 unbind → 409
        let (code, _) = call(
            mk_app(&st),
            json_req(
                "PUT",
                "/api/nexus/edges",
                Some(serde_json::json!({
                    "action": "unbind", "agentId": "edge-agent", "linkId": "l1"
                })),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        let (code, _) = call(
            mk_app(&st),
            json_req(
                "PUT",
                "/api/nexus/edges",
                Some(serde_json::json!({
                    "action": "unbind", "agentId": "edge-agent", "linkId": "l1"
                })),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::CONFLICT);

        // 未知动作 → 400
        let (code, _) = call(
            mk_app(&st),
            json_req(
                "PUT",
                "/api/nexus/edges",
                Some(serde_json::json!({
                    "action": "rebind", "agentId": "edge-agent", "linkId": "l1"
                })),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
    }
}
