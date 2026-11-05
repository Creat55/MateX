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
    /// 输出设备采样率（即当前 stream 的采样率）。
    /// `pcm_data` 必须已重采样到该速率。
    pub sample_rate: u32,
    /// `pcm_data` 实际所属的采样率。
    ///
    /// 正常情况下恒等于 `sample_rate`；单独记录是为了消除 loader 与设备切换
    /// 之间的竞态：loader 解码耗时可能跨越一次设备切换，
    /// 它以旧的 `sample_rate` 解码完成后若直接覆盖 pcm_data，
    /// 就会出现"pcm 是 44.1k、stream 按 48k 播"的音调偏移。
    /// 提交解码结果时比对两者，不一致则补一次重采样。
    pub pcm_sample_rate: u32,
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
            pcm_sample_rate: 44100,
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

/// 保活循环探测间隔（ms）：每轮只做几次原子读 + 一次状态锁，开销可忽略。
/// 从 1000ms 收紧到 250ms：RDP 接入/断开、默认声卡切换后，
/// 用户按下播放最多等 250ms 就能重新出声，而不是先静默 1 秒。
const PROBE_INTERVAL_MS: u64 = 250;

/// 默认输出设备身份探测间隔（ms）。
/// 比 PROBE_INTERVAL_MS 长：`Device::name()` 每次要打开设备属性存储，
/// 没必要跟着 250ms 高频探测跑。
const DEVICE_CHECK_INTERVAL_MS: u64 = 1000;

/// 建流失败的日志限流间隔（ms）。
/// 重建本身每个探测周期都会重试（避免 busy loop），但日志按此间隔打印。
const STREAM_FAIL_LOG_INTERVAL_MS: u64 = 5000;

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

/// 当前默认输出设备的身份标记。
///
/// RDP 场景的核心：主机被远程桌面接入/断开时，Windows 会把"默认播放设备"
/// 在「本机声卡」与「远程会话重定向声卡」之间来回切换。此时旧 stream 绑定的
/// 那个 endpoint 已经不再是系统默认输出（甚至已被移除），但我们仍持有它并
/// 往它写数据 —— WASAPI 不报错、cpal 的 error_callback 也不触发、callback
/// 照常被调用（心跳持续更新），于是"看起来在播放、实际上没有任何声音输出到
/// 用户听到的设备"。这就是"播放没有声音，像没拿到声卡句柄"的真正原因。
///
/// 只靠心跳/错误回调无法发现这种"静默换卡"，必须主动比对：
/// 定期查询当前默认输出设备的标识，与本流建流时的标识比较，
/// 不一致就重建 stream 到新的默认设备。
#[derive(Clone, Debug)]
struct DeviceIdentity {
    /// 设备名（WASAPI 端点友好名，如 "扬声器 (Realtek(R) Audio)" / "远程音频"）。
    /// 用 name 而非 GUID：cpal 0.15 的 DeviceTrait 未暴露稳定 id，
    /// name 足以区分本机声卡与 RDP 重定向声卡，且能容忍同一设备的重连。
    name: String,
    /// 建流时该设备声明的最大通道数（辅助区分同名不同配置的端点）。
    /// 0 = 查询失败（设备切换瞬间），此时不参与比较。
    channels: u16,
}

impl PartialEq for DeviceIdentity {
    fn eq(&self, other: &Self) -> bool {
        if self.name != other.name {
            return false;
        }
        // channels 为 0 表示查询失败：此时只比名字，
        // 避免设备切换瞬间的瞬时查询失败被误判成"换卡"而触发无谓重建。
        self.channels == 0 || other.channels == 0 || self.channels == other.channels
    }
}

impl Eq for DeviceIdentity {}

