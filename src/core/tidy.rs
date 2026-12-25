//! 整理轮（L1 维护）：**规则出候选，模型只做一次 keep/replace/drop**。
//!
//! 为什么不是"每轮四操作（ADD/UPDATE/DELETE/NOOP）"：
//!
//! - 现网模型是 `gemma-4-e2b` 这类小模型。四选一的结构化输出它经常给不全，
//!   而整理轮一旦解析失败就动不了数据 —— 花了 token 什么也没干。
//! - 候选由**规则**先算出来（相似 / 陈旧），模型看到的只是"这两条要不要并、
//!   这条还留不留"，二选一、三选一，小模型扛得住。
//! - 解析失败 = NOOP：宁可不整理，也不能让一条 JSON 格式问题删掉真记忆。
//!
//! 边界：
//! - **只管事实层**（kind = env / project）。经验有判重、技能聚类、休眠归档三套
//!   机制，再叠一层裁决会互相打架。
//! - **不动物化的偏好**（`persona.json`）：P0 只由人改，模型最多建议。
//! - 一次最多落 [`MAX_DECISIONS`] 个动作：整理轮不是"大扫除"，批量删记忆是最
//!   像是在破坏数据的操作。

use crate::core::llm::extract_json;
use crate::store::{FactRow, Store};

/// 相似阈值。0.8 是写入判重线（`put_fact` 用它），0.7 留给整理轮 ——
/// 比判重松一档，才能捞出"同一件事两种说法"这类判重漏掉的冗余。
pub const SIM_THRESHOLD: f64 = 0.7;

/// 包含度阈值：短的那条几乎整条被长的那条盖住，就算相似。
///
/// 为什么光靠 Dice 不够（真实数据实测）：旧「游戏根目录在 D:\Games」与新
/// 「游戏根目录在 D:\Games，Steam 库也放在 D 盘」Dice 只有 **0.684**，差 0.016
/// 就被 0.7 挡在门外 —— 但前者 13 个 bigram 全部出现在后者里，本来就是同一件事
/// 的详版。人对这种"A 是 B 的一部分"几乎一定认为是重复，Dice 却因为分母变大
/// 而稀释掉。包含度补的就是这一刀。
pub const CONTAIN_RATIO: f64 = 0.9;

/// 太短的短句不算"被包含"："用 Rust" 出现在任何长句里都不代表是同一件事。
pub const MIN_CONTAIN_CHARS: usize = 8;

/// 一次最多落几个动作。超出的裁决丢弃（日志里说明）——
/// 宁可多跑一次整理，也不要一口气删掉五条记忆。
pub const MAX_DECISIONS: usize = 3;

/// 多久没命中算"陈旧"。90 天：一个季度都没用过的事实，继续常驻只是占预算。
pub const STALE_DAYS: i64 = 90;

/// 事实池总字数上限。注入只给 700 字，池子留 4 倍冗余给"暂时没轮到"的条目；
/// 超了该整理（合并/下沉），但**不能因此拒绝写入**——存储和注入预算是两件事。
pub const FACT_POOL_CHARS: usize = 2800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandKind {
    /// 两条说的是同一件事（或高度重叠）→ 合并候选
    Similar,
    /// 长期没命中、且没置顶 → 下沉候选
    Stale,
}

