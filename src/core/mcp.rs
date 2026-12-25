//! MCP 服务器目录与最小客户端。
//!
//! 这里解决两件事：
//! - 统一保存所有 MCP 配置（stdio / HTTP / 平台内置），不再按项目拆目录；
//! - 真正做 initialize → tools/list → tools/call，而不是只弹一个“测试成功”。
//!
//! 当前连接策略是“每次调用起一个短连接”。对本地 stdio 服务器慢一点，但不需要
//! 维护子进程生命周期、崩溃重启和请求 ID 队列；等调用频率上来再换成常驻连接。

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::domain::entity::RiskLevel;

pub const MCP_PATH: &str = "data/mcp.json";
pub const MCP_CACHE_PATH: &str = "data/mcp-tools.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `stdio` / `http` / `internal` / `connector`
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// `read` / `local_write` / `external`
    #[serde(default)]
    pub risk: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// 人工可读状态：ok / broken / internal / connector
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub disabled_reason: Option<String>,
}

fn default_transport() -> String {
    "stdio".into()
}

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct McpToolCache {
    #[serde(default)]
    pub servers: BTreeMap<String, Vec<McpToolDef>>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct McpDiscovery {
    pub server_info: Value,
    pub protocol_version: Option<String>,
    pub tools: Vec<McpToolDef>,
}

pub fn load_configs() -> Vec<McpServerConfig> {
    std::fs::read_to_string(MCP_PATH)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<McpServerConfig>>(&s).ok())
        .unwrap_or_default()
}

pub fn save_configs(rows: &[McpServerConfig]) -> Result<(), String> {
    atomic_write(
        MCP_PATH,
        &serde_json::to_string_pretty(rows).map_err(|e| e.to_string())?,
    )
}

pub fn find_config(name: &str) -> Option<McpServerConfig> {
    load_configs().into_iter().find(|r| r.name == name)
}

pub fn load_cache() -> McpToolCache {
    std::fs::read_to_string(MCP_CACHE_PATH)
        .ok()
        .and_then(|s| serde_json::from_str::<McpToolCache>(&s).ok())
        .unwrap_or_default()
}

pub fn save_cache(cache: &McpToolCache) -> Result<(), String> {
    atomic_write(
        MCP_CACHE_PATH,
        &serde_json::to_string_pretty(cache).map_err(|e| e.to_string())?,
    )
}

pub fn cache_server(name: &str, tools: &[McpToolDef]) -> Result<(), String> {
    let mut cache = load_cache();
    cache.servers.insert(name.to_string(), tools.to_vec());
    cache.updated_at = Some(chrono::Local::now().to_rfc3339());
    save_cache(&cache)
}

pub fn cached_tools(name: &str) -> Vec<McpToolDef> {
    load_cache().servers.remove(name).unwrap_or_default()
}

pub fn remove_cache(name: &str) -> Result<(), String> {
    let mut cache = load_cache();
    cache.servers.remove(name);
    save_cache(&cache)
}

pub fn risk_of(cfg: &McpServerConfig) -> RiskLevel {
    match cfg.risk.as_deref().unwrap_or("") {
        "read" | "read_only" | "readonly" => RiskLevel::Read,
        "local_write" | "write" => RiskLevel::LocalWrite,
        _ => RiskLevel::ExternalSideEffect,
    }
}

pub async fn discover(cfg: &McpServerConfig) -> Result<McpDiscovery, String> {
    match cfg.transport.as_str() {
        "stdio" => discover_stdio(cfg).await,
        "http" | "streamable_http" | "sse" => discover_http(cfg).await,
        "internal" => Err("这是平台内置 MCP，没有独立的启动命令；只能查看，不能直接调用".into()),
        "connector" => Err("这是连接器，不是可启动的 MCP 服务器".into()),
        other => Err(format!("不支持的 MCP transport：{other}")),
    }
}

pub async fn call_tool(
    cfg: &McpServerConfig,
    tool: &str,
    arguments: Value,
) -> Result<Value, String> {
    if tool.trim().is_empty() {
        return Err("tool 不能为空".into());
    }
    match cfg.transport.as_str() {
        "stdio" => call_stdio(cfg, tool, arguments).await,
        "http" | "streamable_http" | "sse" => call_http(cfg, tool, arguments).await,
        "internal" => Err("平台内置 MCP 没有可调用的 transport".into()),
        "connector" => Err("连接器需要通过对应的连接器运行时调用，不是 MCP 工具".into()),
        other => Err(format!("不支持的 MCP transport：{other}")),
    }
}

