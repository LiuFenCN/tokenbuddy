//! 钩子：在固定的几个生命点上跑一条本机命令。
//!
//! 边界和插件那份清单是同一套思路：插件只声明"我要用哪些工具"，不执行代码；
//! 钩子是反过来的一层 —— 唯一的用途就是**执行用户自己的脚本**，所以它只在这
//! 四个点出现，不开放"随便在哪都能插一段"：
//!
//! - `user_prompt`：用户发来一句话、还没进拆解器。可以拦下，也可以补一段上下文。
//! - `pre_tool`：每个工具真正执行之前。可以拒绝（模型会看到理由并改道）。
//! - `post_tool`：工具执行之后。只做记录/后处理，不改变这一轮的结果。
//! - `stop`：一轮跑完（成功、失败、被叫停都算）。用来收尾：通知、写日志、跑测试。
//!
//! 约定和 Claude Code 一致，人不用另学一套：事件 JSON 从 stdin 进，退出码 0 放行，
//! 退出码 2 拦截（stderr 当理由），或者在 stdout 里写
//! `{"decision":"block","reason":"...","context":"..."}`。
//!
//! 为什么要有超时：脚本挂住等于把整轮对话挂住。默认 20 秒，到点直接杀。

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

pub const HOOK_PATH: &str = "data/hooks.json";
pub const HOOK_LOG: &str = "data/hooks.log";
const DEFAULT_TIMEOUT: u64 = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookRow {
    pub id: String,
    /// user_prompt / pre_tool / post_tool / stop
    pub event: String,
    /// 工具名匹配，`*` 通配，`|` 取或；空或 `*` 表示全部。非工具事件忽略此字段。
    #[serde(default)]
    pub matcher: String,
    pub command: String,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT
}

fn enabled_default() -> bool {
    true
}

/// 一次钩子跑完的结论。三个字段各自独立：
/// `block` 决定要不要拦，`reason` 给模型/给人看，`context` 是额外补进去的话。
#[derive(Debug, Default, Clone)]
pub struct Verdict {
    pub block: bool,
    pub reason: String,
    pub context: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HookRun {
    pub id: String,
    pub ok: bool,
    pub exit: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub ms: u128,
}

pub fn load() -> Vec<HookRow> {
    std::fs::read_to_string(HOOK_PATH)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<HookRow>>(&s).ok())
        .unwrap_or_default()
}

pub fn save(rows: &[HookRow]) -> Result<(), String> {
    if let Some(dir) = Path::new(HOOK_PATH).parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    let txt = serde_json::to_string_pretty(rows).map_err(|e| format!("{e}"))?;
    std::fs::write(HOOK_PATH, txt).map_err(|e| format!("写钩子清单失败：{e}"))
}

fn enabled_for(event: &str) -> Vec<HookRow> {
    load()
        .into_iter()
        .filter(|h| h.enabled && h.event == event)
        .collect()
}

/// 有没有任何"工具级"的钩子。有的话这一轮就不做只读并发预跑：
/// 并发跑的时候工具绕过了 dispatch，钩子会漏掉。
pub fn any_tool_hooks() -> bool {
    load()
        .iter()
        .any(|h| h.enabled && (h.event == "pre_tool" || h.event == "post_tool"))
}

/// `*` 通配 + `|` 取或。工具名都很短，不需要更复杂的通配。
pub fn matcher_hit(matcher: &str, name: &str) -> bool {
    let m = matcher.trim();
    if m.is_empty() || m == "*" {
        return true;
    }
    m.split('|').any(|part| {
        let part = part.trim();
        if part.is_empty() || part == "*" {
            return true;
        }
        match part.split_once('*') {
            None => part == name,
            Some((head, tail)) => {
                name.starts_with(head)
                    && name.ends_with(tail)
                    && name.len() >= head.len() + tail.len()
            }
        }
    })
}