impl CandKind {
    pub fn tag(self) -> &'static str {
        match self {
            CandKind::Similar => "相似",
            CandKind::Stale => "陈旧",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub kind: CandKind,
    /// 合并时保留哪条（新的那条）
    pub primary: String,
    /// 合并时被并掉的那条；陈旧候选为 None
    pub secondary: Option<String>,
    pub primary_text: String,
    pub secondary_text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Keep,
    Replace,
    Drop,
}

impl Action {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "keep" | "保留" => Some(Action::Keep),
            "replace" | "merge" | "合并" | "改写" => Some(Action::Replace),
            "drop" | "delete" | "删除" | "下沉" => Some(Action::Drop),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Action::Keep => "keep",
            Action::Replace => "replace",
            Action::Drop => "drop",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    /// 1-based，对应 prompt 里的候选编号
    pub idx: usize,
    pub action: Action,
    /// replace 时合并后的正文；别的动作不带
    pub text: Option<String>,
    pub reason: String,
}

/* ================================================================== *
 * 候选生成（纯规则）
 * ================================================================== */

fn bigrams(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.len() < 2 {
        return chars.iter().map(|c| c.to_string()).collect();
    }
    chars
        .windows(2)
        .map(|w| format!("{}{}", w[0], w[1]))
        .collect()
}

/// Dice 系数（与 `lessons` 判重同一族口径）：2|A∩B| / (|A|+|B|)。
fn dice(a: &str, b: &str) -> f64 {
    let ba = bigrams(a);
    let bb = bigrams(b);
    if ba.is_empty() || bb.is_empty() {
        return 0.0;
    }
    let set: std::collections::HashSet<&String> = bb.iter().collect();
    let hit = ba.iter().filter(|x| set.contains(x)).count();
    (2.0 * hit as f64) / ((ba.len() + bb.len()) as f64)
}

/// 短的那条被长的那条盖住了多少（0～1）。见 [`CONTAIN_RATIO`] 的说明。
pub(crate) fn containment(a: &str, b: &str) -> f64 {
    let norm = |s: &str| -> Vec<String> {
        s.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<Vec<_>>()
            .windows(2)
            .map(|w| format!("{}{}", w[0], w[1]))
            .collect()
    };
    let (na, nb) = (norm(a), norm(b));
    if na.len().min(nb.len()) < MIN_CONTAIN_CHARS {
        return 0.0;
    }
    let (small, big) = if na.len() <= nb.len() {
        (&na, &nb)
    } else {
        (&nb, &na)
    };
    // 去重：同一个 bigram 重复出现不该把覆盖率抬到 1 以上
    let small_set: std::collections::HashSet<&String> = small.iter().collect();
    let big_set: std::collections::HashSet<&String> = big.iter().collect();
    if small_set.is_empty() {
        return 0.0;
    }
    let hit = small_set.iter().filter(|x| big_set.contains(*x)).count();
    hit as f64 / small_set.len() as f64
}

/// 同一条事实换了个说法：Dice 很高，或一边盖住另一边 ≥ 90%。
/// 写入口用它挡住“同一个口令存两份”，整理轮仍用 [`candidates`] 的完整规则。
pub(crate) fn near_duplicate(a: &str, b: &str) -> bool {
    dice(a, b) >= 0.8 || containment(a, b) >= CONTAIN_RATIO
}

/// 路径锚点：形如 `D:\Games` / `D:/Apps/x` 的一段。
///
/// 为什么需要它：真机产出过一对同义 paraphrases —
/// 「游戏根目录在 D:\Games，Steam 库也放在 D 盘」与
/// 「游戏根目录和Steam库的安装路径位于D盘的D:\Games。」。Dice 低、包含度也低，
/// 规则完全认不出来，于是整理轮报"0 候选"。但它们共享同一个路径锚点，
/// 人对这种"同一个盘、同一件事的两种说法"几乎一定认为是重复。
///
/// **只用来提候选，不直接合并**：裁决还是模型那一次，拿不准它会 keep。
fn path_anchors(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i + 2 < chars.len() {
        if chars[i].is_ascii_alphabetic()
            && chars[i + 1] == ':'
            && (chars[i + 2] == '\\' || chars[i + 2] == '/')
        {
            let start = i;
            i += 3;
            while i < chars.len() && !path_break(chars[i]) {
                i += 1;
            }
            let a: String = chars[start..i].iter().collect();
            let a = a.to_lowercase();
            if a.chars().count() >= 5 && !out.contains(&a) {
                out.push(a);
            }
        } else {
            i += 1;
        }
    }
    out
}

fn path_break(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '，' | '。' | '、' | '；' | '：' | '！' | '？' | ',' | ';' | '）' | ')' | '」' | '》'
        )
}

