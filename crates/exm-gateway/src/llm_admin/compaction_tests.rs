use super::*;

fn old(id: &str, trigger: CompactionTrigger) -> LlmProfile {
    LlmProfile {
        id: id.into(),
        model: "team/chat".into(),
        models: vec![ModelEntry {
            model: "team/chat".into(),
            context_window: 10_000,
            compaction_trigger: Some(trigger),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn compaction_trigger_omission_preserves_full_identity_within_each_profile() {
    for (id, trigger) in [
        ("one", CompactionTrigger::Turns { every: 8 }),
        ("two", CompactionTrigger::Context { ratio: 0.65 }),
    ] {
        let existing = old(id, trigger);
        let input = serde_json::from_value(json!({
            "id":id,"models":[{"model":"team/chat","vision":true}]
        }))
        .unwrap();
        let resolved = resolve_profile_input(Some(&existing), &input);
        assert_eq!(resolved.id, id);
        assert_eq!(resolved.models[0].model, "team/chat");
        assert_eq!(resolved.models[0].compaction_trigger, Some(trigger));
        assert_eq!(resolved.models[0].context_window, 10_000);
    }
}

#[test]
fn compaction_trigger_inherit_clears_only_the_explicitly_named_model() {
    let mut existing = old("one", CompactionTrigger::Turns { every: 8 });
    existing.models[0].vision = true;
    existing.models[0].audio = true;
    existing.models.push(ModelEntry {
        model: "other/chat".into(),
        context_window: 20_000,
        compaction_trigger: Some(CompactionTrigger::Context { ratio: 0.65 }),
        ..Default::default()
    });
    let input = serde_json::from_value(json!({"id":"one","models":[
        {"model":"other/chat"},
        {"model":"team/chat","compactionTrigger":{"mode":"inherit"}}
    ]}))
    .unwrap();
    let resolved = resolve_profile_input(Some(&existing), &input);
    assert_eq!(resolved.models[0].model, "other/chat");
    assert_eq!(
        resolved.models[0].compaction_trigger,
        Some(CompactionTrigger::Context { ratio: 0.65 })
    );
    assert_eq!(resolved.models[1].model, "team/chat");
    assert_eq!(resolved.models[1].compaction_trigger, None);
    assert!(resolved.models[1].vision);
    assert!(resolved.models[1].audio);
}

#[test]
fn compaction_trigger_new_model_and_inserted_default_do_not_borrow_another_policy() {
    for trigger in [
        CompactionTrigger::Turns { every: 8 },
        CompactionTrigger::Context { ratio: 0.65 },
    ] {
        let existing = old("one", trigger);
        let input =
            serde_json::from_value(json!({"id":"one","models":[{"model":"other/chat"}]})).unwrap();
        let resolved = resolve_profile_input(Some(&existing), &input);
        assert_eq!(resolved.models.len(), 2);
        assert_eq!(resolved.models[0].model, "team/chat");
        // 自动补项仍由该完整身份的原条目继承，不能丢失原策略或转借给新模型。
        assert_eq!(resolved.models[0].compaction_trigger, Some(trigger));
        assert_eq!(resolved.models[0].context_window, 10_000);
        assert_eq!(resolved.models[1].model, "other/chat");
        assert_eq!(resolved.models[1].compaction_trigger, None);
        assert!(exm_core::config::validate_compaction_models(&resolved.models).is_ok());
    }
}

#[test]
fn compaction_trigger_http_input_is_strict_even_though_file_loading_keeps_rejection_markers() {
    for trigger in [
        Value::Null,
        json!({"mode":"inherit","ratio":0.6}),
        json!({"mode":"context","ratio":0.6,"every":8}),
        json!({"mode":"turns","every":0}),
        json!({"mode":"turns","every":exm_core::config::MAX_COMPACTION_TURNS + 1}),
        json!({"mode":"unknown"}),
    ] {
        assert!(serde_json::from_value::<LlmProfileBody>(json!({
            "models":[{"model":"team/chat","compactionTrigger":trigger}]
        }))
        .is_err());
    }
}

#[test]
fn compaction_trigger_duplicate_models_and_zero_window_are_rejected_after_merge() {
    for models in [
        json!([{"model":"team/chat"},{"model":" team/chat "}]),
        json!([{"model":"team/chat","contextWindow":0,"compactionTrigger":{"mode":"context","ratio":0.65}}]),
    ] {
        let input = serde_json::from_value(json!({"models":models})).unwrap();
        let resolved = resolve_profile_input(None, &input);
        assert!(exm_core::config::validate_compaction_models(&resolved.models).is_err());
    }
}

#[test]
fn compaction_profile_revision_is_required_for_an_existing_explicit_strategy() {
    let mut existing = old("one", CompactionTrigger::Turns { every: 8 });
    existing.revision = "original-read-version".into();
    let input = |revision: Option<&str>| {
        let mut body = json!({"id":"one","models":[{
            "model":"team/chat","compactionTrigger":{"mode":"inherit"}
        }]});
        if let Some(revision) = revision {
            body["expectedRevision"] = json!(revision);
        }
        serde_json::from_value::<LlmProfileBody>(body).unwrap()
    };
    assert!(!profile_revision_matches(Some(&existing), &input(None)));
    assert!(!profile_revision_matches(Some(&existing), &input(Some(""))));
    assert!(!profile_revision_matches(
        Some(&existing),
        &input(Some("newer-version"))
    ));
    assert!(profile_revision_matches(
        Some(&existing),
        &input(Some("original-read-version"))
    ));
    assert!(!profile_revision_matches(
        None,
        &input(Some("original-read-version"))
    ));
    assert!(profile_revision_matches(None, &input(None)));
    let legacy: LlmProfileBody =
        serde_json::from_value(json!({"id":"one","name":"legacy patch"})).unwrap();
    assert!(profile_revision_matches(Some(&existing), &legacy));
}

#[test]
fn compaction_trigger_empty_model_is_rejected_before_the_legacy_blank_row_filter() {
    for trigger in [json!({"mode":"inherit"}), json!({"mode":"turns","every":8})] {
        let body: LlmProfileBody = serde_json::from_value(json!({"models":[{
            "model":"  ","compactionTrigger":trigger
        }]}))
        .unwrap();
        assert!(validate_model_input(body.models.as_deref()).is_err());
    }
    let body: LlmProfileBody = serde_json::from_value(json!({"models":[{"model":"  "}]})).unwrap();
    assert!(validate_model_input(body.models.as_deref()).is_ok());
}
