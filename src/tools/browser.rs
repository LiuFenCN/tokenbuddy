//! 无头浏览器工具。
//!
//! 为什么不能只靠 `http.get`：很多页面是 JS 渲染的，`reqwest` 拿到的是空壳；
//! 浏览器助手如果"只会搜索 + 抓 HTML"，遇到动态页面就只能说"抓不到"。
//! 这里直接驱动本机已装的 Edge/Chrome 无头模式，拿渲染后的 DOM，再去掉
//! script/style/标签，变成模型能读的正文。
//!
//! 它仍然是一个**工具**（原子能力），不是技能：技能负责决定"先搜什么、看哪页、
//! 怎么判断"，这里只负责"打开一个 URL 并把渲染后的正文拿回来"。

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use super::http::{allow_private, is_private_host};
use super::{object_schema, str_arg, truncate, Tool, ToolContext, ToolOutcome};
use crate::domain::entity::RiskLevel;

const MAX_TEXT_CHARS: usize = 12_000;
const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

pub struct HeadlessBrowserTool;

impl Default for HeadlessBrowserTool {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessBrowserTool {
    pub fn new() -> Self {
        HeadlessBrowserTool
    }
}

fn browser_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var("HARNESS_BROWSER") {
        let p = p.trim();
        if !p.is_empty() {
            out.push(PathBuf::from(p));
        }
    }
    #[cfg(windows)]
    {
        for p in [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ] {
            out.push(PathBuf::from(p));
        }
    }
    #[cfg(target_os = "macos")]
    {
        for p in [
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ] {
            out.push(PathBuf::from(p));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for p in [
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/snap/bin/chromium",
        ] {
            out.push(PathBuf::from(p));
        }
    }
    out
}

pub(crate) fn find_browser() -> Result<PathBuf, String> {
    browser_candidates()
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            "没找到无头浏览器：装 Edge/Chrome，或用 HARNESS_BROWSER 指定可执行文件".to_string()
        })
}

fn decode_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
}

/// 把渲染后的 DOM 变成可读正文：去掉脚本/样式/标签，压掉连续空白。
/// 不追求完美正文提取；目标是"模型能读到页面上写了什么"。
pub(crate) fn html_to_text(html: &str) -> (String, String) {
    let title = Regex::new(r"(?is)<title[^>]*>(.*?)</title>")
        .ok()
        .and_then(|re| re.captures(html))
        .and_then(|c| c.get(1))
        .map(|m| decode_entities(&m.as_str().trim().to_string()))
        .unwrap_or_default();

    let no_script = Regex::new(r"(?is)<script[^>]*>.*?</script>")
        .ok()
        .map(|re| re.replace_all(html, " ").to_string())
        .unwrap_or_else(|| html.to_string());
    let no_style = Regex::new(r"(?is)<style[^>]*>.*?</style>")
        .ok()
        .map(|re| re.replace_all(&no_script, " ").to_string())
        .unwrap_or(no_script);
    let no_tags = Regex::new(r"(?is)<[^>]+>")
        .ok()
        .map(|re| re.replace_all(&no_style, " ").to_string())
        .unwrap_or(no_style);

    let text = decode_entities(&no_tags)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (title, text)
}

