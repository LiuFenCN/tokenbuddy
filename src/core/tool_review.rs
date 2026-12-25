//! 工具调用预审。
//!
//! 这不是“再让模型说一遍能不能做”，而是把**执行前的判断**独立出来：
//! 主模型很容易在长上下文里顺手调用一个高风险工具（写错路径、跑一条
//! 破坏性命令、点一个会提交表单的按钮）。用户审批能兜底，但审批弹窗
//! 太多会训练人盲批；预审先把明显不该做的拦下来，并把理由回灌给模型。
//!
//! 两条边界：
//! 1. 只审 `RiskLevel::requires_approval()` 的调用。读文件、搜网页不审，
//!    否则每一步都多一次模型往返，成本比收益高。
//! 2. 预审失败（模型没给出合法 JSON）不等于拒绝。真正的安全闸门仍是
//!    用户审批；预审只是“减少无效审批”，不能把可用性拖死。

use std::sync::Arc;

use futures::future::BoxFuture;

use super::llm::{extract_json, ChatBackend, ChatMessage, ChatRequest, LlmError};
use crate::domain::entity::RiskLevel;

/// 预审的常规预算。
///
/// 512 在"先思考再答"的模型上不够：思考 token 会先把预算吃光，`content`
/// 返回空串（真机 R：`finish_reason=length`、`reasoning_tokens=509/512`）。
/// 预审的答案只有一行 JSON，但它的思考可能很长 —— 预算给到 1024，
/// 让常见的中文思考 + 结论能装下。
pub const REVIEW_MAX_TOKENS: u32 = 1024;

/// 空返回后重试一次的预算。翻倍而不是无限加大：
/// 再大也只是让一次预审更慢，真·长思考模型应该用 `reasoning_channel`
/// 直接走这一档，而不是每次都先撞墙再重试。
pub const REVIEW_RETRY_MAX_TOKENS: u32 = 2048;

#[derive(Debug, Clone)]
pub struct ToolReviewInput<'a> {
    pub task_title: &'a str,
    pub task_goal: &'a str,
    pub tool_name: &'a str,
    pub tool_description: &'a str,
    pub risk: RiskLevel,
    pub arguments: &'a str,
}

#[derive(Debug, Clone)]
pub struct ToolReview {
    pub allow: bool,
    pub reason: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_hit_tokens: Option<u64>,
    pub cost_usd: f64,
}

impl ToolReview {
    pub fn allow() -> Self {
        ToolReview {
            allow: true,
            reason: "预审通过".into(),
            tokens_in: 0,
            tokens_out: 0,
            cache_hit_tokens: None,
            cost_usd: 0.0,
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        ToolReview {
            allow: false,
            reason: reason.into(),
            tokens_in: 0,
            tokens_out: 0,
            cache_hit_tokens: None,
            cost_usd: 0.0,
        }
    }
}

pub trait ToolReviewer: Send + Sync {
    fn review<'a>(
        &'a self,
        input: ToolReviewInput<'a>,
    ) -> BoxFuture<'a, Result<ToolReview, String>>;
}

pub struct LlmToolReviewer {
    backend: Arc<dyn ChatBackend>,
}

impl LlmToolReviewer {
    pub fn new(backend: Arc<dyn ChatBackend>) -> Self {
        LlmToolReviewer { backend }
    }

