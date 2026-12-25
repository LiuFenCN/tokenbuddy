//! Windows 原生桌面工具。
//!
//! 这一层只补原生窗口：网页仍然走 `browser.*`（CDP），工作区文件仍然走 `fs.*`，
//! 不会为了桌面操作再造一套浏览器自动化或文件工具。
//!
//! 三个工具的分工：
//! - `desktop.windows` / `desktop.observe`：只读观察，风险 `Read`；
//! - `desktop.act`：点击/输入/按键/滚轮/拖动，风险 `ExternalSideEffect`，
//!   并且**自己拥有本地确认**——`ToolRegistry` 看到 `local_approval()` 就跳过
//!   Web/托管审批，由工具弹出本机原生确认窗；远程令牌、MCP、auto/steward
//!   都按不到那个按钮。

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};

use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::domain::entity::RiskLevel;
use crate::domain::event::{ApprovalDecision, ApprovalKind};
use crate::store::WorkEvidence;
use crate::tools::{Tool, ToolContext, ToolOutcome};

pub mod confirm;
pub mod policy;
pub mod share;
#[cfg(windows)]
pub mod win;

use confirm::format_confirm_text;

pub struct DesktopWindowsTool;
pub struct DesktopObserveTool;
pub struct DesktopActTool;

/* ================================================================== *
 * 切片 C：动作后本地核验 + 无进展/重复动作守卫 + 工单证据
 * ================================================================== */

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// 本地观察到的效果与预期一致（未给预期时 = 检测到可见变化）
    Applied,
    /// 本地观察明确与预期相反（如要求画面变化但前后完全一致）
    Contradicted,
    /// 观察不到或没有可核验的预期：不当作成功
    Unknown,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Applied => "applied",
            Verdict::Contradicted => "contradicted",
            Verdict::Unknown => "unknown",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Verdict::Applied => "已生效",
            Verdict::Contradicted => "未达预期",
            Verdict::Unknown => "无法确认",
        }
    }
    fn is_applied(self) -> bool {
        self == Verdict::Applied
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expect {
    /// 未指定具体预期：有可见变化算 applied，无变化/抓不到算 unknown
    Auto,
    /// 画面应与动作前不同
    ScreenChanged,
    /// 窗口标题应变化
    TitleChanged,
    /// 窗口标题应包含指定文本
    TitleContains(String),
    /// 动作后的 UIA 树应包含指定控件标签/文本（只读树，不读输入框正文）
    UiaContains(String),
}

fn parse_expect(args: &Value) -> Result<Expect, String> {
    let raw = args
        .get("expect")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    let value = args
        .get("expect_value")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let need = |name: &str| -> Result<String, String> {
        let v = value
            .clone()
            .ok_or_else(|| format!("expect={name} 需要同时填 expect_value（要核对的标题或 UIA 标签片段）"))?;
        if v.chars().count() > 80 {
            return Err("expect_value 最多 80 字符".into());
        }
        Ok(v)
    };
    match raw.as_str() {
        "" | "auto" => Ok(Expect::Auto),
        "screen_changed" => Ok(Expect::ScreenChanged),
        "title_changed" => Ok(Expect::TitleChanged),
        "title_contains" => Ok(Expect::TitleContains(need("title_contains")?)),
        "uia_contains" => Ok(Expect::UiaContains(need("uia_contains")?)),
        other => Err(format!(
            "不支持的 expect：{other}（支持 auto / screen_changed / title_changed / title_contains / uia_contains）"
        )),
    }
}

#[derive(Clone, Debug, Default)]
struct ActGuard {
    last: Option<u64>,
    /// 连续同一动作次数（observe 会清零）
    repeat: u32,
    /// 连续未通过核验次数（applied 或 observe 清零）
    stall: u32,
    blocked: Option<String>,
}

static ACT_GUARDS: OnceLock<Mutex<HashMap<String, ActGuard>>> = OnceLock::new();

fn guard_map() -> &'static Mutex<HashMap<String, ActGuard>> {
    ACT_GUARDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn guard_key(cx: &ToolContext) -> String {
    format!(
        "{}|{}|{}",
        cx.emit.run_id().as_str(),
        cx.emit.agent().as_str(),
        cx.emit.task_id().as_str()
    )
}

fn action_fingerprint(window: &str, action: &win::Action) -> u64 {
    let mut h = DefaultHasher::new();
    window.hash(&mut h);
    match action {
        win::Action::Click {
            x,
            y,
            button,
            count,
        } => {
            "click".hash(&mut h);
            x.hash(&mut h);
            y.hash(&mut h);
            matches!(button, win::MouseButton::Right).hash(&mut h);
            count.hash(&mut h);
        }
        win::Action::Type { text } => {
            "type".hash(&mut h);
            text.hash(&mut h);
        }
        win::Action::Key { chord } => {
            "key".hash(&mut h);
            chord.hash(&mut h);
        }
        win::Action::Scroll { x, y, lines } => {
            "scroll".hash(&mut h);
            x.hash(&mut h);
            y.hash(&mut h);
            lines.hash(&mut h);
        }
        win::Action::Drag {
            x,
            y,
            x2,
            y2,
            duration_ms,
        } => {
            "drag".hash(&mut h);
            x.hash(&mut h);
            y.hash(&mut h);
            x2.hash(&mut h);
            y2.hash(&mut h);
            duration_ms.hash(&mut h);
        }
    }
    h.finish()
}

fn guard_check(cx: &ToolContext, fp: u64) -> Result<(), String> {
    let map = guard_map().lock().unwrap_or_else(|e| e.into_inner());
    let Some(g) = map.get(&guard_key(cx)) else {
        return Ok(());
    };
    if let Some(reason) = &g.blocked {
        return Err(format!(
            "桌面动作守卫已暂停本任务的输入：{reason}。请先调用 desktop.observe 重新看清当前窗口并重新规划，不要继续盲试同一个动作。"
        ));
    }
    if g.last == Some(fp) && g.repeat >= 3 {
        return Err(
            "同一桌面动作已经连续执行 3 次；第 4 次被守卫拦下，未弹确认窗也未发送输入。请先 desktop.observe 重新观察，再决定是否需要不同的动作。"
                .into(),
        );
    }
    Ok(())
}

fn guard_reset(cx: &ToolContext) {
    let mut map = guard_map().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(&guard_key(cx));
}

/// 记录一次已执行/未成功执行的动作；返回 None 或触发暂停的原因。
fn guard_record(cx: &ToolContext, fp: u64, verdict: Verdict, action_label: &str) -> Option<String> {
    let mut map = guard_map().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > 300 {
        // 守卫只是短期刹车，不是审计；条目太多时整体清空不会影响安全边界。
        map.clear();
    }
    let g = map.entry(guard_key(cx)).or_default();
    if g.last == Some(fp) {
        g.repeat = g.repeat.saturating_add(1);
    } else {
        g.last = Some(fp);
        g.repeat = 1;
    }
    if verdict.is_applied() {
        g.stall = 0;
    } else {
        g.stall = g.stall.saturating_add(1);
    }
    if g.repeat >= 4 {
        g.blocked = Some(format!("同一动作已连续 4 次（{action_label}）"));
    }
    if g.stall >= 3 {
        g.blocked = Some(format!(
            "连续 3 次动作未通过本地核验（最近一次：{action_label}）"
        ));
    }
    if g.blocked.is_some() {
        g.blocked.clone()
    } else {
        None
    }
}

fn evaluate_verdict(
    expect: &Expect,
    outcome: &win::ActOutcome,
    uia_text: Option<&str>,
) -> (Verdict, String) {
    let settle_note = if outcome.settled {
        format!("画面在 {}ms 内稳定", outcome.settle_ms)
    } else {
        format!("{}ms 内画面未完全稳定，按最后可见帧判断", outcome.settle_ms)
    };
    match expect {
        Expect::Auto => match (outcome.before_sig, outcome.after_sig) {
            (Some(a), Some(b)) if a != b => (
                Verdict::Applied,
                format!("检测到可见画面变化（未指定具体预期；{settle_note}）"),
            ),
            (Some(_), Some(_)) => (
                Verdict::Unknown,
                "画面与动作前一致，未观察到可见变化；无法确认动作是否生效（如复制、粘贴、快捷键等可能没有界面变化）。请用 desktop.observe 核对，或给 expect 指定明确预期。".into(),
            ),
            _ => (
                Verdict::Unknown,
                format!("无法抓取动作前后画面，缺少本地变化证据（{settle_note}）"),
            ),
        },
        Expect::ScreenChanged => match (outcome.before_sig, outcome.after_sig) {
            (Some(a), Some(b)) if a != b => (
                Verdict::Applied,
                format!("画面较动作前发生变化（{settle_note}）"),
            ),
            (Some(_), Some(_)) => (
                Verdict::Contradicted,
                format!("画面与动作前完全一致，未见预期的画面变化（{settle_note}）"),
            ),
            _ => (
                Verdict::Unknown,
                format!("无法抓取动作前后画面，无法核对画面变化（{settle_note}）"),
            ),
        },
        Expect::TitleChanged => match &outcome.after {
            Some(a) if a.title != outcome.before_title => (
                Verdict::Applied,
                format!(
                    "窗口标题已从「{}」变为「{}」",
                    clip(&outcome.before_title, 40),
                    clip(&a.title, 40)
                ),
            ),
            Some(a) => (
                Verdict::Contradicted,
                format!("窗口标题没有变化（仍为「{}」）", clip(&a.title, 40)),
            ),
            None => (
                Verdict::Unknown,
                "动作后读不到目标窗口（可能已关闭），无法核对标题变化".into(),
            ),
        },
        Expect::TitleContains(want) => match &outcome.after {
            Some(a) if a.title.contains(want) => (
                Verdict::Applied,
                format!("窗口标题包含「{}」（当前「{}」）", clip(want, 40), clip(&a.title, 60)),
            ),
            Some(a) => (
                Verdict::Contradicted,
                format!(
                    "窗口标题「{}」不含预期文本「{}」",
                    clip(&a.title, 40),
                    clip(want, 40)
                ),
            ),
            None => (
                Verdict::Unknown,
                "动作后读不到目标窗口（可能已关闭），无法核对标题".into(),
            ),
        },
        Expect::UiaContains(want) => match uia_text {
            Some(text) if text.contains(want) => (
                Verdict::Applied,
                format!("动作后的 UIA 语义树中出现「{}」", clip(want, 40)),
            ),
            Some(_) => (
                Verdict::Contradicted,
                format!("动作后的 UIA 语义树中没有找到「{}」", clip(want, 40)),
            ),
            None => (
                Verdict::Unknown,
                "UIA 语义树读取失败，无法核对控件标签".into(),
            ),
        },
    }
}

fn parse_work_id(args: &Value) -> Result<Option<String>, String> {
    let Some(raw) = args.get("work_id").and_then(Value::as_str).map(str::trim) else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.chars().count() > 100 || raw.chars().any(char::is_whitespace) {
        return Err("work_id 需要是工单 id（work.list 能看到），不能带空白，最长 100 字符".into());
    }
    Ok(Some(raw.to_string()))
}

impl Tool for DesktopWindowsTool {
    fn name(&self) -> &str {
        "desktop.windows"
    }

    fn description(&self) -> &str {
        "列出 Windows 桌面上的可见顶层窗口（标识、进程、标题、位置、是否前台）。\
         只读；操作原生应用前先用它拿窗口标识，再用 desktop.observe 看窗口里有什么。\
         网页仍用 browser.*，不要用这个工具。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 80, "description": "最多返回多少个窗口，默认 40"},
                "include_minimized": {"type": "boolean", "description": "是否包含最小化窗口，默认 false"}
            }
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    fn call<'a>(
        &'a self,
        args: Value,
        _cx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(40)
                .clamp(1, 80) as usize;
            let include_minimized = args
                .get("include_minimized")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let windows = win::list_windows(limit, include_minimized);
            if windows.is_empty() {
                return ToolOutcome::ok("当前没有可列出的可见顶层窗口。");
            }
            let mut out = format!(
                "可见顶层窗口（按 Z 序，共列出 {} 个；window 标识格式为 PID:0xHWND）：\n",
                windows.len()
            );
            for (i, w) in windows.iter().enumerate() {
                let state = if w.foreground {
                    "前台"
                } else if w.minimized {
                    "最小化"
                } else if w.maximized {
                    "最大化"
                } else {
                    "正常"
                };
                out.push_str(&format!(
                    "{}. {} — window={} 进程={} 区域=({},{},{},{}) 状态={}\n",
                    i + 1,
                    w.title,
                    w.id(),
                    w.process,
                    w.rect.left,
                    w.rect.top,
                    w.rect.width(),
                    w.rect.height(),
                    state
                ));
            }
            out.push_str("下一步：对目标窗口调用 desktop.observe（window 传上面的 window 值）。");
            ToolOutcome::ok(out)
        })
    }
}

