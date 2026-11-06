// =====================================================================
//  d2d/painter.rs
//  ---------------------------------------------------------------------
//  P2-2: render() 拆分 —— draw_v1 / draw_v2 / draw_v3 各自独立。
//  P2-3: TilePainter trait —— Renderer 不需要知道具体绘制逻辑。
//
//  trait TilePainter 的 paint 方法是关联函数（无 &self），
//  调用方通过 match content 静态分发到对应 Painter，零虚函数开销。
// =====================================================================

use windows::core::Interface;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;

use crate::monitor::taskbar::engine::{Align, PixelRect, Tile, TileContent};

use super::cache::LayoutParams;
use super::scene::RenderContext;

// ---- P2-3: TilePainter trait ----

/// 每个 tile 版本的绘制策略。
/// 调用方 match tile.content 后静态分发到对应 Painter。
pub trait TilePainter {
    fn paint(ctx: &RenderContext<'_>, rect: &PixelRect, tile: &Tile);
}

// ---- V1Painter ----

pub struct V1Painter;

impl TilePainter for V1Painter {
    fn paint(ctx: &RenderContext<'_>, rect: &PixelRect, tile: &Tile) {
        let TileContent::V1Text { label, value, decimals, unit, level } = &tile.content else { return };
        let p = ctx.params;

        // label 段：左对齐，从 rect.x 起
        if !label.is_empty() {
            ctx.draw_text(label, rect, ctx.colors.label, Align::Left);
        }

        // value + unit 段：接在 label 后，左对齐
        let val_str = format!("{:.*} {}", *decimals as usize, value, unit);
        let val_color = ctx.colors.value_color(*level);
        let val_rect = PixelRect {
            x: rect.x + p.label_w + p.label_gap,
            y: rect.y,
            // label + gap 超出 cell 宽度时值区宽度会为负，clamp 到 0 避免无效裁剪矩形
            w: (rect.w - p.label_w - p.label_gap).max(0),
            h: rect.h,
        };
        ctx.draw_text(&val_str, &val_rect, val_color, Align::Left);
    }
}

// ---- V2Painter ----

pub struct V2Painter;

impl TilePainter for V2Painter {
    fn paint(ctx: &RenderContext<'_>, rect: &PixelRect, tile: &Tile) {
        let TileContent::V2Text { cells: texts, align, level } = &tile.content else { return };
        let color = ctx.colors.value_color(*level);

        let sub_rects = split_v2_rects(rect, tile.grid.rows as usize, tile.grid.cols as usize, texts.len(), ctx.params);
        for (text, r) in texts.iter().zip(sub_rects.iter()) {
            ctx.draw_text(text, r, color, *align);
        }
    }
}

// ---- V3Painter ----

pub struct V3Painter;

impl TilePainter for V3Painter {
    fn paint(ctx: &RenderContext<'_>, rect: &PixelRect, tile: &Tile) {
        let TileContent::V3Custom { render_fn, plugin_id } = &tile.content else { return };

        use monitor_plugin_abi::v3::HostTarget;

        // 已判定失败的插件不再调用：宿主侧失败隔离（停止调用 + 上报），
        // 避免对同一故障插件反复执行自绘。
        if crate::monitor::plugin_manager::is_plugin_failed(plugin_id) {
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
        let rect_arr = [clip_rect.left, clip_rect.top, clip_rect.right, clip_rect.bottom];

        // target handle：D2D target 裸指针（插件透传给 HostRenderApi，
        // host_api 函数从 thread-local 取真正的 target，此参数只用于非空校验）
        let target_handle = ctx.target.as_raw() as *const HostTarget;

        // 经 LIVE 调用门执行：插件可能已被热卸载（tile 还是上一轮布局的缓存），
        // 门内校验"该插件仍以同一函数指针登记"，并在整个绘制期间持有读锁，
        // 阻止卸载方在 render_fn 执行中 FreeLibrary。
        crate::monitor::plugin_manager::paint_v3_if_live(plugin_id, *render_fn, || {
            // 设置 thread-local 渲染上下文（_guard drop 时自动清理）
            let _guard = super::super::host_api::set_context(ctx.target.clone(), ctx.dwrite.clone());

            // PushAxisAlignedClip 裁剪：插件画的内容不会越出 tile 外框
            unsafe { ctx.target.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_ALIASED); }

            // 直接调用，不做 catch_unwind：Rust ≥1.81 起 panic 不允许跨越 `extern "C"` 边界，
            // 插件内部 panic 会在边界处直接 abort 整个进程，宿主侧的 catch_unwind 无法拦截。
            // 真正的 panic 兜底必须由插件在自己的最外层 `extern "C"` 函数内完成；
            // 宿主侧只负责失败隔离：观测到失败后停止调用该插件（见 PluginHandle::is_failed
            // 与上面的 is_plugin_failed 检查），并把它从 tile 布局中移除。
            unsafe { (render_fn)(target_handle, rect_arr.as_ptr(), ctx.dpi_scale); }

            unsafe { ctx.target.PopAxisAlignedClip(); }
        });
    }
}

// ---- V2Text 子矩形切分 ----

/// V2Text 的 cells 数组里每段文本需要一个像素 rect 来画。本函数把 tile 的
/// 外框 rect 按规则切成若干子矩形，返回顺序与 texts 顺序对齐。
///
/// 切分规则（按 texts.len() 与 grid 行列数的关系）：
///   - len == 1              → 单条横跨整个 tile_rect
///   - len == rows && cols==2 → 每行横跨（左右两列合并为一条）
///   - 其它（含满格 rows*cols）→ 按 grid 行优先切等大子矩形，多余文本由 zip 截断
fn split_v2_rects(tile: &PixelRect, rows: usize, cols: usize, len: usize, p: &LayoutParams) -> Vec<PixelRect> {
    let grid_cells = || -> Vec<PixelRect> {
        (0..rows * cols)
            .map(|i| {
                let row = i / cols;
                let col = i % cols;
                PixelRect {
                    x: tile.x + col as i32 * (p.cell_w + p.gap_x),
                    y: tile.y + row as i32 * (p.cell_h + p.gap_y),
                    w: p.cell_w,
                    h: p.cell_h,
                }
            })
            .collect()
    };

    if len == 1 {
        // 单条横跨整个 tile
        vec![*tile]
    } else if len == rows && cols == 2 {
        // 每行横跨整行（cols 列合并为一条）
        (0..rows)
            .map(|row| PixelRect {
                x: tile.x,
                y: tile.y + row as i32 * (p.cell_h + p.gap_y),
                w: cols as i32 * p.cell_w + (cols as i32 - 1) * p.gap_x,
                h: p.cell_h,
            })
            .collect()
    } else {
        // 满格或降级：按 grid 切，多余文本由调用方 zip 截断
        grid_cells()
    }
}
