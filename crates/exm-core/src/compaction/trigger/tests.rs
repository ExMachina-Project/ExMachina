use super::*;

fn input() -> RoutineInput {
    RoutineInput {
        history_chars: 0,
        message_count: 0,
        completed_turns: Some(0),
        context_window: Some(10_000),
        context_budget_ratio: 0.8,
    }
}

fn legacy() -> LegacyCondition {
    LegacyCondition {
        ratio: 0.6,
        budget_chars: Some(32_000),
        count_above: 20,
        comparison: LegacyComparison::Rolling,
    }
}

#[test]
fn inherit_keeps_rolling_strict_and_projection_inclusive_comparisons() {
    let mut old = legacy();
    old.ratio = 0.5;
    let input = RoutineInput {
        history_chars: 16_000,
        ..input()
    };
    assert_eq!(decide(None, input, old).unwrap().reason, None);
    old.comparison = LegacyComparison::Projection;
    assert_eq!(
        decide(None, input, old).unwrap().reason,
        Some(RoutineReason::TokenRatio)
    );
}

#[test]
fn inherit_keeps_disabled_unknown_window_and_both_paths_message_fallbacks() {
    for count_above in [20, 40] {
        for (ratio, budget_chars) in [(0.0, Some(32_000)), (0.6, None)] {
            let old = LegacyCondition {
                count_above,
                ratio,
                budget_chars,
                ..legacy()
            };
            let boundary = RoutineInput {
                history_chars: 100_000,
                message_count: count_above,
                ..input()
            };
            assert_eq!(decide(None, boundary, old).unwrap().reason, None);
            let above = RoutineInput {
                message_count: count_above + 1,
                ..boundary
            };
            assert_eq!(
                decide(None, above, old).unwrap().reason,
                Some(RoutineReason::CountFallback)
            );
        }
    }
}

#[test]
fn inherit_uses_token_reason_when_both_existing_conditions_are_due() {
    let input = RoutineInput {
        history_chars: 32_000,
        message_count: 50,
        ..input()
    };
    assert_eq!(
        decide(None, input, legacy()).unwrap().reason,
        Some(RoutineReason::TokenRatio)
    );
    assert_eq!(
        decide(None, input, legacy()),
        decide(Some(CompactionTrigger::Inherit), input, legacy())
    );
}

#[test]
fn explicit_context_uses_effective_budget_and_reaches_4000_not_3999() {
    let strategy = Some(CompactionTrigger::Context { ratio: 0.5 });
    for (tokens, reason) in [(3999, None), (4000, Some(RoutineReason::TokenRatio))] {
        let input = RoutineInput {
            history_chars: tokens * 4,
            message_count: 10_000,
            ..input()
        };
        let decision = decide(strategy, input, legacy()).unwrap();
        assert_eq!(decision.reason, reason);
        assert_eq!(
            decision.threshold,
            RoutineThreshold::Context {
                budget_tokens: 8000,
                at_tokens: 4000
            }
        );
    }
}

#[test]
fn explicit_context_rounds_budget_down_but_fractional_threshold_up() {
    let input = RoutineInput {
        context_window: Some(19),
        context_budget_ratio: 0.8,
        history_chars: 7 * 4,
        ..input()
    };
    let strategy = Some(CompactionTrigger::Context { ratio: 0.5 });
    let decision = decide(strategy, input, legacy()).unwrap();
    assert_eq!(
        decision.threshold,
        RoutineThreshold::Context {
            budget_tokens: 15,
            at_tokens: 8
        }
    );
    assert_eq!(decision.reason, None);
    assert_eq!(
        decide(
            strategy,
            RoutineInput {
                history_chars: 8 * 4,
                ..input
            },
            legacy()
        )
        .unwrap()
        .reason,
        Some(RoutineReason::TokenRatio)
    );
}

