//! 模型连通性自检。
//!
//! `cargo run --bin llmcheck`
//!
//! 它回答四个问题，顺序固定 —— 因为前一个没通，后一个的结果就没有意义：
//!
//!   1. 端点连得上吗？（打 /models）
//!   2. 配置的模型名在端点上存在吗？（名字错的话后面全是废话）
//!   3. 一次普通对话能不能通？（延迟多少、token 用量多少）
//!   4. 能不能稳定输出合法 JSON？（拆解器和执行器全靠这个，不能稳定就要换模型）
//!
//! 第 4 步是重点。很多小模型"能聊天"但"套不住 JSON"，
//! 而在这个系统里，套不住 JSON = 每一轮都要靠代码兜底，
//! 等于花钱买了个随机数生成器 —— 这种事必须在接进编排之前发现。

use std::time::Instant;

use harness::core::llm::{extract_json, ChatBackend, ChatRequest, LlmClient, LlmConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== 模型自检 ===\n");

    let Some(cfg) = LlmConfig::from_env() else {
        print_no_config();
        return Ok(());
    };
    println!("端点    {}", cfg.base_url);
    println!("模型    {}", cfg.model);
    println!(
        "API Key {}",
        if cfg.api_key.is_some() {
            "已设置"
        } else {
            "未设置"
        }
    );
    println!("超时    {}s\n", cfg.timeout.as_secs());

    let client = match LlmClient::new(cfg.clone()) {
        Ok(c) => c,
        Err(e) => {
            println!("❌ 客户端创建失败：{e}");
            return Ok(());
        }
    };

    /* ---------- 1. 端点 ---------- */
    print!("[1/4] 连接端点 ... ");
    match client.probe().await {
        Ok(models) => {
            if models.is_empty() {
                println!("通了，但端点没有报告任何模型");
            } else {
                println!("通了，可用 {} 个模型", models.len());
                for m in models.iter().take(12) {
                    let mark = if m == &cfg.model || m.ends_with(&cfg.model) {
                        " ← 配置的"
                    } else {
                        ""
                    };
                    println!("        - {m}{mark}");
                }
                if !models
                    .iter()
                    .any(|m| m == &cfg.model || m.ends_with(&cfg.model))
                {
                    println!("\n⚠️  配置的模型 `{}` 不在上面这个列表里。", cfg.model);
                    println!("    多数情况下接下来会报 404 model not found。");
                    println!(
                        "    LM Studio：在 Developer 页加载模型即可（model 名会被忽略，可不管）。"
                    );
                    println!(
                        "    ollama：`ollama pull {}` 或改 HARNESS_LLM_MODEL。\n",
                        cfg.model
                    );
                }
            }
        }
        Err(e) => {
            println!("失败");
            println!("\n❌ 连不上：{e}");
            println!("\n排查顺序：");
            println!("  1. LM Studio 开了吗？Developer 页把本地服务 Start（默认端口 1234）");
            println!("     ollama 的话：装了吗？`ollama --version`，装完设");
            println!("     HARNESS_LLM_BASE_URL=http://127.0.0.1:11434/v1");
            println!("  2. 浏览器打开 {} 看服务是否应答", cfg.base_url);
            println!("  3. BASE_URL 结尾要是 /v1（本项目的默认值已经带了）");
            println!("  4. 端口被占/防火墙拦了？");
            return Ok(());
        }
    }
    println!();

    /* ---------- 2. 普通对话 ---------- */
    print!("[2/4] 普通对话 ... ");
    let t0 = Instant::now();
    match client
        .complete(&ChatRequest {
            system: "你是一个简洁的助手，只回一句话。".into(),
            messages: vec![harness::core::llm::ChatMessage::user(
                "用一句话说明你是什么模型。",
            )],
            json: false,
            max_tokens: Some(120),
            tools: Vec::new(),
            tool_choice: None,
        })
        .await
    {
        Ok(out) => {
            println!(
                "通了（{}ms，in {} / out {} tok）",
                t0.elapsed().as_millis(),
                out.tokens_in,
                out.tokens_out
            );
            println!("        回复：{}", one_line(&out.text, 120));
        }
        Err(e) => {
            println!("失败");
            println!("\n❌ {e}");
            if let harness::core::llm::LlmError::Api { status, .. } = &e {
                if *status == 401 || *status == 403 {
                    println!("   鉴权失败：检查 HARNESS_LLM_API_KEY");
                }
                if *status == 404 {
                    println!("   模型不存在：检查 HARNESS_LLM_MODEL 拼写");
                }
            }
            return Ok(());
        }
    }
    println!();

    /* ---------- 3. JSON 模式 ---------- */
    print!("[3/4] JSON 模式 ... ");
    let t1 = Instant::now();
    let json_req = ChatRequest {
        system: r#"你是一个把请求拆成任务的模块。只输出 JSON：
{"tasks":[{"key":"英文小写","title":"标题","goal":"目标"}]}"#
            .into(),
        messages: vec![harness::core::llm::ChatMessage::user(
            "帮我调研一下本地大模型的部署成本，出一份简报",
        )],
        json: true,
        max_tokens: Some(600),
        tools: Vec::new(),
        tool_choice: None,
    };
    match client.complete(&json_req).await {
        Ok(out) => {
            println!("返回了（{}ms）", t1.elapsed().as_millis());
            match extract_json(&out.text)
                .and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok())
            {
                Some(v) => {
                    let n = v["tasks"].as_array().map(|a| a.len()).unwrap_or(0);
                    if n == 0 {
                        println!("        ⚠️  JSON 合法但没有 tasks 数组，拆解器会重试并最终失败");
                        println!("        原始输出：{}", one_line(&out.text, 200));
                    } else {
                        println!("        ✅ 合法 JSON，拆出 {n} 个任务，可以直接接编排器");
                        for t in v["tasks"].as_array().unwrap().iter().take(5) {
                            println!(
                                "           - {}：{}",
                                t["key"].as_str().unwrap_or("?"),
                                one_line(t["title"].as_str().unwrap_or("?"), 40)
                            );
                        }
                    }
                }
                None => {
                    println!("        ❌ 拿到的不是合法 JSON —— 拆解器会回炉重试，多半最终失败");
                    println!("        原始输出：{}", one_line(&out.text, 300));
                    println!("\n建议：换一个指令遵循更强的模型。本地 7B 以下的模型常见这个问题。");
                }
            }
        }
        Err(e) => println!("失败：{e}"),
    }
    println!();

    /* ---------- 4. 结论 ---------- */
    println!("[4/4] 结论");
    println!("  端点与模型可用。现在可以：");
    if cfg.base_url.contains("1234") {
        println!("    LM Studio Developer 页保持服务开启，然后双击 tokenbuddy.exe 即可");
        println!(
            "    （或 cargo run --bin serve），顶栏应显示「真模型 · {}」",
            cfg.model
        );
    } else {
        println!("    Windows PowerShell:");
        println!("      $env:HARNESS_LLM_MODEL=\"{}\"", cfg.model);
        println!("      $env:HARNESS_LLM_BASE_URL=\"{}\"", cfg.base_url);
        println!("      cargo run --bin serve");
        println!(
            "    浏览器打开 http://127.0.0.1:7717 ，顶栏应显示「真模型 · {}」",
            cfg.model
        );
    }

    Ok(())
}

