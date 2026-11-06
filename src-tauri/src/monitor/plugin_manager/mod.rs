// =====================================================================
//  plugin_manager/mod.rs
//  ---------------------------------------------------------------------
//  监控数据：自动发现插件 → 采集 → Cell 列表 → 交付渲染。
//
//  主程序不预设任何指标（不区分 CPU/GPU/内存/网络）。
//  插件提供什么，就显示什么。
//
//  架构：PluginManager 持有 Vec<Box<dyn PluginCollector>>，
//  fetch_cells 直接调 trait 方法的 fetch 拿 Cell，不再有中间 enum。
//
//  显示开关：
//   - JSON 配置 metric_enabled 有值时以 JSON 为准
//   - 没有时以插件 MetricInfo.enabled 为准（首次启动时自动写入 JSON）
// =====================================================================

pub mod plugin_handle;

use indexmap::IndexMap;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use tauri::{AppHandle, Emitter};

use plugin_handle::PluginHandle;
use monitor_plugin_abi::v3::{INPUT_CLIPBOARD, INPUT_KEYBOARD};

use crate::config::{MetricEnabledState, PluginConfigs};
use crate::error::AppError;
use crate::monitor::taskbar::engine::{Align, RenderCtx, Renderable, Tile};

// =====================================================================
//  PluginManager：插件数据的聚合器。
// =====================================================================
pub struct PluginManager {
    plugins: Vec<Box<dyn PluginHandle>>,
    /// 加载阶段 + 运行阶段收集到的错误（DLL 加载失败、全局钩子安装失败等）。
    /// 用 Mutex 是为了让运行期错误（如输入钩子安装失败）也能追加进同一队列，
    /// 复用既有的 get_plugin_load_errors / plugin-load-error 上报路径。
    load_errors: Mutex<Vec<String>>,
    /// 渲染顺序索引：key = `pluginId$metricId` → 在 metrics IndexMap 中的位置。
    /// 由 update_order fetch 时短锁读取，避免每秒重建索引。
    order_index: Mutex<IndexMap<String, usize>>,
    /// v2 插件文字对齐缓存：plugin_id → Align。由 update_alignments 写入。
    /// fetch 时短锁读取，传给 fetch_cells。
    alignments: Mutex<IndexMap<String, Align>>,
    /// 保证 fetch_tiles 互斥执行，防止采集线程与 Monitor 重排线程并发调用插件 fetch 造成 Use-After-Free
    fetch_mutex: Mutex<()>,
    /// 运行期失败上报用（PluginFault 的原因经既有 plugin-load-error 路径送达前端）
    app: AppHandle,
}

/// 已被宿主判定失败的插件 id 集合。
///
/// 渲染线程（painter）逐帧查询，避免对已隔离插件继续调用其自绘函数。
/// 只增不减：插件一旦失败即隔离到进程结束（不重启插件，避免反复踩坏状态）。
static FAILED_PLUGINS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn failed_plugins() -> &'static Mutex<HashSet<String>> {
    FAILED_PLUGINS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 查询插件是否已被隔离（供渲染线程快速判断，失败返回 false 即按正常路径处理）。
pub fn is_plugin_failed(plugin_id: &str) -> bool {
    failed_plugins().lock().map(|guard| guard.contains(plugin_id)).unwrap_or(false)
}

impl PluginManager {
    /// 自动扫描 resource 目录，加载所有合法插件 DLL。
    pub fn new(app_handle: &AppHandle) -> Result<Self, AppError> {
        let (plugins, errors) = <dyn PluginHandle>::discover_all(app_handle)?;
        let error_strings: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
        for e in &error_strings {
            eprintln!("[plugin-manager] {}", e);
        }
        let _ = app_handle.emit("plugin-load-error", &error_strings);
        Ok(Self {
            plugins,
            load_errors: Mutex::new(error_strings),
            order_index: Mutex::new(IndexMap::new()),
            alignments: Mutex::new(IndexMap::new()),
            fetch_mutex: Mutex::new(()),
            app: app_handle.clone(),
        })
    }

