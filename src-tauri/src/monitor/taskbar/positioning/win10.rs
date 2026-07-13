// =====================================================================
//  Win10 任务栏策略
//  ---------------------------------------------------------------------
//  Win10 任务栏窗口层次（底部为例）：
//    Shell_TrayWnd
//      ├─ ReBarWindow32          ← 工具条容器（Win10 必有）
//      │    └─ MSTaskSwWClass     ← 运行中的程序图标区
//      ├─ TrayNotifyWnd          ← 系统托盘（时钟、网络、音量）
//      └─ ...（Start、Search 等）
//
//  Win10 原生任务栏图标永远左对齐，不存在居中模式。
//  居中检测仅用于兼容第三方工具（如 StartAllBack 旧版把 Win10 任务栏居中）。
//  =====================================================================

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// 判断任务栏图标是否居中。
///
/// Win10 原生任务栏**永远左对齐**，此函数主要为兼容第三方居中工具。
///
/// 判定逻辑：
///   1) 找到 ReBarWindow32 → MSTaskSwWClass
///   2) 快速排除：MSTaskSwWClass.left < 任务栏宽度的 1/8 → 左对齐
///   3) 中心点距离 < 任务栏宽度的 1/5 → 居中
pub fn is_centered(taskbar_hwnd: HWND, taskbar_rect: &RECT) -> bool {
    unsafe {
        let rebar = FindWindowExW(taskbar_hwnd, None, w!("ReBarWindow32"), None);
        if rebar.0 == 0 {
            return false;
        }

        let task_sw = FindWindowExW(rebar, None, w!("MSTaskSwWClass"), None);
        if task_sw.0 == 0 {
            return false;
        }

        let taskbar_width = taskbar_rect.right - taskbar_rect.left;
        if taskbar_width <= 0 {
            return false;
        }

        let mut icons_rect = RECT::default();
        let _ = GetWindowRect(task_sw, &mut icons_rect);

        // 快速排除：Win10 左对齐时 MSTaskSwWClass 紧贴任务栏左边
        if icons_rect.left < taskbar_rect.left + taskbar_width / 8 {
            return false;
        }

        let taskbar_center = taskbar_rect.left + taskbar_width / 2;
        let icons_center = icons_rect.left + (icons_rect.right - icons_rect.left) / 2;

        // 中心点距离 < 任务栏宽度的 1/5 视为居中
        (icons_center - taskbar_center).abs() < taskbar_width / 5
    }
}

/// 找到"开始菜单 + 搜索 + 应用图标"那块区域的屏幕坐标。
///
/// Win10 路径：Shell_TrayWnd → ReBarWindow32 → MSTaskSwWClass
pub fn find_icons_area(taskbar_hwnd: HWND) -> Option<RECT> {
    unsafe {
        let rebar = FindWindowExW(taskbar_hwnd, None, w!("ReBarWindow32"), None);
        if rebar.0 == 0 {
            return None;
        }
        let task_sw = FindWindowExW(rebar, None, w!("MSTaskSwWClass"), None);
        if task_sw.0 == 0 {
            return None;
        }
        let mut rect = RECT::default();
        let _ = GetWindowRect(task_sw, &mut rect);
        Some(rect)
    }
}
