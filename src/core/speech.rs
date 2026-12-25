//! 交付物的口播讲稿：把 markdown 转成"念出来不像在念符号"的纯文本。
//!
//! 为什么先做这一层而不是直接接语音合成：TTS 引擎念 `## 一、结论` 会念出
//! "井号井号"、念 `**重要**` 会念出星号、念表格会念出一串竖线 —— **符号噪音
//! 是任何语音引擎都修不掉的**，必须在文本层先解决。有了这层，底下接什么
//! 都行：浏览器的 speechSynthesis（现在用的，零依赖零费用）、云端 TTS、
//! 甚至人自己照着念。
//!
//! 转换原则（按优先级）：
//! 1. **信息不丢**：正文内容一个字都不删，只动符号和排版；
//! 2. **符号噪音清零**：`#`、`**`、`|`、反引号这些念出来全是废字；
//! 3. **代码块要诚实**：念代码是灾难，跳过并明确标注"这里有一段代码"，
//!    让听的人知道原文里有东西被略过了 —— 静默吞掉才是撒谎。
//!
//! 已知边界（README 诚实层）：嵌套列表拍平成顺序句子；表格转成
//! 「列名：值」的并列句，宽表（4 列以上）会显得啰嗦 —— 够用，等真有
//! 宽表交付物再细化。

/// 把交付物 markdown 转成口播讲稿（纯文本，无 markdown 语法）。
pub fn spoken_text(markdown: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_code = false;

    for raw in markdown.lines() {
        let line = raw.trim_end();

        // 围栏代码块：进入/退出，块体整体替换成一句标注
        if line.trim_start().starts_with("```") {
            if in_code {
                in_code = false;
                out.push("（这里有一段代码，讲稿里略过。）".to_string());
            } else {
                in_code = true;
            }
            continue;
        }
        if in_code {
            continue;
        }

        let t = line.trim();
        if t.is_empty() {
            continue;
        }

        // 水平线 / 引用标记 / 标题标记：先剥掉语法
        if t == "---" || t == "***" || t == "___" {
            continue;
        }
        let t = t.trim_start_matches('>').trim();
        let heading = t.starts_with('#');
        let t = t.trim_start_matches('#').trim();

        // 表格行：| a | b | → a：b（分隔行 |---|---| 直接跳过）
        if t.starts_with('|') && t.ends_with('|') {
            let cells: Vec<&str> = t.trim_matches('|').split('|').map(|c| c.trim()).collect();
            if cells.iter().all(|c| {
                c.chars()
                    .all(|ch| ch == '-' || ch == ':' || ch.is_whitespace())
                    && !c.is_empty()
            }) || cells.iter().all(|c| c.is_empty())
            {
                continue; // |---|---| 对齐行，念它毫无意义
            }
            let sentence = inline(&cells.join("，"));
            if !sentence.is_empty() {
                out.push(end_sentence(&sentence));
            }
            continue;
        }

        // 列表：`- x` / `* x` / `1. x` → 句子。有序列表保留序号信息
        // （"第几点"本身就是内容），无序列表直接句子化。
        let (ordered, body) = list_item(t);
        let body = inline(body);
        if body.is_empty() {
            continue;
        }
        let sentence = if let Some(n) = ordered {
            format!("第 {n} 点，{body}")
        } else if heading {
            format!("下面说：{body}")
        } else {
            body
        };
        out.push(end_sentence(&sentence));
    }

    out.join("\n")
}

