//! 长期事实是不是**真的进了 prompt**、模型给的 `remember[]` 是不是**真的被收下**。
//!
//! 与 `persona_wire.rs` 同一套思路：真 HTTP 打到本地假端点，再拆开请求体看。
//! 单测能证明 `fact_block()` 拼得对，但证明不了它被挂到 planner 上 ——
//! "构造时忘了 `.with_facts()`"这类接线错误，只有看线上报文才抓得到。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Json;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};

use harness::core::llm::{LlmClient, LlmConfig, Protocol};
use harness::core::llm_planner::{AgentBrief, LlmPlanner};
use harness::core::memory::{FactCell, FactKind};
use harness::core::planner::{PlanContext, PlanStep, Planner};
use harness::domain::ids::RunId;
use harness::store::FactRow;

const PLAN_TASKS: &str = r#"{"rationale":"先取证再成稿","tasks":[
 {"key":"research","title":"取证","goal":"查清事实","assignee":"researcher","deps":[]},
 {"key":"draft","title":"成稿","goal":"写三段式","assignee":"writer","deps":["research"]}]}"#;

const PLAN_WITH_REMEMBER: &str = r#"{"rationale":"记一条再干活","remember":[
    {"kind":"env","text":"游戏根目录在 D:\\Games","why":"用户明确要求"},
    {"kind":"env","text":"这轮先别用浏览器","why":"一次性"},
    {"kind":"vehicle","text":"车是白色的","why":"kind 认不出"}
  ],"tasks":[
    {"key":"research","title":"取证","goal":"查清事实","assignee":"researcher","deps":[]},
    {"key":"draft","title":"成稿","goal":"写三段式","assignee":"writer","deps":["research"]}]}"#;

/// 假端点：记下收到的请求体，回一份指定的图。
async fn spawn_fake(seen: Arc<Mutex<Vec<Value>>>, plan: &'static str) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(b): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(b);
                (
                    axum::http::StatusCode::OK,
                    Json(json!({
                        "choices": [{"message": {"role": "assistant", "content": plan}}],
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

fn facts_cell() -> Arc<FactCell> {
    let rows = vec![
        FactRow {
            id: "mem_env".into(),
            kind: "env".into(),
            scope_ref: "user:owner".into(),
            body: "游戏根目录在 D:\\Games".into(),
            pinned: false,
            salience: 0.5,
            hits: 0,
            created_at: 1_763_200_000_000,
        },
        FactRow {
            id: "mem_proj".into(),
            kind: "project".into(),
            scope_ref: "user:owner".into(),
            body: "TokenBuddy 用 Rust 写".into(),
            pinned: false,
            salience: 0.5,
            hits: 1,
            created_at: 1_763_200_001_000,
        },
        // 不是事实的 kind 不该混进 prompt
        FactRow {
            id: "mem_lesson".into(),
            kind: "lesson".into(),
            scope_ref: "user:owner".into(),
            body: "经验不该出现在事实块".into(),
            pinned: false,
            salience: 0.5,
            hits: 0,
            created_at: 1_763_200_002_000,
        },
    ];
    FactCell::new(rows)
}

fn ctx() -> PlanContext {
    PlanContext {
        run_id: RunId::from_raw("run_memory_wire"),
        now: 1_763_200_000_000,
        history: Vec::new(),
        lessons: Vec::new(),
        project_facts: String::new(),
        project: None,
        recon: String::new(),
    }
}

#[tokio::test]
async fn facts_reach_the_wire_and_lessons_do_not() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_fake(seen.clone(), PLAN_TASKS).await;

    let planner = LlmPlanner::new(
        client(base),
        vec![
            AgentBrief {
                id: "researcher".into(),
                name: "研究员".into(),
                role: "查证".into(),
                dept: String::new(),
                dept_lead: false,
                projects: Vec::new(),
            },
            AgentBrief {
                id: "writer".into(),
                name: "写手".into(),
                role: "成稿".into(),
                dept: String::new(),
                dept_lead: false,
                projects: Vec::new(),
            },
        ],
    )
    .with_facts(facts_cell());

    let _ = planner.plan("我的游戏装哪了", &ctx()).await.unwrap();

    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 1, "应该只发一次请求");
    let system = bodies[0]["messages"][0]["content"]
        .as_str()
        .expect("第一条应是 system 消息");
    assert!(
        system.contains("游戏根目录在 D:\\\\Games"),
        "环境事实没到线上：{system}"
    );
    assert!(
        system.contains("TokenBuddy 用 Rust 写"),
        "项目事实没到线上：{system}"
    );
    assert!(
        !system.contains("经验不该出现在事实块"),
        "事实块混进了非 env/project 的行：{system}"
    );
}

#[tokio::test]
async fn remember_from_model_is_parsed_and_filtered() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_fake(seen.clone(), PLAN_WITH_REMEMBER).await;

    let planner = LlmPlanner::new(
        client(base),
        vec![
            AgentBrief {
                id: "researcher".into(),
                name: "研究员".into(),
                role: "查证".into(),
                dept: String::new(),
                dept_lead: false,
                projects: Vec::new(),
            },
            AgentBrief {
                id: "writer".into(),
                name: "写手".into(),
                role: "成稿".into(),
                dept: String::new(),
                dept_lead: false,
                projects: Vec::new(),
            },
        ],
    );

    let step = planner.plan("记住我的游戏根目录", &ctx()).await.unwrap();
    let draft = match step {
        PlanStep::Tasks(d) => d,
        PlanStep::Ask(q) => panic!("假端点回的是任务图，不该是追问：{}", q.question),
    };

    // 三条里只有第一条该活下来：一次性语境被 vet 拦，kind 认不出被丢
    assert_eq!(draft.remember.len(), 1, "{:?}", draft.remember);
    assert_eq!(draft.remember[0].kind, FactKind::Env);
    assert_eq!(draft.remember[0].text, "游戏根目录在 D:\\Games");
    assert_eq!(draft.remember[0].why, "用户明确要求");
    // 图本身不受影响：记忆是加法，不是替换
    assert_eq!(draft.tasks.len(), 2);
}

#[tokio::test]
async fn plan_without_remember_still_works() {
    // 老模型/老 prompt 不会吐 remember 字段，这时必须是空 vec 而不是解析失败
    let seen = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_fake(seen.clone(), PLAN_TASKS).await;
    let planner = LlmPlanner::new(client(base), vec![]);
    let step = planner.plan("干个活", &ctx()).await.unwrap();
    match step {
        PlanStep::Tasks(d) => assert!(d.remember.is_empty()),
        PlanStep::Ask(_) => panic!("不该追问"),
    }
}



