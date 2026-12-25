//! Windows 桌面观察与输入原语。
//!
//! 本文件只做「机械动作」：枚举窗口、读 UIA 树、抓图、按输入。是否允许做、
//! 有没有在本机点过确认、目标变没变，由 `desktop.act` 按顺序把关。
//!
//! 几条写死的边界：
//! - **不读控件值**。UIA 只取控件类型、位置、启用/焦点等结构信息；密码框
//!   一律标「受保护」，Edit / Document / Text 不输出 Name，避免把字段正文
//!   或文档内容带进日志。
//! - **坐标全是屏幕物理像素**。UI 元素 bounds 与输入共用同一坐标系；
//!   多屏、混合 DPI 不做二次换算。
//! - **输入失败不重试、不提权**。`SendInput` 少发一个事件就按失败返回，
//!   已经按下的键/鼠标会尽量抬起，但绝不自动改发管理员进程。

use std::collections::hash_map::DefaultHasher;
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant};

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetWindowDC,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    IUIAutomation, IUIAutomationElement, IUIAutomationTreeWalker, CUIAutomation,
    UIA_CONTROLTYPE_ID, UIA_ButtonControlTypeId, UIA_CalendarControlTypeId,
    UIA_CheckBoxControlTypeId,
    UIA_ComboBoxControlTypeId, UIA_DataGridControlTypeId, UIA_DataItemControlTypeId,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_GroupControlTypeId,
    UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId, UIA_HyperlinkControlTypeId,
    UIA_ImageControlTypeId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
    UIA_MenuBarControlTypeId, UIA_MenuControlTypeId, UIA_MenuItemControlTypeId,
    UIA_PaneControlTypeId, UIA_ProgressBarControlTypeId, UIA_RadioButtonControlTypeId,
    UIA_ScrollBarControlTypeId, UIA_SeparatorControlTypeId, UIA_SliderControlTypeId,
    UIA_SpinnerControlTypeId, UIA_SplitButtonControlTypeId, UIA_StatusBarControlTypeId,
    UIA_TabControlTypeId, UIA_TabItemControlTypeId, UIA_TableControlTypeId,
    UIA_TextControlTypeId, UIA_ToolBarControlTypeId, UIA_ToolTipControlTypeId,
    UIA_TreeControlTypeId, UIA_TreeItemControlTypeId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD,
    INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, LASTINPUTINFO, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY, VK_0, VK_A, VK_BACK,
    VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_LEFT, VK_LWIN, VK_MENU,
    VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetWindowLongW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsChild, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, SetForegroundWindow, ShowWindow, GUITHREADINFO, GWL_EXSTYLE,
    SW_RESTORE, WS_EX_TOOLWINDOW,
};

use crate::domain::event::ApprovalDecision;

pub const MAX_SCREENSHOT_W: i32 = 2560;
pub const MAX_SCREENSHOT_H: i32 = 1600;
pub const MAX_UIA_NODES: usize = 200;
pub const MAX_UIA_CHARS: usize = 16_000;
const UIA_BUDGET: Duration = Duration::from_millis(450);
static DPI_ONCE: Once = Once::new();

/// 桌面会话的「停止世代」。远程停止、或本机停止共享时递增；
/// 正在确认/执行中的动作记住开始时的世代，发现变化就立刻让出控制，
/// 之后的新动作重新取世代，不会把整个进程永久锁死。
static STOP_EPOCH: AtomicU64 = AtomicU64::new(0);

pub fn stop_epoch() -> u64 {
    STOP_EPOCH.load(Ordering::SeqCst)
}

/// 请求停止当前桌面会话：确认窗作废，正在发送的输入在下一次 tick 退出。
pub fn request_stop() -> u64 {
    STOP_EPOCH.fetch_add(1, Ordering::SeqCst) + 1
}

/// 让本进程按物理像素工作，避免缩放显示器上 GetWindowRect / 截图 / UIA bounds
/// 与 SendInput 坐标错位。桌面壳通常已经由 tao 设过，失败就保持原状。
fn ensure_dpi_awareness() {
    DPI_ONCE.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }
    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
    pub fn center(&self) -> (i32, i32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }
    pub fn near(&self, other: &Rect) -> bool {
        const TOL: i32 = 2;
        (self.left - other.left).abs() <= TOL
            && (self.top - other.top).abs() <= TOL
            && (self.right - other.right).abs() <= TOL
            && (self.bottom - other.bottom).abs() <= TOL
    }
}

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub process: String,
    pub title: String,
    pub class: String,
    pub rect: Rect,
    pub minimized: bool,
    pub maximized: bool,
    pub foreground: bool,
}

impl WindowInfo {
    pub fn id(&self) -> String {
        format!("{}:0x{:X}", self.pid, self.hwnd as usize)
    }
    pub fn label(&self) -> String {
        format!("{}（PID {}，{}）", self.title, self.pid, self.process)
    }
}

pub fn foreground_window_ref() -> Result<String, String> {
    ensure_dpi_awareness();
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return Err("当前没有前台窗口；请先用 desktop.windows 选一个窗口并传 window".into());
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return Err("读不到前台窗口的进程号；请传 window".into());
    }
    Ok(format!("{pid}:0x{:X}", hwnd.0 as usize))
}

pub fn parse_window_ref(s: &str) -> Result<(u32, isize), String> {
    let s = s.trim();
    let (pid_s, hwnd_s) = s
        .split_once(':')
        .ok_or_else(|| "窗口标识格式应为 `PID:0xHWND`（从 desktop.windows 列表里取）".to_string())?;
    let pid: u32 = pid_s
        .parse()
        .map_err(|_| format!("窗口标识里的 PID 不是数字：{pid_s}"))?;
    let hex = hwnd_s
        .strip_prefix("0x")
        .or_else(|| hwnd_s.strip_prefix("0X"))
        .ok_or_else(|| "窗口句柄要以 0x 开头".to_string())?;
    let hwnd = usize::from_str_radix(hex, 16).map_err(|_| format!("窗口句柄不是十六进制：{hwnd_s}"))?;
    if hwnd == 0 {
        return Err("窗口句柄不能是 0".into());
    }
    Ok((pid, hwnd as isize))
}

