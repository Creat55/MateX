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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use cpal::SampleFormat;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// 音频回调目标采样率：优先 48000 Hz（专业音频标准），兜底 44100 Hz。
/// 避免 with_max_sample_rate 触发 192kHz/384kHz 的极端回调频率，
/// 那会导致每秒数百上千次回调，引发严重锁争用和 CPU 占用。
const TARGET_SAMPLE_RATE: u32 = 48000;
const FALLBACK_SAMPLE_RATE: u32 = 44100;

/// 示波器 ring buffer 大小（采样数）
pub const OSCILLOSCOPE_SIZE: usize = 1024;

/// 支持的音频文件扩展名
pub const SUPPORTED_EXTS: &[&str] = &["mp3", "wav", "flac", "ogg", "oga"];

/// 共享播放状态（音频线程写，渲染线程读）
pub struct PlaybackState {
    /// 预解码的完整 PCM（单声道 f32，已重采样到 sample_rate）。
    /// 用 Arc 共享：音频回调短暂锁住拷贝 Arc（廉价的引用计数递增），
    /// 然后无锁读取 PCM 数据，大幅缩短锁持有时间。
    pub pcm_data: Arc<Vec<f32>>,
    /// 当前播放位置（采样索引）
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
    /// 当前曲目文件名（不含扩展名）
    pub current_title: String,
    /// 当前曲目总时长（秒）
    pub duration_sec: f64,
    /// 曲目播放完毕标志（timer thread 检查并触发切歌）
    pub track_ended: bool,
    /// 示波器 ring buffer
    pub oscilloscope: Vec<f32>,
    /// ring buffer 写入头
    pub osc_head: usize,
}

impl PlaybackState {
    fn new() -> Self {
        Self {
            pcm_data: Arc::new(Vec::new()),
            cursor: 0,
            sample_rate: 44100,
            is_playing: false,
            is_loading: false,
            volume: 0.8,
            current_title: String::new(),
            duration_sec: 0.0,
            track_ended: false,
            oscilloscope: vec![0.0; OSCILLOSCOPE_SIZE],
            osc_head: 0,
        }
    }

    /// 当前播放位置（秒）
    pub fn position_sec(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.cursor as f64 / self.sample_rate as f64
        }
    }
}

/// 音频引擎：管理 cpal Stream 生命周期 + 共享播放状态
pub struct AudioEngine {
    state: Arc<Mutex<PlaybackState>>,
    shutdown: Arc<AtomicBool>,
    audio_thread: Option<thread::JoinHandle<()>>,
}

