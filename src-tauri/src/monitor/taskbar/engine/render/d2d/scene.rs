// =====================================================================
//  d2d/scene.rs
//  ---------------------------------------------------------------------
//  P2-5: Scene 对象 —— 提前计算好每个 tile 的像素 rect。
//  P2-4: RenderContext —— 打包所有绘制资源，传给 TilePainter。
//  P1-1/2: draw_text 内部查 text_cache，避免重复 encode_utf16。
//
//  Renderer 不再知道 layout 的存在——render() 只遍历 Scene.nodes。
// =====================================================================

use std::borrow::Cow;

use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;

use crate::monitor::taskbar::engine::layout::Layout;
use crate::monitor::taskbar::engine::{Align, PixelRect, Tile};

use super::cache::{CachedColors, LayoutParams};
use super::text::{TextCache, TextFormats};

// ---- P2-5: Scene ----

/// 场景节点：一个 tile 在屏幕上的位置 + 对应的 tile 索引。
pub struct SceneNode {
    pub rect: PixelRect,
    pub tile_index: usize,
}

/// 场景：所有节点的集合。render() 只遍历 nodes，不再关心 layout。
pub struct Scene {
    pub nodes: Vec<SceneNode>,
}

/// 翻页箭头槽的像素 rect（左、右）。仅 page_count > 1 时存在。
///
/// 与 build_scene 使用同一份 Layout.gutter，保证渲染与命中测试位置一致。
pub fn arrow_rects(layout: &Layout, width: i32, height: i32) -> (Option<PixelRect>, Option<PixelRect>) {
    if layout.page_count <= 1 || layout.gutter <= 0 {
        return (None, None);
    }
    let g = layout.gutter;
    (
        Some(PixelRect { x: 0, y: 0, w: g, h: height }),
        Some(PixelRect { x: width - g, y: 0, w: g, h: height }),
    )
}

/// 由 tiles + layout + 排版参数构造 Scene。
/// 纯函数，不依赖 D2D 资源。
///
/// 跳过 suppressed 的 cell（被 overlay 覆盖的 v1 metric 本帧不渲染）。
pub fn build_scene(
    tiles: &[Tile],
    layout: &Layout,
    params: &LayoutParams,
    _width: i32,
    height: i32,
) -> Scene {
    let grid_h = 2 * params.cell_h + params.gap_y;
    let offset_y = (height - grid_h).max(0) / 2;
    // 页内容在槽内固定左对齐：不同页列宽不同时不会左右跳。
    let offset_x = layout.gutter;

    let mut nodes = Vec::with_capacity(layout.visible_tile_indices.len());
    for &i in &layout.visible_tile_indices {
        let tile = &tiles[i];
        let placed = &layout.placements[i];
        // 跳过被 overlay 覆盖的 v1 cell（不生成 SceneNode，渲染器不会画它）
        if placed.suppressed {
            continue;
        }
        let cols = tile.grid.cols as i32;
        let rows = tile.grid.rows as i32;
        let rect = PixelRect {
            x: offset_x + placed.col as i32 * (params.cell_w + params.gap_x),
            y: offset_y + placed.row as i32 * (params.cell_h + params.gap_y),
            w: cols * params.cell_w + (cols - 1) * params.gap_x,
            h: rows * params.cell_h + (rows - 1) * params.gap_y,
        };
        nodes.push(SceneNode { rect, tile_index: i });
    }

    Scene { nodes }
}

// ---- P2-4: RenderContext ----

/// 渲染上下文：打包所有绘制所需的资源引用，传给 TilePainter。
///
/// 通过 split borrow 从 D2dRenderer 获取，避免每帧 .clone()（COM AddRef/Release）。
/// draw_text 方法内部查 text_cache 获取 UTF-16（P1-1/2）。
pub struct RenderContext<'a> {
    pub target: &'a ID2D1DCRenderTarget,
    pub brush: &'a ID2D1SolidColorBrush,
    pub formats: &'a TextFormats,
    pub colors: &'a CachedColors,
    pub params: &'a LayoutParams,
    pub text_cache: &'a TextCache,
    pub dpi_scale: f32,
    pub dwrite: &'a IDWriteFactory,
}

impl<'a> RenderContext<'a> {
    /// 画一段文本到指定 rect。
    ///
    /// P1-1/2: 优先查 text_cache 获取 UTF-16，未命中（如变化的 value）则临时 encode。
    /// 裁剪：PushAxisAlignedClip 把绘制范围限制在 rect 内，保证不溢出到相邻 cell。
    /// 文字本身走 ClearType 抗锯齿，clip 边缘用 aliased（性能优于 AA clip）。
    pub fn draw_text(&self, text: &str, rect: &PixelRect, color: D2D1_COLOR_F, align: Align) {
        if text.is_empty() {
            return;
        }
        // P1-1/2: 查缓存 → 未命中则临时 encode
        let utf16: Cow<'_, [u16]> = match self.text_cache.get(text) {
            Some(cached) => Cow::Borrowed(cached),
            None => Cow::Owned(text.encode_utf16().collect()),
        };
        if utf16.is_empty() {
            return;
        }
        // 退化 rect（宽/高 <= 0）会让 D2D 裁剪矩形无效；此时不压栈也不绘制，
        // 保证 Push/Pop 严格配对。
        if rect.w <= 0 || rect.h <= 0 {
            return;
        }

        let clip_rect = D2D_RECT_F {
            left: rect.x as f32,
            top: rect.y as f32,
            right: rect.right() as f32,
            bottom: rect.bottom() as f32,
        };
        let layout_rect = clip_rect;
        let format = match align {
            Align::Left => &self.formats.left,
            Align::Center => &self.formats.center,
            Align::Right => &self.formats.right,
        };
        unsafe {
            self.target.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_ALIASED);
            self.brush.SetColor(&color);
            self.target.DrawText(
                &utf16,
                format,
                &layout_rect,
                self.brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            self.target.PopAxisAlignedClip();
        }
    }
}