pub fn list_windows(limit: usize, include_minimized: bool) -> Vec<WindowInfo> {
    ensure_dpi_awareness();
    let mut out: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_windows_proc),
            LPARAM(&mut out as *mut Vec<WindowInfo> as isize),
        );
    }
    out.retain(|w| (include_minimized || !w.minimized) && w.rect.width() > 0 && w.rect.height() > 0);
    out.truncate(limit);
    out
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    if IsWindowVisible(hwnd).as_bool() == false {
        return windows::core::BOOL(1);
    }
    let mut cloaked = 0u32;
    let _ = DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut c_void,
        std::mem::size_of::<u32>() as u32,
    );
    if cloaked != 0 {
        return windows::core::BOOL(1);
    }
    let title = window_text(hwnd);
    if title.trim().is_empty() {
        return windows::core::BOOL(1);
    }
    let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    let foreground = GetForegroundWindow() == hwnd;
    if ex & WS_EX_TOOLWINDOW.0 != 0 && !foreground {
        return windows::core::BOOL(1);
    }
    let Some(info) = describe_window(hwnd, title, foreground) else {
        return windows::core::BOOL(1);
    };
    let list = &mut *(lparam.0 as *mut Vec<WindowInfo>);
    list.push(info);
    windows::core::BOOL(1)
}

fn describe_window(hwnd: HWND, title: String, foreground: bool) -> Option<WindowInfo> {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }
    let rect = window_rect(hwnd)?;
    let mut wr = RECT::default();
    unsafe {
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return None;
        }
    }
    let class = {
        let mut buf = [0u16; 128];
        let n = unsafe { GetClassNameW(hwnd, &mut buf) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    };
    Some(WindowInfo {
        hwnd: hwnd.0 as isize,
        pid,
        process: process_name(pid),
        title: clip(&title, 160),
        class,
        rect,
        minimized: unsafe { IsIconic(hwnd).as_bool() },
        maximized: unsafe { IsZoomed(hwnd).as_bool() },
        foreground,
    })
}

pub fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

fn process_name(pid: u32) -> String {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return format!("pid-{pid}");
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        if ok.is_ok() && len > 0 {
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string()
        } else {
            format!("pid-{pid}")
        }
    }
}

pub fn window_rect(hwnd: HWND) -> Option<Rect> {
    let mut rect = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
    };
    if !ok && unsafe { GetWindowRect(hwnd, &mut rect).is_err() } {
        return None;
    }
    Some(Rect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    })
}

/// 读当前目标窗口，校验它仍是原来那个进程的那个窗口。
pub fn read_target(window: &str) -> Result<WindowInfo, String> {
    ensure_dpi_awareness();
    let (pid, hwnd_raw) = parse_window_ref(window)?;
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return Err("目标窗口已经不存在（可能被关闭）。请重新调用 desktop.windows".into());
        }
        if !IsWindowVisible(hwnd).as_bool() {
            return Err("目标窗口当前不可见，已拒绝操作".into());
        }
    }
    let mut cloaked = 0u32;
    unsafe {
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
    if cloaked != 0 {
        return Err("目标窗口位于不可见的虚拟桌面/隐藏状态，已拒绝操作".into());
    }
    let mut actual_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut actual_pid));
    }
    if actual_pid != pid {
        return Err(format!(
            "窗口句柄已被复用：标识里的 PID 是 {pid}，当前窗口属于 {actual_pid}。已拒绝操作"
        ));
    }
    let title = window_text(hwnd);
    let foreground = unsafe { GetForegroundWindow() == hwnd };
    describe_window(hwnd, title, foreground).ok_or_else(|| "读取目标窗口信息失败".to_string())
}

#[derive(Clone, Debug)]
pub struct TargetBinding {
    pub pid: u32,
    pub hwnd: isize,
    pub title: String,
    pub process: String,
    pub rect: Rect,
    pub title_hash: u64,
}

