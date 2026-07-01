// =====================================================================
//  taskbar.rs
//  ---------------------------------------------------------------------
//  把"角色窗口"伪装成任务栏的一部分。
//
//  设计要点（重要！请先读）：
//  ---------------------------------------------------------------
//  1) 独立 WS_POPUP 窗口 —— 不再以 WS_CHILD 方式挂到 Shell_TrayWnd 下。
//     原因：
//       - Explorer 重启会销毁并重建 Shell_TrayWnd，子窗口随之消失；
//       - 把窗口"塞进"任务栏内部容易产生残影、Z 序错乱；
//       - 跨 Windows 10/11 版本兼容性差。
//     独立窗口没有上述问题，只需要在每次定时器触发时重新"对准"任务栏。
//
//  2) 任务栏定位 —— 通过 GetWindowRect(Shell_TrayWnd) 取得任务栏屏幕坐标，
//     然后把自己的窗口"贴"在任务栏上方/下方/左/右：
//       - ABE_BOTTOM（任务栏在屏幕底）：y = taskbar.top + 偏移
//       - ABE_TOP：y = taskbar.bottom - h - 偏移
//       - ABE_LEFT/ABE_RIGHT 类似
//     横向位置 x 由 horizontal_x() 决定：根据任务栏布局（居中 / 靠左）
//     选择"放在托盘左边"或"放在居中图标左边"。
//
//  3) Fallback 定位 —— 如果任务栏（Shell_TrayWnd）暂时不存在（Explorer
//     正在重启中），改用 GetSystemMetrics 取得屏幕尺寸，把窗口放到屏幕
//     右下角，避免窗口"丢"。
//
//  4) Explorer 重启恢复 —— 由 main.rs 中的 WM_REPOSITION_TIMER（500ms）
//     周期触发 reposition_window()：它会先尝试 find_taskbar_and_rect()，
//     失败则用 fallback；恢复后下一次 tick 又能正常贴回任务栏。
// =====================================================================

use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Shell::*; // APPBARDATA / SHAppBarMessage
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::monitor;
// ---------------------------------------------------------------------
//  AppBar Edge 常量
//  --------------------------------------------------------------------
//  Windows 内部用这 4 个值表示任务栏所在屏幕边。我们和 SHAppBarMessage
//  返回的 uEdge 字段比对。
// ---------------------------------------------------------------------
const ABE_LEFT: u32 = 0;
const ABE_TOP: u32 = 1;
const ABE_RIGHT: u32 = 2;
const ABE_BOTTOM: u32 = 3;

// ---------------------------------------------------------------------
//  窗口几何默认值
//  --------------------------------------------------------------------
//  这些值会被 user_config 中的 WindowConfig 覆盖；这里只是"配置缺失时"
//  的兜底值，确保 TaskbarParams 总能拿到一组数。
// ---------------------------------------------------------------------
const DEFAULT_WINDOW_WIDTH: i32 = 400; // 窗口默认宽度
const DEFAULT_WINDOW_HEIGHT_OFFSET: i32 = 0; // 任务栏上方往下减多少（用于"嵌入"效果）
const DEFAULT_WINDOW_Y_OFFSET: i32 = 0; // 任务栏顶部到窗口顶部的距离
const DEFAULT_TRAY_GAP: i32 = 20; // 窗口与托盘图标之间的间距
const DEFAULT_TRAY_FALLBACK_OFFSET: i32 = 200; // 找不到托盘时距屏幕右边的偏移

/// Fallback 用的任务栏高度（任务栏暂时不可见时假设 48px）。
const FALLBACK_TASKBAR_HEIGHT: i32 = 48;

// ---------------------------------------------------------------------
//  TaskbarParams：可被 main.rs 注入的一次性配置。
//  通过 OnceLock 实现"写一次、读无数次"的全局参数。
// ---------------------------------------------------------------------
pub struct TaskbarParams {
    pub window_width: i32,
    pub window_height_offset: i32,
    pub window_y_offset: i32,
    pub tray_gap: i32,
    pub tray_fallback_offset: i32,
}

static PARAMS: OnceLock<TaskbarParams> = OnceLock::new();

