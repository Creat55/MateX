// =====================================================================
//  taskbar/engine/mod.rs
//  ---------------------------------------------------------------------
//  排版 + 渲染引擎的公共类型定义。
//
//  设计目标：
//    1. layout 层纯逻辑、零图形依赖 —— 只算网格坐标，可单测、可复用。
//    2. render 层 trait 抽象 —— 当前 D2D 实现，v3 可接插件自绘后端。
//    3. 数据流单向：PluginManager.collect → Vec<Cell> → layout →
//       Layout（网格坐标）→ Renderer.render → 像素 → Compositor 上屏。
//
//  版本模型：
//    v1 metric → 1 个 1×1 Cell，content = V1Text（label/value/unit）
//    v2 metric → 1 个 m×n Cell（m,n∈{1,2}），content = V2Text（cells 数组）
//    v3 SelfRender → Cell content = Custom，插件通过 C ABI 拿 render Fn 自绘
// =====================================================================

pub mod layout;
pub mod render;
pub mod scheduler;

use monitor_plugin_abi::GridRequest;

use crate::monitor::plugin_manager::plugin_handle::Metric;

/// 像素矩形（屏幕物理坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl PixelRect {
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
}

/// 颜色（sRGB，0-255），由 DisplayState 的 hex 解析而来。
#[derive(Debug, Clone, Copy)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
    pub const fn transparent() -> Self {
        Self { r: 0, g: 0, b: 0, a: 0 }
    }
}

/// 文本对齐方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Align {
    #[default]
    Right,
    Left,
    Center,
}

/// 一个待排版的瓦片（一个瓦片Tile可以占用多个单元格Cell）
#[derive(Clone)]
pub struct Tile {
    /// 排序/去重 key：`pluginId$metricId`。来自 MetricEnabledState 的顺序。
    pub key: String,
    /// 网格申请。v1 恒为 1×1；v2/v3 来自插件 PluginInfo.grid。
    pub grid: GridRequest,
    /// 渲染内容。
    pub content: TileContent,
    /// 是否为覆盖模式（来自 PluginInfoV3.display_mode == Overlay）。
    /// true = 不新起 tile，而是临时覆盖已排好的 v1 metrics 区域。
    /// v1/v2 恒为 false。
    pub is_overlay: bool,
}

impl Tile {
    /// 构造 v1 单元格（1×1，label + value + unit 三段式）。
    ///
    /// `decimals` 决定 value 的显示小数位；`level` 用于颜色分级（0=正常）。
    pub fn v1(label: impl Into<String>, value: f64, decimals: u32, unit: impl Into<String>, level: u32) -> Self {
        Self {
            key: String::new(),
            grid: GridRequest::CELL_1X1,
            content: TileContent::V1Text { label: label.into(), value, decimals, unit: unit.into(), level },
            is_overlay: false,
        }
    }

    /// 构造 v2 单元格（m×n，cells 数组整文本模式，支持 emoji）。
    ///
    /// `grid` 应来自插件 `PluginInfoV2.grids`；`align` 由宿主 PluginConfigs 决定；
    /// `cells` 长度决定横跨合并方式（见 [`TileContent::V2Text`] 文档）。
    pub fn v2(cells: Vec<String>, grid: GridRequest, align: Align, level: u32) -> Self {
        Self { key: String::new(), grid, content: TileContent::V2Text { cells, align, level }, is_overlay: false }
    }

    /// 构造 v3 单元格（m×n，插件自绘）。
    ///
    /// `grid` 来自插件 `PluginInfoV3.grid`（m∈{1,2}, n∈{1,2,3}）；
    /// `render_fn` 由宿主在调 plugin_render 时传入，插件用 init 时拿到的 HostRenderApi 画图。
    /// `is_overlay` 来自插件 `PluginInfoV3.display_mode`。
    pub fn v3(render_fn: monitor_plugin_abi::v3::PluginRenderFn, grid: GridRequest, plugin_id: impl Into<String>, is_overlay: bool) -> Self {
        Self { key: String::new(), grid, content: TileContent::V3Custom { render_fn, plugin_id: plugin_id.into() }, is_overlay }
    }

    /// 设置排序 key（builder 风格，链式调用）。
    #[inline]
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = key.into();
        self
    }

    /// 该 Tile 的告警 level（用于颜色分级）。v3 Custom 返回 0。
    pub fn level(&self) -> u32 {
        match &self.content {
            TileContent::V1Text { level, .. } => *level,
            TileContent::V2Text { level, .. } => *level,
            TileContent::V3Custom { .. } => 0,
        }
    }
}

