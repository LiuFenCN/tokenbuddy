//! 追问往返的测试。
//!
//! 这一组守的是**默认值的方向**：审批没人理等于拒绝，追问没人理必须继续干。
//! 两者写反了平时看不出来，直到某天用户离开屏幕十分钟，回来发现任务被悄悄取消了。

use super::*;
use crate::core::planner::{PlanDraft, TaskDraft};
use crate::core::review::{SoftReviewInput, SoftReviewOutput};
use crate::domain::entity::AcceptanceCriterion;
use crate::runtime::{ClarifyBroker, ClarifyRequest, MockRuntime, Profile};
use futures::future::BoxFuture;
use std::sync::Mutex;

#[path = "orchestrator_denial_tests.rs"]
mod denial;

#[path = "orchestrator_gap_tests.rs"]
mod gap_repair;

/// 一波派活的并发闸门：同时被 poll 的 future 不超过上限，且结果顺序不变。
///
/// 两条都要守：只测"没超"的话，实现改成串行也能过；只测顺序的话，
/// 全量并发同样能过 —— 那正是这个闸门要防的事（6 个请求同时出去 = 429）。
#[tokio::test]
async fn bounded_join_never_exceeds_the_limit_and_keeps_order() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let futs: Vec<_> = (0..7usize)
        .map(|i| {
            let live = live.clone();
            let peak = peak.clone();
            async move {
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                live.fetch_sub(1, Ordering::SeqCst);
                i
            }
        })
        .collect();

    let out = bounded_join(futs, 3).await;
    assert_eq!(out, (0..7).collect::<Vec<_>>(), "顺序必须原样还回来");
    let peak = peak.load(Ordering::SeqCst);
    assert!(peak <= 3, "同时跑 {peak} 个，超过上限 3");
    assert!(peak >= 2, "一个都没并发，那这个上限等于把并行关掉了");
}

/// 按脚本吐出拆解结果，并记下它收到的每一版 user input。
///
/// 记 input 是这组测试的关键：追问有没有生效，唯一能证明的方式就是去查
/// 第二次拆解到底收没收到那段答案。光看事件流证明不了 —— 事件里可以有 answer，
/// 而 planner 一个字符都没拿到，页面照样显示得漂漂亮亮。
struct ScriptedPlanner {
    steps: Mutex<Vec<PlanStep>>,
    seen: Mutex<Vec<String>>,
}

impl ScriptedPlanner {
    fn new(steps: Vec<PlanStep>) -> Self {
        ScriptedPlanner {
            steps: Mutex::new(steps),
            seen: Mutex::new(Vec::new()),
        }
    }
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Planner for ScriptedPlanner {
    fn plan<'a>(
        &'a self,
        user_input: &'a str,
        _ctx: &'a PlanContext,
    ) -> BoxFuture<'a, Result<PlanStep, PlanError>> {
        self.seen.lock().unwrap().push(user_input.to_string());
        let mut q = self.steps.lock().unwrap();
        // 脚本用完还调 = 编排器多拆了一次。直接炸掉，比给个兜底更容易发现
        let step = q.remove(0);
        Box::pin(async move { Ok(step) })
    }
}

/// 固定答案（或固定"没人答"）的追问通道。
struct FixedClarifier {
    answer: Option<&'static str>,
    asked: Mutex<Vec<String>>,
}

impl ClarifyBroker for FixedClarifier {
    fn by(&self) -> String {
        "user:me".into()
    }
    fn ask<'a>(&'a self, req: ClarifyRequest) -> BoxFuture<'a, Option<String>> {
        self.asked.lock().unwrap().push(req.question.clone());
        let a = self.answer.map(str::to_string);
        Box::pin(async move { a })
    }
}

/// 一律 90 分。这组测试关心的是"问了没问"，不是验收质量。
struct AlwaysPass;

impl SoftReviewer for AlwaysPass {
    fn review<'a>(&'a self, _input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput> {
        Box::pin(async {
            SoftReviewOutput {
                score: 90.0,
                issues: Vec::new(),
                rationale: "测试用".into(),
                applied: Vec::new(),
            }
        })
    }
}

fn one_task_plan() -> PlanStep {
    PlanStep::Tasks(PlanDraft {
        remember: Vec::new(),
        rationale: "一个任务就够了".into(),
        tasks: vec![TaskDraft {
            key: "work".into(),
            title: "干活".into(),
            goal: "把活干完".into(),
            assignee: AgentId::from_raw("writer"),
            acceptance: vec![AcceptanceCriterion::soft("s1", "结论清楚", 1.0)],
            deps: Vec::new(),
        }],
    })
}

fn ask(q: &str) -> PlanStep {
    PlanStep::Ask(AskRequest {
        question: q.to_string(),
        hint: None,
        options: Vec::new(),
    })
}

fn build(
    planner: Arc<dyn Planner>,
    clarifier: Option<Arc<dyn ClarifyBroker>>,
) -> (Arc<Orchestrator>, Arc<EventBus>) {
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let mut o = Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass))
        .with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        )
        // 兜底任务派给 main（"按你的原话直接开工"），测试里也得给它一个
        // 能干活的 runtime，否则任务会因"没有执行器"失败并冒出 error 事件。
        .with_runtime(
            AgentId::from_raw("main"),
            Arc::new(MockRuntime::new("main", Profile::Write).with_delay(0)),
        );
    if let Some(c) = clarifier {
        o = o.with_clarifier(c);
    }
    (Arc::new(o), bus)
}

fn kinds(events: &[Event]) -> Vec<&'static str> {
    events.iter().map(|e| e.kind()).collect()
}

#[tokio::test]
async fn the_answer_actually_reaches_the_second_plan_call() {
    let planner = Arc::new(ScriptedPlanner::new(vec![
        ask("这批资料指哪个季度？"),
        one_task_plan(),
    ]));
    let clarifier = Arc::new(FixedClarifier {
        answer: Some("2026 Q2"),
        asked: Mutex::new(Vec::new()),
    });
    let (orch, bus) = build(planner.clone(), Some(clarifier.clone()));

    let report = orch
        .run("把资料整理一下")
        .await
        .expect("追问之后应该能正常跑完");

    // 1) 问了一次，问的就是那句话（没被截断、没被改写）
    assert_eq!(
        clarifier.asked.lock().unwrap().as_slice(),
        ["这批资料指哪个季度？"]
    );

    // 2) 第二次拆解的输入里必须真的有答案
    let seen = planner.seen();
    assert_eq!(seen.len(), 2, "应该拆两次：问之前一次，拿到答案之后一次");
    assert!(
        seen[1].contains("2026 Q2"),
        "第二次拆解没拿到答案：{}",
        seen[1]
    );
    assert!(
        seen[1].contains("不要再追问"),
        "拿到答案后必须封死再问一次的口子：{}",
        seen[1]
    );
    assert!(
        !seen[0].contains("不要再追问"),
        "第一次就预先封口，模型根本没机会提问"
    );
    assert_eq!(report.asked, 1);

    // 3) 事件成对，且顺序是「先问、再建任务」
    let events = bus.events_of(&report.run_id).unwrap();
    let ks = kinds(&events);
    let i_req = ks
        .iter()
        .position(|k| *k == "clarify.requested")
        .expect("没有追问事件");
    let i_res = ks
        .iter()
        .position(|k| *k == "clarify.resolved")
        .expect("没有追问结果事件");
    let i_task = ks
        .iter()
        .position(|k| *k == "task.created")
        .expect("没有任务事件");
    assert!(i_req < i_res, "requested 必须早于 resolved");
    // 反过来：如果先有 task.created 再出现追问，说明编排器在"已经开干"之后才回头问，
    // 那是另一套语义（边干边问），不是这一轮实现的东西
    assert!(i_res < i_task, "追问结果应该早于建任务");

    // 4) 交付里要说明"我问过、你答了"
    assert!(
        report.summary.contains("2026 Q2"),
        "汇报里没提这条补充：{}",
        report.summary
    );
}

#[tokio::test]
async fn stop_asking_reply_goes_straight_to_fallback_task() {
    // 用户回"不要问我，你还没看技能文件吗"是叫停追问、继续干活，
    // 不是补了一条信息。以前会把这句塞进二次拆解，模型再问一次就撞硬上限，
    // 整个任务静默消失。这里断言：只拆一次、照样出任务、不抛错。
    let planner = Arc::new(ScriptedPlanner::new(vec![ask("这台日常要出什么内容、给谁看？")]));
    let clarifier = Arc::new(FixedClarifier {
        answer: Some("不要问我，你还没看技能文件吗干读"),
        asked: Mutex::new(Vec::new()),
    });
    let (orch, bus) = build(planner.clone(), Some(clarifier.clone()));

    let report = orch
        .run("D:\\skills\\daily-news\\ 学一下这个技能然后帮我出一份日报")
        .await
        .expect("用户拒绝追问后仍应继续完成任务，不能让任务消失");

    assert_eq!(planner.seen().len(), 1, "拒绝继续问之后不该再拆第二次");
    assert_eq!(clarifier.asked.lock().unwrap().len(), 1);
    let events = bus.events_of(&report.run_id).unwrap();
    let ks = kinds(&events);
    assert!(ks.contains(&"task.created"), "必须有任务被派出去");
    assert!(
        !ks.contains(&"error"),
        "正常兜底开工不该报 error：{ks:?}"
    );
    assert!(
        report.summary.contains("不要问我") || report.summary.contains("开工"),
        "汇报里要说明是按用户原话直接开工：{}",
        report.summary
    );
}

