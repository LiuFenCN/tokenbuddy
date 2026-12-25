//! 两层验收。
//!
//! **硬校验** = 代码判。规则写成可序列化字符串，进 DB / JSON 都不变形：
//!
//! | 规则 | 含义 |
//! |---|---|
//! | `nonempty` | 正文非空 |
//! | `minChars:200` | 正文字数下限 |
//! | `match:/https?:\/\//` | 正则必须命中 |
//! | `minItems:3` | 产出物数量下限 |
//! | `containsAll:来源\|口径` | 关键词必须全部出现 |
//!
//! 未知规则一律判失败。**宁可卡住，也不要静默放过** —— 静默放过的校验等于没有校验，
//! 而且会让你误以为有。
//!
//! **软校验** = LLM 对照标准打分，见 [`SoftReviewer`]。

use futures::future::BoxFuture;
use regex::Regex;

use crate::domain::entity::{
    AcceptanceCriteria, CriterionKind, ReviewIssue, Severity, Task, TaskResult,
};

#[derive(Debug, Clone, PartialEq)]
pub struct HardCheckResult {
    pub ok: bool,
    pub failures: Vec<ReviewIssue>,
}

/// 判定单条硬规则。返回 `(是否通过, 人话说明)`。
pub fn evaluate_hard_rule(spec: &str, result: &TaskResult) -> (bool, String) {
    let (head, arg) = match spec.find(':') {
        Some(i) => (spec[..i].trim(), spec[i + 1..].to_string()),
        None => (spec.trim(), String::new()),
    };
    let text = result.flat_text();

    match head {
        "nonempty" => (
            !text.trim().is_empty(),
            if text.trim().is_empty() {
                "输出为空".into()
            } else {
                "输出非空".into()
            },
        ),

        "minChars" => match parse_usize(&arg) {
            Some(n) => {
                let len = text.chars().count();
                (len >= n, format!("正文 ≥ {n} 字（实际 {len}）"))
            }
            None => (false, format!("minChars 参数非法：{arg}")),
        },

        "match" => match Regex::new(&arg) {
            Ok(re) => {
                // 同一份 JSON 写成紧凑格式或美化格式，是排版差异，不是内容差异。
                // 真机 T02：规则要求 `"name":"tokenbuddy"`，模型写的合法 JSON
                // 带空格和换行，硬校验连续三次判失败，文件却完全正确。
                // 原样匹配不上时，再按“去掉字符串外空白”的版本来一次。
                let hit =
                    re.is_match(&text) || re.is_match(&strip_whitespace_outside_strings(&text));
                (hit, format!("命中 /{arg}/：{hit}"))
            }
            Err(e) => (false, format!("正则非法 /{arg}/：{e}")),
        },

        "minItems" => match parse_usize(&arg) {
            Some(n) => {
                let len = result.artifacts.len();
                (len >= n, format!("产出物 ≥ {n} 项（实际 {len}）"))
            }
            None => (false, format!("minItems 参数非法：{arg}")),
        },

        "containsAll" => {
            let words: Vec<&str> = arg
                .split('|')
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .collect();
            if words.is_empty() {
                return (false, "containsAll 没有给出关键词".into());
            }
            let missing: Vec<&str> = words
                .iter()
                .copied()
                .filter(|w| !text.contains(w))
                .collect();
            (
                missing.is_empty(),
                if missing.is_empty() {
                    format!("包含全部 {} 个关键词", words.len())
                } else {
                    format!("缺少关键词：{}", missing.join("、"))
                },
            )
        }

        _ => (
            false,
            format!("未知校验规则：{spec}（宁可卡住也不静默放过）"),
        ),
    }
}

fn parse_usize(s: &str) -> Option<usize> {
    s.trim().parse::<usize>().ok()
}

/// 去掉字符串字面量之外的空白。只用于让 `match` 规则不因 JSON 缩进/
/// 空格写法不同而误杀；原样文本先匹配一次，这里只是兜底。
fn strip_whitespace_outside_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if !ch.is_whitespace() {
            out.push(ch);
        }
    }
    out
}

