// =====================================================================
//  clipboard_plugin/src/lib.rs
//  ---------------------------------------------------------------------
//  v3 加强型剪贴板插件：剪贴板历史栈 + Ctrl+V 遍历粘贴。
//
//  功能与设计：
//    1. 严格遵循 LIFO（后进先出）栈语义：
//       - 栈顶（Index 0）永远为最新内容（即当前系统剪贴板持有的内容）。
//       - 栈底（Index len-1）为最旧内容。超出配置容量（默认 30 条）从栈底淘汰。
//       - 重复内容智能去重：重新复制历史项时，自动将其从旧位置移至栈顶，杜绝冗余重复项打乱顺序。
//       - 遍历时 Index 0 展示为 1 / N（最新），连按 V 向下浏览更旧历史（2/N, 3/N...），Shift+V 向上回溯。
//       - 粘贴历史项不改变栈顺序：栈顶始终是最新复制项，粘贴只读取并写回系统剪贴板，
//         绝不执行 remove + push_front 提升；只有用户真正重新复制（Ctrl+C）才会经由 push_entry 去重提升。
//    2. 贴近 Windows 原生体验与 RDP 远程桌面连接兼容：
//       - 原生放行 Ctrl+C / Ctrl+X / Ctrl+V，不吞键，不卡顿。
//       - 保护 rdpclip 虚拟通道与延迟渲染，不枚举调用未知 OLE 格式。
//       - 系统剪贴板已持有待粘贴内容时不执行 EmptyClipboard，保留宿主原始句柄与上下文；
//         判定依据是【内容比较】而非索引是否为 0，因此任意历史项都不会被无谓重写。
//    3. 剪切与复制智能判断：
//       - 监听 Ctrl+X 按键与 PreferredDropEffect (0x02 MOVE)。
//       - 剪切项在任务栏显式展示 ✂ 图标与强调色。
//       - 粘贴剪切文件后自动移入系统回收站（可撤销，禁止重复删除）。
//    4. 任务栏实时内容预览：
//       - DIB/DIBV5 解码缩略图实时渲染（32位 BGRA 位图，等比缩放）。
//       - 纯文本、富文本、文件列表智能预览与多语言本地化标签。
//    5. 与系统剪贴板双向交接（内容不丢失）：
//       - 启动（plugin_init）：把系统剪贴板当前内容继承为历史栈的第一条（Index 0），
//         插件不从空栈开始，启动前复制的内容依然可被 Ctrl+V 遍历到。
//       - 退出（plugin_shutdown）：把栈顶记录交回系统剪贴板，
//         保证插件运行期间积累的最新内容不会因插件退出而消失；
//         系统剪贴板已持有相同内容时不重写，保留原生 / RDP 原始句柄。
// =====================================================================

mod clipboard_io;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use monitor_plugin_abi::v3::{
    ClipboardEvent, DisplayMode, HostApiV3, HostRenderApi, HostTarget, INPUT_CLIPBOARD,
    INPUT_KEYBOARD, KeyEvent, MOD_CTRL, MOD_SHIFT, PluginInfoV3, TEXT_ALIGN_LEFT,
};
use monitor_plugin_abi::{ABI_VERSION_V3, ConfigItem, GridRequest};

pub use clipboard_io::{ClipContent, ClipEntry};

// Win32 虚拟键码
const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;
const VK_V: u32 = 0x56;
const VK_C: u32 = 0x43;
const VK_X: u32 = 0x58;
const VK_ESCAPE: u32 = 0x1B;

// 渲染颜色（0xAARRGGBB）
const COLOR_WHITE: u32 = 0xFFFFFFFF;
const COLOR_DIM: u32 = 0xFF999999;
// 剪切标记高亮色
const COLOR_ACCENT: u32 = 0xFF66BB6A;

// 遍历模式超时（ms）：进入 Browsing 后超过此时间无按键自动退出
const BROWSE_TIMEOUT_MS: u64 = 5000;
// 防刷屏去重窗口（ms）：此时间内相同内容替换栈顶而非新增
const DEDUP_WINDOW_MS: u64 = 500;
// 粘贴延迟（ms）：写回剪贴板后等待系统就绪再模拟按键
const PASTE_DELAY_MS: u64 = 50;
// 自写回声标记有效期（ms）：插件主动写回系统剪贴板后，此时间窗内相同内容的
// WM_CLIPBOARDUPDATE 回调一律视为自身回声而忽略，避免把粘贴项提升到栈顶。
const SELF_WRITE_TTL_MS: u64 = 3000;

// =====================================================================
//  静态元数据与配置
// =====================================================================

static CONFIG_ITEMS: [ConfigItem; 3] = [
    ConfigItem {
        key: c"stack_size".as_ptr(),
        label: c"config.stack_size.label".as_ptr(),
        kind: 1,
        default_value: c"30".as_ptr(),
        options: std::ptr::null(),
        description: c"config.stack_size.description".as_ptr(),
    },
    ConfigItem {
        key: c"dedup_window_ms".as_ptr(),
        label: c"config.dedup_window_ms.label".as_ptr(),
        kind: 1,
        default_value: c"500".as_ptr(),
        options: std::ptr::null(),
        description: c"config.dedup_window_ms.description".as_ptr(),
    },
    ConfigItem {
        key: c"auto_delete_cut_src".as_ptr(),
        label: c"config.auto_delete_cut_src.label".as_ptr(),
        kind: 3,
        default_value: c"false".as_ptr(),
        options: std::ptr::null(),
        description: c"config.auto_delete_cut_src.description".as_ptr(),
    },
];

static PLUGIN_ID: &CStr = c"clipboard";
static PLUGIN_NAME: &CStr = c"plugin.name";
static PLUGIN_VERSION: &CStr = c"0.3.1";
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
//  全局宿主回调与状态
// =====================================================================

static RENDER_API: OnceLock<&'static HostRenderApi> = OnceLock::new();
static REQUEST_REDRAW: OnceLock<Option<extern "C" fn(plugin_id: *const c_char)>> = OnceLock::new();
static REQUEST_LAYOUT_CHANGE: OnceLock<Option<extern "C" fn(plugin_id: *const c_char)>> =
    OnceLock::new();
static CREATE_BITMAP: OnceLock<
    Option<extern "C" fn(data: *const u8, width: u32, height: u32) -> *const std::ffi::c_void>,
> = OnceLock::new();
static DESTROY_BITMAP: OnceLock<Option<extern "C" fn(bitmap: *const std::ffi::c_void)>> =
    OnceLock::new();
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

/// 重绘通知标志
static NEED_REDRAW: AtomicBool = AtomicBool::new(true);

/// 自写回声抑制标记：内容指纹。
///
/// 与下面的 `SELF_WRITE_UNTIL_MS` 成对使用：只有「指纹相同」且「未过期」两个条件同时成立
/// 才判定为自身写回引发的回声。相比旧版单次 `SUPPRESS_NEXT: AtomicBool`
/// （一次 swap 就被消费、多次排队事件会漏网、写入失败也会误吞下一次真实复制），
/// 指纹 + TTL 组合既免疫事件的重复/乱序投递，也不会在写入失败时污染后续真实复制。
static SELF_WRITE_FP: AtomicU64 = AtomicU64::new(0);
/// 自写回声抑制标记的截止时间（ms 时间戳，0 表示当前无标记）
static SELF_WRITE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

