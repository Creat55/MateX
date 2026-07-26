// =====================================================================
//  clipboard_plugin/src/clipboard_io.rs
//  ---------------------------------------------------------------------
//  剪贴板读写模块：从 lib.rs 拆分，集中管理所有 Win32 剪贴板 I/O。
//
//  功能：
//    - 主动枚举所有可用格式（EnumClipboardFormats），按优先级取最佳
//    - 读取：CF_UNICODETEXT / CF_HDROP / CF_DIB / CF_DIBV5 / HTML / RTF
//    - 写回：支持多格式同时写入（如 Text + HTML + RTF）
//    - 构造：DROPFILES（HDROP）/ BITMAPINFOHEADER（DIB）
// =====================================================================

use crate::ClipContent;

// Win32 标准剪贴板格式
pub const CF_UNICODETEXT: u32 = 13;
pub const CF_HDROP: u32 = 15;
pub const CF_DIB: u32 = 8;
pub const CF_DIBV5: u32 = 17;

/// 读取系统剪贴板的最佳内容。
///
/// 不依赖宿主传入的单一 format，而是主动打开剪贴板枚举所有可用格式，
/// 按优先级选取：文本（含 HTML/RTF）> 文件 > 图片。
///
/// 为什么文本优先于图片？
///   Excel / Word / 浏览器等富文本应用复制时，会同时放入「文本 + HTML/RTF + DIB 截图」，
///   其中 DIB 只是内容的视觉快照（供不支持富文本的目标使用），真正承载信息的是文本。
///   若优先读 DIB，Excel 单元格会被误识别为图片。
///   纯截屏工具（Win+Shift+S）只放 DIB 不放文本，仍能正确识别为图片。
pub fn read_clipboard_best() -> Option<ClipContent> {
    #[cfg(windows)]
    {
        use windows::Win32::System::DataExchange::{CloseClipboard, EnumClipboardFormats, OpenClipboard};

        unsafe {
            if OpenClipboard(None).is_err() {
                return None;
            }

            // 第一遍：枚举所有格式，判断有哪些可用
            let mut has_dib = false;
            let mut has_dibv5 = false;
            let mut has_hdrop = false;
            let mut has_text = false;
            let mut html_format_id: Option<u32> = None;
            let mut rtf_format_id: Option<u32> = None;

            // 预注册 HTML / RTF 格式 ID（用于匹配枚举结果）
            let html_id = register_format("HTML Format");
            let rtf_id = register_format("Rich Text Format");

            let mut fmt = EnumClipboardFormats(0);
            while fmt != 0 {
                match fmt {
                    CF_DIB => has_dib = true,
                    CF_DIBV5 => has_dibv5 = true,
                    CF_HDROP => has_hdrop = true,
                    CF_UNICODETEXT => has_text = true,
                    _ => {
                        if Some(fmt) == html_id {
                            html_format_id = html_id;
                        }
                        if Some(fmt) == rtf_id {
                            rtf_format_id = rtf_id;
                        }
                    }
                }
                fmt = EnumClipboardFormats(fmt);
            }

            // 按优先级读取（文本 > 文件 > 图片）
            let result = if has_text {
                let html = html_format_id.and_then(|id| read_registered_format(id));
                let rtf = rtf_format_id.and_then(|id| read_registered_format(id));
                read_text(html, rtf)
            } else if has_hdrop {
                read_files()
            } else if has_dibv5 {
                read_dib(CF_DIBV5)
            } else if has_dib {
                read_dib(CF_DIB)
            } else {
                None
            };

            let _ = CloseClipboard();
            result
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 写入内容到系统剪贴板（用于遍历模式选中后写回）。
/// 对于文本，同时写入纯文本和 HTML/RTF（如果有的话），让目标应用选择最佳格式。
pub fn write_clipboard(entry: &crate::ClipEntry) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
        use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

        unsafe {
            if OpenClipboard(None).is_err() {
                return;
            }
            let _ = EmptyClipboard();
            match &entry.content {
                ClipContent::Text { plain, html, rtf } => {
                    // 纯文本
                    let wide: Vec<u16> = plain.encode_utf16().chain(std::iter::once(0)).collect();
                    let bytes = wide.len() * 2;
                    if let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
                        let p = GlobalLock(hg);
                        if !p.is_null() {
                            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, p as *mut u8, bytes);
                            let _ = GlobalUnlock(hg);
                        }
                        let _ = SetClipboardData(CF_UNICODETEXT, HANDLE(hg.0 as isize));
                    }
                    // HTML（如果有）
                    if let Some(html_str) = html {
                        if let Some(fmt_id) = register_format("HTML Format") {
                            write_registered_format(fmt_id, html_str.as_bytes());
                        }
                    }
                    // RTF（如果有）
                    if let Some(rtf_str) = rtf {
                        if let Some(fmt_id) = register_format("Rich Text Format") {
                            write_registered_format(fmt_id, rtf_str.as_bytes());
                        }
                    }
                }
                ClipContent::Files(paths) => {
                    if let Some(data) = build_hdrop(paths) {
                        if let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, data.len()) {
                            let p = GlobalLock(hg);
                            if !p.is_null() {
                                std::ptr::copy_nonoverlapping(data.as_ptr(), p as *mut u8, data.len());
                                let _ = GlobalUnlock(hg);
                            }
                            let _ = SetClipboardData(CF_HDROP, HANDLE(hg.0 as isize));
                        }
                    }
                }
                ClipContent::Image { width, height, bgra } => {
                    if let Some(dib_data) = build_dib(*width, *height, bgra) {
                        if let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, dib_data.len()) {
                            let p = GlobalLock(hg);
                            if !p.is_null() {
                                std::ptr::copy_nonoverlapping(dib_data.as_ptr(), p as *mut u8, dib_data.len());
                                let _ = GlobalUnlock(hg);
                            }
                            let _ = SetClipboardData(CF_DIB, HANDLE(hg.0 as isize));
                        }
                    }
                }
            }
            let _ = CloseClipboard();
        }
    }
}

