//! Explicit console browsing targets. Never changes the process-wide registry target.
use super::*;

#[derive(Deserialize, Default)]
pub struct TargetQuery {
    pub target: Option<String>,
}

pub(crate) fn validate(
    core: &exm_core::Core,
    target: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    let registry = core.registry();
    let valid = match target.strip_prefix("single:") {
        Some(id) => registry.single_exists(id),
        None => registry.group_exists(target),
    };
    if valid {
        Ok(())
    } else {
        Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "操作对象不存在" })),
        ))
    }
}

pub(crate) fn cron_binding(core: &exm_core::Core, job: &exm_core::types::CronJob) -> String {
    job.group
        .clone()
        .unwrap_or_else(|| core.registry().active_scope())
}
