//! 常见格式的确定性校验与修复。
//!
//! 小模型能把内容写进文件，但经常不守"正好 N 条 / 每行一条 / JSON 数组每项是字符串"。
//! 这类要求是**可判定**的，不该再交给软评审猜：
//!  - 行数多了 → 裁掉多余行；
//!  - 一行里塞了多条 → 按编号/分号/句号拆开；
//!  - JSON 里放了对象 → 取对象里的文字字段转成字符串。
//!
//! 只有一种情况修不了：内容本身不够 N 条。那就如实判失败，让任务回炉，
//! 绝不靠补一句"待补充"凑数 —— 凑出来的条目不是用户要的内容。

use regex::Regex;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct FormatSpec {
    /// 正好几条内容行。`None` = 没提条数。
    pub exact_lines: Option<usize>,
    /// 要求每条以 `-` 开头（Markdown 列表）。
    pub dash_lines: bool,
    /// JSON 数组里每项必须是字符串。
    pub json_array_strings: bool,
}

impl FormatSpec {
    pub fn is_empty(&self) -> bool {
        self.exact_lines.is_none() && !self.dash_lines && !self.json_array_strings
    }
}

/// 从任务文字里读格式要求。只认常见、明确的说法，不猜。
pub fn detect(text: &str) -> FormatSpec {
    FormatSpec {
        exact_lines: exact_line_count(text),
        dash_lines: wants_dash_lines(text),
        json_array_strings: wants_json_array_strings(text),
    }
}

fn wants_dash_lines(text: &str) -> bool {
    // "每条一行，用 - 开头" / "以 '-' 开头"
    Regex::new(r"(?:用|以)\s*[\-*]\s*开头")
        .map(|re| re.is_match(text))
        .unwrap_or(false)
}

fn exact_line_count(text: &str) -> Option<usize> {
    let re = Regex::new(r"正好\s*(\d+|[一二三四五六七八九十两])\s*(?:个)?(?:要点|条|项)").ok()?;
    if let Some(c) = re.captures(text) {
        return parse_count(&c[1]);
    }
    // "三条待办（每条一行）" / "3 条待办"
    let re2 = Regex::new(r"(\d+|[一二三四五六七八九十两])\s*条(?:待办|事项|要点)").ok()?;
    if let Some(n) = re2.captures(text).and_then(|c| parse_count(&c[1])) {
        return Some(n);
    }
    // "内容写三行：A、B、C" / "分成 3 行" / "每行一条，共五行"
    // 只认“写/分/列/共”这类限定词 + “行”，避免把“写三行代码”之外的
    // 泛泛提到行数的地方当成硬性格式要求。
    //
    // 代码/脚本/命令类任务一律跳过：那类文本的行数是代码结构，裁到 N 行
    // 等于把文件改坏——宁可不管，也不能动刀。
    let codeish = ["代码", "脚本", "命令", "json", "JSON", "程序", "函数"]
        .iter()
        .any(|k| text.contains(k));
    if codeish {
        return None;
    }
    let re3 = Regex::new(
        r"(?:写|分成|分|列|共|一共|正好)\s*(\d+|[一二三四五六七八九十两])\s*行",
    )
    .ok()?;
    if let Some(n) = re3.captures(text).and_then(|c| parse_count(&c[1])) {
        return Some(n);
    }
    let re4 = Regex::new(r"(\d+|[一二三四五六七八九十两])\s*行(?:文字|文本|内容)").ok()?;
    re4.captures(text).and_then(|c| parse_count(&c[1]))
}

fn parse_count(s: &str) -> Option<usize> {
    if let Ok(n) = s.parse::<usize>() {
        return (1..=20).contains(&n).then_some(n);
    }
    let n = match s {
        "一" => 1,
        "两" | "二" => 2,
        "三" => 3,
        "四" => 4,
        "五" => 5,
        "六" => 6,
        "七" => 7,
        "八" => 8,
        "九" => 9,
        "十" => 10,
        _ => return None,
    };
    Some(n)
}

