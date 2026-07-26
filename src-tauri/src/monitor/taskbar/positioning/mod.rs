// =====================================================================
//  taskbar/positioning/mod.rs
//  ---------------------------------------------------------------------
//  风格选择：决定窗口在任务栏中的水平定位基准。
//
//  两种定位模式：
//    Icons → 图标区左侧（推荐 Win11 居中方案）
//    Tray  → 托盘区左侧（推荐老版本 Windows 7/8/10）
//
//  首次启动时由 detect_initial_position_mode() 自动判断并写入配置，
//  之后用户可手动修改。
//
//  图标区探测策略（HWND 优先，UIA 备选）：
//    win11::find_icons_area 内部先试 HWND（ReBarWindow32→MSTaskSwWClass），
//    失败才试 UIA（TaskbarFrame + StartButton）。HWND 路径微秒级且稳定，
//    UIA 路径作为 Win11 22H2+ 原生任务栏的兜底。
//  Icons 模式下探测失败或结果不合理（x<0）都回退到托盘区左边。
//
//  依赖关系：PositionMode / TaskbarParams / DPI 缓存定义在 geometry.rs，
//  本模块只负责"探测 + 分发"逻辑。
// =====================================================================

mod win10;
mod win11;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::monitor::taskbar::geometry::{DpiScale, PositionMode, ScaledParams};

// 重新导出：win11 的 START_DEFAULT_WIDTH 供 geometry 用
// invalidate_uia_cache 供 monitor 线程在任务栏位置变化时调用
pub use win11::{invalidate_uia_cache, START_DEFAULT_WIDTH};

/// 首次启动自动检测定位模式。
///
/// 检测逻辑（与运行时 horizontal_x 无关，仅在配置缺失时运行一次）：
///   1. 找到 Shell_TrayWnd
///   2. 优先 Win10 HWND 探测（找到 MSTaskSwWClass → Win10 风格）
///   3. Win10 找到 → 按 win10::is_centered 判断（兼容第三方居中工具）
///   4. Win10 未找到 → Win11 原生，按 win11::is_centered（注册表优先）
///   5. 居中 → Icons，左对齐 → Tray
///   6. 任何探测失败 → Tray（保守回退）
pub fn detect_initial_position_mode() -> PositionMode {
    let (taskbar_hwnd, taskbar_rect) = unsafe {
        let taskbar_hwnd = FindWindowW(w!("Shell_TrayWnd"), None);
        if taskbar_hwnd.0 == 0 {
            return PositionMode::Tray;
        }

        let mut taskbar_rect = RECT::default();
        if GetWindowRect(taskbar_hwnd, &mut taskbar_rect).is_err() {
            return PositionMode::Tray;
        }

        (taskbar_hwnd, taskbar_rect)
    };

    // 优先 Win10 HWND 探测
    if win10::find_icons_area(taskbar_hwnd).is_some() {
        if win10::is_centered(taskbar_hwnd, &taskbar_rect) {
            return PositionMode::Icons;
        }
    } else {
        // Win11 原生（win11::find_icons_area 内部 HWND 优先 → UIA 备选）
        if win11::is_centered(taskbar_hwnd, &taskbar_rect) {
            return PositionMode::Icons;
        }
    }
    PositionMode::Tray
}

// =====================================================================
//  横向 x 分发
//  =====================================================================

/// 计算x轴起点坐标
/// 横向 x 的选择，根据 position_mode 分发。  两种情况： 起点<--monitor宽度--icon    起点<--monitor宽度--tray
///
/// 两种模式：
///   - Icons → 走图标区左边（探测失败或 x<0 回退到托盘区）
///   - Tray  → 走托盘区左边
///
/// 探测顺序：win11::find_icons_area 内部 HWND 优先（ReBarWindow32→MSTaskSwWClass），
/// 失败才试 UIA。win10::find_icons_area 作为额外兜底（与 win11 HWND 路径相同，
/// 但语义上明确表示 Win10 经典任务栏）。
///
/// 参数 sp 已含 DPI 缩放，dpi 仅用于缩放 START_DEFAULT_WIDTH 常量。
pub fn horizontal_x(sp: &ScaledParams, dpi: DpiScale, taskbar_hwnd: HWND, taskbar_rect: &RECT, window_width: i32) -> i32 {
    let start_reserved = dpi.scale(START_DEFAULT_WIDTH);

    match sp.position_mode {
        PositionMode::Icons => {
            // win11::find_icons_area 内部 HWND 优先 → UIA 备选
            let icons_rect = win11::find_icons_area(taskbar_hwnd)
                .or_else(|| win10::find_icons_area(taskbar_hwnd));
            if let Some(icons_rect) = icons_rect {
                let x = icons_rect.left - window_width - sp.tray_gap - start_reserved;
                if x >= 0 {
                    return x;
                }
            }
            // 探测失败或 x<0，回退到托盘区
            near_tray_x(sp, taskbar_hwnd, taskbar_rect, window_width)
        }
        PositionMode::Tray => near_tray_x(sp, taskbar_hwnd, taskbar_rect, window_width),
    }
}

// =====================================================================
//  托盘区定位（Win10 / Win11 通用）
//  =====================================================================

/// 选择：贴近系统托盘（任务栏右下角时钟、网络、音量等所在的 TrayNotifyWnd）。
/// 找不到时退化到"任务栏右端 - 一个固定偏移"。
///
/// sp 中 tray_gap / tray_fallback_offset 已含 DPI 缩放，无需再算。
pub fn near_tray_x(sp: &ScaledParams, taskbar_hwnd: HWND, taskbar_rect: &RECT, window_width: i32) -> i32 {
    let _ = taskbar_hwnd; // 不再需要 hwnd 算 DPI，保留参数兼容调用方签名

    if let Some(tray) = find_tray() {
        // x坐标 = 托盘的x坐标 - 向左移动窗口宽度 - 再向左移动gap
        tray.left - window_width - sp.tray_gap
    } else {
        // 找不到托盘时，盲定右端200（default 200px）
        // 即x坐标 = 任务栏总长 - 向左移动窗口宽度 - 再向左移动200
        taskbar_rect.right - window_width - sp.tray_fallback_offset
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
fn find_tray() -> Option<RECT> {
    unsafe {
        let taskbar = FindWindowW(w!("Shell_TrayWnd"), None);
        if taskbar.0 == 0 {
            return None;
        }

        // 策略 1：直接子窗口
        let tray = FindWindowExW(taskbar, None, w!("TrayNotifyWnd"), None);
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
