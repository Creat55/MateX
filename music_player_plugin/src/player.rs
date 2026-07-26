// =====================================================================
//  music_player_plugin/src/player.rs
//  ---------------------------------------------------------------------
//  音频播放引擎：cpal 输出流 + symphonia 解码 + 线性重采样。
//
//  线程模型：
//    1. Audio Thread（专用线程）：持有 cpal::Stream，保持 alive。
//       Stream 的 data_callback 从 PlaybackState.pcm_data 读取填充输出。
//    2. Main Thread：插件导出函数（fetch/render/keyboard_hook 等）。
//    3. Loader（临时线程）：切歌时 spawn，解码新文件后更新 PlaybackState。
//
//  cpal Stream 必须在创建它的线程中 Drop，所以用独立线程持有。
//  所有播放控制（play/pause/volume）通过 Mutex 直接操作 PlaybackState，
//  音频回调下次执行时自动生效。
// =====================================================================

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use cpal::SampleFormat;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// 音频回调目标采样率：优先 44100 Hz（CD 音质，大多数音乐的原始采样率），
/// 兜底 48000 Hz（专业音频标准）。
/// 选择 44100 的原因：避免对 CD 音质文件做 44.1k→48k 重采样（线性插值会引入高频损失）。
/// 48kHz 的 Hi-Res 文件会被线性重采样到 44.1kHz（轻微损失），但 CD 音质完全无损。
const TARGET_SAMPLE_RATE: u32 = 44100;
const FALLBACK_SAMPLE_RATE: u32 = 48000;

/// 示波器 ring buffer 大小（采样数）
pub const OSCILLOSCOPE_SIZE: usize = 1024;

/// 支持的音频文件扩展名
pub const SUPPORTED_EXTS: &[&str] = &["mp3", "wav", "flac", "ogg", "oga", "m4a"];

/// 共享播放状态（音频线程写，渲染线程读）
pub struct PlaybackState {
    /// 预解码的完整 PCM（交错立体声 f32，按 source_channels 排列）。
    /// 用 Arc 共享：音频回调短暂锁住拷贝 Arc（廉价的引用计数递增），
    /// 然后无锁读取 PCM 数据，大幅缩短锁持有时间。
    pub pcm_data: Arc<Vec<f32>>,
    /// 源文件声道数（1=单声道，2=立体声）
    pub source_channels: usize,
    /// 当前播放位置（采样索引，按"帧"计数，1 帧 = source_channels 个样本）
    pub cursor: usize,
    /// 输出设备采样率
    pub sample_rate: u32,
    /// 是否正在播放
    pub is_playing: bool,
    /// 是否正在加载新曲目（loader 线程解码中）。
    /// 加载期间音频回调静音输出，但 tile 保持可见（is_playing || is_loading）。
    pub is_loading: bool,
    /// 音量 [0.0, 1.0]
    pub volume: f32,
    /// 当前有效音量（向 volume 逼近的斜坡值）。
    /// 播放时从 0 渐入到 volume，暂停时从 volume 渐出到 0，
    /// 避免波形突变产生 click 噪声。切歌时重置为 0 实现淡入。
    pub ramp_volume: f32,
    /// 当前曲目文件名（不含扩展名）
    pub current_title: String,
    /// 当前曲目总时长（秒）
    pub duration_sec: f64,
    /// 曲目播放完毕标志（timer thread 检查并触发切歌）
    pub track_ended: bool,
    /// 示波器 ring buffer（混合单声道 (L+R)*0.5，行业标准做法）
    pub oscilloscope: Vec<f32>,
    /// ring buffer 写入头
    pub osc_head: usize,
}

impl PlaybackState {
    fn new() -> Self {
        Self {
            pcm_data: Arc::new(Vec::new()),
            source_channels: 1,
            cursor: 0,
            sample_rate: 44100,
            is_playing: false,
            is_loading: false,
            volume: 0.8,
            ramp_volume: 0.0,
            current_title: String::new(),
            duration_sec: 0.0,
            track_ended: false,
            oscilloscope: vec![0.0; OSCILLOSCOPE_SIZE],
            osc_head: 0,
        }
    }