fn wants_json_array_strings(text: &str) -> bool {
    let t = text.to_lowercase();
    let json = t.contains("json");
    let array = t.contains("数组") || t.contains("array");
    let strings = t.contains("字符串") || t.contains("string");
    json && array && strings
}

/// 修复结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Repair {
    /// 格式本来就对，不用动。
    Ok,
    /// 修好了，返回新内容。
    Fixed(String),
    /// 修不了：内容本身不够，或根本不是要求的形状。
    Impossible(String),
}

/// 按格式要求修一份文本文件（Markdown / 纯文本）。
pub fn repair_text(text: &str, spec: &FormatSpec) -> Repair {
    let Some(n) = spec.exact_lines else {
        return Repair::Ok;
    };

    // 真机 S5：模型把 JSON 数组写进了 index.md，把 Markdown 待办写进了
    // data.json。文件后缀和内容反了，但内容本身是对的 —— 按目标格式重排，
    // 不要因为"放错壳"把三条真实待办判死。
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(text.trim()) {
        if !arr.is_empty() && arr.iter().all(Value::is_string) && arr.len() == n {
            let points: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            return Repair::Fixed(render(&[], &points));
        }
    }

    let raw_lines: Vec<&str> = text.lines().collect();
    let headings: Vec<&str> = raw_lines
        .iter()
        .copied()
        .filter(|l| is_heading(l))
        .collect();
    let mut points: Vec<String> = raw_lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !is_heading(l))
        .map(|l| strip_bullet(l))
        .filter(|l| !l.is_empty())
        .collect();

    if points.len() == n {
        if spec.dash_lines {
            let all_dash = raw_lines
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !is_heading(l))
                .all(|l| l.starts_with("- "));
            if !all_dash {
                return Repair::Fixed(render(&headings, &points));
            }
        }
        return Repair::Ok;
    }
    if points.len() > n {
        points.truncate(n);
        return Repair::Fixed(render(&headings, &points));
    }

    // 一行里塞了多条：先按编号/项目符号拆，再按分号/顿号，再按句号。
    if points.len() == 1 {
        let one = &points[0];
        for splitter in [
            split_numbered,
            split_by_semicolon,
            split_by_enumeration,
            split_by_period,
        ] {
            let parts = splitter(one);
            if parts.len() == n {
                points = parts;
                break;
            }
        }
    }

    if points.len() == n {
        return Repair::Fixed(render(&headings, &points));
    }
    Repair::Impossible(format!(
        "要求正好 {n} 条内容行，文件里只有 {} 条（拆分后仍不够，不能在内容上凑数）",
        points.len()
    ))
}

/// 小模型常把**内部指令的 JSON 回显**照抄进最终答复：开头一段
/// ```` ```json {"hint": "...","question":"..."} ``` ````，后面才跟着人话。
/// 这段 schema 是给分解器/意图层用的，用户不该看到。这里只剥**开头**的块，
/// 且必须解析成对象并带内部键才动手 —— 正文里正常的代码块/JSON 一律不碰。
pub fn strip_prompt_echo(text: &str) -> String {
    let mut rest = text.trim_start();
    let mut stripped = false;
    while let Some(tail) = leading_internal_json(rest) {
        stripped = true;
        rest = tail.trim_start_matches(['\n', '\r', ' ', '\u{feff}']).trim_start();
    }
    if !stripped {
        return text.to_string();
    }
    let rest = rest.trim();
    if rest.is_empty() {
        // 整条答复只有内部结构：宁可说清“模型没给正文”，也不把 schema 贴给用户。
        return "（这一轮模型只回了内部结构，没有正文。重发一次通常就好了。）".to_string();
    }
    rest.to_string()
}

