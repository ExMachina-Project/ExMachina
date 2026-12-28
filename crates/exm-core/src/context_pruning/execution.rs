//! 每个运行循环独立的模型可见目录。子执行重新建scope，不继承父/同档案实例材料。
use super::{Catalog, ProjectionStore, Proposal};
use crate::store::Store;
use anyhow::{ensure, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::{future::Future, sync::Arc};

#[derive(Clone)]
struct View {
    agent: String,
    session: String,
    trace: String,
    catalog: Option<Arc<(Catalog, String)>>,
    manual_summary: bool,
}
tokio::task_local! { static EXECUTION_VIEW: Arc<Mutex<View>>; }
pub(crate) async fn scope<F: Future>(
    agent: &str,
    session: &str,
    trace: &str,
    future: F,
) -> F::Output {
    EXECUTION_VIEW
        .scope(
            Arc::new(Mutex::new(View {
                agent: agent.into(),
                session: session.into(),
                trace: trace.into(),
                catalog: None,
                manual_summary: false,
            })),
            future,
        )
        .await
}

// 只通知本次执行，不能把子任务的摘要带回父任务。下一次组装仍从存储核验版本。
pub(crate) fn note_manual_summary(agent: &str, session: &str) {
    let _ = EXECUTION_VIEW.try_with(|view| {
        let mut view = view.lock();
        if view.agent == agent && view.session == session && view.trace == session {
            view.manual_summary = true;
        }
    });
}

pub(crate) fn take_manual_summary(session: &str) -> bool {
    EXECUTION_VIEW
        .try_with(|view| {
            let mut view = view.lock();
            view.session == session && std::mem::take(&mut view.manual_summary)
        })
        .unwrap_or(false)
}
pub(crate) fn remember(agent: &str, catalog: Catalog, source_version: String) {
    let _ = EXECUTION_VIEW.try_with(|view| {
        let mut view = view.lock();
        if view.agent == agent && view.session == catalog.session {
            view.catalog = Some(Arc::new((catalog, source_version)));
        }
    });
}
pub(crate) fn source_scope(agent: &str, session: &str) -> Result<String> {
    let trace = EXECUTION_VIEW
        .try_with(|view| {
            let view = view.lock();
            (view.agent == agent && view.session == session).then(|| view.trace.clone())
        })
        .ok()
        .flatten();
    super::digest(&(session, agent, trace))
}
pub(crate) fn active_trace(session: &str) -> Option<String> {
    EXECUTION_VIEW
        .try_with(|view| {
            let view = view.lock();
            (view.session == session).then(|| view.trace.clone())
        })
        .ok()
        .flatten()
}
pub(crate) fn tool(
    store: &Store,
    agent: &str,
    session: &str,
    name: &str,
    args: &Value,
) -> Result<Value> {
    let view = EXECUTION_VIEW
        .try_with(|view| view.lock().clone())
        .ok()
        .context("当前执行尚无获准片段视图；不能读其他执行或任意路径")?;
    ensure!(
        view.agent == agent && view.trace == session,
        "片段工具不是原执行主体"
    );
    let (catalog, source_version) = view.catalog.as_deref().context("本执行尚未形成请求视图")?;
    ensure!(catalog.session == view.session, "片段目录不是原执行会话");
    let current = || -> Result<()> {
        ensure!(
            super::request::source_version(store, &catalog.session)? == *source_version,
            "原执行的历史或来源已变化，请重新组装请求"
        );
        Ok(())
    };
    current()?;
    let object = args.as_object().context("片段工具参数必须为对象")?;
    let service = ProjectionStore::open(store)?;
    let state = service.read(&catalog.session)?;
    if name == "context_view" {
        ensure!(
            object
                .keys()
                .all(|key| matches!(key.as_str(), "fragmentId")),
            "不能指定session/path/其他来源"
        );
        if let Some(id) = object.get("fragmentId") {
            let id = id.as_str().context("fragmentId类型错误")?;
            let fragment = catalog
                .fragments
                .iter()
                .find(|fragment| fragment.info.fragment_id == id)
                .context("片段不在本执行可见目录")?;
            ensure!(
                fragment.info.chars <= 32_768,
                "展开片段超过工具返回上限；使用已持有上下文，不截短原文"
            );
            return Ok(
                json!({"revision":state.revision,"source":fragment.info,"messages":fragment.messages,"state":state.fragment(id)}),
            );
        }
        return Ok(
            json!({"revision":state.revision,"fragmentCount":catalog.fragments.len(),"fragments":catalog.fragments.iter().rev().take(128).map(|fragment|
            json!({"source":fragment.info,"state":state.fragment(&fragment.info.fragment_id)})).collect::<Vec<_>>(),"listBound":128}),
        );
    }
    ensure!(
        name == "context_prune"
            && object
                .keys()
                .all(|key| matches!(key.as_str(), "expectedRevision" | "proposals")),
        "不是受限片段提议，或含其他session/path"
    );
    let expected = object
        .get("expectedRevision")
        .and_then(Value::as_u64)
        .context("缺少expectedRevision")?;
    let proposals: Vec<Proposal> =
        serde_json::from_value(object.get("proposals").context("缺少proposals")?.clone())?;
    let validate = || -> Result<()> {
        current()?;
        let version = super::digest(&super::ProtectionSnapshot::read(store, &catalog.session))?;
        ensure!(
            catalog
                .fragments
                .iter()
                .all(|fragment| fragment.info.protection_version.as_ref() == Some(&version)),
            "宿主保护集合已变化，旧执行视图不能提交片段候选"
        );
        if let Some(peer) = crate::peer::current() {
            peer.check()?;
        }
        Ok(())
    };
    let target = if crate::peer::current().is_none() {
        Some(store.summary_input(&catalog.session)?.2)
    } else {
        None
    };
    let publication = target.as_ref().map(|target| super::ProjectionPublication {
        store,
        target,
        current: &validate,
    });
    let state = service.apply_candidate(catalog, expected, &proposals, publication, &validate)?;
    Ok(
        json!({"revision":state.revision,"acceptedProposals":proposals.len(),"originalHistoryChanged":false}),
    )
}
