//! 真·软校验：让模型对着验收标准打分。
//!
//! `MockSoftReviewer` 只看长度（<220 字就算单薄），这在演示里够用，
//! 真跑起来则是个灾难：把"短但准确"的核对结论判死，把"长但跑题"的稿子判活。
//! 长度不是质量的代理指标，差得还很远。
//!
//! 两个必须守住的设计：
//!
//! 1. **打分必须先给分档口径。** 只给一句"打分 0-100"，模型会本能地打 85 ——
//!    于是所有东西都恰好在通过线附近晃，看不出任何差别。
//! 2. **解析失败不许当 0 分。** 0 分会触发打回 → 重做 → 再解析失败 → 升级人工，
//!    整条链路被一个 JSON 格式问题烧穿。降级到启发式才是止损。

use std::sync::Arc;

use futures::future::BoxFuture;

use super::llm::{extract_json, ChatBackend, ChatRequest};
use super::review::{MockSoftReviewer, SoftReviewInput, SoftReviewOutput, SoftReviewer};
use crate::domain::entity::{Artifact, CriterionKind, ReviewIssue, Severity};

/// 交付正文塞进 prompt 的上限。超了截断 —— 一份几万字的稿子塞进去，
/// 光这一项就能把上下文吃满，而验收真正需要看的是结论与结构，不是全文。
const MAX_RESULT_CHARS: usize = 6000;

pub struct LlmSoftReviewer {
    backend: Arc<dyn ChatBackend>,
    /// 模型输出不是合法 JSON 时用它兜底，保证永远返回一个分数
    fallback: MockSoftReviewer,
}

impl LlmSoftReviewer {
    pub fn new(backend: Arc<dyn ChatBackend>) -> Self {
        LlmSoftReviewer {
            backend,
            fallback: MockSoftReviewer,
        }
    }

