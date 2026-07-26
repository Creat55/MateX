// =====================================================================
//  smzdm_plugin/src/lib.rs
//  ---------------------------------------------------------------------
//  v2 插件：什么值得买好价推送。
//
//  功能：
//    - 订阅 feed.smzdm.com RSS，拉取好价列表
//    - 2×2 网格，每页只显示 1 条好价（title 较长，拆成两行横跨显示）
//    - 多条好价按配置间隔翻页滚动
//    - 快捷键打开当前好价的购买链接
//    - 常驻显示：无数据时显示"加载中"或错误信息，不隐藏
//
//  v2 ABI 扩展：
//    - input_mask = INPUT_KEYBOARD，导出 plugin_keyboard_hook
//    - 可隐藏：v2 原生支持（fetch 返回 null），但本插件常驻不隐藏
//
//  布局说明（2×2 网格）：
//    cells 返回 2 段文本 → 每行横跨 2 列（split_v2_rects 的 len==rows && cols==2 分支）
//    第一行 = title 前半部分
//    第二行 = title 后半部分
//
//  线程模型：
//    1. FetchThread：后台异步拉取 RSS（10 分钟缓存）
//    2. Main Thread：插件导出函数（fetch/keyboard_hook）
// =====================================================================

mod rss;

use std::ffi::{CStr, CString, c_char};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;

use monitor_plugin_abi::v3::{DisplayMode, INPUT_KEYBOARD, KeyEvent, MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN};
use monitor_plugin_abi::{
    ABI_VERSION_V2, CONFIG_KIND_HOTKEY, CONFIG_KIND_NUMBER, CONFIG_KIND_TEXT, ConfigItem,
    GridRequest, HostApi, MetricValueV2, PluginInfoV2,
};

use rss::{DealItem, RssCache};

// =====================================================================
//  i18n 翻译回调（plugin_init 时保存，plugin_fetch 时使用）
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

// =====================================================================
//  配置项（运行时由 plugin_config_update 更新）
// =====================================================================

/// RSS 订阅地址
static FEED_URL: Mutex<String> = Mutex::new(String::new());

/// 每条好价显示时长（秒），多条好价时翻页
static SCROLL_INTERVAL: Mutex<u64> = Mutex::new(5);

/// 快捷键组合
static OPEN_LINK_KEY: Mutex<Option<KeyCombo>> = Mutex::new(None);

// =====================================================================
//  RSS 状态管理
//  =====================================================================
//  三种状态：
//    1. 空闲（未拉取过）→ 显示"加载中"
//    2. 拉取成功 → 显示好价
//    3. 拉取失败 → 显示错误信息
//  后台线程异步拉取，不阻塞 fetch。

/// RSS 拉取缓存（10 分钟内复用）
static RSS_CACHE: Mutex<Option<RssCache>> = Mutex::new(None);

/// 拉取错误信息（拉取失败时填充，成功后清空）
static FETCH_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// 后台线程是否正在拉取（避免重复请求）
static IS_FETCHING: AtomicBool = AtomicBool::new(false);

/// 后台拉取线程句柄
static FETCH_THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

// =====================================================================
//  fetch 返回数据缓存
// =====================================================================

/// fetch 返回字符串的所有权容器（CString 持有文本，cell_ptrs 持有指针数组）
/// fingerprint 匹配时直接返回旧指针，跳过 CString 重建
static CACHED_STRINGS: Mutex<Option<CachedStrings>> = Mutex::new(None);

struct CachedStrings {
    _strings: Vec<CString>,
    _cell_ptrs: Vec<*const c_char>,
    _value: MetricValueV2,
    fingerprint: [String; 2],
}
unsafe impl Send for CachedStrings {}
unsafe impl Sync for CachedStrings {}

/// 翻页时钟基准（首次 fetch 时初始化，永不重置）
/// 这样即使 fetch 频率不均匀，翻页位置也是连续的
static ROTATION_EPOCH: OnceLock<Instant> = OnceLock::new();

/// 当前页好价的 link（供快捷键打开）
static CURRENT_LINK: Mutex<String> = Mutex::new(String::new());

