// =====================================================================
//  sprite/sheet.rs
//  ---------------------------------------------------------------------
//  SpriteSheet：从 PNG 加载精灵图，转为 GDI HBITMAP，提供帧切分。
//
//  像素转换：RGBA → BGRA（Windows DIB 格式）。
//  透明像素（alpha<128）→ 黑色（配合 WS_EX_LAYERED 色键变透明）。
// =====================================================================

use std::io::Cursor;

use windows::Win32::Graphics::Gdi::*;

/// 一帧的屏幕坐标 rect（像素）。
pub struct FrameRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 精灵图对象：持有一张完整的 HBITMAP + 帧参数。
pub struct SpriteSheet {
    /// GDI 位图句柄。
    bitmap: HBITMAP,
    /// 单帧宽度（像素）
    pub frame_w: i32,
    /// 单帧高度（像素）
    pub frame_h: i32,
    /// 列数
    pub cols: i32,
    /// 行数
    pub rows: i32,
    /// 总宽度
    pub total_w: i32,
    /// 总高度
    pub total_h: i32,
}

impl SpriteSheet {
    /// 从 PNG 字节数组解码并创建 GDI HBITMAP。
    ///
    /// `ref_hdc`：参考设备上下文（用于 CreateCompatibleBitmap）。
    /// `frame_w` / `frame_h`：单帧尺寸。
    pub fn load(png_bytes: &[u8], ref_hdc: HDC, frame_w: i32, frame_h: i32) -> Result<Self, Box<dyn std::error::Error>> {
        let decoder = png::Decoder::new(Cursor::new(png_bytes));
        let mut reader = decoder.read_info()?;
        let (total_w, total_h) = (reader.info().width as i32, reader.info().height as i32);

        let cols = total_w / frame_w;
        let rows = total_h / frame_h;

        // 解码为 RGBA u8
        let mut rgba = vec![0u8; reader.output_buffer_size()];
        reader.next_frame(&mut rgba)?;

        // RGBA → BGRA（Windows DIB 格式），alpha<128 → 黑色（色键透明）
        let mut bgra = vec![0u8; (total_w * total_h * 4) as usize];
        for y in 0..total_h as usize {
            for x in 0..total_w as usize {
                let src = (y * total_w as usize + x) * 4;
                let dst = src;
                let (r, g, b, a) = (rgba[src], rgba[src + 1], rgba[src + 2], rgba[src + 3]);
                if a < 128 {
                    bgra[dst] = 0;
                    bgra[dst + 1] = 0;
                    bgra[dst + 2] = 0;
                    bgra[dst + 3] = 0;
                } else {
                    bgra[dst] = b;
                    bgra[dst + 1] = g;
                    bgra[dst + 2] = r;
                    bgra[dst + 3] = 0;
                }
            }
        }

        // 创建 DIB section
        unsafe {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: total_w,
                    biHeight: -total_h, // 负值 = top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0 as u32,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD::default(); 1],
            };

            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(ref_hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;

            // 复制像素数据
            std::ptr::copy_nonoverlapping(bgra.as_ptr() as *const _, bits, bgra.len());

            Ok(SpriteSheet { bitmap, frame_w, frame_h, cols, rows, total_w, total_h })
        }
    }

    /// 获取 GDI 位图句柄。
    pub fn bitmap(&self) -> HBITMAP {
        self.bitmap
    }

    /// 返回第 frame_index 帧在精灵图中的源矩形（像素坐标）。
    pub fn frame_source_rect(&self, frame_index: usize) -> FrameRect {
        let fi = frame_index as i32 % (self.cols * self.rows);
        let col = fi % self.cols;
        let row = fi / self.cols;
        FrameRect { x: col * self.frame_w, y: row * self.frame_h, w: self.frame_w, h: self.frame_h }
    }

    /// 总帧数。
    pub fn frame_count(&self) -> usize {
        (self.cols * self.rows) as usize
    }
}

impl Drop for SpriteSheet {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.bitmap);
        }
    }
}
