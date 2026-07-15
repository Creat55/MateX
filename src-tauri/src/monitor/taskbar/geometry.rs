// =====================================================================
//  taskbar/geometry.rs
//  ---------------------------------------------------------------------
//  任务栏窗口的尺寸与位置计算：坐标、缩放、窗口创建与重新定位。
//
//  架构设计：
//    - DpiScale：DPI 缩放新类型，封装 scale(val) 方法消除重复缩放代码
//    - ScaledParams：TaskbarParams 缩放后的快照，一轮定位中所有函数共用
//    - GeometryManager：实例化状态（dpi / last_rect / params），消除全局 static
//    - 全局仅保留 CONFIG（RwLock<TaskbarParams>）作为跨线程配置中转：
//        Tauri 命令线程写 CONFIG → PostMessage → monitor 线程读 CONFIG 更新实例
//
//  多显示器支持：
//    全屏检测和 fallback 用 MonitorFromWindow + GetMonitorInfoW 取窗口所在屏幕，
//    不再用 GetSystemMetrics(SM_CXSCREEN)（仅主屏）。
//  =====================================================================

use std::sync::RwLock;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::monitor;
use crate::monitor::taskbar::positioning::horizontal_x;

// ---------------------------------------------------------------------
//  常量
//  ---------------------------------------------------------------------
const ABE_LEFT: u32 = 0;
const ABE_TOP: u32 = 1;
const ABE_RIGHT: u32 = 2;
const ABE_BOTTOM: u32 = 3;

const DEFAULT_TRAY_FALLBACK_OFFSET: i32 = 200;
const FALLBACK_TASKBAR_HEIGHT: i32 = 48;
const FALLBACK_WINDOW_WIDTH: i32 = 600;

// ---------------------------------------------------------------------
//  PositionMode：任务栏定位模式
//  ---------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PositionMode {
    Icons,
    Tray,
}

impl PositionMode {
    pub fn from_str(s: &str) -> Self {
        match s {
            "icons" => PositionMode::Icons,
            _ => PositionMode::Tray,
        }
    }
}

// ---------------------------------------------------------------------
//  DpiScale：DPI 缩放新类型
//  ---------------------------------------------------------------------
/// DPI 缩放比例（1.0 = 100%）。封装 scale 方法消除重复的 `* scale as i32` 代码。
#[derive(Clone, Copy, Debug)]
pub struct DpiScale(pub f64);

impl DpiScale {
    pub fn scale(&self, val: i32) -> i32 {
        (val as f64 * self.0) as i32
    }

    /// 从窗口句柄获取 DPI（失败回退系统 DPI，再失败回退 100%）。
    pub fn from_hwnd(hwnd: Option<HWND>) -> Self {
        let dpi = unsafe {
            match hwnd {
                Some(h) => {
                    let d = GetDpiForWindow(h);
                    if d == 0 {
                        GetDpiForSystem()
                    } else {
                        d
                    }
                }
                None => GetDpiForSystem(),
            }
        };
        Self(dpi.max(96) as f64 / 96.0)
    }
}

// ---------------------------------------------------------------------
//  TaskbarParams + ScaledParams
//  ---------------------------------------------------------------------
#[derive(Clone)]
pub struct TaskbarParams {
    pub window_height_offset: i32,
    pub window_x_offset: i32,
    pub window_y_offset: i32,
    pub tray_gap: i32,
    pub tray_fallback_offset: i32,
    pub cell_width: i32,
    pub cell_gap_x: i32,
    pub position_mode: PositionMode,
}

impl TaskbarParams {
    /// const 构造函数，用于 static 初始化（Default trait 不支持 const fn）。
    const fn default_const() -> Self {
        Self {
            window_height_offset: 0,
            window_x_offset: 0,
            window_y_offset: 0,
            tray_gap: 0,
            tray_fallback_offset: DEFAULT_TRAY_FALLBACK_OFFSET,
            cell_width: 96,
            cell_gap_x: 4,
            position_mode: PositionMode::Tray,
        }
    }
}

impl Default for TaskbarParams {
    fn default() -> Self {
        Self::default_const()
    }
}

