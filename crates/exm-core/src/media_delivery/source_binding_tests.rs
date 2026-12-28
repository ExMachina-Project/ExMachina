//! 仅编写的来源/动态授权边界回归；不运行外部平台、真实账号或模型。
use super::*;
use crate::types::{GroupMeta, GroupType, Session};
use serde_json::json;

fn input(rig: &Rig, request: &str) -> MediaDeliveryInput {
    MediaDeliveryInput {
        request_id: request.into(),
        task_id: "task-one".into(),
        path: rig.artifact.path.clone(),
        connector_id: "fixture".into(),
        account_ref: "account".into(),
        target_ref: "target".into(),
        action: MediaAction::Publish,
        caption: "local fixture".into(),
    }
}
fn changed(rig: &Rig, axis: &str) -> Session {
    let mut session = rig.session.clone();
    match axis {
        "partition" => { rig.store.set_session_memory_partition(&session.id, Some("private-P2")).unwrap(); return rig.store.get_session(&session.id).unwrap().unwrap(); }
        "created" => session.created_at.push_str("-replacement"),
        "group" => session.group_id = "replacement-group".into(),
        "archived" => session.archived_at = Some(crate::types::now_iso()),
        "snapshot" => session.group_snapshot = Some(serde_json::from_value::<GroupMeta>(json!({"id":session.group_id,"name":"replacement snapshot","createdAt":"replacement-generation"})).unwrap()),
        "type" => session.group_type = GroupType::Peer,
        "parent" => { session.parent_session = Some("different-parent".into()); session.parent_upto = Some(1); }
        "member" => session.parent_session = Some("different-parent".into()),
        "collaboration" => session.collaboration_id = Some("private-room".into()),
        "project" => {
            std::fs::create_dir_all(rig.root.join("other-project/.exmachina/outbox")).unwrap();
            std::fs::write(rig.root.join("other-project/.exmachina/outbox/result.txt"), b"isolated artifact").unwrap();
            session.workspace = Some(rig.root.join("other-project").canonicalize().unwrap().display().to_string());
        }
        _ => unreachable!(),
    }
    rig.store.insert_session(&session).unwrap();
    session
}

fn unobserved_aba(rig: &Rig, axis: &str) -> Session {
    // 中间态只经过Store写入，不调用任何媒体service/sources读面来预先invalidated。
    changed(rig, axis);
    rig.store.insert_session(&rig.session).unwrap();
    rig.store.get_session(&rig.session.id).unwrap().unwrap()
}

fn no_private_source(value: &serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            for (key, value) in object {
                assert!(
                    ![
                        "sourceGeneration",
                        "sourceBinding",
                        "sourceBindings",
                        "scope",
                        "domain",
                        "sourceCreatedAt",
                        "memoryPartition"
                    ]
                    .contains(&key.as_str()),
                    "公开媒体DTO不能出现内部来源字段: {key}"
                );
                no_private_source(value);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                no_private_source(value);
            }
        }
        _ => (),
    }
}

#[test]
fn fresh_current_session_cannot_approve_or_replay_a_proposal_from_another_complete_source() {
    for axis in [
        "partition",
        "created",
        "snapshot",
        "type",
        "parent",
        "member",
        "collaboration",
        "project",
    ] {
        for duplicate in [false, true] {
            let rig = Rig::new(true);
            let record = rig.propose();
            let before = serde_json::to_value(&record).unwrap();
            let current = changed(&rig, axis);
            let error = if duplicate {
                let artifact = inspect(
                    &current,
                    Some("task-one".into()),
                    &rig.artifact.path,
                    "file",
                )
                .unwrap()
                .0;
                rig.service
                    .propose(&current, artifact, input(&rig, "explicit-request"))
                    .unwrap_err()
            } else {
                rig.service
                    .decide(
                        &current,
                        &record.id,
                        record.revision,
                        &record.fingerprint,
                        "fresh-current-owner",
                        MediaDecision::Approve,
                    )
                    .unwrap_err()
            };
            assert_eq!(error.code, "not_found", "{axis} duplicate={duplicate}");
            assert_eq!(
                serde_json::to_value(rig.service.list(&rig.session.id).unwrap().remove(0)).unwrap(),
                before,
                "来源失效只锁住私有绑定，不能丢旧提案或重写决策证据"
            );
            assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
            assert!(rig.service.get_bound(&current, &record.id).is_err());
            let shown = rig.service.list_bound(&current);
            assert!(shown.is_err() || shown.unwrap().is_empty());
            assert!(rig.service.connector_directory(&current).is_empty());
        }
    }
}