#[test]
fn explicit_context_rejects_unknown_window_and_invalid_budget_without_count_fallback() {
    let strategy = Some(CompactionTrigger::Context { ratio: 0.65 });
    let base = RoutineInput {
        message_count: 10_000,
        ..input()
    };
    for context_window in [None, Some(0)] {
        assert_eq!(
            decide(
                strategy,
                RoutineInput {
                    context_window,
                    ..base
                },
                legacy()
            ),
            Err(TriggerError::UnknownWindow)
        );
    }
    for context_budget_ratio in [0.0, 0.49, 1.01, f64::NAN, f64::INFINITY] {
        assert_eq!(
            decide(
                strategy,
                RoutineInput {
                    context_budget_ratio,
                    ..base
                },
                legacy()
            ),
            Err(TriggerError::InvalidBudget)
        );
    }
}

#[test]
fn turns_ignore_tools_message_count_and_routine_ratio_but_never_invent_progress() {
    let strategy = Some(CompactionTrigger::Turns { every: 3 });
    let input = RoutineInput {
        message_count: 10_000,
        history_chars: 1_000_000,
        completed_turns: Some(2),
        context_window: None,
        ..input()
    };
    assert_eq!(decide(strategy, input, legacy()).unwrap().reason, None);
    assert_eq!(
        decide(
            strategy,
            RoutineInput {
                completed_turns: Some(3),
                ..input
            },
            legacy()
        )
        .unwrap()
        .reason,
        Some(RoutineReason::TurnCount)
    );
    assert_eq!(
        decide(
            strategy,
            RoutineInput {
                completed_turns: None,
                ..input
            },
            legacy()
        ),
        Err(TriggerError::ProgressUnverified)
    );
}

#[test]
fn editing_every_or_switching_strategy_never_mutates_history_progress() {
    let input = RoutineInput {
        completed_turns: Some(4),
        ..input()
    };
    assert_eq!(
        decide(Some(CompactionTrigger::Turns { every: 8 }), input, legacy())
            .unwrap()
            .reason,
        None
    );
    assert_eq!(
        decide(Some(CompactionTrigger::Turns { every: 3 }), input, legacy())
            .unwrap()
            .reason,
        Some(RoutineReason::TurnCount)
    );
    assert_eq!(input.completed_turns, Some(4));
    let other = RoutineInput {
        completed_turns: Some(1),
        ..input
    };
    assert_eq!(
        decide(Some(CompactionTrigger::Turns { every: 3 }), other, legacy())
            .unwrap()
            .reason,
        None
    );
}

#[test]
fn decimal_ratio_has_reproducible_tenths_and_large_window_arithmetic() {
    assert_eq!(decimal_ratio(0.65), Ok((65, 100)));
    assert_eq!(decimal_ratio(0.1), Ok((1, 10)));
    assert_eq!(decimal_ratio(1.0), Ok((1, 1)));
    let input = RoutineInput {
        context_window: Some(u64::MAX),
        context_budget_ratio: 1.0,
        ..input()
    };
    let decision = decide(
        Some(CompactionTrigger::Context { ratio: 0.1 }),
        input,
        legacy(),
    )
    .unwrap();
    assert_eq!(
        decision.threshold,
        RoutineThreshold::Context {
            budget_tokens: u64::MAX,
            at_tokens: u64::MAX / 10 + 1
        }
    );
}

#[test]
fn decimal_boundaries_use_the_actual_window_and_whole_estimated_tokens() {
    // 二进制浮点乘法会得到 57.999… 和 55.000…01，直接 floor/ceil 会错一档。
    for (window, budget_ratio, ratio, budget_tokens, at_tokens) in [
        (100, 0.58, 0.50, 58, 29),
        (100, 1.00, 0.55, 100, 55),
        (100, 0.50, 0.10, 50, 5),
        (100, 0.50, 0.95, 50, 48),
        (10_000, 0.80, 0.5000000000000001, 8000, 4001),
    ] {
        let threshold = usize::try_from(at_tokens).unwrap() * crate::budget::CHARS_PER_TOKEN;
        for (history_chars, reason) in [
            (threshold - 1, None),
            (threshold, Some(RoutineReason::TokenRatio)),
        ] {
            let input = RoutineInput {
                history_chars,
                message_count: usize::MAX,
                completed_turns: None,
                context_window: Some(window),
                context_budget_ratio: budget_ratio,
            };
            let old = LegacyCondition {
                ratio: 0.0,
                budget_chars: None,
                ..legacy()
            };
            let decision = decide(Some(CompactionTrigger::Context { ratio }), input, old).unwrap();
            assert_eq!(
                decision.threshold,
                RoutineThreshold::Context {
                    budget_tokens,
                    at_tokens
                }
            );
            assert_eq!(decision.reason, reason);
        }
    }
    let too_small = RoutineInput {
        context_window: Some(1),
        ..input()
    };
    assert_eq!(
        decide(
            Some(CompactionTrigger::Context { ratio: 0.5 }),
            too_small,
            legacy()
        ),
        Err(TriggerError::InvalidBudget)
    );
}

