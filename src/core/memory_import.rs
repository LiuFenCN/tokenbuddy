//! 把别的 agent 工具写下的记忆档案搬进 TokenBuddy 的长期记忆。
//!
//! 这些工具（WorkBuddy / CodeBuddy 系）把"关于用户"的档案写成一坨 markdown：
//! 四段小标题 + 大段长句。直接塞进记忆表等于塞进去一块砖 —— 召回时按条命中，
//! 一条 2000 字的事实永远只能"整块"命中。所以这里做三件事：
//!
//! 1. **切**：按 `## / **xxx**` 分节，节内按句号/分号拆句，再往 200 字一包里装；
//! 2. **滤**：丢掉工具自己的思考残渣（"I'll make incremental edits…"）、
//!    目录行、纯符号行；
//! 3. **去重**：交给 `Store::put_fact` —— 它按 kind + scope 判重，
//!    重复只刷新鲜度，返回 `duplicated`。所以同一份档案点两次「导入」不会翻倍。
//!
//! 只读源文件，不写回、不改源。用户删源文件也影响不到已经导入的条目。

use std::path::{Path, PathBuf};

use crate::store::{Store, StoreError};

/// 一条记忆的上限。和 `persona::MAX_MEMORY` 对齐：注入提示词时按条拼，
/// 一条 200 字已经是"够用但不会淹掉别的事实"的上限。
pub const MAX_ENTRY: usize = 200;

/// 比这短的不算事实。剩下的多是"是""否""OK"这类碎片。
/// 6 字是下限：短列表项（"修复了图表窗口"）要留得住，而"是的。""没有。"留不住。
const MIN_ENTRY: usize = 6;

/// 一个可导入的记忆源。
#[derive(Debug, Clone)]
pub struct ImportSource {
    /// 给人看的名字，比如「WorkBuddy 用户档案」。
    pub label: &'static str,
    /// 来自哪个工具，用于界面上分组。
    pub tool: &'static str,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct ImportCount {
    /// 解析出的候选条数。
    pub scanned: usize,
    pub added: usize,
    pub skipped: usize,
    /// 其中被判成"偏好"（约束行为）的条数。
    pub prefs: usize,
}

fn home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// 扫一遍已知的记忆源。**只认固定的几个位置**，不做全盘搜索 ——
/// 记忆档案的文件名各家用得五花八门，全盘搜出来的噪音比档案本身多。
pub fn candidates() -> Vec<ImportSource> {
    let Some(home) = home() else {
        return Vec::new();
    };
    let mut out = Vec::new();

    // WorkBuddy：memory/ 与 memery/（后者是它自己的拼写）各有一份按 uid 命名的档案。
    for (dir, suffix, label) in [
        ("memory", "_memory.md", "WorkBuddy 记忆档案"),
        ("memery", "_memery.md", "WorkBuddy 记忆快照"),
    ] {
        let d = home.join(".workbuddy").join(dir);
        if let Ok(rd) = std::fs::read_dir(&d) {
            let mut found: Vec<PathBuf> = rd
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.ends_with(suffix))
                        .unwrap_or(false)
                })
                .collect();
            found.sort();
            for path in found {
                out.push(ImportSource {
                    label,
                    tool: "workbuddy",
                    path,
                });
            }
        }
    }

    // WorkBuddy 的"个人档案"目录：user-<uid>-personal/MEMORY.md。
    let wb = home.join(".workbuddy");
    if let Ok(rd) = std::fs::read_dir(&wb) {
        for e in rd.filter_map(|e| e.ok()) {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("user-") && name.ends_with("-personal") {
                let p = e.path().join("MEMORY.md");
                if p.is_file() {
                    out.push(ImportSource {
                        label: "WorkBuddy 个人档案",
                        tool: "workbuddy",
                        path: p,
                    });
                }
            }
        }
    }

    // 各家共用的 AGENTS.md / CLAUDE.md：只当它出现在自己的目录里才算记忆源，
    // 项目里的 AGENTS.md 是代码规范，不是关于用户的事实。
    for (dir, label, tool) in [
        (".claude", "Claude Code 全局说明", "claude"),
        (".codex", "Codex 全局说明", "codex"),
        (".config/opencode", "OpenCode 全局说明", "opencode"),
    ] {
        let p = home.join(dir).join("AGENTS.md");
        if p.is_file() {
            out.push(ImportSource {
                label,
                tool,
                path: p,
            });
        }
        let p2 = home.join(dir).join("CLAUDE.md");
        if p2.is_file() {
            out.push(ImportSource {
                label,
                tool,
                path: p2,
            });
        }
    }

    out
}

