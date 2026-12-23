//! 会话临时指令。输入控制权、账本、模型建议和执行授权分别校验。
pub(crate) mod authority;
pub(crate) mod model;
mod store;
pub(crate) mod service;
pub(crate) mod lifecycle;
mod commands;

pub use authority::with_input_authority;
pub use model::{ControlRequest, InstructionControl};
pub(crate) use model::*;
pub(crate) use store::{InstructionStore, InstructionConflict, InstructionCommitUnconfirmed};

pub const HELP: &str = "/instructions list | history | control <JSON>；控制绑定原会话/冻结项目和expectedRevision；冲突或结果未知先显式重读，禁止自动重发。";

#[cfg(test)]
mod tests;
#[cfg(test)]
mod request_tests;