#[tokio::test]
async fn repeated_ask_leaves_error_event_but_keeps_the_task() {
    // 拆解器问完一次还问：追问必须封顶，但封顶的是"问"，不是"整个任务"。
    // 以前直接 Err(BadPlan) 静默丢弃，界面上就是"任务没了"。
    let planner = Arc::new(ScriptedPlanner::new(vec![ask("给谁看？"), ask("那什么格式？")]));
    let clarifier = Arc::new(FixedClarifier {
        answer: Some("2026 Q2 那批"),
        asked: Mutex::new(Vec::new()),
    });
    let (orch, bus) = build(planner.clone(), Some(clarifier.clone()));

    let report = orch
        .run("整理一下资料")
        .await
        .expect("第二次追问撞上限也不该让任务消失");

    let events = bus.events_of(&report.run_id).unwrap();
    let ks = kinds(&events);
    assert!(
        ks.contains(&"error"),
        "追问撞硬上限必须留一条 Error 事件说明原因：{ks:?}"
    );
    assert!(ks.contains(&"task.created"), "仍要按原话兜底派活");
    assert_eq!(report.asked, 1, "追问次数不能超过硬上限");
}

#[tokio::test]
async fn nobody_answering_does_not_cancel_the_run() {
    // 整组里最重要的一条：用户离开屏幕 ≠ 任务取消
    let planner = Arc::new(ScriptedPlanner::new(vec![ask("给谁看？"), one_task_plan()]));
    let clarifier = Arc::new(FixedClarifier {
        answer: None,
        asked: Mutex::new(Vec::new()),
    });
    let (orch, bus) = build(planner.clone(), Some(clarifier));

    let report = orch.run("写个简报").await.expect("没人回答也必须照常交付");

    let seen = planner.seen();
    assert!(
        seen[1].contains("最合理的默认假设"),
        "没答案时要明确让它按假设干，而不是继续猜或者放弃：{}",
        seen[1]
    );
    assert_eq!(report.asked, 1);
    assert!(report.all_done(), "任务还是要干完的");

    let events = bus.events_of(&report.run_id).unwrap();
    let resolved = events
        .iter()
        .find(|e| e.kind() == "clarify.resolved")
        .expect("没有 resolved 事件");
    match &resolved.body {
        EventBody::ClarifyResolved(p) => {
            assert!(p.answer.is_none());
            assert!(
                p.timed_out,
                "没人回答要标成 timed_out，别和「通道坏了」混在一起"
            );
        }
        other => panic!("类型不对：{other:?}"),
    }
    // 交付里必须写清"这是假设" —— 否则用户会以为这份东西是按他的意思做的
    assert!(
        report.summary.contains("没等到"),
        "汇报里没说清这是假设：{}",
        report.summary
    );
}

#[tokio::test]
async fn a_second_ask_after_one_answer_is_refused_instead_of_looping() {
    // 问过一次、答案也给了，再问就是拿提问逃避判断：追问必须封顶（第二问
    // 不能真的弹到人面前），但封顶的是"问"，不是"整个任务"。旧实现直接
    // Err 让任务凭空消失，这是被用户截图当场抓住的 bug。
    let planner = Arc::new(ScriptedPlanner::new(vec![ask("第一问"), ask("第二问")]));
    let clarifier = Arc::new(FixedClarifier {
        answer: Some("随便"),
        asked: Mutex::new(Vec::new()),
    });
    let (orch, bus) = build(planner, Some(clarifier.clone()));

    let report = orch
        .run("整理资料")
        .await
        .expect("追问封顶不该让任务消失");
    assert_eq!(
        clarifier.asked.lock().unwrap().len(),
        1,
        "第二问不该真的弹到人面前"
    );
    let events = bus.events_of(&report.run_id).unwrap();
    assert!(
        kinds(&events).contains(&"task.created"),
        "追问被拒后仍要按原话派活"
    );
}

#[tokio::test]
async fn default_wiring_never_blocks_on_a_question() {
    // 不带 clarifier 时默认是 AssumeBroker：立刻返回 None，绝不悬着等人
    let planner = Arc::new(ScriptedPlanner::new(vec![ask("给谁看？"), one_task_plan()]));
    let (orch, _bus) = build(planner, None);
    let report = orch.run("写个简报").await.expect("默认配置下不该卡住");
    assert_eq!(report.asked, 1);
}

/* ================================================================== *
 * 叫停本轮
 *
 * 这一组守的是"停止"这个词的最低含义：不再派新活、事件流有终态、
 * 会话里有一句说得清的交付、而且等待中的分支能被立刻唤醒。
 * 少任何一条，按钮看起来都像按了没反应。
 * ================================================================== */

use crate::core::cancel;
use std::future::pending;
use std::time::Duration;

/// 永远不回答的追问通道。用来模拟"人已经离开屏幕"。
struct HangingClarifier;

impl ClarifyBroker for HangingClarifier {
    fn by(&self) -> String {
        "user:me".into()
    }
    fn ask<'a>(&'a self, _req: ClarifyRequest) -> BoxFuture<'a, Option<String>> {
        Box::pin(pending())
    }
}

/// 两个串行的任务：第二个依赖第一个。用来证明取消之后**不再派下一波**。
fn two_wave_plan() -> PlanStep {
    PlanStep::Tasks(PlanDraft {
        remember: Vec::new(),
        rationale: "得先查再写".into(),
        tasks: vec![
            TaskDraft {
                key: "first".into(),
                title: "第一波".into(),
                goal: "先做这个".into(),
                assignee: AgentId::from_raw("writer"),
                acceptance: vec![AcceptanceCriterion::soft("s1", "结论清楚", 1.0)],
                deps: Vec::new(),
            },
            TaskDraft {
                key: "second".into(),
                title: "第二波".into(),
                goal: "拿到第一波的结果再做".into(),
                assignee: AgentId::from_raw("writer"),
                acceptance: vec![AcceptanceCriterion::soft("s2", "结论清楚", 1.0)],
                deps: vec!["first".into()],
            },
        ],
    })
}

struct HangingPlanner;
impl Planner for HangingPlanner {
    fn plan<'a>(
        &'a self,
        _user_input: &'a str,
        _ctx: &'a PlanContext,
    ) -> BoxFuture<'a, Result<PlanStep, PlanError>> {
        Box::pin(async { pending::<Result<PlanStep, PlanError>>().await })
    }
}

#[tokio::test]
async fn cancelling_during_planning_does_not_wait_for_the_model() {
    // 真机 R01：大任务在拆解阶段空等几十秒，用户点停止后还得等模型返回。
    let (h, token) = cancel::pair();
    let planner = Arc::new(HangingPlanner);
    let (orch, bus) = build(planner, None);

    let report = tokio::time::timeout(Duration::from_millis(500), async {
        let (report, _) = tokio::join!(
            orch.run_turn(RunTurn {
                input: "写一篇 4000 字复盘".into(),
                session_id: Some("ses_slow".into()),
                history: Vec::new(),
                lessons: Vec::new(),
                recalls: Vec::new(),
                cancel: token,
            }),
            async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                h.cancel();
            }
        );
        report
    })
    .await
    .expect("拆解阶段也必须能被停止唤醒")
    .expect("取消不是错误");

    assert!(report.cancelled);
    let ks = kinds(&bus.events_of(&report.run_id).unwrap());
    assert!(ks.contains(&"run.cancelled"), "缺终态事件：{ks:?}");
    assert!(
        !ks.contains(&"task.created"),
        "都叫停了还在建任务卡：{ks:?}"
    );
}

#[tokio::test]
async fn cancelling_before_the_start_still_leaves_a_terminal_summary() {
    let (h, token) = cancel::pair();
    h.cancel();
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let (orch, bus) = build(planner.clone(), None);

    let report = orch
        .run_turn(RunTurn {
            input: "写个简报".into(),
            session_id: Some("ses_1".into()),
            history: Vec::new(),
            lessons: Vec::new(),
            recalls: Vec::new(),
            cancel: token,
        })
        .await
        .expect("取消不是错误，必须正常返回一份报告");

    assert!(report.cancelled);
    assert!(report.tasks.is_empty(), "还没开工就不该有任务");
    let events = bus.events_of(&report.run_id).unwrap();
    let ks = kinds(&events);
    assert!(ks.contains(&"run.cancelled"), "缺终态事件：{ks:?}");
    assert!(
        !ks.contains(&"task.created"),
        "都叫停了还在建任务卡：{ks:?}"
    );
    assert!(
        ks.contains(&"agent.message"),
        "必须有一句人话说明发生了什么，否则界面静默得像崩了"
    );
    assert!(
        report.summary.contains("没有"),
        "中止说明里要讲清楚写下的文件没被撤销：{}",
        report.summary
    );
    assert!(report.summary.contains("中止"), "{}", report.summary);
    // 最关键的一条：不能只是"少发几个事件"，还得给会话留下一句交付。
    // 没有它，下一轮取历史时这一轮会被当成"没给出结论"。
    assert!(!report.summary.trim().is_empty());
    assert_eq!(planner.seen().len(), 0, "取消了就不该再去调模型拆图");
}

#[tokio::test]
async fn cancelling_wakes_a_hanging_clarification_instead_of_waiting_for_timeout() {
    // 这条守的是"为什么用 watch 而不是 AtomicBool"：
    // 拿 AtomicBool 的话，这里得等满 120s 超时，"停止"按钮等于坏的。
    let (h, token) = cancel::pair();
    let planner = Arc::new(ScriptedPlanner::new(vec![ask("给谁看？")]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let orch = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass))
            .with_clarifier(Arc::new(HangingClarifier)),
    );

    let orch2 = orch.clone();
    let runner = tokio::spawn(async move {
        orch2
            .run_turn(RunTurn {
                input: "写个简报".into(),
                session_id: None,
                history: Vec::new(),
                lessons: Vec::new(),
                recalls: Vec::new(),
                cancel: token,
            })
            .await
    });
    // 等追问真的挂上，再喊停
    tokio::time::sleep(Duration::from_millis(20)).await;
    h.cancel();

    let report = tokio::time::timeout(Duration::from_millis(800), runner)
        .await
        .expect("取消没能把挂着的追问唤醒")
        .unwrap()
        .expect("取消不是错误");
    assert!(report.cancelled);
    let events = bus.events_of(&report.run_id).unwrap();
    let ks = kinds(&events);
    assert!(ks.contains(&"run.cancelled"), "缺终态：{ks:?}");
    assert!(
        !ks.contains(&"clarify.resolved"),
        "取消时再补一条「没等到回答」会和终态打架：{ks:?}"
    );
}

