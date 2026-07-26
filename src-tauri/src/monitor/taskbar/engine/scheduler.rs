// =====================================================================
//  taskbar/engine/scheduler.rs
//  ---------------------------------------------------------------------
//  渲染调度器：分离「数据更新」和「渲染刷新」。
//
//  == 为什么需要调度器？ ==
//  数据来源是多线程的：
//    - 采集线程（每秒）fetch_tiles → mark_dirty
//    - 插件 30fps → host_api request_redraw → mark_dirty
//    - 插件结构变化 → host_api request_layout_change → mark_layout_dirty
//    - Tauri 命令（用户改配置）→ mark_layout_dirty
//
//  如果每个数据源都直接触发渲染，会导致：
//    1. 多线程同时访问 D2D 资源（非线程安全）
//    2. 高频渲染（30fps 插件 + 1s 采集 = 每秒 30+ 次渲染）
//
//  == 解决方案 ==
//  数据源只做两件事：标记 dirty + PostMessageW(WAKE)。
//  monitor 线程收到 WAKE 后统一 consume → render。
//
//  == 帧合并（redraw_pending）==
//  插件 30fps 连续调 request_redraw 时，第一个 mark_dirty 发 WAKE，
//  后续 29 个 mark_dirty 发现 pending=true 就不发（CAS 合并）。
//  monitor 线程 consume() 时清 pending=false，下一帧才能再发 WAKE。
//  这样 monitor 线程渲染期间积压的 dirty 会在下个 WAKE 一次性消费，
//  不会每帧都 PostMessage（减少跨线程消息队列压力）。
// =====================================================================

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

// =====================================================================
//  RenderReason
// =====================================================================

/// 渲染原因：每次 render 都携带，用于日志。
///
/// 只有两个本质区别：布局变没变。布局变了要走全量重排（fetch+layout+reposition+render），
/// 没变就只 render。DPI/Resize/Display 变化本质上也是布局变化，统一归为 LayoutChanged。
#[derive(Debug, Clone)]
pub enum RenderReason {
    /// 定时器触发（500ms reposition timer）
    Timer,
    /// 布局结构变化（tile 增删 / grid 变化 / visible 变化 / metric 开关 / DPI / Resize / DisplayState）
    LayoutChanged,
    /// tile 内容变化（数值刷新 / 插件动画帧）
    Dirty,
}

impl std::fmt::Display for RenderReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timer => write!(f, "Timer"),
            Self::LayoutChanged => write!(f, "LayoutChanged"),
            Self::Dirty => write!(f, "Dirty"),
        }
    }
}

// =====================================================================
//  RenderScheduler
// =====================================================================

/// 渲染调度器：管理 dirty 标记 + 帧合并 + 唤醒 monitor 线程。
///
/// 全局单例（OnceLock），在 init_taskbar_monitor 中初始化。
/// - host_api 的 extern "C" 函数（插件线程）调用 mark_dirty / mark_layout_dirty
/// - window_proc（monitor 线程）调用 consume
/// - Tauri 命令线程调用 mark_layout_dirty
pub struct RenderScheduler {
    /// tile 内容变化（只需 render，不需 reposition）
    tiles_dirty: AtomicBool,
    /// 布局结构变化（需要 fetch + layout + reposition + render）
    layout_dirty: AtomicBool,
    /// 是否已有 WAKE 在 monitor 线程消息队列里待处理。
    /// true = 已 PostMessage 但尚未 consume，此时不再发新的 WAKE（帧合并）。
    redraw_pending: AtomicBool,
}

impl RenderScheduler {
    /// 标记 tile 内容变化（来自采集线程 / 插件 request_redraw）。
    /// 内部通过 redraw_pending CAS 避免重复 PostMessage。
    pub fn mark_dirty(&self) {
        self.tiles_dirty.store(true, Ordering::Release);
        self.wake_if_needed();
    }

    /// 标记布局结构变化（来自插件 request_layout_change / metric 开关 / DPI / Resize）。
    /// 内部通过 redraw_pending CAS 避免重复 PostMessage。
    pub fn mark_layout_dirty(&self) {
        self.layout_dirty.store(true, Ordering::Release);
        self.tiles_dirty.store(true, Ordering::Release);
        self.wake_if_needed();
    }

    /// 消费 dirty 状态，返回渲染原因。无 dirty 返回 None（帧合并：跳过本次 WAKE）。
    /// layout_dirty 优先级高于 tiles_dirty。
    /// 同时清除 redraw_pending，允许下个 mark_dirty 发 WAKE。
    pub fn consume(&self) -> Option<RenderReason> {
        // 清除 pending：允许下个 mark_dirty 发 WAKE
        self.redraw_pending.store(false, Ordering::Release);

        let layout_dirty = self.layout_dirty.swap(false, Ordering::AcqRel);
        let tiles_dirty = self.tiles_dirty.swap(false, Ordering::AcqRel);

        if layout_dirty {
            Some(RenderReason::LayoutChanged)
        } else if tiles_dirty {
            Some(RenderReason::Dirty)
        } else {
            None
        }
    }

    /// CAS 帧合并：pending false→true 才 PostMessage WAKE。
    /// 如果 pending 已是 true（有积压 WAKE），跳过，避免消息队列堆积。
    fn wake_if_needed(&self) {
        if !self.redraw_pending.swap(true, Ordering::AcqRel) {
            wake_monitor();
        }
    }
}

// =====================================================================
//  全局单例
// =====================================================================

static SCHEDULER: OnceLock<RenderScheduler> = OnceLock::new();

/// 初始化全局 RenderScheduler。在 init_taskbar_monitor 中调用一次。
pub fn init_scheduler() {
    let _ = SCHEDULER.set(RenderScheduler {
        tiles_dirty: AtomicBool::new(false),
        layout_dirty: AtomicBool::new(false),
        redraw_pending: AtomicBool::new(false),
    });
}

/// 获取全局 RenderScheduler 引用。未初始化返回 None。
pub fn scheduler() -> Option<&'static RenderScheduler> {
    SCHEDULER.get()
}

/// PostMessage 一个 WAKE 信号唤醒 monitor 线程 consume dirty。
pub fn wake_monitor() {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    let hwnd_raw = crate::monitor::MONITOR_HWND.load(Ordering::Relaxed);
    if hwnd_raw != 0 {
        let _ = unsafe { PostMessageW(HWND(hwnd_raw), crate::monitor::wm::WM_HOST_COMMAND_WAKE, WPARAM(0), LPARAM(0)) };
    }
}

/// 标记布局 dirty 并唤醒 monitor 线程。
/// 用于 Tauri 命令线程（metric 开关切换等无 scheduler 引用的场景）。
pub fn invalidate_layout() {
    if let Some(s) = scheduler() {
        s.mark_layout_dirty();
    }
}
