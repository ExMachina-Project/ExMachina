//! 出站材料白名单与固定目标 HTTP 请求构建。不读任意路径，不获取其他成员历史，
//! 不将凭据混入 JSON；材料解析和凭据仍由原 owner 提供。本模块不会主动发送请求。
//! 请求构建不能替代 grant/计划审批/根预算；真正外发前仍须重验当前授权及取消。

#[cfg(all(test, unix))]
use super::authorization::{ConnectionActorTarget, ConnectionGrant, ConnectionOperationOwner};
use super::capability::{DataDestination, MAX_CAPABILITY_PAYLOAD_BYTES};
#[cfg(all(test, unix))]
use super::identity::{ConnectionKind, RegistrationBinding};
#[cfg(all(test, unix))]
use super::registration_store::{ConnectionRegistrationStore, CredentialReference};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
#[cfg(all(test, unix))]
use std::net::{IpAddr, SocketAddr};
#[cfg(all(test, unix))]
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundMaterialKind {
    Document,
    ProjectFile,
    Artifact,
    SessionHistory,
    MemberHistory,
    PrivateMemory,
}

/// 引用必须来自宿主资源服务，不接受 URL、路径、环境变量名、凭据或通用查询。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutboundMaterialAllowance {
    pub kind: OutboundMaterialKind,
    pub reference: String,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutboundPolicy {
    pub destination: DataDestination,
    pub purpose_ref: String,
    /// 仅准许声明的顶层参数；"$" 表示整个非对象根输入，不能和其他字段并用。
    pub argument_fields: BTreeSet<String>,
    pub materials: BTreeMap<String, OutboundMaterialAllowance>,
    pub max_payload_bytes: u64,
}
impl OutboundPolicy {
    pub fn validate(&self) -> Result<()> {
        reference(&self.purpose_ref)?;
        ensure!(
            (1..=MAX_CAPABILITY_PAYLOAD_BYTES).contains(&self.max_payload_bytes)
                && self.argument_fields.len() + self.materials.len() <= 64,
            "出站白名单或字节上限无效"
        );
        if let DataDestination::Remote {
            endpoint_ref,
            account_ref,
        } = &self.destination
        {
            reference(endpoint_ref)?;
            reference(account_ref)?;
        }
        for field in self.argument_fields.iter().chain(self.materials.keys()) {
            if field != "$" {
                reference(field)?;
            }
        }
        ensure!(
            self.argument_fields
                .iter()
                .all(|field| !self.materials.contains_key(field)),
            "参数与材料字段重复"
        );
        if self.argument_fields.contains("$") || self.materials.contains_key("$") {
            ensure!(
                self.argument_fields.len() + self.materials.len() == 1,
                "根输入不能与对象字段混合"
            );
        }
        for material in self.materials.values() {
            reference(&material.reference)?;
            ensure!(
                (1..=self.max_payload_bytes).contains(&material.max_bytes),
                "材料字节上限无效"
            );
        }
        Ok(())
    }
}

/// 远端可以提出非秘密材料引用，但不会因此拥有读取权。解析器须再次执行来源读权限。
#[cfg(all(test, unix))]
pub(crate) enum OutboundField {
    Argument(Value),
    Material {
        kind: OutboundMaterialKind,
        reference: String,
    },
}

/// 元数据由原服务读取，不采纳模型/外部回调自报的 project/session/member。
#[cfg(all(test, unix))]
pub(crate) enum OutboundMaterialScope {
    Project {
        project_id: String,
    },
    Session {
        project_id: String,
        session_id: String,
    },
    Member {
        project_id: String,
        session_id: String,
        member_instance_id: String,
    },
    PrivateMemory {
        project_id: String,
        target: ConnectionActorTarget,
    },
}
#[cfg(all(test, unix))]
pub(crate) struct ResolvedOutboundMaterial {
    pub kind: OutboundMaterialKind,
    pub reference: String,
    pub scope: OutboundMaterialScope,
    pub content: Value,
}
#[cfg(all(test, unix))]
pub(crate) trait OutboundMaterialSource {
    /// 对 ProjectFile 必须使用原文件服务的项目根/符号链接校验；不能直接 read 模型路径。
    /// 此方法只会在本次 grant 的独立外发白名单已通过后被调用。
    fn resolve(
        &self,
        owner: &ConnectionOperationOwner,
        allowance: &OutboundMaterialAllowance,
    ) -> Result<ResolvedOutboundMaterial>;
}

