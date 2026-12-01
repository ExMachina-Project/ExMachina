//! 任务 DAG 与调度器 —— docs/01 §2.2
//! 图状态单线程维护（无锁），子个体执行在 tokio 并发池中；集群演进时状态机外化为存储。

use crate::types::*;
use futures_util::{future::BoxFuture, FutureExt};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::task::JoinSet;

pub type Reports = HashMap<String, SyncReport>;

/// 子个体执行结果（由执行器返回，调度器统一落到图上）
#[derive(Debug, Clone)]
pub struct NodeOutcome {
    pub node_id: String,
    pub status: TaskStatus,
    pub completion_reason: CompletionReason,
    pub error: Option<String>,
    /// Persisted report identity returned by the node executor; copied onto
    /// the graph node before the scheduler saves its next snapshot.
    pub sync_report_id: Option<String>,
    /// 裁决/扩图申请：由调度器追加为依赖本节点的新节点
    pub appends: Vec<NewNode>,
}

#[derive(Debug, Clone)]
pub struct NewNode {
    pub agent_identifier: String,
    pub title: String,
    pub objective: String,
    pub acceptance: Vec<String>,
    pub priority: Priority,
}

impl NodeOutcome {
    pub fn done(node_id: impl Into<String>) -> Self {
        NodeOutcome {
            node_id: node_id.into(),
            status: TaskStatus::Done,
            completion_reason: CompletionReason::Completed,
            error: None,
            sync_report_id: None,
            appends: vec![],
        }
    }
    pub fn blocked(node_id: impl Into<String>) -> Self {
        NodeOutcome {
            node_id: node_id.into(),
            status: TaskStatus::Blocked,
            completion_reason: CompletionReason::Blocked,
            error: None,
            sync_report_id: None,
            appends: vec![],
        }
    }
    pub fn failed(node_id: impl Into<String>, err: impl Into<String>) -> Self {
        NodeOutcome {
            node_id: node_id.into(),
            status: TaskStatus::Failed,
            completion_reason: CompletionReason::Failed,
            error: Some(err.into()),
            sync_report_id: None,
            appends: vec![],
        }
    }
    pub fn cancelled(node_id: impl Into<String>, err: impl Into<String>) -> Self {
        NodeOutcome {
            node_id: node_id.into(),
            status: TaskStatus::Cancelled,
            completion_reason: CompletionReason::Cancelled,
            error: Some(err.into()),
            sync_report_id: None,
            appends: vec![],
        }
    }
    pub fn timed_out(node_id: impl Into<String>, err: impl Into<String>) -> Self {
        NodeOutcome {
            node_id: node_id.into(),
            status: TaskStatus::Failed,
            completion_reason: CompletionReason::TimedOut,
            error: Some(err.into()),
            sync_report_id: None,
            appends: vec![],
        }
    }
    pub fn with_completion_reason(mut self, reason: CompletionReason) -> Self {
        self.completion_reason = reason;
        self
    }
    pub fn with_sync_report_id(mut self, report_id: impl Into<String>) -> Self {
        self.sync_report_id = Some(report_id.into());
        self
    }
    pub fn with_appends(mut self, appends: Vec<NewNode>) -> Self {
        self.appends = appends;
        self
    }
}

pub struct TaskGraphModel {
    pub id: String,
    pub session_id: String,
    pub execution_id: String,
    pub tool_scope: ToolScope,
    pub status: GraphStatus,
    pub created_at: String,
    nodes: HashMap<String, TaskNode>,
    order: Vec<String>,
}

impl TaskGraphModel {
    pub fn new(session_id: impl Into<String>) -> Self {
        TaskGraphModel {
            id: new_id(),
            session_id: session_id.into(),
            execution_id: format!("exec-{}", new_id()),
            tool_scope: ToolScope::Computer,
            status: GraphStatus::Planning,
            created_at: now_iso(),
            nodes: HashMap::new(),
            order: Vec::new(),
        }
    }

    pub fn from_plan(plan: &OrchestratorPlan, session_id: &str) -> Self {
        let mut g = TaskGraphModel::new(session_id);
        g.add_plan_nodes(plan);
        g
    }

    pub fn from_plan_with_execution(
        plan: &OrchestratorPlan,
        session_id: &str,
        execution_id: impl Into<String>,
    ) -> Self {
        let mut g = TaskGraphModel::new(session_id);
        g.execution_id = execution_id.into();
        g.add_plan_nodes(plan);
        g
    }

