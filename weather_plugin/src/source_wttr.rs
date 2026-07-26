// =====================================================================
//  source_wttr.rs — wttr.in 数据源
// ---------------------------------------------------------------------
//  请求 https://wttr.in/{city}?format=j1&lang=zh，解析 JSON 响应，
//  将 wttr.in 专有 weatherCode 转换为通用 WeatherCondition 枚举。
//
//  城市名通过 urlencoding::encode 做 URL 编码，支持中文（如"北京"）。
//  HTTP 传输由 lib.rs 的 http_get 共享函数完成，本模块只负责 URL 构造与解析。
// =====================================================================

use chrono::Timelike;
use serde::Deserialize;

use crate::{HourlyPoint, WeatherCondition, WeatherData, http_get};

/// 拉取 wttr.in 天气数据。
///
/// 返回 `Result<WeatherData, String>`，失败时携带可读的错误信息
/// （如"网络请求失败"、"JSON 解析失败"），供 UI 层展示。
pub fn fetch(city: &str) -> Result<WeatherData, String> {
    let encoded = urlencoding::encode(city);
    let path = format!("/{}?format=j1&lang=zh", encoded);
    let body = http_get("wttr.in", &path).ok_or("网络请求失败")?;
    let resp: WttrResponse =
        serde_json::from_slice(&body).map_err(|e| format!("解析失败: {e}"))?;
    Ok(convert(resp))
}

/// WttrResponse → 通用 WeatherData
fn convert(resp: WttrResponse) -> WeatherData {
    let cur = resp.current_condition.first();

    let current_temp_c = cur
        .map(|c| c.temp_C.clone())
        .unwrap_or_default();
    let current_condition = cur
        .map(|c| code_to_condition(&c.weatherCode))
        .unwrap_or(WeatherCondition::Unknown);

    // wttr.in 的 hourly time 是本地时间（查询位置的时区），但只返回 "0"/"300"/"1200"
    // 格式的小时数，不含日期。无法从中推断位置当前日期，故用机器本地小时作为 current_hour。
    // 对于同时区查询（用户在中国查中国城市）这是正确的；跨时区查询时时段可能有偏差。
    let current_hour = chrono::Local::now().hour();

    let today_hourly = resp
        .weather
        .first()
        .map(|d| {
            d.hourly
                .iter()
                .map(|h| HourlyPoint {
                    hour: hourly_time_to_hour(&h.time),
                    temp_c: h.tempC.clone(),
                    condition: code_to_condition(&h.weatherCode),
                })
                .collect()
        })
        .unwrap_or_default();

    let tomorrow_hourly = resp
        .weather
        .get(1)
        .map(|d| {
            d.hourly
                .iter()
                .map(|h| HourlyPoint {
                    hour: hourly_time_to_hour(&h.time),
                    temp_c: h.tempC.clone(),
                    condition: code_to_condition(&h.weatherCode),
                })
                .collect()
        })
        .unwrap_or_default();

    WeatherData {
        current_temp_c,
        current_condition,
        current_hour,
        today_hourly,
        tomorrow_hourly,
    }
}

/// wttr.in weatherCode → WeatherCondition
///
/// wttr.in 使用自有的天气编码体系（三位数字字符串），详见 wttr.in/help。
/// 这里按天气现象分类映射，细粒度的强度差异（轻/中/重）合并为统一枚举。
fn code_to_condition(code: &str) -> WeatherCondition {
    match code {
        // 晴朗与多云
        "113" => WeatherCondition::Clear,
        "116" => WeatherCondition::PartlyCloudy,
        "119" | "122" => WeatherCondition::Overcast,

        // 雾与冻雾
        "143" | "248" => WeatherCondition::Fog,
        "260" => WeatherCondition::FreezingFog,

        // 降雨（含毛毛雨、冻雨）
        "176" | "353" | "263" | "266" | "293" | "296" => WeatherCondition::LightRain,
        "299" | "302" | "305" | "308" | "356" | "359" => WeatherCondition::Rain,
        "185" | "281" | "284" | "311" | "314" => WeatherCondition::FreezingRain,

        // 降雪
        "179" | "323" | "326" | "368" => WeatherCondition::LightSnow,
        "329" | "332" | "371" => WeatherCondition::Snow,
        "335" | "338" => WeatherCondition::HeavySnow,
        "227" | "230" => WeatherCondition::Blizzard,

        // 雨夹雪与冰雹
        "182" | "317" | "320" | "362" | "365" => WeatherCondition::Sleet,
        "350" | "374" | "377" => WeatherCondition::Hail,

        // 雷暴
        "200" => WeatherCondition::Thunder,
        "386" | "389" | "392" | "395" => WeatherCondition::Thunderstorm,

        _ => WeatherCondition::Unknown,
    }
}

/// wttr.in hourly time 字段（如 "900"、"1200"）→ 小时数
fn hourly_time_to_hour(time: &str) -> u32 {
    time.parse::<u32>().unwrap_or(0) / 100
}

// =====================================================================
//  serde 数据结构（wttr.in JSON 响应）
//  字段名需与 JSON key 完全一致，故保留非 snake_case 命名。
//  仅保留渲染需要的字段，其余靠 serde 默认忽略。
// =====================================================================

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct WttrResponse {
    current_condition: Vec<CurrentCondition>,
    #[serde(default)]
    weather: Vec<DayForecast>,
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct CurrentCondition {
    temp_C: String,
    weatherCode: String,
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct DayForecast {
    #[serde(default)]
    hourly: Vec<HourlyForecast>,
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct HourlyForecast {
    time: String,
    tempC: String,
    weatherCode: String,
}
