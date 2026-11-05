// =====================================================================
//  clipboard_plugin/src/clipboard_io.rs
//  ---------------------------------------------------------------------
//  剪贴板 I/O 模块：管理所有 Win32 剪贴板读写与原生系统对齐。
//
//  设计核心：
//    1. RDP（远程桌面 mstsc）完全兼容：
//       - 严禁对未知流/OLE 格式无差别 GetClipboardData，保护 rdpclip 虚拟通道。
//       - 仅安全读取标准白名单格式（文本/文件/DIB图像/PreferredDropEffect）。
//       - 粘贴当前活跃项时不重建剪贴板，保留原生上下文与 RDP 句柄。
//    2. 剪切与复制判定：
//       - 读取 Preferred DropEffect 判断 DROPEFFECT_MOVE (0x02)。
//       - 粘贴剪切文件后通过 SHFileOperationW 安全移入回收站。
//    3. 高质量任务栏预览：
//       - DIB/DIBV5 解码为 32 位 BGRA 像素，供任务栏实时渲染缩略图。
//       - 提取纯文本与文件名列表，避免显示空洞的占位符。
// =====================================================================

use windows::Win32::Foundation::HANDLE;

// Win32 标准剪贴板格式
pub const CF_UNICODETEXT: u32 = 13;
pub const CF_HDROP: u32 = 15;
pub const CF_DIB: u32 = 8;
pub const CF_DIBV5: u32 = 17;

// 剪切标记：DROPEFFECT_MOVE = 0x02，含此位即剪切
pub const DROPEFFECT_MOVE: u32 = 0x02;