#[tokio::test]
async fn cancelling_after_one_batch_does_not_start_the_next_wave() {
    let (h, token) = cancel::pair();
    let planner = Arc::new(ScriptedPlanner::new(vec![two_wave_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let orch = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass)).with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(60)),
        ),
    );

    let orch2 = orch.clone();
    let runner = tokio::spawn(async move {
        orch2
            .run_turn(RunTurn {
                input: "先查再写".into(),
                session_id: None,
                history: Vec::new(),
                lessons: Vec::new(),
                recalls: Vec::new(),
                cancel: token,
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(15)).await;
    h.cancel();

    let report = tokio::time::timeout(Duration::from_secs(3), runner)
        .await
        .expect("取消后整轮没有收尾")
        .unwrap()
        .expect("取消不是错误");
    assert!(report.cancelled, "第一波还在跑时取消，应当被记成中止");
    let events = bus.events_of(&report.run_id).unwrap();
    let ks = kinds(&events);
    let dispatched = ks.iter().filter(|k| **k == "task.dispatched").count();
    assert_eq!(dispatched, 1, "取消后不该再派第二波：{ks:?}");
    assert!(ks.contains(&"run.cancelled"), "缺终态：{ks:?}");
    // 第一波是真跑完了的，结果要照实记下，不能因为取消就抹掉
    assert!(report.tasks.iter().any(|t| t.state == TaskState::Done));
}

/* ================================================================== *
 * L1 经验的内容
 *
 * 这条守的是"沉淀的东西有没有用"。原来存的是任务数 / 打回次数 / 通过线，
 * 数字看着像记忆，下一轮模型读到了也不知道该改什么。
 * ================================================================== */

#[test]
fn a_lesson_carries_the_rejection_reason_and_the_tool_route() {
    use crate::domain::entity::RiskLevel;
    use crate::domain::event::{
        EventId, TaskRejectedPayload, ToolCallPayload, ToolCallPhase, PROTOCOL_VERSION,
    };

    let mk = |body: EventBody| Event {
        id: EventId::new(),
        seq: 1,
        ts: 0,
        origin: "system:test".into(),
        target: None,
        correlation: RunId::from_raw("run_lesson"),
        causation: None,
        v: PROTOCOL_VERSION,
        body,
    };
    let events = vec![
        mk(EventBody::TaskRejected(TaskRejectedPayload {
            task_id: crate::domain::ids::TaskId::from_raw("t1"),
            reason: "整轮打回".into(),
            issues: vec![ReviewIssue::blocker("r1", "缺少 2 个独立来源。")],
            score: Some(40.0),
            will_retry: true,
        })),
        mk(EventBody::ToolCall(ToolCallPayload {
            tool_call_id: crate::domain::ids::ToolCallId::from_raw("tc1"),
            agent_id: crate::domain::ids::AgentId::from_raw("main"),
            task_id: Some(crate::domain::ids::TaskId::from_raw("t1")),
            tool: "weather.today".into(),
            risk: RiskLevel::Read,
            phase: ToolCallPhase::End,
            args_digest: None,
            args: None,
            reason: None,
            ok: Some(true),
            duration_ms: Some(1329),
        })),
        mk(EventBody::ToolCall(ToolCallPayload {
            tool_call_id: crate::domain::ids::ToolCallId::from_raw("tc2"),
            agent_id: crate::domain::ids::AgentId::from_raw("main"),
            task_id: Some(crate::domain::ids::TaskId::from_raw("t1")),
            tool: "weather.today".into(),
            risk: RiskLevel::Read,
            phase: ToolCallPhase::Failed,
            args_digest: None,
            args: None,
            reason: None,
            ok: Some(false),
            duration_ms: Some(734),
        })),
    ];

    let lesson = compose_lesson("整理一份行业简报", &events).expect("有工具、有打回，应该记一条");
    assert!(lesson.contains("缺少 2 个独立来源"), "{lesson}");
    assert!(
        lesson.contains("weather.today"),
        "经验要写清走哪个工具：{lesson}"
    );
    assert!(lesson.contains("失败过"), "失败过的工具要留痕：{lesson}");
    assert!(!lesson.contains("通过线"), "不该退回统计数字：{lesson}");
    assert!(!lesson.contains("。。"), "句号重复了：{lesson}");
}

#[test]
fn a_hard_acceptance_mismatch_is_not_a_lesson() {
    use crate::domain::event::{EventId, TaskRejectedPayload, PROTOCOL_VERSION};
    // `match:.*name:tb-u03b.md.*` 是这一轮任务的验收正则，不是可复用经验。
    let ev = |body: EventBody| Event {
        id: EventId::new(),
        seq: 1,
        ts: 0,
        origin: "system:test".into(),
        target: None,
        correlation: RunId::from_raw("run_hard"),
        causation: None,
        v: PROTOCOL_VERSION,
        body,
    };
    let events = vec![ev(EventBody::TaskRejected(TaskRejectedPayload {
        task_id: crate::domain::ids::TaskId::from_raw("t1"),
        reason: "整轮打回".into(),
        issues: vec![ReviewIssue::blocker(
            "r1",
            "硬校验未过：match:.*name:tb-u03b.md.*content:u03 preview ok",
        )],
        score: Some(40.0),
        will_retry: true,
    }))];
    let lesson = compose_lesson("在 main 下写 tb-u03b.md", &events);
    assert!(lesson.is_none(), "写死文件名的硬校验不该沉淀：{lesson:?}");
}

#[test]
fn a_successful_tool_run_is_not_a_lesson() {
    use crate::domain::entity::RiskLevel;
    use crate::domain::event::{EventId, ToolCallPayload, ToolCallPhase, PROTOCOL_VERSION};
    // 真机污染源：只要一轮里工具成功，就写「走 fs.read 拿到结果。」
    // 这种句子没有做法也没有坑，存进去会占注入位，还会被升成技能草稿。
    let ev = |body: EventBody| Event {
        id: EventId::new(),
        seq: 1,
        ts: 0,
        origin: "system:test".into(),
        target: None,
        correlation: RunId::from_raw("run_ok"),
        causation: None,
        v: PROTOCOL_VERSION,
        body,
    };
    let events = vec![ev(EventBody::ToolCall(ToolCallPayload {
        tool_call_id: crate::domain::ids::ToolCallId::from_raw("tc_ok"),
        agent_id: crate::domain::ids::AgentId::from_raw("main"),
        task_id: Some(crate::domain::ids::TaskId::from_raw("t1")),
        tool: "fs.read".into(),
        risk: RiskLevel::Read,
        phase: ToolCallPhase::End,
        args_digest: None,
        args: None,
        reason: None,
        ok: Some(true),
        duration_ms: Some(12),
    }))];
    let lesson = compose_lesson("读一下 main 下的说明文件", &events);
    assert!(lesson.is_none(), "工具成功不等于有经验：{lesson:?}");
}

/* ================================================================== *
 * salience 负反馈
 *
 * 正反馈（注入即涨）解决不了"注入了但没用"：一条老经验靠高频命中
 * 能一直霸住注入位。负反馈的信号源是轮的结果 —— 有打回或有失败任务，
 * 就对这一轮**真被注入**的经验降一次权重。
 * ================================================================== */

/// 第一次 58 分打回、第二次放行。复现"这轮跑砸了"的最小场景。
struct FailOnce;

impl SoftReviewer for FailOnce {
    fn review<'a>(&'a self, input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput> {
        Box::pin(async move {
            if input.attempt == 1 {
                SoftReviewOutput {
                    score: 58.0,
                    issues: vec![ReviewIssue::blocker("r1", "首版单薄")],
                    rationale: "首版不过".into(),
                    applied: Vec::new(),
                }
            } else {
                SoftReviewOutput {
                    score: 90.0,
                    issues: Vec::new(),
                    rationale: "二版过了".into(),
                    applied: Vec::new(),
                }
            }
        })
    }
}

fn seed_lessons(bus: &Arc<EventBus>) {
    // 时间戳必须是"最近"—— L3 反思（第十四批）会把 30 天前且从未被注入的
    // 经验归档出池，seed 成 1970 年的老时间戳会被反思当成休眠经验清掉。
    let now = crate::bus::now_ms();
    bus.with_store(|s| {
        s.save_lesson(
            "l_injected",
            &RunId::from_raw("seed"),
            "写之前先读旧文档",
            now - 3600_000,
        )
    })
    .unwrap();
    bus.with_store(|s| {
        s.save_lesson(
            "l_not_injected",
            &RunId::from_raw("seed"),
            "图表库要先核对版本",
            now - 1800_000,
        )
    })
    .unwrap();
}

fn injected_only_l1() -> Vec<RecallLogEntry> {
    vec![
        RecallLogEntry {
            lesson_id: "l_injected".into(),
            score: 0.9,
            injected: true,
            reason: "ranked",
        },
        RecallLogEntry {
            lesson_id: "l_not_injected".into(),
            score: 0.1,
            injected: false,
            reason: "ranked",
        },
    ]
}

/// 三条经验三种身份：ranked 注入 / fallback 保底注入 / 没被注入。
fn three_way_recalls() -> Vec<RecallLogEntry> {
    vec![
        RecallLogEntry {
            lesson_id: "l_injected".into(),
            score: 0.9,
            injected: true,
            reason: "ranked",
        },
        RecallLogEntry {
            lesson_id: "l_fallback".into(),
            score: 0.0,
            injected: true,
            reason: "fallback",
        },
        RecallLogEntry {
            lesson_id: "l_not_injected".into(),
            score: 0.1,
            injected: false,
            reason: "ranked",
        },
    ]
}

fn seed_three_lessons(bus: &Arc<EventBus>) {
    seed_lessons(bus);
    bus.with_store(|s| {
        s.save_lesson(
            "l_fallback",
            &RunId::from_raw("seed"),
            "兜底注入的那条经验",
            crate::bus::now_ms() - 900_000,
        )
    })
    .unwrap();
}

fn salience_of(bus: &Arc<EventBus>, id: &str) -> f64 {
    bus.with_store(|s| {
        Ok(s.recent_lesson_rows(10)
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap()
            .salience)
    })
    .unwrap()
}

#[tokio::test]
async fn a_rejected_turn_demotes_its_injected_lessons() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    seed_lessons(&bus);
    // AutoApprove 让 attempt2 顺利走完 —— 这才是**纯打回**场景。
    // （坑：不带 broker 时 MockRuntime 的重试审批会被拒 → 任务 Failed，
    // 第十二批的 0.46875 断言名义测"打回"实际测的是"失败"，因子恰好相同
    // 掩盖了两批 —— 分级之后这个假阳性当场现形。）
    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(FailOnce))
            .with_runtime(
                AgentId::from_raw("writer"),
                Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
            )
            .with_broker(Arc::new(crate::runtime::AutoApproveBroker)),
    );

    o.run_turn(RunTurn {
        input: "干一件会砸的活".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: injected_only_l1(),
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    // l_injected：run 开始先涨（0.5 → 0.625），轮被打回再跌。
    // 单次打回是软校验擦线（可能只是运气差）→ 轻罚 ×0.85 → 0.53125。
    let s = salience_of(&bus, "l_injected");
    assert!(
        (s - 0.53125).abs() < 1e-9,
        "注入 + 单次打回：0.5→0.625→0.53125，实际 {s}"
    );
    // l_not_injected：没人动它
    assert!(
        (salience_of(&bus, "l_not_injected") - 0.5).abs() < 1e-9,
        "没被注入的不该被连坐"
    );
}

#[tokio::test]
async fn a_failed_turn_demotes_harder() {
    // 一次验收失败即耗尽预算，构造真正的 Failed。拒绝授权不是执行失败。
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    seed_lessons(&bus);
    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(FailOnce)).with_max_attempts(1).with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        ),
    );

    let report = o.run_turn(RunTurn {
        input: "干一件会砸的活".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: injected_only_l1(),
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    assert_eq!(report.tasks[0].state, TaskState::Failed);
    let s = salience_of(&bus, "l_injected");
    assert!(
        (s - 0.46875).abs() < 1e-9,
        "打回后失败走重罚档 0.75：0.46875，实际 {s}"
    );
}

#[tokio::test]
async fn a_fallback_injected_lesson_never_gets_demoted() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    seed_three_lessons(&bus);
    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(FailOnce))
            .with_runtime(
                AgentId::from_raw("writer"),
                Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
            )
            .with_broker(Arc::new(crate::runtime::AutoApproveBroker)),
    );

    o.run_turn(RunTurn {
        input: "干一件会砸的活".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: three_way_recalls(),
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    // fallback：保底注入涨了命中（0.625），但**不参与负反馈** ——
    // 它的注入分数没参与选择，轮砸了不能证明它没用。
    assert!(
        (salience_of(&bus, "l_fallback") - 0.625).abs() < 1e-9,
        "fallback 注入只吃正反馈：0.625，实际 {}",
        salience_of(&bus, "l_fallback")
    );
    // ranked 注入照跌（单次打回轻罚档）
    assert!((salience_of(&bus, "l_injected") - 0.53125).abs() < 1e-9);
}

/// 连续两版都不过 → rejections=2，重罚档 ×0.75。
struct FailTwice;

impl SoftReviewer for FailTwice {
    fn review<'a>(&'a self, input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput> {
        Box::pin(async move {
            if input.attempt <= 2 {
                SoftReviewOutput {
                    score: 40.0,
                    issues: vec![ReviewIssue::blocker("r1", "还是不行")],
                    rationale: "连续不过".into(),
                    applied: Vec::new(),
                }
            } else {
                SoftReviewOutput {
                    score: 90.0,
                    issues: Vec::new(),
                    rationale: "三版过了".into(),
                    applied: Vec::new(),
                }
            }
        })
    }
}

#[tokio::test]
async fn a_twice_rejected_turn_demotes_harder() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    seed_lessons(&bus);
    // AutoApprove：两版都被软审打回（rejections=2），任务最终在第三版通过 ——
    // 纯"两次打回"场景，不掺失败任务。
    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(FailTwice))
            .with_runtime(
                AgentId::from_raw("writer"),
                Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
            )
            .with_broker(Arc::new(crate::runtime::AutoApproveBroker)),
    );

    o.run_turn(RunTurn {
        input: "干一件连砸两次的活".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: injected_only_l1(),
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    // 两次打回 = 系统性没干好 → ×0.75：0.5→0.625→0.46875
    let s = salience_of(&bus, "l_injected");
    assert!(
        (s - 0.46875).abs() < 1e-9,
        "两次打回走重罚档 0.75：0.46875，实际 {s}"
    );
}

#[tokio::test]
async fn a_clean_turn_only_accrues_the_positive_feedback() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    seed_lessons(&bus);
    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass)).with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        ),
    );

    o.run_turn(RunTurn {
        input: "干一件顺的活".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: injected_only_l1(),
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    let s = salience_of(&bus, "l_injected");
    assert!((s - 0.625).abs() < 1e-9, "干净轮只涨不跌：0.625，实际 {s}");
}

#[tokio::test]
async fn a_cancelled_turn_never_demotes_its_lessons() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    seed_lessons(&bus);
    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(FailOnce)).with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        ),
    );

    let (handle, token) = crate::core::cancel::pair();
    handle.cancel();

    o.run_turn(RunTurn {
        input: "刚提交就反悔".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: injected_only_l1(),
        cancel: token,
    })
    .await
    .unwrap();

    // 取消是用户行为，不是"经验没用"的证据 —— 但正反馈（命中登记）发生在
    // run 开始、收尾检查点之前，已经入账；取消路径只承诺**不再额外跌**。
    assert!(
        (salience_of(&bus, "l_injected") - 0.625).abs() < 1e-9,
        "取消轮：涨了的不收回，也不追加跌"
    );
}

