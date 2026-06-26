use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    App, Result,
};

pub fn create_tray(app: &App) -> Result<()> {
    // 1. 创建菜单项
    let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

    // 2. 获取应用图标
    let icon = app.default_window_icon().unwrap().clone();

    // 3. 构建托盘
    let _tray = TrayIconBuilder::new().icon(icon).menu(&menu).build(app)?;
    Ok(())
}