/// 一条解析结果。
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub kind: &'static str,
    pub text: String,
}

/// 小标题 → 记忆分类。只往 `env` / `project` / `preference` 里落，因为
/// `put_fact` 只收这三类。偏好看正文里有没有约束性说法，不看它落在哪一节：
/// 档案里"不要 Docker""优先用 Feishu"这类句子散落在背景和动态两段，
/// 按小标题分会把它们主当成环境事实 —— 那样注入时就和路径混成一堆，
/// 该守的规矩反而排在后面。
fn kind_of(section: &str, text: &str) -> &'static str {
    if is_preference(text) {
        return "preference";
    }
    // 不再按小标题"偏好"整节塞进偏好桶：档案里那一节叫「偏好与环境」，
    // 节里躺着的是盘符、mod 路径、任务名 —— 整节归偏好，长期记忆就变成
    // 一堆标着"偏好"的环境笔记。分类只看这一句自己怎么说。
    for key in ["当前关注", "近期", "项目", "正在做", "进行中"] {
        if section.contains(key) {
            return "project";
        }
    }
    "env"
}

/// 这句话是在说"我应该怎么做事"，还是"这地方在哪"。
///
/// 判据故意窄，而且先排除路径。上一版只认"优先"两个字，结果
/// 「Vibe Coding 资源（前端优先从这找）」这种资源清单被当成偏好 ——
/// 一段话里带个盘符、反引号、URL、环境变量，它就是在讲环境，不管用了什么词。
fn is_preference(text: &str) -> bool {
    const ENV_MARKERS: [&str; 6] = [":\\", "://", "%APPDATA%", "%USERPROFILE%", "`", "/Users/"];
    if ENV_MARKERS.iter().any(|m| text.contains(m)) {
        return false;
    }
    const MARKS: [&str; 11] = [
        "偏好", "反感", "排斥", "拒绝", "不喜欢", "不要用", "严禁", "讨厌", "不装", "只用",
        "不可擅改",
    ];
    MARKS.iter().any(|m| text.contains(m))
}

/// 工具自己的思考残渣。带这些片段的行不是关于用户的事实。
fn noise(line: &str) -> bool {
    const MARKS: [&str; 8] = [
        "I'll make",
        "Let me analyze",
        "Confirms existing",
        "No major changes",
        "Here's the updated",
        "Below is the updated",
        "RAW_JSON",
        "Last updated:",
    ];
    MARKS.iter().any(|m| line.contains(m))
}