#[cfg(all(test, unix))]
fn check_scope(
    material: &ResolvedOutboundMaterial,
    owner: &ConnectionOperationOwner,
) -> Result<()> {
    let matches = match (&material.kind, &material.scope) {
        (
            OutboundMaterialKind::Document | OutboundMaterialKind::ProjectFile,
            OutboundMaterialScope::Project { project_id },
        ) => project_id == &owner.project_id,
        (
            OutboundMaterialKind::Artifact | OutboundMaterialKind::SessionHistory,
            OutboundMaterialScope::Session {
                project_id,
                session_id,
            },
        ) => project_id == &owner.project_id && session_id == &owner.session_id,
        (
            OutboundMaterialKind::MemberHistory,
            OutboundMaterialScope::Member {
                project_id,
                session_id,
                member_instance_id,
            },
        ) => {
            project_id == &owner.project_id
                && session_id == &owner.session_id
                && owner.member_instance_id.as_ref() == Some(member_instance_id)
        }
        (
            OutboundMaterialKind::PrivateMemory,
            OutboundMaterialScope::PrivateMemory { project_id, target },
        ) => project_id == &owner.project_id && target == &owner.target,
        _ => false,
    };
    ensure!(matches, "出站材料跨项目、会话或成员，或来源类型不匹配");
    Ok(())
}

/// 无 Debug/Serialize，不能作为模型上下文、审计/事件正文或公开快照输出。
#[cfg(all(test, unix))]
pub(crate) struct OutboundPayload {
    binding: RegistrationBinding,
    // 已解析正文只能归原 grant 使用；同能力/目的地不代表另一 grant 也准许这些材料。
    authorization_revision: String,
    destination: DataDestination,
    purpose_ref: String,
    body: Vec<u8>,
}
#[cfg(all(test, unix))]
impl OutboundPayload {
    /// 仅供账本私有 HMAC 使用，禁止发送到审计/事件/目录；绑定真实外发正文而非材料名称。
    pub(crate) fn effective_parameters(
        &self,
        association: &super::operation_state::OperationAssociation,
    ) -> Result<Value> {
        ensure!(
            self.binding == association.binding,
            "外发材料不是该操作的原登记"
        );
        Ok(
            serde_json::json!({ "destination": self.destination, "purposeRef": self.purpose_ref,
            "payload": serde_json::from_slice::<Value>(&self.body)? }),
        )
    }

    pub(crate) fn matches_input(
        &self,
        association: &super::operation_state::OperationAssociation,
        input: &Value,
        destination: &DataDestination,
    ) -> Result<()> {
        ensure!(
            self.binding == association.binding
                && self.authorization_revision == association.authorization_revision,
            "已解析出站材料不属于原 grant，不能借另一授权搬用正文"
        );
        ensure!(
            &self.destination == destination
                && serde_json::from_slice::<Value>(&self.body)? == *input,
            "能力预检与实际外发材料不一致"
        );
        Ok(())
    }

    pub(crate) fn len(&self) -> u64 {
        self.body.len() as u64
    }
}

/// 先检查所有字段/材料请求，再调用原来源；未知字段不静默删掉后继续外发。
/// 这是构建步骤而非授权票据，grant 的当前状态仍须在实际发送准入时重检。
#[cfg(all(test, unix))]
pub(crate) fn prepare_outbound(
    grant: &ConnectionGrant,
    owner: &ConnectionOperationOwner,
    destination: &DataDestination,
    purpose_ref: &str,
    fields: &BTreeMap<String, OutboundField>,
    materials: &dyn OutboundMaterialSource,
    now_ms: u64,
) -> Result<OutboundPayload> {
    ensure!(
        grant.active_at(now_ms) && &grant.request().owner == owner,
        "出站 grant 已失效或归属不匹配"
    );
    let policy = grant
        .request()
        .outbound_policies
        .iter()
        .find(|policy| &policy.destination == destination && policy.purpose_ref == purpose_ref)
        .context("未授权此出站目的地或用途")?;
    policy.validate()?;
    ensure!(fields.len() <= 64, "出站字段数量超限");
    if fields.contains_key("$") {
        ensure!(fields.len() == 1, "根输入不能与其他字段混合");
    }
    for (field, value) in fields {
        match value {
            OutboundField::Argument(value) => {
                ensure!(
                    policy.argument_fields.contains(field),
                    "未授权的出站参数字段"
                );
                encode_bounded(value, policy.max_payload_bytes)?;
            }
            OutboundField::Material { kind, reference } => {
                let allowed = policy
                    .materials
                    .get(field)
                    .context("未授权文档或材料外发")?;
                ensure!(
                    allowed.kind == *kind && allowed.reference == *reference,
                    "材料引用与出站白名单不匹配"
                );
            }
        }
    }
    let mut values = serde_json::Map::new();
    let mut remaining = policy.max_payload_bytes;
    for (field, value) in fields {
        let content = match value {
            OutboundField::Argument(value) => value.clone(),
            OutboundField::Material { .. } => {
                let allowed = &policy.materials[field];
                let material = materials.resolve(owner, allowed)?;
                ensure!(
                    material.kind == allowed.kind && material.reference == allowed.reference,
                    "来源返回了另一份材料"
                );
                check_scope(&material, owner)?;
                encode_bounded(&material.content, allowed.max_bytes)?;
                material.content
            }
        };
        let size = encode_bounded(&content, remaining)?.len() as u64;
        remaining = remaining.checked_sub(size).context("出站材料合计超限")?;
        values.insert(field.clone(), content);
    }
    let value = if fields.contains_key("$") {
        values.remove("$").context("缺少根输入")?
    } else {
        Value::Object(values)
    };
    grant.request().capability.validate_input(&value)?;
    let body = encode_bounded(&value, policy.max_payload_bytes)?;
    Ok(OutboundPayload {
        binding: grant.request().binding.clone(),
        authorization_revision: grant.authorization_revision(),
        destination: destination.clone(),
        purpose_ref: purpose_ref.into(),
        body,
    })
}

