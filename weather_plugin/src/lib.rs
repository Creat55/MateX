// 天气监控插件 - ABI v2 示例
// 演示 v2 双 cell 模式 + 滚动：每页 top + bottom 两行，按间隔在多页间切换
// 数据源：wttr.in JSON API（支持中文城市名）
//
// 重要：fetch_weather 在后台线程异步执行，collect 永不阻塞。
// 首次缓存为空时返回"⏳ 加载中"占位，后台请求完成后下次 collect 自动用真实数据。

use chrono::{Datelike, Local, Timelike};
use monitor_plugin_abi::{
    ABI_VERSION_V2, CONFIG_KIND_NUMBER, CONFIG_KIND_TEXT, ConfigItem, GridRequest, HostApi,
    MetricInfo, MetricValueV2, PluginInfoV2,
};
use serde::Deserialize;
use std::ffi::{CStr, CString, c_char};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

// ---------------------------------------------------------------------
// 全局状态
// ---------------------------------------------------------------------

/// 当前城市配置（默认 Beijing，可通过 plugin_config_update 修改）
static CITY: Mutex<Option<String>> = Mutex::new(None);

/// 滚动间隔（秒，默认 5）
static INTERVAL_SEC: Mutex<Option<u64>> = Mutex::new(None);

/// 上次请求的天气缓存（避免频繁请求，10 分钟内复用）
static WEATHER_CACHE: Mutex<Option<WeatherCache>> = Mutex::new(None);

struct WeatherCache {
    city: String,
    fetched_at: Instant,
    json: WttrResponse,
}

/// collect 返回字符串的所有权容器（指针需存活到下次 collect）
/// v2 新 ABI：1 个 metric 返回 1 条 MetricValueV2，cells 数组含 2 段文本（top + bottom）
static CACHED_STRINGS: Mutex<Option<CachedStrings>> = Mutex::new(None);

struct CachedStrings {
    _strings: Vec<CString>,           // cell 文本所有权
    _cell_ptrs: Vec<*const c_char>,   // cells 数组（NULL 结尾）
    _value: MetricValueV2,            // 单条 metric value
}
unsafe impl Send for CachedStrings {}
unsafe impl Sync for CachedStrings {}

/// 滚动时钟基准（首次 collect 时初始化，永不重置）
/// 这样即使天气数据 10 分钟刷新一次，滚动位置也是连续的
static ROTATION_EPOCH: OnceLock<Instant> = OnceLock::new();

/// 后台请求锁：防止重复 spawn 请求线程（true=有请求正在进行）
static FETCHING: Mutex<bool> = Mutex::new(false);

// 指标位掩码：与 METRIC_SETTINGS 顺序一致（仅 1 个指标）
const CURRENT: u32 = 0;

#[inline]
fn has_bit(mask: u32, bit: u32) -> bool {
    mask & (1 << bit) != 0
}

// ---------------------------------------------------------------------
// 静态元数据
// ---------------------------------------------------------------------

/// 本插件仅 1 个指标，collect 返回 1 条 MetricValueV2，cells 数组含 2 段文本（top + bottom）。
/// 网格申请 2×1：占用 2 行 1 列（纵向 2 cell），宿主排版引擎据此分配空间。
static METRIC_SETTINGS: [MetricInfo; 1] = [MetricInfo {
    id: c"current".as_ptr(),
    name: c"天气".as_ptr(),
    description: c"滚动显示当前天气/今日预报/明日预报".as_ptr(),
    enabled: true,
}];

/// 每个 metric 的网格申请（与 metrics 平行，长度 = metric_count）
/// 2×1：纵向 2 cell，top 显示城市/星期或预报时段，bottom 显示温度/emoji
static GRIDS: [GridRequest; 1] = [GridRequest::CELL_2X1];

