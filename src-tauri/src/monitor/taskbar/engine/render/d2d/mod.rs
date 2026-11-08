// =====================================================================
//  d2d/mod.rs
//  ---------------------------------------------------------------------
//  D2D 渲染器入口：组合 Compositor / TextRenderer / Painter 等子模块。
//
//  架构（P2-1 职责拆分后）：
//    D2dRenderer
//      ├─ Compositor       (DIB + mem_dc + UpdateLayeredWindow 上屏)
//      ├─ TextRenderer     (IDWriteTextFormat 管理 + TextCache UTF-16 缓存)
//      ├─ CachedColors     (P1-4 颜色缓存)
//      ├─ CachedParams     (P1-3 排版参数缓存)
//      └─ render()         → build_scene() → RenderContext → TilePainter
//
//  render 流程（P2-2 拆分后）：
//    1. ensure 资源（text_format / DIB / target）
//    2. P1-3: 获取缓存的 LayoutParams
//    3. P1-1/2: 预编码所有文本到 text_cache
//    4. P2-5: build_scene（提前算好每个 tile 的像素 rect）
//    5. P2-4: 构造 RenderContext（split borrow，零 COM clone）
//    6. 遍历 Scene.nodes → match content → V1Painter/V2Painter/V3Painter
//    7. EndDraw → Compositor.present
// =====================================================================

use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;

use crate::config::DisplayState;
use crate::error::AppError;
use crate::monitor::taskbar::engine::layout::Layout;
use crate::monitor::taskbar::engine::scheduler::RenderReason;
use crate::monitor::taskbar::engine::{Align, Tile, TileContent};

use super::Renderer;

/// render target 世代号：每创建一个新 target 自增一次。
///
/// v3 插件缓存了位图句柄（位图属于创建时的 target），target 重建后继续绘制会得到
/// `D2DERR_WRONG_RESOURCE_DOMAIN`。插件通过 `HostApiV3.target_epoch` 查询该值，
/// 发现变化就销毁全部位图缓存并重建。0 = 尚未创建 target。
static TARGET_EPOCH: AtomicU32 = AtomicU32::new(0);

/// 当前 render target 世代号（供 host_api 暴露给插件）。
pub fn target_epoch() -> u32 {
    TARGET_EPOCH.load(Ordering::Acquire)
}

/// 窗口底色的 alpha。不能为 0：分层窗口的鼠标命中测试按像素 alpha 判定，
/// alpha=0 的区域（tile 之间的空隙、文字笔画之外）会把鼠标事件漏给下面窗口
/// ——实测同一屏幕坐标 WindowFromPoint 在空隙处返回 Shell_TrayWnd，即使监控条
/// Z 序更高、WM_NCHITTEST 也返回 HTCLIENT（系统根本不会把消息路由过来）。
/// 1/255 视觉上等同于全透明，但整个窗口矩形都参与命中，右键/滚轮不再点空。
const WINDOW_BASE_ALPHA: f32 = 1.0 / 255.0;

pub mod cache;
pub mod compositor;
pub mod painter;
pub mod scene;
pub mod text;

use cache::{CachedColors, CachedParams};
use compositor::Compositor;
use painter::{TilePainter, V1Painter, V2Painter, V3Painter};
use scene::{arrow_rects, build_scene, RenderContext};
use text::{TextCache, TextRenderer};

// =====================================================================
//  D2dRenderer
// =====================================================================

pub struct D2dRenderer {
    hwnd: HWND,
    display: DisplayState,

    // D2D / DirectWrite factories（创建一次，长期持有）
    factory: ID2D1Factory,

    // Render target + brush（resize 时重建）
    target: Option<ID2D1DCRenderTarget>,
    brush: Option<ID2D1SolidColorBrush>,

    // P2-1: 职责拆分的子模块
    compositor: Compositor,
    text_renderer: TextRenderer,

    // P1 缓存
    cached_colors: CachedColors,
    cached_params: CachedParams,
    text_cache: TextCache,
}

