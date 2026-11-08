pub mod config;
pub mod error;
pub mod i18n;
pub mod monitor;

mod tray;

use indexmap::IndexMap;
use monitor_plugin_abi::{ABI_VERSION_V2, CONFIG_KIND_SELECT};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tauri::{Manager, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::DialogExt;
use tray::create_tray;
use windows::Win32::Foundation::{BOOL, CloseHandle, GetLastError, HWND, LPARAM, WPARAM, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0};

use windows::core::HSTRING;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, PostMessageW};

use crate::config::{load_settings, save_settings_to_disk, DisplayState, MetricEnabledState, PluginConfigs};
use crate::error::AppError;
use crate::monitor::init_taskbar_monitor;
use crate::monitor::plugin_manager::plugin_handle::SafePluginInfo;
use crate::monitor::plugin_manager::PluginManager;
use crate::monitor::taskbar::engine::Align;

// =====================================================================
//  Tauri Commands
//  ---------------------------------------------------------------------
//  本文件只放 Tauri command 入口 + 仅在本文件内使用的局部结构体。
//  业务结构体集中放在 config.rs / plugin_manager/plugin.rs，避免散落。
//  按功能分组：插件 → metric 开关 → v2 配置 → 对齐 → DisplayState → 自启 → 关于
// =====================================================================

// ===== 插件元信息 + metric 开关 =====

/// 把插件元信息中的展示文案翻译为当前语言。
///
/// 关键约束：配置项 `options` 是插件内部使用的稳定机器标识（如 `off`/`wave`/`spectrum`），
/// 翻译它会破坏插件侧枚举匹配，也会让前端把译文当提交值。因此这里绝不改写 `options`，
/// 译文只写入按下标平行的 `option_labels`；未命中翻译时标签退化为原始值。
fn localize_plugin_info(pid: &str, info: &mut SafePluginInfo) {
    let tr = |s: &str| crate::i18n::translate_with_pipe(pid, s);
    info.name = tr(&info.name);
    info.description = tr(&info.description);
    for m in info.metrics.iter_mut() {
        m.name = tr(&m.name);
        m.description = tr(&m.description);
    }
    for c in info.config_items.iter_mut() {
        c.label = tr(&c.label);
        c.description = tr(&c.description);
        // options 保持原样（value），译文只进 option_labels（label）
        c.option_labels = c.options.iter().map(|o| tr(o)).collect();
    }
}

/// 读取所有插件元信息，把 MetricEnabledState 的开关状态 join 进来。
/// 直接复用 SafePluginInfo（已派生 Serialize），不再造额外的 View 层。
#[tauri::command]
fn get_plugins(
    plugin_manager: State<'_, Arc<PluginManager>>,
    metric_state: State<'_, Mutex<MetricEnabledState>>,
) -> Result<Vec<SafePluginInfo>, AppError> {
    let metric_enable_state = &*metric_state.lock().unwrap();

    let mut plugin_vec = Vec::new();
    for mut info in plugin_manager.plugin_infos() {
        // 元信息来自常驻快照：插件被热卸载后仍然完整可读（名称/指标/配置项都在）。
        let pid = info.id.clone();
        for m in info.metrics.iter_mut() {
            // 把每个 metric 的 enabled 用 settings 中的实际值覆盖
            let key = MetricEnabledState::to_metric_key(&pid, &m.id);
            m.enabled = metric_enable_state.metrics.get(&key).copied().unwrap_or(false);
        }
        // 翻译 i18n key（插件返回的是 key，不是显示文本）
        localize_plugin_info(&pid, &mut info);
        plugin_vec.push(info);
    }
    Ok(plugin_vec)
}

/// 一次性迁移历史上被误存为译文的 SELECT 配置值。
///
/// 修复前宿主把 `options` 原地翻译后交给前端，用户保存下来的可能是「频谱」这类译文，
/// 与新选项的机器值不匹配，下拉会显示空白。这里只处理 SELECT 项：值既不在 `options` 中，
/// 又能在当前语言或其它语言的选项标签里唯一命中同一个选项时，改写成该机器值。
/// 命中多个选项（标签重复）或完全无法命中时保留原值，宁可不猜也不误改。
fn migrate_select_config_values(cfg: &mut PluginConfigs, infos: &[SafePluginInfo]) -> bool {
    let mut changed = false;
    for info in infos {
        let Some(saved) = cfg.plugins.get_mut(&info.id) else { continue };
        for item in &info.config_items {
            if item.kind != CONFIG_KIND_SELECT || item.options.is_empty() {
                continue;
            }
            let Some(value) = saved.get(&item.key) else { continue };
            let value = value.clone();
            // 已是机器值，无需迁移
            if item.options.iter().any(|o| o == &value) {
                continue;
            }
            let hits: Vec<&String> = item.options.iter().filter(|o| option_matches_label(&info.id, o, &value)).collect();
            if hits.len() == 1 {
                saved.insert(item.key.clone(), hits[0].clone());
                changed = true;
            }
        }
    }
    changed
}

