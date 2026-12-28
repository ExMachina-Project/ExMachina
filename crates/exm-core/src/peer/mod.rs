//! 平级组共享任务板：单根聚合CAS，不广播成员私有轨迹，不赋予执行权限。
mod commands;
mod context;
mod model;
pub(crate) mod model_gateway;
mod report;
mod service;
mod store;
pub(crate) use context::{current, with_tool, PeerContext, CURRENT};
pub(crate) use model::PeerTaskAcceptance;
pub use model::*;
#[cfg(all(test, unix))]
pub(crate) use model_gateway::chat;
pub(crate) use model_gateway::{chat_checked, PeerMaintenancePurpose};
pub(crate) use report::{public_report, report_digest, PeerReportDraft};
pub use service::PEER_HELP;
pub(crate) use store::{PeerLiveLease, PeerStore};

tokio::task_local! { pub(crate) static START_OPTIONS: PeerStartOptions; }
pub(crate) fn start_options() -> PeerStartOptions {
    START_OPTIONS.try_with(Clone::clone).unwrap_or_default()
}

#[cfg(all(test, unix))]
mod tests;
