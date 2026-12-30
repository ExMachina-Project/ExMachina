//! 可恢复的模型可见投影；原始历史和工具回执永不被本模块修改。
mod commands;
pub(crate) mod execution;
mod model;
mod protection;
pub(crate) mod request;
mod service;
mod store;
pub(crate) use model::{
    digest, has_evidence_marker, history_source_version, legacy_summary, reference, wire_chars,
    Catalog,
};
pub use model::{
    Batch, Decision, FragmentInfo, FragmentState, ProjectionAction, ProjectionState, Proposal,
};
pub(crate) use protection::ProtectionSnapshot;
pub use service::{ControlRequest, HELP};
pub(crate) use store::{now_ms, ProjectionPublication, ProjectionStore};
pub use store::{PruneCommitUnconfirmed, PruneConflict, UserControl};
#[cfg(test)]
mod tests;
