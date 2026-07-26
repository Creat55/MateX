// =====================================================================
//  taskbar/engine/render/mod.rs
//  ---------------------------------------------------------------------
//  渲染后端抽象。当前提供 D2D 实现，v3 自绘通过 HostRenderApi 回调插件。
//
//  设计要点：
//  trait Renderer 把"tiles → 上屏"作为一个完整流程封装。
//      内部自行调用 [`super::layout`] 算 Layout（网格坐标），再由渲染器算出
//      像素 rect 画到 backing bitmap，最后通过 Compositor（UpdateLayeredWindow）
//      push 到分层窗口。
//    - 实现者持有所有图形资源（D2D factory / render target / 字体 / 画刷 /
//      backing DIB section / memory DC）。
//    - v3 自绘：D2D 实现遇到 [`super::TileContent::V3Custom`] 时，
//      通过 host_api 模块的 thread-local 上下文把 D2D target 暴露给插件，
//      插件调 HostRenderApi 函数表画图。宿主用 PushAxisAlignedClip 裁剪防越界。
// =====================================================================

pub mod d2d;
pub mod host_api;

use crate::config::DisplayState;
use crate::error::AppError;

use super::layout::Layout;
use super::scheduler::RenderReason;
use super::Tile;

/// 渲染后端抽象。
///
/// 职责（已拆分）：
///   1. 持有渲染资源（D2D factory / render target / 字体 / 画刷 等）。
///   2. `resize`：在窗口尺寸变化时重建 render target / backing bitmap。
///   3. `render`：把 tiles 按 Layout 画到 backing bitmap，并立即上屏（含 Compositor）。
///      不再内部调 layout——排版由调用方通过 layout 模块算好后传入。
///   4. `set_display`：用户改 DisplayState 后同步颜色 / 字体 / 单元格尺寸。
///
/// render 接受 RenderReason 参数，用于日志/调试。
pub trait Renderer {
    /// 重建渲染资源以适配新的客户区尺寸（物理像素）。
    fn resize(&mut self, width: u32, height: u32) -> Result<(), AppError>;

    /// 渲染 + 上屏。Layout 由外部调用方提供，Renderer 不参与排版。
    fn render(&mut self, tiles: &[Tile], layout: &Layout, reason: RenderReason) -> Result<(), AppError>;

    /// 同步 DisplayState（字体 / 颜色 / 单元格尺寸 等）。
    /// 内部决定是否需要重建字体 / render target。
    fn set_display(&mut self, display: DisplayState);

    /// 设置窗口屏幕位置，供 Compositor.present 传给 UpdateLayeredWindow 的 pptDst。
    /// 分层窗口位置必须通过 ULW 显式设置，pptDst=None 不随 SetWindowPos 更新。
    fn set_position(&mut self, x: i32, y: i32);

    /// 当前客户区物理尺寸（width, height）。0 表示尚未 resize。
    fn size(&self) -> (u32, u32);
}
