// =====================================================================
//  taskbar/engine/render/host_api.rs
//  ---------------------------------------------------------------------
//  HostRenderApi 的实现：把 v3 插件的 C ABI 调用转成 D2D 绘制操作。
//
//  难点：HostRenderApi 函数是 `extern "C" fn`，不能携带状态（无 self）。
//  解法：用 thread-local 存"当前帧渲染上下文"（D2D target + brush + dwrite）。
//  D2dRenderer::render 进入 Custom 分支前 set，离开后 with。
//
//  生命周期安全：thread-local 只在 render() 期间有值，plugin_render 同步调用，
//  插件不能保存 target 指针异步使用（C ABI 契约约束）。
//
//  资源缓存：brush 和 text_format 按 (color, font_size) 缓存在 thread-local，
//  每个 (color, font_size) 组合首次创建 COM 对象并缓存，后续直接复用。
//  用 usize 索引返回缓存项，避免返回引用导致 borrow 冲突（后续还需借用
//  ctx.target 画图）。
// =====================================================================

use std::cell::RefCell;
use std::ffi::c_void;

use windows::core::PCWSTR;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;

use monitor_plugin_abi::v3::{Color, HostTarget, TEXT_ALIGN_CENTER, TEXT_ALIGN_LEFT, TEXT_ALIGN_RIGHT};

// =====================================================================
//  当前帧渲染上下文（thread-local）
// =====================================================================

/// 当前帧的 D2D 资源引用。D2dRenderer.render 进入 Custom 分支前 set。
pub struct RenderContext {
    pub target: ID2D1DCRenderTarget,
    pub dwrite: IDWriteFactory,
    /// 缓存的 brush：按 color 复用（同帧内多次用同色不重建）
    brush_cache: Vec<(Color, ID2D1SolidColorBrush)>,
    /// 缓存的 text_format：按 font_size 复用
    text_format_cache: Vec<(f32, IDWriteTextFormat)>,
}

thread_local! {
    static CURRENT: RefCell<Option<RenderContext>> = RefCell::new(None);
}

impl RenderContext {
    /// 查找或创建指定颜色的 brush，返回缓存索引。
    /// 用索引而非引用返回，避免 borrow 冲突（后续还需借用 ctx.target 画图）。
    fn get_or_create_brush(&mut self, color: Color) -> Option<usize> {
        if let Some(i) = self.brush_cache.iter().position(|(c, _)| *c == color) {
            return Some(i);
        }
        let d2d_color = color_to_d2d(color);
        let brush = unsafe { self.target.CreateSolidColorBrush(&d2d_color, None).ok()? };
        self.brush_cache.push((color, brush));
        Some(self.brush_cache.len() - 1)
    }

    /// 查找或创建指定字号的 text_format，返回缓存索引。
    fn get_or_create_text_format(&mut self, font_size: f32) -> Option<usize> {
        if let Some(i) = self.text_format_cache.iter().position(|(s, _)| (*s - font_size).abs() < 0.01) {
            return Some(i);
        }
        let family: Vec<u16> = "Segoe UI".encode_utf16().chain(std::iter::once(0)).collect();
        let format = unsafe {
            self.dwrite
                .CreateTextFormat(
                    PCWSTR(family.as_ptr()),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    font_size,
                    windows::core::w!("zh-CN"),
                )
                .ok()?
        };
        // 禁止换行：taskbar 空间有限，长文本应单行显示（由 PushAxisAlignedClip 裁剪）
        unsafe { format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).ok()? };
        self.text_format_cache.push((font_size, format));
        Some(self.text_format_cache.len() - 1)
    }
}

/// D2dRenderer.render 进入 Custom 分支前调用：set 当前帧上下文。
/// 返回一个 Guard，drop 时自动清理，确保 thread-local 不会泄漏到帧外。
pub fn set_context(target: ID2D1DCRenderTarget, dwrite: IDWriteFactory) -> ContextGuard {
    let ctx = RenderContext {
        target,
        dwrite,
        brush_cache: Vec::new(),
        text_format_cache: Vec::new(),
    };
    CURRENT.with(|c| *c.borrow_mut() = Some(ctx));
    ContextGuard
}

/// drop 时清理 thread-local 渲染上下文。
pub struct ContextGuard;
impl Drop for ContextGuard {
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = None);
    }
}

// =====================================================================
//  工具函数
// =====================================================================

