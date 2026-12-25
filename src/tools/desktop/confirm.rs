//! 本机桌面确认窗。
//!
//! 为什么不用现有的 UI 审批：TokenBuddy 的 Web UI 同时被本机和远程令牌访问，
//! `auto` / `steward` 又能把全部审批直接放行。桌面输入一旦沿用那条通道，
//! 远程页面或托管模式就能代替坐在电脑前的人点头。这里用 Windows 原生
//! `MessageBoxW`，只出现在运行 TokenBuddy 的这台机器上；远程 HTTP/WS、
//! MCP、模型都没有任何句柄能按到它的按钮。
//!
//! 默认按钮是「取消」（`MB_DEFBUTTON2`），15 秒不点自动按过期处理。
//! 同一时刻只允许一个确认窗，避免叠窗导致用户点错目标。

use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, MessageBoxW, PostMessageW, IDCANCEL, IDOK,
    MB_DEFBUTTON2, MB_ICONWARNING, MB_OKCANCEL, MB_SETFOREGROUND, MB_TASKMODAL, MB_TOPMOST,
    WM_CLOSE,
};

use crate::domain::event::ApprovalDecision;

pub const CONFIRM_TITLE: &str = "TokenBuddy 本机确认";
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);

static CONFIRM_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn lock() -> &'static Mutex<()> {
    CONFIRM_LOCK.get_or_init(|| Mutex::new(()))
}

/// 弹出本机确认窗并等结果。取消/超时会自动关窗，不会留下一个无人认领的对话框。
pub async fn confirm_local(
    text: String,
    cancel: crate::core::cancel::CancelToken,
    stop_epoch_at_start: u64,
) -> ApprovalDecision {
    let _guard = lock().lock().await;

    // 本地确认窗不经过任何网络通道；这里只把文案截到合理长度，免得
    // MessageBox 把按钮顶出屏幕。
    let body = clip(&text, 2400);
    let title = CONFIRM_TITLE.to_string();
    let (close_tx, close_rx) = mpsc::channel::<()>();

    let mut dialog = tokio::task::spawn_blocking(move || {
        let body_w = to_wide(&body);
        let title_w = to_wide(&title);
        let flags = MB_OKCANCEL
            | MB_ICONWARNING
            | MB_TOPMOST
            | MB_SETFOREGROUND
            | MB_TASKMODAL
            | MB_DEFBUTTON2;
        let res = unsafe {
            MessageBoxW(
                None,
                PCWSTR(body_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                flags,
            )
        };
        if res == IDOK {
            ApprovalDecision::Approved
        } else if res == IDCANCEL {
            ApprovalDecision::Denied
        } else {
            ApprovalDecision::Denied
        }
    });

    // 看门狗：找到这个 MessageBox 的窗口，一旦超时或被取消就发 WM_CLOSE。
    // 用「当前进程 + 标题 + #32770」三项一起认，避免误关别的进程同名窗口。
    let watcher = std::thread::spawn(move || {
        let deadline = Instant::now() + CONFIRM_TIMEOUT;
        let mut found: isize = 0;
        // 正常点完时调用方会 drop close_tx，此时窗口往往已经不存在；
        // 但取消/超时也可能在窗口刚创建前就 drop。给 100ms 让窗口出现，
        // 真出现了就照样发 WM_CLOSE，不能因为 sender 断了就把弹窗晾在原处。
        let mut disconnected_at: Option<Instant> = None;
        while Instant::now() < deadline {
            if matches!(close_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                let since = *disconnected_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(100) {
                    return;
                }
            }
            found = find_confirm_window();
            if found != 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if found == 0 {
            return;
        }
        let hwnd = HWND(found as *mut core::ffi::c_void);
        let remain = deadline.saturating_duration_since(Instant::now());
        // 等用户点完、取消或超时；sender 断开时会立即返回。
        let _ = close_rx.recv_timeout(remain);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, windows::Win32::Foundation::WPARAM(0), LPARAM(0));
        }
    });

    let timeout = tokio::time::sleep(CONFIRM_TIMEOUT);
    tokio::pin!(timeout);
    let decision = tokio::select! {
        res = &mut dialog => res.unwrap_or(ApprovalDecision::Denied),
        _ = cancel.cancelled() => ApprovalDecision::Cancelled,
        _ = &mut timeout => ApprovalDecision::Expired,
        _ = async {
            loop {
                tokio::time::sleep(Duration::from_millis(80)).await;
                if super::win::stop_epoch() != stop_epoch_at_start {
                    break;
                }
            }
        } => ApprovalDecision::Cancelled,
    };

    // 唤醒看门狗：正常结束时窗口已经没了；取消/超时时由它发 WM_CLOSE。
    drop(close_tx);
    let _ = watcher.join();
    if matches!(decision, ApprovalDecision::Cancelled | ApprovalDecision::Expired) {
        // 等关闭请求落地再释放 CONFIRM_LOCK，避免紧接着的下一次确认
        // 枚举到还没消失的旧弹窗，把关闭消息发错对象。
        let _ = tokio::time::timeout(Duration::from_millis(1200), &mut dialog).await;
    }
    decision
}

fn find_confirm_window() -> isize {
    let target = to_wide(CONFIRM_TITLE);
    let pid = unsafe { GetCurrentProcessId() };
    let mut state = FindState {
        pid,
        title: target,
        hit: 0,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_find_proc), LPARAM(&mut state as *mut _ as isize));
    }
    state.hit
}

struct FindState {
    pid: u32,
    title: Vec<u16>,
    hit: isize,
}

unsafe extern "system" fn enum_find_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let state = &mut *(lparam.0 as *mut FindState);
    let mut pid = 0u32;
    windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != state.pid {
        return windows::core::BOOL(1);
    }
    let mut cls = [0u16; 32];
    let n = unsafe { GetClassNameW(hwnd, &mut cls) };
    if n <= 0 {
        return windows::core::BOOL(1);
    }
    let cls = String::from_utf16_lossy(&cls[..n as usize]);
    if cls != "#32770" {
        return windows::core::BOOL(1);
    }
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n <= 0 {
        return windows::core::BOOL(1);
    }
    let got = &buf[..n as usize];
    let want = &state.title[..state.title.len().saturating_sub(1)];
    if got == want {
        state.hit = hwnd.0 as isize;
        return windows::core::BOOL(0);
    }
    windows::core::BOOL(1)
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn clip(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("\n…（文案过长已截断）");
    }
    out
}

/// 用户在确认窗里看到的动作描述。由 `desktop.act` 在弹窗前组装，
/// 不包含任何从模型侧传进来的 HTML/控制符。
pub fn format_confirm_text(
    action: &str,
    target: &str,
    detail: &str,
    warning: &str,
) -> String {
    format!(
        "即将在你的桌面上执行操作：\n\n动作：{action}\n目标：{target}\n{detail}\n\n\
         {warning}\n\n\
         确认后输入会直接发送给目标窗口，部分操作无法撤回。\n\
         此确认只在这台电脑的弹窗里有效；远程页面、MCP、托管/全自动模式都不能代批。\n\
         15 秒内不点「确定」将自动取消。"
    )
}