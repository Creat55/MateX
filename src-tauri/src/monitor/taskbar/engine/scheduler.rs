// =====================================================================
//  taskbar/engine/scheduler.rs
//  ---------------------------------------------------------------------
//  RenderScheduler + RenderReason + DirtyState
//
//  核心思想：彻底分离「数据更新」和「渲染刷新」。
//
//  数据源（多线程）：
//    - 采集线程（1s）→ fetch_tiles → mark_dirty("collector")
//    - 插件 30fps   → host.invalidate(plugin_id) → mark_dirty(plugin_id)
//    - 插件状态变化  → host.invalidate_layout(plugin_id) → mark_layout_dirty
//    - Tauri 命令   → mark_layout_dirty("config")
//
//  调度（monitor 线程）：
//    - mark_*_dirty → 设 redraw_pending=true → PostMessageW(WM_HOST_COMMAND_WAKE)
//    - WAKE handler → consume() → Option<RenderReason>
//      - Some(LayoutChanged) → fetch_tiles + layout + reposition + render
//      - Some(Dirty(plugin)) → render（用缓存 cells）
//      - None → pending 已被消费，跳过（避免重复 render）
//
//  帧节流（关键）：
//    - redraw_pending：atomic bool，避免重复 PostMessage
//      插件 30fps 连续调 request_redraw 时，如果 pending=true 则不发 PostMessage
//      （减少跨线程消息队列压力）
//    - consume() 后设 pending=false，monitor 线程 render 期间的新 dirty 标记
//      会在下个 WAKE 被消费，但不会导致当前帧重复 render
// =====================================================================

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

// =====================================================================
//  RenderReason
// =====================================================================

/// 渲染原因：每次 render 都必须携带，用于日志和调试。
#[derive(Debug, Clone)]
pub enum RenderReason {
    /// 定时器触发（500ms reposition timer）
    Timer,
    /// 布局结构变化（tile 增删 / grid 变化 / visible 变化 / metric 开关切换）
    LayoutChanged,
    /// tile 内容变化（数值刷新 / 插件动画帧）。String = 触发 dirty 的插件 id 列表
    Dirty(String),
    /// 窗口尺寸变化
    Resize,
    /// DPI 变化
    DpiChanged,
    /// DisplayState 变化（字体 / 颜色 / 尺寸）
    DisplayChanged,
}

impl std::fmt::Display for RenderReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timer => write!(f, "Timer"),
            Self::LayoutChanged => write!(f, "LayoutChanged"),
            Self::Dirty(plugins) => write!(f, "Dirty({})", plugins),
            Self::Resize => write!(f, "Resize"),
            Self::DpiChanged => write!(f, "DpiChanged"),
            Self::DisplayChanged => write!(f, "DisplayChanged"),
        }
    }
}

// =====================================================================
//  DirtyState
// =====================================================================

/// Dirty 标记：多线程写入（Release），monitor 线程读取和清除（Acquire）。
struct DirtyState {
    /// tile 内容变化（需要 render）
    tiles_dirty: AtomicBool,
    /// 布局结构变化（需要 fetch + layout + reposition + render）
    layout_dirty: AtomicBool,
    /// 哪些插件标记了 dirty（用于 RenderReason::Dirty 日志）
    dirty_plugins: Mutex<HashSet<String>>,
    /// 是否已 PostMessage WAKE 但尚未被 consume。
    /// true = 有待处理的 WAKE，避免重复 PostMessage。
    /// consume() 时设为 false，下个 mark_dirty 时再设为 true 并 PostMessage。
    redraw_pending: AtomicBool,
}

impl DirtyState {
    fn new() -> Self {
        Self {
            tiles_dirty: AtomicBool::new(false),
            layout_dirty: AtomicBool::new(false),
            dirty_plugins: Mutex::new(HashSet::new()),
            redraw_pending: AtomicBool::new(false),
        }
    }

    /// 标记 tile 内容变化（轻量：只 render，不 reposition）。
    /// 返回 true 表示需要 PostMessage WAKE，false 表示已有 pending WAKE。
    fn mark_dirty(&self, plugin_id: &str) -> bool {
        self.tiles_dirty.store(true, Ordering::Release);
        if let Ok(mut set) = self.dirty_plugins.lock() {
            set.insert(plugin_id.to_string());
        }
        // CAS：pending false→true 才需要 PostMessage
        !self.redraw_pending.swap(true, Ordering::AcqRel)
    }

