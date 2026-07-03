pub mod config;
pub mod error;
pub mod monitor;

mod tray;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::DialogExt;
use tray::create_tray;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, PostMessageW};

// VK_LBUTTON = 0x01（左鼠标键），windows 0.57 中是 VIRTUAL_KEY 结构体，
// 这里直接用裸 i32 值传给 GetAsyncKeyState 更简洁。
const VK_LBUTTON: i32 = 0x01;

use crate::config::{load_settings, save_settings_to_disk, DisplayState, MetricEnabledState, PluginAlignments, PluginConfigs};
use crate::error::AppError;
use crate::monitor::init_taskbar_monitor;
use crate::monitor::plugin_manager::PluginManager;
use crate::monitor::plugin_manager::plugin::SafeConfigItem;

#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

// ===== 桌宠鼠标穿透：Rust 后台巡逻犬 + AABB 碰撞盒 =====
//
// 原理：前端 setIgnoreCursorEvents(true) 后会收不到事件，无法检测鼠标移回。
// 改为 Rust 后端主动轮询全局鼠标坐标（Win32 GetCursorPos + ScreenToClient），
// 与前端上报的桌宠矩形做 AABB 碰撞：
//   鼠标在桌宠矩形内 → setIgnoreCursorEvents(false) 接收点击
//   鼠标在桌宠矩形外 → setIgnoreCursorEvents(true) 穿透到桌面
//
// 坐标系对齐（关键）：
//   - 前端上报：逻辑像素，相对窗口客户区左上角（Canvas 坐标）
//   - Win32 GetCursorPos：物理像素，屏幕全局坐标
//   - ScreenToClient：物理像素，相对窗口客户区左上角
//   - 转换：逻辑 × scale_factor = 物理，两者对齐后做 AABB

/// 前端上报的桌宠矩形（逻辑像素，相对 pet 窗口客户区）+ 拖拽标志
/// 拖拽中禁止穿透切换，否则窗口会从鼠标下"滑走"
struct PetBounds(Mutex<(f64, f64, f64, f64, bool)>); // x, y, w, h, dragging

#[tauri::command]
fn update_pet_bounds(x: f64, y: f64, width: f64, height: f64, dragging: bool, state: State<PetBounds>) {
    let mut b = state.0.lock().unwrap();
    *b = (x, y, width, height, dragging);
}

/// 前端友好的插件结构（含每个 metric 的开关快照 + v2 配置项定义）
#[derive(serde::Serialize)]
struct PluginView {
    id: String,
    name: String,
    version: String,
    author: String,
    description: String,
    abi_version: u32,
    metrics: Vec<MetricView>,
    /// v2 插件的配置项 schema（v1 插件为空数组）
    config_items: Vec<ConfigItemView>,
}

#[derive(serde::Serialize)]
struct MetricView {
    id: String,
    name: String,
    description: String,
    enabled: bool,
}

#[derive(serde::Serialize)]
struct ConfigItemView {
    key: String,
    label: String,
    kind: u32, // 0=text, 1=number, 2=select
    default_value: String,
    options: Vec<String>,
    description: String,
}

impl From<&SafeConfigItem> for ConfigItemView {
    fn from(c: &SafeConfigItem) -> Self {
        Self {
            key: c.key.clone(),
            label: c.label.clone(),
            kind: c.kind,
            default_value: c.default_value.clone(),
            options: c.options.clone(),
            description: c.description.clone(),
        }
    }
}

/// 读取所有插件元信息，把 MetricEnabledState 的开关状态 join 进来
#[tauri::command]
fn get_plugins(
    plugin_manager: State<'_, Arc<PluginManager>>,
    metric_state: State<'_, Mutex<MetricEnabledState>>,
) -> Result<Vec<PluginView>, AppError> {
    let metric_enable_state = &*metric_state.lock().unwrap();

    let mut plugin_vec = Vec::new();
    for plugin in plugin_manager.all_plugins() {
        let metrics = plugin
            .metrics_info()
            .iter()
            .map(|m| {
                let key = MetricEnabledState::to_metric_key(&plugin.info.id, &m.id);
                let enabled = metric_enable_state.metrics.get(&key).copied().unwrap_or(false);
                MetricView { id: m.id.clone(), name: m.name.clone(), description: m.description.clone(), enabled }
            })
            .collect();
        let config_items: Vec<ConfigItemView> = plugin
            .info
            .config_items
            .iter()
            .map(ConfigItemView::from)
            .collect();
        plugin_vec.push(PluginView {
            id: plugin.info.id.clone(),
            name: plugin.info.name.clone(),
            version: plugin.info.version.clone(),
            author: plugin.info.author.clone(),
            description: plugin.info.description.clone(),
            abi_version: plugin.info.abi_version,
            metrics,
            config_items,
        });
    }
    Ok(plugin_vec)
}