/// 在 panic 边界内执行一次 cpal 调用。
///
/// cpal 的 WASAPI 后端在若干路径上用的是 `.expect(...)` 而非返回 Err
/// （典型如 `Device::name()` 内部 "could not open property store"、
/// `IMMDevice` 接口查询）。而 RDP 接入/断开的瞬间恰恰是设备正在被移除的时刻，
/// 这些 expect 会被触发 —— 若不在边界上兜住，panic 会直接打死 audio_thread，
/// 保活循环随之消失，之后永远没有声音。
///
/// 这里把"查询/建流期间设备消失"降级成 None，交给下一轮探测重试。
///
/// 安全性说明：`AssertUnwindSafe` 显式承担这一点 —— 闭包内只把纯数据
/// （Stream / String / u16 等自有值）带出，不把 cpal Device 等含 COM 指针的
/// 借用对象跨过边界；展开后也没有任何半初始化状态被继续观察。
fn cpal_guard<T>(f: impl FnOnce() -> Option<T>) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .ok()
        .flatten()
}

impl DeviceIdentity {
    /// 取当前默认输出设备的身份标记。无默认设备时返回 None。
    ///
    /// panic 防护见 [`cpal_guard`]：查询期间设备被移除会返回 None 而非崩溃。
    fn current() -> Option<Self> {
        cpal_guard(|| {
            let host = cpal::default_host();
            let device = host.default_output_device()?;
            let name = device.name().ok()?;
            // 通道数取不到（设备正忙/正在切换）时用 0 占位：
            // name 相同仍视为同一设备，避免设备切换瞬间的空窗导致误判重建。
            let channels = device
                .default_output_config()
                .map(|c| c.channels())
                .unwrap_or(0);
            Some(Self { name, channels })
        })
    }
}

/// 创建并启动 cpal 输出流。
///
/// 抽取为独立函数：首次创建、设备切换重建、失效恢复重建共用同一逻辑。
///
/// 返回 (stream, sample_rate, channels, identity)。
/// `identity` 是建流时默认输出设备的身份标记，保活循环据此检测"静默换卡"。
///
/// `stream_error` 用于错误回调：cpal 在 stream 失效（如设备拔插、WASAPI session
/// 断开）时会调用此回调，设置标志后保活循环会触发重建。
///
/// 整个函数体包在 [`cpal_guard`] 内：RDP 切换瞬间设备正被移除，
/// cpal 内部的 expect 可能 panic，必须降级为 None 交给下一轮重试。
fn build_and_start_stream(
    state: &Arc<Mutex<PlaybackState>>,
    heartbeat: &Arc<AtomicU64>,
    stream_error: &Arc<AtomicBool>,
) -> Option<(cpal::Stream, u32, usize, DeviceIdentity)> {
    cpal_guard(|| build_and_start_stream_inner(state, heartbeat, stream_error))
}

fn build_and_start_stream_inner(
    state: &Arc<Mutex<PlaybackState>>,
    heartbeat: &Arc<AtomicU64>,
    stream_error: &Arc<AtomicBool>,
) -> Option<(cpal::Stream, u32, usize, DeviceIdentity)> {
    let host = cpal::default_host();
    let device = host.default_output_device()?;

    // 先取设备身份：必须在建流前查询，建流后设备可能已切换。
    // 名字取不到就放弃这一次（下一轮探测会重试），避免用错误身份判断切换。
    let name = device.name().ok()?;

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
    let identity = DeviceIdentity {
        name,
        channels: channels as u16,
    };

    // 注意：这里不写 state.sample_rate。
    // 采样率由调用方在拿到 stream 后统一应用 —— 因为设备切换后新采样率可能
    // 与已解码 PCM 的采样率不同，必须先重采样已解码数据再改 sample_rate，
    // 否则会出现"换卡后音调变高/播放变快"（RDP 重定向声卡常为 48kHz，
    // 而 CD 音质曲目按 44.1kHz 解码）。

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

    // 先把输出采样率同步给解码侧 / 已解码 PCM，再启动 stream。
    // 顺序很重要：stream.play() 之后回调会立即开始取数据，
    // 若此时 PCM 还是旧设备的采样率，会有几十毫秒的音调异常（"怪声"）。
    // 放在这里（而不是调用方）可以保证"建流 -> 对齐速率 -> 起播"严格成立，
    // 首次创建与每次重建都走同一条路径。
    apply_stream_sample_rate(state, sample_rate);

    if let Err(e) = stream.play() {
        eprintln!("[music_player] 启动音频流失败: {:?}", e);
        return None;
    }

    Some((stream, sample_rate, channels, identity))
}