    pub fn from_plan_with_execution_and_scope(
        plan: &OrchestratorPlan,
        session_id: &str,
        execution_id: impl Into<String>,
        tool_scope: ToolScope,
    ) -> Self {
        let mut g = Self::from_plan_with_execution(plan, session_id, execution_id);
        g.tool_scope = tool_scope;
        g
    }

    fn add_plan_nodes(&mut self, plan: &OrchestratorPlan) {
        self.status = GraphStatus::Executing;
        for n in &plan.nodes {
            self.add_node(
                NewNode {
                    agent_identifier: n.agent_identifier.clone(),
                    title: n.title.clone(),
                    objective: n.objective.clone(),
                    acceptance: n.acceptance.clone(),
                    priority: n.priority,
                },
                Some(n.id.clone()),
                &n.depends_on,
            );
            if let Some(node) = self.nodes.get_mut(&n.id) {
                node.model_selection = n.model_selection.clone();
            }
        }
    }

    pub fn add_node(&mut self, spec: NewNode, id: Option<String>, depends_on: &[String]) -> String {
        let node_id = id.unwrap_or_else(|| format!("T{}", self.order.len() + 1));
        let node = TaskNode {
            id: node_id.clone(),
            session_id: self.session_id.clone(),
            graph_id: self.id.clone(),
            agent_identifier: spec.agent_identifier,
            title: spec.title,
            objective: spec.objective,
            model_selection: None,
            acceptance: spec.acceptance,
            priority: spec.priority,
            depends_on: depends_on.to_vec(),
            status: TaskStatus::Pending,
            input_refs: vec![],
            sync_report_id: None,
            execution_id: Some(self.execution_id.clone()),
            retry_count: 0,
            idempotency_key: new_id(),
            created_at: now_iso(),
            started_at: None,
            finished_at: None,
        };
        self.nodes.insert(node_id.clone(), node);
        self.order.push(node_id.clone());
        self.refresh_ready();
        node_id
    }