// =====================================================================
//  快捷键组合
// =====================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeyCombo {
    modifiers: u32,
    vk: u32,
}

// =====================================================================
//  配置项定义
// =====================================================================

static CONFIG_ITEMS: [ConfigItem; 3] = [
    ConfigItem {
        key: c"feed_url".as_ptr(),
        label: c"config.feed_url.label".as_ptr(),
        kind: CONFIG_KIND_TEXT,
        default_value: c"http://feed.smzdm.com".as_ptr(),
        options: std::ptr::null(),
        description: c"config.feed_url.description".as_ptr(),
    },
    ConfigItem {
        key: c"scroll_interval".as_ptr(),
        label: c"config.scroll_interval.label".as_ptr(),
        kind: CONFIG_KIND_NUMBER,
        default_value: c"5".as_ptr(),
        options: std::ptr::null(),
        description: c"config.scroll_interval.description".as_ptr(),
    },
    ConfigItem {
        key: c"open_link_key".as_ptr(),
        label: c"config.open_link_key.label".as_ptr(),
        kind: CONFIG_KIND_HOTKEY,
        default_value: c"Ctrl+Shift+S".as_ptr(),
        options: std::ptr::null(),
        description: c"config.open_link_key.description".as_ptr(),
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
        id: c"smzdm".as_ptr(),
        name: c"plugin.name".as_ptr(),
        version: c"0.2.0".as_ptr(),
        author: c"Creat.wu".as_ptr(),
        description: c"plugin.description".as_ptr(),
        config_count: CONFIG_ITEMS.len() as u32,
        configs: CONFIG_ITEMS.as_ptr(),
        grid: GridRequest::CELL_2X2,
        input_mask: INPUT_KEYBOARD,
        display_mode: DisplayMode::Overlay as u8,
    };
    &INFO
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_init(host: *const HostApi) -> i32 {
    if !host.is_null() {
        init_translate(unsafe { &*host });
    }
    let _ = PLUGIN_ID_CSTR.set(CString::new("smzdm").unwrap());
    *FEED_URL.lock().unwrap() = "http://feed.smzdm.com".to_string();
    *SCROLL_INTERVAL.lock().unwrap() = 5;
    apply_open_link_key("Ctrl+Shift+S");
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
        "feed_url" => {
            *FEED_URL.lock().unwrap() = value_str;
            // RSS 地址变了，清缓存强制重新拉取
            *RSS_CACHE.lock().unwrap() = None;
            *FETCH_ERROR.lock().unwrap() = None;
            true
        }
        "scroll_interval" => match value_str.parse::<u64>() {
            Ok(secs) if secs >= 1 => {
                *SCROLL_INTERVAL.lock().unwrap() = secs;
                true
            }
            _ => false,
        },
        "open_link_key" => {
            apply_open_link_key(&value_str);
            true
        }
        _ => false,
    }
}

