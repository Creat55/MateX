// =====================================================================
//  music_player_plugin/src/lib.rs
//  ---------------------------------------------------------------------
//  v3 简易音乐播放器插件：全局快捷键控制 + taskbar 自绘 + 实时示波器。
//
//  功能概述：
//    - 扫描 music_dir 下的音频文件（mp3/wav/flac/ogg），symphonia 解码
//    - cpal 输出 PCM 流，独立音频线程持有 Stream 生命周期
//    - 全局键盘钩子捕获快捷键（播放/暂停/上一首/下一首/音量）
//    - 2×2 网格自绘：左上歌名+状态图标，左下进度条，右侧示波器
//    - 播放中 30fps 驱动重绘（driver thread 调 request_redraw）
//
//  线程模型：
//    1. Audio Thread（player.rs）：持有 cpal::Stream，回调填充输出缓冲
//    2. Driver Thread（本文件）：30fps 调 request_redraw，检测曲目结束
//    3. Loader Thread（本文件）：切歌时解码新文件，更新 PlaybackState
//    4. Main Thread：插件导出函数（fetch/render/keyboard_hook 等）
//
//  锁顺序约定：永远先 STATE 后 PLAYBACK_STATE，或只锁其中一个。
//  绝不同时持有两把锁，避免死锁。
// =====================================================================

mod oscillator;
mod player;

use std::ffi::{CStr, CString, c_char};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::cell::RefCell;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use monitor_plugin_abi::v3::{
    HostApiV3, HostRenderApi, HostTarget, INPUT_KEYBOARD, KeyEvent, MOD_ALT, MOD_CTRL, MOD_SHIFT,
    MOD_WIN, PluginInfoV3, TEXT_ALIGN_LEFT, TEXT_ALIGN_RIGHT,
};
use monitor_plugin_abi::{
    ABI_VERSION_V3, CONFIG_KIND_CHECKBOX, CONFIG_KIND_DIRECTORY, CONFIG_KIND_HOTKEY,
    CONFIG_KIND_SELECT, ConfigItem, GridRequest,
};

use player::{AudioEngine, PlaybackState};

// =====================================================================
//  常量
// =====================================================================

// Windows 虚拟键码
const VK_UP: u32 = 0x26;
const VK_DOWN: u32 = 0x28;
const VK_LEFT: u32 = 0x25;
const VK_RIGHT: u32 = 0x27;
const VK_F1: u32 = 0x70;

// 渲染颜色（0xAARRGGBB）
const COLOR_WHITE: u32 = 0xFFFFFFFF;
const COLOR_DIM: u32 = 0xFF999999;
pub const COLOR_HIGHLIGHT: u32 = 0xFFE8A838;
const COLOR_BAR_BG: u32 = 0xFF444444;

// 重绘频率
const FPS_30_INTERVAL: Duration = Duration::from_millis(33);
const IDLE_INTERVAL: Duration = Duration::from_millis(200);

// 示波器渲染采样点数 & 频谱柱数
pub const WAVE_POINTS: usize = 64;
pub const SPECTRUM_BARS: usize = 32;

// 音量调节步长
const VOLUME_STEP: f32 = 0.1;

// =====================================================================
//  静态元数据
// =====================================================================

/// SELECT 选项数组包装器（raw pointer 数组需要手动 impl Sync）
#[repr(C)]
struct OscOptions {
    ptrs: [*const c_char; 4], // off, wave, spectrum, null
}
unsafe impl Sync for OscOptions {}

static OSC_OPTIONS: OscOptions = OscOptions {
    ptrs: [
        c"off".as_ptr(),
        c"wave".as_ptr(),
        c"spectrum".as_ptr(),
        std::ptr::null(), // NULL 结尾
    ],
};

static CONFIG_ITEMS: [ConfigItem; 9] = [
    ConfigItem {
        key: c"music_dir".as_ptr(),
        label: c"音乐目录".as_ptr(),
        kind: CONFIG_KIND_DIRECTORY,
        default_value: c"".as_ptr(),
        options: std::ptr::null(),
        description: c"扫描此目录下的音频文件（mp3/wav/flac/ogg）".as_ptr(),
    },
    ConfigItem {
        key: c"include_subdirectories".as_ptr(),
        label: c"包含子目录".as_ptr(),
        kind: CONFIG_KIND_CHECKBOX,
        default_value: c"0".as_ptr(),
        options: std::ptr::null(),
        description: c"勾选后递归扫描子目录下的音频文件".as_ptr(),
    },
    ConfigItem {
        key: c"shuffle_play".as_ptr(),
        label: c"随机播放".as_ptr(),
        kind: CONFIG_KIND_CHECKBOX,
        default_value: c"1".as_ptr(),
        options: std::ptr::null(),
        description: c"勾选后下一首随机选择，否则按列表顺序播放".as_ptr(),
    },
    ConfigItem {
        key: c"play_pause_key".as_ptr(),
        label: c"播放/暂停".as_ptr(),
        kind: CONFIG_KIND_HOTKEY,
        default_value: c"Ctrl+Shift+P".as_ptr(),
        options: std::ptr::null(),
        description: c"点击后按下快捷键组合".as_ptr(),
    },
    ConfigItem {
        key: c"next_key".as_ptr(),
        label: c"下一首".as_ptr(),
        kind: CONFIG_KIND_HOTKEY,
        default_value: c"Ctrl+Shift+N".as_ptr(),
        options: std::ptr::null(),
        description: c"点击后按下快捷键组合".as_ptr(),
    },
    ConfigItem {
        key: c"prev_key".as_ptr(),
        label: c"上一首".as_ptr(),
        kind: CONFIG_KIND_HOTKEY,
        default_value: c"Ctrl+Shift+B".as_ptr(),
        options: std::ptr::null(),
        description: c"点击后按下快捷键组合".as_ptr(),
    },
    ConfigItem {
        key: c"volume_up_key".as_ptr(),
        label: c"音量+ ".as_ptr(),
        kind: CONFIG_KIND_HOTKEY,
        default_value: c"Ctrl+Shift+Up".as_ptr(),
        options: std::ptr::null(),
        description: c"点击后按下快捷键组合".as_ptr(),
    },
    ConfigItem {
        key: c"volume_down_key".as_ptr(),
        label: c"音量-".as_ptr(),
        kind: CONFIG_KIND_HOTKEY,
        default_value: c"Ctrl+Shift+Down".as_ptr(),
        options: std::ptr::null(),
        description: c"点击后按下快捷键组合".as_ptr(),
    },
    ConfigItem {
        key: c"show_oscilloscope".as_ptr(),
        label: c"示波器".as_ptr(),
        kind: CONFIG_KIND_SELECT,
        default_value: c"wave".as_ptr(),
        options: OSC_OPTIONS.ptrs.as_ptr(),
        description: c"示波器模式：off/wave/spectrum".as_ptr(),
    },
];