/// 缓存上一次成功定位时算出的目标窗口 rect（屏幕坐标）。
/// reposition_window 每次调用先算新 rect，与缓存比对：相同就跳过 SetWindowPos，
/// 避免 500ms 一次的无意义重定位带来的重绘抖动。
/// OnceLock<Mutex<...>> 而非 static Mutex::new：规避某些 rustc 版本在 static
/// 上下文对 Mutex::new 的 ICE 问题。
static LAST_RECT: OnceLock<Mutex<Option<RECT>>> = OnceLock::new();

fn last_rect() -> &'static Mutex<Option<RECT>> {
    LAST_RECT.get_or_init(|| Mutex::new(None))
}

/// 由 main.rs 在启动早期调用一次。重复调用会失败但无害。
pub fn set_params(params: TaskbarParams) {
    let _ = PARAMS.set(params);
}

/// 取参数：如果尚未 set，返回编译期常量兜底。
fn params() -> &'static TaskbarParams {
    static FALLBACK: TaskbarParams = TaskbarParams {
        window_width: DEFAULT_WINDOW_WIDTH,
        window_height_offset: DEFAULT_WINDOW_HEIGHT_OFFSET,
        window_y_offset: DEFAULT_WINDOW_Y_OFFSET,
        tray_gap: DEFAULT_TRAY_GAP,
        tray_fallback_offset: DEFAULT_TRAY_FALLBACK_OFFSET,
    };
    PARAMS.get().unwrap_or(&FALLBACK)
}

// =====================================================================
//  窗口类注册
// =====================================================================

/// 注册一个名为 "TaskbarMonitorClass" 的窗口类。
/// 返回值是 atom（u16），注册失败时为 0，可忽略（CreateWindowExW 会返 null）。
pub unsafe fn create_window_class(hinstance: HINSTANCE) -> u16 {
    let wc = WNDCLASSW {
        // CS_HREDRAW | CS_VREDRAW：窗口尺寸变化时强制重绘
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(monitor::window_proc), // 消息回调，定义在 main.rs
        hInstance: hinstance,
        lpszClassName: windows::core::w!("TaskbarMonitorClass"),
        hbrBackground: HBRUSH::default(), // 不用系统背景刷（WM_ERASEBKGND 已返回 1）
        ..Default::default()
    };
    RegisterClassW(&wc) as u16
}

// =====================================================================
//  任务栏定位相关辅助函数
// =====================================================================

/// 尝试找到 Shell_TrayWnd 窗口及其屏幕坐标。
///
/// 返回 None 表示任务栏当前不可用（Explorer 重启中、用户用了第三方任务栏等）。
/// 返回 Some((hwnd, rect)) 时，rect 是 GetWindowRect 取得的屏幕坐标。
/// rect.left 通常是 0
/// rect.right 通常是屏幕宽度（比如 1920）
/// rect.top 通常是屏幕高度减去任务栏高度（比如 1080 - 48 = 1032）
/// rect.bottom 通常是屏幕高度（比如 1080）
fn find_taskbar_and_rect() -> Option<(HWND, RECT)> {
    unsafe {
        let hwnd = FindWindowW(windows::core::w!("Shell_TrayWnd"), None);
        if hwnd.0 == 0 {
            return None;
        }
        let mut rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rect);
        Some((hwnd, rect))
    }
}

/// Fallback 定位：屏幕右下角，假设任务栏在底部、48px 高。
///
/// 公式：
///   x = screen_w - window_w - tray_fallback_offset
///   y = screen_h - (FALLBACK_TASKBAR_HEIGHT - height_offset) - y_offset
///   w = window_width
///   h = FALLBACK_TASKBAR_HEIGHT - height_offset
fn get_fallback_position() -> (i32, i32, i32, i32) {
    let p = params();
    unsafe {
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let th = FALLBACK_TASKBAR_HEIGHT;
        let w = p.window_width;
        let h = th - p.window_height_offset;
        let x = screen_w - w - p.tray_fallback_offset;
        let y = screen_h - h - p.window_y_offset;
        (x, y, w, h)
    }
}

// =====================================================================
//  创建窗口
// =====================================================================

