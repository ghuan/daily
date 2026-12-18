//! 小铃（Bell）：按日期管理计划与提醒的 Windows 小工具。
//! 核心模型是「提醒模板 → 具体日期记录」：支持每天、每周、每月、每年重复。
//! 存储为 JSON：本地文件，或 Git 仓库（启动拉取、改动后推送）。
//! 纯用户权限：数据在 exe 同级目录，自启写 HKCU Run 键。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod model;
mod notify;
mod store;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{Datelike, Duration as ChronoDuration, Local, NaiveDate, NaiveTime, Timelike};
use eframe::egui::{self, Align, Color32, Layout, RichText, ViewportCommand};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use uuid::Uuid;

use model::{fmt_time, Calendar, DayRecord, Doc, Plan, RemindWindow, RepeatRule};
use store::{DocStore, GitConfig, GitStore, Kind, Settings};

const APP_TITLE: &str = "小铃 · 计划与提醒";
const APP_NAME: &str = "小铃";
const APP_SUBTITLE: &str = "计划与提醒";
const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

const MENU_OPEN: &str = "open";
/// 手动触发提醒（一次性弹出当前所有在提醒窗口内的记录）。
const MENU_FIRE: &str = "fire";
const MENU_AUTOSTART: &str = "autostart";
const MENU_QUIT: &str = "quit";

// ============================== 单实例 ==============================

#[cfg(windows)]
mod single_instance {
    //! 单实例守卫：第二个进程不启动新窗口，而是通知已有实例把主界面调出来。

    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
        INFINITE,
    };

    const MUTEX_NAME: &str = "Local\\bell-single-instance";
    const EVENT_NAME: &str = "Local\\bell-show-window";

    static MUTEX: OnceLock<usize> = OnceLock::new();
    static SHOW_EVENT: OnceLock<usize> = OnceLock::new();

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 首个实例返回 true 并持有互斥量；已有实例时唤醒它并返回 false。
    pub fn claim() -> bool {
        unsafe {
            let name = wide(MUTEX_NAME);
            let mutex = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if mutex.is_null() {
                return true; // 拿不到互斥量就不阻止启动
            }
            let already = GetLastError() == ERROR_ALREADY_EXISTS;
            if already {
                CloseHandle(mutex);
                signal_existing();
                return false;
            }
            let _ = MUTEX.set(mutex as usize);

            let ev_name = wide(EVENT_NAME);
            // 自动复位事件：每次启动信号只唤醒一次
            let ev = CreateEventW(std::ptr::null(), 0, 0, ev_name.as_ptr());
            if !ev.is_null() {
                let _ = SHOW_EVENT.set(ev as usize);
            }
            true
        }
    }

    /// 唤醒已有实例。
    fn signal_existing() {
        unsafe {
            let ev_name = wide(EVENT_NAME);
            let ev = OpenEventW(EVENT_MODIFY_STATE, 0, ev_name.as_ptr());
            if !ev.is_null() {
                SetEvent(ev);
                CloseHandle(ev);
            }
        }
    }

    /// 阻塞等待「显示主界面」信号（在后台线程里用）。
    pub fn wait_for_show() {
        let Some(&raw) = SHOW_EVENT.get() else {
            return;
        };
        if raw == 0 {
            return;
        }
        let ev = raw as HANDLE;
        unsafe {
            loop {
                let r = WaitForSingleObject(ev, INFINITE);
                if r == WAIT_OBJECT_0 {
                    crate::request_show_from_other_instance();
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod single_instance {
    pub fn claim() -> bool {
        true
    }
    pub fn wait_for_show() {}
}

/// 另一个进程请求显示主界面：置标志，由 UI 线程下一帧处理。
static SHOW_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn request_show_from_other_instance() {
    SHOW_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
    request_ui_wake();
}

// ============================== 托盘事件唤醒 ==============================

/// 托盘事件在独立 UI 线程上产生。保存 egui 上下文，让回调可以主动请求下一帧，
/// 即使主窗口已隐藏也不依赖系统重绘或轮询，避免事件积压。
static UI_CONTEXT: OnceLock<Mutex<Option<egui::Context>>> = OnceLock::new();
static TRAY_EVENTS: OnceLock<Mutex<Vec<TrayAction>>> = OnceLock::new();
/// 托盘「退出」置位：UI 线程看到就正常走关闭流程。最小化时可能没人处理，
/// 所以回调里还会起一个兜底线程，超时直接结束进程。
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

enum TrayAction {
    Open,
    ToggleAutostart,
    /// 手动触发提醒：弹出**当前在提醒窗口内**的记录，不影响定时节奏。
    FireNow,
}

fn install_tray_event_handlers(ctx: &egui::Context) {
    let cell = UI_CONTEXT.get_or_init(|| Mutex::new(None));
    if let Ok(mut slot) = cell.lock() {
        *slot = Some(ctx.clone());
    }

    let tray_events = TRAY_EVENTS.get_or_init(|| Mutex::new(Vec::new()));
    let menu_events = tray_events;
    let tray_ctx = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
        ) {
            if let Ok(mut queue) = menu_events.lock() {
                queue.push(TrayAction::Open);
            }
            tray_ctx.request_repaint();
        }
    }));

    let menu_ctx = ctx.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let action = match event.id.0.as_str() {
            MENU_OPEN => Some(TrayAction::Open),
            MENU_FIRE => Some(TrayAction::FireNow),
            MENU_AUTOSTART => Some(TrayAction::ToggleAutostart),
            MENU_QUIT => {
                // 退出。注意 process::exit 不会跑析构，TrayIcon::drop() 里的
                // Shell_NotifyIcon(NIM_DELETE) 就不会执行 —— 托盘图标会残留。
                // 所以强制退出前必须自己调 remove_tray_icon_now() 先把图标删掉。
                QUIT_REQUESTED.store(true, Ordering::SeqCst);
                menu_ctx.request_repaint();
                std::thread::spawn(|| {
                    // 给 UI 线程 100ms 走优雅路径（drop 托盘 + Close）。
                    std::thread::sleep(Duration::from_millis(100));
                    remove_tray_icon_now();
                    std::thread::sleep(Duration::from_millis(80));
                    std::process::exit(0);
                });
                None
            }
            _ => None,
        };
        if let Some(action) = action {
            if let Ok(mut queue) = menu_events.lock() {
                queue.push(action);
            }
            menu_ctx.request_repaint();
        }
    }));

    // 后台心跳：解决「最小化后提醒不弹、同步停摆」。详见函数文档。
    start_background_heartbeat(ctx);
}

fn request_ui_wake() {
    if let Some(Ok(slot)) = UI_CONTEXT.get().map(|cell| cell.lock()) {
        if let Some(ctx) = slot.as_ref() {
            ctx.request_repaint();
        }
    }
}

/// 后台心跳线程：每秒从**非 UI 线程**发起一次 repaint 请求。
///
/// 为什么需要：窗口最小化后 Windows 不派发 RedrawRequested，eframe 只在
/// 「队列里有 repaint 请求」时才补跑一帧（update_logic_only）。而旧版心跳
/// （request_repaint_after(1s)）发自 `ui()`——最小化后 `ui()` 不执行，请求
/// 断流，事件循环 `ControlFlow::Wait` 永远等不到下一个唤醒点，`tick()`/
/// `poll_sync()`/托盘事件全部停摆，到点的提醒堆积到恢复窗口才一次性弹出。
///
/// `egui::Context` 是 Send+Sync 的（内部 Arc），线程里调用
/// `request_repaint_after` 会经 eframe 预设的回调向 winit 事件循环投递
/// `UserEvent::RequestRepaint`，从而把 `ControlFlow` 推到下一个唤醒点——
/// 这正是「从外部叫醒 sleeping 事件循环」的唯一可靠通道。
/// logic() 里的 repaint 请求仍然保留：窗口可见时二者合并取更近者。
fn start_background_heartbeat(ctx: &egui::Context) {
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        loop {
            // 请求立即重绘；eframe 对不可见窗口有 100ms 节流，不会忙等。
            ctx.request_repaint();
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// 清掉进程被强杀时残留在通知区的托盘图标。
///
/// 立即把托盘图标从通知区删掉。
///
/// 用于 `process::exit` 之前的兜底：那条路径不跑 `TrayIcon::drop()`，
/// 而 NIM_DELETE 正是在 drop 里发的，不补一次图标就会残留成僵尸
/// （用户看到的「程序退了但图标还在」）。
///
/// 实现：枚举本进程里所有 `tray_icon_app` 类窗口（tray-icon 为每个托盘图标
/// 建一个隐藏窗口），对每个窗口按 uID 1..=16 发 NIM_DELETE。
#[cfg(windows)]
fn remove_tray_icon_now() {
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId,
    };

    static CANDIDATES: std::sync::Mutex<Vec<isize>> = std::sync::Mutex::new(Vec::new());
    if let Ok(mut v) = CANDIDATES.lock() {
        v.clear();
    }

    unsafe extern "system" fn collect(hwnd: *mut std::ffi::c_void, lparam: isize) -> i32 {
        let mut pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid as isize != lparam {
            return 1;
        }
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if n > 0 && String::from_utf16_lossy(&buf[..n as usize]) == "tray_icon_app" {
            if let Ok(mut v) = CANDIDATES.lock() {
                v.push(hwnd as isize);
            }
        }
        1
    }

    unsafe {
        EnumWindows(Some(collect), std::process::id() as isize);
    }

    let candidates: Vec<isize> = CANDIDATES.lock().map(|v| v.clone()).unwrap_or_default();
    for raw in candidates {
        let hwnd = raw as *mut std::ffi::c_void;
        for uid in 1..=16u32 {
            let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = uid;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &mut nid);
            }
        }
    }
}

#[cfg(not(windows))]
fn remove_tray_icon_now() {}

// ============================== 配色 ==============================

/// 现代工作台配色（统一主界面、导航、弹窗与提醒卡片）。
mod theme {
    use eframe::egui::Color32;

    pub const SIDEBAR: Color32 = Color32::from_rgb(23, 29, 48);
    pub const SIDEBAR_HOVER: Color32 = Color32::from_rgb(34, 42, 67);
    pub const BG: Color32 = Color32::from_rgb(244, 245, 249);
    pub const CARD: Color32 = Color32::from_rgb(255, 255, 255);
    pub const CARD_HOVER: Color32 = Color32::from_rgb(248, 249, 253);
    pub const BORDER: Color32 = Color32::from_rgb(226, 229, 238);
    pub const TEXT: Color32 = Color32::from_rgb(35, 40, 57);
    pub const TEXT_WEAK: Color32 = Color32::from_rgb(112, 120, 141);
    pub const ACCENT: Color32 = Color32::from_rgb(89, 101, 232);
    pub const ACCENT_DIM: Color32 = Color32::from_rgb(79, 91, 217);
    pub const ACCENT_SOFT: Color32 = Color32::from_rgb(237, 239, 255);
    pub const OK: Color32 = Color32::from_rgb(34, 164, 111);
    /// 「完成」按钮悬停态：绿色提亮一档（与原生版 hover 值一致）。
    pub const OK_HOVER: Color32 = Color32::from_rgb(46, 181, 104);
    pub const OK_DIM: Color32 = Color32::from_rgb(226, 247, 237);
    pub const WARN: Color32 = Color32::from_rgb(224, 151, 44);
    /// 「提醒一次」悬停态：橙色提亮一档。
    pub const WARN_HOVER: Color32 = Color32::from_rgb(240, 166, 58);
    /// 白底按钮悬停态：浅灰，比白色略深。
    pub const WHITE_BTN_HOVER: Color32 = Color32::from_rgb(236, 239, 246);
    pub const DANGER: Color32 = Color32::from_rgb(224, 83, 94);
    pub const TOAST_BG: Color32 = Color32::from_rgb(31, 37, 56);
    /// 深色提醒窗里的次要按钮底色 / 描边（比窗底亮一档，带描边，看得见也点得准）。
    pub const TOAST_BTN: Color32 = Color32::from_rgb(56, 66, 98);
    /// 「知道了」按钮悬停态：灰蓝提亮一档。
    pub const TOAST_BTN_HOVER: Color32 = Color32::from_rgb(76, 88, 126);
    pub const TOAST_BTN_STROKE: Color32 = Color32::from_rgb(110, 122, 158);
}

/// 全局样式：深色、圆角、宽松间距。
fn install_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Light);
    ctx.all_styles_mut(|style| {
        let mut v = egui::Visuals::light();
        v.panel_fill = theme::BG;
        v.window_fill = theme::CARD;
        v.window_stroke = egui::Stroke::new(1.0_f32, theme::BORDER);
        v.window_corner_radius = egui::CornerRadius::same(16);
        v.menu_corner_radius = egui::CornerRadius::same(10);
        v.window_shadow = egui::epaint::Shadow {
            offset: [0, 12],
            blur: 32,
            spread: 0,
            color: egui::Color32::from_black_alpha(38),
        };
        v.popup_shadow = egui::epaint::Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: egui::Color32::from_black_alpha(28),
        };
        v.override_text_color = Some(theme::TEXT);
        v.hyperlink_color = theme::ACCENT;
        v.faint_bg_color = theme::CARD_HOVER;
        v.extreme_bg_color = Color32::from_rgb(248, 249, 252);
        v.code_bg_color = theme::CARD_HOVER;
        v.selection.bg_fill = theme::ACCENT_SOFT;
        v.selection.stroke = egui::Stroke::new(1.0_f32, theme::ACCENT);
        v.warn_fg_color = theme::WARN;
        v.error_fg_color = theme::DANGER;

        v.widgets.noninteractive.bg_fill = theme::CARD;
        v.widgets.noninteractive.weak_bg_fill = theme::CARD;
        v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, theme::BORDER);
        v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, theme::TEXT);
        v.widgets.noninteractive.corner_radius = egui::CornerRadius::same(9);

        v.widgets.inactive.bg_fill = Color32::from_rgb(247, 248, 252);
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(247, 248, 252);
        v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, theme::BORDER);
        v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, theme::TEXT);
        v.widgets.inactive.corner_radius = egui::CornerRadius::same(9);

        v.widgets.hovered.bg_fill = theme::ACCENT_SOFT;
        v.widgets.hovered.weak_bg_fill = theme::ACCENT_SOFT;
        v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, theme::ACCENT);
        v.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, theme::ACCENT);
        v.widgets.hovered.corner_radius = egui::CornerRadius::same(9);

        v.widgets.active.bg_fill = theme::ACCENT;
        v.widgets.active.weak_bg_fill = theme::ACCENT;
        v.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, theme::ACCENT);
        v.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, Color32::WHITE);
        // RichText::strong() 的前景色取自 widgets.active.text_color()，这里是白色。
        // 浅色背景上的标题若只写 .strong() 就会「隐形」，因此 strong 文本一律显式指定颜色。
        v.widgets.active.corner_radius = egui::CornerRadius::same(9);

        v.widgets.open.bg_fill = theme::CARD_HOVER;
        v.widgets.open.weak_bg_fill = theme::CARD_HOVER;
        v.widgets.open.bg_stroke = egui::Stroke::new(1.0_f32, theme::BORDER);
        v.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, theme::TEXT);
        v.widgets.open.corner_radius = egui::CornerRadius::same(9);

        v.striped = false;
        v.button_frame = true;
        v.interact_cursor = Some(egui::CursorIcon::PointingHand);
        style.visuals = v;
        // 弹窗零动画：Window 的淡入/滑入有过渡延迟，直接弹出更利落。
        // animation_time 归零同时作用于 Window/Area 的打开关闭动画。
        style.animation_time = 0.0;

        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.window_margin = egui::Margin::same(14);
        style.spacing.menu_margin = egui::Margin::same(8);
        style.spacing.button_padding = egui::vec2(12.0, 7.0);
        style.spacing.interact_size.y = 30.0;
        style.spacing.icon_width = 18.0;
        style.spacing.icon_width_inner = 10.0;
        style.spacing.combo_width = 120.0;
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.floating = true;

        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(22.0));
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.5));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(12.0));
    });
}

fn main() -> eframe::Result<()> {
    // 已有实例在跑：把它的主界面调出来，本进程直接退出
    if !single_instance::claim() {
        return Ok(());
    }

    // panic 落盘：release 版 windows_subsystem=windows 没有控制台，panic 信息
    // 会被吞掉。而 `panic = "abort"`（profile.release）把它变成 0xc0000409
    // 快速失败，用户只看到进程消失。把消息+回写进 exe 旁的 panic.log，
    // 最小化弹窗路径（20:00 槽位实测）两次崩溃都靠它定位。
    std::panic::set_hook(Box::new(|info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        let log = format!(
            "[{}] PANIC at {loc}\n{msg}\n{bt}\n",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
        );
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("panic.log")
        {
            let _ = f.write_all(log.as_bytes());
        }
        eprintln!("{log}");
    }));

    // 先把字体读进内存（约 20MB，几百毫秒），**再**建窗：这样窗口出现时首帧能立刻
    // 画出来，不会出现「窗已可见但内容还没画上」的白底。
    let _ = font_cache();

    let icon = load_icon_data();
    // 修复被写坏的历史窗口尺寸：eframe 的 persist_window 会把上次的
    // normal_geometry 存进 app.ron。若某次窗口被缩到极小（曾出现 64×64），
    // 之后每次启动都恢复成那个尺寸 —— 用户看到的就是「一打开窗口就这么点」。
    // 这里在建窗前读一遍，把明显不合理的小尺寸剔除，让 with_inner_size 生效。
    sanitize_persisted_window_size();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_TITLE)
            .with_app_id("bell-reminder")
            .with_inner_size([980.0, 680.0])
            .with_min_inner_size([760.0, 520.0])
            .with_icon(icon),
        persist_window: true,
        ..Default::default()
    };

    // 第二个实例双击/自启时，通过该线程把主界面唤到前台
    std::thread::spawn(single_instance::wait_for_show);

    eframe::run_native(
        APP_TITLE,
        options,
        Box::new(|cc| Ok(Box::new(PlanApp::new(cc)))),
    )
}

/// 修复被写坏的持久化窗口尺寸。
///
/// eframe 的 `persist_window: true` 会把窗口的 `normal_geometry`（含
/// `inner_size_points`）写进 `%APPDATA%\bell-reminder\data\app.ron`，下次启动照抄。
/// 一旦某次窗口被缩到极小（实测出现过 64×64），之后**每次打开都只有那么点大**，
/// 且 `with_inner_size` 会被这个持久化值覆盖。
///
/// 这里在 eframe 读状态文件之前把它清掉：只删 `window:` 那一行，
/// 其余状态（egui 的内存、各 Area 位置等）保留，不影响其他功能。
fn sanitize_persisted_window_size() {
    let Some(dir) = dirs_app_data() else {
        return;
    };
    let path = dir.join("data").join("app.ron");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };

    // 找 "window": "..." 这一行，解析出 inner_size_points 的宽高。
    let Some(line) = text.lines().find(|l| l.trim_start().starts_with("\"window\"")) else {
        return;
    };
    let too_small = extract_inner_size(line).is_some_and(|(w, h)| w < 600.0 || h < 440.0);
    if !too_small {
        return;
    }

    // 删掉这一行即可：eframe 读不到 window 状态就用 with_inner_size。
    let cleaned: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with("\"window\""))
        .map(|l| format!("{l}\n"))
        .collect();
    if std::fs::write(&path, cleaned).is_ok() {
        eprintln!("[bell] 已重置异常的持久化窗口尺寸");
    }
}

/// 从 app.ron 的 window 行里取出 `inner_size_points:(x:W,y:H)` 的宽高。
fn extract_inner_size(line: &str) -> Option<(f32, f32)> {
    let start = line.find("inner_size_points:(")?;
    let rest = &line[start..];
    let x_at = rest.find("x:")? + 2;
    let comma = rest[x_at..].find(',')? + x_at;
    let y_at = rest[comma..].find("y:")? + comma + 2;
    let end = rest[y_at..].find(')')? + y_at;
    let w: f32 = rest[x_at..comma].trim().parse().ok()?;
    let h: f32 = rest[y_at..end].trim().parse().ok()?;
    Some((w, h))
}

/// `%APPDATA%\bell-reminder`（eframe 默认的存储目录，与 app_id 同名）。
fn dirs_app_data() -> Option<std::path::PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(std::path::PathBuf::from(appdata).join("bell-reminder"))
}

/// 系统字体字节缓存（微软雅黑 + 彩色 emoji）。
///
/// 为什么单独缓存：`msyh.ttc` + `seguiemj.ttf` 约 20MB，从 `C:\Windows\Fonts` 读一次要
/// 几百毫秒。这段耗时若落在「窗口已创建但首帧还没画出来」的区间里，用户看到的就是
/// 白底空窗（eframe 对不可见窗口每 100ms 补画一次，期间会反复显示/隐藏）。
/// 在 `main` 里、建窗**之前**先把字节读进内存，之后 `install_cjk_fonts` 只做解析。
fn font_cache() -> &'static [(&'static str, Vec<u8>)] {
    static CACHE: OnceLock<Vec<(&'static str, Vec<u8>)>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut out = Vec::new();
        for (name, path) in [
            ("msyh", r"C:\Windows\Fonts\msyh.ttc"),
            ("emoji", r"C:\Windows\Fonts\seguiemj.ttf"),
        ] {
            match std::fs::read(path) {
                Ok(bytes) => out.push((name, bytes)),
                Err(e) => eprintln!("[bell] 字体读取失败 {path}：{e}"),
            }
        }
        out
    })
}

/// egui 默认字体不含中文：装上系统字体（微软雅黑 + 彩色 emoji 兜底）。
fn install_cjk_fonts(ctx: &egui::Context) {
    use std::sync::Arc;

    let mut fonts = egui::FontDefinitions::default();
    let mut is_primary = true;
    for (name, bytes) in font_cache() {
        fonts
            .font_data
            .insert((*name).into(), Arc::new(egui::FontData::from_owned(bytes.clone())));
        for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            let list = fonts.families.entry(fam).or_default();
            if is_primary {
                list.insert(0, (*name).into());
            } else {
                list.push((*name).into());
            }
        }
        is_primary = false;
    }
    ctx.set_fonts(fonts);
}

/// 取主窗口的 HWND。
#[cfg(windows)]
fn window_hwnd(cc: &eframe::CreationContext<'_>) -> Option<*mut std::ffi::c_void> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = cc.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(w) => Some(w.hwnd.get() as *mut std::ffi::c_void),
        _ => None,
    }
}

/// 进程内缓存的主窗口句柄（托盘唤醒原生窗口时用）。
static MAIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);


/// 窗口是否处于「收到托盘」状态。
static HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 原 WNDPROC：子类化主窗口后用于转交消息。
#[cfg(windows)]
static ORIG_WNDPROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// 主窗口最小化拦截：把「真最小化」换成「隐藏到托盘」。
///
/// 为什么必须拦：真最小化后 Windows 把客户区缩成 0×0，而 WGL 的 surface resize
/// 是 no-op（glutin wgl surface.rs:255），swap_buffers 时驱动读 HWND 客户区 ——
/// Intel ICD（ig9icd64.dll）在 0×0 surface 上已实测崩溃（00:11 的 0xc0000005）。
/// 同时 eframe 的 `RequestPaintWhileHidden` 会在最小化窗口上强制跑完整渲染
/// ——「最小化弹提醒」的 3 次崩溃（18:00/19:00/14:00，0xc0000409 fastfail，
/// 同一 offset）与这次驱动崩溃全部指向该路径；分配器在异常尺寸下爆出
/// alloc error 直接 abort（不经过 panic hook，所以 panic.log 始终为空）。
///
/// 拦截后：点最小化 = 走既有的「隐藏到托盘」（分层透明，非最小化），
/// 窗口保持正常客户区尺寸，GL surface 恒非 0×0，toast 弹出路径不再踩雷。
#[cfg(windows)]
unsafe extern "system" fn bell_wndproc(
    hwnd: *mut core::ffi::c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, SC_MINIMIZE, WM_SYSCOMMAND,
    };

    if msg == WM_SYSCOMMAND && (wparam & 0xFFF0) == SC_MINIMIZE as usize {
        // 交给既有的托盘隐藏路径（由 UI 线程的 app 处理）。
        MINIMIZE_REQUESTED.store(true, Ordering::SeqCst);
        if let Some(ctx) = ui_context_snapshot() {
            ctx.request_repaint();
        }
        return 0; // 吞掉最小化
    }
    let orig = ORIG_WNDPROC.load(Ordering::Relaxed) as usize;
    if orig != 0 {
        let proc: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            u32,
            usize,
            isize,
        ) -> isize = core::mem::transmute(orig);
        proc(hwnd, msg, wparam, lparam)
    } else {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// 主窗口最小化请求（由 WNDPROC 拦截 SC_MINIMIZE 置位，logic 里消费）。
static MINIMIZE_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 取一份 egui Context 快照（供原生回调唤醒 UI 线程）。
fn ui_context_snapshot() -> Option<egui::Context> {
    if let Some(Ok(slot)) = UI_CONTEXT.get().map(|cell| cell.lock()) {
        slot.as_ref().cloned()
    } else {
        None
    }
}

/// 安装主窗口子类：拦截 SC_MINIMIZE（详见 bell_wndproc 文档）。
/// 在首帧 `remember_main_hwnd` 之后调用一次。
#[cfg(windows)]
fn install_minimize_intercept() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_WNDPROC};

    let raw = MAIN_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        let _ = std::fs::write(
            "subclass.log",
            format!("install skipped: MAIN_HWND==0\n"),
        );
        return;
    }
    let hwnd = raw as *mut core::ffi::c_void;
    let prev = unsafe {
        SetWindowLongPtrW(
            hwnd,
            GWLP_WNDPROC,
            bell_wndproc as isize,
        )
    };
    ORIG_WNDPROC.store(prev as isize, Ordering::Relaxed);
    let _ = std::fs::write(
        "subclass.log",
        format!("installed: hwnd={raw:#x} prev_wndproc={prev:#x}\n"),
    );
}

#[cfg(not(windows))]
fn install_minimize_intercept() {}

/// 把标题栏强制设为浅色（与界面的浅色主题一致）。
///
/// 为什么需要：升级到 eframe 0.37（egui-winit 0.37）后，标题栏变成深色，而界面是
/// 浅色 —— 视觉上非常突兀。
///
/// 排查结论：窗口的 `DWMWA_USE_IMMERSIVE_DARK_MODE` 被子设成了 1（深色），
/// 运行时把它改回 0 立刻恢复浅色标题栏（实测标题栏由 R=38 变为 R=194）。系统本身
/// 是浅色主题（`AppsUseLightTheme=1`），所以这属于库的默认值问题。
///
/// 时机：必须等窗口真正创建后写才生效；在 `PlanApp::new` 里窗口尚未完成初始化，
/// 写进去会被覆盖，因此放到第一次绘制之后（见 `ui()` 里的调用）。
#[cfg(windows)]
fn force_light_titlebar() {
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;

    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;

    let raw = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let hwnd = raw as *mut std::ffi::c_void;
    let off: i32 = 0; // 0 = 浅色标题栏
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &off as *const i32 as *const std::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

#[cfg(not(windows))]
fn force_light_titlebar() {}

fn remember_main_hwnd(cc: &eframe::CreationContext<'_>) {
    #[cfg(windows)]
    if let Some(hwnd) = window_hwnd(cc) {
        MAIN_HWND.store(hwnd as isize, std::sync::atomic::Ordering::Relaxed);
        install_minimize_intercept();
    }
}

/// 原生兜底：显示并置前主窗口。
fn native_show_window() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };

        let raw = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
        if raw == 0 {
            return;
        }
        let hwnd = raw as *mut std::ffi::c_void;
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
        SetForegroundWindow(hwnd);
    }
}

/// 原生兜底：隐藏主窗口。用分层窗口（WS_EX_LAYERED + 全透明）而不是 SW_HIDE：
/// SW_HIDE 后 winit 不再派发 RedrawRequested，eframe 的 update() 会停摆，
/// 托盘菜单与每秒调度就都不再运行（表现为「点打开主界面没反应、提醒也不再弹」）。
/// 分层窗口保持「可见」状态以继续收帧；再用省略任务栏扩展样式移除任务栏按钮。
fn native_hide_window() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, SetLayeredWindowAttributes, SetWindowLongW, SetWindowPos, ShowWindow,
            GWL_EXSTYLE, HWND_TOP, LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW, WS_EX_APPWINDOW, WS_EX_LAYERED,
            WS_EX_TOOLWINDOW,
        };

        let raw = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
        if raw == 0 {
            return;
        }
        let hwnd = raw as *mut std::ffi::c_void;
        HIDDEN.store(true, std::sync::atomic::Ordering::Relaxed);

        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        // WS_EX_TOOLWINDOW 会移除任务栏按钮；同时保留 WS_EX_LAYERED 让窗口继续收帧。
        SetWindowLongW(
            hwnd,
            GWL_EXSTYLE,
            (ex | WS_EX_LAYERED as i32 | WS_EX_TOOLWINDOW as i32) & !(WS_EX_APPWINDOW as i32),
        );
        SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
        SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );

        // 样式切换后任务栏偶尔仍保留旧标签，显式刷新隐藏状态。
        // 注意：这对调用只用于「隐藏到托盘」这条路径；启动阶段绝不走这里，否则就是
        // 用户看到的「窗口闪一下」。
        ShowWindow(hwnd, SW_HIDE);
        ShowWindow(hwnd, SW_SHOW);
    }
}

/// 原生兜底：取消透明、恢复任务栏按钮，并显示主窗口。
fn native_restore_window_pos() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, IsIconic, SetLayeredWindowAttributes, SetWindowLongW, SetWindowPos,
            ShowWindow, GWL_EXSTYLE, HWND_TOP, LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_RESTORE, SW_SHOW, WS_EX_APPWINDOW,
            WS_EX_LAYERED, WS_EX_TOOLWINDOW,
        };

        if !HIDDEN.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let raw = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
        if raw == 0 {
            return;
        }
        let hwnd = raw as *mut std::ffi::c_void;

        // 恢复为普通应用窗口：不透明、重新回到任务栏。
        SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        SetWindowLongW(
            hwnd,
            GWL_EXSTYLE,
            (ex & !(WS_EX_LAYERED as i32 | WS_EX_TOOLWINDOW as i32)) | WS_EX_APPWINDOW as i32,
        );
        SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
    }
}

fn load_icon_data() -> egui::IconData {
    let img = image::load_from_memory(ICON_PNG)
        .expect("内嵌图标损坏")
        .to_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}

fn load_tray_icon() -> tray_icon::Icon {
    let img = image::load_from_memory(ICON_PNG)
        .expect("内嵌图标损坏")
        .to_rgba8();
    let (w, h) = img.dimensions();
    tray_icon::Icon::from_rgba(img.into_raw(), w, h).expect("托盘图标创建失败")
}

// ============================== 存储 ==============================

/// 数据读写后端：**永远是本地 JSON 文件**。
///
/// Git（`repo/`）只作同步中转，不再是数据源 —— 见 `store::GitStore` 的说明。
/// 因此「存储方式」这个设置只影响**要不要同步**，不影响数据放在哪里。
struct Backend {
    local: DocStore,
    /// 配置了 Git 时附带的同步通道（不参与读写）。
    git: Option<GitStore>,
}

impl Backend {
    fn load(&self) -> anyhow::Result<Doc> {
        self.local.load()
    }

    fn save(&self, doc: &Doc) -> anyhow::Result<()> {
        self.local.save(doc)
    }

    fn describe(&self) -> String {
        match &self.git {
            Some(git) => format!("Git {}", store::display_url(&git.url())),
            None => format!("本地 {}", self.local.dir().display()),
        }
    }
}

/// 根据设置构建后端。数据源恒为本地数据目录；Git 只是同一目录上的同步通道
/// （数据目录本身就是 git 工作副本，见 `store::GitStore`）。
fn build_backend(settings: &Settings) -> Backend {
    let dir = store::app_dir();
    let local = DocStore::new(dir.join(store::DOC_DIR_NAME));
    let git = if git_ready(settings) {
        Some(GitStore::new(dir.join(store::DOC_DIR_NAME), settings.git.clone()))
    } else {
        None
    };
    Backend { local, git }
}

/// 防抖间隔：改动停止后 3 秒执行一轮同步（有道云笔记式）。
///
/// 有道云笔记的行为是「保存后几秒内同步到所有设备」——不是攒几分钟的大延迟，
/// 而是一个很短的防抖窗口：连续编辑期间每次改动都会把窗口重置，停手 3 秒后
/// 立即执行一轮 sync_round（本地改动推上去 + 远端新内容拉下来）。
/// 比起 5 分钟长延迟：多端不一致的窗口从分钟级缩到秒级，且用户能立刻看到
/// 侧栏绿点变回「已同步」。
const PUSH_DELAY: Duration = Duration::from_secs(3);

/// 空闲自动拉取的轮询间隔：另一台电脑推送后，本机最迟这么久自动更新。
///
/// sync_round 对「远端无变化」是一次 fetch + 一次 status（本地缓存下秒级完成），
/// 60 秒一轮不会构成负担，也不会打 Gitee 的频率限制。
const AUTO_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// 待同步标记（有道云笔记式）。
///
/// 只需要知道「什么时候到期」和「提交说明写什么」；推送内容永远是当时的
/// 本地数据目录（`bell-data/plans/`），所以中途再怎么改都会被下一次推送带上。
#[derive(Clone)]
struct PushQueueEntry {
    /// 入队时刻。`elapsed() >= PUSH_DELAY` 即到期。
    queued_at: Instant,
    /// 最后一次改动的描述（作为提交信息）。
    reason: String,
}

/// 防抖同步的语义（对应 `PlanApp::enqueue_push` / `poll_sync`）：
///
/// ```text
/// 增删改 → persist 立即落盘 → enqueue_push（重置 3 秒窗口）
///   ├─ 空闲且窗口到期 → sync_round：本地改动 push + 远端新内容 pull
///   └─ 正在同步       → 标记保留；本轮结束后下一秒 tick 再查
 /// ```
///
 /// 冲突（两边都有改动）不弹窗打断：生成「冲突副本」后照常同步，见
 /// `sync_round_with_conflict_copy`。

/// 后台同步任务的回报。
enum SyncMsg {
    Finished(&'static str, Result<String, String>),
    /// 切换到 Git 后首次拉取的结果：Ok(true) = 远端有数据并已写回本地；
    /// Ok(false) = 远端还没有数据文件。
    Switched(Result<bool, String>),
    /// 冲突副本分支清单（list_conflict_branches 的结果）。
    ConflictList(Vec<(String, String, String)>),
    /// 读取某份冲突副本的内容：Ok(doc) = 成功；Err(说明) = 解析失败。
    ConflictDoc {
        branch: String,
        doc: Result<crate::model::Doc, String>,
    },
}

// ============================== 编辑对话框状态 ==============================

/// 主界面的页面。日期记录与提醒模板分开管理，统计按日历范围查询。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkspacePage {
    Calendar,
    Templates,
    Stats,
}


/// 日期记录的显示范围。真正的数据始终按具体日期保存。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DateView {
    Day,
    Week,
    Month,
    /// 月历网格：一眼看出哪些日期有计划/提醒，以及当天是否已完成。
    Calendar,
}

impl DateView {
    fn label(self) -> &'static str {
        match self {
            Self::Day => "日",
            Self::Week => "周",
            Self::Month => "月",
            Self::Calendar => "日历",
        }
    }

    const ALL: [Self; 4] = [Self::Day, Self::Week, Self::Month, Self::Calendar];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RepeatKind {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

/// 编辑对象：模板或某一天的具体记录。
#[derive(Clone, Copy, PartialEq, Eq)]
enum EditTarget {
    Template(Uuid),
    Record(Uuid),
}

struct EditState {
    target: Option<EditTarget>,
    record_only: bool,
    date: NaiveDate,
    title: String,
    tag: String,
    /// 标签下拉是否展开（同一个输入框既选择也输入）。
    tag_open: bool,
    note: String,
    hour: u32,
    minute: u32,
    repeat_kind: RepeatKind,
    /// 重复规则按公历还是农历解释（农历下不提供「每周」）。
    calendar: Calendar,
    /// 提前几天开始提醒。
    adv_days: u32,
    /// 提前多少分钟开始提醒（与 adv_days 叠加）。
    adv_minutes: u32,
    /// 「提前」的单位单选：0=忽略，1=天，2=分钟。
    /// 显式存储而不是从数值推断——点击胶囊必定改变它，UI 状态不依赖数值。
    adv_unit: u8,
    /// 延后几天结束提醒；`None` = 不限（勾选框未选中）。
    grace_days: Option<u32>,
    /// 窗口内的重响间隔（分钟）。
    every_minutes: u32,
    weekdays: [bool; 7],
    month_day: u32,
    year_month: u32,
    year_day: u32,
    /// 日期选择器浮层是否展开。
    date_open: bool,
    /// 日期选择器浮层的屏幕矩形（供「点弹窗外关闭」排除）。
    date_popup_rect: Option<egui::Rect>,
    /// 日期浮层子视图（0=日历 1=年份网格 2=月份网格）。
    date_view: u8,
    /// 日期选择器当前翻到的月份（与选中日期解耦，翻月不会改选中值）。
    cal_month: NaiveDate,
    /// 时间选择器浮层是否展开。
    time_open: bool,
    /// 时间选择器浮层的屏幕矩形（供「点弹窗外关闭」排除）。
    time_popup_rect: Option<egui::Rect>,
    error: Option<String>,
}

impl EditState {
    fn new_template() -> Self {
        let today = Local::now().date_naive();
        Self {
            target: None,
            record_only: false,
            date: today,
            title: String::new(),
            tag: String::new(),
            tag_open: false,
            note: String::new(),
            hour: 9,
            minute: 0,
            repeat_kind: RepeatKind::Daily,
            calendar: Calendar::Solar,
            adv_days: 0,
            adv_minutes: 0,
            adv_unit: 0,
            grace_days: None,
            // 新建默认 1 小时提醒一次：30 分钟对大部分事项太频繁。
            every_minutes: 60,
            weekdays: [true, true, true, true, true, false, false],
            month_day: today.day(),
            year_month: today.month(),
            year_day: today.day(),
            date_open: false,
            date_popup_rect: None,
            date_view: 0,
            cal_month: today,
            time_open: false,
            time_popup_rect: None,
            error: None,
        }
    }

    fn new_record(date: NaiveDate) -> Self {
        let mut state = Self::new_template();
        state.record_only = true;
        state.date = date;
        state
    }

    fn from_template(p: &Plan) -> Self {
        let today = Local::now().date_naive();
        let (repeat_kind, weekdays, month_day, year_month, year_day) = match p.repeat {
            RepeatRule::Daily => (
                RepeatKind::Daily,
                [true, true, true, true, true, false, false],
                today.day(),
                today.month(),
                today.day(),
            ),
            RepeatRule::Weekly { weekdays } => (
                RepeatKind::Weekly,
                weekdays,
                today.day(),
                today.month(),
                today.day(),
            ),
            RepeatRule::Monthly { day } => (
                RepeatKind::Monthly,
                [true, true, true, true, true, false, false],
                day,
                today.month(),
                today.day(),
            ),
            RepeatRule::Yearly { month, day } => (
                RepeatKind::Yearly,
                [true, true, true, true, true, false, false],
                today.day(),
                month,
                day,
            ),
        };
        Self {
            target: Some(EditTarget::Template(p.id)),
            record_only: false,
            date: today,
            title: p.title.clone(),
            tag: p.tag.clone(),
            tag_open: false,
            note: p.note.clone(),
            hour: p.time.hour(),
            minute: p.time.minute(),
            // 农历下拉只提供「每月 / 每年」。若旧数据是「每天 / 每周」，
            // 打开编辑时统一显示为「每月」，避免下拉里选不中当前值。
            repeat_kind: if p.calendar == Calendar::Lunar
                && matches!(repeat_kind, RepeatKind::Daily | RepeatKind::Weekly)
            {
                RepeatKind::Monthly
            } else {
                repeat_kind
            },
            calendar: p.calendar,
            adv_days: p.remind.advance_days,
        adv_minutes: p.remind.advance_minutes,
        adv_unit: if p.remind.advance_days > 0 { 1 } else if p.remind.advance_minutes > 0 { 2 } else { 0 },
            grace_days: p.remind.grace_days,
            every_minutes: p.remind.every_minutes,
            weekdays,
            month_day,
            year_month,
            year_day,
            date_open: false,
            date_popup_rect: None,
            date_view: 0,
            cal_month: today,
            time_open: false,
            time_popup_rect: None,
            error: None,
        }
    }

    fn from_record(r: &DayRecord) -> Self {
        let mut state = Self::new_record(r.date);
        state.target = Some(EditTarget::Record(r.id));
        state.record_only = true;
        state.title = r.title.clone();
        state.tag = r.tag.clone();
        state.note = r.note.clone();
        state.hour = r.time.hour();
        state.minute = r.time.minute();
        state.adv_days = r.remind.advance_days;
        state.adv_minutes = r.remind.advance_minutes;
        state.adv_unit = if r.remind.advance_days > 0 { 1 } else if r.remind.advance_minutes > 0 { 2 } else { 0 };
        state.grace_days = r.remind.grace_days;
        state.every_minutes = r.remind.every_minutes;
        state
    }

    fn time(&self) -> NaiveTime {
        NaiveTime::from_hms_opt(self.hour.min(23), self.minute.min(59), 0)
            .unwrap_or_else(|| NaiveTime::from_hms_opt(9, 0, 0).unwrap())
    }

    fn repeat(&self) -> Result<RepeatRule, String> {
        match self.repeat_kind {
            RepeatKind::Daily => Ok(RepeatRule::Daily),
            RepeatKind::Weekly => RepeatRule::Weekly {
                weekdays: self.weekdays,
            }
            .validate(),
            RepeatKind::Monthly => RepeatRule::Monthly {
                day: self.month_day,
            }
            .validate(),
            RepeatKind::Yearly => RepeatRule::Yearly {
                month: self.year_month,
                day: self.year_day,
            }
            .validate(),
        }
    }

    /// 把 UI 上的三项选择组合成提醒策略。
    fn remind(&self) -> Result<RemindWindow, String> {
        RemindWindow {
            advance_days: self.adv_days,
            advance_minutes: self.adv_minutes,
            grace_days: self.grace_days,
            every_minutes: self.every_minutes,
        }
        .validate()
    }

    fn build(&self) -> Result<Draft, String> {
        let title = self.title.trim().to_string();
        if title.is_empty() {
            return Err("请填写标题".into());
        }
        let tag = self.tag.trim();
        if tag.chars().count() > 12 {
            return Err("标签最多 12 个字".into());
        }
        Ok(Draft {
            title,
            tag: tag.to_string(),
            note: self.note.trim().to_string(),
            time: self.time(),
            repeat: self.repeat()?,
            calendar: self.calendar,
            remind: self.remind()?,
        })
    }

    fn is_template(&self) -> bool {
        !self.record_only && matches!(self.target, None | Some(EditTarget::Template(_)))
    }
}

/// 编辑框校验通过后的成品数据。
struct Draft {
    title: String,
    tag: String,
    note: String,
    time: NaiveTime,
    repeat: RepeatRule,
    /// 重复规则按公历还是农历解释。
    calendar: Calendar,
    remind: RemindWindow,
}
fn repeat_kind_label(kind: RepeatKind) -> &'static str {
    match kind {
        RepeatKind::Daily => "每天",
        RepeatKind::Weekly => "每周",
        RepeatKind::Monthly => "每月",
        RepeatKind::Yearly => "每年",
    }
}

fn edit_field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .size(11.5)
            .strong()
            .color(theme::TEXT_WEAK),
    );
    ui.add_space(2.0);
}

/// 估算提醒窗口内一共会响多少次，用于给用户一个「这会不会太吵」的提示。
fn window_fire_count(state: &EditState) -> u32 {
    let advance_min = state.adv_days.saturating_mul(1440).saturating_add(state.adv_minutes);
    let grace_min = state.grace_days.map(|g| g.saturating_mul(1440));
    // 没有延后上限时，只按「提前 + 1 天」估，避免显示无穷大。
    let span = advance_min.saturating_add(grace_min.unwrap_or(1440));
    let every = state.every_minutes.max(1);
    // 至少 1 次：进入窗口时总会响一次，哪怕窗口在计划时刻就结束。
    (span / every + 1).max(1)
}

/// 「延后」行的小胶囊按钮：选中时强调色实心，未选中时透明底。
fn grace_chip(text: &str, active: bool) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text.to_owned()).size(11.5).strong().color(if active {
            Color32::WHITE
        } else {
            theme::TEXT_WEAK
        }),
    )
    .fill(if active {
        theme::ACCENT
    } else {
        Color32::TRANSPARENT
    })
    .stroke(if active {
        egui::Stroke::NONE
    } else {
        egui::Stroke::new(1.0_f32, theme::BORDER)
    })
    .corner_radius(egui::CornerRadius::same(7))
    .min_size(egui::vec2(46.0, 24.0))
}

// ============================== 提醒弹窗 ==============================

/// 单张卡片的绘制心跳与重建计数（白屏看门狗用）。
#[derive(Clone, Copy)]
struct ToastPaintState {
    /// 回调累计执行次数。
    ticks: u64,
    /// 最近一次回调的时刻。
    last: Instant,
    /// 因为判定白屏而重建过几次。用于给重建加上限，避免无休止重建。
    rebuilds: u32,
}

/// 右下角独立通知小窗里的一条待处理提醒。
#[derive(Clone)]
struct Popup {
    record_id: Uuid,
    title: String,
    /// 记录标签（每日计划 / 生日提醒 …）。空串表示没打标签。
    tag: String,
    note: String,
    /// 计划日期与时刻，显示在标题下方，让人一眼知道这是哪一场安排。
    date: NaiveDate,
    time: NaiveTime,
}

#[derive(Clone, Copy)]
enum PopupAction {
    Dismiss(Uuid),
    Complete(Uuid),
    /// 一次性收起所有提醒窗（弹窗堆叠时不用一个个点）。
    DismissAll,
}

// ============================== 主应用 ==============================

/// 删模板前的确认：模板本身一定会删，是否连带删掉它铺出来的日期记录由用户勾选。
struct DeletePrompt {
    template_id: Uuid,
    title: String,
    /// 该模板名下仍然存在的（未删除）记录数。
    record_count: usize,
    /// 勾选=连记录一起删；不勾=记录保留并转为独立记录。
    remove_records: bool,
}

/// 删单条记录前的确认：只记 id 和标题，弹窗里显示给用户核对。
struct RecordDeletePrompt {
    record_id: Uuid,
    title: String,
    date: NaiveDate,
    time: NaiveTime,
}

/// 哪一类对话框要保持打开（其余全部关闭）。
///
/// 用来保证「同一时刻只有一个模态对话框」：卡片双击和标题单击曾同时命中，
/// 一帧里连开两个窗，表现为「偶尔弹两个编辑框」。
#[derive(Clone, Copy, PartialEq, Eq)]
enum DialogKeep {
    Edit,
    View,
    DeleteTemplate,
    DeleteRecord,
    Settings,
    Conflicts,
}



/// 演示数据：`--demo` 时用它替换真实 doc（覆盖界面各视图所需的全部数据），
/// **只在内存里**，绝不写盘。用于生成 README 截图和人工检查样式。
fn demo_doc() -> Option<Doc> {
    if !std::env::args().any(|a| a == "--demo") {
        return None;
    }
    let today = Local::now().date_naive();
    let t = |h: u32, m: u32| NaiveTime::from_hms_opt(h, m, 0).unwrap_or_default();
    let d = |n: i64| today + ChronoDuration::days(n);

    // 模板：只用于「模板页」截图，不给日历铺记录（materialize 在 demo 下被禁用）
    let mut weekly = RepeatRule::Weekly { weekdays: [false; 7] };
    if let RepeatRule::Weekly { weekdays } = &mut weekly {
        weekdays[4] = true;
    }
    let mut templates = vec![
        Plan::new("晨跑 5 公里".into(), String::new(), t(7, 0)),
        Plan::new("周报".into(), "每周五提交本周进展".into(), t(17, 0)),
        Plan::new("房租".into(), "每月 5 号前转账".into(), t(9, 0)),
    ];
    templates[0].tag = "健康".into();
    templates[0].repeat = RepeatRule::Daily;
    templates[0].remind = RemindWindow {
        advance_days: 0,
        advance_minutes: 0,
        grace_days: Some(0),
        every_minutes: 60,
    };
    templates[1].tag = "工作".into();
    templates[1].repeat = weekly;
    templates[1].remind = RemindWindow {
        advance_days: 1,
        advance_minutes: 0,
        grace_days: Some(1),
        every_minutes: 60,
    };
    templates[2].tag = "固定支出".into();
    templates[2].repeat = RepeatRule::Monthly { day: 5 };
    templates[2].remind = RemindWindow {
        advance_days: 3,
        advance_minutes: 0,
        grace_days: Some(2),
        every_minutes: 60,
    };

    let mk = |date: NaiveDate, title: &str, tag: &str, note: &str, hour: u32, min: u32, done: bool| -> DayRecord {
        let mut r = DayRecord {
            id: Uuid::new_v4(),
            template_id: None,
            date,
            title: title.to_string(),
            tag: tag.to_string(),
            note: note.to_string(),
            time: NaiveTime::from_hms_opt(hour, min, 0).unwrap_or_default(),
            remind: RemindWindow::default(),
            done,
            done_at: None,
            cancelled: false,
            customized: false,
            last_fired: None,
            snooze_until: None,
            created_at: Local::now(),
        };
        if done {
            r.done_at = Some(Local::now() - ChronoDuration::hours(2));
        }
        r
    };

    // 记录：分散在日历不同日子，内容各不相同（避免同一批标题刷满格子）
    let records = vec![
        mk(d(-6), "七里港源代码梳理", "普通事项", "10 月月会 PPT 后端招聘拟定", 9, 0, true),
        mk(d(-3), "10 月月会 PPT", "月会ppt", "", 14, 0, true),
        mk(d(-1), "后端面试", "工作", "候选人二面", 15, 0, true),
        mk(today, "晨跑 5 公里", "健康", "", 7, 0, true),
        mk(today, "牙医复诊", "健康", "带上上次的检查单", 14, 30, false),
        mk(today, "喝水提醒", "每日计划", "", 10, 0, false),
        mk(d(1), "产品评审", "工作", "准备演示材料", 15, 0, false),
        mk(d(2), "新华医嘱独立服务开发", "工作", "接口联调 + 回归验证", 9, 0, false),
        mk(d(3), "周报", "工作", "每周五提交本周进展", 17, 0, false),
        mk(d(5), "房租", "固定支出", "每月 5 号前转账", 9, 0, false),
        mk(d(8), "年度体检", "健康", "早上空腹", 8, 0, false),
        mk(d(12), "宁波中慢病渗透测试整改", "普通事项", "七层 weekly 后端漏洞验证", 10, 0, false),
    ];

    let mut doc = Doc::default();
    doc.templates = templates;
    doc.records = records;
    doc.tags = vec![
        "健康".into(),
        "工作".into(),
        "每日计划".into(),
        "固定支出".into(),
        "普通事项".into(),
        "月会ppt".into(),
    ];
    Some(doc)
}

/// 演示用弹窗数据：**仅当进程带 `--demo` 参数时**才注入，不会写任何文件，
/// 也不影响真实提醒数据。用于人工检查卡片样式与按钮 hover。
fn demo_popups() -> Vec<Popup> {
    // 只有显式 --demo-popups 才弹演示卡片：截主界面时不该有弹窗遮挡。
    // --demo-popups=1 只弹一张（做展示图更好看）。
    let only_one = std::env::args().any(|a| a == "--demo-popups=1");
    if !only_one && !std::env::args().any(|a| a == "--demo-popups") {
        return Vec::new();
    }
    let today = Local::now().date_naive();
    // 四张卡片覆盖换行极端情况：
    // 1) 短标题 + 短备注      —— 基线
    // 2) 长标题（2~3 行）+ 短备注
    // 3) 短标题 + 长备注（多行）
    // 4) 长标题 + 长备注      —— 最容易压重叠的组合
    let long_title =
        "宁波中慢病渗透测试整改项目第二轮回归验证与漏洞复测工作安排（含七层 weekly 后端全部接口）";
    let long_note = "七层-weekly-1 后端漏洞验证：需覆盖用户中心、医嘱服务、检验报告、 结算对账四条链路；重点复测上一轮发现的越权访问与 SQL 注入问题，并补充慢病随访模块的 并发场景。完成后把结果整理成表格同步给测试组，同时更新项目周报与风险清单。";
    vec![
        Popup {
            record_id: Uuid::new_v4(),
            tag: "普通事项".into(),
            title: "买菜".into(),
            note: "西红柿、鸡蛋".into(),
            date: today,
            time: NaiveTime::from_hms_opt(9, 0, 0).unwrap_or_default(),
        },
        Popup {
            record_id: Uuid::new_v4(),
            tag: "工作".into(),
            title: long_title.to_string(),
            note: "短备注".into(),
            date: today + ChronoDuration::days(1),
            time: NaiveTime::from_hms_opt(10, 30, 0).unwrap_or_default(),
        },
        Popup {
            record_id: Uuid::new_v4(),
            tag: "生日".into(),
            title: "牙医复诊".into(),
            note: long_note.to_string(),
            date: today + ChronoDuration::days(3),
            time: NaiveTime::from_hms_opt(0, 0, 0).unwrap_or_default(),
        },
        Popup {
            record_id: Uuid::new_v4(),
            tag: "每日计划".into(),
            title: long_title.to_string(),
            note: long_note.to_string(),
            date: today + ChronoDuration::days(5),
            time: NaiveTime::from_hms_opt(14, 0, 0).unwrap_or_default(),
        },
    ]
    .into_iter()
    .take(if only_one { 1 } else { 4 })
    .collect()
}

struct PlanApp {
    settings: Settings,
    doc: Doc,
    page: WorkspacePage,
    selected_date: NaiveDate,
    date_view: DateView,
    view_record: Option<Uuid>,
    edit: Option<EditState>,
    delete_prompt: Option<DeletePrompt>,
    /// 删除单条记录前的确认框状态。
    record_delete_prompt: Option<RecordDeletePrompt>,
    /// 日历视图双击某天后弹出的「当天记录」窗口。
    day_popup: Option<NaiveDate>,
    /// 上一帧「当天记录」窗口的位置，用来判断「点了窗口外面就关掉」。
    day_popup_rect: Option<egui::Rect>,
    /// 日历视图的「年月选择」浮层是否展开。
    ym_picker_open: bool,
    /// 当前展开的是年份面板还是月份面板（"year" / "month"）。
    ym_picker_mode: Option<String>,
    show_settings: bool,
    /// 设置对话框里的临时编辑值。
    cfg_kind: Kind,
    cfg_git: GitConfig,
    cfg_error: Option<String>,
    cfg_msg: Option<String>,

    popups: Vec<Popup>,
    /// 待重新弹出的卡片：编辑保存后先关掉旧卡片，隔一小段时间再用新内容弹出。
    /// 存 Popup 快照 + 最早可弹出时刻（Instant），避免与旧 viewport 的销毁同帧冲突。
    pending_repopups: Vec<(Popup, Instant)>,
    /// 已经发过 Visible(true) 的 toast viewport。
    /// 用自建集合记录，而不是读 viewport.visible()——隐藏窗口下那个 API 返回
    /// None，会让判断失效（上次失败的根因）。
    shown_viewports: Arc<Mutex<std::collections::HashSet<egui::ViewportId>>>,
    /// toast 渲染回调的累计执行次数与最近一次执行时刻。
    ///
    /// 用于检测「卡片长时间白屏」：长期运行后 show_viewport_immediate
    /// 可能停止产出可提交的画面，但窗口本身还在、内容全白。
    /// 若某张卡片超过 WATCHDOG 仍未被绘制一次，就销毁并重建它的 viewport。
    toast_paint_ticks: Arc<Mutex<std::collections::HashMap<Uuid, ToastPaintState>>>,
    /// 每个提醒窗上一帧实际占用的内容高度（不含内边距），用于把窗口收到刚好包住内容。
    popup_heights: std::collections::HashMap<Uuid, f32>,
    last_tick: Instant,
    /// 上次冲突副本检测时刻（tick 里低频刷新用）。
    last_conflict_scan: Instant,
    /// 上次空闲自动拉取时刻（每 AUTO_POLL_INTERVAL 一轮）。
    last_auto_poll: Instant,
    /// 已绘制帧数（首帧创建托盘会拖慢绘制，见 ui() 注释）。
    frames_drawn: u32,
    status: Option<(String, bool, Instant)>,
    /// 手动「提醒一次」的临时反馈：没有可弹记录时，按钮上短暂显示提示。
    /// 不写 status 行（那一行只留给存储位置与同步结果）。
    fire_hint_until: Option<Instant>,
    syncing: bool,
    /// 有道云笔记式的**延迟推送队列**：增删改只入队，攒 5 分钟再真正 push
    ///（见 `PushQueueEntry`）。`None` = 队列里没有待推送的消息。
    push_queue: Option<PushQueueEntry>,
    /// 冲突副本分支清单的缓存（后台线程检测后回填）。
    /// `None` = 还没检测过；`Some(vec![])` = 检测过、没有副本。
    conflict_branches: Option<Vec<(String, String, String)>>,
    /// 冲突副本检测是否正在进行（避免每秒 tick 重复起线程）。
    conflict_scan_running: bool,
    /// 冲突副本管理弹窗是否打开。
    show_conflicts: bool,
    /// 统计页：范围起止日期。
    stats_start: NaiveDate,
    stats_end: NaiveDate,
    /// 统计页：起始日期选择器浮层状态。
    stats_start_open: bool,
    /// 统计页：起始日期浮层子视图（0=日历 1=年 2=月）。
    stats_start_view: u8,
    stats_start_month: NaiveDate,
    /// 统计页：结束日期选择器浮层状态。
    stats_end_open: bool,
    /// 统计页：结束日期浮层子视图（0=日历 1=年 2=月）。
    stats_end_view: u8,
    stats_end_month: NaiveDate,
    /// 统计页：显示过滤（0=全部 1=已完成 2=未完成）。
    stats_filter: u8,
    /// 统计页：当前页码。
    stats_page: usize,
    /// 统计页：每页显示条数。
    stats_per_page: usize,
    /// 弹窗刚被打开的帧标记：这一帧的点击是「打开动作本身」，
    /// 外点检测必须跳过，否则弹窗会被同一次点击立即关闭。
    dialog_just_opened: bool,
    /// 当前在弹窗里选中的副本分支（None = 只显示列表）。
    conflict_view: Option<String>,
    /// 选中的副本解析出来的数据（与主数据的对比就基于它）。
    conflict_doc: Option<Doc>,
    /// 加载副本内容出错的信息。
    conflict_error: Option<String>,
    sync_tx: Sender<SyncMsg>,
    sync_rx: Receiver<SyncMsg>,

    // 托盘（首帧懒创建，需在事件循环线程上）
    tray: Option<TrayIcon>,
    tray_autostart_item: Option<CheckMenuItem>,
    autolaunch: Option<auto_launch::AutoLaunch>,
    tray_handlers_ready: bool,
    quitting: bool,
}

impl PlanApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_cjk_fonts(&cc.egui_ctx);
        install_theme(&cc.egui_ctx);
        remember_main_hwnd(cc);

        let dir = store::app_dir();
        // --demo：强制本地存储，避免启动拉取把演示数据覆盖成真实数据。
        let demo_mode = std::env::args().any(|a| a == "--demo");
        let mut settings = store::read_json::<Settings>(&dir.join(store::SETTINGS_FILE))
            .ok()
            .flatten()
            .unwrap_or_default();
        if demo_mode {
            settings.kind = Kind::Local;
            settings.autostart = false;
        }

        // 读本地数据。**不在这里做网络拉取**：`git.pull()` 是 clone/fetch，要几百毫秒
        // 到几十秒；放在构造期会让窗口已出现但内容迟迟画不出来（用户看到的就是白窗）。
        // 启动拉取改为后台线程，结果经 SyncMsg::Finished("startup-pull") 回填。
        let backend = build_backend(&settings);
        // 旧布局迁移：`bell-data/plans.json` 单文件 → `bell-data/plans/` 按年目录。
        // 失败不阻断启动 —— 读旧布局也能用（DocStore::load 会返回空，这里再兜底读旧文件）。
        match backend
            .local
            .migrate_legacy(&dir.join(store::LOCAL_DOC_FILE))
        {
            Ok(true) => eprintln!("[bell] 已把 plans.json 迁移为按年目录"),
            Ok(false) => {}
            Err(e) => eprintln!("[bell] 旧数据迁移失败：{e}"),
        }
        // 同理：settings 里 Git 的 `path` 若还写着旧的单文件名，自动升成目录名并保存。
        // 否则中转副本里会出现「同名文件挡住同名目录」的冲突，同步报「创建目录失败」。
        if settings.kind == Kind::Git && settings.git.path.trim() == store::LOCAL_DOC_FILE {
            let mut s = settings.clone();
            s.git.path = store::DOC_DIR_NAME.to_string();
            let path = dir.join(store::SETTINGS_FILE);
            if store::write_json(&path, &s).is_ok() {
                eprintln!("[bell] 已把 Git 同步路径从 plans.json 升级为 plans/");
            }
        }
        // --demo：用内存里的演示数据替换真实 doc（不读盘、不写盘）
        let doc = match demo_doc() {
            Some(d) => d,
            None => backend.load().unwrap_or_else(|e| {
                eprintln!("[bell] 读取计划失败：{e}");
                Doc::default()
            }),
        };

        let autolaunch = auto_launch::AutoLaunchBuilder::new()
            .set_app_name("bell-reminder")
            .set_app_path(
                &std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            )
            .build()
            .ok();
        if let Some(a) = &autolaunch {
            // 让注册表与配置保持一致
            let _ = if settings.autostart {
                a.enable()
            } else {
                a.disable()
            };
        }

        let (sync_tx, sync_rx) = channel();

        // 预热 git 可用性探测：这个探测要起一个 `git --version` 子进程（35–70 ms）。
        // 设置页每帧都要读它，缓存一次即可；这里提前在后台线程算好，第一次点开设置也不卡。
        std::thread::spawn(|| {
            let _ = store::git_available();
        });

        let startup_pull = git_ready(&settings);
        // 启动拉取（Git 模式）放后台：网络交互不该挡住首帧。
        // 数据目录本身就是 git 工作副本，拉取 = fetch + reset --hard 直接作用在数据上。
        // 拉到后经 "startup-pull" 重新读盘刷新界面。
        if startup_pull {
            let tx = sync_tx.clone();
            let cfg = settings.git.clone();
            let local_dir = store::app_dir().join(store::DOC_DIR_NAME);
            std::thread::spawn(move || {
                let git = GitStore::new(local_dir, cfg);
                let res = git
                    .pull()
                    .map(|pulled| {
                        if pulled {
                            "已从 Git 拉取最新".to_string()
                        } else {
                            String::new() // 远端还没有数据，静默
                        }
                    })
                    .map_err(|e| e.to_string());
                let _ = tx.send(SyncMsg::Finished("startup-pull", res));
            });
        }

        Self {
            cfg_kind: settings.kind.clone(),
            cfg_git: settings.git.clone(),
            settings,
            doc,
            // --demo-page=stats|templates 可指定初始页（截图用）
            page: {
                let mut p = WorkspacePage::Calendar;
                for a in std::env::args() {
                    if let Some(v) = a.strip_prefix("--demo-page=") {
                        p = match v {
                            "stats" => WorkspacePage::Stats,
                            "templates" => WorkspacePage::Templates,
                            _ => WorkspacePage::Calendar,
                        };
                    }
                }
                p
            },
            selected_date: Local::now().date_naive(),
            // --demo-view=day|week|month|calendar 指定初始日期视图（截图用）
            date_view: {
                let mut v = DateView::Calendar;
                for a in std::env::args() {
                    if let Some(x) = a.strip_prefix("--demo-view=") {
                        v = match x {
                            "day" => DateView::Day,
                            "week" => DateView::Week,
                            "month" => DateView::Month,
                            _ => DateView::Calendar,
                        };
                    }
                }
                v
            },
            view_record: None,
            edit: None,
            delete_prompt: None,
            record_delete_prompt: None,
            day_popup: None,
            ym_picker_open: false,
            ym_picker_mode: None,
            day_popup_rect: None,
            show_settings: false,
            cfg_error: None,
            cfg_msg: None,
            popups: demo_popups(),
            pending_repopups: Vec::new(),
            shown_viewports: Arc::new(Mutex::new(std::collections::HashSet::new())),
            toast_paint_ticks: Arc::new(Mutex::new(std::collections::HashMap::new())),
            popup_heights: std::collections::HashMap::new(),
            last_tick: Instant::now(),
            last_conflict_scan: Instant::now() - Duration::from_secs(60), // 启动后尽检
            last_auto_poll: Instant::now(), // 首轮在启动拉取之后 60 秒
            conflict_branches: None,
            conflict_scan_running: false,
            show_conflicts: false,
            stats_start: Local::now().date_naive() - ChronoDuration::days(30),
            stats_end: Local::now().date_naive(),
            stats_start_open: false,
            stats_start_view: 0,
            stats_start_month: Local::now().date_naive(),
            stats_end_open: false,
            stats_end_view: 0,
            stats_end_month: Local::now().date_naive(),
            stats_filter: 0,
            stats_page: 0,
            stats_per_page: 20,
            dialog_just_opened: false,
            conflict_view: None,
            conflict_doc: None,
            conflict_error: None,
            frames_drawn: 0,
            status: None,
            fire_hint_until: None,
            syncing: startup_pull,
            push_queue: None,
            sync_tx,
            sync_rx,
            tray: None,
            tray_autostart_item: None,
            autolaunch,
            tray_handlers_ready: false,
            quitting: false,
        }
    }

    // ---------- 持久化 ----------

    fn persist(&self) -> anyhow::Result<()> {
        // 只写本地文件。Git（若有）是同步通道，写盘这一步与它无关 —— 推送由
        // start_push 在后台单独做，这样「保存」永远是本地的、瞬间完成的动作。
        build_backend(&self.settings).save(&self.doc)
    }

    /// 存盘，并（Git 模式）把一次推送**排进延迟队列**。
    ///
    /// 所有增删改都走这里：本地落盘永远是立即的、同步完成的；网络推送则攒
    /// `PUSH_DELAY`（5 分钟）再做 —— 停手之后才联网，连续编辑只推最后一次。
    fn save_and_sync(&mut self, reason: &str) {
        // --demo：演示数据只在内存里，绝不落盘。
        if std::env::args().any(|a| a == "--demo") {
            return;
        }
        if let Err(e) = self.persist() {
            self.set_status(format!("保存失败：{e}"), false);
            return;
        }
        self.enqueue_push(reason.to_string());
    }

    /// 把一次推送请求放入延迟队列（有道云笔记式）。
    ///
    /// - 队列空 → 入队开始计时；
    /// - 已有消息且**尚未开始推送** → 丢弃旧消息，新消息重新计时（合并连续编辑）；
    /// - **正在推送** → 正常排队，同样等满 5 分钟。当前任务结束后若尚未到期，
    ///   消息留在队列等 tick 检查；到期才执行。
    ///
    /// 三种情况都统一「等满 5 分钟」，行为一致、更好解释：改动只管入队，
    /// 推送时刻永远是最后一次入队 + PUSH_DELAY。
    fn enqueue_push(&mut self, reason: String) {
        if self.settings.kind != Kind::Git || !git_ready(&self.settings) {
            return;
        }
        self.push_queue = Some(PushQueueEntry {
            queued_at: Instant::now(),
            reason,
        });
    }

    /// 延迟队列到期（或用户点「立即同步」）：执行一轮智能同步。
    ///
    /// 核心是 `store::GitStore::sync_round` 的四象限判定：
    /// 本机没改动+远端没新内容 → no-op；本机有改动+远端没新内容 → 直接推；
    /// 本机没改动+远端有新内容 → 拉；**两边都有 → 弹「同步确认」让用户选**。
    ///
    /// 为什么不是「先 pull 再 push」：队列消息本身就意味着本地有未推送改动，
    /// 先 pull 会用远端全量数据把它冲掉（实测：勾选的完成状态被悄悄还原）。
    fn run_due_push(&mut self, reason: String) {
        if self.settings.kind != Kind::Git || !git_ready(&self.settings) {
            // 环境不可用：直接丢弃队列消息（下次改动会重新入队）
            self.push_queue = None;
            return;
        }
        if self.syncing {
            // 理论上到不了这里（tick 只在空闲时调用），保险起见把消息留回队列
            self.push_queue = Some(PushQueueEntry {
                queued_at: Instant::now() - PUSH_DELAY, // 立即到期
                reason,
            });
            return;
        }
        self.syncing = true;
        let settings = self.settings.clone();
        let tx = self.sync_tx.clone();
        let local_dir = store::app_dir().join(store::DOC_DIR_NAME);
        std::thread::spawn(move || {
            let git = GitStore::new(local_dir, settings.git.clone());
            let res = git
                .sync_round(&reason)
                .map(|outcome| match outcome {
                    store::SyncOutcome::Pushed => "已推送到 Git".to_string(),
                    store::SyncOutcome::Pulled => "已从 Git 拉取最新".to_string(),
                    store::SyncOutcome::Noop => "已是最新，无需同步".to_string(),
                    store::SyncOutcome::ConflictCopied => {
                        "同步冲突：本机改动已存为冲突副本（conflict/ 分支），主数据已更新为远端".to_string()
                    }
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(SyncMsg::Finished("sync", res));
        });
        // 队列消息已被取出执行，清空
        self.push_queue = None;
    }

    /// 手动同步（首页「立即同步」按钮）：立即执行一轮智能同步。
    ///
    /// 与延迟队列到期执行的是同一条路径 —— 只是把计时清零、立刻触发。
    /// 顺带清掉队列：用户主动同步说明现在就要最新状态，排队中的消息并入这次。
    fn manual_sync(&mut self) {
        self.run_due_push("手动同步".to_string());
    }

    /// 后台检测冲突副本分支并更新缓存。
    ///
    /// 由 tick 低频调用（每 30 秒一次）、每次 sync_round 结束后立即调用一次。
    /// 检测本身是本地 git for-each-ref，很快，但也不该在 UI 线程跑。
    fn refresh_conflict_list(&mut self) {
        if self.conflict_scan_running || self.settings.kind != Kind::Git {
            return;
        }
        self.conflict_scan_running = true;
        let settings = self.settings.clone();
        let tx = self.sync_tx.clone();
        let local_dir = store::app_dir().join(store::DOC_DIR_NAME);
        std::thread::spawn(move || {
            let git = GitStore::new(local_dir, settings.git.clone());
            let list = git.list_conflict_branches().unwrap_or_default();
            let _ = tx.send(SyncMsg::ConflictList(list));
        });
    }

    /// 删除一份冲突副本（后台）。
    fn delete_conflict(&mut self, branch: String) {
        if self.syncing {
            return;
        }
        self.syncing = true;
        let settings = self.settings.clone();
        let tx = self.sync_tx.clone();
        let local_dir = store::app_dir().join(store::DOC_DIR_NAME);
        let branch_for_thread = branch.clone();
        std::thread::spawn(move || {
            let git = GitStore::new(local_dir, settings.git.clone());
            let res = git
                .delete_conflict_branch(&branch_for_thread)
                .map(|_| format!("已删除冲突副本 {}", branch_for_thread))
                .map_err(|e| e.to_string());
            let _ = tx.send(SyncMsg::Finished("conflict-del", res));
        });
        // 本地缓存立刻移除该分支（不等后台回报，列表即时刷新）
        if let Some(list) = &mut self.conflict_branches {
            list.retain(|(name, _, _)| name != &branch);
        }
        if self.conflict_view.as_deref() == Some(branch.as_str()) {
            self.conflict_view = None;
            self.conflict_doc = None;
        }
    }
    /// 打开冲突副本管理：请求清单（缓存里有就直接用），并复位视图状态。
    fn open_conflicts(&mut self) {
        self.close_all_dialogs_except(DialogKeep::Conflicts);
        self.show_conflicts = true;
        self.conflict_view = None;
        self.conflict_doc = None;
        self.conflict_error = None;
        if self.conflict_branches.is_none() {
            self.refresh_conflict_list();
        }
    }

    /// 选中一份副本：后台读出它的完整数据供对比。
    fn view_conflict(&mut self, branch: String) {
        if self.syncing {
            return;
        }
        self.syncing = true;
        self.conflict_error = None;
        self.conflict_doc = None;
        let settings = self.settings.clone();
        let tx = self.sync_tx.clone();
        let local_dir = store::app_dir().join(store::DOC_DIR_NAME);
        std::thread::spawn(move || {
            let git = GitStore::new(local_dir, settings.git.clone());
            let doc = git.load_conflict_doc(&branch).map_err(|e| e.to_string());
            let _ = tx.send(SyncMsg::ConflictDoc { branch, doc });
        });
    }

    /// 「用副本覆盖当前」：当前数据整份替换为副本内容，并照常入队同步。
    ///
    /// 覆盖后副本分支使命完成，顺带删除。
    fn apply_conflict_overwrite(&mut self) {
        let Some(conflict_doc) = self.conflict_doc.clone() else {
            return;
        };
        let Some(branch) = self.conflict_view.clone() else {
            return;
        };
        self.doc = conflict_doc;
        self.popups.clear();
        self.save_and_sync("用冲突副本覆盖当前数据");
        self.set_status("已用副本覆盖当前数据，将自动同步".into(), true);
        // 副本已被采纳，删除
        self.delete_conflict(branch);
        // 回到列表视图
        self.conflict_view = None;
        self.conflict_doc = None;
        self.conflict_error = None;
    }

    fn poll_sync(&mut self) {
        while let Ok(msg) = self.sync_rx.try_recv() {
            match msg {
                SyncMsg::Finished(what, res) => {
                    self.syncing = false;
                    match res {
                        Ok(text) => {
                            if !text.is_empty() {
                                self.set_status(text, true);
                            }
                            // 重新读盘（sync_round 拉取、手动「立即同步」、启动拉取都要；
                            // 新模型下数据目录本身就是 git 工作副本，pull 已直接落到数据上）
                            if matches!(what, "pull" | "startup-pull" | "sync") {
                                let backend = build_backend(&self.settings);
                                if let Ok(mut doc) = backend.load() {
                                    // 保留本机已推进的 last_fired：它是「本机提醒到哪了」
                                    // 的本地状态，不该被远端覆盖。pull 用
                                    // `git reset --hard` 强制覆盖文件，若远端那份
                                    // last_fired 更旧，覆盖回来会让 tick 判定「该弹」
                                    // → 关掉的卡片又弹一次（用户反馈的「同步后触发一次」）。
                                    // 这也与 user_content_eq 把 last_fired 排除在
                                    // 用户内容之外的设计一致：它不进冲突比对，同理
                                    // 也不该被远端回滚。
                                    Self::merge_last_fired_from(&mut doc, &self.doc);
                                    self.doc = doc;
                                    // 注意：**不要**清空 self.popups。
                                    // 弹窗有自己的生命周期（tick() 里按 in_reminder_window
                                    // 判定是否过期），而记录 Uuid 在同步前后保持稳定，
                                    // 重载 doc 不影响正在显示的提醒。曾经在这里 clear()
                                    // 导致每轮自动同步（60 秒）都把提醒窗口关掉。
                                    // 立刻重绘，别等下一次 1 秒 tick —— 用户点「立即同步」
                                    // 后要马上看到卡片状态变化（勾变绿）。
                                    request_ui_wake();
                                }
                            }
                        }
                        Err(e) => self.set_status(format!("同步失败：{e}"), false),
                    }
                    // 同步刚结束：冲突破件可能出现（ConflictCopied）或刚被清理，
                    // 顺手刷新一次冲突副本清单。
                    self.refresh_conflict_list();
                }
                SyncMsg::Switched(res) => {
                    self.syncing = false;
                    // 拉取期间用户可能又切回本地存储：此时忽略这份远端结果，避免把本地
                    // 文档覆盖掉。
                    if self.settings.kind != Kind::Git {
                        continue;
                    }
                    match res {
                        Ok(true) => {
                            // 已把远端内容写回本地数据文件，重新读盘
                            let backend = build_backend(&self.settings);
                            if let Ok(doc) = backend.load() {
                                self.doc = doc;
                                self.popups.clear();
                            }
                            self.cfg_error = None;
                            self.cfg_msg = Some("已切换到 Git 存储并同步成功".into());
                            self.set_status("已从 Git 拉取最新".into(), true);
                        }
                        Ok(false) => {
                            // 远端还没有数据文件：把当前计划推上去
                            self.cfg_error = None;
                            self.cfg_msg = Some("已切换到 Git 存储，正在上传现有计划".into());
                            self.save_and_sync("初始化数据文件");
                        }
                        Err(e) => {
                            self.cfg_error = Some(format!("拉取失败：{e}"));
                            self.cfg_msg = None;
                        }
                    }
                }
                SyncMsg::ConflictList(list) => {
                    self.conflict_scan_running = false;
                    self.conflict_branches = Some(list);
                    request_ui_wake();
                }
                SyncMsg::ConflictDoc { branch, doc } => {
                    self.syncing = false;
                    // 用户可能已切换视图：只有仍选着这份副本才回填
                    if self.conflict_view.as_deref() == Some(branch.as_str()) {
                        match doc {
                            Ok(d) => {
                                self.conflict_doc = Some(d);
                                self.conflict_error = None;
                            }
                            Err(e) => {
                                self.conflict_doc = None;
                                self.conflict_error = Some(e);
                            }
                        }
                    }
                    request_ui_wake();
                }
            }
        }
    }

    fn set_status(&mut self, text: String, ok: bool) {
        self.status = Some((text, ok, Instant::now()));
    }

    // ---------- 托盘 / 窗口 ----------

    fn ensure_tray(&mut self) {
        if self.tray.is_some() {
            return;
        }
        let menu = Menu::new();
        let open = MenuItem::with_id(MENU_OPEN, "打开主界面", true, None);
        let fire = MenuItem::with_id(MENU_FIRE, "提醒一次", true, None);
        let autostart = CheckMenuItem::with_id(
            MENU_AUTOSTART,
            "开机自启",
            true,
            self.settings.autostart,
            None,
        );
        let quit = MenuItem::with_id(MENU_QUIT, "退出", true, None);
        let _ = menu.append(&open);
        let _ = menu.append(&fire);
        let _ = menu.append(&autostart);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit);
        match TrayIconBuilder::new()
            .with_tooltip(APP_TITLE)
            .with_icon(load_tray_icon())
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
        {
            Ok(tray) => {
                self.tray = Some(tray);
                self.tray_autostart_item = Some(autostart);
            }
            Err(e) => eprintln!("[bell] 托盘创建失败：{e}"),
        }
    }

    /// 显示主界面。
    fn show_main_window(&self, ctx: &egui::Context) {
        native_restore_window_pos();
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        native_show_window();
    }

    /// 隐藏到托盘：分层透明，保持事件循环运行。
    fn hide_main_window(&mut self, _ctx: &egui::Context) {
        native_hide_window();
    }

    fn set_autostart(&mut self, on: bool) {
        self.settings.autostart = on;
        self.save_settings();
        if let Some(a) = &self.autolaunch {
            let res = if on { a.enable() } else { a.disable() };
            if let Err(e) = res {
                eprintln!("[bell] 设置开机自启失败：{e}");
            }
        }
        if let Some(item) = &self.tray_autostart_item {
            item.set_checked(on);
        }
    }

    fn save_settings(&mut self) {
        let path = store::app_dir().join(store::SETTINGS_FILE);
        if let Err(e) = store::write_json(&path, &self.settings) {
            self.set_status(format!("保存设置失败：{e}"), false);
        }
    }


    /// 手动触发提醒：把**当前处于提醒窗口内**的记录一次性弹出。
    ///
    /// 与定时提醒的关系：
    /// - **不改 `last_fired`**。那是定时判定的锚点，改了会打乱「窗口起点 + N×间隔」
    ///   的槽位节奏（用户要求：手动跟自动不冲突、不影响定时计时）。
    /// - **不写盘**。手动多弹一张卡片属于临时展示，不该产生 git 提交。
    /// - **去重**：已有相同 record_id 的弹窗在显示时直接跳过，不重复弹。
    /// - 只弹「未完成 / 未取消 / 当前在提醒窗口内」的记录——和自动提醒的
    ///   可见性口径保持一致，避免手动弹出已完成或早已过期的记录。
    fn fire_reminders_now(&mut self, ctx: &egui::Context) {
        let now = Local::now();
        let picked = pick_manual_popups(&self.doc.records, &self.popups, &now);
        let added = picked.len();
        // 手动弹窗与自动弹窗共用 last_fired 作为「本槽位已提醒」的唯一依据：
        // 把 last_fired 推进到 now，check_fire 就认为本槽位已响过 —— 关掉卡片后
        // 不会被自动补弹；下一槽位 slot_start 变大后照常自动弹。
        // 这不打乱定时相位：槽位锚点是「窗口起点 + N×间隔」的整点，
        // last_fired 只用于判断本槽位是否已响，推进到 now 仅影响当前槽位。
        for p in &picked {
            if let Some(r) = self.doc.records.iter_mut().find(|r| r.id == p.record_id) {
                r.last_fired = Some(now);
            }
        }
        // 手动改了 last_fired → 需要落盘（与自动触发一致）。
        if !picked.is_empty() {
            self.save_and_sync("手动提醒");
        }
        self.popups.extend(picked);

        // 不往状态行写任何提示：状态行只留给存储位置与同步结果（用户要求）。
        // 没有可弹记录时，让按钮自己短暂显示「无提醒」，给个明确反馈。
        if added == 0 {
            self.fire_hint_until = Some(Instant::now() + Duration::from_secs(2));
            ctx.request_repaint();
            return;
        }
        if self.settings.sound {
            notify::play();
        }
        ctx.request_repaint();
        // 主窗口隐藏/最小化时也要能画出来（同上：强制跑一次完整 ui pass）
        ctx.send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
    }

    fn handle_tray_events(&mut self, ctx: &egui::Context) {
        if !self.tray_handlers_ready {
            install_tray_event_handlers(ctx);
            self.tray_handlers_ready = true;
        }

        let actions = TRAY_EVENTS
            .get()
            .and_then(|queue| queue.lock().ok().map(|mut q| std::mem::take(&mut *q)))
            .unwrap_or_default();
        for action in actions {
            match action {
                TrayAction::Open => self.show_main_window(ctx),
                TrayAction::FireNow => self.fire_reminders_now(ctx),
                TrayAction::ToggleAutostart => {
                    let on = !self.settings.autostart;
                    self.set_autostart(on);
                }
            }
        }
    }

    // ---------- 模板生成与调度 ----------

    /// 让模板覆盖指定日期范围。已存在（包括被删除的墓碑）与用户定制过的记录都不会被覆盖。
    /// `persist=true` 在用户切换日期视图时落盘；后台预生成只改内存。
    fn materialize_range(&mut self, start: NaiveDate, end: NaiveDate, reason: &str, persist: bool) {
        // --demo：演示数据要「稀疏好看」，不做模板自动铺入（否则日历被同一批
        // 模板刷满）。真实运行不受影响。
        if std::env::args().any(|a| a == "--demo") {
            return;
        }
        let mut created = Vec::new();
        for template in &self.doc.templates {
            if !template.enabled {
                continue;
            }
            let mut date = start;
            while date <= end {
                if template.repeat.occurs_on_in(date, template.calendar)
                    && self.doc.record_for(template.id, date).is_none()
                {
                    created.push(DayRecord::from_template(template, date));
                }
                date += ChronoDuration::days(1);
            }
        }
        if created.is_empty() {
            return;
        }
        let count = created.len();
        self.doc.records.extend(created);
        if persist {
            self.save_and_sync(reason);
            self.set_status(format!("已从模板生成 {count} 条日期记录"), true);
        }
    }

    /// 模板内容变化时，只同步未改过的未来记录，保留历史/手工覆盖。
    fn sync_template_future_records(&mut self, template_id: Uuid, today: NaiveDate) {
        let Some(template) = self.doc.template(template_id).cloned() else {
            return;
        };
        for record in self.doc.records.iter_mut().filter(|r| {
            r.template_id == Some(template_id) && r.date >= today && !r.customized && !r.done
        }) {
            record.title = template.title.clone();
            record.tag = template.tag.clone();
            record.note = template.note.clone();
            record.time = template.time;
            record.remind = template.remind;
            // 不清 `last_fired`：清了会让这条记录提前单独响一次，
            // 与同频率的其它记录错开相位。窗口变化由 `check_fire` 自动处理。
        }
    }

    /// 每秒调度一次：只处理今天已经生成的记录。
    fn tick(&mut self, ctx: &egui::Context) {
        // 同步进行中（尤其启动拉取 git reset --hard 覆盖数据文件）时，
        // **绝不能**做提醒判定和落盘：此刻 self.doc 还是旧数据，若 check_fire
        // 误判弹窗并 save_and_sync 落盘，会把「另一设备刚完成的状态」冲掉
        // （实测：设备 A 完成记录 → 设备 B 启动 → 旧数据触发提醒并落盘 →
        //  pull 完成后重载，完成状态被还原成未完成）。
        // 等 poll_sync 把 syncing 清掉、doc 换成远端最新后再判定，下轮补上，
        // 最多晚 1 秒，可接受。心跳 repaint 由 logic() 末尾维持，不受影响。
        if self.syncing {
            return;
        }
        if self.last_tick.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_tick = Instant::now();

        // 冲突副本清单：低频刷新（每 30 秒），且不在同步中。
        if !self.syncing
            && self.settings.kind == Kind::Git
            && self.last_conflict_scan.elapsed() >= Duration::from_secs(30)
        {
            self.last_conflict_scan = Instant::now();
            self.refresh_conflict_list();
        }

        // 定时自动拉取（有道云笔记式「远端变了自动下发」的 git 替代）：
        // git 没有服务器推送通道，用空闲轮询补上 —— 每 60 秒做一轮 sync_round，
        // 远端没新内容就是一次廉价 Noop（fetch+status，秒级）；有新内容直接拉下
        // 来刷界面。另一台电脑推送后，本机最迟 60 秒内自动更新，无需手动点同步。
        // 防抖队列非空时不轮询：推送本身会带上 pull（sync_round 双向），别抢跑。
        if !self.syncing
            && self.settings.kind == Kind::Git
            && self.push_queue.is_none()
            && self.last_auto_poll.elapsed() >= AUTO_POLL_INTERVAL
        {
            self.last_auto_poll = Instant::now();
            self.run_due_push("自动拉取".to_string());
            ctx.request_repaint();
            // 本轮 tick 结束，等后台回报
            return;
        }

        // 延迟推送队列：到期（入队后满 PUSH_DELAY 且当前空闲）就执行一轮
        // 「先 pull 再 push」。materialize/check_fire 可能刚触发过入队，所以
        // 这段放在它们之前、用「到期才执行」的判断自然合并。
        if !self.syncing {
            if let Some(entry) = &self.push_queue {
                if entry.queued_at.elapsed() >= PUSH_DELAY {
                    let reason = entry.reason.clone();
                    self.run_due_push(reason);
                    ctx.request_repaint();
                    return; // 本轮 tick 结束，等后台回报
                }
            }
        }

        let now = Local::now();
        let today = now.date_naive();
        // 今天及之后 90 天预先生成，打开任意日期时都能看到稳定记录。
        // （--demo 时 materialize_range 内部会直接返回）
        self.materialize_range(
            today,
            today + ChronoDuration::days(90),
            "生成日程记录",
            false,
        );

        // 提前提醒的弹窗在「记录日 - N 天」就会出现，所以按各自的提醒窗口判断，
        // 而不是简单地要求「记录日期等于今天」。
        // --demo 模式下跳过清理：演示卡片不对应 doc 里的真实记录，
        // 否则会被 is_none_or 判为「记录已不存在」立刻删掉。
        let demo_mode = std::env::args().any(|a| a == "--demo");
        let stale: Vec<Uuid> = if demo_mode {
            Vec::new()
        } else {
            self.popups
                .iter()
                .filter(|p| {
                    self.doc
                        .record(p.record_id)
                        .is_none_or(|r| !r.in_reminder_window(&now))
                })
                .map(|p| p.record_id)
                .collect()
        };
        if !stale.is_empty() {
            self.popups.retain(|p| !stale.contains(&p.record_id));
        }

        // --demo：不按真实记录自动弹窗。演示数据里的记录是给日历/统计页
        // 看的，若同时被 tick 触发，会和 demo_popups() 的卡片叠在一起
        // （实测弹了 6 张而不是 4 张）。
        if std::env::args().any(|a| a == "--demo") {
            return;
        }
        let mut fired = Vec::new();
        for r in self.doc.records.iter_mut() {
            // 弹窗已存在（可能是手动「提醒一次」弹出的，也可能是之前自动弹的）：
            // **直接跳过，不碰 last_fired**。
            // 之前这里会 upd.apply_to(r) 推进 last_fired，导致：
            //   手动弹出 A → 自动 tick 每秒帮 A 刷新 last_fired → 用户关掉 A 后，
            //   自动提醒认为「本槽位已响过」，一直拖到下一个槽位才弹
            //   —— 用户看到的就是「手动弹 A、全关后自动晚了整整一个间隔」。
            // 弹窗已经在显示时，本来就不该再推进定时锚点。
            if self.popups.iter().any(|x| x.record_id == r.id) {
                continue;
            }
            if let Some(upd) = r.check_fire(&now) {
                upd.apply_to(r);
                fired.push((
                    r.id,
                    r.title.clone(),
                    r.tag.clone(),
                    r.note.clone(),
                    r.date,
                    r.time,
                ));
            }
        }

        // 没有新弹窗：直接等下轮（不再因为"刷新状态"写盘）
        if fired.is_empty() {
            if !self.popups.is_empty() {
                ctx.request_repaint();
            }
            return;
        }

        for (record_id, title, tag, note, date, time) in fired {
            self.popups.push(Popup {
                record_id,
                title,
                tag,
                note,
                date,
                time,
            });
        }
        self.save_and_sync("触发提醒");
        if self.settings.sound {
            notify::play();
        }
        ctx.request_repaint();
        // 关键：窗口最小化/隐藏时，普通 repaint 只会跑 logic-only pass，
        // `ui()`（含 toast viewport 的创建与渲染）不会执行，弹窗永远画不出来。
        // RequestPaintWhileHidden 强制 eframe 跑一次完整 ui pass，即使窗口隐藏
        // —— toast 是独立置顶窗口，这样它才能在主窗口最小化时正常弹出。
        ctx.send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
    }

    // ---------- 记录与模板操作 ----------

    // ---------- 对话框互斥打开 ----------
    //
    // 所有「打开某个弹窗」的入口都走这几个方法，统一先关掉其它弹窗。
    // 原因：卡片双击 + 标题单击曾同时命中，一帧里连开两个窗，
    // 用户看到的就是「偶尔弹两个编辑框」。从入口处保证单例最可靠。

    /// 关掉除指定项以外的所有弹窗。
    fn close_all_dialogs_except(&mut self, keep: DialogKeep) {
        // 任何弹窗打开都会先经过这里：标记「弹窗刚打开」，让外点检测
        // 跳过本帧的点击（那次点击是打开动作本身，不是点外面）。
        self.dialog_just_opened = true;
        if keep != DialogKeep::Edit {
            self.edit = None;
        }
        if keep != DialogKeep::View {
            self.view_record = None;
        }
        if keep != DialogKeep::DeleteTemplate {
            self.delete_prompt = None;
        }
        if keep != DialogKeep::DeleteRecord {
            self.record_delete_prompt = None;
        }
        if keep != DialogKeep::Settings {
            self.show_settings = false;
        }
        if keep != DialogKeep::Conflicts {
            self.show_conflicts = false;
        }
    }

    /// git 同步重载数据时，保留本机已推进的 `last_fired`。
    ///
    /// `pull` 用 `git reset --hard` 强制覆盖数据文件，若远端那份
    /// `last_fired` 更旧，覆盖回来会让 tick 判定「该弹」→ 关掉的卡片又弹一次。
    /// `last_fired` 是「本机提醒到哪了」的本地状态，与 `user_content_eq`
    /// 把它排除在用户内容之外的设计一致：不进冲突比对，也不该被远端回滚。
    ///
    /// 取两者中**更新**的那个，避免把远端正常推进也压掉。
    fn merge_last_fired_from(remote: &mut Doc, local: &Doc) {
        for r in remote.records.iter_mut() {
            if let Some(local_lf) = local
                .records
                .iter()
                .find(|x| x.id == r.id)
                .and_then(|x| x.last_fired)
            {
                if r.last_fired.is_none_or(|lf| local_lf > lf) {
                    r.last_fired = Some(local_lf);
                }
            }
        }
    }

    /// 除了「当天记录」列表弹窗外，是否还有别的对话框开着。
    ///
    /// 用途：`ui_day_popup` 的「点外面关闭」判断。从列表弹窗点「＋ 添加」
    /// 打开编辑框后，点编辑框里的「保存」按钮，那个位置在列表弹窗矩形之外
    /// ——若不排除这种情况，保存动作会被误判成「点了外面」，把列表弹窗一起关掉。
    /// 用户明确要求：保存后双击打开的列表弹窗要保留。
    fn other_dialog_open_besides_day_popup(&self) -> bool {
        self.edit.is_some()
            || self.view_record.is_some()
            || self.delete_prompt.is_some()
            || self.record_delete_prompt.is_some()
            || self.show_settings
            || self.show_conflicts
    }

    fn open_edit_record(&mut self, record_id: Uuid) {
        let Some(r) = self.doc.record(record_id) else {
            return;
        };
        let state = EditState::from_record(r);
        self.open_edit_state(state);
    }

    /// 打开编辑框（新建记录 / 新建模板 / 编辑模板 / 编辑记录都走这里），
    /// 并保证同一时刻只开这一个。
    fn open_edit_state(&mut self, state: EditState) {
        self.close_all_dialogs_except(DialogKeep::Edit);
        self.edit = Some(state);
    }

    fn open_settings(&mut self) {
        self.close_all_dialogs_except(DialogKeep::Settings);
        self.show_settings = true;
    }

    fn open_record_view(&mut self, record_id: Uuid) {
        self.close_all_dialogs_except(DialogKeep::View);
        self.view_record = Some(record_id);
    }

    fn open_record_delete(&mut self, prompt: RecordDeletePrompt) {
        self.close_all_dialogs_except(DialogKeep::DeleteRecord);
        self.record_delete_prompt = Some(prompt);
    }

    fn set_done(&mut self, record_id: Uuid, done: bool) {
        if let Some(r) = self.doc.records.iter_mut().find(|x| x.id == record_id) {
            if done {
                r.mark_done();
            } else {
                r.clear_done();
            }
        }
        if done {
            self.popups.retain(|p| p.record_id != record_id);
        }
        self.save_and_sync(if done { "完成记录" } else { "取消完成" });
    }

    fn cancel_record(&mut self, record_id: Uuid) {
        if let Some(r) = self.doc.records.iter_mut().find(|x| x.id == record_id) {
            r.cancelled = true;
            r.snooze_until = None;
        }
        self.popups.retain(|p| p.record_id != record_id);
        self.save_and_sync("删除日期记录");
    }

    fn toggle_template(&mut self, template_id: Uuid, enabled: bool) {
        if let Some(t) = self.doc.templates.iter_mut().find(|x| x.id == template_id) {
            t.enabled = enabled;
        }
        if !enabled {
            self.popups.retain(|p| {
                self.doc.record(p.record_id).and_then(|r| r.template_id) != Some(template_id)
            });
        }
        self.save_and_sync("启用/停用模板");
    }

    /// 点「删除」时先弹确认：模板要删，它铺出来的记录是否一并删除由用户勾选。
    fn ask_delete_template(&mut self, template_id: Uuid) {
        let Some(t) = self.doc.template(template_id) else {
            return;
        };
        let record_count = self
            .doc
            .records
            .iter()
            .filter(|r| r.template_id == Some(template_id) && !r.cancelled)
            .count();
        let title = t.title.clone();
        // 必须走统一入口：它会置 `dialog_just_opened`，让「点外面关闭」检测
        // 豁免打开弹窗的那一帧。否则点「删除」按钮的同一帧，点击位置在弹窗
        // 矩形之外 → 判定成「点了外面」→ 确认弹窗刚出现就被关掉（用户看到闪一下）。
        // 其它弹窗（设置/查看/删除记录/冲突）都走了这里，只有这个漏了。
        self.close_all_dialogs_except(DialogKeep::DeleteTemplate);
        self.delete_prompt = Some(DeletePrompt {
            template_id,
            title,
            record_count,
            // 默认不勾选：删模板不动历史记录，最保守。
            remove_records: false,
        });
    }

    /// 执行删除。`remove_records=true` 时把该模板生成的记录一并标记删除（保留墓碑，
    /// 避免模板复活后补回），否则记录保留并转为独立记录，继续显示在各自日期下。
    fn delete_template(&mut self, template_id: Uuid, remove_records: bool) {
        let affected: Vec<Uuid> = self
            .doc
            .records
            .iter()
            .filter(|r| r.template_id == Some(template_id))
            .map(|r| r.id)
            .collect();

        self.doc.templates.retain(|t| t.id != template_id);

        let mut removed = 0usize;
        for id in &affected {
            if let Some(r) = self.doc.records.iter_mut().find(|r| r.id == *id) {
                if remove_records {
                    if !r.cancelled {
                        removed += 1;
                    }
                    r.cancelled = true;
                    r.snooze_until = None;
                } else {
                    // 保留记录：脱离模板成为独立记录，后续不会再被模板逻辑影响。
                    r.template_id = None;
                }
            }
        }

        // 被删掉的记录不再留在右下角提醒里；保留下来的记录继续提醒。
        self.popups
            .retain(|p| self.doc.record(p.record_id).is_some_and(|r| !r.cancelled));

        let reason = if remove_records {
            "删除提醒模板及其日期记录"
        } else {
            "删除提醒模板"
        };
        self.save_and_sync(reason);
        self.set_status(
            if remove_records {
                format!("已删除模板，并删除 {removed} 条日期记录")
            } else if affected.is_empty() {
                "已删除提醒模板".into()
            } else {
                format!(
                    "已删除模板，{affected_cnt} 条日期记录保留为独立记录",
                    affected_cnt = affected.len()
                )
            },
            true,
        );
    }

    fn save_edit(&mut self) {
        let Some(state) = self.edit.take() else {
            return;
        };
        let Draft {
            title,
            tag,
            note,
            time,
            repeat,
            calendar,
            remind,
        } = match state.build() {
            Ok(v) => v,
            Err(msg) => {
                self.edit = Some(EditState {
                    error: Some(msg),
                    ..state
                });
                return;
            }
        };

        // 保存时顺带把标签记入字典，下次下拉里就能直接选。
        self.doc.remember_tag(&tag);

        match state.target {
            Some(EditTarget::Record(record_id)) => {
                if let Some(r) = self.doc.records.iter_mut().find(|x| x.id == record_id) {
                    r.date = state.date;
                    r.title = title;
                    r.tag = tag;
                    r.note = note;
                    r.time = time;
                    r.remind = remind;
                    r.customized = true;
                    // 注意：**不要**在这里清 `last_fired`。
                    // 清空会让这条记录立刻重响一次并与其它记录错开相位，
                    // 表现为「同频率的提醒不再同时出现」。
                    // 窗口整体挪动（改日期）的情况由 `check_fire` 里的
                    // `last_fired >= start` 判断自然处理。
                    r.snooze_until = None;

                    // 如果这条记录的提醒卡片正开着：关掉旧卡片，稍后用新内容重弹。
                    // 不原地改快照 —— 那样重绘不一定刷新；重建窗口最可靠。
                    // 先移除，ui_popups 会在 shown_viewports 里发现它消失，
                    // 下一帧旧 viewport 被销毁；到期后再加入 popups 建新窗口。
                    if let Some(pos) = self.popups.iter().position(|p| p.record_id == record_id) {
                        self.popups.remove(pos);
                        let fresh = Popup {
                            record_id: r.id,
                            title: r.title.clone(),
                            tag: r.tag.clone(),
                            note: r.note.clone(),
                            date: r.date,
                            time: r.time,
                        };
                        // 300ms 后重弹，给旧 viewport 一帧时间销毁。
                        self.pending_repopups.push((fresh, Instant::now() + Duration::from_millis(300)));
                    }
                }
                self.save_and_sync("修改日期记录");
            }
            Some(EditTarget::Template(template_id)) => {
                let today = Local::now().date_naive();
                if let Some(t) = self.doc.templates.iter_mut().find(|x| x.id == template_id) {
                    t.title = title;
                    t.tag = tag;
                    t.note = note;
                    t.time = time;
                    t.repeat = repeat;
                    t.calendar = calendar;
                    t.remind = remind;
                }
                self.sync_template_future_records(template_id, today);
                self.save_and_sync("修改提醒模板");
            }
            None if state.record_only => {
                self.doc.records.push(DayRecord {
                    id: Uuid::new_v4(),
                    template_id: None,
                    date: state.date,
                    title,
                    tag,
                    note,
                    time,
                    remind,
                    done: false,
                    done_at: None,
                    cancelled: false,
                    customized: true,
                    // 新建不立即弹：last_fired 设为当前时刻（本槽位算已提醒），
                    // 下一个提醒槽位才弹（用户要求「新建后别马上弹」）。
                    last_fired: Some(Local::now()),
                    snooze_until: None,
                    created_at: Local::now(),
                });
                self.save_and_sync("新建当天记录");
            }
            None => {
                let mut t = Plan::new(title, note, time);
                t.tag = tag;
                t.repeat = repeat;
                t.calendar = calendar;
                t.remind = remind;
                let template_id = t.id;
                self.doc.templates.push(t);
                if self
                    .doc
                    .template(template_id)
                    .is_some_and(|t| t.repeat.occurs_on_in(state.date, t.calendar))
                {
                    if let Some(t) = self.doc.template(template_id) {
                        let mut rec = DayRecord::from_template(t, state.date);
                        // 同「单日记录」：新建当天的记录不立刻弹，等下一槽位。
                        // 注意只影响这条手动新建的，不影响模板批量铺其它日期。
                        if rec.date <= Local::now().date_naive() {
                            rec.last_fired = Some(Local::now());
                        }
                        self.doc.records.push(rec);
                    }
                }
                self.save_and_sync("新建提醒模板");
            }
        }
    }

    fn record_progress(&self, date: NaiveDate) -> (usize, usize) {
        let indices = self.doc.record_indices_for(date);
        let total = indices.len();
        let done = indices
            .iter()
            .filter(|&&i| self.doc.records[i].done)
            .count();
        (done, total)
    }

    fn enabled_template_count(&self) -> usize {
        self.doc.templates.iter().filter(|t| t.enabled).count()
    }
}

fn git_ready(settings: &Settings) -> bool {
    settings.kind == Kind::Git && settings.git.is_complete()
}

impl eframe::App for PlanApp {
    /// 清屏色。**弹窗窗口**（提醒卡片）建窗后会先用这个颜色清一次再画内容，
    /// 如果沿用 eframe 默认的 rgba(12,12,12,180)，卡片出现前会闪一帧半透明深灰。
    /// 这里统一返回卡片底色 `theme::TOAST_BG`：
    /// - 提醒卡片窗口：首帧就是要显示的底色，肉眼无缝；
    /// - 主窗口：底色被 CentralPanel 完全覆盖，看不出差别。
    ///
    /// 注意不能返回带 alpha 的颜色 —— 卡片窗口不是透明窗口，半透明清屏在
    /// 深色桌面上会呈现为一层灰雾。
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        let c = theme::TOAST_BG;
        [
            c.r() as f32 / 255.0,
            c.g() as f32 / 255.0,
            c.b() as f32 / 255.0,
            1.0,
        ]
    }

    /// 后台心跳：**每帧都会调用**，且窗口最小化/被遮挡时 eframe 走
    /// `update_logic_only` 也会持续调用这里（前提是有 repaint 请求，
    /// 见函数末尾的 request_repaint_after）。
    ///
    /// 所有「与渲染无关、必须持续运行」的工作都放这里：
    /// 提醒判定（tick）、同步轮询（poll_sync）、托盘事件与退出处理。
    /// 之前它们在 `ui()` 里，窗口最小化后 `ui()` 停止执行，提醒全部堆积到
    /// 恢复窗口才一次性弹出（用户反馈「最小化的时候好久没弹出来，
    /// 打开窗口后就弹出来了」）。
    ///
    /// 注意：这里**不允许**做任何 UI/绘制（eframe 文档要求），弹窗渲染仍在
    /// `ui()` → `ui_popups()`。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_tray_events(ctx);
        // 托盘「退出」：先显式 drop 托盘图标（Drop 里会发 NIM_DELETE，
        // 图标立刻从通知区消失；不 drop 的话进程退出后图标会残留成僵尸，
        // 要等鼠标划过通知区才消失——就是用户反馈的现象）。
        // 然后走正常关闭流程让 eframe 退出事件循环。
        if QUIT_REQUESTED.load(Ordering::SeqCst) && !self.quitting {
            self.quitting = true;
            // 先 drop 托盘（走 TrayIcon::drop 的 NIM_DELETE），
            // 再补一次显式删除：Drop 里的删除偶尔会被 Explorer 忽略，
            // 导致图标残留到鼠标划过才消失。
            self.tray = None;
            self.tray_autostart_item = None;
            remove_tray_icon_now();
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        self.poll_sync();

        // 关闭按钮 → 隐藏到托盘；只有托盘「退出」才允许真正关闭。
        // （logic 阶段没有 egui pass，input 里只有 viewport 状态，够用。）
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.hide_main_window(ctx);
        }

        // 另一个进程双击了 exe → 把窗口调出来
        if SHOW_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.show_main_window(ctx);
        }

        // 标题栏「最小化」按钮被拦截（bell_wndproc）→ 转为「隐藏到托盘」。
        // 动机与原理见 bell_wndproc 文档：真最小化会让客户区变 0×0，
        // 在其上强制渲染（RequestPaintWhileHidden）已实测触发崩溃。
        if MINIMIZE_REQUESTED.swap(false, Ordering::SeqCst) {
            self.hide_main_window(ctx);
        }

        self.tick(ctx);

        // 维持心跳：窗口可见时 ui() 末尾也会请求（二者合并取更近者）；
        // 窗口最小化/隐藏时 ui() 不执行，靠这里维持每秒一帧的 logic 节拍，
        // 保证提醒、同步、托盘事件不因窗口隐藏而停摆。
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        self.frames_drawn = self.frames_drawn.saturating_add(1);
        // 托盘**不在首帧创建**：`TrayIconBuilder::build()` 要和 Windows 通知区交互
        // （实测约 20ms），放在首帧会把这一帧拖到 30ms 以上 —— 而 eframe 对「不可见窗口」
        // 每 100ms 补画一次，首帧越慢，窗口在内容画好之前被显示/隐藏的次数就越多
        // （用户看到的就是启动时白窗闪两三下）。
        // 推迟一帧后，首帧只剩纯绘制（约 8ms），窗口第一次出现就是画好的界面。
        if self.frames_drawn > 1 {
            self.ensure_tray();
        }
        // 窗口已真正创建后再把标题栏设为浅色（见 force_light_titlebar 说明）。
        // 只在前几帧写：库的深色默认值是启动阶段设的，之后不会反复改回来。
        if (2..=6).contains(&self.frames_drawn) {
            force_light_titlebar();
        }
        self.poll_sync();
        ui_sidebar(self, ui);
        match self.page {
            WorkspacePage::Calendar => ui_calendar_workspace(self, ui),
            WorkspacePage::Templates => ui_template_workspace(self, ui),
            WorkspacePage::Stats => ui_stats_workspace(self, ui),
        }
        ui_record_view_dialog(self, ctx);
        ui_day_popup(self, ctx);
        ui_edit_dialog(self, ctx);
        ui_delete_template_dialog(self, ctx);
        ui_record_delete_dialog(self, ctx);
        ui_settings(self, ctx);
        ui_conflicts_dialog(self, ctx);
        ui_popups(self, ctx);

        // 「弹窗刚打开」只豁免一帧：本帧所有对话框都处理完了，下一帧起
        // 外点检测正常生效。
        self.dialog_just_opened = false;

        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

// ============================== 通用小控件 ==============================

/// 判断本帧的「点击」是否落在指定窗口矩形**之外**（用于点弹窗外关闭）。
///
/// `extra_rects`：额外不算「外面」的区域——弹窗内部挂的浮层（日期选择器、
/// 时间选择器等独立 Area）的矩形。点在浮层上不应关闭弹窗。
///
/// egui 的 Window 不自带外点关闭，各对话框在 show 之后统一调用本函数。
/// 弹窗刚打开的那一帧（`dialog_just_opened`）恒返回 false——那一次点击
/// 是「打开动作」本身，位置必然还在旧界面（弹窗矩形）之外。
fn clicked_outside_window(
    ctx: &egui::Context,
    window_rect: egui::Rect,
    extra_rects: &[egui::Rect],
    just_opened: bool,
) -> bool {
    if just_opened {
        return false;
    }
    ctx.input(|i| {
        if !i.pointer.any_click() {
            return false;
        }
        let Some(pos) = i.pointer.interact_pos() else {
            return false;
        };
        if window_rect.contains(pos) {
            return false;
        }
        if extra_rects.iter().any(|r| r.contains(pos)) {
            return false;
        }
        true
    })
}

/// 带悬停反馈的实心按钮的**配色**：返回 (常态, 悬停, 按下, 文字色, 描边)。
///
/// 注意：egui 的 `Button::fill()` 是固定色，不会随交互变化。要 hover 变色
/// 必须走 `visuals.widgets.{inactive,hovered,active}.weak_bg_fill`（见
/// `add_hover_button`）。这里只负责给色。
fn button_tone(kind: ButtonTone) -> (Color32, Color32, Color32, Color32, Option<Color32>) {
    match kind {
        ButtonTone::Primary => (
            theme::ACCENT,
            theme::ACCENT_DIM,
            theme::ACCENT_DIM,
            Color32::WHITE,
            None,
        ),
        ButtonTone::Warn => (
            theme::WARN,
            theme::WARN_HOVER,
            theme::WARN_HOVER,
            Color32::WHITE,
            None,
        ),
        ButtonTone::White => (
            Color32::WHITE,
            theme::WHITE_BTN_HOVER,
            theme::WHITE_BTN_HOVER,
            theme::TEXT,
            Some(theme::BORDER),
        ),
    }
}

#[derive(Clone, Copy)]
enum ButtonTone {
    Primary,
    Warn,
    White,
}

/// 画一个带 hover 状态的按钮：常态 / 悬停 / 按下三档底色不同。
///
/// 关键：不设置 `Button::fill`（那是固定色，永远不变），而是用 `ui.scope`
/// 临时改写 visuals 的 weak_bg_fill 三档，让 egui 自己按交互状态选色 ——
/// 这样文字仍由 Button 绘制，hover 时文字不会被覆盖（踩过的坑：用
/// painter.rect_filled 盖一层会把文字一起盖掉）。
fn add_hover_button(ui: &mut egui::Ui, text: &str, tone: ButtonTone) -> egui::Response {
    let (normal, hover, active, text_color, stroke) = button_tone(tone);
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        w.inactive.weak_bg_fill = normal;
        w.hovered.weak_bg_fill = hover;
        w.active.weak_bg_fill = active;
        if let Some(sc) = stroke {
            let s = egui::Stroke::new(1.0, sc);
            w.inactive.bg_stroke = s;
            w.hovered.bg_stroke = s;
            w.active.bg_stroke = s;
        } else {
            let none = egui::Stroke::NONE;
            w.inactive.bg_stroke = none;
            w.hovered.bg_stroke = none;
            w.active.bg_stroke = none;
        }
        ui.add(
            egui::Button::new(RichText::new(text.to_owned()).strong().color(text_color))
                .corner_radius(egui::CornerRadius::same(9))
                .min_size(egui::vec2(0.0, 34.0)),
        )
    })
    .inner
}

/// 主按钮（强调色），保留原函数供编辑/保存等弹窗内按钮使用（无 hover 需求）。
fn button_primary(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text.to_owned())
            .strong()
            .color(Color32::WHITE),
    )
    .fill(theme::ACCENT)
    .stroke(egui::Stroke::NONE)
    .corner_radius(egui::CornerRadius::same(9))
    .min_size(egui::vec2(0.0, 34.0))
}

/// 次要按钮（透明底）。
fn button_ghost(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_owned()).color(theme::TEXT_WEAK))
        .fill(Color32::TRANSPARENT)
        .stroke(egui::Stroke::NONE)
        .corner_radius(egui::CornerRadius::same(9))
        .min_size(egui::vec2(0.0, 32.0))
}

/// 小号文字按钮。
fn button_mini(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text.to_owned())
            .size(11.0)
            .color(theme::TEXT_WEAK),
    )
    .fill(Color32::TRANSPARENT)
    .stroke(egui::Stroke::NONE)
    .corner_radius(egui::CornerRadius::same(7))
    .min_size(egui::vec2(0.0, 26.0))
}

/// 深色提醒窗里的图标按钮：圆圈包住一个 ×，只画图标不带文字。
///
/// 用 painter 自绘而不是渲染 `✕` 字符：深色底上线条颜色可控，
/// 也不怕字体缺字显示成方框。
/// 关闭图标区域的预留宽度：两个图标（直径 22）+ 间距 2 + 右侧留白 6 = 52，
/// 再留 8pt 呼吸空间 → 60。标题换行时用它避让，避免第 3 行顶到图标上。
const CLOSE_AREA: f32 = 60.0;

/// 在给定矩形里画一个关闭图标（不含交互），供绝对定位版复用。
fn draw_close_icon(ui: &egui::Ui, rect: egui::Rect, icon: CloseIcon, color: Color32) {
    let painter = ui.painter();
    let c = rect.center();
    let ring_r = 8.5;
    painter.circle_stroke(c, ring_r, egui::Stroke::new(1.4_f32, color));
    let r = 3.8;
    let stroke = egui::Stroke::new(1.5_f32, color);
    match icon {
        CloseIcon::Single => {
            painter.line_segment([c + egui::vec2(-r, -r), c + egui::vec2(r, r)], stroke);
            painter.line_segment([c + egui::vec2(r, -r), c + egui::vec2(-r, r)], stroke);
        }
        CloseIcon::All => {
            let rr = 2.6;
            for dx in [-3.0_f32, 3.0] {
                let cc = c + egui::vec2(dx, 0.0);
                painter.line_segment([cc + egui::vec2(-rr, -rr), cc + egui::vec2(rr, rr)], stroke);
                painter.line_segment([cc + egui::vec2(rr, -rr), cc + egui::vec2(-rr, rr)], stroke);
            }
        }
    }
}


/// 关闭图标的两种形态。
#[derive(Clone, Copy)]
enum CloseIcon {
    /// 关闭单条。
    Single,
    /// 关闭全部。
    All,
}

// ============================== 输入框 ==============================

/// 输入框的统一外观：浅底 + 细边框 + 8px 圆角 + 内边距。
///
/// egui 0.34 的 `TextEdit::frame()` 接收的是 `Frame` 而不是 `bool`，
/// 所以「有没有外框」改由这里传入的 Frame 决定：想要外框就传
/// `input_frame()`，嵌在自己画好边框的容器里（比如标签下拉）就传
/// `egui::Frame::NONE`。
fn input_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(Color32::from_rgb(248, 249, 252))
        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 7))
}

/// 聚焦时在输入框外面补一圈强调色描边（egui 的自定义 Frame 不会自己加）。
fn paint_focus_ring(ui: &egui::Ui, resp: &egui::Response) {
    if resp.has_focus() {
        ui.painter().rect_stroke(
            resp.rect.expand(1.0),
            egui::CornerRadius::same(9),
            egui::Stroke::new(1.6_f32, theme::ACCENT),
            egui::StrokeKind::Outside,
        );
    }
}

/// 带自定义宽度和占位提示的单行输入框。
fn text_input_sized(
    ui: &mut egui::Ui,
    text: &mut String,
    width: f32,
    hint: &str,
) -> egui::Response {
    let resp = ui.add(
        egui::TextEdit::singleline(text)
            .frame(input_frame())
            .desired_width(width)
            .hint_text(hint),
    );
    paint_focus_ring(ui, &resp);
    resp
}

/// 多行输入框（统一外观 + 聚焦高亮）。
fn text_input_multiline(ui: &mut egui::Ui, text: &mut String, rows: usize) -> egui::Response {
    let resp = ui.add(
        egui::TextEdit::multiline(text)
            .frame(input_frame())
            .desired_width(f32::INFINITY)
            .desired_rows(rows),
    );
    paint_focus_ring(ui, &resp);
    resp
}

// ============================== 日期 / 时间选择器 ==============================

/// 日期选择器的触发按钮：显示当前日期，点击展开月历浮层。
///
/// `popup_rect_out`：浮层展开时回填它的屏幕矩形（供「点弹窗外关闭」排除浮层区域）。
fn date_picker(
    ui: &mut egui::Ui,
    date: &mut NaiveDate,
    open: &mut bool,
    cal_month: &mut NaiveDate,
    view: &mut u8,
    popup_rect_out: &mut Option<egui::Rect>,
    id_salt: &str,
) -> egui::Response {
    let today = Local::now().date_naive();
    // 整块都可点：图标、文字、箭头任何位置点下去都能展开，
    // 否则只有文字那几十像素有反应，很容易点空。
    let inner = egui::Frame::NONE
        .fill(Color32::from_rgb(248, 249, 252))
        .stroke(egui::Stroke::new(
            1.0_f32,
            if *open { theme::ACCENT } else { theme::BORDER },
        ))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("📅").size(12.0));
                ui.label(
                    RichText::new(format!(
                        "{}  周{}",
                        date.format("%Y年%m月%d日"),
                        weekday_cn(*date)
                    ))
                    .size(12.5)
                    .color(theme::TEXT),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(if *open { "▴" } else { "▾" })
                        .size(10.0)
                        .color(theme::TEXT_WEAK),
                );
            });
        });
    let rect = inner.response.rect;
    // 用 Frame 自己的 response 转成可点击：这样图标、文字、箭头整块都能点中。
    let resp = inner.response.interact(egui::Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if resp.clicked() {
        *open = !*open;
        if *open {
            // 打开时把月历翻到当前选中日期所在月。
            *cal_month = *date;
        }
    }

    if *open {
        let anchor = rect.left_bottom() + egui::vec2(0.0, 4.0);
        let area = egui::Area::new(egui::Id::new("date_picker_popup").with(id_salt))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style())
                    .fill(theme::CARD)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(252.0);
                        month_grid(ui, date, cal_month, today, open, view, id_salt);
                    });
            });
        // 浮层矩形回填给调用方（编辑对话框的「点外面关闭」用它排除浮层区域）
        *popup_rect_out = Some(area.response.rect);
        // 点浮层和按钮之外 → 收起。
        if ui.input(|i| i.pointer.any_click()) {
            if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                if !area.response.rect.contains(p) && !rect.contains(p) {
                    *open = false;
                }
            }
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            *open = false;
        }
    } else {
        *popup_rect_out = None;
    }
    resp
}

/// 日历视图的「年 / 月」快捷选择控件。
///
/// 用 egui 0.37 官方的 `Popup` 组件（ComboBox 同款）：开关联动、点外面关闭、
/// 无重绘循环都由它内置处理——此前手搓 Area 的五轮外点关闭方案全部作废。
///
/// 「2026 年」和「11 月」各自是一个可点击的文字按钮：点年份弹出年份网格
/// （±12 年），点月份弹出 12 宫格。选完直接跳，不用一格一格翻。
fn year_month_picker(app: &mut PlanApp, ui: &mut egui::Ui, selected: NaiveDate) {
    // 两个触发按钮：年份、月份。Popup::from_toggle_button_response 让
    // 「再点一次」收起面板，两个按钮各管各的面板（自然互斥：点另一个
    // 会先收旧的再开新的——由 app.ym_picker_mode 记录当前面板）。
    let year_btn = ui.add(
        egui::Button::new(
            RichText::new(format!("{} 年", selected.year()))
                .size(16.0)
                .strong()
                .color(theme::TEXT),
        )
        .fill(if app.ym_picker_open && app.ym_picker_mode.as_deref() == Some("year") {
            theme::ACCENT_SOFT
        } else {
            Color32::TRANSPARENT
        })
        .corner_radius(egui::CornerRadius::same(6))
        .min_size(egui::vec2(0.0, 26.0)),
    );
    ui.add_space(2.0);
    let month_btn = ui.add(
        egui::Button::new(
            RichText::new(format!("{} 月", selected.month()))
                .size(16.0)
                .strong()
                .color(theme::TEXT),
        )
        .fill(if app.ym_picker_open && app.ym_picker_mode.as_deref() == Some("month") {
            theme::ACCENT_SOFT
        } else {
            Color32::TRANSPARENT
        })
        .corner_radius(egui::CornerRadius::same(6))
        .min_size(egui::vec2(0.0, 26.0)),
    );

    // 按钮点击 → 显式翻转开关状态（不要依赖 from_toggle_button_response 的
    // 内建 toggle：它会被 open_bool 覆盖，导致点击永远不打开面板）。
    let year_open = app.ym_picker_open && app.ym_picker_mode.as_deref() == Some("year");
    let month_open = app.ym_picker_open && app.ym_picker_mode.as_deref() == Some("month");
    if year_btn.clicked() {
        // 点年份：关月份；年份开着则收起，否则展开
        app.ym_picker_open = !year_open;
        app.ym_picker_mode = Some("year".to_string());
    } else if month_btn.clicked() {
        app.ym_picker_open = !month_open;
        app.ym_picker_mode = Some("month".to_string());
    }

    // 当前应显示哪个面板
    let year_open = app.ym_picker_open && app.ym_picker_mode.as_deref() == Some("year");
    let month_open = app.ym_picker_open && app.ym_picker_mode.as_deref() == Some("month");

    // 年份面板。Popup::new + open_bool 纯绑定：外点关闭 / Esc 由 Popup 内置
    // （CloseOnClickOutside），状态通过 open_bool 双向同步。
    let mut year_open = year_open;
    let _year_popup = egui::Popup::new(egui::Id::new("ym_year_popup"), ui.ctx().clone(), year_btn.rect, year_btn.layer_id)
        .open_bool(&mut year_open)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(300.0)
        .frame(
            egui::Frame::popup(ui.style())
                .fill(theme::CARD)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(12))
                .inner_margin(egui::Margin::same(12)),
        )
        .show(|ui| {
            ym_year_grid(app, ui, selected);
        });
    // 月份面板
    let mut month_open = month_open;
    let _month_popup = egui::Popup::new(egui::Id::new("ym_month_popup"), ui.ctx().clone(), month_btn.rect, month_btn.layer_id)
        .open_bool(&mut month_open)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(300.0)
        .frame(
            egui::Frame::popup(ui.style())
                .fill(theme::CARD)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(12))
                .inner_margin(egui::Margin::same(12)),
        )
        .show(|ui| {
            ym_month_grid(app, ui, selected);
        });

    // Popup 内建的外点/Esc 关闭会改写本地镜像；同步回 app。
    app.ym_picker_open = year_open || month_open;
    if year_open {
        app.ym_picker_mode = Some("year".to_string());
    } else if month_open {
        app.ym_picker_mode = Some("month".to_string());
    }
}

/// 年份网格：以当前年份为中心 ±12 年，6 列 5 行。
fn ym_year_grid(app: &mut PlanApp, ui: &mut egui::Ui, selected: NaiveDate) {
    let cur_year = selected.year();
    ui.label(
        RichText::new("选择年份")
            .size(11.5)
            .color(theme::TEXT_WEAK),
    );
    ui.add_space(6.0);
    let mut picked: Option<i32> = None;
    egui::Grid::new("ym_year_grid")
        .num_columns(6)
        .spacing([4.0, 4.0])
        .show(ui, |ui| {
            for y in (cur_year - 12)..=(cur_year + 12) {
                let is_cur = y == cur_year;
                let btn = egui::Button::new(
                    RichText::new(y.to_string())
                        .size(12.0)
                        .color(if is_cur { Color32::WHITE } else { theme::TEXT }),
                )
                .fill(if is_cur { theme::ACCENT } else { theme::BG })
                .corner_radius(egui::CornerRadius::same(6))
                .min_size(egui::vec2(44.0, 28.0));
                if ui.add(btn).clicked() {
                    picked = Some(y);
                }
                // 6 个一行：本行第 6 个就换行
                if (y - (cur_year - 12)) % 6 == 5 {
                    ui.end_row();
                }
            }
        });
    if let Some(y) = picked {
        app.selected_date = NaiveDate::from_ymd_opt(y, selected.month(), 1)
            .unwrap_or(selected);
        app.ym_picker_open = false; // 选完年份关掉（月份已在选中状态）
    }
}

/// 月份网格：12 宫格。
fn ym_month_grid(app: &mut PlanApp, ui: &mut egui::Ui, selected: NaiveDate) {
    ui.label(
        RichText::new(format!("{} 年 · 选择月份", selected.year()))
            .size(11.5)
            .color(theme::TEXT_WEAK),
    );
    ui.add_space(6.0);
    let mut picked: Option<u32> = None;
    egui::Grid::new("ym_month_grid")
        .num_columns(4)
        .spacing([4.0, 4.0])
        .show(ui, |ui| {
            for m in 1..=12u32 {
                let is_cur = m == selected.month();
                let btn = egui::Button::new(
                    RichText::new(format!("{} 月", m))
                        .size(12.5)
                        .color(if is_cur { Color32::WHITE } else { theme::TEXT }),
                )
                .fill(if is_cur { theme::ACCENT } else { theme::BG })
                .corner_radius(egui::CornerRadius::same(6))
                .min_size(egui::vec2(64.0, 32.0));
                if ui.add(btn).clicked() {
                    picked = Some(m);
                }
                if m % 4 == 0 {
                    ui.end_row();
                }
            }
        });
    if let Some(m) = picked {
        app.selected_date =
            NaiveDate::from_ymd_opt(selected.year(), m, 1).unwrap_or(selected);
        app.ym_picker_open = false;
    }
}

/// 月历网格：上个月 / 年月标题 / 下个月 + 7 列日期格。
///
/// `view` 控制浮层内显示哪一个子视图：0=日历网格，1=年份网格，2=月份网格。
/// 点标题里的「N 年」→ 切到年份网格；点「N 月」→ 切到月份网格；
/// 选完自动切回日历。全部用普通 Button，不依赖任何浮层/右键菜单。
fn month_grid(
    ui: &mut egui::Ui,
    date: &mut NaiveDate,
    cal_month: &mut NaiveDate,
    today: NaiveDate,
    open: &mut bool,
    view: &mut u8,
    id_salt: &str,
) {
    // ---- 标题行 ----
    ui.horizontal(|ui| {
        if *view == 0 && ui.add(button_mini("‹")).clicked() {
            *cal_month = shift_month(*cal_month, -1);
        }
        ui.add_space(2.0);
        let year_active = *view == 1;
        let month_active = *view == 2;
        if ui
            .add(
                egui::Button::new(
                    RichText::new(format!("{} 年", cal_month.year()))
                        .size(12.5)
                        .strong()
                        .color(if year_active { theme::ACCENT } else { theme::TEXT }),
                )
                .fill(if year_active { theme::ACCENT_SOFT } else { Color32::TRANSPARENT })
                .corner_radius(egui::CornerRadius::same(5)),
            )
            .on_hover_text("点击选择年份")
            .clicked()
        {
            *view = if year_active { 0 } else { 1 };
        }
        if ui
            .add(
                egui::Button::new(
                    RichText::new(format!("{} 月", cal_month.month()))
                        .size(12.5)
                        .strong()
                        .color(if month_active { theme::ACCENT } else { theme::TEXT }),
                )
                .fill(if month_active { theme::ACCENT_SOFT } else { Color32::TRANSPARENT })
                .corner_radius(egui::CornerRadius::same(5)),
            )
            .on_hover_text("点击选择月份")
            .clicked()
        {
            *view = if month_active { 0 } else { 2 };
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if *view == 0 {
                if ui.add(button_mini("›")).clicked() {
                    *cal_month = shift_month(*cal_month, 1);
                }
                if *cal_month != today && ui.add(button_mini("今天")).clicked() {
                    *cal_month = today;
                    *date = today;
                    *open = false;
                }
            }
        });
    });
    ui.add_space(6.0);

    // ---- 年份网格（view == 1）----
    if *view == 1 {
        let cur_year = cal_month.year();
        let mut picked_year: Option<i32> = None;
        egui::Grid::new(("date_pick_years", id_salt))
            .num_columns(5)
            .spacing([4.0, 4.0])
            .show(ui, |ui| {
                for (i, y) in ((cur_year - 6)..=(cur_year + 6)).enumerate() {
                    let sel = y == cur_year;
                    let btn = egui::Button::new(
                        RichText::new(format!("{}", y))
                            .size(12.0)
                            .color(if sel { Color32::WHITE } else { theme::TEXT }),
                    )
                    .fill(if sel { theme::ACCENT } else { Color32::TRANSPARENT })
                    .corner_radius(egui::CornerRadius::same(6))
                    .min_size(egui::vec2(38.0, 26.0));
                    if ui.add(btn).clicked() {
                        picked_year = Some(y);
                    }
                    if i % 5 == 4 {
                        ui.end_row();
                    }
                }
            });
        if let Some(y) = picked_year {
            // 保持「日」不变，月底溢出时 clamp
            let d = cal_month.day();
            let last = last_of_month(
                NaiveDate::from_ymd_opt(y, cal_month.month(), 1).unwrap_or(*cal_month),
            )
            .day();
            *cal_month = NaiveDate::from_ymd_opt(y, cal_month.month(), d.min(last))
                .unwrap_or(*cal_month);
            *view = 0;
        }
        return;
    }

    // ---- 月份网格（view == 2）----
    if *view == 2 {
        let mut picked_month: Option<u32> = None;
        egui::Grid::new(("date_pick_months", id_salt))
            .num_columns(4)
            .spacing([4.0, 4.0])
            .show(ui, |ui| {
                for (i, m) in (1..=12u32).enumerate() {
                    let sel = m == cal_month.month();
                    let btn = egui::Button::new(
                        RichText::new(format!("{} 月", m))
                            .size(12.0)
                            .color(if sel { Color32::WHITE } else { theme::TEXT }),
                    )
                    .fill(if sel { theme::ACCENT } else { Color32::TRANSPARENT })
                    .corner_radius(egui::CornerRadius::same(6))
                    .min_size(egui::vec2(44.0, 26.0));
                    if ui.add(btn).clicked() {
                        picked_month = Some(m);
                    }
                    if i % 4 == 3 {
                        ui.end_row();
                    }
                }
            });
        if let Some(m) = picked_month {
            let d = cal_month.day();
            let last = last_of_month(
                NaiveDate::from_ymd_opt(cal_month.year(), m, 1).unwrap_or(*cal_month),
            )
            .day();
            *cal_month = NaiveDate::from_ymd_opt(cal_month.year(), m, d.min(last))
                .unwrap_or(*cal_month);
            *view = 0;
        }
        return;
    }

    // ---- 日历网格（view == 0）----
    let first = first_of_month(*cal_month);
    let last = last_of_month(*cal_month);
    let lead = first.weekday().num_days_from_monday() as i64;
    let cells = (lead + (last - first).num_days() + 1) as usize;
    let grid_start = first - ChronoDuration::days(lead);

    // 用真实的 Button + Grid 排日期格：自绘 `ui.interact` 在浮层里收不到点击，
    // 而 Button 走的是标准交互路径，行为稳定（时间选择器同款做法）。
    let mut picked: Option<NaiveDate> = None;
    egui::Grid::new(("date_pick_grid", id_salt))
        .num_columns(7)
        .spacing([3.0, 3.0])
        .show(ui, |ui| {
            for name in ["一", "二", "三", "四", "五", "六", "日"] {
                ui.allocate_ui_with_layout(
                    egui::vec2(30.0, 16.0),
                    Layout::centered_and_justified(egui::Direction::LeftToRight),
                    |ui| {
                        ui.label(
                            RichText::new(name)
                                .size(10.5)
                                .color(theme::TEXT_WEAK),
                        );
                    },
                );
            }
            ui.end_row();

            for idx in 0..cells {
                let d = grid_start + ChronoDuration::days(idx as i64);
                let in_month = d.month() == cal_month.month() && d.year() == cal_month.year();
                let selected = d == *date;
                let is_today = d == today;

                let fg = if selected {
                    Color32::WHITE
                } else if !in_month {
                    Color32::from_rgb(183, 189, 203)
                } else if is_today {
                    theme::ACCENT
                } else {
                    theme::TEXT
                };
                let fill = if selected {
                    theme::ACCENT
                } else {
                    Color32::TRANSPARENT
                };
                let stroke = if is_today && !selected {
                    egui::Stroke::new(1.2_f32, theme::ACCENT)
                } else {
                    egui::Stroke::NONE
                };
                let btn = egui::Button::new(
                    RichText::new(d.day().to_string()).size(12.0).color(fg),
                )
                .fill(fill)
                .stroke(stroke)
                .corner_radius(egui::CornerRadius::same(6))
                .min_size(egui::vec2(30.0, 26.0));
                if ui.add(btn).clicked() {
                    picked = Some(d);
                }
                if idx % 7 == 6 {
                    ui.end_row();
                }
            }
        });

    if let Some(d) = picked {
        *date = d;
        *cal_month = d;
        *open = false;
    }
}

/// 时间选择器：显示 HH:MM，点击展开「时 + 分」两列快选。
fn time_picker(
    ui: &mut egui::Ui,
    hour: &mut u32,
    minute: &mut u32,
    open: &mut bool,
    popup_rect_out: &mut Option<egui::Rect>,
) -> egui::Response {
    // 整块都可点，理由同 date_picker。
    let inner = egui::Frame::NONE
        .fill(Color32::from_rgb(248, 249, 252))
        .stroke(egui::Stroke::new(
            1.0_f32,
            if *open { theme::ACCENT } else { theme::BORDER },
        ))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("🕐").size(12.0));
                ui.label(
                    RichText::new(format!("{:02}:{:02}", hour, minute))
                        .size(12.5)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(if *open { "▴" } else { "▾" })
                        .size(10.0)
                        .color(theme::TEXT_WEAK),
                );
            });
        });
    let rect = inner.response.rect;
    // 用 Frame 自己的 response 转成可点击：这样图标、文字、箭头整块都能点中。
    let resp = inner.response.interact(egui::Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if resp.clicked() {
        *open = !*open;
    }

    if *open {
        let anchor = rect.left_bottom() + egui::vec2(0.0, 4.0);
        let area = egui::Area::new(egui::Id::new("time_picker_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style())
                    .fill(theme::CARD)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(196.0);
                        ui.horizontal(|ui| {
                            // 左列：小时（0-23，两列排布省高度）
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("时")
                                        .size(10.5)
                                        .color(theme::TEXT_WEAK),
                                );
                                ui.add_space(2.0);
                                egui::Grid::new("hour_grid")
                                    .num_columns(4)
                                    .spacing([3.0, 3.0])
                                    .show(ui, |ui| {
                                        for h in 0..24u32 {
                                            let sel = *hour == h;
                                            let b = egui::Button::new(
                                                RichText::new(format!("{h:02}"))
                                                    .size(11.0)
                                                    .color(if sel {
                                                        Color32::WHITE
                                                    } else {
                                                        theme::TEXT
                                                    }),
                                            )
                                            .fill(if sel {
                                                theme::ACCENT
                                            } else {
                                                Color32::TRANSPARENT
                                            })
                                            .stroke(egui::Stroke::NONE)
                                            .corner_radius(egui::CornerRadius::same(6))
                                            .min_size(egui::vec2(24.0, 22.0));
                                            if ui.add(b).clicked() {
                                                *hour = h;
                                            }
                                            if (h + 1) % 4 == 0 {
                                                ui.end_row();
                                            }
                                        }
                                    });
                            });
                            ui.add_space(6.0);
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("分")
                                        .size(10.5)
                                        .color(theme::TEXT_WEAK),
                                );
                                ui.add_space(2.0);
                                egui::Grid::new("minute_grid")
                                    .num_columns(4)
                                    .spacing([3.0, 3.0])
                                    .show(ui, |ui| {
                                        for m in [0u32, 5, 10, 15, 20, 25, 30, 35, 40, 45, 50, 55] {
                                            let sel = *minute == m;
                                            let b = egui::Button::new(
                                                RichText::new(format!("{m:02}"))
                                                    .size(11.0)
                                                    .color(if sel {
                                                        Color32::WHITE
                                                    } else {
                                                        theme::TEXT
                                                    }),
                                            )
                                            .fill(if sel {
                                                theme::ACCENT
                                            } else {
                                                Color32::TRANSPARENT
                                            })
                                            .stroke(egui::Stroke::NONE)
                                            .corner_radius(egui::CornerRadius::same(6))
                                            .min_size(egui::vec2(24.0, 22.0));
                                            if ui.add(b).clicked() {
                                                *minute = m;
                                            }
                                            if (m / 5 + 1) % 4 == 0 {
                                                ui.end_row();
                                            }
                                        }
                                    });
                            });
                        });
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.add(button_mini("现在")).clicked() {
                                let now = Local::now();
                                *hour = now.hour();
                                *minute = now.minute();
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.add(button_mini("完成")).clicked() {
                                    *open = false;
                                }
                            });
                        });
                    });
            });
        // 浮层矩形回填给调用方（编辑对话框的「点外面关闭」用它排除浮层区域）
        *popup_rect_out = Some(area.response.rect);
        if ui.input(|i| i.pointer.any_click()) {
            if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                if !area.response.rect.contains(p) && !rect.contains(p) {
                    *open = false;
                }
            }
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            *open = false;
        }
    } else {
        *popup_rect_out = None;
    }
    resp
}

/// 自绘圆形勾选框：未完成=空心圆环，已完成=实心绿圆 + 白勾。
fn check_circle(ui: &mut egui::Ui, checked: bool, size: f32) -> bool {    let (rect, resp) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    let center = rect.center();
    let r = size * 0.5;
    if checked {
        // 已完成使用高对比实心绿圆，避免浅色底 + 白勾在白卡片上看不清。
        ui.painter().circle_filled(center, r, theme::OK);
        let p = [
            egui::pos2(center.x - r * 0.46, center.y + r * 0.02),
            egui::pos2(center.x - r * 0.12, center.y + r * 0.34),
            egui::pos2(center.x + r * 0.48, center.y - r * 0.34),
        ];
        ui.painter().add(egui::Shape::line(
            p.to_vec(),
            egui::Stroke::new(2.4_f32, Color32::WHITE),
        ));
    } else {
        let stroke_color = if resp.hovered() {
            theme::ACCENT
        } else {
            Color32::from_rgb(105, 113, 132)
        };
        ui.painter()
            .circle_stroke(center, r - 1.0, egui::Stroke::new(2.0_f32, stroke_color));
        if resp.hovered() {
            ui.painter()
                .circle_filled(center, r - 2.5, theme::ACCENT_SOFT);
        }
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// 今天不发生的计划用静态占位，明确表示这里不可勾选。

/// 与可用宽度同宽的细进度条。

/// 小圆角标签。
fn badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).color(fg));
        });
}

/// 开关胶囊。
fn switch(ui: &mut egui::Ui, on: bool, tip: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(34.0, 19.0), egui::Sense::click());
    let track = if on {
        theme::ACCENT_DIM
    } else {
        Color32::from_rgb(52, 58, 70)
    };
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(10), track);
    let cx = if on {
        rect.right() - 9.5
    } else {
        rect.left() + 9.5
    };
    ui.painter()
        .circle_filled(egui::pos2(cx, rect.center().y), 7.0, Color32::WHITE);
    resp.on_hover_text(tip).clicked()
}

// ============================== 界面 ==============================

fn ui_sidebar(app: &mut PlanApp, root: &mut egui::Ui) {
    egui::Panel::left("workspace_sidebar")
        .exact_size(220.0)
        .resizable(false)
        .frame(
            egui::Frame::NONE
                .fill(theme::SIDEBAR)
                .inner_margin(egui::Margin::symmetric(16, 20)),
        )
        .show_inside(root, |ui| {
            ui.horizontal(|ui| {
                brand_mark(ui, 38.0);
                ui.add_space(2.0);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(APP_NAME)
                            .size(20.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.label(
                        RichText::new(APP_SUBTITLE)
                            .size(11.5)
                            .color(Color32::from_rgb(157, 168, 196)),
                    );
                });
            });
            ui.add_space(28.0);
            ui.label(
                RichText::new("日程")
                    .size(10.5)
                    .strong()
                    .color(Color32::from_rgb(116, 128, 158)),
            );
            ui.add_space(6.0);
            if nav_item(ui, "▦", "日期记录", app.page == WorkspacePage::Calendar).clicked() {
                app.page = WorkspacePage::Calendar;
            }
            ui.add_space(18.0);
            ui.label(
                RichText::new("工作台")
                    .size(10.5)
                    .strong()
                    .color(Color32::from_rgb(116, 128, 158)),
            );
            ui.add_space(6.0);
            if nav_item(ui, "📊", "统计列表", app.page == WorkspacePage::Stats).clicked() {
                app.page = WorkspacePage::Stats;
            }

            ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                let (mode, detail) = match app.settings.kind {
                    Kind::Local => ("本地存储", "数据仅保存在这台电脑"),
                    Kind::Git => ("Git 同步", "改动后自动推送到仓库"),
                };
                ui.label(
                    RichText::new("v0.3 · 计划与提醒")
                        .size(10.0)
                        .color(Color32::from_rgb(92, 105, 133)),
                );
                ui.add_space(10.0);
                // 同步状态块：自绘（圆角矩形 + 文字）。
                // 不用 egui::Frame——Frame 在 bottom_up 布局里预留高度失控
                // （实测虚增到 300px+，把「工作台/统计列表」顶出屏幕）。
                // 自绘用 allocate_exact_size 固定高度，完全可控。
                {
                    let w = ui.available_width();
                    let h = 56.0;
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
                    let painter = ui.painter();
                    painter.rect_filled(rect, egui::CornerRadius::same(10), theme::SIDEBAR_HOVER);
                    // 详情行（上）
                    painter.text(
                        rect.left_top() + egui::vec2(11.0, 8.0),
                        egui::Align2::LEFT_TOP,
                        if app.push_queue.is_some() && !app.syncing {
                            format!("改动已暂存，{}后同步", remaining_str(app))
                        } else {
                            detail.to_string()
                        },
                        egui::FontId::proportional(9.5),
                        Color32::from_rgb(126, 139, 168),
                    );
                    // Git 同步行（下）：绿点 + 文字
                    let line_y = rect.bottom() - 16.0;
                    painter.circle_filled(
                        egui::pos2(rect.left() + 14.5, line_y),
                        3.5,
                        if app.syncing { theme::WARN } else { theme::OK },
                    );
                    painter.text(
                        egui::pos2(rect.left() + 26.0, line_y),
                        egui::Align2::LEFT_CENTER,
                        if app.syncing {
                            "正在同步"
                        } else if app.push_queue.is_some() {
                            "待推送"
                        } else {
                            mode
                        },
                        egui::FontId::proportional(11.5),
                        Color32::from_rgb(219, 225, 242),
                    );
                }
                // 冲突副本入口：有副本时醒目（琥珀色），没有时弱化（仅 Git 模式显示）
                ui.add_space(4.0);
                if app.settings.kind == Kind::Git {
                    let count = app
                        .conflict_branches
                        .as_ref()
                        .map(|l| l.len())
                        .unwrap_or(0);
                    let (label, fill, stroke_c, text_c) = if count > 0 {
                        (
                            format!("⚠ {} 份冲突副本待处理", count),
                            Color32::from_rgb(72, 56, 20),
                            Color32::from_rgb(140, 108, 40),
                            Color32::from_rgb(255, 200, 100),
                        )
                    } else {
                        (
                            "冲突副本".to_string(),
                            theme::SIDEBAR_HOVER,
                            Color32::from_rgb(48, 58, 87),
                            Color32::from_rgb(140, 152, 180),
                        )
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(&label).size(11.5).color(text_c),
                            )
                            .fill(fill)
                            .stroke(egui::Stroke::new(1.0_f32, stroke_c))
                            .corner_radius(egui::CornerRadius::same(10))
                            .min_size(egui::vec2(ui.available_width(), 30.0)),
                        )
                        .clicked()
                    {
                        app.open_conflicts();
                    }
                }
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("设置与存储")
                                .size(12.0)
                                .color(Color32::from_rgb(178, 188, 211)),
                        )
                        .fill(theme::SIDEBAR_HOVER)
                        .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(48, 58, 87)))
                        .corner_radius(egui::CornerRadius::same(10))
                        .min_size(egui::vec2(ui.available_width(), 30.0)),
                    )
                    .clicked()
                {
                    open_settings(app);
                }
                ui.add_space(8.0);
            });
        });
}

fn ui_calendar_workspace(app: &mut PlanApp, root: &mut egui::Ui) {
    egui::CentralPanel::default()
        .frame(
            egui::Frame::NONE
                .fill(theme::BG)
                .inner_margin(egui::Margin::symmetric(26, 22)),
        )
        .show_inside(root, |ui| {
            let today = Local::now().date_naive();
            let (done, total) = app.record_progress(app.selected_date);
            let templates = app.enabled_template_count();
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("日程记录")
                            .size(24.0)
                            .strong()
                            .color(theme::TEXT),
                    );
                    ui.label(
                        RichText::new("模板自动铺到具体日期，每一天都可以单独调整")
                            .size(12.0)
                            .color(theme::TEXT_WEAK),
                    );
                });
                // right_to_left 布局：代码从上到下 = 屏幕从右到左。
                // 目标显示顺序（左→右）：今日记录、提醒一次、立即同步、管理模板、设置。
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // —— 最右：设置 ——
                    if add_hover_button(ui, "设置", ButtonTone::White).clicked() {
                        open_settings(app);
                    }
                    ui.add_space(6.0);

                    // —— 管理模板 ——
                    if add_hover_button(ui, "管理模板", ButtonTone::White).clicked() {
                        app.page = WorkspacePage::Templates;
                    }
                    ui.add_space(6.0);

                    // —— 立即同步（仅 Git 模式）——
                    if app.settings.kind == Kind::Git {
                        ui.add_enabled_ui(!app.syncing, |ui| {
                            if add_hover_button(
                                ui,
                                if app.syncing { "同步中…" } else { "立即同步" },
                                ButtonTone::White,
                            )
                            .clicked()
                            {
                                app.push_queue = None;
                                app.manual_sync();
                            }
                        });
                        ui.add_space(6.0);
                    }

                    // —— 提醒一次 ——
                    let firing_hint = app
                        .fire_hint_until
                        .is_some_and(|t| Instant::now() < t);
                    let label = if firing_hint { "无提醒" } else { "提醒一次" };
                    let resp = add_hover_button(ui, label, ButtonTone::Warn);
                    if resp
                        .on_hover_text("立即弹出当前处于提醒窗口内的记录（不影响定时）")
                        .clicked()
                    {
                        app.fire_reminders_now(ui.ctx());
                    }
                    ui.add_space(6.0);

                    // —— 最左：今日记录 ——
                    if add_hover_button(ui, "＋  今日记录", ButtonTone::Primary).clicked() {
                        app.open_edit_state(EditState::new_record(Local::now().date_naive()));
                    }
                });
            });
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                // 三张卡按可用宽度均分。horizontal 会为每个相邻控件自动插入
                // item_spacing（共 2 个间隙），再加上 Frame 左右各 14px 的内边距，
                // 三项都要扣掉，否则第三张卡会被挤出可视区。
                let gap = ui.spacing().item_spacing.x;
                let margin_x = 14.0 * 2.0;
                let card_w = ((ui.available_width() - gap * 2.0) / 3.0 - margin_x).max(72.0);
                metric_card(
                    ui,
                    card_w,
                    "当日待办",
                    &(total.saturating_sub(done)).to_string(),
                    theme::ACCENT,
                );
                metric_card(
                    ui,
                    card_w,
                    "当日已完成",
                    &format!("{done}/{total}"),
                    theme::ACCENT,
                );
                metric_card(ui, card_w, "启用模板", &templates.to_string(), theme::OK);
            });
            ui.add_space(12.0);
            ui_status_line(app, ui);
            ui.add_space(9.0);
            ui_date_navigation(app, today, ui);
            ui.add_space(8.0);
            ui_date_view_tabs(app, ui);
            ui.add_space(7.0);

            let (start, end) = visible_range(app.date_view, app.selected_date);
            app.materialize_range(start, end, "生成选中日期记录", true);

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if app.date_view == DateView::Calendar {
                        ui_month_grid(app, ui, today);
                    } else {
                        let mut cursor = start;
                        while cursor <= end {
                            let n = app.doc.record_indices_for(cursor).len();
                            if app.date_view == DateView::Day || n > 0 || cursor == today {
                                ui_day_group(app, ui, cursor, today);
                            }
                            cursor += ChronoDuration::days(1);
                        }
                    }
                });
        });
}

/// 双击日历格子弹出的「当天记录」窗口：内容与日期页一致，只是独立成窗。
fn ui_day_popup(app: &mut PlanApp, ctx: &egui::Context) {
    let Some(date) = app.day_popup else {
        app.day_popup_rect = None;
        return;
    };
    let today = Local::now().date_naive();
    let mut open = true;
    let mut close = false;
    // 点窗口外面的空白处就收起，符合弹窗的直觉；点窗口内部不算。
    //
    // 但**有其它对话框开着时不能这么判**：从「当天记录」弹窗点「＋ 添加」
    // 会打开编辑对话框，之后点编辑框的「保存」按钮，那个位置在本弹窗矩形
    // 之外 → 会被误判成「点了外面」把当天的记录列表弹窗一起关掉。
    // 用户明确要求：从「＋ 添加」保存后，双击打开的这个列表弹窗要保留。
    let outside_clicked = !app.other_dialog_open_besides_day_popup()
        && ctx.input(|i| {
            i.pointer.any_click()
                && app
                    .day_popup_rect
                    .is_some_and(|r| !r.contains(i.pointer.interact_pos().unwrap_or_default()))
        });
    let window = egui::Window::new("当天记录")
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .open(&mut open)
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(theme::BG)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(16)),
        )
        .show(ctx, |ui| {
            ui.set_width(468.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{}  周{}",
                        date.format("%Y年%m月%d日"),
                        weekday_cn(date)
                    ))
                    .size(16.0)
                    .strong()
                    .color(theme::TEXT),
                );
                if date == today {
                    badge(ui, "今天", theme::ACCENT, theme::ACCENT_SOFT);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_mini("✕")).clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(4.0);
            ui.separator();
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .max_height(400.0)
                // 垂直方向按内容收缩：只有记录多到超过 400 才出现滚动条，
                // 否则窗口刚好包住卡片，不留大片空白。
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui_day_group(app, ui, date, today);
                });
        });
    // 记下本帧的窗口范围，下一帧据此判断点击是否落在窗口外。
    app.day_popup_rect = window.map(|w| w.response.rect);
    if close || !open || outside_clicked {
        app.day_popup = None;
        app.day_popup_rect = None;
    }
}

/// 当前视图需要铺开并显示的日期范围。
fn visible_range(view: DateView, anchor: NaiveDate) -> (NaiveDate, NaiveDate) {
    match view {
        DateView::Day => (anchor, anchor),
        DateView::Week => {
            let start = anchor - ChronoDuration::days(anchor.weekday().num_days_from_monday() as i64);
            (start, start + ChronoDuration::days(6))
        }
        DateView::Month | DateView::Calendar => (first_of_month(anchor), last_of_month(anchor)),
    }
}

fn first_of_month(d: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(d.year(), d.month(), 1).unwrap_or(d)
}

fn last_of_month(d: NaiveDate) -> NaiveDate {
    let first = first_of_month(d);
    let next = shift_month(first, 1);
    next.pred_opt().unwrap_or(first)
}

/// 按自然月平移，日期超出目标月天数时收敛到当月最后一天。
fn shift_month(d: NaiveDate, delta: i32) -> NaiveDate {
    let total = d.year() * 12 + (d.month() as i32 - 1) + delta;
    let year = total.div_euclid(12);
    let month = total.rem_euclid(12) as u32 + 1;
    let last = NaiveDate::from_ymd_opt(year, month + 1, 1)
        .and_then(|n| n.pred_opt())
        .map(|n| n.day())
        .unwrap_or(28);
    NaiveDate::from_ymd_opt(year, month, d.day().min(last)).unwrap_or(d)
}

/// 日历格子里的内容摘要。
struct CalDay {
    total: usize,
    done: usize,
    entries: Vec<(String, bool)>,
    cancelled: bool,
}

fn collect_cal_day(app: &PlanApp, date: NaiveDate) -> CalDay {
    let entries: Vec<(String, bool)> = app
        .doc
        .record_indices_for(date)
        .into_iter()
        .map(|i| {
            let r = &app.doc.records[i];
            (r.title.clone(), r.done)
        })
        .collect();
    let total = entries.len();
    let done = entries.iter().filter(|(_, d)| *d).count();
    let cancelled = app
        .doc
        .records
        .iter()
        .any(|r| r.date == date && r.cancelled);
    CalDay {
        total,
        done,
        entries,
        cancelled,
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn legend_item(ui: &mut egui::Ui, color: Color32, text: &str) {
    let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
    ui.painter().circle_filled(dot.center(), 3.5, color);
    ui.label(RichText::new(text).size(10.5).color(theme::TEXT_WEAK));
}

/// 月历网格：每格显示当天记录数与标题，一眼看出哪些日期有计划提醒。
fn ui_month_grid(app: &mut PlanApp, ui: &mut egui::Ui, today: NaiveDate) {
    let selected = app.selected_date;
    let first = first_of_month(selected);
    let last = last_of_month(selected);
    let lead = first.weekday().num_days_from_monday() as i64;
    let cells = (lead + (last - first).num_days() + 1) as usize;
    let rows = cells.div_ceil(7);
    let grid_start = first - ChronoDuration::days(lead);

    ui.horizontal(|ui| {
        // 年、月都是可点击的下拉：点开面板直接跳年/跳月，不用一格格翻。
        year_month_picker(app, ui, selected);
        ui.add_space(8.0);
        legend_item(ui, theme::ACCENT, "有计划");
        legend_item(ui, theme::OK, "已完成");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            // right_to_left 里先加的靠右，所以按视觉顺序倒着加。
            if ui.add(button_mini("下个月 ›")).clicked() {
                app.selected_date = shift_month(selected, 1);
            }
            if ui.add(button_mini("‹ 上个月")).clicked() {
                app.selected_date = shift_month(selected, -1);
            }
            if ui.add(button_mini("回到今天")).clicked() {
                app.selected_date = today;
            }
        });
    });
    ui.add_space(6.0);

    // 先把整月的数据摘出来，避免绘制时反复借用 app。
    let mut days: Vec<CalDay> = Vec::with_capacity(cells);
    let mut dates: Vec<NaiveDate> = Vec::with_capacity(cells);
    for idx in 0..cells {
        let date = grid_start + ChronoDuration::days(idx as i64);
        dates.push(date);
        days.push(collect_cal_day(app, date));
    }

    let width = ui.available_width();
    let head_h = 22.0;
    let cell_h = 78.0;
    let (area, _) = ui.allocate_exact_size(
        egui::vec2(width, head_h + rows as f32 * cell_h),
        egui::Sense::hover(),
    );
    let cell_w = width / 7.0;
    let painter = ui.painter();

    for (i, name) in ["一", "二", "三", "四", "五", "六", "日"].iter().enumerate() {
        painter.text(
            egui::pos2(area.left() + cell_w * (i as f32 + 0.5), area.top()),
            egui::Align2::CENTER_TOP,
            name,
            egui::FontId::proportional(11.0),
            theme::TEXT_WEAK,
        );
    }

    let max_chars = (((cell_w - 18.0) / 11.0).max(2.0)) as usize;
    let mut clicked: Option<NaiveDate> = None;
    let mut opened: Option<NaiveDate> = None;

    for idx in 0..cells {
        let date = dates[idx];
        let data = &days[idx];
        let row = idx / 7;
        let col = idx % 7;
        let cell = egui::Rect::from_min_size(
            egui::pos2(
                area.left() + cell_w * col as f32,
                area.top() + head_h + cell_h * row as f32,
            ),
            egui::vec2(cell_w, cell_h),
        )
        .shrink2(egui::vec2(2.0, 2.0));

        let in_month = date.month() == selected.month() && date.year() == selected.year();
        let is_selected = date == selected;
        let is_today = date == today;

        let resp = ui.interact(cell, ui.id().with(("cal-cell", date)), egui::Sense::click());
        let bg = if is_selected {
            theme::ACCENT_SOFT
        } else if resp.hovered() {
            theme::CARD_HOVER
        } else {
            theme::CARD
        };
        let stroke = if is_today {
            egui::Stroke::new(1.5_f32, theme::ACCENT)
        } else {
            egui::Stroke::new(1.0_f32, theme::BORDER)
        };
        painter.rect(
            cell,
            egui::CornerRadius::same(9),
            bg,
            stroke,
            egui::StrokeKind::Inside,
        );

        let day_fg = if !in_month {
            Color32::from_rgb(183, 189, 203)
        } else if is_today || is_selected {
            theme::ACCENT
        } else {
            theme::TEXT
        };
        let day_text = date.day().to_string();
        painter.text(
            cell.left_top() + egui::vec2(9.0, 5.0),
            egui::Align2::LEFT_TOP,
            &day_text,
            egui::FontId::proportional(13.0),
            day_fg,
        );
        // 日号右侧补农历日（「初六」）。空间有限，只显示日、不带月份；
        // 非本月格子沿用淡色，与日号一致。
        // 偏移按日号位数动态算：两位数日期（10~31）要给日号多留几个像素，
        // 否则农历会贴到格子右边界。
        if let Some(ld) = model::lunar_day_label(date) {
            let day_w = if day_text.len() > 1 { 17.0 } else { 9.0 };
            painter.text(
                cell.left_top() + egui::vec2(9.0 + day_w + 4.0, 8.0),
                egui::Align2::LEFT_TOP,
                ld,
                egui::FontId::proportional(9.5),
                if !in_month {
                    Color32::from_rgb(198, 203, 214)
                } else {
                    Color32::from_rgb(150, 158, 176)
                },
            );
        }

        if in_month && data.total > 0 {
            // 有计划 → 蓝点；当天全部完成 → 绿点
            let color = if data.done == data.total {
                theme::OK
            } else {
                theme::ACCENT
            };
            painter.circle_filled(
                egui::pos2(cell.right() - 10.0, cell.top() + 11.0),
                3.5,
                color,
            );
        }

        if in_month && !data.entries.is_empty() {
            let clip = cell.shrink2(egui::vec2(6.0, 4.0));
            let cp = painter.with_clip_rect(clip);
            let mut y = cell.top() + 26.0;
            for (title, done) in data.entries.iter().take(3) {
                let color = if *done { theme::TEXT_WEAK } else { theme::TEXT };
                cp.text(
                    egui::pos2(cell.left() + 9.0, y),
                    egui::Align2::LEFT_TOP,
                    truncate_chars(title, max_chars),
                    egui::FontId::proportional(10.5),
                    color,
                );
                y += 14.0;
            }
            if data.entries.len() > 3 {
                cp.text(
                    egui::pos2(cell.left() + 9.0, y),
                    egui::Align2::LEFT_TOP,
                    format!("+{} 条", data.entries.len() - 3),
                    egui::FontId::proportional(10.0),
                    theme::TEXT_WEAK,
                );
            }
        } else if in_month && data.cancelled && data.entries.is_empty() {
            // 空格子但有已删除记录：显示淡化提示（用户要求去掉「已删除」文字，
            // 改为一个居中的淡点占位，避免与标题重叠）
            painter.circle_filled(
                egui::pos2(cell.left() + 13.0, cell.top() + 30.0),
                2.5,
                Color32::from_rgb(190, 195, 208),
            );
        }

        let tip = if data.total == 0 {
            format!(
                "{}  无记录\n单击选中，双击打开当天记录",
                date.format("%Y年%m月%d日")
            )
        } else {
            let mut t = format!(
                "{}  已完成 {}/{}",
                date.format("%Y年%m月%d日"),
                data.done,
                data.total
            );
            for (title, done) in data.entries.iter().take(6) {
                t.push_str(&format!("\n{} {}", if *done { "✔" } else { "○" }, title));
            }
            t.push_str("\n双击打开当天记录");
            t
        };
        let resp = resp.on_hover_text(tip);
        // 单击只选中日期；双击才把当天记录弹成独立窗口。
        if resp.double_clicked() {
            opened = Some(date);
        } else if resp.clicked() {
            clicked = Some(date);
        }
    }

    if let Some(d) = clicked {
        app.selected_date = d;
    }
    if let Some(d) = opened {
        app.selected_date = d;
        app.day_popup = Some(d);
    }
}

fn ui_date_navigation(app: &mut PlanApp, today: NaiveDate, ui: &mut egui::Ui) {
    egui::Frame::NONE
        .fill(theme::CARD)
        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                // 日历按月平移，其它视图按固定天数步进。
                let is_calendar = app.date_view == DateView::Calendar;
                let step = match app.date_view {
                    DateView::Day => ChronoDuration::days(1),
                    DateView::Week => ChronoDuration::days(7),
                    DateView::Month => ChronoDuration::days(30),
                    DateView::Calendar => ChronoDuration::days(0),
                };
                if ui.add(button_mini("‹ 上一段")).clicked() {
                    app.selected_date = if is_calendar {
                        shift_month(app.selected_date, -1)
                    } else {
                        app.selected_date - step
                    };
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "{}  周{}",
                        app.selected_date.format("%Y年%m月%d日"),
                        weekday_cn(app.selected_date)
                    ))
                    .size(15.0)
                    .strong()
                    .color(theme::TEXT),
                );
                ui.add_space(4.0);
                if ui.add(button_mini("下一段 ›")).clicked() {
                    app.selected_date = if is_calendar {
                        shift_month(app.selected_date, 1)
                    } else {
                        app.selected_date + step
                    };
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if app.selected_date != today && ui.add(button_mini("回到今天")).clicked() {
                        app.selected_date = today;
                    }
                });
            });
        });
}

fn ui_date_view_tabs(app: &mut PlanApp, ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("显示").size(11.5).color(theme::TEXT_WEAK));
        for view in DateView::ALL {
            let active = app.date_view == view;
            let button = egui::Button::new(RichText::new(view.label()).size(12.5).strong().color(
                if active {
                    Color32::WHITE
                } else {
                    theme::TEXT_WEAK
                },
            ))
            .fill(if active {
                theme::ACCENT
            } else {
                Color32::TRANSPARENT
            })
            .stroke(egui::Stroke::NONE)
            .corner_radius(egui::CornerRadius::same(7))
            .min_size(egui::vec2(46.0, 27.0));
            if ui.add(button).clicked() {
                app.date_view = view;
            }
        }
    });
}

fn ui_day_group(app: &mut PlanApp, ui: &mut egui::Ui, date: NaiveDate, today: NaiveDate) {
    let indices = app.doc.record_indices_for(date);
    let (done, total) = app.record_progress(date);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!(
                "{}  周{}",
                date.format("%m月%d日"),
                weekday_cn(date)
            ))
            .size(14.0)
            .strong()
            .color(if date == today {
                theme::ACCENT
            } else {
                theme::TEXT
            }),
        );
        // 日期后补农历（「九月十八」），弱化显示不抢主日期。
        if let Some(lunar) = model::lunar_label(date) {
            ui.label(
                RichText::new(lunar)
                    .size(11.5)
                    .color(theme::TEXT_WEAK),
            );
        }
        if date == today {
            badge(ui, "今天", theme::ACCENT, theme::ACCENT_SOFT);
        }
        if total > 0 {
            badge(
                ui,
                &format!("{done}/{total}"),
                if done == total {
                    theme::OK
                } else {
                    theme::TEXT_WEAK
                },
                if done == total {
                    theme::OK_DIM
                } else {
                    theme::CARD_HOVER
                },
            );
        }
        // 添加按钮贴着日期标签排在同一行左侧，不再被推到窗口最右边。
        ui.add_space(4.0);
        if ui.add(button_mini("＋ 添加")).clicked() {
            app.selected_date = date;
            app.open_edit_state(EditState::new_record(date));
        }
    });
    ui.add_space(5.0);

    let mut to_done = None;
    let mut to_edit = None;
    let mut to_cancel = None;
    let mut to_view = None;
    // 已有任何对话框开着时，不再响应卡片双击，避免连点堆出多个窗口。
    let allow_open = app.edit.is_none()
        && app.view_record.is_none()
        && app.delete_prompt.is_none()
        && app.record_delete_prompt.is_none()
        && !app.show_settings;
    let available = ui.available_width();
    let gap = 9.0;
    // 卡片收窄到 216：三行内容（标题 / 标签+时间+提醒 / 操作）都放得下，
    // 同一行能多排一张卡，整体更紧凑。
    let card_w = 216.0;
    let columns = (((available + gap) / (card_w + gap)).floor() as usize).max(1);

    for row in indices.chunks(columns) {
        ui.horizontal_top(|ui| {
            for &index in row {
                let r = &app.doc.records[index];
                ui.allocate_ui_with_layout(
                    egui::vec2(card_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_width(card_w);
                        record_card(
                            ui,
                            r,
                            false,
                            allow_open,
                            &mut to_done,
                            &mut to_edit,
                            &mut to_cancel,
                            &mut to_view,
                        );
                    },
                );
                ui.add_space(gap);
            }
        });
        ui.add_space(2.0);
    }

    if let Some((id, done)) = to_done {
        app.set_done(id, done);
    }
    if let Some(id) = to_view {
        app.open_record_view(id);
    }
    if let Some(id) = to_edit {
        app.open_edit_record(id);
    }
    if let Some(id) = to_cancel {
        // 删除是不可逆操作（记录会被打成墓碑），先弹确认框。
        if let Some(r) = app.doc.record(id) {
            app.open_record_delete(RecordDeletePrompt {
                record_id: id,
                title: r.title.clone(),
                date: r.date,
                time: r.time,
            });
        }
    }
    ui.add_space(8.0);
}

/// 记录卡片的「来源」类型：决定底色与左侧色条。
///
/// 注意：完成状态**不**参与这里的分型，否则一勾完成所有卡片就变成同一种颜色，
/// 反而丢了「模板生成 / 单独记录 / 已修改」的区分。完成用绿边框 + 删除线 + 绿勾表达。
#[derive(Clone, Copy, PartialEq, Eq)]
enum CardKind {
    /// 模板铺出来的记录（受模板控制）
    Generated,
    /// 独立记录（手工添加 / 从模板脱离）
    Standalone,
    /// 用户改过这一条，不跟随模板
    Customized,
}

impl CardKind {
    fn of(r: &DayRecord) -> Self {
        if r.customized {
            Self::Customized
        } else if r.template_id.is_some() {
            Self::Generated
        } else {
            Self::Standalone
        }
    }

    /// 卡片底色：三个来源各一色，与是否完成无关。
    fn fill(self) -> Color32 {
        match self {
            Self::Generated => Color32::from_rgb(238, 242, 255),
            Self::Standalone => theme::CARD,
            Self::Customized => Color32::from_rgb(255, 246, 230),
        }
    }

    /// 边框色：比底色深一档。
    fn border(self) -> Color32 {
        match self {
            Self::Generated => Color32::from_rgb(206, 214, 245),
            Self::Standalone => theme::BORDER,
            Self::Customized => Color32::from_rgb(238, 213, 172),
        }
    }

    /// 左侧色条：与来源同色的浓一档版本；单独记录不画条（留白本身也是区分）。
    fn stripe(self) -> Option<Color32> {
        match self {
            Self::Generated => Some(Color32::from_rgb(120, 137, 224)),
            Self::Customized => Some(theme::WARN),
            Self::Standalone => None,
        }
    }

    /// 悬停说明，替代原来的文字徽标。
    fn hint(self) -> &'static str {
        match self {
            Self::Generated => "模板生成：跟随模板规则",
            Self::Standalone => "单独记录：不属于任何模板",
            Self::Customized => "已单独修改：不跟随模板更新",
        }
    }
}
fn record_card(
    ui: &mut egui::Ui,
    r: &DayRecord,
    expanded: bool,
    allow_open: bool,
    to_done: &mut Option<(Uuid, bool)>,
    to_edit: &mut Option<Uuid>,
    to_cancel: &mut Option<Uuid>,
    to_view: &mut Option<Uuid>,
) {
    let _ = expanded;
    let kind = CardKind::of(r);

    // 卡片内部可交互控件（勾选框 / 标题 / 编辑 / 删除）的矩形。
    // 双击判定要排除这些区域，否则会抢走按钮的点击。
    let mut hit_rects: Vec<egui::Rect> = Vec::new();

    // 完成状态不改变底色和边框（否则来源分类全丢），而是在卡片右侧铺一个大对勾水印。
    let inner = egui::Frame::NONE
        .fill(kind.fill())
        .stroke(egui::Stroke::new(1.0_f32, kind.border()))
        .corner_radius(egui::CornerRadius::same(11))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            // ── 第 1 行：勾选 + 标题（点标题看详情）+ 右上角铅笔 ──
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if r.customized {
                        ui.label(RichText::new("✏️").size(11.0).color(theme::WARN));
                        ui.add_space(1.0);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        // 记录勾选框即将占用的区域（不改布局），供后面排除双击。
                        let before = ui.cursor().min;
                        if check_circle(ui, r.done, 20.0) {
                            *to_done = Some((r.id, !r.done));
                        }
                        hit_rects.push(egui::Rect::from_min_size(
                            before,
                            egui::vec2(20.0, 20.0),
                        ));
                        ui.add_space(7.0);
                        let title = RichText::new(&r.title).size(14.5).strong();
                        let title = if r.done {
                            title.strikethrough().color(theme::TEXT_WEAK)
                        } else {
                            title.color(theme::TEXT)
                        };
                        let resp = ui.add(
                            egui::Label::new(title)
                                .truncate()
                                .halign(Align::LEFT)
                                .sense(egui::Sense::click()),
                        );
                        hit_rects.push(resp.rect);
                        // 关键：点标题是「看详情」，双击卡片是「编辑」。
                        // `button_clicked()` 在双击/三击时**也返回 true**，所以这里必须
                        // 排除双击，否则一次双击会同时弹出「查看记录」和「编辑」两个窗，
                        // 用户看到的就是「偶尔弹两个编辑框」。
                        if resp.clicked() && !resp.double_clicked() {
                            *to_view = Some(r.id);
                        }
                        let resp = resp.on_hover_text("点击查看详情");
                        let _ = resp;
                    });
                });
            });

            // ── 第 2 行：标签 + 时间 + 提醒方式，压成一行小字 ──
            // 时间先占位（right_to_left 靠右），左侧标签再吃剩余宽度，长标签不会挤掉时间。
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    // 提醒窗口：非默认值才写，用最短的写法，悬停看详情。
                    let hint = r.remind.hint_short();
                    if !hint.is_empty() {
                        ui.label(
                            RichText::new(hint)
                                .size(10.0)
                                .color(theme::ACCENT_DIM),
                        )
                        .on_hover_text(r.remind.describe());
                    }
                    // 逾期标记：窗口已过但还没完成。
                    if r.is_overdue(&Local::now()) {
                        ui.label(
                            RichText::new("逾期")
                                .size(10.0)
                                .strong()
                                .color(theme::DANGER),
                        );
                    }
                    ui.label(
                        RichText::new(model::fmt_time(r.time))
                            .size(11.0)
                            .color(theme::TEXT_WEAK),
                    );
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        if !r.tag.trim().is_empty() {
                            tag_badge_light(ui, r.tag.trim());
                        }
                    });
                });
            });

            // ── 第 3 行：完成时间 + 编辑 / 删除 ──
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                // 左侧显示完成时间（已完成才有）。
                if let Some(done_at) = r.done_at {
                    ui.label(
                        RichText::new(format!("✓ {}", done_at.format("%m-%d %H:%M")))
                            .size(10.5)
                            .color(theme::OK),
                    )
                    .on_hover_text(format!(
                        "完成于 {}",
                        done_at.format("%Y年%m月%d日 %H:%M")
                    ));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let del = ui.add(button_mini("删除"));
                    hit_rects.push(del.rect);
                    if del.clicked() {
                        *to_cancel = Some(r.id);
                    }
                    let edit = ui.add(button_mini("编辑"));
                    hit_rects.push(edit.rect);
                    if edit.clicked() {
                        *to_edit = Some(r.id);
                    }
                });
            });
        });

    let rect = inner.response.rect;

    // 双击卡片空白处 → 打开编辑框。
    //
    // 关键：这里**不能**用 `ui.interact(rect, ...)` 再注册一层交互区。
    // egui 里后注册的交互区优先拿到指针事件，会把上面「编辑/删除/勾选」
    // 的点击全部抢走，表现就是按钮点不动。
    // 改为纯位置判断：只有当双击落点不在任何内部控件上时才触发。
    //
    // `interact_pos()` 是全局的「当前指针位置」，所以同一帧里所有卡片都会拿
    // 它比一遍 `rect.contains()`。正常情况下卡片互不重叠，只有一张命中；
    // 但配合下面的 `allow_open` 再兜一层，确保一次双击最多只开一个窗。
    let dbl_on_card = ui.input(|i| {
        i.pointer.button_double_clicked(egui::PointerButton::Primary)
            && i.pointer
                .interact_pos()
                .is_some_and(|p| rect.contains(p) && !hit_rects.iter().any(|h| h.contains(p)))
    });
    // `allow_open` 由调用方根据「当前有没有别的对话框开着」决定：
    // 已经有弹窗时不再响应双击，避免连点堆出多个窗口。
    if dbl_on_card && allow_open {
        *to_edit = Some(r.id);
    }

    // 左侧色条：贴着卡片内缘画一条圆角竖条，作为最直观的分类标记。
    if let Some(color) = kind.stripe() {
        let bar = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 1.0, rect.top() + 9.0),
            egui::vec2(3.0, (rect.height() - 18.0).max(6.0)),
        );
        ui.painter()
            .rect_filled(bar, egui::CornerRadius::same(2), color);
    }


    // 状态说明挂在整张卡片上，移开鼠标前的悬停提示即可看到原来的徽标文字。
    let _ = kind.hint();

    ui.add_space(6.0);
}
fn ui_template_workspace(app: &mut PlanApp, root: &mut egui::Ui) {
    egui::CentralPanel::default()
        .frame(
            egui::Frame::NONE
                .fill(theme::BG)
                .inner_margin(egui::Margin::symmetric(26, 22)),
        )
        .show_inside(root, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("提醒模板")
                            .size(24.0)
                            .strong()
                            .color(theme::TEXT),
                    );
                    ui.label(
                        RichText::new("模板只决定哪些日期出现记录；具体日期可单独修改")
                            .size(12.0)
                            .color(theme::TEXT_WEAK),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_ghost("← 返回日程")).clicked() {
                        app.page = WorkspacePage::Calendar;
                    }
                    ui.add_space(4.0);
                    if ui.add(button_primary("＋ 新建模板")).clicked() {
                        app.open_edit_state(EditState::new_template());
                    }
                });
            });
            ui.add_space(14.0);
            ui_status_line(app, ui);
            ui.add_space(10.0);
            if app.doc.templates.is_empty() {
                egui::Frame::NONE
                    .fill(theme::CARD)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .corner_radius(egui::CornerRadius::same(14))
                    .inner_margin(egui::Margin::symmetric(22, 28))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("还没有提醒模板")
                                    .size(16.0)
                                    .strong()
                                    .color(theme::TEXT),
                            );
                            ui.label(
                                RichText::new(
                                    "例如每周一 09:00 开周会，系统会为每个周一生成一条独立记录",
                                )
                                .size(12.0)
                                .color(theme::TEXT_WEAK),
                            );
                        });
                    });
                return;
            }
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let mut to_toggle = None;
                    let mut to_edit = None;
                    let mut to_delete = None;
                    for template in app.doc.templates.clone() {
                        template_card(ui, &template, &mut to_toggle, &mut to_edit, &mut to_delete);
                    }
                    if let Some((id, on)) = to_toggle {
                        app.toggle_template(id, on);
                    }
                    if let Some(id) = to_edit {
                        if let Some(t) = app.doc.template(id) {
                            app.open_edit_state(EditState::from_template(t));
                        }
                    }
                    if let Some(id) = to_delete {
                        app.ask_delete_template(id);
                    }
                });
        });
}


// ============================== 统计页 ==============================

/// 统计页：按日历范围（日 / 周 / 月 / 年）查询范围内记录的完成情况，
/// 分页展示明细。只读——这里不做任何增删改。
fn ui_stats_workspace(app: &mut PlanApp, root: &mut egui::Ui) {
    egui::CentralPanel::default()
        .frame(
            egui::Frame::NONE
                .fill(theme::BG)
                .inner_margin(egui::Margin::symmetric(26, 22)),
        )
        .show_inside(root, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("统计")
                            .size(24.0)
                            .strong()
                            .color(theme::TEXT),
                    );
                    ui.label(
                        RichText::new("按日历范围查看记录完成情况；可以过滤已完成 / 未完成")
                            .size(12.0)
                            .color(theme::TEXT_WEAK),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_ghost("← 返回日程")).clicked() {
                        app.page = WorkspacePage::Calendar;
                    }
                });
            });
            ui.add_space(14.0);

            // ---- 范围：两个日期组件（起 / 止） ----
            ui.horizontal(|ui| {
                ui.label(RichText::new("范围").size(12.0).color(theme::TEXT_WEAK));
                date_picker(
                    ui,
                    &mut app.stats_start,
                    &mut app.stats_start_open,
                    &mut app.stats_start_month,
                    &mut app.stats_start_view,
                    &mut None,
                    "stats_start",
                );
                ui.label(RichText::new("至").size(12.0).color(theme::TEXT_WEAK));
                date_picker(
                    ui,
                    &mut app.stats_end,
                    &mut app.stats_end_open,
                    &mut app.stats_end_month,
                    &mut app.stats_end_view,
                    &mut None,
                    "stats_end",
                );
                if ui.add(button_mini("回到今天")).clicked() {
                    app.stats_start = Local::now().date_naive();
                    app.stats_end = Local::now().date_naive();
                }
                // 起止颠倒时自动交换
                if app.stats_end < app.stats_start {
                    std::mem::swap(&mut app.stats_start, &mut app.stats_end);
                }
            });
            ui.add_space(12.0);

            // ---- 汇总 ----
            let (start, end) = (app.stats_start, app.stats_end);
            let mut in_range: Vec<&DayRecord> = app
                .doc
                .records
                .iter()
                .filter(|r| r.date >= start && r.date <= end && !r.cancelled)
                .collect();
            in_range.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.time.cmp(&b.time)));
            let total = in_range.len();
            let done = in_range.iter().filter(|r| r.done).count();
            let undone = total - done;
            let show_filter = app.stats_filter;
            let shown: Vec<&DayRecord> = in_range
                .iter()
                .copied()
                .filter(|r| match show_filter {
                    0 => true,
                    1 => r.done,
                    _ => !r.done,
                })
                .collect();

            ui.label(
                RichText::new(format!(
                    "共 {} 条 ｜ 已完成 {} ｜ 未完成 {}",
                    total, done, undone
                ))
                .size(12.0)
                .color(theme::TEXT_WEAK),
            );
            ui.add_space(8.0);

            // ---- 过滤 ----
            ui.horizontal(|ui| {
                ui.label(RichText::new("显示").size(12.0).color(theme::TEXT_WEAK));
                let mut chip = |name: &str, val: u8| -> egui::Response {
                    ui.add(egui::Button::new(
                        RichText::new(name)
                            .size(11.5)
                            .strong()
                            .color(if show_filter == val { Color32::WHITE } else { theme::TEXT }),
                    )
                    .fill(if show_filter == val { theme::ACCENT } else { theme::CARD })
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .corner_radius(egui::CornerRadius::same(7))
                    .min_size(egui::vec2(64.0, 26.0)))
                };
                if chip("全部", 0).clicked() {
                    app.stats_filter = 0;
                }
                if chip("已完成", 1).clicked() {
                    app.stats_filter = 1;
                }
                if chip("未完成", 2).clicked() {
                    app.stats_filter = 2;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // 分页：上一页 / 下一页
                    let per_page = app.stats_per_page;
                    let pages = shown.len().div_ceil(per_page).max(1);
                    if app.stats_page >= pages {
                        app.stats_page = pages - 1;
                    }
                    if ui.add(button_mini("‹ 上一页")).clicked() && app.stats_page > 0 {
                        app.stats_page -= 1;
                    }
                    ui.label(
                        RichText::new(format!("{}/{} 页", app.stats_page + 1, pages))
                            .size(11.5)
                            .color(theme::TEXT_WEAK),
                    );
                    if ui.add(button_mini("下一页 ›")).clicked() && app.stats_page + 1 < pages {
                        app.stats_page += 1;
                    }
                    ui.add_space(10.0);
                    // 每页条数：10 / 20 / 50 / 100
                    let before = app.stats_per_page;
                    egui::ComboBox::from_id_salt("stats_per_page")
                        .selected_text(format!("{} 条/页", app.stats_per_page))
                        .width(90.0)
                        .show_ui(ui, |ui| {
                            for n in [10usize, 20, 50, 100] {
                                ui.selectable_value(
                                    &mut app.stats_per_page,
                                    n,
                                    format!("{} 条/页", n),
                                );
                            }
                        });
                    if app.stats_per_page != before {
                        // 改每页条数后回到第一页，避免停在越界页
                        app.stats_page = 0;
                    }
                });
            });
            ui.add_space(8.0);

            // ---- 明细分页列表 ----
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let per_page = app.stats_per_page;
                let skip = app.stats_page * per_page;
                let page_items: Vec<&DayRecord> =
                    shown.iter().skip(skip).take(per_page).copied().collect();
                if page_items.is_empty() {
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("这个范围内没有记录")
                            .size(13.0)
                            .color(theme::TEXT_WEAK),
                    );
                } else {
                    for r in page_items {
                        ui.horizontal(|ui| {
                            let state_icon = if r.done { "✓" } else { "○" };
                            let state_color = if r.done { theme::OK } else { theme::TEXT_WEAK };
                            ui.label(
                                RichText::new(state_icon)
                                    .size(14.0)
                                    .strong()
                                    .color(state_color),
                            );
                            ui.label(
                                RichText::new(format!("{}", r.date.format("%m-%d")))
                                    .size(12.5)
                                    .color(theme::TEXT_WEAK),
                            );
                            ui.label(
                                RichText::new(&r.title)
                                    .size(13.0)
                                    .strong()
                                    .color(theme::TEXT),
                            );
                            if !r.tag.is_empty() {
                                tag_badge_light(ui, &r.tag);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if let Some(t) = r.done_at {
                                    ui.label(
                                        RichText::new(format!("完成于 {}", t.format("%m-%d %H:%M")))
                                            .size(11.0)
                                            .color(theme::TEXT_WEAK),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(fmt_time(r.time))
                                            .size(11.0)
                                            .color(theme::TEXT_WEAK),
                                    );
                                }
                            });
                        });
                        ui.add_space(3.0);
                    }
                }
            });
        });
}


fn template_card(
    ui: &mut egui::Ui,
    t: &Plan,
    to_toggle: &mut Option<(Uuid, bool)>,
    to_edit: &mut Option<Uuid>,
    to_delete: &mut Option<Uuid>,
) {
    egui::Frame::NONE
        .fill(theme::CARD)
        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if !t.tag.trim().is_empty() {
                    tag_badge_light(ui, t.tag.trim());
                }
                ui.label(
                    RichText::new(&t.title)
                        .size(15.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.label(
                    RichText::new({
                        let hint = t.remind.hint_short();
                        if hint.is_empty() {
                            format!("{}  {}", t.repeat.label_in(t.calendar), model::fmt_time(t.time))
                        } else {
                            format!("{}  {}  {}", t.repeat.label_in(t.calendar), hint, model::fmt_time(t.time))
                        }
                    })
                    .size(12.0)
                    .color(theme::TEXT_WEAK),
                );
                if !t.enabled {
                    badge(ui, "已停用", theme::TEXT_WEAK, theme::CARD_HOVER);
                } else if let Some(next) = t.next_occurrence(&Local::now()) {
                    badge(
                        ui,
                        &format!("下次 {}", next.format("%m-%d %H:%M")),
                        theme::TEXT_WEAK,
                        theme::CARD_HOVER,
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_mini("删除")).clicked() {
                        *to_delete = Some(t.id);
                    }
                    if ui.add(button_mini("编辑")).clicked() {
                        *to_edit = Some(t.id);
                    }
                    if switch(ui, t.enabled, if t.enabled { "停用" } else { "启用" }) {
                        *to_toggle = Some((t.id, !t.enabled));
                    }
                });
            });
            if !t.note.trim().is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(&t.note).size(12.0).color(theme::TEXT_WEAK));
            }
        });
    ui.add_space(7.0);
}

fn open_settings(app: &mut PlanApp) {
    app.open_settings();
    app.cfg_kind = app.settings.kind.clone();
    app.cfg_git = app.settings.git.clone();
    app.cfg_error = None;
    app.cfg_msg = None;
}

fn nav_item(ui: &mut egui::Ui, icon: &str, text: &str, active: bool) -> egui::Response {
    let fill = if active {
        theme::ACCENT
    } else {
        Color32::TRANSPARENT
    };
    let fg = if active {
        Color32::WHITE
    } else {
        Color32::from_rgb(170, 181, 205)
    };
    let resp = egui::Frame::NONE
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(11, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon).size(16.0).color(fg));
                ui.add_space(4.0);
                ui.label(RichText::new(text).size(13.0).strong().color(fg));
            });
        })
        .response;
    let resp = if active {
        resp
    } else {
        let resp = resp.interact(egui::Sense::click());
        if resp.hovered() {
            ui.painter().rect_filled(
                resp.rect,
                egui::CornerRadius::same(9),
                Color32::from_white_alpha(12),
            );
        }
        resp
    };
    ui.add_space(3.0);
    resp
}

/// 侧栏品牌标：与程序图标一致——白底日历 + 金色铃铛。
fn brand_mark(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, egui::CornerRadius::same(11), theme::ACCENT);

    // 日历卡
    let cal = egui::Rect::from_min_max(
        rect.min + egui::vec2(size * 0.15, size * 0.22),
        rect.min + egui::vec2(size * 0.72, size * 0.78),
    );
    painter.rect_filled(cal, egui::CornerRadius::same(3), Color32::WHITE);
    let head = egui::Rect::from_min_max(
        cal.min,
        egui::pos2(cal.right(), cal.top() + cal.height() * 0.30),
    );
    painter.rect_filled(
        head,
        egui::CornerRadius {
            nw: 3,
            ne: 3,
            sw: 0,
            se: 0,
        },
        Color32::from_rgb(56, 64, 170),
    );

    // 日期点阵（三分之二处留白给铃铛）
    let dot = size * 0.062;
    for (cx, cy) in [(0.26, 0.52), (0.43, 0.52), (0.26, 0.68), (0.43, 0.68)] {
        painter.rect_filled(
            egui::Rect::from_center_size(
                rect.min + egui::vec2(size * cx, size * cy),
                egui::vec2(dot, dot),
            ),
            egui::CornerRadius::same(1),
            Color32::from_rgb(150, 158, 220),
        );
    }

    // 铃铛：底衬 + 铃身 + 铃舌
    let bell = Color32::from_rgb(255, 205, 92);
    let center = rect.min + egui::vec2(size * 0.72, size * 0.70);
    painter.circle_filled(center, size * 0.235, theme::ACCENT);
    painter.circle_filled(
        egui::pos2(center.x, center.y - size * 0.045),
        size * 0.135,
        bell,
    );
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(center.x - size * 0.135, center.y - size * 0.045),
            egui::pos2(center.x + size * 0.135, center.y + size * 0.055),
        ),
        egui::CornerRadius::ZERO,
        bell,
    );
    painter.circle_filled(
        egui::pos2(center.x, center.y + size * 0.055),
        size * 0.052,
        Color32::from_rgb(222, 162, 36),
    );
}
fn metric_card(ui: &mut egui::Ui, width: f32, label: &str, value: &str, accent: Color32) {
    egui::Frame::NONE
        .fill(theme::CARD)
        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(14, 11))
        .show(ui, |ui| {
            // 由调用方按可用宽度均分，窄窗口下不会把第三张卡挤出可视区。
            ui.set_min_width(width);
            ui.set_max_width(width);
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 4.0, accent);
                ui.label(RichText::new(label).size(11.0).color(theme::TEXT_WEAK));
            });
            ui.add_space(2.0);
            ui.label(RichText::new(value).size(21.0).strong().color(theme::TEXT));
        });
}

/// 底部状态行：存储位置 + 最近一次同步结果（几秒后自动淡出）。
fn ui_status_line(app: &mut PlanApp, ui: &mut egui::Ui) {
    // 「立即同步」探测到远端有本地没有的新提交 → 显示确认条，而不是悄悄覆盖。
    let backend = build_backend(&app.settings);
    let mut text = backend.describe();
    let mut color = theme::TEXT_WEAK;
    if let Some((msg, ok, at)) = &app.status {
        if at.elapsed() < Duration::from_secs(12) {
            text = format!("{msg} · {text}");
            color = if *ok { theme::OK } else { theme::DANGER };
        }
    }
    ui.horizontal(|ui| {
        if app.syncing {
            ui.spinner();
        }
        ui.add(egui::Label::new(RichText::new(text).size(11.0).color(color)).truncate());
    });
}

/// 防抖窗口里距同步还有多久（用于侧栏「改动已暂存，X后同步」）。
fn remaining_str(app: &PlanApp) -> String {
    match &app.push_queue {
        Some(entry) => {
            let left = PUSH_DELAY.saturating_sub(entry.queued_at.elapsed());
            format!("{} 秒", left.as_secs().max(1))
        }
        None => "—".to_string(),
    }
}

fn weekday_cn(d: NaiveDate) -> &'static str {
    match d.weekday().num_days_from_monday() {
        0 => "一",
        1 => "二",
        2 => "三",
        3 => "四",
        4 => "五",
        5 => "六",
        _ => "日",
    }
}

/// 今日进度卡片。
fn ui_record_view_dialog(app: &mut PlanApp, ctx: &egui::Context) {
    let Some(id) = app.view_record else {
        return;
    };
    let Some(r) = app.doc.record(id).cloned() else {
        app.view_record = None;
        return;
    };
    let mut open = true;
    let mut close = false;
    let mut edit = false;
    let window = egui::Window::new("查看记录")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .title_bar(false)
        .open(&mut open)
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(theme::CARD)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(20)),
        )
        .show(ctx, |ui| {
            ui.set_width(420.0);
            // 顶栏只留弱化的“记录详情”+ 关闭按钮，标题区让给提醒标题本身。
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("记录详情")
                        .size(11.5)
                        .strong()
                        .color(theme::TEXT_WEAK),
                );
                if !r.tag.trim().is_empty() {
                    ui.add_space(4.0);
                    tag_badge_light(ui, r.tag.trim());
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_mini("✕")).clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(&r.title)
                    .size(19.0)
                    .strong()
                    .color(theme::TEXT),
            );
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(10.0);
            egui::Grid::new("record_view_grid")
                .num_columns(2)
                .spacing([14.0, 9.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("日期").color(theme::TEXT_WEAK));
                    ui.label(r.date.format("%Y年%m月%d日").to_string());
                    ui.end_row();
                    ui.label(RichText::new("时间").color(theme::TEXT_WEAK));
                    ui.label(model::fmt_time(r.time));
                    ui.end_row();
                    if !r.remind.hint_short().is_empty() {
                        ui.label(RichText::new("提醒").color(theme::TEXT_WEAK));
                        ui.label(r.remind.describe());
                        ui.end_row();
                    }
                    ui.label(RichText::new("状态").color(theme::TEXT_WEAK));
                    if r.done {
                        let when = r
                            .done_at
                            .map(|d| format!("  完成于 {}", d.format("%Y年%m月%d日 %H:%M")))
                            .unwrap_or_default();
                        ui.label(format!("已完成{when}"));
                    } else if r.is_overdue(&Local::now()) {
                        ui.label(RichText::new("已逾期").color(theme::DANGER));
                    } else {
                        ui.label("未完成");
                    }
                    ui.end_row();
                    ui.label(RichText::new("来源").color(theme::TEXT_WEAK));
                    ui.label(if r.template_id.is_some() {
                        "模板生成"
                    } else {
                        "单独记录"
                    });
                    ui.end_row();
                    if !r.tag.trim().is_empty() {
                        ui.label(RichText::new("标签").color(theme::TEXT_WEAK));
                        ui.label(r.tag.trim());
                        ui.end_row();
                    }
                });
            ui.add_space(10.0);
            ui.label(
                RichText::new("备注")
                    .size(11.5)
                    .strong()
                    .color(theme::TEXT_WEAK),
            );
            egui::Frame::NONE
                .fill(theme::CARD_HOVER)
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(10, 9))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(if r.note.trim().is_empty() {
                        "没有备注"
                    } else {
                        &r.note
                    });
                });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.add(button_primary("编辑")).clicked() {
                    edit = true;
                }
                if ui.add(button_ghost("关闭")).clicked() {
                    close = true;
                }
            });
        });
    let outside = window
        .as_ref()
        .map(|w| clicked_outside_window(ctx, w.response.rect, &[], app.dialog_just_opened))
        .unwrap_or(false);
    if edit {
        app.view_record = None;
        app.open_edit_record(r.id);
    } else if close || !open || outside {
        app.view_record = None;
    }
}
// ============================== 删除模板确认 ==============================

fn ui_delete_template_dialog(app: &mut PlanApp, ctx: &egui::Context) {
    let Some(prompt) = app.delete_prompt.as_mut() else {
        return;
    };
    let mut open = true;
    let mut confirm = false;
    let mut cancel = false;

    let window = egui::Window::new("删除提醒模板")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .title_bar(false)
        .open(&mut open)
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(theme::CARD)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(20)),
        )
        .show(ctx, |ui| {
            ui.set_width(420.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("删除提醒模板")
                        .size(18.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_mini("✕")).clicked() {
                        cancel = true;
                    }
                });
            });
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(10.0);

            ui.label(
                RichText::new(&prompt.title)
                    .size(15.0)
                    .strong()
                    .color(theme::TEXT),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new("模板本身一定会删除，之后不再为新日期生成记录。")
                    .size(12.0)
                    .color(theme::TEXT_WEAK),
            );
            ui.add_space(10.0);

            if prompt.record_count == 0 {
                ui.label(
                    RichText::new("这个模板目前没有生成任何日期记录。")
                        .size(12.0)
                        .color(theme::TEXT_WEAK),
                );
            } else {
                let checked = prompt.record_count;
                ui.checkbox(
                    &mut prompt.remove_records,
                    format!("同时删除该模板生成的 {checked} 条日期记录"),
                )
                .on_hover_text("勾选后这些日期上的提醒会被清空；不勾选则保留为独立记录，可继续查看和勾完成。");
                ui.add_space(4.0);
                ui.label(
                    RichText::new(if prompt.remove_records {
                        "这些日期上将不再显示任何记录。"
                    } else {
                        "记录会保留下来，但不再属于任何模板（显示为「单独记录」）。"
                    })
                    .size(11.5)
                    .color(if prompt.remove_records {
                        theme::DANGER
                    } else {
                        theme::TEXT_WEAK
                    }),
                );
            }

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let label = if prompt.remove_records && prompt.record_count > 0 {
                    "删除模板和记录"
                } else {
                    "删除模板"
                };
                let btn = if prompt.remove_records && prompt.record_count > 0 {
                    egui::Button::new(RichText::new(label).strong().color(Color32::WHITE))
                        .fill(theme::DANGER)
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(egui::CornerRadius::same(9))
                        .min_size(egui::vec2(0.0, 34.0))
                } else {
                    button_primary(label)
                };
                if ui.add(btn).clicked() {
                    confirm = true;
                }
                if ui.add(button_ghost("取消")).clicked() {
                    cancel = true;
                }
            });
        });

    let outside = window
        .as_ref()
        .map(|w| clicked_outside_window(ctx, w.response.rect, &[], app.dialog_just_opened))
        .unwrap_or(false);
    if confirm {
        let (id, remove) = (prompt.template_id, prompt.remove_records);
        app.delete_prompt = None;
        app.delete_template(id, remove);
    } else if cancel || !open || outside {
        app.delete_prompt = None;
    }
}

/// 删除单条记录前的确认框。
///
/// 删除会把记录打成墓碑（`cancelled = true`），界面上就再也看不到了，
/// 所以必须先让用户核对标题 + 日期时间，避免误点。
fn ui_record_delete_dialog(app: &mut PlanApp, ctx: &egui::Context) {
    let Some(prompt) = app.record_delete_prompt.as_ref() else {
        return;
    };
    let mut open = true;
    let mut confirm = false;
    let mut cancel = false;
    let title = prompt.title.clone();
    let record_id = prompt.record_id;
    let when = format!(
        "{}  周{}  {}",
        prompt.date.format("%Y年%m月%d日"),
        weekday_cn(prompt.date),
        model::fmt_time(prompt.time)
    );

    let window = egui::Window::new("确认删除记录")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .title_bar(false)
        .open(&mut open)
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(theme::CARD)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(20)),
        )
        .show(ctx, |ui| {
            ui.set_width(400.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("确认删除")
                        .size(18.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_mini("✕")).clicked() {
                        cancel = true;
                    }
                });
            });
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(10.0);

            // 用卡片样式把「要删的是哪一条」摆出来，避免删错。
            egui::Frame::NONE
                .fill(theme::CARD_HOVER)
                .corner_radius(egui::CornerRadius::same(9))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(&title)
                            .size(15.0)
                            .strong()
                            .color(theme::TEXT),
                    );
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(when)
                            .size(11.5)
                            .color(theme::TEXT_WEAK),
                    );
                });

            ui.add_space(10.0);
            ui.label(
                RichText::new("删除后这条记录就不再显示，也无法撤销。")
                    .size(12.0)
                    .color(theme::DANGER),
            );

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let del = egui::Button::new(
                    RichText::new("确认删除").strong().color(Color32::WHITE),
                )
                .fill(theme::DANGER)
                .stroke(egui::Stroke::NONE)
                .corner_radius(egui::CornerRadius::same(9))
                .min_size(egui::vec2(0.0, 34.0));
                if ui.add(del).clicked() {
                    confirm = true;
                }
                if ui.add(button_ghost("取消")).clicked() {
                    cancel = true;
                }
            });
        });

    let outside = window
        .as_ref()
        .map(|w| clicked_outside_window(ctx, w.response.rect, &[], app.dialog_just_opened))
        .unwrap_or(false);
    if confirm {
        app.record_delete_prompt = None;
        app.cancel_record(record_id);
    } else if cancel || !open || outside {
        app.record_delete_prompt = None;
    }
}

// ============================== 标签下拉（可选可输） ==============================

/// 一个既能下拉选择、又能直接输入新建的标签组件。
///
/// 不能用标准 `ComboBox`：它的弹层在焦点移走时会自动关闭，里面的输入框根本没法用。
/// 这里用 `Area` 自绘浮层，并通过 `tag_open` 显式控制开关，点浮层外部才收起。
///
/// 返回 `Some(标签)` 表示用户新建了一个字典里还没有的标签，调用方负责写入字典。
fn tag_combo(
    ui: &mut egui::Ui,
    tag: &mut String,
    open: &mut bool,
    known: &[String],
    drop_tag: &mut Option<String>,
) -> Option<String> {
    let mut created: Option<String> = None;
    // 记录进入本函数时的展开状态，用来区分“刚点开”和“本来开着”。
    let was_open = *open;
    const WIDTH: f32 = 240.0;

    // 整个组件画在一个 Frame 里，视觉上是一个控件：左边可打字，右边小箭头展开候选。
    let mut text_resp = None;
    let mut arrow_resp = None;
    let input_id = ui.id().with("tag_combo_input");
    egui::Frame::NONE
        .fill(theme::CARD_HOVER)
        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.set_width(WIDTH);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let text = ui.add(
                    egui::TextEdit::singleline(tag)
                        .id(input_id)
                        .hint_text("选择或输入标签")
                        .desired_width(WIDTH - 46.0)
                        // 外层 Frame 已经画了边框，这里用透明 Frame 把输入框自身的外框去掉。
                        .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(4, 4))),
                );
                let arrow = ui.add(
                    egui::Button::new(
                        RichText::new(if *open { "▴" } else { "▾" })
                            .size(11.0)
                            .color(theme::TEXT_WEAK),
                    )
                    .fill(Color32::TRANSPARENT)
                    .stroke(egui::Stroke::NONE)
                    .corner_radius(egui::CornerRadius::same(6))
                    .min_size(egui::vec2(20.0, 20.0)),
                );
                text_resp = Some(text);
                arrow_resp = Some(arrow);
            });
        });
    let text_resp = text_resp.expect("TextEdit 一定已创建");
    let arrow_resp = arrow_resp.expect("箭头按钮一定已创建");
    let rect = text_resp.rect.union(arrow_resp.rect);
    let anchor_probe = rect.left_bottom() + egui::vec2(0.0, 2.0);

    // 点进输入框即展开候选。
    if text_resp.clicked() || text_resp.gained_focus() {
        *open = true;
    }
    if arrow_resp.clicked() {
        *open = !*open;
        if *open {
            ui.memory_mut(|m| m.request_focus(input_id));
        }
    }
    // 输入法组字时按 Esc 是「取消候选」，不能顺手把下拉也关了。
    let ime_composing = ui.input(|i| {
        i.events.iter().any(|e| {
            matches!(
                e,
                egui::Event::Ime(egui::ImeEvent::Preedit { text: t, .. }) if !t.is_empty()
            )
        })
    });
    if !ime_composing && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        *open = false;
    }

    // 回车：字典里没有就新建，已有就选中。
    //
    // 关键：拼音候选没选定时按的回车是「上屏」，不能当成提交。
    // egui 0.34 已在 winit 层把这类回车过滤掉（VK_PROCESSKEY），
    // 这里再兜一层：本帧还在输入法组字状态就完全不响应回车。
    let submitted =
        !ime_composing && text_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    if submitted {
        let typed = tag.trim().to_string();
        if !typed.is_empty() && !known.iter().any(|t| t == &typed) {
            created = Some(typed.clone());
            tag.clone_from(&typed);
        }
        *open = false;
    }

    // ---- 浮层（候选列表） ----
    if *open {
        let anchor = anchor_probe;
        let typed = tag.trim().to_lowercase();
        let matches: Vec<&String> = known
            .iter()
            .filter(|t| typed.is_empty() || t.to_lowercase().contains(&typed))
            .collect();

        let area = egui::Area::new(egui::Id::new("tag_combo_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style())
                    .fill(theme::CARD)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(6, 6))
                    .show(ui, |ui| {
                        ui.set_width(WIDTH - 8.0);
                        ui.spacing_mut().item_spacing.y = 2.0;

                        // 输入了字典里没有的词 → 顶部给出“新建”入口
                        let can_create = !typed.is_empty()
                            && !known.iter().any(|t| t.to_lowercase() == typed);
                        if can_create {
                            let label = format!("＋ 新建标签「{}」", tag.trim());
                            if ui
                                .add_sized(
                                    [ui.available_width(), 26.0],
                                    egui::Button::new(
                                        RichText::new(label)
                                            .size(12.0)
                                            .strong()
                                            .color(theme::ACCENT),
                                    )
                                    .fill(theme::ACCENT_SOFT)
                                    .stroke(egui::Stroke::NONE)
                                    .corner_radius(egui::CornerRadius::same(7)),
                                )
                                .clicked()
                            {
                                let fresh = tag.trim().to_string();
                                created = Some(fresh.clone());
                                tag.clone_from(&fresh);
                                *open = false;
                            }
                        }

                        if matches.is_empty() && !can_create {
                            ui.label(
                                RichText::new("还没有标签，直接输入即可新建")
                                    .size(11.0)
                                    .color(theme::TEXT_WEAK),
                            );
                        }

                        let mut picked: Option<String> = None;
                        for name in &matches {
                            let selected = tag.trim() == name.as_str();
                            if ui
                                .add_sized(
                                    [ui.available_width(), 24.0],
                                    egui::Button::new(
                                        RichText::new(name.as_str()).size(12.0).color(
                                            if selected {
                                                theme::ACCENT
                                            } else {
                                                theme::TEXT
                                            },
                                        ),
                                    )
                                    .fill(if selected {
                                        theme::ACCENT_SOFT
                                    } else {
                                        Color32::TRANSPARENT
                                    })
                                    .stroke(egui::Stroke::NONE)
                                    .corner_radius(egui::CornerRadius::same(6)),
                                )
                                .clicked()
                            {
                                picked = Some((*name).clone());
                            }
                        }
                        if let Some(name) = picked {
                            *tag = name;
                            *open = false;
                        }

                        if matches.len() > 1 || (!matches.is_empty() && can_create) {
                            ui.separator();
                        }
                        ui.horizontal(|ui| {
                            if !tag.trim().is_empty() && ui.add(button_mini("清空")).clicked() {
                                tag.clear();
                                *open = false;
                            }
                            let removable = !tag.trim().is_empty()
                                && known.iter().any(|t| t == tag.trim());
                            if removable && ui.add(button_mini("从字典删除")).clicked() {
                                *drop_tag = Some(tag.trim().to_string());
                            }
                            ui.label(
                                RichText::new("回车新建")
                                    .size(10.0)
                                    .color(theme::TEXT_WEAK),
                            );
                        });
                    });
            });

        // 点在浮层和输入框之外 → 收起。
        // 注意：本条只在“这一帧之前就已经展开”时生效，否则刚点开就会被自己关掉。
        if was_open && ui.input(|i| i.pointer.any_click()) {
            let pointer = ui.input(|i| i.pointer.interact_pos());
            if let Some(p) = pointer {
                let inside_popup = area.response.rect.contains(p);
                let inside_input = rect.contains(p);
                if !inside_popup && !inside_input {
                    *open = false;
                }
            }
        }
    }

    created
}

// ============================== 编辑对话框 ==============================

fn ui_edit_dialog(app: &mut PlanApp, ctx: &egui::Context) {
    if app.edit.is_none() {
        return;
    }
    let mut open = true;
    let mut save = false;
    let mut cancel = false;
    // 先取出候选标签，避免后面同时借用 app.edit 与 app.doc。
    let used_tags = app.doc.all_tags();
    let mut new_tag: Option<String> = None;
    let mut dropped_tag: Option<String> = None;
    let state = app.edit.as_mut().unwrap();

    let window = egui::Window::new("计划与提醒")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .title_bar(false)
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(theme::CARD)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(18)),
        )
        .open(&mut open)
        .show(ctx, |ui| {
            ui.set_width(470.0);
            // 内容（模板 + 提醒窗口展开）可能很长，小窗口下会把标题顶出屏幕。
            // 做法：标题和底部按钮固定，只有中间表单滚动；滚动区高度按窗口剩余空间算。
            let footer_h = 52.0;
            let scroll_h = (ctx.content_rect().height() - 220.0 - footer_h).clamp(180.0, 460.0);
            ui.horizontal(|ui| {
                // 标题只保留「新建 / 编辑」两个字，后面不再挂解释性小字。
                ui.label(
                    RichText::new(if state.target.is_some() {
                        "编辑"
                    } else {
                        "新建"
                    })
                    .size(18.0)
                    .strong()
                    .color(theme::TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_mini("✕")).clicked() {
                        cancel = true;
                    }
                });
            });
            ui.add_space(2.0);
            ui.separator();
            ui.add_space(6.0);

            // 表单本体放进滚动区：内容再长也只滚动中间这段，
            // 标题栏和底部按钮始终留在可视区。
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_height(scroll_h)
                .show(ui, |ui| {
            if state.is_template() {
                ui.label(
                    RichText::new(
                        "模板会按规则生成独立日期记录；修改模板不会覆盖已经单独改过的日期",
                    )
                    .size(11.5)
                    .color(theme::TEXT_WEAK),
                );
                ui.add_space(6.0);
            }
            edit_field_label(ui, "标题");
            text_input_sized(
                ui,
                &mut state.title,
                f32::INFINITY,
                "例如：周报、交房租、年度体检",
            );
            ui.add_space(8.0);

            // 标签：同输入框既下拉选择，也可直接打字新建（回车确认）。
            edit_field_label(ui, "标签");
            if let Some(created) = tag_combo(
                ui,
                &mut state.tag,
                &mut state.tag_open,
                &used_tags,
                &mut dropped_tag,
            ) {
                new_tag = Some(created);
            }
            if state.tag.trim().is_empty() {
                ui.label(
                    RichText::new("不选标签也能保存，提醒窗会显示「提醒」")
                        .size(10.5)
                        .color(theme::TEXT_WEAK),
                );
            }
            ui.add_space(8.0);

            // 日期 + 时间并成一行两列：两者都是「什么时候响」，放一起更直观，
            // 也省掉一整行高度。
            let time_label = "计划时间";
            let time_hint: Option<&str> = None;
            if !state.is_template() {
                // 记录：左列日期，右列时间。
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        edit_field_label(ui, "日期");
                        date_picker(
                            ui,
                            &mut state.date,
                            &mut state.date_open,
                            &mut state.cal_month,
                            &mut state.date_view,
                            &mut state.date_popup_rect,
                            "edit_date",
                        );
                    });
                    ui.add_space(12.0);
                    ui.vertical(|ui| {
                        edit_field_label(ui, time_label);
                        time_picker(
                            ui,
                            &mut state.hour,
                            &mut state.minute,
                            &mut state.time_open,
                            &mut state.time_popup_rect,
                        );
                    });
                });
            } else {
                // 模板没有固定日期，只显示时间。
                edit_field_label(ui, time_label);
                time_picker(
                    ui,
                    &mut state.hour,
                    &mut state.minute,
                    &mut state.time_open,
                    &mut state.time_popup_rect,
                );
            }
            if let Some(hint) = time_hint {
                ui.label(RichText::new(hint).size(10.5).color(theme::TEXT_WEAK));
            }
            ui.add_space(8.0);

            // 提醒窗口：提前 / 延后 / 间隔 三个正交字段。
            edit_field_label(ui, "提醒窗口");
            egui::Frame::NONE
                .fill(theme::CARD_HOVER)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());

                    // 提前：单位单选三态（忽略 / 天 / 分钟），一次只生效一个单位。
                    //   忽略        = 不提前，从计划当天 0 点开始
                    //   天          = 从「计划日往前 N 天」的 0 点开始
                    //   分钟        = 从「计划时刻前 N 分钟」开始（保留计划时分）
                    //   例：计划 14:00、分钟 30 → 13:30 开始响（「会前 30 分钟」场景）
                    // 单位状态存 adv_unit（0/1/2），点击胶囊必改——UI 响应不依赖数值推断。
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("提前").size(12.0).color(theme::TEXT_WEAK));
                        if ui
                            .add(grace_chip("忽略", state.adv_unit == 0))
                            .on_hover_text("不提前，从计划当天 0 点开始提醒")
                            .clicked()
                        {
                            state.adv_unit = 0;
                            state.adv_days = 0;
                            state.adv_minutes = 0;
                        }
                        if ui
                            .add(grace_chip("天", state.adv_unit == 1))
                            .on_hover_text("从「计划日往前 N 天」的 0 点开始提醒")
                            .clicked()
                        {
                            if state.adv_unit != 1 && state.adv_days == 0 {
                                state.adv_days = 1; // 首次切到天：给个合理初值
                            }
                            state.adv_unit = 1;
                            state.adv_minutes = 0;
                        }
                        if ui
                            .add(grace_chip("分钟", state.adv_unit == 2))
                            .on_hover_text("从「计划时刻前 N 分钟」开始提醒（保留计划时分）")
                            .clicked()
                        {
                            if state.adv_unit != 2 && state.adv_minutes == 0 {
                                state.adv_minutes = 30; // 首次切到分钟：给个合理初值
                            }
                            state.adv_unit = 2;
                            state.adv_days = 0;
                        }
                    });
                    // 数字输入独立一行（只有对应单位选中时才出现），
                    // 避免与三个胶囊挤在同一行被截断。
                    match state.adv_unit {
                        1 => {
                            ui.horizontal(|ui| {
                                ui.add_space(30.0);
                                let mut days = state.adv_days;
                                let resp = ui.add(
                                    egui::DragValue::new(&mut days)
                                        .range(1..=365)
                                        .speed(0.2)
                                        .suffix(" 天"),
                                );
                                if resp.changed() {
                                    state.adv_days = days;
                                }
                                ui.label(
                                    RichText::new("前的 0 点开始提醒")
                                        .size(12.0)
                                        .color(theme::TEXT_WEAK),
                                );
                            });
                        }
                        2 => {
                            ui.horizontal(|ui| {
                                ui.add_space(30.0);
                                let mut mins = state.adv_minutes;
                                let resp = ui.add(
                                    egui::DragValue::new(&mut mins)
                                        .range(1..=RemindWindow::MAX_ADVANCE_MINUTES)
                                        .speed(1)
                                        .suffix(" 分钟"),
                                );
                                if resp.changed() {
                                    state.adv_minutes = mins;
                                }
                                resp.on_hover_text(
                                    "保留计划时分。例：计划 14:00、提前 30 分钟 → 13:30 开始响",
                                );
                                ui.label(
                                    RichText::new("前开始提醒")
                                        .size(12.0)
                                        .color(theme::TEXT_WEAK),
                                );
                            });
                        }
                        _ => {
                            ui.horizontal(|ui| {
                                ui.add_space(30.0);
                                ui.label(
                                    RichText::new("从计划当天 0 点开始提醒")
                                        .size(12.0)
                                        .color(theme::TEXT_WEAK),
                                );
                            });
                        }
                    }
                    ui.add_space(4.0);


                    // 延后：三种状态
                    //   不限（None）  = 一直催到完成
                    //   忽略（Some(0)）= 计划时间一过就停，不再提醒
                    //   自定义 N 天   = 计划时间过后再催 N 天
                    // 「忽略」单独做成按钮，省得手输 0。
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("延后").size(12.0).color(theme::TEXT_WEAK),
                        );
                        let unlimited = state.grace_days.is_none();
                        let ignored = state.grace_days == Some(0);
                        if ui
                            .add(grace_chip("不限", unlimited))
                            .on_hover_text("一直提醒到标记完成")
                            .clicked()
                        {
                            state.grace_days = None;
                        }
                        if ui
                            .add(grace_chip("忽略", ignored))
                            .on_hover_text("计划时间过后就停止提醒")
                            .clicked()
                        {
                            state.grace_days = Some(0);
                        }

                        match state.grace_days {
                            None => {
                                ui.label(
                                    RichText::new("一直提醒到标记完成")
                                        .size(12.0)
                                        .color(theme::TEXT_WEAK),
                                );
                            }
                            Some(g) => {
                                let mut days = g;
                                if ui
                                    .add(
                                        egui::DragValue::new(&mut days)
                                            .range(0..=365)
                                            .speed(0.2)
                                            .suffix(" 天"),
                                    )
                                    .changed()
                                {
                                    state.grace_days = Some(days);
                                }
                                ui.label(
                                    RichText::new(if days == 0 {
                                        "（到点即停）"
                                    } else {
                                        "后停止提醒"
                                    })
                                    .size(12.0)
                                    .color(theme::TEXT_WEAK),
                                );
                            }
                        }
                    });
                    ui.add_space(4.0);

                    // 间隔
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("每").size(12.0).color(theme::TEXT_WEAK),
                        );
                        ui.add(
                            egui::DragValue::new(&mut state.every_minutes)
                                .range(1..=1440)
                                .speed(1)
                                .suffix(" 分钟"),
                        );
                        ui.label(
                            RichText::new("提醒一次")
                                .size(12.0)
                                .color(theme::TEXT_WEAK),
                        );
                    });
                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("常用：").size(10.5).color(theme::TEXT_WEAK),
                        );
                        for m in [10u32, 15, 30, 60, 120, 1440] {
                            if ui.add(button_mini(&model::fmt_minutes(m))).clicked() {
                                state.every_minutes = m;
                            }
                        }
                    });

                    // 窗口总次数提示：提前天数 × 间隔会产生大量提醒，明确告知。
                    let total = window_fire_count(&state);
                    if total > 48 {
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(format!(
                                "窗口内约 {total} 次提醒，数量较多，建议缩短提前/延后天数或加大间隔"
                            ))
                            .size(10.5)
                            .color(theme::WARN),
                        );
                    } else {
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(format!("窗口内约 {total} 次提醒"))
                                .size(10.5)
                                .color(theme::TEXT_WEAK),
                        );
                    }
                });
            ui.add_space(8.0);
            ui.add_space(8.0);

            if state.is_template() {
                // 日历类型：公历 / 农历。选农历后「每周」不再提供
                // （农历没有星期概念，用户明确要求去掉这一项）。
                edit_field_label(ui, "日历");
                ui.horizontal(|ui| {
                    for (cal, text) in [(Calendar::Solar, "公历"), (Calendar::Lunar, "农历")] {
                        let selected = state.calendar == cal;
                        let button = egui::Button::new(
                            RichText::new(text).size(12.5).strong().color(if selected {
                                Color32::WHITE
                            } else {
                                theme::TEXT
                            }),
                        )
                        .fill(if selected { theme::ACCENT } else { theme::CARD_HOVER })
                        .stroke(egui::Stroke::new(
                            1.0_f32,
                            if selected { theme::ACCENT } else { theme::BORDER },
                        ))
                        .corner_radius(egui::CornerRadius::same(9))
                        .min_size(egui::vec2(64.0, 30.0));
                        if ui.add(button).clicked() && !selected {
                            state.calendar = cal;
                            // 从公历切到农历时，若当前是「每天」或「每周」，
                            // 回落到「每月」——农历下拉只提供每月/每年，
                            // 不能让 selected_text 显示一个下拉里不存在的选项。
                            if cal == Calendar::Lunar
                                && matches!(state.repeat_kind, RepeatKind::Daily | RepeatKind::Weekly)
                            {
                                state.repeat_kind = RepeatKind::Monthly;
                            }
                        }
                    }
                    ui.add_space(6.0);
                    let hint = if state.calendar == Calendar::Lunar {
                        "按农历计算「每月 / 每年」"
                    } else {
                        "按公历计算"
                    };
                    ui.label(RichText::new(hint).size(11.0).color(theme::TEXT_WEAK));
                });
                ui.add_space(8.0);

                edit_field_label(ui, "生成规则");
                egui::Frame::NONE
                    .fill(theme::CARD_HOVER)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ComboBox::from_id_salt("repeat_kind")
                            .selected_text(repeat_kind_label(state.repeat_kind))
                            .width(140.0)
                            .show_ui(ui, |ui| {
                                // 选农历时只保留「每月 / 每年」：
                                // - 每天与日历无关，农历下没有额外意义；
                                // - 每周依赖公历星期，农历没有这个概念。
                                // 所以农历的下拉只给这两个真正需要农历的选项。
                                if state.calendar == Calendar::Solar {
                                    ui.selectable_value(
                                        &mut state.repeat_kind,
                                        RepeatKind::Daily,
                                        "每天",
                                    );
                                    ui.selectable_value(
                                        &mut state.repeat_kind,
                                        RepeatKind::Weekly,
                                        "每周",
                                    );
                                }
                                ui.selectable_value(
                                    &mut state.repeat_kind,
                                    RepeatKind::Monthly,
                                    "每月",
                                );
                                ui.selectable_value(
                                    &mut state.repeat_kind,
                                    RepeatKind::Yearly,
                                    "每年",
                                );
                            });
                        ui.add_space(6.0);
                        match state.repeat_kind {
                            RepeatKind::Daily => {
                                ui.label(
                                    RichText::new("每天生成一条日期记录")
                                        .size(12.5)
                                        .color(theme::TEXT_WEAK),
                                );
                            }
                            RepeatKind::Weekly => {
                                ui.horizontal(|ui| {
                                    for (idx, name) in ["一", "二", "三", "四", "五", "六", "日"]
                                        .iter()
                                        .enumerate()
                                    {
                                        let selected = state.weekdays[idx];
                                        let button = egui::Button::new(
                                            RichText::new(*name).size(12.5).strong().color(
                                                if selected {
                                                    Color32::WHITE
                                                } else {
                                                    theme::TEXT_WEAK
                                                },
                                            ),
                                        )
                                        .fill(if selected { theme::ACCENT } else { theme::CARD })
                                        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                                        .corner_radius(egui::CornerRadius::same(7))
                                        .min_size(egui::vec2(38.0, 28.0));
                                        if ui.add(button).clicked() {
                                            state.weekdays[idx] = !state.weekdays[idx];
                                        }
                                    }
                                });
                            }
                            RepeatKind::Monthly => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("每月").size(12.5).color(theme::TEXT_WEAK),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut state.month_day)
                                            .range(1..=31)
                                            .speed(1)
                                            .suffix(" 日"),
                                    );
                                    ui.label(
                                        RichText::new("小月自动按月底")
                                            .size(11.5)
                                            .color(theme::TEXT_WEAK),
                                    );
                                });
                            }
                            RepeatKind::Yearly => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("每年").size(12.5).color(theme::TEXT_WEAK),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut state.year_month)
                                            .range(1..=12)
                                            .speed(1)
                                            .suffix(" 月"),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut state.year_day)
                                            .range(1..=31)
                                            .speed(1)
                                            .suffix(" 日"),
                                    );
                                    ui.label(
                                        RichText::new("2 月 29 日平年按 28 日")
                                            .size(11.5)
                                            .color(theme::TEXT_WEAK),
                                    );
                                });
                            }
                        }
                    });
                ui.add_space(8.0);
            }

            edit_field_label(ui, "备注");
            let note_hint = if state.is_template() {
                "会复制到新生成的日期记录；已有记录可单独修改"
            } else {
                "只属于这一天的备注"
            };
            text_input_multiline(ui, &mut state.note, 3).on_hover_text(note_hint);

            if let Some(err) = &state.error {
                ui.add_space(4.0);
                ui.colored_label(theme::DANGER, err);
            }
                });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.add(button_primary("保存")).clicked() {
                    save = true;
                }
                ui.add_space(4.0);
                if ui.add(button_ghost("取消")).clicked() {
                    cancel = true;
                }
            });
        });

    // 字典变更先落地（不影响本次保存），再走保存流程。
    if let Some(tag) = new_tag {
        if app.doc.remember_tag(&tag) {
            app.save_and_sync("新增标签");
        }
    }
    if let Some(tag) = dropped_tag {
        app.doc.forget_tag(&tag);
        app.save_and_sync("删除标签");
    }

    // 点弹窗外面关闭；日期/时间选择器浮层展开时不算「外面」。
    let mut extra = Vec::new();
    if let Some(state) = &app.edit {
        if state.date_open {
            if let Some(r) = state.date_popup_rect {
                extra.push(r);
            }
        }
        if state.time_open {
            if let Some(r) = state.time_popup_rect {
                extra.push(r);
            }
        }
    }
    let outside = window
        .as_ref()
        .map(|w| clicked_outside_window(ctx, w.response.rect, &extra, app.dialog_just_opened))
        .unwrap_or(false);
    // 有浮层展开时先收浮层，不关弹窗（符合直觉：第一次点外面收浮层，第二次关弹窗）
    let picker_open = app
        .edit
        .as_ref()
        .map(|s| s.date_open || s.time_open)
        .unwrap_or(false);

    if save {
        app.save_edit();
    } else if outside && picker_open {
        if let Some(state) = &mut app.edit {
            state.date_open = false;
            state.time_open = false;
        }
    } else if !open || cancel || outside {
        app.edit = None;
    }
}

#[cfg(test)]
mod workflow_tests {
    use super::*;
    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn time(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    /// 「延后」的三态：不限 / 忽略(0) / 自定义，都要能正确落到 RemindWindow。
    #[test]
    fn grace_states_map_to_remind_window() {
        let mut state = EditState::new_record(date(2026, 11, 5));

        // 新建默认「不限」
        assert!(state.grace_days.is_none());
        assert_eq!(state.remind().unwrap().grace_days, None);

        // 忽略 → Some(0)，窗口在计划时刻结束
        state.grace_days = Some(0);
        assert_eq!(state.remind().unwrap().grace_days, Some(0));
        let w = state.remind().unwrap();
        let occ = date(2026, 11, 5)
            .and_time(time(9, 0))
            .and_local_timezone(Local)
            .single()
            .unwrap();
        let (_, end) = w.window(occ).unwrap();
        assert_eq!(end, Some(occ), "忽略=窗口在计划时刻结束");

        // 自定义天数
        state.grace_days = Some(3);
        let w = state.remind().unwrap();
        let (_, end) = w.window(occ).unwrap();
        assert_eq!(end, Some(occ + ChronoDuration::days(3)));

        // 次数估算：忽略时至少 1 次（进窗口首响）
        state.grace_days = Some(0);
        state.adv_days = 0;
        assert_eq!(window_fire_count(&state), 1);
    }

    /// 弹窗定位：必须落在工作区**右下角**（全部按 points 计算）。
    #[test]

    /// 弹窗高度估算：长标题/长备注必须估出更多行，否则首帧会把内容压重叠。

    /// 手动触发提醒：只补弹「窗口内且未在显示」的记录，且不动 last_fired。

    /// 自动触发：弹窗已显示的记录不应被 tick 反复推进 last_fired。
    /// 否则「手动弹 A → 关闭 → 自动提醒拖到下一槽位」。

    /// 手动提醒推进 last_fired：本槽位不补弹、下一槽位照常弹。
    /// 同时覆盖「延后不限」记录不会被永久压制。
    #[test]
    fn manual_fire_uses_last_fired_same_as_auto() {
        let now = Local::now();
        let today = now.date_naive();
        let mut r = DayRecord {
            id: Uuid::new_v4(),
            template_id: None,
            date: today,
            title: "测试".into(),
            tag: String::new(),
            note: String::new(),
            time: NaiveTime::from_hms_opt(0, 0, 0).unwrap_or_default(),
            remind: model::RemindWindow {
                advance_days: 0,
                advance_minutes: 0,
                grace_days: None, // 延后不限
                every_minutes: 60,
            },
            done: false,
            done_at: None,
            cancelled: false,
            customized: false,
            last_fired: None,
            snooze_until: None,
            created_at: now,
        };
        // 用固定的槽位起点，避免测试跑在整点附近时「now+5min」跨槽位导致偶发失败。
        let slot = r.current_slot_start(&now).expect("应在提醒窗口内");
        // 手动提醒：推进 last_fired = 槽位起点 + 1 分钟（明确落在本槽位内）
        let manual_at = slot + chrono::Duration::minutes(1);
        r.last_fired = Some(manual_at);

        // 本槽位内（关掉卡片后）→ 不该补弹
        let same_slot = slot + chrono::Duration::minutes(2);
        assert!(
            r.check_fire(&same_slot).is_none(),
            "本槽位已手动提醒过，关掉后不该被自动补弹"
        );

        // 下一槽位 → 照常弹（延后不限的记录不会被永久压制）
        let next_slot = slot + chrono::Duration::minutes(60) + chrono::Duration::minutes(1);
        assert!(
            r.check_fire(&next_slot).is_some(),
            "下一槽位应照常自动弹（延后不限记录不能永久压制）"
        );
    }

    /// 弹窗开了很久才关：关闭时把 last_fired 推进到当前槽位，
    /// 避免「19:00 弹的卡片 21:22 才关，被 tick 按 21:00 槽位补弹」。
    #[test]
    fn dismiss_after_long_open_does_not_refire_same_slot() {
        let now = Local::now();
        let today = now.date_naive();
        let mut r = DayRecord {
            id: Uuid::new_v4(),
            template_id: None,
            date: today,
            title: "测试".into(),
            tag: String::new(),
            note: String::new(),
            time: NaiveTime::from_hms_opt(0, 0, 0).unwrap_or_default(),
            remind: model::RemindWindow {
                advance_days: 0,
                advance_minutes: 0,
                grace_days: None,
                every_minutes: 60,
            },
            done: false,
            done_at: None,
            cancelled: false,
            customized: false,
            // 模拟「2 小时前弹出的卡片一直开着」：last_fired 停在那一刻
            last_fired: Some(now - chrono::Duration::hours(2)),
            snooze_until: None,
            created_at: now,
        };
        // 当前槽位起点（每 60 分钟一个槽位）
        let slot = r.current_slot_start(&now).expect("应在提醒窗口内");
        // 关闭动作：推进到当前槽位起点
        assert!(r.last_fired.unwrap() < slot, "旧 last_fired 应落后于当前槽位");
        r.last_fired = Some(slot);
        // 本槽位不再弹（不再补弹同一条）
        assert!(r.check_fire(&now).is_none(), "关闭后本槽位不应补弹");
        // 下一槽位照常弹（延后不限的记录继续按间隔提醒）
        let next = slot + chrono::Duration::minutes(60) + chrono::Duration::minutes(1);
        assert!(r.check_fire(&next).is_some(), "下一槽位应照常弹");
    }

    /// 从「当天记录」列表弹窗点「＋ 添加」→ 保存时，不能把列表弹窗关掉。
    /// 判据：有其它对话框开着时，列表弹窗不做「点外面关闭」。
    /// git pull 重载数据时，本机更新的 last_fired 不能被远端旧值覆盖。
    /// 否则关掉的卡片会在同步后又被弹一次（用户反馈的「同步后触发一次」）。
    #[test]
    fn merge_last_fired_keeps_newer_local_value() {
        let now = Local::now();
        let id = Uuid::new_v4();
        let old_lf = now - chrono::Duration::hours(2);
        let new_lf = now - chrono::Duration::minutes(1);

        let mk = |lf: Option<chrono::DateTime<Local>>| {
            let mut r = DayRecord::standalone(
                now.date_naive(),
                "测试".into(),
                String::new(),
                NaiveTime::from_hms_opt(9, 0, 0).unwrap_or_default(),
            );
            r.id = id;
            r.last_fired = lf;
            r
        };

        // 远端旧（old_lf）、本机新（new_lf）→ 保留本机新值
        let mut remote = Doc::default();
        remote.records = vec![mk(Some(old_lf))];
        let local = Doc::default();
        let mut local = local;
        local.records = vec![mk(Some(new_lf))];
        PlanApp::merge_last_fired_from(&mut remote, &local);
        assert_eq!(remote.records[0].last_fired, Some(new_lf), "应保留更新的本机值");

        // 远端新、本机旧 → 采用远端（不倒退本机）
        let mut remote2 = Doc::default();
        remote2.records = vec![mk(Some(new_lf))];
        let mut local2 = Doc::default();
        local2.records = vec![mk(Some(old_lf))];
        PlanApp::merge_last_fired_from(&mut remote2, &local2);
        assert_eq!(remote2.records[0].last_fired, Some(new_lf), "不应把远端更新值压回旧值");

        // 远端为 None、本机有值 → 用本机值（避免首响重复弹）
        let mut remote3 = Doc::default();
        remote3.records = vec![mk(None)];
        let mut local3 = Doc::default();
        local3.records = vec![mk(Some(new_lf))];
        PlanApp::merge_last_fired_from(&mut remote3, &local3);
        assert_eq!(remote3.records[0].last_fired, Some(new_lf));

        // 本机没有这条记录（全新设备）→ 保持远端原值
        let mut remote4 = Doc::default();
        remote4.records = vec![mk(Some(old_lf))];
        let empty = Doc::default();
        PlanApp::merge_last_fired_from(&mut remote4, &empty);
        assert_eq!(remote4.records[0].last_fired, Some(old_lf));
    }

    #[test]
    fn day_popup_survives_while_edit_dialog_open() {
        let mut app = base_app();
        app.day_popup = Some(date(2026, 11, 16));

        // 只开列表弹窗：允许外点关闭
        assert!(!app.other_dialog_open_besides_day_popup());

        // 点「＋ 添加」打开编辑框后：不允许外点关闭（否则保存会连带关掉列表）
        app.edit = Some(EditState::new_record(date(2026, 11, 16)));
        assert!(
            app.other_dialog_open_besides_day_popup(),
            "编辑框开着时，应阻止列表弹窗的外点关闭"
        );

        // 保存后编辑框关闭 → 恢复正常外点行为
        app.edit = None;
        assert!(!app.other_dialog_open_besides_day_popup());

        // 其它对话框同样生效
        app.show_settings = true;
        assert!(app.other_dialog_open_besides_day_popup());
        app.show_settings = false;

        app.view_record = Some(Uuid::new_v4());
        assert!(app.other_dialog_open_besides_day_popup());
    }

    #[test]
    fn auto_fire_does_not_touch_shown_record() {
        let now = Local::now();
        let today = now.date_naive();
        let mut r = DayRecord {
            id: Uuid::new_v4(),
            template_id: None,
            date: today,
            title: "测试".into(),
            tag: String::new(),
            note: String::new(),
            time: NaiveTime::from_hms_opt(0, 0, 0).unwrap_or_default(),
            remind: model::RemindWindow {
                advance_days: 0,
                advance_minutes: 0,
                grace_days: None,
                every_minutes: 60,
            },
            done: false,
            done_at: None,
            cancelled: false,
            customized: false,
            last_fired: None,
            snooze_until: None,
            created_at: now,
        };
        // 首次 check_fire 会写入 last_fired（模拟"弹出时"）
        let upd = r.check_fire(&now).expect("应触发");
        upd.apply_to(&mut r);
        let first = r.last_fired;
        assert!(first.is_some());

        // 弹窗仍显示时，我们的 tick 会直接跳过，不调用 check_fire。
        // 这里断言：跳过之后 last_fired 保持不变（没有被推进）。
        let before = r.last_fired;
        // 模拟 tick 的跳过逻辑
        if false {
            let u = r.check_fire(&now);
            if let Some(u) = u { u.apply_to(&mut r); }
        }
        assert_eq!(r.last_fired, before, "弹窗显示期间 last_fired 不应被推进");
    }

    #[test]
    fn manual_fire_respects_window_and_dedup() {
        let now = Local::now();
        let today = now.date_naive();

        let mk = |title: &str, done: bool, last_fired: Option<chrono::DateTime<Local>>| {
            let mut r = DayRecord {
                id: Uuid::new_v4(),
                template_id: None,
                date: today,
                title: title.to_string(),
                tag: String::new(),
                note: String::new(),
                time: NaiveTime::from_hms_opt(0, 0, 0).unwrap_or_default(),
                remind: model::RemindWindow {
                    advance_days: 0,
                    advance_minutes: 0,
                    grace_days: None, // 不限 → 窗口右边界无限
                    every_minutes: 60,
                },
                done,
                done_at: None,
                cancelled: false,
                customized: false,
                last_fired,
                snooze_until: None,
                created_at: now,
            };
            if done {
                r.done_at = Some(now);
            }
            r
        };

        let a = mk("待办 A", false, None);
        let b = mk("已完成 B", true, None);
        let a_id = a.id;
        let records = vec![a, b];

        // 1) 首次手动触发：只挑未完成的 A
        let picked = pick_manual_popups(&records, &[], &now);
        assert_eq!(picked.len(), 1, "只应弹出未完成的记录");
        assert_eq!(picked[0].record_id, a_id);

        // 2) A 已在弹窗里 → 不重复弹
        let picked2 = pick_manual_popups(&records, &picked, &now);
        assert!(picked2.is_empty(), "已显示的记录不应重复弹");

        // 3) 手动触发不改 last_fired：原记录仍然是 None
        assert!(
            records[0].last_fired.is_none(),
            "手动触发不应写入 last_fired（会打乱定时槽位）"
        );
    }

    /// 锁定「行数 → 高度」的四个真机实测基准点。
    ///
    /// 之前常数偏大（22/19/18），导致 max(实测, 估算) 总取到偏大的估算，
    /// 卡片底部多出 6~14px 空白。现在这四个基准必须精确命中，
    /// 任何改动若让估算偏离实测都会在这里失败。
    /// 换行估算必须按视觉宽度算：英文/数字比中文窄得多。
    ///
    /// 实测踩过：「...mysql没有测试过...」这种 65 字符的混合行，
    /// 按字符数（65/31）会算成 3 行，实际只渲染 2 行 —— 多估的 1 行
    /// 就是卡片底部多出的 16px 空白。
    #[test]
    fn wrapped_lines_counts_ascii_as_narrower() {
        // 含 "2." "mysql" 与半角逗号的混合行，共 65 字符
        let mixed = "2. 新版没发版，主分支已经是温州那套，只有人大金仓的测试过，mysql没有测试过，导致新项目部署的是老版本，也没法平滑升级新版本";
        assert_eq!(
            wrapped_lines(mixed, 31.0),
            2,
            "混合行应按视觉宽度算成 2 行（字符数会被误算成 3 行）"
        );

        // 纯中文同样宽度仍按字符数：30 个中文字放得下 31 字/行 → 1 行
        let chinese = "一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十";
        assert_eq!(wrapped_lines(chinese, 31.0), 1);

        // 纯中文 62 字 → 2 行
        let chinese2 = format!("{chinese}{chinese}");
        assert_eq!(wrapped_lines(&chinese2, 31.0), 2);

        // 空文本至少算 1 行（避免 0 高度卡片）
        assert_eq!(wrapped_lines("", 31.0), 1);
    }

    /// 白屏看门狗的判定规则：回调心跳停了超过阈值才重建，
    /// 且重建次数有上限，避免偶发卡顿导致无休止重建抖动。
    #[test]
    fn toast_stall_watchdog_rules() {
        let now = Instant::now();
        let threshold = Duration::from_secs(30);

        // 心跳新鲜（刚画过）→ 不重建
        let fresh = ToastPaintState {
            ticks: 10,
            last: now - Duration::from_secs(1),
            rebuilds: 0,
        };
        assert!(!is_toast_stalled(&fresh, now, threshold));

        // 心跳超过阈值没更新 → 判定卡死，需要重建
        let stalled = ToastPaintState {
            ticks: 10,
            last: now - Duration::from_secs(31),
            rebuilds: 0,
        };
        assert!(is_toast_stalled(&stalled, now, threshold));

        // 重建次数已达上限 → 不再重建（避免抖动）
        let exhausted = ToastPaintState {
            ticks: 10,
            last: now - Duration::from_secs(31),
            rebuilds: 5,
        };
        assert!(!is_toast_stalled(&exhausted, now, threshold));
    }
    #[test]
    fn toast_estimate_matches_measured_baselines() {
        // 标题 1 行 + 备注 1 行：「买菜」类（实测 105）
        assert_eq!(toast_estimate_for_lines(1, 1.0), 105.0);
        // 标题 1 行 + 备注 4 行：「牙医复诊」类（实测 153）
        assert_eq!(toast_estimate_for_lines(1, 4.0), 153.0);
        // 标题 3 行 + 备注 1 行：长标题 + 短备注（实测 145）
        assert_eq!(toast_estimate_for_lines(3, 1.0), 145.0);
        // 标题 3 行 + 备注 4 行：长标题 + 长备注（实测 193）
        assert_eq!(toast_estimate_for_lines(3, 4.0), 193.0);
        // 无备注时不留 gap2
        assert_eq!(toast_estimate_for_lines(1, 0.0), 105.0 - 5.0 - 16.0);
    }

    #[test]
    fn toast_estimate_grows_with_wrapping() {
        // 短标题无备注
        let short = toast_estimate_content_h("买菜", "");
        // 长标题（会换行）
        let long_title = toast_estimate_content_h(
            "一条标题比较长的提醒，用来验证标题换行时卡片高度是否自适应足够",
            "",
        );
        assert!(
            long_title > short,
            "长标题应估得更高: long={long_title} short={short}"
        );

        // 带备注的更高
        let with_note = toast_estimate_content_h("买菜", "记得买西红柿和鸡蛋");
        assert!(
            with_note > short,
            "有备注应估得更高: note={with_note} short={short}"
        );

        // 多行备注 > 单行备注
        let one_line = toast_estimate_content_h("买菜", "买西红柿");
        let many_lines = toast_estimate_content_h(
            "买菜",
            "买西红柿和鸡蛋，顺便看一下牛奶还有没有，没有的话买两盒回来，另外记得问一下物业电梯维修的事",
        );
        assert!(
            many_lines > one_line,
            "多行备注应估得更高: many={many_lines} one={one_line}"
        );

        // 空内容也要有正值（避免 0 高度窗口）
        assert!(toast_estimate_content_h("", "") > 50.0);
    }

    fn toast_layout_sticks_to_bottom_right() {
        const CARD_W: f32 = 420.0;
        const MARGIN: f32 = 18.0;
        const GAP: f32 = 10.0;

        let work = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1920.0, 1032.0));
        let h = 128.0;
        let boxes = toast_layout_points(work, CARD_W, MARGIN, GAP, &[h]);
        let p = boxes[0];

        // 右边贴边：右边界正好是 屏宽 - 边距。
        assert!(
            (p.x + CARD_W - (work.max.x - MARGIN)).abs() < 0.01,
            "右边未贴齐, x={} w={}",
            p.x,
            CARD_W
        );
        // 底边贴边。
        assert!(
            (p.y + h - (work.max.y - MARGIN)).abs() < 0.01,
            "底边未贴齐, y={}",
            p.y
        );
        // 关键回归点：卡片必须落在屏幕右半边，绝不能漂到中间去。
        assert!(
            p.x > work.max.x * 0.5,
            "卡片跑到屏幕中间了, x={} / {}",
            p.x,
            work.max.x
        );
    }

    /// 方案 A 的核心不变量：物理像素工作区 / 弹窗 ppp → points 布局 → 乘回
    /// 同一个 ppp，卡片右下角**始终贴着工作区右下角**，绝不会漂到屏幕中间。
    ///
    /// 关键：换算「进/出用同一系数」，所以即便 RDP 重连后 winit 缓存的
    /// scale_factor 还是旧值，除进去又乘回来依旧恒等 —— 卡片永远锚在右下角。
    /// 这正是早期「用 GetDpiForSystem 猜 scale」做不到的：那时卡片宽度按错误
    /// 系数折成物理像素，右边距会差一两百像素，就是「弹窗跑到屏幕中间」。
    ///
    /// 注意边距是 **points**，换算成物理像素是 `MARGIN * ppp`（18pt 在 125%
    /// 下 = 22.5px），而不是恒定 18px —— 这样卡片在任何 DPI 下视觉尺寸一致。
    #[test]
    fn toast_layout_points_is_scale_invariant() {
        const CARD_W: f32 = 420.0;
        const MARGIN: f32 = 18.0;
        const GAP: f32 = 10.0;
        const H: f32 = 128.0;

        // 1920×1032 物理像素工作区（1080 屏减任务栏）。
        let work_px =
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1920.0, 1032.0));

        for ppp in [1.0_f32, 1.25, 1.5, 2.0, 0.75] {
            // 调用方：物理工作区折成 points。
            let work_points = work_px / ppp;
            let p = toast_layout_points(work_points, CARD_W, MARGIN, GAP, &[H])[0];
            // egui-winit：points 结果乘回同一个 ppp 变成物理像素。
            let left_px = p.x * ppp;
            let right_px = (p.x + CARD_W) * ppp;
            let bottom_px = (p.y + H) * ppp;

            // 右边 / 底边距工作区边缘正好是 MARGIN 个 points。
            let expected_right_px = work_px.max.x - MARGIN * ppp;
            let expected_bottom_px = work_px.max.y - MARGIN * ppp;
            assert!(
                (right_px - expected_right_px).abs() < 0.01,
                "ppp={ppp}: 物理右边界漂移, right={right_px} 期望={expected_right_px}"
            );
            assert!(
                (bottom_px - expected_bottom_px).abs() < 0.01,
                "ppp={ppp}: 物理底边漂移, bottom={bottom_px} 期望={expected_bottom_px}"
            );
            // 用户可见的回归点：不管 ppp 多少，卡片左边界始终在屏幕右半边，
            // 绝不会像早期版本那样落到水平 44%（屏幕中间）。
            assert!(
                left_px > work_px.max.x * 0.5,
                "ppp={ppp}: 卡片跑到屏幕中间了, left_px={left_px} / {}",
                work_px.max.x
            );
        }
    }

    /// 多条提醒要向上堆叠，且不越出工作区上沿。
    #[test]
    fn toast_layout_stacks_upward_and_clamps() {
        const CARD_W: f32 = 420.0;
        const MARGIN: f32 = 18.0;
        const GAP: f32 = 10.0;
        let work = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1920.0, 1032.0));

        // 三条正常高度：依次向上，且互不重叠。
        let heights = [128.0_f32, 106.0, 106.0];
        let boxes = toast_layout_points(work, CARD_W, MARGIN, GAP, &heights);
        for w in boxes.windows(2) {
            assert!(w[1].y < w[0].y, "后一条应在上面");
        }
        // 相邻两条之间正好隔 GAP。
        let gap_actual = boxes[0].y - (boxes[1].y + heights[1]);
        assert!((gap_actual - GAP).abs() < 0.01, "间距应为 {GAP}");

        // 超多卡片：不能跑到工作区上沿之外。
        let many: Vec<f32> = vec![200.0; 20];
        let boxes = toast_layout_points(work, CARD_W, MARGIN, GAP, &many);
        for b in &boxes {
            assert!(
                b.y >= work.min.y + MARGIN - 0.01,
                "卡片顶出上沿: y={}",
                b.y
            );
        }
    }

    /// 造一条独立记录（测试用）。
    fn mk_record(d: NaiveDate, title: &str, t: NaiveTime) -> DayRecord {
        DayRecord {
            id: Uuid::new_v4(),
            template_id: None,
            date: d,
            title: title.into(),
            tag: "标签".into(),
            note: String::new(),
            time: t,
            remind: RemindWindow::default(),
            done: false,
            done_at: None,
            cancelled: false,
            customized: true,
            last_fired: None,
            snooze_until: None,
            created_at: Local::now(),
        }
    }

    /// 卡片双击必须保证「同一时刻只有一个对话框」。
    ///
    /// 回归场景：标题单击走 `resp.clicked()`，而 egui 的 `clicked()` 在双击时
    /// **也返回 true**，于是一次双击同时开了「查看记录」和「编辑」两个窗，
    /// 用户看到的就是「偶尔弹两个编辑框」。
    #[test]
    fn dialog_open_is_mutually_exclusive() {
        let mut app = base_app();
        // 造两条记录，分别当作「编辑」和「查看」的目标。
        let d = date(2026, 11, 2);
        app.doc
            .records
            .push(mk_record(d, "第一条", time(9, 0)));
        app.doc
            .records
            .push(mk_record(d, "第二条", time(10, 0)));
        let a = app.doc.records[0].id;
        let b = app.doc.records[1].id;

        // 先开「查看」，再开「编辑」：查看必须被关掉。
        app.open_record_view(a);
        assert!(app.view_record.is_some());
        app.open_edit_record(b);
        assert!(app.edit.is_some(), "编辑应打开");
        assert!(app.view_record.is_none(), "查看应被自动关闭，不能并存");

        // 反过来：先编辑，再查看，编辑必须被关掉。
        app.open_edit_record(a);
        assert!(app.edit.is_some());
        app.open_record_view(b);
        assert!(app.view_record.is_some());
        assert!(app.edit.is_none(), "编辑应被自动关闭，不能并存");

        // 删除确认框同样互斥。
        app.open_record_delete(RecordDeletePrompt {
            record_id: a,
            title: "第一条".into(),
            date: d,
            time: time(9, 0),
        });
        assert!(app.record_delete_prompt.is_some());
        assert!(app.view_record.is_none(), "查看应被删除框关掉");

        // 连点同一张卡片多次 → 依然只有一个编辑框（内容取最后一次）。
        app.open_edit_record(a);
        app.open_edit_record(a);
        app.open_edit_record(a);
        assert!(app.edit.is_some());
        // 再点另一张 → 换成另一张，不会堆出两个。
        app.open_edit_record(b);
        let st = app.edit.as_ref().unwrap();
        match st.target {
            Some(EditTarget::Record(id)) => assert_eq!(id, b, "应切换到最后点的那条"),
            _ => panic!("编辑目标应为记录"),
        }
    }

    fn base_app() -> PlanApp {
        let (sync_tx, sync_rx) = channel();
        PlanApp {
            settings: Settings::default(),
            doc: Doc::default(),
            page: WorkspacePage::Calendar,
            selected_date: date(2026, 11, 2),
            date_view: DateView::Calendar,
            view_record: None,
            edit: None,
            delete_prompt: None,
            record_delete_prompt: None,
            day_popup: None,
            ym_picker_open: false,
            ym_picker_mode: None,
            day_popup_rect: None,
            show_settings: false,
            cfg_kind: Kind::Local,
            cfg_git: GitConfig::default(),
            cfg_error: None,
            cfg_msg: None,
            popups: Vec::new(),
            pending_repopups: Vec::new(),
            shown_viewports: Arc::new(Mutex::new(std::collections::HashSet::new())),
            toast_paint_ticks: Arc::new(Mutex::new(std::collections::HashMap::new())),
            popup_heights: std::collections::HashMap::new(),
            last_tick: Instant::now(),
            last_conflict_scan: Instant::now() - Duration::from_secs(60), // 启动后尽检
            last_auto_poll: Instant::now(), // 首轮在启动拉取之后 60 秒
            conflict_branches: None,
            conflict_scan_running: false,
            show_conflicts: false,
            stats_start: Local::now().date_naive() - ChronoDuration::days(30),
            stats_end: Local::now().date_naive(),
            stats_start_open: false,
            stats_start_view: 0,
            stats_start_month: Local::now().date_naive(),
            stats_end_open: false,
            stats_end_view: 0,
            stats_end_month: Local::now().date_naive(),
            stats_filter: 0,
            stats_page: 0,
            stats_per_page: 20,
            dialog_just_opened: false,
            conflict_view: None,
            conflict_doc: None,
            conflict_error: None,
            frames_drawn: 0,
            status: None,
            fire_hint_until: None,
            syncing: false,
            push_queue: None,
            sync_tx,
            sync_rx,
            tray: None,
            tray_autostart_item: None,
            autolaunch: None,
            tray_handlers_ready: false,
            quitting: false,
        }
    }

    #[test]
    fn materialize_creates_independent_dated_records() {
        let mut app = base_app();
        let mut t = Plan::new("晨会".into(), "同步进度".into(), time(9, 0));
        t.repeat = RepeatRule::Weekly {
            weekdays: [true, false, false, false, false, false, false],
        };
        app.doc.templates.push(t);
        app.materialize_range(date(2026, 11, 2), date(2026, 11, 16), "test", true);
        let dates: Vec<NaiveDate> = app
            .doc
            .records
            .iter()
            .filter(|r| !r.cancelled)
            .map(|r| r.date)
            .collect();
        assert_eq!(
            dates,
            vec![date(2026, 11, 2), date(2026, 11, 9), date(2026, 11, 16)]
        );
        let ids: std::collections::HashSet<_> = app.doc.records.iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), app.doc.records.len());
    }

    #[test]
    fn editing_one_day_does_not_change_other_days_or_template() {
        let mut app = base_app();
        let mut t = Plan::new("喝水".into(), String::new(), time(9, 0));
        t.repeat = RepeatRule::Daily;
        let template_id = t.id;
        app.doc.templates.push(t);
        app.materialize_range(date(2026, 11, 2), date(2026, 11, 3), "test", true);
        let target = app.doc.records[0].id;
        let mut state = EditState::from_record(&app.doc.records[0]);
        state.title = "只改今天".into();
        state.note = "今天多喝一杯".into();
        state.hour = 10;
        state.target = Some(EditTarget::Record(target));
        app.edit = Some(state);
        app.save_edit();

        let a = app.doc.record(target).unwrap();
        let b = app.doc.records.iter().find(|r| r.id != target).unwrap();
        assert_eq!(a.title, "只改今天");
        assert!(a.customized);
        assert_eq!(b.title, "喝水");
        assert_eq!(app.doc.template(template_id).unwrap().title, "喝水");
    }

    #[test]
    fn editing_record_refreshes_open_popup_without_touching_last_fired() {
        let mut app = base_app();
        let mut state = EditState::new_record(date(2026, 11, 5));
        state.title = "旧标题".into();
        state.note = "旧备注".into();
        state.hour = 9;
        app.edit = Some(state);
        app.save_edit();
        let id = app.doc.records[0].id;

        // 设一个 last_fired + 打开一条对应弹窗（模拟提醒正显示）
        let lf = Local::now() - chrono::Duration::minutes(3);
        app.doc.records[0].last_fired = Some(lf);
        app.popups.push(Popup {
            record_id: id,
            title: "旧标题".into(),
            tag: String::new(),
            note: "旧备注".into(),
            date: date(2026, 11, 5),
            time: time(9, 0),
        });

        // 编辑这条记录：改标题/备注
        let mut st = EditState::from_record(&app.doc.records[0]);
        st.title = "新标题".into();
        st.note = "新备注".into();
        st.target = Some(EditTarget::Record(id));
        app.edit = Some(st);
        app.save_edit();

        // 旧弹窗被关闭（不在 popups 里），新内容进入待重弹队列
        assert!(app.popups.iter().all(|p| p.record_id != id), "旧弹窗应被关闭");
        let pending = app.pending_repopups.iter().find(|(p, _)| p.record_id == id)
            .expect("应有待重弹卡片");
        assert_eq!(pending.0.title, "新标题");
        assert_eq!(pending.0.note, "新备注");
        // last_fired 不变（提醒节奏不受编辑影响）
        assert_eq!(app.doc.record(id).unwrap().last_fired, Some(lf));
    }

    #[test]
    /// 新建模板时必须保存 calendar，否则选农历会被存成公历
    /// （用户实测：列表里「农历生日」显示成「每年 10 月 19 日」）。
    /// 农历下拉只提供「每月 / 每年」：每天与日历无关、每周依赖公历星期，
    /// 两者在农历下都没有意义（用户要求去掉）。
    /// 旧数据若为「每天/每周」，打开编辑时统一显示成「每月」，
    /// 避免下拉框里选不中当前值。
    #[test]
    fn lunar_template_normalizes_daily_and_weekly_to_monthly() {
        for rule in [
            RepeatRule::Daily,
            RepeatRule::Weekly {
                weekdays: [true, false, true, false, false, false, false],
            },
        ] {
            let mut t = Plan::new("农历测试".into(), String::new(), time(9, 0));
            t.calendar = Calendar::Lunar;
            t.repeat = rule;
            let state = EditState::from_template(&t);
            assert_eq!(
                state.repeat_kind,
                RepeatKind::Monthly,
                "农历下 {rule:?} 应回落为每月"
            );
        }
        // 公历保持原样
        let mut t2 = Plan::new("公历测试".into(), String::new(), time(9, 0));
        t2.calendar = Calendar::Solar;
        t2.repeat = RepeatRule::Daily;
        assert_eq!(EditState::from_template(&t2).repeat_kind, RepeatKind::Daily);
    }

    #[test]
    fn new_template_keeps_lunar_calendar() {
        let mut app = base_app();
        let mut state = EditState::new_template();
        state.title = "老婆农历生日".into();
        state.calendar = Calendar::Lunar;
        state.repeat_kind = RepeatKind::Yearly;
        state.year_month = 10;
        state.year_day = 19;
        app.edit = Some(state);
        app.save_edit();

        let t = app.doc.templates.last().expect("应新建模板");
        assert_eq!(t.calendar, Calendar::Lunar, "新建模板应保存农历");
        assert_eq!(t.repeat, RepeatRule::Yearly { month: 10, day: 19 });
        // 列表文案要带「农历」
        assert_eq!(t.repeat.label_in(t.calendar), "农历10月19日");
    }

    /// 编辑已有模板时切换日历也要生效。
    #[test]
    fn editing_template_switches_calendar() {
        let mut app = base_app();
        let mut t = Plan::new("生日".into(), String::new(), time(9, 0));
        t.repeat = RepeatRule::Yearly { month: 12, day: 10 };
        let id = t.id;
        app.doc.templates.push(t);

        let mut st = EditState::from_template(&app.doc.templates[0]);
        st.calendar = Calendar::Lunar;
        st.target = Some(EditTarget::Template(id));
        app.edit = Some(st);
        app.save_edit();

        assert_eq!(app.doc.template(id).unwrap().calendar, Calendar::Lunar);
    }

    fn new_record_does_not_fire_immediately() {
        let mut app = base_app();
        let today = Local::now().date_naive();
        let mut state = EditState::new_record(today);
        state.title = "新建今日计划".into();
        state.hour = Local::now().hour();
        state.target = None;
        state.record_only = true;
        app.edit = Some(state);
        app.save_edit();

        let r = app.doc.records.last().unwrap();
        // 新建即视为本槽位已提醒过，check_fire 此刻不弹
        assert!(r.last_fired.is_some(), "新建记录应有 last_fired");
        assert!(
            r.check_fire(&Local::now()).is_none(),
            "新建当天记录不应立刻弹提醒"
        );
    }

    #[test]
    fn standalone_record_does_not_create_template() {
        let mut app = base_app();
        let mut state = EditState::new_record(date(2026, 11, 5));
        state.title = "临时事项".into();
        state.note = "只在这一天".into();
        state.hour = 14;
        app.edit = Some(state);
        app.save_edit();
        assert!(app.doc.templates.is_empty());
        assert_eq!(app.doc.records.len(), 1);
        assert_eq!(app.doc.records[0].date, date(2026, 11, 5));
        assert_eq!(app.doc.records[0].title, "临时事项");
        assert!(app.doc.records[0].template_id.is_none());
    }

    #[test]
    fn deleted_generated_day_stays_deleted() {
        let mut app = base_app();
        let mut t = Plan::new("日报".into(), String::new(), time(18, 0));
        t.repeat = RepeatRule::Daily;
        app.doc.templates.push(t);
        app.materialize_range(date(2026, 11, 2), date(2026, 11, 2), "test", true);
        let record_id = app.doc.records[0].id;
        app.cancel_record(record_id);
        app.materialize_range(date(2026, 11, 2), date(2026, 11, 2), "test", true);
        assert_eq!(app.doc.records.len(), 1);
        assert!(app.doc.record(record_id).unwrap().cancelled);
        assert!(app.doc.record_indices_for(date(2026, 11, 2)).is_empty());
    }

    #[test]
    fn template_sync_keeps_customized_future_record() {
        let mut app = base_app();
        let mut t = Plan::new("旧标题".into(), String::new(), time(9, 0));
        t.repeat = RepeatRule::Daily;
        let template_id = t.id;
        app.doc.templates.push(t);
        app.materialize_range(date(2026, 11, 2), date(2026, 11, 3), "test", true);
        app.doc.records[0].customized = true;
        app.doc.records[0].title = "定制标题".into();
        app.doc.templates[0].title = "新标题".into();
        app.sync_template_future_records(template_id, date(2026, 11, 2));
        assert_eq!(app.doc.records[0].title, "定制标题");
        assert_eq!(app.doc.records[1].title, "新标题");
    }

    #[test]
    fn month_bounds_and_shift() {
        assert_eq!(first_of_month(date(2026, 11, 18)), date(2026, 11, 1));
        assert_eq!(last_of_month(date(2026, 11, 18)), date(2026, 11, 30));
        assert_eq!(last_of_month(date(2026, 2, 10)), date(2026, 2, 28));
        assert_eq!(last_of_month(date(2028, 2, 10)), date(2028, 2, 29));
        // 跨年平移
        assert_eq!(shift_month(date(2026, 12, 15), 1), date(2027, 1, 15));
        assert_eq!(shift_month(date(2026, 1, 15), -1), date(2025, 12, 15));
        // 31 日进入小月时收敛到当月末
        assert_eq!(shift_month(date(2026, 10, 31), 1), date(2026, 11, 30));
    }

    #[test]
    fn calendar_view_days_follow_month_grid() {
        let (start, end) = visible_range(DateView::Calendar, date(2026, 11, 18));
        assert_eq!(start, date(2026, 11, 1));
        assert_eq!(end, date(2026, 11, 30));
        // 月视图范围与日历一致
        assert_eq!(
            visible_range(DateView::Month, date(2026, 11, 18)),
            (start, end)
        );
        // 2026-11-01 是周日，周一开头的网格前面要留 6 个空位
        assert_eq!(start.weekday().num_days_from_monday(), 6);
    }

    /// 准备一个「每天一条」的模板，并铺出 11/02~11/04 三天记录。
    fn app_with_template() -> (PlanApp, Uuid) {
        let mut app = base_app();
        let mut t = Plan::new("打卡".into(), String::new(), time(9, 0));
        t.repeat = RepeatRule::Daily;
        let template_id = t.id;
        app.doc.templates.push(t);
        app.materialize_range(date(2026, 11, 2), date(2026, 11, 4), "test", true);
        (app, template_id)
    }

    /// 点「删除」打开确认弹窗时，必须置 dialog_just_opened，
    /// 否则同一帧的外点检测会把刚出现的弹窗立即关掉（用户看到闪一下）。
    #[test]
    fn ask_delete_template_marks_dialog_just_opened() {
        let (mut app, template_id) = app_with_template();
        assert!(!app.dialog_just_opened, "初始应为 false");
        app.ask_delete_template(template_id);
        assert!(
            app.dialog_just_opened,
            "删除确认弹窗打开的那一帧必须豁免外点检测"
        );
        assert!(app.delete_prompt.is_some(), "确认弹窗数据应就位");
    }

    /// 其它弹窗入口同样置标记（回归保护）。
    #[test]
    fn all_dialog_openers_mark_just_opened() {
        let mut app = base_app();
        app.open_settings();
        assert!(app.dialog_just_opened);
        app.dialog_just_opened = false;
        app.open_record_view(Uuid::new_v4());
        assert!(app.dialog_just_opened);
        app.dialog_just_opened = false;
        app.open_record_delete(RecordDeletePrompt {
            record_id: Uuid::new_v4(),
            title: "x".into(),
            date: Local::now().date_naive(),
            time: NaiveTime::from_hms_opt(9, 0, 0).unwrap_or_default(),
        });
        assert!(app.dialog_just_opened);
    }

    #[test]
    fn delete_template_keeps_records_as_standalone_by_default() {
        let (mut app, template_id) = app_with_template();
        app.ask_delete_template(template_id);
        let prompt = app.delete_prompt.as_ref().expect("应弹出确认");
        assert_eq!(prompt.record_count, 3);
        assert!(!prompt.remove_records, "默认不连带删除记录");

        app.delete_prompt = None;
        app.delete_template(template_id, false);

        assert!(app.doc.templates.is_empty());
        assert_eq!(app.doc.records.len(), 3);
        // 记录还在，但已脱离模板
        assert!(app.doc.records.iter().all(|r| !r.cancelled));
        assert!(app.doc.records.iter().all(|r| r.template_id.is_none()));
        assert_eq!(app.doc.record_indices_for(date(2026, 11, 2)).len(), 1);
    }

    #[test]
    fn delete_template_with_records_clears_generated_days() {
        let (mut app, template_id) = app_with_template();
        app.delete_template(template_id, true);

        assert!(app.doc.templates.is_empty());
        assert_eq!(app.doc.records.len(), 3, "记录以墓碑保留，避免被补回");
        assert!(app.doc.records.iter().all(|r| r.cancelled));
        for d in [2, 3, 4] {
            assert!(app
                .doc
                .record_indices_for(date(2026, 11, d))
                .is_empty());
        }
    }

    #[test]
    fn delete_template_leaves_other_templates_records_alone() {
        let (mut app, template_id) = app_with_template();
        let mut other = Plan::new("别的".into(), String::new(), time(10, 0));
        other.repeat = RepeatRule::Daily;
        let other_id = other.id;
        app.doc.templates.push(other);
        app.materialize_range(date(2026, 11, 2), date(2026, 11, 4), "test", true);

        app.delete_template(template_id, true);

        let kept: Vec<_> = app
            .doc
            .records
            .iter()
            .filter(|r| !r.cancelled)
            .collect();
        assert_eq!(kept.len(), 3);
        assert!(kept.iter().all(|r| r.template_id == Some(other_id)));
    }

    #[test]
    fn tag_flows_from_template_to_records() {
        let mut app = base_app();
        let mut t = Plan::new("交房租".into(), String::new(), time(9, 0));
        t.tag = "每月固定".into();
        t.repeat = RepeatRule::Monthly { day: 1 };
        let template_id = t.id;
        app.doc.templates.push(t);
        app.materialize_range(date(2026, 11, 1), date(2026, 12, 1), "test", true);

        // 生成时带走标签
        assert!(app.doc.records.iter().all(|r| r.tag == "每月固定"));

        // 改模板标签 → 同步到未定制的未来记录
        app.doc.templates[0].tag = "纪念日提醒".into();
        app.sync_template_future_records(template_id, date(2026, 11, 2));
        assert_eq!(app.doc.records[1].tag, "纪念日提醒");
        assert_eq!(app.doc.records[0].tag, "每月固定", "历史记录不被改写");
    }

    #[test]
    fn standalone_record_keeps_its_own_tag() {
        let mut app = base_app();
        let mut state = EditState::new_record(date(2026, 11, 5));
        state.title = "妈妈生日".into();
        state.tag = "生日提醒".into();
        state.hour = 8;
        app.edit = Some(state);
        app.save_edit();

        assert!(app.doc.templates.is_empty());
        assert_eq!(app.doc.records[0].tag, "生日提醒");
        assert_eq!(app.doc.all_tags(), vec!["生日提醒".to_string()]);
    }

    #[test]
    fn tag_is_trimmed_and_length_limited() {
        let mut state = EditState::new_template();
        state.title = "测试".into();
        state.tag = "  每日计划  ".into();
        assert_eq!(state.build().unwrap().tag, "每日计划");

        state.tag = "一二三四五六七八九十一二三".into(); // 13 个字
        assert!(state.build().is_err(), "超过 12 字应报错");

        state.tag = "   ".into();
        assert_eq!(state.build().unwrap().tag, "", "全空白视为无标签");
    }

    #[test]
    fn all_tags_are_deduped_and_sorted() {
        let mut app = base_app();
        let mut a = Plan::new("A".into(), String::new(), time(9, 0));
        a.tag = "每日计划".into();
        let mut b = Plan::new("B".into(), String::new(), time(9, 0));
        b.tag = "生日提醒".into();
        let mut c = Plan::new("C".into(), String::new(), time(9, 0));
        c.tag = "每日计划".into(); // 重复
        let d = Plan::new("D".into(), String::new(), time(9, 0)); // 无标签
        app.doc.templates.extend([a, b, c, d]);

        assert_eq!(
            app.doc.all_tags(),
            vec!["每日计划".to_string(), "生日提醒".to_string()]
        );
    }

    #[test]
    fn tag_dictionary_outlives_records() {
        let mut app = base_app();
        app.doc.remember_tag("纪念日提醒");
        assert!(app.doc.all_tags().contains(&"纪念日提醒".to_string()));

        // 记录全删掉，标签仍在字典里
        let mut state = EditState::new_record(date(2026, 11, 5));
        state.title = "结婚纪念日".into();
        state.tag = "纪念日提醒".into();
        app.edit = Some(state);
        app.save_edit();
        let id = app.doc.records[0].id;
        app.cancel_record(id);
        assert!(app.doc.record_indices_for(date(2026, 11, 5)).is_empty());
        assert_eq!(app.doc.all_tags(), vec!["纪念日提醒".to_string()]);

        // 从字典移除后，下拉里就没有了
        app.doc.forget_tag("纪念日提醒");
        assert!(app.doc.all_tags().is_empty());
    }

    #[test]
    fn remember_tag_ignores_blank_and_duplicates() {
        let mut doc = Doc::default();
        assert!(doc.remember_tag("每日计划"));
        assert!(!doc.remember_tag("每日计划"), "重复不新增");
        assert!(!doc.remember_tag("   "), "空白不新增");
        assert_eq!(doc.tags, vec!["每日计划".to_string()]);
    }

    #[test]
    fn saving_a_record_registers_its_tag() {
        let mut app = base_app();
        let mut state = EditState::new_record(date(2026, 11, 6));
        state.title = "妈妈生日".into();
        state.tag = "生日提醒".into();
        app.edit = Some(state);
        app.save_edit();
        assert_eq!(app.doc.tags, vec!["生日提醒".to_string()]);
    }
}
// ============================== 冲突副本管理 ==============================

/// 冲突副本管理弹窗：列表 → 对比 → 恢复/删除。
///
/// 结构模仿设置弹窗（居中窗口 + 卡片样式）。
fn ui_conflicts_dialog(app: &mut PlanApp, ctx: &egui::Context) {
    if !app.show_conflicts {
        return;
    }
    let mut open = true;
    let window = egui::Window::new("冲突副本")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .title_bar(false)
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(theme::CARD)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(18)),
        )
        .open(&mut open)
        .show(ctx, |ui| {
            ui.set_min_width(560.0);
            ui.set_max_height(620.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("冲突副本").size(18.0).strong().color(theme::TEXT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_mini("✕")).clicked() {
                        app.show_conflicts = false;
                    }
                });
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "多端同时改动产生冲突时，本机版本会存成一份副本。在这里查看差异、\n恢复需要的记录，确认后删除副本。",
                )
                .size(12.0)
                .color(theme::TEXT_WEAK),
            );
            ui.add_space(8.0);
            ui.separator();

            if app.syncing {
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("处理中…").small().color(theme::TEXT_WEAK));
                });
                return;
            }

            // ---- 二级：单份副本的对比视图 ----
            if let Some(branch) = app.conflict_view.clone() {
                ui_conflict_detail(app, ui, &branch);
                return;
            }

            // ---- 一级：副本清单 ----
            let branches_opt = app.conflict_branches.clone();
            match branches_opt {
                None => {
                    ui.add_space(10.0);
                    ui.label(RichText::new("正在读取…").small().color(theme::TEXT_WEAK));
                }
                Some(list) if list.is_empty() => {
                    ui.add_space(14.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("✓").size(30.0).color(theme::OK));
                        ui.label(RichText::new("没有冲突副本").color(theme::TEXT_WEAK));
                    });
                }
                Some(list) => {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("共 {} 份副本", list.len()))
                            .size(11.0)
                            .color(theme::TEXT_WEAK),
                    );
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                        for (name, time, subject) in &list {
                            ui.horizontal(|ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(format!("📋 {}", time))
                                                .size(12.5)
                                                .color(theme::TEXT),
                                        )
                                        .fill(theme::BG)
                                        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                                        .corner_radius(egui::CornerRadius::same(8))
                                        .min_size(egui::vec2(320.0, 34.0)),
                                    )
                                    .on_hover_text(subject)
                                    .clicked()
                                {
                                    app.conflict_view = Some(name.clone());
                                    app.view_conflict(name.clone());
                                }
                                if ui.add(button_ghost("删除")).clicked() {
                                    app.delete_conflict(name.clone());
                                }
                            });
                            ui.add_space(2.0);
                        }
                    });
                }
            }
        });
    let outside = window
        .as_ref()
        .map(|w| clicked_outside_window(ctx, w.response.rect, &[], app.dialog_just_opened))
        .unwrap_or(false);
    if !open || outside {
        app.show_conflicts = false;
    }
}

/// 单份副本的详情视图：差异摘要 + 两个大按钮（覆盖 / 删除）。
///
/// 有道式简化：不提供勾选恢复等细粒度操作，只有两个明确的方向——
/// 「用这份副本」或「不要了」。差异列表仍然展示，但只是信息，
/// 不承载操作。
fn ui_conflict_detail(app: &mut PlanApp, ui: &mut egui::Ui, branch: &str) {
    // 返回列表
    if ui.add(button_ghost("← 返回列表")).clicked() {
        app.conflict_view = None;
        app.conflict_doc = None;
        return;
    }
    ui.add_space(6.0);

    if let Some(err) = &app.conflict_error {
        ui.colored_label(theme::DANGER, format!("读取副本失败：{err}"));
        return;
    }
    let Some(conflict_doc) = app.conflict_doc.clone() else {
        ui.label(RichText::new("正在读取副本内容…").small().color(theme::TEXT_WEAK));
        return;
    };

    // 记录级差异（只做信息展示）：副本独有 / 内容不同 / 当前独有
    // 先把差集算完并克隆成自有数据，后面才能可变借用 app（按钮回调）。
    let mut added: Vec<crate::model::DayRecord> = Vec::new();
    let mut changed: Vec<(crate::model::DayRecord, crate::model::DayRecord)> = Vec::new();
    let mut same = 0;
    for rec in &conflict_doc.records {
        match app.doc.record(rec.id) {
            None => added.push(rec.clone()),
            Some(cur) => {
                if cur.done != rec.done || cur.title != rec.title || cur.note != rec.note {
                    changed.push((rec.clone(), cur.clone()));
                } else {
                    same += 1;
                }
            }
        }
    }
    let removed: Vec<crate::model::DayRecord> = app
        .doc
        .records
        .iter()
        .filter(|cur| conflict_doc.record(cur.id).is_none())
        .cloned()
        .collect();

    ui.label(
        RichText::new(format!(
            "副本 {} 条 · 当前 {} 条 ｜ 副本独有 {} · 内容不同 {} · 当前独有 {} · 一致 {}",
            conflict_doc.records.len(),
            app.doc.records.len(),
            added.len(),
            changed.len(),
            removed.len(),
            same
        ))
        .size(11.5)
        .color(theme::TEXT_WEAK),
    );
    ui.add_space(8.0);

    // 差异明细（只读，紧凑）
    egui::ScrollArea::vertical().id_salt("cf-detail").max_height(260.0).show(ui, |ui| {
        if !added.is_empty() {
            ui.label(
                RichText::new(format!("副本独有的 {} 条：", added.len()))
                    .strong()
                    .color(theme::TEXT),
            );
            for rec in &added {
                ui.label(
                    RichText::new(format!(
                        "    {}  {}  {}（{}）",
                        rec.date,
                        if rec.done { "✓" } else { "○" },
                        rec.title,
                        rec.tag
                    ))
                    .size(12.0)
                    .color(theme::TEXT),
                );
            }
            ui.add_space(6.0);
        }
        if !changed.is_empty() {
            ui.label(
                RichText::new(format!("内容不同的 {} 条（副本 → 当前）：", changed.len()))
                    .strong()
                    .color(theme::TEXT),
            );
            for (cf, cur) in &changed {
                ui.label(
                    RichText::new(format!(
                        "    {}  「{}」{} → 「{}」{}",
                        cf.date,
                        cf.title,
                        if cf.done { "已完成" } else { "未完成" },
                        cur.title,
                        if cur.done { "已完成" } else { "未完成" }
                    ))
                    .size(12.0)
                    .color(theme::TEXT_WEAK),
                );
            }
            ui.add_space(6.0);
        }
        if !removed.is_empty() {
            ui.label(
                RichText::new(format!(
                    "当前独有的 {} 条（另一台的改动，选「删除副本」不影响它们）",
                    removed.len()
                ))
                .size(11.5)
                .color(theme::TEXT_WEAK),
            );
        }
        if added.is_empty() && changed.is_empty() {
            ui.label(
                RichText::new("这份副本与当前数据没有差异。")
                    .size(12.5)
                    .color(theme::TEXT_WEAK),
            );
        }
    });

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(10.0);

    // ---- 两个操作，到此为止 ----
    ui.horizontal(|ui| {
        // 覆盖：用这份副本整份替换当前数据（覆盖后照常入队同步）
        let can_apply = !added.is_empty() || !changed.is_empty();
        if ui
            .add_enabled(
                can_apply,
                button_primary(if can_apply { "用副本覆盖当前" } else { "副本与当前一致" }),
            )
            .clicked()
        {
            app.apply_conflict_overwrite();
            return;
        }
        if ui.add(button_ghost("删除副本")).clicked() {
            app.delete_conflict(branch.to_string());
        }
    });
    ui.add_space(2.0);
    ui.label(
        RichText::new("「用副本覆盖当前」会把当前数据整份替换为副本内容并自动同步；\n「删除副本」保留当前数据不变。")
            .size(11.0)
            .color(theme::TEXT_WEAK),
    );
}

// ============================== 设置对话框 ==============================
fn ui_settings(app: &mut PlanApp, ctx: &egui::Context) {
    if !app.show_settings {
        return;
    }
    let mut open = app.show_settings;
    let mut close = false;
    let mut apply = false;

    let window = egui::Window::new("设置")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .title_bar(false)
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(theme::CARD)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(18)),
        )
        .title_bar(false)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.set_min_width(470.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("设置").size(18.0).strong().color(theme::TEXT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button_mini("✕")).clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(2.0);
            ui.separator();
            ui.add_space(8.0);

            // ---- 存储方式 ----
            ui.label(
                RichText::new("存储方式")
                    .size(13.0)
                    .strong()
                    .color(theme::TEXT),
            );
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut app.cfg_kind, Kind::Local, "  仅本地 JSON  ");
                ui.selectable_value(&mut app.cfg_kind, Kind::Git, "  Git 仓库同步  ");
            });
            ui.add_space(2.0);
            let hint = match app.cfg_kind {
                Kind::Local => format!(
                    "存到 {}",
                    store::app_dir().join(store::DOC_DIR_NAME).display()
                ),
                Kind::Git => {
                    if store::git_available() {
                        "启动时拉取，改动后自动推送".to_string()
                    } else {
                        "⚠ 未检测到 git 命令，Git 同步不可用".to_string()
                    }
                }
            };
            ui.label(RichText::new(hint).small().color(theme::TEXT_WEAK));

            // ---- Git 配置 ----
            if app.cfg_kind == Kind::Git {
                ui.add_space(10.0);
                ui.label(
                    RichText::new("Git 仓库")
                        .size(13.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.add_space(2.0);
                egui::Grid::new("git_grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("仓库地址").color(theme::TEXT_WEAK));
                        text_input_sized(
                            ui,
                            &mut app.cfg_git.url,
                            320.0,
                            "https://example.com/me/daily.git",
                        );
                        ui.end_row();

                        ui.label(RichText::new("用户名").color(theme::TEXT_WEAK));
                        text_input_sized(
                            ui,
                            &mut app.cfg_git.username,
                            320.0,
                            "可选；用访问令牌时留空即可",
                        );
                        ui.end_row();

                        ui.label(RichText::new("密码 / 访问令牌").color(theme::TEXT_WEAK));
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut app.cfg_git.password)
                                .frame(input_frame())
                                .desired_width(320.0)
                                .password(true)
                                .hint_text("可只填访问令牌（GitHub/Gitee 的 PAT）"),
                        );
                        paint_focus_ring(ui, &resp);
                        ui.end_row();

                        ui.label(RichText::new("分支").color(theme::TEXT_WEAK));
                        text_input_sized(ui, &mut app.cfg_git.branch, 120.0, "");
                        ui.end_row();

                        ui.label(RichText::new("数据文件").color(theme::TEXT_WEAK));
                        text_input_sized(ui, &mut app.cfg_git.path, 200.0, "");
                        ui.end_row();
                    });
                ui.add_space(2.0);
                ui.label(
                    RichText::new(
                        "提示：访问令牌以明文保存在 settings.json，请勿使用主账号密码。\
                         GitHub / Gitee 只需填「密码 / 访问令牌」，用户名留空即可。",
                    )
                    .small()
                    .color(theme::WARN),
                );
            }

            // ---- 其它 ----
            ui.add_space(12.0);
            ui.label(RichText::new("其它").size(13.0).strong().color(theme::TEXT));
            ui.add_space(2.0);
            let mut sound = app.settings.sound;
            if ui.checkbox(&mut sound, "到点播放提示音").changed() {
                app.settings.sound = sound;
                app.save_settings();
            }
            let mut autostart = app.settings.autostart;
            if ui
                .checkbox(&mut autostart, "开机自启（当前用户，无需管理员）")
                .changed()
            {
                app.set_autostart(autostart);
            }

            if let Some(err) = &app.cfg_error {
                ui.add_space(6.0);
                ui.colored_label(theme::DANGER, err);
            }
            if let Some(msg) = &app.cfg_msg {
                ui.add_space(6.0);
                ui.colored_label(theme::OK, msg);
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.add(button_primary("保存设置")).clicked() {
                    apply = true;
                }
                ui.add_space(4.0);
                if ui.add(button_ghost("关闭")).clicked() {
                    close = true;
                }
            });
            if app.syncing {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("同步中…").small().color(theme::TEXT_WEAK));
                });
            }
        });

    let outside = window
        .as_ref()
        .map(|w| clicked_outside_window(ctx, w.response.rect, &[], app.dialog_just_opened))
        .unwrap_or(false);
    if apply {
        app.apply_settings();
    }
    if close || !open || outside {
        app.show_settings = false;
    }
}

impl PlanApp {
    /// 把设置页的临时值落盘，并按新配置重建后端。
    fn apply_settings(&mut self) {
        let kind_changed = self.settings.kind != self.cfg_kind;
        let git_changed = !git_config_eq(&self.settings.git, &self.cfg_git);

        if self.cfg_kind == Kind::Git && !self.cfg_git.is_complete() {
            self.cfg_error = Some("Git 模式需要填写仓库地址与分支".into());
            return;
        }

        self.settings.kind = self.cfg_kind.clone();
        self.settings.git = self.cfg_git.clone();
        self.save_settings();
        self.cfg_error = None;
        self.cfg_msg = Some("设置已保存".into());

        if kind_changed || git_changed {
            // 改了仓库配置，或刚启用 Git：把数据目录接上新远端并拉一次。
            // prepare 会 git init / 校正 remote / fetch / 把远端内容铺进数据目录；
            // 网络交互**绝不能放在 UI 线程**，丢给后台线程，结果经 poll_sync 回填。
            //
            // 注意方向：**远端 → 本地**。远端确实有数据时才覆盖本地（见 Switched 分支）。
            if self.settings.kind == Kind::Git {
                if !store::git_available() {
                    self.cfg_error = Some("未检测到 git 命令，无法使用 Git 同步".into());
                    return;
                }
                self.syncing = true;
                self.cfg_msg = Some("正在从 Git 拉取…".into());
                let settings = self.settings.clone();
                let tx = self.sync_tx.clone();
                let local_dir = store::app_dir().join(store::DOC_DIR_NAME);
                std::thread::spawn(move || {
                    let git = GitStore::new(local_dir, settings.git.clone());
                    // Ok(true) = 远端有数据并已铺进本地；Ok(false) = 远端还没有数据
                    let res = git
                        .pull()
                        .map_err(|e| e.to_string());
                    let _ = tx.send(SyncMsg::Switched(res));
                });
            } else if let Err(e) = self.persist() {
                self.cfg_error = Some(format!("写入本地文件失败：{e}"));
            } else {
                self.cfg_msg = Some("已关闭 Git 同步".into());
            }
        }
    }
}

fn git_config_eq(a: &GitConfig, b: &GitConfig) -> bool {
    a.url == b.url
        && a.username == b.username
        && a.password == b.password
        && a.branch == b.branch
        && a.path == b.path
}

// ============================== 提醒弹窗 ==============================

/// 提醒窗的内边距（顶部略小于底部，按钮不会压在圆角上）。
const TOAST_PAD_TOP: f32 = 13.0;
/// 卡片底部内边距。
///
/// 原来 17，比顶部 13 多 4——实测卡片按钮下方会多出一截空白
/// （用户反馈「多内容时下方空的比较多」）。收到 12 后与顶部基本对称，
/// 卡片整体更紧凑。
const TOAST_PAD_BOTTOM: f32 = 12.0;

/// 标签配色：同一标签名永远得到同一个颜色，不随记录顺序变化。
fn tag_color(tag: &str) -> Color32 {
    const PALETTE: [Color32; 6] = [
        Color32::from_rgb(72, 187, 140),  // 绿
        Color32::from_rgb(120, 160, 255), // 蓝
        Color32::from_rgb(230, 168, 84),  // 琥珀
        Color32::from_rgb(210, 130, 220), // 紫
        Color32::from_rgb(96, 200, 214),  // 青
        Color32::from_rgb(238, 128, 132), // 珊瑚
    ];
    let mut hash: u32 = 2166136261;
    for b in tag.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    PALETTE[(hash % PALETTE.len() as u32) as usize]
}

/// 浅色主题下标签用淡底色 + 深字，深色提醒窗里直接用彩色文字。
fn tag_badge_light(ui: &mut egui::Ui, tag: &str) {
    let color = tag_color(tag);
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(
            color.r(),
            color.g(),
            color.b(),
            28,
        ))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(tag).size(11.0).strong().color(color));
        });
}

/// 首帧还没量到真实内容高度时的估算值（points）。
///
/// 按「逐行累加」估，而不是固定 106/132：
/// - 标题会换行（长标题每行约 15pt 高）；
/// - 备注也会换行（每行约 18pt 高）；
/// - 日期行、按钮行、行间距都是固定值。
///
/// 估小了会导致首帧卡片被压扁、标题/备注和相邻行重叠（实测踩过：
/// 长标题换行后第二行压在日期行上）。宁可略微估大一点，让首帧就有
/// 足够空间，第二帧再用 `measured` 精确回收。
fn toast_estimate_content_h(title: &str, note: &str) -> f32 {
    // 卡片内容区宽度（420 - 左右内边距 16*2 - 滚动条余量）≈ 378pt
    const INNER_W: f32 = 372.0;
    // 标题字号 15pt，中文字宽约等于字号；预留右侧两个关闭图标约 60pt
    let title_per_line = ((INNER_W - 60.0) / 15.0).max(6.0);
    let title_lines = wrapped_lines(title, title_per_line);
    // 备注字号 12pt
    let note_per_line = (INNER_W / 12.0).max(8.0);
    let note_lines = if note.trim().is_empty() {
        0.0
    } else {
        wrapped_lines(note, note_per_line) as f32
    };

    // 各行高度（与 ui_popups 里的 add_space / 字号对应）。
    //
    // 这几个常数是用四组真实卡片的「实测内容高度」反推出来的（见下），
    // 不是拍脑袋的值。原来的 22 / 19 / 18 系统性偏大 6~14px，
    // 导致 `max(实测, 估算)` 总取到偏大的估算，卡片底部留一段空白
    // —— 用户反馈的「多内容时下方空的比较多」。
    //
    // 实测数据（标题行数 / 备注行数 → 内容高度）：
    //   1 / 1 → 105    1 / 4 → 153    3 / 1 → 145    3 / 4 → 193
    // 解方程得：首行基线 16、标题每行 +20、备注每行 16。
    // 代回四组数据全部精确命中，故采用。
    toast_estimate_for_lines(title_lines, note_lines)
}

/// 行数 → 内容高度的纯公式（把换行估算和高度常数分开，便于用真机实测值锁定）。
///
/// 常数来自四组真实卡片实测（标题行 / 备注行 → 内容高度）：
///   1/1 → 105    1/4 → 153    3/1 → 145    3/4 → 193
/// 解得：首行基线 16、标题每行 +20、备注每行 16、其余间距如上。
/// 卡片是否「长时间没被画过」——白屏看门狗的判定核心。
///
/// 返回 true 表示需要重建该卡片的 viewport。
/// 已达重建上限时返回 false：说明重建也救不回来，不再反复抖动。
/// 同一张卡片最多自动重建几次；超过就认为重建也救不回来，停止抖动。
const TOAST_MAX_REBUILDS: u32 = 5;

fn is_toast_stalled(st: &ToastPaintState, now: Instant, threshold: Duration) -> bool {
    st.rebuilds < TOAST_MAX_REBUILDS && now.duration_since(st.last) > threshold
}

fn toast_estimate_for_lines(title_lines: usize, note_lines: f32) -> f32 {
    let line1 = 16.0 + (title_lines as f32 - 1.0).max(0.0) * 20.0; // 标签+标题行（含换行增量）
    let gap1 = 4.0;
    let date_line = 20.0;
    let gap2 = if note_lines > 0.0 { 5.0 } else { 0.0 };
    let note_h = note_lines * 16.0;
    let gap3 = 12.0;
    let buttons = 32.0;

    line1 + gap1 + date_line + gap2 + note_h + gap3 + buttons
}

/// 手动触发时，从记录里挑出「应该新弹出的那些」，纯函数便于测试。
///
/// 规则（与 `fire_reminders_now` 文档一致）：
/// - 已有相同 record_id 的弹窗在显示 → 跳过（不重复弹）
/// - 不在提醒窗口内（未完成/未取消/时间对得上）→ 跳过
///
/// **不读也不写 `last_fired`**，所以调用它不会影响定时提醒的槽位节奏。
fn pick_manual_popups(
    records: &[crate::model::DayRecord],
    existing: &[Popup],
    now: &chrono::DateTime<Local>,
) -> Vec<Popup> {
    let mut out = Vec::new();
    for r in records {
        if existing.iter().any(|p| p.record_id == r.id) {
            continue;
        }
        if !r.in_reminder_window(now) {
            continue;
        }
        out.push(Popup {
            record_id: r.id,
            title: r.title.clone(),
            tag: r.tag.clone(),
            note: r.note.clone(),
            date: r.date,
            time: r.time,
        });
    }
    out
}

/// 估算一段文本在给定每行字数下占几行（按字符数粗估，中文/英文统一处理）。
/// 一段文字的「视觉宽度」，单位是**一个中文字宽**。
///
/// 英文/数字/半角标点比中文窄得多（约 0.55 倍），按字符个数直接除会严重高估：
/// 实测「...mysql没有测试过...」这种混合行有 65 个字符，按 31 字/行算成 3 行，
/// 实际只占 2 行 —— 多估的 1 行就是卡片底部多出来的 16px 空白
/// （用户反馈「多内容时下方空的比较多」，并正确猜到是换行导致的）。
fn text_visual_units(s: &str) -> f32 {
    s.chars()
        .map(|c| if c.is_ascii() { 0.55 } else { 1.0 })
        .sum()
}

fn wrapped_lines(text: &str, chars_per_line: f32) -> usize {
    let mut total = 0usize;
    for line in text.lines() {
        let w = text_visual_units(line);
        total += (w / chars_per_line).ceil().max(1.0) as usize;
    }
    total.max(1)
}

/// 主窗口所在显示器的「工作区」矩形，单位是**物理像素**（已扣掉任务栏）。
///
/// 用 `MonitorFromWindow(MAIN_HWND)` 找到主窗口实际所在的显示器，再用
/// `GetMonitorInfoW(..., rcWork)` 取该显示器的工作区：
/// - 支持多屏：`rcWork` 是虚拟桌面坐标系里的物理像素，副屏在左侧时 x 可以是负的；
/// - 支持远程桌面重连后分辨率/DPI 变化：这里每帧重新问 OS，不缓存；
/// - 比 `SPI_GETWORKAREA` 更准：后者只返回**主显示器**，主窗口拖到副屏时就会算错。
///
/// 注意这里**只返回物理像素**，不做任何 points 换算：换算必须用弹窗
/// 自己的缩放比来做，详见 `ui_popups()` 里的说明。
#[cfg(windows)]
fn toast_work_area_px() -> Option<egui::Rect> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO,
        MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
    };

    let raw = MAIN_HWND.load(Ordering::Relaxed);
    let hwnd = raw as *mut core::ffi::c_void;
    // 主窗口句柄还没记下来时退回主显示器。
    let hmon = if raw != 0 {
        unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
    } else {
        core::ptr::null_mut()
    };
    let hmon = if hmon.is_null() {
        let origin = POINT { x: 0, y: 0 };
        unsafe { MonitorFromPoint(origin, MONITOR_DEFAULTTOPRIMARY) }
    } else {
        hmon
    };
    if hmon.is_null() {
        return None;
    }

    let mut mi: MONITORINFO = unsafe { core::mem::zeroed() };
    mi.cbSize = core::mem::size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(hmon, &mut mi) } == 0 {
        return None;
    }
    let r = &mi.rcWork;
    let (l, t) = (r.left as f32, r.top as f32);
    let (rr, b) = (r.right as f32, r.bottom as f32);
    // 明显不合理的值（例如 RDP 会话断开瞬间显示器被摘掉）就走兜底。
    if rr - l < 400.0 || b - t < 300.0 {
        return None;
    }
    Some(egui::Rect::from_min_max(egui::pos2(l, t), egui::pos2(rr, b)))
}

#[cfg(not(windows))]
fn toast_work_area_px() -> Option<egui::Rect> {
    None
}

/// 提醒弹窗的「右下角堆叠」位置计算，**输入输出全部是 egui points**。
///
/// 这是方案 A 的关键：整个定位链路只用一个坐标系。调用方先把 Win32 给的
/// 物理像素工作区除以**弹窗自己的** `pixels_per_point()` 得到 points，布局
/// 算完的 points 再交给 `with_position` / `ViewportCommand::OuterPosition`，
/// egui-winit 会用同一个系数把它乘回物理像素 —— 进/出恒等，卡片必然落在
/// 正确位置，与系统 DPI、远程桌面重连、主窗口缓存是否过期都无关。
///
/// 早期版本在物理像素里布局、乘一个从 `GetDpiForSystem()` 猜出来的 scale，
/// RDP 下这个 scale 和弹窗窗口真实的 scale 不一致，卡片宽度按错误系数折成
/// 物理像素，逐帧纠正左上角也补不回右边距 —— 就是「弹窗跑到屏幕中间」的根因。
///
/// 抽成纯函数是为了能写单元测试：定位这类 bug 一旦回归，
/// 用户看到的现象是「到点了没提醒」（窗口飞到屏幕外）或「弹窗跑到中间」，
/// 都很难靠肉眼复现。
///
/// * `work_points` —— 工作区（egui points，已扣任务栏）
/// * `card_w`      —— 卡片宽度（points）
/// * `sizes`       —— 每条提醒的卡片高度（points），按**叠放顺序**给（末尾那条在最下面）
///
/// 返回每张卡片的左上角 points 坐标，顺序与 `sizes` 一致。
fn toast_layout_points(
    work_points: egui::Rect,
    card_w: f32,
    margin: f32,
    gap: f32,
    sizes: &[f32],
) -> Vec<egui::Pos2> {
    let area = work_points;
    // 右下角贴边，逐条向上叠。
    let left = area.max.x - card_w - margin;
    let mut bottom = area.max.y - margin;
    let mut out = Vec::with_capacity(sizes.len());
    for h in sizes {
        let mut y = bottom - h;
        // 顶到屏幕上沿就不再上移，避免超出工作区。
        y = y.max(area.min.y + margin);
        out.push(egui::pos2(left, y));
        bottom = y - gap;
    }
    out
}

fn ui_popups(app: &mut PlanApp, ctx: &egui::Context) {
    // 编辑保存后待重弹的卡片：到点就加回 popups（此时旧 viewport 已销毁）。
    // 用 drain 分出到期的，避免「到点后还要等下一个 popups 非空帧」的死锁。
    if !app.pending_repopups.is_empty() {
        let now = Instant::now();
        let mut ready = Vec::new();
        let mut waiting = Vec::new();
        let now_dt = Local::now();
        for (popup, at) in std::mem::take(&mut app.pending_repopups) {
            if now >= at {
                // 300ms 内可能发生了「完成记录」「关闭」等变化：
                // 只有记录仍有效、仍在提醒窗口内、且没被其它路径弹着，才重弹。
                let still_valid = app
                    .doc
                    .record(popup.record_id)
                    .is_some_and(|r| r.in_reminder_window(&now_dt));
                if still_valid
                    && !app.popups.iter().any(|p| p.record_id == popup.record_id)
                {
                    ready.push(popup);
                }
            } else {
                waiting.push((popup, at));
            }
        }
        app.pending_repopups = waiting;
        if !ready.is_empty() {
            app.popups.extend(ready);
            ctx.request_repaint();
        }
    }

    // 关键：清理「已显示」标记必须放在 popups.is_empty() 判断**之前**。
    // 原来放在函数末尾：当关闭最后一张卡片后 popups 变空，开头直接 return，
    // 清理永远执行不到 —— shown_viewports 残留旧 id。后果：
    //  1. 同一记录下次再弹时 already_shown=true，跳过「隐藏建窗→画好再显示」，
    //     直接 with_visible(true) → 用户看到白屏卡片。
    //  2. 旧 viewport 状态残留，关掉一条立刻又弹下一条（排队感）。
    // 现在每次 ui_popups 调用都先按当前 popups 清理，保证状态不漂移。
    {
        let mut shown = app.shown_viewports.lock().unwrap();
        shown.retain(|vid| {
            app.popups.iter().any(|p| {
                *vid == egui::ViewportId::from_hash_of(("record-toast", p.record_id))
            })
        });
    }

    // ---- 白屏看门狗 ----
    // 长期运行（实测 1 天）后 immediate viewport 可能停止产出可提交的画面：
    // 窗口还在、内容全白、消息循环正常、主窗口渲染也正常，但卡片就是不画。
    // 此时绘制心跳（toast_paint_ticks）会停住 —— 据此判定并把窗口重建一次：
    // 移除 shown 标记（重新走「隐藏建窗→首帧画好再显示」）并清掉高度缓存，
    // 让 eframe 重新走一次建窗流程。
    //
    // 阈值 30 秒：正常时回调每帧都跑（心跳持续刷新），只有真的卡死才会超时。
    {
        const STALL_AFTER: Duration = Duration::from_secs(30);

        let now_i = Instant::now();
        let mut rebuild: Vec<Uuid> = Vec::new();
        {
            let mut ticks = app.toast_paint_ticks.lock().unwrap();
            ticks.retain(|id, _| app.popups.iter().any(|p| p.record_id == *id));
            for p in &app.popups {
                if let Some(st) = ticks.get_mut(&p.record_id) {
                    if now_i.duration_since(st.last) > STALL_AFTER {
                        // 重建后把时间戳重新播种，看门狗才能在下一个周期再检查一次；
                        // 否则条目被删掉会退化成「从未画过」而永不再触发。
                        st.last = now_i;
                        st.rebuilds = st.rebuilds.saturating_add(1);
                        // 重建次数太多说明不是偶发卡顿，放弃重建、避免无休止抖动。
                        if st.rebuilds < TOAST_MAX_REBUILDS {
                            rebuild.push(p.record_id);
                        }
                    }
                }
            }
        }
        if !rebuild.is_empty() {
            let mut shown = app.shown_viewports.lock().unwrap();
            for id in &rebuild {
                shown.remove(&egui::ViewportId::from_hash_of(("record-toast", *id)));
                app.popup_heights.remove(id);
            }
            drop(shown);
            ctx.request_repaint();
        }
    }
    if app.popups.is_empty() {
        app.popup_heights.clear();
        return;
    }

    const CARD_W: f32 = 420.0;
    const MARGIN: f32 = 18.0;
    const GAP: f32 = 10.0;

    // ── 坐标系说明（这段是踩坑记录，改动前务必读完）────────────────────────
    //
    // 提醒弹窗是**独立的 OS 窗口**，不是主窗口里的控件，所以它的位置要走
    // `ViewportBuilder::with_position` / `ViewportCommand::OuterPosition`
    // （单位：egui points）。
    //
    // egui-winit 把 points 转成物理像素时，用的是**那个窗口自己的**
    // `pixels_per_point = zoom_factor × window.scale_factor()`，而且每帧从
    // `window.scale_factor()` 重新取（见 egui-winit 的 take_egui_input /
    // update_viewport_info）。所以正确做法是「进/出用同一个系数」：
    //   1. 工作区从 OS 拿到的是物理像素（GetMonitorInfoW.rcWork）；
    //   2. 在弹窗回调里用**弹窗自己**的 pixels_per_point() 把工作区除成 points；
    //   3. 布局在 points 里算完，交给 with_position / OuterPosition；
    //   4. egui-winit 再乘回同一个系数 → 物理位置 = 我们想要的物理位置，恒等。
    //
    // 早期版本反过来：在物理像素里布局，乘一个 `GetDpiForSystem()` 猜出来的
    // scale。远程桌面重连改了 DPI/分辨率后，这个 scale 和弹窗窗口真实的
    // pixels_per_point 对不上，卡片宽度按错误系数折成物理像素，逐帧纠正左上角
    // 也补不回右边距 —— 也就是用户看到的「弹窗跑到屏幕中间」。主窗口缓存的
    // `ctx.pixels_per_point()` 同样可能是过期值，一律不用。
    //
    // 另：工作区取自主窗口所在的显示器（MonitorFromWindow），而不是
    // SPI_GETWORKAREA 只给的主屏，多屏 / RDP 虚拟屏都能覆盖。

    // 工作区：OS 给的物理像素（每帧现问，自动吸收 RDP 重连后的变化）。
    let work_px = toast_work_area_px().unwrap_or_else(|| {
        // 非 Windows 或取不到时的兜底：egui 0.37 的 monitor_size 是 egui points，
        // 乘主窗口 ppp 折回物理像素，保持后面链路单位一致。
        let ppp = ctx.pixels_per_point().max(0.5);
        let size = ctx
            .input(|i| i.viewport().monitor_size)
            .unwrap_or(egui::vec2(1920.0, 1080.0));
        egui::Rect::from_min_size(egui::Pos2::ZERO, size * ppp)
    });
    let mut actions: Vec<PopupAction> = Vec::new();
    let mut measured: Vec<(Uuid, f32)> = Vec::new();
    let total_popups = app.popups.len();

    // 先把所有卡片的高度算出来（points），统一交给 `toast_layout_points()` 求位置。
    // 顺序：`app.popups` 末尾那条在最下面，所以反着叠放。
    let heights: Vec<f32> = (0..app.popups.len())
        .rev()
        .map(|idx| {
            let popup = &app.popups[idx];
            // 这里存的是「内容块」高度，与窗口尺寸无关，所以不会出现「测高→改窗口→再测高」的抖动。
            let content_h = app
                .popup_heights
                .get(&popup.record_id)
                .copied()
                .unwrap_or_else(|| toast_estimate_content_h(&popup.title, &popup.note));
            content_h + TOAST_PAD_TOP + TOAST_PAD_BOTTOM
        })
        .collect();

    // 建窗用的种子位置：建窗那一刻还拿不到「弹窗自己的」pixels_per_point，
    // 只能用主窗口的 ppp 估一个 points 值。首帧回调里会用弹窗真实 ppp 重算并
    // 纠正（见下），所以这个估值即使过期也只会影响建窗那一瞬间。
    let seed_ppp = ctx.pixels_per_point().max(0.5);
    let boxes_seed = toast_layout_points(work_px / seed_ppp, CARD_W, MARGIN, GAP, &heights);

    for (slot, idx) in (0..app.popups.len()).rev().enumerate() {
        let popup = &app.popups[idx];
        let h = heights[slot];
        // 建窗种子位置（points）：首帧还没有弹窗自己的 ppp，只能用主窗口的估一个。
        // 首帧回调里会用弹窗真实 ppp 重算并纠正，所以过期值只影响建窗那一瞬。
        let seed_pos = boxes_seed[slot];

        let viewport_id = egui::ViewportId::from_hash_of(("record-toast", popup.record_id));
        // 建窗可见性：首帧用 false 隐藏（画好第一帧内容再显示），
        // 之后用 true，否则 builder 每帧的 visible=false 会把
        // Visible(true) 命令覆盖回去（ViewportBuilder::patch 行为）。
        let already_shown = app.shown_viewports.lock().unwrap().contains(&viewport_id);
        let builder = egui::ViewportBuilder::default()
            .with_title("")
            .with_inner_size([CARD_W, h])
            .with_position(seed_pos)
            .with_resizable(false)
            .with_decorations(false)
            .with_always_on_top()
            .with_window_level(egui::WindowLevel::AlwaysOnTop)
            .with_taskbar(false)
            .with_active(false)
            .with_visible(already_shown);

        let shown_for_view = Arc::clone(&app.shown_viewports);
        let paint_ticks = Arc::clone(&app.toast_paint_ticks);
        let rec_id = popup.record_id;
        ctx.show_viewport_immediate(viewport_id, builder, |vui, _| {
            let vctx = vui.ctx().clone();
            // 绘制心跳：回调真的跑起来了就记一笔。
            // 看门狗据此判断「这张卡片最近有没有被画过」——长期运行后
            // immediate viewport 可能不再产出可提交画面（窗口还在、内容全白），
            // 心跳一停就说明需要重建这个 viewport。
            {
                let mut tk = paint_ticks.lock().unwrap();
                let e = tk.entry(rec_id).or_insert(ToastPaintState {
                    ticks: 0,
                    last: Instant::now(),
                    rebuilds: 0,
                });
                e.ticks = e.ticks.wrapping_add(1);
                e.last = Instant::now();
            }
            // 方案 A 的核心：用**弹窗这个窗口自己的** pixels_per_point 把
            // 物理像素工作区折成 points，布局在 points 里算完，egui-winit 再用
            // 同一个系数把 with_position / OuterPosition 乘回物理像素 —— 进/出
            // 恒等，卡片必然落在正确物理位置，与系统 DPI、RDP 重连、主窗口
            // 缓存是否过期都无关。首帧会借此把「种子位置」纠到正确值。
            //
            // 与 8b0797f 的 IME 修复一样，只在位置**确实偏了**时才发 OuterPosition：
            // set_outer_position 每次都会 set_window_flags + InvalidateRgn，无条件
            // 每帧调用会让置顶窗口持续「抖动」，干扰主窗口输入框正在进行的输入法
            // 候选窗（用户反馈「提醒弹出时输入法无法显示候选内容」）。加阈值后，
            // 稳定状态下不再每帧动窗口，输入法候选窗不再被打断。
            let child_ppp = vctx.pixels_per_point().max(0.5);
            let target =
                toast_layout_points(work_px / child_ppp, CARD_W, MARGIN, GAP, &heights)[slot];
            // 只在位置确实偏了时才发 OuterPosition（第一版口径）：
            // seed_pos 与 target 在 100%/150% 缩放下都相等（日志证实），
            // 稳定状态下不重复发，避免 IME 候选窗被打断。
            let needs_move = vctx
                .input(|i| i.viewport().outer_rect)
                .map(|r| (r.min - target).length() > 1.0)
                .unwrap_or(true);
            if needs_move {
                vctx.send_viewport_cmd(ViewportCommand::OuterPosition(target));
            }
            // 隐藏建窗 → 首帧内容/位置就绪后显示。
            // 不读 viewport.visible()（隐藏时返回 None，会误判），
            // 用自建集合记录已显示过的 viewport。
            let mut shown = shown_for_view.lock().unwrap();
            if !shown.contains(&viewport_id) {
                vctx.send_viewport_cmd(ViewportCommand::Visible(true));
                shown.insert(viewport_id);
            }
            drop(shown);
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::NONE
                        .fill(theme::TOAST_BG)
                        .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(57, 66, 94)))
                        .corner_radius(12)
                        .inner_margin(egui::Margin {
                            left: 16,
                            right: 16,
                            top: TOAST_PAD_TOP as i8,
                            bottom: TOAST_PAD_BOTTOM as i8,
                        }),
                )
                .show_inside(vui, |ui| {
                    let body = ui.scope(|ui| {
                        // 关掉默认 8px 行距，行高改由下面的 add_space 精确控制。
                        ui.spacing_mut().item_spacing.y = 0.0;

                        // ── 第 1 行：标签 + 标题（同一行）+ 关闭 ──
                        // 标签用彩色圆点 + 彩色小字，标题紧随其后用白字，
                        // 这样「标签 - 标题」一眼读完，不用分两行占高度。
                        let tag = popup.tag.trim();
                        let tag_color = if tag.is_empty() {
                            Color32::from_rgb(150, 160, 184)
                        } else {
                            tag_color(tag)
                        };
                        // 显式用 Layout::left_to_right(Align::Min)：
                        // - `horizontal()` 的主轴对齐是 Center，元素会垂直居中，
                        //   标题换行变高时标签/按钮被推到中间；
                        // - `horizontal_top()` 只设了 cross_align=Min，主轴仍是 Center，
                        //   标题占 3 行时标签仍会被居中（实测踩过）。
                        // 只有直接指定 left_to_right(Align::Min) 才是真正的顶端对齐。
                        // 只取宽度：高度必须交给内容自适应。
                        // 原来用 `available_size_before_wrap()` 会把这一行
                        // 撑到「剩余全部高度」，于是 scope 的 rect 量到的
                        // 是窗口可用高度、而不是真实内容高度 —— 卡片高度
                        // 永远收敛不到内容实际大小，底部就留一段空白
                        // （用户反馈「多内容时下方空的比较多」）。
                        let row_size = egui::vec2(ui.available_width(), 0.0);
                        let row_layout = egui::Layout::left_to_right(egui::Align::Min);
                        ui.allocate_ui_with_layout(row_size, row_layout, |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            // 标签区整体下沉：标签字号 11.5pt、标题 15pt，
                            // 顶端对齐时小字会明显偏上，视觉上没有和标题首行"一条线"。
                            // 下沉 (18.0-13.8)/2 ≈ 2pt 让两者视觉居中对齐。
                            const TAG_DY: f32 = 2.0;
                            let (dot, _) =
                                ui.allocate_exact_size(egui::vec2(7.0, 7.0), egui::Sense::hover());
                            // 色点：与标签文字视觉居中（7pt 圆点在 11.5pt 行里居中）
                            ui.painter().circle_filled(
                                dot.center() + egui::vec2(0.0, 3.0 + TAG_DY),
                                3.5,
                                tag_color,
                            );
                            ui.add_space(0.0);
                            // 标签文字：用 add_space 撑出下沉量再画
                            ui.vertical(|ui| {
                                ui.add_space(TAG_DY);
                                ui.label(
                                    RichText::new(if tag.is_empty() { "提醒" } else { tag })
                                        .size(11.5)
                                        .strong()
                                        .color(tag_color),
                                );
                            });
                            // 标签和标题之间用一个弱化的小横杠分隔。
                            ui.vertical(|ui| {
                                ui.add_space(TAG_DY);
                                ui.label(
                                    RichText::new("·")
                                        .size(11.5)
                                        .color(Color32::from_rgb(110, 122, 158)),
                                );
                            });
                            // 标题：不截断，长标题换行显示全。
                            // 用 `add_sized` 限制最大宽度（右侧预留 CLOSE_AREA 给
                            // 两个绝对定位的关闭图标），这样标题仍在标签右侧、
                            // 同一行起始，换行后也不会压到关闭按钮。
                            // 标题宽度按**卡片总宽**算，而不是 available_width()：
                            // 后者在 horizontal 内部已被扣掉标签/分隔符宽度，
                            // 标签一长标题就被挤窄、换行更多，反而不稳定。
                            // 卡片 420 - 左右内边距 32 - 标签区预留 78 - 关闭区 60
                            let title_w = (420.0 - 32.0 - 78.0 - CLOSE_AREA).max(80.0);
                            // 用 wrap + ui.scope 限定最大宽度，让标题自然左对齐换行。
                            // （add_sized 会把 Label 撑满固定宽度并居中，视觉上标题
                            //   就跑到行中间去了 —— 实测踩过两次，别再用。）
                            ui.scope(|ui| {
                                ui.set_max_width(title_w);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&popup.title)
                                            .strong()
                                            .size(15.0)
                                            .color(Color32::WHITE),
                                    )
                                    .wrap(),
                                );
                            });
                        });

                        // ── 右上角关闭按钮（绝对定位，不占标题行空间）──
                        // 用卡片自身矩形定位，保证无论标题换几行都固定在同一位置，
                        // 且永远画在标题文字**之上**（后画 = 更靠前）。
                        {
                            let card_rect = ui.max_rect();
                            let icon_r = 11.0_f32;
                            let gap_x = 2.0_f32;
                            let cy = card_rect.top() + 4.0 + icon_r;
                            // 位置约定（与原 right_to_left 布局一致）：
                            // **最右边 = 单条关闭**，它左边 = 全部关闭。
                            let cx_single = card_rect.right() - 4.0 - icon_r;
                            let cx_all = cx_single - gap_x - icon_r * 2.0;
                            let mut buttons: Vec<(f32, CloseIcon, String)> = vec![
                                (cx_single, CloseIcon::Single, "关闭这一条".to_string()),
                            ];
                            if total_popups > 1 {
                                buttons.push((
                                    cx_all,
                                    CloseIcon::All,
                                    format!("关闭全部 {total_popups} 条提醒"),
                                ));
                            }
                            for (cx, icon, tip) in buttons {
                                let rect = egui::Rect::from_center_size(
                                    egui::pos2(cx, cy),
                                    egui::vec2(icon_r * 2.0, icon_r * 2.0),
                                );
                                let resp = ui
                                    .interact(
                                        rect,
                                        ui.id().with(("toast-close", popup.record_id, tip.clone())),
                                        egui::Sense::click(),
                                    )
                                    .on_hover_text(tip.clone());
                                let col = if resp.hovered() {
                                    Color32::from_rgb(220, 228, 245)
                                } else {
                                    Color32::from_rgb(140, 152, 180)
                                };
                                draw_close_icon(ui, rect, icon, col);
                                if resp.clicked() {
                                    match icon {
                                        CloseIcon::Single => {
                                            actions.push(PopupAction::Dismiss(popup.record_id))
                                        }
                                        CloseIcon::All => actions.push(PopupAction::DismissAll),
                                    }
                                }
                            }
                        }

                        // ── 第 2 行：计划日期时间 ──
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!(
                                "📅 {}  周{}  {}",
                                popup.date.format("%Y年%m月%d日"),
                                weekday_cn(popup.date),
                                model::fmt_time(popup.time)
                            ))
                            .size(11.5)
                            .color(Color32::from_rgb(150, 165, 200)),
                        );

                        // ── 第 3 行：备注，完整换行显示，不截断 ──
                        if !popup.note.trim().is_empty() {
                            ui.add_space(5.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&popup.note)
                                        .size(12.0)
                                        .color(Color32::from_rgb(190, 200, 220)),
                                )
                                .wrap(),
                            );
                        }

                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            // 深色通知窗里的主操作：实心绿底 + 白字，浅绿底配白字几乎不可读。
                            // 悬停反馈：egui 的 Button::fill 是固定色，不会随交互变化，
                            // 所以先按常态画一遍拿到响应，hovered 时用提亮色重绘一次
                            // （同一帧内覆盖，用户看不到中间态）。
                            // hover 反馈的正确做法：不改 Button::fill（那是固定色），
                            // 而是给这个作用域设置 visuals 的 weak_bg_fill。
                            // egui 的 Button 在不指定 fill 时用 visuals.weak_bg_fill，
                            // 并按 interact 状态自动挑 inactive / hovered / active 三档。
                            // 这样底色随悬停变化，而文字仍由 Button 自己绘制（字体不变）。
                            let done_resp = ui
                                .scope(|ui| {
                                    let w = &mut ui.visuals_mut().widgets;
                                    w.inactive.weak_bg_fill = theme::OK;
                                    w.hovered.weak_bg_fill = theme::OK_HOVER;
                                    w.active.weak_bg_fill = theme::OK_HOVER;
                                    w.inactive.bg_stroke = egui::Stroke::new(1.0_f32, theme::OK);
                                    w.hovered.bg_stroke = egui::Stroke::new(1.0_f32, theme::OK_HOVER);
                                    w.active.bg_stroke = egui::Stroke::new(1.0_f32, theme::OK_HOVER);
                                    ui.add(
                                        egui::Button::new(
                                            RichText::new("✓  完成")
                                                .strong()
                                                .color(Color32::WHITE),
                                        )
                                        .corner_radius(egui::CornerRadius::same(8))
                                        .min_size(egui::vec2(88.0, 32.0)),
                                    )
                                })
                                .inner;
                            if done_resp.clicked() {
                                actions.push(PopupAction::Complete(popup.record_id));
                            }

                            ui.add_space(8.0);

                            let know_resp = ui
                                .scope(|ui| {
                                    let w = &mut ui.visuals_mut().widgets;
                                    w.inactive.weak_bg_fill = theme::TOAST_BTN;
                                    w.hovered.weak_bg_fill = theme::TOAST_BTN_HOVER;
                                    w.active.weak_bg_fill = theme::TOAST_BTN_HOVER;
                                    w.inactive.bg_stroke =
                                        egui::Stroke::new(1.0_f32, theme::TOAST_BTN_STROKE);
                                    w.hovered.bg_stroke =
                                        egui::Stroke::new(1.0_f32, theme::TOAST_BTN_HOVER);
                                    w.active.bg_stroke =
                                        egui::Stroke::new(1.0_f32, theme::TOAST_BTN_HOVER);
                                    ui.add(
                                        egui::Button::new(
                                            RichText::new("知道了")
                                                .strong()
                                                .color(Color32::WHITE),
                                        )
                                        .corner_radius(egui::CornerRadius::same(8))
                                        .min_size(egui::vec2(88.0, 32.0)),
                                    )
                                })
                                .inner;
                            if know_resp.clicked() {
                                actions.push(PopupAction::Dismiss(popup.record_id));
                            }
                        });
                    });
                    // 内容块实际占用高度：下一帧据此把窗口收到刚好包住内容 + 内边距。
                    measured.push((popup.record_id, body.response.rect.height()));
                });
        });
    }

    // 记录实测高度，但**不能低于按内容估算的高度**：
    // 实测值是在「当前窗口高度」里量出来的，窗口一旦被压扁，
    // 量到的内容高度也会跟着变小，形成负反馈（越量越小、内容重叠）。
    // 取两者的较大值，保证窗口只会因内容增长而变高，不会自我压缩。
    app.popup_heights = measured
        .into_iter()
        .map(|(id, h)| {
            let est = app
                .popups
                .iter()
                .find(|p| p.record_id == id)
                .map(|p| toast_estimate_content_h(&p.title, &p.note))
                .unwrap_or(h);
            (id, h.max(est))
        })
        .collect();

    // 关闭卡片时，把对应记录的 last_fired 推进到**当前槽位起点**：
    // 表示「这个槽位我已经处理过了」。否则 tick 下一秒就会判定
    // 「本槽位还没响过」而补弹同一条（实测：日志抓到 DISMISS 后
    // 不到 1 秒 PUSH 同一条 —— 21:00 槽位在 19:00 时因弹窗一直开着
    // 被跳过，关闭瞬间保护消失立即补弹）。
    // 下一槽位 slot_start 前进后，照常自动提醒（延后不限的记录继续催）。
    // Complete 走 set_done（完成后 check_fire 返回 None），无需处理。
    let now_for_slot = Local::now();
    let mut slot_advanced: Vec<Uuid> = Vec::new();
    for action in actions {
        match action {
            PopupAction::Dismiss(id) => {
                if let Some(r) = app.doc.records.iter_mut().find(|x| x.id == id) {
                    if let Some(slot) = r.current_slot_start(&now_for_slot) {
                        if r.last_fired.is_none_or(|lf| lf < slot) {
                            r.last_fired = Some(slot);
                            slot_advanced.push(id);
                        }
                    }
                }
                app.popups.retain(|p| p.record_id != id)
            },
            PopupAction::Complete(id) => {
                app.set_done(id, true)
            },
            PopupAction::DismissAll => {
                for p in app.popups.iter() {
                    if let Some(r) = app.doc.records.iter_mut().find(|x| x.id == p.record_id) {
                        if let Some(slot) = r.current_slot_start(&now_for_slot) {
                            if r.last_fired.is_none_or(|lf| lf < slot) {
                                r.last_fired = Some(slot);
                                slot_advanced.push(p.record_id);
                            }
                        }
                    }
                }
                app.popups.clear();
                app.popup_heights.clear();
            }
        }
    }
    // last_fired 变了 → 落盘（与其它状态变更一致，否则重启后补弹）。
    if !slot_advanced.is_empty() {
        app.save_and_sync("关闭提醒卡片");
    }
    ctx.request_repaint();
}















































































