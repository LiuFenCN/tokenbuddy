//! 一个假模型端点：OpenAI 兼容，剧本写死。
//!
//! 存在的理由：本机没有 ollama 时，"整条链能不能真干活"就没法验证 ——
//! 而这件事不能靠"看代码觉得对"。这个二进制把模型那一格换成一个会**发出工具调用**
//! 的 HTTP 端点，于是 serve + 编排 + 执行器 + 工具 + 审批 + 沙箱全都能真跑一遍，
//! 全程离线、不花钱、可重复。
//!
//! 它不是 mock 引擎的重复品：mock 引擎换了 planner/runtime/reviewer 三件套，
//! 这里三件套都是真的，被换掉的只有最外面那一格 HTTP 应答。所以能测出
//! 请求体形状、协议往返、参数解析、工具循环这些"接缝"。
//!
//! 用法：
//!   1) cargo run --bin fakellm            （监听 127.0.0.1:7999）
//!   2) 另开一个终端：
//!      HARNESS_LLM_MODEL=fake \
//!      HARNESS_LLM_BASE_URL=http://127.0.0.1:7999/v1 \
//!      cargo run --bin serve
//!   3) node tools/e2e-tools.mjs           （一条命令把上面两步和校验都做了）
//!
//! 诊断开关：`HARNESS_FAKE_DUMP=<文件>` 会把每条请求的 user 原文追加进去。
//! `tools/e2e-session.mjs` 靠它证明"上一轮真的进了这一轮的 prompt"，
//! `tools/e2e-clarify.mjs` 靠它证明"用户那句回答真的进了第二次拆解"。
//!
//! 追问剧本的触发条件：用户输入里带 `[[ask]]`，且还不含"用户的回答是"
//! （即这确实是第一次拆）。这样同一条链能分别验证"问了"和"问了之后按答案拆了"。

use std::net::SocketAddr;

use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

