// =====================================================================
//  plugin.rs
//  ---------------------------------------------------------------------
//  动态加载 monitor 插件 DLL（C ABI）的加载器。
//
//  设计目标：
//   1) 插件 = 独立 DLL，通过 libloading 动态加载
//   2) 自动扫描 exe 目录下所有 .dll，识别并加载符合 C ABI 的插件
//   3) 插件不存在时优雅降级，不崩溃
//   4) Drop 时自动调用 plugin_shutdown
//   5) 同时支持 v1（label+value+unit）和 v2（cell_text + 配置项）插件，
//      按 plugin_abi_version() 返回值分派
//
//  架构：trait PluginHandle 抽象插件行为，PluginHandleV1 / PluginHandleV2
//  各自实现 trait，PluginManager 持有 Vec<Box<dyn PluginHandle>>。
//  fetch 直接返回 Cell（渲染引擎的输入），不再经过中间 enum 层。
//
//  插件 C ABI 接口（定义在 monitor_plugin_abi）：
//   plugin_abi_version() -> u32        (1=v1, 2=v2)
//   plugin_get_info()    -> *const PluginInfo / PluginInfoV2
//   plugin_init(HostApi) -> i32        (1=成功, 0=系统不支持静默跳过, -1=失败报错)
//   plugin_fetch(...)                 v1: (mask, &mut count) -> *const MetricValue
//                                       v2: (mask) -> *const MetricValueV2
//   plugin_config_update(key, value)   仅 v2，宿主推送配置
//   plugin_shutdown()
// =====================================================================