    fn system_prompt() -> &'static str {
        r#"你是「主助理」的验收模块。你要对照任务目标与验收标准，给一份交付打分。

## 打分口径（必须严格对照，不要一律打 85）
- 90~100：完全达标，可以直接交给用户，无需修改。
- 75~89：达标，只有不影响使用的小瑕疵。
- 60~74：有明显缺口（漏了一部分要求、论证不成立、格式不符），需要返工。
- 0~59：没完成任务，或内容与目标无关。

## 打分的硬规矩
1. 只依据交付内容和验收标准打分，不要因为"写得长"或"用词专业"而加分。
2. 交付里自称"已核实""已确认"但没有说明依据的，不算满足"有依据"类标准。
3. 明确标注"待核实"的地方，只要标注了，就不扣分 —— 诚实说明不确定性是正确的做法。
4. 每条不达标的标准都要给出 issue，并在 suggestion 里写**具体怎么改**。
   只写"内容不够"，子 Agent 只能重头猜，等于烧两遍钱。

## 输出
只输出一个 JSON 对象，不要解释、不要代码围栏：
{"score":78,"rationale":"一句话说明为什么是这个分","issues":[{"severity":"major","message":"缺什么","suggestion":"怎么补"}],"applied":[{"id":"经验 id","applied":true,"evidence":"交付里体现它的原话片段"}]}
severity 只能是 blocker / major / minor。没问题时 issues 给空数组。

## 注入的经验有没有被用上（顺手看一眼，不要额外翻找）
user 消息里若有一段「## 本轮注入的经验」，逐条判断**这份交付里有没有它的痕迹**：
- 有明确痕迹（做法、结论、注意事项确实照它来了）→ applied=true，evidence 抄交付里体现它的那一句。
- 明确没体现（交付的做法与它相反，或压根没涉及）→ applied=false，evidence 可留空。
- 判断不了（交付太小、太泛，看不出）→ **这条不要写**。宁缺勿错：把"看不出"写成 false，
  等于给这条经验记一笔"没用"，它的排序会一路跌下去。
只判断"有没有痕迹"，不要评"这条经验好不好" —— 你在验收，不是在做经验评审。
没有注入经验时，applied 给空数组。"#
    }

    fn build_user_prompt(&self, input: &SoftReviewInput<'_>) -> String {
        let mut s = String::new();

        s.push_str("## 任务\n");
        s.push_str(&format!(
            "标题：{}\n目标：{}\n",
            input.task.title, input.task.goal
        ));

        s.push_str("\n## 验收标准\n");
        if input.task.acceptance.is_empty() {
            s.push_str("（无显式标准，按「是否真正完成目标」判断）\n");
        } else {
            for c in &input.task.acceptance {
                let tag = match c.kind {
                    CriterionKind::Hard => "硬",
                    CriterionKind::Soft => "软",
                };
                s.push_str(&format!("- [{tag}] {}\n", c.check));
            }
        }

        s.push_str("\n## 交付内容\n");
        s.push_str(&format!("摘要：{}\n", input.result.summary));
        if !input.result.artifacts.is_empty() {
            s.push_str("产出物：\n");
            for a in &input.result.artifacts {
                s.push_str(&format!("- [{}] {}：{}\n", kind_str(a), a.label, a.value));
            }
        } else {
            s.push_str("产出物：无\n");
        }

        if input.attempt > 1 && !input.prior_issues.is_empty() {
            s.push_str(&format!(
                "\n## 这是第 {} 版，上一版被指出过这些问题\n",
                input.attempt
            ));
            for i in input.prior_issues {
                s.push_str(&format!("- {}", i.message));
                if let Some(h) = &i.suggestion {
                    s.push_str(&format!("（要求：{h}）"));
                }
                s.push('\n');
            }
            s.push_str("请判断这些问题是否真的补上了。**补上了就别再提同样的问题** ——\n");
            s.push_str("反复拿同一条打回，会让子 Agent 陷入改不动的死循环。\n");
        }

        let truncated: String = s.chars().take(MAX_RESULT_CHARS).collect();

        // 注入的经验段**放在截断之后**：交付正文一长（6000 字上限），
        // 先写再截会把它整段吃掉 —— 而这一段恰恰是本次要问的东西。
        // 顺序在 prompt 里稍靠后不影响判断，缺失才会让采纳信号永远为空。
        let mut out = truncated;
        if input.lessons.is_empty() {
            out.push_str("\n## 本轮注入的经验\n（这一轮没用上任何经验，applied 给空数组）\n");
        } else {
            out.push_str("\n## 本轮注入的经验\n");
            for (id, body) in input.lessons {
                let one = body.replace('\n', " ");
                out.push_str(&format!("- [{id}] {one}\n"));
            }
        }
        out
    }

    /// `known` 是这轮真正注入的经验 `(id, 正文)`；只认这个名单里的 id ——
    /// 模型偶尔会把 id 编错/写成一个不存在的号，写库时那是脏数据。
    fn parse_output(raw: &str, known: &[(String, String)]) -> Result<SoftReviewOutput, String> {
        let json = extract_json(raw).ok_or("输出里找不到 JSON")?;
        let v: serde_json::Value =
            serde_json::from_str(&json).map_err(|e| format!("JSON 结构不符：{e}"))?;

        let score = v["score"]
            .as_f64()
            .or_else(|| v["score"].as_str().and_then(|s| s.trim().parse().ok()))
            .ok_or("缺少 score")?;

        let issues = v["issues"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|i| {
                        let message = i["message"].as_str()?.trim();
                        if message.is_empty() {
                            return None;
                        }
                        Some(ReviewIssue {
                            criterion_id: i["criterionId"].as_str().map(str::to_string),
                            severity: match i["severity"]
                                .as_str()
                                .unwrap_or("major")
                                .to_lowercase()
                                .as_str()
                            {
                                "blocker" => Severity::Blocker,
                                "minor" => Severity::Minor,
                                _ => Severity::Major,
                            },
                            message: message.to_string(),
                            suggestion: i["suggestion"].as_str().map(str::to_string),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let applied = v["applied"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        let id = a["id"].as_str()?.trim().to_string();
                        if !known.iter().any(|(k, _)| k == &id) {
                            return None;
                        }
                        Some(super::review::AppliedLesson {
                            id,
                            applied: a["applied"].as_bool().unwrap_or(false),
                            evidence: a["evidence"].as_str().unwrap_or("").trim().to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(SoftReviewOutput {
            score: score.clamp(0.0, 100.0),
            issues,
            rationale: v["rationale"].as_str().unwrap_or("").to_string(),
            applied,
        })
    }
    /// 第二次只问"有没有痕迹"的窄问题。
    ///
    /// 为什么值得再花一次小调用：主验收 prompt 里同时有打分口径、问题清单、六个字段，
    /// 2B 级模型（实测 gemma-4-e2b）经常把 `applied` **整段省掉** —— 于是 adopted
    /// 永远是 NULL，对账面板上有 6 条注入、0 条观测，等于没信号。
    /// 这一次只问一件事、只给两行格式，命中率完全不同。
    /// 从经验正文里取出"值得看痕迹"的那一段。
    ///
    /// 经验正文是「这轮：被打回时卡在……。最后被采纳的是：……」这种叙事。问模型
    /// "这篇叙述有没有痕迹"，它只会答 false —— 叙述不是做法，没法在交付里出现。
    /// 真正可能留痕的是「最后被采纳的是」后面那句做法，优先取它。
    fn trace_text(body: &str) -> String {
        let t = body.trim();
        let tail = t.rfind("最后被采纳的是：").map(|i| &t[i..]);
        let src = tail.unwrap_or(t).trim();
        src.chars().take(200).collect()
    }

    fn applied_probe_prompt(&self, input: &SoftReviewInput<'_>) -> Option<String> {
        if input.lessons.is_empty() {
            return None;
        }
        let mut s = String::new();
        s.push_str(
            "下面是一次任务的交付摘要。请逐条判断「这些做法」有没有在这份交付里留下痕迹。\n\n",
        );
        s.push_str("## 经验里的做法\n");
        for (id, body) in input.lessons {
            s.push_str(&format!(
                "- [{id}] {}\n",
                Self::trace_text(body).replace('\n', " ")
            ));
        }
        s.push_str("\n## 交付摘要\n");
        let summary: String = input.result.summary.chars().take(1200).collect();
        s.push_str(&summary);
        s.push_str(
            "\n\n## 输出\n只输出一个 JSON 对象：\n\
             {\"applied\":[{\"id\":\"上面每个 id\",\"applied\":true,\"evidence\":\"交付里体现它的原句\"}]}\n\
             **上面每一条都必须出现一次**：\n\
             - 有痕迹 → true：交付里出现了和这条做法同类的信息或同样的做法（**措辞不同也算**），\n\
               evidence 抄交付里的原句；\n\
             - 没痕迹 → false，evidence 留空字符串；\n\
             - 交付里完全没有相关内容的线索时，宁可 false —— 这一栏问的是「痕迹」不是「质量」。\n\
             不要省略任何一条，不要解释，**也不要写思考过程**：直接从 { 开始写出 JSON。",
        );
        Some(s)
    }

    /// 只解析 `applied`，其余字段一律不管。
    fn parse_applied_probe(
        raw: &str,
        known: &[(String, String)],
    ) -> Vec<super::review::AppliedLesson> {
        let Some(json) = extract_json(raw) else {
            return Vec::new();
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) else {
            return Vec::new();
        };
        v["applied"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        let id = a["id"].as_str()?.trim().to_string();
                        if !known.iter().any(|(k, _)| k == &id) {
                            return None;
                        }
                        Some(super::review::AppliedLesson {
                            id,
                            applied: a["applied"].as_bool().unwrap_or(false),
                            evidence: a["evidence"].as_str().unwrap_or("").trim().to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl SoftReviewer for LlmSoftReviewer {
    fn review<'a>(&'a self, input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput> {
        Box::pin(async move {
            let req = ChatRequest {
                system: Self::system_prompt().to_string(),
                messages: vec![super::llm::ChatMessage::user(
                    self.build_user_prompt(&input),
                )],
                json: true,
                max_tokens: Some(800),
                // 验收只看交付内容，不给工具 —— 让验收员能自己去找证据，
                // 它就会开始"补一份更合规的材料"再打高分
                tools: Vec::new(),
                tool_choice: None,
            };

            let mut output = match self.backend.complete(&req).await {
                Ok(out) => match Self::parse_output(&out.text, input.lessons) {
                    Ok(o) => o,
                    Err(_) => {
                        // 打分器坏了不等于交付坏了。降级到启发式，让链路继续走，
                        // 而不是把一份可能合格的交付判成 0 分炸掉整条链
                        self.fallback.review(fresh_input(&input)).await
                    }
                },
                // 网络/额度问题同理：不该让子 Agent 因为"验收员掉线"而背上打回记录
                Err(_) => self.fallback.review(fresh_input(&input)).await,
            };

            // 第一遍没答全的采纳判断，用一个"只问这一件事"的窄调用补齐。
            // 缺一条就少一个观测点，而 adopted 正是排序因子唯一缺的证据来源。
            tracing::debug!(
                "验收开始：注入经验 {} 条，主验收答了 {} 条",
                input.lessons.len(),
                output.applied.len()
            );
            let missing: Vec<String> = input
                .lessons
                .iter()
                .map(|(id, _)| id.clone())
                .filter(|id| !output.applied.iter().any(|a| &a.id == id))
                .collect();
            if !missing.is_empty() {
                if let Some(prompt) = self.applied_probe_prompt(&input) {
                    let probe = ChatRequest {
                        system: "你在核对经验有没有被用上。只输出 JSON，不要解释。".to_string(),
                        messages: vec![super::llm::ChatMessage::user(prompt)],
                        json: true,
                        // gemma-4-e2b 这类模型的思考过程也吃 completion token：
                        // 给 300 时实测 297 个 token 全是 reasoning_content，正文为空
                        // （finish_reason=length）。留足额度才问得出答案。
                        max_tokens: Some(900),
                        tools: Vec::new(),
                        tool_choice: None,
                    };
                    match self.backend.complete(&probe).await {
                        Ok(out) => {
                            let found = Self::parse_applied_probe(&out.text, input.lessons);
                            let ids: Vec<String> = found
                                .iter()
                                .filter(|a| missing.contains(&a.id))
                                .map(|a| a.id.clone())
                                .collect();
                            output
                                .applied
                                .extend(found.into_iter().filter(|a| missing.contains(&a.id)));
                            if ids.is_empty() {
                                tracing::warn!(
                                    "采纳信号补问仍没答出任何一条（缺 {} 条），这些行保持未观测",
                                    missing.len()
                                );
                            } else {
                                tracing::info!(
                                    "采纳信号补问：主验收漏了 {} 条，补回 {} 条（{}）",
                                    missing.len(),
                                    ids.len(),
                                    ids.join(", ")
                                );
                            }
                        }
                        Err(e) => tracing::warn!(
                            "采纳信号补问调用失败（不影响验收）：缺 {} 条｜{e}",
                            missing.len()
                        ),
                    }
                }
            }

            output
        })
    }
}

/// 复制一份输入（字段全是引用，不复制正文）。
///
/// 用途：降级到启发式时 `SoftReviewInput` 会被 move 走，而后面还要用它补问采纳信号。
/// 直接 clone 正文代价大，这里只重建一层引用壳。
fn fresh_input<'a>(i: &SoftReviewInput<'a>) -> SoftReviewInput<'a> {
    SoftReviewInput {
        task: i.task,
        result: i.result,
        attempt: i.attempt,
        prior_issues: i.prior_issues,
        lessons: i.lessons,
    }
}

fn kind_str(a: &Artifact) -> String {
    serde_json::to_value(a.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "text".into())
}

/// 给执行器 prompt 用的规则人话翻译。
///
/// 把 `minItems:2` 原样丢给模型，它并不知道这是"产出物至少两条"；
/// 而它不知道规则含义，就必然按自己的理解交付，然后被打回 —— 一来一回白烧两轮。
pub fn describe_hard_rule(spec: &str) -> String {
    let (head, arg) = match spec.find(':') {
        Some(i) => (spec[..i].trim(), spec[i + 1..].trim()),
        None => (spec.trim(), ""),
    };
    match head {
        "nonempty" => "必须给出非空内容".to_string(),
        "minChars" => format!("正文加上产出物至少 {arg} 个字符"),
        "minItems" => format!("必须给出至少 {arg} 项产出物（artifacts 数组长度 ≥ {arg}）"),
        "containsAll" => format!(
            "正文中必须出现这些词：{}",
            arg.split('|').collect::<Vec<_>>().join("、")
        ),
        "match" => format!("正文必须匹配正则 {arg}"),
        other => format!("满足规则 {other}"),
    }
}

/// 未使用的 import 兜底（json! 会在新增字段时用到，先显式标记）
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::llm::ScriptedBackend;
    use crate::domain::entity::{AcceptanceCriterion, Artifact, Task, TaskResult};
    use crate::domain::ids::RunId;

    fn make_task() -> Task {
        let mut t = Task::new(&RunId::from_raw("r"), "成稿", "写三段式简报", 0);
        t.acceptance = vec![
            AcceptanceCriterion::hard("h1", "minItems:2"),
            AcceptanceCriterion::soft("s1", "结论有数据支撑", 2.0),
        ];
        t
    }

    fn rich() -> TaskResult {
        TaskResult::new("正文".repeat(200))
            .with_artifact(Artifact::url("来源A", "https://a.example"))
            .with_artifact(Artifact::url("来源B", "https://b.example"))
    }

    #[tokio::test]
    async fn model_score_is_used_when_json_is_valid() {
        let backend = Arc::new(ScriptedBackend::new(vec![
            r#"{"score":42,"rationale":"缺论证","issues":[{"severity":"major","message":"没有数据","suggestion":"补两条"}]}"#.into(),
        ]));
        let r = LlmSoftReviewer::new(backend);
        let task = make_task();
        let res = rich();
        let out = r
            .review(SoftReviewInput {
                task: &task,
                result: &res,
                attempt: 1,
                prior_issues: &[],
                lessons: &[],
            })
            .await;
        assert_eq!(out.score, 42.0);
        assert_eq!(out.issues.len(), 1);
        assert_eq!(out.issues[0].severity, Severity::Major);
        assert_eq!(out.issues[0].suggestion.as_deref(), Some("补两条"));
    }

    #[tokio::test]
    async fn missing_applied_is_recovered_by_a_narrow_probe() {
        // 真模型实测：主验收把 applied 整段省掉 → adopted 全 NULL。
        // 这里模拟同一个模型：第一遍只打分，第二遍（只问痕迹）给出判断。
        let backend = Arc::new(ScriptedBackend::new(vec![
            r#"{"score":86,"rationale":"达标","issues":[]}"#.into(),
            r#"{"applied":[{"id":"mem_1","applied":true,"evidence":"文末列了来源 A"}]}"#.into(),
        ]));
        let r = LlmSoftReviewer::new(backend);
        let task = make_task();
        let res = rich();
        let lessons = vec![("mem_1".to_string(), "写稿先列来源".to_string())];
        let out = r
            .review(SoftReviewInput {
                task: &task,
                result: &res,
                attempt: 1,
                prior_issues: &[],
                lessons: &lessons,
            })
            .await;
        assert_eq!(out.score, 86.0, "补问不该改分数");
        assert_eq!(
            out.applied.len(),
            1,
            "补问应把判断补回来：{:?}",
            out.applied
        );
        assert_eq!(out.applied[0].id, "mem_1");
        assert!(out.applied[0].applied);
        assert_eq!(out.applied[0].evidence, "文末列了来源 A");
    }

    #[test]
    fn applied_probe_ignores_ids_not_injected() {
        let known = vec![("mem_1".to_string(), "写稿先列来源".to_string())];
        let raw = r#"{"applied":[{"id":"mem_1","applied":false},
                       {"id":"mem_999","applied":true,"evidence":"编的"}]}"#;
        let got = LlmSoftReviewer::parse_applied_probe(raw, &known);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "mem_1");
        assert!(!got[0].applied);
    }

    #[tokio::test]
    async fn garbage_output_falls_back_instead_of_scoring_zero() {
        // 0 分会触发打回 → 重做 → 再坏 → 升级人工，一整条链被格式问题烧穿
        let backend = Arc::new(ScriptedBackend::new(vec!["我觉得还行".into()]));
        let r = LlmSoftReviewer::new(backend);
        let task = make_task();
        let res = rich();
        let out = r
            .review(SoftReviewInput {
                task: &task,
                result: &res,
                attempt: 1,
                prior_issues: &[],
                lessons: &[],
            })
            .await;
        assert!(out.score > 0.0, "解析失败不能当 0 分：{}", out.score);
        assert_eq!(out.score, 86.0, "应降级到 MockSoftReviewer 的判定");
    }

    #[tokio::test]
    async fn score_as_string_is_tolerated() {
        let backend = Arc::new(ScriptedBackend::new(vec![
            r#"{"score":"81","issues":[]}"#.into()
        ]));
        let r = LlmSoftReviewer::new(backend);
        let task = make_task();
        let res = rich();
        let out = r
            .review(SoftReviewInput {
                task: &task,
                result: &res,
                attempt: 1,
                prior_issues: &[],
                lessons: &[],
            })
            .await;
        assert_eq!(out.score, 81.0);
    }

    #[test]
    fn hard_rules_are_explained_in_plain_chinese() {
        assert!(describe_hard_rule("minItems:2").contains("2 项"));
        assert!(describe_hard_rule("containsAll:来源|口径").contains("来源、口径"));
        assert!(describe_hard_rule("minChars:200").contains("200"));
    }

    #[test]
    fn long_prior_issues_are_included_so_same_issue_is_not_repeated() {
        let r = LlmSoftReviewer::new(Arc::new(ScriptedBackend::new(vec!["{}".into()])));
        let task = make_task();
        let res = rich();
        let prior = vec![ReviewIssue::major("s1", "没有数据", "补两条来源")];
        let prompt = r.build_user_prompt(&SoftReviewInput {
            task: &task,
            result: &res,
            attempt: 2,
            prior_issues: &prior,
            lessons: &[],
        });
        assert!(prompt.contains("第 2 版"));
        assert!(prompt.contains("补两条来源"));
        assert!(prompt.contains("补上了就别再提同样的问题"));
    }

    #[test]
    fn injected_lessons_are_listed_with_ids_in_the_prompt() {
        let r = LlmSoftReviewer::new(Arc::new(ScriptedBackend::new(vec!["{}".into()])));
        let task = make_task();
        let res = rich();
        let lessons = vec![
            ("mem_1".to_string(), "写稿先列三条来源".to_string()),
            ("mem_2".to_string(), "别用感叹号\n正文要克制".to_string()),
        ];
        let prompt = r.build_user_prompt(&SoftReviewInput {
            task: &task,
            result: &res,
            attempt: 1,
            prior_issues: &[],
            lessons: &lessons,
        });
        assert!(prompt.contains("## 本轮注入的经验"));
        assert!(prompt.contains("[mem_1] 写稿先列三条来源"));
        // 换行压成一行：一条经验拆成多行会让模型把后半截当成另一条
        assert!(prompt.contains("[mem_2] 别用感叹号 正文要克制"));
        assert!(!prompt.contains("别用感叹号\n正文要克制"));
    }

    #[test]
    fn no_lessons_means_the_prompt_says_so() {
        let r = LlmSoftReviewer::new(Arc::new(ScriptedBackend::new(vec!["{}".into()])));
        let task = make_task();
        let res = rich();
        let prompt = r.build_user_prompt(&SoftReviewInput {
            task: &task,
            result: &res,
            attempt: 1,
            prior_issues: &[],
            lessons: &[],
        });
        assert!(prompt.contains("applied 给空数组"));
    }

    #[test]
    fn applied_verdicts_are_kept_only_for_ids_actually_injected() {
        let known = vec![("mem_1".to_string(), "写稿先列三条来源".to_string())];
        let raw = r#"{"score":90,"rationale":"ok","issues":[],
            "applied":[
              {"id":"mem_1","applied":true,"evidence":"文末列了三条来源"},
              {"id":"mem_999","applied":true,"evidence":"编出来的 id"}
            ]}"#;
        let out = LlmSoftReviewer::parse_output(raw, &known).unwrap();
        assert_eq!(
            out.applied.len(),
            1,
            "名单外的 id 必须丢掉：{:?}",
            out.applied
        );
        assert_eq!(out.applied[0].id, "mem_1");
        assert!(out.applied[0].applied);
        assert_eq!(out.applied[0].evidence, "文末列了三条来源");
    }

    #[test]
    fn missing_applied_field_means_unobserved_not_rejected() {
        // 老格式（没有 applied）不能当成"全都没用上" —— 那是静默把权重打到地板
        let known = vec![("mem_1".to_string(), "写稿先列三条来源".to_string())];
        let raw = r#"{"score":88,"rationale":"ok","issues":[]}"#;
        let out = LlmSoftReviewer::parse_output(raw, &known).unwrap();
        assert!(out.applied.is_empty(), "{:?}", out.applied);
    }

    #[test]
    fn explicit_false_verdict_is_parsed_as_not_adopted() {
        let known = vec![("mem_1".to_string(), "写稿先列三条来源".to_string())];
        let raw = r#"{"score":70,"rationale":"ok","issues":[],"applied":[{"id":"mem_1","applied":false}]}"#;
        let out = LlmSoftReviewer::parse_output(raw, &known).unwrap();
        assert_eq!(out.applied.len(), 1);
        assert!(!out.applied[0].applied);
        assert_eq!(out.applied[0].evidence, "");
    }
}
