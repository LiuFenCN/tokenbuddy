//! 交付物：把"这一轮到底产出了什么"变成一个真文件。
//!
//! 之前所有结论都只活在事件流里：屏幕上有一句 summary，Agent 的产出物
//! （`TaskResult.artifacts`）在内存里转一圈就丢了。关掉页面再回来，
//! 除了能回放一串事件，你拿不到任何可以直接交给别人的东西。
//!
//! 边界：
//! - **core 只描述"要写什么"**，不碰磁盘。`DeliverableSink` 由传输层注入，
//!   于是单测可以拿一个内存 sink 验证内容与事件，不必造临时目录。
//! - **只有写盘成功才发 `deliverable.saved`**。反过来"事件说存了、文件其实没落地"
//!   是最难发现的一类假成功 —— 事件流撒谎的成本太低了。
//! - 渲染是纯函数，格式变更不需要起服务。

use crate::domain::entity::Artifact;
use crate::domain::ids::RunId;

/// 单条产出物里最多抄多少字进交付文档。
///
/// 不设上限的话，某个 Agent 把整篇网页塞进 `Artifact::text` 就能生成几十 MB 的 md，
/// 而这份文档本来是给人快速扫一眼用的。
const MAX_ARTIFACT_CHARS: usize = 4000;

#[derive(Debug, Clone, PartialEq)]
pub struct DeliverableSection {
    pub title: String,
    pub assignee: Option<String>,
    pub state: String,
    pub score: Option<f64>,
    pub summary: String,
    pub artifacts: Vec<Artifact>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeliverableStats {
    pub tasks: usize,
    pub done: usize,
    pub rejections: u32,
    pub duration_ms: u64,
    pub cost_usd: f64,
    pub cancelled: bool,
    pub events: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeliverableDoc {
    pub run_id: RunId,
    pub at_ms: i64,
    pub input: String,
    pub summary: String,
    pub sections: Vec<DeliverableSection>,
    pub stats: DeliverableStats,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeliverableSaved {
    /// 相对工作区的路径（`.harness/deliverables/xxx.md`）
    pub path: String,
    pub bytes: u64,
    pub sections: u32,
}

/// 只描述核验时的文件状态；不证明创建者、写入时间或数据行正确。
#[derive(Debug, Clone, PartialEq)]
pub struct ObservedFile {
    /// 已解析且核实的工作区相对路径。
    pub path: String,
    /// 同一文件相对于本轮项目根的路径；未选项目时不另设别名。
    pub project_path: Option<String>,
    pub bytes: u64,
    pub csv_header: Option<Vec<String>>,
    /// 仅显式转换的小型 CSV 输出；Some 表示完整解析到文件末尾。
    pub csv_rows: Option<Vec<Vec<String>>>,
}

/// 限长、完整的一次读取。原始字节只用于比较，不进入评审提示词。
pub struct CsvSample {
    pub bytes: Vec<u8>,
    pub table: Option<CsvTable>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CsvTable {
    pub header: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// 只读文本任务的一次完整采样。拿不到完整、合法、有界的文本时直接不产出，
/// 不把半截字节或猜出来的编码交给评审器。原始字节只用于比对，文本才进提示词。
pub struct TextSample {
    pub bytes: Vec<u8>,
    pub text: String,
}

/// 将项目内的用户路径变成工作区键；不按文件名后缀猜测，不折叠 `..`。
pub(crate) fn project_file_key(project: Option<&str>, path: &str) -> Result<String, &'static str> {
    let safe = |s: &str| !s.is_empty() && s != "." && s != ".."
        && !s.eq_ignore_ascii_case(".harness") && !s.contains([':', '/', '\\'])
        && !s.ends_with(['.', ' ']) && !s.chars().any(char::is_control);
    let normalized = path.replace('\\', "/");
    if normalized.ends_with("/.") || normalized == "."
        || !normalized.split('/').all(|s| s == "." || safe(s))
        || project.is_some_and(|p| !safe(p))
    {
        return Err("不是可核验的项目相对路径");
    }
    let path = normalized.split('/').filter(|&s| s != ".").collect::<Vec<_>>().join("/");
    Ok(match project {
        Some(p) if !path.starts_with(&format!("{p}/")) => format!("{p}/{path}"),
        _ => path,
    })
}

/// 指向一次具体的写前快照。文件正文不跨过适配器边界。
pub struct EditCheck<'a> {
    pub run: &'a str,
    pub snapshot: &'a crate::domain::event::WorkspaceSnapshotPayload,
    pub project: Option<&'a str>,
    pub path: &'a str,
    pub old: &'a str,
    pub new: &'a str,
}

/// 落盘适配器。返回的路径会写进事件，所以**必须在文件真的写完之后**才能返回 Ok。
pub trait DeliverableSink: Send + Sync {
    fn save(&self, doc: &DeliverableDoc) -> Result<DeliverableSaved, String>;

    /// `Ok(false)` 只表示有可靠底片但最终字节不符；证据不足一律 Err。
    fn check_edit(&self, _edit: EditCheck<'_>) -> Result<bool, &'static str> {
        Err("无法读取改前快照进行核验")
    }

    fn sample_input_csv(&self, _project: Option<&str>, _path: &str) -> Option<CsvSample> {
        None
    }

    /// 只读文本任务的输入底片：必须完整、有界、UTF-8 且不含 NUL，否则 None。
    fn sample_input_text(&self, _project: Option<&str>, _path: &str) -> Option<TextSample> {
        None
    }

    /// 只核验指定路径，不枚举目录。没有读取能力不能当作文件存在。
    fn observe(&self, project: Option<&str>, path: &str) -> Result<ObservedFile, String> {
        self.observe_output(project, path, false)
    }

    fn observe_output(&self, _project: Option<&str>, _path: &str, _include_rows: bool) -> Result<ObservedFile, String> {
        Err("无法读取项目文件进行核验".into())
    }
}

/// 无操作实现：没配工作区时（例如纯演示 / 单测）整条链照常跑，只是不落盘、不发事件。
pub struct NoDeliverables;

impl DeliverableSink for NoDeliverables {
    fn save(&self, _doc: &DeliverableDoc) -> Result<DeliverableSaved, String> {
        Err("没有配置交付物目录".into())
    }
}

/// 渲染 Markdown。纯函数，单测直接比字符串。
pub fn render_markdown(d: &DeliverableDoc) -> String {
    let mut s = String::new();
    s.push_str(&format!("# 交付物 · {}\n\n", d.run_id));
    s.push_str(
        "> 本文件由 TokenBuddy 在收尾时自动生成，位于保留目录 `.harness/deliverables/`。\n\
         > 文件工具看不到它，`shell.exec` 的快照也不会把它扫进去。\n\n",
    );
    s.push_str(&format!("- **用户输入**：{}\n", one_line(&d.input)));
    s.push_str(&format!("- **生成时间**：{} UTC\n", utc_stamp(d.at_ms)));
    s.push_str(&format!(
        "- **状态**：{}\n",
        if d.stats.cancelled {
            "被用户中止"
        } else {
            "已跑完"
        }
    ));
    s.push_str(&format!(
        "- **任务**：{} 个（交付 {} 个 / 打回 {} 次）\n",
        d.stats.tasks, d.stats.done, d.stats.rejections
    ));
    s.push_str(&format!(
        "- **用时**：{:.1}s ｜ **花费**：${:.4} ｜ **事件**：{} 条\n\n",
        d.stats.duration_ms as f64 / 1000.0,
        d.stats.cost_usd,
        d.stats.events
    ));

    s.push_str("## 结论\n\n");
    s.push_str(d.summary.trim());
    s.push_str("\n\n## 各任务的产出\n\n");
    if d.sections.is_empty() {
        s.push_str("（这一轮没有派过任务）\n");
    }
    for (i, sec) in d.sections.iter().enumerate() {
        let who = sec.assignee.as_deref().unwrap_or("未指派");
        let score = sec
            .score
            .map(|v| format!("，得分 {v:.0}"))
            .unwrap_or_default();
        s.push_str(&format!(
            "### {}. {} · {} · {}{}\n\n",
            i + 1,
            one_line(&sec.title),
            one_line(who),
            one_line(&sec.state),
            score
        ));
        if !sec.summary.trim().is_empty() {
            s.push_str(&indent(&clip(&sec.summary)));
            s.push('\n');
        }
        if sec.artifacts.is_empty() {
            s.push_str("（没有登记产出物）\n\n");
            continue;
        }
        s.push('\n');
        for a in &sec.artifacts {
            let kind = format!("{:?}", a.kind).to_lowercase();
            s.push_str(&format!(
                "- **{}**（{}）：{}\n",
                one_line(&a.label),
                kind,
                indent(&clip(&a.value)).trim_end()
            ));
        }
        s.push('\n');
    }
    s.push_str("---\n\n*事件流按 `run_id` 回放；本文件是它的可读摘要，不是真相源。*\n");
    s
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(s: &str) -> String {
    let mut out: String = s.chars().take(MAX_ARTIFACT_CHARS).collect();
    if s.chars().count() > MAX_ARTIFACT_CHARS {
        out.push_str("…（原文过长，此处截断）");
    }
    out
}

fn indent(s: &str) -> String {
    s.lines().map(|l| format!("  {l}\n")).collect::<String>()
}

/// epoch 毫秒 → `YYYY-MM-DD HH:MM:SS`。
///
/// 不想为一行时间戳拉进 chrono。用的是 civil_from_days（Howard Hinnant 的
///  Civil calendar 算法），只处理非负天数 —— 1970 之前的时间戳在这个项目里不存在。
fn utc_stamp(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    let days = secs / 86_400;
    let sod = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::TaskState;

    fn doc() -> DeliverableDoc {
        DeliverableDoc {
            run_id: RunId::from_raw("run_abc"),
            at_ms: 1_763_136_000_000,
            input: "整理  一份\n简报".into(),
            summary: "做完了：3 个任务里 3 个交付。".into(),
            sections: vec![DeliverableSection {
                title: "取证".into(),
                assignee: Some("researcher".into()),
                state: format!("{:?}", TaskState::Done),
                score: Some(88.0),
                summary: "找到两个来源".into(),
                artifacts: vec![
                    Artifact::text("目录清单", "根目录为空"),
                    Artifact::url("来源 A", "https://a.example"),
                ],
            }],
            stats: DeliverableStats {
                tasks: 1,
                done: 1,
                rejections: 0,
                duration_ms: 1200,
                cost_usd: 0.0025,
                cancelled: false,
                events: 31,
            },
        }
    }

    #[test]
    fn markdown_has_the_conclusion_and_every_artifact() {
        let md = render_markdown(&doc());
        assert!(md.contains("做完了：3 个任务里 3 个交付"));
        assert!(md.contains("目录清单"));
        assert!(md.contains("https://a.example"));
        assert!(md.contains("### 1. 取证 · researcher · Done，得分 88"));
        assert!(md.contains("- **任务**：1 个（交付 1 个 / 打回 0 次）"));
        // 用户输入里的换行不能把列表项劈成两行
        assert!(md.contains("- **用户输入**：整理 一份 简报"));
    }

    #[test]
    fn cancelled_run_is_labelled_as_such() {
        let mut d = doc();
        d.stats.cancelled = true;
        assert!(render_markdown(&d).contains("**状态**：被用户中止"));
    }

    #[test]
    fn a_huge_artifact_cannot_blow_up_the_document() {
        let mut d = doc();
        d.sections[0].artifacts[0].value = "x".repeat(20_000);
        let md = render_markdown(&d);
        assert!(md.len() < 8_000, "文档被一个产出物撑到了 {} 字节", md.len());
        assert!(md.contains("原文过长，此处截断"));
    }

    #[test]
    fn empty_run_still_produces_a_readable_document() {
        let mut d = doc();
        d.sections.clear();
        assert!(render_markdown(&d).contains("（这一轮没有派过任务）"));
    }

    #[test]
    fn utc_conversion_matches_known_values() {
        assert_eq!(utc_stamp(0), "1970-01-01 00:00:00");
        assert_eq!(utc_stamp(1_763_136_000_000), "2025-11-14 16:00:00");
    }
}
