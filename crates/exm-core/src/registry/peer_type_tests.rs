//! Session snapshots survive explicit conversions and never change with the current group.
use super::*;
use crate::{
    store::Store,
    types::{AgentDefinition, Session},
};
use serde_json::json;

struct Fixture {
    root: PathBuf,
    store: Store,
    registry: LocalRegistry,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("exm-group-type-{}", crate::types::new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let store = Store::open(root.join("store")).unwrap();
        let registry = LocalRegistry::new(root.join("registry")).unwrap();
        registry
            .create_group(
                Some("type-fixture".into()),
                "Type fixture",
                "isolated conversion",
            )
            .unwrap();
        for id in ["first", "second"] {
            let definition: AgentDefinition = serde_json::from_value(json!({
                "identifier":id,"name":id,"description":"isolated responsibility","domain":"test","tier":"unit"
            })).unwrap();
            registry
                .upsert_agent(
                    "type-fixture",
                    definition,
                    Some(format!("PRIVATE_PROMPT_{id}")),
                )
                .unwrap();
        }
        registry.set_primary("type-fixture", "first").unwrap();
        Self {
            root,
            store,
            registry,
        }
    }
    fn create(&self) -> Session {
        self.registry
            .with_group_type("type-fixture", |meta| {
                self.store.create_typed_session(
                    "typed session",
                    "type-fixture",
                    Some(
                        self.root
                            .join("project")
                            .canonicalize()?
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    None,
                    meta,
                )
            })
            .unwrap()
    }
    fn convert(
        &self,
        expected: GroupType,
        into: GroupType,
        primary: Option<&str>,
    ) -> anyhow::Result<GroupMeta> {
        self.registry.convert_group_type(
            "type-fixture",
            expected,
            into,
            primary.map(str::to_owned),
            |meta| self.store.freeze_group_session_semantics(meta),
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
#[cfg_attr(not(unix), ignore = "requires Unix durable group conversion")]
fn explicit_conversion_freezes_legacy_sessions_and_rejects_running_or_stale_changes() {
    let f = Fixture::new();
    let legacy = f
        .store
        .create_session("legacy session", "type-fixture")
        .unwrap();
    assert!(legacy.group_snapshot.is_none());
    let old = f.create();
    assert_eq!(old.group_type, GroupType::Hierarchical);
    assert_eq!(
        old.group_snapshot.as_ref().unwrap().primary.as_deref(),
        Some("first")
    );
    let lease = f
        .registry
        .begin_group_run("type-fixture", old.group_type, old.group_snapshot.as_ref())
        .unwrap()
        .unwrap();
    let before = f.registry.group_meta("type-fixture").unwrap();
    assert!(f
        .convert(GroupType::Hierarchical, GroupType::Peer, None)
        .is_err());
    assert!(f
        .store
        .get_session(&legacy.id)
        .unwrap()
        .unwrap()
        .group_snapshot
        .is_none());
    assert_eq!(
        serde_json::to_value(f.registry.group_meta("type-fixture").unwrap()).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    drop(lease);
    assert!(f
        .convert(GroupType::Peer, GroupType::Hierarchical, Some("second"))
        .is_err());
    assert!(f
        .store
        .get_session(&legacy.id)
        .unwrap()
        .unwrap()
        .group_snapshot
        .is_none());
    f.convert(GroupType::Hierarchical, GroupType::Peer, None)
        .unwrap();
    let frozen_legacy = f.store.get_session(&legacy.id).unwrap().unwrap();
    assert_eq!(frozen_legacy.group_type, GroupType::Hierarchical);
    assert_eq!(
        serde_json::to_value(frozen_legacy.group_snapshot).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    let peer = f.create();
    assert_eq!(peer.group_type, GroupType::Peer);
    assert!(peer.group_snapshot.as_ref().unwrap().primary.is_none());
    let old_lease = f
        .registry
        .begin_group_run("type-fixture", old.group_type, old.group_snapshot.as_ref())
        .unwrap()
        .unwrap();
    let peer_lease = f
        .registry
        .begin_group_run(
            "type-fixture",
            peer.group_type,
            peer.group_snapshot.as_ref(),
        )
        .unwrap()
        .unwrap();
    assert!(f
        .convert(GroupType::Peer, GroupType::Hierarchical, Some("second"))
        .is_err());
    drop(old_lease);
    drop(peer_lease);
    for primary in [None, Some("missing-primary")] {
        assert!(f
            .convert(GroupType::Peer, GroupType::Hierarchical, primary)
            .is_err());
        assert_eq!(
            f.registry.group_meta("type-fixture").unwrap().group_type,
            GroupType::Peer
        );
    }
    f.convert(GroupType::Peer, GroupType::Hierarchical, Some("second"))
        .unwrap();
    let newer = f.create();
    assert_eq!(newer.group_type, GroupType::Hierarchical);
    assert_eq!(
        newer.group_snapshot.as_ref().unwrap().primary.as_deref(),
        Some("second")
    );
    let reopened_store = Store::open(f.root.join("store")).unwrap();
    let reopened_registry = LocalRegistry::new(f.root.join("registry")).unwrap();
    assert_eq!(
        reopened_registry
            .group_meta("type-fixture")
            .unwrap()
            .group_type,
        GroupType::Hierarchical
    );
    for original in [&old, &peer, &newer] {
        let restored = reopened_store.get_session(&original.id).unwrap().unwrap();
        assert_eq!(restored.group_type, original.group_type);
        assert_eq!(
            serde_json::to_value(restored.group_snapshot).unwrap(),
            serde_json::to_value(&original.group_snapshot).unwrap()
        );
    }
    assert_eq!(
        reopened_store
            .get_session(&legacy.id)
            .unwrap()
            .unwrap()
            .group_type,
        GroupType::Hierarchical
    );
    assert_eq!(
        reopened_store.usage_total_checked(&legacy.id).unwrap(),
        (0, 0, 0)
    );
    assert_eq!(
        reopened_store.usage_total_checked(&peer.id).unwrap(),
        (0, 0, 0)
    );
}

#[test]
#[cfg_attr(not(unix), ignore = "requires Unix durable group conversion")]
fn builtin_group_cannot_be_converted_or_rewrite_existing_session_semantics() {
    let f = Fixture::new();
    let legacy = f
        .store
        .create_session("legacy builtin session", "type-fixture")
        .unwrap();
    let file = f.root.join("registry/groups/type-fixture/group.json");
    let mut meta = f.registry.group_meta("type-fixture").unwrap();
    meta.builtin = true;
    std::fs::write(&file, serde_json::to_vec(&meta).unwrap()).unwrap();
    let registry = LocalRegistry::new(f.root.join("registry")).unwrap();
    let before = std::fs::read(&file).unwrap();
    assert!(registry
        .convert_group_type(
            "type-fixture",
            GroupType::Hierarchical,
            GroupType::Peer,
            None,
            |meta| f.store.freeze_group_session_semantics(meta)
        )
        .is_err());
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert!(f
        .store
        .get_session(&legacy.id)
        .unwrap()
        .unwrap()
        .group_snapshot
        .is_none());
    assert_eq!(
        registry.group_meta("type-fixture").unwrap().group_type,
        GroupType::Hierarchical
    );
}
