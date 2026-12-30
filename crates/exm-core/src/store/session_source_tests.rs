//! 仅编写的FsDb来源代际隔离回归，未运行；不启动模型、进程、网络或Core。
use super::*;
use crate::types::{GroupMeta, GroupType};
use serde_json::json;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = PathBuf::from("/tmp/opencode")
            .join(format!("session-source-{}", crate::types::new_id()));
        std::fs::create_dir_all(path.join("data")).unwrap();
        Self(path)
    }
    fn data(&self) -> PathBuf {
        self.0.join("data")
    }
    fn open(&self) -> Store {
        Store::open(self.data()).unwrap()
    }
    fn proof(&self, id: &str) -> PathBuf {
        self.data().join(COLLECTION).join(format!("{id}.json"))
    }
    fn session(&self, id: &str) -> PathBuf {
        self.data().join("sessions").join(format!("{id}.json"))
    }
    fn alias(&self) -> Store {
        let alias = self.0.join("data-alias");
        if std::fs::symlink_metadata(&alias).is_err() {
            std::os::unix::fs::symlink(self.data(), &alias).unwrap();
        }
        Store::open(alias.join(".")).unwrap()
    }
    fn proofs(&self) -> (Vec<u8>, Vec<u8>) {
        (
            std::fs::read(self.proof(REGISTRY)).unwrap(),
            std::fs::read(self.proof(MARKER)).unwrap(),
        )
    }
    fn restore(&self, proofs: &(Vec<u8>, Vec<u8>)) {
        std::fs::write(self.proof(REGISTRY), &proofs.0).unwrap();
        std::fs::write(self.proof(MARKER), &proofs.1).unwrap();
    }
    fn registry(&self) -> Registry {
        serde_json::from_slice(&std::fs::read(self.proof(REGISTRY)).unwrap()).unwrap()
    }
    fn marker(&self) -> Marker {
        serde_json::from_slice(&std::fs::read(self.proof(MARKER)).unwrap()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn session(id: &str) -> Session {
    serde_json::from_value(json!({"id":id,"title":"isolated source","status":"active","groupId":"source-group",
        "workspace":"/isolated/project-a","memoryPartition":"A","createdAt":"2026-01-01T00:00:00Z",
        "updatedAt":"2026-01-01T00:00:00Z","ledger":crate::types::SessionLedger::default(),"groupSnapshot":{
            "id":"source-group","name":"Original group","description":"Original snapshot","createdAt":"2025-01-01T00:00:00Z"}})).unwrap()
}

fn admitted(f: &Fixture) -> (Store, Session, String) {
    let store = f.open();
    let source = session("source-original");
    store
        .put_session_with_source_generation(&source, false)
        .unwrap();
    let generation = store.session_source_generation(&source).unwrap();
    (store, source, generation)
}

fn assert_closed(store: &Store, source: &Session) {
    assert!(store.session_source_generation(source).is_err());
    assert!(store
        .put_session_with_source_generation(source, false)
        .is_err());
}

#[test]
fn 新_session耐久接纳产生稳定64hex_不要求账本消息动作锁或执行身份() {
    let f = Fixture::new();
    let store = f.open();
    let original = session("source-original");
    let _ledger = store.ledger_lock.lock();
    let _messages = store.message_lock.lock();
    let _actions = store.action_lock.lock();
    store
        .put_session_with_source_generation(&original, false)
        .unwrap();
    let generation = store.session_source_generation(&original).unwrap();
    assert!(hex(&generation));
    assert_eq!(
        generation,
        store.session_source_generation(&original).unwrap()
    );
    let registry = f.registry();
    assert!(uuid(&registry.root));
    assert_eq!(registry.revision, 1);
    assert_eq!(registry.sessions.len(), 1);
    assert_eq!(registry.sessions[&original.id].revision, 1);
    assert!(uuid(&registry.sessions[&original.id].nonce));
    assert!(!f.marker().pending);
    let before = f.proofs();
    assert_eq!(
        store
            .db
            .get_bounded::<Session>("sessions", &original.id, MAX_SESSION_BYTES)
            .unwrap()
            .unwrap()
            .id,
        original.id
    );
    assert_eq!(f.proofs(), before, "冻结读取无落盘或标记副作用");
}

#[test]
fn 同域所有元数据写保持nonce修订根_uuid及冻结摘要_重开也不换代() {
    let f = Fixture::new();
    let (store, original, generation) = admitted(&f);
    let proofs = f.proofs();
    let mut metadata = original.clone();
    metadata.title = "new title".into();
    metadata.status = "idle".into();
    metadata.updated_at = "2026-02-01T00:00:00Z".into();
    metadata.rolling_summary = Some("summary without authority".into());
    metadata.summary_upto = Some(4);
    metadata.summary_cursor = Some("message-4".into());
    metadata.pinned = true;
    metadata.origin = Some("console".into());
    metadata.origin_label = Some("display label".into());
    metadata.last_message_preview = Some("display preview".into());
    metadata.last_active_at = Some("display time".into());
    metadata.message_count = Some(12);
    metadata.ledger.task.goal = "metadata-only goal".into();
    metadata
        .ledger
        .evidence
        .gaps
        .push("metadata-only gap".into());
    for durable in [false, true] {
        store
            .put_session_with_source_generation(&metadata, durable)
            .unwrap();
        assert_eq!(
            store.session_source_generation(&original).unwrap(),
            generation
        );
        assert_eq!(
            store.session_source_generation(&metadata).unwrap(),
            generation
        );
        assert_eq!(f.proofs(), proofs, "同域写不触碰来源registry/marker");
    }
    drop(store);
    assert_eq!(
        f.open().session_source_generation(&metadata).unwrap(),
        generation
    );
    assert_eq!(f.proofs(), proofs);
}

#[test]
fn 分区_a到_b到_a之间没有冻结读取_同值不复活原nonce() {
    let f = Fixture::new();
    let (store, original, generation) = admitted(&f);
    let old = f.registry();
    let mut other = original.clone();
    other.memory_partition = Some("B".into());
    store
        .put_session_with_source_generation(&other, false)
        .unwrap();
    store
        .put_session_with_source_generation(&original, false)
        .unwrap();
    // 两次来源变更之间没有generation读取/材料/学习/后端观察。
    let current = store.session_source_generation(&original).unwrap();
    assert_ne!(current, generation);
    let latest = f.registry();
    assert_eq!(latest.root, old.root);
    assert_eq!(latest.revision, 3);
    assert_ne!(
        latest.sessions[&original.id].nonce,
        old.sessions[&original.id].nonce
    );
    assert!(store.session_source_generation(&other).is_err());
    assert_eq!(
        store.session_source_generation(&original).unwrap(),
        current,
        "拒绝旧快照不关闭合法新头"
    );
    drop(store);
    assert_eq!(
        f.alias().session_source_generation(&original).unwrap(),
        current
    );
}

fn changed(original: &Session, field: &str) -> Session {
    let mut next = original.clone();
    match field {
        "created_at" => next.created_at = "2026-03-01T00:00:00Z".into(),
        "group_id" => next.group_id = "different-group".into(),
        "group_type" => next.group_type = GroupType::Peer,
        "group_snapshot" => {
            next.group_snapshot.as_mut().unwrap().description =
                "changed full snapshot, same group generation".into()
        }
        "snapshot_model" => {
            next.group_snapshot.as_mut().unwrap().model = Some("different-default-model".into())
        }
        "snapshot_removed" => next.group_snapshot = None,
        "workspace" => next.workspace = Some("/isolated/project-b".into()),
        "memory_partition" => next.memory_partition = Some("different-domain".into()),
        "parent_session" => next.parent_session = Some("different-parent".into()),
        "parent_upto" => next.parent_upto = Some(7),
        "collaboration_id" => next.collaboration_id = Some("private-room".into()),
        "archived_at" => next.archived_at = Some("2026-04-01T00:00:00Z".into()),
        _ => panic!("unknown isolated source axis"),
    }
    next
}

#[test]
fn 完整来源轴变更精确新快照可读_旧快照拒绝_恢复同值仍是新一代() {
    for field in [
        "created_at",
        "group_id",
        "group_type",
        "group_snapshot",
        "snapshot_model",
        "snapshot_removed",
        "workspace",
        "memory_partition",
        "parent_session",
        "parent_upto",
        "collaboration_id",
        "archived_at",
    ] {
        let f = Fixture::new();
        let (store, original, generation) = admitted(&f);
        let next = changed(&original, field);
        let (_, history) = store.registered_generation(&original).unwrap().unwrap();
        store
            .put_session_with_source_generation(&next, true)
            .unwrap();
        assert!(
            store.session_source_generation(&original).is_err(),
            "{field}"
        );
        let second = store.session_source_generation(&next).unwrap();
        assert_ne!(second, generation, "{field}");
        store
            .put_session_with_source_generation(&original, false)
            .unwrap();
        let third = store.session_source_generation(&original).unwrap();
        let (_, reopened_history) = f.alias().registered_generation(&original).unwrap().unwrap();
        assert_eq!(
            history == reopened_history,
            field == "archived_at",
            "{field}: 只有归档往返保留历史身份"
        );
        assert_ne!(third, generation, "{field}: 恢复不复活旧冻结证明");
        assert_ne!(third, second);
        assert!(store.session_source_generation(&next).is_err());
        assert_eq!(f.registry().revision, 3);
    }
}

#[test]
fn 不同_session身份各有代际_全局修订增长不使未变的其他来源换代() {
    let f = Fixture::new();
    let (store, original, generation) = admitted(&f);
    let root = f.registry().root;
    let mut second = original.clone();
    second.id = "source-second".into();
    store
        .put_session_with_source_generation(&second, false)
        .unwrap();
    assert_ne!(
        store.session_source_generation(&second).unwrap(),
        generation
    );
    assert_eq!(
        store.session_source_generation(&original).unwrap(),
        generation
    );
    let registry = f.registry();
    assert_eq!(registry.root, root);
    assert_eq!(registry.revision, 2);
    assert_eq!(registry.sessions.len(), 2);
    assert_eq!(registry.sessions[&original.id].revision, 1);
    assert_eq!(registry.sessions[&second.id].revision, 2);
}

#[test]
fn 旧_session同域metadata和同值显式insert不签发_只读失败无文档副作用() {
    let f = Fixture::new();
    let store = f.open();
    let original = session("legacy-source");
    store.db.put("sessions", &original.id, &original).unwrap();
    let mut metadata = original.clone();
    metadata.title = "legacy chat still works".into();
    metadata.updated_at = "later".into();
    for durable in [false, true] {
        store
            .put_session_with_source_generation(&metadata, durable)
            .unwrap();
    }
    store
        .put_session_with_source_generation(&original, true)
        .unwrap();
    assert!(
        !f.data().join(COLLECTION).exists(),
        "同值显式insert不迁移旧来源"
    );
    drop(store);
    let reopened = f.open();
    let before = std::fs::read(f.session(&original.id)).unwrap();
    assert!(reopened.session_source_generation(&original).is_err());
    assert!(!f.data().join(COLLECTION).exists());
    assert_eq!(std::fs::read(f.session(&original.id)).unwrap(), before);
    let alias = f.alias();
    alias
        .put_session_with_source_generation(&metadata, false)
        .unwrap();
    let mut fresh = original.clone();
    fresh.id = "fresh-after-legacy-read".into();
    alias
        .put_session_with_source_generation(&fresh, false)
        .unwrap();
    assert!(alias.session_source_generation(&fresh).is_ok());
    assert!(
        alias.session_source_generation(&original).is_err(),
        "合法缺旧证明不补签，也不关掉新来源"
    );
}

#[test]
fn 旧数据只有实际来源变更才接纳新一代_不能把当前字段补成历史同一代() {
    let f = Fixture::new();
    let store = f.open();
    let original = session("legacy-source");
    store.db.put("sessions", &original.id, &original).unwrap();
    let next = changed(&original, "memory_partition");
    store
        .put_session_with_source_generation(&next, false)
        .unwrap();
    let generation = store.session_source_generation(&next).unwrap();
    assert!(hex(&generation));
    assert!(store.session_source_generation(&original).is_err());
    store
        .put_session_with_source_generation(&original, false)
        .unwrap();
    assert_ne!(
        store.session_source_generation(&original).unwrap(),
        generation
    );
    assert_eq!(f.registry().revision, 2);
}

#[test]
fn 有效registry内未登记旧来源不补签_也不污染其他合法来源的普通聊天() {
    let f = Fixture::new();
    let (store, registered, generation) = admitted(&f);
    let legacy = session("legacy-without-record");
    store.db.put("sessions", &legacy.id, &legacy).unwrap();
    let before = f.proofs();
    let mut metadata = legacy.clone();
    metadata.title = "legacy metadata remains compatible".into();
    store
        .put_session_with_source_generation(&metadata, false)
        .unwrap();
    assert_eq!(f.proofs(), before);
    assert_eq!(
        store.session_source_generation(&registered).unwrap(),
        generation
    );
    assert!(store.session_source_generation(&legacy).is_err());
    assert_eq!(f.proofs(), before);
    assert!(f.alias().session_source_generation(&legacy).is_err());
    assert_eq!(
        f.open().session_source_generation(&registered).unwrap(),
        generation
    );
    store
        .put_session_with_source_generation(&metadata, false)
        .unwrap();
    assert_eq!(f.proofs(), before);
}

#[test]
fn 写前无效键身份或超限参数无标记_session或来源目录副作用() {
    let f = Fixture::new();
    let store = f.open();
    let original = session("source-original");
    for field in [
        "empty-id",
        "unsafe-id",
        "dot",
        "long-id",
        "created",
        "group",
        "oversized",
    ] {
        let mut invalid = original.clone();
        match field {
            "empty-id" => invalid.id.clear(),
            "unsafe-id" => invalid.id = "same:unsafe/key".into(),
            "dot" => invalid.id = "..".into(),
            "long-id" => invalid.id = "x".repeat(129),
            "created" => invalid.created_at = " ".into(),
            "group" => invalid.group_id.clear(),
            "oversized" => invalid.title = "x".repeat(MAX_SESSION_BYTES),
            _ => unreachable!(),
        }
        assert!(
            store
                .put_session_with_source_generation(&invalid, true)
                .is_err(),
            "{field}"
        );
        assert_eq!(
            std::fs::read_dir(f.data()).unwrap().count(),
            0,
            "{field}: 参数拒绝在任何落盘之前"
        );
    }
    store
        .put_session_with_source_generation(&original, false)
        .unwrap();
    let before = f.proofs();
    let session_before = std::fs::read(f.session(&original.id)).unwrap();
    let mut invalid = original.clone();
    invalid.title = "x".repeat(MAX_SESSION_BYTES);
    assert!(store
        .put_session_with_source_generation(&invalid, false)
        .is_err());
    assert_eq!(f.proofs(), before);
    assert_eq!(
        std::fs::read(f.session(&original.id)).unwrap(),
        session_before
    );
    assert!(
        store.session_source_generation(&original).is_ok(),
        "参数失败不关闭有效来源"
    );
}

#[test]
fn 代际后_session后和finish失败均保留pending_新_store别名和冷读取不清闩() {
    for existing in [false, true] {
        for stage in [
            Checkpoint::AfterGeneration,
            Checkpoint::AfterSession,
            Checkpoint::Finish,
        ] {
            let f = Fixture::new();
            let store = f.open();
            let original = session("source-original");
            if existing {
                store
                    .put_session_with_source_generation(&original, false)
                    .unwrap();
            }
            let next = changed(&original, "memory_partition");
            let error = put(&store, &next, false, &|checkpoint| {
                if checkpoint == stage {
                    bail!("isolated injected commit failure");
                }
                Ok(())
            })
            .unwrap_err();
            assert!(error
                .to_string()
                .starts_with("session_source_commit_unconfirmed:"));
            if stage == Checkpoint::Finish {
                assert!(error
                    .downcast_ref::<crate::fsdb::DurableWriteRejected>()
                    .is_some());
            }
            assert!(f.marker().pending);
            let registry = f.registry();
            assert_eq!(
                registry.sessions[&original.id].binding,
                binding(&next).unwrap()
            );
            let current = current(&store.db, &original.id).unwrap();
            if stage == Checkpoint::AfterGeneration {
                assert_eq!(
                    current
                        .as_ref()
                        .map(|session| session.memory_partition.clone()),
                    existing.then(|| original.memory_partition.clone())
                );
            } else {
                assert_eq!(current.unwrap().memory_partition, next.memory_partition);
            }
            let before = f.proofs();
            assert_closed(&store, &next);
            drop(store);
            assert_closed(&f.open(), &next);
            assert_closed(&f.alias(), &next);
            assert_eq!(f.proofs(), before);
            // 独立空内存协调状态模拟冷读取：耐久pending自身也拒绝，而非仅依赖进程关闩。
            let db = FsDb::open(f.data()).unwrap();
            let mut cold = Coordination {
                root: f.data().canonicalize().unwrap(),
                directory: Directory::open(&f.data()).unwrap(),
                source_directory: None,
                session_directory: None,
                observed: None,
                closed: false,
            };
            assert!(observe(&db, &mut cold).is_err());
            assert!(cold.closed);
            assert_eq!(f.proofs(), before);
            assert!(std::fs::read_dir(f.data().join(COLLECTION))
                .unwrap()
                .all(|entry| entry.unwrap().path().extension().unwrap() == "json"));
        }
    }
}

#[test]
fn 待核验即使人工恢复旧_uuid及nonce文件也不能经_drop或别名复活() {
    let f = Fixture::new();
    let (store, original, _) = admitted(&f);
    let old = f.proofs();
    let next = changed(&original, "workspace");
    assert!(put(&store, &next, true, &|stage| {
        if stage == Checkpoint::AfterGeneration {
            bail!("isolated failure after generation");
        }
        Ok(())
    })
    .is_err());
    f.restore(&old);
    drop(store);
    assert_closed(&f.open(), &original);
    assert_closed(&f.alias(), &original);
    assert_eq!(f.proofs(), old);
}

#[test]
fn 损坏缺失pending或回退证据不自动签发_恢复合法原文件仍保持同根关闩() {
    for fault in [
        "missing-registry",
        "missing-marker",
        "corrupt",
        "pending",
        "missing-record",
        "wrong-root",
        "revision",
        "oversized",
    ] {
        let f = Fixture::new();
        let (store, original, _) = admitted(&f);
        let good = f.proofs();
        match fault {
            "missing-registry" => std::fs::remove_file(f.proof(REGISTRY)).unwrap(),
            "missing-marker" => std::fs::remove_file(f.proof(MARKER)).unwrap(),
            "corrupt" => std::fs::write(f.proof(REGISTRY), b"{unfinished-source-evidence").unwrap(),
            "oversized" => {
                std::fs::write(f.proof(REGISTRY), vec![b' '; MAX_REGISTRY_BYTES + 1]).unwrap()
            }
            "pending" => {
                let mut marker = f.marker();
                marker.pending = true;
                std::fs::write(f.proof(MARKER), serde_json::to_vec(&marker).unwrap()).unwrap();
            }
            "wrong-root" => {
                let mut marker = f.marker();
                marker.root = crate::types::new_id();
                std::fs::write(f.proof(MARKER), serde_json::to_vec(&marker).unwrap()).unwrap();
            }
            "revision" => {
                let mut marker = f.marker();
                marker.revision = 0;
                std::fs::write(f.proof(MARKER), serde_json::to_vec(&marker).unwrap()).unwrap();
            }
            "missing-record" => {
                let mut registry = f.registry();
                registry.sessions.clear();
                let mut marker = f.marker();
                marker.registry = digest(&registry).unwrap();
                std::fs::write(f.proof(REGISTRY), serde_json::to_vec(&registry).unwrap()).unwrap();
                std::fs::write(f.proof(MARKER), serde_json::to_vec(&marker).unwrap()).unwrap();
            }
            _ => unreachable!(),
        }
        let registry_before = std::fs::read(f.proof(REGISTRY)).ok();
        let marker_before = std::fs::read(f.proof(MARKER)).ok();
        assert!(
            store.session_source_generation(&original).is_err(),
            "{fault}"
        );
        assert_eq!(std::fs::read(f.proof(REGISTRY)).ok(), registry_before);
        assert_eq!(std::fs::read(f.proof(MARKER)).ok(), marker_before);
        f.restore(&good);
        drop(store);
        assert_closed(&f.open(), &original);
        assert_closed(&f.alias(), &original);
        assert_eq!(f.proofs(), good);
    }
}

#[test]
fn 完整有效旧registry和marker回退也不复活_同值_a再现不意味着旧generation有效() {
    let f = Fixture::new();
    let (store, original, first) = admitted(&f);
    let old = f.proofs();
    let other = changed(&original, "archived_at");
    store
        .put_session_with_source_generation(&other, false)
        .unwrap();
    store
        .put_session_with_source_generation(&original, false)
        .unwrap();
    let newest = f.proofs();
    assert_ne!(store.session_source_generation(&original).unwrap(), first);
    f.restore(&old);
    assert!(store.session_source_generation(&original).is_err());
    f.restore(&newest);
    drop(store);
    assert_closed(&f.alias(), &original);
    assert_eq!(f.proofs(), newest);
}

#[test]
fn 已登记_session丢失或绕过统一写入口改绑必须拒绝_不能insert自动修复() {
    for missing in [true, false] {
        let f = Fixture::new();
        let (store, original, _) = admitted(&f);
        let proofs = f.proofs();
        let bytes = std::fs::read(f.session(&original.id)).unwrap();
        if missing {
            std::fs::remove_file(f.session(&original.id)).unwrap();
        } else {
            store
                .db
                .put("sessions", &original.id, &changed(&original, "created_at"))
                .unwrap();
        }
        assert!(store
            .put_session_with_source_generation(&original, true)
            .is_err());
        assert_eq!(f.proofs(), proofs);
        std::fs::write(f.session(&original.id), bytes).unwrap();
        assert_closed(&f.alias(), &original);
        assert_eq!(f.proofs(), proofs);
    }
}

fn seed(store: &Store, registry: &Registry, source: &Session) {
    store
        .db
        .put_durable("sessions", &source.id, source)
        .unwrap();
    store
        .db
        .put_durable(COLLECTION, REGISTRY, registry)
        .unwrap();
    store
        .db
        .put_durable(
            COLLECTION,
            MARKER,
            &Marker {
                version: VERSION,
                root: registry.root.clone(),
                revision: registry.revision,
                registry: digest(registry).unwrap(),
                pending: false,
            },
        )
        .unwrap();
}

#[test]
fn 已满来源数和修订溢出在写前拒绝_不删除证据不换根_uuid且metadata仍可写() {
    for full in [true, false] {
        let f = Fixture::new();
        let store = f.open();
        let original = session("source-original");
        let mut registry = Registry {
            version: VERSION,
            root: crate::types::new_id(),
            revision: if full { MAX_SESSIONS as u64 } else { u64::MAX },
            sessions: BTreeMap::new(),
        };
        registry.sessions.insert(
            original.id.clone(),
            SourceRecord {
                binding: binding(&original).unwrap(),
                nonce: crate::types::new_id(),
                revision: registry.revision,
                history_nonce: None,
            },
        );
        if full {
            for index in 1..MAX_SESSIONS {
                registry.sessions.insert(
                    format!("retained-source-{index}"),
                    SourceRecord {
                        binding: "a".repeat(64),
                        nonce: crate::types::new_id(),
                        revision: index as u64,
                        history_nonce: None,
                    },
                );
            }
        }
        seed(&store, &registry, &original);
        let proofs = f.proofs();
        let bytes = std::fs::read(f.session(&original.id)).unwrap();
        let mut next = changed(&original, "memory_partition");
        if full {
            next.id = "not-admitted-source".into();
        }
        assert!(store
            .put_session_with_source_generation(&next, true)
            .is_err());
        assert_eq!(f.proofs(), proofs);
        assert_eq!(std::fs::read(f.session(&original.id)).unwrap(), bytes);
        assert!(!f.session("not-admitted-source").exists());
        let generation = store.session_source_generation(&original).unwrap();
        let mut metadata = original.clone();
        metadata.title = "metadata despite full generation ledger".into();
        store
            .put_session_with_source_generation(&metadata, false)
            .unwrap();
        assert_eq!(
            store.session_source_generation(&metadata).unwrap(),
            generation
        );
        assert_eq!(f.proofs(), proofs);
    }
}

#[test]
fn 路径别名共享独立锁与代际_源目录及_session目录改向或替换不能误跟随() {
    for name in [COLLECTION, "sessions"] {
        let f = Fixture::new();
        let (store, original, generation) = admitted(&f);
        let alias = f.alias();
        assert_eq!(
            alias.session_source_generation(&original).unwrap(),
            generation
        );
        let first = coordination(&store.db).unwrap();
        let second = coordination(&alias.db).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        {
            let _guard = first.lock();
            assert!(second.try_lock().is_none());
        }
        let original_directory = f.data().join(name);
        let moved = f.data().join(format!("{name}-original"));
        std::fs::rename(&original_directory, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &original_directory).unwrap();
        assert!(store.session_source_generation(&original).is_err());
        std::fs::remove_file(&original_directory).unwrap();
        std::fs::rename(&moved, &original_directory).unwrap();
        assert_closed(&alias, &original);
    }
}

#[test]
fn 原数据根被同路径新目录替换不重新签发_恢复原inode或新别名也不能清闩() {
    let f = Fixture::new();
    let (store, original, _) = admitted(&f);
    let moved = f.0.join("original-data");
    std::fs::rename(f.data(), &moved).unwrap();
    std::fs::create_dir(f.data()).unwrap();
    assert!(store.session_source_generation(&original).is_err());
    assert_eq!(std::fs::read_dir(f.data()).unwrap().count(), 0);
    std::fs::remove_dir(f.data()).unwrap();
    std::fs::rename(moved, f.data()).unwrap();
    drop(store);
    assert_closed(&f.open(), &original);
    assert_closed(&f.alias(), &original);
}

#[test]
fn 空来源目录不当作首次使用_已存在但证据不完整的根不能自动初始化() {
    let f = Fixture::new();
    let store = f.open();
    let original = session("source-original");
    std::fs::create_dir(f.data().join(COLLECTION)).unwrap();
    assert!(store
        .put_session_with_source_generation(&original, false)
        .is_err());
    assert!(!f.session(&original.id).exists());
    assert_eq!(
        std::fs::read_dir(f.data().join(COLLECTION))
            .unwrap()
            .count(),
        0
    );
    assert_closed(&f.alias(), &original);
}

#[test]
fn 写入完成前外部改动被_fs_db最后同步复核拒绝_保留pending而非发布ready() {
    let f = Fixture::new();
    let (store, original, _) = admitted(&f);
    let next = changed(&original, "memory_partition");
    let error = put(&store, &next, false, &|stage| {
        if stage == Checkpoint::AfterGeneration {
            let mut interference = original.clone();
            interference.title = "external metadata changed during commit".into();
            store.db.put("sessions", &original.id, &interference)?;
        }
        Ok(())
    })
    .unwrap_err();
    assert!(error
        .downcast_ref::<crate::fsdb::DurableWriteRejected>()
        .is_some());
    assert!(f.marker().pending);
    let actual = current(&store.db, &original.id).unwrap().unwrap();
    assert_eq!(actual.memory_partition, original.memory_partition);
    assert_closed(&f.alias(), &actual);
}

#[test]
fn 冻结来源不依赖新增_learning_source_scope字段_完整嵌套组快照参与摘要() {
    let f = Fixture::new();
    let (store, original, generation) = admitted(&f);
    let mut next = original.clone();
    let mut group: GroupMeta = next.group_snapshot.take().unwrap();
    group.primary = Some("different-primary".into());
    next.group_snapshot = Some(group);
    store
        .put_session_with_source_generation(&next, false)
        .unwrap();
    assert_ne!(store.session_source_generation(&next).unwrap(), generation);
    assert!(store.session_source_generation(&original).is_err());
}

#[test]
fn 一个干净宿主内累计256根满额拒绝257根_已知根与永久关闭闩均不淘汰() {
    // 本用例整体必须在一个全新libtest进程中运行；nextest只隔离用例，不隔离下面每个根。
    // 不调整cfg(test)容量、不清static池或通过Drop释放已接受的生产上限。
    let mut fixtures = Vec::new();
    let original = session("source-original");
    let mut first_generation = None;
    for index in 0..MAX_ROOTS {
        let fixture = Fixture::new();
        let store = fixture.open();
        store
            .put_session_with_source_generation(&original, false)
            .unwrap();
        let generation = store.session_source_generation(&original).unwrap();
        if index == 0 {
            first_generation = Some(generation);
            // 创建真实pending关闭链，随后恢复旧文件仍不准读取；额度不能靠回收此根腾出。
            let proofs = fixture.proofs();
            let mut marker = fixture.marker();
            marker.pending = true;
            store.db.put_durable(COLLECTION, MARKER, &marker).unwrap();
            assert!(store.session_source_generation(&original).is_err());
            fixture.restore(&proofs);
            assert_closed(&fixture.alias(), &original);
        }
        fixtures.push(fixture);
    }
    let denied = Fixture::new();
    let store = denied.open();
    let error = store
        .put_session_with_source_generation(&original, false)
        .unwrap_err();
    assert!(
        error.to_string().contains("进程来源根协调器已满"),
        "{error:#}"
    );
    assert!(!denied.data().join(COLLECTION).exists());
    assert!(!denied.session(&original.id).exists());
    let healthy = fixtures.last().unwrap().open();
    let generation = healthy.session_source_generation(&original).unwrap();
    let mut metadata = original.clone();
    metadata.title = "known root remains writable at root capacity".into();
    healthy
        .put_session_with_source_generation(&metadata, false)
        .unwrap();
    assert_eq!(
        healthy.session_source_generation(&metadata).unwrap(),
        generation
    );
    assert_ne!(Some(generation), first_generation);
    assert_closed(&fixtures[0].open(), &original);
}

#[test]
fn 一个干净宿主内1024个路径别名满额拒绝第1025个_原根仍合法且关闭闩不被替换() {
    let fixture = Fixture::new();
    let (store, original, generation) = admitted(&fixture);
    // 首个规范根占1路径；之后1023个真实symlink各只增加一个raw别名，同一inode不占新根。
    for index in 1..MAX_ROOT_ALIASES {
        let alias = fixture.0.join(format!("distinct-alias-{index}"));
        std::os::unix::fs::symlink(fixture.data(), &alias).unwrap();
        let alias_store = Store::open(alias).unwrap();
        assert_eq!(
            alias_store.session_source_generation(&original).unwrap(),
            generation
        );
    }
    let extra = fixture.0.join("denied-extra-alias");
    std::os::unix::fs::symlink(fixture.data(), &extra).unwrap();
    let error = Store::open(extra)
        .unwrap()
        .session_source_generation(&original)
        .unwrap_err();
    assert!(error.to_string().contains("数据根别名已满"), "{error:#}");
    assert_eq!(
        store.session_source_generation(&original).unwrap(),
        generation
    );
    let mut metadata = original.clone();
    metadata.title = "existing alias remains usable at capacity".into();
    store
        .put_session_with_source_generation(&metadata, false)
        .unwrap();
    let proofs = fixture.proofs();
    let mut marker = fixture.marker();
    marker.pending = true;
    store.db.put_durable(COLLECTION, MARKER, &marker).unwrap();
    assert!(store.session_source_generation(&original).is_err());
    fixture.restore(&proofs);
    assert_closed(&fixture.open(), &metadata);
    let old_alias = Store::open(fixture.0.join("distinct-alias-1")).unwrap();
    assert_closed(&old_alias, &metadata);
}
