//! Obsidian 投影（M3）。
//!
//! 一条铁律：**库是唯一真相源，vault 里的文件是给人看的视图**。
//! 所以这里只有 `DB → 文件` 一个方向，文件被改了也不会回流 —— 双向同步的
//! 冲突合并成本远高于收益，而且会让"哪份算数"变成玄学。
//!
//! **唯一的例外是技能正文**（`TokenBuddy/技能/*.md`）：技能是"怎么干活"的
//! 打法手册，人在 Obsidian 里改它比在设置弹层里改舒服得多。那边允许改，
//! 但要**手动点「导入技能」**才写回库（带 `memory_edits` 流水、可回滚），
//! 不做"每轮自动扫描文件"——那会让一次误编辑在下一轮悄悄生效。
//!
//! 四份投影：
//! - `记忆/MEMORY.md`：事实 + 偏好的只读快照
//! - `记忆/日志/YYYY-MM-DD.md`：每轮跑完追加一段流水（当天累积，不覆盖）
//! - `记忆/归档/<名字>-<日期>.md`：会话收尾的人读版归档包
//! - `技能/<技能名>.md`：技能正文（可编辑，手动导回）
//!
//! 路径模板固定，由调用方拼好再传进来 —— vault 在工作区之外，这块逻辑
//! **不经过子 Agent 的 fs 工具**，避免给它开全盘权限。

use std::io;
use std::path::{Path, PathBuf};

use crate::store::FactRow;

/// vault 内的相对目录。改这里等于改所有用户的落点，慎重。
pub const VAULT_SUBDIR: &str = "TokenBuddy/记忆";
/// 快照文件名。
pub const NOTE_NAME: &str = "MEMORY.md";
/// 每日日志目录（相对 vault）。
pub const DAILY_SUBDIR: &str = "TokenBuddy/记忆/日志";
/// 归档包目录（相对 vault）。
pub const ARCHIVE_SUBDIR: &str = "TokenBuddy/记忆/归档";
/// 技能正文目录（相对 vault，**可编辑区**）。
pub const SKILL_SUBDIR: &str = "TokenBuddy/技能";

