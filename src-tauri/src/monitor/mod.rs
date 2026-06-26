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

use anyhow::Result;
use monitor_plugin_abi::MetricInfo;
use plugin::{metric_info_id, metric_label, metric_unit, PluginHandle};
use std::collections::HashMap;

use crate::error::AppError;

// =====================================================================
//  MetricItem：渲染器用的单条监控指标。
// =====================================================================
#[derive(Clone)]
pub struct MetricItem {
    pub label: String,
    pub value: String,
    pub unit: String,
    /// 归一化使用率 0..1，用于文字染色
    pub usage: f64,
}

// =====================================================================
//  SystemMonitor：插件数据的聚合器。
// =====================================================================
pub struct SystemMonitor {
    plugins: Vec<PluginHandle>,
}

impl SystemMonitor {
    /// 自动扫描 exe 目录，加载所有合法插件 DLL。
    pub fn new() -> Result<Self, AppError> {
        let plugins = PluginHandle::discover_all()?;
        Ok(Self { plugins })
    }

    /// 返回所有插件暴露的 MetricInfo 列表（用于 sync enabled 到 config）。
    pub fn all_metric_infos(&self) -> Vec<&MetricInfo> {
        self.plugins.iter().flat_map(|p| p.metrics_info().iter()).collect()
    }

    /// 从所有插件各 collect 一次，汇成 MetricItem 列表。
    ///
    /// `metric_enabled`: JSON 优先的开关配置，缺失时 fallback 到插件 MetricInfo.enabled。
    pub fn collect(&self, metric_enabled: &HashMap<String, bool>) -> Vec<MetricItem> {
        let mut items = Vec::new();
        for plugin in &self.plugins {
            let values = plugin.collect();
            let infos = plugin.metrics_info();
            for (mv, mi) in values.iter().zip(infos.iter()) {
                let id = metric_info_id(mi);
                // JSON 优先 → 插件默认
                let enabled = metric_enabled.get(id).copied().unwrap_or(mi.enabled);
                if !enabled {
                    continue;
                }
                let label = metric_label(mv).to_string();
                let unit = metric_unit(mv).to_string();
                let value = format_value(mv.value);
                let usage = (mv.value.clamp(0.0, 100.0) / 100.0).min(1.0);
                items.push(MetricItem { label, value, unit, usage });
            }
        }
        items
    }
}

/// 数值 → 格式化文本。
/// 整数或 ≥1000 → 整数；其余 → 保留 1 位小数。
fn format_value(v: f64) -> String {
    if v.fract() == 0.0 || v.abs() >= 1000.0 {
        format!("{:.0}", v)
    } else {
        format!("{:.1}", v)
    }
}
