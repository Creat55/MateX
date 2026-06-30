use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, TrayIconBuilder, TrayIconEvent},
    App, Manager, Result,
};

/// 创建托盘图标 + 菜单 + 事件处理。
///
/// 行为：
///   - 左键双击托盘图标 → 显示/隐藏主窗口
///   - 右键菜单"打开设置" → 显示主窗口
///   - 右键菜单"退出程序" → 退出整个进程
pub fn create_tray(app: &App) -> Result<()> {
    let show_item = MenuItem::with_id(app, "show", "打开设置", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出程序", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

    let icon = app.default_window_icon().unwrap().clone();

    let tray = TrayIconBuilder::new()
        .icon(icon)
        .menu(&menu)
        .tooltip("MateX")
        .on_menu_event(|app, event| match event.id.as_ref() {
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
        .build(app)?;

    // 关键：Tauri 2 的 TrayIcon 在 Drop 时会从系统托盘移除图标。
    // 如果不保活，函数返回后 _tray 被 drop → 图标立即消失。
    // Box::leak 让它活到进程结束，OS 负责清理。
    Box::leak(Box::new(tray));

    Ok(())
}
