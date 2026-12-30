//! 会话临时指令。输入控制权、账本、模型建议和执行授权分别校验。
pub(crate) mod authority;
mod commands;
pub(crate) mod lifecycle;
pub(crate) mod model;
pub(crate) mod service;
mod store;

pub use authority::with_input_authority;
pub(crate) use model::*;
pub use model::{ControlRequest, InstructionControl};
pub(crate) use store::{InstructionCommitUnconfirmed, InstructionConflict, InstructionStore};

pub const HELP: &str = "/instructions list | history | control <JSON>；控制绑定原会话/冻结项目和expectedRevision；冲突或结果未知先显式重读，禁止自动重发。";

#[cfg(test)]
mod request_tests;
#[cfg(test)]
mod tests;
