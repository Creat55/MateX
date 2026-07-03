// =====================================================================
//  plugin.rs
//  ---------------------------------------------------------------------
//  动态加载 monitor 插件 DLL（C ABI）的加载器。
//
//  设计目标：
//   1) 插件 = 独立 DLL，通过 libloading 动态加载
//   2) 自动扫描 exe 目录下所有 .dll，识别并加载符合 C ABI 的插件
//   3) 插件不存在时优雅降级，不崩溃
//   4) Drop 时自动调用 plugin_shutdown
//  5) 同时支持 v1（label+value+unit）和 v2（cell_text + 配置项）插件，
//     按 plugin_abi_version() 返回值分派
//
//  插件 C ABI 接口（定义在 monitor_plugin_abi）：
//   plugin_abi_version() -> u32        (1=v1, 2=v2)
//   plugin_get_info()    -> *const PluginInfo / PluginInfoV2
//   plugin_init(HostApi) -> i32        (1=成功, 0=系统不支持静默跳过, -1=失败报错)
//   plugin_collect(mask, count_out)    v1: -> *const MetricValue; v2: -> *const MetricValueV2
//   plugin_config_update(key, value)   仅 v2，宿主推送配置
//   plugin_shutdown()
// =====================================================================

use std::ffi::{c_char, CStr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use tauri::{AppHandle, Manager};

use libloading::{Library, Symbol};

use crate::error::AppError;
use monitor_plugin_abi::{
    ConfigItem, HostApi, MetricInfo, MetricValue, MetricValueV2, PluginAbiVersionFn, PluginCollectFn,
    PluginCollectV2Fn, PluginConfigUpdateFn, PluginGetInfoFn, PluginGetInfoV2Fn, PluginInfo,
    PluginInfoV2, PluginInitFn, PluginShutdownFn, ABI_VERSION_V1, ABI_VERSION_V2,
};

/// 一个已加载的插件实例。
pub struct PluginHandle {
    /// 动态库句柄（保持 alive 直到 drop）
    #[allow(dead_code)]
    library: Library,
    /// 插件元信息（id、name、version、abi_version、config_items）
    pub info: SafePluginInfo,
    /// ABI 版本（1 或 2），决定 collect 走哪条路径
    abi_version: u32,
    /// v1 collect 函数指针（abi_version==1 时存在）
    collect_v1_fn: Option<unsafe extern "C" fn(u32, *mut u32) -> *const MetricValue>,
    /// v2 collect 函数指针（abi_version==2 时存在）
    collect_v2_fn: Option<unsafe extern "C" fn(u32, *mut u32) -> *const MetricValueV2>,
    /// v2 配置推送函数指针（仅 v2 插件有）
    config_update_fn: Option<unsafe extern "C" fn(*const c_char, *const c_char) -> bool>,
    /// shutdown 函数指针（None 表示插件没有 shutdown）
    _shutdown_fn: Option<unsafe extern "C" fn()>,
    /// 本插件的 metric 位掩码（bit i 对应 metrics_info()[i]）。
    /// 由主程序在启动时或前端修改开关后通过 set_mask 写入，
    /// 采集线程直接读取，避免每秒从 HashMap 重算。
    mask: AtomicU32,
}

#[derive(Debug, Clone)]
pub struct SafePluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub abi_version: u32,
    pub metric_info_vec: Vec<SafeMetricInfo>,
    /// v2 插件的配置项定义（v1 插件为空 Vec）
    pub config_items: Vec<SafeConfigItem>,
}

