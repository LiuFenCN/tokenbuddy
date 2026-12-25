//! 工具层。
//!
//! 模型「能动手」之后，风险从"说错话"变成"做错事"。所以这一层的设计原则
//! 和能力设计是同一件事：
//!
//! - **风险分级写死在工具自己身上**，不写在 prompt 里。模型说"这个操作很安全"不算数。
//! - **审批由 [`ToolRegistry`] 统一拦**，工具自己不能决定"我不需要审批"。
//!   一处判断，不可能漏。
//! - **工具结果必须是模型能读懂的人话**。塞一个裸 JSON 错误对象回去，
//!   模型会当成数据继续往下推理，而不是意识到自己搞错了。
//! - **所有文件路径都过沙箱**。工具拿不到 `&Path`，只能拿 `Workspace`，
//!   所以"直接拼一个路径"这种写法在这里编译不过。

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::core::llm::{ToolCallReq, ToolSpec};
use crate::domain::entity::RiskLevel;
use crate::domain::event::{ApprovalDecision, ApprovalKind, ToolCallPhase};
use crate::runtime::Emitter;
use crate::store::ApprovalRuleRow;

pub mod ask_user;
pub mod browser;
pub mod browser_act;
pub mod deliverables;
#[cfg(windows)]
pub mod desktop;
pub mod external_read;
pub mod fs;
pub mod http;
pub mod http_download;
pub mod kb;
pub mod ledger;
pub mod work;
pub mod mcp;
pub mod notes;
pub mod plan;
pub mod recon;
pub mod sandbox;
pub mod search;
pub mod shell;
pub mod weather;
#[cfg(windows)]
pub mod win_job;

pub use sandbox::{SandboxError, Workspace};

/// 工具执行完给模型看的结果。
pub struct ToolOutcome {
    pub ok: bool,
    /// 人话。成功时说"拿到了什么"，失败时说"错在哪、可以怎么改"
    pub content: String,
    /// 用户明确拒绝了这次操作。它和"工具坏了"不是一回事：
    /// 任务应该按用户意愿收尾，而不是换个参数再弹一次审批。
    pub denied: bool,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        ToolOutcome {
            ok: true,
            content: content.into(),
            denied: false,
        }
    }
    pub fn err(content: impl Into<String>) -> Self {
        ToolOutcome {
            ok: false,
            content: content.into(),
            denied: false,
        }
    }
    pub fn denied(content: impl Into<String>) -> Self {
        ToolOutcome {
            ok: false,
            content: content.into(),
            denied: true,
        }
    }
}

/// 工具执行上下文。**全部用 `Arc` 持有**，不带生命周期 ——
/// 工具常常要在 `await`（等审批、等 HTTP）前后都用到它，
/// 引用活不过 await 点，带了生命周期就写不出这类工具。
#[derive(Clone)]
pub struct ToolContext {
    pub ws: Arc<Workspace>,
    pub emit: Emitter,
    /// 这一轮选中的项目目录（工作区内的相对路径）。
    /// 只有 `shell.exec` 用它当 cwd；fs.* 仍以工作区为根，
    /// 这样项目只是"从哪里动手"，不会把沙箱边界拆掉。
    pub project: Option<String>,
    /// 当前任务要达成什么。给 `fs.write` 这类工具做“交付完整性”检查：
    /// 用户点名要来源，文件正文里就必须真的有 URL，而不是只在聊天里说。
    pub task_goal: Option<String>,
    /// 这一轮的停止信号。等待型工具（ask_user、审批）要能被它唤醒，
    /// 否则用户点“停止”后界面还会卡在工具里。
    pub cancel: crate::core::cancel::CancelToken,
    /// 这一轮属于哪个会话。`update_plan` 靠它认领待办文件；其他工具不用。
    pub session: Option<String>,
    /// 计划板。`None` = 没接（demo / 单测 / 一次性任务），`update_plan` 会明说登记不了。
    pub plan: crate::core::plan::PlanSlot,
    /// 当前执行器所属部门。工单/台账的归属由装配填进来，模型不用猜。
    pub dept: String,
    /// 当前执行器是谁（agent id）。工单的"谁登记/谁收单"要落到人，
    /// 再经账号表翻译成姓名 —— 模型改不了这个字段。
    pub agent: String,
}

pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    /// 给模型看的用途说明。含糊的说明会让它选错工具，不是措辞问题，是行为问题
    fn description(&self) -> &str;
    /// JSON Schema
    fn parameters(&self) -> Value;
    fn risk(&self) -> RiskLevel;

    /// 这个工具是否自带**本机原生确认**，跳过 Web/自动审批通道。
    ///
    /// 只给 Windows 桌面输入这类「远程页面/托管模式不能代批」的动作使用。
    /// 即便返回 true，持久化的拒绝规则仍然先生效；持久化的「始终允许」不会
    /// 绕过工具内部的本地确认。
    fn local_approval(&self) -> bool {
        false
    }
    /// 能不能和同一批里的只读工具**同时**执行。
    ///
    /// 默认 false，是刻意的：写文件、跑命令、改状态、要审批的工具一旦并发，
    /// 副作用顺序就没法保证。只有确定"读了也不会改变任何东西"的工具才覆盖成 true。
    /// 并发时结果仍按模型给出的**原始顺序**回填，不是按完成先后。
    fn supports_parallel(&self) -> bool {
        false
    }
    /// 审批之前的确定性预检：只做"不看也会被拒"的检查，避免用户先点一次批准、
    /// 工具再因为缺来源/超长之类打回，下一轮又弹同一张审批。
    ///
    /// 失败返回 `Some(错误结果)`；`None` = 可以进入审批/执行。
    fn precheck(&self, _args: &Value, _cx: &ToolContext) -> Option<ToolOutcome> {
        None
    }
    /// `args` 传值：工具参数很小，clone 一次换来的是「工具内部可以自由 await」
    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome>;
}

pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
    ws: Arc<Workspace>,
}

impl ToolRegistry {
    pub fn new(ws: Arc<Workspace>) -> Self {
        ToolRegistry {
            tools: Vec::new(),
            ws,
        }
    }

    /// 默认工具集。刻意**只给基础能力** —— 工具越多，模型选错的概率越高，
    /// 而选错的代价是白烧一轮 token（还可能触发一次没必要的审批）。
    pub fn default_set(ws: Arc<Workspace>) -> Self {
        let mut r = ToolRegistry::new(ws);
        r.register(Arc::new(fs::ListTool));
        r.register(Arc::new(fs::ReadTool));
        r.register(Arc::new(fs::WriteTool));
        r.register(Arc::new(fs::EditTool));
        r.register(Arc::new(fs::PatchTool));
        r.register(Arc::new(fs::UndoTool));
        r.register(Arc::new(weather::WeatherTodayTool::new()));
        r.register(Arc::new(http::HttpGetTool::new()));
        r.register(Arc::new(http_download::HttpDownloadTool::new()));
        r.register(Arc::new(search::WebSearchTool::new()));
        r.register(Arc::new(browser::HeadlessBrowserTool::new()));
        r.register(Arc::new(browser_act::HeadlessBrowserActTool));
        r.register(Arc::new(shell::ShellTool::new()));
        r.register(Arc::new(mcp::McpListTool));
        r.register(Arc::new(plan::UpdatePlanTool));
        r.register(Arc::new(ledger::RecordUpdateTool));
        r.register(Arc::new(ledger::EntityQueryTool));
        r.register(Arc::new(kb::KbAddTool));
        r.register(Arc::new(kb::KbSearchTool));
        r.register(Arc::new(work::WorkAddTool));
        r.register(Arc::new(work::WorkDoneTool));
        r.register(Arc::new(work::WorkListTool));
        #[cfg(windows)]
        {
            r.register(Arc::new(desktop::DesktopWindowsTool));
            r.register(Arc::new(desktop::DesktopObserveTool));
            r.register(Arc::new(desktop::DesktopActTool));
        }
        r
    }

    pub fn register(&mut self, t: Arc<dyn Tool>) -> &mut Self {
        self.tools.push(t);
        self
    }

    /// 把本轮能力清单里的 `mcp.call.<server>` 变成真的工具。
    /// 每个服务器单独一个入口，风险跟着服务器配置走。
    pub fn register_mcp_calls(&mut self, names: &[&str]) -> &mut Self {
        for name in names {
            let Some(server) = name.strip_prefix("mcp.call.") else {
                continue;
            };
            if self.tools.iter().any(|t| t.name() == *name) {
                continue;
            }
            if let Some(t) = mcp::call_tools_for(server) {
                self.tools.push(t);
            }
        }
        self
    }