/// `value` 是否等于选项 `opt` 在任一已加载语言下的标签（含当前语言）。
fn option_matches_label(pid: &str, opt: &str, value: &str) -> bool {
    if crate::i18n::translate_with_pipe(pid, opt) == value {
        return true;
    }
    crate::i18n::I18nManager::available_locales().iter().any(|locale| {
        crate::i18n::I18nManager::get_translations(locale)
            .get(pid)
            .and_then(|m| m.get(opt))
            .is_some_and(|label| label == value)
    })
}

/// 返回插件加载阶段收集到的错误信息（供前端弹窗展示）
/// 用主动 invoke 查询，避免依赖事件监听时序（setup 阶段 emit 时前端可能还没注册 listener）
#[tauri::command]
fn get_plugin_load_errors(plugin_manager: State<'_, Arc<PluginManager>>) -> Vec<String> {
    plugin_manager.load_errors()
}

/// 整体读 metric 开关（含渲染顺序——key 的顺序即渲染顺序）
#[tauri::command]
fn get_metric_enabled(metric_state: State<'_, Mutex<MetricEnabledState>>) -> Result<IndexMap<String, bool>, AppError> {
    Ok(metric_state.lock().unwrap().metrics.clone())
}

/// 前端提交全部修改：整体替换 metrics（含顺序），重算 mask + order_index，落盘
#[tauri::command]
fn set_metric_enabled(
    app: tauri::AppHandle,
    metric_state: State<'_, Mutex<MetricEnabledState>>,
    plugin_manager: State<'_, Arc<PluginManager>>,
    metrics: IndexMap<String, bool>,
) -> Result<(), AppError> {
    let mut state = metric_state.lock().unwrap();
    state.metrics = metrics;
    // 重算掩码并按状态机触发加载/卸载（全关 → 后台卸载释放 DLL；重新开启 → 后台加载），
    // 同时刷新渲染顺序索引与 v3 输入分发表。
    plugin_manager.apply_metric_state(&state.metrics);
    plugin_manager.update_order(&state.metrics);
    drop(state);
    save_settings_to_disk(&app)?;
    // metric 开关变化会改变 cells 数量 → 窗口宽度需调整，立即触发 reposition
    // （不等 500ms 定时器，避免视觉延迟）
    crate::monitor::taskbar::engine::scheduler::invalidate_layout();
    Ok(())
}

// =====================================================================
//  v2 插件配置相关命令（前端"插件配置"页用）
// =====================================================================

/// 读取所有 v2 插件的当前配置值：plugin_id → (config_key → value)
/// 未在 settings.json 中显式保存的插件/键不会出现在返回值中，前端应回退到 default_value。
#[tauri::command]
fn get_plugin_configs(plugin_configs: State<'_, Mutex<PluginConfigs>>) -> Result<IndexMap<String, IndexMap<String, String>>, AppError> {
    Ok(plugin_configs.lock().unwrap().plugins.clone())
}

/// 修改某个插件的某个配置项：更新 managed state → 推送给插件 → 落盘。
/// 推送给插件后，插件下次 collect 即可使用新值（插件自行缓存）。
#[tauri::command]
fn set_plugin_config(
    app: tauri::AppHandle,
    plugin_configs: State<'_, Mutex<PluginConfigs>>,
    plugin_manager: State<'_, Arc<PluginManager>>,
    plugin_id: String,
    key: String,
    value: String,
) -> Result<(), AppError> {
    // 1. 更新 managed state
    {
        let mut cfg = plugin_configs.lock().unwrap();
        cfg.plugins.entry(plugin_id.clone()).or_default().insert(key.clone(), value.clone());
    }
    // 2. 推送给插件（插件未加载时不推送——配置已落盘，热插拔重新加载后会补推；
    //    找不到插件或不支持 config_update 时同样静默忽略）
    plugin_manager.push_config(&plugin_id, &key, &value);
    // 3. 落盘（锁已释放）
    save_settings_to_disk(&app)?;
    Ok(())
}

