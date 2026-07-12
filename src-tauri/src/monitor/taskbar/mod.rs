// =====================================================================
//  taskbar/mod.rs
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
//     独立窗口没有上述问题，只需要在每次定时器触发时重新"对齐"任务栏。
//
//  2) Win10 / Win11 双策略 —— 两套系统任务栏的窗口层次差异巨大：
//       Win10: Shell_TrayWnd → ReBarWindow32 → MSTaskSwWClass（经典任务栏）
//       Win11: Shell_TrayWnd → Windows.UI.Composition.DesktopWindowContentBridge（现代任务栏）
//     旧版代码把两套查找/居中判定混在一起，在 Win10 上会误用 Win11 组件
//     （DesktopWindowContentBridge 在 Win10 也存在，但仅用于搜索框，并非图标区），
//     在 Win11 上则因找不到 ReBarWindow32 而永远判为"非居中"。
//     本文件把两套逻辑分别放在 win10 / win11 子模块中，由 is_win11_taskbar()
//     检测后统一分发，互不干扰。
//
//  3) 任务栏定位 —— 通过 GetWindowRect(Shell_TrayWnd) 取得任务栏屏幕坐标，
//     然后把自己的窗口"贴"在任务栏上方/下方/左/右：
//       - ABE_BOTTOM（任务栏在屏幕底）：y = taskbar.top + 偏移
//       - ABE_TOP：y = taskbar.bottom - h - 偏移
//       - ABE_LEFT/ABE_RIGHT 类似
//     横向位置 x 由 horizontal_x() 决定，再分发给对应子模块的居中/托盘策略。
//
//  4) Fallback 定位 —— 如果任务栏（Shell_TrayWnd）暂时不存在（Explorer
//     正在重启中），改用 GetSystemMetrics 取得屏幕尺寸，把窗口放到屏幕
//     右下角，避免窗口"丢"。
//
//  5) Explorer 重启恢复 —— 由 main.rs 中的 WM_REPOSITION_TIMER（500ms）
//     周期触发 reposition_window()：它会先尝试 find_taskbar_and_rect()，
//     失败则用 fallback；恢复后下一次 tick 又能正常贴回任务栏。
// =====================================================================

pub mod engine;
mod win10;
mod win11;

use std::sync::{Mutex, RwLock};

use win10::near_tray_x;
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Shell::*; // APPBARDATA / SHAppBarMessage
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::monitor;
use crate::monitor::taskbar::win11::START_DEFAULT_WIDTH;

// ---------------------------------------------------------------------
//  AppBar Edge 常量
//  ---------------------------------------------------------------------
//  Windows 内部用这 4 个值表示任务栏所在屏幕边。我们和 SHAppBarMessage
//  返回的 uEdge 字段比对。
// ---------------------------------------------------------------------
const ABE_LEFT: u32 = 0;
const ABE_TOP: u32 = 1;
const ABE_RIGHT: u32 = 2;
const ABE_BOTTOM: u32 = 3;

// ---------------------------------------------------------------------
//  窗口几何默认值
//  ---------------------------------------------------------------------
//  这些值会被 user_config 中的 WindowConfig 覆盖；这里只是"配置缺失时"
//  的兜底值，确保 TaskbarParams 总能拿到一组数。
// ---------------------------------------------------------------------
const DEFAULT_WINDOW_HEIGHT_OFFSET: i32 = 0; // 任务栏上方往下减多少（用于"嵌入"效果）
const DEFAULT_WINDOW_X_OFFSET: i32 = 0; // 任务栏横向位移
const DEFAULT_WINDOW_Y_OFFSET: i32 = 0; // 任务栏顶部到窗口顶部的距离
const DEFAULT_TRAY_GAP: i32 = 0; // 窗口与托盘图标之间的间距
const DEFAULT_TRAY_FALLBACK_OFFSET: i32 = 200; // 找不到托盘时距屏幕右边的偏移