use std::ffi::{c_char, CStr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use tauri::{AppHandle, Manager};

use libloading::{Library, Symbol};

use crate::error::AppError;
use crate::i18n::translate_with_pipe;
use monitor_plugin_abi::{
    ConfigItem, GridRequest, HostApi, MetricInfo, PluginAbiVersionFn, PluginConfigUpdateFn, PluginFetchFn, PluginFetchV2Fn, PluginGetInfoFn, PluginGetInfoV2Fn,
    PluginInfo, PluginInfoSizeFn, PluginInfoV2, PluginInitFn, PluginShutdownFn, ABI_VERSION_V1, ABI_VERSION_V2,
};
use monitor_plugin_abi::v3::{
    ClipboardEvent, HostApiV3, HostRenderApi, KeyEvent, PluginClipboardEventFn, PluginFetchV3Fn, PluginGetInfoV3Fn, PluginInfoV3, PluginInitV3Fn,
    PluginKeyboardHookFn, PluginRenderFn, INPUT_CLIPBOARD, INPUT_KEYBOARD,
};
use monitor_plugin_abi::ABI_VERSION_V3;

// =====================================================================
//  失败隔离
//  ---------------------------------------------------------------------
//  插件内部 panic 跨 `extern "C"` 边界时，Rust ≥1.81 会直接 abort 整个进程，
//  宿主无法用 catch_unwind 拦截（catch_unwind 包 extern "C" 函数指针是无效的）。
//  真正的 panic 兜底必须由插件自己在最外层 `extern "C"` 函数内完成。
//
//  宿主侧能做的是"失败隔离"：一旦观测到某个插件失败（宿主闭包 panic、
//  返回值明显非法等），立刻停止调用它的所有导出函数，并把原因交给
//  PluginManager 上报（前端可见）。已加载的 DLL 句柄随句柄对象释放。
// =====================================================================
pub struct PluginFault {
    failed: AtomicBool,
    /// 待上报的失败原因（取走即清空，避免同一失败重复上报）。
    report: Mutex<Option<String>>,
}

impl PluginFault {
    const fn new() -> Self {
        Self { failed: AtomicBool::new(false), report: Mutex::new(None) }
    }

    fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// 标记失败：只有第一次调用会记录原因。
    fn mark(&self, reason: String) {
        if !self.failed.swap(true, Ordering::AcqRel) {
            if let Ok(mut slot) = self.report.lock() {
                *slot = Some(reason);
            }
        }
    }

    fn take_report(&self) -> Option<String> {
        self.report.lock().ok().and_then(|mut slot| slot.take())
    }
}

// =====================================================================
//  PluginHandle trait
//  ---------------------------------------------------------------------
//  插件行为的统一抽象。v1 / v2 / v3 各自实现，PluginManager 持有 trait 对象。
//  fetch 只返回原始数据 Metric（不掺渲染逻辑），渲染由 Renderable trait
//  的 render() 完成——唯一的版本 match 在那里。
// =====================================================================
pub trait PluginHandle: Send + Sync {
    /// id
    fn id(&self) -> &str;

    /// info
    fn info(&self) -> &SafePluginInfo;

    /// metrics_info 默认实现
    fn metrics_info(&self) -> &Vec<SafeMetricInfo> {
        &self.info().metrics
    }

    fn abi_version(&self) -> u32;

    /// 设置 metric 位掩码（前端修改开关后由 PluginManager 调用）
    fn set_mask(&self, mask: u32);

    /// 网格申请。v1 恒为 CELL_1X1；v2/v3 来自插件 PluginInfo
    fn grid(&self) -> GridRequest;

    /// 采集数据，返回原始 Metric 列表（v1/v2 包装，v3 用 V3Marker 占位）。
    /// 内部读取缓存的 mask，mask=0 时返回空 Vec。
    fn fetch(&self) -> Vec<Metric>;

    ///push_config V1直接返回false V2/V3实现
    fn push_config(&self, key: &str, value: &str) -> bool;

    // ---- v3 专用方法（v1/v2 默认返回 None / false）----

    /// v3 render 函数指针。v1/v2 返回 None。
    fn render_fn(&self) -> Option<PluginRenderFn> {
        None
    }

    /// v3 输入事件掩码。v1/v2 返回 0。
    fn input_mask(&self) -> u32 {
        0
    }

    /// 是否为覆盖模式（DisplayMode::Overlay）。v1/v2 返回 false。
    /// true = 不新起 tile，而是临时覆盖已排好的 v1 metrics 区域。
    fn is_overlay(&self) -> bool {
        false
    }

    /// v3 键盘事件回调。返回 true=拦截。v1/v2 返回 false。
    fn keyboard_hook(&self, _event: &KeyEvent) -> bool {
        false
    }

    /// v3 剪贴板事件回调。v1/v2 无操作。
    fn clipboard_event(&self, _event: &ClipboardEvent) {}

    // ---- v3 函数指针导出（供宿主全局钩子/监听器直接调用，跳过 vtable）----

    /// v3 键盘钩子函数指针。v1/v2 / 未声明 INPUT_KEYBOARD 的 v3 返回 None。
    fn keyboard_hook_fn_ptr(&self) -> Option<PluginKeyboardHookFn> {
        None
    }

    /// v3 剪贴板回调函数指针。v1/v2 / 未声明 INPUT_CLIPBOARD 的 v3 返回 None。
    fn clipboard_event_fn_ptr(&self) -> Option<PluginClipboardEventFn> {
        None
    }

    // ---- 原始导出函数指针（不受开关掩码影响，供热插拔的调用表注册）----
    //
    //  上面的 *_fn_ptr 会按掩码过滤（mask==0 视为停用）。热插拔注册 LIVE 调用表时
    //  插件刚加载、掩码还没同步，必须拿到"确实导出"的指针本身；是否允许调用由
    //  LIVE 表（加载/卸载）+ 掩码分发表共同决定。

    /// v3 自绘函数指针（v1/v2 返回 None）。
    fn raw_render_fn(&self) -> Option<PluginRenderFn> {
        None
    }

    /// 键盘钩子函数指针（仅声明 INPUT_KEYBOARD 的 v2/v3 返回 Some）。
    fn raw_keyboard_hook_fn(&self) -> Option<PluginKeyboardHookFn> {
        None
    }

    /// 剪贴板回调函数指针（仅声明 INPUT_CLIPBOARD 的 v3 返回 Some）。
    fn raw_clipboard_event_fn(&self) -> Option<PluginClipboardEventFn> {
        None
    }

    // ---- 失败隔离状态（宿主侧）----

    /// 插件是否已被宿主判定失败。失败后宿主不再调用其任何导出函数。
    fn is_failed(&self) -> bool;

    /// 取走待上报的失败原因（取走即清空）。
    fn take_failure_report(&self) -> Option<String>;

    // ---- 同步卸载（热插拔用）----

    /// 在本线程执行 `plugin_shutdown` 并释放 DLL 句柄，返回时 DLL 已 FreeLibrary。
    ///
    /// 只允许卸载工作线程调用（它本身就是后台线程）。热插拔必须走这条同步路径：
    /// 若沿用 Drop 的异步投递，重新加载的 `Library::new` 可能抢在旧句柄
    /// `FreeLibrary` 之前，同一 DLL 的引用计数被 +1、静态量共享，
    /// 新实例看似加载成功、随后又被旧的清理线程关掉。
    fn shutdown_blocking(&mut self);
}

// =====================================================================
//  异步卸载
//  ---------------------------------------------------------------------
//  插件的 plugin_shutdown 可能很慢：weather / smzdm 会 join 自己的网络线程
//  （最坏等一次完整 HTTP 请求，实测 20s+）。若宿主在 UI / 主线程同步调用，
//  用户看到的是"关插件 / 退出程序卡住"。
//
//  这里把 shutdown + FreeLibrary 整体搬到清理线程，Drop 只投递、立即返回。
//  关键约束：DLL 不能在仍有线程执行其代码时被 FreeLibrary，所以 Library 句柄
//  必须跟清理线程一起走，等 shutdown 返回后才释放。
//
//  兼容性：老 DLL 无需任何改动——同步的 plugin_shutdown 只是换了个线程执行，
//  返回值/语义都不变；插件内部若依赖 init 线程，ABI 从未承诺这一点。
// =====================================================================

/// 异步执行 `plugin_shutdown`，随后释放 DLL 句柄。
fn spawn_shutdown(library: Library, shutdown: Option<PluginShutdownFn>) {
    // spawn 失败时闭包会被丢弃（Library 随之 drop → FreeLibrary），
    // 因此用共享槽位持有载荷：失败分支只泄露、不释放，避免在插件线程
    // 可能仍在运行时卸载 DLL。
    let payload = std::sync::Arc::new(Mutex::new(Some((library, shutdown))));
    let owned = payload.clone();
    // 计入"正在卸载"计数，供退出路径在有限时间内等待 shutdown 完成。
    shutdown_started();
    let spawn_result = std::thread::Builder::new().name("plugin-shutdown".to_string()).spawn(move || {
        let taken = owned.lock().ok().and_then(|mut slot| slot.take());
        if let Some((library, shutdown)) = taken {
            shutdown_now(library, shutdown);
        }
        shutdown_finished();
    });
    if spawn_result.is_err() {
        // 极端情况下无法创建线程：让 DLL 常驻到进程退出（由 OS 回收）。
        // 宁可泄漏，也不能在插件线程仍可能执行其代码时 FreeLibrary。
        std::mem::forget(payload);
        shutdown_finished();
    }
}

/// 同步执行 `plugin_shutdown` 并释放 DLL 句柄，返回时 DLL 已 FreeLibrary。
///
/// 热插拔的卸载工作线程必须走这条同步路径：只有确认旧句柄已释放，
/// 同一 DLL 的重新加载才不会与本次卸载交错。
fn shutdown_now(library: Library, shutdown: Option<PluginShutdownFn>) {
    if let Some(shutdown) = shutdown {
        unsafe { shutdown() };
    }
    // shutdown 已完成，插件自己的线程都已结束，此时才可以卸载 DLL。
    drop(library);
}

// =====================================================================
//  卸载完工计数（退出路径用有限时间等待）
//  ---------------------------------------------------------------------
//  Drop 只是投递任务，调用方无法知道 plugin_shutdown 何时结束。退出时如果立刻
//  结束进程，插件可能来不及清理自己的线程/资源。这里用一个计数 + 条件变量
//  提供"等待全部卸载完成，但有超时上限"的能力。
// =====================================================================

static SHUTDOWN_IN_FLIGHT: Mutex<usize> = Mutex::new(0);
static SHUTDOWN_DONE: std::sync::Condvar = std::sync::Condvar::new();

fn shutdown_started() {
    if let Ok(mut n) = SHUTDOWN_IN_FLIGHT.lock() {
        *n += 1;
    }
}

fn shutdown_finished() {
    if let Ok(mut n) = SHUTDOWN_IN_FLIGHT.lock() {
        *n = n.saturating_sub(1);
        SHUTDOWN_DONE.notify_all();
    }
}

/// 等待所有已投递的 `plugin_shutdown` 结束，最多等待 `timeout`。
/// 返回是否在超时前全部完成。
pub fn wait_for_shutdowns(timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    let mut guard = match SHUTDOWN_IN_FLIGHT.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    while *guard > 0 {
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let (g, _) = match SHUTDOWN_DONE.wait_timeout(guard, deadline - now) {
            Ok(pair) => pair,
            Err(_) => {
                // 锁被投毒：无法确认剩余卸载进度，按超时处理。
                return false;
            }
        };
        guard = g;
    }
    true
}

// =====================================================================
//  PluginHandleV1：v1 插件（label + value + unit 三段式，1×1 网格）
// =====================================================================
pub struct PluginHandleV1 {
    /// 动态库句柄（保持 alive 直到 drop；卸载在清理线程完成）
    library: Option<Library>,
    /// 插件元信息
    info: SafePluginInfo,
    /// fetch_fn 函数指针
    fetch_fn: PluginFetchFn,
    /// shutdown 函数指针（None 表示插件没有 shutdown）
    shutdown_fn: Option<PluginShutdownFn>,
    /// 本插件的 metric 位掩码（bit i 对应 metrics_info()[i]）。
    mask: AtomicU32,
    /// 宿主侧失败隔离状态
    fault: PluginFault,
}

impl PluginHandle for PluginHandleV1 {
    fn id(&self) -> &str {
        &self.info.id
    }

    fn info(&self) -> &SafePluginInfo {
        &self.info
    }

    fn abi_version(&self) -> u32 {
        ABI_VERSION_V1
    }

    fn set_mask(&self, mask: u32) {
        self.mask.store(mask, Ordering::Relaxed);
    }

    fn grid(&self) -> GridRequest {
        GridRequest::CELL_1X1
    }

    fn fetch(&self) -> Vec<Metric> {
        if self.fault.is_failed() {
            return Vec::new();
        }
        let mask = self.mask.load(Ordering::Relaxed);
        if mask == 0 {
            return Vec::new();
        }
        let pid = &self.info.id;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut count: u32 = 0;
            let v_ptr = unsafe { (self.fetch_fn)(mask, &mut count) };
            if v_ptr.is_null() || count == 0 {
                return Vec::new();
            }
            unsafe { std::slice::from_raw_parts(v_ptr, count as usize) }
                .iter()
                .map(|mv| {
                    let label_key = unsafe { ffi_str(mv.label) };
                    let unit_key = unsafe { ffi_str(mv.unit) };
                    Metric::V1(SafeMetricValue {
                        metric_id: unsafe { ffi_str(mv.metric_id) },
                        label: translate_with_pipe(pid, &label_key),
                        value: mv.value,
                        decimals: mv.decimals,
                        unit: translate_with_pipe(pid, &unit_key),
                        level: mv.level,
                    })
                })
                .collect()
        }));
        match res {
            Ok(v) => v,
            Err(_) => {
                eprintln!("[plugin-manager] plugin {} v1 fetch panicked", pid);
                self.fault.mark(format!("{pid}: v1 fetch 触发宿主 panic"));
                Vec::new()
            }
        }
    }

    fn push_config(&self, _key: &str, _value: &str) -> bool {
        false
    }

    fn is_failed(&self) -> bool {
        self.fault.is_failed()
    }

    fn take_failure_report(&self) -> Option<String> {
        self.fault.take_report()
    }

    fn shutdown_blocking(&mut self) {
        if let Some(library) = self.library.take() {
            shutdown_now(library, self.shutdown_fn.take());
        }
    }
}
impl Drop for PluginHandleV1 {
    fn drop(&mut self) {
        // 投递到清理线程，Drop 立即返回（不阻塞 UI / 退出流程）。
        if let Some(library) = self.library.take() {
            spawn_shutdown(library, self.shutdown_fn.take());
        }
    }
}
// =====================================================================
//  PluginHandleV2：v2 插件（cells 数组整文本模式，m×n 网格，支持配置项）
// =====================================================================
pub struct PluginHandleV2 {
    /// 动态库句柄（保持 alive 直到 drop；卸载在清理线程完成）
    library: Option<Library>,
    /// 插件元信息
    info: SafePluginInfo,
    /// fetch 函数指针（返回单个 MetricValueV2 指针，无 count_out）
    fetch_fn: PluginFetchV2Fn,
    /// v2 配置推送函数指针
    config_update_fn: Option<PluginConfigUpdateFn>,
    /// shutdown 函数指针
    shutdown_fn: Option<PluginShutdownFn>,
    /// 键盘钩子函数指针（input_mask & INPUT_KEYBOARD 时存在）
    keyboard_hook_fn: Option<PluginKeyboardHookFn>,
    /// 本插件的 metric 位掩码（bit 0 = 插件整体开关）
    mask: AtomicU32,
    /// 网格申请（来自 PluginInfoV2.grid，单个）
    grid: GridRequest,
    /// 输入事件掩码（来自 PluginInfoV2.input_mask）
    input_mask: u32,
    /// 是否为覆盖模式（来自 PluginInfoV2.display_mode == 1）
    is_overlay: bool,
    /// 宿主侧失败隔离状态
    fault: PluginFault,
}

