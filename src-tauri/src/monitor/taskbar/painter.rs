// =====================================================================
//  taskbar/painter.rs
//  ---------------------------------------------------------------------
//  GDI 渲染器：把 MonitorData 画到窗口上。
//
//  设计要点：
//   1) 双缓冲：先在内存 DC 上画完，再 BitBlt 到屏幕。
//   2) DPI 缩放：所有"逻辑像素"在用之前先 * dpi_scale。
//   3) 字体按 DPI 重建。
//
//  单元格尺寸（cell_width / label_width / label_gap / value_width / padding）
//  全部来自 DisplayState，与 taskbar::compute_window_width 共享同一数据源，
//  保证"算出来的窗口宽度"和"实际绘制的 grid 宽度"永远一致。
//
//  调用方：monitor::window_proc 的 WM_PAINT 中拿到 BeginPaint 的 HDC 后调 paint()。
// =====================================================================

use super::layout::{self, LayoutSlot};
use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::DisplayState;
use crate::monitor::plugin_manager::plugin::SafeMetricValue;

/// 背景色 / 透明色键
const BG_COLOR: u32 = 0x00000000;

// =====================================================================
//  GdiRenderer
// =====================================================================
pub struct GdiRenderer {
    pub display: DisplayState,

    /// 当前字体
    font: Option<HFONT>,
    /// 上次构建字体时的 (dpi, font_size, font_family)，任一变化都重建。
    /// 旧版只追踪 dpi，导致前端改 font_size / font_family 后不生效。
    font_sig: Option<(u32, u32, String)>,

    /// 双缓冲
    back_buf: Option<HBITMAP>,
    buf_w: i32,
    buf_h: i32,
}

impl GdiRenderer {
    pub fn new(display: DisplayState) -> Self {
        Self { display, font: None, font_sig: None, back_buf: None, buf_w: 0, buf_h: 0 }
    }

    // ---- 字体管理 ----
    /// 字体签名 = (dpi, font_size, font_family)。任一变化都重建字体。
    /// 修复：旧版只追踪 dpi，前端改字号/字体族后不生效。
    fn ensure_font(&mut self, dpi: u32) -> HFONT {
        let sig = (dpi, self.display.font_size, self.display.font_family.clone());
        if let Some(f) = self.font {
            if self.font_sig.as_ref() == Some(&sig) {
                return f;
            }
            unsafe {
                let _ = DeleteObject(f);
            }
        }
        unsafe {
            let scale = dpi as f64 / 96.0;
            let font_size = -(self.display.font_size as f64 * scale) as i32;
            // 把 String 转 UTF-16 + NUL，构造 PCWSTR
            let family_wide: Vec<u16> = self
                .display
                .font_family
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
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
                PCWSTR(family_wide.as_ptr()),
            );
            self.font = Some(HFONT(h.0));
            self.font_sig = Some(sig);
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
    pub fn paint(&mut self, hwnd: HWND, hdc: HDC, slots: &Vec<LayoutSlot>) {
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
            }

            let back_buf = self.back_buf.unwrap();
            let old_bmp = SelectObject(mem_dc, back_buf);

            // 填背景（透明色键）
            let bg = CreateSolidBrush(COLORREF(BG_COLOR));
            let full_rect = RECT { left: 0, top: 0, right: w, bottom: h };
            let _ = FillRect(mem_dc, &full_rect, bg);
            let _ = DeleteObject(bg);

            // 绘制
            self.draw_stats(mem_dc, slots, dpi, dpi_scale);

            let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);