#[derive(Debug, Clone)]
pub struct SafeMetricInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct SafeConfigItem {
    pub key: String,
    pub label: String,
    pub kind: u32, // 0=text, 1=number, 2=select
    pub default_value: String,
    pub options: Vec<String>, // select 时的候选；text/number 时为空
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct SafeMetricValue {
    pub metric_id: String,
    pub label: String,
    pub value: f64,
    pub decimals: u32, // 显示小数位 转换成Safe的时候会加入这个字段
    pub unit: String,
    pub level: u32,
    /// v2 专用：整个单元格文本（支持 emoji）。Some 时 painter 直接渲染此字段，忽略 label/value/unit。
    pub cell_text: Option<String>,
    /// 标记 v2 插件返回的值（用于布局配对：v2 每个指标返回 2 值 = top+bottom）
    pub is_v2: bool,
    /// v2 专用：文字是否左对齐。true=左对齐，false=右对齐（默认）。
    /// 由宿主根据 PluginAlignments 配置填充，painter 据此调整 TextOutW 的 x 坐标。
    pub align_left: bool,
}

impl PluginHandle {
    // =============================================================
    //  自动发现：扫描 resource 目录下所有 .dll，尝试加载每个。
    //
    //  Tauri 规范：`tauri.conf.json` 的 `bundle.resources` 声明的资源
    //  在打包后会被放到 `安装目录/resources/`，开发时映射到 `src-tauri/resources/`。
    //  统一用 `app.path().resource_dir()` 解析，dev 和 release 行为一致。
    // =============================================================
    pub fn discover_all(app: &AppHandle) -> Result<(Vec<Self>, Vec<AppError>), AppError> {
        // Tauri 2 的 resource_dir() 行为因平台/版本而异：
        //   dev 模式 → src-tauri/
        //   release 模式 → exe 所在目录 或 exe所在目录/resources/（取决于 Tauri 版本）
        // 资源文件（bundle.resources: ["resources/*"]）在打包后位于 <安装目录>/resources/ 下。
        // 为覆盖所有情况，依次尝试多个候选目录，取第一个含 .dll 的。
        let resource_base = app.path().resource_dir().ok();
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));

        // 候选目录列表（按优先级排序）
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Some(ref base) = resource_base {
            candidates.push(base.join("resources"));
            candidates.push(base.clone());
        }
        if let Some(ref exe) = exe_dir {
            candidates.push(exe.join("resources"));
            candidates.push(exe.clone());
        }

        // 取第一个存在且包含 .dll/.so 的目录
        let expected_ext = if cfg!(target_os = "windows") { "dll" } else { "so" };
        let scan_dir = candidates
            .iter()
            .find(|d| {
                d.is_dir()
                    && std::fs::read_dir(d)
                        .ok()
                        .map(|entries| {
                            entries
                                .filter_map(|e| e.ok())
                                .any(|e| {
                                    e.path()
                                        .extension()
                                        .and_then(|x| x.to_str())
                                        .map_or(false, |x| x.eq_ignore_ascii_case(expected_ext))
                                })
                        })
                        .unwrap_or(false)
            })
            .cloned()
            .ok_or_else(|| {
                let tried = candidates
                    .iter()
                    .map(|d| d.display().to_string())
                    .collect::<Vec<_>>()
                    .join("; ");
                AppError::StartupFailed(format!(
                    "未找到包含插件的资源目录。尝试过的路径: [{}]",
                    tried
                ))
            })?;

        let entries = std::fs::read_dir(&scan_dir)?;

        let mut plugins = Vec::new();
        let mut errors: Vec<AppError> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_plugin = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map_or(false, |ext| ext.eq_ignore_ascii_case(expected_ext));
            if !is_plugin {
                continue;
            }

