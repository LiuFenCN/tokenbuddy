//! 桌面动作策略地板（切片 E）。
//!
//! 定位参照 DeskDive / Open Skydive 的安全地板：**关键词缺席不能证明安全**，
//! 所以这里只做两类“能明确判定”的硬拒绝，不靠标题/动作词猜风险：
//! 1. 高风险进程硬拒绝：TokenBuddy 自身、UAC/登录/系统安全进程；
//! 2. 受保护输入框（UIA 标记 IsPassword）：禁止点击、拖动起点和输入文字；
//!    焦点在密码框时也禁止粘贴类组合键（ctrl+v）。
//!
//! 所有 desktop.act 仍一律按高风险、逐次本机确认；策略只是在本机确认之前
//! 再挡一层明确不能做的动作。UIA 不可用/查询失败时不放行“确认它安全”，
//! 而是如实退回普通本机确认流程（fail-closed 不适用于无法识别的普通应用）。

use super::win::{self, Action, WindowInfo};

/// 系统安全 / 登录 / 凭据界面进程：不允许自动输入。
const PROTECTED_PROCESSES: &[&str] = &[
    "consent.exe",
    "logonui.exe",
    "winlogon.exe",
    "lsass.exe",
    "csrss.exe",
    "smss.exe",
    "services.exe",
    "securityhealthservice.exe",
    "credentialuibroker.exe",
    "usoclient.exe",
];

/// 终端/命令行类进程：只加确认提示，不靠“关键词缺席”放行或拒绝。
const TERMINAL_PROCESSES: &[&str] = &[
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "wt.exe",
    "windowsterminal.exe",
    "bash.exe",
    "wsl.exe",
    "mintty.exe",
    "conhost.exe",
];

/// 密码管理器类进程：只加确认提示；密码输入框本身仍由 `check_sensitive` 硬拒绝。
const PASSWORD_MANAGER_PROCESSES: &[&str] = &[
    "keepass.exe",
    "keepassxc.exe",
    "1password.exe",
    "bitwarden.exe",
    "lastpass.exe",
    "dashlane.exe",
    "enpass.exe",
    "protonpass.exe",
];

fn process_basename(process: &str) -> String {
    process
        .trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// 不看动作、只看目标窗口的策略检查；在弹本机确认窗之前调用。
pub fn check_window(info: &WindowInfo) -> Result<(), String> {
    if info.pid == std::process::id() {
        return Err(
            "目标是 TokenBuddy 自己的窗口：不允许自动操作自身界面（避免点击自己的确认窗/设置页）。"
                .into(),
        );
    }
    let base = process_basename(&info.process);
    if PROTECTED_PROCESSES.contains(&base.as_str()) {
        return Err(format!(
            "目标是系统安全/登录进程 {}：策略硬性禁止自动输入。",
            info.process
        ));
    }
    Ok(())
}

/// 给本机确认窗的额外提示（不改变“一律本机确认”的原则，只帮用户判断）。
pub fn risk_notice(info: &WindowInfo) -> Option<&'static str> {
    let base = process_basename(&info.process);
    if TERMINAL_PROCESSES.contains(&base.as_str()) {
        return Some(
            "注意：目标是终端/命令行窗口，这次输入可能直接执行命令或修改系统；请只在完全明白后果时点「确定」。",
        );
    }
    if PASSWORD_MANAGER_PROCESSES.contains(&base.as_str()) {
        return Some(
            "注意：目标是密码管理器窗口；受保护密码输入框会被策略硬性拒绝，仍请确认你确实要自动操作它。",
        );
    }
    if info.class.eq_ignore_ascii_case("#32770") {
        return Some(
            "提示：目标是系统/应用对话框；请确认按钮文字与窗口内容是你期望的操作。",
        );
    }
    None
}

/// 粘贴类快捷键：焦点在密码框时禁止，避免把剪贴板里的内容灌进受保护控件。
pub fn is_paste_chord(chord: &str) -> bool {
    let parts: Vec<String> = chord
        .split('+')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return false;
    }
    let main = parts.last().map(String::as_str).unwrap_or("");
    let mods = &parts[..parts.len().saturating_sub(1)];
    let has_ctrl = mods.iter().any(|m| m == "ctrl" || m == "control");
    let has_shift = mods.iter().any(|m| m == "shift");
    matches!(main, "v" | "insert")
        && ((has_ctrl && !has_shift) || (has_shift && mods.len() == 1))
}

