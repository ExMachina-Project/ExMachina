//! HTTP endpoints for scheduled-job administration.

// ---------------------------------------------------------------- 定时任务与调度器

use super::*;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronBody {
    pub name: String,
    pub prompt: String,
    /// 五段 cron 表达式；与 at 二选一
    #[serde(default)]
    pub cron: Option<String>,
    /// 一次性触发时间（ISO8601）
    #[serde(default)]
    pub at: Option<String>,
    /// 任务类型：cron | at | queue；缺省按 cron/at 有无推断（见 `exm_core::types::job_kind`）
    #[serde(default)]
    pub kind: Option<String>,
    /// 预约任务（at）：投递到的已有会话 id；空 = 按 session_title 新建/复用
    #[serde(default)]
    pub target_session: Option<String>,
    /// 连续任务（queue）：按序执行的任务 id 列表
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub session_title: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    /// 结果推送订阅的通道 id 清单（空 = 不推送）
    #[serde(default)]
    pub notify_channels: Vec<String>,
}

pub async fn list_cron(
    State(st): State<AppState>,
    Query(q): Query<crate::operation_scope::TargetQuery>,
) -> impl IntoResponse {
    if let Some(target) = q.target.as_deref() {
        if let Err(error) = crate::operation_scope::validate(&st.core, target) {
            return error.into_response();
        }
    }
    // 内部心跳条目不外露：心跳由 automation 配置驱动（调度器自持 last_run_minute 防重），
    // 非用户任务；外露会导致用户禁用/删除被下一个调度周期静默推翻
    let now = chrono::Utc::now();
    let jobs: Vec<Value> = st
        .core
        .cron
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter(|j| j.id != "__heartbeat__")
        .filter(|job| {
            q.target
                .as_deref()
                .is_none_or(|target| crate::operation_scope::cron_binding(&st.core, job) == target)
        })
        .map(|j| {
            // 下次执行时间（integration-ux）：启用且 cron 命中的任务向前扫描最近命中
            // （按 automation.timezone 解释；回显带偏移的 RFC3339，前端按本地渲染）
            let mut v = serde_json::to_value(&j).unwrap_or(Value::Null);
            if j.enabled {
                if let Some(expr) = &j.cron {
                    let tz = st.core.config().automation.timezone.clone();
                    let next = exm_core::cron::next_run_in(expr, now, &tz, 527_040);
                    if let Some(t) = next {
                        let shown = match exm_core::cron::parse_tz(&tz) {
                            Some(tzp) => t.with_timezone(&tzp).to_rfc3339(),
                            None => t.to_rfc3339(),
                        };
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("nextRunAt".into(), json!(shown));
                        }
                    }
                }
            }
            v
        })
        .collect();
    Json(serde_json::to_value(jobs).unwrap_or(Value::Null)).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronRunsQuery {
    pub target: Option<String>,
    #[serde(default)]
    pub job: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

pub async fn list_cron_runs(
    State(st): State<AppState>,
    Query(q): Query<CronRunsQuery>,
) -> impl IntoResponse {
    if let Some(target) = q.target.as_deref() {
        if let Err(error) = crate::operation_scope::validate(&st.core, target) {
            return error.into_response();
        }
    }
    match st.core.cron.runs(
        q.job.as_deref(),
        if q.target.is_some() {
            usize::MAX
        } else {
            q.limit.unwrap_or(20)
        },
    ) {
        Ok(mut runs) => {
            if let Some(target) = q.target.as_deref() {
                runs.retain(|run| {
                    st.core
                        .store
                        .get_session(&run.session_id)
                        .ok()
                        .flatten()
                        .is_some_and(|session| session.group_id == target)
                });
                runs.truncate(q.limit.unwrap_or(20));
            }
            Json(json!(runs)).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn create_cron(State(st): State<AppState>, Json(b): Json<CronBody>) -> impl IntoResponse {
    let mut b = b;
    // 显式资源绑定优先于进程默认；UI 选择不能令预约任务投递到另一组。
    if let Some(id) = b.target_session.as_deref() {
        let session = match st.core.store.get_session(id) {
            Ok(Some(session)) => session,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "目标会话不存在" })),
                )
                    .into_response()
            }
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": error.to_string() })),
                )
                    .into_response()
            }
        };
        if session.archived_at.is_some()
            || b.group
                .as_deref()
                .is_some_and(|group| group != session.group_id)
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "目标会话已归档或不属于指定组" })),
            )
                .into_response();
        }
        b.group = Some(session.group_id);
    }
    if b.group
        .as_deref()
        .is_some_and(|group| !st.core.registry().group_exists(group))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "执行组不存在；定时任务需要明确的智能体组" })),
        )
            .into_response();
    }
    if b.name.trim().is_empty() || b.prompt.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "name/prompt 不能为空" })),
        )
            .into_response();
    }
    // 连续任务（queue）靠 steps 驱动，无 cron/at；其余类型维持「二选一」约束
    let is_queue = matches!(b.kind.as_deref(), Some("queue"));
    if !is_queue && b.cron.is_none() && b.at.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "需要 cron 五段表达式或 at 一次性时间" })),
        )
            .into_response();
    }
    if is_queue && b.steps.iter().all(|s| s.trim().is_empty()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "连续任务（queue）需要至少一个步骤任务 id" })),
        )
            .into_response();
    }
    if let Some(expr) = &b.cron {
        if expr.split_whitespace().count() != 5 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "cron 须为五段表达式：分 时 日 月 周" })),
            )
                .into_response();
        }
    }
    let job = exm_core::types::CronJob {
        id: String::new(),
        name: b.name.trim().to_string(),
        prompt: b.prompt.clone(),
        cron: b.cron,
        at: b.at,
        kind: b.kind,
        target_session: b.target_session,
        steps: b.steps,
        group: b.group,
        session_title: b.session_title,
        enabled: b.enabled.unwrap_or(true),
        last_run_at: None,
        last_status: None,
        last_run_minute: None,
        notify_channels: b
            .notify_channels
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        created_at: String::new(),
    };
    match st.core.cron.upsert(job) {
        Ok(j) => Json(serde_json::to_value(j).unwrap_or(Value::Null)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CronUpdate {
    #[serde(default)]
    pub enabled: Option<bool>,
}

pub async fn update_cron(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<CronUpdate>,
) -> impl IntoResponse {
    match st.core.cron.get(&id) {
        Ok(Some(mut job)) => {
            if let Some(e) = b.enabled {
                job.enabled = e;
            }
            match st.core.cron.upsert(job) {
                Ok(j) => Json(serde_json::to_value(j).unwrap_or(Value::Null)).into_response(),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response(),
            }
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "任务不存在" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn delete_cron(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match st.core.cron.remove(&id) {
        // 幂等 200（D4 决议推广，审计 REST P1-2）：重复删除目标已不在 → 成功
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// 手动触发一次（测试/补跑）
pub async fn run_cron_now(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match st.core.cron.get(&id) {
        Ok(Some(job)) => {
            let run = st.core.run_cron_job(&job).await;
            notify_cron_result(&st.core, &job, &run).await;
            Json(serde_json::to_value(run).unwrap_or(Value::Null)).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "任务不存在" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}
