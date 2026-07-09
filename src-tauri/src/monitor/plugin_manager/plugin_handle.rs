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
//   5) 同时支持 v1（label+value+unit）和 v2（cell_text + 配置项）插件，
//      按 plugin_abi_version() 返回值分派
//
//  架构：trait PluginHandle 抽象插件行为，PluginHandleV1 / PluginHandleV2
//  各自实现 trait，PluginManager 持有 Vec<Box<dyn PluginHandle>>。
//  fetch 直接返回 Tile（渲染引擎的输入），不再经过中间 enum 层。
//
//  插件 C ABI 接口（定义在 monitor_plugin_abi）：
//   plugin_abi_version() -> u32        (1=v1, 2=v2)
//   plugin_get_info()    -> *const PluginInfo / PluginInfoV2
//   plugin_init(HostApi) -> i32        (1=成功, 0=系统不支持静默跳过, -1=失败报错)
//   plugin_fetch(...)                 v1: (mask, &mut count) -> *const MetricValue
//                                       v2: (mask) -> *const MetricValueV2
//   plugin_config_update(key, value)   仅 v2，宿主推送配置
//   plugin_shutdown()
// =====================================================================

use std::ffi::{c_char, CStr};
use std::sync::atomic::{AtomicU32, Ordering};

use serde::Serialize;
use tauri::{AppHandle, Manager};

use libloading::{Library, Symbol};

use crate::error::AppError;
use monitor_plugin_abi::{
    ConfigItem, GridRequest, HostApi, MetricInfo, PluginAbiVersionFn, PluginConfigUpdateFn, PluginFetchFn, PluginFetchV2Fn, PluginGetInfoFn, PluginGetInfoV2Fn,
    PluginInfo, PluginInfoV2, PluginInitFn, PluginShutdownFn, ABI_VERSION_V1, ABI_VERSION_V2,
};

// =====================================================================
//  PluginHandle trait
//  ---------------------------------------------------------------------
//  插件行为的统一抽象。v1 / v2 各自实现，PluginManager 持有 trait 对象。
//  fetch 只返回原始数据 Metric（不掺渲染逻辑），渲染由 Renderable trait
//  的 render() 完成——唯一的版本 match 在那里。
// =====================================================================
pub trait PluginHandle: Send + Sync {
    /// id
    fn id(&self) -> &str;

    /// info
    fn info(&self) -> &SafePluginInfo;

    /// metrics_info 默认实现
    fn metrics_info(&self) -> &Vec<SafeMetricInfo> {
        &self.info().metrics
    }

    fn abi_version(&self) -> u32;

    /// 设置 metric 位掩码（前端修改开关后由 PluginManager 调用）
    fn set_mask(&self, mask: u32);

    /// 网格申请。v1 恒为 CELL_1X1；v2 来自 PluginInfoV2.grid
    fn grid(&self) -> GridRequest;

    /// 采集数据，返回原始 Metric 列表（v1/v2 包装）。
    /// 内部读取缓存的 mask，mask=0 时返回空 Vec。
    fn fetch(&self) -> Vec<Metric>;

    ///push_config V1直接返回false V2实现
    fn push_config(&self, key: &str, value: &str) -> bool;
}

// =====================================================================
//  PluginHandleV1：v1 插件（label + value + unit 三段式，1×1 网格）
// =====================================================================
pub struct PluginHandleV1 {
    /// 动态库句柄（保持 alive 直到 drop）
    #[allow(dead_code)]
    library: Library,
    /// 插件元信息
    info: SafePluginInfo,
    /// fetch_fn 函数指针
    fetch_fn: PluginFetchFn,
    /// shutdown 函数指针（None 表示插件没有 shutdown）
    shutdown_fn: Option<PluginShutdownFn>,
    /// 本插件的 metric 位掩码（bit i 对应 metrics_info()[i]）。
    mask: AtomicU32,
}

impl PluginHandle for PluginHandleV1 {
    fn id(&self) -> &str {
        &self.info.id
    }

    fn info(&self) -> &SafePluginInfo {
        &self.info
    }

    fn abi_version(&self) -> u32 {
        ABI_VERSION_V1
    }

    fn set_mask(&self, mask: u32) {
        self.mask.store(mask, Ordering::Relaxed);
    }

    fn grid(&self) -> GridRequest {
        GridRequest::CELL_1X1
    }

    fn fetch(&self) -> Vec<Metric> {
        let mask = self.mask.load(Ordering::Relaxed);
        if mask == 0 {
            return Vec::new();
        }
        let mut count: u32 = 0;
        let v_ptr = unsafe { (self.fetch_fn)(mask, &mut count) };
        if v_ptr.is_null() || count == 0 {
            return Vec::new();
        }
        unsafe { std::slice::from_raw_parts(v_ptr, count as usize) }
            .iter()
            .map(|mv| {
                Metric::V1(SafeMetricValue {
                    metric_id: unsafe { ffi_str(mv.metric_id) },
                    label: unsafe { ffi_str(mv.label) },
                    value: mv.value,
                    decimals: mv.decimals,
                    unit: unsafe { ffi_str(mv.unit) },
                    level: mv.level,
                })
            })
            .collect()
    }