impl TargetBinding {
    pub fn from_info(info: &WindowInfo) -> Self {
        TargetBinding {
            pid: info.pid,
            hwnd: info.hwnd,
            title: info.title.clone(),
            process: info.process.clone(),
            rect: info.rect,
            title_hash: hash_str(&info.title),
        }
    }
    pub fn label(&self) -> String {
        format!(
            "{}（PID {}，{}，0x{:X}）",
            self.title, self.pid, self.process, self.hwnd as usize
        )
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn clip(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// 确认后、真正输入前的目标核验。窗口身份/标题/位置任何一项变化都取消。
pub fn recheck_binding(binding: &TargetBinding) -> Result<WindowInfo, String> {
    let info = read_target(&format!("{}:0x{:X}", binding.pid, binding.hwnd as usize))?;
    if info.pid != binding.pid || info.hwnd != binding.hwnd {
        return Err("确认后目标窗口身份已变化，已取消本次输入".into());
    }
    if hash_str(&info.title) != binding.title_hash {
        return Err("确认后目标窗口标题已变化，已取消本次输入".into());
    }
    if !info.rect.near(&binding.rect) {
        return Err("确认后目标窗口位置/大小已变化，已取消本次输入".into());
    }
    if info.minimized {
        return Err("目标窗口已最小化，已取消本次输入".into());
    }
    Ok(info)
}

/* ================================================================== *
 * 只读观察
 * ================================================================== */

pub struct Observation {
    pub window: WindowInfo,
    pub uia: String,
    pub uia_nodes: usize,
}

pub fn observe(info: &WindowInfo, max_nodes: usize, max_depth: usize) -> Observation {
    ensure_dpi_awareness();
    let hwnd = HWND(info.hwnd as *mut c_void);
    let uia = read_uia_tree(hwnd, max_nodes.clamp(1, 200), max_depth.clamp(1, 12));
    Observation {
        window: info.clone(),
        uia: uia.0,
        uia_nodes: uia.1,
    }
}

fn read_uia_tree(hwnd: HWND, max_nodes: usize, max_depth: usize) -> (String, usize) {
    unsafe {
        // 已经初始化成 STA 的进程会返回 RPC_E_CHANGED_MODE；忽略，不影响 UIA 使用。
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let automation: IUIAutomation =
            match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
                Ok(a) => a,
                Err(e) => return (format!("（UIA 初始化失败：{e}；仅返回窗口信息）"), 0),
            };
        let root = match automation.ElementFromHandle(hwnd) {
            Ok(e) => e,
            Err(e) => return (format!("（UIA 读取该窗口失败：{e}；可能不是标准桌面窗口）"), 0),
        };
        let walker = match automation.ControlViewWalker() {
            Ok(w) => w,
            Err(e) => return (format!("（UIA 创建控件树失败：{e}）"), 0),
        };
        let started = Instant::now();
        let mut lines: Vec<String> = Vec::new();
        let mut count = 0usize;
        let mut truncated = false;
        let mut stack: Vec<(IUIAutomationElement, usize)> = vec![(root, 0)];
        let mut total_chars = 0usize;

        while let Some((el, depth)) = stack.pop() {
            if count >= max_nodes || started.elapsed() > UIA_BUDGET {
                truncated = true;
                break;
            }
            let line = describe_uia_element(&el, depth, count == 0);
            count += 1;
            if total_chars + line.len() > MAX_UIA_CHARS {
                truncated = true;
                break;
            }
            total_chars += line.len();
            lines.push(line);
            if depth >= max_depth {
                truncated = true;
                continue;
            }
            let mut children: Vec<IUIAutomationElement> = Vec::new();
            let mut child = walker.GetFirstChildElement(&el).ok();
            while let Some(c) = child {
                if children.len() >= 80 {
                    truncated = true;
                    break;
                }
                children.push(c.clone());
                child = walker.GetNextSiblingElement(&c).ok();
            }
            for c in children.into_iter().rev() {
                stack.push((c, depth + 1));
            }
        }

        let mut out = lines.join("\n");
        if truncated {
            out.push_str("\n…（UIA 树已按节点/深度/时间预算截断）");
        }
        (out, count)
    }
}

/* ================================================================== *
 * 敏感控件探测（切片 E 策略地板用；只返回布尔值，不读取任何文本）
 * ================================================================== */

fn uia_automation() -> Option<IUIAutomation> {
    unsafe {
        // 已经初始化成 STA 的进程会返回 RPC_E_CHANGED_MODE；忽略，不影响 UIA 使用。
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
    }
}

fn element_is_password_chain(
    el: &IUIAutomationElement,
    walker: Option<&IUIAutomationTreeWalker>,
    pid: u32,
) -> bool {
    let mut cur = Some(el.clone());
    for _ in 0..4 {
        let Some(e) = cur else { break };
        let same_proc = unsafe {
            e.CurrentProcessId()
                .map(|p| p > 0 && p as u32 == pid)
                .unwrap_or(false)
        };
        if !same_proc {
            return false;
        }
        if unsafe { e.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false) } {
            return true;
        }
        cur = walker.and_then(|w| unsafe { w.GetParentElement(&e).ok() });
    }
    false
}

/// 屏幕物理像素 (x,y) 命中的控件是否属于 `pid` 且是密码/受保护控件。
/// UIA 不可用或查询失败返回 false（策略只做“能确认就拒绝”，不把 UIA 缺失当成安全证明）。
pub fn point_is_password(pid: u32, x: i32, y: i32) -> bool {
    let Some(automation) = uia_automation() else {
        return false;
    };
    let Ok(el) = (unsafe { automation.ElementFromPoint(POINT { x, y }) }) else {
        return false;
    };
    let same_proc = unsafe {
        el.CurrentProcessId()
            .map(|p| p > 0 && p as u32 == pid)
            .unwrap_or(false)
    };
    if !same_proc {
        return false;
    }
    let walker = unsafe { automation.ControlViewWalker().ok() };
    element_is_password_chain(&el, walker.as_ref(), pid)
}

/// 当前 UIA 焦点元素是否属于 `pid` 且是密码/受保护控件。
pub fn focus_is_password(pid: u32) -> bool {
    let Some(automation) = uia_automation() else {
        return false;
    };
    let Ok(el) = (unsafe { automation.GetFocusedElement() }) else {
        return false;
    };
    let same_proc = unsafe {
        el.CurrentProcessId()
            .map(|p| p > 0 && p as u32 == pid)
            .unwrap_or(false)
    };
    if !same_proc {
        return false;
    }
    let walker = unsafe { automation.ControlViewWalker().ok() };
    element_is_password_chain(&el, walker.as_ref(), pid)
}

fn describe_uia_element(el: &IUIAutomationElement, depth: usize, root: bool) -> String {
    let ct = unsafe { el.CurrentControlType().unwrap_or(UIA_CONTROLTYPE_ID(0)) };
    let role = control_type_name(ct);
    let sensitive = matches!(
        ct,
        t if t == UIA_EditControlTypeId
            || t == UIA_DocumentControlTypeId
            || t == UIA_TextControlTypeId
    );
    let password = unsafe { el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false) };
    let name = if password {
        "[受保护]".to_string()
    } else if sensitive && !root {
        String::new()
    } else {
        unsafe {
            el.CurrentName()
                .map(|s| s.to_string())
                .unwrap_or_default()
        }
    };
    let rect = unsafe { el.CurrentBoundingRectangle().unwrap_or_default() };
    let enabled = unsafe { el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true) };
    let focused = unsafe { el.CurrentHasKeyboardFocus().map(|b| b.as_bool()).unwrap_or(false) };
    let focusable = unsafe {
        el.CurrentIsKeyboardFocusable()
            .map(|b| b.as_bool())
            .unwrap_or(false)
    };
    let offscreen = unsafe { el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) };

    let indent = "  ".repeat(depth.min(12));
    let mut flags: Vec<&str> = Vec::new();
    if !enabled {
        flags.push("禁用");
    }
    if focused {
        flags.push("有焦点");
    } else if focusable {
        flags.push("可聚焦");
    }
    if offscreen {
        flags.push("屏幕外");
    }
    let label = if name.trim().is_empty() {
        role.to_string()
    } else {
        // 标签截短：按钮名字通常够用，长文本只会把上下文吃满。
        format!("{role} \"{}\"", clip(name.trim(), 60).replace('\n', " "))
    };
    let flags_s = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join(" "))
    };
    format!(
        "{indent}- {label} @ ({},{},{},{}){flags_s}",
        rect.left,
        rect.top,
        (rect.right - rect.left).max(0),
        (rect.bottom - rect.top).max(0)
    )
}

