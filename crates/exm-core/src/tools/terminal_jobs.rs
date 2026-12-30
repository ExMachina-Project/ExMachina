//! 后台终端准入、受限日志与保守恢复；持久记录永不用于重放命令或恢复 PID。

use super::managed_process::{JobEnd, ManagedProcess, Stream, STOP_TIMEOUT};
use super::terminal_output::{OutputLog, OutputTail, PageRequest};
use super::{ToolGateway, ToolResult};
use crate::store::{Store, TerminalJobRecord, MAX_TERMINAL_LOG_BYTES};
use crate::types::ApprovalRequest;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

/// 在原terminal_jobs文档中追加宿主启动绑定，不建立可由模型选jobId的第二证据库。
/// 普通Store读取仍兼容原记录；旧写者丢失此字段只会使学习证据降为unverified。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BoundTerminalJob {
    #[serde(flatten)]
    record: TerminalJobRecord,
    #[serde(
        default,
        rename = "learningExecution",
        skip_serializing_if = "Option::is_none"
    )]
    binding: Option<TerminalJobExecution>,
    /// 只能由持有原runner凭据的真实outcome提交；普通Store写者没有此字段的入口。
    #[serde(
        default,
        rename = "learningCompletion",
        skip_serializing_if = "Option::is_none"
    )]
    completion: Option<TerminalCompletionProof>,
    /// 保留原回执快照，但普通写者改过关键字段后不能靠改回原值复活证明。
    #[serde(
        default,
        rename = "learningCompletionInvalidated",
        skip_serializing_if = "is_false"
    )]
    completion_invalidated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TerminalJobExecution {
    job_id: String,
    started_at_ms: u64,
    deadline_at_ms: u64,
    invocation: crate::round_trace::TerminalExecutionBinding,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TerminalCompletionProof {
    version: u8,
    execution: TerminalJobExecution,
    terminal: TerminalJobRecord,
    node: Option<crate::execution_actions::NodeActionBinding>,
    request_tag: Option<String>,
    digest: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn completion_digest(
    execution: &TerminalJobExecution,
    terminal: &TerminalJobRecord,
    node: &Option<crate::execution_actions::NodeActionBinding>,
    request_tag: &Option<String>,
) -> anyhow::Result<String> {
    crate::context_pruning::digest(&serde_json::json!([
        1,
        execution,
        terminal,
        node,
        request_tag
    ]))
}

tokio::task_local! {
    static TERMINAL_REQUEST_TAG: Option<String>;
}

fn evidence_coordination(root: &Path) -> Arc<Mutex<bool>> {
    static ROOTS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<bool>>>>> = OnceLock::new();
    ROOTS
        .get_or_init(Mutex::default)
        .lock()
        .entry(root.into())
        .or_insert_with(|| Arc::new(Mutex::new(evidence_needs_reconciliation(root))))
        .clone()
}

fn evidence_needs_reconciliation(root: &Path) -> bool {
    // 进程首次看到既有绑定，不知道上个owner的目录同步/回执交付是否成功。
    // 不能把“磁盘可解析”当作已经核验；同进程重开Store则沿用原关闩。
    // 显式跨进程核验owner尚待共享Store接线，此处绝不自动补签/重放。
    crate::fsdb::FsDb::open(root)
        .and_then(|db| {
            db.list_strict_bounded::<BoundTerminalJob>(
                "terminal_jobs",
                128 * 1024,
                256,
                32 * 1024 * 1024,
            )
        })
        .map(|rows| rows.iter().any(|(_, row)| row.has_evidence()))
        .unwrap_or(true)
}

pub(crate) fn put_terminal_job(store: &Store, record: &TerminalJobRecord) -> anyhow::Result<()> {
    let data_root = root(store)?;
    let coordination = evidence_coordination(&data_root);
    let mut closed = coordination.lock();
    put_terminal_job_locked(store, record, &mut closed)
}

fn put_terminal_job_locked(
    store: &Store,
    record: &TerminalJobRecord,
    closed: &mut bool,
) -> anyhow::Result<()> {
    let data_root = root(store)?;
    let db = crate::fsdb::FsDb::open(&data_root)?;
    let previous = db.get_bounded::<BoundTerminalJob>("terminal_jobs", &record.id, 128 * 1024)?;
    let creating = previous.is_none();
    let row = match previous {
        Some(mut previous) => {
            require_same_launch(&previous.record, record)?;
            anyhow::ensure!(
                previous.record.effect_state != "unknown" || record.effect_state == "unknown",
                "原job结果已未知，迟到结果不能清除核验闸门"
            );
            anyhow::ensure!(
                previous.record.status == "running" || record.status != "running",
                "迟到的running快照不能覆盖已有终态"
            );
            previous.completion_invalidated |= previous.record != *record
                && (previous.completion.is_some()
                    || previous.binding.is_some() && previous.record.action_phase != "prepared");
            previous.record = record.clone();
            previous // 旧记录不补发绑定/完成证明，原完成快照永不因普通写回改签。
        }
        None => {
            let binding = crate::round_trace::terminal_execution()
                .filter(|binding| {
                    binding.store_root == data_root
                        && binding.session_id == record.session_id
                        && binding.workspace == Path::new(&record.workspace)
                        && record.status == "running"
                        && record.action_phase == "prepared"
                        && record.effect_state == "none"
                        && record.finished_at_ms.is_none()
                        && record.exit_code.is_none()
                        && record.action_started_at_ms.is_none()
                        && record.action_finished_at_ms.is_none()
                        && record.receipt_recorded_at_ms.is_none()
                        && record.error.is_none()
                        && record.verification_action.is_none()
                        && binding.command_tag
                            == crate::round_trace::TerminalExecutionBinding::command_tag(
                                &record.command,
                            )
                })
                .map(|invocation| TerminalJobExecution {
                    job_id: record.id.clone(),
                    started_at_ms: record.started_at_ms,
                    deadline_at_ms: record.deadline_at_ms,
                    invocation,
                });
            BoundTerminalJob {
                record: record.clone(),
                binding,
                completion: None,
                completion_invalidated: false,
            }
        }
    };
    persist_job_locked(&db, row, creating, closed)
}

fn require_same_launch(
    original: &TerminalJobRecord,
    record: &TerminalJobRecord,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        original.id == record.id
            && original.session_id == record.session_id
            && original.workspace == record.workspace
            && original.command == record.command
            && original.started_at_ms == record.started_at_ms
            && original.deadline_at_ms == record.deadline_at_ms,
        "终端回执原启动身份已变化，不覆盖证据"
    );
    Ok(())
}

/// 调用者已持有同canonical数据根证据锁。此函数不取得registry/record/persist锁。
fn persist_job_locked(
    db: &crate::fsdb::FsDb,
    row: BoundTerminalJob,
    creating: bool,
    closed: &mut bool,
) -> anyhow::Result<()> {
    if !row.has_evidence() {
        return db.put("terminal_jobs", &row.record.id, &row.record);
    }
    if let Some(original) = &row.binding {
        anyhow::ensure!(
            original.job_id == row.record.id
                && original.started_at_ms == row.record.started_at_ms
                && original.deadline_at_ms == row.record.deadline_at_ms,
            "原job启动绑定不符，不覆盖回执"
        );
    }
    anyhow::ensure!(!*closed, "终端证据提交未知，不能补票或伪造确认");
    if creating {
        anyhow::ensure!(
            db.list_strict_bounded::<BoundTerminalJob>(
                "terminal_jobs",
                128 * 1024,
                256,
                32 * 1024 * 1024
            )?
            .len()
                < 256,
            "终端证据已满，不删除原测试回执腾空间"
        );
    }
    anyhow::ensure!(
        serde_json::to_vec(&row)?.len() <= 128 * 1024,
        "终端完成证明超过严格读取上限，不发布不可核验快照"
    );
    if let Err(error) = db.put_durable("terminal_jobs", &row.record.id, &row) {
        *closed = true;
        return Err(error.context("终端耐久回执未确认；不重放命令或补发测试通过证明"));
    }
    Ok(())
}

impl BoundTerminalJob {
    fn has_evidence(&self) -> bool {
        self.binding.is_some() || self.completion.is_some() || self.completion_invalidated
    }
}

/// 私有、不可复制的runner准入凭据。普通Store API既不返回也不接受此类型。
struct TerminalRunnerProof {
    started: TerminalJobRecord,
    binding: Option<TerminalJobExecution>,
    node: Option<crate::execution_actions::NodeActionBinding>,
    request_tag: Option<String>,
}

impl TerminalRunnerProof {
    fn capture_locked(
        store: &Store,
        started: &TerminalJobRecord,
        closed: &bool,
    ) -> anyhow::Result<Self> {
        let data_root = root(store)?;
        let db = crate::fsdb::FsDb::open(&data_root)?;
        let row = db
            .get_bounded::<BoundTerminalJob>("terminal_jobs", &started.id, 128 * 1024)?
            .ok_or_else(|| anyhow::anyhow!("runner原启动行丢失，不能补签"))?;
        anyhow::ensure!(
            row.record == *started
                && started.status == "running"
                && started.action_phase == "started"
                && row.completion.is_none()
                && !row.completion_invalidated,
            "runner原准入已变化，不签发凭据"
        );
        let node = if let Some(execution) = &row.binding {
            anyhow::ensure!(!*closed, "终端证据owner关闭，不为旧作业补签");
            let binding = &execution.invocation;
            let actions = store.bounded_tool_actions(&binding.root_session_id)?;
            let mut matches = actions.iter().filter(|action| {
                action.call_id == binding.call_id
                    && action.evidence_session_id == binding.session_id
            });
            let action = matches
                .next()
                .ok_or_else(|| anyhow::anyhow!("runner缺少原动作"))?;
            anyhow::ensure!(
                matches.next().is_none()
                    && action.id == binding.action_id
                    && action.execution_id == binding.execution_id
                    && action.session_id == binding.root_session_id
                    && action.tool == "terminal"
                    && action.node
                        == crate::execution_actions::CURRENT_NODE
                            .try_with(Clone::clone)
                            .ok()
                    && action.effect == crate::execution_actions::ActionEffect::MayWrite
                    && action.state == crate::execution_actions::ActionState::Started
                    && action.finished_at.is_none()
                    && action.receipt_recorded_at.is_none()
                    && action.result_ok.is_none(),
                "runner原动作归属不符"
            );
            action.node.clone()
        } else {
            None
        };
        Ok(Self {
            started: started.clone(),
            binding: row.binding,
            node,
            request_tag: TERMINAL_REQUEST_TAG.try_with(Clone::clone).ok().flatten(),
        })
    }

    /// 仅Foreground.finish / Capture.finish_outcome调用；不从普通快照或public输出恢复。
    fn commit_locked(
        self,
        store: &Store,
        terminal: &TerminalJobRecord,
        closed: &mut bool,
    ) -> anyhow::Result<()> {
        self.finish_locked(store, terminal, closed, true)
    }

    fn finish_unverified_locked(
        self,
        store: &Store,
        terminal: &TerminalJobRecord,
        closed: &mut bool,
    ) -> anyhow::Result<()> {
        self.finish_locked(store, terminal, closed, false)
    }

    fn finish_locked(
        self,
        store: &Store,
        terminal: &TerminalJobRecord,
        closed: &mut bool,
        completed: bool,
    ) -> anyhow::Result<()> {
        let data_root = root(store)?;
        let db = crate::fsdb::FsDb::open(&data_root)?;
        let mut row = db
            .get_bounded::<BoundTerminalJob>("terminal_jobs", &terminal.id, 128 * 1024)?
            .ok_or_else(|| anyhow::anyhow!("原runner启动行丢失，不补签终态"))?;
        require_same_launch(&self.started, terminal)?;
        anyhow::ensure!(
            row.record == self.started
                && row.binding == self.binding
                && row.completion.is_none()
                && !row.completion_invalidated,
            "原runner耐久准入被改写，不覆盖或补发完成证明"
        );
        if let Some(execution) = self.binding.filter(|_| completed) {
            let digest = completion_digest(&execution, terminal, &self.node, &self.request_tag)?;
            row.completion = Some(TerminalCompletionProof {
                version: 1,
                execution,
                terminal: terminal.clone(),
                node: self.node,
                request_tag: self.request_tag,
                digest,
            });
        }
        row.completion_invalidated = !completed;
        row.record = terminal.clone();
        persist_job_locked(&db, row, false, closed)
    }
}

fn may_evict_terminal_job(store: &Store, id: &str) -> bool {
    crate::fsdb::FsDb::open(store.root())
        .and_then(|db| db.get_bounded::<BoundTerminalJob>("terminal_jobs", id, 128 * 1024))
        .is_ok_and(|row| row.is_some_and(|row| !row.has_evidence()))
}

/// 前台也先保留原job身份；只有同一runner持有此凭据，才能提交真实JobOutcome。
/// 不能在调用结束后凭ToolResult.ok或旧输出重新创建一个“成功job”。
pub(super) struct ForegroundTerminalEvidence {
    store: Arc<Store>,
    record: TerminalJobRecord,
    finished: bool,
    runner: Option<TerminalRunnerProof>,
    _registration: ForegroundRegistration,
}

struct ForegroundRegistration(JobKey);

fn foreground_jobs() -> &'static Mutex<HashSet<JobKey>> {
    static JOBS: OnceLock<Mutex<HashSet<JobKey>>> = OnceLock::new();
    JOBS.get_or_init(Mutex::default)
}

impl Drop for ForegroundRegistration {
    fn drop(&mut self) {
        foreground_jobs().lock().remove(&self.0);
    }
}

impl ForegroundTerminalEvidence {
    pub(super) fn finish(
        mut self,
        outcome: &super::managed_process::JobOutcome,
    ) -> anyhow::Result<()> {
        let data_root = root(&self.store)?;
        let coordination = evidence_coordination(&data_root);
        let mut closed = coordination.lock();
        self.record.finished_at_ms = Some(now_ms());
        self.record.status = match &outcome.end {
            JobEnd::Exited(_) => "exited",
            JobEnd::Cancelled => "cancelled",
            JobEnd::TimedOut => "timedOut",
            JobEnd::Failed(_) => "failed",
        }
        .into();
        self.record.exit_code = match &outcome.end {
            JobEnd::Exited(status) => status.code(),
            _ => None,
        };
        self.record.error = outcome
            .cleanup_error
            .clone()
            .or_else(|| match &outcome.end {
                JobEnd::Failed(error) => Some(error.clone()),
                _ => None,
            });
        let effect = if self.record.status == "exited"
            && self.record.exit_code == Some(0)
            && self.record.error.is_none()
        {
            "possible"
        } else {
            "unknown"
        };
        mark_action_completed(&mut self.record, effect);
        self.finished = true; // 写入失败也不由Drop补发回执或再次提交。
        self.runner
            .take()
            .ok_or_else(|| anyhow::anyhow!("原前台runner凭据已消费"))?
            .commit_locked(&self.store, &self.record, &mut closed)
    }
}

