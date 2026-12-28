//! Intent-aware skill matching and bounded prompt rendering.

use crate::types::{LearningSourceScope, Session, SkillDef, SkillVisibility};

/// 原会话对象、冻结项目、组快照、分区和派生/协作域各轴的交集，不读侧栏默认。
pub(crate) fn freeze_source(
    store: &crate::store::Store,
    session: &Session,
) -> anyhow::Result<LearningSourceScope> {
    store.check_learning_session(session)?;
    let generation = store.session_source_generation(session)?;
    let workspace = session
        .workspace
        .as_deref()
        .map(crate::workspace::pinned)
        .transpose()?;
    let domain = crate::context_pruning::digest(&serde_json::json!([
        session.group_id,
        session.group_type,
        session.group_snapshot,
        workspace,
        session.memory_partition,
        session.parent_session,
        session.parent_upto,
        session.collaboration_id
    ]))?;
    anyhow::ensure!(
        store.session_source_generation(session)? == generation,
        "冻结期间来源代际变化；不借当前字段续签"
    );
    Ok(LearningSourceScope {
        version: 1,
        source_session: session.id.clone(),
        source_created_at: session.created_at.clone(),
        source_generation: Some(generation),
        domain,
        session_only: session.workspace.is_none()
            || session.parent_session.is_some()
            || session.collaboration_id.is_some(),
        agent: None,
    })
}

pub(crate) fn check_source(
    store: &crate::store::Store,
    binding: &LearningSourceScope,
) -> anyhow::Result<Session> {
    anyhow::ensure!(binding.version == 1, "学习来源范围版本不可用");
    anyhow::ensure!(
        binding
            .source_generation
            .as_ref()
            .is_some_and(|generation| generation.len() == 64
                && generation
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))),
        "旧学习来源缺耐久宿主代际，保留治理历史，不按当前会话补签或注入"
    );
    let source = store
        .get_session(&binding.source_session)?
        .ok_or_else(|| anyhow::anyhow!("学习原来源不存在"))?;
    let mut session_binding = binding.clone();
    session_binding.agent = None;
    anyhow::ensure!(
        freeze_source(store, &source)? == session_binding,
        "学习原来源私域已变化；不转移到新范围"
    );
    Ok(source)
}

pub(crate) fn freeze_agent(
    registry: &crate::registry::LocalRegistry,
    source: &Session,
    id: &str,
) -> anyhow::Result<crate::types::LearningAgentScope> {
    agent_scope(registry, source, id, true)
}

fn agent_scope(
    registry: &crate::registry::LocalRegistry,
    source: &Session,
    id: &str,
    admit: bool,
) -> anyhow::Result<crate::types::LearningAgentScope> {
    anyhow::ensure!(!id.trim().is_empty() && id == id.trim(), "学习个体身份无效");
    let (definition, group, registration) = registry.learning_agent_snapshot(source, id, admit)?;
    Ok(crate::types::LearningAgentScope {
        version: 1,
        identifier: id.into(),
        definition: crate::context_pruning::digest(&definition)?,
        registration,
        group_created_at: group.map(|meta| meta.created_at),
    })
}

pub(crate) fn check_source_in_registry(
    store: &crate::store::Store,
    registry: &crate::registry::LocalRegistry,
    binding: &LearningSourceScope,
) -> anyhow::Result<Session> {
    let source = check_source(store, binding)?;
    registry.check_learning_source_group(&source)?;
    if let Some(agent) = &binding.agent {
        anyhow::ensure!(
            !agent.registration.is_empty()
                && &agent_scope(registry, &source, &agent.identifier, false)? == agent,
            "学习原个体登记已撤下或改变；不接管旧候选或私域技能"
        );
    }
    Ok(source)
}

