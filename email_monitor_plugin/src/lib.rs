// =====================================================================
//  email_monitor_plugin/src/lib.rs
//  ---------------------------------------------------------------------
//  v3 邮件监控插件：IMAP 新邮件提醒 + 快捷键打开 Web 邮箱。
//
//  功能概述：
//    - 支持 Gmail / Outlook / QQ / 163 / 126 等主流邮箱
//    - Gmail / Outlook 支持 IDLE 推送（实时）
//    - 国内邮箱（QQ / 163）用轮询模式（可配置间隔）
//    - 密码用 DPAPI 加密存储（仅 Windows）
//    - 新邮件到达时显示 tile（发件人 + 主题）
//    - 显示时长可配置，超时自动隐藏
//    - 快捷键打开对应 Web 邮箱登录页面
//
//  线程模型：
//    1. PollThread：IDLE 推送或轮询，检测新邮件
//    2. Main Thread：插件导出函数（fetch/render/keyboard_hook）
//
//  安全设计：
//    - 密码通过 DPAPI 加密后存储（绑定当前 Windows 用户）
//    - IMAP over TLS（993 端口）保证传输安全
//    - 密码仅在内存中存在明文，不写日志
// =====================================================================

mod crypto;
mod imap;
mod mail_state;

use std::ffi::{CStr, CString, c_char};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use monitor_plugin_abi::v3::{
    HostApiV3, HostRenderApi, HostTarget, INPUT_KEYBOARD, KeyEvent, MOD_CTRL, MOD_SHIFT,
    PluginInfoV3, TEXT_ALIGN_LEFT,
};
use monitor_plugin_abi::{
    ABI_VERSION_V3, CONFIG_KIND_HOTKEY, CONFIG_KIND_NUMBER,
    CONFIG_KIND_SELECT, CONFIG_KIND_TEXT, ConfigItem, GridRequest,
};

use mail_state::{MailAccountConfig, MailState, PollThread};

// =====================================================================
//  常量
// =====================================================================

// 渲染颜色（0xAARRGGBB）
const COLOR_WHITE: u32 = 0xFFFFFFFF;
const COLOR_DIM: u32 = 0xFF999999;
const COLOR_HIGHLIGHT: u32 = 0xFFE8A838;
const COLOR_BG: u32 = 0xFF2D2D30;
const COLOR_ERROR: u32 = 0xFFCC4444;

// 显示时长默认值（秒）
const DEFAULT_DISPLAY_DURATION: u64 = 10;
// 轮询间隔默认值（秒）
const DEFAULT_POLL_INTERVAL: u64 = 60;

// =====================================================================
//  预设邮箱配置（用户选择后自动填充 host/port）
//  =====================================================================

/// SELECT 选项数组包装器
#[repr(C)]
struct ProviderOptions {
    ptrs: [*const c_char; 8],
}
unsafe impl Sync for ProviderOptions {}

static PROVIDER_OPTIONS: ProviderOptions = ProviderOptions {
    ptrs: [
        c"imap.gmail.com:993".as_ptr(),
        c"imap.outlook.com:993".as_ptr(),
        c"imap.qq.com:993".as_ptr(),
        c"imap.163.com:993".as_ptr(),
        c"imap.126.com:993".as_ptr(),
        c"imap.aliyun.com:993".as_ptr(),
        c"imap.sina.com:993".as_ptr(),
        std::ptr::null(),
    ],
};

/// 显示内容选项
#[repr(C)]
struct DisplayContentOptions {
    ptrs: [*const c_char; 4],
}
unsafe impl Sync for DisplayContentOptions {}

static DISPLAY_CONTENT_OPTIONS: DisplayContentOptions = DisplayContentOptions {
    ptrs: [
        c"sender".as_ptr(),
        c"subject".as_ptr(),
        c"both".as_ptr(),
        std::ptr::null(),
    ],
};

