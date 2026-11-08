// =====================================================================
//  monitor/mod.rs
//  ---------------------------------------------------------------------
//  被 Tauri setup 调用的任务栏监控核心。
//
//  线程模型（重要）：
//    - 主线程：只跑 Tauri 的 webview 消息循环。
//    - monitor 线程：创建 HWND + SetTimer + GetMessage 循环。
//      所有 WM_TIMER / WM_PAINT / reposition 都在这个线程上执行。
//      这样拖动 Tauri 窗口不会阻塞 monitor 重绘，反之亦然。
//    - 采集线程：每秒 collect 一次插件数据，写入 monitor_data。
// =====================================================================

pub mod input;
pub mod plugin_manager;
pub mod taskbar;
pub mod trace;
pub mod wm;

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{save_settings_to_disk, DisplayState, MetricEnabledState};
use crate::error::AppError;
use crate::monitor::taskbar::engine::render::d2d::D2dRenderer;
use crate::monitor::taskbar::engine::render::Renderer;
use crate::monitor::taskbar::engine::scheduler::{self, RenderReason};
use crate::monitor::taskbar::engine::{Align, Tile, TileContent};
use crate::monitor::wm::*;

// 重新定位看门狗间隔（毫秒）：5000ms。
// 任务栏及其子窗口的位置/顺序/显隐由 WinEvent 事件驱动（见 taskbar_event_callback），
// 这里只兜底「事件钩子丢失 / Explorer 重启 / 未覆盖的变更」，不再承担同步职责。
const REPOSITION_WATCHDOG_INTERVAL_MS: u32 = 5_000;

// 重绘间隔（毫秒）：1000ms。
const UPDATE_INTERVAL_MS: u64 = 1000;

/// 全局存储 monitor 窗口 HWND，供 WinEvent 钩子回调（系统线程）和
/// set_display_state 命令（Tauri 命令线程）PostMessage 用。
pub static MONITOR_HWND: AtomicIsize = AtomicIsize::new(0);

/// 任务栏事件合并标记：任务栏动画期间子窗口会连发大量 LOCATIONCHANGE，
/// 只保留一条待处理消息，避免消息队列里堆积几十次几何探测 + UIA 遍历。
static TASKBAR_EVENT_PENDING: AtomicBool = AtomicBool::new(false);

/// 最近一次任务栏 WinEvent 的事件码（0x8002..0x800B），供跟踪日志记录触发来源。
static TASKBAR_EVENT_CODE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

// =====================================================================
//  AppState
// =====================================================================
struct AppState {
    monitor_data: Arc<Mutex<Vec<Tile>>>,
    renderer: D2dRenderer,
    running: Arc<AtomicBool>,
    /// 任务栏窗口的尺寸/位置/DPI 状态管理（实例化，不再用全局 static）。
    geometry: taskbar::GeometryManager,
    /// 上一次重绘时的数据指纹：采集线程据此判断数据是否变化，只在变化时 mark dirty。
    /// 指纹 = (cells.len, 所有文本哈希, 所有 level 之和, 最后一个 value bits)
    /// Arc 共享给采集线程，避免无变化时频繁唤醒 monitor 线程。
    last_data_fingerprint: Arc<Mutex<(usize, u64, u64, u64)>>,
    /// 上一次的全屏状态：用于 WM_FOREGROUND_CHANGED 时判断是否真的发生变化。
    /// 只有全屏状态变化时才 ShowWindow，避免每次切窗口都调 reposition（UIA 慢）。
    last_fullscreen: AtomicBool,
    /// Tauri AppHandle：用于在 window_proc 中访问 managed state（如 DisplayState）。
    /// AppHandle 是 Clone + Send + Sync，存这里安全。
    app: AppHandle,
    /// PluginManager 引用：LayoutChanged 时重新 fetch cells 用。
    plugins: Arc<plugin_manager::PluginManager>,
    /// 当前页索引（0-based）。翻页只改这里并 render_only，不重新定位。
    page_index: usize,
    /// 上次排版得到的总页数（用于翻页前的边界判断）。
    last_page_count: usize,
    /// 上次排版使用的分页参数（含可用区/单元格尺寸）。render_only 直接复用，
    /// 避免在鼠标/内容刷新路径上重复探测任务栏（UIA 成本高）。
    last_paging: Option<taskbar::engine::layout::PagingParams>,
    /// 用户是否要求显示监控条（会话级，不写配置）。托盘菜单可恢复。
    monitor_visible: bool,
    /// 当前页是否有内容。WM_NCHITTEST 据此决定是否接收鼠标；无内容必须透明。
    has_content: bool,
    /// 滚轮翻页节流累加器（每 120 delta 翻一页）。
    wheel_accum: i32,
}

// 原生右键菜单命令 ID。
const MENU_SETTINGS: usize = 1;
const MENU_TOGGLE_BAR: usize = 2;
const MENU_QUIT: usize = 3;

/// 当前是否允许接收鼠标：用户可见 + 有内容 + 窗口可见。
unsafe fn mouse_hittable(state: &AppState, hwnd: HWND) -> bool {
    state.monitor_visible && state.has_content && IsWindowVisible(hwnd).as_bool()
}

/// 客户坐标是否落在窗口内。
unsafe fn point_in_client(hwnd: HWND, x: i32, y: i32) -> bool {
    let mut rc = RECT::default();
    if GetClientRect(hwnd, &mut rc).is_err() {
        return false;
    }
    x >= 0 && y >= 0 && x < rc.right && y < rc.bottom
}

/// WM_NCHITTEST 的 lParam 是屏幕坐标：先 ScreenToClient 再判断。
unsafe fn screen_hit(state: &AppState, hwnd: HWND, lparam: LPARAM) -> bool {
    if !mouse_hittable(state, hwnd) {
        return false;
    }
    let mut pt = POINT { x: (lparam.0 as i16) as i32, y: ((lparam.0 >> 16) as i16) as i32 };
    if !ScreenToClient(hwnd, &mut pt).as_bool() {
        return false;
    }
    point_in_client(hwnd, pt.x, pt.y)
}

/// 鼠标按键消息的 lParam 是客户坐标，直接判断。
unsafe fn client_hit(state: &AppState, hwnd: HWND, lparam: LPARAM) -> bool {
    if !mouse_hittable(state, hwnd) {
        return false;
    }
    point_in_client(hwnd, (lparam.0 as i16) as i32, ((lparam.0 >> 16) as i16) as i32)
}

/// 翻一页（delta = -1 上一页 / +1 下一页），夹紧后 render_only。
unsafe fn change_page(state: &mut AppState, hwnd: HWND, delta: isize) {
    let max_page = state.last_page_count.saturating_sub(1);
    let target = (state.page_index as isize + delta).clamp(0, max_page as isize) as usize;
    if target == state.page_index {
        return;
    }
    state.page_index = target;
    let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
    // 翻页只改内容，宽度不变 → 不 reposition。
    render_only(state, hwnd, &cells, RenderReason::LayoutChanged);
}

/// 系统弹出菜单的窗口类名（`TrackPopupMenuEx` 创建）。
const CONTEXT_MENU_CLASS: [u16; 6] = [b'#' as u16, b'3' as u16, b'2' as u16, b'7' as u16, b'6' as u16, b'8' as u16];