    /// 返回收集到的错误信息（供前端弹窗展示）
    pub fn load_errors(&self) -> Vec<String> {
        self.load_errors.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 记录运行期错误（例如全局键盘钩子安装失败），走与加载阶段相同的上报路径：
    /// 写入错误队列（前端主动查询可取到）+ emit plugin-load-error 事件（已打开界面可即时提示）。
    pub fn report_error(&self, app: &AppHandle, error: AppError) {
        let msg = error.to_string();
        eprintln!("[plugin-manager] {}", msg);
        self.load_errors.lock().unwrap_or_else(|e| e.into_inner()).push(msg.clone());
        let _ = app.emit("plugin-load-error", vec![msg]);
    }

    /// 返回所有插件列表
    pub fn all_plugins(&self) -> &Vec<Box<dyn PluginHandle>> {
        &self.plugins
    }

    /// 从所有插件各 fetch 一次原始数据，通过 Renderable::render 转成 Tile，
    /// 按渲染顺序排序后返回。采集线程使用（可等待锁）。
    pub fn fetch_tiles(&self) -> Vec<Tile> {
        // 保证全局 fetch_tiles 互斥，防止多线程并发调用插件导致内存竞争
        let _fetch_guard = self.fetch_mutex.lock().unwrap_or_else(|e| e.into_inner());
        self.collect_tiles()
    }

    /// 非阻塞版本：渲染线程（Monitor）专用。
    ///
    /// 拿不到 fetch 锁说明采集线程正在调用插件 fetch。此时直接返回 None，
    /// 由渲染线程降级为"用缓存 cells 重排 + 重绘"，绝不排队等采集线程
    /// （插件 fetch 可能做网络请求，会让任务栏渲染卡住数秒）。
    /// 采集线程结束后若发现结构变化会再次 mark_layout_dirty，布局自然补齐。
    pub fn try_fetch_tiles(&self) -> Option<Vec<Tile>> {
        let _fetch_guard = self.fetch_mutex.try_lock().ok()?;
        Some(self.collect_tiles())
    }

    /// 实际采集 + 排序（调用方必须已持有 fetch_mutex）。
    fn collect_tiles(&self) -> Vec<Tile> {
        // 0. 预取对齐配置（短锁）
        let align_map = self.alignments.lock().unwrap().clone();

        // 1. 采集所有插件的 Metric，渲染成 Tile，同时记录 key 用于排序
        let mut keyed: Vec<(String, Tile)> = Vec::new();
        for plugin in &self.plugins {
            let pid = plugin.id();
            let align = align_map.get(pid).copied().unwrap_or(Align::Right);
            let ctx = RenderCtx { plugin_id: pid, grid: plugin.grid(), align, render_fn: plugin.render_fn(), is_overlay: plugin.is_overlay() };
            for metric in plugin.fetch() {
                let cell = metric.render(&ctx);
                keyed.push((cell.key.clone(), cell));
            }
        }

        // 2. 按 order_index 排序：order 中有的按索引排，没有的追加到末尾（保持采集顺序）
        let order = self.order_index.lock().unwrap();
        keyed.sort_by_key(|(k, _)| order.get(k).copied().unwrap_or(usize::MAX));
        drop(order);

        // 3. 失败隔离：把本轮新出现的插件失败写入错误队列并刷新输入分发。
        //    失败插件不会再出现在 tiles 里（fetch 已被短路）。
        self.report_new_failures();

        keyed.into_iter().map(|(_, c)| c).collect()
    }

    /// 上报本轮新出现的插件失败，并把它们的输入回调从分发表移除。
    ///
    /// 宿主无法拦住插件的进程级 abort；这里兜住宿主可观测到的失败
    /// （见 PluginFault），保证"失败即停止调用 + 前端可见"。
    fn report_new_failures(&self) {
        let mut messages = Vec::new();
        let mut any_new = false;
        let mut guard = failed_plugins().lock().unwrap_or_else(|e| e.into_inner());
        for plugin in &self.plugins {
            if let Some(reason) = plugin.take_failure_report() {
                any_new = true;
                guard.insert(plugin.id().to_string());
                messages.push(format!("插件 {} 运行失败，已停止调用：{}", plugin.id(), reason));
            }
        }
        drop(guard);
        if !any_new {
            return;
        }
        for msg in &messages {
            eprintln!("[plugin-manager] {}", msg);
        }
        self.load_errors.lock().unwrap_or_else(|e| e.into_inner()).extend(messages.clone());
        let _ = self.app.emit("plugin-load-error", &messages);
        // 失败插件的键盘/剪贴板回调从分发表摘除，后台不再响应输入。
        crate::monitor::input::refresh_keyboard(self.collect_keyboard_hooks());
        crate::monitor::input::refresh_clipboard(self.collect_clipboard_hooks());
    }

    /// 根据用户的开关配置重算所有插件的 mask 并写入缓存。
    /// 启动时和前端 set_metric_enabled 后调用。
    pub fn update_masks(&self, metric_enabled: &IndexMap<String, bool>) {
        for plugin in &self.plugins {
            plugin.set_mask(build_mask(plugin.as_ref(), metric_enabled));
        }
    }

    /// 根据 metrics IndexMap 的 key 顺序重建渲染顺序索引并写入缓存。
    /// 启动时和前端 set_metric_enabled 后调用——顺序直接来自 IndexMap，不再需要单独的 metric_order。
    pub fn update_order(&self, metrics: &IndexMap<String, bool>) {
        let mut idx = self.order_index.lock().unwrap();
        idx.clear();
        for (i, (key, _)) in metrics.iter().enumerate() {
            idx.insert(key.clone(), i);
        }
    }

    /// 更新 v2 插件文字对齐缓存。从 PluginConfigs 读取每个插件的对齐值，
    /// 转为 Align 枚举缓存，fetch 时短锁读取传给 fetch_cells。
    /// 由启动时 init_taskbar_monitor 和前端 set_plugin_alignment 命令调用。
    pub fn update_alignments(&self, configs: &PluginConfigs) {
        let mut guard = self.alignments.lock().unwrap();
        guard.clear();
        for plugin in &self.plugins {
            let pid = plugin.id();
            guard.insert(pid.to_string(), configs.alignment_of(pid));
        }
    }

    /// 是否存在声明 INPUT_KEYBOARD 的插件（决定是否安装物理键盘钩子）。
    /// 只看声明、不看开关——插件被关闭时钩子空转即可，重新启用无需重装。
    pub fn declares_keyboard(&self) -> bool {
        self.plugins.iter().any(|p| p.input_mask() & INPUT_KEYBOARD != 0)
    }

    /// 是否存在声明 INPUT_CLIPBOARD 的插件（决定是否注册剪贴板格式监听）。
    pub fn declares_clipboard(&self) -> bool {
        self.plugins.iter().any(|p| p.input_mask() & INPUT_CLIPBOARD != 0)
    }

    /// 收集所有"已启用"(mask != 0) 且声明了 INPUT_KEYBOARD 的 v3 插件的键盘钩子函数指针。
    /// 返回的指针供宿主 WH_KEYBOARD_LL 回调直接调用（跳过 vtable）。
    /// 生命周期与 PluginManager 一致——DLL 在 PluginManager drop 前不会卸载。
    /// 插件被关闭时其 hook 指针为 None，自动从分发表移除 → 后台不再响应。
    pub fn collect_keyboard_hooks(&self) -> Vec<monitor_plugin_abi::v3::PluginKeyboardHookFn> {
        self.plugins.iter().filter_map(|p| p.keyboard_hook_fn_ptr()).collect()
    }

    /// 收集所有"已启用"(mask != 0) 且声明了 INPUT_CLIPBOARD 的 v3 插件的剪贴板回调函数指针。
    pub fn collect_clipboard_hooks(&self) -> Vec<monitor_plugin_abi::v3::PluginClipboardEventFn> {
        self.plugins.iter().filter_map(|p| p.clipboard_event_fn_ptr()).collect()
    }
}

// =====================================================================
//  默认开关（首次启动 / 无配置记录时的初始状态）
//  ---------------------------------------------------------------------
//  唯一事实源：settings.json 里的 metric 开关表（MetricEnabledState）。
//  下面的函数只在"配置里没有该 key"时被调用，用于生成缺省值；
//  用户显式开启或关闭过的项永远以配置为准。
// =====================================================================

/// 默认关闭的插件 id 列表（新装 / 无配置记录时以关闭状态启动）。
///
/// 只影响缺省值，不会覆盖已有配置记录——老用户升级后此前开启过的插件保持开启。
/// 这里的 id 是插件 `plugin_get_info` 返回的 id，而不是仓库/子模块目录名：
/// `smzdm_plugin` → `smzdm`，`email_monitor_plugin` → `email_monitor`，
/// `mic_camera_monitor` → `mic_camera_monitor`。
pub const DEFAULT_DISABLED_PLUGIN_IDS: &[&str] = &["smzdm", "email_monitor", "mic_camera_monitor"];

/// 计算某个 metric 在"无配置记录"时的默认开关。
///
/// `declared_enabled` 是插件自报的默认值；v2/v3 插件的伪 metric 由宿主构造，
/// 该值恒为 true，因此宿主默认关闭名单在这里拥有更高优先级。
pub fn default_enabled(plugin_id: &str, declared_enabled: bool) -> bool {
    declared_enabled && !DEFAULT_DISABLED_PLUGIN_IDS.contains(&plugin_id)
}

/// 把插件声明的 metric 合并进持久化的开关表。
///
/// 只补充"配置里没有记录"的 key，返回是否新增；已有记录（显式开启 / 显式关闭）
/// 一律原样保留，这是升级安全的底线。
pub fn merge_metric_default(
    metrics: &mut IndexMap<String, bool>,
    plugin_id: &str,
    metric_id: &str,
    declared_enabled: bool,
) -> bool {
    let key = MetricEnabledState::to_metric_key(plugin_id, metric_id);
    if metrics.contains_key(&key) {
        return false;
    }
    metrics.insert(key, default_enabled(plugin_id, declared_enabled));
    true
}

/// 根据用户的开关配置构建位掩码。
/// bit i 对应 plugin.metrics_info()[i]，1=启用，0=禁用。
/// 顺序以插件 METRIC_SETTINGS 传过来时的顺序为准。
fn build_mask(plugin: &dyn PluginHandle, metric_enabled: &IndexMap<String, bool>) -> u32 {
    let mut mask: u32 = 0;
    for (i, m) in plugin.metrics_info().iter().enumerate() {
        if i >= u32::BITS as usize {
            break; // u32 最多 32 位，超出忽略
        }
        let key = MetricEnabledState::to_metric_key(plugin.id(), m.id.as_str());
        let enabled = metric_enabled.get(&key).unwrap_or(&false);
        if *enabled {
            mask |= 1 << i;
        }
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_disabled_plugins_are_off_without_record() {
        let mut metrics = IndexMap::new();
        // 三个插件：无配置记录 → 默认关闭
        for id in DEFAULT_DISABLED_PLUGIN_IDS {
            assert!(merge_metric_default(&mut metrics, id, id, true));
            assert_eq!(metrics.get(&format!("{id}${id}")), Some(&false));
        }
        // 其余插件：保持插件自报的默认值
        assert!(merge_metric_default(&mut metrics, "sysinfo", "sysinfo", true));
        assert_eq!(metrics.get("sysinfo$sysinfo"), Some(&true));
    }

    #[test]
    fn explicit_user_choice_is_preserved() {
        let mut metrics = IndexMap::new();

        // 用户已显式开启：默认关闭名单不得覆盖
        metrics.insert("smzdm$smzdm".to_string(), true);
        assert!(!merge_metric_default(&mut metrics, "smzdm", "smzdm", true));
        assert_eq!(metrics.get("smzdm$smzdm"), Some(&true));

        // 用户已显式关闭：保持关闭
        metrics.insert("email_monitor$email_monitor".to_string(), false);
        assert!(!merge_metric_default(&mut metrics, "email_monitor", "email_monitor", true));
        assert_eq!(metrics.get("email_monitor$email_monitor"), Some(&false));

        // 与默认关闭无关的插件：显式开启同样保留
        metrics.insert("weather$weather".to_string(), false);
        assert!(!merge_metric_default(&mut metrics, "weather", "weather", true));
        assert_eq!(metrics.get("weather$weather"), Some(&false));
    }
}