    /// 当前播放位置（秒）
    pub fn position_sec(&self) -> f64 {
        if self.sample_rate == 0 || self.source_channels == 0 {
            0.0
        } else {
            // cursor 是帧索引（每帧 source_channels 个样本）
            self.cursor as f64 / self.sample_rate as f64
        }
    }
}

/// 音频引擎：管理 cpal Stream 生命周期 + 共享播放状态
pub struct AudioEngine {
    state: Arc<Mutex<PlaybackState>>,
    /// 心跳时间戳：audio_callback 每次调用更新，保活循环检测 stream 是否失效用。
    /// 独立于 state 的 Mutex，避免 callback 每次都加锁。
    /// 字段仅在 audio_thread 内部使用，保留在 struct 中是为了延长生命周期到引擎关闭。
    #[allow(dead_code)]
    heartbeat: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    audio_thread: Option<thread::JoinHandle<()>>,
}

impl AudioEngine {
    /// 创建引擎并启动音频线程。返回 None 表示音频设备不可用。
    pub fn new() -> Option<Self> {
        let state = Arc::new(Mutex::new(PlaybackState::new()));
        let heartbeat = Arc::new(AtomicU64::new(now_ms()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let state_clone = Arc::clone(&state);
        let heartbeat_clone = Arc::clone(&heartbeat);
        let shutdown_clone = Arc::clone(&shutdown);
        let handle = thread::Builder::new()
            .name("music-player-audio".into())
            .spawn(move || audio_thread_main(state_clone, heartbeat_clone, shutdown_clone))
            .ok()?;

        Some(Self {
            state,
            heartbeat,
            shutdown,
            audio_thread: Some(handle),
        })
    }

    /// 共享播放状态引用
    pub fn state(&self) -> &Arc<Mutex<PlaybackState>> {
        &self.state
    }

    /// 停止引擎：通知音频线程退出并 join（Stream 在线程内 Drop）
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.audio_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// =====================================================================
//  音频线程
// =====================================================================

/// stream 重建失败后的重试间隔（避免 busy loop 占满 CPU）。
const STREAM_RETRY_INTERVAL_MS: u64 = 1000;

/// 心跳超时阈值：若 audio_callback 超过此时间未被调用，认为 stream 已失效。
/// 用于检测系统睡眠/设备拔插后 WASAPI session 被系统暂停但未触发错误回调的情况。
/// 正常播放时 callback 每 ~10ms 调用一次，2 秒未调用必然异常。
const STREAM_HEARTBEAT_TIMEOUT_MS: u64 = 2000;

/// 切换系统睡眠阻止策略。
///
/// 播放时调用 `prevent=true`：阻止系统进入睡眠（但允许息屏），
/// 这样音乐播放不会因系统睡眠而中断，与正规播放器行为一致。
/// 暂停/停止时调用 `prevent=false`：恢复正常电源策略，允许系统省电睡眠。
///
/// `SetThreadExecutionState` 是线程绑定的：状态仅在调用线程有效，
/// 所以放在长期运行的 audio_thread 中管理，而非各播放控制入口。
#[cfg(windows)]
fn set_sleep_prevention(prevent: bool) {
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
    };
    unsafe {
        if prevent {
            // ES_CONTINUOUS：状态持续生效直到再次调用清除。
            // ES_SYSTEM_REQUIRED：阻止系统进入睡眠（不阻止息屏）。
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        } else {
            // 仅 ES_CONTINUOUS：清除之前的阻止标志，恢复正常电源策略。
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

#[cfg(not(windows))]
fn set_sleep_prevention(_prevent: bool) {}

/// 单调时钟毫秒时间戳（用于心跳检测，不依赖 SystemTime）
fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_millis() as u64
}

/// 创建并启动 cpal 输出流。
///
/// 抽取为独立函数：首次创建与休眠恢复后重建共用同一逻辑。
///
/// 返回 (stream, sample_rate, channels)。失败时返回 None 并打印日志。
/// `stream_error` 用于错误回调：cpal 在 stream 失效（如设备拔插、WASAPI session
/// 断开）时会调用此回调，设置标志后保活循环会触发重建。
fn build_and_start_stream(
    state: &Arc<Mutex<PlaybackState>>,
    heartbeat: &Arc<AtomicU64>,
    stream_error: &Arc<AtomicBool>,
) -> Option<(cpal::Stream, u32, usize)> {
    let host = cpal::default_host();
    let device = host.default_output_device()?;

    // 选择 f32 格式的配置；若设备不支持 f32 则取第一个可用配置
    let configs: Vec<_> = device.supported_output_configs().ok()?.collect();
    let config = configs
        .iter()
        .find(|c| c.sample_format() == SampleFormat::F32)
        .or_else(|| configs.first())
        .map(|c| {
            // 优先 CD 音质 44100（大多数音乐源采样率，避免重采样），
            // 其次 48000（专业音频），兜底用设备最低采样率。
            // 不用 with_max_sample_rate：避免 192k/384k 触发高频回调导致 CPU 占用。
            let target = if c.min_sample_rate().0 <= TARGET_SAMPLE_RATE
                && c.max_sample_rate().0 >= TARGET_SAMPLE_RATE
            {
                cpal::SampleRate(TARGET_SAMPLE_RATE)
            } else if c.min_sample_rate().0 <= FALLBACK_SAMPLE_RATE
                && c.max_sample_rate().0 >= FALLBACK_SAMPLE_RATE
            {
                cpal::SampleRate(FALLBACK_SAMPLE_RATE)
            } else {
                c.min_sample_rate()
            };
            c.with_sample_rate(target)
        })?;

    let sample_rate = config.sample_rate().0;
    let channels = config.channels() as usize;

    // 把采样率写入共享状态（解码时重采样到此值）
    state.lock().unwrap().sample_rate = sample_rate;

    let state_for_callback = Arc::clone(state);
    let heartbeat_for_callback = Arc::clone(heartbeat);
    let err_flag = Arc::clone(stream_error);
    let stream = device.build_output_stream(
        &config.into(),
        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
            // 更新心跳：保活循环据此判断 stream 是否还在工作
            heartbeat_for_callback.store(now_ms(), Ordering::Relaxed);
            audio_callback(data, channels, &state_for_callback);
        },
        move |err| {
            // 设备失效（拔插/WASAPI session 断开）时设置标志，
            // 保活循环检测后会重建 stream。
            eprintln!("[music_player] 音频流错误: {:?}", err);
            err_flag.store(true, Ordering::Relaxed);
        },
        None, // buffer_size: None = 使用默认
    );

    let stream = match stream {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[music_player] 创建音频流失败: {:?}", e);
            return None;
        }
    };

    if let Err(e) = stream.play() {
        eprintln!("[music_player] 启动音频流失败: {:?}", e);
        return None;
    }

    Some((stream, sample_rate, channels))
}

fn audio_thread_main(
    state: Arc<Mutex<PlaybackState>>,
    heartbeat: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
) {
    // stream 错误标志：cpal 错误回调设置，保活循环检测后重建 stream。
    // 解决系统睡眠/设备拔插后 WASAPI session 失效导致音频卡死的问题。
    let stream_error = Arc::new(AtomicBool::new(false));

    // 用 Option 包装：重建时 take() 旧 stream 显式 drop，再放回新 stream。
    // 避免 drop 后 use of moved value 编译错误。
    let mut stream: Option<cpal::Stream> = match build_and_start_stream(&state, &heartbeat, &stream_error) {
        Some((s, _, _)) => Some(s),
        None => return, // 首次启动失败：无设备或配置不可用，直接退出
    };

    // 保活循环：检测 shutdown、stream_error 和心跳超时，失效时重建 stream。
    // cpal Stream 必须在创建它的线程 Drop，所以重建（drop 旧 + 建新）都在此线程内完成。
    //
    // 两层防御机制：
    //   1. 事前预防：播放时调用 SetThreadExecutionState 阻止系统睡眠，
    //      息屏不受影响，音频正常播放。这是正规播放器的做法。
    //   2. 事后补救：心跳检测 + stream_error 检测，在 stream 意外失效时重建。
    //
    // 两种失效场景（仅在预防失效时触发，如设备拔插）：
    //   1. stream_error 被设置：cpal 错误回调（设备拔插/WASAPI session 显式断开）
    //   2. 心跳超时：audio_callback 超过 2 秒未调用
    //
    // 心跳检测不限于 is_playing：暂停时 callback 仍在运行（输出静音）并更新心跳。
    // 若 stream 在暂停时失效，保活循环会立即重建，用户按播放时音频可立刻恢复。

    // 电源管理状态跟踪：播放时阻止系统睡眠，暂停时恢复。
    // SetThreadExecutionState 是线程绑定的，必须在同一线程 set/clear，
    // 所以集中在此线程管理，而非各播放控制入口（toggle/loader/reset）。
    let mut prev_playing = false;

    while !shutdown.load(Ordering::Relaxed) {
        thread::sleep(std::time::Duration::from_millis(100));

        // 播放状态变化时切换电源策略：播放→阻止睡眠，暂停→恢复省电
        let now_playing = state.lock().unwrap().is_playing;
        if now_playing != prev_playing {
            set_sleep_prevention(now_playing);
            prev_playing = now_playing;
        }

        // 心跳超时检测：callback 无论播放/暂停都会更新心跳，
        // 超时意味着 stream 已失效（设备断开等）。
        let need_rebuild_by_heartbeat = {
            let last = heartbeat.load(Ordering::Relaxed);
            let now = now_ms();
            // 首次启动后心跳可能还是 0，给一次宽限：仅在 last > 0 且超时时触发
            last > 0 && now.saturating_sub(last) > STREAM_HEARTBEAT_TIMEOUT_MS
        };

        if stream_error.load(Ordering::Relaxed) || need_rebuild_by_heartbeat {
            if need_rebuild_by_heartbeat {
                eprintln!("[music_player] 心跳超时（callback 长时间未调用），尝试重建 stream...");
            } else {
                eprintln!("[music_player] 检测到 stream 失效，尝试重建...");
            }
            // 先 drop 旧 stream（释放 WASAPI 资源），再尝试重建
            drop(stream.take());
            stream_error.store(false, Ordering::Relaxed);
            // 重置心跳，避免重建后立即又触发超时
            heartbeat.store(now_ms(), Ordering::Relaxed);

            // 重建可能失败（设备仍忙/未恢复），失败则等待后重试，避免 busy loop
            while !shutdown.load(Ordering::Relaxed) {
                if let Some((s, _, _)) = build_and_start_stream(&state, &heartbeat, &stream_error) {
                    stream = Some(s);
                    eprintln!("[music_player] stream 重建成功");
                    break;
                }
                eprintln!("[music_player] stream 重建失败，{}ms 后重试", STREAM_RETRY_INTERVAL_MS);
                thread::sleep(std::time::Duration::from_millis(STREAM_RETRY_INTERVAL_MS));
            }
        }
    }
    // 线程退出前恢复电源策略（允许系统正常睡眠）
    set_sleep_prevention(false);
    // stream 在此 Drop（离开作用域自动 drop Option 内的 Stream）
}

/// cpal 音频回调：从 pcm_data 填充输出缓冲。
///
/// 锁优化：回调分两段加锁，中间的 data 填充循环无锁执行。
///   1. 短暂锁住：拷贝控制参数 + Arc::clone(pcm_data)（仅引用计数递增，廉价）
///   2. 无锁：遍历 data 填充音频样本（主要耗时）
///   3. 短暂锁住：写回 cursor / ramp_volume / track_ended / 示波器 ring buffer
///
/// 音量斜坡（防 click）：
///   播放/暂停切换时，ramp_volume 在 0 与 volume 之间线性过渡（约 6ms），
///   避免波形突变产生可闻的 click/pop 噪声。切歌时 loader 将 ramp_volume 重置为 0，
///   新曲目从静音渐入。
///
/// 立体声保留：pcm_data 是交错立体声 [L,R,L,R,...]，按源文件 source_channels 排列。
/// 输出按 cpal 设备的 channels 填充：
///   - src=2, out=2：直接复制 L/R（完全无损）
///   - src=1, out=2：单声道复制到左右（upmix）
///   - src=2, out=1：左右混合为单声道（downmix，(L+R)*0.5）
///   - out>2：前两声道用 L/R，其余静音（兼容 5.1 等）
///
/// cursor 语义：帧索引（1 帧 = source_channels 个样本），与声道数解耦。
fn audio_callback(data: &mut [f32], out_channels: usize, state: &Arc<Mutex<PlaybackState>>) {
    // ---- 第一段锁：拷贝控制参数 + Arc 引用 ----
    let (is_playing, is_loading, volume, cursor_start, pcm, src_channels, mut ramp_vol) = {
        let s = state.lock().unwrap();
        (
            s.is_playing,
            s.is_loading,
            s.volume,
            s.cursor,
            Arc::clone(&s.pcm_data),
            s.source_channels,
            s.ramp_volume,
        )
    };

    // 目标音量：播放中且有数据 = volume，否则 0（淡出/静音）
    let has_audio = is_playing && !is_loading && !pcm.is_empty() && src_channels != 0;
    let target_vol = if has_audio { volume } else { 0.0 };

    // 快速路径：目标为 0 且斜坡已到底 → 直接静音（暂停稳态的常见情况）
    if target_vol == 0.0 && ramp_vol == 0.0 {
        data.fill(0.0);
        return;
    }

    // ---- 无锁段：填充 data（主要耗时）----
    let total_frames = if src_channels != 0 {
        pcm.len() / src_channels
    } else {
        0
    };
    let mut cursor = cursor_start; // 帧索引
    let mut ended = false;
    // 每采样斜坡步进：256 采样 ≈ 6ms@44100Hz，足够平滑避免 click
    let ramp_step = 1.0 / 256.0;

    for frame in data.chunks_mut(out_channels) {
        // 音量斜坡：向 target_vol 线性逼近
        if ramp_vol < target_vol {
            ramp_vol = (ramp_vol + ramp_step).min(target_vol);
        } else if ramp_vol > target_vol {
            ramp_vol = (ramp_vol - ramp_step).max(target_vol);
        }

        if cursor < total_frames && ramp_vol > 0.0 {
            let base = cursor * src_channels;
            let sample_l = pcm[base] * ramp_vol;
            let sample_r = if src_channels >= 2 {
                pcm[base + 1] * ramp_vol
            } else {
                sample_l
            };

            // 按输出声道填充
            if out_channels == 1 {
                // downmix：左右混合
                frame[0] = if src_channels >= 2 {
                    (sample_l + sample_r) * 0.5
                } else {
                    sample_l
                };
            } else {
                // out_channels >= 2：前两声道用 L/R，其余静音
                frame[0] = sample_l;
                frame[1] = sample_r;
                for ch in 2..out_channels {
                    frame[ch] = 0.0;
                }
            }
            cursor += 1;
        } else {
            // 曲目结束（cursor 超出范围）或淡出中（ramp_vol 已降到 0）
            if cursor >= total_frames && target_vol > 0.0 {
                ended = true;
            }
            frame.fill(0.0);
        }
    }

    // ---- 第二段锁：写回状态 + 示波器 ----
    {
        let mut s = state.lock().unwrap();
        // 防止写回时 pcm_data 已被 loader 替换（切歌）：若已替换则丢弃本次写回
        if Arc::ptr_eq(&s.pcm_data, &pcm) {
            s.cursor = cursor;
            s.ramp_volume = ramp_vol;
            if ended {
                s.track_ended = true;
                s.is_playing = false;
            }
            // 示波器：混合单声道 (L+R)*0.5 * volume，反映音乐本身能量（不随淡出衰减）
            let write_end = if ended { total_frames } else { cursor };
            let mut head = s.osc_head;
            for i in cursor_start..write_end {
                let base = i * src_channels;
                let mono = if src_channels >= 2 {
                    (pcm[base] + pcm[base + 1]) * 0.5
                } else {
                    pcm[base]
                };
                s.oscilloscope[head] = mono * volume;
                head = (head + 1) % OSCILLOSCOPE_SIZE;
            }
            s.osc_head = head;
        }
    }
}

// =====================================================================
//  文件解码（symphonia）
// =====================================================================

/// 解码音频文件为交错立体声 f32 PCM，并重采样到 target_sample_rate。
/// 返回 (pcm_data, channels, title, duration_sec)。
///
/// 立体声保留：不再混合为单声道，保留源文件的交错 [L,R,L,R,...] 排列。
/// 这样：
///   - 立体声音乐保留空间感（无损）
///   - 避免相位抵消（简单平均混合会损失某些频率）
///   - audio_callback 按设备声道数 upmix/downmix
pub fn decode_file(path: &Path, target_sample_rate: u32) -> Option<(Vec<f32>, usize, String, f64)> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    // 先取文件大小用于预分配 PCM 缓冲区，避免 Vec 从 0 增长的多次 realloc
    let file_size = std::fs::metadata(path).ok().map(|m| m.len()).unwrap_or(0);

    let file = std::fs::File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;

    let mut reader = probed.format;
    let track = reader
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)?;