fn shares_anchor(a: &str, b: &str) -> bool {
    let ba = path_anchors(a);
    let bb = path_anchors(b);
    ba.iter().any(|x| bb.contains(x))
}

/// 规则候选。**纯函数**，给定行与"现在"就能算出，便于单测与复现。
pub fn candidates(rows: &[FactRow], now: i64) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let facts: Vec<&FactRow> = rows
        .iter()
        .filter(|r| r.kind == "env" || r.kind == "project")
        .collect();

    // 1) 同 kind 内两两比相似度
    for i in 0..facts.len() {
        for j in (i + 1)..facts.len() {
            let (a, b) = (facts[i], facts[j]);
            if a.kind != b.kind {
                continue;
            }
            // 项目事实只在本项目内比较；跨项目两两比会把 A 的口令并进 B。
            if a.kind == "project" && a.scope_ref != b.scope_ref {
                continue;
            }
            if a.body == b.body {
                continue;
            }
            if dice(&a.body, &b.body) < SIM_THRESHOLD
                && containment(&a.body, &b.body) < CONTAIN_RATIO
                && !shares_anchor(&a.body, &b.body)
            {
                continue;
            }
            // 保留哪条：**置顶优先**（置顶是人明确说"这条一直在用"的，被并掉
            // 等于把 pin 悄悄弄丢），其次新的（新说法更接近现状）。
            let (keep, old) = if a.pinned != b.pinned {
                if a.pinned {
                    (a, b)
                } else {
                    (b, a)
                }
            } else if a.created_at >= b.created_at {
                (a, b)
            } else {
                (b, a)
            };
            out.push(Candidate {
                kind: CandKind::Similar,
                primary: keep.id.clone(),
                secondary: Some(old.id.clone()),
                primary_text: keep.body.clone(),
                secondary_text: Some(old.body.clone()),
            });
        }
    }

    // 2) 陈旧：一次没命中、且超过 90 天
    let stale_after = STALE_DAYS * 24 * 3600 * 1000;
    for r in &facts {
        if r.pinned || r.hits > 0 {
            continue;
        }
        if now - r.created_at <= stale_after {
            continue;
        }
        out.push(Candidate {
            kind: CandKind::Stale,
            primary: r.id.clone(),
            secondary: None,
            primary_text: r.body.clone(),
            secondary_text: None,
        });
    }

    // 最多给 6 个候选：再多模型也会挑花眼，且一轮本来只落 3 个动作
    out.truncate(6);
    out
}

/* ================================================================== *
 * 裁决
 * ================================================================== */

pub fn system_prompt() -> &'static str {
    r#"你是「主助理」的记忆整理员。任务只有一件：看几条候选，决定留哪条。

## 候选的两类
- 相似：两条事实说的是同一件事，或高度重叠。可合成一条。
- 陈旧：一条事实很久没被用过。可下沉（以后还能搜到，只是不再每轮注入）。

## 每个候选只能选一个动作
- keep：两条都保留。**拿不准就选它** —— 误删一条真记忆的代价，比多留一条大得多。
- replace：合成一条。在 text 里给出合并后的正文：
  - 只保留仍然成立的信息，≤200 字，一句一条，不要"综上所述"这类废话。
  - 两条互相矛盾时，**保留时间更近的那条**（候选里已标出哪条更新）。
- drop：删掉多余的那条。相似候选默认删掉旧的那条；陈旧候选删掉它自己。

## 硬规矩
1. 不许编造候选里没有的信息。
2. 不许为了"整齐"而删掉还有信息量的条目。
3. 只输出 JSON，不要解释、不要代码围栏：
{"decisions":[{"id":1,"action":"keep","reason":"一句话理由"}]}
replace 额外带 "text"。每条候选都要给一个决定。"#
}

