//! Public metadata validation runs without a storage backend or model provider.
use exm_core::types::{AgentDefinition, GroupMeta, GroupType, LinkMode};
use serde_json::{json, Value};

fn group(kind: Option<Value>) -> GroupMeta {
    let mut value = json!({
        "id":"synthetic-group", "name":"Synthetic group", "createdAt":"2026-12-29",
        "description":"Metadata contract fixture", "workspace":"synthetic-project",
        "model":"synthetic-profile/team/chat"
    });
    if let Some(kind) = kind {
        value["groupType"] = kind;
    }
    serde_json::from_value(value).unwrap()
}

fn member(id: &str) -> AgentDefinition {
    serde_json::from_value(json!({
        "identifier":id, "name":id, "domain":"review", "tier":"unit",
        "description":"Metadata fixture", "tools":["read"]
    }))
    .unwrap()
}

#[test]
fn legacy_groups_keep_hierarchical_semantics_and_roundtrip_metadata() {
    let mut original = group(None);
    original.primary = Some("lead".into());
    assert_eq!(original.group_type, GroupType::Hierarchical);
    original.validate_members(&[member("lead")]).unwrap();
    let value = serde_json::to_value(&original).unwrap();
    assert_eq!(value["groupType"], "hierarchical");
    let restored: GroupMeta = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(restored).unwrap(), value);
    assert_eq!(original.primary.as_deref(), Some("lead"));
}

#[test]
fn explicit_peer_accepts_distinct_members_and_has_no_serialized_primary() {
    let original = group(Some(json!("peer")));
    assert_eq!(original.group_type, GroupType::Peer);
    for count in [2, 3, 8, 64] {
        let members = (0..count)
            .map(|index| member(&format!("member-{index}")))
            .collect::<Vec<_>>();
        original.validate_members(&members).unwrap();
    }
    let value = serde_json::to_value(&original).unwrap();
    assert!(value.get("primary").is_none());
    assert_eq!(value["groupType"], "peer");
    let restored: GroupMeta = serde_json::from_value(value.clone()).unwrap();
    restored
        .validate_members(&[member("a"), member("b")])
        .unwrap();
    assert_eq!(serde_json::to_value(restored).unwrap(), value);
}

#[test]
fn peer_rejects_empty_single_and_duplicate_members_without_mutating_metadata() {
    let original = group(Some(json!("peer")));
    let before = serde_json::to_value(&original).unwrap();
    for members in [
        vec![],
        vec![member("a")],
        vec![member("a"), member("a")],
        vec![member("a"), member("b"), member("a")],
    ] {
        assert!(original.validate_members(&members).is_err());
        assert_eq!(serde_json::to_value(&original).unwrap(), before);
    }
}

#[test]
fn peer_rejects_primary_builtin_self_optimization_and_nested_execution_modes() {
    for fault in [
        "primary",
        "empty-primary",
        "builtin",
        "self-optimize",
        "subagent",
        "backend",
    ] {
        let mut meta = group(Some(json!("peer")));
        let mut members = vec![member("a"), member("b")];
        match fault {
            "primary" => meta.primary = Some("a".into()),
            "empty-primary" => meta.primary = Some(String::new()),
            "builtin" => meta.builtin = true,
            "self-optimize" => meta.self_optimize = Some(true),
            "subagent" => members[1].link_mode = LinkMode::Subagent,
            "backend" => members[1].link_mode = LinkMode::Backend,
            _ => unreachable!(),
        }
        let before = serde_json::to_value(&meta).unwrap();
        assert!(meta.validate_members(&members).is_err(), "{fault}");
        assert_eq!(serde_json::to_value(meta).unwrap(), before);
    }
    let mut meta = group(Some(json!("peer")));
    meta.self_optimize = Some(false);
    meta.validate_members(&[member("a"), member("b")]).unwrap();
}

#[test]
fn unknown_null_and_malformed_group_types_never_fall_back_to_hierarchical() {
    for kind in [
        json!("future"),
        json!("PEER"),
        json!(" peer "),
        json!(""),
        Value::Null,
        json!(true),
        json!(1),
        json!([]),
        json!({}),
    ] {
        let mut value = serde_json::to_value(group(None)).unwrap();
        value["groupType"] = kind;
        assert!(
            serde_json::from_value::<GroupMeta>(value.clone()).is_err(),
            "{value}"
        );
    }
}