/// 0xAARRGGBB → D2D1_COLOR_F（sRGB 0..1）
fn color_to_d2d(color: Color) -> D2D1_COLOR_F {
    let a = ((color >> 24) & 0xFF) as f32 / 255.0;
    let r = ((color >> 16) & 0xFF) as f32 / 255.0;
    let g = ((color >> 8) & 0xFF) as f32 / 255.0;
    let b = (color & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F { r, g, b, a }
}

/// 读取 rect 指针（4 个 f32）
unsafe fn read_rect(rect: *const f32) -> D2D_RECT_F {
    if rect.is_null() {
        D2D_RECT_F { left: 0.0, top: 0.0, right: 0.0, bottom: 0.0 }
    } else {
        unsafe { D2D_RECT_F { left: *rect, top: *rect.add(1), right: *rect.add(2), bottom: *rect.add(3) } }
    }
}

// =====================================================================
//  HostRenderApi 函数实现
//  ---------------------------------------------------------------------
//  每个函数从 thread-local 取 RenderContext，先通过 get_or_create_* 拿到
//  缓存索引（&mut ctx），再用索引 split borrow 出 format/brush（&ctx.field）
//  和 target（&ctx.target）画图。三者是不同字段的不可变借用，可共存。
// =====================================================================

pub extern "C" fn draw_text(target: *const HostTarget, rect: *const f32, text: *const std::ffi::c_char, font_size: f32, color: Color, align: u32) {
    let _ = CURRENT.with(|c| {
        let mut cell = c.borrow_mut();
        let ctx = cell.as_mut()?;
        if target.is_null() || text.is_null() {
            return Some(());
        }

        let text_str = unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy();
        let wide: Vec<u16> = text_str.encode_utf16().collect();
        let layout = unsafe { read_rect(rect) };

        let alignment = match align {
            TEXT_ALIGN_LEFT => DWRITE_TEXT_ALIGNMENT_LEADING,
            TEXT_ALIGN_RIGHT => DWRITE_TEXT_ALIGNMENT_TRAILING,
            TEXT_ALIGN_CENTER => DWRITE_TEXT_ALIGNMENT_CENTER,
            _ => DWRITE_TEXT_ALIGNMENT_LEADING,
        };

        // 先创建/查找缓存项（&mut ctx），再 split borrow 画图
        let format_idx = ctx.get_or_create_text_format(font_size)?;
        let brush_idx = ctx.get_or_create_brush(color)?;

        let format = &ctx.text_format_cache[format_idx].1;
        let brush = &ctx.brush_cache[brush_idx].1;

        unsafe { format.SetTextAlignment(alignment).ok()? };
        unsafe { format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER).ok()? };

        unsafe {
            ctx.target.DrawText(
                &wide,
                format,
                &layout,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
        Some(())
    });
}

pub extern "C" fn fill_rect(target: *const HostTarget, rect: *const f32, color: Color) {
    let _ = CURRENT.with(|c| {
        let mut cell = c.borrow_mut();
        let ctx = cell.as_mut()?;
        if target.is_null() || rect.is_null() {
            return Some(());
        }
        let d2d_rect = unsafe { read_rect(rect) };
        let brush_idx = ctx.get_or_create_brush(color)?;
        let brush = &ctx.brush_cache[brush_idx].1;
        unsafe { ctx.target.FillRectangle(&d2d_rect, brush) };
        Some(())
    });
}

pub extern "C" fn draw_rect(target: *const HostTarget, rect: *const f32, color: Color, stroke_width: f32) {
    let _ = CURRENT.with(|c| {
        let mut cell = c.borrow_mut();
        let ctx = cell.as_mut()?;
        if target.is_null() || rect.is_null() {
            return Some(());
        }
        let d2d_rect = unsafe { read_rect(rect) };
        let brush_idx = ctx.get_or_create_brush(color)?;
        let brush = &ctx.brush_cache[brush_idx].1;
        unsafe { ctx.target.DrawRectangle(&d2d_rect, brush, stroke_width, None) };
        Some(())
    });
}

pub extern "C" fn draw_line(target: *const HostTarget, x1: f32, y1: f32, x2: f32, y2: f32, color: Color, stroke_width: f32) {
    let _ = CURRENT.with(|c| {
        let mut cell = c.borrow_mut();
        let ctx = cell.as_mut()?;
        if target.is_null() {
            return Some(());
        }
        let brush_idx = ctx.get_or_create_brush(color)?;
        let brush = &ctx.brush_cache[brush_idx].1;
        let p1 = D2D_POINT_2F { x: x1, y: y1 };
        let p2 = D2D_POINT_2F { x: x2, y: y2 };
        unsafe { ctx.target.DrawLine(p1, p2, brush, stroke_width, None) };
        Some(())
    });
}

pub extern "C" fn draw_circle(target: *const HostTarget, cx: f32, cy: f32, radius: f32, color: Color, stroke_width: f32) {
    let _ = CURRENT.with(|c| {
        let mut cell = c.borrow_mut();
        let ctx = cell.as_mut()?;
        if target.is_null() {
            return Some(());
        }
        let brush_idx = ctx.get_or_create_brush(color)?;
        let brush = &ctx.brush_cache[brush_idx].1;
        let ellipse = D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: radius, radiusY: radius };
        unsafe { ctx.target.DrawEllipse(&ellipse, brush, stroke_width, None) };
        Some(())
    });
}

pub extern "C" fn draw_bitmap(target: *const HostTarget, bitmap: *const c_void, dst_rect: *const f32, src_rect: *const f32) {
    let _ = CURRENT.with(|c| {
        let mut cell = c.borrow_mut();
        let ctx = cell.as_mut()?;
        if target.is_null() || bitmap.is_null() || dst_rect.is_null() {
            return Some(());
        }
        // bitmap 是 create_bitmap 返回的堆指针，指向一个 ID2D1Bitmap 对象。
        // 必须解引用获取引用，不能 transmute（transmute 会复制 COM 对象内存，是 UB）。
        let bmp: &ID2D1Bitmap = unsafe { &*(bitmap as *const ID2D1Bitmap) };
        let dst = unsafe { read_rect(dst_rect) };
        let src = if src_rect.is_null() { None } else { Some(unsafe { read_rect(src_rect) }) };
        let src_ptr: Option<*const D2D_RECT_F> = src.as_ref().map(|r| r as *const _);
        unsafe { ctx.target.DrawBitmap(bmp, Some(&dst as *const _), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, src_ptr) };
        Some(())
    });
}

// =====================================================================
//  push_clip / pop_clip：子区域裁剪
//  ---------------------------------------------------------------------
//  插件在绘制子区域时用 push_clip 限制绘制范围，防止溢出到其他区域。
//  必须与 pop_clip 配对使用。
// =====================================================================

pub extern "C" fn push_clip(target: *const HostTarget, rect: *const f32) {
    let _ = CURRENT.with(|c| {
        let mut cell = c.borrow_mut();
        let ctx = cell.as_mut()?;
        if target.is_null() || rect.is_null() {
            return Some(());
        }
        let clip_rect = unsafe { read_rect(rect) };
        unsafe { ctx.target.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_ALIASED) };
        Some(())
    });
}

