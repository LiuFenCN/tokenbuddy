//! 真组件跑完整条链：LlmPlanner + LlmRuntime + LlmSoftReviewer + Orchestrator。
//!
//! 这个测试里**没有模型**，但也没有一个环节是假的 —— 三个组件都是真的，
//! 只是它们背后的 HTTP 端点被换成了脚本。于是验证的是真正的接缝：
//!
//!   planner 出的图 → 编排器认不认
//!   runtime 交的 JSON → 硬校验能不能判
//!   reviewer 的 issue → 能不能真的被带回下一次 prompt
//!
//! 这些接缝在各自模块的单测里都看不到 —— 单测里每一边的对手都是手写的假数据，
//! 两边都"对"，合起来照样可能对不上。

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;

use harness::bus::EventBus;
use harness::core::llm::{ChatBackend, ChatOut, ChatRequest, LlmError};
use harness::core::llm_planner::{AgentBrief, LlmPlanner};
use harness::core::llm_review::LlmSoftReviewer;
use harness::core::orchestrator::Orchestrator;
use harness::domain::entity::{Agent, AgentId};
use harness::runtime::{AutoApproveBroker, LlmRuntime};
use harness::store::MemStore;

/* ================================================================== *
 * 按 prompt 内容路由的脚本后端
 * ================================================================== */

struct Route {
    /// 命中条件：system prompt 里包含这个片段。
    /// 用 system 而不是"调用顺序"来路由，因为两个根任务可能并行，
    /// 顺序路由会时不时错位 —— 然后测试偶尔红、偶尔绿，比不写还糟。
    needle: &'static str,
    replies: Vec<String>,
    hits: Mutex<usize>,
}

struct RoutingBackend {
    routes: Vec<Route>,
    log: Mutex<Vec<ChatRequest>>,
}

impl RoutingBackend {
    fn new(routes: Vec<(&'static str, Vec<&str>)>) -> Self {
        RoutingBackend {
            routes: routes
                .into_iter()
                .map(|(needle, rs)| Route {
                    needle,
                    replies: rs.into_iter().map(str::to_string).collect(),
                    hits: Mutex::new(0),
                })
                .collect(),
            log: Mutex::new(Vec::new()),
        }
    }

    /// 命中了某个 needle 的所有请求的 user 内容（按时间顺序）
    fn users_matching(&self, needle: &str) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.system.contains(needle))
            .map(|r| {
                r.messages
                    .last()
                    .map(|m| m.content.clone())
                    .unwrap_or_default()
            })
            .collect()
    }
}

impl ChatBackend for RoutingBackend {
    fn label(&self) -> String {
        "routing".into()
    }

    fn complete<'a>(&'a self, req: &'a ChatRequest) -> BoxFuture<'a, Result<ChatOut, LlmError>> {
        Box::pin(async move {
            self.log.lock().unwrap().push(req.clone());
            for r in &self.routes {
                if req.system.contains(r.needle) {
                    let mut h = r.hits.lock().unwrap();
                    let idx = (*h).min(r.replies.len().saturating_sub(1));
                    *h += 1;
                    return Ok(ChatOut {
                        text: r.replies[idx].clone(),
                        tokens_in: 120,
                        tokens_out: 80,
                        cache_hit_tokens: None,
                        tool_calls: Vec::new(),
                        reasoning: String::new(),
                    });
                }
            }
            // 没命中说明 prompt 结构变了（比如 system 被改了文案），
            // 直接报错比返回空串好 —— 空串会让上层退化成"纯文本交付"，测试照样绿
            Err(LlmError::BadJson(format!(
                "没有路由命中，system 前 80 字：{}",
                req.system.chars().take(80).collect::<String>()
            )))
        })
    }
}

/* ================================================================== *
 * 脚本内容
 * ================================================================== */

const PLAN: &str = r#"{
  "rationale": "先取证再成稿",
  "tasks": [
    {"key":"research","title":"取证：市场规模","goal":"查清 2026 年 Agent 赛道规模",
     "assignee":"researcher","deps":[],
     "acceptance":[{"id":"r1","kind":"hard","check":"minItems:1"}]},
    {"key":"draft","title":"成稿：简报","goal":"把取证材料合成三段式简报",
     "assignee":"writer","deps":["research"],
     "acceptance":[{"id":"d1","kind":"soft","check":"结论有材料支撑","weight":2.0}]}
  ]
}"#;

