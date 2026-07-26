// =====================================================================
//  oscillator/spectrum.rs
//  ---------------------------------------------------------------------
//  频谱示波器渲染：FFT → 32 根柱状图 + Peak Hold 顶点残留。
//
//  性能优化：
//    1. thread_local 复用 FFT 输入缓冲区，避免每帧堆分配（MALLOC/FREE）。
//    2. OnceLock 预计算 32 个频段的 bin 边界，避免每帧 powf 运算。
//    3. thread_local + RefCell 代替 Mutex，消除无竞争锁开销。
//
//  视觉优化：
//    1. 频段聚合用 max（保留高频段峰值）。
//    2. 动态范围 -60dB，配合 max 让低能量频段可见。
//    3. 非对称时间平滑：上升立即响应、下降指数衰减。
//    4. Peak Hold：柱顶残留小横线，0.5s 悬停后加速下落。
// =====================================================================

use std::cell::RefCell;
use std::sync::OnceLock;

use monitor_plugin_abi::v3::{HostRenderApi, HostTarget};
use rustfft::num_complex::Complex;

use crate::{COLOR_HIGHLIGHT, SPECTRUM_BARS};
use crate::player::OSCILLOSCOPE_SIZE;
use crate::PlaybackSnapshot;

// ---- 颜色常量 ----

/// Peak Hold 小横线颜色（比柱子暗的金色）
const COLOR_PEAK: u32 = 0xFFC08820;

// ---- 预计算缓存 ----

/// FFT 计划（惰性创建）
static FFT_PLAN: OnceLock<std::sync::Arc<dyn rustfft::Fft<f32>>> = OnceLock::new();

fn fft_plan() -> &'static std::sync::Arc<dyn rustfft::Fft<f32>> {
    FFT_PLAN.get_or_init(|| {
        let mut planner = rustfft::FftPlanner::new();
        planner.plan_fft_forward(OSCILLOSCOPE_SIZE)
    })
}

/// Hann 窗缓存
static HANN_WINDOW: OnceLock<Vec<f32>> = OnceLock::new();

fn hann_window() -> &'static Vec<f32> {
    HANN_WINDOW.get_or_init(|| {
        let n = OSCILLOSCOPE_SIZE;
        (0..n)
            .map(|i| 0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos()))
            .collect()
    })
}

/// 预计算的频段边界：[(bin_start, bin_end); SPECTRUM_BARS]
/// bin 边界在程序运行期间固定不变，无需每帧 powf。
static BIN_RANGES: OnceLock<[(usize, usize); SPECTRUM_BARS]> = OnceLock::new();

fn bin_ranges() -> &'static [(usize, usize); SPECTRUM_BARS] {
    BIN_RANGES.get_or_init(|| {
        let usable = OSCILLOSCOPE_SIZE / 2;
        let mut ranges = [(0usize, 1usize); SPECTRUM_BARS];
        for i in 0..SPECTRUM_BARS {
            let ratio = i as f32 / SPECTRUM_BARS as f32;
            let start = (ratio.powf(1.5) * usable as f32).floor() as usize + 1;
            let next_ratio = (i + 1) as f32 / SPECTRUM_BARS as f32;
            let end = (next_ratio.powf(1.5) * usable as f32).floor() as usize + 1;
            ranges[i] = (start, end.min(usable).max(start + 1));
        }
        ranges
    })
}

// ---- thread_local 可复用状态 ----

thread_local! {
    /// FFT 输入缓冲区（复用，避免每帧 Vec 分配）
    static FFT_INPUT: RefCell<Vec<Complex<f32>>> =
        RefCell::new(vec![Complex::new(0.0, 0.0); OSCILLOSCOPE_SIZE]);

    /// 平滑后的柱高（上升立即响应，下降指数衰减）
    static SMOOTHED: RefCell<[f32; SPECTRUM_BARS]> =
        RefCell::new([0.0; SPECTRUM_BARS]);

    /// Peak Hold 峰值高度
    static PEAKS: RefCell<[f32; SPECTRUM_BARS]> =
        RefCell::new([0.0; SPECTRUM_BARS]);

    /// Peak Hold 延迟计数器（帧数）：峰值被刷新时重置，每帧递减，
    /// 归零后峰值开始下落。
    static PEAK_HOLD: RefCell<[u32; SPECTRUM_BARS]> =
        RefCell::new([0u32; SPECTRUM_BARS]);
}

