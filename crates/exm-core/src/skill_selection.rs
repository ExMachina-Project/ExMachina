//! Intent-aware skill matching and bounded prompt rendering.

use crate::types::SkillDef;

/// Shared task-intent skill discovery for direct chat, spawn, and DAG execution.
/// The registry loader is read-only; matching and prompt budgets are centralized
/// in this module so all execution surfaces make the same selection.
pub(crate) fn discover_for_task(
    registry: &crate::registry::LocalRegistry,
    agent_id: &str,
    intent: &str,
) -> Vec<SkillInjection> {
    injections(
        registry.load_skills_readonly().unwrap_or_default(),
        agent_id,
        intent,
    )
}

pub(crate) const MAX_SKILL_CANDIDATES: usize = 8;
pub(crate) const MAX_SKILL_CANDIDATE_CHARS: usize = 4_096;
pub(crate) const MAX_SKILL_INJECTIONS: usize = 4;
pub(crate) const MAX_SKILL_INJECTION_CHARS: usize = 16_384;
pub(crate) const MAX_SINGLE_SKILL_CHARS: usize = 8_192;

const MAX_CANDIDATE_LINE_CHARS: usize = 512;
const TRUNCATION_NOTE: &str =
    "\n[技能正文已按注入预算截断；可通过 skill_read 按稳定 id 读取完整正文。]";

#[derive(Debug, Clone)]
pub(crate) struct SkillInjection {
    pub skill: SkillDef,
    pub summary: String,
}

