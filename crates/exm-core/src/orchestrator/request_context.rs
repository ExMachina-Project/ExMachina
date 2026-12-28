//! One history cut per business round. Render a fresh copy for each authorized
//! candidate so fallback and subsequent tool calls never reuse destructive trims.
use super::{AgentDefinition, ChatMessage, MessageRole, Orchestrator};
use crate::{
    compaction::{trigger::BusinessPolicy, RollingHistory},
    provider::{CompactionCandidate, LlmProvider, ToolSpec},
    runtime::context::{bound_round_context, request_chars, validate_batches},
    tools::ToolGateway,
};
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::sync::Arc;

mod managed;

pub(crate) type Candidate = (String, Arc<dyn LlmProvider>, String);
const OUTPUT_RESERVE: u32 = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HistoryMode {
    Single,
    Directed,
    Planning,
}

struct HistoryInput {
    mode: HistoryMode,
    def: AgentDefinition,
    selected: CompactionCandidate,
    history: RollingHistory,
    pending: usize,
}

impl HistoryInput {
    fn parts(&self) -> (&[crate::types::ChatMessage], &[crate::types::ChatMessage]) {
        let rows = self.history.uncovered();
        rows.split_at(rows.len().saturating_sub(self.pending))
    }

    fn render(&self, messages: &mut Vec<ChatMessage>) -> Result<()> {
        let summary = self.history.summary();
        let (rows, pending) = self.parts();
        if self.mode == HistoryMode::Planning {
            let mut history = rows.to_vec();
            history.extend(
                pending
                    .iter()
                    .filter(|m| {
                        m.agent_id
                            .as_deref()
                            .is_some_and(|id| id.starts_with("imctx:"))
                    })
                    .cloned(),
            );
            let recent = crate::compaction::render_recent(&history);
            let mut block = String::new();
            if let Some(text) = summary {
                block.push_str(&format!("## 会话上下文（更早对话摘要）\n{text}\n\n"));
            }
            if !recent.is_empty() {
                block.push_str(&format!("## 最近对话\n{recent}\n\n"));
            }
            let task = messages
                .get_mut(1)
                .filter(|m| m.role == "user")
                .context("缺少规划任务输入")?;
            task.content.insert_str(0, &block);
        } else {
            let system = messages
                .first_mut()
                .filter(|m| m.role == "system")
                .context("缺少会话系统指令")?;
            if let Some(text) = summary {
                system
                    .content
                    .push_str(&format!("\n\n## 会话上下文（更早对话滚动摘要）\n{text}\n"));
            }
            let history = if self.mode == HistoryMode::Directed {
                super::history_with_ambient_labeled(rows, |m, content| match m.role {
                    MessageRole::Orchestrator => {
                        Some(ChatMessage::assistant(format!("【指挥体】{content}")))
                    }
                    MessageRole::Unit if m.agent_id.as_deref() == Some(&self.def.identifier) => {
                        Some(ChatMessage::assistant(content))
                    }
                    _ => None,
                })
            } else {
                super::history_with_ambient(rows)
            };
            messages.splice(1..1, history);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum OptionalBlock {
    Memory,
    Skills,
    Stats,
}
impl OptionalBlock {
    fn key(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Skills => "skills",
            Self::Stats => "stats",
        }
    }
}

#[derive(Default)]
pub(crate) struct RequestContext {
    history: Option<Box<HistoryInput>>,
    pub(super) projection: Option<crate::compaction::trigger::Assessment>,
    blocks: Vec<(OptionalBlock, std::ops::Range<usize>)>,
    explicit_limit: Option<usize>,
}

pub(crate) struct Prepared {
    pub messages: Vec<ChatMessage>,
    pub output: Option<u32>,
}

#[derive(Debug)]
pub(crate) struct BudgetBlocked;
impl std::fmt::Display for BudgetBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("受保护内容超出模型上下文预算，业务请求未发送")
    }
}
impl std::error::Error for BudgetBlocked {}

impl RequestContext {
    pub(crate) fn with_limit(limit: Option<usize>) -> Self {
        Self {
            explicit_limit: limit,
            ..Default::default()
        }
    }

    /// Only the host can register optional bytes at construction time. Headings
    /// or similar-looking content in a prompt cannot mark instructions removable.
    pub(crate) fn append(&mut self, prompt: &mut String, kind: OptionalBlock, body: &str) {
        if body.is_empty() {
            return;
        }
        let start = prompt.len();
        prompt.push_str(body);
        self.blocks.push((kind, start..prompt.len()));
    }