fn log_line(row: &HookRow, run: &HookRun) {
    let line = format!(
        "[{}] {} {} exit={:?} {}ms {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        row.event,
        row.id,
        run.exit,
        run.ms,
        run.stderr.lines().next().unwrap_or("").chars().take(160).collect::<String>()
    );
    if let Some(dir) = Path::new(HOOK_LOG).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(HOOK_LOG) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// 真正跑一条命令。同步实现，外面用 spawn_blocking 包一层。
///
/// 不用 `wait_with_output`：那个没有超时，脚本挂住就永远回不来。
fn run_command(row: &HookRow, payload: &serde_json::Value) -> HookRun {
    let started = Instant::now();
    let text = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());

    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("cmd");
        // 事件体一律 UTF-8。中文 Windows 的 PowerShell 默认按 GBK 读管道，
        // 一个汉字就能被拆成非法转义让 ConvertFrom-Json 直接失败 ——
        // 先切 65001，脚本里不用再自己设一遍编码。
        c.arg("/C").arg(format!("chcp 65001 >NUL & {}", row.command));
        // 每次工具调用都弹一个黑框，比不装钩子还烦人。
        c.creation_flags(0x0800_0000);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = std::process::Command::new("sh");
        c.arg("-c").arg(&row.command);
        c
    };

    let mut child = match cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return HookRun {
                id: row.id.clone(),
                ok: false,
                exit: None,
                stdout: String::new(),
                stderr: format!("起不来：{e}"),
                ms: started.elapsed().as_millis(),
            }
        }
    };

    if let Some(si) = child.stdin.as_mut() {
        let _ = si.write_all(text.as_bytes());
    }
    // 关掉 stdin：不少脚本是"读到 EOF 才开始干活"的。
    drop(child.stdin.take());

    let timeout = Duration::from_secs(row.timeout.max(1));
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    timed_out = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                return HookRun {
                    id: row.id.clone(),
                    ok: false,
                    exit: None,
                    stdout: String::new(),
                    stderr: format!("等待失败：{e}"),
                    ms: started.elapsed().as_millis(),
                }
            }
        }
    }

    // 进程结束后把两根管子读完：先 wait 再读，避免子进程被自己的输出阻塞。
    // 用 lossy 解码：脚本按 GBK 写一行中文不该让整段输出变成空串。
    let mut out = String::new();
    let mut err = String::new();
    if let Some(mut s) = child.stdout.take() {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        out = String::from_utf8_lossy(&buf).to_string();
    }
    if let Some(mut s) = child.stderr.take() {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        err = String::from_utf8_lossy(&buf).to_string();
    }
    let status = child.wait().ok();
    let exit = if timed_out {
        None
    } else {
        status.and_then(|s| s.code())
    };

    HookRun {
        id: row.id.clone(),
        ok: !timed_out && exit == Some(0),
        exit,
        stdout: out,
        stderr: if timed_out {
            format!("超时（{}s）已杀掉", row.timeout)
        } else {
            err
        },
        ms: started.elapsed().as_millis(),
    }
}