async fn discover_stdio(cfg: &McpServerConfig) -> Result<McpDiscovery, String> {
    let mut child = spawn_stdio(cfg)?;
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        let mut stdin = child.stdin.take().ok_or("没有 stdin")?;
        let stdout = child.stdout.take().ok_or("没有 stdout")?;
        let mut lines = BufReader::new(stdout).lines();

        let init = rpc_stdio(&mut stdin, &mut lines, initialize_msg(1)).await?;
        let server_info = init
            .pointer("/result/serverInfo")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let protocol_version = init
            .pointer("/result/protocolVersion")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .map_err(|e| e.to_string())?;
        let listed = rpc_stdio(&mut stdin, &mut lines, tools_list_msg(2)).await?;
        Ok::<McpDiscovery, String>(McpDiscovery {
            server_info,
            protocol_version,
            tools: tools_from_response(&listed),
        })
    })
    .await;

    let _ = child.kill().await;
    match result {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("连接超时（20 秒）".into()),
    }
}

async fn call_stdio(cfg: &McpServerConfig, tool: &str, arguments: Value) -> Result<Value, String> {
    let mut child = spawn_stdio(cfg)?;
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        let mut stdin = child.stdin.take().ok_or("没有 stdin")?;
        let stdout = child.stdout.take().ok_or("没有 stdout")?;
        let mut lines = BufReader::new(stdout).lines();

        rpc_stdio(&mut stdin, &mut lines, initialize_msg(1)).await?;
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .map_err(|e| e.to_string())?;
        rpc_stdio(&mut stdin, &mut lines, call_msg(2, tool, arguments)).await
    })
    .await;

    let _ = child.kill().await;
    match result {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("调用超时（30 秒）".into()),
    }
}

fn spawn_stdio(cfg: &McpServerConfig) -> Result<tokio::process::Child, String> {
    if cfg.command.trim().is_empty() {
        return Err("stdio MCP 缺少 command".into());
    }
    // Windows 上 npx/npm/pnpm 实际是 .cmd/.ps1 包装器，CreateProcess 只认
    // 可执行文件本身；直接 Command::new("npx") 会报 program not found。
    // 统一交给 cmd /C，让 PATHEXT 正常工作。
    let mut cmd = if cfg!(windows)
        && matches!(
            cfg.command.to_ascii_lowercase().as_str(),
            "npx" | "npm" | "pnpm" | "yarn"
        ) {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(&cfg.command);
        c
    } else {
        tokio::process::Command::new(&cfg.command)
    };
    cmd.args(&cfg.args)
        .envs(&cfg.env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some(cwd) = &cfg.cwd {
        cmd.current_dir(cwd);
    }
    cmd.spawn().map_err(|e| format!("启动失败：{e}"))
}

async fn rpc_stdio(
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    payload: Value,
) -> Result<Value, String> {
    let body = format!("{}\n", payload);
    stdin
        .write_all(body.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    loop {
        let line = match lines.next_line().await {
            Ok(Some(l)) => l,
            Ok(None) => return Err("进程提前退出".into()),
            Err(e) => return Err(e.to_string()),
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if v.get("id").is_some() {
                if let Some(err) = v.get("error") {
                    return Err(format!("MCP 返回错误：{}", err));
                }
                return Ok(v);
            }
        }
    }
}

fn initialize_msg(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "TokenBuddy", "version": "0.1"}
        }
    })
}

fn tools_list_msg(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/list", "params": {}})
}

fn call_msg(id: u64, tool: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}
    })
}

