use windows::Win32::UI::WindowsAndMessaging::WM_USER;

// 定时器事件，要求窗口重新定位自身位置。
pub const WM_REPOSITION_TIMER: usize = (WM_USER + 2) as usize;
// 前台窗口变化钩子发来：需要立即重新定位（含全屏检测）。
pub const WM_FOREGROUND_CHANGED: u32 = WM_USER + 5;
// 前端 set_display_state 命令发来：DisplayState 已变更，需更新 renderer + 重定位 + 重绘。
pub const WM_DISPLAY_CHANGED: u32 = WM_USER + 6;
// 系统任务栏位置/大小变化钩子发来：立即重新定位（任务栏隐藏/出现/移动）。
pub const WM_TASKBAR_LOCATION_CHANGED: u32 = WM_USER + 7;
// RenderScheduler 唤醒信号：采集线程 / 插件 / Tauri 命令线程标记 dirty 后
// PostMessage 此消息唤醒 monitor 线程 consume dirty + render。
// PostMessageW 天然合并多次 WAKE 为一次处理，实现"合并多次 dirty 为一次 render"。
pub const WM_HOST_COMMAND_WAKE: u32 = WM_USER + 8;
// 托盘「显示监控条」：恢复被右键菜单隐藏的监控条（会话级状态）。
pub const WM_SHOW_MONITOR: u32 = WM_USER + 9;
// 插件运行期才加载成功：按需补装全局键盘钩子（钩子只增不减，见 input::ensure_keyboard_hook）。
pub const WM_ENSURE_KEYBOARD_HOOK: u32 = WM_USER + 10;