/// 创建任务栏悬浮窗口。
///
/// 工作流程：
///   1) 尝试 find_taskbar_and_rect()；
///   2) 成功则按"任务栏在屏幕哪条边"计算窗口位置；
///   3) 失败则用 fallback（屏幕右下角）；
///   4) CreateWindowExW 创建独立 WS_POPUP 窗口。
///
/// 注意：这里**永远不返回 Err**（除非 CreateWindowExW 本身失败），
/// 即便任务栏不可用，窗口也会用 fallback 位置创建。
pub unsafe fn create_taskbar_window(hinstance: HINSTANCE) -> Result<HWND, windows::core::Error> {
    let p = params();

    // 优先用任务栏真实位置；找不到则 fallback
    let (x, y, window_width, window_height) = if let Some((taskbar_hwnd, taskbar_rect)) = find_taskbar_and_rect() {
        let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
        let edge = get_taskbar_edge(taskbar_hwnd);
        let window_width = p.window_width;
        let window_height = taskbar_height - p.window_height_offset;
        let (x, y) = compute_position(taskbar_hwnd, &taskbar_rect, edge, window_width, window_height);
        (x, y, window_width, window_height)
    } else {
        get_fallback_position()
    };

    // ---- CreateWindowExW 参数解释 ----
    // 扩展样式：
    //   WS_EX_TOOLWINDOW  → 不在任务栏和 Alt+Tab 切换条里出现
    //   WS_EX_NOACTIVATE  → 显示时不会抢焦点
    //   WS_EX_TOPMOST    → 永远在最上层
    //
    // 窗口样式：
    //   WS_POPUP         → 独立窗口（无父窗口、无标题栏）
    //   WS_VISIBLE       → 立即可见
    //
    // 父窗口：HWND::default() 表示"无父窗口"，这是"独立窗口"的关键
    // 菜单：HMENU::default() 表示"无菜单"
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_LAYERED,
        windows::core::w!("TaskbarMonitorClass"),
        windows::core::w!("MonitorPanel"),
        WS_POPUP | WS_VISIBLE,
        x,
        y,
        window_width,
        window_height,
        HWND::default(),
        HMENU::default(),
        hinstance,
        None,
    );

    if hwnd.0 == 0 {
        return Err(windows::core::Error::from_win32());
    }

    // 设置透明色键：窗口上 RGB(0,0,0) 的像素变为透明
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0x00000000), 0, LWA_COLORKEY);
    }

    Ok(hwnd)
}

// =====================================================================
//  位置计算
// =====================================================================

/// 根据任务栏所在屏幕边（edge）计算窗口坐标。
///
/// ABE_BOTTOM：贴在任务栏**上方**（注意：Windows 任务栏在屏幕底部时，
///   "任务栏上方"是用户视觉上的任务栏位置；rect.top 是任务栏的屏幕 y 坐标）
/// ABE_TOP：贴在任务栏**下方**
/// ABE_LEFT/ABE_RIGHT：任务栏在屏幕侧边
fn compute_position(_taskbar_hwnd: HWND, taskbar_rect: &RECT, edge: u32, window_width: i32, window_height: i32) -> (i32, i32) {
    let p = params();
    match edge {
        ABE_BOTTOM => {
            // 任务栏在屏幕底部：把窗口 y 设为 taskbar.top + 小偏移（视觉上落在任务栏里）
            let y = taskbar_rect.top + p.window_y_offset;
            (horizontal_x(_taskbar_hwnd, taskbar_rect, window_width), y)
        }
        ABE_TOP => {
            // 任务栏在屏幕顶部：把窗口 y 设为 taskbar.bottom - h - 偏移
            let y = taskbar_rect.bottom - window_height - p.window_y_offset;
            (horizontal_x(_taskbar_hwnd, taskbar_rect, window_width), y)
        }
        ABE_LEFT => {
            // 任务栏在屏幕左侧：窗口放在任务栏右边
            let x = taskbar_rect.right + p.tray_gap;
            let y = taskbar_rect.top + p.window_y_offset;
            (x, y)
        }
        ABE_RIGHT => {
            // 任务栏在屏幕右侧：窗口放在任务栏左边
            let x = taskbar_rect.left - window_width - p.tray_gap;
            let y = taskbar_rect.top + p.window_y_offset;
            (x, y)
        }
        _ => (
            // 未知 edge：尽量"假装"在任务栏右下
            taskbar_rect.right - window_width - p.tray_fallback_offset,
            taskbar_rect.top + p.window_y_offset,
        ),
    }
}

