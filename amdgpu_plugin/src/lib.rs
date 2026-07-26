// AMD GPU 监控插件 - 通过 ADL（AMD Display Library）采集 AMD 显卡指标
//
// 思路与 nvml_plugin 完全对齐：
//   - 用户态 API（atiadlxx.dll 随 AMD 驱动安装，无需 UAC）
//   - 通过 libloading 动态加载，符号未找到时优雅降级
//   - 严格遵循 plugin_init / plugin_fetch / plugin_shutdown 生命周期
//
// 采集的指标（4 项，对齐 nvml_plugin 中能稳定拿到的子集）：
//   - usage       GPU 使用率（Overdrive5 CurrentActivity.iActivityPercent）
//   - temp        GPU 温度（Overdrive5 Temperature.iTemperature / 1000）
//   - mem_total   总显存（Overdrive5 MemoryInfo.iMemorySize，转 GB）
//   - power       GPU 功耗（Overdrive6 CurrentPower / 100）
//
// 不采集的指标：
//   - mem_used / mem_usage：ADL 老接口不提供"已用显存"，新接口（Overdrive6_VRAMUsage）
//     在不同驱动版本/显卡型号下行为不一致，为避免渲染空单元格，干脆不暴露

// ADL SDK 头文件用 Windows 匈牙利命名（iSize / strUDID 等），
// 结构体字段保留原名以便和 SDK 文档/adl_structures.h 一一对照排查问题
#![allow(non_snake_case)]

use libloading::Library;
use monitor_plugin_abi::{HostApi, MetricInfo, MetricValue, PluginInfo};
use std::sync::Mutex;

pub const ABI_VERSION: u32 = 1;

// ---------------------------------------------------------------------
// 全局状态
// ---------------------------------------------------------------------

/// ADL 初始化后保存：Library 句柄 + 找到的 AMD 适配器索引
struct AmdGpuState {
    _lib: Library,
    adapter_index: i32,
}
unsafe impl Send for AmdGpuState {}
unsafe impl Sync for AmdGpuState {}

static STATE: Mutex<Option<AmdGpuState>> = Mutex::new(None);

/// 采集结果缓存，保证返回的指针存活
static CACHE: Mutex<Option<CachedMetrics>> = Mutex::new(None);
unsafe impl Send for CachedMetrics {}
unsafe impl Sync for CachedMetrics {}

struct CachedMetrics {
    /// 宿主通过 as_ptr() 拿到的裸指针间接读取此 Vec，编译器看不到直接访问故报 dead_code。
    /// 字段必须保留：保持 Vec 所有权，避免返回的裸指针悬空。
    #[allow(dead_code)]
    metrics: Vec<MetricValue>,
}

// 各指标的位掩码（与 METRIC_SETTINGS 索引对齐）
const USAGE: u32 = 0;
const TEMP: u32 = 1;
const MEM_TOTAL: u32 = 2;
const POWER: u32 = 3;

#[inline]
fn has_bit(mask: u32, bit: u32) -> bool {
    mask & (1 << bit) != 0
}

// ---------------------------------------------------------------------
// ADL 类型定义（按 ADL SDK adl_structures.h）
// ---------------------------------------------------------------------

/// ADL 内存分配回调签名
type ADLMainMemoryAllocFn = unsafe extern "C" fn(i32) -> *mut std::ffi::c_void;

/// ADL 函数指针类型
type AdlMainControlCreateFn = unsafe extern "C" fn(ADLMainMemoryAllocFn, i32) -> i32;
type AdlMainControlDestroyFn = unsafe extern "C" fn() -> i32;
type AdlAdapterNumberOfAdaptersGetFn = unsafe extern "C" fn(*mut i32) -> i32;
type AdlAdapterAdapterInfoGetFn = unsafe extern "C" fn(*mut u8, i32) -> i32;
type AdlAdapterActiveGetFn = unsafe extern "C" fn(i32) -> i32;
type AdlOverdrive5CurrentActivityGetFn = unsafe extern "C" fn(i32, *mut ADLPMActivity) -> i32;
type AdlOverdrive5TemperatureGetFn = unsafe extern "C" fn(i32, i32, *mut ADLTemperature) -> i32;
type AdlOverdrive5MemoryInfoGetFn = unsafe extern "C" fn(i32, *mut ADLMemoryInfo) -> i32;
type AdlOverdrive6CurrentPowerGetFn = unsafe extern "C" fn(i32, i32, *mut i32) -> i32;

