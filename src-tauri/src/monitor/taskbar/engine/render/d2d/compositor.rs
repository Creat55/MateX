// =====================================================================
//  d2d/compositor.rs
//  ---------------------------------------------------------------------
//  P2-1 职责拆分：Compositor
//  管理内存 DC + DIB section + UpdateLayeredWindow 上屏。
//
//  职责：
//    - 创建/重建 DIB section（backing bitmap，32-bit BGRA premultiplied）
//    - UpdateLayeredWindow(ULW_ALPHA) 把 DIB 推到分层窗口
//
//  mem_dc 在 Compositor 创建时建立，整个生命周期复用。
//  DIB section 在 resize 时释放旧值，在 ensure_dib 时延迟创建。
// =====================================================================

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};

use crate::error::AppError;

pub struct Compositor {
    /// 内存 DC：DIB section 的容器，render target 绑定到此 DC。
    /// 暴露为 pub，供 D2dRenderer 的 ensure_target 中 BindDC 使用。
    pub mem_dc: HDC,
    dib: HBITMAP,
    old_bmp: HGDIOBJ,
    width: i32,
    height: i32,
    /// 窗口屏幕位置（由 GeometryManager 设置，present 传给 UpdateLayeredWindow 的 pptDst）。
    /// 分层窗口的位置必须通过 ULW 的 pptDst 显式设置：pptDst=None 会保持上次 ULW 的位置，
    /// 不随 SetWindowPos 更新（DWM 用上次 ULW 的位置渲染）。
    pos_x: i32,
    pos_y: i32,
}

impl Compositor {
    pub fn new() -> Result<Self, AppError> {
        let mem_dc = unsafe { CreateCompatibleDC(HDC::default()) };
        if mem_dc.is_invalid() {
            return Err(AppError::BusinessLogic(crate::t!("error.create_dc")));
        }
        Ok(Self {
            mem_dc,
            dib: HBITMAP::default(),
            old_bmp: HGDIOBJ::default(),
            width: 0,
            height: 0,
            pos_x: 0,
            pos_y: 0,
        })
    }

    /// 当前 DIB 尺寸（物理像素）。0 表示未创建。
    pub fn size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    /// 设置窗口屏幕位置（由 reposition_and_render 在 render 前调用）。
    /// present 会把此位置传给 UpdateLayeredWindow 的 pptDst。
    pub fn set_position(&mut self, x: i32, y: i32) {
        self.pos_x = x;
        self.pos_y = y;
    }

    /// 尺寸变化时释放旧 DIB，标记需要重建。
    /// 实际 DIB 重建在 ensure_dib 中完成（延迟到 render 时）。
    pub fn resize(&mut self, width: i32, height: i32) {
        if self.width == width && self.height == height && self.dib.0 != 0 {
            return;
        }
        self.width = width;
        self.height = height;
        self.release_dib();
    }

    /// 释放当前 DIB（如有）。
    fn release_dib(&mut self) {
        if self.dib.0 != 0 {
            unsafe {
                let _ = SelectObject(self.mem_dc, self.old_bmp);
                let _ = DeleteObject(self.dib);
            }
            self.dib = HBITMAP::default();
        }
    }

    /// 确保 DIB section 已创建（延迟创建）。
    /// DIB 是 32-bit top-down BGRA premultiplied，与 D2D 输出格式一致。
    pub fn ensure_dib(&mut self) -> Result<(), AppError> {
        if self.width <= 0 || self.height <= 0 {
            return Ok(());
        }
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
        self.old_bmp = unsafe { SelectObject(self.mem_dc, dib) };
        self.dib = dib;
        Ok(())
    }

    /// UpdateLayeredWindow：把 DIB（premultiplied BGRA）推到分层窗口。
    ///
    /// - pptDst = 当前窗口位置：分层窗口的位置必须通过 ULW 的 pptDst 显式设置，
    ///   pptDst=None 会保持上次 ULW 的位置，不随 SetWindowPos 更新。
    /// - psize = 当前 DIB 尺寸。
    /// - pblend = AC_SRC_OVER + AC_SRC_ALPHA（per-pixel alpha）。
    pub fn present(&self, hwnd: HWND) -> Result<(), AppError> {
        unsafe {
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let size = SIZE { cx: self.width, cy: self.height };
            let pt_src = POINT { x: 0, y: 0 };
            let pt_dst = POINT { x: self.pos_x, y: self.pos_y };

            let result = UpdateLayeredWindow(
                hwnd,
                self.mem_dc,
                Some(&pt_dst),
                Some(&size),
                self.mem_dc,
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            result.map_err(|e| AppError::BusinessLogic(crate::t!("error.update_layered", e)))?;
            Ok(())
        }
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        self.release_dib();
        if !self.mem_dc.is_invalid() {
            unsafe { let _ = DeleteDC(self.mem_dc); }
        }
    }
}