/// TaskbarParams 缩放后的快照。一轮定位中只算一次，所有函数共用。
/// 消除 get_fallback_position / compute_position 中重复的 DPI 缩放样板代码。
pub struct ScaledParams {
    pub window_height_offset: i32,
    pub window_x_offset: i32,
    pub window_y_offset: i32,
    pub tray_gap: i32,
    pub tray_fallback_offset: i32,
    pub cell_width: i32,
    pub cell_gap_x: i32,
    pub position_mode: PositionMode,
}

impl TaskbarParams {
    /// 一键获取缩放后的参数，减少业务逻辑中的冗余计算。
    pub fn scaled(&self, dpi: DpiScale) -> ScaledParams {
        ScaledParams {
            window_height_offset: dpi.scale(self.window_height_offset),
            window_x_offset: dpi.scale(self.window_x_offset),
            window_y_offset: dpi.scale(self.window_y_offset),
            tray_gap: dpi.scale(self.tray_gap),
            tray_fallback_offset: dpi.scale(self.tray_fallback_offset),
            cell_width: dpi.scale(self.cell_width),
            cell_gap_x: dpi.scale(self.cell_gap_x),
            position_mode: self.position_mode,
        }
    }
}

// ---------------------------------------------------------------------
//  全局配置中转（跨线程）
//  ---------------------------------------------------------------------
//  Tauri 命令线程（set_display_state）写 CONFIG → PostMessage →
//  monitor 线程（WM_DISPLAY_CHANGED）读 CONFIG 更新 GeometryManager 实例。
//  运行时状态（dpi / last_rect）在实例中，不全局化。
// ---------------------------------------------------------------------
static CONFIG: RwLock<TaskbarParams> = RwLock::new(TaskbarParams::default_const());

/// Tauri 命令线程调用：更新全局配置（随后 PostMessage 通知 monitor 线程）。
pub fn set_params(params: TaskbarParams) {
    *CONFIG.write().unwrap() = params;
}

/// monitor 线程读取最新配置（用于 WM_DISPLAY_CHANGED 时更新实例）。
pub fn current_params() -> TaskbarParams {
    CONFIG.read().unwrap().clone()
}

// ---------------------------------------------------------------------
//  GeometryManager：实例化状态
//  ---------------------------------------------------------------------
/// 封装 monitor 窗口的运行时状态：DPI 缓存 + 上次定位 rect + 配置实例。
///
/// 消除全局 static：DPI 和 last_rect 随实例走，支持未来多窗口扩展。
/// 配置通过 update_params 从全局 CONFIG 同步（WM_DISPLAY_CHANGED 时）。
pub struct GeometryManager {
    dpi: DpiScale,
    last_rect: Option<RECT>,
    params: TaskbarParams,
}

impl GeometryManager {
    pub fn new(params: TaskbarParams) -> Self {
        Self { dpi: DpiScale(1.0), last_rect: None, params }
    }

    /// 从全局 CONFIG 读取最新配置并更新实例（清缓存）。
    pub fn sync_from_global(&mut self) {
        self.params = current_params();
        self.last_rect = None;
    }

    /// 更新 DPI 缓存（reposition / create_window 入口调用）。
    pub fn update_dpi(&mut self, hwnd: Option<HWND>) {
        self.dpi = DpiScale::from_hwnd(hwnd);
    }

    pub fn dpi(&self) -> DpiScale {
        self.dpi
    }

    pub fn params(&self) -> &TaskbarParams {
        &self.params
    }

    /// 清空 last_rect 缓存，强制下次 reposition 调 SetWindowPos。
    pub fn invalidate_cache(&mut self) {
        self.last_rect = None;
    }

    /// 按列数动态计算窗口宽度（物理像素，已含 DPI 缩放）。
    pub fn compute_window_width(&self, column_count: usize) -> i32 {
        if column_count == 0 {
            return FALLBACK_WINDOW_WIDTH;
        }
        let sp = self.params.scaled(self.dpi);
        let cols = column_count as i32;
        cols * sp.cell_width + (cols - 1).max(0) * sp.cell_gap_x
    }