// =====================================================================
//  v2 插件文字对齐命令（宿主维护，不传给插件）
//  对齐值合并存在 PluginConfigs 里（key = "plugin_alignments"），不再单独 state。
//  API 层用 bool（align_left），存储层用 "left"/"right" 字符串，由 PluginConfigs 转换。
// =====================================================================

/// 读取所有 v2 插件的对齐配置：plugin_id → align_left（true=左, false=右）
#[tauri::command]
fn get_plugin_alignments(
    plugin_configs: State<'_, Mutex<PluginConfigs>>,
    plugin_manager: State<'_, Arc<PluginManager>>,
) -> Result<IndexMap<String, String>, AppError> {
    let cfg = plugin_configs.lock().unwrap();
    let mut map = IndexMap::new();
    // 快照里带 ABI 版本，插件被卸载后这里依然能正确列出 v2 插件。
    for pid in plugin_manager.plugin_ids() {
        // 只返回 v2 插件（v1 无对齐概念）
        if plugin_manager.abi_version_of(&pid) == Some(ABI_VERSION_V2) {
            let align_str = match cfg.alignment_of(&pid) {
                Align::Left => "left",
                Align::Center => "center",
                Align::Right => "right",
            };
            map.insert(pid.to_string(), align_str.to_string());
        }
    }
    Ok(map)
}

/// 设置某个 v2 插件的文字对齐方式：写入 PluginConfigs → 更新 PluginManager 缓存 → 落盘。
/// 下一帧 collect 时自动生效，painter 根据 align 调整文本位置。
#[tauri::command]
fn set_plugin_alignment(
    app: tauri::AppHandle,
    plugin_configs: State<'_, Mutex<PluginConfigs>>,
    plugin_manager: State<'_, Arc<PluginManager>>,
    plugin_id: String,
    align: String,
) -> Result<(), AppError> {
    let align_val = match align.as_str() {
        "left" => Align::Left,
        "center" => Align::Center,
        _ => Align::Right,
    };
    {
        let mut cfg = plugin_configs.lock().unwrap();
        cfg.set_alignment(&plugin_id, align_val);
    }
    // 锁释放后再读一次给 update_alignments（避免重入死锁）
    let cfg_snapshot = plugin_configs.lock().unwrap().clone();
    plugin_manager.update_alignments(&cfg_snapshot);
    save_settings_to_disk(&app)?;
    Ok(())
}

// =====================================================================
//  DisplayState 相关命令（前端"窗口调整"页用）
// =====================================================================

/// 读取当前 DisplayState（窗口/单元格/字体/颜色等所有显示参数）
#[tauri::command]
fn get_display_state(display_state: State<'_, Mutex<DisplayState>>) -> Result<DisplayState, AppError> {
    Ok(display_state.lock().unwrap().clone())
}

/// 写入完整 DisplayState：更新 managed state → 落盘 → 同步 taskbar 全局参数
/// → PostMessage 通知 monitor 线程更新 renderer + 重新定位 + 重绘。
/// 注意：tray_gap / tray_fallback_offset 不在 DisplayState 里，
#[tauri::command]
fn set_display_state(
    app: tauri::AppHandle,
    display_state: State<'_, Mutex<DisplayState>>,
    new_state: DisplayState,
) -> Result<(), AppError> {
    // 1. 更新 managed state
    {
        let mut s = display_state.lock().unwrap();
        *s = new_state.clone();
    }
    // 2. 落盘（锁已释放，避免重入死锁）
    save_settings_to_disk(&app)?;

    // 3. 同步更新 taskbar 全局参数（影响 compute_taskbar_total_window_width / compute_position）
    let mut p = monitor::taskbar::current_params();
    p.window_height_offset = new_state.window_height_offset;
    p.window_x_offset = new_state.window_x_offset;
    p.window_y_offset = new_state.window_y_offset;
    p.cell_width = new_state.cell_width as i32;
    p.cell_gap_x = new_state.cell_gap_x as i32;
    p.position_mode = monitor::taskbar::PositionMode::from_str(&new_state.position_mode);
    monitor::taskbar::set_params(p);
    // 4. 清空位置缓存由 GeometryManager.sync_from_global() 在 WM_DISPLAY_CHANGED 时完成

    // 5. PostMessage 通知 monitor 线程：DisplayState 已变，更新 renderer + 重绘
    let hwnd_raw = monitor::MONITOR_HWND.load(Ordering::Relaxed);
    if hwnd_raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(hwnd_raw), monitor::wm::WM_DISPLAY_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
    Ok(())
}

