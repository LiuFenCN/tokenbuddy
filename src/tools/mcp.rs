//! MCP 工具适配层。
//!
//! 模型只看到两个入口：
//! - `mcp.list`：列出全部 MCP 服务器和已发现的工具；
//! - `mcp.call.<server>`：调用某台服务器上的工具。
//!
//! 每个服务器单独一个工具，是为了让风险等级跟着服务器走：只读服务器不弹审批，
//! 可能写外部状态的服务器仍走审批。

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::core::mcp::{self, McpServerConfig};
use crate::domain::entity::RiskLevel;
use crate::tools::{Tool, ToolContext, ToolOutcome};

pub struct McpListTool;

impl Tool for McpListTool {
    fn name(&self) -> &str {
        "mcp.list"
    }

    fn description(&self) -> &str {
        "列出本机 MCP 服务器、启停状态、传输方式和已发现的工具。不会暴露 env/header 的值。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "server": {"type": "string", "description": "只看某一台服务器，留空看全部"},
                "include_schemas": {"type": "boolean", "description": "是否附带每个工具的参数 schema"}
            },
            "additionalProperties": false
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let only = args
                .get("server")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            let schemas = args
                .get("include_schemas")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let configs = mcp::load_configs();
            let cache = mcp::load_cache();
            let rows: Vec<Value> = configs
                .iter()
                .filter(|c| only.map(|s| s == c.name).unwrap_or(true))
                .map(|c| {
                    let tools = cache.servers.get(&c.name).cloned().unwrap_or_default();
                    json!({
                        "name": c.name,
                        "description": c.description,
                        "transport": c.transport,
                        "command": c.command,
                        "args": c.args,
                        "cwd": c.cwd,
                        "url": c.url,
                        "enabled": c.enabled,
                        "status": c.status,
                        "family": c.family,
                        "source": c.source,
                        "disabled_reason": c.disabled_reason,
                        "tool_count": tools.len(),
                        "tools": tools.iter().map(|t| {
                            let mut row = json!({"name": t.name, "description": t.description});
                            if schemas {
                                row["input_schema"] = t.input_schema.clone();
                            }
                            row
                        }).collect::<Vec<_>>(),
                        "env_keys": c.env.keys().collect::<Vec<_>>(),
                        "header_keys": c.headers.keys().collect::<Vec<_>>(),
                    })
                })
                .collect();
            if rows.is_empty() {
                if let Some(s) = only {
                    return ToolOutcome::err(format!("没有叫 `{s}` 的 MCP 服务器"));
                }
            }
            ToolOutcome::ok(
                serde_json::to_string_pretty(&json!({"servers": rows, "count": rows.len()}))
                    .unwrap_or_else(|_| "{}".into()),
            )
        })
    }
}

pub struct McpCallTool {
    cfg: McpServerConfig,
    full_name: String,
    description: String,
    tool_names: Vec<String>,
}

impl McpCallTool {
    pub fn new(cfg: McpServerConfig) -> Self {
        let tool_names = mcp::cached_tools(&cfg.name)
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>();
        let full_name = format!("mcp.call.{}", cfg.name);
        let description = if tool_names.is_empty() {
            format!(
                "调用 MCP 服务器 `{}` 上的工具。先调用 `mcp.list` 查看它有哪些工具和参数。",
                cfg.name
            )
        } else {
            format!(
                "调用 MCP 服务器 `{}` 上的工具。当前已发现：{}。先用 `mcp.list` 看参数，再调用。",
                cfg.name,
                tool_names.join("、")
            )
        };
        Self {
            cfg,
            full_name,
            description,
            tool_names,
        }
    }
}

impl Tool for McpCallTool {
    fn name(&self) -> &str {
        &self.full_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        let mut tool_prop = json!({
            "type": "string",
            "description": "要调用的 MCP 工具名，来自 mcp.list"
        });
        if !self.tool_names.is_empty() {
            tool_prop["enum"] = json!(self.tool_names);
        }
        json!({
            "type": "object",
            "properties": {
                "tool": tool_prop,
                "arguments": {
                    "type": "object",
                    "description": "传给该工具的参数对象，按 mcp.list 返回的 input_schema 填",
                    "default": {}
                }
            },
            "required": ["tool"],
            "additionalProperties": false
        })
    }

    fn risk(&self) -> RiskLevel {
        mcp::risk_of(&self.cfg)
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let tool = match args.get("tool").and_then(|v| v.as_str()) {
                Some(s) if !s.trim().is_empty() => s.trim().to_string(),
                _ => return ToolOutcome::err("必须给 `tool`，例如 `read_file`"),
            };
            let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if !arguments.is_object() {
                return ToolOutcome::err("`arguments` 必须是 JSON 对象");
            }
            match mcp::call_tool(&self.cfg, &tool, arguments).await {
                Ok(resp) if mcp::is_error(&resp) => ToolOutcome::err(format!(
                    "MCP 工具 `{tool}` 返回错误：{}",
                    mcp::result_text(&resp)
                )),
                Ok(resp) => ToolOutcome::ok(mcp::result_text(&resp)),
                Err(e) => ToolOutcome::err(format!("调用 MCP `{}` 失败：{e}", self.cfg.name)),
            }
        })
    }
}

pub fn call_tools_for(server: &str) -> Option<Arc<dyn Tool>> {
    let cfg = mcp::find_config(server)?;
    if matches!(cfg.transport.as_str(), "internal" | "connector") {
        return None;
    }
    Some(Arc::new(McpCallTool::new(cfg)) as Arc<dyn Tool>)
}