impl Drop for ForegroundTerminalEvidence {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.record.status = "interrupted".into();
        self.record.exit_code = None;
        self.record.finished_at_ms = Some(now_ms());
        self.record.error = Some("前台runner未交付原终态；不恢复PID或重跑命令".into());
        mark_action_unknown(&mut self.record);
        if let Err(error) = put_terminal_job(&self.store, &self.record) {
            eprintln!(
                "[terminal] 前台中断证据未确认：{}",
                super::redact_str(&error.to_string())
            );
        }
    }
}

impl ToolGateway {
    /// gateway只需把原完整args传到这个新增wrapper；旧command-only API不补造request证明。
    pub(crate) async fn with_terminal_request_evidence<F: std::future::Future>(
        &self,
        session: &str,
        call_id: &str,
        args: &serde_json::Value,
        future: F,
    ) -> F::Output {
        let tag = crate::context_pruning::digest(&super::redact::redact_json(args)).ok();
        let command = args
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let binding = self
            .context_governance_root(session)
            .and_then(|(owner, execution)| {
                crate::round_trace::TerminalExecutionBinding::capture(
                    &self.store,
                    session,
                    call_id,
                    command,
                    &owner,
                    &execution,
                )
                .ok()
            });
        TERMINAL_REQUEST_TAG
            .scope(
                tag,
                crate::round_trace::with_terminal_execution(binding, future),
            )
            .await
    }

    /// 兼容旧command-only宿主调用；绑定原动作但不猜完整request，也不继承外层请求摘要。
    /// 学习test_result要求with_terminal_request_evidence；缺项目/根/请求时仍未验证。
    #[cfg(test)]
    #[cfg(unix)]
    pub(crate) async fn with_terminal_execution_evidence<F: std::future::Future>(
        &self,
        session: &str,
        call_id: &str,
        command: &str,
        future: F,
    ) -> F::Output {
        let binding = self
            .context_governance_root(session)
            .and_then(|(owner, execution)| {
                crate::round_trace::TerminalExecutionBinding::capture(
                    &self.store,
                    session,
                    call_id,
                    command,
                    &owner,
                    &execution,
                )
                .ok()
            });
        TERMINAL_REQUEST_TAG
            .scope(
                None,
                crate::round_trace::with_terminal_execution(binding, future),
            )
            .await
    }

    /// 在前台实际spawn前调用，之后把同一runner的真实JobOutcome交给凭据.finish。
    /// 缺scope/完成回执一律unverified，不从旧输出补证。
    pub(super) fn begin_foreground_terminal_evidence(
        &self,
        session: &str,
        workspace: &Path,
        command: &str,
        timeout_secs: u64,
    ) -> anyhow::Result<Option<ForegroundTerminalEvidence>> {
        let Some(binding) = crate::round_trace::terminal_execution() else {
            return Ok(None);
        };
        anyhow::ensure!(
            binding.store_root == root(&self.store)?
                && binding.session_id == session
                && binding.workspace == workspace
                && binding.command_tag
                    == crate::round_trace::TerminalExecutionBinding::command_tag(command),
            "前台runner不是原终端调用"
        );
        // 脱敏后丢失精确参数的调用不能从摘要反推出宿主命令。
        if super::redact_str(command.trim()) != command.trim() {
            return Ok(None);
        }
        let data_root = root(&self.store)?;
        let coordination = evidence_coordination(&data_root);
        let mut closed = coordination.lock();
        let started_at_ms = now_ms();
        let mut record = TerminalJobRecord {
            id: format!("fg-{}", crate::types::new_id()),
            session_id: session.into(),
            workspace: workspace.to_string_lossy().into_owned(),
            command: super::redact_str(command.trim()),
            started_at_ms,
            deadline_at_ms: started_at_ms
                .checked_add(
                    timeout_secs
                        .checked_mul(1000)
                        .ok_or_else(|| anyhow::anyhow!("前台期限溢出"))?,
                )
                .ok_or_else(|| anyhow::anyhow!("前台期限溢出"))?,
            finished_at_ms: None,
            status: "running".into(),
            exit_code: None,
            output_bytes: 0,
            log_bytes: 0,
            output_chunks: 0,
            output_truncated: false,
            output_end_byte: Some(0),
            output_preview: String::new(),
            error: None,
            action_phase: "prepared".into(),
            action_started_at_ms: None,
            action_finished_at_ms: None,
            effect_state: "none".into(),
            receipt_recorded_at_ms: None,
            verification_action: None,
        };
        let key = (root(&self.store)?, record.id.clone());
        foreground_jobs().lock().insert(key.clone());
        let registration = ForegroundRegistration(key);
        put_terminal_job_locked(&self.store, &record, &mut closed)?;
        mark_action_started(&mut record);
        put_terminal_job_locked(&self.store, &record, &mut closed)?;
        let runner = Some(TerminalRunnerProof::capture_locked(
            &self.store,
            &record,
            &closed,
        )?);
        Ok(Some(ForegroundTerminalEvidence {
            store: self.store.clone(),
            record,
            finished: false,
            runner,
            _registration: registration,
        }))
    }

    /// 只读原宿主绑定和已耐久终态；不轮询/恢复PID，不从public输出或模型taskId猜归属。
    /// exit=0只证明该测试命令正常结束，不把外部效果possible写成已验收。
    pub(crate) fn confirmed_terminal_test_receipt(
        store: &Store,
        session: &str,
        workspace: &Path,
        receipt: &crate::round_trace::ToolCallRecord,
    ) -> anyhow::Result<bool> {
        use crate::execution_actions::{ActionEffect, ActionState};
        if !cfg!(unix) {
            return Ok(false);
        }
        let data_root = root(store)?;
        let coordination = evidence_coordination(&data_root);
        let closed = coordination.lock();
        anyhow::ensure!(!*closed, "终端证据提交未知");
        let workspace = workspace.canonicalize()?;
        let source = store
            .get_session(session)?
            .ok_or_else(|| anyhow::anyhow!("原终端证据会话不存在"))?;
        store.check_learning_session(&source)?;
        anyhow::ensure!(
            source
                .workspace
                .as_deref()
                .map(crate::workspace::pinned)
                .transpose()?
                .as_ref()
                == Some(&workspace),
            "终端证据项目不是原会话项目"
        );
        let command = receipt
            .args
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if receipt.tool != "terminal"
            || !receipt.ok
            || command.trim().is_empty()
            || receipt
                .args
                .get("op")
                .is_some_and(|op| op.as_str() != Some("run"))
        {
            return Ok(false);
        }
        let db = crate::fsdb::FsDb::open(&data_root)?;
        let records = db.list_strict_bounded::<BoundTerminalJob>(
            "terminal_jobs",
            128 * 1024,
            256,
            32 * 1024 * 1024,
        )?;
        let mut matched = None;
        for (id, row) in &records {
            anyhow::ensure!(id == &row.record.id, "终端回执文件键与原job不符");
            if row.binding.as_ref().is_some_and(|binding| {
                binding.invocation.call_id == receipt.call_id
                    && binding.invocation.session_id == session
            }) {
                anyhow::ensure!(
                    matched.is_none(),
                    "启动callId对应多个job，不选择局部成功回执"
                );
                matched = Some(row);
            }
        }
        let Some(row) = matched else {
            return Ok(false);
        };
        let job_binding = row.binding.as_ref().expect("匹配需要原宿主绑定");
        let binding = &job_binding.invocation;
        let record = &row.record;
        let Some(completion) = row
            .completion
            .as_ref()
            .filter(|_| !row.completion_invalidated)
        else {
            return Ok(false);
        };
        let request_tag =
            crate::context_pruning::digest(&super::redact::redact_json(&receipt.args))?;
        if completion.version != 1
            || completion.execution != *job_binding
            || completion.terminal != *record
            || completion.request_tag.as_deref() != Some(request_tag.as_str())
            || completion.digest
                != completion_digest(
                    job_binding,
                    record,
                    &completion.node,
                    &completion.request_tag,
                )?
        {
            return Ok(false);
        }
        let background = match receipt.args.get("background") {
            None => false,
            Some(value) => match value.as_bool() {
                Some(value) => value,
                None => return Ok(false),
            },
        };
        let interactive = match receipt.args.get("interactive") {
            None => false,
            Some(value) => match value.as_bool() {
                Some(value) => value,
                None => return Ok(false),
            },
        };
        if !(if interactive {
            background && record.id.starts_with("pty-")
        } else if background {
            record.id.starts_with("bg-")
        } else {
            record.id.starts_with("fg-")
        }) {
            return Ok(false);
        }
        let job_uuid = record
            .id
            .strip_prefix("bg-")
            .or_else(|| record.id.strip_prefix("pty-"))
            .or_else(|| record.id.strip_prefix("fg-"))
            .and_then(|id| uuid::Uuid::parse_str(id).ok());
        if !job_uuid.is_some_and(|id| !id.is_nil() && record.id.ends_with(&id.to_string())) {
            return Ok(false);
        }
        let owner = store
            .get_session(&binding.root_session_id)?
            .ok_or_else(|| anyhow::anyhow!("原根会话不存在"))?;
        let source_scope = crate::skill_selection::freeze_source(store, &source)?;
        let root_scope = crate::skill_selection::freeze_source(store, &owner)?;
        let actions = store.bounded_tool_actions(&binding.root_session_id)?;
        let mut actions = actions.iter().filter(|action| {
            action.call_id == receipt.call_id && action.evidence_session_id == session
        });
        let Some(action) = actions.next() else {
            return Ok(false);
        };
        anyhow::ensure!(actions.next().is_none(), "终端启动callId的原动作不唯一");
        let confirmed = binding.version == 1
            && binding.store_root == data_root
            && binding.session_created_at == source.created_at
            && binding.root_session_created_at == owner.created_at
            && binding.workspace == workspace
            && binding.session_domain == source_scope.domain
            && binding.root_session_domain == root_scope.domain
            && crate::round_trace::TerminalExecutionBinding::valid_generation(
                &binding.source_generation,
            )
            && crate::round_trace::TerminalExecutionBinding::valid_generation(
                &binding.root_source_generation,
            )
            && source_scope.source_generation.as_deref()
                == Some(binding.source_generation.as_str())
            && root_scope.source_generation.as_deref()
                == Some(binding.root_source_generation.as_str())
            && job_binding.job_id == record.id
            && job_binding.started_at_ms == record.started_at_ms
            && job_binding.deadline_at_ms == record.deadline_at_ms
            && !binding.root_execution_id.is_empty()
            && !binding.execution_id.is_empty()
            && owner
                .workspace
                .as_deref()
                .map(crate::workspace::pinned)
                .transpose()?
                .as_ref()
                == Some(&workspace)
            && binding.command_tag
                == crate::round_trace::TerminalExecutionBinding::command_tag(command)
            && record.command == super::redact_str(command.trim())
            && record.session_id == session
            && Path::new(&record.workspace) == workspace
            && action.id == binding.action_id
            && action.execution_id == binding.execution_id
            && action.session_id == binding.root_session_id
            && action.node == completion.node
            && action.tool == "terminal"
            && action.effect == ActionEffect::MayWrite
            && action.state == ActionState::Returned
            && action.result_ok == Some(true)
            && action.finished_at.is_some()
            && action.receipt_recorded_at.is_some()
            && !action.requires_verification
            && action.verification_action.is_none()
            && record.status == "exited"
            && record.exit_code == Some(0)
            && record.error.is_none()
            && record.action_phase == "completed"
            && record.effect_state == "possible"
            && record.verification_action.is_none()
            && record.started_at_ms > 0
            && record.deadline_at_ms > record.started_at_ms
            && record
                .action_started_at_ms
                .is_some_and(|start| start >= record.started_at_ms)
            && record.finished_at_ms.is_some_and(|finished| {
                finished >= record.action_started_at_ms.unwrap_or(u64::MAX)
            })
            && record
                .action_finished_at_ms
                .is_some_and(|finished| finished >= record.finished_at_ms.unwrap_or(u64::MAX))
            && record
                .receipt_recorded_at_ms
                .is_some_and(|at| at >= record.action_finished_at_ms.unwrap_or(u64::MAX));
        if confirmed {
            crate::skill_selection::check_source(store, &source_scope)?;
            crate::skill_selection::check_source(store, &root_scope)?;
        }
        Ok(confirmed)
    }
}

/// Public, bounded metadata for a console; never exposes process control handles.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalJobSnapshot {
    pub task_id: String,
    pub command: String,
    pub status: String,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub output_preview: String,
    pub output_bytes: usize,
    pub output_truncated: bool,
    pub error: Option<String>,
    pub action_phase: String,
    pub action_started_at_ms: Option<u64>,
    pub action_finished_at_ms: Option<u64>,
    pub effect_state: String,
    pub receipt_recorded_at_ms: Option<u64>,
    pub verification_action: Option<String>,
}

