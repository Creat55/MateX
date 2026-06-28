pub mod error;
pub mod monitor;
pub mod render;
pub mod sprite;
pub mod taskbar;
pub mod user_config;

pub mod config;
mod taskbar_monitor;
mod tray; // 引入刚才重构的模块

use tray::create_tray;

#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            create_tray(app)?;
            Ok(())
        })
        .setup(|_app| {
            // 2. 调用我们重构的核心逻辑
            // 这会在主线程创建 HWND，然后由 Tauri 继续接管后续的主消息循环
            taskbar_monitor::init_taskbar_monitor()?;
            Ok(())
        })
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![greet])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