fn one_line(s: &str, n: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= n {
        flat
    } else {
        format!("{}…", flat.chars().take(n).collect::<String>())
    }
}

fn print_no_config() {
    println!("当前 HARNESS_ENGINE=mock：走演示引擎（写死的拆解 + 脚本执行器）。\n");
    println!("默认就是真模型（本地 LM Studio，零配置）；要去掉演示，清掉 HARNESS_ENGINE 即可。\n");
    println!("【A】本地 LM Studio（默认，完全离线）");
    println!("  1. 装：https://lmstudio.ai/ ，Developer 页 Start 本地服务（默认 1234）");
    println!("  2. 加载一个模型（建议 7B 以上，中文好、JSON 稳的优先）");
    println!("  3. 什么都不用设 —— 默认端点就是 http://127.0.0.1:1234/v1");
    println!();
    println!("【B】本地 ollama");
    println!("       $env:HARNESS_LLM_BASE_URL=\"http://127.0.0.1:11434/v1\"");
    println!("       $env:HARNESS_LLM_MODEL=\"qwen2.5:7b\"");
    println!();
    println!("【C】已有一个 OpenAI 兼容服务");
    println!("       $env:HARNESS_LLM_BASE_URL=\"https://your-endpoint/v1\"");
    println!("       $env:HARNESS_LLM_MODEL=\"your-model\"");
    println!("       $env:HARNESS_LLM_API_KEY=\"sk-...\"");
    println!();
    println!("全部环境变量：");
    println!("  HARNESS_ENGINE              =mock 走演示引擎（默认真模型）");
    println!("  HARNESS_LLM_MODEL           默认 local-model（LM Studio 忽略 model 名；ollama/云端要设真名）");
    println!("  HARNESS_LLM_BASE_URL        默认 http://127.0.0.1:1234/v1");
    println!("  HARNESS_LLM_API_KEY         本地 LM Studio/ollama 不需要");
    println!("  HARNESS_LLM_TEMPERATURE     默认 0.2（拆任务/验收要稳，不要高）");
    println!("  HARNESS_LLM_TIMEOUT_SECS    默认 120");
    println!("  HARNESS_LLM_PRICE_IN/OUT    每百万 token 单价（美元），默认 0，用于成本记账");
    println!("  HARNESS_APPROVAL            ui | auto，默认 llm=ui / mock=auto");
}