impl From<&TerminalJobRecord> for TerminalJobSnapshot {
    fn from(record: &TerminalJobRecord) -> Self {
        Self {
            task_id: record.id.clone(),
            command: super::redact_str(&record.command)
                .chars()
                .take(2000)
                .collect(),
            status: record.status.clone(),
            started_at_ms: record.started_at_ms,
            finished_at_ms: record.finished_at_ms,
            exit_code: record.exit_code,
            output_preview: super::redact_str(&record.output_preview)
                .chars()
                .take(2000)
                .collect(),
            output_bytes: record
                .output_end_byte
                .unwrap_or(record.output_bytes as u64)
                .min(usize::MAX as u64) as usize,
            output_truncated: record.output_truncated,
            error: record
                .error
                .as_deref()
                .map(|error| super::redact_str(error).chars().take(500).collect()),
            action_phase: record.action_phase.clone(),
            action_started_at_ms: record.action_started_at_ms,
            action_finished_at_ms: record.action_finished_at_ms,
            effect_state: record.effect_state.clone(),
            receipt_recorded_at_ms: record.receipt_recorded_at_ms,
            verification_action: record
                .verification_action
                .as_deref()
                .map(|action| super::redact_str(action).chars().take(500).collect()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BackgroundLimits {
    pub max_running: usize,
    pub max_retained: usize,
    pub timeout_secs: u64,
    /// 内存输出与每项 JSONL 日志各自的硬上限，包含日志序列化开销。
    pub max_output_bytes: usize,
}

impl Default for BackgroundLimits {
    fn default() -> Self {
        Self {
            max_running: 4,
            max_retained: 128,
            timeout_secs: 900,
            max_output_bytes: 1024 * 1024,
        }
    }
}

impl BackgroundLimits {
    fn validate(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (1..=32).contains(&self.max_running),
            "后台并发上限必须为 1..32"
        );
        anyhow::ensure!(
            (self.max_running..=256).contains(&self.max_retained),
            "后台记录上限不能低于并发且不能超过 256"
        );
        anyhow::ensure!(
            (1..=3600).contains(&self.timeout_secs),
            "后台总时长上限必须为 1..3600 秒"
        );
        anyhow::ensure!(
            (1024..=MAX_TERMINAL_LOG_BYTES).contains(&self.max_output_bytes),
            "后台输出上限必须为 1KB..4MB"
        );
        Ok(())
    }
}

/// 终端进入审批时保存的原始调用语义；不把后台意图降级成一条 shell 字符串。
#[derive(Debug, Clone)]
pub(crate) struct TerminalApprovalRequest {
    pub command: String,
    /// 审批卡上使用的既有前缀（如 `[红线]`/`[root]`）；不得作为 shell 命令执行。
    pub approval_command: String,
    pub background: bool,
    pub timeout_secs: Option<u64>,
    pub interactive: bool,
    pub elevated: bool,
    pub exec_user: String,
    pub exec_home: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TerminalApprovalAction {
    pub version: u8,
    pub tool: String,
    pub op: String,
    pub command: String,
    pub approval_command: String,
    pub background: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub interactive: bool,
    pub elevated: bool,
    #[serde(default)]
    pub exec_user: String,
    #[serde(default)]
    pub exec_home: String,
    pub workspace: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

impl TerminalApprovalAction {
    pub(crate) fn from_request(
        request: &TerminalApprovalRequest,
        workspace: &Path,
        approval_wait_secs: u64,
    ) -> Self {
        let created_at_ms = now_ms();
        let ttl_secs = approval_wait_secs
            .saturating_add(60)
            .clamp(300, 24 * 60 * 60);
        Self {
            version: 1,
            tool: "terminal".into(),
            op: "run".into(),
            command: request.command.clone(),
            approval_command: request.approval_command.clone(),
            background: request.background,
            timeout_secs: request.timeout_secs,
            interactive: request.interactive,
            elevated: request.elevated,
            exec_user: request.exec_user.clone(),
            exec_home: request.exec_home.clone(),
            workspace: workspace.to_string_lossy().into_owned(),
            created_at_ms,
            expires_at_ms: created_at_ms.saturating_add(ttl_secs.saturating_mul(1000)),
        }
    }
}

impl ToolGateway {
    fn validate_terminal_action(
        &self,
        session_id: &str,
        action: &TerminalApprovalAction,
    ) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(action.version == 1, "终端审批版本不受支持");
        anyhow::ensure!(
            action.tool == "terminal" && action.op == "run",
            "终端审批动作类型无效"
        );
        anyhow::ensure!(!action.command.trim().is_empty(), "终端审批命令为空");
        anyhow::ensure!(
            action.command.len() <= 32 * 1024,
            "终端审批命令超过 32KB 上限"
        );
        anyhow::ensure!(
            !super::contains_shell_chain(&action.command),
            "终端审批命令包含被禁止的 shell 元字符"
        );
        anyhow::ensure!(
            !action.interactive || action.background,
            "交互式终端审批必须保留后台语义"
        );
        anyhow::ensure!(
            action.exec_user == self.security.exec_user,
            "终端执行身份配置已变化，未执行"
        );
        anyhow::ensure!(
            action.exec_home == self.security.exec_home,
            "终端执行 HOME 配置已变化，未执行"
        );
        anyhow::ensure!(
            !action.elevated || !action.exec_user.trim().is_empty(),
            "提权终端审批不再适用于当前执行身份，未执行"
        );
        let max_ttl_ms = 24 * 60 * 60 * 1000;
        anyhow::ensure!(
            action.created_at_ms <= now_ms().saturating_add(60_000)
                && action.expires_at_ms > action.created_at_ms
                && action.expires_at_ms - action.created_at_ms <= max_ttl_ms,
            "终端审批有效期无效"
        );
        anyhow::ensure!(now_ms() < action.expires_at_ms, "终端审批已过期，未执行");
        let plain_label = action.approval_command == action.command;
        let redline_label = action.approval_command == format!("[红线] {}", action.command);
        let root_label = action.approval_command == format!("[root] {}", action.command);
        anyhow::ensure!(
            if action.elevated {
                root_label && super::is_elevation_command(&action.command)
            } else {
                !root_label && (plain_label || redline_label)
            },
            "终端审批命令标记无效"
        );

        let workspace = crate::workspace::pinned(&action.workspace)?;
        let session_workspace = self
            .store
            .get_session(session_id)?
            .and_then(|session| session.workspace)
            .map(|raw| crate::workspace::pinned(&raw))
            .transpose()?;
        if let Some(bound) = session_workspace {
            anyhow::ensure!(bound == workspace, "终端审批项目已变化，未执行");
        } else {
            anyhow::ensure!(
                self.effective_root().canonicalize()? == workspace,
                "终端审批项目不在当前项目边界内，未执行"
            );
        }
        Ok(workspace)
    }

    pub(crate) async fn execute_terminal_request(
        &self,
        request: &TerminalApprovalRequest,
        session_id: &str,
        workspace: PathBuf,
    ) -> ToolResult {
        let command = if request.elevated {
            super::strip_redundant_elevation(&request.command)
        } else {
            request.command.clone()
        };
        if request.interactive {
            if !request.background {
                return ToolResult::err("interactive 终端必须显式使用 background=true");
            }
            return self.start_interactive_at(
                &command,
                session_id,
                request.timeout_secs,
                workspace,
                request.elevated,
            );
        }
        if request.background {
            return self.start_background_at(
                &command,
                session_id,
                request.timeout_secs,
                workspace,
                request.elevated,
            );
        }
        let opts = if request.elevated {
            super::ShellOpts::plain()
        } else {
            self.shell_opts(&command)
        };
        let timeout = request
            .timeout_secs
            .unwrap_or(self.security.terminal_timeout_secs as u64)
            .clamp(5, self.security.terminal_timeout_secs.max(5) as u64);
        let timeout = if self.sandbox.strict() {
            timeout.min(60)
        } else {
            timeout
        };
        let evidence = match self
            .begin_foreground_terminal_evidence(session_id, &workspace, &command, timeout)
        {
            Ok(evidence) => evidence,
            Err(_) => {
                return ToolResult::err(
                    "终端执行证据准入未确认；本次runner尚未启动，不自动重放或丢弃原证据",
                )
            }
        };
        super::sandbox::execute_shell_for_session_evidenced(
            &workspace, &command, timeout, &opts, session_id, evidence,
        )
        .await
    }

    /// 仅供 Core 审批决定调用：校验持久化动作后复用前台/后台同一 runner。
    pub(crate) async fn execute_terminal_approval(
        &self,
        session_id: &str,
        action: &TerminalApprovalAction,
    ) -> anyhow::Result<ToolResult> {
        let workspace = self.validate_terminal_action(session_id, action)?;
        let request = TerminalApprovalRequest {
            command: action.command.clone(),
            approval_command: action.approval_command.clone(),
            background: action.background,
            timeout_secs: action.timeout_secs,
            interactive: action.interactive,
            elevated: action.elevated,
            exec_user: action.exec_user.clone(),
            exec_home: action.exec_home.clone(),
        };
        Ok(self
            .execute_terminal_request(&request, session_id, workspace)
            .await)
    }
}

pub(crate) fn terminal_action_from_approval(
    request: &ApprovalRequest,
) -> anyhow::Result<Option<TerminalApprovalAction>> {
    let Some(raw) = request.meta_json.as_deref() else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(raw)?;
    let Some(action) = value.get("terminalAction") else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_value(action.clone())?))
}

#[derive(Clone)]
struct LiveJob {
    stop: watch::Sender<bool>,
    worker: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    record: Arc<Mutex<TerminalJobRecord>>,
    output: Arc<Mutex<OutputTail>>,
    persist: Arc<Mutex<bool>>,
    owner: Weak<AtomicBool>,
    progress: watch::Sender<()>,
}

/// The PTY handles are deliberately kept out of the persisted record.  A
/// live gateway may use them, but after restart the ordinary recovery path
/// marks the record interrupted instead of trying to reconstruct a PTY.
#[cfg(unix)]
const PTY_MAX_INPUT_BYTES: usize = 32 * 1024;
#[cfg(unix)]
const PTY_INPUT_TIMEOUT: Duration = Duration::from_millis(250);
#[cfg(unix)]
const PTY_IO_TICK: Duration = Duration::from_millis(10);
#[cfg(unix)]
const PTY_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(unix)]
const PTY_REAP_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const PTY_DRAIN_BYTES: usize = 1024 * 1024;

/// 只从本次native openpty的master复制所有权；没有任意raw-fd/public接口。
/// 不调用portable-pty的reader/writer：其writer析构会隐式写EOF，不能用于有界取消。
#[cfg(unix)]
struct PtyIo(OwnedFd);

#[cfg(unix)]
impl PtyIo {
    fn from_master(master: &dyn portable_pty::MasterPty) -> anyhow::Result<Self> {
        let fd = master
            .as_raw_fd()
            .ok_or_else(|| anyhow::anyhow!("PTY后端未提供可中断的原master，交互任务未启动"))?;
        // SAFETY: fd在borrowed master存活期间有效；新所有权只交给一个OwnedFd。
        let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if copy < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(copy) };
        let flags = unsafe { libc::fcntl(copy, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(copy, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self(owned))
    }

    fn read(&self, bytes: &mut [u8]) -> io::Result<usize> {
        // SAFETY: OwnedFd始终存活，slice是有效可写缓冲；原open-file-description已设O_NONBLOCK。
        let size =
            unsafe { libc::read(self.0.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        if size < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(size as usize)
        }
    }

    fn write(&self, bytes: &[u8]) -> io::Result<usize> {
        // SAFETY: 同一原master的有效OwnedFd及slice；系统调用不越过slice长度。
        let size = unsafe { libc::write(self.0.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        if size < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(size as usize)
        }
    }

    fn writable(&self, remaining: Duration) -> io::Result<()> {
        let mut fd = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let millis = remaining.min(PTY_IO_TICK).as_millis() as libc::c_int;
        if unsafe { libc::poll(&mut fd, 1, millis) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(())
    }

    fn canonical_eof(&self) -> anyhow::Result<u8> {
        let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
        if unsafe { libc::tcgetattr(self.0.as_raw_fd(), settings.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let settings = unsafe { settings.assume_init() };
        let eof = settings.c_cc[libc::VEOF];
        anyhow::ensure!(
            settings.c_lflag & libc::ICANON != 0 && eof != 0 && eof != 255,
            "当前PTY为raw/禁用EOF模式，不能伪报已关闭输入；请显式终止任务"
        );
        Ok(eof)
    }
}

#[cfg(unix)]
struct PtyWriteFailure {
    sent: usize,
    total: usize,
    reason: String,
}

#[cfg(unix)]
impl std::fmt::Display for PtyWriteFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "PTY输入未完整提交：已写入 {}/{} 字节；{}；不得自动重发已发送前缀",
            self.sent, self.total, self.reason
        )
    }
}

/// write只能是原O_NONBLOCK fd的单次系统调用；不创建线程、队列，也不重放已发送前缀。
#[cfg(unix)]
fn write_pty_bounded(
    bytes: &[u8],
    mut write: impl FnMut(&[u8]) -> io::Result<usize>,
    mut writable: impl FnMut(Duration) -> io::Result<()>,
    mut remaining: impl FnMut() -> Result<Duration, String>,
) -> Result<usize, PtyWriteFailure> {
    let mut sent = 0;
    let failure = |sent, reason| PtyWriteFailure {
        sent,
        total: bytes.len(),
        reason,
    };
    if bytes.len() > PTY_MAX_INPUT_BYTES {
        return Err(failure(0, "单次输入超过32KB上限，未发送任何字节".into()));
    }
    loop {
        let left = remaining().map_err(|reason| failure(sent, reason))?;
        if left.is_zero() {
            return Err(failure(sent, "输入等待已到时限".into()));
        }
        if sent == bytes.len() {
            return Ok(sent);
        }
        match write(&bytes[sent..]) {
            Ok(0) => return Err(failure(sent, "PTY不再接受输入".into())),
            Ok(size) if size <= bytes.len() - sent => sent += size,
            Ok(_) => return Err(failure(sent, "PTY写入长度异常".into())),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                writable(left.min(PTY_IO_TICK))
                    .map_err(|error| failure(sent, error.to_string()))?;
            }
            Err(error) => return Err(failure(sent, error.to_string())),
        }
    }
}

/// 子进程探测/终止与输入互不持锁。先WNOWAIT钉住原child，再杀原进程组，最后try_wait；
/// 不在reap后重用PID，不使用portable-pty内含sleep/HUP的killer实现。
#[cfg(unix)]
struct PtyChild {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    pid: Option<libc::pid_t>,
    signalled: bool,
    status: Option<portable_pty::ExitStatus>,
    identity_lost: bool,
    signal_error: Option<String>,
}

#[cfg(unix)]
impl PtyChild {
    fn require_wait_backend() -> anyhow::Result<()> {
        // 自己不可能是自己的child：用ECHILD确认内核接受WNOHANG|WNOWAIT，而不探测/消费别的作业。
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                libc::getpid() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        let error = io::Error::last_os_error();
        anyhow::ensure!(
            result < 0 && error.raw_os_error() == Some(libc::ECHILD),
            "当前Unix后端不能保证非阻塞原child核验/回收，PTY未启动：{error}"
        );
        Ok(())
    }

    fn new(child: Box<dyn portable_pty::Child + Send + Sync>) -> Self {
        let pid = child
            .process_id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 0);
        Self {
            child,
            pid,
            signalled: false,
            status: None,
            identity_lost: false,
            signal_error: None,
        }
    }

    fn exited(&mut self) -> io::Result<bool> {
        if self.status.is_some() {
            return Ok(true);
        }
        if self.identity_lost {
            return Err(io::Error::other("原PTY child归属丢失，禁止操作旧PID"));
        }
        let pid = self
            .pid
            .ok_or_else(|| io::Error::other("原PTY child没有可核验的Unix身份"))?;
        // SAFETY: 同受管runner的waitid协议；WNOHANG不阻塞，WNOWAIT不释放原child身份。
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } != 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ECHILD) {
                self.identity_lost = true;
            }
            return Err(error);
        }
        Ok(unsafe { info.si_pid() } != 0)
    }

    fn signal(&mut self) -> io::Result<()> {
        let result = self.signal_once();
        if let Err(error) = &result {
            self.signal_error
                .get_or_insert_with(|| format!("原PTY进程组终止曾失败：{error}"));
        }
        result
    }

    fn signal_once(&mut self) -> io::Result<()> {
        if self.status.is_some() || self.signalled {
            return Ok(());
        }
        let exited = self.exited()?; // 即使仍在运行，也核验这是尚未reap的原child。
        let pid = self.pid.expect("exited已核验原child身份");
        if unsafe { libc::kill(-pid, libc::SIGKILL) } < 0 {
            let error = io::Error::last_os_error();
            if exited && error.raw_os_error() == Some(libc::ESRCH) {
                self.signalled = true;
                return Ok(());
            }
            // 子进程若改变了原组也不能让原child逃过停止；归属仍由未reap的waitid核验。
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            return Err(error);
        }
        self.signalled = true;
        Ok(())
    }

    fn try_reap(&mut self) -> io::Result<Option<portable_pty::ExitStatus>> {
        if self.status.is_none() {
            // signal失败也不能阻止原child的非阻塞回收；但上层必须保留cleanup unknown。
            self.status = self.child.try_wait()?;
        }
        Ok(self.status.clone())
    }
}

