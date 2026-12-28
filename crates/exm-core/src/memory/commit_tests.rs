//! 记忆提交故障回归；仅编写，统一测试/构建留待全部开发结束。
use super::commit::{MemoryCommitBarrier, MAX_MEMORY_HISTORY_BYTES};
use super::*;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path =
            PathBuf::from("/tmp/opencode").join(format!("memory-commit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn draft() -> MemoryDraft {
    let mut draft = MemoryDraft::new(MemoryKind::Fact, "版本提交夹具", "原始正文 alpha");
    draft.scope = "global".into();
    draft
}

fn unconfirmed<T>(result: Result<T>) {
    let error = match result {
        Ok(_) => panic!("提交未知后不得继续提供记忆或写入"),
        Err(error) => error,
    };
    assert!(
        error.downcast_ref::<MemoryCommitUnconfirmed>().is_some(),
        "{error:#}"
    );
}

fn assert_closed(store: &MemoryStore, id: &str, directory: &Path) {
    unconfirmed(store.get_entry_public(id));
    unconfirmed(store.entries_public());
    unconfirmed(store.history(id));
    unconfirmed(store.history_snapshot(id));
    unconfirmed(store.list(None, 0));
    unconfirmed(store.list_forgotten());
    unconfirmed(store.is_forgotten(id));
    unconfirmed(store.recall("", 10, None, None, None));
    unconfirmed(store.recall("alpha", 10, None, None, None));
    unconfirmed(store.recall_with_model(
        None,
        "无命中语义兜底",
        10,
        None,
        Some(("fixture/model", &[1.0, 0.0])),
    ));
    unconfirmed(store.recent(10, None));
    unconfirmed(store.recent_in_layer(Some("member"), 10, None));
    unconfirmed(store.stats());
    unconfirmed(store.remember(&draft()));
    unconfirmed(store.update(id, None, Some("不得继续编辑"), None, None));
    unconfirmed(store.forget(id));
    unconfirmed(store.restore(id));
    unconfirmed(store.rollback(id, 1));
    unconfirmed(store.pin(id, true));
    unconfirmed(store.link(id, "another-source", "derived_from"));
    unconfirmed(store.links_of(id));
    unconfirmed(store.reindex());
    unconfirmed(store.decay(30.0, 0.05));
    unconfirmed(store.set_embedding(id, vec![1.0, 0.0]));
    unconfirmed(store.set_model_embedding(id, "fixture/model", vec![1.0, 0.0]));
    let path = directory.join("projection.md");
    std::fs::write(&path, "保留用户文件").unwrap();
    unconfirmed(store.render_memory_md(&path));
    unconfirmed(store.render_agent_memory_md("member", None, &path));
    unconfirmed(store.render_group_memory_md("group", &path));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "保留用户文件");
    let context = graph::GraphAgentContext::new(None, None, None, None).unwrap();
    unconfirmed(store.graph_recall_with_model(
        &context,
        "alpha",
        8,
        None,
        1,
        graph::GraphQueryLimits::default(),
    ));
    let query = graph::GraphQuery {
        seeds: vec![graph::GraphNodeRef::Source(id.into())],
        seed_scores: Default::default(),
        search: None,
        include_inactive: false,
        at_ms: 1,
        limits: graph::GraphQueryLimits::default(),
    };
    unconfirmed(store.graph_query_agent(&context, &query));
}

#[test]
fn 创建历史追加后失败关闭全部正文入口_同根别名和释放重开均不能清闩() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let sibling = MemoryStore::open(dir.0.join(".")).unwrap();
    *store.fail_content_at.lock() = Some(MemoryCommitBarrier::AfterHistory);
    unconfirmed(store.remember(&draft()));
    let files = std::fs::read_dir(dir.0.join(HISTORY))
        .unwrap()
        .collect::<std::io::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(files.len(), 1);
    let id = files[0]
        .path()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let before = std::fs::read(files[0].path()).unwrap();
    let rows = store
        .db
        .read_lines_complete_bounded::<MemoryHistoryRow>(HISTORY, &id, MAX_MEMORY_HISTORY_BYTES)
        .unwrap();
    assert_eq!(
        (rows.len(), rows[0].version, rows[0].change.as_str()),
        (1, 1, "created")
    );
    assert!(store.db.get::<MemoryEntry>(ENTRIES, &id).unwrap().is_none());
    assert_closed(&store, &id, &dir.0);
    assert_closed(&sibling, &id, &dir.0);
    drop(sibling);
    drop(store);
    let reopened = MemoryStore::open(&dir.0).unwrap();
    assert_closed(&reopened, &id, &dir.0);
    assert_eq!(
        std::fs::read(files[0].path()).unwrap(),
        before,
        "不得截断孤立历史后重试"
    );
}

