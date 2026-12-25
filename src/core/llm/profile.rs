//! 模型档位（ModelProfile）：同一个协议下，不同模型不该吃同一套用法。
//!
//! 这一层**不替模型写特判**，只把“族 + 参数量 + 协议”翻译成几个可执行的旋钮：
//! 工具轮数、上下文软上限、建议温度、是否走 reasoning 通道。
//! 认不出来就退到 `unknown`，行为与今天完全一致 —— 新模型不该因为没进表就跑不动。
//!
//! 为什么按“族”而不是按 checkpoint：
//! - 同族的小/中/大杯，工具调用格式通常一样，差的只是可靠性和轮数；
//! - 每个 checkpoint 写一套，最后会变成一层没人敢动的 if 森林；
//! - 真正需要单独照顾的模型，用 `HARNESS_MODEL_FAMILY` 显式覆盖族即可。

use serde::Serialize;

use super::Protocol;

/// 一张模型档位卡。字段都是**建议值**，不是硬限制：
/// 设置里的温度、探测到的窗口仍然优先，档位只在没有更准信息时兜底。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProfile {
    /// 规范族名：qwen / gemma / llama / glm / deepseek / mistral / phi / ornith / unknown
    pub family: String,
    /// 给人看的中文族名
    pub family_label: String,
    /// 从模型名里抠出来的参数量（B）。抠不到就是 None，不猜。
    pub size_b: Option<f32>,
    /// small / mid / large / unknown
    pub tier: String,
    /// 是否按原生 tools 协议发（目前 OpenAI / Anthropic / Gemini 都走原生）
    pub native_tools: bool,
    /// 原生工具调用方言：openai / anthropic / gemini
    pub tool_style: String,
    /// 是否常把思考过程放在 `reasoning_content` 这类独立字段里
    pub reasoning_channel: bool,
    /// 这个档位建议的工具轮数上限
    pub max_tool_rounds: u32,
    /// 上下文软上限（只用于提示/折叠，不覆盖真实探测值）
    pub context_hint: u32,
    /// 建议温度
    pub temperature_hint: f64,
    /// 一句人话说明，给健康接口和排障看
    pub notes: String,
}

impl Default for ModelProfile {
    fn default() -> Self {
        Self::unknown(Protocol::OpenAi)
    }
}

impl ModelProfile {
    /// 按模型名 + 协议自动出档位。`HARNESS_MODEL_FAMILY` 可以覆盖族名。
    pub fn for_model(model: &str, protocol: Protocol) -> Self {
        let family_env = std::env::var("HARNESS_MODEL_FAMILY")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        Self::for_model_with(model, protocol, family_env.as_deref())
    }

    /// 显式给族名的版本，测试和设置面板都走它，避免测试互相踩 env。
    pub fn for_model_with(model: &str, protocol: Protocol, family_hint: Option<&str>) -> Self {
        let lower = model.trim().to_ascii_lowercase();
        let (family, label) = family_hint
            .map(|f| (f.to_string(), family_label(f)))
            .unwrap_or_else(|| detect_family(&lower));
        let size_b = parse_size_b(&lower);
        let tier = tier_of(size_b);
        // Ornith 是 agentic 蒸馏模型，9B 也常跑满 8 轮工具；不能按普通中杯收到 6。
        let max_tool_rounds = if family == "ornith" {
            8
        } else {
            match tier.as_str() {
                "small" => 4,
                "mid" => 6,
                _ => 8,
            }
        };
        let context_hint = match tier.as_str() {
            "small" => 24_576,
            "mid" => 32_768,
            _ => 65_536,
        };
        let temperature_hint = if tier == "small" { 0.1 } else { 0.2 };
        let reasoning_channel = family == "deepseek"
            || family == "ornith"
            || lower.contains("reasoning")
            || lower.contains("-r1");

        ModelProfile {
            family: family.clone(),
            family_label: label,
            size_b,
            tier: tier.clone(),
            // 三种协议都发原生工具；这里先不做“只能提示词里塞 JSON”的降级，
            // 因为那需要一个独立的适配器，不能靠一个 bool 假装支持。
            native_tools: true,
            tool_style: protocol.as_str().to_string(),
            reasoning_channel,
            max_tool_rounds,
            context_hint,
            temperature_hint,
            notes: notes_for(&family, &tier).to_string(),
        }
    }

    fn unknown(protocol: Protocol) -> Self {
        ModelProfile {
            family: "unknown".into(),
            family_label: "未识别".into(),
            size_b: None,
            tier: "unknown".into(),
            native_tools: true,
            tool_style: protocol.as_str().into(),
            reasoning_channel: false,
            max_tool_rounds: 8,
            context_hint: 32_768,
            temperature_hint: 0.2,
            notes: "未识别的模型：按通用档位跑，工具轮数与上下文都取保守值。".into(),
        }
    }
}