    pub(super) async fn begin(
        &mut self,
        host: &Orchestrator,
        def: &AgentDefinition,
        session: &str,
        input: &str,
        mode: HistoryMode,
        target: &CompactionCandidate,
    ) -> Result<Vec<ChatMessage>> {
        let params = host.compact_params(target.context_window, mode != HistoryMode::Planning);
        if host.context_experiments().context_pruning {
            let (rows, assessment) = host
                .project_history_for(
                    def,
                    session,
                    params,
                    mode == HistoryMode::Directed,
                    target,
                    (mode == HistoryMode::Planning).then_some(input),
                )
                .await?;
            self.projection = Some(assessment);
            return Ok(rows);
        }
        let history = host
            .compact_for_agent(def, session, params, mode == HistoryMode::Directed, target)
            .await?;
        let rows = history.uncovered();
        let pending = if mode != HistoryMode::Planning
            || super::pending_inputs_from(rows).as_deref() == Some(input)
        {
            rows.iter()
                .rev()
                .take_while(|row| row.role == MessageRole::User)
                .count()
        } else {
            0
        };
        let inputs = if mode == HistoryMode::Planning {
            Vec::new()
        } else {
            super::history_with_ambient(&rows[rows.len() - pending..])
        };
        self.history = Some(Box::new(HistoryInput {
            mode,
            def: def.clone(),
            selected: target.clone(),
            history,
            pending,
        }));
        Ok(inputs)
    }

