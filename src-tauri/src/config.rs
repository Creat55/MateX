use std::{collections::HashMap, fs, path::PathBuf, sync::Mutex};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Result};

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct PathState {
    data_dir: PathBuf,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DisplayState {
    pub window_x: i32,
    pub window_y: i32,
    pub window_width: u32,
    pub window_height: u32,

    pub font_size: u32,
    pub text_color: String,
    pub label_color: String,
    pub warn_color: String,
    pub danger_color: String,

    pub warn_level: u32,
    pub danger_level: u32,

    pub cell_width: u32,
    pub cell_height: u32,
    pub cell_gap_x: u32,
    pub cell_gap_y: u32,
    pub cell_label_gap: u32,
}
impl Default for DisplayState {
    fn default() -> Self {
        Self {
            window_x: 100,
            window_y: 100,
            window_width: 800,
            window_height: 100,
            font_size: 14,
            text_color: "#FFFFFF".into(),
            label_color: "#CCCCCC".into(),
            warn_color: "#FFA500".into(),
            danger_color: "#FF0000".into(),
            warn_level: 50,
            danger_level: 80,

            cell_width: 100,
            cell_height: 50,
            cell_gap_x: 4,
            cell_gap_y: 2,
            cell_label_gap: 46,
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
    pub metrics: HashMap<String, bool>,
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

// 这个结构体只用于序列化存盘，不用作 Tauri State
#[derive(Debug, Serialize, Deserialize, Default)]
struct PersistenceState {
    display: DisplayState,
    metric: MetricEnabledState,
}

// --------------- 操作函数----------------- //
// 获取配置文件存放路径（自动适配 Win/Mac/Linux 系统的标准配置文件夹）
fn get_config_path(app: &AppHandle) -> Result<PathBuf> {
    // Tauri v2 写法 (如果是 Tauri v1，请用 app.path_resolver().app_config_dir())
    let mut path = app.path().app_config_dir()?;
    fs::create_dir_all(&path)?; // 确保目录存在
    path.push("settings.json");
    Ok(path)
}

// 从磁盘加载配置（如果不存在则返回 Default）
pub fn load_settings(app: &AppHandle) -> (DisplayState, MetricEnabledState) {
    let load_task = || -> Option<(DisplayState, MetricEnabledState)> {
        let path = get_config_path(app).ok()?;
        let content = fs::read_to_string(&path).ok()?;
        let settings = serde_json::from_str::<PersistenceState>(&content).ok()?;
        Some((settings.display, settings.metric))
    };
    // 文件不存在或解析失败，返回三个状态的默认值
    load_task().unwrap_or_else(|| (DisplayState::default(), MetricEnabledState::default()))
}

// 把内存中的 Tauri State 保存回磁盘
pub fn save_settings_to_disk(app: &AppHandle) -> Result<()> {
    // 1. 同时锁定三个状态，获取当前的数据快照
    let display_state = app.state::<Mutex<DisplayState>>().lock().unwrap().clone();
    let metric_state = app.state::<Mutex<MetricEnabledState>>().lock().unwrap().clone();

    // 2. 组装成 DiskSettings
    let settings = PersistenceState { display: display_state, metric: metric_state };

    // 3. 序列化并写入文件 (这里用了 pretty，让 JSON 格式化带缩进，便于排查问题)
    let path = get_config_path(app)?;
    let json = serde_json::to_string_pretty(&settings)?;
    fs::write(path, json)?;
    Ok(())
}
