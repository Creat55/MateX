use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, TrayIconBuilder, TrayIconEvent},
    App, Manager, Result, WebviewUrl, WebviewWindowBuilder,
};

/// 显示主窗口（从托盘 / 监控条右键菜单 / 单实例唤醒复用）。
///
/// 懒创建：启动时不再创建设置窗口（避免常驻进程无谓初始化 WebView2），
/// 首次需要时才按原窗口参数（label=main、800x600、居中）创建。
pub fn show_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        return;
    }
    match WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
        .title("Mate∞配置")
        .inner_size(800.0, 600.0)
        .center()
        .build()
    {
        Ok(win) => {
            let _ = win.set_focus();
        }
        Err(e) => eprintln!("[tray] 创建设置窗口失败: {e}"),
    }
}

/// 创建托盘图标 + 菜单 + 事件处理。
///
/// 行为：
///   - 左键单击托盘图标 → 显示主窗口
///   - 右键菜单"打开设置" → 显示主窗口
///   - 右键菜单"显示监控条" → 恢复被监控条右键菜单隐藏的监控条
///   - 右键菜单"退出程序" → 退出整个进程
pub fn create_tray(app: &App) -> Result<()> {
    let show_item = MenuItem::with_id(app, "show", &crate::t!("tray.open_settings"), true, None::<&str>)?;
    let show_monitor_item = MenuItem::with_id(app, "show_monitor", &crate::t!("tray.show_monitor"), true, None::<&str>)?;
    let separator1 = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", &crate::t!("tray.quit"), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &show_monitor_item, &separator1, &quit_item])?;

    let icon = app.default_window_icon().unwrap().clone();

    let _tray = TrayIconBuilder::new()
        .icon(icon)
        .menu(&menu)
        .show_menu_on_left_click(true)
        .tooltip(crate::t!("tray.tooltip"))
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "show_monitor" => crate::monitor::request_show_monitor(),
            "quit" => {
                // 退出前统一卸载插件（有超时上限，不会拖慢退出）。
                crate::monitor::plugin_manager::shutdown_before_exit(app);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click { button: MouseButton::Left, .. } => {
                show_main_window(tray.app_handle());
            }
            _ => {}
        })
        .build(app)?;
    Ok(())
}