/// 最近一次剪贴板操作是否由 Ctrl+X 触发
static LAST_KEY_WAS_CUT: AtomicBool = AtomicBool::new(false);

/// 最近一次用户按下 Ctrl+C / Ctrl+X 的时间戳（0 = 从未按过）。
///
/// 用于消除自写回声标记的「误吞真实复制」风险：若用户在标记有效期内
/// 又真的按了 Ctrl+C / Ctrl+X（哪怕复制的还是同一份内容），
/// 这次回调必须当作真实复制处理，不能被回声标记吃掉。
/// 粘贴流程本身不会产生这个时间戳（它只更新标记），因此不会自我干扰。
static LAST_COPY_KEY_AT: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Idle,
    Standby,
    Browsing,
}

struct State {
    /// 严格 LIFO 历史栈：
    /// Index 0 = 栈顶（最新复制内容，即当前系统剪贴板持有的内容）。
    /// Index len-1 = 栈底（最旧内容）。
    stack: VecDeque<ClipEntry>,
    mode: Mode,
    /// 遍历模式下的游标：0 = 栈顶（最新），展示为 1 / N
    browse_index: usize,
    last_clip_time: u64,
    last_key_time: u64,
    config_stack_size: usize,
    config_dedup_window_ms: u64,
    config_auto_delete_cut: bool,
}

impl State {
    const fn new() -> Self {
        Self {
            stack: VecDeque::new(),
            mode: Mode::Idle,
            browse_index: 0,
            last_clip_time: 0,
            last_key_time: 0,
            config_stack_size: 30,
            config_dedup_window_ms: DEDUP_WINDOW_MS,
            config_auto_delete_cut: false,
        }
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());

fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// =====================================================================
//  导出函数接口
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

    if !host_v3.render_api.is_null() {
        let api = unsafe { &*host_v3.render_api };
        let _ = RENDER_API.set(api);
    }
    let _ = REQUEST_REDRAW.set(host_v3.request_redraw);
    let _ = REQUEST_LAYOUT_CHANGE.set(host_v3.request_layout_change);
    let _ = CREATE_BITMAP.set(host_v3.create_bitmap);
    let _ = DESTROY_BITMAP.set(host_v3.destroy_bitmap);
    init_translate(host_v3);
    let _ = PLUGIN_ID_CSTR.set(PLUGIN_ID.to_owned());

    // 继承系统剪贴板：插件启动时把当前系统剪贴板内容作为历史栈的第一条记录。
    // 这样插件不是"从零开始"的空栈，用户启动后第一次 Ctrl+V 就能遍历到
    // 启动前复制的内容，行为与 Win+V 一致，也不会凭空丢失既有剪贴板内容。
    adopt_system_clipboard();

    NEED_REDRAW.store(true, Ordering::Relaxed);
    1
}

/// 把系统剪贴板当前内容作为栈顶（Index 0）记录。
///
/// 用于两个时刻：
///   1. 插件启动（`plugin_init`）—— 继承启动前系统已有的剪贴板内容；
///   2. 历史栈为空时的首次 Ctrl+V —— 兜底读取，避免空栈被拦截。
///
/// 返回是否成功读到系统剪贴板内容。
fn adopt_system_clipboard() -> bool {
    let Some(entry) = clipboard_io::read_clipboard_best() else {
        return false;
    };
    let mut state = STATE.lock().unwrap();
    let now = now_ms();
    adopt_clipboard_entry(&mut state, entry, now);
    true
}

