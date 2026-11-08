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
//    - 图标左侧锚点：右沿 = 图标簇（含 Start/Search）左沿 - gap，窗口向左延伸到任务栏左沿
//  用户显式选择的锚点绝不静默切换到另一侧；选定侧真的没有空间时返回 0 宽区间，
//  由 geometry 隐藏窗口（不切侧、不贴屏幕最左），并输出 [anchor] 日志。
//  ★ UIA 路径拿到的 icons_rect.left 是「Start/Search 按钮带」的左沿，
//    因此本模块统一取 min(图标簇左沿, Start/Search 左沿) 作为右界。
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
use crate::monitor::trace;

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
/// - Icons：图标簇左侧锚点，右沿固定在图标簇（含 Start/Search）左沿 - gap。
///   返回 `None` 仅表示「探测失败」；探测成功但无空间时返回 0 宽区间，
///   保证不会静默切到托盘侧，也不会在任务栏 rect 不变时复用旧的错误区间。
pub fn available_zone(
    mode: PositionMode,
    taskbar_hwnd: HWND,
    taskbar_rect: &RECT,
    gap: i32,
) -> Option<AvailableZone> {
    match mode {
        PositionMode::Icons => icons_anchor_zone(taskbar_hwnd, taskbar_rect, gap),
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

/// 图标簇左侧锚点：右沿 = 图标簇（含 Start/Search）左沿 - gap，向左延伸到任务栏左沿。
///
/// 语义（用户显式选择 Icons 时）：
///   窗口右沿固定贴着图标簇左侧，向左扩展；塞不下时由排版层减少列数/分页，
///   不允许换成「托盘侧」。
///   Start/Search 即使紧贴图标簇，也要把右沿收窄到它们的左沿，保证不压按钮。
fn icons_anchor_zone(taskbar_hwnd: HWND, taskbar_rect: &RECT, gap: i32) -> Option<AvailableZone> {
    let (icons_rect, source) = win11::find_icons_area_with_source(taskbar_hwnd)
        .or_else(|| win10::find_icons_area(taskbar_hwnd).map(|r| (r, "HWND:win10")))?;

    // 右沿先贴图标簇左沿，再被 Start/Search 的按钮带左沿收窄。
    // UIA 路径的 left 已经是 Start/Search 按钮带左沿，无需再遍历任务栏子树：
    // Win11 原生任务栏没有 "Start"/"Search" 类名的 HWND，这一步会空跑两次整棵树。
    let mut right = icons_rect.left - gap;
    let mut guarded = String::new();
    if source.starts_with("HWND") {
        for class_name in ["Start", "Search"] {
            if let Some(hwnd) = find_child_recursive(taskbar_hwnd, class_name) {
                let mut rect = RECT::default();
                unsafe {
                    if GetWindowRect(hwnd, &mut rect).is_ok() && rect.left < icons_rect.left {
                        right = right.min(rect.left - gap);
                        if !guarded.is_empty() {
                            guarded.push(' ');
                        }
                        guarded.push_str(&format!("{}=[{},{}]", class_name, rect.left, rect.right));
                    }
                }
            }
        }
    }

    // 左沿取任务栏左沿：向左延伸但不越出任务栏。
    let left = taskbar_rect.left;
    let right = right.max(left); // 无空间时退化为 0 宽区间（上层隐藏），绝不贴屏幕最左

    let debug = anchor_debug_enabled();
    let tracing = trace::enabled();
    if debug || tracing {
        let tray_zone = tray_side_zone(taskbar_hwnd, gap);
        let tray_left = find_tray().map(|r| r.left).unwrap_or(0);
        let monitor_rect = monitor_rect_of(taskbar_hwnd);
        if debug {
            eprintln!(
                "[anchor] mode=Icons source={} taskbar=({},{})-({},{}) monitor=({},{})-({},{}) icons=[{},{}] {} tray.left={} icons_zone=[{},{}] w={} tray_zone={:?} w={}",
                source,
                taskbar_rect.left, taskbar_rect.top, taskbar_rect.right, taskbar_rect.bottom,
                monitor_rect.left, monitor_rect.top, monitor_rect.right, monitor_rect.bottom,
                icons_rect.left, icons_rect.right, guarded, tray_left,
                left, right, (right - left).max(0),
                tray_zone, tray_zone.map(|z| z.width()).unwrap_or(0),
            );
            if right <= left {
                eprintln!(
                    "[anchor] no space: icons_left={} start_search={} tray={} (mode=Icons 不切换侧)",
                    icons_rect.left, guarded, tray_left
                );
            }
        }
        if tracing {
            // 跟踪日志：记录探测来源 + 任务栏/显示器/控件 rect + 两个候选区间与各自宽度。
            // key 含关键 rect，仅在几何真正变化时写入（限流）。
            trace::log_change(
                "probe",
                &format!("icons_zone=[{},{}] tray_zone={:?}", left, right, tray_zone),
                &format!(
                    "mode=Icons source={} taskbar={} monitor={} icons={} guards=[{}] tray.left={} icons_zone=[{},{}] icons_avail={} tray_zone={} tray_avail={}",
                    source,
                    trace::rect_str(taskbar_rect),
                    trace::rect_str(&monitor_rect),
                    trace::rect_str(&icons_rect),
                    guarded,
                    tray_left,
                    left,
                    right,
                    (right - left).max(0),
                    tray_zone
                        .map(|z| format!("[{},{}]", z.left, z.right))
                        .unwrap_or_else(|| "<none>".to_string()),
                    tray_zone.map(|z| z.width()).unwrap_or(0)
                ),
            );
        }
    }

    Some(AvailableZone { left, right })
}

/// [anchor] 受控调试日志开关：debug 构建默认开启；release 需显式设置
/// `MATEINFINITY_ANCHOR_DEBUG=1`（旧名 `MATEX_ANCHOR_DEBUG` 仍兼容），
/// 默认不输出，避免污染正式运行日志。
/// 结果只取一次：该函数在每次 reposition 里都被调用，不应重复扫描环境块。
pub fn anchor_debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        cfg!(debug_assertions)
            || std::env::var_os("MATEINFINITY_ANCHOR_DEBUG").is_some()
            || std::env::var_os("MATEX_ANCHOR_DEBUG").is_some()
    })
}

/// 任务栏所在显示器的 rcMonitor（仅调试日志用）。
fn monitor_rect_of(hwnd: HWND) -> RECT {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    unsafe {
        let mut info = MONITORINFO::default();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info).as_bool() {
            info.rcMonitor
        } else {
            RECT::default()
        }
    }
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