/// ADL AdapterInfo（Windows 版本，按 ADL SDK adl_structures.h 定义）
/// 总大小约 1320 字节
// 注：不 derive Default——[u8; 256] 在 stable Rust 没有 Default 实现
#[repr(C)]
struct AdapterInfo {
    iSize: i32,
    iAdapterIndex: i32,
    strUDID: [u8; 256],
    iBusNumber: i32,
    iDeviceNumber: i32,
    iFunctionNumber: i32,
    iVendorID: i32,
    strAdapterName: [u8; 256],
    strDisplayName: [u8; 256],
    iPresent: i32,
    iExist: i32,
    strDriverPath: [u8; 256],
    strDriverName: [u8; 256],
    iVendorID2: i32,
}

/// ADL PM Activity（Overdrive5 CurrentActivity）
#[repr(C)]
#[derive(Default)]
struct ADLPMActivity {
    iSize: i32,
    iEngineClock: i32,     // 10 kHz
    iMemoryClock: i32,     // 10 kHz
    iVddc: i32,            // mV
    iActivityPercent: i32, // 0-100
    iCurrentPerformanceLevel: i32,
    iMaximumBusVoltage: i32,
    iMaximumBusCurrent: i32,
    iReserved: i32,
}

/// ADL Temperature（Overdrive5 Temperature）
#[repr(C)]
#[derive(Default)]
struct ADLTemperature {
    iSize: i32,
    iTemperature: i32, // 千分之一度（除以 1000 得到 °C）
}

/// ADL Memory Info（Overdrive5 MemoryInfo）
#[repr(C)]
#[derive(Default)]
struct ADLMemoryInfo {
    iMemorySize: i32,       // bytes
    iMemoryBandwidth: i32,  // MB/s
    iMaximumBandwidth: i32, // MB/s
    iReserved: i32,
}

// ---------------------------------------------------------------------
// ADL 内存分配回调
// ---------------------------------------------------------------------

/// ADL 内部使用的内存分配回调。
/// ADL 不会主动释放这些内存（直到 ADL_Main_Control_Destroy 时由 ADL 自己释放），
/// 但 ADL 内部维护固定大小的缓存，每次 Main_Control_Create 只分配有限小内存，
/// 即使"不释放"也不会无限增长。
unsafe extern "C" fn adl_alloc(size: i32) -> *mut std::ffi::c_void {
    if size <= 0 {
        return std::ptr::null_mut();
    }
    let layout = match std::alloc::Layout::from_size_align(size as usize, 8) {
        Ok(l) => l,
        Err(_) => return std::ptr::null_mut(),
    };
    unsafe { std::alloc::alloc(layout) as *mut std::ffi::c_void }
}

/// 从 [u8; N] 提取 C 字符串（用于匹配适配器名）
fn cstr_from_bytes(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).to_string()
}

// ---------------------------------------------------------------------
// 导出函数
// ---------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_abi_version() -> u32 {
    ABI_VERSION
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_get_info() -> *const PluginInfo {
    static INFO: PluginInfo = PluginInfo {
        id: c"amd_gpu".as_ptr(),
        name: c"plugin.name".as_ptr(),
        version: c"1.0.0".as_ptr(),
        author: c"Creat.wu".as_ptr(),
        description: c"plugin.description".as_ptr(),
        metric_count: METRIC_SETTINGS.len() as u32,
        metrics: METRIC_SETTINGS.as_ptr(),
    };
    &INFO
}

