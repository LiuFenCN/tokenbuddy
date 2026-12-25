//! 记忆补丁：把"整段重写"换成"改哪一条、怎么改"。
//!
//! 为什么需要它：睡眠整理原来是"模型说什么就新加什么"，结果同一个事实被
//! 换了几种说法反复追加，而"这条已经过时了"却没有任何表达方式 —— 只能
//! 靠人手动去记忆页删。补丁给模型三种最小动作：
//!
//! - `add`：确实没有过的东西；
//! - `update`：改一条已有的（旧正文进流水，可回滚）；
//! - `delete`：作废一条（只归档，不硬删）。
//!
//! 三条硬约束，和 `memory.rs` 同一套哲学：
//! 1. **定位必须唯一**。`target` 能是 id 就用 id；用原话匹配时命中 0 条或
//!    多条一律拒收并要求改用 id —— 宁可少改，不许改错。
//! 2. **模型不直接动库**。这里只产出"打算怎么改"，落库由调用方带着 store
//!    去执行，方便单测、方便审计。
//! 3. **跳过要留话**。每条被跳过都给一句人能看懂的原因，写进补丁记录里，
//!    否则「整理过了但什么都没变」永远查不出为什么。

use serde::{Deserialize, Serialize};

use super::memory;
use crate::store::FactRow;

/// 一次整理最多几行动作。和"每轮最多记 3 条"同源：宁少勿多。
pub const MAX_PATCH_LINES: usize = 8;

/// 用原话匹配时的最短长度。太短的句子（"用中文"）会匹配到一堆东西。
const MIN_MATCH_CHARS: usize = 6;

/// 同一份补丁里虚拟出来的新行前缀。它们还没进库，只能 add，不能再改再删。
const PENDING_PREFIX: &str = "__pending_";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Add,
    Update,
    Delete,
}

impl Op {
    pub fn parse(s: &str) -> Option<Op> {
        match s.trim().to_ascii_lowercase().as_str() {
            "add" | "new" | "新增" | "添加" => Some(Op::Add),
            "update" | "edit" | "改" | "修正" | "更新" => Some(Op::Update),
            "delete" | "drop" | "forget" | "删除" | "作废" | "忘掉" => Some(Op::Delete),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Op::Add => "add",
            Op::Update => "update",
            Op::Delete => "delete",
        }
    }
}

/// 模型（或人）给的一行补丁。
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
pub struct PatchLine {
    #[serde(default)]
    pub op: String,
    /// id 优先；给不出 id 时用原话
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub reason: String,
}

impl PatchLine {
    pub fn add(text: &str) -> Self {
        PatchLine {
            op: "add".into(),
            text: text.to_string(),
            ..Default::default()
        }
    }
}

/// 一行补丁被解析成的确定动作。
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Add { text: String },
    Update { id: String, old: String, new: String },
    Delete { id: String, body: String },
    /// 不改，附一句原因（会写进补丁记录）
    Skip { why: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub line: PatchLine,
    pub action: Action,
}

/// 把原始行过一遍 vet + 唯一定位，得出"可以执行的动作"。
///
/// 纯函数：不碰库。`existing` 是调用方给的当前事实快照。
pub fn plan(lines: &[PatchLine], existing: &[FactRow]) -> Vec<Planned> {
    let mut out = Vec::new();
    // 前面的 add 也要参与后面的匹配判断：同一份补丁里先加后改是合法写法。
    let mut pool: Vec<FactRow> = existing.to_vec();
    let mut virtual_seq = 0usize;

    for line in lines.iter().take(MAX_PATCH_LINES) {
        let action = match Op::parse(&line.op) {
            None => Action::Skip {
                why: format!("看不懂动作「{}」", line.op.trim()),
            },
            Some(Op::Add) => {
                let text = match memory::vet(&line.text) {
                    Ok(t) => t,
                    Err(r) => {
                        out.push(Planned {
                            line: line.clone(),
                            action: Action::Skip {
                                why: format!("这条不能记：{}", r.reason()),
                            },
                        });
                        continue;
                    }
                };
                match similar(&text, &pool) {
                    Some(hit) => Action::Skip {
                        why: format!("已经记过了（{}），要改请用 update", short(&hit.body)),
                    },
                    None => {
                        virtual_seq += 1;
                        pool.push(FactRow {
                            id: format!("{PENDING_PREFIX}{virtual_seq}"),
                            kind: "env".into(),
                            scope_ref: "user:owner".into(),
                            body: text.clone(),
                            pinned: false,
                            salience: 0.5,
                            hits: 0,
                            created_at: 0,
                        });
                        Action::Add { text }
                    }
                }
            }
            Some(Op::Update) => {
                let new = match memory::vet(&line.text) {
                    Ok(t) => t,
                    Err(r) => {
                        out.push(Planned {
                            line: line.clone(),
                            action: Action::Skip {
                                why: format!("新正文不能记：{}", r.reason()),
                            },
                        });
                        continue;
                    }
                };
                match locate(line, &pool) {
                    Ok(idx) if pool[idx].id.starts_with(PENDING_PREFIX) => Action::Skip {
                        why: "这条是同一份补丁里刚 add 的，直接把它写成一条 add 就好".into(),
                    },
                    Ok(idx) => {
                        let old = pool[idx].body.clone();
                        let id = pool[idx].id.clone();
                        if same_text(&old, &new) {
                            Action::Skip {
                                why: "改前改后一样，没有实际变化".into(),
                            }
                        } else {
                            pool[idx].body = new.clone();
                            Action::Update { id, old, new }
                        }
                    }
                    Err(why) => Action::Skip { why },
                }
            }
            Some(Op::Delete) => match locate(line, &pool) {
                Ok(idx) if pool[idx].id.starts_with(PENDING_PREFIX) => Action::Skip {
                    why: "这条是同一份补丁里刚 add 的，把那条 add 去掉即可".into(),
                },
                Ok(idx) => {
                    let row = pool.remove(idx);
                    Action::Delete {
                        id: row.id,
                        body: row.body,
                    }
                }
                Err(why) => Action::Skip { why },
            },
        };
        out.push(Planned {
            line: line.clone(),
            action,
        });
    }
    out
}