fn control_type_name(ct: UIA_CONTROLTYPE_ID) -> &'static str {
    match ct {
        x if x == UIA_ButtonControlTypeId => "按钮",
        x if x == UIA_CalendarControlTypeId => "日历",
        x if x == UIA_CheckBoxControlTypeId => "复选框",
        x if x == UIA_ComboBoxControlTypeId => "下拉框",
        x if x == UIA_EditControlTypeId => "输入框",
        x if x == UIA_GroupControlTypeId => "分组",
        x if x == UIA_HyperlinkControlTypeId => "链接",
        x if x == UIA_ImageControlTypeId => "图像",
        x if x == UIA_ListControlTypeId => "列表",
        x if x == UIA_ListItemControlTypeId => "列表项",
        x if x == UIA_MenuBarControlTypeId => "菜单栏",
        x if x == UIA_MenuControlTypeId => "菜单",
        x if x == UIA_MenuItemControlTypeId => "菜单项",
        x if x == UIA_PaneControlTypeId => "面板",
        x if x == UIA_ProgressBarControlTypeId => "进度条",
        x if x == UIA_RadioButtonControlTypeId => "单选框",
        x if x == UIA_ScrollBarControlTypeId => "滚动条",
        x if x == UIA_SeparatorControlTypeId => "分隔线",
        x if x == UIA_SliderControlTypeId => "滑块",
        x if x == UIA_SpinnerControlTypeId => "微调框",
        x if x == UIA_StatusBarControlTypeId => "状态栏",
        x if x == UIA_TabControlTypeId => "标签页组",
        x if x == UIA_TabItemControlTypeId => "标签页",
        x if x == UIA_TableControlTypeId => "表格",
        x if x == UIA_TextControlTypeId => "文本",
        x if x == UIA_ToolBarControlTypeId => "工具栏",
        x if x == UIA_ToolTipControlTypeId => "提示",
        x if x == UIA_TreeControlTypeId => "树",
        x if x == UIA_TreeItemControlTypeId => "树项",
        x if x == UIA_WindowControlTypeId => "窗口",
        x if x == UIA_DocumentControlTypeId => "文档",
        x if x == UIA_DataGridControlTypeId => "数据表",
        x if x == UIA_DataItemControlTypeId => "数据项",
        x if x == UIA_HeaderControlTypeId => "表头",
        x if x == UIA_HeaderItemControlTypeId => "表头项",
        x if x == UIA_SplitButtonControlTypeId => "分裂按钮",
        _ => "控件",
    }
}

/* ================================================================== *
 * 截图（按需）
 * ================================================================== */

/// 抓取窗口并编码为 PNG 字节（供远程看屏接口直接返回，不落盘）。
pub fn capture_window_png_bytes(info: &WindowInfo) -> Result<(u32, u32, Vec<u8>), String> {
    if info.minimized {
        return Err("共享窗口已最小化，请先在主机恢复该窗口".into());
    }
    ensure_dpi_awareness();
    let hwnd = HWND(info.hwnd as *mut c_void);
    let (w, h, rgba) = capture_hwnd(hwnd)?;
    let bytes = encode_png_bytes(w, h, &rgba)?;
    Ok((w, h, bytes))
}

pub fn save_window_png(
    info: &WindowInfo,
    ws: &crate::tools::Workspace,
    rel_path: Option<&str>,
) -> Result<(String, u32, u32, usize), String> {
    ensure_dpi_awareness();
    let hwnd = HWND(info.hwnd as *mut c_void);
    let (w, h, rgba) = capture_hwnd(hwnd)?;
    let rel = rel_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("desktop-shot-{}.png", uuid::Uuid::now_v7().simple()));
    let abs: PathBuf = ws.resolve(&rel).map_err(|e| e.to_string())?;
    if let Some(parent) = abs.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    encode_png(&abs, w, h, &rgba)?;
    let bytes = std::fs::metadata(&abs).map(|m| m.len() as usize).unwrap_or(0);
    Ok((rel, w, h, bytes))
}

fn capture_hwnd(hwnd: HWND) -> Result<(u32, u32, Vec<u8>), String> {
    unsafe {
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return Err("读取窗口矩形失败，无法截图".into());
        }
        let w = wr.right - wr.left;
        let h = wr.bottom - wr.top;
        if w <= 0 || h <= 0 {
            return Err("窗口尺寸为 0，无法截图（可能已最小化）".into());
        }
        if w > MAX_SCREENSHOT_W || h > MAX_SCREENSHOT_H {
            return Err(format!(
                "窗口太大（{w}x{h}），超过单次截图上限 {MAX_SCREENSHOT_W}x{MAX_SCREENSHOT_H}；请跳过截图只看语义树"
            ));
        }

        let win_dc = GetWindowDC(Some(hwnd));
        if win_dc.is_invalid() {
            return Err("GetWindowDC 失败，无法截图".into());
        }
        let mem_dc = CreateCompatibleDC(Some(win_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(Some(hwnd), win_dc);
            return Err("CreateCompatibleDC 失败".into());
        }
        let bmp = CreateCompatibleBitmap(win_dc, w, h);
        if bmp.is_invalid() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(Some(hwnd), win_dc);
            return Err("CreateCompatibleBitmap 失败".into());
        }
        let old = SelectObject(mem_dc, bmp.into());
        let blt = BitBlt(mem_dc, 0, 0, w, h, Some(win_dc), 0, 0, SRCCOPY);
        // GetDIBits 要求位图未被选进 DC；先恢复，失败路径也按同一顺序清理。
        let _ = SelectObject(mem_dc, old);
        if let Err(e) = blt {
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(Some(hwnd), win_dc);
            return Err(format!("BitBlt 抓取失败：{e}"));
        }

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // 负数 = 从上到下的行序
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            mem_dc,
            bmp,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(Some(hwnd), win_dc);

        if lines <= 0 {
            return Err("GetDIBits 读取像素失败".into());
        }
        // GDI 给的是 BGRA，且 alpha 通常为 0；PNG 里统一补 255。
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        Ok((w as u32, h as u32, buf))
    }
}

