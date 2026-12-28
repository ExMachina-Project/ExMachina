//! 会话上下文压缩（共享层）：历史超过阈值时，旧消息压成滚动摘要，保留最近窗口原文。
//!
//! 口径与 docs/架构与设计.md 的组调度压缩一致；抽取为共享模块供组调度
//! （orchestrator）与单智能体循环（runtime::chat_execute）共同复用，
//! 避免两套实现漂移。
//!
//! 压缩为增量式：已有摘要 + 新纳入的旧消息 → 新摘要（LLM 非流式）。
//! 摘要服务明确失败时保留原文。历史读取、费用确认或持久化失败时向调用方报告。

use crate::provider::{ChatRequest, LlmProvider};
use crate::store::Store;
use crate::types::{ChatMessage, MessageRole, Session};
use std::sync::Arc;

pub mod progress;
pub mod trigger;

/// LLM 协议消息（provider 层）：压缩调用使用
type Wire = crate::provider::ChatMessage;

/// 触发压缩的历史条数阈值（超过才压缩）
pub const COMPACT_TRIGGER: usize = 20;
/// 保留最近 N 条原文窗口
pub const COMPACT_KEEP: usize = 12;
/// 历史实现最多只读取最近 500 条；超过此长度时，旧的相对计数无法安全迁移。
const LEGACY_COMPACTION_LIMIT: usize = 500;

/// 压缩器系统提示词（组调度与单智能体共用同一口径）
pub const COMPACTER_SYSTEM: &str = "你是会话压缩器【会话压缩】。把历史对话压成不超过 400 字的连续上下文摘要：保留目标、关键结论、证据与未决事项；只输出摘要正文，不要任何前后缀。";

/// 只在发给摘要模型时压短原始转录，业务历史保留每条未覆盖消息的正文。
fn transcript_line(m: &ChatMessage) -> String {
    render_line(m, Some(400))
}

fn render_line(m: &ChatMessage, limit: Option<usize>) -> String {
    let who = match m.role {
        MessageRole::User => user_label(m),
        MessageRole::Orchestrator => m.agent_id.as_deref().unwrap_or("指挥体").to_string(),
        MessageRole::Unit => m.agent_id.as_deref().unwrap_or("子个体").to_string(),
        MessageRole::System => "系统".to_string(),
    };
    let mut body = m
        .statements
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("；");
    if let Some(limit) = limit {
        if let Some((offset, _)) = body.char_indices().nth(limit) {
            body.truncate(offset);
        }
    }
    format!("[{who}] {body}")
}

/// user 消息的转录署名：带 im: 发送者标记（群聊多人区分）时渲染「群聊·名字」，
/// imctx: 旁听（门控拦下的未 @ 群消息）渲染「旁听·群聊·名字」——方括号背景语义
/// 与 history 渲染同口径（orchestrator.rs），明确是背景上下文而非对本体的指令，
/// 其余（WebUI / 私聊 / 自动任务）保持「用户」。
fn user_label(m: &ChatMessage) -> String {
    match m.agent_id.as_deref() {
        Some(mark) if mark.starts_with("imctx:") => format!("旁听·群聊·{}", &mark[6..]),
        Some(mark) if mark.starts_with("im:") => format!("群聊·{}", &mark[3..]),
        _ => "用户".into(),
    }
}

/// 最近窗口消息按时间正序输出，实际预算由请求层校验。
pub fn render_recent(msgs: &[ChatMessage]) -> String {
    msgs.iter()
        .map(|m| render_line(m, None))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 上下文压缩结果：滚动摘要（更早历史）+ 最近窗口原文
#[derive(Debug, Clone, PartialEq)]
pub struct Compacted {
    /// 经游标确认的滚动摘要（未再次触发时仍然生效）
    pub summary: Option<String>,
    /// 最近窗口消息原文文本（时间正序）
    pub recent: String,
}

/// 压缩参数（阈值/窗口可由调用方覆盖；默认取模块常量）
#[derive(Debug, Clone, Copy)]
pub struct CompactParams {
    /// 超过该条数才压缩（兜底判据：防估算器系统性低估）
    pub trigger: usize,
    /// 保留最近 N 条原文
    pub keep: usize,
    /// token 占比触发阈值（compaction.triggerRatio；0 = 关闭 token 判据仅条数兜底）。
    /// 与 trigger 为「或」关系：估算 token > 模型窗口 × contextBudgetRatio × triggerRatio 即压缩
    pub trigger_ratio: f32,
    /// token 预算基数（模型窗口 × contextBudgetRatio 的字符当量；None = 无 token 判据）
    pub budget_chars: Option<usize>,
    /// 滑动窗口模式（实验性，experiments.slidingContextWindow）：
    /// 不做新压缩调用——已压过的沿用旧摘要，窗口外未压的历史直接不进上下文。
    /// 模型持续持有最近 keep 条完整原文；早期细节由模型经 context_compact
    /// 自主决策回收（与 dynamicCompaction 协同）。
    pub sliding: bool,
}

impl CompactParams {
    pub(crate) fn legacy(self, comparison: trigger::LegacyComparison) -> trigger::LegacyCondition {
        trigger::LegacyCondition {
            ratio: self.trigger_ratio,
            budget_chars: self.budget_chars,
            count_above: self.trigger,
            comparison,
        }
    }

    pub(crate) fn direct() -> Self {
        Self {
            trigger: 40,
            keep: 20,
            ..Self::default()
        }
    }
}

impl Default for CompactParams {
    fn default() -> Self {
        Self {
            trigger: COMPACT_TRIGGER,
            keep: COMPACT_KEEP,
            trigger_ratio: 0.0,
            budget_chars: None,
            sliding: false,
        }
    }
}

/// 预判、摘要调用和业务请求共用一次完整读取。只有成功发布后才移动原文起点。
pub(crate) struct RollingHistory {
    target: Option<crate::store::cycle::SummaryTarget>,
    rows: Vec<ChatMessage>,
    summary: Option<String>,
    // 滑动窗口仅作用于当前候选，下一候选应重新从已确认的摘要边界计算。
    published: usize,
    covered: usize,
    split: usize,
    reason: Option<&'static str>,
    assessment: Option<trigger::Assessment>,
    allow_summary: bool,
    attempted: bool,
    sliding: bool,
}

#[derive(Default)]
pub(crate) struct EffectiveHistory {
    pub summary: Option<String>,
    pub rows: Vec<ChatMessage>,
}

impl EffectiveHistory {
    pub fn render(self) -> Compacted {
        Compacted {
            summary: self.summary,
            recent: render_recent(&self.rows),
        }
    }
}

fn valid_summary<'a>(msgs: &[ChatMessage], session: &'a Session) -> Option<(&'a str, usize)> {
    let summary = session
        .rolling_summary
        .as_deref()
        .filter(|s| !s.trim().is_empty())?;
    let covered = compaction_position(msgs, session).filter(|position| *position > 0)?;
    Some((summary, covered))
}

