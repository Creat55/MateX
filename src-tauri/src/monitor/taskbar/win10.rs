use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::{FindWindowExW, FindWindowW, GetClassNameW, GetParent, GetWindowRect},
};

use crate::monitor::taskbar::{dpi_scale, params};

/// 选择：贴近系统托盘（任务栏右下角时钟、网络、音量等所在的 TrayNotifyWnd）。
/// 找不到时退化到"任务栏右端 - 一个固定偏移"。
///
/// DPI 缩放读全局缓存（由 reposition_window 入口更新）。
pub fn near_tray_x(taskbar_hwnd: HWND, taskbar_rect: &RECT, window_width: i32) -> i32 {
    let _ = taskbar_hwnd; // 不再需要 hwnd 算 DPI，保留参数兼容调用方签名
    let p = params();
    let scale = dpi_scale();
    let tray_gap = (p.tray_gap as f64 * scale) as i32;

    if let Some(tray) = find_notification_area() {
        // x坐标 = 托盘的x坐标 - 向左移动窗口宽度 - 再向左移动gap
        tray.left - window_width - tray_gap
    } else {
        // 找不到托盘时，盲定右端（default 200px）
        let tray_fallback_offset = (p.tray_fallback_offset as f64 * scale) as i32;
        // 即x坐标 = 任务栏总长 - 向左移动窗口宽度 - 再向左移动200
        taskbar_rect.right - window_width - tray_fallback_offset
    }
    .max(0)
}

/// 找到系统托盘（TrayNotifyWnd）的屏幕坐标。
///
/// 三级回退策略（从快到慢）：
///   1) TrayNotifyWnd 作为 Shell_TrayWnd 的直接子窗口
///   2) 递归搜索所有后代
///   3) 找 TrayClockWClass 取其父窗口
///
/// 注：Win10 / Win11 的托盘结构相似，此函数共用。
fn find_notification_area() -> Option<RECT> {
    unsafe {
        let taskbar = FindWindowW(windows::core::w!("Shell_TrayWnd"), None);
        if taskbar.0 == 0 {
            return None;
        }

        // 策略 1：直接子窗口
        let tray = FindWindowExW(taskbar, None, windows::core::w!("TrayNotifyWnd"), None);
        if tray.0 != 0 {
            let mut rect = RECT::default();
            let _ = GetWindowRect(tray, &mut rect);
            return Some(rect);
        }

        // 策略 2：递归搜索
        if let Some(h) = find_child_recursive(taskbar, "TrayNotifyWnd") {
            let mut rect = RECT::default();
            let _ = GetWindowRect(h, &mut rect);
            return Some(rect);
        }

        // 策略 3：通过 TrayClockWClass 找父窗口
        if let Some(parent) = find_child_class_and_get_parent(taskbar, "TrayClockWClass") {
            let mut rect = RECT::default();
            let _ = GetWindowRect(parent, &mut rect);
            return Some(rect);
        }

        None
    }
}

/// 递归搜索：在 hwnd 的所有后代中查找匹配 class_name 的窗口。
fn find_child_recursive(parent: HWND, class_name: &str) -> Option<HWND> {
    unsafe {
        let mut buf = [0u16; 128]; // 64→128：留足余量，防止超长类名截断
        let mut child = FindWindowExW(parent, None, None, None);
        while child.0 != 0 {
            let len = GetClassNameW(child, &mut buf);
            let name = String::from_utf16_lossy(&buf[..len as usize]);
            if name == class_name {
                return Some(child);
            }
            if let Some(found) = find_child_recursive(child, class_name) {
                return Some(found);
            }
            child = FindWindowExW(parent, child, None, None);
        }
        None
    }
}

/// 递归搜索 class_name，找到后返回其父窗口。
///
/// 修复：旧版直接 `return Some(GetParent(child))`，当 GetParent 返回 0
/// （无父窗口）时仍然返回 Some(0)，导致调用方对空 HWND 调 GetWindowRect。
/// 现在加判空。
fn find_child_class_and_get_parent(parent: HWND, class_name: &str) -> Option<HWND> {
    unsafe {
        let mut buf = [0u16; 128];
        let mut child = FindWindowExW(parent, None, None, None);
        while child.0 != 0 {
            let len = GetClassNameW(child, &mut buf);
            let name = String::from_utf16_lossy(&buf[..len as usize]);
            if name == class_name {
                let parent = GetParent(child);
                if parent.0 != 0 {
                    return Some(parent);
                }
            }
            if let Some(found) = find_child_class_and_get_parent(child, class_name) {
                return Some(found);
            }
            child = FindWindowExW(parent, child, None, None);
        }
        None
    }
}