/// 单元格内容：决定渲染器怎么画。
#[derive(Clone)]
pub enum TileContent {
    /// v1：宿主按 label / value / unit 三段式渲染。
    V1Text { label: String, value: f64, decimals: u32, unit: String, level: u32 },
    /// v2：宿主按 cells 数组渲染，每个 cell 一段文本（支持 emoji）。 一个 Tile 可以占用多个单元格（一行Cell一个单元格）。
    /// align 由宿主 PluginConfigs 决定，不传给插件。
    V2Text { cells: Vec<String>, align: Align, level: u32 },
    /// v3：插件自绘。渲染器把 D2D render target 的子区域交给插件的 render_fn。
    /// plugin_id 用于宿主侧查找（日志/调试）。
    V3Custom { render_fn: monitor_plugin_abi::v3::PluginRenderFn, plugin_id: String },
}

// =====================================================================
//  Renderable trait
//  ---------------------------------------------------------------------
//  把"数据 → Cell"的转换抽象出来。Metric（v1/v2 数据包装）实现此 trait，
//  唯一的版本 match 发生在 render() 里，调用方拿到的是统一的 Cell。
//
//  分层意义：
//    - PluginCollector::collect 返回 Vec<Metric>（原始数据，不掺渲染逻辑）
//    - PluginManager 调 metric.render(&ctx) 得到 Cell
//    - 渲染器只认 Cell，不关心数据来源
// =====================================================================

/// 渲染上下文：Metric 转成 Tile 需要的宿主侧信息（插件 id、网格、对齐、render_fn）。
#[derive(Debug, Clone, Copy)]
pub struct RenderCtx<'a> {
    /// 插件 id（用于构造排序 key `pluginId$metricId`）
    pub plugin_id: &'a str,
    /// 网格申请。v1 恒为 CELL_1X1；v2/v3 来自插件 PluginInfo
    pub grid: GridRequest,
    /// 文字对齐。v1 忽略；v2 由宿主 PluginConfigs 决定；v3 忽略
    pub align: Align,
    /// v3 render 函数指针。v1/v2 为 None。
    pub render_fn: Option<monitor_plugin_abi::v3::PluginRenderFn>,
    /// 是否为覆盖模式（v3 来自 PluginInfoV3.display_mode == Overlay）。v1/v2 恒为 false。
    pub is_overlay: bool,
}

/// 可渲染：把数据转换成 Tile
pub trait Renderable {
    fn render(&self, ctx: &RenderCtx<'_>) -> Tile;
}

impl Renderable for Metric {
    /// 把数据转换成 Cell。这里是唯一的版本 match。
    /// v1：1×1 网格，label/value/unit 三段式。
    /// v2：用 ctx.grid，tiles 数组整文本，align 来自 ctx。
    /// v3：用 ctx.grid + ctx.render_fn，Custom 自绘。
    fn render(&self, ctx: &RenderCtx<'_>) -> Tile {
        match self {
            Metric::V1(v) => Tile {
                key: MetricKey::new(ctx.plugin_id, &v.metric_id),
                grid: GridRequest::CELL_1X1,
                content: TileContent::V1Text {
                    label: v.label.clone(),
                    value: v.value,
                    decimals: v.decimals,
                    unit: v.unit.clone(),
                    level: v.level,
                },
                is_overlay: false,
            },
            Metric::V2(v) => Tile {
                // v2 一个插件 = 一个整体，key = pluginId$pluginId
                key: MetricKey::new(ctx.plugin_id, ctx.plugin_id),
                grid: ctx.grid,
                content: TileContent::V2Text { cells: v.cells.clone(), align: ctx.align, level: v.level },
                is_overlay: false,
            },
            Metric::V3(m) => {
                // v3：key = pluginId$pluginId，Custom 自绘
                let render_fn = ctx.render_fn.expect("v3 Metric 缺少 render_fn");
                Tile::v3(render_fn, ctx.grid, &m.plugin_id, ctx.is_overlay).with_key(MetricKey::new(&m.plugin_id, &m.plugin_id))
            }
        }
    }
}

/// metric key 拼接（pluginId$metricId），与 config.rs 的 MetricEnabledState::to_metric_key 对齐。
/// 此处仅用于给 Cell.key 赋值，实际顺序/开关由 PluginManager 管理。
struct MetricKey;

impl MetricKey {
    fn new(plugin_id: &str, metric_id: &str) -> String {
        format!("{}${}", plugin_id, metric_id)
    }
}
