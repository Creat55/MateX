// =====================================================================
//  plugin_manager/mod.rs
//  ---------------------------------------------------------------------
//  监控数据：自动发现插件 → 采集 → Tile 列表 → 交付渲染。
//
//  主程序不预设任何指标（不区分 CPU/GPU/内存/网络）。
//  插件提供什么，就显示什么。
//
//  架构：PluginManager 持有 Vec<Box<dyn PluginCollector>>，
//  collect_tiles 直接调 trait 方法的 collect_tiles 拿 Tile，不再有中间 enum。
//
//  显示开关：
//   - JSON 配置 metric_enabled 有值时以 JSON 为准
//   - 没有时以插件 MetricInfo.enabled 为准（首次启动时自动写入 JSON）
// =====================================================================

pub mod plugin_handle;

use indexmap::IndexMap;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter};

use plugin_handle::PluginHandle;

use crate::config::{MetricEnabledState, PluginConfigs};
use crate::error::AppError;
use crate::monitor::taskbar::engine::{Align, RenderCtx, Renderable, Tile};

// =====================================================================
//  PluginManager：插件数据的聚合器。
// =====================================================================
pub struct PluginManager {
    plugins: Vec<Box<dyn PluginHandle>>,
    /// 加载阶段收集到的错误（DLL 找到了但加载失败，如依赖缺失/ABI 不匹配）
    load_errors: Vec<String>,
    /// 渲染顺序索引：key = `pluginId$metricId` → 在 metrics IndexMap 中的位置。
    /// 由 update_order fetch 时短锁读取，避免每秒重建索引。
    order_index: Mutex<IndexMap<String, usize>>,
    /// v2 插件文字对齐缓存：plugin_id → Align。由 update_alignments 写入。
    /// fetch 时短锁读取，传给 fetch_tiles。
    alignments: Mutex<IndexMap<String, Align>>,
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
        Ok(Self { plugins, load_errors: error_strings, order_index: Mutex::new(IndexMap::new()), alignments: Mutex::new(IndexMap::new()) })
    }

    /// 返回加载阶段收集到的错误信息（供前端弹窗展示）
    pub fn load_errors(&self) -> &Vec<String> {
        &self.load_errors
    }

    /// 返回所有插件列表
    pub fn all_plugins(&self) -> &Vec<Box<dyn PluginHandle>> {
        &self.plugins
    }

    /// 从所有插件各 fetch 一次原始数据，通过 Renderable::render 转成 Tile，
    /// 按渲染顺序排序后返回。
    pub fn fetch_tiles(&self) -> Vec<Tile> {
        // 0. 预取对齐配置（短锁）
        let align_map = self.alignments.lock().unwrap().clone();

        // 1. 采集所有插件的 Metric，渲染成 Tile，同时记录 key 用于排序
        let mut keyed: Vec<(String, Tile)> = Vec::new();
        for plugin in &self.plugins {
            let pid = plugin.id();
            let align = align_map.get(pid).copied().unwrap_or(Align::Right);
            let ctx = RenderCtx {
                plugin_id: pid,
                grid: plugin.grid(),
                align,
                render_fn: plugin.render_fn(),
            };
            for metric in plugin.fetch() {
                let tile = metric.render(&ctx);
                keyed.push((tile.key.clone(), tile));
            }
        }

        // 2. 按 order_index 排序：order 中有的按索引排，没有的追加到末尾（保持采集顺序）
        let order = self.order_index.lock().unwrap();
        keyed.sort_by_key(|(k, _)| order.get(k).copied().unwrap_or(usize::MAX));
        drop(order);

        keyed.into_iter().map(|(_, t)| t).collect()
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
    /// 转为 Align 枚举缓存，fetch 时短锁读取传给 fetch_tiles。
    /// 由启动时 init_taskbar_monitor 和前端 set_plugin_alignment 命令调用。
    pub fn update_alignments(&self, configs: &PluginConfigs) {
        let mut guard = self.alignments.lock().unwrap();
        guard.clear();
        for plugin in &self.plugins {
            let pid = plugin.id();
            guard.insert(pid.to_string(), configs.alignment_of(pid));
        }
    }

    /// 收集所有声明了 INPUT_KEYBOARD 的 v3 插件的键盘钩子函数指针。
    /// 返回的指针供宿主 WH_KEYBOARD_LL 回调直接调用（跳过 vtable）。
    /// 生命周期与 PluginManager 一致——DLL 在 PluginManager drop 前不会卸载。
    pub fn collect_keyboard_hooks(&self) -> Vec<monitor_plugin_abi::v3::PluginKeyboardHookFn> {
        self.plugins.iter().filter_map(|p| p.keyboard_hook_fn_ptr()).collect()
    }

    /// 收集所有声明了 INPUT_CLIPBOARD 的 v3 插件的剪贴板回调函数指针。
    pub fn collect_clipboard_hooks(&self) -> Vec<monitor_plugin_abi::v3::PluginClipboardEventFn> {
        self.plugins.iter().filter_map(|p| p.clipboard_event_fn_ptr()).collect()
    }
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