impl D2dRenderer {
    pub fn new(hwnd: HWND, display: DisplayState) -> Result<Self, AppError> {
        let factory: ID2D1Factory = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }?;
        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }?;
        let compositor = Compositor::new()?;
        let cached_colors = CachedColors::from_display(&display, cache::taskbar_uses_light_theme());

        Ok(Self {
            hwnd,
            display,
            factory,
            target: None,
            brush: None,
            compositor,
            text_renderer: TextRenderer::new(dwrite),
            cached_colors,
            cached_params: CachedParams::new(),
            text_cache: TextCache::new(),
        })
    }

    // ---- DPI ----

    fn dpi(&self) -> u32 {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        if dpi == 0 { 96 } else { dpi }
    }

    /// 系统明暗主题变化（WM_SETTINGCHANGE / ImmersiveColorSet）时重建调色板。
    ///
    /// 只重算颜色缓存，不重建 target/DIB/文本格式；深色主题下颜色值与原实现相同。
    pub fn refresh_theme(&mut self) {
        self.cached_colors = CachedColors::from_display(&self.display, cache::taskbar_uses_light_theme());
    }

    // ---- 资源懒构建 ----

    /// 重建 / 复用 render target + brush。DIB 变化或首次调用时重建。
    fn ensure_target(&mut self) -> Result<(), AppError> {
        if self.target.is_some() && self.brush.is_some() {
            return Ok(());
        }

        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0, // 96 DPI：D2D 坐标 == 物理像素，省去 DIP 转换
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target: ID2D1DCRenderTarget = unsafe { self.factory.CreateDCRenderTarget(&props) }?;

        // 绑定到 mem_dc 的整个客户区
        let (w, h) = self.compositor.size();
        let rect = RECT { left: 0, top: 0, right: w, bottom: h };
        unsafe { target.BindDC(self.compositor.mem_dc, &rect)?; }

        let init_color = D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 };
        let brush = unsafe { target.CreateSolidColorBrush(&init_color, None)? };

        self.target = Some(target);
        self.brush = Some(brush);
        // 新 target 已就绪：递增世代号，通知插件丢弃上一代 target 的位图缓存。
        TARGET_EPOCH.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    // ---- P1-1/2: 文本预编码 ----

    /// 预编码所有文本到 text_cache。
    /// label（不变文本）首次 encode 后缓存；value 每次不同但 encode_utf16 很快。
    fn prime_text_cache(&mut self, tiles: &[Tile]) {
        for tile in tiles {
            match &tile.content {
                TileContent::V1Text { label, value, decimals, unit, .. } => {
                    self.text_cache.prime(label);
                    let val_str = format!("{:.*} {}", *decimals as usize, value, unit);
                    self.text_cache.prime(&val_str);
                }
                TileContent::V2Text { cells, .. } => {
                    for c in cells {
                        self.text_cache.prime(c);
                    }
                }
                TileContent::V3Custom { .. } => {}
            }
        }
    }

    /// 无数据时清屏 + present（避免上次内容残留）。
    fn render_empty(&mut self) -> Result<(), AppError> {
        self.compositor.ensure_dib()?;
        self.ensure_target()?;
        let target = self.target.as_ref().unwrap();
        unsafe {
            target.BeginDraw();
            target.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: WINDOW_BASE_ALPHA }));
            let _ = target.EndDraw(None, None);
        }
        self.compositor.present(self.hwnd)?;
        Ok(())
    }
}

// =====================================================================
//  Renderer 实现
// =====================================================================

impl Renderer for D2dRenderer {
    fn resize(&mut self, width: u32, height: u32) -> Result<(), AppError> {
        let new_w = width as i32;
        let new_h = height as i32;
        if new_w <= 0 || new_h <= 0 {
            return Ok(());
        }
        let (cur_w, cur_h) = self.compositor.size();
        if cur_w == new_w && cur_h == new_h && self.target.is_some() {
            return Ok(());
        }

        // 1. 释放 render target + brush（依赖 DIB，需重建）
        self.target = None;
        self.brush = None;

        // 2. resize compositor（释放旧 DIB，标记需重建）
        self.compositor.resize(new_w, new_h);

        // 3. P1-3: 失效排版参数缓存（height 变了）
        self.cached_params.invalidate();

        // 4. 重建 DIB + target + brush
        self.compositor.ensure_dib()?;
        self.ensure_target()?;
        Ok(())
    }

