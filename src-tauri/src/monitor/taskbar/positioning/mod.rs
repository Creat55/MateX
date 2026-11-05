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
//
//  可用区（AvailableZone）
//  ----------------------
//  窗口允许占据的水平区间，由任务栏实际控件边界推导，绝不压住图标/托盘/开始/搜索：
//    - 托盘侧空段 [icons_rect.right + gap, TrayNotifyWnd.left - gap]
//    - 图标左侧空段 [max(Start.right, Search.right) + gap, icons_rect.left - gap]
//  任一段探测失败或宽度不足 → 返回 None，由 geometry 走「上次成功值」降级。
//  ★ UIA 路径的 icons_rect.left 实际是 StartButton.right（语义错位），
//    因此判断宽度必须用 icons_rect.right，不能用 left。
//
//  依赖关系：PositionMode / TaskbarParams / DPI 缓存定义在 geometry.rs，
//  本模块只负责"探测 + 分发"逻辑。
// =====================================================================

mod win10;
mod win11;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::monitor::taskbar::geometry::PositionMode;

// invalidate_uia_cache 供 monitor 线程在任务栏位置/系统设置变化时调用
pub use win11::invalidate_uia_cache;

/// 首次启动自动检测定位模式。
///
/// 检测逻辑仅在配置缺失时运行一次：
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
//  可用区探测
// =====================================================================

/// 窗口允许占据的水平区间（任务栏坐标系）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvailableZone {
    pub left: i32,
    pub right: i32,
}

impl AvailableZone {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }
}

/// 按定位模式返回可用区。gap 已按 DPI 缩放（窗口与邻接控件的间距）。
///
/// - Tray：托盘侧空段，右界是 TrayNotifyWnd.left，不是任务栏右沿。
/// - Icons：图标左侧空段；该段不存在时（例如 Win11 居中，Start 紧贴图标）
///   回退到托盘侧空段。
pub fn available_zone(mode: PositionMode, taskbar_hwnd: HWND, gap: i32) -> Option<AvailableZone> {
    match mode {
        PositionMode::Icons => icons_left_zone(taskbar_hwnd, gap).or_else(|| tray_side_zone(taskbar_hwnd, gap)),
        PositionMode::Tray => tray_side_zone(taskbar_hwnd, gap),
    }
}

/// 托盘侧空段：[图标区右沿 + gap, 托盘左沿 - gap]。
fn tray_side_zone(taskbar_hwnd: HWND, gap: i32) -> Option<AvailableZone> {
    let tray = find_tray()?;
    let icons_rect = win11::find_icons_area(taskbar_hwnd).or_else(|| win10::find_icons_area(taskbar_hwnd))?;
    let left = icons_rect.right + gap;
    let right = tray.left - gap;
    if right > left {
        Some(AvailableZone { left, right })
    } else {
        None
    }
}

/// 图标左侧空段：[max(Start.right, Search.right) + gap, 图标区左沿 - gap]。
///
/// Win11 UIA 路径的 icons_rect.left 实际是 StartButton.right，
/// 该路径下本段天然为空 → 返回 None，由调用方回退托盘侧。
fn icons_left_zone(taskbar_hwnd: HWND, gap: i32) -> Option<AvailableZone> {
    let icons_rect = win11::find_icons_area(taskbar_hwnd).or_else(|| win10::find_icons_area(taskbar_hwnd))?;
    let buttons_right = find_taskbar_buttons_right(taskbar_hwnd)?;
    let left = buttons_right + gap;
    let right = icons_rect.left - gap;
    if right > left {
        Some(AvailableZone { left, right })
    } else {
        None
    }
}

/// 探测任务栏上「开始 / 搜索」按钮的最右边界（屏幕坐标）。
///
/// Win10 / 第三方任务栏是独立 HWND：class = "Start" / "Search"。
/// 找不到任何一个返回 None（调用方视为该空段不存在，避免盲目压按钮）。
fn find_taskbar_buttons_right(taskbar_hwnd: HWND) -> Option<i32> {
    let mut right = None;
    for class_name in ["Start", "Search"] {
        if let Some(hwnd) = find_child_recursive(taskbar_hwnd, class_name) {
            let mut rect = RECT::default();
            unsafe {
                if GetWindowRect(hwnd, &mut rect).is_ok() {
                    right = Some(right.map_or(rect.right, |r: i32| r.max(rect.right)));
                }
            }
        }
    }
    right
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
