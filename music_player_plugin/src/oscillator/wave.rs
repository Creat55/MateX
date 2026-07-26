// =====================================================================
//  oscillator/wave.rs
//  ---------------------------------------------------------------------
//  波形示波器渲染（针对小空间 ~84×32px 优化）。
//
//  核心设计：借鉴 spectrum.rs 的时间平滑消除抖动。
//
//  问题分析：
//    真实波形在 4.4ms 内会经历 2-3 个完整周期，每帧 ring buffer
//    内容不同 → 相位不同 → 画出的波形左右漂移、抖动刺眼。
//    spec 没这个问题是因为频域变化慢。
//
//  解决方案：显示"正负包络线"（镜像填充）
//    1. 每个显示点取 SAMPLES_PER_POINT 范围内的峰值绝对值
//    2. 时间平滑（DECAY=0.7）：上升立即响应、下降指数衰减
//    3. 画两条对称折线：上沿（正）+ 下沿（负），中间半透明填充
//    → 视觉效果类似 Winamp VU meter / foobar2000 peak meter
//    → 既稳定不抖动，又保留音乐能量起伏的动态感
//
//  相比"真实波形"：
//    - 真实波形在小空间内因相位漂移必然抖动
//    - 包络线在频域意义上更稳定，视觉上更专业
// =====================================================================

use std::cell::RefCell;

use monitor_plugin_abi::v3::{HostRenderApi, HostTarget};

use crate::WAVE_POINTS;
use crate::player::OSCILLOSCOPE_SIZE;
use crate::PlaybackSnapshot;

// ---- 视觉参数 ----

/// 每个显示点跨越的 ring buffer samples 数
/// 32 点 × 6 samples = 192 samples = 4.4ms @ 44.1kHz
const SAMPLES_PER_POINT: usize = 6;

/// 时间平滑衰减系数
/// 0.7 在 30fps 下约 0.15s 衰减到 1%，既有响应感又消除抖动
const DECAY: f32 = 0.7;

/// AGC 目标幅度
const AGC_TARGET: f32 = 0.5;

/// AGC 最大增益
const AGC_MAX_GAIN: f32 = 6.0;

/// 静音阈值
const SILENCE_THRESHOLD: f32 = 0.005;

/// 波形线颜色：半透明高亮色
const COLOR_WAVE: u32 = 0xB0E8A838;

/// 波形填充颜色（25% 透明）
const COLOR_WAVE_FILL: u32 = 0x30E8A838;

/// 静音时的中线颜色
const COLOR_SILENCE_LINE: u32 = 0xFF444444;

// ---- thread_local 平滑缓冲 ----

thread_local! {
    /// 平滑后的波形包络点（消除帧间抖动）
    static SMOOTHED: RefCell<[f32; WAVE_POINTS]> = RefCell::new([0.0; WAVE_POINTS]);
}

pub fn render_wave(
    api: &HostRenderApi,
    target: *const HostTarget,
    area: &[f32; 4],
    ps: &PlaybackSnapshot,
    dpi_scale: f32,
) {
    let draw_line = match api.draw_line {
        Some(f) => f,
        None => return,
    };
    let fill_rect = match api.fill_rect {
        Some(f) => f,
        None => return,
    };

    let [l, t, r, b] = *area;
    let w = r - l;
    let h = b - t;
    let cy = t + h / 2.0;

    // ---- 1. AGC：全局最大幅度归一化 ----
    let mut max_amp = 0.0f32;
    for i in 0..OSCILLOSCOPE_SIZE {
        let amp = ps.oscilloscope[i].abs();
        if amp > max_amp {
            max_amp = amp;
        }
    }

    if max_amp < SILENCE_THRESHOLD {
        let stroke = 1.0 * dpi_scale;
        draw_line(target, l, cy, r, cy, COLOR_SILENCE_LINE, stroke);
        return;
    }

    let agc_gain = (AGC_TARGET / max_amp).min(AGC_MAX_GAIN);
    let amplitude = h * 0.4;
    let stroke = 1.0 * dpi_scale;

    // ---- 2. 采样 + 时间平滑 ----
    SMOOTHED.with(|sm| {
        let mut smoothed = sm.borrow_mut();

        for i in 0..WAVE_POINTS {
            // 每个显示点取 SAMPLES_PER_POINT 范围内的峰值绝对值
            let base = i * SAMPLES_PER_POINT;
            let mut peak = 0.0f32;
            for j in 0..SAMPLES_PER_POINT {
                let idx = (ps.osc_head + base + j) % OSCILLOSCOPE_SIZE;
                let s = ps.oscilloscope[idx].abs();
                if s > peak {
                    peak = s;
                }
            }
            let target_val = peak * agc_gain;

            // 非对称平滑：上升立即响应，下降指数衰减
            let old = smoothed[i];
            smoothed[i] = if target_val > old {
                target_val
            } else {
                old * DECAY + target_val * (1.0 - DECAY)
            };
        }

        // ---- 3. 绘制：上沿 + 下沿 + 中间填充 ----
        let x_step = w / WAVE_POINTS as f32;

        // 计算上沿/下沿 y 坐标
        let mut top_ys = [0.0f32; WAVE_POINTS];
        let mut bot_ys = [0.0f32; WAVE_POINTS];
        for i in 0..WAVE_POINTS {
            let val = smoothed[i];
            top_ys[i] = cy - val * amplitude;
            bot_ys[i] = cy + val * amplitude;
        }

        // 画中间填充（每个梯形分两段矩形近似）
        for i in 0..WAVE_POINTS - 1 {
            let x1 = l + i as f32 * x_step;
            let x2 = l + (i + 1) as f32 * x_step;
            let top_min = top_ys[i].min(top_ys[i + 1]);
            let top_max = top_ys[i].max(top_ys[i + 1]);
            let bot_min = bot_ys[i].min(bot_ys[i + 1]);
            let bot_max = bot_ys[i].max(bot_ys[i + 1]);

            // 上半填充（cy 到 top）
            if top_max < cy {
                let rect = [x1, top_min, x2, cy];
                fill_rect(target, rect.as_ptr(), COLOR_WAVE_FILL);
            }
            // 下半填充（cy 到 bot）
            if bot_min > cy {
                let rect = [x1, cy, x2, bot_max];
                fill_rect(target, rect.as_ptr(), COLOR_WAVE_FILL);
            }
        }

        // 画上沿折线
        let mut prev_x = l;
        let mut prev_y = top_ys[0];
        for i in 1..WAVE_POINTS {
            let x = l + i as f32 * x_step;
            let y = top_ys[i];
            draw_line(target, prev_x, prev_y, x, y, COLOR_WAVE, stroke);
            prev_x = x;
            prev_y = y;
        }

        // 画下沿折线（镜像）
        prev_x = l;
        prev_y = bot_ys[0];
        for i in 1..WAVE_POINTS {
            let x = l + i as f32 * x_step;
            let y = bot_ys[i];
            draw_line(target, prev_x, prev_y, x, y, COLOR_WAVE, stroke);
            prev_x = x;
            prev_y = y;
        }
    });
}
