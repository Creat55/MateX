// =====================================================================
//  plugin_manager/hotplug.rs
//  ---------------------------------------------------------------------
//  插件热插拔内核：插件条目（快照 + 句柄槽位 + 生命周期状态）、
//  LIVE 调用门（防止卸载后悬空函数指针）、加载/卸载工作线程。
//
//  == 为什么需要独立的条目层？ ==
//  历史实现把插件实例放在 PluginManager 的 Vec<Box<dyn PluginHandle>> 里，
//  生命周期与进程一致，从不卸载。要支持"全部指标关闭即释放 DLL"，必须做到：
//   1) 插件信息（名称/指标/开关）与插件实例解耦——实例可以消失，信息必须留下；
//   2) 有明确的"谁在调用插件"边界，卸载前确认没有调用在执行；
//   3) 重新开启时能在后台重新 init，且失败要可观测、可恢复。
//  因此这里给每个插件建立一条常驻的 PluginEntry：快照常驻，句柄可空。
//
//  == 线程模型 ==
//   - 加载/卸载都在独立线程执行（plugin-shutdown / plugin-load:<id>），
//     Tauri 命令线程与渲染线程永不阻塞在 plugin_init / plugin_shutdown 上。
//   - 卸载线程在本线程同步执行 plugin_shutdown + FreeLibrary（不投递给清理线程）：
//     同一 DLL 的重载必须等旧实例真正释放，否则会与旧句柄的 FreeLibrary 竞争
//     （refcount 共享 + 静态量复用，新实例看似加载成功却已被关掉）。
//     退出路径仍走 plugin_handle::spawn_shutdown 的异步投递 + 有限等待。
//   - 调用门 LIVE 是一个 RwLock 表：
//       * 宿主每次调用插件导出的原始函数指针（v3 自绘 / 键盘 / 剪贴板）前取读锁，
//         校验"该插件仍以同一函数指针注册"后执行，执行期间一直持有读锁；
//       * 卸载方先取写锁摘除条目——写锁会等待所有在途调用结束，
//         之后不可能再有新的调用进入，再 drop 句柄投递异步 shutdown。
//     因此不会出现"正在调用的函数指针被 FreeLibrary"。
// =====================================================================

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use indexmap::IndexMap;
use tauri::Manager;

use monitor_plugin_abi::v3::{PluginClipboardEventFn, PluginKeyboardHookFn, PluginRenderFn, INPUT_KEYBOARD};
use monitor_plugin_abi::v2::GridRequest;

use crate::config::{MetricEnabledState, PluginConfigs};
use crate::error::AppError;
use crate::monitor::trace;

use super::plugin_handle::{load_plugin, PluginHandle, PluginSource, SafePluginInfo};
use super::{build_mask, failed_plugins, merge_metric_default, PluginManager};

// =====================================================================
//  生命周期状态
//  ---------------------------------------------------------------------

/// 插件生命周期状态。
///
/// 判定点只有两处：配置变化后重算掩码（[`PluginManager::apply_metric_state`]）
/// 与加载/卸载工作线程完成时。迁移表见 [`mask_action`] 的单测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLoadState {
    /// 已加载（掩码可能为 0，这是"刚关闭、卸载线程还没跑完"的短暂态）。
    Loaded = 0,
    /// 卸载中：已从 LIVE 表摘除，等待卸载线程取走句柄并投递 shutdown。
    Unloading = 1,
    /// 已卸载：DLL 句柄已投递释放，快照仍在，可随时重新加载。
    Unloaded = 2,
    /// 加载中：加载线程正在 init，尚未安装句柄。
    Loading = 3,
    /// 故障：加载失败（DLL 丢失 / init 返回非 1 / 加载后指标全关）。
    /// 不会自动重试，只有"先全关、再重新开启"的新边沿才会重试一次。
    Faulted = 4,
}

impl PluginLoadState {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Loaded,
            1 => Self::Unloading,
            2 => Self::Unloaded,
            3 => Self::Loading,
            _ => Self::Faulted,
        }
    }
}

/// 掩码变化时应执行的动作。抽成纯函数便于单测覆盖迁移表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskAction {
    /// 无操作（掩码变了但不需要加载/卸载，或状态正处于迁移中）。
    None,
    /// 触发一次后台加载（仅"上一掩码为 0 → 新掩码非 0"的新边沿）。
    Load,
    /// 触发后台卸载（全关）。
    Unload,
    /// 故障态且掩码为 0：没有句柄可卸载，只把状态复位为已卸载，
    /// 让下一次"重新开启"能走到 Load 分支。
    MarkUnloaded,
}

