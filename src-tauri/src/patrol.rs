use std::sync::atomic::Ordering;

use tauri::{AppHandle, Emitter, Manager};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

use crate::monitor::taskbar::is_fullscreen_active;
use crate::{PetBounds, PetUserVisible};
// VK_LBUTTON = 0x01（左鼠标键），windows 0.57 中是 VIRTUAL_KEY 结构体，
// 这里直接用裸 i32 值传给 GetAsyncKeyState 更简洁。
const VK_LBUTTON: i32 = 0x01;

/// 启动桌面伴侣穿透巡逻后台线程
///
/// 同时承担全屏隐藏职责：与 monitor 一致，前台应用全屏时隐藏桌面伴侣，
/// 退出全屏后自动恢复。实际可见性 = 用户期望可见性（托盘开/关） && !全屏。
pub fn spawn_pet_patrol(app_handle: AppHandle) {
    let mut currently_ignoring = false; // 当前是否已开启穿透
    let mut currently_visible = true; // pet 窗口当前实际可见性（tauri.conf.json visible:true）
    loop {
        std::thread::sleep(std::time::Duration::from_millis(30));

        let pet_window = match app_handle.get_webview_window("pet") {
            Some(w) => w,
            None => continue,
        };

        // 取窗口 HWND
        let hwnd_raw = match pet_window.hwnd() {
            Ok(h) => h,
            Err(_) => continue,
        };
        let hwnd = HWND(hwnd_raw.0 as isize);

        // 用户期望可见性（托盘开/关）+ 全屏检测：实际可见 = user_visible && !fullscreen。
        // 复用 monitor 的 is_fullscreen_active，与任务栏窗口行为一致。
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
        // 隐藏状态下跳过穿透逻辑（节省 CPU，避免隐藏时还在切换穿透）
        if !currently_visible {
            continue;
        }

        // 1. Win32 获取鼠标屏幕坐标（物理像素，全局）
        let mut screen_pt = POINT::default();
        let cursor_ok = unsafe { GetCursorPos(&mut screen_pt) }.is_ok();
        if !cursor_ok {
            continue;
        }

        // 2. 转为窗口客户区坐标（物理像素，相对客户区左上角）
        let mut client_pt = screen_pt;
        let _ = unsafe { ScreenToClient(hwnd, &mut client_pt) };

        // 3. 读取前端上报的桌面伴侣矩形（逻辑像素）+ scale_factor + 拖拽标志
        let pet_state = {
            let b = app_handle.state::<PetBounds>();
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
                let b = app_handle.state::<PetBounds>();
                let mut guard = b.0.lock().unwrap();
                guard.4 = false;
            }
            // 通知前端：拖拽已结束，调用 handleMouseUp 切换到 idle/fall
            let _ = app_handle.emit("pet-drag-released", ());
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

        // 4. AABB 碰撞检测（鼠标客户区物理坐标 vs 桌面伴侣物理矩形）
        let in_bounds =
            client_pt.x >= px as i32 && client_pt.x <= (px + pw) as i32 && client_pt.y >= py as i32 && client_pt.y <= (py + ph) as i32;

        // 5. 状态翻转（去重，避免重复调 API）
        if in_bounds && currently_ignoring {
            // 进入桌面伴侣：关闭穿透，接收点击
            let _ = pet_window.set_ignore_cursor_events(false);
            currently_ignoring = false;
        } else if !in_bounds && !currently_ignoring {
            // 离开桌面伴侣：开启穿透
            let _ = pet_window.set_ignore_cursor_events(true);
            currently_ignoring = true;
        }
    }
}