    fn push_config(&self, key: &str, value: &str) -> bool {
        false
    }
}
impl Drop for PluginHandleV1 {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown_fn {
            unsafe { shutdown() };
        }
    }
}
// =====================================================================
//  PluginHandleV2：v2 插件（cells 数组整文本模式，m×n 网格，支持配置项）
// =====================================================================
pub struct PluginHandleV2 {
    /// 动态库句柄（保持 alive 直到 drop）
    #[allow(dead_code)]
    library: Library,
    /// 插件元信息
    info: SafePluginInfo,
    /// fetch 函数指针（返回单个 MetricValueV2 指针，无 count_out）
    fetch_fn: PluginFetchV2Fn,
    /// v2 配置推送函数指针
    config_update_fn: Option<PluginConfigUpdateFn>,
    /// shutdown 函数指针
    shutdown_fn: Option<PluginShutdownFn>,
    /// 本插件的 metric 位掩码（bit 0 = 插件整体开关）
    mask: AtomicU32,
    /// 网格申请（来自 PluginInfoV2.grid，单个）
    grid: GridRequest,
}

impl PluginHandle for PluginHandleV2 {
    fn id(&self) -> &str {
        &self.info.id
    }

    fn info(&self) -> &SafePluginInfo {
        &self.info
    }

    fn abi_version(&self) -> u32 {
        ABI_VERSION_V2
    }

    fn set_mask(&self, mask: u32) {
        self.mask.store(mask, Ordering::Relaxed);
    }

    fn grid(&self) -> GridRequest {
        self.grid
    }

    fn fetch(&self) -> Vec<Metric> {
        let mask = self.mask.load(Ordering::Relaxed);
        if mask == 0 {
            return Vec::new();
        }
        let v_ptr = unsafe { (self.fetch_fn)(mask) };
        if v_ptr.is_null() {
            return Vec::new();
        }
        let mv = unsafe { &*v_ptr };
        vec![Metric::V2(SafeMetricValueV2 { cells: unsafe { read_cstring_array(mv.cells) }, level: mv.level })]
    }
    fn push_config(&self, key: &str, value: &str) -> bool {
        let fn_ptr = match self.config_update_fn {
            Some(f) => f,
            None => return false,
        };
        let c_key = match std::ffi::CString::new(key) {
            Ok(c) => c,
            Err(_) => return false,
        };
        let c_val = match std::ffi::CString::new(value) {
            Ok(c) => c,
            Err(_) => return false,
        };
        unsafe { fn_ptr(c_key.as_ptr(), c_val.as_ptr()) }
    }
}
impl Drop for PluginHandleV2 {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown_fn {
            unsafe { shutdown() };
        }
    }
}

// =====================================================================
//  自动发现 + 加载
//  ---------------------------------------------------------------------
//  扫描 resource 目录下所有 .dll，查 abi_version 后走 v1/v2 分支。
//  返回 Box<dyn PluginHandle>，调用方无需关心具体版本。
// =====================================================================

impl dyn PluginHandle {
    /// 自动扫描 resource 目录下所有 .dll，加载符合 C ABI 的插件。
    pub fn discover_all(app: &AppHandle) -> Result<(Vec<Box<dyn PluginHandle>>, Vec<AppError>), AppError> {
        // Tauri 2 的 resource_dir() 行为因平台/版本而异：
        //   dev 模式 → src-tauri/
        //   release 模式 → exe 所在目录 或 exe所在目录/resources/（取决于 Tauri 版本）
        // 资源文件（bundle.resources: ["resources/*"]）在打包后位于 <安装目录>/resources/ 下。
        // 为覆盖所有情况，依次尝试多个候选目录，取第一个含 .dll 的。
        let resource_base = app.path().resource_dir().ok();
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));

        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Some(ref base) = resource_base {
            candidates.push(base.join("resources"));
            candidates.push(base.clone());
        }
        if let Some(ref exe) = exe_dir {
            candidates.push(exe.join("resources"));
            candidates.push(exe.clone());
        }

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
                                .any(|e| e.path().extension().and_then(|x| x.to_str()).map_or(false, |x| x.eq_ignore_ascii_case(expected_ext)))
                        })
                        .unwrap_or(false)
            })
            .cloned()
            .ok_or_else(|| {
                let tried = candidates.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join("; ");
                AppError::StartupFailed(format!("未找到包含插件的资源目录。尝试过的路径: [{}]", tried))
            })?;

        let entries = std::fs::read_dir(&scan_dir)?;

        let mut plugins = Vec::new();
        let mut errors: Vec<AppError> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_plugin = path.extension().and_then(|ext| ext.to_str()).map_or(false, |ext| ext.eq_ignore_ascii_case(expected_ext));
            if !is_plugin {
                continue;
            }
            let file_name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            match load_plugin(&scan_dir, file_name) {
                Ok(Some(p)) => plugins.push(p),
                Ok(None) => continue,
                Err(e) => errors.push(e),
            }
        }
        Ok((plugins, errors))
    }
}