/// 横向 x 的"智能"选择：
///   - 如果任务栏布局是 Win11 居中模式 → 放在居中图标区域左边
///   - 否则（Win10 / Win11 左对齐）→ 放在托盘左边
///
/// 安全阀：如果居中模式计算结果为负坐标（误判导致），自动回退到 near_tray。
fn horizontal_x(taskbar_hwnd: HWND, taskbar_rect: &RECT, window_width: i32) -> i32 {
    let p = params();
    if is_layout_centered(taskbar_hwnd) {
        if let Some(icons) = find_task_icons(taskbar_hwnd) {
            let x = icons.left - window_width - p.tray_gap;
            // 安全阀：若 x 落在屏幕外（Win10 误判居中），回退到 tray 路径
            if x >= 0 {
                return x;
            }
        }
    }
    near_tray_x(taskbar_rect, window_width)
}

/// 贴近系统托盘（任务栏右下角时钟、网络、音量等所在的 TrayNotifyWnd）。
/// 找不到时退化到"任务栏右端 - 一个固定偏移"。
fn near_tray_x(taskbar_rect: &RECT, window_width: i32) -> i32 {
    let p = params();
    if let Some(tray) = find_notification_area() {
        let x = tray.left - window_width - p.tray_gap;
        if x >= 0 {
            return x;
        }
    }
    let x = taskbar_rect.right - window_width - p.tray_fallback_offset;
    x.max(0)
}

/// 通过 SHAppBarMessage 询问系统"任务栏在屏幕哪条边"。
/// 返回 ABE_LEFT/TOP/RIGHT/BOTTOM。
fn get_taskbar_edge(taskbar_hwnd: HWND) -> u32 {
    unsafe {
        let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: taskbar_hwnd, ..Default::default() };
        SHAppBarMessage(ABM_GETTASKBARPOS, &mut abd) as u32
    }
}

/// 判断 Win11 居中模式：
///   1) 找到 ReBarWindow32 → MSTaskSwWClass
///   2) MSTaskSwWClass 中心点与任务栏中心点距离 < 任务栏宽度的 1/5（比 1/4 更严）
///   3) 额外：MSTaskSwWClass.left 必须 > 任务栏宽度的 1/8（排除 Win10 左对齐误判）
fn is_layout_centered(taskbar_hwnd: HWND) -> bool {
    unsafe {
        let rebar = FindWindowExW(taskbar_hwnd, None, windows::core::w!("ReBarWindow32"), None);
        if rebar.0 == 0 {
            return false;
        }

        let task_sw = FindWindowExW(rebar, None, windows::core::w!("MSTaskSwWClass"), None);
        if task_sw.0 == 0 {
            return false;
        }

        let mut taskbar_rect = RECT::default();
        let _ = GetWindowRect(taskbar_hwnd, &mut taskbar_rect);
        let taskbar_width = taskbar_rect.right - taskbar_rect.left;
        if taskbar_width <= 0 {
            return false;
        }

        let mut icons_rect = RECT::default();
        let _ = GetWindowRect(task_sw, &mut icons_rect);

        // 关键：Win10 左对齐时 MSTaskSwWClass 紧贴任务栏左边。
        // 如果它的 left < 任务栏宽度的 1/8，判定为非居中。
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
fn find_task_icons(taskbar_hwnd: HWND) -> Option<RECT> {
    unsafe {
        // 尝试 Win11 的现代化组件
        let win11_icons = FindWindowExW(taskbar_hwnd, None, windows::core::w!("Windows.UI.Composition.DesktopWindowContentBridge"), None);
        if win11_icons.0 != 0 {
            let mut rect = RECT::default();
            let _ = GetWindowRect(win11_icons, &mut rect);
            return Some(rect);
        }

        // 回退到 Win10 的传统组件
        let rebar = FindWindowExW(taskbar_hwnd, None, windows::core::w!("ReBarWindow32"), None);
        if rebar.0 != 0 {
            let task_sw = FindWindowExW(rebar, None, windows::core::w!("MSTaskSwWClass"), None);
            if task_sw.0 != 0 {
                let mut rect = RECT::default();
                let _ = GetWindowRect(task_sw, &mut rect);
                return Some(rect);
            }
        }

        None
    }
}

/// 找到系统托盘（TrayNotifyWnd）的屏幕坐标。
///
/// 三级回退策略（从快到慢）：
///   1) TrayNotifyWnd 作为 Shell_TrayWnd 的直接子窗口
///   2) 递归搜索所有后代
///   3) 找 TrayClockWClass 取其父窗口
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
        let mut buf = [0u16; 64];
        // 第一个子窗口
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
            // 下一个兄弟窗口
            child = FindWindowExW(parent, child, None, None);
        }
        None
    }
}