impl Tool for DesktopObserveTool {
    fn name(&self) -> &str {
        "desktop.observe"
    }

    fn description(&self) -> &str {
        "只读观察一个 Windows 原生窗口：返回窗口信息 + UIA 控件语义树（角色、标签、位置、启用/焦点状态），\
         按需把窗口截图 PNG 保存到工作区。不会读取输入框/文档正文，密码框只显示「受保护」。\
         不移动鼠标、不按键；要操作请用 desktop.act。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "window": {"type": "string", "description": "窗口标识，格式 PID:0xHWND（来自 desktop.windows）；不填则观察当前前台窗口"},
                "include_screenshot": {"type": "boolean", "description": "是否把窗口截图保存为 PNG 到工作区，默认 false"},
                "screenshot_path": {"type": "string", "description": "截图保存到工作区的相对路径；不填自动生成 desktop-shot-*.png"},
                "max_nodes": {"type": "integer", "minimum": 10, "maximum": 200, "description": "UIA 树最多输出多少节点，默认 80"},
                "max_depth": {"type": "integer", "minimum": 1, "maximum": 12, "description": "UIA 树最大深度，默认 8"}
            }
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    fn call<'a>(
        &'a self,
        args: Value,
        cx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let window = args
                .get("window")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let include_shot = args
                .get("include_screenshot")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let shot_path = args
                .get("screenshot_path")
                .and_then(Value::as_str)
                .map(str::to_string);
            let max_nodes = args
                .get("max_nodes")
                .and_then(Value::as_u64)
                .unwrap_or(80)
                .clamp(10, 200) as usize;
            let max_depth = args
                .get("max_depth")
                .and_then(Value::as_u64)
                .unwrap_or(8)
                .clamp(1, 12) as usize;