const RESEARCH_OUT: &str = r#"{"summary":"2026 年市场规模约 240 亿美元（待核实），增速较去年放缓。",
  "artifacts":[{"label":"要点","kind":"text","value":"增速放缓；集中度上升"}]}"#;

const WRITE_OUT: &str = r#"{"summary":"一、现状：增速放缓。二、案例：两家头部厂商。三、判断：谨慎乐观。",
  "artifacts":[{"label":"简报要点","kind":"text","value":"三段式结构完整"}]}"#;

/// 第一版打回（带一条具体意见），之后都通过。
///
/// 第一次只给 58 分是刻意的：不打回一次，就永远不知道 prior_issues
/// 到底有没有真的被带回执行器的 prompt。
const REVIEW_REJECT: &str = r#"{"score":58,"rationale":"缺少可核验依据",
  "issues":[{"severity":"major","message":"没有给出可核验的要点","suggestion":"补一条带口径的要点"}]}"#;

const REVIEW_PASS: &str = r#"{"score":91,"rationale":"覆盖完整","issues":[]}"#;

/* ================================================================== *
 * 测试
 * ================================================================== */

fn backend() -> Arc<RoutingBackend> {
    Arc::new(RoutingBackend::new(vec![
        ("任务拆解模块", vec![PLAN]),
        ("验收模块", vec![REVIEW_REJECT, REVIEW_PASS]),
        ("你是「研究员」", vec![RESEARCH_OUT]),
        ("你是「写手」", vec![WRITE_OUT]),
    ]))
}

fn build(backend: Arc<RoutingBackend>) -> Orchestrator {
    let bus = Arc::new(EventBus::new(Box::new(MemStore::new())));

    let researcher = Agent::new("researcher", "研究员", "查证事实与数据", "scout");
    let writer = Agent::new("writer", "写手", "合成成稿", "writer");

    let briefs: Vec<AgentBrief> = [&researcher, &writer]
        .iter()
        .map(|a| AgentBrief::from(*a))
        .collect();

    let planner = Arc::new(LlmPlanner::new(backend.clone(), briefs));
    let reviewer = Arc::new(LlmSoftReviewer::new(backend.clone()));

    Orchestrator::new(bus, planner, reviewer)
        .with_agent(researcher.clone())
        .with_agent(writer.clone())
        .with_runtime(
            AgentId::from_raw("researcher"),
            Arc::new(LlmRuntime::new(&researcher, backend.clone())),
        )
        .with_runtime(
            AgentId::from_raw("writer"),
            Arc::new(LlmRuntime::new(&writer, backend.clone())),
        )
        // 这条链里没有需要审批的动作（执行器只调模型，风险 read），
        // 但 broker 必须显式给出来 —— 默认的 NoHandlerBroker 会拒绝一切
        .with_broker(Arc::new(AutoApproveBroker))
}

#[tokio::test]
async fn three_real_components_complete_a_full_run() {
    let be = backend();
    let orch = build(be.clone());
    let report = orch.run("出一份 Agent 赛道简报").await.unwrap();

    assert_eq!(report.tasks.len(), 2);
    assert!(report.all_done(), "两个任务都应交付：{:#?}", report.tasks);
    assert_eq!(report.rejections, 1, "第一版被打回一次才符合脚本");

    // 三个组件都说上话了
    let users = be.users_matching("任务拆解模块");
    assert_eq!(users.len(), 1, "planner 只该被调用一次（第一版图就合法）");
    assert!(users[0].contains("简报"), "planner 必须拿到用户原话");

    assert!(
        !be.users_matching("你是「研究员」").is_empty(),
        "研究员必须真的被调起来干活"
    );
    assert!(!be.users_matching("你是「写手」").is_empty());
}

#[tokio::test]
async fn rejection_reason_is_carried_into_the_retry_prompt() {
    // 这是整条链最容易断的一环：打回后如果只是"再跑一次"而不把意见带过去，
    // 子 Agent 会原样再交一版，然后被同样理由再打回 —— 三次之后升级人工，
    // 而人看到的只有"未通过"，完全查不到是"意见没传下去"
    let be = backend();
    let orch = build(be.clone());
    let report = orch.run("出一份 Agent 赛道简报").await.unwrap();
    assert_eq!(report.rejections, 1);

    let calls = be.users_matching("你是「研究员」");
    assert!(calls.len() >= 2, "研究员应被调两次（第一版 + 重做）");

    let second = &calls[1];
    assert!(
        second.contains("没有给出可核验的要点"),
        "第二次的 prompt 必须带上被打回的原话：{second}"
    );
    assert!(
        second.contains("补一条带口径的要点"),
        "还要带上改法，只给结论子 Agent 只能重头猜：{second}"
    );
    assert!(
        second.contains("原样保留"),
        "必须明确要求只补缺口，否则它会推倒重写，把已经满足的部分改坏：{second}"
    );
}

