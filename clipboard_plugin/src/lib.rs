// =====================================================================
//  clipboard_plugin/src/lib.rs
//  ---------------------------------------------------------------------
//  v3 加强型剪贴板插件：剪贴板历史栈 + Ctrl+V 遍历粘贴。
//
//  功能概述：
//    - 监听系统剪贴板变更（WM_CLIPBOARDUPDATE → plugin_clipboard_event）
//    - 记录最近 N 条剪贴板内容（文本 / 文件路径），去重 + 防刷屏
//    - Ctrl+V 遍历模式：按住 Ctrl 连按 V 在历史栈中下移（更早），
//      Shift+V 上移（更新），松开 Ctrl 粘贴选中项，Esc 取消
//    - 自绘 2×1 网格：上行预览内容，下行栈位置 + 类型标签
//
//  状态机：Idle → Standby → Browsing → Idle
//    Idle:     Ctrl 按下 → Standby
//    Standby:  V 按下 → Browsing（拦截）；Ctrl 释放 → Idle
//    Browsing: V 下移 / Shift+V 上移 / Ctrl 释放→粘贴→Idle / Esc→Idle
//
//  粘贴机制：Ctrl 释放时写回选中项到系统剪贴板，
//  spawn 后台线程 sleep 50ms 后 SendInput 模拟 Ctrl+V。
//  不在钩子回调里 sleep——会阻塞全局键盘。
// =====================================================================

mod clipboard_io;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use monitor_plugin_abi::v3::{
    ClipboardEvent, DisplayMode, HostApiV3, HostRenderApi, HostTarget, INPUT_CLIPBOARD,
    INPUT_KEYBOARD, KeyEvent, PluginInfoV3, TEXT_ALIGN_LEFT,
};
use monitor_plugin_abi::{ABI_VERSION_V3, ConfigItem, GridRequest};

// Win32 常量（避免散落的魔法数字）
// 注意：WH_KEYBOARD_LL 的 KBDLLHOOKSTRUCT.vkCode 发送的是 VK_LCONTROL/VK_RCONTROL，
// 而非 VK_CONTROL(0x11)。VK_CONTROL 是 GetKeyState/GetAsyncKeyState 的聚合值。
const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;
const VK_V: u32 = 0x56;
const VK_ESCAPE: u32 = 0x1B;

// 渲染颜色（0xAARRGGBB）
// 仅用两色：白色用于主要内容，灰色用于辅助信息，保持简洁统一。
const COLOR_WHITE: u32 = 0xFFFFFFFF;
const COLOR_DIM: u32 = 0xFF999999;

// 遍历模式超时（ms）：进入 Browsing 后超过此时间无按键自动退出
const BROWSE_TIMEOUT_MS: u64 = 5000;
// 防刷屏窗口（ms）：此时间内的新内容替换栈顶而非入栈
const DEDUP_WINDOW_MS: u64 = 500;
// 粘贴延迟（ms）：写回剪贴板后等待系统就绪再 SendInput
const PASTE_DELAY_MS: u64 = 50;

// =====================================================================
//  静态元数据
// =====================================================================

static CONFIG_ITEMS: [ConfigItem; 1] = [
    ConfigItem {
        key: c"stack_size".as_ptr(),
        label: c"config.stack_size.label".as_ptr(),
        kind: 1,
        default_value: c"10".as_ptr(),
        options: std::ptr::null(),
        description: c"config.stack_size.description".as_ptr(),
    },
];

static PLUGIN_ID: &CStr = c"clipboard";
static PLUGIN_NAME: &CStr = c"plugin.name";
static PLUGIN_VERSION: &CStr = c"0.1.0";
static PLUGIN_AUTHOR: &CStr = c"Creat.Wu";
static PLUGIN_DESC: &CStr = c"plugin.description";

static INFO: PluginInfoV3 = PluginInfoV3 {
    id: PLUGIN_ID.as_ptr(),
    name: PLUGIN_NAME.as_ptr(),
    version: PLUGIN_VERSION.as_ptr(),
    author: PLUGIN_AUTHOR.as_ptr(),
    description: PLUGIN_DESC.as_ptr(),
    config_count: CONFIG_ITEMS.len() as u32,
    configs: CONFIG_ITEMS.as_ptr(),
    grid: GridRequest { rows: 2, cols: 1 },
    input_mask: INPUT_KEYBOARD | INPUT_CLIPBOARD,
    display_mode: DisplayMode::Overlay as u8,
};