fn encode_png_bytes(w: u32, h: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc
            .write_header()
            .map_err(|e| format!("写 PNG 头失败：{e}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| format!("写 PNG 数据失败：{e}"))?;
    }
    Ok(out)
}

fn encode_png(path: &PathBuf, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let bytes = encode_png_bytes(w, h, rgba)?;
    std::fs::write(path, bytes).map_err(|e| format!("写截图文件失败：{e}"))
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn pixel_fingerprint(hwnd: HWND) -> Option<u64> {
    capture_hwnd(hwnd).ok().map(|(_, _, rgba)| hash_bytes(&rgba))
}

/// 把动作后的稳定截图保存为工单证据（只写工作区根目录下的固定前缀文件）。
pub fn save_evidence_png(
    ws: &crate::tools::Workspace,
    w: u32,
    h: u32,
    rgba: &[u8],
) -> Result<(String, usize), String> {
    let rel = format!("desktop-evidence-{}.png", uuid::Uuid::now_v7().simple());
    let abs: PathBuf = ws.resolve(&rel).map_err(|e| e.to_string())?;
    encode_png(&abs, w, h, rgba)?;
    let bytes = std::fs::metadata(&abs).map(|m| m.len() as usize).unwrap_or(0);
    Ok((rel, bytes))
}

/* ================================================================== *
 * 动作模型与执行
 * ================================================================== */

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
}

#[derive(Clone, Debug)]
pub enum Action {
    Click {
        x: i32,
        y: i32,
        button: MouseButton,
        count: u8,
    },
    Type {
        text: String,
    },
    Key {
        chord: String,
    },
    Scroll {
        x: Option<i32>,
        y: Option<i32>,
        lines: i32,
    },
    Drag {
        x: i32,
        y: i32,
        x2: i32,
        y2: i32,
        duration_ms: u64,
    },
}

impl Action {
    pub fn verb(&self) -> &'static str {
        match self {
            Action::Click { .. } => "点击",
            Action::Type { .. } => "输入文字",
            Action::Key { .. } => "按键",
            Action::Scroll { .. } => "滚动",
            Action::Drag { .. } => "拖动",
        }
    }

    /// 确认窗里的一行摘要；不包含完整输入文本（只显示预览），避免敏感内容铺满屏幕。
    pub fn summary(&self) -> String {
        match self {
            Action::Click {
                x,
                y,
                button,
                count,
            } => {
                let b = match button {
                    MouseButton::Left => "左键",
                    MouseButton::Right => "右键",
                };
                format!("点击{b} ({x},{y}) ×{count}")
            }
            Action::Type { text } => {
                let n = text.chars().count();
                // 输入内容可能是密码/Token：确认窗和事件流都只显示长度，不回显正文。
                format!("向窗口输入文字（{n} 字符，内容不写入日志与确认文案）")
            }
            Action::Key { chord } => format!("按键 {chord}"),
            Action::Scroll { x, y, lines } => {
                let dir = if *lines > 0 { "上" } else { "下" };
                match (x, y) {
                    (Some(x), Some(y)) => format!("在 ({x},{y}) 滚轮向{dir} {lines} 格"),
                    _ => format!("在光标当前位置滚轮向{dir} {lines} 格"),
                }
            }
            Action::Drag {
                x,
                y,
                x2,
                y2,
                duration_ms,
            } => format!("从 ({x},{y}) 拖到 ({x2},{y2})，约 {duration_ms}ms"),
        }
    }

    pub fn coordinates(&self) -> Vec<(i32, i32)> {
        match self {
            Action::Click { x, y, .. } => vec![(*x, *y)],
            Action::Scroll { x, y, .. } => x.zip(*y).into_iter().collect(),
            Action::Drag { x, y, x2, y2, .. } => vec![(*x, *y), (*x2, *y2)],
            _ => Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Pressed {
    vk: VIRTUAL_KEY,
    extended: bool,
}

/// 一次真实输入后的可核验观察：动作前 title/画面指纹，动作后稳定帧与窗口。
pub struct ActOutcome {
    pub message: String,
    pub before_title: String,
    pub before_sig: Option<u64>,
    pub after: Option<WindowInfo>,
    pub after_sig: Option<u64>,
    pub after_image: Option<(u32, u32, Vec<u8>)>,
    pub settle_ms: u64,
    pub settled: bool,
}

pub fn perform_after_confirm(
    action: &Action,
    binding: &TargetBinding,
    keep_after_image: bool,
    stop_epoch_at_start: u64,
) -> Result<ActOutcome, String> {
    if stop_epoch() != stop_epoch_at_start {
        return Err("收到停止桌面会话的指令，本次动作未发送".into());
    }
    let info = recheck_binding(binding)?;
    let hwnd = HWND(info.hwnd as *mut c_void);

    // 先确认目标能拿到前台；拿不到就不发送任何输入。
    ensure_foreground(hwnd)?;

    // 焦点检查（键盘/文字动作）：
    let needs_focus = matches!(action, Action::Type { .. } | Action::Key { .. });
    if needs_focus {
        ensure_focus_on_target(hwnd)?;
    }

    // 动作坐标必须在确认时的窗口矩形内；滚动没给坐标时，光标必须已经在窗口里。
    for (x, y) in action.coordinates() {
        if !binding.rect.contains(x, y) {
            return Err(format!(
                "坐标 ({x},{y}) 不在确认时的目标窗口范围 ({},{},{},{}) 内，已取消；请重新 observe 后再试",
                binding.rect.left, binding.rect.top, binding.rect.right, binding.rect.bottom
            ));
        }
    }
    if let Action::Scroll { x: None, .. } = action {
        let cur = cursor_pos()?;
        if !binding.rect.contains(cur.x, cur.y) {
            return Err("滚动未指定坐标，且当前光标不在目标窗口内，已取消".into());
        }
    }

    // 现在还没有发任何输入：如果确认后用户又动了键鼠，这一下让给用户。
    let before = last_input_tick();
    std::thread::sleep(Duration::from_millis(60));
    if last_input_tick() != before {
        return Err("确认后检测到新的本机键鼠输入，已让出控制并取消本次动作".into());
    }

    let mut esc = EscGuard::new(stop_epoch_at_start);
    // 清掉确认窗可能留下的 Esc 按下标志，避免一上来就误判双击。
    let _ = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) };
    esc.tick()?;

    let before_title = window_text(hwnd);
    let before_sig = pixel_fingerprint(hwnd);

    let result = match action {
        Action::Click {
            x,
            y,
            button,
            count,
        } => send_click(*x, *y, *button, *count, &mut esc),
        Action::Type { text } => send_text(text, &mut esc),
        Action::Key { chord } => send_chord(chord, &mut esc),
        Action::Scroll { x, y, lines } => send_scroll(*x, *y, *lines, &mut esc),
        Action::Drag {
            x,
            y,
            x2,
            y2,
            duration_ms,
        } => send_drag(*x, *y, *x2, *y2, *duration_ms, &mut esc),
    }?;
    std::thread::sleep(Duration::from_millis(80));

    // 画面稳定：连续两帧像素一致再算 settle；动画/加载中则等到预算上限。
    let (after_sig, after_image, settle_ms, settled) = settle_after(hwnd, keep_after_image);
    let target_ref = format!("{}:0x{:X}", binding.pid, binding.hwnd as usize);
    let after = read_target(&target_ref).ok();
    Ok(ActOutcome {
        message: result,
        before_title,
        before_sig,
        after,
        after_sig,
        after_image,
        settle_ms,
        settled,
    })
}

/// 等画面稳定并抓取指纹。最多 1.4 秒，不会把一次输入卡成长等待。
fn settle_after(
    hwnd: HWND,
    keep_image: bool,
) -> (Option<u64>, Option<(u32, u32, Vec<u8>)>, u64, bool) {
    let start = Instant::now();
    let mut last_hash: Option<u64> = None;
    let mut last_pixels: Option<(u32, u32, Vec<u8>)>;
    let mut stable = false;
    loop {
        match capture_hwnd(hwnd) {
            Ok((w, h, rgba)) => {
                let sig = hash_bytes(&rgba);
                if last_hash == Some(sig) {
                    stable = true;
                    last_pixels = if keep_image { Some((w, h, rgba)) } else { None };
                    break;
                }
                last_hash = Some(sig);
                last_pixels = if keep_image { Some((w, h, rgba)) } else { None };
            }
            Err(_) => {
                last_hash = None;
                last_pixels = None;
            }
        }
        if start.elapsed() >= Duration::from_millis(1400) {
            break;
        }
        std::thread::sleep(Duration::from_millis(170));
    }
    let elapsed = start.elapsed().as_millis() as u64;
    (last_hash, last_pixels, elapsed, stable)
}

fn ensure_foreground(hwnd: HWND) -> Result<(), String> {
    for _ in 0..8 {
        if unsafe { GetForegroundWindow() == hwnd } {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            std::thread::sleep(Duration::from_millis(120));
        }
        let _ = SetForegroundWindow(hwnd);
    }
    for _ in 0..12 {
        if unsafe { GetForegroundWindow() == hwnd } {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err("无法把目标窗口切到前台（可能被系统前台锁拦截），已取消；请先手动点一下该窗口后重试".into())
}

fn ensure_focus_on_target(hwnd: HWND) -> Result<(), String> {
    unsafe {
        let tid = GetWindowThreadProcessId(hwnd, None);
        if tid == 0 {
            return Err("读不到目标窗口线程，无法确认键盘焦点".into());
        }
        let mut gti = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gti).is_err() {
            return Err("GetGUIThreadInfo 失败，无法确认键盘焦点".into());
        }
        let focus = gti.hwndFocus;
        if focus.0.is_null() {
            // UWP / WinUI / 部分终端在顶层窗口前台时 hwndFocus 为 0，按 Open Skydive
            // 的处理：只要求目标窗口仍在前台。
            if GetForegroundWindow() == hwnd {
                return Ok(());
            }
            return Err("目标窗口没有键盘焦点，已取消".into());
        }
        if focus == hwnd || IsChild(hwnd, focus).as_bool() {
            return Ok(());
        }
        Err("键盘焦点在别的窗口/控件上，已取消；请重新 observe 后再试".into())
    }
}

fn cursor_pos() -> Result<POINT, String> {
    let mut p = POINT::default();
    unsafe {
        GetCursorPos(&mut p).map_err(|e| format!("读取光标位置失败：{e}"))?;
    }
    Ok(p)
}

fn last_input_tick() -> u32 {
    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    unsafe {
        let _ = GetLastInputInfo(&mut lii);
    }
    lii.dwTime
}

/// 双击 Esc 停止。`GetAsyncKeyState` 的最低位表示「上次查询后按下过」，
/// 两次按下间隔 1 秒内即视为停止；不会把按住 Esc 当成连击。
struct EscGuard {
    last: Option<Instant>,
    armed: bool,
    stop_epoch: u64,
}

impl EscGuard {
    fn new(stop_epoch: u64) -> Self {
        EscGuard {
            last: None,
            armed: false,
            stop_epoch,
        }
    }
    fn tick(&mut self) -> Result<(), String> {
        if stop_epoch() != self.stop_epoch {
            self.armed = true;
            return Err("收到停止桌面会话的指令，已停止桌面输入".into());
        }
        let down = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) & 1 != 0 };
        if down {
            let now = Instant::now();
            if let Some(prev) = self.last {
                if now.duration_since(prev) <= Duration::from_secs(1) {
                    self.armed = true;
                    return Err("检测到双击 Esc，已停止桌面输入".into());
                }
            }
            self.last = Some(now);
        }
        if self.armed {
            return Err("已停止桌面输入".into());
        }
        Ok(())
    }
}