// =====================================================================
//  配置项定义
// =====================================================================

static CONFIG_ITEMS: [ConfigItem; 8] = [
    ConfigItem {
        key: c"provider".as_ptr(),
        label: c"邮箱服务商".as_ptr(),
        kind: CONFIG_KIND_SELECT,
        default_value: c"imap.qq.com:993".as_ptr(),
        options: PROVIDER_OPTIONS.ptrs.as_ptr(),
        description: c"选择邮箱服务商（自动填充 IMAP 服务器）".as_ptr(),
    },
    ConfigItem {
        key: c"imap_host".as_ptr(),
        label: c"IMAP 服务器".as_ptr(),
        kind: CONFIG_KIND_TEXT,
        default_value: c"imap.qq.com".as_ptr(),
        options: std::ptr::null(),
        description: c"IMAP 服务器地址（如 imap.gmail.com）".as_ptr(),
    },
    ConfigItem {
        key: c"imap_port".as_ptr(),
        label: c"IMAP 端口".as_ptr(),
        kind: CONFIG_KIND_NUMBER,
        default_value: c"993".as_ptr(),
        options: std::ptr::null(),
        description: c"IMAP 端口（SSL 通常为 993）".as_ptr(),
    },
    ConfigItem {
        key: c"username".as_ptr(),
        label: c"账号".as_ptr(),
        kind: CONFIG_KIND_TEXT,
        default_value: c"".as_ptr(),
        options: std::ptr::null(),
        description: c"邮箱地址（如 user@gmail.com）".as_ptr(),
    },
    ConfigItem {
        key: c"password".as_ptr(),
        label: c"密码".as_ptr(),
        kind: CONFIG_KIND_TEXT,
        default_value: c"".as_ptr(),
        options: std::ptr::null(),
        description: c"邮箱密码或应用专用密码（DPAPI 加密存储）".as_ptr(),
    },
    ConfigItem {
        key: c"poll_interval".as_ptr(),
        label: c"轮询间隔(秒)".as_ptr(),
        kind: CONFIG_KIND_NUMBER,
        default_value: c"60".as_ptr(),
        options: std::ptr::null(),
        description: c"轮询间隔（不支持 IDLE 的邮箱用，建议 60-300 秒）".as_ptr(),
    },
    ConfigItem {
        key: c"display_duration".as_ptr(),
        label: c"显示时长(秒)".as_ptr(),
        kind: CONFIG_KIND_NUMBER,
        default_value: c"10".as_ptr(),
        options: std::ptr::null(),
        description: c"新邮件提醒显示时长".as_ptr(),
    },
    ConfigItem {
        key: c"open_webmail_key".as_ptr(),
        label: c"打开网页邮箱".as_ptr(),
        kind: CONFIG_KIND_HOTKEY,
        default_value: c"Ctrl+Shift+M".as_ptr(),
        options: std::ptr::null(),
        description: c"快捷键打开对应 Web 邮箱登录页面".as_ptr(),
    },
];

static PLUGIN_ID: &CStr = c"email_monitor";
static PLUGIN_NAME: &CStr = c"邮件监控";
static PLUGIN_VERSION: &CStr = c"0.1.0";
static PLUGIN_AUTHOR: &CStr = c"Creat.Wu";
static PLUGIN_DESC: &CStr = c"IMAP 新邮件提醒，支持主流邮箱，快捷键打开 Web 邮箱";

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

// =====================================================================
//  全局状态
// =====================================================================

/// 渲染函数表（init 时从 HostApiV3 获取）
static RENDER_API: OnceLock<&'static HostRenderApi> = OnceLock::new();

/// request_redraw 回调
static REQUEST_REDRAW: OnceLock<Option<extern "C" fn(plugin_id: *const c_char)>> = OnceLock::new();

/// request_layout_change 回调
static REQUEST_LAYOUT_CHANGE: OnceLock<Option<extern "C" fn(plugin_id: *const c_char)>> =
    OnceLock::new();