/// 原始提交错误优先于同次停止信号；仅普通摘要服务错误可回退到未覆盖原文。
pub(crate) fn summary_response(
    response: anyhow::Result<crate::provider::ChatResponse>,
) -> anyhow::Result<Option<crate::provider::ChatResponse>> {
    match response {
        Ok(response) => Ok(Some(response)),
        Err(error)
            if error.is::<crate::tools::ModelUsageCommitUnconfirmed>()
                || error.is::<crate::store::TurnCommitUnconfirmed>()
                || error.is::<crate::context_pruning::PruneCommitUnconfirmed>()
                || error.is::<crate::peer::PeerCommitUnconfirmed>() =>
        {
            Err(error)
        }
        Err(_) => Ok(None),
    }
}

impl RollingHistory {
    pub fn read(
        store: &Store,
        session_id: &str,
        params: CompactParams,
        allow_summary: bool,
        directed: Option<&str>,
    ) -> anyhow::Result<Self> {
        Self::read_for(store, session_id, params, allow_summary, directed, None)
    }

    pub(crate) fn read_for(
        store: &Store,
        session_id: &str,
        params: CompactParams,
        allow_summary: bool,
        directed: Option<&str>,
        policy: Option<trigger::BusinessPolicy<'_>>,
    ) -> anyhow::Result<Self> {
        let (state, rows, target) = store.summary_input(session_id)?;
        let rows: Vec<_> = rows
            .into_iter()
            .map(crate::store::redact_chat_message)
            .collect();
        // 定向会话只允许看到本个体及指挥体。共享摘要不能证明排除了其他成员。
        let allow_summary = allow_summary
            && !directed.is_some_and(|agent| {
                rows.iter().any(|row| {
                    row.role == MessageRole::Unit && row.agent_id.as_deref() != Some(agent)
                })
            });
        let history = Self::prepare(
            rows,
            Some(&state),
            &params,
            allow_summary,
            Some(target),
            policy,
        )?;
        if !history.needs_summary()
            && history
                .assessment
                .as_ref()
                .is_some_and(|a| a.decision.reason.is_some())
        {
            let why = if params.sliding {
                "sliding_window"
            } else if !allow_summary {
                "summary_source_unavailable"
            } else {
                "no_eligible_prefix"
            };
            history.report_skip(store, session_id, why);
        }
        Ok(history)
    }

    fn prepare(
        rows: Vec<ChatMessage>,
        state: Option<&Session>,
        params: &CompactParams,
        allow_summary: bool,
        target: Option<crate::store::cycle::SummaryTarget>,
        policy: Option<trigger::BusinessPolicy<'_>>,
    ) -> anyhow::Result<Self> {
        let (summary, mut covered) = state
            .filter(|_| allow_summary)
            .and_then(|state| valid_summary(&rows, state))
            .map_or((None, 0), |(text, n)| (Some(text), n));
        let assessment = policy
            .map(|policy| {
                // 继承保留既有输入口径。显式占比只估算有效摘要和仍需注入的原文。
                let chars = match policy.target.compaction_trigger {
                    Some(crate::config::CompactionTrigger::Context { .. }) => {
                        history_chars_of(&rows[covered..])
                            .saturating_add(summary.unwrap_or_default().chars().count())
                    }
                    _ => history_chars_of(&rows),
                };
                policy.assess(
                    params.legacy(trigger::LegacyComparison::Rolling),
                    chars,
                    rows.len(),
                    target.as_ref().and_then(|frozen| frozen.completed_turns()),
                )
            })
            .transpose()?;
        let (triggered, trigger) = match &assessment {
            Some(a) => (
                a.decision.reason.is_some(),
                a.decision.reason.map_or("", trigger::RoutineReason::key),
            ),
            None => compact_trigger(&rows, params),
        };
        // 保留窗口是下限。即使是手动压缩、兼容入口或滑动窗口，也不能
        // 把合并出队的输入切开，或把一问一答的后半截留在窗口里。
        let mut limit = rows.len().saturating_sub(params.keep);
        while limit > 0 && rows[limit - 1].role == MessageRole::User {
            limit -= 1;
        }
        let split = target
            .as_ref()
            .map_or(limit, |target| target.boundary(limit));
        let published = covered;
        if triggered && params.sliding {
            covered = covered.max(split);
        }
        Ok(Self {
            target,
            rows,
            summary: summary.map(str::to_owned),
            published,
            covered,
            split,
            reason: (allow_summary && triggered && covered < split).then_some(trigger),
            assessment,
            allow_summary,
            attempted: false,
            sliding: params.sliding,
        })
    }

    fn report_skip(&self, store: &Store, session: &str, why: &str) {
        let Some(assessment) = &self.assessment else {
            return;
        };
        let tokens = crate::budget::est_tokens(
            self.summary
                .as_deref()
                .unwrap_or_default()
                .chars()
                .count()
                .saturating_add(history_chars_of(&self.rows[self.covered..])),
        );
        let mut payload = assessment.metadata.clone();
        payload["trigger"] = serde_json::json!(self
            .reason
            .or_else(|| assessment.decision.reason.map(trigger::RoutineReason::key)));
        payload["result"] = serde_json::json!(why);
        payload["beforeTokens"] = if self.sliding && self.published < self.covered {
            crate::budget::est_tokens(
                self.summary
                    .as_deref()
                    .unwrap_or_default()
                    .chars()
                    .count()
                    .saturating_add(history_chars_of(&self.rows[self.published..])),
            )
            .into()
        } else {
            tokens.into()
        };
        payload["afterTokens"] = tokens.into();
        let _ = store.append_event(&crate::types::Envelope {
            id: crate::types::new_id(),
            topic: "context".into(),
            from: "system".into(),
            to: "session".into(),
            kind: "context.compact.deferred".into(),
            session_id: session.to_owned(),
            task_node_id: None,
            payload,
            trace_id: crate::types::new_id(),
            created_at: crate::types::now_iso(),
        });
    }

    pub fn needs_summary(&self) -> bool {
        self.reason.is_some()
    }

