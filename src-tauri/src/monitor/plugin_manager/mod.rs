// =====================================================================
//  monitor.rs
//  ---------------------------------------------------------------------
//  监控数据：自动发现插件 → 采集 → 泛型 MetricItem 列表 → 交付渲染。
//
//  主程序不预设任何指标（不区分 CPU/GPU/内存/网络）。
//  插件提供什么，就显示什么——label + value + unit。
//
//  显示开关：
//   - JSON 配置 metric_enabled 有值时以 JSON 为准
//   - 没有时以插件 MetricInfo.enabled 为准（首次启动时自动写入 JSON）
// =====================================================================

pub mod plugin;

use std::sync::Mutex;
use indexmap::IndexMap;
use tauri::{AppHandle, Emitter};

use plugin::PluginHandle;

use crate::config::MetricEnabledState;
use crate::error::AppError;
use plugin::SafeMetricValue;

// =====================================================================
//  PluginManager：插件数据的聚合器。
// =====================================================================
pub struct PluginManager {
    plugins: Vec<PluginHandle>,
    /// 加载阶段收集到的错误（DLL 找到了但加载失败，如依赖缺失/ABI 不匹配）
    load_errors: Vec<String>,
    /// 渲染顺序索引：key = `pluginId$metricId` → 在 metrics IndexMap 中的位置。
    /// 由 update_order 写入，collect 时短锁读取，避免每秒重建索引。
    order_index: Mutex<IndexMap<String, usize>>,
}

impl PluginManager {
    /// 自动扫描 resource 目录，加载所有合法插件 DLL。
    pub fn new(app_handle: &AppHandle) -> Result<Self, AppError> {
        let (plugins, errors) = PluginHandle::discover_all(app_handle)?;
        // 把加载失败的真实原因打印到 stderr，便于 dev 模式诊断
        let error_strings: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
        for e in &error_strings {
            eprintln!("[plugin-manager] {}", e);
        }
        let _ = app_handle.emit("plugin-load-error", &error_strings);
        Ok(Self {
            plugins,
            load_errors: error_strings,
            order_index: Mutex::new(IndexMap::new()),
        })
    }

    /// 返回加载阶段收集到的错误信息（供前端弹窗展示）
    pub fn load_errors(&self) -> &Vec<String> {
        &self.load_errors
    }

    /// 返回所有插件列表
    pub fn all_plugins(&self) -> &Vec<PluginHandle> {
        &self.plugins
    }

    /// 从所有插件各 collect 一次，按 metrics 的 key 顺序排序后返回。
    /// 直接使用每个插件缓存的 mask，不读取 metric_enabled，避免每秒查询。
    pub fn collect(&self) -> Vec<SafeMetricValue> {
        // 1. 采集所有插件的 metric，同时记录每个 metric 的 key（pluginId$metricId）
        let mut keyed: Vec<(String, SafeMetricValue)> = Vec::new();
        for plugin in self.all_plugins() {
            let pid = plugin.info.id.as_str();
            for mv in plugin.collect() {
                let key = MetricEnabledState::to_metric_key(pid, &mv.metric_id);
                keyed.push((key, mv));
            }
        }

        // 2. 按 order_index 排序：order 中有的按索引排，没有的追加到末尾（保持采集顺序）
        let order = self.order_index.lock().unwrap();
        keyed.sort_by_key(|(k, _)| order.get(k).copied().unwrap_or(usize::MAX));
        drop(order);

        keyed.into_iter().map(|(_, mv)| mv).collect()
    }

    /// 根据用户的开关配置重算所有插件的 mask 并写入缓存。
    /// 启动时和前端 set_metric_enabled 后调用。
    pub fn update_masks(&self, metric_enabled: &IndexMap<String, bool>) {
        for plugin in self.all_plugins() {
            plugin.set_mask(build_mask(plugin, metric_enabled));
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
}

/// 根据用户的开关配置构建位掩码。
/// bit i 对应 plugin.metrics_info()[i]，1=启用，0=禁用。
/// 顺序以插件 METRIC_SETTINGS 传过来时的顺序为准。
fn build_mask(plugin: &PluginHandle, metric_enabled: &IndexMap<String, bool>) -> u32 {
    let mut mask: u32 = 0;
    for (i, m) in plugin.metrics_info().iter().enumerate() {
        if i >= u32::BITS as usize {
            break; // u32 最多 32 位，超出忽略
        }
        let key = MetricEnabledState::to_metric_key(plugin.info.id.as_str(), m.id.as_str());
        let enabled = metric_enabled.get(&key).unwrap_or(&false);
        if *enabled {
            mask |= 1 << i;
        }
    }
    mask
}

// /// 数值 → 格式化文本。
// /// 整数或 ≥1000 → 整数；其余 → 保留 1 位小数。
// fn format_value(v: f64) -> String {
//     if v.fract() == 0.0 || v.abs() >= 1000.0 {
//         format!("{:.0}", v)
//     } else {
//         format!("{:.1}", v)
//     }
// }