pub fn user_prompt(cands: &[Candidate]) -> String {
    let mut s = String::from("## 待整理的候选\n");
    for (i, c) in cands.iter().enumerate() {
        s.push_str(&format!("{}. [{}]\n", i + 1, c.kind.tag()));
        if let Some(b) = &c.secondary_text {
            s.push_str(&format!("   A（较新，保留用）: {}\n", c.primary_text));
            s.push_str(&format!("   B（较旧）: {b}\n"));
        } else {
            s.push_str(&format!("   A: {}\n", c.primary_text));
        }
    }
    s.push_str("\n对每条给出 keep / replace / drop，按上面的 JSON 格式输出。\n");
    s
}

/// 解析裁决。**任何解析问题都退化成空数组** —— 空 = NOOP，不动数据。
pub fn parse_verdicts(raw: &str, n: usize) -> Vec<Verdict> {
    let Some(json) = extract_json(raw) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) else {
        return Vec::new();
    };
    let Some(arr) = v["decisions"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for d in arr {
        let idx = d["id"]
            .as_u64()
            .map(|x| x as usize)
            .or_else(|| d["id"].as_str().and_then(|s| s.trim().parse().ok()));
        let Some(idx) = idx else { continue };
        if idx < 1 || idx > n {
            continue;
        }
        let Some(action) = d["action"].as_str().and_then(Action::parse) else {
            continue;
        };
        let text = d["text"]
            .as_str()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if action == Action::Replace && text.is_none() {
            // replace 没给正文 = 没法合并。当成 keep，别静默删东西
            out.push(Verdict {
                idx,
                action: Action::Keep,
                text: None,
                reason: "replace 没给正文，按 keep 处理".into(),
            });
            continue;
        }
        out.push(Verdict {
            idx,
            action,
            text,
            reason: d["reason"].as_str().unwrap_or("").trim().to_string(),
        });
    }
    out
}

/* ================================================================== *
 * 落库
 * ================================================================== */

/// 执行裁决，返回人话摘要（"合并 2 条 / 下沉 1 条"）。失败只记 warn 不中断。
///
/// 顺序很重要：`replace` 先更新保留下来的那条、再归档被并掉的 ——
/// 反过来会在"已归档"状态下 update，旧正文就再也接不上了。
pub fn apply(
    store: &mut dyn Store,
    cands: &[Candidate],
    verdicts: &[Verdict],
    at: i64,
) -> Vec<String> {
    let mut notes = Vec::new();
    let mut acted = 0usize;
    for v in verdicts {
        if acted >= MAX_DECISIONS {
            notes.push(format!("候选 {} 超出单轮上限，留给下次", v.idx));
            break;
        }
        let Some(c) = cands.get(v.idx - 1) else {
            continue;
        };
        match v.action {
            Action::Keep => {}
            Action::Replace => {
                let Some(text) = v.text.as_deref() else {
                    continue;
                };
                let reason = if v.reason.is_empty() {
                    "整理轮：合并相似事实".to_string()
                } else {
                    format!("整理轮：{}", v.reason)
                };
                match store.update_memory(&c.primary, text, &reason, "auto", None, at) {
                    Ok(true) => {
                        acted += 1;
                        notes.push(format!(
                            "合并为：{}",
                            text.chars().take(40).collect::<String>()
                        ));
                        if let Some(id) = &c.secondary {
                            if store
                                .archive_memory(id, &reason, "auto", at)
                                .unwrap_or(false)
                            {
                                notes.push("旧说法已下沉".into());
                            }
                        }
                    }
                    Ok(false) => notes.push(format!("候选 {} 要保留的那条不见了，跳过", v.idx)),
                    Err(e) => notes.push(format!("候选 {} 写库失败：{e}", v.idx)),
                }
            }
            Action::Drop => {
                let reason = if v.reason.is_empty() {
                    match c.kind {
                        CandKind::Similar => "整理轮：删除重复说法".to_string(),
                        CandKind::Stale => "整理轮：长期未命中，下沉".to_string(),
                    }
                } else {
                    format!("整理轮：{}", v.reason)
                };
                // 相似候选删旧的；陈旧候选删它自己
                let target = c.secondary.clone().unwrap_or_else(|| c.primary.clone());
                match store.archive_memory(&target, &reason, "auto", at) {
                    Ok(true) => {
                        acted += 1;
                        notes.push(match c.kind {
                            CandKind::Similar => "删掉重复的那条".into(),
                            CandKind::Stale => "下沉一条陈旧事实".into(),
                        });
                    }
                    Ok(false) => notes.push(format!("候选 {} 要删的那条已经不在了", v.idx)),
                    Err(e) => notes.push(format!("候选 {} 归档失败：{e}", v.idx)),
                }
            }
        }
    }
    notes
}

