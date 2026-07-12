// =====================================================================
//  taskbar/engine/render/d2d.rs
//  ---------------------------------------------------------------------
//  D2D 渲染器：用 Direct2D + DirectWrite 替换原 GDI 渲染。
//
//  为什么用 D2D：
//    - GDI 的 TextOutW 不支持抗锯齿（除 TrueType hint 外），文字边缘锯齿明显。
//    - GDI 的色键透明（SetLayeredWindowAttributes + LWA_COLORKEY）会让抗锯齿
//      文字带黑边——色键把所有 RGB(0,0,0) 像素变透明，但抗锯齿像素是
//      RGB(0,0,0) 与文字色的混合，色键误判为"接近黑"导致边缘像素丢失。
//    - D2D + DirectWrite 天然支持 ClearType / 灰度抗锯齿，且与 per-pixel alpha
//      分层窗口（UpdateLayeredWindow + ULW_ALPHA）配合完美，文字边缘干净。
//
//  架构（渲染 + 合成一体）：
//    1. 持有 ID2D1DCRenderTarget，绑定到一个内存 DC 上的 32-bit DIB section。
//    2. render(tiles) 流程：
//       a) layout 算 Scene（cells 在像素坐标系排好位置）。
//       b) BeginDraw → Clear(透明) → 遍历 PlacedTile，按 V1Text / V2Text 画文本。
//       c) EndDraw（D2D 把预乘 BGRA 写入 DIB section）。
//       d) UpdateLayeredWindow(ULW_ALPHA) 把 DIB 推到分层窗口——逐像素 alpha 上屏。
//
//  字体管理：
//    - 两个 IDWriteTextFormat（左对齐 / 右对齐），垂直始终居中。
//    - font_size 已按 DPI 缩放为物理像素后传给 DirectWrite（D2D DPI 设为 96，
//      这样我们的像素坐标 == D2D 坐标，省去 DIP 转换）。
//    - (font_size_physical, font_family) 任一变化都重建 text_format。
//
//  v3 自绘：遇到 TileContent::Custom 时，通过 host_api 模块的 thread-local 上下文
//    把 D2D target 暴露给插件，插件调 HostRenderApi 函数表画图。宿主用
//    PushAxisAlignedClip 裁剪防越界，catch_unwind 隔离插件 panic。
// =====================================================================

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow};

use crate::config::DisplayState;
use crate::error::AppError;

use super::super::layout::{self, LayoutInput};
use super::super::{Align, Tile, TileContent};
use super::Renderer;

// =====================================================================
//  D2dRenderer
// =====================================================================
pub struct D2dRenderer {
    hwnd: HWND,
    display: DisplayState,

    // D2D / DirectWrite factories（创建一次，长期持有）
    factory: ID2D1Factory,
    dwrite: IDWriteFactory,

    // Render target + brush（resize 时重建）
    target: Option<ID2D1DCRenderTarget>,
    brush: Option<ID2D1SolidColorBrush>,

    // Text formats（字体变化时重建）。三个：左 / 居中 / 右对齐，垂直都居中。
    text_format_left: Option<IDWriteTextFormat>,
    text_format_center: Option<IDWriteTextFormat>,
    text_format_right: Option<IDWriteTextFormat>,
    /// 字体签名：(font_size_physical, font_family)。任一变化都重建 text_format。
    text_format_sig: Option<(u32, String)>,

    // Compositor：memory DC + DIB section（render target 的 backing bitmap）
    mem_dc: HDC,
    /// 当前选入 mem_dc 的 DIB section。0 表示无。
    dib: HBITMAP,
    /// SelectObject 时保存的旧对象，drop 时还原。
    old_bmp: HGDIOBJ,
    /// DIB 尺寸（物理像素）。0 表示未创建。
    width: i32,
    height: i32,
}

