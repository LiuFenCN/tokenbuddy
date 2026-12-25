//! 模型接入层。
//!
//! 只做两件事：把一段对话发出去、把文本拿回来。**不含任何业务语义** ——
//! 拆任务、写稿、打分全部在各自模块里，这里不认识 task、不认 acceptance。
//!
//! 支持三种**真的不一样**的方言（不是"多写几个 if"，是消息结构和工具调用都不同）：
//!
//! | 协议 | 谁在用 | 对话端点 | 鉴权 |
//! |---|---|---|---|
//! | `openai` | LM Studio、ollama、vLLM、OpenAI、DeepSeek、Kimi、硅基流动… | `POST {base}/chat/completions` | `Authorization: Bearer` |
//! | `anthropic` | Claude 原生 API | `POST {base}/messages` | `x-api-key` + `anthropic-version` |
//! | `gemini` | Google Gemini 原生 API | `POST {base}/models/{model}:generateContent` | `x-goog-api-key` |
//!
//! 绝大多数"本地/国产模型"都吃 OpenAI 那一套，所以它是默认值；
//! Anthropic 单独实现，因为它的 `system` 在顶层、工具结果是 user 消息里的
//! `tool_result` 块、`max_tokens` 必填 —— 套 OpenAI 的壳会直接 400。
//! Gemini 同理：模型名在 URL 里、工具结果叫 `functionResponse`、没有调用 id。
//!
//! 刻意不引入 SDK：一个 POST 能解决的事，不值得为它锁死一个框架。
//! 代价是响应解析要手写容错 —— 下面 `parse_response` 那几十行就是代价。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub mod profile;
pub use profile::ModelProfile;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;

/// LM Studio 默认监听 1234，且自带 `/v1` OpenAI 兼容层（免 key、忽略 model 名）。
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:1234/v1";

/// 接入协议。设置里选「LM Studio / ollama / OpenAI / DeepSeek / 自定义」时，
/// 落的都是 `openai`；只有选 Claude 才是 `anthropic`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    OpenAi,
    Anthropic,
    Gemini,
}

impl Protocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Protocol::OpenAi => "openai",
            Protocol::Anthropic => "anthropic",
            Protocol::Gemini => "gemini",
        }
    }

    /// 认不出来就当 OpenAI 兼容 —— 这是绝大多数端点的现实，
    /// 而且猜错的表现是"请求 404"，比"拒绝启动"好排查。
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" | "claude" => Protocol::Anthropic,
            "gemini" | "google" | "google-gemini" => Protocol::Gemini,
            _ => Protocol::OpenAi,
        }
    }
}

/// Anthropic 协议必须带版本头，且它不认空值。
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// 未设 HARNESS_LLM_MODEL 时用的占位模型名。LM Studio 不校验 model 字段，
/// 加载了哪个模型就用哪个；ollama 会在 404 里明确报出来，届时再设真名。
pub const DEFAULT_MODEL: &str = "local-model";

/// 探测不到时按这个数算。
///
/// 32k 是"宁可早折叠也不爆窗口"的保守值：本地 LM Studio 常见 8k~32k，
/// 云端模型动辄 128k+。估小了只是多折几次（多花一次工具调用能补回来），
/// 估大了是直接把请求打成 400 —— 两种错的代价不对称，所以往小里猜。
///
/// 注意：能问端点就问，别用这个值当答案。LM Studio 的 `/api/v0/models` 会给
/// `loaded_context_length` / `max_context_length`，ollama 的 `/api/show` 会给
/// `*.context_length` —— 让人去界面里翻这些数字抄一遍，是把机器能做的事推给人。
pub const DEFAULT_CONTEXT_WINDOW: u32 = 32_768;

#[derive(Debug, Clone)]
pub struct LlmConfig {
    /// 到 `/v1` 为止，不含 `/chat/completions` 或 `/messages`
    pub base_url: String,
    pub model: String,
    pub protocol: Protocol,
    pub api_key: Option<String>,
    pub temperature: f32,
    pub timeout: Duration,
    /// 每百万 token 单价（美元）。本地模型留 0 —— 编个价格出来，
    /// 汇总里的"花费"就成了假数据，而假数据比没有数据更坏。
    pub price_in_per_mtok: f64,
    pub price_out_per_mtok: f64,
    /// 手动指定的窗口大小（token）。**0 = 自动探测**，这是默认。
    ///
    /// 执行器靠它判断"上下文是不是快满了、旧工具结果该折叠了"。
    /// 只有探测不到、而人明确知道真值时才有必要手填（比如云端某模型的
    /// 窗口没写在任何可访问的接口里）——填了就以填的为准，探测不再覆盖。
    pub context_window: u32,
}

impl LlmConfig {
    /// 用本地 LM Studio + 指定模型名。
    pub fn local(model: impl Into<String>) -> Self {
        LlmConfig {
            base_url: DEFAULT_BASE_URL.to_string(),
            model: model.into(),
            protocol: Protocol::OpenAi,
            api_key: None,
            temperature: 0.2,
            timeout: Duration::from_secs(120),
            price_in_per_mtok: 0.0,
            price_out_per_mtok: 0.0,
            // 0 = 自动：用之前先问端点要，问不到才退回默认值
            context_window: 0,
        }
    }

    /// 从环境变量读配置。
    ///
    /// **默认就是真模型**（本地 LM Studio）：不设 `HARNESS_LLM_MODEL` 用占位名
    /// `local-model`（LM Studio 忽略 model 字段，加载了哪个用哪个）。
    /// 显式 `HARNESS_ENGINE=mock` 才退回演示执行器 —— 演示必须**主动选择**，
    /// 否则"没配模型"和"在用演示"会被混为一谈，这是排障时最贵的误会。
    /// 想强制指定模型名（ollama / 云端）才需要设 `HARNESS_LLM_MODEL`。
    pub fn from_env() -> Option<Self> {
        // 演示引擎是显式 opt-in：HARNESS_ENGINE=mock
        if std::env::var("HARNESS_ENGINE")
            .ok()
            .map(|v| v.trim().eq_ignore_ascii_case("mock"))
            .unwrap_or(false)
        {
            return None;
        }
        let model = std::env::var("HARNESS_LLM_MODEL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let base_url = std::env::var("HARNESS_LLM_BASE_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());

        let api_key = std::env::var("HARNESS_LLM_API_KEY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        let num = |k: &str| -> Option<f64> {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
        };

        Some(LlmConfig {
            base_url,
            model,
            protocol: std::env::var("HARNESS_LLM_PROTOCOL")
                .ok()
                .map(|v| Protocol::parse(&v))
                .unwrap_or(Protocol::OpenAi),
            api_key,
            temperature: num("HARNESS_LLM_TEMPERATURE").unwrap_or(0.2) as f32,
            timeout: Duration::from_secs(
                num("HARNESS_LLM_TIMEOUT_SECS").unwrap_or(120.0).max(5.0) as u64
            ),
            price_in_per_mtok: num("HARNESS_LLM_PRICE_IN").unwrap_or(0.0),
            price_out_per_mtok: num("HARNESS_LLM_PRICE_OUT").unwrap_or(0.0),
            context_window: num("HARNESS_LLM_CONTEXT_WINDOW")
                .map(|n| n.max(0.0) as u32)
                // 填个 8 之类的显然是手滑，当没填（于是走自动探测）
                .filter(|n| *n >= 1024)
                .unwrap_or(0),
        })
    }

    /// 给日志/健康检查看的一行摘要（**不含 key**）
    pub fn describe(&self) -> String {
        format!("{} @ {}", self.model, self.base_url)
    }

    /// 对话端点。三种协议路径不同，这是它们最表层的差异。
    ///
    /// Gemini 的模型名在路径里，不在 body 里；base 可以填到 `/v1beta`，
    /// 也可以直接填 `.../v1beta/models`（两种写法都有人用）。
    pub fn endpoint(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        match self.protocol {
            Protocol::OpenAi => format!("{base}/chat/completions"),
            Protocol::Anthropic => format!("{base}/messages"),
            Protocol::Gemini => {
                let model = self.model.trim().trim_start_matches("models/");
                if base.ends_with("/models") {
                    format!("{base}/{model}:generateContent")
                } else {
                    format!("{base}/models/{model}:generateContent")
                }
            }
        }
    }

    /// 列模型端点。两边都叫 `/models`，但 Anthropic 要鉴权头。
    pub fn models_url(&self) -> String {
        format!("{}/models", self.base_url.trim_end_matches('/'))
    }

    /// 不看密钥的配置身份：同一个端点 + 协议 + 模型不该被当成两条备用路。
    pub fn identity(&self) -> String {
        format!(
            "{}|{}|{}",
            self.base_url.trim_end_matches('/'),
            self.model,
            self.protocol.as_str()
        )
    }
}

/// 一条备用端点最近一次旁路尝试的本地状态。只记故障状态，不存密钥。
#[derive(Debug, Clone, serde::Serialize)]
pub struct FallbackEndpointStatus {
    pub identity: String,
    pub label: String,
    pub model: String,
    pub base_url: String,
    pub protocol: String,
    pub last_attempt_at: Option<i64>,
    pub last_ok: Option<bool>,
    pub last_error: Option<String>,
    pub attempts: u32,
    pub successes: u32,
}

/// 旁路尝试审计事件。客户端只负责抛出，落库由服务端装配层决定。
#[derive(Debug, Clone)]
pub struct FallbackAuditEvent {
    pub at: i64,
    pub from_label: String,
    pub to_label: String,
    pub to_identity: String,
    pub ok: bool,
    pub error: Option<String>,
}

/* ================================================================== *
 * 错误
 * ================================================================== */

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("连不上模型端点：{0}")]
    Transport(String),
    #[error("模型返回 HTTP {status}：{body}")]
    Api { status: u16, body: String },
    #[error("模型返回了空内容{0}")]
    Empty(String),
    #[error("模型输出不是有效 JSON：{0}")]
    BadJson(String),
}

impl LlmError {
    /// 网络抖动值得重试；模型说"你的 key 不对"重试一万次也没用。
    pub fn retryable(&self) -> bool {
        match self {
            LlmError::Transport(msg) => {
                // 端口没人监听是确定性失败：2 秒后再试一次还是同一个拒绝。
                // 真机 R02：端点写错时连着重试 3 次，用户只看到任务反复派发。
                let refused = msg.to_lowercase();
                !(refused.contains("connection refused")
                    || refused.contains("actively refused")
                    || refused.contains("os error 10061")
                    || refused.contains("tcp connect error"))
            }
            LlmError::Api { status, body } => {
                *status == 429
                    || *status >= 500
                    // LM Studio 的本地引擎偶尔会返回 400 "Engine protocol predict
                    // request failed: fetch failed" —— 这不是请求格式错，是后端推理
                    // 进程临时掉线。把它当不可重试，用户只会看到"执行失败"。
                    || (*status == 400
                        && (body.contains("Engine protocol predict request failed")
                            || body.contains("fetch failed")))
            }
            LlmError::Empty(_) | LlmError::BadJson(_) => true,
        }
    }

    /// 能否转移到备用端点。
    ///
    /// 400 / 401 / 403 / 404 多为请求格式、密钥或模型名问题，换端点也会重复；
    /// 传输失败、429、5xx 才值得试下一条已保存的 profile。空正文 / 坏 JSON 是模型输出问题，不旁路。
    pub fn failoverable(&self) -> bool {
        match self {
            LlmError::Transport(_) => true,
            LlmError::Api { status, .. } => *status == 429 || *status >= 500,
            LlmError::Empty(_) | LlmError::BadJson(_) => false,
        }
    }
}