/* ================================================================== *
 * L2 技能层：聚类沉淀
 *
 * 攒够了才沉淀（≥3 条同主题、合计命中 ≥5 次），同簇再被扫到必须被
 * store 判重拦下 —— "技能亮了几次"必须等于真实新增数。
 * ================================================================== */

const WEEKLY_LESSONS: [&str; 3] = [
    "写周报前先看上周的周报结构，别自己另起炉灶",
    "写周报要列出本周的进度百分比，别只写做了什么",
    "写周报的结论部分必须有数据来源，不能只有判断",
];

#[tokio::test]
async fn repeated_same_theme_lessons_crystallize_into_one_skill_exactly_once() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan(), one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    // 三条同源经验，先各喂两次命中（合计 6 ≥ 5 的沉淀门槛）
    for (i, body) in WEEKLY_LESSONS.iter().enumerate() {
        bus.with_store(|s| {
            s.save_lesson(
                &format!("l{i}"),
                &RunId::from_raw("seed"),
                body,
                crate::bus::now_ms() - 3600_000 + i as i64,
            )
        })
        .unwrap();
    }
    for _ in 0..2 {
        bus.with_store(|s| s.mark_lessons_hit(&["l0", "l1", "l2"], 2000))
            .unwrap();
    }
    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass)).with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        ),
    );

    let skill_events = |bus: &Arc<EventBus>, run: &RunId| -> usize {
        bus.events_of(run)
            .unwrap()
            .iter()
            .filter(|e| matches!(&e.body, EventBody::MemorySaved(m) if m.kind == MemoryKind::Skill))
            .count()
    };

    // 第一轮：三条凑齐 → 沉淀恰好一个技能
    let run1 = RunId::new();
    let _ = run1; // run_turn 内部自建 RunId，这里只看返回的报告
    let report1 = o
        .run_turn(RunTurn {
            input: "写一份周报".into(),
            session_id: None,
            history: Vec::new(),
            lessons: Vec::new(),
            recalls: Vec::new(),
            cancel: CancelToken::never(),
        })
        .await
        .unwrap();
    let skills = bus.with_store(|s| s.recent_skills(10)).unwrap();
    assert_eq!(
        skills.len(),
        1,
        "三条同源 + 命中够：应沉淀一个技能：{skills:?}"
    );
    assert!(
        skills[0].body.contains(WEEKLY_LESSONS[2]),
        "成员正文必须在技能里"
    );
    assert_eq!(
        skill_events(&bus, &report1.run_id),
        1,
        "第一轮恰好发一次 kind=skill 的 memory.saved"
    );

    // 第二轮：同簇还在 → store 判重拦下，面板不能再亮一次
    let report2 = o
        .run_turn(RunTurn {
            input: "再写一份周报".into(),
            session_id: None,
            history: Vec::new(),
            lessons: Vec::new(),
            recalls: Vec::new(),
            cancel: CancelToken::never(),
        })
        .await
        .unwrap();
    assert_eq!(
        bus.with_store(|s| s.recent_skills(10)).unwrap().len(),
        1,
        "同簇不得沉淀第二份"
    );
    assert_eq!(
        skill_events(&bus, &report2.run_id),
        0,
        "判重命中不发事件 —— 否则每轮都假亮一次"
    );
}