// =====================================================================
//  全局状态
// =====================================================================

/// 渲染函数表（init 时从 HostApiV3 获取，静态只读）
static RENDER_API: OnceLock<&'static HostRenderApi> = OnceLock::new();

/// request_redraw 回调（init 时获取，用于键盘事件后立即请求重绘）
static REQUEST_REDRAW: OnceLock<Option<extern "C" fn(plugin_id: *const c_char)>> = OnceLock::new();

/// request_layout_change 回调（init 时获取，用于 tile 可见性变化时重建布局）
static REQUEST_LAYOUT_CHANGE: OnceLock<Option<extern "C" fn(plugin_id: *const c_char)>> =
    OnceLock::new();

/// create_bitmap 回调（init 时获取，用于图片预览）
static CREATE_BITMAP: OnceLock<
    Option<extern "C" fn(data: *const u8, width: u32, height: u32) -> *const std::ffi::c_void>,
> = OnceLock::new();

/// destroy_bitmap 回调（init 时获取，用于释放图片预览资源）
static DESTROY_BITMAP: OnceLock<Option<extern "C" fn(bitmap: *const std::ffi::c_void)>> =
    OnceLock::new();

/// translate 回调（init 时从 HostApiV3 获取，用于插件自绘文本翻译）
static TRANSLATE_FN: OnceLock<extern "C" fn(*const c_char, *const c_char, *mut c_char, u32) -> u32> =
    OnceLock::new();
static PLUGIN_ID_CSTR: OnceLock<CString> = OnceLock::new();

fn init_translate(host: &HostApiV3) {
    if let Some(fn_ptr) = host.translate {
        let _ = TRANSLATE_FN.set(fn_ptr);
    }
}

fn tr(key: &str) -> String {
    let Some(fn_ptr) = TRANSLATE_FN.get() else {
        return key.to_string();
    };
    let Some(plugin_id) = PLUGIN_ID_CSTR.get() else {
        return key.to_string();
    };
    let c_key = match CString::new(key) {
        Ok(c) => c,
        Err(_) => return key.to_string(),
    };
    let mut buf = vec![0u8; 512];
    let written = fn_ptr(
        plugin_id.as_ptr(),
        c_key.as_ptr(),
        buf.as_mut_ptr() as *mut c_char,
        buf.len() as u32,
    );
    if written == 0 {
        return key.to_string();
    }
    String::from_utf8_lossy(&buf[..written as usize - 1]).into_owned()
}

/// fetch 返回值：是否有数据变化需要重绘
static NEED_REDRAW: AtomicBool = AtomicBool::new(true);

/// 抑制下一次剪贴板事件标志。
/// 遍历模式粘贴时，我们主动 write_clipboard 写回选中项，
/// 这会触发 WM_CLIPBOARDUPDATE → plugin_clipboard_event。
/// 若不抑制，刚粘贴的条目会被 push_entry 去重后移到栈顶，
/// 导致历史顺序被打乱（与 Windows Win+V 行为不一致）。
/// 粘贴前置位 true，事件回调检测到后消费并跳过。
static SUPPRESS_NEXT: AtomicBool = AtomicBool::new(false);

/// 剪贴板内容类型
#[derive(Clone)]
pub enum ClipContent {
    /// 文本：纯文本 + 可选的 HTML/RTF 富文本（写回时多格式同时写入）
    Text {
        plain: String,
        html: Option<String>,
        rtf: Option<String>,
    },
    Files(Vec<String>),
    /// 图片：BGRA 像素数据 + 宽高（用于任务栏缩略图预览和写回剪贴板）
    Image {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
}

/// 历史栈条目
#[derive(Clone)]
pub struct ClipEntry {
    pub content: ClipContent,
    pub timestamp: u64,
}

/// 遍历模式状态机
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Idle,
    Standby,
    Browsing,
}

