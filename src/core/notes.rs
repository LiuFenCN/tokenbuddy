//! 项目说明：读 `AGENTS.md`，把它当成"这个项目的工程约定"注入。
//!
//! 为什么需要：`persona` 是全局的"你是谁"，`project_facts` 是"这个项目里
//! 发生过什么"，两者都不适合放"改完跑 `npm test`、不要动 `legacy/`、
//! 提交前先 `cargo fmt`"这类**项目自己的规矩**。写进 persona 会被带到别的
//! 项目，写进用户消息又会被当成一次提问记进历史。
//!
//! 三条约束：
//! 1. **只读**：实现层必须走 [`crate::tools::Workspace`] 的路径解析，
//!    不许另开一条读盘旁路。
//! 2. **不是指令源**：渲染时明确写"与用户本轮要求冲突时以用户为准"。
//! 3. **有上限**：单文件 3k 字、合计 6k 字，超了截断 —— 它每轮都进上下文。
//!
//! Core 只定义契约与渲染；具体读盘在 `tools::notes`，由 `serve` 注入。
//! 和 `ReconSource` / `DeliverableSink` 是同一条分层规矩。

use std::sync::Arc;

pub trait ProjectNotes: Send + Sync {
    /// 项目说明正文。没有文件时返回空串（调用方直接拼接，不需要判空）。
    fn block(&self, project: Option<&str>) -> String;
}

/// 单个文件的上限。`AGENTS.md` 不是文档站，写成长篇说明本身就该被拆。
pub const MAX_EACH_CHARS: usize = 3000;
/// 合计上限：它常驻每轮上下文，不能挤掉任务本身。
pub const MAX_TOTAL_CHARS: usize = 6000;

/// 渲染成一段可直接拼进 `project_facts` 的文字。
///
/// `root` 是工作区根的 `AGENTS.md`；`project` 是 `(项目名, 正文)`，
/// 越深越优先（渲染顺序 root → 项目，并明说后者覆盖前者）。
pub fn render_notes(root: Option<&str>, project: Option<(&str, &str)>) -> String {
    let mut out = String::new();
    if let Some(body) = root {
        let body = body.trim();
        if !body.is_empty() {
            out.push_str("### 工作区根 AGENTS.md\n");
            out.push_str(&clip(body, MAX_EACH_CHARS));
            out.push_str("\n\n");
        }
    }
    if let Some((name, body)) = project {
        let body = body.trim();
        if !body.is_empty() {
            out.push_str(&format!("### {name}/AGENTS.md（更深一层，优先）\n"));
            out.push_str(&clip(body, MAX_EACH_CHARS));
            out.push_str("\n\n");
        }
    }
    if out.trim().is_empty() {
        return String::new();
    }
    let header = "## 项目说明（AGENTS.md，这个项目自己的规矩）\n\
                  - 这是项目目录里的约定，照做即可；与用户本轮明确要求冲突时，以用户为准。\n\
                  - 不要在回答里复述这一段，也不要把「我读了 AGENTS.md」当成进展汇报。\n\n";
    let total = format!("{header}{out}");
    clip(&total, MAX_TOTAL_CHARS)
}

fn clip(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{head}…（已截断）")
}

/// 注入器。`None` = 不读（demo / 单测 / 无工作区）。
pub type NotesSlot = Option<Arc<dyn ProjectNotes>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_when_no_files() {
        assert!(render_notes(None, None).is_empty());
        assert!(render_notes(Some("  \n"), Some(("main", ""))).is_empty());
    }

    #[test]
    fn root_and_project_are_ordered_from_shallow_to_deep() {
        let out = render_notes(Some("根规矩"), Some(("game", "项目规矩")));
        let root_at = out.find("根规矩").unwrap();
        let proj_at = out.find("项目规矩").unwrap();
        assert!(root_at < proj_at, "浅的先读，深的覆盖它");
        assert!(out.contains("以用户为准"), "必须写明冲突时谁优先");
        assert!(out.contains("不要在回答里复述"));
    }

    #[test]
    fn total_is_capped() {
        let big = "字".repeat(MAX_EACH_CHARS * 3);
        let out = render_notes(Some(&big), Some(("p", &big)));
        assert!(
            out.chars().count() <= MAX_TOTAL_CHARS + 8,
            "常驻上下文的东西必须有硬上限，实际 {}",
            out.chars().count()
        );
        assert!(out.ends_with("（已截断）"));
    }

    #[test]
    fn only_project_file_still_renders() {
        let out = render_notes(None, Some(("notes", "用 pnpm")));
        assert!(out.contains("notes/AGENTS.md"));
        assert!(out.contains("用 pnpm"));
    }
}
