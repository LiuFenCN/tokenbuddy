//! 知识库的切段规则。
//!
//! 切段只有一个目标：**检索命中之后，引用得回去**。所以每段都要记住
//! 自己属于哪个小节（heading），而不是把整篇文档当一个巨块 —— 巨块搜到了，
//! 回答里却只能贴"第 1 段"，用户还得自己去翻。

#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub heading: String,
    pub text: String,
}

/// 一段最多多少个字符。400 左右是折中：再小会把一句话切两半，
/// 再大则一次命中就吃掉半个上下文窗口。
pub const CHUNK_CHARS: usize = 400;

fn is_heading(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with('#') {
        return true;
    }
    // 中文小标题常见写法：「一、xxx」「（一）xxx」「1. xxx」——只认短行，
    // 免得把一整段正文当成标题。
    let short = t.chars().count() <= 24;
    if !short {
        return false;
    }
    t.ends_with('：')
        || t.ends_with(':')
        || t.starts_with("一、")
        || t.starts_with("二、")
        || t.starts_with("三、")
        || t.starts_with("四、")
        || t.starts_with("五、")
}

fn strip_heading(line: &str) -> String {
    line.trim().trim_start_matches('#').trim().to_string()
}

/// 切成若干段，尽量按段落边界切。
pub fn chunk_text(text: &str) -> Vec<Chunk> {
    let mut out: Vec<Chunk> = Vec::new();
    let mut heading = String::new();
    let mut buf = String::new();

    let flush = |heading: &str, buf: &mut String, out: &mut Vec<Chunk>| {
        let t = buf.trim();
        if !t.is_empty() {
            out.push(Chunk {
                heading: heading.to_string(),
                text: t.to_string(),
            });
        }
        buf.clear();
    };

    for line in text.lines() {
        let raw = line.trim_end();
        if raw.trim().is_empty() {
            // 空行 = 段落边界。还不够长就继续攒，够长就落一段。
            if buf.chars().count() >= CHUNK_CHARS / 2 {
                flush(&heading, &mut buf, &mut out);
            } else {
                buf.push('\n');
            }
            continue;
        }
        if is_heading(raw) {
            // 标题行永远开启新的一段：哪怕上一段只有一句话，
            // 也要让「这段话属于哪一节」是确定的。
            flush(&heading, &mut buf, &mut out);
            heading = strip_heading(raw);
            continue;
        }
        buf.push_str(raw);
        buf.push('\n');
        // 一整段太长（没有空行）：硬切，别让一段吞掉整篇。
        while buf.chars().count() > CHUNK_CHARS * 2 {
            let cut = buf
                .char_indices()
                .nth(CHUNK_CHARS)
                .map(|(i, _)| i)
                .unwrap_or(buf.len());
            let head: String = buf.chars().take(CHUNK_CHARS).collect();
            out.push(Chunk {
                heading: heading.clone(),
                text: head.trim().to_string(),
            });
            buf = buf[cut..].to_string();
        }
    }
    flush(&heading, &mut buf, &mut out);
    if out.is_empty() {
        let t = text.trim();
        if !t.is_empty() {
            out.push(Chunk {
                heading: String::new(),
                text: t.chars().take(CHUNK_CHARS).collect(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_keep_their_section_heading() {
        let text = "# 甲\n第一段内容。\n\n# 乙\n第二段内容，比较长一些以便单独成段。\n";
        let cs = chunk_text(text);
        assert_eq!(cs.len(), 2);
        assert_eq!(cs[0].heading, "甲");
        assert!(cs[0].text.contains("第一段"));
        assert_eq!(cs[1].heading, "乙");
    }

    #[test]
    fn long_paragraph_is_hard_split_not_dropped() {
        let body = "字".repeat(CHUNK_CHARS * 3);
        let cs = chunk_text(&body);
        assert!(cs.len() >= 2);
        let total: usize = cs.iter().map(|c| c.text.chars().count()).sum();
        assert!(total >= body.chars().count() - 10, "内容不能因为切段丢掉");
    }
}