    /// 按名字挑默认工具集的一个子集。
    ///
    /// 为什么不所有岗位都给全套：工具列表越长，模型选错的概率越高，
    /// 而选错的代价是白烧一轮 token，还可能撞上一次没必要的审批弹窗。
    /// 写手不需要 `http.get`，审校更不需要 `shell.exec`。
    pub fn scoped(ws: Arc<Workspace>, names: &[&str]) -> Self {
        let mut r = ToolRegistry::default_set(ws);
        r.tools.retain(|t| names.contains(&t.name()));
        r
    }

    pub fn workspace(&self) -> &Workspace {
        &self.ws
    }

    pub fn workspace_arc(&self) -> Arc<Workspace> {
        self.ws.clone()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .map(|t| ToolSpec {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            })
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name)
    }

    pub fn risk_of(&self, name: &str) -> Option<RiskLevel> {
        self.get(name).map(|t| t.risk())
    }

    /// 这个工具能不能和同一批里的别的工具同时跑。
    /// 查不到的工具返回 false（宁可串行，也不要并发一个来历不明的名字）。
    pub fn supports_parallel(&self, name: &str) -> bool {
        self.get(name).map(|t| t.supports_parallel()).unwrap_or(false)
    }

    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    /// 执行一次工具调用：查工具 → 解析参数 → （必要时）审批 → 执行 → 发事件。
    ///
    /// 这几步的顺序不能调：**先问人，再动手**。
    /// 反过来（先执行再补审批）在演示里看不出差别，在真实场景里就是事故。
    pub async fn execute(&self, call: &ToolCallReq, cx: &ToolContext) -> ToolOutcome {
        let Some(tool) = self.get(&call.name) else {
            // 未知工具不抛错：模型经常凭印象编名字，告诉它有哪些可用的比报错有用
            return ToolOutcome::err(format!(
                "没有叫 `{}` 的工具。当前可用：{}。请改用其中之一，或直接给出最终交付。",
                call.name,
                self.names().join("、")
            ));
        };

        let args: Value = match serde_json::from_str(&call.arguments) {
            Ok(v) => v,
            Err(e) => {
                return ToolOutcome::err(format!(
                    "参数不是合法 JSON（{e}）。你给的是：{}",
                    truncate(&call.arguments, 300)
                ))
            }
        };

        let risk = tool.risk();

        // 先做不需要人判断的预检：缺参数、缺来源、超长，这些就算批准了也写不进去。
        // 在审批之前挡掉，用户不会先批一次、再被同样的问题打回、再批第二次。
        if let Some(out) = tool.precheck(&args, cx) {
            return out;
        }

        // 高风险先过审批。注意 `title`/`detail` 要能让一个不了解上下文的人做判断 ——
        // 写「AI 想执行操作」等于逼人盲批，那是把审批做成橡皮图章
        if risk.requires_approval() {
            let identity = approval_identity(&call.name, &args);
            let deny_hit = persisted_deny_hit(cx, &call.name, &identity);
            if deny_hit {
                return ToolOutcome::denied(
                    "这个相同动作此前已被明确拒绝，因此没有再次执行；不要换个措辞重试同一动作。".to_string(),
                );
            }
            if tool.local_approval() {
                // 桌面输入等动作由工具自己弹本机原生确认窗。这里刻意**不查**
                // 持久化的「始终允许」、也**不走** Web/auto/steward 审批：
                // 远程令牌或托管模式不能代替坐在电脑前的人点确认。
                return Self::run_preapproved_tool(cx, call, risk, args, tool.as_ref()).await;
            }
            if persisted_allow_hit(cx, &call.name, &identity) {
                // 「始终允许」只对完全相同的工具 + 参数身份生效；仍不覆盖拒绝规则。
                return Self::run_preapproved_tool(cx, call, risk, args, tool.as_ref()).await;
            }

            let (title, detail) = describe_for_approval(&call.name, &args);
            let decision = match cx
                .emit
                .ask_approval(ApprovalKind::Tool, risk, &title, &detail, Some(&call.name), Some(&identity))
                .await
            {
                Ok(d) => d,
                Err(e) => {
                    return ToolOutcome::err(format!("审批通道出错，操作未执行：{e}"));
                }
            };
            if decision != ApprovalDecision::Approved {
                if decision == ApprovalDecision::Denied {
                    persist_deny(cx, &call.name, &identity);
                }
                return ToolOutcome::denied(
                    "用户没有批准这次操作，因此它没有执行。不要重试同一个操作；\
                     如果这个动作对完成任务是必需的，直接在交付里说明缺少它、以及为什么。"
                        .to_string(),
                );
            }
        }

        Self::run_preapproved_tool(cx, call, risk, args, tool.as_ref()).await
    }

    async fn run_preapproved_tool(
        cx: &ToolContext,
        call: &ToolCallReq,
        risk: RiskLevel,
        args: Value,
        tool: &dyn Tool,
    ) -> ToolOutcome {
        let tid = match cx.emit.tool_begin_with(&call.name, risk, Some(call.arguments.as_str())) {
            Ok(id) => id,
            // 事件发不出去说明真相源坏了，这时候继续执行是本末倒置
            Err(e) => return ToolOutcome::err(format!("无法记录这次工具调用，已中止：{e}")),
        };

        let started = crate::bus::now_ms();
        let out = tool.call(args.clone(), cx).await;
        let dur = (crate::bus::now_ms() - started).max(0) as u64;

        // 失败就把工具原话带进事件：没有这句，界面和日志只剩"某工具失败了"，
        // 事后谁也说不清当时到底卡在路径、参数还是权限。
        let why = if out.ok { None } else { Some(out.content.as_str()) };
        let _ = cx.emit.tool_end_with_reason(
            &tid,
            &call.name,
            risk,
            if out.ok { ToolCallPhase::End } else { ToolCallPhase::Failed },
            out.ok,
            dur,
            why,
        );

        out
    }
}

