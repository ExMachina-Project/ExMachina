//! 持久化工具动作边界：回执未知的写动作只能核验，不能靠重放补回执。

use crate::fsdb::FsDb;
use crate::store::Store;
use crate::types::{new_id, now_iso, ToolName};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const MAX_ACTIONS_PER_SESSION: usize = 2000;
const VERIFY_ACTION: &str =
    "先只读查询保留证据及外部目标状态；由用户核验后明确决定后续动作，不自动重放。";

/// 由调度器绑定，不能由模型工具参数提供；并发节点各自持有一份。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeActionBinding {
    pub session_id: String,
    pub execution_id: String,
    pub graph_id: String,
    pub node_id: String,
}

tokio::task_local! {
    pub(crate) static CURRENT_NODE: NodeActionBinding;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionEffect {
    ReadOnly,
    MayWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionState {
    Started,
    Returned,
    Interrupted,
}

/// 只保存关联与宿主观察，不保存可回放的参数或自报的幂等保证。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolActionRecord {
    pub id: String,
    pub session_id: String,
    pub evidence_session_id: String,
    pub execution_id: String,
    pub node: Option<NodeActionBinding>,
    pub call_id: String,
    pub tool: String,
    pub effect: ActionEffect,
    pub state: ActionState,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub receipt_recorded_at: Option<String>,
    pub result_ok: Option<bool>,
    pub requires_verification: bool,
    pub verification_action: Option<String>,
}

impl ToolActionRecord {
    fn interrupt(&mut self) {
        self.state = ActionState::Interrupted;
        self.finished_at = Some(now_iso());
        self.receipt_recorded_at = None;
        self.result_ok = None;
        self.requires_verification = self.effect == ActionEffect::MayWrite;
        self.verification_action = self.requires_verification.then(|| VERIFY_ACTION.into());
    }
}

/// 只有明确观察操作才标只读；终端命令、未知扩展和 JS 不靠字符串猜测效果。
pub(crate) fn action_effect(name: &str, args: &serde_json::Value) -> ActionEffect {
    let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("");
    let read_only = match ToolName::parse(name) {
        Some(
            ToolName::Read
            | ToolName::Grep
            | ToolName::Glob
            | ToolName::WebSearch
            | ToolName::WebFetch
            | ToolName::MemoryRead
            | ToolName::KnowledgeRead
            | ToolName::MetaObserve
            | ToolName::ContextView,
        ) => true,
        Some(ToolName::Filesystem) => op == "list",
        Some(ToolName::Terminal) => matches!(op, "poll" | "list"),
        Some(ToolName::Browser) => {
            matches!(op, "text" | "observe" | "locate" | "tabs" | "wait")
                || (matches!(op, "download" | "dialog")
                    && args.get("action").and_then(|v| v.as_str()) == Some("list"))
        }
        Some(ToolName::Git) => matches!(
            args.get("action").and_then(|v| v.as_str()),
            Some("status" | "diff" | "log" | "show" | "branch")
        ),
        Some(ToolName::Sessions) => matches!(op, "" | "list" | "search" | "history"),
        Some(ToolName::Spawn) => matches!(op, "status" | "list"),
        _ => false,
    };
    if read_only {
        ActionEffect::ReadOnly
    } else {
        ActionEffect::MayWrite
    }
}

#[derive(Serialize, Deserialize)]
struct Journal {
    session_id: String,
    records: Vec<ToolActionRecord>,
}

fn read_journal(db: &FsDb, session_id: &str) -> anyhow::Result<Journal> {
    let journal: Journal = db
        .get("execution_actions", session_id)?
        .unwrap_or_else(|| Journal {
            session_id: session_id.into(),
            records: Vec::new(),
        });
    validate_journal(&journal, session_id)?;
    Ok(journal)
}

fn validate_journal(journal: &Journal, session_id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(journal.session_id == session_id, "动作记录会话归属不匹配");
    anyhow::ensure!(
        journal.records.len() <= MAX_ACTIONS_PER_SESSION
            && journal.records.iter().all(|r| r.session_id == session_id
                && r.node.as_ref().is_none_or(
                    |node| node.session_id == session_id && node.execution_id == r.execution_id
                ))
            && journal
                .records
                .iter()
                .map(|r| &r.id)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == journal.records.len(),
        "动作记录归属无效"
    );
    Ok(())
}

pub(crate) fn read(db: &FsDb, session_id: &str) -> anyhow::Result<Vec<ToolActionRecord>> {
    Ok(read_journal(db, session_id)?.records)
}

/// 只用于有界保护证明；不改变既有动作日志的写入、恢复和保留策略。
pub(crate) fn read_bounded(db: &FsDb, session_id: &str) -> anyhow::Result<Vec<ToolActionRecord>> {
    let journal = db
        .get_bounded::<Journal>("execution_actions", session_id, 8 * 1024 * 1024)?
        .unwrap_or_else(|| Journal {
            session_id: session_id.into(),
            records: Vec::new(),
        });
    validate_journal(&journal, session_id)?;
    Ok(journal.records)
}

pub(crate) fn write(db: &FsDb, record: &ToolActionRecord, insert: bool) -> anyhow::Result<()> {
    let mut journal = read_journal(db, &record.session_id)?;
    if insert {
        while journal.records.len() >= MAX_ACTIONS_PER_SESSION {
            anyhow::ensure!(
                crate::peer::current().is_none(),
                "平级根证据达到会话保留上限；禁止裁掉旧失败/验收依据，须显式创建新会话"
            );
            let Some(index) = journal
                .records
                .iter()
                .position(|old| old.state != ActionState::Started && !old.requires_verification)
            else {
                anyhow::bail!("未核验动作记录达到上限；拒绝执行新动作");
            };
            journal.records.remove(index);
        }
        anyhow::ensure!(
            !journal.records.iter().any(|r| r.id == record.id),
            "动作标识重复"
        );
        journal.records.push(record.clone());
    } else {
        let old = journal
            .records
            .iter_mut()
            .find(|r| r.id == record.id)
            .ok_or_else(|| anyhow::anyhow!("动作开始边界不存在"))?;
        anyhow::ensure!(
            old.node == record.node
                && old.execution_id == record.execution_id
                && old.evidence_session_id == record.evidence_session_id
                && old.call_id == record.call_id
                && old.tool == record.tool
                && old.effect == record.effect,
            "动作回执归属不匹配"
        );
        *old = record.clone();
    }
    if crate::peer::current().is_some() || (record.tool == "terminal" && cfg!(unix)) {
        db.put_durable("execution_actions", &record.session_id, &journal)
    } else {
        db.put("execution_actions", &record.session_id, &journal)
    }
}

pub(crate) fn recover(db: &FsDb, session_id: &str) -> anyhow::Result<Vec<ToolActionRecord>> {
    let mut journal = read_journal(db, session_id)?;
    let mut changed = false;
    for record in &mut journal.records {
        if record.state == ActionState::Started {
            record.interrupt();
            changed = true;
        }
    }
    if changed {
        db.put("execution_actions", session_id, &journal)?;
    }
    Ok(journal.records)
}

/// Return DAG nodes whose interrupted write effects require verification.
/// Both the session and graph identity are checked; short node IDs alone are
/// never sufficient to block or resume work.
pub(crate) fn nodes_requiring_verification(
    session_id: &str,
    graph_id: &str,
    records: &[ToolActionRecord],
) -> std::collections::HashSet<String> {
    records
        .iter()
        .filter(|record| {
            record.session_id == session_id
                && record.effect == ActionEffect::MayWrite
                && record.requires_verification
        })
        .filter_map(|record| record.node.as_ref())
        .filter(|node| node.session_id == session_id && node.graph_id == graph_id)
        .map(|node| node.node_id.clone())
        .collect()
}

/// 开始边界必须先落盘；future 丢弃/panic 只记录中断，从不代为执行。
pub(crate) struct ActionGuard {
    store: Arc<Store>,
    record: ToolActionRecord,
    finished: bool,
}

impl ActionGuard {
    #[cfg(test)]
    pub(crate) fn begin(
        store: Arc<Store>,
        session_id: &str,
        call_id: &str,
        name: &str,
        effect: ActionEffect,
    ) -> anyhow::Result<Self> {
        Self::begin_rooted(store, session_id, call_id, name, effect, None)
    }

    /// 仅由宿主ToolGateway传递已冻结的同根预算归属；不是工具参数或可重放凭据。
    pub(crate) fn begin_rooted(
        store: Arc<Store>,
        session_id: &str,
        call_id: &str,
        name: &str,
        effect: ActionEffect,
        root: Option<(String, String)>,
    ) -> anyhow::Result<Self> {
        let node = CURRENT_NODE.try_with(Clone::clone).ok();
        if let (Some(node), Some((owner, execution))) = (&node, &root) {
            anyhow::ensure!(
                &node.session_id == owner && &node.execution_id == execution,
                "动作根与原宿主节点归属冲突，未执行"
            );
        }
        if let Some((owner, execution)) = &root {
            anyhow::ensure!(
                !owner.trim().is_empty()
                    && !execution.trim().is_empty()
                    && owner.len() <= 256
                    && execution.len() <= 256,
                "宿主动作根身份无效，未执行"
            );
            if owner != session_id {
                let parent = store
                    .get_session(owner)?
                    .ok_or_else(|| anyhow::anyhow!("动作原根不存在"))?;
                let mut child = store
                    .get_session(session_id)?
                    .ok_or_else(|| anyhow::anyhow!("动作原证据会话不存在"))?;
                store.check_learning_session(&parent)?;
                let mut visited = std::collections::BTreeSet::new();
                while child.id != *owner {
                    store.check_learning_session(&child)?;
                    anyhow::ensure!(
                        visited.len() < 32
                            && visited.insert(child.id.clone())
                            && child.parent_upto.is_none()
                            && child.collaboration_id == parent.collaboration_id
                            && child.workspace == parent.workspace
                            && child.group_id == parent.group_id
                            && child.group_type == parent.group_type,
                        "动作证据链不属于宿主冻结根；不借独立fork、循环或另一项目接管"
                    );
                    let next = child
                        .parent_session
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("证据会话没有原执行祖先"))?;
                    child = store
                        .get_session(next)?
                        .ok_or_else(|| anyhow::anyhow!("动作原证据祖先已删除"))?;
                }
            }
        }
        let owner = root
            .as_ref()
            .map(|(owner, _)| owner.as_str())
            .or_else(|| node.as_ref().map(|b| b.session_id.as_str()))
            .unwrap_or(session_id);
        let execution_id = root
            .as_ref()
            .map(|(_, execution)| execution.clone())
            .or_else(|| node.as_ref().map(|b| b.execution_id.clone()))
            .or_else(|| crate::round_trace::execution_id(session_id))
            .unwrap_or_else(|| format!("exec-{}", new_id()));
        let record = ToolActionRecord {
            id: format!("action-{}", new_id()),
            session_id: owner.into(),
            evidence_session_id: session_id.into(),
            execution_id,
            node,
            call_id: call_id.into(),
            tool: name.into(),
            effect,
            state: ActionState::Started,
            started_at: now_iso(),
            finished_at: None,
            receipt_recorded_at: None,
            result_ok: None,
            // In-flight is not yet a user verification request. Recovery or
            // an uncertain returned result flips this to true.
            requires_verification: false,
            verification_action: None,
        };
        store.insert_tool_action(&record)?;
        Ok(Self {
            store,
            record,
            finished: false,
        })
    }

    pub(crate) fn finish(&mut self, ok: bool) -> anyhow::Result<()> {
        self.record.state = ActionState::Returned;
        self.record.finished_at = Some(now_iso());
        self.record.receipt_recorded_at = self.record.finished_at.clone();
        self.record.result_ok = Some(ok);
        self.record.requires_verification = !ok && self.record.effect == ActionEffect::MayWrite;
        self.record.verification_action = self
            .record
            .requires_verification
            .then(|| VERIFY_ACTION.into());
        self.store.update_tool_action(&self.record).map_err(|e| {
            anyhow::anyhow!(
                "动作 {} 已进入执行但回执保存失败，需用户核验，禁止自动重放：{e}",
                self.record.id
            )
        })?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for ActionGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.record.interrupt();
            if let Err(e) = self.store.update_tool_action(&self.record) {
                eprintln!(
                    "[action] 中断边界保存失败：{}",
                    crate::tools::redact_str(&e.to_string())
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rooted_actions_follow_bounded_real_ancestry_without_treating_afork_as_delegation() {
        let path = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("action-delegation-{}", new_id()));
        let store = Arc::new(Store::open(&path).unwrap());
        let root = store.create_session("root", "fixture").unwrap();
        let child = store.create_child_session(&root.id, "child").unwrap();
        let grandchild = store.create_child_session(&child.id, "grandchild").unwrap();
        let mut action = ActionGuard::begin_rooted(
            store.clone(),
            &grandchild.id,
            "nested-read",
            "read",
            ActionEffect::ReadOnly,
            Some((root.id.clone(), "frozen-original-execution".into())),
        )
        .unwrap();
        action.finish(true).unwrap();
        let saved = store.bounded_tool_actions(&root.id).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].evidence_session_id, grandchild.id);
        assert!(saved[0].node.is_none());
        let mut fork = child.clone();
        fork.parent_upto = Some(1);
        store.insert_session(&fork).unwrap();
        assert!(ActionGuard::begin_rooted(
            store.clone(),
            &grandchild.id,
            "nested-fork-denied",
            "read",
            ActionEffect::ReadOnly,
            Some((root.id.clone(), "frozen-original-execution".into()))
        )
        .is_err());
        assert_eq!(store.bounded_tool_actions(&root.id).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(path);
    }

    #[test]
    fn started_action_reopens_as_unknown_without_replay() {
        let root = std::env::temp_dir().join(format!("exm-action-{}", new_id()));
        let store = Store::open(&root).unwrap();
        let session = "action-recovery-session";
        let record = ToolActionRecord {
            id: format!("action-{}", new_id()),
            session_id: session.into(),
            evidence_session_id: session.into(),
            execution_id: format!("exec-{}", new_id()),
            node: None,
            call_id: "call-1".into(),
            tool: "filesystem".into(),
            effect: ActionEffect::MayWrite,
            state: ActionState::Started,
            started_at: now_iso(),
            finished_at: None,
            receipt_recorded_at: None,
            result_ok: None,
            requires_verification: false,
            verification_action: None,
        };
        store.insert_tool_action(&record).unwrap();
        drop(store);

        let reopened = Store::open(&root).unwrap();
        let records = reopened.recover_tool_actions(session).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].state, ActionState::Interrupted);
        assert!(records[0].requires_verification);
        assert!(records[0].receipt_recorded_at.is_none());
        assert!(records[0]
            .verification_action
            .as_deref()
            .unwrap_or_default()
            .contains("不自动重放"));
        assert!(reopened
            .list_tool_actions(session)
            .unwrap()
            .iter()
            .all(|record| record.state == ActionState::Interrupted));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn returned_action_has_receipt_but_external_effect_stays_possible() {
        let root = std::env::temp_dir().join(format!("exm-action-receipt-{}", new_id()));
        let store = Arc::new(Store::open(&root).unwrap());
        let mut guard = ActionGuard::begin(
            store.clone(),
            "action-receipt-session",
            "call-2",
            "terminal",
            ActionEffect::MayWrite,
        )
        .unwrap();
        guard.finish(true).unwrap();
        let record = store
            .list_tool_actions("action-receipt-session")
            .unwrap()
            .remove(0);
        assert_eq!(record.state, ActionState::Returned);
        assert!(record.receipt_recorded_at.is_some());
        assert!(!record.requires_verification);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn action_list_does_not_mark_alive_action_interrupted() {
        let root = std::env::temp_dir().join(format!("exm-action-live-{}", new_id()));
        let store = Arc::new(Store::open(&root).unwrap());
        let _guard = ActionGuard::begin(
            store.clone(),
            "action-live-session",
            "call-live",
            "terminal",
            ActionEffect::MayWrite,
        )
        .unwrap();
        let listed = store.list_tool_actions("action-live-session").unwrap();
        assert_eq!(listed[0].state, ActionState::Started);
        assert!(!listed[0].requires_verification);
        drop(_guard);
        let after_drop = store.list_tool_actions("action-live-session").unwrap();
        assert_eq!(after_drop[0].state, ActionState::Interrupted);
        assert!(after_drop[0].requires_verification);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn verification_gate_is_scoped_to_the_exact_graph_and_node() {
        let root = std::env::temp_dir().join(format!("exm-action-scope-{}", new_id()));
        let store = Arc::new(Store::open(&root).unwrap());
        let node = NodeActionBinding {
            session_id: "session-a".into(),
            execution_id: "exec-a".into(),
            graph_id: "graph-a".into(),
            node_id: "T1".into(),
        };
        CURRENT_NODE
            .scope(node, async {
                let mut guard = ActionGuard::begin(
                    store.clone(),
                    "session-a",
                    "call-write",
                    "filesystem",
                    ActionEffect::MayWrite,
                )
                .unwrap();
                // Persist a crash-state marker as if the tool had crossed its boundary.
                guard.record.requires_verification = true;
                guard.record.state = ActionState::Interrupted;
                guard.record.verification_action = Some(VERIFY_ACTION.into());
                store.update_tool_action(&guard.record).unwrap();
                guard.finished = true;
            })
            .await;
        let records = store.list_tool_actions("session-a").unwrap();
        assert_eq!(
            nodes_requiring_verification("session-a", "graph-a", &records),
            ["T1".to_string()].into_iter().collect()
        );
        assert!(nodes_requiring_verification("session-b", "graph-a", &records).is_empty());
        assert!(nodes_requiring_verification("session-a", "graph-b", &records).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_only_action_can_be_recovered_without_verification_gate() {
        let root = std::env::temp_dir().join(format!("exm-action-read-{}", new_id()));
        let store = Store::open(&root).unwrap();
        let session = "action-read-session";
        let record = ToolActionRecord {
            id: format!("action-{}", new_id()),
            session_id: session.into(),
            evidence_session_id: session.into(),
            execution_id: "exec-node".into(),
            node: Some(NodeActionBinding {
                session_id: session.into(),
                execution_id: "exec-node".into(),
                graph_id: "graph-read".into(),
                node_id: "T1".into(),
            }),
            call_id: "call-read".into(),
            tool: "read".into(),
            effect: ActionEffect::ReadOnly,
            state: ActionState::Started,
            started_at: now_iso(),
            finished_at: None,
            receipt_recorded_at: None,
            result_ok: None,
            requires_verification: false,
            verification_action: None,
        };
        store.insert_tool_action(&record).unwrap();
        let recovered = store.recover_tool_actions(session).unwrap();
        assert_eq!(recovered[0].state, ActionState::Interrupted);
        assert!(!recovered[0].requires_verification);
        assert!(nodes_requiring_verification(session, "graph-read", &recovered).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
