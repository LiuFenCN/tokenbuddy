//! 桌面壳（tokenbuddy.exe）：同进程跑内核服务（serve）+ 原生窗口（wry/tao + WebView2）。
//!
//! 双击即用、关窗即退 —— 界面不再经过浏览器。
//! **这是唯一要交付的可执行文件**：内核已经编进同一个进程，不再有 serve.exe。
//! 开发/自动化要一个纯服务端时，跑 `tokenbuddy.exe --serve`（无窗口、只开内核）。
//!
//! 分层边界不动：窗口只是把 `http://127.0.0.1:7717` 装进一个原生框里。
//!
//! 稳定性三防线（都源于真实闪退风险）：
//!   1. 单实例命名互斥锁 —— 双开时 WebView2 用户数据目录会被第一实例锁住，
//!      第二实例秒退（"闪一下就没了"）。改为：激活已有窗口后干净退出。
//!   2. panic 钩子写 `data/crash.log` —— release 无控制台，panic 默认无声死；
//!      写了日志 + 弹原生错误框，闪退至少能被看见、能被诊断。
//!   3. fatal() 同样落盘 —— 窗口/WebView2 创建失败不再是黑箱。

// release 版不弹控制台窗口；debug 版保留（cargo run 时能看日志）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "../server/serve.rs"]
mod serve;

use std::net::TcpStream;
use std::sync::OnceLock;

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
#[cfg(windows)]
use tao::platform::windows::WindowExtWindows;
use tao::window::WindowBuilder;

/// 窗口拖动必须回到创建窗口的 UI 线程执行：`ReleaseCapture()` 只释放**调用线程**
/// 的鼠标捕获，扔到 tokio 线程里发 `WM_NCLBUTTONDOWN` 是拖不动的。
#[derive(Debug, Clone, Copy)]
pub enum UserEvent {
    Drag,
    /// 托盘点了「打开主窗口」，或者从托盘图标左键点回来
    Show,
    /// 托盘菜单里的「退出」—— 只有这里才真的结束进程
    Quit,
}

static DRAG_PROXY: OnceLock<EventLoopProxy<UserEvent>> = OnceLock::new();
/// 托盘事件是在它自己的线程里回调的，要动窗口得回 UI 线程。
static UI_PROXY: OnceLock<EventLoopProxy<UserEvent>> = OnceLock::new();

/// 从任意线程请求 UI 线程开始一次系统拖动。发完就返回，不阻塞 HTTP worker。
pub fn request_window_drag() {
    if let Some(proxy) = DRAG_PROXY.get() {
        let _ = proxy.send_event(UserEvent::Drag);
    }
}

/// 真正退出进程（托盘菜单 / 设置里的「退出」都走这里）。
/// 和「关窗」区分开：关窗只是收进托盘，服务继续跑。
pub fn request_window_quit() {
    if let Some(proxy) = UI_PROXY.get() {
        let _ = proxy.send_event(UserEvent::Quit);
    }
}

/// 把窗口从托盘叫回来（设置里的「显示主窗口」用）。
pub fn request_window_show() {
    if let Some(proxy) = UI_PROXY.get() {
        let _ = proxy.send_event(UserEvent::Show);
    }
}

#[cfg(windows)]
fn native_drag(window: &tao::window::Window) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, HTCAPTION, WM_NCLBUTTONDOWN};
    unsafe {
        ReleaseCapture();
        SendMessageW(
            window.hwnd() as *mut core::ffi::c_void,
            WM_NCLBUTTONDOWN,
            HTCAPTION as usize,
            0,
        );
    }
}

const ADDR: &str = "127.0.0.1:7717";
const WINDOW_TITLE: &str = "TokenBuddy";

/// 去掉标题栏后 tao 会把 `WS_THICKFRAME` 一起摘掉，窗口就再也拖不动边。
/// 这里只把"可缩放边框"加回来：仍然没有标题栏，但鼠标到边缘能拉伸、DWM 也有阴影。
#[cfg(windows)]
fn restore_resize_frame(window: &tao::window::Window) {
    use tao::platform::windows::WindowExtWindows as _;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_THICKFRAME,
    };

    let hwnd = window.hwnd() as *mut core::ffi::c_void;
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        SetWindowLongW(hwnd, GWL_STYLE, style | WS_THICKFRAME as i32);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

