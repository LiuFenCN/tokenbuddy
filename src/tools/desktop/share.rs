//! 远程看屏的“共享窗口”状态。
//!
//! 边界：
//! - 只有**主机本机**（HTTP 对端是回环地址）能选择并开始共享某个可见窗口；
//! - 同一时刻只共享一个窗口，带 TTL（30–900 秒），过期自动失效；
//! - 不共享 TokenBuddy 自己的窗口，避免把设置页里的配对码/令牌送上远程画面；
//! - 远程只能看帧、停止共享/停止当前桌面会话，**不能开始共享，也不能输入**。

use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use super::win;

pub const DEFAULT_TTL_SECS: u64 = 300;
pub const MIN_TTL_SECS: u64 = 30;
pub const MAX_TTL_SECS: u64 = 900;

#[derive(Clone, Debug)]
pub struct ShareTarget {
    pub window: String,
    pub title: String,
    pub process: String,
    pub pid: u32,
    pub hwnd: isize,
    pub started_at: i64,
    pub expires_at: i64,
}

impl ShareTarget {
    pub fn is_expired_at(&self, now_ms: i64) -> bool {
        now_ms >= self.expires_at
    }
}

static SHARE: OnceLock<Mutex<Option<ShareTarget>>> = OnceLock::new();
static CAPTURE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn share_cell() -> &'static Mutex<Option<ShareTarget>> {
    SHARE.get_or_init(|| Mutex::new(None))
}

fn capture_lock() -> &'static Mutex<()> {
    CAPTURE_LOCK.get_or_init(|| Mutex::new(()))
}

fn lock_share() -> std::sync::MutexGuard<'static, Option<ShareTarget>> {
    share_cell().lock().unwrap_or_else(|e| e.into_inner())
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn validate_ttl(ttl_secs: u64) -> Result<u64, String> {
    if !(MIN_TTL_SECS..=MAX_TTL_SECS).contains(&ttl_secs) {
        return Err(format!(
            "共享时长必须在 {MIN_TTL_SECS}–{MAX_TTL_SECS} 秒之间"
        ));
    }
    Ok(ttl_secs)
}

/// 当前共享目标；过期会自动清掉。
pub fn status() -> Option<ShareTarget> {
    let mut guard = lock_share();
    let expired = guard
        .as_ref()
        .map(|s| s.is_expired_at(now_ms()))
        .unwrap_or(false);
    if expired {
        *guard = None;
        return None;
    }
    guard.clone()
}

/// 清除共享状态，返回之前是否有共享。
pub fn stop() -> bool {
    lock_share().take().is_some()
}

pub fn clear() {
    *lock_share() = None;
}

fn clear_if_window(window: &str) {
    let mut guard = lock_share();
    if guard
        .as_ref()
        .map(|s| s.window == window)
        .unwrap_or(false)
    {
        *guard = None;
    }
}

/// 开始共享一个已存在的窗口（仅由本机 HTTP 入口调用）。
pub fn start(window: &str, ttl_secs: u64) -> Result<ShareTarget, String> {
    let ttl_secs = validate_ttl(ttl_secs)?;
    let window = window.trim();
    if window.is_empty() {
        return Err("请先选择一个要共享的窗口".into());
    }
    let info = win::read_target(window)?;
    if info.pid == std::process::id() {
        return Err("不能共享 TokenBuddy 自己的窗口".into());
    }
    if info.minimized {
        return Err("该窗口已最小化，请先在主机恢复它再共享".into());
    }
    let now = now_ms();
    let target = ShareTarget {
        window: window.to_string(),
        title: info.title.clone(),
        process: info.process.clone(),
        pid: info.pid,
        hwnd: info.hwnd,
        started_at: now,
        expires_at: now + (ttl_secs as i64) * 1000,
    };
    *lock_share() = Some(target.clone());
    Ok(target)
}

/// 可选择的窗口列表（本地界面用；过滤掉 TokenBuddy 自身）。
pub fn candidates() -> Vec<win::WindowInfo> {
    let me = std::process::id();
    win::list_windows(60, false)
        .into_iter()
        .filter(|w| w.pid != me)
        .collect()
}

/// 抓取共享窗口的当前帧（PNG 字节）。窗口关闭/隐藏时清掉共享并返回错误。
pub fn capture_frame() -> Result<(Vec<u8>, ShareTarget), String> {
    // 串行抓帧，避免远程轮询叠加把 CPU 打满。
    let _cap = capture_lock().lock().unwrap_or_else(|e| e.into_inner());
    let share = status().ok_or_else(|| "当前没有正在共享的窗口（可能已过期或已停止）".to_string())?;
    let info = match win::read_target(&share.window) {
        Ok(info) => info,
        Err(e) => {
            clear_if_window(&share.window);
            return Err(format!("共享窗口已关闭或不可用：{e}"));
        }
    };
    if info.minimized {
        return Err("共享窗口已最小化，请先在主机恢复该窗口".into());
    }
    let (_, _, bytes) = win::capture_window_png_bytes(&info)?;
    Ok((bytes, share))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_target(expires_at: i64) -> ShareTarget {
        ShareTarget {
            window: "1:0x1".into(),
            title: "t".into(),
            process: "p.exe".into(),
            pid: 1,
            hwnd: 1,
            started_at: 0,
            expires_at,
        }
    }

    // 这些用例共用进程级 SHARE，串行执行避免互相踩状态。
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn ttl_is_bounded() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(validate_ttl(300).is_ok());
        assert!(validate_ttl(MIN_TTL_SECS).is_ok());
        assert!(validate_ttl(MAX_TTL_SECS).is_ok());
        assert!(validate_ttl(0).is_err());
        assert!(validate_ttl(MAX_TTL_SECS + 1).is_err());
    }

    #[test]
    fn target_expires_at_boundary() {
        let t = fake_target(1_000);
        assert!(!t.is_expired_at(999));
        assert!(t.is_expired_at(1_000));
        assert!(t.is_expired_at(1_001));
    }

    #[test]
    fn stop_clears_only_matching_window() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *lock_share() = Some(fake_target(now_ms() + 60_000));
        clear_if_window("other");
        assert!(status().is_some());
        clear_if_window("1:0x1");
        assert!(status().is_none());
        assert!(!stop());
    }

    #[test]
    fn start_and_capture_reject_bad_input_without_sharing() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        assert!(start("", 300).is_err());
        assert!(start("1:0x1", 0).is_err());
        assert!(start("not-a-window", 300).is_err());
        assert!(status().is_none());
        assert!(capture_frame().is_err());
    }
}