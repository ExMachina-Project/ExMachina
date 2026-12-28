//! 原会话outbox的耐久来源留存；排空只消费展示队列，不删除来源证据。
use crate::{fsdb::FsDb, types::Session};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
};

const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SOURCES: usize = 256;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceBinding {
    scope: crate::types::LearningSourceScope,
    #[serde(default)]
    invalidated: bool,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceBindings {
    session: String,
    bindings: BTreeMap<String, SourceBinding>,
}
#[derive(Default)]
struct BindingCoordination {
    closed: BTreeSet<String>,
}
type SourceCoordination = Arc<parking_lot::Mutex<BindingCoordination>>;
fn coordination(db: &FsDb) -> Result<SourceCoordination> {
    // 同根句柄共享追加/归档/排空协调及未知关闩，不宣称跨进程排他或跨文件事务。
    static ROOTS: OnceLock<parking_lot::Mutex<BTreeMap<std::path::PathBuf, SourceCoordination>>> =
        OnceLock::new();
    Ok(ROOTS
        .get_or_init(Default::default)
        .lock()
        .entry(db.root().canonicalize()?)
        .or_default()
        .clone())
}
fn bindings(db: &FsDb, session: &str) -> Result<SourceBindings> {
    let state: SourceBindings = db
        .get_bounded("session_media_bindings", session, MAX_SOURCE_BYTES)?
        .unwrap_or_else(|| SourceBindings {
            session: session.into(),
            bindings: BTreeMap::new(),
        });
    anyhow::ensure!(
        state.session == session
            && state.bindings.len() <= MAX_SOURCES
            && state.bindings.iter().all(|(key, binding)| key.len() == 64
                && key.bytes().all(|byte| byte.is_ascii_hexdigit())
                && binding.scope.version == 1
                && binding.scope.source_session == session
                && !binding.scope.source_created_at.is_empty()
                && binding.scope.source_created_at.len() <= 128
                && !binding
                    .scope
                    .source_created_at
                    .chars()
                    .any(char::is_control)
                && binding.scope.domain.len() == 64
                && binding
                    .scope
                    .domain
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
                && binding.scope.agent.is_none()
                && binding
                    .scope
                    .source_generation
                    .as_deref()
                    .is_none_or(source_generation)),
        "媒体私有来源账本损坏；不丢历史或给旧登记补签"
    );
    Ok(state)
}
fn row_key(row: &Value) -> Result<String> {
    crate::context_pruning::digest(row)
}

fn source_generation(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn check_frozen_source(
    store: &crate::store::Store,
    session: &Session,
    source: &crate::types::LearningSourceScope,
) -> Result<()> {
    store.check_learning_session(session)?;
    anyhow::ensure!(
        source
            .source_generation
            .as_deref()
            .is_some_and(source_generation),
        "旧产物来源缺耐久宿主代际，不补签读取或登记权"
    );
    anyhow::ensure!(
        &crate::skill_selection::freeze_source(store, session)? == source,
        "原产物完整来源或宿主代际变化，不借当前字段续签"
    );
    crate::skill_selection::check_source(store, source)?;
    Ok(())
}

/// 生产登记只接受当前完整Store来源；SQLite/旧push不被读取时偷偷升级为此证据。
pub(crate) fn push_bound(
    db: &FsDb,
    store: &crate::store::Store,
    session: &Session,
    kind: &str,
    path: &str,
    caption: &str,
) -> Result<()> {
    // 子执行/协作也能保存自身产物证据；登记不授予通道读取、移交或外发权。
    store.check_learning_session(session)?;
    let source = crate::skill_selection::freeze_source(store, session)?;
    let lock = coordination(db)?;
    let mut guard = lock.lock();
    anyhow::ensure!(
        !guard.closed.contains(&session.id),
        "媒体来源提交未知，不能重建句柄清闩"
    );
    check_frozen_source(store, session, &source)?;
    push_with_binding(
        db,
        &session.id,
        Some(session),
        kind,
        path,
        caption,
        Some((store, &source, &mut guard)),
    )
}

/// 当前授权读面；无完整绑定旧行只留原始内部历史，不降格为可预览路径。
pub(crate) fn inventory_bound(
    db: &FsDb,
    store: &crate::store::Store,
    session: &Session,
) -> Result<Vec<Value>> {
    store.check_channel_session(session)?;
    let expected = crate::skill_selection::freeze_source(store, session)?;
    let lock = coordination(db)?;
    let mut guard = lock.lock();
    anyhow::ensure!(
        !guard.closed.contains(&session.id),
        "媒体来源提交未知，不能交付缓存清单"
    );
    check_frozen_source(store, session, &expected)?;
    let mut frozen = bindings(db, &session.id)?;
    let rows = inventory_unlocked(db, &session.id)?;
    let mut result = Vec::new();
    let mut changed = false;
    for row in rows {
        let Some(binding) = frozen.bindings.get_mut(&row_key(&row)?) else {
            continue;
        };
        if binding.invalidated || binding.scope.source_generation.is_none() {
            continue;
        }
        if binding.scope != expected {
            binding.invalidated = true;
            changed = true;
            continue;
        }
        crate::skill_selection::check_source(store, &binding.scope)?;
        if let Some(media) = row.get("media").filter(|value| !value.is_null()) {
            let artifact: crate::media_delivery::MediaArtifact =
                serde_json::from_value(media.clone())?;
            anyhow::ensure!(
                session.workspace.as_ref() == Some(&artifact.project_root),
                "媒体历史产物来自其他项目，不能降格为legacy预览"
            );
        }
        result.push(row);
    }
    if changed
        && db
            .put_durable("session_media_bindings", &session.id, &frozen)
            .is_err()
    {
        guard.closed.insert(session.id.clone());
        anyhow::bail!("媒体来源失效标记提交未知，保留全部证据且禁止重放");
    }
    store.check_channel_session(session)?;
    check_frozen_source(store, session, &expected)?;
    Ok(result)
}

fn valid_kind(kind: &str) -> bool {
    matches!(
        kind,
        "file" | "image" | "voice" | "audio" | "video" | "document"
    )
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && !path.chars().any(char::is_control)
        && !path.contains(['\\', ':'])
        && !path
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
}

fn valid_execution_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn valid_delivery_state(value: &str) -> bool {
    matches!(
        value,
        "awaiting_user_confirmation"
            | "approved"
            | "rejected"
            | "blocked"
            | "dispatching"
            | "published"
            | "needs_verification"
            | "revoked"
    )
}

fn valid_embedded_artifact(
    artifact: &crate::media_delivery::MediaArtifact,
    session: &str,
    path: &str,
) -> bool {
    crate::media_delivery::valid_artifact(artifact)
        && artifact.source_session == session
        && artifact.path == path
        && valid_path(&artifact.path)
}

#[cfg(all(test, unix))]
#[path = "sources_tests.rs"]
mod tests;

fn merge(
    session: &str,
    into: &mut Vec<Value>,
    rows: impl IntoIterator<Item = Value>,
) -> Result<()> {
    for mut row in rows {
        anyhow::ensure!(row.is_object(), "媒体来源行不是对象");
        anyhow::ensure!(
            row.get("sourceSession")
                .is_none_or(|source| source.as_str() == Some(session)),
            "媒体来源行属于其他原会话或归属格式无效"
        );
        let path = row
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("媒体来源缺少路径"))?;
        anyhow::ensure!(valid_path(path), "媒体来源路径无效");
        if let Some(kind) = row.get("kind") {
            anyhow::ensure!(kind.as_str().is_some_and(valid_kind), "媒体来源类型无效");
        }
        if let Some(caption) = row.get("caption") {
            anyhow::ensure!(
                caption.as_str().is_some_and(
                    |caption| caption.len() <= 8192 && !caption.chars().any(char::is_control)
                ),
                "媒体来源说明无效"
            );
        }
        if let Some(execution) = row.get("executionId").filter(|value| !value.is_null()) {
            anyhow::ensure!(
                execution.as_str().is_some_and(valid_execution_id),
                "媒体来源执行归属无效"
            );
        }
        if let Some(at) = row.get("at") {
            anyhow::ensure!(
                at.as_str().is_some_and(|at| !at.is_empty()
                    && at.len() <= 128
                    && !at.chars().any(char::is_control)),
                "媒体来源时间无效"
            );
        }
        if let Some(state) = row.get("deliveryState") {
            anyhow::ensure!(
                state.as_str().is_some_and(valid_delivery_state),
                "媒体来源交付状态无效"
            );
        }
        if let Some(media) = row.get("media").filter(|media| !media.is_null()) {
            let artifact: crate::media_delivery::MediaArtifact =
                serde_json::from_value(media.clone())
                    .map_err(|_| anyhow::anyhow!("媒体来源内嵌产物登记无效"))?;
            anyhow::ensure!(
                valid_embedded_artifact(&artifact, session, path),
                "媒体来源内嵌产物归属或字段不符"
            );
            if let Some(execution) = row.get("executionId").and_then(Value::as_str) {
                anyhow::ensure!(
                    artifact.task_id.as_deref() == Some(execution),
                    "媒体来源执行归属与产物任务不符"
                );
            }
            if let Some(kind) = row.get("kind").and_then(Value::as_str) {
                let kind_matches = match kind {
                    "image" => artifact.kind == crate::media_delivery::MediaKind::Image,
                    "voice" | "audio" => artifact.kind == crate::media_delivery::MediaKind::Audio,
                    "video" => artifact.kind == crate::media_delivery::MediaKind::Video,
                    "document" => artifact.kind == crate::media_delivery::MediaKind::Document,
                    "file" => true,
                    _ => false,
                };
                anyhow::ensure!(kind_matches, "媒体来源声明类型与真实产物不符");
            }
        }
        row["sourceSession"] = json!(session);
        // 精确重复的队列/归档副本去重；不同时间、说明或来源证据不能仅因路径相同被覆盖。
        let same = |previous: &Value| previous == &row;
        if let Some(index) = into.iter().position(same) {
            into.remove(index);
        }
        anyhow::ensure!(
            into.len() < MAX_SOURCES,
            "原会话媒体来源已达256条；不丢弃历史或未知证据腾出槽"
        );
        into.push(row);
    }
    anyhow::ensure!(
        serde_json::to_vec(into)?.len() <= MAX_SOURCE_BYTES,
        "媒体来源已达有界字节上限"
    );
    Ok(())
}

fn archive(db: &FsDb, session: &str) -> Result<Vec<Value>> {
    let rows: Vec<Value> = db
        .get_bounded("session_media_sources", session, MAX_SOURCE_BYTES)?
        .unwrap_or_default();
    let mut checked = Vec::new();
    merge(session, &mut checked, rows)?;
    Ok(checked)
}

pub(crate) fn push(
    db: &FsDb,
    session_id: &str,
    session: Option<&Session>,
    kind: &str,
    path: &str,
    caption: &str,
) -> Result<()> {
    let lock = coordination(db)?;
    let guard = lock.lock();
    anyhow::ensure!(
        !guard.closed.contains(session_id),
        "媒体来源提交未知，旧登记入口也不能重放"
    );
    push_with_binding(db, session_id, session, kind, path, caption, None)
}

#[allow(clippy::too_many_arguments)]
fn push_with_binding(
    db: &FsDb,
    session_id: &str,
    session: Option<&Session>,
    kind: &str,
    path: &str,
    caption: &str,
    binding: Option<(
        &crate::store::Store,
        &crate::types::LearningSourceScope,
        &mut BindingCoordination,
    )>,
) -> Result<()> {
    anyhow::ensure!(
        !retired(db, session_id)?,
        "原会话媒体来源已退役；不能在删除后重新登记或恢复旧授权"
    );
    anyhow::ensure!(valid_kind(kind), "媒体来源类型无效");
    anyhow::ensure!(valid_path(path), "媒体来源路径无效");
    anyhow::ensure!(
        caption.len() <= 8192 && !caption.chars().any(char::is_control),
        "媒体说明无效"
    );
    if let Some((store, source, _)) = binding.as_ref() {
        check_frozen_source(
            store,
            session.ok_or_else(|| anyhow::anyhow!("媒体来源缺完整原会话"))?,
            source,
        )?;
    }
    let execution = crate::round_trace::execution_id(session_id);
    let media = match session {
        Some(session) if session.workspace.is_some() => {
            Some(super::inspect(session, execution.clone(), path, kind)?.0)
        }
        _ => None, // 可读旧登记不构成文件归属、执行或发送证明。
    };
    let row = json!({"kind":kind,"path":path,"caption":crate::tools::redact_str(caption),"at":crate::types::now_iso(),
        "sourceSession":session_id,"executionId":execution,"media":media,"deliveryState":"awaiting_user_confirmation"});
    let mut queued: Vec<Value> =
        db.read_lines_complete_bounded("session_outbox", session_id, MAX_SOURCE_BYTES)?;
    anyhow::ensure!(
        queued.len() < MAX_SOURCES,
        "媒体展示队列已达256条；未自动排空或外发"
    );
    queued.push(row.clone());
    anyhow::ensure!(
        serde_json::to_vec(&queued)?.len() <= MAX_SOURCE_BYTES,
        "媒体展示队列超过字节上限"
    );
    let mut archived = archive(db, session_id)?;
    merge(session_id, &mut archived, queued)?;
    if let Some((store, source, guard)) = binding {
        let original = session.ok_or_else(|| anyhow::anyhow!("媒体来源缺完整原会话"))?;
        check_frozen_source(store, original, source)?;
        let mut frozen = bindings(db, session_id)?;
        let key = row_key(&row)?;
        if let Some(previous) = frozen.bindings.get(&key) {
            anyhow::ensure!(
                !previous.invalidated && &previous.scope == source,
                "相同来源行不能移到另一完整身份/私域"
            );
        } else {
            anyhow::ensure!(
                frozen.bindings.len() < MAX_SOURCES,
                "媒体来源绑定保留已满，不丢旧证据腾槽"
            );
            frozen.bindings.insert(
                key,
                SourceBinding {
                    scope: source.clone(),
                    invalidated: false,
                },
            );
        }
        if let Err(error) =
            db.put_durable_checked("session_media_bindings", session_id, &frozen, &|| {
                check_frozen_source(store, original, source)
            })
        {
            if error
                .downcast_ref::<crate::fsdb::DurableWriteRejected>()
                .is_some()
            {
                return Err(error);
            }
            guard.closed.insert(session_id.into());
            anyhow::bail!("媒体来源绑定提交未知，未继续登记，禁止重放");
        }
        check_frozen_source(store, original, source)?;
        if db
            .append_line_durable("session_outbox", session_id, &row)
            .is_err()
        {
            guard.closed.insert(session_id.into());
            anyhow::bail!("媒体来源展示追加未知，保留原绑定和队列，不自动重放");
        }
        check_frozen_source(store, original, source)?;
        return Ok(());
    }
    // The queue remains authoritative until drain durably archives it.
    db.append_line_durable("session_outbox", session_id, &row)
}

pub(crate) fn snapshot(db: &FsDb, session: &str) -> Result<Vec<Value>> {
    let lock = coordination(db)?;
    let _guard = lock.lock();
    snapshot_unlocked(db, session)
}

fn snapshot_unlocked(db: &FsDb, session: &str) -> Result<Vec<Value>> {
    let rows: Vec<Value> =
        db.read_lines_complete_bounded("session_outbox", session, MAX_SOURCE_BYTES)?;
    anyhow::ensure!(rows.len() <= MAX_SOURCES, "媒体展示队列超过条目上限");
    let mut checked = Vec::new();
    merge(session, &mut checked, rows)?;
    Ok(checked)
}

pub(crate) fn retired(db: &FsDb, session: &str) -> Result<bool> {
    Ok(db
        .get_bounded::<bool>("session_media_retired", session, 64)?
        .unwrap_or(false))
}

/// Retire before deleting session/messages. Keep the archived source evidence
/// and delivery/usage journals; deletion never proves a remote action stopped.
pub(crate) fn retire(db: &FsDb, session: &str) -> Result<()> {
    let lock = coordination(db)?;
    let guard = lock.lock();
    anyhow::ensure!(
        !guard.closed.contains(session),
        "媒体来源提交未知，不能消费原队列或删除来源"
    );
    if retired(db, session)? {
        return Ok(());
    }
    drain_unlocked_then(db, session, || {
        db.rewrite_lines::<Value>("session_outbox", session, &[])
    })?;
    db.put_durable("session_media_retired", session, &true)
}

pub(crate) fn drain(db: &FsDb, session: &str) -> Result<Vec<Value>> {
    drain_then(db, session, || {
        db.rewrite_lines::<Value>("session_outbox", session, &[])
    })
}

fn drain_then(
    db: &FsDb,
    session: &str,
    consume: impl FnOnce() -> Result<()>,
) -> Result<Vec<Value>> {
    let lock = coordination(db)?;
    let guard = lock.lock();
    anyhow::ensure!(
        !guard.closed.contains(session),
        "媒体来源提交未知，不能消费原队列或补写来源"
    );
    drain_unlocked_then(db, session, consume)
}

fn drain_unlocked_then(
    db: &FsDb,
    session: &str,
    consume: impl FnOnce() -> Result<()>,
) -> Result<Vec<Value>> {
    let mut rows = snapshot_unlocked(db, session)?;
    let mut archived = archive(db, session)?;
    // A corrupt archive must not become a successful empty event projection.
    if rows.is_empty() {
        return Ok(rows);
    }
    merge(session, &mut archived, rows.clone())?;
    db.put_durable("session_media_sources", session, &archived)?;
    consume()?;
    // Pin the source even for legacy queue entries. A caller must not relabel
    // a child's metadata as its parent's material authorization.
    for row in &mut rows {
        row["sourceSession"] = json!(session);
    }
    Ok(rows)
}

pub(crate) fn inventory(db: &FsDb, session: &str) -> Result<Vec<Value>> {
    let lock = coordination(db)?;
    let _guard = lock.lock();
    inventory_unlocked(db, session)
}

fn inventory_unlocked(db: &FsDb, session: &str) -> Result<Vec<Value>> {
    anyhow::ensure!(
        !retired(db, session)?,
        "原会话媒体来源已退役；历史证据不恢复读取或外发授权"
    );
    let events: Vec<Value> = db.read_lines_complete_bounded("events", session, 16 * 1024 * 1024)?;
    let mut sources = Vec::new();
    for event in events {
        if event["sessionId"].as_str() != Some(session)
            || event["type"].as_str() != Some("event")
            || event.pointer("/payload/sessionId").and_then(Value::as_str) != Some(session)
            || event.pointer("/payload/type").and_then(Value::as_str) != Some("run.finished")
        {
            continue;
        }
        if let Some(rows) = event
            .pointer("/payload/payload/artifacts")
            .and_then(Value::as_array)
        {
            // Old combined parent/child events with no explicit owner cannot
            // prove original-session provenance. Never infer it from a path.
            merge(
                session,
                &mut sources,
                rows.iter()
                    .filter(|row| row["sourceSession"].as_str() == Some(session))
                    .cloned(),
            )?;
        }
    }
    let archived = archive(db, session)?;
    merge(session, &mut sources, archived)?;
    merge(session, &mut sources, snapshot_unlocked(db, session)?)?;
    Ok(sources)
}
