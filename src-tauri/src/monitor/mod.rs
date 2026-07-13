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
use crate::monitor::taskbar::engine::{Align, Tile, TileContent};
use crate::monitor::wm::*;

// 重新定位间隔（毫秒）：500ms。
const REPOSITION_INTERVAL_MS: u32 = 500;
// 动画更新间隔（毫秒）：500ms。
const ANIM_INTERVAL_MS: u32 = 500;
// 重绘间隔（毫秒）：1000ms。
const UPDATE_INTERVAL_MS: u64 = 1000;

/// 全局存储 monitor 窗口 HWND，供 WinEvent 钩子回调（系统线程）和
/// set_display_state 命令（Tauri 命令线程）PostMessage 用。
pub static MONITOR_HWND: AtomicIsize = AtomicIsize::new(0);

// =====================================================================
//  AppState
// =====================================================================
struct AppState {
    monitor_data: Arc<Mutex<Vec<Tile>>>,
    renderer: D2dRenderer,
    running: Arc<AtomicBool>,
    /// 任务栏窗口的尺寸/位置/DPI 状态管理（实例化，不再用全局 static）。
    geometry: taskbar::GeometryManager,
    /// 上一次重绘时的数据指纹：用于判断新数据是否真的变化，避免无意义重绘（闪烁）。
    /// 指纹 = (tiles.len, 所有文本哈希, 所有 level 之和, 最后一个 value bits)
    last_data_fingerprint: Mutex<(usize, u64, u64, u64)>,
    /// 上一次的全屏状态：用于 WM_FOREGROUND_CHANGED 时判断是否真的发生变化。
    /// 只有全屏状态变化时才 ShowWindow，避免每次切窗口都调 reposition（UIA 慢）。
    last_fullscreen: AtomicBool,
    /// Tauri AppHandle：用于在 window_proc 中访问 managed state（如 DisplayState）。
    /// AppHandle 是 Clone + Send + Sync，存这里安全。
    app: AppHandle,
    /// PluginManager 引用：WM_V3_LAYOUT_CHANGED 时重新 fetch tiles 用。
    /// 命名为 plugins（而非 monitor），避免与模块名 / MONITOR_HWND / monitor_data 混淆。
    plugins: Arc<plugin_manager::PluginManager>,
}

unsafe fn get_state(hwnd: HWND) -> &'static mut AppState {
    &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState)
}

