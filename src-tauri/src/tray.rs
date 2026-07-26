use std::sync::atomic::Ordering;

use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, TrayIconBuilder, TrayIconEvent},
    App, Manager, Result, Wry,
};

use crate::PetUserVisible;

/// 托盘菜单中"桌面伴侣"勾选项的句柄。
/// 暴露给 set_pet_visible 命令，使其能从命令处理器同步菜单勾选状态
/// （前端"关于"页切换开关时，托盘菜单勾选也要同步）。
pub struct PetTrayCheckItem(pub CheckMenuItem<Wry>);

/// 创建托盘图标 + 菜单 + 事件处理。
///
/// 行为：
///   - 左键单击托盘图标 → 显示/隐藏主窗口
///   - 右键菜单"打开设置" → 显示主窗口
///   - 右键菜单"桌面伴侣"（勾选项） → 开关桌面伴侣窗口，并落地到 settings.json
///   - 右键菜单"退出程序" → 退出整个进程
///
/// 桌面伴侣可见性状态机：
///   - 用户期望可见性 PetUserVisible 由三处写入：托盘菜单、关于页开关、启动时从 settings.json 加载
///   - patrol 线程在此基础上叠加全屏隐藏：实际可见 = user_visible && !fullscreen
///   - 切换时立即 show/hide 窗口（全屏时即便 user_visible=true 也会被 patrol 再次隐藏）
///
/// 调用时序：必须在 PetUserVisible state 注册之后调用，以便读取持久化的初始值。
pub fn create_tray(app: &App) -> Result<()> {
    // 从已加载的 settings 同步初始勾选状态
    let initial_visible = app
        .try_state::<PetUserVisible>()
        .map(|v| v.0.load(Ordering::Relaxed))
        .unwrap_or(true);

    let show_item = MenuItem::with_id(app, "show", &crate::t!("tray.open_settings"), true, None::<&str>)?;
    let pet_item = CheckMenuItem::with_id(app, "toggle_pet", &crate::t!("tray.toggle_pet"), true, initial_visible, None::<&str>)?;
    let separator1 = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", &crate::t!("tray.quit"), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &pet_item, &separator1, &quit_item])?;

    // 把 CheckMenuItem manage 起来，set_pet_visible 命令可访问以同步勾选
    app.manage(PetTrayCheckItem(pet_item.clone()));

    let icon = app.default_window_icon().unwrap().clone();

    // CheckMenuItem 内部 Arc，clone 后可在闭包中操作勾选状态
    let pet_item_clone = pet_item.clone();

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
            "toggle_pet" => {
                // 翻转用户期望可见性
                let state = app.state::<PetUserVisible>();
                let new_visible = !state.0.load(Ordering::Relaxed);
                state.0.store(new_visible, Ordering::Relaxed);
                // 同步菜单勾选状态（避免依赖系统自动切换，确保与全局状态一致）
                let _ = pet_item_clone.set_checked(new_visible);
                // 立即应用可见性（全屏时 patrol 会在下一帧覆盖回隐藏）
                if let Some(win) = app.get_webview_window("pet") {
                    if new_visible {
                        let _ = win.show();
                    } else {
                        let _ = win.hide();
                    }
                }
                // 落地到 settings.json
                let _ = crate::config::save_settings_to_disk(app);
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