fn parse_verdict(row: &HookRow, run: &HookRun) -> Verdict {
    let mut v = Verdict::default();
    let out = run.stdout.trim();
    if let Ok(j) = serde_json::from_str::<serde_json::Value>(out) {
        // 两种写法都认：Claude Code 的 hookSpecificOutput，和直接平铺的简写。
        let d = j
            .pointer("/decision")
            .or_else(|| j.pointer("/hookSpecificOutput/permissionDecision"))
            .and_then(|x| x.as_str())
            .unwrap_or("");
        if matches!(d, "block" | "deny") {
            v.block = true;
        }
        v.reason = j
            .pointer("/reason")
            .or_else(|| j.pointer("/hookSpecificOutput/permissionDecisionReason"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        v.context = j
            .pointer("/context")
            .or_else(|| j.pointer("/hookSpecificOutput/additionalContext"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
    }
    // 退出码 2 = 拦下。理由优先取 stderr（Claude Code 的约定），但脚本作者
    // 十有八九会顺手 print 到 stdout —— 两边都收，总比回一句"没有给理由"强。
    if run.exit == Some(2) {
        v.block = true;
        if v.reason.is_empty() {
            let err = run.stderr.trim();
            let out = run.stdout.trim();
            v.reason = if !err.is_empty() {
                err.to_string()
            } else if !out.starts_with('{') {
                out.to_string()
            } else {
                String::new()
            };
        }
    }
    if v.reason.is_empty() && v.block {
        v.reason = format!("被钩子 {} 拦下（没有给理由）", row.id);
    }
    // 非 JSON 的 stdout 在 user_prompt 上当作补充上下文 —— 打印一段话就能注入。
    if v.context.is_empty() && row.event == "user_prompt" && !out.is_empty() && !out.starts_with('{') {
        v.context = out.to_string();
    }
    v
}

async fn fire(event: &str, mut payload: serde_json::Value, name: &str) -> Vec<(HookRow, HookRun)> {
    if payload.get("event").is_none() {
        payload["event"] = serde_json::Value::String(event.to_string());
    }
    let rows: Vec<HookRow> = enabled_for(event)
        .into_iter()
        .filter(|h| event != "pre_tool" && event != "post_tool" || matcher_hit(&h.matcher, name))
        .collect();
    let mut out = Vec::new();
    for row in rows {
        let p = payload.clone();
        let r = row.clone();
        let run = tokio::task::spawn_blocking(move || run_command(&r, &p))
            .await
            .unwrap_or_else(|e| HookRun {
                id: row.id.clone(),
                ok: false,
                exit: None,
                stdout: String::new(),
                stderr: format!("任务失败：{e}"),
                ms: 0,
            });
        log_line(&row, &run);
        out.push((row, run));
    }
    out
}

/// 工具执行前。任意一条拦下就返回拦下的理由（后面几条不再跑）。
pub async fn pre_tool(tool: &str, arguments: &str) -> Verdict {
    let payload = serde_json::json!({
        "event": "pre_tool",
        "tool": tool,
        "arguments": arguments,
        "cwd": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
    });
    let mut v = Verdict::default();
    for (row, run) in fire("pre_tool", payload, tool).await {
        let one = parse_verdict(&row, &run);
        if one.block {
            return one;
        }
        if v.context.is_empty() {
            v.context = one.context;
        }
    }
    v
}

/// 工具执行之后。只记录，不改变结果；stdout 里的 context 会拼进工具结果末尾，
/// 让模型知道"这次写入被格式化过了"这类后处理。
pub async fn post_tool(tool: &str, arguments: &str, ok: bool, output: &str) -> String {
    let payload = serde_json::json!({
        "event": "post_tool",
        "tool": tool,
        "arguments": arguments,
        "ok": ok,
        "output": output.chars().take(4000).collect::<String>(),
    });
    let mut notes = String::new();
    for (row, run) in fire("post_tool", payload, tool).await {
        let one = parse_verdict(&row, &run);
        if !one.context.is_empty() {
            notes.push_str(&format!("\n[钩子 {}] {}", row.id, one.context));
        }
    }
    notes
}

/// 用户提交一句话、还没进拆解器。
pub async fn user_prompt(prompt: &str, session: &str) -> Verdict {
    let payload = serde_json::json!({
        "event": "user_prompt",
        "prompt": prompt,
        "session": session,
        "cwd": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
    });
    let mut v = Verdict::default();
    for (row, run) in fire("user_prompt", payload, "").await {
        let one = parse_verdict(&row, &run);
        if one.block {
            return one;
        }
        if v.context.is_empty() {
            v.context = one.context;
        }
    }
    v
}

/// 一轮结束。后台跑，不等它 —— 收尾脚本再慢也不该让界面卡在"正在跑"。
pub fn stop_bg(payload: serde_json::Value) {
    if enabled_for("stop").is_empty() {
        return;
    }
    tokio::spawn(async move {
        let _ = fire("stop", payload, "").await;
    });
}

/// 给界面的「试跑」用：拿一份假的事件体跑一次，返回原始输出。
pub async fn probe(row: HookRow) -> HookRun {
    let payload = serde_json::json!({
        "event": row.event,
        "tool": "fs.write",
        "arguments": "{\"path\":\"demo.txt\",\"content\":\"hi\"}",
        "ok": true,
        "output": "已写入 demo.txt（2 字节）",
        "prompt": "试一下钩子",
        "session": "ses_demo",
        "cwd": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
        "probe": true,
    });
    tokio::task::spawn_blocking(move || {
        let r = run_command(&row, &payload);
        log_line(&row, &r);
        r
    })
    .await
    .unwrap_or_else(|e| HookRun {
        id: "probe".into(),
        ok: false,
        exit: None,
        stdout: String::new(),
        stderr: format!("任务失败：{e}"),
        ms: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matcher_glob_and_alternation() {
        assert!(matcher_hit("*", "fs.write"));
        assert!(matcher_hit("", "fs.write"));
        assert!(matcher_hit("fs.write", "fs.write"));
        assert!(!matcher_hit("fs.write", "fs.read"));
        assert!(matcher_hit("fs.*", "fs.read"));
        assert!(matcher_hit("she*|fs.*", "shell.exec"));
        assert!(!matcher_hit("she*|fs.*", "web.search"));
        // 前缀后缀不能重叠到同一个字符上
        assert!(!matcher_hit("fs.", "fs"));
    }

    #[test]
    fn verdict_reads_both_shapes() {
        let row = HookRow {
            id: "h1".into(),
            event: "pre_tool".into(),
            matcher: "*".into(),
            command: "true".into(),
            timeout: 5,
            enabled: true,
        };
        let run = HookRun {
            id: "h1".into(),
            ok: true,
            exit: Some(0),
            stdout: r#"{"decision":"deny","reason":"别写这个文件"}"#.into(),
            stderr: String::new(),
            ms: 1,
        };
        let v = parse_verdict(&row, &run);
        assert!(v.block);
        assert_eq!(v.reason, "别写这个文件");
    }
}