/// 配置项：城市（文本）+ 滚动间隔（数字）
static CONFIG_ITEMS: [ConfigItem; 2] = [
    ConfigItem {
        key: c"city".as_ptr(),
        label: c"城市".as_ptr(),
        kind: CONFIG_KIND_TEXT,
        default_value: c"Beijing".as_ptr(),
        options: std::ptr::null(),
        description: c"查询天气的城市名（支持中文，如 北京、上海）".as_ptr(),
    },
    ConfigItem {
        key: c"interval".as_ptr(),
        label: c"滚动间隔(秒)".as_ptr(),
        kind: CONFIG_KIND_NUMBER,
        default_value: c"5".as_ptr(),
        options: std::ptr::null(),
        description: c"每页信息的显示秒数".as_ptr(),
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
        name: c"天气监控".as_ptr(),
        version: c"0.5.0".as_ptr(),
        author: c"Creat.wu".as_ptr(),
        description: c"基于 wttr.in 的双 cell 滚动天气显示".as_ptr(),
        metric_count: METRIC_SETTINGS.len() as u32,
        metrics: METRIC_SETTINGS.as_ptr(),
        config_count: CONFIG_ITEMS.len() as u32,
        configs: CONFIG_ITEMS.as_ptr(),
        grids: GRIDS.as_ptr(),
    };
    &INFO
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_init(_host: *const HostApi) -> i32 {
    let mut city = CITY.lock().unwrap_or_else(|e| e.into_inner());
    if city.is_none() {
        *city = Some("Beijing".to_string());
    }
    drop(city);
    let mut interval = INTERVAL_SEC.lock().unwrap_or_else(|e| e.into_inner());
    if interval.is_none() {
        *interval = Some(5);
    }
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
        "city" => {
            let mut city = CITY.lock().unwrap_or_else(|e| e.into_inner());
            *city = Some(value_str.to_string());
            true
        }
        "interval" => match value_str.parse::<u64>() {
            Ok(secs) if secs > 0 => {
                let mut interval = INTERVAL_SEC.lock().unwrap_or_else(|e| e.into_inner());
                *interval = Some(secs);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_collect(mask: u32, count_out: *mut u32) -> *const MetricValueV2 {
    if count_out.is_null() {
        return std::ptr::null();
    }

    if !has_bit(mask, CURRENT) {
        unsafe { *count_out = 0 };
        return std::ptr::null();
    }

    // 1. 取当前城市 + 间隔
    let city = {
        let guard = CITY.lock().unwrap_or_else(|e| e.into_inner());
        guard.clone().unwrap_or_else(|| "Beijing".to_string())
    };
    let interval_sec = {
        let guard = INTERVAL_SEC.lock().unwrap_or_else(|e| e.into_inner());
        guard.unwrap_or(5)
    };

    // 2. 判断是否需要刷新：city 变了或超过 10 分钟
    //    异步触发后台请求，collect 永不阻塞
    let need_refresh = {
        let guard = WEATHER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            None => true,
            Some(c) => c.city != city || c.fetched_at.elapsed().as_secs() > 600,
        }
    };
    if need_refresh {
        try_fetch_async(&city);
    }

    // 3. 构建所有页（每页 = (top, bottom) 两行文本）
    //    缓存为空时返回占位文本，不阻塞
    let pages: Vec<(String, String)> = {
        let cache_guard = WEATHER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        match cache_guard.as_ref() {
            None => vec![("⏳ 加载中".to_string(), String::new())],
            Some(cache) => build_pages(cache, &city),
        }
    };

    if pages.is_empty() {
        unsafe { *count_out = 0 };
        return std::ptr::null();
    }

    // 4. 基于时间戳计算当前显示页（不受 collect 调用频率影响）
    let epoch = ROTATION_EPOCH.get_or_init(Instant::now);
    let elapsed_ms = epoch.elapsed().as_millis();
    let interval_ms = (interval_sec * 1000) as u128;
    let idx = (elapsed_ms / interval_ms) as usize % pages.len();
    let (top_text, bottom_text) = &pages[idx];

    // 5. 组装 1 个 MetricValueV2，cells = [top, bottom, NULL]
    //    v2 新 ABI：每 metric 返回 1 条，cells 数组含全部格文本（NULL 结尾）
    let mut strings: Vec<CString> = Vec::new();
    let mut cell_ptrs: Vec<*const c_char> = Vec::new();

    let top_cstr = CString::new(top_text.as_str()).unwrap();
    cell_ptrs.push(top_cstr.as_ptr());
    strings.push(top_cstr);

    // bottom 空字符串时也占位（保证 cells 数量 = 2，对应 2×1 网格的满格布局）
    let bot_cstr = CString::new(bottom_text.as_str()).unwrap();
    cell_ptrs.push(bot_cstr.as_ptr());
    strings.push(bot_cstr);

    cell_ptrs.push(std::ptr::null()); // NULL 结尾

    let value = MetricValueV2 {
        metric_id: c"current".as_ptr(),
        cells: cell_ptrs.as_ptr(),
        level: 0,
    };

    // 保持字符串 + cells 数组 + value 存活到下次 collect
    let mut cs = CACHED_STRINGS.lock().unwrap_or_else(|e| e.into_inner());
    *cs = Some(CachedStrings {
        _strings: strings,
        _cell_ptrs: cell_ptrs,
        _value: value,
    });

    // 从缓存取 value 指针（确保指向存活对象，cs 守卫在函数返回时 drop，
    // 但 CachedStrings 存在 static CACHED_STRINGS 中，下次 collect 才被替换）
    let ret_ptr = &cs.as_ref().unwrap()._value as *const MetricValueV2;
    unsafe { *count_out = 1 };
    ret_ptr
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_shutdown() {
    *CITY.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *INTERVAL_SEC.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *WEATHER_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *CACHED_STRINGS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *FETCHING.lock().unwrap_or_else(|e| e.into_inner()) = false;
}

// ---------------------------------------------------------------------
// 内部实现
// ---------------------------------------------------------------------

/// 异步请求天气：在后台线程执行，不阻塞 collect。
/// 首次调用时 spawn 线程，后续调用如果已有请求在进行则跳过。
fn try_fetch_async(city: &str) {
    // 检查是否已有请求在进行
    let mut fetching = FETCHING.lock().unwrap_or_else(|e| e.into_inner());
    if *fetching {
        return;
    }
    *fetching = true;
    drop(fetching);

    let city_owned = city.to_string();
    std::thread::spawn(move || {
        let new_cache = fetch_weather(&city_owned);
        if let Some(c) = new_cache {
            let mut guard = WEATHER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(c);
        }
        let mut fetching = FETCHING.lock().unwrap_or_else(|e| e.into_inner());
        *fetching = false;
    });
}

/// 请求 wttr.in JSON API，失败返回 None
/// 城市名会做 URL 编码以支持中文（如 "北京" → "%E5%8C%97%E4%BA%AC"）
///
/// 使用 Windows 系统自带的 WinHTTP API（winhttp.dll），不引入第三方 HTTP 库，
/// 避免 ureq + tls 依赖让 DLL 体积增加 1.5MB。
/// 超时设为 10 秒（连接/发送/接收各 10s），避免后台线程卡死。
fn fetch_weather(city: &str) -> Option<WeatherCache> {
    use windows::Win32::Networking::WinHttp::*;
    use windows::core::PCWSTR;
    use windows::core::w;

    let encoded = urlencoding::encode(city);
    // URL: https://wttr.in/{city}?format=j1&lang=zh
    let path = format!("/{}?format=j1&lang=zh", encoded);

    // WinHTTP 需要宽字符串（UTF-16，以 \0 结尾）
    let user_agent: Vec<u16> = "MatexWeather"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let host_wide: Vec<u16> = "wttr.in".encode_utf16().chain(std::iter::once(0)).collect();
    let path_wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        // 1. 创建 WinHTTP 会话（返回 HINTERNET = *mut c_void，NULL 表示失败）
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
        // 2. 设置超时：连接/发送/接收各 10 秒（resolve 用默认）
        let _ = WinHttpSetTimeouts(h_session, 0, 10_000, 10_000, 10_000);
        // 3. 连接服务器（端口 443 = HTTPS）
        let h_connect = WinHttpConnect(h_session, PCWSTR(host_wide.as_ptr()), 443, 0);
        if h_connect.is_null() {
            return None;
        }
        // 4. 创建 HTTPS GET 请求
        // WinHttpOpenRequest 第 5 参 = Referer（PCWSTR），第 6 参 = AcceptTypes（*const PCWSTR，以 NULL 结尾的指针数组）
        // 传 PCWSTR::null() 和 std::ptr::null() 表示无 Referer、接受所有类型
        let h_request = WinHttpOpenRequest(
            h_connect,
            w!("GET"),
            PCWSTR(path_wide.as_ptr()),
            w!("HTTP/1.1"),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE, // HTTPS
        );
        if h_request.is_null() {
            return None;
        }
        // 5. 发送请求（返回 Result<()>，Err 表示失败）
        if WinHttpSendRequest(h_request, None, None, 0, 0, 0).is_err() {
            return None;
        }
        // 6. 接收响应（第 2 参是 *mut c_void，传 null_mut；返回 Result<()>）
        if WinHttpReceiveResponse(h_request, std::ptr::null_mut()).is_err() {
            return None;
        }

        // 7. 循环读取响应体
        let mut body = Vec::<u8>::new();
        let mut buf = [0u8; 8192];
        loop {
            let mut bytes_read: u32 = 0;
            // WinHttpReadData 返回 Result<()>，Err 或 bytes_read == 0 表示读完
            if WinHttpReadData(
                h_request,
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
        }

        // 8. 解析 JSON
        let json: WttrResponse = serde_json::from_slice(&body).ok()?;
        Some(WeatherCache {
            city: city.to_string(),
            fetched_at: Instant::now(),
            json,
        })
    }
}

/// 构建滚动页列表（每页 = (top, bottom) 两行文本）
///
/// 页 1：
///   top:    {cityname} {星期}（如 "北京 星期三"）
///   bottom: {当前时段} {温度}°C {emoji}
///
/// 页 2：
///   top:    {今日下一时段} {温度}°C {emoji}（当前时段之后的第一个不同时段）
///   bottom: 明日{同时段} {温度}°C {emoji}
fn build_pages(cache: &WeatherCache, city: &str) -> Vec<(String, String)> {
    let current_hour = Local::now().hour();
    let cur_period = hour_to_period(current_hour);
    let cur = cache.json.current_condition.first();
    let today = cache.json.weather.first();
    let tomorrow = cache.json.weather.get(1);

    // ---- 页 1 ----
    let page1_top = format!("{} {}", city, weekday_zh(Local::now().weekday()));

    let page1_bottom = match cur {
        Some(c) => {
            let emoji = weather_code_to_emoji(&c.weatherCode);
            format!("{} {}°C {}", cur_period, c.temp_C, emoji)
        }
        None => "天气暂无".to_string(),
    };

    // ---- 页 2 ----
    // top: 今日下一时段（当前时间之后、且时段不同于当前的第一个 hourly）
    //      若今日剩余 hourly 都属当前时段，回退到明日的第一个不同时段
    let page2_top = {
        let next = today
            .and_then(|t| {
                t.hourly.iter().find(|h| {
                    let h_hour = hourly_time_to_hour(&h.time);
                    h_hour > current_hour && hour_to_period(h_hour) != cur_period
                })
            })
            .or_else(|| {
                tomorrow.and_then(|t| {
                    t.hourly.iter().find(|h| {
                        let h_hour = hourly_time_to_hour(&h.time);
                        hour_to_period(h_hour) != cur_period
                    })
                })
            });
        match next {
            Some(h) => {
                let emoji = weather_code_to_emoji(&h.weatherCode);
                let period = hour_to_period(hourly_time_to_hour(&h.time));
                format!("{} {}°C {}", period, h.tempC, emoji)
            }
            None => String::new(),
        }
    };

    // bottom: 明日同时段（明日 hourly 里属于当前时段的第一个点）
    let page2_bottom = match tomorrow {
        Some(tomorrow) => {
            let same = tomorrow.hourly.iter().find(|h| {
                let h_hour = hourly_time_to_hour(&h.time);
                hour_to_period(h_hour) == cur_period
            });
            match same {
                Some(h) => {
                    let emoji = weather_code_to_emoji(&h.weatherCode);
                    format!("明日 {}°C {}", h.tempC, emoji)
                }
                None => String::new(),
            }
        }
        None => String::new(),
    };

    let mut pages = vec![(page1_top, page1_bottom)];

    // 页 2 仅在有内容时加入滚动
    if !page2_top.is_empty() || !page2_bottom.is_empty() {
        pages.push((page2_top, page2_bottom));
    }

    pages
}

/// chrono Weekday → 中文星期名
fn weekday_zh(w: chrono::Weekday) -> &'static str {
    match w {
        chrono::Weekday::Mon => "星期一",
        chrono::Weekday::Tue => "星期二",
        chrono::Weekday::Wed => "星期三",
        chrono::Weekday::Thu => "星期四",
        chrono::Weekday::Fri => "星期五",
        chrono::Weekday::Sat => "星期六",
        chrono::Weekday::Sun => "星期日",
    }
}

/// 本地小时数 → 中文时段名（与 wttr.in 官方 4 时段对齐）
/// wttr.in 官方把一天分为：早上(09-11) / 中午(12-17) / 傍晚(18-22) / 夜间(23-08)
fn hour_to_period(hour: u32) -> &'static str {
    match hour {
        6..=11 => "上午",
        12..=17 => "下午",
        18..=20 => "傍晚",
        _ => "夜间",
    }
}

/// wttr.in hourly time 字段（如 "900"、"1200"）→ 小时数
fn hourly_time_to_hour(time: &str) -> u32 {
    time.parse::<u32>().unwrap_or(0) / 100
}

/// weatherCode -> emoji（按 wttr.in 编码表）
fn weather_code_to_emoji(code: &str) -> &'static str {
    match code {
        "113" => "☀️",
        "116" => "⛅",
        "119" | "122" => "☁️",
        "143" | "248" | "260" => "🌫️",
        "176" | "263" | "266" | "281" | "284" | "293" | "296" | "299" | "302" | "305" | "308"
        | "311" => "🌧️",
        "179" | "182" | "185" | "227" | "230" | "320" | "323" | "326" | "329" | "332" | "335"
        | "338" | "350" | "353" | "356" | "359" | "362" | "365" | "368" | "371" => "❄️",
        "200" | "386" | "389" | "392" | "395" => "⛈️",
        _ => "🌤️",
    }
}

// ---------------------------------------------------------------------
// serde 数据结构（wttr.in JSON 响应）
// 字段名需与 JSON key 完全一致，故保留非 snake_case 命名
// ---------------------------------------------------------------------

#[derive(Deserialize)]
#[allow(non_snake_case, dead_code)]
struct WttrResponse {
    current_condition: Vec<CurrentCondition>,
    #[serde(default)]
    weather: Vec<DayForecast>,
}

#[derive(Deserialize)]
#[allow(non_snake_case, dead_code)]
struct CurrentCondition {
    temp_C: String,
    weatherCode: String,
    weatherDesc: Vec<WeatherDesc>,
    humidity: String,
}

#[derive(Deserialize)]
#[allow(non_snake_case, dead_code)]
struct WeatherDesc {
    value: String,
}

#[derive(Deserialize)]
#[allow(non_snake_case, dead_code)]
struct DayForecast {
    date: String,
    mintempC: String,
    maxtempC: String,
    #[serde(default)]
    hourly: Vec<HourlyForecast>,
}

#[derive(Deserialize)]
#[allow(non_snake_case, dead_code)]
struct HourlyForecast {
    time: String, // "0", "300", "1200" 等
    tempC: String,
    weatherCode: String,
    weatherDesc: Vec<WeatherDesc>,
}