/// SQLite 的召回池只含上线技能，草稿不在里面。判重必须另查“未归档全量”，
/// 否则草稿已经落库但下一轮看不见，同一条经验会以单条通道再长一份。
#[tokio::test]
async fn sqlite_draft_skill_blocks_second_crystallization() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan(), one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(
        crate::store::sqlite::SqliteStore::open_memory().unwrap(),
    )));
    for (i, body) in WEEKLY_LESSONS.iter().enumerate() {
        bus.with_store(|s| {
            s.save_lesson_in(
                "main",
                &format!("l{i}"),
                &RunId::from_raw("seed"),
                body,
                crate::bus::now_ms() - 3600_000 + i as i64,
            )
        })
        .unwrap();
    }
    for _ in 0..2 {
        bus.with_store(|s| s.mark_lessons_hit(&["l0", "l1", "l2"], 2000))
            .unwrap();
    }
    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass)).with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        ),
    );

    let turn = |input: &str| RunTurn {
        input: input.into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: Vec::new(),
        cancel: CancelToken::never(),
    };

    o.run_turn(turn("写一份周报")).await.unwrap();
    assert_eq!(
        bus.with_store(|s| s.recent_skills(10)).unwrap().len(),
        1,
        "第一轮应落一条技能草稿"
    );

    // 模拟召回命中：两条成员到 3 次，单条通道已够门槛
    bus.with_store(|s| s.mark_lessons_hit(&["l0", "l2"], 2000))
        .unwrap();
    o.run_turn(turn("再写一份周报")).await.unwrap();
    let skills = bus.with_store(|s| s.recent_skills(10)).unwrap();
    assert_eq!(skills.len(), 1, "草稿必须挡住同主题再沉淀：{skills:?}");
}