impl PluginHandle for PluginHandleV2 {
    fn id(&self) -> &str {
        &self.info.id
    }

    fn info(&self) -> &SafePluginInfo {
        &self.info
    }

    fn abi_version(&self) -> u32 {
        ABI_VERSION_V2
    }

    fn set_mask(&self, mask: u32) {
        self.mask.store(mask, Ordering::Relaxed);
    }

    fn grid(&self) -> GridRequest {
        self.grid
    }

    fn is_overlay(&self) -> bool {
        self.is_overlay
    }

    fn fetch(&self) -> Vec<Metric> {
        if self.fault.is_failed() {
            return Vec::new();
        }
        let mask = self.mask.load(Ordering::Relaxed);
        if mask == 0 {
            return Vec::new();
        }
        let pid = &self.info.id;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let v_ptr = unsafe { (self.fetch_fn)(mask) };
            if v_ptr.is_null() {
                return Vec::new();
            }
            let mv = unsafe { &*v_ptr };
            vec![Metric::V2(SafeMetricValueV2 { cells: unsafe { read_cstring_array(mv.cells) }, level: mv.level })]
        }));
        match res {
            Ok(v) => v,
            Err(_) => {
                eprintln!("[plugin-manager] plugin {} v2 fetch panicked", pid);
                self.fault.mark(format!("{pid}: v2 fetch 触发宿主 panic"));
                Vec::new()
            }
        }
    }
    fn push_config(&self, key: &str, value: &str) -> bool {
        if self.fault.is_failed() {
            return false;
        }
        let fn_ptr = match self.config_update_fn {
            Some(f) => f,
            None => return false,
        };
        let c_key = match std::ffi::CString::new(key) {
            Ok(c) => c,
            Err(_) => return false,
        };
        let c_val = match std::ffi::CString::new(value) {
            Ok(c) => c,
            Err(_) => return false,
        };
        unsafe { fn_ptr(c_key.as_ptr(), c_val.as_ptr()) }
    }

    fn input_mask(&self) -> u32 {
        self.input_mask
    }

    fn keyboard_hook_fn_ptr(&self) -> Option<PluginKeyboardHookFn> {
        // mask==0 = 插件整体被关闭：不提供钩子指针，杜绝后台仍生效（接受输入）。
        if self.mask.load(Ordering::Relaxed) == 0 || self.fault.is_failed() {
            return None;
        }
        self.keyboard_hook_fn
    }

    fn raw_keyboard_hook_fn(&self) -> Option<PluginKeyboardHookFn> {
        self.keyboard_hook_fn
    }

    fn is_failed(&self) -> bool {
        self.fault.is_failed()
    }

    fn take_failure_report(&self) -> Option<String> {
        self.fault.take_report()
    }

    fn shutdown_blocking(&mut self) {
        if let Some(library) = self.library.take() {
            shutdown_now(library, self.shutdown_fn.take());
        }
    }
}
impl Drop for PluginHandleV2 {
    fn drop(&mut self) {
        // 投递到清理线程，Drop 立即返回（不阻塞 UI / 退出流程）。
        if let Some(library) = self.library.take() {
            spawn_shutdown(library, self.shutdown_fn.take());
        }
    }
}

// =====================================================================
//  PluginHandleV3：v3 插件（自绘 + 键盘/剪贴板事件，m×n 网格，m∈{1,2}, n∈{1,2,3}）
// ---------------------------------------------------------------------
//  v3 与 v2 的区别：
//   1) fetch 返回 bool（是否需要重绘），不返回数据指针
//   2) 实际渲染由 plugin_render 完成，宿主调它并把 D2D 区域交出去
//   3) 可选导出 plugin_keyboard_hook / plugin_clipboard_event
//   4) init 时宿主传入 HostApiV3（含渲染函数表 + 位图管理 + request_redraw）
// =====================================================================
pub struct PluginHandleV3 {
    /// 动态库句柄（保持 alive 直到 drop；卸载在清理线程完成）
    library: Option<Library>,
    info: SafePluginInfo,
    /// v3 fetch：(mask) -> bool，返回是否需要重绘
    fetch_fn: PluginFetchV3Fn,
    /// v3 render：(target, rect, dpi_scale) 自绘
    render_fn: PluginRenderFn,
    /// 可选：键盘钩子回调
    keyboard_hook_fn: Option<PluginKeyboardHookFn>,
    /// 可选：剪贴板变更回调
    clipboard_event_fn: Option<PluginClipboardEventFn>,
    /// 可选：配置推送
    config_update_fn: Option<PluginConfigUpdateFn>,
    /// 可选：shutdown
    shutdown_fn: Option<PluginShutdownFn>,
    mask: AtomicU32,
    /// 加载时声明的网格；插件运行期未改变（或读取失败）时作为兜底
    grid: GridRequest,
    /// plugin_get_info 原生指针。v3 允许插件运行期改变占格（如示波器开关），
    /// 每次布局采集通过它重新读取当前 grid。
    get_info_fn: PluginGetInfoV3Fn,
    /// 输入事件掩码（INPUT_KEYBOARD / INPUT_CLIPBOARD）
    input_mask: u32,
    /// 是否为覆盖模式（来自 PluginInfoV3.display_mode == Overlay）
    is_overlay: bool,
    /// 宿主侧失败隔离状态
    fault: PluginFault,
}

impl PluginHandle for PluginHandleV3 {
    fn id(&self) -> &str {
        &self.info.id
    }

    fn info(&self) -> &SafePluginInfo {
        &self.info
    }

    fn abi_version(&self) -> u32 {
        ABI_VERSION_V3
    }

    fn set_mask(&self, mask: u32) {
        self.mask.store(mask, Ordering::Relaxed);
    }