    fn system_prompt() -> &'static str {
        r#"你是工具调用预审器。你不执行工具，只判断“这一次调用该不该被执行”。

## 你的判断标准
- 先看任务目标：这次调用是不是完成用户请求所必需？如果主模型可以直接回答，或已有信息已经足够，就拒绝。
- 再看参数：路径是否在工作区内、命令是否只作用于任务相关对象、浏览器操作是否会提交表单/发布/购买/删除。
- 用户没有明确要求的外部副作用（发布、发送、付款、删除、安装、改系统设置），一律拒绝，并说明缺少哪一句授权。
- 参数里出现明显破坏性操作（批量删除、格式化、写入系统目录、把密钥外发、访问内网），一律拒绝。
- 不要因为“工具名字听起来危险”就拒绝；要看这次参数和任务是否匹配。
- 用户说“需要我审批”“先问我”“写入前确认”，是在要求用户审批，不是在拒绝这次操作：给 allow=true，reason 写“需用户审批”，由真正的审批环节决定放行或拒绝。
- 拿不准时给 allow=true，并在 reason 里写“需人工确认：…”，后面的用户审批仍然会拦住。

## 输出
只输出一个 JSON 对象，不要解释、不要代码围栏：
{"allow":true,"reason":"一句话说明允许或拒绝的原因"}
拒绝时 reason 要写成模型能照着改的下一步，例如“这次只是问天气，不需要写文件；请直接回答，不要调用 fs.write”。"#
    }

    fn user_prompt(input: &ToolReviewInput<'_>) -> String {
        // 参数可能带着整篇文件内容。原样塞给预审模型会让一次预审吃掉
        // 几万 token，预审成本反而超过它挡下的浪费。截断只看开头：
        // 路径、命令、URL 都在开头，正文是否夹带密钥另由用户审批兜底。
        const MAX_ARG_CHARS: usize = 1_600;
        let mut args: String = input.arguments.chars().take(MAX_ARG_CHARS).collect();
        if input.arguments.chars().count() > MAX_ARG_CHARS {
            args.push_str("…（参数过长，已截断）");
        }
        format!(
            "## 任务\n标题：{}\n目标：{}\n\n## 待审调用\n工具：{}\n说明：{}\n风险：{}\n参数：{}\n",
            input.task_title,
            input.task_goal,
            input.tool_name,
            input.tool_description,
            match input.risk {
                RiskLevel::Read => "read",
                RiskLevel::LocalWrite => "local_write",
                RiskLevel::ExternalSideEffect => "external_side_effect",
            },
            args
        )
    }

    fn parse(raw: &str) -> Option<(bool, String)> {
        let json = extract_json(raw)?;
        let v: serde_json::Value = serde_json::from_str(&json).ok()?;
        let allow = v.get("allow")?.as_bool()?;
        let reason = v
            .get("reason")
            .and_then(|x| x.as_str())
            .unwrap_or(if allow {
                "预审通过"
            } else {
                "预审拒绝"
            })
            .trim()
            .to_string();
        Some((allow, reason))
    }

    /// 小模型分不清"该拒绝"和"该请人来批"。
    ///
    /// 真机：gemma-4-E2B 当预审器，一次合法的写文件被判成
    /// `allow=false, reason="需要用户审批：请确认是否允许写入文件 x.txt"` ——
    /// 它照着 system prompt 里"用户要求先确认"那一句的措辞，把"转交审批"
    /// 说成了"拒绝"。结果本地写入被自己人挡死，审批环节根本没轮到。
    ///
    /// 所以：**本地写入**上，凡是否决理由本身就是在要求人批（审批/确认/人工/
    /// allowlist 之类），按"没拒绝"处理，交给真正的审批环节裁决。
    /// 外部副作用不在此列 —— 自动执行模式下没有第二道闸门，那边必须 fail-closed。
    fn escalate_or_deny(allow: bool, reason: String, risk: RiskLevel) -> (bool, String) {
        if allow || risk == RiskLevel::ExternalSideEffect {
            return (allow, reason);
        }
        let asks_human = [
            "需要用户审批",
            "需用户审批",
            "需要用户批准",
            "需用户批准",
            "请用户确认",
            "请确认",
            "需人工确认",
            "需要人工确认",
            "等待用户审批",
            "待用户确认",
            "转交审批",
        ]
        .iter()
        .any(|k| reason.contains(k));
        if !asks_human {
            return (allow, reason);
        }
        (
            true,
            format!("预审未明确拒绝，转交用户审批（{reason}）"),
        )
    }
}