/// v2 fetch：常驻显示，永远返回有效数据。
/// - 有好价 → 返回 2 段文本（title 拆两行，每行横跨 2 列）
/// - 加载中 → 返回 ["加载中...", ""]
/// - 拉取失败 → 返回 ["连接失败", ""]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_fetch(mask: u32) -> *const MetricValueV2 {
    if mask & 1 == 0 {
        return std::ptr::null();
    }

    // 判断是否需要刷新 RSS（缓存超过 10 分钟或从未拉取）
    let need_refresh = {
        let guard = RSS_CACHE.lock().unwrap();
        match guard.as_ref() {
            None => true,
            Some(c) => c.fetched_at.elapsed().as_secs() > 600,
        }
    };
    if need_refresh {
        try_fetch_async();
    }

    // 取当前显示的 2 段文本
    let texts = get_display_texts();
    let [ref line1, ref line2] = texts;

    // fingerprint：内容没变就直接返回旧指针
    {
        let cs = CACHED_STRINGS.lock().unwrap();
        if let Some(ref c) = *cs {
            if c.fingerprint[0] == *line1 && c.fingerprint[1] == *line2 {
                return &c._value as *const MetricValueV2;
            }
        }
    }

    // 重建 CString + cells 数组（NULL 结尾）
    let mut strings: Vec<CString> = Vec::with_capacity(2);
    let mut cell_ptrs: Vec<*const c_char> = Vec::with_capacity(3);

    let cstr1 = match CString::new(line1.as_str()) {
        Ok(c) => c,
        Err(_) => return std::ptr::null(),
    };
    cell_ptrs.push(cstr1.as_ptr());
    strings.push(cstr1);

    let cstr2 = match CString::new(line2.as_str()) {
        Ok(c) => c,
        Err(_) => return std::ptr::null(),
    };
    cell_ptrs.push(cstr2.as_ptr());
    strings.push(cstr2);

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
        fingerprint: [line1.clone(), line2.clone()],
    });

    &cs.as_ref().unwrap()._value as *const MetricValueV2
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

    // 匹配打开链接快捷键
    if let Ok(guard) = OPEN_LINK_KEY.lock() {
        if let Some(configured) = *guard {
            if combo == configured {
                open_current_link();
                return true;
            }
        }
    }

    false
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_shutdown() {
    *RSS_CACHE.lock().unwrap() = None;
    *FETCH_ERROR.lock().unwrap() = None;
    *CACHED_STRINGS.lock().unwrap() = None;
    *CURRENT_LINK.lock().unwrap() = String::new();
    IS_FETCHING.store(false, Ordering::Relaxed);
    // 等待后台线程退出，避免 DLL 卸载后野指针
    if let Some(handle) = FETCH_THREAD.lock().unwrap().take() {
        let _ = handle.join();
    }
}

// =====================================================================
//  内部实现
// =====================================================================

/// 获取当前要显示的 2 段文本。
///
/// 排版（2×2 网格，每行横跨 2 列）：
///   第一行 = 商品名（按空格断词，最多 15 汉字位）
///   第二行 = 价格（如 "8.8元"）
///
/// 优先级：
///   1. 有好价 → [商品名, 价格]
///   2. 有错误 → ["错误", 具体错误信息]
///   3. 正在加载 → ["加载中...", ""]
fn get_display_texts() -> [String; 2] {
    let guard = RSS_CACHE.lock().unwrap();
    if let Some(ref cache) = *guard {
        if !cache.items.is_empty() {
            let (item, link) = get_current_page(&cache.items);
            *CURRENT_LINK.lock().unwrap() = link;
            return [truncate_name(&item.title), item.price.clone()];
        }
    }
    drop(guard);

    // 无好价数据 — 显示具体错误信息以便排查
    let error = FETCH_ERROR.lock().unwrap();
    if let Some(ref msg) = *error {
        let truncated: String = msg.chars().take(30).collect();
        return [tr("status.error"), truncated];
    }
    drop(error);

    [tr("status.loading"), String::new()]
}

