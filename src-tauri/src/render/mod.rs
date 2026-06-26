// =====================================================================
//  render.rs
//  ---------------------------------------------------------------------
//  GDI 渲染器：把 MonitorData + 角色画到窗口上。
//
//  设计要点：
//   1) 角色通过 SpriteSheet + 帧索引工作，Blit 代替逐像素绘制。
//   2) 双缓冲：先在内存 DC 上画完，再 BitBlt 到屏幕。
//   3) DPI 缩放：所有"逻辑像素"在用之前先 * dpi_scale。
//   4) 字体按 DPI 重建。
//
//  调用方：main.rs 的 WM_PAINT 中拿到 BeginPaint 的 HDC 后调 paint()。
// =====================================================================

mod layout;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::monitor::MetricItem;
use crate::sprite::character::Character;
use crate::user_config::DisplayConfig;


// ---- 架构级常量 ----------------------------------------------------

/// 背景色 / 透明色键
const BG_COLOR: u32 = 0x00000000;
/// 左侧角色区域宽度（逻辑像素）
const SPRITE_AREA_W: i32 = 36;
/// 文字区域起始 x
const STATS_X: i32 = SPRITE_AREA_W + 2;

// =====================================================================
//  GdiRenderer
// =====================================================================
pub struct GdiRenderer {
    display: DisplayConfig,

    /// 当前字体
    font: Option<HFONT>,
    font_dpi: u32,

    /// 角色对象（trait object，包含 SpriteSheet）
    pub character: Box<dyn Character>,

    /// 双缓冲
    back_buf: Option<HBITMAP>,
    buf_w: i32,
    buf_h: i32,

    /// 精灵图用到的临时 DC（选中 sheet HBITMAP 后用于 StretchBlt）
    sheet_dc: Option<HDC>,
}

impl GdiRenderer {
    pub fn new(display: DisplayConfig, character: Box<dyn Character>) -> Self {
        Self { display, font: None, font_dpi: 0, character, back_buf: None, buf_w: 0, buf_h: 0, sheet_dc: None }
    }

    // ---- 字体管理 ----
    fn ensure_font(&mut self, dpi: u32) -> HFONT {
        if let Some(f) = self.font {
            if self.font_dpi == dpi {
                return f;
            }
            unsafe {
                let _ = DeleteObject(f);
            }
        }
        unsafe {
            let scale = dpi as f64 / 96.0;
            let font_size = -(self.display.font_size as f64 * scale) as i32;
            let h = CreateFontW(font_size, 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, 1u32, 0u32, 0u32, 0u32, 0u32, windows::core::w!("Microsoft YaHei"));
            self.font = Some(HFONT(h.0));
            self.font_dpi = dpi;
            HFONT(h.0)
        }
    }

    // ---- 双缓冲 ----
    fn ensure_backbuf(&mut self, hdc: HDC, w: i32, h: i32) {
        if self.buf_w == w && self.buf_h == h && self.back_buf.is_some() {
            return;
        }
        unsafe {
            if let Some(bmp) = self.back_buf.take() {
                let _ = DeleteObject(bmp);
            }
            let bmp = CreateCompatibleBitmap(hdc, w, h);
            self.back_buf = Some(bmp);
            self.buf_w = w;
            self.buf_h = h;
        }
    }

    /// 获取选取了 sheet bitmap 的临时 DC。
    /// 每次调用都重新 SelectObject（因为可能在 DC 被释放后 bitmap 变了）。
    fn sheet_dc_with_bitmap(&mut self, hdc: HDC) -> HDC {
        unsafe {
            if self.sheet_dc.is_none() {
                self.sheet_dc = Some(CreateCompatibleDC(hdc));
            }
            let dc = self.sheet_dc.unwrap();
            let _ = SelectObject(dc, self.character.sheet_bitmap());
            dc
        }
    }