    fn render(&mut self, tiles: &[Tile], layout: &Layout, _reason: RenderReason) -> Result<(), AppError> {
        let (width, height) = self.compositor.size();
        if width <= 0 || height <= 0 || tiles.is_empty() {
            if width > 0 && height > 0 {
                self.render_empty()?;
            }
            return Ok(());
        }

        // 1. 确保资源就绪
        let dpi = self.dpi();
        let scale = dpi as f64 / 96.0;
        let font_size_physical = (self.display.font_size as f64 * scale) as u32;
        self.text_renderer.ensure(font_size_physical, &self.display.font_family)?;
        self.compositor.ensure_dib()?;
        self.ensure_target()?;

        // 2. P1-3: 获取缓存的 LayoutParams（dpi/display/height 不变时返回缓存）
        let params = self.cached_params.get(&self.display, dpi, height);

        // 3. P1-1/2: 预编码所有文本到 text_cache
        self.prime_text_cache(tiles);

        // 4. P2-5: 构造 Scene（提前算好每个 tile 的像素 rect）
        let scene = build_scene(tiles, layout, &params, width, height);

        // 5. P2-4: 构造 RenderContext（split borrow，零 COM clone）
        let formats = self
            .text_renderer
            .formats()
            .ok_or_else(|| AppError::BusinessLogic(crate::t!("error.text_format")))?;
        let ctx = RenderContext {
            target: self.target.as_ref().unwrap(),
            brush: self.brush.as_ref().unwrap(),
            formats,
            colors: &self.cached_colors,
            params: &params,
            text_cache: &self.text_cache,
            dpi_scale: scale as f32,
            dwrite: self.text_renderer.dwrite(),
        };

        // 6. 绘制：遍历 Scene.nodes → match content → 对应 Painter
        let end_result = unsafe {
            ctx.target.BeginDraw();
            ctx.target.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: WINDOW_BASE_ALPHA }));

            for node in &scene.nodes {
                let tile = &tiles[node.tile_index];
                match &tile.content {
                    TileContent::V1Text { .. } => V1Painter::paint(&ctx, &node.rect, tile),
                    TileContent::V2Text { .. } => V2Painter::paint(&ctx, &node.rect, tile),
                    TileContent::V3Custom { .. } => V3Painter::paint(&ctx, &node.rect, tile),
                }
            }

            // 翻页箭头：仅 page_count > 1 时出现；首/末页置灰。
            if layout.page_count > 1 {
                let (left, right) = arrow_rects(layout, width, height);
                if let Some(rect) = left {
                    let color = if layout.page_index > 0 { ctx.colors.text } else { ctx.colors.label };
                    ctx.draw_text("‹", &rect, color, Align::Center);
                }
                if let Some(rect) = right {
                    let color = if layout.page_index + 1 < layout.page_count {
                        ctx.colors.text
                    } else {
                        ctx.colors.label
                    };
                    ctx.draw_text("›", &rect, color, Align::Center);
                }
            }

            ctx.target.EndDraw(None, None)
        };

        // ctx 的借用在此处已结束（NLL），可以修改 self.target
        if end_result.is_err() {
            // D2DERR_RECREATE_TARGET 等：丢弃 target，下帧重建
            self.target = None;
            self.brush = None;
            return Ok(());
        }

        // 7. 上屏
        self.compositor.present(self.hwnd)?;
        Ok(())
    }

    fn set_display(&mut self, display: DisplayState) {
        let font_changed =
            display.font_size != self.display.font_size || display.font_family != self.display.font_family;
        self.display = display;

        // P1-4: 重建颜色缓存（同时跟随系统明暗主题）
        self.cached_colors = CachedColors::from_display(&self.display, cache::taskbar_uses_light_theme());
        // P1-3: 失效排版参数缓存
        self.cached_params.invalidate();
        // P1-1/2: 清空文本缓存（防止旧 value 条目无限积累）
        self.text_cache.clear();
        if font_changed {
            // 强制重建 text_format
            self.text_renderer.invalidate();
        }
    }

    fn set_position(&mut self, x: i32, y: i32) {
        self.compositor.set_position(x, y);
    }

    fn size(&self) -> (u32, u32) {
        let (w, h) = self.compositor.size();
        (w as u32, h as u32)
    }
}

impl Drop for D2dRenderer {
    fn drop(&mut self) {
        // COM 对象 Drop 自动 Release，这里显式清 None 提示意图。
        // Compositor 有自己的 Drop 释放 DIB + mem_dc。
        self.brush = None;
        self.target = None;
    }
}
