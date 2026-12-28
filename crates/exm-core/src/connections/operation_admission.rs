//! 内部操作准入的当前配置/适配器边界。没有工具、路由、探测或默认放行实现。
//! 原来源权限、根预算、材料及凭据 owner 仍独立检查；本模块不提供其替身。
use super::adapter_registry::{AdapterAction, ConnectionAdapterRegistry};
use super::authorization::{ConnectionAdmissionWindow, ConnectionGrantAdmission};
use crate::config::ExmConfig;
use crate::execution_context::ExecutionContext;
use anyhow::{ensure, Result};
use parking_lot::{Mutex, RwLock};
use std::sync::Arc;

/// 依赖执行底座的实际 owner 提供；配置 enabled、登记、握手或管理登录都不能代替它。
/// 只同步检查，不执行/联网，不重入当前配置/适配器/授权锁。没有生产允许实现。
pub(crate) trait ConnectionExecutionPrerequisites: Send + Sync {
    fn check_current(&self, context: &ExecutionContext, config: &ExmConfig) -> Result<()>;
}

/// 回调仅在当前准入同步段执行一次；不可保留、异步发送或充当可缓存 bearer 票据。
/// 便于用独立隔离 fixture 测试授权/账本，不在生产提供绕过当前状态的默认实现。
/// 传入窗口包含锁等待、当前握手租约和宿主证据期限；窗口本身不是执行授权。
pub(crate) trait ConnectionAdmissionAuthority: Send + Sync {
    fn with_current(
        &self,
        request: &ConnectionGrantAdmission<'_>,
        action: AdapterAction,
        grant_expires_at_ms: u64,
        checked_at: tokio::time::Instant,
        admitted: &mut dyn FnMut(tokio::time::Instant) -> Result<()>,
    ) -> Result<()>;
}

/// 共享原 Core 配置锁和来源 owner 的同一注册表，不维护第二份 enabled/能力配置。
/// grant -> registration -> adapter -> config -> ledger；适配器更新不可反向获取外层锁。
pub(crate) struct ConnectionExecutionGate {
    config: Arc<RwLock<Arc<ExmConfig>>>,
    adapters: Arc<Mutex<ConnectionAdapterRegistry>>,
    prerequisites: Arc<dyn ConnectionExecutionPrerequisites>,
}
impl ConnectionExecutionGate {
    pub(crate) fn new(
        config: Arc<RwLock<Arc<ExmConfig>>>,
        adapters: Arc<Mutex<ConnectionAdapterRegistry>>,
        prerequisites: Arc<dyn ConnectionExecutionPrerequisites>,
    ) -> Self {
        Self {
            config,
            adapters,
            prerequisites,
        }
    }
}
impl ConnectionAdmissionAuthority for ConnectionExecutionGate {
    fn with_current(
        &self,
        request: &ConnectionGrantAdmission<'_>,
        action: AdapterAction,
        grant_expires_at_ms: u64,
        checked_at: tokio::time::Instant,
        admitted: &mut dyn FnMut(tokio::time::Instant) -> Result<()>,
    ) -> Result<()> {
        let mut window = ConnectionAdmissionWindow::new(request, grant_expires_at_ms, checked_at)?;
        let adapters = self.adapters.lock();
        let (snapshot, expires_at_ms) = adapters.check_current_until(
            &request.association.binding,
            request.snapshot.descriptor(),
            action,
            window.now_ms()?,
        )?;
        window.tighten_unix_ms(expires_at_ms)?;
        ensure!(
            snapshot == request.snapshot,
            "不是当前握手轮次及宿主事实快照，不能沿用缓存证据"
        );
        // 来源权限已由外层 grant 准入检查，此后才持有配置读锁，避免 owner 重入配置。
        let config = self.config.read();
        let fabric = &config.experiments.connection_fabric;
        fabric.validate()?;
        ensure!(fabric.enabled, "统一连接操作开关已关闭");
        ensure!(
            request.capability.limits.timeout_ms <= fabric.max_operation_secs * 1000
                && request.capability.limits.max_output_bytes <= fabric.max_result_bytes
                && request.capability.limits.max_concurrency as u64
                    <= fabric.max_concurrent_per_connection,
            "本次能力请求超过当前连接配置限制"
        );
        self.prerequisites.check_current(request.context, &config)?;
        // 两把状态锁覆盖回调及其账本提交；刷新/关闭不能在检查后抢先生效。
        // 内层结果/审计/提交也消费同一截止，不能只靠外层事后发现握手已经过期。
        window.check()?;
        admitted(window.deadline())?;
        window.check()
    }
}

pub(super) fn initial_action(role: super::capability::CapabilityRole) -> AdapterAction {
    use super::capability::CapabilityRole;
    if matches!(
        role,
        CapabilityRole::TaskExecutor | CapabilityRole::Collaborator
    ) {
        AdapterAction::Start
    } else {
        AdapterAction::Invoke
    }
}
