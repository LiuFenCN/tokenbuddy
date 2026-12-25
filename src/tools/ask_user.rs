//! `ask_user`：执行途中把人拉回来确认。
//!
//! #23 的追问只发生在**拆解阶段**——主助理拿不准要不要直接开工。但真正的
//! 盲区在执行途中：写手写到一半发现材料自相矛盾，它没有任何渠道问人，
//! 只能在两个都不对的选项里赌一个，赌错就整轮打回重做。
//!
//! 这个工具把 `ClarifyBroker`（UI 追问通道）接到工具循环里：模型 function-call
//! `ask_user`，人答的那句话作为工具结果回到模型手上，循环继续。**没有答案
//! 不是错误**——和拆解追问同一个方向：没人看着屏幕时按最合理假设继续，
//! `ok: true` 且文案明确"别再问了"，避免模型把"没人理"当成失败反复重试。
//!
//! 为什么做成工具而不是 runtime 的特殊分支：工具循环不用改一行，风险分级、
//! 审批拦截、prompt 里的工具清单全部复用现有机制；模型看不到这个工具时
//! 行为与今天完全一致。

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::domain::entity::RiskLevel;
use crate::domain::event::{
    ClarifyRequestedPayload, ClarifyResolvedPayload, ClarifyScope, EventBody,
};
use crate::domain::ids::ClarifyId;
use crate::runtime::{ClarifyBroker, ClarifyRequest};
use crate::tools::{Tool, ToolContext, ToolOutcome};

/// 每个 run 最多问几次。模型一旦发现"问人就能拿到信息"，最省事的路径是
/// 把所有该自己判断的事都问一遍 —— 预算是给这个上锁的。
const MAX_ASKS_PER_RUN: u32 = 1;
/// 预算表容量上限：老 run 的条目攒到这么多就整体清掉（清了也只影响
/// 「已结束的 run 复活再问」这种不存在的场景）。
const MAX_TRACKED_RUNS: usize = 64;

pub struct AskUserTool {
    clarifier: Arc<dyn ClarifyBroker>,
    max_asks: u32,
    budget: Mutex<HashMap<String, u32>>,
    /// 每个 run 问过的问题与拿到的答案。模型会在同一个问题上打转，
    /// 尤其是「哪一年」这种它自己已经给了错误前提的问题；这里挡住重复弹窗。
    history: Mutex<HashMap<String, Vec<AskRecord>>>,
    /// 表溢出清空的次数，只用于测试观察，不参与逻辑
    resets: AtomicUsize,
}

#[derive(Clone, Debug)]
struct AskRecord {
    question: String,
    answer: Option<String>,
    asks: u32,
}

impl AskUserTool {
    pub fn new(clarifier: Arc<dyn ClarifyBroker>) -> Self {
        AskUserTool {
            clarifier,
            max_asks: MAX_ASKS_PER_RUN,
            budget: Mutex::new(HashMap::new()),
            history: Mutex::new(HashMap::new()),
            resets: AtomicUsize::new(0),
        }
    }

    /// 只在测试里放宽预算，用来验证“重复追问去重”这条与预算无关的支路。
    #[cfg(test)]
    fn with_max_asks(mut self, n: u32) -> Self {
        self.max_asks = n.max(1);
        self
    }

    fn budget_left(&self, run: &str) -> u32 {
        let mut g = self.budget.lock().unwrap();
        if g.len() >= MAX_TRACKED_RUNS {
            g.clear();
            self.resets.fetch_add(1, Ordering::Relaxed);
        }
        let used = g.entry(run.to_string()).or_insert(0);
        if *used >= self.max_asks {
            return 0;
        }
        *used += 1;
        self.max_asks - *used + 1
    }
}

impl Tool for AskUserTool {
    fn name(&self) -> &str {
        "ask_user"
    }