/// 技能参与注入后，正负反馈对技能一视同仁（第十四批）：
/// 被注入的技能在打回轮同样跌 salience —— 技能不是只涨不跌的特权阶层。
#[tokio::test]
async fn an_injected_skill_gets_demoted_like_a_lesson() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    bus.with_store(|s| {
        s.save_skill(
            "sk_1",
            &RunId::from_raw("seed"),
            "写周报前先看上周的周报结构…（3 条同主题经验）",
            "【技能】以下 3 条经验是同一类做法…",
            "写周报前先看上周的周报结构",
            1000,
        )
    })
    .unwrap();

    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(FailOnce))
            .with_runtime(
                AgentId::from_raw("writer"),
                Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
            )
            // AutoApprove 让 attempt2 走完 —— 纯打回（0.85 档）而非失败轮（0.75 档），
            // 坑 53 的教训：不配 broker，审批被拒会把场景偷偷变成"失败任务"。
            .with_broker(Arc::new(crate::runtime::AutoApproveBroker)),
    );

    o.run_turn(RunTurn {
        input: "干一件会砸的活".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        // 技能条目走同一张召回账本：injected=true，reason=skill
        recalls: vec![RecallLogEntry {
            lesson_id: "sk_1".into(),
            score: 0.9,
            injected: true,
            reason: "skill",
        }],
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    // run 开始命中涨（0.5 → 0.625），打回轮跌（× 0.85 软罚档）→ 0.53125
    let sk = bus
        .with_store(|s| Ok(s.recent_skills(10).unwrap().remove(0)))
        .unwrap();
    assert!(
        (sk.salience - 0.53125).abs() < 1e-9,
        "技能应与经验同罚：0.5→0.625→0.53125，实际 {}",
        sk.salience
    );
    assert_eq!(sk.hits, 1, "命中史照记");
}

/* ================================================================== *
 * 任务级归因（第十四批）：多任务轮里只有砸掉的任务才连坐它的经验。
 * ================================================================== */

/// 两任务计划：任务标题按真实形态给 —— 与各自的经验有字面重叠。
fn two_task_plan() -> PlanStep {
    PlanStep::Tasks(PlanDraft {
        remember: Vec::new(),
        rationale: "两个互不依赖的任务".into(),
        tasks: vec![
            TaskDraft {
                key: "weekly".into(),
                title: "整理周报的进度数据".into(),
                goal: "把本周进度列成表".into(),
                assignee: AgentId::from_raw("writer"),
                acceptance: vec![AcceptanceCriterion::soft("s1", "结论清楚", 1.0)],
                deps: Vec::new(),
            },
            TaskDraft {
                key: "art".into(),
                title: "绘制产品宣传插画".into(),
                goal: "出一张宣传图".into(),
                assignee: AgentId::from_raw("writer"),
                acceptance: vec![AcceptanceCriterion::soft("s2", "图能看", 1.0)],
                deps: Vec::new(),
            },
        ],
    })
}

/// 只打回「周报」任务的 attempt=1 —— 另一个任务一次过。
struct RejectWeeklyOnly;

impl SoftReviewer for RejectWeeklyOnly {
    fn review<'a>(&'a self, input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput> {
        Box::pin(async move {
            if input.attempt == 1 && input.task.title.contains("周报") {
                SoftReviewOutput {
                    score: 58.0,
                    issues: vec![ReviewIssue::blocker("r1", "首版单薄")],
                    rationale: "首版不过".into(),
                    applied: Vec::new(),
                }
            } else {
                SoftReviewOutput {
                    score: 90.0,
                    issues: Vec::new(),
                    rationale: "过了".into(),
                    applied: Vec::new(),
                }
            }
        })
    }
}

#[tokio::test]
async fn multi_task_turn_demotes_only_lessons_tied_to_the_failed_task() {
    let planner = Arc::new(ScriptedPlanner::new(vec![two_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    bus.with_store(|s| {
        s.save_lesson(
            "l_weekly",
            &RunId::from_raw("seed"),
            "写周报要列出进度百分比",
            crate::bus::now_ms() - 1200_000,
        )
    })
    .unwrap();
    bus.with_store(|s| {
        s.save_lesson(
            "l_art",
            &RunId::from_raw("seed"),
            "插画配色要先确认品牌色",
            crate::bus::now_ms() - 600_000,
        )
    })
    .unwrap();

    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(RejectWeeklyOnly))
            .with_runtime(
                AgentId::from_raw("writer"),
                Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
            )
            .with_broker(Arc::new(crate::runtime::AutoApproveBroker)),
    );

    o.run_turn(RunTurn {
        input: "整理周报数据并画一张插画".into(),
        session_id: None,
        history: Vec::new(),
        // 契约：injected recalls 与 lessons 同序 —— 归因靠这个配对拿正文
        lessons: vec![
            "写周报要列出进度百分比".into(),
            "插画配色要先确认品牌色".into(),
        ],
        recalls: vec![
            RecallLogEntry {
                lesson_id: "l_weekly".into(),
                score: 0.9,
                injected: true,
                reason: "ranked",
            },
            RecallLogEntry {
                lesson_id: "l_art".into(),
                score: 0.8,
                injected: true,
                reason: "ranked",
            },
        ],
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    // 周报任务被打回 → 它的经验跌：0.5→0.625→0.53125
    let weekly = salience_of(&bus, "l_weekly");
    assert!(
        (weekly - 0.53125).abs() < 1e-9,
        "坏任务沾边的经验应跌到 0.53125，实际 {weekly}"
    );
    // 插画任务好好的 → 它的经验豁免：命中涨到 0.625 就停
    let art = salience_of(&bus, "l_art");
    assert!(
        (art - 0.625).abs() < 1e-9,
        "好任务的经验不该连坐：0.625，实际 {art}"
    );
}

/// 第十八批：打回文案与任务 title 用词完全不同（「输出说明文档」被打回
/// 「文档里没写价格区间」）。归因的第二信号源（打回文案）是唯一能把
/// 相关经验拉进名单的通道 —— 只看 title 时这条经验会漏罚。
struct RejectDocOnce;

impl SoftReviewer for RejectDocOnce {
    fn review<'a>(&'a self, input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput> {
        Box::pin(async move {
            if input.attempt == 1 && input.task.title.contains("说明文档") {
                SoftReviewOutput {
                    score: 55.0,
                    issues: vec![ReviewIssue::blocker("r1", "文档里没写价格区间")],
                    rationale: "缺关键数据".into(),
                    applied: Vec::new(),
                }
            } else {
                SoftReviewOutput {
                    score: 90.0,
                    issues: Vec::new(),
                    rationale: "过了".into(),
                    applied: Vec::new(),
                }
            }
        })
    }
}

fn two_task_doc_plan() -> PlanStep {
    PlanStep::Tasks(PlanDraft {
        remember: Vec::new(),
        rationale: "两个互不依赖的任务".into(),
        tasks: vec![
            TaskDraft {
                key: "doc".into(),
                // title 与下面的经验正文**零字面交集**（实测验证过）——
                // 归因只能靠打回文案的同型重叠把这条经验拉进名单。
                title: "输出说明文档".into(),
                goal: "写一份产品说明".into(),
                assignee: AgentId::from_raw("writer"),
                acceptance: vec![AcceptanceCriterion::soft("d1", "内容完整", 1.0)],
                deps: Vec::new(),
            },
            TaskDraft {
                key: "art".into(),
                title: "绘制插画".into(),
                goal: "出一张宣传图".into(),
                assignee: AgentId::from_raw("writer"),
                acceptance: vec![AcceptanceCriterion::soft("a1", "图能看", 1.0)],
                deps: Vec::new(),
            },
        ],
    })
}

/// 归因第二信号源（第十八批）：经验正文与坏任务 **title** 零交集、
/// 但与该任务的**打回文案**同型重叠 → 照样进归因名单照跌；
/// 无关任务的经验照旧豁免。
#[tokio::test]
async fn rejections_tie_a_lesson_to_its_task_even_when_titles_do_not_overlap() {
    let planner = Arc::new(ScriptedPlanner::new(vec![two_task_doc_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    bus.with_store(|s| {
        s.save_lesson(
            "l_price",
            &RunId::from_raw("seed"),
            "产品介绍要写清价格区间",
            crate::bus::now_ms() - 1_200_000,
        )
    })
    .unwrap();
    bus.with_store(|s| {
        s.save_lesson(
            "l_art",
            &RunId::from_raw("seed"),
            "插画配色要先确认品牌色",
            crate::bus::now_ms() - 600_000,
        )
    })
    .unwrap();

    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(RejectDocOnce))
            .with_runtime(
                AgentId::from_raw("writer"),
                Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
            )
            .with_broker(Arc::new(crate::runtime::AutoApproveBroker)),
    );

    o.run_turn(RunTurn {
        input: "写一份产品说明，再画一张插画".into(),
        session_id: None,
        history: Vec::new(),
        lessons: vec![
            "产品介绍要写清价格区间".into(),
            "插画配色要先确认品牌色".into(),
        ],
        recalls: vec![
            RecallLogEntry {
                lesson_id: "l_price".into(),
                score: 0.9,
                injected: true,
                reason: "ranked",
            },
            RecallLogEntry {
                lesson_id: "l_art".into(),
                score: 0.8,
                injected: true,
                reason: "ranked",
            },
        ],
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    // 文档任务被打回：它的经验靠打回文案（「没写价格区间」↔「写清价格区间」）
    // 的同型重叠进名单 → 0.5→0.625→0.53125。title-only 判据下这里会漏罚。
    let price = salience_of(&bus, "l_price");
    assert!(
        (price - 0.53125).abs() < 1e-9,
        "与坏任务打回文案同型的经验应跌到 0.53125（title-only 判据会漏），实际 {price}"
    );
    // 插画任务好好的 → 豁免
    let art = salience_of(&bus, "l_art");
    assert!(
        (art - 0.625).abs() < 1e-9,
        "好任务的经验不该连坐：0.625，实际 {art}"
    );
}

/// L3 反思（最小版）：休眠经验（30 天没被判重、从未被注入）在轮收尾时
/// 自动归档出池 —— 治理是静默的，可观测面是池子里它消失了。
#[tokio::test]
async fn dormant_lessons_get_archived_by_reflection_after_a_turn() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let now = crate::bus::now_ms();
    let day: i64 = 24 * 3600 * 1000;
    bus.with_store(|s| {
        s.save_lesson(
            "l_dormant",
            &RunId::from_raw("seed"),
            "很久以前的一条老经验",
            now - 40 * day,
        )
    })
    .unwrap();
    bus.with_store(|s| {
        s.save_lesson(
            "l_active",
            &RunId::from_raw("seed"),
            "昨天刚记的新经验",
            now - day,
        )
    })
    .unwrap();

    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass)).with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        ),
    );
    o.run_turn(RunTurn {
        input: "随便干点什么".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: Vec::new(),
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    let ids: Vec<String> = bus
        .with_store(|s| {
            Ok(s.recent_lesson_rows(32)
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect())
        })
        .unwrap();
    assert!(
        !ids.contains(&"l_dormant".to_string()),
        "休眠经验应被反思归档：{ids:?}"
    );
    assert!(
        ids.contains(&"l_active".to_string()),
        "活跃经验要留：{ids:?}"
    );
}

/* ================================================================== *
 * L3 错误模式（第十五批）：反复出现的同型打回沉淀成"别再犯"条目。
 * ================================================================== */

/// 打回时给同型不同措辞的 issue message（轮换），attempt ≥ 2 放行。
/// message 的多样性是刻意的：reason 是模板文案（「验收得分 X 低于…」），
/// 三轮模板打回 = 拷贝堆，永远沉淀不出来；语义在 issue message 里。
/// 计数器放在实例里（不用 static）—— cargo test 并行跑测试，全局可变
/// 状态会互相污染，flake 起来没头绪。
struct RejectWithVariedIssues {
    count: Mutex<u32>,
}

impl RejectWithVariedIssues {
    fn new() -> Self {
        RejectWithVariedIssues {
            count: Mutex::new(0),
        }
    }
}

impl SoftReviewer for RejectWithVariedIssues {
    fn review<'a>(&'a self, input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput> {
        Box::pin(async move {
            if input.attempt == 1 {
                // 取一个措辞并自增 —— 三次打回必须是三条**不同措辞**的
                // 同型文案，否则 pairwise Dice = 1.0 全是拷贝堆，被质的
                // 门槛拦下（这正是拷贝堆防线在工作的证据）。
                let message = {
                    let mut n = self.count.lock().unwrap();
                    let m = match *n {
                        0 => "周报里没写进度百分比",
                        1 => "周报缺少进度百分比数据",
                        2 => "周报的进度百分比没有列出来",
                        _ => "周报漏了进度百分比这一栏",
                    };
                    *n += 1;
                    m
                };
                SoftReviewOutput {
                    score: 58.0,
                    issues: vec![crate::domain::entity::ReviewIssue::blocker("r1", message)],
                    rationale: "首版不过".into(),
                    applied: Vec::new(),
                }
            } else {
                SoftReviewOutput {
                    score: 90.0,
                    issues: Vec::new(),
                    rationale: "二版过了".into(),
                    applied: Vec::new(),
                }
            }
        })
    }
}

#[tokio::test]
async fn repeated_same_type_rejections_crystallize_into_one_pattern_exactly_once() {
    let planner = Arc::new(ScriptedPlanner::new(vec![
        one_task_plan(),
        one_task_plan(),
        one_task_plan(),
        one_task_plan(),
    ]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let o = Arc::new(
        Orchestrator::new(
            bus.clone(),
            planner,
            Arc::new(RejectWithVariedIssues::new()),
        )
        .with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        )
        .with_broker(Arc::new(crate::runtime::AutoApproveBroker)),
    );
    let turn = |input: &str| RunTurn {
        input: input.into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: Vec::new(),
        cancel: CancelToken::never(),
    };

    // 第 1、2 轮：1、2 条问题文本 < 门槛 3，不沉淀
    o.run_turn(turn("写一份周报")).await.unwrap();
    o.run_turn(turn("再写一份周报")).await.unwrap();
    assert!(
        bus.with_store(|s| s.recent_patterns(10))
            .unwrap()
            .is_empty(),
        "两次打回够不上系统性门槛"
    );

    // 第 3 轮：第 3 条同型文本到位 → 沉淀恰好一条错误模式 + 一次事件
    let report3 = o.run_turn(turn("第三份周报")).await.unwrap();
    let patterns = bus.with_store(|s| s.recent_patterns(10)).unwrap();
    assert_eq!(
        patterns.len(),
        1,
        "三次同型打回应沉淀一个模式：{patterns:?}"
    );
    let body = &patterns[0].body;
    for m in ["没写进度百分比", "缺少进度百分比数据", "没有列出来"] {
        assert!(body.contains(m), "打回原文必须在模式正文里：{body}");
    }
    let pattern_events = bus
        .events_of(&report3.run_id)
        .unwrap()
        .iter()
        .filter(|e| {
            matches!(&e.body, EventBody::MemorySaved(m) if m.kind == crate::domain::MemoryKind::Pattern)
        })
        .count();
    assert_eq!(pattern_events, 1, "沉淀时刻恰好发一次 kind=pattern 事件");

    // 第 4 轮：簇长大但 title 不带计数 → store 判重拦下，不重复沉淀
    o.run_turn(turn("第四份周报")).await.unwrap();
    assert_eq!(
        bus.with_store(|s| s.recent_patterns(10)).unwrap().len(),
        1,
        "title 不变，同簇不得沉淀第二份"
    );
}

/// 错误模式与经验/技能同吃正负反馈：注入了它的打回轮同样跌 salience。
#[tokio::test]
async fn an_injected_pattern_gets_demoted_like_a_lesson() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    bus.with_store(|s| {
        s.save_pattern(
            "p_1",
            &RunId::from_raw("seed"),
            "周报里没写进度百分比…（同类打回）",
            "【错误模式】以下 3 次打回是同一类问题…",
            "周报里没写进度百分比",
            1000,
        )
    })
    .unwrap();

    let o = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(FailOnce))
            .with_runtime(
                AgentId::from_raw("writer"),
                Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
            )
            .with_broker(Arc::new(crate::runtime::AutoApproveBroker)),
    );

    o.run_turn(RunTurn {
        input: "干一件会砸的活".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        // 错误模式条目走同一张召回账本：injected=true，reason=pattern
        recalls: vec![RecallLogEntry {
            lesson_id: "p_1".into(),
            score: 0.9,
            injected: true,
            reason: "pattern",
        }],
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    // run 开始命中涨（0.5 → 0.625），打回轮跌（× 0.85 软罚档）→ 0.53125
    let p = bus
        .with_store(|s| Ok(s.recent_patterns(10).unwrap().remove(0)))
        .unwrap();
    assert!(
        (p.salience - 0.53125).abs() < 1e-9,
        "错误模式应与经验同罚：0.5→0.625→0.53125，实际 {}",
        p.salience
    );
    assert_eq!(p.hits, 1, "命中史照记");
}

/* ================================================================== *
 * 长期事实（L1b）：plan 里带回来的 remember[]
 *
 * 这条链路有三个容易断的地方，缺一条就"看起来记住了其实没有"：
 *   1. 写库（store）—— 不写库，压缩/重启就丢；
 *   2. 过滤（vet）—— 一次性语境不能进长期层，否则下一轮拿着错误前提开工；
 *   3. 刷缓存（FactCell）—— 不刷，面板上有、下一轮 prompt 里没有。
 * ================================================================== */

#[tokio::test]
async fn remember_is_not_rejected_when_fact_pool_is_already_over_budget() {
    use crate::core::memory::{FactKind, MemoryDraft};

    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    // 先塞一条超过 FACT_POOL_CHARS 的旧事实，模拟真机上导入的超长项目记忆。
    bus.with_store(|s| s.put_fact("big", "env", &"旧".repeat(3000), false, None, 0))
        .unwrap();
    let planner = Arc::new(ScriptedPlanner::new(vec![PlanStep::Tasks(PlanDraft {
        remember: vec![MemoryDraft {
            kind: FactKind::Env,
            text: "预算已满也不该丢的事实".into(),
            why: "用户明确要求记住".into(),
        }],
        rationale: "只记住一句话".into(),
        tasks: Vec::new(),
    })]));
    let orch = Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass));

    orch.run_turn(RunTurn {
        input: "记住：预算已满也不该丢的事实".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: Vec::new(),
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    let facts = bus.with_store(|s| s.list_facts(20)).unwrap();
    assert!(
        facts.iter().any(|f| f.body == "预算已满也不该丢的事实"),
        "事实池超预算时仍必须落库，不能只回一句「记下了」：{facts:?}"
    );
}

#[tokio::test]
async fn remember_from_plan_lands_in_store_and_refreshes_cache() {
    use crate::core::memory::{FactKind, MemoryDraft};

    let planner = Arc::new(ScriptedPlanner::new(vec![PlanStep::Tasks(PlanDraft {
        remember: vec![
            // 跨会话成立 → 该落
            MemoryDraft {
                kind: FactKind::Env,
                text: "游戏根目录在 D:\\Games".into(),
                why: "用户明确要求记住".into(),
            },
            // 一次性语境 → 必须被 vet 拦掉
            MemoryDraft {
                kind: FactKind::Project,
                text: "这轮先别用浏览器".into(),
                why: "临时要求".into(),
            },
        ],
        rationale: "先记一条事实，再干活".into(),
        tasks: vec![TaskDraft {
            key: "work".into(),
            title: "干活".into(),
            goal: "把活干完".into(),
            assignee: AgentId::from_raw("writer"),
            acceptance: Vec::new(),
            deps: Vec::new(),
        }],
    })]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let cell = FactCell::empty();
    let orch = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass))
            .with_runtime(
                AgentId::from_raw("writer"),
                Arc::new(MockRuntime::new("writer", Profile::Write)),
            )
            .with_facts(cell.clone()),
    );

    let report = orch
        .run_turn(RunTurn {
            input: "记住：我的游戏根目录在 D:\\Games".into(),
            session_id: None,
            history: Vec::new(),
            lessons: Vec::new(),
            recalls: Vec::new(),
            cancel: CancelToken::never(),
        })
        .await
        .unwrap();
    assert!(report.all_done(), "记事实不该影响干活");

    let facts = bus.with_store(|s| s.list_facts(10)).unwrap();
    assert_eq!(facts.len(), 1, "只有跨会话成立的那条能落库：{facts:?}");
    assert_eq!(facts[0].body, "游戏根目录在 D:\\Games");
    assert_eq!(facts[0].kind, "env");

    // 缓存必须立刻刷新 —— 否则"下一轮新会话也能看到"这条承诺就是假的
    let block = cell.block();
    assert!(
        block.contains("D:\\Games"),
        "事实没进缓存，下一轮 prompt 看不到：{block}"
    );
    assert!(!block.contains("这轮"), "一次性语境混进了长期层：{block}");
}

#[tokio::test]
async fn duplicated_fact_is_refreshed_not_written_twice() {
    use crate::core::memory::{FactKind, MemoryDraft};

    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    // 先预置一条
    bus.with_store(|s| {
        s.put_fact(
            "mem_pre",
            "env",
            "游戏根目录在 D:\\Games",
            false,
            None,
            1000,
        )
    })
    .unwrap();

    let planner = Arc::new(ScriptedPlanner::new(vec![PlanStep::Tasks(PlanDraft {
        remember: vec![MemoryDraft {
            kind: FactKind::Env,
            text: "游戏根目录在  D:\\Games ".into(),
            why: "用户又说了一遍".into(),
        }],
        rationale: "重复记同一条".into(),
        tasks: vec![TaskDraft {
            key: "work".into(),
            title: "干活".into(),
            goal: "把活干完".into(),
            assignee: AgentId::from_raw("writer"),
            acceptance: Vec::new(),
            deps: Vec::new(),
        }],
    })]));
    let orch = Arc::new(
        Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass)).with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write)),
        ),
    );
    orch.run_turn(RunTurn {
        input: "再记一次游戏根目录".into(),
        session_id: None,
        history: Vec::new(),
        lessons: Vec::new(),
        recalls: Vec::new(),
        cancel: CancelToken::never(),
    })
    .await
    .unwrap();

    assert_eq!(
        bus.with_store(|s| s.list_facts(10)).unwrap().len(),
        1,
        "同一事实写两次应当判重，不是两行"
    );
}

