// =====================================================================
//  src-tauri/src/i18n.rs
//  ---------------------------------------------------------------------
//  全局多语言管理器（I18nManager）+ t! 宏。
//
//  设计要点：
//  1. 单例模式（OnceLock），整个进程共享一份翻译数据
//  2. RwLock 保护，读多写少（翻译查询是高频操作，只在启动/切换语言时写）
//  3. 降级链：当前语言 → 系统语言 → en-us → key 本身
//  4. 插件维度隔离：每个插件（含 "main"）有独立的翻译表
//  5. JSON 扁平化：加载时把嵌套 JSON {"a":{"b":"v"}} → {"a.b":"v"}
//  6. 大小写不敏感：locale 统一转小写存储和查找
//
//  t! 宏用法：
//    t!("common.save")              → main 插件，无参数
//    t!("toast.saved", 5)           → main 插件，带 format 参数
//    t!(weather_plugin, "misc.weekday_0")  → 指定插件，无参数
//    t!(weather_plugin, "misc.period", x)  → 指定插件，带参数
// =====================================================================

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use serde_json::Value;

/// 回退语言（最终兜底）
const FALLBACK_LOCALE: &str = "en-us";

/// I18n 全局单例管理器
pub struct I18nManager {
    /// plugin_name → locale(小写) → (扁平 key → 翻译值)
    bundles: RwLock<HashMap<String, HashMap<String, HashMap<String, String>>>>,
    /// 当前语言（小写，如 "zh-cn"）
    current_locale: RwLock<String>,
    /// 系统语言（小写，首次启动时检测）
    system_locale: String,
}

impl I18nManager {
    /// 获取全局单例
    pub fn instance() -> &'static I18nManager {
        static INSTANCE: OnceLock<I18nManager> = OnceLock::new();
        INSTANCE.get_or_init(|| I18nManager {
            bundles: RwLock::new(HashMap::new()),
            current_locale: RwLock::new(String::new()),
            system_locale: detect_system_locale(),
        })
    }

    /// 设置当前语言（标准化并小写存储）
    pub fn set_locale(&self, locale: &str) {
        *self.current_locale.write().unwrap() = normalize_locale(locale);
    }

    /// 获取当前语言
    pub fn current_locale() -> String {
        Self::instance().current_locale.read().unwrap().clone()
    }

    /// 获取系统语言
    pub fn system_locale() -> &'static str {
        &Self::instance().system_locale
    }

    /// 遍历所有已加载插件，收集出现过的所有 locale（去重 + 排序）。
    ///
    /// 用于前端语言选择器：只显示 lang/ 目录里实际存在的语言。
    /// 即使某插件只有部分 locale，也会被列出（其他插件可能补齐）。
    pub fn available_locales() -> Vec<String> {
        let mgr = Self::instance();
        let bundles = mgr.bundles.read().unwrap();
        let mut set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for plugin_bundle in bundles.values() {
            for locale in plugin_bundle.keys() {
                set.insert(locale.clone());
            }
        }
        set.into_iter().collect()
    }

    /// 从指定目录加载所有语言文件。
    ///
    /// 目录结构：
    ///   {lang_dir}/
    ///     main/
    ///       zh-cn.json
    ///       en-us.json
    ///     weather_plugin/
    ///       zh-cn.json
    ///     ...
    ///
    /// 每个子目录名 = 插件名，每个 .json 文件名（不含扩展名）= locale。
    /// JSON 嵌套结构会被扁平化为点分 key。
    pub fn load_all(&self, lang_dir: &Path) {
        let mut bundles = self.bundles.write().unwrap();
        bundles.clear();

        let Ok(entries) = std::fs::read_dir(lang_dir) else {
            eprintln!("[i18n] 语言目录不存在: {}", lang_dir.display());
            return;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let plugin_name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };

            let Ok(lang_files) = std::fs::read_dir(&path) else {
                continue;
            };
            for lang_file in lang_files.flatten() {
                let lang_path = lang_file.path();
                let Some(stem) = lang_path.file_stem().and_then(|n| n.to_str()) else {
                    continue;
                };
                if lang_path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let locale = stem.to_lowercase();

                let Ok(content) = std::fs::read_to_string(&lang_path) else {
                    continue;
                };
                let Ok(json) = serde_json::from_str::<Value>(&content) else {
                    eprintln!("[i18n] JSON 解析失败: {}", lang_path.display());
                    continue;
                };

                let mut flat = HashMap::new();
                flatten_json(&json, "", &mut flat);

                bundles
                    .entry(plugin_name.clone())
                    .or_default()
                    .insert(locale, flat);
            }
        }
    }

    /// 翻译查询（核心方法，被 t! 宏调用）。
    ///
    /// 降级链：current_locale → system_locale → "en-us" → 返回 key 本身
    pub fn translate(plugin: &str, key: &str) -> String {
        let mgr = Self::instance();
        let bundles = mgr.bundles.read().unwrap();
        let current = mgr.current_locale.read().unwrap();

        for locale in [current.as_str(), mgr.system_locale.as_str(), FALLBACK_LOCALE] {
            if let Some(plugin_bundle) = bundles.get(plugin) {
                if let Some(locale_bundle) = plugin_bundle.get(locale) {
                    if let Some(value) = locale_bundle.get(key) {
                        return value.clone();
                    }
                }
            }
        }

        // 所有降级都失败：返回 key 本身
        key.to_string()
    }

    /// 获取指定 locale 下所有插件的翻译（供前端 vue-i18n 加载）。
    ///
    /// 返回：plugin_name → (key → value)
    /// 同样应用降级链，确保前端拿到的每个 key 都有值（最差也是 key 本身）。
    pub fn get_translations(locale: &str) -> HashMap<String, HashMap<String, String>> {
        let mgr = Self::instance();
        let bundles = mgr.bundles.read().unwrap();
        let target = normalize_locale(locale);
        let fallback_chain = [target.as_str(), mgr.system_locale.as_str(), FALLBACK_LOCALE];

        let mut result = HashMap::new();
        for (plugin_name, plugin_bundle) in bundles.iter() {
            // 收集该插件所有 locale 出现过的 key（确保不遗漏）
            let all_keys: std::collections::HashSet<&String> =
                plugin_bundle.values().flat_map(|m| m.keys()).collect();

            let mut translations = HashMap::new();
            for key in all_keys {
                let value = fallback_chain
                    .iter()
                    .find_map(|loc| plugin_bundle.get(*loc).and_then(|m| m.get(key)))
                    .cloned()
                    .unwrap_or_else(|| key.clone());
                translations.insert(key.clone(), value);
            }
            result.insert(plugin_name.clone(), translations);
        }
        result
    }
}