    fn description(&self) -> &str {
        "向用户提一个具体问题并等待回答（最多等两分钟）。每个任务只能用一次。\
         只在猜错代价极高、且答案无法靠查资料或合理默认拿到时才用；\
         「有没有/最新/查一下/是什么」这类问题一律先用 web.search 查，不要问用户。\
         日期有天然默认：日报/周报/新闻/资讯类任务里「哪一天」一律按**今天**（本地日期）办，\
         技能里写了收集范围的按技能的范围办 —— 这类问题不许问，直接开工。\
         用户答「都行/随便/你说了算」时不得再问，直接按最合理默认继续。\
         确实要问时尽量给 options 快捷选项，让人点一下就行，不要逼人打字。\
         没人回答时不要重试，按最合理假设继续。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "要问的问题，一句话说清楚。避免开放式大问题"
                },
                "hint": {
                    "type": "string",
                    "description": "为什么要问 / 不问的后果，帮用户快速决策"
                },
                "options": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "给用户的快捷选项，2-5 个短语。用户点一下即可回答，也可自己输入。日期类问题优先放「今天」"
                }
            },
            "required": ["question"]
        })
    }

    fn risk(&self) -> RiskLevel {
        // 无副作用、不碰外部世界 —— Read 级不进审批通道，问人不需要人批准
        RiskLevel::Read
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let question: String = args
                .get("question")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_default()
                .to_string();
            if question.is_empty() {
                return ToolOutcome::err("question 不能为空 —— 想问什么就直说");
            }
            let hint = args
                .get("hint")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let options: Vec<String> = args
                .get("options")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .take(6)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();

            // 日报/周报/新闻这类问「哪一天」的：答案天然是今天，技能里也写了
            // 收集范围。模型爱问这个纯粹是偷懒，别让它把人叫回来。
            if has_default_date(&question) {
                let today = local_today();
                return ToolOutcome::ok(format!(
                    "这个问题有默认答案，不需要问用户：按今天（{today}）执行；\
                     若技能里写了收集范围就按技能的范围。直接开始干活，不要再调用 ask_user。"
                ));
            }

            let run = cx.emit.run_id().as_str().to_string();
            // 先判重，再花预算。重复问题不再发 ClarifyRequested ——
            // 界面不会第二次弹同一句，用户也不用再答一遍。
            let blocked = {
                let mut hist = self.history.lock().unwrap();
                if hist.len() >= MAX_TRACKED_RUNS {
                    hist.clear();
                    self.resets.fetch_add(1, Ordering::Relaxed);
                }
                let rec = hist.get_mut(&run).and_then(|v| {
                    v.iter_mut()
                        .find(|r| similar_question(&r.question, &question))
                });
                match rec {
                    Some(r)
                        if r.asks >= 2
                            || r.answer.is_none()
                            || (r.asks == 1
                                && near_exact(&r.question, &question)
                                && answer_covers(&question, r.answer.as_deref())) =>
                    {
                        Some(r.answer.clone())
                    }
                    Some(r) => {
                        r.asks += 1;
                        r.question = question.clone();
                        None
                    }
                    None => {
                        hist.entry(run.clone()).or_default().push(AskRecord {
                            question: question.clone(),
                            answer: None,
                            asks: 1,
                        });
                        None
                    }
                }
            };
            if let Some(prior) = blocked {
                let msg = match prior {
                    Some(a) => format!(
                        "这个问题已经问过用户，用户上次回答：{a}。不要再问同一个问题；\
                         直接按这个回答继续，必要时把不确定的地方写成假设。"
                    ),
                    None => "这个问题已经问过，但用户没回答。不要再问同一个问题；\
                             按最合理假设继续，并在交付里注明这个假设。"
                        .to_string(),
                };
                return ToolOutcome::ok(msg);
            }

            if self.budget_left(cx.emit.run_id().as_str()) == 0 {
                // 预算是硬线，但不再返回 ok:false：模型会把失败当工具故障去重试。
                return ToolOutcome::ok(format!(
                    "ask_user 本次任务已用完（上限 {} 次）。\
                     这只是追问通道关闭，**其它工具（web.search、fs.read 等）照常可用**。\
                     立刻停止提问：需要外部信息就调用 web.search 查；查不到就按最合理假设作答，\
                     并在交付里注明假设。再次调用 ask_user 不会得到不同结果，只会白耗工具轮次。",
                    self.max_asks
                ));
            }

            let clarify_id = ClarifyId::new();
            let agent_id = cx.emit.agent_id().clone();
            // 事件与提问成对：回放里"问了几次"必须能和"答了几次"对上
            if let Err(e) = cx
                .emit
                .send(EventBody::ClarifyRequested(ClarifyRequestedPayload {
                    clarify_id: clarify_id.clone(),
                    agent_id: agent_id.clone(),
                    question: question.clone(),
                    hint: hint.clone(),
                    options: options.clone(),
                    expires_at: None,
                    scope: ClarifyScope::Execution,
                }))
            {
                return ToolOutcome::err(format!("追问事件发不出去：{e}"));
            }

            let ask = self.clarifier.ask(ClarifyRequest {
                clarify_id: clarify_id.clone(),
                question: question.clone(),
                hint,
                options,
                task_id: Some(cx.emit.task_id().clone()),
                agent_id: agent_id.clone(),
            });
            tokio::pin!(ask);
            let mut stopped = false;
            let answer = tokio::select! {
                a = &mut ask => a,
                _ = cx.cancel.cancelled() => {
                    stopped = true;
                    None
                }
            };

            let answer = answer
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            {
                let mut hist = self.history.lock().unwrap();
                if let Some(rec) = hist.get_mut(&run).and_then(|v| {
                    v.iter_mut()
                        .find(|r| similar_question(&r.question, &question))
                }) {
                    rec.answer = answer.clone();
                    rec.question = question.clone();
                }
            }
            if let Err(e) = cx
                .emit
                .send(EventBody::ClarifyResolved(ClarifyResolvedPayload {
                    clarify_id: clarify_id.clone(),
                    answer: answer.clone(),
                    timed_out: answer.is_none(),
                    by: crate::domain::ids::actor_user("user"),
                    scope: ClarifyScope::Execution,
                }))
            {
                return ToolOutcome::err(format!("追问结果事件发不出去：{e}"));
            }

            if stopped {
                return ToolOutcome::err("这一轮已被用户停止，不要再调用工具，立即收尾。");
            }
            match answer {
                Some(a) => ToolOutcome::ok(format!("用户回答：{a}")),
                // ok=true：没人回答不是失败，是"按假设继续"的信号。
                // ok=false 会让模型以为是工具故障去重试，把预算烧光。
                None => ToolOutcome::ok(
                    "没人回答（超时或用户不在）。不要重试 ask_user，\
                     自己选一个最合理的做法继续，并在交付里注明这个假设。",
                ),
            }
        })
    }
}