#[cfg(not(windows))]
fn restore_resize_frame(_window: &tao::window::Window) {}

/// 原生标题栏改成深色，和应用面板同一套配色。
///
/// 不改成无边框自绘：那要不就丢系统的最小化/最大化/贴边手势，要么自己补一整套
/// 命中测试和 DPI 逻辑。这里只调用 DWM，控件、拖拽、系统菜单都留着，颜色跟着走。
/// Win10 早期版本不认 35/36/34，调用失败就算了，窗口照样能开。
#[cfg(windows)]
fn style_native_titlebar(window: &tao::window::Window) {
    use tao::platform::windows::WindowExtWindows as _;
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;

    let hwnd = window.hwnd() as *mut core::ffi::c_void;
    // COLORREF = 0x00BBGGRR
    let dark: u32 = 1;
    let caption: u32 = 0x0010_1214; // #141210
    let text: u32 = 0x00d6_e0e8; // #e8e0d6
    let border: u32 = 0x001f_2a3a; // #3a2a1f
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            20, // DWMWA_USE_IMMERSIVE_DARK_MODE
            &dark as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            35, // DWMWA_CAPTION_COLOR
            &caption as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            36, // DWMWA_TEXT_COLOR
            &text as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            34, // DWMWA_BORDER_COLOR
            &border as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(not(windows))]
fn style_native_titlebar(_window: &tao::window::Window) {}

/// 托盘图标 + 右键菜单。
///
/// 为什么需要它：这个进程同时是内核服务（端口、SQLite、正在跑的任务都在这），
/// 点 × 直接退等于把用户的后台助手一起杀了 —— 关窗只能是「收进托盘」，
/// 真正的退出放在托盘菜单里。
#[cfg(windows)]
fn build_tray() -> Option<tray_icon::TrayIcon> {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};

    let menu = Menu::new();
    let show = MenuItem::new("打开主窗口", true, None);
    let quit = MenuItem::new("退出 TokenBuddy", true, None);
    if menu
        .append_items(&[&show, &PredefinedMenuItem::separator(), &quit])
        .is_err()
    {
        return None;
    }

    let show_id = show.id().clone();
    let quit_id = quit.id().clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
        let Some(proxy) = UI_PROXY.get() else { return };
        if e.id == show_id {
            let _ = proxy.send_event(UserEvent::Show);
        } else if e.id == quit_id {
            let _ = proxy.send_event(UserEvent::Quit);
        }
    })));
    TrayIconEvent::set_event_handler(Some(|e: TrayIconEvent| {
        let Some(proxy) = UI_PROXY.get() else { return };
        match e {
            // 左键单击 / 双击：把窗口叫回来（习惯动作，不弹菜单）
            TrayIconEvent::Click {
                button: tray_icon::MouseButton::Left,
                button_state: tray_icon::MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: tray_icon::MouseButton::Left,
                ..
            } => {
                let _ = proxy.send_event(UserEvent::Show);
            }
            _ => {}
        }
    }));

    // 图标直接用 exe 里那份资源（build.rs 用 winres 嵌进去的），
    // 找不到就给个纯色方块兜底 —— 托盘上宁可丑，也不能没有。
    let icon = Icon::from_resource(1, None)
        .or_else(|_| Icon::from_resource(32512, None))
        .unwrap_or_else(|_| {
            let mut rgba = Vec::with_capacity(16 * 16 * 4);
            for _ in 0..16 * 16 {
                rgba.extend_from_slice(&[59, 130, 246, 255]);
            }
            Icon::from_rgba(rgba, 16, 16).expect("16x16 纯色图标必成")
        });

    match TrayIconBuilder::new()
        .with_title(WINDOW_TITLE)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("TokenBuddy · 在后台跑")
        .with_icon(icon)
        .build()
    {
        Ok(t) => {
            append_tray_log("ok");
            Some(t)
        }
        Err(e) => {
            append_tray_log(&format!("build failed: {e}"));
            None
        }
    }
}

