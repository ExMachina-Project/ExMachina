//! 记忆事实图：版本化来源、实体、断言与材料/事实关系。
//!
//! 写入不联网、不调用模型；只读查询不提取或迁移。旧来源仍须由记忆 owner
//! 逐次核对当前版本/遗忘状态，不能因为图里保存过副本就重新获得读取权。
mod model;
mod query;
mod store;
mod legacy;
mod extraction;
mod governance;
mod prompt;
mod management;
mod backup;
mod migration_copy;
mod scope_repair;

pub use model::*;
pub use query::*;
pub use store::*;
pub use legacy::*;
pub(super) use legacy::same_source_content;
pub use extraction::*;
pub use governance::*;
pub use management::*;
pub use backup::*;
pub use migration_copy::*;
pub use scope_repair::*;
pub(super) use scope_repair::ensure_scope_repair_available;

#[cfg(all(test, unix))]
mod tests;
#[cfg(all(test, unix))]
mod scope_repair_tests;