pub fn run_hard_checks(criteria: &AcceptanceCriteria, result: &TaskResult) -> HardCheckResult {
    let mut failures = Vec::new();
    for c in criteria.iter().filter(|c| c.kind == CriterionKind::Hard) {
        let (ok, detail) = evaluate_hard_rule(&c.check, result);
        if !ok {
            failures.push(ReviewIssue {
                criterion_id: Some(c.id.clone()),
                severity: if c.is_required() {
                    Severity::Blocker
                } else {
                    Severity::Major
                },
                message: format!("硬校验未过：{} —— {detail}", c.check),
                // 打回必须带改法。只说"不行"，子 Agent 只能重头猜，等于烧两遍钱
                suggestion: Some("按规则补齐后重新提交，不需要重写全部内容".into()),
            });
        }
    }
    HardCheckResult {
        ok: failures.is_empty(),
        failures,
    }
}

/* ================================================================== *
 * 软校验
 * ================================================================== */

#[derive(Debug, Clone)]
pub struct SoftReviewInput<'a> {
    pub task: &'a Task,
    pub result: &'a TaskResult,
    pub attempt: u32,
    /// 上一次打回的意见。第二版要比第一版进步，得让它知道上次错在哪
    pub prior_issues: &'a [ReviewIssue],
    /// 这一轮真正注进写手 prompt 的经验 `(id, 正文)`。
    /// 空 = 这轮压根没用经验，评审不必回答"有没有用上"。
    pub lessons: &'a [(String, String)],
}

