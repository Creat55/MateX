// =====================================================================
//  mic_camera_monitor/src/lib.rs
//  ---------------------------------------------------------------------
//  ABI v2 插件：检测麦克风/摄像头被占用时显示进程名。
//
//  功能：
//    - 监控摄像头/麦克风是否被任何应用占用
//    - 默认隐藏（plugin_fetch 返回 null）
//    - 检测到占用时显示 2 行："{设备} 使用中" / "进程：{进程名}"
//    - 多设备被占用时按时间间隔翻页滚动
//
//  数据源：Windows CapabilityAccessManager 注册表
//    （实现细节见 monitor.rs）
//
//  v2 ABI 扩展：本插件不需要键盘快捷键，input_mask = 0；
//    "可隐藏"功能 v2 原生支持（fetch 返回 null 即隐藏）。
// =====================================================================

mod monitor;

use std::ffi::{CStr, CString, c_char};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use monitor::DeviceKind;
use monitor_plugin_abi::v3::DisplayMode;
use monitor_plugin_abi::{
    ABI_VERSION_V2, CONFIG_KIND_CHECKBOX, CONFIG_KIND_NUMBER, ConfigItem, GridRequest, HostApi,
    MetricValueV2, PluginInfoV2,
};

// =====================================================================
//  i18n 翻译回调（plugin_init 时保存，plugin_fetch / monitor.rs 时使用）
// =====================================================================

// 保存 translate 回调（plugin_init 时设置）
static TRANSLATE_FN: OnceLock<extern "C" fn(*const c_char, *const c_char, *mut c_char, u32) -> u32> = OnceLock::new();
// 插件 ID 的 CString（用于调用 translate 回调）
static PLUGIN_ID_CSTR: OnceLock<CString> = OnceLock::new();

/// 初始化翻译回调（在 plugin_init 中调用）
fn init_translate(host: &HostApi) {
    if let Some(fn_ptr) = host.translate {
        let _ = TRANSLATE_FN.set(fn_ptr);
    }
}

/// 翻译 i18n key，失败时返回 key 本身。
/// `pub(crate)` 让 monitor.rs 也能调用（DeviceKind::label 使用）。
pub(crate) fn tr(key: &str) -> String {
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
    let written = fn_ptr(plugin_id.as_ptr(), c_key.as_ptr(), buf.as_mut_ptr() as *mut c_char, buf.len() as u32);
    if written == 0 {
        return key.to_string();
    }
    // written 含 NUL，取 written-1 字节
    String::from_utf8_lossy(&buf[..written as usize - 1]).into_owned()
}

// =====================================================================
//  配置项（运行时由 plugin_config_update 更新）
// =====================================================================

/// 扫描间隔（秒）：fetch 时若上次扫描距今不足此值则复用缓存。
/// 默认 2 秒，避免每秒 fetch 都查注册表
static CHECK_INTERVAL: Mutex<u64> = Mutex::new(2);

/// 翻页间隔（秒）：多设备被占用时每页显示时长
static SCROLL_INTERVAL: Mutex<u64> = Mutex::new(4);

/// 是否监控摄像头
static ENABLE_CAMERA: Mutex<bool> = Mutex::new(true);

/// 是否监控麦克风
static ENABLE_MIC: Mutex<bool> = Mutex::new(true);

// =====================================================================
//  扫描缓存
// =====================================================================

struct CachedScan {
    /// 当前正在使用的设备列表：(设备类型, 进程名)
    usages: Vec<(DeviceKind, String)>,
    scanned_at: Instant,
}

/// 扫描结果缓存，按 CHECK_INTERVAL 复用，避免重复查询注册表
static CACHED_SCAN: Mutex<Option<CachedScan>> = Mutex::new(None);

/// fetch 返回字符串的所有权容器（指针需存活到下次 fetch）
/// 与 weather_plugin 同款结构：CString 持有文本所有权，cell_ptrs 持有指针数组
static CACHED_STRINGS: Mutex<Option<CachedStrings>> = Mutex::new(None);

struct CachedStrings {
    _strings: Vec<CString>,
    _cell_ptrs: Vec<*const c_char>,
    _value: MetricValueV2,
    /// 上次渲染的 top/bottom 文本，内容没变就直接返回旧指针
    top: String,
    bot: String,
}
unsafe impl Send for CachedStrings {}
unsafe impl Sync for CachedStrings {}