/// 本地日期 `YYYY-MM-DD`，给「按今天办」的默认回答用。
fn local_today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// 问的是「哪一天」，而且是日报/周报/新闻这类有天然默认的场景。
///
/// 只挡这两类：① 明确带日期格式提示（YYYY-MM-DD）；② 日报/周报/晨报/资讯
/// 加上哪天/日期。真正的历史考据（「APEC 是哪一年」）不在这里，仍然可以问。
fn has_default_date(question: &str) -> bool {
    let asks_day = ["哪一天", "哪天", "什么日期", "哪个日期", "日期是", "哪一日"]
        .iter()
        .any(|k| question.contains(k))
        || question.contains("YYYY-MM-DD");
    if !asks_day {
        return false;
    }
    ["日报", "周报", "晨报", "晚报", "新闻", "资讯", "提问", "签到"]
        .iter()
        .any(|k| question.contains(k))
}

/// 只留文字：去掉空白与常见中英文标点。问句换说法时标点不该左右判重。
fn norm_chars(s: &str) -> Vec<char> {
    const PUNCT: &str = "，。！？、「」『』（）()【】[]：:；;，,/\\\"'’“”…—-";
    s.chars()
        .filter(|c| !c.is_whitespace() && !PUNCT.contains(*c))
        .collect()
}

fn bigrams(s: &str) -> Vec<String> {
    let chars = norm_chars(s);
    if chars.len() < 2 {
        return chars.iter().map(|c| c.to_string()).collect();
    }
    chars
        .windows(2)
        .map(|w| format!("{}{}", w[0], w[1]))
        .collect()
}

fn dice(a: &str, b: &str) -> f64 {
    let (ba, bb) = (bigrams(a), bigrams(b));
    if ba.is_empty() || bb.is_empty() {
        return 0.0;
    }
    let set: std::collections::HashSet<&String> = bb.iter().collect();
    let hit = ba.iter().filter(|x| set.contains(x)).count();
    (2.0 * hit as f64) / ((ba.len() + bb.len()) as f64)
}

/// 同一个问题换了个前缀/补了年份，仍然算同一个问题。
fn similar_question(a: &str, b: &str) -> bool {
    dice(a, b) >= 0.6
}

/// 几乎原样重复。第一次没答到点上时允许再问一次；再往后就直接挡。
fn near_exact(a: &str, b: &str) -> bool {
    dice(a, b) >= 0.85
}