/// 托盘建没建起来要留痕：release 无控制台，托盘没出现时用户只会看到
/// 「点了关，窗口没了，再也找不回来」——至少能从日志里看出原因。
fn append_tray_log(line: &str) {
    use std::io::Write;
    let dir = std::path::Path::new("data");
    let _ = std::fs::create_dir_all(dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("tray.log"))
    {
        let _ = writeln!(f, "[{}] {line}", chrono_now());
    }
}

#[cfg(not(windows))]
fn build_tray() {}

fn main() {
    // exe 所在目录、上一级、上两级里，哪个有 `web/dist/index.html` 就把
    // 工作目录定位到那里：
    // - 开发构建在 target/release/ 下，项目根在上两级；
    // - 安装包把 exe 和 web/dist 并排装在同一个目录，项目根就是 exe 所在目录。
    // web/dist、data/（数据库、工作区）都是 CWD 相对路径，定位错了界面就只剩 API。
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
    {
        let roots = [
            Some(dir.clone()),
            dir.parent().map(|p| p.to_path_buf()),
            dir.parent()
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf()),
        ];
        for root in roots.into_iter().flatten() {
            if root.join("web/dist/index.html").exists() {
                let _ = std::env::set_current_dir(&root);
                break;
            }
        }
    }

    install_panic_hook();

    // ---- `--serve`：只开内核，不起窗口 ----
    // 给自动化/开发用。产品交付仍然只有这一个 exe，不再单独产 serve.exe：
    // 多一个 exe，用户就多一个"到底该双击哪个"的疑问。
    if std::env::args().any(|a| a == "--serve") {
        if let Err(e) = serve::main() {
            eprintln!("内核退出：{e}");
            std::process::exit(1);
        }
        return;
    }

    // ---- 单实例防线：双开不再撞 WebView2 数据目录锁 ----
    if !acquire_single_instance() {
        // 「保存并重启」拉起来的子进程抢不到锁是**正常的**：旧进程还在跑，
        // 它 300ms 后才 exit。这时候如果按"双开"处理（把旧窗口拉前台、自己退出），
        // 用户看到的就是"点了保存并重启，程序直接没了"。所以重启场景要等锁。
        if std::env::var("TOKENBUDDY_RESPAWN").is_ok() && wait_for_instance_lock() {
            // 拿到锁 = 旧进程已经退场，继续按正常启动流程走
        } else {
            activate_existing_window();
            return; // 已经有实例在跑，安静退出，用户看到的是旧窗口被拉到前台
        }
    }

    // serve::main 经 #[tokio::main] 展开后是普通阻塞函数（自建 runtime），
    // 放独立线程跑，与主线程的事件循环互不干扰。
    // panic 在线程内被捕获成错误串，不让它无声蒸发。
    let server = std::thread::spawn(|| match std::panic::catch_unwind(serve::main) {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("内核返回错误：{e}")),
        Err(panic) => {
            let msg = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "未知 panic".into());
            Some(format!("内核线程 panic：{msg}"))
        }
    });

    // 最多等 15 秒端口就绪（实际是毫秒级：开 SQLite + 绑端口）。
    // 默认端口要是落在系统保留段里，内核会回退到临时端口 —— 这里必须跟着
    // 内核实际绑定的地址走，否则明明启动成功，窗口还在连 7717 然后报错。
    let mut ready_addr = ADDR.to_string();
    let mut ready = false;
    for _ in 0..150 {
        if let Some(a) = serve::bound_addr() {
            let ip = if a.ip().is_unspecified() {
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            } else {
                a.ip()
            };
            ready_addr = format!("{ip}:{}", a.port());
        }
        if TcpStream::connect(ready_addr.as_str()).is_ok() {
            ready = true;
            break;
        }
        if server.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !ready {
        // 端口被别的实例占着也算就绪（单实例体验：后开的重定向到先开的）
        if let Some(a) = serve::bound_addr() {
            let ip = if a.ip().is_unspecified() {
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            } else {
                a.ip()
            };
            ready_addr = format!("{ip}:{}", a.port());
        }
        if TcpStream::connect(ready_addr.as_str()).is_err() {
            let detail = server
                .join()
                .ok()
                .and_then(|e| e)
                .unwrap_or_else(|| "15 秒内端口未就绪".into());
            fatal(&format!("内核服务启动失败：{detail}"));
        }
    }

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let _ = DRAG_PROXY.set(event_loop.create_proxy());
    let _ = UI_PROXY.set(event_loop.create_proxy());

    let window = match WindowBuilder::new()
        .with_title(WINDOW_TITLE)
        .with_inner_size(LogicalSize::new(1440.0f64, 900.0f64))
        .with_min_inner_size(LogicalSize::new(960.0f64, 600.0f64))
        // 自绘标题栏：系统标题栏不要了，拖动/三个按钮由前端调 /api/window/*。
        .with_decorations(false)
        .build(&event_loop)
    {
        Ok(w) => w,
        Err(e) => fatal(&format!("窗口创建失败：{e}")),
    };
    style_native_titlebar(&window);
    restore_resize_frame(&window);
    serve::set_host_hwnd(window.hwnd());

    // WebView2 调试口：设 TOKENBUDDY_CDP_PORT=9222 时开启 CDP 远程调试，
    // 供自动化验证（点击/截图）直连页面，不抢用户前台。日常双击不设，零开销。
    use wry::WebViewBuilderExtWindows as _;
    let mut builder = wry::WebViewBuilder::new().with_url(format!("http://{ready_addr}"));
    if let Ok(port) = std::env::var("TOKENBUDDY_CDP_PORT") {
        if !port.trim().is_empty() {
            builder = builder.with_additional_browser_args(format!(
                "--remote-debugging-port={port} --remote-allow-origins=*"
            ));
        }
    }
    let webview = match builder.build(&window) {
        Ok(wv) => wv,
        Err(e) => fatal(&format!(
            "WebView2 初始化失败：{e}\n\n请安装 Microsoft Edge WebView2 Runtime 后重试。"
        )),
    };

    // 首次铺满必须在建好 webview 后主动做一次：窗口的 Resized 事件在 webview
    // 创建前就已经发生完了，wry 初始化时给的默认 bounds 很小（实测 144×19），
    // 等用户拖窗才触发 Resized 的话，启动后界面就缩在左上角一小块。
    let initial = window.inner_size();
    if initial.width > 0 && initial.height > 0 {
        let logical = initial.to_logical::<f64>(window.scale_factor());
        let _ = webview.set_bounds(wry::Rect {
            position: tao::dpi::LogicalPosition::new(0.0, 0.0).into(),
            size: logical.into(),
        });
    }

    // 全窗 webview：除了关窗，还要显式跟随 Resized 铺满。
    // wry 在 Windows 上虽有 WM_SIZE 子类化，但实测（外部 SetWindowPos 缩窗后
    // innerWidth 不变）它并不可靠 —— 用户拖窗口界面就会被裁掉。
    // 以 tao 的 Resized 事件为准，物理像素换算成逻辑尺寸后铺满客户区。
    // 托盘图标要在事件循环里一直活着：一旦 drop，图标就从托盘消失。
    let _tray = build_tray();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::Drag) => {
                #[cfg(windows)]
                native_drag(&window);
            }
            // 关窗 = 收进托盘。进程里有内核服务、正在跑的任务、SQLite，
            // 一起杀掉不是「关闭窗口」该有的后果；真退出走托盘菜单。
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                window.set_visible(false);
            }
            Event::UserEvent(UserEvent::Show) => {
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
            }
            Event::UserEvent(UserEvent::Quit) => {
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(size),
                ..
            } => {
                if size.width > 0 && size.height > 0 {
                    let scale = window.scale_factor();
                    let logical = size.to_logical::<f64>(scale);
                    let _ = webview.set_bounds(wry::Rect {
                        position: tao::dpi::LogicalPosition::new(0.0, 0.0).into(),
                        size: logical.into(),
                    });
                }
            }
            _ => {}
        }
        let _ = &window; // 保活
    });
}

