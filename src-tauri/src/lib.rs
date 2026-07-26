pub mod config;
pub mod error;
pub mod i18n;
pub mod monitor;
pub mod pet;

mod patrol;
mod tray;

use indexmap::IndexMap;
use monitor_plugin_abi::ABI_VERSION_V2;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::DialogExt;
use tray::create_tray;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};

use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::config::{load_settings, save_settings_to_disk, DisplayState, MetricEnabledState, PetConfig, PluginConfigs};
use crate::error::AppError;
use crate::monitor::init_taskbar_monitor;
use crate::monitor::plugin_manager::plugin_handle::SafePluginInfo;
use crate::monitor::plugin_manager::PluginManager;
use crate::monitor::taskbar::engine::Align;
use crate::pet::chat::{self, HistoryMessage};
use crate::pet::motion_api;
use crate::pet::motion_store::{self, MotionCapabilities};

// =====================================================================
//  Tauri Commands
//  ---------------------------------------------------------------------
//  本文件只放 Tauri command 入口 + 仅在本文件内使用的局部结构体。
//  业务结构体集中放在 config.rs / plugin_manager/plugin.rs，避免散落。
//  按功能分组：桌面伴侣穿透 → 插件 → metric 开关 → v2 配置 → 对齐 → DisplayState → 自启 → 关于
// =====================================================================

// ===== 桌面伴侣鼠标穿透：Rust 后台巡逻犬 + AABB 碰撞盒 =====
//
// 原理：前端 setIgnoreCursorEvents(true) 后会收不到事件，无法检测鼠标移回。
// 改为 Rust 后端主动轮询全局鼠标坐标（Win32 GetCursorPos + ScreenToClient），
// 与前端上报的桌面伴侣矩形做 AABB 碰撞：
//   鼠标在桌面伴侣矩形内 → setIgnoreCursorEvents(false) 接收点击
//   鼠标在桌面伴侣矩形外 → setIgnoreCursorEvents(true) 穿透到桌面
//
// 坐标系对齐（关键）：
//   - 前端上报：逻辑像素，相对窗口客户区左上角（Canvas 坐标）
//   - Win32 GetCursorPos：物理像素，屏幕全局坐标
//   - ScreenToClient：物理像素，相对窗口客户区左上角
//   - 转换：逻辑 × scale_factor = 物理，两者对齐后做 AABB

/// 前端上报的桌面伴侣矩形（逻辑像素，相对 pet 窗口客户区）+ 拖拽标志。
/// 拖拽中禁止穿透切换，否则窗口会从鼠标下"滑走"。
/// 仅在 lib.rs 内使用（update_pet_bounds 命令写、巡逻犬线程读），不外暴露。
struct PetBounds(Mutex<(f64, f64, f64, f64, bool)>); // x, y, w, h, dragging

/// 桌面伴侣用户期望可见性（托盘开/关）。
/// 全屏检测会在此基础上临时隐藏：实际可见 = user_visible && !fullscreen。
/// 用 AtomicBool 让 tray（切换）和 patrol（读）无锁共享。
pub struct PetUserVisible(pub std::sync::atomic::AtomicBool);

#[tauri::command]
fn update_pet_bounds(x: f64, y: f64, width: f64, height: f64, dragging: bool, state: State<PetBounds>) {
    let mut b = state.0.lock().unwrap();
    *b = (x, y, width, height, dragging);
}

// ===== 插件元信息 + metric 开关 =====