impl AudioEngine {
    /// 创建引擎并启动音频线程。返回 None 表示音频设备不可用。
    pub fn new() -> Option<Self> {
        let state = Arc::new(Mutex::new(PlaybackState::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let state_clone = Arc::clone(&state);
        let shutdown_clone = Arc::clone(&shutdown);
        let handle = thread::Builder::new()
            .name("music-player-audio".into())
            .spawn(move || audio_thread_main(state_clone, shutdown_clone))
            .ok()?;

        Some(Self {
            state,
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

fn audio_thread_main(state: Arc<Mutex<PlaybackState>>, shutdown: Arc<AtomicBool>) {
    let host = cpal::default_host();
    let device = match host.default_output_device() {
        Some(d) => d,
        None => {
            eprintln!("[music_player] 无可用音频输出设备");
            return;
        }
    };

    // 选择 f32 格式的配置；若设备不支持 f32 则取第一个可用配置
    let configs: Vec<_> = match device.supported_output_configs() {
        Ok(c) => c.collect(),
        Err(e) => {
            eprintln!("[music_player] 获取音频配置失败: {:?}", e);
            return;
        }
    };
    let config = match configs
        .iter()
        .find(|c| c.sample_format() == SampleFormat::F32)
        .or_else(|| configs.first())
        .map(|c| {
            // 选择合理采样率，避免 with_max_sample_rate 触发 192kHz/384kHz 的
            // 极端回调频率（每秒数百上千次回调 → 严重锁争用 + CPU 占用）。
            // 优先 48000（专业音频标准），其次 44100（CD 音质），
            // 兜底用 min_sample_rate（保证最低回调频率）。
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
        })
    {
        Some(c) => c,
        None => {
            eprintln!("[music_player] 无可用音频配置");
            return;
        }
    };

    let sample_rate = config.sample_rate().0;
    let channels = config.channels() as usize;

    // 把采样率写入共享状态（解码时重采样到此值）
    state.lock().unwrap().sample_rate = sample_rate;

    let state_for_callback = Arc::clone(&state);
    let stream = device.build_output_stream(
        &config.into(),
        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
            audio_callback(data, channels, &state_for_callback);
        },
        |err| eprintln!("[music_player] 音频流错误: {:?}", err),
        None, // buffer_size: None = 使用默认
    );

    let stream = match stream {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[music_player] 创建音频流失败: {:?}", e);
            return;
        }
    };

    if let Err(e) = stream.play() {
        eprintln!("[music_player] 启动音频流失败: {:?}", e);
        return;
    }

    // 保持 stream alive 直到收到 shutdown 信号
    while !shutdown.load(Ordering::Relaxed) {
        thread::sleep(std::time::Duration::from_millis(100));
    }
    // stream 在此 Drop
}

/// cpal 音频回调：从 pcm_data 填充输出缓冲。
///
/// 锁优化：回调分两段加锁，中间的 data 填充循环无锁执行。
///   1. 短暂锁住：拷贝控制参数 + Arc::clone(pcm_data)（仅引用计数递增，廉价）
///   2. 无锁：遍历 data 填充音频样本（主要耗时）
///   3. 短暂锁住：写回 cursor / track_ended / 示波器 ring buffer
///
/// 这样将锁持有时间从 O(data.len()) 缩短到 O(1) + O(写入样本数)，
/// 大幅减少与 driver/render 线程的锁争用。
fn audio_callback(data: &mut [f32], channels: usize, state: &Arc<Mutex<PlaybackState>>) {
    // ---- 第一段锁：拷贝控制参数 + Arc 引用 ----
    let (is_playing, is_loading, volume, cursor_start, pcm) = {
        let s = state.lock().unwrap();
        (
            s.is_playing,
            s.is_loading,
            s.volume,
            s.cursor,
            Arc::clone(&s.pcm_data),
        )
    };

    // 加载中 / 未播放 / 无数据 → 静音
    if is_loading || !is_playing || pcm.is_empty() {
        data.fill(0.0);
        return;
    }

    // ---- 无锁段：填充 data（主要耗时）----
    let mut cursor = cursor_start;
    let mut ended = false;

    for frame in data.chunks_mut(channels) {
        if cursor < pcm.len() {
            let sample = pcm[cursor] * volume;
            frame.fill(sample);
            cursor += 1;
        } else {
            // 曲目结束
            ended = true;
            frame.fill(0.0);
        }
    }

    // ---- 第二段锁：写回状态 + 示波器 ----
    {
        let mut s = state.lock().unwrap();
        // 防止写回时 pcm_data 已被 loader 替换（切歌）：若已替换则丢弃本次写回
        if Arc::ptr_eq(&s.pcm_data, &pcm) {
            s.cursor = cursor;
            if ended {
                s.track_ended = true;
                s.is_playing = false;
            }
            // 示波器：写入本次播放的样本（不含结束后静音帧）
            let write_end = if ended { pcm.len() } else { cursor };
            let mut head = s.osc_head;
            for i in cursor_start..write_end {
                s.oscilloscope[head] = pcm[i] * volume;
                head = (head + 1) % OSCILLOSCOPE_SIZE;
            }
            s.osc_head = head;
        }
    }
}

// =====================================================================
//  文件解码（symphonia）
// =====================================================================

/// 解码音频文件为单声道 f32 PCM，并重采样到 target_sample_rate。
/// 返回 (pcm_data, title, duration_sec)。
pub fn decode_file(path: &Path, target_sample_rate: u32) -> Option<(Vec<f32>, String, f64)> {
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

    // 预分配 PCM 容量：按 MP3 最高比特率 320kbps（40KB/s）估算单声道样本数。
    // 估算公式：file_size_bytes / 40000 * target_sample_rate
    // 实际文件通常低于 320kbps，预估略大有富余，避免 realloc 但不多占太多内存。
    let estimated_samples = if file_size > 0 {
        ((file_size as f64 / 40000.0) * target_sample_rate as f64) as usize
    } else {
        0
    };
    let mut pcm = Vec::with_capacity(estimated_samples);
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match reader.next_packet() {
            Ok(p) => p,
            Err(_) => break, // EOF 或读取错误
        };
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(_) => continue, // 跳过损坏帧
        };

        if sample_buf.is_none() {
            sample_buf = Some(SampleBuffer::new(
                decoded.capacity() as u64,
                decoded.spec().clone(),
            ));
        }
        let sample_buf = sample_buf.as_mut().unwrap();
        // 如果当前帧比 sample_buf 容量大，重建更大的缓冲区
        let decoded_cap = decoded.capacity() as u64;
        if decoded_cap > sample_buf.capacity() as u64 {
            *sample_buf = SampleBuffer::new(decoded_cap, decoded.spec().clone());
        }
        sample_buf.copy_interleaved_ref(decoded);

        // interleaved [L, R, L, R, ...] → 混合为单声道
        let samples = sample_buf.samples();
        for chunk in samples.chunks(channels_count) {
            let avg = chunk.iter().sum::<f32>() / channels_count as f32;
            pcm.push(avg);
        }
    }

    // 重采样到目标采样率
    if source_sample_rate != target_sample_rate {
        pcm = resample_linear(&pcm, source_sample_rate, target_sample_rate);
    }

    let duration_sec = pcm.len() as f64 / target_sample_rate as f64;
    Some((pcm, title, duration_sec))
}

/// 线性插值重采样
fn resample_linear(input: &[f32], input_rate: u32, output_rate: u32) -> Vec<f32> {
    if input_rate == output_rate || input.is_empty() {
        return input.to_vec();
    }
    let ratio = output_rate as f64 / input_rate as f64;
    let output_len = (input.len() as f64 * ratio) as usize;
    let mut output = Vec::with_capacity(output_len);
    for i in 0..output_len {
        let src_pos = i as f64 / ratio;
        let src_idx = src_pos as usize;
        let frac = (src_pos - src_idx as f64) as f32;
        let s1 = input[src_idx];
        let s2 = if src_idx + 1 < input.len() {
            input[src_idx + 1]
        } else {
            0.0
        };
        output.push(s1 * (1.0 - frac) + s2 * frac);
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
