//! 内部适配器契约和显式握手的动态快照。注册/读取/刷新票据都不联网、不启动进程。
//! 本模块不签发执行许可；来源 owner 仍须在实际准入时检查当前登记、grant、能力全文、
//! 开关和执行依赖。调用服务须串行维护本注册表，不能用克隆的旧 CapabilitySnapshot
//! 替代 check_current；重开不恢复握手或宿主验证事实。

use super::capability::{
    CancellationSupport, CapabilityAvailability, CapabilityDescriptor, CapabilityProjection,
    CapabilityRole, CapabilitySnapshot, CapabilityVersion,
};
#[cfg(all(test, unix))]
use super::capability::{CapabilityEffect, CapabilityGuarantee, HostCapabilityEvidence};
use super::identity::{ConnectionKind, RegistrationBinding};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};

const MAX_ADAPTERS: usize = 64;
const MAX_BINDINGS: usize = 256;
const MAX_CAPABILITIES: usize = 64;
const MAX_CAPABILITY_HISTORY: usize = 256;
const MAX_HANDSHAKE_BYTES: usize = 256 * 1024;
const MAX_REGISTRY_DECLARATION_BYTES: usize = 16 * 1024 * 1024;
const MAX_SNAPSHOT_LIFETIME_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AdapterAction {
    Invoke,
    Start,
    Status,
    Answer,
    Cancel,
    Subscribe,
    Collaborate,
}

/// 本地受信适配器实现的上限，不从远端清单注册代码、URL 或命令。
pub(crate) struct AdapterContract {
    pub id: String,
    pub version: CapabilityVersion,
    pub target_kinds: HashSet<ConnectionKind>,
    pub actions: BTreeSet<AdapterAction>,
    pub required_capabilities: BTreeSet<String>,
    pub max_capabilities: usize,
}
impl AdapterContract {
    fn validate(&self) -> Result<()> {
        reference(&self.id)?;
        self.version.validate()?;
        ensure!(
            !self.target_kinds.is_empty()
                && !self.actions.is_empty()
                && (1..=MAX_CAPABILITIES).contains(&self.max_capabilities)
                && self.required_capabilities.len() <= self.max_capabilities,
            "适配器本地契约无效"
        );
        for id in &self.required_capabilities {
            reference(id)?;
        }
        Ok(())
    }
}

/// 只是不可信的协议清单；远端不能恢复 verified/authorized 等宿主事实。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AdapterCapabilityDeclaration {
    pub descriptor: CapabilityDescriptor,
    pub actions: BTreeSet<AdapterAction>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AdapterHandshake {
    pub version: CapabilityVersion,
    pub adapter_id: String,
    pub remote_instance_id: String,
    pub revision: u64,
    pub capabilities: Vec<AdapterCapabilityDeclaration>,
}

/// 只有显式管理流程可领取；它只是关联本次响应，不授权探测或发送业务。
/// 不可 Clone/Deserialize，旧票据即使晚到也不能覆盖新一轮刷新。
pub(crate) struct AdapterRefreshTicket {
    binding: RegistrationBinding,
    nonce: String,
}

struct CapabilityHistory {
    declaration: AdapterCapabilityDeclaration,
    present: bool,
}
struct BoundAdapter {
    binding: RegistrationBinding,
    adapter_id: String,
    remote_instance_id: String,
    revision: u64,
    observed_at_ms: u64,
    expires_at_ms: u64,
    availability: CapabilityAvailability,
    pending: Option<String>,
    history_bytes: usize,
    history: BTreeMap<String, CapabilityHistory>,
    capabilities: BTreeMap<String, (AdapterCapabilityDeclaration, CapabilitySnapshot)>,
}

/// 没有默认适配器、自动扫描、后台刷新或持久授权。删除本地实现不删除远端对象。
#[derive(Default)]
pub(crate) struct ConnectionAdapterRegistry {
    adapters: BTreeMap<String, AdapterContract>,
    bindings: Vec<BoundAdapter>,
    declaration_bytes: usize,
}

