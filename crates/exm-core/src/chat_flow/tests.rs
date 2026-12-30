use super::*;
use serde_json::json;
#[cfg(unix)]
use serde_json::Value;

fn actor(gateway: &str, realm: &str, subject: &str) -> ChatActor {
    ChatActor {
        gateway_id: gateway.into(),
        realm: realm.into(),
        subject: subject.into(),
    }
}

fn local_record() -> ChatFlowRecord {
    ChatFlowRecord::new(
        crate::types::new_id(),
        1,
        ChatOrigin::Local {
            gateway_id: "gateway-a".into(),
        },
        actor("gateway-a", "local-login", "owner"),
        "Same visible name".into(),
    )
    .unwrap()
}

#[test]
fn local_and_external_records_roundtrip_without_project_fields() {
    for origin in [
        ChatOrigin::Local {
            gateway_id: "gateway-a".into(),
        },
        ChatOrigin::External {
            gateway_id: "gateway-a".into(),
            channel_id: "qq-account-a".into(),
            chat_key: "group:123:thread:7".into(),
            anchor_session: "legacy-project-session".into(),
        },
    ] {
        let mut record = local_record();
        record.origin = origin;
        if let ChatOrigin::External { channel_id, .. } = &record.origin {
            record.participants[0].actor.realm = channel_id.clone();
        }
        record.validate().unwrap();
        let value = serde_json::to_value(&record).unwrap();
        let restored: ChatFlowRecord = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(restored, record);
        for field in [
            "workspace",
            "project",
            "projectId",
            "parentSession",
            "spawn",
        ] {
            assert!(value.get(field).is_none());
        }
        assert_eq!(value["generation"], 1);
        assert_eq!(value["schemaVersion"], 1);
    }
}

#[test]
fn unknown_fields_and_future_protocol_are_rejected() {
    let base = serde_json::to_value(local_record()).unwrap();
    for pointer in [
        "",
        "/origin",
        "/participants/0",
        "/participants/0/actor",
        "/participants/0/permissions",
    ] {
        let mut value = base.clone();
        value
            .pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("workspace".into(), json!("/private/project"));
        assert!(
            serde_json::from_value::<ChatFlowRecord>(value).is_err(),
            "{pointer}"
        );
    }
    let mut future = base;
    future["schemaVersion"] = json!(2);
    let decoded: ChatFlowRecord = serde_json::from_value(future).unwrap();
    assert!(decoded.validate().is_err());
    assert!(serde_json::from_value::<ChatOrigin>(json!({"kind":"future"})).is_err());
}

#[test]
fn actor_names_do_not_cross_gateway_or_authentication_realm() {
    let record = local_record();
    let owner = record.participants[0].actor.clone();
    assert_eq!(record.unread_count(&owner).unwrap(), 0);
    for stranger in [
        actor("gateway-b", "local-login", "owner"),
        actor("gateway-a", "other-account", "owner"),
    ] {
        assert!(record.participant(&stranger).is_none());
        assert!(record.unread_count(&stranger).is_err());
    }
    let mut invalid = record.clone();
    invalid.participants[0].actor.gateway_id = "gateway-b".into();
    assert!(invalid.validate().is_err());
}

#[test]
fn permissions_and_durable_read_positions_have_explicit_invariants() {
    for permissions in [
        ChatPermissions {
            read: false,
            post: true,
            control: false,
        },
        ChatPermissions {
            read: false,
            post: false,
            control: true,
        },
    ] {
        assert!(permissions.validate().is_err());
    }
    let mut record = local_record();
    record.participants[0].read_upto = 1;
    assert!(record.validate().is_err());
    record.participants[0].read_upto = 0;
    record.participants[0].permissions.control = false;
    assert!(record.validate().is_err());
    record.participants[0].permissions.control = true;
    record.participants.push(record.participants[0].clone());
    assert!(record.validate().is_err());
}

