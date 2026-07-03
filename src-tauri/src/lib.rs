pub mod config;
pub mod error;
pub mod monitor;

mod tray;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tauri::{Manager, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::DialogExt;
use tray::create_tray;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::config::{load_settings, save_settings_to_disk, DisplayState, MetricEnabledState};
use crate::error::AppError;
use crate::monitor::init_taskbar_monitor;
use crate::monitor::plugin_manager::PluginManager;

#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

/// 前端友好的插件结构（含每个 metric 的开关快照）
#[derive(serde::Serialize)]
struct PluginView {
    id: String,
    name: String,
    version: String,
    author: String,
    description: String,
    metrics: Vec<MetricView>,
}

#[derive(serde::Serialize)]
struct MetricView {
    id: String,
    name: String,
    description: String,
    enabled: bool,
}

/// 读取所有插件元信息，把 MetricEnabledState 的开关状态 join 进来
#[tauri::command]
fn get_plugins(
    plugin_manager: State<'_, Arc<PluginManager>>,
    metric_state: State<'_, Mutex<MetricEnabledState>>,
) -> Result<Vec<PluginView>, AppError> {
    let metric_enable_state = &*metric_state.lock().unwrap();

    let mut plugin_vec = Vec::new();
    for plugin in plugin_manager.all_plugins() {
        let metrics = plugin
            .metrics_info()
            .iter()
            .map(|m| {
                let key = MetricEnabledState::to_metric_key(&plugin.info.id, &m.id);
                let enabled = metric_enable_state.metrics.get(&key).copied().unwrap_or(false);
                MetricView { id: m.id.clone(), name: m.name.clone(), description: m.description.clone(), enabled }
            })
            .collect();
        plugin_vec.push(PluginView {
            id: plugin.info.id.clone(),
            name: plugin.info.name.clone(),
            version: plugin.info.version.clone(),
            author: plugin.info.author.clone(),
            description: plugin.info.description.clone(),
            metrics,
        });
    }
    Ok(plugin_vec)
}

/// 返回插件加载阶段收集到的错误信息（供前端弹窗展示）
/// 用主动 invoke 查询，避免依赖事件监听时序（setup 阶段 emit 时前端可能还没注册 listener）
#[tauri::command]
fn get_plugin_load_errors(plugin_manager: State<'_, Arc<PluginManager>>) -> Vec<String> {
    plugin_manager.load_errors().clone()
}

/// 整体读 metric 开关（含渲染顺序——key 的顺序即渲染顺序）
#[tauri::command]
fn get_metric_enabled(metric_state: State<'_, Mutex<MetricEnabledState>>) -> Result<indexmap::IndexMap<String, bool>, AppError> {
    Ok(metric_state.lock().unwrap().metrics.clone())
}

/// 前端提交全部修改：整体替换 metrics（含顺序），重算 mask + order_index，落盘
#[tauri::command]
fn set_metric_enabled(
    app: tauri::AppHandle,
    metric_state: State<'_, Mutex<MetricEnabledState>>,
    plugin_manager: State<'_, Arc<PluginManager>>,
    metrics: indexmap::IndexMap<String, bool>,
) -> Result<(), AppError> {
    let mut state = metric_state.lock().unwrap();
    state.metrics = metrics;
    // 根据新数据重算所有插件的 mask + 渲染顺序索引（采集线程下次 tick 即生效）
    plugin_manager.update_masks(&state.metrics);
    plugin_manager.update_order(&state.metrics);
    drop(state);
    save_settings_to_disk(&app)?;
    Ok(())
}

// =====================================================================
//  DisplayState 相关命令（前端"窗口调整"页用）
// =====================================================================

/// 读取当前 DisplayState（窗口/单元格/字体/颜色等所有显示参数）
#[tauri::command]
fn get_display_state(display_state: State<'_, Mutex<DisplayState>>) -> Result<DisplayState, AppError> {
    Ok(display_state.lock().unwrap().clone())
}

/// 写入完整 DisplayState：更新 managed state → 落盘 → 同步 taskbar 全局参数
/// → PostMessage 通知 monitor 线程更新 renderer + 重新定位 + 重绘。
///
/// 注意：tray_gap / tray_fallback_offset 不在 DisplayState 里，
/// 这里读取旧 TaskbarParams 后只覆盖 display 相关字段，保留其余值。
#[tauri::command]
fn set_display_state(
    app: tauri::AppHandle,
    display_state: State<'_, Mutex<DisplayState>>,
    new_state: DisplayState,
) -> Result<(), AppError> {
    // 1. 更新 managed state
    {
        let mut s = display_state.lock().unwrap();
        *s = new_state.clone();
    }
    // 2. 落盘（锁已释放，避免重入死锁）
    save_settings_to_disk(&app)?;

    // 3. 同步更新 taskbar 全局参数（影响 compute_window_width / compute_position）
    let mut p = monitor::taskbar::current_params();
    p.window_height_offset = new_state.window_height_offset;
    p.window_x_offset = new_state.window_x_offset;
    p.window_y_offset = new_state.window_y_offset;
    p.cell_width = new_state.cell_width as i32;
    p.cell_gap_x = new_state.cell_gap_x as i32;
    p.padding = new_state.padding as i32;
    monitor::taskbar::set_params(p);
    // 4. 清空位置缓存，强制下一次 reposition 重新调 SetWindowPos
    monitor::taskbar::invalidate_last_rect();

    // 5. PostMessage 通知 monitor 线程：DisplayState 已变，更新 renderer + 重绘
    let hwnd_raw = monitor::MONITOR_HWND.load(Ordering::Relaxed);
    if hwnd_raw != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd_raw),
                monitor::WM_DISPLAY_CHANGED,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
    Ok(())
}