// =====================================================================
//  内部读取函数
// =====================================================================

/// 注册自定义剪贴板格式，返回格式 ID。
#[cfg(windows)]
fn register_format(name: &str) -> Option<u32> {
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::core::PCWSTR;

    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let id = unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) };
    if id == 0 {
        None
    } else {
        Some(id)
    }
}

/// 读取注册的自定义格式（HTML/RTF），返回 UTF-8 字符串。
#[cfg(windows)]
fn read_registered_format(format_id: u32) -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    unsafe {
        let h = GetClipboardData(format_id).ok()?;
        let hg = HGLOBAL(h.0 as *mut std::ffi::c_void);
        let p = GlobalLock(hg);
        if p.is_null() {
            return None;
        }
        // 大部分注册格式是 ASCII/UTF-8（HTML、RTF）
        let mut len = 0usize;
        let base = p as *const u8;
        while *base.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(base, len);
        let s = String::from_utf8_lossy(slice).into_owned();
        let _ = GlobalUnlock(hg);
        Some(s)
    }
}

/// 写入注册的自定义格式（字节数据）。
#[cfg(windows)]
fn write_registered_format(format_id: u32, data: &[u8]) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::SetClipboardData;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    unsafe {
        let data_with_null: Vec<u8> = data.iter().chain(std::iter::once(&0u8)).copied().collect();
        if let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, data_with_null.len()) {
            let p = GlobalLock(hg);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(data_with_null.as_ptr(), p as *mut u8, data_with_null.len());
                let _ = GlobalUnlock(hg);
            }
            let _ = SetClipboardData(format_id, HANDLE(hg.0 as isize));
        }
    }
}

/// 读取 CF_UNICODETEXT，可选附带 HTML / RTF。
#[cfg(windows)]
fn read_text(html: Option<String>, rtf: Option<String>) -> Option<ClipContent> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    unsafe {
        let h = GetClipboardData(CF_UNICODETEXT).ok()?;
        let hg = HGLOBAL(h.0 as *mut std::ffi::c_void);
        let p = GlobalLock(hg);
        if p.is_null() {
            return None;
        }
        let mut len = 0usize;
        let base = p as *const u16;
        while *base.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(base, len);
        let plain = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(hg);
        Some(ClipContent::Text { plain, html, rtf })
    }
}

/// 读取 CF_HDROP 文件列表。
#[cfg(windows)]
fn read_files() -> Option<ClipContent> {
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    unsafe {
        let h = GetClipboardData(CF_HDROP).ok()?;
        let hdrop = HDROP(h.0);
        let count = DragQueryFileW(hdrop, 0xFFFFFFFF, None);
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None);
            let mut buf = vec![0u16; (len + 1) as usize];
            DragQueryFileW(hdrop, i, Some(buf.as_mut_slice()));
            paths.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        Some(ClipContent::Files(paths))
    }
}