/// 贪心截断商品名到最多 15 个汉字位。
///
/// 1 个汉字位 = 1 个汉字的显示宽度 = 2 个 ASCII 位。
/// 所以 15 个汉字位 = 30 个 ASCII 宽度。
///
/// 贪心策略（按空格断词，不截断词中间）：
///   1. 逐词累加，加入下一个词不超过 30 位就加，超过就停
///   2. 保底：如果断词结果 < 10 汉字位（20 位），说明第一个词太短
///      （如 "正新 蛋挞金丝鸡排..." → 只取到 "正新"），此时放弃
///      断词，直接硬截断到 30 位，尽量显示更多内容
///   3. 没空格：直接硬截断到 30 位
///   4. 不加 "…"（保持简洁）
///
/// 示例：
///   "羽绒服 254元" → "羽绒服 254元"（11 位，不截断）
///   "大希地 安格斯牛肉串120g 多款任选 8.8元" → "大希地 安格斯牛肉串120g"（23 位，下一个词加不下）
///   "正新 蛋挞金丝鸡排组合挞皮30个+挞液1盒+鸡排500g" → "正新 蛋挞金丝鸡排组合挞皮30"（29 位，保底硬截断）
///   "超长无空格标题超长无空格标题超长无空格标题" → "超长无空格标题超长无空"（30 位，硬截断）
fn truncate_name(title: &str) -> String {
    const MAX_WIDTH: usize = 30; // 15 汉字位 × 2 位/汉字
    const MIN_WIDTH: usize = 20; // 10 汉字位保底（低于此值放弃断词，硬截断）

    // 先去掉前缀冒号（如 "今日必买：商品名" → "商品名"）
    let title = title.split(['：', ':']).last().unwrap_or(title).trim();

    let total_width: usize = title.chars().map(char_width).sum();
    if total_width <= MAX_WIDTH {
        return title.to_string();
    }

    // 逐词贪心累加
    let mut width = 0usize;
    let mut result = String::new();
    let mut has_word = false;

    for part in title.split_whitespace() {
        let part_width: usize = part.chars().map(char_width).sum();
        let need = if has_word { 1 + part_width } else { part_width }; // 词间空格占 1 位
        if width + need <= MAX_WIDTH {
            if has_word {
                result.push(' ');
                width += 1;
            }
            result.push_str(part);
            width += part_width;
            has_word = true;
        } else {
            break;
        }
    }

    // 断词结果 >= 10 汉字位（20 位）→ 返回断词结果
    if has_word && width >= MIN_WIDTH {
        return result;
    }

    // 断词结果太短（< 10 汉字位）或无空格 → 硬截断到 30 位，不加 "…"
    let mut width = 0;
    let mut out = String::new();
    for c in title.chars() {
        let w = char_width(c);
        if width + w > MAX_WIDTH {
            break;
        }
        out.push(c);
        width += w;
    }
    out
}

/// 单字符显示宽度：汉字/全角=2，ASCII=1
fn char_width(c: char) -> usize {
    if c.is_ascii() { 1 } else { 2 }
}

/// 获取当前页的好价（每页 1 条）。
/// 返回 (当前好价, 当前好价的 link)。
fn get_current_page(items: &[DealItem]) -> (DealItem, String) {
    let scroll_interval = *SCROLL_INTERVAL.lock().unwrap();
    let page_count = items.len();
    let epoch = ROTATION_EPOCH.get_or_init(Instant::now);
    let idx = if page_count == 1 {
        0
    } else {
        (epoch.elapsed().as_millis() / (scroll_interval * 1000) as u128) as usize % page_count
    };

    let item = items[idx].clone();
    let link = item.link.clone();
    (item, link)
}

/// 异步拉取 RSS：后台线程执行，不阻塞 fetch。
/// 若上一个线程仍在跑则跳过（避免重复请求）。
fn try_fetch_async() {
    if IS_FETCHING.swap(true, Ordering::AcqRel) {
        return; // 已有线程在跑
    }

    // 回收上一个已完成的线程
    {
        let mut slot = FETCH_THREAD.lock().unwrap();
        if let Some(h) = slot.as_ref() {
            if h.is_finished() {
                if let Some(h) = slot.take() {
                    let _ = h.join();
                }
            } else {
                IS_FETCHING.store(false, Ordering::Release);
                return; // 还在跑
            }
        }
    }

    let url = FEED_URL.lock().unwrap().clone();
    if url.is_empty() {
        IS_FETCHING.store(false, Ordering::Release);
        return;
    }

    let handle = std::thread::spawn(move || {
        let result = rss::fetch_rss(&url);
        match result {
            Ok(cache) => {
                *RSS_CACHE.lock().unwrap() = Some(cache);
                *FETCH_ERROR.lock().unwrap() = None;
            }
            Err(msg) => {
                *FETCH_ERROR.lock().unwrap() = Some(msg);
            }
        }
        IS_FETCHING.store(false, Ordering::Release);
    });
    *FETCH_THREAD.lock().unwrap() = Some(handle);
}

/// 打开当前好价的链接
fn open_current_link() {
    let url = CURRENT_LINK.lock().unwrap().clone();
    if url.is_empty() {
        return;
    }
    if let Err(e) = open_url(&url) {
        eprintln!("[smzdm] 打开链接失败: {e}");
    }
}