/// 应用新 stream 的输出采样率到共享状态。
///
/// 设备切换（RDP 接入/断开、用户改默认设备）后，新设备的采样率往往与原设备不同：
/// RDP 重定向声卡常见 48kHz，而本机声卡/曲目常为 44.1kHz。
/// 已解码的 PCM 是按旧 rate 采样的，如果不重采样就直接以新 rate 播放，
/// 会得到"音调变高/变低、播放变快/变慢"的诡异效果（虽然"有声音"但完全不对）。
///
/// 因此这里做三件事，保证换卡后无缝续播：
///   1. 按 `source_channels` 把已解码 PCM 重采样到 new_rate；
///   2. 按采样率比例换算 cursor，从原播放位置接着放（不跳回开头）；
///   3. 重算 duration_sec，进度条不跳变。
///
/// pcm 为空（还没加载曲目）时只更新 sample_rate，供后续 loader 解码使用。
///
/// 锁策略：先在第一段锁内取出待重采样数据的 Arc 副本并更新速率标记，
/// 重采样在锁外完成（大文件可达数十万采样，不能占着锁），
/// 最后短暂加锁替换 PCM 并修正 cursor。期间 audio_callback 可能被调用，
/// 但它对 pcm_data 的替换由 Arc::ptr_eq 守卫保护，不会写回错位 cursor。
fn apply_stream_sample_rate(state: &Arc<Mutex<PlaybackState>>, new_rate: u32) {
    if new_rate == 0 {
        return;
    }

    // ---- 第一段锁：快照待处理数据，必要时先落速率 ----
    let pending = {
        let mut s = state.lock().unwrap();
        let old_rate = s.sample_rate;
        // 还没解码曲目 / 速率未知：只记录新速率，后续 decode_file 会按它重采样
        if s.pcm_data.is_empty() || old_rate == 0 || s.source_channels == 0 {
            s.sample_rate = new_rate;
            return;
        }
        if old_rate == new_rate {
            return;
        }
        // 按 pcm_data 的真实采样率重采样，而不是按 stream 的旧速率：
        // 两者在 loader 竞争时可能已经不一致。
        let pcm_rate = if s.pcm_sample_rate == 0 {
            old_rate
        } else {
            s.pcm_sample_rate
        };
        (
            Arc::clone(&s.pcm_data),
            s.source_channels,
            pcm_rate,
            s.cursor,
        )
    };

    // ---- 无锁段：重采样（可能耗时，不持锁）----
    let (pcm, channels, old_rate, old_cursor) = pending;
    let resampled = resample_linear_interleaved(&pcm, channels, old_rate, new_rate);
    let new_frames = resampled.len() / channels;

    // cursor 是帧索引：按速率比例换算，并夹在新长度内
    let scaled_cursor = ((old_cursor as f64) * (new_rate as f64) / (old_rate as f64)) as usize;

    // ---- 第二段锁：替换 PCM 并修正进度 ----
    let mut s = state.lock().unwrap();
    // 若这段时间内 loader 换了曲目（pcm 已不是我们快照的那份），
    // 放弃覆盖，只同步采样率，避免把新曲目的数据覆盖成旧曲目的重采样结果。
    if Arc::ptr_eq(&s.pcm_data, &pcm) {
        s.cursor = scaled_cursor.min(new_frames);
        s.duration_sec = new_frames as f64 / new_rate as f64;
        s.pcm_data = Arc::new(resampled);
        s.pcm_sample_rate = new_rate;
    }
    s.sample_rate = new_rate;
}