// =====================================================================
//  开机自启相关命令（前端"关于"页用）
// =====================================================================

/// 查询开机自启是否已启用
#[tauri::command]
fn get_autostart_enabled(app: tauri::AppHandle) -> Result<bool, AppError> {
    Ok(app.autolaunch().is_enabled().unwrap_or(false))
}

/// 启用/禁用开机自启
#[tauri::command]
fn set_autostart_enabled(app: tauri::AppHandle, enabled: bool) -> Result<(), AppError> {
    let manager = app.autolaunch();
    if enabled {
        manager.enable().map_err(|e| AppError::BusinessLogic(e.to_string()))?;
    } else {
        manager.disable().map_err(|e| AppError::BusinessLogic(e.to_string()))?;
    }
    Ok(())
}

// =====================================================================
//  应用信息相关命令（前端"关于"页用）
// =====================================================================

/// 前端友好的应用信息结构。仅在 lib.rs 的 get_app_info 命令内使用，不外暴露。
#[derive(serde::Serialize)]
struct AppInfo {
    name: String,
    version: String,
    identifier: String,
    description: String,
    authors: String,
}

/// 返回应用关于信息（名称/版本/标识符/描述/作者）
#[tauri::command]
fn get_app_info(app: tauri::AppHandle) -> AppInfo {
    let pkg = app.package_info();
    AppInfo {
        name: pkg.name.to_string(),
        version: pkg.version.to_string(),
        identifier: app.config().identifier.clone(),
        description: pkg.description.to_string(),
        authors: pkg.authors.to_string(),
    }
}

/// 让rust在资源管理器中打开用户配置文件 settings.json 所在目录。
#[tauri::command]
fn open_config_dir(app: tauri::AppHandle) -> Result<(), AppError> {
    let config_path = crate::config::get_config_path(&app)?;
    let dir = config_path.parent().ok_or_else(|| AppError::BusinessLogic(t!("error.config_dir")))?;
    std::process::Command::new("explorer.exe").arg(dir).spawn().map_err(|e| AppError::BusinessLogic(t!("error.open_dir_failed", e)))?;
    Ok(())
}

// =====================================================================
//  多语言相关命令（前端语言切换 + 翻译加载）
// =====================================================================

/// 查询当前界面语言（小写 locale，如 "zh-cn"）
///
/// Tauri 2 中前端 WebView 可能在 setup 完成前就加载并调用 invoke 命令。
/// 此时 current_locale 可能还是空字符串（set_locale 尚未执行）。
/// 返回空字符串会导致前端回退到 en-us，出现"后端中文、前端英文"的不一致。
/// 这里与 t! 宏的降级链保持一致：current_locale 为空时返回 system_locale。
#[tauri::command]
fn get_language() -> String {
    let locale = crate::i18n::I18nManager::current_locale();
    if locale.is_empty() {
        crate::i18n::I18nManager::system_locale().to_string()
    } else {
        locale
    }
}

/// 切换界面语言：更新 I18nManager → 落盘 settings.json
/// 前端切换后需自行重新调用 get_i18n_translations 刷新 vue-i18n 消息表
#[tauri::command]
fn set_language(app: tauri::AppHandle, locale: String) -> Result<(), AppError> {
    crate::i18n::I18nManager::instance().set_locale(&locale);
    crate::config::save_settings_to_disk(&app)?;
    Ok(())
}

/// 获取指定 locale 下所有插件的翻译（含降级），供前端 vue-i18n 加载。
/// 返回：plugin_name → (flat_key → value)
#[tauri::command]
fn get_i18n_translations(locale: String) -> std::collections::HashMap<String, std::collections::HashMap<String, String>> {
    crate::i18n::I18nManager::get_translations(&locale)
}

