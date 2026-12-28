//! 独立于远程 Nexus `LinkTarget` 的实验性物理设备领域模型。
//!
//! 这里只定义稳定的设备标识、能力授权与运行状态；设备凭据、临时配对材料和
//! 媒体正文不得进入这些普通领域记录。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{broadcast, watch};

mod lifecycle;
mod management;
mod media;
mod recovery;
pub use recovery::DeviceRecoveryVerification;
#[cfg(all(test, unix))]
mod integration_tests;
#[cfg(test)]
mod safety_tests;
pub use management::DeviceManagement;
pub(crate) use media::persist_capture;
pub(crate) use media::read_audio_asset;
pub(crate) use media::{audio_duration_ms, capture_byte_limit, validate_capture};

tokio::task_local! { pub(crate) static DEVICE_REQUEST_ID: String; }

/// 设备连接所使用的传输或设备协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransport {
    Bluetooth,
    SystemAudio,
    WifiHttpJpeg,
    OnvifSnapshot,
}

/// 物理设备的主要类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Speaker,
    Camera,
    Other,
}

/// 设备适配器可明确声明的动作能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceCapability {
    AudioOutput,
    ImageCapture,
}

/// 已由用户批准的能力授权。凭据只由服务端安全存储管理，不属于 grant。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceGrant {
    pub id: String,
    pub device_id: String,
    pub capabilities: BTreeSet<DeviceCapability>,
    /// 旧授权缺少主体时仍可回读，但不能授权任何 Agent 动作。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub granted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
}

impl DeviceGrant {
    pub fn is_active(&self) -> bool {
        self.revoked_at.is_none()
    }

    pub fn allows(&self, capability: DeviceCapability) -> bool {
        self.is_active() && self.capabilities.contains(&capability)
    }

    pub fn allows_for(
        &self,
        agent_id: &str,
        session_id: &str,
        capability: DeviceCapability,
    ) -> bool {
        self.allows(capability)
            && !agent_id.trim().is_empty()
            && !session_id.trim().is_empty()
            && self.agent_id.as_deref() == Some(agent_id)
            && self
                .session_id
                .as_deref()
                .is_none_or(|scope| scope == session_id)
    }
}

/// 持久设备登记。与 `config::LinkTarget` 分域、分授权、分执行路径。
///
/// `endpoint` 仅用于保存用户批准的非凭据端点引用；访问令牌、密码和配对密钥
/// 必须存放于服务端安全配置，不得填入此结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRecord {
    pub id: String,
    pub name: String,
    pub transport: DeviceTransport,
    pub kind: DeviceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// 用户确认发现/配对时冻结的网络地址；旧记录缺绑定时必须重新确认配对。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub approved_addresses: BTreeSet<IpAddr>,
    /// 配对时冻结适配器身份；旧登记缺绑定时不静默选择另一个后端。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_id: Option<String>,
    #[serde(default)]
    pub capabilities: BTreeSet<DeviceCapability>,
    #[serde(default)]
    pub grants: Vec<DeviceGrant>,
    #[serde(default = "device_enabled_by_default")]
    pub enabled: bool,
}

fn device_enabled_by_default() -> bool {
    true
}

/// 易于 API / 事件稳定表达的设备连接状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceStatus {
    Unknown,
    Discovered,
    Unpaired,
    Disconnected,
    Connecting,
    Connected,
    Disconnecting,
    Unsupported,
    Unavailable,
    Error,
}

/// 稳定的设备失败类别；具体平台错误不得改变类别契约。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceErrorCategory {
    Unsupported,
    Unavailable,
    Forbidden,
    InvalidRequest,
    NotFound,
    Conflict,
    LimitExceeded,
    InvalidMedia,
    Cancelled,
    Internal,
    #[serde(rename = "device_commit_unconfirmed")]
    CommitUnconfirmed,
}

/// 可安全传递到管理面或事件流的设备错误摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceError {
    pub category: DeviceErrorCategory,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

impl DeviceError {
    pub fn new(category: DeviceErrorCategory, message: impl Into<String>) -> Self {
        Self {
            category,
            message: message.into(),
            request_id: None,
        }
    }
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.category.as_str(), self.message)
    }
}

impl std::error::Error for DeviceError {}

impl DeviceErrorCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::Unavailable => "unavailable",
            Self::Forbidden => "forbidden",
            Self::InvalidRequest => "invalid_request",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::LimitExceeded => "limit_exceeded",
            Self::InvalidMedia => "invalid_media",
            Self::Cancelled => "cancelled",
            Self::Internal => "internal",
            Self::CommitUnconfirmed => "device_commit_unconfirmed",
        }
    }
}

/// 设备适配器契约版本。能力协议演进时递增，旧适配器不得被静默当作新能力。
pub const DEVICE_ADAPTER_API_VERSION: u32 = 1;
const MAX_AUDIT_EVENTS: usize = 4096;

/// 所有设备管理/动作请求的最小上下文。`request_id` 会进入审计和状态事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRequestContext {
    pub request_id: String,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl DeviceRequestContext {
    pub fn new(actor: impl Into<String>, session_id: Option<String>) -> Self {
        Self {
            request_id: DEVICE_REQUEST_ID
                .try_with(Clone::clone)
                .unwrap_or_else(|_| crate::types::new_id()),
            actor: actor.into(),
            session_id,
        }
    }
}

/// 用户主动发起的一次有界发现请求；适配器不得扩展其范围或创建后台扫描。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscoveryRequest {
    pub transport: DeviceTransport,
    /// 蓝牙为用户选择的本机适配器范围；Wi-Fi 为指定的单个快照地址。
    pub scope: String,
    pub duration_secs: u64,
    #[serde(default)]
    pub max_results: usize,
}

/// 适配器发现出的待授权候选，不代表已配对或可执行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCandidate {
    pub id: String,
    pub name: String,
    pub transport: DeviceTransport,
    pub kind: DeviceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub capabilities: BTreeSet<DeviceCapability>,
}

/// 设备运行态只保存连接状态和错误摘要，不保存句柄、凭据或媒体正文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRuntimeState {
    pub status: DeviceStatus,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<DeviceError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

impl Default for DeviceRuntimeState {
    fn default() -> Self {
        Self {
            status: DeviceStatus::Unknown,
            updated_at: crate::types::now_iso(),
            last_error: None,
            request_id: None,
        }
    }
}

/// 管理面/拓扑使用的安全设备快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSnapshot {
    pub record: DeviceRecord,
    pub runtime: DeviceRuntimeState,
}

/// 设备动作的非媒体结果。只有适配器确认成功后才会产生 `succeeded`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceActionReceipt {
    pub request_id: String,
    pub device_id: String,
    pub status: DeviceStatus,
    /// 适配器明确确认该次活动已经结束；连接状态和字节数本身不是完成证据。
    #[serde(default)]
    pub activity_complete: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<usize>,
}

/// 可安全展示的宿主蓝牙能力探测结果；不代表已经发现或连接设备。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BluetoothHostCapabilities {
    pub backend_available: bool,
    pub backend_id: Option<String>,
    pub transports: BTreeSet<DeviceTransport>,
    pub capabilities: BTreeSet<DeviceCapability>,
    pub status: DeviceStatus,
}

/// 适配器面向管理面的安全能力快照，不包含后端句柄或设备凭据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAdapterProbe {
    pub id: String,
    pub api_version: u32,
    pub available: bool,
    pub transports: BTreeSet<DeviceTransport>,
    pub capabilities: BTreeSet<DeviceCapability>,
    pub status: DeviceStatus,
}

/// 摄像头适配器的单帧结果；正文只在受控媒体链路中返回，绝不进入审计事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCapture {
    pub receipt: DeviceActionReceipt,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// 不含媒体正文/凭据的设备审计回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAuditEvent {
    pub request_id: String,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_category: Option<DeviceErrorCategory>,
    pub at: String,
}

/// 版本化设备适配器契约。实现只能通过显式声明的 transport/capability 执行动作。
#[async_trait]
pub trait DeviceAdapter: Send + Sync {
    fn api_version(&self) -> u32 {
        DEVICE_ADAPTER_API_VERSION
    }

    fn id(&self) -> &str;

    fn transports(&self) -> BTreeSet<DeviceTransport>;

    fn capabilities(&self) -> BTreeSet<DeviceCapability>;

    /// 未实现地址绑定契约的网络后端默认不准入；此检查不解析 DNS、不发请求。
    fn approves_record(&self, record: &DeviceRecord) -> bool {
        !matches!(
            record.transport,
            DeviceTransport::WifiHttpJpeg | DeviceTransport::OnvifSnapshot
        )
    }

    /// 独立宿主声明：返回成功时不会留下后台播放/采集。未知后端默认不具备。
    fn synchronous_actions(&self) -> bool {
        false
    }

    fn probe(&self) -> DeviceAdapterProbe {
        DeviceAdapterProbe {
            id: self.id().to_string(),
            api_version: self.api_version(),
            available: true,
            transports: self.transports(),
            capabilities: self.capabilities(),
            status: DeviceStatus::Unknown,
        }
    }

    async fn discover(
        &self,
        request: &DiscoveryRequest,
    ) -> Result<Vec<DeviceCandidate>, DeviceError>;

    async fn pair(&self, candidate: &DeviceCandidate) -> Result<DeviceRecord, DeviceError>;

    async fn unpair(&self, record: &DeviceRecord) -> Result<(), DeviceError>;

    async fn connect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError>;

    async fn disconnect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError>;

    async fn status(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError>;

    async fn audio_play(
        &self,
        _ctx: &DeviceRequestContext,
        _record: &DeviceRecord,
        _audio: &[u8],
    ) -> Result<DeviceActionReceipt, DeviceError> {
        Err(DeviceError::new(
            DeviceErrorCategory::Unsupported,
            "设备适配器未声明音频输出动作",
        ))
    }

    async fn camera_capture(
        &self,
        _ctx: &DeviceRequestContext,
        _record: &DeviceRecord,
    ) -> Result<DeviceCapture, DeviceError> {
        Err(DeviceError::new(
            DeviceErrorCategory::Unsupported,
            "设备适配器未声明图像采集动作",
        ))
    }

    async fn cancel(&self, _request_id: &str) -> Result<(), DeviceError> {
        Err(DeviceError::new(
            DeviceErrorCategory::Unsupported,
            "适配器无法确认动作已停止",
        ))
    }
}

struct ActiveDeviceRequest {
    device_id: String,
    agent_id: String,
    session_id: Option<String>,
    capability: DeviceCapability,
    cancellation: watch::Sender<bool>,
}

struct CaptureConfirmation {
    agent_id: String,
    session_id: String,
    device_id: String,
    expires_at: Instant,
}

/// 丢弃管理future不能解除未知；pending只有完整耐久发布才能清除。
pub(crate) struct DeviceRequestGuard<'a> {
    service: &'a DeviceService,
    request: String,
}
impl Drop for DeviceRequestGuard<'_> {
    fn drop(&mut self) {
        let store = self.service.audit_store.read().clone();
        if store.is_some_and(|store| {
            store
                .pending_devices()
                .map_or(true, |pending| pending.contains(&self.request))
        }) {
            self.service.close_admission();
        }
    }
}

/// 可由解绑、授权撤销或实验开关关闭触发取消的单次动作句柄。
pub struct DeviceActionLease {
    pub request_id: String,
    pub device_id: String,
    pub capability: DeviceCapability,
    record: DeviceRecord,
    adapter: Arc<dyn DeviceAdapter>,
    generation: (u64, u64),
    cancellation: watch::Receiver<bool>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    audit_store: Option<Arc<crate::store::Store>>,
    /// 句柄可离开DeviceService；在途动作仍须阻止另一宿主取得同目录。
    _owner_lease: Option<Arc<crate::store::ServiceOwnerLease>>,
    settled: std::sync::atomic::AtomicBool,
}

impl Drop for DeviceActionLease {
    fn drop(&mut self) {
        if !self.settled.load(std::sync::atomic::Ordering::SeqCst) {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(store) = &self.audit_store {
                let _ = store.device_pending("admission-closed", true);
            }
        }
    }
}

impl DeviceActionLease {
    pub fn is_cancelled(&self) -> bool {
        *self.cancellation.borrow()
    }

    pub async fn cancelled(&mut self) {
        while !self.is_cancelled() && self.cancellation.changed().await.is_ok() {}
    }
}

/// Core 设备注册表与运行态服务。默认没有适配器，因此不会扫描、连接或伪造能力。
pub struct DeviceService {
    closed: Arc<std::sync::atomic::AtomicBool>,
    audit_store: RwLock<Option<Arc<crate::store::Store>>>,
    /// Windows 无设备账本后端。只记录首次绑定时从未使用设备的根，不赋予任何设备权限。
    #[cfg(windows)]
    unused_device_root: Mutex<Option<std::path::PathBuf>>,
    /// 同数据目录单设备写宿主；不与图或普通会话存储共用锁文件。
    owner_lease: Mutex<Option<Arc<crate::store::ServiceOwnerLease>>>,
    recovery_attempted: std::sync::atomic::AtomicBool,
    /// generation只跟随配置变更；普通动作或会话停止也会消耗离线核验资格。
    runtime_touched: std::sync::atomic::AtomicBool,
    generation: std::sync::atomic::AtomicU64,
    session_generations: Mutex<HashMap<String, u64>>,
    /// Sync admission/publication only; never held across an adapter await.
    transition: Mutex<()>,
    pub(crate) management: tokio::sync::Mutex<()>,
    config: RwLock<crate::config::DeviceConnectivityConfig>,
    records: RwLock<BTreeMap<String, DeviceRecord>>,
    candidates: RwLock<BTreeMap<String, DeviceCandidate>>,
    candidate_adapters: RwLock<HashMap<String, String>>,
    runtimes: RwLock<BTreeMap<String, DeviceRuntimeState>>,
    adapters: RwLock<Vec<Arc<dyn DeviceAdapter>>>,
    audits: Mutex<Vec<DeviceAuditEvent>>,
    active: Mutex<HashMap<String, ActiveDeviceRequest>>,
    /// 配置退休不能释放后端句柄或伪造断开；由显式异步生命周期 owner 回收。
    pending_disconnects: Mutex<BTreeMap<String, lifecycle::RetiredDeviceConnection>>,
    reclaim_gate: tokio::sync::Mutex<()>,
    action_settled: tokio::sync::Notify,
    capture_confirmations: Mutex<HashMap<String, CaptureConfirmation>>,
    last_capture: Mutex<HashMap<String, Instant>>,
    discovery_gate: tokio::sync::Mutex<()>,
    events: broadcast::Sender<crate::types::CoreEvent>,
}

impl DeviceService {
    pub fn new(
        config: crate::config::DeviceConnectivityConfig,
        records: Vec<DeviceRecord>,
        events: broadcast::Sender<crate::types::CoreEvent>,
    ) -> Result<Self, DeviceError> {
        Self::validate_records(&records)?;
        let records: BTreeMap<String, DeviceRecord> = records
            .into_iter()
            .map(|record| (record.id.clone(), record))
            .collect();
        let runtimes = records
            .keys()
            .map(|device_id| {
                (
                    device_id.clone(),
                    DeviceRuntimeState {
                        status: DeviceStatus::Unknown,
                        ..Default::default()
                    },
                )
            })
            .collect();
        Ok(Self {
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            audit_store: RwLock::new(None),
            #[cfg(windows)]
            unused_device_root: Mutex::new(None),
            owner_lease: Mutex::new(None),
            recovery_attempted: std::sync::atomic::AtomicBool::new(false),
            runtime_touched: std::sync::atomic::AtomicBool::new(false),
            generation: std::sync::atomic::AtomicU64::new(0),
            session_generations: Mutex::new(HashMap::new()),
            transition: Mutex::new(()),
            management: tokio::sync::Mutex::new(()),
            config: RwLock::new(media::bounded_config(config)),
            records: RwLock::new(records),
            candidates: RwLock::new(BTreeMap::new()),
            candidate_adapters: RwLock::new(HashMap::new()),
            runtimes: RwLock::new(runtimes),
            adapters: RwLock::new(Vec::new()),
            audits: Mutex::new(Vec::new()),
            active: Mutex::new(HashMap::new()),
            pending_disconnects: Mutex::new(BTreeMap::new()),
            reclaim_gate: tokio::sync::Mutex::new(()),
            action_settled: tokio::sync::Notify::new(),
            capture_confirmations: Mutex::new(HashMap::new()),
            last_capture: Mutex::new(HashMap::new()),
            discovery_gate: tokio::sync::Mutex::new(()),
            events,
        })
    }