/// 单实例命名互斥锁。拿到锁返回 true；已有人持有（另一个实例在跑）返回 false。
/// 持锁句柄故意不 CloseHandle —— 进程活着锁就在，进程死了系统自动释放。
///
/// **失败时必须关掉手里那个句柄。** CreateMutexW 在对象已存在时返回的是指向
/// 同一个对象的又一个句柄；不关就是指标本进程在给那个对象续命，于是
/// 「等旧进程退出后锁释放」永远等不到 —— 重启流程会被自己卡死（真踩过：
/// 点「保存并重启」程序直接消失，因为子进程等了 8 秒还是"已存在"就退出了）。
#[cfg(windows)]
fn acquire_single_instance() -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = std::ffi::OsStr::new("Local\\TokenBuddy.SingleInstance")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        // 创建失败（权限等罕见情况）宁可退回旧行为也不拦用户：当作拿到锁
        return true;
    }
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already {
        unsafe { CloseHandle(handle) };
        return false;
    }
    // 成功这条路径故意不关：句柄活着锁才活着
    true
}

#[cfg(not(windows))]
fn acquire_single_instance() -> bool {
    true
}

/// 重启场景专用：最多等 8 秒，直到旧进程放开互斥锁。
///
/// 为什么必须有这一步：互斥锁是进程级句柄，旧进程 exit 之前一直归它。
/// 新进程如果抢不到就退，重启就变成了"程序消失"。8 秒是兜底上限
/// —— 旧进程 300ms 后就 exit，正常情况 300~500ms 就能拿到。
#[cfg(windows)]
fn wait_for_instance_lock() -> bool {
    for _ in 0..80 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if acquire_single_instance() {
            return true;
        }
    }
    false
}

