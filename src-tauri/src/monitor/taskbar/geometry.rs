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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::monitor;
use crate::monitor::taskbar::engine::layout::ARROW_GUTTER_LOGICAL;
use crate::monitor::taskbar::positioning::{anchor_debug_enabled, available_zone, invalidate_uia_cache, AvailableZone};
use crate::monitor::trace;

// ---------------------------------------------------------------------
//  常量
//  ---------------------------------------------------------------------
const ABE_LEFT: u32 = 0;
const ABE_TOP: u32 = 1;
const ABE_RIGHT: u32 = 2;
const ABE_BOTTOM: u32 = 3;

const FALLBACK_TASKBAR_HEIGHT: i32 = 48;

/// 全屏几何比对的边缘容差（物理像素）。
///
/// 只用于吸收 DPI 缩放下的取整误差；任务栏高度（数十像素）远大于它，
/// 普通最大化窗口的底边不会被误判成「盖满整屏」。
const FULLSCREEN_EDGE_TOLERANCE: i32 = 2;

/// Z 序修复的最小间隔（毫秒）。
///
/// 任务栏在切换窗口/图标 reflow 时会多次提升自身；如果不加间隔，
/// 每收到一个事件就 SetWindowPos 会造成 DWM 重绘闪烁。
/// 500ms 与旧版重定位定时器同量级：一次修复足以覆盖一轮任务栏动画，
/// 又不会在动画的每一帧重复调用。
const Z_FIX_MIN_INTERVAL_MS: u64 = 500;

/// 事件驱动即时重置顶的最小间隔（毫秒）。
///
/// 与上面的兜底限频分开：兜底看门狗可以慢，但「用户点了开始菜单 / Alt-Tab 后
/// 任务栏被抬到我们上面」必须当场修，否则用户会看到一层半透明底板压住文字。
/// 120ms 足以吸收一次事件风暴（同一轮 Explorer 动画里的连续 REORDER），
/// 又远低于人眼能感知的「卡一下」。
///
/// ★ 被限频丢弃的事件不会丢逻辑：`ensure_above_taskbar` 每次都会先排一组
///   短突发复检（见 `Z_VERIFY_DELAYS_MS`），由它以「只在被压下去时才补」的方式执行。
const Z_FIX_EVENT_MIN_INTERVAL_MS: u64 = 120;

/// 事件后的复检延迟（毫秒）。
///
/// 点任务栏按钮时 Explorer 先激活 Shell_TrayWnd、再激活目标窗口，两次前台事件
/// 间隔常 <120ms；第二次会被上面的限频丢弃。而任务栏往往在我们第一次置顶
/// **之后**才把自己抬到 TOPMOST 层顶端，那时已无事件到达。
///
/// 只覆盖到 250ms 不够：开始菜单的展开 + 内容加载动画通常持续数百毫秒，
/// 任务栏在动画**收尾**时的那次抬升可能落在 250ms 之后（实测本机在 30ms 内就有
/// 一次抬升，真机冷启动时更晚），此后既无前台事件也无任务栏事件，就只剩 5s
/// 看门狗兜底——这正是「点开始菜单后被压住、要等心跳才回来」的成因。
/// 因此把收敛窗口拉到 1.2s，按 30/100/250/500/800/1200ms 各确认一次。
const Z_VERIFY_DELAYS_MS: [u64; 6] = [30, 100, 250, 500, 800, 1200];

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
    /// 任务栏窗口（Z 序定位需要知道「谁在任务栏之上」）。
    pub taskbar_hwnd: HWND,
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
    /// 上次 reposition 的窗口宽度（物理像素）。宽度是分页的唯一结果：
    /// 宽度变化才需要重新定位（翻页不改变宽度，因此只 render_only）。
    last_window_width: Option<i32>,
    /// 上次探测成功的可用区（连同当时的任务栏 rect）。探测失败时用于降级。
    last_zone: Option<(RECT, AvailableZone)>,
    /// 上次探测到的任务栏 HWND。
    /// TranslucentTB / Explorer 重启可能让 Shell_TrayWnd 被替换成新 HWND；
    /// 一旦变化就必须让 UIA 缓存与可用区缓存失效，否则会一直用旧窗口的几何。
    last_taskbar_hwnd: Option<HWND>,
    /// `paging_metrics` 因任务栏不可用（隐藏/自动隐藏收起）返回 None 时记录原因，
    /// 上层据此区分「必须隐藏」与「瞬时探测失败（保持现状）」。
    pending_hide_reason: Option<&'static str>,
    /// 上次主动提升 Z 序的时间（用于 Z_FIX_MIN_INTERVAL_MS 限频）。
    last_z_fix: Option<Instant>,
    /// 累计执行 Z 序重置的次数（事件即时修复 + 兜底），供日志量化「实际动了几次」。
    z_fix_total: u64,
    /// 已排定的复检窗口结束时间：窗口内不再重复排新线程（一次事件风暴一组复检）。
    z_verify_until: Option<Instant>,
    /// 「右键菜单打开期间暂停置顶」标记，与 `schedule_z_verify` 的复检线程共享。
    ///
    /// 实测（Win11）：系统菜单窗口 class=#32768、带 WS_EX_TOPMOST，但被系统插在
    /// 监控条（同为 TOPMOST）之下（menu z=12 / monitor z=11）。菜单打开期间任何
    /// 一次 SetWindowPos(HWND_TOPMOST) 都会把监控条重新抬到菜单前面，因此
    /// 这段时间立即置顶与延迟复检全部让路，关闭后由调用方补一次校正。
    z_pause: Arc<AtomicBool>,
    params: TaskbarParams,
}

