use std::sync::atomic::Ordering;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};

use crate::monitor::taskbar::is_fullscreen_active;
use crate::{PetHover, PetUserVisible};

// VK_LBUTTON = 0x01（左鼠标键），windows 0.57 中是 VIRTUAL_KEY 结构体，
// 这里直接用裸 i32 值传给 GetAsyncKeyState 更简洁。
const VK_LBUTTON: i32 = 0x01;

/// 巡逻周期（ms）：光标位置检测 + 全屏隐藏 + 拖拽兜底。
/// 30ms 足够跟手，且 GetCursorPos/GetWindowRect 是微秒级系统调用，开销可忽略。
const PATROL_INTERVAL_MS: u64 = 30;

/// 启动桌面伴侣穿透巡逻后台线程
///
/// ## 穿透架构（前端主导 + Rust AABB 粗判驱动）
///
/// **核心难点**：setIgnoreCursorEvents(true) 开穿透后，窗口收不到鼠标事件，
/// 无法用 mousemove 驱动 hover 检测。前端轮询 cursorPosition 又是 async IPC
/// （2-5ms/次），60fps 会卡死渲染线程。
///
/// **本方案**：Rust 用 Win32 GetCursorPos（纯系统调用，微秒级）+ GetWindowRect
/// （AABB 粗判）检测光标是否进入模型区域，emit enter/leave 事件驱动前端：
///
/// 1. **穿透开着时**（hover=false）：巡逻线程每 30ms 检测光标位置
///    → 光标进入模型矩形 → emit "pet-cursor-enter" → 前端 raycast 精判 → 关穿透
///
/// 2. **穿透关着时**（hover=true）：前端 mousedown/mouseup 驱动（能收到事件）
///    → mouseup 开穿透；Rust 同时检测光标离开矩形 → emit "pet-cursor-leave"
///    → 前端开穿透
///
/// 3. **拖拽兜底**：GetAsyncKeyState 检测左键松开，清除 dragging 状态
///
/// 4. **全屏隐藏**：前台应用全屏时隐藏 pet 窗口
pub fn spawn_pet_patrol(app_handle: AppHandle) {
    let mut currently_visible = true;

    loop {
        std::thread::sleep(Duration::from_millis(PATROL_INTERVAL_MS));

        let pet_window = match app_handle.get_webview_window("pet") {
            Some(w) => w,
            None => continue,
        };
        let hwnd_raw = match pet_window.hwnd() {
            Ok(h) => h,
            Err(_) => continue,
        };
        let hwnd = HWND(hwnd_raw.0 as isize);

        // 全屏隐藏：实际可见 = user_visible && !fullscreen
        let user_visible = app_handle
            .try_state::<PetUserVisible>()
            .map(|v| v.0.load(Ordering::Relaxed))
            .unwrap_or(true);
        let should_show = user_visible && !is_fullscreen_active(hwnd);
        if should_show != currently_visible {
            if should_show {
                let _ = pet_window.show();
            } else {
                let _ = pet_window.hide();
            }
            currently_visible = should_show;
        }
        if !currently_visible {
            continue;
        }

        // 拖拽兜底清除：检测左键物理松开，清除 dragging 防止状态卡死
        let lbutton_down = unsafe { GetAsyncKeyState(VK_LBUTTON) } as u16 & 0x8000 != 0;
        if !lbutton_down {
            let state = app_handle.state::<PetHover>();
            let mut guard = state.0.lock().unwrap();
            if guard.dragging {
                guard.dragging = false;
                let _ = app_handle.emit("pet-drag-released", ());
            }
        }

        // 光标 AABB 粗判：检测光标是否进入/离开模型矩形
        // GetCursorPos + GetWindowRect 是纯系统调用（微秒级），无 IPC 开销
        let (model_rect, hover, dragging) = {
            let state = app_handle.state::<PetHover>();
            let guard = state.0.lock().unwrap();
            (guard.model_rect, guard.hover, guard.dragging)
        };

        // 拖拽中跳过 AABB 检测（拖拽由前端 mousedown/mouseup 管理）
        if dragging {
            continue;
        }

        // 模型矩形为空时跳过（模型未加载）
        let Some((mx, my, mw, mh)) = model_rect else {
            continue;
        };

        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            continue;
        }
        let mut rc = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rc) }.is_err() {
            continue;
        }

        // 光标屏幕坐标 → 窗口客户区逻辑坐标（pet 窗口无边框，rc = 客户区）
        let sf = pet_window.scale_factor().unwrap_or(1.0);
        let client_x = (pt.x - rc.left) as f64 / sf;
        let client_y = (pt.y - rc.top) as f64 / sf;

        // AABB 粗判：光标是否在模型矩形内
        let in_rect = client_x >= mx
            && client_x <= mx + mw
            && client_y >= my
            && client_y <= my + mh;

        // 穿透开着 + 光标在矩形内 → emit enter（前端去重，重复 emit 无害）
        // 穿透关着 + 光标不在矩形内 → emit leave（前端去重）
        // 不维护 cursor_in_rect 状态：拖拽后 mouseup 会重置 hover=false，
        // 下次光标在矩形内时必须能再次 emit enter，否则卡死无法二次选中
        if in_rect && !hover {
            let _ = app_handle.emit("pet-cursor-enter", ());
        } else if !in_rect && hover {
            let _ = app_handle.emit("pet-cursor-leave", ());
        }
    }
}