/// 共享邮件状态
static MAIL_STATE: OnceLock<Arc<Mutex<MailState>>> = OnceLock::new();

/// 轮询线程
static POLL_THREAD: Mutex<Option<PollThread>> = Mutex::new(None);

/// 当前配置（轮询线程启动时读取）
static CURRENT_CONFIG: Mutex<Option<MailAccountConfig>> = Mutex::new(None);

/// 当前显示时长（秒），AtomicU64
static DISPLAY_DURATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(DEFAULT_DISPLAY_DURATION);

/// 快捷键配置：打开 Web 邮箱
static OPEN_WEBMAIL_KEY: Mutex<Option<KeyCombo>> = Mutex::new(None);

/// 是否已初始化完成
static IS_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// fetch 返回值：是否有新邮件需要显示
static NEED_SHOW: AtomicBool = AtomicBool::new(false);

/// 轮询间隔（秒），AtomicU64
static POLL_INTERVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(DEFAULT_POLL_INTERVAL);

/// 快捷键组合（从配置解析）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeyCombo {
    modifiers: u32,
    vk: u32,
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

    // 保存渲染函数表和回调
    if !host_v3.render_api.is_null() {
        let api = unsafe { &*host_v3.render_api };
        let _ = RENDER_API.set(api);
    }
    let _ = REQUEST_REDRAW.set(host_v3.request_redraw);
    let _ = REQUEST_LAYOUT_CHANGE.set(host_v3.request_layout_change);

    // 初始化共享状态
    let state = Arc::new(Mutex::new(MailState::new()));
    let _ = MAIL_STATE.set(state.clone());

    // 从宿主读取配置
    let config_items = [
        ("provider", "imap.qq.com:993"),
        ("imap_host", "imap.qq.com"),
        ("imap_port", "993"),
        ("username", ""),
        ("password", ""),
        ("poll_interval", "60"),
        ("display_duration", "10"),
        ("open_webmail_key", "Ctrl+Shift+M"),
    ];

    let mut config_values = std::collections::HashMap::new();
    for (key, default) in &config_items {
        let value = read_config_string(host_v3, key).unwrap_or_else(|| (*default).to_string());
        config_values.insert(*key, value);
    }

    // 应用配置
    apply_all_configs(&config_values);

    // 如果配置完整（有账号密码），启动轮询线程
    try_start_poll_thread();

    IS_INITIALIZED.store(true, Ordering::Relaxed);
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

    let Some(state_arc) = MAIL_STATE.get() else {
        return false;
    };

    // 检查显示超时
    let display_duration = Duration::from_secs(DISPLAY_DURATION.load(Ordering::Relaxed));
    let need_show = {
        let s = state_arc.lock().unwrap();
        s.should_show(display_duration)
    };

    // 如果超时且有邮件，清除状态并通知布局变化
    if !need_show {
        let mut s = state_arc.lock().unwrap();
        if s.latest_mail.is_some() {
            s.latest_mail = None;
            s.arrived_at = None;
            drop(s);
            request_layout_change();
        }
        return false;
    }

    // 检查错误状态
    {
        let s = state_arc.lock().unwrap();
        if s.error.is_some() {
            return false; // 连接错误时不显示，但不清除状态（等待重连）
        }
    }

    true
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

    let Some(state_arc) = MAIL_STATE.get() else { return };
    let s = state_arc.lock().unwrap();

    // 连接错误时显示错误信息
    if let Some(err) = &s.error {
        render_error(api, target, left, top, right, bottom, dpi_scale, err);
        return;
    }

    let Some(mail) = &s.latest_mail else { return };

    // 正常渲染：发件人 + 主题
    render_mail(api, target, left, top, right, bottom, dpi_scale, mail);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_keyboard_hook(event: *const KeyEvent) -> bool {
    if event.is_null() {
        return false;
    }
    let ev = unsafe { &*event };
    if !ev.down || ev.repeat {
        return false;
    }

    let combo = KeyCombo {
        modifiers: ev.modifiers,
        vk: ev.vk,
    };

    // 匹配打开 Web 邮箱快捷键
    if let Ok(key_guard) = OPEN_WEBMAIL_KEY.lock() {
        if let Some(configured) = *key_guard {
            if combo == configured {
                open_webmail();
                return true; // 拦截事件
            }
        }
    }

    false
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_config_update(
    key: *const c_char,
    value: *const c_char,
) -> bool {
    let key = unsafe { CStr::from_ptr(key) }
        .to_string_lossy()
        .into_owned();
    let value = unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .into_owned();

    apply_config(&key, &value);

    // 关键配置变化时重启轮询线程
    if matches!(
        key.as_str(),
        "provider" | "imap_host" | "imap_port" | "username" | "password" | "poll_interval"
    ) {
        try_start_poll_thread();
    }

    request_redraw();
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_shutdown() {
    // 停止轮询线程
    if let Some(mut thread) = POLL_THREAD.lock().unwrap().take() {
        thread.stop();
    }
    IS_INITIALIZED.store(false, Ordering::Relaxed);
}

// =====================================================================
//  配置应用
// =====================================================================

fn apply_all_configs(configs: &std::collections::HashMap<&str, String>) {
    for (key, value) in configs {
        apply_config(key, value);
    }
}

fn apply_config(key: &str, value: &str) {
    match key {
        "provider" => {
            // provider 格式："host:port"，拆分填充 imap_host 和 imap_port
            if let Some((host, port_str)) = value.rsplit_once(':') {
                if let Ok(port) = port_str.parse::<u16>() {
                    let mut cfg = CURRENT_CONFIG.lock().unwrap();
                    let cfg = cfg.get_or_insert_with(|| MailAccountConfig {
                        host: String::new(),
                        port: 993,
                        username: String::new(),
                        password: String::new(),
                    });
                    cfg.host = host.to_string();
                    cfg.port = port;
                }
            }
        }
        "imap_host" => {
            let mut cfg = CURRENT_CONFIG.lock().unwrap();
            let cfg = cfg.get_or_insert_with(|| MailAccountConfig {
                host: String::new(),
                port: 993,
                username: String::new(),
                password: String::new(),
            });
            cfg.host = value.to_string();
        }
        "imap_port" => {
            if let Ok(port) = value.parse::<u16>() {
                let mut cfg = CURRENT_CONFIG.lock().unwrap();
                let cfg = cfg.get_or_insert_with(|| MailAccountConfig {
                    host: String::new(),
                    port: 993,
                    username: String::new(),
                    password: String::new(),
                });
                cfg.port = port;
            }
        }
        "username" => {
            let mut cfg = CURRENT_CONFIG.lock().unwrap();
            let cfg = cfg.get_or_insert_with(|| MailAccountConfig {
                host: String::new(),
                port: 993,
                username: String::new(),
                password: String::new(),
            });
            cfg.username = value.to_string();
        }
        "password" => {
            // 解密密码（DPAPI）
            let plaintext = crypto::decrypt_password(value).unwrap_or_default();
            let mut cfg = CURRENT_CONFIG.lock().unwrap();
            let cfg = cfg.get_or_insert_with(|| MailAccountConfig {
                host: String::new(),
                port: 993,
                username: String::new(),
                password: String::new(),
            });
            cfg.password = plaintext;
        }
        "poll_interval" => {
            if let Ok(secs) = value.parse::<u64>() {
                // 存到 CURRENT_CONFIG 旁边的全局变量或直接用 AtomicU64
                POLL_INTERVAL.store(secs, Ordering::Relaxed);
            }
        }
        "display_duration" => {
            if let Ok(secs) = value.parse::<u64>() {
                DISPLAY_DURATION.store(secs, Ordering::Relaxed);
            }
        }
        "open_webmail_key" => {
            if let Some(combo) = parse_key_combo(value) {
                if let Ok(mut guard) = OPEN_WEBMAIL_KEY.lock() {
                    *guard = Some(combo);
                }
            }
        }
        _ => {}
    }
}

/// 尝试启动轮询线程（配置完整时）
fn try_start_poll_thread() {
    let cfg = {
        let guard = CURRENT_CONFIG.lock().unwrap();
        guard.clone()
    };

    let Some(cfg) = cfg else { return };

    // 配置不完整：不启动
    if cfg.host.is_empty() || cfg.username.is_empty() || cfg.password.is_empty() {
        return;
    }

    // 停止旧线程
    if let Some(mut thread) = POLL_THREAD.lock().unwrap().take() {
        thread.stop();
    }

    // 启动新线程
    let Some(state_arc) = MAIL_STATE.get() else { return };
    let poll_interval = POLL_INTERVAL.load(Ordering::Relaxed);
    let display_duration = DISPLAY_DURATION.load(Ordering::Relaxed);

    let thread = PollThread::start(
        cfg,
        poll_interval,
        display_duration,
        state_arc.clone(),
        || {
            // 新邮件到达回调
            request_layout_change();
        },
    );

    *POLL_THREAD.lock().unwrap() = Some(thread);
}

// =====================================================================
//  渲染
// =====================================================================

/// 渲染新邮件：上半显示发件人，下半显示主题
fn render_mail(
    api: &HostRenderApi,
    target: *const HostTarget,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    dpi_scale: f32,
    mail: &imap::MailSummary,
) {
    let cell_w = right - left;
    let cell_h = bottom - top;
    let row_h = cell_h / 2.0;

    // 背景
    let bg_rect = [left, top, right, bottom];
    if let Some(f) = api.fill_rect {
        f(target, bg_rect.as_ptr(), COLOR_BG);
    }

    // 邮件图标 + 发件人（上半）
    let icon_text = "✉";
    let icon_size = 11.0 * dpi_scale;
    let icon_rect = [left + 4.0 * dpi_scale, top, left + 20.0 * dpi_scale, top + row_h];
    draw_text(api, target, &icon_rect, icon_text, icon_size, COLOR_HIGHLIGHT, TEXT_ALIGN_LEFT);

    // 发件人
    let from_text = truncate_text(&mail.from, 16);
    let from_size = 11.0 * dpi_scale;
    let from_rect = [left + 20.0 * dpi_scale, top, right - 4.0 * dpi_scale, top + row_h];
    draw_text(api, target, &from_rect, &from_text, from_size, COLOR_WHITE, TEXT_ALIGN_LEFT);

    // 主题（下半，较小字号）
    let subject_text = truncate_text(&mail.subject, 20);
    let subject_size = 10.0 * dpi_scale;
    let subject_rect = [left + 4.0 * dpi_scale, top + row_h, right - 4.0 * dpi_scale, bottom];
    draw_text(api, target, &subject_rect, &subject_text, subject_size, COLOR_DIM, TEXT_ALIGN_LEFT);
}

/// 渲染错误状态
fn render_error(
    api: &HostRenderApi,
    target: *const HostTarget,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    dpi_scale: f32,
    _err: &str,
) {
    let bg_rect = [left, top, right, bottom];
    if let Some(f) = api.fill_rect {
        f(target, bg_rect.as_ptr(), COLOR_BG);
    }

    let icon_text = "⚠";
    let icon_size = 12.0 * dpi_scale;
    let icon_rect = [left + 4.0 * dpi_scale, top, right - 4.0 * dpi_scale, bottom];
    draw_text(api, target, &icon_rect, icon_text, icon_size, COLOR_ERROR, TEXT_ALIGN_LEFT);
}

/// 截断文本（超过 max_chars 字符则加省略号）
fn truncate_text(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let mut result: String = chars[..max_chars].iter().collect();
    result.push('…');
    result
}

/// 调用宿主 draw_text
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
        f(target, rect.as_ptr(), c_text.as_ptr(), font_size, color, align);
    }
}

