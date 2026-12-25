//! 品牌 ID（newtype）。
//!
//! 目的只有一个：让「把 taskId 当 agentId 传进去」这种错误在**编译期**就不可能，
//! 而不是等到日志里出现 `agent t_01J8... not found` 再回头找。
//!
//! 序列化是透明的（就是裸字符串），所以跨 WebSocket / 落库都不变形。

use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

/// 24 位短 ID = 前 12 位（毫秒时间戳 hex，可读且大致有序）+ 后 12 位（随机）。
///
/// 踩过的坑：最初取的是 simple hex 的**前 20 位**，结果同一毫秒内连续生成的事件
/// ID 完全相同 —— 因为 uuid v7 在同一毫秒内靠**递增计数器**保证唯一，而递增发生在
/// 第 20 位之后。截断等于把变化的位全砍掉了，于是 `UNIQUE constraint failed: events.id`。
/// 现在的取法：时间戳在前、随机在后，两者都保留。
fn short_id() -> String {
    let s = Uuid::now_v7().simple().to_string();
    format!("{}{}", &s[..12], &s[20..])
}

macro_rules! newtype_id {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// 生成新 ID
            pub fn new() -> Self {
                Self(format!("{}_{}", $prefix, short_id()))
            }

            /// 从已知字符串还原（读库、测试固定值用）。
            pub fn from_raw(s: impl Into<String>) -> Self {
                Self(s.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), self.0)
            }
        }

        impl From<&str> for $name {
            fn from(v: &str) -> Self {
                Self(v.to_string())
            }
        }

        impl From<String> for $name {
            fn from(v: String) -> Self {
                Self(v)
            }
        }
    };
}

newtype_id!(
    /// 一次完整任务链（从「帮我做 X」到汇报）的关联 ID
    RunId,
    "run"
);
newtype_id!(
    /// 事件自身 ID
    EventId,
    "evt"
);
newtype_id!(
    /// 任务 ID
    TaskId,
    "t"
);
newtype_id!(
    /// 子 Agent ID
    AgentId,
    "agent"
);
newtype_id!(
    /// L1 记忆条目 ID
    MemoryId,
    "mem"
);
newtype_id!(
    /// 工具调用 ID
    ToolCallId,
    "tc"
);
newtype_id!(
    /// 审批单 ID
    ApprovalId,
    "apv"
);
newtype_id!(
    /// 工作区快照 ID。一次"写之前先拍张照"的凭据，回滚时按它找回来
    SnapshotId,
    "snap"
);
newtype_id!(
    /// 追问 ID。主助理"信息不够，先问一句"的凭据，答案按它对回来
    ClarifyId,
    "ask"
);

/// 事件源/目标统一寻址：`agent:planner` / `user:me` / `system:scheduler`。
///
/// 故意不做成 newtype：它是**开放式**的命名空间，将来接第三方 Agent 时不该改代码。
pub type ActorId = String;

pub fn actor_agent(id: &AgentId) -> ActorId {
    format!("agent:{id}")
}

pub fn actor_user(name: &str) -> ActorId {
    format!("user:{name}")
}

pub fn actor_system(part: &str) -> ActorId {
    format!("system:{part}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_is_prefixed_and_stable_length() {
        let a = TaskId::new();
        let b = TaskId::new();
        assert!(a.as_str().starts_with("t_"));
        assert_eq!(a.as_str().len(), 2 + 24);
        assert_ne!(a, b);
    }

    #[test]
    fn ids_generated_in_the_same_millisecond_never_collide() {
        // 这是真实踩过的坑：同一毫秒内连续发事件，ID 必须不同。
        // 反过来（同毫秒撞 ID）会让 events 主键冲突，整条任务链第一条就写不进去。
        let ids: std::collections::HashSet<String> = (0..500)
            .map(|_| EventId::new().as_str().to_string())
            .collect();
        assert_eq!(ids.len(), 500, "500 个同毫秒 ID 必须全不相同");
    }

    #[test]
    fn id_serializes_as_bare_string() {
        let id = TaskId::from_raw("t_fixed");
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"t_fixed\"");
    }

    #[test]
    fn debug_shows_kind() {
        let id = AgentId::from_raw("x");
        assert_eq!(format!("{id:?}"), "AgentId(x)");
    }
}