/* ================================================================== *
 * A3：技能按 Agent 分发
 *
 * 以前一轮注入的经验/技能是**一份**，发给了所有执行器；干研究的人
 * 拿到"写周报别用表格"，与他的活毫无关系。分发之后每条任务只带走
 * 自己用得上的最多两条，不沾边就一条都不带。
 * ================================================================== */

#[test]
fn skills_are_distributed_per_task_instead_of_broadcast() {
    let run = RunId::new();
    let write = Task::new(&run, "把结论写成文件", "内容写成 notes/weekly.md", 0);
    let search = Task::new(
        &run,
        "查 Rust 异步运行时的最新资料",
        "搜索异步运行时的最新版本",
        0,
    );
    let injected = vec![
        (
            "l_write".to_string(),
            "写文件前先确认 notes 目录存在，缺目录先建".to_string(),
        ),
        (
            "l_search".to_string(),
            "搜索时带上时间范围与站点，不要只搜一句原话".to_string(),
        ),
    ];

    let w = skills_for_task(&injected, &write);
    assert_eq!(w.len(), 1, "写文件任务只该拿到写文件那条：{w:?}");
    assert!(w[0].contains("notes"), "{w:?}");

    let s = skills_for_task(&injected, &search);
    assert_eq!(s.len(), 1, "搜索任务只该拿到搜索那条：{s:?}");
    assert!(s[0].contains("搜索"), "{s:?}");

    // 与本轮注入完全不沾边的任务：一条都不发，别把 prompt 塞满。
    let none = skills_for_task(&injected, &Task::new(&run, "算个数", "一加一等于几", 0));
    assert!(none.is_empty(), "{none:?}");
}

/* ---------- 主助理自答 ---------- */

/// 主助理自己答一句话时，验收模型一次都不该被调用。
struct NeverReview;
impl SoftReviewer for NeverReview {
    fn review<'a>(&'a self, _input: SoftReviewInput<'a>) -> BoxFuture<'a, SoftReviewOutput> {
        panic!("主助理自答不该走验收");
    }
}

#[tokio::test]
async fn main_self_answer_skips_review_and_delivery_recap() {
    // 用户原话：「我已经收到消息了，不就是已经交付了」。
    // 一句天气回答再让模型打 58 分、回炉一次，只会把 30 秒拖成 76 秒。
    let planner = Arc::new(ScriptedPlanner::new(vec![PlanStep::Tasks(PlanDraft {
        remember: Vec::new(),
        rationale: "闲聊：主助理直接回应".into(),
        tasks: vec![TaskDraft {
            key: "answer".into(),
            title: "回应".into(),
            goal: "你好".into(),
            assignee: AgentId::from_raw("main"),
            acceptance: vec![AcceptanceCriterion::soft("answer", "自然回应", 1.0)],
            deps: Vec::new(),
        }],
    })]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let orch = Orchestrator::new(bus.clone(), planner, Arc::new(NeverReview)).with_runtime(
        AgentId::from_raw("main"),
        Arc::new(MockRuntime::new("main", Profile::Write).with_delay(0)),
    );

    let report = orch.run("你好").await.expect("主助理自答应该能跑完");
    assert!(report.all_done());
    assert_eq!(report.rejections, 0, "不该有打回");
    assert!(
        report.summary.is_empty(),
        "自答不该生成交付汇报：{}",
        report.summary
    );

    let events = bus.events_of(&report.run_id).unwrap();
    let ks = kinds(&events);
    assert!(!ks.contains(&"task.rejected"), "不该出现打回事件：{ks:?}");
    assert!(
        !events.iter().any(|e| matches!(
            &e.body,
            EventBody::AgentMessage(p) if p.agent_id.as_str() == "planner"
        )),
        "不该再发一条 planner 的「做完了」：{ks:?}"
    );
}

#[test]
fn project_note_is_read_from_the_wire_prefix() {
    assert_eq!(
        project_from_input("项目目录：main/\n\n今天天气如何"),
        Some("main".to_string())
    );
    assert_eq!(
        project_from_input("附件：a.png\n\n项目目录：game-mod/"),
        Some("game-mod".to_string())
    );
}

#[test]
fn project_note_is_stripped_before_the_planner_sees_it() {
    // 用户原话：「第一次发送需要加载模型，加载完没有回复」——项目注记被 planner
    // 当成"记住项目目录"，于是回一句「只是记东西」。注记必须只给 cwd 用。
    assert_eq!(conversation_input("项目目录：main/\n\n下午好"), "下午好");
    assert_eq!(
        conversation_input("项目目录：game-mod/\n\n改一下这个材质"),
        "改一下这个材质"
    );
    assert_eq!(
        conversation_input("附件（已保存到工作区，可直接读取）：\n- a.png\n\n看看这张图"),
        "附件（已保存到工作区，可直接读取）：\n- a.png\n\n看看这张图"
    );
    assert_eq!(conversation_input("没有注记"), "没有注记");
}

#[test]
fn project_note_never_escapes_the_workspace() {
    assert_eq!(project_from_input("项目目录：../../etc/\n\n干活"), None);
    assert_eq!(project_from_input("项目目录：../main\n\n干活"), None);
    assert_eq!(project_from_input("项目目录：C:\\Windows\\\n\n干活"), None);
    assert_eq!(project_from_input("没有项目说明"), None);
}

/* ================================================================== *
 * 意图级验收
 * ================================================================== */

/// 固定答案的判定器。这组测试关心"判定结果怎么用"，不是怎么判。
struct FixedIntent(IntentVerdict);

impl IntentReviewer for FixedIntent {
    fn verify<'a>(&'a self, _input: IntentInput<'a>) -> BoxFuture<'a, IntentVerdict> {
        let v = self.0.clone();
        Box::pin(async move { v })
    }
}

fn build_with_intent(
    planner: Arc<dyn Planner>,
    verdict: IntentVerdict,
) -> (Arc<Orchestrator>, Arc<EventBus>) {
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let o = Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass))
        .with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        )
        .with_intent_reviewer(Arc::new(FixedIntent(verdict)));
    (Arc::new(o), bus)
}