struct BoundedBytes {
    bytes: Vec<u8>,
    remaining: u64,
}
impl Write for BoundedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "出站载荷超限"));
        }
        self.remaining -= bytes.len() as u64;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub(super) fn encode_bounded(value: &Value, max_bytes: u64) -> Result<Vec<u8>> {
    ensure!(
        (1..=MAX_CAPABILITY_PAYLOAD_BYTES).contains(&max_bytes),
        "出站字节上限无效"
    );
    let mut writer = BoundedBytes {
        bytes: Vec::new(),
        remaining: max_bytes,
    };
    serde_json::to_writer(&mut writer, value).context("出站材料大小或格式无效")?;
    Ok(writer.bytes)
}

/// 无公网降级模式。loopback 例外仅用于明确批准的参考服务；设备协议不经过此桥。
#[derive(Clone, Copy)]
#[cfg(all(test, unix))]
pub(crate) enum HttpEndpointTransport {
    Https,
    LoopbackReference,
}
#[cfg(all(test, unix))]
pub(crate) struct ApprovedHttpEndpoint {
    binding: RegistrationBinding,
    destination: DataDestination,
    url: reqwest::Url,
    addresses: Vec<SocketAddr>,
    transport: HttpEndpointTransport,
    expires_at_ms: u64,
}
#[cfg(all(test, unix))]
impl ApprovedHttpEndpoint {
    /// addresses 由显式受限 probe/enroll 的解析结果提供；加载/浏览时不做 DNS。
    /// 所有解析地址都须在批准范围，随后固定到 client，避免发送时再解析/代理漂移。
    pub(crate) fn new(
        binding: RegistrationBinding,
        destination: DataDestination,
        url: &str,
        addresses: Vec<SocketAddr>,
        transport: HttpEndpointTransport,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<Self> {
        ensure!(
            binding.connection().kind() != ConnectionKind::Device,
            "设备必须委托设备服务，不能使用软件 HTTP 桥"
        );
        let DataDestination::Remote {
            endpoint_ref,
            account_ref,
        } = &destination
        else {
            anyhow::bail!("HTTP 需要独立远端目的地");
        };
        reference(endpoint_ref)?;
        reference(account_ref)?;
        ensure!(
            account_ref == binding.source().scope().account_id(),
            "端点账户与来源不一致"
        );
        let url = reqwest::Url::parse(url).context("批准端点无效")?;
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "端点不得含用户信息、凭据查询或片段"
        );
        let host = url.host_str().context("批准端点缺少主机")?;
        let literal = host.trim_matches(['[', ']']).parse::<IpAddr>().ok();
        let port = url.port_or_known_default().context("批准端点缺少端口")?;
        ensure!(
            port > 0
                && (1..=8).contains(&addresses.len())
                && now_ms > 0
                && expires_at_ms > now_ms
                && expires_at_ms - now_ms <= 10 * 60 * 1000,
            "端点期限、端口或地址数量无效"
        );
        for address in &addresses {
            ensure!(
                address.port() == port && literal.is_none_or(|ip| ip == address.ip()),
                "解析地址与批准主机或端口不符"
            );
            match transport {
                HttpEndpointTransport::Https => ensure!(
                    url.scheme() == "https" && public_address(address.ip()),
                    "公网软件端点须使用 HTTPS 和公网地址"
                ),
                HttpEndpointTransport::LoopbackReference => ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && literal.is_some_and(|ip| ip.is_loopback())
                        && address.ip().is_loopback(),
                    "本地参考例外不能扩大到非 loopback"
                ),
            }
        }
        Ok(Self {
            binding,
            destination,
            url,
            addresses,
            transport,
            expires_at_ms,
        })
    }

    /// 原凭据服务签发短期 lease；这里只检查引用匹配并放入敏感 HTTP 头，不进入正文。
    /// 返回未发送请求。禁止跟随重定向、系统代理、无效证书或模型提供的新 URL。
    pub(crate) fn build_post(
        &self,
        payload: &OutboundPayload,
        credential: Option<&HttpCredentialLease>,
        registrations: &ConnectionRegistrationStore,
        timeout_ms: u64,
        now_ms: u64,
    ) -> Result<(reqwest::Client, reqwest::Request)> {
        ensure!(
            payload.binding == self.binding && payload.destination == self.destination,
            "材料目的地或账户已改变"
        );
        self.build_bound_post(
            payload.body.clone(),
            credential,
            registrations,
            timeout_ms,
            now_ms,
        )
    }

    /// 只允许原领取的远端关联作为状态查询正文；不能发送原提示词、材料或新动作。
    /// status 的实际只读协议及固定路径仍须由原来源/端点 owner 证明，本类型不授信。
    // 恢复许可、原关联、当前策略和时间分别验证，不合并为可复用授权。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_recovery_query(
        &self,
        permit: &super::operation_recovery::ConnectionRecoveryPermit,
        association: &super::operation_state::OperationAssociation,
        destination: &DataDestination,
        credential: Option<&HttpCredentialLease>,
        registrations: &ConnectionRegistrationStore,
        timeout_ms: u64,
        now_ms: u64,
    ) -> Result<(reqwest::Client, reqwest::Request)> {
        ensure!(
            association.binding == self.binding && destination == &self.destination,
            "状态查询目的地或账户已改变"
        );
        let operation = permit
            ._ledger
            .get(&permit.operation_id)?
            .context("状态查询原操作不存在")?;
        ensure!(
            operation.identity().association() == association
                && operation.remote() == Some(&permit.remote),
            "状态查询不是原领取的关联"
        );
        let body = serde_json::to_vec(&permit.remote)?;
        self.build_bound_post(body, credential, registrations, timeout_ms, now_ms)
    }

    fn build_bound_post(
        &self,
        body: Vec<u8>,
        credential: Option<&HttpCredentialLease>,
        registrations: &ConnectionRegistrationStore,
        timeout_ms: u64,
        now_ms: u64,
    ) -> Result<(reqwest::Client, reqwest::Request)> {
        ensure!(
            now_ms > 0 && now_ms < self.expires_at_ms && (1..=10 * 60 * 1000).contains(&timeout_ms),
            "端点已过期或超时无效"
        );
        registrations.validate_binding(&self.binding)?;
        let current_credential = registrations.credential_reference(self.binding.connection())?;
        ensure!(
            current_credential.as_ref() == credential.map(|lease| &lease.reference),
            "凭据引用已变化或缺失"
        );
        let host = self.url.host_str().context("端点缺少主机")?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .retry(reqwest::retry::never())
            .pool_max_idle_per_host(0)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .https_only(matches!(self.transport, HttpEndpointTransport::Https))
            .resolve_to_addrs(host, &self.addresses)
            .connect_timeout(Duration::from_millis(timeout_ms.min(10_000)))
            .timeout(Duration::from_millis(timeout_ms))
            .build()
            .context("无法建立受控 HTTP 客户端")?;
        let mut request = client
            .post(self.url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .body(body);
        if let Some(credential) = credential {
            ensure!(
                credential.expires_at_ms > now_ms
                    && credential.reference.source() == self.binding.source(),
                "凭据租约已过期或来源不匹配"
            );
            let mut value = credential.authorization.clone();
            value.set_sensitive(true);
            request = request.header(reqwest::header::AUTHORIZATION, value);
        }
        Ok((client, request.build().context("无法构建受控请求")?))
    }

    /// 本次 HTTP 的截止取业务、端点及凭据租约的最短值；不修改原业务截止。
    /// 后续 status/answer 是另一次准入，不能借原短期 lease 延长发送权。
    pub(super) fn check_dispatch_window(
        &self,
        credential: Option<&HttpCredentialLease>,
        deadline_unix_ms: u64,
        now_ms: u64,
    ) -> Result<u64> {
        let transport_deadline = deadline_unix_ms.min(self.expires_at_ms).min(
            credential
                .map(|lease| lease.expires_at_ms)
                .unwrap_or(u64::MAX),
        );
        ensure!(
            now_ms > 0
                && deadline_unix_ms > now_ms
                && deadline_unix_ms - now_ms <= 600_000
                && transport_deadline > now_ms,
            "原业务、端点或凭据租约已过期，不能发送"
        );
        Ok(transport_deadline - now_ms)
    }
}

