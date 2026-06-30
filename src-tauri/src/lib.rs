pub mod error;
pub mod plugin_manager;
pub mod render;
pub mod sprite;
pub mod taskbar;

pub mod config;
mod taskbar_monitor;
mod tray;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{Manager, State, WindowEvent};
use tray::create_tray;

use crate::config::{load_settings, save_settings_to_disk, MetricEnabledState};
use crate::plugin_manager::PluginManager;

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
) -> Result<Vec<PluginView>, String> {
    let snapshot = metric_state.lock().map_err(|e| e.to_string())?;

    let mut out = Vec::new();
    for plugin in plugin_manager.all_plugins() {
        let metrics = plugin
            .metrics_info()
            .iter()
            .map(|m| {
                let key = MetricEnabledState::to_metric_key(&plugin.info.id, &m.id);
                let enabled = snapshot.metrics.get(&key).copied().unwrap_or(m.enabled);
                MetricView { id: m.id.clone(), name: m.name.clone(), description: m.description.clone(), enabled }
            })
            .collect();
        out.push(PluginView {
            id: plugin.info.id.clone(),
            name: plugin.info.name.clone(),
            version: plugin.info.version.clone(),
            author: plugin.info.author.clone(),
            description: plugin.info.description.clone(),
            metrics,
        });
    }
    Ok(out)
}

/// 整体读 metric 开关（备用，前端一般用 get_plugins 一次性拿）
#[tauri::command]
fn get_metric_enabled(metric_state: State<'_, Mutex<MetricEnabledState>>) -> Result<HashMap<String, bool>, String> {
    let snap = metric_state.lock().map_err(|e| e.to_string())?;
    Ok(snap.metrics.clone())
}

/// 前端提交全部修改：整体替换 metrics map，落盘，返回成功
#[tauri::command]
fn set_metric_enabled(
    app: tauri::AppHandle,
    metric_state: State<'_, Mutex<MetricEnabledState>>,
    metrics: HashMap<String, bool>,
) -> Result<(), String> {
    {
        let mut state = metric_state.lock().map_err(|e| e.to_string())?;
        state.metrics = metrics;
    }
    save_settings_to_disk(&app).map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            create_tray(app)?;
            let app_handle = app.handle();
            let (display_state, metric_enabled_state) = load_settings(app_handle);
            app.manage(Mutex::new(display_state));
            app.manage(Mutex::new(metric_enabled_state));

            // 初始化 plugin_manager 并作为 managed state 暴露给 commands
            let plugin_manager = Arc::new(PluginManager::new(app_handle)?);
            app.manage(plugin_manager.clone());

            taskbar_monitor::init_taskbar_monitor(app_handle, plugin_manager)?;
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
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![greet, get_plugins, get_metric_enabled, set_metric_enabled])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