    // ===================================================================
    //  paint：主入口
    // ===================================================================
    pub fn paint(&mut self, hwnd: HWND, hdc: HDC, items: &[MetricItem]) {
        unsafe {
            let dpi = GetDpiForWindow(hwnd);
            let dpi_scale = dpi as f64 / 96.0;

            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if w <= 0 || h <= 0 {
                return;
            }

            self.ensure_backbuf(hdc, w, h);

            let mem_dc = CreateCompatibleDC(hdc);
            let back_buf = self.back_buf.unwrap();
            let old_bmp = SelectObject(mem_dc, back_buf);

            // 填背景（透明色键）
            let bg = CreateSolidBrush(COLORREF(BG_COLOR));
            let full_rect = RECT { left: 0, top: 0, right: w, bottom: h };
            let _ = FillRect(mem_dc, &full_rect, bg);
            let _ = DeleteObject(bg);

            // 更新角色状态
            self.character.tick(items);

            // 绘制
            self.draw_sprite(mem_dc, dpi_scale, w, h);
            self.draw_stats(mem_dc, items, dpi, dpi_scale);

            let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);

            let _ = SelectObject(mem_dc, old_bmp);
            let _ = DeleteDC(mem_dc);
        }
    }

    // ===================================================================
    //  draw_sprite — Blit 方式
    // ===================================================================
    fn draw_sprite(&mut self, target_hdc: HDC, dpi_scale: f64, _buf_w: i32, buf_h: i32) {
        unsafe {
            let src_frame = self.character.frame_source_rect();
            let nat_w = src_frame.w;
            let nat_h = src_frame.h;

            let scaled_w = (nat_w as f64 * dpi_scale) as i32;
            let scaled_h = (nat_h as f64 * dpi_scale) as i32;
            let area_w = (SPRITE_AREA_W as f64 * dpi_scale) as i32;
            let px = ((area_w - scaled_w) / 2).max(0);
            let py = (buf_h - scaled_h) / 2;

            // 填充角色区域背景（色键）
            let area_rect = RECT { left: 0, top: 0, right: area_w, bottom: buf_h };
            let area_bg = CreateSolidBrush(COLORREF(BG_COLOR));
            let _ = FillRect(target_hdc, &area_rect, area_bg);
            let _ = DeleteObject(area_bg);

            if scaled_w <= 0 || scaled_h <= 0 {
                return;
            }

            // 从精灵图 Blit 当前帧到目标 DC
            let sheet_dc = self.sheet_dc_with_bitmap(target_hdc);
            SetStretchBltMode(target_hdc, COLORONCOLOR);
            let _ = StretchBlt(target_hdc, px, py, scaled_w, scaled_h, sheet_dc, src_frame.x, src_frame.y, nat_w, nat_h, SRCCOPY);
        }
    }

    // ===================================================================
    //  draw_stats
    // ===================================================================
    fn draw_stats(&mut self, hdc: HDC, metrics: &[MetricItem], dpi: u32, dpi_scale: f64) {
        if metrics.is_empty() {
            return;
        }

        unsafe {
            let font = self.ensure_font(dpi);
            let old_font = SelectObject(hdc, font);

            let stats_x = (STATS_X as f64 * dpi_scale) as i32;
            let area_w = self.buf_w - stats_x;
            let area_h = self.buf_h;

            let cell_w = (self.display.cell_width as f64 * dpi_scale) as i32;
            let cell_h = (self.display.cell_height as f64 * dpi_scale) as i32;
            let gap_x = (self.display.cell_gap_x as f64 * dpi_scale) as i32;
            let gap_y = (self.display.cell_gap_y as f64 * dpi_scale) as i32;
            let label_gap = (self.display.cell_label_gap as f64 * dpi_scale) as i32;

            let layout = layout::build_metrics_grid(metrics, 2, area_w, area_h, cell_w, cell_h, gap_x, gap_y, label_gap);

            for (metric, cell) in metrics.iter().zip(layout.cells.iter()) {
                self.draw_metric(hdc, stats_x + cell.x, cell.y, cell_h, metric, label_gap);
            }

            let _ = SelectObject(hdc, old_font);
        }
    }

    fn draw_metric(&self, hdc: HDC, x: i32, y: i32, cell_h: i32, metric: &MetricItem, label_gap: i32) {
        unsafe {
            let _ = SetBkMode(hdc, TRANSPARENT);
            let text_y = y + (cell_h - self.display.font_size).max(0) / 2;

            // label
            let _ = SetTextColor(hdc, COLORREF(self.display.label_colorref()));
            if !metric.label.is_empty() {
                let label_wide: Vec<u16> = metric.label.encode_utf16().chain(std::iter::once(0)).collect();
                let _ = TextOutW(hdc, x, text_y, &label_wide[..label_wide.len() - 1]);
            }

            // value
            let val_color = if metric.usage > self.display.usage_danger {
                COLORREF(self.display.danger_colorref())
            } else if metric.usage > self.display.usage_warn {
                COLORREF(self.display.warn_colorref())
            } else {
                COLORREF(self.display.text_colorref())
            };
            let _ = SetTextColor(hdc, val_color);

            let val_str = if metric.unit.is_empty() { metric.value.clone() } else { format!("{} {}", metric.value, metric.unit) };
            let val_wide: Vec<u16> = val_str.encode_utf16().chain(std::iter::once(0)).collect();
            let _ = TextOutW(hdc, x + label_gap, text_y, &val_wide[..val_wide.len() - 1]);
        }
    }
}

impl Drop for GdiRenderer {
    fn drop(&mut self) {
        unsafe {
            if let Some(f) = self.font.take() {
                let _ = DeleteObject(f);
            }
            if let Some(bmp) = self.back_buf.take() {
                let _ = DeleteObject(bmp);
            }
            if let Some(dc) = self.sheet_dc.take() {
                let _ = DeleteDC(dc);
            }
        }
    }
}