struct State {
    /// 历史栈：back = 栈顶（最新），front = 栈底（最旧）。
    /// 用 VecDeque 以 O(1) 从栈底淘汰旧条目（Vec::remove(0) 是 O(n)）。
    stack: VecDeque<ClipEntry>,
    mode: Mode,
    /// 遍历模式下当前指针（len-1 = 栈顶最新，0 = 栈底最旧）
    browse_index: usize,
    last_clip_time: u64,
    /// 上次按键时间（用于遍历模式超时退出）
    last_key_time: u64,
    config_stack_size: usize,
}

impl State {
    /// const 构造器，用于 static 上下文（State::default 非 const）
    const fn new() -> Self {
        Self {
            stack: VecDeque::new(),
            mode: Mode::Idle,
            browse_index: 0,
            last_clip_time: 0,
            last_key_time: 0,
            config_stack_size: 10,
        }
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());

/// 当前时间戳（毫秒）。通过 HostApi.get_timestamp 或系统时钟获取。
fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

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

    // 保存渲染函数表（静态，生命周期与进程一致）
    if !host_v3.render_api.is_null() {
        let api = unsafe { &*host_v3.render_api };
        let _ = RENDER_API.set(api);
    }
    let _ = REQUEST_REDRAW.set(host_v3.request_redraw);
    let _ = REQUEST_LAYOUT_CHANGE.set(host_v3.request_layout_change);
    let _ = CREATE_BITMAP.set(host_v3.create_bitmap);
    let _ = DESTROY_BITMAP.set(host_v3.destroy_bitmap);
    init_translate(host_v3);
    let _ = PLUGIN_ID_CSTR.set(CString::new(PLUGIN_ID.to_str().unwrap()).unwrap());