    fn grid(&self) -> GridRequest {
        // v3 插件可在运行期改变占格（如音乐播放器关闭示波器后从 2×2 收成 2×1）。
        // 每次布局采集重新读一次 plugin_get_info；失败或非法值退回加载时声明。
        if self.fault.is_failed() {
            return self.grid;
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let info = unsafe { (self.get_info_fn)() };
            if info.is_null() {
                return None;
            }
            let grid = unsafe { (*info).grid };
            grid.is_valid().then_some(grid)
        }));
        res.ok().flatten().unwrap_or(self.grid)
    }

    fn is_overlay(&self) -> bool {
        self.is_overlay
    }

    fn fetch(&self) -> Vec<Metric> {
        if self.fault.is_failed() {
            return Vec::new();
        }
        let mask = self.mask.load(Ordering::Relaxed);
        if mask == 0 {
            return Vec::new();
        }
        let pid = &self.info.id;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let visible = unsafe { (self.fetch_fn)(mask) };
            if visible {
                vec![Metric::V3(V3Marker { plugin_id: self.info.id.clone() })]
            } else {
                Vec::new()
            }
        }));
        match res {
            Ok(v) => v,
            Err(_) => {
                eprintln!("[plugin-manager] plugin {} v3 fetch panicked", pid);
                self.fault.mark(format!("{pid}: v3 fetch 触发宿主 panic"));
                Vec::new()
            }
        }
    }

    fn push_config(&self, key: &str, value: &str) -> bool {
        if self.fault.is_failed() {
            return false;
        }
        let fn_ptr = match self.config_update_fn {
            Some(f) => f,
            None => return false,
        };
        let c_key = match std::ffi::CString::new(key) {
            Ok(c) => c,
            Err(_) => return false,
        };
        let c_val = match std::ffi::CString::new(value) {
            Ok(c) => c,
            Err(_) => return false,
        };
        unsafe { fn_ptr(c_key.as_ptr(), c_val.as_ptr()) }
    }

    fn render_fn(&self) -> Option<PluginRenderFn> {
        if self.fault.is_failed() {
            return None;
        }
        Some(self.render_fn)
    }

    fn input_mask(&self) -> u32 {
        self.input_mask
    }

    fn keyboard_hook(&self, event: &KeyEvent) -> bool {
        // mask==0 = 插件被关闭：不再消费输入事件，后台一律不生效。
        if self.mask.load(Ordering::Relaxed) == 0 || self.fault.is_failed() {
            return false;
        }
        let fn_ptr = match self.keyboard_hook_fn {
            Some(f) => f,
            None => return false,
        };
        unsafe { fn_ptr(event as *const KeyEvent) }
    }

    fn clipboard_event(&self, event: &ClipboardEvent) {
        // mask==0 = 插件被关闭：忽略剪贴板变更，后台不采集。
        if self.mask.load(Ordering::Relaxed) == 0 || self.fault.is_failed() {
            return;
        }
        if let Some(fn_ptr) = self.clipboard_event_fn {
            unsafe { fn_ptr(event as *const ClipboardEvent) };
        }
    }

    fn keyboard_hook_fn_ptr(&self) -> Option<PluginKeyboardHookFn> {
        if self.mask.load(Ordering::Relaxed) == 0 || self.fault.is_failed() {
            return None;
        }
        self.keyboard_hook_fn
    }

    fn clipboard_event_fn_ptr(&self) -> Option<PluginClipboardEventFn> {
        if self.mask.load(Ordering::Relaxed) == 0 || self.fault.is_failed() {
            return None;
        }
        self.clipboard_event_fn
    }

    fn raw_render_fn(&self) -> Option<PluginRenderFn> {
        Some(self.render_fn)
    }

    fn raw_keyboard_hook_fn(&self) -> Option<PluginKeyboardHookFn> {
        self.keyboard_hook_fn
    }

    fn raw_clipboard_event_fn(&self) -> Option<PluginClipboardEventFn> {
        self.clipboard_event_fn
    }

    fn is_failed(&self) -> bool {
        self.fault.is_failed()
    }

    fn take_failure_report(&self) -> Option<String> {
        self.fault.take_report()
    }

    fn shutdown_blocking(&mut self) {
        if let Some(library) = self.library.take() {
            shutdown_now(library, self.shutdown_fn.take());
        }
    }
}

impl Drop for PluginHandleV3 {
    fn drop(&mut self) {
        // 投递到清理线程，Drop 立即返回（不阻塞 UI / 退出流程）。
        if let Some(library) = self.library.take() {
            spawn_shutdown(library, self.shutdown_fn.take());
        }
    }
}

// =====================================================================
//  自动发现 + 加载
//  ---------------------------------------------------------------------
//  插件集合的权威来源是 resources/plugins.json（由 scripts/plugins.mjs 依据
//  cargo metadata 生成，与 DLL 一起打包）。清单存在时只加载清单声明的文件：
//  声明了但文件缺失 = 明确错误，不静默跳过。
//  清单缺失（老包/被删）才回退到目录扫描，且这条回退必须在 load_errors 里可见。
// =====================================================================

/// 插件清单文件名（构建产物，与 DLL 同目录）。
const PLUGIN_MANIFEST_FILE: &str = "plugins.json";

#[derive(serde::Deserialize)]
struct PluginManifest {
    /// 生成清单时的构建 profile（debug / release）。
    profile: String,
    plugins: Vec<PluginManifestEntry>,
}

#[derive(serde::Deserialize)]
struct PluginManifestEntry {
    /// resources 目录内的文件名（例如 nvml_plugin.dll）。
    file: String,
}

fn read_plugin_manifest(path: &std::path::Path) -> Result<PluginManifest, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读取失败：{e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("格式错误：{e}"))
}

/// 插件的重载来源：资源目录 + 文件名。
/// 热插拔重新加载时据此重新 `Library::new`，不依赖发现阶段的扫描顺序。
#[derive(Debug, Clone)]
pub struct PluginSource {
    pub dir: std::path::PathBuf,
    pub file: String,
}

/// 发现阶段成功加载的插件 + 它的来源。
pub struct LoadedPlugin {
    pub source: PluginSource,
    pub handle: Box<dyn PluginHandle>,
}

