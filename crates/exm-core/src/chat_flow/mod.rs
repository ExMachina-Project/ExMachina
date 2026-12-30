//! Project-independent chat records. Transport authentication remains with the caller.
//! These records confer no project, session, tool, or model access.
mod coordination;
mod model;
mod source;
mod store;

pub use model::*;
pub use store::{ChatFlowCommitUnconfirmed, ChatFlowStore, ChatVersion};

#[cfg(test)]
mod tests;