/// 读取 CF_DIB 或 CF_DIBV5，解析为 BGRA 像素 + 宽高。
/// `format` 决定从剪贴板获取哪种 DIB 格式。
#[cfg(windows)]
fn read_dib(format: u32) -> Option<ClipContent> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::Graphics::Gdi::BITMAPINFOHEADER;
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    unsafe {
        let h = GetClipboardData(format).ok()?;
        let hg = HGLOBAL(h.0 as *mut std::ffi::c_void);
        let p = GlobalLock(hg);
        if p.is_null() {
            return None;
        }
        let total_size = GlobalSize(hg) as usize;
        if total_size < std::mem::size_of::<BITMAPINFOHEADER>() {
            let _ = GlobalUnlock(hg);
            return None;
        }

        let header = &*(p as *const BITMAPINFOHEADER);
        let header_size = header.biSize as usize;
        // header_size: 40（V1）~ 124（V5），V5 的额外字段不影响像素解析
        if header_size < 40 || header_size > 124 {
            let _ = GlobalUnlock(hg);
            return None;
        }

        let width = header.biWidth as u32;
        let height_raw = header.biHeight;
        let height = height_raw.unsigned_abs() as u32;
        let bit_count = header.biBitCount;

        if bit_count != 24 && bit_count != 32 {
            let _ = GlobalUnlock(hg);
            return None;
        }
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            let _ = GlobalUnlock(hg);
            return None;
        }

        let bytes_per_pixel = (bit_count / 8) as usize;
        let row_stride = ((width as usize * bytes_per_pixel + 3) & !3) as usize;
        let pixel_data_size = row_stride * height as usize;
        let pixel_offset = header_size;

        if pixel_offset + pixel_data_size > total_size {
            let _ = GlobalUnlock(hg);
            return None;
        }

        let data_start = (p as *const u8).add(pixel_offset);
        let bottom_up = height_raw >= 0;

        let mut bgra = vec![0u8; (width * height * 4) as usize];
        for y in 0..height as usize {
            let src_y = if bottom_up { height as usize - 1 - y } else { y };
            let src_row = data_start.add(src_y * row_stride);
            let dst_row = bgra.as_mut_ptr().add(y * width as usize * 4);
            for x in 0..width as usize {
                match bit_count {
                    32 => {
                        std::ptr::copy_nonoverlapping(src_row.add(x * 4), dst_row.add(x * 4), 4);
                    }
                    24 => {
                        let src = src_row.add(x * 3);
                        let dst = dst_row.add(x * 4);
                        *dst = *src;
                        *dst.add(1) = *src.add(1);
                        *dst.add(2) = *src.add(2);
                        *dst.add(3) = 0xFF;
                    }
                    _ => unreachable!(),
                }
            }
        }
        let _ = GlobalUnlock(hg);
        Some(ClipContent::Image { width, height, bgra })
    }
}

// =====================================================================
//  数据构造
// =====================================================================

/// 构造 CF_HDROP 格式的文件列表数据。
#[cfg(windows)]
fn build_hdrop(paths: &[String]) -> Option<Vec<u8>> {
    use windows::Win32::UI::Shell::DROPFILES;
    use windows::Win32::Foundation::{POINT, FALSE, TRUE};

    let header_size = std::mem::size_of::<DROPFILES>();
    let mut wide: Vec<u16> = Vec::new();
    for p in paths {
        wide.extend(p.encode_utf16());
        wide.push(0);
    }
    wide.push(0);

    let total = header_size + wide.len() * 2;
    let mut data = Vec::with_capacity(total);
    let df = DROPFILES {
        pFiles: header_size as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: FALSE,
        fWide: TRUE,
    };
    let df_bytes = unsafe { std::slice::from_raw_parts(&df as *const _ as *const u8, header_size) };
    data.extend_from_slice(df_bytes);
    let path_bytes = unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
    data.extend_from_slice(path_bytes);
    Some(data)
}

/// 构造 CF_DIB 格式数据（BITMAPINFOHEADER + 32-bit BGRA 像素）。
#[cfg(windows)]
fn build_dib(width: u32, height: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};

    let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let row_stride = (width as usize * 4) as usize;
    let pixel_size = row_stride * height as usize;
    let total = header_size + pixel_size;

    let mut data = Vec::with_capacity(total);

    let header = BITMAPINFOHEADER {
        biSize: header_size as u32,
        biWidth: width as i32,
        biHeight: height as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: pixel_size as u32,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    let header_bytes = unsafe { std::slice::from_raw_parts(&header as *const _ as *const u8, header_size) };
    data.extend_from_slice(header_bytes);

    // 像素数据：bgra 是自上而下，DIB 需要自下而上，逐行翻转
    for y in (0..height as usize).rev() {
        let src_start = y * width as usize * 4;
        let src_end = src_start + width as usize * 4;
        data.extend_from_slice(&bgra[src_start..src_end]);
    }

    Some(data)
}
