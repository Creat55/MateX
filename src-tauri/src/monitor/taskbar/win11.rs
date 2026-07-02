// =====================================================================
//  Win11 任务栏策略
//  ---------------------------------------------------------------------
//  Win11 任务栏窗口层次（底部为例）：
//    Shell_TrayWnd
//      ├─ Windows.UI.Composition.DesktopWindowContentBridge  ← 背景层（≈屏宽）
//      ├─ TrayNotifyWnd                                      ← 系统托盘
//      └─ ...
//
//  ★ Win11 任务栏的特殊性（重要）：
//  Win11 22H2+ 上，应用图标不再是独立的 HWND 子窗口——它们由
//  Windows.UI.Composition 现代图层渲染，封装在一个覆盖整条任务栏的
//  "背景条" ContentBridge 里。FindWindowExW 枚举只能拿到这个背景条，
//  无法定位"图标区"的精确左右边界。
//
//  解决方案：用 UI Automation (UIA) 从任务栏中心点出发向上遍历父元素，
//  找到 Name 含 "任务栏"/"Taskbar" 的容器，取其 BoundingRectangle。
//  这是 Win11 上唯一可靠的图标区定位方法。
//
//  Start 按钮预留：
//  即便拿到图标区 rect，其左侧仍紧邻 Start 按钮（官方 API 拿不到 Start
//  的独立位置）。计算窗口 x 时额外减去 START_RESERVED_BASE（按 DPI 缩放）
//  把窗口推到 Start 按钮的左侧。
//  =====================================================================

use super::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;

/// Start 按钮预留宽度（100% DPI 下的逻辑像素）。
///
/// 56px ≈ Win11 Start 按钮在 100% DPI 下的宽度（48px 图标 + 内边距）。
/// 实际使用时需按系统 DPI 缩放，见 [start_reserved_offset]。
const START_RESERVED_BASE: i32 = 56;

/// 返回当前任务栏 DPI 缩放后的 Start 按钮预留宽度。
///
/// 公式：`START_RESERVED_BASE * dpi / 96`
///
/// - 100% DPI (96)  → 56px
/// - 125% DPI (120) → 70px
/// - 150% DPI (144) → 84px
/// - 200% DPI (192) → 112px
///
/// `GetDpiForWindow` 返回 0（失败）时回退到 96（100%）。
pub fn start_reserved_offset(taskbar_hwnd: HWND) -> i32 {
    unsafe {
        let dpi = GetDpiForWindow(taskbar_hwnd);
        let dpi = if dpi == 0 { 96u32 } else { dpi };
        // 整数运算：先乘后除，避免截断误差
        START_RESERVED_BASE * (dpi as i32) / 96
    }
}

/// 判断 Win11 任务栏图标是否居中。
///
/// 判定逻辑（基于"图标区中心点 vs 任务栏中心点"的距离）：
///   1) 用 UI Automation 找到图标区 rect（见 [find_icons_area]）
///   2) 算图标区中心点与任务栏中心点的距离
///   3) 距离 < 任务栏宽度的 1/16 → 居中；否则 → 左对齐
///
/// 找不到图标区时默认居中（Win11 默认值）。
pub fn is_centered(taskbar_hwnd: HWND, taskbar_rect: &RECT) -> bool {
    let taskbar_total_width = taskbar_rect.right - taskbar_rect.left;
    if taskbar_total_width <= 0 {
        return true;
    }

    let icons_rect = match find_icons_area(taskbar_hwnd) {
        Some(r) => r,
        None => return true, // 探测失败，默认居中
    };

    let icons_center = (icons_rect.left + icons_rect.right) / 2;
    let taskbar_center = (taskbar_rect.left + taskbar_rect.right) / 2;

    // 距离 < 任务栏宽度的 1/16 视为居中
    let threshold = taskbar_total_width / 16;
    (icons_center - taskbar_center).abs() < threshold
}