/// 状态机迁移判定（唯一判定点）。
///
/// | 当前状态 | 新掩码 | 上一掩码 | 动作 |
/// |---------|--------|---------|------|
/// | Loaded | 0 | 任意 | Unload |
/// | Loaded | ≠0 | 任意 | None（掩码由采集线程下一 tick 应用）|
/// | Unloaded | ≠0 | 0 | Load |
/// | Unloaded | ≠0 | ≠0 | None |
/// | Loading / Unloading | 任意 | 任意 | None（线程完成时按 desired_mask 自行接力）|
/// | Faulted | ≠0 | 0 | Load（新开启边沿重试一次）|
/// | Faulted | ≠0 | ≠0 | None（禁止反复重试）|
/// | Faulted | 0 | 任意 | MarkUnloaded |
pub fn mask_action(state: PluginLoadState, prev_mask: u32, new_mask: u32) -> MaskAction {
    match state {
        PluginLoadState::Loaded if new_mask == 0 => MaskAction::Unload,
        PluginLoadState::Unloaded | PluginLoadState::Faulted if new_mask != 0 && prev_mask == 0 => MaskAction::Load,
        PluginLoadState::Faulted if new_mask == 0 => MaskAction::MarkUnloaded,
        _ => MaskAction::None,
    }
}

// =====================================================================
//  PluginEntry：常驻条目
//  =====================================================================

/// `desired_mask` 的"尚未计算"哨兵值。
/// 启动时首次 `apply_metric_state` 必须把每个插件都判定一遍，
/// 用它区分"还没算过"与"算出来就是 0"。
const MASK_UNINITIALIZED: u32 = u32::MAX;

/// 一个插件在宿主内的常驻条目。
pub struct PluginEntry {
    /// 插件 id（快照里的 id，发现阶段确定，不随卸载消失）。
    pub id: String,
    /// 重新加载来源（资源目录 + 文件名）。
    source: PluginSource,
    /// 元信息快照：卸载后设置界面仍读它。加载成功后刷新。
    snapshot: RwLock<SafePluginInfo>,
    /// 当前插件实例槽位。None = 未加载 / 加载中 / 卸载中。
    handle: Mutex<Option<Box<dyn PluginHandle>>>,
    state: AtomicU8,
    /// 配置算出的期望掩码（"唯一事实源"投影）。卸载后仍保留，重新加载时直接用。
    desired_mask: AtomicU32,
    /// 插件声明的输入事件掩码（加载时记录，卸载后仍用于决定物理钩子是否保留）。
    input_mask: AtomicU32,
    /// 插件声明的网格（加载时记录；卸载后首帧占位仍需要它）。
    grid: Mutex<GridRequest>,
    /// 成功加载次数，仅用于排障日志。
    generation: AtomicU64,
    /// 最近一次失败原因（故障时供排障；不落盘）。
    last_error: Mutex<Option<String>>,
}

impl PluginEntry {
    pub(super) fn new(id: String, source: PluginSource, snapshot: SafePluginInfo, input_mask: u32, handle: Box<dyn PluginHandle>) -> Self {
        let grid = handle.grid();
        Self {
            id,
            source,
            snapshot: RwLock::new(snapshot),
            handle: Mutex::new(Some(handle)),
            state: AtomicU8::new(PluginLoadState::Loaded as u8),
            desired_mask: AtomicU32::new(MASK_UNINITIALIZED),
            input_mask: AtomicU32::new(input_mask),
            grid: Mutex::new(grid),
            generation: AtomicU64::new(1),
            last_error: Mutex::new(None),
        }
    }

    pub(super) fn state(&self) -> PluginLoadState {
        PluginLoadState::from_u8(self.state.load(Ordering::Acquire))
    }

    fn set_state(&self, state: PluginLoadState) {
        self.state.store(state as u8, Ordering::Release);
    }

    /// 仅在当前状态符合预期时迁移，避免重复投递线程。
    fn try_begin(&self, from: &[PluginLoadState], to: PluginLoadState) -> bool {
        loop {
            let cur = self.state.load(Ordering::Acquire);
            let cur = PluginLoadState::from_u8(cur);
            if !from.contains(&cur) {
                return false;
            }
            if self.state.compare_exchange(cur as u8, to as u8, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                return true;
            }
        }
    }