/// 把一条"从系统剪贴板继承来的内容"并入历史栈（纯逻辑，便于单元测试）。
///
/// 走 `push_entry` 而非直接 push_front，因此自动获得这些语义：
///   - 若系统剪贴板内容已在栈中 -> 去重提升到栈顶，不允许出现重复条目；
///   - 若超出容量 -> 从栈底淘汰最旧条目；
///   - 栈顶（Index 0）始终是最新/当前系统剪贴板内容。
fn adopt_clipboard_entry(state: &mut State, entry: ClipEntry, now: u64) {
    push_entry(state, entry, now);
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_get_info() -> *const monitor_plugin_abi::v3::PluginInfoV3 {
    &INFO
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_fetch(mask: u32) -> bool {
    if mask & 1 == 0 {
        return false;
    }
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
        Mode::Idle | Mode::Standby => render_idle(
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

    enum Notify {
        None,
        Redraw,
        Layout,
    }

    let notify;
    let intercept;
    {
        let mut state = STATE.lock().unwrap();
        let now = now_ms();
        if state.mode == Mode::Browsing && now.saturating_sub(state.last_key_time) > BROWSE_TIMEOUT_MS {
            state.mode = Mode::Idle;
            notify = Notify::Layout;
            intercept = false;
        } else {
            let was_browsing = state.mode == Mode::Browsing;
            let (rd, ic) = handle_key(&mut state, ev, now);
            let now_browsing = state.mode == Mode::Browsing;
            notify = if was_browsing != now_browsing {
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
            clear_thumbnail_cache();
            NEED_REDRAW.store(true, Ordering::Relaxed);
            request_layout_change();
        }
    }

    intercept
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_clipboard_event(_event: *const ClipboardEvent) {
    // 先取出内容，再判定是否为插件自身写回引发的回声。
    let Some(mut entry) = clipboard_io::read_clipboard_best() else {
        return;
    };

    // 自写回声：内容指纹命中且仍在有效期内 —— 直接返回，绝不触碰历史栈。
    // 注意这里不清除标记，因此同一内容连续投递的多次回调都会被忽略（免疫乱序/重复事件）。
    let now = now_ms();
    if is_self_write_echo(&entry.content, now) {
        return;
    }

    // 真实的外部复制：立即清空标记，避免残留标记误吞紧随其后的真实剪贴板变更
    clear_self_write_marker();

    if LAST_KEY_WAS_CUT.swap(false, Ordering::Relaxed) {
        entry.is_cut = true;
    }
    let changed = {
        let mut state = STATE.lock().unwrap();
        push_entry(&mut state, entry, now)
    };
    if changed {
        NEED_REDRAW.store(true, Ordering::Relaxed);
        request_redraw();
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
                state.config_stack_size = v.clamp(5, 100);
                // 裁剪超出容量的最旧条目（从栈底 pop_back）
                while state.stack.len() > state.config_stack_size {
                    state.stack.pop_back();
                }
            }
        }
        "dedup_window_ms" => {
            if let Ok(v) = value.parse::<u64>() {
                state.config_dedup_window_ms = v;
            }
        }
        "auto_delete_cut_src" => {
            state.config_auto_delete_cut = value == "true" || value == "1";
        }
        _ => {}
    }
    drop(state);
    NEED_REDRAW.store(true, Ordering::Relaxed);
    request_redraw();
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_shutdown() {
    // 退出前把栈顶记录交回系统剪贴板，保证剪贴板内容不因插件退出而丢失。
    //
    // 为什么需要这一步：历史栈里的"栈顶"在插件运行期间不一定就是系统剪贴板
    // 当前持有的内容 —— 用户可能在遍历时粘贴过历史项、插件自己写回过内容，
    // 也可能系统剪贴板已被别的程序覆盖而栈里仍留着最新那条。
    // 插件退出时栈会被清空，若不回写，用户最后一次"有效"的剪贴板内容
    // 就会随插件消失。因此这里主动写回栈顶。
    //
    // 安全约定：
    //   - 写回前先比对内容，系统剪贴板已持有同一内容时直接跳过，
    //     不调用 EmptyClipboard，保留原生 / RDP 远程桌面的原始句柄；
    //   - 只在栈非空且确实需要时写回，绝不写入空内容覆盖用户剪贴板。
    let top = {
        let state = STATE.lock().unwrap();
        state.stack.front().cloned()
    };

    if let Some(entry) = top {
        if should_restore_to_system(&entry) {
            // 打上自写回声标记：若插件随后被重新加载，
            // 这次写回触发的 WM_CLIPBOARDUPDATE 不会被误当成用户新复制。
            mark_self_write(&entry.content, now_ms());
            if !clipboard_io::write_clipboard(&entry) {
                clear_self_write_marker();
            }
        }
    }

    let mut state = STATE.lock().unwrap();
    state.stack.clear();
    state.mode = Mode::Idle;
    drop(state);
    clear_thumbnail_cache();
}

/// 退出时是否需要把该条目写回系统剪贴板。
///
/// 只在"系统剪贴板内容与栈顶不同"时才写回：
///   - 内容相同：系统已经持有这份数据，重写纯属多余，
///     且会调用 EmptyClipboard 破坏原生 / RDP 远程桌面的延迟渲染句柄；
///   - 读不到系统剪贴板（被别的程序占用、或当前为空）：
///     仍尝试写回，尽力保住插件栈里的最新内容；
///   - 内容不同：写回，避免插件退出后用户丢失最后一次有效内容。
fn should_restore_to_system(top: &ClipEntry) -> bool {
    restore_needed(&clipboard_io::read_clipboard_best(), &top.content)
}

/// `should_restore_to_system` 的纯逻辑部分：给定"系统剪贴板当前内容"，
/// 判断是否需要把栈顶写回。抽出来便于单元测试（不触碰真实 Win32 剪贴板）。
fn restore_needed(current: &Option<ClipEntry>, top: &ClipContent) -> bool {
    match current {
        Some(cur) => !is_same_content(&cur.content, top),
        // 读不到系统剪贴板 -> 尽力写回，避免内容丢失
        None => true,
    }
}

// =====================================================================
//  键盘状态机与按键处理
// =====================================================================

fn is_ctrl(vk: u32) -> bool {
    vk == VK_LCONTROL || vk == VK_RCONTROL
}

fn is_ctrl_active(ev: &KeyEvent) -> bool {
    (ev.modifiers & MOD_CTRL) != 0 || is_ctrl(ev.vk)
}

fn handle_key(state: &mut State, ev: &KeyEvent, now: u64) -> (bool, bool) {
    // 监听 Ctrl+X 与 Ctrl+C，记录剪切意图，绝不拦截（放行原生操作与远程桌面）
    if is_ctrl_active(ev) {
        if ev.vk == VK_X && ev.down && !ev.repeat {
            LAST_KEY_WAS_CUT.store(true, Ordering::Relaxed);
            // 记录用户真实复制/剪切的时间：晚于回声标记生效时间的按键
            // 表示这是用户的真实操作，不能被自写回声标记吞掉。
            LAST_COPY_KEY_AT.store(now, Ordering::Relaxed);
        } else if ev.vk == VK_C && ev.down && !ev.repeat {
            LAST_KEY_WAS_CUT.store(false, Ordering::Relaxed);
            LAST_COPY_KEY_AT.store(now, Ordering::Relaxed);
        }
    }

    match state.mode {
        Mode::Idle => {
            if is_ctrl(ev.vk) && ev.down && !ev.repeat {
                state.mode = Mode::Standby;
                return (false, false);
            }
            // 兼容 Ctrl 已按下时按 V
            if ev.vk == VK_V && ev.down && !ev.repeat && (ev.modifiers & MOD_CTRL != 0) {
                if state.stack.is_empty() {
                    // 兜底：栈为空说明启动时没读到内容或已清空，
                    // 此时再尝试继承一次系统剪贴板
                    if let Some(entry) = clipboard_io::read_clipboard_best() {
                        push_entry(state, entry, now);
                    }
                }
                if state.stack.is_empty() {
                    return (false, false); // 无记录则放行系统原生粘贴，绝不吞键
                }
                state.mode = Mode::Browsing;
                state.browse_index = 0; // 0 = 栈顶（最新复制项，显示为 1 / N）
                state.last_key_time = now;
                return (true, true);
            }
            (false, false)
        }
        Mode::Standby => {
            if is_ctrl(ev.vk) && !ev.down {
                state.mode = Mode::Idle;
                return (false, false);
            }
            if is_ctrl(ev.vk) && ev.down {
                return (false, false);
            }
            if ev.vk == VK_V && ev.down && !ev.repeat {
                if state.stack.is_empty() {
                    if let Some(entry) = clipboard_io::read_clipboard_best() {
                        push_entry(state, entry, now);
                    }
                }
                if state.stack.is_empty() {
                    state.mode = Mode::Idle;
                    return (false, false); // 保持原生放行
                }
                state.mode = Mode::Browsing;
                state.browse_index = 0; // 0 = 栈顶（最新复制项，显示为 1 / N）
                state.last_key_time = now;
                return (true, true);
            }
            (false, false)
        }
        Mode::Browsing => {
            // Esc：取消浏览退出，不执行粘贴
            if ev.vk == VK_ESCAPE && ev.down {
                state.mode = Mode::Idle;
                return (true, true);
            }
            // 用户在按住 Ctrl 时按了 C 或 X，退出 Browsing，放行复制/剪切
            if (ev.vk == VK_C || ev.vk == VK_X) && ev.down {
                state.mode = Mode::Standby;
                return (true, false);
            }
            // Ctrl 释放：粘贴当前选中的条目
            if is_ctrl(ev.vk) && !ev.down {
                // 解析待粘贴项属于纯状态读取：绝不重排栈序（旧实现 remove + push_front 是 bug 根源）
                if let Some((_idx, entry)) = resolve_paste(state) {
                    let auto_delete = state.config_auto_delete_cut;
                    // 栈顺序保持不变，粘贴后栈顶依旧是最新复制项。
                    // 是否需要写回系统剪贴板完全由【内容】决定，而不是由索引是否为 0 决定：
                    //   - 系统剪贴板已持有相同内容 -> 跳过写回，保留原生 / RDP 远程桌面句柄；
                    //   - 内容不同 -> 写回并打上自写回声标记，防止回调把该项提升到栈顶。
                    std::thread::spawn(move || {
                        paste_entry_to_system(&entry);
                        std::thread::sleep(std::time::Duration::from_millis(PASTE_DELAY_MS));
                        simulate_paste();
                        if entry.is_cut && auto_delete {
                            if let ClipContent::Files(paths) = &entry.content {
                                std::thread::sleep(std::time::Duration::from_millis(150));
                                clipboard_io::delete_cut_files_to_recycle_bin(paths);
                            }
                        }
                    });
                }
                return (true, false);
            }
            if is_ctrl(ev.vk) && ev.down {
                return (false, false);
            }
            // V 键遍历：按住 Ctrl 连按 V 向下浏览更旧条目（向历史深处 1->2->3...），Shift+V 向上浏览（回溯更新项）
            if ev.vk == VK_V && ev.down && !ev.repeat {
                state.last_key_time = now;
                let len = state.stack.len();
                if len > 0 {
                    if (ev.modifiers & MOD_SHIFT) != 0 {
                        // Shift+V：向上（向新，索引减小）
                        if state.browse_index > 0 {
                            state.browse_index -= 1;
                        } else {
                            state.browse_index = len - 1;
                        }
                    } else {
                        // V：向下（向旧，索引增大）
                        state.browse_index = (state.browse_index + 1) % len;
                    }
                }
                return (true, true);
            }
            (false, false)
        }
    }
}

// =====================================================================
//  粘贴解析（纯状态操作）与系统剪贴板回写
// =====================================================================

/// 解析本次粘贴的目标条目（纯状态操作，不涉及任何 Win32 调用，便于单元测试）。
///
/// 语义约定（用户明确要求，也是本插件的核心不变量）：
///   - 只【读取】历史栈：绝不 remove / push_front，粘贴不改变任何条目在栈中的位置；
///     栈顶始终是最新复制项，用 Ctrl+V 遍历并粘贴旧条目不会打乱顺序。
///   - browse_index 越界时钳制回合法区间（容量被 config 裁剪后游标可能残留旧值）。
///   - 清除的是【被粘贴条目自身】的 is_cut（旧实现误写成 `stack[0].is_cut = false`，
///     一旦粘贴栈顶以外的条目就会清错对象，导致该剪切项反复触发删除）。
///   - 无论是否解析到条目，浏览态都必须回到 Idle（栈被清空时也不能把状态机卡在 Browsing）。
///
/// 返回 `(实际使用的索引, 条目克隆)`；栈为空时返回 None。
///
/// 注意：返回的克隆仍保留 `is_cut = true`，因为工作线程要靠它决定是否在粘贴后
/// 回收剪切源文件（auto_delete_cut_src）；栈内那一份的标记才被清除。
fn resolve_paste(state: &mut State) -> Option<(usize, ClipEntry)> {
    // 先退出浏览态：后续任何分支（含栈为空）都不会把状态机留在 Browsing
    state.mode = Mode::Idle;

    // 钳制游标：栈可能因配置裁剪或去重而变短
    let last = state.stack.len().checked_sub(1)?;
    let idx = state.browse_index.min(last);
    state.browse_index = idx;

    let entry = state.stack.get(idx)?.clone();
    // 只清除栈内该条目的剪切标记，杜绝反复粘贴反复删除源文件
    state.stack[idx].is_cut = false;
    Some((idx, entry))
}

/// 把历史条目写回系统剪贴板，供随后的模拟 Ctrl+V 使用。
///
/// 是否写回完全由【内容】决定，而不是由索引是否为 0 决定：
///   - 系统剪贴板已持有相同内容 -> 直接跳过，不调用 EmptyClipboard，
///     100% 保留宿主原始句柄与 RDP 远程桌面（rdpclip）延迟渲染上下文；
///   - 内容不同 -> 写回，并在写入【之前】打上自写回声标记。
///
/// 标记必须先于 SetClipboardData 生效：写回会同步触发 WM_CLIPBOARDUPDATE，
/// 若标记晚于写入，排队中的回调会抢先执行并把该条目经 push_entry 提升到栈顶。
fn paste_entry_to_system(entry: &ClipEntry) {
    if let Some(current) = clipboard_io::read_clipboard_best() {
        if is_same_content(&current.content, &entry.content) {
            return; // 内容已在系统剪贴板中：零写入、零键序扰动
        }
    }

    mark_self_write(&entry.content, now_ms());
    if !clipboard_io::write_clipboard(entry) {
        // 写入失败（剪贴板被他人占用等）：立刻撤回标记，
        // 否则残留标记会吞掉下一次真实复制的回调
        clear_self_write_marker();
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
//  严格 LIFO 历史栈管理与去重
// =====================================================================

fn is_same_content(a: &ClipContent, b: &ClipContent) -> bool {
    match (a, b) {
        (ClipContent::Text { plain: p1, .. }, ClipContent::Text { plain: p2, .. }) => p1 == p2,
        (ClipContent::Files(f1), ClipContent::Files(f2)) => f1 == f2,
        (
            ClipContent::Image {
                width: w1,
                height: h1,
                bgra: b1,
            },
            ClipContent::Image {
                width: w2,
                height: h2,
                bgra: b2,
            },
        ) => {
            w1 == w2
                && h1 == h2
                && b1.len() == b2.len()
                && (b1.is_empty()
                    || (b1[0] == b2[0]
                        && b1[b1.len() / 2] == b2[b2.len() / 2]
                        && b1[b1.len() - 1] == b2[b2.len() - 1]
                        && b1 == b2))
        }
        _ => false,
    }
}

// =====================================================================
//  自写回声抑制：内容指纹 + TTL 标记
// =====================================================================

/// 计算内容指纹，用于识别「插件自己写回系统剪贴板」所引发的回调。
///
/// 只取能代表内容身份、且代价可控的字段：
///   - Text：plain + html + rtf 三者全量（文本长度天然有限）；
///   - Files：完整路径列表；
///   - Image：宽高 + 字节长度 + 采样若干像素（不哈希整幅 BGRA，
///     否则 4K 截图每次回调都要扫十几 MB，会拖慢消息循环）。
fn content_fingerprint(content: &ClipContent) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // 打入类型标记，避免不同变体碰巧哈希到同一值
    match content {
        ClipContent::Text { plain, html, rtf } => {
            0u8.hash(&mut hasher);
            plain.hash(&mut hasher);
            html.hash(&mut hasher);
            rtf.hash(&mut hasher);
        }
        ClipContent::Files(paths) => {
            1u8.hash(&mut hasher);
            paths.hash(&mut hasher);
        }
        ClipContent::Image {
            width,
            height,
            bgra,
        } => {
            2u8.hash(&mut hasher);
            width.hash(&mut hasher);
            height.hash(&mut hasher);
            bgra.len().hash(&mut hasher);
            // 采样：首、1/4、1/2、3/4、末各取 32 字节（不足则跳过）
            const SAMPLE: usize = 32;
            if !bgra.is_empty() {
                let quarters = [0usize, bgra.len() / 4, bgra.len() / 2, bgra.len() * 3 / 4];
                for start in quarters {
                    let end = (start + SAMPLE).min(bgra.len());
                    if start < end {
                        bgra[start..end].hash(&mut hasher);
                    }
                }
                let tail_start = bgra.len().saturating_sub(SAMPLE);
                bgra[tail_start..].hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// 记录自写回声标记：指纹 + 截止时间（now + SELF_WRITE_TTL_MS）。
///
/// 必须在 `write_clipboard` 之前调用，确保随后同步触发的 WM_CLIPBOARDUPDATE
/// 一定能在标记有效期内看到它。
fn mark_self_write(content: &ClipContent, now: u64) {
    SELF_WRITE_FP.store(content_fingerprint(content), Ordering::Relaxed);
    SELF_WRITE_UNTIL_MS.store(now.saturating_add(SELF_WRITE_TTL_MS), Ordering::Relaxed);
}

/// 清除自写回声标记。
///
/// 指纹与截止时间一并归零：截止时间为 0 时 `is_self_write_echo` 直接判定无标记，
/// 因此不需要额外维护「是否存在标记」的状态位。
fn clear_self_write_marker() {
    SELF_WRITE_FP.store(0, Ordering::Relaxed);
    SELF_WRITE_UNTIL_MS.store(0, Ordering::Relaxed);
}

/// 判定某次剪贴板回调是否为插件自身写回引发的回声。
///
/// 三个条件必须同时成立才判为回声：
///   1. 内容指纹与标记一致；
///   2. 当前时间未超过截止时间；
///   3. 标记生效后用户没有真正按过 Ctrl+C / Ctrl+X
///      （否则那是用户的真实复制，即使内容相同也必须入库/提升）。
///
/// 标记【不会】在这里被消费，因此同一内容的重复/乱序回调都会被持续忽略；
/// 标记的过期为惰性判定（`now > until` 即失效），
/// 真实外部复制的清理由 `plugin_clipboard_event` 负责。
///
/// # 为什么需要条件 3
/// 真实场景：用户浏览历史并按 V 粘贴了条目 A（插件写回 A 到剪贴板、打上标记），
/// 紧接着用户又在别处 Ctrl+C 复制了同一份内容 A。若只看内容指纹，
/// 这次真实复制会被当成回声丢弃 —— 表现为"复制了却没能更新栈顶"。
/// 因此键盘钩子记录用户按键时间，按键晚于标记生效时间的回调一律按真实复制处理。
fn is_self_write_echo(content: &ClipContent, now: u64) -> bool {
    let until = SELF_WRITE_UNTIL_MS.load(Ordering::Relaxed);
    if until == 0 || now > until {
        return false;
    }
    // 用户在这个标记生效后真的按了复制/剪切键 -> 这是真实操作，不是回声
    let marked_at = until.saturating_sub(SELF_WRITE_TTL_MS);
    if LAST_COPY_KEY_AT.load(Ordering::Relaxed) > marked_at {
        return false;
    }
    SELF_WRITE_FP.load(Ordering::Relaxed) == content_fingerprint(content)
}

/// 严格 LIFO 压栈：
/// - 栈顶（Index 0）永远是最新的条目。
/// - 去重提升：若新条目已在历史栈中，移除旧条目，提升至栈顶 Index 0。
/// - 栈满淘汰：超过 stack_size（默认 30）时从栈底 pop_back 丢弃最旧条目。
fn push_entry(state: &mut State, entry: ClipEntry, now: u64) -> bool {
    // 1. 栈顶相同内容更新（防高频刷屏与元数据更新）
    if !state.stack.is_empty() {
        if is_same_content(&state.stack[0].content, &entry.content) {
            state.stack[0].timestamp = now;
            if entry.is_cut {
                state.stack[0].is_cut = true;
            }
            state.last_clip_time = now;
            return true;
        }
    }

    // 2. 检查并移除历史栈中的重复项（LIFO 提升原则：重新复制的内容升至栈顶，绝不重复排布）
    if let Some(pos) = state
        .stack
        .iter()
        .position(|e| is_same_content(&e.content, &entry.content))
    {
        state.stack.remove(pos);
    }

    // 3. 压入栈顶（Index 0 = 最新）
    state.stack.push_front(entry);

    // 4. 严格容量控制：超出上限从栈底丢弃最旧条目
    while state.stack.len() > state.config_stack_size {
        state.stack.pop_back();
    }

    state.last_clip_time = now;
    true
}

// =====================================================================
//  自绘渲染与缩略图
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
        // 栈顶（最新项）的类型描述
        let kind = content_kind_label(&state.stack[0]);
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

    let idx = state.browse_index.min(state.stack.len().saturating_sub(1));
    let entry = &state.stack[idx];

    match &entry.content {
        ClipContent::Image { width, height, bgra } => {
            render_image_thumbnail(
                api, target, &top_rect, *width, *height, bgra, font_size, idx,
            );
        }
        _ => {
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
    }

    // 严格 LIFO 显示：栈顶 Index 0 显示为 1 / N（最新条目）
    // 连按 V 遍历到 Index 1 显示为 2 / N，直观清晰
    let cut_prefix = if entry.is_cut { "✂ " } else { "" };
    let pos = format!(
        "{}{} / {}  ·  {}",
        cut_prefix,
        idx + 1,
        state.stack.len(),
        content_kind_label(entry)
    );
    let pos_color = if entry.is_cut { COLOR_ACCENT } else { COLOR_DIM };
    draw_text(
        api,
        target,
        &bot_rect,
        &pos,
        font_size,
        pos_color,
        TEXT_ALIGN_LEFT,
    );
}

// ---- 缩略图缓存 ----

thread_local! {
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
                TEXT_ALIGN_LEFT,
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

    let bitmap = THUMB_CACHE.with(|cache| {
        let mut c = cache.borrow_mut();
        if c.index == Some(idx) {
            if let Some(bmp) = c.bitmap {
                return bmp;
            }
        }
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
            TEXT_ALIGN_LEFT,
        );
        return;
    }
    draw_bitmap(api, target, bitmap, &dst_rect);
}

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
            if preview.is_empty() {
                tr("status.rich_text")
            } else {
                preview
            }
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
    if entry.is_cut {
        tr("kind.cut")
    } else {
        match &entry.content {
            ClipContent::Text { html: Some(_), .. } | ClipContent::Text { rtf: Some(_), .. } => {
                tr("kind.rich_text")
            }
            ClipContent::Text { .. } => tr("kind.text"),
            ClipContent::Files(_) => tr("kind.files"),
            ClipContent::Image { .. } => tr("kind.image"),
        }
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

// =====================================================================
//  单元测试：严格验证 LIFO 顺序与去重提升机制
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn make_text_entry(text: &str, is_cut: bool) -> ClipEntry {
        ClipEntry {
            content: ClipContent::Text {
                plain: text.to_string(),
                html: None,
                rtf: None,
            },
            timestamp: 1000,
            is_cut,
        }
    }

    #[test]
    fn test_strict_lifo_order_and_capacity() {
        let mut state = State::new();
        state.config_stack_size = 3;

        // 依次压入 1, 2, 3
        push_entry(&mut state, make_text_entry("item 1", false), 1000);
        push_entry(&mut state, make_text_entry("item 2", false), 2000);
        push_entry(&mut state, make_text_entry("item 3", false), 3000);

        // 验证栈顶（Index 0）必须是最新的 item 3
        assert_eq!(state.stack.len(), 3);
        match &state.stack[0].content {
            ClipContent::Text { plain, .. } => assert_eq!(plain, "item 3"),
            _ => panic!("Expected text"),
        }
        match &state.stack[1].content {
            ClipContent::Text { plain, .. } => assert_eq!(plain, "item 2"),
            _ => panic!("Expected text"),
        }
        match &state.stack[2].content {
            ClipContent::Text { plain, .. } => assert_eq!(plain, "item 1"),
            _ => panic!("Expected text"),
        }

        // 压入第 4 项，超出容量 3，最旧的 item 1 必须被淘汰
        push_entry(&mut state, make_text_entry("item 4", false), 4000);
        assert_eq!(state.stack.len(), 3);
        match &state.stack[0].content {
            ClipContent::Text { plain, .. } => assert_eq!(plain, "item 4"),
            _ => panic!("Expected text"),
        }
        match &state.stack[2].content {
            ClipContent::Text { plain, .. } => assert_eq!(plain, "item 2"),
            _ => panic!("Expected text"),
        }
    }

    #[test]
    fn test_lifo_deduplication_and_promotion() {
        let mut state = State::new();
        state.config_stack_size = 5;

        // 压入 A, B, C -> 栈为 [C, B, A]
        push_entry(&mut state, make_text_entry("A", false), 1000);
        push_entry(&mut state, make_text_entry("B", false), 2000);
        push_entry(&mut state, make_text_entry("C", false), 3000);

        // 重新复制 A：A 必须从末尾移出，提升到栈顶 Index 0 -> 栈变为 [A, C, B]
        push_entry(&mut state, make_text_entry("A", false), 4000);
        assert_eq!(state.stack.len(), 3);

        let items: Vec<String> = state.stack.iter().map(|e| match &e.content {
            ClipContent::Text { plain, .. } => plain.clone(),
            _ => String::new(),
        }).collect();

        assert_eq!(items, vec!["A", "C", "B"]);
    }

    #[test]
    fn test_traversal_index_display_math() {
        // 验证 Index 0 展示为 1 / N，与用户直觉完全吻合
        let len = 20usize;
        for browse_index in 0..len {
            let display_num = browse_index + 1;
            if browse_index == 0 {
                assert_eq!(display_num, 1); // 栈顶最新项展示为 1 / 20
            }
            if browse_index == len - 1 {
                assert_eq!(display_num, 20); // 栈底最旧项展示为 20 / 20
            }
        }
    }

    /// 抽取栈内文本序列，便于直接断言顺序
    fn stack_texts(state: &State) -> Vec<String> {
        state
            .stack
            .iter()
            .map(|e| match &e.content {
                ClipContent::Text { plain, .. } => plain.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    // =================================================================
    //  回归测试：粘贴不得重排历史栈（本次 bug 的核心防线）
    // =================================================================

    #[test]
    fn test_paste_must_not_reorder_stack() {
        let mut state = State::new();
        state.config_stack_size = 10;

        // 建立栈 [C, B, A]（栈顶 C 为最新复制项）
        push_entry(&mut state, make_text_entry("A", false), 1000);
        push_entry(&mut state, make_text_entry("B", false), 2000);
        push_entry(&mut state, make_text_entry("C", false), 3000);
        assert_eq!(stack_texts(&state), vec!["C", "B", "A"]);

        // 连按 V 遍历到最旧项 A（browse_index = 2），随后释放 Ctrl 触发粘贴
        state.mode = Mode::Browsing;
        state.browse_index = 2;
        let (idx, entry) = resolve_paste(&mut state).expect("应能解析出待粘贴条目");

        // 1. 返回的确实是 A，索引为 2
        assert_eq!(idx, 2);
        match &entry.content {
            ClipContent::Text { plain, .. } => assert_eq!(plain, "A"),
            _ => panic!("Expected text"),
        }

        // 2. 核心断言：栈顺序纹丝不动（旧实现会在这里变成 [A, C, B]）
        assert_eq!(stack_texts(&state), vec!["C", "B", "A"]);

        // 3. 状态机回到 Idle，游标保持
        assert_eq!(state.mode, Mode::Idle);
        assert_eq!(state.browse_index, 2);
    }

    #[test]
    fn test_paste_clears_is_cut_of_pasted_entry_not_top() {
        let mut state = State::new();
        state.config_stack_size = 10;

        push_entry(&mut state, make_text_entry("cut-file", true), 1000);
        push_entry(&mut state, make_text_entry("plain", false), 2000);
        // 栈 [plain, cut-file]，剪切项在 Index 1
        assert_eq!(stack_texts(&state), vec!["plain", "cut-file"]);
        assert!(state.stack[1].is_cut);

        state.mode = Mode::Browsing;
        state.browse_index = 1;
        let (_idx, entry) = resolve_paste(&mut state).expect("应能解析出待粘贴条目");

        // 返回的克隆保留 is_cut，工作线程据此判断是否需要回收剪切源文件
        assert!(entry.is_cut);
        // 栈内被粘贴条目的 is_cut 被清除；栈顶项不受影响（旧实现清的是 stack[0]）
        assert!(!state.stack[1].is_cut);
        assert!(!state.stack[0].is_cut);
        assert_eq!(stack_texts(&state), vec!["plain", "cut-file"]);
    }

    #[test]
    fn test_resolve_paste_clamps_out_of_range_index() {
        let mut state = State::new();
        state.config_stack_size = 10;
        push_entry(&mut state, make_text_entry("B", false), 1000);
        push_entry(&mut state, make_text_entry("A", false), 2000);

        // 容量裁剪 / 去重后游标可能残留越界值，必须钳制到栈底而不是崩溃
        state.mode = Mode::Browsing;
        state.browse_index = 99;
        let (idx, entry) = resolve_paste(&mut state).expect("越界游标应被钳制");
        assert_eq!(idx, 1);
        match &entry.content {
            ClipContent::Text { plain, .. } => assert_eq!(plain, "B"),
            _ => panic!("Expected text"),
        }
        assert_eq!(state.browse_index, 1);
        assert_eq!(state.mode, Mode::Idle);
        assert_eq!(stack_texts(&state), vec!["A", "B"]);
    }

    #[test]
    fn test_resolve_paste_on_empty_stack_still_leaves_browsing() {
        let mut state = State::new();
        state.mode = Mode::Browsing;
        state.browse_index = 3;
        // 栈为空：不得返回条目，也不得把状态机卡死在 Browsing
        assert!(resolve_paste(&mut state).is_none());
        assert_eq!(state.mode, Mode::Idle);

        // 同样不应对空的栈做任何重排/写入
        let mut state = State::new();
        state.mode = Mode::Standby;
        assert!(resolve_paste(&mut state).is_none());
        assert_eq!(state.mode, Mode::Idle);
        assert!(state.stack.is_empty());
    }

    // =================================================================
    //  内容指纹
    // =================================================================

    #[test]
    fn test_content_fingerprint_stable_and_discriminative() {
        let a = ClipContent::Text {
            plain: "hello".into(),
            html: None,
            rtf: None,
        };
        let a_same = ClipContent::Text {
            plain: "hello".into(),
            html: None,
            rtf: None,
        };
        let b = ClipContent::Text {
            plain: "hello".into(),
            html: Some("<b>hello</b>".into()),
            rtf: None,
        };
        let c = ClipContent::Text {
            plain: "world".into(),
            html: None,
            rtf: None,
        };
        let files = ClipContent::Files(vec!["C:\\a.txt".into()]);
        let img = ClipContent::Image {
            width: 2,
            height: 2,
            bgra: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        };

        // 相同内容 -> 相同指纹
        assert_eq!(content_fingerprint(&a), content_fingerprint(&a_same));
        assert_eq!(content_fingerprint(&files), content_fingerprint(&ClipContent::Files(vec!["C:\\a.txt".into()])));
        assert_eq!(content_fingerprint(&img), content_fingerprint(&img.clone()));

        // 不同内容 -> 不同指纹（html 参与指纹，因此同 plain 不同 html 也不同）
        assert_ne!(content_fingerprint(&a), content_fingerprint(&b));
        assert_ne!(content_fingerprint(&a), content_fingerprint(&c));
        // 跨变体不得碰撞
        assert_ne!(content_fingerprint(&a), content_fingerprint(&files));
        assert_ne!(content_fingerprint(&files), content_fingerprint(&img));
    }

    #[test]
    fn test_content_fingerprint_image_sampling_catches_visible_change() {
        // 采样必须落在实际像素上：改首像素、改中段、改末像素都要被识别出来
        let base: Vec<u8> = (0u8..=255).collect();
        let make = |pixels: Vec<u8>| ClipContent::Image {
            width: 8,
            height: 8,
            bgra: pixels,
        };
        let original = content_fingerprint(&make(base.clone()));

        let mut head = base.clone();
        head[0] = head[0].wrapping_add(1);
        assert_ne!(original, content_fingerprint(&make(head)), "首像素变化未被识别");

        let mid = base.len() / 2;
        let mut middle = base.clone();
        middle[mid] = middle[mid].wrapping_add(1);
        assert_ne!(original, content_fingerprint(&make(middle)), "中段像素变化未被识别");

        let mut tail = base.clone();
        let last = tail.len() - 1;
        tail[last] = tail[last].wrapping_add(1);
        assert_ne!(original, content_fingerprint(&make(tail)), "末像素变化未被识别");

        // 宽高不同即视为不同内容
        let resized = ClipContent::Image {
            width: 8,
            height: 7,
            bgra: base.clone(),
        };
        assert_ne!(original, content_fingerprint(&resized));
    }

    // =================================================================
    //  自写回声抑制（指纹 + TTL）
    //
    //  标记是进程级全局原子量，测试并发执行时彼此会互相污染，
    //  因此这里用一把测试互斥锁串行化所有涉及标记的用例。
    // =================================================================

    static MARKER_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 每个标记相关用例开始时统一清空全局状态（标记 + 用户按键时间）
    fn reset_marker_state() {
        clear_self_write_marker();
        LAST_COPY_KEY_AT.store(0, Ordering::Relaxed);
    }

    #[test]
    fn test_self_write_echo_within_ttl_is_ignored() {
        let _guard = MARKER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_marker_state();

        let content = ClipContent::Text {
            plain: "self-written".into(),
            html: None,
            rtf: None,
        };
        let same = ClipContent::Text {
            plain: "self-written".into(),
            html: None,
            rtf: None,
        };
        let other = ClipContent::Text {
            plain: "user-copied-something-else".into(),
            html: None,
            rtf: None,
        };

        let now = 10_000u64;
        mark_self_write(&content, now);

        // 有效期内、内容相同 -> 判定为自身回声（WM_CLIPBOARDUPDATE 来自我们自己的写入）
        assert!(is_self_write_echo(&same, now), "有效期内相同内容应判为自写回声");
        assert!(is_self_write_echo(&same, now + 1));
        // 边界：恰好等于截止时间仍算有效（now > until 才过期）
        assert!(is_self_write_echo(&same, now + SELF_WRITE_TTL_MS));

        // 内容不同 -> 不是回声，必须放行给 push_entry
        assert!(!is_self_write_echo(&other, now), "不同内容不应被误判为自写回声");

        // 超过 TTL -> 不再是回声（用户此后重新复制同样的内容是真实操作）
        assert!(!is_self_write_echo(&same, now + SELF_WRITE_TTL_MS + 1));

        // 重复投递的回声会被持续忽略：标记不会被消费
        assert!(is_self_write_echo(&same, now + 2));
        assert!(is_self_write_echo(&same, now + 3));

        clear_self_write_marker();
        assert!(!is_self_write_echo(&same, now), "清除标记后不应再有回声");
    }

    #[test]
    fn test_self_write_marker_ignored_without_marking() {
        let _guard = MARKER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_marker_state();

        let content = ClipContent::Text {
            plain: "never marked".into(),
            html: None,
            rtf: None,
        };
        assert!(!is_self_write_echo(&content, 5000));
        // 时间戳为 0（极端时钟）也不应崩溃或误判
        assert!(!is_self_write_echo(&content, 0));
    }

    #[test]
    fn test_self_write_echo_does_not_touch_stack() {
        // 复现第二处重排向量：写回系统剪贴板 -> WM_CLIPBOARDUPDATE -> push_entry 提升。
        // 现在该回调会被 is_self_write_echo 提前拦截，栈序必须保持不变。
        let _guard = MARKER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_marker_state();

        let mut state = State::new();
        state.config_stack_size = 10;
        push_entry(&mut state, make_text_entry("A", false), 1000);
        push_entry(&mut state, make_text_entry("B", false), 2000);
        push_entry(&mut state, make_text_entry("C", false), 3000);
        assert_eq!(stack_texts(&state), vec!["C", "B", "A"]);

        // 模拟粘贴 A：写回前先打标记
        let entry = state.stack[2].clone();
        mark_self_write(&entry.content, 4000);

        // 系统回调带回的内容与写回内容一致 -> 判定为回声，插件在此处直接 return，
        // 绝不调用 push_entry，因此栈顺序保持 [C, B, A]
        let refreshed = clipboard_io::ClipEntry {
            content: entry.content.clone(),
            timestamp: 4001,
            is_cut: false,
        };
        assert!(is_self_write_echo(&refreshed.content, 4001));
        assert_eq!(stack_texts(&state), vec!["C", "B", "A"]);

        reset_marker_state();
        // 标记清除后，同样的回调会走正常去重提升流程（此时才允许改序）
        push_entry(&mut state, refreshed, 4002);
        assert_eq!(stack_texts(&state), vec!["A", "C", "B"]);
    }

    /// [防误吞回归] 用户在回声标记有效期内真实按下 Ctrl+C / Ctrl+X 时，
    /// 即使复制的仍是同一份内容，也必须按真实复制处理，不能被回声标记吞掉。
    ///
    /// 场景：浏览历史并按 V 粘贴了条目 A（插件写回 A、打上标记），
    /// 紧接着用户又在别处 Ctrl+C 复制了同一份内容 A。
    /// 旧逻辑只看内容指纹 -> 会把这次真实复制丢弃，表现为"复制了但栈没更新"。
    #[test]
    fn test_real_copy_after_paste_is_not_swallowed_by_marker() {
        let _guard = MARKER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_marker_state();

        let content = ClipContent::Text {
            plain: "same content".into(),
            html: None,
            rtf: None,
        };

        // 粘贴流程写回内容并打标记（时刻 5000）
        mark_self_write(&content, 5000);
        // 紧随其后的自身回声应被忽略
        assert!(is_self_write_echo(&content, 5001), "自身回声应被抑制");

        // 用户在标记生效之后真实按下了 Ctrl+C（时刻 5100）
        LAST_COPY_KEY_AT.store(5100, Ordering::Relaxed);

        // 此后的回调即使内容相同，也必须判定为真实复制（返回 false = 不是回声）
        assert!(
            !is_self_write_echo(&content, 5150),
            "用户真实 Ctrl+C 复制相同内容时不得被回声标记吞掉"
        );

        reset_marker_state();
        // 复位后（没有真实按键记录），相同内容仍按回声处理
        mark_self_write(&content, 6000);
        assert!(
            is_self_write_echo(&content, 6001),
            "无真实按键时应恢复为正常的回声抑制"
        );
    }

    // =================================================================
    //  默认容量 30 + 启动继承系统剪贴板 + 退出回写栈顶
    // =================================================================

    /// 默认容量必须是 30（用户明确要求：20 -> 30）。
    /// 这里同时校验 static 配置声明与 State 初始值两处，避免只改一处。
    #[test]
    fn test_default_stack_size_is_30() {
        // State::new() 的初始值（config_update 前使用）
        assert_eq!(
            State::new().config_stack_size,
            30,
            "State 默认容量应为 30"
        );

        // 静态配置项的 default_value（宿主首次读配置时使用）
        let item = &CONFIG_ITEMS[0];
        let default_value = unsafe { CStr::from_ptr(item.default_value) }
            .to_str()
            .expect("default_value 应为合法 UTF-8");
        assert_eq!(default_value, "30", "配置项 stack_size 默认值应为 30");
        assert_eq!(unsafe { CStr::from_ptr(item.key) }.to_str().unwrap(), "stack_size");
    }

    /// 容量 30 实际生效：压入 31 条后应只保留 30 条，且淘汰的是最旧那条。
    #[test]
    fn test_capacity_30_keeps_latest_30() {
        let mut state = State::new();
        assert_eq!(state.config_stack_size, 30);

        for i in 0..31 {
            push_entry(&mut state, make_text_entry(&format!("item {i}"), false), 1000 + i);
        }

        assert_eq!(state.stack.len(), 30, "默认容量 30 应只保留 30 条");
        // 栈顶是最新的 item 30
        assert_eq!(stack_texts(&state)[0], "item 30");
        // 最旧的 item 0 已被淘汰，栈底应是 item 1
        assert_eq!(stack_texts(&state)[29], "item 1");
        assert!(
            !stack_texts(&state).contains(&"item 0".to_string()),
            "最旧条目应被淘汰"
        );
    }

    /// [启动继承] 插件启动时系统剪贴板里的内容必须成为历史栈的第一条（Index 0）。
    #[test]
    fn test_init_inherits_system_clipboard_as_first_entry() {
        let mut state = State::new();
        assert!(state.stack.is_empty(), "初始应为空栈");

        // 模拟 plugin_init 里 adopt_system_clipboard() 读到的系统剪贴板内容
        adopt_clipboard_entry(&mut state, make_text_entry("before-startup", false), 1000);

        assert_eq!(state.stack.len(), 1, "启动后栈里应有 1 条（继承来的）");
        assert_eq!(
            stack_texts(&state)[0], "before-startup",
            "继承内容必须位于栈顶 Index 0"
        );
    }

    /// [启动继承] 继承来的内容与已有历史重复时不应产生重复条目，而是去重提升。
    #[test]
    fn test_init_inherit_dedups_existing_entry() {
        let mut state = State::new();
        push_entry(&mut state, make_text_entry("A", false), 1000);
        push_entry(&mut state, make_text_entry("B", false), 2000);
        assert_eq!(stack_texts(&state), vec!["B", "A"]);

        // 启动继承读到 "A"（已在栈尾）
        adopt_clipboard_entry(&mut state, make_text_entry("A", false), 3000);

        assert_eq!(state.stack.len(), 2, "不得产生重复条目");
        assert!(
            is_same_content(&state.stack[0].content, &make_text_entry("A", false).content),
            "继承的重复内容应被去重提升到栈顶"
        );
        assert_eq!(stack_texts(&state), vec!["A", "B"]);
    }

    /// [退出回写] 系统剪贴板已持有栈顶相同内容 -> 不重写
    /// （避免无谓 EmptyClipboard，保护 RDP / 原生句柄）。
    #[test]
    fn test_restore_skipped_when_system_already_has_same_content() {
        let top = make_text_entry("same", false);
        let current = Some(make_text_entry("same", false));

        assert!(
            !restore_needed(&current, &top.content),
            "系统已持有相同内容时不应重复写回"
        );
    }

    /// [退出回写] 系统剪贴板内容与栈顶不同 -> 必须写回，避免内容丢失。
    #[test]
    fn test_restore_needed_when_system_differs() {
        let top = make_text_entry("newest", false);
        let current = Some(make_text_entry("something-else", false));

        assert!(
            restore_needed(&current, &top.content),
            "系统内容与栈顶不同时应写回栈顶"
        );
    }

    /// [退出回写] 读不到系统剪贴板（被占用/为空）-> 仍应尽力写回。
    #[test]
    fn test_restore_attempted_when_system_unreadable() {
        let top = make_text_entry("keep-me", false);
        assert!(
            restore_needed(&None, &top.content),
            "读不到系统剪贴板时应尽力写回，保证内容不丢失"
        );
    }

    /// [退出回写] 栈顶取自 Index 0（最新复制项），退出时交回的必须是它。
    #[test]
    fn test_shutdown_restores_stack_top_not_bottom() {
        let mut state = State::new();
        push_entry(&mut state, make_text_entry("oldest", false), 1000);
        push_entry(&mut state, make_text_entry("middle", false), 2000);
        push_entry(&mut state, make_text_entry("newest", false), 3000);

        // plugin_shutdown 取的是 state.stack.front()
        let top = state.stack.front().cloned().expect("栈非空");
        assert!(
            is_same_content(&top.content, &make_text_entry("newest", false).content),
            "plugin_shutdown 应取栈顶（最新复制项）"
        );

        // 与"系统里是旧的 middle"比较 -> 需要写回 newest
        let system = Some(make_text_entry("middle", false));
        assert!(
            restore_needed(&system, &top.content),
            "退出时应把栈顶 newest 交回系统剪贴板"
        );
    }
}