/// Fallback 用的任务栏高度（任务栏暂时不可见时假设 48px）。
const FALLBACK_TASKBAR_HEIGHT: i32 = 48;

/// Fallback 用的窗口宽度（metric_count=0 时用）。
const FALLBACK_WINDOW_WIDTH: i32 = 600;

// ---------------------------------------------------------------------
//  PositionMode：任务栏定位模式
//  ---------------------------------------------------------------------
//  用户可通过前端配置选择窗口在任务栏中的水平定位基准：
//    Icons → 图标区左侧（推荐 Win11 居中方案）
//    Tray  → 托盘区左侧（推荐老版本 Windows 7/8/10）
//
//  首次启动时由 detect_initial_position_mode() 自动判断并写入配置，
//  之后用户可手动修改。
// ---------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PositionMode {
    Icons,
    Tray,
}

impl PositionMode {
    /// 从配置字符串解析。非法值回退到 Tray（更安全的保守选择）。
    pub fn from_str(s: &str) -> Self {
        match s {
            "icons" => PositionMode::Icons,
            _ => PositionMode::Tray,
        }
    }
}

/// 首次启动自动检测定位模式。
///
/// 检测逻辑（与运行时 horizontal_x 无关，仅在配置缺失时运行一次）：
///   1. 找到 Shell_TrayWnd
///   2. 居中 → Icons，左对齐 → Tray
///   3. 任何探测失败 → Tray（保守回退）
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

    if win11::is_centered(taskbar_hwnd, &taskbar_rect) {
        PositionMode::Icons
    } else {
        PositionMode::Tray
    }
}

// ---------------------------------------------------------------------
//  TaskbarParams：可被 monitor/mod.rs 注入的配置。
//  通过 RwLock 持有，支持运行时由前端 set_display_state 触发更新。
//
//  窗口宽度不再静态配置：按 metric 数量 + DisplayState 的单元格尺寸 + DPI 动态计算
//  （见 compute_taskbar_total_window_width）。这里只持有算宽度所需的几个 DisplayState 字段。
// ---------------------------------------------------------------------
#[derive(Clone)]
pub struct TaskbarParams {
    pub window_height_offset: i32,
    /// 横向偏移（叠加到最终 x，正值右移）
    pub window_x_offset: i32,
    /// 纵向偏移（叠加到最终 y，正值下移）
    pub window_y_offset: i32,
    pub tray_gap: i32,
    pub tray_fallback_offset: i32,
    /// 单元格总宽（= label_width + label_gap + value_width）
    pub cell_width: i32,
    /// 单元格水平间距
    pub cell_gap_x: i32,
    /// 窗口左右内边距（左右对称）
    pub padding: i32,
    /// 任务栏定位模式（icons/tray）
    pub position_mode: PositionMode,
}

/// 全局 TaskbarParams：用 RwLock 持有，支持运行时由前端 set_display_state 触发更新。
/// 读多写少（每次 reposition 读、前端改设置才写），用 RwLock 比 Mutex 更合适。
/// 初始化为编译期 FALLBACK 值，set_params 会覆盖。
static PARAMS: RwLock<TaskbarParams> = RwLock::new(TaskbarParams {
    window_height_offset: DEFAULT_WINDOW_HEIGHT_OFFSET,
    window_x_offset: DEFAULT_WINDOW_X_OFFSET,
    window_y_offset: DEFAULT_WINDOW_Y_OFFSET,
    tray_gap: DEFAULT_TRAY_GAP,
    tray_fallback_offset: DEFAULT_TRAY_FALLBACK_OFFSET,
    cell_width: 96,
    cell_gap_x: 4,
    padding: 2,
    position_mode: PositionMode::Tray,
});

/// 缓存上一次成功定位时算出的目标窗口 rect（屏幕坐标）。
/// reposition_window 每次调用先算新 rect，与缓存比对：相同就跳过 SetWindowPos，
/// 避免 500ms 一次的无意义重定位带来的重绘抖动。
static LAST_RECT: Mutex<Option<RECT>> = Mutex::new(None);