    /// Validate the graph before dispatch.  Missing references, self edges and
    /// cycles must be rejected rather than left as permanently pending nodes.
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        for id in &self.order {
            if !seen.insert(id) {
                return Err(format!("DAG 节点 ID 重复：{id}"));
            }
            let Some(node) = self.nodes.get(id) else {
                return Err(format!("DAG 节点缺失：{id}"));
            };
            for dependency in &node.depends_on {
                if dependency == id {
                    return Err(format!("DAG 节点 {id} 不能依赖自身"));
                }
                if !self.nodes.contains_key(dependency) {
                    return Err(format!("DAG 节点 {id} 依赖不存在的节点：{dependency}"));
                }
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Visit {
            Visiting,
            Visited,
        }
        fn visit(
            id: &str,
            graph: &TaskGraphModel,
            marks: &mut HashMap<String, Visit>,
            path: &mut Vec<String>,
        ) -> Result<(), String> {
            match marks.get(id).copied() {
                Some(Visit::Visited) => return Ok(()),
                Some(Visit::Visiting) => {
                    let start = path.iter().position(|item| item == id).unwrap_or(0);
                    let mut cycle = path[start..].to_vec();
                    cycle.push(id.to_owned());
                    return Err(format!("DAG 存在循环依赖：{}", cycle.join(" -> ")));
                }
                None => {}
            }
            marks.insert(id.to_owned(), Visit::Visiting);
            path.push(id.to_owned());
            let node = graph
                .nodes
                .get(id)
                .ok_or_else(|| format!("DAG 节点缺失：{id}"))?;
            for dependency in &node.depends_on {
                visit(dependency, graph, marks, path)?;
            }
            path.pop();
            marks.insert(id.to_owned(), Visit::Visited);
            Ok(())
        }

        let mut marks = HashMap::new();
        for id in &self.order {
            visit(id, self, &mut marks, &mut Vec::new())?;
        }
        Ok(())
    }

    /// Conservatively converge every node that cannot be dispatched after a
    /// graph validation failure.  This keeps an invalid graph from looking
    /// like a successful or indefinitely running execution.
    fn block_unresolved(&mut self) {
        for id in self.order.clone() {
            if let Some(node) = self.nodes.get(&id) {
                if !node.status.is_terminal() {
                    self.set_status(&id, TaskStatus::Blocked);
                }
            }
        }
        self.status = GraphStatus::Aborted;
    }

    pub fn get(&self, id: &str) -> Option<&TaskNode> {
        self.nodes.get(id)
    }

    pub fn list(&self) -> Vec<TaskNode> {
        self.order
            .iter()
            .filter_map(|id| self.nodes.get(id).cloned())
            .collect()
    }

    /// 回填节点回流档案 id（断点续跑重放用）
    pub fn set_report_id(&mut self, id: &str, rid: Option<String>) {
        if let Some(n) = self.nodes.get_mut(id) {
            n.sync_report_id = rid;
        }
    }

    pub fn set_execution_id(&mut self, id: &str, execution_id: Option<String>) {
        if let Some(n) = self.nodes.get_mut(id) {
            n.execution_id = execution_id;
        }
    }

    pub fn set_status(&mut self, id: &str, status: TaskStatus) {
        if let Some(n) = self.nodes.get_mut(id) {
            n.status = status;
            if status == TaskStatus::Running && n.started_at.is_none() {
                n.started_at = Some(now_iso());
            }
            if status.is_terminal() {
                n.finished_at = Some(now_iso());
            }
        }
        self.refresh_ready();
    }

    pub fn bump_retry(&mut self, id: &str) {
        if let Some(n) = self.nodes.get_mut(id) {
            n.retry_count += 1;
        }
    }

    pub fn set_sync_report(&mut self, id: &str, report_id: &str, input_refs: Vec<String>) {
        if let Some(n) = self.nodes.get_mut(id) {
            n.sync_report_id = Some(report_id.to_string());
            n.input_refs = input_refs;
        }
    }

    /// 依赖全部 done 的 pending 节点转 ready；上游失败/阻断则传播为 blocked。
    /// Repeat to a fixed point so dependency chains converge regardless of
    /// insertion order.
    pub fn refresh_ready(&mut self) {
        loop {
            let mut changes: Vec<(String, TaskStatus)> = Vec::new();
            for id in &self.order {
                let n = match self.nodes.get(id) {
                    Some(n) => n,
                    None => continue,
                };
                if n.status != TaskStatus::Pending {
                    continue;
                }
                let deps: Vec<Option<TaskStatus>> = n
                    .depends_on
                    .iter()
                    .map(|d| self.nodes.get(d).map(|x| x.status))
                    .collect();
                if deps.iter().any(|s| {
                    matches!(
                        s,
                        Some(TaskStatus::Failed)
                            | Some(TaskStatus::Cancelled)
                            | Some(TaskStatus::Blocked)
                    )
                }) {
                    changes.push((id.clone(), TaskStatus::Blocked));
                } else if deps.iter().all(|s| matches!(s, Some(TaskStatus::Done))) {
                    changes.push((id.clone(), TaskStatus::Ready));
                }
            }

            if changes.is_empty() {
                break;
            }
            for (id, st) in changes {
                if let Some(n) = self.nodes.get_mut(&id) {
                    n.status = st;
                    if st == TaskStatus::Blocked {
                        n.finished_at = Some(now_iso());
                    }
                }
            }
        }
    }

    pub fn ready_nodes(&self) -> Vec<TaskNode> {
        self.order
            .iter()
            .filter_map(|id| self.nodes.get(id))
            .filter(|n| n.status == TaskStatus::Ready)
            .cloned()
            .collect()
    }

    pub fn is_settled(&self) -> bool {
        self.nodes.values().all(|n| n.status.is_terminal())
    }

    pub fn has_failure(&self) -> bool {
        self.nodes.values().any(|n| n.status == TaskStatus::Failed)
    }

    pub fn to_graph(&self) -> TaskGraph {
        let status = if self.is_settled() {
            if self.has_failure()
                || self
                    .nodes
                    .values()
                    .any(|node| matches!(node.status, TaskStatus::Blocked | TaskStatus::Cancelled))
            {
                GraphStatus::Aborted
            } else {
                GraphStatus::Converged
            }
        } else {
            self.status
        };
        TaskGraph {
            id: self.id.clone(),
            session_id: self.session_id.clone(),
            nodes: self.list(),
            status,
            tool_scope: Some(self.tool_scope),
            created_at: self.created_at.clone(),
        }
    }
}

pub type Executor =
    Arc<dyn Fn(TaskNode) -> BoxFuture<'static, NodeOutcome> + Send + Sync + 'static>;

/// 调度器：拓扑序 + 并发池（tokio JoinSet），动态扩图（裁决节点）
pub struct Scheduler {
    max_concurrency: usize,
    max_nodes: usize,
}

impl Scheduler {
    pub fn new(max_concurrency: usize) -> Self {
        Self::with_limits(max_concurrency, 64)
    }

    /// Create a scheduler with an explicit total graph budget.  Dynamic
    /// arbitration nodes consume the same budget as planned nodes.
    pub fn with_limits(max_concurrency: usize, max_nodes: usize) -> Self {
        Scheduler {
            max_concurrency: max_concurrency.max(1),
            max_nodes: max_nodes.max(1),
        }
    }