/// 授权clone后释放evidence/registry/record/persist再进入这些独立锁。
/// input只允许try_lock（不排队）；child只做WNOHANG/kill，绝不等待input或输出EOF；resize另锁。
struct InteractiveControl {
    master: Mutex<Box<dyn portable_pty::MasterPty + Send>>,
    #[cfg(unix)]
    io: PtyIo,
    #[cfg(unix)]
    child: Mutex<PtyChild>,
    #[cfg(unix)]
    input: Mutex<()>,
    input_closed: AtomicBool,
    #[cfg(unix)]
    input_error: Mutex<Option<String>>,
    #[cfg(unix)]
    deadline: std::time::Instant,
    #[cfg(unix)]
    cancellation: Option<watch::Receiver<bool>>,
}

impl InteractiveControl {
    #[cfg(unix)]
    fn write(&self, stop: &watch::Sender<bool>, bytes: &[u8], eof: bool) -> anyhow::Result<usize> {
        anyhow::ensure!(
            bytes.len() <= PTY_MAX_INPUT_BYTES,
            "单次PTY输入超过32KB上限，未发送任何字节"
        );
        let _input = self
            .input
            .try_lock()
            .ok_or_else(|| anyhow::anyhow!("另一PTY输入正在提交，本次未发送任何字节"))?;
        anyhow::ensure!(
            !self.input_closed.load(Ordering::Acquire),
            "交互终端输入已关闭，本次未发送任何字节"
        );
        let until = std::time::Instant::now() + PTY_INPUT_TIMEOUT;
        let result = write_pty_bounded(
            bytes,
            |part| self.io.write(part),
            |left| self.io.writable(left),
            || {
                if *stop.borrow()
                    || self.input_closed.load(Ordering::Acquire)
                    || self
                        .cancellation
                        .as_ref()
                        .is_some_and(|cancel| *cancel.borrow())
                {
                    return Err("输入已取消/终端已停止".into());
                }
                Ok(until
                    .min(self.deadline)
                    .saturating_duration_since(std::time::Instant::now()))
            },
        );
        match result {
            Ok(size) => {
                if eof {
                    self.input_closed.store(true, Ordering::Release);
                }
                Ok(size)
            }
            Err(error) => {
                let message = error.to_string();
                *self.input_error.lock() = Some(message.clone());
                self.input_closed.store(true, Ordering::Release);
                stop.send_replace(true);
                // child锁不与input锁共用；单次非阻塞系统调用，不等待reader/EOF。
                let _ = self.child.lock().signal();
                anyhow::bail!(message)
            }
        }
    }
}

#[derive(Clone)]
struct LiveInteractiveJob {
    #[cfg(unix)]
    key: JobKey,
    control: Arc<InteractiveControl>,
    stop: watch::Sender<bool>,
    worker: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    record: Arc<Mutex<TerminalJobRecord>>,
    persist: Arc<Mutex<bool>>,
    owner: Weak<AtomicBool>,
    progress: watch::Sender<()>,
}

type JobKey = (PathBuf, String);
fn live_jobs() -> &'static Mutex<HashMap<JobKey, LiveJob>> {
    static JOBS: OnceLock<Mutex<HashMap<JobKey, LiveJob>>> = OnceLock::new();
    JOBS.get_or_init(Mutex::default)
}

fn interactive_jobs() -> &'static Mutex<HashMap<JobKey, LiveInteractiveJob>> {
    static JOBS: OnceLock<Mutex<HashMap<JobKey, LiveInteractiveJob>>> = OnceLock::new();
    JOBS.get_or_init(Mutex::default)
}

type Admissions = HashMap<PathBuf, Vec<Weak<AtomicBool>>>;
fn admissions() -> &'static Mutex<Admissions> {
    static ADMISSIONS: OnceLock<Mutex<Admissions>> = OnceLock::new();
    ADMISSIONS.get_or_init(Mutex::default)
}
fn shutdown_roots() -> &'static Mutex<HashSet<PathBuf>> {
    static ROOTS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    ROOTS.get_or_init(Mutex::default)
}

pub(super) fn background_admission(store: &Store) -> Arc<AtomicBool> {
    let Ok(root) = root(store) else {
        return Arc::new(AtomicBool::new(false));
    };
    let active = live_jobs().lock();
    let interactive = interactive_jobs().lock();
    let mut registered = admissions().lock();
    registered.retain(|_, values| {
        values.retain(|value| value.strong_count() != 0);
        !values.is_empty()
    });
    let mut closed = shutdown_roots().lock();
    closed.retain(|root| {
        registered.contains_key(root)
            || active.keys().any(|(other, _)| other == root)
            || interactive.keys().any(|(other, _)| other == root)
    });
    let accepting = !closed.contains(&root);
    let values = registered.entry(root).or_default();
    let admission = Arc::new(AtomicBool::new(accepting));
    values.push(Arc::downgrade(&admission));
    admission
}

pub(super) fn recover_records(store: &Store) -> anyhow::Result<()> {
    recover_records_after_snapshot(store, || {})
}

fn recover_records_after_snapshot(store: &Store, prepared: impl FnOnce()) -> anyhow::Result<()> {
    let mut records = store.list_terminal_jobs()?;
    prepared();
    let data_root = root(store)?;
    let coordination = evidence_coordination(&data_root);
    let mut closed = coordination.lock();
    let foreground = foreground_jobs().lock();
    let active = live_jobs().lock();
    let interactive = interactive_jobs().lock();
    recover_candidates_locked(store, &mut records, &mut closed, |id| {
        let key = (data_root.clone(), id.to_owned());
        foreground.contains(&key) || active.contains_key(&key) || interactive.contains_key(&key)
    })
}