/// 认出开头一段“内部 JSON”，命中就返回它后面的剩余文本。
fn leading_internal_json(text: &str) -> Option<&str> {
    // 围栏块：```json … ``` 或 ``` … ```
    if let Some(after) = text.strip_prefix("```") {
        // 允许 ``` 后面跟语言名（json / JSON），再换行
        let (lang, body_start) = match after.find('\n') {
            Some(i) => (&after[..i], &after[i + 1..]),
            None => return None,
        };
        if !lang.trim().is_empty() && !lang.trim().eq_ignore_ascii_case("json") {
            return None;
        }
        let end = body_start.find("```")?;
        let body = &body_start[..end];
        let tail = &body_start[end + 3..];
        return is_internal_payload(body.trim()).then_some(tail);
    }
    // 裸对象：`{"hint": ...}` 直接顶在开头
    if text.starts_with('{') {
        let (body, tail) = balanced_object(text)?;
        return is_internal_payload(body).then_some(tail);
    }
    None
}

/// 从开头切出第一个括号配平的 `{...}`，容忍字符串里的花括号与转义。
fn balanced_object(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for (i, b) in bytes.iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if *b == b'\\' {
                escaped = true;
            } else if *b == b'"' {
                in_str = false;
            }
            continue;
        }
        match *b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&text[..=i], &text[i + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

/// 这段 JSON 是不是“内部指令”而不是给用户看的正文。
/// 判据是键名属于我们自己的 schema；页面上的普通 `{"name":"值"}` 不会误伤。
fn is_internal_payload(body: &str) -> bool {
    const INTERNAL_KEYS: &[&str] = &[
        "hint",
        "question",
        "tasks",
        "verdict",
        "acceptance",
        "rationale",
        "deps",
        "plan",
        "goal",
        "summary",
        "remember",
    ];
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    map.keys()
        .any(|k| INTERNAL_KEYS.contains(&k.as_str()))
}

/// 聊天里的“可读性修整”：模型经常把 5 条新闻写成 `1）… 2）… 3）…` 一整段，
/// 前端是 `pre-wrap`，不插换行就真的挤成一坨。这里只做**换行**，不改字：
/// 连续编号 ≥3、从 1 或 2 开始、逐个递增时，拆成 `1. …` 的独立行。
pub fn readable_markdown(text: &str) -> String {
    if text.trim().is_empty() || text.contains("```") {
        return text.to_string();
    }
    // 已经是一条一行，就别再动；只处理“整段塞在一起”的情况。
    let list_lines = text
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("- ")
                || t.starts_with("* ")
                || Regex::new(r"^\d{1,2}[.、)）]\s")
                    .map(|re| re.is_match(t))
                    .unwrap_or(false)
        })
        .count();
    if list_lines >= 3 {
        return text.to_string();
    }

    // `1）` / `1)` / `1、` 不需要空格；`1.` 必须跟空格，避免把 `1.5` 当成编号。
    // 用 `\b` 而不是 lookbehind：Rust 的 regex 不支持零宽断言。
    let paren = Regex::new(r"\b([1-9]\d?)\s*[）)、]\s*").ok();
    let dot = Regex::new(r"\b([1-9]\d?)[.]\s+").ok();
    let re = paren.unwrap_or_else(|| Regex::new(r"$^").expect("空正则"));
    let mut caps: Vec<(usize, usize, u32)> = re
        .captures_iter(text)
        .filter_map(|c| {
            let m = c.get(0)?;
            let n = c.get(1)?.as_str().parse::<u32>().ok()?;
            Some((m.start(), m.end(), n))
        })
        .collect();
    if caps.len() < 3 {
        if let Some(d) = dot {
            caps = d
                .captures_iter(text)
                .filter_map(|c| {
                    let m = c.get(0)?;
                    let n = c.get(1)?.as_str().parse::<u32>().ok()?;
                    Some((m.start(), m.end(), n))
                })
                .collect();
        }
    }
    if caps.len() < 3 {
        return text.to_string();
    }
    // 编号必须是 1、2、3… 这种真序列；`1）` 后接 `3）` 的目录号不拆。
    let start = caps[0].2;
    if start > 2 || caps.windows(2).any(|w| w[1].2 != w[0].2 + 1) {
        return text.to_string();
    }

    let intro = text[..caps[0].0].trim_end();
    let mut out = String::new();
    if !intro.is_empty() {
        out.push_str(intro);
        out.push_str("\n\n");
    }
    for (i, (_s, e, n)) in caps.iter().enumerate() {
        let end = caps.get(i + 1).map(|c| c.0).unwrap_or(text.len());
        let body = text[*e..end].trim();
        if body.is_empty() {
            continue;
        }
        out.push_str(&format!("{n}. {body}\n\n"));
    }
    out.trim_end().to_string()
}