/* ================================================================== *
 * 对话
 * ================================================================== */

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: String,
    /// 模型要求调用工具时，这条 assistant 消息带的就是它
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallReq>>,
    /// role=tool 的消息用它指回是哪一次调用
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    fn base(role: &str, content: impl Into<String>) -> Self {
        ChatMessage {
            role: role.into(),
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn user(s: impl Into<String>) -> Self {
        Self::base("user", s)
    }

    pub fn assistant(s: impl Into<String>) -> Self {
        Self::base("assistant", s)
    }

    /// 把工具执行结果回灌给模型。`content` 必须是**给人看也说得通**的文本，
    /// 因为模型接下来全靠它做判断 —— 塞一个裸 JSON 错误对象进去，
    /// 模型会当成数据而不是错误。
    pub fn tool_result(call_id: &str, content: impl Into<String>) -> Self {
        ChatMessage {
            role: "tool".into(),
            content: content.into(),
            tool_calls: None,
            tool_call_id: Some(call_id.to_string()),
        }
    }

    /// 模型要调工具的那一条 assistant 消息（原样回放，协议要求）
    pub fn assistant_tool_calls(calls: Vec<ToolCallReq>) -> Self {
        ChatMessage {
            role: "assistant".into(),
            content: String::new(),
            tool_calls: Some(calls),
            tool_call_id: None,
        }
    }
}

/* ---------------- function calling ---------------- */

/// 一个工具对模型的自述。`parameters` 是 JSON Schema。
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// 模型发出的一次工具调用请求。
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct ToolCallReq {
    pub id: String,
    pub name: String,
    /// 原始 JSON 字符串。协议里它就是字符串，不要提前解析 ——
    /// 解析失败要能原样回给模型看"你给的参数不是 JSON"
    pub arguments: String,
}

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub system: String,
    /// 至少一条。多轮用于「上一版不对，按这个错误改」，以及工具调用的往返。
    pub messages: Vec<ChatMessage>,
    /// 请求服务端开 JSON 模式。ollama 部分版本会忽略，所以 prompt 约束才是主保险。
    pub json: bool,
    pub max_tokens: Option<u32>,
    /// 声明可用工具。为空 = 不调工具（分解器、验收器都不需要）。
    pub tools: Vec<ToolSpec>,
    /// 强制本轮必须调用工具（OpenAI 兼容端的 `tool_choice`）。
    /// 只给“明确要写文件”的首轮用：小模型很容易直接写一句“已完成”，
    /// 但工作区里什么都没有。`None` = 不限制。
    pub tool_choice: Option<String>,
}