    pub fn validate_records(records: &[DeviceRecord]) -> Result<(), DeviceError> {
        if records.len() > 256 {
            return Err(DeviceError::new(
                DeviceErrorCategory::LimitExceeded,
                "登记设备超过上限",
            ));
        }
        let mut ids = HashSet::new();
        for record in records {
            if record.id.trim().is_empty()
                || record.name.trim().is_empty()
                || record.id.len() > 256
                || record.name.len() > 256
                || record.grants.len() > 256
                || record.id.chars().any(char::is_control)
                || record.name.chars().any(char::is_control)
            {
                return Err(DeviceError::new(
                    DeviceErrorCategory::InvalidRequest,
                    "设备 id 与名称不能为空",
                ));
            }
            if !ids.insert(record.id.as_str()) {
                return Err(DeviceError::new(
                    DeviceErrorCategory::Conflict,
                    "设备登记包含重复 id",
                ));
            }
            validate_endpoint(record.transport, record.endpoint.as_deref())?;
            if record.approved_addresses.len() > 64
                || !record
                    .approved_addresses
                    .iter()
                    .all(|ip| is_private_lan_ip(*ip, false))
                || !record.approved_addresses.is_empty()
                    && !matches!(
                        record.transport,
                        DeviceTransport::WifiHttpJpeg | DeviceTransport::OnvifSnapshot
                    )
            {
                return Err(DeviceError::new(
                    DeviceErrorCategory::Forbidden,
                    "设备批准地址必须是至多64个明确私网地址，不能扩成任意网段",
                ));
            }
            if record.adapter_id.as_ref().is_some_and(|id| {
                id.is_empty() || id.len() > 128 || id.chars().any(char::is_control)
            }) {
                return Err(DeviceError::new(
                    DeviceErrorCategory::InvalidRequest,
                    "设备适配器绑定无效",
                ));
            }
            let mut grant_ids = HashSet::new();
            for grant in &record.grants {
                if grant.device_id != record.id
                    || grant.id.trim().is_empty()
                    || !grant_ids.insert(grant.id.as_str())
                    || !grant.capabilities.is_subset(&record.capabilities)
                    || grant
                        .agent_id
                        .as_ref()
                        .is_some_and(|id| id.trim().is_empty() || id.len() > 128)
                    || grant
                        .session_id
                        .as_ref()
                        .is_some_and(|id| id.trim().is_empty() || id.len() > 256)
                {
                    return Err(DeviceError::new(
                        DeviceErrorCategory::InvalidRequest,
                        "设备授权标识、设备归属或能力声明无效",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn enabled(&self) -> bool {
        !self.is_closed()
            && self.pending_disconnects.lock().is_empty()
            && self.config.read().enabled
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn bind_audit_store(&self, store: Arc<crate::store::Store>) {
        if self.audit_store.read().is_some() {
            self.close_admission();
            return;
        }
        let lease = recovery::acquire_owner(&store);
        let owns = lease.is_ok();
        *self.owner_lease.lock() = lease.ok();
        let healthy = store
            .pending_devices()
            .is_ok_and(|pending| pending.is_empty())
            && store.device_audits().is_ok();
        #[cfg(windows)]
        // 绑定前有活动时不允许例外。绑定后的普通会话停止也会置 runtime_touched，
        // 此时设备准入始终关闭，停止空会话本身没有提交或回收设备的动作。
        if !owns
            && !self.is_closed()
            && !self
                .runtime_touched
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            *self.unused_device_root.lock() = self.unused_root(&store);
        }
        *self.audit_store.write() = Some(store);
        #[cfg(windows)]
        if self.unused_device_root.lock().is_some() {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        if !owns || !healthy {
            self.close_admission();
        }
    }

    /// 只接受两个设备目录都明确不存在。旧账本、空目录、链接、拒绝访问都须保持未知。
    #[cfg(windows)]
    fn unused_root(&self, store: &crate::store::Store) -> Option<std::path::PathBuf> {
        use std::os::windows::fs::MetadataExt;
        if self.config.read().enabled || !self.records.read().is_empty() || self.generation() != 0 {
            return None;
        }
        let root = store.root();
        // Store::root 返回显示字符串，路径若有损转换则不能据此认定目录不存在。
        if root.contains(char::REPLACEMENT_CHARACTER) {
            return None;
        }
        let metadata = std::fs::symlink_metadata(&root).ok()?;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
        let root = std::fs::canonicalize(root).ok()?;
        for directory in ["device_admission", "device_audit"] {
            if !matches!(std::fs::symlink_metadata(root.join(directory)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            {
                return None;
            }
        }
        Some(root)
    }

    pub(crate) fn has_unconfirmed_config_commit(&self, store: &crate::store::Store) -> bool {
        if self.has_pending_connection_reclaims() {
            return true;
        }
        if !self.is_closed() {
            return false;
        }
        #[cfg(windows)]
        {
            let mut unused = self.unused_device_root.lock();
            if let Some(original) = unused.as_ref() {
                if self
                    .audit_store
                    .read()
                    .as_deref()
                    .is_some_and(|bound| std::ptr::eq(bound, store))
                    && self.unused_root(store).as_ref() == Some(original)
                {
                    return false;
                }
                // 观察到证据或核验失败后，删回原路径也不能恢复本进程的例外。
                *unused = None;
            }
        }
        store
            .pending_devices()
            .map_or(true, |pending| !pending.is_empty())
    }

    fn journal(&self, request: &str, pending: bool) -> Result<(), DeviceError> {
        let store = self.audit_store.read().clone();
        if let Some(store) = store {
            if self.owner_lease.lock().is_none() {
                return Err(DeviceError::new(
                    DeviceErrorCategory::CommitUnconfirmed,
                    "未持有设备目录独占写宿主；不写入、不清除预留",
                ));
            }
            if store.device_pending(request, pending).is_err() {
                self.close_admission();
                return Err(DeviceError::new(
                    DeviceErrorCategory::CommitUnconfirmed,
                    "设备耐久准入记录写入未知",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn close_admission(&self) {
        #[cfg(windows)]
        self.unused_device_root.lock().take();
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        // 故障可能发生在准入持锁期间，不能重入同一把锁。
        if let Some(active) = self.active.try_lock() {
            for entry in active.values() {
                entry.cancellation.send_replace(true);
            }
        }
        if let Some(mut confirmations) = self.capture_confirmations.try_lock() {
            confirmations.clear();
        }
        let store = self.audit_store.read().clone();
        if let Some(store) = store.filter(|_| self.owner_lease.lock().is_some()) {
            let _ = store.device_pending("admission-closed", true);
        }
    }

    fn confirmed_commit(&self) -> Result<(), DeviceError> {
        let persisted = self.audit_store.read().is_some();
        let owned = !persisted
            || self
                .owner_lease
                .lock()
                .as_ref()
                .is_some_and(|owner| owner.check().is_ok());
        if !owned {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if self.is_closed() {
            Err(DeviceError::new(DeviceErrorCategory::CommitUnconfirmed, "设备提交或审计结果未知；停止准入，不自动重放；重启不会清除耐久未知预留，须离线核验"))
        } else {
            Ok(())
        }
    }

    pub fn config(&self) -> crate::config::DeviceConnectivityConfig {
        self.config.read().clone()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn publication_version(&self, session: &str) -> (u64, u64) {
        (
            self.generation(),
            self.session_generations
                .lock()
                .get(session)
                .copied()
                .unwrap_or(0),
        )
    }

    pub(crate) fn guard_request(&self, request: &str) -> DeviceRequestGuard<'_> {
        DeviceRequestGuard {
            service: self,
            request: request.to_owned(),
        }
    }

    pub(crate) fn begin_config_commit(
        &self,
        ctx: &DeviceRequestContext,
    ) -> Result<(), DeviceError> {
        self.confirmed_commit()?;
        self.journal(&ctx.request_id, true)
    }

    pub(crate) fn complete_config_commit(
        &self,
        ctx: &DeviceRequestContext,
    ) -> Result<(), DeviceError> {
        self.confirmed_commit()?;
        if self.has_pending_connection_reclaims() {
            return Err(DeviceError::new(
                DeviceErrorCategory::CommitUnconfirmed,
                "设备配置已退休，但生命周期 owner 尚未确认旧连接回收；不清除耐久预留",
            ));
        }
        self.journal(&ctx.request_id, false)
    }

    pub(crate) fn publish_authorized<T>(
        &self,
        ctx: &DeviceRequestContext,
        expected: &DeviceRecord,
        generation: (u64, u64),
        capability: DeviceCapability,
        publish: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _transition = self.transition.lock();
        self.confirmed_commit()?;
        anyhow::ensure!(
            self.enabled()
                && self.publication_version(ctx.session_id.as_deref().unwrap_or_default())
                    == generation
                && self.record(&expected.id).as_ref() == Some(expected)
                && expected.enabled
                && expected.grants.iter().any(|grant| grant.allows_for(
                    &ctx.actor,
                    ctx.session_id.as_deref().unwrap_or_default(),
                    capability
                )),
            "cancelled: 设备/授权已变化，结果未交付"
        );
        publish()
    }

    pub fn register_adapter(&self, adapter: Arc<dyn DeviceAdapter>) -> Result<(), DeviceError> {
        if adapter.api_version() != DEVICE_ADAPTER_API_VERSION {
            return Err(DeviceError::new(
                DeviceErrorCategory::Unsupported,
                "设备适配器契约版本不兼容",
            ));
        }
        if adapter.id().trim().is_empty() || adapter.transports().is_empty() {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "设备适配器标识或传输声明无效",
            ));
        }
        let mut adapters = self.adapters.write();
        if adapters.iter().any(|item| item.id() == adapter.id()) {
            return Err(DeviceError::new(
                DeviceErrorCategory::Conflict,
                "设备适配器已注册",
            ));
        }
        adapters.push(adapter);
        Ok(())
    }

    pub fn adapters(&self) -> Vec<String> {
        self.adapters
            .read()
            .iter()
            .map(|adapter| adapter.id().to_string())
            .collect()
    }

    pub fn adapter_probes(&self) -> Vec<DeviceAdapterProbe> {
        self.adapters
            .read()
            .iter()
            .map(|adapter| adapter.probe())
            .collect()
    }

    pub fn candidates(&self) -> Vec<DeviceCandidate> {
        self.candidates.read().values().cloned().collect()
    }

    pub fn records(&self) -> Vec<DeviceRecord> {
        self.records.read().values().cloned().collect()
    }

    pub fn audits(&self) -> Vec<DeviceAuditEvent> {
        self.audits.lock().clone()
    }

    pub(crate) fn record_visual_ready(
        &self,
        ctx: &DeviceRequestContext,
        device: &str,
    ) -> Result<(), DeviceError> {
        self.audit_success(
            ctx,
            "camera.visual_ready",
            Some(device),
            "单帧已通过原会话视觉读取验证；不表示模型已经观察画面",
        );
        self.confirmed_commit()
    }

    pub fn active_requests(&self) -> Vec<serde_json::Value> {
        self.active
            .lock()
            .iter()
            .map(|(id, entry)| {
                serde_json::json!({
                    "requestId":id,"deviceId":entry.device_id,"agentId":entry.agent_id,
                    "sessionId":entry.session_id,"capability":entry.capability,
                    "cancellationRequested":*entry.cancellation.borrow()
                })
            })
            .collect()
    }

    pub fn snapshots(&self) -> Vec<DeviceSnapshot> {
        self.records
            .read()
            .values()
            .map(|record| self.snapshot_for(record))
            .collect()
    }

    /// 同一判定供工具 schema 和执行入口使用，目录存在不等于该主体可执行。
    pub fn authorized_devices(
        &self,
        agent_id: &str,
        session_id: &str,
        capability: DeviceCapability,
    ) -> Vec<String> {
        if !self.enabled() {
            return Vec::new();
        }
        self.records
            .read()
            .values()
            .filter(|record| {
                record.enabled
                    && record.capabilities.contains(&capability)
                    && record
                        .grants
                        .iter()
                        .any(|grant| grant.allows_for(agent_id, session_id, capability))
                    && self.adapter_for(record).is_some_and(|adapter| {
                        let probe = adapter.probe();
                        probe.available
                            && probe.capabilities.contains(&capability)
                            && adapter.approves_record(record)
                    })
            })
            .map(|record| record.id.clone())
            .collect()
    }

    /// 只能由已认证管理入口在取得用户确认后调用；模型工具不暴露此方法。
    pub fn confirm_camera_capture(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
        agent_id: &str,
        session_id: &str,
    ) -> Result<String, DeviceError> {
        let _transition = self.transition.lock();
        self.ensure_enabled(ctx, "camera.confirm", Some(device_id))?;
        if !self
            .authorized_devices(agent_id, session_id, DeviceCapability::ImageCapture)
            .iter()
            .any(|id| id == device_id)
        {
            let error = DeviceError::new(
                DeviceErrorCategory::Forbidden,
                "该 Agent/会话未获摄像头采集授权",
            );
            self.audit_error(ctx, "camera.confirm", Some(device_id), &error);
            return Err(error);
        }
        let now = Instant::now();
        let mut confirmations = self.capture_confirmations.lock();
        confirmations.retain(|_, item| item.expires_at > now);
        if confirmations.values().any(|item| {
            item.agent_id == agent_id
                && item.session_id == session_id
                && item.device_id == device_id
        }) {
            return Err(DeviceError::new(
                DeviceErrorCategory::Conflict,
                "该设备/会话/Agent 已有待消费的一次性确认",
            ));
        }
        if confirmations.len() >= 256 {
            return Err(DeviceError::new(
                DeviceErrorCategory::LimitExceeded,
                "待消费的摄像头确认已达上限",
            ));
        }
        let id = crate::types::new_id();
        confirmations.insert(
            id.clone(),
            CaptureConfirmation {
                agent_id: agent_id.to_string(),
                session_id: session_id.to_string(),
                device_id: device_id.to_string(),
                expires_at: now + Duration::from_secs(60),
            },
        );
        drop(confirmations);
        self.audit_success(
            ctx,
            "camera.confirm",
            Some(device_id),
            "用户已确认一次摄像头采集",
        );
        self.confirmed_commit()?;
        Ok(id)
    }

    fn consume_camera_confirmation(&self, ctx: &DeviceRequestContext, device_id: &str) -> bool {
        let now = Instant::now();
        let mut confirmations = self.capture_confirmations.lock();
        confirmations.retain(|_, item| item.expires_at > now);
        let id = confirmations
            .iter()
            .find(|(_, item)| {
                item.agent_id == ctx.actor
                    && Some(item.session_id.as_str()) == ctx.session_id.as_deref()
                    && item.device_id == device_id
            })
            .map(|(id, _)| id.clone());
        id.is_some_and(|id| confirmations.remove(&id).is_some())
    }

    pub fn end_session(&self, session_id: &str) {
        let _transition = self.transition.lock();
        self.runtime_touched
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut versions = self.session_generations.lock();
        if versions.len() >= 4096 && !versions.contains_key(session_id) {
            self.generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            versions.clear();
        }
        let version = versions.entry(session_id.to_owned()).or_default();
        *version = version.wrapping_add(1);
        drop(versions);
        let _ = crate::image_stash::take(session_id);
        self.capture_confirmations
            .lock()
            .retain(|_, item| item.session_id != session_id);
        for action in self.active.lock().values() {
            if action.session_id.as_deref() == Some(session_id) {
                action.cancellation.send_replace(true);
            }
        }
    }

    pub async fn camera_capture(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
    ) -> Result<DeviceCapture, DeviceError> {
        if ctx.session_id.is_none() {
            return Err(DeviceError::new(
                DeviceErrorCategory::Forbidden,
                "摄像头采集必须绑定会话",
            ));
        }
        let mut lease = self.begin_action(ctx, device_id, DeviceCapability::ImageCapture)?;
        let record = lease.record.clone();
        let adapter = lease.adapter.clone();
        let result = tokio::select! {
            biased;
            _ = lease.cancelled() => Err(DeviceError::new(DeviceErrorCategory::Cancelled, "摄像头采集已取消")),
            _ = tokio::time::sleep(Duration::from_secs(15)) => Err(DeviceError::new(DeviceErrorCategory::Unavailable, "摄像头采集超时，未交付图像")),
            result = adapter.camera_capture(ctx, &record) => result,
        };
        match result {
            Ok(capture) if !lease.is_cancelled() => {
                if !adapter.synchronous_actions()
                    || !capture.receipt.activity_complete
                    || capture.receipt.request_id != ctx.request_id
                    || capture.receipt.device_id != device_id
                    || capture.receipt.status != DeviceStatus::Connected
                    || capture.receipt.bytes != Some(capture.bytes.len())
                {
                    self.confirm_adapter_stopped(adapter.as_ref(), ctx, device_id)
                        .await?;
                    let error =
                        DeviceError::new(DeviceErrorCategory::InvalidMedia, "缺少完整采集结束证据");
                    self.finish_action(ctx, &lease, Err(error.clone()))?;
                    return Err(error);
                }
                if let Err(error) = validate_capture(&capture, &self.config(), ctx, device_id) {
                    // 完整匹配的同步采集已物理结束；视觉拒收不是仍在采集，更不能报告交付成功。
                    self.finish_action(ctx, &lease, Err(error.clone()))?;
                    return Err(error);
                }
                self.finish_action(ctx, &lease, Ok(()))?;
                Ok(capture)
            }
            Ok(_) => {
                self.confirm_adapter_stopped(adapter.as_ref(), ctx, device_id)
                    .await?;
                let error = DeviceError::new(DeviceErrorCategory::Cancelled, "摄像头采集已取消");
                self.finish_action(ctx, &lease, Err(error.clone()))?;
                Err(error)
            }
            Err(error) => {
                let error = safe_error(error);
                self.confirm_adapter_stopped(adapter.as_ref(), ctx, device_id)
                    .await?;
                self.finish_action(ctx, &lease, Err(error.clone()))?;
                Err(error)
            }
        }
    }

    pub async fn audio_play(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
        audio: &[u8],
    ) -> Result<DeviceActionReceipt, DeviceError> {
        let config = self.config();
        if audio.len() as u64 > config.max_audio_bytes {
            return Err(DeviceError::new(
                DeviceErrorCategory::LimitExceeded,
                "音频大小超过设备上限",
            ));
        }
        let duration_ms = audio_duration_ms(audio)?;
        if duration_ms > config.max_audio_duration_secs.saturating_mul(1000) {
            return Err(DeviceError::new(
                DeviceErrorCategory::LimitExceeded,
                "音频时长超过设备上限",
            ));
        }
        let mut lease = self.begin_action(ctx, device_id, DeviceCapability::AudioOutput)?;
        let record = lease.record.clone();
        let adapter = lease.adapter.clone();
        let result = tokio::select! {
            biased;
            _ = lease.cancelled() => Err(DeviceError::new(DeviceErrorCategory::Cancelled, "音频播放已取消")),
            _ = tokio::time::sleep(Duration::from_millis(duration_ms.saturating_add(15_000))) => Err(DeviceError::new(DeviceErrorCategory::Unavailable, "播放未在时限内确认完成")),
            result = adapter.audio_play(ctx, &record, audio) => result,
        };
        match result {
            Ok(mut receipt) if !lease.is_cancelled() => {
                if receipt.request_id != ctx.request_id
                    || receipt.device_id != device_id
                    || receipt.status != DeviceStatus::Connected
                    || receipt.bytes != Some(audio.len())
                    || !receipt.activity_complete
                    || !adapter.synchronous_actions()
                {
                    self.confirm_adapter_stopped(adapter.as_ref(), ctx, device_id)
                        .await?;
                    let error = DeviceError::new(
                        DeviceErrorCategory::InvalidMedia,
                        "适配器未返回匹配的完整播放回执",
                    );
                    self.finish_action(ctx, &lease, Err(error.clone()))?;
                    return Err(error);
                }
                self.finish_action(ctx, &lease, Ok(()))?;
                receipt.summary = "设备已确认完整音频播放完成".into();
                Ok(receipt)
            }
            Ok(_) => {
                self.confirm_adapter_stopped(adapter.as_ref(), ctx, device_id)
                    .await?;
                let error = DeviceError::new(DeviceErrorCategory::Cancelled, "音频播放已取消");
                self.finish_action(ctx, &lease, Err(error.clone()))?;
                Err(error)
            }
            Err(error) => {
                let error = safe_error(error);
                self.confirm_adapter_stopped(adapter.as_ref(), ctx, device_id)
                    .await?;
                self.finish_action(ctx, &lease, Err(error.clone()))?;
                Err(error)
            }
        }
    }

    pub fn apply_config(
        &self,
        ctx: &DeviceRequestContext,
        config: crate::config::DeviceConnectivityConfig,
        records: Vec<DeviceRecord>,
    ) -> Result<(), DeviceError> {
        let _transition = self.transition.lock();
        self.validate_context(ctx)?;
        Self::validate_records(&records)?;
        if self.has_pending_connection_reclaims() {
            return Err(DeviceError::new(
                DeviceErrorCategory::Conflict,
                "旧设备连接尚待显式回收；不能覆盖原适配器或重复配置",
            ));
        }
        let config = media::bounded_config(config);
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let was_enabled = self.config.read().enabled;
        let enabled = config.enabled;
        let next_records: BTreeMap<String, DeviceRecord> = records
            .into_iter()
            .map(|record| (record.id.clone(), record))
            .collect();
        self.retire_config_connections(ctx, was_enabled, enabled, &next_records)?;
        // 配置代际改变已使所有旧结果失效，也及时让原动作 owner 确认停止。
        self.cancel_all_active();
        let mut runtimes = self.runtimes.write();
        let pending = self.pending_disconnects.lock();
        runtimes.retain(|device_id, _| {
            next_records.contains_key(device_id) || pending.contains_key(device_id)
        });
        for (device_id, record) in &next_records {
            if !pending.contains_key(device_id)
                && (self.record(device_id).as_ref() != Some(record)
                    || !runtimes.contains_key(device_id))
            {
                runtimes.insert(device_id.clone(), DeviceRuntimeState::default());
            }
        }
        drop(pending);
        drop(runtimes);
        // Revocation/config changes invalidate all pending confirmations, including re-grants.
        self.capture_confirmations.lock().clear();
        *self.config.write() = config;
        *self.records.write() = next_records;
        if was_enabled && !enabled {
            self.cancel_all_active();
            self.capture_confirmations.lock().clear();
            self.candidates.write().clear();
            self.candidate_adapters.write().clear();
            for runtime in self.runtimes.write().values_mut() {
                runtime.status = DeviceStatus::Unknown;
                runtime.updated_at = crate::types::now_iso();
            }
            self.audit_success(
                ctx,
                "disable",
                None,
                "设备实验已关闭，已请求取消活动；外部停止状态待确认",
            );
        } else {
            self.audit_success(ctx, "configure", None, "设备配置已更新");
        }
        self.confirmed_commit()
    }

    async fn confirm_adapter_stopped(
        &self,
        adapter: &dyn DeviceAdapter,
        ctx: &DeviceRequestContext,
        device: &str,
    ) -> Result<(), DeviceError> {
        if !matches!(
            tokio::time::timeout(Duration::from_secs(2), adapter.cancel(&ctx.request_id)).await,
            Ok(Ok(()))
        ) {
            let error = DeviceError::new(
                DeviceErrorCategory::CommitUnconfirmed,
                "取消/超时后设备活动未知；保留设备槽，不自动重放",
            );
            self.audit_error(ctx, "action_unconfirmed", Some(device), &error);
            self.close_admission();
            return Err(error);
        }
        Ok(())
    }

    pub async fn discover(
        &self,
        ctx: &DeviceRequestContext,
        request: DiscoveryRequest,
    ) -> Result<Vec<DeviceCandidate>, DeviceError> {
        let generation = self.generation();
        self.ensure_enabled(ctx, "discover", None)?;
        if request.duration_secs == 0 || request.scope.len() > 256 {
            let error = DeviceError::new(DeviceErrorCategory::InvalidRequest, "发现范围或时长无效");
            self.audit_error(ctx, "discover", None, &error);
            return Err(error);
        }
        let _discovery = self.discovery_gate.lock().await;
        self.ensure_enabled(ctx, "discover", None)?;
        self.candidates.write().clear();
        self.candidate_adapters.write().clear();
        let config = self.config();
        let bounded = DiscoveryRequest {
            duration_secs: request.duration_secs.min(config.max_discovery_secs),
            max_results: if request.max_results == 0 {
                config.max_discovery_results
            } else {
                request.max_results.min(config.max_discovery_results)
            },
            ..request
        };
        let adapters = self
            .adapters
            .read()
            .iter()
            .filter(|adapter| adapter.transports().contains(&bounded.transport))
            .cloned()
            .collect::<Vec<_>>();
        if adapters.is_empty() {
            let error = DeviceError::new(
                DeviceErrorCategory::Unsupported,
                "当前宿主没有可用的设备发现后端",
            );
            self.audit_error(ctx, "discover", None, &error);
            return Err(error);
        }
        let mut found: BTreeMap<String, (DeviceCandidate, String)> = BTreeMap::new();
        let deadline = Instant::now() + Duration::from_secs(bounded.duration_secs);
        let mut last_backend_error = None;
        for adapter in adapters {
            if !adapter.probe().available {
                last_backend_error = Some(DeviceError::new(
                    DeviceErrorCategory::Unsupported,
                    "设备发现后端未就绪",
                ));
                continue;
            }
            self.journal(&ctx.request_id, true)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            let discovered = if remaining.is_zero() {
                Err(DeviceError::new(
                    DeviceErrorCategory::Unavailable,
                    "设备发现超过时限",
                ))
            } else {
                match tokio::time::timeout(remaining, adapter.discover(&bounded)).await {
                    Ok(result) => result,
                    Err(_) => Err(DeviceError::new(
                        DeviceErrorCategory::Unavailable,
                        "设备发现超过时限",
                    )),
                }
            };
            match discovered {
                Ok(candidates) => {
                    for candidate in candidates {
                        if candidate.transport != bounded.transport
                            || self.records.read().contains_key(&candidate.id)
                        {
                            continue;
                        }
                        if let Err(error) = validate_candidate(&candidate) {
                            self.audit_error(ctx, "discover", None, &error);
                            return Err(error);
                        }
                        if !candidate.capabilities.is_subset(&adapter.capabilities()) {
                            let error = DeviceError::new(
                                DeviceErrorCategory::Unsupported,
                                "设备候选声明了适配器未支持的能力",
                            );
                            self.audit_error(ctx, "discover", None, &error);
                            return Err(error);
                        }
                        found
                            .entry(candidate.id.clone())
                            .or_insert_with(|| (candidate, adapter.id().to_string()));
                        if found.len() >= bounded.max_results {
                            break;
                        }
                    }
                }
                Err(error) => {
                    let error = safe_error(error);
                    if matches!(
                        error.category,
                        DeviceErrorCategory::Unsupported | DeviceErrorCategory::Unavailable
                    ) {
                        last_backend_error = Some(error);
                        continue;
                    }
                    self.audit_error(ctx, "discover", None, &error);
                    return Err(error);
                }
            }
            if found.len() >= bounded.max_results {
                break;
            }
        }
        if found.is_empty() {
            if let Some(error) = last_backend_error {
                self.audit_error(ctx, "discover", None, &error);
                return Err(error);
            }
        }
        let found: Vec<_> = found.into_values().take(bounded.max_results).collect();
        let result: Vec<_> = found
            .iter()
            .map(|(candidate, _)| candidate.clone())
            .collect();
        let _transition = self.transition.lock();
        if self.generation() != generation {
            return Err(DeviceError::new(
                DeviceErrorCategory::Cancelled,
                "设备配置在发现期间变化，未发布候选",
            ));
        }
        self.ensure_enabled(ctx, "discover_publish", None)?;
        *self.candidates.write() = result
            .iter()
            .cloned()
            .map(|candidate| (candidate.id.clone(), candidate))
            .collect();
        *self.candidate_adapters.write() = found
            .into_iter()
            .map(|(candidate, adapter_id)| (candidate.id, adapter_id))
            .collect();
        self.audit_success(ctx, "discover", None, "已完成一次有界设备发现");
        self.confirmed_commit()?;
        Ok(result)
    }

    pub async fn pair(
        &self,
        ctx: &DeviceRequestContext,
        candidate_id: &str,
        agent_id: &str,
        session_id: Option<&str>,
        capabilities: BTreeSet<DeviceCapability>,
        confirmed: bool,
    ) -> Result<DeviceSnapshot, DeviceError> {
        let generation = self.generation();
        self.ensure_enabled(ctx, "pair", Some(candidate_id))?;
        if (!capabilities.is_empty() && agent_id.trim().is_empty())
            || agent_id.len() > 128
            || session_id.is_some_and(|id| id.trim().is_empty() || id.len() > 256)
        {
            let error = DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "设备能力授权必须指定有效 Agent 主体和会话范围",
            );
            self.audit_error(ctx, "pair", Some(candidate_id), &error);
            return Err(error);
        }
        if !confirmed {
            let error = DeviceError::new(DeviceErrorCategory::Forbidden, "配对必须经过用户确认");
            self.audit_error(ctx, "pair", Some(candidate_id), &error);
            return Err(error);
        }
        let candidate = self
            .candidates
            .read()
            .get(candidate_id)
            .cloned()
            .ok_or_else(|| {
                let error = DeviceError::new(DeviceErrorCategory::NotFound, "设备候选不存在");
                self.audit_error(ctx, "pair", Some(candidate_id), &error);
                error
            })?;
        if self.records.read().contains_key(candidate_id) {
            let error = DeviceError::new(DeviceErrorCategory::Conflict, "设备已经配对");
            self.audit_error(ctx, "pair", Some(candidate_id), &error);
            return Err(error);
        }
        if self.records.read().len() >= 256 {
            return Err(DeviceError::new(
                DeviceErrorCategory::LimitExceeded,
                "登记设备已达上限，未调用配对后端",
            ));
        }
        let adapter_id = match self.candidate_adapters.read().get(candidate_id).cloned() {
            Some(adapter_id) => adapter_id,
            None => {
                let error =
                    DeviceError::new(DeviceErrorCategory::Unavailable, "发现适配器已不可用");
                self.audit_error(ctx, "pair", Some(candidate_id), &error);
                return Err(error);
            }
        };
        let adapter = match self.adapter_by_id(&adapter_id) {
            Some(adapter) => adapter,
            None => {
                let error =
                    DeviceError::new(DeviceErrorCategory::Unsupported, "设备适配器已不可用");
                self.audit_error(ctx, "pair", Some(candidate_id), &error);
                return Err(error);
            }
        };
        if !capabilities.is_subset(&candidate.capabilities)
            || !capabilities.is_subset(&adapter.capabilities())
        {
            let error = DeviceError::new(
                DeviceErrorCategory::Forbidden,
                "请求的设备能力未由适配器声明",
            );
            self.audit_error(ctx, "pair", Some(candidate_id), &error);
            return Err(error);
        }
        self.journal(&ctx.request_id, true)?;
        let mut record = match adapter.pair(&candidate).await {
            Ok(record) => record,
            Err(error) => {
                let error = safe_error(error);
                self.audit_error(ctx, "pair", Some(candidate_id), &error);
                return Err(error);
            }
        };
        let _transition = self.transition.lock();
        // 不用一次迟到配对覆盖撤销，也不向不匹配的适配器记录自动发解绑补偿。
        if !self.enabled()
            || self.generation() != generation
            || self.candidates.read().get(candidate_id) != Some(&candidate)
            || record.id != candidate.id
            || self.records.read().contains_key(candidate_id)
        {
            self.close_admission();
            return Err(DeviceError::new(
                DeviceErrorCategory::CommitUnconfirmed,
                "配对返回后配置/候选变化或标识不匹配；关闭准入，核验外部设备，不自动补偿/重放",
            ));
        }
        record.id = candidate.id.clone();
        record.name = candidate.name.clone();
        record.transport = candidate.transport;
        record.kind = candidate.kind;
        record.endpoint = candidate.endpoint.clone();
        record.adapter_id = Some(adapter_id);
        record.capabilities = candidate.capabilities.clone();
        record.grants = if capabilities.is_empty() || agent_id.trim().is_empty() {
            Vec::new()
        } else {
            vec![DeviceGrant {
                id: crate::types::new_id(),
                device_id: record.id.clone(),
                capabilities,
                agent_id: Some(agent_id.trim().to_string()),
                session_id: session_id.map(str::to_string),
                granted_at: crate::types::now_iso(),
                revoked_at: None,
            }]
        };
        record.enabled = true;
        Self::validate_records(&[record.clone()])?;
        self.records
            .write()
            .insert(record.id.clone(), record.clone());
        self.runtimes.write().insert(
            record.id.clone(),
            DeviceRuntimeState {
                status: DeviceStatus::Disconnected,
                updated_at: crate::types::now_iso(),
                last_error: None,
                request_id: Some(ctx.request_id.clone()),
            },
        );
        self.candidates.write().remove(candidate_id);
        self.candidate_adapters.write().remove(candidate_id);
        self.audit_success(
            ctx,
            "pair",
            Some(&record.id),
            "设备已配对，能力按用户选择授权",
        );
        Ok(self.snapshot_for(&record))
    }

    pub async fn unpair(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
    ) -> Result<(), DeviceError> {
        self.validate_context(ctx)?;
        let record = match self.record(device_id) {
            Some(record) => record,
            None => {
                let error = DeviceError::new(DeviceErrorCategory::NotFound, "设备不存在");
                self.audit_error(ctx, "unpair", Some(device_id), &error);
                return Err(error);
            }
        };
        {
            let _transition = self.transition.lock();
            self.journal(&ctx.request_id, true)?;
            if let Some(current) = self.records.write().get_mut(device_id) {
                current.enabled = false;
            }
            self.cancel_device_actions(device_id);
            self.capture_confirmations
                .lock()
                .retain(|_, item| item.device_id != device_id);
        }
        if let Some(adapter) = self.adapter_for(&record) {
            if let Err(error) = adapter.unpair(&record).await {
                let error = safe_error(error);
                self.audit_error(ctx, "unpair", Some(device_id), &error);
                return Err(error);
            }
        }
        self.records.write().remove(device_id);
        self.runtimes.write().remove(device_id);
        self.audit_success(
            ctx,
            "unpair",
            Some(device_id),
            "设备已解绑，已请求取消活动；停止状态由动作宿主确认",
        );
        Ok(())
    }

    pub async fn connect(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
    ) -> Result<DeviceSnapshot, DeviceError> {
        let generation = self.generation();
        self.ensure_enabled(ctx, "connect", Some(device_id))?;
        let record = match self.record(device_id) {
            Some(record) => record,
            None => {
                let error = DeviceError::new(DeviceErrorCategory::NotFound, "设备不存在");
                self.audit_error(ctx, "connect", Some(device_id), &error);
                return Err(error);
            }
        };
        if !record.enabled {
            let error = DeviceError::new(DeviceErrorCategory::Forbidden, "设备已被禁用");
            self.audit_error(ctx, "connect", Some(device_id), &error);
            return Err(error);
        }
        let adapter = match self.adapter_for(&record) {
            Some(adapter) => adapter,
            None => {
                let error =
                    DeviceError::new(DeviceErrorCategory::Unsupported, "设备适配器已不可用");
                self.audit_error(ctx, "connect", Some(device_id), &error);
                return Err(error);
            }
        };
        if !adapter.probe().available {
            return Err(DeviceError::new(
                DeviceErrorCategory::Unsupported,
                "设备连接后端未就绪",
            ));
        }
        if !adapter.approves_record(&record) {
            let error = DeviceError::new(
                DeviceErrorCategory::Forbidden,
                "旧网络登记缺少原批准地址绑定；须解绑后重新确认发现/配对",
            );
            self.audit_error(ctx, "connect", Some(device_id), &error);
            return Err(error);
        }
        self.journal(&ctx.request_id, true)?;
        self.set_runtime(device_id, DeviceStatus::Connecting, None, Some(ctx));
        let result = adapter.connect(&record).await;
        let _transition = self.transition.lock();
        if !self.enabled()
            || self.generation() != generation
            || self.record(device_id).as_ref() != Some(&record)
        {
            self.close_admission();
            return Err(DeviceError::new(
                DeviceErrorCategory::CommitUnconfirmed,
                "连接返回后授权/配置已变化；核验外部连接，未发布成功",
            ));
        }
        match result {
            Ok(DeviceStatus::Connected) => {
                let status = DeviceStatus::Connected;
                self.set_runtime(device_id, status, None, Some(ctx));
                self.audit_success(
                    ctx,
                    "connect",
                    Some(device_id),
                    "设备连接状态已由适配器确认",
                );
                Ok(self.snapshot_for(&record))
            }
            Ok(status) => {
                self.set_runtime(device_id, status, None, Some(ctx));
                let category = match status {
                    DeviceStatus::Unsupported => DeviceErrorCategory::Unsupported,
                    DeviceStatus::Error => DeviceErrorCategory::Internal,
                    _ => DeviceErrorCategory::Unavailable,
                };
                let error = DeviceError::new(category, "适配器未确认设备已连接");
                self.audit_error(ctx, "connect", Some(device_id), &error);
                Err(error)
            }
            Err(error) => {
                let error = safe_error(error);
                let status = match error.category {
                    DeviceErrorCategory::Unsupported => DeviceStatus::Unsupported,
                    DeviceErrorCategory::Unavailable => DeviceStatus::Unavailable,
                    _ => DeviceStatus::Error,
                };
                self.set_runtime(device_id, status, Some(error.clone()), Some(ctx));
                self.audit_error(ctx, "connect", Some(device_id), &error);
                Err(error)
            }
        }
    }

    pub async fn disconnect(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
    ) -> Result<DeviceSnapshot, DeviceError> {
        self.validate_context(ctx)?;
        let record = match self.record(device_id) {
            Some(record) => record,
            None => {
                let error = DeviceError::new(DeviceErrorCategory::NotFound, "设备不存在");
                self.audit_error(ctx, "disconnect", Some(device_id), &error);
                return Err(error);
            }
        };
        self.journal(&ctx.request_id, true)?;
        self.cancel_device_actions(device_id);
        self.set_runtime(device_id, DeviceStatus::Disconnecting, None, Some(ctx));
        let status = if let Some(adapter) = self.adapter_for(&record) {
            match adapter.disconnect(&record).await {
                Ok(status) => status,
                Err(error) => {
                    let error = safe_error(error);
                    self.set_runtime(
                        device_id,
                        DeviceStatus::Error,
                        Some(error.clone()),
                        Some(ctx),
                    );
                    self.audit_error(ctx, "disconnect", Some(device_id), &error);
                    return Err(error);
                }
            }
        } else {
            return Err(DeviceError::new(
                DeviceErrorCategory::Unsupported,
                "无适配器，不能确认物理断开",
            ));
        };
        match status {
            DeviceStatus::Disconnected => {
                let status = DeviceStatus::Disconnected;
                self.set_runtime(device_id, status, None, Some(ctx));
                self.audit_success(ctx, "disconnect", Some(device_id), "设备已断开");
                Ok(self.snapshot_for(&record))
            }
            not_disconnected => {
                self.set_runtime(device_id, not_disconnected, None, Some(ctx));
                let error =
                    DeviceError::new(DeviceErrorCategory::Unavailable, "适配器尚未确认设备已断开");
                self.audit_error(ctx, "disconnect", Some(device_id), &error);
                Err(error)
            }
        }
    }

    pub async fn status(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
    ) -> Result<DeviceSnapshot, DeviceError> {
        self.validate_context(ctx)?;
        let record = match self.record(device_id) {
            Some(record) => record,
            None => {
                let error = DeviceError::new(DeviceErrorCategory::NotFound, "设备不存在");
                self.audit_error(ctx, "status", Some(device_id), &error);
                return Err(error);
            }
        };
        if self.enabled() {
            match self.adapter_for(&record) {
                Some(adapter) => {
                    let generation = self.generation();
                    let result = adapter.status(&record).await;
                    let _transition = self.transition.lock();
                    if !self.enabled()
                        || self.generation() != generation
                        || self.record(device_id).as_ref() != Some(&record)
                    {
                        return Err(DeviceError::new(
                            DeviceErrorCategory::Cancelled,
                            "状态读取期间设备或配置变化，未发布旧状态",
                        ));
                    }
                    match result {
                        Ok(status) => self.set_runtime(device_id, status, None, Some(ctx)),
                        Err(error) => {
                            let error = safe_error(error);
                            self.set_runtime(
                                device_id,
                                DeviceStatus::Unavailable,
                                Some(error.clone()),
                                Some(ctx),
                            );
                            self.audit_error(ctx, "status", Some(device_id), &error);
                            return Err(error);
                        }
                    }
                }
                None => {
                    let error =
                        DeviceError::new(DeviceErrorCategory::Unsupported, "设备适配器已不可用");
                    self.set_runtime(
                        device_id,
                        DeviceStatus::Unsupported,
                        Some(error.clone()),
                        Some(ctx),
                    );
                    self.audit_error(ctx, "status", Some(device_id), &error);
                    return Err(error);
                }
            }
        }
        if !self.enabled() {
            self.audit_success(
                ctx,
                "status",
                Some(device_id),
                "设备实验已关闭，返回最后运行状态",
            );
        }
        Ok(self.snapshot_for(&record))
    }

    pub fn grant_capabilities(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
        agent_id: &str,
        session_id: Option<&str>,
        capabilities: BTreeSet<DeviceCapability>,
    ) -> Result<DeviceSnapshot, DeviceError> {
        let _transition = self.transition.lock();
        self.ensure_enabled(ctx, "grant", Some(device_id))?;
        let mut records = self.records.write();
        let record = match records.get_mut(device_id) {
            Some(record) => record,
            None => {
                let error = DeviceError::new(DeviceErrorCategory::NotFound, "设备不存在");
                drop(records);
                self.audit_error(ctx, "grant", Some(device_id), &error);
                return Err(error);
            }
        };
        if capabilities.is_empty()
            || agent_id.trim().is_empty()
            || agent_id.len() > 128
            || session_id.is_some_and(|id| id.trim().is_empty() || id.len() > 256)
            || !capabilities.is_subset(&record.capabilities)
        {
            let error = DeviceError::new(DeviceErrorCategory::Forbidden, "设备未声明请求的能力");
            drop(records);
            self.audit_error(ctx, "grant", Some(device_id), &error);
            return Err(error);
        }
        if record.grants.len() >= 256 {
            return Err(DeviceError::new(
                DeviceErrorCategory::LimitExceeded,
                "设备授权历史已达上限",
            ));
        }
        self.journal(&ctx.request_id, true)?;
        record.grants.push(DeviceGrant {
            id: crate::types::new_id(),
            device_id: device_id.to_string(),
            capabilities,
            agent_id: Some(agent_id.trim().to_string()),
            session_id: session_id.map(str::to_string),
            granted_at: crate::types::now_iso(),
            revoked_at: None,
        });
        let snapshot = self.snapshot_for(record);
        drop(records);
        self.audit_success(ctx, "grant", Some(device_id), "设备能力授权已更新");
        Ok(snapshot)
    }

    pub fn revoke_authorization(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
        capabilities: Option<&BTreeSet<DeviceCapability>>,
    ) -> Result<DeviceSnapshot, DeviceError> {
        let _transition = self.transition.lock();
        self.validate_context(ctx)?;
        let mut records = self.records.write();
        let record = match records.get_mut(device_id) {
            Some(record) => record,
            None => {
                let error = DeviceError::new(DeviceErrorCategory::NotFound, "设备不存在");
                drop(records);
                self.audit_error(ctx, "revoke", Some(device_id), &error);
                return Err(error);
            }
        };
        let now = crate::types::now_iso();
        let matches = record.grants.iter().any(|grant| {
            grant.is_active()
                && capabilities.is_none_or(|wanted| !grant.capabilities.is_disjoint(wanted))
        });
        if !matches {
            return Err(DeviceError::new(
                DeviceErrorCategory::Conflict,
                "设备没有匹配的活动授权",
            ));
        }
        self.journal(&ctx.request_id, true)?;
        let mut revoked = false;
        let mut revoked_capabilities = BTreeSet::new();
        for grant in &mut record.grants {
            if !grant.is_active() {
                continue;
            }
            if let Some(wanted) = capabilities {
                let removed = grant.capabilities.iter().any(|cap| wanted.contains(cap));
                if removed {
                    grant.capabilities.retain(|cap| !wanted.contains(cap));
                    revoked_capabilities.extend(wanted.iter().copied());
                    revoked = true;
                    if grant.capabilities.is_empty() {
                        grant.revoked_at = Some(now.clone());
                    }
                }
            } else {
                grant.revoked_at = Some(now.clone());
                revoked_capabilities.extend(grant.capabilities.iter().copied());
                revoked = true;
            }
        }
        if !revoked {
            let error = DeviceError::new(DeviceErrorCategory::Conflict, "设备没有匹配的活动授权");
            drop(records);
            self.audit_error(ctx, "revoke", Some(device_id), &error);
            return Err(error);
        }
        let snapshot = self.snapshot_for(record);
        drop(records);
        self.cancel_device_actions_for(device_id, Some(&revoked_capabilities));
        self.capture_confirmations
            .lock()
            .retain(|_, item| item.device_id != device_id);
        self.audit_success(
            ctx,
            "revoke",
            Some(device_id),
            "设备能力授权已撤销，已请求取消活动",
        );
        Ok(snapshot)
    }

    pub async fn cancel(
        &self,
        ctx: &DeviceRequestContext,
        request_id: &str,
    ) -> Result<(), DeviceError> {
        self.validate_context(ctx)?;
        let device_id = {
            let active = self.active.lock();
            match active.get(request_id) {
                Some(entry)
                    if entry.agent_id == ctx.actor
                        && entry.session_id.as_deref() == ctx.session_id.as_deref() =>
                {
                    entry.cancellation.send_replace(true);
                    entry.device_id.clone()
                }
                Some(entry) => {
                    let device_id = entry.device_id.clone();
                    drop(active);
                    let error = DeviceError::new(
                        DeviceErrorCategory::Forbidden,
                        "设备动作不属于当前 Agent/会话",
                    );
                    self.audit_error(ctx, "cancel", Some(&device_id), &error);
                    return Err(error);
                }
                None => {
                    let error =
                        DeviceError::new(DeviceErrorCategory::NotFound, "活动设备请求不存在");
                    drop(active);
                    self.audit_error(ctx, "cancel", None, &error);
                    return Err(error);
                }
            }
        };
        // 原动作宿主消费信号并且只调用一次 adapter.cancel；此处不伪称物理停止。
        self.audit_success(ctx, "cancel", Some(&device_id), "设备动作已请求取消");
        Ok(())
    }

    pub fn is_cancelled(&self, request_id: &str) -> bool {
        self.active
            .lock()
            .get(request_id)
            .is_some_and(|entry| *entry.cancellation.borrow())
    }

    fn begin_action(
        &self,
        ctx: &DeviceRequestContext,
        device_id: &str,
        capability: DeviceCapability,
    ) -> Result<DeviceActionLease, DeviceError> {
        let _transition = self.transition.lock();
        self.ensure_enabled(ctx, "action", Some(device_id))?;
        if self.management.try_lock().is_err() {
            return Err(DeviceError::new(
                DeviceErrorCategory::Conflict,
                "设备管理/耐久发布进行中，动作尚未下发",
            ));
        }
        let record = match self.record(device_id) {
            Some(record) => record,
            None => {
                let error = DeviceError::new(DeviceErrorCategory::NotFound, "设备不存在");
                self.audit_error(ctx, "action", Some(device_id), &error);
                return Err(error);
            }
        };
        let state = self
            .runtimes
            .read()
            .get(device_id)
            .cloned()
            .unwrap_or_default();
        if !record.enabled
            || !record.capabilities.contains(&capability)
            || !record.grants.iter().any(|grant| {
                grant.allows_for(
                    &ctx.actor,
                    ctx.session_id.as_deref().unwrap_or_default(),
                    capability,
                )
            })
        {
            let error = DeviceError::new(DeviceErrorCategory::Forbidden, "设备动作未获用户授权");
            self.audit_error(ctx, "action", Some(device_id), &error);
            return Err(error);
        }
        if state.status != DeviceStatus::Connected && capability != DeviceCapability::ImageCapture {
            let error = DeviceError::new(DeviceErrorCategory::Unavailable, "设备当前未连接");
            self.audit_error(ctx, "action", Some(device_id), &error);
            return Err(error);
        }
        let adapter = match self.adapter_for(&record) {
            Some(adapter) => adapter,
            None => {
                let error =
                    DeviceError::new(DeviceErrorCategory::Unsupported, "设备适配器已不可用");
                self.audit_error(ctx, "action", Some(device_id), &error);
                return Err(error);
            }
        };
        let probe = adapter.probe();
        if !probe.available
            || !probe.capabilities.contains(&capability)
            || !adapter.capabilities().contains(&capability)
            || !adapter.approves_record(&record)
        {
            let error =
                DeviceError::new(DeviceErrorCategory::Unsupported, "适配器未声明该设备动作");
            self.audit_error(ctx, "action", Some(device_id), &error);
            return Err(error);
        }
        let (cancellation_sender, cancellation_receiver) = watch::channel(false);
        let mut active = self.active.lock();
        if active.len() >= 256 {
            return Err(DeviceError::new(
                DeviceErrorCategory::LimitExceeded,
                "活动设备动作已达上限",
            ));
        }
        if active.contains_key(&ctx.request_id)
            || active.values().any(|action| action.device_id == device_id)
        {
            let error = DeviceError::new(
                DeviceErrorCategory::Conflict,
                "request id 已用于活动设备动作",
            );
            drop(active);
            self.audit_error(ctx, "action", Some(device_id), &error);
            return Err(error);
        }
        if capability == DeviceCapability::ImageCapture {
            let now = Instant::now();
            if self.last_capture.lock().get(device_id).is_some_and(|last| {
                now.duration_since(*last) < Duration::from_secs(self.config().capture_interval_secs)
            }) {
                return Err(DeviceError::new(
                    DeviceErrorCategory::LimitExceeded,
                    "摄像头采集频率超过上限",
                ));
            }
            if !self.consume_camera_confirmation(ctx, device_id) {
                drop(active);
                let error = DeviceError::new(
                    DeviceErrorCategory::Forbidden,
                    "缺少当前设备/会话/Agent 的一次性用户确认",
                );
                self.audit_error(ctx, "action", Some(device_id), &error);
                return Err(error);
            }
            self.last_capture.lock().insert(device_id.to_owned(), now);
        }
        self.journal(&ctx.request_id, true)?;
        active.insert(
            ctx.request_id.clone(),
            ActiveDeviceRequest {
                device_id: device_id.to_string(),
                agent_id: ctx.actor.clone(),
                session_id: ctx.session_id.clone(),
                capability,
                cancellation: cancellation_sender,
            },
        );
        drop(active);
        self.audit_success(ctx, "action_started", Some(device_id), "设备动作已受理");
        self.confirmed_commit()?;
        Ok(DeviceActionLease {
            request_id: ctx.request_id.clone(),
            device_id: device_id.to_string(),
            capability,
            record,
            adapter,
            generation: self.publication_version(ctx.session_id.as_deref().unwrap_or_default()),
            cancellation: cancellation_receiver,
            closed: self.closed.clone(),
            audit_store: self.audit_store.read().clone(),
            _owner_lease: self.owner_lease.lock().clone(),
            settled: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn finish_action(
        &self,
        ctx: &DeviceRequestContext,
        lease: &DeviceActionLease,
        result: Result<(), DeviceError>,
    ) -> Result<(), DeviceError> {
        let _transition = self.transition.lock();
        if ctx.request_id != lease.request_id {
            let error = DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "动作 request id 不匹配",
            );
            self.audit_error(ctx, "action_finished", Some(&lease.device_id), &error);
            return Err(error);
        }
        self.confirmed_commit()?;
        let authorized = self.enabled()
            && self.publication_version(ctx.session_id.as_deref().unwrap_or_default())
                == lease.generation
            && self.record(&lease.device_id).is_some_and(|record| {
                record == lease.record
                    && record.enabled
                    && record.grants.iter().any(|grant| {
                        grant.allows_for(
                            &ctx.actor,
                            ctx.session_id.as_deref().unwrap_or_default(),
                            lease.capability,
                        )
                    })
            });
        let exact = self
            .active
            .lock()
            .get(&lease.request_id)
            .is_some_and(|entry| {
                entry.device_id == lease.device_id
                    && entry.agent_id == ctx.actor
                    && entry.session_id == ctx.session_id
                    && entry.capability == lease.capability
            });
        if !exact {
            return Err(DeviceError::new(
                DeviceErrorCategory::Conflict,
                "设备动作句柄已失效",
            ));
        }
        if lease.is_cancelled() || !authorized {
            let error = DeviceError::new(
                DeviceErrorCategory::Cancelled,
                "设备动作已取消或授权变化，结果不交付",
            );
            self.audit_error(ctx, "action_cancelled", Some(&lease.device_id), &error);
            self.confirmed_commit()?;
            self.journal(&ctx.request_id, false)?;
            self.active.lock().remove(&lease.request_id);
            self.action_settled.notify_waiters();
            lease
                .settled
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return Err(error);
        }
        match result {
            Ok(()) => {
                self.audit_success(
                    ctx,
                    if lease.capability == DeviceCapability::ImageCapture {
                        "capture_finished"
                    } else {
                        "action_finished"
                    },
                    Some(&lease.device_id),
                    if lease.capability == DeviceCapability::ImageCapture {
                        "物理单帧采集已结束；视觉交付尚待确认"
                    } else {
                        "设备动作已完成"
                    },
                );
                self.confirmed_commit()?;
                self.journal(&ctx.request_id, false)?;
                self.active.lock().remove(&lease.request_id);
                self.action_settled.notify_waiters();
                lease
                    .settled
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            Err(error) => {
                let error = safe_error(error);
                self.audit_error(ctx, "action_finished", Some(&lease.device_id), &error);
                self.confirmed_commit()?;
                self.journal(&ctx.request_id, false)?;
                self.active.lock().remove(&lease.request_id);
                self.action_settled.notify_waiters();
                lease
                    .settled
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Err(error)
            }
        }
    }

    fn ensure_enabled(
        &self,
        ctx: &DeviceRequestContext,
        action: &str,
        device_id: Option<&str>,
    ) -> Result<(), DeviceError> {
        self.validate_context(ctx)?;
        self.confirmed_commit()?;
        if self.has_pending_connection_reclaims() {
            let error = DeviceError::new(
                DeviceErrorCategory::CommitUnconfirmed,
                "旧设备连接待生命周期 owner 显式回收；物理状态尚未确认，不准入新动作",
            );
            self.audit_error(ctx, action, device_id, &error);
            return Err(error);
        }
        if self.enabled() {
            self.audit_success(
                ctx,
                &format!("{action}.admitted"),
                device_id,
                "动作准入已记录，尚未执行",
            );
            self.confirmed_commit()
        } else {
            let error = DeviceError::new(DeviceErrorCategory::Forbidden, "物理设备连接实验未启用");
            self.audit_error(ctx, action, device_id, &error);
            Err(error)
        }
    }

    fn record(&self, device_id: &str) -> Option<DeviceRecord> {
        self.records.read().get(device_id).cloned()
    }

    fn validate_context(&self, ctx: &DeviceRequestContext) -> Result<(), DeviceError> {
        if ctx.request_id.trim().is_empty() || ctx.actor.trim().is_empty() {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "设备请求必须包含 request id 与调用者",
            ));
        }
        if ctx.request_id.len() > 128
            || ctx.actor.len() > 128
            || ctx.session_id.as_ref().is_some_and(|id| id.len() > 256)
        {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "设备请求上下文超出长度上限",
            ));
        }
        self.runtime_touched
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn adapter_for(&self, record: &DeviceRecord) -> Option<Arc<dyn DeviceAdapter>> {
        let id = record.adapter_id.as_deref()?;
        self.adapters
            .read()
            .iter()
            .find(|adapter| adapter.id() == id && adapter.transports().contains(&record.transport))
            .cloned()
    }

    fn adapter_by_id(&self, adapter_id: &str) -> Option<Arc<dyn DeviceAdapter>> {
        self.adapters
            .read()
            .iter()
            .find(|adapter| adapter.id() == adapter_id)
            .cloned()
    }

    fn snapshot_for(&self, record: &DeviceRecord) -> DeviceSnapshot {
        DeviceSnapshot {
            record: record.clone(),
            runtime: self
                .runtimes
                .read()
                .get(&record.id)
                .cloned()
                .unwrap_or_default(),
        }
    }

    fn set_runtime(
        &self,
        device_id: &str,
        status: DeviceStatus,
        error: Option<DeviceError>,
        ctx: Option<&DeviceRequestContext>,
    ) {
        let request_id = ctx.map(|ctx| ctx.request_id.clone());
        self.runtimes.write().insert(
            device_id.to_string(),
            DeviceRuntimeState {
                status,
                updated_at: crate::types::now_iso(),
                last_error: error,
                request_id,
            },
        );
    }

    fn audit_success(
        &self,
        ctx: &DeviceRequestContext,
        action: &str,
        device_id: Option<&str>,
        result: &str,
    ) {
        self.audit(DeviceAuditEvent {
            request_id: ctx.request_id.clone(),
            actor: ctx.actor.clone(),
            session_id: ctx.session_id.clone(),
            action: action.to_string(),
            device_id: device_id.map(str::to_string),
            result: result.to_string(),
            error_category: None,
            at: crate::types::now_iso(),
        });
    }

    fn audit_error(
        &self,
        ctx: &DeviceRequestContext,
        action: &str,
        device_id: Option<&str>,
        error: &DeviceError,
    ) {
        self.audit(DeviceAuditEvent {
            request_id: ctx.request_id.clone(),
            actor: ctx.actor.clone(),
            session_id: ctx.session_id.clone(),
            action: action.to_string(),
            device_id: device_id.map(str::to_string),
            result: "failed".into(),
            error_category: Some(error.category),
            at: crate::types::now_iso(),
        });
    }

    fn audit(&self, audit: DeviceAuditEvent) {
        let payload = serde_json::to_value(&audit).unwrap_or(serde_json::Value::Null);
        let store = self.audit_store.read().clone();
        if let Some(store) = store {
            if self.owner_lease.lock().is_none() {
                self.close_admission();
                return;
            }
            if store.append_device_audit(&audit).is_err() {
                self.close_admission();
                return;
            }
            let event = crate::types::CoreEvent {
                kind: "device.audit".into(),
                session_id: audit.session_id.clone().unwrap_or_default(),
                payload: payload.clone(),
            };
            let envelope = crate::types::Envelope::new(
                format!("session.{}.events", event.session_id),
                "devices",
                "broadcast",
                "event",
                event.session_id.clone(),
                serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
            );
            if store.append_event(&envelope).is_err() {
                self.close_admission();
                return;
            }
        }
        let mut audits = self.audits.lock();
        if audits.len() == MAX_AUDIT_EVENTS {
            audits.remove(0);
        }
        audits.push(audit.clone());
        drop(audits);
        crate::types::broadcast_core_event(
            &self.events,
            crate::types::CoreEvent {
                kind: "device.audit".into(),
                session_id: audit.session_id.clone().unwrap_or_default(),
                payload,
            },
        );
    }

    fn cancel_device_actions(&self, device_id: &str) {
        self.cancel_device_actions_for(device_id, None);
    }

    fn cancel_device_actions_for(
        &self,
        device_id: &str,
        capabilities: Option<&BTreeSet<DeviceCapability>>,
    ) {
        if capabilities.map_or(true, |caps| caps.contains(&DeviceCapability::ImageCapture)) {
            self.capture_confirmations
                .lock()
                .retain(|_, item| item.device_id != device_id);
        }
        for entry in self.active.lock().values() {
            if entry.device_id == device_id
                && capabilities.is_none_or(|wanted| wanted.contains(&entry.capability))
            {
                entry.cancellation.send_replace(true);
            }
        }
    }

    fn cancel_all_active(&self) {
        for entry in self.active.lock().values() {
            entry.cancellation.send_replace(true);
        }
    }
}

fn safe_error(error: DeviceError) -> DeviceError {
    let message = match error.category {
        DeviceErrorCategory::Unsupported => "适配器不支持此设备动作",
        DeviceErrorCategory::Unavailable => "设备当前不可用或离线",
        DeviceErrorCategory::Forbidden => "设备动作未获授权",
        DeviceErrorCategory::InvalidRequest => "设备请求参数无效",
        DeviceErrorCategory::NotFound => "设备或设备候选不存在",
        DeviceErrorCategory::Conflict => "设备状态与请求冲突",
        DeviceErrorCategory::LimitExceeded => "设备动作超过资源限制",
        DeviceErrorCategory::InvalidMedia => "设备返回的媒体无效",
        DeviceErrorCategory::Cancelled => "设备动作已取消",
        DeviceErrorCategory::Internal => "设备适配器执行失败",
        DeviceErrorCategory::CommitUnconfirmed => "设备提交或活动未知；禁止自动重放",
    };
    DeviceError::new(error.category, message)
}

fn validate_candidate(candidate: &DeviceCandidate) -> Result<(), DeviceError> {
    if candidate.id.trim().is_empty()
        || candidate.id.len() > 256
        || candidate.name.trim().is_empty()
        || candidate.name.len() > 256
        || candidate.id.chars().any(char::is_control)
        || candidate.name.chars().any(char::is_control)
    {
        return Err(DeviceError::new(
            DeviceErrorCategory::InvalidRequest,
            "设备候选标识或名称无效",
        ));
    }
    validate_endpoint(candidate.transport, candidate.endpoint.as_deref())
}

fn validate_endpoint(
    transport: DeviceTransport,
    endpoint: Option<&str>,
) -> Result<(), DeviceError> {
    let network_transport = matches!(
        transport,
        DeviceTransport::WifiHttpJpeg | DeviceTransport::OnvifSnapshot
    );
    let Some(endpoint) = endpoint else {
        return if network_transport {
            Err(DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "网络设备必须使用明确批准的 HTTP(S) endpoint",
            ))
        } else {
            Ok(())
        };
    };
    if endpoint.len() > 2048 || endpoint.chars().any(char::is_control) {
        return Err(DeviceError::new(
            DeviceErrorCategory::InvalidRequest,
            "设备 endpoint 无效或超过长度上限",
        ));
    }
    if !network_transport {
        return Ok(());
    }
    let url = reqwest::Url::parse(endpoint).map_err(|_| {
        DeviceError::new(
            DeviceErrorCategory::InvalidRequest,
            "设备 endpoint 必须是有效 URL",
        )
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(DeviceError::new(
            DeviceErrorCategory::Forbidden,
            "设备 endpoint 协议或凭据字段不允许",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(DeviceError::new(
            DeviceErrorCategory::Forbidden,
            "设备 endpoint 暂不允许 query 参数，避免凭据进入普通配置",
        ));
    }
    Ok(())
}

/// 用户明确批准的 Wi-Fi snapshot endpoint allowlist。
#[derive(Debug, Clone)]
pub struct WifiEndpointAllowlist {
    endpoints: BTreeMap<String, BTreeSet<IpAddr>>,
}

impl WifiEndpointAllowlist {
    pub fn new<I>(endpoints: I) -> Result<Self, DeviceError>
    where
        I: IntoIterator<Item = String>,
    {
        let mut allowed = BTreeMap::new();
        for endpoint in endpoints {
            let normalized = normalize_wifi_endpoint(&endpoint)?;
            let url = reqwest::Url::parse(&normalized).map_err(|_| {
                DeviceError::new(
                    DeviceErrorCategory::InvalidRequest,
                    "设备 endpoint URL 无效",
                )
            })?;
            // URL 明确写出的 IP 本身就是精确目标；域名不能从 URL-only 构造器取得任意私网许可。
            let addresses = url
                .host_str()
                .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
                .into_iter()
                .collect();
            allowed.insert(normalized, addresses);
        }
        Ok(Self { endpoints: allowed })
    }

    /// 仅回装已持久确认的精确地址集合，不执行 DNS，不填充旧记录。
    pub fn with_approved_addresses<I>(endpoints: I) -> Result<Self, DeviceError>
    where
        I: IntoIterator<Item = (String, BTreeSet<IpAddr>)>,
    {
        let mut allowed = BTreeMap::new();
        for (endpoint, addresses) in endpoints {
            let normalized = normalize_wifi_endpoint(&endpoint)?;
            if addresses.len() > 64 || addresses.iter().any(|ip| !is_private_lan_ip(*ip, false)) {
                return Err(DeviceError::new(
                    DeviceErrorCategory::Forbidden,
                    "设备批准地址集合无效",
                ));
            }
            if allowed
                .get(&normalized)
                .is_some_and(|old| old != &addresses)
            {
                return Err(DeviceError::new(
                    DeviceErrorCategory::Conflict,
                    "同一端点存在不同批准地址集合；须用户重新确认，不能合并扩大",
                ));
            }
            allowed.insert(normalized, addresses);
        }
        Ok(Self { endpoints: allowed })
    }

    /// 只能从已取得用户范围确认的管理操作调用；只解析，不采集媒体。
    pub async fn approve_endpoint(
        endpoint: &str,
        timeout: Duration,
    ) -> Result<BTreeSet<IpAddr>, DeviceError> {
        let normalized = normalize_wifi_endpoint(endpoint)?;
        let url = reqwest::Url::parse(&normalized).map_err(|_| {
            DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "设备 endpoint URL 无效",
            )
        })?;
        tokio::time::timeout(
            timeout.min(Duration::from_secs(30)),
            resolve_wifi_addresses(&url, false),
        )
        .await
        .map_err(|_| DeviceError::new(DeviceErrorCategory::Unavailable, "设备批准地址解析超时"))
        .and_then(|result| {
            result.map(|addresses| addresses.into_iter().map(|address| address.ip()).collect())
        })
    }

    pub fn allows(&self, endpoint: &str) -> bool {
        normalize_wifi_endpoint(endpoint)
            .ok()
            .is_some_and(|normalized| {
                self.endpoints
                    .get(&normalized)
                    .is_some_and(|addresses| !addresses.is_empty())
            })
    }

    pub fn endpoints(&self) -> Vec<String> {
        self.endpoints.keys().cloned().collect()
    }

    fn approved_addresses(&self, endpoint: &str) -> Option<&BTreeSet<IpAddr>> {
        self.endpoints.get(endpoint)
    }
}

/// Wi-Fi HTTP/JPEG 与 ONVIF snapshot 共用的受限网络适配器。
///
/// 它只接受 allowlist 中的单一 endpoint，不跟随重定向，不接受 URL 凭据，且在
/// 建立 HTTP 请求前完成 URL/host/解析地址校验。没有用户批准的 endpoint 时，
/// `discover` 不会发出任何网络请求。
pub struct WifiSnapshotAdapter {
    id: String,
    transport: DeviceTransport,
    allowlist: WifiEndpointAllowlist,
    timeout: Duration,
    max_bytes: usize,
    #[cfg(test)]
    allow_loopback_for_tests: bool,
}

impl WifiSnapshotAdapter {
    pub fn new(
        id: impl Into<String>,
        transport: DeviceTransport,
        allowlist: WifiEndpointAllowlist,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Self, DeviceError> {
        let id = id.into();
        if !matches!(
            transport,
            DeviceTransport::WifiHttpJpeg | DeviceTransport::OnvifSnapshot
        ) {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "Wi-Fi snapshot 适配器只接受 HTTP/JPEG 或 ONVIF transport",
            ));
        }
        if id.trim().is_empty() || max_bytes == 0 || timeout.is_zero() {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "Wi-Fi snapshot 适配器参数无效",
            ));
        }
        Ok(Self {
            id,
            transport,
            allowlist,
            timeout: timeout.min(Duration::from_secs(30)),
            max_bytes: max_bytes.min(crate::mcp::MAX_MCP_IMAGE_BYTES),
            #[cfg(test)]
            allow_loopback_for_tests: false,
        })
    }

    #[cfg(test)]
    fn new_for_loopback_fixture(
        id: impl Into<String>,
        transport: DeviceTransport,
        allowlist: WifiEndpointAllowlist,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Self, DeviceError> {
        let mut adapter = Self::new(id, transport, allowlist, timeout, max_bytes)?;
        adapter.allow_loopback_for_tests = true;
        Ok(adapter)
    }

    pub fn allows_endpoint(&self, endpoint: &str) -> bool {
        self.allowlist.allows(endpoint)
    }

    async fn validate_request_endpoint(
        &self,
        endpoint: &str,
    ) -> Result<(reqwest::Url, std::net::SocketAddr), DeviceError> {
        let normalized = normalize_wifi_endpoint(endpoint)?;
        let approved = self
            .allowlist
            .approved_addresses(&normalized)
            .filter(|addresses| !addresses.is_empty())
            .ok_or_else(|| {
                DeviceError::new(
                    DeviceErrorCategory::Forbidden,
                    "设备 endpoint 缺少用户批准的精确地址绑定；须重新确认发现/配对",
                )
            })?;
        let url = reqwest::Url::parse(&normalized).map_err(|_| {
            DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "设备 endpoint URL 无效",
            )
        })?;
        #[cfg(test)]
        let allow_loopback = self.allow_loopback_for_tests;
        #[cfg(not(test))]
        let allow_loopback = false;
        let resolved_address = tokio::time::timeout(
            self.timeout,
            validate_resolved_host(&url, approved, allow_loopback),
        )
        .await
        .map_err(|_| {
            DeviceError::new(
                DeviceErrorCategory::Unavailable,
                "设备 endpoint DNS 校验超时",
            )
        })??;
        Ok((url, resolved_address))
    }

    async fn fetch_snapshot(&self, endpoint: &str) -> Result<(String, Vec<u8>), DeviceError> {
        tokio::time::timeout(self.timeout, self.fetch_snapshot_inner(endpoint))
            .await
            .map_err(|_| {
                DeviceError::new(DeviceErrorCategory::Unavailable, "设备 snapshot 请求超时")
            })?
    }

    async fn fetch_snapshot_inner(&self, endpoint: &str) -> Result<(String, Vec<u8>), DeviceError> {
        let (url, resolved_address) = self.validate_request_endpoint(endpoint).await?;
        let host = url.host_str().ok_or_else(|| {
            DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "設備 endpoint 缺少 host",
            )
        })?;
        let client = reqwest::Client::builder()
            .connect_timeout(self.timeout.min(Duration::from_secs(10)))
            .timeout(self.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .resolve(host, resolved_address)
            .build()
            .map_err(|_| {
                DeviceError::new(DeviceErrorCategory::Internal, "无法建立设备 HTTP 客户端")
            })?;
        let response = client.get(url).send().await.map_err(|error| {
            if error.is_timeout() {
                DeviceError::new(DeviceErrorCategory::Unavailable, "设备 snapshot 请求超时")
            } else {
                DeviceError::new(DeviceErrorCategory::Unavailable, "设备 snapshot 请求失败")
            }
        })?;
        if response.status().is_redirection() {
            return Err(DeviceError::new(
                DeviceErrorCategory::Forbidden,
                "设备 snapshot 不允许重定向",
            ));
        }
        if !response.status().is_success() {
            return Err(DeviceError::new(
                DeviceErrorCategory::Unavailable,
                "设备 snapshot 返回非成功状态",
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > self.max_bytes as u64)
        {
            return Err(DeviceError::new(
                DeviceErrorCategory::LimitExceeded,
                "设备 snapshot 超过大小限制",
            ));
        }
        let mime_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .unwrap_or("")
            .to_ascii_lowercase();
        if mime_type != "image/jpeg" && mime_type != "image/jpg" {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidMedia,
                "设备 snapshot 不是 JPEG 图像",
            ));
        }
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| {
                DeviceError::new(DeviceErrorCategory::Unavailable, "设备 snapshot 读取失败")
            })?;
            if body.len().saturating_add(chunk.len()) > self.max_bytes {
                return Err(DeviceError::new(
                    DeviceErrorCategory::LimitExceeded,
                    "设备 snapshot 超过大小限制",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        if !looks_like_jpeg(&body) {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidMedia,
                "设备 snapshot 不是有效 JPEG",
            ));
        }
        Ok(("image/jpeg".into(), body))
    }

    fn candidate_for(&self, endpoint: &str) -> Result<DeviceCandidate, DeviceError> {
        let normalized = normalize_wifi_endpoint(endpoint)?;
        let hash = stable_endpoint_hash(normalized.as_bytes());
        Ok(DeviceCandidate {
            id: format!("wifi-camera-{hash:016x}"),
            name: format!("Wi-Fi 摄像头 {hash:016x}"),
            transport: self.transport,
            kind: DeviceKind::Camera,
            endpoint: Some(normalized),
            capabilities: [DeviceCapability::ImageCapture].into_iter().collect(),
        })
    }
}

fn stable_endpoint_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[async_trait]
impl DeviceAdapter for WifiSnapshotAdapter {
    fn synchronous_actions(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn transports(&self) -> BTreeSet<DeviceTransport> {
        [self.transport].into_iter().collect()
    }

    fn capabilities(&self) -> BTreeSet<DeviceCapability> {
        [DeviceCapability::ImageCapture].into_iter().collect()
    }

    fn approves_record(&self, record: &DeviceRecord) -> bool {
        record.transport == self.transport
            && !record.approved_addresses.is_empty()
            && record
                .endpoint
                .as_deref()
                .and_then(|endpoint| normalize_wifi_endpoint(endpoint).ok())
                .is_some_and(|endpoint| {
                    self.allowlist.approved_addresses(&endpoint) == Some(&record.approved_addresses)
                })
    }

    async fn discover(
        &self,
        request: &DiscoveryRequest,
    ) -> Result<Vec<DeviceCandidate>, DeviceError> {
        if request.transport != self.transport || request.scope.trim().is_empty() {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "Wi-Fi 设备发现必须指定单一 snapshot endpoint",
            ));
        }
        let candidate = self.candidate_for(request.scope.trim())?;
        let _ = self.validate_request_endpoint(request.scope.trim()).await?;
        Ok(vec![candidate])
    }

    async fn pair(&self, candidate: &DeviceCandidate) -> Result<DeviceRecord, DeviceError> {
        let endpoint = candidate.endpoint.as_deref().ok_or_else(|| {
            DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "摄像头候选缺少 endpoint",
            )
        })?;
        let expected = self.candidate_for(endpoint)?;
        if expected.id != candidate.id || expected.transport != candidate.transport {
            return Err(DeviceError::new(
                DeviceErrorCategory::Conflict,
                "摄像头候选与批准 endpoint 不匹配",
            ));
        }
        let (url, _) = self.validate_request_endpoint(endpoint).await?;
        let approved_addresses = self
            .allowlist
            .approved_addresses(url.as_str())
            .cloned()
            .ok_or_else(|| {
                DeviceError::new(
                    DeviceErrorCategory::Forbidden,
                    "摄像头候选缺少原批准地址集合",
                )
            })?;
        Ok(DeviceRecord {
            id: expected.id,
            adapter_id: Some(self.id.clone()),
            name: expected.name,
            transport: self.transport,
            kind: DeviceKind::Camera,
            endpoint: expected.endpoint,
            approved_addresses,
            capabilities: expected.capabilities,
            grants: Vec::new(),
            enabled: true,
        })
    }

    async fn unpair(&self, _record: &DeviceRecord) -> Result<(), DeviceError> {
        Ok(())
    }

    async fn connect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        if !self.approves_record(record) {
            return Err(DeviceError::new(
                DeviceErrorCategory::Forbidden,
                "设备缺少匹配的批准地址绑定",
            ));
        }
        let endpoint = record.endpoint.as_deref().ok_or_else(|| {
            DeviceError::new(DeviceErrorCategory::InvalidRequest, "摄像头缺少 endpoint")
        })?;
        let _ = self.validate_request_endpoint(endpoint).await?;
        Err(DeviceError::new(
            DeviceErrorCategory::Unsupported,
            "snapshot 摄像头没有持续连接；请按次发起采集",
        ))
    }

    async fn disconnect(&self, _record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        Ok(DeviceStatus::Disconnected)
    }

    async fn status(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        let endpoint = record.endpoint.as_deref().ok_or_else(|| {
            DeviceError::new(DeviceErrorCategory::InvalidRequest, "摄像头缺少 endpoint")
        })?;
        let _ = endpoint;
        Ok(DeviceStatus::Unknown)
    }

    async fn camera_capture(
        &self,
        ctx: &DeviceRequestContext,
        record: &DeviceRecord,
    ) -> Result<DeviceCapture, DeviceError> {
        if !self.approves_record(record) {
            return Err(DeviceError::new(
                DeviceErrorCategory::Forbidden,
                "设备缺少匹配的批准地址绑定；须重新确认配对",
            ));
        }
        let endpoint = record.endpoint.as_deref().ok_or_else(|| {
            DeviceError::new(DeviceErrorCategory::InvalidRequest, "摄像头缺少 endpoint")
        })?;
        let (mime_type, bytes) = self.fetch_snapshot(endpoint).await?;
        Ok(DeviceCapture {
            receipt: DeviceActionReceipt {
                request_id: ctx.request_id.clone(),
                device_id: record.id.clone(),
                status: DeviceStatus::Connected,
                activity_complete: true,
                summary: "摄像头已确认采集单帧图像".into(),
                bytes: Some(bytes.len()),
            },
            mime_type,
            bytes,
        })
    }

    async fn cancel(&self, _request_id: &str) -> Result<(), DeviceError> {
        // 本地无后台拉帧不代表远端HTTP处理器已停止；没有独立取消协议。
        Err(DeviceError::new(
            DeviceErrorCategory::Unsupported,
            "snapshot后端不能独立确认远端停止；保留未知活动，需离线核验",
        ))
    }
}

fn normalize_wifi_endpoint(endpoint: &str) -> Result<String, DeviceError> {
    validate_endpoint(DeviceTransport::WifiHttpJpeg, Some(endpoint))?;
    let mut url = reqwest::Url::parse(endpoint).map_err(|_| {
        DeviceError::new(
            DeviceErrorCategory::InvalidRequest,
            "设备 endpoint URL 无效",
        )
    })?;
    url.set_fragment(None);
    Ok(url.to_string())
}

async fn validate_resolved_host(
    url: &reqwest::Url,
    approved: &BTreeSet<IpAddr>,
    allow_loopback_for_tests: bool,
) -> Result<std::net::SocketAddr, DeviceError> {
    select_approved_address(
        resolve_wifi_addresses(url, allow_loopback_for_tests).await?,
        approved,
        allow_loopback_for_tests,
    )
}

fn select_approved_address(
    addresses: impl IntoIterator<Item = std::net::SocketAddr>,
    approved: &BTreeSet<IpAddr>,
    allow_loopback_for_tests: bool,
) -> Result<std::net::SocketAddr, DeviceError> {
    let mut selected = None;
    for address in addresses {
        if !is_private_lan_ip(address.ip(), allow_loopback_for_tests) {
            return Err(DeviceError::new(
                DeviceErrorCategory::Forbidden,
                "设备解析包含非批准局域网类别的地址",
            ));
        }
        if approved.contains(&address.ip()) {
            selected.get_or_insert(address);
        }
    }
    selected.ok_or_else(|| {
        DeviceError::new(
            DeviceErrorCategory::Forbidden,
            "设备当前解析地址与原批准集合无交集；拒绝私网扩张，须重新确认",
        )
    })
}

async fn resolve_wifi_addresses(
    url: &reqwest::Url,
    allow_loopback_for_tests: bool,
) -> Result<Vec<std::net::SocketAddr>, DeviceError> {
    let host = url.host_str().ok_or_else(|| {
        DeviceError::new(
            DeviceErrorCategory::InvalidRequest,
            "设备 endpoint 缺少 host",
        )
    })?;
    let port = url.port_or_known_default().ok_or_else(|| {
        DeviceError::new(
            DeviceErrorCategory::InvalidRequest,
            "设备 endpoint 缺少端口",
        )
    })?;
    let addresses: Vec<_> = if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| {
                DeviceError::new(DeviceErrorCategory::Unavailable, "设备 endpoint 无法解析")
            })?
            .take(65)
            .collect()
    };
    if addresses.len() > 64 {
        return Err(DeviceError::new(
            DeviceErrorCategory::LimitExceeded,
            "设备解析地址超过上限",
        ));
    }
    if addresses.is_empty() {
        return Err(DeviceError::new(
            DeviceErrorCategory::Unavailable,
            "设备 endpoint 没有可用地址",
        ));
    }
    for address in &addresses {
        if !is_private_lan_ip(address.ip(), allow_loopback_for_tests) {
            return Err(DeviceError::new(
                DeviceErrorCategory::Forbidden,
                "设备 endpoint 必须解析到用户所在的私有局域网",
            ));
        }
    }
    Ok(addresses)
}

fn is_private_lan_ip(ip: IpAddr, allow_loopback_for_tests: bool) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || (allow_loopback_for_tests && ip.is_loopback()),
        IpAddr::V6(ip) => {
            ip.segments()[0] & 0xfe00 == 0xfc00 || (allow_loopback_for_tests && ip.is_loopback())
        }
    }
}

fn looks_like_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && bytes[0] == 0xff
        && bytes[1] == 0xd8
        && bytes[bytes.len() - 2..] == [0xff, 0xd9]
}

/// 宿主蓝牙后端的最小能力面。Core 不直接依赖 BlueZ、CoreBluetooth 或厂商 SDK。
#[async_trait]
pub trait BluetoothBackend: Send + Sync {
    fn id(&self) -> &str;

    fn synchronous_actions(&self) -> bool {
        false
    }

    fn capabilities(&self) -> BTreeSet<DeviceCapability> {
        [DeviceCapability::AudioOutput].into_iter().collect()
    }

    async fn discover(
        &self,
        request: &DiscoveryRequest,
    ) -> Result<Vec<DeviceCandidate>, DeviceError>;

    async fn pair(&self, candidate: &DeviceCandidate) -> Result<DeviceRecord, DeviceError>;

    async fn unpair(&self, record: &DeviceRecord) -> Result<(), DeviceError>;

    async fn connect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError>;

    async fn disconnect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError>;

    async fn status(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError>;

    async fn audio_play(
        &self,
        ctx: &DeviceRequestContext,
        record: &DeviceRecord,
        audio: &[u8],
    ) -> Result<DeviceActionReceipt, DeviceError>;

    async fn cancel(&self, request_id: &str) -> Result<(), DeviceError>;
}

/// 蓝牙音频适配器入口。
///
/// `host_default` 有意不伪造后端：当前进程未装配宿主蓝牙桥接时，发现明确返回
/// `unsupported`。测试或平台集成可通过 `with_backend` 注入真实/模拟后端。
pub struct BluetoothAdapter {
    backend: Option<Arc<dyn BluetoothBackend>>,
}

impl BluetoothAdapter {
    pub fn host_default() -> Self {
        Self { backend: None }
    }

    pub fn with_backend(backend: Arc<dyn BluetoothBackend>) -> Self {
        Self {
            backend: Some(backend),
        }
    }

    pub fn backend_available(&self) -> bool {
        self.backend.is_some()
    }

    pub fn probe_host(&self) -> BluetoothHostCapabilities {
        let backend = self.backend.as_ref();
        BluetoothHostCapabilities {
            backend_available: backend.is_some(),
            backend_id: backend.map(|backend| backend.id().to_string()),
            transports: if backend.is_some() {
                [DeviceTransport::Bluetooth].into_iter().collect()
            } else {
                BTreeSet::new()
            },
            capabilities: backend
                .map(|backend| backend.capabilities())
                .unwrap_or_default(),
            status: if backend.is_some() {
                DeviceStatus::Unknown
            } else {
                DeviceStatus::Unsupported
            },
        }
    }

    fn unavailable() -> DeviceError {
        DeviceError::new(
            DeviceErrorCategory::Unsupported,
            "当前宿主未装配蓝牙音频后端",
        )
    }
}

#[async_trait]
impl DeviceAdapter for BluetoothAdapter {
    fn synchronous_actions(&self) -> bool {
        self.backend
            .as_ref()
            .is_some_and(|backend| backend.synchronous_actions())
    }

    fn id(&self) -> &str {
        "bluetooth-audio"
    }

    fn transports(&self) -> BTreeSet<DeviceTransport> {
        [DeviceTransport::Bluetooth].into_iter().collect()
    }

    fn capabilities(&self) -> BTreeSet<DeviceCapability> {
        self.backend
            .as_ref()
            .map(|backend| backend.capabilities())
            .unwrap_or_default()
    }

    fn probe(&self) -> DeviceAdapterProbe {
        let host = self.probe_host();
        DeviceAdapterProbe {
            id: self.id().to_string(),
            api_version: self.api_version(),
            available: host.backend_available,
            transports: host.transports,
            capabilities: host.capabilities,
            status: host.status,
        }
    }

    async fn discover(
        &self,
        request: &DiscoveryRequest,
    ) -> Result<Vec<DeviceCandidate>, DeviceError> {
        if request.transport != DeviceTransport::Bluetooth
            || request.scope.trim().is_empty()
            || request.scope.trim().len() > 128
            || request.duration_secs == 0
            || request.max_results == 0
        {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "蓝牙发现必须指定本机适配器、正时长和正结果上限",
            ));
        }
        let Some(backend) = &self.backend else {
            return Err(Self::unavailable());
        };
        if request.scope.trim() != backend.id() {
            return Ok(Vec::new());
        }
        let bounded = DiscoveryRequest {
            duration_secs: request.duration_secs.min(300),
            max_results: request.max_results.min(256),
            ..request.clone()
        };
        let candidates = tokio::time::timeout(
            Duration::from_secs(bounded.duration_secs),
            backend.discover(&bounded),
        )
        .await
        .map_err(|_| DeviceError::new(DeviceErrorCategory::Unavailable, "蓝牙发现超过时限"))??;
        Ok(candidates
            .into_iter()
            .filter(|candidate| candidate.transport == DeviceTransport::Bluetooth)
            .take(bounded.max_results)
            .collect())
    }

    async fn pair(&self, candidate: &DeviceCandidate) -> Result<DeviceRecord, DeviceError> {
        self.backend
            .as_ref()
            .ok_or_else(Self::unavailable)?
            .pair(candidate)
            .await
    }

    async fn unpair(&self, record: &DeviceRecord) -> Result<(), DeviceError> {
        self.backend
            .as_ref()
            .ok_or_else(Self::unavailable)?
            .unpair(record)
            .await
    }

    async fn connect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        self.backend
            .as_ref()
            .ok_or_else(Self::unavailable)?
            .connect(record)
            .await
    }

