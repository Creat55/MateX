// =====================================================================
//  taskbar_monitor.rs (原 main.rs)
//  ---------------------------------------------------------------------
//  被 Tauri setup 调用的任务栏监控核心。
// =====================================================================

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{save_settings_to_disk, DisplayState, MetricEnabledState};
use crate::error::AppError;
use crate::monitor::plugin::SafeMetricValue;
use crate::{monitor, render, taskbar}; // 根据你的模块结构调整
const WM_UPDATE_TIMER: usize = (WM_USER + 1) as usize;
const WM_REPOSITION_TIMER: usize = (WM_USER + 2) as usize;
const WM_ANIM_TIMER: usize = (WM_USER + 3) as usize;
const REPOSITION_INTERVAL_MS: u32 = 500;
const ANIM_INTERVAL_MS: u32 = 500;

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
pub fn init_taskbar_monitor(app: &AppHandle) -> Result<(), AppError> {
    // 1. 加载插件配置
    let metric_state = app.state::<Mutex<MetricEnabledState>>();
    let metric_state = &mut *metric_state.lock().unwrap();
    // 2. 自动发现并加载所有插件
    let monitor = monitor::SystemMonitor::new(app)?;

    // 3. 同步 config
    for plugin in monitor.all_plugins() {
        let plugin_id = &plugin.info.id;
        for metric in plugin.metrics_info() {
            let metric_id = &metric.id;
            let key = MetricEnabledState::to_metric_key(plugin_id, metric_id);
            metric_state.metrics.entry(key).or_insert(metric.enabled);
        }
    }
    // 4. 保存配置
    save_settings_to_disk(app)?;

    // 4.加载taskbar位置的配置
    let taskbar_state = app.state::<Mutex<DisplayState>>();
    let taskbar_state = &*taskbar_state.lock().unwrap();
    let update_interval_ms = 500;

    let monitor_data: Arc<Mutex<Vec<SafeMetricValue>>> = Arc::new(Mutex::new(Vec::new()));
    let running = Arc::new(AtomicBool::new(true));

    // 5. Win32 初始化 (在 Tauri 主线程上创建 HWND)
    unsafe {
        let hmodule = GetModuleHandleW(None)?;
        let hinstance = HINSTANCE(hmodule.0);

        let _atom = taskbar::create_window_class(hinstance);
        let hwnd = taskbar::create_taskbar_window(hinstance)?;

        let ref_hdc = GetDC(HWND::default());
        let _ = ReleaseDC(HWND::default(), ref_hdc);

        let app_state = Box::new(AppState {
            monitor_data: monitor_data.clone(),
            renderer: render::GdiRenderer::new(taskbar_state.clone()),
            running: running.clone(),
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(app_state) as isize);

        // 6. 启动后台采集线程
        let monitor_data_bg = monitor_data.clone();
        let running_bg = running.clone();

        let metric_enable = metric_state.metrics.clone();
        std::thread::spawn(move || {
            let interval = Duration::from_millis(update_interval_ms as u64);
            let mut next_tick = Instant::now();

            while running_bg.load(Ordering::Relaxed) {
                let items = monitor.collect(&metric_enable);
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

        // 7. 设置定时器 (Tauri 的消息循环会帮我们分发 WM_TIMER 消息到 window_proc)
        SetTimer(hwnd, WM_UPDATE_TIMER, update_interval_ms, None);
        SetTimer(hwnd, WM_REPOSITION_TIMER, REPOSITION_INTERVAL_MS, None);
        SetTimer(hwnd, WM_ANIM_TIMER, ANIM_INTERVAL_MS, None);

        // 注意：这里去掉了 while GetMessageW() 的死循环，交还控制权给 Tauri。
    }

    Ok(())
}

// =====================================================================
//  精简后的 window_proc (去除了菜单和退出逻辑)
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
            // 移除了 PostQuitMessage(0); 避免让整个 Tauri 进程崩溃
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
