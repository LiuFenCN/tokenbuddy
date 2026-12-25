//! 知识库的两个入口：`kb.add`（把资料存进来）与 `kb.search`（带着出处查出来）。
//!
//! 为什么回答里要标「哪份资料的哪一段」：用户把长文丢进来，是希望以后被引用，
//! 不是希望它被模型"大概记住"。没有出处，知识库和凭空编造在界面上长得一模一样。

use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::core::kb::chunk_text;
use crate::domain::entity::RiskLevel;
use crate::store::{KbChunkRow, KbDocRow};
use crate::tools::{Tool, ToolContext, ToolOutcome};

fn now_ms() -> i64 {
    crate::bus::now_ms()
}

pub struct KbAddTool;

impl Tool for KbAddTool {
    fn name(&self) -> &str {
        "kb.add"
    }

    fn description(&self) -> &str {
        "把用户给的长文/资料存进知识库（自动切段、建索引）。用户说「存进知识库」「以后按这份文档来」\
         或者贴了一大段需要长期引用的正文时调用。只存原文，不要改写、不要摘要成结论。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "文档标题，会作为引用时的出处名"},
                "text": {"type": "string", "description": "正文原文（Markdown 也行，会按小节切段）"},
                "source": {"type": "string", "description": "可选来源，如文件名、URL"},
                "project": {"type": "string", "description": "可选，归到哪个项目"}
            },
            "required": ["title", "text"]
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::LocalWrite
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if title.is_empty() || text.trim().is_empty() {
                return ToolOutcome::err("kb.add 需要 title（标题）与 text（正文）");
            }
            if text.chars().count() > 200_000 {
                return ToolOutcome::err("单份文档超过 20 万字，先拆分再入库");
            }
            let source = args
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let project = args
                .get("project")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let (doc, chunks) = build_doc(&title, &text, &source, &project, now_ms());
            let saved = _cx.emit.with_store(|s| s.kb_put_doc(&doc, &chunks));
            match saved {
                Ok(n) => ToolOutcome::ok(format!(
                    "已入库《{title}》：{n} 段。以后回答引用到它时，出处写「{title}」+ 小节名。"
                )),
                Err(e) => ToolOutcome::err(format!("知识库没写进去：{e}")),
            }
        })
    }
}

/// 组文档 + 切段。id 由标题与时间算，重名也各存一份（同 id 才会覆盖）。
pub fn build_doc(
    title: &str,
    text: &str,
    source: &str,
    project: &str,
    now: i64,
) -> (KbDocRow, Vec<KbChunkRow>) {
    let doc_id = format!("kb_{}", uuid::Uuid::now_v7().simple());
    let doc = KbDocRow {
        id: doc_id.clone(),
        title: title.to_string(),
        source: source.to_string(),
        project: project.to_string(),
        created_at: now,
        updated_at: now,
    };
    let chunks = chunk_text(text)
        .into_iter()
        .enumerate()
        .map(|(i, c)| KbChunkRow {
            id: format!("{doc_id}#{i}"),
            doc_id: doc_id.clone(),
            ord: i as i64,
            heading: c.heading,
            text: c.text,
        })
        .collect();
    (doc, chunks)
}

pub struct KbSearchTool;

impl Tool for KbSearchTool {
    fn name(&self) -> &str {
        "kb.search"
    }

    fn description(&self) -> &str {
        "在知识库里检索：返回命中的段落、它属于哪份资料、哪个小节。\
         回答涉及用户存过的资料时必须先查这里，并带上出处；查不到就说没有，不要凭印象补。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "要查的内容关键词，中文直接写"},
                "limit": {"type": "integer", "description": "最多几段，默认 5，上限 10"}
            },
            "required": ["query"]
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if query.is_empty() {
                return ToolOutcome::err("kb.search 需要 query");
            }
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(5)
                .clamp(1, 10) as usize;
            let hits = cx.emit.with_store(|s| s.kb_search(&query, limit));
            match hits {
                Ok(v) if v.is_empty() => ToolOutcome::ok(
                    "知识库里没有匹配的段落。不要编；如实说没存过，并问用户要不要把资料存进来。",
                ),
                Ok(v) => {
                    let mut lines = Vec::new();
                    for h in v {
                        let sec = if h.heading.is_empty() {
                            "正文".to_string()
                        } else {
                            h.heading.clone()
                        };
                        let body: String = h.text.chars().take(360).collect();
                        lines.push(format!("【《{}》· {}】{}", h.title, sec, body));
                    }
                    ToolOutcome::ok(format!(
                        "{}\n\n引用时写明「《标题》· 小节」；不要把这些段落改写成自己的结论。",
                        lines.join("\n\n")
                    ))
                }
                Err(e) => ToolOutcome::err(format!("知识库查不了：{e}")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_doc_splits_and_numbers_chunks() {
        let (doc, chunks) = build_doc("测试", "# 甲\n内容一\n\n# 乙\n内容二", "notes.md", "", 1);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].id, format!("{}#0", doc.id));
        assert_eq!(chunks[1].ord, 1);
        assert_eq!(chunks[0].heading, "甲");
    }
}