/// 只读声明投影；外层仍须先做目录/来源 ACL，不可直接映射为未鉴权路由。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdapterSnapshotView<'a> {
    adapter_id: &'a str,
    revision: u64,
    observed_at_ms: u64,
    expires_at_ms: u64,
    availability: CapabilityAvailability,
    capabilities: Vec<CapabilityProjection<'a>>,
}
impl ConnectionAdapterRegistry {
    pub(crate) fn register(&mut self, contract: AdapterContract) -> Result<()> {
        contract.validate()?;
        ensure!(
            !self.adapters.contains_key(&contract.id),
            "适配器名称重复，不能静默覆盖实现"
        );
        ensure!(self.adapters.len() < MAX_ADAPTERS, "适配器注册达到上限");
        self.adapters.insert(contract.id.clone(), contract);
        Ok(())
    }

    /// expected_remote_instance 由原来源 owner/显式批准确定，不从握手自行更换账户或实例。
    /// 完整 binding 改变时须重新登记；旧 grant 和旧证据不会迁移到新绑定。
    pub(crate) fn bind(
        &mut self,
        adapter_id: &str,
        binding: RegistrationBinding,
        expected_remote_instance: String,
    ) -> Result<()> {
        reference(&expected_remote_instance)?;
        let contract = self.adapters.get(adapter_id).context("适配器未注册")?;
        ensure!(
            contract.target_kinds.contains(&binding.connection().kind()),
            "适配器不支持该连接类型"
        );
        ensure!(
            self.bindings.len() < MAX_BINDINGS
                && !self
                    .bindings
                    .iter()
                    .any(|entry| entry.binding.connection() == binding.connection()),
            "连接已绑定或快照数量达到上限"
        );
        self.bindings.push(BoundAdapter {
            binding,
            adapter_id: adapter_id.into(),
            remote_instance_id: expected_remote_instance,
            revision: 0,
            observed_at_ms: 0,
            expires_at_ms: 0,
            availability: CapabilityAvailability::Unknown,
            pending: None,
            history_bytes: 0,
            history: BTreeMap::new(),
            capabilities: BTreeMap::new(),
        });
        Ok(())
    }

    pub(crate) fn begin_refresh(
        &mut self,
        binding: &RegistrationBinding,
    ) -> Result<AdapterRefreshTicket> {
        let entry = self
            .bindings
            .iter_mut()
            .find(|entry| &entry.binding == binding)
            .context("原适配器绑定不存在")?;
        ensure!(
            entry.availability != CapabilityAvailability::Disabled,
            "适配器绑定已关闭"
        );
        let nonce = uuid::Uuid::new_v4().to_string();
        entry.pending = Some(nonce.clone());
        Ok(AdapterRefreshTicket {
            binding: binding.clone(),
            nonce,
        })
    }

    pub(crate) fn fail_refresh(&mut self, ticket: AdapterRefreshTicket) -> Result<()> {
        let entry = self.current_refresh(&ticket)?;
        entry.pending = None;
        set_availability(entry, CapabilityAvailability::Stale);
        Ok(())
    }

