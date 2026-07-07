// =====================================================================
//  taskbar/engine/render/mod.rs
//  ---------------------------------------------------------------------
//  渲染后端抽象。当前提供 D2D 实现，v3 落地时可新增"插件自绘"后端。
//
//  设计要点：
//    - trait Renderer 把"tiles → 上屏"作为一个完整流程封装。
//      内部自行调用 [`super::layout`] 算 Scene，再画到 backing bitmap，
//      最后通过 Compositor（UpdateLayeredWindow）push 到分层窗口。
//    - 实现者持有所有图形资源（D2D factory / render target / 字体 / 画刷 /
//      backing DIB section / memory DC）。
//    - v3 未来路线：在 D2D 实现中遇到 [`super::TileContent::Custom`] 时，
//      把 D2D render target 的子区域指针通过 C ABI 传给插件，由插件调用
//      D2D C API 自绘（音乐示波器 / 股票 K 线图等）。当前仅占位跳过。
// =====================================================================

pub mod d2d;

use crate::config::DisplayState;
use crate::error::AppError;

use super::Tile;

/// 渲染后端抽象。
///
/// 实现者负责：
///   1. 持有渲染资源（D2D factory / render target / 字体 / 画刷 等）。
///   2. `resize`：在窗口尺寸变化时重建 render target / backing bitmap。
///   3. `render`：把 tiles 排版 + 画到 backing bitmap，并立即上屏（含 Compositor）。
///   4. `set_display`：用户改 DisplayState 后同步颜色 / 字体 / 单元格尺寸。
pub trait Renderer {
    /// 重建渲染资源以适配新的客户区尺寸（物理像素）。
    fn resize(&mut self, width: u32, height: u32) -> Result<(), AppError>;

    /// 排版 + 渲染 + 上屏。调用频率 = 数据变化频率（由采集线程 PostMessage 驱动）。
    fn render(&mut self, tiles: &[Tile]) -> Result<(), AppError>;

    /// 同步 DisplayState（字体 / 颜色 / 单元格尺寸 / padding 等）。
    /// 内部决定是否需要重建字体 / render target。
    fn set_display(&mut self, display: DisplayState);

    /// 当前客户区物理尺寸（width, height）。0 表示尚未 resize。
    fn size(&self) -> (u32, u32);
}