    let source_sample_rate = track.codec_params.sample_rate?;
    let channels_count = track.codec_params.channels.map(|c| c.count()).unwrap_or(1);

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .ok()?;

    // 曲目标题：优先用文件名（不含扩展名）
    let title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("未知曲目")
        .to_string();

    // 预分配 PCM 容量（按 320kbps 估算，避免多次 realloc）
    let estimated_samples = if file_size > 0 {
        ((file_size as f64 / 40000.0) * target_sample_rate as f64 * channels_count as f64) as usize
    } else {
        0
    };
    let mut pcm: Vec<f32> = Vec::with_capacity(estimated_samples);
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match reader.next_packet() {
            Ok(p) => p,
            Err(_) => break, // EOF
        };
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(_) => continue, // 跳过损坏帧
        };

        // 复用 SampleBuffer，容量不足时重建
        if sample_buf.is_none()
            || decoded.capacity() as u64 > sample_buf.as_ref().unwrap().capacity() as u64
        {
            sample_buf = Some(SampleBuffer::new(
                decoded.capacity() as u64,
                decoded.spec().clone(),
            ));
        }
        let sample_buf = sample_buf.as_mut().unwrap();
        sample_buf.copy_interleaved_ref(decoded);

        // 交错 [L,R,L,R,...] 直接拷贝到 pcm，保留立体声（无损）
        pcm.extend_from_slice(sample_buf.samples());
    }

    // 重采样到目标采样率（按声道分别处理交错 PCM）
    if source_sample_rate != target_sample_rate {
        pcm = resample_linear_interleaved(&pcm, channels_count, source_sample_rate, target_sample_rate);
    }

    let duration_sec = (pcm.len() / channels_count) as f64 / target_sample_rate as f64;
    Some((pcm, channels_count, title, duration_sec))
}