pub extern "C" fn pop_clip(target: *const HostTarget) {
    let _ = CURRENT.with(|c| {
        let mut cell = c.borrow_mut();
        let ctx = cell.as_mut()?;
        if target.is_null() {
            return Some(());
        }
        unsafe { ctx.target.PopAxisAlignedClip() };
        Some(())
    });
}

// =====================================================================
//  request_redraw：插件主动请求重绘（通过 PostMessage 通知窗口）
// =====================================================================

pub extern "C" fn request_redraw(plugin_id: *const std::ffi::c_char) {
    // 读取 plugin_id 仅用于日志，实际通知是对整个窗口
    let _id = if plugin_id.is_null() {
        String::from("(null)")
    } else {
        unsafe { std::ffi::CStr::from_ptr(plugin_id) }.to_string_lossy().into_owned()
    };
    // PostMessage 通知 monitor 窗口重绘
    use std::sync::atomic::Ordering;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    let hwnd_raw = crate::monitor::MONITOR_HWND.load(Ordering::Relaxed);
    if hwnd_raw != 0 {
        let _ = unsafe { PostMessageW(HWND(hwnd_raw), crate::monitor::wm::WM_V3_REQUEST_REDRAW, WPARAM(0), LPARAM(0)) };
    }
}

/// 请求布局重建（tile 可见性变化：出现/消失）。
/// 触发完整 fetch + layout + reposition。
pub extern "C" fn request_layout_change(plugin_id: *const std::ffi::c_char) {
    let _id = if plugin_id.is_null() {
        String::from("(null)")
    } else {
        unsafe { std::ffi::CStr::from_ptr(plugin_id) }.to_string_lossy().into_owned()
    };
    use std::sync::atomic::Ordering;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    let hwnd_raw = crate::monitor::MONITOR_HWND.load(Ordering::Relaxed);
    if hwnd_raw != 0 {
        let _ = unsafe { PostMessageW(HWND(hwnd_raw), crate::monitor::wm::WM_V3_LAYOUT_CHANGED, WPARAM(0), LPARAM(0)) };
    }
}

// =====================================================================
//  create_bitmap / destroy_bitmap：插件用 BGRA 像素数据创建 D2D 位图
//  ---------------------------------------------------------------------
//  返回不透明句柄（ID2D1Bitmap 的裸指针），插件用完必须调 destroy_bitmap。
//  必须在 plugin_render 期间调用（thread-local 有 RenderContext）。
// =====================================================================

pub extern "C" fn create_bitmap(data: *const u8, width: u32, height: u32) -> *const c_void {
    CURRENT.with(|c| {
        let mut cell = c.borrow_mut();
        let ctx = cell.as_mut();
        if ctx.is_none() || data.is_null() || width == 0 || height == 0 {
            return std::ptr::null();
        }
        let ctx = ctx.unwrap();
        let size = D2D_SIZE_U { width, height };
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                // alpha=0xFF（不透明），用 IGNORE 避免预乘 alpha 的渲染问题
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let stride = width * 4;
        let bitmap = unsafe {
            ctx.target
                .CreateBitmap(size, Some(data as *const std::ffi::c_void), stride, &props)
                .ok()
        };
        match bitmap {
            Some(bmp) => {
                // 将 COM 对象转为裸指针返回。插件用 destroy_bitmap 释放。
                let raw: *mut ID2D1Bitmap = Box::into_raw(Box::new(bmp));
                raw as *const c_void
            }
            None => std::ptr::null(),
        }
    })
}

pub extern "C" fn destroy_bitmap(bitmap: *const c_void) {
    if bitmap.is_null() {
        return;
    }
    // 从裸指针恢复 Box 并 drop（触发 COM Release）
    unsafe {
        let _ = Box::from_raw(bitmap as *mut ID2D1Bitmap);
    }
}
