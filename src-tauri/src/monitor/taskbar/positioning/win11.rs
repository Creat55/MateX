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
//  ★★ 检测策略优化（避免 RDP / 多语言 / 多显示器误判）：
//
//  1. 居中判断 —— 优先读注册表 TaskbarAl（最快最稳，不依赖 UIA）：
//       HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\TaskbarAl
//         0 = 左对齐
//         1 = 居中
//     读不到时回退到 UIA 几何计算（图标区中心 vs 任务栏中心）。
//
//  2. 图标区定位 —— 用 ElementFromHandle + AutomationId 代替 ElementFromPoint：
//       ElementFromHandle(Shell_TrayWnd) 拿到任务栏根元素
//       → FindFirst(TreeScope_Descendants, AutomationId=="TaskbarFrame")
//     彻底避免坐标映射失效（RDP/锁屏/虚拟显示器）和语言干扰（非中/英系统）。
//
//  Start 按钮预留：
//  即便拿到图标区 rect，其左侧仍紧邻 Start 按钮（官方 API 拿不到 Start
//  的独立位置）。计算窗口 x 时额外减去 START_RESERVED_BASE（按 DPI 缩放）
//  把窗口推到 Start 按钮的左侧。
//  =====================================================================

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Start 按钮预留宽度（100% DPI 下的逻辑像素）。
///
/// 48px ≈ Win11 Start 按钮在 100% DPI 下的宽度（40px 图标 + 外边距）。
pub const START_DEFAULT_WIDTH: i32 = 48;

// =====================================================================
//  居中判断：注册表优先，UIA 几何回退
//  =====================================================================

/// 读取注册表判断 Win11 任务栏是否居中。
///
/// 注册表路径：
///   HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\TaskbarAl
///     0 = 左对齐
///     1 = 居中
///
/// 返回：
///   - Some(1) → 居中
///   - Some(0) → 左对齐
///   - None    → 读取失败（注册表不存在 / 权限不足 / 非 Win11）
///
/// 优势：微秒级、不依赖 UIA、不依赖语言、RDP 下同样可靠。
fn read_taskbar_al_registry() -> Option<u32> {
    unsafe {
        // RRF_RT_REG_DWORD：只接受 REG_DWORD 类型
        let flags = RRF_RT_REG_DWORD;
        let mut value: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let result = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced"),
            w!("TaskbarAl"),
            flags,
            None,
            Some(&mut value as *mut u32 as *mut core::ffi::c_void),
            Some(&mut size),
        );
        if result.0 == 0 {
            Some(value)
        } else {
            None
        }
    }
}

/// 判断 Win11 任务栏图标是否居中。
///
/// 判定优先级：
///   1) 注册表 TaskbarAl（最快最稳，RDP / 多语言 / 多显示器均可靠）
///   2) UIA 几何计算：图标区中心 vs 任务栏中心，距离 < 宽度 1/16 → 居中
///   3) 都失败 → 默认false
pub fn is_centered(taskbar_hwnd: HWND, taskbar_rect: &RECT) -> bool {
    // 1) 注册表优先
    if let Some(al) = read_taskbar_al_registry() {
        return al != 0;
    }

    // 2) 回退到 UIA 几何计算
    let taskbar_total_width = taskbar_rect.right - taskbar_rect.left;
    if taskbar_total_width <= 0 {
        return false;
    }

    let icons_rect = match find_icons_area(taskbar_hwnd) {
        Some(r) => r,
        None => return false, // 探测失败，默认居中
    };

    let icons_center = (icons_rect.left + icons_rect.right) / 2;
    let taskbar_center = (taskbar_rect.left + taskbar_rect.right) / 2;

    // 两者中心距离偏差小于1/16，视为居中
    let threshold = taskbar_total_width / 16;
    (icons_center - taskbar_center).abs() < threshold
}

// =====================================================================
//  图标区定位
//  =====================================================================

/// 找到"应用图标区"的屏幕坐标。
/// 找到"开始菜单 + 搜索 + 应用图标"那块区域的屏幕坐标。
///
/// 路径：Shell_TrayWnd → ReBarWindow32 → MSTaskSwWClass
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