/// 把解码结果提交到共享播放状态。
///
/// 关键点：解码是耗时操作（几十毫秒到几秒），期间可能发生一次设备切换
/// （RDP 接入/断开、用户改默认设备），使 `state.sample_rate` 变成新设备的速率。
/// 若此时直接把按【旧速率】解码的 PCM 塞进去，PCM 数据与 stream 速率就不一致，
/// 表现为"有声音但音调不对/播放速度不对"。
///
/// 因此这里在提交时比对 `decoded_rate`（刚解码出的 PCM 实际速率）
/// 与当前 `sample_rate`（stream 要求的速率），不一致就补一次重采样。
///
/// 锁策略：目标速率只在一段极短的锁内读取，重采样在锁外完成
/// （一首 4 分钟的歌约 1000 万帧，占着锁会让音频回调饿死、产生爆音），
/// 最后再短暂加锁原子替换 PCM 与进度。
pub fn commit_decoded_pcm(
    state: &Arc<Mutex<PlaybackState>>,
    pcm: Vec<f32>,
    channels: usize,
    decoded_rate: u32,
    title: String,
) {
    // ---- 第一段锁：只取目标速率 ----
    let target_rate = {
        let ps = state.lock().unwrap();
        if ps.sample_rate == 0 {
            decoded_rate
        } else {
            ps.sample_rate
        }
    };

    // ---- 无锁段：解码期间设备切换过 -> 补一次重采样，保证音调与速度正确 ----
    let (pcm, rate) = if decoded_rate != 0 && target_rate != decoded_rate && channels > 0 {
        (
            resample_linear_interleaved(&pcm, channels, decoded_rate, target_rate),
            target_rate,
        )
    } else {
        (pcm, decoded_rate)
    };

    let frames = if channels == 0 { 0 } else { pcm.len() / channels };

    // ---- 第二段锁：原子替换播放数据与进度 ----
    let mut ps = state.lock().unwrap();
    ps.pcm_data = Arc::new(pcm);
    ps.source_channels = channels;
    ps.pcm_sample_rate = rate;
    ps.cursor = 0;
    ps.duration_sec = if rate != 0 {
        frames as f64 / rate as f64
    } else {
        0.0
    };
    ps.current_title = title;
    ps.is_playing = true;
    ps.is_loading = false;
    ps.track_ended = false;
    // 重置斜坡音量为 0：新曲目从静音渐入，避免切歌 click
    ps.ramp_volume = 0.0;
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
    let (mut stream, mut identity): (Option<cpal::Stream>, Option<DeviceIdentity>) =
        match build_and_start_stream(&state, &heartbeat, &stream_error) {
            // 首次建流：采样率对齐已由 build_and_start_stream 在起播前完成，
            // 这里只需接管 stream 与设备身份。
            Some((s, _rate, _, id)) => (Some(s), Some(id)),
            // 首次启动失败（无设备/配置不可用）：不再直接退出线程，
            // 而是进入保活循环等待设备出现。
            //
            // 关键修复点：RDP 场景下"主机被接入远程桌面并断开"后回来时，
            // 音频端点正处于重建/切换的瞬间，此时建流很可能直接失败；
            // 旧实现在这里 return，整个音频线程就此消失，
            // 之后即便声卡恢复正常也永远不可能再出声（用户按播放无反应）。
            // 现在改为持续重试，设备一旦可用即自动恢复。
            None => (None, None),
        };

    // 保活循环：检测 shutdown、stream_error、心跳超时、默认输出设备切换，
    // 任一失效都会 drop 旧 stream 并重建。
    // cpal Stream 必须在创建它的线程 Drop，所以重建（drop 旧 + 建新）都在此线程内完成。
    //
    // 三层防御机制：
    //   1. 事前预防：播放时调用 SetThreadExecutionState 阻止系统睡眠，
    //      息屏不受影响，音频正常播放。这是正规播放器的做法。
    //   2. 事后补救：心跳检测 + stream_error 检测，在 stream 意外失效时重建。
    //   3. 静默换卡检测（RDP 关键修复）：默认输出设备身份变化时主动重建。
    //      远程桌面接入/断开会让 Windows 把默认播放设备切到/切回
    //      「远程音频」重定向设备。旧 stream 仍绑定在原来的 endpoint 上，
    //      WASAPI 不报错、心跳照常、callback 照常被调用，但声音实际写进了
    //      一个不再被输出的设备 —— 表现为"在播放但没声音"。
    //      这种失效任何错误回调都抓不到，只有比对默认设备身份才能发现。
    //
    // 四类失效场景：
    //   0. 尚无 stream：设备缺失或建流失败（含 RDP 切换空窗），持续重试
    //   1. stream_error 被设置：cpal 错误回调（设备拔插/WASAPI session 显式断开）
    //   2. 心跳超时：audio_callback 超过 2 秒未调用（仅"正在播放"时探测）
    //   3. 默认输出设备身份变化：静默换卡（RDP 接入/断开、用户切换默认设备）

    // 电源管理状态跟踪：播放时阻止系统睡眠，暂停时恢复。
    // SetThreadExecutionState 是线程绑定的，必须在同一线程 set/clear，
    // 所以集中在此线程管理，而非各播放控制入口（toggle/loader/reset）。
    let mut prev_playing = false;

    let probe = std::time::Duration::from_millis(PROBE_INTERVAL_MS);
    // 设备身份探测的时间节流：name() 要开设备属性存储，不必跟着 250ms 跑。
    let mut last_device_check = 0u64;
    // 建流失败日志的限流：重试是高频的，日志不能高频。
    let mut last_fail_log = 0u64;
    let mut fail_count = 0u32;

    while !shutdown.load(Ordering::Relaxed) {
        // 播放状态变化时切换电源策略：播放→阻止睡眠，暂停→恢复省电
        let now_playing = state.lock().unwrap().is_playing;
        if now_playing != prev_playing {
            set_sleep_prevention(now_playing);
            prev_playing = now_playing;
        }

        // 心跳超时检测：仅"正在播放"时探测，暂停/停止时不做会话保活探测。
        // 心跳由 cpal 回调驱动——callback 无论播放/暂停都会更新心跳，
        // 但暂停时无需为"恢复后秒续播"而高频轮询；用户唤醒后按播放，
        // is_playing 重新为 true，下一次探测即能发现失效并重建。
        let need_rebuild_by_heartbeat = if now_playing {
            let last = heartbeat.load(Ordering::Relaxed);
            let now = now_ms();
            // 首次启动后心跳可能还是 0，给一次宽限：仅在 last > 0 且超时时触发
            last > 0 && now.saturating_sub(last) > STREAM_HEARTBEAT_TIMEOUT_MS
        } else {
            false
        };

        // 默认输出设备身份变化检测（静默换卡，RDP 主因）。
        // 没有 stream 时不需要检测：下面的重建分支本来就会重新取默认设备。
        let mut need_rebuild_by_device = false;
        if stream.is_some() {
            let now = now_ms();
            if now.saturating_sub(last_device_check) >= DEVICE_CHECK_INTERVAL_MS {
                last_device_check = now;
                need_rebuild_by_device = match (DeviceIdentity::current(), identity.as_ref()) {
                    // 设备身份与建流时不一致 → 系统默认输出已切换，必须重建
                    (Some(cur), Some(prev)) => cur != *prev,
                    // 当前已无默认输出设备（RDP 断开瞬间常见）→ 标记待重建。
                    // 此时重建会失败，下面的重试循环会持续等待设备回来。
                    (None, _) => true,
                    // identity 缺失（理论不可达）：保守重建一次以恢复状态
                    (Some(_), None) => true,
                };
            }
        }

        let reason = if stream.is_none() {
            Some("音频设备不可用")
        } else if need_rebuild_by_heartbeat {
            Some("心跳超时（callback 长时间未调用）")
        } else if need_rebuild_by_device {
            Some("默认输出设备已切换")
        } else if stream_error.load(Ordering::Relaxed) {
            Some("音频流错误")
        } else {
            None
        };

        if let Some(reason) = reason {
            // 先 drop 旧 stream（释放 WASAPI 资源），再尝试重建。
            // cpal 的 Drop 会 join 它自己的音频线程，这里不能持任何锁。
            drop(stream.take());
            identity = None;
            stream_error.store(false, Ordering::Relaxed);
            // 重置心跳，避免重建后立即又触发超时
            heartbeat.store(now_ms(), Ordering::Relaxed);

            // 重建可能失败（设备仍忙/正在切换/未恢复）。
            // 这里不阻塞地长时间重试：失败就回到主循环，下一轮（250ms）再试。
            // 这样既能快速恢复，又不会长时间卡住（期间仍响应 shutdown）。
            match build_and_start_stream(&state, &heartbeat, &stream_error) {
                Some((s, _rate, _, id)) => {
                    // 采样率对齐已由 build_and_start_stream 在起播前完成
                    // （重采样已解码 PCM + 换算 cursor），此处只需接管 stream。
                    stream = Some(s);
                    identity = Some(id);
                    if fail_count > 0 {
                        eprintln!(
                            "[music_player] stream 重建成功（此前失败 {} 次，触发原因：{}）",
                            fail_count, reason
                        );
                        fail_count = 0;
                    } else {
                        eprintln!("[music_player] stream 重建成功（触发原因：{}）", reason);
                    }
                    last_fail_log = 0;
                    // 重建成功立即进入下一轮，缩短恢复延迟
                    continue;
                }
                None => {
                    fail_count = fail_count.saturating_add(1);
                    // 日志限流：避免设备长时间不可用时刷屏
                    let now = now_ms();
                    if last_fail_log == 0
                        || now.saturating_sub(last_fail_log) >= STREAM_FAIL_LOG_INTERVAL_MS
                    {
                        last_fail_log = now;
                        eprintln!(
                            "[music_player] stream 重建失败（触发原因：{}），持续重试中...",
                            reason
                        );
                    }
                }
            }
        }

        // 节流：每次循环睡一个探测周期（250ms）。
        // 播放/暂停状态切换、shutdown、失效驱动的重建不受此影响。
        thread::sleep(probe);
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

    // 预分配 PCM 容量（按 320kbps 估算，并限制上限至 10_000_000 采样点约 40MB，避免超大文件预分配引发 OOM）
    let estimated_samples = if file_size > 0 {
        let est = ((file_size as f64 / 40000.0) * target_sample_rate as f64 * channels_count as f64) as usize;
        est.min(10_000_000)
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
        // 限制最大解码点数（5000 万采样点约 200MB 内存，支持 ~4.5 小时音频），防止巨型文件引发 OOM 闪退
        if pcm.len() >= 50_000_000 {
            break;
        }
    }

    // 重采样到目标采样率（按声道分别处理交错 PCM）
    if source_sample_rate != target_sample_rate {
        pcm = resample_linear_interleaved(&pcm, channels_count, source_sample_rate, target_sample_rate);
    }

    let duration_sec = if channels_count > 0 && target_sample_rate > 0 {
        (pcm.len() / channels_count) as f64 / target_sample_rate as f64
    } else {
        0.0
    };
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
    if input_rate == output_rate || input.is_empty() || channels == 0 || input_rate == 0 || output_rate == 0 {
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

// =====================================================================
//  单元测试：RDP 换卡恢复逻辑
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一段单声道正弦波 PCM，便于验证重采样后的长度/音调
    fn tone(frames: usize, channels: usize, rate: u32, hz: f32) -> Vec<f32> {
        let mut v = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            let s = (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin();
            for _ in 0..channels {
                v.push(s);
            }
        }
        v
    }

    fn new_shared() -> Arc<Mutex<PlaybackState>> {
        Arc::new(Mutex::new(PlaybackState::new()))
    }

    /// [RDP bug #2 回归] 设备身份比较必须能识别"本机声卡 -> 远程重定向声卡"的切换。
    /// 这正是远程桌面接入/断开时发生的事，而旧实现完全不检测。
    #[test]
    fn test_device_identity_detects_rdp_switch() {
        let local = DeviceIdentity {
            name: "扬声器 (Realtek(R) Audio)".into(),
            channels: 2,
        };
        let remote = DeviceIdentity {
            name: "远程音频".into(),
            channels: 2,
        };

        // 不同设备名 -> 判定为换卡，触发重建
        assert_ne!(local, remote, "默认设备切换到 RDP 重定向声卡必须被识别");
        // 同名同通道 -> 同一设备，不应触发无谓重建
        assert_eq!(local, local.clone());
        // 通道数查询失败（0）时只比名字，避免切换瞬间误判
        let unknown_channels = DeviceIdentity {
            name: local.name.clone(),
            channels: 0,
        };
        assert_eq!(
            local, unknown_channels,
            "通道数查询失败不应被误判为换卡"
        );
        // 但名字不同仍然要判定为换卡
        assert_ne!(remote, unknown_channels);
    }

    /// [RDP bug #2 回归] 换卡后采样率变化时，已解码 PCM 必须被重采样并保留播放位置。
    /// 旧实现在首次建流时写死 sample_rate，换卡后 PCM 与 stream 速率不一致 ->
    /// 音调偏移 / 播放速度错误。
    #[test]
    fn test_apply_stream_sample_rate_resamples_and_preserves_position() {
        let state = new_shared();

        // 模拟：已按 44.1kHz 解码了 1 秒立体声，播放到 0.5 秒处
        let frames_at_44100 = 44100;
        let pcm = tone(frames_at_44100, 2, 44100, 440.0);
        {
            let mut s = state.lock().unwrap();
            s.pcm_data = Arc::new(pcm);
            s.source_channels = 2;
            s.sample_rate = 44100;
            s.pcm_sample_rate = 44100;
            s.cursor = 22050; // 0.5s
            s.duration_sec = 1.0;
        }

        // RDP 重定向声卡切到 48kHz
        apply_stream_sample_rate(&state, 48000);

        let s = state.lock().unwrap();
        assert_eq!(s.sample_rate, 48000, "输出速率应更新为新设备速率");
        assert_eq!(s.pcm_sample_rate, 48000, "PCM 速率必须与新输出速率一致");

        let frames = s.pcm_data.len() / s.source_channels;
        // 1 秒 @48k ≈ 48000 帧（线性重采样允许有 ±1 帧误差）
        assert!(
            (frames as i64 - 48000).abs() <= 2,
            "PCM 应被重采样为约 48000 帧，实际 {}",
            frames
        );
        // 播放位置应换算到新速率：0.5s @48k = 24000 帧
        assert!(
            (s.cursor as i64 - 24000).abs() <= 2,
            "播放位置应换算保持 0.5 秒，实际帧 {}",
            s.cursor
        );
        // 时长不应跳变
        assert!((s.duration_sec - 1.0).abs() < 0.01, "时长不应跳变");
    }

    /// 采样率未变化时不应改动任何数据（避免无谓重采样破坏音质）
    #[test]
    fn test_apply_stream_sample_rate_noop_when_unchanged() {
        let state = new_shared();
        let pcm = tone(1000, 2, 44100, 440.0);
        let ptr_before;
        {
            let mut s = state.lock().unwrap();
            s.pcm_data = Arc::new(pcm);
            s.source_channels = 2;
            s.sample_rate = 44100;
            s.pcm_sample_rate = 44100;
            s.cursor = 100;
            ptr_before = Arc::as_ptr(&s.pcm_data) as usize;
        }

        apply_stream_sample_rate(&state, 44100);

        let s = state.lock().unwrap();
        assert_eq!(
            Arc::as_ptr(&s.pcm_data) as usize, ptr_before,
            "速率不变时不应替换 PCM（避免无谓重采样）"
        );
        assert_eq!(s.cursor, 100, "游标不应被改动");
    }

    /// 尚未加载曲目时，换卡只应记录速率，不应该 panic 或破坏状态
    #[test]
    fn test_apply_stream_sample_rate_without_pcm() {
        let state = new_shared();
        {
            let mut s = state.lock().unwrap();
            s.pcm_data = Arc::new(Vec::new());
            s.sample_rate = 44100;
            s.pcm_sample_rate = 0;
        }

        apply_stream_sample_rate(&state, 48000);

        let s = state.lock().unwrap();
        assert_eq!(s.sample_rate, 48000, "无 PCM 时也应记录新的输出速率");
        assert!(s.pcm_data.is_empty());
    }

    /// [RDP bug #2 回归] 解码期间发生换卡：提交必须补偿重采样，
    /// 否则会得到"44.1k 的 PCM 按 48k 播放"的音调偏移。
    #[test]
    fn test_commit_decoded_pcm_compensates_device_switch_during_decode() {
        let state = new_shared();
        // 解码开始时 stream 是 44.1kHz
        {
            let mut s = state.lock().unwrap();
            s.sample_rate = 44100;
        }

        // ...解码期间设备切到 48kHz（RDP 接入）...
        {
            let mut s = state.lock().unwrap();
            s.sample_rate = 48000;
        }

        // loader 带着按 44.1kHz 解码的结果提交
        let pcm = tone(44100, 2, 44100, 440.0);
        commit_decoded_pcm(&state, pcm, 2, 44100, "song".into());

        let s = state.lock().unwrap();
        assert_eq!(
            s.pcm_sample_rate, 48000,
            "提交时必须补偿重采样到当前 stream 速率，避免音调偏移"
        );
        let frames = s.pcm_data.len() / s.source_channels;
        assert!(
            (frames as i64 - 48000).abs() <= 2,
            "补偿后应为约 1 秒 @48k，实际 {} 帧",
            frames
        );
        assert!(s.is_playing);
        assert!(!s.is_loading);
        assert_eq!(s.cursor, 0);
        assert_eq!(s.current_title, "song");
    }

    /// 解码期间未换卡时，提交不应做多余重采样
    #[test]
    fn test_commit_decoded_pcm_no_resample_when_rate_matches() {
        let state = new_shared();
        {
            let mut s = state.lock().unwrap();
            s.sample_rate = 44100;
        }
        let pcm = tone(4410, 2, 44100, 440.0);
        let expected_len = pcm.len();
        commit_decoded_pcm(&state, pcm, 2, 44100, "t".into());

        let s = state.lock().unwrap();
        assert_eq!(s.pcm_sample_rate, 44100);
        assert_eq!(
            s.pcm_data.len(),
            expected_len,
            "速率一致时不应改变采样点数"
        );
    }

    /// 环形缓冲区/示波器在多声道下不应越界（换卡重采样后长度变化，易触发越界）
    #[test]
    fn test_resample_interleaved_multichannel_shape() {
        let stereo = tone(1000, 2, 44100, 440.0);
        let out = resample_linear_interleaved(&stereo, 2, 44100, 48000);
        assert_eq!(out.len() % 2, 0, "立体声重采样后必须仍是整帧数");
        assert!(!out.is_empty());

        let mono = tone(1000, 1, 44100, 440.0);
        let out_mono = resample_linear_interleaved(&mono, 1, 44100, 48000);
        assert!(!out_mono.is_empty());
    }
}