/// 翻页时钟基准（首次 fetch 时初始化，永不重置）
/// 这样即使扫描结果不变化，翻页位置也是连续的
static ROTATION_EPOCH: OnceLock<Instant> = OnceLock::new();

// =====================================================================
//  配置项定义
// =====================================================================

static CONFIG_ITEMS: [ConfigItem; 4] = [
    ConfigItem {
        key: c"check_interval".as_ptr(),
        label: c"config.check_interval.label".as_ptr(),
        kind: CONFIG_KIND_NUMBER,
        default_value: c"2".as_ptr(),
        options: std::ptr::null(),
        description: c"config.check_interval.description".as_ptr(),
    },
    ConfigItem {
        key: c"scroll_interval".as_ptr(),
        label: c"config.scroll_interval.label".as_ptr(),
        kind: CONFIG_KIND_NUMBER,
        default_value: c"4".as_ptr(),
        options: std::ptr::null(),
        description: c"config.scroll_interval.description".as_ptr(),
    },
    ConfigItem {
        key: c"enable_camera".as_ptr(),
        label: c"config.enable_camera.label".as_ptr(),
        kind: CONFIG_KIND_CHECKBOX,
        default_value: c"1".as_ptr(),
        options: std::ptr::null(),
        description: c"config.enable_camera.description".as_ptr(),
    },
    ConfigItem {
        key: c"enable_microphone".as_ptr(),
        label: c"config.enable_microphone.label".as_ptr(),
        kind: CONFIG_KIND_CHECKBOX,
        default_value: c"1".as_ptr(),
        options: std::ptr::null(),
        description: c"config.enable_microphone.description".as_ptr(),
    },
];

// =====================================================================
//  导出函数
// =====================================================================