#[test]
fn 编辑回滚遗忘恢复各提交窗口失败均保留真实证据且关闭同根入口() {
    for action in [
        "update",
        "rollback",
        "forget_tombstone",
        "forget_removed",
        "restore",
    ] {
        let dir = Temp::new();
        let store = MemoryStore::open(&dir.0).unwrap();
        let entry = store.remember(&draft()).unwrap();
        if action == "rollback" {
            store
                .update(&entry.id, None, Some("第二版正文 beta"), None, None)
                .unwrap();
        }
        if action == "restore" {
            store.forget(&entry.id).unwrap();
        }
        let barrier = match action {
            "forget_tombstone" => MemoryCommitBarrier::AfterTombstone,
            "forget_removed" => MemoryCommitBarrier::AfterRemoval,
            "restore" => MemoryCommitBarrier::AfterEntry,
            _ => MemoryCommitBarrier::AfterHistory,
        };
        *store.fail_content_at.lock() = Some(barrier);
        match action {
            "update" => {
                unconfirmed(store.update(&entry.id, None, Some("未确认的新正文"), None, None))
            }
            "rollback" => unconfirmed(store.rollback(&entry.id, 1)),
            "forget_tombstone" | "forget_removed" => unconfirmed(store.forget(&entry.id)),
            "restore" => unconfirmed(store.restore(&entry.id)),
            _ => unreachable!(),
        }
        let current = store.db.get::<MemoryEntry>(ENTRIES, &entry.id).unwrap();
        let tombstone = store.db.get::<MemoryEntry>(TOMBSTONES, &entry.id).unwrap();
        let rows = store
            .db
            .read_lines_complete_bounded::<MemoryHistoryRow>(
                HISTORY,
                &entry.id,
                MAX_MEMORY_HISTORY_BYTES,
            )
            .unwrap();
        let last = rows.last().unwrap();
        match action {
            "update" => {
                assert_eq!(current.unwrap().version, 1);
                assert!(tombstone.is_none());
                assert_eq!(last.version, 2);
            }
            "rollback" => {
                assert_eq!(current.unwrap().version, 2);
                assert_eq!((last.version, last.change.as_str()), (3, "rolled_back"));
            }
            "forget_tombstone" => {
                assert_eq!(current.unwrap().version, 1);
                assert_eq!(tombstone.unwrap().version, 2);
                assert_eq!(last.change, "forgotten");
            }
            "forget_removed" => {
                assert!(current.is_none());
                assert_eq!(tombstone.unwrap().version, 2);
                assert_eq!(last.change, "forgotten");
            }
            "restore" => {
                assert_eq!(current.unwrap().version, 3);
                assert_eq!(tombstone.unwrap().version, 2);
                assert_eq!(last.change, "restored");
            }
            _ => unreachable!(),
        }
        assert_closed(&store, &entry.id, &dir.0);
        let reopened = MemoryStore::open(dir.0.join(".")).unwrap();
        assert_closed(&reopened, &entry.id, &dir.0);
    }
}

