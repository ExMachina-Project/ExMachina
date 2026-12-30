use super::*;
use parking_lot::{Mutex, RwLock};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaAction {
    Send,
    Publish,
    Comment,
    Reply,
    ModifyPublicState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaDeliveryState {
    AwaitingUserConfirmation,
    Approved,
    Rejected,
    Blocked,
    Dispatching,
    Published,
    NeedsVerification,
    Revoked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaDecision {
    Approve,
    WaiveForThisTask,
    Reject,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaDeliveryInput {
    pub request_id: String,
    pub task_id: String,
    pub path: String,
    pub connector_id: String,
    pub account_ref: String,
    pub target_ref: String,
    pub action: MediaAction,
    pub caption: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaDecisionRecord {
    pub actor: String,
    pub decision: MediaDecision,
    pub task_id: String,
    pub fingerprint: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaDeliveryRecord {
    pub id: String,
    pub revision: u64,
    pub source_session: String,
    pub project_root: String,
    pub task_id: String,
    pub task_generation: u64,
    pub request_id: String,
    pub artifact: MediaArtifact,
    pub connector_id: String,
    pub connector_revision: u64,
    pub connector_fingerprint: String,
    pub account_ref: String,
    pub target_ref: String,
    pub action: MediaAction,
    pub caption: String,
    pub fingerprint: String,
    pub decision: Option<MediaDecisionRecord>,
    pub state: MediaDeliveryState,
    pub attempts: u32,
    pub remote_id: Option<String>,
    pub receipt: Option<MediaConnectorReceipt>,
    pub obstacle: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaConnectorTarget {
    pub account_ref: String,
    pub target_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaConnectorDescriptor {
    pub id: String,
    pub project_root: String,
    /// Explicit original sessions only; directory projections reveal only the
    /// requesting session, never other private workspace/session bindings.
    pub sessions: BTreeSet<String>,
    /// Hash of the complete host-approved account/endpoint/credential-reference
    /// binding, not a remote service's claim of identity or readiness.
    pub binding_fingerprint: String,
    pub display_name: String,
    pub actions: BTreeSet<MediaAction>,
    pub targets: Vec<MediaConnectorTarget>,
    /// Host-observed state: ready / missing_dependency / login_expired /
    /// captcha / permission_denied / automation_prohibited / rate_limited.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaConnectorReceipt {
    pub delivery_id: String,
    pub request_id: String,
    pub request_fingerprint: String,
    pub connector_id: String,
    pub account_ref: String,
    pub target_ref: String,
    pub action: MediaAction,
    pub artifact_sha256: String,
    pub remote_id: String,
    pub activity_complete: bool,
}

pub enum MediaConnectorObservation {
    Confirmed(MediaConnectorReceipt),
    NeedsUserAction(String),
    /// A 404/not-found is not proof that an earlier publication never occurred.
    Unconfirmed,
}

/// Only host plugins/connectors implement account/upload/platform protocols.
/// No descriptor, login, or result boolean replaces the independent owner below.
#[async_trait::async_trait]
pub trait MediaConnector: Send + Sync {
    fn descriptor(&self) -> MediaConnectorDescriptor;
    async fn dispatch(
        &self,
        request: &MediaDeliveryRecord,
        bytes: &[u8],
    ) -> Result<MediaConnectorReceipt, MediaError>;
    async fn observe(
        &self,
        request: &MediaDeliveryRecord,
    ) -> Result<MediaConnectorObservation, MediaError>;
    async fn request_cancel(&self, _request: &MediaDeliveryRecord) -> Result<(), MediaError> {
        Err(MediaError::new(
            "unsupported",
            "此连接器没有独立取消协议；保留未知结果",
        ))
    }
}

/// An independently assembled host owner must check current subject/tool grant,
/// immutable project, material disclosure, root budget, hard fees and stopping.
/// A user confirmation is necessary but is NOT this authorization.
pub trait MediaDispatchOwner: Send + Sync {
    /// Idempotently reserve by delivery id/fingerprint, sharing the original
    /// root ceiling. Concurrent leases must never independently refund one
    /// request, or turn unknown fees/egress/remote activity into zero usage.
    fn reserve(
        &self,
        request: &MediaDeliveryRecord,
        observation_only: bool,
    ) -> Result<Box<dyn MediaResourceLease>, MediaError>;
}

/// Drop/timeout must preserve the owner's durable reservations. Only settle
/// with independent stop/completion and exact real usage may release them.
pub trait MediaResourceLease: Send {
    fn check_dispatched(&self, request: &MediaDeliveryRecord) -> Result<(), MediaError>;
    /// Host-owned proof of external completion and exact durable usage. The
    /// connector's activityComplete flag alone must never release a lease.
    fn confirm_completion(
        &self,
        _request: &MediaDeliveryRecord,
        _receipt: &MediaConnectorReceipt,
    ) -> Result<(), MediaError> {
        Err(MediaError::new(
            "unsupported",
            "缺少独立宿主完成/用量证明；保留原预留，只能核验，不重发",
        ))
    }
    /// Idempotent by delivery id/fingerprint across dispatch, verification and
    /// concurrent leases. Called only after the exact receipt is durable.
    /// Failure or Drop must retain every unconfirmed resource reservation.
    fn settle(
        &mut self,
        request: &MediaDeliveryRecord,
        receipt: &MediaConnectorReceipt,
    ) -> Result<(), MediaError>;
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskHead {
    task_id: String,
    generation: u64,
    stopped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<FrozenMediaSource>,
}

/// 仅耐久账本持有；公开record/连接器参数不序列化分区或完整来源指纹。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FrozenMediaSource {
    scope: crate::types::LearningSourceScope,
    #[serde(default)]
    invalidated: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PersistedMedia {
    version: u16,
    admission_closed: bool,
    heads: BTreeMap<String, TaskHead>,
    records: BTreeMap<String, MediaDeliveryRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    source_bindings: BTreeMap<String, FrozenMediaSource>,
    /// 已保存候选Published但未完成发布复核；重启和Drop不能把它当成终态。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    publication_pending: BTreeSet<String>,
}
impl PersistedMedia {
    pub(crate) fn empty() -> Self {
        Self {
            version: 1,
            admission_closed: false,
            heads: BTreeMap::new(),
            records: BTreeMap::new(),
            source_bindings: BTreeMap::new(),
            publication_pending: BTreeSet::new(),
        }
    }
}

struct State {
    document: PersistedMedia,
    readable: bool,
    closed: bool,
    // Host-local serialization only, never a durable completion/usage proof.
    // A stopped dispatch must finish its unknown guard before verification can
    // commit a newer observation of the same request.
    operations: BTreeSet<String>,
}
#[derive(Clone)]
struct Registration {
    revision: u64,
    binding: String,
    descriptor: MediaConnectorDescriptor,
    connector: Arc<dyn MediaConnector>,
    owner: Arc<dyn MediaDispatchOwner>,
    sources: BTreeMap<String, crate::types::LearningSourceScope>,
}

pub struct MediaDeliveryService {
    store: Arc<crate::store::Store>,
    state: Mutex<State>,
    connectors: RwLock<BTreeMap<String, Registration>>,
    registration_generation: std::sync::atomic::AtomicU64,
    changes: tokio::sync::watch::Sender<u64>,
    owner: Option<Arc<crate::store::ServiceOwnerLease>>,
}

fn reference(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.' | b':'))
}

fn connector_binding(descriptor: &MediaConnectorDescriptor) -> Result<String, MediaError> {
    // Readiness may change; account/target/action/credential binding may not.
    serde_json::to_vec(&(
        &descriptor.id,
        &descriptor.project_root,
        &descriptor.sessions,
        &descriptor.binding_fingerprint,
        &descriptor.actions,
        &descriptor.targets,
    ))
    .map(|bytes| digest(&bytes))
    .map_err(|_| MediaError::new("invalid_args", "连接器完整绑定无法编码"))
}

fn record_fingerprint(
    record: &MediaDeliveryRecord,
    source: Option<&FrozenMediaSource>,
) -> Result<String, serde_json::Error> {
    let input = MediaDeliveryInput {
        request_id: record.request_id.clone(),
        task_id: record.task_id.clone(),
        path: record.artifact.path.clone(),
        connector_id: record.connector_id.clone(),
        account_ref: record.account_ref.clone(),
        target_ref: record.target_ref.clone(),
        action: record.action,
        caption: record.caption.clone(),
    };
    proposal_fingerprint(
        &record.artifact,
        &input,
        record.connector_revision,
        &record.connector_fingerprint,
        source.map(|source| &source.scope),
    )
}

fn proposal_fingerprint(
    artifact: &MediaArtifact,
    input: &MediaDeliveryInput,
    revision: u64,
    connector: &str,
    source: Option<&crate::types::LearningSourceScope>,
) -> Result<String, serde_json::Error> {
    // 缺binding的旧记录只按旧格式验读，不用当前会话补签旧确认。
    match source {
        Some(source) => serde_json::to_vec(&(artifact, input, revision, connector, source)),
        None => serde_json::to_vec(&(artifact, input, revision, connector)),
    }
    .map(|bytes| digest(&bytes))
}

fn hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn valid_source(source: &FrozenMediaSource, session: &str) -> bool {
    source.scope.version == 1
        && source.scope.source_session == session
        && safe_text(&source.scope.source_created_at, 128)
        && hash(&source.scope.domain)
        && source.scope.agent.is_none()
        && source.scope.source_generation.as_deref().is_none_or(hash)
}

fn bounded_text(value: &str, max: usize) -> bool {
    value.len() <= max && !value.chars().any(char::is_control)
}

fn safe_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn expected_artifact_id(artifact: &MediaArtifact) -> Option<String> {
    serde_json::to_vec(&(
        &artifact.source_session,
        &artifact.task_id,
        &artifact.project_root,
        &artifact.path,
        &artifact.sha256,
    ))
    .ok()
    .map(|bytes| digest(&bytes))
}

pub(crate) fn valid_artifact(artifact: &MediaArtifact) -> bool {
    let kind_mime_matches =
        matches!(
        (&artifact.kind, artifact.mime_type.as_str()),
        (MediaKind::Image, "image/png" | "image/jpeg")
        | (MediaKind::Audio, "audio/wav" | "audio/mpeg")
        | (MediaKind::Video, "video/mp4")
        | (
            MediaKind::Document,
            "application/pdf"
            | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            | "text/plain; charset=utf-8",
        )
        | (MediaKind::File, "application/octet-stream" | "application/zip")
    );
    artifact.schema_version == MEDIA_DELIVERY_VERSION
        && hash(&artifact.id)
        && expected_artifact_id(artifact).is_some_and(|id| id == artifact.id)
        && reference(&artifact.source_session)
        && artifact.task_id.as_ref().is_none_or(|task| reference(task))
        && std::path::Path::new(&artifact.project_root).is_absolute()
        && !artifact.project_root.is_empty()
        && artifact.project_root.len() <= 4096
        && !artifact.project_root.chars().any(char::is_control)
        && !artifact.path.is_empty()
        && artifact.path.len() <= 512
        && !artifact.path.contains(['\\', ':'])
        && !artifact.path.chars().any(char::is_control)
        && !artifact
            .path
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
        && safe_text(&artifact.mime_type, 256)
        && kind_mime_matches
        && artifact.bytes > 0
        && artifact.bytes <= MAX_MEDIA_BYTES
        && hash(&artifact.sha256)
        && safe_text(&artifact.validation, 256)
        && safe_text(&artifact.preview_capability, 128)
        && artifact.duration_ms.is_none_or(|duration| duration > 0)
}

fn valid_record(record: &MediaDeliveryRecord, source: Option<&FrozenMediaSource>) -> bool {
    let sent = matches!(
        record.state,
        MediaDeliveryState::Dispatching
            | MediaDeliveryState::NeedsVerification
            | MediaDeliveryState::Published
    );
    reference(&record.id)
        && reference(&record.source_session)
        && reference(&record.task_id)
        && reference(&record.request_id)
        && reference(&record.connector_id)
        && reference(&record.account_ref)
        && reference(&record.target_ref)
        && std::path::Path::new(&record.project_root).is_absolute()
        && !record.project_root.is_empty()
        && record.project_root.len() <= 4096
        && !record.project_root.chars().any(char::is_control)
        && bounded_text(&record.caption, 8192)
        && safe_text(&record.updated_at, 128)
        && record.revision > 0
        && record.task_generation > 0
        && valid_artifact(&record.artifact)
        && record.artifact.source_session == record.source_session
        && record.artifact.project_root == record.project_root
        && record.artifact.task_id.as_ref() == Some(&record.task_id)
        && ((record.connector_revision == 0 && record.connector_fingerprint.is_empty())
            || (record.connector_revision > 0 && hash(&record.connector_fingerprint)))
        && source.is_none_or(|source| valid_source(source, &record.source_session))
        && record_fingerprint(record, source)
            .is_ok_and(|fingerprint| fingerprint == record.fingerprint)
        && record.attempts <= 1
        && (record.attempts == 1) == sent
        && (!sent || record.connector_revision > 0)
        && record
            .obstacle
            .as_ref()
            .is_none_or(|obstacle| safe_text(obstacle, 256))
        && record.decision.as_ref().is_none_or(|decision| {
            safe_text(&decision.actor, 256)
                && safe_text(&decision.at, 128)
                && decision.task_id == record.task_id
                && decision.fingerprint == record.fingerprint
        })
        && (!matches!(
            record.state,
            MediaDeliveryState::Approved
                | MediaDeliveryState::Dispatching
                | MediaDeliveryState::NeedsVerification
                | MediaDeliveryState::Published
        ) || record
            .decision
            .as_ref()
            .is_some_and(|decision| decision.decision != MediaDecision::Reject))
        && (record.state != MediaDeliveryState::Rejected
            || record
                .decision
                .as_ref()
                .is_some_and(|decision| decision.decision == MediaDecision::Reject))
        && match (&record.receipt, &record.remote_id) {
            (Some(receipt), Some(remote)) => {
                sent && MediaDeliveryService::receipt_matches(record, receipt)
                    && &receipt.remote_id == remote
            }
            (None, None) => record.state != MediaDeliveryState::Published,
            _ => false,
        }
}

impl MediaDeliveryService {
    pub(crate) fn open(store: Arc<crate::store::Store>) -> Self {
        let owner = store
            .acquire_service_owner(crate::store::ServiceOwner::MediaDelivery)
            .ok();
        let loaded = store.media_delivery_state();
        let mut readable = loaded.is_ok();
        let mut document = loaded.unwrap_or_else(|_| PersistedMedia::empty());
        readable &=
            document.version == 1 && document.records.len() <= 256 && document.heads.len() <= 4096;
        readable &= document.source_bindings.len() <= document.records.len()
            && document
                .source_bindings
                .keys()
                .all(|id| document.records.contains_key(id));
        readable &= document.publication_pending.len() <= 256
            && document.publication_pending.iter().all(|id| {
                document.records.get(id).is_some_and(|record| {
                    matches!(
                        record.state,
                        MediaDeliveryState::Published
                            | MediaDeliveryState::Dispatching
                            | MediaDeliveryState::NeedsVerification
                    )
                })
            });
        let mut keys = BTreeSet::new();
        // Persisted task heads are evidence, not proof that an execution is alive.
        for (session, head) in &mut document.heads {
            readable &= reference(session) && reference(&head.task_id) && head.generation > 0;
            readable &= head
                .source
                .as_ref()
                .is_none_or(|source| valid_source(source, session));
            head.stopped = true;
        }
        for (id, record) in &mut document.records {
            readable &= id == &record.id
                && valid_record(record, document.source_bindings.get(id))
                && keys.insert((
                    record.source_session.clone(),
                    record.task_id.clone(),
                    record.request_id.clone(),
                ));
            if document.publication_pending.contains(id)
                || matches!(
                    record.state,
                    MediaDeliveryState::Dispatching | MediaDeliveryState::NeedsVerification
                )
            {
                record.state = MediaDeliveryState::NeedsVerification;
                record.obstacle = Some(
                    if document.publication_pending.contains(id) {
                        "host_reopened_publication_unconfirmed"
                    } else {
                        "host_reopened_requires_verification"
                    }
                    .into(),
                );
                document.admission_closed = true;
            } else if record.state == MediaDeliveryState::Approved
                && document.source_bindings.get(id).is_some_and(|source| {
                    !source.invalidated
                        && crate::skill_selection::check_source(&store, &source.scope)
                            .is_ok_and(|session| store.check_channel_session(&session).is_ok())
                })
            {
                // Restart never restores a send authorization or task waiver.
                // 已失效/旧缺代际记录则只保留原裁决历史，不抹证据或按当前来源续签。
                record.state = MediaDeliveryState::AwaitingUserConfirmation;
                record.decision = None;
                record.revision = record.revision.saturating_add(1);
            }
        }
        let closed = owner.is_none() || !readable || document.admission_closed;
        Self {
            store,
            state: Mutex::new(State {
                document,
                readable,
                closed,
                operations: BTreeSet::new(),
            }),
            connectors: RwLock::new(BTreeMap::new()),
            registration_generation: std::sync::atomic::AtomicU64::new(1),
            changes: tokio::sync::watch::channel(0).0,
            owner,
        }
    }

    fn persist(&self, state: &mut State, request: Option<&str>) -> Result<(), MediaError> {
        if self.owner.is_none() || !state.readable {
            state.closed = true;
            return Err(MediaError::unknown(request));
        }
        if self
            .store
            .save_media_delivery_state(&state.document)
            .is_err()
        {
            state.closed = true;
            state.document.admission_closed = true;
            for record in state
                .document
                .records
                .values_mut()
                .filter(|record| Some(record.request_id.as_str()) == request)
            {
                if matches!(
                    record.state,
                    MediaDeliveryState::Dispatching | MediaDeliveryState::Published
                ) {
                    record.state = MediaDeliveryState::NeedsVerification;
                } else if record.state == MediaDeliveryState::Approved {
                    record.state = MediaDeliveryState::AwaitingUserConfirmation;
                    record.decision = None;
                }
                record.obstacle = Some("persistence_unconfirmed".into());
            }
            self.changes
                .send_modify(|generation| *generation = generation.saturating_add(1));
            return Err(MediaError::unknown(request));
        }
        Ok(())
    }

    fn writable(&self, state: &State) -> Result<(), MediaError> {
        if state.closed
            || !state.readable
            || self
                .owner
                .as_ref()
                .is_none_or(|owner| owner.check().is_err())
        {
            return Err(MediaError::unknown(None));
        }
        Ok(())
    }

    pub(crate) fn audit(
        &self,
        session: &str,
        record: &serde_json::Value,
    ) -> Result<(), MediaError> {
        let mut state = self.state.lock();
        if self.owner.is_none() || !state.readable {
            return Err(MediaError::unknown(None));
        }
        if self.store.append_media_audit(session, record).is_err() {
            state.closed = true;
            state.document.admission_closed = true;
            let _ = self.persist(&mut state, None);
            self.changes
                .send_modify(|generation| *generation = generation.saturating_add(1));
            return Err(MediaError::unknown(None));
        }
        Ok(())
    }

    /// Current trusted composition root only; never exposed as a model/HTTP
    /// registration endpoint. Declaring a connector alone is insufficient.
    pub fn register_connector(
        &self,
        connector: Arc<dyn MediaConnector>,
        owner: Arc<dyn MediaDispatchOwner>,
    ) -> Result<(), MediaError> {
        let descriptor = connector.descriptor();
        if !reference(&descriptor.id)
            || descriptor.targets.len() > 256
            || descriptor.actions.is_empty()
            || !std::path::Path::new(&descriptor.project_root).is_absolute()
            || descriptor.project_root.is_empty()
            || descriptor.project_root.len() > 4096
            || descriptor.project_root.chars().any(char::is_control)
            || descriptor.sessions.is_empty()
            || descriptor.sessions.len() > 256
            || descriptor
                .sessions
                .iter()
                .any(|session| !reference(session))
            || descriptor.display_name.is_empty()
            || descriptor.display_name.len() > 256
            || descriptor.display_name.chars().any(char::is_control)
            || descriptor.binding_fingerprint.len() != 64
            || !descriptor
                .binding_fingerprint
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            || descriptor
                .targets
                .iter()
                .any(|target| !reference(&target.account_ref) || !reference(&target.target_ref))
            || ![
                "ready",
                "missing_dependency",
                "login_expired",
                "captcha",
                "permission_denied",
                "automation_prohibited",
                "rate_limited",
            ]
            .contains(&descriptor.status.as_str())
        {
            return Err(MediaError::new(
                "invalid_args",
                "连接器声明无效；没有修改登记",
            ));
        }
        let binding = connector_binding(&descriptor)?;
        let mut sources = BTreeMap::new();
        for id in &descriptor.sessions {
            let session = self
                .store
                .get_session(id)
                .ok()
                .flatten()
                .filter(|session| session.workspace.as_ref() == Some(&descriptor.project_root))
                .ok_or_else(|| {
                    MediaError::new("not_found", "连接器原会话来源不可核验；不登记裸会话ID授权")
                })?;
            if !self.source_current(&session) {
                return Err(MediaError::new("not_found", "连接器原会话来源已变化"));
            }
            sources.insert(
                id.clone(),
                crate::skill_selection::freeze_source(&self.store, &session)
                    .map_err(|_| MediaError::new("not_found", "连接器完整来源无法冻结"))?,
            );
        }
        let revision = self
            .registration_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut state = self.state.lock();
        if self.owner.is_none() || !state.readable {
            return Err(MediaError::unknown(None));
        }
        if sources
            .values()
            .any(|source| crate::skill_selection::check_source(&self.store, source).is_err())
        {
            return Err(MediaError::new(
                "not_found",
                "连接器来源在登记锁等待期间改变",
            ));
        }
        let original_sources = sources.clone();
        let mut connectors = self.connectors.write();
        if connectors.len() >= 64 && !connectors.contains_key(&descriptor.id) {
            return Err(MediaError::new("limit_exceeded", "媒体连接器登记已达上限"));
        }
        let mut unknown = false;
        for record in state
            .document
            .records
            .values_mut()
            .filter(|record| record.connector_id == descriptor.id)
        {
            if record.state == MediaDeliveryState::Dispatching {
                record.state = MediaDeliveryState::NeedsVerification;
                record.obstacle = Some("connector_rebound_during_dispatch".into());
                record.revision = record.revision.saturating_add(1);
                unknown = true;
            }
        }
        connectors.insert(
            descriptor.id.clone(),
            Registration {
                revision,
                binding,
                descriptor,
                connector,
                owner,
                sources,
            },
        );
        drop(connectors);
        self.changes
            .send_modify(|generation| *generation = generation.saturating_add(1));
        if unknown {
            state.closed = true;
            state.document.admission_closed = true;
            self.persist(&mut state, None)?;
        }
        if original_sources
            .values()
            .any(|source| crate::skill_selection::check_source(&self.store, source).is_err())
        {
            return Err(MediaError::delivery(None, true));
        }
        Ok(())
    }

    pub fn connector_directory(
        &self,
        session: &crate::types::Session,
    ) -> Vec<MediaConnectorDescriptor> {
        let Ok(entry) = self.entry_source(session) else {
            return Vec::new();
        };
        let registrations: Vec<_> = self
            .connectors
            .read()
            .values()
            .filter(|registration| {
                session.workspace.as_ref() == Some(&registration.descriptor.project_root)
                    && registration.sources.get(&session.id).is_some_and(|source| {
                        source == &entry && self.scope_current(source, session)
                    })
            })
            .cloned()
            .collect();
        let result = registrations
            .iter()
            .map(|registration| {
                let current = registration.connector.descriptor();
                let mut frozen = registration.descriptor.clone();
                frozen.status = if connector_binding(&current)
                    .is_ok_and(|binding| binding == registration.binding)
                    && [
                        "ready",
                        "missing_dependency",
                        "login_expired",
                        "captcha",
                        "permission_denied",
                        "automation_prohibited",
                        "rate_limited",
                    ]
                    .contains(&current.status.as_str())
                {
                    current.status
                } else {
                    "permission_denied".into()
                };
                frozen.sessions.retain(|id| id == &session.id);
                frozen
            })
            .collect();
        if self.scope_current(&entry, session) {
            result
        } else {
            Vec::new()
        }
    }

    /// Failure closes this capability, not the ordinary chat being started.
    pub(crate) fn begin_task(&self, session: &str, task: &str) {
        let Some(original) = self.store.get_session(session).ok().flatten() else {
            return;
        };
        if !self.source_current(&original) {
            return;
        }
        let Ok(scope) = crate::skill_selection::freeze_source(&self.store, &original) else {
            return;
        };
        let mut state = self.state.lock();
        if self.writable(&state).is_err() {
            return;
        }
        if !self.scope_current(&scope, &original) {
            return;
        }
        if let Some(head) = state.document.heads.get(session) {
            // 相同task ID的旧head不能靠新会话快照补签；新任务必须显式取得新代际。
            if head.task_id == task {
                if head
                    .source
                    .as_ref()
                    .is_none_or(|source| source.invalidated || source.scope != scope)
                {
                    if let Some(source) = state
                        .document
                        .heads
                        .get_mut(session)
                        .and_then(|head| head.source.as_mut())
                        .filter(|source| source.scope.source_generation.is_some())
                    {
                        source.invalidated = true;
                        let _ = self.persist(&mut state, None);
                    }
                    return;
                }
                if !head.stopped {
                    return;
                }
            }
        }
        if state.document.heads.len() >= 4096 && !state.document.heads.contains_key(session) {
            state.closed = true;
            return;
        }
        let generation = state
            .document
            .heads
            .get(session)
            .map_or(1, |head| head.generation.saturating_add(1));
        for source in state
            .document
            .source_bindings
            .values_mut()
            .filter(|source| {
                source.scope.source_session == session
                    && source.scope.source_generation.is_some()
                    && source.scope != scope
            })
        {
            source.invalidated = true;
        }
        let same_source: BTreeSet<_> = state
            .document
            .source_bindings
            .iter()
            .filter(|(_, source)| !source.invalidated && source.scope == scope)
            .map(|(id, _)| id.clone())
            .collect();
        state.document.heads.insert(
            session.into(),
            TaskHead {
                task_id: task.into(),
                generation,
                stopped: false,
                source: Some(FrozenMediaSource {
                    scope: scope.clone(),
                    invalidated: false,
                }),
            },
        );
        for record in
            state.document.records.values_mut().filter(|record| {
                record.source_session == session && same_source.contains(&record.id)
            })
        {
            if matches!(
                record.state,
                MediaDeliveryState::AwaitingUserConfirmation
                    | MediaDeliveryState::Approved
                    | MediaDeliveryState::Blocked
            ) {
                record.state = MediaDeliveryState::Revoked;
                record.decision = None;
                record.revision = record.revision.saturating_add(1);
            }
        }
        let _ = self.persist(&mut state, None);
        if !self.scope_current(&scope, &original) {
            if let Some(source) = state
                .document
                .heads
                .get_mut(session)
                .and_then(|head| head.source.as_mut())
            {
                source.invalidated = true;
            }
            let _ = self.persist(&mut state, None);
        }
        self.changes
            .send_modify(|generation| *generation = generation.saturating_add(1));
    }

    pub(crate) fn stop_session(&self, session: &str) {
        let mut state = self.state.lock();
        if !state.readable || self.owner.is_none() {
            state.closed = true;
            return;
        }
        if let Some(head) = state.document.heads.get_mut(session) {
            head.stopped = true;
            head.generation = head.generation.saturating_add(1);
        }
        let mut unresolved = false;
        for record in state
            .document
            .records
            .values_mut()
            .filter(|record| record.source_session == session)
        {
            if record.state == MediaDeliveryState::Dispatching {
                record.state = MediaDeliveryState::NeedsVerification;
                record.obstacle = Some("source_session_stopped".into());
                unresolved = true;
            } else if matches!(
                record.state,
                MediaDeliveryState::AwaitingUserConfirmation
                    | MediaDeliveryState::Approved
                    | MediaDeliveryState::Blocked
            ) {
                record.state = MediaDeliveryState::Revoked;
                record.decision = None;
            }
            record.revision = record.revision.saturating_add(1);
        }
        state.closed |= unresolved;
        if state.closed {
            state.document.admission_closed = true;
        }
        let _ = self.persist(&mut state, None);
        self.changes
            .send_modify(|generation| *generation = generation.saturating_add(1));
    }

    /// 内部历史兼容读口，不授予当前来源可见性；生产入口必须用list_bound。
    pub fn list(&self, session: &str) -> Result<Vec<MediaDeliveryRecord>, MediaError> {
        self.owner
            .as_ref()
            .filter(|owner| owner.check().is_ok())
            .ok_or_else(|| MediaError::unknown(None))?;
        let state = self.state.lock();
        if !state.readable {
            return Err(MediaError::unknown(None));
        }
        Ok(state
            .document
            .records
            .values()
            .filter(|record| record.source_session == session)
            .map(|record| Self::visible_record(&state, record))
            .collect())
    }

    /// 生产读面必须携可信原会话快照。失效/旧无绑定记录留在内部历史，不向新私域投影。
    pub fn list_bound(
        &self,
        session: &crate::types::Session,
    ) -> Result<Vec<MediaDeliveryRecord>, MediaError> {
        let entry = self.entry_source(session)?;
        self.owner
            .as_ref()
            .filter(|owner| owner.check().is_ok())
            .ok_or_else(|| MediaError::unknown(None))?;
        let mut state = self.state.lock();
        if !state.readable {
            return Err(MediaError::unknown(None));
        }
        if !self.scope_current(&entry, session) {
            return Err(MediaError::delivery(None, false));
        }
        let ids: Vec<_> = state
            .document
            .records
            .values()
            .filter(|record| record.source_session == session.id)
            .map(|record| record.id.clone())
            .collect();
        let mut records = Vec::new();
        for id in ids {
            match self.bound(&mut state, session, &id) {
                Ok(record) => records.push(Self::visible_record(&state, &record)),
                Err(error) if error.code == "not_found" => (),
                Err(error) => return Err(error),
            }
        }
        if !self.scope_current(&entry, session) {
            return Err(MediaError::delivery(None, false));
        }
        Ok(records)
    }

    pub fn get_bound(
        &self,
        session: &crate::types::Session,
        id: &str,
    ) -> Result<MediaDeliveryRecord, MediaError> {
        let entry = self.entry_source(session)?;
        let mut state = self.state.lock();
        let record = self.bound(&mut state, session, id)?;
        let source = Self::record_scope(&state, id)?;
        let shown = Self::visible_record(&state, &record);
        if source != entry || !self.scope_current(&source, session) {
            return Err(MediaError::delivery(None, false));
        }
        Ok(shown)
    }

    fn visible_record(state: &State, record: &MediaDeliveryRecord) -> MediaDeliveryRecord {
        let mut shown = record.clone();
        if (state.operations.contains(&record.id)
            || state.document.publication_pending.contains(&record.id))
            && shown.state == MediaDeliveryState::Published
        {
            // 列表和幂等提案共用视图，不能从重复请求绕过最终发布复核的候选遮罩。
            shown.state = MediaDeliveryState::NeedsVerification;
            shown.obstacle = Some("publication_in_progress".into());
        }
        shown
    }

    pub fn status(&self, session: &str) -> serde_json::Value {
        let owned = self
            .owner
            .as_ref()
            .is_some_and(|owner| owner.check().is_ok());
        let state = self.state.lock();
        serde_json::json!({"schemaVersion":MEDIA_DELIVERY_VERSION,"admissionClosed":state.closed || !owned,
            "readable":state.readable && owned,"exclusiveOwner":owned,
            "taskId":state.document.heads.get(session).map(|head|head.task_id.clone()),
            "taskStopped":state.document.heads.get(session).is_none_or(|head|head.stopped),
            "retryAutomatically":false})
    }

    pub fn status_bound(
        &self,
        session: &crate::types::Session,
    ) -> Result<serde_json::Value, MediaError> {
        let entry = self.entry_source(session)?;
        let mut state = self.state.lock();
        if !state.readable {
            return Err(MediaError::unknown(None));
        }
        if !self.scope_current(&entry, session) {
            return Err(MediaError::delivery(None, false));
        }
        let changed = state
            .document
            .heads
            .get(&session.id)
            .and_then(|head| head.source.as_ref())
            .is_some_and(|source| {
                !source.invalidated
                    && source.scope.source_generation.is_some()
                    && source.scope != entry
            });
        if changed {
            if let Some(source) = state
                .document
                .heads
                .get_mut(&session.id)
                .and_then(|head| head.source.as_mut())
            {
                source.invalidated = true;
            }
            for source in state
                .document
                .source_bindings
                .values_mut()
                .filter(|source| {
                    source.scope.source_session == session.id
                        && source.scope.source_generation.is_some()
                        && source.scope != entry
                })
            {
                source.invalidated = true;
            }
            self.persist(&mut state, None)?;
        }
        let head = state.document.heads.get(&session.id).filter(|head| {
            head.source
                .as_ref()
                .is_some_and(|source| !source.invalidated && source.scope == entry)
        });
        let owned = self
            .owner
            .as_ref()
            .is_some_and(|owner| owner.check().is_ok());
        let result = serde_json::json!({"schemaVersion":MEDIA_DELIVERY_VERSION,"admissionClosed":state.closed || !owned,
            "readable":state.readable && owned,"exclusiveOwner":owned,"taskId":head.map(|head| &head.task_id),
            "taskStopped":head.is_none_or(|head| head.stopped),"retryAutomatically":false});
        if !self.scope_current(&entry, session) {
            return Err(MediaError::delivery(None, false));
        }
        Ok(result)
    }

    #[allow(dead_code)] // 保留旧原生入口；生产管理入口使用checked版本。
    pub(crate) fn propose(
        &self,
        session: &crate::types::Session,
        artifact: MediaArtifact,
        input: MediaDeliveryInput,
    ) -> Result<MediaDeliveryRecord, MediaError> {
        self.propose_checked(session, artifact, input, &|| Ok(()))
    }

    pub(crate) fn propose_checked(
        &self,
        session: &crate::types::Session,
        artifact: MediaArtifact,
        input: MediaDeliveryInput,
        current: &(dyn Fn() -> Result<(), MediaError> + Send + Sync),
    ) -> Result<MediaDeliveryRecord, MediaError> {
        current()?;
        if !reference(&input.request_id)
            || !reference(&input.task_id)
            || !reference(&input.connector_id)
            || !reference(&input.account_ref)
            || !reference(&input.target_ref)
            || !bounded_text(&input.caption, 8192)
            || crate::learning_candidates::is_sensitive_content(&input.caption)
            || !valid_artifact(&artifact)
            || artifact.source_session != session.id
            || artifact.project_root != session.workspace.clone().unwrap_or_default()
            || artifact.task_id.as_ref() != Some(&input.task_id)
            || artifact.path != input.path
        {
            return Err(MediaError::new(
                "invalid_args",
                "任务、产物、目标或正文无效/含敏感值；没有发布",
            ));
        }
        // The proposal path is also a trust boundary. Re-read the frozen
        // project file before accepting a caller-supplied artifact summary;
        // metadata alone must never become evidence of the current bytes.
        if !self.source_current(session) {
            return Err(MediaError::new(
                "not_found",
                "原会话来源已退役、删除或改绑；未读取文件或登记提案",
            ));
        }
        let scope = crate::skill_selection::freeze_source(&self.store, session)
            .map_err(|_| MediaError::new("not_found", "原完整媒体来源不可冻结"))?;
        {
            // 重复ID和旧任务头先核原绑定；不能先读取新私域文件，再把它当作旧登记的材料。
            let mut state = self.state.lock();
            current()?;
            if !state.readable
                || self
                    .owner
                    .as_ref()
                    .is_none_or(|owner| owner.check().is_err())
            {
                return Err(MediaError::unknown(Some(&input.request_id)));
            }
            if let Some(previous) = state.document.records.values().find(|record| {
                record.source_session == session.id
                    && record.task_id == input.task_id
                    && record.request_id == input.request_id
            }) {
                let id = previous.id.clone();
                self.bound(&mut state, session, &id)?;
            } else {
                self.writable(&state)?;
                self.proposal_task(&mut state, session, &input.task_id, &scope)?;
            }
            if !self.scope_current(&scope, session) {
                return Err(MediaError::new("not_found", "材料读取前原完整来源变化"));
            }
        }
        super::inspect_artifact_for_task(session, &artifact, &input.task_id)?;
        let mut state = self.state.lock();
        current()?;
        if !state.readable
            || self
                .owner
                .as_ref()
                .is_none_or(|owner| owner.check().is_err())
        {
            return Err(MediaError::unknown(Some(&input.request_id)));
        }
        if !self.scope_current(&scope, session) {
            return Err(MediaError::new(
                "not_found",
                "读取或账本锁等待期间原会话来源变化；不登记或交付旧提案",
            ));
        }
        let registration = self
            .connectors
            .read()
            .get(&input.connector_id)
            .filter(|registration| {
                session.workspace.as_ref() == Some(&registration.descriptor.project_root)
                    && registration
                        .sources
                        .get(&session.id)
                        .is_some_and(|source| source == &scope)
            })
            .cloned();
        let connector_revision = registration
            .as_ref()
            .map_or(0, |registration| registration.revision);
        let connector_fingerprint = registration
            .map(|registration| registration.binding)
            .unwrap_or_default();
        let fingerprint = proposal_fingerprint(
            &artifact,
            &input,
            connector_revision,
            &connector_fingerprint,
            Some(&scope),
        )
        .map_err(|_| MediaError::new("invalid_args", "媒体摘要编码失败"))?;
        if let Some(previous) = state.document.records.values().find(|record| {
            record.source_session == session.id
                && record.task_id == input.task_id
                && record.request_id == input.request_id
        }) {
            let previous = previous.clone();
            self.bound(&mut state, session, &previous.id)?;
            if previous.fingerprint != fingerprint {
                return Err(MediaError::new(
                    "conflict",
                    "同一请求ID不能更换产物、正文、账号或目标",
                ));
            }
            current()?;
            if !self.scope_current(&scope, session) {
                return Err(MediaError::new("not_found", "幂等响应交付前原来源变化"));
            }
            return Ok(Self::visible_record(&state, &previous));
        }
        self.writable(&state)?;
        let task_generation = self.proposal_task(&mut state, session, &input.task_id, &scope)?;
        if state.document.records.len() >= 256 {
            return Err(MediaError::new(
                "limit_exceeded",
                "媒体账本已满，不删除未知或历史凭据腾出槽",
            ));
        }
        let record = MediaDeliveryRecord {
            id: crate::types::new_id(),
            revision: 1,
            source_session: session.id.clone(),
            project_root: artifact.project_root.clone(),
            task_id: input.task_id,
            task_generation,
            request_id: input.request_id,
            artifact,
            connector_id: input.connector_id,
            connector_revision,
            connector_fingerprint,
            account_ref: input.account_ref,
            target_ref: input.target_ref,
            action: input.action,
            caption: input.caption,
            fingerprint,
            decision: None,
            state: MediaDeliveryState::AwaitingUserConfirmation,
            attempts: 0,
            remote_id: None,
            receipt: None,
            obstacle: None,
            updated_at: crate::types::now_iso(),
        };
        current()?;
        if !self.scope_current(&scope, session) {
            return Err(MediaError::new("not_found", "提交前原完整来源变化"));
        }
        state.document.source_bindings.insert(
            record.id.clone(),
            FrozenMediaSource {
                scope: scope.clone(),
                invalidated: false,
            },
        );
        state
            .document
            .records
            .insert(record.id.clone(), record.clone());
        self.persist(&mut state, Some(&record.request_id))?;
        if let Err(error) = current() {
            return Err(if error.commit_unconfirmed {
                error
            } else {
                MediaError::delivery(Some(&record.request_id), true)
            });
        }
        if !self.scope_current(&scope, session) {
            return Err(MediaError::delivery(Some(&record.request_id), true));
        }
        Ok(record)
    }

    fn proposal_task(
        &self,
        state: &mut State,
        session: &crate::types::Session,
        task: &str,
        scope: &crate::types::LearningSourceScope,
    ) -> Result<u64, MediaError> {
        let head = state.document.heads.get(&session.id).ok_or_else(|| {
            MediaError::new("conflict", "没有可信原任务头；不能按会话ID推断本次任务")
        })?;
        if head.stopped
            || head.task_id != task
            || head
                .source
                .as_ref()
                .is_none_or(|source| source.invalidated || &source.scope != scope)
        {
            if head.source.as_ref().is_some_and(|source| {
                !source.invalidated
                    && source.scope.source_generation.is_some()
                    && &source.scope != scope
            }) && self.scope_current(scope, session)
            {
                state
                    .document
                    .heads
                    .get_mut(&session.id)
                    .expect("原锁内head存在")
                    .source
                    .as_mut()
                    .expect("原锁内来源存在")
                    .invalidated = true;
                self.persist(state, None)?;
            }
            return Err(MediaError::new(
                "conflict",
                "原任务已停止、改绑或缺冻结来源，不能重用旧任务头或免确认授权",
            ));
        }
        Ok(head.generation)
    }

    fn current(state: &State, record: &MediaDeliveryRecord) -> bool {
        state
            .document
            .heads
            .get(&record.source_session)
            .is_some_and(|head| {
                !head.stopped
                    && head.task_id == record.task_id
                    && head.generation == record.task_generation
                    && head.source.as_ref().is_some_and(|head_source| {
                        !head_source.invalidated
                            && head_source
                                .scope
                                .source_generation
                                .as_deref()
                                .is_some_and(hash)
                            && state.document.source_bindings.get(&record.id).is_some_and(
                                |source| !source.invalidated && source.scope == head_source.scope,
                            )
                    })
            })
    }

    fn bound(
        &self,
        state: &mut State,
        session: &crate::types::Session,
        id: &str,
    ) -> Result<MediaDeliveryRecord, MediaError> {
        if !state.readable {
            return Err(MediaError::unknown(None));
        }
        self.owner
            .as_ref()
            .filter(|owner| owner.check().is_ok())
            .ok_or_else(|| MediaError::unknown(None))?;
        let record = state
            .document
            .records
            .get(id)
            .filter(|record| record.source_session == session.id)
            .cloned()
            .ok_or_else(|| MediaError::new("not_found", "媒体请求不存在或不属于原来源"))?;
        let source = state.document.source_bindings.get(id).ok_or_else(|| {
            MediaError::new(
                "not_found",
                "旧媒体记录缺完整来源；只供历史治理，不补签当前授权",
            )
        })?;
        if source.scope.source_generation.is_none() {
            return Err(MediaError::new(
                "not_found",
                "旧媒体绑定缺宿主代际；仅保留历史，不补签或确认",
            ));
        }
        if source.invalidated {
            return Err(MediaError::new(
                "not_found",
                "媒体原来源已失效；恢复相同字段不复活旧提案",
            ));
        }
        let old_scope = source.scope.clone();
        if session.workspace.as_ref() != Some(&record.project_root)
            || !self.scope_current(&source.scope, session)
        {
            // 仅在传入快照确实是当前会话时记录已观测的换域；陈旧请求不反转其他正常来源。
            if self.source_current(session) {
                state
                    .document
                    .source_bindings
                    .get_mut(id)
                    .expect("原锁内来源存在")
                    .invalidated = true;
                if let Some(head) = state.document.heads.get_mut(&session.id) {
                    if let Some(source) = &mut head.source {
                        if source.scope == old_scope {
                            source.invalidated = true;
                        }
                    }
                }
                self.persist(state, None)?;
            }
            return Err(MediaError::new(
                "not_found",
                "媒体提案冻结来源与当前完整身份/私域不符",
            ));
        }
        Ok(record)
    }

    /// 仅当前Session字段/通道准入；已冻结的请求或读响应必须另核原scope及耐久代际。
    pub(super) fn source_current(&self, session: &crate::types::Session) -> bool {
        self.store.check_channel_session(session).is_ok()
    }

    fn entry_source(
        &self,
        session: &crate::types::Session,
    ) -> Result<crate::types::LearningSourceScope, MediaError> {
        if !self.source_current(session) {
            return Err(MediaError::new("not_found", "媒体原来源不可见"));
        }
        let source = crate::skill_selection::freeze_source(&self.store, session)
            .map_err(|_| MediaError::new("not_found", "媒体原来源缺完整耐久代际"))?;
        if !self.scope_current(&source, session) {
            return Err(MediaError::new("not_found", "媒体原来源在入口冻结期间变化"));
        }
        Ok(source)
    }

    fn record_scope(
        state: &State,
        id: &str,
    ) -> Result<crate::types::LearningSourceScope, MediaError> {
        state
            .document
            .source_bindings
            .get(id)
            .filter(|source| {
                !source.invalidated && source.scope.source_generation.as_deref().is_some_and(hash)
            })
            .map(|source| source.scope.clone())
            .ok_or_else(|| {
                MediaError::new("not_found", "媒体请求缺有效原宿主代际；不按当前会话补签")
            })
    }

    fn scope_current(
        &self,
        source: &crate::types::LearningSourceScope,
        session: &crate::types::Session,
    ) -> bool {
        source.source_generation.as_deref().is_some_and(hash)
            && self.source_current(session)
            && crate::skill_selection::freeze_source(&self.store, session)
                .is_ok_and(|frozen| &frozen == source)
            && crate::skill_selection::check_source(&self.store, source).is_ok()
    }

    #[allow(dead_code)] // 保留旧原生入口；生产管理入口使用checked版本。
    pub(crate) fn decide(
        &self,
        session: &crate::types::Session,
        id: &str,
        revision: u64,
        fingerprint: &str,
        actor: &str,
        decision: MediaDecision,
    ) -> Result<MediaDeliveryRecord, MediaError> {
        self.decide_checked(session, id, revision, fingerprint, actor, decision, &|| {
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn decide_checked(
        &self,
        session: &crate::types::Session,
        id: &str,
        revision: u64,
        fingerprint: &str,
        actor: &str,
        decision: MediaDecision,
        current: &(dyn Fn() -> Result<(), MediaError> + Send + Sync),
    ) -> Result<MediaDeliveryRecord, MediaError> {
        let mut state = self.state.lock();
        self.writable(&state)?;
        current()?;
        if !self.source_current(session) {
            return Err(MediaError::new("not_found", "原会话来源已变化"));
        }
        let mut record = self.bound(&mut state, session, id)?;
        let source = Self::record_scope(&state, id)?;
        if !self.scope_current(&source, session) {
            return Err(MediaError::new(
                "not_found",
                "原会话来源已退役、删除或改绑；没有修改确认",
            ));
        }
        if actor.is_empty()
            || actor.len() > 256
            || actor.chars().any(char::is_control)
            || record.revision != revision
            || record.fingerprint != fingerprint
            || !Self::current(&state, &record)
            || !matches!(
                record.state,
                MediaDeliveryState::AwaitingUserConfirmation
                    | MediaDeliveryState::Approved
                    | MediaDeliveryState::Blocked
            )
        {
            return Err(MediaError::new(
                "conflict",
                "任务、revision、确认摘要或状态已变化；显式重读，不自动重新批准",
            ));
        }
        record.state = if decision == MediaDecision::Reject {
            MediaDeliveryState::Rejected
        } else {
            MediaDeliveryState::Approved
        };
        record.decision = Some(MediaDecisionRecord {
            actor: actor.into(),
            decision,
            task_id: record.task_id.clone(),
            fingerprint: record.fingerprint.clone(),
            at: crate::types::now_iso(),
        });
        record.revision += 1;
        record.updated_at = crate::types::now_iso();
        current()?;
        self.bound(&mut state, session, id)?;
        state.document.records.insert(id.into(), record.clone());
        self.persist(&mut state, Some(&record.request_id))?;
        if let Err(error) = current() {
            return Err(if error.commit_unconfirmed {
                error
            } else {
                MediaError::delivery(Some(&record.request_id), true)
            });
        }
        if !self.scope_current(&source, session) {
            return Err(MediaError::delivery(Some(&record.request_id), true));
        }
        Ok(record)
    }

    fn registration(
        &self,
        record: &MediaDeliveryRecord,
        observation_only: bool,
    ) -> Result<Registration, MediaError> {
        let registration = self
            .connectors
            .read()
            .get(&record.connector_id)
            .cloned()
            .ok_or_else(|| {
                MediaError::new("blocked", "缺少媒体平台连接器；没有发起上传、登录或发布")
            })?;
        let descriptor = registration.connector.descriptor();
        if (!observation_only && registration.revision != record.connector_revision)
            || descriptor.id != record.connector_id
            || descriptor.project_root != record.project_root
            || !descriptor.sessions.contains(&record.source_session)
            || registration.binding != record.connector_fingerprint
            || connector_binding(&descriptor)? != registration.binding
        {
            return Err(MediaError::new(
                "conflict",
                "连接器绑定已变，旧确认不能用于新后端；只允许完整绑定匹配的原请求核验",
            ));
        }
        let source = registration
            .sources
            .get(&record.source_session)
            .ok_or_else(|| MediaError::new("not_found", "连接器缺完整原来源登记"))?;
        let original = crate::skill_selection::check_source(&self.store, source)
            .map_err(|_| MediaError::new("not_found", "连接器原来源已改绑，不沿用裸会话ID"))?;
        if !self.scope_current(source, &original) {
            return Err(MediaError::new("not_found", "连接器原会话不可用"));
        }
        if descriptor.status != "ready"
            || !descriptor.actions.contains(&record.action)
            || !descriptor.targets.iter().any(|target| {
                target.account_ref == record.account_ref && target.target_ref == record.target_ref
            })
        {
            return Err(MediaError::new(
                "needs_user_action",
                "连接器依赖、登录、权限、验证码、限流或禁止自动化屏障未满足；不尝试绕过",
            ));
        }
        Ok(registration)
    }

    fn uncertain(&self, id: &str, obstacle: &str) {
        let mut state = self.state.lock();
        if let Some(record) = state.document.records.get_mut(id) {
            record.state = MediaDeliveryState::NeedsVerification;
            record.revision = record.revision.saturating_add(1);
            record.obstacle = Some(
                crate::tools::redact_str(obstacle)
                    .chars()
                    .take(256)
                    .collect(),
            );
            record.updated_at = crate::types::now_iso();
        }
        state.closed = true;
        state.document.admission_closed = true;
        let _ = self.persist(&mut state, None);
        self.changes
            .send_modify(|generation| *generation = generation.saturating_add(1));
    }

    fn operation(
        self: &Arc<Self>,
        session: &crate::types::Session,
        id: &str,
        current: &(dyn Fn() -> Result<(), MediaError> + Send + Sync),
    ) -> Result<OperationGuard, MediaError> {
        let mut state = self.state.lock();
        current()?;
        self.bound(&mut state, session, id)?;
        if !state.operations.insert(id.into()) {
            return Err(MediaError::new(
                "conflict",
                "原请求仍在发送、取消或核验收口；不并发核验、不重发，请稍后显式重读",
            ));
        }
        Ok(OperationGuard {
            service: self.clone(),
            id: id.into(),
        })
    }

    fn receipt_matches(record: &MediaDeliveryRecord, receipt: &MediaConnectorReceipt) -> bool {
        receipt.delivery_id == record.id
            && receipt.request_id == record.request_id
            && receipt.request_fingerprint == record.fingerprint
            && receipt.connector_id == record.connector_id
            && receipt.account_ref == record.account_ref
            && receipt.target_ref == record.target_ref
            && receipt.action == record.action
            && receipt.artifact_sha256 == record.artifact.sha256
            && receipt.activity_complete
            && reference(&receipt.remote_id)
            && record.receipt.as_ref().is_none_or(|known| known == receipt)
            && record
                .remote_id
                .as_ref()
                .is_none_or(|known| known == &receipt.remote_id)
    }

    fn save_receipt(
        &self,
        session: &crate::types::Session,
        record: &MediaDeliveryRecord,
        receipt: &MediaConnectorReceipt,
        registration: &Registration,
        observation_only: bool,
    ) -> Result<MediaDeliveryRecord, MediaError> {
        let mut state = self.state.lock();
        if self.owner.is_none() || !state.readable {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        // 真实回执归原耐久请求，不因调用者权限或来源在发送后变化而删除证据。
        let mut latest = state
            .document
            .records
            .get(&record.id)
            .filter(|latest| {
                latest.source_session == record.source_session
                    && latest.project_root == record.project_root
            })
            .cloned()
            .ok_or_else(|| MediaError::unknown(Some(&record.request_id)))?;
        let expected = if observation_only {
            MediaDeliveryState::NeedsVerification
        } else {
            MediaDeliveryState::Dispatching
        };
        let source = Self::record_scope(&state, &record.id).ok();
        if latest.fingerprint != record.fingerprint
            || latest.attempts != 1
            || !matches!(
                latest.state,
                MediaDeliveryState::Dispatching | MediaDeliveryState::NeedsVerification
            )
            || !Self::receipt_matches(&latest, receipt)
        {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        let may_continue = latest.revision == record.revision
            && latest.state == expected
            && state
                .document
                .source_bindings
                .get(&latest.id)
                .is_some_and(|source| {
                    !source.invalidated && self.scope_current(&source.scope, session)
                })
            && (observation_only || (!state.closed && Self::current(&state, &latest)))
            && self
                .connectors
                .read()
                .get(&record.connector_id)
                .is_some_and(|current| {
                    current.revision == registration.revision
                        && current.binding == record.connector_fingerprint
                });
        // A valid receipt is evidence, not a completed resource settlement or
        // permission to deliver success. A stop/rebind after sending must not
        // discard the old connector's exact receipt, nor authorize settlement.
        latest.remote_id = Some(receipt.remote_id.clone());
        latest.receipt = Some(receipt.clone());
        latest.revision = latest.revision.saturating_add(1);
        latest.updated_at = crate::types::now_iso();
        state
            .document
            .records
            .insert(latest.id.clone(), latest.clone());
        self.persist(&mut state, Some(&latest.request_id))?;
        if !may_continue
            || !source
                .as_ref()
                .is_some_and(|source| self.scope_current(source, session))
        {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        Ok(latest)
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn dispatch(
        self: &Arc<Self>,
        session: &crate::types::Session,
        id: &str,
        revision: u64,
    ) -> Result<MediaDeliveryRecord, MediaError> {
        self.dispatch_until(
            session,
            id,
            revision,
            tokio::time::Instant::now() + Duration::from_secs(120),
        )
        .await
    }

    #[cfg(test)]
    #[cfg(unix)]
    pub(super) async fn dispatch_until(
        self: &Arc<Self>,
        session: &crate::types::Session,
        id: &str,
        revision: u64,
        deadline: tokio::time::Instant,
    ) -> Result<MediaDeliveryRecord, MediaError> {
        self.dispatch_audited_until(session, id, revision, deadline, |_| Ok(()), |_| Ok(()))
            .await
    }

    #[allow(dead_code)] // 旧内部适配器只补默认current，不复制发送状态机。
    pub(super) async fn dispatch_audited_until<F, N>(
        self: &Arc<Self>,
        session: &crate::types::Session,
        id: &str,
        revision: u64,
        deadline: tokio::time::Instant,
        result_audit: F,
        notify: N,
    ) -> Result<MediaDeliveryRecord, MediaError>
    where
        F: FnOnce(&MediaDeliveryRecord) -> Result<(), MediaError> + Send,
        N: FnOnce(&MediaDeliveryRecord) -> Result<(), MediaError> + Send,
    {
        self.dispatch_guarded_audited_until(
            session,
            id,
            revision,
            deadline,
            result_audit,
            notify,
            &|| Ok(()),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_guarded_audited_until<F, N>(
        self: &Arc<Self>,
        session: &crate::types::Session,
        id: &str,
        revision: u64,
        deadline: tokio::time::Instant,
        result_audit: F,
        notify: N,
        current: &(dyn Fn() -> Result<(), MediaError> + Send + Sync),
    ) -> Result<MediaDeliveryRecord, MediaError>
    where
        F: FnOnce(&MediaDeliveryRecord) -> Result<(), MediaError> + Send,
        N: FnOnce(&MediaDeliveryRecord) -> Result<(), MediaError> + Send,
    {
        current()?;
        let _operation = self.operation(session, id, current)?;
        let (mut record, source) = {
            let mut state = self.state.lock();
            self.writable(&state)?;
            current()?;
            let record = self.bound(&mut state, session, id)?;
            let source = Self::record_scope(&state, id)?;
            (record, source)
        };
        if record.revision != revision
            || record.state != MediaDeliveryState::Approved
            || record.attempts != 0
            || !record.decision.as_ref().is_some_and(|decision| {
                decision.decision != MediaDecision::Reject
                    && decision.fingerprint == record.fingerprint
                    && decision.task_id == record.task_id
            })
        {
            return Err(MediaError::new(
                "conflict",
                "媒体请求未明确批准、已变化或曾发送；只读核验，不重发",
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::new(
                "timeout",
                "原请求在准入前已截止；未预留外发资源或调用连接器",
            ));
        }
        let registration = match self.registration(&record, false) {
            Ok(registration) => registration,
            Err(error) => {
                let mut state = self.state.lock();
                current()?;
                let mut blocked = self.bound(&mut state, session, id)?;
                if blocked.revision != revision {
                    return Err(MediaError::new("conflict", "请求在依赖检查期间变化"));
                }
                blocked.state = MediaDeliveryState::Blocked;
                blocked.obstacle = Some(error.code.clone());
                blocked.revision += 1;
                current()?;
                self.bound(&mut state, session, id)?;
                state.document.records.insert(id.into(), blocked);
                self.persist(&mut state, Some(&record.request_id))?;
                return Err(error);
            }
        };
        if !self.scope_current(&source, session) {
            return Err(MediaError::new(
                "conflict",
                "原会话来源已删除、退役或改绑；未读取文件或发送",
            ));
        }
        let (artifact, bytes) =
            super::inspect_artifact_for_task(session, &record.artifact, &record.task_id)?;
        if artifact != record.artifact {
            return Err(MediaError::new(
                "conflict",
                "产物字节/格式已变化；旧确认不能用于新内容",
            ));
        }
        if !self.scope_current(&source, session) {
            return Err(MediaError::new(
                "conflict",
                "原会话来源已删除、退役或改绑；未发送",
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::new(
                "timeout",
                "原请求在资源预留前已截止；未调用连接器",
            ));
        }
        let mut resources = registration.owner.reserve(&record, false)?;
        resources.check_dispatched(&record)?;
        current()?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::new(
                "timeout",
                "原请求在读取、授权或资源预留期间截止；未写发送marker或调用连接器",
            ));
        }
        {
            // Same lock covers stop/new-task and the durable single-send CAS.
            let mut state = self.state.lock();
            self.writable(&state)?;
            current()?;
            let latest = self.bound(&mut state, session, id)?;
            if tokio::time::Instant::now() >= deadline
                || !self.scope_current(&source, session)
                || latest.revision != revision
                || !Self::current(&state, &latest)
                || self
                    .connectors
                    .read()
                    .get(&record.connector_id)
                    .is_none_or(|current| current.revision != registration.revision)
            {
                return Err(MediaError::new(
                    "conflict",
                    "原任务停止/换轮或连接器已变；未发送",
                ));
            }
            record.state = MediaDeliveryState::Dispatching;
            record.attempts = 1;
            record.revision += 1;
            record.updated_at = crate::types::now_iso();
            state.document.records.insert(id.into(), record.clone());
            self.persist(&mut state, Some(&record.request_id))?;
        }
        let mut guard = DispatchGuard {
            service: self.clone(),
            id: id.into(),
            complete: false,
            obstacle: "dispatch_future_or_publication_dropped",
        };
        // Final owner check is after the durable send marker and immediately
        // before handing any material bytes to the connector.
        resources
            .check_dispatched(&record)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        current().map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        let mut changes = self.changes.subscribe();
        self.check_active(session, &record, &source, registration.revision)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        current().map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        if !self.scope_current(&source, session) {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        // A stop/rebind can interrupt this future without claiming the remote
        // action stopped. The original owner keeps all unknown reservations.
        let output = {
            let send = registration.connector.dispatch(&record, &bytes);
            tokio::pin!(send);
            let elapsed = tokio::time::sleep_until(deadline);
            tokio::pin!(elapsed);
            loop {
                tokio::select! {
                    biased;
                    changed = changes.changed() => {
                        if changed.is_err() || self.check_active(session, &record, &source, registration.revision).is_err() {
                            break None;
                        }
                    }
                    _ = &mut elapsed => break None,
                    result = &mut send => break Some(result),
                }
            }
        };
        let receipt = match output {
            Some(Ok(receipt)) if Self::receipt_matches(&record, &receipt) => receipt,
            _ => {
                self.uncertain(id, "dispatch_timeout_disconnect_or_unconfirmed_receipt");
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    registration.connector.request_cancel(&record),
                )
                .await;
                guard.complete = true;
                return Err(MediaError::unknown(Some(&record.request_id)));
            }
        };
        record = self.save_receipt(session, &record, &receipt, &registration, false)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        self.check_active(session, &record, &source, registration.revision)?;
        self.registration(&record, false)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .check_dispatched(&record)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .confirm_completion(&record, &receipt)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        self.check_active(session, &record, &source, registration.revision)?;
        resources
            .check_dispatched(&record)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        if !self.scope_current(&source, session) {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        resources
            .settle(&record, &receipt)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .check_dispatched(&record)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        // Audit the candidate before the final state commit. Until this audit
        // is durable the ledger remains Dispatching, so a crash/reopen cannot
        // expose Published without the matching publication-preparation row.
        let mut published = record.clone();
        published.state = MediaDeliveryState::Published;
        published.revision += 1;
        published.updated_at = crate::types::now_iso();
        result_audit(&published).map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        // 元数据事件也只投影候选；其慢同步写入不得晚于最终Published提交。
        notify(&published).map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        if !self.scope_current(&source, session) {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        self.registration(&record, false)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .check_dispatched(&record)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        {
            let mut state = self.state.lock();
            let latest = self
                .bound(&mut state, session, id)
                .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
            if tokio::time::Instant::now() >= deadline
                || state.closed
                || latest.revision != record.revision
                || latest.state != MediaDeliveryState::Dispatching
                || !Self::current(&state, &record)
                || self
                    .connectors
                    .read()
                    .get(&record.connector_id)
                    .is_none_or(|current| {
                        current.revision != registration.revision
                            || current.binding != record.connector_fingerprint
                    })
            {
                drop(state);
                self.uncertain(id, "authorization_or_task_changed_after_dispatch");
                guard.complete = true;
                return Err(MediaError::unknown(Some(&record.request_id)));
            }
            record = published;
            state.document.records.insert(id.into(), record.clone());
            state.document.publication_pending.insert(id.into());
            self.persist(&mut state, Some(&record.request_id))?;
        }
        // Durable I/O and a synchronous owner can also exceed the deadline.
        // Their late return never turns into a delivered success response.
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        self.registration(&record, false)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .check_dispatched(&record)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        self.check_publication(
            session,
            &record,
            &source,
            registration.revision,
            true,
            false,
        )?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        self.confirm_publication(
            session,
            &record,
            &source,
            registration.revision,
            true,
            deadline,
        )?;
        // 发布事实及最后确认已经耐久；之后仅交付失权，不用unknown guard反转真实完成。
        guard.complete = true;
        self.check_publication(session, &record, &source, registration.revision, true, true)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::delivery(Some(&record.request_id), true));
        }
        Ok(record)
    }

    fn confirm_publication(
        &self,
        session: &crate::types::Session,
        record: &MediaDeliveryRecord,
        source: &crate::types::LearningSourceScope,
        registration_revision: u64,
        require_current: bool,
        deadline: tokio::time::Instant,
    ) -> Result<(), MediaError> {
        self.check_publication(
            session,
            record,
            source,
            registration_revision,
            require_current,
            false,
        )?;
        let mut state = self.state.lock();
        let latest = self
            .bound(&mut state, session, &record.id)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        if tokio::time::Instant::now() >= deadline
            || !self.scope_current(source, session)
            || latest.revision != record.revision
            || latest.state != MediaDeliveryState::Published
            || !state.operations.contains(&record.id)
            || !state.document.publication_pending.contains(&record.id)
            || (require_current && (state.closed || !Self::current(&state, &latest)))
            || self
                .connectors
                .read()
                .get(&record.connector_id)
                .is_none_or(|current| {
                    current.revision != registration_revision
                        || current.binding != record.connector_fingerprint
                })
        {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        state.document.publication_pending.remove(&record.id);
        if let Err(error) = self.persist(&mut state, Some(&record.request_id)) {
            state.document.publication_pending.insert(record.id.clone());
            return Err(error);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check_publication(
        &self,
        session: &crate::types::Session,
        record: &MediaDeliveryRecord,
        source: &crate::types::LearningSourceScope,
        registration_revision: u64,
        require_current: bool,
        confirmed: bool,
    ) -> Result<(), MediaError> {
        self.owner
            .as_ref()
            .filter(|owner| owner.check().is_ok())
            .ok_or_else(|| MediaError::unknown(Some(&record.request_id)))?;
        let unavailable = || {
            if confirmed {
                MediaError::delivery(Some(&record.request_id), true)
            } else {
                MediaError::unknown(Some(&record.request_id))
            }
        };
        if !self.scope_current(source, session) {
            return Err(unavailable());
        }
        let mut state = self.state.lock();
        let latest = self
            .bound(&mut state, session, &record.id)
            .map_err(|error| {
                if error.code == "not_found" {
                    unavailable()
                } else {
                    MediaError::unknown(Some(&record.request_id))
                }
            })?;
        if latest.revision != record.revision
            || latest.state != MediaDeliveryState::Published
            || (require_current && (state.closed || !Self::current(&state, &latest)))
            || self
                .connectors
                .read()
                .get(&record.connector_id)
                .is_none_or(|current| {
                    current.revision != registration_revision
                        || current.binding != record.connector_fingerprint
                })
        {
            return Err(unavailable());
        }
        if !self.scope_current(source, session) {
            return Err(unavailable());
        }
        Ok(())
    }

    fn check_active(
        &self,
        session: &crate::types::Session,
        record: &MediaDeliveryRecord,
        source: &crate::types::LearningSourceScope,
        registration_revision: u64,
    ) -> Result<(), MediaError> {
        self.owner
            .as_ref()
            .filter(|owner| owner.check().is_ok())
            .ok_or_else(|| MediaError::unknown(Some(&record.request_id)))?;
        if !self.scope_current(source, session) {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        let mut state = self.state.lock();
        let latest = self
            .bound(&mut state, session, &record.id)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        if state.closed
            || latest.revision != record.revision
            || latest.state != MediaDeliveryState::Dispatching
            || !Self::current(&state, &latest)
            || self
                .connectors
                .read()
                .get(&record.connector_id)
                .is_none_or(|current| {
                    current.revision != registration_revision
                        || current.binding != record.connector_fingerprint
                })
        {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        if !self.scope_current(source, session) {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        Ok(())
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn verify(
        self: &Arc<Self>,
        session: &crate::types::Session,
        id: &str,
    ) -> Result<MediaDeliveryRecord, MediaError> {
        self.verify_until(
            session,
            id,
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await
    }

    #[cfg(test)]
    #[cfg(unix)]
    pub(super) async fn verify_until(
        self: &Arc<Self>,
        session: &crate::types::Session,
        id: &str,
        deadline: tokio::time::Instant,
    ) -> Result<MediaDeliveryRecord, MediaError> {
        self.verify_audited_until(session, id, deadline, |_| Ok(()), |_| Ok(()))
            .await
    }

    #[allow(dead_code)] // 旧内部适配器只补默认current，不复制核验状态机。
    pub(super) async fn verify_audited_until<F, N>(
        self: &Arc<Self>,
        session: &crate::types::Session,
        id: &str,
        deadline: tokio::time::Instant,
        result_audit: F,
        notify: N,
    ) -> Result<MediaDeliveryRecord, MediaError>
    where
        F: FnOnce(&MediaDeliveryRecord) -> Result<(), MediaError> + Send,
        N: FnOnce(&MediaDeliveryRecord) -> Result<(), MediaError> + Send,
    {
        self.verify_guarded_audited_until(session, id, deadline, result_audit, notify, &|| Ok(()))
            .await
    }

    pub(super) async fn verify_guarded_audited_until<F, N>(
        self: &Arc<Self>,
        session: &crate::types::Session,
        id: &str,
        deadline: tokio::time::Instant,
        result_audit: F,
        notify: N,
        current: &(dyn Fn() -> Result<(), MediaError> + Send + Sync),
    ) -> Result<MediaDeliveryRecord, MediaError>
    where
        F: FnOnce(&MediaDeliveryRecord) -> Result<(), MediaError> + Send,
        N: FnOnce(&MediaDeliveryRecord) -> Result<(), MediaError> + Send,
    {
        current()?;
        let _operation = self.operation(session, id, current)?;
        let (mut record, source) = {
            let mut state = self.state.lock();
            if self
                .owner
                .as_ref()
                .is_none_or(|owner| owner.check().is_err())
                || !state.readable
            {
                return Err(MediaError::unknown(None));
            }
            current()?;
            let record = self.bound(&mut state, session, id)?;
            let source = Self::record_scope(&state, id)?;
            (record, source)
        };
        if record.state != MediaDeliveryState::NeedsVerification || record.attempts != 1 {
            return Err(MediaError::new(
                "conflict",
                "此请求不处于已发送待核验态；核验不提供发送入口",
            ));
        }
        if !self.scope_current(&source, session) {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        let registration = self.registration(&record, true)?;
        let mut resources = registration.owner.reserve(&record, true)?;
        resources.check_dispatched(&record)?;
        current()?;
        {
            let mut state = self.state.lock();
            current()?;
            let latest = self.bound(&mut state, session, id)?;
            if latest.revision != record.revision
                || latest.state != MediaDeliveryState::NeedsVerification
                || self
                    .connectors
                    .read()
                    .get(&record.connector_id)
                    .is_none_or(|current| current.revision != registration.revision)
            {
                return Err(MediaError::new(
                    "conflict",
                    "核验准备期间原请求或连接器变化；未交付旧材料",
                ));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        current()?;
        if !self.scope_current(&source, session) {
            return Err(MediaError::new(
                "not_found",
                "原请求冻结来源在核验材料交付前变化",
            ));
        }
        let observation =
            tokio::time::timeout_at(deadline, registration.connector.observe(&record)).await;
        let receipt = match observation {
            Ok(Ok(MediaConnectorObservation::Confirmed(receipt)))
                if Self::receipt_matches(&record, &receipt) =>
            {
                receipt
            }
            Ok(Ok(MediaConnectorObservation::NeedsUserAction(_))) => {
                return Err(MediaError::new(
                    "needs_user_action",
                    "原平台要求用户处理权限、登录、验证码或风控；没有重发",
                ))
            }
            _ => return Err(MediaError::unknown(Some(&record.request_id))),
        };
        record = self.save_receipt(session, &record, &receipt, &registration, true)?;
        let mut guard = DispatchGuard {
            service: self.clone(),
            id: id.into(),
            complete: false,
            obstacle: "verification_or_result_publication_unconfirmed",
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        self.registration(&record, true)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .confirm_completion(&record, &receipt)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .check_dispatched(&record)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        if !self.scope_current(&source, session) {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        resources
            .settle(&record, &receipt)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .check_dispatched(&record)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        let mut published = record.clone();
        published.state = MediaDeliveryState::Published;
        published.revision += 1;
        published.updated_at = crate::types::now_iso();
        result_audit(&published).map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        notify(&published).map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        if !self.scope_current(&source, session) {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        self.registration(&record, true)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .check_dispatched(&record)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        let mut state = self.state.lock();
        let mut latest = self
            .bound(&mut state, session, id)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        if tokio::time::Instant::now() >= deadline
            || latest.revision != record.revision
            || latest.state != MediaDeliveryState::NeedsVerification
            || self
                .connectors
                .read()
                .get(&record.connector_id)
                .is_none_or(|current| {
                    current.revision != registration.revision
                        || current.binding != record.connector_fingerprint
                })
        {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        latest = published;
        state.document.records.insert(id.into(), latest.clone());
        state.document.publication_pending.insert(id.into());
        self.persist(&mut state, Some(&record.request_id))?;
        drop(state);
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        self.registration(&record, true)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        resources
            .check_dispatched(&latest)
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        self.check_publication(
            session,
            &latest,
            &source,
            registration.revision,
            false,
            false,
        )?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::unknown(Some(&record.request_id)));
        }
        self.confirm_publication(
            session,
            &latest,
            &source,
            registration.revision,
            false,
            deadline,
        )?;
        // Observation never reopens admission or restores old confirmations.
        guard.complete = true;
        self.check_publication(
            session,
            &latest,
            &source,
            registration.revision,
            false,
            true,
        )?;
        if tokio::time::Instant::now() >= deadline {
            return Err(MediaError::delivery(Some(&record.request_id), true));
        }
        Ok(latest)
    }
}

struct OperationGuard {
    service: Arc<MediaDeliveryService>,
    id: String,
}
impl Drop for OperationGuard {
    fn drop(&mut self) {
        self.service.state.lock().operations.remove(&self.id);
    }
}

struct DispatchGuard {
    service: Arc<MediaDeliveryService>,
    id: String,
    complete: bool,
    obstacle: &'static str,
}
impl Drop for DispatchGuard {
    fn drop(&mut self) {
        if !self.complete {
            self.service.uncertain(&self.id, self.obstacle);
        }
    }
}