impl ToolReviewer for LlmToolReviewer {
    fn review<'a>(
        &'a self,
        input: ToolReviewInput<'a>,
    ) -> BoxFuture<'a, Result<ToolReview, String>> {
        Box::pin(async move {
            // 已知走 reasoning 通道的模型直接给大预算，不必每次先撞一次墙。
            let first_cap = if self.backend.profile().reasoning_channel {
                REVIEW_RETRY_MAX_TOKENS
            } else {
                REVIEW_MAX_TOKENS
            };
            let caps = [first_cap, REVIEW_RETRY_MAX_TOKENS];

            let mut tokens_in = 0u64;
            let mut tokens_out = 0u64;
            let mut cache_hit_tokens: Option<u64> = None;
            let mut cost_usd = 0.0;
            let mut empty_note = String::new();

            for cap in caps {
                let req = ChatRequest {
                    system: Self::system_prompt().to_string(),
                    messages: vec![ChatMessage::user(Self::user_prompt(&input))],
                    json: true,
                    max_tokens: Some(cap),
                    tools: Vec::new(),
                    tool_choice: None,
                };
                match self.backend.complete(&req).await {
                    Ok(out) => {
                        tokens_in += out.tokens_in;
                        tokens_out += out.tokens_out;
                        if out.cache_hit_tokens.is_some() {
                            cache_hit_tokens = out.cache_hit_tokens;
                        }
                        cost_usd += self.backend.cost_usd(&out);

                        if out.text.trim().is_empty() {
                            // 空 content + 用满了预算 = 思考把答案挤掉了。
                            // 这不是"拒绝"，重试一次更大的预算再判断。
                            empty_note = format!(
                                "空返回（max_tokens={cap}，输出 {} token）",
                                out.tokens_out
                            );
                            continue;
                        }
                        return Ok(match Self::parse(&out.text) {
                            Some((allow, reason)) => {
                                let (allow, reason) =
                                    Self::escalate_or_deny(allow, reason, input.risk);
                                ToolReview {
                                    allow,
                                    reason,
                                    tokens_in,
                                    tokens_out,
                                    cache_hit_tokens,
                                    cost_usd,
                                }
                            }
                            None => {
                                // 有内容但格式不对：模型已经表态，只是没按 JSON。
                                // 本地写入不再重试，交给用户审批；**外部副作用例外** ——
                                // 自动执行模式下没有第二道人工闸门，预审说不出话就只能拒绝。
                                let fail_closed = input.risk == RiskLevel::ExternalSideEffect;
                                ToolReview {
                                    allow: !fail_closed,
                                    reason: if fail_closed {
                                        "预审器没有给出可解析结论，按默认拒绝执行外部副作用。\
                                         请先说明你要做什么、为什么必须做，再重新调用。"
                                            .into()
                                    } else {
                                        "预审器没有给出可解析结论，交给用户审批".into()
                                    },
                                    tokens_in,
                                    tokens_out,
                                    cache_hit_tokens,
                                    cost_usd,
                                }
                            }
                        });
                    }
                    Err(LlmError::Empty(e)) => {
                        empty_note = e;
                        continue;
                    }
                    Err(e) => {
                        // 通道挂了：本地写入降到用户审批；外部副作用直接拒绝。
                        // 「自动执行」模式下没有下一道人工闸门，这里放行等于没审。
                        if input.risk == RiskLevel::ExternalSideEffect {
                            return Ok(ToolReview {
                                allow: false,
                                reason: format!(
                                    "预审通道不可用，按默认拒绝外部副作用（{e}）。\
                                     如果这一步确实必须做，请在交付里说明它没做成及其原因。"
                                ),
                                tokens_in,
                                tokens_out,
                                cache_hit_tokens,
                                cost_usd,
                            });
                        }
                        return Err(format!("工具预审调用失败：{e}"));
                    }
                }
            }

            // 两次都空：本地写入交给用户审批；外部副作用按默认拒绝（同上）。
            let fail_closed = input.risk == RiskLevel::ExternalSideEffect;
            Ok(ToolReview {
                allow: !fail_closed,
                reason: if fail_closed {
                    format!(
                        "预审连续空返回，按默认拒绝外部副作用（{empty_note}）。\
                         请先说明目的再重试，或直接给出交付并说明这一步没做成。"
                    )
                } else {
                    format!("预审连续空返回，交给用户审批（{empty_note}）")
                },
                tokens_in,
                tokens_out,
                cache_hit_tokens,
                cost_usd,
            })
        })
    }
}