impl ChatRequest {
    pub fn one_shot(system: impl Into<String>, user: impl Into<String>) -> Self {
        ChatRequest {
            system: system.into(),
            messages: vec![ChatMessage::user(user)],
            json: true,
            max_tokens: None,
            tools: Vec::new(),
            tool_choice: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChatOut {
    pub text: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// 服务端上报的缓存命中输入 token。`None` = 这家没给，不等于 0。
    pub cache_hit_tokens: Option<u64>,
    /// 非空表示模型不想现在回答，它想先调工具
    pub tool_calls: Vec<ToolCallReq>,
    /// 推理模型的思考文本（DeepSeek `reasoning_content` / Anthropic `thinking`）。
    /// 只用于界面上"正在思考"的可见反馈，绝不混进正文或回灌给模型。
    pub reasoning: String,
}

impl ChatOut {
    pub fn cost_usd(&self, cfg: &LlmConfig) -> f64 {
        (self.tokens_in as f64 * cfg.price_in_per_mtok
            + self.tokens_out as f64 * cfg.price_out_per_mtok)
            / 1_000_000.0
    }

    pub fn wants_tools(&self) -> bool {
        !self.tool_calls.is_empty()
    }
}

/// 执行器/拆解器只认这个 trait —— 于是全部业务逻辑都能用脚本化后端跑单测，
/// 不需要网络、不需要模型、不会因为模型换版本而测试变红。
pub trait ChatBackend: Send + Sync {
    fn label(&self) -> String;
    fn complete<'a>(&'a self, req: &'a ChatRequest) -> BoxFuture<'a, Result<ChatOut, LlmError>>;

    /// 这个后端的模型档位（族 / 参数量 / 工具轮数 / 上下文软上限）。
    ///
    /// 默认给 `unknown`：脚本化后端和测试后端不该因为“模型名没进表”改变行为。
    /// 真实客户端覆盖成按当前配置自动识别，换模型时即时生效。
    fn profile(&self) -> ModelProfile {
        ModelProfile::default()
    }

    /// 这次调用花了多少钱。默认 0 —— 本地模型不花钱，
    /// 而"编一个价格出来"会让汇总里的花费变成假数据，假数据比没有数据更坏。
    fn cost_usd(&self, _out: &ChatOut) -> f64 {
        0.0
    }

    /// 这个后端能吞下多少 token 输入。
    ///
    /// 执行器靠它在**发请求之前**判断要不要折叠旧工具结果。默认给保守值：
    /// 不知道窗口多大时宁可早折叠，也不要等模型把请求打成 400。
    /// 有配置的后端（`LlmClient`）覆盖成实时读配置 —— 设置里改完立刻生效，
    /// 不用重启进程。
    fn context_window(&self) -> usize {
        DEFAULT_CONTEXT_WINDOW as usize
    }
}

/* ================================================================== *
 * HTTP 实现
 * ================================================================== */

/* ================================================================== *
 * 上下文窗口：能问就问，问不到才猜
 * ================================================================== */

/// 一次探测的结果：窗口多大，以及这个数字是哪来的。
///
/// 为什么必须带来源：界面只显示「131072」而模型实际是按 8192 加载的，
/// 人看到折叠就会觉得"程序乱来"。写上「LM Studio · 模型上限」就能一眼看出
/// 那是模型的能力上限、不是这次加载的实值，该去 LM Studio 里核对就去了。
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub tokens: u32,
    /// 人话来源，例如 `LM Studio · 已加载窗口` / `ollama · qwen2.context_length`
    pub source: String,
    /// 端点自己报的（false = 默认值，说明谁也没告诉程序真值）
    pub probed: bool,
}

/// 端点对函数调用的支持情况。
///
/// 三态而不是布尔：**不知道就走老路**。云端端点大多不暴露模板，硬判成
/// "不支持"会把正常的工具链关掉；而判成"支持"又会让 gemma3 这类模型继续
/// 静默失败。所以 `None` 表示"没探到"，只用来显示和提示，不做任何裁决。
#[derive(Debug, Clone)]
pub struct ToolSupport {
    pub supported: Option<bool>,
    pub source: String,
}

impl ToolSupport {
    /// 明确知道不支持 —— 只有这一种情况才值得给人报警。
    pub fn known_unsupported(&self) -> bool {
        self.supported == Some(false)
    }
}

impl WindowInfo {
    fn manual(tokens: u32) -> Self {
        WindowInfo {
            tokens,
            source: "手动指定（HARNESS_LLM_CONTEXT_WINDOW）".into(),
            probed: true,
        }
    }

    /// 什么也没问着时的答案。`probed=false` 让界面能如实说"这是猜的"。
    ///
    /// `tokens = 0` 是有意的：0 = 跟随端点（不知道就是不知道）。
    /// 以前这里填 32768，界面就把"我们内部的保守预算"当成端点的上下文长度
    /// 报出来 —— 那是假数据。真实窗口只认端点自己报的数（见 [`Self::effective_tokens`]
    /// 给内部预算用的兜底）。
    pub fn fallback() -> Self {
        WindowInfo {
            tokens: 0,
            source: "端点未上报".into(),
            probed: false,
        }
    }

    /// 内部预算（折叠旧工具结果、限制输出长度）该按多大窗口算。
    ///
    /// 端点报了就用端点值；没报（`tokens == 0`）才退回内部的保守默认 —— 这个数
    /// **只用于预算**，不对外宣称是"上下文长度"。
    pub fn effective_tokens(&self) -> usize {
        if self.tokens >= 1024 {
            self.tokens as usize
        } else {
            DEFAULT_CONTEXT_WINDOW as usize
        }
    }
}

/// 探测缓存。key 是「端点 + 模型」的指纹 —— 换了任何一个，旧数字立刻作废。
type ProbeCache = Option<(String, WindowInfo)>;

fn probe_key(cfg: &LlmConfig) -> String {
    format!(
        "{}|{}|{}",
        cfg.base_url.trim_end_matches('/'),
        cfg.model,
        cfg.protocol.as_str()
    )
}

pub struct LlmClient {
    http: reqwest::Client,
    /// 配置可热切换。设置面板一保存就换掉这里 —— 这是「设置自动保存」能成立的
    /// 前提：一个每次都要重启才生效的开关，等于假自动保存。
    cfg: RwLock<LlmConfig>,
    /// 上次问到的窗口。`context_window()` 是同步方法（执行器在轮内循环里调），
    /// 不能在那儿发请求，所以探测必须由 async 侧（健康检查 / 启动）先跑一遍。
    probed: RwLock<ProbeCache>,
    /// 最近一次模型请求的 prompt 大小（端点回的 token 数）。
    /// 这是界面那枚"上下文占用"环的唯一可靠来源：账本里的 `tokens_in` 是
    /// 一轮多轮推理的**累加**，拿它当占用会算出 >100% 的荒唐数字。
    last_prompt: AtomicU64,
    /// 备用模型配置。只在主端点出现可转移故障时按顺序尝试一次；不放密钥参与身份。
    fallbacks: RwLock<Vec<LlmConfig>>,
    /// 每条备用端点的最近尝试结果；只保留内存状态，重启后清空。
    fallback_status: RwLock<HashMap<String, FallbackEndpointStatus>>,
    /// 旁路审计回调。装配层挂上后，每次成功 / 失败都会抛一条事件。
    fallback_listener: RwLock<Option<Arc<dyn Fn(&FallbackAuditEvent) + Send + Sync>>>,
}

impl LlmClient {
    /// 最近一次真正发出去的请求有多大（input token 数）。
    pub fn last_prompt_tokens(&self) -> u64 {
        self.last_prompt.load(Ordering::Relaxed)
    }
    pub fn new(cfg: LlmConfig) -> Result<Self, LlmError> {
        // 不在这里钉总超时：配置随时会换，超时跟着每次请求走。
        let http = reqwest::Client::builder()
            .user_agent("tokenbuddy-harness/0.1")
            .build()
            .map_err(|e| LlmError::Transport(e.to_string()))?;
        Ok(LlmClient {
            http,
            cfg: RwLock::new(cfg),
            probed: RwLock::new(None),
            last_prompt: AtomicU64::new(0),
            fallbacks: RwLock::new(Vec::new()),
            fallback_status: RwLock::new(HashMap::new()),
            fallback_listener: RwLock::new(None),
        })
    }

    /// 更新备用配置列表。保存设置 / 切换档位后调用；列表由调用方去重。
    pub fn set_fallbacks(&self, fallbacks: Vec<LlmConfig>) {
        match self.fallbacks.write() {
            Ok(mut f) => *f = fallbacks,
            Err(poisoned) => *poisoned.into_inner() = fallbacks,
        }
    }

    /// 挂上旁路审计回调。装配层负责把事件写进台账；客户端本身不认识数据库。
    pub fn set_fallback_listener(&self, listener: Arc<dyn Fn(&FallbackAuditEvent) + Send + Sync>) {
        if let Ok(mut slot) = self.fallback_listener.write() {
            *slot = Some(listener);
        }
    }

    /// 某条备用端点的最近状态；没有尝试过时返回 `None`。
    pub fn fallback_status(&self, identity: &str) -> Option<FallbackEndpointStatus> {
        self.fallback_status.read().ok()?.get(identity).cloned()
    }

    fn now_millis() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    fn record_fallback(
        &self,
        from: &LlmConfig,
        fb: &LlmConfig,
        ok: bool,
        error: Option<String>,
    ) {
        let at = Self::now_millis();
        if let Ok(mut map) = self.fallback_status.write() {
            let entry = map.entry(fb.identity()).or_insert_with(|| FallbackEndpointStatus {
                identity: fb.identity(),
                label: fb.describe(),
                model: fb.model.clone(),
                base_url: fb.base_url.clone(),
                protocol: fb.protocol.as_str().to_string(),
                last_attempt_at: None,
                last_ok: None,
                last_error: None,
                attempts: 0,
                successes: 0,
            });
            entry.last_attempt_at = Some(at);
            entry.last_ok = Some(ok);
            entry.last_error = error.clone();
            entry.attempts += 1;
            if ok {
                entry.successes += 1;
            }
        }

        let event = FallbackAuditEvent {
            at,
            from_label: from.describe(),
            to_label: fb.describe(),
            to_identity: fb.identity(),
            ok,
            error: error.clone(),
        };
        if let Ok(slot) = self.fallback_listener.read() {
            if let Some(listener) = slot.as_ref() {
                listener(&event);
            }
        }
    }

    /// 当前生效配置的一份拷贝。
    ///
    /// 拷贝而不是借用：调用方要跨 await 用它，持着读锁跨 await
    /// 会让「保存设置」在后面排队等一次模型调用跑完（最长 120s）。
    pub fn config(&self) -> LlmConfig {
        match self.cfg.read() {
            Ok(c) => c.clone(),
            // 持锁线程 panic 了也得能读出来：配置是纯数据，不存在"写坏了"。
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// 换配置（设置保存时调用）。不用重启进程，下一次请求就走新端点。
    pub fn set_config(&self, cfg: LlmConfig) {
        match self.cfg.write() {
            Ok(mut c) => *c = cfg,
            Err(poisoned) => *poisoned.into_inner() = cfg,
        }
    }

    /// `GET /models`。只用于「连上没 / 有哪些模型」，**不参与任何决策** ——
    /// 探测失败不代表下次调用会失败（模型可能正被加载），反过来也一样。
    pub async fn probe(&self) -> Result<Vec<String>, LlmError> {
        let cfg = self.config();
        let mut rb = self.http.get(cfg.models_url()).timeout(cfg.timeout);
        if let Some(k) = &cfg.api_key {
            // 两种协议的鉴权头不一样，带错了会得到一个 401，而不是"没有模型"
            rb = match cfg.protocol {
                Protocol::OpenAi => rb.bearer_auth(k),
                Protocol::Anthropic => rb
                    .header("x-api-key", k)
                    .header("anthropic-version", ANTHROPIC_VERSION),
                Protocol::Gemini => rb.header("x-goog-api-key", k),
            };
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| LlmError::Transport(describe_err(&e)))?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(LlmError::Api {
                status,
                body: truncate(&resp.text().await.unwrap_or_default(), 300),
            });
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| LlmError::Transport(describe_err(&e)))?;
        // 两边都是 {"data":[{"id":"..."}]}；ollama 的 /v1/models 也一样。
        // 万一某个实现给的是 {"models":[{"name":...}]}，也顺手认一下。
        let list = v["data"].as_array().or_else(|| v["models"].as_array());
        let names = list
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        m["id"]
                            .as_str()
                            .or_else(|| m["name"].as_str())
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(names)
    }
}

/// 模板里到底有没有函数调用这一档。
///
/// 判据只看模板里有没有 `tools` / `tool_call` 这两个词：llama.cpp 是按模板
/// 里的 `tools` 变量决定要不要把工具段渲染进 prompt 的，模板不引用它，
/// 厂商传进来的 `tools` 就整段被丢掉 —— 这是**静默**的，接口照样回 200。
/// 宁可只认这两个词（漏判的成本是"照常跑"，误判的成本是把工具关掉）。
fn template_has_tools(tpl: &str) -> bool {
    tpl.contains("tools") || tpl.contains("tool_call")
}

/* ------------------------------------------------------------------ *
 * 上下文窗口探测
 * ------------------------------------------------------------------ */

impl LlmClient {
    /// 端点的**原生**根路径（去掉尾巴上的 `/v1`）。
    ///
    /// 填进来的是 OpenAI 兼容地址（`.../v1`），而 LM Studio 的 `/api/v0/models`、
    /// ollama 的 `/api/show` 都挂在根上、不在 `/v1` 底下，所以要往回退一层。
    fn native_root(cfg: &LlmConfig) -> String {
        let b = cfg.base_url.trim_end_matches('/');
        b.strip_suffix("/v1").unwrap_or(b).to_string()
    }

    /// 问端点：这个模型能吃多少 token。
    ///
    /// **探测失败不影响任何事**：问不到就退默认值，绝不因为"不知道窗口多大"
    /// 把一轮任务拦下来。它的唯一作用是让折叠决策有个真实的数可依。
    pub async fn detect_window(&self) -> WindowInfo {
        let cfg = self.config();
        // 手填的优先：人可能握着文档或截图，不该被一次探测覆盖
        if cfg.context_window >= 1024 {
            let info = WindowInfo::manual(cfg.context_window);
            self.store_probe(&cfg, &info);
            return info;
        }
        let root = Self::native_root(&cfg);
        // 3s：这是"顺手问一句"，不能把健康检查拖成一直转圈
        let t = cfg.timeout.min(Duration::from_secs(3));

        let info = match self.lmstudio_window(&cfg, &root, t).await {
            Some(w) => w,
            None => match self.llamacpp_window(&cfg, &root, t).await {
                Some(w) => w,
                None => self
                    .ollama_window(&cfg, &root, t)
                    .await
                    .unwrap_or_else(WindowInfo::fallback),
            },
        };
        self.store_probe(&cfg, &info);
        info
    }

    /// 端点会不会**真的把 tools 传下去**、模型会不会回 `tool_calls`。
    ///
    /// 这是真机上血的教训：gemma3 / gemma3n 的对话模板里根本没有函数调用这一档，
    /// llama.cpp 收到 `tools` 会**静默丢掉**（不报错、不回 tool_calls），模型于是
    /// 只管写代码或散文。整轮任务被打回 3 次，报的是"没有实际写入文件" ——
    /// 人看到的是"模型不听话"，真相是"这个模型没有工具这一维"。
    ///
    /// 只对 llama.cpp 判得了：它把模板原样挂在 `GET /props` 上。其它端点
    /// 探测一律返回 `None`（不知道），**不知道就当能用** —— 宁可按老路跑，
    /// 也不能凭猜测把正常端点的工具关掉。
    pub async fn detect_tool_support(&self) -> ToolSupport {
        let cfg = self.config();
        let root = Self::native_root(&cfg);
        let t = cfg.timeout.min(Duration::from_secs(3));
        match self.llamacpp_chat_template(&cfg, &root, t).await {
            Some(tpl) => {
                let has = template_has_tools(&tpl);
                ToolSupport {
                    supported: Some(has),
                    source: if has {
                        "llama.cpp · 模板带 tools 段".into()
                    } else {
                        "llama.cpp · 模板没有 tools 段（tools 参数会被丢掉）".into()
                    },
                }
            }
            None => ToolSupport {
                supported: None,
                source: "端点没报对话模板，无法判断".into(),
            },
        }
    }

    /// llama.cpp 的模板：`GET /props`。只认标了 `owned_by: llamacpp` /
    /// 带 `chat_template` 的端点，避免把别的服务的 `/props` 误读成模板。
    async fn llamacpp_chat_template(
        &self,
        cfg: &LlmConfig,
        root: &str,
        t: Duration,
    ) -> Option<String> {
        let mut rb = self.http.get(format!("{root}/props")).timeout(t);
        if let Some(k) = &cfg.api_key {
            rb = rb.bearer_auth(k);
        }
        let v: serde_json::Value = rb.send().await.ok()?.json().await.ok()?;
        let tpl = v["chat_template"].as_str()?.to_string();
        (!tpl.trim().is_empty()).then_some(tpl)
    }

    /// 本地端点可能 **JIT 加载**：模型没加载时，第一次 `chat/completions`
    /// 会先等它从磁盘载入。真机量到 LM Studio 冷加载 **254 秒**，而正常请求
    /// 超时是 120 秒 —— 于是第一轮必然报"连不上端点"，人看到的是模型坏了。
    ///
    /// 这里先问一句原生状态：明确未加载就发一次 `max_tokens:1` 的预热请求，
    /// 超时单独放宽到 600 秒（加载时间不受请求超时管辖）。已加载/不是本地
    /// 端点/问不到状态，都安静跳过，绝不拦任务。
    ///
    /// 支持两种本地端点：
    /// - LM Studio：`GET /api/v0/models` 的 `state`
    /// - llama.cpp router：`GET /v1/models` 的 `status.value`（可 `unloaded/loading`）
    pub async fn ensure_model_ready(&self) -> Result<Option<Duration>, String> {
        let cfg = self.config();
        // 只对本地端点做：云端没有"冷加载"，多发一次请求只是白花钱
        let local = cfg.base_url.contains("127.0.0.1")
            || cfg.base_url.contains("localhost")
            || cfg.base_url.contains("0.0.0.0");
        if !local || cfg.protocol != Protocol::OpenAi {
            return Ok(None);
        }
        let root = Self::native_root(&cfg);

        if let Some(state) = self.lmstudio_model_state(&cfg, &root).await {
            // 名字对不上（占位名 local-model）就不猜：猜错会往别的模型发预热
            if state.is_empty() || state == "loaded" {
                return Ok(None);
            }
            return self.warm_up_model(&cfg).await;
        }

        if let Some((state, exit_code)) = self.llamacpp_model_state(&cfg, &root).await {
            if state == "loaded" {
                return Ok(None);
            }
            if state == "failed" {
                let code = exit_code
                    .map(|c| format!("（退出码 {c}）"))
                    .unwrap_or_default();
                return Err(format!(
                    "llama.cpp 模型加载失败{code}：{}。请先在 llama.cpp 里换模型或清掉显存再试。",
                    cfg.model
                ));
            }
            return self.warm_up_model(&cfg).await;
        }
        Ok(None)
    }

    async fn lmstudio_model_state(&self, cfg: &LlmConfig, root: &str) -> Option<String> {
        let mut rb = self
            .http
            .get(format!("{root}/api/v0/models"))
            .timeout(Duration::from_secs(5));
        if let Some(k) = &cfg.api_key {
            rb = rb.bearer_auth(k);
        }
        let v: serde_json::Value = rb.send().await.ok()?.json().await.ok()?;
        let hit = v["data"]
            .as_array()?
            .iter()
            .find(|m| m["id"].as_str() == Some(cfg.model.as_str()))?;
        hit["state"].as_str().map(str::to_string)
    }

    async fn llamacpp_model_state(
        &self,
        cfg: &LlmConfig,
        root: &str,
    ) -> Option<(String, Option<i64>)> {
        let mut rb = self
            .http
            .get(format!("{root}/v1/models"))
            .timeout(Duration::from_secs(5));
        if let Some(k) = &cfg.api_key {
            rb = rb.bearer_auth(k);
        }
        let v: serde_json::Value = rb.send().await.ok()?.json().await.ok()?;
        let hit = v["data"]
            .as_array()?
            .iter()
            .find(|m| m["id"].as_str() == Some(cfg.model.as_str()))?;
        // 普通云端 OpenAI 也可能有 `/v1/models`，但没有 status/llamacpp 标记，
        // 不能把它的条目当成本地加载状态。
        if hit["owned_by"].as_str() != Some("llamacpp") && hit["status"].is_null() {
            return None;
        }
        let state = hit["status"]["value"]
            .as_str()
            .or_else(|| hit["status"].as_str())
            .unwrap_or("")
            .to_string();
        if state.is_empty() {
            return None;
        }
        Some((state, hit["status"]["exit_code"].as_i64()))
    }

    async fn warm_up_model(&self, cfg: &LlmConfig) -> Result<Option<Duration>, String> {
        let body = json!({
            "model": cfg.model,
            "messages": [{"role": "user", "content": "ping"}],
            "max_tokens": 1,
            "temperature": 0,
            "stream": false,
        });
        let t0 = Instant::now();
        let mut rb = self
            .http
            .post(cfg.endpoint())
            // 加载时间不受普通请求超时限制：给足 10 分钟
            .timeout(Duration::from_secs(600))
            .json(&body);
        if let Some(k) = &cfg.api_key {
            rb = rb.bearer_auth(k);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| format!("预热请求没送达：{}", describe_err(&e)))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let brief: String = text.chars().take(200).collect();
            return Err(format!("预热请求返回 {status}：{brief}"));
        }
        Ok(Some(t0.elapsed()))
    }

    /// llama.cpp router 的窗口：`GET /v1/models`。
    ///
    /// router 返回的每项带 `context_length`（模型上限）和 `meta.n_ctx`
    /// （**这次加载真正用的窗口**）。加载后 `n_ctx` 可能比上限小，和 LM Studio
    /// 一样要优先用实值。只认 `owned_by: llamacpp` 或带 `status` 对象的条目，
    /// 避免把普通云端 OpenAI 的模型清单误当成本地窗口。
    async fn llamacpp_window(
        &self,
        cfg: &LlmConfig,
        root: &str,
        t: Duration,
    ) -> Option<WindowInfo> {
        let mut rb = self.http.get(format!("{root}/v1/models")).timeout(t);
        if let Some(k) = &cfg.api_key {
            rb = rb.bearer_auth(k);
        }
        let v: serde_json::Value = rb.send().await.ok()?.json().await.ok()?;
        let arr = v["data"].as_array()?;
        let hit = arr
            .iter()
            .find(|m| m["id"].as_str() == Some(cfg.model.as_str()))?;
        if hit["owned_by"].as_str() != Some("llamacpp") && hit["status"].is_null() {
            return None;
        }

        if let Some(n) = hit["meta"]["n_ctx"].as_u64().filter(|n| *n >= 1024) {
            return Some(WindowInfo {
                tokens: n as u32,
                source: "llama.cpp · 已加载 n_ctx".into(),
                probed: true,
            });
        }
        let n = hit["context_length"].as_u64().filter(|n| *n >= 1024)?;
        Some(WindowInfo {
            tokens: n as u32,
            source: "llama.cpp · 模型上限".into(),
            probed: true,
        })
    }

    /// LM Studio 原生接口：`GET /api/v0/models`。
    ///
    /// 每一项带 `loaded_context_length`（**这次加载真正用的窗口**）和
    /// `max_context_length`（模型能力上限）。两者可以差很远 —— LM Studio 允许
    /// 加载时把窗口调小，这时拿上限当实值就会撞 400。
    async fn lmstudio_window(
        &self,
        cfg: &LlmConfig,
        root: &str,
        t: Duration,
    ) -> Option<WindowInfo> {
        let mut rb = self.http.get(format!("{root}/api/v0/models")).timeout(t);
        if let Some(k) = &cfg.api_key {
            rb = rb.bearer_auth(k);
        }
        let v: serde_json::Value = rb.send().await.ok()?.json().await.ok()?;
        let arr = v["data"].as_array()?;
        // 名字能对上就用它；对不上（占位名 local-model）才退"当前已加载的那个"；
        // 再对不上就放弃 —— 拿别的模型的窗口当自己的，比不知道更坏。
        let hit = arr
            .iter()
            .find(|m| m["id"].as_str() == Some(cfg.model.as_str()))
            .or_else(|| arr.iter().find(|m| m["state"].as_str() == Some("loaded")))?;

        if let Some(n) = hit["loaded_context_length"].as_u64().filter(|n| *n >= 1024) {
            return Some(WindowInfo {
                tokens: n as u32,
                source: "LM Studio · 已加载窗口".into(),
                probed: true,
            });
        }
        let n = hit["max_context_length"].as_u64().filter(|n| *n >= 1024)?;
        Some(WindowInfo {
            tokens: n as u32,
            source: "LM Studio · 模型上限".into(),
            probed: true,
        })
    }

    /// ollama 原生接口：`POST /api/show`。
    ///
    /// 窗口在 `model_info` 里，键名带架构前缀（`llama.context_length`、
    /// `qwen2.context_length`…），只能按后缀找。人显式设过 `num_ctx` 时
    /// 那个才是真正生效的值，优先。
    async fn ollama_window(&self, cfg: &LlmConfig, root: &str, t: Duration) -> Option<WindowInfo> {
        // 占位名问不出东西，ollama 只会回 404
        if cfg.model.trim().is_empty() || cfg.model == DEFAULT_MODEL {
            return None;
        }
        let mut rb = self
            .http
            .post(format!("{root}/api/show"))
            .timeout(t)
            .json(&json!({ "model": cfg.model }));
        if let Some(k) = &cfg.api_key {
            rb = rb.bearer_auth(k);
        }
        let v: serde_json::Value = rb.send().await.ok()?.json().await.ok()?;

        if let Some(params) = v["parameters"].as_str() {
            for line in params.lines() {
                let Some(rest) = line.trim().strip_prefix("num_ctx") else {
                    continue;
                };
                if let Ok(n) = rest.trim().parse::<u32>() {
                    if n >= 1024 {
                        return Some(WindowInfo {
                            tokens: n,
                            source: "ollama · num_ctx".into(),
                            probed: true,
                        });
                    }
                }
            }
        }

        let map = v["model_info"].as_object()?;
        let (k, n) = map.iter().find(|(k, n)| {
            k.ends_with(".context_length") && n.as_u64().is_some_and(|n| n >= 1024)
        })?;
        Some(WindowInfo {
            tokens: n.as_u64()? as u32,
            source: format!("ollama · {k}"),
            probed: true,
        })
    }

    fn store_probe(&self, cfg: &LlmConfig, info: &WindowInfo) {
        let entry = Some((probe_key(cfg), info.clone()));
        match self.probed.write() {
            Ok(mut g) => *g = entry,
            Err(p) => *p.into_inner() = entry,
        }
    }

    /// 缓存里那条还认不认（端点 / 模型 / 协议任一变了就不认）。
    pub fn cached_window(&self) -> Option<WindowInfo> {
        let cfg = self.config();
        let g = match self.probed.read() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        match g.as_ref() {
            Some((k, info)) if *k == probe_key(&cfg) => Some(info.clone()),
            _ => None,
        }
    }

    /// 现在该按多大窗口算。**同步** —— 执行器每轮问一次，不许它等网络。
    ///
    /// 顺序：手填 > 上次探测到的 > 默认值。
    pub fn window_state(&self) -> WindowInfo {
        let cfg = self.config();
        if cfg.context_window >= 1024 {
            return WindowInfo::manual(cfg.context_window);
        }
        self.cached_window().unwrap_or_else(WindowInfo::fallback)
    }
}

// Reserve a namespace for encoded names. Legal native names such as fs_read stay
// distinct from fs.read, and history uses the same wire name even if tools change.
fn openai_wire_name(name: &str) -> String {
    let legal = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    if !name.is_empty() && name.len() <= 64 && !name.starts_with("tbx_") && name.bytes().all(legal) {
        return name.to_owned();
    }
    let readable: String = name.bytes().take(40).map(|b| if legal(b) { b as char } else { '_' }).collect();
    let tag = name.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3));
    format!("tbx_{readable}_{tag:016x}")
}

