// =====================================================================
//  weather_plugin/src/lib.rs
//  ---------------------------------------------------------------------
//  天气监控插件 — ABI v2
//  双 cell 滚动显示，支持双数据源切换：wttr.in / Open-Meteo。
//
//  两个数据源的解析代码分别在 source_wttr.rs 和 source_open_meteo.rs，
//  本文件只包含：插件导出函数、通用数据模型、滚动页构建、HTTP 传输层。
//
//  重要：plugin_fetch 永不阻塞。
//  首次缓存为空时返回"⏳ 加载中"占位，后台请求完成后下次 fetch 自动用真实数据。
// =====================================================================

mod source_open_meteo;
mod source_wttr;

use chrono::{Datelike, Local};
use monitor_plugin_abi::v3::DisplayMode;
use monitor_plugin_abi::{
    ABI_VERSION_V2, CONFIG_KIND_NUMBER, CONFIG_KIND_SELECT, CONFIG_KIND_TEXT, ConfigItem,
    GridRequest, HostApi, MetricValueV2, PluginInfoV2,
};
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;
use windows::core::PCWSTR;
use windows::core::w;
use windows::Win32::Networking::WinHttp::WinHttpCloseHandle;

// ---------------------------------------------------------------------
// 通用数据模型 — 两个数据源都转换为此结构
// ---------------------------------------------------------------------

/// 天气数据通用模型，与数据源无关。
/// 两个源模块分别将各自的 API 响应转换为此结构，build_pages 只依赖此模型。
pub(crate) struct WeatherData {
    pub current_temp_c: String,
    pub current_condition: WeatherCondition,
    /// 查询位置的当前小时（0-23），用于计算时段。
    /// wttr.in 用机器本地小时（API 不返回位置时间）；
    /// Open-Meteo 从 current.time 解析位置本地小时。
    pub current_hour: u32,
    pub today_hourly: Vec<HourlyPoint>,
    pub tomorrow_hourly: Vec<HourlyPoint>,
}

/// 逐时预报单点
pub(crate) struct HourlyPoint {
    pub hour: u32,
    pub temp_c: String,
    pub condition: WeatherCondition,
}

/// 天气状况枚举 — 统一两个数据源的天气码。
///
/// 各数据源的原始编码（wttr.in weatherCode / WMO weather_code）
/// 在各自模块中映射到此枚举，lib.rs 只需面对统一类型。
#[derive(Clone, Copy)]
pub(crate) enum WeatherCondition {
    Clear,
    PartlyCloudy,
    Cloudy,
    Overcast,
    Fog,
    FreezingFog,
    LightRain,
    Rain,
    HeavyRain,
    FreezingRain,
    LightSnow,
    Snow,
    HeavySnow,
    Blizzard,
    Sleet,
    Hail,
    Thunder,
    Thunderstorm,
    Unknown,
}

impl WeatherCondition {
    /// 返回用于显示的 Unicode 天气符号。
    ///
    /// 使用基础 Unicode 符号（Miscellaneous Symbols / Dingbats 区块），
    /// **不含 VS16 变体选择符**（U+FE0F），避免出现以下问题：
    ///   - 部分 emoji（🥶🧊🌫️ 等）在旧版 Windows 缺字，渲染为白色方块
    ///   - 全彩 emoji 与任务栏文字色调不协调
    ///
    /// 大部分符号默认文本呈现（单色，跟随文字颜色），与任务栏主题协调。
    /// ⛅ 和 ⚡ 默认 emoji 呈现（彩色），但二者在 Windows 7+ 均有字体支持，
    /// 不会出现白块问题。
    pub fn symbol(&self) -> &'static str {
        match self {
            Self::Clear => "☀",   // U+2600 SUN
            Self::PartlyCloudy => "⛅", // U+26C5 SUN BEHIND CLOUD
            Self::Cloudy | Self::Overcast | Self::Fog => "☁", // U+2601 CLOUD
            Self::FreezingFog => "❄", // U+2744 SNOWFLAKE
            Self::LightRain | Self::Rain | Self::HeavyRain | Self::FreezingRain => "☔", // U+2614 UMBRELLA WITH RAIN
            Self::LightSnow | Self::Snow | Self::HeavySnow | Self::Blizzard
            | Self::Sleet | Self::Hail => "❄", // U+2744 SNOWFLAKE
            Self::Thunder | Self::Thunderstorm => "⚡", // U+26A1 HIGH VOLTAGE
            Self::Unknown => "☁", // 兜底用云朵
        }
    }
}

