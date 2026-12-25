//! # harness
//!
//! AI Agent Harness 的内核。分层严格单向依赖：
//!
//! ```text
//! domain   ← 纯数据，零 IO，零 async。事件契约住在这里，是整个系统的唯一定义处
//!   ↑
//! store    ← 持久化。只认 domain 的类型，不知道"编排"是什么
//!   ↑
//! bus      ← 事件总线。**全系统唯一的事件写入点**，负责 seq 分配与广播
//!   ↑
//! core     ← planner / review / orchestrator。干活的地方，只通过 bus 说话
//!   ↑
//! server   ← 传输层。把 bus 的事件接到 WebSocket，把命令接回 core
//! ```
//!
//! 铁律（违反其中任何一条，3D 层和 Agent 逻辑就会开始互相污染）：
//!
//! 1. **事件流是唯一真相源**，store 里的状态只是投影，任何时候都能由事件重放重建。
//! 2. **只有 `bus` 能写事件**，core 层不得自己造事件往订阅者手里塞。
//! 3. **payload 必须可 JSON 序列化**，不许出现句柄、闭包、`Instant`。
//! 4. 新增事件类型时，编译器会强制你同时补上 `EventBody::kind()`、`visual_effect()`、
//!    `correlation_subject()` 三处 —— 漏一个就编译不过。边界靠类型守，不靠人记。

pub mod bus;
pub mod core;
pub mod domain;
pub mod runtime;
pub mod store;
pub mod tools;

pub use bus::{BusError, EventBus, EventDraft, Listener};
pub use domain::entity::*;
pub use domain::event::*;
pub use domain::ids::*;
