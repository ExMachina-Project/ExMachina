//! 完成问答的只读历史视图与临时基线。只从存储核验后的显式依据构造，
//! 不用轮号、消息数或summary_upto推算。临时cursor不能自行发布或恢复周期，
//! 耐久周期仅由Store owner核验；所有视图都不是治理/调用授权。

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum CompletionHistoryUnavailable {
    #[error("completion_history_unavailable: 当前后端未接入受管完成问答依据")]
    Backend,
    #[error("completion_history_unavailable: 原会话没有耐久来源证明")]
    Source,
    #[error("completion_history_unavailable: 分支缺少可核验的继承问答依据")]
    Inherited,
    #[error("completion_history_unavailable: 没有可核验的周期基线，不能按零轮继续")]
    Baseline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompletionScope {
    pub storage_root: PathBuf,
    pub session_id: String,
    pub source_generation: String,
    pub history_domain: String,
    pub lineage: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CompletedSnapshot {
    pub snapshot_id: String,
    pub attempt_id: String,
    pub message_count: usize,
    /// 保留实际完成问答的原快照 ID。只有受管分叉才能将该依据绑定到子分支。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_by: Option<String>,
}

impl CompletedSnapshot {
    pub(crate) fn belongs_to(&self, session: &str) -> bool {
        match &self.inherited_by {
            Some(branch) => branch == session,
            None => self.snapshot_id.starts_with(&format!("{session}:")),
        }
    }

    pub(crate) fn inherited(&self, branch: &str) -> Self {
        Self {
            inherited_by: Some(branch.to_owned()),
            ..self.clone()
        }
    }
}

/// 只能从已核验视图领取的临时位置；故意不实现反序列化，不接纳调用方补造的基线。
/// 后续耐久周期owner仍须独立验证并发布，不能直接把本对象当作保存或恢复回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionCursor {
    scope: CompletionScope,
    completed: Option<CompletedSnapshot>,
}

impl CompletionCursor {
    pub fn snapshot_id(&self) -> Option<&str> {
        self.completed
            .as_ref()
            .map(|position| position.snapshot_id.as_str())
    }

    pub fn attempt_id(&self) -> Option<&str> {
        self.completed
            .as_ref()
            .map(|position| position.attempt_id.as_str())
    }
}

/// 单次冻结的有效本地历史。计数与摘要覆盖无关，不含原文或摘要正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionHistory {
    scope: CompletionScope,
    history_version: Option<String>,
    message_prefix: String,
    summary_version: String,
    completed: Vec<CompletionCursor>,
    empty_origin: Option<CompletionCursor>,
}

impl CompletionHistory {
    pub(crate) fn verified(
        scope: CompletionScope,
        history_version: Option<String>,
        message_prefix: String,
        summary_version: String,
        completed: Vec<CompletedSnapshot>,
        empty_origin: bool,
    ) -> Result<Self> {
        ensure!(
            !empty_origin || completed.is_empty(),
            "非空完成问答不能声明空会话起点"
        );
        {
            let mut snapshots = BTreeSet::new();
            let mut attempts = BTreeSet::new();
            let mut previous_count = 0;
            for position in &completed {
                ensure!(
                    position.belongs_to(&scope.session_id)
                        && snapshots.insert(&position.snapshot_id)
                        && attempts.insert(&position.attempt_id)
                        && position.message_count > previous_count,
                    "完整问答快照、尝试或原文游标重复/倒退"
                );
                previous_count = position.message_count;
            }
        }
        let completed = completed
            .into_iter()
            .map(|position| CompletionCursor {
                scope: scope.clone(),
                completed: Some(position),
            })
            .collect();
        let empty_origin = empty_origin.then(|| CompletionCursor {
            scope: scope.clone(),
            completed: None,
        });
        Ok(Self {
            scope,
            history_version,
            message_prefix,
            summary_version,
            completed,
            empty_origin,
        })
    }