/// Rank skills by explicit trigger/tag matches in task intent.
/// ASCII triggers are case-insensitive whole words; CJK phrases match as phrases.
pub(crate) fn rank_skills(
    skills: impl IntoIterator<Item = SkillDef>,
    agent_id: Option<&str>,
    intent: &str,
) -> Vec<SkillDef> {
    let mut ranked = skills
        .into_iter()
        .filter(|skill| agent_id.is_none_or(|agent| skill.applies_to(agent)))
        .filter_map(|skill| {
            let score = skill_match_score(&skill, intent);
            (score > 0).then_some((score, skill))
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|(score_a, skill_a), (score_b, skill_b)| {
        score_b
            .cmp(score_a)
            .then_with(|| skill_a.id.cmp(&skill_b.id))
    });
    ranked.into_iter().map(|(_, skill)| skill).collect()
}

pub(crate) fn candidate_brief(skills: &[SkillDef], intent: &str) -> String {
    let mut result = String::new();
    for skill in rank_skills(skills.iter().cloned(), None, intent)
        .into_iter()
        .take(MAX_SKILL_CANDIDATES)
    {
        let agents = if skill.agents.is_empty() {
            "全体".to_string()
        } else {
            compact(&skill.agents.join("、"), 80)
        };
        let line = compact(
            &format!(
                "- {}（{}）：{}；标签 [{}]；适用 {}",
                compact(&skill.id, 64),
                compact(&skill.name, 96),
                compact(&skill.description, 160),
                compact(&skill.triggers.join("、"), 160),
                agents
            ),
            MAX_CANDIDATE_LINE_CHARS,
        );
        let extra = line.chars().count() + usize::from(!result.is_empty());
        if result.chars().count() + extra > MAX_SKILL_CANDIDATE_CHARS {
            break;
        }
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str(&line);
    }
    result
}

pub(crate) fn injections(
    skills: impl IntoIterator<Item = SkillDef>,
    agent_id: &str,
    intent: &str,
) -> Vec<SkillInjection> {
    let mut remaining = MAX_SKILL_INJECTION_CHARS;
    let mut result = Vec::new();
    for skill in rank_skills(skills, Some(agent_id), intent)
        .into_iter()
        .take(MAX_SKILL_INJECTIONS)
    {
        let header = format!("[来源：技能 {} v{}]\n", skill.id, skill.version.max(1));
        let header_chars = header.chars().count();
        if remaining <= header_chars {
            break;
        }
        let body_budget =
            (remaining - header_chars).min(MAX_SINGLE_SKILL_CHARS.saturating_sub(header_chars));
        let body_chars = skill.instructions.chars().count();
        let (body, truncated) = if body_chars <= body_budget {
            (skill.instructions.clone(), false)
        } else {
            if body_budget <= TRUNCATION_NOTE.chars().count() {
                break;
            }
            let content_budget = body_budget - TRUNCATION_NOTE.chars().count();
            let mut body = skill
                .instructions
                .chars()
                .take(content_budget)
                .collect::<String>();
            body.push_str(TRUNCATION_NOTE);
            (body, true)
        };
        let summary = format!("{header}{body}");
        remaining = remaining.saturating_sub(summary.chars().count());
        result.push(SkillInjection { skill, summary });
        if truncated || remaining == 0 {
            break;
        }
    }
    result
}

pub(crate) fn skill_match_score(skill: &SkillDef, intent: &str) -> u32 {
    let mut seen = std::collections::HashSet::new();
    skill
        .triggers
        .iter()
        .filter_map(|trigger| {
            let trigger = trigger.trim();
            if trigger.is_empty() {
                return None;
            }
            let normalized = trigger.to_lowercase();
            if !seen.insert(normalized) || suppress_version_question(trigger, intent) {
                return None;
            }
            term_matches(intent, trigger).then_some(1)
        })
        .sum()
}

fn suppress_version_question(trigger: &str, intent: &str) -> bool {
    let trigger = trigger.trim().to_lowercase();
    if !matches!(
        trigger.as_str(),
        "版本" | "版本号" | "version" | "version number"
    ) {
        return false;
    }
    let lower = intent.to_lowercase();
    let asks_version = [
        "询问",
        "问一下",
        "问问",
        "查询",
        "查看",
        "当前",
        "最新",
        "多少",
        "是什么",
        "哪一",
        "哪个",
        "what",
        "which",
        "current",
        "latest",
        "how many",
        "version?",
    ]
    .iter()
    .any(|cue| lower.contains(cue));
    let release_intent = [
        "发布", "发版", "上线", "release", "deploy", "rollout", "shipping",
    ]
    .iter()
    .any(|cue| lower.contains(cue));
    asks_version && !release_intent
}

fn term_matches(text: &str, term: &str) -> bool {
    let lower_text = text.to_lowercase();
    let lower_term = term.to_lowercase();
    if lower_term.is_empty() {
        return false;
    }
    let ascii_word_start = lower_term.chars().next().is_some_and(is_ascii_word);
    let ascii_word_end = lower_term.chars().last().is_some_and(is_ascii_word);
    lower_text.match_indices(&lower_term).any(|(start, _)| {
        let end = start + lower_term.len();
        let before_ok = !ascii_word_start
            || lower_text[..start]
                .chars()
                .next_back()
                .is_none_or(|ch| !is_ascii_word(ch));
        let after_ok = !ascii_word_end
            || lower_text[end..]
                .chars()
                .next()
                .is_none_or(|ch| !is_ascii_word(ch));
        before_ok && after_ok
    })
}

fn is_ascii_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn compact(text: &str, max_chars: usize) -> String {
    let flattened = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flattened.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(id: &str, triggers: &[&str], body: &str) -> SkillDef {
        SkillDef {
            id: id.into(),
            name: id.into(),
            triggers: triggers.iter().map(|value| (*value).into()).collect(),
            instructions: body.into(),
            ..Default::default()
        }
    }

    #[test]
    fn ascii_trigger_uses_case_insensitive_word_boundaries() {
        let test = skill("test", &["test"], "test body");
        let review = skill("review", &["review"], "review body");
        assert!(!test.matches("show the latest release"));
        assert!(!review.matches("show a preview first"));
        assert!(test.matches("Run TEST now"));
        assert!(review.matches("Please review this"));
    }

    #[test]
    fn version_question_does_not_match_release_but_release_intent_does() {
        let release = skill(
            "release-check",
            &["发布", "release", "版本"],
            "release body",
        );
        for question in ["询问版本", "查询当前版本", "What's the latest version?"] {
            assert!(!release.matches(question), "unexpected match: {question}");
        }
        assert!(release.matches("发布前检查版本"));
        assert!(release.matches("release readiness review"));
    }

    #[test]
    fn negative_intents_do_not_inject_test_or_release_bodies() {
        let skills = vec![
            skill("test-gen", &["test", "测试"], "TEST SKILL BODY"),
            skill("code-review", &["review", "审查"], "REVIEW SKILL BODY"),
            skill(
                "release-check",
                &["release", "发布", "版本"],
                "RELEASE SKILL BODY",
            ),
        ];
        for intent in [
            "show the latest version",
            "open a preview",
            "询问当前版本号",
        ] {
            assert!(candidate_brief(&skills, intent).is_empty(), "{intent}");
            assert!(
                injections(skills.clone(), "worker", intent).is_empty(),
                "{intent}"
            );
        }
    }

    #[test]
    fn candidate_brief_and_full_injection_obey_character_budgets() {
        let skills = (0..20)
            .map(|index| {
                skill(
                    &format!("skill-{index:02}"),
                    &["build"],
                    &"long body ".repeat(1_500),
                )
            })
            .collect::<Vec<_>>();
        let brief = candidate_brief(&skills, "build this feature");
        assert!(brief.chars().count() <= MAX_SKILL_CANDIDATE_CHARS);
        assert!(brief.lines().count() <= MAX_SKILL_CANDIDATES);

        let selected = injections(skills, "worker", "build this feature");
        assert!(selected.len() <= MAX_SKILL_INJECTIONS);
        assert!(selected.iter().all(|item| {
            item.summary.chars().count() <= MAX_SINGLE_SKILL_CHARS
                && item.summary.contains("按注入预算截断")
        }));
        let total = selected
            .iter()
            .map(|item| item.summary.chars().count())
            .sum::<usize>();
        assert!(total <= MAX_SKILL_INJECTION_CHARS);

        let medium_skills = (0..8)
            .map(|index| {
                skill(
                    &format!("medium-{index:02}"),
                    &["build"],
                    &"medium body ".repeat(400),
                )
            })
            .collect::<Vec<_>>();
        let selected = injections(medium_skills, "worker", "build this feature");
        let total = selected
            .iter()
            .map(|item| item.summary.chars().count())
            .sum::<usize>();
        assert!(total > MAX_SINGLE_SKILL_CHARS);
        assert!(total <= MAX_SKILL_INJECTION_CHARS);
        assert!(selected.len() <= MAX_SKILL_INJECTIONS);
    }

    #[test]
    fn skill_candidates_are_selected_by_node_intent_and_stable_rank() {
        let skills = vec![
            skill("release", &["release"], "release body"),
            skill("test-b", &["test"], "test body"),
            skill("test-a", &["TEST"], "test body"),
        ];
        let selected = rank_skills(skills, None, "Run a TEST suite");
        assert_eq!(
            selected
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["test-a", "test-b"]
        );
    }
}