    /// 响应无效也消耗本次票据并标陈旧，保留旧清单供展示；不返回空清单或旧在线事实。
    /// 不把 schema 匹配/HTTP 成功升级为宿主验证或授权。
    pub(crate) fn accept_handshake(
        &mut self,
        ticket: AdapterRefreshTicket,
        bytes: &[u8],
        observed_at_ms: u64,
        expires_at_ms: u64,
    ) -> Result<()> {
        let total_bytes = self.declaration_bytes;
        let entry = self.current_refresh(&ticket)?;
        entry.pending = None;
        set_availability(entry, CapabilityAvailability::Stale);
        ensure!(bytes.len() <= MAX_HANDSHAKE_BYTES, "适配器握手响应超限");
        let handshake: AdapterHandshake =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("适配器握手格式无效"))?;
        let contract = self
            .adapters
            .get(&handshake.adapter_id)
            .context("握手适配器未注册")?;
        let entry = self
            .bindings
            .iter_mut()
            .find(|entry| entry.binding == ticket.binding)
            .context("原绑定不存在")?;
        ensure!(
            observed_at_ms > 0
                && observed_at_ms >= entry.observed_at_ms
                && expires_at_ms > observed_at_ms
                && expires_at_ms - observed_at_ms <= MAX_SNAPSHOT_LIFETIME_MS,
            "握手快照期限无效"
        );
        handshake.version.validate()?;
        ensure!(
            handshake.version == contract.version
                && handshake.adapter_id == entry.adapter_id
                && handshake.remote_instance_id == entry.remote_instance_id
                && handshake.revision > entry.revision,
            "握手版本、原实例或单调 revision 不匹配"
        );
        ensure!(
            (1..=contract.max_capabilities).contains(&handshake.capabilities.len()),
            "握手缺能力或能力数超限"
        );
        let mut declarations = BTreeMap::new();
        for capability in handshake.capabilities {
            validate_declaration(&capability, contract, entry.binding.connection().kind())?;
            let id = capability.descriptor.id.clone();
            ensure!(!declarations.contains_key(&id), "握手能力名称重复");
            if let Some(previous) = entry.history.get(&id) {
                let revision = capability.descriptor.revision;
                ensure!(
                    revision >= previous.declaration.descriptor.revision
                        && ((previous.present && previous.declaration == capability)
                            || revision > previous.declaration.descriptor.revision),
                    "能力变化或删除后恢复须提高 revision，不能继承旧授权"
                );
            }
            declarations.insert(id, capability);
        }
        ensure!(
            contract
                .required_capabilities
                .iter()
                .all(|id| declarations.contains_key(id)),
            "握手缺少本地契约必需能力"
        );
        let new_ids = declarations
            .keys()
            .filter(|id| !entry.history.contains_key(*id))
            .count();
        ensure!(
            entry.history.len() + new_ids <= MAX_CAPABILITY_HISTORY,
            "能力历史达到上限，不能遗忘删除记录"
        );
        let mut history_bytes = 0usize;
        for (id, previous) in &entry.history {
            history_bytes +=
                serde_json::to_vec(declarations.get(id).unwrap_or(&previous.declaration))?.len();
        }
        for (id, declaration) in &declarations {
            if !entry.history.contains_key(id) {
                history_bytes += serde_json::to_vec(declaration)?.len();
            }
        }
        let total_bytes = total_bytes
            .checked_sub(entry.history_bytes)
            .and_then(|bytes| bytes.checked_add(history_bytes))
            .context("适配器声明计量无效")?;
        ensure!(
            total_bytes <= MAX_REGISTRY_DECLARATION_BYTES,
            "适配器声明历史达到总字节上限，不能静默遗忘"
        );
        // 全部校验成功后才替换快照。每次握手都重新构建，不复制旧检测、验证或授权。
        let mut capabilities = BTreeMap::new();
        for (id, declaration) in &declarations {
            let mut snapshot = CapabilitySnapshot::from_adapter_binding(
                &entry.binding,
                declaration.descriptor.clone(),
                ticket.nonce.clone(),
            )?;
            snapshot.set_availability(CapabilityAvailability::Available);
            capabilities.insert(id.clone(), (declaration.clone(), snapshot));
        }
        for previous in entry.history.values_mut() {
            previous.present = false;
        }
        for (id, declaration) in declarations {
            entry.history.insert(
                id,
                CapabilityHistory {
                    declaration,
                    present: true,
                },
            );
        }
        entry.capabilities = capabilities;
        entry.revision = handshake.revision;
        entry.observed_at_ms = observed_at_ms;
        entry.expires_at_ms = expires_at_ms;
        entry.availability = CapabilityAvailability::Available;
        entry.history_bytes = history_bytes;
        self.declaration_bytes = total_bytes;
        Ok(())
    }

    pub(crate) fn snapshot(
        &self,
        binding: &RegistrationBinding,
        now_ms: u64,
    ) -> Result<AdapterSnapshotView<'_>> {
        let entry = self
            .bindings
            .iter()
            .find(|entry| &entry.binding == binding)
            .context("原适配器绑定不存在")?;
        let availability = if entry.availability == CapabilityAvailability::Available
            && (now_ms < entry.observed_at_ms || now_ms >= entry.expires_at_ms)
        {
            CapabilityAvailability::Stale
        } else {
            entry.availability
        };
        let capabilities = entry
            .capabilities
            .values()
            .map(|(_, snapshot)| {
                let mut projection = snapshot.projection(None, "adapter-catalog", now_ms);
                projection.availability = availability;
                projection
            })
            .collect();
        Ok(AdapterSnapshotView {
            adapter_id: &entry.adapter_id,
            revision: entry.revision,
            observed_at_ms: entry.observed_at_ms,
            expires_at_ms: entry.expires_at_ms,
            availability,
            capabilities,
        })
    }

    /// 供原来源权限 owner 在实际准入内调用；只能证明快照当前，不能签发或续期 grant。
    pub(crate) fn check_current(
        &self,
        binding: &RegistrationBinding,
        expected: &CapabilityDescriptor,
        action: AdapterAction,
        now_ms: u64,
    ) -> Result<&CapabilitySnapshot> {
        self.check_current_until(binding, expected, action, now_ms)
            .map(|(snapshot, _)| snapshot)
    }
    pub(crate) fn check_current_until(
        &self,
        binding: &RegistrationBinding,
        expected: &CapabilityDescriptor,
        action: AdapterAction,
        now_ms: u64,
    ) -> Result<(&CapabilitySnapshot, u64)> {
        let entry = self
            .bindings
            .iter()
            .find(|entry| &entry.binding == binding)
            .context("原适配器绑定不存在")?;
        ensure!(
            entry.availability == CapabilityAvailability::Available
                && entry.observed_at_ms <= now_ms
                && now_ms < entry.expires_at_ms,
            "适配器快照未知、关闭或陈旧"
        );
        let (declaration, snapshot) = entry
            .capabilities
            .get(&expected.id)
            .context("能力已移除或未声明")?;
        ensure!(
            &declaration.descriptor == expected && declaration.actions.contains(&action),
            "能力全文、版本或动作已变化"
        );
        Ok((snapshot, entry.expires_at_ms))
    }

    /// 宿主验证只写本轮权威快照；旧轮次证据即使声明/revision 相同也不能重贴。
    /// expected_revision 是握手清单版本，不是 capability revision。这里不产生 grant。
    #[cfg(all(test, unix))]
    pub(crate) fn record_detection(
        &mut self,
        binding: &RegistrationBinding,
        expected_revision: u64,
        capability_id: &str,
        evidence: HostCapabilityEvidence,
        now_ms: u64,
    ) -> Result<()> {
        self.host_snapshot(binding, expected_revision, capability_id, now_ms)?
            .record_detection(evidence, now_ms)
    }
    #[cfg(all(test, unix))]
    pub(crate) fn record_verification(
        &mut self,
        binding: &RegistrationBinding,
        expected_revision: u64,
        capability_id: &str,
        evidence: HostCapabilityEvidence,
        now_ms: u64,
    ) -> Result<()> {
        self.host_snapshot(binding, expected_revision, capability_id, now_ms)?
            .record_verification(evidence, now_ms)
    }
    #[cfg(all(test, unix))]
    pub(crate) fn record_effect_verification(
        &mut self,
        binding: &RegistrationBinding,
        expected_revision: u64,
        capability_id: &str,
        effects: BTreeSet<CapabilityEffect>,
        evidence: HostCapabilityEvidence,
        now_ms: u64,
    ) -> Result<()> {
        self.host_snapshot(binding, expected_revision, capability_id, now_ms)?
            .record_effect_verification(effects, evidence, now_ms)
    }
    #[cfg(all(test, unix))]
    pub(crate) fn record_guarantee(
        &mut self,
        binding: &RegistrationBinding,
        expected_revision: u64,
        capability_id: &str,
        guarantee: CapabilityGuarantee,
        evidence: HostCapabilityEvidence,
        now_ms: u64,
    ) -> Result<()> {
        self.host_snapshot(binding, expected_revision, capability_id, now_ms)?
            .record_guarantee(guarantee, evidence, now_ms)
    }

    #[cfg(all(test, unix))]
    fn host_snapshot(
        &mut self,
        binding: &RegistrationBinding,
        expected_revision: u64,
        capability_id: &str,
        now_ms: u64,
    ) -> Result<&mut CapabilitySnapshot> {
        let entry = self
            .bindings
            .iter_mut()
            .find(|entry| &entry.binding == binding)
            .context("原适配器绑定不存在")?;
        ensure!(
            entry.revision == expected_revision
                && entry.availability == CapabilityAvailability::Available
                && entry.observed_at_ms <= now_ms
                && now_ms < entry.expires_at_ms,
            "宿主验证不是当前有效握手轮次"
        );
        let (_, snapshot) = entry
            .capabilities
            .get_mut(capability_id)
            .context("本轮能力不存在")?;
        Ok(snapshot)
    }

    /// 来源禁用/失联只失效本绑定；外层原 owner 还须关闭账本准入、通知活动监督器。
    /// 不声称远端已停，不删除远端，不为其他来源清空快照。
    pub(crate) fn invalidate(
        &mut self,
        binding: &RegistrationBinding,
        disabled: bool,
    ) -> Result<()> {
        let entry = self
            .bindings
            .iter_mut()
            .find(|entry| &entry.binding == binding)
            .context("原适配器绑定不存在")?;
        ensure!(
            disabled || entry.availability != CapabilityAvailability::Disabled,
            "不能以来源失联通知重新开启已关闭绑定"
        );
        entry.pending = None;
        set_availability(
            entry,
            if disabled {
                CapabilityAvailability::Disabled
            } else {
                CapabilityAvailability::Stale
            },
        );
        Ok(())
    }

    fn current_refresh(&mut self, ticket: &AdapterRefreshTicket) -> Result<&mut BoundAdapter> {
        let entry = self
            .bindings
            .iter_mut()
            .find(|entry| entry.binding == ticket.binding)
            .context("原适配器绑定不存在")?;
        ensure!(
            entry.pending.as_deref() == Some(ticket.nonce.as_str())
                && entry.availability != CapabilityAvailability::Disabled,
            "握手票据已失效，迟到响应不覆盖当前快照"
        );
        Ok(entry)
    }
}

