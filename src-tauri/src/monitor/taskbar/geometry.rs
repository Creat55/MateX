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
//  可用区与宽度上界：
//    PagingMetrics 由 positioning::available_zone 推导（托盘侧/图标左侧空段），
//    窗口宽度来自排版层 PagedLayout.window_width（所有页最大列宽 + 箭头槽宽）。
//    x 必须夹在 [zone.left, zone.right - w] 内，window_x_offset 只在夹紧后附加，
//    并且附加后再次夹紧，保证任何配置都不会压住图标/托盘/开始/搜索。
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
use crate::monitor::taskbar::engine::layout::ARROW_GUTTER_LOGICAL;
use crate::monitor::taskbar::positioning::{available_zone, AvailableZone};

// ---------------------------------------------------------------------
//  常量
//  ---------------------------------------------------------------------
const ABE_LEFT: u32 = 0;
const ABE_TOP: u32 = 1;
const ABE_RIGHT: u32 = 2;
const ABE_BOTTOM: u32 = 3;

const FALLBACK_TASKBAR_HEIGHT: i32 = 48;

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
pub struct ScaledParams {
    pub window_height_offset: i32,
    pub window_x_offset: i32,
    pub window_y_offset: i32,
    pub tray_gap: i32,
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
            cell_width: dpi.scale(self.cell_width),
            cell_gap_x: dpi.scale(self.cell_gap_x),
            position_mode: self.position_mode,
        }
    }
}

// ---------------------------------------------------------------------
//  PagingMetrics：一轮排版/定位所需的几何输入
//  ---------------------------------------------------------------------
/// 可用区 + 单元格尺寸 + 箭头槽宽。monitor 线程用同一份数据构造 PagingParams，
/// 保证「窗口宽度」与「渲染内容」同源。
pub struct PagingMetrics {
    pub taskbar_rect: RECT,
    pub edge: u32,
    pub zone: AvailableZone,
    /// 单元格宽度（物理像素）。
    pub cell_w: i32,
    /// 单元格水平间距（物理像素）。
    pub cell_gap: i32,
    /// 翻页箭头槽宽（单侧，物理像素）。
    pub gutter: i32,
}

impl PagingMetrics {
    /// 可用宽度（物理像素）。
    pub fn avail(&self) -> i32 {
        self.zone.width()
    }
}

// ---------------------------------------------------------------------
//  全局配置中转（跨线程）
//  ---------------------------------------------------------------------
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
pub struct GeometryManager {
    dpi: DpiScale,
    last_rect: Option<RECT>,
    /// 上次 reposition 用的列数。WAKE Dirty 分支据此检测列数变化，
    /// 升级为 reposition（防止插件误调 request_redraw 而非 request_layout_change）。
    last_column_count: Option<usize>,
    /// 上次 reposition 的窗口宽度（物理像素）。
    last_window_width: Option<i32>,
    /// 上次探测成功的可用区（连同当时的任务栏 rect）。探测失败时用于降级。
    last_zone: Option<(RECT, AvailableZone)>,
    params: TaskbarParams,
}

impl GeometryManager {
    pub fn new(params: TaskbarParams) -> Self {
        Self {
            dpi: DpiScale(1.0),
            last_rect: None,
            last_column_count: None,
            last_window_width: None,
            last_zone: None,
            params,
        }
    }

    /// 从全局 CONFIG 读取最新配置并更新实例（清缓存）。
    pub fn sync_from_global(&mut self) {
        self.params = current_params();
        self.invalidate_cache();
    }

    /// 更新 DPI 缓存（paging_metrics / reposition 入口调用）。
    pub fn update_dpi(&mut self, hwnd: Option<HWND>) {
        self.dpi = DpiScale::from_hwnd(hwnd);
    }

    pub fn dpi(&self) -> DpiScale {
        self.dpi
    }

    pub fn params(&self) -> &TaskbarParams {
        &self.params
    }

    /// 清空所有探测/定位缓存，强制下次重新探测与 SetWindowPos。
    pub fn invalidate_cache(&mut self) {
        self.last_rect = None;
        self.last_column_count = None;
        self.last_window_width = None;
        self.last_zone = None;
    }

