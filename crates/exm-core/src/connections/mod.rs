//! 统一连接领域的身份与能力基础。
//!
//! 当前提供契约、登记、只读投影、内部授权/操作账本与出站构建，
//! 不代表来源权限 owner、适配器、操作服务或外部成员执行已全部接线或验收。
//! 来源配置/凭据仍由原服务管理；连接、能力声明和关系都不是执行授权。

// 执行适配器仅通过单元测试调用，尚未接入宿主执行入口。
#[cfg(test)]
pub(crate) mod adapter_registry;
pub(crate) mod approval;
pub mod authorization;
pub mod capability;
pub mod catalog;
#[cfg(all(test, unix))]
pub(crate) mod event_subscriptions;
#[cfg(all(test, unix))]
pub(crate) mod external_tasks;
pub mod identity;
pub mod management;
#[cfg(all(test, unix))]
pub(crate) mod operation_admission;
pub(crate) mod operation_callbacks;
pub(crate) mod operation_control;
pub mod operation_ledger;
#[cfg(all(test, unix))]
pub(crate) mod operation_observation;
pub(crate) mod operation_recovery;
pub(crate) mod operation_resources;
pub(crate) mod operation_results;
pub mod operation_state;
#[cfg(all(test, unix))]
pub(crate) mod operation_transport;
pub mod outbound;
pub(crate) mod projection;
#[cfg(all(test, unix))]
pub(crate) mod recovery_transport;
pub(crate) mod reference_documents;
pub mod registration_store;
pub mod relations;
pub mod source_snapshots;