#[test]
fn large_thresholds_do_not_narrow_to_platform_sized_char_counts() {
    let input = RoutineInput {
        history_chars: usize::MAX,
        context_window: Some(u64::MAX),
        context_budget_ratio: 0.9999999999999999,
        ..input()
    };
    let decision = decide(
        Some(CompactionTrigger::Context {
            ratio: 0.9499999999999998,
        }),
        input,
        legacy(),
    )
    .unwrap();
    assert_eq!(decision.reason, None);
    assert_eq!(
        decision.threshold,
        RoutineThreshold::Context {
            budget_tokens: 18_446_744_073_709_549_770,
            at_tokens: 17_524_406_870_024_068_593,
        }
    );
    let every = crate::config::MAX_COMPACTION_TURNS;
    for completed in [every - 1, every, u64::MAX] {
        let progress = RoutineInput {
            completed_turns: Some(completed),
            ..input
        };
        let decision =
            decide(Some(CompactionTrigger::Turns { every }), progress, legacy()).unwrap();
        assert_eq!(
            decision.threshold,
            RoutineThreshold::Turns { every, completed }
        );
        assert_eq!(
            decision.reason,
            (completed >= every).then_some(RoutineReason::TurnCount)
        );
    }
}

#[test]
fn the_same_history_uses_only_the_selected_routine_condition() {
    use CompactionTrigger::{Context, Inherit, Turns};
    let history = RoutineInput {
        history_chars: 16_000,
        message_count: 51,
        completed_turns: Some(3),
        ..input()
    };
    for comparison in [LegacyComparison::Rolling, LegacyComparison::Projection] {
        let old = LegacyCondition {
            comparison,
            ..legacy()
        };
        for (strategy, expected) in [
            (Inherit, Some(RoutineReason::CountFallback)),
            (Context { ratio: 0.50 }, Some(RoutineReason::TokenRatio)),
            (Context { ratio: 0.65 }, None),
            (Turns { every: 3 }, Some(RoutineReason::TurnCount)),
            (Turns { every: 4 }, None),
        ] {
            let decision = decide(Some(strategy), history, old).unwrap();
            assert_eq!(decision.reason, expected);
        }
    }
}