/// 找到"应用图标区"的屏幕坐标。
///
/// ★ 用 UI Automation (UIA) 实现，因为 Win11 上图标不再是独立 HWND。
///
/// 流程：
///   1) CoInitializeEx 初始化 COM（多线程并发）
///   2) 创建 CUIAutomation 实例
///   3) ElementFromPoint(任务栏中心) 拿到任务栏内容元素
///   4) 向上找父元素，直到遇到 Name 含 "任务栏"/"Taskbar" 的容器
///   5) 取其 BoundingRectangle 返回
///
/// ★ 关键：Win11 图标区容器是 `Pane` (50033) + Name="任务栏"，
///   不是旧版假设的 Toolbar/List。匹配时只看 Name，不限定 ctrl_type。
///
/// ★ 尺寸合理性检查：
///   校验宽度在屏宽 5%~95% 之间，拒绝全屏 rect（桌面根元素的误匹配）。
///
/// ★ 失败策略：
///   找不到匹配容器时返回 None，让调用方走默认居中路径，
///   不用错误的 rect 把窗口扔到屏幕外。
pub fn find_icons_area(taskbar_hwnd: HWND) -> Option<RECT> {
    unsafe {
        // ---- 1) 初始化 COM ----
        // 用 COINIT_MULTITHREADED：Tauri 后端线程通常已初始化为 MTA，
        // 这里再次调用会返回 RPC_E_CHANGED_MODE，忽略即可（已初始化为同模式）。
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        // ---- 2) 创建 CUIAutomation 实例 ----
        let uia: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;

        // ---- 3) 用任务栏中心点定位元素 ----
        // 任务栏中心点通常落在图标区上，ElementFromPoint 能直接拿到图标元素。
        let mut taskbar_rect = RECT::default();
        if GetWindowRect(taskbar_hwnd, &mut taskbar_rect).is_err() {
            return None;
        }
        let center_x = (taskbar_rect.left + taskbar_rect.right) / 2;
        let center_y = (taskbar_rect.top + taskbar_rect.bottom) / 2;
        let point = POINT { x: center_x, y: center_y };

        let element: IUIAutomationElement = uia.ElementFromPoint(point).ok()?;

        // ---- 4) 向上找父元素，直到遇到图标区容器 ----
        // Win11 图标区容器特征：Name 含"任务栏"/"Taskbar"（实测 ctrl_type=Pane 50033）
        // 从中心点元素向上最多爬 10 层，找到第一个匹配的。
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let mut current = element;
        for _ in 0..10 {
            // CurrentName 返回 BSTR，转 String 后判空更稳；失败时用空串
            let name = current
                .CurrentName()
                .map(|b| b.to_string())
                .unwrap_or_default();

            // 匹配条件：Name 含"任务栏"/"Taskbar"
            // ★ 不限定 ctrl_type：Win11 图标区容器是 Pane(50033)，不是 Toolbar/List
            let name_lower = name.to_lowercase();
            if name_lower.contains("任务栏") || name_lower.contains("taskbar") {
                if let Ok(rect) = current.CurrentBoundingRectangle() {
                    let result = RECT {
                        left: rect.left,
                        top: rect.top,
                        right: rect.right,
                        bottom: rect.bottom,
                    };
                    let width = result.right - result.left;
                    // 尺寸合理性：宽度应在屏宽 5%~95% 之间
                    // （拒绝全屏 rect，那是桌面根元素的误匹配）
                    if width > screen_w / 20 && width < screen_w * 95 / 100 {
                        return Some(result);
                    }
                }
            }

            // 向上爬一层
            // GetParentElement 返回 Result，Err 表示已到根
            let walker = uia.RawViewWalker().ok()?;
            match walker.GetParentElement(&current) {
                Ok(parent) => current = parent,
                Err(_) => break, // 到达根节点，无父元素
            }
        }

        // 没找到匹配的容器：返回 None，让调用方走默认居中路径
        None
    }
}
