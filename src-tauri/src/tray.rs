use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, TrayIconBuilder, TrayIconEvent},
    App, Manager, Result,
};

/// 创建托盘图标 + 菜单 + 事件处理。
///
/// 行为：
///   - 左键单击托盘图标 → 显示/隐藏主窗口
///   - 右键菜单"打开设置" → 显示主窗口
///   - 右键菜单"退出程序" → 退出整个进程
pub fn create_tray(app: &App) -> Result<()> {
    let show_item = MenuItem::with_id(app, "show", &crate::t!("tray.open_settings"), true, None::<&str>)?;
    let separator1 = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", &crate::t!("tray.quit"), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &separator1, &quit_item])?;

    let icon = app.default_window_icon().unwrap().clone();

    let _tray = TrayIconBuilder::new()
        .icon(icon)
        .menu(&menu)
        .show_menu_on_left_click(true)
        .tooltip(crate::t!("tray.tooltip"))
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "show" => {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            }
            "quit" => {
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click { button: MouseButton::Left, .. } => {
                let app = tray.app_handle();
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }
            _ => {}
        })
        .build(app)?;
    Ok(())
}