    pub async fn run<F>(
        &self,
        graph: &mut TaskGraphModel,
        executor: F,
        mut on_change: impl FnMut(&TaskGraphModel),
    ) -> Result<(), String>
    where
        F: Fn(TaskNode) -> BoxFuture<'static, NodeOutcome> + Send + Sync + 'static,
    {
        if let Err(error) = graph.validate() {
            graph.block_unresolved();
            on_change(graph);
            return Err(error);
        }

        enum JoinedNode {
            Outcome {
                scheduled_id: String,
                outcome: NodeOutcome,
            },
            Panic {
                scheduled_id: String,
                message: String,
            },
        }
        let mut set: JoinSet<JoinedNode> = JoinSet::new();
        let mut inflight: HashSet<String> = HashSet::new();

        loop {
            if let Err(error) = graph.validate() {
                graph.block_unresolved();
                on_change(graph);
                return Err(error);
            }
            // 派发
            while inflight.len() < self.max_concurrency {
                let ready = graph.ready_nodes();
                let Some(node) = ready.into_iter().next() else {
                    break;
                };
                graph.set_status(&node.id, TaskStatus::Dispatched);
                on_change(graph);
                let scheduled_id = node.id.clone();
                inflight.insert(scheduled_id.clone());
                let fut = executor(node);
                set.spawn(async move {
                    match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
                        Ok(outcome) => JoinedNode::Outcome {
                            scheduled_id,
                            outcome,
                        },
                        Err(payload) => JoinedNode::Panic {
                            scheduled_id,
                            message: panic_message(payload),
                        },
                    }
                });
            }

            if set.is_empty() {
                if graph.is_settled() || graph.ready_nodes().is_empty() {
                    if graph.is_settled() {
                        break;
                    }
                    let error = "DAG 没有可执行节点，但仍存在未终结节点".to_string();
                    graph.block_unresolved();
                    on_change(graph);
                    return Err(error);
                }
                continue;
            }

            let Some(joined) = set.join_next().await else {
                let error = "DAG 调度器在回收节点时意外结束".to_string();
                graph.block_unresolved();
                on_change(graph);
                return Err(error);
            };
            let outcome = match joined {
                Ok(JoinedNode::Outcome {
                    scheduled_id,
                    outcome,
                }) => {
                    inflight.remove(&scheduled_id);
                    if outcome.node_id != scheduled_id {
                        let error = format!(
                            "节点执行器返回了错误节点 ID：调度 {}，回流 {}",
                            scheduled_id, outcome.node_id
                        );
                        graph.bump_retry(&scheduled_id);
                        graph.set_status(&scheduled_id, TaskStatus::Failed);
                        eprintln!("[scheduler] {error}");
                        on_change(graph);
                        continue;
                    }
                    outcome
                }
                Ok(JoinedNode::Panic {
                    scheduled_id,
                    message,
                }) => {
                    inflight.remove(&scheduled_id);
                    graph.bump_retry(&scheduled_id);
                    graph.set_status(&scheduled_id, TaskStatus::Failed);
                    eprintln!("[scheduler] 节点 {} 执行异常: {}", scheduled_id, message);
                    on_change(graph);
                    continue;
                }
                Err(e) => {
                    // The wrapper catches executor panics with their exact ID.
                    // A JoinError here is scheduler infrastructure failure; do
                    // not guess which concurrent node caused it.
                    let error = format!("DAG 调度任务回收失败：{e}");
                    graph.block_unresolved();
                    on_change(graph);
                    return Err(error);
                }
            };

            inflight.remove(&outcome.node_id);
            if let Some(report_id) = outcome.sync_report_id.as_deref() {
                graph.set_report_id(&outcome.node_id, Some(report_id.to_string()));
            }
            match outcome.status {
                TaskStatus::Failed => {
                    graph.bump_retry(&outcome.node_id);
                    graph.set_status(&outcome.node_id, TaskStatus::Failed);
                    if let Some(err) = &outcome.error {
                        eprintln!("[scheduler] 节点 {} 失败: {}", outcome.node_id, err);
                    }
                }
                TaskStatus::Blocked => graph.set_status(&outcome.node_id, TaskStatus::Blocked),
                TaskStatus::Cancelled => graph.set_status(&outcome.node_id, TaskStatus::Cancelled),
                TaskStatus::Arbitrating => {
                    graph.set_status(&outcome.node_id, TaskStatus::Arbitrating)
                }
                TaskStatus::Done => graph.set_status(&outcome.node_id, TaskStatus::Done),
                TaskStatus::Pending
                | TaskStatus::Ready
                | TaskStatus::Dispatched
                | TaskStatus::Running
                | TaskStatus::Syncing => graph.set_status(&outcome.node_id, TaskStatus::Blocked),
            }

            // 动态扩图（裁决节点等）
            if graph.list().len().saturating_add(outcome.appends.len()) > self.max_nodes {
                let error = format!(
                    "DAG 动态扩图超过总节点预算：{}（上限 {}）",
                    graph.list().len().saturating_add(outcome.appends.len()),
                    self.max_nodes
                );
                graph.set_status(&outcome.node_id, TaskStatus::Blocked);
                graph.status = GraphStatus::Aborted;
                on_change(graph);
                return Err(error);
            }
            for extra in outcome.appends {
                graph.add_node(extra, None, std::slice::from_ref(&outcome.node_id));
            }
            on_change(graph);

            if graph.is_settled() && inflight.is_empty() && set.is_empty() {
                break;
            }
        }

