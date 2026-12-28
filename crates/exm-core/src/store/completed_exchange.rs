//! 完成问答的宿主依据：只接受入口及最终写入点显式交出的消息引用。
//! task-local 隔离真实出队尝试；工具、流式、后台任务和其他会话不会自动继承。
//! 这里不推算旧问答、不推进压缩周期，也不授予历史或模型调用权限。

use super::Store;
use crate::types::{new_id, ChatMessage, CompletionReason, MessageRole, TurnSnapshot};
use anyhow::{ensure, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, future::Future, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum InputKind {
    Interactive,
    Dequeued,
}

impl InputKind {
    fn accepts(self, message: &ChatMessage) -> bool {
        message.role == MessageRole::User
            && match self {
                Self::Interactive => message
                    .agent_id
                    .as_deref()
                    .is_none_or(|id| id.starts_with("im:")),
                Self::Dequeued => message.agent_id.as_deref() == Some("queue:auto"),
            }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InputReference {
    id: String,
    kind: InputKind,
}

/// 只放进私有检查点seal，不新增API字段；唯一快照身份、来源和原文前缀由seal共同封存。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CompletedExchange {
    attempt_id: String,
    before: usize,
    inputs: Vec<InputReference>,
    reply_id: String,
    prior_history: Option<String>,
}

/// 一次完整读取只建立一份引用索引，历史视图不按每份快照反复扫描整段原文。
pub(crate) struct EvidenceRows<'a> {
    session: &'a str,
    rows: &'a [ChatMessage],
    positions: BTreeMap<&'a str, usize>,
}

impl<'a> EvidenceRows<'a> {
    pub(crate) fn new(session: &'a str, rows: &'a [ChatMessage]) -> Result<Self> {
        let mut positions = BTreeMap::new();
        for (index, row) in rows.iter().enumerate() {
            ensure!(
                row.session_id == session && positions.insert(row.id.as_str(), index).is_none(),
                "完整问答原文跨会话或消息身份重复"
            );
        }
        Ok(Self {
            session,
            rows,
            positions,
        })
    }

    fn position(&self, id: &str, before: usize) -> Result<usize> {
        self.positions
            .get(id)
            .copied()
            .filter(|index| *index < before)
            .context("完整问答原消息不在该快照前缀内")
    }
}

impl CompletedExchange {
    pub(crate) fn attempt_id(&self) -> &str {
        &self.attempt_id
    }

    pub(crate) fn before(&self) -> usize {
        self.before
    }

    pub(crate) fn validate(&self, snapshot: &TurnSnapshot) -> Result<()> {
        ensure!(
            snapshot.status == "done" && self.before < snapshot.message_count,
            "完整问答缺少成功收束或新增消息"
        );
        ensure!(
            uuid::Uuid::parse_str(&self.attempt_id)
                .is_ok_and(|id| !id.is_nil() && id.to_string() == self.attempt_id),
            "问答尝试身份无效"
        );
        ensure!(
            !self.inputs.is_empty() && self.inputs.len() <= 8192,
            "完整问答输入引用缺失或超限"
        );
        let mut seen = std::collections::BTreeSet::new();
        for input in &self.inputs {
            crate::context_pruning::reference(&input.id)?;
            ensure!(seen.insert(input.id.as_str()), "完整问答输入引用重复");
        }
        crate::context_pruning::reference(&self.reply_id)?;
        ensure!(
            !seen.contains(self.reply_id.as_str()),
            "问答输入与答复不能是同一消息"
        );
        ensure!(
            self.prior_history
                .as_deref()
                .is_none_or(|version| version.len() == 64
                    && version
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))),
            "问答的原历史版本无效"
        );
        Ok(())
    }

    pub(crate) fn verify_rows(&self, snapshot: &TurnSnapshot, rows: &[ChatMessage]) -> Result<()> {
        let rows = rows
            .get(..snapshot.message_count)
            .context("完整问答所需的原文前缀缺失")?;
        self.verify_index(snapshot, &EvidenceRows::new(&snapshot.session_id, rows)?)
    }

    pub(crate) fn verify_index(
        &self,
        snapshot: &TurnSnapshot,
        index: &EvidenceRows<'_>,
    ) -> Result<()> {
        self.validate(snapshot)?;
        ensure!(
            index.session == snapshot.session_id && snapshot.message_count <= index.rows.len(),
            "完整问答索引与快照原会话或消息前缀不符"
        );
        let reply = index.position(&self.reply_id, snapshot.message_count)?;
        let message = &index.rows[reply];
        ensure!(
            reply >= self.before
                && matches!(message.role, MessageRole::Orchestrator | MessageRole::Unit)
                && is_delivered_statements(&message.statements),
            "最终答复不是本次完整的非空面向用户消息"
        );
        let mut previous_input = None;
        for input in &self.inputs {
            let position = index.position(&input.id, snapshot.message_count)?;
            let message = &index.rows[position];
            ensure!(
                position >= self.before
                    && previous_input.is_none_or(|previous| position > previous)
                    && position < reply
                    && input.kind.accepts(message)
                    && (!message.attachments.is_empty()
                        || message
                            .statements
                            .iter()
                            .any(|statement| !statement.text.trim().is_empty())),
                "输入不是本次答复之前的有效用户或实际出队消息"
            );
            previous_input = Some(position);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ExchangeStart {
    pub(crate) root: PathBuf,
    pub(crate) session: String,
    pub(crate) binding: String,
    pub(crate) generation: (String, String),
    pub(crate) history: Option<String>,
    pub(crate) before: usize,
    pub(crate) prefix: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Observation {
    pub(crate) start: ExchangeStart,
    attempt_id: String,
    inputs: Vec<InputReference>,
    reply: Option<String>,
    ambiguous: bool,
}

impl Observation {
    pub(crate) fn completed(&self, status: &str) -> Result<Option<CompletedExchange>> {
        if status != "done" || self.inputs.is_empty() || self.reply.is_none() {
            return Ok(None);
        }
        ensure!(
            !self.ambiguous,
            "问答的入口或最终答复引用冲突，不猜测完整问答"
        );
        Ok(Some(CompletedExchange {
            attempt_id: self.attempt_id.clone(),
            before: self.start.before,
            inputs: self.inputs.clone(),
            reply_id: self.reply.clone().context("最终答复引用缺失")?,
            prior_history: self.start.history.clone(),
        }))
    }
}

tokio::task_local! { static ATTEMPT: Mutex<Option<Observation>>; }

/// 必须由真实入口在输入落盘前调用。嵌套调用总建新尝试，队列批次不复用execution ID去重。
pub(crate) async fn scope<T>(
    store: &Store,
    session: &str,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    scope_from(store.capture_exchange_start(session)?, future).await
}

pub(crate) async fn scope_from<T>(
    start: Option<ExchangeStart>,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    let observation = start.map(|start| Observation {
        start,
        attempt_id: new_id(),
        inputs: Vec::new(),
        reply: None,
        ambiguous: false,
    });
    ATTEMPT.scope(Mutex::new(observation), future).await
}

pub(crate) fn input(message: &ChatMessage, kind: InputKind) {
    let _ = ATTEMPT.try_with(|current| {
        let mut current = current.lock();
        let Some(current) = current
            .as_mut()
            .filter(|attempt| attempt.start.session == message.session_id)
        else {
            return;
        };
        if !kind.accepts(message) {
            return;
        }
        if let Some(conflicting) = current
            .inputs
            .iter()
            .find(|old| old.id == message.id)
            .map(|old| old.kind != kind)
        {
            current.ambiguous |= conflicting;
        } else if current.inputs.len() == 8192 {
            current.ambiguous = true;
        } else {
            current.inputs.push(InputReference {
                id: message.id.clone(),
                kind,
            });
        }
    });
}

/// 仅由最终消息的成功写入点调用；广播、工具消息和收束状态本身都不能登记答复。
pub(crate) fn reply(message: &ChatMessage, reason: CompletionReason) {
    if reason != CompletionReason::Completed
        || !matches!(message.role, MessageRole::Orchestrator | MessageRole::Unit)
        || !is_delivered_statements(&message.statements)
    {
        return;
    }
    let _ = ATTEMPT.try_with(|current| {
        let mut current = current.lock();
        let Some(current) = current
            .as_mut()
            .filter(|attempt| attempt.start.session == message.session_id)
        else {
            return;
        };
        if let Some(conflicting) = current.reply.as_ref().map(|old| old != &message.id) {
            current.ambiguous |= conflicting;
        } else {
            current.reply = Some(message.id.clone());
        }
    });
}

fn is_delivered_text(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && ![
            "<沉默/>",
            "<沉默 />",
            "＜沉默/＞",
            "＜沉默 ／＞",
            "〈沉默/〉",
        ]
        .iter()
        .any(|marker| text.contains(marker))
}

fn is_delivered_statements(statements: &[crate::types::Statement]) -> bool {
    let mut text = String::new();
    for (index, statement) in statements.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        text.push_str(&statement.text);
    }
    is_delivered_text(&text)
}

pub(crate) fn observation(session: &str) -> Option<Observation> {
    ATTEMPT
        .try_with(|current| {
            current
                .lock()
                .as_ref()
                .filter(|attempt| attempt.start.session == session)
                .cloned()
        })
        .ok()
        .flatten()
}

/// 摘要发布会换历史头。只让同一调用栈中、从原历史版本开始的问答继续收束。
/// 其他请求、撤销重写、同名副本以及提交失败均不得通过重新读取当前头取得新资格。
pub(crate) fn confirm_summary_publication(
    previous: &crate::compaction::progress::CompletionHistory,
    published: String,
) {
    let _ = ATTEMPT.try_with(|slot| {
        let mut guard = slot.lock();
        let Some(attempt) = guard.as_mut() else {
            return;
        };
        let start = &mut attempt.start;
        let scope = previous.scope();
        if start.root == scope.storage_root
            && start.session == scope.session_id
            && start.generation.0 == scope.source_generation
            && start.generation.1 == scope.history_domain
            && start.history.as_deref() == previous.history_version()
        {
            start.history = Some(published);
        }
    });
}

#[cfg(all(test, unix))]
mod tests;
