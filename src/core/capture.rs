//! 回合后抽取：把这一轮里"可长期成立的实体事实"挑出来，进待确认队列。
//!
//! 为什么不当场入账：
//! - 抽取是**推断**，不是用户明说。推断错一条，后面每一轮都拿它当前提，
//!   而用户只看到一句"我知道了"，根本不知道它记了什么。
//! - 所以：普通档进 `fact_candidates` 等人在台账页点一下；
//!   托管档（approval=steward，用户已明确"无人值守"）才自动采纳。
//!
//! 边界写死跟 persona 的提炼器一致：只收跨会话成立的客观事实，
//! 不收本轮答案、不收一次性任务、不收情绪与寒暄。

use serde_json::{Map, Value};

use crate::core::llm::{ChatBackend, ChatMessage, ChatRequest};

pub const CAPTURE_SYSTEM: &str = r#"你在维护一本"主体台账"：用户拥有的资产、在做的项目、认识的人、账号、设备、长期爱好。

给你委托人这一轮说的话和这一轮的交付摘要。只挑**这一轮里用户明确说出的、跨会话仍然成立的主体事实**。

类别只有七种，必须选一个：资产 / 爱好 / 项目 / 人 / 账号 / 设备 / 其他。

该抽的：
- "这台机器 64G 内存""相机是 A7M4 配 24-70""我在做《星火》，用 Godot"
- "下周项目改名叫 XX"（改名也是事实变更，但 name 用新的名字）

**不该抽的**：
- 本轮问题的答案（天气、新闻、价格、排名）。
- 一次性的任务与临时要求（"这次写短一点""帮我查一下"）。
- 模型自己的推测、建议、寒暄。
- 已经在清单里的（下面会给现有主体名）。

每一条必须给出：kind、name（主体名，用用户原话里的叫法）、body（一句话，40 字以内）、
attrs（可选的键值，比如 {"内存":"64G"}，只写用户真说过的字段）、confidence（0~1）。

只输出 JSON，不要解释：
{"facts":[{"kind":"资产","name":"主机","body":"64G 内存","attrs":{"内存":"64G"},"confidence":0.8}]}
没有就输出 {"facts":[]}。**宁缺勿滥**：大多数轮次应该是空的，最多 2 条。"#;

#[derive(Debug, Clone, PartialEq)]
pub struct CapturedFact {
    pub kind: String,
    pub name: String,
    pub body: String,
    pub attrs: Map<String, Value>,
    pub confidence: f32,
}

fn normalize_kind(raw: &str) -> String {
    const KINDS: [&str; 7] = ["资产", "爱好", "项目", "人", "账号", "设备", "其他"];
    let t = raw.trim();
    KINDS
        .iter()
        .find(|k| t == **k || t.contains(*k))
        .map(|k| k.to_string())
        .unwrap_or_else(|| "其他".into())
}

fn clean(s: &str, max: usize) -> String {
    let t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() > max {
        t.chars().take(max).collect()
    } else {
        t
    }
}

/// 解析抽取结果。模型乱输出（多包一层、缺字段、给字符串）都不该炸。
pub fn parse_captured(raw: &str, known: &[String]) -> Vec<CapturedFact> {
    let Some(start) = raw.find('{') else {
        return Vec::new();
    };
    let Some(end) = raw.rfind('}') else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw[start..=end]) else {
        return Vec::new();
    };
    let Some(arr) = v.get("facts").and_then(|f| f.as_array()) else {
        return Vec::new();
    };
    let mut out: Vec<CapturedFact> = Vec::new();
    for item in arr {
        if !item.is_object() {
            continue;
        }
        let kind = normalize_kind(item.get("kind").and_then(|k| k.as_str()).unwrap_or(""));
        let name = clean(
            item.get("name").and_then(|n| n.as_str()).unwrap_or(""),
            24,
        );
        let body = clean(
            item.get("body").and_then(|b| b.as_str()).unwrap_or(""),
            60,
        );
        if name.is_empty() || body.chars().count() < 3 {
            continue;
        }
        if known.iter().any(|k| k == &name) {
            continue;
        }
        if out.iter().any(|f| f.name == name) {
            continue;
        }
        let attrs = item
            .get("attrs")
            .and_then(|a| a.as_object())
            .cloned()
            .unwrap_or_default();
        let confidence = item
            .get("confidence")
            .and_then(|c| c.as_f64())
            .map(|c| c.clamp(0.0, 1.0) as f32)
            .unwrap_or(0.6);
        out.push(CapturedFact {
            kind,
            name,
            body,
            attrs,
            confidence,
        });
        if out.len() >= 2 {
            break;
        }
    }
    out
}

/// 跑完一轮补问一次。失败一律当作"没有"：抽取是锦上添花，不能拖住下一轮。
pub async fn capture(
    backend: &dyn ChatBackend,
    user_input: &str,
    summary: &str,
    known: &[String],
) -> Vec<CapturedFact> {
    let mut user = String::new();
    user.push_str("## 委托人这一轮说的话\n");
    user.push_str(user_input.trim());
    user.push_str("\n\n## 这一轮的交付摘要（只用来判断在讲什么，不要从里面抄任务内容）\n");
    user.push_str(summary.trim());
    if !known.is_empty() {
        user.push_str("\n\n## 台账里已有的主体名（不要重复抽）\n");
        for k in known.iter().take(40) {
            user.push_str(&format!("- {k}\n"));
        }
    }
    let req = ChatRequest {
        system: CAPTURE_SYSTEM.into(),
        messages: vec![ChatMessage::user(user)],
        json: true,
        max_tokens: Some(320),
        tools: Vec::new(),
        tool_choice: None,
    };
    match backend.complete(&req).await {
        Ok(out) => parse_captured(&out.text, known),
        Err(e) => {
            tracing::debug!("台账抽取跳过：{e}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_takes_only_well_formed_facts() {
        let raw = r#"{"facts":[
            {"kind":"资产","name":"主机","body":"64G 内存","attrs":{"内存":"64G"},"confidence":0.9},
            {"kind":"项目","name":"","body":"没有名字"},
            {"kind":"","name":"相机","body":"A7M4 配 24-70","confidence":1.7}
        ]}"#;
        let got = parse_captured(raw, &[]);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].kind, "资产");
        assert_eq!(got[1].kind, "其他");
        assert!((got[1].confidence - 1.0).abs() < 1e-6);
    }

    #[test]
    fn parse_skips_existing_and_noise() {
        let known = vec!["主机".to_string()];
        let raw = r#"{"facts":[{"kind":"资产","name":"主机","body":"64G 内存"}]}"#;
        assert!(parse_captured(raw, &known).is_empty());
        assert!(parse_captured("我不输出 JSON", &[]).is_empty());
        assert!(parse_captured(r#"{"facts":[]}"#, &[]).is_empty());
    }
}