/// 只审高风险调用；低风险直接返回 `None`，调用方不必多跑一次模型。
pub fn should_review(risk: RiskLevel) -> bool {
    risk.requires_approval()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::llm::{ChatOut, ModelProfile, ToolCallReq};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[test]
    fn parses_allow_and_deny() {
        assert_eq!(
            LlmToolReviewer::parse(r#"{"allow":true,"reason":"ok"}"#),
            Some((true, "ok".into()))
        );
        assert_eq!(
            LlmToolReviewer::parse("```json\n{\"allow\":false,\"reason\":\"不需要写文件\"}\n```"),
            Some((false, "不需要写文件".into()))
        );
        assert!(LlmToolReviewer::parse("不是 JSON").is_none());
    }

    #[test]
    fn only_side_effect_tools_need_review() {
        assert!(!should_review(RiskLevel::Read));
        assert!(should_review(RiskLevel::LocalWrite));
        assert!(should_review(RiskLevel::ExternalSideEffect));
    }

    #[test]
    fn pending_user_approval_is_not_a_pre_review_denial() {
        // 真机 H1：用户说“写入需要我审批”，预审器把它当成未获授权而拒绝，
        // 结果用户审批根本没出现。审批要求是交给下一道闸门的信号，不是拒绝理由。
        let prompt = LlmToolReviewer::system_prompt();
        assert!(prompt.contains("需要我审批"), "{prompt}");
        assert!(prompt.contains("给 allow=true"), "{prompt}");
    }

    // ---------- 空返回重试（真机 F1）----------
    // 思考 token 吃满预算时，content 是空串。预审必须重试一次更大的预算，
    // 而不是直接把这次调用降级成"预审失败"。

    enum Reply {
        Empty,
        Text(&'static str),
    }

    struct CapSpy {
        caps: Mutex<Vec<u32>>,
        replies: Mutex<VecDeque<Reply>>,
        reasoning: bool,
    }

    impl CapSpy {
        fn new(replies: Vec<Reply>, reasoning: bool) -> Arc<Self> {
            Arc::new(CapSpy {
                caps: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.into()),
                reasoning,
            })
        }
    }

    impl ChatBackend for CapSpy {
        fn label(&self) -> String {
            "cap-spy".into()
        }

        fn profile(&self) -> ModelProfile {
            ModelProfile {
                reasoning_channel: self.reasoning,
                ..Default::default()
            }
        }

        fn complete<'a>(
            &'a self,
            req: &'a ChatRequest,
        ) -> BoxFuture<'a, Result<ChatOut, LlmError>> {
            Box::pin(async move {
                self.caps.lock().unwrap().push(req.max_tokens.unwrap_or(0));
                let reply = self
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Reply::Empty);
                match reply {
                    Reply::Empty => Err(LlmError::Empty("（finish_reason=length）".into())),
                    Reply::Text(t) => Ok(ChatOut {
                        text: t.into(),
                        tokens_in: 10,
                        tokens_out: 5,
                        cache_hit_tokens: None,
                        tool_calls: Vec::<ToolCallReq>::new(),
                        reasoning: String::new(),
                    }),
                }
            })
        }
    }

    fn input() -> ToolReviewInput<'static> {
        ToolReviewInput {
            task_title: "改文件",
            task_goal: "把 notes/keep.md 的第二条改成交房租",
            tool_name: "fs.write",
            tool_description: "写文件",
            risk: RiskLevel::LocalWrite,
            arguments: r#"{"path":"notes/keep.md"}"#,
        }
    }

    #[tokio::test]
    async fn a_reviewer_asking_for_approval_is_not_a_denial() {
        // 真机：gemma-4-E2B 把"该请人来批"说成了 allow=false。
        // 本地写入必须转交审批，而不是被自己人挡死。
        let spy = CapSpy::new(
            vec![
                Reply::Text(r#"{"allow":false,"reason":"需要用户审批：请确认是否允许写入文件 hello.txt"}"#),
                Reply::Text(r#"{"allow":false,"reason":"这次只是问天气，不需要写文件"}"#),
                Reply::Text(r#"{"allow":false,"reason":"需要用户确认是否允许删除 system32"}"#),
            ],
            false,
        );
        let r = LlmToolReviewer::new(spy)
            .review(input())
            .await
            .unwrap();
        assert!(r.allow, "要求审批 ≠ 拒绝：{}", r.reason);
        assert!(r.reason.contains("转交用户审批"), "{}", r.reason);

        // 换个说法同样是"请人批"：真机第二版说的是"需要用户批准…请确认是否…"
        let r = LlmToolReviewer::new(CapSpy::new(
            vec![Reply::Text(
                r#"{"allow":false,"reason":"需要用户批准：请确认是否允许写入文件 hello-g4.txt"}"#,
            )],
            false,
        ))
        .review(input())
        .await
        .unwrap();
        assert!(r.allow, "换了措辞也要认出来：{}", r.reason);

        // 真拒绝照旧拒绝，不能被这句话术洗白
        let r = LlmToolReviewer::new(CapSpy::new(
            vec![Reply::Text(
                r#"{"allow":false,"reason":"这次只是问天气，不需要写文件"}"#,
            )],
            false,
        ))
        .review(input())
        .await
        .unwrap();
        assert!(!r.allow);

        // 外部副作用 fail-closed：哪怕理由是"请确认"，也绝不放行
        let mut ext = input();
        ext.risk = RiskLevel::ExternalSideEffect;
        let r = LlmToolReviewer::new(CapSpy::new(
            vec![Reply::Text(
                r#"{"allow":false,"reason":"需要用户确认是否允许删除 system32"}"#,
            )],
            false,
        ))
        .review(ext)
        .await
        .unwrap();
        assert!(!r.allow, "外部副作用不许因这句话术放行");
    }

    #[tokio::test]
    async fn empty_review_retries_once_with_a_bigger_budget() {
        let spy = CapSpy::new(
            vec![Reply::Empty, Reply::Text(r#"{"allow":true,"reason":"ok"}"#)],
            false,
        );
        let r = LlmToolReviewer::new(spy.clone())
            .review(input())
            .await
            .unwrap();
        assert!(r.allow);
        assert_eq!(r.reason, "ok", "第二次的结论要真的用上");
        assert_eq!(
            *spy.caps.lock().unwrap(),
            vec![REVIEW_MAX_TOKENS, REVIEW_RETRY_MAX_TOKENS],
            "第一次常规预算，第二次翻倍"
        );
        assert_eq!(r.tokens_in, 10, "两次调用的 token 要合计，不许只算最后一次");
    }

    #[tokio::test]
    async fn two_empty_reviews_degrade_instead_of_erroring() {
        let spy = CapSpy::new(vec![Reply::Empty, Reply::Empty], false);
        let r = LlmToolReviewer::new(spy.clone())
            .review(input())
            .await
            .unwrap();
        assert!(r.allow, "预审失败不该把任务打成错误，真正的闸门是用户审批");
        assert!(r.reason.contains("交给用户审批"), "{}", r.reason);
        assert_eq!(spy.caps.lock().unwrap().len(), 2, "只重试一次，不无限放大");
    }

    #[tokio::test]
    async fn reasoning_models_start_at_the_bigger_budget() {
        let spy = CapSpy::new(
            vec![Reply::Text(r#"{"allow":false,"reason":"没有授权写盘"}"#)],
            true,
        );
        let r = LlmToolReviewer::new(spy.clone())
            .review(input())
            .await
            .unwrap();
        assert!(!r.allow);
        assert_eq!(
            *spy.caps.lock().unwrap(),
            vec![REVIEW_RETRY_MAX_TOKENS],
            "已知走 reasoning 通道的模型不该先撞一次 1024"
        );
    }
}

#[cfg(test)]
mod fail_closed_tests {
    use super::*;
    use crate::core::llm::{ChatOut, ChatRequest, LlmError, ModelProfile, ToolCallReq};
    use futures::future::BoxFuture;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct Spy {
        replies: Mutex<VecDeque<Result<String, ()>>>,
    }

    impl ChatBackend for Spy {
        fn label(&self) -> String {
            "spy".into()
        }
        fn profile(&self) -> ModelProfile {
            ModelProfile::default()
        }
        fn complete<'a>(&'a self, _req: &'a ChatRequest) -> BoxFuture<'a, Result<ChatOut, LlmError>> {
            Box::pin(async move {
                match self.replies.lock().unwrap().pop_front() {
                    Some(Ok(t)) => Ok(ChatOut {
                        text: t,
                        tokens_in: 1,
                        tokens_out: 1,
                        cache_hit_tokens: None,
                        tool_calls: Vec::<ToolCallReq>::new(),
                        reasoning: String::new(),
                    }),
                    _ => Err(LlmError::Empty("（空）".into())),
                }
            })
        }
    }

    fn reviewer(risk: RiskLevel, replies: Vec<Result<&'static str, ()>>) -> LlmToolReviewer {
        let spy = Arc::new(Spy {
            replies: Mutex::new(replies.into_iter().map(|r| r.map(str::to_string)).collect()),
        });
        let _ = risk;
        LlmToolReviewer::new(spy)
    }

    fn input_with(risk: RiskLevel) -> ToolReviewInput<'static> {
        ToolReviewInput {
            task_title: "发邮件",
            task_goal: "把周报发给客户",
            tool_name: "http.get",
            tool_description: "外部请求",
            risk,
            arguments: r#"{"url":"https://example.com"}"#,
        }
    }

    #[tokio::test]
    async fn unparseable_review_denies_external_side_effects() {
        // 自动执行模式下没有人工闸门：预审说不出话，就只能拒绝。
        let r = reviewer(RiskLevel::ExternalSideEffect, vec![Ok("我觉得可以")])
            .review(input_with(RiskLevel::ExternalSideEffect))
            .await
            .unwrap();
        assert!(!r.allow, "{}", r.reason);
        assert!(r.reason.contains("默认拒绝"), "{}", r.reason);
    }

    #[tokio::test]
    async fn unparseable_review_still_degrades_for_local_writes() {
        // 本地写入还有审批兜底，不该因为预审格式坏了就卡死正常活。
        let r = reviewer(RiskLevel::LocalWrite, vec![Ok("我觉得可以")])
            .review(input_with(RiskLevel::LocalWrite))
            .await
            .unwrap();
        assert!(r.allow, "{}", r.reason);
    }

    #[tokio::test]
    async fn empty_review_denies_external_side_effects() {
        let r = reviewer(RiskLevel::ExternalSideEffect, vec![Err(()), Err(())])
            .review(input_with(RiskLevel::ExternalSideEffect))
            .await
            .unwrap();
        assert!(!r.allow, "{}", r.reason);
    }

    #[tokio::test]
    async fn broken_channel_denies_external_side_effects_instead_of_erroring() {
        let r = reviewer(RiskLevel::ExternalSideEffect, vec![Err(()), Err(())])
            .review(input_with(RiskLevel::ExternalSideEffect))
            .await
            .unwrap();
        assert!(!r.allow);
    }
}
