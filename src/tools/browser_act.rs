//! 可交互的内置无头浏览器。
//!
//! `browser.open` 只做一件事：打开页面，等 JS 跑完，把正文拿回来。
//! 但真实网页经常要“点一下、填一下、截个图”，一次性 dump-dom 做不到。
//! 这里直接连本机 Edge/Chrome 的 DevTools WebSocket（CDP），
//! 不依赖 Playwright/Puppeteer，也不额外下载浏览器。
//!
//! 一个调用 = 一个临时浏览器会话：打开 URL → 执行 actions → 取 text/html/screenshot
//! → 关闭进程、删除临时 profile。没有跨调用的隐藏状态，失败也不会留下脏浏览器。

use std::path::PathBuf;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

use super::browser::find_browser;
use super::{str_arg, truncate, Tool, ToolContext, ToolOutcome};
use crate::domain::entity::RiskLevel;

const MAX_TEXT_CHARS: usize = 12_000;
const MAX_HTML_CHARS: usize = 60_000;
const START_TIMEOUT: Duration = Duration::from_secs(20);

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Cdp {
    tx: futures::stream::SplitSink<Ws, Message>,
    rx: futures::stream::SplitStream<Ws>,
    next_id: u64,
}

impl Cdp {
    async fn connect(url: &str) -> Result<Self, String> {
        let (ws, _) = connect_async(url)
            .await
            .map_err(|e| format!("连接浏览器调试通道失败：{e}"))?;
        let (tx, rx) = ws.split();
        Ok(Cdp { tx, rx, next_id: 1 })
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({"id": id, "method": method, "params": params});
        self.tx
            .send(Message::Text(payload.to_string().into()))
            .await
            .map_err(|e| format!("发送 CDP 命令失败：{e}"))?;
        loop {
            let Some(msg) = self.rx.next().await else {
                return Err("浏览器调试通道已关闭".into());
            };
            let msg = msg.map_err(|e| format!("读取 CDP 响应失败：{e}"))?;
            match msg {
                Message::Text(text) => {
                    let v: Value = match serde_json::from_str(text.as_str()) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if v.get("id").and_then(Value::as_u64) != Some(id) {
                        continue;
                    }
                    if let Some(err) = v.get("error") {
                        return Err(format!("浏览器返回错误：{err}"));
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
                Message::Close(_) => return Err("浏览器调试通道已关闭".into()),
                _ => {}
            }
        }
    }
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

async fn eval(cdp: &mut Cdp, expression: &str) -> Result<Value, String> {
    let r = cdp
        .call(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )
        .await?;
    if let Some(err) = r.get("exceptionDetails") {
        let text = err
            .get("exception")
            .and_then(|e| e.get("description"))
            .and_then(Value::as_str)
            .or_else(|| err.get("text").and_then(Value::as_str))
            .unwrap_or("页面脚本执行失败");
        return Err(text.to_string());
    }
    Ok(r.get("result")
        .and_then(|x| x.get("value"))
        .cloned()
        .unwrap_or(Value::Null))
}

async fn wait_page(cdp: &mut Cdp, max_wait: Duration) -> Result<(), String> {
    let started = std::time::Instant::now();
    while started.elapsed() < max_wait {
        let state = eval(cdp, "document.readyState").await?;
        if state.as_str() == Some("complete") {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    // 有些页面一直有长连接，readyState 永远不到 complete；到点就继续，
    // 交给后面的 actions 自己判断元素在不在。
    Ok(())
}

fn key_info(key: &str) -> (String, String, i64) {
    match key.to_ascii_lowercase().as_str() {
        "enter" => ("Enter".into(), "Enter".into(), 13),
        "tab" => ("Tab".into(), "Tab".into(), 9),
        "escape" | "esc" => ("Escape".into(), "Escape".into(), 27),
        "backspace" => ("Backspace".into(), "Backspace".into(), 8),
        "arrowdown" | "down" => ("ArrowDown".into(), "ArrowDown".into(), 40),
        "arrowup" | "up" => ("ArrowUp".into(), "ArrowUp".into(), 38),
        "arrowleft" | "left" => ("ArrowLeft".into(), "ArrowLeft".into(), 37),
        "arrowright" | "right" => ("ArrowRight".into(), "ArrowRight".into(), 39),
        "space" => (" ".into(), "Space".into(), 32),
        other => (other.to_string(), other.to_string(), 0),
    }
}

async fn press_key(cdp: &mut Cdp, key: &str) -> Result<(), String> {
    let (key_name, code, key_code) = key_info(key);
    let base = json!({
        "key": key_name,
        "code": code,
        "windowsVirtualKeyCode": key_code,
        "nativeVirtualKeyCode": key_code,
    });
    let mut down = base.clone();
    down["type"] = json!("rawKeyDown");
    cdp.call("Input.dispatchKeyEvent", down).await?;
    let mut up = base;
    up["type"] = json!("keyUp");
    cdp.call("Input.dispatchKeyEvent", up).await?;
    Ok(())
}

async fn run_action(cdp: &mut Cdp, action: &Value) -> Result<String, String> {
    let op = action["op"].as_str().unwrap_or("").trim();
    let selector = action["selector"].as_str().unwrap_or("").trim();
    match op {
        "click" => {
            let text = action["text"].as_str().unwrap_or("").trim();
            let expr = if !selector.is_empty() {
                format!(
                    "(()=>{{const el=document.querySelector({sel});if(!el)return {{ok:false,error:'selector not found'}};el.scrollIntoView({{block:'center'}});el.click();return {{ok:true}};}})()",
                    sel = js_str(selector)
                )
            } else if !text.is_empty() {
                format!(
                    "(()=>{{const t={txt};const els=[...document.querySelectorAll('a,button,[role=button],input[type=submit],input[type=button]')];const el=els.find(e=>((e.innerText||e.textContent||e.value||'')+'').trim().includes(t));if(!el)return {{ok:false,error:'text target not found; candidates='+els.map(e=>JSON.stringify(((e.innerText||e.textContent||e.value||'')+'').trim())).join('|')}};el.scrollIntoView({{block:'center'}});el.click();return {{ok:true}};}})()",
                    txt = js_str(text)
                )
            } else {
                return Err("click 需要 selector 或 text".into());
            };
            let r = eval(cdp, &expr).await?;
            if r.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(format!(
                    "点击失败：{}",
                    r.get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("目标不存在")
                ));
            }
            Ok("click".into())
        }
        "type" | "fill" => {
            if selector.is_empty() {
                return Err("type 需要 selector".into());
            }
            let text = action["text"].as_str().unwrap_or("");
            let expr = format!(
                "(()=>{{const el=document.querySelector({sel});if(!el)return {{ok:false,error:'selector not found'}};el.focus();if(el.isContentEditable){{el.textContent={txt};}}else{{el.value={txt};}}el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));return {{ok:true}};}})()",
                sel = js_str(selector),
                txt = js_str(text)
            );
            let r = eval(cdp, &expr).await?;
            if r.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(format!(
                    "输入失败：{}",
                    r.get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("目标不存在")
                ));
            }
            Ok("type".into())
        }
        "select" => {
            if selector.is_empty() {
                return Err("select 需要 selector".into());
            }
            let value = action["value"].as_str().unwrap_or("");
            let expr = format!(
                "(()=>{{const el=document.querySelector({sel});if(!el)return {{ok:false,error:'selector not found'}};el.value={val};el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));return {{ok:true}};}})()",
                sel = js_str(selector),
                val = js_str(value)
            );
            let r = eval(cdp, &expr).await?;
            if r.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(format!(
                    "选择失败：{}",
                    r.get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("目标不存在")
                ));
            }
            Ok("select".into())
        }
        "check" => {
            if selector.is_empty() {
                return Err("check 需要 selector".into());
            }
            let checked = action["checked"].as_bool().unwrap_or(true);
            let expr = format!(
                "(()=>{{const el=document.querySelector({sel});if(!el)return {{ok:false,error:'selector not found'}};el.checked={checked};el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));return {{ok:true}};}})()",
                sel = js_str(selector),
                checked = if checked { "true" } else { "false" }
            );
            let r = eval(cdp, &expr).await?;
            if r.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(format!(
                    "勾选失败：{}",
                    r.get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("目标不存在")
                ));
            }
            Ok("check".into())
        }
        "press" | "key" => {
            let key = action["key"].as_str().unwrap_or("Enter");
            press_key(cdp, key).await?;
            Ok(format!("press:{key}"))
        }
        "scroll" => {
            let x = action["x"].as_i64().unwrap_or(0);
            let y = action["y"].as_i64().unwrap_or(600);
            eval(cdp, &format!("window.scrollBy({x},{y});true")).await?;
            Ok("scroll".into())
        }
        "wait" => {
            let ms = action["ms"].as_u64().unwrap_or(500).clamp(1, 15_000);
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(format!("wait:{ms}ms"))
        }
        "eval" => {
            let script = action["script"].as_str().unwrap_or("");
            if script.trim().is_empty() {
                return Err("eval 需要 script".into());
            }
            let r = eval(cdp, script).await?;
            Ok(format!("eval:{}", truncate(&r.to_string(), 500)))
        }
        other => Err(format!("不支持的 action：`{other}`")),
    }
}

fn screenshot_bytes(cdp_result: &Value) -> Result<Vec<u8>, String> {
    let b64 = cdp_result
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "截图接口没有返回 data".to_string())?;
    STANDARD
        .decode(b64)
        .map_err(|e| format!("截图 base64 解码失败：{e}"))
}