fn detect_family(lower: &str) -> (String, String) {
    let keys: &[(&str, &str)] = &[
        ("qwen", "Qwen 系"),
        ("gemma", "Gemma 系"),
        ("llama", "Llama 系"),
        ("glm", "GLM 系"),
        ("chatglm", "GLM 系"),
        ("deepseek", "DeepSeek 系"),
        ("mistral", "Mistral 系"),
        ("mixtral", "Mistral 系"),
        ("phi", "Phi 系"),
        ("ornith", "Ornith 系"),
        ("spark", "Spark 系"),
        ("lfm", "LFM3 系"),
        ("sensenova", "SenseNova 系"),
    ];
    for (needle, label) in keys {
        if lower.contains(needle) {
            return ((*needle).to_string(), (*label).to_string());
        }
    }
    ("unknown".into(), "未识别".into())
}

fn family_label(family: &str) -> String {
    match family {
        "qwen" => "Qwen 系",
        "gemma" => "Gemma 系",
        "llama" => "Llama 系",
        "glm" => "GLM 系",
        "deepseek" => "DeepSeek 系",
        "mistral" => "Mistral 系",
        "phi" => "Phi 系",
        "ornith" => "Ornith 系",
        "spark" => "Spark 系",
        "lfm" => "LFM3 系",
        "sensenova" => "SenseNova 系",
        _ => "未识别",
    }
    .to_string()
}

/// 从模型名里抠 `1.7b` / `7b` / `9b` 这类 token。
///
/// 只认“数字 + b”结尾的独立片段：`gpt-4` 里的 4 不是 4B，不能被当成参数量。
/// `e2b` 这种 effective 写法按 2B 处理（Gemma 的 effective 参数命名）。
///
/// llama.cpp 的模型 id 常把量化后缀直接贴在参数上：`Ornith-1.5-9B.Q5_K_M`。
/// 不能按 `.` 切词，否则 `9B.Q5` 会被当成一个整体，9B 永远认不出来。
fn parse_size_b(lower: &str) -> Option<f32> {
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        // 片段起点：前一个字符要么是边界，要么是 effective 的 `e`。
        // 这样既不会把 `qwen2.5` 里的 2 当参数，也能接住 `e2b`。
        if i > 0 {
            let prev = bytes[i - 1];
            if prev.is_ascii_alphanumeric() && prev != b'e' {
                i += 1;
                continue;
            }
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        // 支持 1.5B 这种小数参数量
        if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
        if i >= bytes.len() || !matches!(bytes[i], b'b' | b'B') {
            continue;
        }
        // `9B.Q5` 合法；`9Bfoo` 不合法，避免把别的单词切一半。
        if i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next.is_ascii_alphanumeric() || next == b'_' {
                i += 1;
                continue;
            }
        }
        if let Ok(n) = lower[start..i].parse::<f32>() {
            if (0.05..=400.0).contains(&n) {
                return Some(n);
            }
        }
        i += 1;
    }
    None
}

fn tier_of(size_b: Option<f32>) -> String {
    match size_b {
        Some(n) if n <= 2.5 => "small".into(),
        Some(n) if n <= 9.0 => "mid".into(),
        Some(_) => "large".into(),
        None => "unknown".into(),
    }
}