/// 把模型回喊的工具名还原成内部名。
///
/// 协议里工具名带点号时要编码成 `tbx_web_search_<tag>`，但 **system prompt 里
/// 始终写成 `web.search`**。多数模型会照着 tools 声明回协议名，但便宜/免费模型
/// （Nemotron 等）会照 system prompt 直接喊 `web.search`。以前这里只认协议名，
/// 一喊内部名就 `BadJson` 把整轮干掉 —— 其实是同一个工具，不该失败。
///
/// 三种名字分别处理：
///  1. 协议名 `tbx_xxx` 且在本轮声明里 → 反查内部名；
///  2. **本轮声明过的工具其内部名**（`web.search`、`get_time` …）→ 认，原样放行；
///  3. 一个 `tbx_` 开头、却不在本轮声明里的名字 → 拒绝：这是历史消息里残留的
///     协议别名，模型照抄回来会绕过本轮的工具裁剪（llm_http 的边界测试守这条）。
///  4. 其它没见过的普通名字 → 放行给执行层的「可用工具清单」回执去纠正，
///     而不是当成 JSON 错误把整轮打掉（runtime/llm.rs 已有这条柔顺路径）。
fn resolve_offered_tool_name(
    name: &str,
    offered: &HashMap<String, &String>,
) -> Result<String, String> {
    if let Some(internal) = offered.get(name) {
        return Ok((*internal).clone());
    }
    // 内部名：本轮 offer 里「原名」就叫这个 → 合法（模型照 system prompt 喊的）
    if offered.values().any(|internal| internal.as_str() == name) {
        return Ok(name.to_string());
    }
    // 协议别名但不认识：历史残留，必须挡住
    if name.starts_with("tbx_") {
        return Err(format!("模型请求未在本次声明的工具：{}", name));
    }
    Ok(name.to_string())
}