static PLUGIN_ID: &CStr = c"music_player";
static PLUGIN_NAME: &CStr = c"音乐播放器";
static PLUGIN_VERSION: &CStr = c"0.1.0";
static PLUGIN_AUTHOR: &CStr = c"Creat.Wu";
static PLUGIN_DESC: &CStr = c"简易音乐播放器，全局快捷键控制，实时示波器";

static INFO: PluginInfoV3 = PluginInfoV3 {
    id: PLUGIN_ID.as_ptr(),
    name: PLUGIN_NAME.as_ptr(),
    version: PLUGIN_VERSION.as_ptr(),
    author: PLUGIN_AUTHOR.as_ptr(),
    description: PLUGIN_DESC.as_ptr(),
    config_count: CONFIG_ITEMS.len() as u32,
    configs: CONFIG_ITEMS.as_ptr(),
    grid: GridRequest { rows: 2, cols: 2 },
    input_mask: INPUT_KEYBOARD,
};

/// 配置项默认值（init 时读取配置用）
const CONFIG_DEFAULTS: &[(&str, &str)] = &[
    ("music_dir", ""),
    ("include_subdirectories", "0"),
    ("shuffle_play", "1"),
    ("play_pause_key", "Ctrl+Shift+P"),
    ("next_key", "Ctrl+Shift+N"),
    ("prev_key", "Ctrl+Shift+B"),
    ("volume_up_key", "Ctrl+Shift+Up"),
    ("volume_down_key", "Ctrl+Shift+Down"),
    ("show_oscilloscope", "wave"),
];

// =====================================================================
//  全局状态
// =====================================================================

/// 渲染函数表（init 时从 HostApiV3 获取）
static RENDER_API: OnceLock<&'static HostRenderApi> = OnceLock::new();

/// request_redraw 回调
static REQUEST_REDRAW: OnceLock<Option<extern "C" fn(plugin_id: *const c_char)>> = OnceLock::new();

/// request_layout_change 回调（播放/暂停状态变化时重建布局）
static REQUEST_LAYOUT_CHANGE: OnceLock<Option<extern "C" fn(plugin_id: *const c_char)>> =
    OnceLock::new();

/// fetch 返回值：是否有数据变化需要重绘
static NEED_REDRAW: AtomicBool = AtomicBool::new(true);

/// 歌名滚动起始时间（Instant 的纳秒值）。0 表示未开始。
/// 用纳秒而非帧计数：即使 render 被节流跳帧，时间仍线性推进，动画始终平滑。
static SCROLL_START_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 获取当前滚动偏移（像素）。基于时间驱动，与 render 帧率解耦。
/// 暂停时 offset 冻结（SCROLL_START_NS 不变），恢复后从原位置继续。
fn scroll_offset(speed_px_per_sec: f32, cycle_len: f32) -> f32 {
    let start_ns = SCROLL_START_NS.load(Ordering::Relaxed);
    if start_ns == 0 || cycle_len <= 0.0 {
        return 0.0;
    }
    let now_ns = now_nanoseconds();
    let elapsed_sec = (now_ns.saturating_sub(start_ns)) as f32 / 1_000_000_000.0;
    let offset = elapsed_sec * speed_px_per_sec;
    offset.rem_euclid(cycle_len)
}

/// 获取当前时间的纳秒值（单调时钟）
fn now_nanoseconds() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

// ---- 标题滚动缓存 ----
// 避免每帧重复 CString 分配和 text_width 估算。
// title 不变时直接复用缓存的 CString 指针和宽度值。

/// 估算文本像素宽度：中文字符按 1.0×字号，ASCII 按 0.6×字号
fn estimate_text_width(text: &str, font_size: f32) -> f32 {
    text.chars()
        .map(|c| if c.is_ascii() { font_size * 0.6 } else { font_size * 1.0 })
        .sum()
}

struct ScrollCache {
    text: String,
    text_cstr: CString,
    text_width: f32,
    font_size: f32,
}

impl ScrollCache {
    fn new() -> Self {
        Self {
            text: String::new(),
            text_cstr: CString::new("").unwrap(),
            text_width: 0.0,
            font_size: 0.0,
        }
    }

    /// 获取或重建缓存。title/font_size 变化时重建 CString 和 text_width。
    fn get(&mut self, text: &str, font_size: f32) -> (*const c_char, f32) {
        if self.text != text || self.font_size != font_size {
            self.text = text.to_string();
            self.text_cstr = CString::new(text).unwrap_or_else(|_| CString::new("").unwrap());
            self.text_width = estimate_text_width(text, font_size);
            self.font_size = font_size;
        }
        (self.text_cstr.as_ptr(), self.text_width)
    }
}

thread_local! {
    static SCROLL_CACHE: RefCell<ScrollCache> = RefCell::new(ScrollCache::new());
}

/// 音频引擎（init 时创建，shutdown 时销毁）
static ENGINE: Mutex<Option<AudioEngine>> = Mutex::new(None);

