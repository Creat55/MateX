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

use std::ffi::{c_char, CStr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use tauri::{AppHandle, Manager};

use libloading::{Library, Symbol};

use crate::error::AppError;
use monitor_plugin_abi::{
    HostApi, MetricValue, PluginAbiVersionFn, PluginCollectFn, PluginGetInfoFn, PluginInfo, PluginInitFn, PluginShutdownFn, ABI_VERSION,
};

/// 一个已加载的插件实例。
pub struct PluginHandle {
    /// 动态库句柄（保持 alive 直到 drop）
    #[allow(dead_code)]
    library: Library,
    /// 插件元信息（id、name、version）
    pub info: SafePluginInfo,
    /// collect 函数指针（mask 位掩码 + count_out 输出数量）
    collect_fn: unsafe extern "C" fn(u32, *mut u32) -> *const MetricValue,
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
    pub metric_info_vec: Vec<SafeMetricInfo>,
}

#[derive(Debug, Clone)]
pub struct SafeMetricInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct SafeMetricValue {
    pub metric_id: String,
    pub label: String,
    pub value: f64,
    pub decimals: u32, // 显示小数位 转换成Safe的时候会加入这个字段
    pub unit: String,
    pub level: u32,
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
    //  加载单个 DLL
    // =============================================================
    fn load(resource_dir: &std::path::Path, plugin_name: &str) -> Result<Option<Self>, AppError> {
        let path = Self::plugin_path(resource_dir, plugin_name);
        let library = unsafe { Library::new(&path) }.map_err(|e| {
            // 把 libloading 的真实错误带出来，便于诊断（缺失依赖、架构不匹配等）
            AppError::PluginError(format!("无法加载插件:{} | 原因:{} | 路径:{}", plugin_name, e, path.display()))
        })?;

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

        // 一次性安全转换
        let safe_info = unsafe { convert_plugin_info(raw_info) };

        // abi_version 校验（可选）
        if let Ok(abi_fn) = unsafe { library.get::<PluginAbiVersionFn>(b"plugin_abi_version") } {
            let version = unsafe { abi_fn() };
            if version != ABI_VERSION {
                return Err(AppError::PluginError(format!("插件版本不匹配:{}", plugin_name)));
            }
        }

        // init
        if let Ok(init_fn) = unsafe { library.get::<PluginInitFn>(b"plugin_init") } {
            let host = HostApi { alert: None, log: None, get_config: None, get_timestamp: None };
            let init_ok = unsafe { init_fn(&host) };
            if !init_ok {
                return Err(AppError::PluginError(format!("初始化插件失败:{}", plugin_name)));
            }
        }

        // collect（必须存在）
        let collect_fn_ptr: PluginCollectFn = {
            let sym: Symbol<PluginCollectFn> = unsafe {
                library.get(b"plugin_collect").map_err(|_| AppError::PluginError(format!("插件格式不匹配:{}", plugin_name)))?
            };
            *sym // Symbol 在此 drop，借用结束
        };

        // shutdown（可选）
        let shutdown_fn_ptr: Option<PluginShutdownFn> = unsafe { library.get::<PluginShutdownFn>(b"plugin_shutdown").ok().map(|sym| *sym) };

        Ok(Some(Self {
            library, // 现在可以安全移动
            info: safe_info,
            collect_fn: collect_fn_ptr,
            _shutdown_fn: shutdown_fn_ptr,
            mask: AtomicU32::new(0), // 启动后由 PluginManager::update_masks 写入
        }))
    }

    // =============================================================
    //  获取插件的 MetricInfo 列表（用于检查 enabled 等元数据）。
    // =============================================================
    pub fn metrics_info(&self) -> &Vec<SafeMetricInfo> {
        &self.info.metric_info_vec
    }

    // =============================================================
    //  调用插件采集一次数据。
    //  使用内部缓存的 mask（由 set_mask 写入），避免每秒从 HashMap 重算。
    // =============================================================
    pub fn collect(&self) -> Vec<SafeMetricValue> {
        let mut vec: Vec<SafeMetricValue> = vec![];
        let mask = self.mask.load(Ordering::Relaxed);
        if mask == 0 {
            return vec; // 全部关闭，直接返回空，不调用 DLL
        }
        let mut count: u32 = 0;
        let ptr = unsafe { (self.collect_fn)(mask, &mut count) };
        if !ptr.is_null() && count != 0 {
            for metric_value in unsafe { std::slice::from_raw_parts(ptr, count as usize) } {
                vec.push(convert_metric_value(metric_value));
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

/// 一次性将 FFI 的 PluginInfo 转为 SafePluginInfo
unsafe fn convert_plugin_info(raw: &PluginInfo) -> SafePluginInfo {
    let metrics = if raw.metrics.is_null() || raw.metric_count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(raw.metrics, raw.metric_count as usize) }
            .iter()
            .map(|m| SafeMetricInfo { id: ffi_str(m.id), name: ffi_str(m.name), description: ffi_str(m.description), enabled: m.enabled })
            .collect()
    };

    SafePluginInfo {
        id: ffi_str(raw.id),
        name: ffi_str(raw.name),
        version: ffi_str(raw.version),
        author: ffi_str(raw.author),
        description: ffi_str(raw.description),
        metric_info_vec: metrics,
    }
}

pub fn convert_metric_value(raw_value: &MetricValue) -> SafeMetricValue {
    SafeMetricValue {
        metric_id: unsafe { ffi_str(raw_value.metric_id) },
        label: unsafe { ffi_str(raw_value.label) },
        unit: unsafe { ffi_str(raw_value.unit) },
        decimals: raw_value.decimals,
        value: raw_value.value,
        level: raw_value.level,
    }
}
