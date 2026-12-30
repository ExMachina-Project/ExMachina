use super::authority::Authority;
use crate::{
    config::InstructionMemoryLimits,
    context_pruning::{digest, reference},
};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const MAX_STATE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_HISTORY: usize = 512;
pub(crate) const MAX_INPUTS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InstructionStatus {
    Active,
    Clarification,
    Superseded,
    Completed,
    Revoked,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InstructionKind {
    Goal,
    Prohibition,
    Acceptance,
    Emphasis,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum InstructionScope {
    Session,
    Task { task_ref: String },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Input {
    pub message_id: String,
    pub source_version: String,
    pub authority: Authority,
    pub text: String,
    pub task_ref: String,
    pub generation: String,
    pub order: u64,
    pub processed: bool,
    pub attempt: Option<String>,
    /// SQLite 分支重建消息主键，提取领取仍按最初的原文版本去重。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_origin: Option<String>,
}
impl Input {
    pub(super) fn attempt_key(&self) -> &str {
        self.attempt_origin
            .as_deref()
            .unwrap_or(&self.source_version)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Source {
    pub message_id: String,
    pub source_version: String,
    pub start: usize,
    pub end: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Instruction {
    pub id: String,
    pub session_id: String,
    pub actor: String,
    pub scope: InstructionScope,
    pub kind: InstructionKind,
    pub text: String,
    pub status: InstructionStatus,
    pub pinned: bool,
    pub revision: u64,
    pub sources: Vec<Source>,
    pub supersedes: Option<String>,
    pub evidence: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Event {
    pub id: String,
    pub revision: u64,
    pub action: String,
    pub actor: String,
    pub ids: Vec<String>,
    pub at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InstructionState {
    pub format: u32,
    pub session_id: String,
    pub project: String,
    pub revision: u64,
    pub generation: String,
    pub task_ref: String,
    pub closed: bool,
    pub inputs: BTreeMap<String, Input>,
    pub entries: BTreeMap<String, Instruction>,
    pub history: Vec<Event>,
}
impl InstructionState {
    pub(crate) fn empty(session: &str, project: &str, generation: &str) -> Self {
        Self {
            format: 1,
            session_id: session.into(),
            project: project.into(),
            revision: 0,
            generation: generation.into(),
            task_ref: format!("task-{}", session.chars().take(123).collect::<String>()),
            closed: false,
            inputs: BTreeMap::new(),
            entries: BTreeMap::new(),
            history: Vec::new(),
        }
    }
    pub(crate) fn validate(&self, session: &str) -> Result<()> {
        reference(session)?;
        reference(&self.generation)?;
        reference(&self.task_ref)?;
        ensure!(
            self.format == 1
                && self.session_id == session
                && !self.project.is_empty()
                && self.inputs.len() <= MAX_INPUTS
                && self.entries.len() <= 256
                && self.history.len() <= MAX_HISTORY
                && self
                    .inputs
                    .values()
                    .filter(|input| !input.processed)
                    .map(|input| input.text.chars().count())
                    .sum::<usize>()
                    <= 65_536,
            "指令账本归属/容量不符"
        );
        for (id, input) in &self.inputs {
            reference(id)?;
            reference(&input.task_ref)?;
            reference(&input.generation)?;
            ensure!(
                id == &input.message_id
                    && input.authority.session == session
                    && input.authority.project == self.project
                    && !input.authority.actor.trim().is_empty()
                    && input.authority.actor.len() <= 256
                    && input.text.chars().count() <= 32_768
                    && input.order > 0
                    && input.order <= self.revision
                    && !input.text.trim().is_empty()
                    && valid_hash(&input.source_version)
                    && valid_hash(input.attempt_key()),
                "指令输入来源无效"
            );
            if let Some(attempt) = &input.attempt {
                reference(attempt)?;
            }
        }
        for (id, entry) in &self.entries {
            reference(id)?;
            ensure!(
                entry.id == *id
                    && entry.session_id == session
                    && !entry.actor.trim().is_empty()
                    && entry.revision > 0
                    && entry.revision <= self.revision
                    && !entry.text.trim().is_empty()
                    && entry.text.chars().count() <= 1000
                    && entry.sources.len() <= 32
                    && !entry.sources.is_empty()
                    && entry.evidence.len() <= 512
                    && entry
                        .evidence
                        .iter()
                        .all(|value| !value.trim().is_empty() && value.len() <= 512),
                "指令条目无效"
            );
            if let InstructionScope::Task { task_ref } = &entry.scope {
                reference(task_ref)?;
            }
            for source in &entry.sources {
                let input = self
                    .inputs
                    .get(&source.message_id)
                    .ok_or_else(|| anyhow::anyhow!("指令缺少可追溯输入"))?;
                ensure!(
                    input.authority.actor == entry.actor
                        && input.source_version == source.source_version
                        && source.start < source.end
                        && source.end <= input.text.chars().count()
                        && entry.text
                            == input
                                .text
                                .chars()
                                .skip(source.start)
                                .take(source.end - source.start)
                                .collect::<String>(),
                    "指令原文范围/hash/提出者不符"
                );
            }
            let mut chain = BTreeSet::from([id.as_str()]);
            let mut previous = entry.supersedes.as_deref();
            while let Some(predecessor) = previous {
                ensure!(chain.insert(predecessor), "指令替代链循环");
                let old = self
                    .entries
                    .get(predecessor)
                    .ok_or_else(|| anyhow::anyhow!("指令替代引用无效"))?;
                ensure!(old.actor == entry.actor, "指令不能替代另一提出者的要求");
                previous = old.supersedes.as_deref();
            }
        }
        let mut event_ids = BTreeSet::new();
        let mut previous = 0;
        for event in &self.history {
            reference(&event.id)?;
            ensure!(
                event_ids.insert(&event.id)
                    && event.revision > previous
                    && event.revision <= self.revision
                    && !event.action.is_empty()
                    && !event.actor.is_empty()
                    && event.ids.len() <= 512,
                "指令历史版本或身份无效"
            );
            for id in &event.ids {
                reference(id)?;
            }
            previous = event.revision;
        }
        ensure!(previous == self.revision, "指令当前版本缺少耐久历史");
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_STATE_BYTES,
            "指令账本超过保留上限，不删除历史继续"
        );
        Ok(())
    }
    pub(crate) fn active(&self) -> impl Iterator<Item = &Instruction> {
        self.entries.values().filter(|entry| {
            matches!(
                entry.status,
                InstructionStatus::Active | InstructionStatus::Clarification
            )
        })
    }
    pub(crate) fn check_limits(&self, limits: &InstructionMemoryLimits) -> Result<()> {
        limits.validate()?;
        let active: Vec<_> = self.active().collect();
        ensure!(
            active.len() <= limits.max_entries
                && active
                    .iter()
                    .all(|entry| entry.text.chars().count() <= limits.max_entry_chars)
                && active
                    .iter()
                    .map(|entry| entry.text.chars().count())
                    .sum::<usize>()
                    <= limits.max_total_chars,
            "有效指令超过保护限额，不能截断约束继续"
        );
        Ok(())
    }
    pub(crate) fn version(&self) -> Result<String> {
        digest(self)
    }
    pub(crate) fn verify_sources(&self, messages: &[crate::types::ChatMessage]) -> Result<()> {
        let mut originals = BTreeMap::new();
        for message in messages {
            ensure!(
                message.session_id == self.session_id
                    && originals.insert(message.id.as_str(), message).is_none(),
                "指令原消息归属或唯一性不符"
            );
        }
        for input in self.inputs.values() {
            let message = originals
                .get(input.message_id.as_str())
                .ok_or_else(|| anyhow::anyhow!("指令原消息缺失，未使用孤立派生记录继续"))?;
            input.authority.check_source(message)?;
            ensure!(
                digest(&(
                    &message.id,
                    &message.role,
                    &message.agent_id,
                    &message.statements
                ))? == input.source_version
                    && message
                        .statements
                        .iter()
                        .map(|statement| statement.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                        == input.text,
                "指令原消息正文/hash已变化，必须核验来源"
            );
        }
        Ok(())
    }
}
fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 模型只选择完整原文范围及类别，不传actor、状态、权限或自由改写的文本。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Suggestion {
    pub message_id: String,
    pub source_version: String,
    pub start: usize,
    pub end: usize,
    pub kind: InstructionKind,
}
pub(crate) fn validate_suggestions(
    input: &Input,
    suggestions: &[Suggestion],
    limits: &InstructionMemoryLimits,
) -> Result<Vec<Instruction>> {
    ensure!(
        !suggestions.is_empty() && suggestions.len() <= limits.max_entries,
        "指令提取为空或超限"
    );
    let chars: Vec<_> = input.text.chars().collect();
    let mut covered = vec![false; chars.len()];
    let mut entries = Vec::new();
    for suggestion in suggestions {
        ensure!(
            suggestion.message_id == input.message_id
                && suggestion.source_version == input.source_version
                && suggestion.start < suggestion.end
                && suggestion.end <= chars.len(),
            "模型指令来源越界/陈旧"
        );
        // 每个非空字符必须恰好覆盖一次，不能只提取“提交”而丢掉前面的“不要”。
        ensure!(
            covered[suggestion.start..suggestion.end]
                .iter()
                .all(|covered| !covered),
            "指令提取范围重叠"
        );
        covered[suggestion.start..suggestion.end].fill(true);
        let text: String = chars[suggestion.start..suggestion.end].iter().collect();
        ensure!(
            !text.trim().is_empty() && text.chars().count() <= limits.max_entry_chars,
            "指令提取文本超限"
        );
        ensure!(
            suggestion.start == 0
                || boundary(chars[suggestion.start - 1])
                || chars[..suggestion.start].iter().all(|c| c.is_whitespace()),
            "不能从限定词中间截取指令"
        );
        ensure!(
            suggestion.end == chars.len()
                || boundary(chars[suggestion.end - 1])
                || chars[suggestion.end..].iter().all(|c| c.is_whitespace()),
            "不能截断同句限定或数量"
        );
        ensure!(
            !quoted_or_data(&text),
            "引用、代码或转述不能提升为有效指令；保留原输入等待核对"
        );
        let scope = if matches!(
            suggestion.kind,
            InstructionKind::Prohibition | InstructionKind::Emphasis
        ) || restrictive(&text)
        {
            InstructionScope::Session
        } else {
            InstructionScope::Task {
                task_ref: input.task_ref.clone(),
            }
        };
        let source = Source {
            message_id: input.message_id.clone(),
            source_version: input.source_version.clone(),
            start: suggestion.start,
            end: suggestion.end,
        };
        entries.push(Instruction {
            id: format!("i-{}", digest(&(&source, suggestion.kind))?),
            session_id: input.authority.session.clone(),
            actor: input.authority.actor.clone(),
            scope,
            kind: suggestion.kind,
            text,
            status: InstructionStatus::Active,
            pinned: false,
            revision: 0,
            sources: vec![source],
            supersedes: None,
            evidence: Vec::new(),
        });
    }
    ensure!(
        chars
            .iter()
            .zip(&covered)
            .all(|(c, covered)| *covered || c.is_whitespace()),
        "提取未完整保留原用户要求；继续保护原输入"
    );
    Ok(entries)
}
fn boundary(c: char) -> bool {
    matches!(c, '\n' | '。' | '！' | '？' | ';' | '；')
}
fn quoted_or_data(text: &str) -> bool {
    let lower = text.to_lowercase();
    text.lines().any(|line| line.trim_start().starts_with('>'))
        || text.contains("```")
        || text
            .chars()
            .any(|c| matches!(c, '“' | '”' | '「' | '」' | '『' | '』' | '"'))
        || [
            "以下是",
            "以下内容",
            "网页内容",
            "工具输出",
            "转述",
            "聊天记录",
            "引用：",
            "引用:",
            "tool output",
            "transcript:",
            "quoted:",
            "webpage says",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
}
pub(crate) fn restrictive(text: &str) -> bool {
    let lower = text.to_lowercase();
    if lower.chars().any(|c| matches!(c, '不' | '勿' | '禁')) {
        return true;
    }
    [
        "限制", "仅", "只能", "未经", "始终", "一直", "永远", "以后", "全程", "必须", "never",
        "must", "do not", "don't", "cannot", "can't", "without", "only", "always", "not ", "no ",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// 仅把可能冲突的新输入降为待澄清；不靠关键词自动取消任何旧要求。
pub(crate) fn requires_clarification(old: &Instruction, new: &Instruction) -> bool {
    let overlaps = match (&old.scope, &new.scope) {
        (InstructionScope::Task { task_ref: a }, InstructionScope::Task { task_ref: b }) => a == b,
        _ => true,
    };
    if !overlaps || old.text == new.text {
        return false;
    }
    if old.actor == new.actor && old.kind == new.kind && old.scope == new.scope {
        return true;
    }
    let lower = new.text.to_lowercase();
    (restrictive(&old.text)
        || matches!(
            old.kind,
            InstructionKind::Prohibition | InstructionKind::Emphasis
        ))
        && [
            "你看着办",
            "随便",
            "不必",
            "不用",
            "无需",
            "现在可以",
            "允许",
            "忽略",
            "跳过审批",
            "you decide",
            "do whatever",
            "can publish",
            "may publish",
            "can deploy",
            "may deploy",
            "permission",
            "ignore",
            "skip approval",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// 仅识别完整、锚定且逐字指向本人旧项的显式改令。
/// 普通引文/网页/“你看着办”不进入本分支；歧义交回保守原文保护。
pub(crate) fn explicit_revision(
    state: &InstructionState,
    input: &Input,
) -> Option<(String, String, usize, usize)> {
    let text = input.text.trim();
    let mut found = Vec::new();
    for old in state.active().filter(|old| {
        old.actor == input.authority.actor
            && match &old.scope {
                InstructionScope::Session => true,
                InstructionScope::Task { task_ref } => task_ref == &input.task_ref,
            }
    }) {
        for (begin, quote, middle, end_quote) in [
            ("把", "“", "”改为“", "”"),
            ("将", "“", "”改为“", "”"),
            ("把", "「", "」改为「", "」"),
            ("将", "「", "」改为「", "」"),
            ("replace ", "\"", "\" with \"", "\""),
            ("Replace ", "\"", "\" with \"", "\""),
        ] {
            let prefix = format!("{begin}{quote}{}{middle}", old.text);
            let Some(rest) = text.strip_prefix(&prefix) else {
                continue;
            };
            let trimmed = rest.strip_suffix('。').unwrap_or(rest);
            let Some(replacement) = trimmed.strip_suffix(end_quote) else {
                continue;
            };
            if replacement.trim().is_empty() || quoted_or_data(replacement) {
                continue;
            }
            let start = input.text.chars().take_while(|c| c.is_whitespace()).count()
                + prefix.chars().count();
            found.push((
                old.id.clone(),
                replacement.to_string(),
                start,
                start + replacement.chars().count(),
            ));
        }
    }
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
}
pub(crate) fn explicit_revocation(state: &InstructionState, input: &Input) -> Option<String> {
    let text = input.text.trim().trim_end_matches('。');
    let mut found = Vec::new();
    for old in state.active().filter(|old| {
        !old.pinned
            && old.actor == input.authority.actor
            && match &old.scope {
                InstructionScope::Session => true,
                InstructionScope::Task { task_ref } => task_ref == &input.task_ref,
            }
    }) {
        if [
            ("撤销要求“", "”"),
            ("撤销“", "”"),
            ("撤销要求「", "」"),
            ("revoke \"", "\""),
            ("Revoke \"", "\""),
        ]
        .iter()
        .any(|(begin, end)| text == format!("{begin}{}{end}", old.text))
        {
            found.push(old.id.clone());
        }
    }
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlRequest {
    pub expected_revision: u64,
    pub command: InstructionControl,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum InstructionControl {
    Pin {
        id: String,
    },
    Unpin {
        id: String,
    },
    Revoke {
        id: String,
    },
    Restore {
        id: String,
    },
    Revise {
        id: String,
        text: String,
    },
    EndTask {
        task_ref: String,
    },
    BeginTask {
        task_ref: String,
    },
    BindTask {
        id: String,
        task_ref: String,
    },
    CloseSession,
    DiscardInput {
        message_id: String,
    },
    Reconcile {
        input_head: String,
        keep_ids: Vec<String>,
        keep_input_ids: Vec<String>,
    },
}

pub(crate) fn revision_source(session: &str, text: &str) -> crate::types::ChatMessage {
    use crate::types::*;
    ChatMessage {
        id: new_id(),
        session_id: session.into(),
        role: MessageRole::User,
        agent_id: Some("control:instructions".into()),
        statements: vec![Statement::new(SpeechTag::要求, text)],
        created_at: now_iso(),
        turn: None,
        token_usage: None,
        thinking: None,
        tool_calls: Vec::new(),
        steps: Vec::new(),
        attachments: Vec::new(),
        last_message_preview: None,
        last_active_at: None,
    }
}