/// 播放状态 Arc（init 时从 AudioEngine 提取，供各线程访问）
static PLAYBACK_STATE: OnceLock<std::sync::Arc<Mutex<PlaybackState>>> = OnceLock::new();

/// Driver 线程句柄
static DRIVER_THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// Driver 线程退出信号
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// 标记 plugin_init 是否已完成。
/// 启动阶段（!IS_RUNNING）生成 shuffle_order 时用随机起点；
/// 运行时（IS_RUNNING）开启 shuffle 时保持当前歌不变。
static IS_RUNNING: AtomicBool = AtomicBool::new(false);

// =====================================================================
//  类型定义
// =====================================================================

/// 快捷键组合（修饰键 + 虚拟键码）
#[derive(Clone, Copy, PartialEq, Eq)]
struct KeyCombo {
    modifiers: u32,
    vk: u32,
}

/// 示波器模式
#[derive(Clone, Copy, PartialEq)]
enum OscMode {
    Off,
    Wave,
    Spectrum,
}

impl OscMode {
    fn from_str(s: &str) -> Self {
        match s {
            "wave" => OscMode::Wave,
            "spectrum" => OscMode::Spectrum,
            _ => OscMode::Off,
        }
    }
}

/// 插件配置（已解析形式，快捷键存 KeyCombo 而非字符串）
struct Config {
    music_dir: String,
    include_subdirs: bool,
    shuffle_play: bool,
    play_pause: KeyCombo,
    next: KeyCombo,
    prev: KeyCombo,
    vol_up: KeyCombo,
    vol_down: KeyCombo,
    osc_mode: OscMode,
}

impl Config {
    /// const 构造器，用于 static 上下文
    const fn new() -> Self {
        Self {
            music_dir: String::new(),
            include_subdirs: false,
            shuffle_play: true,
            play_pause: KeyCombo {
                modifiers: MOD_CTRL | MOD_SHIFT,
                vk: 0x50,
            }, // P
            next: KeyCombo {
                modifiers: MOD_CTRL | MOD_SHIFT,
                vk: 0x4E,
            }, // N
            prev: KeyCombo {
                modifiers: MOD_CTRL | MOD_SHIFT,
                vk: 0x42,
            }, // B
            vol_up: KeyCombo {
                modifiers: MOD_CTRL | MOD_SHIFT,
                vk: VK_UP,
            },
            vol_down: KeyCombo {
                modifiers: MOD_CTRL | MOD_SHIFT,
                vk: VK_DOWN,
            },
            osc_mode: OscMode::Wave,
        }
    }
}

/// 插件状态
struct State {
    config: Config,
    playlist: Vec<PathBuf>,
    current_index: usize,
    /// 随机播放顺序表：playlist 索引的一个随机排列。
    /// 开启 shuffle 时生成，next/prev 在此表中前进/后退，
    /// 保证每首歌在一轮内只出现一次（真随机，非伪随机）。
    /// 顺序模式不使用此表。
    shuffle_order: Vec<usize>,
    /// 当前在 shuffle_order 中的位置。
    shuffle_pos: usize,
    /// 所有曲目解码均失败（显示"无法播放"）
    all_failed: bool,
}