#[test]
fn message_sequences_ids_and_original_delivery_keys_cannot_be_forged() {
    let mut record = local_record();
    let owner = record.participants[0].actor.clone();
    record.messages.push(ChatMessage {
        id: crate::types::new_id(),
        sequence: 1,
        actor: owner.clone(),
        source_message_id: "inbound-1".into(),
        text: "Synthetic question".into(),
        created_at: crate::types::now_iso(),
    });
    record.validate().unwrap();
    assert_eq!(record.unread_count(&owner).unwrap(), 1);
    let original = record.clone();
    record.messages[0].sequence = 2;
    assert!(record.validate().is_err());
    record = original.clone();
    record.messages.push(record.messages[0].clone());
    assert!(record.validate().is_err());
    record = original.clone();
    record.messages[0].actor.gateway_id = "gateway-b".into();
    assert!(record.validate().is_err());
    record = original;
    record.messages[0].actor.subject = "unregistered-sender".into();
    assert!(record.validate().is_err());
}

#[test]
fn generation_and_external_origin_keep_every_identity_component() {
    let origin = json!({"kind":"external", "gatewayId":"gateway-a",
        "channelId":"account-a", "chatKey":"group:123:thread:4",
        "anchorSession":"legacy-original-anchor"});
    let decoded: ChatOrigin = serde_json::from_value(origin.clone()).unwrap();
    decoded.validate().unwrap();
    assert!(decoded.contains_actor(&actor("gateway-a", "account-a", "sender")));
    assert!(!decoded.contains_actor(&actor("gateway-a", "account-b", "sender")));
    assert!(!decoded.contains_actor(&actor("gateway-b", "account-a", "sender")));
    assert_eq!(serde_json::to_value(decoded).unwrap(), origin);
    for field in ["gatewayId", "channelId", "chatKey", "anchorSession"] {
        let mut missing = origin.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<ChatOrigin>(missing).is_err());
    }
    let mut record = local_record();
    record.generation = 0;
    assert!(record.validate().is_err());
    record.generation = 1;
    record.revision = 0;
    assert!(record.validate().is_err());
}

#[test]
fn invalid_ids_timestamps_and_unbounded_text_do_not_form_records() {
    let base = serde_json::to_value(local_record()).unwrap();
    for (pointer, invalid) in [
        ("/id", json!("../another-chat")),
        ("/createdAt", json!("yesterday")),
        ("/title", json!(" ")),
        ("/origin/gatewayId", json!("gateway\nforged")),
    ] {
        let mut value = base.clone();
        *value.pointer_mut(pointer).unwrap() = invalid;
        let decoded: ChatFlowRecord = serde_json::from_value(value).unwrap();
        assert!(decoded.validate().is_err(), "{pointer}");
    }
}

#[test]
fn source_keys_preserve_full_identity_and_generation_without_using_the_anchor() {
    use super::source::ExternalSource;
    let mut keys = std::collections::BTreeSet::new();
    for (gateway, account, chat, generation) in [
        ("gateway-a", "account:a", "b:c", 1),
        ("gateway-a", "account:a:b", "c", 1),
        ("gateway-a", "account_a", "b:c", 1),
        ("gateway-a", "account:a", "private:b:c", 1),
        ("gateway-b", "account:a", "b:c", 1),
        ("gateway-a", "account:a", "b:c", 2),
    ] {
        let mut origin = ChatOrigin::External {
            gateway_id: gateway.into(),
            channel_id: account.into(),
            chat_key: chat.into(),
            anchor_session: "original-anchor".into(),
        };
        let key = ExternalSource::key(&origin, generation).unwrap();
        assert!(keys.insert(key.clone()));
        if let ChatOrigin::External { anchor_session, .. } = &mut origin {
            *anchor_session = "changed-anchor".into();
        }
        assert_eq!(ExternalSource::key(&origin, generation).unwrap(), key);
        assert!(ExternalSource::key(&origin, 0).is_err());
    }
}