    /// 返回上次 reposition 的列数。WAKE Dirty 分支用此判断列数是否变化。
    pub fn last_column_count(&self) -> Option<usize> {
        self.last_column_count
    }

    /// 返回上次 reposition 的窗口宽度。
    pub fn last_window_width(&self) -> Option<i32> {
        self.last_window_width
    }

    /// 返回上次 reposition 的窗口位置 (left, top)。
    /// Compositor.present 需要此位置传给 UpdateLayeredWindow 的 pptDst。
    pub fn last_position(&self) -> Option<(i32, i32)> {
        self.last_rect.map(|r| (r.left, r.top))
    }

    /// 探测本轮排版/定位所需的几何输入。
    ///
    /// 只读一次任务栏控件边界；探测失败时：
    ///   1) 任务栏 rect 未变且存在上次成功值 → 沿用（打日志）；
    ///   2) 否则返回 None（上层隐藏窗口，绝不盲目压任务栏按钮）。
    pub fn paging_metrics(&mut self, hwnd: Option<HWND>) -> Option<PagingMetrics> {
        self.update_dpi(hwnd);
        let (taskbar_hwnd, taskbar_rect) = find_taskbar_and_rect()?;
        let sp = self.params.scaled(self.dpi);
        let edge = get_taskbar_edge(taskbar_hwnd, &taskbar_rect);

        // 竖向任务栏暂不支持（可用区模型只覆盖水平空段）。
        if edge != ABE_TOP && edge != ABE_BOTTOM {
            eprintln!("[geometry] 竖向任务栏暂不支持，隐藏监控窗口");
            return None;
        }

        let zone = match available_zone(self.params.position_mode, taskbar_hwnd, sp.tray_gap) {
            Some(zone) => {
                self.last_zone = Some((taskbar_rect, zone));
                zone
            }
            None => match self.last_zone {
                Some((last_rect, zone)) if rect_eq(&last_rect, &taskbar_rect) => {
                    eprintln!("[geometry] 可用区探测失败，沿用上次成功值 {:?}", zone);
                    zone
                }
                _ => {
                    eprintln!("[geometry] 可用区探测失败且无历史值，隐藏监控窗口");
                    return None;
                }
            },
        };

        Some(PagingMetrics {
            taskbar_rect,
            edge,
            zone,
            cell_w: sp.cell_width,
            cell_gap: sp.cell_gap_x,
            gutter: self.dpi.scale(ARROW_GUTTER_LOGICAL),
        })
    }

