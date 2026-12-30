use super::*;

fn config() -> ExmConfig {
    let root = std::env::temp_dir().join(format!("exm-profile-revision-{}", uuid::Uuid::new_v4()));
    let mut config = ExmConfig::load_readonly(root);
    config.llm_profiles = ["one", "two"]
        .into_iter()
        .map(|id| LlmProfile {
            id: id.into(),
            model: "team/chat".into(),
            models: vec![ModelEntry {
                model: "team/chat".into(),
                context_window: 10_000,
                ..Default::default()
            }],
            ..Default::default()
        })
        .collect();
    config
}

#[test]
fn profile_revision_is_runtime_only_and_renewed_on_each_start() {
    let mut first = config();
    let before = serde_json::to_value(&first.llm_profiles).unwrap();
    first.renew_llm_profile_revisions(None);
    assert!(!first.llm_profiles[0].revision.is_empty());
    assert_ne!(
        first.llm_profiles[0].revision,
        first.llm_profiles[1].revision
    );
    assert_eq!(serde_json::to_value(&first.llm_profiles).unwrap(), before);
    let old = first.llm_profiles[0].revision.clone();
    first.renew_llm_profile_revisions(None);
    assert_ne!(first.llm_profiles[0].revision, old);
    let decoded: LlmProfile = serde_json::from_value(serde_json::json!({
        "id":"one","name":"","baseUrl":"","revision":"caller-forged-version"
    }))
    .unwrap();
    assert!(decoded.revision.is_empty());
}

#[test]
fn profile_revision_ignores_caller_tokens_and_unrelated_config_changes() {
    let mut old = config();
    old.renew_llm_profile_revisions(None);
    let mut next = old.clone();
    next.max_concurrency += 1;
    next.llm_profiles[0].revision = "caller-replacement".into();
    next.renew_llm_profile_revisions(Some(&old));
    assert_eq!(next.llm_profiles[0].revision, old.llm_profiles[0].revision);
    assert_eq!(next.llm_profiles[1].revision, old.llm_profiles[1].revision);
}

#[test]
fn profile_revision_definition_changes_and_aba_never_reuse_a_version() {
    let mut old = config();
    old.renew_llm_profile_revisions(None);
    let mut changed = old.clone();
    changed.llm_profiles[0].models[0].usage_notes = "new metadata".into();
    changed.renew_llm_profile_revisions(Some(&old));
    assert_ne!(
        changed.llm_profiles[0].revision,
        old.llm_profiles[0].revision
    );
    assert_eq!(
        changed.llm_profiles[1].revision,
        old.llm_profiles[1].revision
    );
    let mut restored = old.clone();
    restored.renew_llm_profile_revisions(Some(&changed));
    assert_ne!(
        restored.llm_profiles[0].revision,
        old.llm_profiles[0].revision
    );
    assert_ne!(
        restored.llm_profiles[0].revision,
        changed.llm_profiles[0].revision
    );
    let mut recreated = old.clone();
    let mut removed = old.clone();
    removed.llm_profiles.remove(0);
    recreated.renew_llm_profile_revisions(Some(&removed));
    assert_ne!(
        recreated.llm_profiles[0].revision,
        old.llm_profiles[0].revision
    );
}
