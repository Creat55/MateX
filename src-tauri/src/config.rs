use std::{fs, path::PathBuf, sync::Mutex};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Result};

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct PathState {
    data_dir: PathBuf,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct DisplayState {
    pub window_x: i32,
    pub window_y: i32,
    pub window_height: u32,

    pub font_size: u32,
    /// 字体族（如 "Microsoft YaHei" / "Consolas"），渲染时按此值重建字体
    pub font_family: String,
    pub text_color: String,
    pub label_color: String,
    pub warn_color: String,
    pub danger_color: String,

    pub warn_level: u32,
    pub danger_level: u32,

    // ---- 任务栏内位置偏移（逻辑像素，100% DPI）----
    /// 任务栏高度方向的"嵌入"偏移：window_height = taskbar_height - window_height_offset。
    /// 正值让窗口比任务栏矮一些（不覆盖整个任务栏高度）。
    pub window_height_offset: i32,
    /// 横向偏移：叠加到最终窗口 x 坐标，正值右移，负值左移。
    pub window_x_offset: i32,
    /// 纵向偏移：叠加到最终窗口 y 坐标，正值下移，负值上移。
    pub window_y_offset: i32,

    // ---- 单元格尺寸（逻辑像素，100% DPI，渲染时按 DPI 缩放）----
    /// 单元格内部固定三段：[label][label_gap][value+unit]
    /// cell_width = label_width + label_gap + value_width
    pub cell_width: u32,
    pub label_width: u32,
    pub label_gap: u32,
    pub value_width: u32,
    pub cell_height: u32,
    pub cell_gap_x: u32,
    pub cell_gap_y: u32,
    /// 窗口左右内边距（左右对称，单个值）
    pub padding: u32,
}
impl Default for DisplayState {
    fn default() -> Self {
        Self {
            window_x: 0,
            window_y: 0,
            window_height: 48,
            font_size: 12,
            font_family: "Microsoft YaHei".into(),
            text_color: "#FFFFFF".into(),
            label_color: "#CCCCCC".into(),
            warn_color: "#FFA500".into(),
            danger_color: "#FF0000".into(),
            warn_level: 50,
            danger_level: 80,

            // 任务栏内位置偏移：默认无偏移（窗口完全贴合任务栏）
            window_height_offset: 0,
            window_x_offset: 0,
            window_y_offset: 0,

            // 单元格：label(36) + gap(4) + value(56) = 96
            cell_width: 96,
            label_width: 36,
            label_gap: 4,
            value_width: 56,
            cell_height: 18,
            cell_gap_x: 4,
            cell_gap_y: 2,
            padding: 2,
        }
    }
}
impl DisplayState {
    /// 将 "#RRGGBB" 转为 Win32 COLORREF（0x00BBGGRR）
    pub fn hex_to_colorref(hex: &str) -> u32 {
        let hex = hex.trim_start_matches('#');
        match u32::from_str_radix(hex, 16) {
            Ok(c) => {
                let r = (c >> 16) & 0xFF;
                let g = (c >> 8) & 0xFF;
                let b = c & 0xFF;
                (b << 16) | (g << 8) | r
            }
            Err(_) => 0x00FFFFFF,
        }
    }

    pub fn text_colorref(&self) -> u32 {
        Self::hex_to_colorref(&self.text_color)
    }
    pub fn label_colorref(&self) -> u32 {
        Self::hex_to_colorref(&self.label_color)
    }
    pub fn warn_colorref(&self) -> u32 {
        Self::hex_to_colorref(&self.warn_color)
    }
    pub fn danger_colorref(&self) -> u32 {
        Self::hex_to_colorref(&self.danger_color)
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct MetricEnabledState {
    /// metric 开关 + 渲染顺序。
    /// 使用 IndexMap 而非 HashMap：key 的插入顺序即渲染顺序（从左到右），
    /// 不再需要单独的 metric_order 字段。
    /// 前端保存时需按"已启用项（用户排序）→ 未启用项"的顺序构建此对象。
    pub metrics: IndexMap<String, bool>,
}
impl MetricEnabledState {
    pub fn to_metric_key(escaped_plugin: &str, escaped_metric: &str) -> String {
        format!("{}${}", escaped_plugin, escaped_metric)
    }
    pub fn parse_key(key: &str) -> Option<(&str, &str)> {
        let parts: Vec<&str> = key.split("$").collect();
        Some((parts[0], parts[1]))
    }
}

/// v2 插件的配置存储：plugin_id → (config_key → value)
/// 所有值统一存为 String（number/select 也序列化为字符串），与前端表单交互简单。
/// 持久化在 settings.json 的 "plugin_configs" 字段下。
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct PluginConfigs {
    pub plugins: IndexMap<String, IndexMap<String, String>>,
}

/// v2 插件的文字对齐配置：plugin_id → align_left
/// true = 左对齐，false = 右对齐（默认）。
/// 此配置由宿主维护，不传给插件，仅影响 painter 渲染位置。
/// 持久化在 settings.json 的 "plugin_alignments" 字段下。
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct PluginAlignments {
    pub plugins: IndexMap<String, bool>,
}

// 这个结构体只用于序列化存盘，不用作 Tauri State
#[derive(Debug, Serialize, Deserialize, Default)]
struct PersistenceState {
    display: DisplayState,
    metric: MetricEnabledState,
    #[serde(default)]
    plugin_configs: PluginConfigs,
    #[serde(default)]
    plugin_alignments: PluginAlignments,
}

// --------------- 操作函数----------------- //
// 获取配置文件存放路径（自动适配 Win/Mac/Linux 系统的标准配置文件夹）
pub fn get_config_path(app: &AppHandle) -> Result<PathBuf> {
    let mut path = app.path().app_config_dir()?;
    fs::create_dir_all(&path)?; // 确保目录存在
    path.push("settings.json");
    Ok(path)
}

/// 旧配置文件的中间结构（仅用于迁移）。
/// 旧版 metrics 是 HashMap（无序），另带 metric_order 数组指定渲染顺序。
/// 新版 metrics 直接用 IndexMap，key 顺序即渲染顺序，metric_order 已废弃。
#[derive(Deserialize)]
struct LegacyMetricState {
    #[serde(default)]
    metrics: std::collections::HashMap<String, bool>,
    #[serde(default)]
    metric_order: Vec<String>,
}

#[derive(Deserialize)]
struct LegacyPersistenceState {
    display: DisplayState,
    metric: LegacyMetricState,
    #[serde(default)]
    plugin_configs: PluginConfigs,
    #[serde(default)]
    plugin_alignments: PluginAlignments,
}

// 从磁盘加载配置（如果不存在则返回 Default）
pub fn load_settings(app: &AppHandle) -> (DisplayState, MetricEnabledState, PluginConfigs, PluginAlignments) {
    let load_task = || -> Option<(DisplayState, MetricEnabledState, PluginConfigs, PluginAlignments)> {
        let path = get_config_path(app).ok()?;
        let content = fs::read_to_string(&path).ok()?;

        // 1. 先尝试新格式解析
        if let Ok(settings) = serde_json::from_str::<PersistenceState>(&content) {
            return Some((settings.display, settings.metric, settings.plugin_configs, settings.plugin_alignments));
        }

        // 2. 旧格式迁移：读出 HashMap + metric_order，按 metric_order 重排为 IndexMap
        let legacy = serde_json::from_str::<LegacyPersistenceState>(&content).ok()?;
        let mut ordered = IndexMap::new();
        // 先按 metric_order 顺序插入（这些是用户排过序的已启用项）
        for key in &legacy.metric.metric_order {
            if let Some(&enabled) = legacy.metric.metrics.get(key) {
                ordered.insert(key.clone(), enabled);
            }
        }
        // 再插入未在 metric_order 中的剩余项（保持 HashMap 迭代顺序）
        for (key, enabled) in &legacy.metric.metrics {
            if !ordered.contains_key(key) {
                ordered.insert(key.clone(), *enabled);
            }
        }
        Some((
            legacy.display,
            MetricEnabledState { metrics: ordered },
            legacy.plugin_configs,
            PluginAlignments::default(),
        ))
    };
    // 文件不存在或解析失败，返回默认值
    load_task().unwrap_or_else(|| {
        (
            DisplayState::default(),
            MetricEnabledState::default(),
            PluginConfigs::default(),
            PluginAlignments::default(),
        )
    })
}

// 把内存中的 Tauri State 保存回磁盘
pub fn save_settings_to_disk(app: &AppHandle) -> Result<()> {
    // 1. 同时锁定状态，获取当前的数据快照
    let display_state = app.state::<Mutex<DisplayState>>().lock().unwrap().clone();
    let metric_state = app.state::<Mutex<MetricEnabledState>>().lock().unwrap().clone();
    let plugin_configs = app
        .state::<Mutex<PluginConfigs>>()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let plugin_alignments = app
        .state::<Mutex<PluginAlignments>>()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    // 2. 组装成 DiskSettings
    let settings = PersistenceState {
        display: display_state,
        metric: metric_state,
        plugin_configs,
        plugin_alignments,
    };

    // 3. 序列化并写入文件 (这里用了 pretty，让 JSON 格式化带缩进，便于排查问题)
    let path = get_config_path(app)?;
    let json = serde_json::to_string_pretty(&settings)?;
    fs::write(path, json)?;
    Ok(())
}