        // 收尾：等待剩余任务（不应发生）
        while set.join_next().await.is_some() {}
        Ok(())
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "执行器 panic（无法解析 panic 载荷）".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str) -> NewNode {
        NewNode {
            agent_identifier: "test-agent".into(),
            title: id.into(),
            objective: id.into(),
            acceptance: vec![],
            priority: Priority::P1,
        }
    }

    fn add(graph: &mut TaskGraphModel, id: &str, depends_on: &[&str]) {
        let depends_on: Vec<String> = depends_on.iter().map(|item| (*item).into()).collect();
        graph.add_node(node(id), Some(id.into()), &depends_on);
    }

    #[test]
    fn dag_validation_rejects_self_dependency_and_cycles() {
        let mut self_dep = TaskGraphModel::new("self");
        add(&mut self_dep, "A", &["A"]);
        assert!(self_dep.validate().unwrap_err().contains("不能依赖自身"));

        let mut cycle = TaskGraphModel::new("cycle");
        add(&mut cycle, "A", &["B"]);
        add(&mut cycle, "B", &["A"]);
        let error = cycle.validate().unwrap_err();
        assert!(error.contains("循环依赖"), "{error}");
    }

    #[test]
    fn blocked_dependency_propagates_to_the_full_chain() {
        let mut graph = TaskGraphModel::new("blocked-chain");
        // Reverse insertion order proves propagation is a fixed point, not a
        // one-pass accident.
        add(&mut graph, "C", &["B"]);
        add(&mut graph, "B", &["A"]);
        add(&mut graph, "A", &[]);
        assert!(graph.validate().is_ok());
        graph.set_status("A", TaskStatus::Blocked);
        assert_eq!(graph.get("B").unwrap().status, TaskStatus::Blocked);
        assert_eq!(graph.get("C").unwrap().status, TaskStatus::Blocked);
        assert!(graph.is_settled());
    }

    #[tokio::test]
    async fn panic_is_attributed_to_the_scheduled_node() {
        let mut graph = TaskGraphModel::new("panic-attribution");
        add(&mut graph, "A", &[]);
        add(&mut graph, "B", &[]);
        let result = Scheduler::new(2)
            .run(
                &mut graph,
                |node| {
                    Box::pin(async move {
                        if node.id == "A" {
                            panic!("A exploded");
                        }
                        NodeOutcome::done(node.id)
                    })
                },
                |_| {},
            )
            .await;
        assert!(
            result.is_ok(),
            "panic should become a node failure: {result:?}"
        );
        assert_eq!(graph.get("A").unwrap().status, TaskStatus::Failed);
        assert_eq!(graph.get("B").unwrap().status, TaskStatus::Done);
        assert_eq!(graph.to_graph().status, GraphStatus::Aborted);
    }

    #[tokio::test]
    async fn dynamic_arbitration_is_bounded_and_ends_blocked() {
        let mut graph = TaskGraphModel::new("arbitration-budget");
        add(&mut graph, "A", &[]);
        let result = Scheduler::with_limits(1, 2)
            .run(
                &mut graph,
                |node| {
                    Box::pin(async move {
                        let next = NewNode {
                            agent_identifier: "arbiter".into(),
                            title: format!("next-{}", node.id),
                            objective: "继续裁决".into(),
                            acceptance: vec![],
                            priority: Priority::P0,
                        };
                        NodeOutcome::done(node.id).with_appends(vec![next])
                    })
                },
                |_| {},
            )
            .await;
        assert!(result.is_err());
        assert_eq!(graph.get("A").unwrap().status, TaskStatus::Done);
        let nodes = graph.list();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[1].status, TaskStatus::Blocked);
        assert_eq!(graph.to_graph().status, GraphStatus::Aborted);
    }
}