// ---------------------------------------------------------------------
// t! 宏
// ---------------------------------------------------------------------

/// 多语言翻译宏，模仿 vue-i18n 的 t() 写法。
///
/// # 用法
///   t!("common.save")                    → main 插件，无参数
///   t!("toast.saved", 5)                 → main 插件，带参数（替换 {0}）
///   t!(weather_plugin, "misc.weekday_0") → 指定插件，无参数
///   t!(weather_plugin, "key", arg)       → 指定插件，带参数
///
/// # 宏模式区分
///   - 第一个参数是字符串字面量 → main 插件
///   - 第一个参数是标识符 → 指定插件（通过 stringify! 转为字符串）
///   - 后续参数 → 运行时替换翻译模板中的 {0}, {1}, ... 占位符
///
/// # 占位符语法
///   翻译 JSON 中使用 {0}, {1} 风格的占位符（与 vue-i18n list 语法一致）：
///   "load_failed": "加载失败：{0}"
///   "partial": "保存 {0} 项，失败 {1} 项"
#[macro_export]
macro_rules! t {
    // t!(plugin, "key", args...) — 指定插件 + 带参数
    ($plugin:ident, $key:literal, $($arg:expr),+ $(,)?) => {
        $crate::i18n::translate_formatted(stringify!($plugin), $key, &[$($arg.to_string()),+])
    };
    // t!(plugin, "key") — 指定插件，无参数
    ($plugin:ident, $key:literal) => {
        $crate::i18n::I18nManager::translate(stringify!($plugin), $key)
    };
    // t!("key", args...) — main 插件 + 带参数
    ($key:literal, $($arg:expr),+ $(,)?) => {
        $crate::i18n::translate_formatted("main", $key, &[$($arg.to_string()),+])
    };
    // t!("key") — main 插件，无参数
    ($key:literal) => {
        $crate::i18n::I18nManager::translate("main", $key)
    };
}

/// 运行时格式化翻译模板：将 {0}, {1}, ... 替换为实际参数。
///
/// 不使用 format!（format! 要求第一个参数是字符串字面量，无法用于运行时模板）。
pub fn translate_formatted(plugin: &str, key: &str, args: &[String]) -> String {
    let template = I18nManager::translate(plugin, key);
    let mut result = template;
    for (i, arg) in args.iter().enumerate() {
        result = result.replace(&format!("{{{}}}", i), arg);
    }
    result
}

/// 翻译可能带管道分隔参数的 key。
///
/// 格式：`"key|arg0|arg1|..."`，无管道时等价于 `translate()`。
/// 供插件 v1 fetch 标签/单位和 v2/v3 translate 回调使用，
/// 让多 GPU 等需要运行时参数的场景也能走 i18n 降级链。
pub fn translate_with_pipe(plugin: &str, key_with_args: &str) -> String {
    if let Some(pipe_pos) = key_with_args.find('|') {
        let (key, args_str) = key_with_args.split_at(pipe_pos);
        let args: Vec<String> = args_str[1..].split('|').map(|s| s.to_string()).collect();
        translate_formatted(plugin, key, &args)
    } else {
        I18nManager::translate(plugin, key_with_args)
    }
}

// ---------------------------------------------------------------------
// 内部工具函数
// ---------------------------------------------------------------------