/// 事实池总字数。写入前用它判断"该先整理还是还能写"。
pub fn pool_chars(rows: &[FactRow]) -> usize {
    rows.iter()
        .filter(|r| r.kind == "env" || r.kind == "project")
        .map(|r| r.body.chars().count())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;

    fn row(id: &str, kind: &str, body: &str, pinned: bool, at: i64, hits: i64) -> FactRow {
        FactRow {
            id: id.into(),
            kind: kind.into(),
            scope_ref: "user:owner".into(),
            body: body.into(),
            pinned,
            salience: 0.5,
            hits,
            created_at: at,
        }
    }

    #[test]
    fn near_duplicate_catches_rephrased_same_fact() {
        let a = "项目验收口令是 MEM-ORCHID-7";
        let b = "项目的验收口令是 MEM-ORCHID-7。";
        assert!(near_duplicate(a, b), "同一个口令换个说法必须判重");
        assert!(!near_duplicate(a, "项目根目录在 D:\\Games"));
    }

    #[test]
    fn project_facts_only_merge_within_same_project() {
        let now = 1_700_000_000_000;
        let mut a = row("a", "project", "项目验收口令是 MEM-ORCHID-7", false, now, 0);
        a.scope_ref = "project:main".into();
        let mut b = row(
            "b",
            "project",
            "项目的验收口令是 MEM-ORCHID-7。",
            false,
            now,
            0,
        );
        b.scope_ref = "project:xuanjuku".into();
        assert!(
            candidates(&[a.clone(), b.clone()], now).is_empty(),
            "不同项目的事实不能互相合并"
        );

        b.scope_ref = "project:main".into();
        let c = candidates(&[a, b], now);
        assert_eq!(c.len(), 1, "同一项目内的换说法应成为候选");
        assert_eq!(c[0].kind, CandKind::Similar);
    }

    #[test]
    fn near_duplicate_pair_becomes_a_candidate_keeping_the_newer() {
        let rows = vec![
            row("old", "env", "游戏根目录在 D:\\Games", false, 1, 0),
            row("new", "env", "游戏根目录在 D:\\Games\\Steam", false, 2, 0),
        ];
        let c = candidates(&rows, 100);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].primary, "new", "保留较新的那条");
        assert_eq!(c[0].secondary.as_deref(), Some("old"));
    }

    #[test]
    fn containment_pair_is_a_candidate_even_below_dice_threshold() {
        // 真模型实测产出的一对：短句整条被长句盖住，但 Dice 只有 0.684。
        // 以前 0.7 会把它漏掉，于是同一条事实在库里留两份、整理轮报"没有候选"。
        let rows = vec![
            row("short", "env", "游戏根目录在 D:\\Games", false, 1, 0),
            row(
                "long",
                "env",
                "游戏根目录在 D:\\Games，Steam 库也放在 D 盘",
                false,
                2,
                0,
            ),
        ];
        assert!(
            dice(&rows[0].body, &rows[1].body) < SIM_THRESHOLD,
            "前提：Dice 低于阈值"
        );
        assert!(
            containment(&rows[0].body, &rows[1].body) >= CONTAIN_RATIO,
            "短句被整条盖住"
        );
        let c = candidates(&rows, 100);
        assert_eq!(c.len(), 1, "包含关系也该进候选");
        assert_eq!(c[0].primary, "long", "保留信息更全的较新那条");
    }

    #[test]
    fn short_fragment_is_not_treated_as_contained() {
        // "用 Rust" 太短：出现在任何长句里都不代表是同一件事。
        // 没有这条护栏，包含度会把一批噪声并成一条。
        let rows = vec![
            row("a", "project", "用 Rust", false, 1, 0),
            row(
                "b",
                "project",
                "TokenBuddy 用 Rust 写的本地 AI Agent Harness",
                false,
                2,
                0,
            ),
        ];
        assert!(containment(&rows[0].body, &rows[1].body) < CONTAIN_RATIO);
        assert!(candidates(&rows, 100).is_empty(), "太短的片段不该进候选");
    }

    #[test]
    fn pinned_fact_is_never_the_one_to_be_merged_away() {
        let rows = vec![
            row("old", "env", "游戏根目录在 D:\\Games", false, 9, 0),
            row("pin", "env", "游戏根目录在 D:\\Games\\Steam", true, 1, 0),
        ];
        let c = candidates(&rows, 100);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].primary, "pin", "置顶那条必须是被保留的一方");
        assert_eq!(c[0].secondary.as_deref(), Some("old"));
    }

    #[test]
    fn paraphrase_sharing_a_path_anchor_becomes_a_candidate() {
        // 真模型实测产出的一对（C1 第五轮）：Dice 与包含度都低，规则认不出，
        // 整理轮因此报"0 候选"。它们共享 D:\Games 这个锚点。
        let rows = vec![
            row(
                "old",
                "env",
                "游戏根目录在 D:\\Games，Steam 库也放在 D 盘",
                false,
                1,
                0,
            ),
            row(
                "new",
                "env",
                "游戏根目录和Steam库的安装路径位于D盘的D:\\Games。",
                false,
                2,
                0,
            ),
        ];
        assert!(
            dice(&rows[0].body, &rows[1].body) < SIM_THRESHOLD,
            "前提：Dice 低于阈值"
        );
        assert!(
            containment(&rows[0].body, &rows[1].body) < CONTAIN_RATIO,
            "前提：包含度也低"
        );
        assert!(shares_anchor(&rows[0].body, &rows[1].body));
        let c = candidates(&rows, 100);
        assert_eq!(c.len(), 1, "共享路径锚点也该进候选");
        assert_eq!(c[0].primary, "new", "保留更新的一条");
    }

    #[test]
    fn path_anchor_needs_the_whole_segment_to_match() {
        // 同盘不同目录不是同一件事：不能因为都以 D:\ 开头就并。
        assert_eq!(path_anchors("游戏在 D:\\Games。"), vec!["d:\\games"]);
        assert_eq!(
            path_anchors("Steam 库在 D:\\Games\\Library"),
            vec!["d:\\games\\library"]
        );
        assert!(!shares_anchor(
            "游戏在 D:\\Games",
            "Steam 库在 D:\\Games\\Library"
        ));
        // 大小写不敏感
        assert!(shares_anchor("游戏在 d:\\games", "游戏在 D:\\Games"));
    }

    #[test]
    fn unrelated_or_cross_kind_facts_are_not_paired() {
        let rows = vec![
            row("a", "env", "游戏根目录在 D:\\Games", false, 1, 0),
            row("b", "env", "编辑器是 VS Code", false, 2, 0),
            row("c", "project", "项目是 TokenBuddy 记忆系统", false, 3, 0),
        ];
        assert!(candidates(&rows, 100).is_empty());
    }

    #[test]
    fn stale_is_only_for_unpinned_never_hit_old_rows() {
        let now = 1_000_000_000_000i64;
        let old = now - (STALE_DAYS + 1) * 24 * 3600 * 1000;
        let rows = vec![
            row("s", "env", "一条很久没用过的事实", false, old, 0),
            row("p", "env", "置顶的事实永不下沉", true, old, 0),
            row("h", "env", "用过一次的事实", false, old, 3),
        ];
        let c = candidates(&rows, now);
        assert_eq!(c.len(), 1, "只有 s 该进候选：{c:?}");
        assert_eq!(c[0].primary, "s");
        assert_eq!(c[0].kind, CandKind::Stale);
    }

    #[test]
    fn garbage_output_is_noop_not_data_loss() {
        assert!(parse_verdicts("模型今天不想输出 JSON", 2).is_empty());
        assert!(parse_verdicts("{\"decisions\":[{\"id\":9,\"action\":\"drop\"}]}", 2).is_empty());
        // replace 不带正文 → 降级 keep，绝不静默删
        let v = parse_verdicts("{\"decisions\":[{\"id\":1,\"action\":\"replace\"}]}", 1);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].action, Action::Keep);
    }

    #[test]
    fn replace_merges_then_archives_with_history() {
        let mut store = MemStore::new();
        store
            .put_fact("old", "env", "游戏根目录在 D:\\Games", false, None, 1)
            .unwrap();
        store
            .put_fact(
                "new",
                "env",
                "游戏根目录是 D:\\Games\\Steam",
                false,
                None,
                2,
            )
            .unwrap();
        let rows = store.list_facts(10).unwrap();
        let cands = candidates(&rows, 3);
        let verdicts = parse_verdicts(
            "{\"decisions\":[{\"id\":1,\"action\":\"replace\",\"text\":\"游戏根目录是 D:\\\\Games\",\"reason\":\"合并\"}]}",
            cands.len(),
        );
        let notes = apply(&mut store, &cands, &verdicts, 4);
        assert!(!notes.is_empty(), "{notes:?}");
        let rows = store.list_facts(10).unwrap();
        assert_eq!(rows.len(), 1, "两条并成一条");
        assert_eq!(rows[0].body, "游戏根目录是 D:\\Games");
        // 并掉的那条有 archive 流水，不是物理消失
        let edits = store
            .memory_edits(&cands[0].secondary.clone().unwrap())
            .unwrap();
        assert!(edits.iter().any(|e| e.op == "archive"), "{edits:?}");
    }

    #[test]
    fn decisions_are_capped_per_round() {
        let mut store = MemStore::new();
        // 五条**互不相似**的事实：否则会先出现相似候选，drop 打到同一条上，
        // 动作数根本到不了上限（那是另一个测试该覆盖的情况）
        let bodies = [
            "编辑器是 VS Code",
            "浏览器用 Edge",
            "游戏根目录在 D:\\Games",
            "打印机在二楼书房",
            "路由器是小米 AX6000",
        ];
        for (i, b) in bodies.iter().enumerate() {
            store
                .put_fact(&format!("s{i}"), "env", b, false, None, i as i64)
                .unwrap();
        }
        let now = 1_000_000_000_000i64;
        let rows: Vec<FactRow> = store
            .list_facts(10)
            .unwrap()
            .into_iter()
            .map(|mut r| {
                r.created_at = now - (STALE_DAYS + 1) * 24 * 3600 * 1000;
                r
            })
            .collect();
        let cands = candidates(&rows, now);
        assert_eq!(
            cands.len(),
            5,
            "五条互不相似又陈旧的事实各成一个候选：{cands:?}"
        );
        let verdicts: Vec<Verdict> = (1..=cands.len())
            .map(|idx| Verdict {
                idx,
                action: Action::Drop,
                text: None,
                reason: String::new(),
            })
            .collect();
        let notes = apply(&mut store, &cands, &verdicts, now);
        assert!(notes.iter().any(|n| n.contains("上限")), "{notes:?}");
        assert_eq!(store.list_facts(10).unwrap().len(), 5 - MAX_DECISIONS);
    }
}