/// `EnumThreadWindows` 回调：命中 `#32768` 菜单窗口后写入 lParam 并停止枚举。
unsafe extern "system" fn enum_menu_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut class = [0u16; 32];
    let len = GetClassNameW(hwnd, &mut class);
    if len > 0 && class[..len as usize] == CONTEXT_MENU_CLASS[..] {
        *(lparam.0 as *mut HWND) = hwnd;
        return BOOL(0);
    }
    BOOL(1)
}

/// 把本次弹出的系统菜单窗口抬到 TOPMOST 层顶端。
///
/// 实测（Win11 release）：菜单窗口 class=#32768、`WS_EX_TOPMOST` 已置位，
/// 但系统把它插在 owner（监控条，同为 TOPMOST）之下（menu z=12 / monitor z=11），
/// 菜单一出现就被监控条整块盖住。菜单由 `TrackPopupMenuEx` 同步创建，
/// 调用返回前拿不到 HWND，故用短线程轮询 `EnumThreadWindows`（菜单与监控条
/// 同线程），找到即抬到 TOPMOST 顶部；随后监控条已暂停置顶，不会再反超。
unsafe fn raise_context_menu_topmost(thread_id: u32) {
    std::thread::spawn(move || {
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(10));
            let mut menu = HWND(0);
            let _ = EnumThreadWindows(thread_id, Some(enum_menu_window), LPARAM(&mut menu as *mut HWND as isize));
            if menu.0 != 0 {
                let _ = SetWindowPos(
                    menu,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING,
                );
                return;
            }
        }
    });
}

/// 弹出原生右键菜单。
///
/// - 每次现建现毁，语言/主题即时生效。
/// - 前台握手：SetForegroundWindow → TrackPopupMenuEx → PostMessage(WM_NULL)。
///   NOACTIVATE 下 SetForegroundWindow 可能失败，回退为临时清除 NOACTIVATE，
///   菜单关闭后恢复原扩展样式（不改变窗口行为）。
unsafe fn show_context_menu(hwnd: HWND, state: &mut AppState) {
    use windows::core::HSTRING;

    let menu = match CreatePopupMenu() {
        Ok(m) => m,
        Err(_) => return,
    };

    let show_label = if state.monitor_visible {
        crate::t!("tray.hide_monitor")
    } else {
        crate::t!("tray.show_monitor")
    };
    let settings = HSTRING::from(crate::t!("tray.open_settings"));
    let toggle = HSTRING::from(show_label);
    let quit = HSTRING::from(crate::t!("tray.quit"));

    let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, &settings);
    let _ = AppendMenuW(menu, MF_STRING, MENU_TOGGLE_BAR, &toggle);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, &quit);

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);

    // ★ 菜单打开期间暂停全部置顶维护（即时 zfix + 各延迟复检 + 自动定位），
    //   否则看门狗/内容刷新/前台事件里的任意一次 SetWindowPos(HWND_TOPMOST)
    //   都会把监控条重新压到菜单前面。
    // ★ 同时把系统菜单窗口本身抬到 TOPMOST 顶部：菜单虽带 WS_EX_TOPMOST，
    //   但系统把它插在监控条之下（实测 menu z=12 / monitor z=11），不抬即被盖住。
    state.geometry.set_z_paused(true);
    let thread_id = GetWindowThreadProcessId(hwnd, None);
    raise_context_menu_topmost(thread_id);

    let prev_foreground = GetForegroundWindow();

    // 前台握手（否则点击菜单外部无法关闭菜单）。
    let mut restore_exstyle = None;
    if !SetForegroundWindow(hwnd).as_bool() {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_NOACTIVATE.0 as isize));
        let _ = SetForegroundWindow(hwnd);
        restore_exstyle = Some(ex);
    }

    let cmd = TrackPopupMenuEx(
        menu,
        (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_TOPALIGN).0,
        pt.x,
        pt.y,
        hwnd,
        None,
    )
    .0 as usize;

    if let Some(ex) = restore_exstyle {
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
        // 临时清除 NOACTIVATE 的路径会真抢焦点：菜单关闭后归还给原前台窗口，
        // 保证用户回到原应用继续操作。
        if prev_foreground.0 != 0 && prev_foreground.0 != hwnd.0 {
            let _ = SetForegroundWindow(prev_foreground);
        }
    }
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);

    // 菜单已关闭：恢复置顶维护。暂停期间可能积压了任务栏 reflow / 内容布局变化，
    // 这里统一补一次定位 + 置顶校正（fullscreen 门控在 reposition 内优先生效）。
    state.geometry.set_z_paused(false);
    if state.monitor_visible {
        let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
        reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
    }

    match cmd {
        MENU_SETTINGS => crate::tray::show_main_window(&state.app),
        MENU_TOGGLE_BAR => {
            // 点击时窗口一定可见，因此此处置为隐藏；恢复入口在托盘菜单。
            state.monitor_visible = false;
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        MENU_QUIT => {
            // 退出前统一卸载插件（有超时上限，不会拖慢退出）。
            plugin_manager::shutdown_before_exit(&state.app);
            state.app.exit(0);
        }
        _ => {}
    }
}

unsafe fn get_state(hwnd: HWND) -> &'static mut AppState {
    &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState)
}

/// 窗口位置/尺寸变更的唯一入口。
///
/// 单一尺寸链（不存在多个真相）：
///   layout → reposition(SetWindowPos 设位置+尺寸) → resize(重建 DIB) → render(present/ULW 上屏)
///
/// reposition 返回 Some(w,h) 表示窗口尺寸变了，必须 resize 重建 DIB，
/// 否则 present() 中 UpdateLayeredWindow(psize=旧DIB尺寸) 会把窗口尺寸改回去。
/// 分层窗口的 SetWindowPos 不发送 WM_SIZE，不能依赖 WM_SIZE 触发 resize。
unsafe fn reposition_and_render(state: &mut AppState, hwnd: HWND, cells: &[Tile], reason: RenderReason) {
    plan_and_render(state, hwnd, cells, reason, true);
}

/// 仅渲染（不 reposition）。用于数据内容变化但结构未变的场景。
unsafe fn render_only(state: &mut AppState, hwnd: HWND, cells: &[Tile], reason: RenderReason) {
    plan_and_render(state, hwnd, cells, reason, false);
}