    async fn disconnect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        self.backend
            .as_ref()
            .ok_or_else(Self::unavailable)?
            .disconnect(record)
            .await
    }

    async fn status(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        self.backend
            .as_ref()
            .ok_or_else(Self::unavailable)?
            .status(record)
            .await
    }

    async fn audio_play(
        &self,
        ctx: &DeviceRequestContext,
        record: &DeviceRecord,
        audio: &[u8],
    ) -> Result<DeviceActionReceipt, DeviceError> {
        self.backend
            .as_ref()
            .ok_or_else(Self::unavailable)?
            .audio_play(ctx, record, audio)
            .await
    }

    async fn cancel(&self, request_id: &str) -> Result<(), DeviceError> {
        self.backend
            .as_ref()
            .ok_or_else(Self::unavailable)?
            .cancel(request_id)
            .await
    }
}

/// 仅供测试和无硬件验收使用的适配器；它永远不会扫描宿主或访问网络。
pub struct SimulatedAdapter {
    id: String,
    transport: DeviceTransport,
    candidates: RwLock<BTreeMap<String, DeviceCandidate>>,
    online: RwLock<HashSet<String>>,
    images: RwLock<HashMap<String, (String, Vec<u8>)>>,
    played: Mutex<Vec<(String, usize)>>,
    action_calls: Mutex<Vec<(String, DeviceCapability)>>,
}