// ---------------------------------------------------------------------
// 全局状态
// ---------------------------------------------------------------------

/// 数据源（"wttr" / "open_meteo"，默认 "wttr"）
static SOURCE: Mutex<String> = Mutex::new(String::new());

/// 当前城市配置（默认 Beijing，可通过 plugin_config_update 修改）
static CITY: Mutex<String> = Mutex::new(String::new());

/// 滚动间隔（秒，默认 5）
static INTERVAL_SEC: Mutex<u64> = Mutex::new(5);

/// 上次请求的天气缓存（避免频繁请求，10 分钟内复用）
static WEATHER_CACHE: Mutex<Option<WeatherCache>> = Mutex::new(None);

/// 拉取失败时的错误信息（成功后清空）。
/// fetch 失败且 cache 为空时，UI 显示此错误而非"加载中"。
static FETCH_ERROR: Mutex<Option<String>> = Mutex::new(None);

struct WeatherCache {
    city: String,
    fetched_at: Instant,
    data: WeatherData,
}

/// fetch 返回字符串的所有权容器（指针需存活到下次 fetch）
/// v2 新 ABI：一个插件返回 1 条 MetricValueV2，cells 数组含 2 段文本（top + bottom）
static CACHED_STRINGS: Mutex<Option<CachedStrings>> = Mutex::new(None);

struct CachedStrings {
    _strings: Vec<CString>,         // cell 文本所有权
    _cell_ptrs: Vec<*const c_char>, // cells 数组（NULL 结尾）
    _value: MetricValueV2,          // 单条 metric value
    /// 上次渲染的 top/bottom 文本，内容没变就直接返回旧指针
    top: String,
    bot: String,
}
unsafe impl Send for CachedStrings {}
unsafe impl Sync for CachedStrings {}

/// 滚动时钟基准（首次 fetch 时初始化，永不重置）
/// 这样即使天气数据 10 分钟刷新一次，滚动位置也是连续的
static ROTATION_EPOCH: OnceLock<Instant> = OnceLock::new();

/// 后台请求线程句柄：plugin_shutdown 时 join 等待退出，避免 DLL 卸载导致野指针崩溃。
/// None = 当前无请求线程；Some(handle) = 有线程在跑（已退出但未 join 也算）。
static FETCH_THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

// v2 mask 语义：bit 0 = 插件整体开关（host 层为 v2 插件构造 1 个伪 metric，
// mask bit 0 即该伪 metric 的 enabled 状态）。1=启用，0=禁用。
const PLUGIN_ENABLED_BIT: u32 = 0;

#[inline]
fn is_plugin_enabled(mask: u32) -> bool {
    mask & (1 << PLUGIN_ENABLED_BIT) != 0
}

// ---------------------------------------------------------------------
// i18n 翻译回调（plugin_init 时保存，plugin_fetch 时使用）
// ---------------------------------------------------------------------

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

/// 翻译 i18n key，失败时返回 key 本身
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
    let written = fn_ptr(plugin_id.as_ptr(), c_key.as_ptr(), buf.as_mut_ptr() as *mut c_char, buf.len() as u32);
    if written == 0 {
        return key.to_string();
    }
    // written 含 NUL，取 written-1 字节
    String::from_utf8_lossy(&buf[..written as usize - 1]).into_owned()
}

// ---------------------------------------------------------------------
// 静态元数据
// ---------------------------------------------------------------------

/// SELECT 选项数组包装器（raw pointer 数组需要手动 impl Sync）
#[repr(C)]
struct SourceOptions {
    ptrs: [*const c_char; 3], // wttr, open_meteo, null
}
unsafe impl Sync for SourceOptions {}