/// 本插件提供的指标定义（4 项，对齐 nvml_plugin 中 ADL 能稳定支持的子集）
static METRIC_SETTINGS: [MetricInfo; 4] = [
    MetricInfo {
        id: c"usage".as_ptr(),
        name: c"metric.usage.name".as_ptr(),
        description: c"metric.usage.description".as_ptr(),
        enabled: true,
    },
    MetricInfo {
        id: c"temp".as_ptr(),
        name: c"metric.temp.name".as_ptr(),
        description: c"metric.temp.description".as_ptr(),
        enabled: true,
    },
    MetricInfo {
        id: c"mem_total".as_ptr(),
        name: c"metric.mem_total.name".as_ptr(),
        description: c"metric.mem_total.description".as_ptr(),
        enabled: false,
    },
    MetricInfo {
        id: c"power".as_ptr(),
        name: c"metric.power.name".as_ptr(),
        description: c"metric.power.description".as_ptr(),
        enabled: true,
    },
];

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_init(_host: *const HostApi) -> i32 {
    let mut state_guard = STATE.lock().unwrap_or_else(|e| e.into_inner());

    // 已初始化则跳过（理论上不会发生，但做防御）
    if state_guard.is_some() {
        return 1;
    }

    // 1. 加载 atiadlxx.dll（随 AMD 驱动安装，64 位程序用 64 位 DLL）
    //    DLL 缺失 = 系统未安装 AMD 驱动，返回 0（系统不支持，宿主静默跳过）
    let lib = match unsafe { Library::new("atiadlxx.dll") } {
        Ok(l) => l,
        Err(_) => return 0,
    };

    // 2. 获取初始化阶段需要的函数符号
    //    DLL 存在但符号缺失 = 驱动异常/版本不兼容，返回 -1（失败）
    let main_control_create: AdlMainControlCreateFn =
        match unsafe { lib.get(b"ADL_Main_Control_Create\0") } {
            Ok(s) => *s,
            Err(_) => return -1,
        };
    let adapter_number_of_adapters_get: AdlAdapterNumberOfAdaptersGetFn =
        match unsafe { lib.get(b"ADL_Adapter_NumberOfAdapters_Get\0") } {
            Ok(s) => *s,
            Err(_) => return -1,
        };
    let adapter_adapter_info_get: AdlAdapterAdapterInfoGetFn =
        match unsafe { lib.get(b"ADL_Adapter_AdapterInfo_Get\0") } {
            Ok(s) => *s,
            Err(_) => return -1,
        };
    let adapter_active_get: AdlAdapterActiveGetFn =
        match unsafe { lib.get(b"ADL_Adapter_Active_Get\0") } {
            Ok(s) => *s,
            Err(_) => return -1,
        };

    // 3. 初始化 ADL（第二个参数 1 = ADL_TRUE，初始化后枚举适配器）
    //    失败直接返回，不调 Destroy（没 Create 成功不需要 Destroy）
    if unsafe { main_control_create(adl_alloc, 1) } != 0 {
        return -1;
    }

    // 4. 枚举适配器，找第一个活动的 AMD 适配器
    let mut adapter_count: i32 = 0;
    let rc = unsafe { adapter_number_of_adapters_get(&mut adapter_count) };
    if rc != 0 {
        call_destroy(&lib);
        return -1; // ADL 调用失败
    }
    if adapter_count <= 0 {
        call_destroy(&lib);
        return 0; // 系统无 AMD 适配器（静默跳过）
    }

    // AdapterInfo 缓冲区：ADL SDK 推荐多分配一个以防越界
    let buf_size = std::mem::size_of::<AdapterInfo>() * (adapter_count as usize + 1);
    let mut info_buf: Vec<u8> = vec![0u8; buf_size];

    if unsafe { adapter_adapter_info_get(info_buf.as_mut_ptr(), buf_size as i32) } != 0 {
        call_destroy(&lib);
        return -1;
    }

    // 找第一个活动的 AMD 适配器（vendor ID 0x1002 = AMD/ATI）
    // 兜底用名字匹配，避免某些驱动 vendor ID 缺失
    let adapters: &[AdapterInfo] = unsafe {
        std::slice::from_raw_parts(
            info_buf.as_ptr() as *const AdapterInfo,
            adapter_count as usize,
        )
    };
    let mut active_index: i32 = -1;
    for adapter in adapters {
        if unsafe { adapter_active_get(adapter.iAdapterIndex) } != 1 {
            continue;
        }
        let name = cstr_from_bytes(&adapter.strAdapterName).to_lowercase();
        let driver = cstr_from_bytes(&adapter.strDriverName).to_lowercase();
        let is_amd = adapter.iVendorID == 0x1002
            || name.contains("amd")
            || name.contains("radeon")
            || driver.contains("amd")
            || driver.contains("ati");
        if is_amd {
            active_index = adapter.iAdapterIndex;
            break;
        }
    }

    if active_index < 0 {
        call_destroy(&lib);
        return 0; // 无活跃 AMD GPU（静默跳过）
    }

    // 5. 保存状态（fetch 时通过 &Library 重新 get symbol，libloading 已缓存符号查找结果）
    *state_guard = Some(AmdGpuState {
        _lib: lib,
        adapter_index: active_index,
    });

    1
}

/// 调用 ADL_Main_Control_Destroy（如果符号存在），用于 init 失败路径清理
fn call_destroy(lib: &Library) {
    if let Ok(sym) = unsafe { lib.get::<AdlMainControlDestroyFn>(b"ADL_Main_Control_Destroy\0") } {
        unsafe {
            (*sym)();
        }
    }
}