/// 返回插件加载阶段收集到的错误信息（供前端弹窗展示）
/// 用主动 invoke 查询，避免依赖事件监听时序（setup 阶段 emit 时前端可能还没注册 listener）
#[tauri::command]
fn get_plugin_load_errors(plugin_manager: State<'_, Arc<PluginManager>>) -> Vec<String> {
    plugin_manager.load_errors().clone()
}

/// 整体读 metric 开关（含渲染顺序——key 的顺序即渲染顺序）
#[tauri::command]
fn get_metric_enabled(metric_state: State<'_, Mutex<MetricEnabledState>>) -> Result<indexmap::IndexMap<String, bool>, AppError> {
    Ok(metric_state.lock().unwrap().metrics.clone())
}

/// 前端提交全部修改：整体替换 metrics（含顺序），重算 mask + order_index，落盘
#[tauri::command]
fn set_metric_enabled(
    app: tauri::AppHandle,
    metric_state: State<'_, Mutex<MetricEnabledState>>,
    plugin_manager: State<'_, Arc<PluginManager>>,
    metrics: indexmap::IndexMap<String, bool>,
) -> Result<(), AppError> {
    let mut state = metric_state.lock().unwrap();
    state.metrics = metrics;
    // 根据新数据重算所有插件的 mask + 渲染顺序索引（采集线程下次 tick 即生效）
    plugin_manager.update_masks(&state.metrics);
    plugin_manager.update_order(&state.metrics);
    drop(state);
    save_settings_to_disk(&app)?;
    Ok(())
}

// =====================================================================
//  v2 插件配置相关命令（前端"插件配置"页用）
// =====================================================================

/// 读取所有 v2 插件的当前配置值：plugin_id → (config_key → value)
/// 未在 settings.json 中显式保存的插件/键不会出现在返回值中，前端应回退到 default_value。
#[tauri::command]
fn get_plugin_configs(
    plugin_configs: State<'_, Mutex<PluginConfigs>>,
) -> Result<indexmap::IndexMap<String, indexmap::IndexMap<String, String>>, AppError> {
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
        cfg.plugins
            .entry(plugin_id.clone())
            .or_default()
            .insert(key.clone(), value.clone());
    }
    // 2. 推送给插件（找不到插件或插件不支持 config_update 时静默忽略，
    //    配置仍已落盘，下次启动时 init 阶段会重新推送）
    for plugin in plugin_manager.all_plugins() {
        if plugin.info.id == plugin_id {
            plugin.push_config(&key, &value);
            break;
        }
    }
    // 3. 落盘（锁已释放）
    save_settings_to_disk(&app)?;
    Ok(())
}

// =====================================================================
//  v2 插件文字对齐命令（宿主维护，不传给插件）
// =====================================================================

/// 读取所有 v2 插件的对齐配置：plugin_id → align_left（true=左, false=右）
#[tauri::command]
fn get_plugin_alignments(
    plugin_alignments: State<'_, Mutex<PluginAlignments>>,
) -> Result<indexmap::IndexMap<String, bool>, AppError> {
    Ok(plugin_alignments.lock().unwrap().plugins.clone())
}

/// 设置某个 v2 插件的文字对齐方式：更新 managed state → 更新 PluginManager 缓存 → 落盘。
/// 下一帧 collect 时自动生效，painter 根据 align_left 调整 TextOutW 位置。
#[tauri::command]
fn set_plugin_alignment(
    app: tauri::AppHandle,
    plugin_alignments: State<'_, Mutex<PluginAlignments>>,
    plugin_manager: State<'_, Arc<PluginManager>>,
    plugin_id: String,
    align_left: bool,
) -> Result<(), AppError> {
    {
        let mut a = plugin_alignments.lock().unwrap();
        a.plugins.insert(plugin_id.clone(), align_left);
    }
    plugin_manager.update_alignments(
        &plugin_alignments.lock().unwrap().plugins,
    );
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
///
/// 注意：tray_gap / tray_fallback_offset 不在 DisplayState 里，
/// 这里读取旧 TaskbarParams 后只覆盖 display 相关字段，保留其余值。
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

    // 3. 同步更新 taskbar 全局参数（影响 compute_window_width / compute_position）
    let mut p = monitor::taskbar::current_params();
    p.window_height_offset = new_state.window_height_offset;
    p.window_x_offset = new_state.window_x_offset;
    p.window_y_offset = new_state.window_y_offset;
    p.cell_width = new_state.cell_width as i32;
    p.cell_gap_x = new_state.cell_gap_x as i32;
    p.padding = new_state.padding as i32;
    monitor::taskbar::set_params(p);
    // 4. 清空位置缓存，强制下一次 reposition 重新调 SetWindowPos
    monitor::taskbar::invalidate_last_rect();

    // 5. PostMessage 通知 monitor 线程：DisplayState 已变，更新 renderer + 重绘
    let hwnd_raw = monitor::MONITOR_HWND.load(Ordering::Relaxed);
    if hwnd_raw != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd_raw),
                monitor::WM_DISPLAY_CHANGED,
                WPARAM(0),
                LPARAM(0),
            );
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