fn set_availability(entry: &mut BoundAdapter, availability: CapabilityAvailability) {
    entry.availability = availability;
    for (_, snapshot) in entry.capabilities.values_mut() {
        snapshot.set_availability(availability);
    }
}

fn validate_declaration(
    declaration: &AdapterCapabilityDeclaration,
    contract: &AdapterContract,
    kind: ConnectionKind,
) -> Result<()> {
    use AdapterAction::*;
    use CapabilityRole::*;
    declaration.descriptor.validate()?;
    let descriptor = &declaration.descriptor;
    let actions = &declaration.actions;
    ensure!(
        actions.is_subset(&contract.actions),
        "远端动作超出本地适配器实现范围"
    );
    ensure!(
        match kind {
            ConnectionKind::Software =>
                matches!(descriptor.role, Resource | ToolProvider | EventSource),
            ConnectionKind::ExternalAgent => matches!(
                descriptor.role,
                Resource | QuestionAnswerer | TaskExecutor | Collaborator
            ),
            ConnectionKind::Device =>
                matches!(descriptor.role, Resource | Sensor | Actuator | EventSource),
        },
        "能力角色与软件、AI 或设备身份不匹配"
    );
    let required = match descriptor.role {
        Resource => BTreeSet::new(),
        ToolProvider | QuestionAnswerer | Sensor | Actuator => BTreeSet::from([Invoke]),
        TaskExecutor => BTreeSet::from([Start, Status]),
        Collaborator => BTreeSet::from([Start, Status, Collaborate]),
        EventSource => BTreeSet::from([Subscribe]),
    };
    let mut allowed = required.clone();
    if matches!(descriptor.role, TaskExecutor | Collaborator) {
        allowed.insert(Answer);
        if descriptor.support.cancellation != CancellationSupport::Unsupported {
            allowed.insert(Cancel);
        }
    }
    ensure!(
        required.is_subset(actions) && actions.is_subset(&allowed),
        "能力缺少角色动作或混入其他协议动作"
    );
    if descriptor.role.is_member_role()
        && descriptor.support.cancellation != CancellationSupport::Unsupported
    {
        ensure!(
            actions.contains(&Cancel),
            "声明远端取消却未实现 cancel 动作"
        );
    }
    Ok(())
}

