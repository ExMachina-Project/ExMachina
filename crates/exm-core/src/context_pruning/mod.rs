//! 可恢复的模型可见投影；原始历史和工具回执永不被本模块修改。
mod model;
mod store;
mod service;
mod commands;
mod protection;
pub(crate) mod request;
pub(crate) mod execution;
pub use service::{ControlRequest, HELP};
pub use model::{Batch, Decision, FragmentInfo, FragmentState, ProjectionAction, ProjectionState, Proposal};
pub(crate) use model::{Catalog, wire_chars, digest, history_source_version, legacy_summary, reference};
pub(crate) use protection::ProtectionSnapshot;
pub(crate) use store::{ProjectionPublication, ProjectionStore, now_ms};
pub use store::{PruneConflict, PruneCommitUnconfirmed, UserControl};
#[cfg(test)]
mod tests;