/// 加载单个 DLL：先查 abi_version，再按版本走不同分支。
/// 返回 Box<dyn PluginHandle>，调用方无需关心具体版本。
fn load_plugin(resource_dir: &std::path::Path, plugin_name: &str) -> Result<Option<Box<dyn PluginHandle>>, AppError> {
    let path = resource_dir.join(plugin_name);
    let library =
        unsafe { Library::new(&path) }.map_err(|e| AppError::PluginError(format!("无法加载插件:{} | 原因:{} | 路径:{}", plugin_name, e, path.display())))?;

    // 1. 查 abi_version（必须存在）。无此符号说明不是本 ABI 插件，跳过
    let abi_version: u32 = {
        let abi_fn: Symbol<PluginAbiVersionFn> = match unsafe { library.get::<PluginAbiVersionFn>(b"plugin_abi_version") } {
            Ok(f) => f,
            Err(_) => return Ok(None),
        };
        unsafe { abi_fn() }
    };

    match abi_version {
        ABI_VERSION_V1 => load_v1(library, plugin_name).map(|opt| opt.map(|p| Box::new(p) as Box<dyn PluginHandle>)),
        ABI_VERSION_V2 => load_v2(library, plugin_name).map(|opt| opt.map(|p| Box::new(p) as Box<dyn PluginHandle>)),
        _ => Err(AppError::PluginError(format!("插件 {} 不支持的 ABI 版本: {}", plugin_name, abi_version))),
    }
}

// ---- v1 加载路径 ----
fn load_v1(library: Library, plugin_name: &str) -> Result<Option<PluginHandleV1>, AppError> {
    let get_info_fn_ptr: Symbol<PluginGetInfoFn> = unsafe { library.get(b"plugin_get_info") }?;
    let info_ptr = unsafe { get_info_fn_ptr() };
    if info_ptr.is_null() {
        return Err(AppError::PluginError(format!("插件格式不匹配:{}", plugin_name)));
    }
    let raw_info: &PluginInfo = unsafe { &*info_ptr };
    let safe_info = unsafe { convert_plugin_info_v1(raw_info) };

    // init：1=成功，0=系统不支持（静默跳过），其他=失败
    if let Ok(init_fn) = unsafe { library.get::<PluginInitFn>(b"plugin_init") } {
        let host = HostApi { alert: None, log: None, get_config: None, get_timestamp: None };
        let rc = unsafe { init_fn(&host) };
        match rc {
            1 => {}
            0 => return Ok(None),
            _ => return Err(AppError::PluginError(format!("初始化插件失败:{} (code={})", plugin_name, rc))),
        }
    }

    let fetch_fn: PluginFetchFn = *unsafe { library.get::<PluginFetchFn>(b"plugin_fetch") }?;
    let shutdown_fn = unsafe { library.get::<PluginShutdownFn>(b"plugin_shutdown").ok().map(|sym| *sym) };

    Ok(Some(PluginHandleV1 { library, info: safe_info, fetch_fn, shutdown_fn, mask: AtomicU32::new(0) }))
}

// ---- v2 加载路径 ----
fn load_v2(library: Library, plugin_name: &str) -> Result<Option<PluginHandleV2>, AppError> {
    let get_info_fn_ptr: Symbol<PluginGetInfoV2Fn> = unsafe { library.get(b"plugin_get_info") }?;
    let info_ptr = unsafe { get_info_fn_ptr() };
    if info_ptr.is_null() {
        return Err(AppError::PluginError(format!("插件格式不匹配:{}", plugin_name)));
    }
    let raw_info: &PluginInfoV2 = unsafe { &*info_ptr };
    let safe_info = unsafe { convert_plugin_info_v2(raw_info) };

    if let Ok(init_fn) = unsafe { library.get::<PluginInitFn>(b"plugin_init") } {
        let host = HostApi { alert: None, log: None, get_config: None, get_timestamp: None };
        let rc = unsafe { init_fn(&host) };
        match rc {
            1 => {}
            0 => return Ok(None),
            _ => return Err(AppError::PluginError(format!("初始化插件失败:{} (code={})", plugin_name, rc))),
        }
    }

    let fetch_fn: PluginFetchV2Fn = {
        let sym: Symbol<PluginFetchV2Fn> =
            unsafe { library.get(b"plugin_fetch").map_err(|_| AppError::PluginError(format!("插件格式不匹配:{}", plugin_name)))? };
        *sym
    };
    let config_update_fn = unsafe { library.get::<PluginConfigUpdateFn>(b"plugin_config_update").ok().map(|sym| *sym) };
    let shutdown_fn = unsafe { library.get::<PluginShutdownFn>(b"plugin_shutdown").ok().map(|sym| *sym) };

    let grid = if raw_info.grid.is_valid() { raw_info.grid } else { GridRequest::CELL_2X1 };

    Ok(Some(PluginHandleV2 { library, info: safe_info, fetch_fn, config_update_fn, shutdown_fn, mask: AtomicU32::new(0), grid }))
}