/// 受保护控件检查（会读 UIA，调用方应放到 blocking 线程里）。
/// 返回 Ok(()) 表示没有发现明确的受保护控件命中；不代表“绝对安全”。
pub fn check_sensitive(info: &WindowInfo, action: &Action) -> Result<(), String> {
    match action {
        Action::Type { .. } => {
            if win::focus_is_password(info.pid) {
                return Err(
                    "当前焦点在密码/受保护输入框：禁止自动输入文本。请由用户本人输入。".into(),
                );
            }
        }
        Action::Click { x, y, .. } => {
            if win::point_is_password(info.pid, *x, *y) {
                return Err(
                    "点击位置是密码/受保护输入框：策略禁止自动操作该控件。".into(),
                );
            }
        }
        Action::Drag { x, y, .. } => {
            if win::point_is_password(info.pid, *x, *y) {
                return Err(
                    "拖动起点是密码/受保护输入框：策略禁止自动操作该控件。".into(),
                );
            }
        }
        Action::Key { chord } => {
            if is_paste_chord(chord) && win::focus_is_password(info.pid) {
                return Err(
                    "焦点在密码/受保护输入框：禁止自动发送粘贴快捷键。".into(),
                );
            }
        }
        Action::Scroll { .. } => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::desktop::win::Rect;

    fn win_info(pid: u32, process: &str) -> WindowInfo {
        WindowInfo {
            hwnd: 0x1234,
            pid,
            process: process.into(),
            title: "测试窗口".into(),
            class: "TestClass".into(),
            rect: Rect {
                left: 0,
                top: 0,
                right: 800,
                bottom: 600,
            },
            minimized: false,
            maximized: false,
            foreground: true,
        }
    }

    #[test]
    fn process_basename_strips_paths_and_case() {
        assert_eq!(
            process_basename(r"C:\Windows\System32\CONSENT.EXE"),
            "consent.exe"
        );
        assert_eq!(process_basename("  notepad.exe  "), "notepad.exe");
        assert_eq!(process_basename(""), "");
    }

    #[test]
    fn own_window_is_denied_before_confirmation() {
        let info = win_info(std::process::id(), "tokenbuddy.exe");
        let err = check_window(&info).unwrap_err();
        assert!(err.contains("TokenBuddy 自己"), "{err}");
    }

    #[test]
    fn protected_system_processes_are_denied() {
        for name in [
            r"C:\Windows\System32\consent.exe",
            "LogonUI.exe",
            "WINLOGON.EXE",
            "lsass.exe",
            "CredentialUIBroker.exe",
        ] {
            let info = win_info(99999, name);
            let err = check_window(&info).unwrap_err();
            assert!(err.contains("策略硬性禁止"), "{name}: {err}");
        }
    }

    #[test]
    fn ordinary_application_is_not_blocked_by_window_policy() {
        let info = win_info(99999, "notepad.exe");
        assert!(check_window(&info).is_ok());
    }

    #[test]
    fn terminal_and_password_manager_get_extra_confirm_notice() {
        assert!(risk_notice(&win_info(99999, "pwsh.exe")).is_some());
        assert!(risk_notice(&win_info(99999, "KeePassXC.exe")).is_some());
        let mut dialog = win_info(99999, "app.exe");
        dialog.class = "#32770".into();
        assert!(risk_notice(&dialog).is_some());
        assert!(risk_notice(&win_info(99999, "notepad.exe")).is_none());
    }

    #[test]
    fn paste_chords_are_recognized() {
        assert!(is_paste_chord("ctrl+v"));
        assert!(is_paste_chord("Ctrl + V"));
        assert!(is_paste_chord("shift+v"));
        assert!(is_paste_chord("ctrl+insert"));
        assert!(!is_paste_chord("ctrl+c"));
        assert!(!is_paste_chord("ctrl+shift+v"));
        assert!(!is_paste_chord("v"));
        assert!(!is_paste_chord("ctrl+s"));
        assert!(!is_paste_chord(""));
    }
}