/// 用户上次的回答是否已经覆盖了这个问题要的东西。
/// 现在只对“哪一年/年份/哪届”做硬判断；其它问题只要有回答就算覆盖。
fn answer_covers(question: &str, answer: Option<&str>) -> bool {
    let Some(a) = answer else { return false };
    if ["哪一年", "年份", "哪届", "第几届"]
        .iter()
        .any(|k| question.contains(k))
    {
        return a.contains('年') && a.chars().any(|c| c.is_ascii_digit());
    }
    !a.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::EventBus;
    use crate::domain::entity::{AgentId, TaskId};
    use crate::domain::ids::RunId;
    use crate::runtime::Emitter;
    use crate::runtime::{AssumeBroker, AutoApproveBroker};
    use crate::store::MemStore;
    use crate::tools::Workspace;

    struct NeverClarifier;
    impl crate::runtime::ClarifyBroker for NeverClarifier {
        fn by(&self) -> String {
            "user:me".into()
        }
        fn ask<'a>(
            &'a self,
            _req: crate::runtime::ClarifyRequest,
        ) -> BoxFuture<'a, Option<String>> {
            Box::pin(async { futures::future::pending::<Option<String>>().await })
        }
    }

    fn cx() -> ToolContext {
        ToolContext {
            ws: Arc::new(Workspace::open(std::env::temp_dir().join("harness-ask-user")).unwrap()),
            emit: Emitter::new(
                Arc::new(EventBus::new(Box::new(MemStore::new()))),
                RunId::from_raw("run_ask"),
                AgentId::from_raw("writer"),
                TaskId::from_raw("t_ask"),
                Arc::new(AutoApproveBroker),
            ),
            project: None,
            task_goal: None,
            cancel: crate::core::cancel::CancelToken::never(),
            session: None,
            plan: None,
            dept: String::new(),
            agent: String::new(),
        }
    }

    #[tokio::test]
    async fn empty_question_is_rejected_before_spending_budget() {
        let tool = AskUserTool::new(Arc::new(AssumeBroker));
        let cx = cx();
        let out = tool.call(json!({"question": "   "}), &cx).await;
        assert!(!out.ok);
        // 空问题不消耗预算：连问四次空串，第五次正经问题也必须放行
        let out = tool
            .call(json!({"question": "材料里的日期以哪个为准？"}), &cx)
            .await;
        assert!(out.ok, "空问题不该烧预算：{}", out.content);
    }

    #[tokio::test]
    async fn cancel_wakes_a_hanging_question() {
        // 真机 R01：用户点了停止，ask_user 还在等 120 秒，界面继续转。
        let tool = AskUserTool::new(Arc::new(NeverClarifier));
        let (handle, token) = crate::core::cancel::pair();
        let mut cx = cx();
        cx.cancel = token;
        let h = handle.clone();
        let out = tokio::time::timeout(std::time::Duration::from_millis(400), async {
            let (out, _) = tokio::join!(tool.call(json!({"question": "继续吗？"}), &cx), async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                h.cancel();
            });
            out
        })
        .await
        .expect("取消必须能把等待中的 ask_user 唤醒");
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("已被用户停止"), "{}", out.content);
    }

    #[tokio::test]
    async fn repeated_clarification_does_not_pop_twice_after_a_useful_answer() {
        struct ScriptedClarifier {
            answers: Mutex<Vec<Option<String>>>,
            asks: AtomicUsize,
        }
        impl crate::runtime::ClarifyBroker for ScriptedClarifier {
            fn by(&self) -> String {
                "user:me".into()
            }
            fn ask<'a>(
                &'a self,
                _req: crate::runtime::ClarifyRequest,
            ) -> BoxFuture<'a, Option<String>> {
                self.asks.fetch_add(1, Ordering::Relaxed);
                let a = {
                    let mut g = self.answers.lock().unwrap();
                    if g.is_empty() {
                        None
                    } else {
                        g.remove(0)
                    }
                };
                Box::pin(async move { a })
            }
        }

        let clarifier = Arc::new(ScriptedClarifier {
            answers: Mutex::new(vec![
                Some("深圳的".into()),
                Some("2026年11月".into()),
                Some("2026".into()),
            ]),
            asks: AtomicUsize::new(0),
        });
        let tool = AskUserTool::new(clarifier.clone()).with_max_asks(3);
        let cx = cx();

        let q1 = "你说的「apec峰会」是指哪一年的？最近一次是2026年11月在日本冲绳举办，还是你想查别的年份/别的APEC相关会议？";
        let q2 = "你说的「深圳的apec峰会」是指哪一年的？最近一次APEC领导人会议在深圳办的是2025年11月（第37届），对吗？还是你想查别的年份/别的APEC相关会议？";

        // 第一次问：回答“深圳的”没有给出年份，允许再补问一次
        let out = tool.call(json!({"question": q1}), &cx).await;
        assert!(out.ok && out.content.contains("深圳的"), "{}", out.content);
        let out = tool.call(json!({"question": q2}), &cx).await;
        assert!(
            out.ok && out.content.contains("2026年11月"),
            "{}",
            out.content
        );
        assert_eq!(clarifier.asks.load(Ordering::Relaxed), 2);

        // 已经拿到“2026年11月”，再问同一句不能再弹给用户
        let out = tool.call(json!({"question": q2}), &cx).await;
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("2026年11月") && out.content.contains("不要再问同一个问题"),
            "重复问题必须直接回上次答案：{}",
            out.content
        );
        assert_eq!(
            clarifier.asks.load(Ordering::Relaxed),
            2,
            "第三次不能再发 ClarifyRequested"
        );
    }

    #[tokio::test]
    async fn daily_report_date_never_asks_the_user() {
        // 用 AssumeBroker：真要弹窗时会立刻拿到默认答复，测试不会挂死；
        // 关键是断言文案里出现「按今天 / 不需要问用户」——那说明走了拦截分支。
        let tool = AskUserTool::new(Arc::new(AssumeBroker));
        let cx = cx();
        let out = tool
            .call(
                json!({"question": "请问您想要生成的日报日期是哪一天？(格式：YYYY-MM-DD)"}),
                &cx,
            )
            .await;
        assert!(out.ok);
        assert!(out.content.contains("按今天"), "{}", out.content);
        assert!(
            out.content.contains("不需要问用户"),
            "日报日期必须被拦下，不许弹窗：{}",
            out.content
        );
        // 没花追问预算：同一个 tool 实例再问一个真问题，仍走正常答复
        // （若预算被吃掉，这里会回「已用完」）。
        let out = tool
            .call(json!({"question": "这份合同的甲方是谁？"}), &cx)
            .await;
        assert!(out.ok);
        assert!(
            !out.content.contains("已用完"),
            "日期拦截不该消耗预算：{}",
            out.content
        );
    }

    #[test]
    fn date_default_only_for_recurring_reports() {
        assert!(has_default_date("日报日期是哪一天？格式 YYYY-MM-DD"));
        assert!(has_default_date("周报要哪天的"));
        assert!(!has_default_date("APEC 峰会是哪一年举办的？"));
        assert!(!has_default_date("这份合同签于哪一天？"));
    }

    #[tokio::test]
    async fn nobody_answering_is_ok_not_an_error() {
        let tool = AskUserTool::new(Arc::new(AssumeBroker));
        let cx = cx();
        let out = tool
            .call(json!({"question": "预算超了要不要砍范围？"}), &cx)
            .await;
        assert!(out.ok, "没人回答必须是合法结果：{}", out.content);
        assert!(
            out.content.contains("没人回答") && out.content.contains("不要重试"),
            "文案必须把'别重试'说清楚：{}",
            out.content
        );
    }

    #[tokio::test]
    async fn budget_is_capped_per_run() {
        let tool = AskUserTool::new(Arc::new(AssumeBroker));
        let cx = cx();
        for i in 1..=MAX_ASKS_PER_RUN {
            let out = tool
                .call(json!({"question": format!("问题 {i}")}), &cx)
                .await;
            assert!(out.ok, "第 {i} 次还在预算内");
        }
        let out = tool.call(json!({"question": "超出预算的一问"}), &cx).await;
        assert!(
            out.ok,
            "预算用完不是工具故障，不能给模型一个可重试的失败：{}",
            out.content
        );
        assert!(out.content.contains("已用完"));
        assert!(
            out.content.contains("其它工具") && out.content.contains("web.search"),
            "必须说清只是追问关闭、别的工具还能用，否则模型会以为全部工具耗尽：{}",
            out.content
        );
        // 别的 run 不受影响：预算按 run 记
        let cx2 = ToolContext {
            ws: cx.ws.clone(),
            emit: Emitter::new(
                Arc::new(EventBus::new(Box::new(MemStore::new()))),
                RunId::from_raw("run_other"),
                AgentId::from_raw("writer"),
                TaskId::from_raw("t_ask"),
                Arc::new(AutoApproveBroker),
            ),
            project: None,
            task_goal: None,
            cancel: crate::core::cancel::CancelToken::never(),
            session: None,
            plan: None,
            dept: String::new(),
            agent: String::new(),
        };
        let out = tool.call(json!({"question": "新 run 的问题"}), &cx2).await;
        assert!(out.ok, "新 run 的预算独立：{}", out.content);
    }
}


