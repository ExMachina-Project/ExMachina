//! `exm memory graph`复用Core图服务；迁移/导入只接受显式隔离副本。
use anyhow::{ensure, Context, Result};
use exm_core::memory::graph::*;
use exm_core::Core;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

struct LocalScope {
    group: String,
    agent: Option<String>,
}
impl LocalScope {
    fn new(core: &Core, target: &str) -> Result<Self> {
        let registry = core.registry();
        if let Some(id) = target.strip_prefix("single:") {
            ensure!(registry.single_exists(id), "明确的独立体不存在");
            Ok(Self {
                group: format!("single:{id}"),
                agent: Some(id.into()),
            })
        } else {
            ensure!(registry.group_exists(target), "明确的组不存在");
            Ok(Self {
                group: target.into(),
                agent: None,
            })
        }
    }
}
impl GraphManagementAuthority for LocalScope {
    fn can_read_domain(&self, domain: &GraphDomain) -> Result<bool> {
        Ok(domain.group_id.as_deref().is_none_or(|id| id == self.group)
            && self
                .agent
                .as_deref()
                .is_none_or(|agent| domain.agent_id.as_deref().is_none_or(|id| id == agent)))
    }
}
fn now() -> Result<u64> {
    Ok(u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )
    .context("宿主时间无效")?)
}
fn json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
fn read_bounded(path: &Path, max: usize) -> Result<Vec<u8>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    ensure!(file.metadata()?.is_file(), "输入须为常规文件");
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "输入文件超过硬上限");
    Ok(bytes)
}
fn isolated_memory(core: &Core, path: &Path) -> Result<GraphMigrationCopy> {
    GraphMigrationCopy::open(&core.config().data_dir, path)
}
pub fn query(
    core: &Core,
    target: &str,
    q: Option<String>,
    seed: Option<String>,
    include_inactive: bool,
    max_hops: usize,
) -> Result<()> {
    let scope = LocalScope::new(core, target)?;
    let seeds = match seed {
        None => vec![],
        Some(seed) => {
            let (kind, id) = seed
                .split_once(':')
                .context("种子格式为source:<id> / entity:<id> / assertion:<id>")?;
            vec![match kind {
                "source" => GraphNodeRef::Source(id.into()),
                "entity" => GraphNodeRef::Entity(id.into()),
                "assertion" => GraphNodeRef::Assertion(id.into()),
                _ => anyhow::bail!("未知图种子类型"),
            }]
        }
    };
    let query = GraphQuery {
        seeds,
        seed_scores: Default::default(),
        search: q,
        include_inactive,
        at_ms: now()?,
        limits: GraphQueryLimits {
            max_hops,
            ..GraphQueryLimits::default()
        },
    };
    json(&core.memory_graph_query(&scope, target, &query)?)
}
pub fn status(core: &Core, target: &str) -> Result<()> {
    ensure!(core.config().memory_enabled, "文件模式不提供图构建状态");
    let scope = LocalScope::new(core, target)?;
    json(
        &serde_json::json!({"target":target,"managementOnly":true,"readOnly":true,
        "counts":core.memory_graph_processing_status(&scope, target)?,"extractionTriggered":false,"migrationTriggered":false}),
    )
}
pub fn source(core: &Core, target: &str, id: &str, version: u64) -> Result<()> {
    let scope = LocalScope::new(core, target)?;
    json(
        &serde_json::json!({"target":target,"managementOnly":true,"readOnly":true,
        "source":core.memory_graph_source_detail(&scope, target, id, version)?}),
    )
}
pub fn edit(core: &Core, target: &str, request_file: &Path) -> Result<()> {
    ensure!(core.config().memory_enabled, "文件模式不开放图写入");
    let scope = LocalScope::new(core, target)?;
    let request: GraphEditRequest =
        serde_json::from_slice(&read_bounded(request_file, 256 * 1024)?)?;
    let receipt = core.memory_graph_edit(&scope, target, request, now()?)?;
    json(&serde_json::json!({"committed":true,"target":target,"receipt":receipt}))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RepairPlanInput {
    expected_revision: u64,
    targets: Vec<GraphRecordTarget>,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RepairConfirmInput {
    plan: GraphScopeRepairPlan,
    confirmed: bool,
}

fn repair_command_error(error: anyhow::Error) -> anyhow::Error {
    if error.is::<GraphScopeRepairUnconfirmed>()
        || error.is::<GraphCommitUnconfirmed>()
        || error.is::<exm_core::memory::MemoryCommitUnconfirmed>()
        || error.is::<GraphScopeRepairPending>()
    {
        return error.context(
            "归属修复待核验；保留计划和屏障，禁止重开清闩、自动重放或重试；replayAllowed=false",
        );
    }
    if error.is::<GraphConflict>() {
        return error.context(
            "归属修复版本冲突；保留草稿，显式重新计划并核对全部来源；replayAllowed=false",
        );
    }
    error.context("归属修复未报告成功；不自动重放；replayAllowed=false")
}

fn repair_plan_value(
    core: &Core,
    target: &str,
    project: &str,
    input: RepairPlanInput,
) -> Result<serde_json::Value> {
    let scope = LocalScope::new(core, target)?;
    let pinned = exm_core::workspace::pinned(project)?;
    let workspace = pinned.to_str().context("明确批准的项目根不是 UTF-8 路径")?;
    let owner = core.memory_graph_scope_repair_owner(
        &scope,
        workspace,
        input.expected_revision,
        &input.targets,
    )?;
    let project_id = project_key(workspace)?;
    let plan = core.memory_graph_plan_legacy_project_repair(
        &scope,
        &owner,
        target,
        input.expected_revision,
        &input.targets,
        &project_id,
    )?;
    Ok(
        serde_json::json!({"target":target,"projectId":project_id,"plan":plan,"committed":false,"replayAllowed":false}),
    )
}

/// 专用 repair-plan：必须接显式 --target/--project，不复用普通 edit 或 TUI 的权限。
/// request 文件仅含 expectedRevision/targets；输出完整计划，操作者自行核对，不自动确认。
pub fn repair_plan(core: &Core, target: &str, project: &str, request_file: &Path) -> Result<()> {
    let input = serde_json::from_slice(&read_bounded(request_file, 256 * 1024)?)?;
    json(&repair_plan_value(core, target, project, input).map_err(repair_command_error)?)
}

fn repair_confirm_value(
    core: &Core,
    target: &str,
    project: &str,
    input: RepairConfirmInput,
    confirm_all_sources: bool,
) -> Result<serde_json::Value> {
    ensure!(
        confirm_all_sources && input.confirmed && !input.plan.source_versions.is_empty(),
        "须逐项核对计划中的全部来源/版本到同一项目，并显式传 --confirm-all-sources"
    );
    let scope = LocalScope::new(core, target)?;
    let pinned = exm_core::workspace::pinned(project)?;
    let workspace = pinned.to_str().context("明确批准的项目根不是 UTF-8 路径")?;
    let project_id = project_key(workspace)?;
    ensure!(
        input.plan.project_id == project_id,
        "计划项目不属于本次明确 --project；禁止自动换项目执行"
    );
    let owner = core.memory_graph_scope_repair_owner(
        &scope,
        workspace,
        input.plan.expected_revision,
        &input.plan.targets,
    )?;
    let receipt = core.memory_graph_edit_with_scope_repair_authority(
        &scope,
        &owner,
        target,
        GraphEditRequest {
            expected_revision: input.plan.expected_revision,
            command: GraphEditCommand::ResolveLegacyProject {
                targets: input.plan.targets,
                project_id: project_id.clone(),
                source_versions: input.plan.source_versions,
                plan_fingerprint: input.plan.fingerprint,
                confirmed: true,
            },
        },
        now()?,
    )?;
    Ok(
        serde_json::json!({"committed":true,"target":target,"projectId":project_id,"receipt":receipt,"replayAllowed":false}),
    )
}

/// 专用 repair-confirm：文件为 {plan,confirmed}，与 HTTP 确认协议相同。
pub fn repair_confirm(
    core: &Core,
    target: &str,
    project: &str,
    request_file: &Path,
    confirm_all_sources: bool,
) -> Result<()> {
    let input = serde_json::from_slice(&read_bounded(request_file, 256 * 1024)?)?;
    json(
        &repair_confirm_value(core, target, project, input, confirm_all_sources)
            .map_err(repair_command_error)?,
    )
}
pub fn preflight(core: &Core, target: &str, copy: &Path) -> Result<()> {
    let scope = LocalScope::new(core, target)?;
    let copy = isolated_memory(core, copy)?;
    core.store.audit_dispatch("memory-graph-management",&serde_json::json!({"kind":"memory.graph.migration.preflight","target":target,"copyId":copy.id(),"stage":"pending"}))?;
    let result = copy.preflight(&scope)?;
    core.store.audit_dispatch("memory-graph-management",&serde_json::json!({"kind":"memory.graph.migration.preflight","target":target,"copyId":copy.id(),"stage":"prepared_for_delivery"}))?;
    json(&result)
}
fn edit_copy(
    core: &Core,
    target: &str,
    copy: &Path,
    command: GraphMigrationCopyCommand,
) -> Result<()> {
    let scope = LocalScope::new(core, target)?;
    let copy = isolated_memory(core, copy)?;
    let audit = |stage: &str| {
        core.store.audit_dispatch("memory-graph-management",&serde_json::json!({
        "kind":"memory.graph.migration.edit","target":target,"copyId":copy.id(),"action":command.action_key(),"stage":stage,
    }))
    };
    audit("pending")?;
    let result = copy.apply(&scope, command.clone(), now()?);
    match result {
        Ok(status) => {
            audit("applied").context("隔离变更已应用但完成审计未确认；显式重读，不重放该批")?;
            json(&status)
        }
        Err(error) => {
            let _ = audit("not_confirmed");
            Err(error)
        }
    }
}
pub fn accept(
    core: &Core,
    target: &str,
    copy: &Path,
    expected_revision: u64,
    fingerprint: &str,
    batch_size: usize,
    resume: bool,
) -> Result<()> {
    edit_copy(
        core,
        target,
        copy,
        GraphMigrationCopyCommand::Accept {
            expected_revision,
            fingerprint: fingerprint.into(),
            batch_size,
            resume,
        },
    )
}
pub fn pause(core: &Core, target: &str, copy: &Path, expected_revision: u64) -> Result<()> {
    edit_copy(
        core,
        target,
        copy,
        GraphMigrationCopyCommand::Pause { expected_revision },
    )
}
pub fn export(core: &Core, target: &str, file: Option<PathBuf>) -> Result<()> {
    let scope = LocalScope::new(core, target)?;
    let bytes = core.memory_graph_export(&scope, target, now()?)?;
    if let Some(path) = file {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .context("导出不覆盖已有文件；请选择新的备份路径")?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
            #[cfg(unix)]
            std::fs::File::open(parent)?.sync_all()?;
        }
        json(&serde_json::json!({"file":path,"bytes":bytes.len()}))
    } else {
        println!("{}", String::from_utf8(bytes)?);
        Ok(())
    }
}

pub fn reopen(core: &Core, target: &str, copy: Option<&Path>) -> Result<()> {
    if let Some(copy) = copy {
        return edit_copy(core, target, copy, GraphMigrationCopyCommand::Reopen);
    }
    let _scope = LocalScope::new(core, target)?;
    core.store.audit_dispatch(
        "memory-graph-management",
        &serde_json::json!({"kind":"memory.graph.reopen","target":target,"stage":"pending"}),
    )?;
    let availability =
        MemoryGraphStore::open(&core.config().data_dir)?.management_availability()?;
    core.store.audit_dispatch("memory-graph-management", &serde_json::json!({"kind":"memory.graph.reopen","target":target,"stage":"reopened","replayed":false}))?;
    json(&serde_json::json!({"target":target,"availability":availability,"replayed":false}))
}
pub fn inspect_backup(path: &Path) -> Result<()> {
    let backup = GraphBackup::from_bytes(&read_bounded(path, MAX_GRAPH_BYTES)?)?;
    json(
        &serde_json::json!({"backupId":backup.id,"originRevision":backup.origin_revision,"records":backup.records.len(),
        "requiredMappings":backup.domains().into_iter().map(|domain| GraphDomainMapping { from: domain.clone(), into: domain }).collect::<Vec<_>>()}),
    )
}
pub fn import(
    core: &Core,
    backup_file: &Path,
    mapping_file: &Path,
    destination: &Path,
) -> Result<()> {
    let active = core.config().data_dir.canonicalize()?;
    let parent = destination
        .parent()
        .context("隔离目标需要父目录")?
        .canonicalize()?;
    ensure!(
        !parent.starts_with(&active) && !active.starts_with(destination),
        "导入目标必须在安装数据根以外的全新隔离目录"
    );
    let backup = GraphBackup::from_bytes(&read_bounded(backup_file, MAX_GRAPH_BYTES)?)?;
    let mappings: Vec<GraphDomainMapping> =
        serde_json::from_slice(&read_bounded(mapping_file, 1024 * 1024)?)?;
    json(&backup.restore_isolated(destination, &mappings)?)
}

#[cfg(all(test, unix))]
#[path = "memory_graph_scope_repair_tests.rs"]
mod scope_repair_tests;
