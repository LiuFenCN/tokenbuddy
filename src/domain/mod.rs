//! 领域层：纯数据，零 IO，零 async。
//!
//! 这一层可以被单测完整覆盖，也可以被 `serde` 完整序列化 —— 没有副作用，
//! 所以能在沙箱里对着历史事件做回放验证（L4 护栏的前提）。

pub mod entity;
pub mod event;
pub mod ids;
pub mod reducer;

pub use entity::*;
pub use event::*;
pub use ids::*;
pub use reducer::{reduce, replay, BoardState};
