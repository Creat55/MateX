use windows::Win32::UI::WindowsAndMessaging::WM_USER;

// 定时器事件，要求窗口重新定位自身位置。
pub const WM_REPOSITION_TIMER: usize = (WM_USER + 2) as usize;
// 定时器事件，驱动动画更新。
pub const WM_ANIM_TIMER: usize = (WM_USER + 3) as usize;
// 采集线程写完新数据后 PostMessage 给窗口，触发立即重绘（不等下次 tick）。
pub const WM_NEW_DATA: u32 = WM_USER + 4;
// 前台窗口变化钩子发来：需要立即重新定位（含全屏检测）。
pub const WM_FOREGROUND_CHANGED: u32 = WM_USER + 5;
// 前端 set_display_state 命令发来：DisplayState 已变更，需更新 renderer + 重定位 + 重绘。
pub const WM_DISPLAY_CHANGED: u32 = WM_USER + 6;
// 系统任务栏位置/大小变化钩子发来：立即重新定位（任务栏隐藏/出现/移动）。
pub const WM_TASKBAR_LOCATION_CHANGED: u32 = WM_USER + 7;
// v3 插件主动请求重绘（通过 HostApiV3.request_redraw 回调，PostMessage 到窗口）。
pub const WM_V3_REQUEST_REDRAW: u32 = WM_USER + 8;
// v3 插件 tile 可见性变化（出现/消失），需完整 fetch + layout + reposition。
pub const WM_V3_LAYOUT_CHANGED: u32 = WM_USER + 9;