/// 排版 + 定位 + 渲染的唯一入口。
///
/// 宽度与内容同源：一次 layout() 同时给出 window_width 和当前页内容，
/// 不存在「宽度按旧页、内容按新页」的错位帧。
///
/// reposition_requested = false 时复用 last_paging（不探测任务栏），
/// 但若发现宽度/列数相对上次定位发生变化，自动升级为 reposition。
unsafe fn plan_and_render(
    state: &mut AppState,
    hwnd: HWND,
    cells: &[Tile],
    reason: RenderReason,
    reposition_requested: bool,
) {
    use taskbar::engine::layout::{layout, PagingParams};

    // 用户隐藏监控条：后续定时器/内容刷新都不得把它重新显示出来。
    if !state.monitor_visible {
        let _ = ShowWindow(hwnd, SW_HIDE);
        trace::log_change("hide", "reason=user-hidden", "reason=user-hidden (托盘菜单关闭)");
        return;
    }

    let mut metrics =
        if reposition_requested || state.last_paging.is_none() { state.geometry.paging_metrics(Some(hwnd)) } else { None };

    let params = match &metrics {
        Some(m) => PagingParams {
            avail: m.avail(),
            cell_w: m.cell_w,
            gap: m.cell_gap,
            gutter: m.gutter,
            page_index: state.page_index,
        },
        None => match state.last_paging {
            Some(p) => PagingParams { page_index: state.page_index, ..p },
            None => PagingParams::unbounded(),
        },
    };

    let layout = layout(cells, &params);
    state.page_index = layout.page_index;
    state.last_page_count = layout.page_count;
    state.has_content = layout.page_cols > 0 && layout.window_width > 0;
    // 跟踪关闭时连格式化字符串都不生成：本函数每秒都会被采集线程唤醒执行。
    if trace::enabled() {
        // 排版证据：记录「可用宽度 → 容量 → 列数/页数 → 窗口宽度」整条链。
        let (zone, taskbar) = match &metrics {
            Some(m) => (format!("[{},{}]", m.zone.left, m.zone.right), format!("taskbar={} hwnd={}", trace::rect_str(&m.taskbar_rect), m.taskbar_hwnd.0)),
            None => ("<沿用上次参数>".to_string(), "taskbar=<未探测>".to_string()),
        };
        trace::log_change(
            "layout",
            &format!("avail={} cols={} pages={} w={}", params.avail, layout.page_cols, layout.page_count, layout.window_width),
            &format!(
                "mode={:?} avail={} cell_w={} gap={} gutter={} zone={} page_cols={} max_page_cols={} pages={} overflow={} window_width={} has_content={} {}",
                state.geometry.params().position_mode,
                params.avail,
                params.cell_w,
                params.gap,
                params.gutter,
                zone,
                layout.page_cols,
                layout.max_page_cols,
                layout.page_count,
                layout.overflow,
                layout.window_width,
                state.has_content,
                taskbar
            ),
        );
    }
    if taskbar::positioning::anchor_debug_enabled() {
        eprintln!(
            "[anchor] layout mode={:?} avail={} page_cols={} max_page_cols={} pages={} window_width={}",
            state.geometry.params().position_mode,
            params.avail,
            layout.page_cols,
            layout.max_page_cols,
            layout.page_count,
            layout.window_width
        );
    }

    // 宽度变化但本次未要求重定位 → 升级为 reposition。
    // 翻页不改变 window_width（所有页最大列宽 + 槽宽），因此翻页只走 render_only。
    let need_reposition = reposition_requested || state.geometry.last_window_width() != Some(layout.window_width);

    if need_reposition && metrics.is_none() {
        metrics = state.geometry.paging_metrics(Some(hwnd));
    }

    if need_reposition {
        match &metrics {
            Some(m) => {
                if let Some((w, h)) = state.geometry.reposition(hwnd, m, layout.window_width) {
                    let _ = state.renderer.resize(w, h);
                }
            }
            None => {
                // 任务栏不可用（隐藏 / 自动隐藏收起）是明确的「必须隐藏」，
                // 不能被下面的「保持现状」兜底覆盖。
                if let Some(reason) = state.geometry.take_hide_reason() {
                    state.has_content = false;
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    trace::log_change(
                        "hide",
                        &format!("reason={}", reason),
                        &format!("reason={} window_width={} {}", reason, layout.window_width, trace::self_state(hwnd)),
                    );
                    state.geometry.invalidate_cache();
                    return;
                }
                // ★ 探测失败 ≠ 必须隐藏：若已有成功的历史几何（窗口当前就在屏上），
                // 保持现状继续渲染，等下一次探测成功再校正。
                // 任务栏事件会先 invalidate 缓存，紧接着的 UIA/控件探测在高频事件
                // （TranslucentTB 动态切换、任务栏动画）下可能瞬时失败；此时隐藏
                // 会造成「藏起来再也不出来」，比位置偏一帧严重得多。
                if state.geometry.last_window_width().is_some() && state.last_paging.is_some() {
                    trace::log_change(
                        "state",
                        "reason=probe-failed-keep",
                        &format!(
                            "reason=probe-failed-keep 沿用上次几何 window_width={} {}",
                            layout.window_width,
                            trace::self_state(hwnd)
                        ),
                    );
                } else {
                    // 首次探测就失败：没有任何可信几何，只能隐藏。
                    state.has_content = false;
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    trace::log_change(
                        "hide",
                        "reason=probe-failed",
                        &format!(
                            "reason=probe-failed(无历史几何) zone=<none> window_width={} {}",
                            layout.window_width,
                            trace::self_state(hwnd)
                        ),
                    );
                    state.geometry.invalidate_cache();
                }
            }
        }
    }

    if let Some(m) = &metrics {
        state.last_paging = Some(PagingParams {
            avail: m.avail(),
            cell_w: m.cell_w,
            gap: m.cell_gap,
            gutter: m.gutter,
            page_index: layout.page_index,
        });
    } else if let Some(p) = state.last_paging.as_mut() {
        p.page_index = layout.page_index;
    }

    // 安全阀：无内容（宽度 0）不渲染，避免隐形窗口吞点击。
    // 没有可用区信息（也从未成功过）时同样不渲染。
    let paging_known = metrics.is_some() || state.last_paging.is_some();
    if layout.window_width <= 0 || !paging_known {
        // 区分三种「不显示」：没有可用区 / 没有任何启用的指标 / 可用区放不下 1 列。
        let reason = if layout.window_width > 0 {
            "no-zone"
        } else if cells.is_empty() {
            "no-content"
        } else {
            "capacity-zero"
        };
        trace::log_change(
            "hide",
            &format!("reason={}", reason),
            &format!(
                "reason={} window_width={} page_cols={} pages={} avail={} cell_w={} gap={} paging_known={} {}",
                reason,
                layout.window_width,
                layout.page_cols,
                layout.page_count,
                params.avail,
                params.cell_w,
                params.gap,
                paging_known,
                trace::self_state(hwnd)
            ),
        );
        return;
    }

    // 分层窗口位置必须通过 UpdateLayeredWindow 的 pptDst 显式设置，
    // SetWindowPos 更新的位置不会反映到 ULW（DWM 用上次 ULW 的位置渲染）。
    // 因此 render 前把 last_position 同步给 Compositor。
    if let Some((x, y)) = state.geometry.last_position() {
        state.renderer.set_position(x, y);
    }
    let _ = state.renderer.render(cells, &layout, reason);
}