            let target = match window {
                Some(w) => w,
                None => match win::foreground_window_ref() {
                    Ok(w) => w,
                    Err(e) => return ToolOutcome::err(e),
                },
            };
            let info = match win::read_target(&target) {
                Ok(i) => i,
                Err(e) => return ToolOutcome::err(e),
            };
            let ws = cx.ws.clone();
            let shot_info = info.clone();
            let res = tokio::task::spawn_blocking(move || {
                let obs = win::observe(&info, max_nodes, max_depth);
                let shot = if include_shot {
                    Some(win::save_window_png(&shot_info, &ws, shot_path.as_deref()))
                } else {
                    None
                };
                (obs, shot)
            })
            .await;

            let (obs, shot) = match res {
                Ok(v) => v,
                Err(e) => return ToolOutcome::err(format!("观察线程失败：{e}")),
            };
            // 一次成功的重新观察 = 重新看清当前状态；清掉动作守卫的刹车与重复计数。
            guard_reset(cx);
            let w = &obs.window;
            let mut out = format!(
                "窗口：{}\n标识：{}\n进程：{}（PID {}）\n类名：{}\n区域：({},{},{},{})｜前台={} 最小化={} 最大化={}\n",
                w.title,
                w.id(),
                w.process,
                w.pid,
                w.class,
                w.rect.left,
                w.rect.top,
                w.rect.width(),
                w.rect.height(),
                w.foreground,
                w.minimized,
                w.maximized
            );
            out.push_str("隐私边界：UIA 树只含结构与控件标签，不读输入框/文档正文；密码框标为「受保护」。\n");
            out.push_str(&format!("UIA 语义树（{} 节点）：\n", obs.uia_nodes));
            out.push_str(&obs.uia);
            out.push('\n');
            if let Some(shot) = shot {
                match shot {
                    Ok((rel, sw, sh, bytes)) => out.push_str(&format!(
                        "截图已保存：{rel}（{sw}x{sh}，{} KB）\n",
                        bytes / 1024
                    )),
                    Err(e) => out.push_str(&format!("截图失败，未生成文件：{e}\n")),
                }
            } else {
                out.push_str("未截图（需要时传 include_screenshot=true）。\n");
            }
            out.push_str("下一步：要操作这个窗口，用 desktop.act 并传同一个 window；坐标用屏幕物理像素。");
            ToolOutcome::ok(out)
        })
    }
}