impl D2dRenderer {
    /// 创建 D2D 渲染器。`hwnd` 用于查 DPI；后续 render 会把像素 push 到此窗口。
    pub fn new(hwnd: HWND, display: DisplayState) -> Result<Self, AppError> {
        // D2D / DirectWrite factory：单线程，创建一次
        let factory: ID2D1Factory = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }?;
        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }?;

        // 内存 DC：DIB section 的容器，render target 绑定到此 DC
        // CreateCompatibleDC 返回 HDC（非 Result），失败时返回无效句柄。
        let mem_dc = unsafe { CreateCompatibleDC(HDC::default()) };
        if mem_dc.is_invalid() {
            return Err(AppError::BusinessLogic("CreateCompatibleDC 返回空 DC".into()));
        }

        Ok(Self {
            hwnd,
            display,
            factory,
            dwrite,
            target: None,
            brush: None,
            text_format_left: None,
            text_format_center: None,
            text_format_right: None,
            text_format_sig: None,
            mem_dc,
            dib: HBITMAP::default(),
            old_bmp: HGDIOBJ::default(),
            width: 0,
            height: 0,
        })
    }

    // ---- DPI / 布局参数 ----

    fn dpi(&self) -> u32 {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        if dpi == 0 {
            96
        } else {
            dpi
        }
    }

    fn dpi_scale(&self) -> f64 {
        self.dpi() as f64 / 96.0
    }

    /// 计算排版参数（全部 DPI 缩放为物理像素）。
    /// 返回 (padding, cell_w, cell_h, gap_x, gap_y, label_w, label_gap, font_h)。
    fn layout_params(&self) -> LayoutParams {
        let scale = self.dpi_scale();
        let padding = (self.display.padding as f64 * scale) as i32;
        let cell_w = (self.display.cell_width as f64 * scale) as i32;
        let gap_x = (self.display.cell_gap_x as f64 * scale) as i32;
        let gap_y = (self.display.cell_gap_y as f64 * scale) as i32;
        let label_w = (self.display.label_width as f64 * scale) as i32;
        let label_gap = (self.display.label_gap as f64 * scale) as i32;
        let font_h = (self.display.font_size as f64 * scale) as i32;

        // cell_h：受窗口高度约束。2 行 + 1 个 gap_y 必须塞进 area_h，
        // 否则按比例缩。下限 = font_h + 2，保证文字至少能放下。
        let area_h = self.height;
        let configured_h = (self.display.cell_height as f64 * scale) as i32;
        let max_cell_h = (area_h - gap_y).max(1) / 2;
        let cell_h = configured_h.min(max_cell_h).max(font_h + 2);

        LayoutParams {
            padding,
            cell_w,
            cell_h,
            gap_x,
            gap_y,
            label_w,
            label_gap,
            font_h,
        }
    }

    // ---- 资源懒构建 ----

    /// 重建 / 复用 text_format。font_size_physical 或 font_family 变化时重建。
    fn ensure_text_format(&mut self) -> Result<(), AppError> {
        let scale = self.dpi_scale();
        let font_size_physical = (self.display.font_size as f64 * scale) as u32;
        let sig = (font_size_physical, self.display.font_family.clone());
        if self.text_format_sig.as_ref() == Some(&sig) {
            return Ok(());
        }

        // 字体族 → UTF-16 + NUL（PCWSTR 需要）
        let family_wide: Vec<u16> = self.display.font_family.encode_utf16().chain(std::iter::once(0)).collect();
        let family_pcwstr = PCWSTR(family_wide.as_ptr());
        let font_size_dip = font_size_physical as f32;

        // 左对齐 + 垂直居中（CreateTextFormat / SetTextAlignment / SetParagraphAlignment 均为 unsafe）
        let format_left = unsafe {
            self.dwrite.CreateTextFormat(
                family_pcwstr,
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size_dip,
                w!("zh-CN"),
            )?
        };
        unsafe {
            format_left.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            format_left.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }

        // 右对齐 + 垂直居中
        let format_right = unsafe {
            self.dwrite.CreateTextFormat(
                family_pcwstr,
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size_dip,
                w!("zh-CN"),
            )?
        };
        unsafe {
            format_right.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
            format_right.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }

        // 居中对齐 + 垂直居中
        let format_center = unsafe {
            self.dwrite.CreateTextFormat(
                family_pcwstr,
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size_dip,
                w!("zh-CN"),
            )?
        };
        unsafe {
            format_center.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            format_center.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }

        self.text_format_left = Some(format_left);
        self.text_format_center = Some(format_center);
        self.text_format_right = Some(format_right);
        self.text_format_sig = Some(sig);
        Ok(())
    }

    /// 重建 / 复用 DIB section。尺寸变化时重建。
    fn ensure_dib(&mut self) -> Result<(), AppError> {
        if self.width <= 0 || self.height <= 0 {
            return Ok(());
        }
        // 已有 DIB 且尺寸一致：跳过
        if self.dib.0 != 0 {
            return Ok(());
        }

        let bmi: BITMAPINFO = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.width,
                biHeight: -self.height, // 负值 = top-down（D2D 输出方向一致）
                biPlanes: 1,
                biBitCount: 32, // 32-bit BGRA
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD::default(); 1],
        };

        let mut pixels: *mut c_void = null_mut();
        let dib = unsafe { CreateDIBSection(self.mem_dc, &bmi, DIB_RGB_COLORS, &mut pixels, None, 0)? };

        // 选入 mem_dc，保存旧对象以便 drop 还原
        self.old_bmp = unsafe { SelectObject(self.mem_dc, dib) };
        self.dib = dib;
        Ok(())
    }

    /// 重建 / 复用 render target + brush。DIB 变化或首次调用时重建。
    fn ensure_target(&mut self) -> Result<(), AppError> {
        if self.target.is_some() && self.brush.is_some() {
            return Ok(());
        }

        // DC render target：渲染到 GDI DC，支持 per-pixel alpha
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
        let rect = RECT { left: 0, top: 0, right: self.width, bottom: self.height };
        unsafe { target.BindDC(self.mem_dc, &rect)?; }

        // 画刷：颜色每帧 SetColor，初始白色。
        // CreateSolidColorBrush 由 ID2D1DCRenderTarget Deref 到 ID2D1RenderTarget 获得，
        // 需要 Foundation_Numerics + Direct2D_Common feature。
        let init_color = D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 };
        let brush = unsafe { target.CreateSolidColorBrush(&init_color, None)? };

        self.target = Some(target);
        self.brush = Some(brush);
        Ok(())
    }

    // ---- 颜色工具 ----

    /// "#RRGGBB" → D2D1_COLOR_F（sRGB 0..1，alpha=1）
    fn color_f(hex: &str) -> D2D1_COLOR_F {
        let hex = hex.trim_start_matches('#');
        let c = u32::from_str_radix(hex, 16).unwrap_or(0xFFFFFF);
        let r = ((c >> 16) & 0xFF) as f32 / 255.0;
        let g = ((c >> 8) & 0xFF) as f32 / 255.0;
        let b = (c & 0xFF) as f32 / 255.0;
        D2D1_COLOR_F { r, g, b, a: 1.0 }
    }

    // ---- 上屏（Compositor）----

    /// UpdateLayeredWindow：把 mem_dc 中的 DIB（premultiplied BGRA）推到分层窗口。
    ///
    /// - pptDst = None：保持窗口当前位置（位置由 SetWindowPos 单独管理）。
    /// - psize = 当前 DIB 尺寸。
    /// - pblend = AC_SRC_OVER + AC_SRC_ALPHA（per-pixel alpha）。
    /// - dwFlags = ULW_ALPHA。
    ///
    /// windows 0.57 中 AC_SRC_OVER / AC_SRC_ALPHA 是 `u32` 常量（非结构体），
    /// UpdateLayeredWindow 在 `Win32::UI::WindowsAndMessaging` 模块，返回 `Result<()>`。
    fn present(&self) -> Result<(), AppError> {
        unsafe {
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let size = SIZE { cx: self.width, cy: self.height };
            let pt_src = POINT { x: 0, y: 0 };

            UpdateLayeredWindow(
                self.hwnd,
                self.mem_dc,
                None,
                Some(&size),
                self.mem_dc,
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .map_err(|e| AppError::BusinessLogic(format!("UpdateLayeredWindow 失败: {e}")))?;
            Ok(())
        }
    }

    // ---- 文本绘制 ----

    /// 画一段文本到指定 rect。`align` 决定用哪个 text_format。
    ///
    /// 关联函数（非 &self 方法）：避免 render() 中同时借用 self.target / self.brush /
    /// self.text_format_* 时与 self.display 的 split-borrow 冲突，从而省去每帧 4 次
    /// COM AddRef/Release（.clone()）。对高频重绘场景能减少同步开销。
    ///
    /// **裁剪（硬性规定）**：用 PushAxisAlignedClip 把绘制范围限制在 `rect` 内，
    /// 保证 96px cell width 不超出、不换行。文字超长部分被裁掉，不会溢出到相邻 cell。
    /// 用 D2D1_ANTIALIAS_MODE_ALIASED（非抗锯齿）做 clip——文字本身仍走 ClearType 抗锯齿，
    /// clip 边缘用 aliased 即可，性能优于 AA clip。
    fn draw_text(
        target: &ID2D1DCRenderTarget,
        brush: &ID2D1SolidColorBrush,
        text: &str,
        rect: &crate::monitor::taskbar::engine::PixelRect,
        color: D2D1_COLOR_F,
        align: Align,
        format_left: &IDWriteTextFormat,
        format_center: &IDWriteTextFormat,
        format_right: &IDWriteTextFormat,
    ) {
        if text.is_empty() {
            return;
        }
        // 文本 → UTF-16（DrawText 接收 &[u16]，无需 NUL 结尾，长度由 len 决定）
        let wide: Vec<u16> = text.encode_utf16().collect();
        let clip_rect = D2D_RECT_F {
            left: rect.x as f32,
            top: rect.y as f32,
            right: rect.right() as f32,
            bottom: rect.bottom() as f32,
        };
        // layout_rect 与 clip_rect 相同：文字在 cell 内排版，超出部分被 clip 裁掉
        let layout_rect = clip_rect;
        let format = match align {
            Align::Left => format_left,
            Align::Center => format_center,
            Align::Right => format_right,
        };
        unsafe {
            // PushAxisAlignedClip：开启裁剪栈（必须与 PopAxisAlignedClip 配对）
            target.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_ALIASED);
            // SetColor 接收 *const D2D1_COLOR_F，&color 隐式协变
            brush.SetColor(&color);
            // DrawText: string=&[u16], layoutrect=*const D2D_RECT_F（& 自动协变）, 返回 ()
            // ENABLE_COLOR_FONT：启用颜色字体（emoji 等彩色字形按原色渲染，不再被单色画笔覆盖）
            //   DirectWrite 字体回退会自动用 "Segoe UI Emoji" 渲染 emoji 字符，
            //   但必须显式启用此选项才会走彩色字形路径。
            target.DrawText(
                &wide,
                format,
                &layout_rect,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            // PopAxisAlignedClip：关闭当前裁剪层
            target.PopAxisAlignedClip();
        }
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
        if self.width == new_w && self.height == new_h && self.target.is_some() {
            return Ok(());
        }
        self.width = new_w;
        self.height = new_h;

        // 1. 释放 render target + brush（依赖 DIB，需重建）
        self.target = None;
        self.brush = None;

        // 2. 释放旧 DIB（如有）
        if self.dib.0 != 0 {
            unsafe {
                let _ = SelectObject(self.mem_dc, self.old_bmp);
                let _ = DeleteObject(self.dib);
            }
            self.dib = HBITMAP::default();
        }

        // 3. 重建 DIB + target + brush
        self.ensure_dib()?;
        self.ensure_target()?;
        Ok(())
    }

    fn render(&mut self, tiles: &[Tile]) -> Result<(), AppError> {
        if self.width <= 0 || self.height <= 0 || tiles.is_empty() {
            // 即使无数据也要清屏 + present，避免残留
            if self.width > 0 && self.height > 0 {
                self.render_empty()?;
            }
            return Ok(());
        }

        self.ensure_text_format()?;
        self.ensure_dib()?;
        self.ensure_target()?;

        // 预先读出 display 的颜色字段（避免绘制循环里反复借 self.display）
        let label_color = Self::color_f(&self.display.label_color);
        let text_color = Self::color_f(&self.display.text_color);
        let warn_color = Self::color_f(&self.display.warn_color);
        let danger_color = Self::color_f(&self.display.danger_color);
        let warn_level = self.display.warn_level;
        let danger_level = self.display.danger_level;

        // ---- 排版 ----
        let p = self.layout_params();
        let area_w = self.width - 2 * p.padding;
        let area_h = self.height;
        let scene = layout::layout(LayoutInput {
            tiles,
            area_w,
            area_h,
            cell_w: p.cell_w,
            cell_h: p.cell_h,
            gap_x: p.gap_x,
            gap_y: p.gap_y,
        });

        // ---- 预读 v3 自绘需要的值 ----
        // 在 split borrow self.target / self.brush 之前读取，避免 borrow 冲突。
        // dwrite_clone 每次 render 都 clone（COM AddRef），开销可忽略。
        let dpi_scale_f = self.dpi_scale() as f32;
        let dwrite_clone = self.dwrite.clone();

        // ---- 绘制 ----
        // 用裸引用访问 D2D 资源，避免每帧 .clone()（COM AddRef/Release）。
        // ensure_* 已在上方完成，这里只读不改，借用安全。
        let target = self.target.as_ref().unwrap();
        let brush = self.brush.as_ref().unwrap();
        let format_left = self.text_format_left.as_ref().unwrap();
        let format_center = self.text_format_center.as_ref().unwrap();
        let format_right = self.text_format_right.as_ref().unwrap();

        unsafe {
            target.BeginDraw();
            // 整屏清透明（premultiplied 0,0,0,0）
            target.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));

            for tile in &scene.tiles {
                match &tile.content {
                    TileContent::V1Text { label, value, decimals, unit, level } => {
                        let cell = &tile.cell_rects[0];
                        // label 段：左对齐，从 cell.x 起
                        if !label.is_empty() {
                            Self::draw_text(target, brush, label, cell, label_color, Align::Left, format_left, format_center, format_right);
                        }
                        // value + unit 段：左对齐，从 cell.x + label_w + label_gap 起
                        // 用左对齐 text_format + 偏移 layout_rect 实现"接在 label 后"
                        let val_str = format!("{:.*} {}", *decimals as usize, value, unit);
                        let val_color = if *level > danger_level {
                            danger_color
                        } else if *level > warn_level {
                            warn_color
                        } else {
                            text_color
                        };
                        let val_rect = crate::monitor::taskbar::engine::PixelRect {
                            x: cell.x + p.label_w + p.label_gap,
                            y: cell.y,
                            w: cell.w - p.label_w - p.label_gap,
                            h: cell.h,
                        };
                        Self::draw_text(target, brush, &val_str, &val_rect, val_color, Align::Left, format_left, format_center, format_right);
                    }
                    TileContent::V2Text { cells, align, level } => {
                        let color = if *level > danger_level {
                            danger_color
                        } else if *level > warn_level {
                            warn_color
                        } else {
                            text_color
                        };
                        for (i, cell_text) in cells.iter().enumerate() {
                            if i >= tile.cell_rects.len() {
                                break;
                            }
                            let cell = &tile.cell_rects[i];
                            Self::draw_text(target, brush, cell_text, cell, color, *align, format_left, format_center, format_right);
                        }
                    }
                    TileContent::Custom { render_fn, plugin_id } => {
                        // v3 自绘：把 tile 外框区域交给插件画
                        use std::panic::{catch_unwind, AssertUnwindSafe};
                        use windows::core::Interface;
                        use monitor_plugin_abi::v3::HostTarget;

                        let clip_rect = D2D_RECT_F {
                            left: tile.rect.x as f32,
                            top: tile.rect.y as f32,
                            right: tile.rect.right() as f32,
                            bottom: tile.rect.bottom() as f32,
                        };
                        let rect_arr = [clip_rect.left, clip_rect.top, clip_rect.right, clip_rect.bottom];

                        // target handle：D2D target 裸指针（插件透传给 HostRenderApi，
                        // host_api 函数从 thread-local 取真正的 target，target 参数只用于非空校验）
                        let target_handle = target.as_raw() as *const HostTarget;

                        // 设置 thread-local 渲染上下文（_guard drop 时自动清理）
                        let _guard = super::host_api::set_context(target.clone(), dwrite_clone.clone());

                        // PushAxisAlignedClip 裁剪：插件画的内容不会越出 tile 外框
                        target.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_ALIASED);

                        // catch_unwind：插件 panic 不能跨 FFI 边界（UB），拦截后继续渲染其他 tile
                        let pid_log = plugin_id.clone();
                        let panicked = catch_unwind(AssertUnwindSafe(|| {
                            (render_fn)(target_handle, rect_arr.as_ptr(), dpi_scale_f);
                        })).is_err();
                        if panicked {
                            eprintln!("[v3] plugin {} render panicked", pid_log);
                        }

                        target.PopAxisAlignedClip();
                    }
                }
            }

            let end_result = target.EndDraw(None, None);
            if end_result.is_err() {
                // D2DERR_RECREATE_TARGET 等：丢弃 target，下帧重建
                self.target = None;
                self.brush = None;
                return Ok(()); // 不报错，下帧自愈
            }
        }

        // ---- 上屏 ----
        self.present()?;
        Ok(())
    }

    fn set_display(&mut self, display: DisplayState) {
        let font_changed = display.font_size != self.display.font_size
            || display.font_family != self.display.font_family;
        self.display = display;
        if font_changed {
            // 强制重建 text_format
            self.text_format_left = None;
            self.text_format_center = None;
            self.text_format_right = None;
            self.text_format_sig = None;
        }
    }

    fn size(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }
}