    pub(crate) fn refresh_manual(
        &mut self,
        store: &crate::store::Store,
        session: &str,
    ) -> Result<()> {
        if let Some(input) = &mut self.history {
            if crate::context_pruning::execution::take_manual_summary(session) {
                input.history.refresh_manual(store, session)?;
                ensure!(
                    input.history.uncovered().len() >= input.pending,
                    "主动压缩覆盖了本轮输入"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn render(&self, messages: &[ChatMessage]) -> Result<Vec<ChatMessage>> {
        let mut copy = messages.to_vec();
        if let Some(source) = &self.history {
            source.render(&mut copy)?;
        }
        Ok(copy)
    }

    pub(crate) fn trim_blocks(
        &self,
        messages: &mut [ChatMessage],
        tools: &[ToolSpec],
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        let mut trims = Vec::new();
        if self.blocks.is_empty() || request_chars(messages, tools)? <= limit {
            return Ok(trims);
        }
        let prompt = messages
            .first_mut()
            .filter(|m| m.role == "system")
            .context("缺少系统提示来源")?;
        let original = prompt.content.clone();
        for priority in [
            OptionalBlock::Memory,
            OptionalBlock::Skills,
            OptionalBlock::Stats,
        ] {
            if !self.blocks.iter().any(|(kind, _)| *kind == priority) {
                continue;
            }
            let mut updated = original.clone();
            for (kind, range) in self.blocks.iter().rev() {
                if *kind <= priority {
                    let block = updated
                        .get(range.clone())
                        .context("可裁剪注入块边界已变化")?;
                    if *kind == priority {
                        trims.push(json!({"block": kind.key(), "fromChars":block.chars().count(), "toChars":0}));
                    }
                    updated.replace_range(range.clone(), "");
                }
            }
            messages[0].content = updated;
            if request_chars(messages, tools)? <= limit {
                break;
            }
        }
        Ok(trims)
    }

    /// Budget the exact candidate at its existing dispatch point. The caller's
    /// explicit limit is used by standalone runtimes without a registered pool.
    pub(crate) async fn prepare(
        &mut self,
        host: Option<&Orchestrator>,
        gateway: &ToolGateway,
        session: &str,
        candidate: &Candidate,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<Prepared> {
        self.prepare_with(host, gateway, session, candidate, messages, tools, Ok)
            .await
    }

    /// Inject required instructions into each fresh rendering, including a
    /// second assembly after emergency history publication. Maintenance only
    /// runs once, outside this function.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_with(
        &mut self,
        host: Option<&Orchestrator>,
        gateway: &ToolGateway,
        session: &str,
        candidate: &Candidate,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        mut inject: impl FnMut(Vec<ChatMessage>) -> Result<Vec<ChatMessage>>,
    ) -> Result<Prepared> {
        let ratio = gateway.context_budget_ratio();
        let target = match host {
            Some(host) => host.model_pool.compaction_candidate(candidate)?,
            None => CompactionCandidate {
                profile: candidate.0.clone(),
                model: candidate.2.clone(),
                context_window: None,
                compaction_trigger: None,
            },
        };
        if let Some(input) = &mut self.history {
            if input.selected != target {
                let host = host.context("业务候选失去原模型池，未发送请求")?;
                let params =
                    host.compact_params(target.context_window, input.mode != HistoryMode::Planning);
                input.history.retarget(
                    params,
                    BusinessPolicy {
                        target: &target,
                        budget_ratio: ratio,
                    },
                )?;
                host.apply_rolling_summary(&input.def, session, &mut input.history)
                    .await?;
                input.selected = target.clone();
            }
        }
        let mut copy = inject(self.render(messages)?)?;
        validate_batches(&copy)?;
        let output = |chars| {
            target
                .context_window
                .map(|window| output_cap(window, chars, candidate.1.name()))
        };
        let window_limit = target
            .context_window
            .map(|window| input_chars(window, ratio));
        let limit = match (window_limit, self.explicit_limit) {
            (Some(window), Some(bound)) => Some(window.min(bound)),
            (window, bound) => window.or(bound),
        };
        let Some(limit) = limit else {
            // No other candidate can supply a missing model window.
            return Ok(Prepared {
                messages: copy,
                output: None,
            });
        };
        let before = request_chars(&copy, tools)?;
        if before <= limit {
            return Ok(Prepared {
                messages: copy,
                output: output(before),
            });
        }
        let mut metadata = if let Some(source) = &self.history {
            source
                .history
                .policy_metadata()
                .cloned()
                .unwrap_or_else(|| json!({}))
        } else {
            let strategy = target
                .compaction_trigger
                .unwrap_or(crate::config::CompactionTrigger::Inherit);
            json!({ "profile":target.profile, "model":target.model, "windowTokens":target.context_window,
                "strategy":serde_json::to_value(strategy)?["mode"], "threshold":strategy,
                "strategySource":if matches!(strategy, crate::config::CompactionTrigger::Inherit) {"global"} else {"model"},
                "budgetRatio":ratio })
        };
        let mut history_changed = false;
        if let Some(input) = &mut self.history {
            if input.history.budget_guard() {
                let host = host.context("上下文保护缺少原模型池")?;
                host.apply_rolling_summary(&input.def, session, &mut input.history)
                    .await?;
                copy = inject(self.render(messages)?)?;
                history_changed = request_chars(&copy, tools)? != before;
            }
        }
        let trims = self.trim_blocks(&mut copy, tools, limit)?;
        let result = bound_round_context(&copy, tools, limit);
        let after = match &result {
            Ok(bounded) => bounded.retained_chars,
            Err(_) => request_chars(&copy, tools)?,
        };
        let extra = json!({
            "source":"round_tool_context", "trigger":"budget-guard",
            "result":if result.is_err() {"blocked"} else if history_changed && trims.is_empty() && after == request_chars(&copy, tools)? {"history"} else {"trimmed"},
            "maxChars":limit, "beforeChars":before, "afterChars":after,
            "outputReserveTokens":result.as_ref().ok().and_then(|_| output(after)),
            "beforeTokens":crate::budget::est_tokens(before), "afterTokens":crate::budget::est_tokens(after),
            "trims":trims, "removedMessages":0,
            "shortenedMessages":result.as_ref().ok().map(|r| r.shortened_messages),
            "preservedReferences":result.as_ref().ok().map(|r| r.preserved_references),
        });
        metadata
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        gateway.emit_and_persist(crate::types::CoreEvent {
            kind: "context.trim".into(),
            session_id: session.into(),
            payload: metadata,
        });
        let bounded = result.context(BudgetBlocked)?;
        ensure!(bounded.retained_chars <= limit, BudgetBlocked);
        Ok(Prepared {
            messages: bounded.messages,
            output: output(after),
        })
    }
}

/// Keep the configured response ceiling whenever the measured input leaves
/// room. The minimum reservation is not a universal 2048-token reply limit.
fn output_cap(window: u64, chars: usize, provider: &str) -> u32 {
    let used = chars.div_ceil(crate::budget::CHARS_PER_TOKEN) as u64;
    let remaining = u32::try_from(window.saturating_sub(used)).unwrap_or(u32::MAX);
    let configured = match provider {
        "anthropic" => match crate::provider::reasoning_effort().as_deref() {
            Some("low") => 3072,
            Some("high") => 17408,
            Some(_) => 9216,
            None => 1024,
        },
        _ => crate::provider::reasoning_token_cap().unwrap_or(16_384),
    };
    remaining.min(configured)
}

fn output_reserve(window: u64) -> u32 {
    (window / 4).clamp(1, u64::from(OUTPUT_RESERVE)) as u32
}

pub(crate) fn input_chars(window: u64, ratio: f64) -> usize {
    let safe = ((window as f64 * ratio).floor() as u64)
        .min(window.saturating_sub(u64::from(output_reserve(window))));
    usize::try_from(safe)
        .unwrap_or(usize::MAX)
        .saturating_mul(crate::budget::CHARS_PER_TOKEN)
}