fn approval_identity(name: &str, args: &Value) -> String {
    match name {
        "shell.exec" => compact_ws(args["command"].as_str().unwrap_or_default()),
        "fs.write" => args["path"].as_str().unwrap_or_default().trim().to_string(),
        name if name.starts_with("mcp.call.") => {
            let server = name.trim_start_matches("mcp.call.");
            let tool = args["tool"].as_str().unwrap_or_default().trim();
            let raw = args["arguments"].to_string();
            let args_part = compact_json_args(&raw);
            if tool.is_empty() {
                server.to_string()
            } else {
                format!("{server}:{tool}:{args_part}")
            }
        }
        _ => compact_json_args(&args.to_string()),
    }
}

pub fn approval_rule_key(name: &str, identity: &str) -> String {
    format!("tool:{name}:{identity}")
}

/// 只支持 `*` 通配：`notes/*` 能匹配 `notes/keep.md`，不做完整正则，避免把审批规则写成可注入模式。
fn wildcard_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = text;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            let Some(remainder) = rest.strip_prefix(part) else {
                return false;
            };
            rest = remainder;
        } else if idx == parts.len() - 1 {
            if !rest.ends_with(part) {
                return false;
            }
        } else {
            let Some(pos) = rest.find(part) else {
                return false;
            };
            rest = &rest[pos + part.len()..];
        }
    }
    true
}

fn rule_matches(row: &ApprovalRuleRow, name: &str, identity: &str) -> bool {
    let tool_ok = row.tool_name == name || row.tool_name == "*";
    let identity_ok = row.identity == identity || wildcard_match(&row.identity, identity);
    tool_ok && identity_ok
}

fn persisted_rule_action(cx: &ToolContext, name: &str, identity: &str) -> Option<String> {
    if identity.is_empty() {
        return None;
    }
    let rules = cx
        .emit
        .with_store(|s| s.approval_rules())
        .unwrap_or_default();
    rules
        .iter()
        .find(|row| rule_matches(row, name, identity))
        .map(|row| row.action.clone())
}

fn persisted_deny_hit(cx: &ToolContext, name: &str, identity: &str) -> bool {
    persisted_rule_action(cx, name, identity).as_deref() == Some("deny")
}

fn persisted_allow_hit(cx: &ToolContext, name: &str, identity: &str) -> bool {
    persisted_rule_action(cx, name, identity).as_deref() == Some("allow_always")
}

