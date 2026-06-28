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
//
//  插件 C ABI 接口（定义在 monitor_plugin_abi）：
//   plugin_abi_version() -> u32
//   plugin_get_info()    -> *const PluginInfo
//   plugin_init(HostApi) -> bool
//   plugin_collect(&mut count) -> *const MetricValue
//   plugin_shutdown()
// =====================================================================

use std::ffi::CStr;
use std::path::PathBuf;

use libloading::{Library, Symbol};
use tauri::App;

use crate::error::AppError;
use monitor_plugin_abi::{
    HostApi, MetricInfo, MetricValue, PluginAbiVersionFn, PluginCollectFn, PluginGetInfoFn, PluginInfo, PluginInitFn,
    PluginShutdownFn, ABI_VERSION,
};

/// 一个已加载的插件实例。
pub struct PluginHandle {
    /// 动态库句柄（保持 alive 直到 drop）
    #[allow(dead_code)]
    library: Library,
    /// 插件元信息（id、name、version）
    #[allow(dead_code)]
    pub info: &'static PluginInfo,
    /// collect 函数指针
    collect_fn: unsafe extern "C" fn(*mut u32) -> *const MetricValue,
    /// shutdown 函数指针（None 表示插件没有 shutdown）
    _shutdown_fn: Option<unsafe extern "C" fn()>,
}

impl PluginHandle {
    // =============================================================
    //  自动发现：扫描 exe 目录下所有 .dll，尝试加载每个。
    // =============================================================
    pub fn discover_all() -> Result<(Vec<Self>, Vec<AppError>), AppError> {
        let exe_dir = std::env::current_exe()
            .map_err(|_| AppError::StartupFailed("无法获取当前程序路径，请检查程序权限".to_string()))?
            .parent()
            .map(|p| p.to_path_buf())
            .ok_or_else(|| AppError::StartupFailed("无法加载插件，请确保插件在程序目录下并有足够权限".to_string()))?;
        let entries = std::fs::read_dir(&exe_dir)?;

        let mut plugins = Vec::new();
        let mut errors: Vec<AppError> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let expected_ext = if cfg!(target_os = "windows") { "dll" } else { "so" }; // 定义扩展名（dll/so）
            let is_plugin = path
                .extension()
                .and_then(|ext| ext.to_str()) // OsStr -> &str
                .map_or(false, |ext| ext.eq_ignore_ascii_case(expected_ext));
            if !is_plugin {
                continue;
            }

            let file_name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            match Self::load(file_name) {
                Ok(Some(p)) => plugins.push(p),
                Ok(None) => continue,
                Err(e) => errors.push(e),
            }
        }
        Ok((plugins, errors))
    }

    // =============================================================
    //  加载单个 DLL
    // =============================================================
    fn load(plugin_name: &str) -> Result<Option<Self>, AppError> {
        let path = Self::plugin_path(plugin_name);
        let library =
            unsafe { Library::new(&path) }.map_err(|_| AppError::PluginError(format!("无法加载插件:{plugin_name}")))?;

        // get_info（必须存在）
        let get_info_fn: Symbol<PluginGetInfoFn> = match unsafe { library.get(b"plugin_get_info") } {
            Ok(f) => f,
            Err(_) => return Ok(None), // 不是 plugin DLL，跳过
        };

        let info_ptr = unsafe { get_info_fn() };
        if info_ptr.is_null() {
            return Ok(None);
        }
        let info: &'static PluginInfo = unsafe { &*info_ptr };

        let abi_fn = unsafe { library.get::<PluginAbiVersionFn>(b"plugin_abi_version") }?;
        let version = unsafe { abi_fn() };
        if version != ABI_VERSION {
            return Err(AppError::PluginError(format!("插件版本与主程序不匹配:{plugin_name}")));
        }

        // init
        if let Ok(init_fn) = unsafe { library.get::<PluginInitFn>(b"plugin_init") } {
            let host = HostApi { alert: None, log: None, get_config: None, get_timestamp: None };
            let init_ok = unsafe { init_fn(&host) };
            if !init_ok {
                return Err(AppError::PluginError(format!("初始化插件失败:{plugin_name}")));
            }
        }

        // collect（必须存在）
        let collect_fn: Symbol<PluginCollectFn> = unsafe {
            library
                .get(b"plugin_collect")
                .map_err(|_| AppError::PluginError(format!("插件格式不匹配:{plugin_name}")))?
        };
        let collect_fn: PluginCollectFn = *collect_fn;

        // shutdown（可选）
        let _shutdown_fn: Option<PluginShutdownFn> =
            unsafe { library.get::<PluginShutdownFn>(b"plugin_shutdown") }.ok().and_then(|f| Some(*f));

        Ok(Some(Self { library, info, collect_fn, _shutdown_fn }))
    }

    // =============================================================
    //  获取插件的 MetricInfo 列表（用于检查 enabled 等元数据）。
    // =============================================================
    pub fn metrics_info(&self) -> &[MetricInfo] {
        if self.info.metrics.is_null() || self.info.metric_count == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.info.metrics, self.info.metric_count as usize) }
    }

    // =============================================================
    //  调用插件采集一次数据。
    // =============================================================
    pub fn collect(&self) -> &[MetricValue] {
        let mut count: u32 = 0;
        let ptr = unsafe { (self.collect_fn)(&mut count) };
        if ptr.is_null() || count == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(ptr, count as usize) }
    }

    fn plugin_path(plugin_name: &str) -> PathBuf {
        let mut path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
        path.set_file_name(plugin_name);
        path
    }
}

impl Drop for PluginHandle {
    fn drop(&mut self) {
        if let Some(shutdown) = self._shutdown_fn {
            unsafe { shutdown() };
        }
    }
}

// =====================================================================
//  CStr 安全转换辅助（自由函数，避免 orphan rule）
// =====================================================================

pub(crate) fn plugin_info_id(info: &PluginInfo) -> &str {
    if info.id.is_null() {
        return "";
    }
    unsafe { CStr::from_ptr(info.id) }.to_str().unwrap_or("")
}

pub(crate) fn plugin_info_name(info: &PluginInfo) -> &str {
    if info.name.is_null() {
        return "";
    }
    unsafe { CStr::from_ptr(info.name) }.to_str().unwrap_or("")
}

/// 安全读取 MetricInfo.id（CStr → &str）
pub(crate) fn metric_info_id(mi: &MetricInfo) -> &str {
    if mi.id.is_null() {
        return "";
    }
    unsafe { CStr::from_ptr(mi.id) }.to_str().unwrap_or("")
}

/// 安全读取 MetricValue.label（CStr → &str），用于显示
pub(crate) fn metric_label(v: &MetricValue) -> &str {
    if v.label.is_null() {
        return "";
    }
    unsafe { CStr::from_ptr(v.label) }.to_str().unwrap_or("")
}

/// 安全读取 MetricValue.unit（CStr → &str），用于显示
pub(crate) fn metric_unit(v: &MetricValue) -> &str {
    if v.unit.is_null() {
        return "";
    }
    unsafe { CStr::from_ptr(v.unit) }.to_str().unwrap_or("")
}
