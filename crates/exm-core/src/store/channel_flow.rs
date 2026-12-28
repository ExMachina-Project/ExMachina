//! 通道流的同根协调；Core复合操作与Store直写共用，不跨await持锁。
use super::*;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

pub(crate) type FlowLocks = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;

pub(crate) fn coordination(root: &Path) -> Result<FlowLocks> {
    static ROOTS: OnceLock<Mutex<HashMap<PathBuf, FlowLocks>>> = OnceLock::new();
    let root = std::fs::canonicalize(root)?;
    Ok(ROOTS
        .get_or_init(Default::default)
        .lock()
        .entry(root)
        .or_default()
        .clone())
}

/// 只能由with_channel_flow在持有确切流锁时构造；不暴露绕锁的写方法。
pub(crate) struct ChannelFlowMutation<'a> {
    db: &'a FsDb,
    id: &'a str,
}

pub(crate) fn read(db: &FsDb, id: &str) -> Result<Option<ChannelFlow>> {
    let flow: Option<ChannelFlow> = db.get("channel_flows", id)?;
    if let Some(flow) = &flow {
        anyhow::ensure!(
            flow.id == id && flow.id == crate::Core::flow_id(&flow.channel_id, &flow.chat_key),
            "通道流存储身份不符"
        );
    }
    Ok(flow)
}

pub(crate) fn read_for(db: &FsDb, channel: &str, chat: &str) -> Result<Option<ChannelFlow>> {
    let flow = read(db, &crate::Core::flow_id(channel, chat))?;
    if let Some(flow) = &flow {
        anyhow::ensure!(
            flow.channel_id == channel && flow.chat_key == chat,
            "通道流账号或会话键歧义；不读取另一原流"
        );
    }
    Ok(flow)
}

pub(crate) fn with_flow<T>(
    locks: &FlowLocks,
    db: &FsDb,
    id: &str,
    change: impl FnOnce(ChannelFlowMutation<'_>) -> T,
) -> T {
    // FsDb会安全化文件名；可能落到同一文件的id必须共用锁，且写前核原文身份。
    let lock = locks
        .lock()
        .entry(crate::fsdb::sanitize(id))
        .or_default()
        .clone();
    let _guard = lock.lock();
    change(ChannelFlowMutation { db, id })
}

impl ChannelFlowMutation<'_> {
    pub(crate) fn read(&self) -> Result<Option<ChannelFlow>> {
        read(self.db, self.id)
    }
    pub(crate) fn read_for(&self, channel: &str, chat: &str) -> Result<Option<ChannelFlow>> {
        anyhow::ensure!(
            self.id == crate::Core::flow_id(channel, chat),
            "流锁与原账号/会话键不符"
        );
        read_for(self.db, channel, chat)
    }
    pub(crate) fn put(&self, flow: &ChannelFlow) -> Result<()> {
        self.check(flow)?;
        self.db.put("channel_flows", self.id, flow)
    }
    pub(crate) fn put_durable(&self, flow: &ChannelFlow) -> Result<()> {
        self.check(flow)?;
        self.db.put_durable("channel_flows", self.id, flow)
    }
    pub(crate) fn delete(&self) -> Result<()> {
        self.read()?;
        self.db.delete("channel_flows", self.id)
    }
    fn check(&self, flow: &ChannelFlow) -> Result<()> {
        anyhow::ensure!(
            flow.id == self.id && flow.id == crate::Core::flow_id(&flow.channel_id, &flow.chat_key),
            "通道流身份与持锁目标不符"
        );
        if let Some(existing) = self.read()? {
            anyhow::ensure!(
                existing.channel_id == flow.channel_id && existing.chat_key == flow.chat_key,
                "通道流键发生歧义；不覆盖另一原流"
            );
        }
        Ok(())
    }
}