static SOURCE_OPTIONS: SourceOptions = SourceOptions {
    ptrs: [
        c"wttr".as_ptr(),
        c"open_meteo".as_ptr(),
        std::ptr::null(), // NULL 结尾
    ],
};

/// 配置项：数据源（下拉）+ 城市（文本）+ 滚动间隔（数字）
static CONFIG_ITEMS: [ConfigItem; 3] = [
    ConfigItem {
        key: c"source".as_ptr(),
        label: c"config.source.label".as_ptr(),
        kind: CONFIG_KIND_SELECT,
        default_value: c"wttr".as_ptr(),
        options: SOURCE_OPTIONS.ptrs.as_ptr(),
        description: c"config.source.description".as_ptr(),
    },
    ConfigItem {
        key: c"city".as_ptr(),
        label: c"config.city.label".as_ptr(),
        kind: CONFIG_KIND_TEXT,
        default_value: c"Beijing".as_ptr(),
        options: std::ptr::null(),
        description: c"config.city.description".as_ptr(),
    },
    ConfigItem {
        key: c"interval".as_ptr(),
        label: c"config.interval.label".as_ptr(),
        kind: CONFIG_KIND_NUMBER,
        default_value: c"5".as_ptr(),
        options: std::ptr::null(),
        description: c"config.interval.description".as_ptr(),
    },
];