    pub(crate) fn uncovered(&self) -> &[ChatMessage] {
        &self.rows[self.covered..]
    }
    pub(crate) fn refresh_manual(&mut self, store: &Store, session: &str) -> anyhow::Result<()> {
        let (source, rows, current) = store.summary_input(session)?;
        anyhow::ensure!(
            self.allow_summary
                && !self.sliding
                && self
                    .target
                    .as_ref()
                    .is_some_and(|target| target.same_source(&current)),
            "主动压缩后本轮原文或会话来源已变化，未复用陈旧请求"
        );
        let (summary, covered) = valid_summary(&rows, &source)
            .ok_or_else(|| anyhow::anyhow!("主动压缩已报告发布，但新摘要不可核验"))?;
        anyhow::ensure!(
            covered > self.published
                && covered <= self.rows.len()
                && self.rows[covered - 1].role != MessageRole::User,
            "主动压缩未覆盖新增的完整问答"
        );
        self.target = Some(current);
        self.summary = Some(summary.to_owned());
        self.covered = covered;
        self.published = covered;
        self.reason = None;
        self.attempted = true;
        Ok(())
    }

    pub(crate) fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }

    pub(crate) fn policy_metadata(&self) -> Option<&serde_json::Value> {
        self.assessment.as_ref().map(|a| &a.metadata)
    }

    /// A candidate change only re-evaluates this round's frozen source. A known
    /// failure is retried on a later input, never by the next model or tool step.
    pub(crate) fn retarget(
        &mut self,
        params: CompactParams,
        policy: trigger::BusinessPolicy<'_>,
    ) -> anyhow::Result<()> {
        if self.sliding {
            self.covered = self.published;
        }
        let chars = if matches!(
            policy.target.compaction_trigger,
            Some(crate::config::CompactionTrigger::Context { .. })
        ) {
            history_chars_of(self.uncovered())
                .saturating_add(self.summary().unwrap_or_default().chars().count())
        } else {
            history_chars_of(&self.rows)
        };
        let completed = if self.attempted && self.covered == self.split {
            self.target
                .as_ref()
                .and_then(|target| target.completed_turns())
                .map(|_| 0)
        } else {
            self.target
                .as_ref()
                .and_then(|target| target.completed_turns())
        };
        let assessment = policy.assess(
            params.legacy(trigger::LegacyComparison::Rolling),
            chars,
            self.rows.len(),
            completed,
        )?;
        if !self.attempted && self.covered < self.split {
            if assessment.decision.reason.is_some() && self.sliding {
                self.covered = self.split;
            } else if self.allow_summary {
                self.reason = assessment.decision.reason.map(trigger::RoutineReason::key);
            }
        }
        self.assessment = Some(assessment);
        Ok(())
    }

    pub(crate) fn budget_guard(&mut self) -> bool {
        if self.attempted || self.covered >= self.split {
            return false;
        }
        if self.sliding {
            self.covered = self.split;
            return true;
        }
        if !self.allow_summary {
            return false;
        }
        self.reason = Some("budget-guard");
        true
    }

    pub(crate) fn manual(
        store: &Store,
        session: &str,
        keep: usize,
        directed: Option<&str>,
    ) -> anyhow::Result<Self> {
        let params = CompactParams {
            trigger: 0,
            keep: keep.max(2),
            ..Default::default()
        };
        let mut history = Self::read(store, session, params, true, directed)?;
        history.reason = history.reason.map(|_| "manual");
        Ok(history)
    }

    pub(crate) fn pending_count(&self) -> usize {
        if self.needs_summary() {
            self.split - self.covered
        } else {
            0
        }
    }

    pub fn request(&self, model: &str) -> ChatRequest {
        self.request_with_note(model, "")
    }

    pub(crate) fn request_with_note(&self, model: &str, note: &str) -> ChatRequest {
        let transcript = self.rows[self.covered..self.split]
            .iter()
            .map(transcript_line)
            .collect::<Vec<_>>()
            .join("\n");
        let previous = self.summary.as_deref().unwrap_or_default();
        let mut user = format!("已有摘要：\n{previous}\n\n新增对话：\n{transcript}\n\n");
        if !note.trim().is_empty() {
            user.push_str(&format!("模型压缩说明：{}\n", note.trim()));
        }
        user.push_str("输出合并后的新摘要。");
        ChatRequest::new(
            model.to_owned(),
            vec![Wire::system(COMPACTER_SYSTEM), Wire::user(user)],
        )
    }

    pub fn current(mut self) -> EffectiveHistory {
        self.rows.drain(..self.covered);
        EffectiveHistory {
            summary: self.summary,
            rows: self.rows,
        }
    }

    pub(crate) fn finish_manual(
        self,
        store: &Store,
        session: &str,
        response: Option<crate::provider::ChatResponse>,
    ) -> anyhow::Result<Option<(String, usize)>> {
        let count = self.pending_count();
        let Some(response) =
            response.filter(|r| !r.content.trim().is_empty() && r.tool_calls.is_empty())
        else {
            return Ok(None);
        };
        let result = self.finish(store, session, Some(response))?;
        Ok(result.summary.map(|summary| (summary, count)))
    }

    pub fn finish(
        mut self,
        store: &Store,
        session_id: &str,
        response: Option<crate::provider::ChatResponse>,
    ) -> anyhow::Result<EffectiveHistory> {
        self.publish_response(store, session_id, response)?;
        Ok(self.current())
    }

    pub(crate) fn publish_response(
        &mut self,
        store: &Store,
        session_id: &str,
        response: Option<crate::provider::ChatResponse>,
    ) -> anyhow::Result<()> {
        self.attempted = true;
        let summary = match response {
            Some(response)
                if !response.content.trim().is_empty() && response.tool_calls.is_empty() =>
            {
                response.content.trim().to_owned()
            }
            _ => {
                self.report_skip(store, session_id, "summary_unavailable");
                self.reason = None;
                return Ok(());
            }
        };
        let reason = self
            .reason
            .ok_or_else(|| anyhow::anyhow!("没有待压缩的历史"))?;
        let target = self
            .target
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("摘要缺少领取时的历史依据"))?;
        store.publish_rolling_summary(session_id, target, &summary, self.split)?;
        let before_tokens = crate::budget::est_tokens(
            self.summary.as_deref().unwrap_or_default().chars().count()
                + history_chars_of(&self.rows[self.covered..]),
        );
        let after_tokens = crate::budget::est_tokens(
            summary.chars().count() + history_chars_of(&self.rows[self.split..]),
        );
        let mut payload = self
            .assessment
            .as_ref()
            .map(|a| a.metadata.clone())
            .unwrap_or_else(|| serde_json::json!({}));
        payload["trigger"] = reason.into();
        payload["result"] = "published".into();
        payload["beforeTokens"] = before_tokens.into();
        payload["afterTokens"] = after_tokens.into();
        payload["compactedMessages"] = (self.split - self.covered).into();
        let env = crate::types::Envelope {
            id: crate::types::new_id(),
            topic: "context".into(),
            from: "system".into(),
            to: "session".into(),
            kind: "context.compact".into(),
            session_id: session_id.to_string(),
            task_node_id: None,
            payload,
            trace_id: crate::types::new_id(),
            created_at: crate::types::now_iso(),
        };
        let _ = store.append_event(&env);
        self.summary = Some(summary);
        self.published = self.split;
        self.covered = self.split;
        self.reason = None;
        Ok(())
    }
}

