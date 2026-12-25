//! LLM 客户端的 HTTP 层验证 —— 对着一个本地假端点打真实请求。
//!
//! 为什么不用 mock 的 `ChatBackend` 就够了：那样跳过的是我手写的那几十行
//! （请求体形状、`response_format`、usage 字段名、4xx 处理、content parts）。
//! 而这些恰恰是最容易错、又最难在真模型上复现的部分 ——
//! 真模型不会告诉你"你的请求体缺了 messages 字段"，它只会给你一个 400。

use std::sync::Arc;
use std::time::Duration;

use axum::extract::Json;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};

use harness::core::llm::{ChatBackend, ChatRequest, LlmClient, LlmConfig, Protocol};

/// 起一个只实现 `/v1/chat/completions` 的假端点，返回给定的响应体与状态码。
async fn spawn_fake(status: u16, body: Value, seen: Arc<std::sync::Mutex<Vec<Value>>>) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(b): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(b);
                let code = axum::http::StatusCode::from_u16(status).unwrap();
                (code, Json(body))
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

fn cfg(base_url: String) -> LlmConfig {
    LlmConfig {
        base_url,
        model: "test-model".into(),
        protocol: Protocol::OpenAi,
        api_key: Some("sk-test".into()),
        temperature: 0.3,
        timeout: Duration::from_secs(10),
        price_in_per_mtok: 1.0,
        price_out_per_mtok: 2.0,
        // 0 = 自动探测。这些用例测的是对话层，窗口该由端点报，不该由这里钉死
        context_window: 0,
    }
}

fn ok_body(text: &str) -> Value {
    json!({
        "choices": [{"message": {"role": "assistant", "content": text}}],
        "usage": {"prompt_tokens": 1000, "completion_tokens": 500}
    })
}

#[tokio::test]
async fn request_shape_matches_the_openai_contract() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_fake(200, ok_body("hello"), seen.clone()).await;
    let client = LlmClient::new(cfg(base)).unwrap();

    let out = client
        .complete(&ChatRequest::one_shot("你是助手", "说句话"))
        .await
        .unwrap();
    assert_eq!(out.text, "hello");

    let req = seen.lock().unwrap()[0].clone();
    assert_eq!(req["model"], "test-model");
    assert_eq!(req["stream"], false);
    assert_eq!(req["messages"][0]["role"], "system");
    assert_eq!(req["messages"][0]["content"], "你是助手");
    assert_eq!(req["messages"][1]["role"], "user");
    // json 模式必须显式请求，否则模型会给你一段带前言的散文。
    // 用 json_schema 而不是 json_object：LM Studio 新版只认前者（json_object 直接 400）。
    // schema 只约束"是个对象"，具体字段由各调用方的 prompt 负责。
    assert_eq!(req["response_format"]["type"], "json_schema");
    assert_eq!(
        req["response_format"]["json_schema"]["schema"]["type"],
        "object"
    );
}

#[tokio::test]
async fn tool_alias_round_trip_uses_only_current_offers() {
    use harness::core::llm::{ChatMessage, ToolSpec};
    let mut req = ChatRequest::one_shot("s", "test");
    for name in ["fs.read", "fs_read", "tbx_fs_read", &"插件.功能".repeat(30)] {
        req.tools.push(ToolSpec { name: name.into(), description: String::new(), parameters: json!({"type":"object"}) });
    }
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_fake(200, ok_body("ok"), seen.clone()).await;
    LlmClient::new(cfg(base)).unwrap().complete(&req).await.unwrap();
    let first = seen.lock().unwrap()[0].clone();
    let names: Vec<_> = first["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
    assert_eq!(names[1], "fs_read");
    assert_eq!(names.iter().collect::<std::collections::HashSet<_>>().len(), 4);
    assert!(names.iter().all(|n| n.len() <= 64 && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))));
    let body = json!({"choices":[{"message":{"tool_calls":[{"type":"function","id":"c1","function":{"name":names[0],"arguments":"{}"}}]}}]});
    let base = spawn_fake(200, body, seen.clone()).await;
    let client = LlmClient::new(cfg(base)).unwrap();
    let out = client.complete(&req).await.unwrap();
    assert_eq!(out.tool_calls[0].name, "fs.read");
    req.messages.push(ChatMessage::assistant_tool_calls(out.tool_calls));
    req.messages.push(ChatMessage::tool_result("c1", "ok"));
    req.tools.remove(0);
    assert!(client.complete(&req).await.is_err(), "a historical tool is not a current offer");
    let last = seen.lock().unwrap().last().unwrap().clone();
    assert_eq!(last["messages"][2]["tool_calls"][0]["function"]["name"], names[0]);
    assert_eq!(last["messages"][3]["tool_call_id"], "c1");
}