    /// 重新定位窗口（500ms 定时器 / 系统事件触发）。
    ///
    /// 全屏检测 → 隐藏；窗口宽度为 0 或超出可用区 → 隐藏（安全阀）。
    /// 否则把 x 夹在可用区内，与缓存比对，变化才 SetWindowPos。
    ///
    /// Z 序策略：
    ///   monitor 创建时已带 WS_EX_TOPMOST（见 monitor/mod.rs 的 CreateWindowExW），
    ///   与系统任务栏同在 TOPMOST 层。但 TranslucentTb/Win11 任务栏在切换窗口时
    ///   会主动 SetWindowPos 提升自己到 TOPMOST 顶部，导致 monitor 被盖住。
    ///   仅在 Z 序被破坏（上方有窗口）时才调 SetWindowPos(HWND_TOP) 修复，
    ///   避免每 500ms 盲目调用触发 DWM 重绘导致闪烁。
    ///
    /// 返回值：Some((w, h)) = 窗口尺寸有变化，调用方必须调 renderer.resize 重建 DIB，
    /// 否则 present() 中 UpdateLayeredWindow(psize=旧DIB尺寸) 会把窗口尺寸改回去。
    /// None = 尺寸没变（或隐藏），不需要 resize。
    pub unsafe fn reposition(
        &mut self,
        hwnd: HWND,
        metrics: &PagingMetrics,
        window_width: i32,
        column_count: usize,
    ) -> Option<(u32, u32)> {
        if is_fullscreen_active(hwnd) {
            let _ = ShowWindow(hwnd, SW_HIDE);
            self.last_rect = None;
            self.last_column_count = None;
            self.last_window_width = None;
            return None;
        }

        // 安全阀：无可显示内容 / 窗口比可用区还宽 → 隐藏，绝不挤进任务栏按钮。
        if window_width <= 0 || window_width > metrics.avail() {
            if window_width > metrics.avail() {
                eprintln!(
                    "[geometry] 窗口宽度 {} 超出可用区 {}，隐藏监控窗口",
                    window_width,
                    metrics.avail()
                );
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
            self.last_rect = None;
            self.last_column_count = Some(column_count);
            self.last_window_width = Some(window_width);
            return None;
        }

        let sp = self.params.scaled(self.dpi);
        let h = (metrics.taskbar_rect.bottom - metrics.taskbar_rect.top) - sp.window_height_offset;
        let (x, y) = target_position(sp, metrics, window_width, h);
        self.last_column_count = Some(column_count);
        self.last_window_width = Some(window_width);
        let new_rect = RECT { left: x, top: y, right: x + window_width, bottom: y + h };

        // ★ 位置迟滞：rect 变化小于阈值时不触发 reposition。
        // 原因：任务栏图标区（MSTaskSwWClass）的 rect 会在窗口增删时抖动
        // （例如 Tauri 主窗口打开/关闭、Ctrl+D 显示桌面时多个窗口在任务栏增删），
        // 导致 monitor 位置反复横跳 → 视觉闪烁。
        // 阈值 8px：吸收图标区微小抖动，同时不影响用户切换 PositionMode 时的明显位移。
        const POSITION_HYSTERESIS: i32 = 8;
        let need_update = match self.last_rect {
            Some(old) => {
                let dx = (old.left - new_rect.left).abs();
                let dy = (old.top - new_rect.top).abs();
                let dw = (old.right - old.left - (new_rect.right - new_rect.left)).abs();
                let dh = (old.bottom - old.top - (new_rect.bottom - new_rect.top)).abs();
                dx > POSITION_HYSTERESIS || dy > POSITION_HYSTERESIS
                    || dw > POSITION_HYSTERESIS || dh > POSITION_HYSTERESIS
            }
            None => true,
        };

        if need_update {
            self.last_rect = Some(new_rect);
            // HWND_TOP：同层内排到顶部。窗口已是 TOPMOST（创建时设置），
            // 不需要 HWND_TOPMOST 强制提升，避免与 Explorer 竞争。
            let _ = SetWindowPos(hwnd, HWND_TOP, x, y, window_width, h, SWP_NOACTIVATE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Some((window_width as u32, h as u32))
        } else {
            // rect 没变：检查 Z 序是否被破坏（上方有窗口）。
            // monitor 带 WS_EX_TOPMOST，正常在 TOPMOST 层顶部（无前驱窗口）。
            // TranslucentTb/Win11 任务栏切换窗口时会主动提升自己，导致 monitor 被盖住。
            // 仅在 Z 序被破坏时才调 SetWindowPos 修复，避免盲目调用导致闪烁。
            let need_z_fix = unsafe {
                let prev = GetWindow(hwnd, GW_HWNDPREV);
                prev.0 != 0
            };
            if need_z_fix {
                let _ = SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
            }
            None
        }
    }

    /// 创建窗口时计算初始位置（不持有 last_rect，不调 SetWindowPos）。
    ///
    /// `window_width` 必须已经由排版层按可用区容量约束算好，避免先创建超宽窗口再缩回。
    pub fn initial_rect(
        &mut self,
        metrics: Option<&PagingMetrics>,
        window_width: i32,
        column_count: usize,
    ) -> (i32, i32, i32, i32) {
        self.last_column_count = Some(column_count);
        match metrics {
            Some(metrics) => {
                let sp = self.params.scaled(self.dpi);
                let h = (metrics.taskbar_rect.bottom - metrics.taskbar_rect.top) - sp.window_height_offset;
                let w = window_width.max(1).min(metrics.avail().max(1));
                let (x, y) = target_position(sp, metrics, w, h);
                (x, y, w, h)
            }
            None => self.fallback_rect(window_width),
        }
    }

    /// Fallback 定位：窗口所在屏幕右下角（多显示器安全）。
    /// 无任务栏信息时不再使用「右端 − 200」的盲目偏移。
    fn fallback_rect(&self, window_width: i32) -> (i32, i32, i32, i32) {
        let sp = self.params.scaled(self.dpi);
        let (screen_w, screen_h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let h = FALLBACK_TASKBAR_HEIGHT - sp.window_height_offset;
        let w = window_width.max(1);
        let base_x = screen_w - w - sp.tray_gap;
        let base_y = screen_h - h;
        (base_x + sp.window_x_offset, base_y + sp.window_y_offset, w, h)
    }
}

/// 计算窗口在可用区内的最终坐标。
///
/// x = zone.right - w（右对齐），先夹紧到可用区，再附加 window_x_offset，
/// 附加后再次夹紧——保证任何配置都不会突破边界。
fn target_position(sp: ScaledParams, metrics: &PagingMetrics, w: i32, h: i32) -> (i32, i32) {
    let zone = metrics.zone;
    let right_limit = zone.right - w;
    let base_x = right_limit.max(zone.left);
    let x_with_offset = base_x + sp.window_x_offset;
    let x = x_with_offset.clamp(zone.left, right_limit);
    let y = match metrics.edge {
        ABE_TOP => metrics.taskbar_rect.bottom - h + sp.window_y_offset,
        _ => metrics.taskbar_rect.top + sp.window_y_offset,
    };
    (x, y)
}

fn rect_eq(a: &RECT, b: &RECT) -> bool {
    a.left == b.left && a.top == b.top && a.right == b.right && a.bottom == b.bottom
}

// ---------------------------------------------------------------------
//  窗口类注册
// ---------------------------------------------------------------------
pub unsafe fn create_window_class(hinstance: HINSTANCE) -> u16 {
    let wc = WNDCLASSW {
        // CS_DBLCLKS：为将来双击交互预留能力（本期不使用）。
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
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

// ---------------------------------------------------------------------
//  Z 序管理
//  ---------------------------------------------------------------------
//  见 GeometryManager::reposition 的说明。
// ---------------------------------------------------------------------

// ---------------------------------------------------------------------
//  全屏检测（多显示器安全）
//  ---------------------------------------------------------------------

/// 检测前台窗口是否全屏盖满它所在显示器（而非仅主屏）。
///
/// 多显示器场景：副屏全屏游戏不应导致主屏的 monitor 窗口被隐藏。
/// 用 MonitorFromWindow 分别取前台窗口和 monitor 窗口所在显示器，
/// 仅当两者在同一显示器且前台盖满该屏幕时才判定为全屏。
///
/// 排除项（不视为全屏应用）：
///   1. class name 为 Progman / WorkerW / Shell_TrayWnd（桌面 / 任务栏）
///   2. 前台窗口所属进程为 explorer.exe（显示桌面 / 文件资源管理器等）
///      ★ 关键：Win+D / Ctrl+D 显示桌面时，系统会发多次 EVENT_SYSTEM_FOREGROUND，
///      第一次的过渡窗口可能不是 Progman/WorkerW，但它的 rect 盖满屏幕会导致误判。
///      通过进程名检查彻底排除 explorer 的所有窗口。
pub fn is_fullscreen_active(monitor_hwnd: HWND) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0 == 0 {
            return false;
        }

        // 1. 排除桌面和任务栏（class name 检查）
        let mut class_name = [0u16; 64];
        let len = GetClassNameW(fg, &mut class_name);
        if len > 0 {
            let name = String::from_utf16_lossy(&class_name[..len as usize]);
            if name == "Progman" || name == "WorkerW" || name == "Shell_TrayWnd" {
                return false;
            }
        }

        // 2. 排除 explorer.exe 进程的所有窗口
        if is_explorer_process(fg) {
            return false;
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

/// 检查窗口所属进程是否为 explorer.exe。
///
/// 用于 is_fullscreen_active：排除 explorer 的所有窗口（显示桌面 / 文件资源管理器等），
/// 避免 Win+D 显示桌面时的过渡窗口被误判为全屏应用。
///
/// 实现：GetWindowThreadProcessId → OpenProcess → QueryFullProcessImageNameW
/// 比较 exe 路径结尾是否为 "explorer.exe"（不区分大小写）。
fn is_explorer_process(hwnd: HWND) -> bool {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return false;
        }

        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(_) => return false,
        };

        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_FORMAT(0), PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(handle);

        if ok.is_err() || len == 0 {
            return false;
        }

        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.to_ascii_lowercase().ends_with("explorer.exe")
    }
}