// =====================================================================
//  辅助函数
// =====================================================================

/// 从宿主读取配置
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

/// 请求重绘
fn request_redraw() {
    if let Some(Some(f)) = REQUEST_REDRAW.get() {
        f(PLUGIN_ID.as_ptr());
    }
}

/// 请求布局重建（可见性变化）
fn request_layout_change() {
    if let Some(Some(f)) = REQUEST_LAYOUT_CHANGE.get() {
        f(PLUGIN_ID.as_ptr());
    }
}

/// 解析快捷键字符串（如 "Ctrl+Shift+M"）为 KeyCombo
fn parse_key_combo(s: &str) -> Option<KeyCombo> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }

    let mut modifiers = 0u32;
    let mut vk = 0u32;

    let parts: Vec<&str> = s.split('+').map(|p| p.trim()).collect();
    for part in &parts {
        let lower = part.to_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => modifiers |= MOD_CTRL,
            "shift" => modifiers |= MOD_SHIFT,
            "alt" => modifiers |= monitor_plugin_abi::v3::MOD_ALT,
            "win" | "super" | "meta" => modifiers |= monitor_plugin_abi::v3::MOD_WIN,
            _ => {
                // 单个字符
                if part.len() == 1 {
                    let c = part.chars().next().unwrap();
                    vk = c.to_ascii_uppercase() as u32;
                } else {
                    // F1-F24 等功能键
                    if let Some(num) = part.strip_prefix(['f', 'F']) {
                        if let Ok(n) = num.parse::<u32>() {
                            vk = 0x6F + n; // VK_F1 = 0x70
                        }
                    }
                }
            }
        }
    }

    if vk != 0 {
        Some(KeyCombo { modifiers, vk })
    } else {
        None
    }
}