impl GeometryManager {
    pub fn new(params: TaskbarParams) -> Self {
        Self {
            dpi: DpiScale(1.0),
            last_rect: None,
            last_window_width: None,
            last_zone: None,
            last_taskbar_hwnd: None,
            pending_hide_reason: None,
            last_z_fix: None,
            z_fix_total: 0,
            z_verify_until: None,
            z_pause: Arc::new(AtomicBool::new(false)),
            params,
        }
    }

    /// 暂停/恢复全部置顶维护（右键菜单打开期间调用）。
    pub fn set_z_paused(&self, paused: bool) {
        self.z_pause.store(paused, Ordering::Relaxed);
    }

    fn z_paused(&self) -> bool {
        self.z_pause.load(Ordering::Relaxed)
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

    /// 清空定位缓存，强制下次重新探测与 SetWindowPos。
    ///
    /// ★ 只清 `last_rect`（「下一次必须 SetWindowPos」），保留：
    ///   - `last_zone`：探测失败时的同 rect 兜底值。任务栏事件
    ///     （含 TranslucentTB / Explorer 重启引起的高频事件）会频繁调用本函数，
    ///     若把兜底值一起清掉，探测恰好在图标 reflow 瞬间失败就会无可用区可退，
    ///     触发隐藏；事件持续到来时表现为「藏起来再也出不来」。
    ///   - `last_window_width`：它是「窗口当前真实宽度」，清掉它不会改变屏幕上的
    ///     窗口，却会让上层误判为「从未成功定位过」，从而在探测瞬时失败时隐藏窗口。
    /// 陈旧区间的风险由 `paging_metrics` 里的 taskbar rect / HWND 比对拦住。
    pub fn invalidate_cache(&mut self) {
        self.last_rect = None;
    }

    /// 返回上次 reposition 的窗口宽度。
    pub fn last_window_width(&self) -> Option<i32> {
        self.last_window_width
    }

    /// 取出「必须隐藏」的原因（任务栏隐藏 / 自动隐藏收起）。取走后清空。
    pub fn take_hide_reason(&mut self) -> Option<&'static str> {
        self.pending_hide_reason.take()
    }