fn ensure_not_cancelled(esc: &mut EscGuard) -> Result<(), String> {
    esc.tick()
}

fn send_batch(inputs: &[INPUT]) -> Result<(), String> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        // UIPI（目标窗口权限更高）时 SendInput 往往直接 0；不重试、不提权。
        return Err(format!(
            "SendInput 只发送了 {sent}/{} 个事件，输入被系统拒绝（常见原因：目标窗口以管理员权限运行）。已停止，不重试、不自动提权",
            inputs.len()
        ));
    }
    Ok(())
}

fn key_input(vk: VIRTUAL_KEY, extended: bool, up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn unicode_input(unit: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: KEYEVENTF_UNICODE | if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn abs_mouse_coords(x: i32, y: i32) -> Result<(i32, i32), String> {
    unsafe {
        let vx = windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_XVIRTUALSCREEN,
        );
        let vy = windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_YVIRTUALSCREEN,
        );
        let vw = windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_CXVIRTUALSCREEN,
        );
        let vh = windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_CYVIRTUALSCREEN,
        );
        if vw <= 0 || vh <= 0 {
            return Err("读不到虚拟桌面尺寸".into());
        }
        let nx = ((x - vx) as i64 * 65535) / (vw - 1) as i64;
        let ny = ((y - vy) as i64 * 65535) / (vh - 1) as i64;
        Ok((nx.clamp(0, 65535) as i32, ny.clamp(0, 65535) as i32))
    }
}

fn move_cursor_to(x: i32, y: i32) -> Result<(), String> {
    let (nx, ny) = abs_mouse_coords(x, y)?;
    send_batch(&[mouse_input(
        nx,
        ny,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )])?;
    std::thread::sleep(Duration::from_millis(18));
    let got = cursor_pos()?;
    if (got.x - x).abs() > 2 || (got.y - y).abs() > 2 {
        return Err(format!(
            "光标没有落到目标坐标（期望 {x},{y}，实际 {},{}），已取消",
            got.x, got.y
        ));
    }
    Ok(())
}