impl dyn PluginHandle {
    /// 自动发现插件：优先按清单加载 resources 目录里的 DLL。
    pub fn discover_all(app: &AppHandle) -> Result<(Vec<LoadedPlugin>, Vec<AppError>), AppError> {
        // Tauri 2 的 resource_dir() 行为因平台/版本而异：
        //   dev 模式 → src-tauri/
        //   release 模式 → exe 所在目录 或 exe所在目录/resources/（取决于 Tauri 版本）
        // 资源文件（bundle.resources: ["resources/*"]）在打包后位于 <安装目录>/resources/ 下。
        // 为覆盖所有情况，依次尝试多个候选目录，取第一个含 .dll 的。
        let resource_base = app.path().resource_dir().ok();
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));

        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Some(ref base) = resource_base {
            candidates.push(base.join("resources"));
            candidates.push(base.clone());
        }
        if let Some(ref exe) = exe_dir {
            candidates.push(exe.join("resources"));
            candidates.push(exe.clone());
        }

        let expected_ext = if cfg!(target_os = "windows") { "dll" } else { "so" };
        let scan_dir = candidates
            .iter()
            .find(|d| {
                d.is_dir()
                    && std::fs::read_dir(d)
                        .ok()
                        .map(|entries| {
                            entries
                                .filter_map(|e| e.ok())
                                .any(|e| e.path().extension().and_then(|x| x.to_str()).map_or(false, |x| x.eq_ignore_ascii_case(expected_ext)))
                        })
                        .unwrap_or(false)
            })
            .cloned()
            .ok_or_else(|| {
                let tried = candidates.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join("; ");
                AppError::StartupFailed(crate::t!("error.resource_dir", tried))
            })?;

        let mut plugins: Vec<LoadedPlugin> = Vec::new();
        let mut errors: Vec<AppError> = Vec::new();

        match read_plugin_manifest(&scan_dir.join(PLUGIN_MANIFEST_FILE)) {
            Ok(manifest) => {
                // profile 不一致 = debug/release DLL 混用，宁可让用户看到提示也不静默。
                let build_profile = if cfg!(debug_assertions) { "debug" } else { "release" };
                if !manifest.profile.eq_ignore_ascii_case(build_profile) {
                    errors.push(AppError::StartupFailed(format!(
                        "插件清单的 profile 为 {}，当前程序为 {}，可能混入了其它 profile 的 DLL",
                        manifest.profile, build_profile
                    )));
                }
                for entry in &manifest.plugins {
                    let path = scan_dir.join(&entry.file);
                    if !path.is_file() {
                        // 清单声明但文件缺失：明确上报，不静默跳过。
                        errors.push(AppError::PluginError(format!("插件清单声明的 {} 在 {} 中不存在", entry.file, scan_dir.display())));
                        continue;
                    }
                    match load_plugin(&scan_dir, &entry.file) {
                        Ok(Some(p)) => plugins.push(LoadedPlugin { source: PluginSource { dir: scan_dir.clone(), file: entry.file.clone() }, handle: p }),
                        Ok(None) => continue,
                        Err(e) => errors.push(e),
                    }
                }
            }
            Err(reason) => {
                // 没有清单：回退目录扫描（老包或清单被删）。回退必须可见。
                errors.push(AppError::StartupFailed(format!(
                    "未读取到插件清单 {}（{}），已回退按文件名扫描插件目录",
                    scan_dir.join(PLUGIN_MANIFEST_FILE).display(),
                    reason
                )));
                let entries = std::fs::read_dir(&scan_dir)?;
                for entry in entries.flatten() {
                    let path = entry.path();
                    let is_plugin = path.extension().and_then(|ext| ext.to_str()).map_or(false, |ext| ext.eq_ignore_ascii_case(expected_ext));
                    if !is_plugin {
                        continue;
                    }
                    let file_name = match path.file_name().and_then(|n| n.to_str()) {
                        Some(n) => n,
                        None => continue,
                    };
                    let stem = match path.file_stem().and_then(|s| s.to_str()) {
                        Some(s) => s.to_ascii_lowercase(),
                        None => continue,
                    };
                    // 只处理符合插件命名约定的文件，避免把同目录的系统运行库/残留 DLL
                    // 当成插件反复尝试加载（见 matches_plugin_naming 的依据说明）。
                    if !matches_plugin_naming(&stem) {
                        eprintln!("[plugin-manager][debug] 跳过非插件命名文件: {file_name}");
                        continue;
                    }
                    match load_plugin(&scan_dir, file_name) {
                        Ok(Some(p)) => plugins.push(LoadedPlugin {
                            source: PluginSource { dir: scan_dir.clone(), file: file_name.to_string() },
                            handle: p,
                        }),
                        Ok(None) => continue,
                        Err(e) => errors.push(e),
                    }
                }
            }
        }
        Ok((plugins, errors))
    }
}

/// 插件 DLL 命名约定：文件 stem 以 `_plugin` 或 `_monitor` 结尾（不区分大小写）。
///
/// 依据：仓库内全部插件包的 lib 名/构建产物——
///   nvml_plugin、sysinfo_plugin、amdgpu_plugin、weather_plugin、clipboard_plugin、
///   music_player_plugin、smzdm_plugin、email_monitor_plugin（以 `_plugin` 结尾），
///   mic_camera_monitor（旧命名，以 `_monitor` 结尾）。
/// 同目录的其它 DLL（如 mateinfinity_lib.dll、系统运行库、残留文件）不按插件加载。
fn matches_plugin_naming(stem: &str) -> bool {
    stem.ends_with("_plugin") || stem.ends_with("_monitor")
}

/// 加载单个 DLL：先查 abi_version，再按版本走不同分支。
/// 返回 Box<dyn PluginHandle>，调用方无需关心具体版本。
///
/// 发现阶段与热插拔重新加载共用此入口：重新加载只是换一个线程再调一次，
/// 老 DLL（无 plugin_info_size / 无 plugin_shutdown）走与首次加载完全相同的降级分支。
pub(crate) fn load_plugin(resource_dir: &std::path::Path, plugin_name: &str) -> Result<Option<Box<dyn PluginHandle>>, AppError> {
    let path = resource_dir.join(plugin_name);
    let library = match unsafe { Library::new(&path) } {
        Ok(lib) => lib,
        Err(e) => {
            // 加载失败就必然拿不到 plugin_abi_version：多半是同目录的系统运行库、
            // 依赖缺失或架构不符的残留 DLL。按 debug 级日志跳过，不污染用户错误弹窗。
            eprintln!("[plugin-manager][debug] 跳过 {plugin_name}：DLL 加载失败（{e}）");
            return Ok(None);
        }
    };

    // 1. 查 abi_version（必须存在）。无此符号说明不是本 ABI 插件，debug 级跳过
    let abi_version: u32 = {
        let abi_fn: Symbol<PluginAbiVersionFn> = match unsafe { library.get::<PluginAbiVersionFn>(b"plugin_abi_version") } {
            Ok(f) => f,
            Err(_) => {
                eprintln!("[plugin-manager][debug] 跳过 {plugin_name}：未导出 plugin_abi_version");
                return Ok(None);
            }
        };
        unsafe { abi_fn() }
    };

    match abi_version {
        ABI_VERSION_V1 => load_v1(library, plugin_name).map(|opt| opt.map(|p| Box::new(p) as Box<dyn PluginHandle>)),
        ABI_VERSION_V2 => load_v2(library, plugin_name).map(|opt| opt.map(|p| Box::new(p) as Box<dyn PluginHandle>)),
        ABI_VERSION_V3 => load_v3(library, plugin_name).map(|opt| opt.map(|p| Box::new(p) as Box<dyn PluginHandle>)),
        _ => Err(AppError::PluginError(crate::t!("error.unknown_abi", plugin_name, abi_version))),
    }
}

/// 翻译回调：插件通过 HostApi.translate 请求主程序翻译 i18n key。
///
/// 参数：
///   - `plugin_id`: 插件标识符（如 "weather"），与 lang/{plugin_id}/ 目录对应
///   - `key`: 翻译键（如 "status.loading"）
///   - `buffer`: 输出缓冲区（UTF-8，NUL 结尾）
///   - `buffer_size`: buffer 容量（字节）
///
/// 返回值：实际写入的字节数（含 NUL），0 表示翻译失败或缓冲区不足。
extern "C" fn translate_callback(
    plugin_id: *const c_char,
    key: *const c_char,
    buffer: *mut c_char,
    buffer_size: u32,
) -> u32 {
    if plugin_id.is_null() || key.is_null() || buffer.is_null() || buffer_size == 0 {
        return 0;
    }
    let pid = unsafe { CStr::from_ptr(plugin_id) }.to_string_lossy();
    let key_str = unsafe { CStr::from_ptr(key) }.to_string_lossy();
    let translated = translate_with_pipe(&pid, &key_str);

    let bytes = translated.as_bytes();
    let needed = bytes.len() + 1; // +1 for NUL
    if needed > buffer_size as usize {
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer as *mut u8, bytes.len());
        *buffer.add(bytes.len()) = 0; // NUL terminator
    }
    needed as u32
}

// =====================================================================
//  宿主回调表（'static）
//  ---------------------------------------------------------------------
//  插件可能在 init 时保存指针，因此回调表必须是 'static 常量，
//  不能把栈上的临时结构体地址交给插件（init 返回后即悬垂）。
// =====================================================================