/// 剪贴板条目承载的具体内容
#[derive(Debug, Clone)]
pub enum ClipContent {
    Text {
        plain: String,
        html: Option<String>,
        rtf: Option<String>,
    },
    Files(Vec<String>),
    Image {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
}

/// 剪贴板历史条目
#[derive(Debug, Clone)]
pub struct ClipEntry {
    pub content: ClipContent,
    pub timestamp: u64,
    /// 是否为剪切项（PreferredDropEffect 含 MOVE）
    pub is_cut: bool,
}

// =====================================================================
//  读取系统剪贴板（安全白名单 + 重试，保护 RDP 远程桌面）
// =====================================================================

/// 读取系统剪贴板的最佳内容。
///
/// 遵循白名单策略，仅在格式存在时读取相应标准格式，绝对不枚举读取未知私有格式，
/// 从而保证与远程桌面连接（rdpclip.exe）和 OLE 延迟渲染完全兼容。
pub fn read_clipboard_best() -> Option<ClipEntry> {
    #[cfg(windows)]
    {
        use windows::Win32::System::DataExchange::{CloseClipboard, EnumClipboardFormats};

        unsafe {
            if !open_clipboard_with_retry() {
                return None;
            }

            // 注册需检查的元数据格式 ID
            let preferred_id = register_format("Preferred DropEffect");
            let exclude_id = register_format("ExcludeClipboardContentFromMonitorProcessing");
            let secret_id = register_format("x-kde-passwordManagerHint");
            let include_id = register_format("CanIncludeInClipboardHistory");
            let html_id = register_format("HTML Format");
            let rtf_id = register_format("Rich Text Format");

            let mut has_hdrop = false;
            let mut has_dib = false;
            let mut has_dibv5 = false;
            let mut has_text = false;
            let mut has_html = false;
            let mut has_rtf = false;
            let mut excluded = false;
            let mut pde_is_cut = false;

            // 仅枚举格式 ID，绝不在此阶段调用 GetClipboardData 读取未知数据
            let mut fmt = EnumClipboardFormats(0);
            while fmt != 0 {
                if Some(fmt) == exclude_id || Some(fmt) == secret_id {
                    excluded = true;
                } else if Some(fmt) == include_id {
                    if let Some(val) = read_dword_format(fmt) {
                        if val == 0 {
                            excluded = true;
                        }
                    }
                } else if Some(fmt) == preferred_id {
                    if let Some(val) = read_dword_format(fmt) {
                        if val & DROPEFFECT_MOVE != 0 {
                            pde_is_cut = true;
                        }
                    }
                } else if fmt == CF_HDROP {
                    has_hdrop = true;
                } else if fmt == CF_DIBV5 {
                    has_dibv5 = true;
                } else if fmt == CF_DIB {
                    has_dib = true;
                } else if fmt == CF_UNICODETEXT {
                    has_text = true;
                } else if Some(fmt) == html_id {
                    has_html = true;
                } else if Some(fmt) == rtf_id {
                    has_rtf = true;
                }
                fmt = EnumClipboardFormats(fmt);
            }

            if excluded {
                let _ = CloseClipboard();
                return None;
            }

            // 按优先级提取内容：文件 > 图像 > 文本
            let content = if has_hdrop {
                read_files()
            } else if has_dibv5 {
                read_dib(CF_DIBV5).or_else(|| if has_dib { read_dib(CF_DIB) } else { None })
            } else if has_dib {
                read_dib(CF_DIB)
            } else if has_text {
                let html = if has_html { html_id.and_then(|id| read_registered_format(id)) } else { None };
                let rtf = if has_rtf { rtf_id.and_then(|id| read_registered_format(id)) } else { None };
                read_text(html, rtf)
            } else {
                None
            };

            let _ = CloseClipboard();

            content.map(|c| ClipEntry {
                content: c,
                timestamp: now_ms(),
                is_cut: pde_is_cut,
            })
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

// =====================================================================
//  写入系统剪贴板（写回历史选中项）
// =====================================================================

/// 写回条目到系统剪贴板（供用户在历史栈中回退选择历史项后粘贴）。
///
/// 返回值表示是否【真正打开并成功设置了剪贴板】。
/// 调用方据此决定是否保留自写回声抑制标记：写失败时若仍保留标记，
/// 会误吞下一次真实复制的回调。
pub fn write_clipboard(entry: &ClipEntry) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, SetClipboardData};
        use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

        unsafe {
            if !open_clipboard_with_retry() {
                return false;
            }
            let _ = EmptyClipboard();

            // 记录是否至少成功写入一种标准格式；全部失败时上层需要撤回抑制标记
            let mut wrote = false;

            match &entry.content {
                ClipContent::Text { plain, html, rtf } => {
                    // 1. CF_UNICODETEXT
                    let wide: Vec<u16> = plain.encode_utf16().chain(std::iter::once(0)).collect();
                    let bytes = wide.len() * 2;
                    if let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
                        let p = GlobalLock(hg);
                        if !p.is_null() {
                            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, p as *mut u8, bytes);
                            let _ = GlobalUnlock(hg);
                            if SetClipboardData(CF_UNICODETEXT, HANDLE(hg.0 as isize)).is_ok() {
                                wrote = true;
                            }
                        }
                    }
                    // 2. HTML Format
                    if let Some(h) = html {
                        if let Some(fmt_id) = register_format("HTML Format") {
                            write_bytes_format(fmt_id, h.as_bytes());
                        }
                    }
                    // 3. Rich Text Format
                    if let Some(r) = rtf {
                        if let Some(fmt_id) = register_format("Rich Text Format") {
                            write_bytes_format(fmt_id, r.as_bytes());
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
                                if SetClipboardData(CF_HDROP, HANDLE(hg.0 as isize)).is_ok() {
                                    wrote = true;
                                }
                            }
                        }
                    }
                }
                ClipContent::Image { width, height, bgra } => {
                    if let Some(data) = build_dib(*width, *height, bgra) {
                        if let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, data.len()) {
                            let p = GlobalLock(hg);
                            if !p.is_null() {
                                std::ptr::copy_nonoverlapping(data.as_ptr(), p as *mut u8, data.len());
                                let _ = GlobalUnlock(hg);
                                if SetClipboardData(CF_DIB, HANDLE(hg.0 as isize)).is_ok() {
                                    wrote = true;
                                }
                            }
                        }
                    }
                }
            }

            // 若为剪切条目，写回 Preferred DropEffect = MOVE (0x02)
            if entry.is_cut {
                if let Some(id) = register_format("Preferred DropEffect") {
                    write_dword(id, DROPEFFECT_MOVE);
                }
            }

            let _ = CloseClipboard();
            wrote
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