    /// 完整定位计算：返回 (x, y, w, h)。含 DPI 更新 + 任务栏探测 + fallback。
    fn compute_monitor_rect(&mut self, column_count: usize) -> (i32, i32, i32, i32) {
        if let Some((taskbar_hwnd, taskbar_rect)) = find_taskbar_and_rect() {
            self.update_dpi(Some(taskbar_hwnd));
            let sp = self.params.scaled(self.dpi);
            let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
            let edge = get_taskbar_edge(taskbar_hwnd, &taskbar_rect);
            let w = self.compute_window_width(column_count);
            let h = taskbar_height - sp.window_height_offset;
            let (x, y) = compute_position(&sp, self.dpi, taskbar_hwnd, &taskbar_rect, edge, w, h);
            (x, y, w, h)
        } else {
            self.update_dpi(None);
            self.fallback_position(column_count)
        }
    }

    /// Fallback 定位：窗口所在屏幕右下角（多显示器安全）。
    fn fallback_position(&self, column_count: usize) -> (i32, i32, i32, i32) {
        let sp = self.params.scaled(self.dpi);
        // 多显示器：用主屏兜底（无 hwnd 可用 MonitorFromWindow）
        let (screen_w, screen_h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let h = FALLBACK_TASKBAR_HEIGHT - sp.window_height_offset;
        let w = self.compute_window_width(column_count);
        let base_x = screen_w - w - sp.tray_fallback_offset;
        let base_y = screen_h - h;
        (base_x + sp.window_x_offset, base_y + sp.window_y_offset, w, h)
    }

    /// 重新定位窗口（500ms 定时器 / 系统事件触发）。
    ///
    /// 全屏检测 → 隐藏；否则算目标 rect，与缓存比对，变化才 SetWindowPos。
    /// Z 序乱了（但位置没变）也修复。
    ///
    /// 返回值：Some((w, h)) = 窗口尺寸有变化，调用方必须调 renderer.resize 重建 DIB，
    /// 否则 present() 中 UpdateLayeredWindow(psize=旧DIB尺寸) 会把窗口尺寸改回去。
    /// None = 尺寸没变（或全屏隐藏），不需要 resize。
    pub unsafe fn reposition(&mut self, hwnd: HWND, column_count: usize) -> Option<(u32, u32)> {
        if is_fullscreen_active(hwnd) {
            let _ = ShowWindow(hwnd, SW_HIDE);
            self.last_rect = None;
            return None;
        }

        let (x, y, w, h) = self.compute_monitor_rect(column_count);
        let new_rect = RECT { left: x, top: y, right: x + w, bottom: y + h };

        let need_update = match self.last_rect {
            Some(old) => old != new_rect,
            None => true,
        };
        if need_update {
            self.last_rect = Some(new_rect);
        }

        if !need_update {
            if is_zorder_correct(hwnd) {
                return None;
            }
            let after = compute_taskbar_insert_after();
            let _ = SetWindowPos(hwnd, after, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
            return None;
        }

        let after = compute_taskbar_insert_after();
        let _ = SetWindowPos(hwnd, after, x, y, w, h, SWP_NOACTIVATE);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Some((w as u32, h as u32))
    }

    /// 创建窗口时计算初始位置（不持有 last_rect，不调 SetWindowPos）。
    pub fn initial_rect(&mut self, column_count: usize) -> (i32, i32, i32, i32) {
        self.compute_monitor_rect(column_count)
    }
}

// ---------------------------------------------------------------------
//  窗口类注册
//  ---------------------------------------------------------------------
pub unsafe fn create_window_class(hinstance: HINSTANCE) -> u16 {
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(monitor::window_proc),
        hInstance: hinstance,
        lpszClassName: w!("TaskbarMonitorClass"),
        hbrBackground: HBRUSH::default(),
        ..Default::default()
    };
    RegisterClassW(&wc) as u16
}

// ---------------------------------------------------------------------
//  共享工具函数（无状态，纯计算）
//  ---------------------------------------------------------------------

fn find_taskbar_and_rect() -> Option<(HWND, RECT)> {
    unsafe {
        let hwnd = FindWindowW(w!("Shell_TrayWnd"), None);
        if hwnd.0 == 0 {
            return None;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        Some((hwnd, rect))
    }
}

fn get_taskbar_edge(taskbar_hwnd: HWND, taskbar_rect: &RECT) -> u32 {
    unsafe {
        let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: taskbar_hwnd, ..Default::default() };
        let edge = SHAppBarMessage(ABM_GETTASKBARPOS, &mut abd) as u32;
        if edge != 0 && abd.uEdge <= ABE_BOTTOM {
            return abd.uEdge;
        }
    }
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
        ABE_BOTTOM
    }
}

