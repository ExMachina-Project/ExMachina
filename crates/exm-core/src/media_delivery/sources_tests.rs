//! 未运行的隔离回归；不证明平台交付或真实模型验收。
use super::*;

struct Temp(std::path::PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("media-sources-{}", crate::types::new_id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn 展示排空不丢来源且归档后队列重现不会重复计数() {
    let temp = Temp::new();
    let db = FsDb::open(&temp.0).unwrap();
    let row =
        json!({"path":"result.txt","kind":"file","sourceSession":"original","executionId":"task"});
    db.append_line_durable("session_outbox", "original", &row)
        .unwrap();
    let drained = drain(&db, "original").unwrap();
    assert_eq!(drained[0]["sourceSession"], "original");
    assert!(snapshot(&db, "original").unwrap().is_empty());
    assert_eq!(inventory(&db, "original").unwrap().len(), 1);
    // Simulate a crash after archive fsync but before consuming the queue.
    db.append_line_durable("session_outbox", "original", &row)
        .unwrap();
    assert_eq!(inventory(&db, "original").unwrap().len(), 1);
    assert_eq!(drain(&db, "original").unwrap().len(), 1);
    assert_eq!(inventory(&db, "original").unwrap().len(), 1);
    assert!(inventory(&db, "other").unwrap().is_empty());
}

#[test]
fn 旧事件必须匹配完整封套与显式原来源_不推断父子归属() {
    let temp = Temp::new();
    let db = FsDb::open(&temp.0).unwrap();
    let event = |outer: &str, inner: &str, source: Option<&str>, path: &str| {
        let mut row = json!({"path":path,"kind":"file"});
        if let Some(source) = source {
            row["sourceSession"] = json!(source);
        }
        json!({"sessionId":outer,"type":"event","payload":{"sessionId":inner,"type":"run.finished","payload":{"artifacts":[row]}}})
    };
    for row in [
        event("other", "original", Some("original"), "outer.txt"),
        event("original", "other", Some("original"), "inner.txt"),
        event("original", "original", Some("child"), "private.txt"),
        event("original", "original", None, "legacy-ambiguous.txt"),
        event("original", "original", Some("original"), "owned.txt"),
    ] {
        db.append_line_durable("events", "original", &row).unwrap();
    }
    let rows = inventory(&db, "original").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["path"], "owned.txt");
}

#[test]
fn 损坏归档或跨域行不会被排空吞掉_完整日志不跳过半行() {
    let temp = Temp::new();
    let db = FsDb::open(&temp.0).unwrap();
    for source in [json!("private"), json!(42), Value::Null] {
        db.put_durable(
            "session_media_sources",
            "original",
            &vec![json!({"path":"private.txt","sourceSession":source})],
        )
        .unwrap();
        assert!(inventory(&db, "original").is_err());
    }
    db.put_durable("session_media_sources", "original", &Vec::<Value>::new())
        .unwrap();
    db.append_line_durable(
        "session_outbox",
        "original",
        &json!({"path":"safe.txt","sourceSession":"original"}),
    )
    .unwrap();
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(temp.0.join("session_outbox/original.jsonl"))
        .unwrap()
        .write_all(b"{\"path\":")
        .unwrap();
    assert!(drain(&db, "original").is_err());
    assert!(inventory(&db, "original").is_err());
    let archived: Vec<Value> = db
        .get_bounded("session_media_sources", "original", MAX_SOURCE_BYTES)
        .unwrap()
        .unwrap();
    assert!(archived.is_empty(), "不把不完整队列归档成成功");
}

#[test]
fn json与sqlite原会话登记_排空_重开均保留同一来源边界() {
    let temp = Temp::new();
    let workspace = temp.0.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("result.txt"), b"isolated result").unwrap();
    let json = crate::store::Store::open(temp.0.join("json")).unwrap();
    let session = json
        .create_session_in("fixture", "default", Some(workspace.display().to_string()))
        .unwrap();
    let sqlite = crate::store_sqlite::SqliteStore::open(temp.0.join("sqlite")).unwrap();
    sqlite.insert_session(&session).unwrap();
    json.outbox_push(&session.id, "file", "result.txt", "fixture")
        .unwrap();
    sqlite
        .outbox_push(&session.id, "file", "result.txt", "fixture")
        .unwrap();
    assert_eq!(
        json.outbox_drain_with_children(&session.id).unwrap().len(),
        1
    );
    assert_eq!(
        sqlite
            .outbox_drain_with_children(&session.id)
            .unwrap()
            .len(),
        1
    );
    let left = json.media_artifact_sources(&session.id).unwrap();
    let right = sqlite.media_artifact_sources(&session.id).unwrap();
    assert_eq!(left[0]["media"], right[0]["media"]);
    assert_eq!(left[0]["sourceSession"], right[0]["sourceSession"]);
    drop(json);
    drop(sqlite);
    let json = crate::store::Store::open(temp.0.join("json")).unwrap();
    let sqlite = crate::store_sqlite::SqliteStore::open(temp.0.join("sqlite")).unwrap();
    assert_eq!(json.media_artifact_sources(&session.id).unwrap().len(), 1);
    assert_eq!(sqlite.media_artifact_sources(&session.id).unwrap().len(), 1);
}