async fn open_with_browser(browser: &PathBuf, url: &str, wait_ms: u64) -> Result<String, String> {
    let profile =
        std::env::temp_dir().join(format!("tb-browser-{}", uuid::Uuid::now_v7().simple()));
    std::fs::create_dir_all(&profile).map_err(|e| format!("建临时目录失败：{e}"))?;
    let out_path = profile.join("out.html");

    let out = std::fs::File::create(&out_path).map_err(|e| format!("建输出文件失败：{e}"))?;
    let mut cmd = Command::new(browser);
    cmd.arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-extensions")
        .arg("--disable-sync")
        .arg("--mute-audio")
        .arg("--hide-scrollbars")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(format!("--virtual-time-budget={wait_ms}"))
        .arg("--dump-dom")
        .arg(url)
        .stdout(Stdio::from(out))
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：无头进程不该在用户桌面上闪一下黑框。
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动浏览器失败（{}）：{e}", browser.display()))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() > OPEN_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = std::fs::remove_dir_all(&profile);
                    return Err(format!(
                        "打开页面超时（{}s）：{url}",
                        OPEN_TIMEOUT.as_secs()
                    ));
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&profile);
                return Err(format!("等待浏览器失败：{e}"));
            }
        }
    };

    let raw = match std::fs::read(&out_path) {
        Ok(b) => b,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&profile);
            return Err(format!("读渲染结果失败：{e}"));
        }
    };
    let _ = std::fs::remove_dir_all(&profile);
    if raw.len() > MAX_HTML_BYTES {
        return Err(format!(
            "页面渲染结果超过 {}KB，未送入模型：{url}",
            MAX_HTML_BYTES / 1024
        ));
    }
    if raw.is_empty() {
        return Err(format!(
            "浏览器没有返回 DOM（退出码 {}）：{url}",
            status.code().unwrap_or(-1)
        ));
    }
    let html = String::from_utf8_lossy(&raw);
    let (title, text) = html_to_text(&html);
    if text.trim().is_empty() {
        return Err(format!("页面渲染后没有正文（可能是纯 canvas/视频）：{url}"));
    }
    Ok(format!(
        "标题：{}\nURL：{}\n正文（浏览器渲染后，已去掉脚本/样式）：\n{}",
        if title.is_empty() {
            "（无标题）"
        } else {
            &title
        },
        url,
        truncate(&text, MAX_TEXT_CHARS)
    ))
}

impl Tool for HeadlessBrowserTool {
    fn name(&self) -> &str {
        "browser.open"
    }

    fn description(&self) -> &str {
        "用本机无头 Edge/Chrome 真正打开网页，等 JS 渲染后返回页面正文与标题。\
         搜索结果只有摘要、或 http.get 抓到空壳/动态页时用它；只支持 http/https，\
         默认拒绝 localhost 与私网地址。"
    }

    fn parameters(&self) -> Value {
        object_schema(
            &[
                ("url", "string", "要打开的完整 http/https 地址"),
                (
                    "wait_ms",
                    "integer",
                    "等页面渲染的毫秒数，默认 5000，范围 1000~10000",
                ),
            ],
            &["url"],
        )
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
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
            if !allow_private() && is_private_host(host) {
                return ToolOutcome::err(
                    "默认拒绝 localhost/私网地址（防 SSRF）。确需访问时用 HARNESS_ALLOW_PRIVATE_HTTP=1 显式放开",
                );
            }
            let wait_ms = args["wait_ms"].as_u64().unwrap_or(5000).clamp(1000, 10_000);
            let browser = match find_browser() {
                Ok(b) => b,
                Err(e) => return ToolOutcome::err(e),
            };
            match open_with_browser(&browser, parsed.as_str(), wait_ms).await {
                Ok(text) => ToolOutcome::ok(text),
                Err(e) => ToolOutcome::err(e),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_scripts_and_tags_but_keeps_visible_text() {
        let html = r#"<html><head><title>上海天气</title>
        <style>.x{color:red}</style></head><body>
        <script>window.secret = "不要读我";</script>
        <h1>今天 24℃</h1><p>降水概率&nbsp;30%</p></body></html>"#;
        let (title, text) = html_to_text(html);
        assert_eq!(title, "上海天气");
        assert!(text.contains("今天 24℃"));
        assert!(text.contains("降水概率 30%"));
        assert!(!text.contains("不要读我"));
        assert!(!text.contains("color:red"));
        assert!(!text.contains("<h1>"));
    }

    #[test]
    fn title_and_entities_are_decoded() {
        let (title, _) = html_to_text("<title>A &amp; B</title><p>x</p>");
        assert_eq!(title, "A & B");
    }
}