#[test]
fn 历史损坏的续写在修改索引之前拒绝_不把写前拒绝误标为提交未知() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let entry = store.remember(&draft()).unwrap();
    let path = dir.0.join(HISTORY).join(format!("{}.jsonl", entry.id));
    let original = std::fs::read(&path).unwrap();
    let before_entry =
        std::fs::read(dir.0.join(ENTRIES).join(format!("{}.json", entry.id))).unwrap();
    let term = store
        .db
        .read_bucket_map::<Vec<(String, f64)>>(TERMS, "alpha")
        .unwrap();
    let mut damaged = original.clone();
    damaged.extend_from_slice(b"{\"version\":2");
    std::fs::write(&path, &damaged).unwrap();
    for result in [
        store
            .update(&entry.id, None, Some("不得续写"), None, None)
            .map(|_| ()),
        store.forget(&entry.id),
        store.pin(&entry.id, true),
        store.rollback(&entry.id, 1).map(|_| ()),
        store.remember(&draft()).map(|_| ()),
    ] {
        let error = result.unwrap_err();
        assert!(
            error.downcast_ref::<MemoryCommitUnconfirmed>().is_none(),
            "写前拒绝没有版本副作用"
        );
    }
    assert!(store.get_entry_public(&entry.id).is_err());
    assert!(store.recall("alpha", 10, None, None, None).is_err());
    assert!(store.recall("", 10, None, None, None).is_err());
    assert!(store
        .set_model_embedding(&entry.id, "fixture/model", vec![1.0])
        .is_err());
    assert_eq!(std::fs::read(&path).unwrap(), damaged);
    assert_eq!(
        std::fs::read(dir.0.join(ENTRIES).join(format!("{}.json", entry.id))).unwrap(),
        before_entry
    );
    assert_eq!(
        store
            .db
            .read_bucket_map::<Vec<(String, f64)>>(TERMS, "alpha")
            .unwrap(),
        term
    );
    std::fs::write(&path, original).unwrap(); // 仅隔离夹具；从未开始提交，无进程关闭闩。
    assert_eq!(
        store.get_entry_public(&entry.id).unwrap().unwrap().version,
        1
    );
    assert_eq!(
        store
            .update(&entry.id, None, Some("可确认的新正文"), None, None)
            .unwrap()
            .unwrap()
            .version,
        2
    );
}

#[test]
fn 完整历史满额先拒绝新版本_旧正文和索引不变且不裁旧证据() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let entry = store.remember(&draft()).unwrap();
    let path = dir.0.join(HISTORY).join(format!("{}.jsonl", entry.id));
    let original = std::fs::read(&path).unwrap();
    let mut full = vec![b' '; MAX_MEMORY_HISTORY_BYTES - original.len()];
    full.extend_from_slice(&original);
    std::fs::write(&path, &full).unwrap();
    assert_eq!(
        store.history(&entry.id).unwrap().len(),
        1,
        "容量边界内的完整 JSONL 仍可读取"
    );
    let before = std::fs::read(dir.0.join(ENTRIES).join(format!("{}.json", entry.id))).unwrap();
    let term = store
        .db
        .read_bucket_map::<Vec<(String, f64)>>(TERMS, "alpha")
        .unwrap();
    let error = store
        .update(&entry.id, None, Some("超容量版本"), None, None)
        .unwrap_err();
    assert!(error.to_string().contains("记忆历史已满"));
    assert!(error.downcast_ref::<MemoryCommitUnconfirmed>().is_none());
    assert_eq!(std::fs::read(&path).unwrap(), full);
    assert_eq!(
        std::fs::read(dir.0.join(ENTRIES).join(format!("{}.json", entry.id))).unwrap(),
        before
    );
    assert_eq!(
        store
            .db
            .read_bucket_map::<Vec<(String, f64)>>(TERMS, "alpha")
            .unwrap(),
        term
    );
    assert_eq!(
        store.get_entry_public(&entry.id).unwrap().unwrap().version,
        1
    );
}