// =====================================================================
//  剪切源文件清理（移入系统回收站）
// =====================================================================

/// 粘贴剪切文件完成后，安全删除源文件（走系统回收站，可撤销，禁止误删）。
#[cfg(windows)]
pub fn delete_cut_files_to_recycle_bin(paths: &[String]) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW,
    };
    use windows::core::PCWSTR;

    if paths.is_empty() {
        return;
    }

    // 仅针对仍然存在的源文件执行移动至回收站（同分区 Explorer 移动后源文件已不存在，无需重复操作）
    let existing_paths: Vec<&String> = paths
        .iter()
        .filter(|p| std::path::Path::new(p).exists())
        .collect();

    if existing_paths.is_empty() {
        return;
    }

    let mut wide_from: Vec<u16> = Vec::new();
    for p in existing_paths {
        wide_from.extend(p.encode_utf16());
        wide_from.push(0);
    }
    wide_from.push(0); // SHFileOperation 要求以双 NULL 结尾

    let mut op = SHFILEOPSTRUCTW {
        hwnd: HWND(0),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide_from.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT).0 as u16,
        fAnyOperationsAborted: windows::Win32::Foundation::BOOL(0),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };

    unsafe {
        let _ = SHFileOperationW(&mut op);
    }
}

#[cfg(not(windows))]
pub fn delete_cut_files_to_recycle_bin(_paths: &[String]) {}

// =====================================================================
//  内部读取辅助
// =====================================================================

#[cfg(windows)]
fn open_clipboard_with_retry() -> bool {
    use windows::Win32::System::DataExchange::OpenClipboard;
    for _ in 0..5 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

#[cfg(windows)]
fn register_format(name: &str) -> Option<u32> {
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::core::PCWSTR;

    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let id = unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) };
    if id == 0 { None } else { Some(id) }
}

#[cfg(windows)]
fn read_dword_format(format_id: u32) -> Option<u32> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    unsafe {
        let h = GetClipboardData(format_id).ok()?;
        if h.is_invalid() || h.0 == 0 { return None; }
        let hg = HGLOBAL(h.0 as *mut std::ffi::c_void);
        let p = GlobalLock(hg);
        if p.is_null() { return None; }
        let size = GlobalSize(hg) as usize;
        let val = if size >= 4 {
            let slice = std::slice::from_raw_parts(p as *const u8, 4);
            Some(u32::from_ne_bytes([slice[0], slice[1], slice[2], slice[3]]))
        } else {
            None
        };
        let _ = GlobalUnlock(hg);
        val
    }
}

#[cfg(windows)]
fn read_text(html: Option<String>, rtf: Option<String>) -> Option<ClipContent> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    unsafe {
        let h = GetClipboardData(CF_UNICODETEXT).ok()?;
        if h.is_invalid() || h.0 == 0 { return None; }
        let hg = HGLOBAL(h.0 as *mut std::ffi::c_void);
        let p = GlobalLock(hg);
        if p.is_null() { return None; }

        // 以 GlobalSize 声明的块大小为扫描边界，不依赖内容是否带 NUL 结尾。
        let size = GlobalSize(hg) as usize;
        if size < std::mem::size_of::<u16>() {
            let _ = GlobalUnlock(hg);
            return None;
        }
        // 扫描上限 = 块内可容纳的 u16 个数 - 1，读末位也不越过块边界。
        let max_units = (size / std::mem::size_of::<u16>()).saturating_sub(1);

        let mut len = 0usize;
        let base = p as *const u16;
        // 先校验 len 仍在块内，再解引用。
        while len < max_units && *base.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(base, len);
        let plain = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(hg);

        Some(ClipContent::Text { plain, html, rtf })
    }
}