#[tokio::test]
async fn steward_turns_a_gap_into_rework_and_stops_after_two_rounds() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let orch = Orchestrator::new(bus.clone(), planner, Arc::new(AlwaysPass))
        .with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(MockRuntime::new("writer", Profile::Write).with_delay(0)),
        )
        .with_runtime(
            AgentId::from_raw("main"),
            Arc::new(MockRuntime::new("main", Profile::Write).with_delay(0)),
        )
        .with_intent_reviewer(Arc::new(FixedIntent(IntentVerdict::Gap {
            reason: "少一样东西".into(),
            missing: vec!["没把第二条改成交房租".into()],
        })))
        .with_steward(true);

    let report = orch.run("把 keep.md 的第二条改掉").await.unwrap();

    // 第一张是原计划，后面两张是复核缺口换来的返工单；第三轮不再返工。
    assert_eq!(report.tasks.len(), 3, "{:?}", report.tasks);
    assert!(report.tasks[1].title.contains("返工"), "{:?}", report.tasks[1]);
    assert!(report.tasks[2].title.contains("第 2 轮"), "{:?}", report.tasks[2]);
    assert!(
        report.all_done(),
        "返工任务是补缺口，不该把整轮打成失败：{:?}",
        report.tasks
    );
}

#[tokio::test]
async fn a_gap_only_changes_the_wording_not_the_task_state() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let (orch, bus) = build_with_intent(
        planner,
        IntentVerdict::Gap {
            reason: "少一样东西".into(),
            missing: vec!["没把第二条改成交房租".into()],
        },
    );

    let report = orch.run("把 keep.md 的第二条改掉").await.unwrap();

    assert!(report.all_done(), "缺口不许把已经交过的任务打成失败");
    assert!(
        matches!(report.intent, Some(IntentVerdict::Gap { .. })),
        "{:?}",
        report.intent
    );
    assert!(report.summary.contains("还差"), "{}", report.summary);
    assert!(
        report.summary.contains("没把第二条改成交房租"),
        "缺口要具体到用户能照着补：{}",
        report.summary
    );

    // 结论必须落成事件：只写在 RunReport 里的话，回放和按轮查询都看不到
    let events = bus.events_of(&report.run_id).unwrap();
    let verdict_ev = events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::IntentVerdict(p) => Some(p),
            _ => None,
        })
        .expect("应有一条 intent.verdict 事件");
    assert_eq!(verdict_ev.ok, Some(false));
    assert_eq!(verdict_ev.verdict, "gap");
    assert_eq!(verdict_ev.missing, vec!["没把第二条改成交房租".to_string()]);
    assert_eq!(
        kinds(&events)
            .iter()
            .filter(|k| **k == "intent.verdict")
            .count(),
        1,
        "一轮只该有一个结论"
    );
}

#[tokio::test]
async fn requested_csv_without_evidence_overrides_a_passing_reviewer() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let (orch, bus) = build_with_intent(planner, IntentVerdict::Met { reason: "测试桩通过".into() });
    let report = orch.run("读取 input.csv，输出到 reports/结果.csv，表头为姓名、金额。").await.unwrap();
    let verdict = report.intent.as_ref().unwrap();
    assert_eq!(verdict.ok(), Some(false));
    assert_eq!(verdict.missing().len(), 1);
    assert!(verdict.missing()[0].contains("reports/结果.csv"));
    assert!(bus.events_of(&report.run_id).unwrap().iter().any(|event| {
        matches!(&event.body, EventBody::IntentVerdict(v) if v.verifier == "artifact-evidence")
    }));
}

#[tokio::test]
async fn a_met_verdict_adds_no_noise_to_the_report() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let (orch, _bus) = build_with_intent(
        planner,
        IntentVerdict::Met {
            reason: "文件里确实有".into(),
        },
    );
    let report = orch.run("把 keep.md 的第二条改掉").await.unwrap();
    assert!(report.all_done());
    assert_eq!(report.intent.as_ref().and_then(|v| v.ok()), Some(true));
    assert!(
        !report.summary.contains("还差"),
        "通过时不该多一句：{}",
        report.summary
    );
}

#[tokio::test]
async fn an_unknown_verdict_never_reads_as_a_pass() {
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let (orch, _bus) = build_with_intent(
        planner,
        IntentVerdict::Unknown {
            reason: "判定端点超时".into(),
        },
    );
    let report = orch.run("把 keep.md 的第二条改掉").await.unwrap();
    assert!(report.all_done(), "判不了不许影响任务本身");
    assert_eq!(
        report.intent.as_ref().and_then(|v| v.ok()),
        None,
        "Unknown 不能变成通过"
    );
    assert!(!report.summary.contains("还差"));
}

#[tokio::test]
async fn default_wiring_leaves_intent_unjudged() {
    // 没挂判定器时不是 Unknown，而是 None —— 两者在汇报与事件里措辞不同
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let (orch, _bus) = build(planner, None);
    let report = orch.run("把 keep.md 的第二条改掉").await.unwrap();
    assert!(report.intent.is_none());
}

#[tokio::test]
async fn preset_plan_runs_without_touching_the_planner() {
    // 续跑待办时，清单就是计划：规划器一次都不该被调用（脚本为空，
    // 一旦被调就会 panic），任务顺序/目标必须原样保留。
    let planner = Arc::new(ScriptedPlanner::new(vec![]));
    let (orch, _bus) = build(planner, None);
    let draft = PlanDraft {
        rationale: "按待办顺序续跑".into(),
        tasks: vec![
            TaskDraft {
                key: "todo0".into(),
                title: "第一步".into(),
                goal: "先做第一步".into(),
                assignee: AgentId::from_raw("writer"),
                acceptance: vec![AcceptanceCriterion::soft("t1", "回应目标", 1.0)],
                deps: Vec::new(),
            },
            TaskDraft {
                key: "todo1".into(),
                title: "第二步".into(),
                goal: "再做第二步".into(),
                assignee: AgentId::from_raw("writer"),
                acceptance: vec![AcceptanceCriterion::soft("t2", "回应目标", 1.0)],
                deps: vec!["todo0".into()],
            },
        ],
        remember: Vec::new(),
    };
    let report = orch
        .run_turn_with_draft(
            RunTurn {
                input: "继续执行未完成待办".into(),
                session_id: None,
                history: Vec::new(),
                lessons: Vec::new(),
                recalls: Vec::new(),
                cancel: CancelToken::never(),
            },
            draft,
        )
        .await
        .unwrap();
    assert_eq!(report.tasks.len(), 2);
    assert_eq!(report.tasks[0].goal, "先做第一步");
    assert_eq!(report.tasks[1].goal, "再做第二步");
    assert!(report.all_done(), "两步都该完成");
}

#[test]
fn open_work_items_are_rendered_with_title_id_owner_and_due() {
    let items = vec![crate::store::WorkItemRow {
        id: "wi_1".into(),
        title: "把安装包做完".into(),
        state: "todo".into(),
        owner_agent: "files".into(),
        due_at: Some(1_796_860_800_000),
        ..Default::default()
    }];
    let s = super::render_open_work(&items);
    assert!(s.contains("还没做完"), "{s}");
    assert!(s.contains("把安装包做完"), "{s}");
    assert!(s.contains("wi_1"), "收工要用 id，必须出现：{s}");
    assert!(s.contains("files"), "{s}");
    assert!(s.contains("到期 2026-12-10"), "{s}");
    // 没有未完成项就不占 prompt
    assert!(super::render_open_work(&[]).is_empty());
}


#[test]
fn project_block_reads_open_work_items_from_the_store() {
    use crate::store::Store as _;
    let mut store = crate::store::SqliteStore::open_memory().unwrap();
    store
        .upsert_work_item(&crate::store::WorkItemRow {
            title: "收尾安装包".into(),
            project: "main".into(),
            state: "todo".into(),
            ..Default::default()
        })
        .unwrap();
    // 部门内的单子不进共享注入段：这段字符串同时进子 Agent 的 prompt
    store
        .upsert_work_item(&crate::store::WorkItemRow {
            title: "工程部的私事".into(),
            project: "main".into(),
            state: "todo".into(),
            dept: "工程".into(),
            ..Default::default()
        })
        .unwrap();
    // 提案单必须等人接受，不能漏进执行上下文。
    store
        .upsert_work_item(&crate::store::WorkItemRow {
            title: "待决策的提案".into(),
            project: "main".into(),
            state: "suggested".into(),
            ..Default::default()
        })
        .unwrap();
    let bus = Arc::new(EventBus::new(Box::new(store)));
    let o = Orchestrator::new(
        bus,
        Arc::new(ScriptedPlanner::new(vec![])),
        Arc::new(AlwaysPass),
    );
    let s = o.project_block(Some("main"));
    assert!(s.contains("收尾安装包"), "未完成工单没进上下文：{s}");
    assert!(!s.contains("工程部的私事"), "部门内的单子漏进了共享 prompt：{s}");
    assert!(!s.contains("待决策的提案"), "未接受提案漏进了执行 prompt：{s}");
    // 别的项目不能看到
    assert!(!o.project_block(Some("other")).contains("收尾安装包"));
}

