// =====================================================================
//  render.rs
//  ---------------------------------------------------------------------
//  GDI 渲染器：把 MonitorData 画到窗口上。
//
//  设计要点：
//   1) 双缓冲：先在内存 DC 上画完，再 BitBlt 到屏幕。
//   2) DPI 缩放：所有"逻辑像素"在用之前先 * dpi_scale。
//   3) 字体按 DPI 重建。
//
//  调用方：taskbar_monitor 的 WM_PAINT 中拿到 BeginPaint 的 HDC 后调 paint()。
// =====================================================================

mod layout;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::DisplayState;
use crate::monitor::plugin_manager::plugin::SafeMetricValue;

// ---- 架构级常量 ----------------------------------------------------

/// 背景色 / 透明色键
const BG_COLOR: u32 = 0x00000000;
/// 文字区域起始 x（左边距，逻辑像素）
const STATS_X: i32 = 2;

// ---- 单元格尺寸常量（逻辑像素，100% DPI）---------------------------
// 单元格内部固定三段：[label][label_gap][value+unit]，宽度全部写死。
// 实际渲染时按 DPI 缩放。窗口宽度由 taskbar 模块用同样的常量计算。
const CELL_W: i32 = 90; // 单元格总宽度 = LABEL_W + LABEL_GAP + VALUE_W
const LABEL_W: i32 = 34; // label 段宽度
const LABEL_GAP: i32 = 6; // label 与 value 之间的间距
const VALUE_W: i32 = 50; // value+unit 段宽度

// =====================================================================
//  GdiRenderer
// =====================================================================
pub struct GdiRenderer {
    display: DisplayState,

    /// 当前字体
    font: Option<HFONT>,
    font_dpi: u32,

    /// 双缓冲
    back_buf: Option<HBITMAP>,
    buf_w: i32,
    buf_h: i32,
}

impl GdiRenderer {
    pub fn new(display: DisplayState) -> Self {
        Self { display, font: None, font_dpi: 0, back_buf: None, buf_w: 0, buf_h: 0 }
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
            let h = CreateFontW(
                font_size,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                1u32,
                0u32,
                0u32,
                0u32,
                0u32,
                windows::core::w!("Microsoft YaHei"),
            );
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

    // ===================================================================
    //  paint：主入口
    // ===================================================================
    pub fn paint(&mut self, hwnd: HWND, hdc: HDC, items: &Vec<SafeMetricValue>) {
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
            if mem_dc.is_invalid() {
                return;
            } // windows-rs 的写法可能略有不同，如 mem_dc.0 == 0

            let back_buf = self.back_buf.unwrap();
            let old_bmp = SelectObject(mem_dc, back_buf);

            // 填背景（透明色键）
            let bg = CreateSolidBrush(COLORREF(BG_COLOR));
            let full_rect = RECT { left: 0, top: 0, right: w, bottom: h };
            let _ = FillRect(mem_dc, &full_rect, bg);
            let _ = DeleteObject(bg);

            // 绘制
            self.draw_stats(mem_dc, items, dpi, dpi_scale);

            let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);

            let _ = SelectObject(mem_dc, old_bmp);
            let _ = DeleteDC(mem_dc);
        }
    }

    // ===================================================================
    //  draw_stats
    // ===================================================================
    fn draw_stats(&mut self, hdc: HDC, metrics: &Vec<SafeMetricValue>, dpi: u32, dpi_scale: f64) {
        if metrics.is_empty() {
            return;
        }

        unsafe {
            let font = self.ensure_font(dpi);
            let old_font = SelectObject(hdc, font);

            let stats_x = (STATS_X as f64 * dpi_scale) as i32;
            let area_w = self.buf_w - stats_x;
            let area_h = self.buf_h;

            // 单元格宽度写死（按 DPI 缩放）
            let cell_w = (CELL_W as f64 * dpi_scale) as i32;
            let gap_x = (self.display.cell_gap_x as f64 * dpi_scale) as i32;
            let gap_y = (self.display.cell_gap_y as f64 * dpi_scale) as i32;
            let label_w = (LABEL_W as f64 * dpi_scale) as i32;
            let label_gap = (LABEL_GAP as f64 * dpi_scale) as i32;

            // rows=2 固定：两行 + 一个 gap 必须塞进 area_h，否则按比例缩
            // 下限：font_size + 2，保证文字至少能放下
            let font_h = (self.display.font_size as f64 * dpi_scale) as i32;
            let max_cell_h = (area_h - gap_y).max(1) / 2;
            let cell_h = ((self.display.cell_height as f64 * dpi_scale) as i32).min(max_cell_h).max(font_h + 2);

            let layout = layout::build_metrics_grid(metrics, 2, area_w, area_h, cell_w, cell_h, gap_x, gap_y, label_gap);

            for (metric, cell) in metrics.iter().zip(layout.cells.iter()) {
                self.draw_metric(hdc, stats_x + cell.x, cell.y, dpi_scale, cell_h, metric, label_w, label_gap);
            }

            let _ = SelectObject(hdc, old_font);
        }
    }

    /// 绘制单个 metric 单元格。
    ///
    /// 单元格内部固定三段布局（x 为 cell 左上角）：
    ///   [label][label_gap][value+unit]
    ///    x      x+label_w  x+label_w+label_gap
    ///
    /// label 左对齐从 x 开始；value+unit 从 x+label_w+label_gap 开始。
    /// 三段宽度写死（LABEL_W / LABEL_GAP / VALUE_W），不随文字实际宽度变化。
    fn draw_metric(&self, hdc: HDC, x: i32, y: i32, dpi_scale: f64, cell_h: i32, metric: &SafeMetricValue, label_w: i32, label_gap: i32) {
        unsafe {
            let _ = SetBkMode(hdc, TRANSPARENT);
            let font_h = (self.display.font_size as f64 * dpi_scale) as i32;
            let text_y = y + (cell_h - font_h).max(0) / 2;

            // label：从 cell 左侧 x 开始
            let _ = SetTextColor(hdc, COLORREF(self.display.label_colorref()));
            if !metric.label.is_empty() {
                let label_wide: Vec<u16> = metric.label.encode_utf16().collect();
                let _ = TextOutW(hdc, x, text_y, &label_wide);
            }

            // value+unit：从 x + label_w + label_gap 开始（label 段之后留 gap）
            let val_color = if metric.level > self.display.danger_level {
                COLORREF(self.display.danger_colorref())
            } else if metric.level > self.display.warn_level {
                COLORREF(self.display.warn_colorref())
            } else {
                COLORREF(self.display.text_colorref())
            };
            let _ = SetTextColor(hdc, val_color);

            let val_str = format!("{:.*} {}", metric.decimals as usize, metric.value, metric.unit);
            let val_wide: Vec<u16> = val_str.encode_utf16().chain(std::iter::once(0)).collect();
            let _ = TextOutW(hdc, x + label_w + label_gap, text_y, &val_wide[..val_wide.len() - 1]);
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
        }
    }
}
