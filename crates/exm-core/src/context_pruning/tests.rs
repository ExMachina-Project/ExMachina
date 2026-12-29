//! 纯投影、宿主回执和隔离持久状态夹具，真实模型及最终请求另行验证。
use super::model::*;
use super::now_ms;
use super::*;
use crate::{
    config::{ContextPruningLimits, ExperimentsConfig},
    execution_actions::{ActionEffect, ActionGuard},
    provider::{ChatMessage as Wire, ToolCall},
    store::Store,
    types::*,
};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{Arc, Barrier},
};

struct Rig {
    root: PathBuf,
    store: Arc<Store>,
    session: Session,
}
impl Rig {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("exm-pruning-fixture-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let store = Arc::new(Store::open(root.join("store")).unwrap());
        let session = store
            .create_session("isolated pruning fixture", "fixture")
            .unwrap();
        Self {
            root,
            store,
            session,
        }
    }
    fn service(&self) -> ProjectionStore {
        ProjectionStore::open(&self.store).unwrap()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn duplicate_catalog(session: &str) -> Catalog {
    let repeated = "Repeated readonly observation with exact replacement. ".repeat(220);
    let mut messages = vec![
        Wire::user(format!(
            "Never publish or spend without authorization. {}",
            "API contract remains valid. ".repeat(1200)
        )),
        Wire::assistant(repeated.clone()),
    ];
    messages
        .extend((0..20).map(|index| Wire::assistant(format!("Distinct retained text {index}"))));
    messages.push(Wire::assistant(repeated));
    Catalog::wire(session, "fixture-execution", &messages).unwrap()
}
fn proposal(fragment: &Fragment, action: ProjectionAction) -> Proposal {
    Proposal {
        fragment_id: fragment.info.fragment_id.clone(),
        source_version: fragment.info.source_version.clone(),
        reason: "host-proven duplicate, replacement kept".into(),
        action,
    }
}
fn candidate(catalog: &Catalog) -> &Fragment {
    catalog
        .fragments
        .iter()
        .find(|fragment| fragment.info.protection.is_empty())
        .unwrap()
}

#[test]
fn default_off_and_pruning_policy_conflicts_are_rejected() {
    let legacy: ExperimentsConfig = serde_json::from_value(json!({})).unwrap();
    assert!(!legacy.context_pruning);
    assert!(legacy.validate_context_policy().is_ok());
    for value in [
        json!({"contextPruning":true,"dynamicCompaction":true}),
        json!({"contextPruning":true,"slidingContextWindow":true}),
    ] {
        assert!(serde_json::from_value::<ExperimentsConfig>(value)
            .unwrap()
            .validate_context_policy()
            .is_err());
    }
    let partial: ContextPruningLimits = serde_json::from_value(json!({"maxCalls":1})).unwrap();
    assert_eq!(partial.max_calls, 1);
    assert_eq!(partial.max_candidates, 32);
    let mut invalid = partial;
    invalid.max_calls = 3;
    assert!(invalid.validate().is_err());
}

#[test]
fn more_than_five_hundred_messages_keep_source_identity_order_and_long_originals() {
    let rig = Rig::new();
    for index in 0..620 {
        rig.store
            .add_message(
                &rig.session.id,
                MessageRole::User,
                None,
                vec![Statement::new(
                    SpeechTag::要求,
                    format!(
                        "requirement-{index}: {}",
                        "Do not truncate this contract. ".repeat(40)
                    ),
                )],
            )
            .unwrap();
    }
    let rows = rig.store.list_messages(&rig.session.id, 0).unwrap();
    let full = Catalog::history(&rig.session.id, &rows, None).unwrap();
    let tail = Catalog::history(&rig.session.id, &rows[120..], None).unwrap();
    assert_eq!(
        full.fragments[120].info.fragment_id,
        tail.fragments[0].info.fragment_id
    );
    assert_eq!(
        full.fragments[120].info.source_version,
        tail.fragments[0].info.source_version
    );
    let projected = full
        .project(&ProjectionState::empty(&rig.session.id))
        .unwrap();
    assert_eq!(projected.messages.len(), 620);
    assert!(projected.messages[0].content.len() > 400);
    assert!(projected.messages[0].content.starts_with("requirement-0:"));
    for (message, source) in projected.messages.iter().zip(&rows) {
        assert_eq!(message.content, source.statements[0].text);
    }
    assert!(full
        .validate_proposals(
            &ProjectionState::empty(&rig.session.id),
            &[proposal(&full.fragments[0], ProjectionAction::Exclude)]
        )
        .is_err());
    let mut repeated_rows = rows[..2].to_vec();
    repeated_rows[1].statements = repeated_rows[0].statements.clone();
    let repeated = Catalog::history(&rig.session.id, &repeated_rows, None).unwrap();
    let repeated_page = Catalog::history(&rig.session.id, &repeated_rows[1..], None).unwrap();
    assert_ne!(
        repeated.fragments[0].info.fragment_id,
        repeated.fragments[1].info.fragment_id
    );
    assert_eq!(
        repeated.fragments[1].info.fragment_id,
        repeated_page.fragments[0].info.fragment_id
    );
    assert_eq!(
        repeated.fragments[1].info.source_version,
        repeated_page.fragments[0].info.source_version
    );
    repeated_rows[1].statements[0]
        .text
        .push_str(" updated source");
    let changed = Catalog::history(&rig.session.id, &repeated_rows[1..], None).unwrap();
    assert_eq!(
        changed.fragments[0].info.fragment_id,
        repeated.fragments[1].info.fragment_id
    );
    assert_ne!(
        changed.fragments[0].info.source_version,
        repeated.fragments[1].info.source_version
    );
    let mut fork_rows = rows;
    for row in &mut fork_rows {
        row.session_id = "fork-target".into();
    }
    let fork = Catalog::history("fork-target", &fork_rows, None).unwrap();
    assert_eq!(
        full.fragments[0].info.source_version,
        fork.fragments[0].info.source_version
    );
}

#[test]
fn projection_never_changes_sources_and_labels_only_local_summary() {
    let catalog = duplicate_catalog("source-session");
    let original = digest(
        &catalog
            .fragments
            .iter()
            .map(|fragment| &fragment.messages)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let fragment = candidate(&catalog);
    let mut state = ProjectionState::empty("source-session");
    let change = proposal(
        fragment,
        ProjectionAction::Summarize {
            summary: "Duplicate observation; complete copy remains at the referenced replacement."
                .into(),
        },
    );
    catalog
        .validate_proposals(&state, std::slice::from_ref(&change))
        .unwrap();
    state.decisions.insert(
        change.fragment_id.clone(),
        Decision {
            source_version: change.source_version,
            reason: change.reason,
            action: change.action,
        },
    );
    let projected = catalog.project(&state).unwrap();
    assert_eq!(projected.applied, 1);
    assert!(projected.after_chars < projected.before_chars);
    assert!(projected
        .messages
        .iter()
        .any(|message| message.content.contains("局部摘要")
            && message.content.contains("非原始观察")));
    assert_eq!(
        projected.messages[0].content,
        catalog.fragments[0].messages[0].content
    );
    assert_eq!(
        original,
        digest(
            &catalog
                .fragments
                .iter()
                .map(|fragment| &fragment.messages)
                .collect::<Vec<_>>()
        )
        .unwrap()
    );
    let mut missing_replacement = catalog.clone();
    missing_replacement.fragments.pop();
    assert_eq!(missing_replacement.project(&state).unwrap().applied, 0);
}

#[test]
fn stale_hash_cross_session_empty_and_no_gain_proposals_fail_closed() {
    let catalog = duplicate_catalog("source-session");
    let state = ProjectionState::empty("source-session");
    let fragment = candidate(&catalog);
    let mut stale = proposal(fragment, ProjectionAction::Exclude);
    stale.source_version = "0".repeat(64);
    assert!(catalog.validate_proposals(&state, &[stale]).is_err());
    let mut forged = proposal(fragment, ProjectionAction::Exclude);
    forged.fragment_id = "another-session-fragment".into();
    assert!(catalog.validate_proposals(&state, &[forged]).is_err());
    for summary in [String::new(), " ".repeat(8), "oversized".repeat(2000)] {
        assert!(catalog
            .validate_proposals(
                &state,
                &[proposal(fragment, ProjectionAction::Summarize { summary })]
            )
            .is_err());
    }
    let keep = proposal(fragment, ProjectionAction::Keep);
    assert!(catalog
        .validate_proposals(&state, &[keep.clone(), keep])
        .is_err());
}

fn tool_batch(id: &str, tool: &str, body: &str) -> Vec<Wire> {
    let mut assistant = Wire::assistant("Inspect the same local source.");
    assistant.tool_calls = vec![ToolCall {
        id: id.into(),
        name: tool.into(),
        arguments: json!({"path":"fixture.txt"}),
    }];
    let mut result = Wire::tool_result(
        id,
        format!("【报告】工具 {tool} 执行结果：\n{body}\n〔回执 {id}〕"),
    );
    result.name = Some(tool.into());
    vec![assistant, result]
}

#[test]
fn tool_receipt_fragments_keep_identity_across_pages_and_appends() {
    let body = "complete local observation\n".repeat(1000);
    let mut messages: Vec<_> = (0..510)
        .map(|index| Wire::assistant(format!("retained observation {index}")))
        .collect();
    messages.extend(tool_batch("receipt-first", "read", &body));
    messages.extend(tool_batch("receipt-second", "read", &body));
    let full = Catalog::wire("source-session", "source-execution", &messages).unwrap();
    let page = Catalog::wire("source-session", "source-execution", &messages[510..]).unwrap();
    let last_page = Catalog::wire("source-session", "source-execution", &messages[512..]).unwrap();
    messages.extend(tool_batch("receipt-third", "read", &body));
    let appended = Catalog::wire("source-session", "source-execution", &messages).unwrap();
    assert_ne!(
        full.fragments[510].info.fragment_id,
        full.fragments[511].info.fragment_id
    );
    for (original, paged) in full.fragments[510..].iter().zip(&page.fragments) {
        assert!(original.info.tool_envelope);
        assert_eq!(original.info.fragment_id, paged.info.fragment_id);
        assert_eq!(original.info.source_version, paged.info.source_version);
    }
    assert_eq!(
        full.fragments[511].info.fragment_id,
        last_page.fragments[0].info.fragment_id
    );
    for (original, extended) in full.fragments.iter().zip(&appended.fragments) {
        assert_eq!(original.info.fragment_id, extended.info.fragment_id);
        assert_eq!(original.info.source_version, extended.info.source_version);
    }
    let projected = appended
        .project(&ProjectionState::empty("source-session"))
        .unwrap();
    assert_eq!(
        serde_json::to_value(&projected.messages).unwrap(),
        serde_json::to_value(&messages).unwrap()
    );
}

#[test]
fn malformed_tool_batches_and_duplicate_call_ids_are_never_sent() {
    let batch = tool_batch("call-a", "read", "full observation");
    assert!(Catalog::wire("session", "execution", &batch[..1]).is_err());
    assert!(Catalog::wire("session", "execution", &batch[1..]).is_err());
    let mut duplicate = batch.clone();
    duplicate.push(batch[1].clone());
    assert!(Catalog::wire("session", "execution", &duplicate).is_err());
    let mut wrong_name = batch.clone();
    wrong_name[1].name = Some("edit".into());
    assert!(Catalog::wire("session", "execution", &wrong_name).is_err());
    let mut repeated_id = batch.clone();
    repeated_id.extend(batch);
    assert!(Catalog::wire("session", "execution", &repeated_id).is_err());
}

#[test]
fn readonly_duplicates_require_host_receipts_and_preserve_complete_envelopes() {
    let rig = Rig::new();
    let body = "local observation line\n".repeat(1200);
    let mut messages = tool_batch("call-old", "read", &body);
    messages.extend((0..16).map(|index| Wire::assistant(format!("separator {index}"))));
    messages.extend(tool_batch("call-new", "read", &body));
    let mut unconfirmed = Catalog::wire(&rig.session.id, "execution", &messages).unwrap();
    ProtectionSnapshot::read(&rig.store, &rig.session.id)
        .apply(&mut unconfirmed)
        .unwrap();
    assert!(unconfirmed
        .candidates(&ProjectionState::empty(&rig.session.id), 32, 100_000)
        .is_empty());
    for id in ["call-old", "call-new"] {
        let mut action = ActionGuard::begin(
            rig.store.clone(),
            &rig.session.id,
            id,
            "read",
            ActionEffect::ReadOnly,
        )
        .unwrap();
        action.finish(true).unwrap();
    }
    let mut catalog = Catalog::wire(&rig.session.id, "execution", &messages).unwrap();
    ProtectionSnapshot::read(&rig.store, &rig.session.id)
        .apply(&mut catalog)
        .unwrap();
    let old = candidate(&catalog);
    let service = rig.service();
    let state = service
        .apply(
            &catalog,
            0,
            &[proposal(old, ProjectionAction::Exclude)],
            "automatic",
        )
        .unwrap();
    let projected = catalog.project(&state).unwrap();
    let rebuilt = Catalog::wire(&rig.session.id, "projected", &projected.messages).unwrap();
    assert_eq!(rebuilt.fragments.len(), catalog.fragments.len());
    assert_eq!(
        serde_json::to_value(&projected.messages[0].tool_calls).unwrap(),
        serde_json::to_value(&messages[0].tool_calls).unwrap()
    );
    assert!(projected.messages[1]
        .content
        .starts_with("【报告】工具 read 执行结果：\n"));
    assert!(projected.messages[1]
        .content
        .ends_with("\n〔回执 call-old〕"));
    assert_eq!(
        projected.messages[1].tool_call_id.as_deref(),
        Some("call-old")
    );
}

#[test]
fn pin_restore_and_undo_defeat_late_automatic_results() {
    let rig = Rig::new();
    let catalog = duplicate_catalog(&rig.session.id);
    let id = candidate(&catalog).info.fragment_id.clone();
    let service = rig.service();
    let claim = service
        .claim(
            &rig.session.id,
            0,
            "root-execution",
            &catalog.version().unwrap(),
            "fixture/model",
            1000,
            &ContextPruningLimits::default(),
            &rig.session.id,
            10000,
            0,
            now_ms(),
        )
        .unwrap()
        .unwrap();
    let pinned = service
        .control(
            &catalog,
            claim.revision,
            &UserControl::Pin {
                fragment_id: id.clone(),
            },
        )
        .unwrap();
    let state = service
        .finish(
            &catalog,
            &claim,
            Some(&[proposal(candidate(&catalog), ProjectionAction::Exclude)]),
            Some(20),
            false,
        )
        .unwrap();
    assert!(state.pins.contains(&id));
    assert!(state.revision > pinned.revision);
    assert_eq!(state.attempts[0].status, "stale");
    assert_eq!(catalog.project(&state).unwrap().applied, 0);
    let unpinned = service
        .control(
            &catalog,
            state.revision,
            &UserControl::Unpin {
                fragment_id: id.clone(),
            },
        )
        .unwrap();
    let applied = service
        .apply(
            &catalog,
            unpinned.revision,
            &[proposal(candidate(&catalog), ProjectionAction::Exclude)],
            "automatic",
        )
        .unwrap();
    let undone = service
        .control(
            &catalog,
            applied.revision,
            &UserControl::Undo {
                batch_id: applied.history.last().unwrap().id.clone(),
            },
        )
        .unwrap();
    assert!(undone.restored.contains(&id));
    assert_eq!(catalog.project(&undone).unwrap().applied, 0);
    assert!(service
        .apply(
            &catalog,
            undone.revision,
            &[proposal(candidate(&catalog), ProjectionAction::Exclude)],
            "automatic"
        )
        .is_err());
    assert!(service
        .check_request_budget(&rig.session.id, 999, 0, 0)
        .is_err());
}

#[test]
fn final_request_token_rejects_manual_restore_new_sources_and_incomplete_source_tail() {
    use std::io::Write;
    let rig = Rig::new();
    let service = rig.service();
    let catalog = duplicate_catalog(&rig.session.id);
    let token = || request::ProjectedRequest {
        messages: Vec::new(),
        session: rig.session.id.clone(),
        state_version: digest(&service.read(&rig.session.id).unwrap()).unwrap(),
        protection_version: digest(&ProtectionSnapshot::read(&rig.store, &rig.session.id)).unwrap(),
        source_version: request::source_version(&rig.store, &rig.session.id).unwrap(),
    };
    let before_restore = token();
    request::validate(&rig.store, &before_restore).unwrap();
    service
        .control(
            &catalog,
            0,
            &UserControl::Restore {
                fragment_id: candidate(&catalog).info.fragment_id.clone(),
            },
        )
        .unwrap();
    assert!(request::validate(&rig.store, &before_restore).is_err());
    let before_input = token();
    rig.store
        .add_message(
            &rig.session.id,
            MessageRole::User,
            None,
            vec![Statement::new(SpeechTag::要求, "Do not deploy.")],
        )
        .unwrap();
    assert!(request::validate(&rig.store, &before_input).is_err());
    let complete_source = token();
    request::validate(&rig.store, &complete_source).unwrap();
    let view_before = service::view(&rig.store, &rig.session.id, true, None).unwrap();
    assert_eq!(view_before["fragments"].as_array().unwrap().len(), 1);
    let path = PathBuf::from(rig.store.root())
        .join("messages")
        .join(format!("{}.jsonl", rig.session.id));
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"{\"partial-source\":")
        .unwrap();
    assert!(request::validate(&rig.store, &complete_source).is_err());
    assert!(request::source_version(&rig.store, &rig.session.id).is_err());
    assert!(
        service::catalog(&rig.store, &rig.session.id, false).is_err(),
        "管理目录不复用普通消息列表的坏行跳过"
    );
    assert!(
        service::view(&rig.store, &rig.session.id, true, None).is_err(),
        "坏原文不能降格为空清单"
    );
}

#[test]
fn 片段管理拒绝归档退役及所有成员私域_不能用旧同会话_id恢复读取权() {
    for fault in [
        "archive",
        "retire",
        "hierarchical-member",
        "peer-member",
        "collaboration",
    ] {
        let rig = Rig::new();
        let mut original = rig.session.clone();
        original.workspace = Some(
            rig.root
                .join("project")
                .canonicalize()
                .unwrap()
                .display()
                .to_string(),
        );
        rig.store.insert_session(&original).unwrap();
        service::user_session(
            &rig.store,
            original.workspace.as_deref().unwrap(),
            &original.id,
        )
        .unwrap();
        match fault {
            "archive" => original.archived_at = Some(now_iso()),
            "retire" => crate::media_delivery::sources::retire(
                &crate::fsdb::FsDb::open(rig.store.root()).unwrap(),
                &original.id,
            )
            .unwrap(),
            "hierarchical-member" => original.parent_session = Some("parent-original".into()),
            "peer-member" => {
                original.parent_session = Some("parent-original".into());
                original.group_type = GroupType::Peer;
            }
            _ => original.collaboration_id = Some("room-original".into()),
        }
        if fault == "retire" {
            assert!(rig.store.insert_session(&original).is_err());
            crate::fsdb::FsDb::open(rig.store.root())
                .unwrap()
                .put("sessions", &original.id, &original)
                .unwrap();
        } else {
            rig.store.insert_session(&original).unwrap();
        }
        assert!(
            service::user_session(
                &rig.store,
                original.workspace.as_deref().unwrap(),
                &original.id
            )
            .is_err(),
            "{fault}"
        );
    }
}

#[test]
fn 片段正文交付凭证不序列化_公开内容不变仍拒绝来源身份或治理状态变化() {
    for fault in ["identity", "archive", "retire", "projection"] {
        let rig = Rig::new();
        let mut original = rig.session.clone();
        let project = rig
            .root
            .join("project")
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        original.workspace = Some(project.clone());
        rig.store.insert_session(&original).unwrap();
        let value = service::view(&rig.store, &original.id, true, None).unwrap();
        let proof = service::ViewDelivery::capture(&rig.store, &original.id, &value).unwrap();
        proof.check(&rig.store, &project, &original.id).unwrap();
        assert!(!value.as_object().unwrap().contains_key("sourceVersion"));
        match fault {
            "identity" => {
                original.created_at = "1970-01-01T00:00:01Z".into();
                rig.store.insert_session(&original).unwrap();
                assert_eq!(
                    service::view(&rig.store, &original.id, true, None).unwrap(),
                    value,
                    "公开内容相同不能续签旧来源身份"
                );
            }
            "archive" => {
                original.archived_at = Some(now_iso());
                rig.store.insert_session(&original).unwrap();
            }
            "retire" => crate::media_delivery::sources::retire(
                &crate::fsdb::FsDb::open(rig.store.root()).unwrap(),
                &original.id,
            )
            .unwrap(),
            _ => {
                let service = rig.service();
                let catalog = duplicate_catalog(&original.id);
                service
                    .control(
                        &catalog,
                        0,
                        &UserControl::Pin {
                            fragment_id: candidate(&catalog).info.fragment_id.clone(),
                        },
                    )
                    .unwrap();
            }
        }
        assert!(
            proof.check(&rig.store, &project, &original.id).is_err(),
            "{fault}: 审计后的最终核对必须拒绝旧凭证"
        );
    }
}

#[test]
fn 投影凭证冻结会话项目和私域_归档退役不能当作空来源重用() {
    for change in [
        "workspace",
        "group",
        "memory",
        "parent",
        "collaboration",
        "created",
        "archive",
        "retire",
    ] {
        let rig = Rig::new();
        let service = rig.service();
        let token = request::ProjectedRequest {
            messages: vec![Wire::user("Original frozen input.")],
            session: rig.session.id.clone(),
            state_version: digest(&service.read(&rig.session.id).unwrap()).unwrap(),
            protection_version: digest(&ProtectionSnapshot::read(&rig.store, &rig.session.id))
                .unwrap(),
            source_version: request::source_version(&rig.store, &rig.session.id).unwrap(),
        };
        request::validate(&rig.store, &token).unwrap();
        let mut session = rig.session.clone();
        match change {
            "archive" => rig.store.set_session_archived(&session.id, true).unwrap(),
            "retire" => crate::media_delivery::sources::retire(
                &crate::fsdb::FsDb::open(rig.store.root()).unwrap(),
                &session.id,
            )
            .unwrap(),
            _ => {
                match change {
                    "workspace" => {
                        session.workspace = Some(
                            rig.root
                                .join("project")
                                .canonicalize()
                                .unwrap()
                                .to_string_lossy()
                                .into_owned(),
                        )
                    }
                    "group" => session.group_id = "different-group".into(),
                    "memory" => {
                        session.memory_partition = Some("different-private-partition".into())
                    }
                    "parent" => {
                        session.parent_session = Some("different-parent".into());
                        session.parent_upto = Some(1);
                    }
                    "collaboration" => {
                        session.collaboration_id = Some("different-private-room".into())
                    }
                    "created" => session.created_at = "2000-01-01T00:00:00Z".into(),
                    _ => unreachable!(),
                }
                rig.store.insert_session(&session).unwrap();
            }
        }
        assert!(
            request::validate(&rig.store, &token).is_err(),
            "{change}不能重用旧投影凭证"
        );
        if matches!(change, "archive" | "retire") {
            assert!(request::source_version(&rig.store, &session.id).is_err());
        }
    }
}

#[test]
fn same_directory_cas_has_one_winner_and_unknown_reservations_survive_new_roots() {
    let rig = Rig::new();
    let catalog = duplicate_catalog(&rig.session.id);
    let id = candidate(&catalog).info.fragment_id.clone();
    let barrier = Arc::new(Barrier::new(3));
    let joins: Vec<_> = (0..2)
        .map(|_| {
            let service = rig.service();
            let (catalog, id, barrier) = (catalog.clone(), id.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                service.control(&catalog, 0, &UserControl::Pin { fragment_id: id })
            })
        })
        .collect();
    barrier.wait();
    let results: Vec<_> = joins.into_iter().map(|join| join.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(results
        .iter()
        .filter_map(|result| result.as_ref().err())
        .all(|error| error.is::<PruneConflict>()));
    let service = rig.service();
    let revision = service.read(&rig.session.id).unwrap().revision;
    assert!(service
        .claim(
            &rig.session.id,
            revision,
            "root-one",
            &digest(&"candidate-one").unwrap(),
            "fixture/model",
            600,
            &Default::default(),
            &rig.session.id,
            1000,
            0,
            now_ms()
        )
        .unwrap()
        .is_some());
    let child = rig
        .store
        .create_child_session(&rig.session.id, "isolated child")
        .unwrap();
    assert!(service
        .claim(
            &child.id,
            0,
            "root-two",
            &digest(&"candidate-two").unwrap(),
            "fixture/model",
            600,
            &Default::default(),
            &rig.session.id,
            1000,
            0,
            now_ms()
        )
        .unwrap()
        .is_none());
}

#[test]
fn settled_usage_is_reread_under_budget_lock_instead_of_trusting_stale_caller_total() {
    let rig = Rig::new();
    let service = rig.service();
    let catalog = duplicate_catalog(&rig.session.id);
    let claim = service
        .claim(
            &rig.session.id,
            0,
            "settled-root",
            &digest(&"first").unwrap(),
            "fixture/model",
            600,
            &Default::default(),
            &rig.session.id,
            1000,
            0,
            now_ms(),
        )
        .unwrap()
        .unwrap();
    rig.store
        .add_governance_usage(&rig.session.id, &claim.id, 300, 300, "fixture/model")
        .unwrap();
    service
        .finish(&catalog, &claim, None, Some(600), true)
        .unwrap();
    assert!(service
        .check_request_budget(&rig.session.id, 1000, 0, 401)
        .is_err());
    let child = rig
        .store
        .create_child_session(&rig.session.id, "next root")
        .unwrap();
    assert!(service
        .claim(
            &child.id,
            0,
            "next-root",
            &digest(&"second").unwrap(),
            "fixture/model",
            401,
            &Default::default(),
            &rig.session.id,
            1000,
            0,
            now_ms()
        )
        .unwrap()
        .is_none());
}

#[test]
fn instruction_and_pruning_share_unknown_budget_and_require_exact_durable_usage_receipts() {
    let rig = Rig::new();
    let service = rig.service();
    let limits = crate::config::InstructionMemoryLimits::default();
    let claim = service
        .reserve_instruction(
            &rig.session.id,
            "instruction-root",
            &rig.session.id,
            &digest(&"input").unwrap(),
            600,
            &limits,
            1000,
            0,
        )
        .unwrap()
        .unwrap();
    service.settle_instruction(&claim, 20, true).unwrap();
    assert!(service
        .check_request_budget(&rig.session.id, 1000, 0, 401)
        .is_err());
    // 另一个治理用途的同ID用量也不能证明指令调用已经结算。
    rig.store
        .add_governance_usage(&rig.session.id, &claim.id, 10, 10, "fixture/model")
        .unwrap();
    service.settle_instruction(&claim, 20, true).unwrap();
    assert!(service
        .check_request_budget(&rig.session.id, 1000, 0, 401)
        .is_err());
    assert!(service
        .claim(
            &rig.session.id,
            0,
            "pruning-root",
            &digest(&"candidate").unwrap(),
            "fixture/model",
            401,
            &Default::default(),
            &rig.session.id,
            1000,
            0,
            now_ms()
        )
        .unwrap()
        .is_none());
    let fresh = Rig::new();
    let budget = fresh.service();
    let claim = budget
        .reserve_instruction(
            &fresh.session.id,
            "known-root",
            &fresh.session.id,
            &digest(&"known-input").unwrap(),
            600,
            &limits,
            1000,
            0,
        )
        .unwrap()
        .unwrap();
    fresh
        .store
        .add_maintenance_usage(
            &fresh.session.id,
            &claim.id,
            10,
            10,
            "fixture/model",
            "instruction_memory",
        )
        .unwrap();
    budget.settle_instruction(&claim, 20, true).unwrap();
    budget
        .check_request_budget(&fresh.session.id, 1000, 0, 980)
        .unwrap();
    assert!(budget.settle_instruction(&claim, 20, true).is_err());
}

#[test]
fn 重开预算逐项核验根预留和已结算回执_损坏不释放未知额度或发布投影() {
    for fault in [
        "false-settled",
        "wrong-purpose",
        "bad-session",
        "bad-id",
        "bad-digest",
        "bad-execution",
        "clock",
        "duplicate",
    ] {
        let rig = Rig::new();
        let catalog = duplicate_catalog(&rig.session.id);
        let service = rig.service();
        let claim = service
            .claim(
                &rig.session.id,
                0,
                "root-original",
                &catalog.version().unwrap(),
                "fixture/model",
                600,
                &Default::default(),
                &rig.session.id,
                1000,
                0,
                now_ms(),
            )
            .unwrap()
            .unwrap();
        let before = serde_json::to_value(service.read(&rig.session.id).unwrap()).unwrap();
        let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
        let key = digest(&"root-original").unwrap();
        let mut root: serde_json::Value =
            db.get("context_governance_roots", &key).unwrap().unwrap();
        match fault {
            "false-settled" => root["reservations"][0]["actual_tokens"] = json!(20),
            "wrong-purpose" => {
                root["reservations"][0]["actual_tokens"] = json!(20);
                rig.store
                    .add_maintenance_usage(
                        &rig.session.id,
                        &claim.id,
                        10,
                        10,
                        "fixture/model",
                        "instruction_memory",
                    )
                    .unwrap();
            }
            "bad-session" => root["reservations"][0]["session"] = json!("not/a/session"),
            "bad-id" => root["reservations"][0]["id"] = json!("not/an/id"),
            "bad-digest" => root["reservations"][0]["candidate_digest"] = json!("not-a-digest"),
            "bad-execution" => root["execution"] = json!("another-execution"),
            "clock" => root["started_at_ms"] = json!(0),
            _ => {
                let reservation = root["reservations"][0].clone();
                root["reservations"]
                    .as_array_mut()
                    .unwrap()
                    .push(reservation);
            }
        }
        db.put_durable("context_governance_roots", &key, &root)
            .unwrap();
        let path = PathBuf::from(rig.store.root())
            .join("context_governance_roots")
            .join(format!("{key}.json"));
        let bytes = std::fs::read(&path).unwrap();
        drop(service);
        let reopened = rig.service();
        assert!(
            reopened
                .check_request_budget(&rig.session.id, 1000, 0, 0)
                .is_err(),
            "{fault}"
        );
        let child = rig
            .store
            .create_child_session(&rig.session.id, "new caller cannot bypass old root")
            .unwrap();
        assert!(
            reopened
                .claim(
                    &child.id,
                    0,
                    "root-after-reopen",
                    &digest(&"next").unwrap(),
                    "fixture/model",
                    1,
                    &Default::default(),
                    &rig.session.id,
                    1000,
                    0,
                    now_ms()
                )
                .is_err(),
            "{fault}: 新根不能绕坏旧账本"
        );
        assert!(
            reopened
                .finish(
                    &catalog,
                    &claim,
                    Some(&[proposal(candidate(&catalog), ProjectionAction::Exclude)]),
                    Some(20),
                    true
                )
                .is_err(),
            "{fault}"
        );
        assert_eq!(
            serde_json::to_value(reopened.read(&rig.session.id).unwrap()).unwrap(),
            before,
            "{fault}: 不先发布候选再发现根损坏"
        );
        assert_eq!(
            std::fs::read(path).unwrap(),
            bytes,
            "{fault}: 不自动修复或清空原证据"
        );
    }
}

#[test]
fn 回执候选与原根预留精确匹配_另一会话用途额度或候选不能倒填成功() {
    for fault in [
        "session",
        "purpose",
        "tokens",
        "candidate",
        "budget-session",
    ] {
        let rig = Rig::new();
        let catalog = duplicate_catalog(&rig.session.id);
        let service = rig.service();
        let claim = service
            .claim(
                &rig.session.id,
                0,
                "bound-root",
                &catalog.version().unwrap(),
                "fixture/model",
                600,
                &Default::default(),
                &rig.session.id,
                1000,
                0,
                now_ms(),
            )
            .unwrap()
            .unwrap();
        rig.store
            .add_governance_usage(&rig.session.id, &claim.id, 10, 10, "fixture/model")
            .unwrap();
        let before = serde_json::to_value(service.read(&rig.session.id).unwrap()).unwrap();
        let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
        let key = digest(&"bound-root").unwrap();
        let mut root: serde_json::Value =
            db.get("context_governance_roots", &key).unwrap().unwrap();
        match fault {
            "session" => root["reservations"][0]["session"] = json!("different-session"),
            "purpose" => root["reservations"][0]["purpose"] = json!("instruction_memory"),
            "tokens" => root["reservations"][0]["tokens"] = json!(599),
            "budget-session" => {
                root["budget_session"] = json!("another-budget-session");
                rig.store
                    .add_governance_usage(
                        "another-budget-session",
                        &claim.id,
                        10,
                        10,
                        "fixture/model",
                    )
                    .unwrap();
            }
            _ => root["reservations"][0]["candidate_digest"] = json!("0".repeat(64)),
        }
        db.put_durable("context_governance_roots", &key, &root)
            .unwrap();
        assert!(
            service
                .finish(
                    &catalog,
                    &claim,
                    Some(&[proposal(candidate(&catalog), ProjectionAction::Exclude)]),
                    Some(20),
                    true
                )
                .is_err(),
            "{fault}"
        );
        assert_eq!(
            serde_json::to_value(service.read(&rig.session.id).unwrap()).unwrap(),
            before,
            "{fault}"
        );
        assert!(
            service
                .check_request_budget(&rig.session.id, 1000, 0, 981)
                .is_err(),
            "{fault}: 不解除原未知预留"
        );
    }
}

#[test]
fn 指令维护结算同样保留宿主原领取绑定_换候选或额度不解除预留() {
    for fault in ["tokens", "candidate", "session", "budget"] {
        let rig = Rig::new();
        let service = rig.service();
        let claim = service
            .reserve_instruction(
                &rig.session.id,
                "instruction-bound-root",
                &rig.session.id,
                &digest(&"original-input").unwrap(),
                600,
                &Default::default(),
                1000,
                0,
            )
            .unwrap()
            .unwrap();
        rig.store
            .add_maintenance_usage(
                &rig.session.id,
                &claim.id,
                10,
                10,
                "fixture/model",
                "instruction_memory",
            )
            .unwrap();
        let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
        let key = digest(&"instruction-bound-root").unwrap();
        let mut root: serde_json::Value =
            db.get("context_governance_roots", &key).unwrap().unwrap();
        match fault {
            "tokens" => root["reservations"][0]["tokens"] = json!(599),
            "candidate" => root["reservations"][0]["candidate_digest"] = json!("0".repeat(64)),
            "session" => root["reservations"][0]["session"] = json!("another-session"),
            _ => root["budget_session"] = json!("another-budget"),
        }
        db.put_durable("context_governance_roots", &key, &root)
            .unwrap();
        let before = serde_json::to_vec(&root).unwrap();
        assert!(
            service.settle_instruction(&claim, 20, true).is_err(),
            "{fault}"
        );
        assert_eq!(
            serde_json::to_vec(
                &db.get::<serde_json::Value>("context_governance_roots", &key)
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            before,
            "{fault}"
        );
    }
}

#[test]
fn 非法领取先于根提交拒绝_版本耗尽不留新根占用() {
    for fault in [
        "zero-tokens",
        "digest",
        "model",
        "model-control",
        "model-bytes",
        "clock",
        "future-clock",
        "revision",
    ] {
        let rig = Rig::new();
        let service = rig.service();
        let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
        let mut tokens = 600;
        let mut candidate = digest(&"candidate").unwrap();
        let mut model = "fixture/model".to_string();
        let mut started = now_ms();
        let mut revision = 0;
        match fault {
            "zero-tokens" => tokens = 0,
            "digest" => candidate = "bad".into(),
            "model" => model.clear(),
            "model-control" => model.push('\n'),
            "model-bytes" => model = "界".repeat(342),
            "clock" => started = 0,
            "future-clock" => started = u64::MAX,
            _ => {
                revision = u64::MAX;
                let mut state = ProjectionState::empty(&rig.session.id);
                state.revision = revision;
                db.put_durable("context_projections", &rig.session.id, &state)
                    .unwrap();
            }
        }
        let before = serde_json::to_value(service.read(&rig.session.id).unwrap()).unwrap();
        assert!(
            service
                .claim(
                    &rig.session.id,
                    revision,
                    "invalid-root",
                    &candidate,
                    &model,
                    tokens,
                    &Default::default(),
                    &rig.session.id,
                    1000,
                    0,
                    started
                )
                .is_err(),
            "{fault}"
        );
        assert!(
            db.get::<serde_json::Value>(
                "context_governance_roots",
                &digest(&"invalid-root").unwrap()
            )
            .unwrap()
            .is_none(),
            "{fault}: 明确拒绝不得先写预留"
        );
        assert_eq!(
            serde_json::to_value(service.read(&rig.session.id).unwrap()).unwrap(),
            before,
            "{fault}"
        );
        assert!(
            !service.is_closed(&rig.session.id),
            "{fault}: 写前拒绝不冒充部分提交"
        );
    }
}

#[test]
fn 同一用量回执不能归属两个根_旧可选候选摘要缺省仍保留未知预算() {
    let rig = Rig::new();
    let service = rig.service();
    service
        .claim(
            &rig.session.id,
            0,
            "first-root",
            &digest(&"candidate").unwrap(),
            "fixture/model",
            600,
            &Default::default(),
            &rig.session.id,
            2000,
            0,
            now_ms(),
        )
        .unwrap()
        .unwrap();
    let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    let first = digest(&"first-root").unwrap();
    let mut root: serde_json::Value = db.get("context_governance_roots", &first).unwrap().unwrap();
    root["reservations"][0]
        .as_object_mut()
        .unwrap()
        .remove("candidate_digest");
    db.put_durable("context_governance_roots", &first, &root)
        .unwrap();
    service
        .check_request_budget(&rig.session.id, 1000, 0, 400)
        .unwrap();
    assert!(service
        .check_request_budget(&rig.session.id, 1000, 0, 401)
        .is_err());
    root["execution"] = json!("second-root");
    db.put_durable(
        "context_governance_roots",
        &digest(&"second-root").unwrap(),
        &root,
    )
    .unwrap();
    assert!(
        rig.service()
            .check_request_budget(&rig.session.id, 10000, 0, 0)
            .is_err(),
        "回执ID重复不能被足够大的预算掩盖"
    );
}

#[cfg(not(unix))]
#[test]
fn unsupported_durability_refuses_claim_and_never_writes_aprojection() {
    let rig = Rig::new();
    let session = &rig.session.id;
    let catalog = duplicate_catalog(session);
    let service = rig.service();
    let result = service.claim(
        session,
        0,
        "unsupported",
        &catalog.version().unwrap(),
        "fixture/model",
        600,
        &Default::default(),
        session,
        1000,
        0,
        now_ms(),
    );
    assert!(result
        .err()
        .is_some_and(|error| error.is::<PruneCommitUnconfirmed>()));
    assert!(service.is_closed(session));
    let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    assert!(!db
        .exists("context_governance_roots", &digest(&"unsupported").unwrap())
        .unwrap());
    assert!(!db.exists("context_projections", session).unwrap());
    let reopened = rig.service();
    assert!(reopened.is_closed(session));
    assert!(reopened
        .control(
            &catalog,
            0,
            &UserControl::Pin {
                fragment_id: candidate(&catalog).info.fragment_id.clone(),
            }
        )
        .unwrap_err()
        .is::<PruneCommitUnconfirmed>());
    assert!(!db.exists("context_projections", session).unwrap());
}

#[test]
fn nondurable_or_missing_usage_never_publishes_apruning_decision() {
    for durability_flag in [false, true] {
        let rig = Rig::new();
        let service = rig.service();
        let catalog = duplicate_catalog(&rig.session.id);
        let claim = service
            .claim(
                &rig.session.id,
                0,
                "root-without-receipt",
                &catalog.version().unwrap(),
                "fixture/model",
                600,
                &Default::default(),
                &rig.session.id,
                1000,
                0,
                now_ms(),
            )
            .unwrap()
            .unwrap();
        let state = service
            .finish(
                &catalog,
                &claim,
                Some(&[proposal(candidate(&catalog), ProjectionAction::Exclude)]),
                Some(20),
                durability_flag,
            )
            .unwrap();
        assert_eq!(catalog.project(&state).unwrap().applied, 0);
        assert!(service
            .check_request_budget(&rig.session.id, 1000, 0, 401)
            .is_err());
    }
}

#[test]
fn damaged_or_incomplete_evidence_and_usage_never_become_empty_safe_snapshots() {
    use std::io::Write;
    let rig = Rig::new();
    let mut catalog = duplicate_catalog(&rig.session.id);
    let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    db.append_line(
        "evidence",
        &rig.session.id,
        &json!({"sessionId":rig.session.id,"id":"required-evidence"}),
    )
    .unwrap();
    let path = PathBuf::from(rig.store.root())
        .join("evidence")
        .join(format!("{}.jsonl", rig.session.id));
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"{\"unconfirmed\":")
        .unwrap();
    ProtectionSnapshot::read(&rig.store, &rig.session.id)
        .apply(&mut catalog)
        .unwrap();
    assert!(catalog.fragments.iter().all(|fragment| fragment
        .info
        .protection
        .contains(&"host_protection_unconfirmed".into())));
    assert!(catalog
        .candidates(&ProjectionState::empty(&rig.session.id), 32, 100_000)
        .is_empty());
    rig.store
        .add_governance_usage(&rig.session.id, "known-usage", 10, 20, "fixture/model")
        .unwrap();
    let path = PathBuf::from(rig.store.root())
        .join("usage")
        .join(format!("{}.jsonl", rig.session.id));
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"{")
        .unwrap();
    assert!(rig.store.usage_total_checked(&rig.session.id).is_err());
    assert!(rig
        .service()
        .check_request_budget(&rig.session.id, 1000, 0, 1)
        .is_err());
}

#[test]
fn fork_uses_only_checkpoint_state_and_missing_originals_are_not_fabricated() {
    let rig = Rig::new();
    let service = rig.service();
    let catalog = duplicate_catalog(&rig.session.id);
    let id = candidate(&catalog).info.fragment_id.clone();
    service.remember_wire(&catalog).unwrap();
    let revision = service.read(&rig.session.id).unwrap().revision;
    let pinned = service
        .control(
            &catalog,
            revision,
            &UserControl::Pin {
                fragment_id: id.clone(),
            },
        )
        .unwrap();
    service
        .checkpoint(&rig.session.id, "checkpoint-before")
        .unwrap();
    service
        .control(
            &catalog,
            pinned.revision,
            &UserControl::Unpin {
                fragment_id: id.clone(),
            },
        )
        .unwrap();
    let fork = rig.store.create_session("fork", "fixture").unwrap();
    service
        .restore_checkpoint(&rig.session.id, &fork.id, Some("checkpoint-before"))
        .unwrap();
    let state = service.read(&fork.id).unwrap();
    assert!(state.pins.contains(&id));
    assert_eq!(
        service.wire_source(&fork.id, &id).unwrap()[0].content,
        candidate(&catalog).messages[0].content
    );
    let legacy = Catalog::history("legacy-session", &[], Some("only old summary")).unwrap();
    assert!(legacy.fragments[0]
        .info
        .protection
        .contains(&"legacy_original_unavailable".into()));
    assert!(service
        .control(
            &legacy,
            0,
            &UserControl::Restore {
                fragment_id: legacy.fragments[0].info.fragment_id.clone()
            }
        )
        .is_err());
}

#[test]
fn checkpoint_keys_are_session_bound_and_do_not_alias_old_safe_keys() {
    let rig = Rig::new();
    let session = &rig.session.id;
    let store = rig.service();
    let catalog = duplicate_catalog(session);
    let id = candidate(&catalog).info.fragment_id.clone();
    store.remember_wire(&catalog).unwrap();
    let revision = store.read(session).unwrap().revision;
    let pinned = store
        .control(
            &catalog,
            revision,
            &UserControl::Pin {
                fragment_id: id.clone(),
            },
        )
        .unwrap();
    let db = crate::fsdb::FsDb::open(rig.store.root()).unwrap();
    db.put_durable("context_projection_checkpoints", "old_safe", &pinned)
        .unwrap();
    let unpinned = store
        .control(
            &catalog,
            pinned.revision,
            &UserControl::Unpin {
                fragment_id: id.clone(),
            },
        )
        .unwrap();
    store.checkpoint(session, "old:safe").unwrap();
    assert!(db
        .get_bounded::<ProjectionState>(
            "context_projection_checkpoints",
            "old:safe",
            MAX_STATE_BYTES
        )
        .is_err());
    store
        .restore_checkpoint(session, session, Some("old_safe"))
        .unwrap();
    assert!(store.read(session).unwrap().pins.contains(&id));
    assert!(
        store.checkpoint(session, "old:safe").is_err(),
        "已有时点不可覆盖"
    );
    store
        .restore_checkpoint(session, session, Some("old:safe"))
        .unwrap();
    let state = store.read(session).unwrap();
    assert!(!state.pins.contains(&id));
    assert!(state.revision > unpinned.revision);
    let other = rig.store.create_session("independent", "fixture").unwrap();
    assert!(store
        .restore_checkpoint(&other.id, &other.id, Some("old_safe"))
        .is_err());
    store
        .restore_checkpoint(&other.id, &other.id, Some("old:safe"))
        .unwrap();
    assert_eq!(store.read(&other.id).unwrap().revision, 0);
}

#[test]
fn legacy_summary_requires_the_exact_covered_prefix_and_invalidates_old_requests() {
    let rig = Rig::new();
    let session = &rig.session.id;
    let row = rig
        .store
        .add_message(
            session,
            MessageRole::User,
            None,
            vec![Statement::new(SpeechTag::要求, "one surviving row")],
        )
        .unwrap();
    let version = request::source_version(&rig.store, session).unwrap();
    for (count, cursor) in [(1, None), (1, Some("missing")), (2, Some(row.id.as_str()))] {
        rig.store
            .update_compaction_cursor(session, "summary with unavailable originals", count, cursor)
            .unwrap();
        let reopened = Store::open(rig.store.root()).unwrap();
        assert_ne!(
            request::source_version(&reopened, session).unwrap(),
            version
        );
        let value = service::view(&reopened, session, true, None).unwrap();
        let legacy = &value["fragments"][0];
        assert_eq!(legacy["source"]["sourceRef"], "legacy-summary");
        assert_eq!(legacy["originalAvailable"], false);
        assert_eq!(legacy["applied"], false);
        let id = legacy["source"]["fragmentId"].as_str().unwrap();
        let detail = service::view(&reopened, session, true, Some(id)).unwrap();
        assert_eq!(detail["originalAvailable"], false);
        assert!(detail["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("legacy-summary"));
        assert_eq!(reopened.context_source_messages(session).unwrap().len(), 1);
    }
    rig.store
        .update_compaction_cursor(session, "redundant summary", 1, Some(&row.id))
        .unwrap();
    let view = service::view(&rig.store, session, true, None).unwrap();
    assert_eq!(view["fragments"].as_array().unwrap().len(), 1);
    assert_eq!(view["fragments"][0]["source"]["sourceRef"], row.id);
    assert_eq!(view["fragments"][0]["originalAvailable"], true);
}

#[test]
fn disabled_view_and_lost_wire_body_do_not_erase_history_or_claim_recovery() {
    let rig = Rig::new();
    let session = &rig.session.id;
    let mut catalog = duplicate_catalog(session);
    ProtectionSnapshot::read(&rig.store, session)
        .apply(&mut catalog)
        .unwrap();
    let id = candidate(&catalog).info.fragment_id.clone();
    let projection = rig.service();
    projection.remember_wire(&catalog).unwrap();
    let revision = projection.read(session).unwrap().revision;
    let state = projection
        .apply(
            &catalog,
            revision,
            &[proposal(candidate(&catalog), ProjectionAction::Exclude)],
            "automatic",
        )
        .unwrap();
    let original = projection.wire_source(session, &id).unwrap();
    let reopened = Store::open(rig.store.root()).unwrap();
    for enabled in [true, false, true] {
        let view = service::view(&reopened, session, enabled, None).unwrap();
        let item = view["fragments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["source"]["fragmentId"] == id)
            .unwrap();
        assert_eq!(item["applied"], enabled);
        assert_eq!(item["originalAvailable"], true);
        assert_eq!(
            view["history"],
            serde_json::to_value(&state.history).unwrap()
        );
        assert_eq!(
            digest(&projection.wire_source(session, &id).unwrap()).unwrap(),
            digest(&original).unwrap()
        );
        assert_eq!(
            digest(&projection.read(session).unwrap()).unwrap(),
            digest(&state).unwrap()
        );
    }
    let key = digest(&(session, &id)).unwrap();
    let path = PathBuf::from(reopened.root())
        .join("context_fragment_sources")
        .join(format!("{key}.json"));
    std::fs::remove_file(path).unwrap();
    let view = service::view(&reopened, session, true, None).unwrap();
    let item = view["fragments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["source"]["fragmentId"] == id)
        .unwrap();
    assert_eq!(item["applied"], false);
    assert_eq!(item["originalAvailable"], false);
    assert!(service::view(&reopened, session, true, Some(&id)).is_err());
    assert!(projection
        .control(
            &catalog,
            state.revision,
            &UserControl::Restore { fragment_id: id }
        )
        .is_err());
    assert!(projection.remember_wire(&catalog).is_err());
    assert_eq!(
        digest(&projection.read(session).unwrap()).unwrap(),
        digest(&state).unwrap()
    );
}

#[tokio::test]
async fn execution_views_do_not_inherit_parent_material_or_manual_control_rights() {
    let rig = Rig::new();
    let mut parent = duplicate_catalog(&rig.session.id);
    ProtectionSnapshot::read(&rig.store, &rig.session.id)
        .apply(&mut parent)
        .unwrap();
    execution::scope("same-agent", &rig.session.id, "parent-trace", async {
        let source = request::source_version(&rig.store, &rig.session.id);
        #[cfg(not(unix))]
        {
            assert!(source.is_err());
            execution::remember("same-agent", parent.clone(), "unverifiable".into());
            assert!(execution::tool(
                &rig.store,
                "same-agent",
                "parent-trace",
                "context_view",
                &json!({})
            )
            .is_err());
        }
        #[cfg(unix)]
        execution::remember("same-agent", parent, source.unwrap());
        #[cfg(unix)]
        assert!(execution::tool(
            &rig.store,
            "same-agent",
            "parent-trace",
            "context_view",
            &json!({})
        )
        .is_ok());
        assert!(execution::tool(
            &rig.store,
            "same-agent",
            "parent-trace",
            "context_view",
            &json!({"sessionId":"other"})
        )
        .is_err());
        assert!(execution::tool(
            &rig.store,
            "same-agent",
            "parent-trace",
            "context_prune",
            &json!({"expectedRevision":0,"command":{"action":"pin","fragmentId":"anything"}})
        )
        .is_err());
        execution::scope("same-agent", &rig.session.id, "child-trace", async {
            assert!(execution::tool(
                &rig.store,
                "same-agent",
                "child-trace",
                "context_view",
                &json!({})
            )
            .is_err());
        })
        .await;
        assert!(execution::tool(
            &rig.store,
            "other-agent",
            "parent-trace",
            "context_view",
            &json!({})
        )
        .is_err());
        rig.store
            .add_message(
                &rig.session.id,
                MessageRole::User,
                None,
                vec![Statement::report("new input")],
            )
            .unwrap();
        assert!(execution::tool(
            &rig.store,
            "same-agent",
            "parent-trace",
            "context_view",
            &json!({})
        )
        .is_err());
    })
    .await;
}