#[test]
fn 归档失败不消费展示队列_队列清理失败后仍能完整恢复且去重() {
    let temp = Temp::new();
    let db = FsDb::open(&temp.0).unwrap();
    let row =
        json!({"path":"result.txt","kind":"file","sourceSession":"original","executionId":"task"});
    db.append_line_durable("session_outbox", "original", &row)
        .unwrap();
    std::fs::create_dir_all(temp.0.join("session_media_sources/original.json")).unwrap();
    assert!(drain(&db, "original").is_err());
    assert_eq!(snapshot(&db, "original").unwrap(), vec![row.clone()]);
    std::fs::remove_dir(temp.0.join("session_media_sources/original.json")).unwrap();
    assert!(drain_then(&db, "original", || anyhow::bail!(
        "isolated queue-clear failure"
    ))
    .is_err());
    assert_eq!(snapshot(&db, "original").unwrap(), vec![row]);
    assert_eq!(archive(&db, "original").unwrap().len(), 1);
    assert_eq!(inventory(&db, "original").unwrap().len(), 1);
    assert_eq!(drain(&db, "original").unwrap().len(), 1);
    assert_eq!(inventory(&db, "original").unwrap().len(), 1);
}

#[test]
fn 空展示队列不能隐藏坏归档_满额来源不删除旧证据腾槽() {
    let temp = Temp::new();
    let db = FsDb::open(&temp.0).unwrap();
    std::fs::create_dir_all(temp.0.join("session_media_sources")).unwrap();
    std::fs::write(temp.0.join("session_media_sources/original.json"), b"{half").unwrap();
    assert!(snapshot(&db, "original").unwrap().is_empty());
    assert!(drain(&db, "original").is_err());
    let rows: Vec<_> = (0..MAX_SOURCES).map(|index| json!({"path":format!("result-{index}.txt"),"kind":"file","sourceSession":"original"})).collect();
    db.put_durable("session_media_sources", "original", &rows)
        .unwrap();
    assert!(push(&db, "original", None, "file", "overflow.txt", "").is_err());
    assert!(snapshot(&db, "original").unwrap().is_empty());
    assert_eq!(archive(&db, "original").unwrap(), rows);
}

#[test]
fn 来源行的类型说明和嵌入产物字段损坏时整批拒绝_不降级为空目录() {
    let temp = Temp::new();
    let db = FsDb::open(&temp.0).unwrap();
    for row in [
        json!({"path":"safe.txt","kind":"unknown","sourceSession":"original"}),
        json!({"path":"safe.txt","kind":"file","caption":"坏\n说明","sourceSession":"original"}),
        json!({"path":"safe.txt","kind":"file","sourceSession":"original","media":{"sourceSession":"original","path":"safe.txt"}}),
    ] {
        db.put_durable("session_media_sources", "original", &vec![row])
            .unwrap();
        assert!(inventory(&db, "original").is_err());
        assert!(snapshot(&db, "original").unwrap().is_empty());
    }
}