            let file_name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            match Self::load(&scan_dir, file_name) {
                Ok(Some(p)) => plugins.push(p),
                Ok(None) => continue,
                Err(e) => errors.push(e),
            }
        }
        Ok((plugins, errors))
    }

    // =============================================================
    //  加载单个 DLL：先查 abi_version，再按版本走不同分支
    // =============================================================
    fn load(resource_dir: &std::path::Path, plugin_name: &str) -> Result<Option<Self>, AppError> {
        let path = Self::plugin_path(resource_dir, plugin_name);
        let library = unsafe { Library::new(&path) }.map_err(|e| {
            // 把 libloading 的真实错误带出来，便于诊断（缺失依赖、架构不匹配等）
            AppError::PluginError(format!("无法加载插件:{} | 原因:{} | 路径:{}", plugin_name, e, path.display()))
        })?;

        // 1. 查 abi_version（必须存在）。无此符号说明不是本 ABI 插件，跳过
        let abi_version: u32 = {
            let abi_fn: Symbol<PluginAbiVersionFn> = match unsafe { library.get(b"plugin_abi_version") } {
                Ok(f) => f,
                Err(_) => return Ok(None),
            };
            unsafe { abi_fn() }
        };

        match abi_version {
            ABI_VERSION_V1 => Self::load_v1(library, plugin_name),
            ABI_VERSION_V2 => Self::load_v2(library, plugin_name),
            _ => Err(AppError::PluginError(format!(
                "插件 {} 不支持的 ABI 版本: {}",
                plugin_name, abi_version
            ))),
        }
    }

    // ---- v1 加载路径 ----
    fn load_v1(library: Library, plugin_name: &str) -> Result<Option<Self>, AppError> {
        // get_info（必须存在）
        let get_info_fn: Symbol<PluginGetInfoFn> = match unsafe { library.get(b"plugin_get_info") } {
            Ok(f) => f,
            Err(_) => return Ok(None),
        };
        let info_ptr = unsafe { get_info_fn() };
        if info_ptr.is_null() {
            return Ok(None);
        }
        let raw_info: &PluginInfo = unsafe { &*info_ptr };
        let safe_info = unsafe { convert_plugin_info_v1(raw_info) };

        // init：1=成功，0=系统不支持（静默跳过），其他=失败
        if let Ok(init_fn) = unsafe { library.get::<PluginInitFn>(b"plugin_init") } {
            let host = HostApi { alert: None, log: None, get_config: None, get_timestamp: None };
            let rc = unsafe { init_fn(&host) };
            match rc {
                1 => { /* 成功，继续 */ }
                0 => return Ok(None),
                _ => return Err(AppError::PluginError(format!(
                    "初始化插件失败:{} (code={})",
                    plugin_name, rc
                ))),
            }
        }

        // collect（必须存在）
        let collect_v1_fn: PluginCollectFn = {
            let sym: Symbol<PluginCollectFn> = unsafe {
                library.get(b"plugin_collect").map_err(|_| AppError::PluginError(format!("插件格式不匹配:{}", plugin_name)))?
            };
            *sym
        };
        let shutdown_fn_ptr: Option<PluginShutdownFn> = unsafe {
            library.get::<PluginShutdownFn>(b"plugin_shutdown").ok().map(|sym| *sym)
        };

        Ok(Some(Self {
            library,
            info: safe_info,
            abi_version: ABI_VERSION_V1,
            collect_v1_fn: Some(collect_v1_fn),
            collect_v2_fn: None,
            config_update_fn: None,
            _shutdown_fn: shutdown_fn_ptr,
            mask: AtomicU32::new(0),
        }))
    }

    // ---- v2 加载路径 ----
    fn load_v2(library: Library, plugin_name: &str) -> Result<Option<Self>, AppError> {
        // get_info（v2 用 PluginGetInfoV2Fn，返回 PluginInfoV2）
        let get_info_fn: Symbol<PluginGetInfoV2Fn> = match unsafe { library.get(b"plugin_get_info") } {
            Ok(f) => f,
            Err(_) => return Ok(None),
        };
        let info_ptr = unsafe { get_info_fn() };
        if info_ptr.is_null() {
            return Ok(None);
        }
        let raw_info: &PluginInfoV2 = unsafe { &*info_ptr };
        let safe_info = unsafe { convert_plugin_info_v2(raw_info) };

        // init：1=成功，0=系统不支持（静默跳过），其他=失败
        if let Ok(init_fn) = unsafe { library.get::<PluginInitFn>(b"plugin_init") } {
            let host = HostApi { alert: None, log: None, get_config: None, get_timestamp: None };
            let rc = unsafe { init_fn(&host) };
            match rc {
                1 => { /* 成功，继续 */ }
                0 => return Ok(None),
                _ => return Err(AppError::PluginError(format!(
                    "初始化插件失败:{} (code={})",
                    plugin_name, rc
                ))),
            }
        }

        // collect（v2 用 PluginCollectV2Fn，返回 MetricValueV2）
        let collect_v2_fn: PluginCollectV2Fn = {
            let sym: Symbol<PluginCollectV2Fn> = unsafe {
                library.get(b"plugin_collect").map_err(|_| AppError::PluginError(format!("插件格式不匹配:{}", plugin_name)))?
            };
            *sym
        };
        // config_update（v2 可选；存在时宿主在用户改配置后推送）
        let config_update_fn: Option<PluginConfigUpdateFn> = unsafe {
            library.get::<PluginConfigUpdateFn>(b"plugin_config_update").ok().map(|sym| *sym)
        };
        let shutdown_fn_ptr: Option<PluginShutdownFn> = unsafe {
            library.get::<PluginShutdownFn>(b"plugin_shutdown").ok().map(|sym| *sym)
        };

        Ok(Some(Self {
            library,
            info: safe_info,
            abi_version: ABI_VERSION_V2,
            collect_v1_fn: None,
            collect_v2_fn: Some(collect_v2_fn),
            config_update_fn,
            _shutdown_fn: shutdown_fn_ptr,
            mask: AtomicU32::new(0),
        }))
    }

    // =============================================================
    //  获取插件的 MetricInfo 列表（用于检查 enabled 等元数据）。
    // =============================================================
    pub fn metrics_info(&self) -> &Vec<SafeMetricInfo> {
        &self.info.metric_info_vec
    }

    /// 是否为 v2 插件（有 config_items、cell_text 模式）
    pub fn is_v2(&self) -> bool {
        self.abi_version == ABI_VERSION_V2
    }

    /// v2 配置推送：把用户修改的配置项值推给插件。
    /// v1 插件无此能力，调用直接返回 false。
    pub fn push_config(&self, key: &str, value: &str) -> bool {
        if let Some(fn_ptr) = self.config_update_fn {
            let c_key = match std::ffi::CString::new(key) {
                Ok(c) => c,
                Err(_) => return false,
            };
            let c_val = match std::ffi::CString::new(value) {
                Ok(c) => c,
                Err(_) => return false,
            };
            unsafe { fn_ptr(c_key.as_ptr(), c_val.as_ptr()) }
        } else {
            false
        }
    }

    // =============================================================
    //  调用插件采集一次数据。
    //  使用内部缓存的 mask（由 set_mask 写入），避免每秒从 HashMap 重算。
    //  按 abi_version 走 v1/v2 不同路径，v2 时把 cell_text 包进 SafeMetricValue。
    // =============================================================
    pub fn collect(&self) -> Vec<SafeMetricValue> {
        let mut vec: Vec<SafeMetricValue> = vec![];
        let mask = self.mask.load(Ordering::Relaxed);
        if mask == 0 {
            return vec; // 全部关闭，直接返回空，不调用 DLL
        }
        let mut count: u32 = 0;

        if self.abi_version == ABI_VERSION_V1 {
            // v1 路径
            let fn_ptr = match self.collect_v1_fn {
                Some(f) => f,
                None => return vec,
            };
            let ptr = unsafe { fn_ptr(mask, &mut count) };
            if !ptr.is_null() && count != 0 {
                for mv in unsafe { std::slice::from_raw_parts(ptr, count as usize) } {
                    vec.push(convert_metric_value_v1(mv));
                }
            }
        } else {
            // v2 路径
            let fn_ptr = match self.collect_v2_fn {
                Some(f) => f,
                None => return vec,
            };
            let ptr = unsafe { fn_ptr(mask, &mut count) };
            if !ptr.is_null() && count != 0 {
                for mv in unsafe { std::slice::from_raw_parts(ptr, count as usize) } {
                    vec.push(convert_metric_value_v2(mv));
                }
            }
        }
        vec
    }

    /// 设置本插件的 metric 位掩码（前端修改开关后由 PluginManager 调用）。
    pub fn set_mask(&self, mask: u32) {
        self.mask.store(mask, Ordering::Relaxed);
    }

    /// 拼接插件完整路径：resource_dir/plugin_name
    fn plugin_path(resource_dir: &std::path::Path, plugin_name: &str) -> PathBuf {
        resource_dir.join(plugin_name)
    }
}