/// 先核作用域再排名/计数/渲染；未知会话只可看到非私域技能，不能探测私域标题/id。
pub(crate) fn visible_in_session(
    store: &crate::store::Store,
    skill: &SkillDef,
    session: Option<&str>,
    registry: Option<&crate::registry::LocalRegistry>,
) -> bool {
    match &skill.visibility {
        None => !skill.source.trim().eq_ignore_ascii_case("learning"),
        Some(SkillVisibility::Global) => true,
        Some(SkillVisibility::Scoped(binding)) => (|| -> anyhow::Result<bool> {
            if binding.agent.is_some() {
                let registry =
                    registry.ok_or_else(|| anyhow::anyhow!("学习个体范围缺少当前登记证明"))?;
                check_source_in_registry(store, registry, binding)?;
                anyhow::ensure!(
                    skill.agents.len() == 1
                        && binding
                            .agent
                            .as_ref()
                            .is_some_and(|agent| skill.agents[0] == agent.identifier),
                    "技能适用个体与冻结登记不符"
                );
            } else {
                anyhow::ensure!(skill.agents.is_empty(), "个体技能缺少冻结登记证明");
                let source = check_source(store, binding)?;
                if let Some(registry) = registry {
                    registry.check_learning_source_group(&source)?;
                } else {
                    anyhow::ensure!(
                        source.group_snapshot.is_none(),
                        "学习组范围缺少当前登记证明"
                    );
                }
            }
            let Some(id) = session else {
                return Ok(false);
            };
            let Some(target) = store.get_session(id)? else {
                return Ok(false);
            };
            let target = freeze_source(store, &target)?;
            Ok(target.domain == binding.domain
                && (!binding.session_only
                    || (target.source_session == binding.source_session
                        && target.source_created_at == binding.source_created_at)))
        })()
        .unwrap_or(false),
    }
}

/// 学习记忆进入执行上下文前核对耐久来源、原范围及当前登记；管理读取不等于执行授权。
pub(crate) fn visible_memory_in_session(
    store: &crate::store::Store,
    registry: &crate::registry::LocalRegistry,
    entry: &crate::memory::MemoryEntry,
    session_id: &str,
    agent_id: &str,
) -> anyhow::Result<bool> {
    let Some(binding) = &entry.learning_source_scope else {
        return Ok(!entry.is_learning());
    };
    let Ok(source) = check_source_in_registry(store, registry, binding) else {
        return Ok(false);
    };
    let Ok(Some(target)) = store.get_session(session_id) else {
        return Ok(false);
    };
    if store.check_learning_session(&target).is_err() {
        return Ok(false);
    }
    let expected_group = source
        .memory_partition
        .clone()
        .unwrap_or_else(|| source.group_id.clone());
    if entry.session_id.as_deref() != Some(source.id.as_str()) {
        return Ok(false);
    }
    if entry.scope == "global" {
        // 全局是显式治理范围，原来源仍须可核验，不由缺项目或空个体列表推断。
        if entry.group_id.is_some() || entry.agent_id.is_some() || entry.project_id.is_some() {
            return Ok(false);
        }
    } else {
        if entry.group_id.as_deref() != Some(expected_group.as_str()) {
            return Ok(false);
        }
        let expected_project = source
            .workspace
            .as_deref()
            .map(crate::memory::graph::project_key)
            .transpose()?;
        if entry.project_id != expected_project {
            return Ok(false);
        }
        let expected_scope = if expected_project.is_some() && !binding.session_only {
            "project"
        } else {
            "session"
        };
        if entry.scope != expected_scope {
            return Ok(false);
        }
        let Ok(target_binding) = freeze_source(store, &target) else {
            return Ok(false);
        };
        if target_binding.domain != binding.domain
            || (binding.session_only
                && (target_binding.source_session != binding.source_session
                    || target_binding.source_created_at != binding.source_created_at))
        {
            return Ok(false);
        }
    }
    match &binding.agent {
        Some(agent)
            if agent.identifier == agent_id
                && entry.agent_id.as_deref() == Some(agent.identifier.as_str()) =>
        {
            ()
        }
        Some(_) => return Ok(false),
        None if entry.agent_id.is_none() => (),
        None => return Ok(false),
    }
    Ok(true)
}

pub(crate) fn skills_for_session(
    registry: &crate::registry::LocalRegistry,
    store: &crate::store::Store,
    session: Option<&str>,
) -> anyhow::Result<Vec<SkillDef>> {
    Ok(registry
        .load_skills_readonly()?
        .into_iter()
        .filter(|skill| visible_in_session(store, skill, session, Some(registry)))
        .collect())
}