impl Tool for DesktopActTool {
    fn name(&self) -> &str {
        "desktop.act"
    }

    fn description(&self) -> &str {
        "直接在 Windows 桌面原生窗口上执行一次输入：点击、输入文字、按键/组合键、滚轮、拖动。\
         每次调用都会在运行 TokenBuddy 的本机弹出独立确认窗；远程页面、MCP、托管/全自动模式都不能代批。\
         策略地板先挡明确危险项：TokenBuddy 自身、系统安全/登录进程、密码/受保护输入框的点击/输入/粘贴。\
         确认后目标窗口身份/标题/位置变化会取消，不重试，不自动提权。\
         动作后会等待画面稳定并做本地核验：applied=达到预期；contradicted=明确未达预期；unknown=无法确认（不当作成功）。\
         连续未通过核验或用同一动作反复盲试会被守卫暂停，需先 desktop.observe 重新观察。\
         可传 work_id 把本机确认记录、核验结论和动作后截图挂到工单证据（GUI 副作用不可撤回）。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["window", "action"],
            "properties": {
                "window": {"type": "string", "description": "目标窗口标识 PID:0xHWND（先用 desktop.observe 看清它）"},
                "action": {"type": "string", "enum": ["click", "type", "key", "scroll", "drag"], "description": "动作类型"},
                "x": {"type": "integer", "description": "click/drag 起点、scroll 可选落点的屏幕物理像素 X；坐标来自 UIA bounds"},
                "y": {"type": "integer", "description": "click/drag 起点、scroll 可选落点的屏幕物理像素 Y"},
                "button": {"type": "string", "enum": ["left", "right"], "description": "click 用左键还是右键，默认 left"},
                "count": {"type": "integer", "minimum": 1, "maximum": 2, "description": "click 次数，1=单击，2=双击，默认 1"},
                "text": {"type": "string", "description": "type 时输入的文本，最多 600 字符"},
                "key": {"type": "string", "description": "key 时的按键或组合键，如 enter、tab、esc、ctrl+c、ctrl+shift+s、f5"},
                "lines": {"type": "integer", "minimum": -20, "maximum": 20, "description": "scroll 滚动格数；正数向上，负数向下"},
                "x2": {"type": "integer", "description": "drag 终点 X"},
                "y2": {"type": "integer", "description": "drag 终点 Y"},
                "duration_ms": {"type": "integer", "minimum": 200, "maximum": 2000, "description": "drag 持续时间毫秒，默认 500"},
                "expect": {"type": "string", "enum": ["auto", "screen_changed", "title_changed", "title_contains", "uia_contains"], "description": "动作后本地核验什么。默认 auto：画面有可见变化算 applied，无变化/抓不到算 unknown。复制等无可见效果的动作建议给明确预期或事后 observe"},
                "expect_value": {"type": "string", "description": "expect=title_contains 或 uia_contains 时要核对的标题/控件标签片段（最多 80 字符）"},
                "work_id": {"type": "string", "description": "可选工单 id：传了会保存动作后截图，并把本机确认记录、核验结论、截图路径挂到该工单作为不可撤回的证据"}
            }
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::ExternalSideEffect
    }