fn button_flags(b: MouseButton, down: bool) -> MOUSE_EVENT_FLAGS {
    match (b, down) {
        (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
        (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
        (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
        (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
    }
}

fn release_button(b: MouseButton) {
    let _ = send_batch(&[mouse_input(0, 0, 0, button_flags(b, false))]);
}

fn send_click(
    x: i32,
    y: i32,
    button: MouseButton,
    count: u8,
    esc: &mut EscGuard,
) -> Result<String, String> {
    ensure_not_cancelled(esc)?;
    move_cursor_to(x, y)?;
    let count = count.clamp(1, 2);
    for i in 0..count {
        ensure_not_cancelled(esc)?;
        if let Err(e) = send_batch(&[mouse_input(0, 0, 0, button_flags(button, true))]) {
            release_button(button);
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(25));
        if let Err(e) = send_batch(&[mouse_input(0, 0, 0, button_flags(button, false))]) {
            release_button(button);
            return Err(e);
        }
        if i + 1 < count {
            std::thread::sleep(Duration::from_millis(70));
        }
    }
    let b = match button {
        MouseButton::Left => "左键",
        MouseButton::Right => "右键",
    };
    Ok(format!("已发送{b}点击 ×{count}（{x},{y}）"))
}

fn send_text(text: &str, esc: &mut EscGuard) -> Result<String, String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Err("要输入的文字为空".into());
    }
    let total = chars.len();
    for chunk in chars.chunks(12) {
        ensure_not_cancelled(esc)?;
        let mut inputs: Vec<INPUT> = Vec::with_capacity(chunk.len() * 2);
        for ch in chunk {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                inputs.push(unicode_input(*unit, false));
                inputs.push(unicode_input(*unit, true));
            }
        }
        if let Err(e) = send_batch(&inputs) {
            release_unicode_chunk(chunk);
            return Err(e);
        }
        // 系统 LastInputInfo 的粒度约 15ms，自己刚注入的输入可能稍后才计入。
        // 按 Open Skydive 的做法先给 50ms 宽限，再读取基线；之后 6ms 内
        // tick 再变才是真的用户接管，避免自己把自己判成手动输入。
        std::thread::sleep(Duration::from_millis(50));
        let after_send = last_input_tick();
        std::thread::sleep(Duration::from_millis(6));
        if last_input_tick() != after_send {
            return Err("输入过程中检测到新的本机键鼠输入，已让出控制并停止".into());
        }
    }
    Ok(format!("已向目标窗口输入 {total} 个字符"))
}

fn release_unicode_chunk(chunk: &[char]) {
    let mut ups: Vec<INPUT> = Vec::new();
    for ch in chunk {
        let mut units = [0u16; 2];
        for unit in ch.encode_utf16(&mut units) {
            ups.push(unicode_input(*unit, true));
        }
    }
    let _ = send_batch(&ups);
}

fn parse_key_token(token: &str) -> Result<(VIRTUAL_KEY, bool), String> {
    let t = token.trim().to_ascii_lowercase();
    let extended = matches!(
        t.as_str(),
        "up" | "down" | "left" | "right" | "home" | "end" | "delete" | "del" | "pgup" | "pgdn"
    );
    let vk = match t.as_str() {
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" => VK_MENU,
        "win" | "meta" => VK_LWIN,
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "esc" | "escape" => VK_ESCAPE,
        "space" => VK_SPACE,
        "backspace" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pgup" | "pageup" => VK_PRIOR,
        "pgdn" | "pagedown" => VK_NEXT,
        s if s.len() == 1 => {
            let c = s.chars().next().unwrap().to_ascii_uppercase();
            if c.is_ascii_uppercase() {
                VIRTUAL_KEY(VK_A.0 + (c as u16 - 'A' as u16))
            } else if c.is_ascii_digit() {
                VIRTUAL_KEY(VK_0.0 + (c as u16 - '0' as u16))
            } else {
                return Err(format!("不认识的按键：{token}（字母/数字以外的符号请用 action=type 输入文字）"));
            }
        }
        s if s.starts_with('f') && s.len() <= 3 => {
            let n: u16 = s[1..]
                .parse()
                .map_err(|_| format!("不认识的按键：{token}"))?;
            if (1..=12).contains(&n) {
                VIRTUAL_KEY(VK_F1.0 + (n - 1))
            } else {
                return Err(format!("不认识的按键：{token}（只支持 F1-F12）"));
            }
        }
        _ => return Err(format!("不认识的按键：{token}")),
    };
    Ok((vk, extended))
}

fn is_modifier(vk: VIRTUAL_KEY) -> bool {
    vk == VK_CONTROL || vk == VK_SHIFT || vk == VK_MENU || vk == VK_LWIN
}

pub fn validate_chord(chord: &str) -> Result<(), String> {
    let parts: Vec<&str> = chord.split('+').map(str::trim).filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Err("key 不能为空".into());
    }
    let mut parsed: Vec<(VIRTUAL_KEY, bool)> = Vec::new();
    for p in &parts {
        parsed.push(parse_key_token(p)?);
    }
    let main = *parsed.last().unwrap();
    let mods = &parsed[..parsed.len() - 1];
    if mods.iter().any(|(vk, _)| !is_modifier(*vk)) {
        return Err("组合键里只有最后一个键可以是非修饰键，例如 ctrl+shift+s".into());
    }
    if is_modifier(main.0) {
        return Err("组合键需要以一个普通键结尾，例如 ctrl+c".into());
    }
    Ok(())
}

fn send_chord(chord: &str, esc: &mut EscGuard) -> Result<String, String> {
    validate_chord(chord)?;
    let parts: Vec<&str> = chord.split('+').map(str::trim).filter(|s| !s.is_empty()).collect();
    let mut parsed: Vec<(VIRTUAL_KEY, bool)> = Vec::new();
    for p in &parts {
        parsed.push(parse_key_token(p)?);
    }
    let main = *parsed.last().unwrap();
    let mods = &parsed[..parsed.len() - 1];

    ensure_not_cancelled(esc)?;
    let mut pressed: Vec<Pressed> = Vec::new();
    for (vk, ext) in mods {
        let p = Pressed {
            vk: *vk,
            extended: *ext,
        };
        if let Err(e) = send_batch(&[key_input(p.vk, p.extended, false)]) {
            release_pressed(&pressed);
            return Err(e);
        }
        pressed.push(p);
    }
    let main_p = Pressed {
        vk: main.0,
        extended: main.1,
    };
    if let Err(e) = send_batch(&[key_input(main_p.vk, main_p.extended, false)]) {
        let mut all = pressed.clone();
        all.push(main_p);
        release_pressed(&all);
        return Err(e);
    }
    let _ = send_batch(&[key_input(main_p.vk, main_p.extended, true)]);
    release_pressed(&pressed);
    Ok(format!("已发送按键 {chord}"))
}

fn release_pressed(pressed: &[Pressed]) {
    for p in pressed.iter().rev() {
        let _ = send_batch(&[key_input(p.vk, p.extended, true)]);
    }
}