impl LlmClient {
    /// OpenAI 兼容协议的对话请求（LM Studio / ollama / OpenAI / DeepSeek 都是它）。
    async fn openai_chat(&self, cfg: &LlmConfig, req: &ChatRequest) -> Result<ChatOut, LlmError> {
        let mut offered = std::collections::HashMap::new();
        for t in &req.tools {
            if offered.insert(openai_wire_name(&t.name), &t.name).is_some() {
                return Err(LlmError::BadJson("工具声明含重复协议名称".into()));
            }
        }
        let mut messages: Vec<serde_json::Value> = Vec::with_capacity(req.messages.len() + 1);
        if !req.system.trim().is_empty() {
            messages.push(json!({"role": "system", "content": req.system}));
        }
        for m in &req.messages {
            let mut v = json!({"role": m.role});
            // assistant 只要工具调用、不要文本时，协议要求 content 是 null 而不是 ""
            if m.content.is_empty() && m.tool_calls.is_some() {
                v["content"] = serde_json::Value::Null;
            } else {
                v["content"] = json!(m.content);
            }
            if let Some(calls) = &m.tool_calls {
                v["tool_calls"] = json!(calls
                    .iter()
                    .map(|c| json!({
                        "id": c.id,
                        "type": "function",
                        "function": {"name": openai_wire_name(&c.name), "arguments": c.arguments},
                    }))
                    .collect::<Vec<_>>());
            }
            if let Some(id) = &m.tool_call_id {
                v["tool_call_id"] = json!(id);
            }
            messages.push(v);
        }

        let mut body = json!({
            "model": cfg.model,
            "messages": messages,
            "temperature": cfg.temperature,
            "stream": false,
        });
        // 声明了工具就不发 response_format —— 两个一起发，多数实现会 400。
        // 这不是我们的取舍，是协议的限制。
        if !req.tools.is_empty() {
            body["tools"] = json!(req
                .tools
                .iter()
                .map(|t| json!({
                    "type": "function",
                    "function": {
                        "name": openai_wire_name(&t.name),
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                }))
                .collect::<Vec<_>>());
            // `required` 是 OpenAI 兼容端都认的值；不能传具体函数名，
            // LM Studio 对 `{"type":"function","function":{"name":...}}` 会 400。
            if let Some(choice) = &req.tool_choice {
                body["tool_choice"] = json!(choice);
            }
        } else if req.json {
            // 不再发 `json_object`：LM Studio 新版明确拒它（只认 json_schema / text）。
            // 这里用一个**宽松的 object schema** —— 只约束"必须是一个 JSON 对象"，
            // 不规定字段。各调用方的形状差别太大（拆解图 / 验收评分 / 整理裁决 /
            // 经验提炼），统一约定具体字段会把其中一个调用方逼死；而宽松约束
            // 已经足够挡掉"输出一段散文""套代码围栏"这类最常见的失败。
            body["response_format"] = json_response_format();
        }
        if let Some(n) = req.max_tokens {
            body["max_tokens"] = json!(n);
        }

        let url = cfg.endpoint();
        // 有些端点不认 `response_format`（历史上 LM Studio 就拒过 json_object，
        // 只认 json_schema / text），直接 400。JSON 本来就是 prompt 里要的，
        // 所以这种 400 不该让整轮失败：去掉这个字段再发一次即可。
        // 只在**明确的 response_format 400**上退，别的 400 照原样报出去 ——
        // 不然会把"模型名写错"这类错误也吞成一次无意义的重复请求。
        let mut downgraded = false;
        loop {
            let mut rb = self.http.post(&url).timeout(cfg.timeout).json(&body);
            if let Some(k) = &cfg.api_key {
                rb = rb.bearer_auth(k);
            }

            let resp = rb
                .send()
                .await
                .map_err(|e| LlmError::Transport(format!("{}（{}）", describe_err(&e), url)))?;

            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| LlmError::Transport(describe_err(&e)))?;
            if !status.is_success() {
                let rejects_fmt = status.as_u16() == 400
                    && !downgraded
                    && body.get("response_format").is_some()
                    && raw.contains("response_format");
                if rejects_fmt {
                    tracing::warn!(
                        "端点不接受 response_format（{}），退回纯文本 JSON 模式重发",
                        truncate(&raw, 120)
                    );
                    if let Some(obj) = body.as_object_mut() {
                        obj.remove("response_format");
                    }
                    downgraded = true;
                    continue;
                }
                return Err(LlmError::Api {
                    status: status.as_u16(),
                    body: truncate(&raw, 500),
                });
            }

            let mut out = parse_response(&raw)?;
            for c in &mut out.tool_calls {
                c.name = resolve_offered_tool_name(&c.name, &offered)
                    .map_err(LlmError::BadJson)?;
            }
            return Ok(out);
        }
    }

    /// Anthropic 原生协议（Claude）。
    ///
    /// 三个绕不开的差异，套 OpenAI 的壳会直接 400：
    ///  1. `system` 是**顶层字段**，不能放进 messages；
    ///  2. `max_tokens` **必填**，没有默认值；
    ///  3. 工具结果是 user 消息里的 `tool_result` 块，且同一次往返的多个结果
    ///     要合并进**同一条** user 消息 —— 否则角色不交替，接口报
    ///     "roles must alternate"。
    async fn anthropic_chat(
        &self,
        cfg: &LlmConfig,
        req: &ChatRequest,
    ) -> Result<ChatOut, LlmError> {
        let messages = anthropic_messages(&req.messages);
        let mut body = json!({
            "model": cfg.model,
            // 不填会让接口直接报 400。4000 够写一份交付，也比默认值省心
            "max_tokens": req.max_tokens.unwrap_or(4096),
            "temperature": cfg.temperature,
            "messages": messages,
        });
        if !req.system.trim().is_empty() {
            body["system"] = json!(req.system);
        }
        if !req.tools.is_empty() {
            body["tools"] = json!(req
                .tools
                .iter()
                .map(|t| json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                }))
                .collect::<Vec<_>>());
        }

        let url = cfg.endpoint();
        let mut rb = self
            .http
            .post(&url)
            .timeout(cfg.timeout)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
        if let Some(k) = &cfg.api_key {
            rb = rb.header("x-api-key", k);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| LlmError::Transport(format!("{}（{}）", describe_err(&e), url)))?;
        let status = resp.status();
        let raw = resp
            .text()
            .await
            .map_err(|e| LlmError::Transport(describe_err(&e)))?;
        if !status.is_success() {
            return Err(LlmError::Api {
                status: status.as_u16(),
                body: truncate(&raw, 500),
            });
        }
        parse_anthropic_response(&raw)
    }

    /// Gemini 原生协议（`generateContent`）。
    ///
    /// 和另外两家最不一样的三点：
    ///  1. 模型名在 URL 路径里，body 里没有 `model`；
    ///  2. 角色只有 `user` / `model`，工具结果是 user 的 `functionResponse`；
    ///  3. 工具调用没有 OpenAI 那种 `id`，回灌时要按**函数名**对上号。
    async fn gemini_chat(&self, cfg: &LlmConfig, req: &ChatRequest) -> Result<ChatOut, LlmError> {
        let contents = gemini_contents(&req.messages);
        let mut gen = json!({"temperature": cfg.temperature});
        if let Some(n) = req.max_tokens {
            gen["maxOutputTokens"] = json!(n);
        }
        if req.json && req.tools.is_empty() {
            // 有工具时不能同时要求 JSON：Gemini 会让工具调用和 responseMimeType 打架。
            gen["responseMimeType"] = json!("application/json");
        }
        let mut body = json!({
            "contents": contents,
            "generationConfig": gen,
        });
        if !req.system.trim().is_empty() {
            body["systemInstruction"] = json!({"parts": [{"text": req.system}]});
        }
        if !req.tools.is_empty() {
            body["tools"] = json!([{
                "functionDeclarations": req.tools.iter().map(|t| json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                })).collect::<Vec<_>>()
            }]);
        }

        let url = cfg.endpoint();
        let mut rb = self.http.post(&url).timeout(cfg.timeout).json(&body);
        if let Some(k) = &cfg.api_key {
            rb = rb.header("x-goog-api-key", k);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| LlmError::Transport(format!("{}（{}）", describe_err(&e), url)))?;
        let status = resp.status();
        let raw = resp
            .text()
            .await
            .map_err(|e| LlmError::Transport(describe_err(&e)))?;
        if !status.is_success() {
            return Err(LlmError::Api {
                status: status.as_u16(),
                body: truncate(&raw, 500),
            });
        }
        parse_gemini_response(&raw)
    }
}

impl ChatBackend for LlmClient {
    fn label(&self) -> String {
        self.config().describe()
    }

    fn profile(&self) -> ModelProfile {
        let cfg = self.config();
        ModelProfile::for_model(&cfg.model, cfg.protocol)
    }

    /// 每轮都重新读：设置里换了端点/模型，下一次请求就按新的窗口判断折不折叠，
    /// 不需要重启进程。这个数来自探测（见 [`LlmClient::detect_window`]），
    /// 不是让人手填的 —— 手填只在探测不到时才是必要的。
    fn context_window(&self) -> usize {
        self.window_state().effective_tokens()
    }

    fn complete<'a>(&'a self, req: &'a ChatRequest) -> BoxFuture<'a, Result<ChatOut, LlmError>> {
        Box::pin(async move {
            // 每次调用都重新读配置：设置里换了端点/模型，下一次请求就该走新的。
            let cfg = self.config();
            let mut active = self.dispatch(&cfg, req).await;

            let should_failover = match &active {
                Err(e) => e.failoverable(),
                Ok(_) => false,
            };
            if should_failover {
                let fallbacks = self.fallback_configs(&cfg);
                for fb in fallbacks {
                    let last = match active {
                        Err(e) => e,
                        Ok(_) => break,
                    };
                    tracing::warn!(
                        "主端点故障（{}），旁路到备用配置：{}",
                        last,
                        fb.describe()
                    );
                    let next = self.dispatch(&fb, req).await;
                    let next_ok = next.is_ok();
                    let next_err = next.as_ref().err().map(|e| e.to_string());
                    self.record_fallback(&cfg, &fb, next_ok, next_err);
                    if next_ok {
                        active = next;
                        break;
                    }
                    active = next;
                }
            }

            // 小模型（尤其是推理模型）偶尔把整段预算烧在思考里，正文为空就停。
            // 这不是请求错，重发一次常常就有正文了，所以只对「说人话」的请求重试；
            // JSON 任务不重试 —— 分解器/意图层自己有空返回的兜底和翻倍预算逻辑，
            // 在这里再发一次只会让它们多等一轮。
            if !req.json {
                if let Err(LlmError::Empty(detail)) = &active {
                    tracing::warn!("模型返回空正文，自动重试一次：{detail}");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    let cfg = self.config();
                    let retried = self.dispatch(&cfg, req).await;
                    if let Ok(o) = &retried {
                        self.last_prompt.store(o.tokens_in, Ordering::Relaxed);
                    }
                    return retried;
                }
            }
            if let Ok(o) = &active {
                self.last_prompt.store(o.tokens_in, Ordering::Relaxed);
            }
            active
        })
    }

    fn cost_usd(&self, out: &ChatOut) -> f64 {
        out.cost_usd(&self.config())
    }
}

impl LlmClient {
    fn fallback_configs(&self, current: &LlmConfig) -> Vec<LlmConfig> {
        match self.fallbacks.read() {
            Ok(g) => g
                .iter()
                .filter(|f| f.identity() != current.identity())
                .cloned()
                .collect(),
            Err(poisoned) => poisoned
                .into_inner()
                .iter()
                .filter(|f| f.identity() != current.identity())
                .cloned()
                .collect(),
        }
    }

    async fn dispatch(&self, cfg: &LlmConfig, req: &ChatRequest) -> Result<ChatOut, LlmError> {
        match cfg.protocol {
            Protocol::OpenAi => self.openai_chat(cfg, req).await,
            Protocol::Anthropic => self.anthropic_chat(cfg, req).await,
            Protocol::Gemini => self.gemini_chat(cfg, req).await,
        }
    }
}

/* ================================================================== *
 * Anthropic 消息编排
 * ================================================================== */

/// 把内部的线性消息表转成 Anthropic 的 `messages` 数组。
///
/// 关键在**合并**：连续多条 `role=tool` 的结果必须塞进同一条 user 消息的
/// `content` 数组里。发成多条 user 消息会被判"角色不交替"而整轮失败 ——
/// 而工具并行调用的场景（一次问三个工具）恰好必出连续 tool 消息。
fn anthropic_messages(msgs: &[ChatMessage]) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = Vec::with_capacity(msgs.len());
    for m in msgs {
        // 工具结果：并进上一条 user 消息（如果上一条正好是 tool_result 容器）
        if let Some(id) = &m.tool_call_id {
            let block = json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": m.content,
            });
            let merged = match out.last_mut() {
                Some(last)
                    if last["role"] == "user"
                        && last["content"]
                            .as_array()
                            .map(|a| {
                                a.first()
                                    .map(|b| b["type"] == "tool_result")
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false) =>
                {
                    last["content"].as_array_mut().unwrap().push(block.clone());
                    true
                }
                _ => false,
            };
            if !merged {
                out.push(json!({
                    "role": "user",
                    "content": [block],
                }));
            }
            continue;
        }

        if m.role == "assistant" {
            let mut blocks: Vec<serde_json::Value> = Vec::new();
            if !m.content.trim().is_empty() {
                blocks.push(json!({"type": "text", "text": m.content}));
            }
            for c in m.tool_calls.iter().flatten() {
                // arguments 在我们的结构里是**字符串**（为了能原样回灌给模型看
                // "你的参数不是 JSON"），但 Anthropic 要的是对象。解析不出来就给 {}，
                // 让模型自己从工具报错里学 —— 这比在这里替它猜参数安全。
                let input: serde_json::Value =
                    serde_json::from_str(&c.arguments).unwrap_or_else(|_| json!({}));
                blocks.push(json!({
                    "type": "tool_use",
                    "id": c.id,
                    "name": c.name,
                    "input": input,
                }));
            }
            if blocks.is_empty() {
                blocks.push(json!({"type": "text", "text": "…"}));
            }
            out.push(json!({"role": "assistant", "content": blocks}));
        } else {
            out.push(json!({
                "role": "user",
                "content": [{"type": "text", "text": m.content}],
            }));
        }
    }
    out
}