            let _ = SelectObject(mem_dc, old_bmp);
            let _ = DeleteDC(mem_dc);
        }
    }

    // ===================================================================
    //  draw_stats
    //  -------------------------------------------------------------------
    //  所有尺寸从 self.display 读取（与 taskbar::compute_window_width 同源），
    //  保证窗口宽度与 grid 宽度一致。
    // ===================================================================
    fn draw_stats(&mut self, hdc: HDC, slots: &[LayoutSlot], dpi: u32, dpi_scale: f64) {
        if slots.is_empty() {
            return;
        }

        unsafe {
            let font = self.ensure_font(dpi);
            let old_font = SelectObject(hdc, font);

            let padding = (self.display.padding as f64 * dpi_scale) as i32;
            // grid 可用区域：去掉左右两个 padding
            let area_w = self.buf_w - 2 * padding;
            let area_h = self.buf_h;

            let cell_w = (self.display.cell_width as f64 * dpi_scale) as i32;
            let gap_x = (self.display.cell_gap_x as f64 * dpi_scale) as i32;
            let gap_y = (self.display.cell_gap_y as f64 * dpi_scale) as i32;
            let label_w = (self.display.label_width as f64 * dpi_scale) as i32;
            let label_gap = (self.display.label_gap as f64 * dpi_scale) as i32;

            // rows=2 固定：两行 + 一个 gap 必须塞进 area_h，否则按比例缩
            // 下限：font_size + 2，保证文字至少能放下
            let font_h = (self.display.font_size as f64 * dpi_scale) as i32;
            let max_cell_h = (area_h - gap_y).max(1) / 2;
            let cell_h = ((self.display.cell_height as f64 * dpi_scale) as i32)
                .min(max_cell_h)
                .max(font_h + 2);

            let layout_result = layout::build_metrics_grid(
                slots, area_w, area_h, cell_w, cell_h, gap_x, gap_y, label_gap,
            );

            // 遍历 slot + 列坐标，绘制每个 cell
            for (slot, col_rects) in slots.iter().zip(layout_result.columns.iter()) {
                let top = match slot {
                    LayoutSlot::Single(v) => v,
                    LayoutSlot::Double(t, _) => t,
                };
                // top cell
                self.draw_metric(
                    hdc,
                    padding + col_rects.top.x,
                    col_rects.top.y,
                    cell_w,
                    dpi_scale,
                    cell_h,
                    top,
                    label_w,
                    label_gap,
                );
                // bottom cell（仅 Double）
                if let (LayoutSlot::Double(_, bottom), Some(bot_rect)) = (slot, &col_rects.bottom) {
                    self.draw_metric(
                        hdc,
                        padding + bot_rect.x,
                        bot_rect.y,
                        cell_w,
                        dpi_scale,
                        cell_h,
                        bottom,
                        label_w,
                        label_gap,
                    );
                }
            }

            let _ = SelectObject(hdc, old_font);
        }
    }

    /// 绘制单个 metric 单元格。
    ///
    /// ★ 裁剪：用 SaveDC/RestoreDC + IntersectClipRect 把绘制限制在 cell 矩形内，
    ///   文本超出 cell_w 的部分被隐藏，不影响相邻 cell。
    ///
    /// v1 模式：单元格内部固定三段布局（x 为 cell 左上角）：
    ///   [label][label_gap][value+unit]
    ///    x      x+label_w  x+label_w+label_gap
    /// label 左对齐从 x 开始；value+unit 从 x+label_w+label_gap 开始。
    ///
    /// v2 模式：cell_text 整文本（支持 emoji），从 cell 左侧 x 开始直接绘制，
    /// 颜色按 level 决定。不再分段，插件对整段文本负责。
    fn draw_metric(
        &self,
        hdc: HDC,
        x: i32,
        y: i32,
        cell_w: i32,
        dpi_scale: f64,
        cell_h: i32,
        metric: &SafeMetricValue,
        label_w: i32,
        label_gap: i32,
    ) {
        unsafe {
            let _ = SetBkMode(hdc, TRANSPARENT);
            let font_h = (self.display.font_size as f64 * dpi_scale) as i32;
            let text_y = y + (cell_h - font_h).max(0) / 2;

            // 裁剪到 cell 矩形，文本超出部分被隐藏
            let saved = SaveDC(hdc);
            let _ = IntersectClipRect(hdc, x, y, x + cell_w, y + cell_h);

            // v2 路径：cell_text 整文本（支持 emoji），颜色按 level 决定
            if let Some(text) = &metric.cell_text {
                let color = if metric.level > self.display.danger_level {
                    COLORREF(self.display.danger_colorref())
                } else if metric.level > self.display.warn_level {
                    COLORREF(self.display.warn_colorref())
                } else {
                    COLORREF(self.display.text_colorref())
                };
                let _ = SetTextColor(hdc, color);
                let wide: Vec<u16> = text.encode_utf16().collect();
                // 对齐：align_left=false（默认）时右对齐，=true 时左对齐
                let text_x = if metric.align_left {
                    x
                } else {
                    // 右对齐：测量文本宽度后靠右
                    let mut size = SIZE { cx: 0, cy: 0 };
                    let _ = GetTextExtentPoint32W(hdc, &wide, &mut size);
                    (x + cell_w - size.cx).max(x)
                };
                let _ = TextOutW(hdc, text_x, text_y, &wide);
                let _ = RestoreDC(hdc, saved);
                return;
            }

            // v1 路径：label + value + unit 三段式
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

            let _ = RestoreDC(hdc, saved);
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