// =====================================================================
//  公共数据结构
// =====================================================================

#[derive(Debug, Clone, Serialize)]
pub struct SafePluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub abi_version: u32,
    pub metrics: Vec<SafeMetricInfo>,
    /// v2 插件的配置项定义（v1 插件为空 Vec）
    pub config_items: Vec<SafeConfigItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SafeMetricInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
}

/// v2 插件配置项定义（前端直接消费此结构，不再额外造 View 层）
#[derive(Debug, Clone, Serialize)]
pub struct SafeConfigItem {
    pub key: String,
    pub label: String,
    pub kind: u32, // 0=text, 1=number, 2=select
    pub default_value: String,
    pub options: Vec<String>, // select 时的候选；text/number 时为空
    pub description: String,
}

// =====================================================================
//  Metric：采集数据的 owned 包装层
//  ---------------------------------------------------------------------
//  FFI 返回的 MetricValue / MetricValueV2 含裸指针，不能长期持有。
//  这里转成 owned 的 SafeMetricValue / SafeMetricValueV2，再用 Metric enum
//  包装，统一交给 Renderable::render 转成 Tile。
//
//  分层：FFI 裸数据 → Metric（owned 数据）→ Tile（渲染输入）
//  唯一的版本 match 在 impl Renderable for Metric 里。
// =====================================================================

/// v1 metric 采集值（owned，对应 FFI 的 MetricValue）
#[derive(Debug, Clone)]
pub struct SafeMetricValue {
    pub metric_id: String,
    pub label: String,
    pub value: f64,
    pub decimals: u32,
    pub unit: String,
    pub level: u32,
}

/// v2 metric 采集值（owned，对应 FFI 的 MetricValueV2）
#[derive(Debug, Clone)]
pub struct SafeMetricValueV2 {
    pub cells: Vec<String>,
    pub level: u32,
}

/// 采集数据的版本包装。PluginHandle::fetch 返回 Vec<Metric>。
pub enum Metric {
    V1(SafeMetricValue),
    V2(SafeMetricValueV2),
}

// =====================================================================
//  FFI 转换辅助函数
// =====================================================================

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
        metrics,
        config_items: Vec::new(),
    }
}

/// 一次性将 FFI 的 PluginInfoV2 转为 SafePluginInfo。
///
/// v2 不再有 metric 概念，但 host 层为兼容前端开关 / mask / order 机制，
/// 构造 1 个伪 metric（id = plugin_id, name = plugin.name）。
/// 这样前端看到的 v2 插件就是一个单一开关，mask bit 0 即插件整体开关。
unsafe fn convert_plugin_info_v2(raw: &PluginInfoV2) -> SafePluginInfo {
    let pid = ffi_str(raw.id);
    let pname = ffi_str(raw.name);
    let pdesc = ffi_str(raw.description);
    let metrics = vec![SafeMetricInfo { id: pid.clone(), name: pname, description: pdesc, enabled: true }];
    let configs = if raw.configs.is_null() || raw.config_count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(raw.configs, raw.config_count as usize) }.iter().map(|c| unsafe { convert_config_item(c) }).collect()
    };
    SafePluginInfo {
        id: pid,
        name: ffi_str(raw.name),
        version: ffi_str(raw.version),
        author: ffi_str(raw.author),
        description: ffi_str(raw.description),
        abi_version: ABI_VERSION_V2,
        metrics,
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
        .map(|m| SafeMetricInfo { id: ffi_str(m.id), name: ffi_str(m.name), description: ffi_str(m.description), enabled: m.enabled })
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

/// 读取 NULL 结尾的 `*const *const c_char` 数组为 Vec<String>。
/// 空指针或首个元素即 NULL 时返回空 Vec。
unsafe fn read_cstring_array(ptr: *const *const c_char) -> Vec<String> {
    let mut out = Vec::new();
    if ptr.is_null() {
        return out;
    }
    let mut p = ptr;
    unsafe {
        while !(*p).is_null() {
            out.push(ffi_str(*p));
            p = p.add(1);
        }
    }
    out
}
