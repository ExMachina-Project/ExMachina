//! 记忆事实图：版本化来源、实体、断言与材料/事实关系。
//!
//! 写入不联网、不调用模型；只读查询不提取或迁移。旧来源仍须由记忆 owner
//! 逐次核对当前版本/遗忘状态，不能因为图里保存过副本就重新获得读取权。
mod backup;
mod extraction;
mod governance;
mod legacy;
mod management;
mod migration_copy;
mod model;
mod prompt;
mod query;
mod scope_repair;
mod store;

pub use backup::*;
pub use extraction::*;
pub use governance::*;
pub(super) use legacy::same_source_content;
pub use legacy::*;
pub use management::*;
pub use migration_copy::*;
pub use model::*;
pub use query::*;
pub(super) use scope_repair::ensure_scope_repair_available;
pub use scope_repair::*;
pub use store::*;

#[cfg(all(test, unix))]
mod scope_repair_tests;
#[cfg(all(test, unix))]
mod tests;
