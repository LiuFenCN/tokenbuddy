//! 意图判定到底有没有**带着用户原话和真实文件清单**发出去。
//!
//! 单测只能证明 prompt 拼字符串的函数没错；这里跑真 HTTP：假端点把收到的
//! 请求体存下来，再逐项核对。最容易骗过自己的 bug 就在这一层 ——
//! 判定器读到的"用户原话"其实是 planner 改写后的 goal，或者文件清单是空的，
//! 于是"谎报"这一类永远查不出来，而代码看起来一切正常。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Json;
use axum::routing::post;
use axum::Router;
use futures::future::BoxFuture;
use serde_json::{json, Value};

use harness::bus::EventBus;
use harness::core::deliverable::{DeliverableDoc, DeliverableSaved, DeliverableSink};
use harness::core::intent::IntentVerdict;
use harness::core::llm::{LlmClient, LlmConfig, Protocol};
use harness::core::llm_intent::LlmIntentReviewer;
use harness::core::orchestrator::Orchestrator;
use harness::core::planner::{PlanContext, PlanDraft, PlanError, PlanStep, Planner, TaskDraft};
use harness::core::review::{SoftReviewInput, SoftReviewOutput, SoftReviewer};
use harness::domain::entity::{AcceptanceCriterion, Artifact, TaskResult};
use harness::domain::ids::AgentId;
use harness::runtime::{AgentRuntime, RunRequest, RuntimeError};
use harness::store::MemStore;

/// 假端点：记下请求体，按 `mode` 回判定 JSON（或空 content）。
async fn spawn_fake(seen: Arc<Mutex<Vec<Value>>>, mode: &'static str) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(b): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(b);
                let content = if mode == "empty" {
                    ""
                } else {
                    r#"{"verdict":"gap","reason":"少一样东西","missing":["没给出价格"]}"#
                };
                (
                    axum::http::StatusCode::OK,
                    Json(json!({
                        "choices": [{"message": {"role": "assistant", "content": content}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 10}
                    })),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

fn client(base_url: String) -> Arc<LlmClient> {
    Arc::new(
        LlmClient::new(LlmConfig {
            base_url,
            model: "test-model".into(),
            protocol: Protocol::OpenAi,
            api_key: Some("sk-test".into()),
            temperature: 0.2,
            timeout: Duration::from_secs(10),
            price_in_per_mtok: 0.0,
            price_out_per_mtok: 0.0,
            context_window: 32768,
        })
        .expect("构造客户端"),
    )
}

struct FixedPlanner;

impl Planner for FixedPlanner {
    fn plan<'a>(
        &'a self,
        _input: &'a str,
        _ctx: &'a PlanContext,
    ) -> BoxFuture<'a, Result<PlanStep, PlanError>> {
        Box::pin(async {
            Ok(PlanStep::Tasks(PlanDraft {
                remember: Vec::new(),
                rationale: "一个任务".into(),
                tasks: vec![TaskDraft {
                    key: "edit".into(),
                    title: "改文件".into(),
                    goal: "把第二条改掉".into(),
                    assignee: AgentId::from_raw("writer"),
                    acceptance: vec![AcceptanceCriterion::soft("s1", "改对了", 1.0)],
                    deps: Vec::new(),
                }],
            }))
        })
    }
}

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

/// 只模拟运行报告保存，没有项目文件读取能力。
struct FakeSink;

impl DeliverableSink for FakeSink {
    fn save(&self, _doc: &DeliverableDoc) -> Result<DeliverableSaved, String> {
        Ok(DeliverableSaved {
            path: ".harness/deliverables/run_intent.md".into(),
            bytes: 120,
            sections: 1,
        })
    }
}

/// 登记一个文件名，但不写它：评审不能把这条声明或运行报告当作实物。
struct FileRuntime;

impl AgentRuntime for FileRuntime {
    fn id(&self) -> &str {
        "writer"
    }
    fn run<'a>(&'a self, _req: RunRequest<'a>) -> BoxFuture<'a, Result<TaskResult, RuntimeError>> {
        Box::pin(async {
            Ok(
                TaskResult::new("第二条已改成「交房租」，其余未动").with_artifact(Artifact::file(
                    "笔记",
                    "notes/keep.md",
                    120,
                )),
            )
        })
    }
}

fn build(base: String) -> Arc<Orchestrator> {
    let bus = Arc::new(EventBus::new(Box::new(MemStore::new())));
    Arc::new(
        Orchestrator::new(bus, Arc::new(FixedPlanner), Arc::new(AlwaysPass))
            .with_runtime(AgentId::from_raw("writer"), Arc::new(FileRuntime))
            .with_deliverables(Arc::new(FakeSink))
            .with_intent_reviewer(Arc::new(LlmIntentReviewer::new(client(base)))),
    )
}

#[tokio::test]
async fn intent_judges_the_verbatim_sentence_against_the_real_file_list() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_fake(seen.clone(), "gap").await;
    let orch = build(base);

    let input = "把 notes/keep.md 的第二条改掉，别动其它";
    let report = orch.run(input).await.expect("整轮应跑完");

    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1, "只该有一次意图判定请求，实际 {bodies:?}");
    let system = bodies[0]["messages"][0]["content"]
        .as_str()
        .expect("system 应为字符串");
    assert!(system.contains("意图验收器"), "{system}");
    let user = bodies[0]["messages"][1]["content"]
        .as_str()
        .expect("user 应为字符串");

    // 1) 用户原话逐字（不是 planner 改写后的 goal）
    assert!(user.contains(input), "判定器没拿到原话：{user}");
    assert!(
        !user.contains("把第二条改掉」"),
        "不许把 goal 当原话喂进去：{user}"
    );
    // 2) 任务标题与状态
    assert!(user.contains("任务「改文件」"), "{user}");
    // 3) FakeSink 只能存报告，不能读回用户文件。任务自报与系统报告都不是证据。
    assert!(!user.contains(".harness/deliverables/run_intent.md"), "{user}");
    assert!(user.contains("未观察到已核实的输出文件"), "{user}");
    assert!(user.contains("未核验 notes/keep.md"), "{user}");

    // 4) 判定结果真的生效：Gap 改措辞、不改任务状态
    assert!(
        matches!(report.intent.as_ref(), Some(IntentVerdict::Gap { .. })),
        "{:?}",
        report.intent
    );
    assert!(report.all_done());
    assert!(report.summary.contains("还差"), "{}", report.summary);
    assert!(report.summary.contains("没给出价格"), "{}", report.summary);
}

#[tokio::test]
async fn an_empty_verdict_downgrades_to_unknown_and_never_wraps_up_as_done() {
    // 思考型模型会把预算花在 reasoning 上，content 空返回。两次都空时
    // 必须落成 Unknown：宁可写"未判定"，也不能让一次空响应变成"已解决"的背书。
    let seen = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_fake(seen.clone(), "empty").await;
    let orch = build(base);

    let report = orch.run("把 notes/keep.md 的第二条改掉").await.unwrap();

    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "空返回应重试一次更大预算，而不是直接放弃"
    );
    assert!(matches!(report.intent, Some(IntentVerdict::Unknown { .. })));
    assert!(report.all_done(), "判不了不许影响任务本身");
    assert!(!report.summary.contains("还差"));
    assert!(!report.summary.contains("已解决"));
}
