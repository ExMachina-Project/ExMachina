//! exec_backend.rs —— capability-parity 7.1–7.4：执行后端能力声明、授权交集选择、
//! 生命周期监督与隔离失败语义。
//!
//! 设计边界：
//! - 本模块只做**选择与协议**，不把某个运行时实现写死；真实启动器实现
//!   [`BackendLauncher`]，由本机受管/隔离容器/远端适配器提供。
//! - 选择是任务授权、项目边界、执行身份、工具效果与后端能力的**交集**；
//!   任何一项不满足都在启动前拒绝，并把每个候选的拒绝原因记入 `rejected`。
//! - 隔离后端不可用时绝不静默回落到宿主执行：`isolationRequired` 请求没有
//!   就绪的隔离后端时返回 `NoReadyBackend`，宿主候选的拒绝原因如实记录。
//! - 超时/断连/回收失败进入 `TimedOut`/`Unknown`，监督器**不自动重放**任何
//!   操作；写操作是否可重试只能由用户/上层在核验后决定。

use crate::execution_context::ExecutionContext;
use crate::types::new_id;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const EXEC_BACKEND_SCHEMA_VERSION: u16 = 1;
const MAX_JOB_ARTIFACTS: usize = 128;
const MAX_JOB_LOGS: usize = 256;
const MAX_JOB_LOG_BYTES: usize = 65_536;

fn valid_backend_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_job_path(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && !value.chars().any(char::is_control)
        && Path::new(value).is_absolute()
        && !Path::new(value)
            .components()
            .any(|part| matches!(part, Component::ParentDir))
}

mod container;
mod host_registration;
pub(crate) mod ledger;
mod remote;
pub use container::{
    ContainerBackendLauncher, ContainerBackendVerification, ContainerRuntimeBinding,
    ContainerRuntimeConfig,
};
use host_registration::BackendHostBinding;
pub(crate) use host_registration::HostBackendRegistrations;
pub use host_registration::{HostBackendClaim, HostBackendRegistrationLease, HostBackendVerifier};
pub use remote::RemoteBackendLauncher;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn current_platform() -> String {
    std::env::consts::OS.to_string()
}

// ---------------------------------------------------------------- 能力声明

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackendKind {
    LocalManaged,
    Bubblewrap,
    Container,
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum NetworkMode {
    #[default]
    None,
    Loopback,
    Allowlisted,
    Unrestricted,
}

/// 网络能力/需求：`Allowlisted` 时 `hosts` 是允许/请求的主机集合。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct NetworkRequirement {
    #[serde(default)]
    pub mode: NetworkMode,
    #[serde(default)]
    pub hosts: BTreeSet<String>,
}

impl NetworkRequirement {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn loopback() -> Self {
        Self {
            mode: NetworkMode::Loopback,
            hosts: BTreeSet::new(),
        }
    }