    pub(super) fn snapshot(&self) -> SafePluginInfo {
        self.snapshot.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_snapshot(&self, info: SafePluginInfo) {
        *self.snapshot.write().unwrap_or_else(|e| e.into_inner()) = info;
    }

    /// 期望掩码（未初始化时按 0 解释，避免把哨兵值传给插件）。
    pub(super) fn desired_mask(&self) -> u32 {
        match self.desired_mask.load(Ordering::Relaxed) {
            MASK_UNINITIALIZED => 0,
            v => v,
        }
    }

    fn set_desired_mask(&self, mask: u32) {
        self.desired_mask.store(mask, Ordering::Relaxed);
    }

    /// 写入新掩码并返回上一掩码（哨兵值原样返回，供状态机识别"首次计算"）。
    fn swap_desired_mask(&self, mask: u32) -> u32 {
        self.desired_mask.swap(mask, Ordering::AcqRel)
    }

    pub(super) fn input_mask(&self) -> u32 {
        self.input_mask.load(Ordering::Relaxed)
    }

    fn set_input_mask(&self, mask: u32) {
        self.input_mask.store(mask, Ordering::Relaxed);
    }

    pub(super) fn grid(&self) -> GridRequest {
        *self.grid.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_grid(&self, grid: GridRequest) {
        *self.grid.lock().unwrap_or_else(|e| e.into_inner()) = grid;
    }

    /// 取句柄槽位的锁。调用插件导出函数（fetch / push_config）时必须持有它，
    /// 卸载线程同样必须先拿到它才能取走句柄，因此调用期间句柄不会被释放。
    pub(super) fn handle_guard(&self) -> std::sync::MutexGuard<'_, Option<Box<dyn PluginHandle>>> {
        self.handle.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn take_handle(&self) -> Option<Box<dyn PluginHandle>> {
        self.handle_guard().take()
    }

    fn set_handle(&self, handle: Box<dyn PluginHandle>) {
        *self.handle_guard() = Some(handle);
    }

    fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_last_error(&self, msg: Option<String>) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = msg;
    }
}

// =====================================================================
//  LIVE 调用门
//  ---------------------------------------------------------------------
//  插件实例被卸载后，宿主仍可能持有以下裸函数指针的副本：
//    - v3 tile 里的 render_fn（布局缓存 / 上一帧数据）
//    - 键盘/剪贴板分发表里的 hook 指针
//  这些指针没有对象生命周期保护，必须在"调用前校验 + 调用中阻止卸载"。
//  LIVE 表就是这层保护：存在即代表 DLL 仍然加载，条目里的指针就是当期导出的指针。
// =====================================================================

struct LiveEntry {
    render_fn: Option<PluginRenderFn>,
    keyboard_hook: Option<PluginKeyboardHookFn>,
    clipboard_event: Option<PluginClipboardEventFn>,
}

static LIVE: OnceLock<RwLock<HashMap<String, LiveEntry>>> = OnceLock::new();

fn live() -> &'static RwLock<HashMap<String, LiveEntry>> {
    LIVE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 加载成功后登记。必须在插件实例已就位后调用。
pub(super) fn live_install(id: &str, handle: &dyn PluginHandle) {
    let entry = LiveEntry {
        render_fn: handle.raw_render_fn(),
        keyboard_hook: handle.raw_keyboard_hook_fn(),
        clipboard_event: handle.raw_clipboard_event_fn(),
    };
    live().write().unwrap_or_else(|e| e.into_inner()).insert(id.to_string(), entry);
}

/// 卸载前摘除。**这是唯一的失效点**：写锁返回时，所有在途调用都已结束。
pub(super) fn live_remove(id: &str) {
    let mut map = live().write().unwrap_or_else(|e| e.into_inner());
    map.remove(id);
}

/// 插件当前是否处于"已加载且可调用"状态。
pub fn is_plugin_live(id: &str) -> bool {
    live().read().unwrap_or_else(|e| e.into_inner()).contains_key(id)
}

/// 取某插件的键盘钩子指针（未加载返回 None）。
pub fn keyboard_hook_of(id: &str) -> Option<PluginKeyboardHookFn> {
    live().read().unwrap_or_else(|e| e.into_inner()).get(id).and_then(|e| e.keyboard_hook)
}

/// 取某插件的剪贴板回调指针（未加载返回 None）。
pub fn clipboard_event_of(id: &str) -> Option<PluginClipboardEventFn> {
    live().read().unwrap_or_else(|e| e.into_inner()).get(id).and_then(|e| e.clipboard_event)
}

/// 校验后执行 v3 自绘。返回 false 表示插件已卸载/换代，调用被跳过。
///
/// 读锁在整个 `paint` 执行期间持有：卸载方的写锁必须等这次绘制结束才返回，
/// 因此 DLL 不会在 `render_fn` 执行过程中被 FreeLibrary。
pub fn paint_v3_if_live(plugin_id: &str, render_fn: PluginRenderFn, paint: impl FnOnce()) -> bool {
    let guard = live().read().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = guard.get(plugin_id) else { return false };
    // 用整数比较：函数指针地址比较在跨 codegen unit 时对 rustc 不透明，
    // 这里要的正是"同一个 DLL 导出函数"的地址同一性。
    if entry.render_fn.map(|f| f as usize) != Some(render_fn as usize) {
        return false;
    }
    paint();
    true
}

/// 校验后执行键盘钩子。返回 None 表示插件已卸载。
pub fn keyboard_if_live(plugin_id: &str, hook: PluginKeyboardHookFn, call: impl FnOnce() -> bool) -> Option<bool> {
    let guard = live().read().unwrap_or_else(|e| e.into_inner());
    let entry = guard.get(plugin_id)?;
    if entry.keyboard_hook.map(|f| f as usize) != Some(hook as usize) {
        return None;
    }
    Some(call())
}

/// 校验后执行剪贴板回调。返回 false 表示插件已卸载。
pub fn clipboard_if_live(plugin_id: &str, callback: PluginClipboardEventFn, call: impl FnOnce()) -> bool {
    let guard = live().read().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = guard.get(plugin_id) else { return false };
    if entry.clipboard_event.map(|f| f as usize) != Some(callback as usize) {
        return false;
    }
    call();
    true
}

// =====================================================================
//  PluginManager：掩码判定 + 加载/卸载编排
// =====================================================================

impl PluginManager {
    /// 按最新开关配置重算所有插件的期望掩码，并触发必要的加载/卸载。
    ///
    /// 这是"全关 → 卸载 / 重新开启 → 加载"的唯一判定入口：
    /// 启动时（init_taskbar_monitor）与前端 set_metric_enabled 后各调一次。
    /// 不阻塞调用方：加载/卸载都投递到后台线程。
    pub fn apply_metric_state(self: &Arc<Self>, metric_enabled: &IndexMap<String, bool>) {
        let mut unloads: Vec<Arc<PluginEntry>> = Vec::new();
        let mut loads: Vec<Arc<PluginEntry>> = Vec::new();

        for entry in &self.entries {
            let info = entry.snapshot();
            let new_mask = build_mask(&info, metric_enabled);
            let prev_mask = entry.swap_desired_mask(new_mask);
            // 掩码未变：不重复投递线程。启动后首次计算时 prev_mask 是哨兵值，
            // 一定不相等，因此每个插件都会被完整判定一次。
            if prev_mask == new_mask {
                continue;
            }
            match mask_action(entry.state(), prev_mask, new_mask) {
                MaskAction::Unload => unloads.push(entry.clone()),
                MaskAction::Load => loads.push(entry.clone()),
                MaskAction::MarkUnloaded => entry.set_state(PluginLoadState::Unloaded),
                MaskAction::None => {}
            }
        }

        for entry in unloads {
            self.spawn_unload(entry, "all-metrics-disabled");
        }
        for entry in loads {
            self.spawn_load(entry, "metric-enabled");
        }

        // 掩码变化会影响哪些键盘/剪贴板回调继续生效：同步刷新分发表。
        self.refresh_input_dispatch();
        if trace::enabled() {
            trace::log_change("plugin", "mask-apply", &format!("entries={}", self.entries.len()));
        }
    }