/// 由 monitor/mod.rs 注入参数。可重复调用（前端改 DisplayState 后会再次调用以更新）。
pub fn set_params(params: TaskbarParams) {
    *PARAMS.write().unwrap() = params;
}

/// 取当前参数的克隆（供 lib.rs 的 set_display_state 命令读取旧值后做局部更新）。
pub fn current_params() -> TaskbarParams {
    PARAMS.read().unwrap().clone()
}

/// 清空 LAST_RECT 缓存，强制下一次 reposition_window 重新调 SetWindowPos。
/// 前端改 DisplayState 后调用，确保位置/尺寸立即生效。
pub fn invalidate_last_rect() {
    let mut guard = LAST_RECT.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

/// 取参数读锁。调用方拿到守卫后通过 `p.field` 解引用访问。
fn params() -> std::sync::RwLockReadGuard<'static, TaskbarParams> {
    PARAMS.read().unwrap()
}

// ---------------------------------------------------------------------
//  DPI 缩放缓存
//  ---------------------------------------------------------------------
//  DPI 在系统运行期间基本不变（除非用户改显示缩放），没必要每次定位都
//  重复调 GetDpiForWindow。由 reposition_window / create_taskbar_window
//  在每次轮询入口处更新一次，本轮所有函数直接读缓存即可。
//
//  初始值 1.0（100%），首次 reposition 后会被实际 DPI 覆盖。
// ---------------------------------------------------------------------
static DPI_SCALE: RwLock<f64> = RwLock::new(1.0);

/// 读取缓存的 DPI 缩放比例。
pub fn dpi_scale() -> f64 {
    *DPI_SCALE.read().unwrap()
}

/// 更新 DPI 缓存。有 taskbar_hwnd 时用 GetDpiForWindow，否则用 GetDpiForSystem。
fn update_dpi_scale(taskbar_hwnd: Option<HWND>) {
    let dpi = unsafe {
        match taskbar_hwnd {
            Some(hwnd) => GetDpiForWindow(hwnd),
            None => GetDpiForSystem(),
        }
    };
    let scale = dpi.max(96) as f64 / 96.0;
    *DPI_SCALE.write().unwrap() = scale;
}