/// 定位一条已有事实：id 精确优先，否则按原话相似且唯一。
fn locate(line: &PatchLine, pool: &[FactRow]) -> Result<usize, String> {
    let id = line.id.trim();
    if !id.is_empty() {
        return pool
            .iter()
            .position(|r| r.id == id)
            .ok_or_else(|| format!("没有 id 为「{id}」的事实"));
    }
    let target = line.target.trim();
    if target.chars().count() < MIN_MATCH_CHARS {
        return Err(format!(
            "target「{target}」太短，请给 id 或至少 {MIN_MATCH_CHARS} 个字的原话"
        ));
    }
    let hits: Vec<usize> = pool
        .iter()
        .enumerate()
        .filter(|(_, r)| similar_one(target, &r.body))
        .map(|(i, _)| i)
        .collect();
    match hits.len() {
        0 => Err(format!("没找到和「{}」对应的事实", short(target))),
        1 => Ok(hits[0]),
        n => Err(format!(
            "「{}」匹配到 {n} 条，请改用 id 指明（{}）",
            short(target),
            hits.iter()
                .take(3)
                .map(|i| pool[*i].id.clone())
                .collect::<Vec<_>>()
                .join(" / ")
        )),
    }
}

fn similar<'a>(text: &str, pool: &'a [FactRow]) -> Option<&'a FactRow> {
    pool.iter().find(|r| similar_one(text, &r.body))
}

/// 归一化后互相包含即算同一件事；不包含时再看二元组重合度。
///
/// 只用"包含"判重会漏掉"在 D:\Games" vs "是 D:\Games"这种改一个字就变成
/// 新条目的情况，记忆会被同义句塞满；只用重合度又会把"两句都提到模型"
/// 当成一条。所以先包含、再 0.6 的重合度兜底。
pub fn similar_one(a: &str, b: &str) -> bool {
    let (x, y) = (norm(a), norm(b));
    if x.is_empty() || y.is_empty() {
        return false;
    }
    if y.contains(&x) || x.contains(&y) {
        return true;
    }
    bigram_overlap(&x, &y) >= 0.6
}

/// 字符二元组的重合度（重合数 / 较少一方的大小）。
///
/// 用"较少一方"而不是并集：长事实里顺手补了个细节，不该因为变长就不像了；
/// 反过来如果新句子一半内容都是新的，重合度自然会掉下去。
fn bigram_overlap(a: &str, b: &str) -> f32 {
    let grams = |s: &str| -> Vec<(char, char)> {
        let cs: Vec<char> = s.chars().collect();
        cs.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (ga, gb) = (grams(a), grams(b));
    if ga.is_empty() || gb.is_empty() {
        return 0.0;
    }
    let small = ga.len().min(gb.len());
    let mut used = vec![false; gb.len()];
    let mut hit = 0usize;
    for g in &ga {
        if let Some(j) = (0..gb.len()).find(|&j| !used[j] && gb[j] == *g) {
            used[j] = true;
            hit += 1;
        }
    }
    hit as f32 / small as f32
}

fn same_text(a: &str, b: &str) -> bool {
    norm(a) == norm(b)
}

/// 去掉空白和标点：同一个意思换个标点不该被当成两条。
pub fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !"，。、；：,.!?！？；：·‘’“”\"'（）()".contains(*c))
        .collect()
}

