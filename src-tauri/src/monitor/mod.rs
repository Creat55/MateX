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
use crate::monitor::taskbar::engine::scheduler::{self, RenderReason};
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
    let paging = taskbar::engine::layout::PagingParams::unbounded();
    let layout = taskbar::engine::layout::layout(cells, &paging);
    if let Some((w, h)) = state.geometry.reposition(hwnd, layout.page_cols) {
        let _ = state.renderer.resize(w, h);
    }
    // 分层窗口位置必须通过 UpdateLayeredWindow 的 pptDst 显式设置，
    // SetWindowPos 更新的位置不会反映到 ULW（DWM 用上次 ULW 的位置渲染）。
    // 因此 render 前把 last_position 同步给 Compositor。
    if let Some((x, y)) = state.geometry.last_position() {
        state.renderer.set_position(x, y);
    }
    let _ = state.renderer.render(cells, &layout, reason);
}

/// 仅渲染（不 reposition）。用于数据内容变化但结构未变的场景。
/// Layout 由缓存提供（结构指纹匹配时零计算）。
unsafe fn render_only(state: &mut AppState, cells: &[Tile], reason: RenderReason) {
    let paging = taskbar::engine::layout::PagingParams::unbounded();
    let layout = taskbar::engine::layout::layout(cells, &paging);
    // 即使不 reposition，也要把上次位置同步给 Compositor：
    // 窗口可能被其他路径（如 SetWindowPos 修复 Z 序）移动过，
    // 而 ULW 的 pptDst 是位置的唯一权威来源。
    if let Some((x, y)) = state.geometry.last_position() {
        state.renderer.set_position(x, y);
    }
    let _ = state.renderer.render(cells, &layout, reason);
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
            tray_fallback_offset: 200,
            cell_width: display_state.cell_width as i32,
            cell_gap_x: display_state.cell_gap_x as i32,
            position_mode: taskbar::PositionMode::from_str(&display_state.position_mode),
        });

        // 算初始列数：构造占位 cells 走 count_columns 贪心排版，与运行时一致。
        // v3 插件初始不可见（fetch 返回 false），不计入；首个 collect 周期后由
        // count_columns 精确校正（v3 激活时 WM_V3_LAYOUT_CHANGED 会触发 reposition）。
        let initial_column_count = {
            let metric_state = app.state::<Mutex<MetricEnabledState>>();
            let guard = metric_state.lock().unwrap();
            let mut cells: Vec<Tile> = Vec::new();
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
                            cells.push(Tile::v2(Vec::new(), plugin.grid(), Align::default(), 0));
                        } else {
                            cells.push(Tile::v1("", 0.0, 0, "", 0));
                        }
                    }
                }
            }
            taskbar::engine::layout::layout(&cells, &taskbar::engine::layout::PagingParams::unbounded()).page_cols
        };

        let _atom = taskbar::create_window_class(hinstance);

        // 创建 GeometryManager 实例，算初始位置（DPI + 任务栏探测 + fallback）
        let mut geometry = taskbar::GeometryManager::new(taskbar::current_params());
        let (init_x, init_y, init_w, init_h) = geometry.initial_rect(initial_column_count);

        // 创建分层弹出窗口：
        //   WS_EX_LAYERED    : per-pixel alpha 分层窗口（UpdateLayeredWindow 上屏）
        //   WS_EX_TOOLWINDOW : 不在任务栏/Alt+Tab 显示
        //   WS_EX_TRANSPARENT: 鼠标穿透，不干扰任务栏交互
        //   WS_EX_TOPMOST    : 与系统任务栏同层（任务栏本身是 TOPMOST），Z 序由 SetWindowPos 稳定控制
        //   WS_EX_NOACTIVATE : ★ 不参与激活流程。窗口永不抢焦点，Windows 不会在 Tauri 主窗口
        //                      隐藏/关闭时尝试激活 monitor。缺这个标志会导致：
        //                      - Tauri 关闭后进程只剩 monitor popup，Windows 重排 activation/z-order
        //                      - DWM 把 layered window 标记为 inactive（视觉变"淡"）
        //                      - Win+D 显示桌面时 monitor 参与激活重排导致被隐藏
        //                      配合 ShowWindow(SW_SHOWNOACTIVATE) + SetWindowPos(SWP_NOACTIVATE) 三重保证。
        //   hWndParent = NULL：无 owner，避免干扰系统任务栏 Z 序稳定性。
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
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
        // reposition 定时器处理 Explorer 重启 / 分辨率变化等系统事件。
        // 动画定时器驱动基于时间的动画（天气滚动等）。
        SetTimer(hwnd, WM_REPOSITION_TIMER, REPOSITION_INTERVAL_MS as u32, None);
        SetTimer(hwnd, WM_ANIM_TIMER, ANIM_INTERVAL_MS as u32, None);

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
        // ---- 前台窗口变化钩子发来的通知 ----
        // 做两件事：
        //   1. 快速全屏检测 + ShowWindow
        //   2. Z 序检测 + 按需修复
        //
        // Z 序修复策略（解决 TranslucentTb/Win11 任务栏提升自己盖住 monitor 的问题）：
        //   任务栏在切换窗口时会主动 SetWindowPos 提升自己到 TOPMOST 顶部，
        //   导致 monitor 被盖住。这里用 GetWindow(GW_HWNDPREV) 检测上方是否有窗口，
        //   仅在 Z 序被破坏时才调 SetWindowPos(HWND_TOP) 修复。
        //
        //   ★ 与"每次都调 SetWindowPos"的区别：
        //   - 每次 都调 → 主动参与 Windows 激活流程，与 Explorer 竞争，DWM 标记 inactive
        //   - 仅被破坏时调 → 不主动参与激活流程，只是被动修复，SWP_NOACTIVATE 保证不抢焦点
        //   GetWindow 检测非常轻量（微秒级），不会阻塞消息循环。
        //
        // 不做 reposition_window（Win11 上 UIA 遍历很慢），位置更新交给 500ms 定时器。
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

            // Z 序修复：仅在非全屏 + Z 序被破坏时才调 SetWindowPos。
            // 这样任务栏提升后，monitor 会在同一消息处理中立即恢复，延迟极小。
            if !now_fs {
                let need_z_fix = unsafe {
                    let prev = GetWindow(hwnd, GW_HWNDPREV);
                    prev.0 != 0
                };
                if need_z_fix {
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOP,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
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
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
            LRESULT(0)
        }
        // ---- 任务栏位置/大小变化钩子发来的通知 ----
        // EVENT_OBJECT_LOCATIONCHANGE 监听到 Shell_TrayWnd 变化（隐藏/出现/移动），
        // 立即重新定位 + 修复 Z 序（0 延迟，替代 500ms 轮询）。
        // 同时清空 UIA 图标区缓存：任务栏移动后图标区位置也变了，必须重新探测。
        WM_TASKBAR_LOCATION_CHANGED => {
            taskbar::invalidate_uia_cache();
            let state = get_state(hwnd);
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == WM_ANIM_TIMER {
                // 动画定时器：强制重绘（不检查指纹），让天气滚动等基于时间的动画流畅
                let state = get_state(hwnd);
                let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
                render_only(state, &cells, RenderReason::Timer);
            } else if wparam.0 == WM_REPOSITION_TIMER {
                // 从 monitor_data 算当前 metric 数量，让宽度随启用的 metric 动态变化
                let state = get_state(hwnd);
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
            // 分辨率变化：清缓存强制重新探测位置
            state.geometry.invalidate_cache();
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
            state.geometry.invalidate_cache();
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
            // 设置变化可能影响任务栏可见性，立即重新定位（含显隐判断）
            let state = get_state(hwnd);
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
                render_only(state, &cells, RenderReason::LayoutChanged);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            // 分层窗口理论上不接收 WM_PAINT，作为防御性兜底：调 render 重绘
            let state = get_state(hwnd);
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
            render_only(state, &cells, RenderReason::Timer);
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
            if let Some(reason) = scheduler::scheduler().and_then(|s| s.consume()) {
                match reason {
                    RenderReason::LayoutChanged => {
                        // 布局结构变化（tile 增删 / grid 变化 / metric 开关切换）：
                        // 重新 fetch tiles → 更新 monitor_data → reposition + render
                        let cells = state.plugins.fetch_tiles();
                        let fp = data_fingerprint(&cells);
                        { *state.monitor_data.lock().unwrap() = cells.clone(); }
                        { *state.last_data_fingerprint.lock().unwrap() = fp; }
                        reposition_and_render(state, hwnd, &cells, RenderReason::LayoutChanged);
                    }
                    _ => {
                        // tile 内容变化 / 动画帧：
                        // 用缓存 cells 直接 render（采集线程已更新 monitor_data）
                        let cells = state.monitor_data.lock().map(|d| d.clone()).unwrap_or_default();
                        // 防御性检查：如果列数变了（插件可能误调 request_redraw
                        // 而非 request_layout_change），升级为 reposition。
                        // layout() 带结构指纹缓存，这里调用零计算。
                        let paging = taskbar::engine::layout::PagingParams::unbounded();
                        let layout = taskbar::engine::layout::layout(&cells, &paging);
                        if state.geometry.last_column_count() != Some(layout.page_cols) {
                            reposition_and_render(state, hwnd, &cells, reason);
                        } else {
                            render_only(state, &cells, reason);
                        }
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
        // 鼠标命中测试：返回 HTTRANSPARENT 告诉 Windows "鼠标没点中我，穿透到底下"。
        // 双保险：即使 WS_EX_TRANSPARENT 在某些场景未生效，这里也能保证不触发光标 Loading。
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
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