/// 线性插值重采样（支持交错多声道 PCM）
///
/// 对每个声道独立做线性插值，保留声道隔离。
/// 线性插值在奈奎斯特频率附近有高频滚降，对 44.1k↔48k 转换失真约 -40dB，不可闻。
fn resample_linear_interleaved(
    input: &[f32],
    channels: usize,
    input_rate: u32,
    output_rate: u32,
) -> Vec<f32> {
    if input_rate == output_rate || input.is_empty() || channels == 0 {
        return input.to_vec();
    }
    let input_frames = input.len() / channels;
    let ratio = output_rate as f64 / input_rate as f64;
    let output_frames = (input_frames as f64 * ratio) as usize;
    let mut output = Vec::with_capacity(output_frames * channels);

    for i in 0..output_frames {
        let src_pos = i as f64 / ratio;
        let src_idx = src_pos as usize;
        let frac = (src_pos - src_idx as f64) as f32;
        let next_idx = (src_idx + 1).min(input_frames - 1);

        for ch in 0..channels {
            let s1 = input[src_idx * channels + ch];
            let s2 = input[next_idx * channels + ch];
            output.push(s1 * (1.0 - frac) + s2 * frac);
        }
    }
    output
}

/// 扫描目录下的音频文件，返回排序后的路径列表
pub fn scan_music_dir(dir: &str, recursive: bool) -> Vec<std::path::PathBuf> {
    let path = Path::new(dir);
    if !path.is_dir() {
        return Vec::new();
    }

    let mut files = Vec::new();
    collect_audio_files(path, recursive, &mut files);
    files.sort();
    files
}

fn collect_audio_files(dir: &Path, recursive: bool, out: &mut Vec<std::path::PathBuf>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() && recursive {
            collect_audio_files(&p, recursive, out);
            continue;
        }
        if let Some(ext) = p.extension().and_then(|x| x.to_str()) {
            if SUPPORTED_EXTS.contains(&ext.to_lowercase().as_str()) {
                out.push(p);
            }
        }
    }
}