fn tools_from_response(v: &Value) -> Vec<McpToolDef> {
    v.pointer("/result/tools")
        .and_then(|t| t.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let name = t.get("name")?.as_str()?.to_string();
                    Some(McpToolDef {
                        name,
                        description: t
                            .get("description")
                            .and_then(|d| d.as_str())
                            .unwrap_or("")
                            .to_string(),
                        input_schema: t
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn discover_http(cfg: &McpServerConfig) -> Result<McpDiscovery, String> {
    let client = reqwest::Client::new();
    let (init, session) = http_rpc(&client, cfg, None, initialize_msg(1)).await?;
    let server_info = init
        .pointer("/result/serverInfo")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let protocol_version = init
        .pointer("/result/protocolVersion")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    http_notify(
        &client,
        cfg,
        session.as_deref(),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await?;
    let (listed, _) = http_rpc(&client, cfg, session.as_deref(), tools_list_msg(2)).await?;
    Ok(McpDiscovery {
        server_info,
        protocol_version,
        tools: tools_from_response(&listed),
    })
}

async fn call_http(cfg: &McpServerConfig, tool: &str, arguments: Value) -> Result<Value, String> {
    let client = reqwest::Client::new();
    let (_, session) = http_rpc(&client, cfg, None, initialize_msg(1)).await?;
    http_notify(
        &client,
        cfg,
        session.as_deref(),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await?;
    let (resp, _) = http_rpc(
        &client,
        cfg,
        session.as_deref(),
        call_msg(2, tool, arguments),
    )
    .await?;
    Ok(resp)
}

async fn http_rpc(
    client: &reqwest::Client,
    cfg: &McpServerConfig,
    session: Option<&str>,
    payload: Value,
) -> Result<(Value, Option<String>), String> {
    let url = cfg.url.as_deref().ok_or("HTTP MCP 缺少 url")?;
    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&payload);
    for (k, v) in &cfg.headers {
        req = req.header(k, v);
    }
    if let Some(s) = session {
        req = req.header("mcp-session-id", s);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("HTTP 请求失败：{e}"))?;
    let status = resp.status();
    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!(
            "HTTP {}：{}",
            status.as_u16(),
            text.chars().take(400).collect::<String>()
        ));
    }
    let v = parse_rpc_body(&text)?;
    if let Some(err) = v.get("error") {
        return Err(format!("MCP 返回错误：{}", err));
    }
    Ok((v, session_id))
}

async fn http_notify(
    client: &reqwest::Client,
    cfg: &McpServerConfig,
    session: Option<&str>,
    payload: Value,
) -> Result<(), String> {
    let url = cfg.url.as_deref().ok_or("HTTP MCP 缺少 url")?;
    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&payload);
    for (k, v) in &cfg.headers {
        req = req.header(k, v);
    }
    if let Some(s) = session {
        req = req.header("mcp-session-id", s);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("HTTP 请求失败：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    Ok(())
}

fn parse_rpc_body(text: &str) -> Result<Value, String> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        if v.is_object() {
            return Ok(v);
        }
    }
    for line in text.lines() {
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if let Ok(v) = serde_json::from_str::<Value>(data) {
            if v.is_object() {
                return Ok(v);
            }
        }
    }
    Err(format!(
        "无法解析 MCP 响应：{}",
        text.chars().take(300).collect::<String>()
    ))
}

pub fn result_text(resp: &Value) -> String {
    if let Some(content) = resp.pointer("/result/content").and_then(|v| v.as_array()) {
        let mut parts = Vec::new();
        for item in content {
            if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                parts.push(text.to_string());
            } else if let Some(uri) = item.get("uri").and_then(|v| v.as_str()) {
                parts.push(format!("[resource] {uri}"));
            } else {
                parts.push(serde_json::to_string_pretty(item).unwrap_or_default());
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if let Some(result) = resp.get("result") {
        return serde_json::to_string_pretty(result).unwrap_or_default();
    }
    serde_json::to_string_pretty(resp).unwrap_or_default()
}

pub fn is_error(resp: &Value) -> bool {
    resp.pointer("/result/isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn atomic_write(path: &str, body: &str) -> Result<(), String> {
    if let Some(dir) = Path::new(path).parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, body).map_err(|e| format!("写配置失败：{e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("替换配置失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mini_cfg() -> McpServerConfig {
        let script = format!("{}/tools/_mini_mcp.js", env!("CARGO_MANIFEST_DIR"));
        McpServerConfig {
            name: "tb-test".into(),
            description: "test".into(),
            transport: "stdio".into(),
            command: "node".into(),
            args: vec![script],
            env: BTreeMap::new(),
            cwd: Some(env!("CARGO_MANIFEST_DIR").to_string()),
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            risk: Some("read".into()),
            family: None,
            source: Some("test".into()),
            status: None,
            disabled_reason: None,
        }
    }

    #[tokio::test]
    async fn stdio_discover_and_call() {
        let cfg = mini_cfg();
        let d = discover(&cfg).await.expect("discover");
        assert_eq!(d.tools[0].name, "echo_text");
        let resp = call_tool(&cfg, "echo_text", json!({"text": "hi"}))
            .await
            .expect("call");
        assert_eq!(result_text(&resp), "echo:hi");
    }
}