/// 兼容旧版直接返回 [Compacted] 的调用方。普通摘要失败时沿用有效旧摘要与未覆盖原文。
/// 历史不可读、提交状态未知或保存失败时只报告空视图，不重试请求或交付未确认的新摘要。
/// 需要区分空会话和错误的调用方请使用 [try_ensure_compacted]。
pub async fn ensure_compacted(
    store: &Arc<Store>,
    provider: &Arc<dyn LlmProvider>,
    model: &str,
    session_id: &str,
    params: CompactParams,
) -> Compacted {
    try_ensure_compacted(store, provider, model, session_id, params)
        .await
        .unwrap_or_else(|_| {
            eprintln!("[compaction] 历史读取或摘要提交未确认，兼容接口返回空视图");
            Compacted {
                summary: None,
                recent: String::new(),
            }
        })
}

/// 读取完整历史，传播来源、费用和持久化错误。已知的摘要服务失败仍返回原有有效历史。
pub async fn try_ensure_compacted(
    store: &Arc<Store>,
    provider: &Arc<dyn LlmProvider>,
    model: &str,
    session_id: &str,
    params: CompactParams,
) -> anyhow::Result<Compacted> {
    let history = RollingHistory::read(store, session_id, params, true, None)?;
    let effective = if history.needs_summary() {
        let response = summary_response(provider.chat(history.request(model)).await)?;
        history.finish(store, session_id, response)?
    } else {
        history.current()
    };
    Ok(effective.render())
}

/// 双判据触发判定（纯函数，单测口径）：
/// token 占比（估算字符 > budget_chars × trigger_ratio）先到 → token-ratio；
/// 条数超 trigger 兜底 → count-fallback；都不满足 → 不压缩。
pub(crate) fn compact_trigger(
    msgs: &[ChatMessage],
    params: &CompactParams,
) -> (bool, &'static str) {
    // 没有业务候选的兼容入口只用继承参数。
    let chars = if params.budget_chars.is_some() && params.trigger_ratio > 0.0 {
        history_chars_of(msgs)
    } else {
        0
    };
    let reason = trigger::inherited(
        chars,
        msgs.len(),
        params.legacy(trigger::LegacyComparison::Rolling),
    );
    (
        reason.is_some(),
        reason.map_or("", trigger::RoutineReason::key),
    )
}

#[cfg(test)]
pub(crate) fn compaction_needed(
    msgs: &[ChatMessage],
    session: Option<&Session>,
    params: &CompactParams,
) -> bool {
    RollingHistory::prepare(msgs.to_vec(), session, params, true, None, None)
        .expect("继承判定无需显式候选")
        .needs_summary()
}

/// 将会话的稳定消息 ID 解析为「已覆盖消息数」。None 表示旧相对游标不可信或已失效。
fn compaction_position(msgs: &[ChatMessage], session: &Session) -> Option<usize> {
    if let Some(cursor) = session.summary_cursor.as_deref() {
        return msgs
            .iter()
            .position(|message| message.id == cursor)
            .map(|index| index + 1);
    }

    let legacy_upto = session.summary_upto.unwrap_or(0);
    if legacy_upto == 0 {
        return Some(0);
    }
    // 旧版在不超过 500 条时的计数是从会话开头开始的，可安全补成消息 ID；
    // 超过 500 条时它是 tail-slice 相对计数，必须丢弃旧摘要并从完整历史重建。
    (msgs.len() <= LEGACY_COMPACTION_LIMIT && legacy_upto <= msgs.len()).then_some(legacy_upto)
}

/// 消息正文总字符数（statements 拼接，与 budget.rs 估算口径一致）
fn history_chars_of(msgs: &[ChatMessage]) -> usize {
    msgs.iter()
        .map(|m| {
            m.statements
                .iter()
                .map(|s| s.text.chars().count())
                .sum::<usize>()
        })
        .sum()
}

/// 模型主动压缩（实验性，experiments.dynamicCompaction）：context_compact 工具的执行体。
///
/// 与 `ensure_compacted` 的差异：不看条数阈值，只要窗口外还有未压缩历史就压。
/// `keep` 是保留原文的最近窗口；返回 (新摘要, 本次数纳入压缩的消息条数)。
/// 无可压缩内容 / 压缩失败时返回 None（调用方转成工具层说明，不阻断会话）。
pub async fn compact_now(
    store: &Arc<Store>,
    provider: &Arc<dyn LlmProvider>,
    model: &str,
    session_id: &str,
    keep: usize,
    note: &str,
) -> Option<(String, usize)> {
    try_compact_now(store, provider, model, session_id, keep, note)
        .await
        .ok()
        .flatten()
}