#[unsafe(no_mangle)]
pub extern "C" fn plugin_abi_version() -> u32 {
    ABI_VERSION_V2
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_get_info() -> *const PluginInfoV2 {
    static INFO: PluginInfoV2 = PluginInfoV2 {
        id: c"mic_camera_monitor".as_ptr(),
        name: c"plugin.name".as_ptr(),
        version: c"0.1.0".as_ptr(),
        author: c"Creat.wu".as_ptr(),
        description: c"plugin.description".as_ptr(),
        config_count: CONFIG_ITEMS.len() as u32,
        configs: CONFIG_ITEMS.as_ptr(),
        grid: GridRequest::CELL_2X1,
        input_mask: 0,
        display_mode: DisplayMode::Overlay as u8,
    };
    &INFO
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_init(host: *const HostApi) -> i32 {
    if !host.is_null() {
        init_translate(unsafe { &*host });
    }
    let _ = PLUGIN_ID_CSTR.set(CString::new("mic_camera_monitor").unwrap());
    *CHECK_INTERVAL.lock().unwrap() = 2;
    *SCROLL_INTERVAL.lock().unwrap() = 4;
    *ENABLE_CAMERA.lock().unwrap() = true;
    *ENABLE_MIC.lock().unwrap() = true;
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_config_update(
    key: *const c_char,
    value: *const c_char,
) -> bool {
    if key.is_null() || value.is_null() {
        return false;
    }
    let key_str = unsafe { CStr::from_ptr(key) }.to_string_lossy().into_owned();
    let value_str = unsafe { CStr::from_ptr(value) }.to_string_lossy().into_owned();
    match key_str.as_str() {
        "check_interval" => match value_str.parse::<u64>() {
            Ok(secs) if secs >= 1 => {
                *CHECK_INTERVAL.lock().unwrap() = secs;
                true
            }
            _ => false,
        },
        "scroll_interval" => match value_str.parse::<u64>() {
            Ok(secs) if secs >= 1 => {
                *SCROLL_INTERVAL.lock().unwrap() = secs;
                true
            }
            _ => false,
        },
        "enable_camera" => {
            *ENABLE_CAMERA.lock().unwrap() = value_str != "0";
            true
        }
        "enable_microphone" => {
            *ENABLE_MIC.lock().unwrap() = value_str != "0";
            true
        }
        _ => false,
    }
}

/// v2 fetch：一个插件 = 一个整体输出，返回单个 MetricValueV2 指针。
/// - mask bit 0 = 0（插件被禁用）→ 返回 null
/// - 无设备占用 → 返回 null（隐藏 tile）
/// - 有设备占用 → 返回双行文本（按翻页间隔轮播多设备）
#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_fetch(mask: u32) -> *const MetricValueV2 {
    if mask & 1 == 0 {
        return std::ptr::null();
    }

    let usages = get_active_usages();
    if usages.is_empty() {
        return std::ptr::null();
    }

    // 多设备翻页：按 ROTATION_EPOCH 计算当前页索引
    let scroll_interval = *SCROLL_INTERVAL.lock().unwrap();
    let epoch = ROTATION_EPOCH.get_or_init(Instant::now);
    let idx = if usages.len() == 1 {
        0
    } else {
        (epoch.elapsed().as_millis() / (scroll_interval * 1000) as u128) as usize % usages.len()
    };
    let (kind, process) = &usages[idx];

    let top_text = format!("{} {}", kind.label(), tr("status.in_use"));
    let bot_text = format!("{}{}", tr("label.process"), process);

    // fingerprint：内容没变就直接返回旧指针，跳过 CString 重建
    {
        let cs = CACHED_STRINGS.lock().unwrap();
        if let Some(ref c) = *cs {
            if c.top == top_text && c.bot == bot_text {
                return &c._value as *const MetricValueV2;
            }
        }
    }

    // 重建 CString + cells 数组（NULL 结尾）
    let mut strings: Vec<CString> = Vec::with_capacity(2);
    let mut cell_ptrs: Vec<*const c_char> = Vec::with_capacity(3);

    let top_cstr = match CString::new(top_text.as_str()) {
        Ok(c) => c,
        Err(_) => return std::ptr::null(),
    };
    cell_ptrs.push(top_cstr.as_ptr());
    strings.push(top_cstr);

    let bot_cstr = match CString::new(bot_text.as_str()) {
        Ok(c) => c,
        Err(_) => return std::ptr::null(),
    };
    cell_ptrs.push(bot_cstr.as_ptr());
    strings.push(bot_cstr);

    cell_ptrs.push(std::ptr::null());

    let value = MetricValueV2 {
        cells: cell_ptrs.as_ptr(),
        level: 0,
    };

    let mut cs = CACHED_STRINGS.lock().unwrap();
    *cs = Some(CachedStrings {
        _strings: strings,
        _cell_ptrs: cell_ptrs,
        _value: value,
        top: top_text,
        bot: bot_text,
    });

    &cs.as_ref().unwrap()._value as *const MetricValueV2
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_shutdown() {
    *CACHED_SCAN.lock().unwrap() = None;
    *CACHED_STRINGS.lock().unwrap() = None;
}

// =====================================================================
//  内部实现
// =====================================================================

/// 获取当前正在使用的设备列表（带缓存）。
/// 缓存按 CHECK_INTERVAL 复用，避免每次 fetch 都查注册表。
fn get_active_usages() -> Vec<(DeviceKind, String)> {
    let check_interval = *CHECK_INTERVAL.lock().unwrap();
    let enable_camera = *ENABLE_CAMERA.lock().unwrap();
    let enable_mic = *ENABLE_MIC.lock().unwrap();

    // 缓存有效则直接返回
    {
        let guard = CACHED_SCAN.lock().unwrap();
        if let Some(ref c) = *guard {
            if c.scanned_at.elapsed().as_secs() < check_interval {
                return c.usages.clone();
            }
        }
    }

    // 重新扫描注册表
    let mut usages: Vec<(DeviceKind, String)> = Vec::new();
    if enable_camera {
        for process in monitor::scan_active_apps("camera") {
            usages.push((DeviceKind::Camera, process));
        }
    }
    if enable_mic {
        for process in monitor::scan_active_apps("microphone") {
            usages.push((DeviceKind::Microphone, process));
        }
    }

    *CACHED_SCAN.lock().unwrap() = Some(CachedScan {
        usages: usages.clone(),
        scanned_at: Instant::now(),
    });

    usages
}