/// 读取所有插件元信息，把 MetricEnabledState 的开关状态 join 进来。
/// 直接复用 SafePluginInfo（已派生 Serialize），不再造额外的 View 层。
#[tauri::command]
fn get_plugins(
    plugin_manager: State<'_, Arc<PluginManager>>,
    metric_state: State<'_, Mutex<MetricEnabledState>>,
) -> Result<Vec<SafePluginInfo>, AppError> {
    let metric_enable_state = &*metric_state.lock().unwrap();

    let mut plugin_vec = Vec::new();
    for plugin in plugin_manager.all_plugins() {
        // 克隆元信息，把每个 metric 的 enabled 用 settings 中的实际值覆盖
        let mut info: SafePluginInfo = plugin.info().clone();
        // 翻译 i18n key（插件返回的是 key，不是显示文本）
        let pid = info.id.clone();
        info.name = crate::i18n::translate_with_pipe(&pid, &info.name);
        info.description = crate::i18n::translate_with_pipe(&pid, &info.description);
        for m in info.metrics.iter_mut() {
            let key = MetricEnabledState::to_metric_key(&pid, &m.id);
            m.enabled = metric_enable_state.metrics.get(&key).copied().unwrap_or(false);
            m.name = crate::i18n::translate_with_pipe(&pid, &m.name);
            m.description = crate::i18n::translate_with_pipe(&pid, &m.description);
        }
        for c in info.config_items.iter_mut() {
            c.label = crate::i18n::translate_with_pipe(&pid, &c.label);
            c.description = crate::i18n::translate_with_pipe(&pid, &c.description);
            for o in c.options.iter_mut() {
                *o = crate::i18n::translate_with_pipe(&pid, o);
            }
        }
        plugin_vec.push(info);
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
    // 根据新数据重算所有插件的 mask + 渲染顺序索引（采集线程下次 tick 即生效）
    plugin_manager.update_masks(&state.metrics);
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
    // 2. 推送给插件（找不到插件或插件不支持 config_update 时静默忽略，
    //    配置仍已落盘，下次启动时 init 阶段会重新推送）
    for plugin in plugin_manager.all_plugins() {
        if plugin.info().id == plugin_id {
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
    for plugin in plugin_manager.all_plugins() {
        // 只返回 v2 插件（v1 无对齐概念）
        if plugin.abi_version() == ABI_VERSION_V2 {
            let pid = plugin.info().id.as_str();
            let align_str = match cfg.alignment_of(pid) {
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
//  桌面伴侣可见性相关命令（前端"关于"页 + 托盘菜单共用）
// =====================================================================
//
// 状态机：
//   - PetUserVisible（AtomicBool）：用户期望可见性，单源真相
//   - 实际可见 = user_visible && !fullscreen（全屏隐藏由 patrol 线程叠加）
//   - 写入点：本命令（关于页）、托盘菜单 toggle_pet、启动加载
//   - 读取点：patrol 线程（决定 show/hide）、save_settings_to_disk（落盘）

/// 查询桌面伴侣用户期望可见性
#[tauri::command]
fn get_pet_visible(app: tauri::AppHandle) -> Result<bool, AppError> {
    let v = app
        .state::<PetUserVisible>()
        .0
        .load(std::sync::atomic::Ordering::Relaxed);
    Ok(v)
}

/// 设置桌面伴侣用户期望可见性，并落地到 settings.json
#[tauri::command]
fn set_pet_visible(app: tauri::AppHandle, visible: bool) -> Result<(), AppError> {
    // 1. 更新单源真相
    app.state::<PetUserVisible>()
        .0
        .store(visible, std::sync::atomic::Ordering::Relaxed);

    // 2. 同步托盘菜单勾选状态（关于页切换时，托盘菜单也要同步）
    if let Some(item) = app.try_state::<tray::PetTrayCheckItem>() {
        let _ = item.0.set_checked(visible);
    }

    // 3. 立即应用可见性（全屏时 patrol 会在下一帧覆盖回隐藏）
    if let Some(win) = app.get_webview_window("pet") {
        if visible {
            let _ = win.show();
        } else {
            let _ = win.hide();
        }
    }

    // 4. 落地到 settings.json
    crate::config::save_settings_to_disk(&app)?;
    Ok(())
}

// =====================================================================
//  桌面伴侣伴侣相关命令（前端"桌面伴侣"页 + Pet.vue 渲染窗口共用）
//  ---------------------------------------------------------------------
//
//  命令分组：
//    - 配置读写：get_pet_config / set_pet_config / get_pet_models
//    - 动作能力：get_pet_capabilities / pet_generate_motion / pet_delete_motion
//    - 聊天：pet_chat
//    - 内部动作触发：pet_play_motion（前端按钮测试用，等价于插件调用 host_api）
//
//  所有命令读写 PetState.config（managed state），与 settings.json 同源。
// =====================================================================

/// 读取桌面伴侣配置（含 AI provider / 人设 / 模型名 / 渲染参数）
#[tauri::command]
fn get_pet_config(state: State<'_, crate::pet::PetState>) -> Result<PetConfig, AppError> {
    Ok(state.config.lock().unwrap().clone())
}

/// 写入完整桌面伴侣配置：更新 managed state → 落盘 → 通知前端模型/配置变化
#[tauri::command]
fn set_pet_config(
    app: tauri::AppHandle,
    state: State<'_, crate::pet::PetState>,
    new_config: PetConfig,
) -> Result<(), AppError> {
    let model_changed = {
        let mut cfg = state.config.lock().unwrap();
        let changed = cfg.model_name != new_config.model_name;
        *cfg = new_config.clone();
        changed
    };

    // 落盘
    save_settings_to_disk(&app)?;

    // 模型切换：通知前端 Pet.vue 重新加载 VRM 模型
    if model_changed {
        // 仅 Live2D 模型需要工作目录初始化（VRM 是单文件，无需此步骤）
        if !motion_store::is_vrm_model(&app, &new_config.model_name) {
            let _ = motion_store::ensure_model_workdir(&app, &new_config.model_name);
            let _ = motion_store::write_builtin_motions(&app, &new_config.model_name);
        }
        crate::pet::host::emit_model_changed(&app, &new_config.model_name);
    }
    // 配置变化（scale / offset / persona）通知前端重新应用
    let _ = app.emit("pet-config-changed", new_config);
    Ok(())
}

/// 列出所有可用的 VRM 模型（来自 resources/pet/models/）
#[tauri::command]
fn get_pet_models(app: tauri::AppHandle) -> Vec<String> {
    motion_store::list_available_models(&app)
}

/// 获取指定动画文件的绝对路径（供前端用 convertFileSrc 加载）。
///
/// 在 resources/pet/animations/ 下查找 <name>.fbx 或 <name>.vrma。
/// 返回绝对路径字符串，前端用 convertFileSrc 转成 webview 可访问的 URL。
#[tauri::command]
fn get_animation_path(
    app: tauri::AppHandle,
    name: String,
) -> Result<String, AppError> {
    let path = motion_store::find_animation_path(&app, &name)
        .map_err(|e| AppError::BusinessLogic(e.to_string()))?;
    Ok(path.to_string_lossy().to_string())
}

/// 列出所有可用的动画名（resources/pet/animations/ 下的 .fbx/.vrma 文件名，不含扩展名）
#[tauri::command]
fn list_available_animations(app: tauri::AppHandle) -> Vec<String> {
    motion_store::list_available_animations(&app)
}

/// 读取当前模型的动作能力（builtin + authored 动作列表 + mode）
#[tauri::command]
fn get_pet_capabilities(
    app: tauri::AppHandle,
    state: State<'_, crate::pet::PetState>,
) -> Result<MotionCapabilities, AppError> {
    let config = state.config.lock().unwrap().clone();
    let caps = motion_api::list_capabilities(&app, &config, &config.model_name)
        .map_err(|e| AppError::BusinessLogic(e.to_string()))?;
    Ok(caps)
}

/// AI 生成新动作：调用 provider 生成 → 编译 → 落盘 → 通知前端刷新
#[tauri::command]
async fn pet_generate_motion(
    app: tauri::AppHandle,
    state: State<'_, crate::pet::PetState>,
    prompt: String,
) -> Result<serde_json::Value, AppError> {
    let config = state.config.lock().unwrap().clone();
    let result = motion_api::generate_motion(&app, &config, &config.model_name, &prompt)
        .await
        .map_err(|e| {
            log::error!("[pet] generate_motion failed: {:?}", e);
            AppError::BusinessLogic(e.to_string())
        })?;
    // 通知前端动作列表已变化
    crate::pet::host::emit_motion_list_changed(&app);
    crate::pet::host::emit_capabilities_changed(&app);
    Ok(serde_json::to_value(result).unwrap_or_default())
}

/// 删除 AI 生成的动作
#[tauri::command]
fn pet_delete_motion(
    app: tauri::AppHandle,
    state: State<'_, crate::pet::PetState>,
    motion_id: String,
) -> Result<(), AppError> {
    let config = state.config.lock().unwrap().clone();
    motion_store::delete_authored_motion(&app, &config.model_name, &motion_id)
        .map_err(|e| {
            log::error!("[pet] delete_motion failed: {:?}", e);
            AppError::BusinessLogic(e.to_string())
        })?;
    crate::pet::host::emit_motion_list_changed(&app);
    crate::pet::host::emit_capabilities_changed(&app);
    Ok(())
}

/// 聊天：发送消息 → 返回回复 + emotion + 模式
///
/// 前端 Pet.vue 收到 emotion 后调用 pet_play_motion 播放对应动作。
#[tauri::command]
async fn pet_chat(
    state: State<'_, crate::pet::PetState>,
    message: String,
    history: Vec<HistoryMessage>,
) -> Result<serde_json::Value, AppError> {
    let config = state.config.lock().unwrap().clone();
    let result = chat::chat(&config, &message, &history)
        .await
        .map_err(|e| AppError::BusinessLogic(e.to_string()))?;
    Ok(serde_json::to_value(result).unwrap_or_default())
}

/// 前端主动播放动作（测试按钮 / 聊天 emotion 触发）
///
/// 等价于插件调用 host_api::request_pet_motion，但绕过 ABI 直接走 Rust 内部。
#[tauri::command]
fn pet_play_motion(
    app: tauri::AppHandle,
    motion_name: String,
    duration: f32,
    restore_policy: u8,
) -> Result<i32, AppError> {
    // 复用 host::request_pet_motion 的核心逻辑（窗口可见性 + 动作校验 + emit 事件）
    // 但绕过 C ABI 字符串转换，直接构造 payload
    let user_visible = app
        .try_state::<PetUserVisible>()
        .map(|v| v.0.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(false);
    if !user_visible {
        return Ok(1);
    }
    let pet_window = app.get_webview_window("pet");
    if pet_window.map(|w| w.is_visible().unwrap_or(false)).unwrap_or(false) == false {
        return Ok(1);
    }
    let payload = crate::pet::PetMotionRequest {
        motion_name,
        duration,
        restore_policy,
    };
    let _ = app.emit("pet-motion-request", payload);
    Ok(0)
}

/// 保存桌面伴侣窗口位置（拖拽结束后调用）
#[tauri::command]
fn pet_save_position(
    app: tauri::AppHandle,
    state: State<'_, crate::pet::PetState>,
    x: i32,
    y: i32,
) -> Result<(), AppError> {
    {
        let mut config = state.config.lock().unwrap();
        config.position_x = x;
        config.position_y = y;
    }
    crate::config::save_settings_to_disk(&app)?;
    Ok(())
}

/// 获取桌面伴侣 .vrm 模型文件路径（前端用 convertFileSrc 加载 VRM 模型）
///
/// 返回 resources/pet/models/<model_name>.vrm 的绝对路径。
/// VRM 是单文件格式（基于 glTF 2.0），无需 Live2D 的 model3.json 合并 / moc3 同步。
///
/// 错误处理：直接返回原始错误信息（不经过 i18n），方便前端诊断具体失败原因。
/// 常见失败：resources 目录找不到模型（dev 模式 resource_dir 路径问题）。
#[tauri::command]
fn get_pet_model_url(
    app: tauri::AppHandle,
    state: State<'_, crate::pet::PetState>,
) -> Result<String, AppError> {
    let config = state.config.lock().unwrap().clone();
    let model_name = config.model_name.clone();

    // VRM 3D 模式：直接返回 resources/pet/models/<model_name>.vrm 路径
    // VRM 是单文件（基于 glTF），无需 Live2D 的 model3.json 合并/moc3 同步/builtin 动作写入
    let models_root = motion_store::find_models_root(&app)
        .map_err(|e| AppError::BusinessLogic(format!("find_models_root failed: {}", e)))?;
    let vrm_path = models_root.join(format!("{}.vrm", model_name));
    if !vrm_path.exists() {
        return Err(AppError::BusinessLogic(format!(
            "VRM 模型文件不存在: {}（model_name='{}'，models_root='{}'）",
            vrm_path.display(),
            model_name,
            models_root.display()
        )));
    }
    Ok(vrm_path.to_string_lossy().to_string())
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

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init()) // ⚠️必须先注册 dialog 插件，这样可以第一时间弹出错误提示，以免漏下
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None, // 无额外启动参数
        ))
        // =====================================================================
        //  桌面伴侣自定义协议 petasset://
        //  ---------------------------------------------------------------------
        //  用途：让 webview 能通过 HTTP URL 加载 Live2D 模型文件，并正确解析相对路径。
        //
        //  注意：VRM 模型使用 convertFileSrc（标准 asset 协议）加载单个 .vrm 文件，
        //        不需要此协议。此协议仅用于 Live2D 遗留模型（model3.json + moc3 + 纹理）。
        //
        //  为什么 Live2D 不用 convertFileSrc？
        //    asset 协议 URL 格式 `http://asset.localhost/C%3A%5C...%5Cmodel3.json`
        //    在 Windows 上路径反斜杠被编码为 %5C，浏览器解析相对路径时不会把
        //    %5C 当作路径分隔符，导致 .moc3 / 纹理等相对路径 404。
        //
        //  petasset:// 协议设计：
        //    URL 格式: petasset://localhost/<model_name>/<relative_path>
        //    例:       petasset://localhost/<model>/model3.json
        //    相对路径: model3.json 中的 "<model>.moc3" 会解析为
        //              petasset://localhost/<model>/<model>.moc3 ✓
        //
        //  映射规则：
        //    <model_name> → appConfigDir/pet/<model_name>/ 工作目录
        //  （工作目录已由 motion_store::ensure_model_workdir 同步所有资源）
        // =====================================================================
        .register_uri_scheme_protocol("petasset", move |ctx, request| {
            use std::io::Read as _;
            use tauri::http::{Response, StatusCode};

            let app = ctx.app_handle();

            // 解析 URL：http://petasset.localhost/<model_name>/<relative_path>
            // （Tauri 2 在 Windows/Android 上自定义协议用 http://<scheme>.localhost/ 格式）
            let uri = request.uri().to_string();

            // 去掉 scheme + authority，得到 path 部分
            // 支持两种格式：http://petasset.localhost/... 和 petasset://localhost/...（兼容）
            let path_part = uri
                .strip_prefix("http://petasset.localhost/")
                .or_else(|| uri.strip_prefix("https://petasset.localhost/"))
                .or_else(|| uri.strip_prefix("petasset://localhost/"))
                .or_else(|| uri.strip_prefix("petasset:///"))
                .unwrap_or("");

            // URL 解码
            let decoded = urlencoding::decode(path_part)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| path_part.to_string());

            // 分割 <model>/<relative_path>
            let (model_name, rel_path) = match decoded.find('/') {
                Some(idx) => (&decoded[..idx], &decoded[idx + 1..]),
                None => (&decoded[..], ""),
            };

            if model_name.is_empty() {
                let resp = Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body("missing model name".as_bytes().to_vec())
                    .unwrap();
                return resp;
            }

            // 映射到工作目录
            let work_dir = crate::pet::motion_store::model_work_dir(app, model_name);
            let file_path = if rel_path.is_empty() {
                work_dir.clone()
            } else {
                work_dir.join(rel_path)
            };

            // 安全检查：确保解析后的路径在工作目录内（防止路径遍历攻击）
            let canonical_work = match work_dir.canonicalize() {
                Ok(p) => p,
                Err(e) => {
                    let resp = Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(format!("work dir not found: {}", e).into_bytes())
                        .unwrap();
                    return resp;
                }
            };
            let canonical_file = match file_path.canonicalize() {
                Ok(p) => p,
                Err(e) => {
                    let resp = Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(format!("file not found: {} ({})", file_path.display(), e).into_bytes())
                        .unwrap();
                    return resp;
                }
            };
            if !canonical_file.starts_with(&canonical_work) {
                let resp = Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .body("path traversal blocked".as_bytes().to_vec())
                    .unwrap();
                return resp;
            }

            // 读取文件内容
            let mut file = match std::fs::File::open(&canonical_file) {
                Ok(f) => f,
                Err(e) => {
                    let resp = Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(format!("open failed: {} ({})", canonical_file.display(), e).into_bytes())
                        .unwrap();
                    return resp;
                }
            };
            let mut buffer = Vec::new();
            if let Err(e) = file.read_to_end(&mut buffer) {
                let resp = Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(format!("read failed: {}", e).into_bytes())
                    .unwrap();
                return resp;
            }

            // 根据扩展名设置 Content-Type
            let content_type = match canonical_file
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase()
                .as_str()
            {
                "json" => "application/json",
                "moc3" => "application/octet-stream",
                "png" => "image/png",
                "jpg" | "jpeg" => "image/jpeg",
                "txt" => "text/plain",
                _ => "application/octet-stream",
            };

            Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", content_type)
                .header("Access-Control-Allow-Origin", "*")
                .body(buffer)
                .unwrap()
        })
        .setup(|app| {
            let app_handle = app.handle();
            let mut persistence_settings = load_settings(app_handle);

            // ===== VRM 迁移：旧 Live2D 配置自动迁移到 VRM 默认值 =====
            // model_name 对应的 .vrm 不存在（如旧 Live2D 模型名 hiyori_pro_t11）→ 回退到 Zome
            // scale < 0.1 是 Live2D 旧值范围（0.03~0.1），VRM 应为 0.2~2.0 → 重置为 1.0
            let mut needs_save_migration = false;
            {
                let vrm_exists = motion_store::find_models_root(app_handle)
                    .map(|root| root.join(format!("{}.vrm", persistence_settings.pet.model_name)).exists())
                    .unwrap_or(false);
                if !vrm_exists {
                    persistence_settings.pet.model_name = "Zome".to_string();
                    needs_save_migration = true;
                }
                if persistence_settings.pet.scale < 0.1 {
                    persistence_settings.pet.scale = 1.0;
                    needs_save_migration = true;
                }
            }

            // ===== i18n 初始化（必须在所有可能显示文本的组件之前）=====
            // 加载 lang/ 目录下所有插件的语言文件
            if let Some(lang_dir) = i18n::find_lang_dir(app_handle) {
                i18n::I18nManager::instance().load_all(&lang_dir);
            }
            // 确定语言：settings 有值就用，否则首次启动用系统语言
            let needs_save_language = persistence_settings.language.is_empty();
            let locale = if needs_save_language {
                i18n::I18nManager::system_locale().to_string()
            } else {
                persistence_settings.language.clone()
            };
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

            // 桌面伴侣伴侣配置：从 settings.json 加载到 PetState（managed state）
            // PetState 持有 Mutex<PetConfig>，所有 pet_* 命令读写此 state
            app.manage(crate::pet::PetState {
                config: Mutex::new(persistence_settings.pet.clone()),
            });

            // 首次检测后立即落盘（position_mode / language 首次写入 / VRM 迁移）
            if needs_save || needs_save_language || needs_save_migration {
                let _ = save_settings_to_disk(app_handle);
            }

            // 桌面伴侣穿透：注册 PetBounds state
            app.manage(PetBounds(Mutex::new((0.0, 0.0, 0.0, 0.0, false))));

            // 注入 AppHandle 到 pet::host 全局，供插件 request_pet_motion 回调使用。
            // 必须在 PluginManager::new 之前调用，否则插件 init 时拿到的 request_pet_motion
            // 已是 Some，但 APP_HANDLE 还为空，回调会返回 1（未就绪）。
            crate::pet::host::set_app_handle(app_handle.clone());

            // 桌面伴侣用户可见性：从 settings.json 加载初始值（托盘开/关 + 关于页开关 + 全屏隐藏共用）
            // 必须在 create_tray 之前注册，托盘菜单勾选项需要读此值同步初始状态。
            app.manage(PetUserVisible(std::sync::atomic::AtomicBool::new(persistence_settings.pet_visible)));

            // 初始化当前桌面伴侣模型工作目录 + builtin 动作 + 合并 model3.json
            // 仅对 Live2D 模型执行（VRM 是单文件，无需 model3.json 合并 / moc3 同步）
            // 失败不阻塞启动（首次使用时 resources 可能未就绪，前端调用 get_pet_model_url 时会再初始化）
            {
                let model_name = persistence_settings.pet.model_name.clone();
                let app_for_pet = app_handle.clone();
                std::thread::spawn(move || {
                    if motion_store::is_vrm_model(&app_for_pet, &model_name) {
                        return; // VRM 模型跳过 Live2D 专属初始化
                    }
                    if motion_store::ensure_model_workdir(&app_for_pet, &model_name).is_ok() {
                        let _ = motion_store::write_builtin_motions(&app_for_pet, &model_name);
                    }
                });
            }

            // 创建托盘（含"桌面伴侣"勾选项，勾选状态从 PetUserVisible 同步）
            create_tray(app)?;

            // 🐶 启动 Rust 后台巡逻犬：每 30ms 检测鼠标与桌面伴侣矩形碰撞，翻转穿透状态
            // 用独立线程 + std::thread::sleep，避免依赖 tokio runtime 的 sleep API
            // 坐标：Win32 GetCursorPos(屏幕物理) → ScreenToClient(窗口客户区物理)，
            //       与前端上报的逻辑坐标 × scale_factor 对齐后做 AABB
            // 拖拽中：前端上报 dragging=true，巡逻犬强制不穿透，保证 startDragging 持续接收事件
            let patrol_handle = app_handle.clone();
            std::thread::spawn(move || {
                patrol::spawn_pet_patrol(patrol_handle);
            });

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

            // 启动时把已保存的 v2 插件配置推送给插件（插件 init 阶段没拿到配置，
            // 这里补推一次，让插件 collect 时能用上用户上次设置的值）。
            // 注意：plugin_alignments 是宿主维护的特殊 key，不推给插件。
            {
                let cfg_state = app_handle.state::<Mutex<PluginConfigs>>();
                let cfg_guard = cfg_state.lock().unwrap();
                // 收集需要推送的 (plugin_id, key, value) 三元组，避免在锁内调用 push_config
                let mut to_push: Vec<(String, String, String)> = Vec::new();
                for plugin in plugin_manager.all_plugins() {
                    if let Some(kv) = cfg_guard.plugins.get(&plugin.info().id) {
                        for (key, value) in kv.iter() {
                            // 跳过宿主内部 key，不推给插件
                            if key == PluginConfigs::ALIGNMENT_KEY {
                                continue;
                            }
                            to_push.push((plugin.info().id.clone(), key.clone(), value.clone()));
                        }
                    }
                }
                drop(cfg_guard);
                // 锁释放后再调用插件的 push_config（避免与可能的 DLL 内部回调用配置产生死锁）
                for (pid, key, value) in to_push {
                    for plugin in plugin_manager.all_plugins() {
                        if plugin.info().id == pid {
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
            get_pet_visible,
            set_pet_visible,
            get_pet_config,
            set_pet_config,
            get_pet_models,
            get_animation_path,
            list_available_animations,
            get_pet_capabilities,
            pet_generate_motion,
            pet_delete_motion,
            pet_chat,
            pet_play_motion,
            pet_save_position,
            get_pet_model_url,
            get_app_info,
            open_config_dir,
            update_pet_bounds,
            get_language,
            set_language,
            get_i18n_translations,
            get_locale_options
        ])
        .run(tauri::generate_context!())
        .unwrap();
}