impl SimulatedAdapter {
    pub fn new(id: impl Into<String>, transport: DeviceTransport) -> Self {
        Self {
            id: id.into(),
            transport,
            candidates: RwLock::new(BTreeMap::new()),
            online: RwLock::new(HashSet::new()),
            images: RwLock::new(HashMap::new()),
            played: Mutex::new(Vec::new()),
            action_calls: Mutex::new(Vec::new()),
        }
    }

    pub fn add_candidate(&self, candidate: DeviceCandidate) {
        self.candidates
            .write()
            .insert(candidate.id.clone(), candidate);
    }

    pub fn set_online(&self, device_id: &str, online: bool) {
        if online {
            self.online.write().insert(device_id.to_string());
        } else {
            self.online.write().remove(device_id);
        }
    }

    pub fn set_image(&self, device_id: &str, mime_type: impl Into<String>, bytes: Vec<u8>) {
        self.images
            .write()
            .insert(device_id.to_string(), (mime_type.into(), bytes));
    }

    pub fn played(&self) -> Vec<(String, usize)> {
        self.played.lock().clone()
    }

    /// 契约夹具的调用计数，不含媒体正文，不代表生产硬件验收。
    pub fn action_calls(&self) -> Vec<(String, DeviceCapability)> {
        self.action_calls.lock().clone()
    }

