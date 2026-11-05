// =====================================================================
//  pet/host.rs
//  ---------------------------------------------------------------------
//  request_pet_motion 的 C ABI 回调实现。
//
//  难点：HostApi 函数是 `extern "C" fn`，不能携带状态（无 self）。
//  解法：用全局 OnceLock<AppHandle> 在 setup 阶段注入 AppHandle，
//  回调时读取它 emit Tauri event 到 pet 窗口。
//
//  返回值契约（与 v3::HostApiV3::request_pet_motion 注释一致）：
//    0 = 已派发到桌面伴侣窗口
//    1 = 桌面伴侣窗口未就绪（不可见 / 模型未加载 / 用户隐藏）
//    2 = 动作名未识别
// =====================================================================

use std::ffi::CStr;
use std::sync::OnceLock;

use tauri::{AppHandle, Emitter, Manager};

use crate::pet::capabilities;
use crate::pet::PetMotionRequest;
use crate::PetUserVisible;

/// 全局 AppHandle，由 setup 阶段 set_app_handle 注入。
/// 插件回调运行在采集线程或插件自己的线程，AppHandle 是 Send + Sync + Clone 安全。
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

/// 在 Tauri setup 阶段调用，把 AppHandle 注入全局，供 request_pet_motion 回调使用。
///
/// 必须在任何插件加载（plugin_manager::PluginManager::new）之前调用，
/// 否则插件 init 时拿到的 HostApi.request_pet_motion 已是 Some，但 APP_HANDLE 还为空，
/// 回调会返回 1（未就绪）。
pub fn set_app_handle(app: AppHandle) {
    let _ = APP_HANDLE.set(app);
}

/// 读取全局 AppHandle（不存在时返回 None）
fn app_handle() -> Option<&'static AppHandle> {
    APP_HANDLE.get()
}

/// request_pet_motion 的 C ABI 入口。
///
/// 插件通过 HostApi.request_pet_motion 调用，参数见 v3::HostApiV3::request_pet_motion 注释。
///
/// 实现流程：
///   1. 校验 motion_name 非空 + UTF-8 解码
///   2. 检查桌面伴侣可见性（PetUserVisible）：用户隐藏时返回 1
///   3. 检查 pet 窗口存在且可见
///   4. 校验 motion_name 是已知动作（程序化动作 / clip 文件 / 历史 AI 前缀）
///   5. emit `pet-motion-request` 事件到所有窗口（前端 Pet.vue 监听并播放）
pub extern "C" fn request_pet_motion(
    motion_name: *const std::ffi::c_char,
    duration: f32,
    restore_policy: u8,
) -> i32 {
    // 1. 参数校验
    if motion_name.is_null() {
        return 2;
    }
    let name = match unsafe { CStr::from_ptr(motion_name) }.to_str() {
        Ok(s) => s.trim().to_string(),
        Err(_) => return 2, // 非 UTF-8
    };
    if name.is_empty() {
        return 2;
    }

    // 2. 读取全局 AppHandle
    let app = match app_handle() {
        Some(a) => a,
        None => return 1, // setup 未完成
    };

    // 3. 检查桌面伴侣用户可见性
    let user_visible = app
        .try_state::<PetUserVisible>()
        .map(|v| v.0.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(false);
    if !user_visible {
        return 1;
    }

    // 4. 检查 pet 窗口存在且当前可见（patrol 可能在全屏时临时 hide）
    let pet_window = match app.get_webview_window("pet") {
        Some(w) => w,
        None => return 1,
    };
    if !pet_window.is_visible().unwrap_or(false) {
        return 1;
    }

    // 5. 校验动作名（程序化动作 / clip 文件 / 历史 AI 前缀）
    if !capabilities::is_known_motion_name(app, &name) {
        return 2;
    }

    // 6. 派发事件到前端 Pet.vue
    let payload = PetMotionRequest {
        motion_name: name,
        duration,
        restore_policy,
    };
    if app.emit("pet-motion-request", payload).is_err() {
        return 1;
    }

    0
}

/// 通知前端模型切换（切换模型后调用）
///
/// 前端 Pet.vue 监听此事件后重新加载 VRM 模型。
pub fn emit_model_changed(app: &AppHandle, model_name: &str) {
    let _ = app.emit("pet-model-changed", model_name.to_string());
}