// =====================================================================
//  暴露给 Tauri 调用的初始化函数
// =====================================================================
pub fn init_taskbar_monitor(app: &AppHandle, pm: Arc<plugin_manager::PluginManager>) -> Result<(), AppError> {
    // 受控跟踪日志：仅 MATEINFINITY_TRACE=1 时创建文件（旧名 MATE8_TRACE 兼容），默认零开销。
    trace::init();
    trace::set_trigger("init");

    let mut modified = false;
    // 1. 同步 config：把插件声明的 metric 合并进 metric_state
    {
        let metric_state = app.state::<Mutex<MetricEnabledState>>();
        let mut metric_state = metric_state.lock().unwrap();
        for info in pm.plugin_infos() {
            let plugin_id = &info.id;
            for metric in &info.metrics {
                // 无配置记录时按宿主默认开关初始化（默认关闭名单见
                // DEFAULT_DISABLED_PLUGIN_IDS）；已有记录原样保留，
                // 用户显式开启 / 关闭的选择不会被默认值改写。
                if plugin_manager::merge_metric_default(&mut metric_state.metrics, plugin_id, &metric.id, metric.enabled) {
                    modified = true;
                }
            }
        }
    }

    // 2. 保存配置（此时 metric_state 锁已释放，可安全重入）
    if modified {
        save_settings_to_disk(app)?;
    }

    // 3. 根据当前 metric_state 初始化每个插件的 mask 缓存 + 渲染顺序索引
    //    采集线程直接读 mask / order_index，不再每秒查 HashMap。
    //    这一步同时执行热插拔的首次判定：指标全关的插件会在后台卸载 DLL，
    //    但快照保留，设置界面照常列出；重新开启时由同一状态机自动加载。
    {
        let metric_state = app.state::<Mutex<MetricEnabledState>>();
        let guard = metric_state.lock().unwrap();
        pm.apply_metric_state(&guard.metrics);
        pm.update_order(&guard.metrics);
    }

    // 3b. 初始化 v2 插件文字对齐缓存（对齐合并到 PluginConfigs 里，不再有单独 state）
    {
        let cfg_state = app.state::<Mutex<crate::config::PluginConfigs>>();
        let guard = cfg_state.lock().unwrap();
        pm.update_alignments(&guard);
    }

    unsafe {
        // ---- 初始化 COM（D2D / DirectWrite factory 必需）----
        // 必须在创建 ID2D1Factory / IDWriteFactory 之前调用。
        // S_OK = 首次初始化，S_FALSE = 已初始化（忽略），RPC_E_CHANGED_MODE = 线程模式冲突（报错）。
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Err(AppError::BusinessLogic(crate::t!("error.coinit", format!("0x{:08X}", hr.0 as u32))));
        }

        // ---- Win32 窗口创建 ----
        let hmodule = GetModuleHandleW(None)?;
        let hinstance = HINSTANCE(hmodule.0);

        // 读取 DisplayState：用于创建渲染器 + 注入 taskbar 参数
        let display_state = {
            let state = app.state::<Mutex<DisplayState>>();
            let guard = state.lock().unwrap();
            guard.clone()
        };

        // 注入 taskbar 参数（单元格尺寸等用于动态算窗口宽度）
        taskbar::set_params(taskbar::TaskbarParams {
            window_height_offset: display_state.window_height_offset,
            window_x_offset: display_state.window_x_offset,
            window_y_offset: display_state.window_y_offset,
            tray_gap: 0,
            cell_width: display_state.cell_width as i32,
            cell_gap_x: display_state.cell_gap_x as i32,
            position_mode: taskbar::PositionMode::from_str(&display_state.position_mode),
        });

        // 构造初始占位 cells（v3 插件初始不可见，跳过）。
        // 首帧必须先按可用区容量排版再 CreateWindowExW，避免先创建超宽窗口再缩回。
        let initial_cells = {
            let metric_state = app.state::<Mutex<MetricEnabledState>>();
            let guard = metric_state.lock().unwrap();
            let mut cells: Vec<Tile> = Vec::new();
            // 用快照构造：即便插件已在第 3 步被热卸载，初始布局仍按用户开启的指标占位。
            for info in pm.plugin_infos() {
                if info.abi_version >= 3 {
                    continue;
                }
                let pid = info.id.as_str();
                let grid = pm.plugin_grid(pid).unwrap_or(monitor_plugin_abi::v2::GridRequest::CELL_2X2);
                for m in &info.metrics {
                    let key = MetricEnabledState::to_metric_key(pid, m.id.as_str());
                    if guard.metrics.get(&key).copied().unwrap_or(false) {
                        if info.abi_version >= 2 {
                            cells.push(Tile::v2(Vec::new(), grid, Align::default(), 0));
                        } else {
                            cells.push(Tile::v1("", 0.0, 0, "", 0));
                        }
                    }
                }
            }
            cells
        };

        let _atom = taskbar::create_window_class(hinstance);

        // 创建 GeometryManager 实例，探测可用区后算初始窗口宽度/位置。
        let mut geometry = taskbar::GeometryManager::new(taskbar::current_params());
        let initial_metrics = geometry.paging_metrics(None);
        let initial_paging = match &initial_metrics {
            Some(m) => taskbar::engine::layout::PagingParams {
                avail: m.avail(),
                cell_w: m.cell_w,
                gap: m.cell_gap,
                gutter: m.gutter,
                page_index: 0,
            },
            None => taskbar::engine::layout::PagingParams::unbounded(),
        };
        let initial_layout = taskbar::engine::layout::layout(&initial_cells, &initial_paging);
        let (init_x, init_y, init_w, init_h) = geometry.initial_rect(initial_metrics.as_ref(), initial_layout.window_width);

        // 创建分层弹出窗口：
        //   WS_EX_LAYERED    : per-pixel alpha 分层窗口（UpdateLayeredWindow 上屏）
        //   WS_EX_TOOLWINDOW : 不在任务栏/Alt+Tab 显示
        //   WS_EX_TOPMOST    : 与系统任务栏同层（任务栏本身是 TOPMOST），Z 序由 SetWindowPos 稳定控制
        //   （已移除 WS_EX_TRANSPARENT：改为 WM_NCHITTEST 精确命中；
        //     无内容时必须返回 HTTRANSPARENT，否则隐形窗口会吞掉任务栏点击）
        //   WS_EX_NOACTIVATE : ★ 不参与激活流程。窗口永不抢焦点，Windows 不会在 Tauri 主窗口
        //                      隐藏/关闭时尝试激活 monitor。缺这个标志会导致：
        //                      - Tauri 关闭后进程只剩 monitor popup，Windows 重排 activation/z-order
        //                      - DWM 把 layered window 标记为 inactive（视觉变"淡"）
        //                      - Win+D 显示桌面时 monitor 参与激活重排导致被隐藏
        //                      配合 ShowWindow(SW_SHOWNOACTIVATE) + SetWindowPos(SWP_NOACTIVATE) 三重保证。
        //   hWndParent = NULL：无 owner，避免干扰系统任务栏 Z 序稳定性。
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("TaskbarMonitorClass"),
            w!("TaskbarMonitor"),
            WS_POPUP,
            init_x,
            init_y,
            init_w,
            init_h,
            None,
            None,
            hinstance,
            None,
        );
        if hwnd.0 == 0 {
            return Err(AppError::BusinessLogic(crate::t!("error.create_window")));
        }

        // 存 HWND 到全局，供 WinEvent 钩子回调 PostMessage 用
        MONITOR_HWND.store(hwnd.0 as isize, Ordering::Relaxed);

        let monitor_data: Arc<Mutex<Vec<Tile>>> = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(AtomicBool::new(true));

        // D2D 渲染器：需要 hwnd 查 DPI + 通过 UpdateLayeredWindow 上屏到此窗口。
        // 创建后立即 resize 一次，让 render target / DIB section 就绪。
        let renderer = D2dRenderer::new(hwnd, display_state)?;
        // 初始化全局 RenderScheduler（必须在采集线程启动前完成）
        scheduler::init_scheduler();
        let last_data_fingerprint = Arc::new(Mutex::new((0, 0, 0, 0)));
        let app_state = Box::new(AppState {
            monitor_data: monitor_data.clone(),
            renderer,
            running: running.clone(),
            geometry,
            last_data_fingerprint: last_data_fingerprint.clone(),
            last_fullscreen: AtomicBool::new(false),
            app: app.clone(),
            plugins: pm.clone(),
            page_index: initial_layout.page_index,
            last_page_count: initial_layout.page_count,
            last_paging: initial_metrics.as_ref().map(|m| taskbar::engine::layout::PagingParams {
                avail: m.avail(),
                cell_w: m.cell_w,
                gap: m.cell_gap,
                gutter: m.gutter,
                page_index: initial_layout.page_index,
            }),
            monitor_visible: true,
            has_content: initial_layout.page_cols > 0,
            wheel_accum: 0,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(app_state) as isize); //把 AppState放进WndProc

        // 初始化 D2D 渲染器尺寸（用窗口客户区尺寸），让 render target / DIB section 就绪
        {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let w = (rc.right - rc.left) as u32;
            let h = (rc.bottom - rc.top) as u32;
            if w > 0 && h > 0 {
                let state = get_state(hwnd);
                let _ = state.renderer.resize(w, h);
            }
        }

        // ---- 启动数据采集线程 ----
        //    采集数据 → 比较指纹 → 只在数据变化时 mark dirty + wake monitor 线程。
        //    RenderScheduler 统一调度渲染：数据更新和渲染刷新彻底分离。
        let monitor_data_bg = monitor_data.clone();
        let running_bg = running.clone();
        let pm_bg = pm.clone();
        let last_fp_bg = last_data_fingerprint.clone();

        std::thread::spawn(move || {
            let interval = Duration::from_millis(UPDATE_INTERVAL_MS);
            let mut next_tick = Instant::now();

            while running_bg.load(Ordering::Relaxed) {
                let cells = pm_bg.fetch_tiles();
                let fp = data_fingerprint(&cells);
                // 区分布局变化（cells.len 变了）和内容变化（只是数值刷新）：
                //   - 布局变化 → mark_layout_dirty → LayoutChanged 分支（fetch+layout+reposition+render）
                //   - 内容变化 → mark_dirty → Dirty 分支（只 render，不 reposition）
                //   - 无变化   → 跳过
                let (changed, layout_changed) = {
                    let mut last = last_fp_bg.lock().unwrap();
                    if *last != fp {
                        let prev_len = last.0;
                        *last = fp;
                        (true, prev_len != fp.0)
                    } else {
                        (false, false)
                    }
                };
                {
                    let mut data_guard = monitor_data_bg.lock().unwrap();
                    *data_guard = cells;
                }
                if changed {
                    if let Some(s) = scheduler::scheduler() {
                        if layout_changed {
                            s.mark_layout_dirty();
                        } else {
                            s.mark_dirty();
                        }
                    }
                }

                next_tick += interval;
                let now = Instant::now();
                if next_tick > now {
                    std::thread::sleep(next_tick - now);
                } else {
                    next_tick = now;
                }
            }
        });

        // ---- 设置定时器 ----
        // 重绘由 RenderScheduler 调度（采集线程 mark dirty + 插件 invalidate）。
        // 页面轮播等「基于时间」的内容由插件在 fetch 里按当前时刻取页，文本变化后
        // 采集线程 mark dirty 触发渲染；v3 动画由插件 request_redraw 逐帧驱动。
        // 因此这里不再保留 500ms 强制重绘定时器，只留 reposition 看门狗兜底
        // 钩子丢失 / Explorer 重启 / 未覆盖的系统变更。
        SetTimer(hwnd, WM_REPOSITION_TIMER, REPOSITION_WATCHDOG_INTERVAL_MS, None);

        // ---- 安装前台窗口变化钩子 ----
        // 用户切到全屏游戏/视频时，前台窗口变化事件比 500ms 轮询快得多，
        // 能在进入/退出全屏的瞬间触发 reposition（含全屏检测），立即隐藏/恢复。
        let _hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_changed_callback),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );

        // ---- 安装任务栏位置/顺序/显隐变化钩子 ----
        // 只监听 LOCATIONCHANGE 时，Win11 图标 reflow 发生在任务栏子窗口里，
        // 顶层 Shell_TrayWnd 的 rect 不变，只能等 500ms 定时器兜底。
        // 这里覆盖任务栏及其子窗口的 SHOW / HIDE / REORDER / LOCATIONCHANGE：
        // 图标增减、溢出面板展开、任务栏隐藏/出现都会在毫秒级触发重新探测。
        // 三个 hook 均过滤到 Shell_TrayWnd / Shell_SecondaryTrayWnd 子树。
        let _hook2 = SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_HIDE,
            None,
            Some(taskbar_event_callback),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        let _hook3 = SetWinEventHook(
            EVENT_OBJECT_REORDER,
            EVENT_OBJECT_REORDER,
            None,
            Some(taskbar_event_callback),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        let _hook4 = SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(taskbar_event_callback),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );

        // ---- 安装 v3 输入事件管道（按需：有 v3 插件声明 INPUT_KEYBOARD / INPUT_CLIPBOARD 时）----
        // 物理钩子安装与否取决于"是否存在声明该输入的插件"，与开关无关——
        // 插头一旦装上，之后启用/关闭只影响分发表（refresh），无需反复装/卸钩子。
        let (kb_ok, cb_ok, input_errors) = input::install(hwnd, pm.declares_keyboard(), pm.declares_clipboard());
        if kb_ok {
            eprintln!("[v3] 全局键盘钩子已安装");
        }
        if cb_ok {
            eprintln!("[v3] 剪贴板格式监听器已注册");
        }
        // 安装失败（如权限不足）纳入插件加载错误队列，前端弹窗提示「快捷键不可用」。
        for error in input_errors {
            pm.report_error(app, error);
        }
        // 用当前启用的插件填充分发表（被关闭的插件已被 collect 过滤掉）。
        // 之后每次开关变化由 set_metric_enabled 刷新（见 lib.rs）。
        input::refresh_keyboard(pm.collect_keyboard_hooks());
        input::refresh_clipboard(pm.collect_clipboard_hooks());

        // ---- 消息循环（本线程独占）----
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