    fn supports(&self, capability: DeviceCapability) -> bool {
        match self.transport {
            DeviceTransport::Bluetooth | DeviceTransport::SystemAudio => {
                capability == DeviceCapability::AudioOutput
            }
            DeviceTransport::WifiHttpJpeg | DeviceTransport::OnvifSnapshot => {
                capability == DeviceCapability::ImageCapture
            }
        }
    }

    fn unavailable(&self, device_id: &str) -> Result<(), DeviceError> {
        if self.online.read().contains(device_id) {
            Ok(())
        } else {
            Err(DeviceError::new(
                DeviceErrorCategory::Unavailable,
                "模拟设备当前离线",
            ))
        }
    }
}

#[async_trait]
impl DeviceAdapter for SimulatedAdapter {
    fn synchronous_actions(&self) -> bool {
        true
    }

    // 纯内存契约夹具没有网络端点访问；不能据此认定生产后端也满足地址绑定。
    fn approves_record(&self, _record: &DeviceRecord) -> bool {
        true
    }

    async fn cancel(&self, _request_id: &str) -> Result<(), DeviceError> {
        Ok(())
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn transports(&self) -> BTreeSet<DeviceTransport> {
        [self.transport].into_iter().collect()
    }

    fn capabilities(&self) -> BTreeSet<DeviceCapability> {
        [
            DeviceCapability::AudioOutput,
            DeviceCapability::ImageCapture,
        ]
        .into_iter()
        .filter(|capability| self.supports(*capability))
        .collect()
    }

    async fn discover(
        &self,
        request: &DiscoveryRequest,
    ) -> Result<Vec<DeviceCandidate>, DeviceError> {
        if request.transport != self.transport {
            return Ok(Vec::new());
        }
        if self.transport == DeviceTransport::Bluetooth
            && !request.scope.trim().is_empty()
            && request.scope.trim() != self.id
        {
            return Ok(Vec::new());
        }
        Ok(self
            .candidates
            .read()
            .values()
            .filter(|candidate| {
                self.transport == DeviceTransport::Bluetooth
                    || request.scope.trim().is_empty()
                    || candidate.id.contains(request.scope.trim())
                    || candidate.name.contains(request.scope.trim())
                    || candidate
                        .endpoint
                        .as_deref()
                        .is_some_and(|endpoint| endpoint.starts_with(request.scope.trim()))
            })
            .take(request.max_results)
            .cloned()
            .collect())
    }

    async fn pair(&self, candidate: &DeviceCandidate) -> Result<DeviceRecord, DeviceError> {
        if candidate.transport != self.transport {
            return Err(DeviceError::new(
                DeviceErrorCategory::Unsupported,
                "模拟适配器不支持该传输类型",
            ));
        }
        Ok(DeviceRecord {
            id: candidate.id.clone(),
            adapter_id: Some(self.id.clone()),
            name: candidate.name.clone(),
            transport: candidate.transport,
            kind: candidate.kind,
            endpoint: candidate.endpoint.clone(),
            approved_addresses: BTreeSet::new(),
            capabilities: candidate.capabilities.clone(),
            grants: Vec::new(),
            enabled: true,
        })
    }

    async fn unpair(&self, record: &DeviceRecord) -> Result<(), DeviceError> {
        self.online.write().remove(&record.id);
        Ok(())
    }

    async fn connect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        self.unavailable(&record.id)?;
        Ok(DeviceStatus::Connected)
    }