    /// 排一组「事件后短期复检」。
    ///
    /// 为什么需要它：点任务栏按钮/开始菜单时，Explorer 的激活与动画流程比前台事件
    /// 晚几十到几百毫秒；我们的置顶可能落在它抬升**之前**（`Z_FIX_EVENT_MIN_INTERVAL_MS`
    /// 又会丢弃紧邻的第二次前台事件），之后不再有任何事件到达，用户就会看到任务栏
    /// 半透明底板压在文字上直到下一次事件/看门狗。
    ///
    /// 复检只在 `below_taskbar` 为真（确实被压到任务栏下面）时才补 `SetWindowPos`，
    /// 因此不会在 IME/通知 toast 之上反复抢层。一次事件风暴只排一组
    /// （去重窗口 = `Z_VERIFY_DELAYS_MS` 的跨度，即 1.2s，最多一条存活线程）。
    ///
    /// 用独立短线程而不是 `SetTimer`：复检不读写 GeometryManager 状态，
    /// 也不需要再给 monitor 线程加定时器消息（500ms 空转重绘刚被移除）。
    fn schedule_z_verify(&mut self, hwnd: HWND) {
        let now = Instant::now();
        if self.z_verify_until.map_or(false, |t| now < t) {
            return;
        }
        let Some(taskbar) = self.last_taskbar_hwnd.filter(|t| unsafe { IsWindow(*t).as_bool() }) else {
            return;
        };
        let span = *Z_VERIFY_DELAYS_MS.last().unwrap_or(&0);
        self.z_verify_until = Some(now + Duration::from_millis(span));
        let pause = self.z_pause.clone();
        std::thread::spawn(move || {
            let mut prev = 0u64;
            for delay in Z_VERIFY_DELAYS_MS {
                std::thread::sleep(Duration::from_millis(delay - prev));
                prev = delay;
                unsafe {
                    // 右键菜单打开期间：任何置顶都会把菜单重新压到监控条下面，
                    // 复检整体跳过（菜单关闭后由调用方补一次校正）。
                    if pause.load(Ordering::Relaxed) {
                        continue;
                    }
                    // 窗口/任务栏可能已被销毁（退出、Explorer 重启、显示器切换）。
                    if !IsWindow(hwnd).as_bool() || !IsWindow(taskbar).as_bool() {
                        return;
                    }
                    // 全屏期间跳过补置顶：此时窗口通常已隐藏，抬升会把它插到
                    // 全屏应用之上，干扰独占全屏/直通翻转（trace 实测发生过）。
                    if is_fullscreen_active(hwnd) {
                        continue;
                    }
                    if !trace::below_taskbar(hwnd, taskbar) {
                        continue;
                    }
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOSENDCHANGING,
                    );
                    if trace::enabled() {
                        trace::log_change(
                            "zverify",
                            &format!("delay={} tb={}", delay, taskbar.0),
                            &format!(
                                "reason=verify delay={} tb={} {} {}",
                                delay,
                                taskbar.0,
                                trace::self_state(hwnd),
                                trace::z_snapshot(hwnd, taskbar)
                            ),
                        );
                    }
                }
            }
        });
    }

    /// 事件驱动的即时重置顶。
    ///
    /// 触发来源：前台窗口变化（点开始菜单 / 点任务栏按钮 / Alt-Tab）与任务栏
    /// REORDER/SHOW/HIDE。被激活的任务栏会被系统抬到 TOPMOST 层顶部，
    /// 光有 `WS_EX_TOPMOST`（只保证「在置顶层」）不够，band 内顺序仍会被刷新；
    /// 兜底看门狗是 5s 周期，期间用户就会看到任务栏半透明底板压住文字。
    ///
    /// 这里用 `HWND_TOPMOST`（置顶层的**最上面**），而不是「插到任务栏前驱下方」：
    /// 任务栏的 owner 链上常年挂着 ThumbnailDeviceHelperWnd / XamlExplorerHostIslandWindow
    /// 这类「永远在 owner 之上」的辅助窗口，插在它们与任务栏之间会被系统强行挪回，
    /// 实测 `SetWindowPos` 返回 TRUE 但 Z 序完全不变（见报告证据）。只有置顶带顶端可靠。
    ///
    /// 返回 true = 本次确实执行了 SetWindowPos。
    pub unsafe fn ensure_above_taskbar(&mut self, hwnd: HWND) -> bool {
        // 菜单打开期间整体让路：菜单虽带 WS_EX_TOPMOST，但初始 Z 序低于监控条，
        // 任何置顶都会让它重新被盖住。复检线程同样看这个标记。
        if self.z_paused() {
            return false;
        }
        // ★ 先排复检：即使本次被下面的 120ms 限频丢弃，trailing 也会在
        //   30/100/250/500/800/1200ms 各确认一次并补置顶，不会出现
        //   「抢早 → 被压下 → 无事件可救」的窗口期（开始菜单动画收尾的抬升
        //   常在 250ms 之后，短窗口覆盖不到）。
        self.schedule_z_verify(hwnd);
        if self
            .last_z_fix
            .map_or(false, |t| t.elapsed() < Duration::from_millis(Z_FIX_EVENT_MIN_INTERVAL_MS))
        {
            return false;
        }
        let taskbar = self.last_taskbar_hwnd.filter(|t| IsWindow(*t).as_bool());
        // 跟踪关闭时不要生成 z_snapshot / self_state：它们要多次 GetWindow + 分配 String，
        // 而这条路径由前台切换和任务栏事件驱动（最多 8 次/秒），属于纯浪费。
        let tracing = trace::enabled();
        let before = if tracing { taskbar.map(|tb| trace::z_snapshot(hwnd, tb)).unwrap_or_default() } else { String::new() };
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOSENDCHANGING,
        );
        self.last_z_fix = Some(Instant::now());
        self.z_fix_total += 1;
        if tracing {
            let after = taskbar.map(|tb| trace::z_snapshot(hwnd, tb)).unwrap_or_default();
            // key 里带计数：zfix 不做状态去重，每次都写一行。
            // 调用频率已被 Z_FIX_EVENT_MIN_INTERVAL_MS 硬限到 ≤8 行/秒，
            // 排障时需要看到「每一次事件都真的置顶了」，而不是被去重合并。
            trace::log_change(
                "zfix",
                &format!("reason=event taskbar={} n={}", taskbar.map(|t| t.0).unwrap_or(0), self.z_fix_total),
                &format!(
                    "reason=event target=HWND_TOPMOST zfix_total={} before=[{}] after=[{}] {}",
                    self.z_fix_total,
                    before,
                    after,
                    trace::self_state(hwnd)
                ),
            );
        }
        true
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
        self.pending_hide_reason = None;
        let (taskbar_hwnd, taskbar_rect) = find_taskbar_and_rect()?;

        // ★ 任务栏窗口被替换（Explorer 重启 / TranslucentTB 重新挂钩）时，
        // 旧 HWND 上的缓存几何/UIA 元素全部失效。这里按 HWND 变化主动清缓存，
        // 而不是只比 rect：矩形相同但窗口已换的情况（TranslucentTB 重启最常见）
        // 只看 rect 永远发现不了。
        if self.last_taskbar_hwnd != Some(taskbar_hwnd) {
            if self.last_taskbar_hwnd.is_some() {
                eprintln!(
                    "[geometry] 任务栏窗口变化 {:?} -> {:?}，清空几何/UIA 缓存",
                    self.last_taskbar_hwnd.map(|h| h.0),
                    taskbar_hwnd.0
                );
            }
            self.last_zone = None;
            invalidate_uia_cache();
            self.last_taskbar_hwnd = Some(taskbar_hwnd);
        }

        // 任务栏不可用（隐藏 / 自动隐藏已收起）→ 隐藏监控条，并记录原因。
        // 这是「物理不可能」的一类：任务栏本身不在屏幕上，监控条没有贴靠对象。
        if let Some(reason) = taskbar_unavailable_reason(taskbar_hwnd, &taskbar_rect) {
            self.pending_hide_reason = Some(reason);
            if trace::enabled() {
                trace::log_change(
                    "hide",
                    &format!("reason={}", reason),
                    &format!(
                        "reason={} taskbar_hwnd={} taskbar={} monitor={}",
                        reason,
                        taskbar_hwnd.0,
                        trace::rect_str(&taskbar_rect),
                        taskbar_monitor_rect(taskbar_hwnd)
                            .map(|r| trace::rect_str(&r))
                            .unwrap_or_else(|| "<none>".to_string())
                    ),
                );
            }
            return None;
        }

        let sp = self.params.scaled(self.dpi);
        let edge = get_taskbar_edge(taskbar_hwnd, &taskbar_rect);

        // 竖向任务栏暂不支持（可用区模型只覆盖水平空段）。
        if edge != ABE_TOP && edge != ABE_BOTTOM {
            eprintln!("[geometry] 竖向任务栏暂不支持，隐藏监控窗口");
            return None;
        }

        let zone = match available_zone(self.params.position_mode, taskbar_hwnd, &taskbar_rect, sp.tray_gap) {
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
            taskbar_hwnd,
            taskbar_rect,
            edge,
            zone,
            cell_w: sp.cell_width,
            cell_gap: sp.cell_gap_x,
            gutter: self.dpi.scale(ARROW_GUTTER_LOGICAL),
        })
    }

    /// 重新定位窗口（任务栏事件 / 系统事件 / 5s 看门狗触发）。
    ///
    /// 全屏检测 → 隐藏；窗口宽度为 0 或超出可用区 → 隐藏（安全阀）。
    /// 否则把 x 夹在可用区内，与缓存比对，变化才 SetWindowPos。
    ///
    /// Z 序策略：
    ///   monitor 创建时已带 WS_EX_TOPMOST（见 monitor/mod.rs 的 CreateWindowExW），
    ///   与系统任务栏同在 TOPMOST 层。但 TranslucentTb/Win11 任务栏在切换窗口时
    ///   会主动 SetWindowPos 提升自己到 TOPMOST 顶部，导致 monitor 被盖住。
    ///
    ///   ★ Z 序不变量：monitor 紧贴 Shell_TrayWnd 之上，且在任何其它置顶窗口
    ///     （通知 toast、IME、TranslucentTB 等第三方工具）之下。
    ///     旧逻辑「prev != 0 就抬到 TOPMOST 顶部」会把 monitor 盖到 toast 上；
    ///     而「只在 prev 是任务栏时才抬」在任务栏被第三方工具反复置顶、且
    ///     prev 恰好是 IME 时，会让 monitor 永久停在任务栏下面（=看不见）。
    ///     现在统一以「任务栏的前驱」为插入点，既不会盖住 toast，也保证每次
    ///     reposition 都把 monitor 压回任务栏上方；纯 Z 序修复限频防抖。
    ///
    /// 返回值：Some((w, h)) = 窗口尺寸有变化，调用方必须调 renderer.resize 重建 DIB，
    /// 否则 present() 中 UpdateLayeredWindow(psize=旧DIB尺寸) 会把窗口尺寸改回去。
    /// None = 尺寸没变（或隐藏），不需要 resize。
    pub unsafe fn reposition(&mut self, hwnd: HWND, metrics: &PagingMetrics, window_width: i32) -> Option<(u32, u32)> {
        if is_fullscreen_active(hwnd) {
            let _ = ShowWindow(hwnd, SW_HIDE);
            self.last_rect = None;
            self.last_window_width = None;
            if trace::enabled() {
                trace::log_change(
                    "hide",
                    "reason=fullscreen",
                    &format!("reason=fullscreen {} {}", trace::self_state(hwnd), trace::z_snapshot(hwnd, metrics.taskbar_hwnd)),
                );
            }
            return None;
        }

        // 菜单打开期间不定位也不动 Z 序（全屏门控已在上面优先处理）。
        // 此处由所有自动路径（看门狗 / 任务栏事件 / 内容刷新）共用，
        // 因此只在这一处拦截就能覆盖全部 SetWindowPos 调用。
        if self.z_paused() {
            return None;
        }

        // 安全阀：无内容 / 窗口比可用区还宽 → 隐藏。
        // 排版层保证「容量 ≥ 1 列」时 width ≤ avail，因此 width-gt-avail 只可能是
        // 探测值与排版值不同源；记录原因便于事后定位，不做静默 max(0) 贴屏幕最左。
        if window_width <= 0 || window_width > metrics.avail() {
            let reason = if window_width <= 0 { "width-zero" } else { "width-gt-avail" };
            if window_width > metrics.avail() {
                eprintln!(
                    "[geometry] 窗口宽度 {} 超出可用区 {}，隐藏监控窗口",
                    window_width,
                    metrics.avail()
                );
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
            self.last_rect = None;
            self.last_window_width = Some(window_width);
            if trace::enabled() {
                trace::log_change(
                    "hide",
                    &format!("reason={} width={} avail={}", reason, window_width, metrics.avail()),
                    &format!(
                        "reason={} width={} avail={} zone=[{},{}] {} {}",
                        reason,
                        window_width,
                        metrics.avail(),
                        metrics.zone.left,
                        metrics.zone.right,
                        trace::self_state(hwnd),
                        trace::z_snapshot(hwnd, metrics.taskbar_hwnd)
                    ),
                );
            }
            return None;
        }

        let sp = self.params.scaled(self.dpi);
        let h = (metrics.taskbar_rect.bottom - metrics.taskbar_rect.top) - sp.window_height_offset;
        let (x, y) = target_position(sp, metrics, window_width, h);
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
            // ★ Z 序不变量：monitor 位于 TOPMOST 层顶端，才能稳定压在 Shell_TrayWnd 之上。
            // 不能用「任务栏前驱」作为插入点：任务栏 owner 链上的辅助窗口
            // （ThumbnailDeviceHelperWnd / XamlExplorerHostIslandWindow 等）被系统强制
            // 留在 owner 之上，插到它们与任务栏之间会被静默挪回（SetWindowPos 返回 TRUE
            // 但 Z 序不变）。事件驱动的即时修复见 ensure_above_taskbar。
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                window_width,
                h,
                SWP_NOACTIVATE | SWP_NOSENDCHANGING,
            );
            self.last_z_fix = Some(Instant::now());
            self.z_fix_total += 1;
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            // 任务栏事件（图标 reflow / Start 动画）同样可能在我们定位之后才抬升，
            // 排一组复检收敛，避免只剩 5s 看门狗兜底。
            self.schedule_z_verify(hwnd);
            if anchor_debug_enabled() {
                eprintln!(
                    "[anchor] final x={} y={} w={} h={} mode={:?} zone=[{},{}] avail={}",
                    x,
                    y,
                    window_width,
                    h,
                    self.params.position_mode,
                    metrics.zone.left,
                    metrics.zone.right,
                    metrics.avail()
                );
            }
            if trace::enabled() {
                trace::log_change(
                    "show",
                    &format!("x={} y={} w={} h={}", x, y, window_width, h),
                    &format!(
                        "reason=reposition zfix_total={} x={} y={} w={} h={} mode={:?} zone=[{},{}] avail={} {} {}",
                        self.z_fix_total,
                        x,
                        y,
                        window_width,
                        h,
                        self.params.position_mode,
                        metrics.zone.left,
                        metrics.zone.right,
                        metrics.avail(),
                        trace::self_state(hwnd),
                        trace::z_snapshot(hwnd, metrics.taskbar_hwnd)
                    ),
                );
            }
            Some((window_width as u32, h as u32))
        } else {
            // ★ rect 没变但窗口实际处于隐藏状态：用户在监控条右键菜单选「隐藏监控条」
            //   后从托盘「显示监控条」恢复时，几何缓存里的 rect 仍然有效，
            //   need_update=false 会完全跳过 ShowWindow，窗口再也显示不出来
            //   （实测：托盘消息后 visible=false、rect 不变）。只要几何与可用区
            //   都有效（能走到这里），就应该补一次显示并重新置顶。
            let was_hidden = !IsWindowVisible(hwnd).as_bool();
            if was_hidden {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            // rect 没变：兜底看门狗也重新确认置顶（限频防抖），确保没有「藏起来不再出来」的窗口期。
            let need_z_fix = was_hidden
                || self.last_z_fix.map_or(true, |t| t.elapsed() >= Duration::from_millis(Z_FIX_MIN_INTERVAL_MS));
            if need_z_fix {
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOSENDCHANGING,
                );
                self.last_z_fix = Some(Instant::now());
                self.z_fix_total += 1;
            }
            // 位置没变也留一行状态（同 key 60s 心跳）：用于区分「主动隐藏」与
            // 「已 show 但被任务栏 / 第三方工具盖住」。
            if trace::enabled() {
                trace::log_change(
                    "state",
                    &format!("x={} w={} zfix={}", x, window_width, need_z_fix),
                    &format!(
                        "reason=no-change zfix_total={} x={} w={} zfix={} mode={:?} zone=[{},{}] avail={} {} {}",
                        self.z_fix_total,
                        x,
                        window_width,
                        need_z_fix,
                        self.params.position_mode,
                        metrics.zone.left,
                        metrics.zone.right,
                        metrics.avail(),
                        trace::self_state(hwnd),
                        trace::z_snapshot(hwnd, metrics.taskbar_hwnd)
                    ),
                );
            }
            None
        }
    }

    /// 创建窗口时计算初始位置（不持有 last_rect，不调 SetWindowPos）。
    ///
    /// `window_width` 必须已经由排版层按可用区容量约束算好，避免先创建超宽窗口再缩回。
    pub fn initial_rect(&mut self, metrics: Option<&PagingMetrics>, window_width: i32) -> (i32, i32, i32, i32) {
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
    // right_limit 不小于 zone.left：可用区为 0 宽时退化为贴左沿，
    // 但 0 宽区间在 reposition 的安全阀里已经隐藏窗口，不会真正上屏。
    let right_limit = (zone.right - w).max(zone.left);
    let base_x = right_limit;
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
        // 必须显式注册光标：hCursor 为 NULL 时，系统不会在鼠标进入窗口时重置光标，
        // 会沿用其它程序最后一次设置的光标（例如资源管理器启动程序时的"后台加载"转圈光标）。
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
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
//  任务栏不可用判定（隐藏的唯一合法原因之一）
// ---------------------------------------------------------------------

/// 任务栏自身不可见 / 自动隐藏已收起时返回 hide 原因。
///
/// 这是「物理不可能」的一类：任务栏不在屏幕上，监控条没有可贴靠的对象。
/// 自动隐藏开启但任务栏当前处于展开状态时仍照常显示——只有收起时才隐藏，
/// 避免用户悬浮任务栏时监控条仍悬在空白处。
fn taskbar_unavailable_reason(taskbar: HWND, taskbar_rect: &RECT) -> Option<&'static str> {
    unsafe {
        if !IsWindowVisible(taskbar).as_bool() {
            return Some("taskbar-hidden");
        }
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: taskbar,
            ..Default::default()
        };
        // ABM_GETSTATE 返回 ABS_AUTOHIDE(0x1) / ABS_ALWAYSONTOP(0x2)
        let state = SHAppBarMessage(ABM_GETSTATE, &mut abd) as u32;
        if state & ABS_AUTOHIDE == 0 {
            return None;
        }
        // 自动隐藏开启：只有任务栏确实已收起（与显示器可见交集不足自身高度一半）才隐藏。
        let monitor = taskbar_monitor_rect(taskbar)?;
        let dh = (taskbar_rect.bottom - taskbar_rect.top).max(1);
        let visible_h = (taskbar_rect.bottom.min(monitor.bottom) - taskbar_rect.top.max(monitor.top)).max(0);
        if visible_h * 2 < dh {
            return Some("taskbar-autohide");
        }
        None
    }
}

