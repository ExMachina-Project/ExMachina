//! 统一连接领域的身份与能力基础。
//!
//! 当前提供契约、登记、只读投影、内部授权/操作账本与出站构建，
//! 不代表来源权限 owner、适配器、操作服务或外部成员执行已全部接线或验收。
//! 来源配置/凭据仍由原服务管理；连接、能力声明和关系都不是执行授权。

pub mod capability;
pub(crate) mod adapter_registry;
pub(crate) mod reference_documents;
pub(crate) mod event_subscriptions;
pub(crate) mod external_tasks;
pub mod authorization;
pub(crate) mod approval;
pub mod outbound;
pub mod catalog;
pub mod identity;
pub mod management;
pub mod operation_state;
pub mod operation_ledger;
pub(crate) mod operation_resources;
pub(crate) mod operation_admission;
pub(crate) mod operation_control;
pub(crate) mod operation_callbacks;
pub(crate) mod operation_recovery;
pub(crate) mod recovery_transport;
pub(crate) mod operation_observation;
pub(crate) mod operation_results;
pub(crate) mod operation_transport;
pub(crate) mod projection;
pub mod registration_store;
pub mod relations;
pub mod source_snapshots;
