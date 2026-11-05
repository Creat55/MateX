// =====================================================================
//  d2d/cache.rs
//  ---------------------------------------------------------------------
//  P1 缓存层：颜色缓存 + 排版参数缓存。
//
//  P1-3 LayoutParams 缓存：dpi / display 字段不变时返回缓存，避免每帧重算。
//  P1-4 Color 缓存：DisplayState 变化时一次性解析所有 hex → D2D1_COLOR_F。
// =====================================================================

use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

use crate::config::DisplayState;

// ---- P1-4: 颜色缓存 ----

/// 默认文字颜色（深色任务栏语义，见 config::DisplayState::default）。
const DEFAULT_TEXT_COLOR: &str = "#FFFFFF";
/// 默认标签颜色。
const DEFAULT_LABEL_COLOR: &str = "#CCCCCC";
/// 浅色任务栏下的文字替代色（近黑，白底对比度约 21:1）。
const LIGHT_TEXT_COLOR: &str = "#000000";
/// 浅色任务栏下的标签替代色（中深灰，白底对比度约 7.5:1）。
const LIGHT_LABEL_COLOR: &str = "#555555";

/// 所有绘制所需的颜色，由 DisplayState 一次性解析。
/// set_display 时重建，绘制循环直接读字段，避免每帧 parse hex。
pub struct CachedColors {
    pub label: D2D1_COLOR_F,
    pub text: D2D1_COLOR_F,
    pub warn: D2D1_COLOR_F,
    pub danger: D2D1_COLOR_F,
    pub warn_level: u32,
    pub danger_level: u32,
}

impl CachedColors {
    /// 按当前任务栏明暗主题构建颜色。
    ///
    /// `light_taskbar = false`（深色/读不到注册表）时，输出与旧版本逐像素一致。
    /// `light_taskbar = true` 时只替换「默认白/浅灰」两色，避免浅色任务栏上看不见；
    /// 用户自定义过的颜色保持原样，不猜测其意图。
    pub fn from_display(display: &DisplayState, light_taskbar: bool) -> Self {
        let text_hex = if light_taskbar && display.text_color.eq_ignore_ascii_case(DEFAULT_TEXT_COLOR) {
            LIGHT_TEXT_COLOR
        } else {
            display.text_color.as_str()
        };
        let label_hex = if light_taskbar && display.label_color.eq_ignore_ascii_case(DEFAULT_LABEL_COLOR) {
            LIGHT_LABEL_COLOR
        } else {
            display.label_color.as_str()
        };
        Self {
            label: color_f(label_hex),
            text: color_f(text_hex),
            warn: color_f(&display.warn_color),
            danger: color_f(&display.danger_color),
            warn_level: display.warn_level,
            danger_level: display.danger_level,
        }
    }

    /// 按 level 返回对应的 value 颜色（正常/警告/危险）。
    pub fn value_color(&self, level: u32) -> D2D1_COLOR_F {
        if level > self.danger_level {
            self.danger
        } else if level > self.warn_level {
            self.warn
        } else {
            self.text
        }
    }
}

/// 读取任务栏当前是否使用浅色主题。
///
/// 任务栏属于系统 UI，优先 `SystemUsesLightTheme`；缺失时退回
/// `AppsUseLightTheme`（旧版系统/精简系统可能缺其中一项）。
/// 两项都读不到 → false（维持现有深色配色，避免首次启动突然变样）。
pub fn taskbar_uses_light_theme() -> bool {
    read_personalize_dword("SystemUsesLightTheme")
        .or_else(|| read_personalize_dword("AppsUseLightTheme"))
        .map(|v| v == 1)
        .unwrap_or(false)
}

fn read_personalize_dword(name: &str) -> Option<u32> {
    use windows::core::{HSTRING, PCWSTR};

    unsafe {
        let name = HSTRING::from(name);
        let mut value: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let result = RegGetValueW(
            HKEY_CURRENT_USER,
            windows::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut core::ffi::c_void),
            Some(&mut size),
        );
        if result.0 == 0 {
            Some(value)
        } else {
            None
        }
    }
}

/// "#RRGGBB" → D2D1_COLOR_F（sRGB 0..1，alpha=1）
fn color_f(hex: &str) -> D2D1_COLOR_F {
    let hex = hex.trim_start_matches('#');
    let c = u32::from_str_radix(hex, 16).unwrap_or(0xFFFFFF);
    let r = ((c >> 16) & 0xFF) as f32 / 255.0;
    let g = ((c >> 8) & 0xFF) as f32 / 255.0;
    let b = (c & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F { r, g, b, a: 1.0 }
}

// ---- P1-3: 排版参数缓存 ----

/// 排版参数（全部 DPI 缩放为物理像素）。
#[derive(Clone, Copy)]
pub struct LayoutParams {
    pub cell_w: i32,
    pub cell_h: i32,
    pub gap_x: i32,
    pub gap_y: i32,
    pub label_w: i32,
    pub label_gap: i32,
    pub font_h: i32,
}

/// 影响排版参数的输入签名。这些字段不变时 LayoutParams 不变。
#[derive(Clone, Copy, PartialEq, Eq)]
struct ParamsSig {
    dpi: u32,
    height: i32,
    cell_width: u32,
    cell_height: u32,
    cell_gap_x: u32,
    cell_gap_y: u32,
    label_width: u32,
    label_gap: u32,
    font_size: u32,
}

/// 带签名的 LayoutParams 缓存。sig 不变时返回缓存，避免每帧重新计算。
pub struct CachedParams {
    sig: Option<ParamsSig>,
    params: Option<LayoutParams>,
}

impl CachedParams {
    pub const fn new() -> Self {
        Self { sig: None, params: None }
    }

    /// 获取排版参数。如果影响参数的输入未变，返回缓存。
    pub fn get(&mut self, display: &DisplayState, dpi: u32, height: i32) -> LayoutParams {
        let sig = ParamsSig {
            dpi,
            height,
            cell_width: display.cell_width,
            cell_height: display.cell_height,
            cell_gap_x: display.cell_gap_x,
            cell_gap_y: display.cell_gap_y,
            label_width: display.label_width,
            label_gap: display.label_gap,
            font_size: display.font_size,
        };
        if self.sig == Some(sig) {
            return self.params.unwrap();
        }
        let scale = dpi as f64 / 96.0;
        let cell_w = (display.cell_width as f64 * scale) as i32;
        let gap_x = (display.cell_gap_x as f64 * scale) as i32;
        let gap_y = (display.cell_gap_y as f64 * scale) as i32;
        let label_w = (display.label_width as f64 * scale) as i32;
        let label_gap = (display.label_gap as f64 * scale) as i32;
        let font_h = (display.font_size as f64 * scale) as i32;
        let configured_h = (display.cell_height as f64 * scale) as i32;
        // cell_h：受窗口高度约束。2 行 + 1 个 gap_y 必须塞进 area_h。
        // 下限 = font_h + 2，保证文字至少能放下。
        let max_cell_h = (height - gap_y).max(1) / 2;
        let cell_h = configured_h.min(max_cell_h).max(font_h + 2);

        let params = LayoutParams { cell_w, cell_h, gap_x, gap_y, label_w, label_gap, font_h };
        self.sig = Some(sig);
        self.params = Some(params);
        params
    }

    /// 失效缓存（DPI 变化 / DisplayState 变化时调用）。
    pub fn invalidate(&mut self) {
        self.sig = None;
        self.params = None;
    }
}