    /// 投递一次后台加载。仅 Unloaded / Faulted 可进入 Loading。
    fn spawn_load(self: &Arc<Self>, entry: Arc<PluginEntry>, reason: &'static str) {
        if !entry.try_begin(&[PluginLoadState::Unloaded, PluginLoadState::Faulted], PluginLoadState::Loading) {
            return;
        }
        let pm = self.clone();
        let id = entry.id.clone();
        if let Err(e) = std::thread::Builder::new().name(format!("plugin-load:{id}")).spawn(move || pm.run_load(entry, reason)) {
            // 连线程都建不出来：回退为未加载（下次开启会再试），并上报原因。
            self.report_error(&self.app, AppError::PluginError(format!("插件 {id} 无法创建加载线程：{e}")));
            if let Some(entry) = self.entry_by_id(&id) {
                entry.set_state(PluginLoadState::Unloaded);
            }
        }
    }

    /// 加载线程主体：串行化执行 init + 配置推送 + 安装句柄。
    fn run_load(self: &Arc<Self>, entry: Arc<PluginEntry>, reason: &'static str) {
        // 同一时刻只允许一个插件在执行 init / shutdown（DLL 内部可能有全局状态）。
        let _serial = self.load_mutex.lock().unwrap_or_else(|e| e.into_inner());

        // 排队期间用户可能又把开关全关：直接放弃，不浪费一次 init。
        if entry.desired_mask() == 0 {
            entry.set_state(PluginLoadState::Unloaded);
            if trace::enabled() {
                trace::log_change("plugin", &format!("load-abort:{}", entry.id), &format!("reason={reason} mask=0"));
            }
            return;
        }

        if trace::enabled() {
            trace::log_change("plugin", &format!("load-start:{}", entry.id), &format!("reason={reason}"));
        }

        match load_plugin(&entry.source.dir, &entry.source.file) {
            Ok(Some(handle)) => self.finish_load(entry, handle, reason),
            Ok(None) => self.fail_load(
                entry,
                "DLL 加载失败或不再是合法插件（可能被删除、依赖缺失或架构不符）".to_string(),
                reason,
            ),
            Err(e) => self.fail_load(entry, e.to_string(), reason),
        }
    }