/// Anthropic 的响应解析：`content` 是块数组，工具调用是 `tool_use` 块，
/// 用量字段叫 `input_tokens` / `output_tokens`（和 OpenAI 的同名字段语义一致）。
fn parse_anthropic_response(raw: &str) -> Result<ChatOut, LlmError> {
    let v: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| LlmError::BadJson(format!("{e}：{}", truncate(raw, 200))))?;

    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for block in v["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => {
                if let Some(t) = block["text"].as_str() {
                    text.push_str(t);
                }
            }
            Some("tool_use") => {
                let Some(name) = block["name"].as_str().map(str::trim) else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                tool_calls.push(ToolCallReq {
                    id: block["id"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(short_rand),
                    name: name.to_string(),
                    // 对象转回字符串，保持和 OpenAI 路径一致的下游契约
                    arguments: block["input"].to_string(),
                });
            }
            _ => {}
        }
    }

    if text.trim().is_empty() && tool_calls.is_empty() {
        let stop = v["stop_reason"].as_str().unwrap_or("未上报");
        return Err(LlmError::Empty(format!(
            "（stop_reason={stop}，正文 0 字）"
        )));
    }

    let num = |k: &str| -> u64 { v["usage"][k].as_u64().unwrap_or(0) };
    Ok(ChatOut {
        text,
        tokens_in: num("input_tokens"),
        tokens_out: num("output_tokens"),
        // Anthropic 把缓存命中拆成单独字段；没有就是没上报，不能用 0 冒充
        cache_hit_tokens: v["usage"]["cache_read_input_tokens"].as_u64(),
        tool_calls,
        reasoning: v["content"]
            .as_array()
            .and_then(|parts| {
                let joined = parts
                    .iter()
                    .filter(|p| p["type"].as_str() == Some("thinking"))
                    .filter_map(|p| p["thinking"].as_str())
                    .collect::<Vec<_>>()
                    .join("");
                if joined.is_empty() { None } else { Some(joined) }
            })
            .unwrap_or_default(),
    })
}

/// 把内部消息表转成 Gemini 的 `contents`。
///
/// 工具结果必须带**函数名**而不是调用 id；这里从刚才的 assistant 消息里
/// 反查 id→name。连续多条工具结果并进同一条 user 内容，否则 Gemini 会把
/// 它们当成多轮用户发言，上下文语义就乱了。
fn gemini_contents(msgs: &[ChatMessage]) -> Vec<serde_json::Value> {
    use std::collections::HashMap;
    let mut names: HashMap<&str, &str> = HashMap::new();
    for m in msgs {
        for c in m.tool_calls.iter().flatten() {
            names.insert(c.id.as_str(), c.name.as_str());
        }
    }

    let mut out: Vec<serde_json::Value> = Vec::with_capacity(msgs.len());
    for m in msgs {
        if let Some(id) = &m.tool_call_id {
            let name = names.get(id.as_str()).copied().unwrap_or("tool");
            // `response` 必须是对象。把文本塞进 result 字段，模型拿到的是
            // 一段可读结果，而不是被强行猜成某种结构的 JSON。
            let part = json!({
                "functionResponse": {
                    "name": name,
                    "response": {"result": m.content},
                }
            });
            let merged = match out.last_mut() {
                Some(last)
                    if last["role"] == "user"
                        && last["parts"]
                            .as_array()
                            .map(|a| {
                                a.first()
                                    .map(|b| b.get("functionResponse").is_some())
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false) =>
                {
                    last["parts"].as_array_mut().unwrap().push(part.clone());
                    true
                }
                _ => false,
            };
            if !merged {
                out.push(json!({"role": "user", "parts": [part]}));
            }
            continue;
        }

        if m.role == "assistant" {
            let mut parts: Vec<serde_json::Value> = Vec::new();
            if !m.content.trim().is_empty() {
                parts.push(json!({"text": m.content}));
            }
            for c in m.tool_calls.iter().flatten() {
                let args: serde_json::Value =
                    serde_json::from_str(&c.arguments).unwrap_or_else(|_| json!({}));
                parts.push(json!({"functionCall": {"name": c.name, "args": args}}));
            }
            if parts.is_empty() {
                parts.push(json!({"text": "…"}));
            }
            out.push(json!({"role": "model", "parts": parts}));
        } else {
            out.push(json!({"role": "user", "parts": [{"text": m.content}]}));
        }
    }
    out
}

/// Gemini 的响应解析：候选在 `candidates[0].content.parts`，
/// 工具调用是 `functionCall` 块，用量在 `usageMetadata`。
fn parse_gemini_response(raw: &str) -> Result<ChatOut, LlmError> {
    let v: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| LlmError::BadJson(format!("{e}：{}", truncate(raw, 200))))?;

    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for part in v["candidates"][0]["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(t) = part["text"].as_str() {
            text.push_str(t);
        }
        if let Some(call) = part.get("functionCall") {
            let Some(name) = call["name"].as_str().map(str::trim) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            tool_calls.push(ToolCallReq {
                // Gemini 不保证给调用 id；给了就用，没给就造一个，
                // 下游只靠它把结果配对回去。
                id: call["id"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(short_rand),
                name: name.to_string(),
                arguments: call["args"].to_string(),
            });
        }
    }

    if text.trim().is_empty() && tool_calls.is_empty() {
        // 被安全策略拦下时 candidates 里可能只有 finishReason，没有 parts。
        let reason = v["candidates"][0]["finishReason"]
            .as_str()
            .unwrap_or("无内容");
        return Err(LlmError::BadJson(format!(
            "Gemini 返回空内容（finishReason={reason}）"
        )));
    }

    let num = |k: &str| -> u64 { v["usageMetadata"][k].as_u64().unwrap_or(0) };
    Ok(ChatOut {
        text,
        tokens_in: num("promptTokenCount"),
        tokens_out: num("candidatesTokenCount"),
        cache_hit_tokens: v["usageMetadata"]["cachedContentTokenCount"].as_u64(),
        tool_calls,
        reasoning: String::new(),
    })
}

/// 响应解析。手写容错，因为兼容层之间的差异全在这里：
/// 有的把 content 给成字符串，有的给成 parts 数组；有的用量字段叫 prompt_tokens，
/// 有的叫 input_tokens。硬结构体遇到差异就直接反序列化失败，
/// 而失败信息只会说"missing field"，排查时完全看不出是哪家实现的怪癖。
fn parse_response(raw: &str) -> Result<ChatOut, LlmError> {
    let v: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| LlmError::BadJson(format!("{e}：{}", truncate(raw, 200))))?;

    let msg = &v["choices"][0]["message"];

    let text = match &msg["content"] {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    };

    // 推理通道各家字段不同：DeepSeek 用 reasoning_content，Anthropic 兼容层
    // 用 thinking（可能是字符串或 [{text}] 数组）。正文为空时以前只数个字数
    // 就把这段丢掉，用户等待期完全看不到模型在干什么；现在统一收进 ChatOut。
    let reasoning = {
        let plain = msg["reasoning_content"].as_str().map(str::to_string);
        plain.or_else(|| match &msg["thinking"] {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Array(parts) => {
                let joined = parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("");
                if joined.is_empty() { None } else { Some(joined) }
            }
            _ => None,
        }).unwrap_or_default()
    };

    let tool_calls = msg["tool_calls"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let name = c["function"]["name"].as_str()?.trim();
                    if name.is_empty() {
                        return None;
                    }
                    // arguments 通常是 JSON 字符串，但有的实现直接给对象。
                    // 这里统一成字符串：执行器要能原样回给模型看"你的参数不是 JSON"
                    let arguments = match &c["function"]["arguments"] {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Null => "{}".to_string(),
                        other => other.to_string(),
                    };
                    Some(ToolCallReq {
                        id: c["id"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("call_{}", short_rand())),
                        name: name.to_string(),
                        arguments,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    // 只有工具调用、没有文本，是合法的"我想动手" —— 不能当空回复报错
    if text.trim().is_empty() && tool_calls.is_empty() {
        let choice = &v["choices"][0];
        let finish = choice["finish_reason"].as_str().unwrap_or("未上报");
        let completion = v["usage"]["completion_tokens"]
            .as_u64()
            .or_else(|| v["usage"]["output_tokens"].as_u64())
            .unwrap_or(0);
        // 这段文字会被原样贴进聊天，所以只说人话，不把 raw JSON 丢给用户；
        // raw 打到日志里，排查时照样看得到。
        tracing::warn!("模型返回空正文：finish_reason={finish} completion_tokens={completion} raw={}", truncate(raw, 400));
        return Err(LlmError::Empty(format!(
            "（finish_reason={finish}，正文 0 字，思考 {} 字）",
            reasoning.chars().count()
        )));
    }

    let num = |k: &str| -> u64 {
        v["usage"][k]
            .as_u64()
            .or_else(|| v["usage"][k].as_f64().map(|f| f as u64))
            .unwrap_or(0)
    };
    let tokens_in = num("prompt_tokens").max(num("input_tokens"));
    let tokens_out = num("completion_tokens").max(num("output_tokens"));
    // 各家兼容层的缓存字段名不统一：
    //   OpenAI: usage.prompt_tokens_details.cached_tokens
    //   DeepSeek: usage.prompt_cache_hit_tokens
    //   Anthropic: usage.cache_read_input_tokens
    let cache_hit_tokens = v["usage"]["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| v["usage"]["prompt_cache_hit_tokens"].as_u64())
        .or_else(|| v["usage"]["cache_read_input_tokens"].as_u64());

    Ok(ChatOut {
        text,
        tokens_in,
        tokens_out,
        cache_hit_tokens,
        tool_calls,
        reasoning,
    })
}

/// 有些实现不给 tool_call 的 id。协议要求它非空且唯一（回灌结果靠它配对），
/// 所以缺了就补一个本地唯一值 —— 用计数器而不是随机数，避免同毫秒撞车。
fn short_rand() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
            ^ (N.fetch_add(1, Ordering::Relaxed) << 20)
    )
}

/// 从模型输出里抠出 JSON。
///
/// 模型很爱加三件事：代码围栏、前言（"好的，以下是结果："）、后记（"如需调整请告知"）。
/// 这三样都会让 `serde_json::from_str` 直接失败，而失败原因永远指向第 1 个字符 ——
/// 看不出真正的问题是"前面多了 6 个汉字"。
pub fn extract_json(raw: &str) -> Option<String> {
    let s = raw.trim();

    // 1) 优先代码围栏内的内容
    if let Some(i) = s.find("```") {
        let after = &s[i + 3..];
        let after = after.strip_prefix("json").unwrap_or(after);
        if let Some(end) = after.find("```") {
            let inner = after[..end].trim();
            if inner.starts_with('{') || inner.starts_with('[') {
                return Some(inner.to_string());
            }
        }
    }

    // 2) 退而求其次：第一个 { 到最后一个 }
    let a = s.find('{')?;
    let b = s.rfind('}')?;
    if b > a {
        Some(s[a..=b].to_string())
    } else {
        None
    }
}

/// JSON 模式用的 `response_format`。
///
/// 用 `json_schema`（宽松 object）而不是 `json_object`：
/// - LM Studio 新版直接拒 `json_object`（400：只认 json_schema / text）；
/// - 宽松 object schema 同样能挡掉散文与代码围栏，且不会逼死某个调用方的字段形状。
///
/// 真正的结构约束靠 prompt（每个调用方都写了），这里是**第二道保险**。
fn json_response_format() -> serde_json::Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "harness_object",
            "schema": {"type": "object"}
        }
    })
}