    async fn disconnect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        self.online.write().remove(&record.id);
        Ok(DeviceStatus::Disconnected)
    }

    async fn status(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        if self.online.read().contains(&record.id) {
            Ok(DeviceStatus::Connected)
        } else {
            Ok(DeviceStatus::Disconnected)
        }
    }

    async fn audio_play(
        &self,
        ctx: &DeviceRequestContext,
        record: &DeviceRecord,
        audio: &[u8],
    ) -> Result<DeviceActionReceipt, DeviceError> {
        self.action_calls
            .lock()
            .push((record.id.clone(), DeviceCapability::AudioOutput));
        if !self.supports(DeviceCapability::AudioOutput) {
            return Err(DeviceError::new(
                DeviceErrorCategory::Unsupported,
                "模拟设备未声明音频输出",
            ));
        }
        self.unavailable(&record.id)?;
        self.played.lock().push((record.id.clone(), audio.len()));
        Ok(DeviceActionReceipt {
            request_id: ctx.request_id.clone(),
            device_id: record.id.clone(),
            status: DeviceStatus::Connected,
            activity_complete: true,
            summary: "模拟音频已由设备确认播放".into(),
            bytes: Some(audio.len()),
        })
    }

    async fn camera_capture(
        &self,
        ctx: &DeviceRequestContext,
        record: &DeviceRecord,
    ) -> Result<DeviceCapture, DeviceError> {
        self.action_calls
            .lock()
            .push((record.id.clone(), DeviceCapability::ImageCapture));
        if !self.supports(DeviceCapability::ImageCapture) {
            return Err(DeviceError::new(
                DeviceErrorCategory::Unsupported,
                "模拟设备未声明图像采集",
            ));
        }
        self.unavailable(&record.id)?;
        let (mime_type, bytes) = self
            .images
            .read()
            .get(&record.id)
            .cloned()
            .unwrap_or_else(|| ("image/jpeg".into(), vec![0xff, 0xd8, 0xff, 0xd9]));
        Ok(DeviceCapture {
            receipt: DeviceActionReceipt {
                request_id: ctx.request_id.clone(),
                device_id: record.id.clone(),
                status: DeviceStatus::Connected,
                activity_complete: true,
                summary: "模拟图像已由设备确认采集".into(),
                bytes: Some(bytes.len()),
            },
            mime_type,
            bytes,
        })
    }
}