    /// 加载成功后的收尾：刷新快照、合并新指标默认值、推送配置、注册 LIVE。
    fn finish_load(self: &Arc<Self>, entry: Arc<PluginEntry>, handle: Box<dyn PluginHandle>, reason: &'static str) {
        let info = handle.info().clone();
        let input_mask = handle.input_mask();
        let pid = info.id.clone();

        // 1. 合并新增指标默认开关（DLL 升级可能带来新指标），再重算掩码。
        let (mask, metrics_snapshot, modified) = {
            let state = self.app.state::<Mutex<MetricEnabledState>>();
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let mut modified = false;
            for m in &info.metrics {
                if merge_metric_default(&mut guard.metrics, &pid, &m.id, m.enabled) {
                    modified = true;
                }
            }
            let mask = build_mask(&info, &guard.metrics);
            (mask, guard.metrics.clone(), modified)
        };
        if modified {
            if let Err(e) = crate::config::save_settings_to_disk(&self.app) {
                eprintln!("[plugin-manager] 保存新增指标默认值失败：{e}");
            }
        }
        entry.set_snapshot(info);
        entry.set_input_mask(input_mask);
        entry.set_grid(handle.grid());
        entry.set_desired_mask(mask);
        self.update_order(&metrics_snapshot);

        // 2. 掩码已经是 0（DLL 升级后指标 id 全变、配置对不上）：不安装，直接放回未加载。
        if mask == 0 {
            entry.set_state(PluginLoadState::Unloaded);
            entry.set_last_error(None);
            drop(handle);
            crate::monitor::taskbar::engine::scheduler::invalidate_layout();
            if trace::enabled() {
                trace::log_change("plugin", &format!("load-skip:{}", pid), "reason=mask-zero-after-load");
            }
            return;
        }

        // 3. 推送用户保存的配置（插件 init 阶段拿不到 config_update）。
        self.push_configs_to(&pid, handle.as_ref());

        // 4. 安装句柄 + 注册 LIVE + 复位故障标记。
        handle.set_mask(mask);
        entry.set_handle(handle);
        entry.set_last_error(None);
        let generation = entry.next_generation();
        {
            let guard = entry.handle_guard();
            if let Some(plugin) = guard.as_ref() {
                live_install(&pid, plugin.as_ref());
            }
        }
        entry.set_state(PluginLoadState::Loaded);
        // 该插件此前若被判失败并隔离，重新加载成功必须解除隔离，
        // 否则渲染层会永久跳过它的自绘。
        failed_plugins().lock().unwrap_or_else(|e| e.into_inner()).remove(&pid);

        self.refresh_input_dispatch();
        // 启动时该插件可能加载失败、运行期才成功：物理键盘钩子当初没装，
        // 只刷新分发表不会生效，需请求 monitor 线程补装（已安装则幂等）。
        // 卸载侧不拆除钩子，保持常驻空转，避免反复装卸引发副作用。
        if entry.input_mask() & INPUT_KEYBOARD != 0 {
            crate::monitor::input::request_keyboard_hook();
        }
        crate::monitor::taskbar::engine::scheduler::invalidate_layout();
        if trace::enabled() {
            trace::log_change("plugin", &format!("loaded:{}", pid), &format!("reason={reason} mask={mask} gen={generation}"));
        }
    }