/// 行内清理：粗体/斜体标记、行内代码反引号、链接 `[t](u)` → t。
///
/// `_` **只剥成对的 `__`**：单个下划线在 run id（`run_01a1…`）、snake_case
/// 标识符里是内容不是标记 —— e2e 真踩过：讲稿把标题里的 run id 念残了。
/// `*` 没有这个误伤面（裸星号在中文交付物里几乎不存在），仍然全剥。
fn inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' | '`' => {
                i += 1; // 标记符号本身全部丢弃（**、*、`）
            }
            '_' => {
                if chars.get(i + 1) == Some(&'_') {
                    i += 2;
                } else {
                    out.push('_');
                    i += 1;
                }
            }
            '[' => {
                // [text](url) → text；没配对就原样保留
                if let Some(close) = chars[i..].iter().position(|&c| c == ']') {
                    let url_start = i + close + 1;
                    if chars.get(url_start) == Some(&'(') {
                        if let Some(url_end) = chars[url_start..].iter().position(|&c| c == ')') {
                            let text: String = chars[i + 1..i + close].iter().collect();
                            out.push_str(&text);
                            i = url_start + url_end + 1;
                            continue;
                        }
                    }
                }
                out.push('[');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    // 连续空白压成一个（口播稿里换行宽缩进没有意义）
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 识别列表前缀。返回 (有序序号 Option，正文)。
fn list_item(t: &str) -> (Option<usize>, &str) {
    if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
        return (None, rest.trim());
    }
    // "1. " / "12、 " 这类有序前缀
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        let rest = &t[digits.len()..];
        if rest.starts_with('.') || rest.starts_with('、') || rest.starts_with('）') {
            if let Ok(n) = digits.parse::<usize>() {
                return (
                    Some(n),
                    rest[rest.chars().next().unwrap().len_utf8()..].trim(),
                );
            }
        }
    }
    (None, t)
}

/// 结尾补句号（口播断句的最低保障）—— 已有标点就不动。
fn end_sentence(s: &str) -> String {
    let last = s.chars().last().unwrap_or('。');
    if "。！？；…".contains(last) {
        s.to_string()
    } else {
        format!("{s}。")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_noise_is_gone_but_text_stays() {
        let md = "## 一、结论\n\n**AI Agent** 赛道`热度`上升，详见[报告](https://x.example)。\n";
        let got = spoken_text(md);
        assert_eq!(got, "下面说：一、结论。\nAI Agent 赛道热度上升，详见报告。");
        for noise in ['#', '*', '`'] {
            assert!(!got.contains(noise), "讲稿里不该有 {noise}：{got}");
        }
    }

    /// 单个下划线是内容不是标记：run id 念残了等于念错身份（e2e 真踩过）。
    #[test]
    fn single_underscores_survive_but_pairs_do_not() {
        let got = spoken_text("run_01a1 的 ID 保留，__强调__剥掉。");
        assert!(got.contains("run_01a1"), "{got}");
        assert!(!got.contains("__"), "{got}");
        assert!(got.contains("强调剥掉"));
    }

    #[test]
    fn code_block_is_skipped_with_an_honest_marker() {
        let md = "结论在前。\n\n```rust\nfn main() { println!(\"hello\"); }\n```\n\n收尾。";
        let got = spoken_text(md);
        assert!(got.contains("结论在前。"));
        assert!(got.contains("这里有一段代码"));
        assert!(!got.contains("println"), "代码体不该出现在讲稿里：{got}");
        assert!(got.ends_with("收尾。"));
    }

    #[test]
    fn tables_become_plain_clauses() {
        let md = "| 方案 | 结论 |\n|---|---|\n| 自建 | 太慢 |\n| 采购 | 贵 |";
        let got = spoken_text(md);
        assert!(got.contains("方案，结论。"), "表头行：{got}");
        assert!(got.contains("自建，太慢。"));
        assert!(got.contains("采购，贵。"));
        assert!(!got.contains("---"), "对齐行不该出现：{got}");
    }

    #[test]
    fn ordered_lists_keep_their_numbering() {
        let md = "1. 先核对数据\n2. 再写结论\n- 附加提醒：别超时";
        let got = spoken_text(md);
        assert!(got.contains("第 1 点，先核对数据。"), "{got}");
        assert!(got.contains("第 2 点，再写结论。"));
        assert!(got.contains("附加提醒：别超时。"));
    }

    #[test]
    fn separators_and_quotes_are_silenced() {
        let md = "> 引用一句话\n\n---\n\n正文。";
        let got = spoken_text(md);
        assert!(got.starts_with("引用一句话。"));
        assert_eq!(got.lines().count(), 2, "水平线该消失：{got}");
    }

    #[test]
    fn plain_text_passes_through_untouched() {
        let got = spoken_text("已经是纯文本的结论。");
        assert_eq!(got, "已经是纯文本的结论。");
    }
}