#[test]
fn 无历史旧普通记忆首次修改归档确切v1_旧学习记忆不补发来源() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let mut entry = store.remember(&draft()).unwrap();
    entry.version = 0;
    store.db.put(ENTRIES, &entry.id, &entry).unwrap();
    store.db.delete_lines(HISTORY, &entry.id).unwrap();
    let updated = store
        .update(&entry.id, None, Some("第二版正文"), None, None)
        .unwrap()
        .unwrap();
    assert_eq!(updated.version, 2);
    let rows = store.history(&entry.id).unwrap();
    assert_eq!(
        rows.iter().map(|row| row.version).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(rows[0].body, entry.body);
    assert_eq!(rows[0].change, "created");
    assert!(rows.iter().all(|row| row.learning_source_scope.is_none()));

    let mut learned = draft();
    learned.title = "旧学习资产".into();
    learned.source_ref = Some("learning-candidate:legacy-unbound".into());
    let mut learned = store.remember(&learned).unwrap();
    learned.version = 0;
    store.db.put(ENTRIES, &learned.id, &learned).unwrap();
    store.db.delete_lines(HISTORY, &learned.id).unwrap();
    assert!(store
        .update(&learned.id, None, Some("不能补范围续写"), None, None)
        .is_err());
    assert!(!dir
        .0
        .join(HISTORY)
        .join(format!("{}.jsonl", learned.id))
        .exists());
    assert!(store
        .db
        .get::<MemoryEntry>(ENTRIES, &learned.id)
        .unwrap()
        .unwrap()
        .learning_source_scope
        .is_none());
    let path = dir.0.join("ordinary-projection.md");
    store.render_agent_memory_md("member", None, &path).unwrap();
    assert!(!std::fs::read_to_string(&path)
        .unwrap()
        .contains("旧学习资产"));
    store.render_group_memory_md("group", &path).unwrap();
    let rendered = std::fs::read_to_string(&path).unwrap();
    assert!(rendered.contains("第二版正文"));
    assert!(!rendered.contains("旧学习资产"));
}

#[test]
fn 来源在历史写入后失效不发布正文_保留孤立历史并关闭准入() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    unconfirmed(store.remember_checked(&draft(), &|| {
        let written = std::fs::read_dir(dir.0.join(HISTORY))
            .is_ok_and(|mut entries| entries.next().is_some());
        anyhow::ensure!(!written, "原来源授权已失效");
        Ok(())
    }));
    assert_eq!(store.db.list::<MemoryEntry>(ENTRIES).unwrap().len(), 0);
    assert_eq!(std::fs::read_dir(dir.0.join(HISTORY)).unwrap().count(), 1);
    unconfirmed(store.remember(&draft()));
}

#[test]
fn 来源写前拒绝不建立版本证据也不关闭无关记忆写入() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let error = store
        .remember_checked(&draft(), &|| anyhow::bail!("原来源授权已撤销"))
        .unwrap_err();
    assert!(error.downcast_ref::<MemoryCommitUnconfirmed>().is_none());
    assert!(!dir.0.join(HISTORY).exists());
    assert!(store.entries_public().unwrap().is_empty());
    assert_eq!(
        store.remember(&draft()).unwrap().version,
        1,
        "确定的写前拒绝不能毒化同根准入"
    );
}

#[test]
fn 去重命中文档发布后未确认仍关闭准入_不新增或删除原版本历史() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let original = store.remember(&draft()).unwrap();
    let path = dir.0.join(HISTORY).join(format!("{}.jsonl", original.id));
    let history = std::fs::read(&path).unwrap();
    store.fail_next_content_commit_after_entry();
    unconfirmed(store.remember(&draft()));
    let written = store
        .db
        .get::<MemoryEntry>(ENTRIES, &original.id)
        .unwrap()
        .unwrap();
    assert_eq!(written.version, original.version);
    assert_eq!(written.body, original.body);
    assert_eq!(written.access_count, original.access_count + 1);
    assert!(
        written.importance > original.importance,
        "故障必须命中文档已发布而非写前拒绝"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        history,
        "元数据刷新不冒充内容修订"
    );
    assert_closed(&store, &original.id, &dir.0);
    let reopened = MemoryStore::open(dir.0.join(".")).unwrap();
    assert_closed(&reopened, &original.id, &dir.0);
}

