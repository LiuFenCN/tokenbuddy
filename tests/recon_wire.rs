//! 拆解前侦察是不是**真的到了线上**。
//!
//! 单测证明 `render()` 拼得对，这一层证明请求里带的确实是它、且进的是
//! **用户消息**而不是 system —— 后者会把"这轮现场"变成"每轮都一样的身份描述"，
//! 既打掉 prompt 缓存，也会让按 system 路由的假端点与自检全部失灵。
//!
//! 这是 `persona_wire.rs` 的同一条路子：真 HTTP 打到本地假端点，把请求体拆开看。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Json;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};

use harness::core::llm::{LlmClient, LlmConfig, Protocol};
use harness::core::llm_planner::{AgentBrief, LlmPlanner};
use harness::core::planner::{PlanContext, PlanStep, Planner};
use harness::core::recon::{render, ReconRequest, ReconSource};
use harness::domain::ids::RunId;
use harness::tools::recon::WorkspaceRecon;
use harness::tools::Workspace;

const PLAN: &str = r#"{"rationale":"一条任务就够","tasks":[
 {"key":"edit","title":"改文件","goal":"把第二条待办改掉","assignee":"writer","deps":[],
  "acceptance":[{"id":"a1","kind":"soft","check":"第二条确实改成了交房租","weight":1}]}]}"#;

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

/// 一个装了 `notes/a.md` 的临时工作区。`Workspace::open` 会建 `.harness`，
/// 顺手往里放一份"绝不该出现在 prompt 里"的文件。
async fn temp_ws(tag: &str) -> (std::path::PathBuf, Arc<Workspace>) {
    let dir = std::env::temp_dir().join(format!("tb-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    let ws = Arc::new(Workspace::open(&dir).unwrap());
    std::fs::write(dir.join("notes/a.md"), "# 待办\n- 买牛奶\n- 交电费\n").unwrap();
    std::fs::write(dir.join(".harness/secret.md"), "保留区里的秘密").unwrap();
    (dir, ws)
}

#[tokio::test]
async fn recon_reaches_the_planner_and_stays_out_of_system() {
    let (dir, ws) = temp_ws("recon-wire").await;
    let snap = WorkspaceRecon::new(ws.clone())
        .snapshot(ReconRequest::new("把 notes/a.md 里的第二条待办改掉"))
        .await;
    assert!(!snap.files.is_empty(), "点名文件应该被读到：{snap:?}");
    let recon = render(&snap);
    assert!(recon.contains("notes/a.md"), "{recon}");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_fake(seen.clone()).await;

    let planner = LlmPlanner::new(
        client(base),
        vec![AgentBrief {
            id: "writer".into(),
            name: "写手".into(),
            role: "成文".into(),
            dept: String::new(),
            dept_lead: false,
                projects: Vec::new(),
        }],
    );

    let ctx = PlanContext {
        run_id: RunId::from_raw("run_recon_wire"),
        now: 1_763_200_000_000,
        history: Vec::new(),
        lessons: Vec::new(),
        project_facts: String::new(),
        project: None,
        recon,
    };
    let step = planner
        .plan("把 notes/a.md 里的第二条待办改掉", &ctx)
        .await
        .unwrap();
    assert!(matches!(step, PlanStep::Tasks(_)), "假端点回的是任务图");

    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 1, "应该只发一次请求");
    let messages = bodies[0]["messages"].as_array().expect("messages 是数组");

    let system = messages
        .first()
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default();
    let user = messages
        .last()
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default();

    // 该在的地方
    assert!(user.contains("## 工作区实况"), "现场没进用户消息：{user}");
    assert!(user.contains("notes/a.md"), "路径没到线上：{user}");
    assert!(user.contains("买牛奶"), "文件正文没到线上：{user}");
    assert!(
        user.trim_end()
            .ends_with("把 notes/a.md 里的第二条待办改掉"),
        "用户原话必须压轴（模型对最后一段服从性最高）：{user}"
    );

    // 不该在的地方
    assert!(
        !system.contains("notes/a.md"),
        "现场进了 system —— prompt 缓存与按 system 路由都会废掉：{system}"
    );
    assert!(
        !user.contains("保留区里的秘密") && !user.contains(".harness"),
        "保留区不该出现：{user}"
    );

    let _ = std::fs::remove_dir_all(dir);
}