    /// 加载失败：记录错误、标记故障、保持快照供设置界面展示。
    fn fail_load(&self, entry: Arc<PluginEntry>, msg: String, reason: &'static str) {
        entry.set_last_error(Some(msg.clone()));
        entry.set_state(PluginLoadState::Faulted);
        self.report_error(&self.app, AppError::PluginError(format!("插件 {} 加载失败：{}", entry.id, msg)));
        // 该插件没有数据，通知布局把它的位置收回去。
        crate::monitor::taskbar::engine::scheduler::invalidate_layout();
        if trace::enabled() {
            trace::log_change("plugin", &format!("load-failed:{}", entry.id), &format!("reason={reason} err={msg}"));
        }
    }

    /// 投递一次后台卸载。返回前已把插件从 LIVE 表摘除，后续调用一律跳过。
    fn spawn_unload(self: &Arc<Self>, entry: Arc<PluginEntry>, reason: &'static str) {
        if !entry.try_begin(&[PluginLoadState::Loaded], PluginLoadState::Unloading) {
            return;
        }
        // 同步失效：渲染线程马上停止调用该插件的自绘，输入分发表也立刻摘除。
        live_remove(&entry.id);
        self.refresh_input_dispatch();
        crate::monitor::taskbar::engine::scheduler::invalidate_layout();

        let pm = self.clone();
        let id = entry.id.clone();
        if let Err(e) = std::thread::Builder::new().name(format!("plugin-unload:{id}")).spawn(move || pm.run_unload(entry, reason)) {
            self.report_error(&self.app, AppError::PluginError(format!("插件 {id} 无法创建卸载线程：{e}")));
            if let Some(entry) = self.entry_by_id(&id) {
                entry.set_state(PluginLoadState::Loaded);
            }
        }
    }

    /// 卸载线程主体：取走句柄 → 同步 shutdown + FreeLibrary。
    fn run_unload(self: &Arc<Self>, entry: Arc<PluginEntry>, reason: &'static str) {
        let _serial = self.load_mutex.lock().unwrap_or_else(|e| e.into_inner());

        // 这里可能等待正在执行的插件 fetch 结束（采集线程持有同一把槽位锁），
        // 但发生在后台线程，不阻塞 UI / 渲染。
        let mut handle = entry.take_handle();
        if let Some(plugin) = handle.as_mut() {
            if let Some(msg) = plugin.take_failure_report() {
                self.report_error(&self.app, AppError::PluginError(msg));
            }
            // 同步完成 plugin_shutdown + FreeLibrary，而不是交给 Drop 异步投递。
            // 本线程持有 load_mutex，返回后才会置 Unloaded 并接力重新加载，
            // 因此新一轮 Library::new 一定排在旧句柄 FreeLibrary 之后——
            // 否则同一 DLL 的 refcount 会被 +1、静态量共享，插件 init 命中
            // 「已有句柄」直接返回，随后旧清理线程把 DLL 关掉，新实例处于
            // Loaded 但底层资源已关（数据空白直到下次开关）。
            plugin.shutdown_blocking();
        }
        drop(handle); // 句柄已在上面同步释放，这里只回收 Box

        failed_plugins().lock().unwrap_or_else(|e| e.into_inner()).remove(&entry.id);
        entry.set_state(PluginLoadState::Unloaded);
        self.refresh_input_dispatch();
        crate::monitor::taskbar::engine::scheduler::invalidate_layout();
        if trace::enabled() {
            trace::log_change("plugin", &format!("unloaded:{}", entry.id), &format!("reason={reason}"));
        }

        // 卸载期间用户又开启了指标：卸载完成后立刻接力加载，避免卡在"已卸载"。
        if entry.desired_mask() != 0 {
            self.spawn_load(entry, "re-enabled-during-unload");
        }
    }