fn truncate(s: &str, n: usize) -> String {
    let t: String = s.chars().take(n).collect();
    if s.chars().count() > n {
        format!("{t}…")
    } else {
        t
    }
}

/// 把 `reqwest::Error` 的整条 source 链摊开。
///
/// reqwest 的 Display 只给 "error sending request for url (...)" —— 这句话
/// 对排障毫无用处：它既可能是"服务没起"，也可能是"防火墙拦了""证书不对"。
/// 真正的答案在 source 链里（`Connection refused (os error 10061)`）。
/// 不摊开它，用户就只能靠猜。
fn describe_err(e: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(s) = cur {
        out.push_str("：");
        out.push_str(&s.to_string());
        cur = s.source();
    }
    out
}

/* ================================================================== *
 * 测试用后端
 * ================================================================== */

/// 按脚本返回预设文本。第 k 次调用返回第 k 条，用完重复最后一条。
///
/// 有了它，「坏 JSON 会重试」「重试次数用尽要报 BadSchema」这类逻辑
/// 才是可测的 —— 否则只能靠手动连一个真模型、再想办法让它输出坏 JSON。
pub struct ScriptedBackend {
    name: String,
    replies: Vec<String>,
    calls: std::sync::Mutex<usize>,
}

impl ScriptedBackend {
    pub fn new(replies: Vec<String>) -> Self {
        ScriptedBackend {
            name: "scripted".into(),
            replies,
            calls: std::sync::Mutex::new(0),
        }
    }

    pub fn call_count(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl ChatBackend for ScriptedBackend {
    fn label(&self) -> String {
        self.name.clone()
    }

    fn complete<'a>(&'a self, _req: &'a ChatRequest) -> BoxFuture<'a, Result<ChatOut, LlmError>> {
        Box::pin(async move {
            let mut n = self.calls.lock().unwrap();
            let idx = (*n).min(self.replies.len().saturating_sub(1));
            *n += 1;
            Ok(ChatOut {
                text: self.replies[idx].clone(),
                tokens_in: 100,
                tokens_out: 50,
                cache_hit_tokens: None,
                tool_calls: Vec::new(),
                reasoning: String::new(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_without_tools_is_read_as_no_function_calling() {
        // 真机上 llama.cpp + gemma-3n 的模板就是这一份：没有 tools 变量，
        // 于是 tools 参数被静默丢掉，模型只会写 Python 代码。
        let gemma = "<start_of_turn>user\n{{ messages[0]['content'] }}<end_of_turn>\n<start_of_turn>model\n";
        assert!(!template_has_tools(gemma));
        // 带工具段的模板（hermes / qwen 风格）必须认出来，不然会把好端端的
        // 本地模型判成"不会用工具"，等于白关一条路。
        assert!(template_has_tools(
            "{% if tools %}<tools>{% for t in tools %}{{ t.function.name }}{% endfor %}</tools>{% endif %}"
        ));
        assert!(template_has_tools("{% for c in message.tool_calls %}<tool_call>{{ c }}</tool_call>{% endfor %}"));
        // 三态里的"不知道"不能被当成"不支持"
        let unknown = ToolSupport {
            supported: None,
            source: "端点没报对话模板，无法判断".into(),
        };
        assert!(!unknown.known_unsupported());
        assert!(ToolSupport {
            supported: Some(false),
            source: String::new(),
        }
        .known_unsupported());
    }

    #[test]
    fn free_models_may_echo_internal_tool_names() {
        // 免费模型照 system prompt 喊内部名 web.search，而不是 tools 声明里的
        // tbx_web_search_<tag>。这是同一个工具，必须还原，不能整轮 BadJson。
        let internal = "web.search".to_string();
        let wire = openai_wire_name(&internal);
        let mut offered = HashMap::new();
        offered.insert(wire.clone(), &internal);

        assert_eq!(resolve_offered_tool_name(&wire, &offered).unwrap(), internal);
        assert_eq!(
            resolve_offered_tool_name("web.search", &offered).unwrap(),
            internal
        );
        // 没声明过的普通名字原样放行：执行层会回「没有这个工具，可用的是…」，
        // 比协议层直接把整轮判成 JSON 错误温和得多。
        assert_eq!(
            resolve_offered_tool_name("web.image", &offered).unwrap(),
            "web.image"
        );
        // 但历史残留的协议别名必须挡住：它不在本轮声明里，放行会绕过工具裁剪
        assert!(resolve_offered_tool_name("tbx_fs_read_0c64ab6d43144144", &offered).is_err());
        // 本来就是合法协议名（fs_read 这种没有点号的）不需要编码
        let plain = "get_time".to_string();
        assert_eq!(openai_wire_name(&plain), plain);
    }

    #[test]
    fn failover_only_takes_endpoint_faults_to_other_profiles() {
        assert!(LlmError::Transport("refused".into()).failoverable());
        assert!(LlmError::Api { status: 429, body: "".into() }.failoverable());
        assert!(LlmError::Api { status: 503, body: "".into() }.failoverable());
        assert!(!LlmError::Api { status: 401, body: "".into() }.failoverable());
        assert!(!LlmError::Api { status: 404, body: "".into() }.failoverable());
        assert!(!LlmError::Empty("thinking".into()).failoverable());
        assert!(!LlmError::BadJson("broken".into()).failoverable());
    }

    #[test]
    fn fallback_list_excludes_primary_identity() {
        let primary = LlmConfig::local("gpt-4o-mini");
        let other = LlmConfig::local("qwen-4-9b");
        let same = LlmConfig::local("gpt-4o-mini");
        let client = LlmClient::new(primary.clone()).expect("client");
        client.set_fallbacks(vec![same, other.clone()]);
        let remaining = client.fallback_configs(&primary);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].identity(), other.identity());
    }

    #[test]
    fn gemini_endpoint_puts_model_in_the_path() {
        let mut cfg = LlmConfig::local("gemini-2.0-flash");
        cfg.protocol = Protocol::Gemini;
        cfg.base_url = "https://generativelanguage.googleapis.com/v1beta".into();
        assert_eq!(
            cfg.endpoint(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.0-flash:generateContent"
        );

        cfg.base_url = "https://generativelanguage.googleapis.com/v1beta/models".into();
        cfg.model = "models/gemini-2.0-flash".into();
        assert_eq!(
            cfg.endpoint(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.0-flash:generateContent"
        );
        assert_eq!(Protocol::parse("Gemini"), Protocol::Gemini);
    }

    #[test]
    fn gemini_tool_results_carry_function_names_and_merge() {
        let msgs = vec![
            ChatMessage::user("查两件事"),
            ChatMessage::assistant_tool_calls(vec![
                ToolCallReq {
                    id: "c1".into(),
                    name: "weather.today".into(),
                    arguments: r#"{"city":"上海"}"#.into(),
                },
                ToolCallReq {
                    id: "c2".into(),
                    name: "fs.read".into(),
                    arguments: r#"{"path":"a.md"}"#.into(),
                },
            ]),
            ChatMessage::tool_result("c1", "晴"),
            ChatMessage::tool_result("c2", "文件内容"),
        ];
        let contents = gemini_contents(&msgs);
        assert_eq!(contents.len(), 3, "两条工具结果要并进同一条 user 内容");
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(
            contents[1]["parts"][0]["functionCall"]["name"],
            "weather.today"
        );
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["name"],
            "weather.today"
        );
        assert_eq!(
            contents[2]["parts"][1]["functionResponse"]["name"],
            "fs.read"
        );
    }

    #[test]
    fn gemini_response_reads_text_calls_and_usage() {
        let raw = r#"{"candidates":[{"content":{"parts":[
            {"text":"我先查一下"},
            {"functionCall":{"name":"web.search","args":{"q":"rust"}}}
        ]}}],"usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":4,
        "cachedContentTokenCount":3}}"#;
        let out = parse_gemini_response(raw).unwrap();
        assert_eq!(out.text, "我先查一下");
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].name, "web.search");
        assert_eq!(out.tool_calls[0].arguments, r#"{"q":"rust"}"#);
        assert_eq!((out.tokens_in, out.tokens_out), (12, 4));
        assert_eq!(out.cache_hit_tokens, Some(3));
    }

    #[test]
    fn engine_fetch_400_is_retryable_but_a_bad_request_is_not() {
        let engine = LlmError::Api {
            status: 400,
            body: "{\"error\":\"Engine protocol predict request failed: fetch failed\"}".into(),
        };
        assert!(engine.retryable(), "本地推理引擎临时掉线应该重试");
        let bad = LlmError::Api {
            status: 400,
            body: "{\"error\":\"model not found\"}".into(),
        };
        assert!(!bad.retryable(), "模型名/参数错重试没有意义");
    }

    #[test]
    fn dead_endpoint_is_not_worth_retrying_but_a_timeout_is() {
        // 真机 R02：端口没人监听，连着重试只让用户多等十几秒。
        let refused = LlmError::Transport(
            "error sending request: tcp connect error: Connection refused (os error 10061)".into(),
        );
        assert!(!refused.retryable(), "端口拒绝连接是确定性失败");
        let timeout = LlmError::Transport("operation timed out after 30s".into());
        assert!(timeout.retryable(), "超时可能只是模型冷加载，值得再试");
    }

    #[test]
    fn json_mode_uses_json_schema_not_the_rejected_json_object() {
        // LM Studio 新版对 json_object 直接 400（只认 json_schema / text）。
        // 这里钉住"发出去的是 json_schema"，避免有人改回去。
        let f = json_response_format();
        assert_eq!(f["type"], "json_schema");
        assert_eq!(f["json_schema"]["schema"]["type"], "object");
        assert!(f["json_schema"]["name"].as_str().is_some());
    }

    #[test]
    fn fenced_json_is_unwrapped() {
        let raw = "好的，这是结果：\n```json\n{\"a\":1}\n```\n如需调整请告知。";
        assert_eq!(extract_json(raw).unwrap(), "{\"a\":1}");
    }

    #[test]
    fn bare_json_between_prose_is_recovered() {
        let raw = "结果如下 {\"a\":{\"b\":2}} 以上。";
        assert_eq!(extract_json(raw).unwrap(), "{\"a\":{\"b\":2}}");
    }

    #[test]
    fn no_brace_means_no_json() {
        assert!(extract_json("抱歉，我无法完成").is_none());
    }

