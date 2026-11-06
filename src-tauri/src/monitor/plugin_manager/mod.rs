// =====================================================================
//  plugin_manager/mod.rs
//  ---------------------------------------------------------------------
//  监控数据：自动发现插件 → 采集 → Cell 列表 → 交付渲染。
//
//  主程序不预设任何指标（不区分 CPU/GPU/内存/网络）。
//  插件提供什么，就显示什么。
//
//  架构：PluginManager 持有常驻的 PluginEntry 列表。
//  每个条目 = 元信息快照 + 可空的插件实例槽位 + 生命周期状态：
//   - 指标全关 → 后台线程卸载插件，释放 DLL 内存与插件线程；
//   - 重新开启 → 后台线程重新 init，无需重启程序；
//   - 卸载后设置界面仍读快照，插件照常列出。
//  热插拔的状态机、调用门与加载/卸载线程见 `hotplug`。
//
//  显示开关：
//   - JSON 配置 metric_enabled 有值时以 JSON 为准
//   - 没有时以插件 MetricInfo.enabled 为准（首次启动时自动写入 JSON）
// =====================================================================

pub mod plugin_handle;
mod hotplug;

pub use hotplug::{
    clipboard_event_of, clipboard_if_live, is_plugin_live, keyboard_hook_of, keyboard_if_live, paint_v3_if_live,
    PluginLoadState,
};

use indexmap::IndexMap;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

use plugin_handle::{PluginHandle, SafePluginInfo};
use monitor_plugin_abi::v3::{INPUT_CLIPBOARD, INPUT_KEYBOARD};

use crate::config::{MetricEnabledState, PluginConfigs};
use crate::error::AppError;
use crate::monitor::taskbar::engine::{Align, RenderCtx, Renderable, Tile};

use hotplug::PluginEntry;

// =====================================================================
//  PluginManager：插件数据的聚合器。
// =====================================================================
pub struct PluginManager {
    /// 常驻条目列表（与发现顺序一致，卸载不删除条目）。
    entries: Vec<Arc<PluginEntry>>,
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
    /// 串行化插件的 init / shutdown。DLL 内部可能有全局状态，同一时刻只允许一个插件在加载/卸载。
    load_mutex: Mutex<()>,
    /// 运行期失败上报用（PluginFault 的原因经既有 plugin-load-error 路径送达前端）
    app: AppHandle,
}

/// 已被宿主判定失败的插件 id 集合。
///
/// 渲染线程（painter）逐帧查询，避免对已隔离插件继续调用其自绘函数。
/// 卸载时移除（DLL 已释放，重新加载成功后是一个全新的实例，不应继续隔离）。
static FAILED_PLUGINS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

pub(crate) fn failed_plugins() -> &'static Mutex<HashSet<String>> {
    FAILED_PLUGINS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 查询插件是否已被隔离（供渲染线程快速判断，失败返回 false 即按正常路径处理）。
pub fn is_plugin_failed(plugin_id: &str) -> bool {
    failed_plugins().lock().map(|guard| guard.contains(plugin_id)).unwrap_or(false)
}

/// 退出前统一卸载所有插件（托盘退出与监控条右键退出共用）。
///
/// 有超时上限：拿不到句柄锁（采集线程仍在插件内做网络请求）时跳过，
/// 由操作系统在进程结束时回收，绝不为了等卸载而把退出拖慢到数秒。
pub fn shutdown_before_exit(app: &AppHandle) {
    if let Some(pm) = app.try_state::<Arc<PluginManager>>() {
        pm.shutdown_all(Duration::from_millis(1500));
    }
}