/// 递归扁平化 JSON 嵌套对象为点分 key。
///
/// {"a": {"b": "v"}} → {"a.b": "v"}
/// {"a": [{"b": "v"}]} → 跳过数组（语言文件不应有数组）
/// {"a": 123} → 跳过非字符串值
fn flatten_json(value: &Value, prefix: &str, out: &mut HashMap<String, String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let new_prefix = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{}.{}", prefix, k)
                };
                flatten_json(v, &new_prefix, out);
            }
        }
        Value::String(s) => {
            out.insert(prefix.to_string(), s.clone());
        }
        // 非字符串值（数字、布尔等）转字符串存储
        Value::Number(n) => {
            out.insert(prefix.to_string(), n.to_string());
        }
        Value::Bool(b) => {
            out.insert(prefix.to_string(), b.to_string());
        }
        // 数组和 null 跳过
        _ => {}
    }
}

/// 将操作系统或配置返回的各平台语言代码（如 Windows 的 zh-Hans-CN、zh-Hans、zh_CN）标准化为
/// 本软件所使用的规范 locale 键名（如 zh-cn, zh-tw, en-us 等）。
pub fn normalize_locale(raw: &str) -> String {
    let lower = raw.to_lowercase().replace('_', "-");
    let trimmed = lower.trim();
    if trimmed.is_empty() {
        return "zh-cn".to_string();
    }
    // 1. 中文常见变体
    if trimmed.starts_with("zh-hans")
        || trimmed == "zh-cn"
        || trimmed == "zh-sg"
        || trimmed == "zh"
    {
        return "zh-cn".to_string();
    }
    if trimmed.starts_with("zh-hant")
        || trimmed == "zh-tw"
        || trimmed == "zh-hk"
        || trimmed == "zh-mo"
    {
        return "zh-tw".to_string();
    }
    // 2. 常见西方及其他语系
    if trimmed.starts_with("en") {
        return "en-us".to_string();
    }
    if trimmed.starts_with("ja") {
        return "ja-jp".to_string();
    }
    if trimmed.starts_with("ko") {
        return "ko-kr".to_string();
    }
    if trimmed.starts_with("es") {
        return "es-es".to_string();
    }
    if trimmed.starts_with("fr") {
        return "fr-fr".to_string();
    }
    if trimmed.starts_with("de") {
        return "de-de".to_string();
    }
    if trimmed.starts_with("ru") {
        return "ru-ru".to_string();
    }
    if trimmed.starts_with("pt") {
        return "pt-br".to_string();
    }

    // 3. 通用 lang-region 形式（保留首尾段，如 it-it）
    let parts: Vec<&str> = trimmed.split('-').collect();
    if parts.len() >= 2 {
        format!("{}-{}", parts[0], parts[parts.len() - 1])
    } else {
        trimmed.to_string()
    }
}

/// 检测系统语言。
///
/// 返回小写且标准化后的 locale 名称，如 "zh-cn"、"en-us"。
/// 检测失败时回退到 "zh-cn"。
fn detect_system_locale() -> String {
    let raw = sys_locale::get_locale().unwrap_or_else(|| "zh-cn".to_string());
    normalize_locale(&raw)
}

/// 查找 lang 目录路径。
///
/// 适配开机自启动时 CWD 为 C:\Windows\system32 以及便携运行、安装包多种场景：
/// 1. resource_dir/lang/ 或 resource_dir/resources/lang/
/// 2. exe_dir/lang/ 或 exe_dir/resources/lang/
/// 3. 可执行文件向上回溯（target/debug/ 或 release/）到项目根目录
/// 4. 当前工作目录备选
pub fn find_lang_dir(app: &tauri::AppHandle) -> Option<PathBuf> {
    use tauri::Manager;

    // 1. Tauri resource 目录及其 resources/ 子目录
    if let Ok(resource_dir) = app.path().resource_dir() {
        let candidates = [
            resource_dir.join("lang"),
            resource_dir.join("resources").join("lang"),
        ];
        for dir in candidates {
            if dir.is_dir() {
                return Some(dir);
            }
        }
    }

    // 2. 可执行文件同级、resources 子目录及向上回溯
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let candidates = [
                exe_dir.join("lang"),
                exe_dir.join("resources").join("lang"),
            ];
            for dir in candidates {
                if dir.is_dir() {
                    return Some(dir);
                }
            }

            // exe 在 target/debug/ 或 target/release/ 下，向上回溯至项目根
            let mut current = exe_dir;
            for _ in 0..5 {
                let lang_dir = current.join("lang");
                if lang_dir.is_dir() {
                    return Some(lang_dir);
                }
                let res_lang = current.join("resources").join("lang");
                if res_lang.is_dir() {
                    return Some(res_lang);
                }
                match current.parent() {
                    Some(p) => current = p,
                    None => break,
                }
            }
        }
    }

    // 3. 当前工作目录备用
    let lang_dir = PathBuf::from("lang");
    if lang_dir.is_dir() {
        return Some(lang_dir);
    }

    None
}