#[cfg(not(windows))]
fn wait_for_instance_lock() -> bool {
    true
}

/// 已有实例在跑：把它从任务栏拉到前台（最小化先还原），让用户知道"已经开着了"。
#[cfg(windows)]
fn activate_existing_window() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    let class: Vec<u16> = std::ffi::OsStr::new(WINDOW_TITLE)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let hwnd = unsafe { FindWindowW(std::ptr::null(), class.as_ptr()) };
    if hwnd != std::ptr::null_mut() {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(not(windows))]
fn activate_existing_window() {}

/// panic 钩子：release 无控制台，panic 默认无声死 —— 用户眼里就是"闪退"。
/// 写 `data/crash.log`（时间戳 + 位置 + 消息）并弹原生错误框，闪退可诊断、可见。
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!(
            "[{}] PANIC {}\n  location: {}\n",
            chrono_now(),
            info.payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "未知 panic".into()),
            info.location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_else(|| "?".into()),
        );
        append_crash_log(&msg);
        // 错误框放在独立线程：panic 钩子里阻塞主线程可能死锁事件循环
        #[cfg(windows)]
        {
            let m = msg.clone();
            std::thread::spawn(move || show_error_box(&m));
        }
    }));
}

/// 简单时间戳（避免为此引 chrono 依赖）
fn chrono_now() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map(|s| {
            let days = s / 86400;
            let (h, m, sec) = ((s % 86400) / 3600, (s % 3600) / 60, s % 60);
            // 从 1970 起算年月日（够用即可，只求日志能对时间）
            let mut year = 1970i64;
            let mut rest = days as i64;
            loop {
                let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
                let len = if leap { 366 } else { 365 };
                if rest < len {
                    break;
                }
                rest -= len;
                year += 1;
            }
            format!("{year}-day{rest} {h:02}:{m:02}:{sec:02}")
        })
        .unwrap_or_else(|_| "?".into())
}

/// 崩溃日志：固定写项目根 data/crash.log（CWD 已在 main 开头定位到项目根）
fn append_crash_log(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("data/crash.log")
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// release 版无控制台，错误必须能被看见：落盘 + 弹 Windows 原生错误对话框再退出。
fn fatal(msg: &str) -> ! {
    eprintln!("{msg}");
    append_crash_log(&format!("[{}] FATAL {msg}\n", chrono_now()));
    show_error_box(msg);
    std::process::exit(1);
}

#[cfg(windows)]
fn show_error_box(msg: &str) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let wide: Vec<u16> = std::ffi::OsStr::new(msg)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let title: Vec<u16> = std::ffi::OsStr::new(WINDOW_TITLE)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(not(windows))]
fn show_error_box(_msg: &str) {}