/// 时间戳 → `YYYY-MM-DD HH:MM`（**北京时间**，UTC+8）。
///
/// 这个产品是单机本地使用，用户就在东八区；在文件里写 UTC 会让人看到"昨天
/// 23:10 的导出"，明明刚刚才点过。不引 chrono 是因为只需要一个固定时区的
/// 格式化，为它多一个依赖不值得。
pub fn stamp(ms: i64) -> String {
    let local = ms + 8 * 3600 * 1000;
    let days = local.div_euclid(86_400_000);
    let rem = local.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let hh = rem / 3_600_000;
    let mm = (rem % 3_600_000) / 60_000;
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

/// 天数 → (年, 月, 日)。Howard Hinnant 的 civil_from_days，纯整数运算。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (mp + if mp < 10 { 3 } else { -9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 生成 `MEMORY.md` 全文。纯函数，可单测。
///
/// **双向同步的格式约束**：每条事实行尾带 `<!-- tb:<id> -->`。这个注释在
/// Obsidian 的阅读视图里看不见，但同步时靠它认领"文件里的这条就是库里那条"。
/// 没有 id 的条目只能当成新笔记提示，不能静默改库。
pub fn render_memory_note(facts: &[FactRow], prefs: &[String], at: i64) -> String {
    let mut s = String::new();
    s.push_str("---\n");
    s.push_str("source: tokenbuddy\n");
    s.push_str(&format!("updated: {}\n", stamp(at)));
    s.push_str("tags: [记忆, TokenBuddy]\n");
    s.push_str("---\n\n");
    s.push_str("# TokenBuddy 记得的事\n\n");
    s.push_str("> 这一份**可以改**：改正文、置顶、删条目后，在应用里点「记忆 → 双向同步」。\n");
    s.push_str("> 行尾的 `<!-- tb:... -->` 是认领标记，别删；删了就只能当新笔记，回流不会生效。\n");
    s.push_str("> 「关于你」这一段暂时是只读投影（偏好有自己的历史通道）。\n\n");

    // 事实层不再只投影 env/project：经验、踩坑同样是"长期记忆"，
    // 只是分组不同。按人读的顺序排，不按数据库字段排。
    // 项目事实按项目名分节：`project:main` 只出现在「项目：main」下面，
    // 不和别的项目混在一起。
    let mut by_project: std::collections::BTreeMap<&str, Vec<&FactRow>> =
        std::collections::BTreeMap::new();
    for r in facts.iter().filter(|r| r.kind == "project") {
        if let Some(p) = r.scope_ref.strip_prefix("project:") {
            by_project.entry(p).or_default().push(r);
        }
    }

    let groups: [(&str, &[&str]); 3] = [
        ("## 环境", &["env"]),
        ("## 项目（通用）", &["project"]),
        ("## 经验与踩坑", &["lesson", "pattern", "experience"]),
    ];
    let mut wrote_any = false;
    for (title, kinds) in groups {
        let group: Vec<&FactRow> = facts
            .iter()
            .filter(|r| kinds.contains(&r.kind.as_str()))
            .filter(|r| {
                // 已按项目分节的项目事实，不再出现在「项目（通用）」里。
                !(r.kind == "project" && r.scope_ref.starts_with("project:"))
            })
            .collect();
        if group.is_empty() {
            continue;
        }
        wrote_any = true;
        s.push_str(title);
        s.push_str("\n\n");
        for r in group {
            let star = if r.pinned { "★ " } else { "" };
            s.push_str(&format!(
                "- {star}{} <!-- tb:{} -->\n",
                r.body.trim().replace('\n', " "),
                r.id
            ));
        }
        s.push('\n');
    }
    for (project, group) in by_project {
        wrote_any = true;
        s.push_str(&format!("## 项目：{project}\n\n"));
        for r in group {
            let star = if r.pinned { "★ " } else { "" };
            s.push_str(&format!(
                "- {star}{} <!-- tb:{} -->\n",
                r.body.trim().replace('\n', " "),
                r.id
            ));
        }
        s.push('\n');
    }
    if !wrote_any {
        s.push_str("（还没有记下任何事实。）\n\n");
    }

    if !prefs.is_empty() {
        s.push_str("## 关于你（只读）\n\n");
        for p in prefs {
            s.push_str(&format!("- {}\n", p.trim()));
        }
        s.push('\n');
    }

    s.push_str(&format!("---\n\n最后同步：{}（北京时间）\n", stamp(at)));
    s
}

/// 从 `MEMORY.md` 里认领事实行。
///
/// 只认带 `<!-- tb:id -->` 的行；无 id 的行留给"新笔记提示"，不自动入库 ——
/// 用户在文件里随手贴一段话，不应该被当成一条事实悄悄写进记忆。
pub struct NoteFact {
    pub id: String,
    pub kind: String,
    /// 这条属于谁：`user:owner` 全局，`project:<name>` 某个项目。
    pub scope_ref: String,
    pub body: String,
    pub pinned: bool,
}

pub fn parse_memory_note(text: &str) -> Vec<NoteFact> {
    let mut kind = "env".to_string();
    let mut scope_ref = "user:owner".to_string();
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(title) = t.strip_prefix("## ") {
            let title = title.trim();
            kind = match title {
                "环境" => "env",
                t if t.starts_with("项目") => "project",
                "经验与踩坑" => "lesson",
                // 偏好自己有历史通道，文件这一截仍只读；不要把它导成 env 事实。
                t if t.starts_with("关于你") => "",
                _ => "env",
            }
            .to_string();
            scope_ref = title
                .strip_prefix("项目：")
                .map(|p| format!("project:{}", p.trim()))
                .unwrap_or_else(|| "user:owner".to_string());
            continue;
        }
        if kind.is_empty() || !t.starts_with("- ") {
            continue;
        }
        let body = t.trim_start_matches("- ").trim();
        let pinned = body.starts_with('★');
        let body = body.trim_start_matches('★').trim();
        let (id, clean) = match body.find("<!-- tb:") {
            Some(start) => {
                let rest = &body[start + "<!-- tb:".len()..];
                let end = rest.find("-->").unwrap_or(rest.len());
                let id = rest[..end].trim().to_string();
                (id, body[..start].trim().to_string())
            }
            // 人在文件里新加的一条：没有认领标记，但确实属于这个分组。
            None => (String::new(), body.to_string()),
        };
        let clean = clean.trim_end_matches('★').trim().to_string();
        if clean.is_empty() {
            continue;
        }
        out.push(NoteFact {
            id,
            kind: kind.clone(),
            scope_ref: scope_ref.clone(),
            body: clean,
            pinned,
        });
    }
    out
}