/// 前端友好的应用信息结构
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

/// 在资源管理器中打开用户配置文件 settings.json 所在目录。
///
/// 选择在 Rust 端用 explorer.exe 起子进程，而不是走 tauri_plugin_opener 的前端 API，
/// 原因：opener 的 `open_path` / `reveal_item_in_dir` 命令都需要在 capabilities 里
/// 显式授权，且调用链经过 IPC 比较绕；直接在 Rust 端 spawn 进程更简单、零额外权限。
#[tauri::command]
fn open_config_dir(app: tauri::AppHandle) -> Result<(), AppError> {
    let config_path = crate::config::get_config_path(&app)?;
    let dir = config_path
        .parent()
        .ok_or_else(|| AppError::BusinessLogic("无法获取配置目录".into()))?;
    std::process::Command::new("explorer.exe")
        .arg(dir)
        .spawn()
        .map_err(|e| AppError::BusinessLogic(format!("打开目录失败: {}", e)))?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init()) // ⚠️必须先注册 dialog 插件
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None, // 无额外启动参数
        ))
        .setup(|app| {
            create_tray(app)?;
            let app_handle = app.handle();
            let (display_state, metric_enabled_state, plugin_configs, plugin_alignments) = load_settings(app_handle);
            app.manage(Mutex::new(display_state));
            app.manage(Mutex::new(metric_enabled_state));
            app.manage(Mutex::new(plugin_configs));
            app.manage(Mutex::new(plugin_alignments));

            // 桌宠穿透：注册 PetBounds state
            app.manage(PetBounds(Mutex::new((0.0, 0.0, 0.0, 0.0, false))));

            // 🐶 启动 Rust 后台巡逻犬：每 30ms 检测鼠标与桌宠矩形碰撞，翻转穿透状态
            // 用独立线程 + std::thread::sleep，避免依赖 tokio runtime 的 sleep API
            // 坐标：Win32 GetCursorPos(屏幕物理) → ScreenToClient(窗口客户区物理)，
            //       与前端上报的逻辑坐标 × scale_factor 对齐后做 AABB
            // 拖拽中：前端上报 dragging=true，巡逻犬强制不穿透，保证 startDragging 持续接收事件
            let patrol_handle = app_handle.clone();
            std::thread::spawn(move || {
                let mut currently_ignoring = false; // 当前是否已开启穿透
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(30));

                    let pet_window = match patrol_handle.get_webview_window("pet") {
                        Some(w) => w,
                        None => continue,
                    };

                    // 取窗口 HWND（Tauri 内部 windows crate 版本可能不同，重新构造）
                    let hwnd_raw = match pet_window.hwnd() {
                        Ok(h) => h,
                        Err(_) => continue,
                    };
                    let hwnd = HWND(hwnd_raw.0 as isize);

                    // 1. Win32 获取鼠标屏幕坐标（物理像素，全局）
                    let mut screen_pt = POINT::default();
                    let cursor_ok = unsafe { GetCursorPos(&mut screen_pt) }.is_ok();
                    if !cursor_ok { continue; }

                    // 2. 转为窗口客户区坐标（物理像素，相对客户区左上角）
                    let mut client_pt = screen_pt;
                    let _ = unsafe { ScreenToClient(hwnd, &mut client_pt) };

                    // 3. 读取前端上报的桌宠矩形（逻辑像素）+ scale_factor + 拖拽标志
                    let pet_state = {
                        let b = patrol_handle.state::<PetBounds>();
                        let guard = b.0.lock().unwrap();
                        *guard
                    };
                    let (log_x, log_y, log_w, log_h, dragging) = pet_state;
                    let scale = pet_window.scale_factor().unwrap_or(1.0);
                    let px = log_x * scale;
                    let py = log_y * scale;
                    let pw = log_w * scale;
                    let ph = log_h * scale;

                    // 拖拽状态可靠清除：原生 startDragging 后 JS mouseup 可能不触发（穿透/窗口外），
                    // 用 Win32 GetAsyncKeyState(VK_LBUTTON) 检测左键物理状态：
                    //   最高位 = 1 表示左键按下，0 表示已松开。
                    // 检测到松开时自动清除 dragging 标志（写回 state），
                    // 并 emit 事件通知前端 engine 调用 handleMouseUp 切换状态。
                    let lbutton_down = unsafe { GetAsyncKeyState(VK_LBUTTON) } as u16 & 0x8000 != 0;
                    let dragging = if dragging && !lbutton_down {
                        // 左键已松开：清除拖拽标志并写回 state
                        {
                            let b = patrol_handle.state::<PetBounds>();
                            let mut guard = b.0.lock().unwrap();
                            guard.4 = false;
                        }
                        // 通知前端：拖拽已结束，调用 handleMouseUp 切换到 idle/fall
                        let _ = patrol_handle.emit("pet-drag-released", ());
                        false
                    } else {
                        dragging
                    };

                    // 拖拽中：强制不穿透，保证 startDragging 持续工作
                    if dragging {
                        if currently_ignoring {
                            let _ = pet_window.set_ignore_cursor_events(false);
                            currently_ignoring = false;
                        }
                        continue;
                    }

                    // 4. AABB 碰撞检测（鼠标客户区物理坐标 vs 桌宠物理矩形）
                    let in_bounds = client_pt.x >= px as i32
                        && client_pt.x <= (px + pw) as i32
                        && client_pt.y >= py as i32
                        && client_pt.y <= (py + ph) as i32;

                    // 5. 状态翻转（去重，避免重复调 API）
                    if in_bounds && currently_ignoring {
                        // 进入桌宠：关闭穿透，接收点击
                        let _ = pet_window.set_ignore_cursor_events(false);
                        currently_ignoring = false;
                    } else if !in_bounds && !currently_ignoring {
                        // 离开桌宠：开启穿透
                        let _ = pet_window.set_ignore_cursor_events(true);
                        currently_ignoring = true;
                    }
                }
            });

            // 初始化 plugin_manager 并作为 managed state 暴露给 commands
            let plugin_manager = match PluginManager::new(app_handle) {
                Ok(pm) => Arc::new(pm),
                Err(e) => {
                    // 弹出一个系统级的原生错误弹窗 (阻塞式)
                    app_handle
                        .dialog()
                        .message(format!("插件管理器初始化失败，程序即将退出。\n错误信息: {}", e))
                        .title("致命错误")
                        .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                        .blocking_show();
                    std::process::exit(1); // 强行杀死整个进程
                }
            };
            app.manage(plugin_manager.clone());

            // 启动时把已保存的 v2 插件配置推送给插件（插件 init 阶段没拿到配置，
            // 这里补推一次，让插件 collect 时能用上用户上次设置的值）
            {
                let cfg_state = app_handle.state::<Mutex<PluginConfigs>>();
                let cfg_guard = cfg_state.lock().unwrap();
                // 收集需要推送的 (plugin_id, key, value) 三元组，避免在锁内调用 push_config
                let mut to_push: Vec<(String, String, String)> = Vec::new();
                for plugin in plugin_manager.all_plugins() {
                    if let Some(kv) = cfg_guard.plugins.get(&plugin.info.id) {
                        for (key, value) in kv.iter() {
                            to_push.push((plugin.info.id.clone(), key.clone(), value.clone()));
                        }
                    }
                }
                drop(cfg_guard);
                // 锁释放后再调用插件的 push_config（避免与可能的 DLL 内部回调用配置产生死锁）
                for (pid, key, value) in to_push {
                    for plugin in plugin_manager.all_plugins() {
                        if plugin.info.id == pid {
                            plugin.push_config(&key, &value);
                            break;
                        }
                    }
                }
            }

            // 启动monitor线程
            let app_handle_for_monitor_thread = app_handle.clone();
            std::thread::spawn(move || {
                if let Err(e) = init_taskbar_monitor(&app_handle_for_monitor_thread, plugin_manager) {
                    // 子线程死了
                    app_handle_for_monitor_thread
                        .dialog()
                        .message(format!("任务栏监控服务启动失败！\n错误信息: {}\n请检查系统权限或是否有其他程序占用。", e))
                        .title("服务崩溃")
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
            greet,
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
            update_pet_bounds
        ])
        .run(tauri::generate_context!())
        .unwrap();
}
