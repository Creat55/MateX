pub mod config;
pub mod error;
pub mod monitor;

mod tray;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{Manager, State, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tray::create_tray;

use crate::config::{load_settings, save_settings_to_disk, MetricEnabledState};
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
                let enabled = metric_enable_state.metrics.get(&key).unwrap();
                MetricView { id: m.id.clone(), name: m.name.clone(), description: m.description.clone(), enabled: enabled.clone() }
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

/// 整体读 metric 开关（备用，前端一般用 get_plugins 一次性拿）
#[tauri::command]
fn get_metric_enabled(metric_state: State<'_, Mutex<MetricEnabledState>>) -> Result<HashMap<String, bool>, AppError> {
    let metric_enable_state = &*metric_state.lock().unwrap();
    Ok(metric_enable_state.metrics.clone())
}

/// 前端提交全部修改：整体替换 metrics map，落盘，返回成功
#[tauri::command]
fn set_metric_enabled(
    app: tauri::AppHandle,
    metric_state: State<'_, Mutex<MetricEnabledState>>,
    metrics: HashMap<String, bool>,
) -> Result<(), AppError> {
    let mut state = metric_state.lock().unwrap();
    state.metrics = metrics;
    drop(state);
    save_settings_to_disk(&app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init()) // ⚠️必须先注册 dialog 插件
        .plugin(tauri_plugin_opener::init())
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
        .invoke_handler(tauri::generate_handler![greet, get_plugins, get_metric_enabled, set_metric_enabled])
        .run(tauri::generate_context!())
        .unwrap();
}