/// 启动前两条保留记录扫描与重开扫描共用同一耐久重读边界。
fn recover_candidates_locked(
    store: &Store,
    records: &mut [TerminalJobRecord],
    closed: &mut bool,
    registered: impl Fn(&str) -> bool,
) -> anyhow::Result<()> {
    for record in records {
        if record.status == "running" {
            let active = registered(&record.id);
            recover_interrupted_locked(store, record, active, closed, RecoveryWrite::Required)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
struct InteractiveRegistration {
    key: JobKey,
    reaped: bool,
}
#[cfg(unix)]
impl Drop for InteractiveRegistration {
    fn drop(&mut self) {
        // 未reap不能丢原child/冒称停止。保留隔离handle并占用原并发槽；没有脱缰线程。
        if self.reaped {
            let removed = interactive_jobs().lock().remove(&self.key);
            drop(removed); // 最后一个PTY handle的close也在registry锁外。
        } else {
            let live = interactive_jobs().lock().get(&self.key).cloned();
            if let Some(live) = live {
                request_interactive_stop(&live.control, &live.stop);
            }
        }
    }
}

struct Registration(JobKey);
impl Drop for Registration {
    fn drop(&mut self) {
        live_jobs().lock().remove(&self.0);
    }
}

fn root(store: &Store) -> anyhow::Result<PathBuf> {
    Ok(PathBuf::from(store.root()).canonicalize()?)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

fn mark_action_started(record: &mut TerminalJobRecord) {
    record.action_phase = "started".into();
    record.action_started_at_ms.get_or_insert_with(now_ms);
    // A command that crossed the runner boundary may already have changed an
    // external system.  Do not call that effect confirmed until a durable
    // terminal receipt exists.
    record.effect_state = "possible".into();
    record.receipt_recorded_at_ms = None;
    record.verification_action = None;
}

fn mark_action_completed(record: &mut TerminalJobRecord, effect_state: &str) {
    record.action_phase = "completed".into();
    record.action_finished_at_ms = Some(now_ms());
    record.effect_state = effect_state.into();
    record.receipt_recorded_at_ms = Some(now_ms());
    record.verification_action = (effect_state == "unknown")
        .then(|| "请核验外部目标状态；确认前禁止自动重放原命令。".into());
}

fn mark_action_unknown(record: &mut TerminalJobRecord) {
    record.action_phase = "interrupted".into();
    record
        .action_started_at_ms
        .get_or_insert(record.started_at_ms);
    record.action_finished_at_ms = Some(now_ms());
    record.effect_state = "unknown".into();
    record.receipt_recorded_at_ms = None;
    record.verification_action =
        Some("请先读取保留输出并核验外部目标状态；确认前禁止自动重放原命令。".into());
}

fn mark_receipt_persist_failed(record: &mut TerminalJobRecord, error: &str) {
    record.status = "failed".into();
    record.error = Some(format!("终态回执持久化失败：{error}"));
    record.action_phase = "unknown".into();
    record.action_finished_at_ms = Some(now_ms());
    record.effect_state = "unknown".into();
    record.receipt_recorded_at_ms = None;
    record.verification_action =
        Some("执行结果回执未保存；请核验外部目标状态，确认前禁止自动重放原命令。".into());
}

fn recover_interrupted(store: &Store, record: &mut TerminalJobRecord) -> anyhow::Result<()> {
    let data_root = root(store)?;
    let coordination = evidence_coordination(&data_root);
    let mut closed = coordination.lock();
    let foreground = foreground_jobs().lock();
    let active = live_jobs().lock();
    let interactive = interactive_jobs().lock();
    let key = (data_root, record.id.clone());
    recover_interrupted_locked(
        store,
        record,
        foreground.contains(&key) || active.contains_key(&key) || interactive.contains_key(&key),
        &mut closed,
        RecoveryWrite::IfOpen,
    )
}

#[derive(Clone, Copy)]
enum RecoveryWrite {
    Required,
    IfOpen,
}

/// 锁序：canonical根evidence → foreground → live → interactive → record → persist。
/// 扫描快照只是候选；持锁重读包含binding/completion的完整耐久行再决定，绝不盲写旧running。
fn recover_interrupted_locked(
    store: &Store,
    record: &mut TerminalJobRecord,
    registered: bool,
    closed: &mut bool,
    write: RecoveryWrite,
) -> anyhow::Result<()> {
    let db = crate::fsdb::FsDb::open(store.root())?;
    let mut current = db
        .get_bounded::<BoundTerminalJob>("terminal_jobs", &record.id, 128 * 1024)?
        .ok_or_else(|| anyhow::anyhow!("恢复候选原job已不存在；不从旧快照重建"))?;
    require_same_launch(&current.record, record)?;
    if registered || current.record.status != "running" || current.completion.is_some() {
        *record = current.record;
        return Ok(());
    }
    // 授权读者仍可观察原句柄已丢失。关闩时只派生视图，不改账本、补票或重新开放准入。
    let view_only = *closed && current.has_evidence() && matches!(write, RecoveryWrite::IfOpen);
    let recovered = &mut current.record;
    let log_error = OutputLog::reconcile(store, recovered).err();
    recovered.status = "interrupted".into();
    recovered.exit_code = None;
    recovered.finished_at_ms = Some(now_ms());
    mark_action_unknown(recovered);
    let mut message =
        "运行句柄已丢失，可能因重启或执行器异常中断；未恢复旧 PID，也未重放命令".to_string();
    if let Some(error) = log_error {
        message.push_str(&format!("；保留输出无法确认：{error}"));
    }
    if view_only {
        recovered.finished_at_ms = None;
        recovered.action_finished_at_ms = None;
        message.push_str("；终端证据待核验，只显示中断状态，原记录未改写");
    }
    recovered.error = Some(message);
    let recovered = recovered.clone();
    if !view_only {
        persist_job_locked(&db, current, false, closed)?;
    }
    *record = recovered;
    Ok(())
}

struct Capture {
    record: Arc<Mutex<TerminalJobRecord>>,
    output: Arc<Mutex<OutputTail>>,
    progress: watch::Sender<()>,
    store: Arc<Store>,
    stop: watch::Sender<bool>,
    limit: usize,
    persist: Arc<Mutex<bool>>,
    events: tokio::sync::broadcast::Sender<crate::types::CoreEvent>,
    published_at: Mutex<Option<std::time::Instant>>,
    runner: Mutex<Option<TerminalRunnerProof>>,
}

#[cfg(unix)]
enum InteractiveEnd {
    Exited(portable_pty::ExitStatus),
    Cancelled,
    TimedOut,
    Failed(String),
}

#[cfg(unix)]
struct InteractiveOutcome {
    end: InteractiveEnd,
    /// wait、drain或输入未确认时，只落unknown，不签发learningCompletion。
    cleanup_error: Option<String>,
}

enum CapturedOutcome<'a> {
    Process(&'a super::managed_process::JobOutcome),
    #[cfg(unix)]
    Interactive(InteractiveOutcome),
}

impl Capture {
    /// 只在原process.run / PTY wait交付真实outcome后消费原runner凭据。
    /// 不接受ToolResult、公开快照或从持久化status拼出来的“结果”。
    fn finish_outcome(&self, outcome: CapturedOutcome<'_>) {
        let Ok(data_root) = root(&self.store) else {
            return;
        };
        let coordination = evidence_coordination(&data_root);
        let mut closed = coordination.lock();
        let mut record = self.record.lock();
        let persistent = self.persist.lock();
        #[cfg(unix)]
        let output_unconfirmed = record.error.is_some();
        record.finished_at_ms = Some(now_ms());
        #[cfg(unix)]
        let mut completed = true;
        #[cfg(not(unix))]
        let completed = true;
        match outcome {
            CapturedOutcome::Process(outcome) => {
                record.status = match &outcome.end {
                    JobEnd::Exited(_) => "exited",
                    JobEnd::Cancelled => "cancelled",
                    JobEnd::TimedOut => "timedOut",
                    JobEnd::Failed(_) => "failed",
                }
                .into();
                record.exit_code = match &outcome.end {
                    JobEnd::Exited(exit) => exit.code(),
                    _ => None,
                };
                if let JobEnd::Failed(error) = &outcome.end {
                    record.error = Some(error.clone());
                }
                if let Some(error) = &outcome.cleanup_error {
                    record.error = Some(error.clone());
                }
            }
            #[cfg(unix)]
            CapturedOutcome::Interactive(outcome) => {
                completed = !output_unconfirmed;
                record.exit_code = None;
                match outcome.end {
                    InteractiveEnd::Exited(status) => {
                        record.status = "exited".into();
                        record.exit_code = Some(status.exit_code() as i32);
                        if !status.success() {
                            record.error = Some(status.to_string());
                        }
                    }
                    InteractiveEnd::Cancelled => record.status = "cancelled".into(),
                    InteractiveEnd::TimedOut => record.status = "timedOut".into(),
                    InteractiveEnd::Failed(error) => {
                        record.status = "failed".into();
                        record.error = Some(error);
                    }
                }
                if let Some(error) = outcome.cleanup_error {
                    record.error = Some(match record.error.take() {
                        Some(previous) => format!("{previous}；{error}"),
                        None => error,
                    });
                    completed = false;
                }
            }
        }
        if record.error.is_some() {
            record.status = "failed".into();
        }
        let effect = if record.status == "exited" && record.exit_code == Some(0) {
            "possible"
        } else {
            "unknown"
        };
        if completed {
            mark_action_completed(&mut record, effect);
        } else {
            record.status = "interrupted".into();
            record.exit_code = None;
            mark_action_unknown(&mut record);
        }
        let runner = self.runner.lock().take();
        if *persistent {
            let result = runner
                .ok_or_else(|| anyhow::anyhow!("原后台runner凭据已消费"))
                .and_then(|runner| {
                    if completed {
                        runner.commit_locked(&self.store, &record, &mut closed)
                    } else {
                        runner.finish_unverified_locked(&self.store, &record, &mut closed)
                    }
                });
            if let Err(error) = result {
                mark_receipt_persist_failed(&mut record, &error.to_string());
            }
            self.publish("terminal.finished", &record);
        }
        self.progress.send_replace(());
    }

    fn publish(&self, kind: &str, record: &TerminalJobRecord) {
        let event = crate::tools::redact_core_event(crate::types::CoreEvent {
            kind: kind.to_string(),
            session_id: record.session_id.clone(),
            payload: serde_json::to_value(TerminalJobSnapshot::from(record)).unwrap_or_default(),
        });
        crate::round_trace::push_activity_event(event.clone());
        crate::types::broadcast_core_event(&self.events, event.clone());
        if kind != "terminal.updated" {
            let envelope = crate::types::Envelope::new(
                format!("session.{}.events", record.session_id),
                "terminal",
                "broadcast",
                "event",
                &record.session_id,
                serde_json::to_value(event).unwrap_or_default(),
            );
            let _ = self.store.append_event(&envelope);
        }
    }

    fn push(&self, stream: Stream, bytes: &[u8], eof: bool) {
        let mut output = self.output.lock();
        let text = output.decode(stream, bytes, eof);
        if text.is_empty() {
            return;
        }
        let text = super::redact_str(&text);
        let mut record = self.record.lock();
        let persistent = self.persist.lock();
        if !*persistent || record.status != "running" || record.error.is_some() {
            return;
        }
        if let Err(error) = output.append(&self.store, &mut record, stream, &text, self.limit) {
            record.error = Some(format!("后台输出落盘失败: {error}"));
            self.stop.send_replace(true);
            self.progress.send_replace(());
            return;
        }
        // 活动作业从内存读状态；崩溃后从带偏移的完整日志行重建，不重复写元数据。
        self.progress.send_replace(());
        let now = std::time::Instant::now();
        let mut published = self.published_at.lock();
        if published.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(250)) {
            *published = Some(now);
            self.publish("terminal.updated", &record);
        }
    }
}

impl ToolGateway {
    pub fn with_background_limits(mut self, limits: BackgroundLimits) -> anyhow::Result<Self> {
        limits.validate()?;
        self.background_limits = limits;
        Ok(self)
    }

    /// Build the PTY command from the same shell/environment/cwd policy as
    /// the pipe-based runner.  `portable-pty` intentionally exposes a
    /// platform-neutral command builder rather than a tokio Command, so the
    /// Linux uid/gid path uses the system `setpriv` wrapper when the ordinary
    /// runner would apply a configured execution identity.  Bubblewrap keeps
    /// its own uid/gid arguments and therefore does not take this branch.
    #[cfg(unix)]
    fn pty_command(
        &self,
        cmd: &str,
        cwd: &Path,
        elevated: bool,
    ) -> anyhow::Result<portable_pty::CommandBuilder> {
        let opts = if elevated {
            super::ShellOpts::plain()
        } else {
            self.shell_opts(cmd)
        };
        if let Some(error) = opts.configuration_error {
            anyhow::bail!(error);
        }
        let effective = opts.cmd_override.clone().unwrap_or_else(|| cmd.to_string());
        let mut program = opts.program.clone();
        let mut args = if opts.args.is_empty() {
            #[cfg(target_os = "windows")]
            {
                vec!["/C".to_string(), effective]
            }
            #[cfg(not(target_os = "windows"))]
            {
                vec!["-c".to_string(), effective]
            }
        } else {
            opts.args.clone()
        };

        #[cfg(unix)]
        if let Some((uid, gid)) = opts.uid_gid {
            #[cfg(target_os = "linux")]
            {
                // 不为探测可用性另起进程；缺setpriv由同一原spawn明确失败，不降级身份。
                let original_program = std::mem::take(&mut program);
                let original_args = std::mem::take(&mut args);
                program = "setpriv".into();
                args = vec![
                    "--reuid".into(),
                    uid.to_string(),
                    "--regid".into(),
                    gid.to_string(),
                    "--init-groups".into(),
                    "--".into(),
                    original_program,
                ];
                args.extend(original_args);
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (uid, gid);
                anyhow::bail!("当前平台不支持带执行身份约束的 PTY");
            }
        }

        let execution_cwd =
            super::sandbox::resolve_execution_cwd(cwd, &opts).map_err(anyhow::Error::msg)?;
        let mut builder = portable_pty::CommandBuilder::new(program);
        builder.args(args);
        if opts.env_clear {
            builder.env_clear();
        }
        for (key, value) in opts.envs {
            builder.env(key, value);
        }
        builder.cwd(execution_cwd);
        Ok(builder)
    }

    fn start_interactive_at(
        &self,
        cmd: &str,
        session: &str,
        requested_timeout: Option<u64>,
        cwd: PathBuf,
        elevated: bool,
    ) -> ToolResult {
        #[cfg(unix)]
        {
            self.start_interactive_at_supported(cmd, session, requested_timeout, cwd, elevated)
        }

        #[cfg(windows)]
        {
            let _ = (cmd, session, requested_timeout, cwd, elevated);
            ToolResult::err("当前Windows PTY后端缺少可中断I/O和有界回收保证，交互任务未启动；未切换到其他runner")
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (cmd, session, requested_timeout, cwd, elevated);
            ToolResult::err("当前平台不支持 PTY 交互终端")
        }
    }

    #[cfg(unix)]
    fn start_interactive_at_supported(
        &self,
        cmd: &str,
        session: &str,
        requested_timeout: Option<u64>,
        cwd: PathBuf,
        elevated: bool,
    ) -> ToolResult {
        self.start_interactive_after_check(cmd, session, requested_timeout, cwd, elevated, || {})
    }

    /// hook只标定首次准入检查后的静态屏障；真实准入仍以持有全部registries后的检查为准。
    #[cfg(unix)]
    fn start_interactive_after_check(
        &self,
        cmd: &str,
        session: &str,
        requested_timeout: Option<u64>,
        cwd: PathBuf,
        elevated: bool,
        checked: impl FnOnce(),
    ) -> ToolResult {
        let started = || -> anyhow::Result<String> {
            anyhow::ensure!(
                self.background_accepting.load(Ordering::Acquire),
                "后台执行器已关闭"
            );
            anyhow::ensure!(cmd.len() <= 32 * 1024, "后台命令超过 32KB 上限");
            let limits = self.background_limits;
            // 所有可失败的PTY I/O设置在child spawn前完成，避免spawn后clone失败遗失原child。
            PtyChild::require_wait_backend()?;
            let command = self.pty_command(cmd, &cwd, elevated)?;
            let pair = portable_pty::native_pty_system().openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })?;
            let io = PtyIo::from_master(pair.master.as_ref())?;
            checked();
            let root = root(&self.store)?;
            let coordination = evidence_coordination(&root);
            let mut closed = coordination.lock();
            let foreground = foreground_jobs().lock();
            let active = live_jobs().lock();
            let mut interactive = interactive_jobs().lock();
            // shutdown可在首次检查后关闭并扫空；原owner标记只关闭，绝不因迟到启动复活。
            anyhow::ensure!(
                self.background_accepting.load(Ordering::Acquire),
                "后台执行器已关闭，交互命令未启动"
            );
            let interactive_active = interactive
                .keys()
                .filter(|(other, _)| *other == root)
                .count();
            let running =
                active.keys().filter(|(other, _)| *other == root).count() + interactive_active;
            anyhow::ensure!(
                running < limits.max_running,
                "后台并发已达上限（{}），命令未启动",
                limits.max_running
            );
            let mut records = self.store.list_terminal_jobs()?;
            recover_candidates_locked(&self.store, &mut records, &mut closed, |id| {
                let key = (root.clone(), id.to_owned());
                foreground.contains(&key)
                    || active.contains_key(&key)
                    || interactive.contains_key(&key)
            })?;
            records.sort_by_key(|job| job.finished_at_ms.unwrap_or(job.started_at_ms));
            while records.len() >= limits.max_retained {
                let at = records
                    .iter()
                    .position(|job| {
                        job.status != "running"
                            && may_evict_terminal_job(&self.store, &job.id)
                            && !active.contains_key(&(root.clone(), job.id.clone()))
                            && !interactive.contains_key(&(root.clone(), job.id.clone()))
                    })
                    .ok_or_else(|| anyhow::anyhow!("后台记录已达上限，命令未启动"))?;
                self.store.delete_terminal_job(&records.remove(at).id)?;
            }
            let cancellation = crate::round_trace::subscribe_cancel(session);
            anyhow::ensure!(
                !cancellation.as_ref().is_some_and(|rx| *rx.borrow()),
                "本轮已被用户停止，交互终端未启动"
            );
            tokio::runtime::Handle::try_current()?;
            let id = format!("pty-{}", crate::types::new_id());
            let seconds = requested_timeout
                .unwrap_or(limits.timeout_secs)
                .clamp(1, limits.timeout_secs);
            let started_at_ms = now_ms();
            // 原准入时刻即开始计时，耐久写入/spawn耗时不得延长获准期限。
            let input_deadline = std::time::Instant::now() + Duration::from_secs(seconds);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
            let mut record = TerminalJobRecord {
                id: id.clone(),
                session_id: session.into(),
                workspace: cwd.to_string_lossy().into_owned(),
                command: super::redact_str(cmd),
                started_at_ms,
                deadline_at_ms: started_at_ms + seconds * 1000,
                finished_at_ms: None,
                status: "running".into(),
                exit_code: None,
                output_bytes: 0,
                log_bytes: 0,
                output_chunks: 0,
                output_truncated: false,
                output_end_byte: Some(0),
                output_preview: String::new(),
                error: None,
                action_phase: "prepared".into(),
                action_started_at_ms: None,
                action_finished_at_ms: None,
                effect_state: "none".into(),
                receipt_recorded_at_ms: None,
                verification_action: None,
            };
            put_terminal_job_locked(&self.store, &record, &mut closed)?;
            mark_action_started(&mut record);
            put_terminal_job_locked(&self.store, &record, &mut closed)?;
            let runner = TerminalRunnerProof::capture_locked(&self.store, &record, &closed)?;
            let child = match pair.slave.spawn_command(command) {
                Ok(child) => child,
                Err(error) => {
                    record.status = "failed".into();
                    record.error = Some(error.to_string());
                    record.finished_at_ms = Some(now_ms());
                    mark_action_completed(&mut record, "none");
                    put_terminal_job_locked(&self.store, &record, &mut closed)?;
                    anyhow::bail!("交互终端启动失败: {error}");
                }
            };
            drop(pair.slave);
            let control = Arc::new(InteractiveControl {
                master: Mutex::new(pair.master),
                io,
                child: Mutex::new(PtyChild::new(child)),
                input: Mutex::new(()),
                input_closed: AtomicBool::new(false),
                input_error: Mutex::new(None),
                deadline: input_deadline,
                cancellation,
            });
            let record = Arc::new(Mutex::new(record));
            let output = Arc::new(Mutex::default());
            let persist = Arc::new(Mutex::new(true));
            let (stop, _) = watch::channel(false);
            let progress = watch::channel(()).0;
            let live = LiveInteractiveJob {
                key: (root.clone(), id.clone()),
                control: control.clone(),
                stop: stop.clone(),
                worker: Arc::new(tokio::sync::Mutex::new(None)),
                record: record.clone(),
                persist: persist.clone(),
                owner: Arc::downgrade(&self.background_accepting),
                progress: progress.clone(),
            };
            let capture = Arc::new(Capture {
                record,
                output,
                progress,
                store: self.store.clone(),
                stop: stop.clone(),
                limit: limits.max_output_bytes,
                persist: persist.clone(),
                events: self.events.clone(),
                published_at: Mutex::new(None),
                runner: Mutex::new(Some(runner)),
            });
            let registration = InteractiveRegistration {
                key: (root.clone(), id.clone()),
                reaped: false,
            };
            // Register before spawning: a short-lived command may finish
            // before tokio gets to its first poll, and recovery must never
            // observe a persisted running row without its live PTY handle.
            interactive.insert((root, id.clone()), live.clone());
            capture.publish("terminal.started", &capture.record.lock());
            let worker = tokio::spawn(run_interactive_job(
                registration,
                capture.clone(),
                control,
                deadline,
            ));
            *live.worker.try_lock().expect("new PTY worker slot") = Some(worker);
            Ok(format!(
                "交互终端已启动：taskId={id}\n命令：{cmd}\n截止：{seconds}s；用 terminal(op=\"write\", taskId=\"{id}\", data=...) 输入，op=\"poll\" 读取，op=\"resize\" 调整尺寸，op=\"eof\" 关闭输入。"
            ))
        };
        match started() {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error.to_string()),
        }
    }

    fn start_background_at(
        &self,
        cmd: &str,
        session: &str,
        requested_timeout: Option<u64>,
        cwd: PathBuf,
        elevated: bool,
    ) -> ToolResult {
        let started = || -> anyhow::Result<String> {
            anyhow::ensure!(
                self.background_accepting.load(Ordering::Acquire),
                "后台执行器已关闭"
            );
            anyhow::ensure!(cmd.len() <= 32 * 1024, "后台命令超过 32KB 上限");
            let limits = self.background_limits;
            let root = root(&self.store)?;
            let coordination = evidence_coordination(&root);
            let mut closed = coordination.lock();
            let foreground = foreground_jobs().lock();
            let mut active = live_jobs().lock();
            let interactive = interactive_jobs().lock();
            anyhow::ensure!(
                self.background_accepting.load(Ordering::Acquire),
                "后台执行器已关闭"
            );
            let running = active.keys().filter(|(other, _)| *other == root).count()
                + interactive
                    .keys()
                    .filter(|(other, _)| *other == root)
                    .count();
            anyhow::ensure!(
                running < limits.max_running,
                "后台并发已达上限（{}），命令未启动",
                limits.max_running
            );
            let mut records = self.store.list_terminal_jobs()?;
            recover_candidates_locked(&self.store, &mut records, &mut closed, |id| {
                let key = (root.clone(), id.to_owned());
                foreground.contains(&key)
                    || active.contains_key(&key)
                    || interactive.contains_key(&key)
            })?;
            records.sort_by_key(|job| job.finished_at_ms.unwrap_or(job.started_at_ms));
            while records.len() >= limits.max_retained {
                let at = records
                    .iter()
                    .position(|job| {
                        job.status != "running"
                            && may_evict_terminal_job(&self.store, &job.id)
                            && !active.contains_key(&(root.clone(), job.id.clone()))
                            && !interactive.contains_key(&(root.clone(), job.id.clone()))
                    })
                    .ok_or_else(|| anyhow::anyhow!("后台记录已达上限，命令未启动"))?;
                self.store.delete_terminal_job(&records.remove(at).id)?;
            }
            let cancellation = crate::round_trace::subscribe_cancel(session);
            anyhow::ensure!(
                !cancellation.as_ref().is_some_and(|rx| *rx.borrow()),
                "本轮已被用户停止，后台命令未启动"
            );
            tokio::runtime::Handle::try_current()?;
            let id = format!("bg-{}", crate::types::new_id());
            let seconds = requested_timeout
                .unwrap_or(limits.timeout_secs)
                .clamp(1, limits.timeout_secs);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
            let started_at_ms = now_ms();
            let mut record = TerminalJobRecord {
                id: id.clone(),
                session_id: session.into(),
                workspace: cwd.to_string_lossy().into_owned(),
                command: super::redact_str(cmd),
                started_at_ms,
                deadline_at_ms: started_at_ms + seconds * 1000,
                finished_at_ms: None,
                status: "running".into(),
                exit_code: None,
                output_bytes: 0,
                log_bytes: 0,
                output_chunks: 0,
                output_truncated: false,
                output_end_byte: Some(0),
                output_preview: String::new(),
                error: None,
                action_phase: "prepared".into(),
                action_started_at_ms: None,
                action_finished_at_ms: None,
                effect_state: "none".into(),
                receipt_recorded_at_ms: None,
                verification_action: None,
            };
            put_terminal_job_locked(&self.store, &record, &mut closed)?;
            mark_action_started(&mut record);
            put_terminal_job_locked(&self.store, &record, &mut closed)?;
            let runner = TerminalRunnerProof::capture_locked(&self.store, &record, &closed)?;
            let opts = if elevated {
                super::ShellOpts::plain()
            } else {
                self.shell_opts(cmd)
            };
            let process = match ManagedProcess::spawn(&cwd, cmd, &opts) {
                Ok(process) => process,
                Err(error) => {
                    record.status = "failed".into();
                    record.error = Some(error.clone());
                    record.finished_at_ms = Some(now_ms());
                    mark_action_completed(&mut record, "none");
                    put_terminal_job_locked(&self.store, &record, &mut closed)?;
                    anyhow::bail!("后台任务启动失败: {error}");
                }
            };
            let record = Arc::new(Mutex::new(record));
            let (stop, mut stop_rx) = watch::channel(false);
            let worker = Arc::new(tokio::sync::Mutex::new(None));
            let registration = Registration((root.clone(), id.clone()));
            let live = LiveJob {
                stop: stop.clone(),
                worker: worker.clone(),
                record: record.clone(),
                output: Arc::new(Mutex::default()),
                persist: Arc::new(Mutex::new(true)),
                owner: Arc::downgrade(&self.background_accepting),
                progress: watch::channel(()).0,
            };
            let persist = live.persist.clone();
            let capture = Capture {
                record,
                output: live.output.clone(),
                progress: live.progress.clone(),
                store: self.store.clone(),
                stop: stop.clone(),
                limit: limits.max_output_bytes,
                persist: persist.clone(),
                events: self.events.clone(),
                published_at: Mutex::new(None),
                runner: Mutex::new(Some(runner)),
            };
            // Publish only after the live registry owns this job. Otherwise a fast
            // reconnect can observe the persisted `running` row without its live
            // handle and conservatively mark it interrupted.
            active.insert((root, id.clone()), live);
            capture.publish("terminal.started", &capture.record.lock());
            let handle = tokio::spawn(async move {
                let _registration = registration;
                let outcome = process
                    .run(
                        Some(deadline),
                        async {
                            tokio::select! {
                                _ = crate::round_trace::wait_for_cancel(cancellation) => {},
                                _ = stop_rx.wait_for(|stop| *stop) => {},
                            }
                        },
                        |stream, bytes| capture.push(stream, bytes, false),
                    )
                    .await;
                for stream in [Stream::Stdout, Stream::Stderr] {
                    capture.push(stream, &[], true);
                }
                capture.finish_outcome(CapturedOutcome::Process(&outcome));
            });
            *worker.try_lock().expect("new worker slot") = Some(handle);
            Ok(format!("后台任务已启动：taskId={id}\n命令：{cmd}\n截止：{seconds}s；用 terminal(op=\"poll\", taskId=\"{id}\") 查看输出；op=\"kill\" 终止。"))
        };
        match started() {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error.to_string()),
        }
    }

    fn interactive_key(&self, session: &str, id: &str) -> anyhow::Result<(JobKey, PathBuf)> {
        anyhow::ensure!(
            id.starts_with("pty-")
                && id.len() <= 128
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "后台任务不存在或不属于当前会话"
        );
        Ok((
            (root(&self.store)?, id.into()),
            self.workspace_for_session(session).canonicalize()?,
        ))
    }

    fn stored_interactive(
        &self,
        session: &str,
        id: &str,
        workspace: &Path,
    ) -> anyhow::Result<TerminalJobRecord> {
        let record = self
            .store
            .get_terminal_job(id)?
            .ok_or_else(|| anyhow::anyhow!("后台任务不存在或不属于当前会话"))?;
        require_owner(&record, session, workspace, id)?;
        Ok(record)
    }

    fn read_interactive<T>(
        &self,
        session: &str,
        id: &str,
        read: impl FnOnce(&TerminalJobRecord, &OutputLog) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let (key, workspace) = self.interactive_key(session, id)?;
        let jobs = interactive_jobs().lock();
        if let Some(live) = jobs.get(&key).cloned() {
            drop(jobs);
            let record = live.record.lock();
            let persistent = live.persist.lock();
            require_owner(&record, session, &workspace, id)?;
            anyhow::ensure!(*persistent, "后台任务不存在或不属于当前会话");
            let log = OutputLog::read(&self.store, id)?;
            log.validate(&record)?;
            return read(&record, &log);
        }
        drop(jobs);
        let mut record = self.stored_interactive(session, id, &workspace)?;
        if record.status == "running" {
            recover_interrupted(&self.store, &mut record)?;
            require_owner(&record, session, &workspace, id)?;
        }
        let log = OutputLog::read(&self.store, id)?;
        log.validate(&record)?;
        read(&record, &log)
    }

    fn interactive_progress(
        &self,
        session: &str,
        id: &str,
        cursor: u64,
    ) -> anyhow::Result<Option<watch::Receiver<()>>> {
        let (key, workspace) = self.interactive_key(session, id)?;
        let jobs = interactive_jobs().lock();
        let Some(live) = jobs.get(&key).cloned() else {
            return Ok(None);
        };
        let record = live.record.lock();
        require_owner(&record, session, &workspace, id)?;
        anyhow::ensure!(*live.persist.lock(), "后台任务不存在或不属于当前会话");
        Ok((record.status == "running"
            && record.output_end_byte == Some(cursor)
            && record.error.is_none())
        .then(|| live.progress.subscribe()))
    }

    pub(super) fn write_interactive(&self, session: &str, id: &str, data: &str) -> ToolResult {
        let write = || -> anyhow::Result<String> {
            let live = self.authorized_interactive(session, id, true)?;
            #[cfg(unix)]
            {
                let size = live.control.write(&live.stop, data.as_bytes(), false)?;
                Ok(format!(
                    "已向交互终端写入 {size} 字节（不代表程序已处理）。"
                ))
            }
            #[cfg(not(unix))]
            {
                let _ = (live, data);
                anyhow::bail!("当前平台没有可中断的PTY输入实现");
            }
        };
        match write() {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error.to_string()),
        }
    }

    /// 授权时只取内存快照；返回前释放registry/record/persist，所有PTY I/O在其后进行。
    fn authorized_interactive(
        &self,
        session: &str,
        id: &str,
        running: bool,
    ) -> anyhow::Result<LiveInteractiveJob> {
        let (key, workspace) = self.interactive_key(session, id)?;
        let live = interactive_jobs()
            .lock()
            .get(&key)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("后台任务不存在或不属于当前会话"))?;
        {
            let record = live.record.lock();
            let persistent = live.persist.lock();
            require_owner(&record, session, &workspace, id)?;
            anyhow::ensure!(*persistent, "后台任务不存在或不属于当前会话");
            anyhow::ensure!(
                !running || record.status == "running",
                "交互终端已结束，不能再操作输入/尺寸"
            );
        }
        Ok(live)
    }

    pub(super) fn resize_interactive(
        &self,
        session: &str,
        id: &str,
        cols: u64,
        rows: u64,
    ) -> ToolResult {
        let resize = || -> anyhow::Result<String> {
            anyhow::ensure!((1..=500).contains(&cols), "cols 必须为 1..500");
            anyhow::ensure!((1..=200).contains(&rows), "rows 必须为 1..200");
            let live = self.authorized_interactive(session, id, true)?;
            anyhow::ensure!(!*live.stop.borrow(), "交互终端正在收束，不能调整尺寸");
            let master = live
                .control
                .master
                .try_lock()
                .ok_or_else(|| anyhow::anyhow!("PTY尺寸操作忙，请稍后读取状态"))?;
            master.resize(portable_pty::PtySize {
                rows: rows as u16,
                cols: cols as u16,
                pixel_width: 0,
                pixel_height: 0,
            })?;
            Ok(format!("交互终端尺寸已调整为 {cols}x{rows}。"))
        };
        match resize() {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error.to_string()),
        }
    }

    pub(super) fn eof_interactive(&self, session: &str, id: &str) -> ToolResult {
        let close = || -> anyhow::Result<String> {
            let live = self.authorized_interactive(session, id, true)?;
            #[cfg(unix)]
            {
                let eof = live.control.io.canonical_eof()?;
                // canonical行纪律才有EOF语义；不隐式补换行，raw模式明确拒绝。
                live.control.write(&live.stop, &[eof, eof], true)?;
                Ok("已发送canonical EOF并关闭本任务输入（不代表程序已退出）。".into())
            }
            #[cfg(not(unix))]
            {
                let _ = live;
                anyhow::bail!("当前平台没有可中断的PTY EOF实现");
            }
        };
        match close() {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error.to_string()),
        }
    }

    pub(super) fn poll_interactive(&self, session: &str, id: &str) -> ToolResult {
        let read = self.read_interactive(session, id, |record, log| {
            Ok(format!(
                "{}\n工作区：{}\n—— 交互终端输出尾部（cursor={} 起可分页）——\n{}",
                status(record),
                record.workspace,
                log.range().start,
                log.tail_text(6000),
            ))
        });
        match read {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error.to_string()),
        }
    }

    pub(super) async fn poll_interactive_page(
        &self,
        session: &str,
        id: &str,
        request: PageRequest,
    ) -> ToolResult {
        let read = async {
            if request.wait_ms != 0 {
                let deadline = tokio::time::Instant::now() + Duration::from_millis(request.wait_ms);
                let cancelled = crate::round_trace::wait_for_cancel(
                    crate::round_trace::subscribe_cancel(session),
                );
                tokio::pin!(cancelled);
                if let Some(mut progress) =
                    self.interactive_progress(session, id, request.cursor)?
                {
                    tokio::select! {
                        biased;
                        _ = &mut cancelled => anyhow::bail!("本轮已取消，停止等待交互终端输出"),
                        _ = progress.changed() => {},
                        _ = tokio::time::sleep_until(deadline) => {},
                    }
                }
            }
            self.read_interactive(session, id, |record, log| {
                Ok(serde_json::to_string(&BackgroundPage {
                    task_id: &record.id,
                    workspace: &record.workspace,
                    status: &record.status,
                    exit_code: record.exit_code,
                    error: record.error.as_deref(),
                    action_phase: &record.action_phase,
                    action_started_at_ms: record.action_started_at_ms,
                    action_finished_at_ms: record.action_finished_at_ms,
                    effect_state: &record.effect_state,
                    receipt_recorded_at_ms: record.receipt_recorded_at_ms,
                    verification_action: record.verification_action.as_deref(),
                    output: log.page(record, request)?,
                })?)
            })
        };
        match read.await {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error.to_string()),
        }
    }

    pub(super) async fn kill_interactive(&self, session: &str, id: &str) -> ToolResult {
        match self.authorized_interactive(session, id, false) {
            Err(error) => ToolResult::err(error.to_string()),
            Ok(live) => match stop_interactive_and_wait(live).await {
                Ok(()) => self.poll_interactive(session, id),
                Err(error) => ToolResult::err(error.to_string()),
            },
        }
    }

    fn visible_background_records(&self, session: &str) -> anyhow::Result<Vec<TerminalJobRecord>> {
        let root = root(&self.store)?;
        let workspace = self.workspace_for_session(session).canonicalize()?;
        let coordination = evidence_coordination(&root);
        let mut closed = coordination.lock();
        let foreground = foreground_jobs().lock();
        let active = live_jobs().lock();
        let interactive = interactive_jobs().lock();
        let mut records = self.store.list_terminal_jobs()?;
        records.retain(|record| {
            record.session_id == session
                && (record.id.starts_with("bg-") || record.id.starts_with("pty-"))
                && std::path::Path::new(&record.workspace) == workspace.as_path()
        });
        for record in &mut records {
            if let Some(live) = active.get(&(root.clone(), record.id.clone())) {
                *record = live.record.lock().clone();
            } else if let Some(live) = interactive.get(&(root.clone(), record.id.clone())) {
                *record = live.record.lock().clone();
            } else if record.status == "running" {
                recover_interrupted_locked(
                    &self.store,
                    record,
                    foreground.contains(&(root.clone(), record.id.clone())),
                    &mut closed,
                    RecoveryWrite::IfOpen,
                )?;
            }
        }
        records.sort_by_key(|record| std::cmp::Reverse(record.started_at_ms));
        Ok(records)
    }

    pub fn terminal_job_snapshots(
        &self,
        session: &str,
    ) -> anyhow::Result<Vec<TerminalJobSnapshot>> {
        Ok(self
            .visible_background_records(session)?
            .iter()
            .take(32)
            .map(TerminalJobSnapshot::from)
            .collect())
    }

    pub(super) fn poll_background(&self, session: &str, id: &str) -> ToolResult {
        let read = || -> anyhow::Result<String> {
            self.read_background(session, id, |record, log| {
                let range = log.range();
                let truncation = if range.start > 0 {
                    format!("，已截断前 {} 字节", range.start)
                } else if record.output_truncated {
                    "，旧日志已截断，丢失字节数未知".into()
                } else {
                    String::new()
                };
                Ok(format!(
                    "{}\n工作区：{}\n—— 输出尾部（日志保留 {} 字节{}；cursor={} 起可分页）——\n{}",
                    status(record),
                    record.workspace,
                    range.end - range.start,
                    truncation,
                    range.start,
                    log.tail_text(6000),
                ))
            })
        };
        match read() {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error.to_string()),
        }
    }

    /// 读取已授权任务及同一状态快照的日志。活作业读时持有该作业记录锁，
    /// 终态恢复由同根证据锁重读/CAS；进入恢复前必须先释放注册锁。
    fn read_background<T>(
        &self,
        session: &str,
        id: &str,
        read: impl FnOnce(&TerminalJobRecord, &OutputLog) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let (key, workspace) = self.background_key(session, id)?;
        let jobs = live_jobs().lock();
        if let Some(live) = jobs.get(&key).cloned() {
            drop(jobs);
            let output = live.output.lock();
            let record = live.record.lock();
            let persistent = live.persist.lock();
            require_owner(&record, session, &workspace, id)?;
            anyhow::ensure!(*persistent, "后台任务不存在或不属于当前会话");
            let log = OutputLog::read(&self.store, id)?;
            log.validate(&record)?;
            drop(output);
            return read(&record, &log);
        }
        drop(jobs);
        let mut record = self.stored_background(session, id, &workspace)?;
        if record.status == "running" {
            recover_interrupted(&self.store, &mut record)?;
            require_owner(&record, session, &workspace, id)?;
        }
        let log = OutputLog::read(&self.store, id)?;
        log.validate(&record)?;
        read(&record, &log)
    }

    fn background_key(&self, session: &str, id: &str) -> anyhow::Result<(JobKey, PathBuf)> {
        // 兼容原短 taskId，但不允许路径分隔符或 FsDb 文件名别名。
        anyhow::ensure!(
            id.starts_with("bg-")
                && id.len() <= 128
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "后台任务不存在或不属于当前会话"
        );
        Ok((
            (root(&self.store)?, id.into()),
            self.workspace_for_session(session).canonicalize()?,
        ))
    }

    fn stored_background(
        &self,
        session: &str,
        id: &str,
        workspace: &Path,
    ) -> anyhow::Result<TerminalJobRecord> {
        let record = self
            .store
            .get_terminal_job(id)?
            .ok_or_else(|| anyhow::anyhow!("后台任务不存在或不属于当前会话"))?;
        require_owner(&record, session, workspace, id)?;
        Ok(record)
    }

    fn background_progress(
        &self,
        session: &str,
        id: &str,
        cursor: u64,
    ) -> anyhow::Result<Option<watch::Receiver<()>>> {
        let (key, workspace) = self.background_key(session, id)?;
        let jobs = live_jobs().lock();
        let Some(live) = jobs.get(&key) else {
            return Ok(None);
        };
        let record = live.record.lock();
        require_owner(&record, session, &workspace, id)?;
        anyhow::ensure!(*live.persist.lock(), "后台任务不存在或不属于当前会话");
        // 和更新端共用记录锁，保证不会错过「检查末尾 → 订阅」间的输出/退出。
        Ok((record.status == "running"
            && record.output_end_byte == Some(cursor)
            && record.error.is_none())
        .then(|| live.progress.subscribe()))
    }

    pub(super) async fn poll_background_page(
        &self,
        session: &str,
        id: &str,
        request: PageRequest,
    ) -> ToolResult {
        let read = async {
            if request.wait_ms != 0 {
                let deadline = tokio::time::Instant::now() + Duration::from_millis(request.wait_ms);
                let cancelled = crate::round_trace::wait_for_cancel(
                    crate::round_trace::subscribe_cancel(session),
                );
                tokio::pin!(cancelled);
                if let Some(mut progress) = self.background_progress(session, id, request.cursor)? {
                    tokio::select! {
                        biased;
                        _ = &mut cancelled => anyhow::bail!("本轮已取消，停止等待后台输出"),
                        _ = progress.changed() => {},
                        _ = tokio::time::sleep_until(deadline) => {},
                    }
                }
            }
            self.read_background(session, id, |record, log| {
                Ok(serde_json::to_string(&BackgroundPage {
                    task_id: &record.id,
                    workspace: &record.workspace,
                    status: &record.status,
                    exit_code: record.exit_code,
                    error: record.error.as_deref(),
                    action_phase: &record.action_phase,
                    action_started_at_ms: record.action_started_at_ms,
                    action_finished_at_ms: record.action_finished_at_ms,
                    effect_state: &record.effect_state,
                    receipt_recorded_at_ms: record.receipt_recorded_at_ms,
                    verification_action: record.verification_action.as_deref(),
                    output: log.page(record, request)?,
                })?)
            })
        };
        match read.await {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error.to_string()),
        }
    }

    pub(super) fn list_background(&self, session: &str) -> ToolResult {
        match self.visible_background_records(session) {
            Err(error) => ToolResult::err(error.to_string()),
            Ok(records) if records.is_empty() => ToolResult::ok("当前会话无后台任务。"),
            Ok(records) => ToolResult::ok(
                records
                    .iter()
                    .map(|record| {
                        let preview = record.output_preview.trim().replace('\n', " ⏎ ");
                        let tail = if preview.is_empty() { "（暂无）" } else { &preview };
                        let start = record.output_end_byte.map_or(0, |end| end.saturating_sub(record.output_bytes as u64));
                        let end = record.output_end_byte.unwrap_or(record.output_bytes as u64);
                        let command: String = record.command.chars().take(200).collect();
                        let ellipsis = if command.len() < record.command.len() { "…" } else { "" };
                        format!(
                            "[taskId={}] {command}{ellipsis} [{}]\n   工作区：{}；输出范围 [{start}, {end})\n   输出尾：{tail}",
                            record.id,
                            status(record),
                            record.workspace,
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        }
    }

    pub(super) async fn kill_background(&self, session: &str, id: &str) -> ToolResult {
        let lookup = || -> anyhow::Result<Option<LiveJob>> {
            let (key, workspace) = self.background_key(session, id)?;
            let jobs = live_jobs().lock();
            let live = jobs.get(&key).cloned();
            if let Some(live) = &live {
                require_owner(&live.record.lock(), session, &workspace, id)?;
                anyhow::ensure!(*live.persist.lock(), "后台任务不存在或不属于当前会话");
            } else {
                self.stored_background(session, id, &workspace)?;
            }
            Ok(live)
        };
        match lookup() {
            Err(error) => ToolResult::err(error.to_string()),
            Ok(None) => self.poll_background(session, id),
            Ok(Some(live)) => match stop_and_wait(live).await {
                Ok(()) => self.poll_background(session, id),
                Err(error) => ToolResult::err(error.to_string()),
            },
        }
    }

    pub(crate) fn cancel_background_session(&self, session: &str) {
        if let Ok(root) = root(&self.store) {
            for ((other, _), live) in live_jobs().lock().iter() {
                if *other == root && live.record.lock().session_id == session {
                    live.stop.send_replace(true);
                }
            }
            let interactive: Vec<_> = interactive_jobs()
                .lock()
                .iter()
                .filter(|((other, _), live)| {
                    *other == root && live.record.lock().session_id == session
                })
                .map(|(_, live)| live.clone())
                .collect();
            for live in interactive {
                request_interactive_stop(&live.control, &live.stop);
            }
        }
    }

    pub(crate) fn delete_session_with_background(&self, session: &str) -> anyhow::Result<()> {
        let root = root(&self.store)?;
        // 正常停止保留输出；删除才禁止迟到写入。删除期间不得为同一会话启动新任务。
        let jobs = live_jobs().lock();
        for ((other, _), live) in jobs.iter() {
            if *other == root && live.record.lock().session_id == session {
                *live.persist.lock() = false;
                live.stop.send_replace(true);
            }
        }
        let interactive = interactive_jobs().lock();
        let mut stopped = Vec::new();
        for ((other, _), live) in interactive.iter() {
            if *other == root && live.record.lock().session_id == session {
                *live.persist.lock() = false;
                live.control.input_closed.store(true, Ordering::Release);
                live.stop.send_replace(true);
                stopped.push(live.clone());
            }
        }
        let deleted = self.store.delete_session(session);
        drop(interactive);
        drop(jobs);
        for live in stopped {
            request_interactive_stop(&live.control, &live.stop);
        }
        deleted
    }

    pub(crate) fn stop_owned_background(&self) {
        self.background_accepting.store(false, Ordering::Release);
        let Ok(root) = root(&self.store) else {
            return;
        };
        let owner = Arc::downgrade(&self.background_accepting);
        let jobs = live_jobs()
            .lock()
            .iter()
            .filter(|((other, _), live)| *other == root && live.owner.ptr_eq(&owner))
            .map(|(_, live)| live.clone())
            .collect::<Vec<_>>();
        for live in jobs {
            live.stop.send_replace(true);
        }
        let interactive = interactive_jobs()
            .lock()
            .iter()
            .filter(|((other, _), live)| *other == root && live.owner.ptr_eq(&owner))
            .map(|(_, live)| live.clone())
            .collect::<Vec<_>>();
        for live in interactive {
            request_interactive_stop(&live.control, &live.stop);
        }
    }

    /// 与启动方同用live→interactive边界：关闭全部原owner后才扫描，不存在扫空后迟到spawn。
    fn close_background_admission(
        &self,
    ) -> anyhow::Result<(Vec<LiveJob>, Vec<LiveInteractiveJob>)> {
        self.background_accepting.store(false, Ordering::Release);
        let root = root(&self.store)?;
        let active = live_jobs().lock();
        let interactive = interactive_jobs().lock();
        let registered = admissions().lock();
        shutdown_roots().lock().insert(root.clone());
        if let Some(values) = registered.get(&root) {
            for value in values.iter().filter_map(Weak::upgrade) {
                value.store(false, Ordering::Release);
            }
        }
        Ok((
            active
                .iter()
                .filter(|((other, _), _)| *other == root)
                .map(|(_, live)| live.clone())
                .collect(),
            interactive
                .iter()
                .filter(|((other, _), _)| *other == root)
                .map(|(_, live)| live.clone())
                .collect(),
        ))
    }

    /// 关闭准入并等待此数据根的全部活动后台终端；不重放或操作任何旧 PID。
    pub async fn shutdown_background(&self) -> anyhow::Result<()> {
        let (jobs, interactive) = self.close_background_admission()?;
        for live in &jobs {
            live.stop.send_replace(true);
        }
        for live in &interactive {
            request_interactive_stop(&live.control, &live.stop);
        }
        // 两类都先发停止、都收束；一种失败不能跳过另一种清理。
        let (ordinary, pty) = tokio::join!(
            futures_util::future::join_all(jobs.into_iter().map(stop_and_wait)),
            futures_util::future::join_all(interactive.into_iter().map(stop_interactive_and_wait))
        );
        let failures: Vec<_> = ordinary
            .into_iter()
            .chain(pty)
            .filter_map(Result::err)
            .map(|error| error.to_string())
            .collect();
        anyhow::ensure!(
            failures.is_empty(),
            "后台清理未全部确认：{}",
            failures.join("；")
        );
        Ok(())
    }
}

fn require_owner(
    record: &TerminalJobRecord,
    session: &str,
    workspace: &Path,
    id: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        record.id == id
            && record.session_id == session
            && Path::new(&record.workspace) == workspace,
        "后台任务不存在或不属于当前会话"
    );
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BackgroundPage<'a> {
    task_id: &'a str,
    workspace: &'a str,
    status: &'a str,
    exit_code: Option<i32>,
    error: Option<&'a str>,
    action_phase: &'a str,
    action_started_at_ms: Option<u64>,
    action_finished_at_ms: Option<u64>,
    effect_state: &'a str,
    receipt_recorded_at_ms: Option<u64>,
    verification_action: Option<&'a str>,
    #[serde(flatten)]
    output: super::terminal_output::OutputPage<'a>,
}

impl Drop for ToolGateway {
    fn drop(&mut self) {
        // 各代 gateway 只取消自身启动的任务；共享数据根下其他活网关保持服务。
        self.stop_owned_background();
    }
}

fn request_interactive_stop(control: &Arc<InteractiveControl>, stop: &watch::Sender<bool>) {
    stop.send_replace(true);
    control.input_closed.store(true, Ordering::Release);
    #[cfg(unix)]
    if let Err(error) = control.child.lock().signal() {
        eprintln!("[terminal] PTY 原进程组终止请求失败: {error}");
    }
}

async fn stop_interactive_and_wait(live: LiveInteractiveJob) -> anyhow::Result<()> {
    request_interactive_stop(&live.control, &live.stop);
    tokio::time::timeout(STOP_TIMEOUT, async {
        let mut worker = live.worker.lock().await;
        if let Some(handle) = worker.as_mut() {
            handle.await?;
            worker.take();
        }
        #[cfg(unix)]
        {
            // cleanup到时仍未reap的任务保留原handle/并发槽；后续显式stop只再做非阻塞回收。
            let reaped = live.control.child.lock().try_reap()?.is_some();
            anyhow::ensure!(
                reaped,
                "原PTY child尚未回收；保留隔离handle和并发槽，不能宣称已停止"
            );
            let mut jobs = interactive_jobs().lock();
            if jobs
                .get(&live.key)
                .is_some_and(|current| Arc::ptr_eq(&current.control, &live.control))
            {
                jobs.remove(&live.key);
            }
        }
        let record = live.record.lock().clone();
        anyhow::ensure!(record.status != "running", "交互终端终止尚未确认");
        anyhow::ensure!(
            record.action_phase == "completed" && record.receipt_recorded_at_ms.is_some(),
            "PTY清理或耐久回执未确认：{}",
            record.error.as_deref().unwrap_or("unknown")
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("交互终端终止已请求，但等待清理超时"))??;
    Ok(())
}

#[cfg(unix)]
struct PtyCleanupBudget {
    drain_until: tokio::time::Instant,
    reap_until: tokio::time::Instant,
}

#[cfg(unix)]
impl PtyCleanupBudget {
    fn new(now: tokio::time::Instant) -> Self {
        Self {
            drain_until: now + PTY_DRAIN_TIMEOUT,
            reap_until: now + PTY_REAP_TIMEOUT,
        }
    }

    fn expired(
        &self,
        now: tokio::time::Instant,
        reaped: bool,
        drained: bool,
        input_idle: bool,
    ) -> Option<&'static str> {
        if now >= self.reap_until && !reaped {
            Some("原PTY child未在回收时限内退出，保留原handle隔离")
        } else if now >= self.reap_until && !input_idle {
            Some("原PTY输入尚未收束，不能确认清理")
        } else if now >= self.drain_until && !drained {
            Some("PTY slave仍被持有或输出未排空；有界drain到期，清理未知")
        } else {
            None
        }
    }
}

/// 同一原fd非阻塞read与原child的WNOWAIT/try_wait轮询相互独立；没有blocking worker可脱缰。
#[cfg(unix)]
async fn run_interactive_job(
    mut registration: InteractiveRegistration,
    capture: Arc<Capture>,
    control: Arc<InteractiveControl>,
    deadline: tokio::time::Instant,
) {
    let mut cleanup = None::<PtyCleanupBudget>;
    let mut end = None;
    let mut status = None;
    let mut errors = Vec::new();
    let mut drained = false;
    let mut drain_bytes = 0;
    let mut wait_failed = false;
    let mut bytes = [0u8; 8192];
    loop {
        let now = tokio::time::Instant::now();
        if end.is_none() {
            if *capture.stop.borrow()
                || control
                    .cancellation
                    .as_ref()
                    .is_some_and(|cancel| *cancel.borrow())
            {
                end = Some(InteractiveEnd::Cancelled);
            } else if now >= deadline {
                end = Some(InteractiveEnd::TimedOut);
            }
        }
        if cleanup.is_none() {
            let observed = control.child.lock().exited();
            let exited = match observed {
                Ok(exited) => exited,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => false,
                Err(error) => {
                    errors.push(format!("原PTY child探测失败：{error}"));
                    end = Some(InteractiveEnd::Failed("原child状态不可确认".into()));
                    true
                }
            };
            if end.is_some() || exited || !errors.is_empty() {
                control.input_closed.store(true, Ordering::Release);
                if let Err(error) = control.child.lock().signal() {
                    errors.push(format!("原PTY进程组终止失败：{error}"));
                }
                cleanup = Some(PtyCleanupBudget::new(now));
                // 运行中一度EIO/EOF不能代替child退出后的最终drain（slave可能被重新打开）。
                drained = false;
            }
        }

        // 每轮最多64KB，持续输出也不能饿死取消/截止/child探测。
        if !drained {
            for _ in 0..8 {
                let available = if cleanup.is_some() {
                    PTY_DRAIN_BYTES - drain_bytes
                } else {
                    bytes.len()
                };
                if available == 0 {
                    errors.push("PTY最终输出超过有界drain上限；清理未知".into());
                    drained = true;
                    break;
                }
                let limit = bytes.len().min(available);
                match control.io.read(&mut bytes[..limit]) {
                    Ok(0) => {
                        drained = cleanup.is_some();
                        break;
                    }
                    Ok(size) => {
                        if cleanup.is_some() {
                            drain_bytes += size;
                        }
                        capture.push(Stream::Stdout, &bytes[..size], false);
                    }
                    Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                        drained = cleanup.is_some();
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => break,
                    Err(error) => {
                        errors.push(format!("PTY输出读取失败：{error}"));
                        drained = true;
                        break;
                    }
                }
            }
        }

        if let Some(budget) = &cleanup {
            if status.is_none() && !wait_failed {
                match control.child.lock().try_reap() {
                    Ok(observed) => status = observed,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        errors.push(format!("原PTY child回收失败：{error}"));
                        wait_failed = true;
                    }
                }
            }
            let input_idle = control.input.try_lock().is_some();
            if let Some(error) = budget.expired(
                tokio::time::Instant::now(),
                status.is_some(),
                drained,
                input_idle,
            ) {
                errors.push(error.into());
                // drain到期不影响继续回收child；但绝不因root exit=0而补签成功证明。
                drained = true;
                if tokio::time::Instant::now() >= budget.reap_until {
                    break;
                }
            }
            if status.is_some() && drained && input_idle {
                break;
            }
        }
        tokio::time::sleep(PTY_IO_TICK).await;
    }

    control.input_closed.store(true, Ordering::Release);
    if let Some(error) = control.input_error.lock().clone() {
        errors.push(error);
    }
    if let Some(error) = control.child.lock().signal_error.clone() {
        errors.push(error);
    }
    registration.reaped = status.is_some();
    let end = end.unwrap_or_else(|| match status {
        Some(status) => InteractiveEnd::Exited(status),
        None => InteractiveEnd::Failed("原PTY child回收未确认".into()),
    });
    capture.push(Stream::Stdout, &[], true);
    capture.finish_outcome(CapturedOutcome::Interactive(InteractiveOutcome {
        end,
        cleanup_error: (!errors.is_empty()).then(|| errors.join("；")),
    }));
}

async fn stop_and_wait(live: LiveJob) -> anyhow::Result<()> {
    live.stop.send_replace(true);
    tokio::time::timeout(STOP_TIMEOUT, async {
        let mut worker = live.worker.lock().await;
        if let Some(handle) = worker.as_mut() {
            handle.await?;
            worker.take();
        }
        let record = live.record.lock().clone();
        anyhow::ensure!(record.status != "running", "后台终止尚未确认");
        anyhow::ensure!(
            record.status != "failed",
            "后台清理失败: {:?}",
            record.error
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("后台终止已请求，但等待清理超时"))?
}

fn status(record: &TerminalJobRecord) -> String {
    let base = match record.status.as_str() {
        "running" => format!(
            "运行中（剩余约 {}s）",
            record
                .deadline_at_ms
                .saturating_sub(now_ms())
                .div_ceil(1000)
        ),
        "exited" if record.exit_code == Some(0) => "已完成（exit=0）".into(),
        "exited" => format!("已结束（exit={}）", record.exit_code.unwrap_or(-1)),
        "cancelled" => "已取消并回收".into(),
        "timedOut" => "已超时并回收".into(),
        "interrupted" => format!(
            "已中断{}：{}{}",
            if record.effect_state == "unknown" {
                "（外部效果待核验，禁止自动重放）"
            } else {
                ""
            },
            record.error.as_deref().unwrap_or_default(),
            record
                .verification_action
                .as_deref()
                .map(|action| format!("；{action}"))
                .unwrap_or_default()
        ),
        _ => format!(
            "执行失败：{}",
            record.error.as_deref().unwrap_or("未知终态")
        ),
    };
    match record.verification_action.as_deref() {
        Some(action) if record.status != "interrupted" => {
            format!("{base}；外部效果待核验：{action}")
        }
        _ => base,
    }
}

#[cfg(all(test, unix))]
#[path = "../learning_candidates/terminal_receipt_store_tests.rs"]
mod learning_receipt_store_tests;

#[cfg(all(test, unix))]
#[path = "terminal_job_proof_tests.rs"]
mod terminal_job_proof_tests;

#[cfg(test)]
mod activity_tests {
    use super::*;

    #[tokio::test]
    async fn background_terminal_publishes_session_scoped_lifecycle_and_output() {
        let root =
            std::env::temp_dir().join(format!("exm-terminal-events-{}", crate::types::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Arc::new(Store::open(root.join("data")).unwrap());
        let registry =
            Arc::new(crate::registry::LocalRegistry::new(root.join("entities")).unwrap());
        let (events, mut receiver) = tokio::sync::broadcast::channel(64);
        let gateway = ToolGateway::new(
            &root,
            store,
            registry,
            events,
            crate::config::SecurityConfig::default(),
        );
        let session = "terminal-activity-session";
        let result = gateway.start_background_at(
            "printf activity-output",
            session,
            Some(3),
            root.clone(),
            false,
        );
        assert!(result.ok, "{}", result.error.unwrap_or_default());
        let id = result
            .output
            .split("taskId=")
            .nth(1)
            .and_then(|value| value.split_whitespace().next())
            .expect("启动结果应包含 task id")
            .to_string();

        let mut saw_started = false;
        let mut saw_finished = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(event) = receiver.recv().await {
                assert_eq!(event.session_id, session);
                if event.payload["taskId"] != id {
                    continue;
                }
                match event.kind.as_str() {
                    "terminal.started" => saw_started = true,
                    "terminal.finished" => {
                        assert!(saw_started, "终态事件不可先于启动事件");
                        assert_eq!(event.payload["status"], "exited");
                        assert_eq!(event.payload["exitCode"], 0);
                        assert!(event.payload["outputPreview"]
                            .as_str()
                            .unwrap()
                            .contains("activity-output"));
                        saw_finished = true;
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("后台终态事件应在有界时间内到达");
        assert!(saw_started && saw_finished);
        let jobs = gateway.terminal_job_snapshots(session).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].task_id, id);
        assert!(jobs[0].output_preview.contains("activity-output"));
        assert_eq!(jobs[0].action_phase, "completed");
        assert_eq!(jobs[0].effect_state, "possible");
        assert!(jobs[0].receipt_recorded_at_ms.is_some());
        assert!(jobs[0].verification_action.is_none());
        assert!(gateway
            .terminal_job_snapshots("another-session")
            .unwrap()
            .is_empty());
        drop(gateway);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interactive_terminal_round_trips_input_resize_eof_and_kill() {
        let root =
            std::env::temp_dir().join(format!("exm-terminal-pty-{}", crate::types::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Arc::new(Store::open(root.join("data")).unwrap());
        let registry =
            Arc::new(crate::registry::LocalRegistry::new(root.join("entities")).unwrap());
        let (events, _receiver) = tokio::sync::broadcast::channel(64);
        let gateway = ToolGateway::new(
            &root,
            store,
            registry,
            events,
            crate::config::SecurityConfig::default(),
        );
        let session = "terminal-pty-session";
        let result = gateway.start_interactive_at(
            "printf 'ready\\n'; IFS= read line; printf 'got:%s\\n' \"$line\"",
            session,
            Some(5),
            root.clone(),
            false,
        );
        assert!(result.ok, "{}", result.error.unwrap_or_default());
        let id = result
            .output
            .split("taskId=")
            .nth(1)
            .and_then(|value| value.split_whitespace().next())
            .expect("启动结果应包含 PTY task id")
            .to_string();
        assert!(id.starts_with("pty-"));
        assert!(gateway.resize_interactive(session, &id, 100, 30).ok);
        assert!(gateway.write_interactive(session, &id, "hello\n").ok);

        let mut output = String::new();
        for _ in 0..50 {
            let polled = gateway.poll_interactive(session, &id);
            assert!(polled.ok, "{}", polled.error.unwrap_or_default());
            output = polled.output;
            if output.contains("got:hello") && output.contains("已完成") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(output.contains("ready"), "PTY 未回读启动输出: {output}");
        assert!(output.contains("got:hello"), "PTY 未回读输入: {output}");

        let final_output = gateway.poll_interactive(session, &id);
        assert!(final_output.ok);
        assert!(final_output.output.contains("已完成"));
        drop(gateway);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interactive_terminal_eof_and_cancellation_are_bounded() {
        let root =
            std::env::temp_dir().join(format!("exm-terminal-pty-stop-{}", crate::types::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Arc::new(Store::open(root.join("data")).unwrap());
        let registry =
            Arc::new(crate::registry::LocalRegistry::new(root.join("entities")).unwrap());
        let (events, _receiver) = tokio::sync::broadcast::channel(64);
        let gateway = ToolGateway::new(
            &root,
            store,
            registry,
            events,
            crate::config::SecurityConfig::default(),
        );
        let session = "terminal-pty-stop-session";
        let result = gateway.start_interactive_at(
            "IFS= read line; printf 'eof:%s\\n' \"$line\"",
            session,
            Some(5),
            root.clone(),
            false,
        );
        assert!(result.ok, "{}", result.error.unwrap_or_default());
        let id = result
            .output
            .split("taskId=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        assert!(gateway.eof_interactive(session, id).ok);
        for _ in 0..50 {
            let polled = gateway.poll_interactive(session, id);
            assert!(polled.ok, "{}", polled.error.unwrap_or_default());
            if polled.output.contains("已完成") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let result =
            gateway.start_interactive_at("sleep 30", session, Some(30), root.clone(), false);
        assert!(result.ok, "{}", result.error.unwrap_or_default());
        let id = result
            .output
            .split("taskId=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        let stopped = tokio::time::timeout(
            Duration::from_secs(3),
            gateway.kill_interactive(session, id),
        )
        .await
        .expect("PTY 取消应在有界时间内完成");
        assert!(stopped.ok, "{}", stopped.error.unwrap_or_default());
        assert!(stopped.output.contains("已取消"));
        drop(gateway);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(all(test, unix))]
#[path = "terminal_pty_boundary_tests.rs"]
mod terminal_pty_boundary_tests;