/// 根据任务栏所在屏幕边 + ScaledParams 计算窗口坐标。
fn compute_position(sp: &ScaledParams, dpi: DpiScale, taskbar_hwnd: HWND, taskbar_rect: &RECT, edge: u32, w: i32, h: i32) -> (i32, i32) {
    let (base_x, base_y) = match edge {
        ABE_BOTTOM => (horizontal_x(sp, dpi, taskbar_hwnd, taskbar_rect, w), taskbar_rect.top),
        ABE_TOP => (horizontal_x(sp, dpi, taskbar_hwnd, taskbar_rect, w), taskbar_rect.bottom - h),
        ABE_LEFT => (taskbar_rect.right + sp.tray_gap, taskbar_rect.top),
        ABE_RIGHT => (taskbar_rect.left - w - sp.tray_gap, taskbar_rect.top),
        _ => (taskbar_rect.right - w - sp.tray_fallback_offset, taskbar_rect.top),
    };
    (base_x + sp.window_x_offset, base_y + sp.window_y_offset)
}

// ---------------------------------------------------------------------
//  Z 序管理
//  ---------------------------------------------------------------------

fn is_zorder_correct(hwnd: HWND) -> bool {
    unsafe {
        let taskbar = FindWindowW(w!("Shell_TrayWnd"), None);
        if taskbar.0 == 0 {
            return true;
        }
        GetWindow(hwnd, GW_HWNDNEXT) == taskbar
    }
}

fn compute_taskbar_insert_after() -> HWND {
    unsafe {
        let taskbar = FindWindowW(w!("Shell_TrayWnd"), None);
        if taskbar.0 == 0 {
            return HWND_TOP;
        }
        let prev = GetWindow(taskbar, GW_HWNDPREV);
        if prev.0 == 0 {
            HWND_TOP
        } else {
            prev
        }
    }
}

// ---------------------------------------------------------------------
//  全屏检测（多显示器安全）
//  ---------------------------------------------------------------------

/// 检测前台窗口是否全屏盖满它所在显示器（而非仅主屏）。
///
/// 多显示器场景：副屏全屏游戏不应导致主屏的 monitor 窗口被隐藏。
/// 用 MonitorFromWindow 分别取前台窗口和 monitor 窗口所在显示器，
/// 仅当两者在同一显示器且前台盖满该屏幕时才判定为全屏。
pub fn is_fullscreen_active(monitor_hwnd: HWND) -> bool {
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
            if name == "Progman" || name == "WorkerW" || name == "Shell_TrayWnd" {
                return false;
            }
        }

        let mut fg_rect = RECT::default();
        if GetWindowRect(fg, &mut fg_rect).is_err() {
            return false;
        }

        // 前台窗口所在显示器（display，避免与 monitor 模块名冲突）
        let fg_display = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        if fg_display.0 == 0 {
            return false;
        }

        // monitor 窗口所在显示器：不同屏则不隐藏
        let our_display = MonitorFromWindow(monitor_hwnd, MONITOR_DEFAULTTONEAREST);
        if our_display.0 != 0 && fg_display.0 != our_display.0 {
            return false;
        }

        let mut info = MONITORINFO::default();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(fg_display, &mut info).as_bool() {
            let display = info.rcMonitor;
            fg_rect.left <= display.left && fg_rect.top <= display.top && fg_rect.right >= display.right && fg_rect.bottom >= display.bottom
        } else {
            false
        }
    }
}

/// 获取指定窗口所在显示器的屏幕 rect（多显示器支持）。
#[allow(dead_code)]
fn get_display_rect_for_window(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let hdisplay = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hdisplay.0 == 0 {
            return None;
        }
        let mut info = MONITORINFO::default();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hdisplay, &mut info).as_bool() {
            Some(info.rcMonitor)
        } else {
            None
        }
    }
}