    /// 退出路径：统一卸载并有限等待。超时后直接返回，交给 OS 回收。
    ///
    /// 返回实际是否在超时内全部完成（失败仅用于日志，不影响退出）。
    pub fn shutdown_all(&self, timeout: Duration) -> bool {
        for entry in &self.entries {
            if entry.state() != PluginLoadState::Loaded {
                continue;
            }
            live_remove(&entry.id);
            entry.set_state(PluginLoadState::Unloading);
        }
        self.refresh_input_dispatch();

        for entry in &self.entries {
            // try_lock：采集线程可能正在插件里做网络请求，退出不能等它。
            // 拿不到锁就保留句柄到进程结束，由 OS 回收（不会 FreeLibrary 悬空）。
            if let Ok(mut slot) = entry.handle.try_lock() {
                if let Some(plugin) = slot.as_ref() {
                    if let Some(msg) = plugin.take_failure_report() {
                        self.report_error(&self.app, AppError::PluginError(msg));
                    }
                }
                drop(slot.take());
            }
        }
        super::plugin_handle::wait_for_shutdowns(timeout)
    }

    /// 把已保存的配置推给某个刚加载的插件（跳过宿主内部 key）。
    fn push_configs_to(&self, plugin_id: &str, handle: &dyn PluginHandle) {
        let cfg_state = self.app.state::<Mutex<PluginConfigs>>();
        let guard = cfg_state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(kv) = guard.plugins.get(plugin_id) else { return };
        let to_push: Vec<(String, String)> = kv
            .iter()
            .filter(|(k, _)| k.as_str() != PluginConfigs::ALIGNMENT_KEY)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        drop(guard);
        for (key, value) in to_push {
            handle.push_config(&key, &value);
        }
    }

    fn entry_by_id(&self, id: &str) -> Option<&Arc<PluginEntry>> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// 供排障：某插件的最近一次失败原因。
    pub fn last_error_of(&self, plugin_id: &str) -> Option<String> {
        self.entry_by_id(plugin_id).and_then(|e| e.last_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_off_unloads_loaded_plugin() {
        assert_eq!(mask_action(PluginLoadState::Loaded, 3, 0), MaskAction::Unload);
    }

    #[test]
    fn partial_mask_does_not_unload() {
        assert_eq!(mask_action(PluginLoadState::Loaded, 3, 1), MaskAction::None);
    }

    #[test]
    fn re_enable_after_unload_loads() {
        assert_eq!(mask_action(PluginLoadState::Unloaded, 0, 1), MaskAction::Load);
    }

    #[test]
    fn unchanged_mask_after_unload_does_nothing() {
        assert_eq!(mask_action(PluginLoadState::Unloaded, 1, 1), MaskAction::None);
    }

    #[test]
    fn faulted_retries_only_on_new_enable_edge() {
        assert_eq!(mask_action(PluginLoadState::Faulted, 0, 2), MaskAction::Load);
        assert_eq!(mask_action(PluginLoadState::Faulted, 2, 2), MaskAction::None);
        assert_eq!(mask_action(PluginLoadState::Faulted, 0, 0), MaskAction::MarkUnloaded);
    }

    #[test]
    fn transitional_states_ignore_new_masks() {
        assert_eq!(mask_action(PluginLoadState::Loading, 0, 5), MaskAction::None);
        assert_eq!(mask_action(PluginLoadState::Loading, 5, 0), MaskAction::None);
        assert_eq!(mask_action(PluginLoadState::Unloading, 0, 5), MaskAction::None);
        assert_eq!(mask_action(PluginLoadState::Unloading, 5, 0), MaskAction::None);
    }

    #[test]
    fn never_stuck_in_unloaded_after_off_then_on() {
        // 全关 → 卸载，卸载完成前用户又开启：卸载线程结束后按 desired_mask 接力加载。
        let state = PluginLoadState::Loaded;
        assert_eq!(mask_action(state, 1, 0), MaskAction::Unload);
        // 卸载中再次开启：状态机不动作，由 run_unload 结尾的 desired_mask 检查接力。
        assert_eq!(mask_action(PluginLoadState::Unloading, 0, 1), MaskAction::None);
        // 最终回到已加载。
        assert_eq!(mask_action(PluginLoadState::Unloaded, 0, 1), MaskAction::Load);
    }
}