fn render(headings: &[&str], points: &[String]) -> String {
    let mut out = String::new();
    for h in headings {
        out.push_str(h.trim());
        out.push_str("\n\n");
    }
    for p in points {
        out.push_str("- ");
        out.push_str(p.trim());
        out.push('\n');
    }
    out
}

fn is_heading(line: &str) -> bool {
    let t = line.trim();
    if t.starts_with('#') {
        return true;
    }
    // "本地小模型的优势：" 是标题，不是要点。真机 S4 把它算成第 1 条，
    // 结果 3 条里有一条是标题，真正的第 3 个要点被裁掉了。
    let looks_title = (t.ends_with('：') || t.ends_with(':'))
        && !t.starts_with('-')
        && !t.starts_with('*')
        && t.chars().count() <= 24;
    looks_title
}

fn strip_bullet(line: &str) -> String {
    let re = Regex::new(r"^(?:[-*+]|\d+[.、)]|①|②|③|④|⑤)\s*").expect("列表正则写错了");
    re.replace(line, "").to_string()
}

fn split_numbered(s: &str) -> Vec<String> {
    let re = Regex::new(r"(?:^|\s)(?:\d+[.、)]|①|②|③|④|⑤)\s*").expect("编号正则写错了");
    let joined = format!(" {s}");
    re.split(&joined)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

fn split_by_semicolon(s: &str) -> Vec<String> {
    s.split(['；', ';'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

fn split_by_period(s: &str) -> Vec<String> {
    s.split(['。', '．'])
        .map(str::trim)
        .map(|p| p.trim_end_matches(['.', '．']).trim())
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// "买牛奶、写周报、修登录 bug" —— 中文顿号当分隔符。
/// 只在拆分结果正好等于要求的条数时才会被采用，所以“张三、李四”这种
/// 两项并列不会把三条的要求糊弄过去。
fn split_by_enumeration(s: &str) -> Vec<String> {
    s.split(['、', '，'])
        .map(str::trim)
        .map(|p| p.trim_end_matches(['。', '．', '.']).trim())
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// 按"JSON 数组每项是字符串"的要求修 JSON。
pub fn repair_json(text: &str, spec: &FormatSpec) -> Repair {
    if !spec.json_array_strings {
        return Repair::Ok;
    }
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return Repair::Impossible("文件不是合法 JSON，无法按数组要求修".into());
    };
    // 真机 S5：要求"JSON 数组"，模型写成 {"todo":["甲","乙","丙"]}。
    // 只有一个数组字段的包装对象，拆掉包装就是用户要的数组。
    let mut changed = false;
    let items = match v {
        Value::Array(a) => a,
        Value::Object(map) => {
            let mut arrays = map.into_iter().filter_map(|(_, v)| match v {
                Value::Array(a) => Some(a),
                _ => None,
            });
            match (arrays.next(), arrays.next()) {
                (Some(a), None) => {
                    changed = true;
                    a
                }
                _ => return Repair::Impossible("文件不是 JSON 数组".into()),
            }
        }
        _ => return Repair::Impossible("文件不是 JSON 数组".into()),
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let s = match item {
            Value::String(s) => {
                if s.trim().is_empty() {
                    changed = true;
                    continue;
                }
                s
            }
            Value::Object(map) => {
                changed = true;
                let preferred = ["task", "title", "text", "content", "item", "name"]
                    .iter()
                    .find_map(|k| map.get(*k).and_then(|v| v.as_str()))
                    .map(str::to_string);
                match preferred {
                    Some(s) => s,
                    None => match map.values().find(|v| v.is_string()) {
                        Some(Value::String(s)) => s.clone(),
                        _ => {
                            return Repair::Impossible(
                                "JSON 数组里有对象找不到可用的文字字段".into(),
                            )
                        }
                    },
                }
            }
            Value::Number(n) => {
                changed = true;
                n.to_string()
            }
            Value::Bool(b) => {
                changed = true;
                b.to_string()
            }
            Value::Null => {
                changed = true;
                continue;
            }
            Value::Array(_) => {
                return Repair::Impossible("JSON 数组里还有嵌套数组，形状不符合要求".into())
            }
        };
        out.push(Value::String(s));
    }

    if out.is_empty() {
        return Repair::Impossible("JSON 数组是空的".into());
    }
    if spec.exact_lines.is_some_and(|n| out.len() != n) {
        return Repair::Impossible(format!(
            "要求正好 {} 项，JSON 数组里有 {} 项",
            spec.exact_lines.unwrap_or(0),
            out.len()
        ));
    }
    if !changed {
        return Repair::Ok;
    }
    match serde_json::to_string_pretty(&Value::Array(out)) {
        Ok(s) => Repair::Fixed(format!("{s}\n")),
        Err(e) => Repair::Impossible(format!("JSON 重写失败：{e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(lines: Option<usize>) -> FormatSpec {
        FormatSpec {
            exact_lines: lines,
            dash_lines: false,
            json_array_strings: false,
        }
    }

    #[test]
    fn inline_numbered_news_is_broken_into_lines() {
        let t = "深圳近期新闻主要围绕： 1）政务与城市更新：罗湖“一馆一中心”启用。 2）辟谣与政策：深圳有望推行12年义务教育不实。 3）交通与运营：地铁13号线开通。 4）气象与应急：暴雨红色预警。 5）产业与会展：跨境电商博览会锁定九月黄金档。 以上日期以搜索结果原文为准。";
        let out = readable_markdown(t);
        assert!(out.starts_with("深圳近期新闻主要围绕：\n\n"), "{out}");
        for n in 1..=5 {
            assert!(
                out.contains(&format!("\n{n}. ")),
                "第 {n} 条没有独立成行：{out}"
            );
        }
        // 只加换行，内容一个不少
        for word in ["罗湖", "12年义务教育", "13号线", "暴雨红色预警", "跨境电商"]
        {
            assert!(out.contains(word), "丢了 {word}：{out}");
        }
        assert!(
            out.trim_end().ends_with("以上日期以搜索结果原文为准。"),
            "{out}"
        );
    }

    #[test]
    fn already_listed_text_is_left_alone() {
        let t = "1. 甲\n2. 乙\n3. 丙\n";
        assert_eq!(readable_markdown(t), t);
    }

    #[test]
    fn leading_internal_json_echo_is_stripped() {
        // 真机：E2B 把提示里的 schema 照抄进了答复
        let t = "```json\n{\n \"hint\": \"确认约束 + 主动推进\",\n \"question\": \"你想先看表前缀坑，还是别的？\"\n}\n```\n\n收到——我会严格遵守：只谈本项目的事。\n\n你想先看表前缀坑，还是别的？";
        let out = strip_prompt_echo(t);
        assert!(out.starts_with("收到——"), "{out}");
        assert!(!out.contains("hint"), "{out}");
        assert!(out.contains("你想先看表前缀坑"), "{out}");
    }

    #[test]
    fn bare_internal_json_at_start_is_stripped() {
        let t = "{\"tasks\":[{\"goal\":\"查天气\"}]}\n天气晴。";
        assert_eq!(strip_prompt_echo(t), "天气晴。");
    }

    #[test]
    fn user_visible_json_and_code_are_not_touched() {
        // 正文里的普通 JSON / 非 json 代码块不是内部 schema，不能剥
        let api = "```json\n{\"name\":\"张三\",\"age\":30}\n```\n以上是接口示例。";
        assert_eq!(strip_prompt_echo(api), api);
        let py = "```python\nprint('hi')\n```\n跑一下就行。";
        assert_eq!(strip_prompt_echo(py), py);
        let plain = "{\"name\":\"张三\"}";
        assert_eq!(strip_prompt_echo(plain), plain);
    }

    #[test]
    fn only_internal_json_gets_a_honest_note() {
        let t = "```json\n{\"question\":\"你想先看哪一个？\"}\n```";
        let out = strip_prompt_echo(t);
        assert!(out.contains("没有正文"), "{out}");
        assert!(!out.contains("question"), "{out}");
    }

    #[test]
    fn decimals_and_code_are_not_treated_as_numbering() {
        assert_eq!(
            readable_markdown("涨幅 1.5 倍，回撤 2.5 倍。"),
            "涨幅 1.5 倍，回撤 2.5 倍。"
        );
        let code = "```\n1）甲\n2）乙\n3）丙\n```";
        assert_eq!(readable_markdown(code), code);
    }

    #[test]
    fn detects_chinese_and_arabic_counts() {
        assert_eq!(
            detect("要求正好 3 个要点、每个要点一行").exact_lines,
            Some(3)
        );
        assert_eq!(detect("正好三条待办，每条一行").exact_lines, Some(3));
        assert_eq!(
            detect("JSON 数组存同样三条待办（每项一个字符串）").json_array_strings,
            true
        );
        assert!(detect("随便写点东西").is_empty());
        assert!(detect("三条待办，每条一行，用 - 开头").dash_lines);
    }

    #[test]
    fn three_lines_wording_counts_as_requirement() {
        // 真机：用户说“内容写三行：买牛奶、写周报、修登录 bug”，
        // 只写成一行的“买牛奶、写周报、修登录 bug”，验收还是放过了
        assert_eq!(
            detect("在工作区新建 todo.txt，内容写三行：买牛奶、写周报、修登录 bug。").exact_lines,
            Some(3)
        );
        assert_eq!(detect("分成 4 行").exact_lines, Some(4));
        // 代码类任务的行数不是内容条数，不能裁
        assert_eq!(detect("写三行代码到 demo.py").exact_lines, None);
        assert_eq!(detect("脚本写五行，每行一个命令").exact_lines, None);
    }

    #[test]
    fn comma_speech_one_liner_is_split_into_three_lines() {
        let t = "买牛奶、写周报、修登录 bug。";
        match repair_text(t, &detect("内容写三行：买牛奶、写周报、修登录 bug。")) {
            Repair::Fixed(s) => {
                let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
                assert_eq!(lines.len(), 3, "{s}");
                for w in ["买牛奶", "写周报", "修登录 bug"] {
                    assert!(s.contains(w), "丢了 {w}：{s}");
                }
            }
            other => panic!("应拆成三行，实际 {other:?}"),
        }
    }

    #[test]
    fn commas_that_do_not_match_count_are_left_alone() {
        // 两项并列遇上“三行”要求 → 不能硬凑，如实判不可能
        let t = "张三、李四";
        match repair_text(t, &spec(Some(3))) {
            Repair::Impossible(_) => {}
            Repair::Ok => panic!("两项不能算三条"),
            Repair::Fixed(s) => panic!("不许凑数：{s}"),
        }
    }

    #[test]
    fn dash_requirement_adds_bullets() {
        // 真机 S5：内容三条都对，就是没写 "- "，被外部检查判 0 条
        let t = "买牛奶\n写周报\n修登录 bug\n";
        match repair_text(t, &detect("三条待办，每条一行，用 - 开头")) {
            Repair::Fixed(s) => {
                assert_eq!(s.lines().filter(|l| l.starts_with("- ")).count(), 3);
            }
            other => panic!("应补上列表符号，实际 {other:?}"),
        }
    }

    #[test]
    fn three_points_in_one_line_are_split() {
        let t = "1. 隐私好 2. 成本低 3. 可定制";
        match repair_text(t, &spec(Some(3))) {
            Repair::Fixed(s) => {
                assert_eq!(s.lines().count(), 3);
                assert!(s.contains("- 隐私好"));
                assert!(s.contains("- 可定制"));
            }
            other => panic!("应能拆成三行，实际 {other:?}"),
        }
    }

    #[test]
    fn title_line_is_not_counted_as_a_point() {
        // 真机 S4：第一行"本地小模型Agent的优势："被当成第 1 条，
        // 真正的第 3 个要点被裁掉。
        let t = "本地小模型Agent的优势：\n\n- 隐私：本地运行。\n- 成本：没有 API 费用。\n- 性能：受硬件限制。\n";
        assert_eq!(repair_text(t, &spec(Some(3))), Repair::Ok);
    }

    #[test]
    fn extra_lines_are_trimmed_and_heading_kept() {
        let t = "# 简报\n\n- A\n- B\n- C\n- D\n";
        match repair_text(t, &spec(Some(3))) {
            Repair::Fixed(s) => {
                assert!(s.contains("# 简报"));
                assert!(!s.contains("- D"));
            }
            other => panic!("应裁到三条，实际 {other:?}"),
        }
    }

    #[test]
    fn not_enough_points_is_reported_not_padded() {
        match repair_text("只有一条", &spec(Some(3))) {
            Repair::Impossible(e) => assert!(e.contains("只有 1 条"), "{e}"),
            other => panic!("应判修不了，实际 {other:?}"),
        }
    }

    #[test]
    fn json_objects_become_strings() {
        let t = r#"[{"id":1,"task":"甲"},{"id":2,"task":"乙"},{"id":3,"task":"丙"}]"#;
        let sp = FormatSpec {
            exact_lines: Some(3),
            dash_lines: false,
            json_array_strings: true,
        };
        match repair_json(t, &sp) {
            Repair::Fixed(s) => {
                let v: Value = serde_json::from_str(&s).unwrap();
                assert_eq!(v.as_array().unwrap().len(), 3);
                assert!(v.as_array().unwrap().iter().all(Value::is_string));
                assert!(s.contains("甲"));
            }
            other => panic!("应转成字符串数组，实际 {other:?}"),
        }
    }

    #[test]
    fn json_array_in_markdown_is_rendered_as_lines() {
        // S5 真机：index.md 被写成了 JSON 数组；内容是对的，壳放错了
        let t = r#"["待办一","待办二","待办三"]"#;
        match repair_text(t, &spec(Some(3))) {
            Repair::Fixed(s) => {
                assert!(s.contains("- 待办一"));
                assert_eq!(s.lines().count(), 3);
            }
            other => panic!("应转成三条 Markdown，实际 {other:?}"),
        }
    }

    #[test]
    fn json_wrapper_object_is_unwrapped() {
        // 真机 S5：要数组，模型写成 {"todo":["甲","乙","丙"]}
        let t = r#"{"todo":["甲","乙","丙"]}"#;
        let sp = FormatSpec {
            exact_lines: Some(3),
            dash_lines: false,
            json_array_strings: true,
        };
        match repair_json(t, &sp) {
            Repair::Fixed(s) => assert!(s.trim_start().starts_with('['), "{s}"),
            other => panic!("应拆掉包装，实际 {other:?}"),
        }
    }

    #[test]
    fn json_with_wrong_count_is_not_faked() {
        let sp = FormatSpec {
            exact_lines: Some(3),
            dash_lines: false,
            json_array_strings: true,
        };
        match repair_json(r#"["甲","乙"]"#, &sp) {
            Repair::Impossible(e) => assert!(e.contains("2 项"), "{e}"),
            other => panic!("应判数量不符，实际 {other:?}"),
        }
    }
}
