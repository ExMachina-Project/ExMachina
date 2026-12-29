use super::{
    coordination::ProcessGuard, model, source::ExternalSource, ChatActor, ChatFlowRecord,
    ChatMessage, ChatOrigin, ChatParticipant, ChatPermissions,
};
use crate::fsdb::FsDb;
use anyhow::{ensure, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, Weak},
};

const RECORDS: &str = "chat_flows";
const PENDING: &str = "chat_flow_pending";
const SOURCES: &str = "chat_flow_sources";
type Coordination = Arc<Mutex<BTreeSet<String>>>;
type RootRegistry = Mutex<BTreeMap<PathBuf, Weak<Mutex<BTreeSet<String>>>>>;

#[derive(Debug, thiserror::Error)]
#[error("chat_flow_commit_unconfirmed：原聊天提交待核验，禁止自动重放")]
pub struct ChatFlowCommitUnconfirmed;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatVersion {
    pub generation: u64,
    pub revision: u64,
}

impl From<&ChatFlowRecord> for ChatVersion {
    fn from(record: &ChatFlowRecord) -> Self {
        Self {
            generation: record.generation,
            revision: record.revision,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PendingCommit {
    id: String,
    generation: u64,
    expected_revision: u64,
    proposed_revision: u64,
}

/// Native and SQLite stores share this low-frequency, durable record collection.
/// Authentication and the original transport/account check precede these methods.
/// The service grants no project access and does not modify ChannelFlow bindings.
pub struct ChatFlowStore {
    db: FsDb,
    coordination: Coordination,
    #[cfg(all(test, unix))]
    after_pending: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl ChatFlowStore {
    pub(crate) fn open(root: &Path) -> Result<Self> {
        static ROOTS: OnceLock<RootRegistry> = OnceLock::new();
        let root = std::fs::canonicalize(root)?;
        let mut roots = ROOTS.get_or_init(Default::default).lock();
        roots.retain(|_, state| state.strong_count() > 0);
        let coordination = roots.get(&root).and_then(Weak::upgrade).unwrap_or_else(|| {
            let state = Coordination::default();
            roots.insert(root.clone(), Arc::downgrade(&state));
            state
        });
        Ok(Self {
            db: FsDb::open(root)?,
            coordination,
            #[cfg(all(test, unix))]
            after_pending: Mutex::new(None),
        })
    }

    #[cfg(all(test, unix))]
    pub(super) fn after_pending_for_test(&self, hook: impl FnOnce() + Send + 'static) {
        *self.after_pending.lock() = Some(Box::new(hook));
    }

    /// The host allocates a UUID once and retains it across uncertain responses.
    /// A retry with another origin/owner cannot take over an existing record.
    pub fn create(
        &self,
        id: &str,
        generation: u64,
        origin: ChatOrigin,
        owner: ChatActor,
        title: &str,
    ) -> Result<ChatFlowRecord> {
        let record =
            ChatFlowRecord::new(id.into(), generation, origin, owner.clone(), title.into())?;
        let mut closed = self.coordination.lock();
        let process = ProcessGuard::acquire(self.db.root())?;
        self.ready(&closed, id)?;
        if let Some(existing) = self.read(id)? {
            ensure!(
                existing.origin == record.origin
                    && existing.generation == generation
                    && existing.title == title
                    && existing
                        .participants
                        .first()
                        .is_some_and(|p| p.actor == owner && p.permissions.control),
                "原聊天身份或创建请求不符"
            );
            self.reserve_source(&mut closed, &process, &existing)?;
            process.check()?;
            return Ok(existing);
        }
        if matches!(record.origin, ChatOrigin::External { .. }) {
            if let Some(source) = self.source_index(&record.origin, generation)? {
                ensure!(
                    source.chat_id == id && source.origin == record.origin,
                    "原外部聊天已登记"
                );
                return Err(ChatFlowCommitUnconfirmed.into());
            }
        }
        self.reserve_source(&mut closed, &process, &record)?;
        self.commit(&mut closed, &process, &record, 0)?;
        Ok(record)
    }

    /// Reads neither acknowledge messages nor advance participant positions.
    pub fn get(&self, id: &str, actor: &ChatActor) -> Result<Option<ChatFlowRecord>> {
        model::chat_id(id)?;
        actor.validate()?;
        let closed = self.coordination.lock();
        let process = ProcessGuard::acquire(self.db.root())?;
        let record = self.read(id)?.filter(|record| {
            record
                .participant(actor)
                .is_some_and(|p| p.permissions.read)
        });
        if record.is_some() {
            self.ready(&closed, id)?;
        }
        process.check()?;
        Ok(record)
    }

    /// Resolves the exact transport identity. This read does not create a chat,
    /// repair an index, or acknowledge any messages. The host verifies the anchor.
    pub fn get_external(
        &self,
        origin: &ChatOrigin,
        generation: u64,
        actor: &ChatActor,
    ) -> Result<Option<ChatFlowRecord>> {
        actor.validate()?;
        let key = ExternalSource::key(origin, generation)?;
        if !origin.contains_actor(actor) {
            return Ok(None);
        }
        let closed = self.coordination.lock();
        let process = ProcessGuard::acquire(self.db.root())?;
        let record = if let Some(source) = self.source_index(origin, generation)? {
            if source.origin != *origin {
                return Ok(None);
            }
            let Some(record) = self.read(&source.chat_id)? else {
                return if source.creator == *actor {
                    Err(ChatFlowCommitUnconfirmed.into())
                } else {
                    Ok(None)
                };
            };
            ensure!(source.matches(&record), "聊天来源索引与原记录不符");
            Some(record)
        } else {
            self.unindexed_source(origin, generation)?
        };
        let record = record.filter(|record| {
            record.origin == *origin
                && record
                    .participant(actor)
                    .is_some_and(|p| p.permissions.read)
        });
        if let Some(record) = &record {
            self.ready(&closed, &record.id)?;
            if closed.contains(&format!("source:{key}")) {
                return Err(ChatFlowCommitUnconfirmed.into());
            }
        }
        process.check()?;
        Ok(record)
    }

    pub fn append(
        &self,
        id: &str,
        expected: ChatVersion,
        actor: &ChatActor,
        source_message_id: &str,
        text: &str,
    ) -> Result<ChatFlowRecord> {
        actor.validate()?;
        model::key(source_message_id, 1024)?;
        model::text(text, super::MAX_CHAT_MESSAGE_BYTES)?;
        let mut closed = self.coordination.lock();
        let process = ProcessGuard::acquire(self.db.root())?;
        let mut record = self.authorized(&closed, id, actor, |p| p.post)?;
        ensure!(record.generation == expected.generation, "原聊天代际已变化");
        if let Some(message) = record
            .messages
            .iter()
            .find(|m| &m.actor == actor && m.source_message_id == source_message_id)
        {
            ensure!(message.text == text, "同一原消息不能改写正文或重新拆分");
            process.check()?;
            return Ok(record);
        }
        self.compare(&record, expected)?;
        record.messages.push(ChatMessage {
            id: crate::types::new_id(),
            sequence: record.messages.len() as u64 + 1,
            actor: actor.clone(),
            source_message_id: source_message_id.into(),
            text: text.into(),
            created_at: crate::types::now_iso(),
        });
        self.advance_and_commit(&mut closed, &process, record, expected.revision)
    }

    pub fn mark_read(
        &self,
        id: &str,
        expected: ChatVersion,
        actor: &ChatActor,
        sequence: u64,
    ) -> Result<ChatFlowRecord> {
        let mut closed = self.coordination.lock();
        let process = ProcessGuard::acquire(self.db.root())?;
        let mut record = self.authorized(&closed, id, actor, |p| p.read)?;
        ensure!(record.generation == expected.generation, "原聊天代际已变化");
        ensure!(
            sequence <= record.messages.len() as u64,
            "不能确认尚未存在的聊天消息"
        );
        let participant = record
            .participants
            .iter_mut()
            .find(|p| &p.actor == actor)
            .unwrap();
        if sequence <= participant.read_upto {
            process.check()?;
            return Ok(record);
        }
        participant.read_upto = sequence;
        self.compare(&record, expected)?;
        self.advance_and_commit(&mut closed, &process, record, expected.revision)
    }

    /// Changes participant permissions without changing their read position.
    pub fn set_participant(
        &self,
        id: &str,
        expected: ChatVersion,
        actor: &ChatActor,
        target: ChatActor,
        permissions: ChatPermissions,
    ) -> Result<ChatFlowRecord> {
        target.validate()?;
        permissions.validate()?;
        let mut closed = self.coordination.lock();
        let process = ProcessGuard::acquire(self.db.root())?;
        let mut record = self.authorized(&closed, id, actor, |p| p.control)?;
        self.compare(&record, expected)?;
        ensure!(
            record.origin.contains_actor(&target),
            "不能授予另一网关或外部账号的聊天身份"
        );
        if let Some(participant) = record.participants.iter_mut().find(|p| p.actor == target) {
            if participant.permissions == permissions {
                process.check()?;
                return Ok(record);
            }
            participant.permissions = permissions;
        } else {
            record.participants.push(ChatParticipant {
                actor: target,
                permissions,
                read_upto: 0,
            });
        }
        self.advance_and_commit(&mut closed, &process, record, expected.revision)
    }

    fn source_index(&self, origin: &ChatOrigin, generation: u64) -> Result<Option<ExternalSource>> {
        let key = ExternalSource::key(origin, generation)?;
        let source: Option<ExternalSource> = self.db.get_bounded(SOURCES, &key, 8192)?;
        if let Some(source) = &source {
            source.validate()?;
            ensure!(
                ExternalSource::key(&source.origin, source.generation)? == key,
                "聊天来源索引身份不符"
            );
        }
        Ok(source)
    }

    /// Pre-index snapshots remain readable. Stream them individually under the
    /// same lease before reserving a new identity, without loading the collection.
    fn unindexed_source(
        &self,
        origin: &ChatOrigin,
        generation: u64,
    ) -> Result<Option<ChatFlowRecord>> {
        let key = ExternalSource::key(origin, generation)?;
        let directory = self.db.root().join(RECORDS);
        match std::fs::symlink_metadata(&directory) {
            Ok(metadata) => ensure!(metadata.is_dir(), "聊天集合不是常规目录"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let mut found = None;
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            ensure!(entry.file_type()?.is_file(), "聊天集合含非常规记录");
            let id = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| anyhow::anyhow!("聊天记录文件名无效"))?;
            model::chat_id(id)?;
            let record = self
                .read(id)?
                .ok_or_else(|| anyhow::anyhow!("聊天记录在核验期间消失"))?;
            if matches!(record.origin, ChatOrigin::External { .. })
                && ExternalSource::key(&record.origin, record.generation)? == key
            {
                ensure!(found.is_none(), "同一外部聊天存在多个旧记录，需显式核验");
                found = Some(record);
            }
        }
        Ok(found)
    }

    fn reserve_source(
        &self,
        closed: &mut BTreeSet<String>,
        process: &ProcessGuard,
        record: &ChatFlowRecord,
    ) -> Result<()> {
        let Some(source) = ExternalSource::from_record(record) else {
            return Ok(());
        };
        let key = ExternalSource::key(&source.origin, source.generation)?;
        let gate = format!("source:{key}");
        if closed.contains(&gate) {
            return Err(ChatFlowCommitUnconfirmed.into());
        }
        if let Some(existing) = self.source_index(&source.origin, source.generation)? {
            ensure!(
                existing == source,
                "原外部聊天已登记，不能另建或更改入站锚点"
            );
            return Ok(());
        }
        if let Some(existing) = self.unindexed_source(&source.origin, source.generation)? {
            ensure!(
                source.matches(&existing),
                "原外部聊天已有记录，不能另建或更改入站锚点"
            );
        }
        ensure!(cfg!(unix), "当前平台没有经过接线的耐久聊天后端");
        if self
            .db
            .put_durable_checked(SOURCES, &key, &source, &|| process.check())
            .is_err()
        {
            closed.insert(gate);
            closed.insert(record.id.clone());
            return Err(ChatFlowCommitUnconfirmed.into());
        }
        Ok(())
    }

    fn authorized(
        &self,
        closed: &BTreeSet<String>,
        id: &str,
        actor: &ChatActor,
        permission: impl FnOnce(ChatPermissions) -> bool,
    ) -> Result<ChatFlowRecord> {
        model::chat_id(id)?;
        actor.validate()?;
        let record = self
            .read(id)?
            .ok_or_else(|| anyhow::anyhow!("原聊天不可见"))?;
        ensure!(
            record
                .participant(actor)
                .is_some_and(|p| permission(p.permissions)),
            "原聊天不可见"
        );
        self.ready(closed, id)?;
        Ok(record)
    }

    fn read(&self, id: &str) -> Result<Option<ChatFlowRecord>> {
        let record: Option<ChatFlowRecord> =
            self.db
                .get_bounded(RECORDS, id, super::MAX_CHAT_FLOW_BYTES)?;
        if let Some(record) = &record {
            record.validate()?;
            ensure!(record.id == id, "聊天存储身份不符");
        }
        Ok(record)
    }

    fn ready(&self, closed: &BTreeSet<String>, id: &str) -> Result<()> {
        if closed.contains(id)
            || self
                .db
                .get_bounded::<PendingCommit>(PENDING, id, 4096)?
                .is_some()
        {
            return Err(ChatFlowCommitUnconfirmed.into());
        }
        Ok(())
    }

    fn compare(&self, record: &ChatFlowRecord, expected: ChatVersion) -> Result<()> {
        ensure!(
            ChatVersion::from(record) == expected,
            "原聊天版本或代际已变化"
        );
        Ok(())
    }

    fn advance_and_commit(
        &self,
        closed: &mut BTreeSet<String>,
        process: &ProcessGuard,
        mut record: ChatFlowRecord,
        expected_revision: u64,
    ) -> Result<ChatFlowRecord> {
        record.revision = record
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("聊天版本已耗尽"))?;
        record.validate()?;
        self.reserve_source(closed, process, &record)?;
        self.commit(closed, process, &record, expected_revision)?;
        Ok(record)
    }

    fn commit(
        &self,
        closed: &mut BTreeSet<String>,
        process: &ProcessGuard,
        record: &ChatFlowRecord,
        expected_revision: u64,
    ) -> Result<()> {
        #[cfg(not(unix))]
        {
            let _ = (closed, process, record, expected_revision);
            anyhow::bail!("当前平台没有经过接线的耐久聊天后端");
        }
        #[cfg(unix)]
        {
            let pending = PendingCommit {
                id: record.id.clone(),
                generation: record.generation,
                expected_revision,
                proposed_revision: record.revision,
            };
            let committed = self
                .db
                .put_durable_checked(PENDING, &record.id, &pending, &|| process.check())
                .and_then(|()| {
                    #[cfg(all(test, unix))]
                    if let Some(hook) = self.after_pending.lock().take() {
                        hook();
                    }
                    self.db
                        .put_durable_checked(RECORDS, &record.id, record, &|| process.check())
                })
                .and_then(|()| {
                    process.check()?;
                    self.db.delete_durable(PENDING, &record.id)?;
                    process.check()
                });
            if committed.is_err() {
                closed.insert(record.id.clone());
                return Err(ChatFlowCommitUnconfirmed.into());
            }
            Ok(())
        }
    }
}