/// 写到 `<vault>/TokenBuddy/记忆/MEMORY.md`。目录不存在就建。
///
/// 用临时文件 + rename：中途崩了不会留下半份 Markdown 把上一次的快照毁掉。
pub fn write_note(vault: &Path, content: &str) -> io::Result<PathBuf> {
    write_at(vault, VAULT_SUBDIR, NOTE_NAME, content)
}

/// 原子写：`<vault>/<subdir>/<name>`，目录不存在就建。
///
/// 所有投影共用这一条落盘路径 —— 临时文件 + rename，宁可多一次写，
/// 也不要让半份文件覆盖上一次的完整快照（Obsidian 会立刻索引半份内容）。
pub fn write_at(vault: &Path, subdir: &str, name: &str, content: &str) -> io::Result<PathBuf> {
    let dir = vault.join(subdir.replace('/', std::path::MAIN_SEPARATOR_STR));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(name);
    let tmp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// `YYYY-MM-DD`（北京时间）。日志按这个粒度一天一个文件。
pub fn date_of(ms: i64) -> String {
    stamp(ms)[..10].to_string()
}

/// 一轮的摘要信息 —— 每日日志的输入。用结构体而不是一长串参数：
/// 这些字段全是"人看日志时想知道的东西"，少一个日志就成了空壳。
pub struct TurnDigest<'a> {
    pub run_id: &'a str,
    /// 用户这一轮说了什么（只取第一行，日志不该被一大段需求淹没）
    pub input: &'a str,
    pub summary: &'a str,
    /// (标题, 状态, 尝试次数)
    pub tasks: &'a [(String, String, u32)],
    pub rejections: u32,
    pub duration_ms: u64,
    pub cancelled: bool,
    /// 交付文档在工作区里的相对路径（没有交付就是 None）
    pub deliverable: Option<&'a str>,
}

fn first_line(s: &str, cap: usize) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    let cut: String = line.chars().take(cap).collect();
    if line.chars().count() > cap {
        format!("{cut}…")
    } else {
        cut
    }
}

fn flatten(s: &str, cap: usize) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = one.chars().take(cap).collect();
    if one.chars().count() > cap {
        format!("{cut}…")
    } else {
        cut
    }
}

/// 日志文件头。只在当天第一次写时出现。
pub fn daily_head(date: &str) -> String {
    format!(
        "---\ndate: {date}\nsource: tokenbuddy\ntags: [日志, TokenBuddy]\n---\n\n\
         # {date} · 今日日志\n\n\
         > 这是**自动记的流水**：每轮跑完追加一段。改这里不会生效，\n\
         > 它只是「今天都干了什么」的一页纸，真相仍在事件库里。\n\n"
    )
}