    /// 桌面输入必须走原生本机确认，不能被 Web 远程审批 / auto / steward 代批。
    fn local_approval(&self) -> bool {
        true
    }

    fn precheck(&self, args: &Value, cx: &ToolContext) -> Option<ToolOutcome> {
        let window = args.get("window").and_then(Value::as_str).unwrap_or("").trim();
        if window.is_empty() {
            return Some(ToolOutcome::err(
                "desktop.act 必须指定 window（PID:0xHWND）。先用 desktop.windows / desktop.observe 确认目标，不要盲点。",
            ));
        }
        let action = match parse_action(args) {
            Ok(a) => a,
            Err(e) => return Some(ToolOutcome::err(e)),
        };
        if let Err(e) = parse_expect(args) {
            return Some(ToolOutcome::err(e));
        }
        if let Err(e) = parse_work_id(args) {
            return Some(ToolOutcome::err(e));
        }
        let fp = action_fingerprint(window, &action);
        if let Err(e) = guard_check(cx, fp) {
            return Some(ToolOutcome::err(e));
        }
        None
    }

    fn call<'a>(
        &'a self,
        args: Value,
        cx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let window = match args.get("window").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => s.trim().to_string(),
                _ => return ToolOutcome::err("缺少 window（PID:0xHWND）"),
            };
            let action = match parse_action(&args) {
                Ok(a) => a,
                Err(e) => return ToolOutcome::err(e),
            };
            let expect = match parse_expect(&args) {
                Ok(e) => e,
                Err(e) => return ToolOutcome::err(e),
            };
            let work_id = match parse_work_id(&args) {
                Ok(w) => w,
                Err(e) => return ToolOutcome::err(e),
            };
            let fp = action_fingerprint(&window, &action);
            if let Err(e) = guard_check(cx, fp) {
                return ToolOutcome::err(e);
            }
            let info = match win::read_target(&window) {
                Ok(i) => i,
                Err(e) => return ToolOutcome::err(e),
            };
            if info.minimized {
                return ToolOutcome::err(
                    "目标窗口已最小化。请先让用户恢复窗口，或改用不依赖最小化窗口的方式；本工具不会替你解锁/恢复窗口。",
                );
            }
            if let Err(e) = policy::check_window(&info) {
                return ToolOutcome::denied(format!(
                    "桌面动作策略拒绝：{e} 没有弹确认窗，也没有发送任何输入。"
                ));
            }
            let binding = win::TargetBinding::from_info(&info);

            // 坐标在弹确认窗之前就先校验一次；非法坐标不要浪费用户一次确认。
            for (x, y) in action.coordinates() {
                if !binding.rect.contains(x, y) {
                    return ToolOutcome::err(format!(
                        "坐标 ({x},{y}) 不在目标窗口范围 ({},{},{},{}) 内，已拒绝；请重新用 desktop.observe 获取控件位置",
                        binding.rect.left,
                        binding.rect.top,
                        binding.rect.right,
                        binding.rect.bottom
                    ));
                }
            }

            // 切片 E 策略地板：受保护输入框（密码框）不弹确认窗、不发送输入。
            // UIA 探测放到 blocking 线程，避免慢查询卡住异步运行时。
            let probe_info = info.clone();
            let probe_action = action.clone();
            match tokio::task::spawn_blocking(move || {
                policy::check_sensitive(&probe_info, &probe_action)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return ToolOutcome::denied(format!(
                        "桌面动作策略拒绝：{e} 没有弹确认窗，也没有发送任何输入。"
                    ))
                }
                Err(e) => {
                    return ToolOutcome::err(format!("受保护控件检查线程失败，未执行：{e}"))
                }
            }

            let title = format!("本机确认：{}「{}」", action.verb(), clip(&binding.title, 32));
            let detail = format!(
                "{} — {}｜区域 ({},{},{},{})。这次确认必须在本机弹窗点「确定」；远程/MCP/托管模式不能代批。",
                binding.label(),
                action.summary(),
                binding.rect.left,
                binding.rect.top,
                binding.rect.width(),
                binding.rect.height()
            );
            let identity = super::approval_identity("desktop.act", &args);
            let warning = match work_id.as_deref() {
                Some(wid) => format!(
                    "确认后，这一次输入会直接发送给上面的窗口。\n动作后会保存一张窗口截图，并把本机确认记录、本地核验结论和截图路径挂到工单 {wid} 作为证据（截图保存在工作区）。\nGUI 外部副作用不可撤回。"
                ),
                None => "确认后，这一次输入会直接发送给上面的窗口。".to_string(),
            };
            let warning = match policy::risk_notice(&info) {
                Some(notice) => format!("{notice}\n{warning}"),
                None => warning,
            };
            let confirm_text = format_confirm_text(
                &format!("{} — {}", action.verb(), action.summary()),
                &binding.label(),
                &format!(
                    "窗口区域：({},{},{},{})（屏幕物理像素）",
                    binding.rect.left,
                    binding.rect.top,
                    binding.rect.width(),
                    binding.rect.height()
                ),
                &warning,
            );

            let stop_epoch_at_start = win::stop_epoch();
            let decision = match cx
                .emit
                .ask_local_approval(
                    ApprovalKind::Tool,
                    RiskLevel::ExternalSideEffect,
                    &title,
                    &detail,
                    Some("desktop.act"),
                    Some(&identity),
                    confirm::confirm_local(
                        confirm_text,
                        cx.cancel.clone(),
                        stop_epoch_at_start,
                    ),
                )
                .await
            {
                Ok(d) => d,
                Err(e) => return ToolOutcome::err(format!("本机确认通道出错，未执行：{e}")),
            };
            if !win::allowed(decision) {
                let why = if win::stop_epoch() != stop_epoch_at_start {
                    "收到停止桌面会话的指令（可能是远程停止），本机确认已作废。"
                } else {
                    match decision {
                        ApprovalDecision::Expired => "本机确认窗 15 秒内没人点「确定」，已过期取消。",
                        ApprovalDecision::Cancelled => "本轮已取消，本机确认随之作废。",
                        _ => "没有在本机确认窗里点「确定」，动作未执行。",
                    }
                };
                return ToolOutcome::denied(format!(
                    "{why} 不要重试同一个动作；如果任务仍需要它，先向用户说明卡在本机确认。"
                ));
            }
            if cx.cancel.is_cancelled() {
                return ToolOutcome::denied("本轮已取消，桌面动作没有执行。");
            }
            if win::stop_epoch() != stop_epoch_at_start {
                return ToolOutcome::denied("收到停止桌面会话的指令，桌面动作没有发送。");
            }

            let want_image = work_id.is_some();
            let act = action.clone();
            let bind = binding.clone();
            let res = tokio::task::spawn_blocking(move || {
                win::perform_after_confirm(&act, &bind, want_image, stop_epoch_at_start)
            })
            .await;
            let action_label = format!("{}：{}", action.verb(), action.summary());
            match res {
                Ok(Ok(outcome)) => {
                    // 只有明确要求核对 UIA 标签时才读一次动作后的语义树（只读，不读输入框正文）。
                    let mut uia_text = None;
                    if matches!(&expect, Expect::UiaContains(_)) {
                        if let Some(after) = outcome.after.clone() {
                            if let Ok(obs) =
                                tokio::task::spawn_blocking(move || win::observe(&after, 120, 8))
                                    .await
                            {
                                if obs.uia_nodes > 0 {
                                    uia_text = Some(obs.uia);
                                }
                            }
                        }
                    }
                    let (verdict, reason) = evaluate_verdict(&expect, &outcome, uia_text.as_deref());
                    let blocked = guard_record(cx, fp, verdict, &action_label);

                    let mut evidence_msg = String::new();
                    if let Some(wid) = work_id.as_deref() {
                        let mut screenshot = String::new();
                        let shot_note: String;
                        if let Some((w, h, rgba)) = &outcome.after_image {
                            match win::save_evidence_png(&cx.ws, *w, *h, rgba) {
                                Ok((rel, bytes)) => {
                                    screenshot = rel.clone();
                                    shot_note = format!("；截图 {rel}（{} KB）", bytes / 1024);
                                }
                                Err(e) => {
                                    shot_note = format!("；截图保存失败：{e}");
                                }
                            }
                        } else {
                            shot_note = "；动作后没有抓到窗口截图".to_string();
                        }
                        let ev = WorkEvidence {
                            kind: "desktop_action".into(),
                            at: crate::bus::now_ms(),
                            actor: cx.emit.agent().as_str().to_string(),
                            action: action_label.clone(),
                            window: format!("{}:0x{:X}", binding.pid, binding.hwnd as usize),
                            target: clip(&binding.title, 100),
                            verdict: verdict.as_str().to_string(),
                            summary: clip(&reason, 300),
                            screenshot,
                            approved_by: "local:desktop-confirm".into(),
                            run_id: cx.emit.run_id().as_str().to_string(),
                            irreversible: true,
                        };
                        let attached = cx.emit.with_store(|s| s.append_work_evidence(wid, &ev));
                        match attached {
                            Ok(Some(_)) => {
                                evidence_msg = format!(
                                    "已挂到工单 {wid} 作为证据（本机确认 + 核验 {} + 不可撤回{shot_note}）。",
                                    verdict.as_str()
                                );
                            }
                            Ok(None) => {
                                evidence_msg = format!(
                                    "工单 {wid} 不存在，证据未挂上（动作已执行{shot_note}）。请用 work.list 核对工单 id。"
                                );
                            }
                            Err(e) => {
                                evidence_msg = format!(
                                    "证据挂到工单 {wid} 失败：{e}（动作已执行{shot_note}）。"
                                );
                            }
                        }
                    }

                    let mut out = format!(
                        "{}。\n本地核验：{}（{}）——{}\n",
                        outcome.message,
                        verdict.label(),
                        verdict.as_str(),
                        reason
                    );
                    if verdict.is_applied() {
                        out.push_str(
                            "本地观察与预期一致；仍不假定业务已经完成，可再用 desktop.observe 核对最终界面（GUI 外部副作用不可撤回）。",
                        );
                    } else {
                        out.push_str(
                            "核验未通过或无法确认，不当作成功：暂停后续同类动作，先用 desktop.observe 看清当前状态；若仍无进展，向用户说明或把工单转为等人/待验收，不要盲目重试。",
                        );
                    }
                    if !evidence_msg.is_empty() {
                        out.push('\n');
                        out.push_str(&evidence_msg);
                    }
                    if let Some(reason) = blocked {
                        out.push_str(&format!(
                            "\n动作守卫已暂停本任务后续 desktop.act：{reason}。先 desktop.observe 重新观察并重新规划，再继续。"
                        ));
                    }
                    if verdict.is_applied() {
                        ToolOutcome::ok(out)
                    } else {
                        ToolOutcome::err(out)
                    }
                }
                Ok(Err(e)) => {
                    let blocked = guard_record(cx, fp, Verdict::Unknown, &action_label);
                    let mut out = format!("桌面动作未执行或中断：{e}");
                    if let Some(reason) = blocked {
                        out.push_str(&format!(
                            "\n动作守卫已暂停本任务后续 desktop.act：{reason}。先 desktop.observe 重新观察并重新规划。"
                        ));
                    }
                    ToolOutcome::err(out)
                }
                Err(e) => {
                    let blocked = guard_record(cx, fp, Verdict::Unknown, &action_label);
                    let mut out = format!("桌面动作线程失败：{e}");
                    if let Some(reason) = blocked {
                        out.push_str(&format!(
                            "\n动作守卫已暂停本任务后续 desktop.act：{reason}。先 desktop.observe 重新观察并重新规划。"
                        ));
                    }
                    ToolOutcome::err(out)
                }
            }
        })
    }
}