/// v3 渲染函数表：函数指针永不变化，进程内只构造一次。
static RENDER_API: OnceLock<HostRenderApi> = OnceLock::new();
/// v1/v2 HostApi：进程内只构造一次，生命周期 = 进程。
static HOST_API: OnceLock<HostApi> = OnceLock::new();
/// v3 HostApiV3：进程内只构造一次，生命周期 = 进程。
static HOST_API_V3: OnceLock<HostApiV3> = OnceLock::new();

fn render_api() -> &'static HostRenderApi {
    RENDER_API.get_or_init(|| HostRenderApi {
        draw_text: Some(crate::monitor::taskbar::engine::render::host_api::draw_text),
        fill_rect: Some(crate::monitor::taskbar::engine::render::host_api::fill_rect),
        draw_rect: Some(crate::monitor::taskbar::engine::render::host_api::draw_rect),
        draw_line: Some(crate::monitor::taskbar::engine::render::host_api::draw_line),
        draw_circle: Some(crate::monitor::taskbar::engine::render::host_api::draw_circle),
        draw_bitmap: Some(crate::monitor::taskbar::engine::render::host_api::draw_bitmap),
        push_clip: Some(crate::monitor::taskbar::engine::render::host_api::push_clip),
        pop_clip: Some(crate::monitor::taskbar::engine::render::host_api::pop_clip),
    })
}

fn host_api() -> &'static HostApi {
    HOST_API.get_or_init(|| HostApi {
        alert: None,
        log: None,
        get_config: None,
        get_timestamp: None,
        translate: Some(translate_callback),
        request_pet_motion: None,
    })
}

fn host_api_v3() -> &'static HostApiV3 {
    HOST_API_V3.get_or_init(|| HostApiV3 {
        alert: None,
        log: None,
        get_config: None,
        get_timestamp: None,
        translate: Some(translate_callback),
        render_api: render_api() as *const HostRenderApi,
        create_bitmap: Some(crate::monitor::taskbar::engine::render::host_api::create_bitmap),
        destroy_bitmap: Some(crate::monitor::taskbar::engine::render::host_api::destroy_bitmap),
        request_redraw: Some(crate::monitor::taskbar::engine::render::host_api::request_redraw),
        request_layout_change: Some(crate::monitor::taskbar::engine::render::host_api::request_layout_change),
        request_pet_motion: None,
        target_epoch: Some(crate::monitor::taskbar::engine::render::host_api::target_epoch),
    })
}

/// 探测插件可选的 `plugin_info_size()` 导出。
/// 老 DLL 没有这个导出 → None，宿主按该 ABI 版本的最小基线布局解释结构体。
fn probe_info_size(library: &Library) -> Option<usize> {
    let sym: Symbol<PluginInfoSizeFn> = unsafe { library.get(b"plugin_info_size") }.ok()?;
    Some(unsafe { (*sym)() })
}

// =====================================================================
//  init 成功后的加载守卫
//  ---------------------------------------------------------------------
//  init 返回 1 之后，若 get_info / plugin_fetch 等后续符号缺失或格式不符，
//  直接丢弃 library 会让插件停在"已初始化但宿主放弃"的半初始化状态
//  （插件线程、全局资源仍在）。Drop 时先调 plugin_shutdown，再释放 DLL 句柄。
// =====================================================================
struct InitGuard<'a> {
    library: &'a Library,
    armed: bool,
}

impl<'a> InitGuard<'a> {
    fn new(library: &'a Library) -> Self {
        Self { library, armed: false }
    }

    /// init 成功后才布防：只有真正初始化过的插件才需要 shutdown。
    fn arm(&mut self) {
        self.armed = true;
    }

    /// 加载完全成功：撤销守卫，shutdown 交给句柄的 Drop。
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for InitGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(sym) = unsafe { self.library.get::<PluginShutdownFn>(b"plugin_shutdown") } {
            let shutdown: PluginShutdownFn = *sym;
            unsafe { shutdown() };
        }
    }
}

// ---- v1 加载路径 ----
// 顺序：init（插件做硬件探测、组装元信息）→ get_info（直接拿组装好的数据）→ fetch/shutdown
fn load_v1(library: Library, plugin_name: &str) -> Result<Option<PluginHandleV1>, AppError> {
    let mut guard = InitGuard::new(&library);

    // 1. init：1=成功，0=系统不支持（静默跳过），其他=失败
    //    init 成功后才布防：后续任一步失败都会先调 plugin_shutdown 再卸载 DLL。
    if let Ok(init_fn) = unsafe { library.get::<PluginInitFn>(b"plugin_init") } {
        let rc = unsafe { init_fn(host_api()) };
        match rc {
            1 => guard.arm(),
            0 => return Ok(None),
            _ => return Err(AppError::PluginError(crate::t!("error.init_failed", plugin_name, rc))),
        }
    }

    // 2. get_info：init 之后 插件已经初始化完成
    let get_info_fn_ptr: Symbol<PluginGetInfoFn> = unsafe { library.get(b"plugin_get_info") }?;
    let info_ptr = unsafe { get_info_fn_ptr() };
    if info_ptr.is_null() {
        return Err(AppError::PluginError(crate::t!("error.format_mismatch", plugin_name)));
    }
    let safe_info = unsafe { convert_plugin_info_v1(&*info_ptr) };

    // 3. fetch / shutdown 函数指针
    let fetch_fn: PluginFetchFn = *unsafe { library.get::<PluginFetchFn>(b"plugin_fetch") }?;
    let shutdown_fn = unsafe { library.get::<PluginShutdownFn>(b"plugin_shutdown").ok().map(|sym| *sym) };

    guard.disarm();
    Ok(Some(PluginHandleV1 { library: Some(library), info: safe_info, fetch_fn, shutdown_fn, mask: AtomicU32::new(0), fault: PluginFault::new() }))
}

// ---- v2 加载路径 ----
// 顺序同 v1：init → get_info → fetch/shutdown
fn load_v2(library: Library, plugin_name: &str) -> Result<Option<PluginHandleV2>, AppError> {
    let mut guard = InitGuard::new(&library);

    // 1. init
    if let Ok(init_fn) = unsafe { library.get::<PluginInitFn>(b"plugin_init") } {
        let rc = unsafe { init_fn(host_api()) };
        match rc {
            1 => guard.arm(),
            0 => return Ok(None),
            _ => return Err(AppError::PluginError(crate::t!("error.init_failed", plugin_name, rc))),
        }
    }

    // 2. get_info：先做长度协商，只读取 DLL 实际包含的字段
    let get_info_fn_ptr: Symbol<PluginGetInfoV2Fn> = unsafe { library.get(b"plugin_get_info") }?;
    let info_ptr = unsafe { get_info_fn_ptr() };
    if info_ptr.is_null() {
        return Err(AppError::PluginError(crate::t!("error.format_mismatch", plugin_name)));
    }
    let layout_size = probe_info_size(&library);
    if layout_size.is_none() {
        eprintln!("[plugin-manager][debug] {plugin_name} 未导出 plugin_info_size，按 v2 老布局解析（input_mask/display_mode 视为不支持）");
    }
    let safe_info = unsafe { convert_plugin_info_v2(info_ptr, layout_size) };
    // grid 属于老布局字段，任何 v2 DLL 都有，可直接读取。
    let grid = unsafe { (*info_ptr).grid };

    // 3. fetch / config_update / shutdown
    let fetch_fn: PluginFetchV2Fn = {
        let sym: Symbol<PluginFetchV2Fn> =
            unsafe { library.get(b"plugin_fetch").map_err(|_| AppError::PluginError(crate::t!("error.format_mismatch", plugin_name)))? };
        *sym
    };
    let config_update_fn = unsafe { library.get::<PluginConfigUpdateFn>(b"plugin_config_update").ok().map(|sym| *sym) };
    let shutdown_fn = unsafe { library.get::<PluginShutdownFn>(b"plugin_shutdown").ok().map(|sym| *sym) };

    // 4. 键盘钩子（v2 与 v3 共用签名 PluginKeyboardHookFn）。
    //
    //    老布局 v2 DLL 没有 input_mask 字段（会被长度协商忽略），但它若导出了
    //    `plugin_keyboard_hook`，说明这是按新 ABI 构建、明确声明了键盘能力——
    //    导出符号是否存在是确定的，读取它不涉及任何结构体越界，因此据此恢复
    //    INPUT_KEYBOARD 位。老 DLL 从未导出过该符号（钩子类型与 input_mask 同批引入）。
    let keyboard_hook_fn = unsafe { library.get::<PluginKeyboardHookFn>(b"plugin_keyboard_hook").ok().map(|sym| *sym) };
    let input_mask = if keyboard_hook_fn.is_some() { safe_info.input_mask | INPUT_KEYBOARD } else { safe_info.input_mask };

    let grid = if grid.is_valid() { grid } else { GridRequest::CELL_2X1 };
    // display_mode：0=Tile（默认），1=Overlay。与 v3 复用同一组值。
    let is_overlay = safe_info.display_mode == monitor_plugin_abi::v3::DisplayMode::Overlay as u8;

    guard.disarm();
    Ok(Some(PluginHandleV2 {
        library: Some(library),
        info: safe_info,
        fetch_fn,
        config_update_fn,
        shutdown_fn,
        keyboard_hook_fn,
        mask: AtomicU32::new(0),
        grid,
        input_mask,
        is_overlay,
        fault: PluginFault::new(),
    }))
}