    #[test]
    fn content_parts_array_is_concatenated() {
        let raw = r#"{"choices":[{"message":{"content":[{"text":"a"},{"text":"b"}]}}],
                      "usage":{"prompt_tokens":7,"completion_tokens":3}}"#;
        let out = parse_response(raw).unwrap();
        assert_eq!(out.text, "ab");
        assert_eq!(out.tokens_in, 7);
        assert_eq!(out.tokens_out, 3);
    }

    #[test]
    fn alt_usage_field_names_are_accepted() {
        let raw = r#"{"choices":[{"message":{"content":"x"}}],
                      "usage":{"input_tokens":11,"output_tokens":5}}"#;
        let out = parse_response(raw).unwrap();
        assert_eq!((out.tokens_in, out.tokens_out), (11, 5));
    }

    #[test]
    fn reasoning_content_is_kept_for_live_status() {
        // 推理模型的思考正文过去只在空回复报错时被数一下字数就丢掉，
        // 用户等待期完全看不到它在干什么。现在无论正文是否为空都要留住。
        let raw = r#"{"choices":[{"message":{"content":"答案",
                      "reasoning_content":"先看看技能文档写了什么"}}]}"#;
        let out = parse_response(raw).unwrap();
        assert_eq!(out.text, "答案");
        assert_eq!(out.reasoning, "先看看技能文档写了什么");
    }

    #[test]
    fn anthropic_thinking_is_kept_for_live_status() {
        let raw = r#"{"choices":[{"message":{"content":"ok",
                      "thinking":[{"text":"先查资料"}]}}]}"#;
        let out = parse_response(raw).unwrap();
        assert_eq!(out.reasoning, "先查资料");
    }

    #[test]
    fn empty_content_is_an_error_not_an_empty_answer() {
        // 空字符串被当成"模型说了空话"传下去，会变成一条 0 分的交付，
        // 再被软校验判不合格 → 打回 → 白烧一轮。这必须在最外层拦住
        let raw = r#"{"choices":[{"message":{"content":""}}]}"#;
        assert!(matches!(parse_response(raw), Err(LlmError::Empty(_))));
    }

    #[test]
    fn empty_content_error_never_quotes_raw_json() {
        // 这条错误文案会被原样贴进聊天，所以不能把 raw JSON 抛给用户，
        // 只留 finish_reason 和思考字数这类人能读懂的线索。
        let raw = r#"{"choices":[{"message":{"content":"","reasoning_content":"想了很久"},
                      "finish_reason":"stop"}],"usage":{"completion_tokens":1775}}"#;
        match parse_response(raw) {
            Err(LlmError::Empty(d)) => {
                assert!(!d.contains("raw="), "{d}");
                assert!(!d.contains("choices"), "{d}");
                assert!(d.contains("stop"), "{d}");
                assert!(d.contains('4'), "思考 4 字要报出来：{d}");
            }
            other => panic!("应判为空正文：{other:?}"),
        }
    }

    #[test]
    fn config_defaults_to_local_model_unless_mock_opt_in() {
        // 默认真模型：from_env 恒有值（除非显式 HARNESS_ENGINE=mock）。
        // 不碰进程环境（测试并行跑，改 env 会互相踩）。
        assert!(LlmConfig::from_env().is_some() || std::env::var("HARNESS_ENGINE").is_ok());
    }

    #[test]
    fn local_cost_is_zero_by_default() {
        let out = ChatOut {
            text: "x".into(),
            tokens_in: 1_000_000,
            tokens_out: 1_000_000,
            cache_hit_tokens: None,
            tool_calls: Vec::new(),
            reasoning: String::new(),
        };
        assert_eq!(out.cost_usd(&LlmConfig::local("m")), 0.0);
    }

    #[tokio::test]
    async fn scripted_backend_repeats_last_reply() {
        let b = ScriptedBackend::new(vec!["a".into(), "b".into()]);
        let req = ChatRequest::one_shot("s", "u");
        assert_eq!(b.complete(&req).await.unwrap().text, "a");
        assert_eq!(b.complete(&req).await.unwrap().text, "b");
        assert_eq!(b.complete(&req).await.unwrap().text, "b");
        assert_eq!(b.call_count(), 3);
    }

    /* ---------------- 两种协议的分叉 ---------------- */

    #[test]
    fn protocol_picks_its_own_endpoint() {
        let mut cfg = LlmConfig::local("m");
        assert_eq!(cfg.endpoint(), "http://127.0.0.1:1234/v1/chat/completions");
        cfg.protocol = Protocol::Anthropic;
        assert_eq!(cfg.endpoint(), "http://127.0.0.1:1234/v1/messages");
        assert_eq!(cfg.models_url(), "http://127.0.0.1:1234/v1/models");
    }

    #[test]
    fn protocol_unknown_value_falls_back_to_openai() {
        // 大多数端点都是 OpenAI 兼容。猜错的表现是请求 404（好排查），
        // 而"拒绝启动"会让人以为是软件坏了。
        assert_eq!(Protocol::parse("Anthropic"), Protocol::Anthropic);
        assert_eq!(Protocol::parse("claude"), Protocol::Anthropic);
        assert_eq!(Protocol::parse("乱填"), Protocol::OpenAi);
    }

    #[test]
    fn anthropic_parallel_tool_results_merge_into_one_user_turn() {
        // 一次问三个工具 → 三条 role=tool。发成三条 user 消息会被 Anthropic
        // 判"角色不交替"，整轮直接失败。这条断言就是那个坑的护栏。
        let msgs = vec![
            ChatMessage::user("去查三件事"),
            ChatMessage::assistant_tool_calls(vec![
                ToolCallReq {
                    id: "a".into(),
                    name: "search".into(),
                    arguments: "{}".into(),
                },
                ToolCallReq {
                    id: "b".into(),
                    name: "fetch".into(),
                    arguments: "{}".into(),
                },
                ToolCallReq {
                    id: "c".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                },
            ]),
            ChatMessage::tool_result("a", "结果1"),
            ChatMessage::tool_result("b", "结果2"),
            ChatMessage::tool_result("c", "结果3"),
        ];
        let out = anthropic_messages(&msgs);
        assert_eq!(out.len(), 3, "user / assistant / 合并后的 user");
        assert_eq!(out[1]["content"][1]["type"], "tool_use");
        assert_eq!(out[2]["role"], "user");
        assert_eq!(out[2]["content"].as_array().unwrap().len(), 3);
        assert_eq!(out[2]["content"][2]["tool_use_id"], "c");
    }

    #[test]
    fn anthropic_response_reads_text_and_tool_use_blocks() {
        let raw = r#"{"content":[
            {"type":"text","text":"我查一下"},
            {"type":"tool_use","id":"tu_1","name":"search","input":{"q":"价格"}}
        ],"usage":{"input_tokens":12,"output_tokens":7}}"#;
        let out = parse_anthropic_response(raw).unwrap();
        assert_eq!(out.text, "我查一下");
        assert_eq!((out.tokens_in, out.tokens_out), (12, 7));
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].name, "search");
        // 参数在内部统一是字符串，下游执行器才不用为两套协议写两份
        assert_eq!(out.tool_calls[0].arguments, r#"{"q":"价格"}"#);
    }

    #[test]
    fn anthropic_empty_reply_is_an_error_not_an_empty_answer() {
        let raw = r#"{"content":[],"usage":{"input_tokens":1,"output_tokens":0}}"#;
        assert!(matches!(
            parse_anthropic_response(raw),
            Err(LlmError::Empty(_))
        ));
    }

    #[tokio::test]
    async fn config_can_be_swapped_at_runtime() {
        // "设置自动保存"的前提：换配置之后，同一个 client 下一次调用就走新端点
        let client = LlmClient::new(LlmConfig::local("old")).unwrap();
        assert_eq!(client.label(), "old @ http://127.0.0.1:1234/v1");
        let mut next = LlmConfig::local("new");
        next.base_url = "http://127.0.0.1:9/v1".into();
        client.set_config(next);
        assert_eq!(client.label(), "new @ http://127.0.0.1:9/v1");
    }

    /* ---------- 上下文窗口：默认自动、按端点+模型缓存 ---------- */

    #[test]
    fn window_defaults_to_auto_not_to_a_fixed_number() {
        // 0 = 自动。这条是这次改动的根：以前默认写死 32768，于是一旦保存过设置，
        // 探测到的真值就永远盖不上去 —— 界面上一格手填的数字把机器能问的事钉死了。
        assert_eq!(LlmConfig::local("m").context_window, 0);
        assert!(!WindowInfo::fallback().probed, "没问到必须标成没问到");
        // 没问到就是 0（跟随端点），绝不拿内部的保守预算冒充端点窗口
        assert_eq!(WindowInfo::fallback().tokens, 0);
        assert_eq!(WindowInfo::fallback().effective_tokens(), DEFAULT_CONTEXT_WINDOW as usize);
        // 谁也没告诉程序，`window_state` 就是默认值 —— 且不许假装是探测来的
        let c = LlmClient::new(LlmConfig::local("m")).unwrap();
        assert_eq!(c.window_state(), WindowInfo::fallback());
    }

    /// 预热只碰本地端点：云端没有冷加载，不该为它多发一次请求；
    /// 本地端点问不到状态（不是 LM Studio / 没开原生接口）也必须安静跳过。
    #[tokio::test]
    async fn warm_up_skips_remote_and_unreachable_endpoints() {
        let mut cfg = LlmConfig::local("m");
        cfg.base_url = "https://api.example.com/v1".into();
        let c = LlmClient::new(cfg).unwrap();
        assert!(c.ensure_model_ready().await.unwrap().is_none());

        let mut cfg = LlmConfig::local("m");
        // 没人听的本地端口：连接立刻失败，状态问不到 → 跳过，不报错
        cfg.base_url = "http://127.0.0.1:9/v1".into();
        let c = LlmClient::new(cfg).unwrap();
        assert!(c.ensure_model_ready().await.unwrap().is_none());
    }

    #[test]
    fn native_root_steps_back_out_of_the_v1_prefix() {
        // LM Studio 的 /api/v0/models 和 ollama 的 /api/show 都挂在根上，
        // 不在 /v1 底下。多留一层 /v1 就会 404，然后静默退回默认值。
        let base = |u: &str| {
            let mut c = LlmConfig::local("m");
            c.base_url = u.into();
            LlmClient::native_root(&c)
        };
        assert_eq!(base("http://127.0.0.1:6677/v1"), "http://127.0.0.1:6677");
        assert_eq!(base("http://127.0.0.1:6677/v1/"), "http://127.0.0.1:6677");
        // 已经没 /v1 了就别动它
        assert_eq!(base("http://127.0.0.1:6677"), "http://127.0.0.1:6677");
    }

    #[test]
    fn changing_model_invalidates_the_cached_window() {
        // 缓存按「端点+模型+协议」做指纹。换了模型还拿旧数字，就是拿 A 的窗口
        // 去折 B 的上下文 —— 折错的方向可能是 400。
        let c = LlmClient::new(LlmConfig::local("model-a")).unwrap();
        let probed = WindowInfo {
            tokens: 131_072,
            source: "测试".into(),
            probed: true,
        };
        c.store_probe(&c.config(), &probed);
        assert_eq!(c.window_state().tokens, 131_072);

        let mut next = c.config();
        next.model = "model-b".into();
        c.set_config(next);
        assert!(c.cached_window().is_none(), "换了模型，旧窗口就该作废");
        assert_eq!(c.window_state().tokens, 0, "换了模型就该回到「不知道」");
        assert_eq!(c.window_state().effective_tokens(), DEFAULT_CONTEXT_WINDOW as usize);
    }

    #[test]
    fn a_hand_pinned_window_beats_the_probe() {
        // 逃生口：两处接口都不报窗口时（云端常见），用环境变量钉死。
        // 钉了就以钉的为准，探测不许覆盖。
        let mut cfg = LlmConfig::local("m");
        cfg.context_window = 8192;
        let c = LlmClient::new(cfg).unwrap();
        let probed = WindowInfo {
            tokens: 131_072,
            source: "测试".into(),
            probed: true,
        };
        c.store_probe(&c.config(), &probed);
        assert_eq!(c.window_state().tokens, 8192);
        assert!(c.window_state().source.contains("手动指定"));
    }
}