/// 不实现 Debug/Serialize/Clone；构造仅由原来源凭据 owner 接线，不接模型或 wire。
#[cfg(all(test, unix))]
pub(crate) struct HttpCredentialLease {
    reference: CredentialReference,
    authorization: reqwest::header::HeaderValue,
    expires_at_ms: u64,
}
#[cfg(all(test, unix))]
impl HttpCredentialLease {
    pub(super) fn reference(&self) -> &CredentialReference {
        &self.reference
    }
    pub(crate) fn bearer(
        reference: CredentialReference,
        secret: &str,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<Self> {
        ensure!(
            !secret.is_empty()
                && secret.len() <= 8192
                && !secret.chars().any(char::is_whitespace)
                && now_ms > 0
                && expires_at_ms > now_ms
                && expires_at_ms - now_ms <= 60_000,
            "凭据租约无效"
        );
        let mut authorization = reqwest::header::HeaderValue::from_str(&format!("Bearer {secret}"))
            .context("凭据头格式无效")?;
        authorization.set_sensitive(true);
        Ok(Self {
            reference,
            authorization,
            expires_at_ms,
        })
    }
}

#[cfg(all(test, unix))]
fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
                && !ip.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && (18..=19).contains(&b))
                && !(a == 192 && b == 0 && c == 0)
                && !(a == 192 && b == 88 && c == 99)
        }
        IpAddr::V6(ip) => {
            // 保守只接受全球单播，拒绝 mapped/本地/文档/转换及特殊协议块。
            let segments = ip.segments();
            segments[0] & 0xe000 == 0x2000
                && !(segments[0] == 0x2001 && segments[1] < 0x0200)
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && segments[0] != 0x2002
                && !(segments[0] == 0x3fff && segments[1] < 0x1000)
        }
    }
}
fn reference(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)),
        "需要非秘密有界材料或目的引用"
    );
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::connections::authorization::{
        ConnectionGrantRequest, ConnectionGrantStore, ConnectionPermissionSource,
    };
    use crate::connections::capability::{
        CapabilityDescriptor, CapabilityEffect, CapabilityLimits, CapabilityRole,
        CapabilitySupport, PayloadSchema, CAPABILITY_CONTRACT_VERSION,
    };
    use crate::connections::identity::{SourceKind, SourceLifecycle, SourceRef, SourceScope};
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const NOW: u64 = 1_000;
    const CANARY: &str = "fixture-source-credential-never-in-payload";
    struct Permissions;
    impl ConnectionPermissionSource for Permissions {
        fn check_owner_access(
            &self,
            _: &ConnectionOperationOwner,
            _: &RegistrationBinding,
        ) -> Result<()> {
            Ok(())
        }
        fn check_current(
            &self,
            _owner: &ConnectionOperationOwner,
            _binding: &RegistrationBinding,
            _capability: &CapabilityDescriptor,
        ) -> Result<()> {
            Ok(())
        }
    }
    struct Fixture {
        root: PathBuf,
        registrations: ConnectionRegistrationStore,
        grants: ConnectionGrantStore,
        grant: ConnectionGrant,
        credential: CredentialReference,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::var_os("EXM_TEST_TMPDIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp/opencode"))
                .join(format!("connection-outbound-{}", uuid::Uuid::new_v4()));
            let registrations = ConnectionRegistrationStore::open(&root).unwrap();
            let source = SourceRef::new(
                SourceKind::Software,
                "documents-ai",
                SourceScope::new(
                    registrations.instance_id(),
                    "owner",
                    "account-a",
                    Some("project-a".into()),
                )
                .unwrap(),
                Some("assistant".into()),
                SourceLifecycle::known("generation-a").unwrap(),
                "revision-a",
            )
            .unwrap();
            let connection = registrations
                .register(ConnectionKind::ExternalAgent, source.clone(), "助手")
                .unwrap();
            let credential =
                CredentialReference::new(source, uuid::Uuid::new_v4().to_string(), 1).unwrap();
            registrations
                .set_credential(&connection, Some(credential.clone()))
                .unwrap();
            registrations.set_enabled(&connection, true).unwrap();
            let binding = registrations.binding_for(&connection).unwrap();
            let destination = DataDestination::Remote {
                endpoint_ref: "software-api-a".into(),
                account_ref: "account-a".into(),
            };
            let schema = PayloadSchema::Object {
                fields: BTreeMap::from([
                    ("prompt".into(), PayloadSchema::String { max_bytes: 128 }),
                    ("document".into(), PayloadSchema::String { max_bytes: 128 }),
                ]),
                required: BTreeSet::from(["prompt".into()]),
            };
            let capability = CapabilityDescriptor {
                version: CAPABILITY_CONTRACT_VERSION,
                id: "assistant.answer".into(),
                revision: 1,
                role: CapabilityRole::QuestionAnswerer,
                input_schema: schema,
                output_schema: PayloadSchema::String { max_bytes: 128 },
                effects: BTreeSet::from([CapabilityEffect::Read]),
                data_destinations: BTreeSet::from([destination.clone()]),
                limits: CapabilityLimits::default(),
                support: CapabilitySupport::default(),
            };
            let owner = ConnectionOperationOwner {
                actor_ref: "actor-a".into(),
                project_id: "project-a".into(),
                session_id: "session-a".into(),
                root_execution_id: "root-a".into(),
                execution_id: "execution-a".into(),
                member_instance_id: Some("member-a".into()),
                evidence_session_id: "evidence-a".into(),
                target: ConnectionActorTarget::Single {
                    agent_id: "agent-a".into(),
                },
            };
            let request = ConnectionGrantRequest {
                owner,
                binding,
                capability,
                allowed_effects: BTreeSet::from([CapabilityEffect::Read]),
                allowed_destinations: BTreeSet::from([destination.clone()]),
                outbound_policies: vec![OutboundPolicy {
                    destination,
                    purpose_ref: "answer-from-document".into(),
                    argument_fields: BTreeSet::from(["prompt".into()]),
                    materials: BTreeMap::from([(
                        "document".into(),
                        OutboundMaterialAllowance {
                            kind: OutboundMaterialKind::Document,
                            reference: "document-a".into(),
                            max_bytes: 128,
                        },
                    )]),
                    max_payload_bytes: 512,
                }],
                expires_at_ms: NOW + 10_000,
            };
            let grants = ConnectionGrantStore::open(&root).unwrap();
            let grant = grants.issue(request, &Permissions, NOW).unwrap();
            Self {
                root,
                registrations,
                grants,
                grant,
                credential,
            }
        }
        fn policy(&self) -> &OutboundPolicy {
            &self.grant.request().outbound_policies[0]
        }
        fn fields(&self) -> BTreeMap<String, OutboundField> {
            BTreeMap::from([
                ("prompt".into(), OutboundField::Argument(json!("summarize"))),
                (
                    "document".into(),
                    OutboundField::Material {
                        kind: OutboundMaterialKind::Document,
                        reference: "document-a".into(),
                    },
                ),
            ])
        }
        fn payload(&self, source: &dyn OutboundMaterialSource) -> Result<OutboundPayload> {
            prepare_outbound(
                &self.grant,
                &self.grant.request().owner,
                &self.policy().destination,
                &self.policy().purpose_ref,
                &self.fields(),
                source,
                NOW,
            )
        }
        fn endpoint(
            &self,
            url: &str,
            address: SocketAddr,
            transport: HttpEndpointTransport,
        ) -> Result<ApprovedHttpEndpoint> {
            ApprovedHttpEndpoint::new(
                self.grant.request().binding.clone(),
                self.policy().destination.clone(),
                url,
                vec![address],
                transport,
                NOW + 10_000,
                NOW,
            )
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    struct Materials {
        count: AtomicUsize,
        project: String,
    }
    impl Materials {
        fn local() -> Self {
            Self {
                count: AtomicUsize::new(0),
                project: "project-a".into(),
            }
        }
    }
    impl OutboundMaterialSource for Materials {
        fn resolve(
            &self,
            _owner: &ConnectionOperationOwner,
            allowance: &OutboundMaterialAllowance,
        ) -> Result<ResolvedOutboundMaterial> {
            self.count.fetch_add(1, Ordering::SeqCst);
            Ok(ResolvedOutboundMaterial {
                kind: allowance.kind,
                reference: allowance.reference.clone(),
                scope: OutboundMaterialScope::Project {
                    project_id: self.project.clone(),
                },
                content: json!("approved document body"),
            })
        }
    }

    #[test]
    fn session_materials_require_the_original_project_and_session() {
        let fixture = Fixture::new();
        let owner = &fixture.grant.request().owner;
        for kind in [
            OutboundMaterialKind::Artifact,
            OutboundMaterialKind::SessionHistory,
        ] {
            for (project_id, session_id, allowed) in [
                ("project-a", "session-a", true),
                ("project-b", "session-a", false),
                ("project-a", "session-b", false),
                ("project-b", "session-b", false),
            ] {
                let material = ResolvedOutboundMaterial {
                    kind,
                    reference: "synthetic-session-material".into(),
                    scope: OutboundMaterialScope::Session {
                        project_id: project_id.into(),
                        session_id: session_id.into(),
                    },
                    content: json!("synthetic content"),
                };
                assert_eq!(check_scope(&material, owner).is_ok(), allowed);
            }
        }
    }

    #[test]
    fn 普通读取权不隐含给_ai外发且拒绝前不读取材料() {
        let fixture = Fixture::new();
        let source = Materials::local();
        let mut request = fixture.grant.request().clone();
        request.outbound_policies[0].materials.clear();
        let no_send = fixture.grants.issue(request, &Permissions, NOW).unwrap();
        assert!(prepare_outbound(
            &no_send,
            &no_send.request().owner,
            &fixture.policy().destination,
            &fixture.policy().purpose_ref,
            &fixture.fields(),
            &source,
            NOW
        )
        .is_err());
        assert_eq!(source.count.load(Ordering::SeqCst), 0);
        let payload = fixture.payload(&source).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&payload.body).unwrap()["document"],
            "approved document body"
        );
        assert!(!String::from_utf8(payload.body).unwrap().contains(CANARY));
    }

    #[test]
    fn 未声明字段和伪造材料引用不读取更不发送() {
        let fixture = Fixture::new();
        let source = Materials::local();
        for field in ["credentials", "browserProfile", "otherMemberHistory"] {
            let mut fields = fixture.fields();
            fields.insert(field.into(), OutboundField::Argument(json!("forbidden")));
            assert!(prepare_outbound(
                &fixture.grant,
                &fixture.grant.request().owner,
                &fixture.policy().destination,
                &fixture.policy().purpose_ref,
                &fields,
                &source,
                NOW
            )
            .is_err());
        }
        let mut fields = fixture.fields();
        fields.insert(
            "document".into(),
            OutboundField::Material {
                kind: OutboundMaterialKind::Document,
                reference: "another-document".into(),
            },
        );
        assert!(prepare_outbound(
            &fixture.grant,
            &fixture.grant.request().owner,
            &fixture.policy().destination,
            &fixture.policy().purpose_ref,
            &fields,
            &source,
            NOW
        )
        .is_err());
        assert_eq!(source.count.load(Ordering::SeqCst), 0);
        for forbidden in ["credential", "browser_profile", "control_data"] {
            assert!(serde_json::from_value::<OutboundMaterialKind>(json!(forbidden)).is_err());
        }
    }

    #[test]
    fn 项目外材料和其他成员历史由宿主元数据拒绝() {
        let fixture = Fixture::new();
        let source = Materials {
            count: AtomicUsize::new(0),
            project: "project-b".into(),
        };
        assert!(fixture.payload(&source).is_err());
        let owner = &fixture.grant.request().owner;
        for scope in [
            OutboundMaterialScope::Member {
                project_id: owner.project_id.clone(),
                session_id: owner.session_id.clone(),
                member_instance_id: "member-b".into(),
            },
            OutboundMaterialScope::Member {
                project_id: owner.project_id.clone(),
                session_id: "session-b".into(),
                member_instance_id: "member-a".into(),
            },
        ] {
            assert!(check_scope(
                &ResolvedOutboundMaterial {
                    kind: OutboundMaterialKind::MemberHistory,
                    reference: "history".into(),
                    scope,
                    content: json!("private")
                },
                owner
            )
            .is_err());
        }
        let other = OutboundMaterialScope::PrivateMemory {
            project_id: owner.project_id.clone(),
            target: ConnectionActorTarget::GroupMember {
                group_id: "agent-a".into(),
                agent_id: "agent-a".into(),
            },
        };
        assert!(check_scope(
            &ResolvedOutboundMaterial {
                kind: OutboundMaterialKind::PrivateMemory,
                reference: "memory".into(),
                scope: other,
                content: json!("private")
            },
            owner
        )
        .is_err());
    }

    #[test]
    fn 白名单有界并拒绝_url路径空引用和根对象混用() {
        let fixture = Fixture::new();
        for invalid in [
            "",
            "../../outside",
            "/project/file",
            "https://private.invalid/file",
        ] {
            let mut policy = fixture.policy().clone();
            policy.materials.get_mut("document").unwrap().reference = invalid.into();
            assert!(policy.validate().is_err());
        }
        let mut policy = fixture.policy().clone();
        policy.argument_fields.insert("$".into());
        assert!(policy.validate().is_err());
        let mut policy = fixture.policy().clone();
        policy.max_payload_bytes = 0;
        assert!(policy.validate().is_err());
        assert!(encode_bounded(&json!("larger-than-budget"), 2).is_err());
    }

    #[test]
    fn 公网明文私网重绑定和loopback例外扩域均拒绝() {
        let fixture = Fixture::new();
        for address in [
            "127.0.0.1:443",
            "10.0.0.1:443",
            "169.254.169.254:443",
            "100.64.0.1:443",
            "192.0.2.1:443",
            "198.18.0.1:443",
            "[::1]:443",
            "[::ffff:127.0.0.1]:443",
        ] {
            assert!(
                fixture
                    .endpoint(
                        "https://service.example/api",
                        address.parse().unwrap(),
                        HttpEndpointTransport::Https
                    )
                    .is_err(),
                "{address}"
            );
        }
        assert!(fixture
            .endpoint(
                "http://service.example/api",
                "8.8.8.8:80".parse().unwrap(),
                HttpEndpointTransport::Https
            )
            .is_err());
        assert!(fixture
            .endpoint(
                "http://127.0.0.1:8080/api",
                "10.0.0.1:8080".parse().unwrap(),
                HttpEndpointTransport::LoopbackReference
            )
            .is_err());
        assert!(fixture
            .endpoint(
                "http://localhost:8080/api",
                "127.0.0.1:8080".parse().unwrap(),
                HttpEndpointTransport::LoopbackReference
            )
            .is_err());
        assert!(fixture
            .endpoint(
                "https://service.example/api",
                "8.8.8.8:443".parse().unwrap(),
                HttpEndpointTransport::Https
            )
            .is_ok());
    }

    #[test]
    fn 凭据仅进入原来源敏感头且目标账户租约和代际变化均拒绝() {
        let fixture = Fixture::new();
        let source = Materials::local();
        let endpoint = fixture
            .endpoint(
                "http://127.0.0.1:8080/api",
                "127.0.0.1:8080".parse().unwrap(),
                HttpEndpointTransport::LoopbackReference,
            )
            .unwrap();
        assert!(endpoint
            .build_post(
                &fixture.payload(&source).unwrap(),
                None,
                &fixture.registrations,
                1000,
                NOW
            )
            .is_err());
        let lease = HttpCredentialLease::bearer(fixture.credential.clone(), CANARY, NOW + 100, NOW)
            .unwrap();
        let (_, request) = endpoint
            .build_post(
                &fixture.payload(&source).unwrap(),
                Some(&lease),
                &fixture.registrations,
                1000,
                NOW,
            )
            .unwrap();
        assert!(request.headers()[reqwest::header::AUTHORIZATION].is_sensitive());
        assert!(
            !std::str::from_utf8(request.body().unwrap().as_bytes().unwrap())
                .unwrap()
                .contains(CANARY)
        );
        assert!(endpoint
            .build_post(
                &fixture.payload(&source).unwrap(),
                Some(&lease),
                &fixture.registrations,
                1000,
                NOW + 100
            )
            .is_err());
        let mut payload = fixture.payload(&source).unwrap();
        payload.destination = DataDestination::Remote {
            endpoint_ref: "software-api-a".into(),
            account_ref: "account-b".into(),
        };
        assert!(endpoint
            .build_post(&payload, Some(&lease), &fixture.registrations, 1000, NOW)
            .is_err());
        fixture
            .registrations
            .set_enabled(fixture.grant.request().binding.connection(), false)
            .unwrap();
        assert!(endpoint
            .build_post(
                &fixture.payload(&source).unwrap(),
                Some(&lease),
                &fixture.registrations,
                1000,
                NOW
            )
            .is_err());
    }

    #[test]
    fn 实际传输取业务端点和凭据最短截止但不缩短异步业务期限() {
        let fixture = Fixture::new();
        let endpoint = ApprovedHttpEndpoint::new(
            fixture.grant.request().binding.clone(),
            fixture.policy().destination.clone(),
            "http://127.0.0.1:8080/api",
            vec!["127.0.0.1:8080".parse().unwrap()],
            HttpEndpointTransport::LoopbackReference,
            NOW + 1000,
            NOW,
        )
        .unwrap();
        let lease = HttpCredentialLease::bearer(fixture.credential.clone(), CANARY, NOW + 100, NOW)
            .unwrap();
        assert_eq!(
            endpoint
                .check_dispatch_window(Some(&lease), NOW + 100, NOW)
                .unwrap(),
            100
        );
        assert_eq!(
            endpoint
                .check_dispatch_window(Some(&lease), NOW + 10_000, NOW)
                .unwrap(),
            100
        );
        assert_eq!(
            endpoint
                .check_dispatch_window(None, NOW + 10_000, NOW)
                .unwrap(),
            1000
        );
        assert!(endpoint
            .check_dispatch_window(Some(&lease), NOW + 100, NOW + 100)
            .is_err());
        assert_eq!(
            endpoint
                .check_dispatch_window(None, NOW + 1000, NOW + 900)
                .unwrap(),
            100
        );
    }

    #[tokio::test]
    async fn 重定向不转发材料或鉴权到另一个端口() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let fixture = Fixture::new();
        let source = Materials::local();
        let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = first.local_addr().unwrap();
        let redirected = second.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = first.accept().await.unwrap();
            let mut bytes = vec![0; 4096];
            let mut used = 0;
            loop {
                let read = socket.read(&mut bytes[used..]).await.unwrap();
                if read == 0 {
                    break;
                }
                used += read;
                if let Some(end) = bytes[..used]
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                {
                    let header = std::str::from_utf8(&bytes[..end]).unwrap();
                    let length = header
                        .lines()
                        .find_map(|line| {
                            line.split_once(':')
                                .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                .map(|(_, length)| length.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if used >= end + 4 + length {
                        break;
                    }
                }
                assert!(used < bytes.len());
            }
            socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: http://{redirected}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        });
        let endpoint = fixture
            .endpoint(
                &format!("http://{address}/approved"),
                address,
                HttpEndpointTransport::LoopbackReference,
            )
            .unwrap();
        let lease = HttpCredentialLease::bearer(fixture.credential.clone(), CANARY, NOW + 100, NOW)
            .unwrap();
        let (client, request) = endpoint
            .build_post(
                &fixture.payload(&source).unwrap(),
                Some(&lease),
                &fixture.registrations,
                1000,
                NOW,
            )
            .unwrap();
        let response = client.execute(request).await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), second.accept())
                .await
                .is_err()
        );
        server.await.unwrap();
    }
}