// =====================================================================
//  暴露给 Tauri 调用的初始化函数
// =====================================================================
pub fn init_taskbar_monitor(app: &AppHandle, pm: Arc<plugin_manager::PluginManager>) -> Result<(), AppError> {
    let mut modified = false;
    // 1. 同步 config：把插件声明的 metric 合并进 metric_state
    {
        let metric_state = app.state::<Mutex<MetricEnabledState>>();
        let mut metric_state = metric_state.lock().unwrap();
        for plugin in pm.all_plugins() {
            let plugin_id = &plugin.info().id;
            for metric in plugin.metrics_info() {
                let metric_id = &metric.id;
                let key = MetricEnabledState::to_metric_key(plugin_id, metric_id);
                metric_state.metrics.entry(key).or_insert_with(|| {
                    modified = true;
                    metric.enabled
                });
            }
        }
    }

    // 2. 保存配置（此时 metric_state 锁已释放，可安全重入）
    if modified {
        save_settings_to_disk(app)?;
    }

    // 3. 根据当前 metric_state 初始化每个插件的 mask 缓存 + 渲染顺序索引
    //    采集线程直接读 mask / order_index，不再每秒查 HashMap
    {
        let metric_state = app.state::<Mutex<MetricEnabledState>>();
        let guard = metric_state.lock().unwrap();
        pm.update_masks(&guard.metrics);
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
            return Err(AppError::BusinessLogic(format!("CoInitializeEx 失败: 0x{:08X}", hr.0 as u32)));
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
            tray_gap: 20,
            tray_fallback_offset: 200,
            cell_width: display_state.cell_width as i32,
            cell_gap_x: display_state.cell_gap_x as i32,
            padding: display_state.padding as i32,
            position_mode: taskbar::PositionMode::from_str(&display_state.position_mode),
        });

        // 算初始列数：构造占位 tiles 走 count_columns 贪心排版，与运行时一致。
        // v3 插件初始不可见（fetch 返回 false），不计入；首个 collect 周期后由
        // count_columns 精确校正（v3 激活时 WM_V3_LAYOUT_CHANGED 会触发 reposition）。
        let initial_column_count = {
            let metric_state = app.state::<Mutex<MetricEnabledState>>();
            let guard = metric_state.lock().unwrap();
            let mut tiles: Vec<Tile> = Vec::new();
            for plugin in pm.all_plugins() {
                // v3 初始不可见，跳过
                if plugin.info().abi_version >= 3 {
                    continue;
                }
                let pid = plugin.info().id.as_str();
                for m in plugin.metrics_info() {
                    let key = MetricEnabledState::to_metric_key(pid, m.id.as_str());
                    if guard.metrics.get(&key).copied().unwrap_or(false) {
                        if plugin.info().abi_version >= 2 {
                            tiles.push(Tile::v2(Vec::new(), plugin.grid(), Align::default(), 0));
                        } else {
                            tiles.push(Tile::v1("", 0.0, 0, "", 0));
                        }
                    }
                }
            }
            taskbar::engine::layout::count_columns(&tiles)
        };

        let _atom = taskbar::create_window_class(hinstance);

        // 创建 GeometryManager 实例，算初始位置（DPI + 任务栏探测 + fallback）
        let mut geometry = taskbar::GeometryManager::new(taskbar::current_params());
        let (init_x, init_y, init_w, init_h) = geometry.initial_rect(initial_column_count);

        // 创建分层弹出窗口：WS_POPUP + WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT
        // hWndParent = NULL，避免干扰系统任务栏 Z 序稳定性
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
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
            return Err(AppError::BusinessLogic("CreateWindowExW 失败".into()));
        }

        // 存 HWND 到全局，供 WinEvent 钩子回调 PostMessage 用
        MONITOR_HWND.store(hwnd.0 as isize, Ordering::Relaxed);

        let monitor_data: Arc<Mutex<Vec<Tile>>> = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(AtomicBool::new(true));

        // D2D 渲染器：需要 hwnd 查 DPI + 通过 UpdateLayeredWindow 上屏到此窗口。
        // 创建后立即 resize 一次，让 render target / DIB section 就绪。
        let renderer = D2dRenderer::new(hwnd, display_state)?;
        let app_state = Box::new(AppState {
            monitor_data: monitor_data.clone(),
            renderer,
            running: running.clone(),
            geometry,
            last_data_fingerprint: Mutex::new((0, 0, 0, 0)),
            last_fullscreen: AtomicBool::new(false),
            app: app.clone(),
            plugins: pm.clone(),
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
        //    直接用插件缓存的 mask 采集，不读 metric_enabled state。
        //    mask 由 set_metric_enabled 命令或启动时 init_taskbar_monitor 写入。
        //    采集完成后 PostMessage(WM_NEW_DATA) 主动通知窗口重绘——
        //    不再等下个 WM_TIMER，反应更快且只在数据变化时重绘（减少闪烁）。
        let monitor_data_bg = monitor_data.clone();
        let running_bg = running.clone();
        let pm_bg = pm.clone();

        std::thread::spawn(move || {
            let interval = Duration::from_millis(UPDATE_INTERVAL_MS);
            let mut next_tick = Instant::now();

            while running_bg.load(Ordering::Relaxed) {
                // 直接用插件缓存的 mask，不读取 metric_enabled state（mask 由 set_metric_enabled 命令更新）
                let tiles = pm_bg.fetch_tiles();
                {
                    let mut data_guard = monitor_data_bg.lock().unwrap();
                    *data_guard = tiles;
                }
                // 主动通知窗口：有新数据了，立即重绘（不等下次 tick）
                let _ = PostMessageW(hwnd, WM_NEW_DATA, WPARAM(0), LPARAM(0));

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
        // 重绘不再用定时器：由采集线程 PostMessage(WM_NEW_DATA) 驱动，数据一到立即重绘。
        // 只保留 reposition 定时器（处理 Explorer 重启 / 分辨率变化）和动画定时器。
        SetTimer(hwnd, WM_REPOSITION_TIMER, REPOSITION_INTERVAL_MS as u32, None);
        SetTimer(hwnd, WM_ANIM_TIMER, ANIM_INTERVAL_MS as u32, None);

        // ---- 安装前台窗口变化钩子 ----
        // 用户切到全屏游戏/视频时，前台窗口变化事件比 500ms 轮询快得多，
        // 能在进入/退出全屏的瞬间触发 reposition（含全屏检测），立即隐藏/恢复。
        let _hook = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(foreground_changed_callback), 0, 0, WINEVENT_OUTOFCONTEXT);

        // ---- 安装任务栏位置变化钩子 ----
        // 监听 EVENT_OBJECT_LOCATIONCHANGE，回调中过滤 Shell_TrayWnd，
        // 任务栏隐藏/出现/移动时立即触发 reposition，0 延迟（替代 500ms 轮询）。
        let _hook2 = SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(taskbar_location_changed_callback),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );

        // ---- 安装 v3 输入事件管道（按需：有 v3 插件声明 INPUT_KEYBOARD / INPUT_CLIPBOARD 时）----
        // 键盘钩子和剪贴板监听独立安装，互不依赖。
        let kb_hooks = pm.collect_keyboard_hooks();
        let cb_hooks = pm.collect_clipboard_hooks();
        let (kb_ok, cb_ok) = input::install(hwnd, kb_hooks, cb_hooks);
        if kb_ok {
            eprintln!("[v3] 全局键盘钩子已安装");
        }
        if cb_ok {
            eprintln!("[v3] 剪贴板格式监听器已注册");
        }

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
        // ---- 采集线程发来的"新数据已就绪"通知 ----
        // D2D 主动 present 模式：数据指纹变化时直接调 renderer.render 上屏，
        // 不再走 InvalidateRect → WM_PAINT 路径（分层窗口不接收 WM_PAINT）。
        WM_NEW_DATA => {
            let state = get_state(hwnd);
            let (need_redraw, tiles) = match state.monitor_data.lock() {
                Ok(d) => {
                    let fp = data_fingerprint(&d);
                    let need = {
                        let mut last = state.last_data_fingerprint.lock().unwrap();
                        if *last != fp {
                            *last = fp;
                            true
                        } else {
                            false
                        }
                    };
                    (need, d.clone())
                }
                Err(_) => (false, Vec::new()),
            };
            if need_redraw {
                let _ = state.renderer.render(&tiles);
            }
            LRESULT(0)
        }
        // ---- 前台窗口变化钩子发来的通知 ----
        // 关键：这里只做快速全屏检测 + ShowWindow，不调 reposition_window。
        // 原因：reposition_window 在 Win11 上会做 UIA 遍历（很慢），如果每次切窗口
        // 都调，monitor 线程消息循环会被阻塞，鼠标光标变成 loading 转圈。
        // 全屏检测本身很快（GetForegroundWindow + GetWindowRect），只有全屏状态
        // 真的变化时才 ShowWindow，位置更新交给 500ms 的 reposition 定时器。
        WM_FOREGROUND_CHANGED => {
            let state = get_state(hwnd);
            let now_fs = taskbar::is_fullscreen_active(hwnd);
            let prev_fs = state.last_fullscreen.swap(now_fs, Ordering::Relaxed);
            if now_fs != prev_fs {
                if now_fs {
                    // 进入全屏：隐藏窗口
                    let _ = ShowWindow(hwnd, SW_HIDE);
                } else {
                    // 退出全屏：恢复显示（位置由下次 reposition timer 校正）
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
            LRESULT(0)
        }
        // ---- 前端 set_display_state 命令发来的通知 ----
        // DisplayState 已被前端修改并落盘 + taskbar params 已更新 + LAST_RECT 已清空。
        // monitor 线程这里：拉最新 DisplayState → 更新 renderer → 重新定位 → 强制重绘。
        WM_DISPLAY_CHANGED => {
            let state = get_state(hwnd);
            let new_display = state.app.state::<Mutex<DisplayState>>().lock().map(|g| g.clone()).unwrap_or_default();
            // 更新渲染器持有的 DisplayState（影响字体/颜色/单元格尺寸）
            state.renderer.set_display(new_display);
            // 从全局 CONFIG 同步最新参数（同时清 last_rect 缓存，强制 SetWindowPos）
            state.geometry.sync_from_global();
            let count = state.monitor_data.lock().map(|d| taskbar::engine::layout::count_columns(&d)).unwrap_or(0);
            let _ = state.geometry.reposition(hwnd, count);
            // 强制重绘：set_display 可能改了颜色/字体，必须立即刷新
            let tiles = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            let _ = state.renderer.render(&tiles);
            LRESULT(0)
        }
        // ---- 任务栏位置/大小变化钩子发来的通知 ----
        // EVENT_OBJECT_LOCATIONCHANGE 监听到 Shell_TrayWnd 变化（隐藏/出现/移动），
        // 立即重新定位 + 修复 Z 序（0 延迟，替代 500ms 轮询）。
        WM_TASKBAR_LOCATION_CHANGED => {
            let state = get_state(hwnd);
            let count = state.monitor_data.lock().map(|d| taskbar::engine::layout::count_columns(&d)).unwrap_or(0);
            let _ = state.geometry.reposition(hwnd, count);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == WM_ANIM_TIMER {
                // 动画定时器：强制重绘（不检查指纹），让天气滚动等基于时间的动画流畅
                let state = get_state(hwnd);
                let tiles = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
                let _ = state.renderer.render(&tiles);
            } else if wparam.0 == WM_REPOSITION_TIMER {
                // 从 monitor_data 算当前 metric 数量，让宽度随启用的 metric 动态变化
                let state = get_state(hwnd);
                let count = state.monitor_data.lock().map(|d| taskbar::engine::layout::count_columns(&d)).unwrap_or(0);
                let _ = state.geometry.reposition(hwnd, count);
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
        // ---- 系统显示参数变化（分辨率/DPI/多显示器）----
        WM_DISPLAYCHANGE => {
            let state = get_state(hwnd);
            let count = state.monitor_data.lock().map(|d| taskbar::engine::layout::count_columns(&d)).unwrap_or(0);
            let _ = state.geometry.reposition(hwnd, count);
            // 分辨率/DPI 变化：强制重绘（reposition 会触发 WM_SIZE → resize + render）
            let tiles = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            let _ = state.renderer.render(&tiles);
            LRESULT(0)
        }
        // ---- 全屏应用启动/退出时系统会广播此消息 ----
        // Shell 也用它通知任务栏自动隐藏，我们同步跟随。
        WM_WININICHANGE => {
            let _ = DefWindowProcW(hwnd, msg, wparam, lparam);
            // 设置变化可能影响任务栏可见性，立即重新定位（含显隐判断）
            let state = get_state(hwnd);
            let count = state.monitor_data.lock().map(|d| taskbar::engine::layout::count_columns(&d)).unwrap_or(0);
            let _ = state.geometry.reposition(hwnd, count);
            LRESULT(0)
        }
        // ---- 窗口尺寸变化（reposition 调 SetWindowPos 触发）----
        // D2D render target / DIB section 依赖窗口尺寸，必须 resize 重建。
        WM_SIZE => {
            let state = get_state(hwnd);
            let lparam_val = lparam.0 as u32;
            let w = lparam_val & 0xFFFF;
            let h = (lparam_val >> 16) & 0xFFFF;
            if w > 0 && h > 0 {
                let _ = state.renderer.resize(w, h);
                // resize 后立即重绘当前数据
                let tiles = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
                let _ = state.renderer.render(&tiles);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            // 分层窗口理论上不接收 WM_PAINT，作为防御性兜底：调 render 重绘
            let state = get_state(hwnd);
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let tiles = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            let _ = state.renderer.render(&tiles);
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
        // ---- v3 插件主动请求重绘 ----
        // 插件通过 HostApiV3.request_redraw 回调 PostMessage 此消息，
        // 用于驱动自身动画（如音乐示波器 30fps）。
        // 只用缓存 tiles 重新渲染，不重新 fetch——避免 v1/v2 被高频拖累刷新。
        // 需要改变 tile 可见性时插件应发 WM_V3_LAYOUT_CHANGED。
        WM_V3_REQUEST_REDRAW => {
            let state = get_state(hwnd);
            let tiles = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            let _ = state.renderer.render(&tiles);
            LRESULT(0)
        }
        // ---- v3 插件 tile 可见性变化 ----
        // 插件状态变化导致需要出现/消失时发此消息（如剪贴板进入 Browsing、
        // 音乐播放器开始播放）。触发完整 fetch + layout + reposition。
        WM_V3_LAYOUT_CHANGED => {
            let state = get_state(hwnd);
            let tiles = state.plugins.fetch_tiles();
            {
                let mut data_guard = state.monitor_data.lock().unwrap();
                *data_guard = tiles.clone();
            }
            // 更新指纹，避免下个 WM_NEW_DATA 又重绘一次
            let fp = data_fingerprint(&tiles);
            {
                let mut last = state.last_data_fingerprint.lock().unwrap();
                *last = fp;
            }
            let _ = state.renderer.render(&tiles);
            let new_cols = taskbar::engine::layout::count_columns(&tiles);
            let _ = state.geometry.reposition(hwnd, new_cols);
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
        // 鼠标命中测试：返回 HTTRANSPARENT 告诉 Windows "鼠标没点中我，穿透到底下"。
        // 双保险：即使 WS_EX_TRANSPARENT 在某些场景未生效，这里也能保证不触发光标 Loading。
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 计算数据指纹：用于判断数据是否真的变化，避免无意义重绘。
/// 指纹 = (tiles.len, 所有文本/对齐哈希, 所有 level 之和, 最后一个 value bits)
/// v2 插件靠 cells 哈希区分变化；v1 插件靠 label/value/decimals/unit 哈希。
fn data_fingerprint(tiles: &[Tile]) -> (usize, u64, u64, u64) {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let len = tiles.len();
    let mut hasher = DefaultHasher::new();
    let mut level_sum: u64 = 0;
    let mut last_val_bits: u64 = 0;
    for tile in tiles {
        match &tile.content {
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

/// 任务栏位置/大小变化回调：EVENT_OBJECT_LOCATIONCHANGE 触发时，
/// 过滤出 Shell_TrayWnd，立即通知窗口重新定位（0 延迟跟随任务栏隐藏/出现）。
unsafe extern "system" fn taskbar_location_changed_callback(
    _h_win_event_hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _dw_event_thread: u32,
    _dwms_event_time: u32,
) {
    // 只关心 Shell_TrayWnd（系统任务栏）的位置变化
    let taskbar_hwnd = FindWindowW(w!("Shell_TrayWnd"), None);
    if hwnd.0 != 0 && hwnd == taskbar_hwnd {
        let monitor_hwnd = HWND(MONITOR_HWND.load(Ordering::Relaxed));
        if monitor_hwnd.0 != 0 {
            let _ = PostMessageW(monitor_hwnd, WM_TASKBAR_LOCATION_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
}
