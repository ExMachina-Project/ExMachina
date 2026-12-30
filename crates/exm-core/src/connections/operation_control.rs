//! 本地等待/传输监督的停止信号；不能把 future 被取消等同于远端已停或费用归零。
#[cfg(all(test, unix))]
use anyhow::ensure;
use anyhow::Result;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::watch;
#[cfg(all(test, unix))]
use tokio::time::Instant;

/// 仅能请求原远端关联的取消；不携带可另选动作/账户/端点或复用作新业务的参数。
#[cfg(all(test, unix))]
pub(crate) struct RemoteCleanupPermit {
    pub(super) remote: super::operation_state::RemoteCorrelation,
    pub(super) deadline_unix_ms: u64,
}
#[cfg(all(test, unix))]
impl RemoteCleanupPermit {
    pub(crate) fn remote(&self) -> &super::operation_state::RemoteCorrelation {
        &self.remote
    }
    pub(crate) fn deadline_unix_ms(&self) -> u64 {
        self.deadline_unix_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConnectionStopReason {
    UserCancelled,
    RootCancelled,
    ApprovalDenied,
    GrantRevoked,
    SourceDisabled,
    ConfigurationDisabled,
    BudgetExceeded,
    Deadline,
    Interrupted,
}

pub(super) struct LocalStopRegistration {
    pub operation_id: String,
    #[cfg(all(test, unix))]
    pub registration_id: String,
    pub sender: watch::Sender<Option<ConnectionStopReason>>,
}
pub(super) type LocalStopRegistry = Arc<Mutex<HashMap<String, LocalStopRegistration>>>;

/// 执行服务持有该 guard，并在传输/进程监督器里等待 stopped。Drop 只移除本地通知，
/// 不释放远端并发或费用预留，不生成“远端确认停止”。
#[cfg(all(test, unix))]
pub(crate) struct LocalConnectionControl {
    // 活动传输也属于共享句柄；不能在旧监督器仍存活时重开出第二份账本/通知域。
    _ledger: super::operation_ledger::ConnectionOperationLedger,
    registry: LocalStopRegistry,
    activity_id: String,
    registration_id: String,
    local: watch::Receiver<Option<ConnectionStopReason>>,
    root: Option<watch::Receiver<bool>>,
    deadline: Instant,
}
#[cfg(all(test, unix))]
impl LocalConnectionControl {
    pub(super) fn register(
        ledger: super::operation_ledger::ConnectionOperationLedger,
        registry: LocalStopRegistry,
        operation_id: String,
        session_id: &str,
        deadline_unix_ms: u64,
        now_ms: u64,
    ) -> Result<Self> {
        Self::register_activity(
            ledger,
            registry,
            operation_id.clone(),
            operation_id,
            session_id,
            deadline_unix_ms,
            now_ms,
        )
    }

    /// 同一业务可以有单独计数的只读查询；通知按原 operation_id 归属，不因查询 ID
    /// 不同而漏掉后续撤权/关闭。历史已关闭业务不自动把新显式查询冒充业务复活。
    pub(super) fn register_activity(
        ledger: super::operation_ledger::ConnectionOperationLedger,
        registry: LocalStopRegistry,
        operation_id: String,
        activity_id: String,
        session_id: &str,
        deadline_unix_ms: u64,
        now_ms: u64,
    ) -> Result<Self> {
        ensure!(
            now_ms > 0 && deadline_unix_ms > now_ms && deadline_unix_ms - now_ms <= 600_000,
            "本地连接监督须使用原有界绝对截止"
        );
        let registration_id = uuid::Uuid::new_v4().to_string();
        let (sender, local) = watch::channel(None);
        {
            let mut active = registry.lock();
            ensure!(
                !active.contains_key(&activity_id),
                "本活动已有本地执行监督器"
            );
            active.insert(
                activity_id.clone(),
                LocalStopRegistration {
                    operation_id,
                    registration_id: registration_id.clone(),
                    sender,
                },
            );
        }
        Ok(Self {
            _ledger: ledger,
            registry,
            activity_id,
            registration_id,
            local,
            root: crate::round_trace::subscribe_cancel(session_id),
            deadline: Instant::now() + std::time::Duration::from_millis(deadline_unix_ms - now_ms),
        })
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.local.borrow().is_some()
            || self.root.as_ref().is_some_and(|root| *root.borrow())
            || Instant::now() >= self.deadline
    }

    pub(crate) async fn stopped(&mut self) -> ConnectionStopReason {
        loop {
            if let Some(reason) = *self.local.borrow() {
                return reason;
            }
            if self.root.as_ref().is_some_and(|root| *root.borrow()) {
                return ConnectionStopReason::RootCancelled;
            }
            if Instant::now() >= self.deadline {
                return ConnectionStopReason::Deadline;
            }
            let root = &mut self.root;
            tokio::select! {
                result = self.local.changed() => { if result.is_err() { return ConnectionStopReason::Interrupted; } }
                result = async {
                    match root.as_mut() {
                        Some(receiver) => receiver.changed().await,
                        None => std::future::pending().await,
                    }
                } => { if result.is_err() { *root = None; } }
                _ = tokio::time::sleep_until(self.deadline) => { return ConnectionStopReason::Deadline; }
            }
        }
    }
}
#[cfg(all(test, unix))]
impl Drop for LocalConnectionControl {
    fn drop(&mut self) {
        let mut active = self.registry.lock();
        if active
            .get(&self.activity_id)
            .is_some_and(|entry| entry.registration_id == self.registration_id)
        {
            active.remove(&self.activity_id);
        }
    }
}

impl crate::Core {
    /// 先等待当前同步准入段退出，再发布关闭；不持 config 锁打开登记/账本，避免
    /// 与 grant → registration → adapter → config → ledger 的顺序反向。
    /// 调用方持有 config_apply_lock，期间不能被并发配置更新重新开启。
    pub(crate) fn disable_connection_operations(&self) -> Result<usize> {
        {
            let mut current = self.config.write();
            if current.experiments.connection_fabric.enabled {
                let mut disabled = current.as_ref().clone();
                disabled.experiments.connection_fabric.enabled = false;
                *current = Arc::new(disabled);
            }
        }
        let root = self.connection_registrations.data_root();
        let closed = super::operation_ledger::ConnectionOperationLedger::open_existing(root)
            .and_then(|ledger| ledger.map_or(Ok(0), |ledger| ledger.close_for_configuration()));
        if closed.is_err() {
            // 不可用句柄的监督器也须被唤醒，不能把读盘失败解释为没有活动。
            super::operation_ledger::ConnectionOperationLedger::interrupt_live(root);
        }
        closed.map_err(|error| anyhow::anyhow!("连接准入已关闭，但活动停止记录未确认：{error}"))
    }
}