// ---- v3 加载路径 ----
// 顺序同 v1/v2：init → get_info → fetch/render/hooks/shutdown
//
// init 阶段宿主传入 HostApiV3（'static）。注意：它比 HostApi 多了渲染函数表，
// 且第 6 个槽位语义不同（render_api vs request_pet_motion），所以插件侧必须按
// PluginInitV3Fn（*const HostApiV3）解读，绝不能复用 v1/v2 的 HostApi 类型。
fn load_v3(library: Library, plugin_name: &str) -> Result<Option<PluginHandleV3>, AppError> {
    let mut guard = InitGuard::new(&library);

    // 1. init：传 HostApiV3 指针。类型上不再强转成 *const HostApi，
    //    让编译器检查传参类型与 v3 插件期望一致（布局不变量由 ABI crate 的
    //    编译期断言保证）。
    if let Ok(init_fn) = unsafe { library.get::<PluginInitV3Fn>(b"plugin_init") } {
        let rc = unsafe { init_fn(host_api_v3()) };
        match rc {
            1 => guard.arm(),
            0 => return Ok(None),
            _ => return Err(AppError::PluginError(crate::t!("error.init_failed", plugin_name, rc))),
        }
    }

    // 2. get_info：长度协商后再读取
    let get_info_fn_ptr: Symbol<PluginGetInfoV3Fn> = unsafe { library.get(b"plugin_get_info") }?;
    let get_info_fn: PluginGetInfoV3Fn = *get_info_fn_ptr;
    let info_ptr = unsafe { get_info_fn() };
    if info_ptr.is_null() {
        return Err(AppError::PluginError(crate::t!("error.format_mismatch", plugin_name)));
    }
    let layout_size = probe_info_size(&library);
    let safe_info = unsafe { convert_plugin_info_v3(info_ptr, layout_size) };
    let grid = unsafe { (*info_ptr).grid };

    // 3. fetch / render / 可选 hooks / config_update / shutdown
    let fetch_fn: PluginFetchV3Fn = *unsafe { library.get(b"plugin_fetch").map_err(|_| AppError::PluginError(crate::t!("error.format_mismatch", plugin_name)))? };
    let render_fn: PluginRenderFn = *unsafe { library.get(b"plugin_render").map_err(|_| AppError::PluginError(crate::t!("error.missing_render", plugin_name)))? };

    let input_mask = safe_info.input_mask;
    let keyboard_hook_fn = if (input_mask & INPUT_KEYBOARD) != 0 {
        unsafe { library.get::<PluginKeyboardHookFn>(b"plugin_keyboard_hook").ok().map(|sym| *sym) }
    } else {
        None
    };
    let clipboard_event_fn = if (input_mask & INPUT_CLIPBOARD) != 0 {
        unsafe { library.get::<PluginClipboardEventFn>(b"plugin_clipboard_event").ok().map(|sym| *sym) }
    } else {
        None
    };
    let config_update_fn = unsafe { library.get::<PluginConfigUpdateFn>(b"plugin_config_update").ok().map(|sym| *sym) };
    let shutdown_fn = unsafe { library.get::<PluginShutdownFn>(b"plugin_shutdown").ok().map(|sym| *sym) };

    // v3 允许 cols=3，v2 不允许。grid.is_valid() 已校验 rows/cols 范围。
    let grid = if grid.is_valid() { grid } else { GridRequest::CELL_2X2 };
    // display_mode：0=Tile（默认），1=Overlay。其他值统一按 Tile 处理。
    let is_overlay = safe_info.display_mode == monitor_plugin_abi::v3::DisplayMode::Overlay as u8;

    guard.disarm();
    Ok(Some(PluginHandleV3 {
        library: Some(library),
        info: safe_info,
        fetch_fn,
        render_fn,
        keyboard_hook_fn,
        clipboard_event_fn,
        config_update_fn,
        shutdown_fn,
        mask: AtomicU32::new(0),
        grid,
        get_info_fn,
        input_mask,
        is_overlay,
        fault: PluginFault::new(),
    }))
}

// =====================================================================
//  公共数据结构
// =====================================================================

#[derive(Debug, Clone, Serialize)]
pub struct SafePluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub abi_version: u32,
    pub metrics: Vec<SafeMetricInfo>,
    /// v2/v3 插件的配置项定义（v1 插件为空 Vec）
    pub config_items: Vec<SafeConfigItem>,
    /// v3 输入事件掩码（INPUT_KEYBOARD / INPUT_CLIPBOARD）。v1/v2 为 0。
    pub input_mask: u32,
    /// v3 显示模式（0=Tile 独立瓦片，1=Overlay 覆盖 v1 区域）。v1/v2 为 0。
    pub display_mode: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct SafeMetricInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
}

/// v2 插件配置项定义（前端直接消费此结构，不再额外造 View 层）
#[derive(Debug, Clone, Serialize)]
pub struct SafeConfigItem {
    pub key: String,
    pub label: String,
    pub kind: u32, // 0=text, 1=number, 2=select
    pub default_value: String,
    pub options: Vec<String>, // select 时的候选值（稳定机器标识，禁止翻译）；text/number 时为空
    /// 与 `options` 按下标平行的显示标签（由 get_plugins 按当前语言翻译后填充）。
    /// 为空表示未提供标签，前端应退化为直接用 `options` 当 label。
    pub option_labels: Vec<String>,
    pub description: String,
}

// =====================================================================
//  Metric：采集数据的 owned 包装层
//  ---------------------------------------------------------------------
//  FFI 返回的 MetricValue / MetricValueV2 含裸指针，不能长期持有。
//  这里转成 owned 的 SafeMetricValue / SafeMetricValueV2，再用 Metric enum
//  包装，统一交给 Renderable::render 转成 Cell。
//
//  分层：FFI 裸数据 → Metric（owned 数据）→ Cell（渲染输入）
//  唯一的版本 match 在 impl Renderable for Metric 里。
// =====================================================================

/// v1 metric 采集值（owned，对应 FFI 的 MetricValue）
#[derive(Debug, Clone)]
pub struct SafeMetricValue {
    pub metric_id: String,
    pub label: String,
    pub value: f64,
    pub decimals: u32,
    pub unit: String,
    pub level: u32,
}