    // 首次重绘
    NEED_REDRAW.store(true, Ordering::Relaxed);
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_get_info() -> *const monitor_plugin_abi::v3::PluginInfoV3 {
    &INFO
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_fetch(mask: u32) -> bool {
    // mask bit 0 = 插件整体开关
    if mask & 1 == 0 {
        return false;
    }
    // 只在 Browsing 模式时产生 tile（占用 taskbar 空间）。
    // 平时不显示，进入 Ctrl+V 遍历时才出现。
    let browsing = STATE.lock().unwrap().mode == Mode::Browsing;
    if browsing {
        NEED_REDRAW.store(false, Ordering::Relaxed);
    }
    browsing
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
    let left = rect_arr[0];
    let top = rect_arr[1];
    let right = rect_arr[2];
    let bottom = rect_arr[3];
    let total_h = bottom - top;
    let row_h = total_h / 2.0;

    let state = STATE.lock().unwrap();
    let font_size = 12.0 * dpi_scale;

    match state.mode {
        Mode::Idle => render_idle(
            api, target, left, top, right, bottom, row_h, font_size, &state,
        ),
        Mode::Standby => render_idle(
            api, target, left, top, right, bottom, row_h, font_size, &state,
        ),
        Mode::Browsing => render_browsing(
            api, target, left, top, right, bottom, row_h, font_size, &state,
        ),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_keyboard_hook(event: *const KeyEvent) -> bool {
    if event.is_null() {
        return false;
    }
    let ev = unsafe { &*event };
    /// 键盘事件后的通知类型
    enum Notify {
        None,
        /// 只需重绘（tile 已存在，如遍历切换条目）
        Redraw,
        /// 布局变化（tile 出现/消失，如进入/退出 Browsing）
        Layout,
    }
    let notify;
    let intercept;
    {
        let mut state = STATE.lock().unwrap();
        let now = now_ms();
        // 超时检测：在 handle_key 之前用旧的 last_key_time 检查
        if state.mode == Mode::Browsing && now - state.last_key_time > BROWSE_TIMEOUT_MS {
            state.mode = Mode::Idle;
            notify = Notify::Layout;
            intercept = false;
        } else {
            let was_browsing = state.mode == Mode::Browsing;
            let (rd, ic) = handle_key(&mut state, ev, now);
            let now_browsing = state.mode == Mode::Browsing;
            // Browsing 状态变化（进入/退出）→ Layout；Browsing 内部 → Redraw
            notify = if rd && was_browsing != now_browsing {
                Notify::Layout
            } else if rd {
                Notify::Redraw
            } else {
                Notify::None
            };
            intercept = ic;
        }
    }
    match notify {
        Notify::None => {}
        Notify::Redraw => {
            NEED_REDRAW.store(true, Ordering::Relaxed);
            request_redraw();
        }
        Notify::Layout => {
            // 退出 Browsing 时清除缩略图缓存，释放 bitmap 资源
            clear_thumbnail_cache();
            NEED_REDRAW.store(true, Ordering::Relaxed);
            request_layout_change();
        }
    }
    intercept
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_clipboard_event(_event: *const ClipboardEvent) {
    // 抑制自身写回触发的回调（遍历模式粘贴后，避免历史顺序被打乱）
    if SUPPRESS_NEXT.swap(false, Ordering::Relaxed) {
        return;
    }
    // 不依赖宿主传入的单一 format，主动枚举所有格式取最佳
    if let Some(content) = clipboard_io::read_clipboard_best() {
        let now = now_ms();
        let changed = {
            let mut state = STATE.lock().unwrap();
            push_entry(&mut state, content, now)
        };
        if changed {
            NEED_REDRAW.store(true, Ordering::Relaxed);
            request_redraw();
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_config_update(key: *const c_char, value: *const c_char) {
    let key = unsafe { CStr::from_ptr(key) }
        .to_string_lossy()
        .into_owned();
    let value = unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .into_owned();
    let mut state = STATE.lock().unwrap();
    match key.as_str() {
        "stack_size" => {
            if let Ok(v) = value.parse::<usize>() {
                state.config_stack_size = v.clamp(5, 50);
                while state.stack.len() > state.config_stack_size {
                    state.stack.pop_front();
                }
            }
        }
        _ => {}
    }
    drop(state);
    NEED_REDRAW.store(true, Ordering::Relaxed);
    request_redraw();
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_shutdown() {
    let mut state = STATE.lock().unwrap();
    state.stack.clear();
    state.mode = Mode::Idle;
    drop(state);
    clear_thumbnail_cache();
}

// =====================================================================
//  键盘状态机
//  ---------------------------------------------------------------------
//  返回 (need_redraw, intercept)
// =====================================================================

/// 判断是否为 Ctrl 键（左 Ctrl 或右 Ctrl）。
/// WH_KEYBOARD_LL 发送的是 VK_LCONTROL/VK_RCONTROL，而非 VK_CONTROL。
fn is_ctrl(vk: u32) -> bool {
    vk == VK_LCONTROL || vk == VK_RCONTROL
}

fn handle_key(state: &mut State, ev: &KeyEvent, now: u64) -> (bool, bool) {
    match state.mode {
        Mode::Idle => {
            if is_ctrl(ev.vk) && ev.down && !ev.repeat {
                state.mode = Mode::Standby;
            }
            (false, false)
        }
        Mode::Standby => {
            // Ctrl 释放：回 Idle
            if is_ctrl(ev.vk) && !ev.down {
                state.mode = Mode::Idle;
                return (false, false);
            }
            // Ctrl repeat down：留在 Standby，不拦截
            if is_ctrl(ev.vk) && ev.down {
                return (false, false);
            }
            if ev.vk == VK_V && ev.down && !ev.repeat {
                // 栈空：不进入 Browsing，拦截 V 防止系统粘贴，回 Idle
                if state.stack.is_empty() {
                    state.mode = Mode::Idle;
                    return (true, true);
                }
                state.mode = Mode::Browsing;
                // LIFO：栈顶 = Vec 末尾 = 最新条目，browse_index 直接用 Vec 索引
                state.browse_index = state.stack.len() - 1;
                state.last_key_time = now;
                return (true, true);
            }
            (false, false)
        }
        Mode::Browsing => {
            // Esc：取消，不粘贴
            if ev.vk == VK_ESCAPE && ev.down {
                state.mode = Mode::Idle;
                return (true, true);
            }
            // Ctrl 释放：粘贴选中项
            if is_ctrl(ev.vk) && !ev.down {
                let idx = state.browse_index.min(state.stack.len().saturating_sub(1));
                if idx < state.stack.len() {
                    let entry = state.stack[idx].clone();
                    state.mode = Mode::Idle;
                    // 置抑制标志：write_clipboard 会触发 WM_CLIPBOARDUPDATE，
                    // 抑制该回调以保持历史栈顺序（粘贴的条目不跳到栈顶）
                    SUPPRESS_NEXT.store(true, Ordering::Relaxed);
                    // 异步粘贴：写回剪贴板 → 延迟 → 模拟 Ctrl+V
                    std::thread::spawn(move || {
                        clipboard_io::write_clipboard(&entry);
                        std::thread::sleep(std::time::Duration::from_millis(PASTE_DELAY_MS));
                        simulate_paste();
                    });
                } else {
                    state.mode = Mode::Idle;
                }
                // 需要重绘（状态变了），但不拦截 Ctrl up——
                // 让系统正确知道 Ctrl 释放了，避免系统状态不一致导致卡住。
                return (true, false);
            }
            // Ctrl repeat down：忽略，不拦截（让系统正确处理 Ctrl 状态）
            if is_ctrl(ev.vk) && ev.down {
                return (false, false);
            }
            // V：遍历。LIFO 语义：browse_index 直接是 Vec 索引，
            // 栈顶=len-1（最新），栈底=0（最旧）。
            // V 每按一次往更旧走（index 减小），到栈底后再按循环回栈顶。
            if ev.vk == VK_V && ev.down && !ev.repeat {
                state.last_key_time = now;
                if state.browse_index > 0 {
                    state.browse_index -= 1;
                } else {
                    // 到栈底了，循环回栈顶
                    state.browse_index = state.stack.len() - 1;
                }
                return (true, true);
            }
            (false, false)
        }
    }
}

// =====================================================================
//  模拟 Ctrl+V 粘贴
// =====================================================================

fn simulate_paste() {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
            SendInput, VIRTUAL_KEY,
        };
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_V};

        fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: if up {
                            KEYEVENTF_KEYUP
                        } else {
                            KEYBD_EVENT_FLAGS(0)
                        },
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        }

        let inputs = [
            key(VK_CONTROL, false),
            key(VK_V, false),
            key(VK_V, true),
            key(VK_CONTROL, true),
        ];
        unsafe {
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

// =====================================================================
//  栈管理
// =====================================================================

/// 入栈一条剪贴板内容。返回 true 表示栈内容有变化（需要重绘）。
///
/// 去重策略：遍历整个栈，移除所有与新内容相同的旧条目，然后 push 新条目到栈顶。
/// 这样"以新入的为主"——新条目始终在栈顶，旧重复项被清除。
fn push_entry(state: &mut State, content: ClipContent, now: u64) -> bool {
    // 全栈去重：移除所有与新内容相同的条目
    let before_len = state.stack.len();
    state
        .stack
        .retain(|e| !is_same_content(&e.content, &content));
    let deduped = state.stack.len() != before_len;

    // 防刷屏：DEDUP_WINDOW_MS 内的新内容替换栈顶（连续快速复制的场景）
    if now - state.last_clip_time < DEDUP_WINDOW_MS && !state.stack.is_empty() && !deduped {
        let top = state.stack.back_mut().unwrap();
        top.content = content;
        top.timestamp = now;
    } else {
        state.stack.push_back(ClipEntry {
            content,
            timestamp: now,
        });
        // 超容量时移除栈底（最旧的）
        while state.stack.len() > state.config_stack_size {
            state.stack.pop_front();
        }
    }
    state.last_clip_time = now;
    true
}

fn is_same_content(a: &ClipContent, b: &ClipContent) -> bool {
    match (a, b) {
        (ClipContent::Text { plain: x, .. }, ClipContent::Text { plain: y, .. }) => x == y,
        (ClipContent::Files(x), ClipContent::Files(y)) => x == y,
        (
            ClipContent::Image {
                width: w1,
                height: h1,
                bgra: d1,
            },
            ClipContent::Image {
                width: w2,
                height: h2,
                bgra: d2,
            },
        ) => w1 == w2 && h1 == h2 && d1 == d2,
        _ => false,
    }
}

// =====================================================================
//  自绘渲染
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

/// 空闲模式渲染：上行显示图标 + 状态，下行显示记录数。
fn render_idle(
    api: &HostRenderApi,
    target: *const HostTarget,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    row_h: f32,
    font_size: f32,
    state: &State,
) {
    let top_rect = [left, top, right, top + row_h];
    let bot_rect = [left, top + row_h, right, bottom];

    let title = if state.stack.is_empty() {
        tr("status.empty")
    } else {
        tr("status.clipboard")
    };
    draw_text(
        api,
        target,
        &top_rect,
        &title,
        font_size,
        COLOR_WHITE,
        TEXT_ALIGN_LEFT,
    );

    let summary = if state.stack.is_empty() {
        String::new()
    } else {
        let kind = content_kind_label(state.stack.back().unwrap());
        format!("{} {} · {}", state.stack.len(), tr("unit.items"), kind)
    };
    draw_text(
        api,
        target,
        &bot_rect,
        &summary,
        font_size,
        COLOR_DIM,
        TEXT_ALIGN_LEFT,
    );
}

/// 遍历模式渲染：上行预览内容，下行栈位置 + 类型标签。
/// 图片类型时上行绘制缩略图（等比缩放居中），其他类型显示文本预览。
fn render_browsing(
    api: &HostRenderApi,
    target: *const HostTarget,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    row_h: f32,
    font_size: f32,
    state: &State,
) {
    let top_rect = [left, top, right, top + row_h];
    let bot_rect = [left, top + row_h, right, bottom];

    if state.stack.is_empty() {
        let empty = tr("status.empty_paren");
        draw_text(
            api,
            target,
            &top_rect,
            &empty,
            font_size,
            COLOR_DIM,
            TEXT_ALIGN_LEFT,
        );
        return;
    }

    let idx = state.browse_index.min(state.stack.len() - 1);
    let entry = &state.stack[idx];

    // 图片：在上行区域绘制等比缩放的缩略图（带缓存）
    if let ClipContent::Image {
        width,
        height,
        bgra,
    } = &entry.content
    {
        render_image_thumbnail(
            api, target, &top_rect, *width, *height, bgra, font_size, idx,
        );
    } else {
        // 非图片条目：清除缓存的 bitmap（切到文字条目时释放旧图）
        clear_thumbnail_cache();
        let preview = build_preview(entry);
        draw_text(
            api,
            target,
            &top_rect,
            &preview,
            font_size,
            COLOR_WHITE,
            TEXT_ALIGN_LEFT,
        );
    }

    let pos = format!(
        "{} / {}  ·  {}",
        idx + 1,
        state.stack.len(),
        content_kind_label(entry)
    );
    draw_text(
        api,
        target,
        &bot_rect,
        &pos,
        font_size,
        COLOR_DIM,
        TEXT_ALIGN_LEFT,
    );
}

// ---- 缩略图缓存 ----

thread_local! {
    /// 缩略图 bitmap 缓存：只在 browse_index 变化时重建，避免每帧创建/销毁。
    /// bitmap 指针 + 对应的 index，index 不匹配时销毁旧 bitmap 重建。
    static THUMB_CACHE: RefCell<ThumbCache> = const { RefCell::new(ThumbCache::NONE) };
}

struct ThumbCache {
    bitmap: Option<*const std::ffi::c_void>,
    index: Option<usize>,
}

impl ThumbCache {
    const NONE: ThumbCache = ThumbCache {
        bitmap: None,
        index: None,
    };
}

/// 清除缩略图缓存：销毁已缓存的 bitmap 并重置 index。
/// 在切到非图片条目、退出 Browsing 模式时调用。
fn clear_thumbnail_cache() {
    THUMB_CACHE.with(|cache| {
        let mut c = cache.borrow_mut();
        if let Some(bmp) = c.bitmap.take() {
            if let Some(Some(destroy_fn)) = DESTROY_BITMAP.get() {
                destroy_fn(bmp);
            }
        }
        c.index = None;
    });
}

/// 在指定区域内绘制图片缩略图（等比缩放、居中）。
/// 使用 thread_local 缓存 bitmap，仅在 browse_index 变化时重建。
fn render_image_thumbnail(
    api: &HostRenderApi,
    target: *const HostTarget,
    rect: &[f32; 4],
    img_w: u32,
    img_h: u32,
    bgra: &[u8],
    font_size: f32,
    idx: usize,
) {
    let (create_fn, destroy_fn) = match (CREATE_BITMAP.get(), DESTROY_BITMAP.get()) {
        (Some(Some(c)), Some(Some(d))) => (*c, *d),
        _ => {
            let label = format!("{}×{}", img_w, img_h);
            draw_text(
                api,
                target,
                rect,
                &label,
                font_size,
                COLOR_DIM,
                monitor_plugin_abi::v3::TEXT_ALIGN_LEFT,
            );
            return;
        }
    };

    let [l, t, r, b] = *rect;
    let area_w = r - l;
    let area_h = b - t;

    let margin = 2.0;
    let max_w = area_w - margin * 2.0;
    let max_h = area_h - margin * 2.0;
    let scale = (max_w / img_w as f32).min(max_h / img_h as f32).min(1.0);
    let dst_w = img_w as f32 * scale;
    let dst_h = img_h as f32 * scale;
    let dst_l = l + (area_w - dst_w) / 2.0;
    let dst_t = t + (area_h - dst_h) / 2.0;
    let dst_rect = [dst_l, dst_t, dst_l + dst_w, dst_t + dst_h];

    // 从缓存获取或重建 bitmap
    let bitmap = THUMB_CACHE.with(|cache| {
        let mut c = cache.borrow_mut();
        if c.index == Some(idx) {
            if let Some(bmp) = c.bitmap {
                return bmp;
            }
        }
        // index 变了或缓存为空：销毁旧的，创建新的
        if let Some(old) = c.bitmap.take() {
            destroy_fn(old);
        }
        let bmp = create_fn(bgra.as_ptr(), img_w, img_h);
        if !bmp.is_null() {
            c.bitmap = Some(bmp);
            c.index = Some(idx);
        }
        bmp
    });

    if bitmap.is_null() {
        let label = format!("{}×{}", img_w, img_h);
        draw_text(
            api,
            target,
            rect,
            &label,
            font_size,
            COLOR_DIM,
            monitor_plugin_abi::v3::TEXT_ALIGN_LEFT,
        );
        return;
    }
    draw_bitmap(api, target, bitmap, &dst_rect);
}

/// 构造预览文本（纯文字，无 emoji 前缀，保持 UI 整洁）。
fn build_preview(entry: &ClipEntry) -> String {
    match &entry.content {
        ClipContent::Text { plain, .. } => {
            let lines: Vec<&str> = plain.lines().take(2).collect();
            let mut preview = lines.join(" ");
            let max_chars = 20;
            if preview.chars().count() > max_chars {
                let truncated: String = preview.chars().take(max_chars).collect();
                preview = format!("{}…", truncated);
            }
            preview
        }
        ClipContent::Files(paths) => {
            if paths.len() == 1 {
                let unknown = tr("status.unknown_file");
                let name = std::path::Path::new(&paths[0])
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&unknown);
                truncate_str(name, 20)
            } else {
                format!("{} {}", paths.len(), tr("unit.files"))
            }
        }
        ClipContent::Image { width, height, .. } => {
            format!("{}×{}", width, height)
        }
    }
}

fn truncate_str(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let t: String = s.chars().take(max).collect();
        format!("{}…", t)
    } else {
        s.to_string()
    }
}

fn content_kind_label(entry: &ClipEntry) -> String {
    match &entry.content {
        ClipContent::Text { html: Some(_), .. } => tr("kind.rich_text"),
        ClipContent::Text { .. } => tr("kind.text"),
        ClipContent::Files(_) => tr("kind.files"),
        ClipContent::Image { .. } => tr("kind.image"),
    }
}

// =====================================================================
//  渲染辅助：封装 HostRenderApi 调用
// =====================================================================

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
        // draw_text 是 extern "C" fn（非 unsafe），Rust 2024 无需 unsafe 块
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

fn draw_bitmap(
    api: &HostRenderApi,
    target: *const HostTarget,
    bitmap: *const std::ffi::c_void,
    dst_rect: &[f32; 4],
) {
    if let Some(f) = api.draw_bitmap {
        f(target, bitmap, dst_rect.as_ptr(), std::ptr::null());
    }
}