// ---------------------------------------------------------------------
// 导出函数
// ---------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_abi_version() -> u32 {
    ABI_VERSION_V2
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_get_info() -> *const PluginInfoV2 {
    static INFO: PluginInfoV2 = PluginInfoV2 {
        id: c"weather".as_ptr(),
        name: c"plugin.name".as_ptr(),
        version: c"0.6.0".as_ptr(),
        author: c"Creat.wu".as_ptr(),
        description: c"plugin.description".as_ptr(),
        config_count: CONFIG_ITEMS.len() as u32,
        configs: CONFIG_ITEMS.as_ptr(),
        grid: GridRequest::CELL_2X1,
        input_mask: 0,
        display_mode: DisplayMode::Tile as u8,
    };
    &INFO
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_init(host: *const HostApi) -> i32 {
    if !host.is_null() {
        init_translate(unsafe { &*host });
    }
    let _ = PLUGIN_ID_CSTR.set(CString::new("weather").unwrap());
    *SOURCE.lock().unwrap() = "wttr".to_string();
    *CITY.lock().unwrap() = "Beijing".to_string();
    *INTERVAL_SEC.lock().unwrap() = 5;
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_config_update(key: *const c_char, value: *const c_char) -> bool {
    if key.is_null() || value.is_null() {
        return false;
    }
    let key_cstr = unsafe { CStr::from_ptr(key) };
    let value_cstr = unsafe { CStr::from_ptr(value) };
    let key_str = match key_cstr.to_str() {
        Ok(s) => s,
        Err(_) => return false,
    };
    let value_str = match value_cstr.to_str() {
        Ok(s) => s,
        Err(_) => return false,
    };
    match key_str {
        "source" => {
            let new_source = value_str.to_string();
            let changed = *SOURCE.lock().unwrap() != new_source;
            *SOURCE.lock().unwrap() = new_source;
            // 切换数据源时清空缓存和错误，强制下次 fetch 用新源
            if changed {
                *WEATHER_CACHE.lock().unwrap() = None;
                *FETCH_ERROR.lock().unwrap() = None;
            }
            true
        }
        "city" => {
            *CITY.lock().unwrap() = value_str.to_string();
            true
        }
        "interval" => match value_str.parse::<u64>() {
            Ok(secs) if secs > 0 => {
                *INTERVAL_SEC.lock().unwrap() = secs;
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// v2 fetch：一个插件 = 一个整体输出，返回单个 MetricValueV2 指针。
/// `mask` 的 bit 0 = 插件整体开关（1=启用，0=禁用，禁用时返回 null）。
/// 返回 null 表示本帧无数据。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_fetch(mask: u32) -> *const MetricValueV2 {
    if !is_plugin_enabled(mask) {
        return std::ptr::null();
    }

    let city = CITY.lock().unwrap().clone();
    let interval_sec = *INTERVAL_SEC.lock().unwrap();
    let source = SOURCE.lock().unwrap().clone();

    // 判断是否需要刷新：city 变了或超过 10 分钟，异步触发后台请求
    let need_refresh = {
        let guard = WEATHER_CACHE.lock().unwrap();
        match guard.as_ref() {
            None => true,
            Some(c) => c.city != city || c.fetched_at.elapsed().as_secs() > 600,
        }
    };
    if need_refresh {
        try_fetch_async(&city, &source);
    }

    // 取当前页文本：每次 fetch 实时 build_pages（走 tr() 回调，语言切换即时生效）
    // 无缓存时：优先显示错误信息（如有），否则显示"加载中"
    let (top_text, bot_text) = {
        let guard = WEATHER_CACHE.lock().unwrap();
        match guard.as_ref() {
            Some(cache) => {
                let pages = build_pages(cache);
                let idx = (ROTATION_EPOCH
                    .get_or_init(Instant::now)
                    .elapsed()
                    .as_millis()
                    / (interval_sec * 1000) as u128) as usize
                    % pages.len();
                pages[idx].clone()
            }
            None => {
                drop(guard);
                // 无缓存：检查是否有错误信息
                let error = FETCH_ERROR.lock().unwrap();
                match error.as_ref() {
                    Some(msg) => {
                        // 截断过长的错误信息，避免超出 cell 宽度
                        let truncated: String = msg.chars().take(20).collect();
                        (tr("status.error"), truncated)
                    }
                    None => (tr("status.loading"), String::new()),
                }
            }
        }
    };

    // fingerprint：内容没变就直接返回旧指针，跳过 CString 重建
    {
        let cs = CACHED_STRINGS.lock().unwrap();
        if let Some(ref c) = *cs {
            if c.top == top_text && c.bot == bot_text {
                return &c._value as *const MetricValueV2;
            }
        }
    }

    // 重建 CString + cells 数组
    let mut strings: Vec<CString> = Vec::new();
    let mut cell_ptrs: Vec<*const c_char> = Vec::new();

    let top_clean = top_text.replace('\0', " ");
    let top_cstr = CString::new(top_clean).unwrap_or_else(|_| CString::new("").unwrap());
    cell_ptrs.push(top_cstr.as_ptr());
    strings.push(top_cstr);

    let bot_clean = bot_text.replace('\0', " ");
    let bot_cstr = CString::new(bot_clean).unwrap_or_else(|_| CString::new("").unwrap());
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
pub unsafe extern "C" fn plugin_shutdown() {
    *SOURCE.lock().unwrap() = "wttr".to_string();
    *CITY.lock().unwrap() = String::new();
    *INTERVAL_SEC.lock().unwrap() = 5;
    *WEATHER_CACHE.lock().unwrap() = None;
    *FETCH_ERROR.lock().unwrap() = None;
    *CACHED_STRINGS.lock().unwrap() = None;
    // 等待后台请求线程退出，避免 DLL 卸载后线程继续访问已释放内存导致野指针崩溃。
    // join 会阻塞直到线程退出（http_get 有 10s 超时，最多等 ~10s）。
    if let Some(handle) = FETCH_THREAD.lock().unwrap().take() {
        let _ = handle.join();
    }
}

// ---------------------------------------------------------------------
// 内部实现
// ---------------------------------------------------------------------

/// 异步请求天气：在后台线程执行，不阻塞 fetch
/// 首次调用时 spawn 线程；若上一个线程仍在跑则跳过（避免重复请求）。
/// 线程句柄存 FETCH_THREAD，plugin_shutdown 时 join 等待退出。
///
/// 根据 `source` 参数分发到对应的数据源模块。
/// fetch 返回 Result，成功时更新缓存并清空错误，失败时记录错误信息供 UI 展示。
fn try_fetch_async(city: &str, source: &str) {
    let mut slot = FETCH_THREAD.lock().unwrap();
    // 上一个线程还在跑（is_finished = false）：跳过本次请求
    if let Some(h) = slot.as_ref() {
        if !h.is_finished() {
            return;
        }
    }
    // 上一个线程已退出但未 join：先 join 回收，避免资源泄漏
    if let Some(h) = slot.take() {
        let _ = h.join();
    }

    let city_owned = city.to_string();
    let source_owned = source.to_string();
    let handle = std::thread::spawn(move || {
        let result = match source_owned.as_str() {
            "open_meteo" => source_open_meteo::fetch(&city_owned),
            _ => source_wttr::fetch(&city_owned),
        };
        match result {
            Ok(data) => {
                let cache = WeatherCache {
                    city: city_owned,
                    fetched_at: Instant::now(),
                    data,
                };
                *WEATHER_CACHE.lock().unwrap() = Some(cache);
                *FETCH_ERROR.lock().unwrap() = None;
            }
            Err(msg) => {
                *FETCH_ERROR.lock().unwrap() = Some(msg);
            }
        }
    });
    *slot = Some(handle);
}

/// 构建滚动页列表（每页 = (top, bottom) 两行文本）
///
/// 页 1：
///   top:    {cityname} {星期}（如 "北京 星期三"）
///   bottom: {当前时段} {温度}°C {天气符号}
///
/// 页 2：
///   top:    {今日下一时段} {温度}°C {天气符号}（当前时段之后的第一个不同时段）
///   bottom: 明日{同时段} {温度}°C {天气符号}
fn build_pages(cache: &WeatherCache) -> Vec<(String, String)> {
    let city = &cache.city;
    let data = &cache.data;
    let current_hour = data.current_hour;
    let cur_period = hour_to_period(current_hour);

    // ---- 页 1 ----
    let page1_top = format!("{} {}", city, weekday_zh(Local::now().weekday()));

    let page1_bottom = format!(
        "{} {}°C {}",
        cur_period,
        data.current_temp_c,
        data.current_condition.symbol()
    );

    // ---- 页 2 ----
    // top: 今日下一时段（当前时间之后、且时段不同于当前的第一个 hourly）
    //      若今日剩余 hourly 都属当前时段，回退到明日的第一个不同时段
    let page2_top = {
        let next = data
            .today_hourly
            .iter()
            .find(|h| h.hour > current_hour && hour_to_period(h.hour) != cur_period)
            .or_else(|| {
                data.tomorrow_hourly
                    .iter()
                    .find(|h| hour_to_period(h.hour) != cur_period)
            });
        match next {
            Some(h) => format!(
                "{} {}°C {}",
                hour_to_period(h.hour),
                h.temp_c,
                h.condition.symbol()
            ),
            None => String::new(),
        }
    };

    // bottom: 明日同时段（明日 hourly 里属于当前时段的第一个点）
    let page2_bottom = data
        .tomorrow_hourly
        .iter()
        .find(|h| hour_to_period(h.hour) == cur_period)
        .map(|h| format!("{} {}°C {}", tr("label.tomorrow"), h.temp_c, h.condition.symbol()))
        .unwrap_or_default();

    let mut pages = vec![(page1_top, page1_bottom)];

    // 页 2 仅在有内容时加入滚动
    if !page2_top.is_empty() || !page2_bottom.is_empty() {
        pages.push((page2_top, page2_bottom));
    }

    pages
}

/// chrono Weekday → 中文星期名
fn weekday_zh(w: chrono::Weekday) -> String {
    let key = match w {
        chrono::Weekday::Mon => "weekday.0",
        chrono::Weekday::Tue => "weekday.1",
        chrono::Weekday::Wed => "weekday.2",
        chrono::Weekday::Thu => "weekday.3",
        chrono::Weekday::Fri => "weekday.4",
        chrono::Weekday::Sat => "weekday.5",
        chrono::Weekday::Sun => "weekday.6",
    };
    tr(key)
}

/// 本地小时数 → 中文时段名
/// 一天分为：上午(06-11) / 下午(12-17) / 傍晚(18-20) / 夜间(21-05)
fn hour_to_period(hour: u32) -> String {
    let key = match hour {
        6..=11 => "period.morning",
        12..=17 => "period.afternoon",
        18..=20 => "period.evening",
        _ => "period.night",
    };
    tr(key)
}

// ---------------------------------------------------------------------
// HTTP 传输层 — 两个数据源共用
// ---------------------------------------------------------------------

/// 通过 WinHTTP 发起 HTTPS GET 请求，返回响应体。
///
/// 使用 Windows 系统自带的 WinHTTP API（winhttp.dll），不引入第三方 HTTP 库，
/// 避免 ureq + tls 依赖让 DLL 体积增加 1.5MB。
/// 超时设为 10 秒（连接/发送/接收各 10s），避免后台线程卡死。
///
/// 句柄管理：WinHttpOpen / WinHttpConnect / WinHttpOpenRequest 返回的 HINTERNET
/// 用 SafeHandle 包装，Drop 自动调 WinHttpCloseHandle。无论从哪条路径返回，
/// 三个句柄都会被安全释放，杜绝句柄泄漏。
pub(crate) fn http_get(host: &str, path: &str) -> Option<Vec<u8>> {
    use windows::Win32::Networking::WinHttp::*;

    // WinHTTP 需要宽字符串（UTF-16，以 \0 结尾）
    let user_agent = to_wide("Mate8Weather");
    let host_wide = to_wide(host);
    let path_wide = to_wide(path);

    unsafe {
        // 1. 创建 WinHTTP 会话
        let h_session = WinHttpOpen(
            PCWSTR(user_agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if h_session.is_null() {
            return None;
        }
        let h_session = SafeHandle::new(h_session);

        // 2. 设置超时：连接/发送/接收各 10 秒（resolve 用默认）
        let _ = WinHttpSetTimeouts(h_session.raw(), 0, 10_000, 10_000, 10_000);

        // 3. 连接服务器（端口 443 = HTTPS）
        let h_connect = WinHttpConnect(h_session.raw(), PCWSTR(host_wide.as_ptr()), 443, 0);
        if h_connect.is_null() {
            return None;
        }
        let h_connect = SafeHandle::new(h_connect);

        // 4. 创建 HTTPS GET 请求
        let h_request = WinHttpOpenRequest(
            h_connect.raw(),
            w!("GET"),
            PCWSTR(path_wide.as_ptr()),
            w!("HTTP/1.1"),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if h_request.is_null() {
            return None;
        }
        let h_request = SafeHandle::new(h_request);

        // 5. 发送请求
        WinHttpSendRequest(h_request.raw(), None, None, 0, 0, 0).ok()?;

        // 6. 接收响应
        WinHttpReceiveResponse(h_request.raw(), std::ptr::null_mut()).ok()?;

        // 7. 循环读取响应体
        let mut body = Vec::<u8>::new();
        let mut buf = [0u8; 8192];
        loop {
            let mut bytes_read: u32 = 0;
            if WinHttpReadData(
                h_request.raw(),
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                &mut bytes_read,
            )
            .is_err()
            {
                break;
            }
            if bytes_read == 0 {
                break;
            }
            body.extend_from_slice(&buf[..bytes_read as usize]);
            if body.len() > 10 * 1024 * 1024 {
                break;
            }
        }

        // SafeHandle Drop 自动 close 全部句柄
        Some(body)
    }
}

/// 字符串 → UTF-16 + NUL 结尾（WinHTTP PCWSTR 需要的格式）
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// WinHTTP HINTERNET 的 RAII 包装器：Drop 自动调用 WinHttpCloseHandle。
/// 保证无论从哪条路径返回，句柄都被释放，杜绝泄漏。
/// windows 0.57 中 HINTERNET 即 `*mut c_void`，不再导出类型别名。
struct SafeHandle(*mut c_void);

impl SafeHandle {
    /// 从 WinHttpOpen/Connect/OpenRequest 的返回值构造。
    /// 调用方应在外层完成 null 检查后再传入。
    unsafe fn new(handle: *mut c_void) -> Self {
        debug_assert!(!handle.is_null(), "SafeHandle 收到 null HINTERNET");
        Self(handle)
    }

    /// 取裸句柄供后续 API 调用使用
    fn raw(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for SafeHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}