/// 获取语言选择器所需数据：可用 locale 列表 + 系统语言。
///
/// locales: 遍历 lang/ 目录得到的所有 locale（去重排序）
/// system_locale: 操作系统语言（首次启动时作为默认值）
#[tauri::command]
fn get_locale_options() -> std::collections::HashMap<String, serde_json::Value> {
    let mut result = std::collections::HashMap::new();
    result.insert(
        "locales".to_string(),
        serde_json::Value::Array(
            crate::i18n::I18nManager::available_locales()
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        ),
    );
    result.insert(
        "system_locale".to_string(),
        serde_json::Value::String(crate::i18n::I18nManager::system_locale().to_string()),
    );
    result
}

// =====================================================================
//  单实例保护
//  ---------------------------------------------------------------------
//  用具名内核对象做进程级互斥：
//  - 第一个实例持有 Local\MateInfinity.SingleInstance 互斥量，并创建激活事件；
//  - 后续实例检测到 ERROR_ALREADY_EXISTS 后，先 SetEvent 唤醒已有实例，
//    再静默退出（此时 Tauri 尚未初始化，不会创建 WebView / 监控窗口）；
//  - 已有实例的监听线程收到事件后把设置窗口提到前台，提示"已在运行"。
//  - 升级过渡：新版同时占用旧名 Local\Mate8.SingleInstance；旧版仍在运行时
//    新版唤醒其旧事件后退出，新版运行时旧版 exe 也不会再起第二个实例。
//  命名空间用 Local\（每登录会话唯一），不要求管理员权限。
// =====================================================================

/// 互斥量名（进程存活期间句柄不关闭，名字存在即代表已有实例）
fn single_instance_mutex_name() -> windows::core::PCWSTR {
    windows::core::w!("Local\\MateInfinity.SingleInstance")
}

/// 激活事件名：重复启动时用来唤醒第一个实例
fn single_instance_event_name() -> windows::core::PCWSTR {
    windows::core::w!("Local\\MateInfinity.SingleInstance.Activate")
}

/// 旧版（crate 名 mate8 时代）互斥量名，仅用于升级过渡期的双实例防护。
fn legacy_single_instance_mutex_name() -> windows::core::PCWSTR {
    windows::core::w!("Local\\Mate8.SingleInstance")
}

/// 旧版激活事件名：旧实例只监听这个名字。
fn legacy_single_instance_event_name() -> windows::core::PCWSTR {
    windows::core::w!("Local\\Mate8.SingleInstance.Activate")
}

/// 单实例检查结果。
/// Unavailable 表示内核对象创建失败（例如异常环境），此时降级为不保护启动，避免应用完全无法打开。
enum SingleInstanceState {
    Primary(SingleInstance),
    AlreadyRunning,
    Unavailable,
}

/// 第一个实例持有的内核对象句柄，run() 期间一直存活。
struct SingleInstance {
    _mutex: HANDLE,
    /// 旧名互斥量：新版运行期间持有，令旧版 exe 的逻辑判定"已有实例"并退出。
    _legacy_mutex: Option<HANDLE>,
    activate_event: HANDLE,
}

/// 尝试成为唯一实例。
fn acquire_single_instance() -> SingleInstanceState {
    unsafe {
        let mutex = match CreateMutexW(None, BOOL(0), single_instance_mutex_name()) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[single-instance] CreateMutexW 失败，跳过单实例保护: {e}");
                return SingleInstanceState::Unavailable;
            }
        };
        // CreateMutexW 成功但同名对象已存在时，LastError 为 ERROR_ALREADY_EXISTS
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(mutex);
            return SingleInstanceState::AlreadyRunning;
        }
        // 升级过渡：尝试占用旧名互斥量。
        //   - 旧名已存在 → 旧版实例仍在运行：唤醒它的旧事件后退出；
        //   - 旧名不存在 → 本实例持有旧名句柄，旧版 exe 后续启动会被判定为重复实例。
        let mut legacy_mutex = None;
        match CreateMutexW(None, BOOL(0), legacy_single_instance_mutex_name()) {
            Ok(h) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(h);
                    signal_event(legacy_single_instance_event_name());
                    let _ = CloseHandle(mutex);
                    return SingleInstanceState::AlreadyRunning;
                }
                legacy_mutex = Some(h);
            }
            Err(e) => {
                // 旧名占用失败不影响主互斥量保护，仅记录后继续
                eprintln!("[single-instance] 旧名互斥量创建失败，跳过旧版兼容检查: {e}");
            }
        }
        let activate_event = match CreateEventW(None, BOOL(0), BOOL(0), single_instance_event_name()) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[single-instance] CreateEventW 失败，跳过单实例保护: {e}");
                let _ = CloseHandle(mutex);
                return SingleInstanceState::Unavailable;
            }
        };
        SingleInstanceState::Primary(SingleInstance {
            _mutex: mutex,
            _legacy_mutex: legacy_mutex,
            activate_event,
        })
    }
}

