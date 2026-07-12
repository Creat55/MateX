// =====================================================================
//  oscillator/wave.rs
//  ---------------------------------------------------------------------
//  波形示波器渲染：从 ring buffer 采样画折线。
//
//  视觉优化：
//    1. 过零点触发（Zero-Crossing Trigger）：从 osc_head 开始搜索信号
//       从负变正的交点作为渲染起点，使连续帧的波形相位一致，不再漂移。
//    2. 边缘淡出（Edge Windowing）：对振幅施加正弦窗（Hann），
//       让波形在左右两端自然收拢到中心零线，避免边界突兀截断。
// =====================================================================

use monitor_plugin_abi::v3::{HostRenderApi, HostTarget};

use crate::{COLOR_HIGHLIGHT, WAVE_POINTS};
use crate::player::OSCILLOSCOPE_SIZE;
use crate::PlaybackSnapshot;

/// 波形模式：带过零点触发和边缘渐变的折线渲染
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

    let [l, t, r, b] = *area;
    let w = r - l;
    let h = b - t;
    let cy = t + h / 2.0;
    // 稍微加大振幅（因为边缘会淡出，中间需要更明显）
    let amplitude = h * 0.45;

    let stroke = 1.0 * dpi_scale;

    // ==========================================
    // 1. 过零点触发（Zero-Crossing Trigger）
    // ==========================================
    // 从当前读指针开始，向后寻找一个信号从负变正的交点作为起点。
    // 搜索范围限制在缓冲区的一半，避免找不到时影响性能。
    let search_limit = OSCILLOSCOPE_SIZE / 2;
    let mut trigger_offset = 0;

    for i in 0..search_limit {
        let idx1 = (ps.osc_head + i) % OSCILLOSCOPE_SIZE;
        let idx2 = (idx1 + 1) % OSCILLOSCOPE_SIZE;

        let val1 = ps.oscilloscope[idx1];
        let val2 = ps.oscilloscope[idx2];

        // 寻找从负数（或0）到正数的变化点
        if val1 <= 0.0 && val2 > 0.0 {
            trigger_offset = i;
            break;
        }
    }
    let start_idx = (ps.osc_head + trigger_offset) % OSCILLOSCOPE_SIZE;

    // ==========================================
    // 2. 绘制波形与边缘淡出
    // ==========================================
    let mut prev_x = l;
    let mut prev_y = cy;

    let x_step = w / WAVE_POINTS as f32;
    // 采样跨度：使用缓冲区的一半，确保波形能够平滑铺满屏幕
    let sample_span = OSCILLOSCOPE_SIZE / 2;

    for i in 0..=WAVE_POINTS {
        let sample_offset = (i * sample_span) / WAVE_POINTS;
        let ring_idx = (start_idx + sample_offset) % OSCILLOSCOPE_SIZE;
        let raw_sample = ps.oscilloscope[ring_idx];

        // 边缘渐变窗口（正弦半波）：在两端将振幅平滑降至 0
        let t_norm = i as f32 / WAVE_POINTS as f32;
        let edge_fade = (t_norm * std::f32::consts::PI).sin();

        let sample = raw_sample * edge_fade;

        let x = l + i as f32 * x_step;
        let y = cy - sample * amplitude;

        if i > 0 {
            draw_line(target, prev_x, prev_y, x, y, COLOR_HIGHLIGHT, stroke);
        }
        prev_x = x;
        prev_y = y;
    }
}