/// 位掩码采集：mask 的 bit i 对应 METRIC_SETTINGS[i]（1=采集，0=跳过）。
/// 各指标独立调用 ADL API，被关闭的项不发起调用，节省开销。
/// 单个指标失败不影响其它指标（fail-soft，返回 0 不如直接跳过该 metric）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_fetch(mask: u32, count_out: *mut u32) -> *const MetricValue {
    if count_out.is_null() {
        return std::ptr::null();
    }

    let state_guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = match state_guard.as_ref() {
        Some(s) => s,
        None => {
            unsafe { *count_out = 0 };
            return std::ptr::null();
        }
    };

    let adapter_index = state.adapter_index;
    let lib = &state._lib;

    let mut metrics: Vec<MetricValue> = Vec::new();

    // bit 0: usage（Overdrive5 CurrentActivity）
    if has_bit(mask, USAGE) {
        if let Ok(sym) = unsafe {
            lib.get::<AdlOverdrive5CurrentActivityGetFn>(b"ADL_Overdrive5_CurrentActivity_Get\0")
        } {
            let fn_ptr = *sym;
            let mut activity = ADLPMActivity {
                iSize: std::mem::size_of::<ADLPMActivity>() as i32,
                ..Default::default()
            };
            if unsafe { fn_ptr(adapter_index, &mut activity) } == 0 {
                // 限制 0-100，避免异常驱动返回越界值
                let usage = activity.iActivityPercent.clamp(0, 100) as f64;
                metrics.push(MetricValue {
                    metric_id: c"usage".as_ptr(),
                    label: c"label.gpu".as_ptr(),
                    value: usage,
                    decimals: 1,
                    unit: c"unit.percent".as_ptr(),
                    level: 0,
                });
            }
        }
    }

    // bit 1: temp（Overdrive5 Temperature，第二个参数 0 = ADL_TEMPERATURE_SENSOR_GPU）
    if has_bit(mask, TEMP) {
        if let Ok(sym) =
            unsafe { lib.get::<AdlOverdrive5TemperatureGetFn>(b"ADL_Overdrive5_Temperature_Get\0") }
        {
            let fn_ptr = *sym;
            let mut temp = ADLTemperature {
                iSize: std::mem::size_of::<ADLTemperature>() as i32,
                ..Default::default()
            };
            if unsafe { fn_ptr(adapter_index, 0, &mut temp) } == 0 {
                let temperature = (temp.iTemperature as f64 / 1000.0).round();
                metrics.push(MetricValue {
                    metric_id: c"temp".as_ptr(),
                    label: c"label.gpu".as_ptr(),
                    value: temperature,
                    decimals: 0,
                    unit: c"unit.celsius".as_ptr(),
                    level: 0,
                });
            }
        }
    }

    // bit 2: mem_total（Overdrive5 MemoryInfo.iMemorySize，转 GB）
    if has_bit(mask, MEM_TOTAL) {
        if let Ok(sym) =
            unsafe { lib.get::<AdlOverdrive5MemoryInfoGetFn>(b"ADL_Overdrive5_MemoryInfo_Get\0") }
        {
            let fn_ptr = *sym;
            let mut mem_info = ADLMemoryInfo::default();
            if unsafe { fn_ptr(adapter_index, &mut mem_info) } == 0 {
                // iMemorySize 是有符号 i32，最大约 2GB——对 4GB/8GB/16GB 显存会溢出
                // 实际 ADL 在 4GB+ 显存上会返回负数或截断，这里用 u32 reinterpret 兜底
                let mem_bytes = (mem_info.iMemorySize as u32) as u64;
                let mem_total = mem_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                metrics.push(MetricValue {
                    metric_id: c"mem_total".as_ptr(),
                    label: c"label.vram_total".as_ptr(),
                    value: mem_total,
                    decimals: 0,
                    unit: c"unit.gb".as_ptr(),
                    level: 0,
                });
            }
        }
    }

    // bit 3: power（Overdrive6 CurrentPower，返回 0.01W 单位）
    // 第二个参数 0 = ADL_OD6_CURRENT_POWER
    if has_bit(mask, POWER) {
        if let Ok(sym) = unsafe {
            lib.get::<AdlOverdrive6CurrentPowerGetFn>(b"ADL_Overdrive6_CurrentPower_Get\0")
        } {
            let fn_ptr = *sym;
            let mut power: i32 = 0;
            if unsafe { fn_ptr(adapter_index, 0, &mut power) } == 0 {
                let power_w = (power as f64 / 100.0).round();
                metrics.push(MetricValue {
                    metric_id: c"power".as_ptr(),
                    label: c"label.gpu".as_ptr(),
                    value: power_w,
                    decimals: 0,
                    unit: c"unit.watt".as_ptr(),
                    level: 0,
                });
            }
        }
    }

    let count = metrics.len() as u32;
    let ptr = metrics.as_ptr();

    // 更新缓存（旧缓存自动 drop，ptr 在 cache_guard 持有期间一直有效）
    let mut cache_guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *cache_guard = Some(CachedMetrics { metrics });

    unsafe { *count_out = count };
    ptr
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_shutdown() {
    let mut state_guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = state_guard.take() {
        // 先调 ADL_Main_Control_Destroy（符号存在时），再 drop Library 卸载 DLL
        call_destroy(&state._lib);
        // Library drop 时自动 FreeLibrary
    }
    // 清缓存
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}