// =====================================================================
//  window_proc（运行在 monitor 线程上）
// =====================================================================
pub unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // 窗口创建过程中（WM_NCCREATE / WM_CREATE / 早期 WM_SIZE 等）GWLP_USERDATA 尚未设置，
    // 此时所有需要 state 的消息一律走默认处理，避免 get_state 解引用空指针。
    // WM_NCDESTROY 会把 GWLP_USERDATA 清 0，之后的消息同样安全走默认。
    if GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    match msg {
        // ---- 鼠标激活 ----
        // 返回 MA_NOACTIVATE：不抢焦点、不进入激活流程，但保留鼠标消息。
        // 不用 MA_NOACTIVATEANDEAT——吃掉消息会导致右键菜单弹不出来。
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // ---- 命中测试 ----
        // 只有「当前页有内容 + 有安全可用区 + 窗口可见」才接收鼠标；
        // 否则 HTTRANSPARENT，点击穿透到任务栏（无内容时绝不能吞掉任务栏点击）。
        // 本路径只读缓存状态，不做 UIA / FindWindowExW，保证鼠标移动无卡顿。
        WM_NCHITTEST => {
            let state = get_state(hwnd);
            if screen_hit(state, hwnd, lparam) {
                LRESULT(HTCLIENT as isize)
            } else {
                LRESULT(HTTRANSPARENT as isize)
            }
        }
        // ---- 光标 ----
        // 命中客户端区域时显式设置箭头光标；否则沿用调用方（任务栏）的光标。
        // 窗口类虽已注册 IDC_ARROW，这里仍显式设置，避免分层窗口下光标残留。
        WM_SETCURSOR => {
            if (lparam.0 as u32 & 0xFFFF) == HTCLIENT as u32 {
                let _ = SetCursor(LoadCursorW(None, IDC_ARROW).unwrap_or_default());
                LRESULT(1)
            } else {
                LRESULT(0)
            }
        }
        // ---- 左键 ----
        // 普通区域只接收不动作（client 坐标复核一次）；仅箭头槽触发翻页。
        WM_LBUTTONUP => {
            let state = get_state(hwnd);
            if !client_hit(state, hwnd, lparam) {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            if state.last_page_count > 1 {
                let gutter = state.last_paging.map(|p| p.gutter).unwrap_or(0);
                if gutter > 0 {
                    let pt = POINT { x: (lparam.0 as i16) as i32, y: ((lparam.0 >> 16) as i16) as i32 };
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    if pt.x < gutter {
                        change_page(state, hwnd, -1);
                    } else if pt.x >= rc.right - gutter {
                        change_page(state, hwnd, 1);
                    }
                }
            }
            LRESULT(0)
        }
        // ---- 右键：原生菜单 ----
        WM_RBUTTONUP => {
            let state = get_state(hwnd);
            if !client_hit(state, hwnd, lparam) {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            show_context_menu(hwnd, state);
            LRESULT(0)
        }
        // ---- 滚轮翻页：一格一页（120 delta 节流）----
        WM_MOUSEWHEEL => {
            let state = get_state(hwnd);
            if !state.monitor_visible || !state.has_content || state.last_page_count <= 1 {
                state.wheel_accum = 0;
                return LRESULT(0);
            }
            let delta = ((wparam.0 >> 16) as i16) as i32;
            state.wheel_accum += delta;
            while state.wheel_accum >= 120 {
                state.wheel_accum -= 120;
                change_page(state, hwnd, -1); // 上滚 → 上一页
            }
            while state.wheel_accum <= -120 {
                state.wheel_accum += 120;
                change_page(state, hwnd, 1); // 下滚 → 下一页
            }
            LRESULT(0)
        }
        // ---- 托盘「显示监控条」----
        WM_SHOW_MONITOR => {
            let state = get_state(hwnd);
            trace::set_trigger("msg:show-monitor");
            state.monitor_visible = true;
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
            LRESULT(0)
        }
        // ---- 插件运行期加载成功后的键盘钩子补装 ----
        // 启动时的安装只看「当时是否已有声明键盘的插件」；若该插件首次加载失败、
        // 之后才成功，热插拔只刷新分发表，钩子会一直是未安装状态，热键永久失效。
        // 这里在 monitor 线程补装（钩子回调投递到安装线程的队列），已安装则幂等返回；
        // 最后一个声明键盘的插件卸载时不拆除，保持常驻空转。
        WM_ENSURE_KEYBOARD_HOOK => {
            let state = get_state(hwnd);
            trace::set_trigger("msg:ensure-keyboard-hook");
            let (ok, errors) = unsafe { input::ensure_keyboard_hook() };
            if ok {
                eprintln!("[v3] 全局键盘钩子已补装（插件运行期加载）");
            }
            for error in errors {
                state.plugins.report_error(&state.app, error);
            }
            LRESULT(0)
        }
        // ---- 前台窗口变化钩子发来的通知 ----
        // 做两件事：快速全屏检测（含隐藏/恢复）→ 非全屏时即时重置顶。
        //
        // ★ 为什么前台事件需要动 Z 序：点开始菜单 / 点任务栏按钮 / Alt-Tab 会让
        //   Shell_TrayWnd 被激活，系统把被激活窗口抬到 TOPMOST 层顶部，我们的窗口
        //   （虽有 WS_EX_TOPMOST，但那只保证「在置顶层」）随即被压到任务栏下面，
        //   表现为文字隔着一层半透明底板。Start 的视觉窗是 owned 的 Xaml island，
        //   不在任务栏子树里，任务栏钩子收不到它的事件，所以不能只靠后者。
        //   这里只调 SetWindowPos（不带 SWP_NOSENDCHANGING 之外的副作用），
        //   不做 reposition_window（Win11 上 UIA 遍历很慢），位置更新仍交给
        //   任务栏事件与 5s 看门狗定时器。
        //
        // ★ 顺序：必须先判定全屏再动 Z 序。之前先 ensure_above_taskbar 再检测，
        //   全屏应用切到前台时会先把监控条抬到它上面（实测 49ms），再隐藏；
        //   独占全屏/直通翻转的应用会因此被踢出全屏呈现，出现约一秒的黑闪。
        //   全屏期间完全不触碰 Z 序。
        WM_FOREGROUND_CHANGED => {
            let state = get_state(hwnd);
            trace::set_trigger("winevent:foreground");
            let now_fs = taskbar::is_fullscreen_active(hwnd);
            let prev_fs = state.last_fullscreen.swap(now_fs, Ordering::Relaxed);
            if now_fs != prev_fs {
                if now_fs {
                    // 进入全屏：隐藏窗口
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    trace::log_change(
                        "hide",
                        "reason=fullscreen",
                        &format!("reason=fullscreen(前台) {}", trace::self_state(hwnd)),
                    );
                } else if state.monitor_visible && state.has_content {
                    // 退出全屏：恢复显示（位置由下次 reposition 校正）
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    trace::log_change(
                        "show",
                        "reason=fullscreen-exit",
                        &format!("reason=fullscreen-exit {}", trace::self_state(hwnd)),
                    );
                }
            }
            if !now_fs {
                state.geometry.ensure_above_taskbar(hwnd);
            }
            LRESULT(0)
        }
        // ---- 前端 set_display_state 命令发来的通知 ----
        // DisplayState 已被前端修改并落盘 + taskbar params 已更新 + LAST_RECT 已清空。
        // monitor 线程这里：拉最新 DisplayState → 更新 renderer → 重新定位 → 强制重绘。
        WM_DISPLAY_CHANGED => {
            let state = get_state(hwnd);
            trace::set_trigger("cmd:display-changed");
            let new_display = state.app.state::<Mutex<DisplayState>>().lock().map(|g| g.clone()).unwrap_or_default();
            // 更新渲染器持有的 DisplayState（影响字体/颜色/单元格尺寸）
            state.renderer.set_display(new_display);
            // 从全局 CONFIG 同步最新参数（同时清 last_rect 缓存，强制 SetWindowPos）
            state.geometry.sync_from_global();
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
            LRESULT(0)
        }
        // ---- 任务栏位置/大小/图标 reflow 钩子发来的通知 ----
        // SHOW / HIDE / REORDER / LOCATIONCHANGE 命中任务栏子树时，
        // 立即重新定位 + 修复 Z 序（事件驱动，毫秒级延迟）。
        // 同时清空几何 + UIA 图标区 + 容量（last_paging）三处缓存：
        // 任务栏移动/图标 reflow 后三者都可能失效，沿用 WM_DISPLAYCHANGE 的同一套失效组合。
        WM_TASKBAR_LOCATION_CHANGED => {
            TASKBAR_EVENT_PENDING.store(false, Ordering::Relaxed);
            let state = get_state(hwnd);
            trace::set_trigger(match TASKBAR_EVENT_CODE.load(Ordering::Relaxed) {
                EVENT_OBJECT_SHOW => "winevent:SHOW",
                EVENT_OBJECT_HIDE => "winevent:HIDE",
                EVENT_OBJECT_REORDER => "winevent:REORDER",
                EVENT_OBJECT_LOCATIONCHANGE => "winevent:LOCATIONCHANGE",
                _ => "winevent:taskbar",
            });
            // 任务栏 REORDER/SHOW 往往就是它把自己抬到我们上面的时刻，先即时修 Z 序。
            // ★ 全屏期间不触碰 Z 序：此时窗口通常已隐藏，抬升会把隐藏窗口插到
            //   全屏应用之上（trace 实测：PotPlayer 全屏、self.visible=false 仍 zfix）。
            if !taskbar::is_fullscreen_active(hwnd) {
                state.geometry.ensure_above_taskbar(hwnd);
            }
            state.geometry.invalidate_cache();
            state.last_paging = None;
            taskbar::invalidate_uia_cache();
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == WM_REPOSITION_TIMER {
                // 从 monitor_data 算当前 metric 数量，让宽度随启用的 metric 动态变化
                let state = get_state(hwnd);
                trace::set_trigger("timer:watchdog");
                let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
                reposition_and_render(state, hwnd, &cells, RenderReason::Timer);
            }
            LRESULT(0)
        }
        // ---- 前台窗口变化：可能是全屏应用启动/退出 ----
        // 任务栏自动隐藏时我们的窗口也应跟着隐藏，否则会浮在视频/游戏上。
        WM_WINDOWPOSCHANGED => {
            let _ = DefWindowProcW(hwnd, msg, wparam, lparam);
            // 任务栏可见性检测放在 reposition 里统一做
            LRESULT(0)
        }
        // ---- 系统显示参数变化（分辨率/多显示器）----
        WM_DISPLAYCHANGE => {
            let state = get_state(hwnd);
            trace::set_trigger("msg:display-change");
            // 分辨率变化：清几何 + UIA/容量缓存，强制重新探测
            state.geometry.invalidate_cache();
            state.last_paging = None;
            taskbar::invalidate_uia_cache();
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
            LRESULT(0)
        }
        // ---- DPI 变化（拖动到不同缩放的显示器 / 系统显示缩放调整）----
        // lparam 指向系统建议的窗口 rect。先用建议 rect 调 SetWindowPos，
        // 再清 geometry 缓存（让下次 reposition 用新 DPI 重新算位置/尺寸）。
        // renderer 的 text_format 会因 font_size_physical 变化自动失效重建。
        WM_DPICHANGED => {
            let state = get_state(hwnd);
            trace::set_trigger("msg:dpi-changed");
            state.geometry.invalidate_cache();
            state.last_paging = None;
            taskbar::invalidate_uia_cache();
            // 应用系统建议的 rect（DefWindowProc 对分层窗口也建议这样做）
            if lparam.0 != 0 {
                let suggested = unsafe { &*(lparam.0 as *const RECT) };
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    )
                };
            }
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
            LRESULT(0)
        }
        // ---- 全屏应用启动/退出时系统会广播此消息 ----
        // Shell 也用它通知任务栏自动隐藏，我们同步跟随。
        WM_WININICHANGE => {
            let _ = DefWindowProcW(hwnd, msg, wparam, lparam);
            // 设置变化可能影响任务栏布局/可用区，清几何 + UIA 缓存后重新探测；
            // 其中 ImmersiveColorSet（系统明暗主题切换）还会改变任务栏底色，
            // 这里同时刷新调色板（深色主题下颜色不变，浅色主题换用深色文字）。
            let state = get_state(hwnd);
            trace::set_trigger("msg:settings-change");
            state.renderer.refresh_theme();
            state.geometry.invalidate_cache();
            state.last_paging = None;
            taskbar::invalidate_uia_cache();
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
            LRESULT(0)
        }
        // ---- 窗口尺寸变化（兜底）----
        // 分层窗口通常不发送 WM_SIZE，正常流程由 reposition_and_render 统一处理。
        // 保留作为系统消息（DPI 变化等极端场景）的防御性兜底。
        WM_SIZE => {
            let state = get_state(hwnd);
            let lparam_val = lparam.0 as u32;
            let w = lparam_val & 0xFFFF;
            let h = (lparam_val >> 16) & 0xFFFF;
            if w > 0 && h > 0 {
                let _ = state.renderer.resize(w, h);
                let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
                render_only(state, hwnd, &cells, RenderReason::LayoutChanged);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            // 分层窗口理论上不接收 WM_PAINT，作为防御性兜底：调 render 重绘
            let state = get_state(hwnd);
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            render_only(state, hwnd, &cells, RenderReason::Timer);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        // ---- v3 剪贴板变更通知 ----
        // AddClipboardFormatListener 注册后，剪贴板内容变化时系统发此消息。
        // 分发给所有声明 INPUT_CLIPBOARD 的 v3 插件，插件自行 OpenClipboard 取数据。
        WM_CLIPBOARDUPDATE => {
            input::dispatch_clipboard_event();
            LRESULT(0)
        }
        // ---- RenderScheduler 唤醒 ----
        // 采集线程 / 插件 / Tauri 命令线程通过 scheduler.mark_dirty / mark_layout_dirty
        // 标记 dirty 后 PostMessage 此 WAKE 信号。monitor 线程收到后 consume dirty，
        // 根据 RenderReason 决定渲染策略。
        //
        // 帧节流原理：
        //   - redraw_pending：mark_dirty 时 CAS 设 true，只在 false→true 时 PostMessage
        //   - consume() 时设 pending=false，render 期间的新 dirty 会触发新的 WAKE
        //   - consume() 返回 None 表示无 dirty（pending 被消费但 dirty 已被上个 consume
        //     取走），此时跳过 render，避免重复绘制
        //   - 积压的 WAKE 消息：monitor 线程 render 完后处理下个 WAKE，consume 返回
        //     None 直接跳过，不会重复 render → 实现帧合并
        WM_HOST_COMMAND_WAKE => {
            let state = get_state(hwnd);
            trace::set_trigger("scheduler:wake");
            if let Some(reason) = scheduler::scheduler().and_then(|s| s.consume()) {
                match reason {
                    RenderReason::LayoutChanged => {
                        // 布局结构变化（tile 增删 / grid 变化 / metric 开关切换）：
                        // 重新 fetch tiles → 更新 monitor_data → reposition + render。
                        //
                        // 渲染线程不阻塞 fetch：采集线程可能正在插件里做网络请求
                        // （weather ≈20s 级），这里用 try_lock 降级——拿不到锁就用缓存
                        // cells 先重排+重绘，采集线程结束后发现结构变化会再次
                        // mark_layout_dirty，布局自然补齐。
                        let cells = match state.plugins.try_fetch_tiles() {
                            Some(cells) => {
                                let fp = data_fingerprint(&cells);
                                { *state.monitor_data.lock().unwrap() = cells.clone(); }
                                { *state.last_data_fingerprint.lock().unwrap() = fp; }
                                cells
                            }
                            None => state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default(),
                        };
                        reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
                    }
                    _ => {
                        // tile 内容变化 / 动画帧：
                        // 用缓存 cells 直接 render（采集线程已更新 monitor_data）
                        let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
                        // 防御性检查：如果列数变了（插件可能误调 request_redraw
                        // 而非 request_layout_change），升级为 reposition。
                        // layout() 带结构指纹缓存，这里调用零计算。
                        // plan_and_render 内部会检测宽度/列数变化并自动升级为 reposition。
                        render_only(state, hwnd, &cells, reason);
                    }
                }
            }
            // consume 返回 None：dirty 已被上个 WAKE 消费，跳过（帧合并）
            LRESULT(0)
        }
        WM_DESTROY => {
            // 卸载 v3 输入管道（键盘钩子 + 剪贴板监听），必须在窗口销毁前
            unsafe { input::uninstall(hwnd) };
            let state = get_state(hwnd);
            state.running.store(false, Ordering::Relaxed);
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState;
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 计算数据指纹：用于判断数据是否真的变化，避免无意义重绘。
/// 指纹 = (cells.len, 所有文本/对齐哈希, 所有 level 之和, 最后一个 value bits)
/// v2 插件靠 cells 哈希区分变化；v1 插件靠 label/value/decimals/unit 哈希。
fn data_fingerprint(cells: &[Tile]) -> (usize, u64, u64, u64) {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let len = cells.len();
    let mut hasher = DefaultHasher::new();
    let mut level_sum: u64 = 0;
    let mut last_val_bits: u64 = 0;
    for cell in cells {
        match &cell.content {
            TileContent::V1Text { label, value, decimals, unit, level } => {
                label.hash(&mut hasher);
                value.to_bits().hash(&mut hasher);
                decimals.hash(&mut hasher);
                unit.hash(&mut hasher);
                hasher.write_u8(0);
                level_sum += *level as u64;
                last_val_bits = value.to_bits();
            }
            TileContent::V2Text { cells, align, level } => {
                cells.hash(&mut hasher);
                align.hash(&mut hasher);
                hasher.write_u8(0);
                level_sum += *level as u64;
            }
            TileContent::V3Custom { .. } => {
                hasher.write_u8(0);
            }
        }
    }
    let text_hash = hasher.finish();
    (len, text_hash, level_sum, last_val_bits)
}

/// 托盘「显示监控条」：向 monitor 窗口投递恢复消息（线程安全、无阻塞）。
pub fn request_show_monitor() {
    let monitor_hwnd = HWND(MONITOR_HWND.load(Ordering::Relaxed));
    if monitor_hwnd.0 != 0 {
        unsafe {
            let _ = PostMessageW(monitor_hwnd, WM_SHOW_MONITOR, WPARAM(0), LPARAM(0));
        }
    }
}

/// WinEvent 钩子回调：前台窗口变化时被系统调用。
///
/// 注册时使用 `WINEVENT_OUTOFCONTEXT`，所以本回调运行在注册它的线程
/// （monitor 线程，拥有消息循环）上。回调里只做一件事：向窗口
/// PostMessage(WM_FOREGROUND_CHANGED)，把真正的处理交给 window_proc
/// 在正常消息派发阶段执行——避免在钩子里做任何耗时操作。
///
/// 注意：此函数可能从系统多个上下文被调用，必须保持无锁、无阻塞。
/// `MONITOR_HWND` 是 AtomicIsize，读取后构造 HWND，PostMessageW 是线程安全的。
unsafe extern "system" fn foreground_changed_callback(
    _h_win_event_hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _dw_event_thread: u32,
    _dwms_event_time: u32,
) {
    let monitor_hwnd = HWND(MONITOR_HWND.load(Ordering::Relaxed));
    if monitor_hwnd.0 != 0 {
        let _ = PostMessageW(monitor_hwnd, WM_FOREGROUND_CHANGED, WPARAM(0), LPARAM(0));
    }
}

/// 任务栏（含子窗口）事件回调：SHOW / HIDE / REORDER / LOCATIONCHANGE 触发时，
/// 过滤到 Shell_TrayWnd / Shell_SecondaryTrayWnd 子树，合并后通知窗口重新定位。
///
/// 过滤用 GetAncestor(GA_ROOT) + GetClassNameW，而不是每次 FindWindow：
/// 事件量可能很大（任务栏动画每一帧），回调必须足够轻。
unsafe extern "system" fn taskbar_event_callback(
    _h_win_event_hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _dw_event_thread: u32,
    _dwms_event_time: u32,
) {
    if hwnd.0 == 0 || !is_taskbar_subtree(hwnd) {
        return;
    }
    // 记录事件码：跟踪日志据此写出「哪条 WinEvent 触发了这次重定位」。
    TASKBAR_EVENT_CODE.store(event, Ordering::Relaxed);
    // 已有待处理事件时直接返回：处理函数会重新探测最新状态，
    // 动画期间没必要为每一帧排队一次 UIA/几何遍历。
    if TASKBAR_EVENT_PENDING.swap(true, Ordering::Relaxed) {
        return;
    }
    let monitor_hwnd = HWND(MONITOR_HWND.load(Ordering::Relaxed));
    if monitor_hwnd.0 != 0 {
        let _ = PostMessageW(monitor_hwnd, WM_TASKBAR_LOCATION_CHANGED, WPARAM(0), LPARAM(0));
    }
}

/// hwnd 是否属于任务栏子树（任务栏本身或它的任意内容窗口）。
///
/// 这是每个 WinEvent 回调的第一道过滤，直接用宽字符比较，
/// 不做 `String::from_utf16_lossy` —— 全桌面 LOCATIONCHANGE 的每次回调都会走到这里。
unsafe fn is_taskbar_subtree(hwnd: HWND) -> bool {
    let root = GetAncestor(hwnd, GA_ROOT);
    if root.0 == 0 {
        return false;
    }
    let mut class_name = [0u16; 64];
    let len = GetClassNameW(root, &mut class_name);
    if len == 0 {
        return false;
    }
    let name = &class_name[..len as usize];
    name == w!("Shell_TrayWnd").as_wide() || name == w!("Shell_SecondaryTrayWnd").as_wide()
}