// =====================================================================
//  开机自启相关命令（前端"关于"页用）
// =====================================================================

/// 查询开机自启是否已启用
#[tauri::command]
fn get_autostart_enabled(app: tauri::AppHandle) -> Result<bool, AppError> {
    Ok(app.autolaunch().is_enabled().unwrap_or(false))
}

/// 启用/禁用开机自启
#[tauri::command]
fn set_autostart_enabled(app: tauri::AppHandle, enabled: bool) -> Result<(), AppError> {
    let manager = app.autolaunch();
    if enabled {
        manager.enable().map_err(|e| AppError::BusinessLogic(e.to_string()))?;
    } else {
        manager.disable().map_err(|e| AppError::BusinessLogic(e.to_string()))?;
    }
    Ok(())
}

// =====================================================================
//  应用信息相关命令（前端"关于"页用）
// =====================================================================

/// 前端友好的应用信息结构
#[derive(serde::Serialize)]
struct AppInfo {
    name: String,
    version: String,
    identifier: String,
    description: String,
    authors: String,
}

/// 返回应用关于信息（名称/版本/标识符/描述/作者）
#[tauri::command]
fn get_app_info(app: tauri::AppHandle) -> AppInfo {
    let pkg = app.package_info();
    AppInfo {
        name: pkg.name.to_string(),
        version: pkg.version.to_string(),
        identifier: app.config().identifier.clone(),
        description: pkg.description.to_string(),
        authors: pkg.authors.to_string(),
    }
}

/// 在资源管理器中打开用户配置文件 settings.json 所在目录。
///
/// 选择在 Rust 端用 explorer.exe 起子进程，而不是走 tauri_plugin_opener 的前端 API，
/// 原因：opener 的 `open_path` / `reveal_item_in_dir` 命令都需要在 capabilities 里
/// 显式授权，且调用链经过 IPC 比较绕；直接在 Rust 端 spawn 进程更简单、零额外权限。
#[tauri::command]
fn open_config_dir(app: tauri::AppHandle) -> Result<(), AppError> {
    let config_path = crate::config::get_config_path(&app)?;
    let dir = config_path
        .parent()
        .ok_or_else(|| AppError::BusinessLogic("无法获取配置目录".into()))?;
    std::process::Command::new("explorer.exe")
        .arg(dir)
        .spawn()
        .map_err(|e| AppError::BusinessLogic(format!("打开目录失败: {}", e)))?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init()) // ⚠️必须先注册 dialog 插件
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None, // 无额外启动参数
        ))
        .setup(|app| {
            create_tray(app)?;
            let app_handle = app.handle();
            let (display_state, metric_enabled_state) = load_settings(app_handle);
            app.manage(Mutex::new(display_state));
            app.manage(Mutex::new(metric_enabled_state));

            // 初始化 plugin_manager 并作为 managed state 暴露给 commands
            let plugin_manager = match PluginManager::new(app_handle) {
                Ok(pm) => Arc::new(pm),
                Err(e) => {
                    // 弹出一个系统级的原生错误弹窗 (阻塞式)
                    app_handle
                        .dialog()
                        .message(format!("插件管理器初始化失败，程序即将退出。\n错误信息: {}", e))
                        .title("致命错误")
                        .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                        .blocking_show();
                    std::process::exit(1); // 强行杀死整个进程
                }
            };
            app.manage(plugin_manager.clone());

            // 启动monitor线程
            let app_handle_for_monitor_thread = app_handle.clone();
            std::thread::spawn(move || {
                if let Err(e) = init_taskbar_monitor(&app_handle_for_monitor_thread, plugin_manager) {
                    // 子线程死了
                    app_handle_for_monitor_thread
                        .dialog()
                        .message(format!("任务栏监控服务启动失败！\n错误信息: {}\n请检查系统权限或是否有其他程序占用。", e))
                        .title("服务崩溃")
                        .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                        .blocking_show();
                    std::process::exit(1);
                }
            });
            Ok(())
        })
        // 主窗口 close 拦截：点 X 改为隐藏，进程驻留托盘
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            greet,
            get_plugins,
            get_plugin_load_errors,
            get_metric_enabled,
            set_metric_enabled,
            get_display_state,
            set_display_state,
            get_autostart_enabled,
            set_autostart_enabled,
            get_app_info,
            open_config_dir
        ])
        .run(tauri::generate_context!())
        .unwrap();
}