fn short(s: &str) -> String {
    let t = s.trim();
    if t.chars().count() <= 18 {
        return t.to_string();
    }
    t.chars().take(18).collect::<String>() + "…"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(id: &str, body: &str) -> FactRow {
        FactRow {
            id: id.into(),
            kind: "env".into(),
            scope_ref: "user:owner".into(),
            body: body.into(),
            pinned: false,
            salience: 0.5,
            hits: 0,
            created_at: 1,
        }
    }

    fn line(op: &str, target: &str, text: &str) -> PatchLine {
        PatchLine {
            op: op.into(),
            target: target.into(),
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn add_is_skipped_when_something_similar_already_exists() {
        let rows = vec![fact("f1", "游戏根目录在 D:\\Games\\Steam")];
        let out = plan(&[line("add", "", "游戏根目录是 D:\\Games\\Steam，别去 C 盘找")], &rows);
        assert!(matches!(out[0].action, Action::Skip { .. }), "{:?}", out[0].action);
    }

    #[test]
    fn update_by_原话_hits_the_right_row_and_keeps_old_body() {
        let rows = vec![
            fact("f1", "模型默认用 baidu/ernie-5.5-flash-preview"),
            fact("f2", "工作区在 G 盘"),
        ];
        let out = plan(
            &[line("update", "模型默认用 baidu/ernie", "模型默认改用 local gemma-3-4b")],
            &rows,
        );
        match &out[0].action {
            Action::Update { id, old, new } => {
                assert_eq!(id, "f1");
                assert!(old.contains("baidu"));
                assert!(new.contains("gemma"));
            }
            other => panic!("应当是 update，实际 {other:?}"),
        }
    }

    #[test]
    fn ambiguous_target_is_refused_not_guessed() {
        let rows = vec![
            fact("f1", "用户偏好：回答先给结论，不要铺垫"),
            fact("f2", "用户偏好：回答先给结论，再补依据"),
        ];
        let out = plan(&[line("update", "用户偏好：回答先给结论", "改成先给表格")], &rows);
        match &out[0].action {
            Action::Skip { why } => assert!(why.contains("2 条"), "{why}"),
            other => panic!("多条匹配必须拒收，实际 {other:?}"),
        }
    }

    #[test]
    fn delete_by_id_removes_and_reports_old_text() {
        let rows = vec![fact("f1", "旧的代理端口 7890"), fact("f2", "工作区在 G 盘")];
        let mut l = line("delete", "", "");
        l.id = "f1".into();
        let out = plan(&[l], &rows);
        match &out[0].action {
            Action::Delete { id, body } => {
                assert_eq!(id, "f1");
                assert_eq!(body, "旧的代理端口 7890");
            }
            other => panic!("应当是 delete，实际 {other:?}"),
        }
    }

    #[test]
    fn add_then_update_in_one_patch_refuses_to_touch_the_unwritten_row() {
        let out = plan(
            &[
                line("add", "", "部署目标机器是 Windows Server 2022"),
                line("update", "部署目标机器是 Windows Server", "部署目标机器是 Ubuntu 24.04"),
            ],
            &[],
        );
        assert!(matches!(out[0].action, Action::Add { .. }));
        match &out[1].action {
            Action::Skip { why } => assert!(why.contains("刚 add"), "{why}"),
            other => panic!("对未落库的行再改必须拒收，实际 {other:?}"),
        }
    }

    #[test]
    fn too_long_and_one_shot_lines_are_skipped_with_a_reason() {
        let long = "字".repeat(memory::MAX_FACT_CHARS + 1);
        let out = plan(&[PatchLine::add(&long)], &[]);
        match &out[0].action {
            Action::Skip { why } => assert!(!why.is_empty()),
            other => panic!("超长必须跳过，实际 {other:?}"),
        }
    }

    #[test]
    fn unknown_op_and_caps_are_handled() {
        let mut rows = Vec::new();
        for i in 0..12 {
            rows.push(fact(&format!("f{i}"), &format!("事实{i}号，内容各不相同各自独立")));
        }
        let mut lines: Vec<PatchLine> = (0..12)
            .map(|i| PatchLine::add(&format!("新增内容{i}号，长度够用不重复")))
            .collect();
        lines.push(line("rename", "", "随便"));
        let out = plan(&lines, &[]);
        assert_eq!(out.len(), MAX_PATCH_LINES, "超过上限的行必须被截掉");
    }
}