/// 将内存 fixture 暴露为宿主蓝牙后端，用于验证平台后端注入路径。
/// 它仍只访问内存状态，不扫描宿主蓝牙或网络。
#[async_trait]
impl BluetoothBackend for SimulatedAdapter {
    fn synchronous_actions(&self) -> bool {
        true
    }
    fn id(&self) -> &str {
        &self.id
    }

    async fn discover(
        &self,
        request: &DiscoveryRequest,
    ) -> Result<Vec<DeviceCandidate>, DeviceError> {
        if self.transport != DeviceTransport::Bluetooth {
            return Err(DeviceError::new(
                DeviceErrorCategory::Unsupported,
                "模拟蓝牙后端未配置 Bluetooth transport",
            ));
        }
        <Self as DeviceAdapter>::discover(self, request).await
    }

    async fn pair(&self, candidate: &DeviceCandidate) -> Result<DeviceRecord, DeviceError> {
        <Self as DeviceAdapter>::pair(self, candidate).await
    }

    async fn unpair(&self, record: &DeviceRecord) -> Result<(), DeviceError> {
        <Self as DeviceAdapter>::unpair(self, record).await
    }

    async fn connect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        <Self as DeviceAdapter>::connect(self, record).await
    }

    async fn disconnect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        <Self as DeviceAdapter>::disconnect(self, record).await
    }

    async fn status(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        <Self as DeviceAdapter>::status(self, record).await
    }

    async fn audio_play(
        &self,
        ctx: &DeviceRequestContext,
        record: &DeviceRecord,
        audio: &[u8],
    ) -> Result<DeviceActionReceipt, DeviceError> {
        <Self as DeviceAdapter>::audio_play(self, ctx, record, audio).await
    }

    async fn cancel(&self, _request_id: &str) -> Result<(), DeviceError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LinkTarget, NexusConfig};

    #[test]
    fn physical_device_model_round_trips_without_secrets() {
        let record = DeviceRecord {
            id: "camera-1".into(),
            adapter_id: None,
            name: "会议室摄像头".into(),
            transport: DeviceTransport::WifiHttpJpeg,
            kind: DeviceKind::Camera,
            endpoint: Some("http://192.168.1.20/snapshot.jpg".into()),
            approved_addresses: BTreeSet::new(),
            capabilities: [DeviceCapability::ImageCapture].into_iter().collect(),
            grants: vec![DeviceGrant {
                id: "grant-1".into(),
                device_id: "camera-1".into(),
                capabilities: [DeviceCapability::ImageCapture].into_iter().collect(),
                agent_id: None,
                session_id: None,
                granted_at: "2026-11-21T00:00:00Z".into(),
                revoked_at: None,
            }],
            enabled: true,
        };

        let encoded = serde_json::to_value(&record).unwrap();
        let decoded: DeviceRecord = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(decoded, record);
        assert!(encoded.get("credentials").is_none());
        assert_eq!(encoded["transport"], "wifi_http_jpeg");
        assert_eq!(encoded["grants"][0]["capabilities"][0], "image_capture");
    }

    #[test]
    fn legacy_nexus_link_configuration_round_trips_unchanged() {
        let legacy = serde_json::json!({
            "links": [{
                "id": "remote-agent",
                "name": "远端代理",
                "kind": "exmachina",
                "endpoint": "https://agent.example.invalid",
                "apiKey": "fixture-only-key",
                "command": "",
                "enabled": true
            }]
        });

        let nexus: NexusConfig = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(nexus.links.len(), 1);
        assert_eq!(nexus.links[0].kind, "exmachina");
        assert_eq!(nexus.links[0].api_key, "fixture-only-key");
        assert_eq!(serde_json::to_value(nexus).unwrap(), legacy);

        // A physical device remains a separate type and cannot be parsed as a remote link.
        let physical = DeviceRecord {
            id: "speaker-1".into(),
            adapter_id: None,
            name: "客厅音响".into(),
            transport: DeviceTransport::Bluetooth,
            kind: DeviceKind::Speaker,
            endpoint: None,
            approved_addresses: BTreeSet::new(),
            capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
            grants: Vec::new(),
            enabled: true,
        };
        let link = LinkTarget {
            id: physical.id,
            name: physical.name,
            ..LinkTarget::default()
        };
        assert_eq!(link.kind, "exmachina");
        assert!(link.endpoint.is_empty());
    }

    #[test]
    fn device_grant_revocation_and_errors_have_stable_wire_values() {
        let grant: DeviceGrant = serde_json::from_value(serde_json::json!({
            "id": "grant-1",
            "deviceId": "camera-1",
            "capabilities": ["image_capture"],
            "grantedAt": "2026-11-21T00:00:00Z"
        }))
        .unwrap();
        assert!(grant.allows(DeviceCapability::ImageCapture));
        assert!(!grant.allows_for("agent-1", "session-1", DeviceCapability::ImageCapture));
        let mut revoked = grant.clone();
        revoked.revoked_at = Some("2026-11-21T00:01:00Z".into());
        assert!(!revoked.allows(DeviceCapability::ImageCapture));

        let error = DeviceError::new(DeviceErrorCategory::Unsupported, "当前平台未装配蓝牙后端");
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(wire["category"], "unsupported");
        assert_eq!(error.to_string(), "unsupported: 当前平台未装配蓝牙后端");
    }

    fn enabled_config() -> crate::config::DeviceConnectivityConfig {
        crate::config::DeviceConnectivityConfig {
            enabled: true,
            ..Default::default()
        }
    }

    fn speaker_candidate(id: &str) -> DeviceCandidate {
        DeviceCandidate {
            id: id.into(),
            name: "模拟音响".into(),
            transport: DeviceTransport::Bluetooth,
            kind: DeviceKind::Speaker,
            endpoint: None,
            capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
        }
    }

    #[tokio::test]
    async fn service_discovery_deduplicates_candidates_and_requires_confirmation() {
        let (events, _) = broadcast::channel(32);
        let service = DeviceService::new(enabled_config(), Vec::new(), events).unwrap();
        let first = Arc::new(SimulatedAdapter::new(
            "fixture-a",
            DeviceTransport::Bluetooth,
        ));
        let second = Arc::new(SimulatedAdapter::new(
            "fixture-b",
            DeviceTransport::Bluetooth,
        ));
        first.add_candidate(speaker_candidate("speaker-1"));
        second.add_candidate(speaker_candidate("speaker-1"));
        service.register_adapter(first).unwrap();
        service.register_adapter(second).unwrap();

        let discover_ctx = DeviceRequestContext::new("test-user", Some("session-1".into()));
        let found = service
            .discover(
                &discover_ctx,
                DiscoveryRequest {
                    transport: DeviceTransport::Bluetooth,
                    scope: String::new(),
                    duration_secs: 1,
                    max_results: 10,
                },
            )
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(service.candidates().len(), 1);

        let denied = service
            .pair(
                &DeviceRequestContext::new("test-user", Some("session-1".into())),
                "speaker-1",
                "agent-1",
                Some("session-1"),
                [DeviceCapability::AudioOutput].into_iter().collect(),
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(denied.category, DeviceErrorCategory::Forbidden);
        assert!(service.records().is_empty());
    }

    #[tokio::test]
    async fn service_pair_connect_revoke_cancels_action_and_keeps_audit_safe() {
        let (events, _) = broadcast::channel(64);
        let service = DeviceService::new(enabled_config(), Vec::new(), events).unwrap();
        let adapter = Arc::new(SimulatedAdapter::new("fixture", DeviceTransport::Bluetooth));
        adapter.add_candidate(speaker_candidate("speaker-1"));
        adapter.set_online("speaker-1", true);
        service.register_adapter(adapter).unwrap();

        let discover_ctx = DeviceRequestContext::new("test-user", Some("session-1".into()));
        service
            .discover(
                &discover_ctx,
                DiscoveryRequest {
                    transport: DeviceTransport::Bluetooth,
                    scope: String::new(),
                    duration_secs: 1,
                    max_results: 1,
                },
            )
            .await
            .unwrap();
        let pair_ctx = DeviceRequestContext::new("test-user", Some("session-1".into()));
        let paired = service
            .pair(
                &pair_ctx,
                "speaker-1",
                "agent-1",
                Some("session-1"),
                [DeviceCapability::AudioOutput].into_iter().collect(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(paired.runtime.status, DeviceStatus::Disconnected);

        let connect_ctx = DeviceRequestContext::new("test-user", Some("session-1".into()));
        let connected = service.connect(&connect_ctx, "speaker-1").await.unwrap();
        assert_eq!(connected.runtime.status, DeviceStatus::Connected);

        let action_ctx = DeviceRequestContext::new("agent-1", Some("session-1".into()));
        let lease = service
            .begin_action(&action_ctx, "speaker-1", DeviceCapability::AudioOutput)
            .unwrap();
        let revoke_ctx = DeviceRequestContext::new("test-user", Some("session-1".into()));
        let revoked = service
            .revoke_authorization(&revoke_ctx, "speaker-1", None)
            .unwrap();
        assert!(revoked.record.grants.iter().all(|grant| !grant.is_active()));
        assert!(lease.is_cancelled());
        assert_eq!(
            service.finish_action(&action_ctx, &lease, Ok(())),
            Err(DeviceError::new(
                DeviceErrorCategory::Cancelled,
                "设备动作已取消或授权变化，结果不交付"
            ))
        );

        let audit_json = serde_json::to_string(&service.audits()).unwrap();
        assert!(audit_json.contains(&action_ctx.request_id));
        assert!(!audit_json.contains("fixture-secret"));
        assert!(!audit_json.contains("media-body"));
        service.unpair(&revoke_ctx, "speaker-1").await.unwrap();
        assert!(service.records().is_empty());
        assert!(service
            .audits()
            .iter()
            .any(|event| event.action == "unpair"));
    }

    #[tokio::test]
    async fn service_reports_offline_without_faking_connection() {
        let (events, _) = broadcast::channel(32);
        let service = DeviceService::new(enabled_config(), Vec::new(), events).unwrap();
        let adapter = Arc::new(SimulatedAdapter::new("fixture", DeviceTransport::Bluetooth));
        adapter.add_candidate(speaker_candidate("speaker-1"));
        service.register_adapter(adapter.clone()).unwrap();
        let ctx = DeviceRequestContext::new("test-user", None);
        service
            .discover(
                &ctx,
                DiscoveryRequest {
                    transport: DeviceTransport::Bluetooth,
                    scope: String::new(),
                    duration_secs: 1,
                    max_results: 1,
                },
            )
            .await
            .unwrap();
        service
            .pair(
                &ctx,
                "speaker-1",
                "agent-1",
                None,
                [DeviceCapability::AudioOutput].into_iter().collect(),
                true,
            )
            .await
            .unwrap();
        let error = service.connect(&ctx, "speaker-1").await.unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::Unavailable);
        let snapshot = service.status(&ctx, "speaker-1").await.unwrap();
        assert_eq!(snapshot.runtime.status, DeviceStatus::Disconnected);
    }

    #[tokio::test]
    async fn disabled_service_does_not_call_adapter_or_expose_candidates() {
        let (events, _) = broadcast::channel(32);
        let service = DeviceService::new(Default::default(), Vec::new(), events).unwrap();
        let adapter = Arc::new(SimulatedAdapter::new("fixture", DeviceTransport::Bluetooth));
        adapter.add_candidate(speaker_candidate("speaker-1"));
        service.register_adapter(adapter).unwrap();
        let error = service
            .discover(
                &DeviceRequestContext::new("test-user", None),
                DiscoveryRequest {
                    transport: DeviceTransport::Bluetooth,
                    scope: String::new(),
                    duration_secs: 1,
                    max_results: 1,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::Forbidden);
        assert!(service.candidates().is_empty());
        assert!(service.records().is_empty());
    }

    #[tokio::test]
    async fn bluetooth_host_without_backend_reports_unsupported_without_fabricating_results() {
        let adapter = BluetoothAdapter::host_default();
        assert!(!adapter.backend_available());
        let probe = adapter.probe_host();
        assert!(!probe.backend_available);
        assert_eq!(probe.status, DeviceStatus::Unsupported);
        assert!(probe.transports.is_empty());
        let error = adapter
            .discover(&DiscoveryRequest {
                transport: DeviceTransport::Bluetooth,
                scope: "local-adapter-1".into(),
                duration_secs: 1,
                max_results: 1,
            })
            .await
            .unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::Unsupported);
    }

    #[tokio::test]
    async fn bluetooth_adapter_uses_injected_backend_and_preserves_user_scope() {
        let (events, _) = broadcast::channel(32);
        let service = DeviceService::new(enabled_config(), Vec::new(), events).unwrap();
        let backend = Arc::new(SimulatedAdapter::new(
            "bluez-fixture",
            DeviceTransport::Bluetooth,
        ));
        backend.add_candidate(speaker_candidate("speaker-1"));
        backend.add_candidate(speaker_candidate("other-speaker"));
        let adapter = Arc::new(BluetoothAdapter::with_backend(backend.clone()));
        service.register_adapter(adapter).unwrap();

        let found = service
            .discover(
                &DeviceRequestContext::new("test-user", None),
                DiscoveryRequest {
                    transport: DeviceTransport::Bluetooth,
                    scope: "bluez-fixture".into(),
                    duration_secs: 1,
                    max_results: 8,
                },
            )
            .await
            .unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|candidate| candidate.id == "speaker-1"));
        assert!(found
            .iter()
            .any(|candidate| candidate.id == "other-speaker"));
        assert_eq!(service.candidates().len(), 2);

        backend.set_online("speaker-1", true);
        let paired = service
            .pair(
                &DeviceRequestContext::new("test-user", None),
                "speaker-1",
                "agent-1",
                None,
                [DeviceCapability::AudioOutput].into_iter().collect(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(paired.record.transport, DeviceTransport::Bluetooth);
        let connected = service
            .connect(&DeviceRequestContext::new("test-user", None), "speaker-1")
            .await
            .unwrap();
        assert_eq!(connected.runtime.status, DeviceStatus::Connected);
    }

    #[tokio::test]
    async fn enabled_service_with_host_bluetooth_adapter_reports_unsupported() {
        let (events, _) = broadcast::channel(32);
        let service = DeviceService::new(enabled_config(), Vec::new(), events).unwrap();
        service
            .register_adapter(Arc::new(BluetoothAdapter::host_default()))
            .unwrap();
        let error = service
            .discover(
                &DeviceRequestContext::new("test-user", None),
                DiscoveryRequest {
                    transport: DeviceTransport::Bluetooth,
                    scope: "adapter-0".into(),
                    duration_secs: 1,
                    max_results: 1,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::Unsupported);
        assert!(service.candidates().is_empty());
    }

    #[tokio::test]
    async fn adapter_default_action_rejects_capability_not_declared_by_fixture() {
        let adapter = SimulatedAdapter::new("audio-only", DeviceTransport::Bluetooth);
        let record = DeviceRecord {
            id: "speaker-1".into(),
            adapter_id: Some("audio-only".into()),
            name: "模拟音响".into(),
            transport: DeviceTransport::Bluetooth,
            kind: DeviceKind::Speaker,
            endpoint: None,
            approved_addresses: BTreeSet::new(),
            capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
            grants: Vec::new(),
            enabled: true,
        };
        let error = adapter
            .camera_capture(&DeviceRequestContext::new("test", None), &record)
            .await
            .unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::Unsupported);
    }

    #[tokio::test]
    async fn wifi_snapshot_blocks_loopback_before_sending_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let endpoint = format!("http://127.0.0.1:{port}/snapshot.jpg");
        let allowlist = WifiEndpointAllowlist::new(vec![endpoint.clone()]).unwrap();
        let adapter = WifiSnapshotAdapter::new(
            "wifi-fixture",
            DeviceTransport::WifiHttpJpeg,
            allowlist,
            Duration::from_millis(100),
            1024,
        )
        .unwrap();
        let error = adapter
            .discover(&DiscoveryRequest {
                transport: DeviceTransport::WifiHttpJpeg,
                scope: endpoint,
                duration_secs: 1,
                max_results: 1,
            })
            .await
            .unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::Forbidden);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "SSRF/loopback 拦截后不应建立 HTTP 请求"
        );
    }

    #[tokio::test]
    async fn wifi_discovery_and_status_never_fetch_a_snapshot() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/snapshot.jpg", listener.local_addr().unwrap());
        let adapter = WifiSnapshotAdapter::new_for_loopback_fixture(
            "wifi-fixture",
            DeviceTransport::WifiHttpJpeg,
            WifiEndpointAllowlist::new(vec![endpoint.clone()]).unwrap(),
            Duration::from_millis(100),
            1024,
        )
        .unwrap();
        let candidates = adapter
            .discover(&DiscoveryRequest {
                transport: DeviceTransport::WifiHttpJpeg,
                scope: endpoint.clone(),
                duration_secs: 1,
                max_results: 1,
            })
            .await
            .unwrap();
        assert_eq!(candidates.len(), 1);
        let record = adapter.pair(&candidates[0]).await.unwrap();
        assert_eq!(
            adapter.status(&record).await.unwrap(),
            DeviceStatus::Unknown
        );
        assert_eq!(
            adapter.connect(&record).await.unwrap_err().category,
            DeviceErrorCategory::Unsupported
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "发现、配对、状态和连接验证不能请求 snapshot 图像"
        );
    }

    async fn start_http_fixture(
        response: Option<Vec<u8>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/snapshot.jpg", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
            if let Some(response) = response {
                let _ = socket.write_all(&response).await;
            } else {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
        (endpoint, task)
    }

    fn camera_record(endpoint: &str) -> DeviceRecord {
        DeviceRecord {
            id: "camera-fixture".into(),
            adapter_id: Some("wifi-fixture".into()),
            name: "测试摄像头".into(),
            transport: DeviceTransport::WifiHttpJpeg,
            kind: DeviceKind::Camera,
            endpoint: Some(endpoint.into()),
            approved_addresses: reqwest::Url::parse(endpoint)
                .unwrap()
                .host_str()
                .unwrap()
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .into_iter()
                .collect(),
            capabilities: [DeviceCapability::ImageCapture].into_iter().collect(),
            grants: Vec::new(),
            enabled: true,
        }
    }

    #[tokio::test]
    async fn wifi_snapshot_fixture_enforces_redirect_size_and_timeout_limits() {
        let jpeg = vec![0xff, 0xd8, 0xff, 0xd9];
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            jpeg.len()
        )
        .into_bytes();
        let mut response_with_body = response;
        response_with_body.extend_from_slice(&jpeg);
        let (endpoint, server) = start_http_fixture(Some(response_with_body)).await;
        let allowlist = WifiEndpointAllowlist::new(vec![endpoint.clone()]).unwrap();
        let adapter = WifiSnapshotAdapter::new_for_loopback_fixture(
            "wifi-fixture",
            DeviceTransport::WifiHttpJpeg,
            allowlist,
            Duration::from_millis(200),
            1024,
        )
        .unwrap();
        let capture = adapter
            .camera_capture(
                &DeviceRequestContext::new("test-user", Some("session-1".into())),
                &camera_record(&endpoint),
            )
            .await
            .unwrap();
        assert_eq!(capture.bytes, jpeg);
        server.await.unwrap();

        let oversized_body = vec![0xff, 0xd8, 0x00, 0x00, 0xff, 0xd9];
        let oversized_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            oversized_body.len()
        )
        .into_bytes();
        let mut oversized_response_with_body = oversized_response;
        oversized_response_with_body.extend_from_slice(&oversized_body);
        let (oversized_endpoint, oversized_server) =
            start_http_fixture(Some(oversized_response_with_body)).await;
        let oversized_adapter = WifiSnapshotAdapter::new_for_loopback_fixture(
            "wifi-fixture-oversized",
            DeviceTransport::WifiHttpJpeg,
            WifiEndpointAllowlist::new(vec![oversized_endpoint.clone()]).unwrap(),
            Duration::from_millis(200),
            4,
        )
        .unwrap();
        let error = oversized_adapter
            .camera_capture(
                &DeviceRequestContext::new("test-user", None),
                &camera_record(&oversized_endpoint),
            )
            .await
            .unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::LimitExceeded);
        oversized_server.await.unwrap();

        let redirect_target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_target_port = redirect_target.local_addr().unwrap().port();
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{redirect_target_port}/next.jpg\r\nContent-Length: 0\r\n\r\n"
        );
        let (redirect_endpoint, redirect_server) =
            start_http_fixture(Some(redirect.into_bytes())).await;
        let redirect_adapter = WifiSnapshotAdapter::new_for_loopback_fixture(
            "wifi-fixture-redirect",
            DeviceTransport::WifiHttpJpeg,
            WifiEndpointAllowlist::new(vec![redirect_endpoint.clone()]).unwrap(),
            Duration::from_millis(200),
            1024,
        )
        .unwrap();
        let error = redirect_adapter
            .camera_capture(
                &DeviceRequestContext::new("test-user", None),
                &camera_record(&redirect_endpoint),
            )
            .await
            .unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::Forbidden);
        redirect_server.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), redirect_target.accept())
                .await
                .is_err(),
            "重定向目标不应收到后续请求"
        );

        let (timeout_endpoint, timeout_server) = start_http_fixture(None).await;
        let timeout_adapter = WifiSnapshotAdapter::new_for_loopback_fixture(
            "wifi-fixture-timeout",
            DeviceTransport::WifiHttpJpeg,
            WifiEndpointAllowlist::new(vec![timeout_endpoint.clone()]).unwrap(),
            Duration::from_millis(20),
            1024,
        )
        .unwrap();
        let error = timeout_adapter
            .camera_capture(
                &DeviceRequestContext::new("test-user", None),
                &camera_record(&timeout_endpoint),
            )
            .await
            .unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::Unavailable);
        timeout_server.abort();
    }

    #[test]
    fn wifi_endpoint_allowlist_rejects_credentials_and_non_http_protocols() {
        assert!(WifiEndpointAllowlist::new(vec![
            "http://camera.local/snapshot.jpg?token=secret".into()
        ])
        .is_err());
        assert!(WifiEndpointAllowlist::new(vec!["file:///etc/passwd".into()]).is_err());
    }

    #[tokio::test]
    async fn disabling_experiment_cancels_actions_and_clears_discovery_candidates() {
        let (events, _) = broadcast::channel(32);
        let service = DeviceService::new(enabled_config(), Vec::new(), events).unwrap();
        let adapter = Arc::new(SimulatedAdapter::new("fixture", DeviceTransport::Bluetooth));
        adapter.add_candidate(speaker_candidate("speaker-1"));
        adapter.set_online("speaker-1", true);
        service.register_adapter(adapter).unwrap();
        let ctx = DeviceRequestContext::new("admin", Some("session-1".into()));
        service
            .discover(
                &ctx,
                DiscoveryRequest {
                    transport: DeviceTransport::Bluetooth,
                    scope: String::new(),
                    duration_secs: 1,
                    max_results: 1,
                },
            )
            .await
            .unwrap();
        service
            .pair(
                &ctx,
                "speaker-1",
                "admin",
                Some("session-1"),
                [DeviceCapability::AudioOutput].into_iter().collect(),
                true,
            )
            .await
            .unwrap();
        service.connect(&ctx, "speaker-1").await.unwrap();
        let lease = service
            .begin_action(&ctx, "speaker-1", DeviceCapability::AudioOutput)
            .unwrap();

        let config_ctx = DeviceRequestContext::new("admin", None);
        service
            .apply_config(&config_ctx, Default::default(), service.records())
            .unwrap();
        assert!(lease.is_cancelled());
        assert!(service.candidates().is_empty());
        assert!(service.has_pending_connection_reclaims());
        assert_eq!(
            service
                .finish_action(&ctx, &lease, Ok(()))
                .unwrap_err()
                .category,
            DeviceErrorCategory::Cancelled
        );
        service
            .reclaim_config_connections(&config_ctx)
            .await
            .unwrap();
        let error = service
            .discover(
                &ctx,
                DiscoveryRequest {
                    transport: DeviceTransport::Bluetooth,
                    scope: String::new(),
                    duration_secs: 1,
                    max_results: 1,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.category, DeviceErrorCategory::Forbidden);
    }

    #[test]
    fn duplicate_persisted_devices_are_rejected_instead_of_overwritten() {
        let candidate = speaker_candidate("speaker-duplicate");
        let record = DeviceRecord {
            id: candidate.id,
            adapter_id: None,
            name: candidate.name,
            transport: candidate.transport,
            kind: candidate.kind,
            endpoint: candidate.endpoint,
            approved_addresses: BTreeSet::new(),
            capabilities: candidate.capabilities,
            grants: Vec::new(),
            enabled: true,
        };
        let (events, _) = broadcast::channel(8);
        let result = DeviceService::new(enabled_config(), vec![record.clone(), record], events);
        let error = match result {
            Ok(_) => panic!("重复设备应被拒绝"),
            Err(error) => error,
        };
        assert_eq!(error.category, DeviceErrorCategory::Conflict);
    }
}

#[cfg(all(test, unix))]
mod config_owner_tests;