const PORT: u16 = 7999;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let app = Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat));

    let port: u16 = std::env::var("HARNESS_FAKE_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(PORT);
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse()?;
    tracing::info!("假模型端点：http://{addr}/v1（剧本写死，会真的调用工具）");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn models() -> Json<Value> {
    // 多个模型是刻意的：设置页要验证"连上之后自动列出可选模型"，
    // 只给一个的话看不出下拉框到底有没有真的读到清单。
    Json(json!({"object":"list","data":[
        {"id":"fake","object":"model"},
        {"id":"fake-chat-8b","object":"model"},
        {"id":"fake-embed","object":"model"}
    ]}))
}

/// 按 system prompt 分派。**不按调用顺序** —— 两个根任务会并行，
/// 顺序分派会时不时把写手的答复喂给研究员，然后测试偶尔红偶尔绿。
async fn chat(Json(body): Json<Value>) -> Json<Value> {
    let system = body["messages"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["role"] == "system"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or("")
        .to_string();

    // 已经回过工具结果了吗？有就说明这一轮该收尾交付了
    let has_tool_result = body["messages"]
        .as_array()
        .map(|m| m.iter().any(|x| x["role"] == "tool"))
        .unwrap_or(false);
    let tools_offered = body["tools"]
        .as_array()
        .map(|a| !a.is_empty())
        .unwrap_or(false);

    dump(kind_of(&system), &body);

    if system.contains("记忆整理员") {
        // 整理轮剧本。默认回 NOOP（"没候选时不该动数据"），`HARNESS_FAKE_TIDY=1`
        // 时对第一个候选给一个合并 —— e2e 用它证明"相似两条 → 合成一条 + 有流水"。
        let tidy_on = std::env::var("HARNESS_FAKE_TIDY")
            .map(|v| v.trim() == "1")
            .unwrap_or(false);
        if !tidy_on {
            return reply("{\"decisions\":[]}", None);
        }
        let text = std::env::var("HARNESS_FAKE_TIDY_TEXT")
            .unwrap_or_else(|_| "合并后的一条事实".to_string());
        let body = json!({
            "decisions": [{
                "id": 1,
                "action": "replace",
                "text": text,
                "reason": "两条说的是同一件事"
            }]
        });
        return reply(&body.to_string(), None);
    }
    if system.contains("意图验收器") {
        // `HARNESS_FAKE_INTENT=met|gap|error`：
        // - met   → 汇报里不该出现「还差」
        // - gap   → 汇报必须带具体缺口，任务状态不许被改
        // - error → 判定失败必须退成 unknown，绝不能被当成"已解决"
        //
        // 默认 met：别的 e2e 脚本不设这个开关时，不该被塞一句「还差」污染断言。
        let mode = std::env::var("HARNESS_FAKE_INTENT").unwrap_or_else(|_| "met".into());
        let text = match mode.trim() {
            "gap" => r#"{"verdict":"gap","reason":"少一样东西","missing":["没给出价格"]}"#,
            "error" => "这是坏掉的 JSON，不是判定",
            _ => r#"{"verdict":"met","reason":"交付里确实有结果，可以直接用"}"#,
        };
        return reply(text, None);
    }
    if system.contains("任务拆解模块") {
        // 剧本：带 [[ask]] 标记、且这一轮还没被"封口" → 先反问一句。
        //
        // 坑（真踩过）：编排器第二次拆解时是 `format!("{user_input}\n\n...")`，
        // **把用户原话原样带进去**，所以 `[[ask]]` 在第二次 prompt 里依然在。
        // 只判"有没有出现答案"是不够的：等超时那条路径没有答案字样，
        // 假模型就会再问一次，编排器按硬上限报错收尾 —— 端到端表现为
        // "整轮超时跑不完"，看着像产品 bug，其实是替身没模拟真模型读懂了
        // 「不要再问」。两条封口令都写着「直接拆图」，拿它当"已问过"的判据。
        let user = body["messages"]
            .as_array()
            .and_then(|m| m.iter().rev().find(|x| x["role"] == "user"))
            .and_then(|x| x["content"].as_str())
            .unwrap_or("");
        let already_asked = user.contains("直接拆图") || user.contains("用户的回答是");
        // 拆解 prompt 第一条 user 消息就是用户原话 —— 记下来给写手用
        if !already_asked {
            remember_topic(user);
        }
        if user.contains("[[ask]]") && !already_asked {
            return reply(ASK, None);
        }
        return reply(&plan_text(user), None);
    }
    if system.contains("验收模块") {
        // `HARNESS_FAKE_REJECT=N`：前 N 次**首次尝试**的软评审打回，之后恒过。
        // `tools/e2e-patterns.mjs` 靠它验证错误模式链路（打回→聚类→沉淀→注入）。
        //
        // 两个坑（真踩过）：
        // 1. 只数调用次数的话，单任务连吃 N 次打回就把 attempts（3）耗尽直接
        //    Failed —— 3 条打回全攒在同一轮，门槛阴性对照（2 条不沉淀）永远测不到。
        //    所以只打回**首次尝试**：第二次评审的 user prompt 里有
        //    「上一版被指出过这些问题」标记（attempt>1 且带 prior_issues 才注入），
        //    见到它就放行。这样打回按任务摊开，能跨轮积累。
        // 2. 三条措辞**同型不同词**（共享周报/进度 bigram，pairwise Dice < 0.8）
        //    —— 拷贝堆会被质的门槛拦下，剧本措辞必须绕开这个坑。
        if let Ok(n) = std::env::var("HARNESS_FAKE_REJECT") {
            if let Ok(n) = n.parse::<usize>() {
                let is_retry = body["messages"]
                    .as_array()
                    .and_then(|m| m.iter().rev().find(|x| x["role"] == "user"))
                    .and_then(|x| x["content"].as_str())
                    .map(|u| u.contains("上一版被指出过这些问题"))
                    .unwrap_or(false);
                if !is_retry {
                    static REJECT_DONE: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    let i = REJECT_DONE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i < n {
                        const MSGS: [&str; 4] = [
                            "成稿里没写进度百分比",
                            "成稿缺少进度百分比数据",
                            "成稿的进度百分比没有列出来",
                            "成稿漏了进度百分比这一栏",
                        ];
                        let body = json!({
                            "score": 55,
                            "rationale": "交付物缺关键数据，先补再交",
                            "issues": [{
                                "severity": "major",
                                "message": MSGS[i % MSGS.len()],
                            }],
                        });
                        return reply(&body.to_string(), None);
                    }
                }
            }
        }
        if std::env::var("HARNESS_FAKE_APPLIED").is_ok() {
            // `HARNESS_FAKE_APPLIED=1`：把评审 prompt 里注入的经验照单回答 ——
            // 第一条说"用上了"、其余说"没用上"，并给第一条一句依据。
            // `tools/e2e-lessons.mjs` 靠它验证 adopted 的三种取值（1 / 0 / NULL）。
            let user = body["messages"]
                .as_array()
                .and_then(|m| m.iter().rev().find(|x| x["role"] == "user"))
                .and_then(|x| x["content"].as_str())
                .unwrap_or("");
            if let Some(body) = review_with_applied(user) {
                return reply(&body, None);
            }
        }
        return reply(REVIEW, None);
    }
    // 执行岗按**任务内容**分流，不按岗位名：岗位表是用户可改的（写手并进了文件
    // 助手），名字靠不住，但 mock 剧本的任务标题是稳定的（取证 / 成稿 / 核对）。
    // 只认「## 任务」小节第一行的标题 —— 群聊动态里同伴的任务标题也会带这些词
    // （成稿任务的标题就含「成稿」二字），全篇 contains 会认错人。
    // 成稿的判断必须放在取证之前 —— 成稿的 goal 里也写着「取证材料」。
    let first_user = body["messages"]
        .as_array()
        .and_then(|m| m.iter().find(|x| x["role"] == "user"))
        .and_then(|x| x["content"].as_str())
        .unwrap_or("");
    let task_title = first_user
        .strip_prefix("## 任务\n")
        .and_then(|rest| rest.lines().next())
        .unwrap_or("");
    if task_title.contains("成稿") || system.contains("你是「写手」") {
        // 写盘要过审批 —— e2e 里这一步会真的弹一次卡片。
        // HARNESS_FAKE_WRITER_ASK=1：先调 ask_user 问人，收到答案再写盘 ——
        // 这是「执行途中追问」端到端（e2e-exec-ask）的替身剧本。
        // 坑（真踩过）：超时文案回来后如果继续走"还没写盘"分支，写手会
        // 无限 fs.write 直到轮次用尽、交付为空 —— 替身必须模拟**真模型读懂
        // 「别重试、按假设继续」**：不管答案是"用户回答：…"还是"没人回答…"，
        // 问过一次之后就落盘一次，然后收尾交付。
        let want_ask = std::env::var("HARNESS_FAKE_WRITER_ASK")
            .map(|v| v.trim() == "1")
            .unwrap_or(false);
        let tool_results: Vec<&Value> = body["messages"]
            .as_array()
            .map(|m| m.iter().filter(|x| x["role"] == "tool").collect())
            .unwrap_or_default();
        let wrote_file = tool_results.iter().any(|t| {
            t["content"]
                .as_str()
                .map(|c| c.contains("out.md（"))
                .unwrap_or(false)
        });
        // 剧本骨架：问（可选）→ 写一次 → 交付。**写过或被拒过都必须收尾**：
        // 审批被拒/被取消时再重写，会挂出第二张没人点的审批单，
        // 整轮悬到 180s 超时 —— e2e-cancel 的「run.cancelled 终态」就是这么等丢的（真踩过）。
        return if tools_offered && want_ask && tool_results.is_empty() {
            tool_call(
                "ask_user",
                json!({
                    "question": "两份材料的结论方向相反，交付以哪份为准？",
                    "hint": "写错方向整篇要重做"
                }),
            )
        } else if tools_offered && tool_results.is_empty() {
            tool_call(
                "fs.write",
                json!({"path": "out.md", "content": "结论：谨慎乐观（来自 fakellm 的演示稿）"}),
            )
        } else if tools_offered && want_ask && tool_results.len() == 1 && !wrote_file {
            // 问完了（答了或没人答）→ 现在写盘
            tool_call(
                "fs.write",
                json!({"path": "out.md", "content": "结论：谨慎乐观（来自 fakellm 的演示稿）"}),
            )
        } else {
            reply(&write_out(), None)
        };
    }
    if task_title.contains("取证")
        || system.contains("你是「文件助手」")
        || system.contains("你是「研究员」")
    {
        // `HARNESS_FAKE_SHELL_CMD=<命令>`：让取证岗的第一次工具调用走 shell.exec。
        // `tools/e2e-shell-rollback.mjs` 用它验证"命令改的盘也能通过 /api/rollback 撤回来"，
        // 这是唯一一条能覆盖「真 HTTP 服务 + 真工具 + 真快照 + 真磁盘」的路径。
        // 名字跟着默认岗位表走；「研究员」留着是给旧 dump 分类兜底。
        let shell_cmd = std::env::var("HARNESS_FAKE_SHELL_CMD").ok();
        return if tools_offered && !has_tool_result {
            match shell_cmd {
                Some(c) if !c.trim().is_empty() => tool_call("shell.exec", json!({"command": c})),
                _ => tool_call("fs.list", json!({"path": "."})),
            }
        } else {
            reply(RESEARCH_OUT, None)
        };
    }
    if task_title.contains("核对") || system.contains("你是「审校」") {
        return reply(CHECK_OUT, None);
    }
    reply(
        "{\"summary\":\"（fakellm 不认识的 prompt）\",\"artifacts\":[]}",
        None,
    )
}

/// 按 system prompt 认这是哪一路调用。只用于诊断落盘时的分类。
/// 名字跟着岗位表走（用户可改），所以这里认的是**默认岗位名**——
/// 改过名字的团队会落到 "other"，只影响诊断分类，不影响流程。
fn kind_of(system: &str) -> &'static str {
    if system.contains("记忆整理员") {
        "tidy"
    } else if system.contains("意图验收器") {
        "intent"
    } else if system.contains("任务拆解模块") {
        "plan"
    } else if system.contains("验收模块") {
        "review"
    } else if system.contains("你是「文件助手」")
        || system.contains("你是「浏览器助手」")
        || system.contains("你是「研究员」")
    {
        "researcher"
    } else if system.contains("你是「写手」") {
        "writer"
    } else if system.contains("你是「审校」") || system.contains("你是「执行助手」") {
        "checker"
    } else {
        "other"
    }
}

/// 把收到的 prompt 原样追加到 `HARNESS_FAKE_DUMP` 指向的文件（一行一条 JSON）。
///
/// 为什么需要它：多轮对话里最容易被"看起来对"蒙过去的一环就是**历史到底有没有
/// 进到 planner 的 prompt 里**。事件流、会话表、界面都能显示上一轮，而模型可能
/// 一个字的上下文都没拿到。只有模型自己收到的原文能回答这个问题。
///
/// 除了最后一条 user，还会把**全部 tool 消息**也记下来（截断到 400 字）：
/// e2e-exec-ask 靠它证明「用户的回答作为工具结果真的回到了写手手上」——
/// 答案在 role=tool 的消息里，永远不可能出现在 user 字段（真踩过：只记 user
/// 导致断言怎么改都是红的，白白怀疑了一遍 runtime）。
///
/// `system` 也要记：长期事实（env/project）是拼进 system prompt 的，
/// 只记 user 的话「事实到底有没有进 prompt」永远只能靠猜。
///
/// 默认不开：正常跑的时候把每条 prompt 写盘既慢又是隐私负担。
fn dump(kind: &str, body: &Value) {
    let Ok(path) = std::env::var("HARNESS_FAKE_DUMP") else {
        return;
    };
    let user = body["messages"]
        .as_array()
        .and_then(|m| m.iter().rev().find(|x| x["role"] == "user"))
        .and_then(|x| x["content"].as_str())
        .unwrap_or("");
    let clip = |s: &str| s.chars().take(400).collect::<String>();
    let system = body["messages"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["role"] == "system"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");
    let tool_msgs: Vec<Value> = body["messages"]
        .as_array()
        .map(|m| {
            m.iter()
                .filter(|x| x["role"] == "tool")
                .map(|x| {
                    json!({
                        "tool_call_id": x["tool_call_id"],
                        "content": clip(x["content"].as_str().unwrap_or("")),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let line = json!({
        "kind": kind,
        "user": user,
        "system": system,
        "tools": tool_msgs
    })
    .to_string()
        + "\n";
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        // 写不进去不该让模型调用失败：这是诊断通道，不是业务通道
        let _ = f.write_all(line.as_bytes());
    }
}

fn reply(text: &str, tool_calls: Option<Value>) -> Json<Value> {
    let mut msg = json!({"role":"assistant","content":text});
    if let Some(tc) = tool_calls {
        msg["tool_calls"] = tc;
        // 协议要求：要调工具时 content 为 null
        msg["content"] = Value::Null;
    }
    Json(json!({
        "id": "chatcmpl-fake",
        "object": "chat.completion",
        "model": "fake",
        "choices": [{"index":0, "message": msg, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 120, "completion_tokens": 60, "total_tokens": 180}
    }))
}

fn tool_call(name: &str, args: Value) -> Json<Value> {
    reply(
        "",
        Some(json!([{
            "id": "call_fake_1",
            "type": "function",
            "function": {"name": name, "arguments": args.to_string()}
        }])),
    )
}

/// 追问剧本。options 故意给两个，用来验"点选项直接当答案"这条路
const ASK: &str = r#"{
  "question": "这批资料是指哪个季度的？",
  "hint": "季度不同，结论会差很远，我不替你猜",
  "options": ["2026 Q1", "2026 Q2"]
}"#;

const PLAN: &str = r#"{
  "rationale": "先看清楚工作区里有什么，再成稿",
  "tasks": [
    {"key":"research","title":"取证：工作区现状","goal":"列一遍工作区里已有的材料",
     "assignee":"files","deps":[],
     "acceptance":[{"id":"r1","kind":"hard","check":"nonempty"},
                   {"id":"r2","kind":"soft","check":"说明了材料里有什么，没有编造","weight":1.0}]},
    {"key":"draft","title":"成稿：把结论落盘","goal":"把结论写进 out.md 并交付摘要",
     "assignee":"files","deps":["research"],
     "acceptance":[{"id":"d1","kind":"hard","check":"minChars:10"},
                   {"id":"d2","kind":"soft","check":"结论明确、不含材料外的判断","weight":2.0}]}
  ]
}"#;

const REVIEW: &str = r#"{"score":92,"rationale":"结构清楚，结论有依据","issues":[]}"#;

/// 评审剧本的「经验采纳」版：从 prompt 的「## 本轮注入的经验」段里读出
/// `- [id] 正文` 行，第一条回 applied=true（带一句依据），其余回 false。
///
/// 为什么让替身这么答：adopted 的三种取值都要有真实写入路径才能被断言 ——
/// 1（第一条）、0（其余）、NULL（这轮没注入的那些行，替身压根不提）。
/// 如果替身只答"全 true"，`false` 写入分支就永远没有端到端覆盖。
fn review_with_applied(user: &str) -> Option<String> {
    let head = user.find("## 本轮注入的经验")?;
    let tail = user[head..].split("## ").nth(1).unwrap_or(&user[head..]);
    let mut ids: Vec<String> = Vec::new();
    for line in tail.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("- [") else {
            continue;
        };
        let Some(end) = rest.find(']') else { continue };
        let id = rest[..end].trim();
        if !id.is_empty() {
            ids.push(id.to_string());
        }
    }
    if ids.is_empty() {
        return None;
    }
    let applied: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            if i == 0 {
                json!({"id": id, "applied": true, "evidence": "交付里照着它做了"})
            } else {
                json!({"id": id, "applied": false})
            }
        })
        .collect();
    Some(
        json!({
            "score": 92,
            "rationale": "结构清楚，结论有依据",
            "issues": [],
            "applied": applied,
        })
        .to_string(),
    )
}

/// 拆解剧本（可能带 `remember[]`）。
///
/// `HARNESS_FAKE_REMEMBER=1` 时，把用户句子里「记住：」后面的内容当成
/// 模型主动写下的长期事实回吐。这条剧本存在的理由：`e2e-memory` 要验证的是
/// **模型 → plan.remember → 落库 → 下一轮 prompt** 整条链，
/// 而不是人手打 `/api/memories`（后者只证明接口通，证明不了模型写记忆这条链路）。
///
/// 故意不做任何过滤：一次性语境也原样吐出去，让服务端自己的 `vet` 去拦 ——
/// 替身替模型犯错，才能测到"模型犯错时系统还兜不兜得住"。
fn plan_text(user: &str) -> String {
    let on = std::env::var("HARNESS_FAKE_REMEMBER")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    if !on {
        return PLAN.to_string();
    }
    let Some(idx) = user.find("记住：") else {
        return PLAN.to_string();
    };
    let raw = user[idx + "记住：".len()..]
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    if raw.is_empty() {
        return PLAN.to_string();
    }
    let text: String = raw.chars().take(120).collect();
    let kind = if text.contains("项目") {
        "project"
    } else {
        "env"
    };
    let mut v: Value = serde_json::from_str(PLAN).unwrap_or_else(|_| json!({"tasks": []}));
    v["rationale"] = json!("先记一条事实，再干活");
    v["remember"] = json!([{
        "kind": kind,
        "text": text,
        "why": "用户在指令里明确要求记住"
    }]);
    v.to_string()
}
const RESEARCH_OUT: &str = r#"{"summary":"工作区根目录下没有可读材料，因此结论只能基于任务本身。",
  "artifacts":[{"label":"目录清单","kind":"text","value":"根目录为空"}]}"#;

const CHECK_OUT: &str = r#"{"summary":"核对通过：结论与材料一致，未发现无依据的数字。",
  "artifacts":[{"label":"核对项","kind":"text","value":"结论一致性"}]}"#;

/// 拆解阶段见到的本轮主题。写手收尾时把它带进 summary ——
/// 真实场景里不同轮做不同事，产出摘要天然不同；写死的三条常量
/// 会让每一轮的经验 80% 内容雷同，近似判重把它们并成一条，
/// 端到端「三轮各留一条」的断言就塌了（真踩过）。
static LAST_TOPIC: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn remember_topic(user: &str) {
    let topic: String = user.lines().next().unwrap_or("").chars().take(24).collect();
    *LAST_TOPIC.lock().unwrap() = topic;
}

fn current_topic() -> String {
    LAST_TOPIC.lock().unwrap().clone()
}

/// 写手收尾稿。summary 带上本轮主题，让每轮的经验内容互不相同。
fn write_out() -> String {
    format!(
        r#"{{"summary":"结论已写入工作区文件 out.md：谨慎乐观（本轮主题：{}）。",
  "artifacts":[{{"label":"落盘文件","kind":"text","value":"out.md"}}]}}"#,
        current_topic()
    )
}
