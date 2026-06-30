// =====================================================================
//  taskbar_monitor.rs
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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{save_settings_to_disk, DisplayState, MetricEnabledState};
use crate::error::AppError;
use crate::plugin_manager::plugin::SafeMetricValue;
use crate::{plugin_manager, render, taskbar};

const WM_UPDATE_TIMER: usize = (WM_USER + 1) as usize;
const WM_REPOSITION_TIMER: usize = (WM_USER + 2) as usize;
const WM_ANIM_TIMER: usize = (WM_USER + 3) as usize;
const REPOSITION_INTERVAL_MS: u32 = 500;
const ANIM_INTERVAL_MS: u32 = 500;
const UPDATE_INTERVAL_MS: u64 = 1000;

// =====================================================================
//  AppState
// =====================================================================
struct AppState {
    monitor_data: Arc<Mutex<Vec<SafeMetricValue>>>,
    renderer: render::GdiRenderer,
    running: Arc<AtomicBool>,
}

unsafe fn get_state(hwnd: HWND) -> &'static mut AppState {
    &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState)
}

// =====================================================================
//  暴露给 Tauri 调用的初始化函数
// =====================================================================
pub fn init_taskbar_monitor(app: &AppHandle, monitor: Arc<plugin_manager::PluginManager>) -> Result<(), AppError> {
    // 1. 同步 config：把插件声明的 metric 合并进 metric_state
    {
        let metric_state = app.state::<Mutex<MetricEnabledState>>();
        let mut metric_state = metric_state.lock().unwrap();
        for plugin in monitor.all_plugins() {
            let plugin_id = &plugin.info.id;
            for metric in plugin.metrics_info() {
                let metric_id = &metric.id;
                let key = MetricEnabledState::to_metric_key(plugin_id, metric_id);
                metric_state.metrics.entry(key).or_insert(metric.enabled);
            }
        }
    }

    // 2. 保存配置（此时 metric_state 锁已释放，可安全重入）
    save_settings_to_disk(app)?;

    // 3. 在专用线程上创建 monitor 窗口 + 运行消息循环。
    //    这样主线程只负责 Tauri webview，拖动主窗口不会阻塞 monitor。
    let app_handle = app.clone();
    let (tx, rx) = mpsc::channel::<Result<(), String>>();

    std::thread::spawn(move || {
        unsafe {
            // ---- Win32 窗口创建 ----
            let hmodule = match GetModuleHandleW(None) {
                Ok(h) => h,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };
            let hinstance = HINSTANCE(hmodule.0);

            let _atom = taskbar::create_window_class(hinstance);
            let hwnd = match taskbar::create_taskbar_window(hinstance) {
                Ok(h) => h,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };

            let ref_hdc = GetDC(HWND::default());
            let _ = ReleaseDC(HWND::default(), ref_hdc);

            // 读取 DisplayState 用于创建渲染器
            let display_state = {
                let state = app_handle.state::<Mutex<DisplayState>>();
                let guard = state.lock().unwrap();
                guard.clone()
            };

            let monitor_data: Arc<Mutex<Vec<SafeMetricValue>>> = Arc::new(Mutex::new(Vec::new()));
            let running = Arc::new(AtomicBool::new(true));

            let app_state = Box::new(AppState {
                monitor_data: monitor_data.clone(),
                renderer: render::GdiRenderer::new(display_state),
                running: running.clone(),
            });
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(app_state) as isize);

            // ---- 启动数据采集线程 ----
            //    每次 collect 前从 managed state 取最新开关快照，
            //    这样前端 set_metric_enabled 后最多 1 秒内生效。
            let monitor_data_bg = monitor_data.clone();
            let running_bg = running.clone();
            let app_handle_bg = app_handle.clone();
            let monitor_bg = monitor.clone();

            std::thread::spawn(move || {
                let interval = Duration::from_millis(UPDATE_INTERVAL_MS);
                let mut next_tick = Instant::now();

                while running_bg.load(Ordering::Relaxed) {
                    let metric_enable = {
                        let state = app_handle_bg.state::<Mutex<MetricEnabledState>>();
                        let guard = state.lock().unwrap();
                        guard.metrics.clone()
                    };
                    let items = monitor_bg.collect(&metric_enable);
                    let mut data_guard = monitor_data_bg.lock().unwrap();
                    *data_guard = items;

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
            SetTimer(hwnd, WM_UPDATE_TIMER, UPDATE_INTERVAL_MS as u32, None);
            SetTimer(hwnd, WM_REPOSITION_TIMER, REPOSITION_INTERVAL_MS, None);
            SetTimer(hwnd, WM_ANIM_TIMER, ANIM_INTERVAL_MS, None);

            // 通知主线程：窗口创建成功
            let _ = tx.send(Ok(()));

            // ---- 消息循环（本线程独占）----
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });

    // 等待 monitor 线程完成窗口创建（或失败）
    match rx.recv() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(AppError::StartupFailed(e)),
        Err(e) => Err(AppError::StartupFailed(format!("monitor 线程启动失败: {e}"))),
    }
}

// =====================================================================
//  window_proc（运行在 monitor 线程上）
// =====================================================================
pub unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            if wparam.0 == WM_UPDATE_TIMER || wparam.0 == WM_ANIM_TIMER {
                let _ = InvalidateRect(hwnd, None, false);
            } else if wparam.0 == WM_REPOSITION_TIMER {
                taskbar::reposition_window(hwnd);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            taskbar::reposition_window(hwnd);
            let _ = InvalidateRect(hwnd, None, true);
            LRESULT(0)
        }
        WM_PAINT => {
            let state = get_state(hwnd);
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            {
                if let Ok(items) = state.monitor_data.lock() {
                    state.renderer.paint(hwnd, hdc, &items);
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            let state = get_state(hwnd);
            state.running.store(false, Ordering::Relaxed);
            // monitor 现在有独立线程和消息循环，PostQuitMessage 只退出本线程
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