#[test]
fn 去重命中最终失权仍是写前拒绝_不刷新文档也不关闭无关准入() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let original = store.remember(&draft()).unwrap();
    let entry_path = dir.0.join(ENTRIES).join(format!("{}.json", original.id));
    let before = std::fs::read(&entry_path).unwrap();
    let checks = std::cell::Cell::new(0);
    let error = store
        .remember_checked(&draft(), &|| {
            let call = checks.get();
            checks.set(call + 1);
            anyhow::ensure!(call == 0, "去重查询后原来源已失权");
            Ok(())
        })
        .unwrap_err();
    assert_eq!(checks.get(), 2);
    assert!(error.downcast_ref::<MemoryCommitUnconfirmed>().is_none());
    assert_eq!(std::fs::read(&entry_path).unwrap(), before);
    assert_eq!(store.history(&original.id).unwrap().len(), 1);
    let refreshed = store.remember(&draft()).unwrap();
    assert_eq!(refreshed.id, original.id);
    assert_eq!(refreshed.version, 1);
    assert_eq!(store.history(&original.id).unwrap().len(), 1);
}

#[test]
fn 元数据刷新不能绕过内容版本或改写冻结来源_拒绝发生在文档写前() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let original = store.remember(&draft()).unwrap();
    let entry_path = dir.0.join(ENTRIES).join(format!("{}.json", original.id));
    let before = std::fs::read(&entry_path).unwrap();
    for field in ["body", "domain", "source", "version", "created_at"] {
        let mut altered = original.clone();
        match field {
            "body" => altered.body.push_str(" 未经升版的正文"),
            "domain" => altered.group_id = Some("another-private-group".into()),
            "source" => altered.source_ref = Some("learning-candidate:substituted".into()),
            "version" => altered.version += 1,
            "created_at" => altered.created_at = "another-creation".into(),
            _ => unreachable!(),
        }
        let error = {
            let _guard = store.write_lock.lock();
            store
                .commit_refresh_locked(&altered, &|| Ok(()))
                .unwrap_err()
        };
        assert!(
            error.downcast_ref::<MemoryCommitUnconfirmed>().is_none(),
            "{field}"
        );
        assert_eq!(std::fs::read(&entry_path).unwrap(), before, "{field}");
    }
    assert_eq!(
        store
            .get_entry_public(&original.id)
            .unwrap()
            .unwrap()
            .version,
        1
    );
}

fn has_staged_entry(directory: &Path) -> bool {
    std::fs::read_dir(directory.join(ENTRIES)).is_ok_and(|entries| {
        entries.filter_map(|entry| entry.ok()).any(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "tmp")
        })
    })
}

#[test]
fn 新记忆临时文档同步后来源失权_正文不发布但已追加历史必须关闩() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let denied = std::cell::Cell::new(false);
    unconfirmed(store.remember_checked(&draft(), &|| {
        if has_staged_entry(&dir.0) {
            denied.set(true);
            anyhow::bail!("原来源在文档暂存期间失效");
        }
        Ok(())
    }));
    assert!(
        denied.get(),
        "不能用历史追加前或临时文档写入前的拒绝冒充最终窗口"
    );
    assert!(store.db.list::<MemoryEntry>(ENTRIES).unwrap().is_empty());
    let histories = std::fs::read_dir(dir.0.join(HISTORY))
        .unwrap()
        .collect::<std::io::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(histories.len(), 1);
    let id = histories[0]
        .path()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(!has_staged_entry(&dir.0));
    assert_closed(&store, &id, &dir.0);
}

#[test]
fn 去重刷新临时文档同步后失权_不改旧正文不升版且不误关闩() {
    let dir = Temp::new();
    let store = MemoryStore::open(&dir.0).unwrap();
    let original = store.remember(&draft()).unwrap();
    let path = dir.0.join(ENTRIES).join(format!("{}.json", original.id));
    let before = std::fs::read(&path).unwrap();
    let denied = std::cell::Cell::new(false);
    let error = store
        .remember_checked(&draft(), &|| {
            if has_staged_entry(&dir.0) {
                denied.set(true);
                anyhow::bail!("刷新临发布前失权");
            }
            Ok(())
        })
        .unwrap_err();
    assert!(denied.get());
    assert!(error
        .downcast_ref::<crate::fsdb::DurableWriteRejected>()
        .is_some());
    assert!(error.downcast_ref::<MemoryCommitUnconfirmed>().is_none());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!has_staged_entry(&dir.0));
    assert_eq!(store.history(&original.id).unwrap().len(), 1);
    assert_eq!(
        store.remember(&draft()).unwrap().version,
        1,
        "确定的临发布拒绝不毒化无关记忆准入"
    );
}
