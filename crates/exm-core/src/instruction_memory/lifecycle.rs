//! 任务终态来自宿主验收，不来自模型、usage或run.finished。独立分支不追随父根未来验收。
use super::*;
use crate::{
    context_pruning::{digest, reference},
    peer::PeerStore,
    store::Store,
};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const ACCEPTED: &str = "task-accepted:";
#[derive(Clone, Serialize)]
pub(crate) struct Completion {
    pub actor: String,
    pub instruction_revision: u64,
    pub version: String,
}
pub(crate) type Completions = BTreeMap<String, Option<Completion>>;

fn peer_ref(task: &str) -> Result<Option<(&str, &str)>> {
    let Some(rest) = task.strip_prefix("peer:") else {
        return Ok(None);
    };
    let (run, task) = rest
        .split_once(':')
        .context("平级任务指令引用须为peer:<runId>:<taskId>")?;
    reference(run)?;
    reference(task)?;
    ensure!(
        !task.contains(':') && !run.contains(':'),
        "平级任务指令引用不明确"
    );
    Ok(Some((run, task)))
}

pub(crate) fn observe(store: &Store, state: &InstructionState) -> Result<Completions> {
    let mut refs = BTreeSet::new();
    for entry in state.entries.values().filter(|entry| {
        matches!(
            entry.status,
            InstructionStatus::Active | InstructionStatus::Clarification
        ) || (entry.status == InstructionStatus::Completed
            && entry
                .evidence
                .iter()
                .any(|evidence| evidence.starts_with(ACCEPTED)))
    }) {
        if let InstructionScope::Task { task_ref } = &entry.scope {
            refs.insert(task_ref.clone());
        }
    }
    let mut result = BTreeMap::new();
    for task_ref in refs {
        let Some((run, task)) = peer_ref(&task_ref)? else {
            continue;
        };
        let completion =
            PeerStore::instruction_acceptance(store, &state.session_id, &state.project, run, task)?
                .map(|(receipt, version)| Completion {
                    actor: receipt.actor,
                    instruction_revision: receipt.instruction_revision,
                    version,
                });
        result.insert(task_ref, completion);
    }
    Ok(result)
}
pub(crate) fn version(store: &Store, state: &InstructionState) -> Result<String> {
    let completions = observe(store, state)?;
    // observe与指令CAS之间不跨域持锁。任何较旧验收导致的完成必须在投影/发送前再核对，
    // 不能把旧完成状态与新“无验收”指纹拼成一个看似有效、实际缺约束的请求。
    for entry in state.entries.values().filter(|entry| {
        entry.status == InstructionStatus::Completed
            && entry
                .evidence
                .iter()
                .any(|evidence| evidence.starts_with(ACCEPTED))
    }) {
        let InstructionScope::Task { task_ref } = &entry.scope else {
            anyhow::bail!("会话级指令不能由任务验收归档");
        };
        let proof = completions
            .get(task_ref)
            .and_then(Option::as_ref)
            .context("任务验收已撤回，请在新安全检查点恢复待澄清要求")?;
        ensure!(
            entry.actor == proof.actor
                && entry
                    .evidence
                    .iter()
                    .any(|evidence| evidence == &format!("{ACCEPTED}{}", proof.version)),
            "任务完成证据已变化，未发送缺约束请求"
        );
    }
    digest(&completions)
}

pub(crate) fn synchronize(store: &Store, session: &str) -> Result<()> {
    let service = InstructionStore::open(store)?;
    let mode = service.mode()?;
    if !mode.enabled {
        return Ok(());
    }
    let (state, _) = service::snapshot(store, session)?;
    if state.closed || state.generation != mode.generation {
        return Ok(());
    }
    let completions = observe(store, &state)?;
    if !completions.is_empty() {
        service.synchronize_tasks(&state, &completions)?;
    }
    Ok(())
}

/// 旧根的验收/异议不应改变独立fork，也不能把分支时点之后的父验收读进来。
pub(crate) fn freeze_fork(
    state: &mut InstructionState,
    source: &str,
    target: &str,
    checkpoint: Option<&str>,
) -> Result<()> {
    let mut refs = BTreeSet::from([state.task_ref.clone()]);
    refs.extend(state.inputs.values().map(|input| input.task_ref.clone()));
    for entry in state.entries.values() {
        if let InstructionScope::Task { task_ref } = &entry.scope {
            refs.insert(task_ref.clone());
        }
    }
    let frozen: BTreeMap<_, _> = refs
        .into_iter()
        .filter(|task| task.starts_with("peer:"))
        .map(|task| {
            Ok((
                task.clone(),
                format!("fork-{}", digest(&(source, target, checkpoint, &task))?),
            ))
        })
        .collect::<Result<_>>()?;
    if let Some(task) = frozen.get(&state.task_ref) {
        state.task_ref = task.clone();
    }
    for input in state.inputs.values_mut() {
        if let Some(task) = frozen.get(&input.task_ref) {
            input.task_ref = task.clone();
        }
    }
    for entry in state.entries.values_mut() {
        if let InstructionScope::Task { task_ref } = &mut entry.scope {
            if let Some(task) = frozen.get(task_ref) {
                *task_ref = task.clone();
            }
        }
        for evidence in &mut entry.evidence {
            if let Some(version) = evidence.strip_prefix(ACCEPTED) {
                *evidence = format!("checkpoint-accepted:{version}");
            }
        }
    }
    Ok(())
}