    /// 只表示已核验依据的数量，不是未知周期的默认进度。
    pub fn verified_answer_count(&self) -> usize {
        self.completed.len()
    }

    /// 当前最后一份明确完成依据，或真正空会话的起点。旧done不补签；没有依据则报未知。
    /// 领取位置本身不重置周期，不代表治理成功。
    pub fn baseline_cursor(&self) -> Result<CompletionCursor> {
        self.completed
            .last()
            .or(self.empty_origin.as_ref())
            .cloned()
            .context(CompletionHistoryUnavailable::Baseline)
    }

    /// 必须显式提供同代有效基线；当前输入、失败、取消、工具和无依据快照都不另计。
    pub fn completed_since(&self, cursor: &CompletionCursor) -> Result<u64> {
        ensure!(
            cursor.scope == self.scope,
            "完成问答基线不属于同一来源与有效历史代际"
        );
        let start = match &cursor.completed {
            None => 0,
            Some(_) => self
                .completed
                .iter()
                .position(|position| position == cursor)
                .context("完成问答基线已不在当前有效快照链，不能沿用未来或其他答复")?
                .checked_add(1)
                .context("完成问答基线位置溢出")?,
        };
        u64::try_from(
            self.completed
                .len()
                .checked_sub(start)
                .context("完成问答基线超出有效历史")?,
        )
        .context("完成问答进度不可表示")
    }

    pub fn history_version(&self) -> Option<&str> {
        self.history_version.as_deref()
    }

    pub fn message_prefix(&self) -> &str {
        &self.message_prefix
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.scope.session_id
    }

    pub(crate) fn scope(&self) -> &CompletionScope {
        &self.scope
    }

    pub(crate) fn position(&self) -> Result<Option<CompletedSnapshot>> {
        Ok(self.baseline_cursor()?.completed)
    }

    /// 仅筛选已经通过输入、最终答复和快照核对的条目。游标不产生新的完成证据。
    pub(crate) fn inherited_prefix(&self, branch: &str, end: usize) -> Vec<CompletedSnapshot> {
        self.completed
            .iter()
            .filter_map(|cursor| cursor.completed.as_ref())
            .take_while(|position| position.message_count <= end)
            .map(|position| position.inherited(branch))
            .collect()
    }

    /// 只在一份已核验的完整答复之后切分，不把本轮输入、工具交互或未完成的问答切成两段。
    pub(crate) fn completed_boundary(&self, limit: usize) -> Option<usize> {
        self.completed
            .iter()
            .rev()
            .filter_map(|cursor| cursor.completed.as_ref())
            .map(|position| position.message_count)
            .find(|&count| count <= limit)
    }

    /// 只供已核验耐久周期owner恢复位置；本函数本身不证明该位置曾经发布。
    pub(crate) fn restore_position(
        &self,
        position: &Option<CompletedSnapshot>,
    ) -> Result<CompletionCursor> {
        let cursor = CompletionCursor {
            scope: self.scope.clone(),
            completed: position.clone(),
        };
        self.completed_since(&cursor)?;
        Ok(cursor)
    }

    pub(crate) fn summary_version(&self) -> &str {
        &self.summary_version
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CycleBaselineSource {
    NewSession,
    Upgrade,
    Governance,
}

/// 仅表示Store中已确认保存的周期基线及其读取进度，不表示本次治理已发生。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionCycleProgress {
    pub(crate) revision: u64,
    pub(crate) revision_id: String,
    pub(crate) baseline: CompletionCursor,
    pub(crate) completed_turns: u64,
    pub(crate) source: CycleBaselineSource,
}

impl CompactionCycleProgress {
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn revision_id(&self) -> &str {
        &self.revision_id
    }
    pub fn baseline(&self) -> &CompletionCursor {
        &self.baseline
    }
    pub fn completed_turns(&self) -> u64 {
        self.completed_turns
    }
    pub fn source(&self) -> CycleBaselineSource {
        self.source
    }
}
