// =====================================================================
//  source_open_meteo.rs — Open-Meteo 数据源
// ---------------------------------------------------------------------
//  免费、无需 API Key 的全球天气 API。
//
//  流程（两次 HTTP 请求）：
//    1. 地理编码：城市名 → (纬度, 经度)
//       GET https://geocoding-api.open-meteo.com/v1/search?name={city}&count=1&language=zh
//    2. 天气预报：经纬度 → 当前温度 + 48 小时逐时预报
//       GET https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}
//           &current=temperature_2m,weather_code
//           &hourly=temperature_2m,weather_code&timezone=auto&forecast_days=2
//
//  Open-Meteo 使用 WMO 天气码（World Meteorological Organization 标准），
//  本模块负责将 WMO 码转换为通用 WeatherCondition 枚举。
//
//  时区处理：API 设 timezone=auto，返回的时间字符串为查询位置的本地时间。
//  从 current.time 解析位置当前的日期和小时，用于拆分 today/tomorrow，
//  避免机器时区与查询位置时区不一致导致的日期错位。
//
//  HTTP 传输由 lib.rs 的 http_get 共享函数完成，本模块只负责 URL 构造与解析。
// =====================================================================

use chrono::{NaiveDate, Timelike};
use serde::Deserialize;

use crate::{HourlyPoint, WeatherCondition, WeatherData, http_get};

/// 拉取 Open-Meteo 天气数据。
///
/// 返回 `Result<WeatherData, String>`，失败时携带可读的错误信息
/// （如"城市未找到"、"网络请求失败"），供 UI 层展示。
pub fn fetch(city: &str) -> Result<WeatherData, String> {
    let (lat, lon) = geocode(city)?;
    let body = weather_fetch(lat, lon).ok_or("天气数据请求失败")?;
    let resp: OpenMeteoResponse =
        serde_json::from_slice(&body).map_err(|e| format!("解析失败: {e}"))?;
    Ok(convert(resp))
}

/// 调用 Open-Meteo 地理编码 API，城市名 → (纬度, 经度)
///
/// language=zh 支持中文城市名搜索（如"北京"）。
/// count=1 只取第一个匹配结果，减少传输量。
///
/// 空结果时 API 返回的 JSON 不含 results 字段（而非 results: []），
/// `#[serde(default)]` 保证此时 results 为空 Vec。
fn geocode(city: &str) -> Result<(f64, f64), String> {
    let encoded = urlencoding::encode(city);
    let path = format!(
        "/v1/search?name={}&count=1&language=zh&format=json",
        encoded
    );
    let body = http_get("geocoding-api.open-meteo.com", &path).ok_or("地理编码请求失败")?;
    let resp: GeocodingResponse =
        serde_json::from_slice(&body).map_err(|e| format!("地理编码解析失败: {e}"))?;
    resp.results
        .into_iter()
        .next()
        .map(|r| (r.latitude, r.longitude))
        .ok_or_else(|| format!("未找到城市: {city}"))
}

/// 调用 Open-Meteo 天气预报 API
///
/// forecast_days=2 获取今天 + 明天的逐时数据（共 48 小时）。
/// timezone=auto 让 API 返回当地时区的时间，无需客户端换算。
fn weather_fetch(lat: f64, lon: f64) -> Option<Vec<u8>> {
    let path = format!(
        "/v1/forecast?latitude={:.4}&longitude={:.4}\
         &current=temperature_2m,weather_code\
         &hourly=temperature_2m,weather_code\
         &timezone=auto&forecast_days=2",
        lat, lon
    );
    http_get("api.open-meteo.com", &path)
}