/// 评审对一条注入经验的判断。
///
/// 只回答"写出来的东西里有没有这条经验的痕迹"，不评经验好坏 ——
/// 这条信号的作用是给召回排序一只眼睛（`memory_recalls.adopted`），
/// 一旦让模型顺手评"这经验好不好"，它就会开始偏向自己写过的经验。
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedLesson {
    pub id: String,
    /// true = 有痕迹；false = 明确没用上
    pub applied: bool,
    /// 一句话依据（哪句话体现了它）。空串允许 —— 不逼模型编证据
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SoftReviewOutput {
    pub score: f64,
    pub issues: Vec<ReviewIssue>,
    pub rationale: String,
    /// 对注入经验的判断。**空 = 没观测到**（不写 adopted，保持 NULL），
    /// 不能当成"全都没用上" —— 那是静默把权重打到地板。
    pub applied: Vec<AppliedLesson>,
}

pub trait SoftReviewer: Send + Sync {
    fn review<'a>(&'a self, input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput>;
}

/// 演示用软校验器：不打模型，纯启发式。
///
/// 真实实现换成 LLM + acceptance_criteria 打分，接口不变 ——
/// 这样在没接模型之前，整条打回链路就能先跑通并被自动测试覆盖。
pub struct MockSoftReviewer;

fn flat_len(r: &TaskResult) -> usize {
    r.flat_text().chars().count()
}

impl SoftReviewer for MockSoftReviewer {
    fn review<'a>(&'a self, input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput> {
        Box::pin(async move {
            let soft: Vec<_> = input
                .task
                .acceptance
                .iter()
                .filter(|c| c.kind == CriterionKind::Soft)
                .collect();

            // 短但交了产出物（如核对清单）不算单薄；又短又空手才是提纲
            let thin = flat_len(input.result) < 220 && input.result.artifacts.is_empty();

            if thin && input.attempt == 1 {
                return SoftReviewOutput {
                    score: 58.0,
                    issues: soft
                        .first()
                        .map(|c| {
                            vec![ReviewIssue {
                                criterion_id: Some(c.id.clone()),
                                severity: Severity::Major,
                                message: format!("内容单薄，未满足：{}", c.check),
                                suggestion: Some(
                                    "补充数据来源与口径说明，至少给出一级/二级市场的区分".into(),
                                ),
                            }]
                        })
                        .unwrap_or_default(),
                    rationale: "缺少论证细节，像提纲而非结论。".into(),
                    applied: Vec::new(),
                };
            }

            SoftReviewOutput {
                score: 86.0,
                issues: Vec::new(),
                rationale: if soft.is_empty() {
                    "无软性要求，形式合规。".into()
                } else {
                    "逐条对照验收标准，均有覆盖。".into()
                },
                applied: Vec::new(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::{Artifact, TaskResult};

    fn rich() -> TaskResult {
        TaskResult::new("这是一段足够长的正文，用来通过字数校验。")
            .with_artifact(Artifact::url("来源A", "https://a.example/x"))
            .with_artifact(Artifact::url("来源B", "https://b.example/y"))
            .with_artifact(Artifact::url("来源C", "https://c.example/z"))
    }

    #[test]
    fn min_items_counts_artifacts() {
        assert!(evaluate_hard_rule("minItems:3", &rich()).0);
        assert!(!evaluate_hard_rule("minItems:4", &rich()).0);
    }

    #[test]
    fn match_uses_regex_not_string_equality() {
        assert!(evaluate_hard_rule(r"match:https?://[a-z]+\.example", &rich()).0);
        assert!(!evaluate_hard_rule("match:^绝不可能匹配$", &rich()).0);
    }

    #[test]
    fn match_tolerates_json_pretty_printing() {
        // 真机 T02：文件是合法 JSON，只是带空格和换行，
        // 规则要求紧凑写法 `"name":"tokenbuddy"`，不能因此判失败。
        let r = TaskResult::new(
            "已写入，文件内容：{\n  \"name\": \"tokenbuddy\",\n  \"version\": \"0.1.0\",\n  \"features\": [\n    \"files\",\n    \"search\",\n    \"shell\"\n  ]\n}",
        );
        assert!(evaluate_hard_rule(
            r#"match:.*"name":"tokenbuddy".*"version":"0.1.0".*"features":\["files","search","shell"\]"#,
            &r
        )
        .0);
    }

    #[test]
    fn contains_all_reports_the_missing_ones() {
        let r = TaskResult::new("正文里有来源但没有那个词");
        let (ok, detail) = evaluate_hard_rule("containsAll:来源|口径", &r);
        assert!(!ok);
        assert!(
            detail.contains("口径"),
            "失败说明必须点名缺哪个词，否则没法改：{detail}"
        );
    }

    #[test]
    fn unknown_rule_fails_closed() {
        let (ok, detail) = evaluate_hard_rule("checkVibes:good", &rich());
        assert!(!ok, "未知规则必须判失败 —— 静默放过等于没有校验");
        assert!(detail.contains("未知"));
    }

    #[test]
    fn bad_regex_fails_instead_of_panicking() {
        let (ok, detail) = evaluate_hard_rule("match:([unclosed", &rich());
        assert!(!ok);
        assert!(detail.contains("正则非法"));
    }

    #[test]
    fn chinese_counts_by_chars_not_bytes() {
        // 中文按字节算会让"字数"虚高 3 倍，规则形同虚设
        let r = TaskResult::new("一二三四五");
        assert!(evaluate_hard_rule("minChars:5", &r).0);
        assert!(!evaluate_hard_rule("minChars:6", &r).0);
    }

    #[tokio::test]
    async fn thin_first_draft_gets_rejected_but_second_passes() {
        let reviewer = MockSoftReviewer;
        let mut task = Task::new(&crate::domain::ids::RunId::from_raw("r"), "t", "g", 0);
        task.acceptance = vec![crate::domain::entity::AcceptanceCriterion::soft(
            "d1",
            "三段式",
            2.0,
        )];

        let thin = TaskResult::new("太短");
        let out1 = reviewer
            .review(SoftReviewInput {
                task: &task,
                result: &thin,
                attempt: 1,
                prior_issues: &[],
                lessons: &[],
            })
            .await;
        assert_eq!(out1.score, 58.0);

        let out2 = reviewer
            .review(SoftReviewInput {
                task: &task,
                result: &thin,
                attempt: 2,
                prior_issues: &out1.issues,
                lessons: &[],
            })
            .await;
        assert_eq!(out2.score, 86.0);
    }
}
