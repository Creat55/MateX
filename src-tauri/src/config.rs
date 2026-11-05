use std::{fs, path::PathBuf, sync::Mutex};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Result};

use crate::monitor::taskbar::engine::Align;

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

    /// 任务栏定位模式：
    ///   ""      → 未初始化（首次启动时自动检测并写入 "icons" 或 "tray"）
    ///   "icons" → 图标区左侧（推荐 Win11 居中方案）
    ///   "tray"  → 托盘区左侧（推荐老版本 Windows 7/8/10）
    pub position_mode: String,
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
            position_mode: String::new(),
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
///
/// 文字对齐也合并到此结构：每个 v2 插件的 config 里有一个特殊 key
/// [`PluginConfigs::ALIGNMENT_KEY`]，值为 `"left"` / `"right"`（默认右对齐）。
/// 这样不再需要单独的 PluginAlignments state，对齐与插件配置同源同盘。
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct PluginConfigs {
    pub plugins: IndexMap<String, IndexMap<String, String>>,
}

// =====================================================================
//  桌面伴侣配置（PetConfig）
//  ---------------------------------------------------------------------
//  基于 Three.js + @pixiv/three-vrm 加载 VRM 3D 模型（替代 Live2D）。
//  - AI Provider：OpenAI 兼容（DeepSeek / OpenAI / 其他），api_key 为空时走 demo 模式
//  - Persona：桌面伴侣人设（名字、问候语、system prompt）
//  - model_name：当前使用的 VRM 模型名（对应 resources/pet/models/<model_name>.vrm）
//  - scale：渲染缩放（直接乘到 vrm.scene.scale，1.0 = 原始尺寸，0.5 = 50%）
// =====================================================================

/// AI 服务提供商配置（OpenAI 兼容：DeepSeek / OpenAI / 其他）
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct PetAiProvider {
    /// API Base URL（不含 /chat/completions 后缀）
    /// DeepSeek: "https://api.deepseek.com/v1"
    /// OpenAI:   "https://api.openai.com/v1"
    pub api_base: String,
    /// API Key（Bearer token），空字符串表示未配置，走 demo 模式
    pub api_key: String,
    /// 模型名（如 "deepseek-chat" / "gpt-4o-mini"）
    pub model: String,
}

impl Default for PetAiProvider {
    fn default() -> Self {
        // 默认 DeepSeek 配置（用户只需填 api_key 即可使用）
        Self {
            api_base: "https://api.deepseek.com/v1".to_string(),
            api_key: String::new(),
            model: "deepseek-chat".to_string(),
        }
    }
}

/// 桌面伴侣人设配置
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct PetPersona {
    /// 桌面伴侣显示名（在聊天回复中自称）
    pub name: String,
    /// 问候语（demo 模式下用作"你好"的回复）
    pub greeting: String,
    /// AI 聊天的 system prompt（定义人设、语气、回复风格）
    pub system_prompt: String,
}

impl Default for PetPersona {
    fn default() -> Self {
        Self {
            name: "小∞".to_string(),
            greeting: "你好呀！今天想聊点什么？".to_string(),
            system_prompt: "你是一个温柔、好奇、有点害羞的桌面伙伴，用简短的中文回复用户。\
                            每次回复都附带一个 emotion 字段表示当前情绪，\
                            可选值：neutral / happy / wink / nod / thinking / surprised / shy / shakehead / \
                            angry / sleepy / cheer / idea / clap / yawn / wipe_sweat / run / shelter / \
                            shiver / stretch / jump / peek / dance / sit / bow。"
                .to_string(),
        }
    }
}

/// 桌面伴侣完整配置（持久化在 settings.json 的 "pet" 字段下）
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct PetConfig {
    /// AI 服务提供商配置（api_key 为空时走 demo 模式）
    pub ai: PetAiProvider,
    /// 桌面伴侣人设
    pub persona: PetPersona,
    /// 当前使用的 VRM 模型名（对应 resources/pet/models/<model_name>.vrm）
    pub model_name: String,
    /// 渲染缩放（直接乘到 vrm.scene.scale，0.5 = 基准尺寸，1.0 = 两倍）
    pub scale: f32,
    /// 窗口位置（物理像素，屏幕坐标）。(0, 0) 表示未初始化，首次启动会自动定位到左下角。
    pub position_x: i32,
    pub position_y: i32,
}

impl Default for PetConfig {
    fn default() -> Self {
        Self {
            ai: PetAiProvider::default(),
            persona: PetPersona::default(),
            // 默认模型：xiaoyu（VRoid Hub 免费模型，可商用）
            model_name: "xiaoyu".to_string(),
            // VRM 模型原始尺寸约 1.5m，0.5 = 基准（约 400px），用户可调大调小
            scale: 0.5,
            // (0, 0) = 未初始化，setup 阶段会自动定位到左下角（站立在任务栏上）
            position_x: 0,
            position_y: 0,
        }
    }
}