#[tokio::test]
async fn unobserved_a_b_a_never_restores_old_head_proposal_reads_approval_dispatch_or_verification()
{
    for axis in ["partition", "snapshot"] {
        for entry in [
            "new_request",
            "same_task_begin",
            "duplicate",
            "approve",
            "get",
            "list",
            "status",
            "directory",
            "dispatch",
            "verify",
        ] {
            let rig = Rig::new(true);
            let mut record = rig.propose();
            if matches!(entry, "dispatch" | "verify") {
                record = rig.approve(&record);
            }
            if entry == "verify" {
                rig.owner.completion.store(false, Ordering::SeqCst);
                assert!(
                    rig.service
                        .dispatch(&rig.session, &record.id, record.revision)
                        .await
                        .unwrap_err()
                        .commit_unconfirmed
                );
                record = rig.service.list(&rig.session.id).unwrap().remove(0);
            }
            let before = serde_json::to_value(&record).unwrap();
            let original = crate::skill_selection::freeze_source(&rig.store, &rig.session).unwrap();
            let current = unobserved_aba(&rig, axis);
            let restored = crate::skill_selection::freeze_source(&rig.store, &current).unwrap();
            assert_eq!(original.domain, restored.domain);
            assert_eq!(original.source_created_at, restored.source_created_at);
            assert_ne!(
                original.source_generation, restored.source_generation,
                "{axis}: 原字段恢复也必须换代"
            );
            assert!(
                rig.store.check_channel_session(&rig.session).is_ok(),
                "单纯比较Session字段在ABA后仍会通过"
            );
            match entry {
                "new_request" => assert_eq!(
                    rig.service
                        .propose(
                            &current,
                            rig.artifact.clone(),
                            input(&rig, "new-request-old-head")
                        )
                        .unwrap_err()
                        .code,
                    "conflict"
                ),
                "same_task_begin" => {
                    rig.service.begin_task(&current.id, "task-one");
                    assert!(rig.service.status_bound(&current).unwrap()["taskId"].is_null());
                    assert!(rig
                        .service
                        .propose(
                            &current,
                            rig.artifact.clone(),
                            input(&rig, "new-request-old-head")
                        )
                        .is_err());
                }
                "duplicate" => assert!(rig
                    .service
                    .propose(
                        &current,
                        rig.artifact.clone(),
                        input(&rig, "explicit-request")
                    )
                    .is_err()),
                "approve" => assert!(rig
                    .service
                    .decide(
                        &current,
                        &record.id,
                        record.revision,
                        &record.fingerprint,
                        "owner",
                        MediaDecision::Approve
                    )
                    .is_err()),
                "get" => assert!(rig.service.get_bound(&current, &record.id).is_err()),
                "list" => assert!(rig.service.list_bound(&current).unwrap().is_empty()),
                "status" => {
                    assert!(rig.service.status_bound(&current).unwrap()["taskId"].is_null())
                }
                "directory" => assert!(rig.service.connector_directory(&current).is_empty()),
                "dispatch" => assert!(rig
                    .service
                    .dispatch(&current, &record.id, record.revision)
                    .await
                    .is_err()),
                "verify" => assert!(rig.service.verify(&current, &record.id).await.is_err()),
                _ => unreachable!(),
            }
            assert_eq!(
                serde_json::to_value(rig.service.list(&current.id).unwrap().remove(0)).unwrap(),
                before,
                "{entry}/{axis}: 原裁决和未知证据不删改"
            );
            assert_eq!(
                rig.connector.sends.load(Ordering::SeqCst),
                usize::from(entry == "verify")
            );
            assert_eq!(rig.connector.observations.load(Ordering::SeqCst), 0);
        }
    }
}