fn notes_for(family: &str, tier: &str) -> &'static str {
    match (family, tier) {
        ("gemma", "small") => "小杯 Gemma：工具轮数收到 4；提示词要短，别让它做长链自主规划。",
        ("qwen", "small") => "小杯 Qwen：工具轮数收到 4；一次只给一个明确目标。",
        ("qwen", _) => "Qwen 系：原生 tools 稳定，按中杯轮数跑；长上下文仍要折叠旧工具结果。",
        ("llama", _) => "Llama 系：原生 tools 可用，但对 system 指令的服从度随量化下降。",
        ("deepseek", _) => "DeepSeek 系：可能走 reasoning 通道；空 content 不一定是失败。",
        ("ornith", _) => "Ornith 系：蒸馏/agentic 模型，工具协议可能随量化变化，优先看 400 率。",
        ("spark", _) => "Spark 系：原生工具可用，但默认 1M 上下文 + high thinking 很慢；服务端建议 -c 32768 --reasoning-effort low。",
        ("lfm", _) => "LFM3 系：需 llama.cpp b11960+；工具调用是 XML，max_tokens 要足够（≥512）；Omni 还要 --reasoning off。",
        ("sensenova", _) => "SenseNova 系：Looped Transformer，stock llama.cpp 不认 sensenova_loop；需要专用 fork 或 SGLang。",
        ("unknown", _) => "未识别的模型：按通用档位跑，出问题先看协议和 400 率，不要先改 prompt。",
        _ => "通用档位：工具轮数与上下文取保守值。",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qwen_7b_is_mid_with_six_rounds() {
        let p = ModelProfile::for_model_with("Qwen2.5-7B-Instruct", Protocol::OpenAi, None);
        assert_eq!(p.family, "qwen");
        assert_eq!(p.size_b, Some(7.0));
        assert_eq!(p.tier, "mid");
        assert_eq!(p.max_tool_rounds, 6);
        assert_eq!(p.tool_style, "openai");
        assert!(!p.reasoning_channel);
    }

    #[test]
    fn llamacpp_quant_suffix_does_not_hide_parameter_count() {
        let p = ModelProfile::for_model_with("Ornith-1.5-9B.Q5_K_M", Protocol::OpenAi, None);
        assert_eq!(p.family, "ornith");
        assert_eq!(p.size_b, Some(9.0), "9B.Q5 不能被量化后缀吞掉");
        assert_eq!(p.tier, "mid");
        assert_eq!(p.max_tool_rounds, 8, "Ornith 是 agentic 档，9B 也要 8 轮");
        assert!(p.reasoning_channel);

        let spark = ModelProfile::for_model_with("Spark-X2.6-4B-Q4_K_M", Protocol::OpenAi, None);
        assert_eq!(spark.family, "spark");
        assert_eq!(spark.size_b, Some(4.0));
        assert_eq!(spark.tier, "mid");
    }

    #[test]
    fn lfm_and_sensenova_are_distinct_families() {
        let vl = ModelProfile::for_model_with("LFM3-VL-2B-Q6_K", Protocol::OpenAi, None);
        assert_eq!(vl.family, "lfm");
        assert_eq!(vl.size_b, Some(2.0));
        assert_eq!(vl.tier, "small");

        let looped =
            ModelProfile::for_model_with("SenseNova-Loop-9B-Q4_K_M", Protocol::OpenAi, None);
        assert_eq!(looped.family, "sensenova");
        assert_eq!(looped.size_b, Some(9.0));
        assert_eq!(looped.tier, "mid");
        assert!(looped.notes.contains("专用 fork"), "应提示需要单独运行时");
        assert_eq!(family_label("spark"), "Spark 系");
        assert_eq!(family_label("lfm"), "LFM3 系");
        assert_eq!(family_label("sensenova"), "SenseNova 系");
    }

    #[test]
    fn llamacpp_float_parameter_count_still_parses() {
        let p = ModelProfile::for_model_with("LFM3-Omni-2B-Q4_K_M", Protocol::OpenAi, None);
        assert_eq!(p.size_b, Some(2.0));
        assert_eq!(p.tier, "small");
        let p = ModelProfile::for_model_with("some-model-1.5b-q4", Protocol::OpenAi, None);
        assert_eq!(p.size_b, Some(1.5));
    }

    #[test]
    fn gemma_effective_2b_is_small_with_four_rounds() {
        let p = ModelProfile::for_model_with("gemma-4-e2b", Protocol::OpenAi, None);
        assert_eq!(p.family, "gemma");
        assert_eq!(p.size_b, Some(2.0));
        assert_eq!(p.tier, "small");
        assert_eq!(p.max_tool_rounds, 4);
        assert!(p.context_hint <= 24_576);
    }

    #[test]
    fn gpt_4_is_not_four_billion() {
        let p = ModelProfile::for_model_with("gpt-4", Protocol::OpenAi, None);
        assert_eq!(p.family, "unknown");
        assert_eq!(p.size_b, None, "gpt-4 的 4 不是参数量");
    }

    #[test]
    fn deepseek_and_ornith_mark_reasoning_channel() {
        assert!(
            ModelProfile::for_model_with("deepseek-r1-7b", Protocol::OpenAi, None)
                .reasoning_channel
        );
        assert!(
            ModelProfile::for_model_with("ornith-1.5-9b-agentic", Protocol::OpenAi, None)
                .reasoning_channel
        );
    }

    #[test]
    fn family_hint_overrides_detection_but_keeps_size() {
        let p = ModelProfile::for_model_with("my-private-7b", Protocol::OpenAi, Some("qwen"));
        assert_eq!(p.family, "qwen");
        assert_eq!(p.family_label, "Qwen 系");
        assert_eq!(p.size_b, Some(7.0));
        assert_eq!(p.tier, "mid");
    }

    #[test]
    fn protocol_is_reflected_in_tool_style() {
        assert_eq!(
            ModelProfile::for_model_with("claude-3-5-sonnet", Protocol::Anthropic, None).tool_style,
            "anthropic"
        );
        assert_eq!(
            ModelProfile::for_model_with("gemini-2.0-flash", Protocol::Gemini, None).tool_style,
            "gemini"
        );
    }

    #[test]
    fn unknown_model_keeps_the_old_general_behaviour() {
        let p = ModelProfile::for_model_with("local-model", Protocol::OpenAi, None);
        assert_eq!(p.family, "unknown");
        assert_eq!(p.max_tool_rounds, 8);
        assert!(p.native_tools);
    }
}