async fn run_browser(
    browser: &PathBuf,
    url: &str,
    actions: &[Value],
    output: &str,
    shot_path: Option<&str>,
    ws: &super::Workspace,
    wait_ms: u64,
) -> Result<String, String> {
    let profile =
        std::env::temp_dir().join(format!("tb-browser-act-{}", uuid::Uuid::now_v7().simple()));
    std::fs::create_dir_all(&profile).map_err(|e| format!("建临时目录失败：{e}"))?;

    let mut cmd = tokio::process::Command::new(browser);
    cmd.arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-extensions")
        .arg("--disable-sync")
        .arg("--mute-audio")
        .arg("--hide-scrollbars")
        .arg("--remote-debugging-port=0")
        .arg("--remote-allow-origins=*")
        .arg("--window-size=1440,900")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.as_std_mut().creation_flags(0x0800_0000);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动浏览器失败（{}）：{e}", browser.display()))?;

    let active = profile.join("DevToolsActivePort");
    let mut port = None;
    let started = std::time::Instant::now();
    while started.elapsed() < START_TIMEOUT {
        if let Ok(text) = std::fs::read_to_string(&active) {
            if let Some(first) = text.lines().next() {
                if let Ok(p) = first.trim().parse::<u16>() {
                    port = Some(p);
                    break;
                }
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            let _ = std::fs::remove_dir_all(&profile);
            return Err(format!(
                "浏览器启动后立即退出（code {}）",
                status.code().unwrap_or(-1)
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(port) = port else {
        let _ = child.kill().await;
        let _ = std::fs::remove_dir_all(&profile);
        return Err("浏览器没有写出 DevToolsActivePort，可能不支持 headless 模式".into());
    };

    let result = async {
        let list_url = format!("http://127.0.0.1:{port}/json/list");
        let list: Value = reqwest::Client::new()
            .get(&list_url)
            .send()
            .await
            .map_err(|e| format!("读取浏览器页面列表失败：{e}"))?
            .json()
            .await
            .map_err(|e| format!("解析浏览器页面列表失败：{e}"))?;
        let page = list
            .as_array()
            .and_then(|a| {
                a.iter()
                    .find(|v| v.get("type").and_then(Value::as_str) == Some("page"))
            })
            .or_else(|| list.as_array().and_then(|a| a.first()))
            .ok_or_else(|| "浏览器没有可用页面".to_string())?;
        let ws_url = page
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| "页面没有 webSocketDebuggerUrl".to_string())?;

        let mut cdp = Cdp::connect(ws_url).await?;
        cdp.call("Page.enable", json!({})).await?;
        cdp.call("Runtime.enable", json!({})).await?;
        // 启动参数里的 URL 在部分 Chrome/Edge 版本会只开一个 about:blank，
        // 这里显式导航一次，保证连上的 page 真的到了目标地址。
        cdp.call("Page.navigate", json!({"url": url})).await?;
        wait_page(
            &mut cdp,
            Duration::from_millis(wait_ms.max(1000).min(20_000)),
        )
        .await?;

        for action in actions {
            run_action(&mut cdp, action).await?;
            // 给 DOM/请求一点反应时间，避免下一步点到的还是旧节点。
            tokio::time::sleep(Duration::from_millis(120)).await;
        }

        let title = eval(&mut cdp, "document.title")
            .await?
            .as_str()
            .unwrap_or("")
            .to_string();
        let href = eval(&mut cdp, "location.href")
            .await?
            .as_str()
            .unwrap_or(url)
            .to_string();

        match output {
            "html" => {
                let html = eval(&mut cdp, "document.documentElement.outerHTML")
                    .await?
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(format!(
                    "标题：{}\nURL：{}\nHTML（渲染后）：\n{}",
                    if title.is_empty() {
                        "（无标题）"
                    } else {
                        &title
                    },
                    href,
                    truncate(&html, MAX_HTML_CHARS)
                ))
            }
            "screenshot" | "shot" => {
                let r = cdp
                    .call("Page.captureScreenshot", json!({"format": "png"}))
                    .await?;
                let bytes = screenshot_bytes(&r)?;
                let rel = shot_path
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!("browser-shot-{}.png", uuid::Uuid::now_v7().simple())
                    });
                let abs = ws.resolve(&rel).map_err(|e| e.to_string())?;
                if let Some(parent) = abs.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&abs, &bytes).map_err(|e| format!("写截图失败：{e}"))?;
                Ok(format!(
                    "标题：{}\nURL：{}\n截图已保存：{}（{} KB）",
                    if title.is_empty() {
                        "（无标题）"
                    } else {
                        &title
                    },
                    href,
                    rel,
                    bytes.len() / 1024
                ))
            }
            _ => {
                let text = eval(&mut cdp, "document.body ? document.body.innerText : ''")
                    .await?
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(format!(
                    "标题：{}\nURL：{}\n正文（浏览器渲染后）：\n{}",
                    if title.is_empty() {
                        "（无标题）"
                    } else {
                        &title
                    },
                    href,
                    truncate(&text, MAX_TEXT_CHARS)
                ))
            }
        }
    }
    .await;

    let _ = child.kill().await;
    let _ = std::fs::remove_dir_all(&profile);
    result
}

pub struct HeadlessBrowserActTool;

impl Tool for HeadlessBrowserActTool {
    fn name(&self) -> &str {
        "browser.act"
    }

    fn description(&self) -> &str {
        "用本机无头 Edge/Chrome 打开网页并真正操作：点击、输入、选择、勾选、按键、滚动，\
         最后返回渲染后的正文、HTML 或 PNG 截图。一个调用是一个临时浏览器会话；\
         需要登录/验证码时不要在这里硬试，先让用户接管。只支持 http/https，默认拒绝私网地址。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "要打开的完整 http/https 地址"},
                "actions": {
                    "type": "array",
                    "description": "按顺序执行的动作",
                    "items": {
                        "type": "object",
                        "properties": {
                            "op": {"type": "string", "enum": ["click", "type", "fill", "select", "check", "press", "scroll", "wait", "eval"]},
                            "selector": {"type": "string", "description": "CSS selector；click 也可用 text"},
                            "text": {"type": "string", "description": "要输入的文字；click 时可按可见文字找目标"},
                            "value": {"type": "string", "description": "select 的选项值"},
                            "checked": {"type": "boolean", "description": "check 的目标状态"},
                            "key": {"type": "string", "description": "press 的键名，如 Enter/Tab/Escape/ArrowDown"},
                            "x": {"type": "integer", "description": "scroll 横向像素，默认 0"},
                            "y": {"type": "integer", "description": "scroll 纵向像素，默认 600"},
                            "ms": {"type": "integer", "description": "wait 毫秒，默认 500"},
                            "script": {"type": "string", "description": "eval 的 JS 表达式"}
                        },
                        "required": ["op"]
                    }
                },
                "output": {"type": "string", "enum": ["text", "html", "screenshot"], "description": "返回正文/HTML/截图，默认 text"},
                "screenshot_path": {"type": "string", "description": "output=screenshot 时保存到工作区的相对路径；不填自动生成"},
                "wait_ms": {"type": "integer", "description": "等页面加载的上限毫秒，默认 5000，范围 1000~20000"}
            },
            "required": ["url"]
        })
    }

    fn risk(&self) -> RiskLevel {
        // 点击/输入可能提交表单或触发外部动作，按外部副作用处理，必须过人。
        RiskLevel::ExternalSideEffect
    }

    fn call<'a>(
        &'a self,
        args: Value,
        cx: &'a ToolContext,
    ) -> futures::future::BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(raw) = str_arg(&args, "url") else {
                return ToolOutcome::err("缺少 url 参数");
            };
            let parsed = match reqwest::Url::parse(&raw) {
                Ok(u) => u,
                Err(e) => return ToolOutcome::err(format!("URL 不合法：{e}")),
            };
            if !matches!(parsed.scheme(), "http" | "https") {
                return ToolOutcome::err("只允许 http/https，file/data 等协议一律拒绝");
            }
            let host = parsed.host_str().unwrap_or("");
            if host.is_empty() {
                return ToolOutcome::err("URL 里没有主机名");
            }
            if !super::http::allow_private() && super::http::is_private_host(host) {
                return ToolOutcome::err("默认拒绝 localhost/私网地址（防 SSRF）；确需访问时用 HARNESS_ALLOW_PRIVATE_HTTP=1 显式放开");
            }
            let browser = match find_browser() {
                Ok(b) => b,
                Err(e) => return ToolOutcome::err(e),
            };
            let actions = args
                .get("actions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let output = args.get("output").and_then(Value::as_str).unwrap_or("text");
            let shot_path = args.get("screenshot_path").and_then(Value::as_str);
            let wait_ms = args
                .get("wait_ms")
                .and_then(Value::as_u64)
                .unwrap_or(5000)
                .clamp(1000, 20_000);
            match run_browser(
                &browser,
                parsed.as_str(),
                &actions,
                output,
                shot_path,
                &cx.ws,
                wait_ms,
            )
            .await
            {
                Ok(text) => ToolOutcome::ok(text),
                Err(e) => ToolOutcome::err(e),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn opens_example_and_reads_text() {
        let dir =
            std::env::temp_dir().join(format!("tb-browser-test-{}", uuid::Uuid::now_v7().simple()));
        let ws = crate::tools::Workspace::open(&dir).unwrap();
        let browser = find_browser().unwrap();
        let out = run_browser(
            &browser,
            "https://example.com",
            &[],
            "text",
            None,
            &ws,
            5000,
        )
        .await
        .unwrap();
        assert!(out.contains("Example Domain"), "{out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    #[ignore]
    async fn clicks_and_screenshots() {
        let dir =
            std::env::temp_dir().join(format!("tb-browser-test-{}", uuid::Uuid::now_v7().simple()));
        let ws = crate::tools::Workspace::open(&dir).unwrap();
        let browser = find_browser().unwrap();
        let actions = vec![json!({"op":"click","text":"Learn more"})];
        let out = run_browser(
            &browser,
            "https://example.com",
            &actions,
            "screenshot",
            Some("shot.png"),
            &ws,
            5000,
        )
        .await
        .unwrap();
        assert!(out.contains("shot.png"), "{out}");
        assert!(dir.join("shot.png").is_file());
        let _ = std::fs::remove_dir_all(dir);
    }
}