#[tokio::test]
async fn api_key_goes_into_the_authorization_header() {
    // 有些兼容层（含 ollama 前置代理）没 key 会直接 401，
    // 而错误信息通常是"invalid api key"，看不出是根本没带
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<String>>();
    let tx = Arc::new(tokio::sync::Mutex::new(Some(tx)));

    let app = Router::new().route(
        "/v1/chat/completions",
        post(
            move |headers: axum::http::HeaderMap, Json(_b): Json<Value>| {
                let tx = tx.clone();
                async move {
                    if let Some(tx) = tx.lock().await.take() {
                        let _ = tx.send(
                            headers
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                        );
                    }
                    Json(ok_body("ok"))
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = LlmClient::new(cfg(format!("http://{addr}/v1"))).unwrap();
    client
        .complete(&ChatRequest::one_shot("s", "u"))
        .await
        .unwrap();

    let auth = rx.await.unwrap();
    assert_eq!(auth.as_deref(), Some("Bearer sk-test"));
}

#[tokio::test]
async fn usage_is_converted_to_money_by_config_price() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_fake(200, ok_body("x"), seen).await;
    let cfg = cfg(base);
    let client = LlmClient::new(cfg.clone()).unwrap();
    let out = client
        .complete(&ChatRequest::one_shot("s", "u"))
        .await
        .unwrap();
    // 1000 * 1.0 + 500 * 2.0 = 2000 (per mtok) → 0.002 美元
    assert!((client.cost_usd(&out) - 0.002).abs() < 1e-9);
}

#[tokio::test]
async fn http_400_is_reported_with_the_server_message_not_swallowed() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_fake(
        400,
        json!({"error": {"message": "model `nope` not found"}}),
        seen,
    )
    .await;
    let client = LlmClient::new(cfg(base)).unwrap();
    let err = client
        .complete(&ChatRequest::one_shot("s", "u"))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("400"), "{msg}");
    assert!(
        msg.contains("not found"),
        "必须带上服务端的原话，否则查不出是模型名错：{msg}"
    );
    assert!(!err.retryable(), "模型名错重试一万次也没用");
}

#[tokio::test]
async fn http_500_is_retryable() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_fake(500, json!({"error": "boom"}), seen).await;
    let client = LlmClient::new(cfg(base)).unwrap();
    let err = client
        .complete(&ChatRequest::one_shot("s", "u"))
        .await
        .unwrap_err();
    assert!(err.retryable());
}

#[tokio::test]
async fn unreachable_endpoint_fails_fast_with_the_url_in_the_message() {
    // 端口 1 基本不可能有服务在听
    let client = LlmClient::new(cfg("http://127.0.0.1:1/v1".into())).unwrap();
    let err = client
        .complete(&ChatRequest::one_shot("s", "u"))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("127.0.0.1:1"),
        "报错必须带上打的是哪个地址：{msg}"
    );
    assert!(!err.retryable(), "端口拒绝连接是确定性失败，不应重复派发：{msg}");
}