/// 向指定事件名发送一次激活信号（事件不存在时静默忽略）。
unsafe fn signal_event(name: windows::core::PCWSTR) {
    if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, BOOL(0), name) {
        let _ = SetEvent(event);
        let _ = CloseHandle(event);
    }
}

/// 通知已有实例"用户又点了一次"，然后由调用方退出。
fn activate_existing_instance() {
    unsafe {
        signal_event(single_instance_event_name());
    }
}

/// 已有实例的监听线程：每收到一次激活事件，就把设置窗口显示到前台。
fn spawn_single_instance_listener(app: tauri::AppHandle, event: HANDLE) {
    std::thread::spawn(move || unsafe {
        loop {
            if WaitForSingleObject(event, INFINITE) == WAIT_OBJECT_0 {
                let app_handle = app.clone();
                // 托盘/窗口操作必须在主线程执行
                let _ = app.run_on_main_thread(move || tray::show_main_window(&app_handle));
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 单实例检查必须在 Tauri 初始化之前：重复启动不创建任何窗口或插件实例。
    let instance = match acquire_single_instance() {
        SingleInstanceState::Primary(guard) => Some(guard),
        SingleInstanceState::AlreadyRunning => {
            activate_existing_instance();
            std::process::exit(0);
        }
        SingleInstanceState::Unavailable => None,
    };
    let activate_event = instance.as_ref().map(|guard| guard.activate_event);

    let result = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init()) // ⚠️必须先注册 dialog 插件，这样可以第一时间弹出错误提示，以免漏下
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None, // 无额外启动参数
        ))
        .setup(move |app| {
            // 单实例激活监听：重复双击 exe 时把已有实例的设置窗口提到前台
            if let Some(event) = activate_event {
                spawn_single_instance_listener(app.handle().clone(), event);
            }

            let app_handle = app.handle();
            let mut persistence_settings = load_settings(app_handle);

            // ===== i18n 初始化（必须在所有可能显示文本的组件之前）=====
            // 加载 lang/ 目录下所有插件的语言文件
            if let Some(lang_dir) = i18n::find_lang_dir(app_handle) {
                i18n::I18nManager::instance().load_all(&lang_dir);
            }
            // 确定语言：settings 有值就用，否则首次启动用系统语言（均经过标准化）
            let raw_locale = if persistence_settings.language.is_empty() {
                i18n::I18nManager::system_locale().to_string()
            } else {
                persistence_settings.language.clone()
            };
            let locale = i18n::normalize_locale(&raw_locale);
            let needs_save_language = persistence_settings.language != locale;
            persistence_settings.language = locale.clone();
            i18n::I18nManager::instance().set_locale(&locale);

            // 首次启动检测：position_mode
            let needs_save = persistence_settings.display.position_mode.is_empty();
            if needs_save {
                let mode = monitor::taskbar::detect_initial_position_mode();
                persistence_settings.display.position_mode = match mode {
                    monitor::taskbar::PositionMode::Icons => "icons",
                    monitor::taskbar::PositionMode::Tray => "tray",
                }
                .to_string();
            }

            app.manage(Mutex::new(persistence_settings.display));
            app.manage(Mutex::new(persistence_settings.metric));
            app.manage(Mutex::new(persistence_settings.plugin_configs));

            // 首次检测后立即落盘（position_mode / language 首次写入）
            if needs_save || needs_save_language {
                let _ = save_settings_to_disk(app_handle);
            }

            // 创建托盘
            create_tray(app)?;

            // 初始化 plugin_manager 并作为 managed state 暴露给 commands
            let plugin_manager = match PluginManager::new(app_handle) {
                Ok(pm) => Arc::new(pm),
                Err(e) => {
                    // 弹出一个系统级的原生错误弹窗 (阻塞式)
                    app_handle
                        .dialog()
                        .message(t!("dialog.plugin_init_failed", e))
                        .title(t!("dialog.fatal_title"))
                        .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                        .blocking_show();
                    std::process::exit(1); // 强行杀死整个进程
                }
            };
            app.manage(plugin_manager.clone());

            // 一次性迁移：修复前落盘的 SELECT 值可能是译文（如「频谱」），
            // 这里在插件元信息可用后改写回机器值并落盘；随后的 push_all_configs
            // 推送的就是迁移后的值，插件无需再靠标签兜底。
            {
                let infos = plugin_manager.plugin_infos();
                let cfg_state = app_handle.state::<Mutex<PluginConfigs>>();
                let migrated = {
                    let mut cfg = cfg_state.lock().unwrap();
                    migrate_select_config_values(&mut cfg, &infos)
                };
                if migrated {
                    let _ = save_settings_to_disk(app_handle);
                }
            }

            // 启动时把已保存的 v2 插件配置推送给插件（插件 init 阶段没拿到配置，
            // 这里补推一次，让插件 collect 时能用上用户上次设置的值）。
            // plugin_alignments 是宿主维护的特殊 key，push_all_configs 内部会跳过。
            // 先快照再推送，避免在配置锁内调用插件。
            {
                let cfg_state = app_handle.state::<Mutex<PluginConfigs>>();
                let cfg_snapshot = cfg_state.lock().unwrap().clone();
                plugin_manager.push_all_configs(&cfg_snapshot);
            }

            // 启动monitor线程
            let app_handle_for_monitor_thread = app_handle.clone();
            std::thread::spawn(move || {
                if let Err(e) = init_taskbar_monitor(&app_handle_for_monitor_thread, plugin_manager) {
                    // 子线程死了
                    app_handle_for_monitor_thread
                        .dialog()
                        .message(t!("dialog.monitor_failed", e))
                        .title(t!("dialog.crash_title"))
                        .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                        .blocking_show();
                    std::process::exit(1);
                }
            });
            Ok(())
        })
        // 主窗口 close 拦截：点 X 改为隐藏，进程驻留托盘
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_plugins,
            get_plugin_load_errors,
            get_metric_enabled,
            set_metric_enabled,
            get_plugin_configs,
            set_plugin_config,
            get_plugin_alignments,
            set_plugin_alignment,
            get_display_state,
            set_display_state,
            get_autostart_enabled,
            set_autostart_enabled,
            get_app_info,
            open_config_dir,
            get_language,
            set_language,
            get_i18n_translations,
            get_locale_options
        ])
        .run(tauri::generate_context!());

    // 启动失败不要直接 panic：记录原因（stderr + exe 同目录 crash.log，release 无控制台时
    // 也能事后排查），并弹系统原生对话框告知用户，最后以非零码退出。
    // 此时 Tauri 尚未进入事件循环，dialog 插件不可用，因此直接用 Win32 MessageBoxW。
    if let Err(e) = result {
        let msg = format!("应用启动失败: {e}");
        eprintln!("[app] {}", msg);
        if let Ok(mut path) = std::env::current_exe() {
            path.pop();
            path.push("crash.log");
            let _ = std::fs::write(path, &msg);
        }
        unsafe {
            let title = HSTRING::from(t!("dialog.fatal_title"));
            let text = HSTRING::from(msg);
            MessageBoxW(None, &text, &title, MB_OK | MB_ICONERROR);
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{localize_plugin_info, migrate_select_config_values};
    use crate::config::PluginConfigs;
    use crate::monitor::plugin_manager::plugin_handle::{SafeConfigItem, SafePluginInfo};
    use indexmap::IndexMap;

    /// 用例都操作 I18n 全局单例，串行执行避免语言互相干扰。
    static I18N_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lang_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../lang")
    }

    fn music_player_info() -> SafePluginInfo {
        SafePluginInfo {
            id: "music_player".to_string(),
            name: "plugin.name".to_string(),
            version: "0.1.1".to_string(),
            author: "Creat.Wu".to_string(),
            description: "plugin.description".to_string(),
            abi_version: 3,
            metrics: Vec::new(),
            config_items: vec![SafeConfigItem {
                key: "show_oscilloscope".to_string(),
                label: "config.show_oscilloscope.label".to_string(),
                kind: 2,
                default_value: "wave".to_string(),
                options: vec!["off".to_string(), "wave".to_string(), "spectrum".to_string()],
                option_labels: Vec::new(),
                description: "config.show_oscilloscope.description".to_string(),
            }],
            input_mask: 0,
            display_mode: 0,
        }
    }

    /// SELECT 的 value 必须保持机器标识；译文只进 option_labels。
    /// 同时模拟"已保存值跨语言切换不变且仍能配对"。
    #[test]
    fn select_options_keep_machine_values_and_labels_follow_locale() {
        let _guard = I18N_TEST_LOCK.lock().unwrap();
        let i18n = crate::i18n::I18nManager::instance();
        i18n.load_all(&lang_dir());

        i18n.set_locale("zh-cn");
        let mut info = music_player_info();
        localize_plugin_info("music_player", &mut info);
        let item = &info.config_items[0];
        assert_eq!(item.options, ["off", "wave", "spectrum"]);
        assert_eq!(item.option_labels, ["关闭", "波形", "频谱"]);

        // 已保存的值（机器标识）不随语言切换改变，且始终能在 options 中找到
        let saved = "wave";
        i18n.set_locale("en-us");
        localize_plugin_info("music_player", &mut info);
        let item = &info.config_items[0];
        assert_eq!(item.options, ["off", "wave", "spectrum"]);
        assert_eq!(item.option_labels, ["Off", "Wave", "Spectrum"]);
        assert!(item.options.iter().any(|o| o.as_str() == saved));
    }

    /// 旧译文值迁移：只处理 SELECT，能唯一反解才改写，其余保留原值。
    #[test]
    fn migrate_legacy_translated_select_values() {
        let _guard = I18N_TEST_LOCK.lock().unwrap();
        let i18n = crate::i18n::I18nManager::instance();
        i18n.load_all(&lang_dir());
        i18n.set_locale("zh-cn");

        let info = music_player_info();
        let mut cfg = PluginConfigs::default();
        let mut saved = IndexMap::new();
        saved.insert("show_oscilloscope".to_string(), "频谱".to_string());
        cfg.plugins.insert("music_player".to_string(), saved);

        assert!(migrate_select_config_values(&mut cfg, std::slice::from_ref(&info)));
        assert_eq!(cfg.plugins["music_player"]["show_oscilloscope"], "spectrum");

        // 当前语言是 zh-cn，但保存值来自其它语言标签（en-us 的 "Wave"）也能反解
        cfg.plugins.get_mut("music_player").unwrap().insert("show_oscilloscope".to_string(), "Wave".to_string());
        assert!(migrate_select_config_values(&mut cfg, std::slice::from_ref(&info)));
        assert_eq!(cfg.plugins["music_player"]["show_oscilloscope"], "wave");

        // 已是机器值：不改写，也不报告变更
        cfg.plugins.get_mut("music_player").unwrap().insert("show_oscilloscope".to_string(), "off".to_string());
        assert!(!migrate_select_config_values(&mut cfg, std::slice::from_ref(&info)));
        assert_eq!(cfg.plugins["music_player"]["show_oscilloscope"], "off");

        // 无法判定（完全不匹配）：保留原值
        cfg.plugins.get_mut("music_player").unwrap().insert("show_oscilloscope".to_string(), "自定义".to_string());
        assert!(!migrate_select_config_values(&mut cfg, std::slice::from_ref(&info)));
        assert_eq!(cfg.plugins["music_player"]["show_oscilloscope"], "自定义");

        // 标签重复导致命中多个选项：同样保留原值，不猜测
        let mut ambiguous = info.clone();
        ambiguous.config_items[0].options = vec!["wave".to_string(), "wave".to_string()];
        cfg.plugins.get_mut("music_player").unwrap().insert("show_oscilloscope".to_string(), "波形".to_string());
        assert!(!migrate_select_config_values(&mut cfg, std::slice::from_ref(&ambiguous)));
        assert_eq!(cfg.plugins["music_player"]["show_oscilloscope"], "波形");

        // 非 SELECT 项不受影响
        let mut text_info = info.clone();
        text_info.config_items[0].kind = 0;
        cfg.plugins.get_mut("music_player").unwrap().insert("show_oscilloscope".to_string(), "频谱".to_string());
        assert!(!migrate_select_config_values(&mut cfg, std::slice::from_ref(&text_info)));
        assert_eq!(cfg.plugins["music_player"]["show_oscilloscope"], "频谱");
    }
}