fn reference(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)),
        "适配器需要有界非秘密引用"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::capability::{
        CapabilityEffect, CapabilityLimits, CapabilitySupport, DataDestination, PayloadSchema,
        CAPABILITY_CONTRACT_VERSION,
    };
    use crate::connections::identity::{
        RegistrationRegistry, SourceKind, SourceLifecycle, SourceRef, SourceScope,
    };

    const NOW: u64 = 1_000;
    fn binding(kind: ConnectionKind, account: &str) -> RegistrationBinding {
        let instance = "11111111-1111-4111-8111-111111111111";
        let mut registrations = RegistrationRegistry::new(instance).unwrap();
        let source = SourceRef::new(
            SourceKind::Software,
            "reference-documents",
            SourceScope::new(instance, "fixture", account, Some("project-a".into())).unwrap(),
            None,
            SourceLifecycle::known("generation-a").unwrap(),
            "source-revision-a",
        )
        .unwrap();
        let connection = registrations.register(kind, source, "相同显示名").unwrap();
        registrations.set_enabled(&connection, true).unwrap();
        registrations.binding_for(&connection).unwrap()
    }
    fn contract() -> AdapterContract {
        AdapterContract {
            id: "reference-documents".into(),
            version: CAPABILITY_CONTRACT_VERSION,
            target_kinds: HashSet::from([ConnectionKind::Software]),
            actions: BTreeSet::from([AdapterAction::Invoke]),
            required_capabilities: BTreeSet::from(["documents.read".into()]),
            max_capabilities: 8,
        }
    }
    fn declaration(id: &str, revision: u64) -> AdapterCapabilityDeclaration {
        AdapterCapabilityDeclaration {
            descriptor: CapabilityDescriptor {
                version: CAPABILITY_CONTRACT_VERSION,
                id: id.into(),
                revision,
                role: CapabilityRole::ToolProvider,
                input_schema: PayloadSchema::Null,
                output_schema: PayloadSchema::String { max_bytes: 128 },
                effects: BTreeSet::from([CapabilityEffect::Read]),
                data_destinations: BTreeSet::from([DataDestination::Local]),
                limits: CapabilityLimits::default(),
                support: CapabilitySupport::default(),
            },
            actions: BTreeSet::from([AdapterAction::Invoke]),
        }
    }
    fn handshake(revision: u64, capabilities: Vec<AdapterCapabilityDeclaration>) -> Vec<u8> {
        serde_json::to_vec(&AdapterHandshake {
            version: CAPABILITY_CONTRACT_VERSION,
            adapter_id: "reference-documents".into(),
            remote_instance_id: "remote-instance-a".into(),
            revision,
            capabilities,
        })
        .unwrap()
    }
    fn registry(binding: &RegistrationBinding) -> ConnectionAdapterRegistry {
        let mut registry = ConnectionAdapterRegistry::default();
        registry.register(contract()).unwrap();
        registry
            .bind(
                "reference-documents",
                binding.clone(),
                "remote-instance-a".into(),
            )
            .unwrap();
        registry
    }
    fn refresh(
        registry: &mut ConnectionAdapterRegistry,
        binding: &RegistrationBinding,
        bytes: &[u8],
    ) -> Result<()> {
        let ticket = registry.begin_refresh(binding)?;
        registry.accept_handshake(ticket, bytes, NOW, NOW + 60_000)
    }

    #[test]
    fn 注册和读取只在本地且重复名称未知版本及身份混用拒绝() {
        let binding = binding(ConnectionKind::Software, "account-a");
        let mut registry = registry(&binding);
        assert!(registry.register(contract()).is_err());
        let mut invalid = contract();
        invalid.id = "other".into();
        invalid.version.major = 2;
        assert!(registry.register(invalid).is_err());
        assert!(registry
            .bind("missing", binding.clone(), "remote-instance-a".into())
            .is_err());
        let device = self::binding(ConnectionKind::Device, "account-a");
        assert!(registry
            .bind("reference-documents", device, "remote-instance-a".into())
            .is_err());
        assert!(registry
            .check_current(
                &binding,
                &declaration("documents.read", 1).descriptor,
                AdapterAction::Invoke,
                NOW
            )
            .is_err());
        assert!(registry
            .bind("reference-documents", binding, "remote-instance-a".into())
            .is_err());
    }

    #[test]
    fn 握手只建立当前声明不生成验证授权且期限不被读取刷新() {
        let binding = binding(ConnectionKind::Software, "account-a");
        let mut registry = registry(&binding);
        let capability = declaration("documents.read", 1);
        refresh(
            &mut registry,
            &binding,
            &handshake(1, vec![capability.clone()]),
        )
        .unwrap();
        let snapshot = registry
            .check_current(&binding, &capability.descriptor, AdapterAction::Invoke, NOW)
            .unwrap();
        let encoded =
            serde_json::to_value(snapshot.projection(None, "fixture-caller", NOW)).unwrap();
        assert_eq!(encoded["verification"], "unverified");
        assert_eq!(encoded["authorization"], "unknown");
        assert!(registry
            .check_current(
                &binding,
                &capability.descriptor,
                AdapterAction::Invoke,
                NOW - 1
            )
            .is_err());
        assert!(registry
            .check_current(
                &binding,
                &capability.descriptor,
                AdapterAction::Invoke,
                NOW + 60_000
            )
            .is_err());
        assert!(registry
            .check_current(&binding, &capability.descriptor, AdapterAction::Start, NOW)
            .is_err());
        let stale = registry.snapshot(&binding, NOW + 60_000).unwrap();
        assert_eq!(stale.availability, CapabilityAvailability::Stale);
        assert_eq!(stale.capabilities.len(), 1);
    }

    #[test]
    fn 重复能力缺必需能力未知字段或协议版本均标陈旧保留清单() {
        let mut unknown_version: serde_json::Value =
            serde_json::from_slice(&handshake(2, vec![declaration("documents.read", 1)])).unwrap();
        unknown_version["version"]["major"] = 2.into();
        for invalid in [
            handshake(2, vec![]),
            handshake(2, vec![declaration("other", 1)]),
            handshake(
                2,
                vec![
                    declaration("documents.read", 1),
                    declaration("documents.read", 1),
                ],
            ),
            b"{\"authorized\":true}".to_vec(),
            serde_json::to_vec(&unknown_version).unwrap(),
            vec![b' '; MAX_HANDSHAKE_BYTES + 1],
        ] {
            let binding = binding(ConnectionKind::Software, "account-a");
            let mut registry = registry(&binding);
            let capability = declaration("documents.read", 1);
            refresh(
                &mut registry,
                &binding,
                &handshake(1, vec![capability.clone()]),
            )
            .unwrap();
            assert!(refresh(&mut registry, &binding, &invalid).is_err());
            assert_eq!(registry.bindings[0].capabilities.len(), 1);
            assert!(registry
                .check_current(&binding, &capability.descriptor, AdapterAction::Invoke, NOW)
                .is_err());
        }
    }

    #[test]
    fn 旧响应旧失败及撤销前票据不能覆盖新快照或复活() {
        let binding = binding(ConnectionKind::Software, "account-a");
        let mut registry = registry(&binding);
        let old = registry.begin_refresh(&binding).unwrap();
        let current = registry.begin_refresh(&binding).unwrap();
        let bytes = handshake(1, vec![declaration("documents.read", 1)]);
        registry
            .accept_handshake(current, &bytes, NOW, NOW + 100)
            .unwrap();
        assert!(registry
            .accept_handshake(old, &bytes, NOW, NOW + 100)
            .is_err());
        let old = registry.begin_refresh(&binding).unwrap();
        let current = registry.begin_refresh(&binding).unwrap();
        assert!(registry.fail_refresh(old).is_err());
        registry.invalidate(&binding, true).unwrap();
        assert!(registry
            .accept_handshake(
                current,
                &handshake(2, vec![declaration("documents.read", 1)]),
                NOW,
                NOW + 100
            )
            .is_err());
        assert!(registry.begin_refresh(&binding).is_err());
    }

    #[test]
    fn 能力缩减效果升级同revision偷换及删除恢复不继承旧快照() {
        let binding = binding(ConnectionKind::Software, "account-a");
        let mut registry = registry(&binding);
        let read = declaration("documents.read", 1);
        let extra = declaration("documents.extra", 1);
        refresh(
            &mut registry,
            &binding,
            &handshake(1, vec![read.clone(), extra.clone()]),
        )
        .unwrap();
        let mut write = read.clone();
        write.descriptor.effects.insert(CapabilityEffect::Write);
        assert!(refresh(&mut registry, &binding, &handshake(2, vec![write.clone()])).is_err());
        write.descriptor.revision = 2;
        refresh(&mut registry, &binding, &handshake(2, vec![write.clone()])).unwrap();
        assert!(registry
            .check_current(&binding, &read.descriptor, AdapterAction::Invoke, NOW)
            .is_err());
        assert!(registry
            .check_current(&binding, &extra.descriptor, AdapterAction::Invoke, NOW)
            .is_err());
        assert!(refresh(
            &mut registry,
            &binding,
            &handshake(3, vec![write.clone(), extra.clone()])
        )
        .is_err());
        let mut restored = extra;
        restored.descriptor.revision = 2;
        refresh(
            &mut registry,
            &binding,
            &handshake(3, vec![write, restored.clone()]),
        )
        .unwrap();
        assert!(registry
            .check_current(&binding, &restored.descriptor, AdapterAction::Invoke, NOW)
            .is_ok());
    }

    #[test]
    fn 账户完整绑定远端实例与握手revision均严格匹配() {
        let a = binding(ConnectionKind::Software, "account-a");
        let b = binding(ConnectionKind::Software, "account-b");
        let mut registry = registry(&a);
        registry
            .bind("reference-documents", b.clone(), "remote-instance-b".into())
            .unwrap();
        let bytes = handshake(1, vec![declaration("documents.read", 1)]);
        refresh(&mut registry, &a, &bytes).unwrap();
        assert!(refresh(&mut registry, &b, &bytes).is_err());
        assert!(registry
            .check_current(
                &a,
                &declaration("documents.read", 1).descriptor,
                AdapterAction::Invoke,
                NOW
            )
            .is_ok());
        assert!(
            refresh(&mut registry, &a, &bytes).is_err(),
            "相同revision不能续期或恢复旧在线事实"
        );
    }

    #[test]
    fn 普通工具不能伪装任务协议且缺少取消接口不接受取消声明() {
        let contract = contract();
        let mut capability = declaration("documents.read", 1);
        capability.actions.insert(AdapterAction::Start);
        assert!(validate_declaration(&capability, &contract, ConnectionKind::Software).is_err());
        let mut contract = contract;
        contract.target_kinds.insert(ConnectionKind::ExternalAgent);
        contract.actions.extend([
            AdapterAction::Start,
            AdapterAction::Status,
            AdapterAction::Cancel,
        ]);
        capability.descriptor.role = CapabilityRole::TaskExecutor;
        capability.descriptor.support.task_lifecycle = true;
        capability.descriptor.support.cancellation = CancellationSupport::Confirmed;
        capability.actions = BTreeSet::from([AdapterAction::Start, AdapterAction::Status]);
        assert!(
            validate_declaration(&capability, &contract, ConnectionKind::ExternalAgent).is_err()
        );
        capability.actions.insert(AdapterAction::Cancel);
        assert!(
            validate_declaration(&capability, &contract, ConnectionKind::ExternalAgent).is_ok()
        );
        assert!(validate_declaration(&capability, &contract, ConnectionKind::Device).is_err());
    }
}