impl Drop for PluginHandle {
    fn drop(&mut self) {
        if let Some(shutdown) = self._shutdown_fn {
            unsafe { shutdown() };
        }
    }
}

/// 安全地将 FFI 的 *const c_char 转为 String
unsafe fn ffi_str(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
    }
}

/// 一次性将 FFI 的 PluginInfo（v1）转为 SafePluginInfo
unsafe fn convert_plugin_info_v1(raw: &PluginInfo) -> SafePluginInfo {
    let metrics = unsafe { convert_metric_infos(raw.metrics, raw.metric_count) };
    SafePluginInfo {
        id: ffi_str(raw.id),
        name: ffi_str(raw.name),
        version: ffi_str(raw.version),
        author: ffi_str(raw.author),
        description: ffi_str(raw.description),
        abi_version: ABI_VERSION_V1,
        metric_info_vec: metrics,
        config_items: Vec::new(),
    }
}

/// 一次性将 FFI 的 PluginInfoV2 转为 SafePluginInfo
unsafe fn convert_plugin_info_v2(raw: &PluginInfoV2) -> SafePluginInfo {
    let metrics = unsafe { convert_metric_infos(raw.metrics, raw.metric_count) };
    let configs = if raw.configs.is_null() || raw.config_count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(raw.configs, raw.config_count as usize) }
            .iter()
            .map(|c| unsafe { convert_config_item(c) })
            .collect()
    };
    SafePluginInfo {
        id: ffi_str(raw.id),
        name: ffi_str(raw.name),
        version: ffi_str(raw.version),
        author: ffi_str(raw.author),
        description: ffi_str(raw.description),
        abi_version: ABI_VERSION_V2,
        metric_info_vec: metrics,
        config_items: configs,
    }
}