#[test]
fn inherited_shared_decision_matches_both_original_equations() {
    for comparison in [LegacyComparison::Rolling, LegacyComparison::Projection] {
        for ratio in [0.0, 0.1, 0.5, 0.6, 0.95, -1.0, f32::NAN, f32::INFINITY] {
            for budget_chars in [None, Some(0), Some(1), Some(32_000), Some(usize::MAX)] {
                for count_above in [20, 40] {
                    for history_chars in [0, 1, 15_999, 16_000, 16_001, 19_200, 19_201, usize::MAX]
                    {
                        for count in [0, count_above, count_above + 1] {
                            let old_token = ratio > 0.0
                                && budget_chars.is_some_and(|budget| match comparison {
                                    LegacyComparison::Rolling => {
                                        history_chars > (budget as f32 * ratio) as usize
                                    }
                                    LegacyComparison::Projection => {
                                        history_chars as f64 >= budget as f64 * f64::from(ratio)
                                    }
                                });
                            let expected = if old_token {
                                Some(RoutineReason::TokenRatio)
                            } else if count > count_above {
                                Some(RoutineReason::CountFallback)
                            } else {
                                None
                            };
                            let old = LegacyCondition {
                                ratio,
                                budget_chars,
                                count_above,
                                comparison,
                            };
                            assert_eq!(inherited(history_chars, count, old), expected);
                            let input = RoutineInput {
                                history_chars,
                                message_count: count,
                                ..input()
                            };
                            assert_eq!(decide(None, input, old).unwrap().reason, expected);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn rolling_entry_and_summary_preview_use_the_shared_inherited_decision() {
    use crate::compaction::{compact_trigger, compaction_needed, CompactParams};
    use crate::types::{ChatMessage, MessageRole, SpeechTag, Statement};
    let group = CompactParams::default();
    let direct = CompactParams::direct();
    assert_eq!((group.trigger, group.keep), (20, 12));
    assert_eq!((direct.trigger, direct.keep), (40, 20));
    let ratio = crate::config::CompactionConfig::default().trigger_ratio;
    assert_eq!(ratio, 0.6);
    for base in [group, direct] {
        let params = CompactParams {
            trigger_ratio: ratio,
            budget_chars: Some(32_000),
            ..base
        };
        let mut messages: Vec<ChatMessage> = (0..=params.trigger)
            .map(|index| ChatMessage {
                id: format!("message-{index}"),
                session_id: "trigger-fixture".into(),
                role: MessageRole::User,
                agent_id: None,
                statements: vec![Statement::new(SpeechTag::要求, "文")],
                created_at: String::new(),
                turn: None,
                token_usage: None,
                thinking: None,
                last_message_preview: None,
                last_active_at: None,
                tool_calls: Vec::new(),
                steps: Vec::new(),
                attachments: Vec::new(),
            })
            .collect();
        let boundary = &messages[..params.trigger];
        assert_eq!(compact_trigger(boundary, &params), (false, ""));
        assert!(!compaction_needed(boundary, None, &params));
        assert_eq!(
            compact_trigger(&messages, &params),
            (true, "count-fallback")
        );
        // 到期不等于已有能安全压缩的旧段。合并出队的未答输入不能被切开。
        assert!(!compaction_needed(&messages, None, &params));
        for reply in messages.iter_mut().skip(1).step_by(2) {
            reply.role = MessageRole::Orchestrator;
        }
        assert!(compaction_needed(&messages, None, &params));
        assert!(!compaction_needed(
            &messages,
            None,
            &CompactParams {
                sliding: true,
                ..params
            }
        ));

        // 只留一组可压问答。中文按字符估算，严格超过 19200 字符才触发。
        messages.truncate(params.keep + 2);
        messages[0].statements[0].text = "文".repeat(19_200 - params.keep - 1);
        assert_eq!(compact_trigger(&messages, &params), (false, ""));
        assert!(!compaction_needed(&messages, None, &params));
        messages[0].statements[0].text.push('文');
        assert_eq!(compact_trigger(&messages, &params), (true, "token-ratio"));
        assert!(compaction_needed(&messages, None, &params));
        for disabled in [
            CompactParams {
                trigger_ratio: 0.0,
                ..params
            },
            CompactParams {
                budget_chars: None,
                ..params
            },
        ] {
            assert_eq!(compact_trigger(&messages, &disabled), (false, ""));
            assert!(!compaction_needed(&messages, None, &disabled));
        }
        let no_old_segment = CompactParams {
            keep: messages.len(),
            ..params
        };
        assert_eq!(
            compact_trigger(&messages, &no_old_segment),
            (true, "token-ratio")
        );
        assert!(!compaction_needed(&messages, None, &no_old_segment));
    }
}

#[test]
fn explicit_modes_reject_invalid_values_instead_of_using_legacy_count() {
    let input = RoutineInput {
        message_count: 10_000,
        ..input()
    };
    for strategy in [
        CompactionTrigger::Invalid,
        CompactionTrigger::Context { ratio: f64::NAN },
        CompactionTrigger::Context { ratio: 0.099 },
        CompactionTrigger::Context { ratio: 0.951 },
        CompactionTrigger::Turns { every: 0 },
        CompactionTrigger::Turns {
            every: crate::config::MAX_COMPACTION_TURNS + 1,
        },
    ] {
        assert_eq!(
            decide(Some(strategy), input, legacy()),
            Err(TriggerError::InvalidStrategy)
        );
    }
    assert_eq!(RoutineReason::TokenRatio.key(), "token-ratio");
    assert_eq!(RoutineReason::CountFallback.key(), "count-fallback");
    assert_eq!(RoutineReason::TurnCount.key(), "turn-count");
}
