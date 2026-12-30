use super::*;
use crate::config::CompactionTrigger::{self, Context, Inherit, Turns};
use crate::provider::CompactionCandidate;

fn entry(name: &str, window: u64, trigger: CompactionTrigger) -> ModelEntry {
    ModelEntry {
        model: name.into(),
        context_window: window,
        compaction_trigger: Some(trigger),
        ..Default::default()
    }
}

// 只在测试运行池装载显式策略，配置和网关仍严格拒绝启用。目录快照中的
// p/small 没有窗口或策略，可据此识别误读预览、全局配置或选型器的情况。
fn fixture() -> Fixture {
    Fixture::with_pool(|pool| {
        pool.set_models(
            "p",
            vec![
                entry("commander", 8192, Inherit),
                entry("small", 4096, Turns { every: 3 }),
                entry("team/chat", 32768, Turns { every: 8 }),
            ],
        );
        pool.insert("expensive", Arc::new(MockLlmProvider), "team/chat");
        pool.set_models(
            "expensive",
            vec![entry("team/chat", 65536, Context { ratio: 0.7 })],
        );
    })
}

async fn select(f: &Fixture, def: &AgentDefinition, purpose: ModelPurpose) -> CompactionCandidate {
    let (chain, target) = f
        .router
        .resolve_business_chain(def, purpose, "routine", "", None)
        .await
        .unwrap();
    let (profile, _, model) = &chain.candidates[0];
    assert_eq!((&target.profile, &target.model), (profile, model));
    target
}