fn parse_action(args: &Value) -> Result<win::Action, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let req_i32 = |name: &str| -> Result<i32, String> {
        args.get(name)
            .and_then(Value::as_i64)
            .map(|v| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
            .ok_or_else(|| format!("动作 {action} 需要整数参数 {name}"))
    };
    match action.as_str() {
        "click" => {
            let x = req_i32("x")?;
            let y = req_i32("y")?;
            let button = match args.get("button").and_then(Value::as_str).unwrap_or("left") {
                "left" => win::MouseButton::Left,
                "right" => win::MouseButton::Right,
                other => return Err(format!("button 只能是 left 或 right，收到 {other}")),
            };
            let count = args.get("count").and_then(Value::as_u64).unwrap_or(1).clamp(1, 2) as u8;
            Ok(win::Action::Click { x, y, button, count })
        }
        "type" => {
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "action=type 需要字符串参数 text".to_string())?;
            let n = text.chars().count();
            if n == 0 {
                return Err("text 不能为空".into());
            }
            if n > 600 {
                return Err(format!("text 有 {n} 字符，超过单次 600 字符上限；请分多次输入"));
            }
            Ok(win::Action::Type {
                text: text.to_string(),
            })
        }
        "key" => {
            let chord = args
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "action=key 需要参数 key，例如 enter 或 ctrl+c".to_string())?;
            if chord.len() > 40 {
                return Err("key 太长，单次只支持一个按键或组合键".into());
            }
            // 提前解析一次，把错误挡在确认窗之前。
            win::validate_chord(chord)?;
            Ok(win::Action::Key {
                chord: chord.to_string(),
            })
        }
        "scroll" => {
            let x = args.get("x").and_then(Value::as_i64).map(|v| v as i32);
            let y = args.get("y").and_then(Value::as_i64).map(|v| v as i32);
            if x.is_some() != y.is_some() {
                return Err("scroll 的 x 和 y 要么都填，要么都不填".into());
            }
            let lines = args
                .get("lines")
                .and_then(Value::as_i64)
                .ok_or_else(|| "action=scroll 需要整数参数 lines（正数向上，负数向下）".to_string())?;
            if lines == 0 || lines.abs() > 20 {
                return Err("lines 必须在 -20..=20 且不能为 0".into());
            }
            Ok(win::Action::Scroll {
                x,
                y,
                lines: lines as i32,
            })
        }
        "drag" => {
            let x = req_i32("x")?;
            let y = req_i32("y")?;
            let x2 = req_i32("x2")?;
            let y2 = req_i32("y2")?;
            let duration_ms = args
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(500)
                .clamp(200, 2000);
            Ok(win::Action::Drag {
                x,
                y,
                x2,
                y2,
                duration_ms,
            })
        }
        other => Err(format!(
            "不支持的 action：{other}（支持 click / type / key / scroll / drag）"
        )),
    }
}