// ---- 平滑参数 ----

/// 下降衰减系数：每帧保留旧值的比例。
/// 0.85 在 30fps 下约 1 秒衰减到 1%，有自然拖尾但不拖沓。
const DECAY: f32 = 0.85;

/// Peak Hold 悬停帧数（30fps 下 15 帧 ≈ 0.5s）
const PEAK_HOLD_FRAMES: u32 = 15;

/// Peak Hold 下落速度（每帧减少的高度比例）
const PEAK_FALL_RATE: f32 = 0.025;

/// 频谱模式：FFT → 32 根柱状图 + Peak Hold
pub fn render_spectrum(
    api: &HostRenderApi,
    target: *const HostTarget,
    area: &[f32; 4],
    ps: &PlaybackSnapshot,
    _dpi_scale: f32,
) {
    let fill_rect = match api.fill_rect {
        Some(f) => f,
        None => return,
    };

    let window = hann_window();
    let plan = fft_plan();
    let ranges = bin_ranges();

    // 复用 thread_local 缓冲区，避免每帧堆分配
    FFT_INPUT.with(|buf| {
        let mut input = buf.borrow_mut();
        for i in 0..OSCILLOSCOPE_SIZE {
            let idx = (ps.osc_head + i) % OSCILLOSCOPE_SIZE;
            input[i] = Complex::new(ps.oscilloscope[idx] * window[i], 0.0);
        }
        plan.process(&mut input);

        let [l, _t, r, b] = *area;
        let w = r - l;
        let h = b - area[1];
        let bar_w = w / SPECTRUM_BARS as f32;
        let gap = 1.0_f32.max(bar_w * 0.15);

        // 取 thread_local 平滑缓冲
        SMOOTHED.with(|sm| {
            PEAKS.with(|pk| {
                PEAK_HOLD.with(|ph| {
                    let mut smoothed = sm.borrow_mut();
                    let mut peaks = pk.borrow_mut();
                    let mut hold = ph.borrow_mut();

                    for i in 0..SPECTRUM_BARS {
                        let (bin_start, bin_end) = ranges[i];

                        // 频段聚合用 max：保留高频段峰值
                        let mut max_mag = 0.0f32;
                        for j in bin_start..bin_end {
                            let mag = input[j].norm();
                            if mag > max_mag {
                                max_mag = mag;
                            }
                        }
                        // ×2 补偿 Hann 窗能量损失，÷N 归一化
                        let magnitude = max_mag * (2.0 / OSCILLOSCOPE_SIZE as f32);

                        // dB 标度，动态范围 -60dB
                        let db = if magnitude > 1e-7 {
                            20.0 * magnitude.log10()
                        } else {
                            -60.0
                        };
                        let level = ((db + 60.0) / 60.0).clamp(0.0, 1.0);

                        // 非对称时间平滑
                        let old = smoothed[i];
                        let sm_val = if level > old {
                            level
                        } else {
                            old * DECAY + level * (1.0 - DECAY)
                        };
                        smoothed[i] = sm_val;

                        // Peak Hold 逻辑
                        if sm_val >= peaks[i] {
                            // 新峰值：立即更新，重置悬停计数器
                            peaks[i] = sm_val;
                            hold[i] = PEAK_HOLD_FRAMES;
                        } else if hold[i] > 0 {
                            // 悬停期：峰值保持不变
                            hold[i] -= 1;
                        } else {
                            // 下落期：匀速衰减
                            peaks[i] = (peaks[i] - PEAK_FALL_RATE).max(0.0);
                        }

                        let bar_h = sm_val * h;
                        let bar_l = l + bar_w * i as f32 + gap / 2.0;
                        let bar_r = l + bar_w * (i + 1) as f32 - gap / 2.0;

                        // 画柱子
                        if bar_h >= 1.0 {
                            let rect = [bar_l, b - bar_h, bar_r, b];
                            fill_rect(target, rect.as_ptr(), COLOR_HIGHLIGHT);
                        }

                        // 画 Peak Hold 小横线（2px 高）
                        let peak_h = peaks[i] * h;
                        if peak_h >= 2.0 {
                            let peak_top = b - peak_h;
                            let rect = [bar_l, peak_top, bar_r, peak_top + 2.0];
                            fill_rect(target, rect.as_ptr(), COLOR_PEAK);
                        }
                    }
                });
            });
        });
    });
}