fn persist_deny(cx: &ToolContext, name: &str, identity: &str) {
    if identity.is_empty() {
        return;
    }
    let now = crate::bus::now_ms();
    let row = ApprovalRuleRow {
        rule_key: approval_rule_key(name, identity),
        tool_name: name.to_string(),
        identity: identity.to_string(),
        action: "deny".into(),
        created_at: now,
        updated_at: now,
    };
    let _ = cx.emit.with_store(|s| {
        s.put_approval_rule(&row)?;
        let patch = crate::core::ledger::approval_rule_patch(
            &row.rule_key,
            &row.tool_name,
            &row.identity,
            &row.action,
        );
        crate::core::ledger::apply_change(
            s,
            "审批规则",
            &crate::core::ledger::approval_rule_entity_name(&row.tool_name, &row.identity),
            "设置为拒绝",
            &patch,
            Some("deny"),
            "run",
            "拒绝规则",
            "",
            None,
            now,
        )
    });
}

fn compact_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn compact_json_args(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() <= 500 {
        trimmed.to_string()
    } else {
        trimmed.chars().take(500).collect()
    }
}

/// 审批弹窗上写什么。
///
/// 判断标准只有一个：**一个不知道上下文的人能不能据此决定批不批**。
/// 写"AI 想执行一个操作"等于逼人盲批 —— 盲批比不批更危险，
/// 因为它会训练人养成"看到弹窗就点确定"的习惯。
fn describe_for_approval(name: &str, args: &Value) -> (String, String) {
    match name {
        "fs.write" => {
            let path = args["path"].as_str().unwrap_or("(未指定)");
            let content = args["content"].as_str().unwrap_or("");
            (
                format!("写入文件 {path}"),
                format!(
                    "将写入 {} 字节（约 {} 行）。{}",
                    content.len(),
                    content.lines().count(),
                    preview_block(content)
                ),
            )
        }
        "shell.exec" => {
            let cmd = args["command"].as_str().unwrap_or("(空命令)");
            let cwd = args["cwd"].as_str();
            (
                "执行命令".to_string(),
                match cwd {
                    Some(c) => format!("命令：{cmd}\n工作目录：{c}"),
                    None => format!("命令：{cmd}\n工作目录：工作区根目录"),
                },
            )
        }
        "mcp.list" => (
            "查看 MCP 服务器目录".to_string(),
            "只读取配置和工具清单，不会启动服务器。".to_string(),
        ),
        name if name.starts_with("mcp.call.") => {
            let server = name.trim_start_matches("mcp.call.");
            let tool = args["tool"].as_str().unwrap_or("(未指定)");
            (
                format!("调用 MCP 工具 {server} / {tool}"),
                format!(
                    "服务器：{server}\n工具：{tool}\n参数：{}",
                    truncate(&args["arguments"].to_string(), 400)
                ),
            )
        }
        other => (format!("执行 {other}"), truncate(&args.to_string(), 400)),
    }
}

fn preview_block(content: &str) -> String {
    let head: String = content.lines().take(6).collect::<Vec<_>>().join("\n");
    if content.lines().count() > 6 {
        format!("开头几行：\n{head}\n…")
    } else {
        format!("内容：\n{head}")
    }
}

pub(crate) fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    format!(
        "{}…（已截断，原文 {} 字）",
        s.chars().take(n).collect::<String>(),
        s.chars().count()
    )
}

/// 常用：把 `args["x"]` 取成字符串
pub(crate) fn str_arg(args: &Value, key: &str) -> Option<String> {
    args[key]
        .as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 便捷构造：一个 object schema，只列字段名与说明。
/// 工具的参数结构都很浅，没必要为每个工具手写一大坨 JSON Schema。
pub(crate) fn object_schema(props: &[(&str, &str, &str)], required: &[&str]) -> Value {
    let mut properties = serde_json::Map::new();
    for (name, ty, desc) in props {
        properties.insert(
            (*name).to_string(),
            json!({"type": ty, "description": desc}),
        );
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

#[cfg(test)]
mod approval_rule_match_tests {
    use super::*;

    #[test]
    fn wildcard_matches_path_prefix_and_suffix() {
        assert!(wildcard_match("notes/*", "notes/keep.md"));
        assert!(wildcard_match("*/keep.md", "notes/keep.md"));
        assert!(wildcard_match("notes/*.md", "notes/keep.md"));
        assert!(!wildcard_match("notes/*", "src/keep.md"));
        assert!(!wildcard_match("notes/*.md", "notes/keep.txt"));
        assert!(wildcard_match("exact:identity", "exact:identity"));
    }
}
