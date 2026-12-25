//! 计划板：让 Agent 在动手前把"这一轮要做几步"登记出来，跑的时候自己勾。
//!
//! 为什么不复用任务图：任务图是**拆解器**的产物，运行中改它等于改调度
//! （状态机、依赖、验收全绑在上面）。这里要的是执行者自己的清单，粒度比任务
//! 更细、变化更频繁，而且**不参与调度** —— 它只是"我打算这么做"的对外声明。
//!
//! 三条约束：
//! 1. **只能动自己写的条目**：实现层按 `origin=agent` 认领，用户手写的待办
//!    一个字都不许碰。Agent 全量覆盖自己的清单，等于"重写我的计划"，不是
//!    "删用户的清单"。
//! 2. **有上限**：8 步。超过就不是计划，是流水账。
//! 3. **状态收敛**：同一时刻最多一条 `in_progress`，和待办五态的规矩一致 ——
//!    界面上出现两条"执行中"是直接的不一致。
//!
//! Core 只做校验与契约，落盘在 serve（待办文件是它的资产），
//! 和 `ProjectNotes` / `DeliverableSink` 同一条分层。

use std::sync::Arc;

/// 一步。`status` 只允许五态，具体字符串与待办一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStep {
    pub step: String,
    pub status: String,
}

pub const MAX_STEPS: usize = 8;
pub const PENDING: &str = "pending";
pub const IN_PROGRESS: &str = "in_progress";
pub const DONE: &str = "done";
pub const FAILED: &str = "failed";
pub const SKIPPED: &str = "skipped";

pub const STATUSES: [&str; 5] = [PENDING, IN_PROGRESS, DONE, FAILED, SKIPPED];

/// 写计划的地方。`None` 会话 = 一次性任务，没处登记。
pub trait PlanBoard: Send + Sync {
    /// 覆盖式替换 Agent 自己那份清单。返回登记后的步数。
    fn replace_agent_steps(
        &self,
        session: Option<&str>,
        steps: &[AgentStep],
    ) -> Result<usize, String>;
}

pub type PlanSlot = Option<Arc<dyn PlanBoard>>;

/// 把模型给的 `(step, status)` 收敛成能落盘的清单。
///
/// 宽容但不放纵：常见别名照收（`completed`/`done`、`todo`/`pending`、
/// `active`/`in_progress`），不认识的状态直接报错让它改 —— 悄悄改成 pending
/// 会让模型以为"我做完了"被记下了。
pub fn normalize(raw: &[(String, String)]) -> Result<Vec<AgentStep>, String> {
    let mut steps: Vec<AgentStep> = Vec::new();
    for (text, status) in raw {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let status = canonical_status(status).ok_or_else(|| {
            format!(
                "状态「{}」不认识。只能用：pending / in_progress / done / failed / skipped",
                status.trim()
            )
        })?;
        steps.push(AgentStep {
            step: clip(text, 120),
            status: status.to_string(),
        });
    }
    if steps.is_empty() {
        return Err("一步都没有。要登记计划就给出 1–8 步；不登记就不要调用这个工具。".into());
    }
    if steps.len() > MAX_STEPS {
        return Err(format!(
            "{} 步太多了（上限 {MAX_STEPS}）。计划是给人看进度的，不是流水账：合并成关键几步再来。",
            steps.len()
        ));
    }
    // 单活跃：保留最后一条 in_progress，其余回 pending。
    // 保留"最后一条"是因为模型从上往下重写时，最新的那步才是它现在在做的。
    if let Some(last) = steps.iter().rposition(|s| s.status == IN_PROGRESS) {
        for (i, s) in steps.iter_mut().enumerate() {
            if i != last && s.status == IN_PROGRESS {
                s.status = PENDING.to_string();
            }
        }
    }
    Ok(steps)
}

fn canonical_status(raw: &str) -> Option<&'static str> {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "pending" | "todo" | "waiting" | "not_started" => Some(PENDING),
        "in_progress" | "inprogress" | "doing" | "active" | "running" => Some(IN_PROGRESS),
        "done" | "completed" | "complete" | "finished" => Some(DONE),
        "failed" | "error" => Some(FAILED),
        "skipped" | "blocked" | "cancelled" | "canceled" => Some(SKIPPED),
        _ => None,
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn aliases_are_accepted() {
        let steps = normalize(&raw(&[
            ("读文件", "todo"),
            ("写报告", "active"),
            ("跑测试", "completed"),
            ("发邮件", "blocked"),
        ]))
        .unwrap();
        let got: Vec<&str> = steps.iter().map(|s| s.status.as_str()).collect();
        assert_eq!(got, [PENDING, IN_PROGRESS, DONE, SKIPPED]);
    }

    #[test]
    fn only_one_step_is_in_progress() {
        let steps = normalize(&raw(&[
            ("a", "in_progress"),
            ("b", "in_progress"),
            ("c", "in_progress"),
        ]))
        .unwrap();
        let live: Vec<&str> = steps
            .iter()
            .filter(|s| s.status == IN_PROGRESS)
            .map(|s| s.step.as_str())
            .collect();
        assert_eq!(live, ["c"], "最新的那步才算在执行");
        assert_eq!(steps[0].status, PENDING);
    }

    #[test]
    fn unknown_status_is_an_error_not_a_silent_fix() {
        let err = normalize(&raw(&[("a", "差不多做完了")])).unwrap_err();
        assert!(err.contains("不认识"), "{err}");
    }

    #[test]
    fn empty_and_overlong_lists_are_refused() {
        assert!(normalize(&raw(&[("", "pending")])).is_err());
        let many: Vec<(String, String)> = (0..MAX_STEPS + 1)
            .map(|i| (format!("第 {i} 步"), PENDING.to_string()))
            .collect();
        let err = normalize(&many).unwrap_err();
        assert!(err.contains("太多了"), "{err}");
    }

    #[test]
    fn long_step_text_is_clipped() {
        let long = "很长的步骤".repeat(100);
        let steps = normalize(&raw(&[(&long, "pending")])).unwrap();
        assert_eq!(steps[0].step.chars().count(), 120);
    }
}
