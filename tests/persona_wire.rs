//! 档案是不是**真的发到了模型那边**。
//!
//! 单测里断言 `system_prompt()` 含"老板"是必要的，但不够：那只证明拼字符串
//! 的函数没错，证不了请求里带的确实是它。这个用例把整条链路跑起来 ——
//! 真 HTTP 请求打到本地假端点，再把收到的请求体拆开看。
//!
//! 线上最坑的一类 bug 就藏在这一层：prompt 拼好了，但发出去的是另一份
//! （缓存、旧的克隆、构造顺序错了）。这种问题只有看线上报文才能发现。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Json;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};

use harness::core::llm::{LlmClient, LlmConfig, Protocol};
use harness::core::llm_planner::{AgentBrief, LlmPlanner};
use harness::core::persona::{Persona, PersonaCell};
use harness::core::planner::{PlanContext, PlanStep, Planner};
use harness::domain::ids::RunId;

const PLAN: &str = r#"{"rationale":"先取证再成稿","tasks":[
 {"key":"research","title":"取证","goal":"查清事实","assignee":"researcher","deps":[],
  "acceptance":[{"id":"r1","kind":"hard","check":"minItems:2"}]},
 {"key":"draft","title":"成稿","goal":"写三段式","assignee":"writer","deps":["research"],
  "acceptance":[{"id":"d1","kind":"soft","check":"结论有材料支撑","weight":2}]}]}"#;

/// 一次性的假端点：把收到的请求体存下来，回一份合法的任务图。
async fn spawn_fake(seen: Arc<Mutex<Vec<Value>>>) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(b): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(b);
                (
                    axum::http::StatusCode::OK,
                    Json(json!({
                        "choices": [{"message": {"role": "assistant", "content": PLAN}}],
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

fn cell(dir: &str) -> Arc<PersonaCell> {
    let p = Persona {
        assistant_name: "小七".into(),
        persona: "先给结论，不要 emoji".into(),
        user_name: "老板".into(),
        ..Default::default()
    };
    let cell =
        PersonaCell::load(std::env::temp_dir().join(format!("{dir}-{}.json", std::process::id())));
    cell.put(p).unwrap();
    cell.remember("委托人讨厌解释性废话", "manual", 1_763_200_000_000)
        .unwrap();
    cell
}

#[tokio::test]
async fn persona_reaches_the_wire() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_fake(seen.clone()).await;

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
    .with_persona(cell("tb-wire-persona"));

    let ctx = PlanContext {
        run_id: RunId::from_raw("run_wire"),
        now: 1_763_200_000_000,
        history: Vec::new(),
        lessons: Vec::new(),
        project_facts: String::new(),
        project: None,
        recon: String::new(),
    };
    let step = planner.plan("帮我查一下今年的行情", &ctx).await.unwrap();
    assert!(matches!(step, PlanStep::Tasks(_)), "假端点回的是任务图");

    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 1, "应该只发一次请求");
    let system = bodies[0]["messages"][0]["content"]
        .as_str()
        .expect("第一条应是 system 消息");
    assert!(system.contains("小七"), "名字没到线上：{system}");
    assert!(system.contains("老板"), "称呼没到线上：{system}");
    assert!(system.contains("不要 emoji"), "语气没到线上");
    assert!(
        system.contains("委托人讨厌解释性废话"),
        "记忆没到线上（最容易被「拼好了但没发」弄丢的一条）"
    );
}