/// 把一段档案切成一条条事实。
pub fn entries(text: &str) -> Vec<Entry> {
    // 尾部那段 `<!-- RAW_JSON_START ... ` 是同一份内容的 JSON 副本，
    // 留着只会让每条事实进两遍。
    let body = match text.find("RAW_JSON_START") {
        Some(i) => &text[..i],
        None => text,
    };

    let mut out: Vec<Entry> = Vec::new();
    let mut section = String::from("概况");

    for raw in body.lines() {
        let line = raw.trim();
        if line.is_empty() || line == "---" || line.starts_with('>') || line.starts_with("<!--") {
            continue;
        }
        if noise(line) {
            continue;
        }

        // 小标题：`## 工作背景`、`**工作背景**`、`### 近期动态`。
        let heading = line
            .strip_prefix("## ")
            .or_else(|| line.strip_prefix("### "))
            .map(str::trim)
            .or_else(|| {
                let l = line.strip_prefix("**")?;
                let l = l.strip_suffix("**")?;
                (!l.contains('*')).then_some(l.trim())
            });
        if let Some(h) = heading {
            if h.chars().count() <= 24 {
                section = h.to_string();
                continue;
            }
        }
        if line.starts_with('#') {
            continue;
        }

        // 列表项：去掉 `- ` / `* ` / `1. ` / `1、`。
        let mut item = line;
        if let Some(rest) = item.strip_prefix("- ").or_else(|| item.strip_prefix("* ")) {
            item = rest;
        } else {
            let digits: String = item.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let rest = item[digits.len()..].trim_start();
                if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix('.')) {
                    item = r.trim_start();
                } else if let Some(r) = rest.strip_prefix('、') {
                    item = r;
                }
            }
        }
        if item.is_empty() {
            continue;
        }

        // 句子按 。！？； 断。分号也算断句：档案里的分号后面基本是另一件事。
        //
        // **一句一条，不再往 200 字一包里拼**。曾经拼过：省条数，但会把
        // 「资源清单」和紧跟着的「我反感 X」粘成一条，分类只能按前面那句判，
        // 结果偏好里躺着一串网址。宁可条数多点，让每条只讲一件事。
        for seg in split_sentences(item) {
            let seg = seg.trim();
            if seg.chars().count() < MIN_ENTRY {
                continue;
            }
            let text: String = seg.chars().take(MAX_ENTRY).collect();
            out.push(Entry {
                kind: kind_of(&section, &text),
                text,
            });
        }
    }

    // 一段话里同一件事被重复说（"双模式：解包/导出"这种），按文本去重一次。
    out.dedup_by(|a, b| a.text == b.text);
    out
}

/// 按中文句末标点切句，标点跟着前一句走。
fn split_sentences(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        cur.push(ch);
        if matches!(ch, '。' | '！' | '？' | '；' | '!' | '?' | ';') {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// 把一个档案文件导入长期记忆。
///
/// 走 `Store::put_fact` 而不是直接 INSERT：判重、全文索引、审计流水都在那一头，
/// 自己拼 SQL 会绕开它们。
pub fn import_file(store: &mut dyn Store, path: &Path, at: i64) -> Result<ImportCount, StoreError> {
    let text = std::fs::read_to_string(path)?;
    let es = entries(&text);
    let mut c = ImportCount {
        scanned: es.len(),
        ..Default::default()
    };
    for e in es {
        let id = format!("mem_{}", uuid::Uuid::now_v7().simple());
        let pref = e.kind == "preference";
        if store.put_fact(&id, e.kind, &e.text, false, None, at)?.duplicated {
            c.skipped += 1;
        } else {
            c.added += 1;
            if pref {
                c.prefs += 1;
            }
        }
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_by_headings_and_sentences() {
        let raw = "\
# User Memory Profile
> Version: 176

**工作背景**
用户在做 WinMaster。它是个系统维护工具；路径在 F 盘。

**近期动态**
- 修复了图表窗口问题
- 调研资源管理器替代方案
";
        let es = entries(raw);
        assert!(es.iter().all(|e| !e.text.contains("Version")));
        assert!(es.iter().any(|e| e.text.contains("WinMaster")));
        assert!(es.iter().any(|e| e.kind == "project" && e.text.contains("图表")));
        assert!(es.iter().all(|e| e.text.chars().count() <= MAX_ENTRY));
    }

    #[test]
    fn drops_raw_json_tail() {
        let raw = "**工作背景**\n用户在上海。\n<!-- RAW_JSON_START\n{\"memoryBlock\":\"dup\"}\nRAW_JSON_END -->";
        let es = entries(raw);
        assert!(!es.iter().any(|e| e.text.contains("memoryBlock")));
    }

    #[test]
    fn noise_is_skipped() {
        let raw = "I'll make incremental edits to integrate the new facts.\n\n**个人背景**\n中文用户，桌面在 F 盘。";
        let es = entries(raw);
        assert_eq!(es.len(), 1);
        assert!(es[0].text.contains("中文用户"));
    }
}