#[test]
fn 来源行显式执行归属时间和交付状态损坏时拒绝_缺省旧字段仍兼容() {
    let temp = Temp::new();
    let db = FsDb::open(&temp.0).unwrap();
    let base = json!({"path":"safe.txt","kind":"file","sourceSession":"original"});
    db.put_durable("session_media_sources", "original", &vec![base.clone()])
        .unwrap();
    assert_eq!(archive(&db, "original").unwrap(), vec![base]);
    for (field, value) in [
        ("executionId", json!(42)),
        ("at", json!("bad\nclock")),
        ("deliveryState", json!("sent")),
    ] {
        let mut row = json!({"path":"safe.txt","kind":"file","sourceSession":"original"});
        row[field] = value;
        db.put_durable("session_media_sources", "original", &vec![row])
            .unwrap();
        assert!(
            inventory(&db, "original").is_err(),
            "坏字段 {field} 不应被投影"
        );
    }
}

#[test]
fn 来源行执行归属与内嵌产物任务不一致时拒绝() {
    let temp = Temp::new();
    let db = FsDb::open(&temp.0).unwrap();
    let workspace = temp.0.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("safe.txt"), b"safe").unwrap();
    let store = crate::store::Store::open(temp.0.join("store")).unwrap();
    let session = store
        .create_session_in("fixture", "default", Some(workspace.display().to_string()))
        .unwrap();
    let artifact =
        crate::media_delivery::inspect(&session, Some("task-a".into()), "safe.txt", "file")
            .unwrap()
            .0;
    let mut row = json!({"path":"safe.txt","kind":"file","sourceSession":session.id.clone(),"media":serde_json::to_value(&artifact).unwrap()});
    row["executionId"] = json!("task-b");
    db.put_durable("session_media_sources", &session.id, &vec![row])
        .unwrap();
    assert!(inventory(&db, &session.id).is_err());
}

#[test]
fn json与sqlite删除会话先归档并退役来源_迟到登记和重开不恢复旧权() {
    let temp = Temp::new();
    let workspace = temp.0.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("result.txt"), b"isolated result").unwrap();
    let json = crate::store::Store::open(temp.0.join("json")).unwrap();
    let session = json
        .create_session_in("fixture", "default", Some(workspace.display().to_string()))
        .unwrap();
    let sqlite = crate::store_sqlite::SqliteStore::open(temp.0.join("sqlite")).unwrap();
    sqlite.insert_session(&session).unwrap();
    json.outbox_push(&session.id, "file", "result.txt", "fixture")
        .unwrap();
    sqlite
        .outbox_push(&session.id, "file", "result.txt", "fixture")
        .unwrap();
    json.delete_session(&session.id).unwrap();
    sqlite.delete_session(&session.id).unwrap();
    assert!(json.get_session(&session.id).unwrap().is_none());
    assert!(sqlite.get_session(&session.id).unwrap().is_none());
    for root in [temp.0.join("json"), temp.0.join("sqlite")] {
        let db = FsDb::open(root).unwrap();
        assert!(retired(&db, &session.id).unwrap());
        assert_eq!(archive(&db, &session.id).unwrap().len(), 1);
        assert!(snapshot(&db, &session.id).unwrap().is_empty());
        assert!(inventory(&db, &session.id).is_err());
    }
    assert!(json
        .outbox_push(&session.id, "file", "result.txt", "late")
        .is_err());
    assert!(sqlite
        .outbox_push(&session.id, "file", "result.txt", "late")
        .is_err());
    drop(json);
    drop(sqlite);
    let json = crate::store::Store::open(temp.0.join("json")).unwrap();
    let sqlite = crate::store_sqlite::SqliteStore::open(temp.0.join("sqlite")).unwrap();
    // 即使低层存储重新写入同一会话ID，来源墓碑也不能成为新读取权。
    assert!(json.insert_session(&session).is_err());
    FsDb::open(json.root())
        .unwrap()
        .put("sessions", &session.id, &session)
        .unwrap();
    assert!(json.session_source_generation(&session).is_err());
    assert!(sqlite.insert_session(&session).is_err());
    assert!(sqlite.get_session(&session.id).unwrap().is_none());
    assert!(json
        .outbox_push(&session.id, "file", "result.txt", "reopened")
        .is_err());
    assert!(sqlite
        .outbox_push(&session.id, "file", "result.txt", "reopened")
        .is_err());
    assert!(json.media_artifact_sources(&session.id).is_err());
    assert!(sqlite.media_artifact_sources(&session.id).is_err());
}