/// 按列数动态计算窗口宽度（物理像素，已含 DPI 缩放）。
///
/// 公式：`padding + cols × cell_width + (cols-1) × gap_x + padding`（全按 DPI 缩放）
///   - cols = 实际列数（由 engine::layout::count_columns 算出，非 tile 数）
///   - cell_width / gap_x / padding 来自 TaskbarParams（源自 DisplayState）
///   - dpi_scale 读全局缓存（由 reposition_window 入口更新）
///
/// 与 D2dRenderer 用同一组 DisplayState 值，保证窗口宽度与 grid 宽度一致。
///
/// column_count=0 时返回 FALLBACK_WINDOW_WIDTH。
fn compute_taskbar_total_window_width(column_count: usize) -> i32 {
    if column_count == 0 {
        return FALLBACK_WINDOW_WIDTH;
    }
    let p = params();
    let scale = dpi_scale();

    let cols = column_count;

    // 左右各一个 padding
    // padding + cols × cell_width + (cols-1) × gap_x + padding  再按dpi缩放取整
    ((p.padding + cols as i32 * p.cell_width + (cols as i32 - 1).max(0) * p.cell_gap_x + p.padding) as f64 * scale) as i32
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
//  共享工具函数（Win10 / Win11 通用）
//  ---------------------------------------------------------------------
//  以下函数不依赖任务栏内部窗口层次，对 Win10 / Win11 均适用：
//    - find_taskbar_and_rect: 找到 Shell_TrayWnd
//    - get_taskbar_edge:      判断任务栏在屏幕哪条边
//    - get_fallback_position: 任务栏不可用时的兜底位置
//    - compute_position:      根据 edge 算窗口坐标
//    - find_notification_area: 找系统托盘（两版结构相似）
//  =====================================================================

/// 尝试找到 Shell_TrayWnd 窗口及其屏幕坐标。
///
/// 返回 None 表示任务栏当前不可用（Explorer 重启中、用户用了第三方任务栏等）。
/// 返回 Some((hwnd, rect)) 时，rect 是 GetWindowRect 取得的屏幕坐标。
fn find_taskbar_and_rect() -> Option<(HWND, RECT)> {
    unsafe {
        let hwnd = FindWindowW(windows::core::w!("Shell_TrayWnd"), None);
        if hwnd.0 == 0 {
            return None;
        }
        let mut rect = RECT::default();
        // 修复：GetWindowRect 失败时不应返回全零 rect，否则后续计算会出错
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        Some((hwnd, rect))
    }
}

/// 通过 SHAppBarMessage 询问系统"任务栏在屏幕哪条边"。
///
/// 返回 ABE_LEFT/TOP/RIGHT/BOTTOM。
fn get_taskbar_edge(taskbar_hwnd: HWND, taskbar_rect: &RECT) -> u32 {
    unsafe {
        let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: taskbar_hwnd, ..Default::default() };
        let edge = SHAppBarMessage(ABM_GETTASKBARPOS, &mut abd) as u32;
        // SHAppBarMessage 成功时返回 1（TRUE），uEdge 在 abd.uEdge 里。
        // 失败时返回 0。这里读 abd.uEdge 作为真实 edge。
        if edge != 0 && abd.uEdge <= ABE_BOTTOM {
            return abd.uEdge;
        }
    }
    // 用于 SHAppBarMessage 失败时的兜底：根据 rect 几何推断，看任务栏贴着屏幕哪条边。
    let (screen_w, screen_h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    if taskbar_rect.top <= 0 {
        ABE_TOP
    } else if taskbar_rect.bottom >= screen_h {
        ABE_BOTTOM
    } else if taskbar_rect.left <= 0 {
        ABE_LEFT
    } else if taskbar_rect.right >= screen_w {
        ABE_RIGHT
    } else {
        ABE_BOTTOM // 最常见情况
    }
}

/// Fallback 定位：屏幕右下角，假设任务栏在底部、48px 高。
///
/// 公式：
///   x = screen_w - window_w - tray_fallback_offset
///   y = screen_h - (FALLBACK_TASKBAR_HEIGHT - height_offset) - y_offset
///   w = compute_taskbar_total_window_width(None, metric_count)
///   h = FALLBACK_TASKBAR_HEIGHT - height_offset
fn get_fallback_position(column_count: usize) -> (i32, i32, i32, i32) {
    let p = params();
    let scale = dpi_scale();
    let window_height_offset = (p.window_height_offset as f64 * scale) as i32;
    let tray_fallback_offset = (p.tray_fallback_offset as f64 * scale) as i32;
    let window_x_offset = (p.window_x_offset as f64 * scale) as i32;
    let window_y_offset = (p.window_y_offset as f64 * scale) as i32;

    let (screen_w, screen_h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let h = FALLBACK_TASKBAR_HEIGHT - window_height_offset;
    let w = compute_taskbar_total_window_width(column_count);
    let base_x = screen_w - w - tray_fallback_offset;
    let base_y = screen_h - h;
    // 叠加用户配置的横/纵向偏移（已按 DPI 缩放）
    (base_x + window_x_offset, base_y + window_y_offset, w, h)
}

/// 根据任务栏所在屏幕边（edge）计算窗口坐标。
///
/// 根据任务栏所在屏幕边（edge）计算窗口坐标。
///
/// 先算出"贴合任务栏"的基础坐标 (base_x, base_y)，最后统一叠加用户配置的
/// 横向偏移 (window_x_offset) 和纵向偏移 (window_y_offset)，语义清晰：
///   - 横向偏移正值右移，负值左移
///   - 纵向偏移正值下移，负值上移
fn compute_position(taskbar_hwnd: HWND, taskbar_rect: &RECT, edge: u32, window_width: i32, window_height: i32) -> (i32, i32) {
    let p = params();
    let scale = dpi_scale();
    let tray_gap = (p.tray_gap as f64 * scale) as i32;
    let tray_fallback_offset = (p.tray_fallback_offset as f64 * scale) as i32;
    let window_x_offset = (p.window_x_offset as f64 * scale) as i32;
    let window_y_offset = (p.window_y_offset as f64 * scale) as i32;

    let (base_x, base_y) = match edge {
        ABE_BOTTOM => {
            // 任务栏在屏幕底部：窗口顶部对齐任务栏顶部
            (horizontal_x(taskbar_hwnd, taskbar_rect, window_width), taskbar_rect.top)
        }
        ABE_TOP => {
            // 任务栏在屏幕顶部：窗口底部对齐任务栏底部
            (horizontal_x(taskbar_hwnd, taskbar_rect, window_width), taskbar_rect.bottom - window_height)
        }
        ABE_LEFT => {
            // 任务栏在屏幕左侧：窗口放在任务栏右边
            (taskbar_rect.right + tray_gap, taskbar_rect.top)
        }
        ABE_RIGHT => {
            // 任务栏在屏幕右侧：窗口放在任务栏左边
            (taskbar_rect.left - window_width - tray_gap, taskbar_rect.top)
        }
        _ => (
            // 未知 edge：尽量"假装"在任务栏右下
            taskbar_rect.right - window_width - tray_fallback_offset,
            taskbar_rect.top,
        ),
    };
    // 叠加用户配置的横/纵向偏移（已按 DPI 缩放）
    (base_x + window_x_offset, base_y + window_y_offset)
}

// =====================================================================
//  定位模式分发
//  =====================================================================
//  用户通过前端配置选择窗口在任务栏中的水平定位基准：
//
//    Icons → 图标区左侧（推荐 Win11 居中方案）
//    Tray  → 托盘区左侧（推荐老版本 Windows 7/8/10）
//
//  图标区探测优先 Win10 HWND（微秒级），失败回退 Win11 UIA。
//  Icons 模式下探测失败或结果不合理（x<0）都回退到托盘区左边。

/// 横向 x 的选择，根据 position_mode 分发。
///
/// 两种模式：
///   - Icons → 走图标区左边（探测失败或 x<0 回退到托盘区）
///   - Tray  → 走托盘区左边
fn horizontal_x(taskbar_hwnd: HWND, taskbar_rect: &RECT, window_width: i32) -> i32 {
    let p = params();
    let scale = dpi_scale();
    let tray_gap = (p.tray_gap as f64 * scale) as i32;
    let start_reserved = (START_DEFAULT_WIDTH as f64 * scale) as i32;

    match p.position_mode {
        PositionMode::Icons => {
            // 取图标区
            let icons_rect = win11::find_icons_area(taskbar_hwnd);
            if let Some(icons_rect) = icons_rect {
                let x = icons_rect.left - window_width - tray_gap - start_reserved;
                if x >= 0 {
                    return x;
                }
            }
            // 探测失败或 x<0，回退到托盘区
            near_tray_x(taskbar_hwnd, taskbar_rect, window_width)
        }
        PositionMode::Tray => near_tray_x(taskbar_hwnd, taskbar_rect, window_width),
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
///
/// `column_count`：当前布局列数，用于动态计算窗口初始宽度。
/// 后续列数变化时，由 reposition_window 重新算宽度并 resize。
pub unsafe fn create_taskbar_window(hinstance: HINSTANCE, column_count: usize) -> Result<HWND, windows::core::Error> {
    let p = params();

    // 优先用任务栏真实位置；找不到则 fallback
    // ⚠ 不再绑定 Owner：认 Shell_TrayWnd 做 Owner 会干扰系统任务栏的 Z 序管理，
    //   配合 SetWindowPos(HWND_TOPMOST) 会导致 Explorer 任务栏崩溃重启。
    //   改为完全独立的 topmost 窗口，仅用位置计算对齐任务栏，不建立任何窗口关系。
    let (x, y, window_width, window_height) = if let Some((taskbar_hwnd, taskbar_rect)) = find_taskbar_and_rect() {
        // 更新 DPI 缓存，本轮所有后续函数直接读缓存
        update_dpi_scale(Some(taskbar_hwnd));
        let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
        let scale = dpi_scale();
        let window_height_offset = (p.window_height_offset as f64 * scale) as i32;
        let edge = get_taskbar_edge(taskbar_hwnd, &taskbar_rect);
        let window_width = compute_taskbar_total_window_width(column_count);
        let window_height = taskbar_height - window_height_offset;
        let (x, y) = compute_position(taskbar_hwnd, &taskbar_rect, edge, window_width, window_height);
        (x, y, window_width, window_height)
    } else {
        update_dpi_scale(None);
        get_fallback_position(column_count)
    };

    // ---- CreateWindowExW 参数解释 ----
    // 扩展样式：
    //   WS_EX_TOOLWINDOW   → 不在任务栏和 Alt+Tab 切换条里出现
    //   WS_EX_NOACTIVATE   → 显示时不会抢焦点
    //   WS_EX_LAYERED      → 分层窗口（用于透明色键）
    //   WS_EX_TRANSPARENT  → 鼠标穿透，避免 UI 线程被 WM_NCHITTEST/WM_SETCURSOR
    //                        询问阻塞导致光标变 Loading 转圈（纯视觉 Overlay 不需要鼠标）
    //
    //   ⚠ 不使用 WS_EX_TOPMOST：会让窗口进入 topmost 频段，暴力压住所有非 topmost 窗口，
    //     连系统右键菜单都被压在下面，且与系统任务栏竞争 topmost 链会导致 Explorer 崩溃。
    //     Z 序由 reposition_window 中的"精准插队"保证：插到 Shell_TrayWnd 的上一格。
    //
    // 窗口样式：
    //   WS_POPUP         → 独立窗口（无父窗口、无标题栏、无 Owner）
    //   WS_VISIBLE       → 立即可见
    //
    // ★ hWndParent 传 NULL（HWND::default()）：
    //   完全独立窗口，不与系统任务栏建立任何窗口关系（无 Owner）。
    //   之前的 Owner 方案 + TOPMOST 会导致 Explorer 任务栏崩溃重启。
    //
    // 菜单：HMENU::default() 表示"无菜单"
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
        windows::core::w!("TaskbarMonitorClass"),
        windows::core::w!("MonitorPanel"),
        WS_POPUP | WS_VISIBLE,
        x,
        y,
        window_width,
        window_height,
        HWND::default(), // 无 Owner，完全独立
        HMENU::default(),
        hinstance,
        None,
    );

    if hwnd.0 == 0 {
        return Err(windows::core::Error::from_win32());
    }

    // ★ 不再设置色键（SetLayeredWindowAttributes + LWA_COLORKEY）：
    //   D2D 渲染器通过 UpdateLayeredWindow(ULW_ALPHA) 实现逐像素 alpha 透明，
    //   色键方案会让抗锯齿文字带黑边。WS_EX_LAYERED 保留，由 D2dRenderer.present 管理上屏。

    // 初始 Z 序：精准插队到 Shell_TrayWnd 上面（不用 HWND_TOPMOST，避免干扰系统）
    let insert_after = compute_taskbar_insert_after();
    let _ = SetWindowPos(hwnd, insert_after, x, y, window_width, window_height, SWP_NOACTIVATE);

    Ok(hwnd)
}

// =====================================================================
//  重新定位（定时器周期调用，处理 Explorer 重启 / 分辨率变化）
// =====================================================================

/// 由 monitor 的 WM_REPOSITION_TIMER 周期调用（500ms），或系统事件触发。
///
/// 每次调用都执行一次完整的"定位"计算，但**只有当目标 rect 变化时**
/// 才真正调 SetWindowPos——避免每 500ms 无意义的重绘和 Z 序抖动。
///
/// ★ 全屏跟随隐藏：
///   当检测到前台是全屏应用（游戏/视频）时，任务栏会自动隐藏，本窗口也必须
///   跟着隐藏，否则会浮在视频/游戏画面上。退出全屏后自动恢复显示。
///
/// `column_count`：当前布局列数。变化时窗口宽度会跟着变，
/// 触发 SetWindowPos 重新调整尺寸（已有的缓存比对逻辑会自动处理）。
///
/// 返回 true 表示定位成功，false 表示在当前状态下无法定位（任务栏不可见等）。
pub unsafe fn reposition_window(hwnd: HWND, column_count: usize) -> bool {
    // ---- 全屏检测：前台窗口是全屏应用则隐藏本窗口 ----
    if is_fullscreen_active() {
        // 隐藏窗口（不改变位置/尺寸，恢复时直接 ShowWindow 即可）
        let _ = ShowWindow(hwnd, SW_HIDE);
        // 清空位置缓存，这样恢复显示时会强制重新定位
        if let Ok(mut guard) = LAST_RECT.lock() {
            *guard = None;
        }
        return false;
    }

    let p = params();

    let (x, y, window_width, window_height) = if let Some((taskbar_hwnd, taskbar_rect)) = find_taskbar_and_rect() {
        // 更新 DPI 缓存，本轮所有后续函数直接读缓存
        update_dpi_scale(Some(taskbar_hwnd));
        let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
        let scale = dpi_scale();
        let window_height_offset = (p.window_height_offset as f64 * scale) as i32;
        let edge = get_taskbar_edge(taskbar_hwnd, &taskbar_rect);
        let window_width = compute_taskbar_total_window_width(column_count);
        let window_height = taskbar_height - window_height_offset;
        let (x, y) = compute_position(taskbar_hwnd, &taskbar_rect, edge, window_width, window_height);
        (x, y, window_width, window_height)
    } else {
        update_dpi_scale(None);
        get_fallback_position(column_count)
    };

    // 算出本次的目标 rect，与上次缓存比对
    let new_rect = RECT { left: x, top: y, right: x + window_width, bottom: y + window_height };
    let need_update = {
        let mut guard = match LAST_RECT.lock() {
            Ok(g) => g,
            // 锁中毒不致命，保守起见执行一次更新
            Err(_) => return false,
        };
        let changed = match *guard {
            Some(old) => old != new_rect,
            None => true, // 首次定位
        };
        if changed {
            *guard = Some(new_rect);
        }
        changed
    };

    // 恢复显示（之前可能被全屏检测隐藏过）
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

    if !need_update {
        // 位置没变：检测 Z 序是否已正确，只有乱了才修复（避免每次都调 SetWindowPos 触发重绘闪烁）。
        // 正确状态 = 本窗口紧挨在 Shell_TrayWnd 上面，
        // 即 GetWindow(my_hwnd, GW_HWNDNEXT) == Shell_TrayWnd（本窗口下面一层就是任务栏）。
        if is_zorder_correct(hwnd) {
            return true;
        }
        // Z 序乱了：精准插队修复（插到 Shell_TrayWnd 的上一格）
        let insert_after = compute_taskbar_insert_after();
        let _ = SetWindowPos(hwnd, insert_after, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
        return true;
    }

    // 位置变了：设置位置 + 尺寸 + Z 序（精准插队到任务栏上方）。
    let insert_after = compute_taskbar_insert_after();
    let _ = SetWindowPos(hwnd, insert_after, x, y, window_width, window_height, SWP_NOACTIVATE);

    true
}

/// 检测本窗口的 Z 序是否已正确：紧挨在 Shell_TrayWnd 上面。
///
/// 判定：GetWindow(my_hwnd, GW_HWNDNEXT) 返回 Z 序中本窗口下面一层的窗口，
/// 如果它等于 Shell_TrayWnd，说明本窗口正好在任务栏正上方，Z 序正确。
///
/// 用于避免每次 500ms reposition 都调 SetWindowPos 修复 Z 序——
/// Z 序没乱时跳过，防止无意义的重绘闪烁。
fn is_zorder_correct(hwnd: HWND) -> bool {
    unsafe {
        let taskbar_hwnd = FindWindowW(w!("Shell_TrayWnd"), None);
        if taskbar_hwnd.0 == 0 {
            // 找不到任务栏：无法判定，保守返回 true（不修复，避免无意义操作）
            return true;
        }
        // 本窗口下面一层应该正好是任务栏
        let below = GetWindow(hwnd, GW_HWNDNEXT);
        below == taskbar_hwnd
    }
}

/// 计算 taskbar 窗口的 Z 序插入位置：紧挨在 Shell_TrayWnd 上面。
///
/// 原理：GetWindow(Shell_TrayWnd, GW_HWNDPREV) 返回 Z 序中紧挨在任务栏上面的窗口。
/// - 若找到 → 把本窗口插到那个窗口的位置（Z 序上比任务栏高 1 层）
/// - 若没找到（任务栏已是最高）→ 用 HWND_TOP 放到非 topmost 链顶部
///
/// 这样本窗口永远只比系统任务栏高 1 层：
///   1) 不会被系统任务栏挡住
///   2) 不会暴力压住所有顶层窗口（右键菜单等新弹出窗口会自然盖住本窗口）
///   3) 不干扰系统 Z 序管理（不与系统任务栏竞争 topmost 链）
fn compute_taskbar_insert_after() -> HWND {
    unsafe {
        let taskbar_hwnd = FindWindowW(w!("Shell_TrayWnd"), None);
        if taskbar_hwnd.0 == 0 {
            // 找不到任务栏：放非 topmost 链顶部（HWND_TOP）
            return HWND_TOP;
        }
        // 取 Z 序中紧挨在任务栏上面的窗口
        let prev = GetWindow(taskbar_hwnd, GW_HWNDPREV);
        if prev.0 == 0 {
            HWND_TOP
        } else {
            prev
        }
    }
}

/// 检测当前是否有全屏应用在前台运行。
///
/// 判定逻辑：前台窗口的 rect 是否覆盖了整个主显示器屏幕。
/// 是 → 认为是全屏应用（游戏/视频），任务栏会自动隐藏，本窗口也应隐藏。
///
/// 排除：Shell_TrayWnd（任务栏本身）、Progman/WorkerW（桌面）——
/// 它们虽然是全屏 rect，但不是全屏应用。
pub fn is_fullscreen_active() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0 == 0 {
            return false;
        }

        // 排除桌面和任务栏
        let mut class_name = [0u16; 64];
        let len = GetClassNameW(fg, &mut class_name);
        if len > 0 {
            let name = String::from_utf16_lossy(&class_name[..len as usize]);
            // Progman/WorkerW = 桌面，Shell_TrayWnd = 任务栏
            if name == "Progman" || name == "WorkerW" || name == "Shell_TrayWnd" {
                return false;
            }
        }

        let mut fg_rect = RECT::default();
        if GetWindowRect(fg, &mut fg_rect).is_err() {
            return false;
        }

        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);

        // 前台窗口覆盖整个屏幕 → 全屏应用
        fg_rect.left <= 0 && fg_rect.top <= 0 && fg_rect.right >= screen_w && fg_rect.bottom >= screen_h
    }
}
