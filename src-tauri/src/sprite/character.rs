// =====================================================================
//  sprite/character.rs
//  ---------------------------------------------------------------------
//  Character trait：所有角色的统一接口。
//
//  v2 改动：不再使用手绘像素帧 + 调色板，改为 SpriteSheet + 帧索引。
// =====================================================================

use windows::Win32::Graphics::Gdi::HBITMAP;

use crate::plugin_manager::plugin::SafeMetricValue;
use crate::sprite::sheet::FrameRect;

// ---- 情绪 / 动作 ------------------------------------------------
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mood {
    Normal,
    Warning,
    Danger,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Idle,
    Alert,
    Panic,
}

/// 大脑：根据指标数据决定当前情绪和动作。
#[derive(Debug, Clone)]
pub struct CharacterBrain {
    pub mood: Mood,
    pub action: Action,
    pub max_usage: f64,
}

impl CharacterBrain {
    pub fn new() -> Self {
        Self { mood: Mood::Normal, action: Action::Idle, max_usage: 0.0 }
    }

    /// 根据所有指标的最大 usage 更新情绪 / 动作。
    pub fn update(&mut self, items: &Vec<SafeMetricValue>) {
        self.max_usage = items
            .iter()
            .map(|m| m.level as f64)
            .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
            .unwrap_or(0.0);

        if self.max_usage >= 80.0 {
            self.mood = Mood::Danger;
            self.action = Action::Panic;
        } else if self.max_usage >= 50.0 {
            self.mood = Mood::Warning;
            self.action = Action::Alert;
        } else {
            self.mood = Mood::Normal;
            self.action = Action::Idle;
        }
    }
}

// ---- Character trait --------------------------------------------

pub trait Character: Send {
    /// 精灵图单帧原始宽度（像素）。
    fn sprite_w(&self) -> usize;
    /// 精灵图单帧原始高度（像素）。
    fn sprite_h(&self) -> usize;

    /// 每帧持续毫秒数（越小播放越快）。
    fn anim_speed_ms(&self) -> u64;

    /// 更新内部状态（由定时器驱动）。
    fn tick(&mut self, items: &Vec<SafeMetricValue>);

    /// 当前应显示的帧索引（0..frame_count）。
    fn current_frame_index(&self) -> usize;

    /// 精灵图位图句柄。
    fn sheet_bitmap(&self) -> HBITMAP;

    /// 精灵图的总行数 / 列数。
    fn sheet_cols(&self) -> i32;
    fn sheet_rows(&self) -> i32;

    /// 精灵图的帧尺寸。
    fn sheet_frame_w(&self) -> i32;
    fn sheet_frame_h(&self) -> i32;

    /// 当前帧在精灵图中的源矩形。
    fn frame_source_rect(&self) -> FrameRect {
        let fi = self.current_frame_index() as i32 % (self.sheet_cols() * self.sheet_rows());
        let col = fi % self.sheet_cols();
        let row = fi / self.sheet_cols();
        FrameRect {
            x: col * self.sheet_frame_w(),
            y: row * self.sheet_frame_h(),
            w: self.sheet_frame_w(),
            h: self.sheet_frame_h(),
        }
    }

    /// 大脑状态（调试用）。
    fn brain(&self) -> &CharacterBrain;
}