impl PluginConfigs {
    /// 文字对齐在 config 中占用的特殊 key（不推送给插件，仅宿主使用）。
    pub const ALIGNMENT_KEY: &'static str = "plugin_alignments";
    /// 左对齐值。
    pub const ALIGNMENT_LEFT: &'static str = "left";
    /// 右对齐值（默认）。
    pub const ALIGNMENT_RIGHT: &'static str = "right";
    /// 居中对齐值。
    pub const ALIGNMENT_CENTER: &'static str = "center";

    /// 读取某 v2 插件的文字对齐。未保存或值非法时回退到 Right。
    pub fn alignment_of(&self, plugin_id: &str) -> Align {
        self.plugins
            .get(plugin_id)
            .and_then(|m| m.get(Self::ALIGNMENT_KEY))
            .and_then(|v| match v.as_str() {
                Self::ALIGNMENT_LEFT => Some(Align::Left),
                Self::ALIGNMENT_CENTER => Some(Align::Center),
                Self::ALIGNMENT_RIGHT => Some(Align::Right),
                _ => None,
            })
            .unwrap_or(Align::Right)
    }

    /// 写入某 v2 插件的文字对齐。自动创建 plugin_id 的子 map。
    pub fn set_alignment(&mut self, plugin_id: &str, align: Align) {
        let v = match align {
            Align::Left => Self::ALIGNMENT_LEFT,
            Align::Center => Self::ALIGNMENT_CENTER,
            Align::Right => Self::ALIGNMENT_RIGHT,
        };
        self.plugins
            .entry(plugin_id.to_string())
            .or_default()
            .insert(Self::ALIGNMENT_KEY.to_string(), v.to_string());
    }
}

// 这个结构体只用于序列化存盘，不用作 Tauri State
#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistenceState {
    pub display: DisplayState,
    pub metric: MetricEnabledState,
    pub plugin_configs: PluginConfigs,
    /// 桌面伴侣窗口用户期望可见性（托盘开/关 + 关于页开关共用）。
    /// 实际可见 = pet_visible && !fullscreen（全屏隐藏由 patrol 线程叠加）。
    pub pet_visible: bool,
    /// 当前界面语言（小写 locale，如 "zh-cn"）。
    /// 空字符串表示首次启动，setup 时会用系统语言填充并落盘。
    pub language: String,
    /// 桌面伴侣配置（VRM 模型 + AI provider + 人设）
    pub pet: PetConfig,
}

impl Default for PersistenceState {
    fn default() -> Self {
        Self {
            display: DisplayState::default(),
            metric: MetricEnabledState::default(),
            plugin_configs: PluginConfigs::default(),
            // 默认显示桌面伴侣（首次启动用户能看到）
            pet_visible: true,
            // 空 → setup 阶段检测系统语言并写入
            language: String::new(),
            pet: PetConfig::default(),
        }
    }
}

// --------------- 操作函数----------------- //
// 获取配置文件存放路径（自动适配 Win/Mac/Linux 系统的标准配置文件夹）
pub fn get_config_path(app: &AppHandle) -> Result<PathBuf> {
    let mut path = app.path().app_config_dir()?;
    fs::create_dir_all(&path)?; // 确保目录存在
    path.push("settings.json");
    Ok(path)
}

// 从磁盘加载配置（如果不存在则返回 Default）
pub fn load_settings(app: &AppHandle) -> PersistenceState {
    let load_task = || -> Option<PersistenceState> {
        let path = get_config_path(app).ok()?;
        let content = fs::read_to_string(&path).ok()?;
        let settings = serde_json::from_str::<PersistenceState>(&content).ok()?;
        Some(settings)
    };
    // 文件不存在或解析失败，返回默认值
    load_task().unwrap_or_default()
}

// 把内存中的 Tauri State 保存回磁盘
pub fn save_settings_to_disk(app: &AppHandle) -> Result<()> {
    // 1. 同时锁定状态，获取当前的数据快照
    let display_state = app.state::<Mutex<DisplayState>>().lock().unwrap().clone();
    let metric_state = app.state::<Mutex<MetricEnabledState>>().lock().unwrap().clone();
    let plugin_configs = app.state::<Mutex<PluginConfigs>>().lock().map(|g| g.clone()).unwrap_or_default();
    // pet_visible 从 PetUserVisible AtomicBool 读取（tray / 关于页 / patrol 共用此 state）
    let pet_visible = app
        .try_state::<crate::PetUserVisible>()
        .map(|v| v.0.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(true);
    // language 从 I18nManager 读取（单源真相，tray / 前端切换 / 启动加载共用）
    let language = crate::i18n::I18nManager::current_locale();
    // pet 配置从 PetState 读取（PetCompanion 设置页 / 启动加载共用）
    let pet = app
        .try_state::<crate::pet::PetState>()
        .and_then(|s| s.config.lock().ok().map(|g| g.clone()))
        .unwrap_or_default();

    // 2. 组装成 PersistenceState
    let settings = PersistenceState {
        display: display_state,
        metric: metric_state,
        plugin_configs,
        pet_visible,
        language,
        pet,
    };

    // 3. 序列化并写入文件 (这里用了 pretty，让 JSON 格式化带缩进，便于排查问题)
    let path = get_config_path(app)?;
    let json = serde_json::to_string_pretty(&settings)?;
    fs::write(path, json)?;
    Ok(())
}