/// 一轮 → 日志里的一段。纯函数，可单测。
pub fn render_daily_entry(d: &TurnDigest<'_>, at: i64) -> String {
    let clock = stamp(at);
    let clock = clock.get(11..16).unwrap_or("--:--");
    let count = |key: &str| d.tasks.iter().filter(|(_, state, _)| state == key).count();
    let done = count("done");
    let mut counts = format!("完成 {done} / 失败 {}", count("failed"));
    for (key, label) in [("denied", "拒绝"), ("blocked", "阻塞")] {
        let n = count(key);
        if n > 0 { counts.push_str(&format!(" / {label} {n}")); }
    }
    let secs = d.duration_ms as f64 / 1000.0;

    let mut s = String::new();
    s.push_str(&format!("## {clock} · {}\n\n", first_line(d.input, 40)));
    s.push_str(&format!(
        "- 状态：{}；{} 个任务（{counts}），打回 {} 次，用时 {secs:.1}s\n",
        if d.cancelled { "被叫停" } else if done == d.tasks.len() { "完成" } else { "未全部交付" },
        d.tasks.len(),
        d.rejections
    ));
    if !d.tasks.is_empty() {
        let list: Vec<String> = d
            .tasks
            .iter()
            .map(|(title, state, attempts)| format!("{title}（{state}，{attempts} 次）"))
            .collect();
        s.push_str(&format!("- 任务：{}\n", list.join(" / ")));
    }
    if let Some(p) = d.deliverable {
        s.push_str(&format!("- 交付：`{p}`\n"));
    }
    let one = flatten(d.summary, 260);
    if !one.is_empty() {
        s.push_str(&format!("- 一句话：{one}\n"));
    }
    s.push_str(&format!("- run：`{}`\n\n", d.run_id));
    s
}

/// 追加一轮到当天日志。当天没有文件就先写头。
///
/// 追加而不是整天重写：日志是流水，重写会在某次崩溃里丢掉前半天。
pub fn append_daily(vault: &Path, at: i64, entry: &str) -> io::Result<PathBuf> {
    let date = date_of(at);
    let dir = vault.join(DAILY_SUBDIR.replace('/', std::path::MAIN_SEPARATOR_STR));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{date}.md"));
    let mut content = match std::fs::read_to_string(&path) {
        Ok(old) => old,
        Err(_) => daily_head(&date),
    };
    content.push_str(entry);
    write_at(vault, DAILY_SUBDIR, &format!("{date}.md"), &content)
}

/// 归档包里的一轮（人读版：只留"这轮想干嘛、做完什么"）。
pub struct ArchiveTurn<'a> {
    pub at: i64,
    pub input: &'a str,
    pub summary: &'a str,
    pub run_id: &'a str,
    pub deliverable: Option<&'a str>,
}

