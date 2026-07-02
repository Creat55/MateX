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

use std::collections::HashMap;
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
}

impl PluginManager {
    /// 自动扫描 resource 目录，加载所有合法插件 DLL。
    pub fn new(app_handle: &AppHandle) -> Result<Self, AppError> {
        let (plugins, errors) = PluginHandle::discover_all(app_handle)?;
        let _ = app_handle.emit("plugin-load-error", &errors);
        Ok(Self { plugins })
    }

    /// 返回所有插件列表
    pub fn all_plugins(&self) -> &Vec<PluginHandle> {
        &self.plugins
    }

    /// 从所有插件各 collect 一次，汇成 MetricItem 列表。
    ///
    /// `metric_enabled`: JSON 优先的开关配置，缺失时 fallback 到插件 MetricInfo.enabled。
    pub fn collect(&self, metric_enabled: &HashMap<String, bool>) -> Vec<SafeMetricValue> {
        let mut items = Vec::new();
        for plugin in self.all_plugins() {
            let values = plugin.collect();
            for mv in values {
                let metric_id = mv.metric_id.as_str();
                let plugin_id = plugin.info.id.as_str();
                let key = MetricEnabledState::to_metric_key(plugin_id, metric_id);
                let enabled = metric_enabled.get(&key).unwrap_or(&false);
                if !*enabled {
                    continue;
                }
                items.push(mv);
            }
        }
        items
    }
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
