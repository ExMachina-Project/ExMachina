//! 保护来自宿主状态，不接受模型声明“已验收/审批结束”。读取不完整时保护全部。
use super::{digest, Catalog};
use crate::{
    fsdb::FsDb,
    store::{SpawnExecutionRecord, Store, TerminalJobRecord},
    types::ApprovalRequest,
};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Serialize)]
pub(crate) struct ProtectionSnapshot {
    references: BTreeMap<String, String>,
    read_only_receipts: BTreeMap<String, String>,
    unconfirmed: bool,
    authority_versions: BTreeMap<String, String>,
    #[serde(skip)]
    pub(super) instruction_stamp: Option<String>,
}
impl ProtectionSnapshot {
    pub(crate) fn read(store: &Store, session: &str) -> Self {
        let mut snapshot = Self::default();
        if snapshot.collect(store, session).is_err() {
            snapshot.unconfirmed = true;
        }
        snapshot
    }
    fn collect(&mut self, store: &Store, session: &str) -> Result<()> {
        let trace = super::execution::active_trace(session).unwrap_or_else(|| session.into());
        let owner = crate::peer::current()
            .map(|context| context.root_session)
            .or_else(|| {
                crate::execution_actions::CURRENT_NODE
                    .try_with(|node| node.session_id.clone())
                    .ok()
            })
            .unwrap_or_else(|| session.into());
        let db = FsDb::open(store.root())?;
        if let Some((version, stamp, references)) =
            crate::instruction_memory::service::protection_version(store, session)?
        {
            self.instruction_stamp = Some(stamp);
            self.authority_versions
                .insert("instruction_memory".into(), version);
            for reference in references {
                self.references
                    .insert(reference, "instruction_memory".into());
            }
        }
        let mut seen = BTreeSet::new();
        for action in crate::execution_actions::read_bounded(&db, &owner)? {
            if action.evidence_session_id != trace
                || matches!(action.tool.as_str(), "context_view" | "context_prune")
            {
                continue;
            }
            if !seen.insert(action.call_id.clone()) {
                self.read_only_receipts.remove(&action.call_id);
                self.references
                    .insert(action.call_id, "ambiguous_tool_receipt".into());
                continue;
            }
            if action.effect == crate::execution_actions::ActionEffect::ReadOnly
                && action.state == crate::execution_actions::ActionState::Returned
                && action.result_ok == Some(true)
                && action.receipt_recorded_at.is_some()
                && !action.requires_verification
            {
                self.read_only_receipts.insert(action.call_id, action.tool);
            } else {
                self.references
                    .insert(action.call_id, "write_or_unknown_effect".into());
            }
        }
        let subjects = BTreeSet::from([session.to_string(), trace.clone()]);
        for subject in &subjects {
            let items = crate::todo::list_items(subject);
            self.authority_versions
                .insert(format!("todo:{subject}"), digest(&items)?);
            for item in items {
                if item.status != "done" {
                    self.references.insert(item.id, "unresolved_task".into());
                }
            }
        }
        if let Some(context) = crate::peer::current() {
            let run = context
                .service
                .read(&context.root_session, &context.run_id)?;
            self.authority_versions
                .insert("peer_tasks".into(), digest(&run.tasks)?);
            for task in run.tasks.values() {
                if !task.user_accepted || task.status != crate::peer::PeerTaskStatus::Done {
                    self.references
                        .insert(task.id.clone(), "pending_peer_acceptance".into());
                    for evidence in &task.evidence {
                        self.references
                            .insert(evidence.clone(), "pending_peer_acceptance".into());
                    }
                }
            }
        }
        for (key, approval) in db.list_strict_bounded::<ApprovalRequest>(
            "approvals",
            4 * 1024 * 1024,
            4096,
            16 * 1024 * 1024,
        )? {
            ensure!(key == approval.id, "审批来源键/身份不符");
            if (approval.session_id == session || approval.session_id == trace)
                && !matches!(approval.status.as_str(), "denied" | "executed" | "failed")
            {
                self.references
                    .insert(approval.id, "pending_approval".into());
            }
        }
        for (key, job) in db.list_strict_bounded::<TerminalJobRecord>(
            "terminal_jobs",
            4 * 1024 * 1024,
            4096,
            16 * 1024 * 1024,
        )? {
            ensure!(key == job.id, "后台资源来源键/身份不符");
            if (job.session_id == session || job.session_id == trace)
                && (job.receipt_recorded_at_ms.is_none()
                    || job.effect_state == "unknown"
                    || job.status == "running")
            {
                self.references
                    .insert(job.id, "background_or_unknown_effect".into());
            }
        }
        for (key, spawn) in db.list_strict_bounded::<SpawnExecutionRecord>(
            "spawn_executions",
            4 * 1024 * 1024,
            4096,
            16 * 1024 * 1024,
        )? {
            ensure!(key == spawn.spawn_id, "子执行来源键/身份不符");
            if (spawn.parent_session_id == session || spawn.parent_session_id == trace)
                && spawn.status != "done"
            {
                self.references
                    .insert(spawn.spawn_id, "pending_child_acceptance".into());
                self.references
                    .insert(spawn.child_session_id, "pending_child_acceptance".into());
            }
        }
        // 必需证据引用保留，不以某个动作的成功文案代替用户验收。
        for subject in subjects {
            for item in db.read_lines_complete_bounded::<serde_json::Value>(
                "evidence",
                &subject,
                4 * 1024 * 1024,
            )? {
                ensure!(
                    item.get("sessionId").and_then(serde_json::Value::as_str)
                        == Some(subject.as_str()),
                    "证据来源会话不符"
                );
                collect_references(&item, &mut self.references);
            }
        }
        Ok(())
    }
    pub(crate) fn apply(&self, catalog: &mut Catalog) -> Result<()> {
        let version = digest(self)?;
        for fragment in &mut catalog.fragments {
            if fragment.messages.is_empty()
                && fragment.info.protection_version.as_ref() != Some(&version)
            {
                // 元信息查询不展开敏感正文；旧快照不能证明新资源引用不在正文中。
                fragment
                    .info
                    .protection
                    .push("host_protection_unconfirmed".into());
            }
            fragment.info.protection_version = Some(version.clone());
            if self.unconfirmed {
                fragment
                    .info
                    .protection
                    .push("host_protection_unconfirmed".into());
            }
            if fragment.info.tool_envelope
                && fragment.messages.first().is_some_and(|message| {
                    message
                        .tool_calls
                        .iter()
                        .any(|call| self.read_only_receipts.get(&call.id) != Some(&call.name))
                })
            {
                fragment
                    .info
                    .protection
                    .push("readonly_receipt_not_proven".into());
            }
            for (id, reason) in &self.references {
                if fragment.info.source_ref == *id
                    || fragment.messages.iter().any(|message| {
                        message.content.contains(id)
                            || message.tool_calls.iter().any(|call| {
                                call.id == *id || call.arguments.to_string().contains(id)
                            })
                    })
                {
                    fragment.info.task_refs.push(id.clone());
                    fragment.info.protection.push(reason.clone());
                }
            }
            fragment.info.task_refs.sort();
            fragment.info.task_refs.dedup();
            fragment.info.protection.sort();
            fragment.info.protection.dedup();
        }
        Ok(())
    }
}
fn collect_references(value: &serde_json::Value, references: &mut BTreeMap<String, String>) {
    match value {
        serde_json::Value::Object(object) => {
            for (key, value) in object {
                if matches!(
                    key.as_str(),
                    "id" | "callId"
                        | "call_id"
                        | "taskId"
                        | "task_id"
                        | "jobId"
                        | "job_id"
                        | "artifactId"
                ) {
                    if let Some(id) = value.as_str().filter(|id| !id.is_empty()) {
                        references.insert(id.into(), "required_evidence".into());
                    }
                }
                collect_references(value, references);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                collect_references(value, references);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