fn send_scroll(
    x: Option<i32>,
    y: Option<i32>,
    lines: i32,
    esc: &mut EscGuard,
) -> Result<String, String> {
    ensure_not_cancelled(esc)?;
    if lines == 0 {
        return Err("滚动格数不能是 0".into());
    }
    if let (Some(x), Some(y)) = (x, y) {
        move_cursor_to(x, y)?;
    }
    let notches = lines.clamp(-20, 20);
    let delta = (notches * 120) as i32 as u32;
    send_batch(&[mouse_input(0, 0, delta, MOUSEEVENTF_WHEEL)])?;
    Ok(format!(
        "已发送滚轮 {notches} 格（{}）",
        if notches > 0 { "向上" } else { "向下" }
    ))
}

fn send_drag(
    x: i32,
    y: i32,
    x2: i32,
    y2: i32,
    duration_ms: u64,
    esc: &mut EscGuard,
) -> Result<String, String> {
    const RELEASE_GUARD: Duration = Duration::from_secs(1);
    ensure_not_cancelled(esc)?;
    move_cursor_to(x, y)?;
    if let Err(e) = send_batch(&[mouse_input(0, 0, 0, MOUSEEVENTF_LEFTDOWN)]) {
        release_button(MouseButton::Left);
        return Err(e);
    }
    let steps = ((duration_ms.max(180)).min(2000) / 30).max(4) as i32;
    let started = Instant::now();
    for i in 1..=steps {
        if let Err(e) = ensure_not_cancelled(esc) {
            release_button(MouseButton::Left);
            return Err(e);
        }
        let t = i as f64 / steps as f64;
        let cur_x = x + ((x2 - x) as f64 * t) as i32;
        let cur_y = y + ((y2 - y) as f64 * t) as i32;
        let (nx, ny) = abs_mouse_coords(cur_x, cur_y)?;
        if let Err(e) = send_batch(&[mouse_input(
            nx,
            ny,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )]) {
            release_button(MouseButton::Left);
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(28));
        // 光标被用户接管：对比实际光标与注入目标，偏了立刻松手，不把鼠标拖到别处。
        if let Ok(pos) = cursor_pos() {
            if (pos.x - cur_x).abs() > 3 || (pos.y - cur_y).abs() > 3 {
                release_button(MouseButton::Left);
                return Err("拖动过程中光标被本机输入接管，已释放鼠标左键并停止".into());
            }
        }
        if started.elapsed() > RELEASE_GUARD + Duration::from_secs(3) {
            release_button(MouseButton::Left);
            return Err("拖动超过保护时长，已释放鼠标左键并停止".into());
        }
    }
    if let Err(e) = send_batch(&[mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP)]) {
        release_button(MouseButton::Left);
        return Err(e);
    }
    Ok(format!("已从 ({x},{y}) 拖到 ({x2},{y2})"))
}

/// 返回给确认流程的判断映射：同意才会继续，其余情况都不能发送输入。
pub fn allowed(d: ApprovalDecision) -> bool {
    d == ApprovalDecision::Approved
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use windows::core::PCWSTR;

    #[test]
    fn window_refs_roundtrip_and_reject_garbage() {
        assert_eq!(parse_window_ref("1234:0x1A2B").unwrap(), (1234, 0x1A2B));
        assert!(parse_window_ref("1234").is_err());
        assert!(parse_window_ref("abc:0x1").is_err());
        assert!(parse_window_ref("1234:1A2B").is_err());
        assert!(parse_window_ref("1234:0x0").is_err());
    }

    #[test]
    fn chords_validate_before_any_confirmation() {
        assert!(validate_chord("ctrl+c").is_ok());
        assert!(validate_chord("ctrl+shift+s").is_ok());
        assert!(validate_chord("enter").is_ok());
        assert!(validate_chord("a").is_ok());
        assert!(validate_chord("f12").is_ok());
        assert!(validate_chord("ctrl+").is_err());
        assert!(validate_chord("a+b").is_err());
        assert!(validate_chord("ctrl").is_err());
        assert!(validate_chord("ctrl+shift").is_err());
        assert!(validate_chord("bogus").is_err());
    }

    #[test]
    fn text_action_summary_never_echoes_secret_content() {
        let a = Action::Type {
            text: "hunter2-secret".into(),
        };
        let s = a.summary();
        assert!(!s.contains("hunter2"), "{s}");
        assert!(s.contains("14 字符"), "{s}");
    }

    #[test]
    fn list_windows_is_callable_without_panicking() {
        let _ = list_windows(5, false);
    }

    /// 自建一个离屏 STATIC 窗口验证观察/截图链路，不触碰用户已有窗口。
    /// 运行：cargo test --offline --lib desktop_observe_self_window -- --ignored --nocapture
    #[test]
    #[ignore]
    fn desktop_observe_self_window() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, CreateWindowExW,
            MSG, WM_QUIT, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        let title = format!("TokenBuddySelfTest-{}", uuid::Uuid::now_v7().simple());
        let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let hwnd_val = Arc::new(std::sync::atomic::AtomicIsize::new(0));
        let hv = hwnd_val.clone();
        let title_w2 = title_w.clone();
        let thread = std::thread::spawn(move || unsafe {
            let hinst = GetModuleHandleW(None).unwrap();
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("STATIC"),
                PCWSTR(title_w2.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                -3000,
                -3000,
                320,
                160,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .expect("create self test window");
            hv.store(hwnd.0 as isize, std::sync::atomic::Ordering::SeqCst);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
        std::thread::sleep(Duration::from_millis(300));
        let hwnd_raw = hwnd_val.load(std::sync::atomic::Ordering::SeqCst);
        assert_ne!(hwnd_raw, 0);
        let hwnd = HWND(hwnd_raw as *mut c_void);
        let info = describe_window(hwnd, title.clone(), true).expect("describe self window");
        assert_eq!(info.id(), format!("{}:0x{:X}", std::process::id(), hwnd_raw as usize));
        let obs = observe(&info, 30, 6);
        assert!(!obs.uia.is_empty());
        let dir = std::env::temp_dir().join(format!("tb-desktop-test-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let ws = crate::tools::Workspace::open(&dir).unwrap();
        let (rel, w, h, bytes) = save_window_png(&info, &ws, Some("self.png")).expect("screenshot");
        assert_eq!(rel, "self.png");
        assert!(w >= 300 && h >= 100, "{w}x{h}");
        assert!(bytes > 0);
        assert!(dir.join("self.png").is_file());
        unsafe {
            let tid = GetWindowThreadProcessId(hwnd, None);
            let _ = PostThreadMessageW(tid, WM_QUIT, Default::default(), Default::default());
        }
        let _ = thread.join();
        let _ = std::fs::remove_dir_all(dir);
    }
}