#[test]
fn 原生截图目录可登记真实图片_跨域坏队列不作为快照返回() {
    let temp = Temp::new();
    let workspace = temp.0.join("workspace");
    std::fs::create_dir_all(workspace.join(".exmachina/screenshots")).unwrap();
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([7, 41, 95])))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    std::fs::write(
        workspace.join(".exmachina/screenshots/fixture.png"),
        png.into_inner(),
    )
    .unwrap();
    let store = crate::store::Store::open(temp.0.join("data")).unwrap();
    let session = store
        .create_session_in("fixture", "default", Some(workspace.display().to_string()))
        .unwrap();
    store
        .outbox_push(
            &session.id,
            "image",
            ".exmachina/screenshots/fixture.png",
            "local screenshot",
        )
        .unwrap();
    let rows = store.outbox_snapshot(&session.id).unwrap();
    assert_eq!(rows[0]["media"]["previewCapability"], "inline_image");
    assert_eq!(rows[0]["sourceSession"], session.id);
    let db = FsDb::open(temp.0.join("data")).unwrap();
    db.append_line_durable(
        "session_outbox",
        &session.id,
        &json!({"path":"private.txt","sourceSession":"other"}),
    )
    .unwrap();
    assert!(store.outbox_snapshot(&session.id).is_err());
    assert!(store.outbox_drain(&session.id).is_err());
}

#[test]
fn json与sqlite入站来源由宿主绑定_追加不覆盖_分叉保留原归属且拒绝重标记() {
    let temp = Temp::new();
    let json = crate::store::Store::open(temp.0.join("json")).unwrap();
    let sqlite = crate::store_sqlite::SqliteStore::open(temp.0.join("sqlite")).unwrap();
    let original = json.create_session("inbound", "default").unwrap();
    let fork = json.create_session("fork", "default").unwrap();
    sqlite.insert_session(&original).unwrap();
    sqlite.insert_session(&fork).unwrap();
    let item = |name: &str| crate::types::InboundAttachment {
        kind: "file".into(),
        path: format!("inbox/{name}.txt"),
        name: format!("{name}.txt"),
        source_session: None,
    };
    let json_message = json
        .add_message(&original.id, crate::types::MessageRole::User, None, vec![])
        .unwrap();
    let sqlite_message = sqlite
        .add_message(&original.id, crate::types::MessageRole::User, None, vec![])
        .unwrap();
    for name in ["one", "two"] {
        json.attach_inbound(&original.id, &json_message.id, vec![item(name)]);
        sqlite.attach_inbound(&original.id, &sqlite_message.id, vec![item(name)]);
    }
    let first = json.list_messages(&original.id, 0).unwrap();
    let second = sqlite.list_messages(&original.id, 0).unwrap();
    assert_eq!(first[0].attachments.len(), 2);
    assert_eq!(first[0].attachments, second[0].attachments);
    assert!(first[0]
        .attachments
        .iter()
        .all(|item| item.source_session.as_deref() == Some(original.id.as_str())));
    json.copy_messages_prefix(&original.id, &fork.id, 1)
        .unwrap();
    sqlite
        .copy_messages_prefix(&original.id, &fork.id, 1)
        .unwrap();
    let first = json.list_messages(&fork.id, 0).unwrap();
    let second = sqlite.list_messages(&fork.id, 0).unwrap();
    assert_eq!(first[0].attachments, second[0].attachments);
    assert!(first[0]
        .attachments
        .iter()
        .all(|item| item.source_session.as_deref() == Some(original.id.as_str())));
    json.attach_inbound(&fork.id, &first[0].id, first[0].attachments.clone());
    sqlite.attach_inbound(&fork.id, &second[0].id, second[0].attachments.clone());
    assert_eq!(
        json.list_messages(&fork.id, 0).unwrap()[0]
            .attachments
            .len(),
        2
    );
    assert_eq!(
        sqlite.list_messages(&fork.id, 0).unwrap()[0]
            .attachments
            .len(),
        2
    );
}

