// =====================================================================
//  user_config.rs
//  ---------------------------------------------------------------------
//  用户配置（持久化到 monitor_config.json）。
//
//  层级：UserConfig
//        ├── WindowConfig     窗口几何
//        ├── DisplayConfig    字体 / 颜色 / 布局 / 阈值
//        ├── CharacterConfig  角色选择
//        ├── update_interval_ms
//        └── metric_enabled   各指标启用开关
// =====================================================================

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_OK};
use windows::{core::w, Win32::UI::WindowsAndMessaging::MB_ICONWARNING};

// =====================================================================
//  默认值函数
// =====================================================================
//
fn default_window_width() -> i32 {
    800
}
fn default_tray_gap() -> i32 {
    20
}
fn default_tray_fallback_offset() -> i32 {
    200
}

//
fn default_update_interval() -> u32 {
    1000
}
fn default_character() -> String {
    "ranger".to_string()
}

fn default_font_size() -> i32 {
    10
}
fn default_text_color() -> String {
    "#FFFFFF".into()
}
fn default_label_color() -> String {
    "#CCCCCC".into()
}
fn default_warn_color() -> String {
    "#FFCC00".into()
}
fn default_danger_color() -> String {
    "#FF4444".into()
}
fn default_usage_warn() -> f64 {
    30.0
}
fn default_usage_danger() -> f64 {
    60.0
}
fn default_cell_width() -> i32 {
    96
}
fn default_cell_height() -> i32 {
    16
}
fn default_cell_gap_x() -> i32 {
    4
}
fn default_cell_gap_y() -> i32 {
    2
}
fn default_cell_label_gap() -> i32 {
    46
}

// =====================================================================
//  WindowConfig：窗口几何
// =====================================================================
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowConfig {
    #[serde(default = "default_window_width")]
    pub width: i32,
    #[serde(default)]
    pub height_offset: i32,
    #[serde(default)]
    pub y_offset: i32,
    #[serde(default = "default_tray_gap")]
    pub tray_gap: i32,
    #[serde(default = "default_tray_fallback_offset")]
    pub tray_fallback_offset: i32,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            width: default_window_width(),
            height_offset: 0,
            y_offset: 0,
            tray_gap: default_tray_gap(),
            tray_fallback_offset: default_tray_fallback_offset(),
        }
    }
}

// =====================================================================
//  DisplayConfig：字体 / 颜色 / 布局 / 阈值
// =====================================================================
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayConfig {
    /// 逻辑字号（96 DPI 下），运行时乘 dpi_scale
    #[serde(default = "default_font_size")]
    pub font_size: i32,

    /// 文字主色，格式 "#RRGGBB"
    #[serde(default = "default_text_color")]
    pub text_color: String,
    /// label 文字色，格式 "#RRGGBB"
    #[serde(default = "default_label_color")]
    pub label_color: String,
    /// 警告色，格式 "#RRGGBB"
    #[serde(default = "default_warn_color")]
    pub warn_color: String,
    /// 危险色，格式 "#RRGGBB"
    #[serde(default = "default_danger_color")]
    pub danger_color: String,

    /// usage >= 此值显示警告色
    #[serde(default = "default_usage_warn")]
    pub usage_warn: f64,
    /// usage >= 此值显示危险色
    #[serde(default = "default_usage_danger")]
    pub usage_danger: f64,

    // ---- Grid 布局（逻辑像素，96 DPI 下）----
    #[serde(default = "default_cell_width")]
    pub cell_width: i32,
    #[serde(default = "default_cell_height")]
    pub cell_height: i32,
    #[serde(default = "default_cell_gap_x")]
    pub cell_gap_x: i32,
    #[serde(default = "default_cell_gap_y")]
    pub cell_gap_y: i32,
    #[serde(default = "default_cell_label_gap")]
    pub cell_label_gap: i32,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            font_size: default_font_size(),
            text_color: default_text_color(),
            label_color: default_label_color(),
            warn_color: default_warn_color(),
            danger_color: default_danger_color(),
            usage_warn: default_usage_warn(),
            usage_danger: default_usage_danger(),
            cell_width: default_cell_width(),
            cell_height: default_cell_height(),
            cell_gap_x: default_cell_gap_x(),
            cell_gap_y: default_cell_gap_y(),
            cell_label_gap: default_cell_label_gap(),
        }
    }
}

impl DisplayConfig {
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

// =====================================================================
//  CharacterConfig
// =====================================================================
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterConfig {
    #[serde(default = "default_character")]
    pub character: String,
}

impl Default for CharacterConfig {
    fn default() -> Self {
        Self { character: "human".to_string() }
    }
}

// =====================================================================
//  UserConfig：根结构体
// =====================================================================
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserConfig {
    #[serde(default)]
    pub window: WindowConfig,
    /// 显示相关配置（字体 / 颜色 / 布局 / 阈值）
    #[serde(default)]
    pub display: DisplayConfig,
    #[serde(default)]
    pub character: CharacterConfig,
    /// 指标启用/禁用开关：metric_id → bool。
    /// JSON 中已有时以 JSON 为准，不存在时以插件 MetricInfo.enabled 为准并自动写入。
    #[serde(default)]
    pub metric_enabled: HashMap<String, bool>,
    /// 监控刷新周期（毫秒）
    #[serde(default = "default_update_interval")]
    pub update_interval_ms: u32,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            window: WindowConfig::default(),
            display: DisplayConfig::default(),
            character: CharacterConfig::default(),
            metric_enabled: HashMap::new(),
            update_interval_ms: default_update_interval(),
        }
    }
}

// =====================================================================
//  IO
// =====================================================================
impl UserConfig {
    pub fn get_config_path() -> PathBuf {
        // app.path()
        //     .app_config_dir()
        //     .expect("failed to resolve config dir")
        //     .join("monitor_config.json")
        let mut path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
        path.set_file_name("monitor_config.json");
        path
    }

    pub fn load_or_default(path: &std::path::Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(content) => serde_json::from_str(&content).unwrap_or_else(|_| unsafe {
                MessageBoxW(None, w!("无法读取配置文件，将恢复默认配置"), w!("提示"), MB_OK | MB_ICONWARNING);
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &std::path::Path) -> bool {
        match serde_json::to_string_pretty(self) {
            Ok(json) => std::fs::write(path, json).is_ok(),
            Err(_) => false,
        }
    }

    pub fn save_to_default_path(&self) -> bool {
        self.save(&Self::get_config_path())
    }
}