/// 窗口所在显示器的 rcMonitor（失败返回 None）。
fn taskbar_monitor_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mut info = MONITORINFO::default();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info).as_bool() {
            Some(info.rcMonitor)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------
//  Z 序管理
//  ---------------------------------------------------------------------
//  见 GeometryManager::ensure_above_taskbar 的说明：
//  monitor 一律抬到 TOPMOST 层顶端（HWND_TOPMOST）。任务栏 owner 链上的
//  辅助窗口会被系统强制留在 owner 之上，因此「插到任务栏前驱之下」并不可靠。
// ---------------------------------------------------------------------

// ---------------------------------------------------------------------
//  全屏检测（多显示器安全）
//  ---------------------------------------------------------------------

/// 检测前台窗口是否全屏盖满它所在显示器（而非仅主屏）。
///
/// 判定顺序（系统语义优先，几何只做二次校验）：
///   1. 排除桌面/任务栏类名与 explorer.exe 进程（Win+D 过渡窗口）。
///   2. 主判据 SHQueryUserNotificationState：QUNS_BUSY / QUNS_RUNNING_D3D_FULL_SCREEN /
///      QUNS_PRESENTATION_MODE 才算系统认为的「全屏/演示」状态。
///   3. 几何二次校验：前台与 monitor 在同一显示器，且前台**可见边界**
///      （DWM 扩展边框）盖满该屏 rcMonitor。
///
/// 关于最大化窗口：不再用 IsZoomed 直接排除。无边框最大化全屏（浏览器 F11、
/// 部分播放器）同样是 IsZoomed=true，但可见边界恰好等于 rcMonitor；普通最大化
/// 窗口的可见边界只到 rcWork（不含任务栏）。两者靠几何即可区分。
///
/// 多显示器场景：副屏全屏游戏不应导致主屏的 monitor 窗口被隐藏。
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

        // 3. 主判据：系统通知状态。只有这三种状态代表全屏/演示语义；
        //    QUNS_ACCEPTS_NOTIFICATIONS（普通窗口/最大化窗口）一律不隐藏。
        let shell_state = SHQueryUserNotificationState().unwrap_or(QUNS_ACCEPTS_NOTIFICATIONS);
        let shell_says_fullscreen = matches!(
            shell_state,
            QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE
        );
        if !shell_says_fullscreen {
            return false;
        }

        // 4. 取前台窗口的**可见边界**：优先 DWM 扩展边框，失败回退 GetWindowRect。
        //
        //    GetWindowRect 含 Win10/11 最大化窗口那圈 8px 不可见缩放边框，
        //    在 rcWork == rcMonitor 的显示器（无任务栏副屏 / 自动隐藏任务栏）上
        //    会让普通最大化窗口看起来盖满整屏；DWM 扩展边框只含可见部分，
        //    既能让无边框最大化全屏（IsZoomed=true 且盖满整屏）被正确识别，
        //    又不会把普通最大化窗口误判为全屏。
        let mut fg_rect = RECT::default();
        let dwm_rect_ok = DwmGetWindowAttribute(
            fg,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut fg_rect as *mut RECT as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        if !dwm_rect_ok {
            // DWM 不可用（合成关闭等）时退回 GetWindowRect，此时保留旧的
            // IsZoomed 排除，避免不可见边框在 rcWork == rcMonitor 的屏幕上误判。
            if GetWindowRect(fg, &mut fg_rect).is_err() || IsZoomed(fg).as_bool() {
                return false;
            }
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
        let geometric_fullscreen = if GetMonitorInfoW(fg_display, &mut info).as_bool() {
            let display = info.rcMonitor;
            // 容差吸收 DPI 取整误差；任务栏高度远大于它，
            // 普通最大化窗口的底边不会被误判成盖满整屏。
            fg_rect.left <= display.left + FULLSCREEN_EDGE_TOLERANCE
                && fg_rect.top <= display.top + FULLSCREEN_EDGE_TOLERANCE
                && fg_rect.right >= display.right - FULLSCREEN_EDGE_TOLERANCE
                && fg_rect.bottom >= display.bottom - FULLSCREEN_EDGE_TOLERANCE
        } else {
            false
        };

        if anchor_debug_enabled() {
            eprintln!(
                "[fullscreen] shell={:?} zoomed={} dwm={} geo={} fg=({},{})-({},{})",
                shell_state,
                IsZoomed(fg).as_bool(),
                dwm_rect_ok,
                geometric_fullscreen,
                fg_rect.left,
                fg_rect.top,
                fg_rect.right,
                fg_rect.bottom
            );
        }

        geometric_fullscreen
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