#[test]
fn all_other_source_axes_rotate_generation_without_a_media_observation_of_the_intermediate_state() {
    for axis in [
        "created",
        "group",
        "type",
        "parent",
        "member",
        "collaboration",
        "project",
        "archived",
    ] {
        let rig = Rig::new(true);
        let record = rig.propose();
        let original = crate::skill_selection::freeze_source(&rig.store, &rig.session).unwrap();
        let current = unobserved_aba(&rig, axis);
        let restored = crate::skill_selection::freeze_source(&rig.store, &current).unwrap();
        assert_eq!(original.domain, restored.domain);
        assert_ne!(
            original.source_generation, restored.source_generation,
            "{axis}"
        );
        assert!(
            rig.service
                .decide(
                    &current,
                    &record.id,
                    record.revision,
                    &record.fingerprint,
                    "owner",
                    MediaDecision::Approve
                )
                .is_err(),
            "{axis}"
        );
        assert_eq!(
            serde_json::to_value(rig.service.list(&current.id).unwrap().remove(0)).unwrap(),
            serde_json::to_value(record).unwrap()
        );
        assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn same_domain_metadata_keeps_the_nonce_and_does_not_kill_media_or_artifact_bindings() {
    let rig = Rig::new(true);
    let record = rig.propose();
    let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    sources::push_bound(
        &db,
        &rig.store,
        &rig.session,
        "file",
        &rig.artifact.path,
        "same-domain metadata",
    )
    .unwrap();
    let rows = sources::inventory_bound(&db, &rig.store, &rig.session).unwrap();
    let original = crate::skill_selection::freeze_source(&rig.store, &rig.session).unwrap();
    let mut metadata = rig.session.clone();
    metadata.title = "renamed without changing source".into();
    metadata.pinned = true;
    metadata.status = "metadata-only".into();
    metadata.updated_at.push_str("-metadata");
    rig.store.insert_session(&metadata).unwrap();
    assert_eq!(
        crate::skill_selection::freeze_source(&rig.store, &metadata).unwrap(),
        original
    );
    assert_eq!(
        serde_json::to_value(rig.service.get_bound(&metadata, &record.id).unwrap()).unwrap(),
        serde_json::to_value(&record).unwrap()
    );
    assert_eq!(rig.service.list_bound(&metadata).unwrap().len(), 1);
    assert_eq!(
        rig.service.status_bound(&metadata).unwrap()["taskId"],
        "task-one"
    );
    assert_eq!(rig.service.connector_directory(&metadata).len(), 1);
    assert_eq!(
        rig.service
            .propose(
                &metadata,
                rig.artifact.clone(),
                input(&rig, "explicit-request")
            )
            .unwrap()
            .id,
        record.id
    );
    assert_eq!(
        sources::inventory_bound(&db, &rig.store, &metadata).unwrap(),
        rows
    );
    let approved = rig
        .service
        .decide(
            &metadata,
            &record.id,
            record.revision,
            &record.fingerprint,
            "owner",
            MediaDecision::Approve,
        )
        .unwrap();
    let published = rig
        .service
        .dispatch(&metadata, &record.id, approved.revision)
        .await
        .unwrap();
    assert_eq!(published.state, MediaDeliveryState::Published);
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
    no_private_source(&serde_json::to_value(published).unwrap());
    no_private_source(&json!(rows));
}

#[tokio::test]
async fn approved_dispatch_and_unknown_verification_reject_fresh_snapshots_without_contacting_the_connector(
) {
    for verify in [false, true] {
        for axis in ["partition", "created", "snapshot", "project"] {
            let rig = Rig::new(true);
            let record = rig.approve(&rig.propose());
            if verify {
                rig.owner.completion.store(false, Ordering::SeqCst);
                assert!(
                    rig.service
                        .dispatch(&rig.session, &record.id, record.revision)
                        .await
                        .unwrap_err()
                        .commit_unconfirmed
                );
            }
            let old = rig.service.list(&rig.session.id).unwrap().remove(0);
            let before = serde_json::to_value(&old).unwrap();
            let current = changed(&rig, axis);
            let result = if verify {
                rig.service.verify(&current, &old.id).await
            } else {
                rig.service.dispatch(&current, &old.id, old.revision).await
            };
            assert!(result.is_err(), "verify={verify}, {axis}");
            assert_eq!(
                rig.connector.sends.load(Ordering::SeqCst),
                usize::from(verify)
            );
            assert_eq!(rig.connector.observations.load(Ordering::SeqCst), 0);
            assert_eq!(
                serde_json::to_value(rig.service.list(&rig.session.id).unwrap().remove(0)).unwrap(),
                before
            );
        }
    }
}

#[test]
fn old_task_head_is_not_resigned_for_a_new_source_even_for_a_new_request_id() {
    let rig = Rig::new(true);
    let current = changed(&rig, "partition");
    rig.service.begin_task(&current.id, "task-one");
    let error = rig
        .service
        .propose(
            &current,
            rig.artifact.clone(),
            input(&rig, "brand-new-request"),
        )
        .unwrap_err();
    assert_eq!(error.code, "conflict");
    assert!(rig.service.list(&rig.session.id).unwrap().is_empty());
    assert!(rig.service.status_bound(&current).unwrap()["taskId"].is_null());
    rig.service.begin_task(&current.id, "task-two");
    let artifact = inspect(
        &current,
        Some("task-two".into()),
        &rig.artifact.path,
        "file",
    )
    .unwrap()
    .0;
    let mut request = input(&rig, "explicit-new-task");
    request.task_id = "task-two".into();
    assert!(
        rig.service.propose(&current, artifact, request).is_ok(),
        "新的可信任务可取得独立head，不复活旧任务"
    );
}

#[test]
fn duplicate_binding_and_old_task_head_are_checked_before_reading_new_domain_material() {
    for duplicate in [false, true] {
        let rig = Rig::new(true);
        if duplicate {
            rig.propose();
        }
        let current = changed(&rig, "partition");
        std::fs::remove_file(rig.root.join("workspace/.exmachina/outbox/result.txt")).unwrap();
        let error = rig
            .service
            .propose(
                &current,
                rig.artifact.clone(),
                input(&rig, "explicit-request"),
            )
            .unwrap_err();
        assert_eq!(
            error.code,
            if duplicate { "not_found" } else { "conflict" },
            "不先尝试读取已不可用的文件"
        );
        assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn a_new_task_in_a_rebound_source_keeps_original_decision_evidence_and_starts_unconfirmed() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    let before = serde_json::to_value(&approved).unwrap();
    let current = changed(&rig, "partition");
    rig.service.begin_task(&current.id, "task-two");
    let artifact = inspect(
        &current,
        Some("task-two".into()),
        &rig.artifact.path,
        "file",
    )
    .unwrap()
    .0;
    let mut request = input(&rig, "new-source-new-task");
    request.task_id = "task-two".into();
    let proposed = rig.service.propose(&current, artifact, request).unwrap();
    assert_eq!(proposed.state, MediaDeliveryState::AwaitingUserConfirmation);
    assert!(proposed.decision.is_none());
    let old = rig
        .service
        .list(&current.id)
        .unwrap()
        .into_iter()
        .find(|record| record.id == approved.id)
        .unwrap();
    assert_eq!(
        serde_json::to_value(old).unwrap(),
        before,
        "新来源不得清掉旧来源的原确认或改写历史状态"
    );
    let shown = rig.service.list_bound(&current).unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].id, proposed.id);
    assert!(
        rig.service.connector_directory(&current).is_empty(),
        "新任务不继承原私域账号和目标目录"
    );
    let durable = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
    let store = Arc::new(crate::store::Store::open(rig.root.join("inert-history-reopen")).unwrap());
    store.insert_session(&current).unwrap();
    let owner = store
        .acquire_service_owner(crate::store::ServiceOwner::MediaDelivery)
        .unwrap();
    owner
        .replace("state.json", &durable, 8 * 1024 * 1024)
        .unwrap();
    drop(owner);
    let reopened = MediaDeliveryService::open(store);
    let history = reopened
        .list(&current.id)
        .unwrap()
        .into_iter()
        .find(|record| record.id == approved.id)
        .unwrap();
    assert_eq!(
        serde_json::to_value(history).unwrap(),
        before,
        "重开同样不能抹除已失效来源的历史确认"
    );
}

#[test]
fn observed_a_b_a_rebinding_does_not_resurrect_old_decisions_and_private_binding_stays_off_the_dto()
{
    let rig = Rig::new(true);
    let record = rig.propose();
    let scope = crate::skill_selection::freeze_source(&rig.store, &rig.session).unwrap();
    assert_eq!(
        record.fingerprint,
        digest(
            &serde_json::to_vec(&(
                &record.artifact,
                &input(&rig, "explicit-request"),
                record.connector_revision,
                &record.connector_fingerprint,
                &scope
            ))
            .unwrap()
        ),
        "用户确认指纹必须包含创建时完整来源"
    );
    let public = serde_json::to_value(&record).unwrap();
    no_private_source(&public);
    let current = changed(&rig, "partition");
    assert!(rig.service.list_bound(&current).unwrap().is_empty());
    rig.store.insert_session(&rig.session).unwrap();
    assert!(rig
        .service
        .decide(
            &rig.session,
            &record.id,
            record.revision,
            &record.fingerprint,
            "owner",
            MediaDecision::Approve
        )
        .is_err());
    assert!(rig.service.list_bound(&rig.session).unwrap().is_empty());
    let durable = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
    assert_eq!(durable["sourceBindings"][&record.id]["invalidated"], true);
    assert_eq!(
        durable["sourceBindings"][&record.id]["scope"]["sourceCreatedAt"],
        rig.session.created_at
    );
    assert!(durable["sourceBindings"][&record.id]["scope"]["domain"]
        .as_str()
        .is_some_and(|value| value.len() == 64));
    assert_eq!(
        durable["sourceBindings"][&record.id]["scope"]["sourceGeneration"].as_str(),
        scope.source_generation.as_deref()
    );
    assert_eq!(
        serde_json::to_value(rig.service.list(&rig.session.id).unwrap().remove(0)).unwrap(),
        public
    );
    let store = Arc::new(crate::store::Store::open(rig.root.join("observed-reopen")).unwrap());
    store.insert_session(&rig.session).unwrap();
    let owner = store
        .acquire_service_owner(crate::store::ServiceOwner::MediaDelivery)
        .unwrap();
    owner
        .replace("state.json", &durable, 8 * 1024 * 1024)
        .unwrap();
    drop(owner);
    let reopened = MediaDeliveryService::open(store);
    assert!(
        reopened.list_bound(&rig.session).unwrap().is_empty(),
        "重开和恢复原字段也不能清除耐久失效标记"
    );
    assert_eq!(reopened.list(&rig.session.id).unwrap().len(), 1);
}

#[tokio::test]
async fn legacy_records_without_frozen_source_remain_history_only_without_automatic_migration() {
    let rig = Rig::new(true);
    let record = rig.approve(&rig.propose());
    let mut document = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
    document.as_object_mut().unwrap().remove("sourceBindings");
    document["heads"][&rig.session.id]
        .as_object_mut()
        .unwrap()
        .remove("source");
    let request = input(&rig, "explicit-request");
    let legacy_fingerprint = digest(
        &serde_json::to_vec(&(
            &record.artifact,
            &request,
            record.connector_revision,
            &record.connector_fingerprint,
        ))
        .unwrap(),
    );
    document["records"][&record.id]["fingerprint"] = json!(legacy_fingerprint);
    document["records"][&record.id]["decision"]["fingerprint"] = json!(legacy_fingerprint);
    let store = Arc::new(crate::store::Store::open(rig.root.join("legacy-copy")).unwrap());
    store.insert_session(&rig.session).unwrap();
    let owner = store
        .acquire_service_owner(crate::store::ServiceOwner::MediaDelivery)
        .unwrap();
    owner
        .replace("state.json", &document, 8 * 1024 * 1024)
        .unwrap();
    drop(owner);
    let service = Arc::new(MediaDeliveryService::open(store.clone()));
    let before = std::fs::read(rig.root.join("legacy-copy/media_delivery/state.json")).unwrap();
    let old = service.list(&rig.session.id).unwrap().remove(0);
    assert_eq!(old.fingerprint, legacy_fingerprint);
    assert_eq!(old.state, MediaDeliveryState::Approved);
    assert!(
        old.decision.is_some(),
        "旧确认只留历史，不在重开时抹除，也不授予执行权"
    );
    service.begin_task(&rig.session.id, "task-one");
    assert!(service.get_bound(&rig.session, &record.id).is_err());
    assert!(service.list_bound(&rig.session).unwrap().is_empty());
    assert!(service
        .decide(
            &rig.session,
            &record.id,
            old.revision,
            &old.fingerprint,
            "owner",
            MediaDecision::Approve
        )
        .is_err());
    assert!(service
        .dispatch(&rig.session, &record.id, old.revision)
        .await
        .is_err());
    assert!(service.verify(&rig.session, &record.id).await.is_err());
    assert!(service
        .propose(
            &rig.session,
            rig.artifact.clone(),
            input(&rig, "explicit-request")
        )
        .is_err());
    assert_eq!(
        std::fs::read(rig.root.join("legacy-copy/media_delivery/state.json")).unwrap(),
        before
    );
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn old_frozen_bindings_without_generation_remain_raw_history_and_are_never_resigned() {
    let rig = Rig::new(true);
    let record = rig.approve(&rig.propose());
    let mut scope = crate::skill_selection::freeze_source(&rig.store, &rig.session).unwrap();
    scope.source_generation = None;
    let mut document = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
    document["sourceBindings"][&record.id]["scope"] = serde_json::to_value(&scope).unwrap();
    document["heads"][&rig.session.id]["source"]["scope"] = serde_json::to_value(&scope).unwrap();
    let fingerprint = digest(
        &serde_json::to_vec(&(
            &record.artifact,
            &input(&rig, "explicit-request"),
            record.connector_revision,
            &record.connector_fingerprint,
            &scope,
        ))
        .unwrap(),
    );
    document["records"][&record.id]["fingerprint"] = json!(fingerprint);
    document["records"][&record.id]["decision"]["fingerprint"] = json!(fingerprint);
    let root = rig.root.join("legacy-generation");
    let store = Arc::new(crate::store::Store::open(&root).unwrap());
    store.insert_session(&rig.session).unwrap();
    let owner = store
        .acquire_service_owner(crate::store::ServiceOwner::MediaDelivery)
        .unwrap();
    owner
        .replace("state.json", &document, 8 * 1024 * 1024)
        .unwrap();
    drop(owner);
    let service = Arc::new(MediaDeliveryService::open(store.clone()));
    service
        .register_connector(rig.connector.clone(), rig.owner.clone())
        .unwrap();
    let before = std::fs::read(root.join("media_delivery/state.json")).unwrap();
    let history = service.list(&rig.session.id).unwrap().remove(0);
    assert_eq!(history.state, MediaDeliveryState::Approved);
    assert!(history.decision.is_some());
    assert_eq!(history.fingerprint, fingerprint);
    service.begin_task(&rig.session.id, "task-one");
    assert!(service.status_bound(&rig.session).unwrap()["taskId"].is_null());
    assert!(service.get_bound(&rig.session, &record.id).is_err());
    assert!(service.list_bound(&rig.session).unwrap().is_empty());
    assert!(service
        .decide(
            &rig.session,
            &record.id,
            history.revision,
            &history.fingerprint,
            "owner",
            MediaDecision::Approve
        )
        .is_err());
    assert!(service
        .propose(
            &rig.session,
            rig.artifact.clone(),
            input(&rig, "explicit-request")
        )
        .is_err());
    assert!(service
        .dispatch(&rig.session, &record.id, history.revision)
        .await
        .is_err());
    assert!(service.verify(&rig.session, &record.id).await.is_err());
    assert_eq!(
        std::fs::read(root.join("media_delivery/state.json")).unwrap(),
        before,
        "旧无generation绑定不能被读面改写或补签"
    );
    assert_eq!(
        serde_json::to_value(service.list(&rig.session.id).unwrap().remove(0)).unwrap(),
        serde_json::to_value(history).unwrap()
    );
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
    assert_eq!(rig.connector.observations.load(Ordering::SeqCst), 0);
}

#[test]
fn malformed_generation_is_rejected_even_with_an_internally_matching_proposal_fingerprint() {
    let rig = Rig::new(true);
    let record = rig.approve(&rig.propose());
    for (index, malformed) in ["bad".into(), "a".repeat(63), "A".repeat(64)]
        .into_iter()
        .enumerate()
    {
        let mut scope = crate::skill_selection::freeze_source(&rig.store, &rig.session).unwrap();
        scope.source_generation = Some(malformed);
        let mut document = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
        document["sourceBindings"][&record.id]["scope"] = serde_json::to_value(&scope).unwrap();
        document["heads"][&rig.session.id]["source"]["scope"] =
            serde_json::to_value(&scope).unwrap();
        let fingerprint = digest(
            &serde_json::to_vec(&(
                &record.artifact,
                &input(&rig, "explicit-request"),
                record.connector_revision,
                &record.connector_fingerprint,
                &scope,
            ))
            .unwrap(),
        );
        document["records"][&record.id]["fingerprint"] = json!(fingerprint);
        document["records"][&record.id]["decision"]["fingerprint"] = json!(fingerprint);
        let root = rig.root.join(format!("bad-generation-{index}"));
        let store = Arc::new(crate::store::Store::open(&root).unwrap());
        store.insert_session(&rig.session).unwrap();
        let owner = store
            .acquire_service_owner(crate::store::ServiceOwner::MediaDelivery)
            .unwrap();
        owner
            .replace("state.json", &document, 8 * 1024 * 1024)
            .unwrap();
        drop(owner);
        let before = std::fs::read(root.join("media_delivery/state.json")).unwrap();
        let service = MediaDeliveryService::open(store);
        assert!(
            service.list(&rig.session.id).is_err(),
            "结构损坏不能当作可读旧格式"
        );
        assert!(service.list_bound(&rig.session).is_err());
        assert!(service.get_bound(&rig.session, &record.id).is_err());
        assert_eq!(
            std::fs::read(root.join("media_delivery/state.json")).unwrap(),
            before
        );
    }
}

#[test]
fn entry_generation_is_not_renewed_after_a_b_a_in_connector_directory_or_final_mutation_delivery() {
    let rig = Rig::new(true);
    let store = rig.store.clone();
    let original = rig.session.clone();
    *rig.connector.on_descriptor.lock() = Some(Box::new(move || {
        store
            .set_session_memory_partition(&original.id, Some("directory-window-B"))
            .unwrap();
        store.insert_session(&original).unwrap();
    }));
    assert!(
        rig.service.connector_directory(&rig.session).is_empty(),
        "入口为A1，descriptor期间A->B->A2后不能交付旧账号目标"
    );
    for decide in [false, true] {
        let rig = Rig::new(true);
        let record = decide.then(|| rig.propose());
        let changed = AtomicBool::new(false);
        let current = || -> Result<(), MediaError> {
            let durable = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
            let committed = if let Some(record) = &record {
                !durable["records"][&record.id]["decision"].is_null()
            } else {
                durable["records"]
                    .as_object()
                    .is_some_and(|records| !records.is_empty())
            };
            if committed && !changed.swap(true, Ordering::SeqCst) {
                rig.store
                    .set_session_memory_partition(&rig.session.id, Some("post-commit-B"))
                    .unwrap();
                rig.store.insert_session(&rig.session).unwrap();
            }
            Ok(())
        };
        let error = if let Some(record) = &record {
            rig.service
                .decide_checked(
                    &rig.session,
                    &record.id,
                    record.revision,
                    &record.fingerprint,
                    "owner",
                    MediaDecision::Approve,
                    &current,
                )
                .unwrap_err()
        } else {
            rig.service
                .propose_checked(
                    &rig.session,
                    rig.artifact.clone(),
                    input(&rig, "explicit-request"),
                    &current,
                )
                .unwrap_err()
        };
        assert!(changed.load(Ordering::SeqCst));
        assert!(error.delivery_unconfirmed);
        assert!(!error.commit_unconfirmed);
        let history = rig.service.list(&rig.session.id).unwrap().remove(0);
        assert_eq!(
            history.state,
            if decide {
                MediaDeliveryState::Approved
            } else {
                MediaDeliveryState::AwaitingUserConfirmation
            }
        );
        assert_eq!(history.decision.is_some(), decide);
        assert_eq!(history.attempts, 0);
        assert!(rig.service.get_bound(&rig.session, &history.id).is_err());
        assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn precommit_a_b_a_is_rejected_with_the_original_scope_without_recording_a_new_proposal_or_decision(
) {
    for decide in [false, true] {
        let rig = Rig::new(true);
        let record = decide.then(|| rig.propose());
        let checks = AtomicUsize::new(0);
        let before = serde_json::to_value(rig.service.list(&rig.session.id).unwrap()).unwrap();
        let current = || -> Result<(), MediaError> {
            if checks.fetch_add(1, Ordering::SeqCst) == (if decide { 1 } else { 3 }) {
                rig.store
                    .set_session_memory_partition(&rig.session.id, Some("precommit-window-B"))
                    .unwrap();
                rig.store.insert_session(&rig.session).unwrap();
            }
            Ok(())
        };
        let error = if let Some(record) = &record {
            rig.service
                .decide_checked(
                    &rig.session,
                    &record.id,
                    record.revision,
                    &record.fingerprint,
                    "owner",
                    MediaDecision::Approve,
                    &current,
                )
                .unwrap_err()
        } else {
            rig.service
                .propose_checked(
                    &rig.session,
                    rig.artifact.clone(),
                    input(&rig, "explicit-request"),
                    &current,
                )
                .unwrap_err()
        };
        assert_eq!(error.code, "not_found");
        assert!(!error.commit_unconfirmed);
        assert!(!error.delivery_unconfirmed);
        assert_eq!(
            serde_json::to_value(rig.service.list(&rig.session.id).unwrap()).unwrap(),
            before
        );
    }
}

#[tokio::test]
async fn old_default_callback_wrappers_do_not_handoff_after_a_b_a_during_connector_preparation() {
    for verify in [false, true] {
        let rig = Rig::new(true);
        let record = rig.approve(&rig.propose());
        if verify {
            rig.owner.completion.store(false, Ordering::SeqCst);
            assert!(
                rig.service
                    .dispatch(&rig.session, &record.id, record.revision)
                    .await
                    .unwrap_err()
                    .commit_unconfirmed
            );
        }
        let before = serde_json::to_value(rig.service.list(&rig.session.id).unwrap()).unwrap();
        let store = rig.store.clone();
        let original = rig.session.clone();
        *rig.connector.on_descriptor.lock() = Some(Box::new(move || {
            store
                .set_session_memory_partition(&original.id, Some("connector-preparation-B"))
                .unwrap();
            store.insert_session(&original).unwrap();
        }));
        let result = if verify {
            rig.service.verify(&rig.session, &record.id).await
        } else {
            rig.service
                .dispatch(&rig.session, &record.id, record.revision)
                .await
        };
        assert!(result.is_err());
        assert_eq!(
            serde_json::to_value(rig.service.list(&rig.session.id).unwrap()).unwrap(),
            before
        );
        assert_eq!(
            rig.connector.sends.load(Ordering::SeqCst),
            usize::from(verify)
        );
        assert_eq!(rig.connector.observations.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn checked_proposal_and_decision_recheck_after_preparation_without_mutating_when_current_grant_is_lost(
) {
    let rig = Rig::new(true);
    let checks = AtomicUsize::new(0);
    let current = || {
        if checks.fetch_add(1, Ordering::SeqCst) < 3 {
            Ok(())
        } else {
            Err(MediaError::new("forbidden", "fixture current grant lost"))
        }
    };
    let before = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
    assert_eq!(
        rig.service
            .propose_checked(
                &rig.session,
                rig.artifact.clone(),
                input(&rig, "explicit-request"),
                &current
            )
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(
        serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap(),
        before
    );
    let record = rig.propose();
    let checks = AtomicUsize::new(0);
    let current = || {
        if checks.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(())
        } else {
            Err(MediaError::new("forbidden", "fixture current grant lost"))
        }
    };
    assert_eq!(
        rig.service
            .decide_checked(
                &rig.session,
                &record.id,
                record.revision,
                &record.fingerprint,
                "owner",
                MediaDecision::Approve,
                &current
            )
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert!(rig.service.list(&rig.session.id).unwrap()[0]
        .decision
        .is_none());
}

#[tokio::test]
async fn current_grant_lost_after_the_send_marker_keeps_unknown_without_sending_or_refunding() {
    let rig = Rig::new(true);
    let record = rig.approve(&rig.propose());
    let current = || {
        let durable = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
        if durable["records"][&record.id]["attempts"] == 1 {
            Err(MediaError::new("forbidden", "fixture pre-send loss"))
        } else {
            Ok(())
        }
    };
    let error = rig
        .service
        .dispatch_guarded_audited_until(
            &rig.session,
            &record.id,
            record.revision,
            tokio::time::Instant::now() + Duration::from_secs(3),
            |_| Ok(()),
            |_| Ok(()),
            &current,
        )
        .await
        .unwrap_err();
    assert!(error.commit_unconfirmed);
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
    let stored = rig.service.list(&rig.session.id).unwrap().remove(0);
    assert_eq!(stored.attempts, 1);
    assert_eq!(stored.state, MediaDeliveryState::NeedsVerification);
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn current_grant_is_rechecked_before_blocked_commit_and_observation_handoff() {
    for verify in [false, true] {
        let rig = Rig::new(verify);
        let record = rig.approve(&rig.propose());
        if verify {
            rig.owner.completion.store(false, Ordering::SeqCst);
            assert!(
                rig.service
                    .dispatch(&rig.session, &record.id, record.revision)
                    .await
                    .unwrap_err()
                    .commit_unconfirmed
            );
        }
        let before = serde_json::to_value(rig.service.list(&rig.session.id).unwrap()).unwrap();
        let checks = AtomicUsize::new(0);
        let current = || {
            if checks.fetch_add(1, Ordering::SeqCst) < 4 {
                Ok(())
            } else {
                Err(MediaError::new(
                    "forbidden",
                    "fixture preparation grant lost",
                ))
            }
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let result = if verify {
            rig.service
                .verify_guarded_audited_until(
                    &rig.session,
                    &record.id,
                    deadline,
                    |_| Ok(()),
                    |_| Ok(()),
                    &current,
                )
                .await
        } else {
            rig.service
                .dispatch_guarded_audited_until(
                    &rig.session,
                    &record.id,
                    record.revision,
                    deadline,
                    |_| Ok(()),
                    |_| Ok(()),
                    &current,
                )
                .await
        };
        assert_eq!(result.unwrap_err().code, "forbidden");
        assert_eq!(
            serde_json::to_value(rig.service.list(&rig.session.id).unwrap()).unwrap(),
            before
        );
        assert_eq!(
            rig.connector.sends.load(Ordering::SeqCst),
            usize::from(verify)
        );
        assert_eq!(rig.connector.observations.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn caller_revocation_after_a_real_receipt_does_not_reverse_published_facts_or_discard_audit()
{
    for verify in [false, true] {
        let rig = Rig::new(true);
        let record = rig.approve(&rig.propose());
        if verify {
            rig.owner.completion.store(false, Ordering::SeqCst);
            assert!(
                rig.service
                    .dispatch(&rig.session, &record.id, record.revision)
                    .await
                    .unwrap_err()
                    .commit_unconfirmed
            );
            rig.owner.completion.store(true, Ordering::SeqCst);
        }
        let allowed = Arc::new(AtomicBool::new(true));
        let revoke = allowed.clone();
        *rig.connector.before_return.lock() =
            Some(Box::new(move || revoke.store(false, Ordering::SeqCst)));
        let current = || {
            if allowed.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(MediaError::new(
                    "forbidden",
                    "fixture caller revoked after effect",
                ))
            }
        };
        let audits = AtomicUsize::new(0);
        let audit = |_: &MediaDeliveryRecord| -> Result<(), MediaError> {
            audits.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let published = if verify {
            rig.service
                .verify_guarded_audited_until(
                    &rig.session,
                    &record.id,
                    deadline,
                    audit,
                    |_| Ok(()),
                    &current,
                )
                .await
                .unwrap()
        } else {
            rig.service
                .dispatch_guarded_audited_until(
                    &rig.session,
                    &record.id,
                    record.revision,
                    deadline,
                    audit,
                    |_| Ok(()),
                    &current,
                )
                .await
                .unwrap()
        };
        assert_eq!(published.state, MediaDeliveryState::Published);
        assert!(published.receipt.is_some());
        assert_eq!(audits.load(Ordering::SeqCst), 1);
        assert!(!allowed.load(Ordering::SeqCst));
        assert_eq!(
            rig.service.list(&rig.session.id).unwrap()[0].state,
            MediaDeliveryState::Published
        );
        assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
        assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
    }
    // management最后交付复核独立返回delivery_unconfirmed，不借当前闭包反转真实事实。
}

#[tokio::test]
async fn source_rebound_during_dispatch_or_observation_preserves_the_exact_receipt_but_cannot_publish_or_settle(
) {
    for verify in [false, true] {
        for restore in [false, true] {
            let rig = Rig::new(true);
            let record = rig.approve(&rig.propose());
            if verify {
                rig.owner.completion.store(false, Ordering::SeqCst);
                assert!(
                    rig.service
                        .dispatch(&rig.session, &record.id, record.revision)
                        .await
                        .unwrap_err()
                        .commit_unconfirmed
                );
                rig.owner.completion.store(true, Ordering::SeqCst);
            }
            let store = rig.store.clone();
            let session = rig.session.clone();
            *rig.connector.before_return.lock() = Some(Box::new(move || {
                store
                    .set_session_memory_partition(&session.id, Some("after-send-P2"))
                    .unwrap();
                if restore {
                    store.insert_session(&session).unwrap();
                }
            }));
            let result = if verify {
                rig.service.verify(&rig.session, &record.id).await
            } else {
                rig.service
                    .dispatch(&rig.session, &record.id, record.revision)
                    .await
            };
            assert!(result.unwrap_err().commit_unconfirmed);
            let history = rig.service.list(&rig.session.id).unwrap().remove(0);
            assert_eq!(history.receipt, Some(Connector::receipt(&record)));
            assert_eq!(history.state, MediaDeliveryState::NeedsVerification);
            assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 0);
            let fresh = rig.store.get_session(&rig.session.id).unwrap().unwrap();
            assert!(rig.service.list_bound(&fresh).unwrap().is_empty());
            assert!(rig.service.verify(&fresh, &record.id).await.is_err());
            assert_eq!(
                rig.connector.observations.load(Ordering::SeqCst),
                usize::from(verify)
            );
        }
    }
}

#[tokio::test]
async fn a_b_a_hides_a_published_record_without_reversing_its_real_completion_or_receipt() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    let published = rig
        .service
        .dispatch(&rig.session, &approved.id, approved.revision)
        .await
        .unwrap();
    let before = serde_json::to_value(&published).unwrap();
    let current = unobserved_aba(&rig, "partition");
    assert!(rig.service.get_bound(&current, &published.id).is_err());
    assert!(rig.service.list_bound(&current).unwrap().is_empty());
    assert_eq!(
        serde_json::to_value(rig.service.list(&current.id).unwrap().remove(0)).unwrap(),
        before
    );
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
}

#[test]
fn bound_artifact_inventory_hides_cross_project_metadata_and_never_resigns_legacy_rows() {
    let rig = Rig::new(true);
    let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    sources::push_bound(
        &db,
        &rig.store,
        &rig.session,
        "file",
        &rig.artifact.path,
        "original-private-caption",
    )
    .unwrap();
    let first = sources::inventory_bound(&db, &rig.store, &rig.session).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(sources::drain(&db, &rig.session.id).unwrap(), first);
    let reopened = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    assert_eq!(
        sources::inventory_bound(&reopened, &rig.store, &rig.session).unwrap(),
        first,
        "排空及重开不丢私有来源"
    );
    no_private_source(&json!(first));
    let raw = sources::inventory(&db, &rig.session.id).unwrap();
    let current = changed(&rig, "project");
    assert!(sources::inventory_bound(&db, &rig.store, &current)
        .unwrap()
        .is_empty());
    assert_eq!(
        sources::inventory(&db, &rig.session.id).unwrap(),
        raw,
        "不删除旧原文来源和路径证据"
    );
    rig.store.insert_session(&rig.session).unwrap();
    assert!(sources::inventory_bound(&db, &rig.store, &rig.session)
        .unwrap()
        .is_empty());
    db.append_line_durable("session_outbox", &rig.session.id, &json!({"path":"legacy-private.txt","kind":"file","sourceSession":rig.session.id,"caption":"legacy secret caption"})).unwrap();
    assert!(
        sources::inventory_bound(&db, &rig.store, &rig.session)
            .unwrap()
            .is_empty(),
        "旧无绑定路径不能变成当前可预览材料"
    );
    assert!(sources::inventory(&db, &rig.session.id)
        .unwrap()
        .iter()
        .any(|row| row["path"] == "legacy-private.txt"));
}

#[test]
fn unobserved_a_b_a_hides_old_outbox_nonce_without_rewriting_source_rows_or_material_bytes() {
    let rig = Rig::new(true);
    let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    sources::push_bound(
        &db,
        &rig.store,
        &rig.session,
        "file",
        &rig.artifact.path,
        "original-generation-caption",
    )
    .unwrap();
    let original = crate::skill_selection::freeze_source(&rig.store, &rig.session).unwrap();
    let rows = sources::inventory(&db, &rig.session.id).unwrap();
    let queue = std::path::PathBuf::from(rig.store.root())
        .join("session_outbox")
        .join(format!("{}.jsonl", rig.session.id));
    let queue_bytes = std::fs::read(&queue).unwrap();
    let media = rig.root.join("workspace").join(&rig.artifact.path);
    let media_bytes = std::fs::read(&media).unwrap();
    let current = unobserved_aba(&rig, "partition");
    assert_ne!(
        crate::skill_selection::freeze_source(&rig.store, &current)
            .unwrap()
            .source_generation,
        original.source_generation
    );
    assert!(sources::inventory_bound(&db, &rig.store, &current)
        .unwrap()
        .is_empty());
    assert_eq!(sources::inventory(&db, &rig.session.id).unwrap(), rows);
    assert_eq!(std::fs::read(&queue).unwrap(), queue_bytes);
    assert_eq!(std::fs::read(&media).unwrap(), media_bytes);
    let frozen: serde_json::Value = db
        .get_bounded("session_media_bindings", &rig.session.id, 4 * 1024 * 1024)
        .unwrap()
        .unwrap();
    let binding = frozen["bindings"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert_eq!(
        binding["scope"]["sourceGeneration"].as_str(),
        original.source_generation.as_deref()
    );
    assert_eq!(binding["invalidated"], true);
    let reopened = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    assert!(sources::inventory_bound(&reopened, &rig.store, &current)
        .unwrap()
        .is_empty());
    no_private_source(&json!(rows));
}

#[test]
fn legacy_and_malformed_outbox_generations_never_gain_current_binding_or_rewrite_history() {
    let rig = Rig::new(true);
    let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    sources::push_bound(
        &db,
        &rig.store,
        &rig.session,
        "file",
        &rig.artifact.path,
        "legacy evidence",
    )
    .unwrap();
    let original: serde_json::Value = db
        .get_bounded("session_media_bindings", &rig.session.id, 4 * 1024 * 1024)
        .unwrap()
        .unwrap();
    let rows = sources::inventory(&db, &rig.session.id).unwrap();
    let path = std::path::PathBuf::from(rig.store.root())
        .join("session_media_bindings")
        .join(format!("{}.json", rig.session.id));
    for generation in [None, Some("bad".into()), Some("A".repeat(64))] {
        let mut frozen = original.clone();
        for binding in frozen["bindings"].as_object_mut().unwrap().values_mut() {
            if let Some(generation) = &generation {
                binding["scope"]["sourceGeneration"] = json!(generation);
            } else {
                binding["scope"]
                    .as_object_mut()
                    .unwrap()
                    .remove("sourceGeneration");
            }
        }
        db.put_durable("session_media_bindings", &rig.session.id, &frozen)
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let result = sources::inventory_bound(&db, &rig.store, &rig.session);
        if generation.is_none() {
            assert!(result.unwrap().is_empty(), "缺代际旧行只供内部历史");
        } else {
            assert!(result.is_err(), "坏代际拒绝整本读取");
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "读面不能改写或给缺generation的旧绑定补签"
        );
        assert_eq!(sources::inventory(&db, &rig.session.id).unwrap(), rows);
    }
}

#[test]
fn child_artifact_registration_preserves_its_own_evidence_without_root_read_or_transfer_authority()
{
    for axis in ["member", "collaboration"] {
        let rig = Rig::new(true);
        let current = changed(&rig, axis);
        let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
        sources::push_bound(
            &db,
            &rig.store,
            &current,
            "file",
            &rig.artifact.path,
            "child evidence only",
        )
        .unwrap();
        assert_eq!(sources::inventory(&db, &current.id).unwrap().len(), 1);
        assert!(
            sources::inventory_bound(&db, &rig.store, &current).is_err(),
            "登记自身来源不是原会话材料的读取或移交授权"
        );
        assert!(rig.service.list_bound(&current).is_err());
    }
}