#[cfg(windows)]
fn read_registered_format(format_id: u32) -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    unsafe {
        let h = GetClipboardData(format_id).ok()?;
        if h.is_invalid() || h.0 == 0 { return None; }
        let hg = HGLOBAL(h.0 as *mut std::ffi::c_void);
        let p = GlobalLock(hg);
        if p.is_null() { return None; }
        let size = GlobalSize(hg) as usize;
        if size == 0 || size > 20 * 1024 * 1024 {
            let _ = GlobalUnlock(hg);
            return None;
        }
        let slice = std::slice::from_raw_parts(p as *const u8, size);
        let s = String::from_utf8_lossy(slice).into_owned();
        let _ = GlobalUnlock(hg);
        Some(s)
    }
}

#[cfg(windows)]
fn read_files() -> Option<ClipContent> {
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    unsafe {
        let h = GetClipboardData(CF_HDROP).ok()?;
        if h.is_invalid() || h.0 == 0 { return None; }
        let hdrop = HDROP(h.0);
        let count = DragQueryFileW(hdrop, 0xFFFFFFFF, None);
        if count == 0 { return None; }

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

#[cfg(windows)]
fn read_dib(format: u32) -> Option<ClipContent> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::Graphics::Gdi::BITMAPINFOHEADER;
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    unsafe {
        let h = GetClipboardData(format).ok()?;
        if h.is_invalid() || h.0 == 0 { return None; }
        let hg = HGLOBAL(h.0 as *mut std::ffi::c_void);
        let p = GlobalLock(hg);
        if p.is_null() { return None; }

        let total_size = GlobalSize(hg) as usize;
        if total_size < std::mem::size_of::<BITMAPINFOHEADER>() {
            let _ = GlobalUnlock(hg);
            return None;
        }

        let header = &*(p as *const BITMAPINFOHEADER);
        let header_size = header.biSize as usize;
        if header_size < 40 || header_size > 124 {
            let _ = GlobalUnlock(hg);
            return None;
        }

        let width = header.biWidth as u32;
        let height_raw = header.biHeight;
        let height = height_raw.unsigned_abs();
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
//  内部写入辅助
// =====================================================================

#[cfg(windows)]
fn write_bytes_format(format_id: u32, data: &[u8]) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::SetClipboardData;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    unsafe {
        if let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, data.len() + 1) {
            let p = GlobalLock(hg);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(data.as_ptr(), p as *mut u8, data.len());
                *(p as *mut u8).add(data.len()) = 0;
                let _ = GlobalUnlock(hg);
                let _ = SetClipboardData(format_id, HANDLE(hg.0 as isize));
            }
        }
    }
}

#[cfg(windows)]
fn write_dword(format_id: u32, value: u32) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::SetClipboardData;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    unsafe {
        let bytes = value.to_ne_bytes();
        if let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, 4) {
            let p = GlobalLock(hg);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, 4);
                let _ = GlobalUnlock(hg);
                let _ = SetClipboardData(format_id, HANDLE(hg.0 as isize));
            }
        }
    }
}

#[cfg(windows)]
fn build_hdrop(paths: &[String]) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{POINT, FALSE, TRUE};
    use windows::Win32::UI::Shell::DROPFILES;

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

    // 像素数据逐行翻转（DIB 自底向上）
    for y in (0..height as usize).rev() {
        let src_start = y * width as usize * 4;
        let src_end = src_start + width as usize * 4;
        data.extend_from_slice(&bgra[src_start..src_end]);
    }

    Some(data)
}

fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}