/// 归档包全文。纯函数，可单测。
///
/// 刻意**不做成第二份状态存储**：这里没有任务字段、没有打回流水的逐条拷贝，
/// 只有"人半年后翻到这一页，能想起这个项目干过什么"所需要的东西。
pub fn render_archive(session: &str, title: &str, turns: &[ArchiveTurn<'_>], at: i64) -> String {
    let first = turns.first().map(|t| stamp(t.at)).unwrap_or_default();
    let last = turns.last().map(|t| stamp(t.at)).unwrap_or_default();
    let mut s = String::new();
    s.push_str("---\n");
    s.push_str(&format!("project: {}\n", title.replace('\n', " ")));
    s.push_str(&format!("archived: {}\n", stamp(at)));
    s.push_str("source: tokenbuddy\n");
    // 会话 id 是"这份归档属于谁"的凭据：同一天两个会话重名时，靠它判断
    // 目标文件是自己上次那份（可覆盖）还是别人的（必须让路加尾缀）。
    s.push_str(&format!("session: {session}\n"));
    s.push_str("tags: [归档, TokenBuddy]\n");
    s.push_str("---\n\n");
    s.push_str(&format!("# 归档：{title}\n\n"));
    s.push_str("> 这是**会话收尾时生成的人读版归档**：真相仍在事件库里，\n");
    s.push_str("> 这里只汇总过程，不当作第二份状态存储。\n\n");
    s.push_str("## 概览\n\n");
    s.push_str(&format!("- 轮数：{}\n", turns.len()));
    if !first.is_empty() {
        s.push_str(&format!("- 起止：{first} → {last}\n"));
    }
    s.push_str(&format!("- 归档时间：{}（北京时间）\n\n", stamp(at)));

    s.push_str("## 每轮做了什么\n\n");
    for (i, t) in turns.iter().enumerate() {
        s.push_str(&format!(
            "- **第 {} 轮**（{}）{} — {}\n",
            i + 1,
            stamp(t.at),
            first_line(t.input, 60),
            flatten(t.summary, 120)
        ));
    }
    if turns.is_empty() {
        s.push_str("（这个会话还没有跑过任务。）\n");
    }
    s.push('\n');

    let mut paths: Vec<&str> = turns.iter().filter_map(|t| t.deliverable).collect();
    paths.sort_unstable();
    paths.dedup();
    if !paths.is_empty() {
        s.push_str("## 交付物\n\n");
        for p in paths {
            s.push_str(&format!("- `{p}`\n"));
        }
        s.push('\n');
    }

    s.push_str("---\n\n");
    s.push_str(&format!("归档于 {}（北京时间）\n", stamp(at)));
    s
}

/// 文件名清理：Obsidian 是文件系统上的库，`/` `:` 这类字符会直接建出目录。
/// 中文原样保留，不做拼音化 —— 人翻 vault 时要找得到。
pub fn sanitize_name(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if matches!(
            ch,
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\n' | '\r' | '\t'
        ) {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_matches('.').trim();
    let cut: String = trimmed.chars().take(60).collect();
    let cut = cut.trim().to_string();
    if cut.is_empty() {
        "未命名".to_string()
    } else {
        cut
    }
}

/// 技能正文 → 一份可编辑的 Markdown（`skill_id` 放在 frontmatter，导回时靠它认人）。
pub fn render_skill_note(id: &str, title: &str, body: &str, at: i64) -> String {
    format!(
        "---\nskill_id: {id}\nsource: tokenbuddy\nupdated: {}\ntags: [技能, TokenBuddy]\n---\n\n\
         > 这一份是**可编辑的**：改完在「设置 → 助手」点「导入技能」才会写回库，\n\
         > 写回会留历史、可回滚。不点导入，这里改的字一个都不会生效。\n\n\
         # {title}\n\n{}\n",
        stamp(at),
        body.trim()
    )
}

/// 导回时解析：认 `skill_id`，取 `# 标题` 之后的正文。
/// 解析不出 id 就整份跳过 —— 宁可少导，也不要把一份随手笔记塞进技能表。
pub fn parse_skill_note(text: &str) -> Option<(String, String, String)> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut id = String::new();
    let mut closed = false;
    for line in lines.by_ref() {
        let t = line.trim();
        if t == "---" {
            closed = true;
            break;
        }
        if let Some(v) = t.strip_prefix("skill_id:") {
            id = v.trim().trim_matches('"').trim_matches('\'').to_string();
        }
    }
    if !closed || id.is_empty() {
        return None;
    }
    let body: Vec<&str> = lines.collect();
    let mut start = 0usize;
    // 跳过导出时写下的说明块（`> ...`）与空行 —— 那是给人看的，不是正文
    while start < body.len()
        && (body[start].trim().is_empty() || body[start].trim_start().starts_with('>'))
    {
        start += 1;
    }
    let mut title = String::new();
    if start < body.len() && body[start].trim_start().starts_with("# ") {
        title = body[start].trim_start()[2..].trim().to_string();
        start += 1;
    }
    while start < body.len() && body[start].trim().is_empty() {
        start += 1;
    }
    let content = body[start..].join("\n").trim().to_string();
    if content.is_empty() {
        return None;
    }
    Some((id, title, content))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, kind: &str, body: &str, pinned: bool) -> FactRow {
        FactRow {
            id: id.into(),
            kind: kind.into(),
            scope_ref: "user:owner".into(),
            body: body.into(),
            pinned,
            salience: 0.5,
            hits: 0,
            created_at: 1,
        }
    }

    #[test]
    fn timestamp_is_beijing_time_not_utc() {
        // 1970-01-01 00:00 UTC = 北京 08:00
        assert_eq!(stamp(0), "1970-01-01 08:00");
        // 1e12 ms = 2001-09-09 01:46:40 UTC → 北京 09:46
        assert_eq!(stamp(1_000_000_000_000), "2001-09-09 09:46");
    }

    #[test]
    fn note_is_write_back_and_marks_owner() {
        let facts = vec![
            row("a", "env", "游戏根目录 D:\\Games", true),
            row("b", "project", "TokenBuddy 正在做记忆系统", false),
            row("l", "lesson", "天气查询要走 weather.today", false),
        ];
        let note = render_memory_note(&facts, &["回复用中文".into()], 1_000_000_000_000);
        assert!(note.contains("双向同步"), "必须写明可以改回来");
        assert!(note.contains("<!-- tb:a -->"), "每条事实要有认领标记");
        assert!(note.contains("## 环境") && note.contains("## 项目"));
        assert!(note.contains("## 经验与踩坑"), "经验也是长期记忆");
        assert!(note.contains("★ 游戏根目录"), "置顶要能一眼看出来");
        assert!(note.contains("关于你") && note.contains("回复用中文"));
    }

    #[test]
    fn empty_layer_has_no_fake_content() {
        let note = render_memory_note(&[], &[], 0);
        assert!(note.contains("还没有记下任何事实"));
        assert!(!note.contains("## 环境\n"), "空层不该出小标题");
    }

    #[test]
    fn memory_note_round_trips_into_owner_rows() {
        let facts = vec![row("mem_1", "env", "常住上海", true)];
        let note = render_memory_note(&facts, &[], 1_000_000_000_000);
        let parsed = parse_memory_note(&note);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "mem_1");
        assert_eq!(parsed[0].kind, "env");
        assert_eq!(parsed[0].body, "常住上海");
        assert!(parsed[0].pinned, "★ 要能解析成置顶");
    }

    #[test]
    fn project_facts_are_rendered_in_their_own_section() {
        let mut main = row("p_main", "project", "交付目录是 out/", false);
        main.scope_ref = "project:main".into();
        let mut other = row("p_other", "project", "静态站在 other 里", false);
        other.scope_ref = "project:other".into();
        let note = render_memory_note(&[main, other], &[], 1_000_000_000_000);
        assert!(note.contains("## 项目：main"));
        assert!(note.contains("## 项目：other"));
        assert!(
            !note.contains("## 项目（通用）\n\n- 交付目录"),
            "项目事实不该落进通用组"
        );
        let back = parse_memory_note(&note);
        assert_eq!(
            back.iter()
                .find(|p| p.id == "p_main")
                .map(|p| p.scope_ref.as_str()),
            Some("project:main")
        );
    }

    #[test]
    fn new_bullet_without_owner_is_visible_but_separate() {
        // 人在「经验与踩坑」里新写一条：没有 id，但它属于该分组，可被当成新记忆导入。
        let text = "## 经验与踩坑\n\n- 查天气先看用户常住地\n";
        let parsed = parse_memory_note(text);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].id.is_empty());
        assert_eq!(parsed[0].kind, "lesson");
        // 「关于你」仍是只读段，不能被导成 env 事实。
        let ro = parse_memory_note("## 关于你（只读）\n\n- 喜欢安静\n");
        assert!(ro.is_empty());
    }

    #[test]
    fn daily_entry_records_state_tasks_and_deliverable() {
        let tasks = vec![
            ("取证".to_string(), "done".to_string(), 1),
            ("成稿".to_string(), "failed".to_string(), 2),
        ];
        let d = TurnDigest {
            run_id: "r_1",
            input: "整理一份赛道简报\n第二行细节不该进日志标题",
            summary: "两件事：先取证，再成稿。注意别用感叹号。",
            tasks: &tasks,
            rejections: 1,
            duration_ms: 42_300,
            cancelled: false,
            deliverable: Some("deliverables/r_1.md"),
        };
        let e = render_daily_entry(&d, 1_000_000_000_000);
        assert!(e.contains("09:46"), "北京时间：{e}");
        assert!(
            e.contains("## 09:46 · 整理一份赛道简报"),
            "输入只取第一行：{e}"
        );
        assert!(!e.contains("第二行细节"), "日志标题不该被整段需求淹没");
        assert!(e.contains("2 个任务（完成 1 / 失败 1）"));
        assert!(e.contains("打回 1 次"));
        assert!(e.contains("成稿（failed，2 次）"));
        assert!(e.contains("`deliverables/r_1.md`"));
        assert!(e.contains("run：`r_1`"));
    }

    #[test]
    fn daily_append_keeps_earlier_rounds() {
        let dir = std::env::temp_dir().join(format!(
            "tb-vault-daily-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let tasks = Vec::new();
        let d1 = TurnDigest {
            run_id: "r_1",
            input: "第一轮",
            summary: "做完第一件事",
            tasks: &tasks,
            rejections: 0,
            duration_ms: 1000,
            cancelled: false,
            deliverable: None,
        };
        let d2 = TurnDigest {
            run_id: "r_2",
            input: "第二轮",
            summary: "做完第二件事",
            tasks: &tasks,
            rejections: 0,
            duration_ms: 2000,
            cancelled: false,
            deliverable: None,
        };
        let at = 1_000_000_000_000;
        let p1 = append_daily(&dir, at, &render_daily_entry(&d1, at)).unwrap();
        let p2 = append_daily(&dir, at + 60_000, &render_daily_entry(&d2, at + 60_000)).unwrap();
        assert_eq!(p1, p2, "同一天必须追加到同一个文件");
        let text = std::fs::read_to_string(&p2).unwrap();
        assert!(text.starts_with("---\ndate: 2001-09-09"));
        assert!(
            text.contains("第一轮") && text.contains("第二轮"),
            "前一轮不许被覆盖：{text}"
        );
        assert_eq!(
            text.matches("# 2001-09-09 · 今日日志").count(),
            1,
            "文件头只能有一份"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_lists_each_round_and_deliverables() {
        let turns = vec![
            ArchiveTurn {
                at: 1_000_000_000_000,
                input: "第一轮：定选题",
                summary: "选题定了三个",
                run_id: "r_1",
                deliverable: Some("deliverables/a.md"),
            },
            ArchiveTurn {
                at: 1_000_000_100_000,
                input: "第二轮：成稿",
                summary: "稿子落在 out.md",
                run_id: "r_2",
                deliverable: Some("deliverables/a.md"),
            },
        ];
        let s = render_archive("ses_test_1", "赛道简报", &turns, 1_000_100_000_000);
        assert!(s.contains("project: 赛道简报"));
        assert!(s.contains("session: ses_test_1"), "归档要能认领自己的会话");
        assert!(s.contains("轮数：2"));
        assert!(s.contains("**第 1 轮**") && s.contains("**第 2 轮**"));
        assert!(s.contains("第一轮：定选题"));
        assert_eq!(
            s.matches("deliverables/a.md").count(),
            1,
            "同一份交付不该列两次"
        );
        assert!(s.contains("不当作第二份状态存储"));
    }

    #[test]
    fn skill_note_round_trips_through_parse() {
        let note = render_skill_note(
            "mem_s1",
            "成稿五步",
            "1. 先列提纲\n2. 再补来源",
            1_000_000_000_000,
        );
        assert!(note.contains("skill_id: mem_s1"));
        assert!(note.contains("可编辑"));
        let (id, title, body) = parse_skill_note(&note).expect("导出的文件必须能导回");
        assert_eq!(id, "mem_s1");
        assert_eq!(title, "成稿五步");
        assert_eq!(body, "1. 先列提纲\n2. 再补来源");
    }

    #[test]
    fn skill_note_without_id_is_skipped() {
        // 人在技能目录里写了自己的笔记：没有 skill_id，就不该被当成技能导回
        assert!(parse_skill_note("# 随手写的\n\n想到哪写到哪").is_none());
        assert!(parse_skill_note("---\ntitle: x\n---\n# y\n正文").is_none());
    }

    #[test]
    fn sanitize_name_drops_path_characters() {
        assert_eq!(sanitize_name("成稿/五步:实战"), "成稿 五步 实战");
        assert_eq!(sanitize_name("   "), "未命名");
        let long = "很".repeat(80);
        assert_eq!(sanitize_name(&long).chars().count(), 60);
    }
}