    pub fn allowlisted(hosts: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            mode: NetworkMode::Allowlisted,
            hosts: hosts.into_iter().map(Into::into).collect(),
        }
    }

    pub fn unrestricted() -> Self {
        Self {
            mode: NetworkMode::Unrestricted,
            hosts: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum BrowserCapability {
    Unsupported,
    /// 依赖存在但未验证（缺版本探测/缺真实夹具）——不得标记为就绪。
    #[default]
    Unverified,
    Verified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PersistenceCapability {
    #[default]
    Ephemeral,
    ProjectWorkspace,
    NamedVolume,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountCapability {
    /// 是否支持显式挂载。false = 只能在既定 cwd/根内执行，不接受挂载参数。
    pub supported: bool,
    /// true = 只允许挂载当前项目根内的路径。
    pub project_only: bool,
    /// 是否允许挂载 Docker/容器运行时 socket（默认必须为 false）。
    pub docker_socket: bool,
    /// 是否允许读写挂载（false 时只允许 `readOnly=true`）。
    pub writable: bool,
}

impl Default for MountCapability {
    fn default() -> Self {
        Self {
            supported: false,
            project_only: true,
            docker_socket: false,
            writable: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct IdentityCapability {
    pub uid_gid: bool,
    /// 声明支持特权容器/root（选择层仍默认拒绝提权请求）。
    pub privileged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceCapability {
    /// None = 后端不声明硬上限（不是「无限授权」）。
    pub memory_mb: Option<u64>,
    pub processes: Option<u32>,
    pub max_timeout_ms: u64,
}

impl Default for ResourceCapability {
    fn default() -> Self {
        Self {
            memory_mb: None,
            processes: None,
            max_timeout_ms: 86_400_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendCapabilities {
    pub platforms: BTreeSet<String>,
    pub tools: BTreeSet<String>,
    pub network: NetworkRequirement,
    /// 能否实际强制执行请求的网络边界；宿主直连不能冒充断网/白名单沙箱。
    pub network_enforced: bool,
    pub mounts: MountCapability,
    pub identity: IdentityCapability,
    pub resources: ResourceCapability,
    pub persistence: PersistenceCapability,
    pub cancellation: bool,
    pub browser: BrowserCapability,
    /// 是否提供独立于宿主文件系统/进程的隔离边界。
    pub isolated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum BackendReadiness {
    Ready,
    MissingDependency { dependency: String },
    Unverified { detail: String },
    Disabled { detail: String },
}

impl BackendReadiness {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Ready => "ready".into(),
            Self::MissingDependency { dependency } => format!("缺少依赖：{dependency}"),
            Self::Unverified { detail } => format!("未验证：{detail}"),
            Self::Disabled { detail } => format!("已停用：{detail}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionBackendDescriptor {
    pub schema_version: u16,
    pub id: String,
    pub kind: BackendKind,
    pub display_name: String,
    pub capabilities: BackendCapabilities,
    pub readiness: BackendReadiness,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendSelfCheck {
    pub schema_version: u16,
    pub backend: ExecutionBackendDescriptor,
    pub dependency_available: Option<bool>,
    pub ready: bool,
    pub detail: String,
}

impl ExecutionBackendDescriptor {
    pub fn ready(&self) -> bool {
        self.readiness.is_ready()
    }
}

fn backend(
    id: &str,
    kind: BackendKind,
    display_name: &str,
    capabilities: BackendCapabilities,
    readiness: BackendReadiness,
) -> ExecutionBackendDescriptor {
    ExecutionBackendDescriptor {
        schema_version: EXEC_BACKEND_SCHEMA_VERSION,
        id: id.into(),
        kind,
        display_name: display_name.into(),
        capabilities,
        readiness,
    }
}

fn tools(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

fn platform_set() -> BTreeSet<String> {
    [current_platform()].into_iter().collect()
}

#[derive(Debug, Clone, Default)]
pub struct ExecutionBackendRegistry {
    backends: BTreeMap<String, ExecutionBackendDescriptor>,
    bindings: BTreeMap<String, Arc<BackendHostBinding>>,
}

impl ExecutionBackendRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册后端；id 只接受 `[A-Za-z0-9_-]`，重复 id 拒绝（不会后者覆盖前者）。
    pub fn register(&mut self, descriptor: ExecutionBackendDescriptor) -> Result<(), String> {
        if descriptor.schema_version != EXEC_BACKEND_SCHEMA_VERSION
            || descriptor.capabilities.platforms.is_empty()
            || descriptor.capabilities.tools.is_empty()
            || descriptor.capabilities.resources.max_timeout_ms == 0
            || descriptor
                .capabilities
                .platforms
                .iter()
                .chain(descriptor.capabilities.tools.iter())
                .any(|value| value.trim().is_empty() || value.chars().any(char::is_control))
        {
            return Err("后端版本或能力声明不完整".into());
        }
        if let Err(error) = validate_network(&descriptor.capabilities.network) {
            return Err(error.detail);
        }
        if descriptor.capabilities.mounts.docker_socket
            || (descriptor.capabilities.mounts.writable
                && !descriptor.capabilities.mounts.supported)
        {
            return Err("后端挂载能力声明越过安全默认边界".into());
        }
        if descriptor.capabilities.browser == BrowserCapability::Verified
            && !descriptor.capabilities.tools.contains("browser")
        {
            return Err("已验证浏览器能力必须同时声明 browser 工具".into());
        }
        if !valid_backend_id(&descriptor.id) {
            return Err(format!("后端 id 非法：{}", descriptor.id));
        }
        if self.backends.contains_key(&descriptor.id) {
            return Err(format!("后端 id 重复：{}", descriptor.id));
        }
        self.backends.insert(descriptor.id.clone(), descriptor);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&ExecutionBackendDescriptor> {
        self.backends.get(id)
    }

    pub fn list(&self) -> Vec<ExecutionBackendDescriptor> {
        self.backends.values().cloned().collect()
    }

    /// 内置后端目录（只声明能力与就绪状态，不启动任何作业）。
    ///
    /// - `local-managed`：宿主受管执行，非隔离；浏览器依赖独立未验证。
    /// - `bubblewrap`：文件/进程隔离；`bwrap` 不可用即未就绪。
    /// - `container`：隔离容器适配器；运行时未探测到即未就绪，网络默认关闭。
    /// - `remote`：远端工作者；未注册工作者即未就绪。
    pub fn builtin(bwrap_ready: bool, container_ready: bool, remote_ready: bool) -> Self {
        let mut registry = Self::new();
        registry
            .register(backend(
                "local-managed",
                BackendKind::LocalManaged,
                "本机受管执行",
                BackendCapabilities {
                    platforms: platform_set(),
                    tools: tools(&[
                        "terminal",
                        "read",
                        "filesystem",
                        "edit",
                        "patch",
                        "grep",
                        "glob",
                        "git",
                    ]),
                    network: NetworkRequirement::unrestricted(),
                    network_enforced: false,
                    mounts: MountCapability::default(),
                    identity: IdentityCapability {
                        uid_gid: cfg!(unix),
                        privileged: false,
                    },
                    resources: ResourceCapability::default(),
                    persistence: PersistenceCapability::ProjectWorkspace,
                    cancellation: true,
                    browser: BrowserCapability::Unverified,
                    isolated: false,
                },
                BackendReadiness::Ready,
            ))
            .expect("内置后端");
        registry
            .register(backend(
                "bubblewrap",
                BackendKind::Bubblewrap,
                "bubblewrap 隔离执行",
                BackendCapabilities {
                    platforms: ["linux".to_string()].into_iter().collect(),
                    tools: tools(&[
                        "terminal",
                        "read",
                        "filesystem",
                        "edit",
                        "patch",
                        "grep",
                        "glob",
                        "git",
                    ]),
                    network: NetworkRequirement::none(),
                    network_enforced: true,
                    mounts: MountCapability {
                        supported: false,
                        ..MountCapability::default()
                    },
                    identity: IdentityCapability {
                        uid_gid: cfg!(unix),
                        privileged: false,
                    },
                    resources: ResourceCapability::default(),
                    persistence: PersistenceCapability::ProjectWorkspace,
                    cancellation: true,
                    browser: BrowserCapability::Unverified,
                    isolated: true,
                },
                if bwrap_ready {
                    BackendReadiness::Ready
                } else {
                    BackendReadiness::MissingDependency {
                        dependency: "bwrap".into(),
                    }
                },
            ))
            .expect("内置后端");
        registry
            .register(backend(
                "container",
                BackendKind::Container,
                "隔离容器执行",
                BackendCapabilities {
                    platforms: platform_set(),
                    tools: tools(&[
                        "terminal",
                        "read",
                        "filesystem",
                        "edit",
                        "patch",
                        "grep",
                        "glob",
                        "git",
                        "browser",
                    ]),
                    // 容器默认不开放网络；需要网络的运维注册显式 Allowlisted 后端。
                    network: NetworkRequirement::none(),
                    network_enforced: true,
                    mounts: MountCapability {
                        supported: true,
                        project_only: true,
                        docker_socket: false,
                        writable: true,
                    },
                    identity: IdentityCapability {
                        uid_gid: true,
                        privileged: false,
                    },
                    resources: ResourceCapability {
                        memory_mb: Some(4096),
                        processes: Some(512),
                        max_timeout_ms: 3_600_000,
                    },
                    persistence: PersistenceCapability::ProjectWorkspace,
                    cancellation: true,
                    browser: BrowserCapability::Unverified,
                    isolated: true,
                },
                if container_ready {
                    BackendReadiness::Ready
                } else {
                    BackendReadiness::MissingDependency {
                        dependency: "container-runtime".into(),
                    }
                },
            ))
            .expect("内置后端");
        registry
            .register(backend(
                "remote",
                BackendKind::Remote,
                "远端工作者",
                BackendCapabilities {
                    platforms: platform_set(),
                    tools: tools(&[
                        "terminal",
                        "read",
                        "filesystem",
                        "edit",
                        "patch",
                        "grep",
                        "glob",
                        "git",
                    ]),
                    network: NetworkRequirement::none(),
                    network_enforced: true,
                    mounts: MountCapability::default(),
                    identity: IdentityCapability {
                        uid_gid: false,
                        privileged: false,
                    },
                    resources: ResourceCapability {
                        memory_mb: None,
                        processes: None,
                        max_timeout_ms: 3_600_000,
                    },
                    persistence: PersistenceCapability::Ephemeral,
                    cancellation: true,
                    browser: BrowserCapability::Unverified,
                    isolated: true,
                },
                if remote_ready {
                    BackendReadiness::Ready
                } else {
                    BackendReadiness::Unverified {
                        detail: "没有已注册的远程工作者".into(),
                    }
                },
            ))
            .expect("内置后端");
        registry
    }
}

// ---------------------------------------------------------------- 选择请求

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountRequest {
    /// 宿主路径（绝对路径；必须位于项目根内；禁止 .. 段）。
    pub host_path: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub purpose: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct IdentityRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// 特权容器/宿主 root 请求——选择层始终拒绝，不因后端声明支持而放行。
    #[serde(default)]
    pub elevated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ResourceRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processes: Option<u32>,
    #[serde(default)]
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendSelectionRequest {
    /// 只用于与服务端可信上下文对账，不从这里授予任何权限。
    pub execution: ExecutionContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default)]
    pub required_tools: BTreeSet<String>,
    #[serde(default)]
    pub browser: bool,
    #[serde(default)]
    pub network: NetworkRequirement,
    #[serde(default)]
    pub mounts: Vec<MountRequest>,
    #[serde(default)]
    pub identity: IdentityRequest,
    #[serde(default)]
    pub resources: ResourceRequest,
    #[serde(default)]
    pub persistence: PersistenceCapability,
    /// 是否需要可取消（长任务/远端作业）。
    #[serde(default)]
    pub cancellation: bool,
    /// 本任务是否声明外部副作用（发布/发送/写第三方）。
    #[serde(default)]
    pub external_effects: bool,
    /// true = 只接受隔离后端；没有就绪的隔离后端即失败，绝不回落到宿主。
    #[serde(default)]
    pub isolation_required: bool,
    /// 候选优先顺序（只影响顺序，不豁免任何能力/授权检查）。
    #[serde(default)]
    pub preferred: Vec<String>,
    /// 用户明确选择某后端时只尝试它；失败不静默使用其他后端。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_backend: Option<String>,
}

/// 由服务端从真实任务/工具授权构造，不可从请求 JSON 反序列化。
/// 执行身份、网络批准及效果判断属于调用网关，而不是 Agent 自报参数。
#[derive(Debug, Clone)]
pub struct BackendAuthorization {
    execution: ExecutionContext,
    project_id: Option<String>,
    identity: IdentityRequest,
    network: NetworkRequirement,
    external_effects: bool,
}

impl BackendAuthorization {
    pub fn new(
        execution: ExecutionContext,
        project_id: Option<String>,
        identity: IdentityRequest,
    ) -> Result<Self, BackendSelectionError> {
        execution.ensure_current().map_err(|error| {
            selection_error(BackendRejectCode::InvalidExecution, error.to_string())
        })?;
        validate_identity(&identity)?;
        Ok(Self {
            execution,
            project_id,
            identity,
            network: NetworkRequirement::none(),
            external_effects: false,
        })
    }

    /// 只由用户/任务授权层调用，不接受模型自行提供的批准清单。
    pub fn with_network(mut self, approved: NetworkRequirement) -> Self {
        self.network = approved;
        self
    }

    /// 由既有工具效果判定层设置；请求不能把真实外部写降为只读。
    pub fn with_external_effects(mut self, external: bool) -> Self {
        self.external_effects = external;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendRejectCode {
    InvalidExecution,
    InvalidRequest,
    AuthorizationMismatch,
    ProjectScopeRequired,
    OutsideProjectMount,
    DockerSocketMount,
    UnapprovedNetwork,
    PrivilegedIdentity,
    ToolNotAuthorized,
    ExternalWritesNotAuthorized,
    NoReadyBackend,
    IsolationRequired,
    BackendNotReady,
    PlatformUnsupported,
    ToolUnsupported,
    BrowserUnverified,
    NetworkUnsupported,
    NetworkHostsNotAllowed,
    MountsUnsupported,
    IdentityUnsupported,
    ResourceLimit,
    PersistenceUnsupported,
    CancellationUnsupported,
}

impl BackendRejectCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidExecution => "invalid_execution",
            Self::InvalidRequest => "invalid_request",
            Self::AuthorizationMismatch => "authorization_mismatch",
            Self::ProjectScopeRequired => "project_scope_required",
            Self::OutsideProjectMount => "outside_project_mount",
            Self::DockerSocketMount => "docker_socket_mount",
            Self::UnapprovedNetwork => "unapproved_network",
            Self::PrivilegedIdentity => "privileged_identity",
            Self::ToolNotAuthorized => "tool_not_authorized",
            Self::ExternalWritesNotAuthorized => "external_writes_not_authorized",
            Self::NoReadyBackend => "no_ready_backend",
            Self::IsolationRequired => "isolation_required",
            Self::BackendNotReady => "backend_not_ready",
            Self::PlatformUnsupported => "platform_unsupported",
            Self::ToolUnsupported => "tool_unsupported",
            Self::BrowserUnverified => "browser_unverified",
            Self::NetworkUnsupported => "network_unsupported",
            Self::NetworkHostsNotAllowed => "network_hosts_not_allowed",
            Self::MountsUnsupported => "mounts_unsupported",
            Self::IdentityUnsupported => "identity_unsupported",
            Self::ResourceLimit => "resource_limit",
            Self::PersistenceUnsupported => "persistence_unsupported",
            Self::CancellationUnsupported => "cancellation_unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RejectedBackend {
    pub backend_id: String,
    pub code: BackendRejectCode,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendSelectionError {
    pub code: BackendRejectCode,
    pub detail: String,
    #[serde(default)]
    pub rejected: Vec<RejectedBackend>,
}

impl fmt::Display for BackendSelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.detail)
    }
}

impl std::error::Error for BackendSelectionError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendExecutionBinding {
    pub root_execution_id: String,
    pub execution_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendSelection {
    pub schema_version: u16,
    pub backend: ExecutionBackendDescriptor,
    pub binding: BackendExecutionBinding,
    pub network: NetworkRequirement,
    pub mounts: Vec<MountRequest>,
    pub identity: IdentityRequest,
    pub resources: ResourceRequest,
    pub browser: bool,
    pub isolation_required: bool,
    #[serde(default)]
    pub rejected: Vec<RejectedBackend>,
}

fn selection_error(code: BackendRejectCode, detail: impl Into<String>) -> BackendSelectionError {
    BackendSelectionError {
        code,
        detail: detail.into(),
        rejected: Vec::new(),
    }
}

fn validate_identity(identity: &IdentityRequest) -> Result<(), BackendSelectionError> {
    if identity.uid.is_some() != identity.gid.is_some() {
        return Err(selection_error(
            BackendRejectCode::InvalidRequest,
            "uid/gid 必须同时提供或同时缺省",
        ));
    }
    if identity.elevated || identity.uid == Some(0) {
        return Err(selection_error(
            BackendRejectCode::PrivilegedIdentity,
            "执行后端选择拒绝特权/root 身份请求",
        ));
    }
    Ok(())
}

fn validate_network(network: &NetworkRequirement) -> Result<(), BackendSelectionError> {
    if network.mode == NetworkMode::Allowlisted && network.hosts.is_empty() {
        return Err(selection_error(
            BackendRejectCode::InvalidRequest,
            "Allowlisted 网络请求必须列出主机",
        ));
    }
    if network.mode != NetworkMode::Allowlisted && !network.hosts.is_empty() {
        return Err(selection_error(
            BackendRejectCode::InvalidRequest,
            "只有 Allowlisted 网络请求可以列出主机",
        ));
    }
    if network.hosts.iter().any(|host| {
        host.trim().is_empty()
            || host.len() > 253
            || host.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    }) {
        return Err(selection_error(
            BackendRejectCode::InvalidRequest,
            "网络主机清单含空值、控制字符或超长值",
        ));
    }
    Ok(())
}

fn is_docker_socket(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with("docker.sock")
}

fn path_within_project(path: &Path, project: &Path) -> bool {
    if !path.starts_with(project) {
        return false;
    }
    // 在任何启动/挂载前重查：词法前缀不能阻止符号链接逃逸。
    let (Ok(real_path), Ok(real_project)) = (path.canonicalize(), project.canonicalize()) else {
        return false;
    };
    if !real_path.starts_with(real_project) {
        return false;
    }
    let mut current = std::path::PathBuf::new();
    for component in path.components() {
        current.push(component);
        if std::fs::symlink_metadata(&current).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return false;
        }
    }
    true
}

fn validate_request(
    authority: &BackendAuthorization,
    request: &BackendSelectionRequest,
) -> Result<(), BackendSelectionError> {
    validate_network(&authority.network)?;
    request
        .execution
        .ensure_current()
        .map_err(|error| selection_error(BackendRejectCode::InvalidExecution, error.to_string()))?;
    if request.execution != authority.execution || request.project_id != authority.project_id {
        return Err(selection_error(
            BackendRejectCode::AuthorizationMismatch,
            "请求与服务端任务的执行/会话/项目/授权绑定不一致",
        ));
    }
    if request.execution.cancellation.explicitly_cancelled
        || !request.execution.budget.can_consume(1)
    {
        return Err(selection_error(
            BackendRejectCode::InvalidExecution,
            "执行已取消或预算耗尽",
        ));
    }
    if request.resources.timeout_ms == 0 || request.required_tools.is_empty() {
        return Err(selection_error(
            BackendRejectCode::InvalidRequest,
            "工具与有界超时不能为空",
        ));
    }
    if request.resources.memory_mb == Some(0) || request.resources.processes == Some(0) {
        return Err(selection_error(
            BackendRejectCode::InvalidRequest,
            "资源限制不能以 0 冒充无界授权",
        ));
    }
    if request
        .required_tools
        .iter()
        .any(|tool| tool.trim().is_empty() || tool.chars().any(|ch| ch.is_control()))
    {
        return Err(selection_error(
            BackendRejectCode::InvalidRequest,
            "工具清单含空值或控制字符",
        ));
    }
    if request.execution.session_id.trim().is_empty()
        || request.execution.root_execution_id.trim().is_empty()
        || request.execution.execution_id.trim().is_empty()
        || request
            .execution
            .parent_execution_id
            .as_ref()
            .is_some_and(|id| {
                id == &request.execution.execution_id
                    || id.trim().is_empty()
                    || id.len() > 256
                    || id.chars().any(|ch| ch.is_control() || ch.is_whitespace())
            })
        || request.project_id.as_ref().is_some_and(|id| {
            id.trim().is_empty()
                || id.len() > 256
                || id.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        })
        || request
            .execution
            .workspace
            .project_root
            .as_ref()
            .is_some_and(|path| !valid_job_path(path))
    {
        return Err(selection_error(
            BackendRejectCode::InvalidExecution,
            "执行身份、证据会话或冻结项目字段无效",
        ));
    }

    validate_identity(&request.identity)?;
    // 省略 uid/gid 也不能把批准的非默认身份降级成后端默认身份；否则
    // 适配器可能以另一身份启动，而选择回执仍会声称使用了批准身份。
    if request.identity != authority.identity {
        return Err(selection_error(
            BackendRejectCode::PrivilegedIdentity,
            "请求身份与任务批准的执行身份不同",
        ));
    }

    for mount in &request.mounts {
        let raw = mount.host_path.trim();
        if raw.is_empty()
            || raw.contains('\0')
            || raw.chars().any(|ch| ch.is_control())
            || !Path::new(raw).is_absolute()
            || Path::new(raw)
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(selection_error(
                BackendRejectCode::InvalidRequest,
                format!("挂载路径必须是干净的绝对路径：{}", mount.host_path),
            ));
        }
        if is_docker_socket(raw) {
            return Err(selection_error(
                BackendRejectCode::DockerSocketMount,
                format!("拒绝挂载容器运行时 socket：{raw}"),
            ));
        }
        let Some(project) = request.execution.workspace.project_root.as_deref() else {
            return Err(selection_error(
                BackendRejectCode::ProjectScopeRequired,
                format!("挂载 {raw} 需要已绑定项目根"),
            ));
        };
        if !path_within_project(Path::new(raw), Path::new(project)) {
            return Err(selection_error(
                BackendRejectCode::OutsideProjectMount,
                format!("挂载 {raw} 位于项目根 {project} 之外"),
            ));
        }
    }
    if request.browser && !request.required_tools.contains("browser") {
        return Err(selection_error(
            BackendRejectCode::InvalidRequest,
            "browser 依赖必须与 browser 工具授权同时声明",
        ));
    }

    validate_network(&request.network)?;
    if let Err((_, detail)) = network_compatible(&authority.network, &request.network) {
        return Err(selection_error(
            BackendRejectCode::UnapprovedNetwork,
            detail,
        ));
    }

    if (request.external_effects || authority.external_effects)
        && !authority.execution.authorization.allow_external_writes
    {
        return Err(selection_error(
            BackendRejectCode::ExternalWritesNotAuthorized,
            "任务声明外部副作用，但执行授权未允许外部写",
        ));
    }

    for tool in &request.required_tools {
        if !request.execution.authorization.allows(tool) {
            return Err(selection_error(
                BackendRejectCode::ToolNotAuthorized,
                format!("工具未获任务授权：{tool}"),
            ));
        }
    }
    Ok(())
}

fn network_compatible(
    backend: &NetworkRequirement,
    requested: &NetworkRequirement,
) -> Result<(), (BackendRejectCode, String)> {
    match requested.mode {
        NetworkMode::None => Ok(()),
        NetworkMode::Loopback => match backend.mode {
            NetworkMode::None => Err((
                BackendRejectCode::NetworkUnsupported,
                "后端未声明 loopback 网络".into(),
            )),
            NetworkMode::Loopback | NetworkMode::Allowlisted | NetworkMode::Unrestricted => Ok(()),
        },
        NetworkMode::Allowlisted => match backend.mode {
            NetworkMode::Allowlisted => {
                let missing: Vec<&str> = requested
                    .hosts
                    .difference(&backend.hosts)
                    .map(String::as_str)
                    .collect();
                if missing.is_empty() {
                    Ok(())
                } else {
                    Err((
                        BackendRejectCode::NetworkHostsNotAllowed,
                        format!("后端网络清单不含：{}", missing.join(",")),
                    ))
                }
            }
            NetworkMode::Unrestricted => Ok(()),
            NetworkMode::None | NetworkMode::Loopback => Err((
                BackendRejectCode::NetworkUnsupported,
                "后端网络能力低于任务要求".into(),
            )),
        },
        NetworkMode::Unrestricted => {
            if backend.mode == NetworkMode::Unrestricted {
                Ok(())
            } else {
                Err((
                    BackendRejectCode::NetworkUnsupported,
                    "后端不允许无限制网络".into(),
                ))
            }
        }
    }
}

fn candidate_rejection(
    descriptor: &ExecutionBackendDescriptor,
    authority: &BackendAuthorization,
    request: &BackendSelectionRequest,
) -> Option<(BackendRejectCode, String)> {
    if !descriptor.readiness.is_ready() {
        return Some((
            BackendRejectCode::BackendNotReady,
            descriptor.readiness.detail(),
        ));
    }
    if request.isolation_required && !descriptor.capabilities.isolated {
        return Some((
            BackendRejectCode::IsolationRequired,
            "任务要求隔离后端；宿主执行不得作为回退".into(),
        ));
    }
    if !descriptor
        .capabilities
        .platforms
        .contains(&current_platform())
    {
        return Some((
            BackendRejectCode::PlatformUnsupported,
            format!("后端不支持平台 {platform}", platform = current_platform()),
        ));
    }
    let missing_tools: Vec<&str> = request
        .required_tools
        .difference(&descriptor.capabilities.tools)
        .map(String::as_str)
        .collect();
    if !missing_tools.is_empty() {
        return Some((
            BackendRejectCode::ToolUnsupported,
            format!("后端缺少工具：{}", missing_tools.join(",")),
        ));
    }
    let browser_required = request.browser || request.required_tools.contains("browser");
    if browser_required && descriptor.capabilities.browser != BrowserCapability::Verified {
        return Some((
            BackendRejectCode::BrowserUnverified,
            "浏览器依赖未验证，拒绝标记为就绪".into(),
        ));
    }
    if !descriptor.capabilities.network_enforced
        && request.network.mode != NetworkMode::Unrestricted
    {
        return Some((
            BackendRejectCode::NetworkUnsupported,
            "后端不能强制任务要求的网络边界".into(),
        ));
    }
    if let Err((code, detail)) =
        network_compatible(&descriptor.capabilities.network, &request.network)
    {
        return Some((code, detail));
    }
    if !request.mounts.is_empty() {
        if !descriptor.capabilities.mounts.supported {
            return Some((
                BackendRejectCode::MountsUnsupported,
                "后端不接受显式挂载".into(),
            ));
        }
        if request.mounts.iter().any(|mount| !mount.read_only)
            && !descriptor.capabilities.mounts.writable
        {
            return Some((
                BackendRejectCode::MountsUnsupported,
                "后端只允许只读挂载".into(),
            ));
        }
    }
    if authority.identity.uid.is_some() && !descriptor.capabilities.identity.uid_gid {
        return Some((
            BackendRejectCode::IdentityUnsupported,
            "后端不支持指定 uid/gid".into(),
        ));
    }
    if let Some(memory) = request.resources.memory_mb {
        match descriptor.capabilities.resources.memory_mb {
            Some(max) if memory <= max => {}
            _ => {
                return Some((
                    BackendRejectCode::ResourceLimit,
                    format!("后端不能保证内存上限 {memory}MB"),
                ));
            }
        }
    }
    if let Some(processes) = request.resources.processes {
        if descriptor
            .capabilities
            .resources
            .processes
            .is_none_or(|max| processes > max)
        {
            return Some((
                BackendRejectCode::ResourceLimit,
                "后端不能保证请求的进程数上限".into(),
            ));
        }
    }
    if request.resources.timeout_ms > descriptor.capabilities.resources.max_timeout_ms {
        return Some((
            BackendRejectCode::ResourceLimit,
            format!(
                "超时 {}ms 超过后端上限 {}ms",
                request.resources.timeout_ms, descriptor.capabilities.resources.max_timeout_ms
            ),
        ));
    }
    match request.persistence {
        PersistenceCapability::Ephemeral => {}
        PersistenceCapability::ProjectWorkspace => {
            if descriptor.capabilities.persistence == PersistenceCapability::Ephemeral {
                return Some((
                    BackendRejectCode::PersistenceUnsupported,
                    "后端只提供临时持久化，不能满足项目工作区要求".into(),
                ));
            }
        }
        PersistenceCapability::NamedVolume => {
            if descriptor.capabilities.persistence != PersistenceCapability::NamedVolume {
                return Some((
                    BackendRejectCode::PersistenceUnsupported,
                    "后端不提供命名卷持久化".into(),
                ));
            }
        }
    }
    if request.cancellation && !descriptor.capabilities.cancellation {
        return Some((
            BackendRejectCode::CancellationUnsupported,
            "后端不支持有界取消".into(),
        ));
    }
    None
}

impl ExecutionBackendRegistry {
    /// 能力/授权交集选择。每个候选的失败原因都保留；选择只影响顺序，不豁免检查。
    pub fn select(
        &self,
        authority: &BackendAuthorization,
        request: &BackendSelectionRequest,
    ) -> Result<BackendSelection, BackendSelectionError> {
        validate_request(authority, request)?;

        let mut order: Vec<String> = Vec::new();
        for id in &request.preferred {
            if self.backends.contains_key(id) && !order.contains(id) {
                order.push(id.clone());
            }
        }
        let default_order: &[&str] = if request.isolation_required {
            &["bubblewrap", "container", "remote", "local-managed"]
        } else {
            &["local-managed", "bubblewrap", "container", "remote"]
        };
        for id in default_order {
            if self.backends.contains_key(*id) && !order.iter().any(|seen| seen == id) {
                order.push((*id).to_string());
            }
        }
        for id in self.backends.keys() {
            if !order.iter().any(|seen| seen == id) {
                order.push(id.clone());
            }
        }

        let mut rejected = Vec::new();
        if let Some(required) = request.required_backend.as_deref() {
            if !self.backends.contains_key(required) {
                rejected.push(RejectedBackend {
                    backend_id: required.to_owned(),
                    code: BackendRejectCode::BackendNotReady,
                    detail: "明确指定的后端未注册；不改用其他后端".into(),
                });
            }
        }
        let mut chosen: Option<ExecutionBackendDescriptor> = None;
        for id in order {
            if request
                .required_backend
                .as_ref()
                .is_some_and(|required| required != &id)
            {
                continue;
            }
            let Some(descriptor) = self.backends.get(&id) else {
                continue;
            };
            if let Some(binding) = self.bindings.get(&id) {
                if binding.check_original().is_err() {
                    rejected.push(RejectedBackend {
                        backend_id: id,
                        code: BackendRejectCode::BackendNotReady,
                        detail: "原宿主后端登记已失效；缓存的Ready声明不授予新执行权".into(),
                    });
                    continue;
                }
            }
            match candidate_rejection(descriptor, authority, request) {
                Some((code, detail)) => rejected.push(RejectedBackend {
                    backend_id: id,
                    code,
                    detail,
                }),
                None => {
                    if chosen.is_none() {
                        chosen = Some(descriptor.clone());
                    }
                }
            }
        }

        let Some(backend) = chosen else {
            return Err(BackendSelectionError {
                code: BackendRejectCode::NoReadyBackend,
                detail: if request.isolation_required {
                    "没有就绪且满足约束的隔离后端；拒绝回落到宿主执行".into()
                } else {
                    "没有满足任务约束的执行后端".into()
                },
                rejected,
            });
        };
        // 后续候选的独立核验亦可能撤销先前候选；不能发布循环中较早冻结的Ready。
        if self
            .bindings
            .get(&backend.id)
            .is_some_and(|binding| binding.check_original().is_err())
        {
            rejected.push(RejectedBackend {
                backend_id: backend.id.clone(),
                code: BackendRejectCode::BackendNotReady,
                detail: "其他候选核验期间原所选后端登记失效；不自动换代或重新选择".into(),
            });
            return Err(BackendSelectionError {
                code: BackendRejectCode::NoReadyBackend,
                detail: "原所选后端登记在最终发布前失效，未签发启动描述".into(),
                rejected,
            });
        }
        Ok(BackendSelection {
            schema_version: EXEC_BACKEND_SCHEMA_VERSION,
            backend,
            binding: BackendExecutionBinding {
                root_execution_id: request.execution.root_execution_id.clone(),
                execution_id: request.execution.execution_id.clone(),
                session_id: request.execution.session_id.clone(),
                project_id: request.project_id.clone(),
            },
            network: request.network.clone(),
            mounts: request.mounts.clone(),
            identity: authority.identity.clone(),
            resources: request.resources.clone(),
            browser: request.browser || request.required_tools.contains("browser"),
            isolation_required: request.isolation_required,
            rejected,
        })
    }
}

/// 严格沙箱 + 配置要求 bwrap 但探测不到时，必须拒绝宿主回退。
/// 独立成纯函数便于测试策略本身，不依赖 CI 是否安装 bwrap。
pub fn strict_isolation_refusal(
    strict: bool,
    use_bwrap: bool,
    bwrap_ready: bool,
) -> Option<&'static str> {
    if strict && use_bwrap && !bwrap_ready {
        Some("严格沙箱模式要求隔离后端，但 bwrap 不可用；拒绝静默回落到宿主执行")
    } else {
        None
    }
}

// ---------------------------------------------------------------- 生命周期

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JobOperation {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JobState {
    Starting,
    Running,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
    /// 远端断连/回收失败等无法确认的终态；必须人工/查询核验，禁止自动重放。
    Unknown,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::TimedOut | Self::Cancelled | Self::Unknown
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobEndReason {
    Completed,
    ExitFailure,
    DeadlineExceeded,
    CancelRequested,
    CancelFailed,
    BackendDisconnected,
    ReapFailed,
    StartFailed,
    ProtocolMismatch,
    InvalidEvidence,
    PersistenceUnconfirmed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSpec {
    pub execution: ExecutionContext,
    pub project_id: Option<String>,
    pub backend_id: String,
    pub operation: JobOperation,
    /// 真实工具调用/任务动作 ID；同执行内重复提交只查询原作业，不再次启动。
    pub operation_id: String,
    /// 启动参数（由具体启动器解释；监督器不拼接 shell）。
    pub command: Vec<String>,
    pub timeout_ms: u64,
    /// 期望/已知产物引用（绝对路径或后端内引用；终态时与回执合并）。
    pub artifacts: Vec<String>,
    /// 已脱敏的作业摘要，用于审计与快照。
    pub summary: String,
}

/// 已经走完可信授权与后端选择的启动描述；私有字段防止调用者跳过选择直接启动。
#[derive(Debug, Clone)]
pub struct PreparedJob {
    spec: JobSpec,
    selection: BackendSelection,
    authority: BackendAuthorization,
    request: BackendSelectionRequest,
    /// 宿主启动入口冻结的原会话/证据会话身份；普通steering和展示字段不在此摘要内。
    source_binding: Option<String>,
    /// 当前Core独立宿主登记，不从descriptor/JSON重建，续登记不刷新旧准备凭据。
    host_binding: Option<Arc<BackendHostBinding>>,
}

impl PreparedJob {
    pub fn spec(&self) -> &JobSpec {
        &self.spec
    }
    pub fn selection(&self) -> &BackendSelection {
        &self.selection
    }
}

impl ExecutionBackendRegistry {
    pub fn prepare_job(
        &self,
        authority: &BackendAuthorization,
        request: &BackendSelectionRequest,
        spec: JobSpec,
    ) -> Result<PreparedJob, BackendSelectionError> {
        let selection = self.select(authority, request)?;
        if spec.execution != authority.execution
            || spec.project_id != authority.project_id
            || spec.backend_id != selection.backend.id
        {
            return Err(selection_error(
                BackendRejectCode::AuthorizationMismatch,
                "启动描述与已选择的任务/后端不一致",
            ));
        }
        if !valid_backend_id(&spec.operation_id)
            || !request.required_tools.contains("terminal")
            || spec.command.is_empty()
            || spec.command[0].is_empty()
            || spec.command.iter().any(|arg| arg.contains('\0'))
            || spec.command.iter().map(String::len).sum::<usize>() > 65_536
            || spec.timeout_ms == 0
            || spec.timeout_ms > request.resources.timeout_ms
        {
            return Err(selection_error(
                BackendRejectCode::InvalidRequest,
                "命令启动必须有 terminal 授权、有效 argv 及任务范围内的超时",
            ));
        }
        let host_binding = self.bindings.get(&selection.backend.id).cloned();
        Ok(PreparedJob {
            spec,
            selection,
            authority: authority.clone(),
            request: request.clone(),
            source_binding: None,
            host_binding,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JobEvidence {
    pub backend_id: String,
    pub root_execution_id: String,
    pub execution_id: String,
    pub evidence_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_execution_id: Option<String>,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub logs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JobSnapshot {
    pub schema_version: u16,
    pub job_id: String,
    pub operation_id: String,
    pub state: JobState,
    pub operation: JobOperation,
    pub started_at_ms: u64,
    pub deadline_ms: u64,
    pub cancel_requested: bool,
    /// 每次都从 1 开始；监督器从不自动重放，超时/断连后仍为 1。
    pub attempts: u32,
    pub reaped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<JobEndReason>,
    pub evidence: JobEvidence,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recoverable_action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendJobHandle {
    pub job_id: String,
    pub backend_id: String,
    /// 启动器私有引用（容器 id / 远端作业号）；不向用户暴露为可猜测句柄。
    pub reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum BackendJobPoll {
    Running,
    Exited {
        code: i32,
        artifacts: Vec<String>,
        logs: Vec<String>,
    },
    Disconnected {
        detail: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobOutcome {
    /// 回收成功不等于命令成功；没有可核验退出码时保持 None/unknown。
    pub code: Option<i32>,
    pub artifacts: Vec<String>,
    pub logs: Vec<String>,
}

/// 真实后端适配器实现：容器运行时、远端工作者或本机受管进程。
/// 方法不得阻塞线程；启动使用 job_id 作幂等键，future 被丢弃后仍须允许按此键取消/查询。
#[async_trait::async_trait]
pub trait BackendLauncher: Send + Sync {
    fn backend_id(&self) -> &str;
    async fn start(&self, job: &PreparedJob, job_id: &str) -> Result<BackendJobHandle, String>;
    async fn poll(&self, handle: &BackendJobHandle) -> BackendJobPoll;
    /// Ok means independently confirmed stopped, not merely request accepted.
    async fn cancel(&self, handle: &BackendJobHandle) -> Result<(), String>;
    async fn reap(&self, handle: &BackendJobHandle) -> Result<JobOutcome, String>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobStartError {
    pub code: String,
    pub backend_id: String,
    pub job_id: Option<String>,
    pub detail: String,
    pub recoverable_action: String,
}

impl fmt::Display for JobStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for JobStartError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobLifecycleError {
    pub code: String,
    pub detail: String,
}

impl fmt::Display for JobLifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for JobLifecycleError {}

struct JobRecord {
    snapshot: JobSnapshot,
    /// Only evidence already safely published may survive a later authority/
    /// deadline failure; new artifacts cannot leak through a slow fsync.
    confirmed_evidence: JobEvidence,
    confirmed_summary: String,
    /// A timely, durably delivered exit is historical fact. Later cleanup
    /// cannot turn that known exit into a newly late result.
    confirmed_terminal: bool,
    handle: BackendJobHandle,
    cancellation_id: String,
    deadline: tokio::time::Instant,
    finished: Arc<tokio::sync::Notify>,
    launch_started: bool,
    prepared: PreparedJob,
    caller: Option<crate::model_routing::ModelCaller>,
    fingerprint: String,
}

/// Invalidation/preparation notice, never a provisional terminal result. A
/// synchronous observer may block or fail, so it must not receive new evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobChangeNotice {
    pub schema_version: u16,
    pub job_id: String,
    pub operation_id: String,
    pub backend_id: String,
    pub root_execution_id: String,
    pub execution_id: String,
    pub parent_execution_id: Option<String>,
    pub session_id: String,
    pub evidence_session_id: String,
    pub project_id: Option<String>,
    pub publication_prepared: bool,
    pub response_delivered: bool,
}

impl JobChangeNotice {
    fn prepared(snapshot: &JobSnapshot) -> Self {
        Self {
            schema_version: EXEC_BACKEND_SCHEMA_VERSION,
            job_id: snapshot.job_id.clone(),
            operation_id: snapshot.operation_id.clone(),
            backend_id: snapshot.evidence.backend_id.clone(),
            root_execution_id: snapshot.evidence.root_execution_id.clone(),
            execution_id: snapshot.evidence.execution_id.clone(),
            parent_execution_id: snapshot.evidence.parent_execution_id.clone(),
            session_id: snapshot.evidence.session_id.clone(),
            evidence_session_id: snapshot.evidence.evidence_session_id.clone(),
            project_id: snapshot.evidence.project_id.clone(),
            publication_prepared: true,
            response_delivered: false,
        }
    }
}

type JobObserver = Arc<dyn Fn(&JobSnapshot) + Send + Sync>;
type JobPublicationObserver = Arc<dyn Fn(&JobChangeNotice) -> Result<(), String> + Send + Sync>;

struct CoreJobHost {
    core: std::sync::Weak<crate::Core>,
    tools: std::sync::Weak<crate::tools::ToolGateway>,
    registration: Option<Arc<BackendHostBinding>>,
}

impl CoreJobHost {
    fn registration_current(&self, core: &crate::Core, prepared: &PreparedJob) -> bool {
        matches!((&self.registration, &prepared.host_binding), (Some(original), Some(prepared_binding))
            if Arc::ptr_eq(original, prepared_binding) && original.check(core).is_ok()
                && prepared_binding.descriptor() == &prepared.selection.backend)
    }

    fn source_binding(&self, prepared: &PreparedJob) -> Result<String, String> {
        let core = self.core.upgrade().ok_or("后端执行宿主已退出")?;
        let execution = &prepared.spec.execution;
        let mut sessions = Vec::new();
        for id in [&execution.session_id, &execution.evidence_session_id] {
            if sessions
                .iter()
                .any(|session: &crate::types::Session| &session.id == id)
            {
                continue;
            }
            core.store
                .require_active_media_source(id)
                .map_err(|_| "后端原会话或证据来源已退役")?;
            let session = core
                .store
                .get_session(id)
                .map_err(|_| "后端原会话绑定不可完整读取")?
                .ok_or("后端原会话已删除")?;
            if session.id != *id
                || session.archived_at.is_some()
                || session.collaboration_id.is_some()
                || session.workspace.is_none()
                || session.workspace != execution.workspace.project_root
            {
                return Err("后端原会话或证据来源已归档、改绑或不属于冻结项目".into());
            }
            if let Some(root) = sessions.first() {
                if session.parent_session.as_deref() != Some(root.id.as_str())
                    || session.parent_upto.is_some()
                    || session.group_id != root.group_id
                    || session.group_type != root.group_type
                {
                    return Err(
                        "后端证据会话不再属于原执行的直接私域，不借fork或其他组转移证据".into(),
                    );
                }
            } else if session.parent_session.is_some() && session.parent_upto.is_none() {
                return Err("成员证据会话不能冒充后端根会话".into());
            }
            sessions.push(session);
        }
        ledger::BackendJobLedger::source_digest(&core.store, &sessions)
            .map_err(|_| "后端原会话缺当前耐久来源代际".into())
    }

    fn still_current(
        &self,
        prepared: &PreparedJob,
        caller: Option<&crate::model_routing::ModelCaller>,
    ) -> bool {
        let (Some(core), Some(tools)) = (self.core.upgrade(), self.tools.upgrade()) else {
            return false;
        };
        if !Arc::ptr_eq(&core.orchestrator().tools, &tools) {
            return false;
        }
        if !self.registration_current(&core, prepared) {
            return false;
        }
        if prepared.source_binding.as_ref().is_none_or(|frozen| {
            !self
                .source_binding(prepared)
                .is_ok_and(|current| &current == frozen)
        }) {
            return false;
        }
        let execution = &prepared.spec.execution;
        let Some(caller) = caller else {
            return false;
        };
        let Some(session) = core.store.get_session(&execution.session_id).ok().flatten() else {
            return false;
        };
        if session.workspace.is_none()
            || session.workspace != execution.workspace.project_root
            || session.collaboration_id.is_some()
            || (session.parent_session.is_some() && session.parent_upto.is_none())
            || (caller.session_id != execution.session_id
                && caller.session_id != execution.evidence_session_id)
            || crate::plan::is_plan_mode(&execution.session_id)
            || validate_request(&prepared.authority, &prepared.request).is_err()
        {
            return false;
        }
        // Read the frozen original target, never the mutable sidebar default.
        let registry = core.registry();
        let definition = if let Some(single) = session.group_id.strip_prefix("single:") {
            if single != caller.agent_id.as_str() {
                return false;
            }
            registry.single(single)
        } else {
            registry
                .agents_in_group(&session.group_id)
                .into_iter()
                .find(|definition| definition.identifier == caller.agent_id)
        };
        let Some(definition) = definition else {
            return false;
        };
        let group = if session.group_id.starts_with("single:") {
            None
        } else {
            registry.group_meta(&session.group_id)
        };
        if !session.group_id.starts_with("single:") && group.is_none() {
            return false;
        }
        let scope = tools.session_scope_of(&execution.session_id);
        let current =
            crate::tools::ToolGateway::scoped_runtime_allowlist(&definition, group.as_ref(), scope);
        let frozen = crate::tools::ToolGateway::scoped_runtime_allowlist(
            &definition,
            session.group_snapshot.as_ref().or(group.as_ref()),
            scope,
        );
        if prepared.request.required_tools.iter().any(|name| {
            !current.iter().any(|tool| tool.key() == name.as_str())
                || !frozen.iter().any(|tool| tool.key() == name.as_str())
        }) {
            return false;
        }
        if core.execution_backends().get(&prepared.spec.backend_id)
            != Some(&prepared.selection.backend)
        {
            return false;
        }
        tools
            .context_governance_root(&execution.session_id)
            .is_some_and(|(root, id)| {
                id == execution.root_execution_id && !crate::round_trace::is_cancelled(&root)
            })
            && self.registration_current(&core, prepared)
    }

    fn authorize(
        &self,
        prepared: &PreparedJob,
        consume: bool,
    ) -> Result<Option<tokio::sync::watch::Receiver<bool>>, String> {
        let core = self.core.upgrade().ok_or("后端执行宿主已退出")?;
        let tools = self.tools.upgrade().ok_or("工具宿主已退出")?;
        if !Arc::ptr_eq(&core.orchestrator().tools, &tools) {
            return Err("工具宿主已重建，旧后端请求失效".into());
        }
        if !self.registration_current(&core, prepared) {
            return Err(
                "后端缺少当前宿主独立验证登记，或不是原适配器/准备代际；不从自报Ready补签".into(),
            );
        }
        if prepared.source_binding.as_ref().is_none_or(|frozen| {
            !self
                .source_binding(prepared)
                .is_ok_and(|current| &current == frozen)
        }) {
            return Err("后端原会话/证据会话绑定已变化；不沿用旧授权或换对象".into());
        }
        let execution = &prepared.spec.execution;
        let session = core
            .store
            .get_session(&execution.session_id)
            .map_err(|_| "原会话读取失败")?
            .ok_or("原会话不存在")?;
        if session.workspace.is_none()
            || session.workspace != execution.workspace.project_root
            || session.collaboration_id.is_some()
            || (session.parent_session.is_some() && session.parent_upto.is_none())
        {
            return Err("后端请求不属于冻结项目的普通原会话".into());
        }
        let caller = crate::model_routing::caller().ok_or("缺少宿主工具调用身份")?;
        if caller.session_id != execution.session_id
            && caller.session_id != execution.evidence_session_id
        {
            return Err("后端执行与当前工具调用会话不匹配".into());
        }
        let allowlist = tools
            .invocation_allowlist(&caller.agent_id, &caller.session_id)
            .ok_or("当前调用无有效工具面")?;
        if prepared
            .request
            .required_tools
            .iter()
            .any(|name| !allowlist.iter().any(|tool| tool.key() == name.as_str()))
            || !tools.session_scope_of(&execution.session_id).allows_tools()
            || crate::plan::is_plan_mode(&execution.session_id)
        {
            return Err("后端能力不在当前授权交集内，或仍处于只读计划模式".into());
        }
        let current = core.execution_backends();
        if current.get(&prepared.spec.backend_id) != Some(&prepared.selection.backend)
            || !prepared.selection.backend.ready()
        {
            return Err("后端运行适配器未由当前宿主注册验证；禁止使用自报就绪或宿主回退".into());
        }
        let (root, actual_execution) = tools
            .context_governance_root(&execution.session_id)
            .ok_or("原执行轮次不存在")?;
        if actual_execution != execution.root_execution_id
            || crate::round_trace::is_cancelled(&root)
        {
            return Err("原执行已停止、结束或换轮；旧授权不能用于新根".into());
        }
        let cancellation =
            crate::round_trace::subscribe_cancel(&root).ok_or("缺少原轮次取消宿主")?;
        if *cancellation.borrow() {
            return Err("原轮次已请求停止".into());
        }
        if consume {
            tools.consume_execution_budget(execution)?;
        }
        if !self.registration_current(&core, prepared) {
            return Err("预算/授权等待期间原宿主后端登记失效；不启动或重签新代际".into());
        }
        Ok(Some(cancellation))
    }
}

struct SupervisorInner {
    launcher: Arc<dyn BackendLauncher>,
    jobs: std::sync::Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<JobRecord>>>>,
    admissions: std::sync::Mutex<BTreeMap<(String, String), String>>,
    start_timeout: Duration,
    control_timeout: Duration,
    observer: Option<JobObserver>,
    publication_observer: Option<JobPublicationObserver>,
    ledger: Option<Arc<ledger::BackendJobLedger>>,
    host: Option<CoreJobHost>,
}

impl Drop for SupervisorInner {
    fn drop(&mut self) {
        if let Some(ledger) = &self.ledger {
            for id in self
                .jobs
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .keys()
            {
                ledger.abandon(id);
            }
        }
    }
}

struct JobPublicationGuard {
    ledger: Option<Arc<ledger::BackendJobLedger>>,
    job: String,
    settled: bool,
}

impl JobPublicationGuard {
    fn new(ledger: Option<Arc<ledger::BackendJobLedger>>, job: &str) -> Self {
        Self {
            ledger,
            job: job.to_owned(),
            settled: false,
        }
    }
}

impl Drop for JobPublicationGuard {
    fn drop(&mut self) {
        if !self.settled {
            if let Some(ledger) = &self.ledger {
                ledger.abandon(&self.job);
            }
        }
    }
}

#[derive(Clone)]
pub struct ExecJobSupervisor {
    inner: Arc<SupervisorInner>,
}

impl ExecJobSupervisor {
    pub fn new(launcher: Arc<dyn BackendLauncher>) -> Self {
        Self::with_timeouts(launcher, Duration::from_secs(5), Duration::from_secs(3))
    }

    pub fn with_timeouts(
        launcher: Arc<dyn BackendLauncher>,
        start: Duration,
        control: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(SupervisorInner {
                launcher,
                jobs: std::sync::Mutex::new(BTreeMap::new()),
                admissions: std::sync::Mutex::new(BTreeMap::new()),
                start_timeout: start.max(Duration::from_millis(1)),
                control_timeout: control.max(Duration::from_millis(1)),
                observer: None,
                publication_observer: None,
                ledger: None,
                host: None,
            }),
        }
    }

    pub fn with_observer(mut self, observer: JobObserver) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("应在共享监督器前设置观察者")
            .observer = Some(observer);
        self
    }

    pub fn with_publication_observer(mut self, observer: JobPublicationObserver) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("应在共享监督器前设置发布观察者")
            .publication_observer = Some(observer);
        self
    }

    pub(crate) fn with_ledger(mut self, ledger: Arc<ledger::BackendJobLedger>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("共享监督器前绑定耐久账本")
            .ledger = Some(ledger);
        self
    }

    fn with_host(mut self, core: &Arc<crate::Core>) -> Self {
        let registration = core
            .registered_backend_bindings()
            .into_iter()
            .find(|binding| {
                binding.matches_launcher(&self.inner.launcher) && binding.check(core).is_ok()
            });
        Arc::get_mut(&mut self.inner)
            .expect("共享监督器前绑定宿主")
            .host = Some(CoreJobHost {
            core: Arc::downgrade(core),
            tools: Arc::downgrade(&core.orchestrator().tools),
            registration,
        });
        self
    }

    fn record(
        &self,
        job_id: &str,
    ) -> Result<Arc<tokio::sync::Mutex<JobRecord>>, JobLifecycleError> {
        self.inner
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(job_id)
            .cloned()
            .ok_or_else(|| JobLifecycleError {
                code: "job_not_found".into(),
                detail: "作业不存在或不属于此监督器".into(),
            })
    }

    fn suppress_late_result(&self, record: &mut JobRecord) -> bool {
        if !record.launch_started
            || !matches!(
                record.snapshot.state,
                JobState::Running | JobState::Succeeded | JobState::Failed
            )
        {
            return false;
        }
        let authorized = self
            .inner
            .host
            .as_ref()
            .is_none_or(|host| host.still_current(&record.prepared, record.caller.as_ref()));
        // Host reads/locks consume time too. Check the clock after them.
        let expired = tokio::time::Instant::now() >= record.deadline;
        if !authorized || expired {
            if record.confirmed_terminal {
                let changed = record.snapshot.evidence != record.confirmed_evidence
                    || record.snapshot.summary != record.confirmed_summary;
                record.snapshot.evidence = record.confirmed_evidence.clone();
                record.snapshot.summary = record.confirmed_summary.clone();
                return changed;
            }
            record.snapshot.evidence = record.confirmed_evidence.clone();
            record.snapshot.summary = record.confirmed_summary.clone();
            mark_unknown(
                &mut record.snapshot,
                if expired {
                    JobEndReason::DeadlineExceeded
                } else {
                    JobEndReason::CancelRequested
                },
                "后端结果发布前原截止或宿主授权变化；保留既有证据，不交付新产物或迟到成功",
            );
            record.snapshot.cancel_requested = true;
            return true;
        }
        false
    }

    fn refresh_publication_barrier(&self, record: &mut JobRecord) {
        // A dropped poll/start/reap future may have updated the durable guard
        // without owning this async record lock. Never return a cached terminal
        // success ahead of that newer persistence/Drop barrier.
        let Some(ledger) = &self.inner.ledger else {
            return;
        };
        let durable = match ledger.snapshot(&record.snapshot.job_id) {
            Ok(Some(durable)) => durable,
            Ok(None) | Err(_) => {
                record.snapshot.evidence = record.confirmed_evidence.clone();
                record.snapshot.summary = record.confirmed_summary.clone();
                mark_unknown(
                    &mut record.snapshot,
                    JobEndReason::PersistenceUnconfirmed,
                    "原耐久账本或owner不可核验；不返回内存缓存成功",
                );
                record.snapshot.cancel_requested = true;
                record.confirmed_terminal = false;
                return;
            }
        };
        if durable.state == JobState::Unknown
            && durable.end_reason == Some(JobEndReason::PersistenceUnconfirmed)
        {
            record.snapshot.state = JobState::Unknown;
            record.snapshot.end_reason = durable.end_reason;
            record.snapshot.error = durable.error;
            record.snapshot.recoverable_action = durable.recoverable_action;
            record.snapshot.cancel_requested = true;
            record.snapshot.evidence = record.confirmed_evidence.clone();
            record.snapshot.summary = record.confirmed_summary.clone();
            record.confirmed_terminal = false;
        }
    }

    fn observe(&self, record: &mut JobRecord) {
        self.refresh_publication_barrier(record);
        self.suppress_late_result(record);
        // Lists retain the prior committed view while synchronous projection,
        // final fsync and authority/deadline checks are still in progress.
        let mut view = match &self.inner.ledger {
            Some(ledger) => match ledger.publication_view(&record.snapshot.job_id) {
                Ok(view) => Some(view),
                Err(error) => {
                    record.snapshot.evidence = record.confirmed_evidence.clone();
                    record.snapshot.summary = record.confirmed_summary.clone();
                    mark_unknown(
                        &mut record.snapshot,
                        JobEndReason::PersistenceUnconfirmed,
                        &error,
                    );
                    record.snapshot.cancel_requested = true;
                    record.confirmed_terminal = false;
                    return;
                }
            },
            None => None,
        };
        let mut committed = true;
        if let Some(observer) = &self.inner.observer {
            // Preserve the old callback signature without handing a blocking
            // consumer provisional success/evidence. It now receives an
            // explicit unconfirmed invalidation; query the original job.
            let mut invalidation = record.snapshot.clone();
            invalidation.state = JobState::Unknown;
            invalidation.reaped = false;
            invalidation.end_reason = None;
            invalidation.evidence.artifacts.clear();
            invalidation.evidence.logs.clear();
            invalidation.summary.clear();
            invalidation.error = Some("publication_prepared_not_delivered".into());
            invalidation.recoverable_action =
                Some("只读查询原作业；此通知不是成功、完成或重试授权".into());
            observer(&invalidation);
        }
        if let Some(observer) = &self.inner.publication_observer {
            if let Err(error) = observer(&JobChangeNotice::prepared(&record.snapshot)) {
                committed = false;
                record.snapshot.evidence = record.confirmed_evidence.clone();
                record.snapshot.summary = record.confirmed_summary.clone();
                mark_unknown(
                    &mut record.snapshot,
                    JobEndReason::PersistenceUnconfirmed,
                    &error,
                );
                record.snapshot.cancel_requested = true;
            }
        }
        // An observer never sees candidate success/logs/artifacts; recheck its
        // synchronous work before making that candidate the durable snapshot.
        self.refresh_publication_barrier(record);
        self.suppress_late_result(record);
        if let Some(ledger) = &self.inner.ledger {
            if let Err(error) = ledger.publish(&record.snapshot) {
                committed = false;
                record.snapshot.evidence = record.confirmed_evidence.clone();
                record.snapshot.summary = record.confirmed_summary.clone();
                mark_unknown(
                    &mut record.snapshot,
                    JobEndReason::PersistenceUnconfirmed,
                    &error,
                );
                record.snapshot.cancel_requested = true;
            }
        }
        // A valid receipt before storage is not permission to publish success
        // after that storage wait. Broadcast only the rechecked final state.
        if self.suppress_late_result(record) {
            if let Some(ledger) = &self.inner.ledger {
                if let Err(error) = ledger.publish(&record.snapshot) {
                    committed = false;
                    mark_unknown(
                        &mut record.snapshot,
                        JobEndReason::PersistenceUnconfirmed,
                        &error,
                    );
                }
            }
        }
        if committed {
            if let Some(view) = &mut view {
                if let Err(error) = view.confirm(&record.snapshot) {
                    committed = false;
                    record.snapshot.evidence = record.confirmed_evidence.clone();
                    record.snapshot.summary = record.confirmed_summary.clone();
                    mark_unknown(
                        &mut record.snapshot,
                        JobEndReason::PersistenceUnconfirmed,
                        &error,
                    );
                    record.snapshot.cancel_requested = true;
                }
            }
        }
        if committed && self.suppress_late_result(record) {
            if let Some(ledger) = &self.inner.ledger {
                if let Err(error) = ledger.publish(&record.snapshot) {
                    committed = false;
                    mark_unknown(
                        &mut record.snapshot,
                        JobEndReason::PersistenceUnconfirmed,
                        &error,
                    );
                }
            }
        }
        if committed {
            record.confirmed_evidence = record.snapshot.evidence.clone();
            record.confirmed_summary = record.snapshot.summary.clone();
        }
        record.confirmed_terminal = committed
            && matches!(
                record.snapshot.state,
                JobState::Succeeded | JobState::Failed
            );
        if record.snapshot.reaped {
            record.finished.notify_one();
        }
    }

    pub async fn start(&self, mut prepared: PreparedJob) -> Result<JobSnapshot, JobStartError> {
        // Includes authorization, lock waiting and durable admission time.
        let started = now_ms();
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(prepared.spec.timeout_ms);
        if prepared.host_binding.is_some() && self.inner.host.is_none() {
            return Err(JobStartError {
                code: "forbidden".into(),
                backend_id: prepared.spec.backend_id.clone(),
                job_id: None,
                detail:
                    "当前宿主登记的启动描述只能交回同一Core监督器，不能移到无宿主监督器绕过原权限"
                        .into(),
                recoverable_action: "由原宿主原调用入口执行；不重签、回退或重放".into(),
            });
        }
        if let Some(host) = &self.inner.host {
            let binding = host
                .source_binding(&prepared)
                .map_err(|detail| JobStartError {
                    code: "forbidden".into(),
                    backend_id: prepared.spec.backend_id.clone(),
                    job_id: None,
                    detail,
                    recoverable_action: "核对活动原会话及证据会话的冻结项目；不回退其他对象".into(),
                })?;
            if prepared
                .source_binding
                .as_ref()
                .is_some_and(|frozen| frozen != &binding)
            {
                return Err(JobStartError {
                    code: "forbidden".into(),
                    backend_id: prepared.spec.backend_id.clone(),
                    job_id: None,
                    detail: "旧启动描述的原会话/证据绑定已失效，不能重新签给新对象".into(),
                    recoverable_action: "只读核验原作业；不重放旧启动描述".into(),
                });
            }
            prepared.source_binding = Some(binding);
        }
        let spec = &prepared.spec;
        let caller = crate::model_routing::caller();
        // 选择后路径或批准上下文可能失效，在产生副作用前再次核验。
        if let Err(error) = validate_request(&prepared.authority, &prepared.request) {
            return Err(JobStartError {
                code: error.code.as_str().into(),
                backend_id: spec.backend_id.clone(),
                job_id: None,
                detail: error.detail,
                recoverable_action: "重新核对任务授权与项目边界".into(),
            });
        }
        if self.inner.launcher.backend_id() != spec.backend_id {
            return Err(JobStartError {
                code: "backend_mismatch".into(),
                backend_id: spec.backend_id.clone(),
                job_id: None,
                detail: "运行适配器与明确选择的后端不一致".into(),
                recoverable_action: "注册对应后端，不能用宿主适配器替代".into(),
            });
        }
        let cancellation = if let Some(host) = &self.inner.host {
            host.authorize(&prepared, false)
                .map_err(|detail| JobStartError {
                    code: "forbidden".into(),
                    backend_id: spec.backend_id.clone(),
                    job_id: None,
                    detail,
                    recoverable_action: "从原会话重新核对当前工具、项目和后端授权；不回退".into(),
                })?
        } else {
            None
        };
        let fingerprint =
            prepared_fingerprint(&prepared, caller.as_ref()).map_err(|detail| JobStartError {
                code: "invalid_request".into(),
                backend_id: spec.backend_id.clone(),
                job_id: None,
                detail,
                recoverable_action: "启动摘要无法编码，未创建作业".into(),
            })?;
        let job_id = format!("job-{}", new_id());
        let snapshot = JobSnapshot {
            schema_version: EXEC_BACKEND_SCHEMA_VERSION,
            job_id: job_id.clone(),
            operation_id: spec.operation_id.clone(),
            state: JobState::Starting,
            operation: spec.operation,
            started_at_ms: started,
            deadline_ms: started.saturating_add(spec.timeout_ms),
            cancel_requested: false,
            attempts: 1,
            reaped: false,
            end_reason: None,
            evidence: JobEvidence {
                backend_id: spec.backend_id.clone(),
                root_execution_id: spec.execution.root_execution_id.clone(),
                execution_id: spec.execution.execution_id.clone(),
                evidence_session_id: spec.execution.evidence_session_id.clone(),
                parent_execution_id: spec.execution.parent_execution_id.clone(),
                session_id: spec.execution.session_id.clone(),
                project_id: spec.project_id.clone(),
                project_root: spec.execution.workspace.project_root.clone(),
                // 期望文件名不是产物证据；仅在真实回执后登记。
                artifacts: Vec::new(),
                logs: Vec::new(),
            },
            summary: crate::tools::redact_str(&spec.summary)
                .chars()
                .take(1000)
                .collect(),
            error: None,
            recoverable_action: None,
        };
        // Reserve durably before either starting a backend or exposing an
        // in-memory job. A second supervisor shares the exact idempotency key.
        if let Some(ledger) = &self.inner.ledger {
            let admission = match prepared.source_binding.as_deref() {
                Some(binding) => ledger.admit_bound(&snapshot, &fingerprint, binding),
                None => ledger.admit(&snapshot, &fingerprint),
            };
            match admission {
                Ok(Some(previous)) => return Ok(previous),
                Ok(None) => {}
                Err(detail) => {
                    return Err(JobStartError {
                        code: if detail.starts_with("idempotency_conflict:") {
                            "idempotency_conflict"
                        } else if detail.starts_with("backend_limit_exceeded:") {
                            "backend_limit_exceeded"
                        } else if detail.starts_with("invalid_request:") {
                            "invalid_request"
                        } else if detail.starts_with("backend_source_unavailable:") {
                            "backend_source_unavailable"
                        } else if detail.starts_with("backend_source_unverified:") {
                            "backend_source_unverified"
                        } else {
                            "backend_commit_unconfirmed"
                        }
                        .into(),
                        backend_id: spec.backend_id.clone(),
                        job_id: (!detail.starts_with("invalid_request:")
                            && !detail.starts_with("backend_source_unavailable:")
                            && !detail.starts_with("backend_source_unverified:")
                            && !detail.starts_with("backend_limit_exceeded:"))
                        .then_some(job_id),
                        detail,
                        recoverable_action: "只读核验原作业与账本；禁止自动重发或换宿主".into(),
                    })
                }
            }
        }
        let mut publication = JobPublicationGuard::new(self.inner.ledger.clone(), &job_id);
        let finished = Arc::new(tokio::sync::Notify::new());
        let record = Arc::new(tokio::sync::Mutex::new(JobRecord {
            confirmed_evidence: snapshot.evidence.clone(),
            confirmed_summary: snapshot.summary.clone(),
            confirmed_terminal: false,
            snapshot,
            handle: BackendJobHandle {
                job_id: job_id.clone(),
                backend_id: spec.backend_id.clone(),
                reference: job_id.clone(),
            },
            cancellation_id: spec.execution.cancellation.token_id.clone(),
            deadline,
            finished: finished.clone(),
            launch_started: false,
            prepared: prepared.clone(),
            caller: caller.clone(),
            fingerprint: fingerprint.clone(),
        }));
        let previous = {
            let mut admissions = self
                .inner
                .admissions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let key = (
                spec.execution.execution_id.clone(),
                spec.operation_id.clone(),
            );
            if let Some(previous) = admissions.get(&key) {
                Some(previous.clone())
            } else {
                admissions.insert(key, job_id.clone());
                self.inner
                    .jobs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(job_id.clone(), record.clone());
                None
            }
        };
        if let Some(previous) = previous {
            let existing = self.record(&previous).expect("admission 与记录同时建立");
            let mut existing = existing.lock().await;
            self.refresh_publication_barrier(&mut existing);
            if existing.fingerprint != fingerprint {
                return Err(JobStartError {
                    code: "idempotency_conflict".into(),
                    backend_id: spec.backend_id.clone(),
                    job_id: Some(previous),
                    detail: "相同动作 ID 不能用于不同启动描述".into(),
                    recoverable_action: "查询原作业；不得更换参数重放未知写动作".into(),
                });
            }
            return Ok(existing.snapshot.clone());
        }
        // Keep the original cancellation receiver, not a later round's session flag.
        // Owning the deadline task also covers a dropped start caller.
        let deadline_owner = self.inner.clone();
        let deadline_job_id = job_id.clone();
        let deadline_cancellation = cancellation.clone();
        let registration = prepared.host_binding.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = finished.notified() => {},
                _ = async {
                    match registration { Some(binding) => binding.wait_revoked().await,
                        None => std::future::pending::<()>().await }
                } => {
                    let supervisor = ExecJobSupervisor { inner: deadline_owner };
                    if let Ok(record) = supervisor.record(&deadline_job_id) {
                        let mut entry = record.lock().await;
                        supervisor.refresh_publication_barrier(&mut entry);
                        if !entry.snapshot.reaped && !entry.confirmed_terminal {
                            if entry.launch_started {
                                mark_unknown(&mut entry.snapshot, JobEndReason::CancelRequested,
                                    "原宿主后端验证登记已撤销或到期；不把停止回执当作原动作零副作用");
                            }
                            supervisor.cancel_record(&mut entry, false).await;
                        }
                    }
                    let _ = supervisor.reap(&deadline_job_id).await;
                }
                _ = crate::round_trace::wait_for_cancel(deadline_cancellation) => {
                    let supervisor = ExecJobSupervisor { inner: deadline_owner };
                    let _ = supervisor.cancel(&deadline_job_id).await;
                    let _ = supervisor.reap(&deadline_job_id).await;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let supervisor = ExecJobSupervisor { inner: deadline_owner };
                    let _ = supervisor.poll_at(&deadline_job_id, u64::MAX).await;
                    let _ = supervisor.reap(&deadline_job_id).await;
                }
            }
        });
        let mut entry = record.lock().await;
        if entry.snapshot.state != JobState::Starting
            || entry.snapshot.cancel_requested
            || tokio::time::Instant::now() >= deadline
        {
            if !entry.launch_started && !entry.snapshot.state.is_terminal() {
                entry.snapshot.state = JobState::TimedOut;
                entry.snapshot.reaped = true;
                entry.snapshot.cancel_requested = true;
                entry.snapshot.end_reason = Some(JobEndReason::DeadlineExceeded);
                self.observe(&mut entry);
            }
            publication.settled = true;
            let code = match entry.snapshot.state {
                JobState::Unknown => "backend_commit_unconfirmed",
                JobState::TimedOut => "backend_deadline_exceeded",
                _ => "backend_start_refused",
            };
            return Err(JobStartError {
                code: code.into(),
                backend_id: spec.backend_id.clone(),
                job_id: Some(job_id),
                detail: "锁等待/耐久准入后原作业已终止或待核验；没有继续调用启动器".into(),
                recoverable_action: "查询原作业，不自动重放".into(),
            });
        }
        if let Some(host) = &self.inner.host {
            if let Err(detail) = host.authorize(&prepared, true) {
                entry.snapshot.state = JobState::Failed;
                entry.snapshot.reaped = true; // The launcher has not been called.
                entry.snapshot.end_reason = Some(JobEndReason::StartFailed);
                entry.snapshot.error = Some(
                    crate::tools::redact_str(&detail)
                        .chars()
                        .take(2000)
                        .collect(),
                );
                self.observe(&mut entry);
                publication.settled = true;
                return Err(JobStartError {
                    code: "forbidden".into(),
                    backend_id: spec.backend_id.clone(),
                    job_id: Some(job_id),
                    detail,
                    recoverable_action: "未启动后端；显式核对原会话授权与根预算".into(),
                });
            }
        }
        self.observe(&mut entry);
        if entry.snapshot.state == JobState::Unknown {
            publication.settled = true;
            return Err(JobStartError {
                code: "backend_commit_unconfirmed".into(),
                backend_id: spec.backend_id.clone(),
                job_id: Some(job_id),
                detail: "启动前耐久证据未知，未调用启动器".into(),
                recoverable_action: "核验原账本，不重发".into(),
            });
        }
        let final_validation = validate_request(&prepared.authority, &prepared.request);
        let still_authorized = self
            .inner
            .host
            .as_ref()
            .is_none_or(|host| host.still_current(&prepared, caller.as_ref()));
        // Filesystem authorization and host-lock waiting also consume the
        // original deadline; do not reuse a bound computed before those reads.
        let bound = self
            .inner
            .start_timeout
            .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        if bound.is_zero() || final_validation.is_err() || !still_authorized {
            entry.snapshot.state = JobState::Failed;
            entry.snapshot.reaped = true;
            entry.snapshot.end_reason = Some(JobEndReason::StartFailed);
            let detail = final_validation
                .err()
                .map(|error| error.detail)
                .unwrap_or_else(|| "耐久证据写入期间截止或原调用授权变化；未调用启动器".into());
            entry.snapshot.error = Some(
                crate::tools::redact_str(&detail)
                    .chars()
                    .take(2000)
                    .collect(),
            );
            self.observe(&mut entry);
            publication.settled = true;
            return Err(JobStartError {
                code: "backend_start_refused".into(),
                backend_id: spec.backend_id.clone(),
                job_id: Some(job_id),
                detail,
                recoverable_action: "核对原请求、截止时间及项目边界；不自动重试".into(),
            });
        }
        entry.launch_started = true;
        let result = tokio::select! {
            biased;
            _ = crate::round_trace::wait_for_cancel(cancellation) => None,
            result = tokio::time::timeout(bound, self.inner.launcher.start(&prepared, &job_id)) => Some(result),
        };
        let failure = match result {
            Some(Ok(Ok(handle)))
                if handle.job_id == job_id && handle.backend_id == spec.backend_id =>
            {
                entry.handle = handle;
                entry.snapshot.state = JobState::Running;
                None
            }
            Some(Ok(Ok(_))) => Some((
                JobEndReason::ProtocolMismatch,
                "后端返回了不匹配的作业/后端身份".into(),
            )),
            Some(Ok(Err(detail))) => Some((JobEndReason::StartFailed, detail)),
            Some(Err(_)) => Some((
                JobEndReason::DeadlineExceeded,
                "启动超过有界时限，真实远端状态待核验".into(),
            )),
            None => Some((
                JobEndReason::CancelRequested,
                "原轮次已请求停止；部分启动结果待核验".into(),
            )),
        };
        if let Some((reason, detail)) = failure {
            mark_unknown(&mut entry.snapshot, reason, &detail);
            entry.snapshot.cancel_requested = true;
            let _ = tokio::time::timeout(
                self.inner.control_timeout,
                self.inner.launcher.cancel(&entry.handle),
            )
            .await;
            self.observe(&mut entry);
            publication.settled = true;
            return Err(JobStartError {
                code: "backend_start_unknown".into(),
                backend_id: spec.backend_id.clone(),
                job_id: Some(job_id),
                detail: crate::tools::redact_str(&detail),
                recoverable_action: "按作业 ID 查询/回收部分初始化资源，禁止自动重放或改用宿主"
                    .into(),
            });
        }
        if tokio::time::Instant::now() >= deadline {
            mark_unknown(
                &mut entry.snapshot,
                JobEndReason::DeadlineExceeded,
                "启动回执超过原请求截止时间；不交付迟到结果",
            );
            self.cancel_record(&mut entry, true).await;
        } else if self
            .inner
            .host
            .as_ref()
            .is_some_and(|host| !host.still_current(&prepared, caller.as_ref()))
        {
            mark_unknown(
                &mut entry.snapshot,
                JobEndReason::CancelRequested,
                "启动返回时原轮次已停止/结束或工具宿主变化；不交付迟到结果",
            );
            self.cancel_record(&mut entry, false).await;
        }
        self.observe(&mut entry);
        if entry.snapshot.state == JobState::Unknown {
            self.cancel_record(&mut entry, false).await;
        }
        publication.settled = true;
        let result = entry.snapshot.clone();
        Ok(result)
    }

    pub async fn snapshot(&self, job_id: &str) -> Option<JobSnapshot> {
        if let Some(ledger) = &self.inner.ledger {
            match ledger.snapshot(job_id) {
                Ok(Some(snapshot)) => {
                    return (snapshot.evidence.backend_id == self.inner.launcher.backend_id())
                        .then_some(snapshot)
                }
                Ok(None) | Err(_) => {
                    let record = self.record(job_id).ok()?;
                    let mut entry = record.lock().await;
                    self.refresh_publication_barrier(&mut entry);
                    return Some(entry.snapshot.clone());
                }
            }
        }
        if let Ok(record) = self.record(job_id) {
            return Some(record.lock().await.snapshot.clone());
        }
        None
    }

    pub async fn list(&self) -> Vec<JobSnapshot> {
        let records: Vec<_> = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let mut snapshots = Vec::new();
        for record in records {
            let job_id = record.lock().await.snapshot.job_id.clone();
            // snapshot负责耐久/候选遮罩；不可在拒绝或缺失时回退到旧内存成功。
            if let Some(snapshot) = self.snapshot(&job_id).await {
                snapshots.push(snapshot);
            }
        }
        snapshots
    }

    pub async fn poll(&self, job_id: &str) -> Result<JobSnapshot, JobLifecycleError> {
        self.poll_at(job_id, now_ms()).await
    }

    pub async fn poll_at(
        &self,
        job_id: &str,
        at_ms: u64,
    ) -> Result<JobSnapshot, JobLifecycleError> {
        let record = self.record(job_id)?;
        let mut entry = record.lock().await;
        self.refresh_publication_barrier(&mut entry);
        if entry.snapshot.reaped {
            return Ok(entry.snapshot.clone());
        }
        if entry.snapshot.state.is_terminal() && entry.snapshot.state != JobState::Unknown {
            return Ok(entry.snapshot.clone());
        }
        let mut publication = JobPublicationGuard::new(self.inner.ledger.clone(), job_id);
        if self
            .inner
            .host
            .as_ref()
            .is_some_and(|host| !host.still_current(&entry.prepared, entry.caller.as_ref()))
        {
            mark_unknown(
                &mut entry.snapshot,
                JobEndReason::CancelRequested,
                "原轮次/宿主授权已变化，后端结果待核验，不交付",
            );
            self.cancel_record(&mut entry, false).await;
            publication.settled = true;
            return Ok(entry.snapshot.clone());
        }
        if at_ms >= entry.snapshot.deadline_ms || tokio::time::Instant::now() >= entry.deadline {
            self.cancel_record(&mut entry, true).await;
            publication.settled = true;
            return Ok(entry.snapshot.clone());
        }
        if !entry.launch_started {
            publication.settled = true;
            return Ok(entry.snapshot.clone());
        }
        let remaining = entry
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        let observation = tokio::time::timeout(
            self.inner.control_timeout.min(remaining),
            self.inner.launcher.poll(&entry.handle),
        )
        .await;
        if tokio::time::Instant::now() >= entry.deadline {
            self.cancel_record(&mut entry, true).await;
            publication.settled = true;
            return Ok(entry.snapshot.clone());
        }
        if self
            .inner
            .host
            .as_ref()
            .is_some_and(|host| !host.still_current(&entry.prepared, entry.caller.as_ref()))
        {
            mark_unknown(
                &mut entry.snapshot,
                JobEndReason::CancelRequested,
                "停止/撤权后状态回执迟到；不把退出码或文件引用交付为成功",
            );
            self.cancel_record(&mut entry, false).await;
            publication.settled = true;
            return Ok(entry.snapshot.clone());
        }
        match observation {
            Ok(BackendJobPoll::Running) => {}
            Ok(BackendJobPoll::Exited {
                code,
                artifacts,
                logs,
            }) => {
                if accepts_new_terminal_receipt(&entry.snapshot) {
                    mark_exited(&mut entry.snapshot, code);
                    merge_evidence(&mut entry.snapshot, artifacts, logs);
                }
            }
            Ok(BackendJobPoll::Disconnected { detail }) => {
                mark_unknown(
                    &mut entry.snapshot,
                    JobEndReason::BackendDisconnected,
                    &format!("后端断连：{detail}"),
                );
            }
            Err(_) => mark_unknown(
                &mut entry.snapshot,
                JobEndReason::BackendDisconnected,
                "状态查询超时",
            ),
        }
        self.observe(&mut entry);
        publication.settled = true;
        Ok(entry.snapshot.clone())
    }

    async fn cancel_record(&self, entry: &mut JobRecord, timed_out: bool) {
        let mut publication =
            JobPublicationGuard::new(self.inner.ledger.clone(), &entry.snapshot.job_id);
        let was_unknown = entry.snapshot.state == JobState::Unknown;
        entry.snapshot.cancel_requested = true;
        if !entry.launch_started {
            if !was_unknown {
                entry.snapshot.state = if timed_out {
                    JobState::TimedOut
                } else {
                    JobState::Cancelled
                };
                entry.snapshot.end_reason = Some(if timed_out {
                    JobEndReason::DeadlineExceeded
                } else {
                    JobEndReason::CancelRequested
                });
            }
            entry.snapshot.reaped = true; // No launcher call, not a remote-stop assertion.
            self.observe(entry);
            publication.settled = true;
            return;
        }
        match tokio::time::timeout(
            self.inner.control_timeout,
            self.inner.launcher.cancel(&entry.handle),
        )
        .await
        {
            Ok(Ok(())) if !was_unknown => {
                entry.snapshot.state = if timed_out {
                    JobState::TimedOut
                } else {
                    JobState::Cancelled
                };
                entry.snapshot.end_reason = Some(if timed_out {
                    JobEndReason::DeadlineExceeded
                } else {
                    JobEndReason::CancelRequested
                });
                entry.snapshot.recoverable_action =
                    Some("核验后端作业已停止；写操作不得自动重放".into());
            }
            Ok(Ok(())) => {} // 取消确认只说明停止，不能把未知的写结果改成已取消。
            Ok(Err(detail)) => {
                mark_unknown(&mut entry.snapshot, JobEndReason::CancelFailed, &detail)
            }
            Err(_) => mark_unknown(
                &mut entry.snapshot,
                JobEndReason::CancelFailed,
                "取消请求超时",
            ),
        }
        self.observe(entry);
        publication.settled = true;
    }

    pub async fn cancel(&self, job_id: &str) -> Result<JobSnapshot, JobLifecycleError> {
        let record = self.record(job_id)?;
        let mut entry = record.lock().await;
        self.refresh_publication_barrier(&mut entry);
        if !entry.snapshot.state.is_terminal() || entry.snapshot.state == JobState::Unknown {
            self.cancel_record(&mut entry, false).await;
        }
        Ok(entry.snapshot.clone())
    }

    /// 父/子执行共用取消绑定，只影响同一令牌归属的作业。
    pub async fn cancel_binding(&self, token_id: &str) -> Vec<JobSnapshot> {
        let records: Vec<_> = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let mut results = Vec::new();
        for record in records {
            let mut entry = record.lock().await;
            self.refresh_publication_barrier(&mut entry);
            if entry.cancellation_id == token_id
                && (!entry.snapshot.state.is_terminal()
                    || entry.snapshot.state == JobState::Unknown)
            {
                self.cancel_record(&mut entry, false).await;
                results.push(entry.snapshot.clone());
            }
        }
        results
    }

    /// 回收（释放容器/远端引用）。失败进入 `Unknown` + `ReapFailed`，不谎报成功。
    pub async fn reap(&self, job_id: &str) -> Result<JobSnapshot, JobLifecycleError> {
        let record = self.record(job_id)?;
        let mut entry = record.lock().await;
        self.refresh_publication_barrier(&mut entry);
        if entry.snapshot.reaped {
            return Ok(entry.snapshot.clone());
        }
        let mut publication = JobPublicationGuard::new(self.inner.ledger.clone(), job_id);
        if !entry.snapshot.state.is_terminal() {
            self.cancel_record(&mut entry, false).await;
        }
        if !entry.launch_started {
            if !entry.snapshot.reaped {
                self.cancel_record(&mut entry, false).await;
            }
            publication.settled = true;
            return Ok(entry.snapshot.clone());
        }
        match tokio::time::timeout(
            self.inner.control_timeout,
            self.inner.launcher.reap(&entry.handle),
        )
        .await
        {
            Ok(Ok(outcome)) => {
                entry.snapshot.reaped = true;
                if tokio::time::Instant::now() >= entry.deadline {
                    if !entry.confirmed_terminal
                        && !matches!(
                            entry.snapshot.state,
                            JobState::Cancelled | JobState::TimedOut
                        )
                    {
                        mark_unknown(
                            &mut entry.snapshot,
                            JobEndReason::DeadlineExceeded,
                            "回收回执超过原截止时间；仅记录已回收，不交付迟到成功或产物",
                        );
                    }
                    self.observe(&mut entry);
                    publication.settled = true;
                    return Ok(entry.snapshot.clone());
                }
                if self
                    .inner
                    .host
                    .as_ref()
                    .is_some_and(|host| !host.still_current(&entry.prepared, entry.caller.as_ref()))
                {
                    if !entry.confirmed_terminal {
                        mark_unknown(
                            &mut entry.snapshot,
                            JobEndReason::CancelRequested,
                            "回收已确认，但原执行/宿主已失效；不交付迟到成功或产物",
                        );
                    }
                    self.observe(&mut entry);
                    publication.settled = true;
                    return Ok(entry.snapshot.clone());
                }
                if accepts_new_terminal_receipt(&entry.snapshot) {
                    if entry.snapshot.state == JobState::Unknown {
                        if let Some(code) = outcome.code {
                            mark_exited(&mut entry.snapshot, code);
                        }
                    }
                    merge_evidence(&mut entry.snapshot, outcome.artifacts, outcome.logs);
                }
            }
            Ok(Err(detail)) => mark_unknown(
                &mut entry.snapshot,
                JobEndReason::ReapFailed,
                &format!("回收失败：{detail}"),
            ),
            Err(_) => mark_unknown(
                &mut entry.snapshot,
                JobEndReason::ReapFailed,
                "回收超时，需要人工清理",
            ),
        }
        self.observe(&mut entry);
        publication.settled = true;
        Ok(entry.snapshot.clone())
    }
}

fn prepared_fingerprint(
    prepared: &PreparedJob,
    caller: Option<&crate::model_routing::ModelCaller>,
) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let authority = &prepared.authority;
    let bytes = serde_json::to_vec(&(
        &prepared.spec,
        &prepared.selection,
        &prepared.request,
        &authority.execution,
        &authority.project_id,
        &authority.identity,
        &authority.network,
        authority.external_effects,
        caller.map(|caller| (&caller.agent_id, &caller.session_id)),
        &prepared.source_binding,
        prepared
            .host_binding
            .as_ref()
            .map(|binding| binding.nonce()),
    ))
    .map_err(|_| "后端完整启动/授权摘要无法编码".to_string())?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

/// 纯状态读取断连可由显式原作业查询补充终态；停止/截止/启动或发布未知不能借
/// 适配器迟到退出0清闩。回收事实另存，不因此取得新成功、日志或产物交付权。
fn accepts_new_terminal_receipt(snapshot: &JobSnapshot) -> bool {
    !snapshot.cancel_requested
        && match snapshot.state {
            JobState::Starting | JobState::Running | JobState::Succeeded | JobState::Failed => true,
            JobState::Unknown => snapshot.end_reason == Some(JobEndReason::BackendDisconnected),
            JobState::Cancelled | JobState::TimedOut => false,
        }
}

fn mark_unknown(snapshot: &mut JobSnapshot, reason: JobEndReason, detail: &str) {
    snapshot.state = JobState::Unknown;
    let evidence_unconfirmed = matches!(
        snapshot.end_reason,
        Some(JobEndReason::PersistenceUnconfirmed | JobEndReason::InvalidEvidence)
    );
    let retains_original_reason = reason == JobEndReason::BackendDisconnected
        && snapshot
            .end_reason
            .is_some_and(|original| original != JobEndReason::BackendDisconnected);
    if !evidence_unconfirmed && !retains_original_reason {
        snapshot.end_reason = Some(reason);
    }
    snapshot.error = Some(
        crate::tools::redact_str(detail)
            .chars()
            .take(2000)
            .collect(),
    );
    snapshot.recoverable_action =
        Some("人工清理或查询后端真实终态并核验产物；禁止自动重放写操作".into());
}

fn mark_exited(snapshot: &mut JobSnapshot, code: i32) {
    snapshot.state = if code == 0 {
        JobState::Succeeded
    } else {
        JobState::Failed
    };
    snapshot.end_reason = Some(if code == 0 {
        JobEndReason::Completed
    } else {
        JobEndReason::ExitFailure
    });
    snapshot.error = (code != 0).then(|| format!("后端退出码 {code}"));
    snapshot.recoverable_action = None;
}

fn merge_evidence(snapshot: &mut JobSnapshot, artifacts: Vec<String>, logs: Vec<String>) {
    for artifact in artifacts {
        let valid = valid_job_path(&artifact)
            && snapshot
                .evidence
                .project_root
                .as_ref()
                .is_some_and(|project| {
                    path_within_project(Path::new(&artifact), Path::new(project))
                        && Path::new(&artifact).is_file()
                });
        if !valid {
            mark_unknown(
                snapshot,
                JobEndReason::InvalidEvidence,
                "后端产物不是项目内的真实常规文件",
            );
        } else if snapshot.evidence.artifacts.len() < MAX_JOB_ARTIFACTS
            && !snapshot.evidence.artifacts.contains(&artifact)
        {
            snapshot.evidence.artifacts.push(artifact);
        }
    }
    let used = snapshot
        .evidence
        .logs
        .iter()
        .fold(0usize, |used, log| used.saturating_add(log.len()));
    let mut remaining = MAX_JOB_LOG_BYTES.saturating_sub(used);
    for log in logs {
        if remaining == 0 || snapshot.evidence.logs.len() >= MAX_JOB_LOGS {
            break;
        }
        let mut log = crate::tools::redact_str(&log);
        let mut end = remaining.min(log.len());
        while !log.is_char_boundary(end) {
            end -= 1;
        }
        log.truncate(end);
        if !log.is_empty() && !snapshot.evidence.logs.contains(&log) {
            remaining = remaining.saturating_sub(log.len());
            snapshot.evidence.logs.push(log);
        }
    }
}

impl crate::Core {
    /// 当前配置/独立宿主验证下的执行后端目录（只读，不启动或探测作业）。
    pub fn execution_backends(&self) -> ExecutionBackendRegistry {
        // 二进制存在不等于有经过验证的运行适配器；只叠加显式独立owner登记。
        let mut registry = ExecutionBackendRegistry::builtin(false, false, false);
        for id in ["bubblewrap", "container", "remote"] {
            if let Some(backend) = registry.backends.get_mut(id) {
                backend.readiness = BackendReadiness::Unverified {
                    detail: "尚未注册并验证此后端的运行适配器".into(),
                };
            }
        }
        for binding in self.registered_backend_bindings() {
            if binding.check(self).is_ok() {
                let descriptor = binding.descriptor().clone();
                registry.bindings.insert(descriptor.id.clone(), binding);
                registry.backends.insert(descriptor.id.clone(), descriptor);
            }
        }
        registry
    }

    /// 无副作用的自检：只执行固定二进制的 --version，不访问 Docker daemon/远端。
    /// 二进制存在只作为依赖证据，绝不据此把未注册的适配器升级成 ready。
    pub async fn check_execution_backend(
        &self,
        id: &str,
    ) -> Result<BackendSelfCheck, BackendSelectionError> {
        let registry = self.execution_backends();
        let original_binding = registry.bindings.get(id).cloned();
        let mut backend = registry
            .get(id)
            .cloned()
            .ok_or_else(|| selection_error(BackendRejectCode::InvalidRequest, "执行后端不存在"))?;
        let program = match id {
            "bubblewrap" => Some("bwrap"),
            "container" => Some("docker"),
            _ => None,
        };
        let dependency_available = if let Some(program) = program {
            let mut command = tokio::process::Command::new(program);
            command
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .env_clear();
            for key in crate::tools::ENV_ALLOW {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            Some(
                matches!(tokio::time::timeout(Duration::from_secs(1), command.status()).await, Ok(Ok(status)) if status.success()),
            )
        } else if id == "local-managed" {
            Some(true)
        } else {
            None
        };
        if let Some(binding) = original_binding {
            if binding.check_original().is_err() {
                backend.readiness = BackendReadiness::Unverified {
                    detail: "只读依赖检查期间原宿主登记失效；不采纳新登记替代原检查".into(),
                };
            }
        }
        let ready = backend.ready() && dependency_available != Some(false);
        let detail = if ready {
            if backend.id == "local-managed" && !registry.bindings.contains_key(id) {
                "既有受管本机路径；不声明文件/网络隔离或已验证浏览器".into()
            } else {
                "原宿主独立验证登记仍有效；依赖版本探测不扩大验证范围或授予任务执行权".into()
            }
        } else {
            format!(
                "{}；--version 只证明二进制可调用，不证明后端/浏览器已通过隔离验收",
                backend.readiness.detail()
            )
        };
        Ok(BackendSelfCheck {
            schema_version: EXEC_BACKEND_SCHEMA_VERSION,
            backend,
            dependency_available,
            ready,
            detail,
        })
    }

    /// 按任务授权/项目边界/工具效果/后端能力交集选择后端。
    pub fn select_exec_backend(
        &self,
        authority: &BackendAuthorization,
        request: &BackendSelectionRequest,
    ) -> Result<BackendSelection, BackendSelectionError> {
        let result = self.execution_backends().select(authority, request);
        let (kind, payload) = match &result {
            Ok(selection) => (
                "execution.backend.selected",
                serde_json::to_value(selection),
            ),
            Err(error) => ("execution.backend.rejected", serde_json::to_value(error)),
        };
        if let Ok(payload) = payload {
            self.emit_session_event(&authority.execution.session_id, kind, payload);
        }
        result
    }

    /// Durable admission precedes launch; session events are only projections.
    pub fn execution_supervisor(
        self: &Arc<Self>,
        launcher: Arc<dyn BackendLauncher>,
    ) -> ExecJobSupervisor {
        let core = Arc::downgrade(self);
        ExecJobSupervisor::new(launcher)
            .with_ledger(self.execution_backend_ledger.clone())
            .with_host(self)
            .with_publication_observer(Arc::new(move |notice| {
                let core = core
                    .upgrade()
                    .ok_or_else(|| "后端事件宿主已释放".to_owned())?;
                let payload =
                    serde_json::to_value(notice).map_err(|_| "后端候选通知无法编码".to_owned())?;
                core.emit_publication_notice(
                    &notice.session_id,
                    "execution.backend.changed",
                    payload,
                )
                .map_err(|_| "后端候选事件无法耐久准备；不交付成功".to_owned())
            }))
    }

    /// 兼容本地只读入口；当前会话和请求项目仍须对照每行的原冻结来源，不能按ID移交历史。
    pub fn execution_backend_jobs(&self, session: &str) -> anyhow::Result<Vec<JobSnapshot>> {
        let original = self
            .store
            .get_session(session)
            .map_err(|_| BackendJobsReadError::SourceUnavailable)?
            .filter(|original| original.id == session)
            .ok_or(BackendJobsReadError::SourceUnavailable)?;
        let project = original
            .workspace
            .as_deref()
            .ok_or(BackendJobsReadError::SourceUnavailable)?;
        self.execution_backend_jobs_in(&original, project)
    }

    /// 管理投影不是执行授权：只接受入口捕获的原会话及项目，并在交付前完整复核。
    pub fn execution_backend_jobs_in(
        &self,
        original: &crate::types::Session,
        project: &str,
    ) -> anyhow::Result<Vec<JobSnapshot>> {
        self.execution_backend_ledger
            .snapshots_in(original, project)
            .map_err(anyhow::Error::new)
    }
}

/// 管理错误不携带作业日志、路径或其他项目身份，HTTP/CLI均不得把它降格为空成功。
#[derive(Debug, thiserror::Error)]
pub enum BackendJobsReadError {
    #[error("backend_source_unavailable: 原会话、证据或冻结项目已不可核验；不转移历史读取权")]
    SourceUnavailable,
    #[error("backend_source_unverified: 旧作业没有完整冻结来源证明；保留账本，不补签或重放")]
    SourceUnverified,
    #[error("backend_commit_unconfirmed: 后端耐久作业无法完整读取；保留未知证据，不返回空清单")]
    LedgerUnavailable,
}

#[cfg(all(test, unix))]
#[path = "exec_backend/management_tests.rs"]
mod management_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_context::WorkspaceBoundary;
    use crate::types::ToolScope;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Temp(std::path::PathBuf);

    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("exm-backend-{}", new_id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn context(allowed: &[&str], external: bool, project: Option<&str>) -> ExecutionContext {
        let workspace = match project {
            Some(path) => WorkspaceBoundary::project(path),
            None => WorkspaceBoundary::default(),
        };
        ExecutionContext::root(
            "sess-exec",
            workspace,
            ToolScope::Computer,
            allowed.iter().copied(),
            false,
            external,
            Some(100),
        )
        .expect("执行上下文")
    }

    fn request(execution: ExecutionContext) -> BackendSelectionRequest {
        BackendSelectionRequest {
            execution,
            project_id: Some("proj-1".into()),
            required_tools: tools(&["terminal"]),
            browser: false,
            network: NetworkRequirement::none(),
            mounts: Vec::new(),
            identity: IdentityRequest::default(),
            resources: ResourceRequest {
                memory_mb: None,
                processes: None,
                timeout_ms: 60_000,
            },
            persistence: PersistenceCapability::ProjectWorkspace,
            cancellation: false,
            external_effects: false,
            isolation_required: false,
            preferred: Vec::new(),
            required_backend: None,
        }
    }

    fn authority(req: &BackendSelectionRequest) -> BackendAuthorization {
        BackendAuthorization::new(
            req.execution.clone(),
            req.project_id.clone(),
            IdentityRequest::default(),
        )
        .expect("服务端授权")
    }

    fn select(
        registry: &ExecutionBackendRegistry,
        req: &BackendSelectionRequest,
    ) -> Result<BackendSelection, BackendSelectionError> {
        registry.select(&authority(req), req)
    }

    #[test]
    fn 能力声明_全部字段往返且目录读取不改变就绪状态() {
        let registry = ExecutionBackendRegistry::builtin(false, false, false);
        let before = registry.list();
        for descriptor in &before {
            let json = serde_json::to_value(descriptor).unwrap();
            let capabilities = json["capabilities"].as_object().unwrap();
            let fields: BTreeSet<&str> = capabilities.keys().map(String::as_str).collect();
            assert_eq!(
                fields,
                BTreeSet::from([
                    "platforms",
                    "tools",
                    "network",
                    "networkEnforced",
                    "mounts",
                    "identity",
                    "resources",
                    "persistence",
                    "cancellation",
                    "browser",
                    "isolated"
                ])
            );
            let restored: ExecutionBackendDescriptor = serde_json::from_value(json).unwrap();
            assert_eq!(&restored, descriptor);
            if descriptor.id != "local-managed" {
                assert!(!descriptor.readiness.is_ready());
            }
        }
        assert_eq!(registry.list(), before);
    }

    #[test]
    fn 选择_所有后端能力均参与拒绝并保留候选原因() {
        let project = Temp::new();
        let base = ExecutionBackendRegistry::builtin(false, true, false)
            .get("container")
            .unwrap()
            .clone();
        for (fault, expected) in [
            ("platform", BackendRejectCode::PlatformUnsupported),
            ("tools", BackendRejectCode::ToolUnsupported),
            ("browser", BackendRejectCode::BrowserUnverified),
            ("network", BackendRejectCode::NetworkUnsupported),
            ("mounts", BackendRejectCode::MountsUnsupported),
            ("writable", BackendRejectCode::MountsUnsupported),
            ("identity", BackendRejectCode::IdentityUnsupported),
            ("memory", BackendRejectCode::ResourceLimit),
            ("processes", BackendRejectCode::ResourceLimit),
            ("timeout", BackendRejectCode::ResourceLimit),
            ("persistence", BackendRejectCode::PersistenceUnsupported),
            ("cancellation", BackendRejectCode::CancellationUnsupported),
            ("isolation", BackendRejectCode::IsolationRequired),
        ] {
            let mut descriptor = base.clone();
            let mut req = request(context(&["terminal", "browser"], false, project.0.to_str()));
            req.required_backend = Some(descriptor.id.clone());
            match fault {
                "platform" => descriptor.capabilities.platforms = tools(&["fixture-platform"]),
                "tools" => {
                    descriptor.capabilities.tools.remove("terminal");
                }
                "browser" => {
                    req.required_tools.insert("browser".into());
                    req.browser = true;
                }
                "network" => descriptor.capabilities.network_enforced = false,
                "mounts" | "writable" => {
                    req.mounts.push(MountRequest {
                        host_path: project.0.to_str().unwrap().into(),
                        read_only: fault == "mounts",
                        purpose: "isolated fixture".into(),
                    });
                    descriptor.capabilities.mounts.supported = fault != "mounts";
                    descriptor.capabilities.mounts.writable = false;
                }
                "identity" => {
                    req.identity.uid = Some(1001);
                    req.identity.gid = Some(1001);
                    descriptor.capabilities.identity.uid_gid = false;
                }
                "memory" => req.resources.memory_mb = Some(4097),
                "processes" => req.resources.processes = Some(513),
                "timeout" => req.resources.timeout_ms = 3_600_001,
                "persistence" => req.persistence = PersistenceCapability::NamedVolume,
                "cancellation" => {
                    req.cancellation = true;
                    descriptor.capabilities.cancellation = false;
                }
                "isolation" => {
                    req.isolation_required = true;
                    descriptor.capabilities.isolated = false;
                }
                _ => unreachable!(),
            }
            let approved = BackendAuthorization::new(
                req.execution.clone(),
                req.project_id.clone(),
                req.identity.clone(),
            )
            .unwrap();
            let mut registry = ExecutionBackendRegistry::new();
            registry.register(descriptor).unwrap();
            let error = registry.select(&approved, &req).unwrap_err();
            assert_eq!(
                error.code,
                BackendRejectCode::NoReadyBackend,
                "{fault}: {error}"
            );
            assert_eq!(error.rejected.len(), 1, "{fault}: {error}");
            assert_eq!(error.rejected[0].backend_id, "container");
            assert_eq!(error.rejected[0].code, expected, "{fault}: {error}");
            assert!(!error.rejected[0].detail.is_empty());
        }
    }

    #[test]
    fn 选择_缺依赖未验证或停用的指定后端不改用就绪宿主() {
        let base = ExecutionBackendRegistry::builtin(false, true, false);
        for readiness in [
            BackendReadiness::MissingDependency {
                dependency: "fixture-runtime".into(),
            },
            BackendReadiness::Unverified {
                detail: "fixture evidence missing".into(),
            },
            BackendReadiness::Disabled {
                detail: "fixture disabled".into(),
            },
        ] {
            let mut descriptor = base.get("container").unwrap().clone();
            descriptor.readiness = readiness;
            let mut registry = ExecutionBackendRegistry::new();
            registry
                .register(base.get("local-managed").unwrap().clone())
                .unwrap();
            registry.register(descriptor).unwrap();
            let mut req = request(context(&["terminal"], false, None));
            req.network = NetworkRequirement::unrestricted();
            let approved = authority(&req).with_network(NetworkRequirement::unrestricted());
            assert_eq!(
                registry.select(&approved, &req).unwrap().backend.id,
                "local-managed"
            );
            req.required_backend = Some("container".into());
            let error = registry.select(&approved, &req).unwrap_err();
            assert_eq!(error.rejected.len(), 1);
            assert_eq!(error.rejected[0].backend_id, "container");
            assert_eq!(error.rejected[0].code, BackendRejectCode::BackendNotReady);
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn 选择_非linux拒绝自报已就绪的bubblewrap() {
        let registry = ExecutionBackendRegistry::builtin(true, false, false);
        let mut req = request(context(&["terminal"], false, None));
        req.required_backend = Some("bubblewrap".into());
        let error = select(&registry, &req).unwrap_err();
        assert_eq!(error.rejected.len(), 1);
        assert_eq!(
            error.rejected[0].code,
            BackendRejectCode::PlatformUnsupported
        );
    }

    #[test]
    fn 选择_缺少已验证浏览器时拒绝就绪且不回落到宿主() {
        let registry = ExecutionBackendRegistry::builtin(false, true, false);
        let mut req = request(context(&["browser"], false, None));
        req.required_tools = tools(&["browser"]);
        req.browser = true;
        req.persistence = PersistenceCapability::Ephemeral;
        let error = select(&registry, &req).expect_err("浏览器未验证必须拒绝");
        assert_eq!(error.code, BackendRejectCode::NoReadyBackend, "{error}");
        let container = error
            .rejected
            .iter()
            .find(|item| item.backend_id == "container")
            .expect("容器候选应被评估");
        assert_eq!(container.code, BackendRejectCode::BrowserUnverified);
        assert!(
            error
                .rejected
                .iter()
                .all(|item| item.backend_id != "local-managed"
                    || item.code == BackendRejectCode::ToolUnsupported),
            "宿主缺少 browser 工具时也必须如实拒绝：{error:?}"
        );
    }

    #[test]
    fn 选择_项目外挂载与docker_socket在选择前拒绝并记录原因() {
        let registry = ExecutionBackendRegistry::builtin(true, true, false);
        let project = Temp::new();
        let external = Temp::new();
        let project_path = project.0.to_str().unwrap();
        let external_path = external.0.to_str().unwrap();
        let mut outside = request(context(&["terminal"], false, Some(project_path)));
        outside.mounts = vec![MountRequest {
            host_path: external_path.into(),
            read_only: true,
            purpose: "越权读取".into(),
        }];
        let error = select(&registry, &outside).expect_err("项目外挂载必须拒绝");
        assert_eq!(error.code, BackendRejectCode::OutsideProjectMount);
        assert!(error.detail.contains(external_path), "{error}");

        let mut socket = request(context(&["terminal"], false, Some(project_path)));
        socket.mounts = vec![MountRequest {
            host_path: project.0.join("docker.sock").to_str().unwrap().into(),
            read_only: true,
            purpose: "docker control".into(),
        }];
        let error = select(&registry, &socket).expect_err("docker socket 必须拒绝");
        assert_eq!(error.code, BackendRejectCode::DockerSocketMount);
        assert!(error.detail.contains("docker.sock"), "{error}");

        let mut traversal = request(context(&["terminal"], false, Some(project_path)));
        traversal.mounts = vec![MountRequest {
            host_path: project.0.join("..").join("escape").to_str().unwrap().into(),
            read_only: true,
            purpose: "..".into(),
        }];
        assert_eq!(
            select(&registry, &traversal).unwrap_err().code,
            BackendRejectCode::InvalidRequest
        );
    }

    #[test]
    fn 选择_未批准网络与提权身份拒绝() {
        let registry = ExecutionBackendRegistry::builtin(true, true, false);
        let mut req = request(context(&["terminal"], false, None));
        req.network = NetworkRequirement::allowlisted(["evil.example"]);
        let approved =
            authority(&req).with_network(NetworkRequirement::allowlisted(["good.example"]));
        let error = registry
            .select(&approved, &req)
            .expect_err("未批准网络必须拒绝");
        assert_eq!(error.code, BackendRejectCode::UnapprovedNetwork);
        assert!(error.detail.contains("evil.example"), "{error}");

        let mut elevated = request(context(&["terminal"], false, None));
        elevated.identity.elevated = true;
        let error = select(&registry, &elevated).expect_err("提权必须拒绝");
        assert_eq!(error.code, BackendRejectCode::PrivilegedIdentity);

        let mut root = request(context(&["terminal"], false, None));
        root.identity.uid = Some(0);
        root.identity.gid = Some(0);
        let error = select(&registry, &root).expect_err("root 必须拒绝");
        assert_eq!(error.code, BackendRejectCode::PrivilegedIdentity);
    }

    #[test]
    fn 选择_工具与外部写必须是授权的子集() {
        let registry = ExecutionBackendRegistry::builtin(true, true, false);
        let mut tool = request(context(&["terminal"], false, None));
        tool.required_tools = tools(&["git"]);
        let error = select(&registry, &tool).expect_err("未授权工具必须拒绝");
        assert_eq!(error.code, BackendRejectCode::ToolNotAuthorized);
        assert!(error.detail.contains("git"), "{error}");

        let mut external = request(context(&["terminal"], false, None));
        external.external_effects = true;
        let error = select(&registry, &external).expect_err("外部写未授权必须拒绝");
        assert_eq!(error.code, BackendRejectCode::ExternalWritesNotAuthorized);
    }

    #[test]
    fn 选择_隔离必需时绝不使用宿主执行() {
        let req = {
            let mut req = request(context(&["terminal"], false, None));
            req.isolation_required = true;
            req
        };
        let no_isolated = ExecutionBackendRegistry::builtin(false, false, false);
        let error = select(&no_isolated, &req).expect_err("没有隔离后端时必须失败");
        assert_eq!(error.code, BackendRejectCode::NoReadyBackend);
        let local = error
            .rejected
            .iter()
            .find(|item| item.backend_id == "local-managed")
            .expect("宿主候选必须被记录拒绝");
        assert_eq!(local.code, BackendRejectCode::IsolationRequired);

        let with_container = ExecutionBackendRegistry::builtin(false, true, false);
        let selected = select(&with_container, &req).expect("就绪容器声明可供纯选择夹具使用");
        assert_eq!(selected.backend.id, "container");
        assert!(selected.backend.capabilities.isolated);
    }

    #[test]
    fn 选择_偏好不能升级为宿主回退() {
        let registry = ExecutionBackendRegistry::builtin(false, true, false);
        let mut req = request(context(&["terminal"], false, None));
        req.isolation_required = true;
        req.preferred = vec!["local-managed".into()];
        let selected = select(&registry, &req).expect("应回落到安全的隔离后端");
        assert_eq!(selected.backend.id, "container");
        assert!(selected
            .rejected
            .iter()
            .any(|item| item.backend_id == "local-managed"
                && item.code == BackendRejectCode::IsolationRequired));
    }

    #[test]
    fn 选择_可信授权不采用请求自行扩权的上下文() {
        let registry = ExecutionBackendRegistry::builtin(true, true, false);
        let mut req = request(context(&["terminal"], false, None));
        let approved = authority(&req);
        for field in [
            "project",
            "session",
            "root",
            "execution",
            "tools",
            "external",
        ] {
            let mut changed = req.clone();
            match field {
                "project" => changed.project_id = Some("another-project".into()),
                "session" => changed.execution.session_id = "another-session".into(),
                "root" => {
                    changed.execution.root_execution_id = "another-root".into();
                    changed.execution.budget.root_execution_id = "another-root".into();
                }
                "execution" => changed.execution.execution_id = "another-execution".into(),
                "tools" => {
                    changed
                        .execution
                        .authorization
                        .allowed_tools
                        .insert("git".into());
                }
                _ => changed.execution.authorization.allow_external_writes = true,
            }
            assert_eq!(
                registry.select(&approved, &changed).unwrap_err().code,
                BackendRejectCode::AuthorizationMismatch,
                "{field}"
            );
        }
        req.network = NetworkRequirement::unrestricted();
        assert_eq!(
            registry.select(&approved, &req).unwrap_err().code,
            BackendRejectCode::UnapprovedNetwork
        );
        req.network = NetworkRequirement::loopback();
        assert_eq!(
            registry.select(&approved, &req).unwrap_err().code,
            BackendRejectCode::UnapprovedNetwork
        );
        req.network = NetworkRequirement::none();
        req.identity = IdentityRequest {
            uid: Some(1001),
            gid: Some(1001),
            elevated: false,
        };
        assert_eq!(
            registry.select(&approved, &req).unwrap_err().code,
            BackendRejectCode::PrivilegedIdentity
        );
        req.identity = IdentityRequest::default();
        // 实际工具效果来自网关；请求自称非外部写不能放行。
        assert_eq!(
            registry
                .select(&approved.with_external_effects(true), &req)
                .unwrap_err()
                .code,
            BackendRejectCode::ExternalWritesNotAuthorized
        );
    }

    #[test]
    fn 选择_不能省略已批准身份而退回后端默认身份() {
        let registry = ExecutionBackendRegistry::builtin(false, true, false);
        let mut req = request(context(&["terminal"], false, None));
        req.required_backend = Some("container".into());
        let approved = BackendAuthorization::new(
            req.execution.clone(),
            req.project_id.clone(),
            IdentityRequest {
                uid: Some(1001),
                gid: Some(1001),
                elevated: false,
            },
        )
        .expect("服务端授权");

        // 缺省请求不能隐式选择容器/宿主默认 uid；必须逐字段与批准身份相等。
        let error = registry.select(&approved, &req).unwrap_err();
        assert_eq!(error.code, BackendRejectCode::PrivilegedIdentity);

        req.identity = IdentityRequest {
            uid: Some(1001),
            gid: Some(1001),
            elevated: false,
        };
        let selected = registry
            .select(&approved, &req)
            .expect("明确批准身份可选择");
        assert_eq!(selected.identity.uid, Some(1001));
        assert_eq!(selected.identity.gid, Some(1001));
    }

    #[test]
    fn 选择_浏览器工具本身触发浏览器依赖核验() {
        let registry = ExecutionBackendRegistry::builtin(false, true, false);
        let mut req = request(context(&["browser"], false, None));
        req.required_backend = Some("container".into());
        req.required_tools = tools(&["browser"]);
        req.persistence = PersistenceCapability::Ephemeral;
        // 调用方忘记设置 browser 标志时，工具集合仍不能绕过浏览器能力检查。
        req.browser = false;
        let error = registry.select(&authority(&req), &req).unwrap_err();
        assert_eq!(error.code, BackendRejectCode::NoReadyBackend);
        assert_eq!(error.rejected[0].code, BackendRejectCode::BrowserUnverified);
    }

    #[test]
    fn 选择_浏览器标志不能绕过工具授权或反向制造工具授权() {
        let registry = ExecutionBackendRegistry::builtin(false, true, false);
        let mut req = request(context(&["terminal"], false, None));
        req.required_backend = Some("container".into());
        req.browser = true;
        req.required_tools = tools(&["terminal"]);
        let error = select(&registry, &req).unwrap_err();
        assert_eq!(error.code, BackendRejectCode::InvalidRequest);

        req.required_tools = tools(&["browser"]);
        req.browser = false;
        let error = select(&registry, &req).unwrap_err();
        assert_eq!(error.code, BackendRejectCode::ToolNotAuthorized);
    }

    #[test]
    fn 选择_批准网络清单自身损坏时也不放行请求() {
        let registry = ExecutionBackendRegistry::builtin(true, false, false);
        let req = request(context(&["terminal"], false, None));
        let approved = authority(&req).with_network(NetworkRequirement {
            mode: NetworkMode::Allowlisted,
            hosts: BTreeSet::new(),
        });
        let error = registry.select(&approved, &req).unwrap_err();
        assert_eq!(error.code, BackendRejectCode::InvalidRequest);
    }

    #[test]
    fn 选择_指定后端失败不偷偷改用其他可用后端() {
        let registry = ExecutionBackendRegistry::builtin(true, false, false);
        let mut req = request(context(&["terminal"], false, None));
        req.required_backend = Some("container".into());
        let error = select(&registry, &req).unwrap_err();
        assert_eq!(error.code, BackendRejectCode::NoReadyBackend);
        assert_eq!(error.rejected.len(), 1);
        assert_eq!(error.rejected[0].backend_id, "container");
        req.required_backend = Some("not-registered".into());
        let error = select(&registry, &req).unwrap_err();
        assert_eq!(error.code, BackendRejectCode::NoReadyBackend);
        assert_eq!(error.rejected.len(), 1);
        assert_eq!(error.rejected[0].backend_id, "not-registered");
        assert_eq!(error.rejected[0].code, BackendRejectCode::BackendNotReady);
    }

    #[test]
    fn 注册后端拒绝自相矛盾的能力声明() {
        let mut registry = ExecutionBackendRegistry::new();
        let mut allowlisted = ExecutionBackendRegistry::builtin(false, false, false)
            .get("remote")
            .expect("内置远端")
            .clone();
        allowlisted.capabilities.network.mode = NetworkMode::Allowlisted;
        assert!(registry.register(allowlisted).is_err());

        let mut host_list = ExecutionBackendRegistry::builtin(false, false, false)
            .get("remote")
            .expect("内置远端")
            .clone();
        host_list
            .capabilities
            .network
            .hosts
            .insert("example.test".into());
        assert!(registry.register(host_list).is_err());

        let mut browser = ExecutionBackendRegistry::builtin(false, false, false)
            .get("remote")
            .expect("内置远端")
            .clone();
        browser.capabilities.browser = BrowserCapability::Verified;
        assert!(registry.register(browser).is_err());

        let mut socket = ExecutionBackendRegistry::builtin(false, false, false)
            .get("remote")
            .expect("内置远端")
            .clone();
        socket.capabilities.mounts.docker_socket = true;
        assert!(registry.register(socket).is_err());
    }

    #[test]
    fn 选择阶段拒绝账本无法接纳的父执行和项目身份() {
        let registry = ExecutionBackendRegistry::builtin(false, true, false);
        for fault in [
            "self-parent",
            "blank-parent",
            "long-parent",
            "project-space",
            "project-control",
            "project-long",
        ] {
            let mut req = request(context(&["terminal"], false, None));
            match fault {
                "self-parent" => {
                    req.execution.parent_execution_id = Some(req.execution.execution_id.clone())
                }
                "blank-parent" => req.execution.parent_execution_id = Some(" ".into()),
                "long-parent" => req.execution.parent_execution_id = Some("p".repeat(257)),
                "project-space" => req.project_id = Some("project name".into()),
                "project-control" => req.project_id = Some("project\u{85}".into()),
                _ => req.project_id = Some("p".repeat(257)),
            }
            assert_eq!(
                select(&registry, &req).unwrap_err().code,
                BackendRejectCode::InvalidExecution,
                "{fault}"
            );
        }
        let mut req = request(context(&["terminal"], false, None));
        req.required_backend = Some("container".into());
        req.execution.root_execution_id = "r".repeat(256);
        req.execution.budget.root_execution_id = req.execution.root_execution_id.clone();
        req.execution.execution_id = "e".repeat(256);
        req.execution.evidence_session_id = "v".repeat(256);
        req.execution.session_id = "s".repeat(256);
        req.project_id = Some("p".repeat(256));
        assert!(
            select(&registry, &req).is_ok(),
            "合法256字节归属不能被旧128字节边界误拒"
        );
    }

    #[test]
    fn 选择_无法强制网络或资源上限的后端不得冒充满足() {
        let registry = ExecutionBackendRegistry::builtin(true, false, false);
        let mut req = request(context(&["terminal"], false, None));
        req.required_backend = Some("local-managed".into());
        let error = select(&registry, &req).unwrap_err();
        assert_eq!(
            error.rejected[0].code,
            BackendRejectCode::NetworkUnsupported
        );
        let mut descriptor = registry.get("container").unwrap().clone();
        descriptor.readiness = BackendReadiness::Ready;
        descriptor.capabilities.resources.memory_mb = None;
        descriptor.capabilities.resources.processes = None;
        let mut registry = ExecutionBackendRegistry::new();
        registry.register(descriptor).unwrap();
        req.required_backend = Some("container".into());
        req.resources.memory_mb = Some(512);
        assert_eq!(
            select(&registry, &req).unwrap_err().rejected[0].code,
            BackendRejectCode::ResourceLimit
        );
        req.resources.memory_mb = None;
        req.resources.processes = Some(16);
        assert_eq!(
            select(&registry, &req).unwrap_err().rejected[0].code,
            BackendRejectCode::ResourceLimit
        );
    }

    #[cfg(unix)]
    #[test]
    fn 选择_符号链接挂载在选择前拒绝() {
        let project = Temp::new();
        let outside = Temp::new();
        let link = project.0.join("escape");
        std::os::unix::fs::symlink(&outside.0, &link).unwrap();
        let registry = ExecutionBackendRegistry::builtin(true, true, false);
        let mut req = request(context(
            &["terminal"],
            false,
            Some(project.0.to_str().unwrap()),
        ));
        req.mounts.push(MountRequest {
            host_path: link.to_string_lossy().into_owned(),
            read_only: true,
            purpose: "fixture".into(),
        });
        assert_eq!(
            select(&registry, &req).unwrap_err().code,
            BackendRejectCode::OutsideProjectMount
        );
    }

    #[test]
    fn 选择_项目内挂载与批准网络可选中隔离容器() {
        let mut registry = ExecutionBackendRegistry::new();
        let mut container = ExecutionBackendRegistry::builtin(false, true, false)
            .get("container")
            .expect("内置容器")
            .clone();
        container.capabilities.network = NetworkRequirement::allowlisted(["good.example"]);
        registry.register(container).expect("注册隔离容器");

        let temp = Temp::new();
        let project = temp.0.to_str().unwrap();
        let mut req = request(context(&["terminal"], false, Some(project)));
        req.network = NetworkRequirement::allowlisted(["good.example"]);
        req.mounts = vec![MountRequest {
            host_path: project.into(),
            read_only: false,
            purpose: "project".into(),
        }];
        req.isolation_required = true;
        let approved =
            authority(&req).with_network(NetworkRequirement::allowlisted(["good.example"]));
        let selected = registry.select(&approved, &req).expect("容器应满足约束");
        assert_eq!(selected.backend.id, "container");
        assert_eq!(selected.binding.project_id.as_deref(), Some("proj-1"));
        assert_eq!(selected.binding.session_id, "sess-exec");
        assert_eq!(selected.mounts.len(), 1);
    }

    #[test]
    fn 严格沙箱_隔离不可用时拒绝宿主回退() {
        assert!(strict_isolation_refusal(true, true, false).is_some());
        assert!(strict_isolation_refusal(true, true, true).is_none());
        assert!(strict_isolation_refusal(false, true, false).is_none());
        assert!(strict_isolation_refusal(true, false, false).is_none());
    }

    struct FakeLauncher {
        starts: AtomicUsize,
        cancels: AtomicUsize,
        cancel_fails: bool,
        poll: std::sync::Mutex<BackendJobPoll>,
        reap: std::sync::Mutex<Result<JobOutcome, String>>,
    }

    impl FakeLauncher {
        fn new(
            poll: BackendJobPoll,
            cancel_fails: bool,
            reap: Result<JobOutcome, String>,
        ) -> Arc<Self> {
            Arc::new(Self {
                starts: AtomicUsize::new(0),
                cancels: AtomicUsize::new(0),
                cancel_fails,
                poll: std::sync::Mutex::new(poll),
                reap: std::sync::Mutex::new(reap),
            })
        }
    }

    #[async_trait::async_trait]
    impl BackendLauncher for FakeLauncher {
        fn backend_id(&self) -> &str {
            "container"
        }

        async fn start(&self, job: &PreparedJob, job_id: &str) -> Result<BackendJobHandle, String> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(BackendJobHandle {
                job_id: job_id.into(),
                backend_id: job.spec.backend_id.clone(),
                reference: format!("ref-{job_id}"),
            })
        }

        async fn poll(&self, _handle: &BackendJobHandle) -> BackendJobPoll {
            self.poll.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }

        async fn cancel(&self, _handle: &BackendJobHandle) -> Result<(), String> {
            self.cancels.fetch_add(1, Ordering::SeqCst);
            if self.cancel_fails {
                Err("cancel rpc failed".into())
            } else {
                Ok(())
            }
        }

        async fn reap(&self, _handle: &BackendJobHandle) -> Result<JobOutcome, String> {
            self.reap.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }

    fn prepare(spec: JobSpec) -> PreparedJob {
        let mut req = request(spec.execution.clone());
        req.required_backend = Some("container".into());
        req.resources.timeout_ms = spec.timeout_ms;
        ExecutionBackendRegistry::builtin(false, true, false)
            .prepare_job(&authority(&req), &req, spec)
            .expect("通过真实选择准备作业")
    }

    fn job_spec(operation: JobOperation, timeout_ms: u64) -> PreparedJob {
        prepare(JobSpec {
            execution: context(&["terminal"], false, None),
            project_id: Some("proj-1".into()),
            backend_id: "container".into(),
            operation,
            operation_id: "fixture-call".into(),
            command: vec!["sh".into(), "-c".into(), "true".into()],
            timeout_ms,
            artifacts: vec![],
            summary: "fixture job".into(),
        })
    }

    #[tokio::test]
    async fn 生命周期_超时请求取消且写操作不自动重放() {
        let launcher = FakeLauncher::new(
            BackendJobPoll::Running,
            false,
            Ok(JobOutcome {
                code: Some(0),
                artifacts: vec![],
                logs: vec![],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 10))
            .await
            .expect("启动");
        let timed_out = supervisor
            .poll_at(&started.job_id, started.deadline_ms + 1)
            .await
            .expect("轮询");
        assert_eq!(timed_out.state, JobState::TimedOut);
        assert_eq!(timed_out.end_reason, Some(JobEndReason::DeadlineExceeded));
        assert!(timed_out.cancel_requested);
        assert_eq!(timed_out.attempts, 1);
        assert_eq!(timed_out.evidence.session_id, "sess-exec");
        assert_eq!(timed_out.evidence.project_id.as_deref(), Some("proj-1"));
        assert_eq!(
            timed_out.evidence.root_execution_id,
            started.evidence.root_execution_id
        );
        assert_eq!(launcher.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
        // 再轮询不会重启作业
        let again = supervisor.poll(&started.job_id).await.expect("轮询");
        assert_eq!(again.state, JobState::TimedOut);
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn 生命周期_取消失败超时进入unknown且保留人工核验动作() {
        let launcher = FakeLauncher::new(
            BackendJobPoll::Running,
            true,
            Ok(JobOutcome {
                code: Some(0),
                artifacts: vec![],
                logs: vec![],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 10))
            .await
            .expect("启动");
        let snapshot = supervisor
            .poll_at(&started.job_id, started.deadline_ms + 1)
            .await
            .expect("轮询");
        assert_eq!(snapshot.state, JobState::Unknown);
        assert_eq!(snapshot.end_reason, Some(JobEndReason::CancelFailed));
        assert!(snapshot
            .recoverable_action
            .as_deref()
            .unwrap_or_default()
            .contains("禁止自动重放"));
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
        assert_eq!(snapshot.attempts, 1);
    }

    #[tokio::test]
    async fn 生命周期_远端断连与回收失败返回unknown() {
        let launcher = FakeLauncher::new(
            BackendJobPoll::Disconnected {
                detail: "worker connection reset".into(),
            },
            false,
            Err("reap rpc timeout".into()),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 60_000))
            .await
            .expect("启动");
        let snapshot = supervisor.poll(&started.job_id).await.expect("轮询");
        assert_eq!(snapshot.state, JobState::Unknown);
        assert_eq!(snapshot.end_reason, Some(JobEndReason::BackendDisconnected));
        assert!(snapshot
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("断连"));
        assert_eq!(snapshot.attempts, 1);

        let reaped = supervisor.reap(&started.job_id).await.expect("回收");
        assert_eq!(reaped.state, JobState::Unknown);
        assert_eq!(reaped.end_reason, Some(JobEndReason::ReapFailed));
        assert!(!reaped.reaped);
        assert!(reaped
            .recoverable_action
            .as_deref()
            .unwrap_or_default()
            .contains("人工清理"));
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn 生命周期_完成与回收记录产物日志且证据可追溯() {
        let temp = Temp::new();
        let result = temp.0.join("result.png");
        std::fs::write(&result, b"fixture artifact").unwrap();
        let artifact = result.to_string_lossy().into_owned();
        let launcher = FakeLauncher::new(
            BackendJobPoll::Exited {
                code: 0,
                artifacts: vec![artifact.clone()],
                logs: vec!["step ok".into()],
            },
            false,
            Ok(JobOutcome {
                code: Some(0),
                artifacts: vec![artifact.clone()],
                logs: vec!["reaped".into()],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher);
        let mut spec = job_spec(JobOperation::Read, 60_000).spec;
        spec.execution.workspace = WorkspaceBoundary::project(temp.0.to_string_lossy());
        spec.artifacts = vec![temp
            .0
            .join("not-created.txt")
            .to_string_lossy()
            .into_owned()];
        let started = supervisor.start(prepare(spec)).await.expect("启动");
        let done = supervisor.poll(&started.job_id).await.expect("轮询");
        assert_eq!(done.state, JobState::Succeeded);
        assert_eq!(done.end_reason, Some(JobEndReason::Completed));
        assert!(done.evidence.artifacts.contains(&artifact));
        assert_eq!(
            done.evidence.artifacts.len(),
            1,
            "期望但不存在的文件不能登记成产物"
        );
        assert!(done.evidence.logs.contains(&"step ok".to_string()));

        let reaped = supervisor.reap(&started.job_id).await.expect("回收");
        assert!(reaped.reaped);
        assert_eq!(reaped.state, JobState::Succeeded);
        assert_eq!(
            reaped
                .evidence
                .artifacts
                .iter()
                .filter(|item| *item == &artifact)
                .count(),
            1,
            "产物去重"
        );
        assert!(reaped.evidence.logs.contains(&"reaped".to_string()));
        assert!(!reaped.cancel_requested, "正常完成后回收不能冒充用户取消");
    }

    #[derive(Clone, Copy)]
    enum Fault {
        Start,
        Poll,
        Cancel,
        Reap,
        Identity,
    }

    struct FaultLauncher {
        inner: Arc<FakeLauncher>,
        fault: Fault,
    }

    #[async_trait::async_trait]
    impl BackendLauncher for FaultLauncher {
        fn backend_id(&self) -> &str {
            "container"
        }
        async fn start(&self, job: &PreparedJob, id: &str) -> Result<BackendJobHandle, String> {
            if matches!(self.fault, Fault::Start) {
                self.inner.starts.fetch_add(1, Ordering::SeqCst);
                return std::future::pending().await;
            }
            let mut handle = self.inner.start(job, id).await?;
            if matches!(self.fault, Fault::Identity) {
                handle.backend_id = "local-managed".into();
            }
            Ok(handle)
        }
        async fn poll(&self, handle: &BackendJobHandle) -> BackendJobPoll {
            if matches!(self.fault, Fault::Poll) {
                return std::future::pending().await;
            }
            self.inner.poll(handle).await
        }
        async fn cancel(&self, handle: &BackendJobHandle) -> Result<(), String> {
            if matches!(self.fault, Fault::Cancel) {
                return std::future::pending().await;
            }
            self.inner.cancel(handle).await
        }
        async fn reap(&self, handle: &BackendJobHandle) -> Result<JobOutcome, String> {
            if matches!(self.fault, Fault::Reap) {
                return std::future::pending().await;
            }
            self.inner.reap(handle).await
        }
    }

    fn running() -> Arc<FakeLauncher> {
        FakeLauncher::new(
            BackendJobPoll::Running,
            false,
            Ok(JobOutcome {
                code: None,
                artifacts: vec![],
                logs: vec![],
            }),
        )
    }

    #[tokio::test]
    async fn 生命周期_无人轮询也自动超时取消() {
        let launcher = running();
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 25))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while launcher.cancels.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("无需轮询也应触发截止取消");
        let result = supervisor.snapshot(&started.job_id).await.unwrap();
        assert_eq!(result.state, JobState::TimedOut);
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn 生命周期_控制调用挂起在有界时间返回真实未知态() {
        for fault in [
            Fault::Start,
            Fault::Poll,
            Fault::Cancel,
            Fault::Reap,
            Fault::Identity,
        ] {
            let inner = running();
            let launcher = Arc::new(FaultLauncher {
                inner: inner.clone(),
                fault,
            });
            let supervisor = ExecJobSupervisor::with_timeouts(
                launcher,
                Duration::from_millis(10),
                Duration::from_millis(10),
            );
            let result = tokio::time::timeout(Duration::from_secs(1), async {
                match supervisor
                    .start(job_spec(JobOperation::Write, 10_000))
                    .await
                {
                    Err(error) => {
                        let snapshot = supervisor
                            .snapshot(error.job_id.as_deref().expect("部分启动须保留可查询 ID"))
                            .await
                            .unwrap();
                        assert!(matches!(fault, Fault::Start | Fault::Identity));
                        snapshot
                    }
                    Ok(snapshot) => match fault {
                        Fault::Poll => supervisor.poll(&snapshot.job_id).await.unwrap(),
                        Fault::Cancel => supervisor.cancel(&snapshot.job_id).await.unwrap(),
                        Fault::Reap => supervisor.reap(&snapshot.job_id).await.unwrap(),
                        _ => panic!("挂起或身份不符的启动不应成功"),
                    },
                }
            })
            .await
            .expect("启动/查询/取消/回收必须有界");
            assert_eq!(result.state, JobState::Unknown);
            assert_eq!(result.attempts, 1);
            assert!(result
                .recoverable_action
                .as_deref()
                .unwrap()
                .contains("禁止自动重放"));
            assert_eq!(inner.starts.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn 生命周期_未知写结果按动作id幂等且参数变化冲突() {
        let launcher = FakeLauncher::new(
            BackendJobPoll::Disconnected {
                detail: "response lost".into(),
            },
            false,
            Ok(JobOutcome {
                code: None,
                artifacts: vec![],
                logs: vec![],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let prepared = job_spec(JobOperation::Write, 60_000);
        let started = supervisor.start(prepared.clone()).await.unwrap();
        let unknown = supervisor.poll(&started.job_id).await.unwrap();
        assert_eq!(unknown.state, JobState::Unknown);
        let duplicate = supervisor
            .start(prepare(prepared.spec.clone()))
            .await
            .unwrap();
        assert_eq!(duplicate.job_id, started.job_id);
        assert_eq!(duplicate.state, JobState::Unknown);
        let mut different = prepared.spec;
        different.command.push("different".into());
        let conflict = supervisor.start(prepare(different)).await.unwrap_err();
        assert_eq!(conflict.code, "idempotency_conflict");
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
        let reaped = supervisor.reap(&started.job_id).await.unwrap();
        assert!(reaped.reaped);
        assert_eq!(
            reaped.state,
            JobState::Unknown,
            "只确认回收、没有退出码不能编造命令成功"
        );
    }

    #[tokio::test]
    async fn 生命周期_取消失败后迟到退出零与回收不能重签成功或日志() {
        let launcher = FakeLauncher::new(
            BackendJobPoll::Running,
            true,
            Ok(JobOutcome {
                code: Some(0),
                artifacts: vec![],
                logs: vec!["late-reap-success".into()],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 60_000))
            .await
            .unwrap();
        let unknown = supervisor.cancel(&started.job_id).await.unwrap();
        assert_eq!(unknown.state, JobState::Unknown);
        assert_eq!(unknown.end_reason, Some(JobEndReason::CancelFailed));
        *launcher.poll.lock().unwrap() = BackendJobPoll::Exited {
            code: 0,
            artifacts: vec![],
            logs: vec!["late-poll-success".into()],
        };
        let polled = supervisor.poll(&started.job_id).await.unwrap();
        assert_eq!(polled.state, JobState::Unknown);
        assert_eq!(polled.end_reason, Some(JobEndReason::CancelFailed));
        assert!(polled.evidence.logs.is_empty());
        let reaped = supervisor.reap(&started.job_id).await.unwrap();
        assert_eq!(reaped.state, JobState::Unknown);
        assert!(reaped.reaped);
        assert!(reaped.evidence.logs.is_empty());
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn 生命周期_回收失败后再断连与迟到成功不能清原未知原因() {
        let launcher = FakeLauncher::new(
            BackendJobPoll::Disconnected {
                detail: "first status lost".into(),
            },
            false,
            Err("original reap lost".into()),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 60_000))
            .await
            .unwrap();
        assert_eq!(
            supervisor.poll(&started.job_id).await.unwrap().end_reason,
            Some(JobEndReason::BackendDisconnected)
        );
        assert_eq!(
            supervisor.reap(&started.job_id).await.unwrap().end_reason,
            Some(JobEndReason::ReapFailed)
        );
        assert_eq!(
            supervisor.poll(&started.job_id).await.unwrap().end_reason,
            Some(JobEndReason::ReapFailed)
        );
        *launcher.poll.lock().unwrap() = BackendJobPoll::Exited {
            code: 0,
            artifacts: vec![],
            logs: vec!["not-new-evidence".into()],
        };
        let late = supervisor.poll(&started.job_id).await.unwrap();
        assert_eq!(late.state, JobState::Unknown);
        assert_eq!(late.end_reason, Some(JobEndReason::ReapFailed));
        assert!(late.evidence.logs.is_empty());
        *launcher.reap.lock().unwrap() = Ok(JobOutcome {
            code: Some(0),
            artifacts: vec![],
            logs: vec!["not-new-reap-evidence".into()],
        });
        let reaped = supervisor.reap(&started.job_id).await.unwrap();
        assert_eq!(reaped.state, JobState::Unknown);
        assert!(reaped.reaped);
        assert!(reaped.evidence.logs.is_empty());
    }

    #[tokio::test]
    async fn 生命周期_纯查询断连仍可显式核原终态_但不重新启动() {
        let launcher = FakeLauncher::new(
            BackendJobPoll::Disconnected {
                detail: "status-only disconnect".into(),
            },
            false,
            Ok(JobOutcome {
                code: Some(0),
                artifacts: vec![],
                logs: vec![],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Read, 60_000))
            .await
            .unwrap();
        assert_eq!(
            supervisor.poll(&started.job_id).await.unwrap().state,
            JobState::Unknown
        );
        *launcher.poll.lock().unwrap() = BackendJobPoll::Exited {
            code: 0,
            artifacts: vec![],
            logs: vec!["original-status-receipt".into()],
        };
        let verified = supervisor.poll(&started.job_id).await.unwrap();
        assert_eq!(verified.state, JobState::Succeeded);
        assert_eq!(verified.evidence.logs, vec!["original-status-receipt"]);
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
        supervisor.reap(&started.job_id).await.unwrap();
    }

    #[tokio::test]
    async fn 生命周期_未知状态不撤销截止清理() {
        let launcher = FakeLauncher::new(
            BackendJobPoll::Disconnected {
                detail: "lost".into(),
            },
            false,
            Ok(JobOutcome {
                code: None,
                artifacts: vec![],
                logs: vec![],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 40))
            .await
            .unwrap();
        assert_eq!(
            supervisor.poll(&started.job_id).await.unwrap().state,
            JobState::Unknown
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            while launcher.cancels.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("断连后仍需要在截止时清理");
        assert_eq!(
            supervisor.snapshot(&started.job_id).await.unwrap().state,
            JobState::Unknown
        );
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn 生命周期_活动作业回收后不再显示running() {
        let supervisor = ExecJobSupervisor::new(running());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 60_000))
            .await
            .unwrap();
        let reaped = supervisor.reap(&started.job_id).await.unwrap();
        assert!(reaped.reaped);
        assert_eq!(reaped.state, JobState::Cancelled);
        assert!(reaped.cancel_requested);
    }

    #[tokio::test]
    async fn 生命周期_父子取消绑定与其他执行隔离() {
        let mut parent = context(&["terminal"], false, None);
        parent.authorization.allow_delegation = true;
        let child = parent
            .child("child-exec", "child-evidence", &["terminal".into()])
            .unwrap();
        let launcher = running();
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let mut spec = job_spec(JobOperation::Read, 60_000).spec;
        spec.execution = child.clone();
        let started = supervisor.start(prepare(spec)).await.unwrap();
        let other = supervisor
            .start(job_spec(JobOperation::Read, 60_000))
            .await
            .unwrap();
        let cancelled = supervisor
            .cancel_binding(&parent.cancellation.token_id)
            .await;
        assert_eq!(cancelled.len(), 1);
        let result = &cancelled[0];
        assert_eq!(result.job_id, started.job_id);
        assert_eq!(result.evidence.root_execution_id, parent.execution_id);
        assert_eq!(result.evidence.execution_id, child.execution_id);
        assert_eq!(
            result.evidence.parent_execution_id.as_deref(),
            Some(parent.execution_id.as_str())
        );
        assert_eq!(result.evidence.evidence_session_id, "child-evidence");
        assert_eq!(
            supervisor.snapshot(&other.job_id).await.unwrap().state,
            JobState::Running
        );
        assert_eq!(launcher.cancels.load(Ordering::SeqCst), 1);
        supervisor.reap(&other.job_id).await.unwrap();
    }

    #[tokio::test]
    async fn 生命周期_伪造文件证据不能推进成功() {
        let launcher = FakeLauncher::new(
            BackendJobPoll::Exited {
                code: 0,
                artifacts: vec!["https://fake.invalid/result.png".into()],
                logs: vec!["fixture log".into()],
            },
            false,
            Ok(JobOutcome {
                code: None,
                artifacts: vec![],
                logs: vec![],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher);
        let started = supervisor
            .start(job_spec(JobOperation::Read, 60_000))
            .await
            .unwrap();
        let result = supervisor.poll(&started.job_id).await.unwrap();
        assert_eq!(result.state, JobState::Unknown);
        assert_eq!(result.end_reason, Some(JobEndReason::InvalidEvidence));
        assert!(result.evidence.artifacts.is_empty());
        assert!(result.evidence.logs.contains(&"fixture log".into()));
        assert_eq!(
            supervisor.reap(&started.job_id).await.unwrap().state,
            JobState::Unknown
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 生命周期_选择后挂载路径被换成符号链接仍在启动前拒绝() {
        let project = Temp::new();
        let outside = Temp::new();
        let mount = project.0.join("mount");
        std::fs::create_dir(&mount).unwrap();
        let mut spec = job_spec(JobOperation::Write, 60_000).spec;
        spec.execution.workspace = WorkspaceBoundary::project(project.0.to_string_lossy());
        let mut req = request(spec.execution.clone());
        req.required_backend = Some("container".into());
        req.mounts.push(MountRequest {
            host_path: mount.to_string_lossy().into_owned(),
            read_only: false,
            purpose: "fixture".into(),
        });
        let registry = ExecutionBackendRegistry::builtin(false, true, false);
        let job = registry.prepare_job(&authority(&req), &req, spec).unwrap();
        std::fs::remove_dir(&mount).unwrap();
        std::os::unix::fs::symlink(&outside.0, &mount).unwrap();
        let launcher = running();
        let supervisor = ExecJobSupervisor::new(launcher.clone());
        let error = supervisor.start(job).await.unwrap_err();
        assert_eq!(error.code, "outside_project_mount");
        assert!(error.job_id.is_none());
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 耐久账本_多个监督器共用幂等键但不能改参数重发() {
        let temp = Temp::new();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let ledger = Arc::new(ledger::BackendJobLedger::open(store));
        let launcher = running();
        let first = ExecJobSupervisor::new(launcher.clone()).with_ledger(ledger.clone());
        let second = ExecJobSupervisor::new(launcher.clone()).with_ledger(ledger);
        let job = job_spec(JobOperation::Write, 60_000);
        let started = first.start(job.clone()).await.unwrap();
        assert_eq!(
            second.start(job.clone()).await.unwrap().job_id,
            started.job_id
        );
        let mut changed = job.spec.clone();
        changed.command.push("different".into());
        assert_eq!(
            second.start(prepare(changed)).await.unwrap_err().code,
            "idempotency_conflict"
        );
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
        first.cancel(&started.job_id).await.unwrap();
        first.reap(&started.job_id).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 耐久账本_另一个目录写宿主不能启动也不能覆盖原账本() {
        let temp = Temp::new();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let owner = Arc::new(ledger::BackendJobLedger::open(store.clone()));
        let blocked = Arc::new(ledger::BackendJobLedger::open(store));
        let launcher = running();
        let supervisor = ExecJobSupervisor::new(launcher.clone()).with_ledger(blocked);
        assert_eq!(
            supervisor
                .start(job_spec(JobOperation::Write, 1000))
                .await
                .unwrap_err()
                .code,
            "backend_commit_unconfirmed"
        );
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
        assert!(owner.snapshots("sess-exec").unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 耐久账本_丢弃启动future保留未知且新根不能清除() {
        let temp = Temp::new();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let ledger = Arc::new(ledger::BackendJobLedger::open(store));
        let inner = running();
        let launcher = Arc::new(FaultLauncher {
            inner: inner.clone(),
            fault: Fault::Start,
        });
        let supervisor = ExecJobSupervisor::new(launcher).with_ledger(ledger.clone());
        let start = supervisor.start(job_spec(JobOperation::Write, 60_000));
        assert!(tokio::time::timeout(Duration::from_millis(10), start)
            .await
            .is_err());
        let preserved = ledger.snapshots("sess-exec").unwrap();
        assert_eq!(preserved.len(), 1);
        assert_eq!(preserved[0].state, JobState::Unknown);
        assert_eq!(preserved[0].attempts, 1);
        assert_eq!(
            supervisor
                .start(job_spec(JobOperation::Read, 60_000))
                .await
                .unwrap_err()
                .code,
            "backend_commit_unconfirmed"
        );
        supervisor.cancel(&preserved[0].job_id).await.unwrap();
        assert_eq!(
            supervisor.reap(&preserved[0].job_id).await.unwrap().state,
            JobState::Unknown
        );
        assert_eq!(inner.starts.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 耐久账本_完整重开保留未知与会话过滤不自动重放() {
        let temp = Temp::new();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let ledger = Arc::new(ledger::BackendJobLedger::open(store.clone()));
        let launcher = running();
        let supervisor = ExecJobSupervisor::new(launcher.clone()).with_ledger(ledger.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 60_000))
            .await
            .unwrap();
        ledger.abandon(&started.job_id);
        supervisor.cancel(&started.job_id).await.unwrap();
        supervisor.reap(&started.job_id).await.unwrap();
        drop(supervisor);
        tokio::task::yield_now().await; // Allow the finished deadline owner to release its handle.
        drop(ledger);
        let reopened = Arc::new(ledger::BackendJobLedger::open(store));
        assert!(reopened.snapshots("other-session").unwrap().is_empty());
        assert_eq!(
            reopened.snapshots("sess-exec").unwrap()[0].state,
            JobState::Unknown
        );
        let next = ExecJobSupervisor::new(launcher.clone()).with_ledger(reopened);
        assert_eq!(
            next.start(job_spec(JobOperation::Write, 60_000))
                .await
                .unwrap_err()
                .code,
            "backend_commit_unconfirmed"
        );
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 耐久账本_坏文件不伪造空列表也不启动() {
        let temp = Temp::new();
        std::fs::create_dir(temp.0.join("execution_backend")).unwrap();
        std::fs::write(temp.0.join("execution_backend/jobs.json"), b"{half").unwrap();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let ledger = Arc::new(ledger::BackendJobLedger::open(store));
        assert!(ledger.snapshots("sess-exec").is_err());
        let launcher = running();
        let supervisor = ExecJobSupervisor::new(launcher.clone()).with_ledger(ledger);
        assert_eq!(
            supervisor
                .start(job_spec(JobOperation::Write, 1000))
                .await
                .unwrap_err()
                .code,
            "backend_commit_unconfirmed"
        );
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 耐久账本_终态证据结构损坏时整账本不可读且不启动() {
        let temp = Temp::new();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let ledger = Arc::new(ledger::BackendJobLedger::open(store.clone()));
        let launcher = running();
        let supervisor = ExecJobSupervisor::new(launcher.clone()).with_ledger(ledger.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 60_000))
            .await
            .unwrap();
        let mut persisted = serde_json::to_value(store.execution_backend_jobs().unwrap()).unwrap();
        persisted["jobs"][&started.job_id]["snapshot"]["state"] = serde_json::json!("succeeded");
        persisted["jobs"][&started.job_id]["snapshot"]["reaped"] = serde_json::json!(true);
        persisted["jobs"][&started.job_id]["snapshot"]["endReason"] = serde_json::Value::Null;
        persisted["jobs"][&started.job_id]["snapshot"]["error"] = serde_json::Value::Null;
        persisted["jobs"][&started.job_id]["snapshot"]["recoverableAction"] =
            serde_json::Value::Null;
        let persisted: ledger::PersistedJobs = serde_json::from_value(persisted).unwrap();
        drop(supervisor);
        drop(ledger);
        let restart = Temp::new();
        let restored = Arc::new(crate::store::Store::open(&restart.0).unwrap());
        let owner = restored
            .acquire_service_owner(crate::store::ServiceOwner::ExecutionBackend)
            .unwrap();
        restored.save_execution_backend_jobs(&persisted).unwrap();
        drop(owner);
        let reopened = Arc::new(ledger::BackendJobLedger::open(restored));
        assert!(reopened.snapshots("sess-exec").is_err());
        let next = ExecJobSupervisor::new(launcher.clone()).with_ledger(reopened);
        assert_eq!(
            next.start(job_spec(JobOperation::Write, 60_000))
                .await
                .unwrap_err()
                .code,
            "backend_commit_unconfirmed"
        );
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 耐久账本_原目录丢失文件不重建空账本或启动() {
        let temp = Temp::new();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let ledger = Arc::new(ledger::BackendJobLedger::open(store.clone()));
        assert!(ledger.snapshots("sess-exec").unwrap().is_empty());
        drop(ledger);
        std::fs::remove_file(temp.0.join("execution_backend/jobs.json")).unwrap();
        let ledger = Arc::new(ledger::BackendJobLedger::open(store));
        assert!(ledger.snapshots("sess-exec").is_err());
        let launcher = running();
        let supervisor = ExecJobSupervisor::new(launcher.clone()).with_ledger(ledger);
        assert_eq!(
            supervisor
                .start(job_spec(JobOperation::Write, 60_000))
                .await
                .unwrap_err()
                .code,
            "backend_commit_unconfirmed"
        );
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 0);
        assert!(!temp.0.join("execution_backend/jobs.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 及时耐久退出在截止后回收不撤销旧证据但不交付新产物() {
        let temp = Temp::new();
        let ledger = Arc::new(ledger::BackendJobLedger::open(Arc::new(
            crate::store::Store::open(temp.0.join("data")).unwrap(),
        )));
        let timely = temp.0.join("timely.txt").display().to_string();
        let late = temp.0.join("late-cleanup.txt").display().to_string();
        std::fs::write(&timely, b"timely evidence").unwrap();
        std::fs::write(&late, b"late cleanup evidence").unwrap();
        let launcher = FakeLauncher::new(
            BackendJobPoll::Exited {
                code: 0,
                artifacts: vec![timely.clone()],
                logs: vec![],
            },
            false,
            Ok(JobOutcome {
                code: Some(0),
                artifacts: vec![late],
                logs: vec![],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher).with_ledger(ledger);
        let mut spec = job_spec(JobOperation::Read, 60_000).spec;
        spec.execution.workspace = WorkspaceBoundary::project(temp.0.to_string_lossy());
        let started = supervisor.start(prepare(spec)).await.unwrap();
        let finished = supervisor.poll(&started.job_id).await.unwrap();
        assert_eq!(finished.state, JobState::Succeeded);
        assert_eq!(finished.evidence.artifacts, vec![timely]);
        // 只前移监督器单调截止，避免依赖真实sleep或后端/模型。
        let record = supervisor.record(&started.job_id).unwrap();
        record.lock().await.deadline = tokio::time::Instant::now();
        let reaped = supervisor.reap(&started.job_id).await.unwrap();
        assert!(reaped.reaped);
        assert_eq!(reaped.state, JobState::Succeeded);
        assert_eq!(reaped.evidence, finished.evidence);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 耐久_drop屏障覆盖内存中先前完成状态_所有快捷返回保持未知() {
        let temp = Temp::new();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let ledger = Arc::new(ledger::BackendJobLedger::open(store));
        let launcher = FakeLauncher::new(
            BackendJobPoll::Exited {
                code: 0,
                artifacts: vec![],
                logs: vec![],
            },
            false,
            Ok(JobOutcome {
                code: Some(0),
                artifacts: vec![],
                logs: vec![],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone()).with_ledger(ledger.clone());
        let started = supervisor
            .start(job_spec(JobOperation::Write, 60_000))
            .await
            .unwrap();
        assert_eq!(
            supervisor.poll(&started.job_id).await.unwrap().state,
            JobState::Succeeded
        );
        // Simulate a publication/cleanup future being dropped after a local
        // terminal observation but before full resource reclamation.
        let view = ledger.publication_view(&started.job_id).unwrap();
        ledger.abandon(&started.job_id);
        drop(view);
        for snapshot in [
            supervisor.poll(&started.job_id).await.unwrap(),
            supervisor.cancel(&started.job_id).await.unwrap(),
            supervisor.reap(&started.job_id).await.unwrap(),
        ] {
            assert_eq!(snapshot.state, JobState::Unknown);
            assert_eq!(
                snapshot.end_reason,
                Some(JobEndReason::PersistenceUnconfirmed)
            );
        }
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 结果事件同步阻塞也计入原截止_投影不泄漏瞬时成功或新证据() {
        let temp = Temp::new();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let ledger = Arc::new(ledger::BackendJobLedger::open(store));
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = events.clone();
        let block = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let delay = block.clone();
        let during = ledger.clone();
        let launcher = FakeLauncher::new(
            BackendJobPoll::Exited {
                code: 0,
                artifacts: vec![],
                logs: vec!["unpublished result".into()],
            },
            false,
            Ok(JobOutcome {
                code: Some(0),
                artifacts: vec![],
                logs: vec![],
            }),
        );
        let supervisor = ExecJobSupervisor::new(launcher.clone())
            .with_ledger(ledger.clone())
            .with_publication_observer(Arc::new(move |notice| {
                let payload = serde_json::to_value(notice).unwrap();
                for field in [
                    "state",
                    "endReason",
                    "evidence",
                    "logs",
                    "artifacts",
                    "summary",
                ] {
                    assert!(payload.get(field).is_none(), "{field}");
                }
                assert_eq!(payload["publicationPrepared"], true);
                assert_eq!(payload["responseDelivered"], false);
                observed.lock().unwrap().push(notice.clone());
                if delay.swap(false, Ordering::SeqCst) {
                    assert!(during
                        .snapshots("sess-exec")
                        .unwrap()
                        .iter()
                        .all(|snapshot| snapshot.state != JobState::Succeeded
                            && snapshot.evidence.logs.is_empty()));
                    std::thread::sleep(Duration::from_millis(30));
                }
                Ok(())
            }));
        let started = supervisor
            .start(job_spec(JobOperation::Write, 60_000))
            .await
            .unwrap();
        let record = supervisor.record(&started.job_id).unwrap();
        record.lock().await.deadline = tokio::time::Instant::now() + Duration::from_millis(15);
        block.store(true, Ordering::SeqCst);
        let result = supervisor.poll(&started.job_id).await.unwrap();
        assert_eq!(result.state, JobState::Unknown);
        assert!(result.evidence.logs.is_empty());
        assert_eq!(
            ledger.snapshots("sess-exec").unwrap()[0].state,
            JobState::Unknown
        );
        assert!(events.lock().unwrap().len() >= 2);
        supervisor.reap(&started.job_id).await.unwrap();
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 候选事件失败或账本中途丢失不返回缓存终态_不重启作业() {
        for fault in ["event", "ledger", "lock"] {
            let temp = Temp::new();
            let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
            let ledger = Arc::new(ledger::BackendJobLedger::open(store));
            let launcher = FakeLauncher::new(
                BackendJobPoll::Exited {
                    code: 0,
                    artifacts: vec![],
                    logs: vec!["must not leak".into()],
                },
                false,
                Ok(JobOutcome {
                    code: Some(0),
                    artifacts: vec![],
                    logs: vec![],
                }),
            );
            let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let failing = fail.clone();
            let supervisor = ExecJobSupervisor::new(launcher.clone())
                .with_ledger(ledger.clone())
                .with_publication_observer(Arc::new(move |_| {
                    if failing.load(Ordering::SeqCst) {
                        Err("隔离候选事件故障".into())
                    } else {
                        Ok(())
                    }
                }));
            let started = supervisor
                .start(job_spec(JobOperation::Write, 60_000))
                .await
                .unwrap();
            if fault == "event" {
                fail.store(true, Ordering::SeqCst);
            } else {
                assert_eq!(
                    supervisor.poll(&started.job_id).await.unwrap().state,
                    JobState::Succeeded
                );
                std::fs::remove_file(temp.0.join("execution_backend").join(if fault == "lock" {
                    "owner.lock"
                } else {
                    "jobs.json"
                }))
                .unwrap();
            }
            let result = supervisor.poll(&started.job_id).await.unwrap();
            assert_eq!(result.state, JobState::Unknown);
            assert_eq!(
                result.end_reason,
                Some(JobEndReason::PersistenceUnconfirmed)
            );
            if fault == "event" {
                assert!(result.evidence.logs.is_empty());
            }
            for snapshot in supervisor.list().await {
                assert_eq!(snapshot.state, JobState::Unknown);
            }
            assert_eq!(
                supervisor.snapshot(&started.job_id).await.unwrap().state,
                JobState::Unknown
            );
            assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
            if fault != "event" {
                assert!(ledger.snapshots("sess-exec").is_err());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 发布候选在最终复核前被放弃_幂等读取与未知视图不泄漏新证据() {
        let temp = Temp::new();
        let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
        let ledger = Arc::new(ledger::BackendJobLedger::open(store));
        let launcher = running();
        let supervisor = ExecJobSupervisor::new(launcher.clone()).with_ledger(ledger.clone());
        let prepared = job_spec(JobOperation::Write, 60_000);
        let started = supervisor.start(prepared.clone()).await.unwrap();
        let mut candidate = started.clone();
        candidate.state = JobState::Succeeded;
        candidate.reaped = true;
        candidate.end_reason = Some(JobEndReason::Completed);
        candidate.evidence.logs.push("UNDELIVERED-CANDIDATE".into());
        candidate.summary = "UNDELIVERED-SUMMARY".into();
        let view = ledger.publication_view(&started.job_id).unwrap();
        ledger.publish(&candidate).unwrap();
        let duplicate = supervisor.start(prepared).await.unwrap();
        assert_eq!(duplicate.state, started.state);
        assert_eq!(duplicate.evidence, started.evidence);
        ledger.abandon(&started.job_id);
        drop(view);
        let unknown = ledger.snapshot(&started.job_id).unwrap().unwrap();
        assert_eq!(unknown.state, JobState::Unknown);
        assert_eq!(
            unknown.end_reason,
            Some(JobEndReason::PersistenceUnconfirmed)
        );
        assert_eq!(
            unknown.evidence, started.evidence,
            "候选未完成发布，未知屏障只能保留之前确认的证据"
        );
        assert_eq!(unknown.summary, started.summary);
        assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 耐久候选未最终确认时崩溃重开仍未知_已确认终态才可恢复读取() {
        for confirm in [false, true] {
            let temp = Temp::new();
            let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
            let ledger = Arc::new(ledger::BackendJobLedger::open(store.clone()));
            let launcher = running();
            let supervisor = ExecJobSupervisor::new(launcher.clone()).with_ledger(ledger.clone());
            let started = supervisor
                .start(job_spec(JobOperation::Write, 60_000))
                .await
                .unwrap();
            let mut candidate = started.clone();
            candidate.state = JobState::Succeeded;
            candidate.reaped = true;
            candidate.end_reason = Some(JobEndReason::Completed);
            candidate.summary = "candidate-summary".into();
            candidate.evidence.logs.push("candidate-log".into());
            let mut view = ledger.publication_view(&started.job_id).unwrap();
            ledger.publish(&candidate).unwrap();
            assert_eq!(ledger.snapshot(&started.job_id).unwrap().unwrap(), started);
            if confirm {
                view.confirm(&candidate).unwrap();
            }
            // 在guard补写前截取磁盘阶段，模拟真正崩溃而不是正常Drop清理后的重开。
            let persisted = store.execution_backend_jobs().unwrap();
            drop(view);
            let restart = Temp::new();
            let restored = Arc::new(crate::store::Store::open(&restart.0).unwrap());
            let owner = restored
                .acquire_service_owner(crate::store::ServiceOwner::ExecutionBackend)
                .unwrap();
            restored.save_execution_backend_jobs(&persisted).unwrap();
            drop(owner);
            let reopened = ledger::BackendJobLedger::open(restored);
            let shown = reopened.snapshot(&started.job_id).unwrap().unwrap();
            if confirm {
                assert_eq!(shown, candidate);
            } else {
                assert_eq!(shown.state, JobState::Unknown);
                assert_eq!(shown.end_reason, Some(JobEndReason::PersistenceUnconfirmed));
                assert_eq!(shown.evidence, started.evidence);
                assert_eq!(shown.summary, started.summary);
                let mut next = started.clone();
                next.job_id = "different-job".into();
                next.operation_id = "different-operation".into();
                assert!(
                    reopened.admit(&next, &"b".repeat(64)).is_err(),
                    "重开不清除未确认发布屏障"
                );
            }
            assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn 后端宿主绑定摘要不随普通输入变化_归档退役和证据改绑均使原绑定失效() {
        let temp = Temp::new();
        std::fs::create_dir_all(temp.0.join("workspace")).unwrap();
        let mut cfg = crate::config::ExmConfig::load(&temp.0);
        cfg.use_mock = true;
        cfg.memory_enabled = false;
        cfg.mcp_servers.clear();
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        cfg.data_dir = temp.0.join("data");
        cfg.workspace_root = temp.0.join("workspace");
        cfg.agents_dir = temp.0.join("registry");
        cfg.memory_md_path = temp.0.join("workspace/MEMORY.md");
        let core = Arc::new(crate::Core::with_config(cfg).unwrap());
        let root = core
            .create_session_for_target_in(
                "original backend source",
                &core.registry.active_scope(),
                Some(
                    temp.0
                        .join("workspace")
                        .canonicalize()
                        .unwrap()
                        .display()
                        .to_string(),
                ),
            )
            .unwrap();
        let child = core
            .store
            .create_child_session(&root.id, "original evidence")
            .unwrap();
        let host = CoreJobHost {
            core: Arc::downgrade(&core),
            tools: Arc::downgrade(&core.orchestrator().tools),
            registration: None,
        };
        let mut prepared = job_spec(JobOperation::Read, 60_000);
        prepared.spec.execution.session_id = root.id.clone();
        prepared.spec.execution.evidence_session_id = child.id.clone();
        prepared.spec.execution.workspace =
            WorkspaceBoundary::project(root.workspace.as_deref().unwrap());
        let original = host.source_binding(&prepared).unwrap();
        prepared.source_binding = Some(original.clone());
        core.store
            .add_message(
                &root.id,
                crate::types::MessageRole::User,
                None,
                vec![crate::types::Statement::new(
                    crate::types::SpeechTag::要求,
                    "Ordinary steering must not interrupt an active backend.",
                )],
            )
            .unwrap();
        core.store
            .update_session_title(&root.id, "presentation-only rename")
            .unwrap();
        assert_eq!(host.source_binding(&prepared).unwrap(), original);
        let mut changed = child.clone();
        changed.memory_partition = Some("different-private-scope".into());
        core.store.insert_session(&changed).unwrap();
        assert_ne!(host.source_binding(&prepared).unwrap(), original);
        changed.parent_session = Some("different-root".into());
        core.store.insert_session(&changed).unwrap();
        assert!(host.source_binding(&prepared).is_err());
        core.store.insert_session(&child).unwrap();
        core.store.set_session_archived(&root.id, true).unwrap();
        assert!(host.source_binding(&prepared).is_err());
        core.store.set_session_archived(&root.id, false).unwrap();
        assert_ne!(
            host.source_binding(&prepared).unwrap(),
            original,
            "来源恢复相同字段不复活旧后端owner"
        );
        crate::media_delivery::sources::retire(
            &crate::fsdb::FsDb::open(core.store.root()).unwrap(),
            &root.id,
        )
        .unwrap();
        assert!(host.source_binding(&prepared).is_err());
    }

    struct LateLauncher {
        inner: Arc<FakeLauncher>,
        phase: u8,
    }
    // 留出正常准入时间，再以非让出式等待跨越真实截止。Windows 的定时器
    // 粒度可能超过原来的 15ms，不能让夹具在进入目标回调前就耗尽预算。
    const LATE_RECEIPT_TIMEOUT_MS: u64 = 1_000;
    const LATE_RECEIPT_DELAY: Duration = Duration::from_millis(1_100);
    #[async_trait::async_trait]
    impl BackendLauncher for LateLauncher {
        fn backend_id(&self) -> &str {
            "container"
        }
        async fn start(&self, job: &PreparedJob, id: &str) -> Result<BackendJobHandle, String> {
            // Deliberately non-yielding: an async timeout alone cannot reject
            // a future that returns Ready only after its wall-clock deadline.
            if self.phase == 0 {
                std::thread::sleep(LATE_RECEIPT_DELAY);
            }
            self.inner.start(job, id).await
        }
        async fn poll(&self, _: &BackendJobHandle) -> BackendJobPoll {
            if self.phase == 1 {
                std::thread::sleep(LATE_RECEIPT_DELAY);
            }
            BackendJobPoll::Exited {
                code: 0,
                artifacts: vec![],
                logs: vec!["LATE-POLL-EVIDENCE".into()],
            }
        }
        async fn cancel(&self, handle: &BackendJobHandle) -> Result<(), String> {
            self.inner.cancel(handle).await
        }
        async fn reap(&self, _: &BackendJobHandle) -> Result<JobOutcome, String> {
            if self.phase == 2 {
                std::thread::sleep(LATE_RECEIPT_DELAY);
            }
            Ok(JobOutcome {
                code: Some(0),
                artifacts: vec![],
                logs: vec!["LATE-REAP-EVIDENCE".into()],
            })
        }
    }

    #[tokio::test]
    async fn 截止后非让出式启动_轮询_回收回执不能交付迟到成功或新证据() {
        for phase in 0..3 {
            let inner = running();
            let supervisor = ExecJobSupervisor::new(Arc::new(LateLauncher {
                inner: inner.clone(),
                phase,
            }));
            let started = supervisor
                .start(job_spec(JobOperation::Write, LATE_RECEIPT_TIMEOUT_MS))
                .await
                .unwrap();
            let result = match phase {
                0 => started,
                1 => supervisor.poll(&started.job_id).await.unwrap(),
                _ => supervisor.reap(&started.job_id).await.unwrap(),
            };
            assert_ne!(result.state, JobState::Succeeded);
            assert!(result.evidence.artifacts.is_empty());
            assert!(result.evidence.logs.is_empty());
            assert_eq!(inner.starts.load(Ordering::SeqCst), 1);
            assert!(inner.cancels.load(Ordering::SeqCst) >= 1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 内存与耐久幂等都绑定完整请求而不仅是启动命令() {
        for durable in [false, true] {
            let temp = Temp::new();
            let launcher = running();
            let mut supervisor = ExecJobSupervisor::new(launcher.clone());
            if durable {
                let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
                supervisor =
                    supervisor.with_ledger(Arc::new(ledger::BackendJobLedger::open(store)));
            }
            let prepared = job_spec(JobOperation::Write, 60_000);
            let started = supervisor.start(prepared.clone()).await.unwrap();
            let mut changed = prepared.clone();
            changed.request.preferred = vec!["container".into()];
            assert_eq!(
                changed.spec, prepared.spec,
                "启动命令未变，但完整选择请求变化"
            );
            assert_eq!(
                supervisor.start(changed).await.unwrap_err().code,
                "idempotency_conflict"
            );
            assert_eq!(
                supervisor.start(prepared).await.unwrap().job_id,
                started.job_id
            );
            assert_eq!(launcher.starts.load(Ordering::SeqCst), 1);
            supervisor.cancel(&started.job_id).await.unwrap();
            supervisor.reap(&started.job_id).await.unwrap();
        }
    }
}