/// Shared task-intent skill discovery for direct chat, spawn, and DAG execution.
/// The registry loader is read-only; matching and prompt budgets are centralized
/// in this module so all execution surfaces make the same selection.
pub(crate) fn discover_for_task(
    registry: &crate::registry::LocalRegistry,
    store: &crate::store::Store,
    session: &str,
    agent_id: &str,
    intent: &str,
) -> Vec<SkillInjection> {
    injections(
        skills_for_session(registry, store, Some(session)).unwrap_or_default(),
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
    fn 缺项目的学习技能只限原会话_旧学习技能无范围不猜测为全局() {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("learning-scope-{}", crate::types::new_id()));
        let store = crate::store::Store::open(&root).unwrap();
        let original = store.create_session("legacy source", "same-group").unwrap();
        let other = store.create_session("other legacy", "same-group").unwrap();
        let mut learned = skill("legacy-learning", &["核验"], "原会话经验。");
        learned.source = "learning".into();
        assert!(!visible_in_session(
            &store,
            &learned,
            Some(&original.id),
            None
        ));
        learned.visibility = Some(SkillVisibility::Scoped(
            freeze_source(&store, &original).unwrap(),
        ));
        assert!(visible_in_session(
            &store,
            &learned,
            Some(&original.id),
            None
        ));
        assert!(!visible_in_session(&store, &learned, Some(&other.id), None));
        assert!(!visible_in_session(&store, &learned, Some("missing"), None));
        store.set_session_archived(&original.id, true).unwrap();
        assert!(!visible_in_session(
            &store,
            &learned,
            Some(&original.id),
            None
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 派发和协作学习保留来源能力_只能在原会话读取_不放宽通道目的地检查() {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("learning-derived-{}", crate::types::new_id()));
        let store = crate::store::Store::open(&root).unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let parent = store
            .create_session_in("parent", "same-group", Some(project.display().to_string()))
            .unwrap();
        let child = store.create_child_session(&parent.id, "child").unwrap();
        let sibling = store.create_child_session(&parent.id, "sibling").unwrap();
        let room = store
            .create_bound_session(
                "room",
                "same-group",
                parent.workspace.clone(),
                Some("room-one".into()),
            )
            .unwrap();
        let other_room = store
            .create_bound_session(
                "other room",
                "same-group",
                parent.workspace.clone(),
                Some("room-one".into()),
            )
            .unwrap();
        for (source, excluded) in [(&child, &sibling), (&room, &other_room)] {
            let binding = freeze_source(&store, source).unwrap();
            assert!(binding.session_only);
            assert!(
                store.check_channel_session(source).is_err(),
                "学习准入不应顺带授予通道执行权"
            );
            let mut learned = skill("derived-learning", &["核验"], "不扩散到父域或兄弟会话。");
            learned.source = "learning".into();
            learned.visibility = Some(SkillVisibility::Scoped(binding));
            assert!(visible_in_session(&store, &learned, Some(&source.id), None));
            assert!(!visible_in_session(
                &store,
                &learned,
                Some(&excluded.id),
                None
            ));
            assert!(!visible_in_session(
                &store,
                &learned,
                Some(&parent.id),
                None
            ));
            store.set_session_archived(&source.id, true).unwrap();
            assert!(!visible_in_session(
                &store,
                &learned,
                Some(&source.id),
                None
            ));
            store.set_session_archived(&source.id, false).unwrap();
            assert!(
                !visible_in_session(&store, &learned, Some(&source.id), None),
                "恢复会话不续签归档前的学习准入"
            );
            let renewed = freeze_source(&store, source).unwrap();
            learned.visibility = Some(SkillVisibility::Scoped(renewed));
            assert!(
                visible_in_session(&store, &learned, Some(&source.id), None),
                "恢复后仅新签发的原域来源可用"
            );
            assert!(!visible_in_session(
                &store,
                &learned,
                Some(&excluded.id),
                None
            ));
            store.delete_session(&source.id).unwrap();
            assert!(freeze_source(&store, source).is_err());
            assert!(!visible_in_session(
                &store,
                &learned,
                Some(&source.id),
                None
            ));
        }
        std::fs::remove_dir_all(root).unwrap();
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