/// 共用：从 *const MetricInfo 数组构造 SafeMetricInfo 列表
unsafe fn convert_metric_infos(ptr: *const MetricInfo, count: u32) -> Vec<SafeMetricInfo> {
    if ptr.is_null() || count == 0 {
        return Vec::new();
    }
    unsafe { std::slice::from_raw_parts(ptr, count as usize) }
        .iter()
        .map(|m| SafeMetricInfo {
            id: ffi_str(m.id),
            name: ffi_str(m.name),
            description: ffi_str(m.description),
            enabled: m.enabled,
        })
        .collect()
}

/// 转换单个 ConfigItem 为 SafeConfigItem（解析 SELECT 的 NULL 结尾选项列表）
unsafe fn convert_config_item(raw: &ConfigItem) -> SafeConfigItem {
    let mut options: Vec<String> = Vec::new();
    if !raw.options.is_null() {
        let mut p = raw.options;
        while !(*p).is_null() {
            options.push(unsafe { ffi_str(*p) });
            p = unsafe { p.add(1) };
        }
    }
    SafeConfigItem {
        key: unsafe { ffi_str(raw.key) },
        label: unsafe { ffi_str(raw.label) },
        kind: raw.kind,
        default_value: unsafe { ffi_str(raw.default_value) },
        options,
        description: unsafe { ffi_str(raw.description) },
    }
}

pub fn convert_metric_value_v1(raw_value: &MetricValue) -> SafeMetricValue {
    SafeMetricValue {
        metric_id: unsafe { ffi_str(raw_value.metric_id) },
        label: unsafe { ffi_str(raw_value.label) },
        unit: unsafe { ffi_str(raw_value.unit) },
        decimals: raw_value.decimals,
        value: raw_value.value,
        level: raw_value.level,
        cell_text: None, // v1 无 cell_text
        is_v2: false,
        align_left: false, // v1 不用对齐
    }
}

pub fn convert_metric_value_v2(raw_value: &MetricValueV2) -> SafeMetricValue {
    SafeMetricValue {
        metric_id: unsafe { ffi_str(raw_value.metric_id) },
        label: String::new(), // v2 不用
        unit: String::new(),  // v2 不用
        decimals: 0,          // v2 不用
        value: 0.0,           // v2 不用
        level: raw_value.level,
        cell_text: Some(unsafe { ffi_str(raw_value.cell_text) }),
        is_v2: true,
        align_left: false, // 默认右对齐，由 collect_slots 根据 PluginAlignments 覆盖
    }
}