/// 起一个只实现 `/v1/messages` 的假端点，并把请求头一起记下来 ——
/// Anthropic 的鉴权不在 `Authorization` 里，带错了服务端只回 401，
/// 从那一个 401 看不出到底是 key 错还是协议选错了。
async fn spawn_fake_anthropic(
    body: Value,
    seen: Arc<std::sync::Mutex<Vec<(Value, axum::http::HeaderMap)>>>,
) -> String {
    let app = Router::new().route(
        "/v1/messages",
        post(
            move |headers: axum::http::HeaderMap, Json(b): Json<Value>| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push((b, headers));
                    (axum::http::StatusCode::OK, Json(body))
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

#[tokio::test]
async fn anthropic_protocol_hits_messages_with_its_own_headers() {
    // 这条测的是"选 Claude 就真的按 Claude 说话"：路径、鉴权头、system 位置、
    // 必填的 max_tokens。少任何一个都是 400，而 400 的原文通常只有一句话。
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_fake_anthropic(
        json!({
            "content": [{"type": "text", "text": "你好"}],
            "usage": {"input_tokens": 5, "output_tokens": 2}
        }),
        seen.clone(),
    )
    .await;

    let mut c = cfg(base);
    c.protocol = Protocol::Anthropic;
    let client = LlmClient::new(c).unwrap();
    let out = client
        .complete(&ChatRequest::one_shot("你是助手", "说句话"))
        .await
        .unwrap();
    assert_eq!(out.text, "你好");
    assert_eq!((out.tokens_in, out.tokens_out), (5, 2));

    let seen = seen.lock().unwrap();
    let (body, headers) = seen.first().expect("应该收到一次请求");
    assert_eq!(
        body["system"], "你是助手",
        "system 必须在顶层，不能混进 messages"
    );
    assert_eq!(body["max_tokens"], 4096, "max_tokens 是必填项");
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"][0]["type"], "text");
    assert_eq!(headers.get("anthropic-version").unwrap(), "2023-06-01");
    assert_eq!(headers.get("x-api-key").unwrap(), "sk-test");
    assert!(
        headers.get("authorization").is_none(),
        "Anthropic 不认 Bearer，带了反而说明协议分支没走对"
    );
}

/* ================================================================== *
 * 上下文窗口探测：对着两种真实接口的响应形状验一遍
 *
 * 为什么值得单独测：这几十行是"猜"和"问"的分界线。解析错了不会报错，
 * 只会安安静静地按错误的窗口去折叠 —— 折多了白丢信息，折少了请求 400。
 * ================================================================== */

/// 起一个只挂指定 GET 路由的假端点（LM Studio 原生接口用）
async fn spawn_get(path: &'static str, body: Value) -> String {
    let app = Router::new().route(
        path,
        axum::routing::get(move || {
            let body = body.clone();
            async move { Json(body) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

/// 起一个只挂 `/api/show` 的假端点（ollama 原生接口用）
async fn spawn_show(body: Value) -> String {
    let app = Router::new().route(
        "/api/show",
        post(move || {
            let body = body.clone();
            async move { Json(body) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

/// LM Studio 同时给两个数，**已加载窗口优先**。
///
/// 这两个数在真实机器上可以差 16 倍（131072 上限、8192 实载）。拿上限去
/// 判断"要不要折叠"，等于一直以为还有余量，直到服务端 400。
#[tokio::test]
async fn lmstudio_prefers_the_loaded_window_over_the_max() {
    let base = spawn_get(
        "/api/v0/models",
        json!({"data": [
            {"id": "other-model", "state": "not-loaded", "max_context_length": 32768},
            {"id": "test-model", "state": "loaded",
             "max_context_length": 131072, "loaded_context_length": 8192}
        ]}),
    )
    .await;

    let client = LlmClient::new(cfg(base)).unwrap();
    let w = client.detect_window().await;
    assert_eq!(w.tokens, 8192, "要的是这次加载真正用的窗口");
    assert!(w.probed, "端点报出来的就得算问到了");
    assert!(w.source.contains("已加载窗口"), "来源：{}", w.source);
}

/// 模型还没加载时只有 `max_context_length`，照样能用 —— 这是启动时的常态。
#[tokio::test]
async fn lmstudio_falls_back_to_the_max_when_nothing_is_loaded() {
    let base = spawn_get(
        "/api/v0/models",
        json!({"data": [{"id": "test-model", "state": "not-loaded", "max_context_length": 131072}]}),
    )
    .await;

    let w = LlmClient::new(cfg(base)).unwrap().detect_window().await;
    assert_eq!(w.tokens, 131072);
    assert!(w.source.contains("模型上限"), "来源：{}", w.source);
}

/// 模型名对不上、也没有任何一个已加载 —— **宁可返回默认值**，也不许拿
/// 别的模型的窗口当自己的。拿错了比不知道更坏：错得毫无痕迹。
#[tokio::test]
async fn lmstudio_does_not_borrow_another_models_window() {
    let base = spawn_get(
        "/api/v0/models",
        json!({"data": [{"id": "someone-else", "state": "not-loaded", "max_context_length": 262144}]}),
    )
    .await;

    let w = LlmClient::new(cfg(base)).unwrap().detect_window().await;
    assert!(!w.probed, "对不上就该老实说没问到");
    assert_eq!(w.tokens, harness::core::llm::DEFAULT_CONTEXT_WINDOW);
}

/// ollama 的窗口在 `model_info` 里，键名带架构前缀，只能按后缀找。
#[tokio::test]
async fn ollama_reads_the_context_length_from_model_info() {
    let base = spawn_show(json!({
        "model_info": {"general.architecture": "llama", "llama.context_length": 40960}
    }))
    .await;

    let w = LlmClient::new(cfg(base)).unwrap().detect_window().await;
    assert_eq!(w.tokens, 40960);
    assert!(w.source.contains("context_length"), "来源：{}", w.source);
}

/// 人显式设过 `num_ctx` 就以它为准：那才是真正生效的值，
/// `model_info` 里的只是模型出厂能力。
#[tokio::test]
async fn ollama_prefers_an_explicit_num_ctx() {
    let base = spawn_show(json!({
        "model_info": {"llama.context_length": 131072},
        "parameters": "num_ctx 16384\ntemperature 0.8"
    }))
    .await;

    let w = LlmClient::new(cfg(base)).unwrap().detect_window().await;
    assert_eq!(w.tokens, 16384);
    assert!(w.source.contains("num_ctx"), "来源：{}", w.source);
}

/// 两个接口都没有（例如 OpenAI 官方）时退默认值，且**不报错** ——
/// 不知道窗口多大不该拦住任何一轮任务。
#[tokio::test]
async fn an_endpoint_that_reports_nothing_falls_back_quietly() {
    let base = spawn_get("/v1/models", json!({"data": [{"id": "test-model"}]})).await;
    let w = LlmClient::new(cfg(base)).unwrap().detect_window().await;
    assert!(!w.probed);
    assert_eq!(w.tokens, harness::core::llm::DEFAULT_CONTEXT_WINDOW);
}