impl PluginManager {
    /// 自动扫描 resource 目录，加载所有合法插件 DLL。
    pub fn new(app_handle: &AppHandle) -> Result<Self, AppError> {
        let (loaded, errors) = <dyn PluginHandle>::discover_all(app_handle)?;
        let error_strings: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
        for e in &error_strings {
            eprintln!("[plugin-manager] {}", e);
        }
        let _ = app_handle.emit("plugin-load-error", &error_strings);

        let mut entries = Vec::with_capacity(loaded.len());
        for item in loaded {
            let info = item.handle.info().clone();
            let input_mask = item.handle.input_mask();
            let id = info.id.clone();
            // 首次加载即登记 LIVE 调用表（掩码稍后由 apply_metric_state 计算）。
            hotplug::live_install(&id, item.handle.as_ref());
            entries.push(Arc::new(PluginEntry::new(id, item.source, info, input_mask, item.handle)));
        }

        Ok(Self {
            entries,
            load_errors: Mutex::new(error_strings),
            order_index: Mutex::new(IndexMap::new()),
            alignments: Mutex::new(IndexMap::new()),
            fetch_mutex: Mutex::new(()),
            load_mutex: Mutex::new(()),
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

    /// 返回所有插件的元信息快照（含已卸载插件）。
    ///
    /// 设置界面只依赖快照，因此插件被卸载后仍然能正常列出名称、指标与开关。
    pub fn plugin_infos(&self) -> Vec<SafePluginInfo> {
        self.entries.iter().map(|e| e.snapshot()).collect()
    }

    /// 返回所有插件 id（含已卸载插件），用于配置遍历。
    pub fn plugin_ids(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.id.clone()).collect()
    }

    /// 查某个插件的 ABI 版本（快照，卸载后仍可读）。
    pub fn abi_version_of(&self, plugin_id: &str) -> Option<u32> {
        self.entries.iter().find(|e| e.id == plugin_id).map(|e| e.snapshot().abi_version)
    }

    /// 查某个插件的网格声明（加载时记录，卸载后仍可读；首帧占位用）。
    pub fn plugin_grid(&self, plugin_id: &str) -> Option<monitor_plugin_abi::v2::GridRequest> {
        self.entries.iter().find(|e| e.id == plugin_id).map(|e| e.grid())
    }

    /// 从所有已加载插件各 fetch 一次原始数据，通过 Renderable::render 转成 Tile，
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
    ///
    /// 热插拔只增加"按条目跳过未加载插件"，不改变这条降级路径：
    /// 卸载线程即使正等待某次慢 fetch 结束，也不会持 fetch_mutex。
    pub fn try_fetch_tiles(&self) -> Option<Vec<Tile>> {
        let _fetch_guard = self.fetch_mutex.try_lock().ok()?;
        Some(self.collect_tiles())
    }

    /// 实际采集 + 排序（调用方必须已持有 fetch_mutex）。
    fn collect_tiles(&self) -> Vec<Tile> {
        // 0. 预取对齐配置（短锁）
        let align_map = self.alignments.lock().unwrap_or_else(|e| e.into_inner()).clone();

        // 1. 采集所有"已加载"插件的 Metric，渲染成 Tile，同时记录 key 用于排序。
        //    未加载 / 加载中 / 卸载中 / 故障的插件不会进入布局。
        let mut keyed: Vec<(String, Tile)> = Vec::new();
        for entry in &self.entries {
            // 槽位锁在整段采集期间持有：卸载线程必须等这次 fetch 结束才能取走句柄，
            // 因此插件实例与它所属的 DLL 在调用期间一定存活。
            let guard = entry.handle_guard();
            let Some(plugin) = guard.as_ref() else { continue };
            if entry.state() != PluginLoadState::Loaded {
                continue;
            }
            // 掩码在采集前统一应用，避免配置变更时同步拿槽位锁阻塞 UI。
            plugin.set_mask(entry.desired_mask());

            let pid = plugin.id();
            let align = align_map.get(pid).copied().unwrap_or(Align::Right);
            let ctx = RenderCtx { plugin_id: pid, grid: plugin.grid(), align, render_fn: plugin.render_fn(), is_overlay: plugin.is_overlay() };
            for metric in plugin.fetch() {
                let cell = metric.render(&ctx);
                keyed.push((cell.key.clone(), cell));
            }
        }

        // 2. 按 order_index 排序：order 中有的按索引排，没有的追加到末尾（保持采集顺序）
        let order = self.order_index.lock().unwrap_or_else(|e| e.into_inner());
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
        for entry in &self.entries {
            let slot = entry.handle_guard();
            let Some(plugin) = slot.as_ref() else { continue };
            if let Some(reason) = plugin.take_failure_report() {
                any_new = true;
                guard.insert(entry.id.clone());
                messages.push(format!("插件 {} 运行失败，已停止调用：{}", entry.id, reason));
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
        self.refresh_input_dispatch();
    }

    /// 根据 metrics IndexMap 的 key 顺序重建渲染顺序索引并写入缓存。
    /// 启动时和前端 set_metric_enabled 后调用——顺序直接来自 IndexMap，不再需要单独的 metric_order。
    pub fn update_order(&self, metrics: &IndexMap<String, bool>) {
        let mut idx = self.order_index.lock().unwrap_or_else(|e| e.into_inner());
        idx.clear();
        for (i, (key, _)) in metrics.iter().enumerate() {
            idx.insert(key.clone(), i);
        }
    }

    /// 更新 v2 插件文字对齐缓存。从 PluginConfigs 读取每个插件的对齐值，
    /// 转为 Align 枚举缓存，fetch 时短锁读取传给 fetch_cells。
    /// 由启动时 init_taskbar_monitor 和前端 set_plugin_alignment 命令调用。
    pub fn update_alignments(&self, configs: &PluginConfigs) {
        let mut guard = self.alignments.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        for entry in &self.entries {
            guard.insert(entry.id.clone(), configs.alignment_of(&entry.id));
        }
    }

    /// 是否存在声明 INPUT_KEYBOARD 的插件（决定是否安装物理键盘钩子）。
    /// 只看声明、不看开关——插件被关闭/卸载时钩子空转即可，重新启用无需重装。
    pub fn declares_keyboard(&self) -> bool {
        self.entries.iter().any(|e| e.input_mask() & INPUT_KEYBOARD != 0)
    }

    /// 是否存在声明 INPUT_CLIPBOARD 的插件（决定是否注册剪贴板格式监听）。
    pub fn declares_clipboard(&self) -> bool {
        self.entries.iter().any(|e| e.input_mask() & INPUT_CLIPBOARD != 0)
    }

    /// 收集所有"已启用"(掩码 != 0) 且当前已加载的键盘钩子。
    ///
    /// 返回 (plugin_id, 函数指针) 供宿主 WH_KEYBOARD_LL 回调直接调用；
    /// 分发表带 plugin_id 是为了在调用前经 LIVE 调用门校验指针仍有效，
    /// 避免插件卸载后调用悬空指针。
    pub fn collect_keyboard_hooks(&self) -> Vec<(String, monitor_plugin_abi::v3::PluginKeyboardHookFn)> {
        self.entries
            .iter()
            .filter(|e| e.desired_mask() != 0 && !is_plugin_failed(&e.id))
            .filter_map(|e| hotplug::keyboard_hook_of(&e.id).map(|f| (e.id.clone(), f)))
            .collect()
    }

    /// 收集所有"已启用"(掩码 != 0) 且当前已加载的剪贴板回调。
    pub fn collect_clipboard_hooks(&self) -> Vec<(String, monitor_plugin_abi::v3::PluginClipboardEventFn)> {
        self.entries
            .iter()
            .filter(|e| e.desired_mask() != 0 && !is_plugin_failed(&e.id))
            .filter_map(|e| hotplug::clipboard_event_of(&e.id).map(|f| (e.id.clone(), f)))
            .collect()
    }

    /// 同步刷新宿主的键盘 / 剪贴板分发表。
    /// 掩码变化、加载完成、卸载开始、失败隔离后都会调用。
    pub fn refresh_input_dispatch(&self) {
        crate::monitor::input::refresh_keyboard(self.collect_keyboard_hooks());
        crate::monitor::input::refresh_clipboard(self.collect_clipboard_hooks());
    }

    /// 把配置推给指定插件。插件未加载时返回 false（配置已落盘，加载后会补推）。
    pub fn push_config(&self, plugin_id: &str, key: &str, value: &str) -> bool {
        let Some(entry) = self.entries.iter().find(|e| e.id == plugin_id) else { return false };
        let guard = entry.handle_guard();
        match guard.as_ref() {
            Some(plugin) => plugin.push_config(key, value),
            None => false,
        }
    }

    /// 把已保存的全部插件配置推给当前已加载的插件（启动阶段与重新加载共用同一逻辑）。
    pub fn push_all_configs(&self, configs: &PluginConfigs) {
        for entry in &self.entries {
            let guard = entry.handle_guard();
            let Some(plugin) = guard.as_ref() else { continue };
            let Some(kv) = configs.plugins.get(&entry.id) else { continue };
            for (key, value) in kv.iter().filter(|(k, _)| k.as_str() != PluginConfigs::ALIGNMENT_KEY) {
                plugin.push_config(key, value);
            }
        }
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
/// bit i 对应 info.metrics[i]，1=启用，0=禁用。
/// 顺序以插件 METRIC_SETTINGS 传过来时的顺序为准。
///
/// 用快照而不是插件实例：卸载后仍然能算出掩码，从而正确判定"重新开启 → 加载"。
fn build_mask(info: &SafePluginInfo, metric_enabled: &IndexMap<String, bool>) -> u32 {
    let mut mask: u32 = 0;
    for (i, m) in info.metrics.iter().enumerate() {
        if i >= u32::BITS as usize {
            break; // u32 最多 32 位，超出忽略
        }
        let key = MetricEnabledState::to_metric_key(&info.id, m.id.as_str());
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
    use plugin_handle::{SafeMetricInfo, SafeConfigItem};

    fn sample_info(id: &str, metrics: &[&str]) -> SafePluginInfo {
        SafePluginInfo {
            id: id.to_string(),
            name: id.to_string(),
            version: "1.0.0".to_string(),
            author: String::new(),
            description: String::new(),
            abi_version: 3,
            metrics: metrics
                .iter()
                .map(|m| SafeMetricInfo { id: m.to_string(), name: m.to_string(), description: String::new(), enabled: true })
                .collect(),
            config_items: Vec::<SafeConfigItem>::new(),
            input_mask: 0,
            display_mode: 0,
        }
    }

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

    #[test]
    fn mask_is_zero_when_all_metrics_off() {
        let info = sample_info("gpu", &["gpu0", "gpu1"]);
        let mut metrics = IndexMap::new();
        metrics.insert("gpu$gpu0".to_string(), false);
        metrics.insert("gpu$gpu1".to_string(), false);
        assert_eq!(build_mask(&info, &metrics), 0);
    }

    #[test]
    fn mask_sets_bit_per_enabled_metric() {
        let info = sample_info("gpu", &["gpu0", "gpu1", "gpu2"]);
        let mut metrics = IndexMap::new();
        metrics.insert("gpu$gpu0".to_string(), true);
        metrics.insert("gpu$gpu1".to_string(), false);
        metrics.insert("gpu$gpu2".to_string(), true);
        // bit0 + bit2
        assert_eq!(build_mask(&info, &metrics), 0b101);
    }

    #[test]
    fn missing_metric_key_counts_as_off() {
        let info = sample_info("nvml", &["nvml0"]);
        assert_eq!(build_mask(&info, &IndexMap::new()), 0);
    }
}