#[cfg(not(unix))]
#[test]
fn unsupported_durability_never_reserves_an_external_source_or_writes_a_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let store = ChatFlowStore::open(directory.path()).unwrap();
    for origin in [
        ChatOrigin::Local {
            gateway_id: "gateway-a".into(),
        },
        ChatOrigin::External {
            gateway_id: "gateway-a".into(),
            channel_id: "account-a".into(),
            chat_key: "group:123".into(),
            anchor_session: "anchor".into(),
        },
    ] {
        let error = store
            .create(
                &crate::types::new_id(),
                1,
                origin,
                actor("gateway-a", "account-a", "owner"),
                "synthetic",
            )
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("当前平台没有经过接线的耐久聊天后端"));
    }
    for name in [
        "chat_flows",
        "chat_flow_pending",
        "chat_flow_sources",
        ".chat-flows.lock",
    ] {
        assert!(!directory.path().join(name).exists());
    }
}

#[cfg(unix)]
mod durable {
    use super::*;
    use std::{path::PathBuf, sync::Arc};

    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("exm-chat-flow-{}", crate::types::new_id()));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    enum Backend {
        Native(crate::store::Store),
        Sqlite(crate::store_sqlite::SqliteStore),
    }
    impl Backend {
        fn open(directory: &Directory, sqlite: bool) -> Self {
            if sqlite {
                Self::Sqlite(crate::store_sqlite::SqliteStore::open(&directory.0).unwrap())
            } else {
                Self::Native(crate::store::Store::open(&directory.0).unwrap())
            }
        }
        fn chats(&self) -> &ChatFlowStore {
            match self {
                Self::Native(store) => store.chat_flows(),
                Self::Sqlite(store) => store.chat_flows(),
            }
        }
    }

    fn create(store: &ChatFlowStore) -> ChatFlowRecord {
        let record = local_record();
        store
            .create(
                &record.id,
                record.generation,
                record.origin,
                record.participants[0].actor.clone(),
                &record.title,
            )
            .unwrap()
    }

    fn external_origin() -> ChatOrigin {
        ChatOrigin::External {
            gateway_id: "gateway-a".into(),
            channel_id: "account-a".into(),
            chat_key: "group:123:thread:7".into(),
            anchor_session: "original-anchor".into(),
        }
    }

    #[test]
    fn external_source_is_unique_across_backends_and_does_not_replace_anchor() {
        let directory = Directory::new();
        let native = Backend::open(&directory, false);
        let sqlite = Backend::open(&directory, true);
        let owner = actor("gateway-a", "account-a", "sender");
        let origin = external_origin();
        let first = native
            .chats()
            .create(
                &crate::types::new_id(),
                1,
                origin.clone(),
                owner.clone(),
                "name",
            )
            .unwrap();
        assert!(sqlite
            .chats()
            .create(
                &crate::types::new_id(),
                1,
                origin.clone(),
                owner.clone(),
                "name"
            )
            .is_err());
        let mut changed_anchor = origin.clone();
        if let ChatOrigin::External { anchor_session, .. } = &mut changed_anchor {
            *anchor_session = "another-anchor".into();
        }
        assert!(sqlite
            .chats()
            .create(
                &crate::types::new_id(),
                1,
                changed_anchor.clone(),
                owner.clone(),
                "name"
            )
            .is_err());
        assert!(sqlite
            .chats()
            .get_external(&changed_anchor, 1, &owner)
            .unwrap()
            .is_none());
        assert!(sqlite
            .chats()
            .get_external(&origin, 1, &actor("gateway-a", "account-a", "stranger"))
            .unwrap()
            .is_none());
        assert_eq!(
            sqlite.chats().get_external(&origin, 1, &owner).unwrap(),
            Some(first.clone())
        );
        let next = sqlite
            .chats()
            .create(
                &crate::types::new_id(),
                2,
                origin.clone(),
                owner.clone(),
                "name",
            )
            .unwrap();
        assert_ne!(next.id, first.id);
        drop(native);
        drop(sqlite);
        let reopened = Backend::open(&directory, false);
        assert_eq!(
            reopened.chats().get_external(&origin, 1, &owner).unwrap(),
            Some(first)
        );
        assert_eq!(
            reopened.chats().get_external(&origin, 2, &owner).unwrap(),
            Some(next)
        );
        assert!(!directory.0.join("channel_flows").exists());
        assert!(!directory.0.join("sessions").exists());
    }

    #[test]
    fn concurrent_first_registration_reserves_one_external_source() {
        let directory = Directory::new();
        let native = Backend::open(&directory, false);
        let sqlite = Backend::open(&directory, true);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let results = std::thread::scope(|scope| {
            let handles = [&native, &sqlite]
                .into_iter()
                .map(|backend| {
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        backend.chats().create(
                            &crate::types::new_id(),
                            1,
                            external_origin(),
                            actor("gateway-a", "account-a", "sender"),
                            "name",
                        )
                    })
                })
                .collect::<Vec<_>>();
            barrier.wait();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let winner = results.into_iter().find_map(Result::ok).unwrap();
        assert_eq!(
            native
                .chats()
                .get_external(&external_origin(), 1, &winner.participants[0].actor)
                .unwrap(),
            Some(winner)
        );
    }

    #[test]
    fn reserved_source_without_snapshot_stays_unconfirmed_across_reopen() {
        let directory = Directory::new();
        let backend = Backend::open(&directory, false);
        let owner = actor("gateway-a", "account-a", "sender");
        let origin = external_origin();
        let record = backend
            .chats()
            .create(
                &crate::types::new_id(),
                1,
                origin.clone(),
                owner.clone(),
                "name",
            )
            .unwrap();
        // Simulate a process dying after a durable reservation and before its snapshot.
        std::fs::remove_file(
            directory
                .0
                .join("chat_flows")
                .join(format!("{}.json", record.id)),
        )
        .unwrap();
        drop(backend);
        let reopened = Backend::open(&directory, true);
        assert!(reopened
            .chats()
            .get_external(&origin, 1, &owner)
            .unwrap_err()
            .is::<ChatFlowCommitUnconfirmed>());
        assert!(reopened
            .chats()
            .get_external(&origin, 1, &actor("gateway-a", "account-a", "stranger"))
            .unwrap()
            .is_none());
        assert!(reopened
            .chats()
            .create(&record.id, 1, origin.clone(), owner.clone(), "name")
            .unwrap_err()
            .is::<ChatFlowCommitUnconfirmed>());
        assert!(reopened
            .chats()
            .create(&crate::types::new_id(), 1, origin, owner, "name")
            .is_err());
        assert!(!directory
            .0
            .join("chat_flows")
            .join(format!("{}.json", record.id))
            .exists());
    }

    #[test]
    fn pre_index_snapshots_are_read_without_repair_and_cannot_be_duplicated() {
        let directory = Directory::new();
        let backend = Backend::open(&directory, false);
        let owner = actor("gateway-a", "account-a", "sender");
        let origin = external_origin();
        let record = backend
            .chats()
            .create(
                &crate::types::new_id(),
                1,
                origin.clone(),
                owner.clone(),
                "name",
            )
            .unwrap();
        let key = super::super::source::ExternalSource::key(&origin, 1).unwrap();
        let index = directory
            .0
            .join("chat_flow_sources")
            .join(format!("{key}.json"));
        std::fs::remove_file(&index).unwrap();
        assert_eq!(
            backend.chats().get_external(&origin, 1, &owner).unwrap(),
            Some(record.clone())
        );
        assert!(!index.exists(), "a lookup must not repair the index");
        assert!(backend
            .chats()
            .create(
                &crate::types::new_id(),
                1,
                origin.clone(),
                owner.clone(),
                "name"
            )
            .is_err());
        assert!(!index.exists());
        let updated = backend
            .chats()
            .append(&record.id, (&record).into(), &owner, "one", "synthetic")
            .unwrap();
        assert!(index.exists());
        assert_eq!(
            backend.chats().get_external(&origin, 1, &owner).unwrap(),
            Some(updated)
        );
    }

    #[test]
    fn both_backends_roundtrip_messages_permissions_and_explicit_read_positions() {
        for sqlite in [false, true] {
            let directory = Directory::new();
            let backend = Backend::open(&directory, sqlite);
            let chats = backend.chats();
            let record = create(chats);
            let owner = record.participants[0].actor.clone();
            let viewer = actor("gateway-a", "local-login", "viewer");
            let record = chats
                .set_participant(
                    &record.id,
                    (&record).into(),
                    &owner,
                    viewer.clone(),
                    ChatPermissions {
                        read: true,
                        post: false,
                        control: false,
                    },
                )
                .unwrap();
            let record = chats
                .append(
                    &record.id,
                    (&record).into(),
                    &owner,
                    "original-inbound",
                    "Synthetic message",
                )
                .unwrap();
            let id = record.id.clone();
            assert_eq!(record.unread_count(&viewer).unwrap(), 1);
            assert_eq!(chats.get(&id, &viewer).unwrap().unwrap(), record);
            assert!(chats
                .append(&id, (&record).into(), &viewer, "not-allowed", "blocked")
                .is_err());
            assert!(chats
                .set_participant(
                    &id,
                    (&record).into(),
                    &viewer,
                    viewer.clone(),
                    ChatPermissions::OWNER
                )
                .is_err());
            drop(backend);
            let reopened = Backend::open(&directory, sqlite);
            let loaded = reopened.chats().get(&id, &viewer).unwrap().unwrap();
            assert_eq!(loaded, record);
            let read = reopened
                .chats()
                .mark_read(&id, (&loaded).into(), &viewer, 1)
                .unwrap();
            assert_eq!(read.unread_count(&viewer).unwrap(), 0);
            assert_eq!(read.unread_count(&owner).unwrap(), 1);
            assert_eq!(reopened.chats().get(&id, &owner).unwrap().unwrap(), read);
        }
    }

    #[test]
    fn same_display_names_private_group_account_gateway_and_generation_stay_distinct() {
        for sqlite in [false, true] {
            let directory = Directory::new();
            let backend = Backend::open(&directory, sqlite);
            let mut records = Vec::new();
            for (gateway, account, key, generation) in [
                ("gateway-a", "account-a", "group:123:thread:1", 1),
                ("gateway-a", "account-b", "group:123:thread:1", 1),
                ("gateway-a", "account-a", "private:123", 1),
                ("gateway-a", "account-a", "group:123:thread:2", 1),
                ("gateway-b", "account-a", "group:123:thread:1", 1),
                ("gateway-a", "account-a", "group:123:thread:1", 2),
            ] {
                let owner = actor(gateway, account, "sender-123");
                let origin = ChatOrigin::External {
                    gateway_id: gateway.into(),
                    channel_id: account.into(),
                    chat_key: key.into(),
                    anchor_session: format!("anchor-{}", crate::types::new_id()),
                };
                let id = crate::types::new_id();
                let record = backend
                    .chats()
                    .create(&id, generation, origin, owner.clone(), "Same visible name")
                    .unwrap();
                let record = backend
                    .chats()
                    .append(
                        &id,
                        (&record).into(),
                        &owner,
                        "same-platform-message-id",
                        &id,
                    )
                    .unwrap();
                records.push((record, owner));
            }
            for (record, owner) in &records {
                let loaded = backend.chats().get(&record.id, owner).unwrap().unwrap();
                assert_eq!(loaded, *record);
                assert_eq!(loaded.messages[0].text, record.id);
                for (_, stranger) in records.iter().filter(|(_, other)| other != owner) {
                    assert!(backend.chats().get(&record.id, stranger).unwrap().is_none());
                }
            }
            let (old, owner) = &records[0];
            let (new, _) = &records[5];
            assert!(backend
                .chats()
                .append(&new.id, old.into(), owner, "late-old-generation", "blocked")
                .is_err());
            assert!(backend
                .chats()
                .create(&old.id, 2, new.origin.clone(), owner.clone(), &old.title)
                .is_err());
        }
    }

    #[test]
    fn original_message_deduplication_and_read_cas_survive_reopen() {
        for sqlite in [false, true] {
            let directory = Directory::new();
            let backend = Backend::open(&directory, sqlite);
            let first = create(backend.chats());
            let owner = first.participants[0].actor.clone();
            let record = backend
                .chats()
                .append(&first.id, (&first).into(), &owner, "msg-1", "original")
                .unwrap();
            assert_eq!(
                backend
                    .chats()
                    .append(&first.id, (&first).into(), &owner, "msg-1", "original")
                    .unwrap(),
                record
            );
            assert!(backend
                .chats()
                .append(&first.id, (&record).into(), &owner, "msg-1", "changed")
                .is_err());
            assert!(backend
                .chats()
                .append(&first.id, (&first).into(), &owner, "msg-2", "stale")
                .is_err());
            assert!(backend
                .chats()
                .mark_read(&first.id, (&record).into(), &owner, 2)
                .is_err());
            let read = backend
                .chats()
                .mark_read(&first.id, (&record).into(), &owner, 1)
                .unwrap();
            assert_eq!(
                backend
                    .chats()
                    .mark_read(&first.id, (&first).into(), &owner, 0)
                    .unwrap(),
                read
            );
            drop(backend);
            let reopened = Backend::open(&directory, sqlite);
            assert_eq!(
                reopened
                    .chats()
                    .append(&first.id, (&first).into(), &owner, "msg-1", "original")
                    .unwrap(),
                read
            );
            assert_eq!(read.messages.len(), 1);
        }
    }

    #[test]
    fn native_and_sqlite_handles_serialize_the_same_original_chat() {
        let directory = Directory::new();
        let native = Arc::new(Backend::open(&directory, false));
        let sqlite = Arc::new(Backend::open(&directory, true));
        let record = create(native.chats());
        let owner = record.participants[0].actor.clone();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let results = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for (backend, text) in [(&native, "first"), (&sqlite, "second")] {
                let barrier = barrier.clone();
                let record = &record;
                let owner = &owner;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    backend
                        .chats()
                        .append(&record.id, record.into(), owner, text, text)
                }));
            }
            barrier.wait();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let loaded = native.chats().get(&record.id, &owner).unwrap().unwrap();
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(
            sqlite.chats().get(&record.id, &owner).unwrap().unwrap(),
            loaded
        );
        assert!(!directory.0.join("channel_flows").exists());
        assert!(!directory.0.join("sessions").exists());
    }

    #[test]
    fn permission_revocation_and_owner_invariants_are_current_and_durable() {
        for sqlite in [false, true] {
            let directory = Directory::new();
            let backend = Backend::open(&directory, sqlite);
            let initial = create(backend.chats());
            let owner = initial.participants[0].actor.clone();
            let member = actor("gateway-a", "local-login", "member");
            let granted = backend
                .chats()
                .set_participant(
                    &initial.id,
                    (&initial).into(),
                    &owner,
                    member.clone(),
                    ChatPermissions {
                        read: true,
                        post: true,
                        control: false,
                    },
                )
                .unwrap();
            let revoked = backend
                .chats()
                .set_participant(
                    &initial.id,
                    (&granted).into(),
                    &owner,
                    member.clone(),
                    ChatPermissions {
                        read: false,
                        post: false,
                        control: false,
                    },
                )
                .unwrap();
            assert!(backend.chats().get(&initial.id, &member).unwrap().is_none());
            assert!(backend
                .chats()
                .append(
                    &initial.id,
                    (&granted).into(),
                    &member,
                    "old-grant",
                    "blocked"
                )
                .is_err());
            assert!(backend
                .chats()
                .set_participant(
                    &initial.id,
                    (&revoked).into(),
                    &owner,
                    owner.clone(),
                    ChatPermissions {
                        read: false,
                        post: false,
                        control: false
                    }
                )
                .is_err());
            drop(backend);
            let reopened = Backend::open(&directory, sqlite);
            assert!(reopened
                .chats()
                .get(&initial.id, &member)
                .unwrap()
                .is_none());
            assert_eq!(
                reopened.chats().get(&initial.id, &owner).unwrap().unwrap(),
                revoked
            );
        }
    }

    #[test]
    fn interrupted_snapshot_write_keeps_pending_without_replay_or_old_success() {
        let directory = Directory::new();
        let backend = Backend::open(&directory, false);
        let record = create(backend.chats());
        let owner = record.participants[0].actor.clone();
        let snapshot = directory
            .0
            .join("chat_flows")
            .join(format!("{}.json", record.id));
        let saved = snapshot.with_extension("saved");
        let failed = snapshot.clone();
        let saved_copy = saved.clone();
        backend.chats().after_pending_for_test(move || {
            std::fs::rename(&failed, &saved_copy).unwrap();
            std::fs::create_dir(&failed).unwrap();
        });
        let error = backend
            .chats()
            .append(
                &record.id,
                (&record).into(),
                &owner,
                "inbound-1",
                "uncertain",
            )
            .unwrap_err();
        assert!(error.is::<ChatFlowCommitUnconfirmed>());
        assert!(directory
            .0
            .join("chat_flow_pending")
            .join(format!("{}.json", record.id))
            .is_file());
        std::fs::remove_dir(&snapshot).unwrap();
        std::fs::rename(&saved, &snapshot).unwrap();
        assert!(backend
            .chats()
            .get(&record.id, &owner)
            .unwrap_err()
            .is::<ChatFlowCommitUnconfirmed>());
        drop(backend);
        let reopened = Backend::open(&directory, true);
        assert!(reopened
            .chats()
            .get(&record.id, &owner)
            .unwrap_err()
            .is::<ChatFlowCommitUnconfirmed>());
        assert!(reopened
            .chats()
            .append(
                &record.id,
                (&record).into(),
                &owner,
                "inbound-1",
                "uncertain"
            )
            .is_err());
        let retained: Value = serde_json::from_slice(&std::fs::read(snapshot).unwrap()).unwrap();
        assert_eq!(retained["messages"], json!([]));
        assert_eq!(retained["revision"], 1);
    }

    #[test]
    fn lock_replacement_before_snapshot_publication_keeps_original_and_pending() {
        let directory = Directory::new();
        let backend = Backend::open(&directory, false);
        let record = create(backend.chats());
        let owner = record.participants[0].actor.clone();
        let root = directory.0.clone();
        backend.chats().after_pending_for_test(move || {
            std::fs::rename(root.join(".chat-flows.lock"), root.join("saved-lock")).unwrap();
            std::fs::write(root.join(".chat-flows.lock"), b"replacement").unwrap();
        });
        assert!(backend
            .chats()
            .append(&record.id, (&record).into(), &owner, "inbound", "uncertain")
            .unwrap_err()
            .is::<ChatFlowCommitUnconfirmed>());
        let snapshot: ChatFlowRecord = serde_json::from_slice(
            &std::fs::read(
                directory
                    .0
                    .join("chat_flows")
                    .join(format!("{}.json", record.id)),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(snapshot, record);
        drop(backend);
        let reopened = Backend::open(&directory, true);
        assert!(reopened
            .chats()
            .get(&record.id, &owner)
            .unwrap_err()
            .is::<ChatFlowCommitUnconfirmed>());
        assert!(reopened
            .chats()
            .append(&record.id, (&record).into(), &owner, "inbound", "uncertain")
            .is_err());
    }
}