/// OpenMeteoResponse → 通用 WeatherData
///
/// 从 current.time 解析查询位置的当前日期和小时（API 返回的是位置本地时间），
/// 用该日期拆分 48 小时逐时数组为 today_hourly / tomorrow_hourly，
/// 用该小时作为 current_hour 供 build_pages 计算时段。
fn convert(resp: OpenMeteoResponse) -> WeatherData {
    let current_temp_c = format!("{:.0}", resp.current.temperature_2m);
    let current_condition = wmo_to_condition(resp.current.weather_code);

    // 从 current.time 解析位置当前的日期和小时
    // 格式："2026-07-22T10:45"（位置本地时间，timezone=auto 保证）
    let (today_date, current_hour) = parse_iso_datetime(&resp.current.time)
        .unwrap_or_else(|| {
            // 解析失败时回退到机器本地时间（不应发生，但防御性处理）
            let now = chrono::Local::now();
            (now.date_naive(), now.hour())
        });

    let tomorrow_date = today_date.succ_opt().unwrap_or(today_date);

    let hourly = &resp.hourly;
    let mut today_hourly = Vec::new();
    let mut tomorrow_hourly = Vec::new();

    for (i, time_str) in hourly.time.iter().enumerate() {
        let (date, hour) = match parse_iso_time(time_str) {
            Some(v) => v,
            None => continue,
        };
        let temp_c = hourly
            .temperature_2m
            .get(i)
            .map(|t| format!("{:.0}", t))
            .unwrap_or_default();
        let condition = hourly
            .weather_code
            .get(i)
            .map(|&c| wmo_to_condition(c))
            .unwrap_or(WeatherCondition::Unknown);

        if date == today_date {
            today_hourly.push(HourlyPoint { hour, temp_c, condition });
        } else if date == tomorrow_date {
            tomorrow_hourly.push(HourlyPoint { hour, temp_c, condition });
        }
    }

    WeatherData {
        current_temp_c,
        current_condition,
        current_hour,
        today_hourly,
        tomorrow_hourly,
    }
}

/// 解析 ISO 8601 日期时间字符串 "2026-07-22T10:45" → (NaiveDate, hour)
///
/// 用于解析 current.time 字段（精确到分钟），获取位置当前的日期和小时。
fn parse_iso_datetime(s: &str) -> Option<(NaiveDate, u32)> {
    let (date_part, time_part) = s.split_once('T')?;
    let date = NaiveDate::parse_from_str(date_part, "%Y-%m-%d").ok()?;
    let hour = time_part.get(..2)?.parse::<u32>().ok()?;
    Some((date, hour))
}

/// 解析 ISO 8601 本地时间字符串 "2026-07-22T14:00" → (NaiveDate, hour)
///
/// 用于解析 hourly.time 字段（精确到小时）。
fn parse_iso_time(s: &str) -> Option<(NaiveDate, u32)> {
    parse_iso_datetime(s)
}

/// WMO 天气码 → WeatherCondition
///
/// WMO（World Meteorological Organization）天气码是国际标准编码，
/// 被 Open-Meteo、OpenWeatherMap 等多个 API 采用。
/// 完整码表参见 https://open-meteo.com/en/docs#weather_code
fn wmo_to_condition(code: i32) -> WeatherCondition {
    match code {
        0 => WeatherCondition::Clear,
        1 => WeatherCondition::PartlyCloudy,
        2 => WeatherCondition::Cloudy,
        3 => WeatherCondition::Overcast,

        // 雾
        45 => WeatherCondition::Fog,
        48 => WeatherCondition::FreezingFog,

        // 毛毛雨
        51 | 53 | 55 => WeatherCondition::LightRain,
        56 | 57 => WeatherCondition::FreezingRain, // 冻毛毛雨

        // 雨
        61 => WeatherCondition::LightRain,
        63 => WeatherCondition::Rain,
        65 => WeatherCondition::HeavyRain,
        66 | 67 => WeatherCondition::FreezingRain, // 冻雨

        // 雪
        71 | 77 => WeatherCondition::LightSnow,
        73 => WeatherCondition::Snow,
        75 => WeatherCondition::HeavySnow,

        // 阵雨 / 阵雪
        80 => WeatherCondition::LightRain,
        81 => WeatherCondition::Rain,
        82 => WeatherCondition::HeavyRain,
        85 => WeatherCondition::LightSnow,
        86 => WeatherCondition::HeavySnow,

        // 雷暴
        95 => WeatherCondition::Thunder,
        96 | 99 => WeatherCondition::Thunderstorm, // 雷暴伴冰雹

        _ => WeatherCondition::Unknown,
    }
}

// =====================================================================
//  serde 数据结构（Open-Meteo JSON 响应）
// =====================================================================

#[derive(Deserialize)]
struct GeocodingResponse {
    #[serde(default)]
    results: Vec<GeoResult>,
}

#[derive(Deserialize)]
struct GeoResult {
    latitude: f64,
    longitude: f64,
}

#[derive(Deserialize)]
struct OpenMeteoResponse {
    current: CurrentWeather,
    hourly: HourlyWeather,
}

#[derive(Deserialize)]
struct CurrentWeather {
    /// ISO 8601 本地时间，如 "2026-07-22T10:45"（timezone=auto 时为位置本地时间）
    time: String,
    temperature_2m: f64,
    weather_code: i32,
}

#[derive(Deserialize)]
struct HourlyWeather {
    time: Vec<String>,
    temperature_2m: Vec<f64>,
    weather_code: Vec<i32>,
}