    /// 标记布局结构变化（重量：fetch + layout + reposition + render）。
    /// 返回 true 表示需要 PostMessage WAKE。
    fn mark_layout_dirty(&self, plugin_id: &str) -> bool {
        self.layout_dirty.store(true, Ordering::Release);
        self.tiles_dirty.store(true, Ordering::Release);
        if let Ok(mut set) = self.dirty_plugins.lock() {
            set.insert(plugin_id.to_string());
        }
        !self.redraw_pending.swap(true, Ordering::AcqRel)
    }

    /// 强制标记布局 dirty（用于外部触发，如 metric 开关切换）。
    /// 返回 true 表示需要 PostMessage WAKE。
    fn force_layout_dirty(&self) -> bool {
        self.layout_dirty.store(true, Ordering::Release);
        self.tiles_dirty.store(true, Ordering::Release);
        !self.redraw_pending.swap(true, Ordering::AcqRel)
    }

    /// 是否有 dirty 标记
    fn is_dirty(&self) -> bool {
        self.tiles_dirty.load(Ordering::Acquire) || self.layout_dirty.load(Ordering::Acquire)
    }

    /// 消费 dirty 状态，返回渲染原因。无 dirty 返回 None。
    /// layout_dirty 优先级高于 tiles_dirty。
    /// 同时清除 redraw_pending，允许下个 mark_dirty 发 PostMessage。
    fn consume(&self) -> Option<RenderReason> {
        // 清除 pending：允许下个 mark_dirty 发 WAKE
        self.redraw_pending.store(false, Ordering::Release);

        let layout_dirty = self.layout_dirty.swap(false, Ordering::AcqRel);
        let tiles_dirty = self.tiles_dirty.swap(false, Ordering::AcqRel);

        let plugins = self
            .dirty_plugins
            .lock()
            .map(|mut s| {
                let joined = s.iter().cloned().collect::<Vec<_>>().join(", ");
                s.clear();
                joined
            })
            .unwrap_or_default();

        if layout_dirty {
            Some(RenderReason::LayoutChanged)
        } else if tiles_dirty {
            if plugins.is_empty() {
                Some(RenderReason::Dirty("unknown".into()))
            } else {
                Some(RenderReason::Dirty(plugins))
            }
        } else {
            None
        }
    }
}

// =====================================================================
//  RenderScheduler
// =====================================================================

/// 决定何时 render、是否跳帧、是否合并 render。
///
/// 全局单例（OnceLock），在 init_taskbar_monitor 中初始化。
/// host_api 的 extern "C" 函数通过全局引用访问它，window_proc 也通过全局引用访问。
pub struct RenderScheduler {
    dirty: DirtyState,
}

impl RenderScheduler {
    fn new() -> Self {
        Self {
            dirty: DirtyState::new(),
        }
    }

    /// 标记 tile 内容变化（来自采集线程 / 插件 request_redraw）。
    /// 内部通过 redraw_pending CAS 避免重复 PostMessage。
    pub fn mark_dirty(&self, plugin_id: &str) {
        if self.dirty.mark_dirty(plugin_id) {
            wake_monitor();
        }
    }

    /// 标记布局结构变化（来自插件 request_layout_change / metric 开关切换）。
    /// 内部通过 redraw_pending CAS 避免重复 PostMessage。
    pub fn mark_layout_dirty(&self, plugin_id: &str) {
        if self.dirty.mark_layout_dirty(plugin_id) {
            wake_monitor();
        }
    }

    /// 强制标记布局 dirty（用于 Tauri 命令线程，无 plugin_id）。
    pub fn force_layout_dirty(&self) {
        if self.dirty.force_layout_dirty() {
            wake_monitor();
        }
    }

    /// 是否有 dirty 标记
    pub fn is_dirty(&self) -> bool {
        self.dirty.is_dirty()
    }

    /// 消费 dirty 并返回渲染原因。无 dirty 返回 None。
    pub fn consume(&self) -> Option<RenderReason> {
        self.dirty.consume()
    }
}

// =====================================================================
//  全局单例
// =====================================================================

static SCHEDULER: OnceLock<RenderScheduler> = OnceLock::new();

/// 初始化全局 RenderScheduler。在 init_taskbar_monitor 中调用一次。
pub fn init_scheduler() {
    let _ = SCHEDULER.set(RenderScheduler::new());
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
/// 用于 Tauri 命令线程（metric 开关切换等无 plugin_id 的场景）。
pub fn invalidate_layout() {
    if let Some(s) = scheduler() {
        s.force_layout_dirty();
    }
}
