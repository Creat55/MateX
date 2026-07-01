// =====================================================================
//  sprite/characters/ranger.rs
//  ---------------------------------------------------------------------
//  Ranger 角色：使用 SwordPractice 精灵表，4×4 = 16 帧，逐帧循环播放。
// =====================================================================

use std::time::Instant;

use windows::Win32::Graphics::Gdi::{HBITMAP, HDC};

use crate::plugin_manager::plugin::SafeMetricValue;
use crate::sprite::character::{Character, CharacterBrain};
use crate::sprite::sheet::SpriteSheet;

/// 嵌入精灵图 PNG（编译期打包进二进制）。
const SPRITE_SHEET_PNG: &[u8] = include_bytes!("ranger/SwordPractice.png");

pub struct RangerCharacter {
    /// 精灵图表
    sheet: SpriteSheet,
    /// 大脑（根据指标决定情绪/动作）
    brain: CharacterBrain,
    /// 当前帧索引（由 update 累进）
    frame_index: usize,
    /// 帧切换计时
    last_frame_time: Instant,
}

impl RangerCharacter {
    /// 从嵌入的 PNG 加载精灵图。
    /// `ref_hdc` 用于创建 GDI 兼容位图。
    pub fn load(ref_hdc: HDC) -> Result<Self, Box<dyn std::error::Error>> {
        let sheet = SpriteSheet::load(SPRITE_SHEET_PNG, ref_hdc, 64, 64)?;
        Ok(Self { sheet, brain: CharacterBrain::new(), frame_index: 0, last_frame_time: Instant::now() })
    }
}

impl Character for RangerCharacter {
    fn sprite_w(&self) -> usize {
        64
    }
    fn sprite_h(&self) -> usize {
        64
    }
    fn anim_speed_ms(&self) -> u64 {
        80
    } // ~12.5 FPS

    fn tick(&mut self, items: &Vec<SafeMetricValue>) {
        self.brain.update(items);

        let elapsed = self.last_frame_time.elapsed().as_millis() as u64;
        if elapsed >= self.anim_speed_ms() {
            self.frame_index = (self.frame_index + 1) % self.sheet.frame_count();
            self.last_frame_time = Instant::now();
        }
    }

    fn current_frame_index(&self) -> usize {
        self.frame_index
    }

    fn sheet_bitmap(&self) -> HBITMAP {
        self.sheet.bitmap()
    }

    fn sheet_cols(&self) -> i32 {
        self.sheet.cols
    }
    fn sheet_rows(&self) -> i32 {
        self.sheet.rows
    }
    fn sheet_frame_w(&self) -> i32 {
        self.sheet.frame_w
    }
    fn sheet_frame_h(&self) -> i32 {
        self.sheet.frame_h
    }

    fn brain(&self) -> &CharacterBrain {
        &self.brain
    }
}