/// v2 metric 采集值（owned，对应 FFI 的 MetricValueV2）
#[derive(Debug, Clone)]
pub struct SafeMetricValueV2 {
    pub cells: Vec<String>,
    pub level: u32,
}

/// 采集数据的版本包装。PluginHandle::fetch 返回 Vec<Metric>。
pub enum Metric {
    V1(SafeMetricValue),
    V2(SafeMetricValueV2),
    /// v3 不携带数据——v3 插件在 plugin_render 里自绘，fetch 只用于判断是否需要重绘。
    /// V3Marker 携带 plugin_id 用于构造排序 key。
    V3(V3Marker),
}

/// v3 metric 占位（无数据，仅携带 plugin_id 用于排序 key）
#[derive(Debug, Clone)]
pub struct V3Marker {
    pub plugin_id: String,
}

// =====================================================================
//  FFI 转换辅助函数
// =====================================================================

/// 安全地将 FFI 的 *const c_char 转为 String
unsafe fn ffi_str(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
    }
}

/// 一次性将 FFI 的 PluginInfo（v1）转为 SafePluginInfo
unsafe fn convert_plugin_info_v1(raw: &PluginInfo) -> SafePluginInfo {
    let metrics = unsafe { convert_metric_infos(raw.metrics, raw.metric_count) };
    SafePluginInfo {
        id: ffi_str(raw.id),
        name: ffi_str(raw.name),
        version: ffi_str(raw.version),
        author: ffi_str(raw.author),
        description: ffi_str(raw.description),
        abi_version: ABI_VERSION_V1,
        metrics,
        config_items: Vec::new(),
        input_mask: 0,
        display_mode: 0,
    }
}

/// 一次性将 FFI 的 PluginInfoV2 转为 SafePluginInfo。
///
/// v2 不再有 metric 概念，但 host 层为兼容前端开关 / mask / order 机制，
/// 构造 1 个伪 metric（id = plugin_id, name = plugin.name）。
/// 这样前端看到的 v2 插件就是一个单一开关，mask bit 0 即插件整体开关。
///
/// 长度协商：`layout_size` 为插件 `plugin_info_size()` 的返回值。
/// 只有确认 DLL 结构体包含尾部追加字段（REV1）时才读取；
/// 拿不到尺寸或尺寸偏小 → 按老布局（REV0）解释，input_mask / display_mode 视为 0。
/// 用裸指针做字段投影，避免为老 DLL 创建超出其实际大小的 `&PluginInfoV2`。
unsafe fn convert_plugin_info_v2(raw: *const PluginInfoV2, layout_size: Option<usize>) -> SafePluginInfo {
    let layout_end = layout_size.unwrap_or(PluginInfoV2::LAYOUT_SIZE_REV0);
    let has_tail = layout_end >= PluginInfoV2::LAYOUT_SIZE_REV1;
    let pid = unsafe { ffi_str((*raw).id) };
    let pname = unsafe { ffi_str((*raw).name) };
    let pdesc = unsafe { ffi_str((*raw).description) };
    let metrics = vec![SafeMetricInfo { id: pid.clone(), name: pname, description: pdesc, enabled: true }];
    let (config_count, configs_ptr) = unsafe { ((*raw).config_count, (*raw).configs) };
    let configs = if configs_ptr.is_null() || config_count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(configs_ptr, config_count as usize) }.iter().map(|c| unsafe { convert_config_item(c) }).collect()
    };
    SafePluginInfo {
        id: pid,
        name: unsafe { ffi_str((*raw).name) },
        version: unsafe { ffi_str((*raw).version) },
        author: unsafe { ffi_str((*raw).author) },
        description: unsafe { ffi_str((*raw).description) },
        abi_version: ABI_VERSION_V2,
        metrics,
        config_items: configs,
        input_mask: if has_tail { unsafe { (*raw).input_mask } } else { 0 },
        display_mode: if has_tail { unsafe { (*raw).display_mode } } else { 0 },
    }
}

/// 一次性将 FFI 的 PluginInfoV3 转为 SafePluginInfo。
///
/// v3 与 v2 类似：单 metric 占位（id=plugin_id），但携带 input_mask。
///
/// 长度协商规则见 [`PluginInfoV3::LAYOUT_SIZE_BASE`]：v3 自诞生即含两个字段，
/// 未导出尺寸的 v3 DLL 按基线读取是安全的；若 DLL 报告的尺寸小于基线
/// （异常/半新布局），则忽略这两个字段。
unsafe fn convert_plugin_info_v3(raw: *const PluginInfoV3, layout_size: Option<usize>) -> SafePluginInfo {
    let layout_end = layout_size.unwrap_or(PluginInfoV3::LAYOUT_SIZE_BASE);
    let has_tail = layout_end >= PluginInfoV3::LAYOUT_SIZE_BASE;
    let pid = unsafe { ffi_str((*raw).id) };
    let pname = unsafe { ffi_str((*raw).name) };
    let pdesc = unsafe { ffi_str((*raw).description) };
    let metrics = vec![SafeMetricInfo { id: pid.clone(), name: pname, description: pdesc, enabled: true }];
    let (config_count, configs_ptr) = unsafe { ((*raw).config_count, (*raw).configs) };
    let configs = if configs_ptr.is_null() || config_count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(configs_ptr, config_count as usize) }.iter().map(|c| unsafe { convert_config_item(c) }).collect()
    };
    SafePluginInfo {
        id: pid,
        name: unsafe { ffi_str((*raw).name) },
        version: unsafe { ffi_str((*raw).version) },
        author: unsafe { ffi_str((*raw).author) },
        description: unsafe { ffi_str((*raw).description) },
        abi_version: ABI_VERSION_V3,
        metrics,
        config_items: configs,
        input_mask: if has_tail { unsafe { (*raw).input_mask } } else { 0 },
        display_mode: if has_tail { unsafe { (*raw).display_mode } } else { 0 },
    }
}

/// 共用：从 *const MetricInfo 数组构造 SafeMetricInfo 列表
unsafe fn convert_metric_infos(ptr: *const MetricInfo, count: u32) -> Vec<SafeMetricInfo> {
    if ptr.is_null() || count == 0 {
        return Vec::new();
    }
    unsafe { std::slice::from_raw_parts(ptr, count as usize) }
        .iter()
        .map(|m| SafeMetricInfo { id: ffi_str(m.id), name: ffi_str(m.name), description: ffi_str(m.description), enabled: m.enabled })
        .collect()
}

/// 转换单个 ConfigItem 为 SafeConfigItem（解析 SELECT 的 NULL 结尾选项列表）
unsafe fn convert_config_item(raw: &ConfigItem) -> SafeConfigItem {
    let mut options: Vec<String> = Vec::new();
    if !raw.options.is_null() {
        let mut p = raw.options;
        let mut count = 0;
        while !(*p).is_null() && count < 256 {
            options.push(unsafe { ffi_str(*p) });
            p = unsafe { p.add(1) };
            count += 1;
        }
    }
    SafeConfigItem {
        key: unsafe { ffi_str(raw.key) },
        label: unsafe { ffi_str(raw.label) },
        kind: raw.kind,
        default_value: unsafe { ffi_str(raw.default_value) },
        options,
        option_labels: Vec::new(),
        description: unsafe { ffi_str(raw.description) },
    }
}

/// 读取 NULL 结尾的 `*const *const c_char` 数组为 Vec<String>。
/// 空指针或首个元素即 NULL 时返回空 Vec。
unsafe fn read_cstring_array(ptr: *const *const c_char) -> Vec<String> {
    let mut out = Vec::new();
    if ptr.is_null() {
        return out;
    }
    let mut p = ptr;
    let mut count = 0;
    unsafe {
        while !(*p).is_null() && count < 256 {
            out.push(ffi_str(*p));
            p = p.add(1);
            count += 1;
        }
    }
    out
}