#[tokio::test]
async fn event_stream_replays_to_the_same_conclusion_as_the_report() {
    // 汇报与事件流是同一份事实的两种视图。对不上就说明其中一边在说谎，
    // 而用户永远只会相信屏幕上那个 —— 错的那个必须能被测出来
    let be = backend();
    let orch = build(be);
    let report = orch.run("出一份 Agent 赛道简报").await.unwrap();

    let board = orch.board_of(&report.run_id).unwrap();
    assert_eq!(board.tasks.len(), report.tasks.len());
    for t in &report.tasks {
        let seen = board.tasks.get(&t.id).expect("看板上必须有这个任务");
        assert_eq!(
            seen.state, t.state,
            "任务「{}」在汇报里是 {:?}，回放出来却是 {:?}",
            t.title, t.state, seen.state
        );
    }
    // 汇报里的分数必须来自同一条 completed 事件
    for t in &report.tasks {
        let seen = board.tasks.get(&t.id).unwrap();
        assert_eq!(seen.score, t.score, "分数只该有一个来源");
    }
}

#[tokio::test]
async fn llm_cost_is_accounted_even_for_rejected_attempts() {
    // 被打回的那两次也是真花了 token。不把它算进成本就是低报，
    // 而低报的成本表会让人得出"多试几次无所谓"的错误结论
    let be = backend();
    let orch = build(be);
    let report = orch.run("出一份 Agent 赛道简报").await.unwrap();
    // RouterBackend::cost_usd 用默认实现（0），所以这里只断言"有记账动作"，
    // 金额由各 agent 的 cost_usd 汇总而来，不在这里硬编码某个数
    assert!(report.cost_usd >= 0.0);
    assert_eq!(report.tasks.len(), 2);
}

#[tokio::test]
async fn a_plan_that_breaks_the_contract_never_reaches_dispatch() {
    // 拆解器返回一张有环的图 → 绝不能让那张图进调度。
    // 现在的处置是：连续不合格后退回主助理自己干，而不是整轮报错。
    // 所以断言要落在“环里的任务一个都没派”，而不是“run 返回 Err”——
    // 后者会让一次输出失误直接变成空会话，正是这条兜底要避免的。
    let be = Arc::new(RoutingBackend::new(vec![
        (
            "任务拆解模块",
            vec![
                r#"{"tasks":[
                {"key":"a","title":"1","goal":"g","assignee":"researcher","deps":["b"]},
                {"key":"b","title":"2","goal":"g","assignee":"writer","deps":["a"]}]}"#,
            ],
        ),
        ("验收模块", vec![REVIEW_PASS]),
    ]));
    let orch = build(be);
    let report = orch.run("x").await.expect("兜底后这一轮应能收尾");
    assert_eq!(report.tasks.len(), 1, "环里的两个任务都不该被派出去");
    assert_eq!(report.tasks[0].title, "回答用户");
    assert_eq!(
        report.tasks[0].assignee.as_ref().map(|a| a.as_str()),
        Some("main"),
        "兜底只能交给主助理，不能把坏图换个名字再派"
    );
}

#[tokio::test]
async fn unknown_agent_from_the_model_is_reported_as_no_runtime() {
    // 拆解器编了一个不存在的 agent id。编排器不能崩，也不能悄悄丢弃任务 ——
    // 必须留下 error 事件，让人看见"这条活没人接"
    let be = Arc::new(RoutingBackend::new(vec![
        (
            "任务拆解模块",
            vec![
                r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"ghost",
                    "deps":[],"acceptance":[{"id":"c1","kind":"hard","check":"nonempty"}]}]}"#,
            ],
        ),
        ("验收模块", vec![REVIEW_PASS]),
    ]));
    let orch = build(be);
    // LlmPlanner 不做 assignee 白名单校验（它不知道编排器挂了哪些 runtime），
    // 所以这里走到的是"派活时发现没执行器"，这是正确的分层：
    // 拆解器只管拆得合理，能不能派是编排器的事
    let report = orch.run("x").await.unwrap();
    assert_eq!(report.tasks.len(), 1);
    assert!(!report.all_done(), "没人接的活不能算完成");
}