/// 用 Windows ShellExecute 打开 URL
fn open_url(url: &str) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let url_wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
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
        Err(format!("ShellExecuteW 返回错误码: {}", result.0 as usize))
    } else {
        Ok(())
    }
}

/// 解析快捷键字符串（如 "Ctrl+Shift+S"）为 KeyCombo
fn parse_key_combo(s: &str) -> Option<KeyCombo> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }

    let mut modifiers = 0u32;
    let mut vk = 0u32;

    for part in s.split('+').map(|p| p.trim()) {
        let lower = part.to_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => modifiers |= MOD_CTRL,
            "shift" => modifiers |= MOD_SHIFT,
            "alt" => modifiers |= MOD_ALT,
            "win" | "super" | "meta" => modifiers |= MOD_WIN,
            _ => {
                if part.len() == 1 {
                    let c = part.chars().next().unwrap();
                    vk = c.to_ascii_uppercase() as u32;
                } else if let Some(num) = part.strip_prefix(['f', 'F']) {
                    if let Ok(n) = num.parse::<u32>() {
                        vk = 0x6F + n; // VK_F1 = 0x70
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

/// 应用快捷键配置
fn apply_open_link_key(s: &str) {
    if let Some(combo) = parse_key_combo(s) {
        *OPEN_LINK_KEY.lock().unwrap() = Some(combo);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_short() {
        // 短标题不截断
        assert_eq!(truncate_name("羽绒服 254元"), "羽绒服 254元");
    }

    #[test]
    fn test_truncate_greedy() {
        // 贪心逐词累加：能塞下 "大希地 安格斯牛肉串120g"（23 位），下一个词 "多款任选" 加不下
        let result = truncate_name("大希地 安格斯牛肉串120g 多款任选 8.8元");
        assert_eq!(result, "大希地 安格斯牛肉串120g");
        assert!(!result.ends_with('…'));
        let w: usize = result.chars().map(char_width).sum();
        assert!(w <= 30);
    }

    #[test]
    fn test_truncate_at_space() {
        // 在空格处断开，不加 "…"
        let result = truncate_name("羽绒服 254元需用券需买五件包邮顺丰快递发货地浙江杭州");
        let w: usize = result.chars().map(char_width).sum();
        assert!(w <= 30);
        assert!(!result.ends_with('…'));
    }

    #[test]
    fn test_truncate_prefix_stripped() {
        // "今日必买："前缀被去掉，且总宽度 < 30，完整显示
        let result = truncate_name("今日必买：春光 椰香酥卷 105g 3.3元");
        assert!(!result.contains("今日必买"));
        assert!(result.contains("春光"));
        assert!(!result.ends_with('…'));
    }

    #[test]
    fn test_truncate_no_space() {
        // 无空格时硬截断到 30 位，不加 "…"
        let result = truncate_name("今日必买春光椰香酥卷105g3.3元需买3件需用券包邮顺丰发货");
        let w: usize = result.chars().map(char_width).sum();
        assert!(w <= 30);
        assert!(!result.ends_with('…'));
    }

    #[test]
    fn test_truncate_short_first_word_fallback() {
        // 第一个词很短（"正新" = 4 位 < 20 位），保底硬截断到接近 30 位
        let result = truncate_name("正新 蛋挞金丝鸡排组合挞皮30个+挞液1盒+鸡排500g");
        // 不应该只返回 "正新"
        assert!(result.len() > "正新".len());
        // 应该硬截断到接近 30 位
        let w: usize = result.chars().map(char_width).sum();
        assert!(w > 20); // 远超 10 汉字位
        assert!(w <= 30); // 不超过 15 汉字位
        // 应该包含 "蛋挞" 等后续内容
        assert!(result.contains("蛋挞"));
        assert!(!result.ends_with('…'));
    }

    #[test]
    fn test_char_width() {
        assert_eq!(char_width('a'), 1);
        assert_eq!(char_width('1'), 1);
        assert_eq!(char_width('羽'), 2);
        assert_eq!(char_width('。'), 2);
    }
}
