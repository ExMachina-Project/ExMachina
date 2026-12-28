//! 定义创建、覆盖和失败时的内存/磁盘一致性，覆盖 Windows 的同目录写穿发布。
use super::*;
use crate::types::LinkMode;
use std::fs;

struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        let base = if cfg!(unix) {
            PathBuf::from("/tmp/opencode")
        } else {
            std::env::temp_dir()
        };
        Self(base.join(format!("exm-agent 定义-{}", crate::types::new_id())))
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn definition(id: &str) -> AgentDefinition {
    serde_json::from_value(serde_json::json!({
        "identifier":id, "name":"test agent", "description":"test registry", "domain":"fixture", "tier":"unit"
    })).unwrap()
}

fn link_patch(id: &str, mode: LinkMode) -> AgentPatch {
    AgentPatch {
        link: Some(Some(id.into())),
        link_mode: Some(mode),
        ..Default::default()
    }
}

#[test]
fn binding_targets_the_exact_single_or_group_despite_identical_member_names() {
    let root = Root::new();
    let reg = LocalRegistry::new(&root.0).unwrap();
    for group in ["left", "right"] {
        reg.create_group(Some(group.into()), group, "test").unwrap();
        reg.upsert_agent(group, definition("same"), None).unwrap();
    }
    let patch = link_patch("ambiguous", LinkMode::Backend);
    assert!(reg
        .update_agent_checked("same", &patch, |_, _, _| panic!("ambiguous"))
        .unwrap_err()
        .to_string()
        .contains("绑定冲突"));
    reg.upsert_single(definition("same"), None).unwrap();
    reg.set_active_group("left").unwrap();
    reg.set_active_single(Some("same")).unwrap();
    for target in [
        None,
        Some(""),
        Some("missing"),
        Some("single:other"),
        Some("exmachina"),
    ] {
        assert!(reg
            .update_agent_in_checked(target, "same", &patch, |_, _, _| panic!("invalid owner"))
            .is_err());
    }
    assert!(reg
        .set_agent_link("same", Some("ambiguous"), &["ambiguous".to_string()].into())
        .is_err());
    let before = reg.context_snapshot();
    for (target, link, mode) in [
        ("right", "right-cli", LinkMode::Backend),
        ("single:same", "single-cli", LinkMode::Subagent),
    ] {
        let updated = reg
            .update_agent_in_checked(
                Some(target),
                "same",
                &link_patch(link, mode),
                |old, next, group| {
                    assert_eq!(
                        group.map(|g| g.id.as_str()).unwrap_or("single:same"),
                        target
                    );
                    assert!(old.link.is_none());
                    assert_eq!(next.link.as_deref(), Some(link));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(updated.link_mode, mode);
    }
    assert!(reg
        .update_agent_in_checked(Some("right"), "same", &patch, |old, _, _| {
            assert_eq!(old.link.as_deref(), Some("right-cli"));
            anyhow::bail!("stale binding")
        })
        .is_err());
    assert_eq!(reg.context_snapshot(), before);
    drop(reg);
    let reg = LocalRegistry::new(&root.0).unwrap();
    assert!(reg.agents_in_group("left")[0].link.is_none());
    let right = reg.agents_in_group("right").pop().unwrap();
    assert_eq!(
        (right.link.as_deref(), right.link_mode),
        (Some("right-cli"), LinkMode::Backend)
    );
    let single = reg.single("same").unwrap();
    assert_eq!(
        (single.link.as_deref(), single.link_mode),
        (Some("single-cli"), LinkMode::Subagent)
    );
    reg.remove_single("same").unwrap();
    assert!(reg
        .update_agent_in_checked(Some("single:same"), "same", &patch, |_, _, _| panic!(
            "removed single"
        ))
        .is_err());
    assert_eq!(
        reg.agents_in_group("right")[0].link.as_deref(),
        Some("right-cli")
    );
}

#[test]
fn imported_group_preserves_prompts_and_model_hints_but_never_activates_a_local_link() {
    let root = Root::new();
    let reg = LocalRegistry::new(&root.0).unwrap();
    reg.create_group(Some("original".into()), "original", "test")
        .unwrap();
    for (name, mode) in [
        ("v1", LinkMode::Delegate),
        ("v2", LinkMode::Subagent),
        ("v3", LinkMode::Backend),
    ] {
        let mut def = definition(name);
        def.link = Some("local-cli".into());
        def.link_mode = mode;
        def.model_hint = Some("fixture/team/model".into());
        reg.upsert_agent("original", def, Some(format!("prompt-{name}")))
            .unwrap();
    }
    reg.set_primary("original", "v3").unwrap();
    let bundle = reg.export_group("original").unwrap();
    assert!(bundle["agents"][0].get("linkMode").is_none());
    assert_eq!(bundle["agents"][0]["link"], "local-cli");
    reg.import_group(&bundle, Some("imported".into())).unwrap();
    drop(reg);
    let reg = LocalRegistry::new(&root.0).unwrap();
    let imported = reg.export_group("imported").unwrap();
    assert_eq!(imported["prompts"], bundle["prompts"]);
    assert_eq!(imported["group"]["primary"], "v3");
    let members = reg.agents_in_group("imported");
    assert_eq!(members.len(), 3);
    for def in members {
        assert!(def.link.is_none());
        assert_eq!(def.link_mode, LinkMode::Delegate);
        assert_eq!(def.model_hint.as_deref(), Some("fixture/team/model"));
    }
    assert!(reg
        .agents_in_group("original")
        .iter()
        .all(|def| def.link.as_deref() == Some("local-cli")));
}

#[test]
fn template_cannot_select_another_identity_or_grant_a_link() {
    let root = Root::new();
    let reg = LocalRegistry::new(&root.0).unwrap();
    reg.create_group(Some("roster".into()), "roster", "test")
        .unwrap();
    let dir = reg.templates_dir().join("unit/example");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("template.json"),
        r#"{"id":"example","name":"fixture","description":"test","kind":"unit"}"#,
    )
    .unwrap();
    let mut template = definition("another-member");
    template.link = Some("template-source".into());
    template.link_mode = LinkMode::Backend;
    fs::write(
        dir.join("agent.json"),
        serde_json::to_vec(&template).unwrap(),
    )
    .unwrap();
    let ordinary = reg
        .create_agent_from_template("roster", "example", "ordinary", "", "")
        .unwrap();
    assert_eq!(ordinary.identifier, "ordinary");
    assert_eq!(
        (ordinary.link, ordinary.link_mode),
        (None, LinkMode::Delegate)
    );
    let confirmed = reg
        .create_agent_from_template_with_link(
            "roster",
            "example",
            "confirmed",
            "",
            "",
            Some(("chosen".into(), LinkMode::Subagent)),
        )
        .unwrap();
    assert_eq!(confirmed.identifier, "confirmed");
    assert_eq!(
        (confirmed.link.as_deref(), confirmed.link_mode),
        (Some("chosen"), LinkMode::Subagent)
    );
    assert_eq!(reg.group_agent_count("roster"), 2);
}

#[test]
fn create_and_edit_single_and_group_definitions_survive_reopen() {
    let root = Root::new();
    let registry = LocalRegistry::new(&root.0).unwrap();
    registry
        .create_group(Some("test-group".into()), "test group", "test")
        .unwrap();
    registry
        .upsert_agent("test-group", definition("test-member"), None)
        .unwrap();
    registry
        .upsert_single(definition("test-single"), None)
        .unwrap();
    for id in ["test-member", "test-single"] {
        registry
            .set_agent_model(id, "test-profile/team/one")
            .unwrap();
        registry
            .update_agent(
                id,
                &AgentPatch {
                    name: Some("编辑后".into()),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    drop(registry);
    let registry = LocalRegistry::new(&root.0).unwrap();
    let member = registry.agents_in_group("test-group").pop().unwrap();
    for def in [member, registry.single("test-single").unwrap()] {
        assert_eq!(def.name, "编辑后");
        assert_eq!(def.model_hint.as_deref(), Some("test-profile/team/one"));
    }
}

#[test]
fn replacing_legacy_flat_definition_retains_only_the_new_registration() {
    let root = Root::new();
    let registry = LocalRegistry::new(&root.0).unwrap();
    let legacy = registry.singles_dir().join("legacy.json");
    fs::write(&legacy, serde_json::to_vec(&definition("legacy")).unwrap()).unwrap();
    registry.reload().unwrap();
    let mut def = registry.single("legacy").unwrap();
    def.name = "updated".into();
    registry.upsert_single(def, None).unwrap();
    assert!(!legacy.exists());
    let reopened = LocalRegistry::new(&root.0).unwrap();
    assert_eq!(reopened.single("legacy").unwrap().name, "updated");
    assert!(reopened.remove_single("legacy").unwrap());
    assert!(LocalRegistry::new(&root.0)
        .unwrap()
        .single("legacy")
        .is_none());
}

#[cfg(windows)]
#[test]
fn locked_target_does_not_replace_registration_or_leave_temporary_files() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    let root = Root::new();
    let registry = LocalRegistry::new(&root.0).unwrap();
    registry.upsert_single(definition("locked"), None).unwrap();
    let target = registry.single_def_path("locked");
    let original = fs::read(&target).unwrap();
    let guard = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&target)
        .unwrap();
    assert!(registry.set_agent_model("locked", "rejected").is_err());
    assert!(registry.single("locked").unwrap().model_hint.is_none());
    assert_eq!(fs::read(&target).unwrap(), original);
    assert!(fs::read_dir(target.parent().unwrap())
        .unwrap()
        .all(|entry| entry
            .unwrap()
            .path()
            .extension()
            .is_none_or(|ext| ext != "tmp")));
    drop(guard);
    registry.set_agent_model("locked", "accepted").unwrap();
    assert_eq!(
        LocalRegistry::new(&root.0)
            .unwrap()
            .single("locked")
            .unwrap()
            .model_hint
            .as_deref(),
        Some("accepted")
    );
}