#[test]
fn json入站回填与并发用户追加不丢消息或来源_退役后保留历史但不再授权() {
    let temp = Temp::new();
    let store = std::sync::Arc::new(crate::store::Store::open(&temp.0).unwrap());
    let session = store.create_session("inbound append", "default").unwrap();
    let original = store
        .add_message(&session.id, crate::types::MessageRole::User, None, vec![])
        .unwrap();
    let mut writers = Vec::new();
    for index in 0..16 {
        let store = store.clone();
        let session = session.id.clone();
        let message = original.id.clone();
        writers.push(std::thread::spawn(move || {
            store
                .add_message(&session, crate::types::MessageRole::User, None, vec![])
                .unwrap();
            store.attach_inbound(
                &session,
                &message,
                vec![crate::types::InboundAttachment {
                    kind: "file".into(),
                    path: format!("inbox/{index}.txt"),
                    name: format!("{index}.txt"),
                    source_session: None,
                }],
            );
        }));
    }
    for writer in writers {
        writer.join().unwrap();
    }
    let messages = store.inbound_source_messages(&session.id).unwrap();
    assert_eq!(messages.len(), 17);
    let source = messages
        .iter()
        .find(|message| message.id == original.id)
        .unwrap();
    assert_eq!(source.attachments.len(), 16);
    assert!(source
        .attachments
        .iter()
        .all(|attachment| attachment.source_session.as_deref() == Some(session.id.as_str())));
    store.delete_session(&session.id).unwrap();
    assert!(store.insert_session(&session).is_err());
    FsDb::open(store.root())
        .unwrap()
        .put("sessions", &session.id, &session)
        .unwrap();
    assert!(
        store.inbound_source_messages(&session.id).is_err(),
        "重插同ID不能恢复墓碑之前的入站来源"
    );
}

#[test]
fn json与sqlite严格附件回填如实拒绝不存在_非用户_归档和退役来源() {
    use crate::types::{InboundAttachment, MessageRole};
    let temp = Temp::new();
    let json = crate::store::Store::open(temp.0.join("json-checked")).unwrap();
    let sqlite = crate::store_sqlite::SqliteStore::open(temp.0.join("sqlite-checked")).unwrap();
    let original = json.create_session("strict inbound", "default").unwrap();
    sqlite.insert_session(&original).unwrap();
    let item = || {
        vec![InboundAttachment {
            kind: "file".into(),
            path: "inbox/file.txt".into(),
            name: "file.txt".into(),
            source_session: None,
        }]
    };
    assert!(json
        .attach_inbound_checked(&original.id, "missing", item())
        .is_err());
    assert!(sqlite
        .attach_inbound_checked(&original.id, "missing", item())
        .is_err());
    let first = json
        .add_message(&original.id, MessageRole::Orchestrator, None, vec![])
        .unwrap();
    let second = sqlite
        .add_message(&original.id, MessageRole::Orchestrator, None, vec![])
        .unwrap();
    assert!(json
        .attach_inbound_checked(&original.id, &first.id, item())
        .is_err());
    assert!(sqlite
        .attach_inbound_checked(&original.id, &second.id, item())
        .is_err());
    let first = json
        .add_message(&original.id, MessageRole::User, None, vec![])
        .unwrap();
    let second = sqlite
        .add_message(&original.id, MessageRole::User, None, vec![])
        .unwrap();
    json.attach_inbound_checked(&original.id, &first.id, item())
        .unwrap();
    sqlite
        .attach_inbound_checked(&original.id, &second.id, item())
        .unwrap();
    json.truncate_messages(&original.id, 0).unwrap();
    sqlite.truncate_messages(&original.id, 0).unwrap();
    assert!(json
        .attach_inbound_checked(&original.id, &first.id, item())
        .is_err());
    assert!(sqlite
        .attach_inbound_checked(&original.id, &second.id, item())
        .is_err());
    json.delete_session(&original.id).unwrap();
    sqlite.delete_session(&original.id).unwrap();
    assert!(json.insert_session(&original).is_err());
    FsDb::open(json.root())
        .unwrap()
        .put("sessions", &original.id, &original)
        .unwrap();
    assert!(sqlite.insert_session(&original).is_err());
    assert!(json
        .attach_inbound_checked(&original.id, &first.id, item())
        .is_err());
    assert!(sqlite
        .attach_inbound_checked(&original.id, &second.id, item())
        .is_err());
}