#[tokio::test]
async fn default_and_unlisted_targets_never_borrow_summary_or_profile_settings() {
    let f = fixture();
    let mut routing = ModelRouting::default();
    routing
        .purposes
        .insert(ModelPurpose::Summary, fixed("p/small"));
    let def = f.agent(Some(routing.clone()));
    let target = select(&f, &def, ModelPurpose::Chat).await;
    assert_eq!(target.profile, "p");
    assert_eq!(target.model, "commander");
    assert_eq!(target.context_window, Some(8192));
    assert_eq!(target.compaction_trigger, Some(Inherit));
    routing.default = fixed("p/chat");
    let missing = select(&f, &f.agent(Some(routing)), ModelPurpose::Chat).await;
    assert_eq!(missing.model, "chat");
    assert_eq!(missing.context_window, None);
    assert_eq!(missing.compaction_trigger, None);
    assert_eq!(f.selector.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fixed_and_fallback_targets_keep_full_names_and_separate_profile_settings() {
    let f = fixture();
    let def = f.agent(Some(ModelRouting {
        default: fixed("p/team/chat"),
        ..Default::default()
    }));
    let (chain, target) = f
        .router
        .resolve_business_chain(&def, ModelPurpose::Chat, "", "", None)
        .await
        .unwrap();
    assert_eq!(target.profile, "p");
    assert_eq!(target.model, "team/chat");
    assert_eq!(target.context_window, Some(32768));
    assert_eq!(target.compaction_trigger, Some(Turns { every: 8 }));
    let fallback = f
        .router
        .model_pool
        .compaction_candidate(&chain.candidates[1])
        .unwrap();
    assert_eq!(fallback.profile, "expensive");
    assert_eq!(fallback.model, target.model);
    assert_eq!(fallback.context_window, Some(65536));
    assert_eq!(fallback.compaction_trigger, Some(Context { ratio: 0.7 }));
    assert_eq!(f.selector.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn automatic_planning_uses_selected_entry_once_and_rejects_summary_selection() {
    let f = fixture();
    let def = f.agent(Some(ModelRouting {
        default: auto(),
        instructions: "routine".into(),
        ..Default::default()
    }));
    let target = select(&f, &def, ModelPurpose::Planning).await;
    assert_eq!(target.model, "small");
    assert_eq!(target.context_window, Some(4096));
    assert_eq!(target.compaction_trigger, Some(Turns { every: 3 }));
    let summary = ModelSelection {
        model: "p/small".into(),
        reason: "summary".into(),
        purpose: ModelPurpose::Summary,
    };
    assert!(f
        .router
        .resolve_business_chain(&def, ModelPurpose::Planning, "", "", Some(&summary))
        .await
        .is_err());
    assert!(f
        .router
        .resolve_business_chain(&def, ModelPurpose::Summary, "", "", None)
        .await
        .is_err());
    assert_eq!(f.selector.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn member_override_replaces_group_target_and_ignores_separate_summary_route() {
    let f = fixture();
    let mut group = ModelRouting {
        default: fixed("p/team/chat"),
        ..Default::default()
    };
    group
        .purposes
        .insert(ModelPurpose::Summary, fixed("p/small"));
    f.core
        .registry
        .set_group_model_routing(&f.core.registry.active_group(), group)
        .unwrap();
    let mut member = f.agent(None);
    let inherited = select(&f, &member, ModelPurpose::Planning).await;
    assert_eq!(inherited.compaction_trigger, Some(Turns { every: 8 }));
    let mut own = ModelRouting::default();
    own.purposes
        .insert(ModelPurpose::Planning, fixed("expensive/team/chat"));
    member.model_routing = Some(own);
    let target = select(&f, &member, ModelPurpose::Planning).await;
    assert_eq!(target.profile, "expensive");
    assert_eq!(target.context_window, Some(65536));
    assert_eq!(target.compaction_trigger, Some(Context { ratio: 0.7 }));
    assert_eq!(
        f.router
            .routing_preview(&member, ModelPurpose::Summary)
            .assignment
            .model,
        "p/small"
    );
    assert_eq!(f.selector.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn reject_foreign_provider_and_invalid_window_without_inheriting_defaults() {
    let mut first = ModelPool::new();
    first.insert("p", Arc::new(MockLlmProvider), "team/chat");
    first.set_models("p", vec![entry("team/chat", 0, Turns { every: 8 })]);
    let old = first.resolve_full("p").unwrap();
    let target = first.compaction_candidate(&old).unwrap();
    assert_eq!(target.context_window, None);
    assert_eq!(target.compaction_trigger, Some(Turns { every: 8 }));
    let mut next = ModelPool::new();
    next.insert("p", Arc::new(MockLlmProvider), "team/chat");
    next.set_models("p", vec![entry("team/chat", 65536, Context { ratio: 0.7 })]);
    assert!(next.compaction_candidate(&old).is_err());
    let current = next.resolve_full("p").unwrap();
    assert_eq!(
        next.compaction_candidate(&current).unwrap().context_window,
        Some(65536)
    );
    next.set_models("p", vec![entry("team/chat", 0, Context { ratio: 0.7 })]);
    assert!(next.compaction_candidate(&current).is_err());
}

#[test]
fn runtime_catalog_rejects_ambiguous_model_identity_before_using_either_policy() {
    let mut pool = ModelPool::new();
    pool.insert("p", Arc::new(MockLlmProvider), "team/chat");
    let selected = pool.resolve_full("p/team/chat").unwrap();
    let first = entry("team/chat", 4096, Turns { every: 3 });
    let second = entry("team/chat", 65536, Context { ratio: 0.7 });
    let padded = ModelEntry {
        model: " team/chat ".into(),
        compaction_trigger: None,
        ..first.clone()
    };
    for models in [
        vec![first.clone(), second.clone()],
        vec![second, first.clone()],
        vec![first.clone(), first.clone()],
        vec![first.clone(), padded.clone()],
        vec![padded, first.clone()],
    ] {
        pool.set_models("p", models);
        let error = pool.compaction_candidate(&selected).unwrap_err();
        assert!(error.to_string().contains("重复模型身份"), "{error:#}");
    }

    pool.set_models("p", vec![first]);
    let target = pool.compaction_candidate(&selected).unwrap();
    assert_eq!(target.context_window, Some(4096));
    assert_eq!(target.compaction_trigger, Some(Turns { every: 3 }));
}

#[test]
fn runtime_catalog_validation_stays_with_the_selected_profile() {
    let mut pool = ModelPool::new();
    pool.insert("p", Arc::new(MockLlmProvider), "team/chat");
    pool.insert("other", Arc::new(MockLlmProvider), "team/chat");
    let selected = pool.resolve_full("p/team/chat").unwrap();
    let valid = entry("team/chat", 4096, Turns { every: 3 });
    let invalid = entry("team/invalid", 0, Context { ratio: 0.7 });
    pool.set_models("p", vec![valid.clone()]);
    pool.set_models("other", vec![invalid.clone()]);
    assert!(pool.compaction_candidate(&selected).is_ok());

    pool.set_models("p", vec![valid.clone(), invalid]);
    assert!(pool.compaction_candidate(&selected).is_err());
    pool.set_models("p", vec![valid]);
    assert_eq!(
        pool.compaction_candidate(&selected)
            .unwrap()
            .compaction_trigger,
        Some(Turns { every: 3 })
    );
}
