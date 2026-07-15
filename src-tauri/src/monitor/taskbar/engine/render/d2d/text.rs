// =====================================================================
//  d2d/text.rs
//  ---------------------------------------------------------------------
//  P2-1 职责拆分：TextRenderer（字体管理）
//  P1-1/2: TextCache（UTF-16 编码缓存）
//
//  TextRenderer：
//    - 持有 IDWriteFactory + 三个 IDWriteTextFormat（左/中/右对齐，垂直居中）。
//    - (font_size_physical, font_family) 任一变化都重建 text_format。
//
//  TextCache：
//    - label（CPU/GPU/RAM 等不变文本）首次 encode 后缓存，后续直接取 &[u16]。
//    - value（变化的数字）每次不同会 miss，但 encode_utf16 本身很快。
//    - set_display 时清空，防止 value 旧条目无限增长。
// =====================================================================

use std::collections::HashMap;

use windows::core::{w, PCWSTR};
use windows::Win32::Graphics::DirectWrite::*;

use crate::error::AppError;

// ---- TextFormats ----

/// 三个对齐方式的 text_format（左/居中/右），垂直都居中。
pub struct TextFormats {
    pub left: IDWriteTextFormat,
    pub center: IDWriteTextFormat,
    pub right: IDWriteTextFormat,
}

// ---- TextRenderer ----

pub struct TextRenderer {
    dwrite: IDWriteFactory,
    formats: Option<TextFormats>,
    /// 字体签名：(font_size_physical, font_family)。任一变化都重建。
    sig: Option<(u32, String)>,
}

impl TextRenderer {
    pub fn new(dwrite: IDWriteFactory) -> Self {
        Self { dwrite, formats: None, sig: None }
    }

    /// 重建 / 复用 text_format。font_size_physical 或 font_family 变化时重建。
    pub fn ensure(&mut self, font_size_physical: u32, font_family: &str) -> Result<(), AppError> {
        let sig = (font_size_physical, font_family.to_string());
        if self.sig.as_ref() == Some(&sig) {
            return Ok(());
        }

        let family_wide: Vec<u16> = font_family.encode_utf16().chain(std::iter::once(0)).collect();
        let family_pcwstr = PCWSTR(family_wide.as_ptr());
        let font_size_dip = font_size_physical as f32;

        let left = self.create_format(family_pcwstr, font_size_dip, DWRITE_TEXT_ALIGNMENT_LEADING)?;
        let right = self.create_format(family_pcwstr, font_size_dip, DWRITE_TEXT_ALIGNMENT_TRAILING)?;
        let center = self.create_format(family_pcwstr, font_size_dip, DWRITE_TEXT_ALIGNMENT_CENTER)?;

        self.formats = Some(TextFormats { left, center, right });
        self.sig = Some(sig);
        Ok(())
    }

    fn create_format(
        &self,
        family: PCWSTR,
        size: f32,
        align: DWRITE_TEXT_ALIGNMENT,
    ) -> Result<IDWriteTextFormat, AppError> {
        let format = unsafe {
            self.dwrite.CreateTextFormat(
                family,
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("zh-CN"),
            )?
        };
        unsafe {
            format.SetTextAlignment(align)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        Ok(format)
    }

    pub fn formats(&self) -> Option<&TextFormats> {
        self.formats.as_ref()
    }

    pub fn dwrite(&self) -> &IDWriteFactory {
        &self.dwrite
    }

    /// 失效字体缓存（强制下次 ensure 重建）。
    pub fn invalidate(&mut self) {
        self.formats = None;
        self.sig = None;
    }
}

// ---- P1-1/2: TextCache ----

/// 文本 UTF-16 编码缓存。
///
/// render 开始时调 prime() 预编码所有文本，draw_text 时直接查缓存取 &[u16]。
/// label（不变文本）永远命中缓存；value（变化数字）偶尔 miss 会临时 encode。
/// set_display 时清空（防止旧 value 条目无限积累）。
pub struct TextCache {
    map: HashMap<String, Vec<u16>>,
}

impl TextCache {
    pub fn new() -> Self {
        Self { map: HashMap::new() }
    }

    /// 查询缓存的 UTF-16 编码。未缓存返回 None。
    pub fn get(&self, text: &str) -> Option<&[u16]> {
        self.map.get(text).map(|v| v.as_slice())
    }

    /// 预编码：把文本插入缓存（已存在则跳过）。
    pub fn prime(&mut self, text: &str) {
        self.map.entry(text.to_string()).or_insert_with(|| text.encode_utf16().collect());
    }

    /// 清空缓存（set_display 时调用）。
    pub fn clear(&mut self) {
        self.map.clear();
    }
}