impl State {
    const fn new() -> Self {
        Self {
            config: Config::new(),
            playlist: Vec::new(),
            current_index: 0,
            shuffle_order: Vec::new(),
            shuffle_pos: 0,
            all_failed: false,
        }
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());

// =====================================================================
//  导出函数
// =====================================================================

#[unsafe(no_mangle)]
pub extern "C" fn plugin_abi_version() -> u32 {
    ABI_VERSION_V3
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_init(host: *const monitor_plugin_abi::HostApi) -> i32 {
    if host.is_null() {
        return -1;
    }
    let host_v3 = unsafe { &*(host as *const HostApiV3) };

    // 保存渲染函数表和 request_redraw 回调
    if !host_v3.render_api.is_null() {
        let api = unsafe { &*host_v3.render_api };
        let _ = RENDER_API.set(api);
    }
    let _ = REQUEST_REDRAW.set(host_v3.request_redraw);
    let _ = REQUEST_LAYOUT_CHANGE.set(host_v3.request_layout_change);

    // 创建音频引擎（可能失败：无音频设备）
    if let Some(engine) = AudioEngine::new() {
        let state_arc = engine.state().clone();
        let _ = PLAYBACK_STATE.set(state_arc);
        *ENGINE.lock().unwrap() = Some(engine);
    }

    // 从宿主读取配置并应用
    for (key, default) in CONFIG_DEFAULTS {
        let value = read_config_string(host_v3, key).unwrap_or_else(|| (*default).to_string());
        apply_config(key, &value);
    }

    // 启动 driver 线程（30fps 重绘驱动 + 曲目结束检测）
    SHUTDOWN.store(false, Ordering::Relaxed);
    let handle = thread::Builder::new()
        .name("music-player-driver".into())
        .spawn(driver_thread_main)
        .ok();
    *DRIVER_THREAD.lock().unwrap() = handle;

    // 注意：IS_RUNNING 不在这里设置！
    // 因为 get_config 是 None，plugin_init 中读不到用户配置（music_dir 为空），
    // 实际配置由宿主在 plugin_init 返回后通过 push_config 推送。
    // 在推送 shuffle_play 时需要走"启动阶段"路径（随机起点），
    // 所以 IS_RUNNING 必须推迟到首次播放时才设为 true。
    NEED_REDRAW.store(true, Ordering::Relaxed);
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_get_info() -> *const PluginInfoV3 {
    &INFO
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_fetch(mask: u32) -> bool {
    // mask bit 0 = 插件整体开关
    if mask & 1 == 0 {
        return false;
    }

    // 无音频设备 / 无播放列表 / 全部解码失败 → 不显示
    let ps_arc = match PLAYBACK_STATE.get() {
        Some(arc) => arc,
        None => return false,
    };
    {
        let state = STATE.lock().unwrap();
        if state.playlist.is_empty() || state.all_failed {
            return false;
        }
    }

    // 播放中或加载中显示 tile。暂停时隐藏。
    // 加载中（切歌解码期间）保持可见，避免切歌时 tile 闪烁隐藏。
    let ps = ps_arc.lock().unwrap();
    ps.is_playing || ps.is_loading
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_render(
    target: *const HostTarget,
    rect: *const f32,
    dpi_scale: f32,
) {
    let Some(api) = RENDER_API.get() else { return };
    if target.is_null() || rect.is_null() {
        return;
    }

    let rect_arr = unsafe { std::slice::from_raw_parts(rect, 4) };
    let [left, top, right, bottom] = [rect_arr[0], rect_arr[1], rect_arr[2], rect_arr[3]];

    // 取 osc_mode 和 playlist 状态（短暂锁 STATE）
    let (osc_mode, playlist_empty, all_failed) = {
        let state = STATE.lock().unwrap();
        (
            state.config.osc_mode,
            state.playlist.is_empty(),
            state.all_failed,
        )
    };

    // 取播放状态快照（短暂锁 PLAYBACK_STATE）
    let snapshot = PLAYBACK_STATE.get().map(|arc| {
        let ps = arc.lock().unwrap();
        PlaybackSnapshot {
            is_playing: ps.is_playing,
            pcm_empty: ps.pcm_data.is_empty(),
            title: ps.current_title.clone(),
            duration: ps.duration_sec,
            position: ps.position_sec(),
            oscilloscope: ps.oscilloscope.clone(),
            osc_head: ps.osc_head,
        }
    });

    // 无音频设备
    if snapshot.is_none() {
        render_message(
            api,
            target,
            left,
            top,
            right,
            bottom,
            dpi_scale,
            "🎵 无音频设备",
        );
        return;
    }

    let snapshot = snapshot.unwrap();

    // 无音乐 / 全部解码失败
    if playlist_empty || all_failed {
        render_no_music(
            api,
            target,
            left,
            top,
            right,
            bottom,
            dpi_scale,
            playlist_empty,
        );
        return;
    }

    // 加载中
    if snapshot.pcm_empty {
        render_message(
            api,
            target,
            left,
            top,
            right,
            bottom,
            dpi_scale,
            "🎵 加载中...",
        );
        return;
    }

    // 正常渲染：歌名 + 进度条 + 示波器
    let col_w = (right - left) / 2.0;
    let row_h = (bottom - top) / 2.0;

    // 左上：歌名（过长时连续循环滚动，用 push_clip 裁剪防止溢出到示波器）
    let title = format!("🎵 {}", snapshot.title);
    let font_size = 12.0 * dpi_scale;
    let title_cell = [left, top, left + col_w, top + row_h];

    // 使用 ScrollCache 缓存 CString 和 text_width，避免每帧重复分配和估算
    let (text_ptr, text_width) = SCROLL_CACHE.with(|c| {
        c.borrow_mut().get(&title, font_size)
    });

    // 外层 clip 限定在 title_cell 内，防止滚动的文本溢出到示波器区域
    push_clip(api, target, &title_cell);
    if text_width > col_w {
        // 连续循环滚动（marquee）：文本从右向左移动，滚出左边后从右边重新进入
        // 时间驱动：offset = elapsed_sec * speed_px_per_sec，与 render 帧率解耦
        // 即使 render 被节流跳帧（如 30fps 降到 20fps），动画仍线性平滑推进
        let gap = 20.0 * dpi_scale;
        let cycle_len = text_width + gap;
        let speed_px_per_sec = 24.0 * dpi_scale; // 每秒移动 24 像素
        let offset = scroll_offset(speed_px_per_sec, cycle_len);

        // 2 次 DrawText 实现无缝循环：
        //   rect1 = 文本向左偏移 offset（正常位置）
        //   rect2 = 文本向左偏移 offset - cycle_len（紧跟在 rect1 后面，填补右侧空缺）
        // 垂直范围用 title_cell 的 top/bottom（= top ~ top+row_h），让文字在上半格居中
        // 外层 clip 保证只显示 title_cell 范围内的内容
        let title_bottom = top + row_h;
        let rect1 = [left - offset, top, left - offset + text_width + gap, title_bottom];
        let rect2 = [left - offset + cycle_len, top, left - offset + cycle_len + text_width + gap, title_bottom];
        draw_text_cstr(api, target, &rect1, text_ptr, font_size, COLOR_WHITE, TEXT_ALIGN_LEFT);
        draw_text_cstr(api, target, &rect2, text_ptr, font_size, COLOR_WHITE, TEXT_ALIGN_LEFT);
    } else {
        draw_text_cstr(
            api,
            target,
            &title_cell,
            text_ptr,
            font_size,
            COLOR_WHITE,
            TEXT_ALIGN_LEFT,
        );
    }
    pop_clip(api, target);

    // 左下：进度条
    let progress_cell = [left, top + row_h, left + col_w, bottom];
    render_progress(api, target, &progress_cell, &snapshot, dpi_scale);

    // 右侧：示波器（跨 2 行）
    // v1/v2 文字在 cell_h 内垂直居中，底部有 (cell_h - font_size)/2 的内边距。
    // 示波器需减去同样的底部内边距，才能与左侧进度条和 v1 文字底部齐平。
    // 估算 cell_h ≈ row_h（gap_y 很小），故底部内边距 ≈ (row_h - font_size) / 2。
    // 左右各留 6px 间距，避免与左侧标题/进度条贴得太近（总宽不变，仅缩进示波器区域）。
    let osc_bottom_pad = ((row_h - font_size) / 2.0).max(0.0);
    let osc_pad = 6.0 * dpi_scale;
    let osc_area = [
        left + col_w + osc_pad,
        top,
        right - osc_pad,
        bottom - osc_bottom_pad,
    ];
    render_oscilloscope(api, target, &osc_area, &snapshot, osc_mode, dpi_scale);

    // 播放时启动/维持滚动计时器；暂停时清零（下次播放重新从 0 开始）
    if snapshot.is_playing {
        // 首次播放或从暂停恢复时初始化 start 时间
        if SCROLL_START_NS.load(Ordering::Relaxed) == 0 {
            SCROLL_START_NS.store(now_nanoseconds(), Ordering::Relaxed);
        }
    } else {
        SCROLL_START_NS.store(0, Ordering::Relaxed);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_keyboard_hook(event: *const KeyEvent) -> bool {
    if event.is_null() {
        return false;
    }
    let ev = unsafe { &*event };

    // 只处理 key-down（忽略 repeat）
    if !ev.down || ev.repeat {
        return false;
    }

    let combo = KeyCombo {
        modifiers: ev.modifiers,
        vk: ev.vk,
    };

    // 从 STATE 读取快捷键配置（Copy 类型，直接取出）
    let (play_pause, next, prev, vol_up, vol_down) = {
        let state = STATE.lock().unwrap();
        (
            state.config.play_pause,
            state.config.next,
            state.config.prev,
            state.config.vol_up,
            state.config.vol_down,
        )
    };

    if combo == play_pause {
        toggle_play_pause();
        return true;
    }
    if combo == next {
        next_track();
        return true;
    }
    if combo == prev {
        prev_track();
        return true;
    }
    if combo == vol_up {
        adjust_volume(VOLUME_STEP);
        return true;
    }
    if combo == vol_down {
        adjust_volume(-VOLUME_STEP);
        return true;
    }

    false
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_config_update(key: *const c_char, value: *const c_char) -> bool {
    let key = unsafe { CStr::from_ptr(key) }
        .to_string_lossy()
        .into_owned();
    let value = unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .into_owned();

    apply_config(&key, &value);

    NEED_REDRAW.store(true, Ordering::Relaxed);
    request_redraw();
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_shutdown() {
    // 停止 driver 线程
    SHUTDOWN.store(true, Ordering::Relaxed);
    if let Some(handle) = DRIVER_THREAD.lock().unwrap().take() {
        let _ = handle.join();
    }

    // 销毁音频引擎（join 音频线程）
    if let Some(mut engine) = ENGINE.lock().unwrap().take() {
        engine.shutdown();
    }
}

// =====================================================================
//  播放控制
//  ---------------------------------------------------------------------
//  所有操作先锁 STATE（读取/修改 playlist/index），再锁 PLAYBACK_STATE
//  （修改播放状态）。绝不同时持有两把锁。
// =====================================================================

/// 播放/暂停切换。无已加载曲目时开始播放第一首。
fn toggle_play_pause() {
    let ps_arc = match PLAYBACK_STATE.get() {
        Some(arc) => arc,
        None => return,
    };

    let mut ps = ps_arc.lock().unwrap();
    if ps.pcm_data.is_empty() {
        // 没有已加载的曲目，开始播放
        // 标记进入运行时：之后用户改 shuffle_play 走"运行时"路径（保持当前歌）
        IS_RUNNING.store(true, Ordering::Relaxed);
        drop(ps);
        spawn_loader(0);
    } else {
        ps.is_playing = !ps.is_playing;
    }
    NEED_REDRAW.store(true, Ordering::Relaxed);
    // 播放/暂停状态变化改变 tile 可见性，需重建布局
    request_layout_change();
}

/// 生成 [0, len) 的随机排列（Fisher-Yates 洗牌，等概率）。
fn generate_shuffle_order(len: usize) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..len).collect();
    let mut rng = rand::thread_rng();
    for i in (1..len).rev() {
        let j = rand::Rng::gen_range(&mut rng, 0..=i);
        order.swap(i, j);
    }
    order
}

/// 把 start 交换到位置 0，让当前播放的歌在随机列表首位（运行时开启 shuffle 用）。
fn move_to_front(order: &mut [usize], start: usize) {
    if let Some(pos) = order.iter().position(|&x| x == start) {
        order.swap(0, pos);
    }
}

/// 确保 shuffle_order 已生成（纯随机排列）。
/// 已存在则不重新生成（保持列表稳定，切歌时顺序固定）。
fn ensure_shuffle_order(state: &mut State) {
    if state.shuffle_order.is_empty() && !state.playlist.is_empty() {
        state.shuffle_order = generate_shuffle_order(state.playlist.len());
        state.shuffle_pos = 0;
    }
}

/// 下一首：随机模式在 shuffle_order 中前进，顺序模式 +1 循环。
fn next_track() {
    {
        let mut state = STATE.lock().unwrap();
        if state.playlist.is_empty() {
            return;
        }
        let len = state.playlist.len();
        if state.config.shuffle_play {
            ensure_shuffle_order(&mut state);
            state.shuffle_pos = (state.shuffle_pos + 1) % len;
            state.current_index = state.shuffle_order[state.shuffle_pos];
        } else {
            state.current_index = (state.current_index + 1) % len;
        }
    }
    spawn_loader(0);
}

/// 上一首：随机模式在 shuffle_order 中后退，顺序模式 -1 循环。
fn prev_track() {
    {
        let mut state = STATE.lock().unwrap();
        if state.playlist.is_empty() {
            return;
        }
        let len = state.playlist.len();
        if state.config.shuffle_play {
            ensure_shuffle_order(&mut state);
            state.shuffle_pos = if state.shuffle_pos == 0 {
                len - 1
            } else {
                state.shuffle_pos - 1
            };
            state.current_index = state.shuffle_order[state.shuffle_pos];
        } else {
            state.current_index = if state.current_index == 0 {
                len - 1
            } else {
                state.current_index - 1
            };
        }
    }
    spawn_loader(0);
}

/// 音量调节
fn adjust_volume(delta: f32) {
    if let Some(ps_arc) = PLAYBACK_STATE.get() {
        let mut ps = ps_arc.lock().unwrap();
        ps.volume = (ps.volume + delta).clamp(0.0, 1.0);
    }
    NEED_REDRAW.store(true, Ordering::Relaxed);
}

/// 曲目结束自动切下一首（driver thread 检测 track_ended 后调用）。
/// 与 next_track 同语义：随机模式在 shuffle_order 中前进，顺序模式 +1 循环。
fn on_track_ended() {
    {
        let mut state = STATE.lock().unwrap();
        if state.playlist.is_empty() {
            return;
        }
        let len = state.playlist.len();
        if state.config.shuffle_play {
            ensure_shuffle_order(&mut state);
            state.shuffle_pos = (state.shuffle_pos + 1) % len;
            state.current_index = state.shuffle_order[state.shuffle_pos];
        } else {
            state.current_index = (state.current_index + 1) % len;
        }
    }
    spawn_loader(0);
}

// =====================================================================
//  Loader：后台线程解码音频文件
//  ---------------------------------------------------------------------
//  retry 用于在解码失败时自动跳到下一首重试，上限为 playlist 长度。
// =====================================================================

fn spawn_loader(retry: usize) {
    let (path, playlist_len) = {
        let state = STATE.lock().unwrap();
        if state.playlist.is_empty() {
            return;
        }
        (
            state.playlist[state.current_index].clone(),
            state.playlist.len(),
        )
    };

    // 超过重试上限：标记全部失败
    if retry >= playlist_len {
        STATE.lock().unwrap().all_failed = true;
        NEED_REDRAW.store(true, Ordering::Relaxed);
        return;
    }

    // 标记加载中：音频回调静音，但 tile 保持可见（is_playing || is_loading）
    if let Some(ps_arc) = PLAYBACK_STATE.get() {
        ps_arc.lock().unwrap().is_loading = true;
    }

    thread::Builder::new()
        .name("music-player-loader".into())
        .spawn(move || {
            let sample_rate = PLAYBACK_STATE
                .get()
                .map(|arc| arc.lock().unwrap().sample_rate)
                .unwrap_or(44100);

            match player::decode_file(&path, sample_rate) {
                Some((pcm, title, duration)) => {
                    if let Some(ps_arc) = PLAYBACK_STATE.get() {
                        let mut ps = ps_arc.lock().unwrap();
                        ps.pcm_data = Arc::new(pcm);
                        ps.cursor = 0;
                        ps.current_title = title;
                        ps.duration_sec = duration;
                        ps.is_playing = true;
                        ps.is_loading = false;
                        ps.track_ended = false;
                    }
                    STATE.lock().unwrap().all_failed = false;
                    NEED_REDRAW.store(true, Ordering::Relaxed);
                    // 加载完成开始播放，tile 需要出现 → 重建布局
                    request_layout_change();
                }
                None => {
                    // 解码失败，按当前模式跳到下一首重试
                    {
                        let mut state = STATE.lock().unwrap();
                        if !state.playlist.is_empty() {
                            let len = state.playlist.len();
                            if state.config.shuffle_play {
                                ensure_shuffle_order(&mut state);
                                state.shuffle_pos = (state.shuffle_pos + 1) % len;
                                state.current_index = state.shuffle_order[state.shuffle_pos];
                            } else {
                                state.current_index = (state.current_index + 1) % len;
                            }
                        }
                    }
                    spawn_loader(retry + 1);
                }
            }
        })
        .ok();
}

// =====================================================================
//  Driver 线程
//  ---------------------------------------------------------------------
//  播放时 30fps 调 request_redraw 驱动动画；检测 track_ended 自动切歌。
//  暂停时空转（200ms 轮询），零开销。
// =====================================================================

fn driver_thread_main() {
    while !SHUTDOWN.load(Ordering::Relaxed) {
        let action = check_playback();
        match action {
            DriverAction::Redraw => {
                request_redraw();
                thread::sleep(FPS_30_INTERVAL);
            }
            DriverAction::Idle => {
                thread::sleep(IDLE_INTERVAL);
            }
        }
    }
}

enum DriverAction {
    Redraw,
    Idle,
}

fn check_playback() -> DriverAction {
    let ps_arc = match PLAYBACK_STATE.get() {
        Some(arc) => arc,
        None => return DriverAction::Idle,
    };

    let mut ps = ps_arc.lock().unwrap();
    if ps.track_ended {
        ps.track_ended = false;
        drop(ps); // 释放锁后再调 on_track_ended（会锁 STATE）
        on_track_ended();
        return DriverAction::Redraw;
    }

    if ps.is_playing {
        DriverAction::Redraw
    } else {
        DriverAction::Idle
    }
}

// =====================================================================
//  配置管理
// =====================================================================

/// 从宿主读取配置值
fn read_config_string(host: &HostApiV3, key: &str) -> Option<String> {
    let get_config = host.get_config?;
    let key_c = CString::new(key).ok()?;
    let mut buf = vec![0u8; 512];
    let len = get_config(
        PLUGIN_ID.as_ptr(),
        key_c.as_ptr(),
        buf.as_mut_ptr() as *mut c_char,
        buf.len() as u32,
    );
    if len == 0 {
        return None;
    }
    let s = std::str::from_utf8(&buf[..len as usize]).ok()?;
    Some(s.to_string())
}

/// 应用配置项（init 和 config_update 共用）
fn apply_config(key: &str, value: &str) {
    let needs_playback_reset = {
        let mut state = STATE.lock().unwrap();
        match key {
            "music_dir" => {
                state.config.music_dir = value.to_string();
                state.playlist = player::scan_music_dir(value, state.config.include_subdirs);
                state.current_index = 0;
                // 重新扫描后 playlist 变化，旧的 shuffle_order 失效，需重新生成
                if state.config.shuffle_play && !state.playlist.is_empty() {
                    state.shuffle_order = generate_shuffle_order(state.playlist.len());
                    // 启动阶段：随机起点（current_index = shuffle_order[0]）
                    // 运行时：保持第 0 首（用户改了目录，从头开始）
                    if !IS_RUNNING.load(Ordering::Relaxed) {
                        state.current_index = state.shuffle_order[0];
                    }
                    state.shuffle_pos = 0;
                } else {
                    state.shuffle_order.clear();
                }
                state.all_failed = false;
                true
            }
            "include_subdirectories" => {
                state.config.include_subdirs = value == "1" || value.eq_ignore_ascii_case("true");
                // 子目录开关变化时需要重新扫描
                state.playlist =
                    player::scan_music_dir(&state.config.music_dir, state.config.include_subdirs);
                state.current_index = 0;
                if state.config.shuffle_play && !state.playlist.is_empty() {
                    state.shuffle_order = generate_shuffle_order(state.playlist.len());
                    if !IS_RUNNING.load(Ordering::Relaxed) {
                        state.current_index = state.shuffle_order[0];
                    }
                    state.shuffle_pos = 0;
                } else {
                    state.shuffle_order.clear();
                }
                state.all_failed = false;
                true
            }
            "shuffle_play" => {
                let new_shuffle = value == "1" || value.eq_ignore_ascii_case("true");
                state.config.shuffle_play = new_shuffle;
                if new_shuffle && !state.playlist.is_empty() {
                    // 生成随机排列
                    state.shuffle_order = generate_shuffle_order(state.playlist.len());
                    if IS_RUNNING.load(Ordering::Relaxed) {
                        // 运行时开启 shuffle：当前播放的歌移到首位，不中断播放
                        let cur = state.current_index;
                        move_to_front(&mut state.shuffle_order, cur);
                        state.shuffle_pos = 0;
                    } else {
                        // 启动阶段：随机起点
                        state.current_index = state.shuffle_order[0];
                        state.shuffle_pos = 0;
                    }
                } else {
                    // 关闭随机：清空顺序表
                    state.shuffle_order.clear();
                }
                false
            }
            "play_pause_key" => {
                if let Some(kc) = parse_key_combo(value) {
                    state.config.play_pause = kc;
                }
                false
            }
            "next_key" => {
                if let Some(kc) = parse_key_combo(value) {
                    state.config.next = kc;
                }
                false
            }
            "prev_key" => {
                if let Some(kc) = parse_key_combo(value) {
                    state.config.prev = kc;
                }
                false
            }
            "volume_up_key" => {
                if let Some(kc) = parse_key_combo(value) {
                    state.config.vol_up = kc;
                }
                false
            }
            "volume_down_key" => {
                if let Some(kc) = parse_key_combo(value) {
                    state.config.vol_down = kc;
                }
                false
            }
            "show_oscilloscope" => {
                state.config.osc_mode = OscMode::from_str(value);
                false
            }
            _ => false,
        }
    };

    // STATE 锁已释放，安全访问 PLAYBACK_STATE
    if needs_playback_reset {
        if let Some(ps_arc) = PLAYBACK_STATE.get() {
            let mut ps = ps_arc.lock().unwrap();
            ps.is_playing = false;
            ps.is_loading = false;
            ps.pcm_data = Arc::new(Vec::new());
            ps.cursor = 0;
            ps.current_title.clear();
            ps.duration_sec = 0.0;
        }
    }

    NEED_REDRAW.store(true, Ordering::Relaxed);
}

// =====================================================================
//  快捷键解析
//  ---------------------------------------------------------------------
//  格式：Mod1+Mod2+...+Key
//  Mod: Ctrl/Shift/Alt/Win
//  Key: A-Z / Up/Down/Left/Right / F1-F12 / Space/Enter/Esc/Tab
// =====================================================================

fn parse_key_combo(s: &str) -> Option<KeyCombo> {
    let parts: Vec<&str> = s.split('+').map(|p| p.trim()).collect();
    if parts.is_empty() {
        return None;
    }

    let mut modifiers = 0u32;
    for part in &parts[..parts.len() - 1] {
        match part.to_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= MOD_CTRL,
            "shift" => modifiers |= MOD_SHIFT,
            "alt" => modifiers |= MOD_ALT,
            "win" | "super" | "meta" => modifiers |= MOD_WIN,
            _ => return None,
        }
    }

    let key_str = parts.last()?.to_lowercase();
    let vk = parse_vk(&key_str)?;
    Some(KeyCombo { modifiers, vk })
}

fn parse_vk(s: &str) -> Option<u32> {
    // 单字母键 A-Z
    if s.len() == 1 {
        let c = s.chars().next()?;
        if c.is_ascii_alphabetic() {
            return Some(c.to_ascii_uppercase() as u32);
        }
    }

    match s {
        "up" => Some(VK_UP),
        "down" => Some(VK_DOWN),
        "left" => Some(VK_LEFT),
        "right" => Some(VK_RIGHT),
        "space" => Some(0x20),
        "enter" | "return" => Some(0x0D),
        "esc" | "escape" => Some(0x1B),
        "tab" => Some(0x09),
        _ => {
            // F1-F12
            if let Some(n_str) = s.strip_prefix('f') {
                if let Ok(n) = n_str.parse::<u32>() {
                    if (1..=12).contains(&n) {
                        return Some(VK_F1 + n - 1);
                    }
                }
            }
            None
        }
    }
}

// =====================================================================
//  渲染
// =====================================================================

/// 播放状态快照（渲染时用，避免持锁）
pub struct PlaybackSnapshot {
    pub is_playing: bool,
    pub pcm_empty: bool,
    pub title: String,
    pub duration: f64,
    pub position: f64,
    pub oscilloscope: Vec<f32>,
    pub osc_head: usize,
}

/// 单行居中消息
fn render_message(
    api: &HostRenderApi,
    target: *const HostTarget,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    dpi_scale: f32,
    text: &str,
) {
    let rect = [left, top, right, bottom];
    draw_text(
        api,
        target,
        &rect,
        text,
        12.0 * dpi_scale,
        COLOR_DIM,
        monitor_plugin_abi::v3::TEXT_ALIGN_CENTER,
    );
}

/// 无音乐状态
fn render_no_music(
    api: &HostRenderApi,
    target: *const HostTarget,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    dpi_scale: f32,
    playlist_empty: bool,
) {
    let row_h = (bottom - top) / 2.0;
    let top_rect = [left, top, right, top + row_h];
    let bot_rect = [left, top + row_h, right, bottom];

    let title = if playlist_empty {
        "🎵 无音乐"
    } else {
        "🎵 无法播放"
    };
    let hint = if playlist_empty {
        "请在设置中配置音乐目录"
    } else {
        "音频文件可能已损坏"
    };

    draw_text(
        api,
        target,
        &top_rect,
        title,
        12.0 * dpi_scale,
        COLOR_WHITE,
        TEXT_ALIGN_LEFT,
    );
    draw_text(
        api,
        target,
        &bot_rect,
        hint,
        10.0 * dpi_scale,
        COLOR_DIM,
        TEXT_ALIGN_LEFT,
    );
}

/// 进度条：左侧当前时间，中间进度条，右侧总时长——三者保持在同一水平线。
/// 整体贴近 cell 底部但留小间距，与示波器底部视觉对齐。
fn render_progress(
    api: &HostRenderApi,
    target: *const HostTarget,
    cell: &[f32; 4],
    ps: &PlaybackSnapshot,
    dpi_scale: f32,
) {
    let [l, r, b] = [cell[0], cell[2], cell[3]];
    let font_size = 10.0 * dpi_scale;
    let time_w = 36.0 * dpi_scale;

    // 时间文本和进度条共用同一水平线，整体贴底（与示波器底部齐平）
    let text_h = font_size * 1.3;
    let text_bottom = b;
    let text_top = text_bottom - text_h;
    let center_y = (text_top + text_bottom) / 2.0;

    let pos_str = format_time(ps.position);
    let dur_str = format_time(ps.duration);
    draw_text(
        api,
        target,
        &[l, text_top, l + time_w, text_bottom],
        &pos_str,
        font_size,
        COLOR_DIM,
        TEXT_ALIGN_LEFT,
    );
    draw_text(
        api,
        target,
        &[r - time_w, text_top, r, text_bottom],
        &dur_str,
        font_size,
        COLOR_DIM,
        TEXT_ALIGN_RIGHT,
    );

    // 进度条与时间文本同高，垂直居中于文本行
    let bar_left = l + time_w + 4.0 * dpi_scale;
    let bar_right = r - time_w - 4.0 * dpi_scale;
    let bar_h = 2.0 * dpi_scale;
    let bar_top = center_y - bar_h / 2.0;
    let bar_bottom = center_y + bar_h / 2.0;

    fill_rect(
        api,
        target,
        &[bar_left, bar_top, bar_right, bar_bottom],
        COLOR_BAR_BG,
    );

    let progress = if ps.duration > 0.0 {
        ((ps.position / ps.duration) as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let fill_right = bar_left + (bar_right - bar_left) * progress;
    if fill_right > bar_left {
        fill_rect(
            api,
            target,
            &[bar_left, bar_top, fill_right, bar_bottom],
            COLOR_HIGHLIGHT,
        );
    }
}

/// 示波器区域渲染
fn render_oscilloscope(
    api: &HostRenderApi,
    target: *const HostTarget,
    area: &[f32; 4],
    ps: &PlaybackSnapshot,
    mode: OscMode,
    dpi_scale: f32,
) {
    match mode {
        OscMode::Off => {}
        OscMode::Wave => oscillator::wave::render_wave(api, target, area, ps, dpi_scale),
        OscMode::Spectrum => {
            oscillator::spectrum::render_spectrum(api, target, area, ps, dpi_scale)
        }
    }
}

// =====================================================================
//  渲染辅助
// =====================================================================

fn request_redraw() {
    if let Some(Some(f)) = REQUEST_REDRAW.get() {
        f(PLUGIN_ID.as_ptr());
    }
}

fn request_layout_change() {
    if let Some(Some(f)) = REQUEST_LAYOUT_CHANGE.get() {
        f(PLUGIN_ID.as_ptr());
    }
}

fn draw_text(
    api: &HostRenderApi,
    target: *const HostTarget,
    rect: &[f32; 4],
    text: &str,
    font_size: f32,
    color: u32,
    align: u32,
) {
    if let Some(f) = api.draw_text {
        let c_text = CString::new(text).unwrap_or_else(|_| CString::new("").unwrap());
        f(
            target,
            rect.as_ptr(),
            c_text.as_ptr(),
            font_size,
            color,
            align,
        );
    }
}

/// draw_text 的 CString 缓存版本：直接接收 *const c_char，跳过 CString::new 分配。
/// 用于高频调用场景（如标题滚动每帧 10+ 次 draw_text）。
fn draw_text_cstr(
    api: &HostRenderApi,
    target: *const HostTarget,
    rect: &[f32; 4],
    text_ptr: *const c_char,
    font_size: f32,
    color: u32,
    align: u32,
) {
    if let Some(f) = api.draw_text {
        f(target, rect.as_ptr(), text_ptr, font_size, color, align);
    }
}

fn fill_rect(api: &HostRenderApi, target: *const HostTarget, rect: &[f32; 4], color: u32) {
    if let Some(f) = api.fill_rect {
        f(target, rect.as_ptr(), color);
    }
}

fn push_clip(api: &HostRenderApi, target: *const HostTarget, rect: &[f32; 4]) {
    if let Some(f) = api.push_clip {
        f(target, rect.as_ptr());
    }
}

fn pop_clip(api: &HostRenderApi, target: *const HostTarget) {
    if let Some(f) = api.pop_clip {
        f(target);
    }
}

fn format_time(sec: f64) -> String {
    let total = sec.max(0.0) as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{:02}:{:02}", m, s)
}