/// 受管调用须保留用量或历史提交状态未知的错误，不能把它们解释为“暂无可压缩内容”。
pub async fn try_compact_now(
    store: &Arc<Store>,
    provider: &Arc<dyn LlmProvider>,
    model: &str,
    session_id: &str,
    keep: usize,
    note: &str,
) -> anyhow::Result<Option<(String, usize)>> {
    let history = RollingHistory::manual(store, session_id, keep, None)?;
    if !history.needs_summary() {
        return Ok(None);
    }
    let request = history.request_with_note(model, note);
    let response = summary_response(provider.chat(request).await)?;
    history.finish_manual(store, session_id, response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MessageRole, SpeechTag, Statement};

    fn mk_msg(role: MessageRole, text: &str) -> ChatMessage {
        ChatMessage {
            id: String::new(),
            session_id: String::new(),
            role,
            agent_id: Some("a1".into()),
            statements: vec![Statement::new(SpeechTag::报告, text)],
            created_at: String::new(),
            turn: None,
            token_usage: None,
            thinking: None,
            last_message_preview: None,
            last_active_at: None,
            tool_calls: Vec::new(),
            steps: Vec::new(),
            attachments: Vec::new(),
        }
    }

    /// 压缩替身：固定返回摘要文本
    struct OkCompacter;
    #[async_trait::async_trait]
    impl LlmProvider for OkCompacter {
        fn name(&self) -> &'static str {
            "ok-compacter"
        }
        async fn chat(&self, _req: ChatRequest) -> anyhow::Result<crate::provider::ChatResponse> {
            Ok(crate::provider::ChatResponse {
                content: "合并摘要：目标与结论".into(),
                reasoning: String::new(),
                prompt_tokens: 0,
                completion_tokens: 0,
                tool_calls: Vec::new(),
            })
        }
        async fn stream(
            &self,
            _req: ChatRequest,
            _tx: tokio::sync::mpsc::UnboundedSender<crate::provider::StreamDelta>,
        ) -> anyhow::Result<crate::provider::ChatResponse> {
            anyhow::bail!("测试替身不支持流式")
        }
    }

    /// 压缩替身：必然失败（模拟模型超时/异常）
    struct FailCompacter;
    #[async_trait::async_trait]
    impl LlmProvider for FailCompacter {
        fn name(&self) -> &'static str {
            "fail-compacter"
        }
        async fn chat(&self, _req: ChatRequest) -> anyhow::Result<crate::provider::ChatResponse> {
            anyhow::bail!("模拟压缩失败")
        }
        async fn stream(
            &self,
            _req: ChatRequest,
            _tx: tokio::sync::mpsc::UnboundedSender<crate::provider::StreamDelta>,
        ) -> anyhow::Result<crate::provider::ChatResponse> {
            anyhow::bail!("测试替身不支持流式")
        }
    }

    #[derive(Default)]
    struct UnconfirmedCompacter(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl LlmProvider for UnconfirmedCompacter {
        fn name(&self) -> &'static str {
            "unconfirmed-compacter"
        }

        async fn chat(&self, _: ChatRequest) -> anyhow::Result<crate::provider::ChatResponse> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(anyhow::anyhow!("usage receipt missing")
                .context(crate::tools::ModelUsageCommitUnconfirmed))
        }

        async fn stream(
            &self,
            _: ChatRequest,
            _: tokio::sync::mpsc::UnboundedSender<crate::provider::StreamDelta>,
        ) -> anyhow::Result<crate::provider::ChatResponse> {
            panic!("summary must use a single non-streaming request")
        }
    }

    /// 捕获压缩请求正文，支持验证增量边界与失败后的可重试状态。
    struct RecordingCompacter {
        prompts: Arc<parking_lot::Mutex<Vec<String>>>,
        content: String,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl LlmProvider for RecordingCompacter {
        fn name(&self) -> &'static str {
            "recording-compacter"
        }

        async fn chat(
            &self,
            request: ChatRequest,
        ) -> anyhow::Result<crate::provider::ChatResponse> {
            self.prompts.lock().push(
                request
                    .messages
                    .last()
                    .map(|message| message.content.clone())
                    .unwrap_or_default(),
            );
            if self.fail {
                anyhow::bail!("模拟压缩失败")
            }
            Ok(crate::provider::ChatResponse {
                content: self.content.clone(),
                reasoning: String::new(),
                prompt_tokens: 0,
                completion_tokens: 0,
                tool_calls: Vec::new(),
            })
        }

        async fn stream(
            &self,
            _request: ChatRequest,
            _tx: tokio::sync::mpsc::UnboundedSender<crate::provider::StreamDelta>,
        ) -> anyhow::Result<crate::provider::ChatResponse> {
            anyhow::bail!("测试替身不支持流式")
        }
    }

    fn test_store_with(n_msgs: usize) -> (Arc<Store>, String) {
        let dir = std::env::temp_dir().join(format!("exm-compact-{}", uuid::Uuid::new_v4()));
        let store = Store::open(&dir).expect("打开测试存储失败");
        let s = store.create_session("压缩测试", "g1").unwrap();
        let sid = s.id;
        for i in 0..n_msgs {
            let role = if i % 2 == 0 {
                MessageRole::User
            } else {
                MessageRole::Orchestrator
            };
            store
                .add_message(
                    &sid,
                    role,
                    None,
                    vec![Statement::new(SpeechTag::报告, format!("消息{i}"))],
                )
                .unwrap();
        }
        (Arc::new(store), sid)
    }

    #[test]
    fn render_recent_roles() {
        let msgs = vec![
            mk_msg(MessageRole::User, "你好"),
            mk_msg(MessageRole::Orchestrator, "收到"),
        ];
        let out = render_recent(&msgs);
        assert!(out.contains("[用户] 你好"));
        assert!(out.contains("[a1] 收到"));
    }

    /// 群聊旁听（imctx:）：模型侧渲染「群聊·发送者」——
    /// 与真实用户输入（用户·发送者）区分，明确是背景上下文。
    #[test]
    fn render_recent_群聊旁听署名() {
        let mut m = mk_msg(MessageRole::User, "部署方案定了吗");
        m.agent_id = Some("imctx:张三".into());
        let out = render_recent(&[m]);
        assert!(out.contains("[旁听·群聊·张三] 部署方案定了吗"), "{out}");
        // 旁听（背景）与真实输入（im:）署名必须可区分：防无关上下文回帖
        let mut real = mk_msg(MessageRole::User, "正式问一下");
        real.agent_id = Some("im:李四".into());
        let out2 = render_recent(&[real]);
        assert!(out2.contains("[群聊·李四] 正式问一下"), "{out2}");
        assert_ne!(out, out2, "旁听与真实输入渲染必须不同");
    }

    #[tokio::test]
    async fn 空摘要或无效游标不跳过任何原文且预判不写入() {
        let (store, sid) = test_store_with(12);
        let rows = store.context_source_messages(&sid).unwrap();
        for (summary, cursor) in [("", rows[3].id.as_str()), ("stale", "absent")] {
            store
                .update_compaction_cursor(&sid, summary, 4, Some(cursor))
                .unwrap();
            let history =
                RollingHistory::read(&store, &sid, CompactParams::default(), true, None).unwrap();
            assert!(!history.needs_summary());
            let effective = history.current();
            assert!(effective.summary.is_none());
            assert_eq!(effective.rows.len(), rows.len());
            assert_eq!(
                store
                    .get_session(&sid)
                    .unwrap()
                    .unwrap()
                    .summary_cursor
                    .as_deref(),
                Some(cursor)
            );
        }
    }

    #[tokio::test]
    async fn legacy_interface_returns_compacted_and_keeps_every_uncovered_row_on_known_failure() {
        let (store, sid) = test_store_with(52);
        let rows = store.context_source_messages(&sid).unwrap();
        store
            .update_compaction_cursor(&sid, "prior", 4, Some(&rows[3].id))
            .unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(FailCompacter);
        let legacy: Compacted =
            ensure_compacted(&store, &provider, "m", &sid, CompactParams::default()).await;
        assert_eq!(legacy.summary.as_deref(), Some("prior"));
        assert_eq!(legacy.recent, render_recent(&rows[4..]));
        let checked = try_ensure_compacted(&store, &provider, "m", &sid, CompactParams::default())
            .await
            .unwrap();
        assert_eq!(legacy, checked);
    }

    #[tokio::test]
    async fn checked_interface_distinguishes_missing_history_from_an_empty_session() {
        let (store, sid) = test_store_with(0);
        let provider: Arc<dyn LlmProvider> = Arc::new(OkCompacter);
        let params = CompactParams::default();
        let empty = try_ensure_compacted(&store, &provider, "m", &sid, params)
            .await
            .unwrap();
        assert!(empty.recent.is_empty() && empty.summary.is_none());
        assert!(
            try_ensure_compacted(&store, &provider, "m", "missing", params)
                .await
                .is_err()
        );
        assert_eq!(
            ensure_compacted(&store, &provider, "m", "missing", params).await,
            empty
        );
    }

    #[tokio::test]
    async fn checked_interface_preserves_unknown_usage_and_neither_interface_retries_or_publishes()
    {
        let (store, sid) = test_store_with(30);
        let fixture = Arc::new(UnconfirmedCompacter::default());
        let provider: Arc<dyn LlmProvider> = fixture.clone();
        let params = CompactParams::default();
        let error = try_ensure_compacted(&store, &provider, "m", &sid, params)
            .await
            .unwrap_err();
        assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
        assert_eq!(fixture.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        let legacy: Compacted = ensure_compacted(&store, &provider, "m", &sid, params).await;
        assert!(legacy.summary.is_none() && legacy.recent.is_empty());
        assert_eq!(fixture.0.load(std::sync::atomic::Ordering::SeqCst), 2);
        let state = store.get_session(&sid).unwrap().unwrap();
        assert!(state.rolling_summary.is_none());
        assert!(state.summary_cursor.is_none() && state.summary_upto.is_none());
    }

    #[tokio::test]
    async fn 未超阈值_不压缩_返回全量原文() {
        let (store, sid) = test_store_with(5);
        let provider: Arc<dyn LlmProvider> = Arc::new(OkCompacter);
        let c = try_ensure_compacted(
            &store,
            &provider,
            "m",
            &sid,
            CompactParams {
                trigger: 10,
                sliding: false,
                keep: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(c.summary.is_none());
        assert!(c.recent.contains("消息0"));
        assert!(c.recent.contains("消息4"));
    }

    #[tokio::test]
    async fn stale_rolling_reply_never_overwrites_newer_summary_or_new_messages() {
        let (store, sid) = test_store_with(26);
        let prepare =
            || RollingHistory::read(&store, &sid, CompactParams::default(), true, None).unwrap();
        let first = prepare();
        let stale = prepare();
        let accepted = OkCompacter.chat(first.request("fixture")).await.unwrap();
        first.finish(&store, &sid, Some(accepted)).unwrap();
        let mut late = OkCompacter.chat(stale.request("fixture")).await.unwrap();
        late.content = "obsolete".into();
        assert!(stale.finish(&store, &sid, Some(late)).is_err());
        let original = store.get_session(&sid).unwrap().unwrap();
        assert_eq!(
            original.rolling_summary.as_deref(),
            Some("合并摘要：目标与结论")
        );
        let append = || {
            store
                .add_message(
                    &sid,
                    MessageRole::User,
                    None,
                    vec![Statement::report("new")],
                )
                .unwrap()
        };
        append();
        store
            .add_message(
                &sid,
                MessageRole::Orchestrator,
                None,
                vec![Statement::report("answer")],
            )
            .unwrap();
        let stale = prepare();
        assert!(stale.needs_summary());
        let response = OkCompacter.chat(stale.request("fixture")).await.unwrap();
        append();
        assert!(stale.finish(&store, &sid, Some(response)).is_err());
        assert_eq!(
            store.get_session(&sid).unwrap().unwrap().summary_cursor,
            original.summary_cursor
        );
        assert_eq!(store.list_events(&sid).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn 超阈值_触发压缩_摘要持久化() {
        let (store, sid) = test_store_with(30);
        let provider: Arc<dyn LlmProvider> = Arc::new(OkCompacter);
        let c = try_ensure_compacted(
            &store,
            &provider,
            "m",
            &sid,
            CompactParams {
                trigger: 10,
                sliding: false,
                keep: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // 摘要来自替身固定返回
        assert_eq!(c.summary.as_deref(), Some("合并摘要：目标与结论"));
        // 保留窗口至少 5 条。第 25 条是问题，必须与紧随的回答一起保留。
        assert!(c.recent.contains("消息24") && c.recent.contains("消息25"));
        assert!(c.recent.contains("消息29"));
        assert!(!c.recent.contains("消息0"));
        // 摘要已持久化到会话
        let s = store.get_session(&sid).unwrap().unwrap();
        assert_eq!(s.rolling_summary.as_deref(), Some("合并摘要：目标与结论"));
        assert_eq!(s.summary_upto, Some(24));
    }

    #[tokio::test]
    async fn 压缩失败_沿用旧摘要_不阻断() {
        let (store, sid) = test_store_with(30);
        // 先用成功替身建立旧摘要
        let ok: Arc<dyn LlmProvider> = Arc::new(OkCompacter);
        try_ensure_compacted(
            &store,
            &ok,
            "m",
            &sid,
            CompactParams {
                trigger: 10,
                sliding: false,
                keep: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // 再追加消息后用失败替身压缩：应沿用旧摘要
        store
            .add_message(
                &sid,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::报告, "追加消息")],
            )
            .unwrap();
        let fail: Arc<dyn LlmProvider> = Arc::new(FailCompacter);
        let c = try_ensure_compacted(
            &store,
            &fail,
            "m",
            &sid,
            CompactParams {
                trigger: 10,
                sliding: false,
                keep: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(c.summary.as_deref(), Some("合并摘要：目标与结论"));
        // 最近窗口仍包含最新消息原文
        assert!(c.recent.contains("追加消息"));
    }

    #[tokio::test]
    async fn 超过500条使用稳定游标_失败不前移且重试只压新增区间() {
        let (store, sid) = test_store_with(520);
        let prompts = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let params = CompactParams {
            trigger: 20,
            keep: 12,
            ..Default::default()
        };
        // 模拟修复前从最近 500 条切片得到的相对游标；完整历史超过 500 条时必须重建，
        // 不能把该摘要误认为从会话开头起覆盖了 488 条。
        store.update_compaction(&sid, "旧版相对摘要", 488).unwrap();

        let first: Arc<dyn LlmProvider> = Arc::new(RecordingCompacter {
            prompts: prompts.clone(),
            content: "初始摘要".into(),
            fail: false,
        });
        try_ensure_compacted(&store, &first, "m", &sid, params)
            .await
            .unwrap();
        let before = store.get_session(&sid).unwrap().unwrap();
        assert_eq!(before.summary_upto, Some(508));
        let original_cursor = before.summary_cursor.clone().expect("应保存消息游标");
        assert_eq!(
            original_cursor,
            store.list_messages(&sid, 0).unwrap()[507].id,
            "游标指向完整历史中最后一条已压缩消息"
        );

        for i in 0..14 {
            let text = if i == 0 {
                "新增事实-超过500条".to_string()
            } else {
                format!("新增尾部{i}")
            };
            store
                .add_message(
                    &sid,
                    if i == 1 {
                        MessageRole::Orchestrator
                    } else {
                        MessageRole::User
                    },
                    None,
                    vec![Statement::new(SpeechTag::报告, text)],
                )
                .unwrap();
        }

        let failed: Arc<dyn LlmProvider> = Arc::new(RecordingCompacter {
            prompts: prompts.clone(),
            content: String::new(),
            fail: true,
        });
        let on_failure = try_ensure_compacted(&store, &failed, "m", &sid, params)
            .await
            .unwrap();
        assert_eq!(on_failure.summary.as_deref(), Some("初始摘要"));
        let after_failure = store.get_session(&sid).unwrap().unwrap();
        assert_eq!(after_failure.summary_upto, Some(508));
        assert_eq!(
            after_failure.summary_cursor.as_deref(),
            Some(original_cursor.as_str())
        );

        let retry: Arc<dyn LlmProvider> = Arc::new(RecordingCompacter {
            prompts: prompts.clone(),
            content: "重试后摘要".into(),
            fail: false,
        });
        let completed = try_ensure_compacted(&store, &retry, "m", &sid, params)
            .await
            .unwrap();
        assert_eq!(completed.summary.as_deref(), Some("重试后摘要"));
        let after_retry = store.get_session(&sid).unwrap().unwrap();
        assert_eq!(after_retry.summary_upto, Some(522));
        assert!(completed.recent.contains("新增尾部2") && completed.recent.contains("新增尾部13"));
        assert_ne!(
            after_retry.summary_cursor.as_deref(),
            Some(original_cursor.as_str())
        );

        let prompts = prompts.lock();
        assert_eq!(prompts.len(), 3);
        assert!(prompts[0].contains("消息0"), "首次压缩应覆盖会话开头");
        assert!(
            !prompts[0].contains("旧版相对摘要"),
            "不可信任旧相对游标摘要"
        );
        for prompt in &prompts[1..] {
            assert!(
                prompt.contains("新增事实-超过500条"),
                "增量区间应保留新事实"
            );
            assert!(!prompt.contains("消息0"), "重试不得重压已处理的历史前缀");
        }
    }

    #[tokio::test]
    async fn 动态压缩超过500条后从稳定游标增量继续() {
        let (store, sid) = test_store_with(520);
        let prompts = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let first: Arc<dyn LlmProvider> = Arc::new(RecordingCompacter {
            prompts: prompts.clone(),
            content: "初始摘要".into(),
            fail: false,
        });
        assert_eq!(
            compact_now(&store, &first, "m", &sid, 12, "").await,
            Some(("初始摘要".into(), 508))
        );

        for i in 0..14 {
            let text = if i == 0 {
                "动态新增事实".to_string()
            } else {
                format!("动态尾部{i}")
            };
            store
                .add_message(
                    &sid,
                    if i == 1 {
                        MessageRole::Orchestrator
                    } else {
                        MessageRole::User
                    },
                    None,
                    vec![Statement::new(SpeechTag::报告, text)],
                )
                .unwrap();
        }

        let next: Arc<dyn LlmProvider> = Arc::new(RecordingCompacter {
            prompts: prompts.clone(),
            content: "增量摘要".into(),
            fail: false,
        });
        assert_eq!(
            compact_now(&store, &next, "m", &sid, 12, "").await,
            Some(("增量摘要".into(), 14))
        );
        assert_eq!(
            compact_now(&store, &next, "m", &sid, 2, "").await,
            None,
            "再缩小窗口也不能压掉连续未答的十二条输入"
        );
        assert_eq!(
            store.get_session(&sid).unwrap().unwrap().summary_upto,
            Some(522)
        );
        let prompts = prompts.lock();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains("动态新增事实"));
        assert!(prompts[1].contains("动态尾部1"));
        assert!(!prompts[1].contains("动态尾部2"));
        assert!(!prompts[1].contains("消息0"));
    }

    #[test]
    fn params_default_matches_consts() {
        let p = CompactParams::default();
        assert_eq!(p.trigger, COMPACT_TRIGGER);
        assert_eq!(p.keep, COMPACT_KEEP);
        assert!(!p.sliding, "默认非滑动窗口（既有行为）");
    }

    /// 滑动窗口模式（实验性，experiments.slidingContextWindow）：
    /// 超阈值也不发起压缩调用——失败 provider 不阻断即证明零 LLM 调用；
    /// 已有旧摘要沿用；窗口 = 最近 keep 条完整原文。
    #[tokio::test]
    async fn 滑动窗口_超阈值不压缩_窗口完整原文() {
        let (store, sid) = test_store_with(30);
        // 失败替身：若滑动模式仍调 LLM 压缩会返回 Err→摘要 None 且 panic 链路不可达；
        // 这里直接断言「无新摘要持久化 + 窗口外消息不进上下文」
        let provider: Arc<dyn LlmProvider> = Arc::new(FailCompacter);
        let c = try_ensure_compacted(
            &store,
            &provider,
            "m",
            &sid,
            CompactParams {
                trigger: 10,
                keep: 5,
                sliding: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // 无旧摘要可沿用：summary=None（未压缩，不是失败）
        assert!(c.summary.is_none(), "滑动模式不产生新摘要");
        // 奇数窗口向前扩一条，保留完整问答。
        assert!(c.recent.contains("消息24") && c.recent.contains("消息25"));
        assert!(c.recent.contains("消息29"), "窗口含最新消息");
        assert!(!c.recent.contains("消息0"), "窗口外消息不进上下文");
        // 会话无摘要持久化（压缩零调用）
        let s = store.get_session(&sid).unwrap().unwrap();
        assert!(s.rolling_summary.is_none());
        assert_eq!(s.summary_upto, None);
    }

    /// 滑动窗口 + 已有旧摘要：沿用旧摘要（不追加压缩），新窗口滑过旧边界
    #[tokio::test]
    async fn 滑动窗口_已有旧摘要_沿用不追压() {
        let (store, sid) = test_store_with(30);
        // 先以常规模式建立摘要（upto=24）
        let ok: Arc<dyn LlmProvider> = Arc::new(OkCompacter);
        try_ensure_compacted(
            &store,
            &ok,
            "m",
            &sid,
            CompactParams {
                trigger: 10,
                keep: 5,
                sliding: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // 追加消息后切滑动模式：沿用旧摘要，不再压（FailCompacter 证明零调用）
        store
            .add_message(
                &sid,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::报告, "追加消息")],
            )
            .unwrap();
        let fail: Arc<dyn LlmProvider> = Arc::new(FailCompacter);
        let c = try_ensure_compacted(
            &store,
            &fail,
            "m",
            &sid,
            CompactParams {
                trigger: 10,
                keep: 5,
                sliding: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            c.summary.as_deref(),
            Some("合并摘要：目标与结论"),
            "沿用旧摘要"
        );
        assert!(c.recent.contains("追加消息"), "窗口含最新消息");
        // summary_upto 不变（未追压）
        let s = store.get_session(&sid).unwrap().unwrap();
        assert_eq!(s.summary_upto, Some(24));
    }

    // ---------------- 双判据触发（compaction-tuning） ----------------

    /// token 占比触发：条数未到条数阈值，但估算字符已超预算占比线 → token-ratio
    #[test]
    fn 触发判定_token占比先到() {
        // 5 条短消息（条数不超 10），但预算占比线压得很低：必超
        let msgs: Vec<ChatMessage> = (0..5)
            .map(|i| mk_msg(MessageRole::User, &format!("消息{i}")))
            .collect();
        let (hit, reason) = compact_trigger(
            &msgs,
            &CompactParams {
                trigger: 10,
                trigger_ratio: 0.6,
                budget_chars: Some(4), // 占比线 = 4 × 0.6 = 2 字符，5 条必超
                ..Default::default()
            },
        );
        assert!(hit);
        assert_eq!(reason, "token-ratio");
    }

    /// 未达不触发：占比线与条数线都没到 → 不压缩（返回全量原文）
    #[test]
    fn 触发判定_未达不触发() {
        let msgs: Vec<ChatMessage> = (0..5)
            .map(|i| mk_msg(MessageRole::User, &format!("消息{i}")))
            .collect();
        let (hit, reason) = compact_trigger(
            &msgs,
            &CompactParams {
                trigger: 10,
                trigger_ratio: 0.6,
                budget_chars: Some(10_000), // 占比线 6000 字符，远未到
                ..Default::default()
            },
        );
        assert!(!hit);
        assert_eq!(reason, "");
    }

    /// 条数兜底：token 判据关闭（trigger_ratio=0 或无预算基数），
    /// 条数超阈值仍触发 → count-fallback（= 旧行为）
    #[test]
    fn 触发判定_条数兜底() {
        let msgs: Vec<ChatMessage> = (0..30)
            .map(|i| mk_msg(MessageRole::User, &format!("消息{i}")))
            .collect();
        // ratio=0：token 判据关闭，仅条数
        let (hit, reason) = compact_trigger(
            &msgs,
            &CompactParams {
                trigger: 10,
                trigger_ratio: 0.0,
                budget_chars: Some(10_000),
                ..Default::default()
            },
        );
        assert!(hit);
        assert_eq!(reason, "count-fallback");
        // 无预算基数：同样只剩条数
        let (hit2, reason2) = compact_trigger(
            &msgs,
            &CompactParams {
                trigger: 10,
                budget_chars: None,
                ..Default::default()
            },
        );
        assert!(hit2);
        assert_eq!(reason2, "count-fallback");
    }

    /// 关闭回退现状：ratio=0 + 无基数 = 既有条数判据，条数也没到 → 不压缩
    #[test]
    fn 触发判定_关闭回退现状() {
        let msgs: Vec<ChatMessage> = (0..5)
            .map(|i| mk_msg(MessageRole::User, &format!("消息{i}")))
            .collect();
        let (hit, reason) = compact_trigger(
            &msgs,
            &CompactParams {
                trigger: 10,
                trigger_ratio: 0.0,
                budget_chars: None,
                ..Default::default()
            },
        );
        assert!(!hit);
        assert_eq!(reason, "");
    }

    /// 端到端：token 占比先到 → 真压缩 + context.compact 事件落库
    /// （trigger/beforeTokens/afterTokens/compactedMessages 新载荷）
    #[tokio::test]
    async fn token占比触发_压缩留痕事件() {
        // 本地构造长消息（每条 60 字符）：保证压缩后净缩量可断言
        let dir = std::env::temp_dir().join(format!("exm-compact-{}", uuid::Uuid::new_v4()));
        let store = Store::open(&dir).expect("打开测试存储失败");
        let sid = store.create_session("压缩测试", "g1").unwrap().id;
        for i in 0..5 {
            store
                .add_message(
                    &sid,
                    if i == 2 {
                        MessageRole::Orchestrator
                    } else {
                        MessageRole::User
                    },
                    None,
                    vec![Statement::new(
                        SpeechTag::报告,
                        format!("消息{i}：{}", "背景细节".repeat(12)),
                    )],
                )
                .unwrap();
        }
        let store = Arc::new(store);
        let provider: Arc<dyn LlmProvider> = Arc::new(OkCompacter);
        let c = try_ensure_compacted(
            &store,
            &provider,
            "m",
            &sid,
            CompactParams {
                trigger: 100, // 条数判据关死，只走 token
                trigger_ratio: 0.6,
                budget_chars: Some(4),
                keep: 2,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // 压缩发生：摘要来自替身
        assert_eq!(c.summary.as_deref(), Some("合并摘要：目标与结论"));
        // 事件落库：kind=context.compact（序列化为 "type"），含新载荷
        let events = store.list_events(&sid).unwrap();
        let ev = events
            .iter()
            .find(|e| e["type"] == "context.compact")
            .expect("context.compact 事件应落库");
        assert_eq!(ev["payload"]["trigger"], "token-ratio");
        assert_eq!(ev["payload"]["compactedMessages"], 3, "5 条压 3 留 2");
        let before = ev["payload"]["beforeTokens"].as_u64().unwrap();
        let after = ev["payload"]["afterTokens"].as_u64().unwrap();
        assert!(
            after < before,
            "压缩后估算用量应小于压缩前：before={before} after={after}"
        );
    }

    /// 条数触发的事件 trigger=count-fallback（新载荷在两条路径都留痕）
    #[tokio::test]
    async fn 条数触发_事件trigger为count_fallback() {
        let (store, sid) = test_store_with(30);
        let provider: Arc<dyn LlmProvider> = Arc::new(OkCompacter);
        let _ = try_ensure_compacted(
            &store,
            &provider,
            "m",
            &sid,
            CompactParams {
                trigger: 10,
                keep: 5,
                trigger_ratio: 0.0,
                budget_chars: Some(10_000),
                sliding: false,
            },
        )
        .await
        .unwrap();
        let events = store.list_events(&sid).unwrap();
        let ev = events
            .iter()
            .find(|e| e["type"] == "context.compact")
            .expect("context.compact 事件应落库");
        assert_eq!(ev["payload"]["trigger"], "count-fallback");
    }
}