impl Store {
    pub(crate) fn with_channel_flow<T>(
        &self,
        id: &str,
        change: impl FnOnce(ChannelFlowMutation<'_>) -> T,
    ) -> T {
        with_flow(&self.flow_locks, &self.db, id, change)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn 同根不同句柄和相对路径共享确切流锁_其他流不互阻() {
        let root = PathBuf::from("/tmp/opencode").join(format!("flow-lock-{}", new_id()));
        let first = Store::open(&root).unwrap();
        let second = Store::open(root.join(".")).unwrap();
        assert!(Arc::ptr_eq(&first.flow_locks, &second.flow_locks));
        let id = crate::Core::flow_id("channel", "chat");
        first.with_channel_flow(&id, |mutation| {
            let lock = second
                .flow_locks
                .lock()
                .get(&crate::fsdb::sanitize(&id))
                .cloned()
                .unwrap();
            assert!(
                lock.try_lock().is_none(),
                "复合操作期间直接Store写入也必须等待"
            );
            second.with_channel_flow("other:chat", |_| {});
            let flow = ChannelFlow {
                id: id.clone(),
                channel_id: "channel".into(),
                chat_key: "chat".into(),
                active_session: None,
                display_name: String::new(),
                is_group: false,
                last_message: String::new(),
                last_active_at: String::new(),
                created_at: now_iso(),
            };
            mutation.put(&flow).unwrap();
            assert_eq!(mutation.read().unwrap().unwrap().id, id);
            let mut invalid = flow;
            invalid.id = "another:key".into();
            assert!(mutation.put(&invalid).is_err());
        });
        second.delete_channel_flow(&id).unwrap();
        assert!(first.get_channel_flow(&id).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 文件名安全化冲突不能覆写读取或删除另一流() {
        let root = PathBuf::from("/tmp/opencode").join(format!("flow-key-{}", new_id()));
        let store = Store::open(&root).unwrap();
        let first = ChannelFlow {
            id: crate::Core::flow_id("channel", "a:b"),
            channel_id: "channel".into(),
            chat_key: "a:b".into(),
            active_session: None,
            display_name: "original-private-flow".into(),
            is_group: false,
            last_message: String::new(),
            last_active_at: String::new(),
            created_at: now_iso(),
        };
        store.put_channel_flow(&first).unwrap();
        let later = ChannelFlow {
            id: crate::Core::flow_id("channel", "a_b"),
            chat_key: "a_b".into(),
            ..first.clone()
        };
        assert_eq!(
            crate::fsdb::sanitize(&first.id),
            crate::fsdb::sanitize(&later.id)
        );
        assert!(store.put_channel_flow(&later).is_err());
        assert!(store.get_channel_flow(&later.id).is_err());
        assert!(store.delete_channel_flow(&later.id).is_err());
        assert_eq!(
            store
                .get_channel_flow(&first.id)
                .unwrap()
                .unwrap()
                .display_name,
            first.display_name
        );
        assert!(
            store.get_channel_flow_for("channel:a", "b").is_err(),
            "同一拼接id不代表同一账号和会话键"
        );
        assert!(store
            .with_channel_flow(&first.id, |mutation| mutation.read_for("channel:a", "b"))
            .is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 重置候选保留原私域分区与冻结项目_不继承旧消息或隐式换成项目共享分区() {
        let root = PathBuf::from("/tmp/opencode").join(format!("flow-reset-domain-{}", new_id()));
        let store = Store::open(&root).unwrap();
        let project = root.join("original-project");
        std::fs::create_dir_all(&project).unwrap();
        let source = store
            .create_session_in(
                "original flow",
                "original-group",
                Some(project.display().to_string()),
            )
            .unwrap();
        store
            .set_session_memory_partition(&source.id, Some("channel-original-private-partition"))
            .unwrap();
        store
            .add_message(&source.id, MessageRole::System, None, vec![])
            .unwrap();
        let original = store.get_session(&source.id).unwrap().unwrap();
        let candidate = store
            .create_channel_reset_candidate("unique-unbound-reset", &original)
            .unwrap();
        assert_ne!(candidate.id, original.id);
        assert_eq!(candidate.group_id, original.group_id);
        assert_eq!(candidate.workspace, original.workspace);
        assert_eq!(candidate.memory_partition, original.memory_partition);
        assert_eq!(candidate.group_type, original.group_type);
        assert_eq!(
            serde_json::to_value(&candidate.group_snapshot).unwrap(),
            serde_json::to_value(&original.group_snapshot).unwrap()
        );
        assert!(
            candidate.parent_session.is_none()
                && candidate.parent_upto.is_none()
                && candidate.collaboration_id.is_none()
        );
        assert!(
            candidate.rolling_summary.is_none()
                && store.list_messages(&candidate.id, 0).unwrap().is_empty()
        );
        assert_eq!(store.list_messages(&original.id, 0).unwrap().len(), 1);
        store.set_session_archived(&original.id, true).unwrap();
        assert!(store
            .create_channel_reset_candidate("late-reset", &original)
            .is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