/// 递归搜索 class_name，找到后返回其父窗口。
fn find_child_class_and_get_parent(parent: HWND, class_name: &str) -> Option<HWND> {
    unsafe {
        let mut buf = [0u16; 64];
        let mut child = FindWindowExW(parent, None, None, None);
        while child.0 != 0 {
            let len = GetClassNameW(child, &mut buf);
            let name = String::from_utf16_lossy(&buf[..len as usize]);
            if name == class_name {
                return Some(GetParent(child));
            }
            if let Some(found) = find_child_class_and_get_parent(child, class_name) {
                return Some(found);
            }
            child = FindWindowExW(parent, child, None, None);
        }
        None
    }
}

// =====================================================================
//  重新定位（定时器周期调用，处理 Explorer 重启 / 分辨率变化）
// =====================================================================

/// 由 main.rs 中 WM_REPOSITION_TIMER 周期调用（500ms）。
///
/// 每次调用都执行一次完整的"定位"计算，但**只有当目标 rect 变化时**
/// 才真正调 SetWindowPos——避免每 500ms 无意义的重绘和 Z 序抖动。
///
/// 返回 true 表示定位成功，false 表示在当前状态下无法定位（任务栏不可见等）。
pub unsafe fn reposition_window(hwnd: HWND) -> bool {
    let p = params();

    let (x, y, window_width, window_height) = if let Some((taskbar_hwnd, taskbar_rect)) = find_taskbar_and_rect() {
        let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
        let edge = get_taskbar_edge(taskbar_hwnd);
        let window_width = p.window_width;
        let window_height = taskbar_height - p.window_height_offset;
        let (x, y) = compute_position(taskbar_hwnd, &taskbar_rect, edge, window_width, window_height);
        (x, y, window_width, window_height)
    } else {
        get_fallback_position()
    };

    // 算出本次的目标 rect，与上次缓存比对
    let new_rect = RECT { left: x, top: y, right: x + window_width, bottom: y + window_height };
    let need_update = {
        let mut guard = match last_rect().lock() {
            Ok(g) => g,
            // 锁中毒不致命，保守起见执行一次更新
            Err(_) => return false,
        };
        let changed = match *guard {
            Some(old) => {
                old.left != new_rect.left || old.top != new_rect.top || old.right != new_rect.right || old.bottom != new_rect.bottom
            }
            None => true, // 首次定位
        };
        if changed {
            *guard = Some(new_rect);
        }
        changed
    };

    if !need_update {
        // 位置没变，但仍要保证 Z 序在 TOPMOST（防止被其他 topmost 窗口压下去）
        // 用 SWP_NOMOVE | SWP_NOSIZE 只提 Z 序，不触发移动/尺寸重绘
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
        return true;
    }

    // 位置变了：先 BringWindowToTop，再 SetWindowPos 应用新位置。
    // 双重 SetWindowPos 是 Win32 已知技巧：第一次把窗口提到 HWND_TOPMOST，
    // 第二次把位置和尺寸应用到新 Z 序层。
    let _ = BringWindowToTop(hwnd);
    let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, window_width, window_height, SWP_NOACTIVATE);
    let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, window_width, window_height, SWP_NOACTIVATE);

    true
}