fn clip(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_parser_clamps_and_rejects_bad_shapes() {
        assert!(parse_action(&json!({"action":"click","x":1,"y":2})).is_ok());
        assert!(parse_action(&json!({"action":"click","x":1})).is_err());
        assert!(parse_action(&json!({"action":"type","text":""})).is_err());
        assert!(parse_action(&json!({"action":"scroll","lines":0})).is_err());
        assert!(parse_action(&json!({"action":"scroll","x":1,"lines":2})).is_err());
        assert!(parse_action(&json!({"action":"key","key":"ctrl+c"})).is_ok());
        assert!(parse_action(&json!({"action":"key","key":"ctrl+"})).is_err());
    }

    #[test]
    fn expect_parser_requires_value_only_for_contains() {
        assert_eq!(parse_expect(&json!({})).unwrap(), Expect::Auto);
        assert_eq!(
            parse_expect(&json!({"expect":"screen_changed"})).unwrap(),
            Expect::ScreenChanged
        );
        assert_eq!(
            parse_expect(&json!({"expect":"title_contains","expect_value":"保存成功"})).unwrap(),
            Expect::TitleContains("保存成功".into())
        );
        assert!(parse_expect(&json!({"expect":"title_contains"})).is_err());
        assert!(parse_expect(&json!({"expect":"uia_contains","expect_value":"  "})).is_err());
        assert!(parse_expect(&json!({"expect":"mind_reading"})).is_err());
        // 长文本不进入确认窗，也不该在解析阶段被接受成核验条件。
        let long = "字".repeat(81);
        assert!(parse_expect(&json!({"expect":"title_contains","expect_value":long})).is_err());
    }

    fn test_outcome(
        before_sig: Option<u64>,
        after_sig: Option<u64>,
        before_title: &str,
        after_title: Option<&str>,
    ) -> win::ActOutcome {
        win::ActOutcome {
            message: "输入已发送".into(),
            before_title: before_title.into(),
            before_sig,
            after: after_title.map(|t| win::WindowInfo {
                hwnd: 1,
                pid: 1,
                process: "test.exe".into(),
                title: t.into(),
                class: "Test".into(),
                rect: win::Rect {
                    left: 0,
                    top: 0,
                    right: 100,
                    bottom: 100,
                },
                minimized: false,
                maximized: false,
                foreground: true,
            }),
            after_sig,
            after_image: None,
            settle_ms: 170,
            settled: true,
        }
    }

    #[test]
    fn verdicts_never_treat_unknown_as_success() {
        let unchanged = test_outcome(Some(7), Some(7), "标题", Some("标题"));
        assert_eq!(
            evaluate_verdict(&Expect::Auto, &unchanged, None).0,
            Verdict::Unknown
        );
        assert_eq!(
            evaluate_verdict(&Expect::ScreenChanged, &unchanged, None).0,
            Verdict::Contradicted
        );
        let changed = test_outcome(Some(7), Some(9), "标题", Some("标题"));
        assert_eq!(
            evaluate_verdict(&Expect::Auto, &changed, None).0,
            Verdict::Applied
        );
        assert_eq!(
            evaluate_verdict(&Expect::ScreenChanged, &changed, None).0,
            Verdict::Applied
        );
        // 抓不到画面时不能硬判成功，也不是“明确没变”。
        let blind = test_outcome(None, None, "标题", Some("标题"));
        assert_eq!(
            evaluate_verdict(&Expect::ScreenChanged, &blind, None).0,
            Verdict::Unknown
        );
    }

    #[test]
    fn verdicts_check_title_and_uia_expectations() {
        let renamed = test_outcome(Some(1), Some(1), "记事本", Some("另存为 - 记事本"));
        assert_eq!(
            evaluate_verdict(&Expect::TitleChanged, &renamed, None).0,
            Verdict::Applied
        );
        assert_eq!(
            evaluate_verdict(&Expect::TitleContains("另存为".into()), &renamed, None).0,
            Verdict::Applied
        );
        assert_eq!(
            evaluate_verdict(&Expect::TitleContains("下载".into()), &renamed, None).0,
            Verdict::Contradicted
        );
        assert_eq!(
            evaluate_verdict(&Expect::UiaContains("保存".into()), &renamed, Some("按钮「保存」")).0,
            Verdict::Applied
        );
        assert_eq!(
            evaluate_verdict(&Expect::UiaContains("保存".into()), &renamed, Some("按钮「取消」")).0,
            Verdict::Contradicted
        );
        assert_eq!(
            evaluate_verdict(&Expect::UiaContains("保存".into()), &renamed, None).0,
            Verdict::Unknown
        );
    }

    #[test]
    fn action_fingerprint_changes_with_secret_text_without_exposing_it() {
        let a = json!({"action":"type","text":"密码A"});
        let b = json!({"action":"type","text":"密码B"});
        let act_a = parse_action(&a).unwrap();
        let act_b = parse_action(&b).unwrap();
        assert_ne!(
            action_fingerprint("1:0x1", &act_a),
            action_fingerprint("1:0x1", &act_b)
        );
        assert_ne!(
            action_fingerprint("1:0x1", &act_a),
            action_fingerprint("1:0x2", &act_a)
        );
        assert!(!act_a.summary().contains("密码A"));
    }
}