impl D2dRenderer {
    /// 无数据时清屏 + present（避免上次内容残留）。
    fn render_empty(&mut self) -> Result<(), AppError> {
        self.ensure_dib()?;
        self.ensure_target()?;
        let target = self.target.as_ref().unwrap();
        unsafe {
            target.BeginDraw();
            target.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            let _ = target.EndDraw(None, None);
        }
        self.present()?;
        Ok(())
    }
}

impl Drop for D2dRenderer {
    fn drop(&mut self) {
        // 释放 D2D 资源（COM 对象，Drop 自动 Release，这里显式清 None 提示意图）
        self.brush = None;
        self.target = None;
        self.text_format_left = None;
        self.text_format_center = None;
        self.text_format_right = None;

        // 释放 GDI 资源
        unsafe {
            if self.dib.0 != 0 {
                let _ = SelectObject(self.mem_dc, self.old_bmp);
                let _ = DeleteObject(self.dib);
                self.dib = HBITMAP::default();
            }
            if !self.mem_dc.is_invalid() {
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

// =====================================================================
//  排版参数包（避免函数签名一长串）
// =====================================================================
struct LayoutParams {
    padding: i32,
    cell_w: i32,
    cell_h: i32,
    gap_x: i32,
    gap_y: i32,
    label_w: i32,
    label_gap: i32,
    #[allow(dead_code)]
    font_h: i32,
}
