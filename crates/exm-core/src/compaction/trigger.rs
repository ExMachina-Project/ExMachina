//! 共享的例行触发纯判定。没有I/O，不授予治理权，不证明最终请求满足窗口。
//! 模型身份与策略来自同一候选。进度只能来自本次已核验历史，缺失时拒绝按轮判定。

use crate::config::CompactionTrigger;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyComparison {
    /// 滚动压缩保留原来的 f32 乘积转usize后严格超过判据。
    Rolling,
    /// 剔除历史保留原来的 f64(chars) >= f64(budget) * f64(f32(ratio))。
    Projection,
}

#[derive(Debug, Clone, Copy)]
pub struct LegacyCondition {
    pub ratio: f32,
    pub budget_chars: Option<usize>,
    pub count_above: usize,
    pub comparison: LegacyComparison,
}

#[derive(Debug, Clone, Copy)]
pub struct RoutineInput {
    pub history_chars: usize,
    pub message_count: usize,
    /// 只能来自同一有效历史/快照的已核验周期进度；未知不是0。
    pub completed_turns: Option<u64>,
    /// 实际业务候选的窗口，不接受Summary用途或提供商默认项代替。
    pub context_window: Option<u64>,
    pub context_budget_ratio: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineReason {
    TokenRatio,
    CountFallback,
    TurnCount,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineThreshold {
    Inherited,
    Context { budget_tokens: u64, at_tokens: u64 },
    Turns { every: u64, completed: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineDecision {
    pub reason: Option<RoutineReason>,
    pub threshold: RoutineThreshold,
}

/// 业务候选与其生效参数。不能用辅助 Summary 路由或回退链的最小窗口替代。
#[derive(Clone, Copy)]
pub(crate) struct BusinessPolicy<'a> {
    pub target: &'a crate::provider::CompactionCandidate,
    pub budget_ratio: f64,
}

pub(crate) struct Assessment {
    pub decision: RoutineDecision,
    pub metadata: serde_json::Value,
}

impl BusinessPolicy<'_> {
    pub(crate) fn assess(
        self,
        legacy: LegacyCondition,
        history_chars: usize,
        message_count: usize,
        completed_turns: Option<u64>,
    ) -> Result<Assessment, TriggerError> {
        let input = RoutineInput {
            history_chars,
            message_count,
            completed_turns,
            context_window: self.target.context_window,
            context_budget_ratio: self.budget_ratio,
        };
        let decision = decide(self.target.compaction_trigger, input, legacy)?;
        let (mode, threshold) = match decision.threshold {
            RoutineThreshold::Inherited => (
                "inherit",
                serde_json::json!({
                    "triggerRatio":legacy.ratio,"countAbove":legacy.count_above,
                }),
            ),
            RoutineThreshold::Context {
                budget_tokens,
                at_tokens,
            } => (
                "context",
                serde_json::json!({
                    "budgetTokens":budget_tokens, "atTokens":at_tokens,
                }),
            ),
            RoutineThreshold::Turns { every, .. } => ("turns", serde_json::json!({"every":every})),
        };
        Ok(Assessment {
            decision,
            metadata: serde_json::json!({
                "profile":self.target.profile, "model":self.target.model, "strategy":mode,
                "strategySource":if mode == "inherit" { "global" } else { "model" },
                "windowTokens":self.target.context_window, "budgetRatio":self.budget_ratio,
                "threshold":threshold, "completedTurns":completed_turns,
            }),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerError {
    InvalidStrategy,
    UnknownWindow,
    InvalidBudget,
    ProgressUnverified,
    ArithmeticOverflow,
}

impl RoutineReason {
    pub fn key(self) -> &'static str {
        match self {
            Self::TokenRatio => "token-ratio",
            Self::CountFallback => "count-fallback",
            Self::TurnCount => "turn-count",
        }
    }
}

impl std::fmt::Display for TriggerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidStrategy => "模型压缩策略无效",
            Self::UnknownWindow => "实际业务模型的窗口未知",
            Self::InvalidBudget => "实际业务模型的上下文预算无效",
            Self::ProgressUnverified => "完成问答周期进度尚未核验",
            Self::ArithmeticOverflow => "模型压缩阈值运算越界",
        })
    }
}

impl std::error::Error for TriggerError {}

/// 既有路径保留各自的浮点比较、计数单位与优先级，不用统一精度重写继承边界。
pub fn inherited(
    history_chars: usize,
    count: usize,
    legacy: LegacyCondition,
) -> Option<RoutineReason> {
    let token_due = legacy.ratio > 0.0
        && legacy
            .budget_chars
            .is_some_and(|budget| match legacy.comparison {
                LegacyComparison::Rolling => {
                    history_chars > (budget as f32 * legacy.ratio) as usize
                }
                LegacyComparison::Projection => {
                    history_chars as f64 >= budget as f64 * f64::from(legacy.ratio)
                }
            });
    if token_due {
        Some(RoutineReason::TokenRatio)
    } else if count > legacy.count_above {
        Some(RoutineReason::CountFallback)
    } else {
        None
    }
}

/// 三种策略仅选择一种例行条件。到期不等于有旧段可治理，也不推进周期或启动模型。
///
/// 显式占比按两个参数各自最短往返十进制值计算。实际业务窗口乘预算比例向下
/// 取整，所得整数预算再乘模型占比向上取整。历史沿用 budget::est_tokens 的
/// 整数估算，达到阈值即到期。此精度规则不改变继承路径的浮点比较。
pub fn decide(
    strategy: Option<CompactionTrigger>,
    input: RoutineInput,
    legacy: LegacyCondition,
) -> Result<RoutineDecision, TriggerError> {
    let strategy = strategy.unwrap_or(CompactionTrigger::Inherit);
    match strategy {
        CompactionTrigger::Inherit => Ok(RoutineDecision {
            reason: inherited(input.history_chars, input.message_count, legacy),
            threshold: RoutineThreshold::Inherited,
        }),
        CompactionTrigger::Context { ratio } => {
            let window = input
                .context_window
                .filter(|window| *window > 0)
                .ok_or(TriggerError::UnknownWindow)?;
            strategy
                .validate_for_window(window)
                .map_err(|_| TriggerError::InvalidStrategy)?;
            if !input.context_budget_ratio.is_finite()
                || !(0.5..=1.0).contains(&input.context_budget_ratio)
            {
                return Err(TriggerError::InvalidBudget);
            }
            let (budget_n, budget_d) = decimal_ratio(input.context_budget_ratio)?;
            let budget = u128::from(window)
                .checked_mul(budget_n)
                .ok_or(TriggerError::ArithmeticOverflow)?
                / budget_d;
            let budget_tokens =
                u64::try_from(budget).map_err(|_| TriggerError::ArithmeticOverflow)?;
            if budget_tokens == 0 {
                return Err(TriggerError::InvalidBudget);
            }
            let (ratio_n, ratio_d) = decimal_ratio(ratio)?;
            let product = budget
                .checked_mul(ratio_n)
                .ok_or(TriggerError::ArithmeticOverflow)?;
            let at_tokens = u64::try_from(product.div_ceil(ratio_d))
                .map_err(|_| TriggerError::ArithmeticOverflow)?;
            let tokens = u64::try_from(crate::budget::est_tokens(input.history_chars))
                .map_err(|_| TriggerError::ArithmeticOverflow)?;
            Ok(RoutineDecision {
                reason: (tokens >= at_tokens).then_some(RoutineReason::TokenRatio),
                threshold: RoutineThreshold::Context {
                    budget_tokens,
                    at_tokens,
                },
            })
        }
        CompactionTrigger::Turns { every } => {
            strategy
                .validate_for_window(0)
                .map_err(|_| TriggerError::InvalidStrategy)?;
            let completed = input
                .completed_turns
                .ok_or(TriggerError::ProgressUnverified)?;
            Ok(RoutineDecision {
                reason: (completed >= every).then_some(RoutineReason::TurnCount),
                threshold: RoutineThreshold::Turns { every, completed },
            })
        }
        CompactionTrigger::Invalid => Err(TriggerError::InvalidStrategy),
    }
}

/// 显式模式按f64可往返的最短十进制值解释参数，再用整数做乘除。
/// 例如0.65精确表示65/100，不受预算乘积临界点的二进制浮点舍入影响。
/// 这里只接受已校验的[0.1,1]；checked运算异常拒绝，不能饱和成一个可用阈值。
fn decimal_ratio(value: f64) -> Result<(u128, u128), TriggerError> {
    if !value.is_finite() || !(0.1..=1.0).contains(&value) {
        return Err(TriggerError::InvalidStrategy);
    }
    let decimal = value.to_string();
    let (integer, fraction) = decimal.split_once('.').unwrap_or((&decimal, ""));
    let whole: u128 = integer
        .parse()
        .map_err(|_| TriggerError::ArithmeticOverflow)?;
    let digits = u32::try_from(fraction.len()).map_err(|_| TriggerError::ArithmeticOverflow)?;
    let denominator = 10_u128
        .checked_pow(digits)
        .ok_or(TriggerError::ArithmeticOverflow)?;
    let numerator = if fraction.is_empty() {
        0
    } else {
        fraction
            .parse::<u128>()
            .map_err(|_| TriggerError::ArithmeticOverflow)?
    };
    let numerator = whole
        .checked_mul(denominator)
        .and_then(|whole| whole.checked_add(numerator))
        .ok_or(TriggerError::ArithmeticOverflow)?;
    Ok((numerator, denominator))
}

#[cfg(test)]
mod tests;