/// 打开对应 Web 邮箱登录页面
fn open_webmail() {
    let cfg = CURRENT_CONFIG.lock().unwrap().clone();
    let Some(cfg) = cfg else { return };

    let url = webmail_url(&cfg.host, &cfg.username);
    if let Err(e) = open_url(&url) {
        eprintln!("[email_monitor] 打开 Web 邮箱失败: {e}");
    }
}

/// 根据 IMAP host 推导 Web 邮箱 URL
fn webmail_url(imap_host: &str, username: &str) -> String {
    let domain = if username.contains('@') {
        username.split('@').nth(1).unwrap_or("")
    } else {
        ""
    };

    match imap_host {
        "imap.gmail.com" => "https://mail.google.com".to_string(),
        "imap.outlook.com" | "outlook.office365.com" => {
            format!("https://outlook.live.com/mail/0/")
        }
        "imap.qq.com" => "https://mail.qq.com".to_string(),
        "imap.163.com" => "https://mail.163.com".to_string(),
        "imap.126.com" => "https://mail.126.com".to_string(),
        "imap.aliyun.com" => "https://mail.aliyun.com".to_string(),
        "imap.sina.com" => "https://mail.sina.com.cn".to_string(),
        _ => {
            // 未知服务商：根据邮箱域名猜
            if !domain.is_empty() {
                format!("https://{domain}")
            } else {
                "https://www.google.com/search?q=webmail".to_string()
            }
        }
    }
}

/// 用 Windows ShellExecute 打开 URL
fn open_url(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let url_wide: Vec<u16> = url
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let verb = windows::core::w!("open");

        let result = unsafe {
            ShellExecuteW(
                None,
                verb,
                PCWSTR(url_wide.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if result.0 as usize <= 32 {
            return Err(format!("ShellExecuteW 返回: {:?}", result.0));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        Err("仅支持 Windows".into())
    }
}
