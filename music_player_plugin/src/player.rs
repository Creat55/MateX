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

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;

/// 示波器 ring buffer 大小（采样数）
pub const OSCILLOSCOPE_SIZE: usize = 1024;

/// 支持的音频文件扩展名
pub const SUPPORTED_EXTS: &[&str] = &["mp3", "wav", "flac", "ogg", "oga"];

/// 共享播放状态（音频线程写，渲染线程读）
pub struct PlaybackState {
    /// 预解码的完整 PCM（单声道 f32，已重采样到 sample_rate）
    pub pcm_data: Vec<f32>,
    /// 当前播放位置（采样索引）
    pub cursor: usize,
    /// 输出设备采样率
    pub sample_rate: u32,
    /// 是否正在播放
    pub is_playing: bool,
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
            pcm_data: Vec::new(),
            cursor: 0,
            sample_rate: 44100,
            is_playing: false,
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
        .map(|c| c.with_max_sample_rate())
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

/// cpal 音频回调：从 pcm_data 填充输出缓冲
fn audio_callback(data: &mut [f32], channels: usize, state: &Arc<Mutex<PlaybackState>>) {
    let mut state = state.lock().unwrap();
    if !state.is_playing || state.pcm_data.is_empty() {
        // 静音填充
        data.fill(0.0);
        return;
    }

    for frame in data.chunks_mut(channels) {
        if state.cursor < state.pcm_data.len() {
            let sample = state.pcm_data[state.cursor] * state.volume;
            frame.fill(sample);

            // 更新示波器 ring buffer（先取 head 到局部变量，避免借用冲突）
            let head = state.osc_head;
            state.oscilloscope[head] = sample;
            state.osc_head = (head + 1) % OSCILLOSCOPE_SIZE;

            state.cursor += 1;
        } else {
            // 曲目结束
            state.track_ended = true;
            state.is_playing = false;
            frame.fill(0.0);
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
    use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .ok()?;

    let mut reader = probed.format;
    let track = reader
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)?;

    let source_sample_rate = track.codec_params.sample_rate?;
    let channels_count = track
        .codec_params
        .channels
        .map(|c| c.count())
        .unwrap_or(1);

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .ok()?;

    // 曲目标题：优先用文件名（不含扩展名）
    let title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("未知曲目")
        .to_string();

    let mut pcm = Vec::new();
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
            sample_buf = Some(SampleBuffer::new(decoded.capacity() as u64, decoded.spec().clone()));
        }
        let sample_buf = sample_buf.as_mut().unwrap();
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
